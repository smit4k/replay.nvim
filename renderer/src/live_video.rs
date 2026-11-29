use std::io;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, SyncSender, TrySendError},
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::Deserialize;

use crate::export::{FPS, KeySequence, RenderOptions, frame_timestamp, rasterizer};
use crate::protocol::{Event, TimedEvent, invalid_data};
use crate::renderer::{encoder::VideoEncoder, headless_nvim::Grid, rasterizer::Rasterizer};

const QUEUE_CAPACITY: usize = 32;
const INITIAL_SCREEN_NS: u64 = 2_000_000_000;

#[derive(Deserialize)]
pub(crate) struct LiveOptions {
    pub output: PathBuf,
    #[serde(flatten)]
    render: RenderOptions,
}

pub(crate) enum Update {
    Visual(TimedEvent),
    Tick(u64),
    Finish(u64),
}

pub(crate) struct LiveVideo {
    input: SyncSender<Update>,
    cancelled: Arc<AtomicBool>,
    worker: Option<JoinHandle<io::Result<()>>>,
}

impl LiveVideo {
    pub fn start(options: LiveOptions) -> io::Result<Self> {
        let (input, updates) = mpsc::sync_channel(QUEUE_CAPACITY);
        let cancelled = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancelled);
        let worker = thread::Builder::new()
            .name("replay-video".into())
            .spawn(move || encode(options, updates, &stop))?;
        Ok(Self {
            input,
            cancelled,
            worker: Some(worker),
        })
    }

    pub fn send(&mut self, update: Update) -> io::Result<()> {
        match self.input.try_send(update) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(io::Error::other("live video encoder fell behind")),
            Err(TrySendError::Disconnected(_)) => self
                .join()
                .and(Err(io::Error::other("live video encoder stopped"))),
        }
    }

    pub fn finish(mut self, duration_ns: u64) -> io::Result<()> {
        self.send(Update::Finish(duration_ns))?;
        self.join()
    }

    fn join(&mut self) -> io::Result<()> {
        self.worker
            .take()
            .ok_or_else(|| io::Error::other("live video encoder stopped"))?
            .join()
            .map_err(|_| io::Error::other("live video encoder thread panicked"))?
    }
}

impl Drop for LiveVideo {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

struct Frames<'a> {
    encoder: VideoEncoder,
    rasterizer: Rasterizer,
    grid: Grid,
    keys: KeySequence,
    dirty: bool,
    next_frame: u128,
    cancelled: &'a AtomicBool,
}

impl Frames<'_> {
    // Leave the frame at the boundary pending so equal-timestamp events can still affect it.
    fn advance(&mut self, until: u64, hold: bool) -> io::Result<()> {
        let until = u128::from(until);
        while frame_timestamp(self.next_frame) < until {
            let force = hold && frame_timestamp(self.next_frame + 1) >= until;
            self.write(frame_timestamp(self.next_frame) as u64, force)?;
        }
        Ok(())
    }

    fn write(&mut self, timestamp_ns: u64, force: bool) -> io::Result<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "live video cancelled",
            ));
        }
        let frame = self.rasterizer.render(
            &self.grid,
            Duration::from_secs(1) / FPS,
            self.keys.label_at(timestamp_ns),
            std::mem::take(&mut self.dirty),
        )?;
        self.encoder.write_frame(frame, force)?;
        self.next_frame += 1;
        Ok(())
    }
}

fn encode(
    options: LiveOptions,
    updates: Receiver<Update>,
    cancelled: &AtomicBool,
) -> io::Result<()> {
    if cancelled.load(Ordering::Relaxed) {
        return Ok(());
    }
    let (rasterizer, width, height) = rasterizer(&options.render)?;
    let mut frames = Frames {
        encoder: VideoEncoder::spawn(&options.output, width, height, FPS)?,
        rasterizer,
        grid: Grid::default(),
        keys: KeySequence::default(),
        dirty: false,
        next_frame: 0,
        cancelled,
    };
    let mut prefix_keys = Vec::new();
    let mut previous_ns = 0;
    while let Ok(update) = updates.recv() {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(());
        }
        let timestamp_ns = match &update {
            Update::Visual(event) => event.timestamp_ns,
            Update::Tick(timestamp) | Update::Finish(timestamp) => *timestamp,
        };
        if timestamp_ns < previous_ns {
            return Err(invalid_data("live video timestamps must be nondecreasing"));
        }
        previous_ns = timestamp_ns;
        let ready = frames.grid.complete();
        if !ready && timestamp_ns > INITIAL_SCREEN_NS {
            return Err(invalid_data(
                "live video received no initial screen within two seconds",
            ));
        }
        match update {
            Update::Visual(TimedEvent {
                event: Event::UiRedraw { events },
                ..
            }) => {
                if ready {
                    frames.advance(timestamp_ns, false)?;
                }
                frames.grid.apply_redraw(&events)?;
                if !frames.grid.complete() {
                    return Err(invalid_data("incomplete captured screen"));
                }
                frames.dirty = true;
                // Offline export also uses the first captured screen from time zero.
                for (timestamp, key) in prefix_keys.drain(..) {
                    frames.advance(timestamp, false)?;
                    frames.keys.push(timestamp, key);
                }
            }
            Update::Visual(TimedEvent {
                event: Event::KeyPress { key },
                ..
            }) if options.render.keystrokes && !key.is_empty() => {
                if ready {
                    frames.advance(timestamp_ns, false)?;
                    frames.keys.push(timestamp_ns, key);
                } else if prefix_keys.len() < QUEUE_CAPACITY {
                    prefix_keys.push((timestamp_ns, key));
                } else {
                    return Err(invalid_data(
                        "too many keystrokes before the initial screen",
                    ));
                }
            }
            Update::Tick(_) if ready => frames.advance(timestamp_ns, true)?,
            Update::Finish(_) if ready => {
                frames.advance(timestamp_ns, false)?;
                frames.write(timestamp_ns, true)?;
                return frames.encoder.finish();
            }
            Update::Finish(_) => {
                return Err(invalid_data("live video received no captured screen"));
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stalled_worker_rejects_excess_updates_without_blocking() {
        let (input, _updates) = mpsc::sync_channel(1);
        let mut video = LiveVideo {
            input,
            cancelled: Arc::new(AtomicBool::new(false)),
            worker: None,
        };
        video.send(Update::Tick(0)).unwrap();
        let error = video.send(Update::Tick(1)).unwrap_err();
        assert_eq!(error.to_string(), "live video encoder fell behind");
    }
}
