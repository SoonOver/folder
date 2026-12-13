use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub path: PathBuf,
    pub is_dir: bool,
}

pub const MAX_RESULTS: usize = 5_000;

/// Optional hit filter for filtered search variants: called with the
/// hit's path and whether it is a directory; returning `true` INCLUDEs
/// (keeps) the hit, `false` drops it. Dropped hits are neither counted
/// toward [`MAX_RESULTS`] nor emitted. `None` includes everything.
pub type HitFilter = Arc<dyn Fn(&Path, bool) -> bool + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchBatch {
    Hits(Vec<SearchHit>),
    Done { truncated: bool },
}

const BATCH_SIZE: usize = 256;
const CANCEL_CHECK_EVERY: usize = 1024;
const PRUNED_AT_ROOT: [&str; 4] = ["proc", "sys", "dev", "run"];

/// Monotonic counter for index-cache temp file names (mirrors the
/// `TEMP_COUNTER` pattern in `csv_model::create_temp_file`).
static INDEX_TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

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

/// Allocation-free ASCII-case-insensitive substring test on raw bytes:
/// `needle_lower` must already be lowercased ONCE per search by the
/// caller; haystack bytes are compared with `eq_ignore_ascii_case`
/// (only ASCII `A-Z` folds, all other bytes compare exact), so no
/// per-entry `String` is allocated on this path.
fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if needle_lower.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle_lower.len()).any(|window| {
        window
            .iter()
            .zip(needle_lower)
            .all(|(h, n)| h.eq_ignore_ascii_case(n))
    })
}

/// Whether `haystack` contains `needle_lower` (already Unicode-
/// lowercased once per search) under the search matching rules.
///
/// Fast path (unix): byte-wise ASCII folding via [`contains_ascii_ci`]
/// over the raw `OsStr` bytes — allocation-free. Unicode case folding
/// is intentionally unsupported on this path (non-ASCII bytes compare
/// exact), EXCEPT for the documented slow-path fallback: when both
/// the needle and this haystack contain non-ASCII bytes, fall back to
/// the historical lossy Unicode-lowercase compare for this entry only
/// (allocates only then), preserving e.g. `Ä`↔`ä` matching.
///
/// Non-unix fallback: the old lossy-lowercase compare for every entry
/// (this app is Linux-first; non-unix keeps compiling via `cfg`).
fn haystack_matches(
    haystack: &std::ffi::OsStr,
    needle_lower: &str,
    needle_has_non_ascii: bool,
) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = haystack.as_bytes();
        if needle_has_non_ascii && bytes.iter().any(|&b| b >= 0x80) {
            return haystack
                .to_string_lossy()
                .to_lowercase()
                .contains(needle_lower);
        }
        contains_ascii_ci(bytes, needle_lower.as_bytes())
    }
    #[cfg(not(unix))]
    {
        let _ = needle_has_non_ascii;
        // Non-unix fallback: lossy Unicode-lowercase compare (allocates).
        haystack
            .to_string_lossy()
            .to_lowercase()
            .contains(needle_lower)
    }
}

/// Single-sourced match predicate shared by live search, the pure
/// in-memory [`search_paths_with_include`], and the streaming cache
/// scan: a query containing `/` matches the full path, otherwise the
/// file name. `query_lower` is the once-per-search trimmed/lowercased
/// needle and `needle_non_ascii` its non-ASCII flag (see
/// [`haystack_matches`]). Allocation-free on the ASCII fast path:
/// matching works on raw bytes borrowed from `path`.
fn path_matches_query(
    path: &Path,
    query_lower: &str,
    query_has_slash: bool,
    needle_non_ascii: bool,
) -> bool {
    if query_has_slash {
        haystack_matches(path.as_os_str(), query_lower, needle_non_ascii)
    } else {
        path.file_name()
            .is_some_and(|name| haystack_matches(name, query_lower, needle_non_ascii))
    }
}

/// Starts a whole-tree filename search on a background thread.
///
/// Matching is case-insensitive: a query containing `/` is matched
/// against the full lowercase path, otherwise against the lowercase
/// file name only (ASCII folding is allocation-free per entry; see
/// [`haystack_matches`] for the documented non-ASCII slow path). An
/// empty/whitespace query sends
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
    start_search_filtered(root, query, cancel, None)
}

/// [`start_search`] with an optional include filter (see [`HitFilter`]):
/// hits for which `include_filter` returns `false` are neither counted
/// toward [`MAX_RESULTS`] nor emitted, so the cap applies post-filter.
pub fn start_search_filtered(
    root: PathBuf,
    query: String,
    cancel: Arc<AtomicBool>,
    include_filter: Option<HitFilter>,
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
        let needle_has_non_ascii = !needle.is_ascii();
        let prune_root = root.clone();
        let walk = jwalk::WalkDir::new(&root)
            .skip_hidden(false)
            .follow_links(false)
            .process_read_dir(move |_depth, _path, _state, children| {
                // `is_pruned` is false for every non-"/" root, so only
                // build `dir_entry.path()` (a fresh PathBuf) when the
                // root is "/", avoiding one allocation per entry here.
                children.retain(|entry| match entry {
                    Ok(dir_entry) => {
                        prune_root != Path::new("/") || !is_pruned(&prune_root, &dir_entry.path())
                    }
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

            // Filename matching borrows `entry.file_name()` directly, so
            // the common non-slash case builds no PathBuf (and no String)
            // per entry; `entry.path()` is built only for slash queries
            // (whose haystack is the full path) and for actual hits.
            let mut owned_path: Option<PathBuf> = None;
            let matched = if match_full_path {
                let path = entry.path();
                let matched = haystack_matches(path.as_os_str(), &needle, needle_has_non_ascii);
                owned_path = Some(path);
                matched
            } else {
                haystack_matches(entry.file_name(), &needle, needle_has_non_ascii)
            };
            if !matched {
                continue;
            }
            let path = owned_path.unwrap_or_else(|| entry.path());

            let is_dir = entry.file_type().is_dir() || (entry.path_is_symlink() && path.is_dir());
            if let Some(include) = &include_filter {
                if !include(&path, is_dir) {
                    continue;
                }
            }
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
/// `$XDG_CACHE_HOME/folder/filename-index-v2.txt` when the XDG value is
/// set and absolute (a relative XDG value is ignored, per the XDG base
/// directory spec), else `$HOME/.cache/folder/filename-index-v2.txt`
/// when `HOME` is set and non-empty, else
/// `temp_dir()/folder-filename-index-v2.txt`.
///
/// The v2 name replaces v1: v1 caches were written lossily (non-UTF-8
/// names mangled to U+FFFD) and must never be served again — see
/// `remove_stale_v1_cache` for the opportunistic v1 cleanup.
fn cache_path_from(xdg_cache_home: Option<String>, home: Option<String>) -> PathBuf {
    if let Some(xdg) = xdg_cache_home {
        let xdg_path = PathBuf::from(&xdg);
        if xdg_path.is_absolute() {
            return xdg_path.join("folder").join("filename-index-v2.txt");
        }
    }
    if let Some(home) = home {
        if !home.is_empty() {
            return PathBuf::from(home)
                .join(".cache")
                .join("folder")
                .join("filename-index-v2.txt");
        }
    }
    std::env::temp_dir().join("folder-filename-index-v2.txt")
}

/// File name of the superseded v1 index cache (lossily written; never
/// read — only opportunistically removed, see `remove_stale_v1_cache`).
const STALE_V1_CACHE_FILENAME: &str = "filename-index-v1.txt";

/// Best-effort removal of the stale v1 cache file sitting next to
/// `cache_path` (same directory, [`STALE_V1_CACHE_FILENAME`]).
/// Errors are ignored. Called only on the cache-miss/build path of
/// `search_indexed`, never on a cache hit. Removal happens when the
/// build is about to start rather than after the v2 write succeeds:
/// the v1 file is poisoned either way, and if the build is cancelled
/// the next search simply rebuilds v2 from scratch. If `cache_path`
/// itself is the v1 file (caller-injected path), there is nothing to
/// clean up.
fn remove_stale_v1_cache(cache_path: &Path) {
    if cache_path
        .file_name()
        .is_some_and(|name| name == STALE_V1_CACHE_FILENAME)
    {
        return;
    }
    let sibling = match cache_path.parent() {
        Some(parent) => parent.join(STALE_V1_CACHE_FILENAME),
        None => PathBuf::from(STALE_V1_CACHE_FILENAME),
    };
    let _ = std::fs::remove_file(sibling);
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
    search_paths_with_include(paths, query, cap, cancel, None)
}

/// [`search_paths`] with an optional include filter (see [`HitFilter`]):
/// filtered-out matches do not count toward `cap` and never trigger
/// `truncated`.
fn search_paths_with_include(
    paths: &[PathBuf],
    query: &str,
    cap: usize,
    cancel: &AtomicBool,
    include_filter: Option<&HitFilter>,
) -> (Vec<SearchHit>, bool) {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return (Vec::new(), false);
    }
    if cancel.load(Ordering::Relaxed) {
        return (Vec::new(), false);
    }
    let match_full_path = needle.contains('/');
    let needle_has_non_ascii = !needle.is_ascii();
    let mut hits: Vec<SearchHit> = Vec::new();
    let mut checked = 0usize;
    for path in paths {
        checked += 1;
        if checked.is_multiple_of(CANCEL_CHECK_EVERY) && cancel.load(Ordering::Relaxed) {
            return (hits, false);
        }
        let matched = path_matches_query(path, &needle, match_full_path, needle_has_non_ascii);
        if !matched {
            continue;
        }
        if let Some(include) = include_filter {
            let is_dir = path.is_dir();
            if !include(path, is_dir) {
                continue;
            }
            if hits.len() >= cap {
                return (hits, true);
            }
            hits.push(SearchHit {
                path: path.clone(),
                is_dir,
            });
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

/// Outcome of a streaming cache scan (see
/// [`stream_search_index_cache`]): either the scan already sent its
/// terminal `Done` (or the receiver went away), or nothing was sent
/// and the caller must fall back to building the index by walking.
enum CacheStreamOutcome {
    Completed,
    RetryWithBuild,
}

/// Stream-search the on-disk index cache line-by-line without ever
/// collecting its lines: memory is O(batch + longest line), so a
/// ~717MiB / multi-million-line cache is searched in bounded space
/// instead of materialising every path as a `PathBuf` first.
///
/// Lines are read as raw bytes via `read_until(b'\n')` and converted
/// with `String::from_utf8_lossy` per line. This deliberately avoids
/// `BufRead::lines`, which errors on the first invalid-UTF-8 line and
/// would poison the whole cache: a mangled (lossy) path simply does
/// not exist on disk, so the existence validation below drops it —
/// the failure self-heals line-by-line. (A cache line containing a
/// literal U+FFFD filename is valid UTF-8 and round-trips normally;
/// it too is dropped only if no such file exists.) Line-ending
/// stripping mirrors `BufRead::lines`: a trailing `\n` is removed,
/// plus a preceding `\r` (CRLF); a final line without `\n` keeps any
/// trailing `\r`, exactly as `lines()` does. Empty lines are skipped.
///
/// Per line, in order (identical survivor semantics to the previous
/// collect-then-`search_paths_with_include` cache path): match via
/// [`path_matches_query`] → existence validation (`symlink_metadata`;
/// deleted paths are dropped) → include filter if present → cap
/// counting. Only survivors count toward [`MAX_RESULTS`]. Hits are
/// emitted in [`BATCH_SIZE`] batches as they accumulate; scanning
/// stops at the first survivor beyond the cap with
/// `Done { truncated: true }` (deleted/filtered candidates beyond the
/// cap never set `truncated`). Cancellation is checked at least every
/// [`CANCEL_CHECK_EVERY`] lines; on cancel any pending batch is flushed
/// and `Done { truncated: false }` is sent.
///
/// Returns [`CacheStreamOutcome::RetryWithBuild`] — having sent
/// nothing — when the cache cannot be opened, is empty / has no
/// non-empty line, or a read error occurs before the first batch was
/// emitted: the caller then treats the cache as missing and rebuilds
/// by walking (the historical behaviour). A read error after batches
/// were already sent cannot be retried without duplicating hits, so
/// the pending batch is flushed and `Done { truncated: false }` sent
/// instead; in practice open/read failures (missing file, directory,
/// permissions) surface on the first read, before any emission.
fn stream_search_index_cache(
    cache_path: &Path,
    needle: &str,
    cancel: &AtomicBool,
    include_filter: Option<&HitFilter>,
    tx: &mpsc::Sender<SearchBatch>,
) -> CacheStreamOutcome {
    let Ok(file) = std::fs::File::open(cache_path) else {
        return CacheStreamOutcome::RetryWithBuild;
    };
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let match_full_path = needle.contains('/');
    let needle_non_ascii = !needle.is_ascii();
    let mut batch: Vec<SearchHit> = Vec::with_capacity(BATCH_SIZE);
    let mut total = 0usize;
    let mut checked = 0usize;
    let mut saw_nonempty = false;
    let mut sent_any = false;
    let mut line_buf: Vec<u8> = Vec::new();
    loop {
        line_buf.clear();
        match reader.read_until(b'\n', &mut line_buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => {
                if sent_any {
                    if !batch.is_empty() {
                        let _ = tx.send(SearchBatch::Hits(std::mem::take(&mut batch)));
                    }
                    let _ = tx.send(SearchBatch::Done { truncated: false });
                    return CacheStreamOutcome::Completed;
                }
                return CacheStreamOutcome::RetryWithBuild;
            }
        }
        checked += 1;
        if checked.is_multiple_of(CANCEL_CHECK_EVERY) && cancel.load(Ordering::Relaxed) {
            if !batch.is_empty() && tx.send(SearchBatch::Hits(batch)).is_err() {
                return CacheStreamOutcome::Completed;
            }
            let _ = tx.send(SearchBatch::Done { truncated: false });
            return CacheStreamOutcome::Completed;
        }
        // Strip the line ending exactly like `BufRead::lines`.
        let mut bytes: &[u8] = &line_buf;
        if bytes.last() == Some(&b'\n') {
            bytes = &bytes[..bytes.len() - 1];
            if bytes.last() == Some(&b'\r') {
                bytes = &bytes[..bytes.len() - 1];
            }
        }
        if bytes.is_empty() {
            continue;
        }
        saw_nonempty = true;
        // Lossy per line (see fn doc): valid UTF-8 borrows with no
        // allocation; an invalid line becomes a mangled path that the
        // existence check below drops.
        let text = String::from_utf8_lossy(bytes);
        let path = Path::new(text.as_ref());
        if !path_matches_query(path, needle, match_full_path, needle_non_ascii) {
            continue;
        }
        // Existence before the caller's filter, as in the previous
        // existence_filter chain: a deleted hit is neither emitted,
        // counted toward the cap, nor allowed to set `truncated`.
        if std::fs::symlink_metadata(path).is_err() {
            continue;
        }
        let is_dir = path.is_dir();
        if let Some(include) = include_filter {
            if !include(path, is_dir) {
                continue;
            }
        }
        if total >= MAX_RESULTS {
            // First survivor beyond the cap: truncated, stop scanning.
            if !batch.is_empty() {
                let _ = tx.send(SearchBatch::Hits(batch));
            }
            let _ = tx.send(SearchBatch::Done { truncated: true });
            return CacheStreamOutcome::Completed;
        }
        batch.push(SearchHit {
            path: PathBuf::from(path),
            is_dir,
        });
        total += 1;
        if batch.len() >= BATCH_SIZE {
            if tx
                .send(SearchBatch::Hits(std::mem::take(&mut batch)))
                .is_err()
            {
                return CacheStreamOutcome::Completed;
            }
            sent_any = true;
        }
    }
    if !saw_nonempty {
        return CacheStreamOutcome::RetryWithBuild;
    }
    if !batch.is_empty() && tx.send(SearchBatch::Hits(batch)).is_err() {
        return CacheStreamOutcome::Completed;
    }
    let _ = tx.send(SearchBatch::Done { truncated: false });
    CacheStreamOutcome::Completed
}

/// Create a fresh temp file for the index cache in `dir` (or the
/// current directory when `dir` is `None`), using `create_new(true)`
/// so an existing file is never truncated, and retrying with the next
/// counter value on `AlreadyExists` — bounded to 16 attempts, mirroring
/// `csv_model::create_temp_file`. On success the caller owns the
/// returned path (and must clean it up on failure); on error no temp
/// file was created by this call, so nothing must be removed.
fn create_index_temp_file(dir: Option<&Path>) -> std::io::Result<(PathBuf, std::fs::File)> {
    let mut last_err: Option<std::io::Error> = None;
    for _ in 0..16 {
        let counter = INDEX_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(
            ".filename-index-v2.txt.tmp-{}-{counter}",
            std::process::id()
        );
        let tmp_path = match dir {
            Some(d) => d.join(&tmp_name),
            None => PathBuf::from(&tmp_name),
        };
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => return Ok((tmp_path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.expect("at least one attempt ran"))
}

/// Write `paths` to the cache atomically: write a temp file in the
/// same directory, then rename over `cache_path` (creating parent
/// directories first). Paths that cannot round-trip exactly through
/// the one-path-per-line format are skipped: those whose string
/// contains `\n` (would corrupt the line format), those ending with
/// `\r` (stripped on read by `BufRead::lines`), and those that are not
/// valid UTF-8 (`path.to_str()` is `None` — a lossy write would store a
/// mangled U+FFFD name that does not exist on disk). Such files remain
/// findable via live search, which returns the exact `OsStr` path.
/// On any failure the temp file created by this call is removed and
/// `Err` returned; callers proceed with the in-memory list anyway, so
/// a write failure never breaks search.
fn write_index_cache(cache_path: &Path, paths: &[PathBuf]) -> std::io::Result<()> {
    if let Some(parent) = cache_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let dir = cache_path.parent().filter(|p| !p.as_os_str().is_empty());
    let (tmp_path, file) = create_index_temp_file(dir)?;
    let result = (|| {
        let mut writer = BufWriter::new(file);
        for path in paths {
            let Some(text) = path.to_str() else {
                continue;
            };
            if text.contains('\n') || text.ends_with('\r') {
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
fn index_walk(walk_root: &Path) -> jwalk::WalkDir {
    let prune_root = walk_root.to_path_buf();
    jwalk::WalkDir::new(walk_root)
        .skip_hidden(false)
        .follow_links(false)
        .process_read_dir(move |_depth, _path, _state, children| {
            // As in live search: skip the per-entry `path()` build unless
            // the root is "/" (the only case `is_pruned` can prune).
            children.retain(|entry| match entry {
                Ok(dir_entry) => {
                    prune_root != Path::new("/") || !is_pruned(&prune_root, &dir_entry.path())
                }
                Err(_) => false,
            });
        })
}

fn collect_index_paths(walk_root: &Path, cancel: &AtomicBool) -> Option<Vec<PathBuf>> {
    let walk = index_walk(walk_root);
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

/// Stream the index walk straight into the cache temp file (the
/// `build_index` path): each accepted path is written as one line as
/// the parallel walk yields it, so memory stays O(1) lines instead of
/// holding every path in RAM. Acceptance rules are exactly
/// [`write_index_cache`]'s (skip non-UTF-8, `\n`-containing, and
/// `\r`-trailing paths), the cancel cadence matches
/// [`collect_index_paths`], and on cancel the temp file is deleted
/// with no cache written. Returns `Ok(true)` when the cache was
/// atomically renamed into place, `Ok(false)` when cancelled.
fn stream_index_cache_from_walk(
    cache_path: &Path,
    walk_root: &Path,
    cancel: &AtomicBool,
) -> std::io::Result<bool> {
    if let Some(parent) = cache_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let dir = cache_path.parent().filter(|p| !p.as_os_str().is_empty());
    let (tmp_path, file) = create_index_temp_file(dir)?;
    let mut writer = BufWriter::new(file);
    let mut checked = 0usize;
    let mut cancelled = false;
    let mut write_result: std::io::Result<()> = Ok(());
    for entry in index_walk(walk_root) {
        let Ok(entry) = entry else { continue };
        if entry.depth() == 0 {
            continue;
        }
        checked += 1;
        if checked.is_multiple_of(CANCEL_CHECK_EVERY) && cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        let path = entry.path();
        let Some(text) = path.to_str() else {
            continue;
        };
        if text.contains('\n') || text.ends_with('\r') {
            continue;
        }
        if let Err(err) = writeln!(writer, "{text}") {
            write_result = Err(err);
            break;
        }
    }
    if cancelled || cancel.load(Ordering::Relaxed) {
        drop(writer);
        let _ = std::fs::remove_file(&tmp_path);
        return Ok(false);
    }
    // Drop the writer before any cleanup/rename below: on a
    // write/flush error the `and_then` chain would otherwise leave
    // `writer` alive while the temp file is removed.
    let flush_result = write_result.and_then(|()| writer.flush());
    drop(writer);
    let result = flush_result.and_then(|()| std::fs::rename(&tmp_path, cache_path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result.map(|()| true)
}

/// Search using the persistent filename-index cache at `cache_path`.
///
/// Cache format: one valid-UTF-8 path per line, no header. Paths
/// that cannot round-trip exactly through the line format are skipped
/// when the cache is written: paths containing `\n`, paths ending
/// with `\r`, and non-UTF-8 paths (`to_str()` is `None`). Such files
/// remain findable via live [`start_search`], which returns the exact
/// `OsStr` path. The superseded v1 cache file next to `cache_path`
/// (written lossily by older code) is never read; on the rebuild path
/// it is removed best-effort — see `remove_stale_v1_cache`.
///
/// Flow: an empty/whitespace query sends `Done { truncated: false }`
/// immediately with no I/O (mirroring live search). If the cache file
/// exists, is non-empty and readable, it is stream-searched
/// line-by-line (see [`stream_search_index_cache`]) capped at
/// [`MAX_RESULTS`], without loading it all into memory. On any cache
/// read problem before any hit was emitted, the cache is treated as
/// missing and rebuilt by walking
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
    search_indexed_filtered(cache_path, walk_root, query, cancel, None)
}

/// [`search_indexed`] with an optional include filter (see
/// [`HitFilter`]): the filter is applied while searching the cached
/// path list, so filtered-out matches do not count toward
/// [`MAX_RESULTS`] and never trigger `truncated`. The cache itself
/// always stores the unfiltered path list. Additionally, each matched
/// hit is existence-validated with `symlink_metadata` inside the
/// include-predicate chain (before the cap is counted in
/// `search_paths_with_include`): a hit whose path no longer exists
/// (deleted since indexing) is dropped — neither emitted, counted
/// toward [`MAX_RESULTS`], nor triggering `truncated`. This check
/// lives only in this indexed layer; the pure [`search_paths`] fn
/// keeps its original semantics for synthetic/test paths. Live
/// search is unaffected (the walker yields real entries).
pub fn search_indexed_filtered(
    cache_path: &Path,
    walk_root: &Path,
    query: String,
    cancel: Arc<AtomicBool>,
    include_filter: Option<HitFilter>,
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

        // Fast path: stream the cache line-by-line (bounded memory).
        // `Completed` means the scan already sent its terminal Done.
        match stream_search_index_cache(&cache_path, &needle, &cancel, include_filter.as_ref(), &tx)
        {
            CacheStreamOutcome::Completed => return,
            CacheStreamOutcome::RetryWithBuild => {}
        }

        // Cache miss / unreadable / empty (or a read error before any
        // batch was emitted): drop any poisoned v1 sibling (best
        // effort) before rebuilding as v2. See `remove_stale_v1_cache`.
        remove_stale_v1_cache(&cache_path);
        let Some(built) = collect_index_paths(&walk_root, &cancel) else {
            // Cancelled during the build walk: send Done promptly.
            let _ = tx.send(SearchBatch::Done { truncated: false });
            return;
        };
        // Best effort: a write failure must not break the search.
        let _ = write_index_cache(&cache_path, &built);

        // Existence validation chained ahead of the caller's filter:
        // `search_paths_with_include` runs the include predicate
        // BEFORE cap counting / truncation, so deleted hits never
        // consume cap. Pure `search_paths` is left untouched. The
        // freshly built list was just collected by the walk, so
        // searching it in memory (via the shared predicate) is fine.
        let existence_filter: HitFilter = Arc::new(move |path: &Path, is_dir: bool| {
            if std::fs::symlink_metadata(path).is_err() {
                return false;
            }
            match &include_filter {
                Some(filter) => filter(path, is_dir),
                None => true,
            }
        });
        let (hits, truncated) = search_paths_with_include(
            &built,
            &query,
            MAX_RESULTS,
            &cancel,
            Some(&existence_filter),
        );
        send_hits(&tx, hits, truncated);
    });
    rx
}

/// Build the filename-index cache at `cache_path` in the background
/// (fire-and-forget): walk `walk_root` with the same rules as live
/// search, streaming each accepted path straight into the cache temp
/// file (see `stream_index_cache_from_walk`) — never holding the
/// whole path list in RAM — then atomically rename it into place,
/// but ONLY on complete success. A cancelled build (cancel flag set
/// before/during the walk, or set again before the rename) leaves
/// any existing cache file untouched, creates no new cache file, and
/// the temp file is cleaned up on failure/cancel. The stale v1
/// sibling is dropped best-effort after a successful write,
/// mirroring the rebuild path of [`search_indexed_filtered`].
///
/// This sends NO `Hits` batches — results are for callers to fetch
/// later via [`search_indexed_filtered`] — just a single
/// `Done { truncated: false }` on success, cancellation, or write
/// failure (a write failure is swallowed: a missing cache is treated
/// as stale and rebuilt next time). The UI spawns this alongside a
/// live search when the cache is missing/stale, and drains/discards
/// the receiver until `Done`/disconnect to know when to stop
/// tracking the build.
pub fn build_index(
    cache_path: &Path,
    walk_root: &Path,
    cancel: Arc<AtomicBool>,
) -> mpsc::Receiver<SearchBatch> {
    let (tx, rx) = mpsc::channel();
    let cache_path = cache_path.to_path_buf();
    let walk_root = walk_root.to_path_buf();
    std::thread::spawn(move || {
        if cancel.load(Ordering::Relaxed) {
            let _ = tx.send(SearchBatch::Done { truncated: false });
            return;
        }
        // Streaming build: cancelled during the walk deletes the
        // temp file and writes no cache. Best effort: a write
        // failure must not break the caller.
        if let Ok(true) = stream_index_cache_from_walk(&cache_path, &walk_root, &cancel) {
            remove_stale_v1_cache(&cache_path);
        }
        let _ = tx.send(SearchBatch::Done { truncated: false });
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
        let cache_path = dir.join("cache-store/folder/filename-index-v2.txt");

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
    fn search_indexed_drops_deleted_source_hit_on_cache_reuse() {
        // Supersedes the former `..._reuses_cache_for_deleted_source`
        // expectation: a cache hit for a since-deleted file must be
        // dropped (existence validated), not served as a nonexistent hit.
        let dir = temp_dir("indexed-reuse-root");
        let cache_dir = temp_dir("indexed-reuse-cache");
        let cache_path = cache_dir.join("folder/filename-index-v2.txt");
        let victim = dir.join("victim-report.txt");
        let keeper = dir.join("keeper-report.txt");
        fs::write(&victim, b"x").unwrap();
        fs::write(&keeper, b"x").unwrap();

        let (hits, _) = collect_indexed(
            &cache_path,
            &dir,
            "report",
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert!(cache_path.exists());

        fs::remove_file(&victim).unwrap();
        // Cache still serves the surviving file; the deleted hit is
        // dropped instead of being emitted.
        let (hits, truncated) = collect_indexed(
            &cache_path,
            &dir,
            "report",
            Arc::new(AtomicBool::new(false)),
        );
        assert!(!truncated);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].path, keeper);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn contains_ascii_ci_folds_ascii_only() {
        assert!(contains_ascii_ci(b"Hello.TXT", b"hello"));
        assert!(contains_ascii_ci(b"Hello.TXT", b"lo.t"));
        assert!(contains_ascii_ci(b"", b""));
        assert!(!contains_ascii_ci(b"Hello.TXT", b"xyz"));
        assert!(!contains_ascii_ci(b"hi", b"hello"));
        // Non-ASCII bytes compare exact on the fast path (no folding).
        assert!(contains_ascii_ci(
            "Änderung".as_bytes(),
            "nderung".as_bytes()
        ));
        assert!(!contains_ascii_ci(
            "Änderung".as_bytes(),
            "änderung".as_bytes()
        ));
    }

    #[test]
    fn search_paths_unicode_fallback_matches_uppercase_umlaut() {
        // ASCII fast path cannot fold Ä<->ä; the documented slow path
        // (both haystack and needle non-ASCII) must preserve the old
        // full-Unicode-lowercase matching for this entry.
        let paths = vec![
            PathBuf::from("/tmp/x/Änderung.txt"),
            PathBuf::from("/tmp/x/other.bin"),
        ];
        for q in ["änderung", "ÄNDERUNG"] {
            let (hits, truncated) = search_paths(&paths, q, 5000, &AtomicBool::new(false));
            assert!(!truncated, "query {q:?}");
            assert_eq!(hits.len(), 1, "query {q:?}: {hits:?}");
            assert!(hits[0].path.ends_with("Änderung.txt"), "{hits:?}");
        }
    }

    #[test]
    fn live_search_unicode_fallback_matches_uppercase_umlaut() {
        let dir = temp_dir("unicode-live");
        fs::write(dir.join("Änderung.txt"), b"x").unwrap();
        fs::write(dir.join("other.bin"), b"x").unwrap();

        let hits = collect(dir.clone(), "änderung", Arc::new(AtomicBool::new(false)));
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(hits[0].path.ends_with("Änderung.txt"));
    }

    #[test]
    fn search_indexed_empty_query_does_no_io() {
        let dir = temp_dir("indexed-empty-root");
        let cache_dir = temp_dir("indexed-empty-cache");
        let cache_path = cache_dir.join("folder/filename-index-v2.txt");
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
        assert_eq!(p, PathBuf::from("/xdgcache/folder/filename-index-v2.txt"));
        // XDG unset + HOME set.
        let p = cache_path_from(None, Some("/home/u".into()));
        assert_eq!(
            p,
            PathBuf::from("/home/u/.cache/folder/filename-index-v2.txt")
        );
        // XDG relative is ignored, HOME wins.
        let p = cache_path_from(Some("relative/cache".into()), Some("/home/u".into()));
        assert_eq!(
            p,
            PathBuf::from("/home/u/.cache/folder/filename-index-v2.txt")
        );
        // Both unset -> temp dir fallback.
        let p = cache_path_from(None, None);
        assert_eq!(p.file_name().unwrap(), "folder-filename-index-v2.txt");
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
    fn build_index_writes_cache_then_search_indexed_finds_paths() {
        let dir = temp_dir("build-index-root");
        let cache_dir = temp_dir("build-index-cache");
        let cache_path = cache_dir.join("folder/filename-index-v2.txt");
        fs::write(dir.join("alpha.txt"), b"x").unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/beta.txt"), b"x").unwrap();

        // build_index is fire-and-forget: no Hits, just Done.
        let rx = build_index(&cache_path, &dir, Arc::new(AtomicBool::new(false)));
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(SearchBatch::Hits(hits)) => {
                panic!("build_index must not send Hits: {hits:?}")
            }
            Ok(SearchBatch::Done { truncated }) => assert!(!truncated),
            Err(e) => panic!("build_index channel closed without Done: {e}"),
        }

        assert!(cache_path.exists(), "cache file not created");
        let content = fs::read_to_string(&cache_path).unwrap();
        assert!(content.contains("alpha.txt"), "{content:?}");
        assert!(content.contains("beta.txt"), "{content:?}");

        // The written cache is served by search_indexed.
        let (hits, truncated) =
            collect_indexed(&cache_path, &dir, "beta", Arc::new(AtomicBool::new(false)));
        assert!(!truncated);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(hits[0].path.ends_with("beta.txt"));

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn build_index_preset_cancelled_leaves_no_cache() {
        let dir = temp_dir("build-index-cancel-root");
        let cache_dir = temp_dir("build-index-cancel-cache");
        let cache_path = cache_dir.join("folder/filename-index-v2.txt");
        fs::write(dir.join("alpha.txt"), b"x").unwrap();

        let rx = build_index(&cache_path, &dir, Arc::new(AtomicBool::new(true)));
        // Prompt Done (completion within the timeout is the assertion),
        // and no cache file: a cancelled build must never write one.
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(SearchBatch::Done { .. }) => {}
            Ok(SearchBatch::Hits(hits)) => {
                panic!("build_index must not send Hits: {hits:?}")
            }
            Err(e) => panic!("build_index channel closed without Done: {e}"),
        }
        assert!(!cache_path.exists(), "cancelled build must not write cache");

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn build_index_cache_lines_equal_tree_paths_sorted() {
        let dir = temp_dir("build-index-lines-root");
        let cache_dir = temp_dir("build-index-lines-cache");
        let cache_path = cache_dir.join("folder/filename-index-v2.txt");
        fs::write(dir.join("alpha.txt"), b"x").unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/beta.txt"), b"x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let bad = std::ffi::OsString::from_vec(b"bad-\xff.txt".to_vec());
            fs::write(dir.join(&bad), b"x").unwrap();
        }

        let rx = build_index(&cache_path, &dir, Arc::new(AtomicBool::new(false)));
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(SearchBatch::Done { .. }) => {}
            other => panic!("expected Done, got {other:?}"),
        }

        // Order-insensitive: parallel walk arrival order may vary.
        let content = fs::read_to_string(&cache_path).unwrap();
        let mut lines: Vec<&str> = content.lines().collect();
        lines.sort_unstable();
        let mut expected = [
            dir.join("alpha.txt").to_string_lossy().into_owned(),
            dir.join("sub").to_string_lossy().into_owned(),
            dir.join("sub/beta.txt").to_string_lossy().into_owned(),
        ];
        expected.sort();
        let expected_refs: Vec<&str> = expected.iter().map(String::as_str).collect();
        assert_eq!(lines, expected_refs, "cache lines: {content:?}");
        assert!(
            !content.contains('\u{FFFD}'),
            "non-UTF8 path skipped: {content:?}"
        );

        #[cfg(unix)]
        {
            // Live search still finds the non-UTF8-named file exactly.
            let hits = collect(dir.clone(), "bad-", Arc::new(AtomicBool::new(false)));
            assert!(
                hits.iter().any(|h| h.path.to_str().is_none()),
                "live search misses non-UTF8 path: {hits:?}"
            );
        }

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn search_indexed_build_does_not_prune_nested_proc() {
        let dir = temp_dir("indexed-proc-root");
        let cache_dir = temp_dir("indexed-proc-cache");
        let cache_path = cache_dir.join("folder/filename-index-v2.txt");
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

    #[cfg(unix)]
    #[test]
    fn search_indexed_skips_non_utf8_paths_in_cache_but_live_search_finds_them() {
        use std::os::unix::ffi::OsStringExt;

        let dir = temp_dir("indexed-nonutf8-root");
        let cache_dir = temp_dir("indexed-nonutf8-cache");
        let cache_path = cache_dir.join("folder/filename-index-v2.txt");

        // Real filename with an invalid-UTF-8 byte (0xFF).
        let bad_name = std::ffi::OsString::from_vec(b"bad-\xff.txt".to_vec());
        let bad_path = dir.join(&bad_name);
        fs::write(&bad_path, b"x").unwrap();
        assert!(bad_path.to_str().is_none(), "fixture must be non-UTF-8");
        // A normal UTF-8 match keeps the cache non-empty on reuse.
        let keeper = dir.join("bad-keeper.txt");
        fs::write(&keeper, b"x").unwrap();

        // First call builds the cache (and searches the in-memory list,
        // which still holds the exact non-UTF-8 path).
        let (hits, truncated) =
            collect_indexed(&cache_path, &dir, "bad", Arc::new(AtomicBool::new(false)));
        assert!(!truncated);
        assert!(hits.iter().any(|h| h.path == bad_path), "{hits:?}");
        assert!(hits.iter().any(|h| h.path == keeper), "{hits:?}");

        // The cache must not contain the lossily mangled (U+FFFD) name.
        let cache_text = fs::read_to_string(&cache_path).unwrap();
        assert!(
            !cache_text.contains('\u{FFFD}'),
            "cache contains mangled non-UTF-8 path: {cache_text:?}"
        );
        assert!(cache_text.contains("bad-keeper.txt"), "{cache_text:?}");

        // Reuse: the mangled path must not be served as a (nonexistent)
        // hit, and the skipped exact path is absent from cache results;
        // the keeper is still found via the cache.
        let (hits, truncated) =
            collect_indexed(&cache_path, &dir, "bad", Arc::new(AtomicBool::new(false)));
        assert!(!truncated);
        let mangled = dir.join("bad-\u{FFFD}.txt");
        assert!(
            !hits.iter().any(|h| h.path == mangled),
            "cache served mangled path: {hits:?}"
        );
        assert!(
            !hits.iter().any(|h| h.path == bad_path),
            "skipped non-UTF-8 path must not come from cache: {hits:?}"
        );
        assert!(hits.iter().any(|h| h.path == keeper), "{hits:?}");

        // Live search (existing start_search via collect) still returns
        // the exact OsStr path for the non-UTF-8 file.
        let live_hits = collect(dir.clone(), "bad", Arc::new(AtomicBool::new(false)));
        assert!(
            live_hits.iter().any(|h| h.path == bad_path),
            "live search must find exact non-UTF-8 path: {live_hits:?}"
        );

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn search_indexed_ignores_and_removes_seeded_v1_cache() {
        let dir = temp_dir("indexed-v1seed-root");
        let cache_dir = temp_dir("indexed-v1seed-cache");
        let folder = cache_dir.join("folder");
        fs::create_dir_all(&folder).unwrap();
        let v2_path = folder.join("filename-index-v2.txt");
        let v1_path = folder.join("filename-index-v1.txt");

        // Pre-seed a poisoned v1 cache (old lossy format): a mangled
        // line for a file that does not exist, matching query "ghost".
        let mangled = dir.join("ghost-\u{FFFD}.txt");
        fs::write(&v1_path, format!("{}\n", mangled.display())).unwrap();
        // A real matching file the v2 build must find instead.
        let real = dir.join("ghost-real.txt");
        fs::write(&real, b"x").unwrap();
        assert!(!v2_path.exists());

        let (hits, truncated) =
            collect_indexed(&v2_path, &dir, "ghost", Arc::new(AtomicBool::new(false)));
        assert!(!truncated);
        assert!(
            !hits.iter().any(|h| h.path == mangled),
            "poisoned v1 hit must not be served: {hits:?}"
        );
        assert!(hits.iter().any(|h| h.path == real), "{hits:?}");
        assert!(v2_path.exists(), "v2 cache must be built");
        assert!(!v1_path.exists(), "stale v1 cache must be removed");
        let v2_text = fs::read_to_string(&v2_path).unwrap();
        assert!(!v2_text.contains('\u{FFFD}'), "{v2_text:?}");

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&cache_dir);
    }

    fn collect_filtered(
        root: PathBuf,
        query: &str,
        cancel: Arc<AtomicBool>,
        include_filter: Option<HitFilter>,
    ) -> Vec<SearchHit> {
        let rx = start_search_filtered(root, query.to_string(), cancel, include_filter);
        let mut hits = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!remaining.is_zero(), "filtered search timed out");
            match rx.recv_timeout(remaining) {
                Ok(SearchBatch::Hits(batch)) => hits.extend(batch),
                Ok(SearchBatch::Done { .. }) => break,
                Err(e) => panic!("filtered search channel closed without Done: {e}"),
            }
        }
        hits
    }

    fn collect_indexed_filtered(
        cache_path: &Path,
        root: &Path,
        query: &str,
        cancel: Arc<AtomicBool>,
        include_filter: Option<HitFilter>,
    ) -> (Vec<SearchHit>, bool) {
        let rx =
            search_indexed_filtered(cache_path, root, query.to_string(), cancel, include_filter);
        let mut hits = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!remaining.is_zero(), "filtered indexed search timed out");
            match rx.recv_timeout(remaining) {
                Ok(SearchBatch::Hits(batch)) => hits.extend(batch),
                Ok(SearchBatch::Done { truncated }) => return (hits, truncated),
                Err(e) => panic!("filtered indexed search channel closed without Done: {e}"),
            }
        }
    }

    fn skipme_filter() -> HitFilter {
        Arc::new(|path: &Path, _is_dir: bool| !path.to_string_lossy().contains("skipme"))
    }

    #[test]
    fn filtered_live_search_excludes_filtered_hits() {
        let dir = temp_dir("filtered-live");
        fs::write(dir.join("match-keep.txt"), b"x").unwrap();
        fs::write(dir.join("match-skipme.txt"), b"x").unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/match-skipme-deep.txt"), b"x").unwrap();
        fs::write(dir.join("sub/match-keep2.txt"), b"x").unwrap();

        let hits = collect_filtered(
            dir.clone(),
            "match",
            Arc::new(AtomicBool::new(false)),
            Some(skipme_filter()),
        );
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(hits.len(), 2, "{hits:?}");
        assert!(hits
            .iter()
            .all(|h| !h.path.to_string_lossy().contains("skipme")));
        assert!(hits.iter().any(|h| h.path.ends_with("match-keep.txt")));
        assert!(hits.iter().any(|h| h.path.ends_with("match-keep2.txt")));
    }

    #[test]
    fn filtered_cap_counts_only_included_hits() {
        let paths = vec![
            PathBuf::from("/tmp/x/match-skipme1.txt"),
            PathBuf::from("/tmp/x/match-keep1.txt"),
            PathBuf::from("/tmp/x/match-skipme2.txt"),
            PathBuf::from("/tmp/x/match-keep2.txt"),
            PathBuf::from("/tmp/x/match-keep3.txt"),
        ];
        let cancel = AtomicBool::new(false);
        let filter = skipme_filter();
        // Included matches == cap (2 kept before keep3 would exceed):
        // cap 3 admits all three keeps without truncation, even though
        // 5 raw matches exist.
        let (hits, truncated) =
            search_paths_with_include(&paths, "match", 3, &cancel, Some(&filter));
        assert_eq!(hits.len(), 3, "{hits:?}");
        assert!(!truncated);
        assert!(hits
            .iter()
            .all(|h| !h.path.to_string_lossy().contains("skipme")));
        // Cap 2: the third included match truncates.
        let (hits, truncated) =
            search_paths_with_include(&paths, "match", 2, &cancel, Some(&filter));
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert!(truncated);
    }

    #[test]
    fn filtered_indexed_search_excludes_filtered_hits() {
        let dir = temp_dir("filtered-indexed-root");
        let cache_dir = temp_dir("filtered-indexed-cache");
        let cache_path = cache_dir.join("folder/filename-index-v2.txt");
        fs::write(dir.join("match-keep.txt"), b"x").unwrap();
        fs::write(dir.join("match-skipme.txt"), b"x").unwrap();

        // Build the cache with the unfiltered variant first.
        let (hits, truncated) =
            collect_indexed(&cache_path, &dir, "match", Arc::new(AtomicBool::new(false)));
        assert!(!truncated);
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert!(cache_path.exists());

        let (hits, truncated) = collect_indexed_filtered(
            &cache_path,
            &dir,
            "match",
            Arc::new(AtomicBool::new(false)),
            Some(skipme_filter()),
        );
        assert!(!truncated);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(hits[0].path.ends_with("match-keep.txt"));

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn streaming_indexed_search_handles_invalid_utf8_deleted_and_crlf() {
        // Manually-written cache (not built by a walk): valid keeper and
        // CRLF keeper lines survive; deleted, non-matching, invalid-UTF-8,
        // and literal U+FFFD lines are dropped without poisoning the rest.
        // walk_root is a separate EMPTY dir, so a rebuild fallback (the old
        // whole-cache poisoning behaviour) cannot resurrect hits; an
        // uncached real file must likewise never appear.
        let files = temp_dir("stream-files");
        let cache_dir = temp_dir("stream-cache");
        let walk_root = temp_dir("stream-empty-walk");
        let cache_path = cache_dir.join("folder/filename-index-v2.txt");
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        let keeper = files.join("keeper-report.txt");
        let crlf = files.join("crlf-report.txt");
        let uncached = files.join("uncached-report.txt");
        fs::write(&keeper, b"x").unwrap();
        fs::write(&crlf, b"x").unwrap();
        fs::write(&uncached, b"x").unwrap();
        let deleted = files.join("gone-report.txt");
        let ghost = files.join("ghost-\u{FFFD}-report.txt");
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(keeper.as_os_str().as_encoded_bytes());
        bytes.push(b'\n');
        bytes.extend_from_slice(deleted.as_os_str().as_encoded_bytes());
        bytes.push(b'\n');
        bytes.extend_from_slice(b"/nonexistent/other.bin\n");
        // Invalid-UTF-8 line (raw 0xFF): lossy path will not exist -> dropped.
        bytes.extend_from_slice(files.as_os_str().as_encoded_bytes());
        bytes.extend_from_slice(b"/bad-\xff-report.txt\n");
        // Literal U+FFFD filename (valid UTF-8, nonexistent) -> dropped.
        bytes.extend_from_slice(ghost.as_os_str().as_encoded_bytes());
        bytes.push(b'\n');
        bytes.push(b'\n'); // empty line, skipped
                           // CRLF-terminated keeper line.
        bytes.extend_from_slice(crlf.as_os_str().as_encoded_bytes());
        bytes.extend_from_slice(b"\r\n");
        fs::write(&cache_path, &bytes).unwrap();

        let (hits, truncated) = collect_indexed(
            &cache_path,
            &walk_root,
            "report",
            Arc::new(AtomicBool::new(false)),
        );
        assert!(!truncated, "{hits:?}");
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert!(hits.iter().any(|h| h.path == keeper), "{hits:?}");
        assert!(hits.iter().any(|h| h.path == crlf), "{hits:?}");
        assert!(!hits.iter().any(|h| h.path == uncached), "{hits:?}");
        assert!(!hits.iter().any(|h| h.path == deleted), "{hits:?}");
        assert!(!hits.iter().any(|h| h.path == ghost), "{hits:?}");
        let _ = fs::remove_dir_all(&files);
        let _ = fs::remove_dir_all(&cache_dir);
        let _ = fs::remove_dir_all(&walk_root);
    }

    #[test]
    fn streaming_indexed_truncated_only_when_survivor_beyond_cap() {
        // Duplicate lines for one real file are the cheapest survivors:
        // MAX_RESULTS of them fill the cap exactly.
        let files = temp_dir("stream-cap-files");
        let cache_dir = temp_dir("stream-cap-cache");
        let walk_root = temp_dir("stream-cap-empty-walk");
        let cache_path = cache_dir.join("folder/filename-index-v2.txt");
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        let keeper = files.join("capmatch.txt");
        fs::write(&keeper, b"x").unwrap();
        let keeper_line = format!("{}\n", keeper.display());
        let deleted_line = format!("{}\n", files.join("gone-capmatch.txt").display());

        // Exactly cap survivors, then only DELETED matches beyond the cap:
        // not truncated (a deleted/filtered candidate is not a survivor).
        let mut content = keeper_line.repeat(MAX_RESULTS);
        content.push_str(&deleted_line.repeat(8));
        fs::write(&cache_path, &content).unwrap();
        let (hits, truncated) = collect_indexed(
            &cache_path,
            &walk_root,
            "capmatch",
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(hits.len(), MAX_RESULTS, "{hits:?}");
        assert!(!truncated);

        // One more SURVIVOR beyond the cap -> truncated, still cap hits.
        let mut content = keeper_line.repeat(MAX_RESULTS + 1);
        content.push_str(&deleted_line.repeat(8));
        fs::write(&cache_path, &content).unwrap();
        let (hits, truncated) = collect_indexed(
            &cache_path,
            &walk_root,
            "capmatch",
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(hits.len(), MAX_RESULTS, "{hits:?}");
        assert!(truncated);
        let _ = fs::remove_dir_all(&files);
        let _ = fs::remove_dir_all(&cache_dir);
        let _ = fs::remove_dir_all(&walk_root);
    }

    #[test]
    fn streaming_indexed_large_cache_completes() {
        // Perf sanity only (no timing assert): a 50k-line hand-written
        // cache is scanned to EOF and yields just the matching survivors.
        let files = temp_dir("stream-large-files");
        let cache_dir = temp_dir("stream-large-cache");
        let walk_root = temp_dir("stream-large-empty-walk");
        let cache_path = cache_dir.join("folder/filename-index-v2.txt");
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        let keeper = files.join("uniqneedle-keeper.txt");
        fs::write(&keeper, b"x").unwrap();
        let mut content = String::new();
        content.push_str(&format!("{}\n", keeper.display()));
        for i in 0..50_000 {
            content.push_str(&format!("/nonexistent/zzz{i}.bin\n"));
        }
        content.push_str(&format!("{}\n", keeper.display()));
        fs::write(&cache_path, &content).unwrap();
        let (hits, truncated) = collect_indexed(
            &cache_path,
            &walk_root,
            "uniqneedle",
            Arc::new(AtomicBool::new(false)),
        );
        assert!(!truncated);
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert!(hits.iter().all(|h| h.path == keeper), "{hits:?}");
        let _ = fs::remove_dir_all(&files);
        let _ = fs::remove_dir_all(&cache_dir);
        let _ = fs::remove_dir_all(&walk_root);
    }

    #[test]
    fn streaming_empty_cache_file_falls_back_to_build() {
        // An existing but empty cache is treated as missing (historical
        // read_index_cache semantics) and rebuilt by walking.
        let dir = temp_dir("stream-emptycache-root");
        let cache_dir = temp_dir("stream-emptycache-cache");
        let cache_path = cache_dir.join("folder/filename-index-v2.txt");
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(&cache_path, b"").unwrap();
        fs::write(dir.join("built-needle.txt"), b"x").unwrap();
        let (hits, truncated) = collect_indexed(
            &cache_path,
            &dir,
            "needle",
            Arc::new(AtomicBool::new(false)),
        );
        assert!(!truncated);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(hits[0].path.ends_with("built-needle.txt"));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn streaming_cache_read_error_falls_back_to_build() {
        // A directory at cache_path: open succeeds on unix but the first
        // read fails (EISDIR) before any batch is emitted, so the search
        // falls back to building by walking (cache write then fails
        // silently over the directory, which must not break search).
        let dir = temp_dir("stream-direrr-root");
        let cache_dir = temp_dir("stream-direrr-cache");
        let cache_path = cache_dir.join("folder/filename-index-v2.txt");
        fs::create_dir_all(&cache_path).unwrap();
        fs::write(dir.join("direrr-needle.txt"), b"x").unwrap();
        let (hits, truncated) = collect_indexed(
            &cache_path,
            &dir,
            "needle",
            Arc::new(AtomicBool::new(false)),
        );
        assert!(!truncated);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(hits[0].path.ends_with("direrr-needle.txt"));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&cache_dir);
    }
}
