//! Task 3: duration metadata and thumbnails, produced on a worker pool;
//! hover-scrub strips (`preview`), generated on demand.

pub mod meta;
pub mod preview;
pub mod process;
pub mod thumbs;

/// ffmpeg and ffprobe: the Linux implementation, and the fallback on Windows
/// for clips the shell cannot read (such as HEVC without Microsoft's extension).
pub mod ffmpeg;
#[cfg(windows)]
pub mod win;

#[cfg(target_os = "linux")]
use ffmpeg as platform;
#[cfg(windows)]
use win as platform;

use crate::model::{LibEvent, ThumbState};
use crossbeam_channel::Sender;
use meta::Lookup;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

/// What a worker needs to know about a clip.
#[derive(Debug, Clone)]
pub struct Job {
    pub id: u32,
    pub path: PathBuf,
    pub size: u64,
    pub mtime: i64,
    pub need_meta: bool,
    pub need_thumb: bool,
}

/// Pending jobs in processing order, at most one per id. A request for an id
/// that a worker is busy with is held until that job finishes.
#[derive(Debug, Default)]
struct Queue {
    order: VecDeque<u32>,
    jobs: HashMap<u32, Job>,
    in_flight: HashSet<u32>,
    held: HashMap<u32, Job>,
    /// (id, size, mtime) whose duration lookup failed; not probed again.
    failed_meta: HashSet<(u32, u64, i64)>,
    stop: bool,
}

/// Replaces `old` with the newer `job`, keeping what either of them needs.
fn merge(old: &mut Job, job: Job) {
    let (meta, thumb) = (old.need_meta, old.need_thumb);
    *old = job;
    old.need_meta |= meta;
    old.need_thumb |= thumb;
}

impl Queue {
    fn push(&mut self, job: Job) {
        if self.in_flight.contains(&job.id) {
            match self.held.get_mut(&job.id) {
                Some(old) => merge(old, job),
                None => {
                    self.held.insert(job.id, job);
                }
            }
            return;
        }
        match self.jobs.get_mut(&job.id) {
            Some(old) => merge(old, job),
            None => {
                self.order.push_back(job.id);
                self.jobs.insert(job.id, job);
            }
        }
    }

    fn prioritize(&mut self, ids: &[u32]) {
        let ids: Vec<u32> = {
            let mut seen = HashSet::new();
            ids.iter()
                .copied()
                .filter(|id| self.jobs.contains_key(id) && seen.insert(*id))
                .collect()
        };
        if ids.is_empty() {
            return;
        }
        let set: HashSet<u32> = ids.iter().copied().collect();
        self.order.retain(|id| !set.contains(id));
        for &id in ids.iter().rev() {
            self.order.push_front(id);
        }
    }

    /// Takes the next job and marks its id as in flight.
    fn pop(&mut self) -> Option<Job> {
        while let Some(id) = self.order.pop_front() {
            if let Some(job) = self.jobs.remove(&id) {
                self.in_flight.insert(id);
                return Some(job);
            }
        }
        None
    }

    /// Ends the job for `id`, queueing a request held meanwhile. Returns true if one was.
    fn finish(&mut self, id: u32) -> bool {
        self.in_flight.remove(&id);
        let held = self.held.remove(&id);
        let requeued = held.is_some();
        if let Some(job) = held {
            self.push(job);
        }
        requeued
    }
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Blocks until a job is available; `None` once stopped.
    fn next(&self) -> Option<Job> {
        let mut q = self.lock();
        loop {
            if q.stop {
                return None;
            }
            if let Some(job) = q.pop() {
                return Some(job);
            }
            q = self.ready.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn finish(&self, id: u32) {
        if self.lock().finish(id) {
            self.ready.notify_one();
        }
    }
}

/// Worker pool. Results arrive as `LibEvent::Meta` and `LibEvent::Thumb`.
/// Dropping it stops the workers after their current job without waiting
/// for them, so a stuck lookup cannot block shutdown.
pub struct MediaWorkers {
    shared: Arc<Shared>,
}

impl MediaWorkers {
    /// `thumb_dir` holds the WebP cache.
    pub fn new(thumb_dir: PathBuf, tx: Sender<LibEvent>) -> Self {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        let count = (cores / 2).clamp(1, 4);
        let shared = Arc::new(Shared::default());
        for i in 0..count {
            let (shared, dir, tx) = (shared.clone(), thumb_dir.clone(), tx.clone());
            std::thread::Builder::new()
                .name(format!("media-{i}"))
                .spawn(move || worker(&shared, &dir, &tx))
                .expect("spawn media worker");
        }
        Self { shared }
    }

    /// Queues jobs (deduplicated by id).
    pub fn request(&self, jobs: Vec<Job>) {
        let mut q = self.shared.lock();
        for job in jobs.into_iter().filter(|j| j.need_meta || j.need_thumb) {
            q.push(job);
        }
        drop(q);
        self.shared.ready.notify_all();
    }

    /// Moves these ids to the front of the queue (the visible clips).
    pub fn prioritize(&self, ids: &[u32]) {
        self.shared.lock().prioritize(ids);
    }
}

impl Drop for MediaWorkers {
    fn drop(&mut self) {
        self.shared.lock().stop = true;
        self.shared.ready.notify_all();
    }
}

fn worker(shared: &Shared, dir: &Path, tx: &Sender<LibEvent>) {
    let _guard = platform::init_thread();
    let _ = std::fs::create_dir_all(dir);
    while let Some(job) = shared.next() {
        let key = (job.id, job.size, job.mtime);
        let mut duration = if shared.lock().failed_meta.contains(&key) {
            Lookup::Failed
        } else {
            Lookup::NotTried
        };
        if job.need_meta && duration == Lookup::NotTried {
            duration = match meta::duration_ms(&job.path) {
                Some(duration_ms) => {
                    let _ = tx.send(LibEvent::Meta {
                        id: job.id,
                        duration_ms,
                    });
                    Lookup::Found(duration_ms)
                }
                None => {
                    shared.lock().failed_meta.insert(key);
                    Lookup::Failed
                }
            };
        }
        if job.need_thumb {
            let state = match thumbs::thumbnail(dir, &job, duration) {
                Some(path) => ThumbState::Ready(path),
                None => ThumbState::Failed,
            };
            let _ = tx.send(LibEvent::Thumb { id: job.id, state });
        }
        shared.finish(job.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn job(id: u32, meta: bool, thumb: bool) -> Job {
        Job {
            id,
            path: PathBuf::from(format!("clip{id}.mp4")),
            size: 1,
            mtime: 1,
            need_meta: meta,
            need_thumb: thumb,
        }
    }

    fn drain(q: &mut Queue) -> Vec<u32> {
        let mut ids = Vec::new();
        while let Some(j) = q.pop() {
            q.finish(j.id);
            ids.push(j.id);
        }
        ids
    }

    #[test]
    fn dedup_merges_needs() {
        let mut q = Queue::default();
        q.push(job(1, true, false));
        q.push(job(2, true, true));
        q.push(job(1, false, true));
        let jobs: Vec<Job> = std::iter::from_fn(|| q.pop()).collect();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].id, 1);
        assert!(jobs[0].need_meta && jobs[0].need_thumb);
        assert!(q.pop().is_none());
    }

    #[test]
    fn prioritize_moves_ids_to_front_in_order() {
        let mut q = Queue::default();
        for id in 1..=6 {
            q.push(job(id, true, true));
        }
        q.prioritize(&[5, 99, 3, 5]);
        assert_eq!(drain(&mut q), [5, 3, 1, 2, 4, 6]);

        for id in 1..=3 {
            q.push(job(id, true, true));
        }
        q.prioritize(&[3]);
        q.prioritize(&[2]);
        assert_eq!(drain(&mut q), [2, 3, 1]);
    }

    #[test]
    fn in_flight_requests_are_held_until_finished() {
        let mut q = Queue::default();
        q.push(job(1, true, false));
        q.push(job(2, true, true));
        assert_eq!(q.pop().unwrap().id, 1);
        q.push(job(1, false, true));
        q.push(job(1, true, false));
        q.prioritize(&[1]);
        assert_eq!(q.pop().unwrap().id, 2);
        assert!(q.pop().is_none());
        assert!(!q.finish(2));
        assert!(q.finish(1));
        let again = q.pop().unwrap();
        assert_eq!(again.id, 1);
        assert!(again.need_meta && again.need_thumb);
        assert!(!q.finish(1));
        assert!(q.pop().is_none());
    }

    #[test]
    fn failed_duration_is_not_probed_again() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = crossbeam_channel::unbounded();
        let workers = MediaWorkers::new(dir.path().to_path_buf(), tx);
        let mut missing = job(7, true, true);
        missing.path = dir.path().join("missing.mp4");
        workers.request(vec![missing.clone(), job(8, false, false)]);
        let failed = LibEvent::Thumb {
            id: 7,
            state: ThumbState::Failed,
        };
        assert_eq!(rx.recv_timeout(Duration::from_secs(30)).unwrap(), failed);
        assert!(workers.shared.lock().failed_meta.contains(&(7, 1, 1)));

        // A known failure sends no Meta and skips the lookup.
        workers.request(vec![missing]);
        assert_eq!(rx.recv_timeout(Duration::from_secs(30)).unwrap(), failed);
        drop(workers);
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_err());
    }

    #[test]
    fn cached_thumbnail_is_reused() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = crossbeam_channel::unbounded();
        let cached = job(3, false, true);
        let path = thumbs::cache_path(dir.path(), &cached);
        thumbs::save_webp(&image::RgbImage::new(320, 180), &path).unwrap();
        let workers = MediaWorkers::new(dir.path().to_path_buf(), tx);
        workers.request(vec![cached]);
        let event = rx.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(
            event,
            LibEvent::Thumb {
                id: 3,
                state: ThumbState::Ready(path)
            }
        );
    }
}
