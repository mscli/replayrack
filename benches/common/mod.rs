//! Minimal bench harness: warm-up, timed iterations, min/median/p95, budget check.
#![allow(dead_code)]

use replayrack::model::{Clip, ThumbState};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct Stats {
    pub min: Duration,
    pub median: Duration,
    pub p95: Duration,
}

/// Runs `f` a few times unmeasured, then `iters` times measured.
pub fn measure<T>(warmup: usize, iters: usize, mut f: impl FnMut() -> T) -> Stats {
    for _ in 0..warmup {
        std::hint::black_box(f());
    }
    let mut times: Vec<Duration> = (0..iters)
        .map(|_| {
            let start = Instant::now();
            std::hint::black_box(f());
            start.elapsed()
        })
        .collect();
    times.sort();
    Stats {
        min: times[0],
        median: times[times.len() / 2],
        p95: times[(times.len() * 95 / 100).min(times.len() - 1)],
    }
}

/// Collects budget results and turns them into the process exit code.
/// Budgets only fail the run when `REPLAYRACK_BENCH_ENFORCE=1`; otherwise they warn.
#[derive(Default)]
pub struct Report {
    failed: bool,
}

/// Prints a skip notice for a bench whose implementation is still a stub.
pub fn skip(bench: &str) -> ExitCode {
    println!("SKIP: {bench} not implemented yet");
    ExitCode::SUCCESS
}

impl Report {
    pub fn check(&mut self, name: &str, stats: &Stats, budget_ms: u64) {
        let budget = Duration::from_millis(budget_ms);
        let ok = stats.median <= budget;
        self.failed |= !ok;
        println!(
            "{name:<28} min {:>9.3?}  median {:>9.3?}  p95 {:>9.3?}  budget {budget_ms} ms  {}",
            stats.min,
            stats.median,
            stats.p95,
            if ok { "ok" } else { "over budget" }
        );
    }

    pub fn finish(self) -> ExitCode {
        if self.failed && std::env::var_os("REPLAYRACK_BENCH_ENFORCE").is_some_and(|v| v == "1") {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        }
    }
}

/// In-memory clips spread over ~40 groups plus some ungrouped ones.
pub fn make_clips(n: usize) -> Vec<Clip> {
    let groups: Vec<Arc<str>> = (0..40)
        .map(|g| Arc::from(format!("Game {g:02} {}", GAMES[g % GAMES.len()])))
        .collect();
    (0..n)
        .map(|i| {
            let group = if i % 25 == 0 {
                Arc::from("Other")
            } else {
                groups[i % groups.len()].clone()
            };
            Clip {
                id: i as u32 + 1,
                path: PathBuf::from(format!(
                    "/clips/{group}/{} clip {i}.mp4",
                    GAMES[i % GAMES.len()]
                )),
                group,
                size: 1_000_000 + i as u64,
                mtime: 1_700_000_000 + i as i64 * 60,
                duration_ms: (i % 3 == 0).then_some(30_000 + i as u32),
                thumb: ThumbState::None,
                is_new: i % 50 == 0,
            }
        })
        .collect()
}

const GAMES: &[&str] = &["Overwatch", "CS2", "Valorant", "Apex", "Rocket League"];
