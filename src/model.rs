//! Shared data types used by every module.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

/// Group name for files located directly in a library root.
pub const OTHER_GROUP: &str = "Other";

/// Video file extensions recognised by the scanner and watcher (lowercase).
pub const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mkv", "webm", "mov", "avi"];

/// Returns true if `path` has a supported video extension.
pub fn is_video(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO_EXTENSIONS.iter().any(|v| v.eq_ignore_ascii_case(e)))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    /// Stable for the lifetime of the process; assigned by `Index`.
    pub id: u32,
    pub path: PathBuf,
    pub group: Arc<str>,
    pub size: u64,
    /// Modification time, Unix seconds.
    pub mtime: i64,
    pub duration_ms: Option<u32>,
    pub thumb: ThumbState,
    pub is_new: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThumbState {
    #[default]
    None,
    Pending,
    Ready(PathBuf),
    Failed,
}

/// Messages from background workers to the UI thread.
#[derive(Debug, Clone, PartialEq)]
pub enum LibEvent {
    /// A full scan result; replaces the index (ids are reassigned by `Index`).
    Scanned(Vec<Clip>),
    /// A created or changed file. `id` is ignored; `Index` matches by path.
    Upsert(Clip),
    Remove(PathBuf),
    Meta {
        id: u32,
        duration_ms: u32,
    },
    Thumb {
        id: u32,
        state: ThumbState,
    },
}
