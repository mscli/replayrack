//! Scripted end-to-end run of the clip editor in the real window, for measuring
//! its cost and checking its behaviour without touching the system's input.
//!
//! ```text
//! cargo run --release --example editor_check
//! ```
//!
//! Uses the normal configuration (point it at a test copy of your clips: saved
//! cuts are written next to the first clip). Synthetic input is fed to the app
//! frame by frame: it idles on the grid, opens the first clip in the editor overlay
//! (double click), plays, pauses, seeks, sets in and out points, saves a fast and
//! a precise cut, drags the playhead, resizes the window while playing, closes
//! the editor while playing and idles on the grid again. For each phase it prints
//! the frames drawn, the rows presented and the process CPU time.

use egui::{Event, Key, Modifiers, PointerButton, Pos2, Vec2};
use replayrack::render::runner::{self, ChildRect, FrameTiming, Shell};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
enum Step {
    Phase(&'static str),
    DoubleClick(Pos2),
    Key(Key, Modifiers),
    /// Click at a position relative to the editor panel's bottom-right corner.
    ClickFromEnd(Vec2),
    /// Drag along the track between two fractions of the window width.
    DragTrack(f32, f32),
    Resize(Vec2),
    Raw(Event),
    Close,
}

struct Check {
    app: replayrack::app::App,
    ctx: egui::Context,
    start: Instant,
    script: Vec<(f64, Step)>,
    next: usize,
    pending: Vec<Event>,
    phase: (&'static str, Instant, u32, u64, Duration),
    /// The editor panel (where the editor would be), for positions.
    panel: egui::Rect,
}

fn cpu_time() -> Duration {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let (mut a, mut b, mut k, mut u) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        // SAFETY: valid out pointers; the pseudo handle needs no closing.
        let _ = unsafe { GetProcessTimes(GetCurrentProcess(), &mut a, &mut b, &mut k, &mut u) };
        let t = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
        Duration::from_nanos((t(k) + t(u)) * 100)
    }
    #[cfg(not(windows))]
    {
        Duration::ZERO
    }
}

impl Check {
    fn report(&mut self, next: &'static str) {
        let (name, since, frames, rows, cpu) = self.phase;
        let wall = since.elapsed();
        let used = cpu_time().saturating_sub(cpu);
        if !name.is_empty() {
            println!(
                "{name:<28} {:>5.1} s  frames {frames:>4}  rows {rows:>7}  cpu {:>6.1} ms ({:.2} % of a core)",
                wall.as_secs_f64(),
                used.as_secs_f64() * 1000.0,
                used.as_secs_f64() / wall.as_secs_f64() * 100.0
            );
        }
        self.phase = (next, Instant::now(), 0, 0, cpu_time());
    }

    fn click(&mut self, pos: Pos2, n: usize) {
        self.pending.push(Event::PointerMoved(pos));
        for _ in 0..n {
            for pressed in [true, false] {
                self.pending.push(Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                });
            }
        }
    }
}

impl Shell for Check {
    fn show(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.panel = replayrack::editor::panel_rect(ctx.content_rect(), ctx.pixels_per_point());
        self.app.show(ui);
        if let Some((t, _)) = self.script.get(self.next) {
            let due = self.start + Duration::from_secs_f64(*t);
            self.ctx
                .request_repaint_after(due.saturating_duration_since(Instant::now()));
        }
    }

    fn filter_input(&mut self, raw: &mut egui::RawInput) {
        let now = self.start.elapsed().as_secs_f64();
        while let Some((t, step)) = self.script.get(self.next).cloned() {
            if t > now {
                break;
            }
            self.next += 1;
            match step {
                Step::Phase(name) => self.report(name),
                Step::DoubleClick(p) => self.click(p, 2),
                Step::ClickFromEnd(d) => {
                    let p = self.panel.max - d;
                    self.click(p, 1);
                }
                Step::Key(key, modifiers) => {
                    for pressed in [true, false] {
                        self.pending.push(Event::Key {
                            key,
                            physical_key: None,
                            pressed,
                            repeat: false,
                            modifiers,
                        });
                    }
                }
                Step::DragTrack(a, b) => {
                    let y = self.panel.bottom() - 34.0 - 28.0;
                    let x = |f: f32| self.panel.left() + 20.0 + (self.panel.width() - 40.0) * f;
                    let button = |pos, pressed| Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed,
                        modifiers: Modifiers::NONE,
                    };
                    let from = Pos2::new(x(a), y);
                    self.pending.push(Event::PointerMoved(from));
                    self.pending.push(button(from, true));
                    // The moves arrive over the next second, then the release.
                    let mut timed = Vec::new();
                    for i in 1..=30 {
                        let p = Pos2::new(x(a + (b - a) * i as f32 / 30.0), y);
                        timed.push((t + 0.03 * f64::from(i), Step::Raw(Event::PointerMoved(p))));
                    }
                    timed.push((t + 1.0, Step::Raw(button(Pos2::new(x(b), y), false))));
                    self.script.extend(timed);
                    self.script[self.next..].sort_by(|p, q| p.0.total_cmp(&q.0));
                }
                Step::Raw(e) => self.pending.push(e),
                Step::Resize(size) => {
                    self.ctx
                        .send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
                }
                Step::Close => {
                    self.report("");
                    self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        raw.events.append(&mut self.pending);
        self.app.filter_input(raw);
    }

    fn frame_done(&mut self, timing: &FrameTiming) -> bool {
        self.phase.2 += u32::from(timing.rows > 0);
        self.phase.3 += u64::from(timing.rows);
        true
    }

    fn child_window(&self) -> Option<ChildRect> {
        self.app.child_window()
    }

    fn child_window_created(&mut self, handle: Option<u64>) {
        self.app.child_window_created(handle);
    }

    fn shutdown(&mut self, viewport: &egui::ViewportInfo) {
        self.app.shutdown(viewport);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = replayrack::app::STARTED.set(Instant::now());
    let config = replayrack::config::Config::load()?;
    let font = replayrack::ui::native::system_font();
    let none = Modifiers::NONE;
    let script = vec![
        (2.0, Step::Phase("grid idle")),
        (7.0, Step::Phase("open editor, playing")),
        (7.0, Step::DoubleClick(Pos2::new(120.0, 140.0))),
        (12.0, Step::Key(Key::Space, none)),
        (12.5, Step::Phase("editor paused")),
        (22.5, Step::Phase("seek, set in/out, save fast")),
        (22.5, Step::Key(Key::ArrowRight, none)),
        (22.7, Step::Key(Key::ArrowRight, none)),
        (22.9, Step::Key(Key::I, none)),
        (23.1, Step::Key(Key::ArrowRight, Modifiers::SHIFT)),
        (23.3, Step::Key(Key::Period, none)),
        (23.5, Step::Key(Key::O, none)),
        (23.8, Step::Key(Key::Enter, none)),
        (26.0, Step::Phase("save precise")),
        (
            26.0,
            Step::ClickFromEnd(Vec2::new(20.0 + 112.0 + 14.0 + 39.0, 122.0)),
        ),
        (26.3, Step::Key(Key::Enter, none)),
        (31.0, Step::Phase("drag playhead")),
        (31.0, Step::DragTrack(0.2, 0.7)),
        (33.0, Step::Phase("play, resize")),
        (33.0, Step::Key(Key::Space, none)),
        (35.0, Step::Resize(Vec2::new(1100.0, 700.0))),
        (38.0, Step::Phase("close while playing")),
        (38.0, Step::Key(Key::Escape, none)),
        (40.0, Step::Phase("grid idle after editor")),
        (48.0, Step::Close),
    ];
    let viewport = replayrack::ui::native::viewport(config.window);
    runner::run(viewport, runner::Pixels::default(), move |ctx| Check {
        app: replayrack::app::App::new(ctx, config, font),
        ctx: ctx.clone(),
        start: Instant::now(),
        script,
        next: 0,
        pending: Vec::new(),
        phase: ("", Instant::now(), 0, 0, Duration::ZERO),
        panel: egui::Rect::NOTHING,
    })?;
    Ok(())
}
