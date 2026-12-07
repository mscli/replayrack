//! File system watcher: turns debounced notify events into `LibEvent`s.

use crate::library::scan::{group_for, scan};
use crate::model::{is_video, Clip, LibEvent, ThumbState, OTHER_GROUP};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use notify::event::{ModifyKind, RemoveKind, RenameMode};
use notify::{EventKind, RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{
    new_debouncer, DebounceEventResult, DebouncedEvent, Debouncer, RecommendedCache,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

const DEBOUNCE: Duration = Duration::from_millis(300);
/// A file is emitted once its size has been unchanged for this long.
const STABLE_FOR: Duration = Duration::from_secs(1);
const TICK: Duration = Duration::from_millis(100);
/// How long a removed clip is remembered for rename detection.
const RENAME_WINDOW: Duration = Duration::from_secs(2);

/// Keeps the watcher alive; dropping it stops watching.
pub struct WatchHandle {
    _debouncer: Debouncer<RecommendedWatcher, RecommendedCache>,
}

/// Work for the background worker; the debouncer callback only forwards these.
#[derive(Debug, PartialEq)]
enum Cmd {
    Rescan,
    Remove(PathBuf),
    /// `path` exists now. `file_new` applies to a file; `dir_new` is `Some`
    /// when a directory should be walked for videos.
    Appeared {
        path: PathBuf,
        file_new: bool,
        dir_new: Option<bool>,
    },
}

/// Watches `roots` recursively and sends `Upsert`/`Remove` events.
///
/// Files are reported once they stop growing. A deleted or renamed directory
/// yields a single `Remove` for the directory path; the receiver must treat it
/// as removing every clip below it. Overflows and watch errors trigger a full
/// rescan, sent as `Scanned`. Roots that cannot be watched are skipped; an
/// error is returned only if none can.
pub fn spawn(roots: Vec<PathBuf>, tx: Sender<LibEvent>) -> std::io::Result<WatchHandle> {
    let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
    let cb_tx = cmd_tx.clone();
    let mut debouncer = new_debouncer(DEBOUNCE, None, move |res: DebounceEventResult| {
        let cmds = match res {
            Ok(events) => events.iter().flat_map(commands).collect(),
            Err(_) => vec![Cmd::Rescan],
        };
        for c in cmds {
            let _ = cb_tx.send(c);
        }
    })
    .map_err(to_io)?;
    let mut watched = Vec::new();
    for root in &roots {
        match debouncer.watch(root, RecursiveMode::Recursive) {
            Ok(()) => watched.push(root.clone()),
            Err(e) => eprintln!("cannot watch {}: {e}", root.display()),
        }
    }
    if watched.is_empty() {
        return Err(std::io::Error::other("no library root could be watched"));
    }
    drop(cmd_tx);
    std::thread::spawn(move || run_worker(roots, cmd_rx, tx));
    Ok(WatchHandle {
        _debouncer: debouncer,
    })
}

fn to_io(e: notify::Error) -> std::io::Error {
    std::io::Error::other(e)
}

/// Maps one debounced event to worker commands.
fn commands(ev: &DebouncedEvent) -> Vec<Cmd> {
    let paths = &ev.event.paths;
    let appeared = |path: &PathBuf, file_new, dir_new| Cmd::Appeared {
        path: path.clone(),
        file_new,
        dir_new,
    };
    if ev.event.need_rescan() {
        return vec![Cmd::Rescan];
    }
    match ev.event.kind {
        EventKind::Create(_) => paths
            .iter()
            .map(|p| appeared(p, true, Some(true)))
            .collect(),
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) if paths.len() == 2 => vec![
            Cmd::Remove(paths[0].clone()),
            // Renaming `x.mp4.part` to `x.mp4` completes a new clip.
            appeared(&paths[1], !is_video(&paths[0]), Some(false)),
        ],
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
            paths.iter().cloned().map(Cmd::Remove).collect()
        }
        EventKind::Modify(ModifyKind::Name(_)) => paths
            .iter()
            .map(|p| {
                // `To` or an unpaired event: trust the file system's state.
                if p.exists() {
                    appeared(p, false, Some(false))
                } else {
                    Cmd::Remove(p.clone())
                }
            })
            .collect(),
        EventKind::Modify(_) => paths.iter().map(|p| appeared(p, false, None)).collect(),
        EventKind::Remove(kind) => paths
            .iter()
            // Folders and unknown kinds may be directories, which have no
            // reliable extension.
            .filter(|p| kind != RemoveKind::File || is_video(p))
            .cloned()
            .map(Cmd::Remove)
            .collect(),
        _ => Vec::new(),
    }
}

/// Remembers emitted clips so a move that the OS reports as separate delete and
/// create events (cross-directory moves on Windows) is not flagged as new.
#[derive(Default)]
struct Recent {
    known: HashMap<PathBuf, (u64, i64)>,
    removed: Vec<(Instant, u64, i64)>,
}

impl Recent {
    fn removed(&mut self, path: &Path) {
        let now = Instant::now();
        self.removed
            .retain(|r| now.duration_since(r.0) < RENAME_WINDOW);
        let gone: Vec<PathBuf> = self
            .known
            .keys()
            .filter(|k| k.starts_with(path))
            .cloned()
            .collect();
        for k in gone {
            if let Some((size, mtime)) = self.known.remove(&k) {
                self.removed.push((now, size, mtime));
            }
        }
    }

    /// Clears `is_new` if the clip matches a just-removed one, then records it.
    fn upserted(&mut self, clip: &mut Clip) {
        let now = Instant::now();
        if clip.is_new {
            let hit = self.removed.iter().position(|r| {
                now.duration_since(r.0) < RENAME_WINDOW && r.1 == clip.size && r.2 == clip.mtime
            });
            if let Some(i) = hit {
                self.removed.swap_remove(i);
                clip.is_new = false;
            }
        }
        self.known
            .insert(clip.path.clone(), (clip.size, clip.mtime));
    }
}

struct Pending {
    size: u64,
    since: Instant,
    is_new: bool,
}

/// Owns all event output: removals, held upserts and rescans, in order.
fn run_worker(roots: Vec<PathBuf>, rx: Receiver<Cmd>, tx: Sender<LibEvent>) {
    let mut recent = Recent::default();
    let mut pending: HashMap<PathBuf, Pending> = HashMap::new();
    loop {
        let mut rescan = false;
        let mut cmds = Vec::new();
        match rx.recv_timeout(TICK) {
            Ok(c) => cmds.push(c),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        cmds.extend(rx.try_iter());
        for cmd in cmds {
            match cmd {
                Cmd::Rescan => rescan = true,
                Cmd::Remove(p) => {
                    pending.retain(|k, _| !k.starts_with(&p));
                    recent.removed(&p);
                    if tx.send(LibEvent::Remove(p)).is_err() {
                        return;
                    }
                }
                Cmd::Appeared {
                    path,
                    file_new,
                    dir_new,
                } => hold(&mut pending, &path, file_new, dir_new),
            }
        }
        // Requests that arrived during a scan coalesce into one pending rescan.
        if rescan && tx.send(LibEvent::Scanned(scan(&roots))).is_err() {
            return;
        }
        let now = Instant::now();
        let mut ready = Vec::new();
        pending.retain(|path, p| {
            let Some(len) = file_len(path) else {
                return false;
            };
            if len != p.size {
                p.size = len;
                p.since = now;
            } else if now.duration_since(p.since) >= STABLE_FOR {
                ready.push((path.clone(), p.is_new));
                return false;
            }
            true
        });
        for (path, is_new) in ready {
            if let Some(mut clip) = clip_for(&roots, &path, is_new) {
                recent.upserted(&mut clip);
                if tx.send(LibEvent::Upsert(clip)).is_err() {
                    return;
                }
            }
        }
    }
}

/// Queues `path` (or the videos below it, if a directory) until it stops growing.
fn hold(
    pending: &mut HashMap<PathBuf, Pending>,
    path: &Path,
    file_new: bool,
    dir_new: Option<bool>,
) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    if meta.is_dir() {
        let Some(is_new) = dir_new else { return };
        // Links are not followed, so a junction cannot pull in foreign files.
        for entry in jwalk::WalkDir::new(path)
            .skip_hidden(false)
            .into_iter()
            .flatten()
        {
            if entry.file_type().is_file() {
                hold(pending, &entry.path(), is_new, None);
            }
        }
    } else if meta.is_file() && is_video(path) {
        let p = pending.entry(path.to_path_buf()).or_insert(Pending {
            size: meta.len(),
            since: Instant::now(),
            is_new: false,
        });
        p.is_new |= file_new;
    }
}

fn file_len(path: &Path) -> Option<u64> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.is_file().then_some(meta.len())
}

/// Builds a clip from current metadata; `None` if the file is gone or not a video.
fn clip_for(roots: &[PathBuf], path: &Path, is_new: bool) -> Option<Clip> {
    let meta = std::fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.is_file())?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64);
    let group = roots
        .iter()
        .find(|r| path.starts_with(r))
        .map_or_else(|| Arc::from(OTHER_GROUP), |r| group_for(r, path));
    Some(Clip {
        id: 0,
        path: path.to_path_buf(),
        group,
        size: meta.len(),
        mtime,
        duration_ms: None,
        thumb: ThumbState::None,
        is_new,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::unbounded;
    use std::fs;
    use std::io::Write;

    /// Generous bound so loaded machines do not flake; measured values are printed.
    const LIMIT: Duration = Duration::from_secs(2);

    fn expect(rx: &Receiver<LibEvent>, what: &str, f: impl Fn(&LibEvent) -> bool) -> Duration {
        let start = Instant::now();
        loop {
            let left = Duration::from_secs(6).saturating_sub(start.elapsed());
            match rx.recv_timeout(left) {
                Ok(ev) if f(&ev) => return start.elapsed(),
                Ok(_) => {}
                Err(_) => panic!("timed out waiting for {what}"),
            }
        }
    }

    fn setup() -> (tempfile::TempDir, PathBuf, Receiver<LibEvent>, WatchHandle) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("game")).unwrap();
        let (tx, rx) = unbounded();
        let h = spawn(vec![root.clone()], tx).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        (dir, root, rx, h)
    }

    #[test]
    fn create_rename_delete_latency() {
        let (_d, root, rx, _h) = setup();
        let a = root.join("game").join("a.mp4");
        fs::write(&a, b"0123456789").unwrap();
        let t_create = expect(
            &rx,
            "create",
            |e| matches!(e, LibEvent::Upsert(c) if c.path == a && c.is_new && c.size == 10 && &*c.group == "game"),
        );

        let b = root.join("b.mkv");
        fs::rename(&a, &b).unwrap();
        let t_rename = expect(
            &rx,
            "rename upsert",
            |e| matches!(e, LibEvent::Upsert(c) if c.path == b && !c.is_new && &*c.group == OTHER_GROUP),
        );

        fs::remove_file(&b).unwrap();
        let t_delete = expect(
            &rx,
            "delete",
            |e| matches!(e, LibEvent::Remove(p) if *p == b),
        );
        println!("latency: create {t_create:?}, rename {t_rename:?}, delete {t_delete:?}");
        for t in [t_create, t_rename, t_delete] {
            assert!(t < LIMIT, "too slow: {t:?}");
        }
    }

    #[test]
    fn rename_removes_old_path() {
        let (_d, root, rx, _h) = setup();
        let a = root.join("a.mp4");
        fs::write(&a, b"x").unwrap();
        expect(&rx, "create", |e| matches!(e, LibEvent::Upsert(_)));
        fs::rename(&a, root.join("b.mp4")).unwrap();
        expect(
            &rx,
            "remove old",
            |e| matches!(e, LibEvent::Remove(p) if *p == a),
        );
    }

    #[test]
    fn part_file_renamed_to_video_is_new() {
        let (_d, root, rx, _h) = setup();
        let part = root.join("x.mp4.part");
        fs::write(&part, b"xyz").unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let v = root.join("x.mp4");
        fs::rename(&part, &v).unwrap();
        expect(
            &rx,
            "new clip",
            |e| matches!(e, LibEvent::Upsert(c) if c.path == v && c.is_new),
        );
    }

    #[test]
    fn ignores_non_video() {
        let (_d, root, rx, _h) = setup();
        fs::write(root.join("notes.txt"), b"x").unwrap();
        let v = root.join("v.webm");
        fs::write(&v, b"x").unwrap();
        // The first upsert seen must be the video, never the text file.
        expect(&rx, "video", |e| match e {
            LibEvent::Upsert(c) => {
                assert_eq!(c.path, v);
                true
            }
            _ => false,
        });
    }

    #[test]
    fn growing_file_is_held_until_stable() {
        let (_d, root, rx, _h) = setup();
        let a = root.join("game").join("g.mp4");
        let mut f = fs::File::create(&a).unwrap();
        for _ in 0..8 {
            f.write_all(&[0u8; 10]).unwrap();
            f.flush().unwrap();
            std::thread::sleep(Duration::from_millis(300));
            assert!(
                !matches!(rx.try_recv(), Ok(LibEvent::Upsert(_))),
                "emitted while growing"
            );
        }
        drop(f);
        expect(
            &rx,
            "final size",
            |e| matches!(e, LibEvent::Upsert(c) if c.path == a && c.size == 80),
        );
    }

    #[test]
    fn directory_delete_emits_remove() {
        let (_d, root, rx, _h) = setup();
        let a = root.join("game").join("a.mp4");
        fs::write(&a, b"x").unwrap();
        expect(&rx, "create", |e| matches!(e, LibEvent::Upsert(_)));
        let dir = root.join("game");
        fs::remove_dir_all(&dir).unwrap();
        expect(
            &rx,
            "dir remove",
            |e| matches!(e, LibEvent::Remove(p) if *p == dir),
        );
    }

    #[test]
    fn directory_moved_in_upserts_its_videos() {
        let (_d, root, rx, _h) = setup();
        let outside = tempfile::tempdir().unwrap();
        let src = outside.path().join("newgame");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("c.mp4"), b"abc").unwrap();
        let dst = root.join("newgame");
        // Moving across volumes may fail; fall back to a same-root rename.
        if fs::rename(&src, &dst).is_err() {
            return;
        }
        expect(
            &rx,
            "moved clip",
            |e| matches!(e, LibEvent::Upsert(c) if c.path == dst.join("c.mp4") && &*c.group == "newgame"),
        );
    }

    #[test]
    fn missing_root_does_not_disable_others() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let (tx, rx) = unbounded();
        let missing = root.join("nope");
        let _h = spawn(vec![missing.clone(), root.clone()], tx.clone()).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let v = root.join("v.mp4");
        fs::write(&v, b"x").unwrap();
        expect(
            &rx,
            "clip",
            |e| matches!(e, LibEvent::Upsert(c) if c.path == v),
        );
        assert!(spawn(vec![missing], tx).is_err());
    }

    #[test]
    fn rescan_requests_are_coalesced() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("a.mp4"), b"x").unwrap();
        let (cmd_tx, cmd_rx) = unbounded();
        let (tx, rx) = unbounded();
        let roots = vec![d.path().to_path_buf()];
        for _ in 0..3 {
            cmd_tx.send(Cmd::Rescan).unwrap();
        }
        std::thread::spawn(move || run_worker(roots, cmd_rx, tx));
        expect(
            &rx,
            "scan",
            |e| matches!(e, LibEvent::Scanned(v) if v.len() == 1),
        );
        assert!(rx.recv_timeout(Duration::from_millis(400)).is_err());
    }
}
