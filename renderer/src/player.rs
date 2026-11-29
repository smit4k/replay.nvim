use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::Path;

use memmap2::Mmap;
use rmpv::Value;

use crate::protocol::{
    CHUNK_HEADER_SIZE, ChunkHeader, EditorMetadata, Event, HEADER_SIZE, Header, ReplayInfo,
    SeekEntry, SeekResult, TimedEvent, delta_has_redraw, invalid_data, unpack,
};
use crate::recorder::Shadow;

const EXPORT_CACHE_BYTES: usize = 8 * 1024 * 1024;

pub(crate) struct Player {
    file: Mmap,
    footer_offset: usize,
    index: Vec<SeekEntry>,
    header: Header,
    metadata: EditorMetadata,
}

impl Player {
    pub fn open(path: &Path) -> io::Result<Self> {
        if !fs::metadata(path)?.is_file() {
            return Err(invalid_data("replay path must be a regular file"));
        }
        let input = File::open(path)?;
        let metadata = input.metadata()?;
        if !metadata.is_file() || metadata.len() < HEADER_SIZE as u64 {
            return Err(invalid_data("invalid replay file"));
        }
        // SAFETY: Only this process owns the anonymous backing file. It is never
        // modified after mapping, even if the original replay is replaced or truncated.
        let mut backing = tempfile::tempfile()?;
        if io::copy(&mut input.take(metadata.len()), &mut backing)? != metadata.len() {
            return Err(invalid_data("replay was truncated while opening"));
        }
        let file = unsafe { Mmap::map(&backing)? };

        let header = Header::decode(&file)?;
        let metadata_offset = file_offset(header.metadata_offset, file.len())?;
        let metadata_len = file_offset(header.metadata_len, file.len())?;
        let footer_offset = file_offset(header.footer_offset, file.len())?;
        let first_chunk = metadata_offset
            .checked_add(metadata_len)
            .filter(|&end| metadata_offset >= HEADER_SIZE && end < footer_offset)
            .ok_or_else(|| invalid_data("invalid replay metadata range"))?;
        let metadata = unpack(&file[metadata_offset..first_chunk])?;
        let index: Vec<SeekEntry> = unpack(&file[footer_offset..])?;
        if index.first() != Some(&SeekEntry(0, first_chunk as u64)) {
            return Err(invalid_data("replay is missing its initial keyframe"));
        }
        if index
            .windows(2)
            .any(|pair| pair[0].0 > pair[1].0 || pair[0].1 >= pair[1].1)
        {
            return Err(invalid_data("unordered replay keyframe index"));
        }
        for (position, &SeekEntry(timestamp_ns, offset)) in index.iter().enumerate() {
            let start = file_offset(offset, footer_offset)?;
            let end = index
                .get(position + 1)
                .map_or(Ok(footer_offset), |next| file_offset(next.1, footer_offset))?;
            let mut chunks = &file[start..end];
            let (chunk, _) = take_chunk(&mut chunks)?;
            if !chunk.is_keyframe
                || chunk.timestamp_ns != timestamp_ns
                || timestamp_ns > header.duration_ns
            {
                return Err(invalid_data("invalid replay keyframe entry"));
            }
        }
        Ok(Self {
            file,
            footer_offset,
            index,
            header,
            metadata,
        })
    }

    pub fn info(&self) -> ReplayInfo {
        ReplayInfo {
            started_at_unix_ns: self.header.started_at_unix_ns,
            duration_ns: self.header.duration_ns,
            metadata: self.metadata.clone(),
            keyframes: self.index.iter().map(|entry| entry.0).collect(),
        }
    }

    pub fn initial_editor(&self) -> io::Result<Shadow> {
        let mut chunks = &self.file[self.index[0].1 as usize..self.footer_offset];
        let (header, frame) = take_chunk(&mut chunks)?;
        Shadow::from_snapshot(unpack(&decompress(&header, frame)?)?)
    }

    /// Find the opening screen and stream deltas in file order for export.
    pub fn export_events(
        &self,
    ) -> io::Result<(
        Option<Value>,
        impl Iterator<Item = io::Result<TimedEvent>> + '_,
    )> {
        let mut chunks = &self.file[self.index[0].1 as usize..self.footer_offset];
        let mut deltas = std::iter::from_fn(move || {
            while !chunks.is_empty() {
                match take_chunk(&mut chunks) {
                    Ok((header, _)) if header.is_keyframe => continue,
                    Ok((header, frame)) => {
                        return Some(decompress(&header, frame).map(|bytes| (header, bytes)));
                    }
                    Err(error) => {
                        chunks = &[];
                        return Some(Err(error));
                    }
                }
            }
            None
        });

        // V1 has no screen flag. Cache the decoded prefix while looking for the first redraw.
        let mut cache = tempfile::spooled_tempfile(EXPORT_CACHE_BYTES);
        let mut cached_headers = Vec::new();
        let mut first_redraw = None;
        let mut redraw_batch = None;
        for batch in deltas.by_ref() {
            let (header, bytes) = batch?;
            if delta_has_redraw(&bytes)? {
                let events: Vec<TimedEvent> = unpack(&bytes)?;
                first_redraw = events.iter().find_map(|timed| match &timed.event {
                    Event::UiRedraw { events } => Some(events.clone()),
                    _ => None,
                });
                redraw_batch = Some(Ok((header, events)));
                break;
            }
            cache.write_all(&bytes)?;
            cached_headers.push(header);
        }
        cache.rewind()?;
        let cached = cached_headers
            .into_iter()
            .map(move |header| -> io::Result<_> {
                let mut bytes = vec![0; header.uncompressed_size as usize];
                cache.read_exact(&mut bytes)?;
                Ok((header, unpack(&bytes)?))
            });
        let remaining = deltas.map(|batch| {
            let (header, bytes) = batch?;
            Ok((header, unpack(&bytes)?))
        });
        let mut previous_ns = 0;
        let batches = cached
            .chain(redraw_batch)
            .chain(remaining)
            .map(move |batch| {
                let (header, events) = batch?;
                check_delta_start(&header, &events)?;
                for event in &events {
                    check_event_time(event, previous_ns, self.header.duration_ns)?;
                    previous_ns = event.timestamp_ns;
                }
                Ok(events)
            });
        let events = batches.flat_map(|batch| {
            let (events, error) = match batch {
                Ok(events) => (events, None),
                Err(error) => (Vec::new(), Some(error)),
            };
            events.into_iter().map(Ok).chain(error.map(Err))
        });
        Ok((first_redraw, events))
    }

    pub fn seek(&self, timestamp_ns: u64) -> io::Result<SeekResult> {
        let timestamp_ns = timestamp_ns.min(self.header.duration_ns);
        let next = self.index.partition_point(|entry| entry.0 <= timestamp_ns);
        let keyframe = self.index[next - 1];
        let end = self
            .index
            .get(next)
            .map_or(self.footer_offset, |entry| entry.1 as usize);
        let mut chunks = &self.file[keyframe.1 as usize..end];
        let (header, frame) = take_chunk(&mut chunks)?;
        let mut shadow = Shadow::from_snapshot(unpack(&decompress(&header, frame)?)?)?;
        let mut previous_ns = keyframe.0;
        'chunks: while !chunks.is_empty() {
            let (header, frame) = take_chunk(&mut chunks)?;
            if header.is_keyframe
                || header.timestamp_ns < previous_ns
                || header.timestamp_ns > self.header.duration_ns
            {
                return Err(invalid_data("unexpected replay delta chunk"));
            }
            if header.timestamp_ns > timestamp_ns {
                break;
            }
            let events: Vec<TimedEvent> = unpack(&decompress(&header, frame)?)?;
            check_delta_start(&header, &events)?;
            for event in events {
                check_event_time(&event, previous_ns, self.header.duration_ns)?;
                if event.timestamp_ns > timestamp_ns {
                    break 'chunks;
                }
                previous_ns = event.timestamp_ns;
                shadow.apply(event.event)?;
            }
        }
        Ok(SeekResult {
            timestamp_ns,
            snapshot: shadow.snapshot(),
        })
    }
}

fn check_delta_start(header: &ChunkHeader, events: &[TimedEvent]) -> io::Result<()> {
    if events.first().map(|event| event.timestamp_ns) != Some(header.timestamp_ns) {
        return Err(invalid_data(
            "replay delta start does not match chunk timestamp",
        ));
    }
    Ok(())
}

fn check_event_time(event: &TimedEvent, previous_ns: u64, duration_ns: u64) -> io::Result<()> {
    if event.timestamp_ns < previous_ns || event.timestamp_ns > duration_ns {
        return Err(invalid_data("unordered replay events"));
    }
    Ok(())
}

fn file_offset(offset: u64, limit: usize) -> io::Result<usize> {
    usize::try_from(offset)
        .ok()
        .filter(|&offset| offset < limit)
        .ok_or_else(|| invalid_data("replay file offset outside its section"))
}

fn take_chunk<'a>(chunks: &mut &'a [u8]) -> io::Result<(ChunkHeader, &'a [u8])> {
    let (header, rest) = chunks
        .split_at_checked(CHUNK_HEADER_SIZE)
        .ok_or_else(|| invalid_data("truncated replay chunk header"))?;
    let header = ChunkHeader::decode(header)?;
    let (frame, rest) = rest
        .split_at_checked(header.compressed_size as usize)
        .ok_or_else(|| invalid_data("truncated compressed replay chunk"))?;
    *chunks = rest;
    Ok((header, frame))
}

fn decompress(header: &ChunkHeader, frame: &[u8]) -> io::Result<Vec<u8>> {
    let expected = header.uncompressed_size as usize;
    let bytes = zstd::bulk::decompress(frame, expected)?;
    if bytes.len() != expected {
        return Err(invalid_data(
            "decoded replay chunk size does not match header",
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::protocol::{Buffer, CursorPosition, Event, PushEvent, Snapshot};
    use crate::recorder::Recording;

    #[tokio::test]
    async fn seeks_forward_and_backward_across_keyframes_and_equal_timestamps() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("test.nvimreplay");
        let metadata = EditorMetadata {
            colorscheme: Some("habamax".into()),
            ..Default::default()
        };
        let snapshot = Snapshot {
            buffers: BTreeMap::from([(
                7,
                Buffer {
                    path: Some("edit.rs".into()),
                    filetype: Some("rust".into()),
                    lines: vec!["é\r".into(), "".into()],
                },
            )]),
            active_buffer: Some(7),
            active_window: Some(9),
            ..Default::default()
        };
        let recording = Recording::start(path.clone(), metadata.clone(), snapshot, None)
            .await
            .unwrap();
        let edit = |firstline, lastline, line: &str| Event::BufLines {
            buffer_id: 7,
            firstline,
            lastline,
            new_lines: vec![line.into()],
        };
        let keyframe = 10_000_000_000;
        for _ in 0..(5 * 512 - 2) {
            recording
                .push(
                    PushEvent {
                        timestamp_ns: Some(0),
                        event: Event::KeyPress {
                            key: "ui_redraw".into(),
                        },
                    },
                    false,
                )
                .await
                .unwrap();
        }
        for (timestamp_ns, event) in [
            (1, edit(1, 2, "β\0")),
            (keyframe, edit(0, 1, "new")),
            (keyframe, edit(2, 2, "tail")),
            (
                keyframe + 5,
                Event::CursorMoved {
                    window_id: 9,
                    buffer_id: Some(7),
                    row: 3,
                    col: 2,
                },
            ),
        ] {
            recording
                .push(
                    PushEvent {
                        timestamp_ns: Some(timestamp_ns),
                        event,
                    },
                    false,
                )
                .await
                .unwrap();
        }
        let info = recording.stop().await.unwrap().replay;
        assert_eq!(info.keyframes, [0, keyframe]);
        assert_eq!(info.metadata, metadata);

        let player = Player::open(&path).unwrap();
        assert_eq!(player.info(), info);
        assert_eq!(
            player.seek(keyframe - 1).unwrap().snapshot.buffers[&7].lines,
            ["é\r", "β\0"]
        );
        assert_eq!(
            player.seek(keyframe).unwrap().snapshot.buffers[&7].lines,
            ["new", "β\0", "tail"]
        );
        assert_eq!(
            player.seek(0).unwrap().snapshot.buffers[&7].lines,
            ["é\r", ""]
        );
        let end = player.seek(u64::MAX).unwrap();
        assert_eq!(end.timestamp_ns, keyframe + 5);
        assert_eq!(end.snapshot.cursors[&9], CursorPosition { row: 3, col: 2 });

        let (first_redraw, events) = player.export_events().unwrap();
        assert!(first_redraw.is_none());
        let mut events = events.map(Result::unwrap).peekable();
        let mut shadow = player.initial_editor().unwrap();
        for timestamp in [0, 1, keyframe - 1, keyframe, keyframe + 5] {
            while events
                .peek()
                .is_some_and(|event| event.timestamp_ns <= timestamp)
            {
                shadow.apply(events.next().unwrap().event).unwrap();
            }
            assert_eq!(shadow.snapshot(), player.seek(timestamp).unwrap().snapshot);
        }
        assert!(events.next().is_none());

        // Changing the source cannot invalidate a player that already opened it.
        let length = fs::metadata(&path).unwrap().len();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(length - 1)
            .unwrap();
        assert!(Player::open(&path).is_err());
        assert_eq!(player.seek(u64::MAX).unwrap(), end);
    }

    #[tokio::test]
    async fn streams_visual_deltas_without_time_based_keyframes() {
        use crate::renderer::headless_nvim::Grid;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("screen.nvimreplay");
        let recording = Recording::start(
            path.clone(),
            EditorMetadata::default(),
            Snapshot::default(),
            None,
        )
        .await
        .unwrap();
        recording
            .push(
                PushEvent {
                    timestamp_ns: Some(0),
                    event: Event::KeyPress {
                        key: "before".into(),
                    },
                },
                true,
            )
            .await
            .unwrap();
        let first = rmpv::ext::to_value([("grid_resize", (1, 2, 1))]).unwrap();
        let deltas = [
            (1, first),
            (
                10_000_000_000,
                rmpv::ext::to_value([("grid_line", (1, 0, 0, [("A", 0)]))]).unwrap(),
            ),
            (
                10_100_000_000,
                rmpv::ext::to_value([("grid_line", (1, 0, 1, [("B", 0)]))]).unwrap(),
            ),
        ];
        for (time, mut events) in deltas {
            let Value::Array(batch) = &mut events else {
                unreachable!()
            };
            batch.push(Value::Array(vec!["flush".into()]));
            recording
                .push(
                    PushEvent {
                        timestamp_ns: Some(time),
                        event: Event::UiRedraw { events },
                    },
                    true,
                )
                .await
                .unwrap();
        }
        recording
            .push(
                PushEvent {
                    timestamp_ns: Some(10_100_000_000),
                    event: Event::KeyPress {
                        key: "Ctrl+W".into(),
                    },
                },
                true,
            )
            .await
            .unwrap();
        recording.stop().await.unwrap();

        let player = Player::open(&path).unwrap();
        assert_eq!(player.info().keyframes, [0]);
        let mut grid = Grid::default();
        let (first_redraw, mut updates) = player.export_events().unwrap();
        let keypress = updates.next().unwrap().unwrap();
        assert!(matches!(keypress.event, Event::KeyPress { key } if key == "before"));
        for i in 0..3 {
            let Event::UiRedraw { events } = updates.next().unwrap().unwrap().event else {
                panic!("expected redraw");
            };
            if i == 0 {
                assert_eq!(first_redraw.as_ref(), Some(&events));
            }
            grid.apply_redraw(&events).unwrap();
            assert!(grid.complete());
        }
        let screen: String = grid.cells().iter().map(|cell| cell.text.as_ref()).collect();
        assert_eq!(screen, "AB");
        let keypress = updates.next().unwrap().unwrap();
        assert_eq!(keypress.timestamp_ns, 10_100_000_000);
        assert!(matches!(keypress.event, Event::KeyPress { key } if key == "Ctrl+W"));
        assert!(updates.next().is_none());
        assert!(player.seek(u64::MAX).unwrap().snapshot.buffers.is_empty());
    }

    #[tokio::test]
    async fn event_count_triggers_keyframes_even_at_one_timestamp() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("test.nvimreplay");
        let recording = Recording::start(
            path.clone(),
            EditorMetadata::default(),
            Snapshot::default(),
            None,
        )
        .await
        .unwrap();
        for i in 0..(5 * 512 + 1) {
            recording
                .push(
                    PushEvent {
                        timestamp_ns: Some(1),
                        event: Event::CursorMoved {
                            window_id: 1,
                            buffer_id: None,
                            row: i + 1,
                            col: 0,
                        },
                    },
                    false,
                )
                .await
                .unwrap();
        }
        assert_eq!(recording.stop().await.unwrap().replay.keyframes, [0, 1]);
        let player = Player::open(&path).unwrap();
        assert!(player.seek(0).unwrap().snapshot.cursors.is_empty());
        assert_eq!(
            player.seek(1).unwrap().snapshot.cursors[&1].row,
            5 * 512 + 1
        );
    }

    #[tokio::test]
    async fn large_deltas_trigger_a_keyframe_and_survive_the_export_cache() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("large.nvimreplay");
        let recording = Recording::start(
            path.clone(),
            EditorMetadata::default(),
            Snapshot::default(),
            None,
        )
        .await
        .unwrap();
        let key = "x".repeat(4 * 1024 * 1024);
        for timestamp in [1, 2] {
            recording
                .push(
                    PushEvent {
                        timestamp_ns: Some(timestamp),
                        event: Event::KeyPress { key: key.clone() },
                    },
                    true,
                )
                .await
                .unwrap();
        }
        assert_eq!(recording.stop().await.unwrap().replay.keyframes, [0, 2]);
        let player = Player::open(&path).unwrap();
        let (first_redraw, mut updates) = player.export_events().unwrap();
        assert!(first_redraw.is_none());
        for timestamp in [1, 2] {
            let update = updates.next().unwrap().unwrap();
            assert_eq!(update.timestamp_ns, timestamp);
            assert!(matches!(update.event, Event::KeyPress { key: value } if value == key));
        }
        assert!(updates.next().is_none());
    }
}
