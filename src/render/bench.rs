//! Grid benchmark for the renderer: the real `Grid` over a synthetic index with
//! generated thumbnails (see `examples/grid_bench.rs`).
//!
//! - `Notch`: one wheel notch (60 points) per measured frame, with a few unmeasured
//!   frames in between for the thumbnails of newly visible cards to load. Measures
//!   the cost of a frame with nearly every thumbnail on screen.
//! - `Paced`: continuous scrolling at 60 frames per second, `PACED_STEP` points per
//!   frame; every frame is measured. Measures the process CPU time per second of
//!   scrolling, thumbnail decoding included.

use super::runner::{FrameTiming, Shell};
use super::Renderer;
use crate::library::Index;
use crate::model::{Clip, LibEvent, ThumbState};
use crate::ui::{grid::Grid, search, UiState, View};
use egui::{Event, MouseWheelUnit, Pos2, TouchPhase, Vec2};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Points scrolled per measured frame in `Notch` mode (one notch at the Windows default).
const STEP: f32 = 60.0;
/// Unmeasured frames between measured ones in `Notch` mode, for thumbnails to load.
const SETTLE: u32 = 4;
/// Points scrolled per frame in `Paced` mode (600 points per second).
const PACED_STEP: f32 = 10.0;
/// Frame interval in `Paced` mode.
const PACE: Duration = Duration::from_micros(16_667);
/// Distinct thumbnail files shared by the synthetic clips.
const THUMB_FILES: usize = 256;

/// Builds an index of `n` clips in 10 groups whose thumbnails are generated
/// 320x180 WebP images in `dir`.
pub fn synthetic_index(n: usize, dir: &Path) -> Index {
    let thumbs = thumbnails(dir);
    let clips = (0..n)
        .map(|i| Clip {
            id: 0,
            path: PathBuf::from(format!("bench/Game {:02}/Clip {i:05}.mp4", i % 10)),
            group: Arc::from(format!("Game {:02}", i % 10)),
            size: 20_000_000 + (i as u64 * 7_919) % 900_000_000,
            mtime: 1_700_000_000 + i as i64 * 3_600,
            duration_ms: Some(5_000 + (i as u32 * 1_237) % 600_000),
            thumb: ThumbState::Ready(thumbs[i % thumbs.len()].clone()),
            is_new: i % 97 == 0,
        })
        .collect();
    let mut index = Index::default();
    index.apply(LibEvent::Scanned(clips));
    index
}

/// Writes (once) and lists the thumbnail files: a colour gradient with a few
/// blocks, so they look like varied frames.
fn thumbnails(dir: &Path) -> Vec<PathBuf> {
    let _ = std::fs::create_dir_all(dir);
    (0..THUMB_FILES)
        .map(|k| {
            let path = dir.join(format!("thumb-{k:03}.webp"));
            if !path.exists() {
                let mut seed = k as u32 * 2_654_435_761 + 1;
                let mut rnd = move || {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    seed
                };
                let a = [rnd() as u8, rnd() as u8, rnd() as u8];
                let b = [rnd() as u8, rnd() as u8, rnd() as u8];
                let blocks: Vec<[u32; 7]> = (0..6)
                    .map(|_| {
                        let (x, y) = (rnd() % 280, rnd() % 150);
                        [
                            x,
                            y,
                            x + 20 + rnd() % 80,
                            y + 10 + rnd() % 50,
                            rnd() % 256,
                            rnd() % 256,
                            rnd() % 256,
                        ]
                    })
                    .collect();
                let img = image::RgbaImage::from_fn(320, 180, |x, y| {
                    for bl in &blocks {
                        if x >= bl[0] && x < bl[2] && y >= bl[1] && y < bl[3] {
                            return image::Rgba([bl[4] as u8, bl[5] as u8, bl[6] as u8, 255]);
                        }
                    }
                    let t = (x + y) as f32 / 500.0;
                    let mix = |i: usize| (a[i] as f32 * (1.0 - t) + b[i] as f32 * t) as u8;
                    image::Rgba([mix(0), mix(1), mix(2), 255])
                });
                let _ = img.save_with_format(&path, image::ImageFormat::WebP);
            }
            path
        })
        .collect()
}

/// How the bench scrolls.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    /// No scrolling: the window stays open for inspection.
    Hold,
    Notch,
    Paced,
}

/// A window with a search box and the grid, like the app.
pub struct GridBench {
    index: Index,
    view: View,
    state: UiState,
    collapsed: HashSet<Arc<str>>,
    grid: Grid,
    mode: Mode,
    /// Measured frames to run.
    frames: usize,
    since_scroll: u32,
    direction: f32,
    offset: f32,
    measuring: bool,
    next_frame: Option<Instant>,
    pub timings: Vec<FrameTiming>,
    /// Every frame since the first measured one.
    pub all: Vec<FrameTiming>,
    /// Process CPU time, wall time and frames (measured or not) since the first
    /// measured frame.
    pub cpu: Duration,
    pub wall: Duration,
    pub frames_since_start: u32,
    start: Option<(Duration, Instant)>,
}

impl GridBench {
    pub fn new(ctx: &egui::Context, clips: usize, mode: Mode, frames: usize) -> Self {
        crate::ui::native::apply_style(ctx);
        if let Some(font) = crate::ui::native::system_font() {
            crate::ui::native::apply_font(ctx, font);
        }
        let dir = std::env::temp_dir().join("replayrack-bench-thumbs");
        let index = synthetic_index(clips, &dir);
        let view = search::build_view(&index.clips, "", Default::default(), None);
        Self {
            index,
            view,
            state: UiState::default(),
            collapsed: HashSet::new(),
            grid: Grid::new(ctx),
            mode,
            frames,
            since_scroll: 0,
            direction: -1.0,
            offset: 0.0,
            measuring: false,
            next_frame: None,
            timings: Vec::new(),
            all: Vec::new(),
            cpu: Duration::ZERO,
            wall: Duration::ZERO,
            frames_since_start: 0,
            start: None,
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let mut query = String::new();
        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut query)
                        .hint_text("Search  /")
                        .desired_width(260.0),
                );
                ui.separator();
                ui.label("Folders");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.weak(format!("{0} / {0} clips", self.index.clips.len()));
                });
            });
            ui.add_space(6.0);
        });
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = self.grid.show(
                ui,
                &self.index,
                &self.view,
                &mut self.state,
                &self.collapsed,
            );
        });
        match self.mode {
            Mode::Hold => {}
            Mode::Notch => ui.ctx().request_repaint(),
            Mode::Paced => {
                let now = Instant::now();
                if self.measuring || self.next_frame.is_none() {
                    let next = self.next_frame.map_or(now, |t| t + PACE).max(now);
                    self.next_frame = Some(next);
                }
                let next = self.next_frame.unwrap_or(now);
                ui.ctx()
                    .request_repaint_after(next.saturating_duration_since(now));
            }
        }
    }

    /// Adds the next scripted input. Returns whether this frame is measured.
    fn script_input(&mut self, raw: &mut egui::RawInput) -> bool {
        let step = match self.mode {
            Mode::Hold => return false,
            Mode::Notch => STEP,
            Mode::Paced => PACED_STEP,
        };
        if self.mode == Mode::Paced {
            // Frames requested in between (thumbnail decoder, egui) get no input.
            let due = self
                .next_frame
                .is_none_or(|t| Instant::now() + Duration::from_millis(1) >= t);
            if !due {
                return false;
            }
        }
        let center = raw
            .screen_rect
            .map_or(Pos2::new(400.0, 400.0), |r| r.center());
        raw.events.push(Event::PointerMoved(center));
        if self.mode == Mode::Notch {
            self.since_scroll += 1;
            if self.since_scroll <= SETTLE {
                return false;
            }
            self.since_scroll = 0;
        }
        // Scroll down, and back up near the end of the synthetic content.
        if self.direction < 0.0 && self.offset > 100_000.0 {
            self.direction = 1.0;
        } else if self.direction > 0.0 && self.offset < step {
            self.direction = -1.0;
        }
        self.offset -= self.direction * step;
        for (phase, delta) in [
            (TouchPhase::Start, 0.0),
            (TouchPhase::Move, self.direction * step),
        ] {
            raw.events.push(Event::MouseWheel {
                unit: MouseWheelUnit::Point,
                delta: Vec2::new(0.0, delta),
                phase,
                source: egui::MouseWheelSource::Wheel,
                modifiers: egui::Modifiers::NONE,
            });
        }
        true
    }

    /// Whether every measured frame has run.
    pub fn done(&self) -> bool {
        self.mode != Mode::Hold && self.timings.len() >= self.frames
    }
}

impl Shell for GridBench {
    fn show(&mut self, ui: &mut egui::Ui) {
        self.ui(ui);
    }

    fn filter_input(&mut self, raw: &mut egui::RawInput) {
        self.measuring = self.script_input(raw);
    }

    fn frame_done(&mut self, timing: &FrameTiming) -> bool {
        if self.measuring {
            self.start
                .get_or_insert_with(|| (process_cpu(), Instant::now()));
            self.timings.push(*timing);
        }
        if let Some((cpu, wall)) = self.start {
            self.all.push(*timing);
            self.cpu = process_cpu().saturating_sub(cpu);
            self.wall = wall.elapsed();
            self.frames_since_start += 1;
        }
        !self.done()
    }
}

/// Renders `frames` measured frames at `width` x `height` pixels without a window.
pub fn offscreen(
    clips: usize,
    (width, height): (usize, usize),
    ppp: f32,
    frames: usize,
    threads: usize,
) -> GridBench {
    let ctx = egui::Context::default();
    let mut bench = GridBench::new(&ctx, clips, Mode::Notch, frames);
    let mut renderer = Renderer::with_threads(threads);
    let mut pixels = vec![0u32; width * height];
    let screen =
        egui::Rect::from_min_size(Pos2::ZERO, Vec2::new(width as f32, height as f32) / ppp);
    let start = Instant::now();
    while !bench.done() {
        let mut raw = egui::RawInput {
            screen_rect: Some(screen),
            time: Some(start.elapsed().as_secs_f64()),
            focused: true,
            max_texture_side: Some(4096),
            ..Default::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(ppp);
        bench.filter_input(&mut raw);
        if !bench.measuring {
            // Let the decoder thread deliver thumbnails for the settle frames.
            std::thread::sleep(Duration::from_millis(2));
        }
        let t0 = Instant::now();
        let out = ctx.run_ui(raw, |ui| bench.ui(ui));
        let t1 = Instant::now();
        let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
        let t2 = Instant::now();
        let clear = ctx.global_style().visuals.panel_fill;
        renderer.paint(
            &mut pixels,
            width,
            height,
            out.pixels_per_point,
            clear,
            &prims,
            out.textures_delta,
            false,
        );
        let t3 = Instant::now();
        bench.frame_done(&FrameTiming {
            ui: t1 - t0,
            tessellate: t2 - t1,
            raster: t3 - t2,
            present: Duration::ZERO,
            width: width as u32,
            height: height as u32,
            rows: height as u32,
            texture_bytes: renderer.texture_bytes(),
        });
    }
    if let Ok(path) = std::env::var("REPLAYRACK_BENCH_DUMP") {
        save_png(Path::new(&path), &pixels, width, height);
    }
    bench
}

/// Writes `0RGB` pixels as a PNG, for checking the output by eye.
fn save_png(path: &Path, pixels: &[u32], width: usize, height: usize) {
    let img = image::RgbaImage::from_fn(width as u32, height as u32, |x, y| {
        let p = pixels[y as usize * width + x as usize];
        image::Rgba([(p >> 16) as u8, (p >> 8) as u8, p as u8, 255])
    });
    let _ = img.save_with_format(path, image::ImageFormat::Png);
}

/// Formats median, p95 and max of `values` in milliseconds.
pub fn summary(mut values: Vec<Duration>) -> String {
    if values.is_empty() {
        return "-".into();
    }
    values.sort_unstable();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let n = values.len();
    format!(
        "median {:6.2}  p95 {:6.2}  max {:6.2}  mean {:6.2}",
        ms(values[n / 2]),
        ms(values[(n * 95 / 100).min(n - 1)]),
        ms(values[n - 1]),
        ms(values.iter().sum::<Duration>() / n as u32)
    )
}

/// Prints the per-phase statistics of a run.
pub fn report(label: &str, bench: &GridBench, threads: usize) {
    // Paced: every frame that drew something (scrolled frames, thumbnails appearing);
    // frames identical to the previous one are counted apart.
    let drawn: Vec<FrameTiming> = bench.all.iter().filter(|f| f.rows > 0).copied().collect();
    let t = if bench.mode == Mode::Paced {
        println!(
            "  frames drawn {}, unchanged (not drawn or presented) {}",
            drawn.len(),
            bench.all.len() - drawn.len()
        );
        let same: Vec<Duration> = bench
            .all
            .iter()
            .filter(|f| f.rows == 0)
            .map(|f| f.total())
            .collect();
        println!("  unchanged   {}", summary(same));
        &drawn
    } else {
        &bench.timings
    };
    let col = |f: fn(&FrameTiming) -> Duration| summary(t.iter().map(f).collect());
    let size = t.first().map_or((0, 0), |f| (f.width, f.height));
    println!(
        "{label} {:?} {}x{} frames {} threads {threads}",
        bench.mode,
        size.0,
        size.1,
        t.len(),
    );
    println!("  ui          {}", col(|f| f.ui));
    println!("  tessellate  {}", col(|f| f.tessellate));
    println!("  raster      {}", col(|f| f.raster));
    println!("  present     {}", col(|f| f.present));
    println!("  total       {}", col(|f| f.total()));
    // Process CPU time (all threads, including the thumbnail decoder) over every
    // frame since the first measured one, settle frames included.
    let tex = bench
        .all
        .iter()
        .chain(&bench.timings)
        .map(|f| f.texture_bytes)
        .max();
    println!(
        "  textures    {:.1} MB at most",
        tex.unwrap_or(0) as f64 / 1e6
    );
    let frames = bench.frames_since_start.max(1);
    let wall = bench.wall.as_secs_f64().max(1e-9);
    println!(
        "  cpu         {:6.2} ms/frame over {frames} frames, {:5.1} % of one core over {:.1} s",
        bench.cpu.as_secs_f64() * 1000.0 / frames as f64,
        bench.cpu.as_secs_f64() / wall * 100.0,
        wall,
    );
}

/// User plus kernel time of this process so far.
pub fn process_cpu() -> Duration {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let (mut c, mut e, mut k, mut u) = Default::default();
        // SAFETY: all four out-pointers are valid FILETIMEs.
        let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
        let ticks = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
        if ok.is_ok() {
            return Duration::from_nanos((ticks(k) + ticks(u)) * 100);
        }
        Duration::ZERO
    }
    #[cfg(not(windows))]
    {
        Duration::ZERO
    }
}
