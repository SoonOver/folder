//! Git repository detection/status/diff/log via the `git` CLI, plus an
//! `ignore`-crate `.gitignore` matcher. No `git2`; everything shells out.
//!
//! Paths are decoded with lossy UTF-8 (`String::from_utf8_lossy`): file
//! names with non-UTF-8 bytes are mangled (replacement characters), never
//! a panic. `-z` porcelain output is still parsed on raw bytes so spaces
//! and newlines in file names survive intact.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use ignore::gitignore::{Gitignore, GitignoreBuilder};

#[derive(Clone, Debug, PartialEq)]
pub struct RepoInfo {
    pub root: PathBuf,
    pub branch: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GitEntry {
    /// Relative to the repository root.
    pub path: PathBuf,
    /// `'M'` modified, `'A'` added, `'D'` deleted, `'R'` renamed,
    /// `'?'` untracked, `'!'` ignored (only if requested; status here
    /// never requests ignored files, so `'!'` does not occur in practice).
    pub status: char,
    pub staged: bool,
    /// Rename/copy source (repo-relative), else `None`.
    pub orig_path: Option<PathBuf>,
}

/// Runs `git -C <root> <args…>`, returning stdout decoded lossily.
/// Non-zero exit → `Err` with stderr trimmed and capped at 500 chars.
fn run_git(root: &Path, args: &[&str]) -> Result<String, String> {
    let os_args: Vec<&OsStr> = args.iter().copied().map(OsStr::new).collect();
    run_git_os(root, &os_args)
}

fn capped(text: &str) -> String {
    if text.len() <= 500 {
        return text.to_string();
    }
    let mut end = 500;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// Raw-bytes variant of [`run_git`]; used for `-z` porcelain parsing so
/// NUL separation and non-UTF-8 names survive until lossy per-field decode.
fn run_git_os(root: &Path, args: &[&OsStr]) -> Result<String, String> {
    let bytes = run_git_raw(root, args)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn run_git_raw(root: &Path, args: &[&OsStr]) -> Result<Vec<u8>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        return Err(if stderr.is_empty() {
            format!("git exited with {}", output.status)
        } else {
            capped(stderr)
        });
    }
    Ok(output.stdout)
}

/// Detects the repo containing `dir` by walking up via
/// `git rev-parse --show-toplevel`. `None` if `dir` is not in a work tree
/// (bare repos and non-repos included).
///
/// Branch comes from `rev-parse --abbrev-ref HEAD`; `"HEAD"` (detached),
/// empty output, or an error all yield `None` — except that an unborn
/// HEAD (fresh `git init`, no commits yet) makes `--abbrev-ref` fail, so
/// we fall back to `symbolic-ref --short -q HEAD`, which names the
/// not-yet-born branch. If both fail the branch is `None` but the repo
/// root is still returned.
pub fn detect_repo(dir: &Path) -> Option<RepoInfo> {
    let out = run_git(dir, &["rev-parse", "--show-toplevel"]).ok()?;
    let root = PathBuf::from(out.trim_end_matches(['\n', '\r']));
    if root.as_os_str().is_empty() {
        return None;
    }
    let branch = match run_git(&root, &["rev-parse", "--abbrev-ref", "HEAD"]) {
        Ok(name) => {
            let name = name.trim();
            if name.is_empty() || name == "HEAD" {
                None
            } else {
                Some(name.to_string())
            }
        }
        Err(_) => run_git(&root, &["symbolic-ref", "--short", "-q", "HEAD"])
            .ok()
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty()),
    };
    Some(RepoInfo { root, branch })
}

/// `git status --porcelain=v1 -z --untracked-files=normal`, parsed from
/// raw bytes. Each record is `XY <path>\0`; rename/copy records are
/// followed by one extra NUL field holding the source path (no `XY`
/// prefix — verified empirically: with `-z` the record carries the
/// destination, and the *next* field is the origin).
///
/// Mapping: `??` → `'?'` unstaged; otherwise `staged` iff X is neither
/// `' '` nor `'?'`, and the status char is X if X != `' '` else Y, with
/// every unmerged combination (see [`effective_status`]) and typechange
/// `T` shown as `'M'` and copy `C` shown as `'A'`. Ignored files are not
/// requested, hence never returned. Untracked directories collapse to a
/// single `?? newdir/` entry (`--untracked-files=normal`, trailing slash
/// kept in the path). Output order is git's, unchanged (documented, not
/// sorted).
pub fn status_entries(root: &Path) -> Result<Vec<GitEntry>, String> {
    let raw = run_git_raw(
        root,
        &[
            OsStr::new("status"),
            OsStr::new("--porcelain=v1"),
            OsStr::new("-z"),
            OsStr::new("--untracked-files=normal"),
        ],
    )?;
    Ok(parse_porcelain_z(&raw))
}

/// Maps a porcelain XY pair to the display status char.
///
/// Unmerged entries (merge in progress) occupy seven XY combinations per
/// `git status` docs — `DD` (both deleted), `AU` (added by us), `UD`
/// (deleted by them), `UA` (added by them), `DU` (deleted by us), `AA`
/// (both added) and `UU` (both updated) — and all display as `'M'`, so a
/// conflicted file never masquerades as a clean staged add/delete.
/// Otherwise the effective char is X if X != `' '` else Y, with copy `C`
/// shown as `'A'`, typechange `T` (and anything unrecognized) as `'M'`,
/// and `??`/`!!` passed through as `'?'`/`'!'`.
fn effective_status(x: u8, y: u8) -> char {
    if x == b'U' || y == b'U' || (x, y) == (b'A', b'A') || (x, y) == (b'D', b'D') {
        return 'M';
    }
    if x == b'?' && y == b'?' {
        return '?';
    }
    if x == b'!' && y == b'!' {
        return '!';
    }
    let effective = if x != b' ' { x } else { y };
    match effective {
        b'A' | b'C' => 'A',
        b'R' => 'R',
        b'D' => 'D',
        b'!' => '!',
        // 'M', typechange 'T', anything else.
        _ => 'M',
    }
}

fn parse_porcelain_z(raw: &[u8]) -> Vec<GitEntry> {
    let mut entries = Vec::new();
    let mut fields = raw.split(|b| *b == 0).peekable();
    while let Some(record) = fields.next() {
        if record.len() < 4 || record[2] != b' ' {
            continue; // trailing empty field or malformed record
        }
        let (x, y) = (record[0], record[1]);
        let path = PathBuf::from(String::from_utf8_lossy(&record[3..]).into_owned());
        let mut orig_path = None;
        if x == b'R' || x == b'C' || y == b'R' || y == b'C' {
            // Next NUL field is the rename/copy source.
            if let Some(orig) = fields.next() {
                let orig = String::from_utf8_lossy(orig).into_owned();
                if !orig.is_empty() {
                    orig_path = Some(PathBuf::from(orig));
                }
            }
        }
        let status = effective_status(x, y);
        // Staged formula: X (index) is anything but ' ' or '?'. `??`/`!!`
        // yield status '?'/'!' and stay unstaged; unmerged combos keep
        // the formula's result (e.g. AA/DD/AU → staged=true).
        let staged = status != '?' && status != '!' && x != b' ' && x != b'?';
        entries.push(GitEntry {
            path,
            status,
            staged,
            orig_path,
        });
    }
    entries
}

/// `git diff HEAD -- <rel_path>`: staged + unstaged changes versus HEAD,
/// as one string capped at 200_000 bytes (truncated at a char boundary,
/// with a `… (diff truncated)` marker appended). Untracked files have no
/// HEAD diff, so in a repo that has a HEAD this returns `""` for them —
/// no fallback; the UI can show "(untracked)" from [`status_entries`].
/// In a HEAD-less repo (fresh `git init`, no commits yet) `git diff HEAD`
/// exits 128, so this returns `Err` for every file instead; that error
/// surfaces via the `run_git` helper unchanged. The path is passed as a
/// single argv element after `--` (no shell), so it is injection-safe.
pub fn diff_for_file(root: &Path, rel_path: &Path) -> Result<String, String> {
    let mut diff = run_git_os(
        root,
        &[
            OsStr::new("diff"),
            OsStr::new("HEAD"),
            OsStr::new("--"),
            rel_path.as_os_str(),
        ],
    )?;
    const CAP: usize = 200_000;
    if diff.len() > CAP {
        let mut end = CAP;
        while !diff.is_char_boundary(end) {
            end -= 1;
        }
        diff.truncate(end);
        diff.push_str("\n… (diff truncated)");
    }
    Ok(diff)
}

/// `git log --oneline -n <limit>`, one commit per string.
/// `limit == 0` returns an empty vec without running git.
pub fn recent_commits(root: &Path, limit: usize) -> Result<Vec<String>, String> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let n = format!("-n{limit}");
    let out = run_git(root, &["log", "--oneline", &n])?;
    Ok(out.lines().map(|l| l.to_string()).collect())
}

/// `.gitignore` matcher rooted at a repo root, wrapping the `ignore`
/// crate's [`Gitignore`] plus the root used to relativize absolute paths.
#[derive(Clone, Debug)]
pub struct IgnoreMatcher {
    root: PathBuf,
    matcher: Gitignore,
}

impl IgnoreMatcher {
    /// Whether `path` (repo-relative, or absolute under the root) is
    /// ignored. Absolute paths outside the root are never ignored.
    /// Matching uses `matched_path_or_any_parents` on the root-stripped
    /// relative path, so contents of an ignored directory (e.g.
    /// `build/out.bin` for pattern `build/`) count as ignored — unlike
    /// the crate's plain `matched`, which only sees the path itself.
    /// Note the crate's caveat: a whitelist (`!`) match on the path wins
    /// immediately even under an ignored parent, whereas git would not
    /// re-include it; acceptable for a file-manager ignore display.
    pub fn is_ignored(&self, root_relative_or_absolute: &Path, is_dir: bool) -> bool {
        if root_relative_or_absolute.as_os_str().is_empty() {
            return false;
        }
        let rel = match root_relative_or_absolute.strip_prefix(&self.root) {
            Ok(rel) => rel.to_path_buf(),
            Err(_) if root_relative_or_absolute.is_absolute() => return false,
            Err(_) => root_relative_or_absolute.to_path_buf(),
        };
        if rel.as_os_str().is_empty() || rel == Path::new(".") {
            return false;
        }
        self.matcher
            .matched_path_or_any_parents(&rel, is_dir)
            .is_ignore()
    }
}

/// Builds an [`IgnoreMatcher`] from `<root>/.gitignore` if present (via
/// [`GitignoreBuilder`] rooted at `root`); a missing or unreadable file
/// (or a build error) yields a matcher that matches nothing.
pub fn load_ignore_matcher(root: &Path) -> IgnoreMatcher {
    let mut builder = GitignoreBuilder::new(root);
    let gitignore = root.join(".gitignore");
    if gitignore.is_file() {
        let _ = builder.add(&gitignore); // partial errors: valid globs still apply
    }
    let matcher = builder.build().unwrap_or_else(|_| Gitignore::empty());
    IgnoreMatcher {
        root: root.to_path_buf(),
        matcher,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn git_available() -> bool {
        Command::new("git")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before epoch")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("folder-git-{tag}-{}-{unique}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_repo(dir: &Path) {
        git_ok(dir, &["init", "-q", "-b", "testbranch"]);
        git_ok(dir, &["config", "user.email", "test@example.com"]);
        git_ok(dir, &["config", "user.name", "Tester"]);
        git_ok(dir, &["config", "commit.gpgsign", "false"]);
    }

    fn write(dir: &Path, name: &str, content: &str) {
        fs::write(dir.join(name), content).expect("write file");
    }

    fn commit_all(dir: &Path, subject: &str) {
        git_ok(dir, &["add", "-A"]);
        git_ok(dir, &["commit", "-q", "-m", subject]);
    }

    fn entry<'a>(entries: &'a [GitEntry], path: &str) -> &'a GitEntry {
        entries
            .iter()
            .find(|e| e.path == Path::new(path))
            .unwrap_or_else(|| panic!("no entry for {path}: {entries:?}"))
    }

    #[test]
    fn detect_from_nested_subdir() {
        if !git_available() {
            return;
        }
        let dir = temp_dir("detect");
        init_repo(&dir);
        let nested = dir.join("a").join("b");
        fs::create_dir_all(&nested).unwrap();
        // Unborn HEAD (no commits yet): branch still resolvable.
        let info = detect_repo(&nested).expect("repo detected from nested dir");
        assert_eq!(
            fs::canonicalize(&info.root).unwrap(),
            fs::canonicalize(&dir).unwrap()
        );
        assert_eq!(info.branch.as_deref(), Some("testbranch"));

        write(&dir, "a.txt", "hello\n");
        commit_all(&dir, "first");
        let info = detect_repo(&nested).expect("repo detected after commit");
        assert_eq!(
            fs::canonicalize(&info.root).unwrap(),
            fs::canonicalize(&dir).unwrap()
        );
        assert_eq!(info.branch.as_deref(), Some("testbranch"));
    }

    #[test]
    fn status_maps_mod_added_untracked_renamed_deleted() {
        if !git_available() {
            return;
        }
        let dir = temp_dir("status");
        init_repo(&dir);
        write(&dir, "a.txt", "one\n");
        write(&dir, "todelete.txt", "bye\n");
        write(&dir, "oldname.txt", "rename me\n");
        commit_all(&dir, "initial");

        write(&dir, "a.txt", "one\nchanged\n"); // unstaged M
        write(&dir, "staged_new.txt", "new\n");
        git_ok(&dir, &["add", "staged_new.txt"]); // staged A
        write(&dir, "untracked.txt", "?\n"); // ??
        git_ok(&dir, &["mv", "oldname.txt", "renamed.txt"]); // staged R
        fs::remove_file(dir.join("todelete.txt")).unwrap(); // unstaged D

        let entries = status_entries(&dir).expect("status");
        let m = entry(&entries, "a.txt");
        assert_eq!(m.status, 'M');
        assert!(!m.staged);
        assert_eq!(m.orig_path, None);

        let a = entry(&entries, "staged_new.txt");
        assert_eq!(a.status, 'A');
        assert!(a.staged);

        let u = entry(&entries, "untracked.txt");
        assert_eq!(u.status, '?');
        assert!(!u.staged);

        let r = entry(&entries, "renamed.txt");
        assert_eq!(r.status, 'R');
        assert!(r.staged);
        assert_eq!(r.orig_path.as_deref(), Some(Path::new("oldname.txt")));

        let d = entry(&entries, "todelete.txt");
        assert_eq!(d.status, 'D');
        assert!(!d.staged);
    }

    #[test]
    fn effective_status_maps_unmerged_and_common_combos() {
        // Every unmerged XY combination displays as 'M'.
        for (x, y) in [
            (b'D', b'D'),
            (b'A', b'U'),
            (b'U', b'D'),
            (b'U', b'A'),
            (b'D', b'U'),
            (b'A', b'A'),
            (b'U', b'U'),
        ] {
            assert_eq!(
                effective_status(x, y),
                'M',
                "unmerged {}{} must map to 'M'",
                x as char,
                y as char
            );
        }
        // Common non-conflict combinations.
        let common: [(u8, u8, char); 9] = [
            (b'M', b' ', 'M'),
            (b' ', b'M', 'M'),
            (b'M', b'M', 'M'),
            (b'A', b' ', 'A'),
            (b'D', b' ', 'D'),
            (b' ', b'D', 'D'),
            (b'R', b' ', 'R'),
            (b'?', b'?', '?'),
            (b' ', b'A', 'A'),
        ];
        for (x, y, want) in common {
            assert_eq!(effective_status(x, y), want, "{}{}", x as char, y as char);
        }
    }

    #[test]
    fn status_maps_add_add_conflict_to_m() {
        if !git_available() {
            return;
        }
        let dir = temp_dir("conflict");
        git_ok(&dir, &["init", "-q", "-b", "main"]);
        git_ok(&dir, &["config", "user.email", "test@example.com"]);
        git_ok(&dir, &["config", "user.name", "Tester"]);
        git_ok(&dir, &["config", "commit.gpgsign", "false"]);
        write(&dir, "base.txt", "base\n");
        commit_all(&dir, "baseline");

        git_ok(&dir, &["checkout", "-q", "-b", "feature"]);
        write(&dir, "clash.txt", "feature version\n");
        commit_all(&dir, "feature adds clash.txt");

        git_ok(&dir, &["checkout", "-q", "main"]);
        write(&dir, "clash.txt", "main version\n");
        commit_all(&dir, "main adds clash.txt");

        // Merge must conflict (add/add on clash.txt → porcelain `AA`).
        let merge = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["merge", "feature"])
            .output()
            .expect("run git merge");
        assert!(!merge.status.success(), "merge should conflict");

        let entries = status_entries(&dir).expect("status");
        let clash = entry(&entries, "clash.txt");
        assert_eq!(clash.status, 'M', "AA conflict must map to 'M': {clash:?}");
        assert!(
            clash.staged,
            "AA keeps staged=true per staged formula: {clash:?}"
        );
    }

    #[test]
    fn diff_covers_modified_and_empty_for_untracked() {
        if !git_available() {
            return;
        }
        let dir = temp_dir("diff");
        init_repo(&dir);
        write(&dir, "a.txt", "one\n");
        commit_all(&dir, "initial");
        write(&dir, "a.txt", "one\nadded line\n");
        write(&dir, "untracked.txt", "untracked\n");

        let diff = diff_for_file(&dir, Path::new("a.txt")).expect("diff");
        assert!(diff.contains("+added line"), "diff was: {diff}");
        assert_eq!(
            diff_for_file(&dir, Path::new("untracked.txt")).expect("diff untracked"),
            ""
        );
    }

    #[test]
    fn recent_commits_oneline_and_limit() {
        if !git_available() {
            return;
        }
        let dir = temp_dir("log");
        init_repo(&dir);
        write(&dir, "a.txt", "1\n");
        commit_all(&dir, "first subject");
        write(&dir, "a.txt", "2\n");
        commit_all(&dir, "second subject");

        let all = recent_commits(&dir, 10).expect("log");
        assert_eq!(all.len(), 2);
        assert!(all[0].contains("second subject"), "{all:?}");
        assert!(all[1].contains("first subject"), "{all:?}");

        let one = recent_commits(&dir, 1).expect("log 1");
        assert_eq!(one.len(), 1);
        assert!(one[0].contains("second subject"));

        assert!(recent_commits(&dir, 0).expect("log 0").is_empty());
    }

    #[test]
    fn ignore_matcher_patterns_and_forms() {
        let dir = temp_dir("ignore");
        write(&dir, ".gitignore", "*.log\nbuild/\n");
        let matcher = load_ignore_matcher(&dir);
        assert!(matcher.is_ignored(Path::new("x.log"), false));
        assert!(matcher.is_ignored(Path::new("sub/deep/y.log"), false));
        assert!(matcher.is_ignored(Path::new("build"), true));
        assert!(matcher.is_ignored(Path::new("build/out.bin"), false));
        assert!(!matcher.is_ignored(Path::new("keep.txt"), false));
        assert!(!matcher.is_ignored(Path::new("build"), false));
        // Absolute path under the root.
        assert!(matcher.is_ignored(&dir.join("x.log"), false));
        assert!(matcher.is_ignored(&dir.join("build/out.bin"), false));
        // Absolute path outside the root is never ignored.
        assert!(!matcher.is_ignored(Path::new("/etc/x.log"), false));
    }

    #[test]
    fn ignore_matcher_without_gitignore_matches_nothing() {
        let dir = temp_dir("ignore-empty");
        let matcher = load_ignore_matcher(&dir);
        assert!(!matcher.is_ignored(Path::new("x.log"), false));
        assert!(!matcher.is_ignored(&dir.join("build/out.bin"), false));
    }

    #[test]
    fn non_repo_dir_detects_none_and_status_errors() {
        if !git_available() {
            return;
        }
        let dir = temp_dir("nonrepo");
        assert!(detect_repo(&dir).is_none());
        assert!(status_entries(&dir).is_err());
    }
}
