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
}
