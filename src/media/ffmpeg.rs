//! ffmpeg / ffprobe implementations.

#![cfg_attr(windows, allow(dead_code))]

use crate::media::meta::{secs_to_ms, Lookup};
use crate::media::process::run;
use image::RgbImage;
use std::path::Path;
use std::process::Command;

/// Per-thread state; nothing is needed because the work happens in child processes.
pub struct ThreadGuard;

pub fn init_thread() -> ThreadGuard {
    ThreadGuard
}

pub fn duration_ms(path: &Path) -> Option<u32> {
    let out = run(Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=duration"])
        .args(["-of", "default=noprint_wrappers=1:nokey=1"])
        .arg(path))?;
    secs_to_ms(&String::from_utf8_lossy(&out))
}

/// Grabs the frame at 10 % of the duration (or the first frame if it is
/// unknown), scaled to `width`.
pub fn thumbnail(path: &Path, width: u32, duration: Lookup) -> Option<RgbImage> {
    let duration = match duration {
        Lookup::Found(ms) => ms,
        Lookup::Failed => 0,
        Lookup::NotTried => duration_ms(path).unwrap_or(0),
    };
    let at = format!("{:.3}", f64::from(duration) / 10_000.0);
    let raw = run(Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-ss", &at, "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-vf", &format!("scale={width}:-2")])
        .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"]))?;
    let row = width as usize * 3;
    if raw.is_empty() || raw.len() % row != 0 {
        return None;
    }
    let height = u32::try_from(raw.len() / row).ok()?;
    RgbImage::from_raw(width, height, raw)
}
