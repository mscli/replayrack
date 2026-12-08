//! End-to-end tests of the replay recorder on Linux (X11) against
//! `examples/test_game.rs`, the stand-in game that draws the time as a frame code.
//! Each saved replay is read back frame by frame, so dropped, repeated,
//! out-of-order and foreign frames show exactly. The Linux counterpart of
//! `recorder_e2e.rs`.
//!
//! They need an X display of their own, without a window manager: Xvfb.
//!
//! ```text
//! REPLAYRACK_E2E=1 xvfb-run -a -s "-screen 0 1280x720x24" \
//!     cargo test --test recorder_e2e_linux -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! `REPLAYRACK_E2E_OUT` names a folder to keep the saved replays in.
//! `REPLAYRACK_E2E_AUDIO=1` also runs the sound test (needs a PulseAudio or
//! PipeWire server with a default output and input; the VM uses null sinks).
//! `REPLAYRACK_E2E_CPU=1` also measures the cost of a 30-second recording.

#![cfg(target_os = "linux")]

#[path = "support/frame_code.rs"]
mod frame_code;

use frame_code::{decode, BARS, TICKS};
use replayrack::recorder::{Event, Recorder, Settings, State};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt as _, InputFocus, Keycode, StackMode, Window,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

/// Recording frame rate; the game's code advances `TICKS / FPS` per frame.
const FPS: u32 = 60;
const STEP: i64 = (TICKS / FPS) as i64;
/// Replay length (the recorder's minimum).
const SECONDS: u32 = 10;

/// Skips the test unless end-to-end tests were asked for.
fn enabled() -> bool {
    let on = std::env::var_os("REPLAYRACK_E2E").is_some_and(|v| v == "1");
    if !on {
        eprintln!("skipped: set REPLAYRACK_E2E=1 (needs an X display of its own)");
    }
    // The recorder refuses Wayland sessions; these tests run on their own X
    // display whatever desktop started them.
    std::env::remove_var("WAYLAND_DISPLAY");
    std::env::set_var("XDG_SESSION_TYPE", "x11");
    on
}

fn x11() -> (RustConnection, Window) {
    let (conn, screen) = connect();
    let root = conn.setup().roots[screen].root;
    (conn, root)
}

/// Connects to the display, waiting out a busy server.
fn connect() -> (RustConnection, usize) {
    let mut last = None;
    for _ in 0..20 {
        match x11rb::connect(None) {
            Ok(c) => return c,
            Err(e) => last = Some(e),
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    panic!("no X display (run under xvfb-run): {last:?}");
}

/// A running test game.
struct Game {
    child: Child,
    window: Window,
}

impl Game {
    fn start(id: u32, windowed: bool) -> Self {
        // Cargo builds examples with the tests, into `<target>/<profile>/examples`
        // above this test's executable.
        let this = std::env::current_exe().unwrap();
        let exe = this
            .ancestors()
            .map(|d| d.join("examples").join("test_game"))
            .find(|p| p.exists())
            .expect("test_game was not built (run `cargo test`)");
        let mut cmd = Command::new(&exe);
        cmd.args(["--id", &id.to_string()]).stdout(Stdio::piped());
        if windowed {
            cmd.arg("--windowed");
        }
        let mut child = cmd
            .spawn()
            .unwrap_or_else(|e| panic!("{}: {e}", exe.display()));
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let window = line
            .trim()
            .strip_prefix("window ")
            .unwrap()
            .parse()
            .unwrap();
        let game = Self { child, window };
        game.focus();
        game
    }

    /// Brings the window to the front and gives it the keyboard, as clicking it
    /// would.
    fn focus(&self) {
        let (conn, _) = x11();
        for _ in 0..10 {
            let _ = conn.configure_window(
                self.window,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            );
            let _ = conn.set_input_focus(InputFocus::PARENT, self.window, x11rb::CURRENT_TIME);
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(200));
            let focus = conn.get_input_focus().unwrap().reply().unwrap().focus;
            if focus == self.window {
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
    _cache: tempfile::TempDir,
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
            // Hosted runners have no sound server.
            game_audio: false,
            hotkey: "Ctrl+Alt+Shift+F12".into(),
            bookmark_hotkey: "Ctrl+Alt+Shift+F11".into(),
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
            _cache: cache,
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
        assert!(
            found.is_some(),
            "the recorder did not start recording; errors: {:?}",
            self.errors
        );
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
        self.saved(name)
    }

    /// Waits for a save asked for already and returns its path.
    fn saved(&mut self, name: &str) -> PathBuf {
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

/// The ffmpeg processes recording right now: their pids and command lines.
fn captures() -> Vec<(u32, String)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let line = String::from_utf8_lossy(&cmdline).replace('\0', " ");
        if line.starts_with("ffmpeg ") && line.contains("x11grab") {
            found.push((pid, line));
        }
    }
    found
}

/// How the running capture reads the screen.
fn capture_method() -> &'static str {
    let lines = captures();
    match lines.first() {
        Some((_, line)) if line.contains("-window_id") => "window",
        Some(_) => "monitor",
        None => "none",
    }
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

/// The keycode of an X keysym on this display.
fn keycode(conn: &RustConnection, keysym: u32) -> Keycode {
    let setup = conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let mapping = conn
        .get_keyboard_mapping(min, max - min + 1)
        .unwrap()
        .reply()
        .unwrap();
    let per = usize::from(mapping.keysyms_per_keycode).max(1);
    let i = mapping
        .keysyms
        .chunks(per)
        .position(|syms| syms.contains(&keysym))
        .unwrap_or_else(|| panic!("keysym {keysym:#x} is not on this keyboard"));
    min + i as Keycode
}

const CONTROL_L: u32 = 0xffe3;
const SHIFT_L: u32 = 0xffe1;
const ALT_L: u32 = 0xffe9;
const F11: u32 = 0xffc8;
const F12: u32 = 0xffc9;

/// Presses `keysyms` together, as a player would a hotkey (XTest).
fn press(keysyms: &[u32]) {
    let (conn, root) = x11();
    let codes: Vec<Keycode> = keysyms.iter().map(|&k| keycode(&conn, k)).collect();
    let fake = |kind: u8, code: Keycode| {
        conn.xtest_fake_input(kind, code, x11rb::CURRENT_TIME, root, 0, 0, 0)
            .unwrap();
        conn.flush().unwrap();
        std::thread::sleep(Duration::from_millis(20));
    };
    for &c in &codes {
        fake(2, c); // KeyPress
    }
    for &c in codes.iter().rev() {
        fake(3, c); // KeyRelease
    }
}

/// The test game and the checker, without the recorder: a plain screen recording
/// must read back as the game's frames, in order.
#[test]
#[ignore = "needs its own X display; see the module docs"]
fn checker_reads_a_screen_recording() {
    if !enabled() {
        return;
    }
    let _game = Game::start(3, false);
    let (conn, root) = x11();
    let screen = conn.get_geometry(root).unwrap().reply().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("screen.mp4");
    let status = Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-y",
            "-f",
            "x11grab",
            "-framerate",
        ])
        .arg(FPS.to_string())
        .args([
            "-video_size",
            &format!("{}x{}", screen.width, screen.height),
        ])
        .args(["-i", &format!("{}+0,0", std::env::var("DISPLAY").unwrap())])
        .args(["-t", "4", "-c:v", "libx264", "-preset", "ultrafast"])
        .args(["-pix_fmt", "yuv420p"])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    let clip = Clip::read(&path);
    let summary = clip.summary();
    println!("{summary}");
    assert_eq!(clip.ids(), [3], "{summary}");
    assert!(clip.foreign() * 10 <= clip.frames.len(), "{summary}");
    assert!((3.5..=4.5).contains(&clip.seconds()), "{summary}");
    assert!(clip.steps().iter().all(|&s| s >= 0), "{summary}");
}

#[test]
#[ignore = "needs its own X display; see the module docs"]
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

#[test]
#[ignore = "needs its own X display; see the module docs"]
fn listed_game_in_a_window_is_recorded_from_its_window() {
    if !enabled() {
        return;
    }
    let _game = Game::start(1, true);
    let mut rec = Rec::start(&["test_game"]);
    rec.expect_recording();
    rec.idle(3.0);
    assert_eq!(capture_method(), "window");
    rec.idle(10.0);
    rec.save("windowed").assert_clean(1, 9.0, 12.0, 0);
    rec.assert_no_errors();
}

#[test]
#[ignore = "needs its own X display; see the module docs"]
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
#[ignore = "needs its own X display; see the module docs"]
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
#[ignore = "needs its own X display; see the module docs"]
fn recording_survives_a_capture_crash() {
    if !enabled() {
        return;
    }
    let _game = Game::start(1, false);
    let mut rec = Rec::start(&[]);
    rec.expect_recording();
    rec.idle(6.0);
    // As a display mode change would end it.
    for (pid, _) in captures() {
        let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    }
    rec.log("killed the capture");
    rec.idle(8.0);
    rec.save("crash").assert_clean(1, 9.0, 12.0, 1);
    rec.assert_no_errors();
}

#[test]
#[ignore = "needs its own X display; see the module docs"]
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

/// The bookmark hotkey marks a chapter, the save hotkey saves.
#[test]
#[ignore = "needs its own X display; see the module docs"]
fn hotkeys_mark_and_save() {
    if !enabled() {
        return;
    }
    let _game = Game::start(1, false);
    let mut rec = Rec::start(&[]);
    rec.expect_recording();
    rec.idle(4.0);
    press(&[CONTROL_L, ALT_L, SHIFT_L, F11]);
    let marked = rec.wait_for(Duration::from_secs(3), |e| matches!(e, Event::Marked));
    assert!(marked.is_some(), "the bookmark hotkey did nothing");
    rec.idle(4.0);
    rec.log("save hotkey");
    press(&[CONTROL_L, ALT_L, SHIFT_L, F12]);
    let path = rec.saved("hotkeys");
    let chapters = probe(&path, "v:0", "chapter=start_time:chapter_tags=title");
    rec.log(&format!("{chapters:?}"));
    let mark: f64 = chapters
        .iter()
        .find_map(|c| c.strip_suffix(",Bookmark 1")?.parse().ok())
        .expect("a bookmark chapter");
    // Pressed about 4 s in, of about 8 s recorded.
    assert!((2.5..=6.5).contains(&mark), "bookmark at {mark} s");
    let clip = Clip::read(&path);
    rec.log(&clip.summary());
    assert_eq!(clip.ids(), [1]);
    rec.assert_no_errors();
}

/// A Wayland session is told it cannot record yet, without crashing.
#[test]
#[ignore = "needs its own X display; see the module docs"]
fn wayland_session_is_reported() {
    if !enabled() {
        return;
    }
    std::env::set_var("WAYLAND_DISPLAY", "wayland-0");
    let mut rec = Rec::start(&[]);
    // The recorder thread reads the environment as it starts.
    let error = rec.wait_for(Duration::from_secs(5), |e| matches!(e, Event::Error(_)));
    std::env::remove_var("WAYLAND_DISPLAY");
    let Some(Event::Error(text)) = error else {
        panic!("no error was reported");
    };
    assert!(text.contains("Wayland"), "{text}");
    // Still answers, and stops cleanly.
    rec.recorder.as_ref().unwrap().save();
    rec.idle(1.0);
}

/// Desktop sound and the microphone, on their own tracks. Needs a sound server.
#[test]
#[ignore = "needs its own X display and a sound server; see the module docs"]
fn desktop_sound_and_microphone_tracks() {
    if !enabled() {
        return;
    }
    if !std::env::var_os("REPLAYRACK_E2E_AUDIO").is_some_and(|v| v == "1") {
        eprintln!("skipped: set REPLAYRACK_E2E_AUDIO=1 (needs a sound server)");
        return;
    }
    let _game = Game::start(1, false);
    let mut rec = Rec::start_with(&[], |s| {
        s.game_audio = true;
        s.microphone = true;
        s.separate_microphone = true;
    });
    rec.expect_recording();
    rec.idle(8.0);
    let path = rec.save_file("sound");
    let tracks = probe(&path, "a", "stream_tags=handler_name");
    let rates = probe(&path, "a", "stream=sample_rate,channels");
    rec.log(&format!("{tracks:?} {rates:?}"));
    assert_eq!(tracks, ["Game", "Microphone"]);
    assert_eq!(rates, ["48000,2", "48000,2"]);
    let clip = Clip::read(&path);
    rec.log(&clip.summary());
    clip.assert_clean(1, 6.0, 9.0, 0);
    // The sound runs as long as the picture.
    let lengths = probe(&path, "a", "stream=duration");
    let video = probe(&path, "v:0", "stream=duration");
    let secs = |v: &[String]| v[0].parse::<f64>().unwrap();
    for a in &lengths {
        assert!(
            (secs(std::slice::from_ref(a)) - secs(&video)).abs() < 0.5,
            "audio {a} s, video {video:?} s"
        );
    }
    rec.assert_no_errors();
}

/// CPU time of one process from `/proc`, in clock ticks.
fn cpu_ticks(pid: u32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let after = stat.rsplit(')').next().unwrap_or("");
    let fields: Vec<&str> = after.split_whitespace().collect();
    // utime and stime: fields 14 and 15 of the line, 12 and 13 after the name.
    let get = |i: usize| {
        fields
            .get(i)
            .and_then(|f| f.parse::<u64>().ok())
            .unwrap_or(0)
    };
    get(11) + get(12)
}

/// The cost of recording: CPU of ReplayRack's recorder (this process) and of
/// ffmpeg over 30 seconds. Prints the numbers; fails only if nothing recorded.
#[test]
#[ignore = "needs its own X display; see the module docs"]
fn cpu_of_a_30_second_recording() {
    if !enabled() {
        return;
    }
    if !std::env::var_os("REPLAYRACK_E2E_CPU").is_some_and(|v| v == "1") {
        eprintln!("skipped: set REPLAYRACK_E2E_CPU=1");
        return;
    }
    let _game = Game::start(1, false);
    let mut rec = Rec::start_with(&[], |s| s.seconds = 60);
    rec.expect_recording();
    rec.idle(3.0);
    let ffmpeg = captures().first().map(|c| c.0).expect("ffmpeg running");
    let hz = 100.0;
    let (me0, ff0, t0) = (
        cpu_ticks(std::process::id()),
        cpu_ticks(ffmpeg),
        Instant::now(),
    );
    rec.idle(30.0);
    let secs = t0.elapsed().as_secs_f64();
    let me = (cpu_ticks(std::process::id()) - me0) as f64 / hz / secs * 100.0;
    let ff = (cpu_ticks(ffmpeg) - ff0) as f64 / hz / secs * 100.0;
    let rss = |pid: u32| {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .unwrap_or_default()
            .lines()
            .find_map(|l| l.strip_prefix("VmRSS:"))
            .map(|v| v.trim().to_owned())
            .unwrap_or_default()
    };
    println!(
        "CPU over {secs:.0} s (percent of one core): recorder process {me:.2} %, ffmpeg {ff:.1} %; \
         memory: recorder {}, ffmpeg {}",
        rss(std::process::id()),
        rss(ffmpeg)
    );
    let clip = rec.save("cpu");
    assert!(clip.seconds() > 20.0, "{}", clip.summary());
    rec.assert_no_errors();
}
