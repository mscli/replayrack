//! The window: winit events translated by egui-winit, frames drawn by the CPU
//! renderer and presented with softbuffer (GDI on Windows, X11/Wayland shared
//! memory on Linux). No GPU API is used.
//!
//! Frames are rendered only when egui asks for one (input, a repaint request from a
//! worker thread, or a scheduled repaint). Only bands that changed since the last
//! presented frame are drawn and presented, and a frame identical to the last one
//! is not presented at all. A repaint from the system (`WM_PAINT`) with no pending
//! egui frame re-presents the buffer without running the UI. The window stays
//! hidden until the first frame is drawn, so it never flashes white.
//!
//! The app may ask for one native child window (see [`Shell::child_window`]), which
//! another process (the editor's embedded mpv) draws into. It is created on the
//! first request, kept over the requested rectangle after every frame, and hidden
//! rather than destroyed when no longer wanted, so it can be reused.

use super::Renderer;
use crate::tray::{Tray, TrayEvent, TrayInfo};
use egui::{ViewportBuilder, ViewportCommand, ViewportId, ViewportInfo};
use egui_winit::accesskit_winit;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};

/// Largest texture side egui may allocate. It is also the font atlas width, so it
/// is kept moderate: atlas rows stay close together in memory.
const MAX_TEXTURE_SIDE: usize = 4096;

/// What the runner hosts: the app's frame, input filter and exit hooks.
pub trait Shell {
    fn show(&mut self, ui: &mut egui::Ui);
    fn filter_input(&mut self, _raw: &mut egui::RawInput) {}
    /// Called once before exit with the window as it is now.
    fn shutdown(&mut self, _viewport: &ViewportInfo) {}
    /// Called after every rendered frame; return `false` to close the window.
    fn frame_done(&mut self, _timing: &FrameTiming) -> bool {
        true
    }
    /// Where a native child window should be, in physical pixels of the client
    /// area; `None` hides it. Polled after every frame.
    fn child_window(&self) -> Option<ChildRect> {
        None
    }
    /// The child window was created (its native handle: an `HWND` on Windows, an
    /// X11 window id on X11), or could not be (`None`, for example on Wayland).
    /// Called once, after the first request.
    fn child_window_created(&mut self, _handle: Option<u64>) {}
    /// A tray icon to keep while the app has work to do with its window closed;
    /// `None` for none. While there is one, closing the window hides it instead of
    /// quitting. Polled after every frame and every background wake.
    fn tray(&self) -> Option<TrayInfo> {
        None
    }
    /// "Save replay" was chosen on the tray icon.
    fn tray_save(&mut self) {}
    /// The window was hidden into the tray.
    fn hidden(&mut self) {}
    /// A worker asked for a repaint while the window is hidden: take in its
    /// results without drawing.
    fn background(&mut self) {}
    /// A notification (title, text) for when the window is not in front, such
    /// as a replay saved during a game. Taken after every frame and wake.
    fn take_notice(&mut self) -> Option<(String, String)> {
        None
    }
}

/// A child window's position and size in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Shell for crate::app::App {
    fn show(&mut self, ui: &mut egui::Ui) {
        crate::app::App::show(self, ui);
    }
    fn filter_input(&mut self, raw: &mut egui::RawInput) {
        crate::app::App::filter_input(self, raw);
    }
    fn shutdown(&mut self, viewport: &ViewportInfo) {
        crate::app::App::shutdown(self, viewport);
    }
    fn child_window(&self) -> Option<ChildRect> {
        crate::app::App::child_window(self)
    }
    fn child_window_created(&mut self, handle: Option<u64>) {
        crate::app::App::child_window_created(self, handle);
    }
    fn tray(&self) -> Option<TrayInfo> {
        crate::app::App::tray(self)
    }
    fn tray_save(&mut self) {
        crate::app::App::tray_save(self);
    }
    fn hidden(&mut self) {
        crate::app::App::hidden(self);
    }
    fn background(&mut self) {
        crate::app::App::background(self);
    }
    fn take_notice(&mut self) -> Option<(String, String)> {
        crate::app::App::take_notice(self)
    }
}

/// How the window starts: geometry in physical pixels overriding the viewport
/// builder (benchmarks), and whether it starts hidden in the tray.
#[derive(Debug, Clone, Copy, Default)]
pub struct Pixels {
    pub size: Option<[u32; 2]>,
    pub position: Option<[i32; 2]>,
    /// Start without showing the window, if the app has a tray icon (`--tray`).
    pub start_in_tray: bool,
}

/// Wall-clock phases of one frame.
#[derive(Debug, Clone, Copy, Default)]
pub struct FrameTiming {
    /// `Context::run_ui` (layout and the app's code).
    pub ui: Duration,
    pub tessellate: Duration,
    pub raster: Duration,
    pub present: Duration,
    pub width: u32,
    pub height: u32,
    /// Rows drawn and presented (0 when the frame was identical to the last one).
    pub rows: u32,
    /// Bytes held by the renderer's textures after the frame.
    pub texture_bytes: usize,
}

impl FrameTiming {
    pub fn total(&self) -> Duration {
        self.ui + self.tessellate + self.raster + self.present
    }
}

/// Runs `make`'s app in a window built from `viewport` until it is closed.
pub fn run<A: Shell + 'static>(
    viewport: ViewportBuilder,
    pixels: Pixels,
    make: impl FnOnce(&egui::Context) -> A + 'static,
) -> Result<(), Box<dyn std::error::Error>> {
    let event_loop = EventLoop::<UserEvent>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();
    let mut runner = Runner {
        ctx: egui::Context::default(),
        viewport,
        pixels,
        proxy,
        make: Some(Box::new(make)),
        app: None,
        win: None,
        renderer: Renderer::default(),
        repaint_at: None,
        frame_pending: true,
        force_full: true,
        stale: false,
        frames: 0,
        child: Child::default(),
        tray: None,
        tray_info: None,
        hidden: false,
        told: false,
        focused: true,
    };
    event_loop.run_app(&mut runner)?;
    Ok(())
}

enum UserEvent {
    /// A repaint requested from any thread, due at the given time, and the number
    /// of passes egui had completed when it was requested.
    Wake(Instant, u64),
    AccessKit(accesskit_winit::Event),
    Tray(TrayEvent),
}

impl From<accesskit_winit::Event> for UserEvent {
    fn from(e: accesskit_winit::Event) -> Self {
        Self::AccessKit(e)
    }
}

type Make<A> = Box<dyn FnOnce(&egui::Context) -> A>;

struct Win {
    window: Rc<Window>,
    state: egui_winit::State,
    surface: softbuffer::Surface<Rc<Window>, Rc<Window>>,
    info: ViewportInfo,
    /// Size of the last presented buffer.
    presented: Option<(u32, u32)>,
}

/// The optional native child window.
#[derive(Default)]
struct Child {
    window: Option<Window>,
    /// Creation was attempted and failed; it is not retried.
    failed: bool,
    rect: Option<ChildRect>,
    visible: bool,
}

struct Runner<A> {
    ctx: egui::Context,
    viewport: ViewportBuilder,
    pixels: Pixels,
    proxy: EventLoopProxy<UserEvent>,
    make: Option<Make<A>>,
    app: Option<A>,
    win: Option<Win>,
    renderer: Renderer,
    repaint_at: Option<Instant>,
    /// egui asked for a frame (as opposed to a system repaint of the window).
    frame_pending: bool,
    /// The system needs the whole window presented (part of it was invalidated,
    /// uncovered or resized).
    force_full: bool,
    /// Rows have been presented partially (or not at all) since the last full present.
    stale: bool,
    frames: u64,
    child: Child,
    tray: Option<Tray>,
    /// What the tray icon shows now.
    tray_info: Option<TrayInfo>,
    /// The window is closed into the tray.
    hidden: bool,
    /// The note about running in the tray was shown (once per run).
    told: bool,
    /// The window has the keyboard focus.
    focused: bool,
}

impl<A: Shell> Runner<A> {
    fn create(&mut self, event_loop: &ActiveEventLoop) -> Result<(), Box<dyn std::error::Error>> {
        let builder = self.viewport.clone().with_visible(false);
        let mut attrs = egui_winit::create_winit_window_attributes(&self.ctx, builder.clone());
        if let Some([w, h]) = self.pixels.size {
            attrs = attrs.with_inner_size(winit::dpi::PhysicalSize::new(w, h));
        }
        let window = Rc::new(event_loop.create_window(attrs)?);
        egui_winit::apply_viewport_builder_to_window(&self.ctx, &window, &builder);
        if let Some([w, h]) = self.pixels.size {
            // The builder sizes the window in points; benchmarks want exact pixels.
            let _ = window.request_inner_size(winit::dpi::PhysicalSize::new(w, h));
        }
        if let Some([x, y]) = self.pixels.position {
            window.set_outer_position(winit::dpi::PhysicalPosition::new(x, y));
        }
        let context = softbuffer::Context::new(window.clone())?;
        let surface = softbuffer::Surface::new(&context, window.clone())?;
        let mut state = egui_winit::State::new(
            self.ctx.clone(),
            ViewportId::ROOT,
            event_loop,
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(MAX_TEXTURE_SIDE),
        );
        // AccessKit must be set up before the window is first shown.
        state.init_accesskit(event_loop, &window, self.proxy.clone());
        let mut info = ViewportInfo::default();
        egui_winit::update_viewport_info(&mut info, &self.ctx, &window, true);
        let proxy = self.proxy.clone();
        self.ctx.set_request_repaint_callback(move |r| {
            let now = Instant::now();
            let when = now
                .checked_add(r.delay)
                .unwrap_or_else(|| now + Duration::from_secs(86_400));
            let _ = proxy.send_event(UserEvent::Wake(when, r.current_cumulative_pass_nr));
        });
        if let Some(make) = self.make.take() {
            self.app = Some(make(&self.ctx));
        }
        self.win = Some(Win {
            window,
            state,
            surface,
            info,
            presented: None,
        });
        Ok(())
    }

    fn schedule(&mut self, when: Instant) {
        self.repaint_at = Some(self.repaint_at.map_or(when, |t| t.min(when)));
    }

    fn request_frame(&mut self) {
        self.frame_pending = true;
        if let Some(win) = &self.win {
            win.window.request_redraw();
        }
    }

    /// Renders and presents a frame. Returns `false` when the app asked to close.
    fn paint(&mut self) -> bool {
        let (Some(win), Some(app)) = (&mut self.win, &mut self.app) else {
            return true;
        };
        let size = win.window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            // Minimized.
            return true;
        };
        if !self.frame_pending && win.presented == Some((size.width, size.height)) {
            // A system repaint: present the last frame again if the buffer still holds
            // it (always on Windows and X11; Wayland may hand out an older buffer, which
            // is then drawn in full).
            if let Ok(buffer) = win.surface.buffer_mut() {
                if buffer.age() == 1 {
                    let _ = buffer.present();
                    self.force_full = false;
                    self.stale = false;
                    return true;
                }
            }
        }
        self.frame_pending = false;

        let t0 = Instant::now();
        egui_winit::update_viewport_info(&mut win.info, &self.ctx, &win.window, false);
        win.state
            .egui_input_mut()
            .viewports
            .insert(ViewportId::ROOT, win.info.clone());
        let mut raw = win.state.take_egui_input(&win.window);
        app.filter_input(&mut raw);
        let out = self.ctx.run_ui(raw, |ui| app.show(ui));
        let t1 = Instant::now();
        win.state
            .handle_platform_output(&win.window, out.platform_output);
        let prims = self.ctx.tessellate(out.shapes, out.pixels_per_point);
        let t2 = Instant::now();

        if win.surface.resize(w, h).is_err() {
            return true;
        }
        let Ok(mut buffer) = win.surface.buffer_mut() else {
            return true;
        };
        // The buffer holds the previous frame only when it was presented at this size.
        let reuse = buffer.age() == 1 && win.presented == Some((size.width, size.height));
        let clear = self.ctx.global_style().visuals.panel_fill;
        self.renderer.paint(
            &mut buffer,
            size.width as usize,
            size.height as usize,
            out.pixels_per_point,
            clear,
            &prims,
            out.textures_delta,
            reuse,
        );
        let t3 = Instant::now();
        if self.frames == 0 && !self.pixels.start_in_tray {
            win.window.set_visible(true);
        }
        let damage = self.renderer.damage();
        let rows: usize = damage.iter().map(|r| r.len()).sum();
        // No immediate next frame: the interaction has settled.
        let settled = out
            .viewport_output
            .get(&ViewportId::ROOT)
            .is_none_or(|vp| !vp.repaint_delay.is_zero());
        let plan = present_plan(
            rows,
            size.height as usize,
            self.force_full || self.frames == 0,
            settled && self.stale,
        );
        match plan {
            Present::Full => {
                self.force_full = false;
                self.stale = false;
            }
            Present::Partial | Present::Skip => self.stale = true,
        }
        if plan == Present::Full {
            let _ = buffer.present();
        } else if plan == Present::Partial {
            let rects: Vec<softbuffer::Rect> = damage
                .iter()
                .filter_map(|r| {
                    Some(softbuffer::Rect {
                        x: 0,
                        y: r.start as u32,
                        width: w,
                        height: NonZeroU32::new(r.len() as u32)?,
                    })
                })
                .collect();
            let _ = buffer.present_with_damage(&rects);
        }
        let t4 = Instant::now();
        win.presented = Some((size.width, size.height));
        if self.frames == 0 {
            crate::app::trace("first present");
        }
        self.frames += 1;

        let timing = FrameTiming {
            ui: t1 - t0,
            tessellate: t2 - t1,
            raster: t3 - t2,
            present: t4 - t3,
            width: size.width,
            height: size.height,
            rows: rows as u32,
            texture_bytes: self.renderer.texture_bytes(),
        };
        let keep = app.frame_done(&timing);
        if let Some(vp) = out.viewport_output.get(&ViewportId::ROOT) {
            if vp.repaint_delay.is_zero() {
                self.request_frame();
            } else if let Some(when) = Instant::now().checked_add(vp.repaint_delay) {
                self.schedule(when);
            }
            if vp.commands.contains(&ViewportCommand::Close) {
                return false;
            }
            if let Some(win) = &mut self.win {
                let mut actions = Vec::new();
                egui_winit::process_viewport_commands(
                    &self.ctx,
                    &mut win.info,
                    vp.commands.iter().cloned(),
                    &win.window,
                    &mut actions,
                );
            }
        }
        keep
    }

    /// Creates, moves, shows or hides the child window as the app asks.
    fn sync_child(&mut self, event_loop: &ActiveEventLoop) {
        let (Some(win), Some(app)) = (&self.win, &mut self.app) else {
            return;
        };
        let want = app.child_window();
        let child = &mut self.child;
        let Some(window) = &child.window else {
            let Some(rect) = want.filter(|_| !child.failed) else {
                return;
            };
            match create_child(event_loop, &win.window, rect) {
                Some((window, handle)) => {
                    child.window = Some(window);
                    child.rect = Some(rect);
                    child.visible = true;
                    app.child_window_created(Some(handle));
                }
                None => {
                    child.failed = true;
                    app.child_window_created(None);
                }
            }
            return;
        };
        if let Some(rect) = want {
            if child.rect != Some(rect) {
                place_child(window, rect);
                child.rect = Some(rect);
            }
        }
        if want.is_some() != child.visible {
            child.visible = want.is_some();
            window.set_visible(child.visible);
        }
    }

    /// Adds, updates or removes the tray icon as the app asks.
    fn sync_tray(&mut self) {
        let notice = self.app.as_mut().and_then(Shell::take_notice);
        if let (Some((title, text)), Some(tray)) = (notice, &self.tray) {
            // In front, the status bar says it already.
            if self.hidden || !self.focused {
                tray.notify(&title, &text);
            }
        }
        let want = self.app.as_ref().and_then(Shell::tray);
        if want == self.tray_info && (want.is_some() == self.tray.is_some()) {
            return;
        }
        match &want {
            None => self.tray = None,
            Some(info) => match &self.tray {
                Some(tray) => tray.update(info),
                None => {
                    let proxy = self.proxy.clone();
                    self.tray = Tray::new(info, move |e| {
                        let _ = proxy.send_event(UserEvent::Tray(e));
                    });
                }
            },
        }
        self.tray_info = want;
        if self.hidden && self.tray.is_none() {
            // Nothing would bring the window back.
            self.show_window();
        }
    }

    /// Closes the window into the tray, leaving the app running.
    fn hide_window(&mut self) {
        let Some(win) = &mut self.win else { return };
        egui_winit::update_viewport_info(&mut win.info, &self.ctx, &win.window, false);
        win.window.set_visible(false);
        self.hidden = true;
        if let Some(app) = &mut self.app {
            app.hidden();
        }
        if !self.told {
            self.told = true;
            if let Some(tray) = &self.tray {
                tray.notify(
                    "ReplayRack is still recording",
                    "Replays are still kept. To quit, right-click this icon and choose Exit.",
                );
            }
        }
    }

    fn minimized(&self) -> bool {
        self.win
            .as_ref()
            .is_some_and(|w| w.window.is_minimized() == Some(true))
    }

    fn show_window(&mut self) {
        let Some(win) = &self.win else { return };
        self.hidden = false;
        win.window.set_visible(true);
        win.window.set_minimized(false);
        win.window.focus_window();
        self.force_full = true;
        self.request_frame();
    }

    fn close(&mut self, event_loop: &ActiveEventLoop) {
        self.tray = None;
        if let Some(win) = &mut self.win {
            // The window may have moved or resized since the last frame (by its frame,
            // without input reaching egui): read its geometry now, for saving.
            egui_winit::update_viewport_info(&mut win.info, &self.ctx, &win.window, false);
            // Hide at once; saving the cache and settings can take a moment.
            win.window.set_visible(false);
        }
        if let (Some(app), Some(win)) = (&mut self.app, &self.win) {
            app.shutdown(&win.info);
        }
        self.app = None;
        self.child = Child::default();
        self.win = None;
        event_loop.exit();
    }
}

impl<A: Shell> ApplicationHandler<UserEvent> for Runner<A> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.win.is_some() {
            return;
        }
        if let Err(e) = self.create(event_loop) {
            eprintln!("window: {e}");
            event_loop.exit();
            return;
        }
        // The first frame is drawn before the window is shown.
        if !self.paint() {
            self.close(event_loop);
            return;
        }
        self.sync_child(event_loop);
        self.sync_tray();
        if self.pixels.start_in_tray {
            if self.tray.is_some() {
                // Started with the system: stay in the tray, without the note
                // about closing into it.
                self.hidden = true;
                self.told = true;
                if let Some(app) = &mut self.app {
                    app.hidden();
                }
            } else if let Some(win) = &self.win {
                // Nothing to keep running in the tray: open normally.
                win.window.set_visible(true);
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            // Hidden or minimized: nothing is drawn, but results are taken in.
            UserEvent::Wake(..) if self.hidden || self.minimized() => {
                if let Some(app) = &mut self.app {
                    app.background();
                }
                self.sync_tray();
            }
            // A request made during a pass is already in that pass's `repaint_delay`.
            UserEvent::Wake(when, pass) => {
                if pass == self.ctx.cumulative_pass_nr() {
                    self.schedule(when);
                }
            }
            UserEvent::Tray(TrayEvent::Open) => self.show_window(),
            UserEvent::Tray(TrayEvent::SaveReplay) => {
                if let Some(app) = &mut self.app {
                    app.tray_save();
                }
            }
            UserEvent::Tray(TrayEvent::Exit) => self.close(event_loop),
            UserEvent::AccessKit(event) => {
                let Some(win) = &mut self.win else { return };
                use accesskit_winit::WindowEvent as Ak;
                match event.window_event {
                    Ak::InitialTreeRequested => {
                        self.ctx.enable_accesskit();
                        self.request_frame();
                    }
                    Ak::ActionRequested(request) => {
                        win.state.on_accesskit_action_request(request);
                        self.request_frame();
                    }
                    Ak::AccessibilityDeactivated => self.ctx.disable_accesskit(),
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(win) = &mut self.win else { return };
        if id != win.window.id() {
            // The child window is drawn by another process; its events are not ours.
            return;
        }
        match event {
            WindowEvent::RedrawRequested => {
                // A redraw egui did not ask for, or one with part of the window invalid
                // (uncovered, or drawn over by a tooltip or shadow): Windows validates the
                // whole window after this event, so the frame must be presented in full.
                if !self.frame_pending || invalid_region(&win.window) {
                    self.force_full = true;
                }
                if !self.paint() {
                    self.close(event_loop);
                    return;
                }
                self.sync_child(event_loop);
                self.sync_tray();
            }
            WindowEvent::CloseRequested if self.tray.is_some() => self.hide_window(),
            WindowEvent::CloseRequested => self.close(event_loop),
            event => {
                if let WindowEvent::Focused(f) = event {
                    self.focused = f;
                }
                let resized = matches!(
                    event,
                    WindowEvent::Resized(_)
                        | WindowEvent::ScaleFactorChanged { .. }
                        | WindowEvent::Occluded(false)
                );
                // The compositor may have discarded the window's surface (minimise,
                // occlusion, focus and monitor changes), so the next frame is presented
                // in full rather than only its changed rows. These events are rare.
                if resized
                    || matches!(
                        event,
                        WindowEvent::Focused(_)
                            | WindowEvent::CursorEntered { .. }
                            | WindowEvent::CursorLeft { .. }
                            | WindowEvent::Moved(_)
                    )
                {
                    self.force_full = true;
                }
                if matches!(event, WindowEvent::Moved(_) | WindowEvent::Resized(_)) {
                    egui_winit::update_viewport_info(&mut win.info, &self.ctx, &win.window, false);
                }
                let response = win.state.on_window_event(&win.window, &event);
                if response.repaint || resized {
                    self.request_frame();
                }
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        match self.repaint_at {
            Some(t) if t <= Instant::now() => {
                self.repaint_at = None;
                self.request_frame();
                event_loop.set_control_flow(ControlFlow::Wait);
            }
            Some(t) => event_loop.set_control_flow(ControlFlow::WaitUntil(t)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

/// How a frame reaches the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Present {
    /// Nothing changed and the screen shows the buffer.
    Skip,
    /// Only the changed rows.
    Partial,
    Full,
}

/// Chooses how to present a frame that changed `rows` of `height` rows. `forced`:
/// the system needs the whole window (a part was invalidated, uncovered or resized).
/// `settle`: the interaction is over and earlier frames were presented partially;
/// presenting everything once then repairs any invalidation that went unnoticed.
fn present_plan(rows: usize, height: usize, forced: bool, settle: bool) -> Present {
    if forced || settle || rows >= height {
        Present::Full
    } else if rows > 0 {
        Present::Partial
    } else {
        Present::Skip
    }
}

/// Creates a borderless, inactive child window of `parent` at `rect`, returning it
/// and its native handle. Fails where child windows are unsupported (Wayland).
fn create_child(
    event_loop: &ActiveEventLoop,
    parent: &Window,
    rect: ChildRect,
) -> Option<(Window, u64)> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let parent_handle = parent.window_handle().ok()?.as_raw();
    if !matches!(
        parent_handle,
        RawWindowHandle::Win32(_) | RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_)
    ) {
        return None;
    }
    let attrs = Window::default_attributes()
        .with_title("ReplayRack video")
        .with_decorations(false)
        .with_resizable(false)
        .with_active(false)
        .with_position(winit::dpi::PhysicalPosition::new(rect.x, rect.y))
        .with_inner_size(winit::dpi::PhysicalSize::new(
            rect.width.max(1),
            rect.height.max(1),
        ));
    // SAFETY: `parent_handle` belongs to our own window, which outlives the child
    // (the runner drops the child first).
    let attrs = unsafe { attrs.with_parent_window(Some(parent_handle)) };
    let window = event_loop.create_window(attrs).ok()?;
    let handle = match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => {
            #[cfg(windows)]
            {
                use windows::Win32::Foundation::HWND;
                use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
                // A disabled child passes mouse input to its parent, so clicks on the
                // video reach the UI and the keyboard focus never leaves it.
                // SAFETY: the handle belongs to the window just created.
                let _ = unsafe { EnableWindow(HWND(h.hwnd.get() as *mut _), false) };
            }
            h.hwnd.get() as u64
        }
        // `c_ulong` is `u64` on 64-bit Linux but narrower on other targets.
        #[allow(clippy::unnecessary_cast)]
        RawWindowHandle::Xlib(h) => h.window as u64,
        RawWindowHandle::Xcb(h) => u64::from(h.window.get()),
        _ => return None,
    };
    Some((window, handle))
}

fn place_child(window: &Window, rect: ChildRect) {
    window.set_outer_position(winit::dpi::PhysicalPosition::new(rect.x, rect.y));
    let _ = window.request_inner_size(winit::dpi::PhysicalSize::new(
        rect.width.max(1),
        rect.height.max(1),
    ));
}

/// Whether part of the window is waiting to be repainted (Windows; elsewhere the
/// presentation is never validated behind our back).
fn invalid_region(window: &Window) -> bool {
    #[cfg(windows)]
    {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let Ok(handle) = window.window_handle() else {
            return true;
        };
        let RawWindowHandle::Win32(h) = handle.as_raw() else {
            return true;
        };
        let hwnd = windows::Win32::Foundation::HWND(h.hwnd.get() as *mut _);
        // SAFETY: `hwnd` is this window's handle; no rectangle is written.
        unsafe { windows::Win32::Graphics::Gdi::GetUpdateRect(hwnd, None, false) }.as_bool()
    }
    #[cfg(not(windows))]
    {
        let _ = window;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::{present_plan, Present};

    #[test]
    fn present_plan_forces_full_presents() {
        // Normal frames: changed rows only, nothing when identical.
        assert_eq!(present_plan(64, 800, false, false), Present::Partial);
        assert_eq!(present_plan(0, 800, false, false), Present::Skip);
        assert_eq!(present_plan(800, 800, false, false), Present::Full);
        // A system invalidation during a partial or identical frame (the black
        // top panel): the whole window is presented.
        assert_eq!(present_plan(64, 800, true, false), Present::Full);
        assert_eq!(present_plan(0, 800, true, false), Present::Full);
        // Settling after partial presents repairs anything missed.
        assert_eq!(present_plan(0, 800, false, true), Present::Full);
    }
}
