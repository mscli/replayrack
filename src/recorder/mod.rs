//! Replay recorder: keeps the last minutes of the game being played and saves them
//! into the library on a hotkey.
//!
//! The game is the foreground window that fills its monitor (or a program listed in
//! the settings). Its window is captured by the system compositor (Windows Graphics
//! Capture, no hooks into the game) and encoded on the GPU by ffmpeg into a ring of
//! short segments on disk. Audio is captured from the game's process only (and the
//! microphone, if enabled). Saving joins the newest segments without re-encoding,
//! into `<library>/<game>/`, where the clip shows up like any other.
//!
//! Nothing runs while the recorder is off.
//!
//! On Linux (X11 sessions) the screen is read by ffmpeg's `x11grab`, the active
//! window comes from the window manager and hotkeys are key grabs. On Wayland
//! the screen comes from the ScreenCast portal's PipeWire stream, recorded while
//! the recorder is on, and hotkeys from the GlobalShortcuts portal. The game's
//! sound is its PipeWire streams (the desktop's sound until they appear, or
//! without PipeWire).

pub mod buffer;
#[cfg(target_os = "linux")]
mod linux;
pub mod mix;
#[cfg(any(windows, target_os = "linux"))]
mod save;
#[cfg(windows)]
mod win;

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Recorder settings, stored under `[recorder]` in the config file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    /// Length of a saved replay in seconds.
    pub seconds: u32,
    pub fps: u32,
    /// Video codec. HEVC needs a GPU encoder that supports it; without one,
    /// H.264 is recorded.
    pub codec: buffer::Codec,
    /// Sound of the game's process (and its child processes) only. On Linux
    /// without PipeWire, the default output (everything that plays).
    pub game_audio: bool,
    /// Records the game at its own loudness instead of its level in the Windows
    /// volume mixer. Off: replays sound as loud as the game did.
    pub full_volume: bool,
    /// The default microphone, mixed into the same track.
    pub microphone: bool,
    /// The microphone on a second audio track instead (with game sound on), so
    /// it can be left out later. Most players play only the first track.
    pub separate_microphone: bool,
    /// Saves a replay; for example `Alt+F10`.
    pub hotkey: String,
    /// Marks the moment while recording; saved replays get a chapter there.
    /// Empty: off.
    pub bookmark_hotkey: String,
    /// Plays the system notification sound when a replay is saved.
    pub save_sound: bool,
    /// Program names (such as `game.exe`) that count as games even in a window.
    pub games: Vec<String>,
    /// Closing the window keeps ReplayRack recording in the tray, where Exit quits.
    pub run_in_tray: bool,
    /// Keeps the replay buffer in memory instead of on disk: no video is written
    /// while recording, at the cost of the buffer's size in memory.
    pub memory_buffer: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            seconds: 300,
            fps: 60,
            codec: buffer::Codec::H264,
            game_audio: true,
            full_volume: false,
            microphone: false,
            separate_microphone: false,
            hotkey: "Alt+F10".into(),
            bookmark_hotkey: "Alt+F8".into(),
            save_sound: true,
            games: Vec::new(),
            run_in_tray: true,
            memory_buffer: false,
        }
    }
}

/// What the recorder is doing.
#[derive(Debug, Clone, PartialEq)]
pub enum State {
    /// No game in the foreground yet.
    Waiting,
    Recording {
        game: String,
    },
}

/// Reported to the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    State(State),
    /// A replay was saved here.
    Saved(PathBuf),
    /// The bookmark hotkey marked the moment.
    Marked,
    /// Something failed; the text is shown to the user.
    Error(String),
}

/// Modifier flags and a virtual-key code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    pub vk: u32,
}

impl Hotkey {
    /// Parses `Ctrl+Alt+F10`, `Alt+R`, `Shift+F9`, ... (case-insensitive). Keys are
    /// F1–F24, letters and digits.
    pub fn parse(text: &str) -> Option<Self> {
        let mut key = Hotkey {
            ctrl: false,
            alt: false,
            shift: false,
            win: false,
            vk: 0,
        };
        for part in text.split('+').map(str::trim) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => key.ctrl = true,
                "alt" => key.alt = true,
                "shift" => key.shift = true,
                "win" => key.win = true,
                k if key.vk == 0 => key.vk = vk_code(k)?,
                _ => return None,
            }
        }
        (key.vk != 0).then_some(key)
    }
}

fn vk_code(key: &str) -> Option<u32> {
    let bytes = key.as_bytes();
    match bytes {
        [c] if c.is_ascii_alphanumeric() => Some(u32::from(c.to_ascii_uppercase())),
        [b'f', ..] => match key[1..].parse::<u32>() {
            Ok(n @ 1..=24) => Some(0x70 + n - 1),
            _ => None,
        },
        _ => None,
    }
}

/// The running recorder. Dropping it stops recording.
pub struct Recorder {
    #[cfg(windows)]
    inner: win::Handle,
    #[cfg(target_os = "linux")]
    inner: linux::Handle,
}

impl Recorder {
    /// Whether this platform can record.
    pub fn supported() -> bool {
        cfg!(any(windows, target_os = "linux"))
    }

    /// What sound `Settings::game_audio` records here.
    pub fn game_audio_label() -> &'static str {
        "Game sound"
    }

    /// Starts watching for games. Replays are saved under `root`. `cache` holds the
    /// segment ring. `ctx` is woken for each event.
    #[allow(unused_variables)]
    pub fn start(
        settings: Settings,
        root: Option<PathBuf>,
        cache: PathBuf,
        ctx: egui::Context,
    ) -> Option<Self> {
        #[cfg(windows)]
        {
            win::Handle::start(settings, root, cache, ctx).map(|inner| Self { inner })
        }
        #[cfg(target_os = "linux")]
        {
            linux::Handle::start(settings, root, cache, ctx).map(|inner| Self { inner })
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            None
        }
    }

    /// Applies changed settings or library folder.
    #[allow(unused_variables)]
    pub fn update(&self, settings: Settings, root: Option<PathBuf>) {
        #[cfg(any(windows, target_os = "linux"))]
        self.inner.update(settings, root);
    }

    /// Saves a replay now, as the hotkey does.
    pub fn save(&self) {
        #[cfg(any(windows, target_os = "linux"))]
        self.inner.save();
    }

    /// Events since the last call.
    pub fn poll(&self) -> Vec<Event> {
        #[cfg(any(windows, target_os = "linux"))]
        {
            self.inner.poll()
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkeys() {
        let k = Hotkey::parse("Alt+F10").unwrap();
        assert!(k.alt && !k.ctrl && !k.shift && !k.win);
        assert_eq!(k.vk, 0x79);
        let k = Hotkey::parse("ctrl + shift + r").unwrap();
        assert!(k.ctrl && k.shift);
        assert_eq!(k.vk, u32::from(b'R'));
        assert_eq!(Hotkey::parse("F24").unwrap().vk, 0x87);
        assert_eq!(Hotkey::parse("Alt+7").unwrap().vk, u32::from(b'7'));
        for bad in ["", "Alt", "Alt+F25", "Alt+F10+F11", "Alt+Space", "Hyper+F1"] {
            assert_eq!(Hotkey::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn settings_default_from_empty_table() {
        let s: Settings = toml::from_str("enabled = true\n").unwrap();
        assert!(s.enabled);
        assert_eq!(s.seconds, 300);
        assert!(s.game_audio && !s.microphone);
    }
}
