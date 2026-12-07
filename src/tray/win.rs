//! The tray icon on Windows: `Shell_NotifyIconW`, owned by a hidden window on its
//! own thread, which receives the icon's clicks and a menu.

use super::{truncate_utf16, TrayEvent, TrayInfo};
use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_NOSOUND, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW,
    GetSystemMetrics, GetWindowThreadProcessId, LoadIconW, LoadImageW, PostMessageW,
    PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow,
    SetMenuDefaultItem, TrackPopupMenu, TranslateMessage, HICON, IDI_APPLICATION, IMAGE_ICON,
    LR_DEFAULTCOLOR, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, SM_CXSMICON, SM_CYSMICON,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_DESTROY,
    WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
};

const CLASS: PCWSTR = w!("ReplayRackTray");
/// The icon's clicks.
const WM_ICON: u32 = WM_APP + 1;
/// New tooltip or notification in `Shared`.
const WM_REFRESH: u32 = WM_APP + 2;
/// Another launch of ReplayRack asks for the window.
const WM_OPEN: u32 = WM_APP + 3;
const ICON_ID: u32 = 1;

const MENU_OPEN: usize = 1;
const MENU_SAVE: usize = 2;
const MENU_EXIT: usize = 3;

#[derive(Default)]
struct Shared {
    info: Option<TrayInfo>,
    notification: Option<(String, String)>,
}

pub struct Tray {
    hwnd: isize,
    shared: Arc<Mutex<Shared>>,
    thread: Option<JoinHandle<()>>,
}

/// The tray thread's own state, reached from the window procedure.
struct State {
    on_event: Box<dyn Fn(TrayEvent) + Send>,
    shared: Arc<Mutex<Shared>>,
    icon: HICON,
    /// Sent to all top-level windows when Explorer restarts: the icon is added again.
    taskbar_created: u32,
    can_save: bool,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

impl Tray {
    pub fn new(info: &TrayInfo, on_event: Box<dyn Fn(TrayEvent) + Send>) -> Option<Self> {
        let shared = Arc::new(Mutex::new(Shared {
            info: Some(info.clone()),
            notification: None,
        }));
        let (tx, rx) = std::sync::mpsc::channel();
        let thread_shared = shared.clone();
        let thread = std::thread::Builder::new()
            .name("tray".into())
            .spawn(move || {
                // SAFETY: the window and icon belong to this thread and are removed
                // before it ends.
                let hwnd = unsafe { create_window() };
                let _ = tx.send(hwnd.map(|h| h.0 as isize));
                let Some(hwnd) = hwnd else { return };
                STATE.with(|s| {
                    *s.borrow_mut() = Some(State {
                        on_event,
                        shared: thread_shared,
                        // SAFETY: plain resource loads.
                        icon: unsafe { app_icon() },
                        // SAFETY: no preconditions.
                        taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
                        can_save: false,
                    })
                });
                // SAFETY: as above.
                unsafe {
                    refresh(hwnd, NIM_ADD);
                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                STATE.with(|s| s.borrow_mut().take());
            })
            .ok()?;
        let hwnd = rx.recv().ok().flatten()?;
        Some(Self {
            hwnd,
            shared,
            thread: Some(thread),
        })
    }

    pub fn update(&self, info: &TrayInfo) {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).info = Some(info.clone());
        self.post(WM_REFRESH);
    }

    pub fn notify(&self, title: &str, text: &str) {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .notification = Some((title.to_owned(), text.to_owned()));
        self.post(WM_REFRESH);
    }

    fn post(&self, message: u32) {
        // SAFETY: posting to our own window; a destroyed window makes it fail.
        let _ = unsafe {
            PostMessageW(
                Some(HWND(self.hwnd as *mut _)),
                message,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.post(WM_CLOSE);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Asks a ReplayRack already running in the tray to show its window.
pub fn open_running() -> bool {
    // SAFETY: plain window queries and a posted message.
    unsafe {
        let Ok(hwnd) = FindWindowW(CLASS, None) else {
            return false;
        };
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        // This launch may bring a window to the front; the running one may not
        // unless it is allowed to.
        let _ = AllowSetForegroundWindow(pid);
        PostMessageW(Some(hwnd), WM_OPEN, WPARAM(0), LPARAM(0)).is_ok()
    }
}

unsafe fn create_window() -> Option<HWND> {
    let instance = GetModuleHandleW(None).ok()?;
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance.into(),
        lpszClassName: CLASS,
        ..Default::default()
    };
    // Registering twice (a second tray in one run) fails harmlessly.
    RegisterClassW(&class);
    // A hidden top-level window rather than a message-only one: only top-level
    // windows receive "TaskbarCreated".
    CreateWindowExW(
        WINDOW_EX_STYLE(0),
        CLASS,
        w!("ReplayRack"),
        WS_OVERLAPPED,
        0,
        0,
        0,
        0,
        None,
        None,
        Some(instance.into()),
        None,
    )
    .ok()
}

/// The program's icon at the small icon size, from the executable's resources.
unsafe fn app_icon() -> HICON {
    let instance = GetModuleHandleW(None).ok();
    let icon = instance.and_then(|i| {
        LoadImageW(
            Some(i.into()),
            // The icon embedded by build.rs has resource id 1, passed as a pointer
            // value (MAKEINTRESOURCE), never dereferenced as one.
            #[allow(clippy::manual_dangling_ptr)]
            PCWSTR(1 as *const u16),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_DEFAULTCOLOR,
        )
        .ok()
    });
    match icon {
        Some(h) => HICON(h.0),
        None => LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
    }
}

/// Adds or updates the icon from `Shared` (`NIM_ADD` or `NIM_MODIFY`).
unsafe fn refresh(hwnd: HWND, action: windows::Win32::UI::Shell::NOTIFY_ICON_MESSAGE) {
    // The state is not borrowed during the call, which may dispatch messages.
    let data = STATE.with(|s| {
        let mut s = s.borrow_mut();
        let state = s.as_mut()?;
        let mut shared = state.shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_ICON,
            hIcon: state.icon,
            ..Default::default()
        };
        if let Some(info) = &shared.info {
            state.can_save = info.can_save;
            let tip = truncate_utf16(&info.tooltip, data.szTip.len() - 1);
            data.szTip[..tip.len()].copy_from_slice(&tip);
        }
        if let Some((title, text)) = shared.notification.take() {
            data.uFlags |= NIF_INFO;
            data.dwInfoFlags = NIIF_NOSOUND;
            let title = truncate_utf16(&title, data.szInfoTitle.len() - 1);
            data.szInfoTitle[..title.len()].copy_from_slice(&title);
            let text = truncate_utf16(&text, data.szInfo.len() - 1);
            data.szInfo[..text.len()].copy_from_slice(&text);
        }
        Some(data)
    });
    if let Some(data) = data {
        let _ = Shell_NotifyIconW(action, &data);
    }
}

fn send(event: TrayEvent) {
    STATE.with(|s| {
        if let Some(state) = s.borrow().as_ref() {
            (state.on_event)(event);
        }
    });
}

unsafe fn show_menu(hwnd: HWND) {
    let can_save = STATE.with(|s| s.borrow().as_ref().is_some_and(|s| s.can_save));
    let Ok(menu) = CreatePopupMenu() else { return };
    let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN, w!("Open ReplayRack"));
    let save_flags = if can_save {
        MF_STRING
    } else {
        MF_STRING | MF_GRAYED
    };
    let _ = AppendMenuW(menu, save_flags, MENU_SAVE, w!("Save replay"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, MENU_EXIT, w!("Exit"));
    let _ = SetMenuDefaultItem(menu, MENU_OPEN as u32, 0);
    let mut at = POINT::default();
    let _ = GetCursorPos(&mut at);
    // Without this the menu does not close when clicking elsewhere.
    let _ = SetForegroundWindow(hwnd);
    let chosen = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
        at.x,
        at.y,
        Some(0),
        hwnd,
        None,
    );
    let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
    match chosen.0 as usize {
        MENU_OPEN => send(TrayEvent::Open),
        MENU_SAVE => send(TrayEvent::SaveReplay),
        MENU_EXIT => send(TrayEvent::Exit),
        _ => {}
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_ICON => {
            match (lparam.0 as u32) & 0xFFFF {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => send(TrayEvent::Open),
                WM_RBUTTONUP => show_menu(hwnd),
                _ => {}
            }
            LRESULT(0)
        }
        WM_REFRESH => {
            refresh(hwnd, NIM_MODIFY);
            LRESULT(0)
        }
        WM_OPEN => {
            send(TrayEvent::Open);
            LRESULT(0)
        }
        WM_CLOSE => {
            let data = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: ICON_ID,
                ..Default::default()
            };
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        m if STATE.with(|s| s.borrow().as_ref().is_some_and(|s| s.taskbar_created == m)) => {
            refresh(hwnd, NIM_ADD);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}
