//! Compile/run code files with system toolchains.
//!
//! The UI calls [`plan_for`] to decide how a file would be run, then
//! [`start`] to execute that plan streaming output as [`RunEvent`]s.
//! This module never downloads or installs anything: when a required
//! tool is missing the plan carries [`MissingTool`] hints (an Arch
//! install command and a download page) for the UI to offer.
//!
//! Missing-tool table (one sensible Arch command per tool family):
//!
//! | tool(s) | install_command | download_url |
//! |---|---|---|
//! | rustc / cargo | `pacman -S rustup` | https://www.rust-lang.org/tools/install |
//! | python3 / python | `pacman -S python` | https://www.python.org/downloads/ |
//! | node | `pacman -S nodejs` | https://nodejs.org/ |
//! | tsx | `npm install -g tsx` | https://tsx.is |
//! | cc/gcc/clang, c++/g++/clang++ | `pacman -S base-devel` | https://gcc.gnu.org/ |
//! | go | `pacman -S go` | https://go.dev/dl/ |
//! | java | `pacman -S jdk-openjdk` | https://adoptium.net/ |
//! | bash | `pacman -S bash` | None |
//! | ruby | `pacman -S ruby` | https://www.ruby-lang.org/en/downloads/ |
//! | perl | `pacman -S perl` | https://www.perl.org/get.html |
//! | php | `pacman -S php` | https://www.php.net/downloads.php |
//! | lua | `pacman -S lua` | https://www.lua.org/download.html |
//!
//! Step programs/args may contain the placeholders `{file}` (the file
//! being run) and `{exe}` (a temp executable path computed once per
//! [`start`] call when any step references it); both are substituted
//! at start time.
//!
//! stdin is a line-oriented pipe: every child (compile steps too)
//! gets `Stdio::piped()` stdin, the UI writes lines via
//! [`RunHandle::write_stdin`] and signals EOF via
//! [`RunHandle::close_stdin`]. Programs requiring a TTY (isatty
//! checks, raw-mode/ncurses UIs, password prompts reading
//! `/dev/tty`) are unsupported in piped mode via [`start`].
//!
//! PTY mode via [`start_pty`]: build/compile steps before the final
//! step run piped exactly as in [`start`]; only the FINAL step runs
//! under a pseudo-terminal (merged stdout+stderr stream, emitted as
//! [`OutStream::Stdout`] lines — the stream distinction is lost under
//! a PTY). A 1-step plan's single step is the PTY step. PTY stdin
//! offers both the line-oriented `write_stdin` (appends `\n`, exactly
//! as piped mode) and the raw-byte `write_raw` for per-keystroke
//! forwarding to raw-mode TUIs (bytes verbatim, no newline).
//! `close_stdin` on a PTY handle writes the cooked-mode VEOF byte
//! (0x04, Ctrl-D, no newline), which gives the reader EOF on a
//! canonical-mode line discipline, and takes the writer slot so later
//! writes Err like piped mode. PTY children are session leaders
//! (portable-pty's unix `pre_exec` calls `setsid()`), so `stop()`
//! kills the whole process group with `killpg(pid, SIGKILL)` first —
//! never do that for piped children, which share Folder's process
//! group and would take Folder down with them.

use portable_pty::{native_pty_system, Child as PtyChildTrait, CommandBuilder, MasterPty, PtySize};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OutStream {
    Stdout,
    Stderr,
}

#[derive(Clone, Debug)]
pub enum RunEvent {
    /// Label of the step about to run.
    StepStarted(String),
    /// One output line (no trailing newline).
    Line(OutStream, String),
    /// Final exit code of the (last) step; `None` if stopped or signalled.
    Finished(Option<i32>),
    /// Spawn/start failure, human-readable message.
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct MissingTool {
    pub tool: String,
    pub install_command: String,
    pub download_url: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RunStep {
    pub label: String,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
}

#[derive(Clone, Debug)]
pub struct RunPlan {
    pub language: String,
    pub steps: Vec<RunStep>,
    pub missing: Vec<MissingTool>,
}

/// Look up `program` on `PATH`; if it contains `/`, check it directly.
pub fn which(program: &Path) -> Option<PathBuf> {
    let has_separator = program
        .to_str()
        .map(|s| s.contains('/'))
        .unwrap_or_else(|| program.components().count() > 1);
    if has_separator {
        return if is_executable_file(program) {
            Some(program.to_path_buf())
        } else {
            None
        };
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(program);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn missing_tool(first_candidate: &str) -> MissingTool {
    let (tool, install_command, download_url): (&str, &str, Option<&str>) = match first_candidate {
        "rustc" | "cargo" => (
            "Rust (rustc/cargo)",
            "pacman -S rustup",
            Some("https://www.rust-lang.org/tools/install"),
        ),
        "python3" | "python" => (
            first_candidate,
            "pacman -S python",
            Some("https://www.python.org/downloads/"),
        ),
        "node" => (
            first_candidate,
            "pacman -S nodejs",
            Some("https://nodejs.org/"),
        ),
        "tsx" => (
            first_candidate,
            "npm install -g tsx",
            Some("https://tsx.is"),
        ),
        "cc" | "gcc" | "clang" | "c++" | "g++" | "clang++" => (
            first_candidate,
            "pacman -S base-devel",
            Some("https://gcc.gnu.org/"),
        ),
        "go" => (first_candidate, "pacman -S go", Some("https://go.dev/dl/")),
        "java" => (
            first_candidate,
            "pacman -S jdk-openjdk",
            Some("https://adoptium.net/"),
        ),
        "bash" => (first_candidate, "pacman -S bash", None),
        "ruby" => (
            first_candidate,
            "pacman -S ruby",
            Some("https://www.ruby-lang.org/en/downloads/"),
        ),
        "perl" => (
            first_candidate,
            "pacman -S perl",
            Some("https://www.perl.org/get.html"),
        ),
        "php" => (
            first_candidate,
            "pacman -S php",
            Some("https://www.php.net/downloads.php"),
        ),
        "lua" => (
            first_candidate,
            "pacman -S lua",
            Some("https://www.lua.org/download.html"),
        ),
        other => (other, "", None),
    };
    MissingTool {
        tool: tool.to_string(),
        install_command: install_command.to_string(),
        download_url: download_url.map(str::to_string),
    }
}

/// Pick the first candidate found by [`which`]; if none is found, use
/// the first candidate name and report it as missing.
fn resolve_candidate(candidates: &[&str]) -> (String, Vec<MissingTool>) {
    for cand in candidates {
        if which(Path::new(cand)).is_some() {
            return ((*cand).to_string(), Vec::new());
        }
    }
    let first = candidates.first().copied().unwrap_or_default();
    (first.to_string(), vec![missing_tool(first)])
}

fn parent_dir(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

fn single_step_plan(
    language: &str,
    candidates: &[&str],
    args: Vec<String>,
    cwd: PathBuf,
) -> RunPlan {
    let (program, missing) = resolve_candidate(candidates);
    let label = program.clone();
    RunPlan {
        language: language.to_string(),
        steps: vec![RunStep {
            label,
            program,
            args,
            cwd,
        }],
        missing,
    }
}

/// Plan how to compile/run `path`, by extension (case-insensitive).
/// Returns `None` for unsupported extensions. Steps use the
/// `{file}`/`{exe}` placeholders, substituted by [`start`].
pub fn plan_for(path: &Path) -> Option<RunPlan> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())?;
    let cwd = parent_dir(path);
    let file_arg = || vec!["{file}".to_string()];

    match ext.as_str() {
        "rs" => {
            // Cargo project? Search ancestors of the file's dir upward.
            let mut cargo_root: Option<PathBuf> = None;
            for anc in cwd.ancestors() {
                if anc.join("Cargo.toml").is_file() {
                    cargo_root = Some(if anc.as_os_str().is_empty() {
                        PathBuf::from(".")
                    } else {
                        anc.to_path_buf()
                    });
                    break;
                }
            }
            if let Some(root) = cargo_root {
                let (program, missing) = resolve_candidate(&["cargo"]);
                return Some(RunPlan {
                    language: "Rust (cargo)".to_string(),
                    steps: vec![RunStep {
                        label: "cargo run".to_string(),
                        program,
                        args: vec!["run".to_string(), "--quiet".to_string()],
                        cwd: root,
                    }],
                    missing,
                });
            }
            let (program, missing) = resolve_candidate(&["rustc"]);
            Some(RunPlan {
                language: "Rust".to_string(),
                steps: vec![
                    RunStep {
                        label: "rustc".to_string(),
                        program,
                        args: vec!["{file}".to_string(), "-o".to_string(), "{exe}".to_string()],
                        cwd: cwd.clone(),
                    },
                    RunStep {
                        label: "run".to_string(),
                        program: "{exe}".to_string(),
                        args: Vec::new(),
                        cwd,
                    },
                ],
                missing,
            })
        }
        "py" => Some(single_step_plan(
            "Python",
            &["python3", "python"],
            file_arg(),
            cwd,
        )),
        "js" | "mjs" => Some(single_step_plan("JavaScript", &["node"], file_arg(), cwd)),
        "ts" => Some(single_step_plan("TypeScript", &["tsx"], file_arg(), cwd)),
        "c" => {
            let (program, missing) = resolve_candidate(&["cc", "gcc", "clang"]);
            Some(RunPlan {
                language: "C".to_string(),
                steps: vec![
                    RunStep {
                        label: "compile (C)".to_string(),
                        program,
                        args: vec![
                            "-O2".to_string(),
                            "-std=c17".to_string(),
                            "{file}".to_string(),
                            "-o".to_string(),
                            "{exe}".to_string(),
                        ],
                        cwd: cwd.clone(),
                    },
                    RunStep {
                        label: "run".to_string(),
                        program: "{exe}".to_string(),
                        args: Vec::new(),
                        cwd,
                    },
                ],
                missing,
            })
        }
        "cpp" | "cc" | "cxx" | "c++" => {
            let (program, missing) = resolve_candidate(&["c++", "g++", "clang++"]);
            Some(RunPlan {
                language: "C++".to_string(),
                steps: vec![
                    RunStep {
                        label: "compile (C++)".to_string(),
                        program,
                        args: vec![
                            "-O2".to_string(),
                            "-std=c++17".to_string(),
                            "{file}".to_string(),
                            "-o".to_string(),
                            "{exe}".to_string(),
                        ],
                        cwd: cwd.clone(),
                    },
                    RunStep {
                        label: "run".to_string(),
                        program: "{exe}".to_string(),
                        args: Vec::new(),
                        cwd,
                    },
                ],
                missing,
            })
        }
        "go" => Some(single_step_plan(
            "Go",
            &["go"],
            vec!["run".to_string(), "{file}".to_string()],
            cwd,
        )),
        "java" => Some(single_step_plan("Java", &["java"], file_arg(), cwd)),
        "sh" => Some(single_step_plan("Shell (bash)", &["bash"], file_arg(), cwd)),
        "rb" => Some(single_step_plan("Ruby", &["ruby"], file_arg(), cwd)),
        "pl" => Some(single_step_plan("Perl", &["perl"], file_arg(), cwd)),
        "php" => Some(single_step_plan("PHP", &["php"], file_arg(), cwd)),
        "lua" => Some(single_step_plan("Lua", &["lua"], file_arg(), cwd)),
        _ => None,
    }
}

/// Stdin side of a running step: a pipe for piped steps, or the PTY
/// master writer for the PTY step. Both accept line+`\n` writes
/// (`write_stdin`) and verbatim raw bytes (`write_raw`); they differ
/// only in `close_stdin` semantics (see [`RunHandle::close_stdin`]).
enum StdinWriter {
    Pipe(ChildStdin),
    Pty(Box<dyn Write + Send>),
}

impl Write for StdinWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            StdinWriter::Pipe(w) => w.write(buf),
            StdinWriter::Pty(w) => w.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            StdinWriter::Pipe(w) => w.flush(),
            StdinWriter::Pty(w) => w.flush(),
        }
    }
}

/// A running step's child, in either execution mode. The variants
/// stay distinct (rather than one boxed trait object) so piped mode
/// keeps std `Child::kill` byte-for-behavior (SIGKILL), while PTY
/// mode can do a process-group kill.
enum RunningChild {
    Piped(Child),
    Pty(Box<dyn PtyChildTrait + Send + Sync>),
}

/// Kill a PTY child: process-group SIGKILL first, then the portable
/// child kill (SIGHUP on unix) as fallback.
///
/// portable-pty 0.9.0's unix spawn (`src/unix.rs`, slave
/// `spawn_command` → `Stdio`-based spawn with a `pre_exec` hook)
/// calls `libc::setsid()` in the child before exec, making it a
/// session leader: `pgid == pid`. `killpg(pid, SIGKILL)` therefore
/// reaches the child *and* every grandchild that did not itself call
/// `setsid()` — exactly what `stop()` needs for e.g. a program that
/// spawned its own `sleep`.
///
/// NEVER use this on a piped child: piped children share Folder's
/// process group, so `killpg(grandchild_pid...)` / `killpg(own pgid)`
/// semantics would kill Folder itself. Piped mode keeps
/// `Child::kill` ONLY.
fn kill_pty_child(child: &mut (dyn PtyChildTrait + Send + Sync)) {
    #[cfg(unix)]
    {
        if let Some(pid) = child.process_id() {
            // pgid == pid, see fn doc. Return value deliberately
            // ignored: ESRCH (group already gone) is fine, and the
            // fallback kill below still runs.
            unsafe {
                libc::killpg(pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
}

fn kill_running_child(child: &mut RunningChild) {
    match child {
        RunningChild::Piped(c) => {
            let _ = c.kill();
        }
        RunningChild::Pty(c) => kill_pty_child(c.as_mut()),
    }
}

pub struct RunHandle {
    pub rx: mpsc::Receiver<RunEvent>,
    stop_requested: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    child: Arc<Mutex<Option<RunningChild>>>,
    stdin: Arc<Mutex<Option<StdinWriter>>>,
    /// PTY master for the running PTY step (resize); `None` for
    /// piped handles and between steps. Locking discipline matches
    /// the other slots: never held together with child/stdin locks.
    pty_master: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
    /// True only for handles created by [`start_pty`]. Distinguishes
    /// "piped handle" (resize always Err) from a PTY handle whose
    /// master slot is temporarily empty (e.g. still compiling).
    is_pty: bool,
}

impl RunHandle {
    /// Request stop: set the stop flag and kill the current child, if
    /// any. The manager thread then sends `Finished(None)` (documented
    /// choice: a stopped run has no exit code). Safe to call multiple
    /// times or after the run has finished.
    ///
    /// Piped child: `Child::kill()` only (SIGKILL) — see
    /// [`kill_running_child`] for why `killpg` must never be used
    /// there. PTY child: process-group SIGKILL first (the child is a
    /// session leader, so grandchildren die too), then the portable
    /// kill fallback.
    pub fn stop(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
        let mut guard = match self.child.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(child) = guard.as_mut() {
            kill_running_child(child);
        }
    }

    /// Resize the PTY of a [`start_pty`] handle to `cols`×`rows`
    /// (sends SIGWINCH to the child via the kernel winsize update).
    /// `Err` for piped handles, and for PTY handles whose PTY step
    /// is not currently running (still compiling, or finished).
    pub fn resize_pty(&self, cols: u16, rows: u16) -> Result<(), String> {
        if !self.is_pty {
            return Err("not a PTY handle".to_string());
        }
        let guard = match self.pty_master.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(master) = guard.as_ref() else {
            return Err("program is not running".to_string());
        };
        master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("failed to resize PTY: {e}"))
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Write one line to the running child's stdin.
    ///
    /// Always appends exactly one `\n` after `line` — pass raw user
    /// text without a trailing newline. Writing an empty line sends
    /// just `\n` (valid input). Returns `Err("program is not
    /// running")` when there is no stdin slot (not started, already
    /// closed via [`Self::close_stdin`], or finished/cleaned up);
    /// pipe IO errors (e.g. broken pipe after the child exited) are
    /// mapped to `Err` with context, never panic.
    ///
    /// Lock ordering: the stdin-slot lock and the child-slot lock are
    /// never held simultaneously anywhere in this module —
    /// `write_stdin` locks only the stdin slot, [`Self::stop`] locks
    /// only the child slot, and the manager thread takes each slot
    /// only in separate, non-overlapping blocks. The lock is held
    /// only for the write+flush itself, never across waits.
    pub fn write_stdin(&self, line: &str) -> Result<(), String> {
        let mut guard = match self.stdin.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(stdin) = guard.as_mut() else {
            return Err("program is not running".to_string());
        };
        stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.write_all(b"\n"))
            .and_then(|()| stdin.flush())
            .map_err(|e| format!("failed to write to program stdin: {e}"))
    }

    /// Write raw bytes verbatim to the running child's stdin: no
    /// newline is appended and no translation is done — one
    /// `write_all` of the full slice plus a flush, under the
    /// stdin-slot lock. Mode-agnostic at the byte level: on a PTY
    /// handle the bytes go to the PTY master writer (for forwarding
    /// individual keystrokes / escape sequences to a raw-mode TUI);
    /// on a piped handle they go to `ChildStdin` as-is (line
    /// discipline is then the caller's choice). [`Self::write_stdin`]
    /// remains the line-oriented API.
    ///
    /// An empty slice writes nothing and returns `Ok(())` — provided
    /// the stdin slot is still present: the slot is checked first, so
    /// after finish/`close_stdin` even an empty write returns
    /// `Err("program is not running")` like any other write. After
    /// [`Self::close_stdin`] in either mode (pipe slot dropped, or PTY
    /// VEOF sent and writer slot taken) `write_raw` always Errs.
    /// IO errors (broken pipe, PTY EIO after exit) map to `Err` with
    /// context, never panic. Lock discipline matches `write_stdin`:
    /// only the stdin slot is locked, only for write+flush.
    pub fn write_raw(&self, bytes: &[u8]) -> Result<(), String> {
        let mut guard = match self.stdin.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(stdin) = guard.as_mut() else {
            return Err("program is not running".to_string());
        };
        if bytes.is_empty() {
            return Ok(());
        }
        stdin
            .write_all(bytes)
            .and_then(|()| stdin.flush())
            .map_err(|e| format!("failed to write to program stdin: {e}"))
    }

    /// Close the child's stdin (the child sees EOF). Takes the
    /// stdin handle out of the shared slot and drops it; subsequent
    /// [`Self::write_stdin`] and [`Self::write_raw`] calls return
    /// `Err("program is not running")`. Harmless no-op when no stdin
    /// slot is present (e.g. after the run already finished). The
    /// manager thread also clears the slot at the end of each step,
    /// so this never races a double-take into a panic.
    ///
    /// Piped mode: dropping the pipe writer is the EOF. PTY mode
    /// has no pipe close to drop, so instead this writes a single
    /// VEOF byte (0x04, Ctrl-D, no newline): in cooked/canonical
    /// mode the line discipline delivers EOF to the reading program
    /// (at an empty line; mid-line it flushes the partial line). The
    /// taken writer is then dropped, so — exactly like piped mode —
    /// the slot is empty and later writes Err. Note dropping a PTY
    /// master writer is not itself the EOF signal here; the 0x04
    /// byte is.
    pub fn close_stdin(&self) {
        let taken = {
            let mut guard = match self.stdin.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.take()
        };
        if let Some(StdinWriter::Pty(mut w)) = taken {
            let _ = w.write_all(&[0x04]);
            let _ = w.flush();
            drop(w);
        }
        // Pipe variant (or None): plain drop taken above is the EOF.
    }
}

fn substitute(template: &str, file: &str, exe: &str) -> String {
    template.replace("{file}", file).replace("{exe}", exe)
}

fn temp_exe_path(file: &Path) -> PathBuf {
    let stem_raw = file
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "main".to_string());
    let stem: String = stem_raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stem = if stem.is_empty() {
        "main".to_string()
    } else {
        stem
    };
    // Per-process counter suffix: two concurrent runs of same-stemmed
    // files (e.g. hello.c and hello.rs) must not share one temp exe —
    // one's cleanup would delete the other's binary mid-run.
    static EXE_COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = EXE_COUNTER.fetch_add(1, Ordering::SeqCst);
    let suffix = if cfg!(windows) { ".exe" } else { "" };
    let name = format!("folder-run-{}-{}-{}{}", std::process::id(), stem, n, suffix);
    std::env::temp_dir().join(name)
}

/// Stream one piped output line-by-line as `Line` events. Lines are
/// split on `\n` (a trailing `\r` is dropped); invalid UTF-8 is
/// converted lossily per line, never panicking.
fn spawn_reader<R>(
    reader: R,
    stream: OutStream,
    tx: mpsc::Sender<RunEvent>,
) -> thread::JoinHandle<()>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut br = BufReader::new(reader);
        loop {
            let mut buf: Vec<u8> = Vec::new();
            match br.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => {
                    // PTY masters return EIO (not Ok(0)) once the last
                    // slave side closes; whatever partial line was
                    // accumulated is still in `buf`. Emit it (same
                    // lossy discipline) before giving up, so a final
                    // unterminated line is not silently lost.
                    let had_partial = !buf.is_empty();
                    if buf.last() == Some(&b'\n') {
                        buf.pop();
                        if buf.last() == Some(&b'\r') {
                            buf.pop();
                        }
                    }
                    if had_partial {
                        let line = String::from_utf8_lossy(&buf).into_owned();
                        let _ = tx.send(RunEvent::Line(stream, line));
                    }
                    break;
                }
            }
            if buf.last() == Some(&b'\n') {
                buf.pop();
                if buf.last() == Some(&b'\r') {
                    buf.pop();
                }
            }
            let line = String::from_utf8_lossy(&buf).into_owned();
            // Keep draining (discarding) even if the receiver is gone,
            // so a chatty child cannot block on a full pipe.
            let _ = tx.send(RunEvent::Line(stream, line));
        }
    })
}

/// Take and drop the stdin handle from the shared slot (if present),
/// so the child sees EOF and later `write_stdin` calls Err. Called
/// by the manager thread only, after each step's wait outcome is
/// known and before any terminal event for that step — hence the
/// slot is already empty by the time `Finished`/`Failed` is sent.
fn clear_stdin_slot(stdin_slot: &Arc<Mutex<Option<StdinWriter>>>) {
    let taken = {
        let mut guard = match stdin_slot.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.take()
    };
    drop(taken);
}

fn clear_pty_master_slot(master_slot: &Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>) {
    let taken = {
        let mut guard = match master_slot.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.take()
    };
    drop(taken);
}

/// Run the plan's steps in order. Always sends exactly one terminal
/// event (`Finished` or `Failed`) before returning. Readers are
/// joined before any terminal event, so no `Line` follows it.
///
/// When `pty_size` is `Some` ([`start_pty`]), every step except the
/// final one runs piped exactly as in [`start`]; the final step runs
/// under a PTY (see module docs). `pty_master` receives that step's
/// master while it runs so [`RunHandle::resize_pty`] can reach it.
/// Shared state handed to [`execute_steps`] (bundled to keep its
/// argument list readable).
struct StepCtx<'a> {
    tx: &'a mpsc::Sender<RunEvent>,
    stop_requested: &'a AtomicBool,
    child_slot: &'a Arc<Mutex<Option<RunningChild>>>,
    stdin_slot: &'a Arc<Mutex<Option<StdinWriter>>>,
    pty_size: Option<PtySize>,
    pty_master_slot: &'a Arc<Mutex<Option<Box<dyn MasterPty + Send>>>>,
}

fn execute_steps(steps: &[RunStep], file_str: &str, exe_str: &str, ctx: &StepCtx<'_>) {
    let tx = ctx.tx;
    let stop_requested = ctx.stop_requested;
    let child_slot = ctx.child_slot;
    let stdin_slot = ctx.stdin_slot;
    let pty_size = ctx.pty_size;
    let pty_master_slot = ctx.pty_master_slot;
    let mut last_code: Option<i32> = None;

    for (step_idx, step) in steps.iter().enumerate() {
        let is_final_step = step_idx + 1 == steps.len();
        if stop_requested.load(Ordering::SeqCst) {
            let _ = tx.send(RunEvent::Finished(None));
            return;
        }
        let program = substitute(&step.program, file_str, exe_str);
        let args: Vec<String> = step
            .args
            .iter()
            .map(|a| substitute(a, file_str, exe_str))
            .collect();

        let resolved = match which(Path::new(&program)) {
            Some(p) => p,
            None => {
                let _ = tx.send(RunEvent::Failed(format!("tool not found: {program}")));
                return;
            }
        };

        // `StepStarted` is emitted only AFTER the stdin/master and
        // child slots are stored below (readers spawn right after
        // the emission), so a UI reacting to it can immediately
        // `write_stdin`/`resize_pty` instead of racing the spawn
        // window; no `Line` can precede it either, because output
        // readers start after the emission. A failed spawn
        // therefore yields `Failed` with no `StepStarted` (same as
        // the tool-not-found path above).
        if stop_requested.load(Ordering::SeqCst) {
            let _ = tx.send(RunEvent::Finished(None));
            return;
        }

        // PTY only for the final step (and only when the caller asked
        // for PTY mode via start_pty); all earlier steps — and every
        // step of a piped start() — take the unchanged piped path.
        let use_pty = is_final_step && pty_size.is_some();

        let mut running_child: RunningChild;
        let stdin_handle: Option<StdinWriter>;
        // Reader sources are collected here and spawned only after
        // the slot stores + `StepStarted` emission below, so no
        // output `Line` can overtake `StepStarted`.
        let mut reader_sources: Vec<(Box<dyn Read + Send>, OutStream)> = Vec::new();

        if use_pty {
            let size = pty_size.expect("use_pty checked pty_size.is_some()");
            let pty_system = native_pty_system();
            let pair = match pty_system.openpty(size) {
                Ok(p) => p,
                Err(e) => {
                    let _ = tx.send(RunEvent::Failed(format!(
                        "failed to create PTY for {program}: {e}"
                    )));
                    return;
                }
            };
            let portable_pty::PtyPair { master, slave } = pair;
            // Drop our slave end in the parent after spawn (below), so
            // the PTY reader sees EOF once every slave fd closes.
            // Caveat (accepted, same tradeoff as piped mode): a
            // grandchild that inherits the slave fd keeps EOF away and
            // the reader join below can block — we do not redesign
            // around that here.

            let mut pty_cmd = CommandBuilder::new(&resolved);
            pty_cmd.args(&args);
            pty_cmd.cwd(&step.cwd);
            pty_cmd.env("TERM", "xterm-256color");
            let pty_child = match slave.spawn_command(pty_cmd) {
                Ok(c) => c,
                Err(e) => {
                    let _ = tx.send(RunEvent::Failed(format!("failed to start {program}: {e}")));
                    return;
                }
            };
            drop(slave);
            running_child = RunningChild::Pty(pty_child);

            // Reader/writer from the master. take_writer may succeed
            // only once (portable-pty tracks that); we are the sole
            // taker. Store the master itself in its slot (own lock
            // block) for resize_pty before cloning reader/writer.
            let pty_reader = match master.try_clone_reader() {
                Ok(r) => r,
                Err(e) => {
                    kill_running_child(&mut running_child);
                    let _ = tx.send(RunEvent::Failed(format!(
                        "failed to read PTY for {program}: {e}"
                    )));
                    return;
                }
            };
            let pty_writer = match master.take_writer() {
                Ok(w) => w,
                Err(e) => {
                    kill_running_child(&mut running_child);
                    let _ = tx.send(RunEvent::Failed(format!(
                        "failed to open PTY writer for {program}: {e}"
                    )));
                    return;
                }
            };
            {
                let mut guard = match pty_master_slot.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                *guard = Some(master);
            }
            stdin_handle = Some(StdinWriter::Pty(pty_writer));
            // Merged stream: all PTY output is reported as Stdout;
            // the stdout/stderr distinction does not exist under a PTY.
            reader_sources.push((pty_reader, OutStream::Stdout));
        } else {
            let mut cmd = Command::new(&resolved);
            cmd.args(&args)
                .current_dir(&step.cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    let _ = tx.send(RunEvent::Failed(format!("failed to start {program}: {e}")));
                    return;
                }
            };
            let stdout_pipe = child.stdout.take();
            let stderr_pipe = child.stderr.take();
            let piped_stdin = child.stdin.take();
            running_child = RunningChild::Piped(child);
            stdin_handle = piped_stdin.map(StdinWriter::Pipe);
            if let Some(s) = stdout_pipe {
                reader_sources.push((Box::new(s), OutStream::Stdout));
            }
            if let Some(s) = stderr_pipe {
                reader_sources.push((Box::new(s), OutStream::Stderr));
            }
        }

        // Lock ordering: stdin-slot, child-slot and PTY-master locks
        // are never held simultaneously; store each in its own block.
        {
            let mut guard = match stdin_slot.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            *guard = stdin_handle;
        }
        {
            let mut guard = match child_slot.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            *guard = Some(running_child);
        }

        // Slots are stored: announce the step, then start the
        // output readers (see the `StepStarted` note above).
        let _ = tx.send(RunEvent::StepStarted(step.label.clone()));
        let mut reader_handles: Vec<thread::JoinHandle<()>> = Vec::new();
        for (source, stream) in reader_sources {
            reader_handles.push(spawn_reader(source, stream, tx.clone()));
        }

        // Poll try_wait so stop() can kill the child via the shared slot
        // (holding the mutex across wait() would block stop()). Both
        // child types expose try_wait (std Child directly; portable
        // Child trait for PTY children); the outcome is normalized to
        // (exit code, success) preserving piped semantics: signalled
        // => code None, success false.
        let wait_outcome: Result<(Option<i32>, bool), String> = loop {
            let mut finished_status: Option<(Option<i32>, bool)> = None;
            let mut failure: Option<String> = None;
            {
                let mut guard = match child_slot.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                match guard.as_mut() {
                    Some(child) => match child {
                        RunningChild::Piped(c) => {
                            if stop_requested.load(Ordering::SeqCst) {
                                let _ = c.kill();
                            }
                            match c.try_wait() {
                                Ok(Some(status)) => {
                                    finished_status = Some((status.code(), status.success()))
                                }
                                Ok(None) => {}
                                Err(e) => {
                                    let _ = c.kill();
                                    failure = Some(format!("failed waiting for {program}: {e}"));
                                }
                            }
                        }
                        RunningChild::Pty(c) => {
                            if stop_requested.load(Ordering::SeqCst) {
                                kill_pty_child(c.as_mut());
                            }
                            match c.try_wait() {
                                Ok(Some(status)) => {
                                    // portable ExitStatus: signalled
                                    // processes carry code 1 + signal
                                    // name; map them to (None, false)
                                    // like std ExitStatus::code().
                                    let normalized = if status.signal().is_some() {
                                        (None, false)
                                    } else {
                                        (Some(status.exit_code() as i32), status.success())
                                    };
                                    finished_status = Some(normalized);
                                }
                                Ok(None) => {}
                                Err(e) => {
                                    kill_pty_child(c.as_mut());
                                    failure = Some(format!("failed waiting for {program}: {e}"));
                                }
                            }
                        }
                    },
                    None => {
                        failure = Some(format!("internal error: child for {program} vanished"));
                    }
                }
                if finished_status.is_some() || failure.is_some() {
                    let _ = guard.take();
                }
            }
            if let Some(status) = finished_status {
                break Ok(status);
            }
            if let Some(msg) = failure {
                break Err(msg);
            }
            thread::sleep(std::time::Duration::from_millis(5));
        };

        // Child has exited (or failed waiting): clear the stdin slot
        // before joining readers / sending any terminal event, so a
        // post-Finished write_stdin deterministically Errs. stop()
        // never takes stdin — only kills via the child slot — so
        // there is no lock-ordering hazard here.
        clear_stdin_slot(stdin_slot);
        clear_pty_master_slot(pty_master_slot);

        for h in reader_handles {
            let _ = h.join();
        }
        {
            let mut guard = match child_slot.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            *guard = None;
        }

        match wait_outcome {
            Err(msg) => {
                let _ = tx.send(RunEvent::Failed(msg));
                return;
            }
            Ok((code, success)) => {
                if stop_requested.load(Ordering::SeqCst) {
                    let _ = tx.send(RunEvent::Finished(None));
                    return;
                }
                last_code = code;
                if success {
                    continue;
                }
                let _ = tx.send(RunEvent::Finished(code));
                return;
            }
        }
    }

    // Final stdin-slot take: already cleared per-step above, this is
    // a harmless no-op guard so no handle outlives execute_steps.
    clear_stdin_slot(stdin_slot);
    clear_pty_master_slot(pty_master_slot);
    if stop_requested.load(Ordering::SeqCst) {
        let _ = tx.send(RunEvent::Finished(None));
    } else {
        let _ = tx.send(RunEvent::Finished(last_code.or(Some(0))));
    }
}

/// Start executing `plan` for `file` on a manager thread, streaming
/// [`RunEvent`]s over the returned handle. `Err` only for setup
/// failures that prevent spawning the manager thread (including an
/// empty plan); per-step failures arrive as events.
pub fn start(plan: &RunPlan, file: &Path) -> Result<RunHandle, String> {
    start_internal(plan, file, None)
}

/// Like [`start`], but the FINAL step runs under a PTY sized
/// `cols`×`rows` (earlier/compile steps stay piped; a 1-step plan's
/// only step is the PTY step). PTY output merges stdout+stderr into
/// [`OutStream::Stdout`] lines; `TERM=xterm-256color` is set for the
/// PTY child. Use [`RunHandle::resize_pty`] to resize mid-run, and
/// note `stop()` on such a handle kills the child's whole process
/// group. See module docs for stdin/`close_stdin` semantics.
pub fn start_pty(plan: &RunPlan, file: &Path, cols: u16, rows: u16) -> Result<RunHandle, String> {
    start_internal(
        plan,
        file,
        Some(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        }),
    )
}

/// Shell program to spawn for the integrated terminal: the given
/// `$SHELL` value when it is `Some` and non-empty (a full path is
/// fine — the spawn path resolves it via [`which`], which accepts
/// paths with separators), otherwise `/bin/bash`.
pub fn shell_program_from(env_shell: Option<&str>) -> String {
    match env_shell {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => "/bin/bash".to_string(),
    }
}

/// Start an interactive shell in `cwd` under a PTY sized
/// `cols`×`rows`, returning a handle with the same semantics as
/// [`start_pty`]'s (line-oriented `write_stdin`, `close_stdin`
/// sends the VEOF byte, `resize_pty`, process-group `stop()`).
///
/// The shell is a synthetic single-step plan (program from
/// [`shell_program_from`] on `$SHELL`, no args) run through the
/// same PTY execution path as [`start_pty`]'s final step. No
/// `-l`/`-i` flag is passed: an interactive shell on a PTY
/// (stdin/stdout are TTYs) enters interactive mode by itself, and
/// a login shell's profile side effects are unwanted here.
///
/// `Err` only for the same setup failures as [`start_pty`]; a
/// missing shell program arrives as a `Failed` event.
pub fn start_shell_pty(cwd: &Path, cols: u16, rows: u16) -> Result<RunHandle, String> {
    let program = shell_program_from(std::env::var("SHELL").ok().as_deref());
    let plan = RunPlan {
        language: "Shell".to_string(),
        steps: vec![RunStep {
            label: program.clone(),
            program,
            args: Vec::new(),
            cwd: cwd.to_path_buf(),
        }],
        missing: Vec::new(),
    };
    // The plan has no `{file}`/`{exe}` placeholders, so the file
    // argument (only used for substitution/temp-exe naming) is not
    // consulted; pass the cwd.
    start_pty(&plan, cwd, cols, rows)
}

fn start_internal(
    plan: &RunPlan,
    file: &Path,
    pty_size: Option<PtySize>,
) -> Result<RunHandle, String> {
    let is_pty = pty_size.is_some();
    if plan.steps.is_empty() {
        return Err("nothing to run".to_string());
    }

    let exe_path: Option<PathBuf> = if plan
        .steps
        .iter()
        .any(|s| s.program.contains("{exe}") || s.args.iter().any(|a| a.contains("{exe}")))
    {
        Some(temp_exe_path(file))
    } else {
        None
    };
    let exe_str = exe_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let file_str = file.to_string_lossy().into_owned();
    let steps: Vec<RunStep> = plan.steps.clone();

    let (tx, rx) = mpsc::channel::<RunEvent>();
    let stop_requested = Arc::new(AtomicBool::new(false));
    let running = Arc::new(AtomicBool::new(true));
    let child_slot: Arc<Mutex<Option<RunningChild>>> = Arc::new(Mutex::new(None));
    let stdin_slot: Arc<Mutex<Option<StdinWriter>>> = Arc::new(Mutex::new(None));
    let pty_master_slot: Arc<Mutex<Option<Box<dyn MasterPty + Send>>>> = Arc::new(Mutex::new(None));

    let manager_stop = Arc::clone(&stop_requested);
    let manager_running = Arc::clone(&running);
    let manager_child = Arc::clone(&child_slot);
    let manager_stdin = Arc::clone(&stdin_slot);
    let manager_pty_master = Arc::clone(&pty_master_slot);
    let builder = thread::Builder::new().name("folder-runner".to_string());
    builder
        .spawn(move || {
            execute_steps(
                &steps,
                &file_str,
                &exe_str,
                &StepCtx {
                    tx: &tx,
                    stop_requested: &manager_stop,
                    child_slot: &manager_child,
                    stdin_slot: &manager_stdin,
                    pty_size,
                    pty_master_slot: &manager_pty_master,
                },
            );
            if let Some(exe) = &exe_path {
                let _ = std::fs::remove_file(exe);
            }
            manager_running.store(false, Ordering::SeqCst);
        })
        .map_err(|e| format!("failed to spawn runner thread: {e}"))?;

    Ok(RunHandle {
        rx,
        stop_requested,
        running,
        child: child_slot,
        stdin: stdin_slot,
        pty_master: pty_master_slot,
        is_pty,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering as AOrd};
    use std::time::{Duration, Instant};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, AOrd::SeqCst);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "folder-runner-test-{}-{}-{}-{}",
            label,
            std::process::id(),
            n,
            nanos
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn write_file(path: &Path, content: &str) {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).expect("parent dir");
        }
        let mut f = std::fs::File::create(path).expect("create file");
        f.write_all(content.as_bytes()).expect("write file");
    }

    fn collect_until_terminal(rx: &mpsc::Receiver<RunEvent>, timeout: Duration) -> Vec<RunEvent> {
        let deadline = Instant::now() + timeout;
        let mut events = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!(
                    "timed out after {:?} waiting for terminal event; collected: {:?}",
                    timeout, events
                );
            }
            match rx.recv_timeout(remaining) {
                Ok(ev) => {
                    let is_terminal = matches!(ev, RunEvent::Finished(_) | RunEvent::Failed(_));
                    events.push(ev);
                    if is_terminal {
                        return events;
                    }
                }
                Err(e) => panic!(
                    "recv failed ({}) waiting for terminal event; collected: {:?}",
                    e, events
                ),
            }
        }
    }

    fn wait_not_running(handle: &RunHandle) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.is_running() {
            if Instant::now() > deadline {
                panic!("is_running() stayed true after terminal event");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn python_available() -> bool {
        ["python3", "python"]
            .iter()
            .any(|c| which(Path::new(c)).is_some())
    }

    fn collect_events_until_terminal(
        rx: &mpsc::Receiver<RunEvent>,
        events: &mut Vec<RunEvent>,
        timeout: Duration,
    ) {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!(
                    "timed out after {:?} waiting for terminal event; collected: {:?}",
                    timeout, events
                );
            }
            match rx.recv_timeout(remaining) {
                Ok(ev) => {
                    let is_terminal = matches!(ev, RunEvent::Finished(_) | RunEvent::Failed(_));
                    events.push(ev);
                    if is_terminal {
                        return;
                    }
                }
                Err(e) => panic!(
                    "recv failed ({}) waiting for terminal event; collected: {:?}",
                    e, events
                ),
            }
        }
    }

    fn wait_for_event<F>(
        rx: &mpsc::Receiver<RunEvent>,
        events: &mut Vec<RunEvent>,
        timeout: Duration,
        what: &str,
        mut pred: F,
    ) where
        F: FnMut(&RunEvent) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(ev) = events.iter().rev().find(|e| pred(e)) {
                let _ = ev;
                return;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!(
                    "timed out after {:?} waiting for {}; collected: {:?}",
                    timeout, what, events
                );
            }
            match rx.recv_timeout(remaining) {
                Ok(ev) => {
                    let terminal = matches!(ev, RunEvent::Finished(_) | RunEvent::Failed(_));
                    let hit = pred(&ev);
                    events.push(ev);
                    if hit {
                        return;
                    }
                    if terminal {
                        panic!(
                            "terminal event while waiting for {}; collected: {:?}",
                            what, events
                        );
                    }
                }
                Err(e) => panic!(
                    "recv failed ({}) waiting for {}; collected: {:?}",
                    e, what, events
                ),
            }
        }
    }

    /// `StepStarted` is sent after the stdin slot is stored, but a
    /// test may write before consuming it; retry the first write on
    /// "not running" until it lands (bounded, never hangs).
    fn write_stdin_ready(handle: &RunHandle, line: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match handle.write_stdin(line) {
                Ok(()) => return,
                Err(e) if e.contains("not running") => {
                    if Instant::now() > deadline {
                        panic!("write_stdin({:?}) stayed not-running: {}", line, e);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("write_stdin({:?}) failed: {}", line, e),
            }
        }
    }

    /// Retry the first raw write on "not running" (spawn window),
    /// bounded like [`write_stdin_ready`].
    fn write_raw_ready(handle: &RunHandle, bytes: &[u8]) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match handle.write_raw(bytes) {
                Ok(()) => return,
                Err(e) if e.contains("not running") => {
                    if Instant::now() > deadline {
                        panic!("write_raw({:?}) stayed not-running: {}", bytes, e);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("write_raw({:?}) failed: {}", bytes, e),
            }
        }
    }

    fn stdout_lines(events: &[RunEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|e| match e {
                RunEvent::Line(OutStream::Stdout, s) => Some(s.as_str()),
                _ => None,
            })
            .collect()
    }
    fn stderr_lines(events: &[RunEvent]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|e| match e {
                RunEvent::Line(OutStream::Stderr, s) => Some(s.as_str()),
                _ => None,
            })
            .collect()
    }
    fn finished_code(events: &[RunEvent]) -> Option<Option<i32>> {
        events.iter().find_map(|e| match e {
            RunEvent::Finished(c) => Some(*c),
            _ => None,
        })
    }

    #[test]
    fn plan_python() {
        let dir = temp_dir("pyplan");
        let path = dir.join("script.py");
        let plan = plan_for(&path).expect("python plan");
        assert_eq!(plan.language, "Python");
        assert_eq!(plan.steps.len(), 1);
        assert!(
            plan.steps[0].program == "python3" || plan.steps[0].program == "python",
            "program={}",
            plan.steps[0].program
        );
        assert_eq!(plan.steps[0].args, vec!["{file}".to_string()]);
        assert_eq!(plan.steps[0].args.last().unwrap(), "{file}");
        assert_eq!(plan.steps[0].cwd, dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_rust_without_cargo() {
        let dir = temp_dir("rsplan");
        let path = dir.join("main.rs");
        let plan = plan_for(&path).expect("rust plan");
        assert_eq!(plan.language, "Rust");
        assert_eq!(plan.steps.len(), 2);
        assert_eq!(plan.steps[0].label, "rustc");
        assert_eq!(plan.steps[0].program, "rustc");
        assert_eq!(
            plan.steps[0].args,
            vec!["{file}".to_string(), "-o".to_string(), "{exe}".to_string()]
        );
        assert_eq!(plan.steps[1].label, "run");
        assert_eq!(plan.steps[1].program, "{exe}");
        assert!(plan.steps[1].args.is_empty());
        assert_eq!(plan.steps[0].cwd, dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_rust_with_cargo_toml_ancestor() {
        let dir = temp_dir("rscargo");
        write_file(
            &dir.join("Cargo.toml"),
            "[package]\nname=\"x\"\nversion=\"0.1.0\"\nedition=\"2021\"\n",
        );
        let path = dir.join("src").join("main.rs");
        let plan = plan_for(&path).expect("cargo plan");
        assert_eq!(plan.language, "Rust (cargo)");
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].program, "cargo");
        assert_eq!(
            plan.steps[0].args,
            vec!["run".to_string(), "--quiet".to_string()]
        );
        assert_eq!(plan.steps[0].cwd, dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_cpp() {
        let dir = temp_dir("cppplan");
        let path = dir.join("prog.cpp");
        let plan = plan_for(&path).expect("cpp plan");
        assert_eq!(plan.language, "C++");
        assert_eq!(plan.steps.len(), 2);
        assert!(
            ["c++", "g++", "clang++"].contains(&plan.steps[0].program.as_str()),
            "program={}",
            plan.steps[0].program
        );
        assert!(plan.steps[0].args.iter().any(|a| a == "-O2"));
        assert!(plan.steps[0].args.iter().any(|a| a == "-std=c++17"));
        assert!(plan.steps[0].args.iter().any(|a| a == "{file}"));
        assert!(plan.steps[0].args.iter().any(|a| a == "{exe}"));
        assert_eq!(plan.steps[1].program, "{exe}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_ts() {
        let dir = temp_dir("tsplan");
        let path = dir.join("app.ts");
        let plan = plan_for(&path).expect("ts plan");
        assert_eq!(plan.language, "TypeScript");
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].program, "tsx");
        assert_eq!(plan.steps[0].args, vec!["{file}".to_string()]);
        if which(Path::new("tsx")).is_none() {
            assert_eq!(plan.missing.len(), 1);
            assert_eq!(plan.missing[0].tool, "tsx");
            assert_eq!(plan.missing[0].install_command, "npm install -g tsx");
        } else {
            assert!(plan.missing.is_empty());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_unsupported_none() {
        for name in ["notes.md", "notes.txt", "archive.zip"] {
            assert!(
                plan_for(Path::new(name)).is_none(),
                "{} should be None",
                name
            );
        }
    }

    #[test]
    fn plan_case_insensitive() {
        let dir = temp_dir("caseplan");
        let py = plan_for(&dir.join("SCRIPT.PY")).expect("PY plan");
        assert_eq!(py.language, "Python");
        let rs = plan_for(&dir.join("MAIN.RS")).expect("RS plan");
        assert_eq!(rs.steps.len(), 2);
        assert_eq!(rs.steps[0].program, "rustc");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn which_bare_and_absolute() {
        assert!(which(Path::new("sh")).is_some(), "sh should be on PATH");
        assert!(which(Path::new("folder-nonexistent-tool-xyz")).is_none());
        let exe = std::env::current_exe().expect("current exe");
        assert_eq!(which(&exe), Some(exe.clone()));
        assert!(which(Path::new("/nonexistent/folder-no-such-tool")).is_none());
    }

    #[test]
    fn start_empty_steps_err() {
        let plan = RunPlan {
            language: "Python".into(),
            steps: vec![],
            missing: vec![],
        };
        match start(&plan, Path::new("x.py")) {
            Ok(_) => panic!("empty plan must Err"),
            Err(m) => assert!(m.contains("nothing"), "msg={}", m),
        }
    }

    #[test]
    fn exec_python_ok() {
        let dir = temp_dir("pyexec");
        let path = dir.join("hello.py");
        write_file(&path, "import sys\nprint('hello-stdout-1')\nprint('hello-stdout-2')\nsys.stdout.flush()\nsys.stderr.write('hello-stderr\\n')\nsys.stderr.flush()\n");
        let plan = plan_for(&path).expect("plan");
        let handle = start(&plan, &path).expect("start");
        assert!(handle.is_running());
        let events = collect_until_terminal(&handle.rx, Duration::from_secs(10));
        assert!(
            matches!(events.first(), Some(RunEvent::StepStarted(_))),
            "first={:?}",
            events.first()
        );
        assert_eq!(
            stdout_lines(&events),
            vec!["hello-stdout-1", "hello-stdout-2"]
        );
        assert_eq!(stderr_lines(&events), vec!["hello-stderr"]);
        assert_eq!(finished_code(&events), Some(Some(0)));
        wait_not_running(&handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exec_c_hello() {
        let compiler = ["cc", "gcc", "clang"]
            .into_iter()
            .find(|c| which(Path::new(c)).is_some());
        if compiler.is_none() {
            eprintln!("SKIP exec_c_hello: no cc/gcc/clang on this machine");
            return;
        }
        let dir = temp_dir("cexec");
        let path = dir.join("hello.c");
        write_file(
            &path,
            "#include <stdio.h>\nint main(void){ printf(\"hello-c\\n\"); return 0; }\n",
        );
        let plan = plan_for(&path).expect("c plan");
        let handle = start(&plan, &path).expect("start");
        let events = collect_until_terminal(&handle.rx, Duration::from_secs(10));
        assert_eq!(finished_code(&events), Some(Some(0)), "events={:?}", events);
        assert!(
            stdout_lines(&events).iter().any(|l| l.contains("hello-c")),
            "events={:?}",
            events
        );
        wait_not_running(&handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exec_rust_single_file() {
        if which(Path::new("rustc")).is_none() {
            eprintln!("SKIP exec_rust_single_file: rustc missing");
            return;
        }
        let dir = temp_dir("rsexec");
        let path = dir.join("hello.rs");
        write_file(&path, "fn main() { println!(\"hello-rust\"); }\n");
        let plan = plan_for(&path).expect("rust plan");
        assert_eq!(
            plan.steps.len(),
            2,
            "single-file rust expected (no Cargo ancestor in temp dir)"
        );
        let handle = start(&plan, &path).expect("start");
        let events = collect_until_terminal(&handle.rx, Duration::from_secs(15));
        assert_eq!(finished_code(&events), Some(Some(0)), "events={:?}", events);
        assert!(
            stdout_lines(&events)
                .iter()
                .any(|l| l.contains("hello-rust")),
            "events={:?}",
            events
        );
        wait_not_running(&handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exec_python_failure() {
        let dir = temp_dir("pyfail");
        let path = dir.join("boom.py");
        write_file(&path, "import sys\nprint('before-boom')\nsys.stdout.flush()\nraise RuntimeError('boom-fail')\n");
        let plan = plan_for(&path).expect("plan");
        let handle = start(&plan, &path).expect("start");
        let events = collect_until_terminal(&handle.rx, Duration::from_secs(10));
        match finished_code(&events) {
            Some(Some(c)) => assert_ne!(c, 0),
            other => panic!(
                "expected Finished(Some(nonzero)), got {:?} events={:?}",
                other, events
            ),
        }
        assert!(stdout_lines(&events).contains(&"before-boom"));
        assert!(
            stderr_lines(&events).join("\n").contains("boom-fail"),
            "stderr={:?}",
            events
        );
        wait_not_running(&handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exec_stop_kills_sleeping_python() {
        let dir = temp_dir("pystop");
        let path = dir.join("sleeper.py");
        write_file(
            &path,
            "import sys, time\nprint('ready', flush=True)\ntime.sleep(60)\nprint('never')\n",
        );
        let plan = plan_for(&path).expect("plan");
        let handle = start(&plan, &path).expect("start");
        // Wait until the child is actually running (ready line) or StepStarted.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_ready = false;
        while !saw_ready {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!("timed out waiting for sleeper ready line");
            }
            match handle.rx.recv_timeout(remaining) {
                Ok(RunEvent::Line(OutStream::Stdout, s)) if s == "ready" => saw_ready = true,
                Ok(RunEvent::StepStarted(_)) => {}
                Ok(other) => panic!("unexpected event before stop: {:?}", other),
                Err(e) => panic!("recv error waiting for ready: {}", e),
            }
        }
        assert!(handle.is_running());
        handle.stop();
        handle.stop(); // idempotent
        let events = collect_until_terminal(&handle.rx, Duration::from_secs(10));
        assert!(
            matches!(events.last(), Some(RunEvent::Finished(_))),
            "events={:?}",
            events
        );
        // Documented stop semantics: Finished(None).
        assert_eq!(finished_code(&events), Some(None), "events={:?}", events);
        wait_not_running(&handle);
        handle.stop(); // safe after finish
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stdin_interactive_echo() {
        if !python_available() {
            eprintln!("SKIP stdin_interactive_echo: no python3/python");
            return;
        }
        let dir = temp_dir("stdin-echo");
        let path = dir.join("echo.py");
        write_file(
            &path,
            "x = input(\"name? \")\nprint(\"hello \" + x.upper(), flush=True)\ny = input(\"again? \")\nprint(\"got:\" + y, flush=True)\n",
        );
        let plan = plan_for(&path).expect("plan");
        assert!(plan.missing.is_empty(), "missing={:?}", plan.missing);
        let handle = start(&plan, &path).expect("start");
        let mut events: Vec<RunEvent> = Vec::new();
        wait_for_event(
            &handle.rx,
            &mut events,
            Duration::from_secs(10),
            "StepStarted",
            |e| matches!(e, RunEvent::StepStarted(_)),
        );
        // Pipe buffers input, so writing after StepStarted is safe even
        // if the prompt line has not been flushed/delivered yet.
        write_stdin_ready(&handle, "bob");
        wait_for_event(
            &handle.rx,
            &mut events,
            Duration::from_secs(10),
            "hello BOB line",
            |e| matches!(e, RunEvent::Line(OutStream::Stdout, s) if s.contains("hello BOB")),
        );
        write_stdin_ready(&handle, "second");
        wait_for_event(
            &handle.rx,
            &mut events,
            Duration::from_secs(10),
            "got:second line",
            |e| matches!(e, RunEvent::Line(OutStream::Stdout, s) if s.contains("got:second")),
        );
        collect_events_until_terminal(&handle.rx, &mut events, Duration::from_secs(10));
        assert_eq!(finished_code(&events), Some(Some(0)), "events={:?}", events);
        wait_not_running(&handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stdin_read_all_then_close() {
        if !python_available() {
            eprintln!("SKIP stdin_read_all_then_close: no python3/python");
            return;
        }
        let dir = temp_dir("stdin-readall");
        let path = dir.join("readall.py");
        write_file(
            &path,
            "import sys\nfor line in sys.stdin:\n    print(\"L:\" + line.rstrip(), flush=True)\nprint(\"done\", flush=True)\n",
        );
        let plan = plan_for(&path).expect("plan");
        assert!(plan.missing.is_empty(), "missing={:?}", plan.missing);
        let handle = start(&plan, &path).expect("start");
        let mut events: Vec<RunEvent> = Vec::new();
        wait_for_event(
            &handle.rx,
            &mut events,
            Duration::from_secs(10),
            "StepStarted",
            |e| matches!(e, RunEvent::StepStarted(_)),
        );
        write_stdin_ready(&handle, "one");
        handle.write_stdin("two").expect("write two");
        handle.write_stdin("three").expect("write three");
        handle.close_stdin();
        // After close, further writes must Err (no panic).
        let after_close = handle.write_stdin("late");
        assert!(
            after_close.is_err(),
            "write after close_stdin must Err, got {:?}",
            after_close
        );
        collect_events_until_terminal(&handle.rx, &mut events, Duration::from_secs(10));
        let lines = stdout_lines(&events);
        for expected in ["L:one", "L:two", "L:three", "done"] {
            assert!(
                lines.contains(&expected),
                "missing {:?} in stdout {:?} events={:?}",
                expected,
                lines,
                events
            );
        }
        assert_eq!(finished_code(&events), Some(Some(0)), "events={:?}", events);
        wait_not_running(&handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stdin_write_after_finish_err() {
        if !python_available() {
            eprintln!("SKIP stdin_write_after_finish_err: no python3/python");
            return;
        }
        let dir = temp_dir("stdin-after-finish");
        let path = dir.join("fast.py");
        write_file(&path, "print('quick', flush=True)\n");
        let plan = plan_for(&path).expect("plan");
        assert!(plan.missing.is_empty(), "missing={:?}", plan.missing);
        let handle = start(&plan, &path).expect("start");
        let events = collect_until_terminal(&handle.rx, Duration::from_secs(10));
        assert_eq!(finished_code(&events), Some(Some(0)), "events={:?}", events);
        wait_not_running(&handle);
        let err = handle
            .write_stdin("late")
            .expect_err("write after finish must Err");
        assert!(
            err.contains("not running"),
            "err should say not running, got {:?}",
            err
        );
        // close_stdin after finish is a harmless no-op.
        handle.close_stdin();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stdin_stop_with_open_stdin() {
        if !python_available() {
            eprintln!("SKIP stdin_stop_with_open_stdin: no python3/python");
            return;
        }
        let dir = temp_dir("stdin-stop");
        let path = dir.join("sleeper.py");
        write_file(
            &path,
            "import sys, time\nprint('ready', flush=True)\ntime.sleep(60)\nprint('never', flush=True)\n",
        );
        let plan = plan_for(&path).expect("plan");
        assert!(plan.missing.is_empty(), "missing={:?}", plan.missing);
        let handle = start(&plan, &path).expect("start");
        let mut events: Vec<RunEvent> = Vec::new();
        wait_for_event(
            &handle.rx,
            &mut events,
            Duration::from_secs(10),
            "ready line",
            |e| matches!(e, RunEvent::Line(OutStream::Stdout, s) if s == "ready"),
        );
        handle.write_stdin("x").expect("write while sleeping");
        handle.stop();
        collect_events_until_terminal(&handle.rx, &mut events, Duration::from_secs(10));
        assert_eq!(finished_code(&events), Some(None), "events={:?}", events);
        wait_not_running(&handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pty_isatty_true_and_piped_false() {
        if !python_available() {
            eprintln!("SKIP pty_isatty_true_and_piped_false: no python3/python");
            return;
        }
        let dir = temp_dir("pty-isatty");
        let path = dir.join("isatty.py");
        write_file(
            &path,
            "import sys\nprint(sys.stdin.isatty() and sys.stdout.isatty(), flush=True)\n",
        );
        let plan = plan_for(&path).expect("plan");

        // Contrast pin: piped mode is not a tty.
        let piped = start(&plan, &path).expect("piped start");
        let piped_events = collect_until_terminal(&piped.rx, Duration::from_secs(10));
        assert!(
            stdout_lines(&piped_events)
                .iter()
                .any(|l| l.contains("False")),
            "piped events={:?}",
            piped_events
        );
        assert_eq!(
            finished_code(&piped_events),
            Some(Some(0)),
            "events={:?}",
            piped_events
        );
        wait_not_running(&piped);

        let handle = start_pty(&plan, &path, 80, 24).expect("pty start");
        let events = collect_until_terminal(&handle.rx, Duration::from_secs(10));
        assert!(
            stdout_lines(&events).iter().any(|l| l.contains("True")),
            "pty events={:?}",
            events
        );
        assert_eq!(finished_code(&events), Some(Some(0)), "events={:?}", events);
        wait_not_running(&handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pty_interactive_echo_input() {
        if !python_available() {
            eprintln!("SKIP pty_interactive_echo_input: no python3/python");
            return;
        }
        let dir = temp_dir("pty-echo");
        let path = dir.join("echo.py");
        write_file(
            &path,
            "x = input(\"name? \")\nprint(\"hello \" + x.upper(), flush=True)\n",
        );
        let plan = plan_for(&path).expect("plan");
        assert!(plan.missing.is_empty(), "missing={:?}", plan.missing);
        let handle = start_pty(&plan, &path, 80, 24).expect("pty start");
        let mut events: Vec<RunEvent> = Vec::new();
        wait_for_event(
            &handle.rx,
            &mut events,
            Duration::from_secs(10),
            "StepStarted",
            |e| matches!(e, RunEvent::StepStarted(_)),
        );
        write_stdin_ready(&handle, "bob");
        wait_for_event(
            &handle.rx,
            &mut events,
            Duration::from_secs(10),
            "hello BOB line",
            |e| matches!(e, RunEvent::Line(OutStream::Stdout, s) if s.contains("hello BOB")),
        );
        collect_events_until_terminal(&handle.rx, &mut events, Duration::from_secs(10));
        assert_eq!(finished_code(&events), Some(Some(0)), "events={:?}", events);
        wait_not_running(&handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pty_stop_kills_grandchild_process_group() {
        if !python_available() {
            eprintln!("SKIP pty_stop_kills_grandchild: no python3/python");
            return;
        }
        let dir = temp_dir("pty-grandchild");
        let path = dir.join("parent.py");
        write_file(
            &path,
            "import pathlib, subprocess, time\n\
             grand = subprocess.Popen([\"sleep\", \"30\"])\n\
             pathlib.Path(__file__).with_suffix(\".pid\").write_text(str(grand.pid))\n\
             print(\"ready\", flush=True)\n\
             time.sleep(30)\n",
        );
        let plan = plan_for(&path).expect("plan");
        let handle = start_pty(&plan, &path, 80, 24).expect("pty start");
        let pidfile = path.with_extension("pid");
        let deadline = Instant::now() + Duration::from_secs(10);
        let grandchild_pid: u32 = loop {
            if let Ok(text) = std::fs::read_to_string(&pidfile) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    if pid != 0 {
                        break pid;
                    }
                }
            }
            if Instant::now() > deadline {
                handle.stop();
                panic!("timed out waiting for grandchild pid file {:?}", pidfile);
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        // Alive before stop (Linux /proc).
        #[cfg(target_os = "linux")]
        assert!(
            Path::new(&format!("/proc/{}", grandchild_pid)).exists(),
            "grandchild {} should be alive before stop",
            grandchild_pid
        );
        handle.stop();
        let rest = collect_until_terminal(&handle.rx, Duration::from_secs(10));
        assert!(
            matches!(rest.last(), Some(RunEvent::Finished(_))),
            "events={:?}",
            rest
        );
        wait_not_running(&handle);
        // Poll up to ~3s for the grandchild to disappear.
        #[cfg(target_os = "linux")]
        {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut gone = false;
            while Instant::now() <= deadline {
                let proc_path = format!("/proc/{}", grandchild_pid);
                gone = !Path::new(&proc_path).exists();
                if gone {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if !gone {
                let _ = Command::new("kill")
                    .args(["-9", &grandchild_pid.to_string()])
                    .output();
                panic!(
                    "grandchild {} still alive after PTY process-group stop",
                    grandchild_pid
                );
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = Command::new("kill")
                .args(["-9", &grandchild_pid.to_string()])
                .output();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resize_pty_ok_on_pty_err_on_piped() {
        if !python_available() {
            eprintln!("SKIP resize_pty_ok_on_pty_err_on_piped: no python3/python");
            return;
        }
        let dir = temp_dir("pty-resize");
        let path = dir.join("sleeper.py");
        write_file(
            &path,
            "import time\nprint('ready', flush=True)\ntime.sleep(60)\n",
        );
        let plan = plan_for(&path).expect("plan");

        // Piped handle: resize must Err.
        let piped = start(&plan, &path).expect("piped start");
        let mut piped_events: Vec<RunEvent> = Vec::new();
        wait_for_event(
            &piped.rx,
            &mut piped_events,
            Duration::from_secs(10),
            "ready line",
            |e| matches!(e, RunEvent::Line(OutStream::Stdout, s) if s == "ready"),
        );
        assert!(
            piped.resize_pty(120, 40).is_err(),
            "resize_pty on piped handle must Err"
        );
        piped.stop();
        collect_events_until_terminal(&piped.rx, &mut piped_events, Duration::from_secs(10));
        wait_not_running(&piped);

        // PTY handle: resize must Ok while running.
        let handle = start_pty(&plan, &path, 80, 24).expect("pty start");
        let mut events: Vec<RunEvent> = Vec::new();
        wait_for_event(
            &handle.rx,
            &mut events,
            Duration::from_secs(10),
            "ready line",
            |e| matches!(e, RunEvent::Line(OutStream::Stdout, s) if s == "ready"),
        );
        handle
            .resize_pty(120, 40)
            .expect("resize_pty on PTY handle must Ok");
        handle.stop();
        collect_events_until_terminal(&handle.rx, &mut events, Duration::from_secs(10));
        wait_not_running(&handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pty_close_stdin_sends_eof_cooked_mode() {
        if !python_available() {
            eprintln!("SKIP pty_close_stdin_sends_eof: no python3/python");
            return;
        }
        let dir = temp_dir("pty-close-stdin");
        let path = dir.join("readall.py");
        write_file(
            &path,
            "import sys\nfor line in sys.stdin:\n    print(\"L:\" + line.rstrip(), flush=True)\nprint(\"done\", flush=True)\n",
        );
        let plan = plan_for(&path).expect("plan");
        assert!(plan.missing.is_empty(), "missing={:?}", plan.missing);
        let handle = start_pty(&plan, &path, 80, 24).expect("pty start");
        let mut events: Vec<RunEvent> = Vec::new();
        wait_for_event(
            &handle.rx,
            &mut events,
            Duration::from_secs(10),
            "StepStarted",
            |e| matches!(e, RunEvent::StepStarted(_)),
        );
        write_stdin_ready(&handle, "one");
        handle.write_stdin("two").expect("write two");
        // Cooked-mode VEOF (Ctrl-D): gives the reader EOF after lines.
        handle.close_stdin();
        let after_close = handle.write_stdin("late");
        assert!(
            after_close.is_err(),
            "write after close_stdin on PTY must Err, got {:?}",
            after_close
        );
        collect_events_until_terminal(&handle.rx, &mut events, Duration::from_secs(10));
        // PTY echoes typed input ("one"/"two" lines appear too); assert
        // only on the script's prefixed output lines.
        let lines = stdout_lines(&events);
        for expected in ["L:one", "L:two", "done"] {
            assert!(
                lines.contains(&expected),
                "missing {:?} in stdout {:?} events={:?}",
                expected,
                lines,
                events
            );
        }
        assert_eq!(finished_code(&events), Some(Some(0)), "events={:?}", events);
        wait_not_running(&handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_program_from_cases() {
        assert_eq!(shell_program_from(Some("/usr/bin/fish")), "/usr/bin/fish");
        assert_eq!(shell_program_from(Some("zsh")), "zsh");
        assert_eq!(shell_program_from(Some("")), "/bin/bash");
        assert_eq!(shell_program_from(None), "/bin/bash");
    }

    #[test]
    fn shell_pty_echo_and_exit() {
        // Guard: skip (not fail) when the shell `$SHELL` names is
        // not installed on this machine.
        let program = shell_program_from(std::env::var("SHELL").ok().as_deref());
        if which(Path::new(&program)).is_none() {
            eprintln!("SKIP shell_pty_echo_and_exit: shell {program} not found");
            return;
        }
        let dir = temp_dir("shell-pty");
        let handle = start_shell_pty(&dir, 80, 24).expect("shell pty start");
        let mut events: Vec<RunEvent> = Vec::new();
        wait_for_event(
            &handle.rx,
            &mut events,
            Duration::from_secs(10),
            "StepStarted",
            |e| matches!(e, RunEvent::StepStarted(_)),
        );
        write_stdin_ready(&handle, "echo hello-shell");
        wait_for_event(
            &handle.rx,
            &mut events,
            Duration::from_secs(10),
            "hello-shell output",
            |e| matches!(e, RunEvent::Line(_, s) if s.contains("hello-shell")),
        );
        write_stdin_ready(&handle, "exit");
        collect_events_until_terminal(&handle.rx, &mut events, Duration::from_secs(10));
        assert!(
            finished_code(&events).is_some(),
            "no Finished in {:?}",
            events
        );
        wait_not_running(&handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pty_raw_keystrokes_echo_hex() {
        if !python_available() {
            eprintln!("SKIP pty_raw_keystrokes_echo_hex: no python3/python");
            return;
        }
        // Skip-guard: tty module is stdlib on Linux; if it somehow is
        // missing, the script exits with a noraw line and we skip.
        let dir = temp_dir("pty-raw");
        let path = dir.join("raw_echo.py");
        write_file(
            &path,
            r#"import sys
try:
    import tty
    tty.setraw(sys.stdin.fileno())
except Exception as e:
    print("noraw:" + str(e), flush=True)
    sys.exit(2)
print("ready-raw", flush=True)
while True:
    b = sys.stdin.buffer.read(1)
    if not b:
        break
    sys.stdout.write("byte:" + b.hex() + "\n")
    sys.stdout.flush()
    if b == b"\x04":
        break
"#,
        );
        let plan = plan_for(&path).expect("plan");
        assert!(plan.missing.is_empty(), "missing={:?}", plan.missing);
        let handle = start_pty(&plan, &path, 80, 24).expect("pty start");
        let mut events: Vec<RunEvent> = Vec::new();
        wait_for_event(
            &handle.rx,
            &mut events,
            Duration::from_secs(5),
            "ready-raw or noraw line",
            |e| {
                matches!(e, RunEvent::Line(OutStream::Stdout, s)
                    if s.contains("ready-raw") || s.contains("noraw:"))
            },
        );
        if stdout_lines(&events).iter().any(|l| l.contains("noraw:")) {
            handle.stop();
            collect_events_until_terminal(&handle.rx, &mut events, Duration::from_secs(5));
            eprintln!("SKIP pty_raw_keystrokes_echo_hex: tty.setraw unavailable");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        // Empty slice on a running PTY handle: documented Ok no-op.
        handle
            .write_raw(b"")
            .expect("empty write_raw on running PTY must be Ok no-op");
        let cases: Vec<(&[u8], Vec<&str>)> = vec![
            (b"a", vec!["byte:61"]),
            (b"\x7f", vec!["byte:7f"]),
            (b"\x1b[A", vec!["byte:1b", "byte:5b", "byte:41"]),
        ];
        for (bytes, expected) in cases {
            handle
                .write_raw(bytes)
                .unwrap_or_else(|e| panic!("write_raw({bytes:?}) failed: {e}"));
            for want in expected {
                wait_for_event(
                    &handle.rx,
                    &mut events,
                    Duration::from_secs(5),
                    "raw byte echo",
                    |e| matches!(e, RunEvent::Line(OutStream::Stdout, s) if s.contains(want)),
                );
            }
        }
        // Raw 0x04 is just a byte in raw mode; the script exits on it.
        handle.write_raw(b"\x04").expect("write raw EOF byte");
        collect_events_until_terminal(&handle.rx, &mut events, Duration::from_secs(5));
        assert_eq!(finished_code(&events), Some(Some(0)), "events={:?}", events);
        wait_not_running(&handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn piped_raw_no_implicit_newline() {
        if !python_available() {
            eprintln!("SKIP piped_raw_no_implicit_newline: no python3/python");
            return;
        }
        let dir = temp_dir("piped-raw");
        let path = dir.join("line_echo.py");
        write_file(
            &path,
            "import sys\nprint('ready', flush=True)\nfor line in sys.stdin:\n    print('got:' + line.rstrip('\\n'), flush=True)\nprint('done', flush=True)\n",
        );
        let plan = plan_for(&path).expect("plan");
        assert!(plan.missing.is_empty(), "missing={:?}", plan.missing);
        let handle = start(&plan, &path).expect("start");
        let mut events: Vec<RunEvent> = Vec::new();
        wait_for_event(
            &handle.rx,
            &mut events,
            Duration::from_secs(5),
            "ready line",
            |e| matches!(e, RunEvent::Line(OutStream::Stdout, s) if s == "ready"),
        );
        write_raw_ready(&handle, b"abc");
        // No implicit newline: the line-reading script must not emit
        // anything until the newline arrives.
        match handle.rx.recv_timeout(Duration::from_millis(400)) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            other => panic!(
                "expected no output before newline, got {:?} (events so far {:?})",
                other, events
            ),
        }
        handle.write_raw(b"\n").expect("write_raw newline");
        wait_for_event(
            &handle.rx,
            &mut events,
            Duration::from_secs(5),
            "got:abc line",
            |e| matches!(e, RunEvent::Line(OutStream::Stdout, s) if s == "got:abc"),
        );
        handle.close_stdin();
        let after_close = handle.write_raw(b"x");
        assert!(
            after_close.is_err(),
            "write_raw after close_stdin must Err, got {:?}",
            after_close
        );
        collect_events_until_terminal(&handle.rx, &mut events, Duration::from_secs(5));
        let lines = stdout_lines(&events);
        assert!(
            lines.contains(&"done"),
            "lines={:?} events={:?}",
            lines,
            events
        );
        assert_eq!(finished_code(&events), Some(Some(0)), "events={:?}", events);
        wait_not_running(&handle);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_raw_after_finish_err_and_empty_running_pty_ok() {
        if !python_available() {
            eprintln!("SKIP write_raw_after_finish_err...: no python3/python");
            return;
        }
        let dir = temp_dir("raw-after-finish");
        let path = dir.join("sleeper.py");
        write_file(
            &path,
            "import time\nprint('ready', flush=True)\ntime.sleep(60)\n",
        );
        let plan = plan_for(&path).expect("plan");
        assert!(plan.missing.is_empty(), "missing={:?}", plan.missing);
        let handle = start_pty(&plan, &path, 80, 24).expect("pty start");
        let mut events: Vec<RunEvent> = Vec::new();
        wait_for_event(
            &handle.rx,
            &mut events,
            Duration::from_secs(5),
            "ready line",
            |e| matches!(e, RunEvent::Line(OutStream::Stdout, s) if s == "ready"),
        );
        // Documented choice: empty slice on a RUNNING handle is Ok no-op.
        handle
            .write_raw(b"")
            .expect("empty write_raw on running PTY must be Ok");
        handle.stop();
        collect_events_until_terminal(&handle.rx, &mut events, Duration::from_secs(5));
        wait_not_running(&handle);
        let err = handle
            .write_raw(b"x")
            .expect_err("write_raw after finish must Err");
        assert!(
            err.contains("not running"),
            "err should say not running, got {:?}",
            err
        );
        // Slot-first precedence (documented): empty after finish also Err.
        let empty_err = handle
            .write_raw(b"")
            .expect_err("empty write_raw after finish must Err (slot-first)");
        assert!(empty_err.contains("not running"), "err={:?}", empty_err);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
