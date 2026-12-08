//! The recorder thread on Linux (X11). It sleeps on the X connection, a wake-up
//! pipe for commands from the UI and a one-second health timer: the window manager
//! reports active window changes as `_NET_ACTIVE_WINDOW` property events (no
//! polling), hotkeys arrive as key events of grabs on the root window, and one
//! capture session per game runs ffmpeg (`x11grab` and PulseAudio inputs) filling
//! the segment ring.
//!
//! Wayland sessions are reported as unsupported: the X server of a Wayland desktop
//! sees neither its windows nor its screen.

mod game;

use super::buffer::{self, X11Capture, X11Source};
use super::save::{self, wall_us, Ring, SaveJob};
use super::{Event, Hotkey, Settings, State};
use crate::editor::cut;
use crossbeam_channel::{unbounded, Receiver, Sender};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt as _, EventMask, GrabMode, Keycode, ModMask, Window,
};
use x11rb::protocol::Event as XEvent;
use x11rb::rust_connection::RustConnection;

enum Request {
    Update(Settings, Option<PathBuf>),
    Save,
    Stop,
}

/// The UI side: commands in, events out.
pub struct Handle {
    tx: Sender<Request>,
    events: Receiver<Event>,
    /// Written to wake the worker.
    wake: Mutex<UnixStream>,
    thread: Option<JoinHandle<()>>,
}

impl Handle {
    pub fn start(
        settings: Settings,
        root: Option<PathBuf>,
        cache: PathBuf,
        ctx: egui::Context,
    ) -> Option<Self> {
        let (tx, rx) = unbounded();
        let (events_tx, events) = unbounded();
        let (wake, woken) = UnixStream::pair().ok()?;
        woken.set_nonblocking(true).ok()?;
        let thread = std::thread::Builder::new()
            .name("recorder".into())
            .spawn(move || {
                let report = Reporter { tx: events_tx, ctx };
                Worker::new(settings, root, cache, report).run(&rx, woken);
            })
            .ok()?;
        Some(Self {
            tx,
            events,
            wake: Mutex::new(wake),
            thread: Some(thread),
        })
    }

    fn send(&self, command: Request) {
        let _ = self.tx.send(command);
        if let Ok(mut wake) = self.wake.lock() {
            let _ = wake.write_all(&[1]);
        }
    }

    pub fn update(&self, settings: Settings, root: Option<PathBuf>) {
        self.send(Request::Update(settings, root));
    }

    pub fn save(&self) {
        self.send(Request::Save);
    }

    pub fn poll(&self) -> Vec<Event> {
        self.events.try_iter().collect()
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.send(Request::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Clone)]
struct Reporter {
    tx: Sender<Event>,
    ctx: egui::Context,
}

impl Reporter {
    fn send(&self, event: Event) {
        let _ = self.tx.send(event);
        self.ctx.request_repaint();
    }

    fn error(&self, text: impl Into<String>) {
        self.send(Event::Error(text.into()));
    }
}

/// Capture attempts of a game before giving up on it until another is played.
const RETRIES: u32 = 3;
const RETRY_AFTER: Duration = Duration::from_secs(5);
/// A capture that ran this long counts as working.
const STABLE: Duration = Duration::from_secs(60);
/// Health ticks (seconds) a fullscreen game must stay out of front before its
/// monitor capture pauses.
const AWAY_TICKS: u32 = 2;
const TICK: Duration = Duration::from_secs(1);

/// The X display to record, or why there is none.
fn x11_display() -> Result<String, String> {
    let display = std::env::var("DISPLAY")
        .ok()
        .filter(|d| !d.trim().is_empty());
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|w| !w.is_empty())
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland");
    match display {
        _ if wayland => Err("Recording needs an X11 session for now; this is a Wayland \
                             session. Log in with your desktop's X11 (Xorg) session to \
                             record. Wayland support is planned."
            .into()),
        Some(d) => Ok(d),
        None => Err(
            "Recording needs an X11 session: no display was found (DISPLAY is not \
                     set)."
                .into(),
        ),
    }
}

/// A game whose capture failed.
struct Failure {
    window: Window,
    /// Failures in a row.
    count: u32,
    retry: Instant,
}

/// One game being recorded.
struct Session {
    game: game::Game,
    source: X11Source,
    /// The monitor the game was on at the start: monitor capture follows the game
    /// when it moves.
    monitor: game::Monitor,
    started: Instant,
    child: Child,
    ring: Arc<Ring>,
}

/// A hotkey grabbed on the root window.
struct Grab {
    keycode: Keycode,
    mods: ModMask,
}

struct Worker {
    settings: Settings,
    root: Option<PathBuf>,
    /// Parent of the session directories.
    cache: PathBuf,
    report: Reporter,
    session: Option<Session>,
    /// Footage of earlier recordings, oldest first: games switched away from, and
    /// the last game after it closed, so that it can still be saved.
    past: Vec<Arc<Ring>>,
    /// A game whose capture failed, retried a few times.
    failed: Option<Failure>,
    /// Seconds in a row the recorded fullscreen game has not been in front.
    away: u32,
    /// Saves in progress, finished before the recorder stops.
    saves: Vec<JoinHandle<()>>,
    hotkey: Option<Grab>,
    bookmark: Option<Grab>,
    /// The chosen codec turned out unsupported, and the user was told.
    codec_warned: bool,
    sessions: u32,
}

/// The X connection and what was learnt about the display.
struct X {
    conn: RustConnection,
    root: Window,
    display: String,
    atoms: game::Atoms,
    /// An EWMH window manager runs: the active window arrives as an event.
    wm: bool,
}

impl Worker {
    fn new(settings: Settings, root: Option<PathBuf>, cache: PathBuf, report: Reporter) -> Self {
        Self {
            settings,
            root,
            cache,
            report,
            session: None,
            past: Vec::new(),
            failed: None,
            away: 0,
            saves: Vec::new(),
            hotkey: None,
            bookmark: None,
            codec_warned: false,
            sessions: 0,
        }
    }

    fn run(mut self, commands: &Receiver<Request>, mut woken: UnixStream) {
        // Rings left behind by a previous run that ended abruptly.
        let _ = std::fs::remove_dir_all(&self.cache);
        let x = match self.connect() {
            Ok(x) => x,
            Err(e) => {
                self.report.error(e);
                self.report.send(Event::State(State::Waiting));
                // Nothing to record: wait to be stopped.
                for command in commands.iter() {
                    if let Request::Stop = command {
                        break;
                    }
                }
                return;
            }
        };
        self.register_hotkey(&x);
        self.register_bookmark(&x);
        self.report.send(Event::State(State::Waiting));
        self.check(&x, game::active_window(&x.conn, x.root, &x.atoms));

        let mut fds = [
            libc::pollfd {
                fd: x.conn.stream().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: woken.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let mut tick = Instant::now() + TICK;
        let mut buf = [0u8; 64];
        'run: loop {
            // Events the connection read while waiting for a reply.
            while let Ok(Some(event)) = x.conn.poll_for_event() {
                self.handle(&x, event);
            }
            let _ = x.conn.flush();
            let wait = tick.saturating_duration_since(Instant::now());
            // SAFETY: `fds` is a valid array of two pollfd structures.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), 2, wait.as_millis() as i32) };
            if n < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                self.report
                    .error("The X connection was lost; recording stopped");
                break;
            }
            if fds[1].revents != 0 {
                while woken.read(&mut buf).is_ok_and(|n| n == buf.len()) {}
                for command in commands.try_iter() {
                    match command {
                        Request::Update(settings, root) => self.update(&x, settings, root),
                        Request::Save => self.save(),
                        Request::Stop => break 'run,
                    }
                }
            }
            if fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                self.report
                    .error("The X connection was lost; recording stopped");
                break;
            }
            if Instant::now() >= tick {
                tick += TICK;
                self.health(&x);
            }
        }

        self.stop_session(false);
        // A replay being saved still reads its footage.
        for t in self.saves.drain(..) {
            let _ = t.join();
        }
        self.past.clear();
        ungrab(&x, self.hotkey.take());
        ungrab(&x, self.bookmark.take());
        let _ = x.conn.flush();
        let _ = std::fs::remove_dir_all(&self.cache);
    }

    /// Connects to the X display and asks for active window changes.
    fn connect(&self) -> Result<X, String> {
        let display = x11_display()?;
        let (conn, screen) = RustConnection::connect(Some(&display))
            .map_err(|e| format!("Could not open the X display {display}: {e}"))?;
        let root = conn.setup().roots[screen].root;
        let atoms = game::Atoms::intern(&conn).ok_or("The X server has no atoms")?;
        let wm = game::has_wm(&conn, root, &atoms);
        if wm {
            let _ = conn.change_window_attributes(
                root,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
            );
        }
        let _ = conn.flush();
        Ok(X {
            conn,
            root,
            display,
            atoms,
            wm,
        })
    }

    fn handle(&mut self, x: &X, event: XEvent) {
        match event {
            XEvent::PropertyNotify(e) if e.atom == x.atoms.net_active_window => {
                self.check(x, game::active_window(&x.conn, x.root, &x.atoms));
            }
            XEvent::KeyPress(e) => {
                let state =
                    ModMask::from(u16::from(e.state) & !u16::from(ModMask::LOCK | ModMask::M2));
                let is = |g: &Option<Grab>| {
                    g.as_ref()
                        .is_some_and(|g| g.keycode == e.detail && g.mods == state)
                };
                if is(&self.bookmark) {
                    self.mark();
                } else if is(&self.hotkey) {
                    self.save();
                }
            }
            _ => {}
        }
    }

    fn register_hotkey(&mut self, x: &X) {
        ungrab(x, self.hotkey.take());
        self.hotkey = self.register(x, &self.settings.hotkey.clone());
    }

    fn register_bookmark(&mut self, x: &X) {
        ungrab(x, self.bookmark.take());
        let text = self.settings.bookmark_hotkey.clone();
        if text.trim().is_empty() {
            return;
        }
        if Hotkey::parse(&text).is_some()
            && Hotkey::parse(&text) == Hotkey::parse(&self.settings.hotkey)
        {
            self.report.error(format!(
                "{text} already saves replays; choose another bookmark hotkey"
            ));
            return;
        }
        self.bookmark = self.register(x, &text);
    }

    /// Grabs `text` on the root window; reports why it cannot be.
    fn register(&self, x: &X, text: &str) -> Option<Grab> {
        let Some(key) = Hotkey::parse(text) else {
            self.report
                .error(format!("\u{201c}{text}\u{201d} is not a valid hotkey"));
            return None;
        };
        let Some(keycode) = keycode_for(&x.conn, key.vk) else {
            self.report.error(format!("{text} is not on this keyboard"));
            return None;
        };
        let mut mods = ModMask::from(0u16);
        for (on, m) in [
            (key.alt, ModMask::M1),
            (key.ctrl, ModMask::CONTROL),
            (key.shift, ModMask::SHIFT),
            (key.win, ModMask::M4),
        ] {
            if on {
                mods |= m;
            }
        }
        // With and without Caps Lock and Num Lock.
        let mut ok = true;
        for extra in lock_variants() {
            let r = x
                .conn
                .grab_key(
                    false,
                    x.root,
                    mods | extra,
                    keycode,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )
                .ok()
                .and_then(|c| c.check().ok());
            ok &= r.is_some();
        }
        if !ok {
            for extra in lock_variants() {
                let _ = x.conn.ungrab_key(keycode, x.root, mods | extra);
            }
            let _ = x.conn.flush();
            self.report.error(format!(
                "{text} is already used by another program. Change the hotkey or free it there."
            ));
            return None;
        }
        let _ = x.conn.flush();
        Some(Grab { keycode, mods })
    }

    /// Marks the moment in the recording, for a chapter in replays saved later.
    fn mark(&mut self) {
        let Some(s) = &self.session else {
            self.report.error("No game is being recorded");
            return;
        };
        s.ring.mark();
        self.report.send(Event::Marked);
    }

    fn update(&mut self, x: &X, settings: Settings, root: Option<PathBuf>) {
        self.root = root;
        let old = std::mem::replace(&mut self.settings, settings);
        if old.hotkey != self.settings.hotkey
            || old.bookmark_hotkey != self.settings.bookmark_hotkey
        {
            // The bookmark key steps aside first, so a save hotkey moved onto it
            // registers.
            ungrab(x, self.bookmark.take());
            if old.hotkey != self.settings.hotkey {
                self.register_hotkey(x);
            }
            self.register_bookmark(x);
        }
        if old.codec != self.settings.codec {
            self.codec_warned = false;
        }
        let capture_changed = old.fps != self.settings.fps
            || old.seconds != self.settings.seconds
            || old.game_audio != self.settings.game_audio
            || old.microphone != self.settings.microphone
            || old.separate_microphone != self.settings.separate_microphone
            || old.codec != self.settings.codec;
        if capture_changed {
            // Footage in the old format cannot join the new.
            self.past.clear();
            if let Some(game) = self.session.as_ref().map(|s| s.game.clone()) {
                self.stop_session(false);
                self.start_session(x, game);
            }
        }
        if old.games != self.settings.games {
            self.failed = None;
            self.check(x, game::active_window(&x.conn, x.root, &x.atoms));
        }
    }

    /// Starts recording `window` if it is a game not recorded yet. A window that
    /// is not a game leaves the current recording running: the player may have
    /// switched away briefly.
    fn check(&mut self, x: &X, window: Option<Window>) {
        let Some(window) = window else {
            return;
        };
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.game.window == window)
        {
            return;
        }
        let Some(game) = game::detect(
            &x.conn,
            x.root,
            &x.atoms,
            window,
            std::process::id(),
            &self.settings.games,
        ) else {
            return;
        };
        match &self.failed {
            Some(f) if f.window == game.window => {
                if f.count >= RETRIES || Instant::now() < f.retry {
                    return;
                }
            }
            _ => self.failed = None,
        }
        self.start_session(x, game);
    }

    fn start_session(&mut self, x: &X, game: game::Game) {
        self.stop_session(true);
        // A closed game's footage is kept only until another game is recorded.
        self.past
            .retain(|r| r.pid == game.pid || game::running(r.pid));
        self.sessions += 1;
        let dir = self
            .cache
            .join(format!("{}-{}", std::process::id(), self.sessions));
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
        // A fullscreen game is recorded from its monitor's area, a game in a
        // window from the window.
        let monitor = game::monitor_of(&x.conn, x.root, game.window).unwrap_or_default();
        let (source, size) = if game.fullscreen && monitor.w > 0 {
            (
                X11Source::Screen {
                    x: monitor.x,
                    y: monitor.y,
                    w: monitor.w,
                    h: monitor.h,
                },
                (monitor.w as i32, monitor.h as i32),
            )
        } else {
            (X11Source::Window(game.window), game.size)
        };
        self.away = 0;
        let encoder = cut::best_encoder();
        let codec = self.codec_for(encoder);
        let ring = Arc::new(Ring {
            dir: dir.clone(),
            pid: game.pid,
            window: game.window as isize,
            game: game.name.clone(),
            format: (size.0, size.1, fps),
            recording: AtomicBool::new(true),
            cut: AtomicU32::new(0),
            origin_us,
            marks: Mutex::new(Vec::new()),
            mic_track,
            codec,
        });
        let capture = X11Capture {
            display: x.display.clone(),
            source,
            fps,
            seconds: self.settings.seconds.clamp(10, 3600),
            encoder,
            codec,
            desktop_audio,
            microphone,
            mic_track,
            dir: dir.clone(),
            origin_us,
        };
        let log = std::fs::File::create(dir.join("ffmpeg.log")).ok();
        let mut cmd = Command::new("ffmpeg");
        cmd.args(buffer::x11_capture_args(&capture))
            .current_dir(&dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log.map_or_else(Stdio::null, Stdio::from));
        let parent = std::process::id();
        // SAFETY: only async-signal-safe calls, before exec.
        unsafe {
            cmd.pre_exec(move || {
                // The game keeps priority for the CPU.
                libc::setpriority(libc::PRIO_PROCESS, 0, 10);
                // Dies with ReplayRack, however it ends.
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                if libc::getppid() != parent as libc::pid_t {
                    libc::_exit(1);
                }
                Ok(())
            });
        }
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.report.error(format!("Could not start ffmpeg: {e}"));
                return;
            }
        };
        self.report.send(Event::State(State::Recording {
            game: game.name.clone(),
        }));
        self.session = Some(Session {
            game,
            source,
            monitor,
            started: Instant::now(),
            child,
            ring,
        });
    }

    /// The codec to record with `encoder`: the chosen one if the GPU can encode
    /// it, H.264 otherwise (said once).
    fn codec_for(&mut self, encoder: cut::Encoder) -> buffer::Codec {
        let wanted = self.settings.codec;
        if wanted == buffer::Codec::H264 || cut::can_encode(wanted, encoder) {
            return wanted;
        }
        if !self.codec_warned {
            self.codec_warned = true;
            self.report.error(format!(
                "This GPU cannot record {}; recording H.264",
                wanted.label()
            ));
        }
        buffer::Codec::H264
    }

    /// Stops the recording. With `keep`, its footage stays available to saves.
    fn stop_session(&mut self, keep: bool) {
        let Some(mut s) = self.session.take() else {
            return;
        };
        let _ = s.child.kill();
        let _ = s.child.wait();
        s.ring.recording.store(false, Ordering::Relaxed);
        if keep && !s.ring.segments().is_empty() {
            self.past.push(s.ring);
            self.prune();
        }
        self.report.send(Event::State(State::Waiting));
    }

    /// The rings a save of `pid`'s game would use, oldest first.
    fn footage(&self, pid: u32) -> Vec<Arc<Ring>> {
        let mut rings: Vec<&Arc<Ring>> = self.past.iter().filter(|r| r.pid == pid).collect();
        if let Some(s) = self.session.as_ref().filter(|s| s.game.pid == pid) {
            rings.push(&s.ring);
        }
        save::footage(rings, self.settings.seconds)
    }

    /// Drops kept footage that no save can use any more.
    fn prune(&mut self) {
        let mut keep: Vec<Arc<Ring>> = Vec::new();
        let mut pids: Vec<u32> = self.past.iter().map(|r| r.pid).collect();
        pids.dedup();
        for pid in pids {
            for ring in self.footage(pid) {
                if !keep.iter().any(|k| Arc::ptr_eq(k, &ring)) {
                    keep.push(ring);
                }
            }
        }
        self.past.retain(|r| keep.iter().any(|k| Arc::ptr_eq(k, r)));
    }

    /// Once a second: notices a capture that ended, a closed game and a changed
    /// resolution, and looks at the active window (the only way to notice a game
    /// without a window manager).
    fn health(&mut self, x: &X) {
        if let Some(s) = &mut self.session {
            let window = s.game.window;
            if let Ok(Some(_)) = s.child.try_wait() {
                let log =
                    std::fs::read_to_string(s.ring.dir.join("ffmpeg.log")).unwrap_or_default();
                let closed = !game::exists(&x.conn, window);
                let lasted = s.started.elapsed();
                let monitor = matches!(s.source, X11Source::Screen { .. });
                let produced = !s.ring.segments().is_empty();
                self.stop_session(true);
                if !closed && monitor && produced {
                    // Monitor capture ends when the screen changes mode (a game
                    // switching between fullscreen and the desktop). It had
                    // recorded, so this is passing: restart at once, quietly and
                    // without counting it as a failure.
                    self.failed = None;
                } else if !closed {
                    // A capture that ran for a while failed for a passing reason
                    // (a display mode change): start counting anew.
                    let count = match &self.failed {
                        Some(f) if f.window == window && lasted < STABLE => f.count + 1,
                        _ => 1,
                    };
                    self.failed = Some(Failure {
                        window,
                        count,
                        // The first retry is at once: most failures pass.
                        retry: Instant::now()
                            + if count <= 1 {
                                Duration::ZERO
                            } else {
                                RETRY_AFTER
                            },
                    });
                    let detail = log
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("");
                    if count == 1 {
                        self.report
                            .error(format!("Recording stopped, trying again. {detail}").trim_end());
                    } else if count == RETRIES {
                        self.report.error(format!(
                            "Recording this game keeps failing, so it has stopped. {detail}"
                        ));
                    }
                }
            } else if !game::exists(&x.conn, window) {
                self.stop_session(true);
            } else {
                // Monitor capture records whatever is on screen, so it pauses
                // while the game is not in front. Two ticks in a row, so that an
                // overlay or notification taking focus briefly does not count.
                let monitor = matches!(s.source, X11Source::Screen { .. });
                let front = game::active_window(&x.conn, x.root, &x.atoms);
                let away = monitor
                    && front != Some(window)
                    && front.is_none_or(|f| game::window_pid(&x.conn, &x.atoms, f) != s.game.pid);
                self.away = if away { self.away + 1 } else { 0 };
                if self.away >= AWAY_TICKS {
                    // The last seconds may show what replaced the game: leave
                    // them out of replays.
                    s.ring.cut.store(AWAY_TICKS + 1, Ordering::Relaxed);
                    self.stop_session(true);
                } else if monitor
                    && game::monitor_of(&x.conn, x.root, window).is_some_and(|m| m != s.monitor)
                {
                    // The game moved to another monitor: follow it.
                    let game = s.game.clone();
                    self.start_session(x, game);
                } else if let Some(size) = game::client_size(&x.conn, window) {
                    if size != s.game.size && size.0 > 0 && size.1 > 0 {
                        // The game changed resolution: segments of different
                        // sizes cannot be joined, so the ring starts over.
                        let mut game = s.game.clone();
                        game.size = size;
                        self.start_session(x, game);
                    }
                }
            }
        }
        // With a window manager, a change arrived as an event already; without
        // one, this is how a game is noticed.
        if !x.wm || self.session.is_none() {
            self.check(x, game::active_window(&x.conn, x.root, &x.atoms));
        }
    }

    /// Saves the game being recorded, or the last one if none is (it just closed
    /// or crashed).
    fn save(&mut self) {
        let Some(root) = self.root.clone() else {
            self.report
                .error("Choose a library folder to save replays into");
            return;
        };
        let pid = match (&self.session, self.past.last()) {
            (Some(s), _) => s.game.pid,
            (None, Some(r)) => r.pid,
            (None, None) => {
                self.report.error("No game has been recorded yet");
                return;
            }
        };
        let job = SaveJob {
            rings: self.footage(pid),
            cache: self.cache.clone(),
            seconds: self.settings.seconds,
            root,
            sound: self.settings.save_sound,
        };
        let report = self.report.clone();
        self.saves.retain(|t| !t.is_finished());
        if let Ok(t) = std::thread::Builder::new()
            .name("replay-save".into())
            .spawn(move || match job.run() {
                Ok(path) => {
                    if job.sound {
                        play_sound();
                    }
                    report.send(Event::Saved(path));
                }
                Err(e) => report.error(e),
            })
        {
            self.saves.push(t);
        }
    }
}

/// The desktop's "complete" sound, if the sound theme has one.
fn play_sound() {
    const FILES: [&str; 2] = [
        "/usr/share/sounds/freedesktop/stereo/complete.oga",
        "/usr/share/sounds/freedesktop/stereo/bell.oga",
    ];
    if let Some(file) = FILES.iter().find(|f| std::path::Path::new(f).exists()) {
        let _ = Command::new("paplay")
            .arg(file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|mut c| {
                std::thread::spawn(move || {
                    let _ = c.wait();
                });
            });
    }
}

/// Lets go of a hotkey grab.
fn ungrab(x: &X, grab: Option<Grab>) {
    if let Some(g) = grab {
        for extra in lock_variants() {
            let _ = x.conn.ungrab_key(g.keycode, x.root, g.mods | extra);
        }
    }
}

/// Caps Lock and Num Lock on or off: a grab per combination.
fn lock_variants() -> [ModMask; 4] {
    [
        ModMask::from(0u16),
        ModMask::LOCK,
        ModMask::M2,
        ModMask::LOCK | ModMask::M2,
    ]
}

/// The X keysym of a Windows virtual-key code of [`Hotkey`]: letters, digits and
/// function keys.
fn keysym_for(vk: u32) -> Option<u32> {
    match vk {
        0x30..=0x39 => Some(vk),
        0x41..=0x5A => Some(vk + 0x20),
        0x70..=0x87 => Some(0xffbe + (vk - 0x70)),
        _ => None,
    }
}

/// The first keycode producing the key's keysym.
fn keycode_for(conn: &RustConnection, vk: u32) -> Option<Keycode> {
    let keysym = keysym_for(vk)?;
    let setup = conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let mapping = conn
        .get_keyboard_mapping(min, max - min + 1)
        .ok()?
        .reply()
        .ok()?;
    let per = usize::from(mapping.keysyms_per_keycode);
    mapping
        .keysyms
        .chunks(per.max(1))
        .position(|syms| syms.iter().take(2).any(|&s| s == keysym))
        .map(|i| min + i as Keycode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keysyms() {
        assert_eq!(keysym_for(u32::from(b'R')), Some(u32::from(b'r')));
        assert_eq!(keysym_for(u32::from(b'7')), Some(u32::from(b'7')));
        assert_eq!(keysym_for(0x79), Some(0xffc7)); // F10
        assert_eq!(keysym_for(0x70), Some(0xffbe)); // F1
        assert_eq!(keysym_for(0x20), None);
    }

    #[test]
    fn session_kinds() {
        // Decided from the environment of this process; both outcomes are valid
        // here, only a panic is not.
        let _ = x11_display();
    }
}
