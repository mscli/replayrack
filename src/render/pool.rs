//! A small fixed pool of render threads that sleep on a condition variable when
//! idle (no spinning), so an idle or lightly loaded window costs no CPU.
//!
//! ```text
//! let pool = Pool::new(3);              // 3 workers + the calling thread
//! pool.run(tasks, &|i| work(i));        // returns when every task is done
//! ```

use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

/// A task function with its lifetime erased; only dereferenced inside `run`.
#[derive(Clone, Copy)]
struct Job(*const (dyn Fn(usize) + Sync));

// SAFETY: the pointee is `Sync`, and `run` keeps it alive until every worker has
// stopped using it.
unsafe impl Send for Job {}

struct State {
    job: Option<Job>,
    tasks: usize,
    generation: u64,
    /// Workers that have not finished the current generation.
    busy: usize,
    /// A task panicked on a worker during the current generation.
    panicked: bool,
    exit: bool,
}

struct Shared {
    state: Mutex<State>,
    start: Condvar,
    done: Condvar,
    next: AtomicUsize,
}

pub struct Pool {
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
}

impl Pool {
    /// A pool with `workers` background threads (0: everything runs on the caller).
    pub fn new(workers: usize) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                job: None,
                tasks: 0,
                generation: 0,
                busy: 0,
                panicked: false,
                exit: false,
            }),
            start: Condvar::new(),
            done: Condvar::new(),
            next: AtomicUsize::new(0),
        });
        let workers = (0..workers)
            .map(|i| {
                let shared = shared.clone();
                std::thread::Builder::new()
                    .name(format!("render-{i}"))
                    .spawn(move || worker(&shared))
                    .expect("spawn render thread")
            })
            .collect();
        Self { shared, workers }
    }

    /// Runs `f(0)` .. `f(tasks - 1)` across the pool and the calling thread.
    pub fn run(&self, tasks: usize, f: &(dyn Fn(usize) + Sync)) {
        if self.workers.is_empty() || tasks <= 1 {
            (0..tasks).for_each(f);
            return;
        }
        // SAFETY: only the lifetime is erased; see `Job`.
        let job: *const (dyn Fn(usize) + Sync + 'static) = unsafe { std::mem::transmute(f) };
        let s = &self.shared;
        s.next.store(0, Ordering::Relaxed);
        {
            let mut st = s.state.lock().unwrap_or_else(|e| e.into_inner());
            st.job = Some(Job(job));
            st.tasks = tasks;
            st.generation += 1;
            st.busy = self.workers.len();
        }
        s.start.notify_all();
        // A panicking task must neither hang the caller nor end `run` (which frees `f`
        // and the data it borrows) while workers still use it.
        let caller = catch_unwind(AssertUnwindSafe(|| drain(s, tasks, f)));
        let mut st = s.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.busy > 0 {
            st = s.done.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.job = None;
        let worker_panicked = std::mem::take(&mut st.panicked);
        drop(st);
        if let Err(payload) = caller {
            resume_unwind(payload);
        }
        if worker_panicked {
            panic!("a render task panicked");
        }
    }
}

/// Takes tasks until none are left.
fn drain(s: &Shared, tasks: usize, f: &(dyn Fn(usize) + Sync)) {
    loop {
        let i = s.next.fetch_add(1, Ordering::Relaxed);
        if i >= tasks {
            return;
        }
        f(i);
    }
}

fn worker(s: &Shared) {
    let mut seen = 0;
    loop {
        let (job, tasks) = {
            let mut st = s.state.lock().unwrap_or_else(|e| e.into_inner());
            while st.generation == seen && !st.exit {
                st = s.start.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if st.exit {
                return;
            }
            seen = st.generation;
            (st.job, st.tasks)
        };
        let panicked = job.is_some_and(|Job(f)| {
            // SAFETY: `run` waits for `busy == 0` before returning, so `f` is alive.
            catch_unwind(AssertUnwindSafe(|| drain(s, tasks, unsafe { &*f }))).is_err()
        });
        let mut st = s.state.lock().unwrap_or_else(|e| e.into_inner());
        st.panicked |= panicked;
        st.busy -= 1;
        if st.busy == 0 {
            s.done.notify_one();
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .exit = true;
        self.shared.start.notify_all();
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}

/// Default worker count: about half the physical cores (assuming two hardware
/// threads per core), at most 3 workers plus the UI thread.
/// `REPLAYRACK_RENDER_THREADS` overrides the total thread count.
pub fn default_workers() -> usize {
    if let Some(n) = std::env::var("REPLAYRACK_RENDER_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    {
        return n.max(1) - 1;
    }
    let logical = std::thread::available_parallelism().map_or(1, |n| n.get());
    (logical / 4).clamp(1, 4) - 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_every_task_once() {
        for workers in [0, 1, 3] {
            let pool = Pool::new(workers);
            for tasks in [0, 1, 5, 100] {
                let hits: Vec<AtomicUsize> = (0..tasks).map(|_| AtomicUsize::new(0)).collect();
                pool.run(tasks, &|i| {
                    hits[i].fetch_add(1, Ordering::Relaxed);
                });
                assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == 1));
            }
        }
    }

    #[test]
    fn panicking_task_is_reported_and_the_pool_keeps_working() {
        let pool = Pool::new(3);
        for bad in [0, 7] {
            let result = catch_unwind(AssertUnwindSafe(|| {
                pool.run(16, &|i| assert_ne!(i, bad, "task {i} failed"));
            }));
            assert!(result.is_err());
        }
        let hits = AtomicUsize::new(0);
        pool.run(16, &|_| {
            hits.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(hits.load(Ordering::Relaxed), 16);
    }
}
