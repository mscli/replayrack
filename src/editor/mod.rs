//! The quick clip editor: the clip plays large in the window, with a thumbnail
//! timeline below it on which a range is trimmed and saved, mostly by keyboard.
//!
//! ```text
//! let mut editor = Editor::new(ctx, thumb_dir, mpv_path, mode); // on first use only
//! editor.open(&clip);
//! let events = editor.show(ui);              // every frame while open
//! app.child_window() == editor.video_rect()  // where the runner puts mpv's window
//! ```
//!
//! Nothing runs until the editor is first opened. While open, the embedded mpv
//! (see `player`) wakes the UI for playhead movement at most about 30 times a
//! second while playing and never while paused; only the timeline rows change, so
//! only they are redrawn. Closing drops the session: mpv quits, background work is
//! cancelled and the strip texture is freed.

pub mod cut;
pub mod keys;
pub mod player;
pub mod strip;
pub mod trim;

use crate::model::Clip;
use crate::render::runner::ChildRect;
use cut::{SaveJob, SaveMode, Saving};
use egui::{
    Align2, Color32, ColorImage, CornerRadius, CursorIcon, FontId, Pos2, Rect, Sense, Shape,
    Stroke, StrokeKind, TextureHandle, TextureOptions, Vec2,
};
use keys::Command;
use player::{Cmd, PlayState, Player};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};
use strip::{StripLoader, StripSpec};
use trim::Trim;

const BG: Color32 = Color32::from_rgb(0x0e, 0x0f, 0x12);
const PANEL: Color32 = Color32::from_rgb(0x15, 0x17, 0x1b);
const RULE: Color32 = Color32::from_rgb(0x24, 0x27, 0x2d);
const TRACK: Color32 = Color32::from_rgb(0x22, 0x25, 0x2b);
const BUTTON: Color32 = Color32::from_rgb(0x26, 0x29, 0x30);
const BUTTON_HOVER: Color32 = Color32::from_rgb(0x31, 0x35, 0x3d);
const TEXT: Color32 = Color32::from_rgb(0xe9, 0xea, 0xec);
const WEAK: Color32 = Color32::from_rgb(0x8c, 0x91, 0x9a);
const ACCENT: Color32 = Color32::from_rgb(0xff, 0xc4, 0x2e);
const ACCENT_HOVER: Color32 = Color32::from_rgb(0xff, 0xd2, 0x5c);
const ON_ACCENT: Color32 = Color32::from_rgb(0x1c, 0x15, 0x00);
const ERROR: Color32 = Color32::from_rgb(0xff, 0x7a, 0x6e);
const DIM: Color32 = Color32::from_rgba_premultiplied(0, 0, 0, 165);
/// The flat backdrop over the grid (black at about 65 %).
const BACKDROP: Color32 = Color32::from_rgba_premultiplied(0, 0, 0, 166);
const RADIUS: u8 = 10;
/// The panel covers this share of the window, up to `PANEL_MAX`, leaving at
/// least `PANEL_MARGIN` around it.
const PANEL_SHARE: f32 = 0.92;
const PANEL_MAX: Vec2 = Vec2::new(1680.0, 1050.0);
const PANEL_MARGIN: f32 = 16.0;

const HEADER_H: f32 = 44.0;
const CONTROLS_H: f32 = 52.0;
const TRACK_H: f32 = 56.0;
const FOOTER_H: f32 = 34.0;
const SIDE: f32 = 20.0;
const HANDLE_W: f32 = 10.0;
/// A new strip is made once the track size has been stable this long.
const RESIZE_SETTLE: Duration = Duration::from_millis(250);
const MESSAGE_TIME: Duration = Duration::from_secs(6);
/// After a seek of ours, mpv's position reports are ignored until they reach
/// the target or this long has passed (older reports would pull the playhead back).
const SEEK_HOLD: Duration = Duration::from_millis(400);

/// What the app should do after a frame of the editor.
#[derive(Debug, Clone, PartialEq)]
pub enum EditorEvent {
    Close,
    ModeChanged(SaveMode),
    /// A cut was saved (the watcher adds it to the library).
    Saved(PathBuf),
    /// Export the in/out range (the whole clip when untrimmed) for Discord.
    ExportDiscord(crate::export::ExportJob),
}

/// The editor's native video window, as reported by the runner.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Window {
    Unknown,
    Ready(u64),
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Drag {
    Playhead,
    Start,
    End,
}

pub struct Editor {
    ctx: egui::Context,
    thumb_dir: PathBuf,
    mpv_path: String,
    mode: SaveMode,
    window: Window,
    session: Option<Session>,
    /// Commands taken from this frame's input (see `filter_input`).
    commands: Vec<Command>,
    /// Saves still running after their editor was closed.
    background: Vec<Saving>,
}

/// Keyframes, bookmarks and whether there is a microphone track.
type Probed = (Vec<f64>, Vec<f64>, bool);

/// One open clip. Dropping it stops everything it started.
struct Session {
    id: u32,
    path: PathBuf,
    name: String,
    group: String,
    size: u64,
    mtime: i64,
    player: Option<Player>,
    trim: Trim,
    /// The playhead as shown.
    pos: f64,
    seek: Option<(f64, Instant)>,
    drag: Option<Drag>,
    keyframes: Vec<f64>,
    /// Keyframes, bookmarks and whether there is a microphone track, probed in
    /// the background.
    keyframe_rx: Option<crossbeam_channel::Receiver<Probed>>,
    /// Bookmark times (the clip's chapters), for M and Shift+M.
    marks: Vec<f64>,
    /// A second audio track (the recorder's microphone track), heard and saved
    /// while `mic_on`.
    has_mic: bool,
    /// Upload limit picked from the Discord button this frame.
    export: Option<u64>,
    mic_on: bool,
    /// What mpv was last told about mixing the microphone in.
    mix_sent: Option<bool>,
    keyframe_cancel: Arc<AtomicBool>,
    strip: Option<StripLoader>,
    texture: Option<(StripSpec, TextureHandle)>,
    /// A wanted strip layout and since when (resize settling).
    want: Option<(StripSpec, Instant)>,
    saving: Option<Saving>,
    message: Option<(String, bool, Instant)>,
    loop_sent: Option<Option<(f64, f64)>>,
    /// The video's rectangle in physical pixels, for the child window.
    video: Option<ChildRect>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.keyframe_cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Editor {
    pub fn new(ctx: egui::Context, thumb_dir: PathBuf, mpv_path: String, mode: SaveMode) -> Self {
        Self {
            ctx,
            thumb_dir,
            mpv_path,
            mode,
            window: Window::Unknown,
            session: None,
            commands: Vec::new(),
            background: Vec::new(),
        }
    }

    pub fn is_open(&self) -> bool {
        self.session.is_some()
    }

    /// The clip being edited.
    pub fn clip_id(&self) -> Option<u32> {
        self.session.as_ref().map(|s| s.id)
    }

    /// Opens `clip`, replacing any open one.
    pub fn open(&mut self, clip: &Clip) {
        self.session = Some(Session::new(clip, &self.ctx));
        self.start_player();
    }

    /// Closes the clip: mpv quits, background work is cancelled and textures are
    /// freed. A save in progress keeps running (see `poll_background`).
    pub fn close(&mut self) {
        if let Some(saving) = self.session.as_mut().and_then(|s| s.saving.take()) {
            self.background.push(saving);
        }
        self.session = None;
        self.commands.clear();
    }

    /// Saves that continue after closing: their finished results, and the
    /// progress of the oldest one still running.
    pub fn poll_background(&mut self) -> (Vec<Result<PathBuf, String>>, Option<f32>) {
        let mut done = Vec::new();
        self.background.retain(|s| match s.poll() {
            Some(r) => {
                done.push(r);
                false
            }
            None => true,
        });
        (done, self.background.first().map(Saving::progress))
    }

    /// Stops mpv before the process exits, and gives saves still running a few
    /// seconds to finish (they are cancelled after that).
    pub fn shutdown(&mut self) {
        if let Some(player) = self.session.as_mut().and_then(|s| s.player.take()) {
            player.shutdown(Duration::from_secs(1));
        }
        self.close();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.background.is_empty() && Instant::now() < deadline {
            let _ = self.poll_background();
            std::thread::sleep(Duration::from_millis(20));
        }
        self.background.clear();
    }

    /// The runner created the video window (or could not).
    pub fn set_window(&mut self, handle: Option<u64>) {
        self.window = handle.map_or(Window::Unavailable, Window::Ready);
        self.start_player();
    }

    /// Where the video window should be: only while a clip is open and embedded.
    pub fn video_rect(&self) -> Option<ChildRect> {
        if self.window == Window::Unavailable {
            return None;
        }
        self.session.as_ref().and_then(|s| s.video)
    }

    pub fn mode(&self) -> SaveMode {
        self.mode
    }

    fn start_player(&mut self) {
        let wid = match self.window {
            Window::Unknown => return,
            Window::Ready(wid) => Some(wid),
            Window::Unavailable => None,
        };
        let Some(s) = self.session.as_mut() else {
            return;
        };
        if s.player.is_some() {
            return;
        }
        match Player::start(&self.mpv_path, wid, &s.path, self.ctx.clone()) {
            Ok(p) => {
                s.player = Some(p);
                if wid.is_none() {
                    s.notify(
                        "Embedded playback is not available on this display server; \
                         the clip plays in a separate mpv window.",
                        false,
                    );
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                s.notify("mpv was not found. Install mpv to play clips here.", true);
            }
            Err(e) => s.notify(&format!("Could not start mpv: {e}"), true),
        }
    }

    /// Takes the editor's keys out of the raw input before egui sees it. While
    /// open, other keys, text and the mouse wheel are dropped too, so nothing
    /// reaches the grid behind the overlay (pointer input is blocked by the
    /// backdrop).
    pub fn filter_input(&mut self, raw: &mut egui::RawInput) {
        if self.is_open() {
            self.commands.extend(keys::take_commands(&mut raw.events));
            raw.events.retain(|e| {
                !matches!(
                    e,
                    egui::Event::Key { .. }
                        | egui::Event::Text(_)
                        | egui::Event::Ime(_)
                        | egui::Event::Paste(_)
                        | egui::Event::MouseWheel { .. }
                        | egui::Event::Zoom(_)
                )
            });
        }
    }

    /// Draws the editor over the whole window and handles its input.
    pub fn show(&mut self, ui: &mut egui::Ui) -> Vec<EditorEvent> {
        let mut events = Vec::new();
        let commands = std::mem::take(&mut self.commands);
        let mode = self.mode;
        let Some(s) = self.session.as_mut() else {
            return events;
        };
        s.update();
        for cmd in commands {
            match cmd {
                // A save in progress continues in the background.
                Command::Close => events.push(EditorEvent::Close),
                Command::Save => s.save(mode, &self.ctx),
                other => s.command(other),
            }
        }

        let ctx = self.ctx.clone();
        let screen = ctx.content_rect();
        let panel = panel_rect(screen, ctx.pixels_per_point());
        egui::Area::new(egui::Id::unique("editor-overlay"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .constrain(false)
            .interactable(true)
            .show(ui.ctx(), |ui| {
                ui.set_min_size(screen.size());
                let ppp = ctx.pixels_per_point();
                // The backdrop takes every click and hover outside the panel, so
                // the grid behind gets none; a click on it closes the editor.
                let backdrop =
                    ui.interact(screen, egui::Id::unique("editor-backdrop"), Sense::click());
                ui.painter().rect_filled(screen, 0.0, BACKDROP);
                if backdrop.clicked() && closes_on_click(panel, backdrop.interact_pointer_pos()) {
                    events.push(EditorEvent::Close);
                }
                // The panel's own empty space must not count as the backdrop.
                let _ = ui.interact(panel, egui::Id::unique("editor-panel"), Sense::click());
                ui.painter().rect(
                    panel,
                    CornerRadius::same(RADIUS),
                    BG,
                    Stroke::new(1.0, RULE),
                    StrokeKind::Outside,
                );
                let full = panel;
                let header = Rect::from_min_size(full.min, Vec2::new(full.width(), HEADER_H));
                let footer =
                    Rect::from_min_max(Pos2::new(full.left(), full.bottom() - FOOTER_H), full.max);
                let track_area = Rect::from_min_max(
                    Pos2::new(full.left() + SIDE, footer.top() - TRACK_H),
                    Pos2::new(full.right() - SIDE, footer.top()),
                );
                let controls = Rect::from_min_max(
                    Pos2::new(full.left() + SIDE, track_area.top() - CONTROLS_H - 6.0),
                    Pos2::new(full.right() - SIDE, track_area.top() - 6.0),
                );
                let stage = Rect::from_min_max(
                    Pos2::new(full.left() + SIDE, header.bottom() + 12.0),
                    Pos2::new(full.right() - SIDE, controls.top() - 8.0),
                );

                if s.header(ui, header) {
                    events.push(EditorEvent::Close);
                }
                s.stage(ui, stage, ppp);
                if let Some(m) = s.controls(ui, controls, mode, &ctx) {
                    events.push(EditorEvent::ModeChanged(m));
                }
                if let Some(limit) = s.export.take() {
                    events.push(EditorEvent::ExportDiscord(crate::export::ExportJob {
                        src: s.path.clone(),
                        range: s.trim.is_trimmed().then_some((s.trim.start, s.trim.end)),
                        limit,
                        drop_mic: s.has_mic && !s.mic_on,
                    }));
                }
                s.track(ui, track_area, ppp, mode, &self.thumb_dir, &ctx);
                s.footer(ui, footer, mode);
            });

        if let Some(saving) = &s.saving {
            if let Some(result) = saving.poll() {
                s.saving = None;
                match result {
                    Ok(path) => {
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        s.notify(&format!("Saved \u{201c}{name}\u{201d}"), false);
                        events.push(EditorEvent::Saved(path));
                    }
                    Err(e) => s.notify(&e, e != "Cancelled"),
                }
            }
        }
        for e in &events {
            if let EditorEvent::ModeChanged(m) = e {
                self.mode = *m;
            }
        }
        events
    }
}

impl Session {
    /// Starts a session for `clip`: probes its keyframes in the background.
    fn new(clip: &Clip, ctx: &egui::Context) -> Self {
        let duration = clip.duration_ms.map_or(0.0, |ms| f64::from(ms) / 1000.0);
        let keyframe_cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = crossbeam_channel::bounded(1);
        {
            let (path, cancel, ctx) = (clip.path.clone(), keyframe_cancel.clone(), ctx.clone());
            std::thread::Builder::new()
                .name("keyframes".into())
                .spawn(move || {
                    let keyframes = cut::keyframes(&path, &cancel);
                    let marks = cut::bookmarks(&path, &cancel);
                    let _ = tx.send((keyframes, marks, cut::has_mic_track(&path, &cancel)));
                    ctx.request_repaint();
                })
                .expect("spawn keyframe probe");
        }
        Session {
            id: clip.id,
            path: clip.path.clone(),
            name: clip
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            group: clip.group.to_string(),
            size: clip.size,
            mtime: clip.mtime,
            player: None,
            trim: Trim::new(duration),
            pos: 0.0,
            seek: None,
            drag: None,
            keyframes: Vec::new(),
            keyframe_rx: Some(rx),
            marks: Vec::new(),
            has_mic: false,
            export: None,
            mic_on: true,
            mix_sent: None,
            keyframe_cancel,
            strip: None,
            texture: None,
            want: None,
            saving: None,
            message: None,
            loop_sent: None,
            video: None,
        }
    }

    fn notify(&mut self, text: &str, error: bool) {
        self.message = Some((text.to_owned(), error, Instant::now()));
    }

    fn state(&self) -> PlayState {
        self.player.as_ref().map(Player::state).unwrap_or_default()
    }

    fn send(&self, cmd: Cmd) {
        if let Some(p) = &self.player {
            p.send(cmd);
        }
    }

    fn duration(&self) -> f64 {
        let d = self.state().duration;
        if d > 0.0 {
            d
        } else {
            self.trim.duration
        }
    }

    /// Takes in what the workers and mpv reported.
    fn update(&mut self) {
        if let Some(rx) = &self.keyframe_rx {
            if let Ok((k, marks, mic)) = rx.try_recv() {
                self.keyframes = k;
                self.marks = marks;
                self.has_mic = mic;
                self.keyframe_rx = None;
            }
        }
        let st = self.state();
        if st.duration > 0.0 && (st.duration - self.trim.duration).abs() > 1e-3 {
            self.trim.set_duration(st.duration);
        }
        if st.gone && self.player.is_some() && st.connected {
            // mpv exited by itself (crashed or closed): stop showing a video.
            self.player = None;
            self.notify("Playback stopped.", true);
        } else if st.gone && self.player.is_some() {
            self.player = None;
            self.notify("Could not connect to mpv.", true);
        }
        if self.drag.is_some() {
            return;
        }
        match self.seek {
            Some((t, at)) if at.elapsed() < SEEK_HOLD && (st.time - t).abs() > 0.05 => {
                self.pos = t;
            }
            _ => {
                self.seek = None;
                self.pos = st.time;
            }
        }
        let want = self
            .trim
            .is_trimmed()
            .then_some((self.trim.start, self.trim.end));
        if st.connected && self.loop_sent != Some(want) {
            self.loop_sent = Some(want);
            self.send(Cmd::Loop(want));
        }
        if st.connected && self.has_mic && self.mix_sent != Some(self.mic_on) {
            self.mix_sent = Some(self.mic_on);
            self.send(Cmd::MixAudio(self.mic_on));
        }
    }

    fn seek_to(&mut self, t: f64, exact: bool) {
        let t = t.clamp(0.0, self.duration());
        self.pos = t;
        self.seek = Some((t, Instant::now()));
        self.send(Cmd::Seek { t, exact });
    }

    fn command(&mut self, cmd: Command) {
        match cmd {
            Command::TogglePause => {
                let st = self.state();
                if st.paused {
                    // At the end of the clip or selection, play from its start.
                    let end = if self.trim.is_trimmed() {
                        self.trim.end
                    } else {
                        self.duration()
                    };
                    if self.pos >= end - 0.05 || self.pos < self.trim.start - 0.05 {
                        self.seek_to(self.trim.start, true);
                    }
                }
                self.send(Cmd::SetPause(!st.paused));
            }
            Command::Step(d) => self.seek_to(self.pos + d, true),
            Command::Frame(forward) => {
                self.seek = None;
                self.send(Cmd::Frame(forward));
            }
            Command::SetIn => self.trim.set_start(self.pos),
            Command::SetOut => self.trim.set_end(self.pos),
            Command::Bookmark(forward) => {
                // A small margin, so a second press moves on from a bookmark
                // just reached.
                let next = if forward {
                    self.marks.iter().copied().find(|&m| m > self.pos + 0.05)
                } else {
                    self.marks
                        .iter()
                        .rev()
                        .copied()
                        .find(|&m| m < self.pos - 0.05)
                };
                match next {
                    Some(t) => self.seek_to(t, true),
                    None if self.marks.is_empty() => {
                        self.notify("This clip has no bookmarks", false)
                    }
                    None => {}
                }
            }
            Command::Save | Command::Close => {}
        }
    }

    fn save(&mut self, mode: SaveMode, ctx: &egui::Context) {
        if self.saving.is_some() {
            return;
        }
        // Leaving the microphone out is a change too, without a trim.
        let drop_mic = self.has_mic && !self.mic_on;
        if !self.trim.is_trimmed() && !drop_mic {
            self.notify("Set an in or out point first (I and O).", true);
            return;
        }
        self.message = None;
        self.saving = Some(cut::save(
            SaveJob {
                src: self.path.clone(),
                start: self.trim.start,
                end: self.trim.end,
                mode,
                drop_mic,
            },
            ctx.clone(),
        ));
    }

    /// Where the in point really is: in fast mode, the keyframe the copy starts at.
    fn effective_start(&self, mode: SaveMode) -> f64 {
        match mode {
            SaveMode::Fast => trim::snap_back(&self.keyframes, self.trim.start),
            SaveMode::Precise => self.trim.start,
        }
    }

    /// Returns true when the close button was clicked.
    fn header(&mut self, ui: &mut egui::Ui, rect: Rect) -> bool {
        let painter = ui.painter();
        let top = CornerRadius {
            nw: RADIUS,
            ne: RADIUS,
            sw: 0,
            se: 0,
        };
        painter.rect_filled(rect, top, PANEL);
        painter.hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0, RULE));
        let close = Rect::from_center_size(
            Pos2::new(rect.right() - SIDE - 14.0, rect.center().y),
            Vec2::splat(28.0),
        );
        let name_w = (close.left() - 16.0 - (rect.left() + SIDE)).max(10.0);
        let job = |text: &str, size: f32, color: Color32| {
            let mut job = egui::text::LayoutJob::simple_singleline(
                text.to_owned(),
                FontId::proportional(size),
                color,
            );
            job.wrap = egui::text::TextWrapping::truncate_at_width(name_w);
            job
        };
        let name = ui.painter().layout_job(job(&self.name, 15.0, TEXT));
        let x = rect.left() + SIDE;
        let name_w_used = name.size().x;
        ui.painter().galley(
            Pos2::new(x, rect.center().y - name.size().y / 2.0),
            name,
            TEXT,
        );
        let group = ui.painter().layout_job(job(&self.group, 13.0, WEAK));
        let gx = x + name_w_used + 12.0;
        if gx + group.size().x < close.left() - 8.0 {
            ui.painter().galley(
                Pos2::new(gx, rect.center().y - group.size().y / 2.0),
                group,
                WEAK,
            );
        }
        let resp = ui
            .interact(close, egui::Id::unique("editor-close"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        let painter = ui.painter();
        if resp.hovered() {
            painter.rect_filled(close, CornerRadius::same(6), BUTTON_HOVER);
        }
        let c = close.center();
        let r = 5.5;
        let stroke = Stroke::new(1.6, if resp.hovered() { TEXT } else { WEAK });
        painter.line_segment([c + Vec2::new(-r, -r), c + Vec2::new(r, r)], stroke);
        painter.line_segment([c + Vec2::new(-r, r), c + Vec2::new(r, -r)], stroke);
        resp.clicked()
    }

    /// The video area: a black, aspect-correct rectangle that mpv's window covers.
    fn stage(&mut self, ui: &mut egui::Ui, area: Rect, ppp: f32) {
        let (w, h) = self.state().video.unwrap_or((16, 9));
        let aspect = w as f32 / h.max(1) as f32;
        let mut size = Vec2::new(area.width(), area.width() / aspect);
        if size.y > area.height() {
            size = Vec2::new(area.height() * aspect, area.height());
        }
        let rect = Rect::from_center_size(area.center(), size.max(Vec2::splat(1.0)));
        // Whole pixels, shared with the child window.
        let px = |v: f32| (v * ppp).round();
        let (x0, y0, x1, y1) = (
            px(rect.left()),
            px(rect.top()),
            px(rect.right()),
            px(rect.bottom()),
        );
        let snapped = Rect::from_min_max(Pos2::new(x0, y0) / ppp, Pos2::new(x1, y1) / ppp);
        ui.painter().rect_filled(snapped, 0.0, Color32::BLACK);
        self.video = (x1 > x0 && y1 > y0).then_some(ChildRect {
            x: x0 as i32,
            y: y0 as i32,
            width: (x1 - x0) as u32,
            height: (y1 - y0) as u32,
        });
        // Clicking the video plays or pauses (mpv's window passes clicks through).
        let resp = ui.interact(snapped, egui::Id::unique("editor-video"), Sense::click());
        if resp.clicked() {
            self.command(Command::TogglePause);
        }
        if self.player.is_none() {
            let text = match &self.message {
                Some((m, true, _)) => m.clone(),
                _ => "Starting playback\u{2026}".to_owned(),
            };
            ui.painter().text(
                snapped.center(),
                Align2::CENTER_CENTER,
                text,
                FontId::proportional(14.0),
                WEAK,
            );
        }
    }

    /// Play button, times, mode selector and Save. Returns a new mode if changed.
    fn controls(
        &mut self,
        ui: &mut egui::Ui,
        rect: Rect,
        mode: SaveMode,
        ctx: &egui::Context,
    ) -> Option<SaveMode> {
        let mut changed = None;
        let st = self.state();
        let cy = rect.center().y;

        // Play / pause.
        let play = Rect::from_center_size(Pos2::new(rect.left() + 18.0, cy), Vec2::splat(36.0));
        let resp = ui
            .interact(play, egui::Id::unique("editor-play"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        if resp.clicked() {
            self.command(Command::TogglePause);
        }
        let painter = ui.painter();
        painter.circle_filled(
            play.center(),
            18.0,
            if resp.hovered() { BUTTON_HOVER } else { BUTTON },
        );
        let c = play.center();
        if st.paused || self.player.is_none() {
            painter.add(Shape::convex_polygon(
                vec![
                    c + Vec2::new(-4.5, -7.0),
                    c + Vec2::new(7.5, 0.0),
                    c + Vec2::new(-4.5, 7.0),
                ],
                TEXT,
                Stroke::NONE,
            ));
        } else {
            for dx in [-4.0, 4.0] {
                painter.rect_filled(
                    Rect::from_center_size(c + Vec2::new(dx, 0.0), Vec2::new(3.5, 14.0)),
                    CornerRadius::same(1),
                    TEXT,
                );
            }
        }

        // Current time / duration.
        let time = format!(
            "{}  /  {}",
            trim::clock(self.pos),
            trim::clock(self.duration())
        );
        painter.text(
            Pos2::new(play.right() + 14.0, cy),
            Align2::LEFT_CENTER,
            time,
            FontId::proportional(14.0),
            TEXT,
        );

        // Save button (or progress), then the mode selector to its left.
        let save = Rect::from_min_max(
            Pos2::new(rect.right() - 112.0, cy - 17.0),
            Pos2::new(rect.right(), cy + 17.0),
        );
        if let Some(saving) = &self.saving {
            let bar = Rect::from_min_max(
                Pos2::new(save.left() - 150.0, cy - 3.0),
                Pos2::new(save.left() - 12.0, cy + 3.0),
            );
            painter.rect_filled(bar, CornerRadius::same(3), BUTTON);
            let mut done = bar;
            done.max.x = bar.left() + bar.width() * saving.progress();
            painter.rect_filled(done, CornerRadius::same(3), ACCENT);
            painter.text(
                Pos2::new(bar.left() - 10.0, cy),
                Align2::RIGHT_CENTER,
                format!("Saving {:.0} %", saving.progress() * 100.0),
                FontId::proportional(13.0),
                WEAK,
            );
            let resp = ui
                .interact(save, egui::Id::unique("editor-cancel"), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            let painter = ui.painter();
            painter.rect_filled(
                save,
                CornerRadius::same(6),
                if resp.hovered() { BUTTON_HOVER } else { BUTTON },
            );
            painter.text(
                save.center(),
                Align2::CENTER_CENTER,
                "Cancel",
                FontId::proportional(14.0),
                TEXT,
            );
            if resp.clicked() {
                saving.cancel();
            }
        } else {
            let resp = ui
                .interact(save, egui::Id::unique("editor-save"), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            let painter = ui.painter();
            painter.rect_filled(
                save,
                CornerRadius::same(6),
                if resp.hovered() { ACCENT_HOVER } else { ACCENT },
            );
            painter.text(
                save.center(),
                Align2::CENTER_CENTER,
                "Save cut",
                FontId::proportional(14.5),
                ON_ACCENT,
            );
            if resp.clicked() {
                self.save(mode, ctx);
            }

            // Segmented Fast | Precise.
            let seg_w = 78.0;
            let seg = Rect::from_min_max(
                Pos2::new(save.left() - 14.0 - 2.0 * seg_w, cy - 15.0),
                Pos2::new(save.left() - 14.0, cy + 15.0),
            );
            ui.painter().rect_filled(seg, CornerRadius::same(6), BUTTON);
            for (i, (m, label)) in [(SaveMode::Fast, "Fast"), (SaveMode::Precise, "Precise")]
                .into_iter()
                .enumerate()
            {
                let r = Rect::from_min_size(
                    Pos2::new(seg.left() + i as f32 * seg_w, seg.top()),
                    Vec2::new(seg_w, seg.height()),
                )
                .shrink(3.0);
                let resp = ui
                    .interact(r, egui::Id::unique(("editor-mode", i)), Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand);
                let on = mode == m;
                let painter = ui.painter();
                if on {
                    painter.rect_filled(r, CornerRadius::same(4), BUTTON_HOVER);
                }
                painter.text(
                    r.center(),
                    Align2::CENTER_CENTER,
                    label,
                    FontId::proportional(13.5),
                    if on || resp.hovered() { TEXT } else { WEAK },
                );
                if resp.clicked() && !on {
                    changed = Some(m);
                }
            }

            // Microphone track: heard and saved, or left out.
            let mut stats_right = seg.left() - 16.0;
            if self.has_mic {
                let r = Rect::from_min_max(
                    Pos2::new(seg.left() - 12.0 - 64.0, cy - 15.0),
                    Pos2::new(seg.left() - 12.0, cy + 15.0),
                );
                let resp = ui
                    .interact(r, egui::Id::unique("editor-mic"), Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(if self.mic_on {
                        "Microphone track on: heard and saved. Click to leave it out"
                    } else {
                        "Microphone track off: not heard, left out of the cut"
                    });
                let painter = ui.painter();
                painter.rect_filled(
                    r,
                    CornerRadius::same(6),
                    if resp.hovered() { BUTTON_HOVER } else { BUTTON },
                );
                painter.text(
                    r.center(),
                    Align2::CENTER_CENTER,
                    if self.mic_on { "Mic on" } else { "Mic off" },
                    FontId::proportional(13.5),
                    if self.mic_on { TEXT } else { WEAK },
                );
                if resp.clicked() {
                    self.mic_on = !self.mic_on;
                }
                stats_right = r.left() - 16.0;
            }

            // Export for Discord: the in/out range, re-encoded to fit a limit.
            let r = Rect::from_min_max(
                Pos2::new(stats_right + 4.0 - 76.0, cy - 15.0),
                Pos2::new(stats_right + 4.0, cy + 15.0),
            );
            let resp = ui
                .interact(r, egui::Id::unique("editor-discord"), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text("Export the in/out range to fit a Discord upload limit");
            let painter = ui.painter();
            painter.rect_filled(
                r,
                CornerRadius::same(6),
                if resp.hovered() { BUTTON_HOVER } else { BUTTON },
            );
            painter.text(
                r.center(),
                Align2::CENTER_CENTER,
                "Discord",
                FontId::proportional(13.5),
                TEXT,
            );
            egui::Popup::menu(&resp).show(|ui| {
                for (size, bytes) in crate::export::LIMITS {
                    if ui.button(size).clicked() {
                        self.export = Some(bytes);
                        ui.close();
                    }
                }
            });
            stats_right = r.left() - 16.0;

            // In, out and length, centred in the space left.
            let start = self.effective_start(mode);
            let stats = [
                ("In", trim::clock(start)),
                ("Out", trim::clock(self.trim.end)),
                ("Length", trim::length_label(start, self.trim.end)),
            ];
            let left = play.right() + 170.0;
            let right = stats_right;
            let painter = ui.painter();
            let label_font = FontId::proportional(12.0);
            let value_font = FontId::proportional(14.0);
            let galleys: Vec<_> = stats
                .iter()
                .map(|(l, v)| {
                    (
                        painter.layout_no_wrap((*l).to_owned(), label_font.clone(), WEAK),
                        painter.layout_no_wrap(v.clone(), value_font.clone(), TEXT),
                    )
                })
                .collect();
            let gap = 22.0;
            let total: f32 = galleys
                .iter()
                .map(|(l, v)| l.size().x + 6.0 + v.size().x)
                .sum::<f32>()
                + gap * (galleys.len() - 1) as f32;
            if right - left >= total {
                let mut x = left + (right - left - total) / 2.0;
                for (l, v) in galleys {
                    let (lw, vw) = (l.size().x, v.size().x);
                    let lh = l.size().y;
                    let vh = v.size().y;
                    painter.galley(Pos2::new(x, cy - lh / 2.0 + 0.5), l, WEAK);
                    x += lw + 6.0;
                    painter.galley(Pos2::new(x, cy - vh / 2.0), v, TEXT);
                    x += vw + gap;
                }
            }
        }
        changed
    }

    /// The thumbnail strip with the selection, handles and playhead.
    fn track(
        &mut self,
        ui: &mut egui::Ui,
        area: Rect,
        ppp: f32,
        mode: SaveMode,
        thumb_dir: &Path,
        ctx: &egui::Context,
    ) {
        // Cells at whole pixels; the track is exactly as wide as the strip.
        let cells = strip::cell_count(area.width());
        let pad = 6.0;
        let inner_h = area.height() - 2.0 * pad;
        let cell_w = ((area.width() * ppp) / cells as f32).floor().max(1.0) as u32;
        let cell_h = (inner_h * ppp).round().max(1.0) as u32;
        let width = (cells as u32 * cell_w) as f32 / ppp;
        let left = ((area.left() + (area.width() - width) / 2.0) * ppp).round() / ppp;
        let top = ((area.top() + pad) * ppp).round() / ppp;
        let track =
            Rect::from_min_size(Pos2::new(left, top), Vec2::new(width, cell_h as f32 / ppp));
        let duration = self.duration();
        self.update_strip(
            StripSpec {
                path: self.path.clone(),
                size: self.size,
                mtime: self.mtime,
                duration,
                cells,
                cell_w,
                cell_h,
            },
            thumb_dir,
            ctx,
        );

        // Input: press near a handle drags it, elsewhere moves the playhead.
        let hit = track.expand2(Vec2::new(HANDLE_W, pad));
        let resp = ui.interact(
            hit,
            egui::Id::unique("editor-track"),
            Sense::click_and_drag(),
        );
        let start = self.effective_start(mode);
        let x_of = |t: f64| trim::x_at(t, track.left(), track.width(), duration);
        let t_of = |x: f32| trim::time_at(x, track.left(), track.width(), duration);
        let (sx, ex) = (x_of(start), x_of(self.trim.end));
        let near = |x: f32, hx: f32| (x - hx).abs() <= HANDLE_W;
        let hover = resp.hover_pos().map(|p| p.x);
        let over_handle = hover.is_some_and(|x| near(x, sx) || near(x, ex));
        if over_handle || matches!(self.drag, Some(Drag::Start | Drag::End)) {
            ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
        }
        let pointer = ui.input(|i| i.pointer.interact_pos());
        if resp.is_pointer_button_down_on() {
            if let Some(p) = pointer {
                let drag = *self.drag.get_or_insert_with(|| {
                    let origin = ui.input(|i| i.pointer.press_origin()).unwrap_or(p).x;
                    // The nearer handle wins when both are close.
                    match (near(origin, sx), near(origin, ex)) {
                        (true, true) if (origin - sx).abs() <= (origin - ex).abs() => Drag::Start,
                        (true, false) => Drag::Start,
                        (_, true) => Drag::End,
                        _ => Drag::Playhead,
                    }
                });
                let t = t_of(p.x);
                match drag {
                    Drag::Playhead => {}
                    Drag::Start => self.trim.drag_start(t),
                    Drag::End => self.trim.drag_end(t),
                }
                let target = match drag {
                    Drag::Playhead => t,
                    Drag::Start => self.trim.start,
                    Drag::End => self.trim.end,
                };
                if (target - self.pos).abs() > 1e-4 || self.seek.is_none() {
                    self.seek_to(target, false);
                }
            }
        } else if self.drag.take().is_some() {
            // Released: land exactly where the pointer left the playhead.
            self.seek_to(self.pos, true);
        }

        let painter = ui.painter();
        let radius = CornerRadius::same(6);
        match &self.texture {
            Some((_, tex)) => {
                painter.add(
                    egui::epaint::RectShape::filled(track, radius, Color32::WHITE).with_texture(
                        tex.id(),
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    ),
                );
            }
            None => {
                painter.rect_filled(track, radius, TRACK);
            }
        }
        // Dim what is cut away.
        let (sx, ex) = (x_of(self.effective_start(mode)), x_of(self.trim.end));
        if sx > track.left() + 0.5 {
            let r = Rect::from_min_max(track.min, Pos2::new(sx, track.bottom()));
            painter.rect_filled(
                r,
                CornerRadius {
                    nw: 6,
                    sw: 6,
                    ne: 0,
                    se: 0,
                },
                DIM,
            );
        }
        if ex < track.right() - 0.5 {
            let r = Rect::from_min_max(Pos2::new(ex, track.top()), track.max);
            painter.rect_filled(
                r,
                CornerRadius {
                    nw: 0,
                    sw: 0,
                    ne: 6,
                    se: 6,
                },
                DIM,
            );
        }
        // The selection: a frame between the handles.
        let sel = Rect::from_min_max(Pos2::new(sx, track.top()), Pos2::new(ex, track.bottom()));
        painter.rect_stroke(
            sel,
            CornerRadius::ZERO,
            Stroke::new(2.0, ACCENT),
            StrokeKind::Inside,
        );
        for (x, left_side) in [(sx, true), (ex, false)] {
            let r = if left_side {
                Rect::from_min_max(
                    Pos2::new(x - HANDLE_W + 2.0, track.top() - 3.0),
                    Pos2::new(x + 2.0, track.bottom() + 3.0),
                )
            } else {
                Rect::from_min_max(
                    Pos2::new(x - 2.0, track.top() - 3.0),
                    Pos2::new(x + HANDLE_W - 2.0, track.bottom() + 3.0),
                )
            };
            painter.rect_filled(r, CornerRadius::same(3), ACCENT);
            let grip = Rect::from_center_size(r.center(), Vec2::new(2.0, 14.0));
            painter.rect_filled(grip, CornerRadius::same(1), ON_ACCENT);
        }
        // Bookmarks: small markers above the strip.
        for &m in &self.marks {
            let x = (x_of(m) * ppp).round() / ppp;
            let top = track.top() - 9.0;
            painter.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(x - 4.0, top),
                    Pos2::new(x + 4.0, top),
                    Pos2::new(x, top + 6.0),
                ],
                Color32::from_rgb(250, 204, 21),
                Stroke::NONE,
            ));
        }
        // Playhead.
        let px = (x_of(self.pos) * ppp).round() / ppp;
        let line = Rect::from_min_max(
            Pos2::new(px - 1.0, track.top() - 6.0),
            Pos2::new(px + 1.0, track.bottom() + 6.0),
        );
        painter.rect_filled(line, CornerRadius::same(1), Color32::WHITE);
        painter.circle_filled(Pos2::new(px, track.top() - 6.0), 4.0, Color32::WHITE);
    }

    /// Requests a strip for `spec` (at once if none is shown, else once the size
    /// has settled) and uploads finished pieces.
    fn update_strip(&mut self, spec: StripSpec, thumb_dir: &Path, ctx: &egui::Context) {
        let shown = self.texture.as_ref().map(|(s, _)| s);
        let loading = self.strip.as_ref().map(|l| &l.spec);
        let current = loading.or(shown);
        if current.is_some_and(|c| c.same_layout(&spec))
            || spec.duration <= 0.0 && current.is_some()
        {
            self.want = None;
        } else {
            let since = match &self.want {
                Some((w, since)) if w.same_layout(&spec) => *since,
                _ => {
                    let now = Instant::now();
                    self.want = Some((spec.clone(), now));
                    now
                }
            };
            let waited = since.elapsed();
            if shown.is_none() || waited >= RESIZE_SETTLE {
                self.want = None;
                self.strip = Some(StripLoader::start(
                    thumb_dir.to_path_buf(),
                    spec,
                    ctx.clone(),
                ));
            } else {
                ctx.request_repaint_after(RESIZE_SETTLE - waited);
            }
        }
        let Some(loader) = &self.strip else { return };
        for piece in loader.take() {
            let fresh = !self
                .texture
                .as_ref()
                .is_some_and(|(s, _)| s.same_layout(&loader.spec));
            if fresh {
                let blank =
                    ColorImage::filled([loader.spec.width(), loader.spec.cell_h as usize], TRACK);
                let tex = ctx.load_texture("editor-strip", blank, TextureOptions::LINEAR);
                self.texture = Some((loader.spec.clone(), tex));
            }
            if let Some((_, tex)) = &mut self.texture {
                tex.set_partial([piece.x, 0], piece.image, TextureOptions::LINEAR);
            }
        }
    }

    /// The message or save-mode note on the left, key hints on the right; when
    /// both do not fit, a message wins over the hints and the hints over the note.
    fn footer(&mut self, ui: &mut egui::Ui, rect: Rect, mode: SaveMode) {
        if let Some((_, _, at)) = &self.message {
            let left = MESSAGE_TIME.saturating_sub(at.elapsed());
            if left.is_zero() {
                self.message = None;
            } else {
                ui.ctx().request_repaint_after(left);
            }
        }
        let painter = ui.painter();
        let y = rect.center().y;
        let (text, color, important) = match &self.message {
            Some((text, error, _)) => (text.as_str(), if *error { ERROR } else { ACCENT }, true),
            None => (
                match mode {
                    SaveMode::Fast => "Fast: lossless, starts at the keyframe before the in point",
                    SaveMode::Precise => "Precise: re-encoded, frame-exact",
                },
                WEAK,
                false,
            ),
        };
        let size = if important { 13.0 } else { 12.0 };
        let left = painter.layout_no_wrap(text.to_owned(), FontId::proportional(size), color);
        let hints = painter.layout_no_wrap(
            "Space play  \u{00b7}  \u{2190} \u{2192} 1 s (Shift 5 s)  \u{00b7}  , . frame  \u{00b7}  \
             I / O in, out  \u{00b7}  M bookmark  \u{00b7}  Enter save  \u{00b7}  Esc close"
                .to_owned(),
            FontId::proportional(12.0),
            WEAK,
        );
        let room = rect.width() - 2.0 * SIDE;
        let both = left.size().x + 32.0 + hints.size().x <= room;
        if both || important {
            let h = left.size().y;
            painter.galley(Pos2::new(rect.left() + SIDE, y - h / 2.0), left, color);
        }
        if both || !important {
            let (w, h) = (hints.size().x, hints.size().y);
            painter.galley(Pos2::new(rect.right() - SIDE - w, y - h / 2.0), hints, WEAK);
        }
    }
}

/// The editor panel: centred in `screen`, about `PANEL_SHARE` of it, capped at
/// `PANEL_MAX`, on whole pixels.
pub fn panel_rect(screen: Rect, ppp: f32) -> Rect {
    let room = (screen.size() - Vec2::splat(2.0 * PANEL_MARGIN)).max(Vec2::splat(1.0));
    let size = (screen.size() * PANEL_SHARE).min(room).min(PANEL_MAX);
    let rect = Rect::from_center_size(screen.center(), size);
    let snap = |p: Pos2| ((p.to_vec2() * ppp).round() / ppp).to_pos2();
    Rect::from_min_max(snap(rect.min), snap(rect.max))
}

/// Whether a click at `pos` (on the backdrop) closes the editor: anywhere outside
/// the panel.
pub fn closes_on_click(panel: Rect, pos: Option<Pos2>) -> bool {
    pos.is_some_and(|p| !panel.contains(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_is_centred_and_capped() {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let p = panel_rect(screen, 1.0);
        assert_eq!(p.center(), screen.center());
        assert!((p.width() - 1177.6).abs() < 1.0 && (p.height() - 736.0).abs() < 1.0);
        let huge = Rect::from_min_size(Pos2::ZERO, Vec2::new(3840.0, 2160.0));
        assert_eq!(panel_rect(huge, 1.0).size(), PANEL_MAX);
        // A small window keeps the margin.
        let small = Rect::from_min_size(Pos2::ZERO, Vec2::new(300.0, 200.0));
        let p = panel_rect(small, 1.0);
        assert!(p.left() >= PANEL_MARGIN - 0.5 && p.top() >= PANEL_MARGIN - 0.5);
        // Whole pixels at 125 %.
        let p = panel_rect(
            Rect::from_min_size(Pos2::ZERO, Vec2::new(1001.0, 701.0)),
            1.25,
        );
        for v in [p.left(), p.top(), p.right(), p.bottom()] {
            assert!(((v * 1.25) - (v * 1.25).round()).abs() < 1e-3);
        }
    }

    #[test]
    fn backdrop_clicks_close_panel_clicks_do_not() {
        let panel = Rect::from_min_max(Pos2::new(50.0, 40.0), Pos2::new(1230.0, 760.0));
        assert!(closes_on_click(panel, Some(Pos2::new(10.0, 10.0))));
        assert!(closes_on_click(panel, Some(Pos2::new(1250.0, 400.0))));
        assert!(!closes_on_click(panel, Some(Pos2::new(600.0, 400.0))));
        assert!(!closes_on_click(panel, Some(Pos2::new(50.0, 40.0))));
        assert!(!closes_on_click(panel, None));
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn editor_with_session(ctx: &egui::Context) -> Editor {
        let mut e = Editor::new(
            ctx.clone(),
            PathBuf::from("thumbs"),
            "mpv".into(),
            SaveMode::Fast,
        );
        // Without a video window the player never starts (none is requested here).
        e.session = Some(Session::new(
            &Clip {
                id: 7,
                path: PathBuf::from("missing-dir").join("clip.mp4"),
                group: "G".into(),
                size: 1,
                mtime: 1,
                duration_ms: Some(10_000),
                thumb: crate::model::ThumbState::None,
                is_new: false,
            },
            ctx,
        ));
        e
    }

    fn frame(ctx: &egui::Context, e: &mut Editor, events: Vec<egui::Event>) -> Vec<EditorEvent> {
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
            events,
            ..Default::default()
        };
        e.filter_input(&mut raw);
        let mut out = Vec::new();
        ctx.run_ui(raw, |ui| out = e.show(ui))
            .drop_without_applying_deltas();
        out
    }

    fn click(pos: Pos2) -> Vec<egui::Event> {
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        vec![egui::Event::PointerMoved(pos), button(true), button(false)]
    }

    #[test]
    fn escape_and_backdrop_close_panel_clicks_do_not() {
        let ctx = egui::Context::default();
        let mut e = editor_with_session(&ctx);
        frame(&ctx, &mut e, vec![]);
        assert_eq!(
            frame(&ctx, &mut e, vec![key(egui::Key::Escape)]),
            [EditorEvent::Close]
        );
        // A click inside the panel, away from any control.
        assert!(frame(&ctx, &mut e, click(Pos2::new(640.0, 300.0))).is_empty());
        frame(&ctx, &mut e, vec![]);
        assert_eq!(
            frame(&ctx, &mut e, click(Pos2::new(8.0, 8.0))),
            [EditorEvent::Close]
        );
    }

    #[test]
    fn grid_input_is_blocked_while_open() {
        let ctx = egui::Context::default();
        let mut e = editor_with_session(&ctx);
        let mut raw = egui::RawInput {
            events: vec![
                egui::Event::Text("a".into()),
                key(egui::Key::A),
                key(egui::Key::I),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: Vec2::new(0.0, -1.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerMoved(Pos2::new(1.0, 1.0)),
            ],
            ..Default::default()
        };
        e.filter_input(&mut raw);
        assert_eq!(raw.events, [egui::Event::PointerMoved(Pos2::new(1.0, 1.0))]);
        assert_eq!(e.commands, [Command::SetIn]);
    }

    #[test]
    fn closing_keeps_a_running_save() {
        let ctx = egui::Context::default();
        let mut e = editor_with_session(&ctx);
        let (tx, result) = crossbeam_channel::bounded(1);
        if let Some(s) = e.session.as_mut() {
            s.saving = Some(Saving::for_test(result));
        }
        e.close();
        assert!(!e.is_open());
        let (done, running) = e.poll_background();
        assert!(done.is_empty() && running.is_some());
        tx.send(Ok(PathBuf::from("clip (cut).mp4"))).unwrap();
        let (done, running) = e.poll_background();
        assert_eq!(done, [Ok(PathBuf::from("clip (cut).mp4"))]);
        assert!(running.is_none());
    }
}
