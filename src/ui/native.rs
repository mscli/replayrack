//! Native look and feel: mouse wheel scrolling follows the system setting and is
//! applied at once, the system UI font is used, and the window geometry is restored.

use crate::config::WindowState;
use egui::{self, Event, MouseWheelUnit, TouchPhase, Vec2};

/// Height of one scrolled "line", in points. Windows scrolls three lines per notch
/// by default, so one notch moves 60 points.
const LINE_POINTS: f32 = 20.0;

/// How one wheel notch scrolls.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WheelStep {
    Points(f32),
    Page,
}

impl WheelStep {
    /// Reads the system's lines-per-notch setting.
    pub fn from_system() -> Self {
        match system_lines() {
            Some(u32::MAX) => Self::Page,
            Some(0) => Self::Points(0.0),
            Some(n) => Self::Points(n as f32 * LINE_POINTS),
            None => Self::Points(3.0 * LINE_POINTS),
        }
    }
}

/// Rewrites line-based wheel events (mouse wheels, and precision touchpads on
/// Windows) so egui applies them immediately and by the system step.
///
/// egui spreads line-based scrolling over about 0.1 s. Input inside a touch phase
/// is applied as is, so each converted event is preceded by a `Start` phase.
pub fn rewrite_wheel(events: &mut Vec<Event>, step: WheelStep) {
    if !events.iter().any(|e| {
        matches!(
            e,
            Event::MouseWheel {
                unit: MouseWheelUnit::Line,
                ..
            }
        )
    }) {
        return;
    }
    let mut out = Vec::with_capacity(events.len() + 2);
    for event in events.drain(..) {
        match event {
            Event::MouseWheel {
                unit: MouseWheelUnit::Line,
                delta,
                phase: TouchPhase::Move,
                source,
                modifiers,
            } => {
                let (unit, delta) = match step {
                    WheelStep::Points(points) => (MouseWheelUnit::Point, delta * points),
                    WheelStep::Page => (MouseWheelUnit::Page, delta),
                };
                out.push(Event::MouseWheel {
                    unit,
                    delta: Vec2::ZERO,
                    phase: TouchPhase::Start,
                    source,
                    modifiers,
                });
                out.push(Event::MouseWheel {
                    unit,
                    delta,
                    phase: TouchPhase::Move,
                    source,
                    modifiers,
                });
            }
            other => out.push(other),
        }
    }
    *events = out;
}

/// Native apps jump to a scroll target instead of animating towards it, and show
/// state changes (hover, scroll bars, menus) at once. Without animations, egui also
/// stops repainting continuously while a scroll bar fades.
pub fn apply_style(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| {
        style.scroll_animation = egui::style::ScrollAnimation::none();
        style.animation_time = 0.0;
    });
}

/// Reads the system UI font (Segoe UI on Windows). Call before the window opens.
pub fn system_font() -> Option<Vec<u8>> {
    #[cfg(windows)]
    {
        let dir = std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into());
        std::fs::read(std::path::Path::new(&dir).join("Fonts").join("segoeui.ttf")).ok()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Uses `font` for all proportional text, keeping egui's fonts as fallbacks
/// (for symbols and emoji the system font lacks).
pub fn apply_font(ctx: &egui::Context, font: Vec<u8>) {
    let mut fonts = egui::FontDefinitions::default();
    fonts
        .font_data
        .insert("system".into(), egui::FontData::from_owned(font).into());
    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .insert(0, "system".into());
    ctx.set_fonts(fonts);
}

/// The window icon, decoded from the PNG embedded in the executable.
fn window_icon() -> Option<egui::IconData> {
    let img = image::load_from_memory_with_format(
        include_bytes!("../../assets/replayrack-64.png"),
        image::ImageFormat::Png,
    )
    .ok()?
    .into_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

/// The window builder, restoring the last session's geometry when it is still on screen.
pub fn viewport(saved: Option<WindowState>) -> egui::ViewportBuilder {
    let builder = egui::ViewportBuilder::default()
        .with_title("ReplayRack")
        .with_app_id("replayrack")
        .with_inner_size([1280.0, 800.0])
        .with_min_inner_size([480.0, 320.0]);
    let builder = match window_icon() {
        Some(icon) => builder.with_icon(icon),
        None => builder,
    };
    let Some(w) = saved.filter(|w| w.width >= 200.0 && w.height >= 150.0) else {
        return builder;
    };
    let builder = builder
        .with_inner_size([w.width, w.height])
        .with_maximized(w.maximized);
    if on_screen(w.x, w.y) {
        builder.with_position([w.x, w.y])
    } else {
        builder
    }
}

/// The current window geometry, for saving. Keeps the restored size while maximized
/// or minimized, like native applications do.
pub fn capture(ctx: &egui::Context, previous: Option<WindowState>) -> Option<WindowState> {
    ctx.input(|i| capture_viewport(i.viewport(), previous))
}

/// `capture` from viewport information read from the window directly (on exit, when
/// no frame runs).
pub fn capture_viewport(
    vp: &egui::ViewportInfo,
    previous: Option<WindowState>,
) -> Option<WindowState> {
    let maximized = vp.maximized.unwrap_or(false);
    if maximized || vp.minimized.unwrap_or(false) {
        return previous.map(|p| WindowState { maximized, ..p });
    }
    let outer = vp.outer_rect?;
    let inner = vp.inner_rect?;
    Some(WindowState {
        x: outer.min.x,
        y: outer.min.y,
        width: inner.width(),
        height: inner.height(),
        maximized: false,
    })
}

/// Rough check that a saved position is on the current desktop, so a window from a
/// disconnected monitor does not open out of sight.
#[cfg(windows)]
fn on_screen(x: f32, y: f32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::*;
    // SAFETY: GetSystemMetrics has no preconditions.
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    // Points are never larger than pixels, so a visible position always passes.
    let (x, y) = (x as i32, y as i32);
    x + 100 > vx && x < vx + vw - 100 && y >= vy - 10 && y < vy + vh - 50
}

#[cfg(not(windows))]
fn on_screen(_x: f32, _y: f32) -> bool {
    true
}

#[cfg(windows)]
fn system_lines() -> Option<u32> {
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETWHEELSCROLLLINES, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    };
    let mut lines = 0u32;
    // SAFETY: SPI_GETWHEELSCROLLLINES writes one u32 to the given pointer.
    unsafe {
        SystemParametersInfoW(
            SPI_GETWHEELSCROLLLINES,
            0,
            Some((&mut lines as *mut u32).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .ok()
    .map(|()| lines)
}

#[cfg(not(windows))]
fn system_lines() -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Modifiers, MouseWheelSource};

    fn wheel(unit: MouseWheelUnit, y: f32) -> Event {
        Event::MouseWheel {
            unit,
            delta: Vec2::new(0.0, y),
            phase: TouchPhase::Move,
            source: MouseWheelSource::Wheel,
            modifiers: Modifiers::NONE,
        }
    }

    #[test]
    fn line_events_become_immediate_point_events() {
        let mut events = vec![wheel(MouseWheelUnit::Line, -1.0), Event::Copy];
        rewrite_wheel(&mut events, WheelStep::Points(60.0));
        assert_eq!(events.len(), 3);
        assert!(matches!(
            events[0],
            Event::MouseWheel {
                phase: TouchPhase::Start,
                ..
            }
        ));
        assert_eq!(events[1], wheel(MouseWheelUnit::Point, -60.0));
        assert_eq!(events[2], Event::Copy);
    }

    #[test]
    fn point_events_are_untouched() {
        let mut events = vec![wheel(MouseWheelUnit::Point, 3.0)];
        rewrite_wheel(&mut events, WheelStep::Points(60.0));
        assert_eq!(events, vec![wheel(MouseWheelUnit::Point, 3.0)]);
    }

    #[test]
    fn page_setting_scrolls_by_page() {
        let mut events = vec![wheel(MouseWheelUnit::Line, 1.0)];
        rewrite_wheel(&mut events, WheelStep::Page);
        assert_eq!(events[1], wheel(MouseWheelUnit::Page, 1.0));
    }
}
