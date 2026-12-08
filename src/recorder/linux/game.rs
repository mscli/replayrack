//! Which X11 window is a game, and what it is called.
//!
//! A game is the active window when it covers its whole monitor (the window
//! manager says it is fullscreen, or its frame does) and does not belong to a
//! program known not to be one (browsers, players, the shell). Programs listed in
//! the settings count as games in a window too. The process comes from
//! `_NET_WM_PID` and its program from `/proc`; the name is the window title.

use std::path::Path;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{self, Atom, AtomEnum, ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

/// A game window.
#[derive(Debug, Clone, PartialEq)]
pub struct Game {
    pub window: Window,
    pub pid: u32,
    pub name: String,
    /// Size in pixels; a change means the game changed resolution.
    pub size: (i32, i32),
    /// Covers its whole monitor (fullscreen or borderless), rather than being a
    /// listed game in a window.
    pub fullscreen: bool,
}

/// A monitor's area of the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Monitor {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// The atoms the recorder asks about, interned once.
pub struct Atoms {
    pub net_active_window: Atom,
    pub net_supporting_wm_check: Atom,
    pub net_wm_pid: Atom,
    pub net_wm_state: Atom,
    pub net_wm_state_fullscreen: Atom,
    pub net_wm_name: Atom,
    pub utf8_string: Atom,
}

impl Atoms {
    pub fn intern(conn: &RustConnection) -> Option<Self> {
        let names = [
            "_NET_ACTIVE_WINDOW",
            "_NET_SUPPORTING_WM_CHECK",
            "_NET_WM_PID",
            "_NET_WM_STATE",
            "_NET_WM_STATE_FULLSCREEN",
            "_NET_WM_NAME",
            "UTF8_STRING",
        ];
        let cookies: Vec<_> = names
            .iter()
            .map(|n| conn.intern_atom(false, n.as_bytes()))
            .collect::<Result<_, _>>()
            .ok()?;
        let mut atoms = cookies.into_iter().map(|c| c.reply().ok().map(|r| r.atom));
        let mut next = || atoms.next().flatten();
        Some(Self {
            net_active_window: next()?,
            net_supporting_wm_check: next()?,
            net_wm_pid: next()?,
            net_wm_state: next()?,
            net_wm_state_fullscreen: next()?,
            net_wm_name: next()?,
            utf8_string: next()?,
        })
    }
}

/// Programs that fill the screen without being games.
const NOT_GAMES: &[&str] = &[
    "brave",
    "chrome",
    "chromium",
    "code",
    "discord",
    "firefox",
    "firefox-bin",
    "gnome-shell",
    "gnome-terminal-server",
    "kitty",
    "konsole",
    "kwin_x11",
    "mpv",
    "mutter",
    "nautilus",
    "obs",
    "opera",
    "plasmashell",
    "replayrack",
    "spotify",
    "steam",
    "steamwebhelper",
    "totem",
    "vivaldi",
    "vlc",
    "xfwm4",
    "xterm",
];

/// Whether a program is known to fill the screen without being a game.
pub fn not_a_game(file: &str) -> bool {
    NOT_GAMES.contains(&file)
}

/// The active window: what the window manager says (`_NET_ACTIVE_WINDOW`), or
/// without one, the top-level window holding keyboard focus.
pub fn active_window(conn: &RustConnection, root: Window, atoms: &Atoms) -> Option<Window> {
    if let Some(w) = window_property(conn, root, atoms.net_active_window) {
        return (w != 0).then_some(w);
    }
    let focus = conn.get_input_focus().ok()?.reply().ok()?.focus;
    if focus == 0 || focus == u32::from(xproto::InputFocus::POINTER_ROOT) || focus == root {
        return None;
    }
    top_level(conn, root, focus)
}

/// Whether an EWMH window manager runs: without one, no window is ever marked
/// fullscreen, and the active window must be asked for each time.
pub fn has_wm(conn: &RustConnection, root: Window, atoms: &Atoms) -> bool {
    window_property(conn, root, atoms.net_supporting_wm_check).is_some_and(|w| w != 0)
}

/// `window` as a game, if it is one. `games` lists program names that count as
/// games whatever their window size.
pub fn detect(
    conn: &RustConnection,
    root: Window,
    atoms: &Atoms,
    window: Window,
    own_pid: u32,
    games: &[String],
) -> Option<Game> {
    if window == 0 || window == root {
        return None;
    }
    let attributes = conn.get_window_attributes(window).ok()?.reply().ok()?;
    if attributes.map_state != xproto::MapState::VIEWABLE {
        return None;
    }
    let pid = window_pid(conn, atoms, window);
    if pid == 0 || pid == own_pid {
        return None;
    }
    let exe = process_exe(pid);
    let file = exe.as_ref().map(|e| e.file.clone()).unwrap_or_default();
    let listed = games.iter().any(|g| {
        let g = g.to_lowercase();
        g == file || g.strip_suffix(".exe") == Some(&file) || file.strip_suffix(".exe") == Some(&g)
    });
    let area = geometry(conn, root, window)?;
    let fullscreen = marked_fullscreen(conn, atoms, window)
        || fills(&area, &monitor_of(conn, root, window).unwrap_or_default());
    if !listed && (NOT_GAMES.contains(&file.as_str()) || !fullscreen) {
        return None;
    }
    let size = (area.w as i32, area.h as i32);
    if size.0 < 320 || size.1 < 200 {
        return None;
    }
    let name = pick_name(&title(conn, atoms, window), exe.as_ref().map(Exe::stem));
    Some(Game {
        window,
        pid,
        name,
        size,
        fullscreen,
    })
}

/// A window's place on the screen.
pub fn geometry(conn: &RustConnection, root: Window, window: Window) -> Option<Monitor> {
    let geometry = conn.get_geometry(window).ok()?.reply().ok()?;
    let at = conn
        .translate_coordinates(window, root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    Some(Monitor {
        x: i32::from(at.dst_x),
        y: i32::from(at.dst_y),
        w: u32::from(geometry.width),
        h: u32::from(geometry.height),
    })
}

/// The window's current size, or `None` if it is gone or not shown.
pub fn client_size(conn: &RustConnection, window: Window) -> Option<(i32, i32)> {
    let attributes = conn.get_window_attributes(window).ok()?.reply().ok()?;
    if attributes.map_state != xproto::MapState::VIEWABLE {
        return None;
    }
    let geometry = conn.get_geometry(window).ok()?.reply().ok()?;
    Some((i32::from(geometry.width), i32::from(geometry.height)))
}

/// Whether the window still exists.
pub fn exists(conn: &RustConnection, window: Window) -> bool {
    conn.get_window_attributes(window)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some()
}

/// The monitors, from RandR; the whole screen if it has none.
pub fn monitors(conn: &RustConnection, root: Window) -> Vec<Monitor> {
    let listed: Vec<Monitor> = conn
        .randr_get_monitors(root, true)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| {
            r.monitors
                .iter()
                .map(|m| Monitor {
                    x: i32::from(m.x),
                    y: i32::from(m.y),
                    w: u32::from(m.width),
                    h: u32::from(m.height),
                })
                .collect()
        })
        .unwrap_or_default();
    if !listed.is_empty() {
        return listed;
    }
    let screen = conn
        .get_geometry(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|g| Monitor {
            x: 0,
            y: 0,
            w: u32::from(g.width),
            h: u32::from(g.height),
        });
    screen.into_iter().collect()
}

/// The monitor showing most of `window`.
pub fn monitor_of(conn: &RustConnection, root: Window, window: Window) -> Option<Monitor> {
    let area = geometry(conn, root, window)?;
    monitors(conn, root)
        .into_iter()
        .max_by_key(|m| overlap(&area, m))
}

fn overlap(a: &Monitor, b: &Monitor) -> i64 {
    let w = (a.x + a.w as i32).min(b.x + b.w as i32) - a.x.max(b.x);
    let h = (a.y + a.h as i32).min(b.y + b.h as i32) - a.y.max(b.y);
    if w <= 0 || h <= 0 {
        0
    } else {
        i64::from(w) * i64::from(h)
    }
}

/// Whether `window` covers all of `monitor`.
fn fills(window: &Monitor, monitor: &Monitor) -> bool {
    monitor.w > 0
        && window.x <= monitor.x
        && window.y <= monitor.y
        && window.x + window.w as i32 >= monitor.x + monitor.w as i32
        && window.y + window.h as i32 >= monitor.y + monitor.h as i32
}

fn marked_fullscreen(conn: &RustConnection, atoms: &Atoms, window: Window) -> bool {
    conn.get_property(false, window, atoms.net_wm_state, AtomEnum::ATOM, 0, 64)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|v| v.collect::<Vec<_>>()))
        .is_some_and(|states| states.contains(&atoms.net_wm_state_fullscreen))
}

/// The process that owns a window, or 0.
pub fn window_pid(conn: &RustConnection, atoms: &Atoms, window: Window) -> u32 {
    conn.get_property(false, window, atoms.net_wm_pid, AtomEnum::CARDINAL, 0, 1)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32()?.next())
        .unwrap_or(0)
}

fn window_property(conn: &RustConnection, window: Window, atom: Atom) -> Option<Window> {
    conn.get_property(false, window, atom, AtomEnum::WINDOW, 0, 1)
        .ok()?
        .reply()
        .ok()?
        .value32()?
        .next()
}

/// The top-level ancestor (child of the root) of `window`.
fn top_level(conn: &RustConnection, root: Window, mut window: Window) -> Option<Window> {
    for _ in 0..64 {
        let tree = conn.query_tree(window).ok()?.reply().ok()?;
        if tree.parent == root || tree.parent == 0 {
            return Some(window);
        }
        window = tree.parent;
    }
    None
}

/// The window title: `_NET_WM_NAME`, else `WM_NAME`.
fn title(conn: &RustConnection, atoms: &Atoms, window: Window) -> String {
    let text = |atom: Atom, kind: Atom| {
        conn.get_property(false, window, atom, kind, 0, 256)
            .ok()
            .and_then(|c| c.reply().ok())
            .filter(|r| r.format == 8 && !r.value.is_empty())
            .map(|r| String::from_utf8_lossy(&r.value).into_owned())
    };
    text(atoms.net_wm_name, atoms.utf8_string)
        .or_else(|| text(AtomEnum::WM_NAME.into(), AtomEnum::STRING.into()))
        .unwrap_or_default()
}

/// Whether a process is still running.
pub fn running(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
        !s.rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with('Z')
    })
}

/// A process's program.
#[derive(Debug, Clone, PartialEq)]
pub struct Exe {
    /// The file name, lower case: `game.exe`, `factorygame`.
    pub file: String,
}

impl Exe {
    /// `Foo-Win64-Shipping.exe` → `Foo`.
    pub fn stem(&self) -> String {
        exe_stem(&self.file)
    }
}

/// The program a process runs. Windows games under Wine or Proton run as
/// `wine-preloader`; for those, the Windows program on the command line counts.
pub fn process_exe(pid: u32) -> Option<Exe> {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()))
        .unwrap_or_default();
    let exe = exe.trim_end_matches(" (deleted)").to_owned();
    let file = if exe.is_empty() || exe.starts_with("wine") {
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let first = cmdline.split(|&b| b == 0).next().unwrap_or(&[]);
        let first = String::from_utf8_lossy(first);
        windows_file_name(&first)
            .filter(|f| !f.starts_with("wine"))
            .or_else(|| (!exe.is_empty()).then(|| exe.clone()))?
    } else {
        exe
    };
    Some(Exe {
        file: file.to_lowercase(),
    })
}

/// The last part of a path with either kind of separator.
fn windows_file_name(path: &str) -> Option<String> {
    let name = path.rsplit(['\\', '/']).next()?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// `Foo-Win64-Shipping.exe` → `Foo`.
fn exe_stem(file: &str) -> String {
    let stem = Path::new(file)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    stem.trim_end_matches("-win64-shipping")
        .trim_end_matches("-Win64-Shipping")
        .to_owned()
}

/// The window title, else the program's name.
fn pick_name(title: &str, stem: Option<String>) -> String {
    let title = title.trim();
    if !title.is_empty() {
        return title.to_owned();
    }
    stem.filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Game".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(exe_stem("foo-win64-shipping.exe"), "foo");
        assert_eq!(exe_stem("cs2"), "cs2");
        assert_eq!(pick_name(" Hades II ", Some("hades2".into())), "Hades II");
        assert_eq!(pick_name("", Some("cs2".into())), "cs2");
        assert_eq!(pick_name("", None), "Game");
        assert_eq!(
            windows_file_name(r"Z:\Games\Foo\Foo.exe").as_deref(),
            Some("Foo.exe")
        );
        assert_eq!(
            windows_file_name("/home/me/.steam/game/Game.exe").as_deref(),
            Some("Game.exe")
        );
        assert_eq!(windows_file_name(""), None);
    }

    #[test]
    fn covering_a_monitor() {
        let m = Monitor {
            x: 1920,
            y: 0,
            w: 2560,
            h: 1440,
        };
        assert!(fills(&m, &m));
        assert!(fills(
            &Monitor {
                x: 1900,
                y: 0,
                w: 2600,
                h: 1440
            },
            &m
        ));
        assert!(!fills(
            &Monitor {
                x: 1920,
                y: 0,
                w: 2559,
                h: 1440
            },
            &m
        ));
        assert_eq!(overlap(&m, &m), 2560 * 1440);
        assert_eq!(
            overlap(
                &Monitor {
                    x: 0,
                    y: 0,
                    w: 1920,
                    h: 1080
                },
                &m
            ),
            0
        );
    }

    #[test]
    fn own_process_runs() {
        assert!(running(std::process::id()));
        assert!(!running(u32::MAX - 1));
        let exe = process_exe(std::process::id()).unwrap();
        assert!(!exe.file.is_empty());
    }
}
