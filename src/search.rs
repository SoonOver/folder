use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, SystemTime};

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

/// Pure resolution of the filename-index cache path from environment
/// values (factored out for testing without touching the real env).
///
/// `$XDG_CACHE_HOME/folder/filename-index-v1.txt` when the XDG value is
/// set and absolute (a relative XDG value is ignored, per the XDG base
/// directory spec), else `$HOME/.cache/folder/filename-index-v1.txt`
/// when `HOME` is set and non-empty, else
/// `temp_dir()/folder-filename-index-v1.txt`.
fn cache_path_from(xdg_cache_home: Option<String>, home: Option<String>) -> PathBuf {
    if let Some(xdg) = xdg_cache_home {
        let xdg_path = PathBuf::from(&xdg);
        if xdg_path.is_absolute() {
            return xdg_path.join("folder").join("filename-index-v1.txt");
        }
    }
    if let Some(home) = home {
        if !home.is_empty() {
            return PathBuf::from(home)
                .join(".cache")
                .join("folder")
                .join("filename-index-v1.txt");
        }
    }
    std::env::temp_dir().join("folder-filename-index-v1.txt")
}

/// Path of the persistent filename-index cache file: see
/// [`cache_path_from`] for the resolution rules.
pub fn index_cache_path() -> PathBuf {
    cache_path_from(
        std::env::var("XDG_CACHE_HOME").ok(),
        std::env::var("HOME").ok(),
    )
}

/// Whether the index cache at `cache_path` is stale.
///
/// A missing (or unreadable) cache is stale. Otherwise the cache is
/// stale when its modification time is more than `max_age_secs` in the
/// past. A future modification time (clock skew) is not stale.
pub fn index_is_stale(cache_path: &Path, max_age_secs: u64) -> bool {
    let Ok(metadata) = std::fs::metadata(cache_path) else {
        return true;
    };
    let Ok(modified) = metadata.modified() else {
        return true;
    };
    match SystemTime::now().duration_since(modified) {
        Ok(age) => age > Duration::from_secs(max_age_secs),
        Err(_) => false,
    }
}

/// Pure matcher over an in-memory path list, with semantics identical
/// to the live search in [`start_search`]: the query is trimmed and
/// lowercased; a query containing `/` matches against the full
/// lowercase path, otherwise against the lowercase file name only.
/// An empty (after trimming) query yields no hits and
/// `truncated == false` without scanning.
///
/// At most `cap` hits are returned. `truncated` is true iff at least
/// one more match existed beyond `cap`, determined by scanning until
/// the first over-cap match (so `matches == cap` is not truncated).
/// Cancellation is checked before scanning and at least every
/// [`CANCEL_CHECK_EVERY`] entries; on cancel the hits collected so
/// far are returned with `truncated == false` (mirroring live search).
///
/// `is_dir` is computed with `path.is_dir()` (one metadata call) only
/// for hits within the cap. Live search uses
/// `file_type().is_dir() || (is_symlink && path.is_dir())`, which is
/// equivalent to `path.is_dir()` for the entries it walks.
fn search_paths(
    paths: &[PathBuf],
    query: &str,
    cap: usize,
    cancel: &AtomicBool,
) -> (Vec<SearchHit>, bool) {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return (Vec::new(), false);
    }
    if cancel.load(Ordering::Relaxed) {
        return (Vec::new(), false);
    }
    let match_full_path = needle.contains('/');
    let mut hits: Vec<SearchHit> = Vec::new();
    let mut checked = 0usize;
    for path in paths {
        checked += 1;
        if checked.is_multiple_of(CANCEL_CHECK_EVERY) && cancel.load(Ordering::Relaxed) {
            return (hits, false);
        }
        let matched = if match_full_path {
            path.to_string_lossy().to_lowercase().contains(&needle)
        } else {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().to_lowercase().contains(&needle))
        };
        if !matched {
            continue;
        }
        if hits.len() >= cap {
            return (hits, true);
        }
        hits.push(SearchHit {
            path: path.clone(),
            is_dir: path.is_dir(),
        });
    }
    (hits, false)
}

/// Stream-read the index cache: one path per line. Returns `None`
/// (treated as missing, so the caller rebuilds by walking) when the
/// file is missing, empty, contains no non-empty lines, or cannot be
/// read. Empty lines are skipped.
fn read_index_cache(cache_path: &Path) -> Option<Vec<PathBuf>> {
    let file = std::fs::File::open(cache_path).ok()?;
    let reader = BufReader::new(file);
    let mut paths = Vec::new();
    for line in reader.lines() {
        let line = line.ok()?;
        if line.is_empty() {
            continue;
        }
        paths.push(PathBuf::from(line));
    }
    if paths.is_empty() {
        None
    } else {
        Some(paths)
    }
}

/// Write `paths` to the cache atomically: write a temp file in the
/// same directory, then rename over `cache_path` (creating parent
/// directories first). Paths whose lossy string contains `\n` are
/// skipped — they would corrupt the one-path-per-line format; such
/// files remain findable via live search. On any failure the temp
/// file is removed and `Err` returned; callers proceed with the
/// in-memory list anyway, so a write failure never breaks search.
fn write_index_cache(cache_path: &Path, paths: &[PathBuf]) -> std::io::Result<()> {
    if let Some(parent) = cache_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let dir = cache_path.parent().filter(|p| !p.as_os_str().is_empty());
    let unique = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_name = format!(".filename-index-v1.txt.tmp-{}-{unique}", std::process::id());
    let tmp_path = match dir {
        Some(d) => d.join(&tmp_name),
        None => PathBuf::from(&tmp_name),
    };
    let result = (|| {
        let file = std::fs::File::create(&tmp_path)?;
        let mut writer = BufWriter::new(file);
        for path in paths {
            let text = path.to_string_lossy();
            if text.contains('\n') {
                continue;
            }
            writeln!(writer, "{text}")?;
        }
        writer.flush()?;
        drop(writer);
        std::fs::rename(&tmp_path, cache_path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
}

/// Send `hits` in [`BATCH_SIZE`] batches followed by `Done`.
/// Returns false if the receiver went away.
fn send_hits(tx: &mpsc::Sender<SearchBatch>, hits: Vec<SearchHit>, truncated: bool) -> bool {
    let mut hits = hits.into_iter();
    loop {
        let batch: Vec<SearchHit> = hits.by_ref().take(BATCH_SIZE).collect();
        if batch.is_empty() {
            break;
        }
        if tx.send(SearchBatch::Hits(batch)).is_err() {
            return false;
        }
    }
    let _ = tx.send(SearchBatch::Done { truncated });
    true
}

/// Walk `walk_root` collecting every path (files and directories,
/// hidden included, symlinks not followed, root itself excluded,
/// top-level `/proc` `/sys` `/dev` `/run` pruned when the root is
/// `/`) with the same walker rules as live search. Returns `None`
/// when cancelled (checked at least every [`CANCEL_CHECK_EVERY`]
/// entries): a partial list must never be cached or searched as if
/// complete.
fn build_index(walk_root: &Path, cancel: &AtomicBool) -> Option<Vec<PathBuf>> {
    let prune_root = walk_root.to_path_buf();
    let walk = jwalk::WalkDir::new(walk_root)
        .skip_hidden(false)
        .follow_links(false)
        .process_read_dir(move |_depth, _path, _state, children| {
            children.retain(|entry| match entry {
                Ok(dir_entry) => !is_pruned(&prune_root, &dir_entry.path()),
                Err(_) => false,
            });
        });
    let mut paths = Vec::new();
    let mut checked = 0usize;
    for entry in walk {
        let Ok(entry) = entry else { continue };
        if entry.depth() == 0 {
            continue;
        }
        checked += 1;
        if checked.is_multiple_of(CANCEL_CHECK_EVERY) && cancel.load(Ordering::Relaxed) {
            return None;
        }
        paths.push(entry.path());
    }
    Some(paths)
}

/// Search using the persistent filename-index cache at `cache_path`.
///
/// Cache format: one path per line, UTF-8 lossy, no header. Paths
/// containing `\n` are skipped when the cache is written (they remain
/// findable via live [`start_search`]).
///
/// Flow: an empty/whitespace query sends `Done { truncated: false }`
/// immediately with no I/O (mirroring live search). If the cache file
/// exists, is non-empty and readable, it is stream-read and searched
/// with [`search_paths`] capped at [`MAX_RESULTS`]. On any cache read
/// problem the cache is treated as missing and rebuilt by walking
/// `walk_root` with the same walker/prune rules as live search; the
/// collected paths are then written to the cache atomically (temp
/// file in the same directory + rename, parent directories created)
/// and searched in memory — a cache write failure never breaks the
/// search. Hits stream in batches of [`BATCH_SIZE`] followed by
/// `Done`. Cancellation is checked during the build walk and during
/// the cache search (at least every [`CANCEL_CHECK_EVERY`] entries);
/// on cancel during the build, `Done { truncated: false }` is sent
/// promptly with no hits and nothing is cached.
pub fn search_indexed(
    cache_path: &Path,
    walk_root: &Path,
    query: String,
    cancel: Arc<AtomicBool>,
) -> mpsc::Receiver<SearchBatch> {
    let (tx, rx) = mpsc::channel();
    let cache_path = cache_path.to_path_buf();
    let walk_root = walk_root.to_path_buf();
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

        let paths = match read_index_cache(&cache_path) {
            Some(paths) => paths,
            None => {
                let Some(built) = build_index(&walk_root, &cancel) else {
                    // Cancelled during the build walk: send Done promptly.
                    let _ = tx.send(SearchBatch::Done { truncated: false });
                    return;
                };
                // Best effort: a write failure must not break the search.
                let _ = write_index_cache(&cache_path, &built);
                built
            }
        };

        let (hits, truncated) = search_paths(&paths, &query, MAX_RESULTS, &cancel);
        send_hits(&tx, hits, truncated);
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

    fn collect_indexed(
        cache_path: &Path,
        root: &Path,
        query: &str,
        cancel: Arc<AtomicBool>,
    ) -> (Vec<SearchHit>, bool) {
        let rx = search_indexed(cache_path, root, query.to_string(), cancel);
        let mut hits = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!remaining.is_zero(), "indexed search timed out");
            match rx.recv_timeout(remaining) {
                Ok(SearchBatch::Hits(batch)) => hits.extend(batch),
                Ok(SearchBatch::Done { truncated }) => return (hits, truncated),
                Err(e) => panic!("indexed search channel closed without Done: {e}"),
            }
        }
    }

    #[test]
    fn search_paths_filename_match_is_case_insensitive() {
        let paths = vec![
            PathBuf::from("/tmp/x/Hello.TXT"),
            PathBuf::from("/tmp/x/sub/hello-world.md"),
            PathBuf::from("/tmp/x/sub/other.bin"),
        ];
        let (hits, truncated) = search_paths(&paths, "HELLO", 5000, &AtomicBool::new(false));
        assert!(!truncated);
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert!(hits.iter().any(|h| h.path.ends_with("Hello.TXT")));
        assert!(hits.iter().any(|h| h.path.ends_with("hello-world.md")));
    }

    #[test]
    fn search_paths_slash_query_matches_full_path() {
        let paths = vec![
            PathBuf::from("/tmp/x/alpha/report.txt"),
            PathBuf::from("/tmp/x/beta/report.txt"),
        ];
        let (hits, truncated) = search_paths(&paths, "alpha/report", 5000, &AtomicBool::new(false));
        assert!(!truncated);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(hits[0].path.to_string_lossy().contains("alpha/report.txt"));
    }

    #[test]
    fn search_paths_empty_query_yields_no_hits_not_truncated() {
        let paths = vec![PathBuf::from("/tmp/x/anything.txt")];
        for q in ["", "   "] {
            let (hits, truncated) = search_paths(&paths, q, 5000, &AtomicBool::new(false));
            assert!(hits.is_empty(), "query {q:?}");
            assert!(!truncated, "query {q:?}");
        }
    }

    #[test]
    fn search_paths_cap_truncation_boundary() {
        let paths: Vec<PathBuf> = (0..4)
            .map(|i| PathBuf::from(format!("/tmp/x/match{i}.txt")))
            .collect();
        let cancel = AtomicBool::new(false);
        // matches == cap -> not truncated, cap hits
        let (hits, truncated) = search_paths(&paths[..3], "match", 3, &cancel);
        assert_eq!(hits.len(), 3);
        assert!(!truncated);
        // matches == cap + 1 -> truncated, cap hits
        let (hits, truncated) = search_paths(&paths, "match", 3, &cancel);
        assert_eq!(hits.len(), 3);
        assert!(truncated);
        // cap larger than matches -> not truncated
        let (hits, truncated) = search_paths(&paths, "match", 5000, &cancel);
        assert_eq!(hits.len(), 4);
        assert!(!truncated);
    }

    #[test]
    fn search_paths_preset_cancel_returns_promptly() {
        let paths: Vec<PathBuf> = (0..5000)
            .map(|i| PathBuf::from(format!("/tmp/x/match{i}.txt")))
            .collect();
        let cancel = AtomicBool::new(true);
        // Completion of this call is the no-hang assertion.
        let (hits, _truncated) = search_paths(&paths, "match", 5000, &cancel);
        assert!(hits.len() <= 5000, "{}", hits.len());
    }

    #[test]
    fn search_indexed_builds_cache_and_finds_hidden_and_nested() {
        let dir = temp_dir("indexed-build");
        fs::write(dir.join("a.txt"), b"x").unwrap();
        fs::write(dir.join(".hidden.txt"), b"x").unwrap();
        fs::create_dir_all(dir.join("sub/deep")).unwrap();
        fs::write(dir.join("sub/b.txt"), b"x").unwrap();
        fs::write(dir.join("sub/deep/c.txt"), b"x").unwrap();
        // Total paths in tree (excluding root itself):
        // files: a.txt, .hidden.txt, sub/b.txt, sub/deep/c.txt (4)
        // dirs: sub, sub/deep (2) => 6
        let cache_path = dir.join("cache-store/folder/filename-index-v1.txt");

        let (hits, truncated) =
            collect_indexed(&cache_path, &dir, "txt", Arc::new(AtomicBool::new(false)));
        assert!(!truncated);
        assert_eq!(hits.len(), 4, "{hits:?}");
        assert!(hits.iter().any(|h| h.path.ends_with(".hidden.txt")));
        assert!(hits.iter().any(|h| h.path.ends_with("c.txt")));

        assert!(cache_path.exists(), "cache file not created");
        // Cache lives inside the walked tree root here (cache-store/...),
        // which was created after the walk started if parent creation
        // happens post-walk; line count must equal paths collected at
        // walk time. The walk collected the 6 source paths.
        let content = fs::read_to_string(&cache_path).unwrap();
        let lines: Vec<&str> = content.lines().filter(|l| !l.is_empty()).collect();
        assert!(
            lines.iter().all(|l| !l.contains("cache-store")),
            "cache must not index itself: {lines:?}"
        );
        assert_eq!(lines.len(), 6, "{lines:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_indexed_reuses_cache_for_deleted_source() {
        let dir = temp_dir("indexed-reuse-root");
        let cache_dir = temp_dir("indexed-reuse-cache");
        let cache_path = cache_dir.join("folder/filename-index-v1.txt");
        let victim = dir.join("victim-report.txt");
        fs::write(&victim, b"x").unwrap();
        fs::write(dir.join("keeper.txt"), b"x").unwrap();

        let (hits, _) = collect_indexed(
            &cache_path,
            &dir,
            "victim",
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(cache_path.exists());

        fs::remove_file(&victim).unwrap();
        // A live walk would now miss the deleted file; the cache must hit.
        let (hits, truncated) = collect_indexed(
            &cache_path,
            &dir,
            "victim",
            Arc::new(AtomicBool::new(false)),
        );
        assert!(!truncated);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].path, victim);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn search_indexed_empty_query_does_no_io() {
        let dir = temp_dir("indexed-empty-root");
        let cache_dir = temp_dir("indexed-empty-cache");
        let cache_path = cache_dir.join("folder/filename-index-v1.txt");
        fs::write(dir.join("anything.txt"), b"x").unwrap();
        let (hits, truncated) =
            collect_indexed(&cache_path, &dir, "   ", Arc::new(AtomicBool::new(false)));
        assert!(hits.is_empty());
        assert!(!truncated);
        assert!(!cache_path.exists(), "empty query must not touch cache");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn cache_path_from_resolves_xdg_home_and_fallback() {
        // XDG absolute wins.
        let p = cache_path_from(Some("/xdgcache".into()), Some("/home/u".into()));
        assert_eq!(p, PathBuf::from("/xdgcache/folder/filename-index-v1.txt"));
        // XDG unset + HOME set.
        let p = cache_path_from(None, Some("/home/u".into()));
        assert_eq!(
            p,
            PathBuf::from("/home/u/.cache/folder/filename-index-v1.txt")
        );
        // XDG relative is ignored, HOME wins.
        let p = cache_path_from(Some("relative/cache".into()), Some("/home/u".into()));
        assert_eq!(
            p,
            PathBuf::from("/home/u/.cache/folder/filename-index-v1.txt")
        );
        // Both unset -> temp dir fallback.
        let p = cache_path_from(None, None);
        assert_eq!(p.file_name().unwrap(), "folder-filename-index-v1.txt");
        let combined = format!(
            "{}/{}",
            p.parent().unwrap().to_string_lossy(),
            p.file_name().unwrap().to_string_lossy()
        );
        assert!(combined.contains("folder"), "{combined}");
        assert_eq!(p.parent().unwrap(), std::env::temp_dir().as_path());
        // index_cache_path() agrees with the pure fn on the real env.
        let expected = cache_path_from(
            std::env::var("XDG_CACHE_HOME").ok(),
            std::env::var("HOME").ok(),
        );
        assert_eq!(index_cache_path(), expected);
    }

    #[test]
    fn index_is_stale_missing_fresh_and_old() {
        let dir = temp_dir("stale");
        let missing = dir.join("nope.txt");
        assert!(index_is_stale(&missing, 3600));

        let fresh = dir.join("fresh.txt");
        fs::write(&fresh, b"x").unwrap();
        assert!(!index_is_stale(&fresh, 3600));
        assert!(!index_is_stale(&fresh, u64::MAX));

        std::thread::sleep(Duration::from_millis(20));
        assert!(index_is_stale(&fresh, 0));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_indexed_build_does_not_prune_nested_proc() {
        let dir = temp_dir("indexed-proc-root");
        let cache_dir = temp_dir("indexed-proc-cache");
        let cache_path = cache_dir.join("folder/filename-index-v1.txt");
        fs::create_dir_all(dir.join("proc")).unwrap();
        fs::write(dir.join("proc/inside.txt"), b"x").unwrap();

        let (hits, truncated) = collect_indexed(
            &cache_path,
            &dir,
            "inside",
            Arc::new(AtomicBool::new(false)),
        );
        assert!(!truncated);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(hits[0].path.to_string_lossy().contains("proc/inside.txt"));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&cache_dir);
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
