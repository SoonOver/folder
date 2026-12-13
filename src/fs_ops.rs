use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub modified: Option<SystemTime>,
    pub mode: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Size,
    Modified,
}

pub fn list_entries(dir: &Path, show_hidden: bool) -> Result<Vec<Entry>, String> {
    let read_dir = fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;

    let mut entries = Vec::new();
    for item in read_dir {
        let Ok(item) = item else { continue };
        let path = item.path();
        let name = item.file_name().to_string_lossy().into_owned();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        let is_dir = path.is_dir();
        let size = if is_dir { None } else { Some(metadata.len()) };
        #[cfg(unix)]
        let mode = Some(metadata.permissions().mode());
        #[cfg(not(unix))]
        let mode = None;
        entries.push(Entry {
            name,
            path,
            is_dir,
            size,
            modified: metadata.modified().ok(),
            mode,
        });
    }

    sort_entries(&mut entries, SortKey::Name, true);
    Ok(entries)
}

fn compare_names(a: &Entry, b: &Entry) -> Ordering {
    a.name
        .to_lowercase()
        .cmp(&b.name.to_lowercase())
        .then_with(|| a.name.cmp(&b.name))
}

#[allow(clippy::ptr_arg)] // signature fixed by the task brief
pub fn sort_entries(entries: &mut Vec<Entry>, key: SortKey, ascending: bool) {
    entries.sort_by(|a, b| match (a.is_dir, b.is_dir) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => {
            let ord = match key {
                SortKey::Name => compare_names(a, b),
                SortKey::Size => a
                    .size
                    .unwrap_or(0)
                    .cmp(&b.size.unwrap_or(0))
                    .then_with(|| compare_names(a, b)),
                SortKey::Modified => a
                    .modified
                    .cmp(&b.modified)
                    .then_with(|| compare_names(a, b)),
            };
            if ascending {
                ord
            } else {
                ord.reverse()
            }
        }
    });
}

pub fn filter_entries<'a>(entries: &'a [Entry], query: &str) -> Vec<&'a Entry> {
    if query.is_empty() {
        return entries.iter().collect();
    }
    let needle = query.to_lowercase();
    entries
        .iter()
        .filter(|e| e.name.to_lowercase().contains(&needle))
        .collect()
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let exponent = ((bytes.ilog(1024)) as usize).min(UNITS.len() - 1);
    let value = bytes as f64 / 1024f64.powi(exponent as i32);
    format!("{value:.2} {}", UNITS[exponent])
}

fn path_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn ensure_absent(path: &Path) -> Result<(), String> {
    if path_exists(path) {
        Err(format!("{}: sudah ada", path.display()))
    } else {
        Ok(())
    }
}

/// Canonical form of `path`, resolving the nearest existing ancestor when
/// `path` itself does not exist yet.
fn canonicalize_closest(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canon) = fs::canonicalize(&current) {
            let mut resolved = canon;
            for part in suffix.iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
                suffix.push(name.to_os_string());
                current = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

fn ensure_not_into_itself(src: &Path, dst: &Path) -> Result<(), String> {
    let Ok(metadata) = fs::symlink_metadata(src) else {
        return Ok(());
    };
    if !metadata.is_dir() {
        return Ok(());
    }
    let src_canon = fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf());
    let dst_canon = canonicalize_closest(dst);
    if dst_canon == src_canon || dst_canon.starts_with(&src_canon) {
        return Err(format!(
            "{}: tidak bisa dimasukkan ke dalam {}",
            dst.display(),
            src.display()
        ));
    }
    Ok(())
}

pub fn create_dir(path: &Path) -> Result<(), String> {
    ensure_absent(path)?;
    fs::create_dir(path).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn create_empty_file(path: &Path) -> Result<(), String> {
    ensure_absent(path)?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(())
}

pub fn rename_entry(from: &Path, to: &Path) -> Result<(), String> {
    ensure_absent(to)?;
    ensure_not_into_itself(from, to)?;
    fs::rename(from, to).map_err(|e| format!("{} -> {}: {e}", from.display(), to.display()))
}

fn copy_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    ensure_absent(dst)?;
    let metadata = fs::symlink_metadata(src).map_err(|e| format!("{}: {e}", src.display()))?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        let target = fs::read_link(src).map_err(|e| format!("{}: {e}", src.display()))?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, dst).map_err(|e| format!("{}: {e}", dst.display()))?;
        #[cfg(not(unix))]
        {
            let _ = target;
            return Err(format!("{}: symlink tidak didukung", src.display()));
        }
        Ok(())
    } else if file_type.is_dir() {
        fs::create_dir(dst).map_err(|e| format!("{}: {e}", dst.display()))?;
        let read_dir = fs::read_dir(src).map_err(|e| format!("{}: {e}", src.display()))?;
        for item in read_dir {
            let item = item.map_err(|e| format!("{}: {e}", src.display()))?;
            copy_recursive(&item.path(), &dst.join(item.file_name()))?;
        }
        Ok(())
    } else if file_type.is_file() {
        fs::copy(src, dst).map_err(|e| format!("{} -> {}: {e}", src.display(), dst.display()))?;
        Ok(())
    } else {
        // FIFO/socket/device: opening one (e.g. `fs::copy` on a FIFO)
        // can block forever, so never open it.
        #[cfg(unix)]
        let kind = {
            use std::os::unix::fs::FileTypeExt;
            if file_type.is_fifo() {
                "fifo"
            } else if file_type.is_socket() {
                "socket"
            } else if file_type.is_char_device() {
                "char device"
            } else if file_type.is_block_device() {
                "block device"
            } else {
                "device/unknown"
            }
        };
        #[cfg(not(unix))]
        let kind = "fifo/socket/device";
        Err(format!(
            "cannot copy special file {} ({kind})",
            src.display()
        ))
    }
}

pub fn copy_entry(src: &Path, dst: &Path) -> Result<(), String> {
    ensure_absent(dst)?;
    ensure_not_into_itself(src, dst)?;
    match copy_recursive(src, dst) {
        Ok(()) => Ok(()),
        Err(e) => {
            // dst did not exist before, so removing a partial copy is safe.
            let _ = delete_permanent(dst);
            Err(e)
        }
    }
}

fn is_cross_device(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::CrossesDevices || error.raw_os_error() == Some(18)
}

pub fn move_entry(src: &Path, dst: &Path) -> Result<(), String> {
    ensure_absent(dst)?;
    ensure_not_into_itself(src, dst)?;
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if is_cross_device(&e) => {
            copy_entry(src, dst)?;
            delete_permanent(src).map_err(|err| {
                format!(
                    "gagal menghapus asal {} setelah menyalin ke {}: {err}",
                    src.display(),
                    dst.display()
                )
            })
        }
        Err(e) => Err(format!("{} -> {}: {e}", src.display(), dst.display())),
    }
}

pub fn trash_entry(path: &Path) -> Result<(), String> {
    trash::delete(path).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn delete_permanent(path: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if metadata.is_dir() {
        fs::remove_dir_all(path).map_err(|e| format!("{}: {e}", path.display()))
    } else {
        fs::remove_file(path).map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// One entry of the freedesktop trash at the single-user trash root
/// (`$XDG_DATA_HOME/Trash` or `$HOME/.local/share/Trash`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashEntry {
    pub info_path: PathBuf,
    pub payload_path: PathBuf,
    pub trashed_name: String,
    pub original_path: PathBuf,
    pub deletion_date: Option<String>,
    pub is_dir: bool,
}

fn trash_root_from(xdg_data_home: Option<PathBuf>, home: Option<PathBuf>) -> PathBuf {
    if let Some(xdg) = xdg_data_home {
        if xdg.is_absolute() {
            return xdg.join("Trash");
        }
    }
    if let Some(home) = home {
        if !home.as_os_str().is_empty() {
            return home.join(".local/share/Trash");
        }
    }
    std::env::temp_dir().join("folder-trash")
}

fn trash_root() -> PathBuf {
    trash_root_from(
        std::env::var_os("XDG_DATA_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
}

/// Percent-decode a trashinfo `Path=` value. A `%` followed by two hex
/// digits decodes to that byte; otherwise the `%` (and following chars)
/// stay literal. Bytes are reassembled lossily, so a decoded invalid
/// UTF-8 sequence becomes U+FFFD rather than panicking — such an
/// original path will simply not restore to its exact bytes.
fn percent_decode(s: &str) -> String {
    fn hex_value(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    // Decode purely from the byte slice: slicing `s` at byte indices
    // would panic when a %-candidate is followed by a multibyte char.
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let decoded = if bytes[i] == b'%' && i + 2 < bytes.len() {
            match (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                (Some(hi), Some(lo)) => Some((hi << 4) | lo),
                _ => None,
            }
        } else {
            None
        };
        match decoded {
            Some(v) => {
                out.push(v);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `(original_path, deletion_date)` parsed from a `.trashinfo` file.
/// Err when unreadable, when there is no `Path=` line, or when the
/// decoded path is not absolute.
fn parse_trashinfo(info_path: &Path) -> Result<(PathBuf, Option<String>), String> {
    let raw = fs::read(info_path)
        .map_err(|e| format!("{}: cannot read trash info: {e}", info_path.display()))?;
    let text = String::from_utf8_lossy(&raw);
    let mut original: Option<PathBuf> = None;
    let mut deletion_date: Option<String> = None;
    for line in text.lines() {
        // First wins: a later duplicate line must not poison (or
        // replace) the entry the first line established.
        if let Some(value) = line.strip_prefix("Path=") {
            if original.is_none() {
                let decoded = percent_decode(value.trim());
                let candidate = PathBuf::from(&decoded);
                if !candidate.is_absolute() {
                    return Err(format!(
                        "{}: trash info Path is not absolute: {decoded}",
                        info_path.display()
                    ));
                }
                original = Some(candidate);
            }
        } else if let Some(value) = line.strip_prefix("DeletionDate=") {
            if deletion_date.is_none() {
                deletion_date = Some(value.trim().to_string());
            }
        }
    }
    match original {
        Some(path) => Ok((path, deletion_date)),
        None => Err(format!(
            "{}: trash info has no Path line",
            info_path.display()
        )),
    }
}

fn trashed_name_from(info_file_name: &str) -> &str {
    info_file_name
        .strip_suffix(".trashinfo")
        .unwrap_or(info_file_name)
}

/// A stem is safe as a payload name only when it is a single normal
/// path component: non-empty and not `.`/`..` (which would resolve
/// the payload to `files/` or the Trash root itself).
fn valid_trash_stem(stem: &str) -> bool {
    if stem.is_empty() || stem == "." || stem == ".." {
        return false;
    }
    let mut components = Path::new(stem).components();
    matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none()
}

pub fn list_trash() -> Vec<TrashEntry> {
    list_trash_in(&trash_root())
}

/// List trash entries under `root`. Reads `root/info/*.trashinfo`;
/// a missing info dir yields an empty vec. Entries are skipped (not
/// errors) when the info file is unreadable/malformed (no `Path=`
/// line or a non-absolute path) or when the payload in `root/files`
/// does not exist — orphan infos stay invisible.
///
/// Sorted by deletion date descending (`None` dates last), then by
/// trashed name ascending.
pub fn list_trash_in(root: &Path) -> Vec<TrashEntry> {
    let info_dir = root.join("info");
    let files_dir = root.join("files");
    let Ok(read_dir) = fs::read_dir(&info_dir) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for item in read_dir.flatten() {
        let info_path = item.path();
        let file_name = item.file_name().to_string_lossy().into_owned();
        let Some(trashed_name) = file_name.strip_suffix(".trashinfo") else {
            continue;
        };
        if !valid_trash_stem(trashed_name) {
            continue;
        }
        let Ok((original_path, deletion_date)) = parse_trashinfo(&info_path) else {
            continue;
        };
        let payload_path = files_dir.join(trashed_name);
        let Ok(metadata) = fs::symlink_metadata(&payload_path) else {
            continue;
        };
        entries.push(TrashEntry {
            info_path,
            payload_path,
            trashed_name: trashed_name.to_string(),
            original_path,
            deletion_date,
            // symlink_metadata: a symlink (even to a dir) is not a dir.
            is_dir: metadata.file_type().is_dir(),
        });
    }
    entries.sort_by(|a, b| match (&a.deletion_date, &b.deletion_date) {
        (Some(x), Some(y)) => y.cmp(x).then_with(|| a.trashed_name.cmp(&b.trashed_name)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.trashed_name.cmp(&b.trashed_name),
    });
    entries
}

/// Restore the payload named by `info_path` to its original path and
/// return that path. Recreates the original parent chain if it was
/// deleted. Refuses to overwrite an existing original (payload and
/// info untouched). Payloads move via [`move_entry`] (rename, with
/// copy+delete cross-device fallback), so a symlink payload restores
/// as a symlink.
///
/// Info cleanup is best-effort: if removing the info file fails after
/// the payload moved, this still returns `Ok(restored)` — the stale
/// info is self-healing because [`list_trash_in`] skips infos whose
/// payload is gone.
///
/// Trust model: restore trusts the recorded absolute original path
/// from the `.trashinfo`. The collision guard prevents overwriting
/// existing files, but a crafted trashinfo inside the user's own
/// Trash dir could aim a restore at any absent path (including
/// recreating its parents). That is acceptable for a local
/// single-user file manager — the trash dir is user-writable and
/// restore is user-initiated — and the UI should confirm restores.
/// The absent-check then rename is a check-then-rename window on
/// Unix (an atomic `renameat2` NOREPLACE is out of scope), matching
/// the app-wide `move_entry` pattern.
pub fn restore_trash_entry(info_path: &Path) -> Result<PathBuf, String> {
    let file_name = info_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| format!("{}: trash info has no file name", info_path.display()))?;
    let stem = trashed_name_from(&file_name);
    if !valid_trash_stem(stem) {
        return Err(format!(
            "{}: invalid trash stem {stem:?} in info file name",
            info_path.display()
        ));
    }
    let (original_path, _date) = parse_trashinfo(info_path)
        .map_err(|e| format!("cannot restore {}: {e}", info_path.display()))?;
    let info_dir = info_path.parent().ok_or_else(|| {
        format!(
            "{}: trash info has no parent directory",
            info_path.display()
        )
    })?;
    let root = info_dir.parent().ok_or_else(|| {
        format!(
            "{}: trash info is not under a Trash root",
            info_path.display()
        )
    })?;
    let payload_path = root.join("files").join(stem);
    if fs::symlink_metadata(&payload_path).is_err() {
        return Err(format!(
            "{}: trashed file missing ({})",
            info_path.display(),
            payload_path.display()
        ));
    }
    ensure_absent(&original_path)?;
    if let Some(parent) = original_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
    }
    move_entry(&payload_path, &original_path)
        .map_err(|e| format!("cannot restore {}: {e}", payload_path.display()))?;
    let _ = fs::remove_file(info_path);
    Ok(original_path)
}

pub fn empty_trash() -> Result<usize, String> {
    empty_trash_in(&trash_root())
}

/// Permanently remove every payload in `root/files` and every
/// `*.trashinfo` in `root/info`. Returns the number of payloads
/// removed. Missing dirs are fine (`Ok(0)` when both are missing);
/// other `read_dir` errors (e.g. permissions) are recorded as the
/// first error instead of being mistaken for an empty dir.
/// All entries are attempted: on the first failure the rest are
/// still removed and that first error is returned at the end
/// (partial-empty semantics).
///
/// Only direct children of `files/` and `info/` are iterated. Removal
/// keys off `symlink_metadata`, so a symlink payload (even to a dir)
/// is unlinked, never followed; a real dir payload is removed with
/// `remove_dir_all`, which unlinks (not follows) symlinks inside it.
pub fn empty_trash_in(root: &Path) -> Result<usize, String> {
    let mut first_error: Option<String> = None;
    let mut removed = 0usize;

    let files_dir = root.join("files");
    let files_read = match fs::read_dir(&files_dir) {
        Ok(read_dir) => Some(read_dir),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            first_error.get_or_insert_with(|| format!("{}: {e}", files_dir.display()));
            None
        }
    };
    if let Some(read_dir) = files_read {
        for item in read_dir {
            let path = match item {
                Ok(item) => item.path(),
                Err(e) => {
                    first_error.get_or_insert_with(|| format!("{}: {e}", files_dir.display()));
                    continue;
                }
            };
            match remove_payload(&path) {
                Ok(()) => removed += 1,
                Err(e) => {
                    first_error.get_or_insert(e);
                }
            }
        }
    }

    let info_dir = root.join("info");
    let info_read = match fs::read_dir(&info_dir) {
        Ok(read_dir) => Some(read_dir),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            first_error.get_or_insert_with(|| format!("{}: {e}", info_dir.display()));
            None
        }
    };
    if let Some(read_dir) = info_read {
        for item in read_dir {
            let path = match item {
                Ok(item) => item.path(),
                Err(e) => {
                    first_error.get_or_insert_with(|| format!("{}: {e}", info_dir.display()));
                    continue;
                }
            };
            if path
                .file_name()
                .map(|n| n.to_string_lossy().ends_with(".trashinfo"))
                .unwrap_or(false)
            {
                if let Err(e) = fs::remove_file(&path) {
                    first_error.get_or_insert_with(|| format!("{}: {e}", path.display()));
                }
            }
        }
    }

    match first_error {
        Some(e) => Err(e),
        None => Ok(removed),
    }
}

fn remove_payload(path: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let file_type = metadata.file_type();
    if file_type.is_dir() && !file_type.is_symlink() {
        fs::remove_dir_all(path).map_err(|e| format!("{}: {e}", path.display()))
    } else {
        fs::remove_file(path).map_err(|e| format!("{}: {e}", path.display()))
    }
}

pub fn find_collisions(sources: &[PathBuf], dest_dir: &Path) -> Vec<PathBuf> {
    let mut collisions = Vec::new();
    for source in sources {
        let Some(name) = source.file_name() else {
            continue;
        };
        let dst = dest_dir.join(name);
        if source.as_path() == dst.as_path() {
            continue;
        }
        if path_exists(&dst) {
            let same_file = match (fs::canonicalize(source), fs::canonicalize(&dst)) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            };
            if !same_file {
                collisions.push(dst);
            }
        }
    }
    collisions
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before epoch")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("folder-test-{tag}-{}-{unique}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    fn entry(name: &str, is_dir: bool, size: Option<u64>) -> Entry {
        Entry {
            name: name.to_string(),
            path: PathBuf::from(name),
            is_dir,
            size,
            modified: None,
            mode: None,
        }
    }

    #[test]
    fn list_puts_folders_first_and_hides_dotfiles() {
        let dir = temp_dir("list");
        fs::create_dir(dir.join("a_dir")).unwrap();
        fs::write(dir.join("b.txt"), b"b").unwrap();
        fs::write(dir.join(".hid"), b"h").unwrap();

        let visible = list_entries(&dir, false).unwrap();
        let names: Vec<&str> = visible.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["a_dir", "b.txt"]);
        assert!(visible[0].is_dir);
        assert_eq!(visible[0].size, None);
        assert_eq!(visible[1].size, Some(1));

        let all = list_entries(&dir, true).unwrap();
        let names: Vec<&str> = all.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names.len(), 3);
        assert!(
            names.contains(&".hid"),
            "hidden shown when requested: {names:?}"
        );

        // Broken symlinks list as non-dir entries (unix only).
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("no-such-target", dir.join("broken-link")).unwrap();
            let with_link = list_entries(&dir, false).unwrap();
            let link = with_link
                .iter()
                .find(|e| e.name == "broken-link")
                .expect("broken symlink is listed");
            assert!(!link.is_dir);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_missing_dir_is_err_not_panic() {
        assert!(list_entries(Path::new("/nonexistent-folder-xyz"), false).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn list_unreadable_dir_is_err_not_panic() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("unreadable");
        let locked = dir.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let result = list_entries(&locked, false);

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert!(
            result.is_err(),
            "expected Err for unreadable dir, got {result:?}"
        );
    }

    #[test]
    fn sort_size_keeps_folders_first_both_directions() {
        let make = || {
            vec![
                entry("big.txt", false, Some(10)),
                entry("small.txt", false, Some(1)),
                entry("dir", true, None),
            ]
        };

        let mut ascending = make();
        sort_entries(&mut ascending, SortKey::Size, true);
        let names: Vec<&str> = ascending.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["dir", "small.txt", "big.txt"]);

        let mut descending = make();
        sort_entries(&mut descending, SortKey::Size, false);
        let names: Vec<&str> = descending.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["dir", "big.txt", "small.txt"]);
    }

    #[test]
    fn filter_is_case_insensitive_substring() {
        let entries = vec![
            entry("a.txt", false, Some(1)),
            entry("b.md", false, Some(1)),
        ];
        let matched = filter_entries(&entries, "TXT");
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].name, "a.txt");

        assert_eq!(filter_entries(&entries, "").len(), 2);
    }

    #[test]
    fn format_size_is_human_readable() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1024), "1.00 KB");
        assert_eq!(format_size(1536), "1.50 KB");
        assert_eq!(format_size(1024 * 1024), "1.00 MB");
        assert_eq!(format_size(1024 * 1024 * 1024), "1.00 GB");
        // Values beyond GB stay in GB.
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.00 GB");
    }

    #[test]
    fn create_dir_and_file_then_list_shows_them() {
        let dir = temp_dir("create");
        let new_dir = dir.join("new_dir");
        let new_file = dir.join("new.txt");

        create_dir(&new_dir).unwrap();
        create_empty_file(&new_file).unwrap();

        assert!(new_dir.is_dir());
        assert!(new_file.is_file());
        assert_eq!(fs::metadata(&new_file).unwrap().len(), 0);

        let names: Vec<String> = list_entries(&dir, false)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["new_dir", "new.txt"]);

        // Creating again must not overwrite/succeed silently.
        assert!(create_dir(&new_dir).is_err());
        let err = create_empty_file(&new_file).unwrap_err();
        assert!(err.contains("new.txt"), "error names path: {err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_to_existing_name_is_err_and_keeps_both() {
        let dir = temp_dir("rename");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        fs::write(&a, b"alpha").unwrap();
        fs::write(&b, b"beta").unwrap();

        let err = rename_entry(&a, &b).unwrap_err();
        assert!(err.contains("b.txt"), "error names dest: {err}");
        assert_eq!(fs::read(&a).unwrap(), b"alpha");
        assert_eq!(fs::read(&b).unwrap(), b"beta");

        // Successful rename still works.
        let c = dir.join("c.txt");
        rename_entry(&a, &c).unwrap();
        assert!(!a.exists());
        assert_eq!(fs::read(&c).unwrap(), b"alpha");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_dir_is_recursive_and_refuses_existing_dst() {
        let dir = temp_dir("copy");
        let src = dir.join("src");
        let sub = src.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(src.join("top.txt"), b"top").unwrap();
        fs::write(sub.join("nested.txt"), b"nested").unwrap();

        let dst = dir.join("dst");
        copy_entry(&src, &dst).unwrap();
        assert_eq!(fs::read(dst.join("top.txt")).unwrap(), b"top");
        assert_eq!(fs::read(dst.join("sub/nested.txt")).unwrap(), b"nested");

        // Second copy to same dst refuses and leaves dst untouched.
        let err = copy_entry(&src, &dst).unwrap_err();
        assert!(err.contains("dst"), "error names dest: {err}");
        assert_eq!(fs::read(dst.join("sub/nested.txt")).unwrap(), b"nested");

        // Copying a dir into itself / a descendant is refused.
        assert!(copy_entry(&src, &src.join("inner")).is_err());
        assert!(copy_entry(&src, &src).is_err());
        assert!(!src.join("inner").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn move_file_between_dirs() {
        let dir = temp_dir("move");
        let from_dir = dir.join("from");
        let to_dir = dir.join("to");
        fs::create_dir_all(&from_dir).unwrap();
        fs::create_dir_all(&to_dir).unwrap();
        let file = from_dir.join("a.txt");
        fs::write(&file, b"data").unwrap();

        let moved = to_dir.join("a.txt");
        move_entry(&file, &moved).unwrap();
        assert!(!file.exists());
        assert_eq!(fs::read(&moved).unwrap(), b"data");

        // Moving onto an existing destination is refused.
        let other = from_dir.join("a.txt");
        fs::write(&other, b"other").unwrap();
        assert!(move_entry(&other, &moved).is_err());
        assert_eq!(fs::read(&moved).unwrap(), b"data");
        assert_eq!(fs::read(&other).unwrap(), b"other");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn move_file_cross_device_fallback_copies_and_removes() {
        use std::os::unix::fs::MetadataExt;

        let shm = Path::new("/dev/shm");
        if !shm.is_dir() {
            return;
        }
        let dir = temp_dir("move-xdev");
        if fs::metadata(&dir).unwrap().dev() == fs::metadata(shm).unwrap().dev() {
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let file = dir.join("x.txt");
        fs::write(&file, b"cross").unwrap();
        let dst = shm.join(format!(
            "folder-test-move-xdev-{}-{}.txt",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        move_entry(&file, &dst).unwrap();

        assert!(!file.exists());
        assert_eq!(fs::read(&dst).unwrap(), b"cross");
        let _ = fs::remove_file(&dst);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_collisions_reports_only_existing_destinations() {
        let dir = temp_dir("collisions");
        let src_dir = dir.join("src");
        let dst_dir = dir.join("dst");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        fs::write(src_dir.join("a.txt"), b"a").unwrap();
        fs::write(src_dir.join("b.txt"), b"b").unwrap();
        fs::write(dst_dir.join("a.txt"), b"existing").unwrap();

        let sources = vec![src_dir.join("a.txt"), src_dir.join("b.txt")];
        assert_eq!(
            find_collisions(&sources, &dst_dir),
            vec![dst_dir.join("a.txt")]
        );

        // Same-dir cut of a.txt is not a collision.
        let same = vec![dst_dir.join("a.txt")];
        assert_eq!(find_collisions(&same, &dst_dir), Vec::<PathBuf>::new());

        // No destinations exist yet.
        let empty_dir = dir.join("empty");
        fs::create_dir(&empty_dir).unwrap();
        assert_eq!(find_collisions(&sources, &empty_dir), Vec::<PathBuf>::new());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_permanent_removes_dir_recursively() {
        let dir = temp_dir("delete");
        let target = dir.join("victim");
        fs::create_dir_all(target.join("sub")).unwrap();
        fs::write(target.join("sub/file.txt"), b"x").unwrap();

        delete_permanent(&target).unwrap();
        assert!(!target.exists());

        let file = dir.join("file.txt");
        fs::write(&file, b"y").unwrap();
        delete_permanent(&file).unwrap();
        assert!(!file.exists());

        assert!(delete_permanent(&dir.join("missing")).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn copy_fifo_errors_without_blocking_and_leaves_source_intact() {
        use std::os::unix::fs::FileTypeExt;

        let dir = temp_dir("copy-fifo");
        let src = dir.join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("top.txt"), b"top").unwrap();
        let fifo = src.join("sub").join("pipe");
        // Skip gracefully if mkfifo is unavailable (spawn failure/non-zero).
        match std::process::Command::new("mkfifo").arg(&fifo).status() {
            Ok(s) if s.success() => {}
            _ => {
                let _ = fs::remove_dir_all(&dir);
                return;
            }
        }
        assert!(
            fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo(),
            "test fixture is not a FIFO"
        );

        // Direct copy of the FIFO itself: completing at all proves no block.
        let dst_fifo = dir.join("fifo-dst");
        let err = copy_recursive(&fifo, &dst_fifo).unwrap_err();
        assert!(
            err.contains("cannot copy") && err.contains("fifo") && err.contains("pipe"),
            "error should name the special FIFO: {err}"
        );
        assert!(fs::symlink_metadata(&dst_fifo).is_err());

        // Tree containing a FIFO deep inside, via copy_entry (partial cleanup).
        let dst = dir.join("dst");
        let err = copy_entry(&src, &dst).unwrap_err();
        assert!(
            err.contains("cannot copy") && err.contains("fifo"),
            "error should name the special FIFO: {err}"
        );
        // copy_entry removes the partially-copied destination, source intact.
        assert!(fs::symlink_metadata(&dst).is_err());
        assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
        assert_eq!(fs::read(src.join("top.txt")).unwrap(), b"top");

        let _ = fs::remove_dir_all(&dir);
    }

    fn trash_fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = temp_dir(tag);
        let root = base.join("Trash");
        let files = root.join("files");
        let info = root.join("info");
        fs::create_dir_all(&files).unwrap();
        fs::create_dir_all(&info).unwrap();
        (base, files, info)
    }

    fn write_info(info_dir: &Path, trashed_name: &str, path_line: &str, date: Option<&str>) {
        let mut content = format!("[Trash Info]\nPath={path_line}\n");
        if let Some(date) = date {
            content.push_str(&format!("DeletionDate={date}\n"));
        }
        fs::write(info_dir.join(format!("{trashed_name}.trashinfo")), content).unwrap();
    }

    #[test]
    fn percent_decode_handles_valid_and_invalid_sequences() {
        assert_eq!(percent_decode("/a%20b/%23tag/%25x"), "/a b/#tag/%x");
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("trailing%"), "trailing%");
        assert_eq!(percent_decode("short%2"), "short%2");
        assert_eq!(percent_decode("%41%42"), "AB");
        assert_eq!(percent_decode("plain"), "plain");
        // Invalid UTF-8 byte decodes lossily, never panics.
        assert_eq!(percent_decode("%FF"), "\u{fffd}");
        // %-candidates followed by multibyte chars land mid-char when sliced
        // as str: must stay literal, never panic.
        assert_eq!(percent_decode("%aé"), "%aé");
        assert_eq!(percent_decode("100%éx"), "100%éx");
        assert_eq!(percent_decode("%"), "%");
        assert_eq!(percent_decode("%2"), "%2");
    }

    #[test]
    fn valid_trash_stem_accepts_only_single_normal_components() {
        assert!(valid_trash_stem("a.txt"));
        assert!(valid_trash_stem("..a"));
        assert!(valid_trash_stem("a."));
        assert!(!valid_trash_stem(""));
        assert!(!valid_trash_stem("."));
        assert!(!valid_trash_stem(".."));
        assert!(!valid_trash_stem("a/b"));
        assert!(!valid_trash_stem("/a"));
        assert!(!valid_trash_stem("../a"));
    }

    #[test]
    fn trash_stem_escape_infos_are_invisible_and_unrestorable() {
        let (base, files, info) = trash_fixture("trash-stem-escape");
        let original = base.join("victim.txt");
        // Stems ".", "..", "" would resolve payloads to files/ and the
        // Trash root itself if not rejected.
        for trashed_name in [".", "..", ""] {
            write_info(
                &info,
                trashed_name,
                &original.to_string_lossy(),
                Some("2024-01-02T03:04:05"),
            );
        }
        // Plus one legitimate entry, to prove the fixture otherwise lists.
        fs::write(files.join("good.txt"), b"good").unwrap();
        write_info(
            &info,
            "good.txt",
            &original.to_string_lossy(),
            Some("2024-01-02T03:04:05"),
        );

        let entries = list_trash_in(&base.join("Trash"));
        let names: Vec<&str> = entries.iter().map(|e| e.trashed_name.as_str()).collect();
        assert_eq!(
            names,
            ["good.txt"],
            "escape stems must be skipped: {names:?}"
        );

        for file_name in ["..trashinfo", ".trashinfo", "...trashinfo"] {
            let info_path = info.join(file_name);
            let err = restore_trash_entry(&info_path).unwrap_err();
            assert!(
                err.contains("stem") || err.contains("name"),
                "contextual Err: {err}"
            );
            assert!(info_path.exists(), "info untouched: {file_name}");
        }
        // Trash root and payloads untouched by the refused restores.
        assert!(base.join("Trash").is_dir());
        assert_eq!(fs::read(files.join("good.txt")).unwrap(), b"good");
        assert!(
            fs::symlink_metadata(&original).is_err(),
            "original must not be created by a refused restore"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn duplicate_path_and_date_lines_first_wins() {
        let (base, files, info) = trash_fixture("trash-duplicate-path");
        let first = base.join("first.txt");
        fs::write(files.join("a.txt"), b"data").unwrap();
        fs::write(
            info.join("a.txt.trashinfo"),
            format!(
                "[Trash Info]\nPath={}\nPath=relative/second.txt\nDeletionDate=2024-01-02T03:04:05\nDeletionDate=2026-01-01T00:00:00\n",
                first.to_string_lossy()
            ),
        )
        .unwrap();

        let entries = list_trash_in(&base.join("Trash"));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].original_path, first);
        assert_eq!(
            entries[0].deletion_date.as_deref(),
            Some("2024-01-02T03:04:05")
        );
        assert_eq!(
            restore_trash_entry(&entries[0].info_path.clone()).unwrap(),
            first
        );
        assert_eq!(fs::read(&first).unwrap(), b"data");

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn empty_trash_unreadable_files_dir_is_err_not_ok_zero() {
        use std::os::unix::fs::PermissionsExt;

        let (base, files, info) = trash_fixture("trash-empty-unreadable");
        fs::write(files.join("a.txt"), b"a").unwrap();
        write_info(&info, "a.txt", &base.join("a.txt").to_string_lossy(), None);
        fs::set_permissions(&files, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&files).is_ok() {
            // Running as root: chmod does not block; nothing to prove here.
            fs::set_permissions(&files, fs::Permissions::from_mode(0o755)).unwrap();
            let _ = fs::remove_dir_all(&base);
            return;
        }
        let result = empty_trash_in(&base.join("Trash"));
        fs::set_permissions(&files, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            result.is_err(),
            "unreadable files/ must not be Ok(0): {result:?}"
        );
        // Attempt-all across dirs: info entries still removed.
        assert_eq!(fs::read_dir(&info).unwrap().count(), 0);
        assert!(files.join("a.txt").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn trash_root_from_resolves_xdg_home_and_fallback() {
        assert_eq!(
            trash_root_from(Some(PathBuf::from("/xdg")), Some(PathBuf::from("/home/u"))),
            PathBuf::from("/xdg/Trash")
        );
        assert_eq!(
            trash_root_from(None, Some(PathBuf::from("/home/u"))),
            PathBuf::from("/home/u/.local/share/Trash")
        );
        // Relative or empty XDG is ignored.
        assert_eq!(
            trash_root_from(
                Some(PathBuf::from("rel/data")),
                Some(PathBuf::from("/home/u"))
            ),
            PathBuf::from("/home/u/.local/share/Trash")
        );
        assert_eq!(
            trash_root_from(Some(PathBuf::new()), Some(PathBuf::from("/home/u"))),
            PathBuf::from("/home/u/.local/share/Trash")
        );
        let fallback = trash_root_from(None, None);
        assert_eq!(fallback, std::env::temp_dir().join("folder-trash"));
        assert_eq!(
            trash_root_from(None, Some(PathBuf::new())),
            std::env::temp_dir().join("folder-trash")
        );
    }

    #[test]
    fn list_trash_parses_skips_orphans_and_malformed_and_sorts() {
        let (base, files, info) = trash_fixture("trash-list");
        let home = base.join("home");
        fs::create_dir_all(&home).unwrap();
        let enc = |p: &Path| p.to_string_lossy().replace(' ', "%20");

        fs::write(files.join("a.txt"), b"a").unwrap();
        fs::write(files.join("b c.rs"), b"b").unwrap();
        fs::create_dir(files.join("dir1")).unwrap();
        fs::write(files.join("bad"), b"bad").unwrap();
        fs::write(files.join("rel"), b"rel").unwrap();

        write_info(
            &info,
            "a.txt",
            &enc(&home.join("a.txt")),
            Some("2024-01-02T03:04:05"),
        );
        write_info(
            &info,
            "b c.rs",
            &enc(&home.join("b c.rs")),
            Some("2025-06-07T08:09:10"),
        );
        write_info(&info, "dir1", &enc(&home.join("dir1")), None);
        // Orphan: info without payload -> skipped.
        write_info(
            &info,
            "ghost.txt",
            &enc(&home.join("ghost.txt")),
            Some("2026-01-01T00:00:00"),
        );
        // Malformed: no Path line -> skipped.
        fs::write(
            info.join("bad.trashinfo"),
            "[Trash Info]\nDeletionDate=2024-01-01T00:00:00\n",
        )
        .unwrap();
        // Malformed: relative Path -> skipped.
        write_info(&info, "rel", "relative/rel", Some("2024-01-01T00:00:00"));

        let root = base.join("Trash");
        let entries = list_trash_in(&root);
        let names: Vec<&str> = entries.iter().map(|e| e.trashed_name.as_str()).collect();
        // Newest first, undated last.
        assert_eq!(names, ["b c.rs", "a.txt", "dir1"]);

        let by_name = |n: &str| entries.iter().find(|e| e.trashed_name == n).unwrap();
        assert_eq!(by_name("b c.rs").original_path, home.join("b c.rs"));
        assert_eq!(
            by_name("b c.rs").deletion_date.as_deref(),
            Some("2025-06-07T08:09:10")
        );
        assert_eq!(by_name("a.txt").original_path, home.join("a.txt"));
        assert!(!by_name("a.txt").is_dir);
        assert!(by_name("dir1").is_dir);
        assert_eq!(by_name("dir1").deletion_date, None);
        assert_eq!(by_name("dir1").payload_path, files.join("dir1"));
        assert_eq!(by_name("a.txt").info_path, info.join("a.txt.trashinfo"));

        // Missing info dir -> empty, not a panic.
        assert!(list_trash_in(&base.join("no-such-root")).is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_trash_file_recreates_parent_chain_and_clears_info() {
        let (base, files, info) = trash_fixture("trash-restore-file");
        let original = base.join("gone/deep/a.txt");
        fs::write(files.join("a.txt"), b"restored").unwrap();
        write_info(
            &info,
            "a.txt",
            &original.to_string_lossy(),
            Some("2024-01-02T03:04:05"),
        );
        let info_path = info.join("a.txt.trashinfo");

        let restored = restore_trash_entry(&info_path).unwrap();
        assert_eq!(restored, original);
        assert_eq!(fs::read(&original).unwrap(), b"restored");
        assert!(fs::symlink_metadata(files.join("a.txt")).is_err());
        assert!(fs::symlink_metadata(&info_path).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_trash_dir_restores_recursively() {
        let (base, files, info) = trash_fixture("trash-restore-dir");
        let original = base.join("orig-dir");
        fs::create_dir_all(files.join("dir1/sub")).unwrap();
        fs::write(files.join("dir1/top.txt"), b"top").unwrap();
        fs::write(files.join("dir1/sub/nested.txt"), b"nested").unwrap();
        write_info(&info, "dir1", &original.to_string_lossy(), None);
        let info_path = info.join("dir1.trashinfo");

        assert_eq!(restore_trash_entry(&info_path).unwrap(), original);
        assert_eq!(fs::read(original.join("top.txt")).unwrap(), b"top");
        assert_eq!(
            fs::read(original.join("sub/nested.txt")).unwrap(),
            b"nested"
        );
        assert!(fs::symlink_metadata(files.join("dir1")).is_err());
        assert!(fs::symlink_metadata(&info_path).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_trash_collision_leaves_payload_and_info_untouched() {
        let (base, files, info) = trash_fixture("trash-restore-collision");
        let original = base.join("a.txt");
        fs::write(&original, b"existing").unwrap();
        fs::write(files.join("a.txt"), b"trashed").unwrap();
        write_info(&info, "a.txt", &original.to_string_lossy(), None);
        let info_path = info.join("a.txt.trashinfo");

        let err = restore_trash_entry(&info_path).unwrap_err();
        assert!(err.contains("a.txt"), "error names path: {err}");
        assert_eq!(fs::read(&original).unwrap(), b"existing");
        assert_eq!(fs::read(files.join("a.txt")).unwrap(), b"trashed");
        assert!(info_path.exists());
        // Broken symlink at original also counts as a collision (never overwrite).
        fs::remove_file(&original).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("no-such-target", &original).unwrap();
        #[cfg(unix)]
        {
            assert!(restore_trash_entry(&info_path).is_err());
            assert_eq!(fs::read(files.join("a.txt")).unwrap(), b"trashed");
            assert!(info_path.exists());
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_trash_missing_payload_and_malformed_info_are_err() {
        let (base, _files, info) = trash_fixture("trash-restore-missing");
        let original = base.join("a.txt");
        write_info(&info, "a.txt", &original.to_string_lossy(), None);
        let err = restore_trash_entry(&info.join("a.txt.trashinfo")).unwrap_err();
        assert!(err.contains("missing"), "error explains: {err}");

        fs::write(info.join("bad.trashinfo"), "[Trash Info]\n").unwrap();
        assert!(restore_trash_entry(&info.join("bad.trashinfo")).is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn restore_trash_symlink_payload_restores_the_link() {
        let (base, files, info) = trash_fixture("trash-restore-symlink");
        let target = base.join("real/target.txt");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, b"real").unwrap();
        let original = base.join("link.txt");
        std::os::unix::fs::symlink(&target, files.join("link.txt")).unwrap();
        write_info(&info, "link.txt", &original.to_string_lossy(), None);
        // Symlink-to-file payload lists as non-dir.
        let entries = list_trash_in(&base.join("Trash"));
        assert_eq!(entries.len(), 1);
        assert!(!entries[0].is_dir);

        assert_eq!(
            restore_trash_entry(&info.join("link.txt.trashinfo")).unwrap(),
            original
        );
        let meta = fs::symlink_metadata(&original).unwrap();
        assert!(meta.file_type().is_symlink());
        assert_eq!(fs::read_link(&original).unwrap(), target);
        assert_eq!(fs::read(&target).unwrap(), b"real");

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn restore_trash_info_removal_failure_still_reports_restored() {
        use std::os::unix::fs::PermissionsExt;

        let (base, files, info) = trash_fixture("trash-restore-infofail");
        let original = base.join("a.txt");
        fs::write(files.join("a.txt"), b"data").unwrap();
        write_info(&info, "a.txt", &original.to_string_lossy(), None);
        let info_path = info.join("a.txt.trashinfo");
        // Read-only info dir: payload move succeeds, info removal fails.
        // Documented choice: still Ok(restored); stale info is skipped by
        // list_trash_in because its payload is gone.
        fs::set_permissions(&info, fs::Permissions::from_mode(0o500)).unwrap();
        let result = restore_trash_entry(&info_path);
        fs::set_permissions(&info, fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(result.unwrap(), original);
        assert_eq!(fs::read(&original).unwrap(), b"data");
        assert!(
            info_path.exists(),
            "info left behind is the documented choice"
        );
        assert!(list_trash_in(&base.join("Trash")).is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn empty_trash_removes_mixed_payloads_and_infos() {
        let (base, files, info) = trash_fixture("trash-empty");
        fs::write(files.join("a.txt"), b"a").unwrap();
        fs::create_dir_all(files.join("dir1/sub")).unwrap();
        fs::write(files.join("dir1/sub/x.txt"), b"x").unwrap();
        // Symlink to a real dir outside the trash: must unlink the link
        // only, leaving the target tree intact.
        let outside = base.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"keep").unwrap();
        std::os::unix::fs::symlink(&outside, files.join("linkdir")).unwrap();
        for name in ["a.txt", "dir1", "linkdir"] {
            write_info(&info, name, &base.join(name).to_string_lossy(), None);
        }

        assert_eq!(empty_trash_in(&base.join("Trash")).unwrap(), 3);
        assert_eq!(fs::read_dir(&files).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&info).unwrap().count(), 0);
        assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"keep");

        // Already empty, and a wholly missing root, both Ok(0).
        assert_eq!(empty_trash_in(&base.join("Trash")).unwrap(), 0);
        assert_eq!(empty_trash_in(&base.join("no-such-root")).unwrap(), 0);

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn empty_trash_partial_failure_attempts_the_rest() {
        use std::os::unix::fs::PermissionsExt;

        let (base, files, info) = trash_fixture("trash-empty-partial");
        let stuck = files.join("stuck");
        fs::create_dir(&stuck).unwrap();
        fs::write(stuck.join("inner.txt"), b"inner").unwrap();
        fs::write(files.join("good.txt"), b"good").unwrap();
        write_info(&info, "stuck", &base.join("stuck").to_string_lossy(), None);
        write_info(
            &info,
            "good.txt",
            &base.join("good.txt").to_string_lossy(),
            None,
        );
        // Read-only payload dir: its contents cannot be unlinked.
        fs::set_permissions(&stuck, fs::Permissions::from_mode(0o500)).unwrap();
        let result = empty_trash_in(&base.join("Trash"));
        fs::set_permissions(&stuck, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(result.is_err(), "first failure is reported: {result:?}");
        assert!(fs::symlink_metadata(files.join("good.txt")).is_err());
        assert!(stuck.join("inner.txt").exists());
        assert_eq!(fs::read_dir(&info).unwrap().count(), 0);

        let _ = fs::remove_dir_all(&base);
    }
}
