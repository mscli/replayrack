//! mpv JSON IPC client: one mpv per user, reused through `loadfile`.

use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

/// Upper bound for one IPC exchange with a running mpv.
const IPC_TIMEOUT: Duration = Duration::from_secs(1);
/// A freshly spawned mpv may not have created its endpoint yet.
const STARTUP_GRACE: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_millis(10);

pub struct Mpv {
    pub mpv_path: String,
    endpoint: PathBuf,
    state: Arc<Mutex<State>>,
}

/// Shared between `Mpv` and its delivery thread, of which at most one runs.
struct State {
    busy: bool,
    /// While busy, past this instant mpv is considered unresponsive.
    stuck_after: Instant,
    /// Latest path requested while busy; sent when the current exchange ends.
    pending: Option<PathBuf>,
    child: Option<(Child, Instant)>,
}

impl State {
    /// Whether the mpv we spawned is alive and may still be creating its endpoint.
    fn starting(&mut self) -> bool {
        let alive = self
            .child
            .as_mut()
            .is_some_and(|(child, _)| matches!(child.try_wait(), Ok(None)));
        if !alive {
            self.child = None;
        }
        self.child
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() < STARTUP_GRACE)
    }

    fn deadline(&mut self) -> Instant {
        Instant::now()
            + if self.starting() {
                STARTUP_GRACE
            } else {
                IPC_TIMEOUT
            }
    }
}

impl Mpv {
    pub fn new(mpv_path: impl Into<String>) -> Self {
        Self::with_endpoint(mpv_path, default_endpoint())
    }

    /// Uses a specific IPC endpoint instead of the per-user default.
    pub fn with_endpoint(mpv_path: impl Into<String>, endpoint: PathBuf) -> Self {
        Self {
            mpv_path: mpv_path.into(),
            endpoint,
            state: Arc::new(Mutex::new(State {
                busy: false,
                stuck_after: Instant::now(),
                pending: None,
                child: None,
            })),
        }
    }

    pub fn endpoint(&self) -> &Path {
        &self.endpoint
    }

    /// Loads `path` in the running mpv, or starts one. Returns within about
    /// [`IPC_TIMEOUT`]; while mpv is starting or busy, the latest path is queued
    /// and sent once it can be.
    pub fn open(&mut self, path: &Path) -> io::Result<()> {
        let mut state = lock(&self.state);
        if state.busy {
            state.pending = Some(path.to_owned());
            return if Instant::now() > state.stuck_after {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "mpv is not responding",
                ))
            } else {
                Ok(())
            };
        }
        let starting = state.starting();
        state.busy = true;
        state.stuck_after = state.deadline();
        drop(state);

        let (tx, rx) = mpsc::channel();
        let delivery = Delivery {
            mpv_path: self.mpv_path.clone(),
            endpoint: self.endpoint.clone(),
            state: Arc::clone(&self.state),
        };
        let path = path.to_owned();
        thread::spawn(move || delivery.run(path, tx));
        if starting {
            return Ok(());
        }
        rx.recv_timeout(IPC_TIMEOUT)
            .unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, "mpv did not reply")))
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Sends a path to mpv (starting one if needed), then any path queued meanwhile.
struct Delivery {
    mpv_path: String,
    endpoint: PathBuf,
    state: Arc<Mutex<State>>,
}

impl Delivery {
    fn run(self, mut path: PathBuf, reply: mpsc::Sender<io::Result<()>>) {
        let mut reply = Some(reply);
        loop {
            let result = self.deliver(&path);
            if let Some(tx) = reply.take() {
                let _ = tx.send(result);
            }
            let mut state = lock(&self.state);
            match state.pending.take() {
                Some(next) => {
                    path = next;
                    state.stuck_after = state.deadline();
                }
                None => {
                    state.busy = false;
                    return;
                }
            }
        }
    }

    fn deliver(&self, path: &Path) -> io::Result<()> {
        loop {
            let err = match loadfile_command(path) {
                Ok(line) => match load_and_raise(&self.endpoint, &line) {
                    Ok(()) => return Ok(()),
                    Err(e) => e,
                },
                // A running mpv cannot receive this path; a new one can take it as an argument.
                Err(invalid) => match Session::connect(&self.endpoint) {
                    Ok(_) => return Err(invalid),
                    Err(e) => e,
                },
            };
            if !is_absent(&err) {
                return Err(err);
            }
            if !lock(&self.state).starting() {
                return self.spawn(path);
            }
            thread::sleep(RETRY_DELAY);
        }
    }

    fn spawn(&self, path: &Path) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(dir) = self.endpoint.parent() {
            create_private_dir(dir)?;
        }
        let mut ipc = OsString::from("--input-ipc-server=");
        ipc.push(&self.endpoint);
        let mut cmd = Command::new(locate(&self.mpv_path));
        cmd.arg(ipc)
            .args([
                "--force-window=immediate",
                "--keep-open=yes",
                "--idle=yes",
                "--",
            ])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let child = cmd.spawn()?;
        lock(&self.state).child = Some((child, Instant::now()));
        Ok(())
    }
}

/// Sends `loadfile`, waits for its acknowledgement, then brings the window to the front.
fn load_and_raise(endpoint: &Path, loadfile: &str) -> io::Result<()> {
    let mut s = Session::connect(endpoint)?;
    s.send(&[
        loadfile,
        &command(2, &["get_property", "ontop"]),
        &command(3, &["set_property", "window-minimized", "no"]),
    ])?;
    check(&s.reply(1)?)?;
    // Toggling `ontop` raises the window above others without stealing focus.
    // Both lines go out in one write so `ontop` is never left on.
    if json_field(&s.reply(2)?, "data") == Some("false") {
        s.send(&[
            &command(4, &["set_property", "ontop", "yes"]),
            &command(5, &["set_property", "ontop", "no"]),
        ])?;
        s.reply(5)?;
    }
    Ok(())
}

/// A connection to mpv's IPC endpoint.
struct Session {
    stream: Stream,
    reader: BufReader<Stream>,
}

#[cfg(windows)]
pub(crate) type Stream = std::fs::File;
#[cfg(unix)]
pub(crate) type Stream = std::os::unix::net::UnixStream;

impl Session {
    fn connect(endpoint: &Path) -> io::Result<Self> {
        let stream = connect(endpoint)?;
        let reader = BufReader::new(stream.try_clone()?);
        Ok(Self { stream, reader })
    }

    fn send(&mut self, lines: &[&str]) -> io::Result<()> {
        let mut buf = String::new();
        for line in lines {
            buf.push_str(line);
            buf.push('\n');
        }
        self.stream.write_all(buf.as_bytes())
    }

    /// Reads lines until the reply carrying `request_id`, skipping events.
    fn reply(&mut self, id: u64) -> io::Result<String> {
        let mut line = String::new();
        loop {
            line.clear();
            if self.reader.read_line(&mut line)? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            if json_field(&line, "request_id").and_then(|v| v.parse().ok()) == Some(id) {
                return Ok(line);
            }
        }
    }
}

/// Windows pipes have no I/O timeout; a hung mpv blocks only the delivery thread.
#[cfg(windows)]
pub(crate) fn connect(endpoint: &Path) -> io::Result<Stream> {
    use std::os::windows::fs::OpenOptionsExt;
    const ERROR_PIPE_BUSY: i32 = 231;
    const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    let deadline = Instant::now() + Duration::from_millis(50);
    loop {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION)
            .open(endpoint)
        {
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(1))
            }
            r => return r,
        }
    }
}

#[cfg(unix)]
pub(crate) fn connect(endpoint: &Path) -> io::Result<Stream> {
    let stream = std::os::unix::net::UnixStream::connect(endpoint)?;
    stream.set_read_timeout(Some(IPC_TIMEOUT))?;
    stream.set_write_timeout(Some(IPC_TIMEOUT))?;
    Ok(stream)
}

/// Errors meaning no mpv is listening (none started, closed, or a stale endpoint).
pub(crate) fn is_absent(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
    )
}

pub(crate) fn check(reply: &str) -> io::Result<()> {
    match json_field(reply, "error") {
        Some("success") => Ok(()),
        Some(e) => Err(io::Error::other(format!("mpv: {e}"))),
        None => Err(io::Error::other("mpv: malformed reply")),
    }
}

fn loadfile_command(path: &Path) -> io::Result<String> {
    let path = path
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path is not valid Unicode"))?;
    Ok(command(1, &["loadfile", path, "replace"]))
}

/// Formats an IPC command line (without the trailing newline).
pub(crate) fn command(request_id: u64, args: &[&str]) -> String {
    let args: Vec<String> = args.iter().map(|a| json_string(a)).collect();
    format!(
        r#"{{"command":[{}],"request_id":{request_id}}}"#,
        args.join(",")
    )
}

fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Raw value of a top-level scalar field in one of mpv's single-line replies
/// (string contents without quotes, escapes left as is).
pub(crate) fn json_field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let quoted = format!("\"{key}\"");
    let rest = line.match_indices(&quoted).find_map(|(i, _)| {
        line[i + quoted.len()..]
            .trim_start()
            .strip_prefix(':')
            .map(str::trim_start)
    })?;
    if let Some(s) = rest.strip_prefix('"') {
        let mut escaped = false;
        let end = s.find(|c| {
            let stop = c == '"' && !escaped;
            escaped = c == '\\' && !escaped;
            stop
        })?;
        Some(&s[..end])
    } else {
        let end = rest.find([',', '}']).unwrap_or(rest.len());
        Some(rest[..end].trim())
    }
}

/// Resolves the mpv executable. An explicit path is used as given. A bare name
/// (the default `mpv`) is searched on `PATH`, then (on Windows) in the `PATH`
/// stored in the registry, mpv's registration and common install folders, so that
/// a stale environment inherited from Explorer does not hide an installed mpv.
pub fn locate(mpv_path: &str) -> PathBuf {
    let configured = executable(mpv_path);
    if configured.components().count() > 1 {
        return configured;
    }
    let name = if cfg!(windows) && configured.extension().is_none() {
        configured.with_extension("exe")
    } else {
        configured.clone()
    };
    let find = |dirs: &[PathBuf]| {
        dirs.iter()
            .map(|d| d.join(&name))
            .find(|p| p.is_file())
            .map(|p| executable(&p.to_string_lossy()))
    };
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    #[cfg(windows)]
    dirs.extend(win::registry_path_dirs());
    if let Some(found) = find(&dirs) {
        return found;
    }
    // mpv's registration and install folders only apply to mpv itself, not to
    // another program configured by name.
    #[cfg(windows)]
    if name
        .file_stem()
        .is_some_and(|s| s.eq_ignore_ascii_case("mpv"))
    {
        if let Some(exe) = win::registered_mpv().filter(|p| p.is_file()) {
            return exe;
        }
        if let Some(found) = find(&win::common_dirs()) {
            return found;
        }
    }
    configured
}

#[cfg(windows)]
mod win {
    use std::path::PathBuf;
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::System::Registry::{
        RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_EXPAND_SZ,
        RRF_RT_REG_SZ,
    };

    /// Reads a string value; `REG_EXPAND_SZ` values are expanded.
    fn read(root: HKEY, key: &str, value: Option<&str>) -> Option<String> {
        let key = HSTRING::from(key);
        let value = value.map(HSTRING::from);
        let value_ptr = value
            .as_ref()
            .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
        let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
        let mut size = 0u32;
        // SAFETY: the first call only queries the size; the second writes at most
        // `size` bytes into a buffer of that size.
        unsafe {
            RegGetValueW(root, &key, value_ptr, flags, None, None, Some(&mut size))
                .ok()
                .ok()?;
            let mut buf = vec![0u16; (size as usize).div_ceil(2)];
            RegGetValueW(
                root,
                &key,
                value_ptr,
                flags,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut size),
            )
            .ok()
            .ok()?;
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Some(String::from_utf16_lossy(&buf[..len]))
        }
    }

    /// The user and system `PATH` as currently stored, not as inherited.
    pub fn registry_path_dirs() -> Vec<PathBuf> {
        [
            (HKEY_CURRENT_USER, "Environment"),
            (
                HKEY_LOCAL_MACHINE,
                r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
            ),
        ]
        .into_iter()
        .filter_map(|(root, key)| read(root, key, Some("Path")))
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .collect()
    }

    /// mpv's own registration: "App Paths" (mpv-install.bat) or the
    /// `Applications\mpv.exe` open command.
    pub fn registered_mpv() -> Option<PathBuf> {
        for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            let app_paths = r"Software\Microsoft\Windows\CurrentVersion\App Paths\mpv.exe";
            if let Some(p) = read(root, app_paths, None) {
                return Some(PathBuf::from(p.trim_matches('"')));
            }
            let command = r"Software\Classes\Applications\mpv.exe\shell\open\command";
            if let Some(cmd) = read(root, command, None) {
                return command_exe(&cmd);
            }
        }
        None
    }

    /// The executable of a shell command line such as `"C:\mpv\mpv.exe" "%1"`.
    pub fn command_exe(cmd: &str) -> Option<PathBuf> {
        let cmd = cmd.trim();
        let exe = match cmd.strip_prefix('"') {
            Some(rest) => rest.split('"').next()?,
            None => cmd.split_whitespace().next()?,
        };
        (!exe.is_empty()).then(|| PathBuf::from(exe))
    }

    pub fn common_dirs() -> Vec<PathBuf> {
        let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
        let mut dirs = Vec::new();
        if let Some(p) = env("ProgramFiles") {
            dirs.push(p.join("mpv"));
        }
        if let Some(p) = env("LOCALAPPDATA") {
            dirs.push(p.join("Programs").join("mpv"));
            dirs.push(p.join("Microsoft").join("WinGet").join("Links"));
        }
        if let Some(p) = env("USERPROFILE") {
            dirs.push(p.join("scoop").join("apps").join("mpv").join("current"));
            dirs.push(p.join("scoop").join("shims"));
        }
        if let Some(p) = env("ProgramData") {
            dirs.push(p.join("chocolatey").join("bin"));
        }
        dirs
    }
}

/// On Windows `mpv.com` is a console wrapper; use the GUI `mpv.exe` next to it.
fn executable(mpv_path: &str) -> PathBuf {
    let path = PathBuf::from(mpv_path);
    if cfg!(windows)
        && path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("com"))
    {
        let exe = path.with_extension("exe");
        if exe.is_file() {
            return exe;
        }
    }
    path
}

#[cfg(windows)]
fn default_endpoint() -> PathBuf {
    #[link(name = "kernel32")]
    extern "system" {
        fn ProcessIdToSessionId(process_id: u32, session_id: *mut u32) -> i32;
    }
    let mut session = 0;
    // SAFETY: `session` is a valid out pointer for the duration of the call.
    unsafe { ProcessIdToSessionId(std::process::id(), &mut session) };
    let var = |k| std::env::var(k).unwrap_or_default();
    PathBuf::from(pipe_name(&var("USERDOMAIN"), &var("USERNAME"), session))
}

#[cfg(unix)]
fn default_endpoint() -> PathBuf {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let cache = directories::BaseDirs::new().map(|d| d.cache_dir().to_owned());
    let user = std::env::var("USER").unwrap_or_default();
    socket_path(
        runtime.as_deref(),
        cache.as_deref(),
        &std::env::temp_dir(),
        &user,
    )
}

/// The IPC endpoint of the editor's embedded mpv: per process, separate from the
/// shared endpoint used by "Open in mpv".
pub(crate) fn editor_endpoint() -> PathBuf {
    let name = format!("replayrack-editor-{}", std::process::id());
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\{name}"))
    }
    #[cfg(unix)]
    {
        let shared = default_endpoint();
        let dir = shared.parent().map(Path::to_path_buf).unwrap_or_default();
        let _ = create_private_dir(&dir);
        dir.join(format!("{name}.sock"))
    }
}

/// Per user and per logon session, so separate sessions do not share an mpv.
#[cfg_attr(not(windows), allow(dead_code))]
fn pipe_name(domain: &str, user: &str, session: u32) -> String {
    format!(
        r"\\.\pipe\replayrack-mpv-{session}-{:016x}",
        fnv1a(&format!("{domain}\\{user}"))
    )
}

/// `$XDG_RUNTIME_DIR` is private to the user. Otherwise the socket goes in a
/// directory created with mode 0700 (see [`create_private_dir`]).
#[cfg_attr(windows, allow(dead_code))]
fn socket_path(
    runtime_dir: Option<&Path>,
    cache_dir: Option<&Path>,
    temp_dir: &Path,
    user: &str,
) -> PathBuf {
    let absolute = |d: &&Path| d.is_absolute();
    match (runtime_dir.filter(absolute), cache_dir.filter(absolute)) {
        (Some(dir), _) => dir.join("replayrack-mpv.sock"),
        (None, Some(dir)) => dir.join("replayrack-mpv").join("mpv.sock"),
        (None, None) => temp_dir
            .join(format!("replayrack-mpv-{:016x}", fnv1a(user)))
            .join("mpv.sock"),
    }
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
    {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

/// Stable across runs and Rust versions, unlike `DefaultHasher`.
fn fnv1a(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn missing_endpoint(name: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(pipe_name("test", name, 0))
        } else {
            std::env::temp_dir().join(format!("{name}-{}.sock", std::process::id()))
        }
    }

    #[test]
    fn json_string_escapes() {
        assert_eq!(json_string(r"C:\clips\a.mp4"), r#""C:\\clips\\a.mp4""#);
        assert_eq!(json_string(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(json_string("a\nb\tc\r\u{1}"), r#""a\nb\tc\r\u0001""#);
        assert_eq!(json_string("ゲーム é 🎮"), "\"ゲーム é 🎮\"");
    }

    #[test]
    fn loadfile_line() {
        let line = loadfile_command(Path::new(r"D:\Clips\x.mkv")).unwrap();
        assert_eq!(
            line,
            r#"{"command":["loadfile","D:\\Clips\\x.mkv","replace"],"request_id":1}"#
        );
        assert!(!line.contains('\n'));
    }

    #[cfg(windows)]
    #[test]
    fn loadfile_rejects_invalid_unicode() {
        use std::os::windows::ffi::OsStringExt;
        let path = PathBuf::from(OsString::from_wide(&[0x61, 0xD800]));
        let err = loadfile_command(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn reply_fields() {
        let reply = r#"{"data":false,"request_id":2,"error":"success"}"#;
        assert_eq!(json_field(reply, "data"), Some("false"));
        assert_eq!(json_field(reply, "request_id"), Some("2"));
        assert_eq!(json_field(reply, "error"), Some("success"));
        assert!(check(reply).is_ok());
        let spaced = r#"{ "request_id" : 7 , "error": "property unavailable" }"#;
        assert_eq!(json_field(spaced, "request_id"), Some("7"));
        assert!(check(spaced).is_err());
        let event = r#"{"event":"end-file","file":"x\"request_id\":1.mp4"}"#;
        assert_eq!(json_field(event, "request_id"), None);
        assert_eq!(json_field(event, "file"), Some(r#"x\"request_id\":1.mp4"#));
    }

    #[test]
    fn pipe_name_is_stable_and_per_user_and_session() {
        let a = pipe_name("HOST", "alice", 1);
        assert!(a.starts_with(r"\\.\pipe\replayrack-mpv-1-"));
        assert_eq!(a, pipe_name("HOST", "alice", 1));
        assert_ne!(a, pipe_name("HOST", "bob", 1));
        assert_ne!(a, pipe_name("OTHER", "alice", 1));
        assert_ne!(a, pipe_name("HOST", "alice", 2));
    }

    #[test]
    fn socket_path_prefers_runtime_then_cache_dir() {
        let base = std::env::temp_dir();
        let (run, cache, tmp) = (base.join("run"), base.join("cache"), Path::new("tmp"));
        assert_eq!(
            socket_path(Some(&run), Some(&cache), tmp, "alice"),
            run.join("replayrack-mpv.sock")
        );
        assert_eq!(
            socket_path(None, Some(&cache), tmp, "alice"),
            cache.join("replayrack-mpv").join("mpv.sock")
        );
        assert_eq!(
            socket_path(Some(Path::new("relative")), Some(&cache), tmp, "alice"),
            cache.join("replayrack-mpv").join("mpv.sock")
        );
        let fallback = socket_path(None, None, tmp, "alice");
        assert!(fallback.starts_with(tmp));
        assert_ne!(fallback, socket_path(None, None, tmp, "bob"));
    }

    #[cfg(unix)]
    #[test]
    fn private_dir_has_mode_0700() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("replayrack-private-{}", std::process::id()));
        let sub = dir.join("replayrack-mpv");
        create_private_dir(&sub).unwrap();
        create_private_dir(&sub).unwrap();
        let mode = std::fs::metadata(&sub).unwrap().permissions().mode();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn default_endpoint_is_named_for_replayrack() {
        assert!(default_endpoint()
            .to_string_lossy()
            .contains("replayrack-mpv"));
    }

    #[test]
    fn missing_endpoint_counts_as_absent() {
        let err = load_and_raise(&missing_endpoint("replayrack-absent"), "{}").unwrap_err();
        assert!(is_absent(&err), "{err:?}");
    }

    #[test]
    fn busy_queues_latest_path_then_times_out() {
        let mut mpv = Mpv::with_endpoint("mpv", missing_endpoint("replayrack-busy"));
        {
            let mut state = lock(&mpv.state);
            state.busy = true;
            state.stuck_after = Instant::now() + Duration::from_secs(60);
        }
        mpv.open(Path::new("a.mp4")).unwrap();
        mpv.open(Path::new("b.mp4")).unwrap();
        assert_eq!(
            lock(&mpv.state).pending.as_deref(),
            Some(Path::new("b.mp4"))
        );

        lock(&mpv.state).stuck_after = Instant::now() - Duration::from_millis(1);
        let err = mpv.open(Path::new("c.mp4")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(
            lock(&mpv.state).pending.as_deref(),
            Some(Path::new("c.mp4"))
        );
    }

    /// A child that is alive and within its grace period is never replaced.
    #[test]
    fn starting_child_is_not_respawned() {
        let mut sleeper = if cfg!(windows) {
            let mut c = Command::new("ping");
            c.args(["-n", "30", "127.0.0.1"]);
            c
        } else {
            let mut c = Command::new("sleep");
            c.arg("30");
            c
        };
        let child = sleeper
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut mpv = Mpv::with_endpoint(
            "replayrack-no-such-mpv",
            missing_endpoint("replayrack-starting"),
        );
        lock(&mpv.state).child = Some((child, Instant::now()));

        let t = Instant::now();
        mpv.open(Path::new("a.mp4")).unwrap();
        mpv.open(Path::new("b.mp4")).unwrap();
        assert!(
            t.elapsed() < Duration::from_millis(100),
            "{:?}",
            t.elapsed()
        );
        thread::sleep(Duration::from_millis(50));
        let mut state = lock(&mpv.state);
        assert!(state.busy);
        assert_eq!(state.pending.as_deref(), Some(Path::new("b.mp4")));
        let (child, _) = state.child.as_mut().unwrap();
        assert_eq!(child.id(), pid);
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// Runs `f` on a thread, giving up after `IPC_TIMEOUT` (Windows pipes block).
    fn exchange<T: Send + 'static>(
        endpoint: &Path,
        f: impl FnOnce(&mut Session) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let endpoint = endpoint.to_owned();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(Session::connect(&endpoint).and_then(|mut s| f(&mut s)));
        });
        rx.recv_timeout(IPC_TIMEOUT)
            .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
    }

    /// Asks the mpv at `endpoint` for a property's raw value.
    fn get(endpoint: &Path, name: &'static str) -> io::Result<String> {
        exchange(endpoint, move |s| {
            s.send(&[&command(9, &["get_property", name])])?;
            let reply = s.reply(9)?;
            check(&reply)?;
            Ok(json_field(&reply, "data").unwrap_or_default().to_owned())
        })
    }

    fn quit(endpoint: &Path) -> io::Result<()> {
        exchange(endpoint, |s| s.send(&[&command(0, &["quit"])]))
    }

    fn wait_for(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if f() {
                return true;
            }
            thread::sleep(Duration::from_millis(2));
        }
        false
    }

    /// Sends `quit` when dropped so a failing test does not leave mpv open.
    struct Quit(PathBuf);

    impl Drop for Quit {
        fn drop(&mut self) {
            let _ = quit(&self.0);
        }
    }

    /// Lines from a read-only connection, which receives mpv's broadcast events.
    fn events(endpoint: &Path) -> mpsc::Receiver<String> {
        let mut session = Session::connect(endpoint).unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut line = String::new();
            loop {
                match session.reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if tx.send(std::mem::take(&mut line)).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
                    Err(_) => break,
                }
            }
        });
        rx
    }

    fn clips(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        entries.sort();
        for p in entries {
            if p.is_dir() {
                clips(&p, out);
            } else if p
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mp4") || e.eq_ignore_ascii_case("mkv"))
            {
                out.push(p);
            }
        }
    }

    fn ms(d: Duration) -> f64 {
        d.as_secs_f64() * 1000.0
    }

    /// Needs mpv on `PATH` and `REPLAYRACK_TEST_MEDIA` pointing at a folder of clips.
    #[test]
    #[ignore]
    fn real_mpv_is_reused() {
        let media = std::env::var_os("REPLAYRACK_TEST_MEDIA").expect("set REPLAYRACK_TEST_MEDIA");
        let mut files = Vec::new();
        clips(Path::new(&media), &mut files);
        assert!(files.len() >= 2, "need at least two clips");

        let endpoint = missing_endpoint("replayrack-real");
        let mut mpv = Mpv::with_endpoint("mpv", endpoint.clone());
        let _quit = Quit(endpoint.clone());

        let t = Instant::now();
        mpv.open(&files[0]).unwrap();
        let spawn = t.elapsed();
        // Opens during startup are queued, not spawned again.
        mpv.open(&files[1]).unwrap();
        mpv.open(&files[0]).unwrap();
        let queued = t.elapsed();
        assert!(wait_for(Duration::from_secs(10), || get(
            &endpoint,
            "playback-time"
        )
        .is_ok_and(|v| v.parse::<f64>().is_ok())));
        let cold = t.elapsed();
        let pid = get(&endpoint, "pid").unwrap();
        assert!(wait_for(Duration::from_secs(5), || !lock(&mpv.state).busy));
        println!(
            "cold start: spawn {:.1} ms, 3 opens {:.1} ms, first frame {:.1} ms",
            ms(spawn),
            ms(queued),
            ms(cold)
        );

        let mut acks = Vec::new();
        let mut frames = Vec::new();
        for i in 1..=10 {
            let file = &files[i % files.len().min(4)];
            let events = events(&endpoint);
            let t = Instant::now();
            mpv.open(file).unwrap();
            acks.push(t.elapsed());
            loop {
                let line = events
                    .recv_timeout(Duration::from_secs(10))
                    .expect("no playback-restart event");
                if json_field(&line, "event") == Some("playback-restart") {
                    break;
                }
            }
            frames.push(t.elapsed());
            assert_eq!(get(&endpoint, "pid").unwrap(), pid, "mpv was not reused");
        }
        acks.sort();
        frames.sort();
        println!(
            "warm open x{}: loadfile ack median {:.1} ms / max {:.1} ms, \
             first frame median {:.1} ms / max {:.1} ms",
            acks.len(),
            ms(acks[acks.len() / 2]),
            ms(acks[acks.len() - 1]),
            ms(frames[frames.len() / 2]),
            ms(frames[frames.len() - 1]),
        );

        // A closed mpv is replaced by a new process on the next open.
        quit(&endpoint).unwrap();
        assert!(wait_for(Duration::from_secs(5), || {
            let mut state = lock(&mpv.state);
            let (child, _) = state.child.as_mut().unwrap();
            matches!(child.try_wait(), Ok(Some(_)))
        }));
        mpv.open(&files[1]).unwrap();
        assert!(wait_for(Duration::from_secs(10), || get(&endpoint, "pid")
            .is_ok_and(|p| p != pid)));
    }
}

#[cfg(all(test, windows))]
mod locate_tests {
    use super::*;

    #[test]
    fn command_exe_parses_quoted_and_bare() {
        assert_eq!(
            win::command_exe(r#""C:\Tools\mpv\mpv.exe" "%1""#),
            Some(PathBuf::from(r"C:\Tools\mpv\mpv.exe"))
        );
        assert_eq!(
            win::command_exe(r"C:\mpv\mpv.exe %1"),
            Some(PathBuf::from(r"C:\mpv\mpv.exe"))
        );
        assert_eq!(win::command_exe("  "), None);
    }

    #[test]
    fn other_names_never_resolve_to_registered_mpv() {
        assert_eq!(
            locate("replayrack-no-such-mpv"),
            PathBuf::from("replayrack-no-such-mpv")
        );
    }

    #[test]
    fn explicit_paths_are_kept() {
        let p = r"D:\apps\mpv\mpv.exe";
        assert_eq!(locate(p), PathBuf::from(p));
    }

    #[test]
    #[ignore] // depends on the machine: needs mpv installed somewhere
    fn finds_installed_mpv() {
        let found = locate("mpv");
        eprintln!("{}", found.display());
        assert!(found.is_file());
    }
}
