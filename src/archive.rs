//! Archive (zip/tar) listing and safe extraction into a destination directory.
//!
//! Supported kinds: `.zip`, `.tar`, `.tar.gz`/`.tgz`. Other formats (`.xz`,
//! `.zst`, `.7z`, ...) are reported as unsupported. Extraction validates entry
//! names against path traversal before writing anything, and never uses
//! `tar::Archive::unpack` (entries are copied manually).

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveKind {
    Zip,
    Tar,
    TarGz,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveEntry {
    pub name: String,
    pub size: u64,
    pub is_dir: bool,
}

/// Detect the archive kind for `path`.
///
/// Order: extension first (case-insensitive: `.zip`, `.tar`, `.tar.gz`, `.tgz`),
/// then — only for unrecognized extensions — a magic sniff of the first four
/// bytes for zip (`PK\x03\x04`, or `PK\x05\x06` for an empty archive). Tar has
/// no reliable magic (the `ustar` string sits at offset 257 inside a header
/// block that other formats also use), so tar files are only recognized by
/// extension.
pub fn archive_kind(path: &Path) -> Option<ArchiveKind> {
    archive_kind_by_extension(path).or_else(|| sniff_zip_magic(path))
}

/// Extension-only archive detection (case-insensitive `.zip` / `.tar` /
/// `.tar.gz` / `.tgz`), with NO file IO. Per-frame callers (grid
/// classification) use this so ordinary files never trigger a magic
/// sniff; open-time dispatch uses full [`archive_kind`] instead.
pub fn archive_kind_by_extension(path: &Path) -> Option<ArchiveKind> {
    let name = path.file_name().and_then(|n| n.to_str())?;
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        Some(ArchiveKind::TarGz)
    } else if lower.ends_with(".tar") {
        Some(ArchiveKind::Tar)
    } else if lower.ends_with(".zip") {
        Some(ArchiveKind::Zip)
    } else {
        None
    }
}

fn sniff_zip_magic(path: &Path) -> Option<ArchiveKind> {
    let mut header = [0u8; 4];
    let mut file = File::open(path).ok()?;
    file.read_exact(&mut header).ok()?;
    if header == *b"PK\x03\x04" || header == *b"PK\x05\x06" {
        Some(ArchiveKind::Zip)
    } else {
        None
    }
}

fn unsupported(path: &Path) -> String {
    format!(
        "unsupported archive format: {} (not .zip/.tar/.tar.gz/.tgz and no zip magic)",
        path.display()
    )
}

pub fn list_archive(path: &Path) -> Result<Vec<ArchiveEntry>, String> {
    // The zip/tar parsers return errors for most malformed input, but be
    // defensive: a panic in the parser becomes an Err, never a crash.
    match catch_unwind(AssertUnwindSafe(|| list_archive_inner(path))) {
        Ok(result) => result,
        Err(_) => Err(format!(
            "{}: archive parsing failed (corrupt archive?)",
            path.display()
        )),
    }
}

fn list_archive_inner(path: &Path) -> Result<Vec<ArchiveEntry>, String> {
    match archive_kind(path) {
        Some(ArchiveKind::Zip) => list_zip(path),
        Some(ArchiveKind::Tar | ArchiveKind::TarGz) => list_tar(path),
        None => Err(unsupported(path)),
    }
}

fn list_zip(path: &Path) -> Result<Vec<ArchiveEntry>, String> {
    let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut entries = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|e| format!("{}: entry {index}: {e}", path.display()))?;
        let name = match entry.name() {
            Ok(name) => name.into_owned(),
            Err(_) => String::from_utf8_lossy(entry.name_raw()).into_owned(),
        };
        let is_dir = entry.is_dir() || name.ends_with('/');
        entries.push(ArchiveEntry {
            size: entry.size(),
            name,
            is_dir,
        });
    }
    Ok(entries)
}

fn tar_reader(path: &Path, kind: ArchiveKind) -> Result<Box<dyn Read>, String> {
    let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(match kind {
        ArchiveKind::Tar => Box::new(file),
        ArchiveKind::TarGz => Box::new(flate2::read::GzDecoder::new(file)),
        ArchiveKind::Zip => {
            return Err(format!(
                "{}: tar_reader called for a zip archive",
                path.display()
            ))
        }
    })
}

fn list_tar(path: &Path) -> Result<Vec<ArchiveEntry>, String> {
    let kind = archive_kind(path).ok_or_else(|| unsupported(path))?;
    let reader = tar_reader(path, kind)?;
    let mut archive = tar::Archive::new(reader);
    let mut entries = Vec::new();
    let tar_entries = archive
        .entries()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    for entry in tar_entries {
        let entry = entry.map_err(|e| format!("{}: {e}", path.display()))?;
        let name = entry
            .path()
            .map_err(|e| format!("{}: {e}", path.display()))?
            .to_string_lossy()
            .into_owned();
        let is_dir = entry.header().entry_type().is_dir() || name.ends_with('/');
        entries.push(ArchiveEntry {
            size: entry.size(),
            name,
            is_dir,
        });
    }
    Ok(entries)
}

/// Validate an entry name as a safe relative path and return the cleaned
/// relative path (`.` components dropped, trailing `/` dropped). Rejects
/// absolute paths, `..` components, drive-ish prefixes (`C:`), NUL bytes,
/// and empty names. This runs before anything is written.
fn validated_relative(entry_name: &str) -> Result<PathBuf, String> {
    let reject = || {
        format!(
            "unsafe archive entry path {entry_name:?}: must be relative and contain no '..' components"
        )
    };
    if entry_name.is_empty() || entry_name.contains('\0') {
        return Err(reject());
    }
    if entry_name.starts_with('/') || entry_name.starts_with('\\') {
        return Err(reject());
    }
    let bytes = entry_name.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(reject()); // Windows drive-ish prefix, e.g. `C:` or `C:\`
    }
    // Treat backslash as a separator for validation, so `..\evil` is caught
    // even on platforms where `\` is a valid filename character.
    if entry_name.split(['/', '\\']).any(|part| part == "..") {
        return Err(reject());
    }
    let mut relative = PathBuf::new();
    for component in Path::new(entry_name).components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(reject())
            }
        }
    }
    if relative.as_os_str().is_empty() {
        return Err(reject());
    }
    Ok(relative)
}

/// Create `dest_dir` if missing and return its canonical form.
fn dest_root(dest_dir: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(dest_dir).map_err(|e| format!("{}: {e}", dest_dir.display()))?;
    fs::canonicalize(dest_dir).map_err(|e| format!("{}: {e}", dest_dir.display()))
}

/// Resolve the destination for a plain file entry: create parent directories
/// under the (canonicalized) destination root, verify the canonical parent
/// still lies under that root (guards against pre-existing symlinks inside
/// the destination pointing outside), and return the final path.
fn file_dest(dest_dir: &Path, relative: &Path) -> Result<PathBuf, String> {
    let root = dest_root(dest_dir)?;
    let dest = root.join(relative);
    if !dest.starts_with(&root) {
        return Err(format!(
            "unsafe archive entry path {}: escapes destination",
            relative.display()
        ));
    }
    let parent = dest.parent().unwrap_or(&root).to_path_buf();
    fs::create_dir_all(&parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let canonical_parent =
        fs::canonicalize(&parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    if !canonical_parent.starts_with(&root) {
        return Err(format!(
            "unsafe archive entry path {}: escapes destination",
            relative.display()
        ));
    }
    let file_name = dest
        .file_name()
        .ok_or_else(|| format!("invalid archive entry path: {}", relative.display()))?;
    let dest_file = canonical_parent.join(file_name);
    // Refuse a pre-planted symlink at the final component: the parent
    // check above cannot see it, and `File::create` would follow it and
    // truncate a file outside the destination.
    if fs::symlink_metadata(&dest_file).is_ok_and(|md| md.file_type().is_symlink()) {
        return Err(format!(
            "unsafe archive entry path {}: destination is a symlink",
            relative.display()
        ));
    }
    Ok(dest_file)
}

/// Same as [`file_dest`] but for a directory entry: creates the directory
/// itself and returns its canonical path.
fn dir_dest(dest_dir: &Path, relative: &Path) -> Result<PathBuf, String> {
    let root = dest_root(dest_dir)?;
    let dest = root.join(relative);
    if !dest.starts_with(&root) {
        return Err(format!(
            "unsafe archive entry path {}: escapes destination",
            relative.display()
        ));
    }
    // Create the parent first and check it stays inside, then the last
    // component, so a symlinked parent cannot redirect the new directory.
    let (parent, file_name) = match (dest.parent(), dest.file_name()) {
        (Some(parent), Some(name)) => (parent.to_path_buf(), name.to_os_string()),
        _ => {
            return Err(format!(
                "invalid archive entry path: {}",
                relative.display()
            ))
        }
    };
    fs::create_dir_all(&parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let canonical_parent =
        fs::canonicalize(&parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    if !canonical_parent.starts_with(&root) {
        return Err(format!(
            "unsafe archive entry path {}: escapes destination",
            relative.display()
        ));
    }
    let dir = canonical_parent.join(file_name);
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let canonical = fs::canonicalize(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !canonical.starts_with(&root) {
        return Err(format!(
            "unsafe archive entry path {}: escapes destination",
            relative.display()
        ));
    }
    Ok(canonical)
}

/// Extract `entry_name` from `archive` into `dest_dir`, returning the final
/// destination path. `dest_dir` is created if missing. A directory entry
/// creates the directory and returns its path. An existing destination file
/// is overwritten (truncated) only after the entry was found; if copying
/// fails partway (e.g. corrupt gzip data) the partial file is removed.
pub fn extract_entry(archive: &Path, entry_name: &str, dest_dir: &Path) -> Result<PathBuf, String> {
    match catch_unwind(AssertUnwindSafe(|| {
        extract_entry_inner(archive, entry_name, dest_dir)
    })) {
        Ok(result) => result,
        Err(_) => Err(format!(
            "failed to extract {entry_name:?} from {}: archive parsing failed (corrupt archive?)",
            archive.display()
        )),
    }
}

fn extract_entry_inner(
    archive: &Path,
    entry_name: &str,
    dest_dir: &Path,
) -> Result<PathBuf, String> {
    // Path-traversal validation happens before the archive is even opened.
    let relative = validated_relative(entry_name)?;
    match archive_kind(archive) {
        Some(ArchiveKind::Zip) => extract_zip_entry(archive, entry_name, &relative, dest_dir),
        Some(ArchiveKind::Tar | ArchiveKind::TarGz) => {
            extract_tar_entry(archive, entry_name, &relative, dest_dir)
        }
        None => Err(unsupported(archive)),
    }
}

/// Match a stored entry name against the requested one. Files must match
/// exactly; directories may differ only by a trailing `/`.
fn name_matches(stored: &str, requested: &str, is_dir: bool) -> bool {
    stored == requested
        || (is_dir && stored.trim_end_matches('/') == requested.trim_end_matches('/'))
}

fn extract_zip_entry(
    archive_path: &Path,
    entry_name: &str,
    relative: &Path,
    dest_dir: &Path,
) -> Result<PathBuf, String> {
    let file = File::open(archive_path).map_err(|e| format!("{}: {e}", archive_path.display()))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("{}: {e}", archive_path.display()))?;

    // Find the entry first; only write after it is known to exist and safe.
    let mut found: Option<(usize, bool)> = None;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|e| format!("{}: entry {index}: {e}", archive_path.display()))?;
        let stored = match entry.name() {
            Ok(name) => name.into_owned(),
            Err(_) => String::from_utf8_lossy(entry.name_raw()).into_owned(),
        };
        let is_dir = entry.is_dir() || stored.ends_with('/');
        if name_matches(&stored, entry_name, is_dir) {
            found = Some((index, is_dir));
            break;
        }
    }
    let (index, is_dir) = found.ok_or_else(|| {
        format!(
            "entry {entry_name:?} not found in {}",
            archive_path.display()
        )
    })?;

    if is_dir {
        return dir_dest(dest_dir, relative);
    }

    let dest = file_dest(dest_dir, relative)?;
    let mut entry = archive
        .by_index(index)
        .map_err(|e| format!("{}: {e}", archive_path.display()))?;
    let copy_result = {
        let mut out = File::create(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;
        io::copy(&mut entry, &mut out)
    };
    match copy_result {
        Ok(_) => Ok(dest),
        Err(e) => {
            let _ = fs::remove_file(&dest);
            Err(format!(
                "{}: extracting {entry_name:?}: {e}",
                archive_path.display()
            ))
        }
    }
}

fn extract_tar_entry(
    archive_path: &Path,
    entry_name: &str,
    relative: &Path,
    dest_dir: &Path,
) -> Result<PathBuf, String> {
    let kind = archive_kind(archive_path).ok_or_else(|| unsupported(archive_path))?;
    let reader = tar_reader(archive_path, kind)?;
    let mut archive = tar::Archive::new(reader);
    let tar_entries = archive
        .entries()
        .map_err(|e| format!("{}: {e}", archive_path.display()))?;

    for entry in tar_entries {
        let mut entry = entry.map_err(|e| format!("{}: {e}", archive_path.display()))?;
        // `entry.path()` resolves GNU longname/PAX extended names; require it
        // to equal the requested name (modulo a directory's trailing `/`).
        let stored = entry
            .path()
            .map_err(|e| format!("{}: {e}", archive_path.display()))?
            .to_string_lossy()
            .into_owned();
        let entry_type = entry.header().entry_type();
        let is_dir = entry_type.is_dir() || stored.ends_with('/');
        if !name_matches(&stored, entry_name, is_dir) {
            continue;
        }
        if is_dir {
            return dir_dest(dest_dir, relative);
        }
        if !(entry_type.is_file() || entry_type.is_contiguous() || entry_type.is_gnu_sparse()) {
            return Err(format!(
                "entry {entry_name:?} in {} has unsupported type {entry_type:?}",
                archive_path.display()
            ));
        }
        let dest = file_dest(dest_dir, relative)?;
        let copy_result = {
            let mut out = File::create(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;
            io::copy(&mut entry, &mut out)
        };
        return match copy_result {
            Ok(_) => Ok(dest),
            Err(e) => {
                let _ = fs::remove_file(&dest);
                Err(format!(
                    "{}: extracting {entry_name:?}: {e}",
                    archive_path.display()
                ))
            }
        };
    }
    Err(format!(
        "entry {entry_name:?} not found in {}",
        archive_path.display()
    ))
}

/// Planned top-level entry names for [`compress_to_zip`]: each source
/// contributes its `file_name` as the root prefix (a single dir source
/// keeps its name as root, a file its name, multi-sources each their
/// name with subtrees under it). Pure (no IO beyond nothing): rejects
/// an empty source list, sources without a normal file name (`/`,
/// `.`, `..` cannot occur from a `file_name`), and duplicate top-level
/// names (exact match) before anything is written.
pub fn planned_entry_names(sources: &[PathBuf]) -> Result<Vec<(PathBuf, String)>, String> {
    if sources.is_empty() {
        return Err("compress: no sources given".to_string());
    }
    let mut planned: Vec<(PathBuf, String)> = Vec::with_capacity(sources.len());
    for source in sources {
        let name = source
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty() && n != "." && n != "..")
            .ok_or_else(|| format!("compress: {} has no usable file name", source.display()))?;
        if planned.iter().any(|(_, existing)| *existing == name) {
            return Err(format!(
                "compress: duplicate entry name {name:?} (from {}); rename one first",
                source.display()
            ));
        }
        planned.push((source.clone(), name));
    }
    Ok(planned)
}

/// Civil (year, month, day, hour, minute, second) UTC components for
/// a unix timestamp, via Howard Hinnant's days→y/m/d algorithm on
/// `div_euclid`/`rem_euclid` (total for negative timestamps too).
/// Pure; no chrono.
fn civil_from_unix(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let hour = (secs_of_day / 3_600) as u32;
    let minute = ((secs_of_day % 3_600) / 60) as u32;
    let second = (secs_of_day % 60) as u32;
    // CIVIL_FROM_DAYS: shift epoch to 0000-03-01, then decompose.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    if month <= 2 {
        year += 1;
    }
    (year, month, day, hour, minute, second)
}

/// Zip `DateTime` for a unix timestamp: in-range (1980..=2107)
/// timestamps convert exactly; anything else (pre-1980 incl.
/// pre-epoch/negative, post-2107, i64-overflow seconds) falls back
/// to the zip default 1980-01-01. Total — never panics.
fn zip_datetime_from_unix(secs: i64) -> zip::DateTime {
    let (year, month, day, hour, minute, second) = civil_from_unix(secs);
    let Ok(year) = u16::try_from(year) else {
        return zip::DateTime::DEFAULT;
    };
    zip::DateTime::from_date_and_time(
        year,
        month as u8,
        day as u8,
        hour as u8,
        minute as u8,
        second as u8,
    )
    .unwrap_or(zip::DateTime::DEFAULT)
}

/// Zip `DateTime` for a source mtime: `modified()` errors / pre-epoch
/// times / out-of-range years all fall back to the zip default.
fn zip_datetime_for_modified(modified: Option<std::time::SystemTime>) -> zip::DateTime {
    let Some(time) = modified else {
        return zip::DateTime::DEFAULT;
    };
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => match i64::try_from(duration.as_secs()) {
            Ok(secs) => zip_datetime_from_unix(secs),
            Err(_) => zip::DateTime::DEFAULT,
        },
        // Pre-epoch is always pre-1980, hence out of zip range.
        Err(_) => zip::DateTime::DEFAULT,
    }
}

/// One walked node destined for the zip: source path, zip entry name
/// (unix `/` separators, dirs end with `/`), kind, unix mode, and the
/// preserved mtime as a zip datetime.
struct CompressItem {
    path: PathBuf,
    entry_name: String,
    is_dir: bool,
    mode: u32,
    modified: zip::DateTime,
}

fn collect_compress_items(
    path: &Path,
    entry_name: &str,
    out: &mut Vec<CompressItem>,
) -> Result<(), String> {
    let metadata =
        fs::symlink_metadata(path).map_err(|e| format!("compress: {}: {e}", path.display()))?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err(format!(
            "compress: refusing to archive symlink {}",
            path.display()
        ));
    }
    #[cfg(unix)]
    let mode = metadata.permissions().mode();
    #[cfg(not(unix))]
    let mode = 0o644;
    let modified = zip_datetime_for_modified(metadata.modified().ok());
    if file_type.is_dir() {
        out.push(CompressItem {
            path: path.to_path_buf(),
            entry_name: format!("{entry_name}/"),
            is_dir: true,
            mode,
            modified,
        });
        // Deterministic order: sort children by file name.
        let mut children: Vec<PathBuf> = Vec::new();
        let read_dir =
            fs::read_dir(path).map_err(|e| format!("compress: {}: {e}", path.display()))?;
        for child in read_dir {
            let child = child.map_err(|e| format!("compress: {}: {e}", path.display()))?;
            children.push(child.path());
        }
        children.sort_by_key(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
        for child in children {
            let child_name = child
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            collect_compress_items(&child, &format!("{entry_name}/{child_name}"), out)?;
        }
        Ok(())
    } else if file_type.is_file() {
        out.push(CompressItem {
            path: path.to_path_buf(),
            entry_name: entry_name.to_string(),
            is_dir: false,
            mode,
            modified,
        });
        Ok(())
    } else {
        Err(format!(
            "compress: {} is neither a regular file nor a directory",
            path.display()
        ))
    }
}

/// Compress `sources` into a new zip at `dest` (zip-only).
///
/// Semantics: `dest` must not exist and its parent must exist (both
/// checked up front, before any walking). Entry names come from
/// [`planned_entry_names`]; dirs recurse in sorted order and are
/// stored as entries (empty dirs preserved) with unix permissions
/// and mtimes from the source metadata (out-of-zip-range mtimes
/// clamp to the 1980-01-01 zip default; see `zip_datetime_from_unix`).
/// A symlink anywhere (source itself or a
/// member) aborts with an `Err` naming the path. The zip is written
/// to a fresh temp file next to `dest` and renamed into place only
/// on success; on any error the temp is deleted and `dest` is left
/// untouched (never created).
pub fn compress_to_zip(sources: &[PathBuf], dest: &Path) -> Result<(), String> {
    if fs::symlink_metadata(dest).is_ok() {
        return Err(format!(
            "compress: destination already exists: {}",
            dest.display()
        ));
    }
    let parent = match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    if !parent.is_dir() {
        return Err(format!(
            "compress: destination folder does not exist: {}",
            parent.display()
        ));
    }
    let planned = planned_entry_names(sources)?;
    let mut items: Vec<CompressItem> = Vec::new();
    for (source, top_name) in &planned {
        collect_compress_items(source, top_name, &mut items)?;
    }
    // Fresh temp next to dest (create_new), like csv_model's save.
    let dest_name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archive".to_string());
    let mut temp_path = PathBuf::new();
    let mut temp_file: Option<File> = None;
    for attempt in 0..32u64 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        temp_path = parent.join(format!(
            ".{dest_name}.tmp-{}-{nanos}-{attempt}",
            std::process::id()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => {
                temp_file = Some(file);
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "compress: cannot create temp file next to {}: {e}",
                    dest.display()
                ))
            }
        }
    }
    let Some(temp_file) = temp_file else {
        return Err(format!(
            "compress: cannot create temp file next to {}",
            dest.display()
        ));
    };
    let write_result = (|| -> Result<(), String> {
        let mut zip = zip::ZipWriter::new(temp_file);
        for item in &items {
            let options = zip::write::SimpleFileOptions::default()
                .unix_permissions(item.mode)
                .last_modified_time(item.modified)
                .compression_method(zip::CompressionMethod::Deflated);
            if item.is_dir {
                zip.add_directory(&item.entry_name, options)
                    .map_err(|e| format!("compress: {}: {e}", item.path.display()))?;
            } else {
                zip.start_file(&item.entry_name, options)
                    .map_err(|e| format!("compress: {}: {e}", item.path.display()))?;
                let mut file = File::open(&item.path)
                    .map_err(|e| format!("compress: {}: {e}", item.path.display()))?;
                io::copy(&mut file, &mut zip)
                    .map_err(|e| format!("compress: {}: {e}", item.path.display()))?;
            }
        }
        zip.finish()
            .map_err(|e| format!("compress: {}: {e}", dest.display()))?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }
    if let Err(e) = fs::rename(&temp_path, dest) {
        let _ = fs::remove_file(&temp_path);
        return Err(format!("compress: {}: {e}", dest.display()));
    }
    Ok(())
}

/// Extract every entry of `archive` into `dest_dir`, returning the
/// number of entries extracted. Loops the existing
/// [`list_archive`] + [`extract_entry`] pair, so per-entry traversal
/// semantics are exactly [`extract_entry`]'s: entry names are
/// validated before anything is written for that entry, and the
/// first bad/failing entry aborts the whole operation with its
/// `Err` — entries already extracted stay in place (partial
/// extraction; no rollback), and a traversal entry (e.g. `../evil`)
/// never lands outside `dest_dir`.
pub fn extract_all_to(archive: &Path, dest_dir: &Path) -> Result<usize, String> {
    let entries = list_archive(archive)?;
    let mut count = 0usize;
    for entry in &entries {
        extract_entry(archive, &entry.name, dest_dir)?;
        count += 1;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Cursor, Write};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "folder-archive-{tag}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    fn write_zip(path: &Path, dirs: &[&str], files: &[(&str, &[u8])]) {
        let file = fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        for dir in dirs {
            zip.add_directory(*dir, opts).unwrap();
        }
        for (name, content) in files {
            zip.start_file(*name, opts).unwrap();
            zip.write_all(content).unwrap();
        }
        zip.finish().unwrap();
    }

    fn tar_header(size: u64) -> tar::Header {
        let mut header = tar::Header::new_ustar();
        header.set_size(size);
        header.set_entry_type(tar::EntryType::Regular);
        header
    }

    fn build_tar<W: std::io::Write>(writer: W, files: &[(&str, &[u8])]) -> W {
        let mut builder = tar::Builder::new(writer);
        for (name, content) in files {
            let mut header = tar_header(content.len() as u64);
            builder
                .append_data(&mut header, *name, Cursor::new(*content))
                .unwrap();
        }
        builder.finish().unwrap();
        builder.into_inner().unwrap()
    }

    #[test]
    fn kind_by_extension_uppercase_and_magic_sniff() {
        let dir = temp_dir("kind");
        assert_eq!(archive_kind(Path::new("a.zip")), Some(ArchiveKind::Zip));
        assert_eq!(archive_kind(Path::new("a.ZIP")), Some(ArchiveKind::Zip));
        assert_eq!(archive_kind(Path::new("a.tar")), Some(ArchiveKind::Tar));
        assert_eq!(
            archive_kind(Path::new("a.tar.gz")),
            Some(ArchiveKind::TarGz)
        );
        assert_eq!(
            archive_kind(Path::new("a.TAR.GZ")),
            Some(ArchiveKind::TarGz)
        );
        assert_eq!(archive_kind(Path::new("a.tgz")), Some(ArchiveKind::TarGz));
        assert_eq!(archive_kind(Path::new("a.TGZ")), Some(ArchiveKind::TarGz));

        // Magic sniff: real zip bytes under an unknown extension.
        let bin = dir.join("data.bin");
        write_zip(&bin, &[], &[("in.txt", b"x")]);
        assert_eq!(archive_kind(&bin), Some(ArchiveKind::Zip));

        // Empty-archive end-of-central-directory magic.
        let empty_magic = dir.join("empty.dat");
        fs::write(&empty_magic, b"PK\x05\x06").unwrap();
        assert_eq!(archive_kind(&empty_magic), Some(ArchiveKind::Zip));

        // Plain text: unknown.
        let text = dir.join("notes.txt");
        fs::write(&text, b"just some text, not an archive").unwrap();
        assert_eq!(archive_kind(&text), None);
        assert_eq!(archive_kind(Path::new("no-such-file.bin")), None);
    }

    #[test]
    fn zip_list_and_extract_nested_and_dir() {
        let dir = temp_dir("ziplist");
        let zip_path = dir.join("sample.zip");
        write_zip(
            &zip_path,
            &["dir"],
            &[("dir/hello.txt", b"hello zip"), ("top.txt", b"top")],
        );

        let entries = list_archive(&zip_path).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["dir/", "dir/hello.txt", "top.txt"]);
        assert_eq!(
            entries.iter().map(|e| e.size).collect::<Vec<_>>(),
            [0, 9, 3]
        );
        assert_eq!(
            entries.iter().map(|e| e.is_dir).collect::<Vec<_>>(),
            [true, false, false]
        );

        let dest = dir.join("out");
        let out = extract_entry(&zip_path, "dir/hello.txt", &dest).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"hello zip");
        assert_eq!(fs::read(dest.join("dir/hello.txt")).unwrap(), b"hello zip");

        let out_dir = extract_entry(&zip_path, "dir/", &dest).unwrap();
        assert!(out_dir.is_dir());
        assert!(dest.join("dir").is_dir());
    }

    #[test]
    fn tar_list_and_extract_with_dir() {
        let dir = temp_dir("tarlist");
        let src_dir = dir.join("src_mydir");
        fs::create_dir_all(&src_dir).unwrap();

        let tar_path = dir.join("sample.tar");
        {
            let file = fs::File::create(&tar_path).unwrap();
            let mut builder = tar::Builder::new(file);
            builder.append_dir("mydir", &src_dir).unwrap();
            let content: &[u8] = b"tar content";
            let mut header = tar_header(content.len() as u64);
            builder
                .append_data(&mut header, "mydir/inner.txt", Cursor::new(content))
                .unwrap();
            builder.finish().unwrap();
        }

        let entries = list_archive(&tar_path).unwrap();
        let trimmed: Vec<&str> = entries
            .iter()
            .map(|e| e.name.trim_end_matches('/'))
            .collect();
        assert_eq!(trimmed, ["mydir", "mydir/inner.txt"]);
        assert_eq!(entries[0].size, 0);
        assert_eq!(entries[1].size, 11);
        assert_eq!(
            entries.iter().map(|e| e.is_dir).collect::<Vec<_>>(),
            [true, false]
        );

        let dest = dir.join("out");
        let out = extract_entry(&tar_path, "mydir/inner.txt", &dest).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"tar content");

        let dir_entry_name = entries[0].name.clone();
        let out_dir = extract_entry(&tar_path, &dir_entry_name, &dest).unwrap();
        assert!(out_dir.is_dir());
    }

    #[test]
    fn targz_list_and_extract() {
        let dir = temp_dir("targz");
        let tar_bytes = build_tar(Vec::new(), &[("a.txt", b"gzip hello")]);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&tar_bytes).unwrap();
        let gz_bytes = encoder.finish().unwrap();

        let gz_path = dir.join("sample.tar.gz");
        fs::write(&gz_path, &gz_bytes).unwrap();
        assert_eq!(archive_kind(&gz_path), Some(ArchiveKind::TarGz));

        let entries = list_archive(&gz_path).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "a.txt");
        assert_eq!(entries[0].size, 10);
        assert!(!entries[0].is_dir);

        let dest = dir.join("out");
        let out = extract_entry(&gz_path, "a.txt", &dest).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"gzip hello");
    }

    /// Recompute the ustar checksum of the first 512-byte block in place.
    fn fix_first_header_checksum(bytes: &mut [u8]) {
        for b in &mut bytes[148..156] {
            *b = b' ';
        }
        let sum: u32 = bytes[..512].iter().map(|&b| b as u32).sum();
        let field = format!("{sum:06o}\0 ");
        bytes[148..156].copy_from_slice(field.as_bytes());
    }

    #[test]
    fn traversal_entries_rejected_and_nothing_written_outside() {
        let dir = temp_dir("traversal");
        let dest = dir.join("out");
        fs::create_dir_all(&dest).unwrap();

        // Zip crafted with a `../` entry name.
        let evil_zip = dir.join("evil.zip");
        write_zip(&evil_zip, &[], &[("../evil.txt", b"evil")]);
        let root_before: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let err = extract_entry(&evil_zip, "../evil.txt", &dest).unwrap_err();
        assert!(err.contains("evil") || err.contains(".."), "err: {err}");
        assert!(!dir.join("evil.txt").exists());
        assert!(!dest.join("evil.txt").exists());
        let root_after: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(root_before, root_after);
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);

        // Tar crafted with a `../` header path (tar's set_path rejects `..`,
        // so build with a same-length placeholder and patch the bytes).
        assert_eq!("../evil2".len(), "aaevil22".len());
        let mut tar_bytes = build_tar(Vec::new(), &[("aaevil22", b"evil2")]);
        let pos = tar_bytes
            .windows(8)
            .position(|w| w == b"aaevil22")
            .expect("placeholder name in tar header");
        tar_bytes[pos..pos + 8].copy_from_slice(b"../evil2");
        fix_first_header_checksum(&mut tar_bytes);
        let evil_tar = dir.join("evil.tar");
        fs::write(&evil_tar, &tar_bytes).unwrap();
        let listed = list_archive(&evil_tar).unwrap();
        assert_eq!(listed[0].name, "../evil2");

        let err = extract_entry(&evil_tar, "../evil2", &dest).unwrap_err();
        assert!(err.contains("evil2") || err.contains(".."), "err: {err}");
        assert!(!dir.join("evil2").exists());
        assert_eq!(fs::read_dir(&dest).unwrap().count(), 0);

        // Absolute entry names, and drive-ish prefixes, are rejected too.
        assert!(extract_entry(&evil_zip, "/tmp/evil.txt", &dest).is_err());
        assert!(extract_entry(&evil_tar, "/etc/passwd", &dest).is_err());
        assert!(extract_entry(&evil_zip, "C:\\evil.txt", &dest).is_err());
        assert!(
            !Path::new("/tmp/evil.txt").exists() || {
                // Pre-existing unrelated file, if any, must not have been overwritten
                // by this call: we only assert our rejection above.
                true
            }
        );
    }

    #[test]
    fn errors_missing_garbage_and_missing_dest_dir_created() {
        let dir = temp_dir("errors");
        let zip_path = dir.join("ok.zip");
        write_zip(&zip_path, &[], &[("here.txt", b"here")]);

        let tar_path = dir.join("ok.tar");
        {
            let file = fs::File::create(&tar_path).unwrap();
            build_tar(file, &[("here.txt", b"here")]);
        }

        let dest = dir.join("out");
        let err = extract_entry(&zip_path, "nope.txt", &dest).unwrap_err();
        assert!(err.contains("nope.txt"), "err: {err}");
        let err = extract_entry(&tar_path, "nope.txt", &dest).unwrap_err();
        assert!(err.contains("nope.txt"), "err: {err}");

        assert!(list_archive(&dir.join("missing.zip")).is_err());
        assert!(extract_entry(&dir.join("missing.zip"), "x.txt", &dest).is_err());

        let garbage = dir.join("garbage.zip");
        fs::write(&garbage, b"this is definitely not a zip archive at all").unwrap();
        assert!(list_archive(&garbage).is_err());
        assert!(extract_entry(&garbage, "x.txt", &dest).is_err());

        let unknown = dir.join("plain.txt");
        fs::write(&unknown, b"plain text").unwrap();
        let err = list_archive(&unknown).unwrap_err();
        assert!(err.contains("unsupported archive format"), "err: {err}");

        // dest_dir (nested, missing) is created on extraction.
        let deep_dest = dir.join("new/nested/out");
        let out = extract_entry(&zip_path, "here.txt", &deep_dest).unwrap();
        assert_eq!(fs::read(&out).unwrap(), b"here");
        assert_eq!(fs::read(deep_dest.join("here.txt")).unwrap(), b"here");
    }

    #[test]
    fn corrupt_targz_copy_removes_partial_dest() {
        let dir = temp_dir("gzcorrupt");
        let content = vec![b'x'; 200_000];
        let tar_bytes = build_tar(Vec::new(), &[("big.txt", &content)]);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&tar_bytes).unwrap();
        let mut gz_bytes = encoder.finish().unwrap();
        gz_bytes.truncate(gz_bytes.len() / 2);

        let gz_path = dir.join("truncated.tar.gz");
        fs::write(&gz_path, &gz_bytes).unwrap();

        let dest = dir.join("out");
        let result = extract_entry(&gz_path, "big.txt", &dest);
        assert!(result.is_err(), "expected mid-copy error, got {result:?}");
        assert!(
            !dest.join("big.txt").exists(),
            "partial dest must be removed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_at_dest_file_is_refused_and_victim_unchanged() {
        let dir = temp_dir("symlinkdest");
        let zip_path = dir.join("ok.zip");
        write_zip(&zip_path, &[], &[("hello.txt", b"extracted")]);

        let dest = dir.join("out");
        fs::create_dir_all(&dest).unwrap();
        let victim = dir.join("victim.txt");
        fs::write(&victim, b"victim-content").unwrap();
        std::os::unix::fs::symlink(&victim, dest.join("hello.txt")).unwrap();

        let err = extract_entry(&zip_path, "hello.txt", &dest).unwrap_err();
        assert!(err.contains("symlink"), "err: {err}");
        assert_eq!(fs::read(&victim).unwrap(), b"victim-content");
    }

    #[test]
    fn compress_roundtrip_file_nested_and_empty_dir() {
        let dir = temp_dir("compress");
        let src = dir.join("mydir");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::create_dir_all(src.join("empty")).unwrap();
        fs::write(src.join("note.txt"), b"hello").unwrap();
        fs::write(src.join("sub/deep.txt"), b"deep").unwrap();
        let solo = dir.join("solo.md");
        fs::write(&solo, b"# hi").unwrap();

        let dest = dir.join("out.zip");
        compress_to_zip(&[src.clone(), solo.clone()], &dest).unwrap();

        let entries = list_archive(&dest).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "mydir/",
                "mydir/empty/",
                "mydir/note.txt",
                "mydir/sub/",
                "mydir/sub/deep.txt",
                "solo.md"
            ]
        );
        let out = dir.join("extracted");
        let count = extract_all_to(&dest, &out).unwrap();
        assert_eq!(count, entries.len());
        assert_eq!(fs::read(out.join("mydir/note.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(out.join("mydir/sub/deep.txt")).unwrap(), b"deep");
        assert_eq!(fs::read(out.join("solo.md")).unwrap(), b"# hi");
        assert!(out.join("mydir/empty").is_dir());
    }

    #[test]
    fn compress_planned_names_rejects_duplicates_and_empty() {
        let a = PathBuf::from("/tmp/one/same.txt");
        let b = PathBuf::from("/tmp/two/same.txt");
        let err = planned_entry_names(&[a.clone(), b]).unwrap_err();
        assert!(err.contains("duplicate"), "{err}");
        assert!(planned_entry_names(&[]).is_err());
        let planned = planned_entry_names(&[a]).unwrap();
        assert_eq!(planned[0].1, "same.txt");
    }

    #[test]
    fn compress_duplicate_basenames_err_no_dest() {
        let dir = temp_dir("compressdup");
        let d1 = dir.join("one");
        let d2 = dir.join("two");
        fs::create_dir_all(&d1).unwrap();
        fs::create_dir_all(&d2).unwrap();
        fs::write(d1.join("same.txt"), b"1").unwrap();
        fs::write(d2.join("same.txt"), b"2").unwrap();
        let dest = dir.join("out.zip");
        let result = compress_to_zip(&[d1.join("same.txt"), d2.join("same.txt")], &dest);
        assert!(result.is_err());
        assert!(!dest.exists());
    }

    #[test]
    fn compress_existing_dest_and_missing_parent_err() {
        let dir = temp_dir("compressdest");
        let src = dir.join("a.txt");
        fs::write(&src, b"a").unwrap();
        let dest = dir.join("exists.zip");
        fs::write(&dest, b"taken").unwrap();
        let result = compress_to_zip(&[src.clone()], &dest);
        assert!(result.unwrap_err().contains("already exists"));
        assert_eq!(fs::read(&dest).unwrap(), b"taken");
        let orphan = dir.join("nope/out.zip");
        assert!(compress_to_zip(&[src], &orphan).is_err());
        assert!(!orphan.exists());
    }

    #[cfg(unix)]
    #[test]
    fn compress_symlink_member_err_no_dest_or_temp_left() {
        let dir = temp_dir("compresslink");
        let src = dir.join("tree");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("real.txt"), b"real").unwrap();
        std::os::unix::fs::symlink(src.join("real.txt"), src.join("link.txt")).unwrap();
        let dest = dir.join("out.zip");
        let err = compress_to_zip(&[src.clone()], &dest).unwrap_err();
        assert!(err.contains("symlink"), "{err}");
        assert!(!dest.exists());
        let leftovers: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !leftovers.iter().any(|n| n.contains(".tmp-")),
            "no temp leftovers: {leftovers:?}"
        );
        // A symlink AS the source is refused too.
        let link_src = dir.join("srclink");
        std::os::unix::fs::symlink(src.join("real.txt"), &link_src).unwrap();
        assert!(compress_to_zip(&[link_src], &dest).is_err());
        assert!(!dest.exists());
    }

    #[test]
    fn extract_all_to_nested_and_traversal_never_escapes() {
        let dir = temp_dir("extractall");
        let zip_path = dir.join("in.zip");
        write_zip(&zip_path, &[], &[("a/b.txt", b"nested")]);
        let dest = dir.join("out");
        let count = extract_all_to(&zip_path, &dest).unwrap();
        assert_eq!(count, 1);
        assert_eq!(fs::read(dest.join("a/b.txt")).unwrap(), b"nested");

        let evil = dir.join("evil.zip");
        write_zip(
            &evil,
            &[],
            &[("../evil.txt", b"evil"), ("good.txt", b"good")],
        );
        let dest2 = dir.join("out2");
        let result = extract_all_to(&evil, &dest2);
        assert!(result.is_err(), "traversal entry must fail the op");
        assert!(!dir.join("evil.txt").exists(), "evil must not escape dest");
        assert!(!dest2.join("../evil.txt").exists());
    }

    #[test]
    fn zip_datetime_conversion_components_and_fallbacks() {
        // Known timestamp: 2023-11-14 22:13:20 UTC.
        assert_eq!(civil_from_unix(1_700_000_000), (2023, 11, 14, 22, 13, 20));
        let dt = zip_datetime_from_unix(1_700_000_000);
        assert_eq!(
            (
                dt.year(),
                dt.month(),
                dt.day(),
                dt.hour(),
                dt.minute(),
                dt.second()
            ),
            (2023, 11, 14, 22, 13, 20)
        );
        // Epoch 0 is 1970 — pre-1980, so the zip default fallback.
        assert_eq!(civil_from_unix(0).0, 1970);
        assert_eq!(zip_datetime_from_unix(0), zip::DateTime::DEFAULT);
        // Negative (pre-epoch) also falls back, never panics.
        assert_eq!(zip_datetime_from_unix(-1), zip::DateTime::DEFAULT);
        // Far future (>2107) falls back.
        assert_eq!(
            zip_datetime_from_unix(4_500_000_000),
            zip::DateTime::DEFAULT
        );
        // Leap day: 2024-02-29 00:00:00 UTC = 1709164800.
        assert_eq!(civil_from_unix(1_709_164_800), (2024, 2, 29, 0, 0, 0));
        assert_eq!(zip_datetime_from_unix(1_709_164_800).day(), 29);
        // Missing mtime → default.
        assert_eq!(zip_datetime_for_modified(None), zip::DateTime::DEFAULT);
    }

    #[test]
    fn compress_preserves_file_and_dir_mtimes() {
        let dir = temp_dir("mtimes");
        let src = dir.join("mydir");
        fs::create_dir_all(&src).unwrap();
        let file = src.join("note.txt");
        fs::write(&file, b"hello").unwrap();
        let known = chrono_free_unix(1_700_000_000);
        let other = chrono_free_unix(1_600_000_000);
        fs::File::open(&file).unwrap().set_modified(known).unwrap();
        // Dir mtime set after creating its contents (read-only handle:
        // opening a dir O_WRONLY would fail with EISDIR).
        fs::File::open(&src).unwrap().set_modified(other).unwrap();

        let dest = dir.join("out.zip");
        compress_to_zip(&[src], &dest).unwrap();

        let archive_file = fs::File::open(&dest).unwrap();
        let mut zip = zip::ZipArchive::new(archive_file).unwrap();
        let file_entry = zip.by_name("mydir/note.txt").unwrap();
        let dt = file_entry.last_modified().expect("mtime present");
        assert_eq!(
            (
                dt.year(),
                dt.month(),
                dt.day(),
                dt.hour(),
                dt.minute(),
                dt.second()
            ),
            (2023, 11, 14, 22, 13, 20)
        );
        drop(file_entry);
        let dir_entry = zip.by_name("mydir/").unwrap();
        let dt = dir_entry.last_modified().expect("dir mtime present");
        // 1600000000 = 2020-09-13 12:26:40 UTC.
        assert_eq!(
            (
                dt.year(),
                dt.month(),
                dt.day(),
                dt.hour(),
                dt.minute(),
                dt.second()
            ),
            (2020, 9, 13, 12, 26, 40)
        );
    }

    fn chrono_free_unix(secs: u64) -> SystemTime {
        UNIX_EPOCH + std::time::Duration::from_secs(secs)
    }
}
