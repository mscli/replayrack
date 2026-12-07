//! Starting with Windows: a value under the user's `Run` key that launches this
//! executable with `--tray`, so the recorder runs from sign-in without a window.
//! Nothing runs to check it; it is read when the menu shows it and written when
//! the user changes it. Not available on other platforms.

/// The command-line flag that starts in the tray.
pub const TRAY_FLAG: &str = "--tray";

/// Whether this platform can start with the system.
pub fn supported() -> bool {
    cfg!(windows)
}

/// Whether ReplayRack is set to start with Windows.
pub fn enabled() -> bool {
    #[cfg(windows)]
    {
        win::read().is_some()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Turns starting with Windows on (for the running executable) or off.
#[allow(unused_variables)]
pub fn set(on: bool) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        if on {
            let exe = std::env::current_exe()?;
            win::write(&command(&exe.to_string_lossy()))
        } else {
            win::delete()
        }
    }
    #[cfg(not(windows))]
    {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// The command stored in the `Run` key.
#[cfg_attr(not(windows), allow(dead_code))]
fn command(exe: &str) -> String {
    format!("\"{exe}\" {TRAY_FLAG}")
}

#[cfg(windows)]
mod win {
    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows::Win32::System::Registry::{
        RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
    };

    const KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    const VALUE: PCWSTR = w!("ReplayRack");

    pub fn read() -> Option<()> {
        let mut size = 0u32;
        // SAFETY: a size query; no buffer is written.
        unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                KEY,
                VALUE,
                RRF_RT_REG_SZ,
                None,
                None,
                Some(&mut size),
            )
        }
        .ok()
        .ok()
    }

    pub fn write(command: &str) -> std::io::Result<()> {
        let data = HSTRING::from(command);
        let bytes = (data.len() + 1) * 2;
        // SAFETY: `data` is a valid, terminated UTF-16 string of `bytes` bytes.
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                KEY,
                VALUE,
                REG_SZ.0,
                Some(data.as_ptr().cast()),
                bytes as u32,
            )
        }
        .ok()
        .map_err(std::io::Error::other)
    }

    pub fn delete() -> std::io::Result<()> {
        // SAFETY: plain registry call.
        let r = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, KEY, VALUE) };
        if r.is_ok() || r == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(std::io::Error::from_raw_os_error(r.0 as i32))
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn command_quotes_the_path() {
        assert_eq!(
            super::command(r"C:\Program Files\ReplayRack\replayrack.exe"),
            r#""C:\Program Files\ReplayRack\replayrack.exe" --tray"#
        );
    }
}

#[cfg(all(test, windows))]
mod live {
    /// Turns starting with Windows on and off again, checking the registry.
    #[test]
    #[ignore]
    fn on_and_off() {
        let was = super::enabled();
        super::set(true).unwrap();
        assert!(super::enabled());
        super::set(false).unwrap();
        assert!(!super::enabled());
        if was {
            super::set(true).unwrap();
        }
    }
}
