//! The recorder thread. It sleeps in a Win32 message loop that receives the hotkey,
//! foreground window changes (an event hook, no polling), commands from the UI and
//! a one-second health timer, and runs one capture session per game: an ffmpeg
//! process filling the segment ring, and audio threads feeding its stdin.

mod audio;
mod game;

use super::buffer::{self, Capture, Segment, Stamp, CHANNELS, SAMPLE_RATE};
use super::mix::{self, Mixer, Shared};
use super::{Event, Hotkey, Settings, State};
use crate::editor::cut;
use crossbeam_channel::{bounded, unbounded, Receiver, Sender};
use std::io::Write;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MOD_WIN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetMessageW, IsWindow, KillTimer, PeekMessageW, PostThreadMessageW,
    SetTimer, EVENT_SYSTEM_FOREGROUND, MB_OK, MSG, OBJID_WINDOW, PM_NOREMOVE,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_HOTKEY, WM_TIMER, WM_USER,
};

const WM_COMMANDS: u32 = WM_APP + 1;
const WM_FOREGROUND: u32 = WM_APP + 2;
const HOTKEY_ID: i32 = 1;
const BOOKMARK_ID: i32 = 2;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;

enum Request {
    Update(Settings, Option<PathBuf>),
    Save,
    Stop,
}

/// The UI side: commands in, events out.
pub struct Handle {
    tx: Sender<Request>,
    events: Receiver<Event>,
    thread_id: u32,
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
        let (id_tx, id_rx) = bounded(1);
        let thread = std::thread::Builder::new()
            .name("recorder".into())
            .spawn(move || {
                // Create this thread's message queue before its id is handed out, so
                // no posted message is lost.
                let mut msg = MSG::default();
                // SAFETY: `msg` is a valid out pointer.
                unsafe {
                    let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
                    let _ = id_tx.send(GetCurrentThreadId());
                }
                let report = Reporter { tx: events_tx, ctx };
                Worker::new(settings, root, cache, report).run(&rx);
            })
            .ok()?;
        let thread_id = id_rx.recv().ok()?;
        Some(Self {
            tx,
            events,
            thread_id,
            thread: Some(thread),
        })
    }

    fn send(&self, command: Request) {
        let _ = self.tx.send(command);
        // SAFETY: posting to a thread id has no memory-safety preconditions.
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_COMMANDS, WPARAM(0), LPARAM(0)) };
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

/// One recording's segment ring on disk. The directory is removed when the last
/// user lets go of it: the session, the footage kept after switching games, or a
/// save in progress.
struct Ring {
    dir: PathBuf,
    /// Footage of the same process joins up across recordings.
    pid: u32,
    hwnd: isize,
    game: String,
    /// Width, height and frame rate: rings join without re-encoding only if equal.
    format: (i32, i32, u32),
    /// Whether ffmpeg is still writing it.
    recording: AtomicBool,
    /// Newest segments left out of replays: the seconds before a monitor capture
    /// paused, when something other than the game was on screen.
    cut: AtomicU32,
    /// Wall time of stream time zero, in microseconds.
    origin_us: u64,
    /// Bookmarks, in stream seconds.
    marks: Mutex<Vec<f64>>,
    /// The microphone is on its own audio track.
    mic_track: bool,
    codec: buffer::Codec,
}

impl Ring {
    fn segments(&self) -> Vec<Segment> {
        let mut list = std::fs::read_to_string(self.dir.join(buffer::LIST))
            .map(|t| buffer::parse_list(&t))
            .unwrap_or_default();
        let cut = self.cut.load(Ordering::Relaxed) as usize;
        list.truncate(list.len().saturating_sub(cut));
        list
    }

    /// Whether the game may still be played: its process runs (or, if that cannot
    /// be asked, its window exists).
    fn alive(&self) -> bool {
        // SAFETY: plain query on a window handle.
        game::running(self.pid)
            .unwrap_or_else(|| unsafe { IsWindow(Some(HWND(self.hwnd as *mut _))) }.as_bool())
    }
}

impl Drop for Ring {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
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

/// A game whose capture failed.
struct Failure {
    hwnd: isize,
    /// Failures in a row.
    count: u32,
    retry: Instant,
}

/// One game being recorded.
struct Session {
    game: game::Game,
    source: buffer::Source,
    /// The monitor the game was on at the start (a handle value): monitor capture
    /// follows the game when it moves.
    monitor: isize,
    started: Instant,
    child: Child,
    ring: Arc<Ring>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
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
    /// Fullscreen games Desktop Duplication cannot read (exclusive fullscreen):
    /// recorded through window capture instead.
    window_only: std::collections::HashSet<isize>,
    /// Seconds in a row the recorded fullscreen game has not been in front.
    away: u32,
    /// Saves in progress, finished before the recorder stops.
    saves: Vec<JoinHandle<()>>,
    hotkey: Option<Hotkey>,
    bookmark: Option<Hotkey>,
    /// The chosen codec turned out unsupported, and the user was told.
    codec_warned: bool,
    /// Kills ffmpeg if ReplayRack exits without stopping it.
    job: Option<HANDLE>,
    sessions: u32,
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
            window_only: std::collections::HashSet::new(),
            away: 0,
            saves: Vec::new(),
            hotkey: None,
            bookmark: None,
            codec_warned: false,
            job: kill_on_close_job(),
            sessions: 0,
        }
    }

    fn run(mut self, commands: &Receiver<Request>) {
        // Rings left behind by a previous run that ended abruptly.
        let _ = std::fs::remove_dir_all(&self.cache);
        self.register_hotkey();
        self.register_bookmark();
        // SAFETY: the hook and timer belong to this thread and are removed below.
        let (hook, timer) = unsafe {
            (
                SetWinEventHook(
                    EVENT_SYSTEM_FOREGROUND,
                    EVENT_SYSTEM_FOREGROUND,
                    None,
                    Some(on_foreground),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                ),
                SetTimer(None, 0, 1000, None),
            )
        };
        self.report.send(Event::State(State::Waiting));
        // SAFETY: no preconditions.
        self.check(unsafe { GetForegroundWindow() });

        let mut msg = MSG::default();
        // SAFETY: `msg` is a valid out pointer; GetMessageW returns 0 on WM_QUIT
        // and -1 on error.
        'messages: while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
            match msg.message {
                WM_HOTKEY if msg.wParam.0 as i32 == BOOKMARK_ID => self.mark(),
                WM_HOTKEY => self.save(),
                WM_FOREGROUND => self.check(HWND(msg.wParam.0 as *mut _)),
                WM_TIMER => self.health(),
                WM_COMMANDS => {
                    for command in commands.try_iter() {
                        match command {
                            Request::Update(settings, root) => self.update(settings, root),
                            Request::Save => self.save(),
                            Request::Stop => break 'messages,
                        }
                    }
                }
                _ => {}
            }
        }

        self.stop_session(false);
        // A replay being saved still reads its footage.
        for t in self.saves.drain(..) {
            let _ = t.join();
        }
        self.past.clear();
        // SAFETY: undoing the registrations made above on this thread.
        unsafe {
            let _ = UnhookWinEvent(hook);
            let _ = KillTimer(None, timer);
            if self.hotkey.is_some() {
                let _ = UnregisterHotKey(None, HOTKEY_ID);
            }
            if self.bookmark.is_some() {
                let _ = UnregisterHotKey(None, BOOKMARK_ID);
            }
            if let Some(job) = self.job {
                let _ = CloseHandle(job);
            }
        }
        let _ = std::fs::remove_dir_all(&self.cache);
    }

    fn register_hotkey(&mut self) {
        if self.hotkey.take().is_some() {
            // SAFETY: unregistering this thread's hotkey.
            let _ = unsafe { UnregisterHotKey(None, HOTKEY_ID) };
        }
        self.hotkey = self.register(HOTKEY_ID, &self.settings.hotkey.clone());
    }

    fn register_bookmark(&mut self) {
        if self.bookmark.take().is_some() {
            // SAFETY: unregistering this thread's hotkey.
            let _ = unsafe { UnregisterHotKey(None, BOOKMARK_ID) };
        }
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
        self.bookmark = self.register(BOOKMARK_ID, &text);
    }

    /// Registers `text` as this thread's hotkey `id`; reports why it cannot be.
    fn register(&self, id: i32, text: &str) -> Option<Hotkey> {
        let Some(key) = Hotkey::parse(text) else {
            self.report
                .error(format!("\u{201c}{text}\u{201d} is not a valid hotkey"));
            return None;
        };
        let mut mods = MOD_NOREPEAT;
        for (on, m) in [
            (key.alt, MOD_ALT),
            (key.ctrl, MOD_CONTROL),
            (key.shift, MOD_SHIFT),
            (key.win, MOD_WIN),
        ] {
            if on {
                mods |= m;
            }
        }
        // SAFETY: a thread hotkey; WM_HOTKEY arrives in this thread's queue.
        match unsafe { RegisterHotKey(None, id, HOT_KEY_MODIFIERS(mods.0), key.vk) } {
            Ok(()) => Some(key),
            Err(_) => {
                self.report.error(format!(
                    "{text} is already used by another program (such as NVIDIA's Instant Replay). \
                     Change the hotkey or free it there."
                ));
                None
            }
        }
    }

    /// Marks the moment in the recording, for a chapter in replays saved later.
    fn mark(&mut self) {
        let Some(s) = &self.session else {
            self.report.error("No game is being recorded");
            return;
        };
        let at = wall_us().saturating_sub(s.ring.origin_us) as f64 / 1e6;
        if let Ok(mut marks) = s.ring.marks.lock() {
            marks.push(at);
        }
        self.report.send(Event::Marked);
    }

    fn update(&mut self, settings: Settings, root: Option<PathBuf>) {
        self.root = root;
        let old = std::mem::replace(&mut self.settings, settings);
        if old.hotkey != self.settings.hotkey
            || old.bookmark_hotkey != self.settings.bookmark_hotkey
        {
            // The bookmark key steps aside first, so a save hotkey moved onto it
            // registers.
            if self.bookmark.take().is_some() {
                // SAFETY: unregistering this thread's hotkey.
                let _ = unsafe { UnregisterHotKey(None, BOOKMARK_ID) };
            }
            if old.hotkey != self.settings.hotkey {
                self.register_hotkey();
            }
            self.register_bookmark();
        }
        if old.codec != self.settings.codec {
            self.codec_warned = false;
        }
        let capture_changed = old.fps != self.settings.fps
            || old.seconds != self.settings.seconds
            || old.game_audio != self.settings.game_audio
            || old.microphone != self.settings.microphone
            || old.separate_microphone != self.settings.separate_microphone
            || old.full_volume != self.settings.full_volume
            || old.codec != self.settings.codec;
        if capture_changed {
            // Footage in the old format cannot join the new.
            self.past.clear();
            if let Some(game) = self.session.as_ref().map(|s| s.game.clone()) {
                self.stop_session(false);
                self.start_session(game);
            }
        }
        if old.games != self.settings.games {
            self.failed = None;
            // SAFETY: no preconditions.
            self.check(unsafe { GetForegroundWindow() });
        }
    }

    /// Starts recording `hwnd` if it is a game not recorded yet. A window that is
    /// not a game leaves the current recording running: the player may have
    /// switched away briefly.
    fn check(&mut self, hwnd: HWND) {
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.game.hwnd == hwnd.0 as isize)
        {
            return;
        }
        let Some(game) = game::detect(hwnd, std::process::id(), &self.settings.games) else {
            return;
        };
        match &self.failed {
            Some(f) if f.hwnd == game.hwnd => {
                if f.count >= RETRIES || Instant::now() < f.retry {
                    return;
                }
            }
            _ => self.failed = None,
        }
        self.start_session(game);
    }

    fn start_session(&mut self, game: game::Game) {
        self.stop_session(true);
        // A closed game's footage is kept only until another game is recorded.
        self.past.retain(|r| r.pid == game.pid || r.alive());
        self.sessions += 1;
        let dir = self
            .cache
            .join(format!("{}-{}", std::process::id(), self.sessions));
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.report
                .error(format!("Could not create the replay buffer: {e}"));
            return;
        }
        let audio = self.settings.game_audio || self.settings.microphone;
        let mic_track = self.settings.separate_microphone
            && self.settings.game_audio
            && self.settings.microphone;
        // Stream time zero on both clocks: wall time for ffmpeg's frame stamps,
        // the performance counter for the audio packets.
        let (origin_us, origin_ticks) = (wall_us(), ticks_now());
        let fps = self.settings.fps.clamp(10, 240);
        // A fullscreen game is recorded from its monitor, which leaves the game's
        // own path to the display alone (see `buffer::Source`).
        let output = (game.fullscreen && !self.window_only.contains(&game.hwnd))
            .then(|| game::monitor_output(game.hwnd))
            .flatten();
        let (monitor, monitor_size) = game::monitor_of(game.hwnd);
        let (source, size) = match output {
            Some((adapter, output)) => (buffer::Source::Monitor { adapter, output }, monitor_size),
            None => (buffer::Source::Window(game.hwnd as u64), game.size),
        };
        self.away = 0;
        let encoder = cut::best_encoder();
        let codec = self.codec_for(encoder);
        let ring = Arc::new(Ring {
            dir: dir.clone(),
            pid: game.pid,
            hwnd: game.hwnd,
            game: game.name.clone(),
            // The size of the frames: the monitor's for monitor capture.
            format: (size.0, size.1, fps),
            recording: AtomicBool::new(true),
            cut: AtomicU32::new(0),
            origin_us,
            marks: Mutex::new(Vec::new()),
            mic_track,
            codec,
        });
        let capture = Capture {
            origin_us,
            source,
            fps,
            seconds: self.settings.seconds.clamp(10, 3600),
            encoder,
            codec,
            audio,
            mic_track,
            dir: dir.clone(),
        };
        let log = std::fs::File::create(dir.join("ffmpeg.log")).ok();
        let mut cmd = Command::new("ffmpeg");
        cmd.args(buffer::capture_args(&capture))
            .current_dir(&dir)
            .stdin(if audio { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::null())
            .stderr(log.map_or_else(Stdio::null, Stdio::from))
            // The game keeps priority for the CPU; encoding runs on the GPU.
            .creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                self.report.error(format!("Could not start ffmpeg: {e}"));
                return;
            }
        };
        if let Some(job) = self.job {
            // SAFETY: both handles are valid; the child handle lives in `child`.
            let _ = unsafe { AssignProcessToJobObject(job, HANDLE(child.as_raw_handle())) };
        }

        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        if let Some(stdin) = child.stdin.take() {
            let mut sources = Vec::new();
            let wanted = [
                (
                    self.settings.game_audio,
                    audio::Source::Process {
                        pid: game.pid,
                        full_volume: self.settings.full_volume,
                    },
                ),
                (self.settings.microphone, audio::Source::Microphone),
            ];
            for (on, source) in wanted {
                if on {
                    let shared: Shared = Arc::new(Mutex::new(Default::default()));
                    let report = self.report.clone();
                    threads.push(audio::spawn(
                        source,
                        shared.clone(),
                        stop.clone(),
                        move |e| report.error(e),
                    ));
                    sources.push(shared);
                }
            }
            threads.push(spawn_writer(
                stdin,
                sources,
                mic_track,
                stop.clone(),
                origin_ticks,
            ));
        }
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
            stop,
            threads,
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
        s.stop.store(true, Ordering::Relaxed);
        // Killing ffmpeg also ends a writer blocked on its stdin.
        let _ = s.child.kill();
        let _ = s.child.wait();
        s.ring.recording.store(false, Ordering::Relaxed);
        for t in s.threads {
            let _ = t.join();
        }
        if keep && !s.ring.segments().is_empty() {
            self.past.push(s.ring);
            self.prune();
        }
        self.report.send(Event::State(State::Waiting));
    }

    /// The rings a save of `pid`'s game would use, oldest first: the newest ones
    /// in the same format that together cover the replay length.
    fn footage(&self, pid: u32) -> Vec<Arc<Ring>> {
        let mut rings: Vec<&Arc<Ring>> = self.past.iter().filter(|r| r.pid == pid).collect();
        if let Some(s) = self.session.as_ref().filter(|s| s.game.pid == pid) {
            rings.push(&s.ring);
        }
        let Some(format) = rings.last().map(|r| r.format) else {
            return Vec::new();
        };
        let mut picked = Vec::new();
        let mut left = f64::from(self.settings.seconds);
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
    /// resolution, and picks up a game the foreground hook missed (such as one
    /// that was still being restored from the taskbar when it came to the front).
    fn health(&mut self) {
        // Windows that closed take their fallback with them (handles are reused).
        // SAFETY: plain query on window handles.
        self.window_only
            .retain(|&h| unsafe { IsWindow(Some(HWND(h as *mut _))) }.as_bool());
        if let Some(s) = &mut self.session {
            let hwnd = s.game.hwnd;
            if let Ok(Some(_)) = s.child.try_wait() {
                let log =
                    std::fs::read_to_string(s.ring.dir.join("ffmpeg.log")).unwrap_or_default();
                // SAFETY: plain query on a window handle.
                let closed = !unsafe { IsWindow(Some(HWND(hwnd as *mut _))) }.as_bool();
                let lasted = s.started.elapsed();
                let monitor = matches!(s.source, buffer::Source::Monitor { .. });
                let produced = !s.ring.segments().is_empty();
                self.stop_session(true);
                if !closed && monitor && produced {
                    // Desktop Duplication loses the screen whenever the display
                    // mode changes (alt-tab in and out of fullscreen). It had
                    // recorded, so this is passing: restart at once, quietly and
                    // without counting it as a failure.
                    self.failed = None;
                } else if !closed {
                    // A capture that ran for a while failed for a passing reason
                    // (a display mode change, a driver reset): start counting anew.
                    let count = match &self.failed {
                        Some(f) if f.hwnd == hwnd && lasted < STABLE => f.count + 1,
                        _ => 1,
                    };
                    // Monitor capture failing again without a single frame: the
                    // game is in exclusive fullscreen, which Desktop Duplication
                    // cannot read. (A mode change after recording is passing.)
                    let fallback = monitor && !produced && count >= 2;
                    if fallback {
                        self.window_only.insert(hwnd);
                    }
                    let count = if fallback { 0 } else { count };
                    self.failed = Some(Failure {
                        hwnd,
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
            } else if !unsafe { IsWindow(Some(HWND(hwnd as *mut _))) }.as_bool() {
                // SAFETY: as above.
                self.stop_session(true);
            } else {
                // Monitor capture records whatever is on screen, so it pauses
                // while the game is not in front. Two ticks in a row, so that an
                // overlay or notification taking focus briefly does not count.
                let monitor = matches!(s.source, buffer::Source::Monitor { .. });
                // SAFETY: no preconditions.
                let front = unsafe { GetForegroundWindow() };
                let away =
                    monitor && front.0 as isize != hwnd && game::window_pid(front) != s.game.pid;
                self.away = if away { self.away + 1 } else { 0 };
                if self.away >= AWAY_TICKS {
                    // The last seconds may show what replaced the game: leave
                    // them out of replays.
                    s.ring.cut.store(AWAY_TICKS + 1, Ordering::Relaxed);
                    self.stop_session(true);
                } else if monitor && game::monitor_of(hwnd).0 != s.monitor {
                    // The game moved to another monitor: follow it.
                    let game = s.game.clone();
                    self.start_session(game);
                } else if let Some(size) = game::client_size(hwnd) {
                    if size != s.game.size && size.0 > 0 && size.1 > 0 {
                        // The game changed resolution: segments of different
                        // sizes cannot be joined, so the ring starts over. A new
                        // mode may make the monitor readable again.
                        self.window_only.remove(&hwnd);
                        let mut game = s.game.clone();
                        game.size = size;
                        self.start_session(game);
                    }
                }
            }
        }
        // SAFETY: no preconditions.
        self.check(unsafe { GetForegroundWindow() });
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
                        // SAFETY: no preconditions.
                        let _ = unsafe { MessageBeep(MB_OK) };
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

/// Posts foreground changes to the recorder thread's queue. Runs on that thread.
unsafe extern "system" fn on_foreground(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    if object == OBJID_WINDOW.0 {
        let _ = PostThreadMessageW(
            GetCurrentThreadId(),
            WM_FOREGROUND,
            WPARAM(hwnd.0 as usize),
            LPARAM(0),
        );
    }
}

/// Feeds the mixed audio to ffmpeg at the real-time rate until stopped or ffmpeg
/// exits.
/// Mixes the audio sources into ffmpeg's stdin. With `split`, the first source
/// (the game) and the second (the microphone) stay apart, side by side.
fn spawn_writer(
    mut stdin: std::process::ChildStdin,
    sources: Vec<Shared>,
    split: bool,
    stop: Arc<AtomicBool>,
    origin: u64,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("audio-mix".into())
        .spawn(move || {
            // Stream position zero is `origin`, the instant the frames are stamped
            // from; packets are placed by their capture times. One mixer per
            // track.
            let tracks = if split { 2 } else { 1 };
            let mut mixers: Vec<Mixer> = (0..tracks)
                .map(|_| Mixer::new(origin, SAMPLE_RATE, CHANNELS, 0))
                .collect();
            let (mut samples, mut bytes, mut packets) = (Vec::new(), Vec::new(), Vec::new());
            let (mut game, mut mic) = (Vec::new(), Vec::new());
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
                for (i, source) in sources.iter().enumerate() {
                    packets.append(&mut source.lock().unwrap_or_else(|e| e.into_inner()));
                    let mixer = &mut mixers[i.min(tracks - 1)];
                    for packet in packets.drain(..) {
                        mixer.add(&packet);
                    }
                }
                let now = ticks_now();
                let frames = mixers[0].due(now);
                if frames == 0 {
                    continue;
                }
                if split {
                    mixers[0].take(frames, &mut game);
                    mixers[1].take(frames, &mut mic);
                    mix::interleave(&game, &mic, usize::from(CHANNELS), &mut samples);
                } else {
                    mixers[0].take(frames, &mut samples);
                }
                mix::to_bytes(&samples, &mut bytes);
                if stdin.write_all(&bytes).is_err() {
                    break;
                }
            }
        })
        .expect("spawn audio mixer")
}

/// Wall-clock time in microseconds since the Unix epoch, as ffmpeg's `RTCTIME`.
fn wall_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

/// The performance counter in 100 ns ticks: the clock of WASAPI capture times.
fn ticks_now() -> u64 {
    let (mut count, mut freq) = (0i64, 0i64);
    // SAFETY: both pointers are valid; the calls cannot fail on Windows XP and later.
    unsafe {
        let _ = QueryPerformanceCounter(&mut count);
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    (count as i128 * mix::TICKS as i128 / i128::from(freq.max(1))) as u64
}

/// A job object that kills its processes when its last handle closes, which
/// happens when ReplayRack exits in any way.
fn kill_on_close_job() -> Option<HANDLE> {
    // SAFETY: the structure is fully initialised and its size is passed.
    unsafe {
        let job = CreateJobObjectW(None, None).ok()?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .ok()?;
        Some(job)
    }
}

struct SaveJob {
    /// The footage to join, oldest first. Holding them keeps their files.
    rings: Vec<Arc<Ring>>,
    /// Parent of the ring directories.
    cache: PathBuf,
    seconds: u32,
    root: PathBuf,
    sound: bool,
}

impl SaveJob {
    /// Waits for the segment being written when the hotkey was pressed, so the
    /// replay includes that moment, then joins the newest segments.
    fn run(&self) -> Result<PathBuf, String> {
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
        let mut runs: Vec<(String, Vec<Segment>)> = Vec::new();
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
            runs.push((dir, picked));
            marks.push(ring.marks.lock().map(|m| m.clone()).unwrap_or_default());
        }
        runs.reverse();
        marks.reverse();
        if runs.iter().all(|r| r.1.is_empty()) {
            return Err("Nothing has been recorded yet".into());
        }
        let runs: Vec<(String, &[Segment])> = runs
            .iter()
            .map(|(d, s)| (d.clone(), s.as_slice()))
            .collect();

        let name = &newest.game;
        let game =
            existing_folder(&self.root, &buffer::safe_name(name)).unwrap_or_else(|| name.clone());
        let planned = buffer::replay_path(&self.root, &game, now(), Path::exists);
        let folder = planned.parent().unwrap_or(&self.root);
        std::fs::create_dir_all(folder)
            .map_err(|e| format!("Could not create {}: {e}", folder.display()))?;
        let tmp = cut::temp_path(&planned);
        static SAVES: AtomicU32 = AtomicU32::new(0);
        let list = format!("join-{}.ffconcat", SAVES.fetch_add(1, Ordering::Relaxed));
        std::fs::write(self.cache.join(&list), buffer::concat_list(&runs))
            .map_err(|e| format!("Could not save the replay: {e}"))?;
        // Bookmarks become chapters.
        let placed = buffer::place_marks(
            &runs
                .iter()
                .zip(&marks)
                .map(|((_, s), m)| (*s, m.as_slice()))
                .collect::<Vec<_>>(),
        );
        let length: f64 = runs.iter().map(|(_, s)| buffer::covered(s)).sum();
        let meta = format!("{list}.chapters");
        let chapters = (!placed.is_empty()
            && std::fs::write(self.cache.join(&meta), buffer::chapters(&placed, length)).is_ok())
        .then_some(meta.as_str());
        let status = Command::new("ffmpeg")
            .args(buffer::join_args(
                &list,
                chapters,
                newest.mic_track,
                newest.codec,
                &tmp,
            ))
            .current_dir(&self.cache)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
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
fn place(tmp: &Path, root: &Path, game: &str) -> Result<PathBuf, String> {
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
fn existing_folder(root: &Path, name: &str) -> Option<String> {
    std::fs::read_dir(root)
        .ok()?
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| n.eq_ignore_ascii_case(name))
}

fn now() -> Stamp {
    // SAFETY: no preconditions.
    let t = unsafe { GetLocalTime() };
    Stamp {
        year: t.wYear,
        month: t.wMonth,
        day: t.wDay,
        hour: t.wHour,
        minute: t.wMinute,
        second: t.wSecond,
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

    /// Real games, real foreground changes. `REPLAYRACK_TEST_GAMES` lists two game
    /// window handles (`a,b`), `REPLAYRACK_TEST_HOME` a window that is not a game and
    /// `REPLAYRACK_TEST_ROOT` the library folder. Only switches windows: nothing is
    /// sent to the games. Prints a timeline of what happened.
    #[test]
    #[ignore]
    fn real_games() {
        use windows::Win32::UI::WindowsAndMessaging::{
            ShowWindow, SwitchToThisWindow, SW_MINIMIZE, SW_RESTORE,
        };
        let env = |k: &str| std::env::var(k).unwrap();
        let games: Vec<isize> = env("REPLAYRACK_TEST_GAMES")
            .split(',')
            .map(|h| h.parse().unwrap())
            .collect();
        let home: isize = env("REPLAYRACK_TEST_HOME").parse().unwrap();
        let steps = std::env::var("REPLAYRACK_TEST_STEPS").unwrap_or_else(|_| "all".into());
        let seconds: u32 =
            std::env::var("REPLAYRACK_TEST_SECONDS").map_or(30, |s| s.parse().unwrap());
        let root = PathBuf::from(env("REPLAYRACK_TEST_ROOT"));
        let cache = tempfile::tempdir().unwrap();
        // A stand-in game that the test may close: `exe|file to play`.
        let standin = std::env::var("REPLAYRACK_TEST_STANDIN").ok();
        let settings = Settings {
            enabled: true,
            seconds,
            games: standin
                .iter()
                .filter_map(|s| Path::new(s.split('|').next()?).file_name())
                .map(|f| f.to_string_lossy().into_owned())
                .collect(),
            hotkey: "Ctrl+Alt+Shift+F12".into(),
            save_sound: false,
            ..Settings::default()
        };
        let start = Instant::now();
        let handle = Handle::start(
            settings.clone(),
            Some(root.clone()),
            cache.path().join("replay"),
            egui::Context::default(),
        )
        .unwrap();
        let log = |what: &str| println!("{:6.1}s {what}", start.elapsed().as_secs_f64());
        let focus = |h: isize, name: &str| {
            let hwnd = HWND(h as *mut _);
            // SAFETY: no preconditions.
            let front = || unsafe { GetForegroundWindow() }.0 as isize;
            for attempt in 0..4 {
                // SAFETY: plain window calls; a stale handle makes them fail.
                unsafe {
                    if attempt > 0 {
                        // Windows refused the switch: minimize what is in front, as
                        // Win+D would.
                        let _ = ShowWindow(HWND(front() as *mut _), SW_MINIMIZE);
                        std::thread::sleep(Duration::from_millis(300));
                    }
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    SwitchToThisWindow(hwnd, true);
                }
                std::thread::sleep(Duration::from_millis(300));
                if front() == h {
                    break;
                }
            }
            let now = front();
            let actual = match now {
                n if n == games[0] => "A",
                n if n == games[1] => "B",
                n if n == home => "not a game",
                _ => "something else",
            };
            log(&format!("focus {name} (in front: {actual})"));
        };
        // Waits `secs`, printing the recorder's events.
        let wait = |secs: f64| {
            let deadline = Instant::now() + Duration::from_secs_f64(secs);
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                if let Ok(e) = handle.events.recv_timeout(left) {
                    log(&format!("{e:?}"));
                }
            }
        };
        let save = |label: &str, then: f64| {
            log(&format!("save {label}"));
            handle.save();
            wait(then);
        };

        if steps == "all" || steps == "switch" {
            focus(games[0], "A");
            wait(12.0);
            save("1: A after 12 s", 4.0);
            focus(home, "not a game");
            wait(3.0);
            save("2: A while another window is focused", 4.0);
            focus(games[1], "B");
            wait(12.0);
            save("3: B after 12 s", 4.0);
            handle.save();
            log("save 4: B, then switch to A at once");
            focus(games[0], "A");
            wait(10.0);
            save("5: A 10 s after switching back", 4.0);
            focus(home, "not a game");
            wait(2.0);
            focus(games[1], "B");
            wait(2.0);
            focus(games[0], "A");
            wait(4.0);
            save("6: A after a 2 s look at B", 4.0);
        }
        if steps == "all" || steps == "away" {
            for (i, name) in [(0, "A"), (1, "B")] {
                focus(games[i], name);
                wait(6.0);
                focus(home, "not a game");
                wait(20.0);
                focus(games[i], name);
                wait(5.0);
                save(
                    &format!("7{name}: {name}, 20 s of it spent in another window"),
                    4.0,
                );
            }
        }
        if steps == "long" {
            // A full buffer: how long a save takes and what it costs.
            focus(games[1], "B");
            wait(f64::from(seconds) + 20.0);
            save("12: B, full buffer", 30.0);
        }
        if steps == "all" || steps == "resilience" {
            focus(games[0], "A");
            wait(8.0);
            // A crash of the capture, as a driver reset would cause.
            let _ = Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-Command",
                    "Get-CimInstance Win32_Process -Filter \"name='ffmpeg.exe'\" | \
                     Where-Object CommandLine -match 'gfxcapture' | \
                     ForEach-Object { Stop-Process -Id $_.ProcessId -Force }",
                ])
                .output();
            log("killed the capture");
            wait(8.0);
            save("10: A across the capture crash", 4.0);
            let mut changed = settings.clone();
            changed.fps = 30;
            handle.update(changed, Some(root.clone()));
            log("settings: 30 fps");
            wait(6.0);
            save("11: A after changing to 30 fps", 4.0);
            handle.update(settings.clone(), Some(root.clone()));
            wait(1.0);
        }
        if let Some(standin) = standin
            .as_deref()
            .filter(|_| steps == "all" || steps == "close")
        {
            let (exe, file) = standin.split_once('|').unwrap();
            let mut child = Command::new(exe)
                .args([
                    "--no-config",
                    "--loop=inf",
                    "--mute=yes",
                    "--geometry=1280x720+200+200",
                    file,
                ])
                .spawn()
                .unwrap();
            std::thread::sleep(Duration::from_secs(2));
            let mut window = 0;
            for _ in 0..50 {
                // SAFETY: no preconditions.
                let fg = unsafe { GetForegroundWindow() };
                let mut pid = 0;
                // SAFETY: plain query on a window handle.
                unsafe {
                    windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(
                        fg,
                        Some(&mut pid),
                    )
                };
                if pid == child.id() {
                    window = fg.0 as isize;
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            log(&format!("stand-in started, in front: {}", window != 0));
            wait(8.0);
            let _ = child.kill();
            let _ = child.wait();
            log("stand-in closed");
            wait(2.0);
            save("8: the game that just closed", 4.0);
            focus(games[0], "A");
            wait(3.0);
            save("9: A after the closed game", 4.0);
        }
        focus(home, "not a game");
        drop(handle);
        log("stopped");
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
}
