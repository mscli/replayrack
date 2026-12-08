//! Configuration file (`config.toml`) and application directories.

use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortKey {
    #[default]
    DateDesc,
    DateAsc,
    NameAsc,
    NameDesc,
    SizeDesc,
    SizeAsc,
    DurationDesc,
    DurationAsc,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub roots: Vec<PathBuf>,
    pub mpv_path: String,
    pub sort: SortKey,
    pub hover_preview: bool,
    /// Names of collapsed groups.
    pub collapsed: Vec<String>,
    /// How the editor saves cuts.
    pub save_mode: crate::editor::cut::SaveMode,
    /// The replay recorder.
    pub recorder: crate::recorder::Settings,
    /// Window geometry from the last session, in points.
    pub window: Option<WindowState>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            mpv_path: "mpv".into(),
            sort: SortKey::default(),
            hover_preview: true,
            collapsed: Vec::new(),
            save_mode: Default::default(),
            recorder: Default::default(),
            window: None,
        }
    }
}

impl Config {
    /// Loads the config from `path`. A missing file yields the default config.
    pub fn load_from(path: &Path) -> io::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(s) => toml::from_str(&s).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    /// Writes the config atomically (temporary file, then rename).
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let s = toml::to_string_pretty(self).map_err(io::Error::other)?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, s)?;
        std::fs::rename(tmp, path)
    }

    pub fn load() -> io::Result<Self> {
        Self::load_from(&config_path())
    }

    pub fn save(&self) -> io::Result<()> {
        self.save_to(&config_path())
    }
}

fn base() -> directories::BaseDirs {
    directories::BaseDirs::new().expect("no home directory")
}

fn app_dir_name() -> &'static str {
    if cfg!(windows) {
        "ReplayRack"
    } else {
        "replayrack"
    }
}

/// A folder that replaces the usual locations of the configuration and cache
/// (`config.toml` and `cache` in it): for tests, or a portable setup.
fn home() -> Option<PathBuf> {
    std::env::var_os("REPLAYRACK_HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// `%APPDATA%\ReplayRack\config.toml` or `~/.config/replayrack/config.toml`.
pub fn config_path() -> PathBuf {
    match home() {
        Some(h) => h.join("config.toml"),
        None => base().config_dir().join(app_dir_name()).join("config.toml"),
    }
}

/// `%LOCALAPPDATA%\ReplayRack` or `~/.cache/replayrack`: index cache and thumbnails.
pub fn cache_dir() -> PathBuf {
    match home() {
        Some(h) => h.join("cache"),
        None => base().cache_dir().join(app_dir_name()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_missing_file() {
        let dir = std::env::temp_dir().join(format!("replayrack-cfg-{}", std::process::id()));
        let path = dir.join("config.toml");
        assert_eq!(Config::load_from(&path).unwrap(), Config::default());

        let cfg = Config {
            roots: vec![PathBuf::from("/videos")],
            sort: SortKey::NameAsc,
            hover_preview: false,
            collapsed: vec!["Game".into()],
            ..Config::default()
        };
        cfg.save_to(&path).unwrap();
        assert_eq!(Config::load_from(&path).unwrap(), cfg);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parses_readme_example() {
        let cfg: Config = toml::from_str(
            "roots = ['D:\\Videos\\Clips']\nmpv_path = \"mpv\"\nsort = \"date_desc\"\nhover_preview = true\n",
        )
        .unwrap();
        assert_eq!(cfg.roots, vec![PathBuf::from("D:\\Videos\\Clips")]);
        assert_eq!(cfg.sort, SortKey::DateDesc);
    }
}
