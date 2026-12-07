//! Recursive parallel scan of the library roots.

use crate::model::{is_video, Clip, ThumbState, OTHER_GROUP};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

/// Scans all roots recursively and returns every video file. Ids are 0;
/// `Index` assigns them.
pub fn scan(roots: &[PathBuf]) -> Vec<Clip> {
    let mut groups: HashMap<Arc<str>, ()> = HashMap::new();
    let mut out = Vec::new();
    for root in roots {
        for entry in jwalk::WalkDir::new(root)
            .skip_hidden(false)
            .into_iter()
            .flatten()
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if !is_video(&path) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs() as i64);
            let group = intern(&mut groups, group_for(root, &path));
            out.push(Clip {
                id: 0,
                path,
                group,
                size: meta.len(),
                mtime,
                duration_ms: None,
                thumb: ThumbState::None,
                is_new: false,
            });
        }
    }
    out
}

/// Returns the shared `Arc` for `g`, inserting it on first sight.
pub(crate) fn intern(set: &mut HashMap<Arc<str>, ()>, g: Arc<str>) -> Arc<str> {
    if let Some((k, _)) = set.get_key_value(&g) {
        return k.clone();
    }
    set.insert(g.clone(), ());
    g
}

/// Group name for `path` under `root`: the first subfolder, else "Other".
pub fn group_for(root: &Path, path: &Path) -> Arc<str> {
    let first = path.strip_prefix(root).ok().and_then(|rel| {
        let mut comps = rel.components();
        let first = comps.next()?;
        // A file directly in the root has no further component.
        comps.next()?;
        first.as_os_str().to_str()
    });
    Arc::from(first.unwrap_or(OTHER_GROUP))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn grouping() {
        let root = Path::new("/lib");
        assert_eq!(&*group_for(root, Path::new("/lib/a.mp4")), "Other");
        assert_eq!(&*group_for(root, Path::new("/lib/Game/a.mp4")), "Game");
        assert_eq!(&*group_for(root, Path::new("/lib/Game/x/y/a.mp4")), "Game");
        assert_eq!(&*group_for(root, Path::new("/elsewhere/a.mp4")), "Other");
    }

    #[test]
    fn scan_filters_and_interns() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        fs::create_dir_all(r.join("G/deep/er")).unwrap();
        fs::write(r.join("top.MP4"), b"x").unwrap();
        fs::write(r.join("G/a.mkv"), b"xy").unwrap();
        fs::write(r.join("G/deep/er/b.WebM"), b"xyz").unwrap();
        fs::write(r.join("G/notes.txt"), b"n").unwrap();
        let mut clips = scan(&[r.to_path_buf()]);
        clips.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(clips.len(), 3);
        let by = |n: &str| clips.iter().find(|c| c.path.ends_with(n)).unwrap();
        assert_eq!(&*by("top.MP4").group, "Other");
        assert_eq!(by("b.WebM").size, 3);
        assert!(Arc::ptr_eq(&by("a.mkv").group, &by("b.WebM").group));
        assert!(clips.iter().all(|c| c.id == 0 && c.mtime > 0 && !c.is_new));
    }

    #[test]
    #[ignore]
    fn scan_5k_perf() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..5000 {
            let dir = d
                .path()
                .join(format!("game{}", i % 25))
                .join(format!("s{}", i % 4));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(format!("c{i}.mp4")), b"").unwrap();
        }
        let roots = [d.path().to_path_buf()];
        scan(&roots); // warm
        let t = std::time::Instant::now();
        let n = scan(&roots).len();
        let el = t.elapsed();
        eprintln!("scanned {n} files in {el:?}");
        assert_eq!(n, 5000);
        assert!(el.as_millis() < 300, "{el:?}");
    }
}
