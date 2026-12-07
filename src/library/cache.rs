//! On-disk index cache: magic + version header, then a bincode body.

use crate::model::{Clip, ThumbState};
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

const MAGIC: &[u8; 4] = b"CSHF";
/// Bump when `Clip` or its serialized form changes.
const VERSION: u32 = 1;

fn invalid(msg: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

pub fn load(path: &Path) -> io::Result<Vec<Clip>> {
    let bytes = std::fs::read(path)?;
    if bytes.len() < 8 || &bytes[..4] != MAGIC {
        return Err(invalid("not a ReplayRack cache"));
    }
    let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    if version != VERSION {
        return Err(invalid(format!("stale cache version {version}")));
    }
    let mut clips: Vec<Clip> = bincode::deserialize(&bytes[8..]).map_err(invalid)?;
    // Deserialization allocates one Arc per clip; share one per group again.
    let mut groups = HashMap::<Arc<str>, ()>::new();
    for c in &mut clips {
        c.group = super::scan::intern(&mut groups, c.group.clone());
    }
    forget_lost_thumbnails(&mut clips);
    Ok(clips)
}

/// Thumbnails whose folder no longer exists (the cache was moved or deleted) are
/// found or made again. One check per folder, not per file, keeps loading fast.
fn forget_lost_thumbnails(clips: &mut [Clip]) {
    let mut folders = HashMap::<std::path::PathBuf, bool>::new();
    for c in clips.iter_mut() {
        let ThumbState::Ready(path) = &c.thumb else {
            continue;
        };
        let folder = path.parent().map(Path::to_path_buf).unwrap_or_default();
        let exists = *folders.entry(folder).or_insert_with_key(|f| f.is_dir());
        if !exists {
            c.thumb = ThumbState::None;
        }
    }
}

pub fn save(path: &Path, clips: &[Clip]) -> io::Result<()> {
    let body = bincode::serialize(clips).map_err(invalid)?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    let res = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(MAGIC)?;
        f.write_all(&VERSION.to_le_bytes())?;
        f.write_all(&body)?;
        f.flush()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ThumbState;
    use std::path::PathBuf;

    fn clips(n: usize) -> Vec<Clip> {
        let groups: Vec<Arc<str>> = (0..10).map(|i| Arc::from(format!("Game {i}"))).collect();
        (0..n)
            .map(|i| Clip {
                id: i as u32,
                path: PathBuf::from(format!("/videos/Game {}/clip_{i}.mp4", i % 10)),
                group: groups[i % 10].clone(),
                size: i as u64 * 1000,
                mtime: 1_700_000_000 + i as i64,
                duration_ms: (i % 2 == 0).then_some(1234),
                thumb: if i % 3 == 0 {
                    ThumbState::Ready(PathBuf::from(format!("/thumbs/{i}.jpg")))
                } else {
                    ThumbState::None
                },
                is_new: i % 5 == 0,
            })
            .collect()
    }

    #[test]
    fn round_trip() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("index.bin");
        let mut v = clips(50);
        for c in &mut v {
            if let ThumbState::Ready(t) = &mut c.thumb {
                *t = d.path().join(t.file_name().unwrap());
            }
        }
        save(&p, &v).unwrap();
        let back = load(&p).unwrap();
        assert_eq!(back, v);
        assert!(Arc::ptr_eq(&back[0].group, &back[10].group));
        assert!(!d.path().join("index.bin.tmp").exists());
    }

    #[test]
    fn thumbnails_in_a_lost_folder_are_found_again() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("index.bin");
        let mut v = clips(6);
        v[0].thumb = ThumbState::Ready(d.path().join("kept.webp"));
        v[3].thumb = ThumbState::Ready(d.path().join("gone").join("lost.webp"));
        save(&p, &v).unwrap();
        let back = load(&p).unwrap();
        assert_eq!(back[0].thumb, v[0].thumb);
        assert_eq!(back[3].thumb, ThumbState::None);
    }

    #[test]
    fn missing_is_not_found() {
        let d = tempfile::tempdir().unwrap();
        let e = load(&d.path().join("nope")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn stale_version_rejected() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("index.bin");
        save(&p, &clips(3)).unwrap();
        let mut b = std::fs::read(&p).unwrap();
        b[4..8].copy_from_slice(&(VERSION + 1).to_le_bytes());
        std::fs::write(&p, b).unwrap();
        assert_eq!(load(&p).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    #[ignore]
    fn load_5k_perf() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("index.bin");
        save(&p, &clips(5000)).unwrap();
        load(&p).unwrap();
        let t = std::time::Instant::now();
        let n = load(&p).unwrap().len();
        let el = t.elapsed();
        eprintln!("loaded {n} clips in {el:?}");
        assert!(el.as_millis() < 20, "{el:?}");
    }
}
