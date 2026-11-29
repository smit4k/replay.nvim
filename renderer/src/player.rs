use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

use memmap2::Mmap;
use rmpv::Value;
use serde::Serialize;

use crate::protocol::{
    CHUNK_HEADER_SIZE, ChunkHeader, EditorMetadata, Event, HEADER_SIZE, Header, ReplayInfo,
    SeekEntry, SeekResult, Snapshot, TimedEvent, field, invalid_data, unpack,
};
use crate::recorder::Shadow;

#[derive(PartialEq, Serialize)]
pub(crate) struct EditorFrame {
    pub lines: Vec<String>,
    pub row: u64,
    pub col: u64,
    pub topline: Option<u64>,
    #[serde(skip)]
    pub filetype: Option<String>,
    #[serde(skip)]
    pub path: Option<String>,
    #[serde(skip)]
    pub buffer_id: Option<u64>,
}

impl From<Snapshot> for EditorFrame {
    fn from(mut snapshot: Snapshot) -> Self {
        let cursor = snapshot
            .active_window
            .and_then(|id| snapshot.cursors.get(&id));
        let topline = snapshot.active_window.and_then(|id| {
            let windows = field(snapshot.layout.as_ref()?, "windows")?.as_array()?;
            let window = windows
                .iter()
                .find(|window| field(window, "win").and_then(Value::as_u64) == Some(id))?;
            field(window, "topline")?.as_u64()
        });
        let buffer = snapshot
            .active_buffer
            .and_then(|id| snapshot.buffers.remove(&id));
        let (lines, filetype, path) =
            buffer.map_or_else(Default::default, |buf| (buf.lines, buf.filetype, buf.path));
        Self {
            lines,
            row: cursor.map_or(1, |cursor| cursor.row),
            col: cursor.map_or(0, |cursor| cursor.col),
            topline,
            filetype,
            path,
            buffer_id: snapshot.active_buffer,
        }
    }
}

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

    /// Redraws and keystrokes are streamed in order, independently of editor keyframes.
    pub fn visual_events(&self) -> impl Iterator<Item = io::Result<TimedEvent>> + '_ {
        let mut chunks = &self.file[self.index[0].1 as usize..self.footer_offset];
        let mut events = Vec::<TimedEvent>::new().into_iter();
        let mut previous_ns = 0;
        std::iter::from_fn(move || {
            loop {
                for timed in events.by_ref() {
                    if matches!(timed.event, Event::UiRedraw { .. } | Event::KeyPress { .. }) {
                        if timed.timestamp_ns < previous_ns
                            || timed.timestamp_ns > self.header.duration_ns
                        {
                            return Some(Err(invalid_data(
                                "unordered or out-of-range visual events",
                            )));
                        }
                        previous_ns = timed.timestamp_ns;
                        return Some(Ok(timed));
                    }
                }
                if chunks.is_empty() {
                    return None;
                }
                let next = take_chunk(&mut chunks).and_then(|(header, frame)| {
                    if header.is_keyframe {
                        Ok(Vec::new())
                    } else {
                        unpack(&decompress(&header, frame)?)
                    }
                });
                match next {
                    Ok(chunk) => events = chunk.into_iter(),
                    Err(error) => {
                        chunks = &[];
                        return Some(Err(error));
                    }
                }
            }
        })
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
            if events.first().map(|event| event.timestamp_ns) != Some(header.timestamp_ns) {
                return Err(invalid_data(
                    "replay delta start does not match chunk timestamp",
                ));
            }
            for event in events {
                if event.timestamp_ns < previous_ns || event.timestamp_ns > self.header.duration_ns
                {
                    return Err(invalid_data("unordered replay events"));
                }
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
    async fn streams_visual_deltas_across_semantic_keyframes() {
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
        assert_eq!(player.info().keyframes, [0, 10_000_000_000]);
        let mut grid = Grid::default();
        let mut updates = player.visual_events();
        for _ in 0..3 {
            let Event::UiRedraw { events } = updates.next().unwrap().unwrap().event else {
                panic!("expected redraw");
            };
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
    async fn count_based_chunks_index_keyframes_even_at_one_timestamp() {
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
}
