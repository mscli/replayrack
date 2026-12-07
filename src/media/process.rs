//! Child processes (ffmpeg, ffprobe) with a deadline and optional cancellation.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Child processes taking longer than this are killed.
pub const TIMEOUT: Duration = Duration::from_secs(15);

/// Why a child produced no output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunError {
    /// It could not start or exited with an error.
    Failed,
    /// It ran past `TIMEOUT` and was killed.
    TimedOut,
    /// The cancel flag was set and it was killed.
    Cancelled,
}

/// Runs `cmd` with a deadline and returns its stdout if it succeeded.
/// On Windows the child gets no console window.
pub fn run(cmd: &mut Command) -> Option<Vec<u8>> {
    run_cancellable(cmd, None).ok()
}

/// Like `run`, but also kills the child as soon as `cancel` is set.
pub fn run_cancellable(
    cmd: &mut Command,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u8>, RunError> {
    let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    if cancelled() {
        return Err(RunError::Cancelled);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| RunError::Failed)?;
    // Read on another thread so a full pipe cannot stall the child.
    let mut stdout = child.stdout.take().ok_or(RunError::Failed)?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf).map(|_| buf)
    });
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        let stop = match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if cancelled() => RunError::Cancelled,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            Ok(None) => RunError::TimedOut,
            Err(_) => RunError::Failed,
        };
        let _ = child.kill();
        let _ = child.wait();
        break Err(stop);
    };
    let out = reader.join().ok().and_then(Result::ok);
    match (status?.success(), out) {
        (true, Some(out)) => Ok(out),
        _ => Err(RunError::Failed),
    }
}

/// Runs a long job such as an encode: no deadline, killed as soon as `cancel` is
/// set. Each stdout line is passed to `on_line` as it arrives. On failure, returns
/// the error and the end of the child's stderr.
pub fn run_streaming(
    cmd: &mut Command,
    cancel: &AtomicBool,
    mut on_line: impl FnMut(&str),
) -> Result<(), (RunError, String)> {
    use std::io::BufRead;
    if cancel.load(Ordering::Relaxed) {
        return Err((RunError::Cancelled, String::new()));
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| (RunError::Failed, e.to_string()))?;
    let stderr = child.stderr.take();
    let errors = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut s) = stderr {
            let _ = s.read_to_string(&mut text);
        }
        text
    });
    let (lines_tx, lines) = crossbeam_channel::unbounded::<String>();
    if let Some(stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if lines_tx.send(line).is_err() {
                    break;
                }
            }
        });
    }
    let status = loop {
        match lines.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => on_line(&line),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                // Output closed: the child is exiting.
                if !cancel.load(Ordering::Relaxed) {
                    break child.wait().map_err(|_| RunError::Failed);
                }
            }
        }
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            break Err(RunError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                for line in lines.try_iter() {
                    on_line(&line);
                }
                break Ok(status);
            }
            Ok(None) => {}
            Err(_) => break Err(RunError::Failed),
        }
    };
    let text = errors.join().unwrap_or_default();
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(_) => Err((RunError::Failed, last_lines(&text, 3))),
        Err(e) => Err((e, last_lines(&text, 3))),
    }
}

/// The last `n` non-empty lines of `text`, joined with spaces.
fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sleeper() -> Command {
        if cfg!(windows) {
            let mut c = Command::new("ping");
            c.args(["-n", "30", "127.0.0.1"]);
            c
        } else {
            let mut c = Command::new("sleep");
            c.arg("30");
            c
        }
    }

    #[test]
    fn cancel_kills_the_child() {
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let setter = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            setter.store(true, Ordering::Relaxed);
        });
        let start = Instant::now();
        let r = run_cancellable(&mut sleeper(), Some(&flag));
        assert_eq!(r, Err(RunError::Cancelled));
        assert!(start.elapsed() < Duration::from_secs(5));
        // Already cancelled: nothing is started.
        assert_eq!(
            run_cancellable(&mut sleeper(), Some(&flag)),
            Err(RunError::Cancelled)
        );
    }

    #[test]
    fn streaming_passes_lines_and_cancels() {
        let mut echo = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/C", "echo one&& echo two"]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", "echo one; echo two"]);
            c
        };
        let flag = AtomicBool::new(false);
        let mut lines = Vec::new();
        run_streaming(&mut echo, &flag, |l| lines.push(l.trim().to_owned())).unwrap();
        assert_eq!(lines, ["one", "two"]);

        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let setter = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            setter.store(true, Ordering::Relaxed);
        });
        let start = Instant::now();
        let r = run_streaming(&mut sleeper(), &flag, |_| {});
        assert_eq!(r.map_err(|e| e.0), Err(RunError::Cancelled));
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(last_lines("a\n\nb\nc\n", 2), "b c");
    }

    #[test]
    fn missing_program_fails() {
        let r = run_cancellable(&mut Command::new("replayrack-no-such-program"), None);
        assert_eq!(r, Err(RunError::Failed));
    }
}
