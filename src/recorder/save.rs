//! The footage on disk and saving a replay from it, shared by the platform
//! workers: one segment ring per recording, and the save that joins the newest
//! segments of a game's rings into the library.

use super::buffer::{self, Segment, Stamp};
use crate::editor::cut;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Segments kept in memory instead of files, by the names ffmpeg's list gives
/// them (see `Settings::memory_buffer`).
#[derive(Default)]
pub struct Memory(Mutex<HashMap<String, Arc<Vec<u8>>>>);

impl Memory {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn put(&self, name: String, bytes: Vec<u8>) {
        if let Ok(mut m) = self.0.lock() {
            m.insert(name, Arc::new(bytes));
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn remove(&self, name: &str) {
        if let Ok(mut m) = self.0.lock() {
            m.remove(name);
        }
    }

    pub fn get(&self, name: &str) -> Option<Arc<Vec<u8>>> {
        self.0.lock().ok()?.get(name).cloned()
    }
}

/// One recording's segment ring on disk. The directory is removed when the last
/// user lets go of it: the session, the footage kept after switching games, or a
/// save in progress.
pub struct Ring {
    pub dir: PathBuf,
    /// Footage of the same process joins up across recordings.
    pub pid: u32,
    /// The game's window (a platform handle value).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub window: isize,
    pub game: String,
    /// Width, height and frame rate: rings join without re-encoding only if equal.
    pub format: (i32, i32, u32),
    /// Whether ffmpeg is still writing it.
    pub recording: AtomicBool,
    /// Newest segments left out of replays: the seconds before a monitor capture
    /// paused, when something other than the game was on screen.
    pub cut: AtomicU32,
    /// Wall time of stream time zero, in microseconds.
    pub origin_us: u64,
    /// Bookmarks, in stream seconds.
    pub marks: Mutex<Vec<f64>>,
    /// The microphone is on its own audio track.
    pub mic_track: bool,
    pub codec: buffer::Codec,
    /// How far ahead of the frames the audio is stamped (see
    /// [`buffer::AUDIO_LEAD_US`]), in microseconds.
    pub audio_lead_us: u64,
    /// The segments, when kept in memory; the directory then holds only their
    /// list.
    pub memory: Option<Arc<Memory>>,
}

impl Ring {
    pub fn segments(&self) -> Vec<Segment> {
        let mut list = std::fs::read_to_string(self.dir.join(buffer::LIST))
            .map(|t| buffer::parse_list(&t))
            .unwrap_or_default();
        if let Some(memory) = &self.memory {
            // Listed a moment before the pipe's server has all of it.
            list.retain(|s| memory.get(&s.file).is_some());
        }
        let cut = self.cut.load(Ordering::Relaxed) as usize;
        list.truncate(list.len().saturating_sub(cut));
        list
    }

    /// Adds a bookmark at the current moment.
    pub fn mark(&self) {
        let at = wall_us().saturating_sub(self.origin_us) as f64 / 1e6;
        if let Ok(mut marks) = self.marks.lock() {
            marks.push(at);
        }
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The rings a save of a game would use, oldest first: the newest ones in the
/// same format that together cover `seconds`. `rings` are that game's, oldest
/// first, the current session's last.
pub fn footage(rings: Vec<&Arc<Ring>>, seconds: u32) -> Vec<Arc<Ring>> {
    let Some(format) = rings.last().map(|r| r.format) else {
        return Vec::new();
    };
    let mut picked = Vec::new();
    let mut left = f64::from(seconds);
    for ring in rings.into_iter().rev() {
        if ring.format != format || left <= 0.0 {
            break;
        }
        left -= buffer::covered(&ring.segments());
        picked.push(ring.clone());
    }
    picked.reverse();
    picked
}

/// Wall-clock time in microseconds since the Unix epoch, as ffmpeg's `RTCTIME`.
pub fn wall_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

pub struct SaveJob {
    /// The footage to join, oldest first. Holding them keeps their files.
    pub rings: Vec<Arc<Ring>>,
    /// Parent of the ring directories.
    pub cache: PathBuf,
    pub seconds: u32,
    pub root: PathBuf,
    pub sound: bool,
}

impl SaveJob {
    /// Waits for the segment being written when the hotkey was pressed, so the
    /// replay includes that moment, then joins the newest segments.
    pub fn run(&self) -> Result<PathBuf, String> {
        let newest = self.rings.last().ok_or("Nothing has been recorded yet")?;
        let recording = || newest.recording.load(Ordering::Relaxed);
        if recording() {
            let pressed = newest.segments().last().map(|s| s.end);
            let deadline =
                Instant::now() + Duration::from_millis(u64::from(buffer::SEGMENT_SECS) * 1500);
            while newest.segments().last().map(|s| s.end) == pressed
                && recording()
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        // Newest footage first, until the length is covered.
        let mut runs: Vec<(Vec<String>, Vec<Segment>)> = Vec::new();
        // Pipes serving footage kept in memory to the join, ended when dropped.
        #[cfg(windows)]
        let mut served = Vec::new();
        static SAVES: AtomicU32 = AtomicU32::new(0);
        let save = SAVES.fetch_add(1, Ordering::Relaxed);
        let mut marks: Vec<Vec<f64>> = Vec::new();
        let mut left = f64::from(self.seconds);
        for ring in self.rings.iter().rev() {
            if left <= 0.0 {
                break;
            }
            let all = ring.segments();
            let picked = buffer::select(&all, left.ceil() as u32).to_vec();
            left -= buffer::covered(&picked);
            let dir = ring
                .dir
                .file_name()
                .map(|d| d.to_string_lossy().into_owned())
                .unwrap_or_default();
            let files = match &ring.memory {
                #[cfg(windows)]
                Some(memory) if !picked.is_empty() => {
                    let chunks = picked.iter().filter_map(|s| memory.get(&s.file)).collect();
                    let name = format!(
                        "replayrack-{}-join-{save}-{}",
                        std::process::id(),
                        runs.len()
                    );
                    let server = super::win::pipes::serve_bytes(name.clone(), chunks)
                        .map_err(|e| format!("Could not save the replay: {e}"))?;
                    served.push(server);
                    vec![super::win::pipes::path(&name)]
                }
                _ => buffer::run_files(&dir, &picked),
            };
            runs.push((files, picked));
            marks.push(ring.marks.lock().map(|m| m.clone()).unwrap_or_default());
        }
        runs.reverse();
        marks.reverse();
        if runs.iter().all(|r| r.1.is_empty()) {
            return Err("Nothing has been recorded yet".into());
        }

        let name = &newest.game;
        let game =
            existing_folder(&self.root, &buffer::safe_name(name)).unwrap_or_else(|| name.clone());
        let planned = buffer::replay_path(&self.root, &game, now(), Path::exists);
        let folder = planned.parent().unwrap_or(&self.root);
        std::fs::create_dir_all(folder)
            .map_err(|e| format!("Could not create {}: {e}", folder.display()))?;
        let tmp = cut::temp_path(&planned);
        let list = format!("join-{save}.ffconcat");
        let files: Vec<Vec<String>> = runs.iter().map(|(f, _)| f.clone()).collect();
        std::fs::write(self.cache.join(&list), buffer::concat_list(&files))
            .map_err(|e| format!("Could not save the replay: {e}"))?;
        // Bookmarks become chapters.
        let placed = buffer::place_marks(
            &runs
                .iter()
                .zip(&marks)
                .map(|((_, s), m)| (s.as_slice(), m.as_slice()))
                .collect::<Vec<_>>(),
        );
        let length: f64 = runs.iter().map(|(_, s)| buffer::covered(s)).sum();
        let meta = format!("{list}.chapters");
        let chapters = (!placed.is_empty()
            && std::fs::write(self.cache.join(&meta), buffer::chapters(&placed, length)).is_ok())
        .then_some(meta.as_str());
        let mut cmd = Command::new("ffmpeg");
        cmd.args(buffer::join_args(
            &list,
            chapters,
            newest.mic_track,
            newest.codec,
            newest.audio_lead_us,
            &tmp,
        ))
        .current_dir(&self.cache)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(super::win::CREATE_NO_WINDOW);
        }
        let status = cmd.status();
        #[cfg(windows)]
        drop(served);
        let _ = std::fs::remove_file(self.cache.join(&list));
        let _ = std::fs::remove_file(self.cache.join(&meta));
        if !status.is_ok_and(|s| s.success()) || !std::fs::metadata(&tmp).is_ok_and(|m| m.len() > 0)
        {
            let _ = std::fs::remove_file(&tmp);
            return Err("The replay could not be saved".into());
        }
        place(&tmp, &self.root, &game)
    }
}

/// Moves the finished file to the first free replay name without replacing a file.
pub fn place(tmp: &Path, root: &Path, game: &str) -> Result<PathBuf, String> {
    for _ in 0..100 {
        let out = buffer::replay_path(root, game, now(), Path::exists);
        match std::fs::hard_link(tmp, &out) {
            Ok(()) => {
                let _ = std::fs::remove_file(tmp);
                return Ok(out);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) if !out.exists() => {
                return std::fs::rename(tmp, &out)
                    .map(|()| out)
                    .map_err(|e| format!("Could not save the replay: {e}"));
            }
            Err(_) => continue,
        }
    }
    let _ = std::fs::remove_file(tmp);
    Err("Could not find a free file name".into())
}

/// A folder in `root` whose name matches `name` ignoring case (such as one made by
/// another recorder), so replays join its group in the library.
pub fn existing_folder(root: &Path, name: &str) -> Option<String> {
    std::fs::read_dir(root)
        .ok()?
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| n.eq_ignore_ascii_case(name))
}

/// The local date and time.
pub fn now() -> Stamp {
    #[cfg(windows)]
    {
        // SAFETY: no preconditions.
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        Stamp {
            year: t.wYear,
            month: t.wMonth,
            day: t.wDay,
            hour: t.wHour,
            minute: t.wMinute,
            second: t.wSecond,
        }
    }
    #[cfg(not(windows))]
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as libc::time_t);
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        // SAFETY: both pointers are valid; localtime_r writes `tm` only.
        unsafe { libc::localtime_r(&secs, &mut tm) };
        Stamp {
            year: (tm.tm_year + 1900) as u16,
            month: (tm.tm_mon + 1) as u16,
            day: tm.tm_mday as u16,
            hour: tm.tm_hour as u16,
            minute: tm.tm_min as u16,
            second: tm.tm_sec as u16,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_folders_match_ignoring_case() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("Counter-strike 2")).unwrap();
        assert_eq!(
            existing_folder(dir.path(), "Counter-Strike 2").as_deref(),
            Some("Counter-strike 2")
        );
        assert_eq!(existing_folder(dir.path(), "Overwatch"), None);
    }

    #[test]
    fn place_never_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("a.part");
        std::fs::write(&tmp, b"1").unwrap();
        std::fs::create_dir(dir.path().join("G")).unwrap();
        let first = place(&tmp, dir.path(), "G").unwrap();
        std::fs::write(&tmp, b"2").unwrap();
        let second = place(&tmp, dir.path(), "G").unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read(&first).unwrap(), b"1");
        assert_eq!(std::fs::read(&second).unwrap(), b"2");
        assert!(!tmp.exists());
    }

    #[test]
    fn the_clock_reads_a_plausible_date() {
        let t = now();
        assert!(t.year >= 2026 && (1..=12).contains(&t.month) && t.hour < 24);
    }
}
