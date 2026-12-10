//! The recorder thread on Wayland. The compositor shows nothing about other
//! windows, so the recorder records the screen (or window) the user grants
//! through the ScreenCast portal for as long as it is on, and names the footage
//! after the game it sees running. Frames come as a PipeWire stream, read by
//! GStreamer and piped into ffmpeg, which encodes them into the segment ring
//! with the sound, as on X11. Hotkeys go through the GlobalShortcuts portal
//! where the desktop has it.

use super::buffer::{self, PipeCapture};
use super::save::{wall_us, Ring};
use super::{
    buffer_dir, clear_buffers, codec_for, portal, procs, pw, spawn_capture, Footage, Reporter,
    Request, Shared,
};
use super::{Event, Hotkey, Settings, State};
use crate::editor::cut;
use crossbeam_channel::{Receiver, RecvTimeoutError};
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::blocking::Connection;

/// Capture attempts in a row before giving up until something changes.
const RETRIES: u32 = 3;
const RETRY_AFTER: Duration = Duration::from_secs(5);
const STABLE: Duration = Duration::from_secs(60);
/// A recording with no footage after this long has a screen stream that sends
/// no picture (it sometimes stalls as it starts): it starts again.
/// Well above a slow but healthy start, as each restart asks the portal again.
const STALL: Duration = Duration::from_secs(8);
/// Quiet restarts of a stalled stream in a row. A screen that never changes may
/// send no picture either, so after these it waits without asking again.
const STALL_RESTARTS: u32 = 2;
const TICK: Duration = Duration::from_secs(1);
/// Footage of the screen before any game is seen.
const DESKTOP: &str = "Desktop";

/// One recording: the GStreamer reader piped into ffmpeg.
struct Session {
    reader: Child,
    encoder: Child,
    /// The reader's PipeWire connection; closed with the session.
    _remote: OwnedFd,
    ring: Arc<Ring>,
    started: Instant,
    game: Option<procs::Game>,
}

pub struct Worker {
    settings: Settings,
    root: Option<PathBuf>,
    cache: PathBuf,
    report: Reporter,
    shared: Shared,
    conn: Option<Connection>,
    cast: Option<portal::ScreenCast>,
    shortcuts: Option<portal::Shortcuts>,
    scanner: procs::Scanner,
    session: Option<Session>,
    footage: Footage,
    audio: pw::Audio,
    monitor: Option<pw::Monitor>,
    /// Captures that failed in a row, and when to try again.
    failures: u32,
    retry: Option<Instant>,
    /// Stalled streams restarted in a row (see [`STALL`]).
    stalls: u32,
    codec_warned: bool,
    sessions: u32,
    /// The tools the capture needs are missing (said once).
    tools_missing: bool,
    /// The portal is being asked for a screen (the picker may be up).
    asking: bool,
}

impl Worker {
    pub fn new(
        settings: Settings,
        root: Option<PathBuf>,
        cache: PathBuf,
        report: Reporter,
        shared: Shared,
    ) -> Self {
        Self {
            settings,
            root,
            cache,
            report,
            shared,
            conn: None,
            cast: None,
            shortcuts: None,
            scanner: procs::Scanner::default(),
            session: None,
            footage: Footage::default(),
            audio: pw::Audio::new(),
            monitor: None,
            failures: 0,
            retry: None,
            stalls: 0,
            codec_warned: false,
            sessions: 0,
            tools_missing: false,
            asking: false,
        }
    }

    pub fn run(mut self, commands: &Receiver<Request>, mut woken: UnixStream) {
        clear_buffers(&self.cache);
        self.report.send(Event::State(State::Waiting));
        match Connection::session() {
            Ok(c) => self.conn = Some(c),
            Err(e) => self.report.error(format!(
                "Recording on Wayland needs the session bus (D-Bus) for the desktop portals: {e}"
            )),
        }
        self.monitor = pw::Monitor::start(
            {
                let tx = self.shared.tx.clone();
                move |batch| {
                    let _ = tx.send(Request::Graph(batch));
                }
            },
            self.shared.wake.clone(),
        );
        self.bind_shortcuts();
        self.open_screen();
        self.check();

        let mut tick = Instant::now() + TICK;
        let mut buf = [0u8; 64];
        'run: loop {
            let wait = tick.saturating_duration_since(Instant::now());
            match commands.recv_timeout(wait) {
                Ok(command) => {
                    while woken.read(&mut buf).is_ok_and(|n| n == buf.len()) {}
                    match command {
                        Request::Update(settings, root) => self.update(settings, root),
                        Request::Save => self.save(),
                        Request::Mark => self.mark(),
                        Request::Graph(batch) => {
                            for m in self.audio.apply(&batch) {
                                self.report.error(m);
                            }
                        }
                        Request::Closed => self.closed(),
                        Request::Screen(result) => self.screen(result),
                        Request::Stop => break 'run,
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break 'run,
            }
            if Instant::now() >= tick {
                tick += TICK;
                self.health();
            }
        }

        self.stop_session(false);
        self.footage.finish();
        if let Some(c) = self.cast.take() {
            c.close();
        }
        self.shortcuts = None;
        clear_buffers(&self.cache);
    }

    /// Whether GStreamer and its PipeWire plugin are installed (said once if
    /// not).
    fn tools(&mut self) -> bool {
        let ok = Command::new("gst-inspect-1.0")
            .arg("pipewiresrc")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok && !self.tools_missing {
            self.tools_missing = true;
            self.report.error(
                "Recording on Wayland needs GStreamer's PipeWire plugin: install \
                 gstreamer1.0-tools and gstreamer1.0-pipewire (Debian, Ubuntu) or \
                 gstreamer1-plugins-base-tools and pipewire-gstreamer (Fedora)",
            );
        }
        ok
    }

    /// Asks the portal for the screen to record, remembering the choice. The
    /// picker may stay up for a while, so the asking happens in a thread and
    /// the answer arrives as a request.
    fn open_screen(&mut self) {
        if self.cast.is_some() || self.asking || !self.tools() {
            return;
        }
        let Some(conn) = self.conn.clone() else {
            return;
        };
        let token = portal::token_path(&self.cache);
        let tx = self.shared.tx.clone();
        let wake = self.shared.wake.clone();
        let spawned = std::thread::Builder::new()
            .name("screencast-open".into())
            .spawn(move || {
                let result = portal::ScreenCast::open(&conn, &token);
                let _ = tx.send(Request::Screen(result));
                if let Ok(mut w) = wake.lock() {
                    let _ = std::io::Write::write_all(&mut *w, &[1]);
                }
            });
        self.asking = spawned.is_ok();
    }

    /// The portal answered.
    fn screen(&mut self, result: Result<portal::ScreenCast, String>) {
        self.asking = false;
        match result {
            Ok(cast) => {
                let tx = self.shared.tx.clone();
                let wake = self.shared.wake.clone();
                cast.watch(move || {
                    let _ = tx.send(Request::Closed);
                    if let Ok(mut w) = wake.lock() {
                        let _ = std::io::Write::write_all(&mut *w, &[1]);
                    }
                });
                self.cast = Some(cast);
                self.failures = 0;
                self.retry = None;
                self.check();
            }
            Err(e) => {
                // A refused or cancelled picker: the token, if any, is stale.
                let _ = std::fs::remove_file(portal::token_path(&self.cache));
                self.report.error(format!(
                    "No screen to record: {e}. Turn the recorder off and on to choose again"
                ));
            }
        }
    }

    /// The compositor ended the share (the user stopped it, or the window
    /// closed): ask again.
    fn closed(&mut self) {
        self.stop_session(true);
        self.cast = None;
        self.stalls = 0;
        self.report.send(Event::State(State::Waiting));
        self.open_screen();
        self.check();
    }

    /// Binds the hotkeys through the portal; says why when it cannot.
    fn bind_shortcuts(&mut self) {
        self.shortcuts = None;
        let Some(conn) = &self.conn else {
            return;
        };
        let mut wanted: Vec<(&str, &str, String)> = Vec::new();
        let save = self.settings.hotkey.clone();
        let bookmark = self.settings.bookmark_hotkey.clone();
        for (id, description, text) in [
            (portal::SAVE_ID, "Save a replay", &save),
            (portal::BOOKMARK_ID, "Bookmark the moment", &bookmark),
        ] {
            if text.trim().is_empty() {
                continue;
            }
            let Some(key) = Hotkey::parse(text) else {
                self.report
                    .error(format!("\u{201c}{text}\u{201d} is not a valid hotkey"));
                continue;
            };
            if id == portal::BOOKMARK_ID && Hotkey::parse(&save) == Some(key) {
                self.report.error(format!(
                    "{text} already saves replays; choose another bookmark hotkey"
                ));
                continue;
            }
            if let Some(trigger) = portal::trigger_of(&key) {
                wanted.push((id, description, trigger));
            }
        }
        if wanted.is_empty() {
            return;
        }
        let triggers: Vec<(&str, &str, &str)> = wanted
            .iter()
            .map(|(id, d, t)| (*id, *d, t.as_str()))
            .collect();
        match portal::Shortcuts::bind(conn, &triggers) {
            Ok((shortcuts, bound)) => {
                let tx = self.shared.tx.clone();
                shortcuts.watch(move |id| {
                    let request = match id.as_str() {
                        portal::SAVE_ID => Request::Save,
                        portal::BOOKMARK_ID => Request::Mark,
                        _ => return,
                    };
                    let _ = tx.send(request);
                });
                // The desktop may have bound other keys than asked for.
                for (id, trigger) in wanted.iter().map(|(id, _, t)| (*id, t)) {
                    let got = bound.iter().find(|(b, _)| b == id).map(|(_, d)| d);
                    if let Some(got) =
                        got.filter(|g| !g.is_empty() && !g.eq_ignore_ascii_case(trigger))
                    {
                        let what = if id == portal::SAVE_ID {
                            "Save"
                        } else {
                            "Bookmark"
                        };
                        self.report
                            .error(format!("{what} hotkey: the desktop bound {got}"));
                    }
                }
                self.shortcuts = Some(shortcuts);
            }
            Err(e) => self.report.error(e),
        }
    }

    fn mark(&mut self) {
        let Some(s) = &self.session else {
            self.report.error("Nothing is being recorded");
            return;
        };
        s.ring.mark();
        self.report.send(Event::Marked);
    }

    fn update(&mut self, settings: Settings, root: Option<PathBuf>) {
        self.root = root;
        let old = std::mem::replace(&mut self.settings, settings);
        if old.hotkey != self.settings.hotkey
            || old.bookmark_hotkey != self.settings.bookmark_hotkey
        {
            self.bind_shortcuts();
        }
        if old.codec != self.settings.codec {
            self.codec_warned = false;
        }
        let capture_changed = old.fps != self.settings.fps
            || old.seconds != self.settings.seconds
            || old.game_audio != self.settings.game_audio
            || old.microphone != self.settings.microphone
            || old.separate_microphone != self.settings.separate_microphone
            || old.codec != self.settings.codec
            || old.memory_buffer != self.settings.memory_buffer;
        if capture_changed {
            self.footage.past.clear();
            self.failures = 0;
            self.retry = None;
            self.stalls = 0;
            if let Some(game) = self.session.as_ref().map(|s| s.game.clone()) {
                self.stop_session(false);
                self.start_session(game);
            }
        }
        if old.games != self.settings.games {
            self.scanner.reset();
        }
        if self.cast.is_none() {
            self.open_screen();
        }
        self.check();
    }

    /// Records whatever game is running, or the screen as the desktop; a new
    /// game gets its own footage.
    fn check(&mut self) {
        if self.cast.is_none() {
            return;
        }
        let game = self.scanner.scan(&self.settings.games);
        let current = self
            .session
            .as_ref()
            .map(|s| s.game.as_ref().map(|g| g.pid));
        match (&self.session, &game) {
            // A game started: its own footage.
            (Some(_), Some(g)) if current != Some(Some(g.pid)) => {
                self.stalls = 0;
                self.start_session(game);
            }
            (Some(_), _) => {}
            (None, _) => {
                if self.retry.is_none_or(|r| Instant::now() >= r) && self.failures < RETRIES {
                    self.start_session(game);
                }
            }
        }
    }

    fn start_session(&mut self, game: Option<procs::Game>) {
        if self.session.is_some() {
            // A share serves one reader: a new recording asks the portal
            // again (no picker, the choice is remembered), and starts when it
            // answers.
            self.stop_session(true);
            if let Some(c) = self.cast.take() {
                c.close();
            }
            self.open_screen();
            return;
        }
        let Some(cast) = &self.cast else {
            return;
        };
        let pid = game.as_ref().map_or(0, |g| g.pid);
        self.footage
            .past
            .retain(|r| r.pid == pid || super::game::running(r.pid));
        self.sessions += 1;
        let dir = buffer_dir(&self.cache, &self.settings).join(format!(
            "{}-{}",
            std::process::id(),
            self.sessions
        ));
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.report
                .error(format!("Could not create the replay buffer: {e}"));
            return;
        }
        let desktop_audio = self.settings.game_audio;
        let microphone = self.settings.microphone;
        let mic_track = self.settings.separate_microphone && desktop_audio && microphone;
        let origin_us = wall_us();
        let fps = self.settings.fps.clamp(10, 240);
        let encoder = cut::best_encoder();
        let codec = codec_for(
            &self.settings,
            encoder,
            &mut self.codec_warned,
            &self.report,
        );
        let size = cast.size.unwrap_or((0, 0));
        let name = game.as_ref().map_or(DESKTOP.to_owned(), |g| g.name.clone());
        let ring = Arc::new(Ring {
            dir: dir.clone(),
            pid,
            window: 0,
            game: name.clone(),
            format: (size.0, size.1, fps),
            recording: AtomicBool::new(true),
            cut: AtomicU32::new(0),
            origin_us,
            marks: Mutex::new(Vec::new()),
            mic_track,
            codec,
            // The audio is an ffmpeg input of its own, stamped as it arrives.
            audio_lead_us: 0,
            memory: None,
        });
        let game_device = if desktop_audio {
            self.audio.game_device()
        } else {
            buffer::DEFAULT_MONITOR.into()
        };
        let capture = PipeCapture {
            fps,
            seconds: self.settings.seconds.clamp(10, 3600),
            encoder,
            codec,
            desktop_audio,
            game_device,
            microphone,
            mic_track,
            dir: dir.clone(),
            origin_us,
        };
        // The reader inherits a PipeWire connection from the portal.
        let remote_fd = match cast.remote() {
            Ok(fd) => fd,
            Err(e) => {
                self.report
                    .error(format!("Could not reach the screen's stream: {e}"));
                return;
            }
        };
        let remote = remote_fd.as_raw_fd();
        let node = cast.node;
        let gst_log = std::fs::File::create(dir.join("gst.log")).ok();
        let mut reader = Command::new("gst-launch-1.0");
        reader
            .args(buffer::pipewire_source_args(remote, node, fps))
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(gst_log.map_or_else(Stdio::null, Stdio::from));
        // SAFETY: only async-signal-safe calls, before exec.
        unsafe {
            reader.pre_exec(move || {
                // Keep the connection open across exec.
                libc::fcntl(remote, libc::F_SETFD, 0);
                Ok(())
            });
        }
        let mut reader = match spawn_capture(&mut reader) {
            Ok(c) => c,
            Err(e) => {
                self.report.error(format!("Could not start GStreamer: {e}"));
                return;
            }
        };
        let Some(frames) = reader.stdout.take() else {
            let _ = reader.kill();
            return;
        };
        let log = std::fs::File::create(dir.join("ffmpeg.log")).ok();
        let mut encoder_cmd = Command::new("ffmpeg");
        encoder_cmd
            .args(buffer::pipe_capture_args(&capture))
            .current_dir(&dir)
            .stdin(Stdio::from(frames))
            .stdout(Stdio::null())
            .stderr(log.map_or_else(Stdio::null, Stdio::from));
        let encoder_child = match spawn_capture(&mut encoder_cmd) {
            Ok(c) => c,
            Err(e) => {
                let _ = reader.kill();
                let _ = reader.wait();
                self.report.error(format!("Could not start ffmpeg: {e}"));
                return;
            }
        };
        if desktop_audio || microphone {
            self.audio.start(
                encoder_child.id(),
                game.as_ref().map(|g| pw::GameId {
                    pid: g.pid,
                    file: g.file.clone(),
                }),
                microphone,
            );
        }
        self.report
            .send(Event::State(State::Recording { game: name }));
        self.session = Some(Session {
            reader,
            encoder: encoder_child,
            _remote: remote_fd,
            ring,
            started: Instant::now(),
            game,
        });
    }

    fn stop_session(&mut self, keep: bool) {
        let Some(mut s) = self.session.take() else {
            return;
        };
        let _ = s.reader.kill();
        let _ = s.encoder.kill();
        let _ = s.reader.wait();
        let _ = s.encoder.wait();
        self.audio.stop();
        s.ring.recording.store(false, Ordering::Relaxed);
        if keep && !s.ring.segments().is_empty() {
            self.footage.keep(s.ring, self.settings.seconds);
        }
        self.report.send(Event::State(State::Waiting));
    }

    /// Once a second: a capture that ended, sound sources that went missing,
    /// and the game that is running.
    fn health(&mut self) {
        if let Some(s) = &mut self.session {
            let reader = s.reader.try_wait().ok().flatten();
            let encoder = s.encoder.try_wait().ok().flatten();
            if reader.is_some() || encoder.is_some() {
                let dir = s.ring.dir.clone();
                let lasted = s.started.elapsed();
                let game = s.game.clone();
                // Read before the ring (and its directory) may go.
                let mut detail: Vec<String> = ["gst.log", "ffmpeg.log"]
                    .iter()
                    .filter_map(|f| std::fs::read_to_string(dir.join(f)).ok())
                    .filter_map(|t| {
                        t.lines()
                            .rev()
                            .find(|l| !l.trim().is_empty())
                            .map(str::to_owned)
                    })
                    .collect();
                self.stop_session(true);
                if detail.is_empty() {
                    for (what, status) in [("reader", reader), ("encoder", encoder)] {
                        if let Some(status) = status {
                            detail.push(format!("{what}: {status}"));
                        }
                    }
                }
                let detail = detail.join(" ");
                // A long run that ended (the screen changed mode) starts the
                // count anew.
                self.failures = if lasted < STABLE {
                    self.failures + 1
                } else {
                    1
                };
                self.retry = Some(
                    Instant::now()
                        + if self.failures <= 1 {
                            Duration::ZERO
                        } else {
                            RETRY_AFTER
                        },
                );
                if self.failures == 1 {
                    self.report
                        .error(format!("Recording stopped, trying again. {detail}").trim_end());
                } else if self.failures == RETRIES {
                    self.report.error(format!(
                        "Recording keeps failing, so it has stopped. {detail}"
                    ));
                }
                // The first retry is at once; later ones wait (see `check`).
                if self.failures <= 1 {
                    self.start_session(game);
                }
            } else if !s.ring.segments().is_empty() {
                self.stalls = 0;
            } else if s.started.elapsed() > STALL && self.stalls < STALL_RESTARTS {
                self.stalls += 1;
                let game = s.game.clone();
                self.start_session(game);
            }
        }
        for m in self.audio.tick() {
            self.report.error(m);
        }
        self.check();
    }

    fn save(&mut self) {
        let current = self.session.as_ref().map(|s| &s.ring);
        self.footage.save(
            current,
            self.root.clone(),
            &buffer_dir(&self.cache, &self.settings),
            &self.settings,
            &self.report,
        );
    }
}
