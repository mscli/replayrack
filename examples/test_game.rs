//! A stand-in game for the recorder's end-to-end tests (`tests/recorder_e2e.rs`).
//!
//! ```text
//! test_game [--id N] [--windowed] [--load N] [--beep]
//! ```
//!
//! Fills the primary monitor with a borderless window (or opens a 960x600 window
//! with `--windowed`) and draws the frame code of `tests/support/frame_code.rs`
//! with the time and its id, so a recording of it can be read back frame by
//! frame: dropped, repeated and foreign frames show exactly. Frames are
//! presented through a DXGI flip-model swap chain, as games do, so no capture
//! sees one half drawn. Prints `hwnd <handle>` once the window is shown.
//!
//! On Linux it is an X11 window (fullscreen through `_NET_WM_STATE`, or 960x600
//! with `--windowed`) drawn from a back-buffer pixmap in one copy per frame, so no
//! grab sees one half drawn. Prints `window <id>` once the window is mapped.

#[path = "../tests/support/frame_code.rs"]
mod frame_code;

#[cfg(windows)]
fn main() {
    use frame_code::{encode, BARS, TICKS};
    use std::time::{Duration, Instant};
    use windows::core::w;
    use windows::core::Interface;
    use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11DeviceContext1,
        ID3D11RenderTargetView, ID3D11Texture2D, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_SDK_VERSION,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory2, IDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, DXGI_PRESENT,
        DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_DISCARD,
        DXGI_USAGE_RENDER_TARGET_OUTPUT,
    };
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, ValidateRect, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
    };
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, LoadCursorW,
        PeekMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow, SetProcessDPIAware,
        TranslateMessage, IDC_ARROW, MSG, PM_REMOVE, SC_KEYMENU, WINDOW_STYLE, WM_DESTROY,
        WM_ERASEBKGND, WM_PAINT, WM_QUIT, WM_SYSCOMMAND, WNDCLASSW, WS_EX_APPWINDOW,
        WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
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
                // As games do: a lone Alt press (the tests send one to bring the
                // window to the front) would otherwise enter the window menu's
                // modal loop and stop the drawing below.
                WM_SYSCOMMAND if wp.0 & 0xFFF0 == SC_KEYMENU as usize => LRESULT(0),
                WM_DESTROY => {
                    PostQuitMessage(0);
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wp, lp),
            }
        }
    }

    let mut args = std::env::args().skip(1);
    let (mut id, mut windowed, mut load, mut beep) = (1, false, 0u32, false);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--id" => id = args.next().and_then(|v| v.parse().ok()).expect("--id N"),
            "--windowed" => windowed = true,
            // Extra full-screen clears per frame, to load the GPU as a game does.
            "--load" => load = args.next().and_then(|v| v.parse().ok()).expect("--load N"),
            "--beep" => beep = true,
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

        let mut client = RECT::default();
        let _ = GetClientRect(hwnd, &mut client);
        let (width, height) = (client.right, client.bottom);
        let (mut device, mut context): (Option<ID3D11Device>, Option<ID3D11DeviceContext>) =
            (None, None);
        // The GPU, or Direct3D's software renderer where there is none (CI).
        [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP]
            .into_iter()
            .find(|&driver| {
                D3D11CreateDevice(
                    None,
                    driver,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .is_ok()
            })
            .expect("Direct3D 11 device");
        let (device, context) = (device.unwrap(), context.unwrap());
        let context: ID3D11DeviceContext1 = context.cast().unwrap();
        let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width as u32,
            Height: height as u32,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        let swap = factory
            .CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)
            .unwrap();
        // With the flip model in Direct3D 11, buffer 0 is always the one to draw.
        let buffer: ID3D11Texture2D = swap.GetBuffer(0).unwrap();
        let mut target: Option<ID3D11RenderTargetView> = None;
        device
            .CreateRenderTargetView(&buffer, None, Some(&mut target))
            .unwrap();
        let target = target.unwrap();

        let start = Instant::now();
        // A quiet 50 ms tone, as a WAV file in memory, played as each second of
        // the clock starts (`--beep`), for the recording's sound to be timed.
        let wav: Vec<u8> = {
            let samples: Vec<u8> = (0..2400)
                .map(|i| (i as f32 * 1000.0 * std::f32::consts::TAU / 48000.0).sin() * 2000.0)
                .flat_map(|s| (s as i16).to_le_bytes())
                .collect();
            let len = samples.len() as u32;
            [
                &b"RIFF"[..],
                &(36 + len).to_le_bytes(),
                b"WAVEfmt ",
                &16u32.to_le_bytes(),
                &1u16.to_le_bytes(), // PCM
                &1u16.to_le_bytes(), // mono
                &48000u32.to_le_bytes(),
                &96000u32.to_le_bytes(),
                &2u16.to_le_bytes(),
                &16u16.to_le_bytes(),
                b"data",
                &len.to_le_bytes(),
                &samples,
            ]
            .concat()
        };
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
                if beep && drawn != u32::MAX && tick / TICKS != drawn / TICKS {
                    let _ = PlaySoundW(
                        windows::core::PCWSTR(wav.as_ptr().cast()),
                        None,
                        SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
                    );
                }
                drawn = tick;
                for _ in 0..load {
                    context.ClearRenderTargetView(&target, &[0.5, 0.5, 0.5, 1.0]);
                }
                context.ClearRenderTargetView(&target, &[0.0, 0.0, 0.0, 1.0]);
                let white: Vec<RECT> = encode(tick, id)
                    .into_iter()
                    .enumerate()
                    .filter(|&(_, bit)| bit)
                    .map(|(i, _)| RECT {
                        left: width * i as i32 / BARS as i32,
                        right: width * (i as i32 + 1) / BARS as i32,
                        top: 0,
                        bottom: height,
                    })
                    .collect();
                if !white.is_empty() {
                    context.ClearView(&target, &[1.0, 1.0, 1.0, 1.0], Some(&white));
                }
                let _ = swap.Present(0, DXGI_PRESENT(0));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(target_os = "linux")]
fn main() {
    use frame_code::{encode, BARS, TICKS};
    use std::io::Write;
    use std::time::{Duration, Instant};
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        AtomEnum, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, InputFocus,
        PropMode, Rectangle, WindowClass,
    };
    use x11rb::protocol::Event;
    use x11rb::wrapper::ConnectionExt as _;
    use x11rb::COPY_DEPTH_FROM_PARENT;

    let mut args = std::env::args().skip(1);
    let (mut id, mut windowed) = (1, false);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--id" => id = args.next().and_then(|v| v.parse().ok()).expect("--id N"),
            "--windowed" => windowed = true,
            other => panic!("unknown argument {other}"),
        }
    }

    // The display may be busy for a moment when many clients come and go.
    let mut tries = 0;
    let (conn, screen) = loop {
        match x11rb::connect(None) {
            Ok(c) => break c,
            Err(e) if tries < 20 => {
                tries += 1;
                eprintln!("test_game: connecting again: {e}");
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(e) => panic!("X display: {e}"),
        }
    };
    let screen = &conn.setup().roots[screen];
    let root = screen.root;
    let (x, y, width, height): (i16, i16, u16, u16) = if windowed {
        (20, 20, 960, 600)
    } else {
        (0, 0, screen.width_in_pixels, screen.height_in_pixels)
    };
    let window = conn.generate_id().unwrap();
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        window,
        root,
        x,
        y,
        width,
        height,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(screen.black_pixel)
            .event_mask(EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY),
    )
    .unwrap();
    let atom = |name: &str| {
        conn.intern_atom(false, name.as_bytes())
            .unwrap()
            .reply()
            .unwrap()
            .atom
    };
    let title = format!("Test Game {id}");
    conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title.as_bytes(),
    )
    .unwrap();
    conn.change_property8(
        PropMode::REPLACE,
        window,
        atom("_NET_WM_NAME"),
        atom("UTF8_STRING"),
        title.as_bytes(),
    )
    .unwrap();
    conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        b"test_game TestGame ",
    )
    .unwrap();
    conn.change_property32(
        PropMode::REPLACE,
        window,
        atom("_NET_WM_PID"),
        AtomEnum::CARDINAL,
        &[std::process::id()],
    )
    .unwrap();
    if !windowed {
        // A window manager, if any, makes it fullscreen; without one the size
        // already covers the screen.
        conn.change_property32(
            PropMode::REPLACE,
            window,
            atom("_NET_WM_STATE"),
            AtomEnum::ATOM,
            &[atom("_NET_WM_STATE_FULLSCREEN")],
        )
        .unwrap();
    }
    conn.map_window(window).unwrap();
    conn.set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)
        .unwrap();
    conn.flush().unwrap();
    // Wait until it is shown, so a capture started right away finds it.
    loop {
        match conn.wait_for_event().unwrap() {
            Event::MapNotify(e) if e.window == window => break,
            Event::Expose(_) => break,
            _ => {}
        }
    }
    println!("window {window}");
    let _ = std::io::stdout().flush();

    // Drawn into a pixmap, shown in one copy.
    let back = conn.generate_id().unwrap();
    conn.create_pixmap(screen.root_depth, back, window, width, height)
        .unwrap();
    let (black, white) = (conn.generate_id().unwrap(), conn.generate_id().unwrap());
    conn.create_gc(
        black,
        back,
        &CreateGCAux::new().foreground(screen.black_pixel),
    )
    .unwrap();
    conn.create_gc(
        white,
        back,
        &CreateGCAux::new().foreground(screen.white_pixel),
    )
    .unwrap();
    let start = Instant::now();
    let mut drawn = u32::MAX;
    loop {
        while let Ok(Some(event)) = conn.poll_for_event() {
            match event {
                Event::DestroyNotify(e) if e.window == window => return,
                Event::Expose(_) => {
                    let _ = conn.copy_area(back, window, black, 0, 0, 0, 0, width, height);
                }
                _ => {}
            }
        }
        let tick = (start.elapsed().as_micros() * u128::from(TICKS) / 1_000_000) as u32;
        if tick != drawn {
            drawn = tick;
            let all = Rectangle {
                x: 0,
                y: 0,
                width,
                height,
            };
            conn.poly_fill_rectangle(back, black, &[all]).unwrap();
            let bars: Vec<Rectangle> = encode(tick, id)
                .into_iter()
                .enumerate()
                .filter(|&(_, bit)| bit)
                .map(|(i, _)| {
                    let left = i32::from(width) * i as i32 / BARS as i32;
                    let right = i32::from(width) * (i as i32 + 1) / BARS as i32;
                    Rectangle {
                        x: left as i16,
                        y: 0,
                        width: (right - left) as u16,
                        height,
                    }
                })
                .collect();
            if !bars.is_empty() {
                conn.poly_fill_rectangle(back, white, &bars).unwrap();
            }
            conn.copy_area(back, window, black, 0, 0, 0, 0, width, height)
                .unwrap();
            conn.flush().unwrap();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn main() {
    eprintln!("test_game runs on Windows and Linux only");
}
