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
//! `/dev/tty`) are unsupported.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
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

pub struct RunHandle {
    pub rx: mpsc::Receiver<RunEvent>,
    stop_requested: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
}

impl RunHandle {
    /// Request stop: set the stop flag and kill the current child, if
    /// any. The manager thread then sends `Finished(None)` (documented
    /// choice: a stopped run has no exit code). Safe to call multiple
    /// times or after the run has finished.
    pub fn stop(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
        let mut guard = match self.child.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(child) = guard.as_mut() {
            let _ = child.kill();
        }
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

    /// Close the child's stdin (the child sees EOF). Takes the
    /// [`ChildStdin`] handle out of the shared slot and drops it;
    /// subsequent [`Self::write_stdin`] calls return
    /// `Err("program is not running")`. Harmless no-op when no stdin
    /// slot is present (e.g. after the run already finished). The
    /// manager thread also clears the slot at the end of each step,
    /// so this never races a double-take into a panic.
    pub fn close_stdin(&self) {
        let taken = {
            let mut guard = match self.stdin.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.take()
        };
        drop(taken);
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
                Err(_) => break,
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
fn clear_stdin_slot(stdin_slot: &Arc<Mutex<Option<ChildStdin>>>) {
    let taken = {
        let mut guard = match stdin_slot.lock() {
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
fn execute_steps(
    steps: &[RunStep],
    file_str: &str,
    exe_str: &str,
    tx: &mpsc::Sender<RunEvent>,
    stop_requested: &AtomicBool,
    child_slot: &Arc<Mutex<Option<Child>>>,
    stdin_slot: &Arc<Mutex<Option<ChildStdin>>>,
) {
    let mut last_code: Option<i32> = None;

    for step in steps {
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

        let _ = tx.send(RunEvent::StepStarted(step.label.clone()));

        if stop_requested.load(Ordering::SeqCst) {
            let _ = tx.send(RunEvent::Finished(None));
            return;
        }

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
        let stdin_handle = child.stdin.take();
        // Lock ordering: stdin-slot and child-slot locks are never
        // held simultaneously; store each in its own block.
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
            *guard = Some(child);
        }

        let out_handle = stdout_pipe.map(|s| spawn_reader(s, OutStream::Stdout, tx.clone()));
        let err_handle = stderr_pipe.map(|s| spawn_reader(s, OutStream::Stderr, tx.clone()));

        // Poll try_wait so stop() can kill the child via the shared slot
        // (holding the mutex across wait() would block stop()).
        let wait_outcome: Result<ExitStatus, String> = loop {
            let mut finished_status: Option<ExitStatus> = None;
            let mut failure: Option<String> = None;
            {
                let mut guard = match child_slot.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                match guard.as_mut() {
                    Some(child) => {
                        if stop_requested.load(Ordering::SeqCst) {
                            let _ = child.kill();
                        }
                        match child.try_wait() {
                            Ok(Some(status)) => finished_status = Some(status),
                            Ok(None) => {}
                            Err(e) => {
                                let _ = child.kill();
                                failure = Some(format!("failed waiting for {program}: {e}"));
                            }
                        }
                        if finished_status.is_some() || failure.is_some() {
                            let _ = guard.take();
                        }
                    }
                    None => {
                        failure = Some(format!("internal error: child for {program} vanished"));
                    }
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

        if let Some(h) = out_handle {
            let _ = h.join();
        }
        if let Some(h) = err_handle {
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
            Ok(status) => {
                if stop_requested.load(Ordering::SeqCst) {
                    let _ = tx.send(RunEvent::Finished(None));
                    return;
                }
                let code = status.code();
                last_code = code;
                if status.success() {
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
    let child_slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
    let stdin_slot: Arc<Mutex<Option<ChildStdin>>> = Arc::new(Mutex::new(None));

    let manager_stop = Arc::clone(&stop_requested);
    let manager_running = Arc::clone(&running);
    let manager_child = Arc::clone(&child_slot);
    let manager_stdin = Arc::clone(&stdin_slot);
    let builder = thread::Builder::new().name("folder-runner".to_string());
    builder
        .spawn(move || {
            execute_steps(
                &steps,
                &file_str,
                &exe_str,
                &tx,
                &manager_stop,
                &manager_child,
                &manager_stdin,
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

    /// `StepStarted` is sent just before spawn, so the stdin slot is
    /// populated a moment later; retry the first write on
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
}
