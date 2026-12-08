//! Task 6: fuzzy search and sorting; builds `View`.

use super::{GroupView, View};
use crate::config::SortKey;
use crate::model::{Clip, OTHER_GROUP};
use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

struct Scratch {
    matcher: Matcher,
    haystack: String,
    buf: Vec<char>,
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch {
        matcher: Matcher::new(Config::DEFAULT),
        haystack: String::new(),
        buf: Vec::new(),
    });
}

fn file_name(clip: &Clip) -> std::borrow::Cow<'_, str> {
    clip.path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default()
}

/// Splits off the leading run of ASCII digits (or non-digits) from `s`.
fn split_run(s: &str) -> (&str, &str) {
    let digit = s.starts_with(|c: char| c.is_ascii_digit());
    let end = s
        .find(|c: char| c.is_ascii_digit() != digit)
        .unwrap_or(s.len());
    s.split_at(end)
}

/// Case-insensitive comparison that orders digit runs by numeric value.
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a, b);
    while !a.is_empty() && !b.is_empty() {
        let ((ra, rest_a), (rb, rest_b)) = (split_run(a), split_run(b));
        let ord = if ra.starts_with(|c: char| c.is_ascii_digit())
            && rb.starts_with(|c: char| c.is_ascii_digit())
        {
            let (ta, tb) = (ra.trim_start_matches('0'), rb.trim_start_matches('0'));
            ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb))
        } else {
            ra.chars()
                .flat_map(char::to_lowercase)
                .cmp(rb.chars().flat_map(char::to_lowercase))
        };
        if ord != Ordering::Equal {
            return ord;
        }
        (a, b) = (rest_a, rest_b);
    }
    a.len().cmp(&b.len())
}

/// Orders `None` last regardless of direction.
fn cmp_opt<T: Ord>(a: Option<T>, b: Option<T>, desc: bool) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) if desc => b.cmp(&a),
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Compares clips `a` and `b` whose file names are `na` and `nb`.
fn compare(a: &Clip, na: &str, b: &Clip, nb: &str, sort: SortKey) -> Ordering {
    let primary = match sort {
        SortKey::DateDesc => b.mtime.cmp(&a.mtime),
        SortKey::DateAsc => a.mtime.cmp(&b.mtime),
        SortKey::NameAsc => natural_cmp(na, nb),
        SortKey::NameDesc => natural_cmp(nb, na),
        SortKey::SizeDesc => b.size.cmp(&a.size),
        SortKey::SizeAsc => a.size.cmp(&b.size),
        SortKey::DurationDesc => cmp_opt(a.duration_ms, b.duration_ms, true),
        SortKey::DurationAsc => cmp_opt(a.duration_ms, b.duration_ms, false),
    };
    primary
        .then_with(|| natural_cmp(na, nb))
        .then(a.id.cmp(&b.id))
}

/// Filters `clips` by a fuzzy `query` over file and group names (empty matches all)
/// and, with `only`, to those ids; sorts within each group by `sort`. Groups are
/// ordered by name, "Other" last.
pub fn build_view(
    clips: &[Clip],
    query: &str,
    sort: SortKey,
    only: Option<&std::collections::HashSet<u32>>,
) -> View {
    let query = query.trim();
    let pattern = (!query.is_empty()).then(|| {
        Pattern::new(
            query,
            CaseMatching::Ignore,
            Normalization::Smart,
            AtomKind::Fuzzy,
        )
    });

    let names: Vec<_> = clips.iter().map(file_name).collect();
    let mut by_group: HashMap<&Arc<str>, Vec<usize>> = HashMap::new();
    SCRATCH.with(|s| {
        let s = &mut *s.borrow_mut();
        for (pos, clip) in clips.iter().enumerate() {
            if only.is_some_and(|ids| !ids.contains(&clip.id)) {
                continue;
            }
            if let Some(p) = &pattern {
                s.haystack.clear();
                s.haystack.push_str(&clip.group);
                s.haystack.push('/');
                s.haystack.push_str(&file_name(clip));
                let hay = Utf32Str::new(&s.haystack, &mut s.buf);
                if p.score(hay, &mut s.matcher).is_none() {
                    continue;
                }
            }
            by_group.entry(&clip.group).or_default().push(pos);
        }
    });

    let mut groups: Vec<GroupView> = by_group
        .into_iter()
        .map(|(name, mut items)| {
            items.sort_by(|&a, &b| compare(&clips[a], &names[a], &clips[b], &names[b], sort));
            GroupView {
                name: name.clone(),
                items,
            }
        })
        .collect();
    // By date, groups follow their first clip (the newest, or the oldest), so the
    // game just recorded comes first. Otherwise they are alphabetical, "Other" last.
    let first = |g: &GroupView| clips[g.items[0]].mtime;
    groups.sort_by(|a, b| {
        let other = |g: &GroupView| &*g.name == OTHER_GROUP;
        let by_date = match sort {
            SortKey::DateDesc => first(b).cmp(&first(a)),
            SortKey::DateAsc => first(a).cmp(&first(b)),
            _ => other(a).cmp(&other(b)),
        };
        by_date
            .then_with(|| natural_cmp(&a.name, &b.name))
            .then_with(|| a.name.cmp(&b.name))
    });
    View { groups }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ThumbState;

    fn clip(id: u32, group: &str, name: &str, size: u64, mtime: i64, dur: Option<u32>) -> Clip {
        Clip {
            id,
            path: format!("/lib/{group}/{name}").into(),
            group: group.into(),
            size,
            mtime,
            duration_ms: dur,
            thumb: ThumbState::None,
            is_new: false,
        }
    }

    fn ids(clips: &[Clip], v: &View, g: usize) -> Vec<u32> {
        v.groups[g].items.iter().map(|&i| clips[i].id).collect()
    }

    fn sample() -> Vec<Clip> {
        vec![
            clip(1, "Other", "x.mp4", 1, 1, None),
            clip(2, "zeta", "b.mp4", 20, 5, Some(100)),
            clip(3, "Alpha", "a10.mp4", 10, 9, None),
            clip(4, "alpha2", "a2.mp4", 30, 1, Some(300)),
            clip(5, "zeta", "A.mp4", 5, 7, Some(50)),
        ]
    }

    #[test]
    fn groups_ordered_other_last() {
        let c = sample();
        let v = build_view(&c, "", SortKey::NameAsc, None);
        let n: Vec<&str> = v.groups.iter().map(|g| &*g.name).collect();
        assert_eq!(n, ["Alpha", "alpha2", "zeta", "Other"]);
    }

    #[test]
    fn sorts_within_group() {
        let c = sample();
        // The "zeta" group, wherever the sort puts it.
        let at = |s| {
            let v = build_view(&c, "", s, None);
            let g = v.groups.iter().position(|g| &*g.name == "zeta").unwrap();
            ids(&c, &v, g)
        };
        assert_eq!(at(SortKey::NameAsc), [5, 2]);
        assert_eq!(at(SortKey::NameDesc), [2, 5]);
        assert_eq!(at(SortKey::DateDesc), [5, 2]);
        assert_eq!(at(SortKey::DateAsc), [2, 5]);
        assert_eq!(at(SortKey::SizeDesc), [2, 5]);
        assert_eq!(at(SortKey::SizeAsc), [5, 2]);
    }

    #[test]
    fn natural_name_order() {
        assert_eq!(natural_cmp("a2.mp4", "a10.mp4"), Ordering::Less);
        assert_eq!(natural_cmp("A.mp4", "b.mp4"), Ordering::Less);
        assert_eq!(natural_cmp("a", "a"), Ordering::Equal);
        assert_eq!(natural_cmp("a", "a1"), Ordering::Less);
    }

    #[test]
    fn duration_none_last_both_directions() {
        let c = vec![
            clip(1, "g", "a.mp4", 1, 1, None),
            clip(2, "g", "b.mp4", 1, 1, Some(5)),
            clip(3, "g", "c.mp4", 1, 1, Some(9)),
        ];
        let at = |s| ids(&c, &build_view(&c, "", s, None), 0);
        assert_eq!(at(SortKey::DurationDesc), [3, 2, 1]);
        assert_eq!(at(SortKey::DurationAsc), [2, 3, 1]);
    }

    #[test]
    fn query_filters_and_keeps_sort() {
        let c = sample();
        let v = build_view(&c, "zeta", SortKey::NameAsc, None);
        assert_eq!(v.groups.len(), 1);
        assert_eq!(ids(&c, &v, 0), [5, 2]);
        let v = build_view(&c, "ZETA/a", SortKey::NameAsc, None);
        assert_eq!(ids(&c, &v, 0), [5]);
        assert!(build_view(&c, "qqqq", SortKey::NameAsc, None)
            .groups
            .is_empty());
    }

    #[test]
    #[ignore = "timing; run with --release -- --ignored --nocapture"]
    fn fuzzy_10k_timing() {
        let c: Vec<Clip> = (0..10_000u32)
            .map(|i| {
                clip(
                    i,
                    &format!("Game {}", i % 40),
                    &format!("clip_{i}_highlight_{}.mp4", i * 7 % 1000),
                    u64::from(i),
                    i64::from(i),
                    Some(i),
                )
            })
            .collect();
        build_view(&c, "g1", SortKey::DateDesc, None);
        let cases = [
            ("", SortKey::DateDesc),
            ("", SortKey::NameAsc),
            ("g", SortKey::NameAsc),
            ("gm 1", SortKey::DateDesc),
            ("clip hl 77", SortKey::NameDesc),
            ("highlight_9", SortKey::SizeAsc),
        ];
        let mut worst = std::time::Duration::ZERO;
        for (q, sort) in cases {
            let t = std::time::Instant::now();
            for _ in 0..5 {
                std::hint::black_box(build_view(&c, q, sort, None));
            }
            let d = t.elapsed() / 5;
            println!("10k clips, query {q:?}, {sort:?}: {d:?}");
            worst = worst.max(d);
        }
        assert!(worst.as_millis() < 5, "too slow: {worst:?}");
    }

    #[test]
    fn date_sort_orders_groups_by_their_first_clip() {
        let c = vec![
            clip(1, "Abiotic Factor", "a.mp4", 1, 10, None),
            clip(2, "Overwatch", "a.mp4", 1, 5, None),
            clip(3, "Overwatch", "b.mp4", 1, 30, None),
            clip(4, "Other", "a.mp4", 1, 20, None),
        ];
        let names = |s| {
            build_view(&c, "", s, None)
                .groups
                .iter()
                .map(|g| g.name.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(SortKey::DateDesc),
            ["Overwatch", "Other", "Abiotic Factor"]
        );
        assert_eq!(
            names(SortKey::DateAsc),
            ["Overwatch", "Abiotic Factor", "Other"]
        );
        assert_eq!(
            names(SortKey::NameAsc),
            ["Abiotic Factor", "Overwatch", "Other"]
        );
    }

    #[test]
    fn group_names_natural_order() {
        let c = vec![
            clip(1, "Game 10", "a.mp4", 1, 1, None),
            clip(2, "game 2", "a.mp4", 1, 1, None),
            clip(3, "Other", "a.mp4", 1, 1, None),
            clip(4, "Game 1", "a.mp4", 1, 1, None),
        ];
        let v = build_view(&c, "", SortKey::NameAsc, None);
        let n: Vec<&str> = v.groups.iter().map(|g| &*g.name).collect();
        assert_eq!(n, ["Game 1", "game 2", "Game 10", "Other"]);
    }

    #[test]
    fn only_the_given_clips() {
        let c = vec![
            clip(1, "A", "a.mp4", 1, 1, None),
            clip(2, "A", "b.mp4", 1, 1, None),
            clip(3, "B", "c.mp4", 1, 1, None),
        ];
        let only: std::collections::HashSet<u32> = [2].into();
        let v = build_view(&c, "", SortKey::NameAsc, Some(&only));
        assert_eq!(v.groups.len(), 1);
        assert_eq!(ids(&c, &v, 0), [2]);
        assert!(build_view(&c, "c.mp4", SortKey::NameAsc, Some(&only))
            .groups
            .is_empty());
    }
}
