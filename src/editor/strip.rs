//! The timeline's thumbnail strip: one frame per cell across the track, made by
//! ffmpeg at the cells' exact pixel size (so the renderer copies them unscaled)
//! and cached as WebP next to the thumbnails.
//!
//! Frames are extracted in small batches, one ffmpeg call each (one input per
//! frame, as for the hover strip), and every finished batch is shown at once, so
//! the strip fills in from the left instead of appearing after the slowest frame.

use crate::media::preview::{probe_duration, prune, CACHE_LIMIT};
use crate::media::process::run_cancellable;
use crate::media::thumbs::{cache_key, save_webp};
use crossbeam_channel::Receiver;
use egui::ColorImage;
use image::RgbImage;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Frames per ffmpeg call.
pub const BATCH: usize = 6;
/// Concurrent ffmpeg calls.
const PARALLEL: usize = 2;
/// No frame is taken closer to the end than this, so every seek yields one.
const END_MARGIN: f64 = 0.25;

/// What strip to make: the clip version and the cell layout in pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct StripSpec {
    pub path: PathBuf,
    pub size: u64,
    pub mtime: i64,
    /// Seconds; probed when unknown (0).
    pub duration: f64,
    pub cells: usize,
    pub cell_w: u32,
    pub cell_h: u32,
}

impl StripSpec {
    /// Same layout (the duration aside).
    pub fn same_layout(&self, other: &StripSpec) -> bool {
        self.path == other.path
            && (self.size, self.mtime) == (other.size, other.mtime)
            && (self.cells, self.cell_w, self.cell_h) == (other.cells, other.cell_w, other.cell_h)
    }

    pub fn width(&self) -> usize {
        self.cells * self.cell_w as usize
    }
}

/// Cache file for a strip: the thumbnail key plus the layout. The `-strip.webp`
/// suffix puts it under the hover strips' size limit.
pub fn cache_path(dir: &Path, spec: &StripSpec) -> PathBuf {
    let key = cache_key(&spec.path, spec.size, spec.mtime);
    dir.join(format!(
        "{key:016x}-tl{}x{}x{}-strip.webp",
        spec.cells, spec.cell_w, spec.cell_h
    ))
}

/// Number of cells for a track `width` points wide: about one per 100 points.
pub fn cell_count(width: f32) -> usize {
    ((width / 100.0).round() as usize).clamp(4, 40)
}

/// Seek time of each cell: its centre, kept clear of the end.
pub fn cell_times(duration: f64, cells: usize) -> Vec<f64> {
    let last = (duration - END_MARGIN).max(0.0);
    (0..cells)
        .map(|i| (duration * (i as f64 + 0.5) / cells as f64).min(last))
        .collect()
}

/// One ffmpeg call extracting a frame at each of `times`, scaled and cropped to
/// fill `w` x `h`, side by side, as raw RGB on stdout.
pub fn batch_args(path: &Path, times: &[f64], w: u32, h: u32) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-nostdin", "-v", "error"].map(Into::into).into();
    for t in times {
        let t = format!("{t:.3}");
        for a in ["-threads", "2", "-ss", &t, "-i"] {
            args.push(a.into());
        }
        args.push(path.as_os_str().to_owned());
    }
    let mut graph = String::new();
    for i in 0..times.len() {
        graph.push_str(&format!(
            "[{i}:v:0]scale={w}:{h}:force_original_aspect_ratio=increase,crop={w}:{h},setsar=1[f{i}];"
        ));
    }
    if times.len() > 1 {
        for i in 0..times.len() {
            graph.push_str(&format!("[f{i}]"));
        }
        graph.push_str(&format!("hstack=inputs={}[strip]", times.len()));
    } else {
        graph.push_str("[f0]null[strip]");
    }
    for a in [
        "-filter_complex",
        &graph,
        "-map",
        "[strip]",
        "-frames:v",
        "1",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "-",
    ] {
        args.push(a.into());
    }
    args
}

/// A finished part of the strip: `image` goes at pixel column `x`.
pub struct Piece {
    pub x: usize,
    pub image: ColorImage,
}

/// Strip generation in the background. Dropping it cancels.
pub struct StripLoader {
    pub spec: StripSpec,
    pieces: Receiver<Piece>,
    cancel: Arc<AtomicBool>,
}

impl StripLoader {
    /// Starts loading `spec` from the cache in `dir` or making it.
    pub fn start(dir: PathBuf, spec: StripSpec, ctx: egui::Context) -> Self {
        let (tx, pieces) = crossbeam_channel::unbounded();
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let (spec, cancel) = (spec.clone(), cancel.clone());
            std::thread::Builder::new()
                .name("timeline".into())
                .spawn(move || {
                    make(&dir, spec, &cancel, &mut |piece| {
                        let _ = tx.send(piece);
                        ctx.request_repaint();
                    })
                })
                .expect("spawn timeline thread");
        }
        Self {
            spec,
            pieces,
            cancel,
        }
    }

    /// Pieces finished since the last call.
    pub fn take(&self) -> Vec<Piece> {
        self.pieces.try_iter().collect()
    }
}

impl Drop for StripLoader {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

fn to_color(img: &RgbImage) -> ColorImage {
    let size = [img.width() as usize, img.height() as usize];
    ColorImage::from_rgb(size, img.as_raw())
}

fn make(dir: &Path, mut spec: StripSpec, cancel: &AtomicBool, send: &mut dyn FnMut(Piece)) {
    let out = cache_path(dir, &spec);
    if let Some(img) = std::fs::read(&out)
        .ok()
        .and_then(|b| image::load_from_memory_with_format(&b, image::ImageFormat::WebP).ok())
        .map(|i| i.to_rgb8())
        .filter(|i| i.width() as usize == spec.width() && i.height() == spec.cell_h)
    {
        send(Piece {
            x: 0,
            image: to_color(&img),
        });
        return;
    }
    if spec.duration <= 0.0 {
        match probe_duration(&spec.path, Some(cancel)) {
            Ok(ms) => spec.duration = f64::from(ms) / 1000.0,
            Err(_) => return,
        }
    }
    let times = cell_times(spec.duration, spec.cells);
    let (w, h) = (spec.cell_w, spec.cell_h);
    let batches: Vec<(usize, &[f64])> = times
        .chunks(BATCH)
        .enumerate()
        .map(|(i, t)| (i * BATCH, t))
        .collect();
    let mut full = RgbImage::new(spec.width() as u32, h);
    let mut complete = true;
    for group in batches.chunks(PARALLEL) {
        let results: Vec<(usize, Option<RgbImage>)> = std::thread::scope(|s| {
            let handles: Vec<_> = group
                .iter()
                .map(|&(first, t)| {
                    let path = &spec.path;
                    s.spawn(move || {
                        let args = batch_args(path, t, w, h);
                        let raw = run_cancellable(Command::new("ffmpeg").args(args), Some(cancel));
                        let img = raw
                            .ok()
                            .and_then(|raw| RgbImage::from_raw(w * t.len() as u32, h, raw));
                        (first, img)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or((0, None)))
                .collect()
        });
        for (first, img) in results {
            let Some(img) = img else {
                complete = false;
                continue;
            };
            let x = first * w as usize;
            image::imageops::replace(&mut full, &img, x as i64, 0);
            send(Piece {
                x,
                image: to_color(&img),
            });
        }
        if cancel.load(Ordering::Relaxed) {
            return;
        }
    }
    if complete && save_webp(&full, &out).is_ok() {
        prune(dir, CACHE_LIMIT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> StripSpec {
        StripSpec {
            path: PathBuf::from("/videos/Game/clip.mp4"),
            size: 1000,
            mtime: 1_700_000_000,
            duration: 30.0,
            cells: 12,
            cell_w: 160,
            cell_h: 90,
        }
    }

    #[test]
    fn layout() {
        assert_eq!(cell_count(100.0), 4);
        assert_eq!(cell_count(1180.0), 12);
        assert_eq!(cell_count(10_000.0), 40);
        let t = cell_times(30.0, 3);
        assert_eq!(t, [5.0, 15.0, 25.0]);
        let short = cell_times(1.0, 2);
        assert_eq!(short, [0.25, 0.75]);
        assert_eq!(cell_times(0.0, 2), [0.0, 0.0]);
        assert_eq!(spec().width(), 1920);
    }

    #[test]
    fn cache_names() {
        let p = cache_path(Path::new("cache"), &spec());
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("55806de28c3709d9-tl12x160x90"), "{name}");
        assert!(name.ends_with("-strip.webp"));
        let mut other = spec();
        other.cell_w = 150;
        assert_ne!(cache_path(Path::new("cache"), &other), p);
        // The duration is not part of the name.
        other = spec();
        other.duration = 31.0;
        assert_eq!(cache_path(Path::new("cache"), &other), p);
        assert!(spec().same_layout(&other));
    }

    #[test]
    fn arguments() {
        let args: Vec<String> = batch_args(Path::new("a b.mp4"), &[1.0, 2.5], 96, 54)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args[3..9],
            ["-threads", "2", "-ss", "1.000", "-i", "a b.mp4"]
        );
        assert_eq!(args[12], "2.500");
        assert_eq!(args[15], "-filter_complex");
        assert_eq!(
            args[16],
            "[0:v:0]scale=96:54:force_original_aspect_ratio=increase,crop=96:54,setsar=1[f0];\
             [1:v:0]scale=96:54:force_original_aspect_ratio=increase,crop=96:54,setsar=1[f1];\
             [f0][f1]hstack=inputs=2[strip]"
        );
        assert_eq!(args[args.len() - 1], "-");
        let one: Vec<String> = batch_args(Path::new("a.mp4"), &[1.0], 96, 54)
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(one[10].ends_with("[f0]null[strip]"), "{}", one[10]);
    }

    #[test]
    fn missing_clip_makes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = spec();
        s.path = dir.path().join("missing.mp4");
        let mut pieces = 0;
        make(dir.path(), s, &AtomicBool::new(false), &mut |_| pieces += 1);
        assert_eq!(pieces, 0);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
