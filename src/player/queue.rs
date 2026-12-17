//! Directory scan and "what plays next". No audio device here.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use rand::Rng;
use serde::{Deserialize, Serialize};

/// How the player picks the following track.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlayMode {
    /// Advance in path order, wrapping to the first track.
    Sequential,
    /// Random track that is not the one just playing. A one-track library
    /// has to repeat that track.
    Shuffle,
    /// Play the same track again when it ends. The next button still moves
    /// to the sequential neighbour.
    RepeatOne,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Track {
    pub path: PathBuf,
    pub name: String,
}

#[derive(Debug)]
pub(super) enum ScanError {
    Unreadable(String),
    NoTracks,
}

/// Recursive scan. Keeps files whose extension is `mp3`, ignoring case.
/// Results are sorted by full path. A directory symlink is visited at most
/// once (canonical path).
pub(super) fn scan(dir: &Path) -> Result<Vec<Track>, ScanError> {
    if !dir.is_dir() {
        return Err(ScanError::Unreadable(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    let mut tracks = Vec::new();
    let mut seen = HashSet::new();
    walk(dir, &mut tracks, &mut seen, true)
        .map_err(|err| ScanError::Unreadable(err.to_string()))?;
    if tracks.is_empty() {
        return Err(ScanError::NoTracks);
    }
    tracks.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(tracks)
}

/// `root` is the directory the caller asked to scan. Only that directory's
/// own `canonicalize` / `read_dir` failure is returned. A bad entry underneath
/// (dangling symlink, unreadable subdirectory) is skipped.
fn walk(
    dir: &Path,
    out: &mut Vec<Track>,
    seen: &mut HashSet<PathBuf>,
    root: bool,
) -> std::io::Result<()> {
    let canonical = match dir.canonicalize() {
        Ok(path) => path,
        Err(err) => {
            if root {
                return Err(err);
            }
            tracing::debug!(%err, path = %dir.display(), "sin90 player: skipping unreadable directory");
            return Ok(());
        }
    };
    if !seen.insert(canonical) {
        return Ok(());
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            if root {
                return Err(err);
            }
            tracing::debug!(%err, path = %dir.display(), "sin90 player: skipping unreadable directory");
            return Ok(());
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                tracing::debug!(%err, path = %dir.display(), "sin90 player: skipping directory entry");
                continue;
            }
        };
        let path = entry.path();
        let meta = match fs::metadata(&path) {
            Ok(meta) => meta,
            Err(err) => {
                tracing::debug!(%err, path = %path.display(), "sin90 player: skipping unreadable entry");
                continue;
            }
        };
        if meta.is_dir() {
            walk(&path, out, seen, false)?;
        } else if meta.is_file() && is_mp3(&path) {
            let name = path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            out.push(Track { path, name });
        }
    }
    Ok(())
}

fn is_mp3(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp3"))
}

/// Next index after the current track ends, or after the next button.
/// `from_button` makes `repeat_one` behave like `sequential`.
pub(super) fn advance(mode: PlayMode, index: usize, total: usize, from_button: bool) -> usize {
    if total == 0 {
        return 0;
    }
    let index = index.min(total - 1);
    let mode = if from_button && mode == PlayMode::RepeatOne {
        PlayMode::Sequential
    } else {
        mode
    };
    match mode {
        PlayMode::RepeatOne => index,
        PlayMode::Sequential => (index + 1) % total,
        PlayMode::Shuffle => {
            if total == 1 {
                0
            } else {
                let raw = rand::rng().random_range(0..total - 1);
                shuffle_index(index, total, raw)
            }
        }
    }
}

/// Map a draw in `0..total-1` onto an index that is not `current`.
fn shuffle_index(current: usize, total: usize, raw: usize) -> usize {
    if total <= 1 {
        return 0;
    }
    let raw = raw % (total - 1);
    if raw >= current {
        raw + 1
    } else {
        raw
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"mp3").unwrap();
    }

    #[test]
    fn scan_keeps_only_mp3_and_sorts_by_path() {
        let root = std::env::temp_dir().join(format!("sin90-scan-{}", crate::core::ulid()));
        fs::create_dir_all(&root).unwrap();
        touch(&root.join("b.mp3"));
        touch(&root.join("a.MP3"));
        touch(&root.join("note.txt"));
        touch(&root.join("skip.wav"));
        touch(&root.join("nested").join("c.mp3"));
        touch(&root.join("nested").join("nope.TXT"));

        let tracks = scan(&root).unwrap();
        let names: Vec<_> = tracks
            .iter()
            .map(|t| t.path.strip_prefix(&root).unwrap().to_path_buf())
            .collect();
        assert_eq!(
            names,
            vec![
                PathBuf::from("a.MP3"),
                PathBuf::from("b.mp3"),
                PathBuf::from("nested/c.mp3"),
            ]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_skips_a_dangling_symlink() {
        let root = std::env::temp_dir().join(format!("sin90-dangling-{}", crate::core::ulid()));
        fs::create_dir_all(&root).unwrap();
        touch(&root.join("a.mp3"));
        std::os::unix::fs::symlink(root.join("missing-target.mp3"), root.join("dangling.mp3"))
            .unwrap();

        let tracks = scan(&root).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].name, "a.mp3");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_rejects_a_missing_directory_and_an_empty_one() {
        let missing = std::env::temp_dir().join(format!("sin90-missing-{}", crate::core::ulid()));
        assert!(matches!(scan(&missing), Err(ScanError::Unreadable(_))));

        let empty = std::env::temp_dir().join(format!("sin90-empty-{}", crate::core::ulid()));
        fs::create_dir_all(&empty).unwrap();
        assert!(matches!(scan(&empty), Err(ScanError::NoTracks)));
        let _ = fs::remove_dir_all(&empty);
    }

    #[test]
    fn next_index_follows_the_three_modes() {
        assert_eq!(advance(PlayMode::Sequential, 0, 4, false), 1);
        assert_eq!(advance(PlayMode::Sequential, 3, 4, false), 0);
        assert_eq!(advance(PlayMode::Sequential, 3, 4, true), 0);

        assert_eq!(advance(PlayMode::RepeatOne, 1, 4, false), 1);
        assert_eq!(advance(PlayMode::RepeatOne, 1, 4, true), 2);
        assert_eq!(advance(PlayMode::RepeatOne, 3, 4, true), 0);

        assert_eq!(advance(PlayMode::Shuffle, 0, 1, false), 0);
        for _ in 0..40 {
            let next = advance(PlayMode::Shuffle, 1, 4, false);
            assert_ne!(next, 1);
            assert!(next < 4);
            let button = advance(PlayMode::Shuffle, 1, 4, true);
            assert_ne!(button, 1);
        }
    }

    #[test]
    fn shuffle_index_never_repeats_the_current_track() {
        for current in 0..4 {
            let mut seen = HashSet::new();
            for raw in 0..3 {
                let next = shuffle_index(current, 4, raw);
                assert_ne!(next, current);
                assert!(seen.insert(next));
            }
        }
    }
}
