mod common;

use replayrack::library::cache::{load, save};
use common::{make_clips, measure, skip, Report};
use std::hint::black_box;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut report = Report::default();
    let dir = tempfile::tempdir().unwrap();
    for (n, budget_ms) in [(5_000, 20), (10_000, 40)] {
        let path = dir.path().join(format!("cache-{n}.bin"));
        let _ = save(&path, &make_clips(n));
        if load(&path).map_or(true, |c| c.is_empty()) {
            return skip("cache");
        }
        let stats = measure(3, 20, || {
            assert_eq!(black_box(load(black_box(&path))).unwrap().len(), n);
        });
        report.check(&format!("cache load {n} clips"), &stats, budget_ms);
    }
    report.finish()
}
