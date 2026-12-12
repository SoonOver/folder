use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub path: PathBuf,
    pub is_dir: bool,
}

pub const MAX_RESULTS: usize = 5_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchBatch {
    Hits(Vec<SearchHit>),
    Done { truncated: bool },
}

const BATCH_SIZE: usize = 256;
const CANCEL_CHECK_EVERY: usize = 1024;
const PRUNED_AT_ROOT: [&str; 4] = ["proc", "sys", "dev", "run"];

/// Pure pruning predicate: when the walk root is `/`, the top-level
/// system directories `/proc`, `/sys`, `/dev` and `/run` are pruned.
/// Nothing is pruned for any other root, and deeper directories with
/// those names (e.g. `/home/x/proc`) are never pruned.
fn is_pruned(root: &Path, path: &Path) -> bool {
    if root != Path::new("/") {
        return false;
    }
    if path.parent() != Some(Path::new("/")) {
        return false;
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| PRUNED_AT_ROOT.contains(&name))
}

/// Starts a whole-tree filename search on a background thread.
///
/// Matching is case-insensitive: a query containing `/` is matched
/// against the full lowercase path, otherwise against the lowercase
/// file name only. An empty/whitespace query sends
/// `Done { truncated: false }` immediately without walking. Symlinks
/// are not followed, hidden files are included, entry errors
/// (permissions etc.) are skipped silently, and top-level system
/// directories are pruned when `root` is `/`.
///
/// Hits stream in batches of [`BATCH_SIZE`]; the search stops with
/// `Done { truncated: true }` once [`MAX_RESULTS`] hits are reached.
/// Cancellation is checked before the walk and at least every
/// [`CANCEL_CHECK_EVERY`] entries; on cancel the walk stops, any
/// pending batch is flushed, and `Done { truncated: false }` is sent
/// (so callers must handle both a `Done` and a closed channel).
pub fn start_search(
    root: PathBuf,
    query: String,
    cancel: Arc<AtomicBool>,
) -> mpsc::Receiver<SearchBatch> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            let _ = tx.send(SearchBatch::Done { truncated: false });
            return;
        }
        if cancel.load(Ordering::Relaxed) {
            let _ = tx.send(SearchBatch::Done { truncated: false });
            return;
        }

        let match_full_path = needle.contains('/');
        let prune_root = root.clone();
        let walk = jwalk::WalkDir::new(&root)
            .skip_hidden(false)
            .follow_links(false)
            .process_read_dir(move |_depth, _path, _state, children| {
                children.retain(|entry| match entry {
                    Ok(dir_entry) => !is_pruned(&prune_root, &dir_entry.path()),
                    Err(_) => false,
                });
            });

        let mut batch: Vec<SearchHit> = Vec::with_capacity(BATCH_SIZE);
        let mut total = 0usize;
        let mut checked = 0usize;
        let mut truncated = false;

        for entry in walk {
            let Ok(entry) = entry else { continue };
            if entry.depth() == 0 {
                continue;
            }
            checked += 1;
            if checked.is_multiple_of(CANCEL_CHECK_EVERY) && cancel.load(Ordering::Relaxed) {
                break;
            }

            let path = entry.path();
            let matched = if match_full_path {
                path.to_string_lossy().to_lowercase().contains(&needle)
            } else {
                entry
                    .file_name()
                    .to_string_lossy()
                    .to_lowercase()
                    .contains(&needle)
            };
            if !matched {
                continue;
            }

            let is_dir = entry.file_type().is_dir() || (entry.path_is_symlink() && path.is_dir());
            batch.push(SearchHit { path, is_dir });
            total += 1;

            if total >= MAX_RESULTS {
                truncated = true;
                break;
            }
            if batch.len() >= BATCH_SIZE
                && tx
                    .send(SearchBatch::Hits(std::mem::take(&mut batch)))
                    .is_err()
            {
                return;
            }
        }

        if !batch.is_empty() && tx.send(SearchBatch::Hits(batch)).is_err() {
            return;
        }
        let _ = tx.send(SearchBatch::Done { truncated });
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "folder-search-{tag}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    fn collect(root: PathBuf, query: &str, cancel: Arc<AtomicBool>) -> Vec<SearchHit> {
        let rx = start_search(root, query.to_string(), cancel);
        let mut hits = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!remaining.is_zero(), "search timed out");
            match rx.recv_timeout(remaining) {
                Ok(SearchBatch::Hits(batch)) => hits.extend(batch),
                Ok(SearchBatch::Done { .. }) => break,
                Err(e) => panic!("search channel closed without Done: {e}"),
            }
        }
        hits
    }

    #[test]
    fn filename_match_is_case_insensitive_and_finds_nested() {
        let dir = temp_dir("basic");
        fs::write(dir.join("Hello.TXT"), b"x").unwrap();
        fs::create_dir_all(dir.join("sub/deep")).unwrap();
        fs::write(dir.join("sub/deep/hello-world.md"), b"x").unwrap();
        fs::write(dir.join("sub/other.bin"), b"x").unwrap();

        let hits = collect(dir.clone(), "HELLO", Arc::new(AtomicBool::new(false)));
        let _ = fs::remove_dir_all(&dir);

        let names: Vec<String> = hits
            .iter()
            .filter_map(|h| h.path.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        assert!(
            names.iter().any(|n| n.eq_ignore_ascii_case("Hello.TXT")),
            "{names:?}"
        );
        assert!(names.contains(&"hello-world.md".to_string()), "{names:?}");
        assert!(
            !names.iter().any(|n| n.eq_ignore_ascii_case("other.bin")),
            "{names:?}"
        );
        assert_eq!(hits.len(), 2, "{hits:?}");
    }

    #[test]
    fn slash_query_matches_full_path() {
        let dir = temp_dir("slash");
        fs::create_dir_all(dir.join("alpha")).unwrap();
        fs::write(dir.join("alpha/report.txt"), b"x").unwrap();
        fs::create_dir_all(dir.join("beta")).unwrap();
        fs::write(dir.join("beta/report.txt"), b"x").unwrap();

        let hits = collect(
            dir.clone(),
            "alpha/report",
            Arc::new(AtomicBool::new(false)),
        );
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(hits[0].path.to_string_lossy().contains("alpha/report.txt"));
    }

    #[test]
    fn empty_query_yields_done_with_zero_hits() {
        let dir = temp_dir("empty");
        fs::write(dir.join("anything.txt"), b"x").unwrap();

        let hits = collect(dir.clone(), "   ", Arc::new(AtomicBool::new(false)));
        let _ = fs::remove_dir_all(&dir);
        assert!(hits.is_empty());
    }

    #[test]
    fn is_pruned_only_top_level_system_dirs_at_root() {
        let root = Path::new("/");
        assert!(is_pruned(root, Path::new("/proc")));
        assert!(is_pruned(root, Path::new("/sys")));
        assert!(is_pruned(root, Path::new("/dev")));
        assert!(is_pruned(root, Path::new("/run")));
        assert!(!is_pruned(root, Path::new("/home/x/proc")));
        assert!(!is_pruned(root, Path::new("/home")));
        assert!(!is_pruned(root, Path::new("/proc/self")));

        let home = Path::new("/home/kastra");
        assert!(!is_pruned(home, Path::new("/home/kastra/proc")));
        assert!(!is_pruned(Path::new("/tmp/x"), Path::new("/proc")));
    }

    #[test]
    fn preset_cancelled_search_returns_promptly() {
        let dir = temp_dir("cancel");
        for i in 0..20 {
            fs::write(dir.join(format!("file{i}.txt")), b"x").unwrap();
        }
        let cancel = Arc::new(AtomicBool::new(true));
        let rx = start_search(dir.clone(), "file".to_string(), cancel);
        let mut hits = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut done = false;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "cancelled search did not return promptly"
            );
            match rx.recv_timeout(remaining) {
                Ok(SearchBatch::Hits(batch)) => hits.extend(batch),
                Ok(SearchBatch::Done { .. }) => {
                    done = true;
                    break;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => panic!("cancelled search timed out"),
            }
        }
        let _ = fs::remove_dir_all(&dir);
        assert!(done || hits.is_empty());
        assert!(
            hits.len() < 20,
            "preset-cancelled should not deliver all hits: {hits:?}"
        );
    }
}
