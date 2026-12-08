mod common;

use common::{make_clips, measure, skip, Report};
use replayrack::config::SortKey;
use replayrack::ui::search::build_view;
use replayrack::ui::View;
use std::hint::black_box;
use std::process::ExitCode;

const N: usize = 10_000;

fn total(view: &View) -> usize {
    view.groups.iter().map(|g| g.items.len()).sum()
}

fn main() -> ExitCode {
    let mut report = Report::default();
    let clips = make_clips(N);
    if black_box(build_view(&clips, "", SortKey::DateDesc, None))
        .groups
        .is_empty()
    {
        return skip("search");
    }
    let cases = [
        ("", SortKey::DateDesc),
        ("", SortKey::NameAsc),
        ("ov", SortKey::DateDesc),
        ("overwatch", SortKey::DateDesc),
        ("overwatch", SortKey::NameAsc),
        ("cs2 clip 12", SortKey::DateDesc),
    ];
    for (query, sort) in cases {
        let stats = measure(5, 50, || {
            let view = black_box(build_view(black_box(&clips), black_box(query), sort, None));
            assert!(!view.groups.is_empty());
            if query.is_empty() {
                assert_eq!(total(&view), N);
            }
        });
        report.check(&format!("search {query:?} {sort:?}"), &stats, 5);
    }
    report.finish()
}
