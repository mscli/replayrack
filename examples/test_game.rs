//! A stand-in game for the recorder's end-to-end tests (`tests/recorder_e2e.rs`).
//!
//! ```text
//! test_game [--id N] [--windowed]
//! ```
//!
//! Fills the primary monitor with a borderless window (or opens a 960x600 window
//! with `--windowed`) and draws the frame code of `tests/support/frame_code.rs`
//! with the time and its id, so a recording of it can be read back frame by
//! frame: dropped, repeated and foreign frames show exactly. Prints
//! `hwnd <handle>` once the window is shown. Windows only.

#[path = "../tests/support/frame_code.rs"]
mod frame_code;

#[cfg(windows)]
fn main() {
    use frame_code::{encode, BARS, TICKS};
    use std::time::{Duration, Instant};
    use windows::core::w;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, FillRect,
        GetDC, GetMonitorInfoW, GetStockObject, MonitorFromPoint, ReleaseDC, SelectObject,
        ValidateRect, BLACK_BRUSH, HBRUSH, MONITORINFO, MONITOR_DEFAULTTOPRIMARY, SRCCOPY,
        WHITE_BRUSH,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, LoadCursorW,
        PeekMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow, SetProcessDPIAware,
        TranslateMessage, IDC_ARROW, MSG, PM_REMOVE, WINDOW_STYLE, WM_DESTROY, WM_ERASEBKGND,
        WM_PAINT, WM_QUIT, WNDCLASSW, WS_EX_APPWINDOW, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
    };

    extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        // SAFETY: plain window calls on the window being processed.
        unsafe {
            match msg {
                // Drawn by the loop below.
                WM_PAINT => {
                    let _ = ValidateRect(Some(hwnd), None);
                    LRESULT(0)
                }
                WM_ERASEBKGND => LRESULT(1),
                WM_DESTROY => {
                    PostQuitMessage(0);
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wp, lp),
            }
        }
    }

    let mut args = std::env::args().skip(1);
    let (mut id, mut windowed) = (1, false);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--id" => id = args.next().and_then(|v| v.parse().ok()).expect("--id N"),
            "--windowed" => windowed = true,
            other => panic!("unknown argument {other}"),
        }
    }

    // SAFETY: window creation and drawing on this thread's own window.
    unsafe {
        let _ = SetProcessDPIAware();
        let instance = GetModuleHandleW(None).unwrap();
        let class = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("ReplayRackTestGame"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(
            MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY),
            &mut info,
        );
        let m = info.rcMonitor;
        let (style, x, y, w, h): (WINDOW_STYLE, _, _, _, _) = if windowed {
            (WS_OVERLAPPEDWINDOW, m.left + 20, m.top + 20, 960, 600)
        } else {
            (WS_POPUP, m.left, m.top, m.right - m.left, m.bottom - m.top)
        };
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW,
            w!("ReplayRackTestGame"),
            w!("Test Game"),
            style | WS_VISIBLE,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .unwrap();
        let _ = SetForegroundWindow(hwnd);
        println!("hwnd {}", hwnd.0 as isize);
        use std::io::Write;
        let _ = std::io::stdout().flush();

        let (white, black) = (
            HBRUSH(GetStockObject(WHITE_BRUSH).0),
            HBRUSH(GetStockObject(BLACK_BRUSH).0),
        );
        let start = Instant::now();
        let mut drawn = u32::MAX;
        loop {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let tick = (start.elapsed().as_micros() * u128::from(TICKS) / 1_000_000) as u32;
            if tick != drawn {
                drawn = tick;
                let mut client = RECT::default();
                let _ = GetClientRect(hwnd, &mut client);
                // Drawn off screen and copied in one go, so no capture sees a
                // frame half drawn.
                let dc = GetDC(Some(hwnd));
                let (width, height) = (client.right, client.bottom);
                let mem = CreateCompatibleDC(Some(dc));
                let bitmap = CreateCompatibleBitmap(dc, width, height);
                let old = SelectObject(mem, bitmap.into());
                for (i, bit) in encode(tick, id).into_iter().enumerate() {
                    let bar = RECT {
                        left: width * i as i32 / BARS as i32,
                        right: width * (i as i32 + 1) / BARS as i32,
                        top: 0,
                        bottom: height,
                    };
                    FillRect(mem, &bar, if bit { white } else { black });
                }
                let _ = BitBlt(dc, 0, 0, width, height, Some(mem), 0, 0, SRCCOPY);
                SelectObject(mem, old);
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(mem);
                ReleaseDC(Some(hwnd), dc);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("test_game runs on Windows only");
}
