//! Hover-scrub strip textures for the grid.
//!
//! A strip is requested once the pointer has rested on a card for `DWELL`, so
//! crossing cards or scrolling under a still pointer starts nothing. A background
//! thread reads it from the cache or has ffmpeg make it, then decodes it. Only the
//! latest request is worked on: a newer one, or the pointer leaving the card, kills
//! the running ffmpeg. A strip that cannot be made is not asked for again (after a
//! timeout, not before `RETRY_AFTER`), and the card keeps its thumbnail.

use super::grid::cover_uv;
use crate::media::preview::{self, Outcome, StripJob};
use crate::model::Clip;
use crossbeam_channel::{Receiver, Sender};
use egui::{self, ColorImage, Pos2, Rect, TextureHandle, TextureOptions, Vec2};
use image::imageops::{self, FilterType};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Most strip textures kept alive at once (about 1.8 MB each).
pub const MAX_STRIPS: usize = 4;
/// How long the pointer must rest on a card before its strip is requested.
pub const DWELL: Duration = Duration::from_millis(300);
/// A strip whose generation timed out is not requested again before this.
pub const RETRY_AFTER: Duration = Duration::from_secs(30);

struct Request {
    id: u32,
    key: u64,
    job: StripJob,
    max_side: usize,
    cancel: Arc<AtomicBool>,
}

enum Got {
    Image(ColorImage),
    Failed,
    TimedOut,
    Cancelled,
}

struct Done {
    id: u32,
    key: u64,
    got: Got,
}

struct Strip {
    key: u64,
    handle: TextureHandle,
    used: u64,
}

struct Pending {
    id: u32,
    key: u64,
    cancel: Arc<AtomicBool>,
}

pub struct Previews {
    ctx: egui::Context,
    dir: PathBuf,
    /// Started on the first request.
    worker: Option<(Sender<Request>, Receiver<Done>)>,
    strips: HashMap<u32, Strip>,
    /// The request being worked on.
    pending: Option<Pending>,
    /// Cache keys whose strip could not be made.
    failed: HashSet<u64>,
    /// Cache keys whose generation timed out, and when to allow a retry.
    retry_at: HashMap<u64, Instant>,
    /// The card under the pointer and since when.
    dwell: Option<(u32, Instant)>,
    hovered: bool,
    frame: u64,
}

impl Previews {
    /// `dir` is the thumbnail cache directory.
    pub fn new(ctx: egui::Context, dir: PathBuf) -> Self {
        Self {
            ctx,
            dir,
            worker: None,
            strips: HashMap::new(),
            pending: None,
            failed: HashSet::new(),
            retry_at: HashMap::new(),
            dwell: None,
            hovered: false,
            frame: 0,
        }
    }

    /// Uploads finished strips and records failures.
    pub fn begin_frame(&mut self) {
        self.frame += 1;
        self.hovered = false;
        let Some((_, results)) = &self.worker else {
            return;
        };
        let done: Vec<Done> = results.try_iter().collect();
        for d in done {
            if self
                .pending
                .as_ref()
                .is_some_and(|p| (p.id, p.key) == (d.id, d.key))
            {
                self.pending = None;
            }
            let image = match d.got {
                Got::Image(image) => image,
                Got::Failed => {
                    self.failed.insert(d.key);
                    continue;
                }
                Got::TimedOut => {
                    self.retry_at.insert(d.key, Instant::now() + RETRY_AFTER);
                    continue;
                }
                Got::Cancelled => continue,
            };
            let handle =
                self.ctx
                    .load_texture(format!("strip-{}", d.id), image, TextureOptions::LINEAR);
            self.strips.insert(
                d.id,
                Strip {
                    key: d.key,
                    handle,
                    used: self.frame,
                },
            );
            if self.strips.len() > MAX_STRIPS {
                if let Some(oldest) = self.strips.iter().min_by_key(|(_, s)| s.used) {
                    let oldest = *oldest.0;
                    self.strips.remove(&oldest);
                }
            }
        }
    }

    /// The strip of the hovered `clip` if loaded. Requests it once the pointer
    /// has rested on the card for `DWELL`. Call at most once per frame.
    pub fn hover(&mut self, clip: &Clip) -> Option<&TextureHandle> {
        self.hovered = true;
        let now = Instant::now();
        let since = match self.dwell {
            Some((id, since)) if id == clip.id => since,
            _ => {
                self.dwell = Some((clip.id, now));
                now
            }
        };
        let job = StripJob {
            path: clip.path.clone(),
            size: clip.size,
            mtime: clip.mtime,
            duration_ms: clip.duration_ms,
        };
        let key = job.key();
        if self.strips.get(&clip.id).is_some_and(|s| s.key == key) {
            let s = self.strips.get_mut(&clip.id)?;
            s.used = self.frame;
            return Some(&s.handle);
        }
        let busy = self
            .pending
            .as_ref()
            .is_some_and(|p| (p.id, p.key) == (clip.id, key));
        let waiting = self.retry_at.get(&key).is_some_and(|&t| t > now);
        if busy || waiting || self.failed.contains(&key) {
            return None;
        }
        let rested = now - since;
        if rested < DWELL {
            self.ctx.request_repaint_after(DWELL - rested);
            return None;
        }
        self.cancel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.pending = Some(Pending {
            id: clip.id,
            key,
            cancel: cancel.clone(),
        });
        let max_side = self.ctx.input(|i| i.max_texture_side);
        let (requests, _) = self
            .worker
            .get_or_insert_with(|| spawn(&self.ctx, &self.dir));
        // The worker lives as long as `self`; a send can't fail before drop.
        let _ = requests.send(Request {
            id: clip.id,
            key,
            job,
            max_side,
            cancel,
        });
        None
    }

    /// Cancels the pending request if the pointer has left its card.
    pub fn end_frame(&mut self) {
        if !self.hovered {
            self.dwell = None;
        }
        let on_card = self.dwell.map(|(id, _)| id);
        if self.pending.as_ref().is_some_and(|p| Some(p.id) != on_card) {
            self.cancel();
        }
    }

    fn cancel(&mut self) {
        if let Some(p) = self.pending.take() {
            p.cancel.store(true, Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    pub fn has_strip(&self, id: u32) -> bool {
        self.strips.contains_key(&id)
    }
}

impl Drop for Previews {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn spawn(ctx: &egui::Context, dir: &Path) -> (Sender<Request>, Receiver<Done>) {
    let (requests, rx) = crossbeam_channel::unbounded::<Request>();
    let (tx, results) = crossbeam_channel::unbounded();
    let (ctx, dir) = (ctx.clone(), dir.to_path_buf());
    std::thread::Builder::new()
        .name("preview".into())
        .spawn(move || work(&rx, &tx, &dir, &ctx))
        .expect("spawn preview worker");
    (requests, results)
}

fn work(rx: &Receiver<Request>, tx: &Sender<Done>, dir: &Path, ctx: &egui::Context) {
    while let Ok(mut req) = rx.recv() {
        // Only the latest request matters; older ones were cancelled.
        while let Ok(newer) = rx.try_recv() {
            req = newer;
        }
        if req.cancel.load(Ordering::Relaxed) {
            continue;
        }
        let got = match preview::strip(dir, &req.job, Some(&req.cancel)) {
            Outcome::Ready(path) => decode(&path, req.max_side).map_or(Got::Failed, Got::Image),
            Outcome::Failed => Got::Failed,
            Outcome::TimedOut => Got::TimedOut,
            Outcome::Cancelled => Got::Cancelled,
        };
        let done = Done {
            id: req.id,
            key: req.key,
            got,
        };
        if tx.send(done).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

/// Reads a WebP strip, scaled down if it is wider than the GPU allows.
fn decode(path: &Path, max_side: usize) -> Option<ColorImage> {
    let bytes = std::fs::read(path).ok()?;
    let mut rgba = image::load_from_memory_with_format(&bytes, image::ImageFormat::WebP)
        .ok()?
        .to_rgba8();
    let max = u32::try_from(max_side).unwrap_or(u32::MAX).max(1);
    if rgba.width() > max || rgba.height() > max {
        let scale = f64::from(max) / f64::from(rgba.width().max(rgba.height()));
        let w = ((f64::from(rgba.width()) * scale) as u32).max(1);
        let h = ((f64::from(rgba.height()) * scale) as u32).max(1);
        rgba = imageops::resize(&rgba, w, h, FilterType::Triangle);
    }
    let size = [rgba.width() as usize, rgba.height() as usize];
    Some(ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()))
}

/// UV rect of frame `frame` of a strip of `frames` frames (`strip` pixels in all),
/// cropped to fill `target`. Inset by half a texel so neighbours don't bleed in.
pub fn frame_uv(frame: usize, frames: usize, strip: Vec2, target: Vec2) -> Rect {
    let n = frames.max(1) as f32;
    let crop = cover_uv(Vec2::new(strip.x / n, strip.y), target);
    let inset = 0.5 / strip.x.max(1.0);
    let x = |u: f32| (frame as f32 + u) / n;
    Rect::from_min_max(
        Pos2::new(x(crop.min.x) + inset, crop.min.y),
        Pos2::new(x(crop.max.x) - inset, crop.max.y),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_uvs() {
        let strip = Vec2::new(2560.0, 180.0);
        let thumb = Vec2::new(240.0, 135.0);
        let first = frame_uv(0, 8, strip, thumb);
        let inset = 0.5 / 2560.0;
        assert!((first.min.x - inset).abs() < 1e-6);
        assert!((first.max.x - (0.125 - inset)).abs() < 1e-6);
        assert_eq!((first.min.y, first.max.y), (0.0, 1.0));
        let last = frame_uv(7, 8, strip, thumb);
        assert!((last.min.x - (0.875 + inset)).abs() < 1e-6);
        assert!((last.max.x - (1.0 - inset)).abs() < 1e-6);
        // A wider target crops the frame vertically.
        let wide = frame_uv(2, 8, strip, Vec2::new(320.0, 90.0));
        assert!(wide.min.y > 0.2 && wide.max.y < 0.8);
        assert!((wide.min.x - (0.25 + inset)).abs() < 1e-6);
    }

    fn clip(id: u32, path: PathBuf) -> Clip {
        Clip {
            id,
            path,
            group: "G".into(),
            size: 10,
            mtime: 20,
            duration_ms: Some(30_000),
            thumb: crate::model::ThumbState::None,
            is_new: false,
        }
    }

    /// One frame with the pointer on `c` (or off every card).
    fn frame(p: &mut Previews, c: Option<&Clip>) -> bool {
        p.begin_frame();
        let shown = c.is_some_and(|c| p.hover(c).is_some());
        p.end_frame();
        shown
    }

    /// Hovers `c` once per "frame" until `done` or a timeout.
    fn hover(p: &mut Previews, c: &Clip, done: impl Fn(&Previews) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            frame(p, Some(c));
            if done(p) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn cached_strip_is_loaded_and_failures_are_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut p = Previews::new(ctx, dir.path().to_path_buf());

        let cached = clip(1, dir.path().join("cached.mp4"));
        let job = StripJob {
            path: cached.path.clone(),
            size: 10,
            mtime: 20,
            duration_ms: None,
        };
        let strip = image::RgbImage::new(2560, 180);
        crate::media::thumbs::save_webp(&strip, &preview::strip_path(dir.path(), &job)).unwrap();
        hover(&mut p, &cached, |p| p.has_strip(1));
        let size = p.hover(&cached).unwrap().resolution();
        assert!(size == [2560, 180] || size[0] <= p.ctx.input(|i| i.max_texture_side));

        // ffmpeg missing or failing on a nonexistent file: no strip, no retry.
        let missing = clip(2, dir.path().join("missing.mp4"));
        hover(&mut p, &missing, |p| !p.failed.is_empty());
        assert!(!frame(&mut p, Some(&missing)));
        assert!(p.pending.is_none());
        assert!(!p.has_strip(2));
    }

    #[test]
    fn requests_wait_for_the_pointer_to_rest_and_leaving_cancels() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = Previews::new(egui::Context::default(), dir.path().to_path_buf());
        let (a, b) = (clip(1, "a.mp4".into()), clip(2, "b.mp4".into()));

        // Crossing cards quickly starts nothing.
        for c in [&a, &b, &a, &b] {
            frame(&mut p, Some(c));
        }
        frame(&mut p, None);
        assert!(p.worker.is_none() && p.pending.is_none());

        // Resting starts a request; leaving the card cancels it.
        frame(&mut p, Some(&a));
        std::thread::sleep(DWELL);
        frame(&mut p, Some(&a));
        let flag = p.pending.as_ref().expect("requested").cancel.clone();
        assert!(!flag.load(Ordering::Relaxed));
        frame(&mut p, Some(&b));
        assert!(flag.load(Ordering::Relaxed));
        assert!(p.pending.is_none());

        // A timed-out strip is retried only after `RETRY_AFTER`.
        let key = StripJob {
            path: b.path.clone(),
            size: b.size,
            mtime: b.mtime,
            duration_ms: None,
        }
        .key();
        p.retry_at.insert(key, Instant::now() + RETRY_AFTER);
        std::thread::sleep(DWELL);
        frame(&mut p, Some(&b));
        assert!(p.pending.is_none());
        p.retry_at.insert(key, Instant::now());
        frame(&mut p, Some(&b));
        assert_eq!(p.pending.as_ref().map(|p| p.id), Some(2));
    }

    #[test]
    fn decode_scales_to_texture_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.webp");
        image::RgbImage::new(2560, 180).save(&path).unwrap();
        assert_eq!(decode(&path, 8192).unwrap().resolution(), [2560, 180]);
        assert_eq!(decode(&path, 2048).unwrap().resolution(), [2048, 144]);
        assert!(decode(&dir.path().join("missing.webp"), 2048).is_none());
    }
}
