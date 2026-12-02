use std::fs;
use std::process::{Command, Stdio};

use super::ffmpeg_command;

pub(super) struct HardwareEncoder {
    args: &'static [&'static str],
    device: Option<String>,
}

impl HardwareEncoder {
    pub(super) fn detect(width: u32, height: u32, fps: u32) -> Option<Self> {
        if !cfg!(any(target_os = "linux", target_os = "windows")) {
            return None;
        }

        let supports = |encoder: &Self| encoder.can_encode(width, height, fps);
        let nvenc = Self {
            args: &[
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p4",
                "-rc",
                "constqp",
                "-qp",
                "18",
            ],
            device: None,
        };
        if supports(&nvenc) {
            return Some(nvenc);
        }

        if cfg!(target_os = "windows") {
            return [
                Self {
                    args: &[
                        "-c:v", "h264_amf", "-rc", "cqp", "-qp_i", "18", "-qp_p", "18",
                    ],
                    device: None,
                },
                Self {
                    args: &["-c:v", "h264_qsv", "-global_quality", "18"],
                    device: Some("qsv=replay:hw".into()),
                },
            ]
            .into_iter()
            .find(supports);
        }

        let mut devices: Vec<_> = fs::read_dir("/dev/dri")
            .ok()?
            .filter_map(Result::ok)
            .filter_map(|entry| {
                entry
                    .file_name()
                    .to_str()?
                    .strip_prefix("renderD")?
                    .parse::<u32>()
                    .ok()
            })
            .collect();
        devices.sort_unstable();
        devices
            .into_iter()
            .map(|node| Self {
                args: &["-c:v", "h264_vaapi", "-qp", "18"],
                device: Some(format!("vaapi=replay:/dev/dri/renderD{node}")),
            })
            .find(supports)
    }

    pub(super) fn set_device(&self, ffmpeg: &mut Command) {
        if let Some(device) = &self.device {
            ffmpeg.args(["-init_hw_device", device, "-filter_hw_device", "replay"]);
        }
    }

    pub(super) fn set_output(&self, ffmpeg: &mut Command, fps: u32) {
        let mut filters = format!("format=nv12,fps={fps}");
        if self.device.is_some() {
            filters.push_str(",hwupload=extra_hw_frames=32");
        }
        ffmpeg.args(self.args).args(["-vf", &filters]);
    }

    fn can_encode(&self, width: u32, height: u32, fps: u32) -> bool {
        // An encoder can be present in FFmpeg without a usable GPU or driver.
        let mut ffmpeg = ffmpeg_command();
        self.set_device(&mut ffmpeg);
        ffmpeg.args([
            "-f",
            "lavfi",
            "-i",
            &format!("color=s={width}x{height}:r={fps}:d=1"),
        ]);
        self.set_output(&mut ffmpeg, fps);
        ffmpeg
            .args([
                "-frames:v",
                "1",
                "-abort_on",
                "empty_output",
                "-f",
                "null",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires FFmpeg on PATH"]
    fn probe_requires_a_successful_encode() {
        let mut encoder = HardwareEncoder {
            args: &["-c:v", "libx264"],
            device: None,
        };
        assert!(encoder.can_encode(64, 64, 60));
        encoder.device = Some("missing_device_type=replay".into());
        assert!(!encoder.can_encode(64, 64, 60));
    }
}
