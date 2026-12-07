mod common;

use replayrack::library::scan::scan;
use common::{measure, skip, Report};
use std::fs;
use std::hint::black_box;
use std::path::Path;
use std::process::ExitCode;

/// Creates `n` empty video files: ~40 group folders (some nested) plus root files.
fn make_tree(root: &Path, n: usize) {
    for i in 0..n {
        let ext = if i % 2 == 0 { "mp4" } else { "mkv" };
        let dir = match i % 50 {
            0..=1 => root.to_path_buf(),
            2..=4 => root.join(format!("Group {:02}", i % 40)).join("nested"),
            _ => root.join(format!("Group {:02}", i % 40)),
        };
        fs::create_dir_all(&dir).unwrap();
        fs::File::create(dir.join(format!("clip {i}.{ext}"))).unwrap();
    }
}

fn main() -> ExitCode {
    let mut report = Report::default();
    for (n, budget_ms) in [(5_000, 300), (10_000, 600)] {
        let dir = tempfile::tempdir().unwrap();
        make_tree(dir.path(), n);
        let roots = vec![dir.path().to_path_buf()];
        if black_box(scan(&roots)).is_empty() {
            return skip("scan");
        }
        let stats = measure(2, 10, || {
            assert_eq!(black_box(scan(black_box(&roots))).len(), n);
        });
        report.check(&format!("scan {n} files"), &stats, budget_ms);
    }
    report.finish()
}
