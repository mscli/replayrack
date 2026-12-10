//! End-to-end tests of the replay recorder against `examples/test_game.rs`, a
//! stand-in game that draws the time as a frame code. Each saved replay is read
//! back frame by frame, so dropped, repeated, out-of-order and foreign frames
//! (another window or game) show exactly.
//!
//! They take over the desktop (windows in front, focus switches, killed
//! processes), so they run only when asked to, on a machine nobody is using. The
//! recorder scenarios need a GPU (ffmpeg's desktop capture needs a Direct3D 11
//! video device), so they run in a Hyper-V VM with a share of the GPU
//! (`scripts/test-vm`: `New-TestVM.ps1`, then `Initialize-TestVM.ps1`, then
//! `Invoke-TestVM.ps1` for each run); hosted CI runners only run
//! `checker_reads_a_screen_recording`.
//!
//! ```text
//! set REPLAYRACK_E2E=1
//! cargo test --test recorder_e2e -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! `REPLAYRACK_E2E_OUT` names a folder to keep the saved replays in.

#![cfg(windows)]

#[path = "support/frame_code.rs"]
mod frame_code;

use frame_code::{decode, BARS, TICKS};
use replayrack::recorder::{Event, Recorder, Settings, State};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_MENU,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, SetForegroundWindow, ShowWindow, SwitchToThisWindow, SW_RESTORE,
};

/// Recording frame rate; the game's code advances `TICKS / FPS` per frame.
const FPS: u32 = 60;
const STEP: i64 = (TICKS / FPS) as i64;
/// Replay length (the recorder's minimum).
const SECONDS: u32 = 10;

/// Skips the test unless end-to-end tests were asked for.
fn enabled() -> bool {
    let on = std::env::var_os("REPLAYRACK_E2E").is_some_and(|v| v == "1");
    if !on {
        eprintln!("skipped: set REPLAYRACK_E2E=1 (takes over the desktop)");
    }
    on
}

/// A running test game.
struct Game {
    child: Child,
    hwnd: isize,
}

impl Game {
    fn start(id: u32, windowed: bool) -> Self {
        Self::start_with(id, windowed, &[])
    }

    /// With more of the test game's options (see `examples/test_game.rs`).
    fn start_with(id: u32, windowed: bool, extra: &[&str]) -> Self {
        // Cargo builds examples with the tests, into `<target>/<profile>/examples`
        // above this test's executable.
        let this = std::env::current_exe().unwrap();
        let exe = this
            .ancestors()
            .map(|d| d.join("examples").join("test_game.exe"))
            .find(|p| p.exists())
            .expect("test_game.exe was not built (run `cargo test`)");
        let mut cmd = Command::new(&exe);
        cmd.args(["--id", &id.to_string()]).stdout(Stdio::piped());
        if windowed {
            cmd.arg("--windowed");
        }
        cmd.args(extra);
        let mut child = cmd
            .spawn()
            .unwrap_or_else(|e| panic!("{}: {e}", exe.display()));
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let hwnd = line.trim().strip_prefix("hwnd ").unwrap().parse().unwrap();
        let game = Self { child, hwnd };
        game.focus();
        game
    }

    /// Brings the window to the front, as clicking it would.
    fn focus(&self) {
        let hwnd = HWND(self.hwnd as *mut _);
        for _ in 0..10 {
            // SAFETY: plain window calls; the Alt press lifts the foreground lock
            // Windows puts on processes without recent input.
            unsafe {
                let key = |flags| INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VK_MENU,
                            dwFlags: flags,
                            ..Default::default()
                        },
                    },
                };
                SendInput(
                    &[key(Default::default()), key(KEYEVENTF_KEYUP)],
                    std::mem::size_of::<INPUT>() as i32,
                );
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
                SwitchToThisWindow(hwnd, true);
            }
            std::thread::sleep(Duration::from_millis(200));
            // SAFETY: no preconditions.
            if unsafe { GetForegroundWindow() }.0 as isize == self.hwnd {
                return;
            }
        }
        panic!("could not bring the test game to the front");
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Game {
    fn drop(&mut self) {
        self.kill();
    }
}

/// The recorder under test, with its own library and buffer folders.
struct Rec {
    recorder: Option<Recorder>,
    root: tempfile::TempDir,
    cache: tempfile::TempDir,
    started: Instant,
    errors: Vec<String>,
}

impl Rec {
    fn start(games: &[&str]) -> Self {
        Self::start_with(games, |_| {})
    }

    /// With settings changed by `change`.
    fn start_with(games: &[&str], change: impl FnOnce(&mut Settings)) -> Self {
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let mut settings = Settings {
            enabled: true,
            seconds: SECONDS,
            fps: FPS,
            // Hosted runners have no sound device.
            game_audio: false,
            hotkey: "Ctrl+Alt+Shift+F12".into(),
            // Off unless a test sets one: an installed ReplayRack holds the default.
            bookmark_hotkey: String::new(),
            save_sound: false,
            games: games.iter().map(|g| g.to_string()).collect(),
            ..Settings::default()
        };
        change(&mut settings);
        let recorder = Recorder::start(
            settings,
            Some(root.path().to_owned()),
            cache.path().join("replay"),
            egui::Context::default(),
        )
        .expect("recorder");
        Self {
            recorder: Some(recorder),
            root,
            cache,
            started: Instant::now(),
            errors: Vec::new(),
        }
    }

    fn log(&self, what: &str) {
        println!("{:6.1}s {what}", self.started.elapsed().as_secs_f64());
    }

    /// Waits up to `timeout` for an event matching `want`, logging all events.
    fn wait_for(
        &mut self,
        timeout: Duration,
        mut want: impl FnMut(&Event) -> bool,
    ) -> Option<Event> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            for e in self.recorder.as_ref().unwrap().poll() {
                self.log(&format!("{e:?}"));
                if let Event::Error(msg) = &e {
                    self.errors.push(msg.clone());
                }
                if want(&e) {
                    return Some(e);
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    /// Lets `secs` pass, logging events.
    fn idle(&mut self, secs: f64) {
        self.wait_for(Duration::from_secs_f64(secs), |_| false);
    }

    fn expect_recording(&mut self) {
        let found = self.wait_for(Duration::from_secs(15), |e| {
            matches!(e, Event::State(State::Recording { .. }))
        });
        assert!(found.is_some(), "the recorder did not start recording");
    }

    /// Saves a replay and returns it, read back.
    fn save(&mut self, name: &str) -> Clip {
        let path = self.save_file(name);
        let clip = Clip::read(&path);
        self.log(&format!("{name}: {}", clip.summary()));
        clip
    }

    /// Saves a replay and returns its path.
    fn save_file(&mut self, name: &str) -> PathBuf {
        self.log(&format!("save {name}"));
        self.recorder.as_ref().unwrap().save();
        let saved = self.wait_for(Duration::from_secs(20), |e| matches!(e, Event::Saved(_)));
        let Some(Event::Saved(path)) = saved else {
            panic!("no replay saved; errors: {:?}", self.errors);
        };
        assert!(
            path.starts_with(self.root.path()),
            "saved outside the library"
        );
        if let Some(out) = std::env::var_os("REPLAYRACK_E2E_OUT") {
            let out = PathBuf::from(out);
            let _ = std::fs::create_dir_all(&out);
            let _ = std::fs::copy(&path, out.join(format!("{name}.mp4")));
        }
        path
    }

    fn assert_no_errors(&self) {
        assert!(self.errors.is_empty(), "recorder errors: {:?}", self.errors);
    }
}

impl Drop for Rec {
    fn drop(&mut self) {
        // Stops recording before the folders are removed.
        drop(self.recorder.take());
    }
}

/// A saved replay, decoded frame by frame.
struct Clip {
    /// `(tick, game id)` per frame; `None` for a frame that is not a test game's.
    frames: Vec<Option<(u32, u32)>>,
}

impl Clip {
    fn read(path: &Path) -> Self {
        // The brightness across a band through the middle, averaged into 10
        // samples per bar.
        let width = BARS * 10;
        let out = Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(path)
            .args([
                "-vf",
                &format!("crop=iw:ih/3:0:ih/3,scale={width}:1:flags=area,format=gray"),
                "-f",
                "rawvideo",
                "-",
            ])
            .output()
            .expect("ffmpeg");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let frames = out
            .stdout
            .chunks_exact(width)
            .map(|row| decode(&std::array::from_fn(|i| row[i * 10 + 5])))
            .collect();
        Self { frames }
    }

    fn seconds(&self) -> f64 {
        self.frames.len() as f64 / f64::from(FPS)
    }

    fn foreign(&self) -> usize {
        self.frames.iter().filter(|f| f.is_none()).count()
    }

    fn ids(&self) -> Vec<u32> {
        let mut ids: Vec<u32> = self.frames.iter().flatten().map(|f| f.1).collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Ticks between consecutive readable frames.
    fn steps(&self) -> Vec<i64> {
        let ticks: Vec<i64> = self
            .frames
            .iter()
            .flatten()
            .map(|f| i64::from(f.0))
            .collect();
        ticks.windows(2).map(|w| w[1] - w[0]).collect()
    }

    /// Gaps longer than `secs`, in seconds.
    fn gaps(&self, secs: f64) -> Vec<f64> {
        self.steps()
            .into_iter()
            .map(|s| s as f64 / f64::from(TICKS))
            .filter(|&s| s > secs)
            .collect()
    }

    fn summary(&self) -> String {
        let steps = self.steps();
        let count = |f: &dyn Fn(i64) -> bool| steps.iter().filter(|&&s| f(s)).count();
        format!(
            "{:.2} s, {} frames, ids {:?}, unreadable {}, steps: on time {}, repeated {}, \
             skipped {}, backwards {}, gaps over 0.5 s {:?}",
            self.seconds(),
            self.frames.len(),
            self.ids(),
            self.foreign(),
            count(&|s| (STEP - 1..=STEP + 1).contains(&s)),
            count(&|s| s == 0),
            count(&|s| s > STEP + 1),
            count(&|s| s < 0),
            self.gaps(0.5),
        )
    }

    /// Footage of game `id` only, `min`–`max` seconds long, played in order and
    /// smoothly apart from `gaps` pauses over 0.5 s.
    fn assert_clean(&self, id: u32, min: f64, max: f64, gaps: usize) {
        let summary = self.summary();
        assert_eq!(self.ids(), [id], "{summary}");
        assert!(
            self.foreign() * 50 <= self.frames.len(),
            "over 2 % unreadable frames: {summary}"
        );
        assert!(
            (min..=max).contains(&self.seconds()),
            "length outside {min}–{max} s: {summary}"
        );
        let steps = self.steps();
        assert!(
            steps.iter().all(|&s| s >= 0),
            "frames out of order: {summary}"
        );
        let on_time = steps
            .iter()
            .filter(|&&s| (STEP - 1..=STEP + 1).contains(&s))
            .count();
        assert!(
            on_time * 10 >= steps.len() * 9,
            "under 90 % of frames on time: {summary}"
        );
        assert_eq!(self.gaps(0.5).len(), gaps, "pauses: {summary}");
    }
}

/// The command line of the running capture, to tell which method it uses.
fn capture_method() -> &'static str {
    let out = Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "(Get-CimInstance Win32_Process -Filter \"name='ffmpeg.exe'\").CommandLine",
        ])
        .output()
        .unwrap();
    let line = String::from_utf8_lossy(&out.stdout);
    match () {
        _ if line.contains("ddagrab") => "monitor",
        _ if line.contains("gfxcapture") => "window",
        _ => "none",
    }
}

/// The test game and the checker, without the recorder: a GDI screen recording
/// (no GPU needed) must read back as the game's frames, in order.
#[test]
#[ignore = "takes over the desktop; see the module docs"]
fn checker_reads_a_screen_recording() {
    if !enabled() {
        return;
    }
    let _game = Game::start(3, false);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("screen.mp4");
    let status = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-y",
            "-f",
            "gdigrab",
            "-framerate",
        ])
        .arg(FPS.to_string())
        // The primary monitor, which the game fills: the desktop would take in
        // other monitors, and the window alone shows no Direct3D drawing.
        .args(primary_monitor_area())
        .args([
            "-i",
            "desktop",
            // Constant rate: a grab too slow for it (software rendering on CI)
            // repeats frames instead of shortening the clip.
            "-r",
            "60",
            "-t",
            "4",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
        ])
        .args(["-pix_fmt", "yuv420p"])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    let clip = Clip::read(&path);
    let summary = clip.summary();
    println!("{summary}");
    assert_eq!(clip.ids(), [3], "{summary}");
    // A GDI grab can still copy the window mid-update now and then.
    assert!(clip.foreign() * 10 <= clip.frames.len(), "{summary}");
    assert!((3.5..=4.5).contains(&clip.seconds()), "{summary}");
    assert!(clip.steps().iter().all(|&s| s >= 0), "{summary}");
}

#[test]
#[ignore = "takes over the desktop; see the module docs"]
fn fullscreen_game_is_recorded_from_its_monitor() {
    if !enabled() {
        return;
    }
    let _game = Game::start(1, false);
    let mut rec = Rec::start(&[]);
    rec.expect_recording();
    rec.idle(3.0);
    assert_eq!(capture_method(), "monitor");
    rec.idle(10.0);
    rec.save("fullscreen").assert_clean(1, 9.0, 12.0, 0);
    rec.assert_no_errors();
}

/// With the game's sound recorded too, no frames are lost, and the sound plays
/// with its frames: the test game beeps as each second of its clock starts.
#[test]
#[ignore = "takes over the desktop; see the module docs"]
fn game_sound_costs_no_frames_and_stays_in_sync() {
    if !enabled() {
        return;
    }
    let _game = Game::start_with(1, false, &["--beep"]);
    let mut rec = Rec::start_with(&[], |s| s.game_audio = true);
    rec.expect_recording();
    rec.idle(13.0);
    let path = rec.save_file("sound");
    let clip = Clip::read(&path);
    println!("{}", clip.summary());
    clip.assert_clean(1, 9.0, 12.0, 0);
    // Playing a sound takes Windows a few tens of milliseconds.
    let offsets = beep_offsets(&path, &clip);
    assert!(offsets.len() >= 7, "beeps found: {offsets:?}");
    assert!(
        offsets.iter().all(|o| (0.0..0.08).contains(o)),
        "beep minus frame, seconds: {offsets:?}"
    );
    rec.assert_no_errors();
}

/// Saving a replay leaves the capture running: the next replay spans the first
/// save without a pause.
#[test]
#[ignore = "takes over the desktop; see the module docs"]
fn saving_keeps_the_capture_running() {
    if !enabled() {
        return;
    }
    let _game = Game::start_with(1, false, &["--beep"]);
    let mut rec = Rec::start_with(&[], |s| s.game_audio = true);
    rec.expect_recording();
    rec.idle(6.0);
    let before = ffmpeg_pids();
    rec.save("first");
    rec.idle(6.0);
    assert_eq!(ffmpeg_pids(), before, "the capture restarted");
    rec.save("second").assert_clean(1, 9.0, 12.0, 0);
    rec.assert_no_errors();
}

/// Process ids of the running ffmpeg captures.
fn ffmpeg_pids() -> String {
    let out = Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "(Get-CimInstance Win32_Process -Filter \"name='ffmpeg.exe'\" | ? CommandLine -match 'ddagrab|gfxcapture').ProcessId",
        ])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// With the buffer in memory, no segment goes to disk, and a replay joining two
/// recordings (before and after another window was in front) is as on disk.
#[test]
#[ignore = "takes over the desktop; see the module docs"]
fn buffer_in_memory_records_and_saves() {
    if !enabled() {
        return;
    }
    let game = Game::start_with(1, false, &["--beep"]);
    let mut rec = Rec::start_with(&[], |s| {
        s.game_audio = true;
        s.memory_buffer = true;
    });
    rec.expect_recording();
    rec.idle(6.0);
    let other = Game::start(7, true);
    rec.idle(4.0);
    game.focus();
    rec.idle(6.0);
    drop(other);
    assert_eq!(
        segment_files(rec.cache.path()),
        0,
        "segments written to disk"
    );
    rec.save("memory").assert_clean(1, 8.0, 12.0, 1);
    rec.assert_no_errors();
}

/// Segment files under `dir`.
fn segment_files(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .map(|p| match p.is_dir() {
            true => segment_files(&p),
            false => usize::from(p.extension().is_some_and(|e| e == "ts")),
        })
        .sum()
}

/// Seconds from each frame that starts a second of the game's clock to the beep
/// played with it, for the beeps in the middle of `path` (decoded as `clip`).
fn beep_offsets(path: &Path, clip: &Clip) -> Vec<f64> {
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "info", "-i"])
        .arg(path)
        .args([
            "-vn",
            "-af",
            "silencedetect=n=-40dB:d=0.3",
            "-f",
            "null",
            "-",
        ])
        .output()
        .expect("ffmpeg");
    let log = String::from_utf8_lossy(&out.stderr);
    let beeps = log
        .split("silence_end:")
        .skip(1)
        .filter_map(|t| t.split_whitespace().next()?.parse::<f64>().ok());
    let video_start: f64 = probe(path, "v:0", "stream=start_time")
        .first()
        .and_then(|t| t.parse().ok())
        .unwrap_or(0.0);
    let mut seconds = Vec::new();
    let mut previous: Option<u32> = None;
    for (i, frame) in clip.frames.iter().enumerate() {
        if let Some((tick, _)) = frame {
            if previous.is_some_and(|p| p / TICKS != tick / TICKS) {
                seconds.push(video_start + i as f64 / f64::from(FPS));
            }
            previous = Some(*tick);
        }
    }
    let end = clip.seconds() - 0.5;
    beeps
        .filter(|&b| (0.5..end).contains(&b))
        .filter_map(|b| {
            seconds
                .iter()
                .map(|s| b - s)
                .min_by(|x, y| x.abs().total_cmp(&y.abs()))
        })
        .collect()
}

#[test]
#[ignore = "takes over the desktop; see the module docs"]
fn listed_game_in_a_window_is_recorded_from_its_window() {
    if !enabled() {
        return;
    }
    let _game = Game::start(1, true);
    let mut rec = Rec::start(&["test_game.exe"]);
    rec.expect_recording();
    rec.idle(3.0);
    assert_eq!(capture_method(), "window");
    rec.idle(10.0);
    rec.save("windowed").assert_clean(1, 9.0, 12.0, 0);
    rec.assert_no_errors();
}

#[test]
#[ignore = "takes over the desktop; see the module docs"]
fn other_windows_in_front_are_not_recorded() {
    if !enabled() {
        return;
    }
    let game = Game::start(1, false);
    let mut rec = Rec::start(&[]);
    rec.expect_recording();
    rec.idle(6.0);
    // A window in front of the game (not a game: not listed, not fullscreen).
    let other = Game::start(7, true);
    rec.idle(6.0);
    game.focus();
    rec.idle(6.0);
    drop(other);
    let clip = rec.save("away");
    clip.assert_clean(1, 6.0, 12.0, 1);
    rec.assert_no_errors();
}

#[test]
#[ignore = "takes over the desktop; see the module docs"]
fn switching_games_keeps_each_games_footage_apart() {
    if !enabled() {
        return;
    }
    let a = Game::start(1, false);
    let mut rec = Rec::start(&[]);
    rec.expect_recording();
    rec.idle(6.0);
    let _b = Game::start(2, false);
    rec.idle(6.0);
    rec.save("switch-b").assert_clean(2, 4.0, 7.0, 0);
    a.focus();
    rec.idle(5.0);
    // A's footage from before and after B, joined.
    rec.save("switch-a").assert_clean(1, 9.0, 12.0, 1);
    rec.assert_no_errors();
}

#[test]
#[ignore = "takes over the desktop; see the module docs"]
fn recording_survives_a_capture_crash() {
    if !enabled() {
        return;
    }
    let _game = Game::start(1, false);
    let mut rec = Rec::start(&[]);
    rec.expect_recording();
    rec.idle(6.0);
    // As a driver reset or a display mode change would end it.
    let _ = Command::new("taskkill")
        .args(["/F", "/IM", "ffmpeg.exe"])
        .output();
    rec.log("killed the capture");
    rec.idle(8.0);
    rec.save("crash").assert_clean(1, 9.0, 12.0, 1);
    rec.assert_no_errors();
}

#[test]
#[ignore = "takes over the desktop; see the module docs"]
fn a_closed_game_can_still_be_saved() {
    if !enabled() {
        return;
    }
    let mut game = Game::start(1, false);
    let mut rec = Rec::start(&[]);
    rec.expect_recording();
    rec.idle(8.0);
    game.kill();
    rec.log("closed the game");
    rec.idle(2.0);
    rec.save("closed").assert_clean(1, 6.0, 9.0, 0);
    rec.assert_no_errors();
}

/// What ffprobe prints for `entries` of `path` (one value per line).
fn probe(path: &Path, select: &str, entries: &str) -> Vec<String> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            select,
            "-show_entries",
            entries,
        ])
        .args(["-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .collect()
}

/// Presses `keys` together, as a player would a hotkey.
fn press(keys: &[u16]) {
    let input = |vk: u16, up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    Default::default()
                },
                ..Default::default()
            },
        },
    };
    let mut events: Vec<INPUT> = keys.iter().map(|&k| input(k, false)).collect();
    events.extend(keys.iter().rev().map(|&k| input(k, true)));
    // SAFETY: plain input events, sized for the call.
    unsafe { SendInput(&events, std::mem::size_of::<INPUT>() as i32) };
}

/// HEVC, the microphone on its own track and a bookmark, in one recording.
#[test]
#[ignore = "takes over the desktop; needs a microphone and an HEVC encoder"]
fn hevc_microphone_track_and_bookmark() {
    if !enabled() {
        return;
    }
    let _game = Game::start(1, false);
    let mut rec = Rec::start_with(&[], |s| {
        s.codec = replayrack::recorder::buffer::Codec::Hevc;
        s.game_audio = true;
        s.microphone = true;
        s.separate_microphone = true;
        s.bookmark_hotkey = "Ctrl+Alt+Shift+F11".into();
    });
    rec.expect_recording();
    rec.idle(4.0);
    // Ctrl, Alt, Shift, F11.
    press(&[0x11, 0x12, 0x10, 0x7A]);
    let marked = rec.wait_for(Duration::from_secs(3), |e| matches!(e, Event::Marked));
    assert!(marked.is_some(), "the bookmark hotkey did nothing");
    rec.idle(4.0);
    let path = rec.save_file("features");
    let codec = probe(&path, "v:0", "stream=codec_name,codec_tag_string");
    let tracks = probe(&path, "a", "stream_tags=handler_name");
    let chapters = probe(&path, "v:0", "chapter=start_time:chapter_tags=title");
    rec.log(&format!("{codec:?} {tracks:?} {chapters:?}"));
    assert_eq!(codec, ["hevc,hvc1"]);
    assert_eq!(tracks, ["Game", "Microphone"]);
    let mark: f64 = chapters
        .iter()
        .find_map(|c| c.strip_suffix(",Bookmark 1")?.parse().ok())
        .expect("a bookmark chapter");
    // Pressed about 4 s in, of about 8 s recorded.
    assert!((2.5..=6.5).contains(&mark), "bookmark at {mark} s");
    let clip = Clip::read(&path);
    rec.log(&clip.summary());
    assert_eq!(clip.ids(), [1]);
    // Mostly fresh frames (the microphone split once starved the video).
    let steps = clip.steps();
    let repeated = steps.iter().filter(|&&s| s == 0).count();
    assert!(repeated * 2 < steps.len(), "{}", clip.summary());
}

/// gdigrab options for a band across the middle of the primary monitor (which
/// starts at the desktop origin): the bars are read there, and a full 4K grab
/// is too slow for the frame rate.
fn primary_monitor_area() -> Vec<String> {
    // SAFETY: plain queries. Per-monitor DPI aware, so the rectangle is in the
    // physical pixels gdigrab uses, whatever the scaling of each monitor.
    let m = unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(
            MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY),
            &mut info,
        );
        info.rcMonitor
    };
    let band = 96;
    vec![
        "-offset_x".into(),
        m.left.to_string(),
        "-offset_y".into(),
        ((m.top + m.bottom) / 2 - band / 2).to_string(),
        "-video_size".into(),
        format!("{}x{band}", m.right - m.left),
    ]
}
