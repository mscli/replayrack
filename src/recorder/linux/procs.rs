//! Which game is running, from the process list: Wayland has no foreground
//! window to ask about, so the recorder records the screen the portal granted
//! and names the footage after the game it can see running: a program listed in
//! the settings, or one Steam launched (its environment carries `SteamAppId`).
//! Steam's own helpers and Wine's service processes are not games.

use super::game::{self, Exe};
use std::collections::HashSet;

/// Helpers that run with a game's environment without being the game.
const HELPERS: &[&str] = &[
    "bash",
    "bwrap",
    "conhost.exe",
    "explorer.exe",
    "gameoverlayui",
    "gamescope",
    "gamescopereaper",
    "gamemoded",
    "mangohud",
    "plugplay.exe",
    "pressure-vessel-adverb",
    "pressure-vessel-launch",
    "pressure-vessel-wrap",
    "pv-bwrap",
    "python3",
    "reaper",
    "rpcss.exe",
    "services.exe",
    "sh",
    "srt-bwrap",
    "start.exe",
    "steam",
    "steam-launch-wrapper",
    "steam-runtime-launcher-interface-0",
    "steam-runtime-launcher-service",
    "steamwebhelper",
    "svchost.exe",
    "tabtip.exe",
    "wine",
    "wine64",
    "wineboot.exe",
    "winedevice.exe",
    "wineserver",
    "winmenubuilder.exe",
];

/// A running game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Game {
    pub pid: u32,
    /// The program's file name, lower case.
    pub file: String,
    /// Folder name for its replays.
    pub name: String,
    /// When it started (clock ticks since boot), to prefer the newest.
    started: u64,
}

/// Scans the process list; remembers what it has looked at.
#[derive(Default)]
pub struct Scanner {
    seen: HashSet<u32>,
    games: Vec<Game>,
}

impl Scanner {
    /// The game to record: the newest one running. `listed` are the programs
    /// the settings call games.
    pub fn scan(&mut self, listed: &[String]) -> Option<Game> {
        let mut alive = HashSet::new();
        if let Ok(dir) = std::fs::read_dir("/proc") {
            for entry in dir.flatten() {
                let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                    continue;
                };
                alive.insert(pid);
                if self.seen.insert(pid) {
                    if let Some(g) = inspect(pid, listed) {
                        self.games.push(g);
                    }
                }
            }
        }
        self.seen.retain(|p| alive.contains(p));
        self.games
            .retain(|g| alive.contains(&g.pid) && game::running(g.pid));
        self.games.iter().max_by_key(|g| g.started).cloned()
    }

    /// Forgets what was looked at, so a changed list is applied to running
    /// programs too.
    pub fn reset(&mut self) {
        self.seen.clear();
        self.games.clear();
    }
}

fn inspect(pid: u32, listed: &[String]) -> Option<Game> {
    if pid == std::process::id() {
        return None;
    }
    let exe = game::process_exe(pid)?;
    let file = exe.file.clone();
    if file.is_empty() {
        return None;
    }
    let is_listed = listed.iter().any(|g| {
        let g = g.to_lowercase();
        g == file || g.strip_suffix(".exe") == Some(&file) || file.strip_suffix(".exe") == Some(&g)
    });
    if !is_listed {
        if HELPERS.contains(&file.as_str()) || game::not_a_game(&file) {
            return None;
        }
        if !steam_launched(pid) {
            return None;
        }
    }
    Some(Game {
        pid,
        name: Exe::stem(&exe),
        file,
        started: start_time(pid),
    })
}

/// Whether Steam started this process as a game.
fn steam_launched(pid: u32) -> bool {
    let Ok(environ) = std::fs::read(format!("/proc/{pid}/environ")) else {
        return false;
    };
    environ.split(|&b| b == 0).any(|entry| {
        entry
            .strip_prefix(b"SteamAppId=")
            .is_some_and(|v| !v.is_empty() && v != b"0")
    })
}

/// Field 22 of `/proc/<pid>/stat`: start time in clock ticks since boot.
fn start_time(pid: u32) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rsplit(')')
                .next()?
                .split_whitespace()
                .nth(19)?
                .parse()
                .ok()
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_programs_are_games() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut scanner = Scanner::default();
        assert_ne!(scanner.scan(&[]).map(|g| g.pid), Some(child.id()));
        scanner.reset();
        let found = scanner.scan(&["sleep".into()]);
        assert_eq!(found.as_ref().map(|g| g.pid), Some(child.id()), "{found:?}");
        assert_eq!(found.unwrap().name, "sleep");
        let _ = child.kill();
        let _ = child.wait();
        assert_ne!(
            scanner.scan(&["sleep".into()]).map(|g| g.pid),
            Some(child.id())
        );
    }

    #[test]
    fn start_times_read() {
        assert!(start_time(std::process::id()) > 0);
        assert_eq!(start_time(u32::MAX - 1), 0);
    }
}
