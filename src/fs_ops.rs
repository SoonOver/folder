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
}
