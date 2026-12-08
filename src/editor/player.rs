//! The editor's embedded mpv: its own process, drawing into the editor's child
//! window (`--wid`), controlled over a private JSON IPC endpoint.
//!
//! Two connections are used, because a Windows pipe opened for synchronous I/O
//! serves one call at a time: a reader thread observes `time-pos`, `pause`,
//! `duration` and the display size and wakes the UI (at most `WAKE_INTERVAL`
//! apart for the moving playhead, at once for anything else); a command thread
//! sends commands, merging queued seeks so a drag never builds a backlog.
//!
//! Without a child window (Wayland) the same mpv opens its own window instead.

use crate::mpv::{command, connect, json_field, locate, Stream};
use crossbeam_channel::{Receiver, Sender};
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Least time between wake-ups for playhead movement (about 30 Hz).
pub const WAKE_INTERVAL: Duration = Duration::from_millis(33);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// What mpv last reported.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PlayState {
    pub time: f64,
    pub duration: f64,
    pub paused: bool,
    /// Display size of the video, once known.
    pub video: Option<(u32, u32)>,
    /// The IPC connection is up.
    pub connected: bool,
    /// mpv exited or could not be reached.
    pub gone: bool,
}

/// A command for the embedded mpv.
#[derive(Debug, Clone, PartialEq)]
pub enum Cmd {
    /// Absolute seek; `exact` for frame accuracy, else to the nearest keyframe.
    Seek {
        t: f64,
        exact: bool,
    },
    SetPause(bool),
    /// `frame-step` (true) or `frame-back-step`.
    Frame(bool),
    /// Loops playback over `start..end` (A-B loop); `None` clears it.
    Loop(Option<(f64, f64)>),
    /// Plays the first two audio tracks mixed (game and microphone), or only
    /// the first.
    MixAudio(bool),
    Quit,
}

impl Cmd {
    fn args(&self) -> Vec<String> {
        let s = |v: &[&str]| v.iter().map(|a| (*a).to_owned()).collect();
        match self {
            Cmd::Seek { t, exact } => s(&[
                "seek",
                &format!("{:.3}", t.max(0.0)),
                if *exact {
                    "absolute+exact"
                } else {
                    "absolute+keyframes"
                },
            ]),
            Cmd::SetPause(p) => s(&["set", "pause", if *p { "yes" } else { "no" }]),
            // A graph must route the video too, or it is not shown.
            Cmd::MixAudio(true) => s(&[
                "set",
                "lavfi-complex",
                "[aid1][aid2]amix=inputs=2:normalize=0[ao];[vid1]null[vo]",
            ]),
            Cmd::MixAudio(false) => s(&["set", "lavfi-complex", ""]),
            Cmd::Frame(true) => s(&["frame-step"]),
            Cmd::Frame(false) => s(&["frame-back-step"]),
            Cmd::Loop(None) => s(&["set", "ab-loop-a", "no"]),
            Cmd::Loop(Some(_)) => Vec::new(),
            Cmd::Quit => s(&["quit"]),
        }
    }

    /// The IPC lines for this command, numbered from `id`.
    fn lines(&self, id: u64) -> Vec<String> {
        match self {
            Cmd::Loop(Some((a, b))) => vec![
                command(id, &["set", "ab-loop-a", &format!("{a:.3}")]),
                command(id + 1, &["set", "ab-loop-b", &format!("{b:.3}")]),
            ],
            Cmd::Loop(None) => vec![
                command(id, &["set", "ab-loop-a", "no"]),
                command(id + 1, &["set", "ab-loop-b", "no"]),
            ],
            other => {
                let args = other.args();
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                vec![command(id, &refs)]
            }
        }
    }
}

/// Merges a queue of commands: consecutive seeks collapse into the last one.
pub fn coalesce(cmds: Vec<Cmd>) -> Vec<Cmd> {
    let mut out: Vec<Cmd> = Vec::with_capacity(cmds.len());
    for cmd in cmds {
        match (out.last_mut(), &cmd) {
            (Some(last @ Cmd::Seek { .. }), Cmd::Seek { .. }) => *last = cmd,
            (Some(last @ Cmd::Loop(_)), Cmd::Loop(_)) => *last = cmd,
            _ => out.push(cmd),
        }
    }
    out
}

/// mpv's command line for embedding into window `wid` (or its own window).
pub fn mpv_args(endpoint: &Path, wid: Option<u64>, file: &Path) -> Vec<OsString> {
    let mut ipc = OsString::from("--input-ipc-server=");
    ipc.push(endpoint);
    let mut args = vec![ipc];
    if let Some(wid) = wid {
        args.push(format!("--wid={wid}").into());
    }
    for a in [
        // Predictable behaviour regardless of the user's mpv.conf and scripts.
        "--config=no",
        "--load-scripts=no",
        "--osc=no",
        "--osd-level=0",
        "--input-default-bindings=no",
        "--input-vo-keyboard=no",
        "--input-cursor=no",
        "--cursor-autohide=no",
        "--terminal=no",
        "--idle=yes",
        "--force-window=yes",
        "--keep-open=always",
        "--hwdec=auto-safe",
        "--hr-seek=yes",
        "--audio-display=no",
        "--ytdl=no",
        "--title=ReplayRack",
        "--",
    ] {
        args.push(a.into());
    }
    args.push(file.as_os_str().to_owned());
    args
}

fn lock(state: &Mutex<PlayState>) -> MutexGuard<'_, PlayState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// A running embedded mpv. Dropping it asks mpv to quit and kills it if it has
/// not exited within a second (on a background thread).
pub struct Player {
    state: Arc<Mutex<PlayState>>,
    commands: Sender<Cmd>,
    child: Option<Child>,
}

impl Player {
    /// Starts mpv on `file`, playing. `wid` is the window to draw into. Returns
    /// at once; the connection is made in the background.
    pub fn start(
        mpv_path: &str,
        wid: Option<u64>,
        file: &Path,
        ctx: egui::Context,
    ) -> io::Result<Self> {
        let endpoint = crate::mpv::editor_endpoint();
        let mut cmd = Command::new(locate(mpv_path));
        cmd.args(mpv_args(&endpoint, wid, file))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let child = cmd.spawn()?;
        let state = Arc::new(Mutex::new(PlayState::default()));
        let (commands, rx) = crossbeam_channel::unbounded();
        {
            let state = state.clone();
            std::thread::Builder::new()
                .name("editor-mpv".into())
                .spawn(move || connect_and_run(&endpoint, &state, &rx, &ctx))
                .expect("spawn editor mpv thread");
        }
        Ok(Self {
            state,
            commands,
            child: Some(child),
        })
    }

    pub fn state(&self) -> PlayState {
        *lock(&self.state)
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.commands.send(cmd);
    }

    /// Asks mpv to quit and waits up to `timeout` before killing it.
    pub fn shutdown(mut self, timeout: Duration) {
        self.send(Cmd::Quit);
        if let Some(child) = self.child.take() {
            reap(child, timeout);
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.send(Cmd::Quit);
        if let Some(child) = self.child.take() {
            let _ = std::thread::Builder::new()
                .name("editor-mpv-exit".into())
                .spawn(move || reap(child, Duration::from_secs(1)));
        }
    }
}

fn reap(mut child: Child, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn connect_retrying(endpoint: &Path, commands: &Receiver<Cmd>) -> Option<Stream> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    loop {
        if let Ok(s) = connect(endpoint) {
            return Some(s);
        }
        // Closed before mpv was up: nothing to do.
        if Instant::now() > deadline
            || matches!(
                commands.try_recv(),
                Ok(Cmd::Quit) | Err(crossbeam_channel::TryRecvError::Disconnected)
            )
        {
            return None;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Properties the reader observes (ids 1, 2, ...).
const OBSERVED: [&str; 5] = ["time-pos", "pause", "duration", "dwidth", "dheight"];

/// The `observe_property` requests (the id must be a JSON number).
fn observe_lines() -> String {
    OBSERVED
        .iter()
        .enumerate()
        .map(|(i, name)| {
            format!(
                "{{\"command\":[\"observe_property\",{},\"{name}\"],\"request_id\":{}}}\n",
                i + 1,
                100 + i
            )
        })
        .collect()
}

fn connect_and_run(
    endpoint: &Path,
    state: &Arc<Mutex<PlayState>>,
    commands: &Receiver<Cmd>,
    ctx: &egui::Context,
) {
    let gone = |state: &Mutex<PlayState>| {
        lock(state).gone = true;
        ctx.request_repaint();
    };
    let Some(mut events) = connect_retrying(endpoint, commands) else {
        return gone(state);
    };
    let Ok(mut control) = connect(endpoint) else {
        return gone(state);
    };
    #[cfg(unix)]
    {
        let _ = events.set_read_timeout(None);
    }
    let observe = observe_lines();
    if events.write_all(observe.as_bytes()).is_err() {
        return gone(state);
    }
    lock(state).connected = true;
    ctx.request_repaint();

    let reader = {
        let (state, ctx) = (state.clone(), ctx.clone());
        std::thread::Builder::new()
            .name("editor-mpv-events".into())
            .spawn(move || read_events(events, &state, &ctx))
            .expect("spawn editor mpv reader")
    };
    // The control connection needs no events; replies are read and dropped.
    let _ = writeln!(control, "{}", command(1, &["disable_event", "all"]));
    let mut replies = match control.try_clone() {
        Ok(s) => BufReader::new(s),
        Err(_) => return gone(state),
    };
    let mut id = 10;
    while let Ok(first) = commands.recv() {
        let mut queue = vec![first];
        queue.extend(commands.try_iter());
        let mut quit = false;
        for cmd in coalesce(queue) {
            quit |= cmd == Cmd::Quit;
            let lines = cmd.lines(id);
            let n = lines.len() as u64;
            let mut buf = lines.join("\n");
            buf.push('\n');
            if control.write_all(buf.as_bytes()).is_err() {
                quit = true;
                break;
            }
            // Wait for the replies so the next seek is sent only after this one
            // was taken.
            if cmd != Cmd::Quit {
                let mut line = String::new();
                let last = id + n - 1;
                loop {
                    line.clear();
                    match replies.read_line(&mut line) {
                        Ok(0) | Err(_) => {
                            quit = true;
                            break;
                        }
                        Ok(_) => {
                            if json_field(&line, "request_id").and_then(|v| v.parse().ok())
                                == Some(last)
                            {
                                break;
                            }
                        }
                    }
                }
            }
            id += n;
            if quit {
                break;
            }
        }
        if quit {
            break;
        }
    }
    let _ = reader.join();
    gone(state);
}

/// Applies one `property-change` event to `state`. Returns whether it changed
/// and whether the change is playhead movement only.
pub fn apply_event(line: &str, state: &mut PlayState) -> Option<bool> {
    if json_field(line, "event") != Some("property-change") {
        return None;
    }
    let name = json_field(line, "name")?;
    let data = json_field(line, "data");
    let num = || data.and_then(|d| d.parse::<f64>().ok());
    let before = *state;
    let mut movement = false;
    match name {
        "time-pos" => {
            if let Some(t) = num() {
                state.time = t;
                movement = true;
            }
        }
        "pause" => state.paused = data == Some("true"),
        "duration" => state.duration = num().unwrap_or(state.duration),
        _ => return None,
    }
    (*state != before).then_some(movement)
}

fn read_events(stream: Stream, state: &Mutex<PlayState>, ctx: &egui::Context) {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let mut last_wake = Instant::now() - WAKE_INTERVAL;
    let mut size = (0u32, 0u32);
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        // The display size arrives as two properties; combine them here.
        if json_field(&line, "event") == Some("property-change") {
            let dim = json_field(&line, "data").and_then(|d| d.parse::<f64>().ok());
            match (json_field(&line, "name"), dim) {
                (Some("dwidth"), Some(w)) => size.0 = w as u32,
                (Some("dheight"), Some(h)) => size.1 = h as u32,
                _ => {}
            }
        }
        let changed = {
            let mut s = lock(state);
            let r = apply_event(&line, &mut s);
            if size.0 > 0 && size.1 > 0 && s.video != Some(size) {
                s.video = Some(size);
                Some(r.unwrap_or(false))
            } else {
                r
            }
        };
        match changed {
            Some(true) => {
                let since = last_wake.elapsed();
                if since >= WAKE_INTERVAL {
                    last_wake = Instant::now();
                    ctx.request_repaint();
                } else {
                    ctx.request_repaint_after(WAKE_INTERVAL - since);
                }
            }
            Some(false) => {
                last_wake = Instant::now();
                ctx.request_repaint();
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands() {
        let seek = Cmd::Seek {
            t: 12.3456,
            exact: false,
        };
        assert_eq!(
            seek.lines(7),
            [r#"{"command":["seek","12.346","absolute+keyframes"],"request_id":7}"#]
        );
        let exact = Cmd::Seek {
            t: -1.0,
            exact: true,
        };
        assert!(exact.lines(1)[0].contains(r#""0.000","absolute+exact""#));
        assert_eq!(
            Cmd::SetPause(true).lines(2),
            [r#"{"command":["set","pause","yes"],"request_id":2}"#]
        );
        assert_eq!(
            Cmd::Loop(Some((1.0, 2.5))).lines(3),
            [
                r#"{"command":["set","ab-loop-a","1.000"],"request_id":3}"#,
                r#"{"command":["set","ab-loop-b","2.500"],"request_id":4}"#
            ]
        );
        assert_eq!(Cmd::Loop(None).lines(5).len(), 2);
        assert!(Cmd::Frame(false).lines(1)[0].contains("frame-back-step"));
    }

    #[test]
    fn seeks_are_merged() {
        let seek = |t| Cmd::Seek { t, exact: false };
        let merged = coalesce(vec![
            seek(1.0),
            seek(2.0),
            Cmd::SetPause(true),
            seek(3.0),
            Cmd::Seek {
                t: 4.0,
                exact: true,
            },
            Cmd::Loop(None),
            Cmd::Loop(Some((1.0, 2.0))),
        ]);
        assert_eq!(
            merged,
            [
                seek(2.0),
                Cmd::SetPause(true),
                Cmd::Seek {
                    t: 4.0,
                    exact: true
                },
                Cmd::Loop(Some((1.0, 2.0)))
            ]
        );
    }

    #[test]
    fn events() {
        let mut s = PlayState::default();
        let ev = |name: &str, data: &str| {
            format!(r#"{{"event":"property-change","id":1,"name":"{name}","data":{data}}}"#)
        };
        assert_eq!(apply_event(&ev("time-pos", "1.5"), &mut s), Some(true));
        assert_eq!(s.time, 1.5);
        assert_eq!(apply_event(&ev("time-pos", "1.5"), &mut s), None);
        assert_eq!(apply_event(&ev("pause", "true"), &mut s), Some(false));
        assert!(s.paused);
        assert_eq!(apply_event(&ev("duration", "46.2"), &mut s), Some(false));
        assert_eq!(s.duration, 46.2);
        // Unavailable while loading: the old value stays.
        assert_eq!(apply_event(&ev("time-pos", "null"), &mut s), None);
        assert_eq!(apply_event(r#"{"event":"seek"}"#, &mut s), None);
        assert_eq!(apply_event(&ev("volume", "50"), &mut s), None);
    }

    #[test]
    fn observe_ids_are_numbers() {
        let lines = observe_lines();
        assert!(lines.starts_with(
            "{\"command\":[\"observe_property\",1,\"time-pos\"],\"request_id\":100}\n"
        ));
        assert_eq!(lines.lines().count(), OBSERVED.len());
    }
    #[test]
    fn mpv_command_line() {
        let args: Vec<String> = mpv_args(Path::new("pipe"), Some(1234), Path::new("a.mp4"))
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[0], "--input-ipc-server=pipe");
        assert_eq!(args[1], "--wid=1234");
        assert!(args.contains(&"--input-vo-keyboard=no".to_owned()));
        assert_eq!(args[args.len() - 2..], ["--", "a.mp4"]);
        let own = mpv_args(Path::new("pipe"), None, Path::new("a.mp4"));
        assert!(!own.iter().any(|a| a.to_string_lossy().starts_with("--wid")));
    }
}
