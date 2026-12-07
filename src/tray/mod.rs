//! The notification-area (tray) icon that keeps ReplayRack reachable while its
//! window is closed and the replay recorder runs in the background.
//!
//! Windows only for now, where the recorder exists. Elsewhere [`Tray::new`]
//! returns `None`, and closing the window quits as before. A Linux version would
//! use a StatusNotifierItem over D-Bus (no GTK), the tray most desktops support.

#[cfg(windows)]
mod win;

/// What the user chose on the icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    /// Show the window (a click on the icon, or another launch of ReplayRack).
    Open,
    SaveReplay,
    /// Quit ReplayRack.
    Exit,
}

/// What the icon shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayInfo {
    /// The tooltip, such as "ReplayRack · Replay · Overwatch".
    pub tooltip: String,
    /// Whether "Save replay" is available.
    pub can_save: bool,
}

/// The icon. Dropping it removes it.
pub struct Tray {
    #[cfg(windows)]
    inner: win::Tray,
}

impl Tray {
    /// Adds the icon; `on_event` is called from the tray's own thread. `None` if
    /// there is no tray on this platform or it could not be created.
    #[allow(unused_variables)]
    pub fn new(info: &TrayInfo, on_event: impl Fn(TrayEvent) + Send + 'static) -> Option<Self> {
        #[cfg(windows)]
        {
            win::Tray::new(info, Box::new(on_event)).map(|inner| Self { inner })
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    #[allow(unused_variables)]
    pub fn update(&self, info: &TrayInfo) {
        #[cfg(windows)]
        self.inner.update(info);
    }

    /// Shows a short notification from the icon.
    #[allow(unused_variables)]
    pub fn notify(&self, title: &str, text: &str) {
        #[cfg(windows)]
        self.inner.notify(title, text);
    }
}

/// If another ReplayRack is running in the tray, asks it to show its window and
/// returns `true`; this launch should then end.
pub fn open_running() -> bool {
    #[cfg(windows)]
    {
        win::open_running()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// `text` cut to at most `max` UTF-16 units, at a character boundary.
pub fn truncate_utf16(text: &str, max: usize) -> Vec<u16> {
    let mut out = Vec::with_capacity(max);
    for c in text.chars() {
        let mut buf = [0u16; 2];
        let units = c.encode_utf16(&mut buf);
        if out.len() + units.len() > max {
            break;
        }
        out.extend_from_slice(units);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_keeps_whole_characters() {
        assert_eq!(
            truncate_utf16("abc", 2),
            "ab".encode_utf16().collect::<Vec<_>>()
        );
        // An emoji is two UTF-16 units and is not split.
        assert_eq!(truncate_utf16("a\u{1F3AE}", 2), vec![u16::from(b'a')]);
        assert_eq!(truncate_utf16("", 5), Vec::<u16>::new());
    }
}
