use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use tempfile::TempDir;

use super::rasterizer::RgbaFrame;
use super::rgba_pipe;

mod hardware;

use hardware::HardwareEncoder;

/// Streams timestamped RGBA frames to FFmpeg for constant-rate output.
pub struct VideoEncoder {
    child: Child,
    destination: PathBuf,
    scratch: TempDir,
    width: u32,
    height: u32,
    frame_bytes: usize,
    fps: u32,
    next_frame: u64,
}

impl VideoEncoder {
    /// Create an H.264 MP4 or a lossless FFV1 Matroska file. Existing files are protected.
    pub fn spawn(path: &Path, width: u32, height: u32, fps: u32) -> io::Result<Self> {
        let frame_bytes = usize::try_from(u64::from(width) * u64::from(height))
            .ok()
            .and_then(|pixels| pixels.checked_mul(4))
            .filter(|&bytes| (1..=i32::MAX as usize - 4).contains(&bytes) && fps != 0)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid frame size or rate")
            })?;
        let is_mp4 = match path.extension().and_then(|ext| ext.to_str()) {
            Some(ext) if ext.eq_ignore_ascii_case("mp4") => true,
            Some(ext) if ext.eq_ignore_ascii_case("mkv") => false,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "video output must end in .mp4 or .mkv",
                ));
            }
        };
        let destination = std::path::absolute(path)?;
        if destination.try_exists()? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "video output already exists",
            ));
        }
        let parent = destination.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "video output has no parent directory",
            )
        })?;
        let scratch = tempfile::Builder::new()
            .prefix(".replay-render-")
            .tempdir_in(parent)?;
        let even_dimensions = width.is_multiple_of(2) && height.is_multiple_of(2);
        let hardware = if is_mp4 && even_dimensions {
            HardwareEncoder::detect(width, height, fps)
        } else {
            None
        };
        let mut ffmpeg = ffmpeg_command();
        if let Some(encoder) = &hardware {
            encoder.set_device(&mut ffmpeg);
        }
        ffmpeg.args(["-f", "matroska", "-i", "pipe:0"]);
        if is_mp4 {
            if let Some(encoder) = hardware {
                encoder.set_output(&mut ffmpeg, fps);
            } else {
                let pixel_format = if even_dimensions {
                    "yuv420p"
                } else {
                    "yuv444p"
                };
                ffmpeg.args([
                    "-c:v",
                    "libx264",
                    "-preset",
                    "veryfast",
                    "-pix_fmt",
                    pixel_format,
                    "-crf",
                    "16",
                    "-vf",
                    &format!("format={pixel_format},fps={fps}"),
                ]);
            }
            ffmpeg.args(["-movflags", "+faststart", "-f", "mp4"]);
        } else {
            ffmpeg.args([
                "-c:v",
                "ffv1",
                "-pix_fmt",
                "bgra",
                "-f",
                "matroska",
                "-vf",
                &format!("format=bgra,fps={fps}"),
            ]);
        }
        let child = ffmpeg
            .arg(scratch.path().join("video"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        let mut encoder = Self {
            child,
            destination,
            scratch,
            width,
            height,
            frame_bytes,
            fps,
            next_frame: 0,
        };
        let stdin =
            encoder.child.stdin.as_mut().ok_or_else(|| {
                io::Error::new(io::ErrorKind::BrokenPipe, "FFmpeg stdin unavailable")
            })?;
        rgba_pipe::write_header(stdin, width, height, fps)?;
        Ok(encoder)
    }

    pub fn write_frame(&mut self, frame: RgbaFrame<'_>, force_packet: bool) -> io::Result<()> {
        if (frame.width, frame.height) != (self.width, self.height)
            || frame.pixels.len() != self.frame_bytes
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "RGBA frame size mismatch",
            ));
        }
        let stdin = self
            .child
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "FFmpeg stdin closed"))?;
        // Forced packets let FFmpeg advance through still frames during capture and at EOF.
        if (!frame.reused || self.next_frame == 0 || force_packet)
            && let Err(error) =
                rgba_pipe::write_frame(stdin, frame.pixels, self.next_frame, self.fps)
        {
            self.child.stdin.take();
            return Err(error);
        }
        self.next_frame += 1;
        Ok(())
    }

    /// Close the input stream and wait for FFmpeg to finalize the container.
    pub fn finish(mut self) -> io::Result<()> {
        let stream_closed_early = self.child.stdin.take().is_none();
        let status = self.child.wait()?;
        if !status.success() {
            return Err(io::Error::other(format!("FFmpeg exited with {status}")));
        }
        if stream_closed_early {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "FFmpeg input stream failed",
            ));
        }
        if self.next_frame == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no video frames written",
            ));
        }
        // Publish only a finalized video, without replacing an export from another process.
        fs::hard_link(self.scratch.path().join("video"), &self.destination)
    }
}

fn ffmpeg_command() -> Command {
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-n",
        "-xerror",
    ]);
    ffmpeg
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        super::reap_child(&mut self.child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires FFmpeg on PATH"]
    fn sparse_frames_preserve_every_output_frame() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("replay.mkv");
        let first = [0x12, 0x34, 0xff, 0xe0].repeat(4);
        let second = [0x80, 0xff, 0x34, 0xff].repeat(4);
        let mut encoder = VideoEncoder::spawn(&path, 2, 2, 60)?;
        for index in 0..93 {
            encoder.write_frame(
                RgbaFrame {
                    width: 2,
                    height: 2,
                    pixels: if index < 61 { &first } else { &second },
                    reused: index != 0 && index != 61,
                },
                index == 92,
            )?;
        }
        encoder.finish()?;

        let decoded = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args([
                "-pix_fmt",
                "rgba",
                "-fps_mode",
                "passthrough",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()?;
        assert!(decoded.status.success());
        let mut expected = first.repeat(61);
        expected.extend(second.repeat(32));
        assert_eq!(decoded.stdout, expected);
        Ok(())
    }
}
