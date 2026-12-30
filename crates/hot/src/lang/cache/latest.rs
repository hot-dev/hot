//! Files that each hold the latest answer to one question, together with the
//! key of what it was worked out from: a script's compiled program, or what a
//! project declares.
//!
//! A question has one file, named after it, and a new answer replaces the old
//! one. So nothing piles up while a source file is edited, and there is no
//! generation to collect.

use crate::hasher::HotHasher;
use std::path::{Path, PathBuf};

/// The length of a key: a Blake3 hash in hex.
const KEY_LEN: usize = 64;

/// How many files a directory of them keeps, the ones used last.
const MAX_FILES: usize = 128;

/// What the file has for a key.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Latest {
    /// Nothing: no file, or another key's.
    Nothing,
    /// The key was noted, without an answer ([`LatestFile::note`]).
    Noted,
    Answer(Vec<u8>),
}

pub(crate) struct LatestFile {
    path: PathBuf,
}

impl LatestFile {
    /// The file in `dir` for the question that `parts` spell out.
    pub(crate) fn new(dir: PathBuf, parts: &[&str]) -> Self {
        let mut hasher = HotHasher::new();
        for part in parts {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part.as_bytes());
        }
        Self {
            path: dir.join(format!("{}.latest", hasher.finalize())),
        }
    }

    pub(crate) fn read(&self, key: &str) -> Latest {
        let Ok(mut bytes) = std::fs::read(&self.path) else {
            return Latest::Nothing;
        };
        if bytes.len() < KEY_LEN || bytes[..KEY_LEN] != *key.as_bytes() {
            return Latest::Nothing;
        }
        super::touch_cache_entry(&self.path);
        if bytes.len() == KEY_LEN {
            return Latest::Noted;
        }
        Latest::Answer(bytes.split_off(KEY_LEN))
    }

    /// Record `key` alone, for an answer that is worth saving only once the
    /// same question is asked again. Best effort, as every write here is: a
    /// read-only or full disk costs the saving, never the run.
    pub(crate) fn note(&self, key: &str) {
        self.write(key, &[]);
    }

    pub(crate) fn save(&self, key: &str, answer: &[u8]) {
        self.write(key, answer);
    }

    /// Drop a file whose answer turned out to be unreadable.
    pub(crate) fn remove(&self) {
        super::remove_invalid_cache_entry(&self.path);
    }

    fn write(&self, key: &str, answer: &[u8]) {
        debug_assert_eq!(key.len(), KEY_LEN);
        let Some(dir) = self.path.parent() else {
            return;
        };
        let is_new = !self.path.exists();
        if let Err(error) = write_whole(dir, &self.path, key.as_bytes(), answer) {
            tracing::debug!("Not saved to {}: {}", self.path.display(), error);
        } else if is_new {
            keep_last_used(dir, MAX_FILES);
        }
    }
}

/// Write a file that readers see whole or not at all.
fn write_whole(dir: &Path, path: &Path, key: &[u8], answer: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::Builder::new().suffix(".tmp").tempfile_in(dir)?;
    std::io::Write::write_all(&mut file, key)?;
    std::io::Write::write_all(&mut file, answer)?;
    file.persist(path)?;
    Ok(())
}

/// Remove all but the `max` files used last, and what a crashed writer left.
fn keep_last_used(dir: &Path, max: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(used) = entry.metadata().and_then(|metadata| metadata.modified()) else {
            continue;
        };
        match path.extension().and_then(|extension| extension.to_str()) {
            Some("latest") => files.push((used, path)),
            Some("tmp")
                if now
                    .duration_since(used)
                    .is_ok_and(|age| age > super::CACHE_TMP_PRUNE_AFTER) =>
            {
                let _ = std::fs::remove_file(path);
            }
            _ => {}
        }
    }
    if files.len() > max {
        files.sort_unstable_by(|a, b| b.cmp(a));
        for (_, path) in files.drain(max..) {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(of: &str) -> String {
        HotHasher::hash_content(of.as_bytes())
    }

    #[test]
    fn a_file_answers_only_for_the_key_it_was_saved_under() {
        let dir = tempfile::tempdir().unwrap();
        let file = LatestFile::new(dir.path().join("run"), &["a.hot"]);
        assert_eq!(file.read(&key("1")), Latest::Nothing);
        file.note(&key("1"));
        assert_eq!(file.read(&key("1")), Latest::Noted);
        assert_eq!(file.read(&key("2")), Latest::Nothing);
        file.save(&key("1"), b"one");
        assert_eq!(file.read(&key("1")), Latest::Answer(b"one".to_vec()));
        file.save(&key("2"), b"two");
        assert_eq!(file.read(&key("1")), Latest::Nothing);
        assert_eq!(file.read(&key("2")), Latest::Answer(b"two".to_vec()));
        assert_eq!(
            std::fs::read_dir(dir.path().join("run")).unwrap().count(),
            1
        );
        file.remove();
        assert_eq!(file.read(&key("2")), Latest::Nothing);
    }

    #[test]
    fn questions_that_differ_only_in_where_their_parts_end_have_their_own_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = |parts: &[&str]| LatestFile::new(dir.path().to_path_buf(), parts).path;
        assert_ne!(file(&["ab", "c"]), file(&["a", "bc"]));
        assert_ne!(file(&["a"]), file(&["a", ""]));
        assert_eq!(file(&["ab", "c"]), file(&["ab", "c"]));
    }

    #[test]
    fn the_files_used_last_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<LatestFile> = ["a", "b", "c", "d"]
            .iter()
            .map(|name| LatestFile::new(dir.path().to_path_buf(), &[name]))
            .collect();
        let hours_ago = |hours: u64| {
            std::time::SystemTime::now() - std::time::Duration::from_secs(hours * 3600)
        };
        for (hours, file) in [
            (1, &files[0]),
            (4, &files[1]),
            (3, &files[2]),
            (2, &files[3]),
        ] {
            file.note(&key("k"));
            super::super::set_mtime(&file.path, hours_ago(hours)).unwrap();
        }
        let leftover = dir.path().join("x.tmp");
        std::fs::write(&leftover, b"x").unwrap();
        super::super::set_mtime(&leftover, hours_ago(48)).unwrap();
        // Reading a file is using it.
        assert_eq!(files[1].read(&key("k")), Latest::Noted);

        keep_last_used(dir.path(), 2);

        let kept: Vec<bool> = files.iter().map(|file| file.path.exists()).collect();
        assert_eq!(kept, [true, true, false, false]);
        assert!(!leftover.exists());
    }
}
