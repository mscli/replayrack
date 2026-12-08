//! Starred clips: their paths, one per line, in a small file next to the index
//! cache. Kept apart from the index so a rescan never loses them, and the clips
//! themselves are never touched. A clip moved to the Recycle Bin keeps its star,
//! which returns if it is restored.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub struct Stars {
    paths: HashSet<PathBuf>,
    file: PathBuf,
}

impl Stars {
    /// Reads `file`; a missing or unreadable file means no stars.
    pub fn load(file: PathBuf) -> Self {
        let paths = std::fs::read_to_string(&file)
            .map(|text| {
                text.lines()
                    .filter(|l| !l.trim().is_empty())
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        Self { paths, file }
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.paths.contains(path)
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Stars or unstars `paths` and saves.
    pub fn set(&mut self, paths: &[PathBuf], on: bool) -> io::Result<()> {
        for p in paths {
            if on {
                self.paths.insert(p.clone());
            } else {
                self.paths.remove(p);
            }
        }
        self.save()
    }

    /// Moves a star along with a renamed clip.
    pub fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        if self.paths.remove(from) {
            self.paths.insert(to.to_owned());
            self.save()?;
        }
        Ok(())
    }

    /// Writes a temporary file and renames it over the old one, so a crash
    /// never leaves half a list.
    fn save(&self) -> io::Result<()> {
        if let Some(dir) = self.file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut lines: Vec<String> = self
            .paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        lines.sort();
        let mut text = lines.join("\n");
        text.push('\n');
        let tmp = self.file.with_extension("tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &self.file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survive_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("stars.txt");
        let (a, b) = (PathBuf::from("/c/G/a.mp4"), PathBuf::from("/c/G/b c.mp4"));
        let mut s = Stars::load(file.clone());
        assert!(s.is_empty());
        s.set(&[a.clone(), b.clone()], true).unwrap();
        s.set(std::slice::from_ref(&a), false).unwrap();
        let s = Stars::load(file);
        assert!(!s.contains(&a));
        assert!(s.contains(&b));
    }

    #[test]
    fn follow_a_rename() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("stars.txt");
        let (a, b) = (PathBuf::from("/c/G/a.mp4"), PathBuf::from("/c/G/z.mp4"));
        let mut s = Stars::load(file.clone());
        s.set(std::slice::from_ref(&a), true).unwrap();
        s.rename(&a, &b).unwrap();
        let s = Stars::load(file);
        assert!(s.contains(&b) && !s.contains(&a));
    }
}
