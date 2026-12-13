//! Git repository detection/status/diff/log via the `git` CLI, plus an
//! `ignore`-crate `.gitignore` matcher. No `git2`; everything shells out.
//!
//! Paths are decoded with lossy UTF-8 (`String::from_utf8_lossy`): file
//! names with non-UTF-8 bytes are mangled (replacement characters), never
//! a panic. `-z` porcelain output is still parsed on raw bytes so spaces
//! and newlines in file names survive intact.

use std::ffi::OsStr;
use std::fs;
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

/// Environment applied to every production `git` invocation.
///
/// `GIT_TERMINAL_PROMPT=0` makes git fail fast instead of prompting for
/// credentials on the terminal, which could otherwise hang the (synchronous,
/// UI-thread) caller forever. This is deliberately the only env scrub:
/// config resolution is left untouched, and hooks still run (they are the
/// user's own repo hooks). No timeout is applied here.
fn git_env() -> [(&'static str, &'static str); 1] {
    [("GIT_TERMINAL_PROMPT", "0")]
}

/// Builds the `git -C <root>` command with [`git_env`] applied. Single
/// choke point for production git spawns (tests spawn git directly).
fn git_command(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    for (key, value) in git_env() {
        cmd.env(key, value);
    }
    cmd.arg("-C").arg(root);
    cmd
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
    let output = git_command(root)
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

/// Validates a caller-supplied path for a write action: it must be a
/// non-empty repo-relative path with no `..` component. Absolute paths
/// are rejected even when they point inside `root` — the contract is
/// relative paths only, and git is invoked with `-C root`, so a relative
/// path that passed this guard cannot escape the repo via `..`.
fn validate_rel_path(rel_path: &Path) -> Result<(), String> {
    if rel_path.as_os_str().is_empty() {
        return Err("path is empty".to_string());
    }
    if rel_path.is_absolute() {
        return Err(format!(
            "path must be relative to the repository root: {}",
            rel_path.display()
        ));
    }
    for component in rel_path.components() {
        if matches!(component, std::path::Component::ParentDir) {
            return Err(format!(
                "path must not escape the repository root: {}",
                rel_path.display()
            ));
        }
    }
    Ok(())
}

/// Stages `rel_path` (repo-relative): `git -C <root> add -A -- <rel>`.
/// `-A` is used uniformly (rather than plain `add --`) so that a path
/// deleted from disk stages its deletion instead of erroring with
/// "did not match any files"; for existing paths `-A -- <path>` stages
/// creation/modification of exactly that path, same as plain `add`.
/// Rejects absolute paths, empty paths, and `..` escapes before git runs.
pub fn stage_file(root: &Path, rel_path: &Path) -> Result<(), String> {
    validate_rel_path(rel_path)?;
    run_git_os(
        root,
        &[
            OsStr::new("add"),
            OsStr::new("-A"),
            OsStr::new("--"),
            rel_path.as_os_str(),
        ],
    )?;
    Ok(())
}

/// Unstages `rel_path` (repo-relative) via
/// `git -C <root> reset HEAD -- <rel>`. `reset` fails on an unborn HEAD
/// (fresh `git init`, no commits yet), so on failure this falls back to
/// `git rm --cached --ignore-unmatch -- <rel>`, which unstages a
/// newly-added file in exactly that case; `--ignore-unmatch` keeps the
/// fallback a no-op (success) for paths not in the index. If both fail,
/// the combined error is returned. Same path guard as [`stage_file`].
pub fn unstage_file(root: &Path, rel_path: &Path) -> Result<(), String> {
    validate_rel_path(rel_path)?;
    match run_git_os(
        root,
        &[
            OsStr::new("reset"),
            OsStr::new("HEAD"),
            OsStr::new("--"),
            rel_path.as_os_str(),
        ],
    ) {
        Ok(_) => Ok(()),
        Err(reset_err) => run_git_os(
            root,
            &[
                OsStr::new("rm"),
                OsStr::new("--cached"),
                OsStr::new("--ignore-unmatch"),
                OsStr::new("--"),
                rel_path.as_os_str(),
            ],
        )
        .map(|_| ())
        .map_err(|rm_err| {
            format!("reset failed: {reset_err}; rm --cached fallback failed: {rm_err}")
        }),
    }
}

/// Number of paths with staged changes:
/// `git -C <root> diff --cached --name-only -z`, counting non-empty
/// NUL-separated entries. Works on an unborn HEAD too — modern git
/// compares `--cached` against the empty tree pre-first-commit
/// (verified by the unborn-repo test).
pub fn staged_count(root: &Path) -> Result<usize, String> {
    let raw = run_git_raw(
        root,
        &[
            OsStr::new("diff"),
            OsStr::new("--cached"),
            OsStr::new("--name-only"),
            OsStr::new("-z"),
        ],
    )
    .map_err(|e| format!("staged diff failed: {e}"))?;
    Ok(raw.split(|b| *b == 0).filter(|e| !e.is_empty()).count())
}

/// Commits whatever is currently staged: `git -C <root> commit -m <msg>`,
/// with the message as a single argv element (no shell). Returns git's
/// stdout trimmed (e.g. `[main abc1234] my change`). No `--allow-empty`,
/// no hook bypass (`--no-verify`), no amend/sign-off/GPG flags — repo and
/// user config (including hooks and commit identity) apply as-is, so a
/// hook rejection or missing identity surfaces as `Err` with git's
/// stderr (capped by the `run_git` helper).
///
/// Guards, both checked before git runs: a whitespace-only message →
/// `Err("commit message is empty")`; nothing staged → `Err("nothing
/// staged")`.
pub fn commit_staged(root: &Path, message: &str) -> Result<String, String> {
    if message.trim().is_empty() {
        return Err("commit message is empty".to_string());
    }
    if staged_count(root)? == 0 {
        return Err("nothing staged".to_string());
    }
    let out = run_git_os(
        root,
        &[OsStr::new("commit"), OsStr::new("-m"), OsStr::new(message)],
    )?;
    Ok(out.trim().to_string())
}

/// Requires `root` itself to be a repository toplevel: runs
/// `git rev-parse --show-toplevel` and compares canonicalized paths.
/// Unlike [`detect_repo`] (which walks up from any subdirectory), a
/// subdirectory of a repo is rejected here — push/upstream actions take
/// the repo root, matching the other write actions in this module.
fn require_repo_root(root: &Path) -> Result<(), String> {
    let out = run_git(root, &["rev-parse", "--show-toplevel"])
        .map_err(|_| "not a git repository".to_string())?;
    let toplevel = PathBuf::from(out.trim());
    let canonical_root = fs::canonicalize(root).map_err(|_| "not a git repository".to_string())?;
    let canonical_toplevel =
        fs::canonicalize(&toplevel).map_err(|_| "not a git repository".to_string())?;
    if canonical_root != canonical_toplevel {
        return Err(format!(
            "not a git repository root: {} (toplevel is {})",
            root.display(),
            toplevel.display()
        ));
    }
    Ok(())
}

/// Whether the current branch has a resolvable upstream ref, via
/// `git -C <root> rev-parse --abbrev-ref --symbolic-full-name @{u}`.
/// Any failure (no upstream configured, no remote-tracking ref yet,
/// detached HEAD) counts as "no upstream". The probe needs the
/// remote-tracking ref to exist locally: a branch whose upstream is
/// configured (`branch.<name>.remote`/`merge`) but was never fetched
/// yet also has no resolvable `@{u}` revision and reads as
/// unresolvable here — a safe-direction false negative (plain
/// `git push` might succeed in that case, but we never push without a
/// resolvable upstream).
fn has_upstream(root: &Path) -> bool {
    match run_git(
        root,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    ) {
        Ok(name) => !name.trim().is_empty(),
        Err(_) => false,
    }
}

/// Pushes the current branch to its configured upstream:
/// `git -C <root> push` with no extra flags (no `--force`, no
/// `--set-upstream`, no tags flag). Returns the last non-empty line
/// of git's stdout, trimmed — commonly empty, since git writes push
/// progress and ref updates to stderr, which the `run_git` helper
/// discards on success.
///
/// Before pushing, the upstream is probed with
/// `rev-parse --abbrev-ref --symbolic-full-name @{u}`; if it does not
/// resolve, this returns
/// `Err("no resolvable upstream for current HEAD")` without running
/// `push`, so a bare `git push` can never fall back to a default
/// remote/refspec the user did not configure. Detached HEAD takes the
/// same error path (`@{u}` does not resolve without a branch). The
/// wording stays neutral ("resolvable", not "configured") because the
/// probe needs the remote-tracking ref to exist locally (e.g. after a
/// first `git push -u` or a fetch): a branch whose upstream is
/// configured but never fetched/pushed yet has no resolvable `@{u}`
/// and also takes this error path (safe-direction false negative; see
/// [`has_upstream`]). Non-fast-forward, auth, network, and
/// hook failures surface as `Err` with git's stderr (capped at 500
/// chars by the `run_git` helper); credentials are whatever the
/// user's git credential helpers provide — nothing is added here.
pub fn push_current(root: &Path) -> Result<String, String> {
    require_repo_root(root)?;
    if !has_upstream(root) {
        return Err("no resolvable upstream for current HEAD".to_string());
    }
    let out = run_git(root, &["push"])?;
    Ok(out
        .trim()
        .lines()
        .next_back()
        .unwrap_or("")
        .trim()
        .to_string())
}

/// Ahead/behind counts of `HEAD` versus its upstream, as
/// `(ahead, behind)`: `git -C <root> rev-list --left-right --count
/// @{u}...HEAD` lists upstream-only commits first (behind) and
/// `HEAD`-only commits second (ahead).
///
/// Returns `Ok(None)` when no upstream is configured or resolvable —
/// including detached HEAD — probed the same way as [`push_current`].
/// A non-repository `root` is `Err("not a git repository")` (via
/// [`require_repo_root`]); any other git failure (e.g. `rev-list`
/// failing after the upstream probe succeeded) is `Err` with context.
pub fn upstream_status(root: &Path) -> Result<Option<(usize, usize)>, String> {
    require_repo_root(root)?;
    if !has_upstream(root) {
        return Ok(None);
    }
    let out = run_git(
        root,
        &["rev-list", "--left-right", "--count", "@{u}...HEAD"],
    )
    .map_err(|e| format!("upstream status failed: {e}"))?;
    let mut counts = out.split_whitespace();
    let (behind, ahead) = match (counts.next(), counts.next(), counts.next()) {
        (Some(behind), Some(ahead), None) => {
            let parse = |s: &str| s.parse::<usize>();
            match (parse(behind), parse(ahead)) {
                (Ok(behind), Ok(ahead)) => (behind, ahead),
                _ => {
                    return Err(format!(
                        "unexpected rev-list --count output: {}",
                        out.trim()
                    ))
                }
            }
        }
        _ => {
            return Err(format!(
                "unexpected rev-list --count output: {}",
                out.trim()
            ))
        }
    };
    Ok(Some((ahead, behind)))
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

    #[test]
    fn git_command_disables_terminal_prompt() {
        assert_eq!(git_env(), [("GIT_TERMINAL_PROMPT", "0")]);
        let cmd = git_command(Path::new("/tmp"));
        let envs: Vec<_> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(
            envs,
            vec![("GIT_TERMINAL_PROMPT".to_string(), Some("0".to_string()))]
        );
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

    fn head(dir: &Path) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("run git rev-parse");
        assert!(out.status.success(), "rev-parse HEAD failed");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn stage_unstage_cycle() {
        if !git_available() {
            return;
        }
        let dir = temp_dir("stage-cycle");
        init_repo(&dir);
        write(&dir, "a.txt", "one\n");
        commit_all(&dir, "initial");
        write(&dir, "a.txt", "one\nchanged\n");

        let entries = status_entries(&dir).expect("status");
        let e = entry(&entries, "a.txt");
        assert_eq!(e.status, 'M');
        assert!(!e.staged);
        assert_eq!(staged_count(&dir).expect("staged count"), 0);

        stage_file(&dir, Path::new("a.txt")).expect("stage");
        let entries = status_entries(&dir).expect("status after stage");
        let e = entry(&entries, "a.txt");
        assert_eq!(e.status, 'M');
        assert!(e.staged);
        assert_eq!(staged_count(&dir).expect("staged count"), 1);

        unstage_file(&dir, Path::new("a.txt")).expect("unstage");
        let entries = status_entries(&dir).expect("status after unstage");
        let e = entry(&entries, "a.txt");
        assert_eq!(e.status, 'M');
        assert!(!e.staged);
        assert_eq!(staged_count(&dir).expect("staged count"), 0);
    }

    #[test]
    fn stage_deletion() {
        if !git_available() {
            return;
        }
        let dir = temp_dir("stage-del");
        init_repo(&dir);
        write(&dir, "gone.txt", "bye\n");
        commit_all(&dir, "initial");
        fs::remove_file(dir.join("gone.txt")).unwrap();

        stage_file(&dir, Path::new("gone.txt")).expect("stage deletion");
        let entries = status_entries(&dir).expect("status");
        let e = entry(&entries, "gone.txt");
        assert_eq!(e.status, 'D');
        assert!(e.staged);
        assert_eq!(staged_count(&dir).expect("staged count"), 1);
    }

    #[test]
    fn commit_flow_and_guards() {
        if !git_available() {
            return;
        }
        let dir = temp_dir("commit");
        init_repo(&dir);
        write(&dir, "a.txt", "one\n");
        write(&dir, "b.txt", "one\n");
        commit_all(&dir, "initial");

        // Nothing staged: Err before running git, HEAD unchanged.
        let before = head(&dir);
        let err = commit_staged(&dir, "should fail").expect_err("nothing staged");
        assert!(err.contains("nothing staged"), "{err}");
        assert_eq!(head(&dir), before);

        write(&dir, "a.txt", "two\n");
        write(&dir, "b.txt", "two\n");
        stage_file(&dir, Path::new("a.txt")).unwrap();
        stage_file(&dir, Path::new("b.txt")).unwrap();
        assert_eq!(staged_count(&dir).expect("staged count"), 2);

        // Empty message: Err before running git, HEAD unchanged.
        let err = commit_staged(&dir, "  \n ").expect_err("empty message");
        assert!(err.contains("commit message is empty"), "{err}");
        assert_eq!(head(&dir), before);

        let out = commit_staged(&dir, "my change").expect("commit");
        assert!(out.contains("my change"), "{out}");
        assert_ne!(head(&dir), before);

        let log = recent_commits(&dir, 1).expect("log");
        assert_eq!(log.len(), 1);
        assert!(log[0].contains("my change"), "{log:?}");
        assert!(status_entries(&dir).expect("status").is_empty());
        assert_eq!(staged_count(&dir).expect("staged count"), 0);
    }

    #[test]
    fn unborn_repo_stage_and_unstage() {
        if !git_available() {
            return;
        }
        let dir = temp_dir("unborn");
        init_repo(&dir);
        write(&dir, "new.txt", "new\n");

        stage_file(&dir, Path::new("new.txt")).expect("stage in unborn repo");
        assert_eq!(staged_count(&dir).expect("staged count"), 1);
        let entries = status_entries(&dir).expect("status");
        let e = entry(&entries, "new.txt");
        assert_eq!(e.status, 'A');
        assert!(e.staged);

        // reset HEAD fails with unborn HEAD; rm --cached fallback unstages.
        unstage_file(&dir, Path::new("new.txt")).expect("unstage in unborn repo");
        assert_eq!(staged_count(&dir).expect("staged count"), 0);
        let entries = status_entries(&dir).expect("status after unstage");
        let e = entry(&entries, "new.txt");
        assert_eq!(e.status, '?');
        assert!(!e.staged);
    }

    #[test]
    fn rel_path_traversal_guard() {
        if !git_available() {
            return;
        }
        let dir = temp_dir("guard");
        init_repo(&dir);
        write(&dir, "inside.txt", "x\n");
        commit_all(&dir, "initial");

        for bad in [
            Path::new("../outside.txt"),
            Path::new("a/../../outside.txt"),
            Path::new(""),
        ] {
            assert!(
                stage_file(&dir, bad).is_err(),
                "stage_file({bad:?}) must err"
            );
            assert!(
                unstage_file(&dir, bad).is_err(),
                "unstage_file({bad:?}) must err"
            );
        }
        // Absolute paths are rejected even when they point inside root:
        // the contract is repo-relative paths only.
        let abs = dir.join("inside.txt");
        assert!(abs.is_absolute());
        assert!(stage_file(&dir, &abs).is_err());
        assert!(unstage_file(&dir, &abs).is_err());
        // Guard errors happen before git runs: nothing staged.
        assert_eq!(staged_count(&dir).expect("staged count"), 0);
    }

    /// Bare `remote.git` plus a work repo whose `testbranch` already
    /// tracks `origin/testbranch` (established by a setup
    /// `git push -u`, via `Command` only — `push_current` itself never
    /// sets upstream). Returns `(bare, work)`.
    fn bare_remote_setup(tag: &str) -> (PathBuf, PathBuf) {
        let base = temp_dir(tag);
        git_ok(
            &base,
            &["init", "-q", "--bare", "-b", "testbranch", "remote.git"],
        );
        let bare = base.join("remote.git");
        let work = base.join("work");
        fs::create_dir_all(&work).expect("create work dir");
        init_repo(&work);
        write(&work, "a.txt", "one\n");
        commit_all(&work, "first");
        let bare_str = bare.to_str().expect("bare path is utf8 in tests");
        git_ok(&work, &["remote", "add", "origin", bare_str]);
        git_ok(&work, &["push", "-q", "-u", "origin", "testbranch"]);
        (bare, work)
    }

    #[test]
    fn push_current_and_upstream_status_with_local_bare_remote() {
        if !git_available() {
            return;
        }
        let (bare, work) = bare_remote_setup("pushremote");
        assert_eq!(
            upstream_status(&work).expect("upstream status"),
            Some((0, 0))
        );

        write(&work, "a.txt", "one\ntwo\n");
        commit_all(&work, "second");
        assert_eq!(
            upstream_status(&work).expect("upstream status"),
            Some((1, 0))
        );
        assert_ne!(head(&bare), head(&work));

        push_current(&work).expect("push_current");
        assert_eq!(head(&bare), head(&work), "bare remote received the push");
        assert_eq!(
            upstream_status(&work).expect("upstream status"),
            Some((0, 0))
        );
    }

    #[test]
    fn no_upstream_push_errs_and_status_is_none() {
        if !git_available() {
            return;
        }
        let dir = temp_dir("pushnoup");
        init_repo(&dir);
        write(&dir, "a.txt", "one\n");
        commit_all(&dir, "first");

        let err = push_current(&dir).expect_err("push without upstream must err");
        assert!(err.contains("upstream"), "{err}");
        assert_eq!(upstream_status(&dir).expect("upstream status"), None);
    }

    #[test]
    fn remote_without_upstream_push_errs_and_status_is_none() {
        if !git_available() {
            return;
        }
        // A bare remote exists and is configured as `origin`, but the
        // local branch was never pushed and has no upstream tracking
        // configured (`branch.<name>.remote`/`merge` unset, no
        // remote-tracking ref): push must still refuse, and status
        // must report no upstream.
        let base = temp_dir("pushremotewoup");
        git_ok(
            &base,
            &["init", "-q", "--bare", "-b", "testbranch", "remote.git"],
        );
        let bare = base.join("remote.git");
        let work = base.join("work");
        fs::create_dir_all(&work).expect("create work dir");
        init_repo(&work);
        write(&work, "a.txt", "one\n");
        commit_all(&work, "first");
        git_ok(
            &work,
            &[
                "remote",
                "add",
                "origin",
                bare.to_str().expect("bare path is utf8 in tests"),
            ],
        );

        let err = push_current(&work).expect_err("push without upstream must err");
        assert!(err.contains("upstream"), "{err}");
        assert_eq!(err, "no resolvable upstream for current HEAD");
        assert_eq!(upstream_status(&work).expect("upstream status"), None);
    }

    #[test]
    fn upstream_status_reports_behind_after_fetch() {
        if !git_available() {
            return;
        }
        let (bare, work) = bare_remote_setup("pushbehind");
        let base = bare.parent().expect("bare parent").to_path_buf();
        git_ok(
            &base,
            &["clone", "-q", bare.to_str().expect("utf8"), "clone2"],
        );
        let clone2 = base.join("clone2");
        git_ok(&clone2, &["config", "user.email", "test@example.com"]);
        git_ok(&clone2, &["config", "user.name", "Tester"]);
        git_ok(&clone2, &["config", "commit.gpgsign", "false"]);
        write(&clone2, "b.txt", "from clone2\n");
        commit_all(&clone2, "clone2 commit");
        git_ok(&clone2, &["push", "-q"]);

        git_ok(&work, &["fetch", "-q"]);
        assert_eq!(
            upstream_status(&work).expect("upstream status"),
            Some((0, 1))
        );
    }

    #[test]
    fn non_repo_dir_push_and_upstream_status_err() {
        if !git_available() {
            return;
        }
        let dir = temp_dir("pushnonrepo");
        let push_err = push_current(&dir).expect_err("push in non-repo must err");
        assert!(push_err.contains("not a git repository"), "{push_err}");
        let status_err = upstream_status(&dir).expect_err("upstream status in non-repo must err");
        assert!(status_err.contains("not a git repository"), "{status_err}");
    }
}
