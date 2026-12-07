//! Which window is a game, and what it is called.
//!
//! A game is a visible top-level window that covers its whole monitor (exclusive or
//! borderless fullscreen) and does not belong to a program known not to be one
//! (browsers, players, the shell). Programs listed in the settings count as games
//! in a window too. The name comes from the program's version resource.

use std::path::Path;
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, RECT};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetClientRect, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible,
};

/// A game window.
#[derive(Debug, Clone, PartialEq)]
pub struct Game {
    pub hwnd: isize,
    pub pid: u32,
    pub name: String,
    /// Client area size in pixels; a change means the game changed resolution.
    pub size: (i32, i32),
    /// Covers its whole monitor (fullscreen or borderless), rather than being a
    /// listed game in a window.
    pub fullscreen: bool,
}

/// Programs that fill the screen without being games.
const NOT_GAMES: &[&str] = &[
    "applicationframehost.exe",
    "brave.exe",
    "chrome.exe",
    "replayrack.exe",
    "code.exe",
    "discord.exe",
    "explorer.exe",
    "firefox.exe",
    "lockapp.exe",
    "medal.exe",
    "mpc-hc64.exe",
    "mpv.exe",
    "msedge.exe",
    "nvidia app.exe",
    "obs64.exe",
    "opera.exe",
    "potplayermini64.exe",
    "powerpnt.exe",
    "searchhost.exe",
    "shellexperiencehost.exe",
    "spotify.exe",
    "startmenuexperiencehost.exe",
    "steamwebhelper.exe",
    "textinputhost.exe",
    "vivaldi.exe",
    "vlc.exe",
    "windowsterminal.exe",
];

/// Window classes of the desktop and taskbar.
const SHELL_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
];

/// `hwnd` as a game, if it is one. `games` lists program names that count as games
/// whatever their window size.
pub fn detect(hwnd: HWND, own_pid: u32, games: &[String]) -> Option<Game> {
    // SAFETY: plain queries on a window handle; a stale handle makes them fail.
    unsafe {
        if hwnd.is_invalid() || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == own_pid {
            return None;
        }
        if SHELL_CLASSES.contains(&class_name(hwnd).as_str()) {
            return None;
        }
        let exe = process_path(pid);
        let file = exe
            .as_deref()
            .and_then(|p| Path::new(p).file_name())
            .map(|f| f.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let listed = games.iter().any(|g| g.eq_ignore_ascii_case(&file));
        let fullscreen = fills_monitor(hwnd);
        if !listed && (NOT_GAMES.contains(&file.as_str()) || !fullscreen) {
            return None;
        }
        let mut client = RECT::default();
        GetClientRect(hwnd, &mut client).ok()?;
        let size = (client.right - client.left, client.bottom - client.top);
        if size.0 < 320 || size.1 < 200 {
            return None;
        }
        let name = pick_name(
            exe.as_deref().and_then(product_name),
            &window_title(hwnd),
            exe.as_deref().map(exe_stem),
        );
        Some(Game {
            hwnd: hwnd.0 as isize,
            pid,
            name,
            size,
            fullscreen,
        })
    }
}

/// The DXGI adapter and output that show `hwnd`'s monitor, for Desktop
/// Duplication; `None` if no output matches.
pub fn monitor_output(hwnd: isize) -> Option<(u32, u32)> {
    // SAFETY: COM-free DXGI enumeration; the interfaces are released on drop.
    unsafe {
        let monitor = MonitorFromWindow(HWND(hwnd as *mut _), MONITOR_DEFAULTTONEAREST);
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        for a in 0u32.. {
            let Ok(adapter) = factory.EnumAdapters1(a) else {
                break;
            };
            for o in 0u32.. {
                let Ok(output) = adapter.EnumOutputs(o) else {
                    break;
                };
                if output.GetDesc().is_ok_and(|d| d.Monitor == monitor) {
                    return Some((a, o));
                }
            }
        }
        None
    }
}

/// The monitor showing most of `hwnd`, as a handle value, and its size in
/// pixels. Cheap enough to ask every second.
pub fn monitor_of(hwnd: isize) -> (isize, (i32, i32)) {
    // SAFETY: plain queries; the info struct is sized.
    unsafe {
        let monitor = MonitorFromWindow(HWND(hwnd as *mut _), MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let size = if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let m = info.rcMonitor;
            (m.right - m.left, m.bottom - m.top)
        } else {
            (0, 0)
        };
        (monitor.0 as isize, size)
    }
}

/// The process that owns a window.
pub fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0;
    // SAFETY: plain query on a window handle.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

/// The current client size of a game window, or `None` if it is gone or minimized.
pub fn client_size(hwnd: isize) -> Option<(i32, i32)> {
    let hwnd = HWND(hwnd as *mut _);
    let mut r = RECT::default();
    // SAFETY: plain queries on a window handle.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            return None;
        }
        GetClientRect(hwnd, &mut r).ok()?;
    }
    Some((r.right - r.left, r.bottom - r.top))
}

unsafe fn fills_monitor(hwnd: HWND) -> bool {
    let mut window = RECT::default();
    if GetWindowRect(hwnd, &mut window).is_err() {
        return false;
    }
    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !GetMonitorInfoW(monitor, &mut info).as_bool() {
        return false;
    }
    let m = info.rcMonitor;
    window.left <= m.left
        && window.top <= m.top
        && window.right >= m.right
        && window.bottom >= m.bottom
}

unsafe fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = GetClassNameW(hwnd, &mut buf);
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

unsafe fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = GetWindowTextW(hwnd, &mut buf);
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// Whether a process is still running, or `None` if that cannot be asked.
pub fn running(pid: u32) -> Option<bool> {
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: the handle is closed before returning.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut code = 0u32;
        let r = GetExitCodeProcess(process, &mut code);
        let _ = CloseHandle(process);
        r.ok()?;
        Some(code == STILL_ACTIVE)
    }
}

/// Full path of a process's executable. Works for most protected processes too,
/// since it needs only limited query access.
fn process_path(pid: u32) -> Option<String> {
    // SAFETY: the handle is closed before returning; the buffer outlives the call.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        r.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// The product name, unless it is only the program's internal name (Unreal games
/// ship as `FactoryGameSteam` and the like), then the window title, then the file
/// name.
fn pick_name(product: Option<String>, title: &str, stem: Option<String>) -> String {
    let internal = |p: &str| {
        !p.contains(' ')
            && stem
                .as_deref()
                .is_some_and(|s| s.to_ascii_lowercase().starts_with(&p.to_ascii_lowercase()))
    };
    let title = title.trim();
    product
        .clone()
        .filter(|p| !internal(p))
        .or_else(|| (!title.is_empty()).then(|| title.to_owned()))
        .or(product)
        .or(stem)
        .unwrap_or_else(|| "Game".into())
}

/// `C:\Games\Foo-Win64-Shipping.exe` → `Foo`.
fn exe_stem(path: &str) -> String {
    let stem = Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    stem.trim_end_matches("-Win64-Shipping").to_owned()
}

/// Product names that describe an engine or launcher rather than the game.
fn generic(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.is_empty()
        || n.contains("unreal engine")
        || n.contains("bootstrap")
        || n == "unity"
        || n.contains("launcher")
}

/// The product name (else the file description) from the executable's version
/// resource, in its first listed language.
fn product_name(path: &str) -> Option<String> {
    let wide: Vec<u16> = path.encode_utf16().chain([0]).collect();
    let file = PCWSTR(wide.as_ptr());
    // SAFETY: `data` is sized by GetFileVersionInfoSizeW; VerQueryValueW returns
    // pointers into it, which are read before `data` is dropped.
    unsafe {
        let size = GetFileVersionInfoSizeW(file, None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(file, None, size, data.as_mut_ptr().cast()).ok()?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        let lang = if VerQueryValueW(
            data.as_ptr().cast(),
            w!("\\VarFileInfo\\Translation"),
            &mut ptr,
            &mut len,
        )
        .as_bool()
            && len >= 4
        {
            let pair = std::slice::from_raw_parts(ptr as *const u16, 2);
            format!("{:04x}{:04x}", pair[0], pair[1])
        } else {
            "040904b0".to_owned()
        };
        for key in ["ProductName", "FileDescription"] {
            let query: Vec<u16> = format!("\\StringFileInfo\\{lang}\\{key}")
                .encode_utf16()
                .chain([0])
                .collect();
            if VerQueryValueW(
                data.as_ptr().cast(),
                PCWSTR(query.as_ptr()),
                &mut ptr,
                &mut len,
            )
            .as_bool()
                && len > 1
            {
                let text = std::slice::from_raw_parts(ptr as *const u16, len as usize);
                let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
                let value = String::from_utf16_lossy(&text[..end]).trim().to_owned();
                if !generic(&value) {
                    return Some(value);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_paths() {
        assert_eq!(exe_stem(r"C:\Games\Foo-Win64-Shipping.exe"), "Foo");
        assert_eq!(exe_stem(r"C:\Games\cs2.exe"), "cs2");
        assert!(generic("Unreal Engine 5"));
        assert!(generic(""));
        assert!(!generic("Overwatch"));
    }

    #[test]
    fn name_choice() {
        let s = |v: &str| Some(v.to_owned());
        assert_eq!(
            pick_name(
                s("FactoryGameSteam"),
                "Satisfactory  ",
                s("FactoryGameSteam")
            ),
            "Satisfactory"
        );
        assert_eq!(
            pick_name(s("Hades II"), "Hades II v1.0", s("Hades2")),
            "Hades II"
        );
        assert_eq!(pick_name(None, "Overwatch", s("Overwatch")), "Overwatch");
        assert_eq!(pick_name(s("cs2"), "", s("cs2")), "cs2");
        assert_eq!(pick_name(None, " ", s("game")), "game");
        assert_eq!(pick_name(None, "", None), "Game");
    }

    #[test]
    fn version_resource_of_a_system_program() {
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
        let name = product_name(&format!(r"{windir}\notepad.exe"));
        assert!(name.is_some_and(|n| !n.is_empty()));
    }

    #[test]
    fn the_desktop_is_not_a_game() {
        use windows::Win32::UI::WindowsAndMessaging::GetShellWindow;
        // SAFETY: no preconditions.
        let shell = unsafe { GetShellWindow() };
        assert_eq!(detect(shell, std::process::id(), &[]), None);
    }
}
