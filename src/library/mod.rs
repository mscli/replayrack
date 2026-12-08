//! The clip index and the workers that keep it in sync with the file system.

pub mod cache;
pub mod scan;
pub mod stars;
pub mod watch;

use crate::model::{Clip, LibEvent, ThumbState};
use std::collections::HashMap;
use std::path::PathBuf;

/// Flat list of clips. Ids are stable within a process; positions are not.
#[derive(Debug, Default)]
pub struct Index {
    pub clips: Vec<Clip>,
    by_id: HashMap<u32, usize>,
    by_path: HashMap<PathBuf, usize>,
    next_id: u32,
}

impl Index {
    pub fn get(&self, id: u32) -> Option<&Clip> {
        self.by_id.get(&id).map(|&i| &self.clips[i])
    }

    pub fn get_mut(&mut self, id: u32) -> Option<&mut Clip> {
        self.by_id.get(&id).map(|&i| &mut self.clips[i])
    }

    pub fn id_of(&self, path: &std::path::Path) -> Option<u32> {
        self.by_path.get(path).map(|&i| self.clips[i].id)
    }

    /// Applies an event. Returns the ids of clips that were added or replaced,
    /// so the caller can queue metadata and thumbnail work for them.
    pub fn apply(&mut self, event: LibEvent) -> Vec<u32> {
        match event {
            LibEvent::Scanned(clips) => {
                // Keep known metadata, thumbnails and ids for unchanged files.
                let old: HashMap<PathBuf, Clip> = std::mem::take(&mut self.clips)
                    .into_iter()
                    .map(|c| (c.path.clone(), c))
                    .collect();
                let mut changed = Vec::new();
                self.clips = clips
                    .into_iter()
                    .map(|mut c| match old.get(&c.path) {
                        Some(o) if o.size == c.size && o.mtime == c.mtime => {
                            c.id = o.id;
                            c.duration_ms = c.duration_ms.or(o.duration_ms);
                            if c.thumb == ThumbState::None {
                                c.thumb = o.thumb.clone();
                            }
                            c.is_new |= o.is_new;
                            c
                        }
                        Some(o) => {
                            c.id = o.id;
                            changed.push(c.id);
                            c
                        }
                        None => {
                            c.id = self.alloc_id();
                            changed.push(c.id);
                            c
                        }
                    })
                    .collect();
                self.reindex();
                changed
            }
            LibEvent::Upsert(mut c) => {
                if let Some(&i) = self.by_path.get(&c.path) {
                    let old = &mut self.clips[i];
                    if old.size == c.size && old.mtime == c.mtime {
                        // Unchanged content: keep metadata and thumbnail.
                        old.is_new |= c.is_new;
                        return Vec::new();
                    }
                    c.id = old.id;
                    c.is_new |= old.is_new;
                    *old = c;
                    vec![old.id]
                } else {
                    c.id = self.alloc_id();
                    let id = c.id;
                    self.by_id.insert(id, self.clips.len());
                    self.by_path.insert(c.path.clone(), self.clips.len());
                    self.clips.push(c);
                    vec![id]
                }
            }
            LibEvent::Remove(path) => {
                // A removed or renamed directory arrives as a single event for the
                // directory, so remove everything beneath it as well.
                if let Some(i) = self.by_path.get(&path).copied() {
                    self.clips.swap_remove(i);
                    self.reindex();
                } else {
                    let before = self.clips.len();
                    self.clips.retain(|c| !c.path.starts_with(&path));
                    if self.clips.len() != before {
                        self.reindex();
                    }
                }
                Vec::new()
            }
            LibEvent::Meta { id, duration_ms } => {
                if let Some(c) = self.get_mut(id) {
                    c.duration_ms = Some(duration_ms);
                }
                Vec::new()
            }
            LibEvent::Thumb { id, state } => {
                if let Some(c) = self.get_mut(id) {
                    c.thumb = state;
                }
                Vec::new()
            }
        }
    }

    fn alloc_id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }

    fn reindex(&mut self) {
        self.by_id = self
            .clips
            .iter()
            .enumerate()
            .map(|(i, c)| (c.id, i))
            .collect();
        self.by_path = self
            .clips
            .iter()
            .enumerate()
            .map(|(i, c)| (c.path.clone(), i))
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn clip(path: &str, size: u64) -> Clip {
        Clip {
            id: 0,
            path: PathBuf::from(path),
            group: Arc::from("G"),
            size,
            mtime: 1,
            duration_ms: None,
            thumb: ThumbState::None,
            is_new: false,
        }
    }

    #[test]
    fn scan_upsert_remove() {
        let mut ix = Index::default();
        let added = ix.apply(LibEvent::Scanned(vec![clip("a", 1), clip("b", 2)]));
        assert_eq!(added.len(), 2);
        let a = ix.id_of("a".as_ref()).unwrap();
        ix.apply(LibEvent::Meta {
            id: a,
            duration_ms: 5,
        });

        // Rescan with an unchanged file keeps its id and metadata.
        let changed = ix.apply(LibEvent::Scanned(vec![clip("a", 1), clip("c", 3)]));
        assert_eq!(ix.id_of("a".as_ref()), Some(a));
        assert_eq!(ix.get(a).unwrap().duration_ms, Some(5));
        assert_eq!(changed.len(), 1);
        assert!(ix.id_of("b".as_ref()).is_none());

        let new = ix.apply(LibEvent::Upsert(clip("d", 4)));
        assert_eq!(ix.get(new[0]).unwrap().path, PathBuf::from("d"));
        assert_eq!(ix.apply(LibEvent::Upsert(clip("d", 5))), new);
        assert_eq!(ix.clips.len(), 3);

        ix.apply(LibEvent::Remove(PathBuf::from("a")));
        assert!(ix.get(a).is_none());
        assert_eq!(ix.get(new[0]).unwrap().size, 5);
    }

    #[test]
    fn unchanged_upsert_keeps_metadata() {
        let mut ix = Index::default();
        let id = ix.apply(LibEvent::Upsert(clip("a", 1)))[0];
        ix.apply(LibEvent::Meta { id, duration_ms: 7 });
        assert!(ix.apply(LibEvent::Upsert(clip("a", 1))).is_empty());
        assert_eq!(ix.get(id).unwrap().duration_ms, Some(7));
    }

    #[test]
    fn removing_a_directory_removes_its_clips() {
        let mut ix = Index::default();
        let p = |s: &str| PathBuf::from(s).join("x.mp4");
        let mut keep = clip("", 1);
        keep.path = PathBuf::from("root").join("Gamer").join("x.mp4");
        let mut gone = clip("", 2);
        gone.path = PathBuf::from("root").join("Game").join("x.mp4");
        ix.apply(LibEvent::Scanned(vec![keep, gone]));
        ix.apply(LibEvent::Remove(PathBuf::from("root").join("Game")));
        assert_eq!(ix.clips.len(), 1);
        assert_eq!(ix.clips[0].path, p("root/Gamer"));
    }
}
