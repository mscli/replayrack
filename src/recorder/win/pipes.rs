//! Named pipes that keep the replay buffer in memory (see
//! `Settings::memory_buffer`): ffmpeg writes each segment into a pipe whose
//! server keeps the bytes, and a save reads them back through another pipe.

use crate::recorder::save::Memory;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{LocalFree, ERROR_NO_DATA, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_INBOUND,
    PIPE_ACCESS_OUTBOUND,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};

/// Pipe buffer size: a segment arrives in few writes.
const BUFFER: u32 = 1 << 20;

/// The path ffmpeg opens for the pipe `name`.
pub fn path(name: &str) -> String {
    format!("//./pipe/{name}")
}

/// The segment pattern ffmpeg writes for a ring named `prefix`, and the name of
/// segment `i` as its list gives it.
pub fn pattern(prefix: &str) -> String {
    path(&format!("{prefix}-seg%03d.ts"))
}

fn segment(prefix: &str, i: u32) -> String {
    format!("{prefix}-seg{i:03}.ts")
}

/// A pipe instance named `name`, waiting for its client. Only its owner may
/// open it, and it is not made if someone else made one by that name.
fn create(name: &str, mode: FILE_FLAGS_AND_ATTRIBUTES) -> io::Result<OwnedHandle> {
    let full = HSTRING::from(format!(r"\\.\pipe\{name}"));
    let mut owner_only = PSECURITY_DESCRIPTOR::default();
    // SAFETY: a constant descriptor; the result is freed below.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("D:P(A;;GA;;;OW)"),
            SDDL_REVISION_1,
            &mut owner_only,
            None,
        )
    }
    .map_err(io::Error::other)?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: owner_only.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: plain call; the handle is checked and then owned.
    let h = unsafe {
        CreateNamedPipeW(
            &full,
            mode | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            BUFFER,
            BUFFER,
            0,
            Some(&attributes),
        )
    };
    // SAFETY: made by the conversion above and no longer used.
    unsafe { LocalFree(Some(HLOCAL(owner_only.0))) };
    if h.is_invalid() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid handle nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(h.0) })
}

/// Waits for the client of `pipe`, then gives it as a file.
fn connect(pipe: OwnedHandle) -> io::Result<File> {
    // SAFETY: a valid pipe handle, owned for the call.
    let done = unsafe { ConnectNamedPipe(HANDLE(pipe.as_raw_handle()), None) };
    match done {
        Ok(()) => {}
        // Connected already; or connected, written to and closed already.
        Err(e)
            if e.code() == ERROR_PIPE_CONNECTED.to_hresult()
                || e.code() == ERROR_NO_DATA.to_hresult() => {}
        Err(e) => return Err(io::Error::other(e)),
    }
    Ok(File::from(pipe))
}

/// Connects to the pipe `name` and lets go at once, which ends a server's wait
/// for its client.
fn wake(name: &str) {
    let full = format!(r"\\.\pipe\{name}");
    // A client opens a pipe in the direction the server made it for.
    if std::fs::OpenOptions::new().write(true).open(&full).is_err() {
        let _ = File::open(&full);
    }
}

/// A server thread and the pipe it is waiting on. Dropped once its client is
/// gone or will not come: the thread ends.
pub struct Server {
    thread: Option<JoinHandle<()>>,
    waiting: Arc<Mutex<String>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while !thread.is_finished() && Instant::now() < deadline {
            let name = self.waiting.lock().map(|n| n.clone()).unwrap_or_default();
            wake(&name);
            std::thread::sleep(Duration::from_millis(10));
        }
        if thread.is_finished() {
            let _ = thread.join();
        }
    }
}

/// Serves the segment pipes of a ring named `prefix` with `wrap` segments,
/// keeping what ffmpeg writes in `memory` until `stop`. The first pipe exists
/// when this returns, so ffmpeg can start.
pub fn serve_ring(
    prefix: String,
    wrap: u32,
    memory: Arc<Memory>,
    stop: Arc<AtomicBool>,
) -> io::Result<Server> {
    let first = create(&segment(&prefix, 0), PIPE_ACCESS_INBOUND)?;
    let waiting = Arc::new(Mutex::new(segment(&prefix, 0)));
    let shared = waiting.clone();
    let thread = std::thread::Builder::new()
        .name("replay-pipes".into())
        .spawn(move || {
            let (mut pipe, mut i) = (first, 0);
            loop {
                let Ok(mut file) = connect(pipe) else { break };
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                // Last lap's segment is still listed until this one is done;
                // a save leaves it out rather than take it.
                memory.remove(&segment(&prefix, i));
                // The next pipe is there before ffmpeg closes this one.
                let n = (i + 1) % wrap;
                let next = create(&segment(&prefix, n), PIPE_ACCESS_INBOUND);
                if let Ok(mut w) = shared.lock() {
                    *w = segment(&prefix, n);
                }
                let mut bytes = Vec::new();
                let _ = file.read_to_end(&mut bytes);
                // A stopped ffmpeg leaves a partial segment.
                if !bytes.is_empty() && !stop.load(Ordering::Relaxed) {
                    memory.put(segment(&prefix, i), bytes);
                }
                // Without the next pipe ffmpeg fails, and the recording restarts.
                let Ok(next) = next else { break };
                (pipe, i) = (next, n);
            }
        })?;
    Ok(Server {
        thread: Some(thread),
        waiting,
    })
}

/// Serves `chunks` one after the other to the first client of the pipe `name`.
pub fn serve_bytes(name: String, chunks: Vec<Arc<Vec<u8>>>) -> io::Result<Server> {
    let pipe = create(&name, PIPE_ACCESS_OUTBOUND)?;
    let waiting = Arc::new(Mutex::new(name));
    let thread = std::thread::Builder::new()
        .name("replay-pipe-save".into())
        .spawn(move || {
            let Ok(mut file) = connect(pipe) else { return };
            for chunk in &chunks {
                if file.write_all(chunk).is_err() {
                    return;
                }
            }
        })?;
    Ok(Server {
        thread: Some(thread),
        waiting,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_round_trip_through_a_pipe() {
        let memory = Arc::new(Memory::default());
        let stop = Arc::new(AtomicBool::new(false));
        let prefix = format!("replayrack-test-{}", std::process::id());
        let server = serve_ring(prefix.clone(), 3, memory.clone(), stop.clone()).unwrap();
        for i in 0..4u8 {
            let mut f = loop {
                // The next pipe may still be being made.
                if let Ok(f) = std::fs::OpenOptions::new()
                    .write(true)
                    .open(format!(r"\\.\pipe\{}", segment(&prefix, u32::from(i) % 3)))
                {
                    break f;
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            f.write_all(&[i; 1000]).unwrap();
        }
        let last = || memory.get(&segment(&prefix, 0)).is_some_and(|b| b[0] == 3);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !last() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        stop.store(true, Ordering::Relaxed);
        drop(server);
        // Segment 0 was overwritten by the fourth write.
        assert_eq!(*memory.get(&segment(&prefix, 0)).unwrap(), vec![3u8; 1000]);
        assert_eq!(*memory.get(&segment(&prefix, 2)).unwrap(), vec![2u8; 1000]);

        let name = format!("{prefix}-save");
        let served = serve_bytes(
            name.clone(),
            vec![Arc::new(b"ab".to_vec()), Arc::new(b"cd".to_vec())],
        )
        .unwrap();
        let mut out = String::new();
        std::fs::File::open(format!(r"\\.\pipe\{name}"))
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        drop(served);
        assert_eq!(out, "abcd");

        // A pipe someone else made by the name is not served.
        let taken = format!("{prefix}-taken");
        let _theirs = create(&taken, PIPE_ACCESS_INBOUND).unwrap();
        assert!(create(&taken, PIPE_ACCESS_INBOUND).is_err());
    }
}
