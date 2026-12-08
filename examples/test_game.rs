//! A stand-in game for the recorder's end-to-end tests (`tests/recorder_e2e.rs`).
//!
//! ```text
//! test_game [--id N] [--windowed]
//! ```
//!
//! Fills the primary monitor with a borderless window (or opens a 960x600 window
//! with `--windowed`) and draws the frame code of `tests/support/frame_code.rs`
//! with the time and its id, so a recording of it can be read back frame by
//! frame: dropped, repeated and foreign frames show exactly. Frames are
//! presented through a DXGI flip-model swap chain, as games do, so no capture
//! sees one half drawn. Prints `hwnd <handle>` once the window is shown.
//! Windows only.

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

#[cfg(not(windows))]
fn main() {
    eprintln!("test_game runs on Windows only");
}
