use crate::app::{bookmarks, Navigator};
use crate::archive::{archive_kind, compress_to_zip, extract_all_to};
use crate::csv_model::{load_csv, save_csv, CsvDocument};
use crate::docx::{load_docx, save_docx, DocxAlignment, DocxDocument, DocxParagraph};
use crate::fs_ops::{
    copy_entry, create_dir, create_empty_file, delete_permanent, empty_trash, filter_entries,
    find_collisions, format_size, list_entries, list_trash, move_entry, rename_entry,
    restore_trash_entry, sort_entries, trash_entry, Entry, SortKey, TrashEntry,
};
use crate::git::{
    commit_staged, detect_repo, diff_for_file, load_ignore_matcher, push_current, recent_commits,
    stage_file, staged_count, status_entries, unstage_file, upstream_status, GitEntry,
    IgnoreMatcher, RepoInfo,
};
use crate::reader::{
    classify, load_image_rgba, load_text, pdf_page_count, render_pdf_page_png, ReaderKind,
    TextPreview,
};
use crate::runner::{OutStream, RunEvent, RunHandle, RunPlan};
use crate::search::{
    build_index, index_cache_path, index_is_stale, search_indexed_filtered, start_search_filtered,
    HitFilter, SearchBatch, SearchHit, MAX_RESULTS,
};
use crate::xlsx::{load_xlsx, save_xlsx, XlsxAlign, XlsxCell, XlsxDocument, XlsxSheet};
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// ASCII art for the empty-folder state (Candidate A "Folder tab" from
/// `.superpowers/sdd/2026-12-12-folder/research-ascii.md`, verbatim).
/// Rendered only when the listing is empty (see `show_empty_state_art`).
const EMPTY_STATE_ART: &str = r"  +------------+
  |  folder    +-----------------+
  |                              |
  |         ( empty )            |
  |                              |
  +------------------------------+";

/// While a global scan runs, poll/repaint at most ~20 fps: a delayed
/// repaint keeps results streaming without the UI loop saturating a
/// core (and starving the scan thread / making Stop laggy), while
/// input events still repaint immediately so Stop stays responsive.
const SEARCH_REPAINT_INTERVAL: Duration = Duration::from_millis(50);

/// Filename-index cache freshness window for global search: a cache
/// younger than this is served from the index; older (or missing)
/// falls back to a live walk plus a background rebuild.
const INDEX_CACHE_MAX_AGE_SECS: u64 = 7 * 24 * 3600;

/// Cap on effective markdown blockquote/list nesting in the builder:
/// deeper levels flatten into the capped container (content still
/// renders), so renderer recursion and `"│ ".repeat(depth)` stay
/// bounded (~2× this in the worst alternating quote/list case)
/// instead of overflowing on crafted deeply-nested input.
const MAX_MD_NESTING: usize = 32;

/// How many global-result rows are built per frame. Hits themselves
/// stay capped at `MAX_RESULTS` in the core; only rendering is
/// bounded (rows wrap to variable heights, so uniform-height
/// `show_rows` virtualisation would clip/mis-scroll long paths).
const MAX_RENDERED_SEARCH_ROWS: usize = 500;

/// Above this buffer size the editable text reader skips syntect
/// highlighting entirely (plain monospace layout job): re-highlighting
/// a whole large buffer on every keystroke is the main edit-lag cost.
const HIGHLIGHT_MAX_BYTES: usize = 256 * 1024;

/// Text VIEW mode wraps the whole buffer as one label up to this
/// many lines (egui's layout cache keeps it cheap); larger files
/// keep the virtualized clipped rows plus a hint to use Edit.
const TEXT_VIEW_WRAP_MAX_LINES: usize = 2_000;

/// DOCX edit mode renders at most this many paragraph editors; the
/// rest stay in the model untouched (and are preserved verbatim by
/// the core save), so a huge document does not build thousands of
/// widgets per frame.
const DOCX_EDIT_MAX_PARAGRAPHS: usize = 1_000;

/// Longest side (px) a PDF page texture is downscaled to before upload.
const PDF_MAX_DIMENSION: u32 = 2200;
/// Pages kept in the PDF texture cache (current/displayed never evicted).
const PDF_CACHE_MAX_PAGES: usize = 6;
/// Longest side (px) an opened image is downscaled to before upload.
const IMAGE_MAX_DIMENSION: u32 = 2048;
/// Longest side (px) a grid-view image thumbnail is downscaled to.
const THUMB_MAX_DIMENSION: u32 = 256;
/// Thumbnails kept in the app-level grid cache (oldest evicted first;
/// all are expendable and re-requestable).
const THUMB_CACHE_MAX: usize = 200;
/// Folder-watcher debounce: at most one auto-refresh per interval.
const WATCH_DEBOUNCE: Duration = Duration::from_millis(300);

/// Cap on stored run-output lines in the Reader's output panel; past
/// the cap the oldest lines are dropped (see `push_output_line`).
const RUN_OUTPUT_MAX_LINES: usize = 5_000;
/// Trailing lines actually rendered per frame in the output panel
/// (storage cap above unchanged); a chatty program must not make
/// the panel lay out thousands of labels every frame.
const RUN_OUTPUT_DISPLAY_MAX_LINES: usize = 300;
/// Height (px) reserved below the editor for the run output panel
/// (header + note + the scrolling line area itself).
const RUN_OUTPUT_PANEL_HEIGHT: f32 = 232.0;

/// Maximum simultaneously open Reader tabs (U-D1). Opening a new
/// path at the cap shows an error and preserves existing sessions;
/// activating an already-open path still works at the cap.
const MAX_SESSIONS: usize = 20;

/// What sort of run-panel line this is. Program stdout/stderr keep
/// their stream colors; `Marker` is a dim step label (`[rustc]`
/// etc.); `InputEcho` is a blue-gray `> …` copy of a line the user
/// sent to stdin (never confusable with program stdout) and
/// `InputError` a dim-red `[stdin] …` submit failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunLineKind {
    Marker,
    Stdout,
    Stderr,
    InputEcho,
    InputError,
}

impl From<OutStream> for RunLineKind {
    fn from(stream: OutStream) -> Self {
        match stream {
            OutStream::Stdout => RunLineKind::Stdout,
            OutStream::Stderr => RunLineKind::Stderr,
        }
    }
}

/// Display color for a run-panel line kind (see [`RunLineKind`]).
fn run_line_color(kind: RunLineKind) -> egui::Color32 {
    match kind {
        RunLineKind::Marker => egui::Color32::GRAY,
        RunLineKind::Stdout => egui::Color32::LIGHT_GRAY,
        RunLineKind::Stderr => egui::Color32::from_rgb(255, 120, 120),
        RunLineKind::InputEcho => egui::Color32::from_rgb(120, 170, 220),
        RunLineKind::InputError => egui::Color32::from_rgb(210, 90, 90),
    }
}

/// One stored output line: `(kind, text)`.
type RunOutputLine = (RunLineKind, String);

/// App-level run state for the Reader's Run panel. `handle` is `None`
/// only for a synthetic failed-start state (so a `runner::start` error
/// has somewhere red to render); a real run always has one.
pub(crate) struct RunUiState {
    handle: Option<RunHandle>,
    lines: Vec<RunOutputLine>,
    running: bool,
    status: Option<String>,
    /// `true` when `status` came from a `Failed` event / start error
    /// (rendered red in the panel header).
    failed: bool,
    /// Set by polling when new lines landed, so the panel sticks to
    /// the bottom for that frame even if the run just finished.
    output_changed: bool,
    /// Unsent stdin draft shown in the run panel's input row.
    input_draft: String,
    /// `true` once stdin was closed (EOF button or a terminal
    /// event): the input row and EOF button stay disabled for the
    /// rest of this run; a new run starts a fresh state with
    /// `false`.
    stdin_closed: bool,
    /// Whether this run was started under a PTY (merged
    /// stdout+stderr); shown as a dim note in the panel header.
    run_used_pty: bool,
    /// Directory compile errors are resolved against (the plan's
    /// first step cwd, else the file's parent).
    run_cwd: PathBuf,
    /// Last PTY size (cols, rows) sent at start / via `resize_pty`;
    /// bucket-compared against the measured panel size each frame.
    pty_size: (u16, u16),
}

/// App-level state for the integrated shell terminal panel. The
/// streaming/polling/stdin machinery is reused wholesale from the
/// run panel (`run`); this wrapper only adds shell identity —
/// where it was spawned and what to title it — plus the last PTY
/// size sent. Dropping/stopping the state ends the shell session.
pub(crate) struct ShellUiState {
    run: RunUiState,
    /// Directory the shell was spawned in (its PTY cwd; label).
    cwd_label: PathBuf,
    /// Shell program basename (e.g. `zsh`), shown in the header.
    program_label: String,
    /// Last PTY size (cols, rows) sent to the shell.
    pty_size: (u16, u16),
}

/// Which terminal panel raw keystrokes are captured for (U-G3
/// capture mode). Set by clicking inside that panel's output area
/// during render (see `forward_terminal_capture` for the
/// frame-order rules); cleared by a pointer press outside the
/// panel's stored output rect, the header capture chip, or the
/// target's run/shell ending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalTarget {
    Run,
    Shell,
}

/// Stable egui id of the Text reader's multiline editor, so a
/// clickable compile-error line can place the cursor via
/// `TextEditState` after the editor has been drawn that frame
/// (the state is picked up on the next frame). There is only ever
/// one reader editor, so a fixed id is safe.
const READER_EDITOR_ID: &str = "reader-text-editor";

/// Stable egui id of the toolbar path field, so gaining focus (or
/// Ctrl+L) can select all of its text via `TextEditState` (see
/// `select_all_text_edit`). There is only ever one path field, so a
/// fixed id is safe.
const PATH_EDITOR_ID: &str = "path-text-editor";

/// Loads JetBrains Mono from a system font path and points both the
/// proportional and monospace families at it, so the whole UI (including
/// future dialogs and the Reader) renders in JetBrains Mono. Falls back to
/// egui's bundled monospace for both families when no file is found.
/// Called once from `main.rs` during app creation.
pub fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let mut family: Vec<String> = Vec::new();
    for (name, weight) in [
        ("jetbrains_mono_regular", "Regular"),
        ("jetbrains_mono_bold", "Bold"),
    ] {
        if let Some(bytes) = load_font_file(&font_candidates(weight)) {
            fonts.font_data.insert(
                name.to_string(),
                std::sync::Arc::new(egui::FontData::from_owned(bytes)),
            );
            family.push(name.to_string());
        }
    }
    if family.is_empty() {
        let bundled = fonts
            .families
            .get(&egui::FontFamily::Monospace)
            .cloned()
            .unwrap_or_default();
        fonts
            .families
            .insert(egui::FontFamily::Proportional, bundled);
    } else {
        // JetBrains Mono first; egui's bundled defaults stay after it as
        // fallback for glyphs JetBrains Mono lacks.
        let defaults = egui::FontDefinitions::default();
        let mut proportional = family.clone();
        if let Some(bundled) = defaults.families.get(&egui::FontFamily::Proportional) {
            for name in bundled {
                if !proportional.contains(name) {
                    proportional.push(name.clone());
                }
            }
        }
        let mut monospace = family;
        if let Some(bundled) = defaults.families.get(&egui::FontFamily::Monospace) {
            for name in bundled {
                if !monospace.contains(name) {
                    monospace.push(name.clone());
                }
            }
        }
        fonts
            .families
            .insert(egui::FontFamily::Proportional, proportional);
        fonts
            .families
            .insert(egui::FontFamily::Monospace, monospace);
    }
    ctx.set_fonts(fonts);
}

fn load_font_file(candidates: &[PathBuf]) -> Option<Vec<u8>> {
    candidates.iter().find_map(|path| std::fs::read(path).ok())
}

fn font_candidates(weight: &str) -> Vec<PathBuf> {
    let file_names = [
        format!("JetBrainsMono-{weight}.ttf"),
        format!("JetBrainsMonoNerdFont-{weight}.ttf"),
        format!("JetBrainsMonoNLNerdFont-{weight}.ttf"),
        format!("JetBrainsMonoNerdFontMono-{weight}.ttf"),
    ];
    let dirs = [
        PathBuf::from("/usr/share/fonts/TTF"),
        PathBuf::from("/usr/share/fonts/truetype"),
        home_dir().join(".local/share/fonts"),
    ];
    let mut candidates = Vec::new();
    for dir in &dirs {
        for file_name in &file_names {
            candidates.push(dir.join(file_name));
        }
    }
    candidates
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    List,
    Grid,
}

/// On-disk user preferences (`~/.config/folder/config.json`), written
/// best-effort whenever they change (see `sync_persisted_config`).
/// Enum-like fields are strings matching the Rust variant names and
/// are parsed tolerantly: an unknown value falls back to that field's
/// default instead of failing the whole load. Window geometry and
/// egui state are deliberately NOT persisted here (out of scope).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PersistedConfig {
    pub view_mode: String,
    pub sort_key: String,
    pub sort_ascending: bool,
    pub show_hidden: bool,
    pub current_path: Option<String>,
    pub respect_gitignore: bool,
    pub use_pty: bool,
}

impl Default for PersistedConfig {
    /// Mirrors `FileManagerApp::default()` exactly.
    fn default() -> Self {
        Self {
            view_mode: "List".to_string(),
            sort_key: "Name".to_string(),
            sort_ascending: true,
            show_hidden: false,
            current_path: None,
            respect_gitignore: false,
            use_pty: true,
        }
    }
}

fn view_mode_from_str(value: &str) -> ViewMode {
    if value.eq_ignore_ascii_case("Grid") {
        ViewMode::Grid
    } else {
        ViewMode::List
    }
}

fn sort_key_from_str(value: &str) -> SortKey {
    if value.eq_ignore_ascii_case("Size") {
        SortKey::Size
    } else if value.eq_ignore_ascii_case("Modified") {
        SortKey::Modified
    } else {
        SortKey::Name
    }
}

fn view_mode_to_str(mode: ViewMode) -> &'static str {
    match mode {
        ViewMode::List => "List",
        ViewMode::Grid => "Grid",
    }
}

fn sort_key_to_str(key: SortKey) -> &'static str {
    match key {
        SortKey::Name => "Name",
        SortKey::Size => "Size",
        SortKey::Modified => "Modified",
    }
}

/// Pure config-path resolution: `config_base/folder/config.json` when
/// a config base is known, else `$HOME/.config/folder/config.json`,
/// else a temp-dir fallback. Empty bases count as missing. Factorable
/// without env mutation so tests can pass explicit bases.
fn config_path_from(config_base: Option<PathBuf>, home: Option<PathBuf>) -> PathBuf {
    if let Some(base) = config_base.filter(|p| !p.as_os_str().is_empty()) {
        base.join("folder").join("config.json")
    } else if let Some(home) = home.filter(|p| !p.as_os_str().is_empty()) {
        home.join(".config").join("folder").join("config.json")
    } else {
        std::env::temp_dir().join("folder-config.json")
    }
}

fn config_file_path() -> PathBuf {
    let config_base = directories::BaseDirs::new().map(|dirs| dirs.config_dir().to_path_buf());
    let home = directories::UserDirs::new()
        .map(|dirs| dirs.home_dir().to_path_buf())
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from));
    config_path_from(config_base, home)
}

/// Loads persisted preferences field-by-field: a missing/unreadable
/// file, corrupt JSON, a non-object document, or a field of the wrong
/// type each yield that field's default rather than failing the load.
fn load_config(path: &Path) -> PersistedConfig {
    let Ok(text) = std::fs::read_to_string(path) else {
        return PersistedConfig::default();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return PersistedConfig::default();
    };
    let Some(object) = value.as_object() else {
        return PersistedConfig::default();
    };
    let mut cfg = PersistedConfig::default();
    if let Some(s) = object.get("view_mode").and_then(|v| v.as_str()) {
        // Normalize through the enum (unknown/case variants -> the
        // default variant's canonical string) so load alone returns
        // per-field defaults and the startup snapshot matches the
        // live config exactly (no heal write on unchanged startup).
        cfg.view_mode = view_mode_to_str(view_mode_from_str(s)).to_string();
    }
    if let Some(s) = object.get("sort_key").and_then(|v| v.as_str()) {
        cfg.sort_key = sort_key_to_str(sort_key_from_str(s)).to_string();
    }
    if let Some(b) = object.get("sort_ascending").and_then(|v| v.as_bool()) {
        cfg.sort_ascending = b;
    }
    if let Some(b) = object.get("show_hidden").and_then(|v| v.as_bool()) {
        cfg.show_hidden = b;
    }
    if let Some(s) = object.get("current_path").and_then(|v| v.as_str()) {
        cfg.current_path = Some(s.to_string());
    }
    if let Some(b) = object.get("respect_gitignore").and_then(|v| v.as_bool()) {
        cfg.respect_gitignore = b;
    }
    if let Some(b) = object.get("use_pty").and_then(|v| v.as_bool()) {
        cfg.use_pty = b;
    }
    cfg
}

/// Writes preferences atomically (parent dirs created, pretty JSON,
/// temp file + rename via `save_text_file`). Returns the error for
/// testability; the app caller discards it (best-effort persistence).
fn save_config(path: &Path, cfg: &PersistedConfig) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|err| format!("{}: {err}", parent.display()))?;
    let text = serde_json::to_string_pretty(cfg).map_err(|err| err.to_string())?;
    save_text_file(path, &text)
}

/// Which tab the Git panel shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitTab {
    Changes,
    Log,
}

/// Display color for a Git status char: `M` amber, `A` green, `D` red,
/// `R` blue/purple, anything else (incl. `?` untracked) gray.
fn git_status_color(status: char) -> egui::Color32 {
    match status {
        'M' => egui::Color32::from_rgb(217, 164, 65),
        'A' => egui::Color32::from_rgb(110, 200, 110),
        'D' => egui::Color32::from_rgb(230, 100, 100),
        'R' => egui::Color32::from_rgb(130, 160, 255),
        _ => egui::Color32::from_rgb(160, 160, 160),
    }
}

/// Whether the Commit button should be enabled: at least one staged
/// path and a non-whitespace message. Pure gate for the button; the
/// `git` core re-validates both conditions before running `git commit`.
fn commit_enabled(staged: usize, message: &str) -> bool {
    staged > 0 && !message.trim().is_empty()
}

/// Short English label for a known upstream status (`(ahead, behind)`),
/// matching the panel's English label mix ("Changes"/"Log",
/// "No changes.", "N staged"); only notices/errors are Indonesian.
/// `None` (no upstream configured/resolvable) → "no upstream".
/// Pure, unit-tested; the unknown/`Err` state never reaches here —
/// the panel renders `? upstream` for it (see `git_upstream`).
fn upstream_label(status: Option<(usize, usize)>) -> String {
    match status {
        None => "no upstream".to_string(),
        Some((0, 0)) => "up to date".to_string(),
        Some((ahead, 0)) => format!("ahead {ahead}"),
        Some((0, behind)) => format!("behind {behind}"),
        Some((ahead, behind)) => format!("ahead {ahead}, behind {behind}"),
    }
}

/// Whether the Push button should be enabled: only when a known
/// upstream exists and there is at least one commit to send. With
/// `ahead == 0` a push would be a no-op (up to date) or rejected
/// non-fast-forward (behind-only), so it stays disabled rather than
/// surfacing a pointless git error; the core still re-validates the
/// upstream before running `git push` as defense in depth.
fn push_enabled(status: Option<(usize, usize)>) -> bool {
    matches!(status, Some((ahead, _)) if ahead > 0)
}

/// Toolbar flex widths `(crumbs, path, search)` for a given REMAINING
/// row width (window width minus the fixed controls and gaps — see
/// `toolbar_fixed_width`). Mins are (80, 140, 110), caps (400, 360, 240).
/// When `remaining` cannot cover the sum of the mins (330), the mins
/// are returned verbatim and the row intentionally overflows into its
/// horizontal scroll area. Otherwise the mins are granted first and
/// the surplus up to the caps sum (1000) is distributed in the
/// historical 24:18:13 ratio, items that reach their cap dropping
/// out so the rest absorbs the leftover; the three widths then sum
/// to `min(remaining, 1000)` (up to float rounding). Pure, unit-tested.
fn flex_widths(remaining: f32) -> (f32, f32, f32) {
    const MINS: [f32; 3] = [80.0, 140.0, 110.0];
    const HEADROOM: [f32; 3] = [320.0, 220.0, 130.0]; // caps (400, 360, 240) minus mins
    const WEIGHTS: [f32; 3] = [0.24, 0.18, 0.13];
    let min_sum: f32 = MINS.iter().sum();
    if !remaining.is_finite() || remaining <= min_sum {
        return (MINS[0], MINS[1], MINS[2]);
    }
    let extra = remaining.min(min_sum + HEADROOM.iter().sum::<f32>()) - min_sum;
    let mut alloc = [0.0_f32; 3];
    let mut active = [true; 3];
    let mut left = extra;
    loop {
        let weight_sum: f32 = WEIGHTS
            .iter()
            .zip(active.iter())
            .filter(|(_, on)| **on)
            .map(|(weight, _)| weight)
            .sum();
        if weight_sum <= 0.0 || left <= f32::EPSILON {
            break;
        }
        let mut clamped_any = false;
        let snapshot = left;
        for i in 0..3 {
            if active[i] {
                let share = snapshot * WEIGHTS[i] / weight_sum;
                if alloc[i] + share >= HEADROOM[i] {
                    left -= HEADROOM[i] - alloc[i];
                    alloc[i] = HEADROOM[i];
                    active[i] = false;
                    clamped_any = true;
                }
            }
        }
        if !clamped_any {
            for i in 0..3 {
                if active[i] {
                    alloc[i] += snapshot * WEIGHTS[i] / weight_sum;
                }
            }
            break;
        }
    }
    // Absorb sub-epsilon float residue into the first flex so the sum
    // tracks the target; at the caps this is exactly zero.
    let residue = extra - alloc.iter().sum::<f32>();
    if residue.abs() > 0.0 && residue.abs() < 1.0 {
        alloc[0] += residue;
    }
    (MINS[0] + alloc[0], MINS[1] + alloc[1], MINS[2] + alloc[2])
}

/// Measured width of the toolbar's fixed (non-flex) controls plus the
/// inter-item gaps between EVERY row item (fixed + the three flex
/// fields), from current text layout: button/selectable-label widths
/// are text width + both-side `button_padding`, checkbox widths are
/// icon + icon spacing + text, gaps are `item_spacing.x` between
/// consecutive items. Conditional controls follow the same gates as
/// the row itself (`Git` only in a repo, `Search` only in global
/// mode, `Stop` only while scanning).
fn toolbar_fixed_width(ui: &egui::Ui, repo: bool, global: bool, scanning: bool) -> f32 {
    let font_id = ui
        .style()
        .text_styles
        .get(&egui::TextStyle::Body)
        .cloned()
        .unwrap_or_else(|| egui::FontId::proportional(14.0));
    let spacing = ui.spacing().clone();
    let text_w = |text: &str| {
        ui.fonts_mut(|fonts| {
            fonts
                .layout_no_wrap(
                    text.to_string(),
                    font_id.clone(),
                    egui::Color32::TRANSPARENT,
                )
                .rect
                .width()
        })
    };
    let mut buttons: Vec<&str> = vec![
        "Back",
        "Forward",
        "Up",
        "Refresh",
        "Terminal",
        "New Folder",
        "New File",
        "List",
        "Grid",
    ];
    if repo {
        buttons.push("Git");
    }
    if global {
        buttons.push("Search");
    }
    if scanning {
        buttons.push("Stop");
    }
    let checkbox_w = spacing.icon_width + spacing.icon_spacing;
    let mut fixed: f32 = buttons
        .iter()
        .map(|label| text_w(label) + 2.0 * spacing.button_padding.x)
        .sum();
    for label in ["Global", "Respect .gitignore", "Hidden"] {
        fixed += checkbox_w + text_w(label);
    }
    let item_count = buttons.len() + 3 + 3; // + checkboxes + flex fields
    if item_count > 1 {
        fixed += (item_count - 1) as f32 * spacing.item_spacing.x;
    }
    fixed
}

/// Height (px) of `text` laid out in the Body font wrapped at
/// `wrap_width` — the measurement behind the grid card heights, so a
/// card's allocated rect (reserved before its content paints, for
/// the selection wash) matches the content height.
fn text_block_height(ui: &egui::Ui, text: &str, wrap_width: f32) -> f32 {
    let font_id = ui
        .style()
        .text_styles
        .get(&egui::TextStyle::Body)
        .cloned()
        .unwrap_or_else(|| egui::FontId::proportional(14.0));
    let mut job = egui::text::LayoutJob::default();
    job.append(
        text,
        0.0,
        egui::TextFormat {
            font_id,
            ..Default::default()
        },
    );
    job.wrap.max_width = wrap_width;
    ui.fonts_mut(|fonts| fonts.layout_job(job)).rect.height()
}

/// Diff line color by first char: `+` green-ish, `-` red-ish, else dim.
/// `+++`/`---` file headers stay dim so only content lines are colored.
fn git_diff_line_color(line: &str) -> egui::Color32 {
    if line.starts_with('+') && !line.starts_with("+++") {
        egui::Color32::from_rgb(110, 200, 110)
    } else if line.starts_with('-') && !line.starts_with("---") {
        egui::Color32::from_rgb(230, 100, 100)
    } else {
        egui::Color32::from_gray(160)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CreateKind {
    Folder,
    File,
}

#[derive(Debug, Clone)]
enum NamePromptMode {
    NewFolder {
        dest_dir: PathBuf,
    },
    NewFile {
        dest_dir: PathBuf,
    },
    Rename {
        from: PathBuf,
    },
    /// Compress `sources` to `dest_dir/<name>.zip` (name from the prompt).
    Compress {
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
    },
}

/// Operation awaiting input/confirmation in a dialog. `ConfirmOverwrite`
/// is the paste flow (sources keep their names in `dest_dir`);
/// `ConfirmOverwriteNamed` carries the explicit destination (and create
/// kind) that the paste shape cannot express for rename/create.
#[derive(Debug, Clone)]
enum PendingOp {
    NamePrompt {
        mode: NamePromptMode,
        text: String,
    },
    ConfirmOverwrite {
        sources: Vec<PathBuf>,
        cut: bool,
        dest_dir: PathBuf,
        collisions: Vec<PathBuf>,
        /// `true` for the internal-clipboard paste flow (a cut clears
        /// the clipboard on success); `false` for Copy-to/Move-to
        /// dialogs, which are direct actions and never consume it.
        consume_clipboard: bool,
    },
    /// Permanently delete these trash entries (payload + info).
    ConfirmTrashDelete {
        entries: Vec<TrashEntry>,
    },
    /// Empty the whole trash (entries counted at render time).
    ConfirmEmptyTrash,
    /// Copy/Move-to destination picker; `text` is the path field.
    CopyMoveTo {
        sources: Vec<PathBuf>,
        cut: bool,
        text: String,
    },
    ConfirmOverwriteNamed {
        from: Option<PathBuf>,
        to: PathBuf,
        create_kind: Option<CreateKind>,
    },
    ConfirmPermanentDelete {
        targets: Vec<PathBuf>,
    },
    Properties {
        entry: Entry,
    },
    PropertiesMulti {
        entries: Vec<Entry>,
    },
}

/// Highlight cache for the editable reader: the syntect `LayoutJob`
/// template for one exact buffer contents + font, so the TextEdit
/// layouter (called every frame) does not re-run syntect on unchanged
/// text. Keyed by a hash of the buffer text.
pub(crate) struct HighlightCache {
    hash: u64,
    font_id: egui::FontId,
    job: egui::text::LayoutJob,
}

/// One message from the PDF worker: a finished page render (RGBA
/// bytes + dimensions AFTER downscale to `PDF_MAX_DIMENSION`, or
/// the render/decode error text), or a `Dropped` notice for a
/// queued request the latest-wins collapse superseded before
/// rendering. Every enqueued request eventually produces exactly
/// one of the two, so UI in-flight/pending bookkeeping always
/// converges (no leaked "Rendering…" entries).
pub(crate) enum PdfResult {
    Rendered {
        path: PathBuf,
        page: u32,
        tag: u64,
        result: Result<(Vec<u8>, u32, u32), String>,
    },
    Dropped {
        path: PathBuf,
        page: u32,
        tag: u64,
    },
}

impl PdfResult {
    fn path(&self) -> &Path {
        match self {
            PdfResult::Rendered { path, .. } | PdfResult::Dropped { path, .. } => path,
        }
    }

    fn page(&self) -> u32 {
        match self {
            PdfResult::Rendered { page, .. } | PdfResult::Dropped { page, .. } => *page,
        }
    }
}

/// One render job for the single PDF worker thread. `tag` is a
/// monotonically increasing app-level counter: queued requests for
/// the same path collapse to the highest tag (latest page wins).
pub(crate) struct PdfRequest {
    path: PathBuf,
    page: u32,
    dpi: u32,
    tag: u64,
}

/// Collapse drained requests to the latest per path (highest tag).
/// Returns `(survivors, dropped)`, both ordered by tag; every input
/// request lands in exactly one of the two. The worker sends a
/// `Dropped` notice for each dropped request (before rendering the
/// survivors) so the UI can clear its in-flight/pending marks.
/// Pure reduction, unit-tested.
fn collapse_requests(requests: Vec<PdfRequest>) -> (Vec<PdfRequest>, Vec<PdfRequest>) {
    let mut latest: HashMap<PathBuf, PdfRequest> = HashMap::new();
    let mut dropped: Vec<PdfRequest> = Vec::new();
    for req in requests {
        match latest.get(&req.path) {
            Some(existing) if existing.tag > req.tag => dropped.push(req),
            _ => {
                if let Some(superseded) = latest.insert(req.path.clone(), req) {
                    dropped.push(superseded);
                }
            }
        }
    }
    let mut survivors: Vec<PdfRequest> = latest.into_values().collect();
    survivors.sort_by_key(|req| req.tag);
    dropped.sort_by_key(|req| req.tag);
    (survivors, dropped)
}

/// The single app-level PDF worker: a BOUNDED request queue
/// (`sync_channel` cap 8, `try_send` on the UI side — a full queue
/// means "not enqueued", never silently lost: in-flight marking
/// happens only after a successful enqueue, and the poll-arm ensure
/// retries next frame), a results channel, and the set of
/// `(path, page)` pairs enqueued but not yet drained by the UI.
/// Only the app state owns the sender, so dropping the app
/// disconnects the worker thread after its current render.
struct PdfWorker {
    tx: mpsc::SyncSender<PdfRequest>,
    rx: mpsc::Receiver<PdfResult>,
    in_flight: HashSet<(PathBuf, u32)>,
}

/// Worker thread loop: block on the first request, drain everything
/// already queued non-blockingly, collapse to latest-per-path, send
/// a `Dropped` notice for every superseded request, then render
/// each survivor. Requests arriving mid-render wait in the bounded
/// queue and collapse on the next drain. A panicking render is
/// reported as the usual `Err` result (catch_unwind), so the UI's
/// pending bookkeeping always completes.
fn pdf_worker_loop(rx: mpsc::Receiver<PdfRequest>, tx: mpsc::Sender<PdfResult>) {
    while let Ok(first) = rx.recv() {
        let mut drained = vec![first];
        while let Ok(more) = rx.try_recv() {
            drained.push(more);
        }
        let (survivors, dropped) = collapse_requests(drained);
        for req in dropped {
            if tx
                .send(PdfResult::Dropped {
                    path: req.path,
                    page: req.page,
                    tag: req.tag,
                })
                .is_err()
            {
                return;
            }
        }
        for req in survivors {
            let path = req.path.clone();
            let page = req.page;
            let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                render_pdf_thumb(&path, page, req.dpi)
            })) {
                Ok(result) => result,
                Err(_) => Err("halamannya gagal ditampilkan (render error)".to_string()),
            };
            if tx
                .send(PdfResult::Rendered {
                    path,
                    page,
                    tag: req.tag,
                    result,
                })
                .is_err()
            {
                return;
            }
        }
    }
}

/// Image worker result: downscaled RGBA, its dims, and the original
/// dims (aspect source for fit/zoom while the texture is smaller).
pub(crate) type ImageResult = Result<(Vec<u8>, u32, u32, u32, u32), String>;

/// One grid-thumbnail worker result: RGBA ≤[`THUMB_MAX_DIMENSION`]px on
/// the longest side, or the decode error text.
pub(crate) struct ThumbResult {
    path: PathBuf,
    result: Result<(Vec<u8>, u32, u32), String>,
}

/// The one app-level thumbnail worker (mirrors `PdfWorker`'s ownership
/// shape): a FIFO request queue and a results channel. Lazily created
/// on first request; the app state holds the ONLY request sender, so
/// the worker thread exits when the app is dropped. Requests are
/// independent paths (no latest-wins collapse like PDF pages).
struct ThumbWorker {
    tx: mpsc::Sender<PathBuf>,
    rx: mpsc::Receiver<ThumbResult>,
}

/// Worker loop: block on the next path, decode+downscale it (single
/// thread — in-flight decodes are bounded to 1 + queue, never one
/// thread per file), report back. Exits when the request sender is
/// dropped. A panicking decode is reported as the usual `Err` result
/// so the UI's pending bookkeeping always completes.
fn thumb_worker_loop(rx: mpsc::Receiver<PathBuf>, tx: mpsc::Sender<ThumbResult>) {
    while let Ok(path) = rx.recv() {
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            load_thumbnail_rgba(&path)
        })) {
            Ok(result) => result,
            Err(_) => Err("gambarnya gagal dimuat (decode error)".to_string()),
        };
        if tx.send(ThumbResult { path, result }).is_err() {
            return;
        }
    }
}

/// One finished archive extraction (worker → UI). `archive_path` is
/// the session key the result routes by (set on the session whose
/// path matches, dropped silently if that tab was closed meanwhile);
/// `dest` is the extracted file path on success. `open_after` is the
/// double-click flow (open the copy); otherwise the Extract… flow
/// (refresh the current folder listing).
pub(crate) struct ExtractDone {
    archive_path: PathBuf,
    dest: PathBuf,
    entry_name: String,
    result: Result<(), String>,
    open_after: bool,
}

/// Whether `path` names a markdown file (`.md` / `.markdown`,
/// case-insensitive): decides the Text state's Preview toggle.
fn is_markdown_path(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref(),
        Some("md" | "markdown")
    )
}

/// State of the built-in Reader window. `Error` carries the display-time
/// (relaxed Indonesian) message for a file that could not be opened, so
/// binary-text / corrupt-PDF / missing-poppler failures are shown inside
/// the Reader window instead of closing it.
pub enum ReaderState {
    Text {
        path: PathBuf,
        preview: TextPreview,
        /// Editable copy of `preview.text`; toggling back to view mode
        /// keeps it (never discarded silently), so a dirty buffer
        /// survives view/edit switches until save or confirmed discard.
        buffer: String,
        /// Last known on-disk contents (`preview.text` at open, updated
        /// on successful save). Dirty iff `buffer != original`.
        original: String,
        editing: bool,
        save_error: Option<String>,
        /// Set when a close was attempted with unsaved changes; shows
        /// the Save & Close / Discard / Batal confirmation.
        confirm_close: bool,
        highlight_cache: Arc<Mutex<Option<HighlightCache>>>,
        /// Byte ranges `(start, end)` of each line in the view-mode
        /// text (`preview.text` at open; recomputed from `buffer`
        /// when toggling back to view after edits). View mode renders
        /// only visible rows from these slices instead of laying out
        /// the whole buffer as one label.
        line_ranges: Vec<(usize, usize)>,
        /// `runner::plan_for` for this file, computed ONCE from the
        /// absolutized path when the reader opened (toolchain installs
        /// during the session are out of scope). `None` = the file's
        /// extension has no runner, so no Run button is shown.
        run_plan: Option<RunPlan>,
        /// Whether the path has a markdown extension (`.md` /
        /// `.markdown`), decided at open (and on rename retarget):
        /// only then does the toolbar offer the Preview view mode.
        is_markdown: bool,
        /// View mode only: render the buffer as formatted markdown
        /// instead of the virtualized line view. Never set while
        /// editing; toggling it never touches the buffer/dirty state.
        preview_md: bool,
        /// Memoized markdown preview: key (buffer text + parent
        /// directory) `md_blocks` was built from (`None` = never
        /// built) and the parsed blocks. Rebuilt once when the shown
        /// preview's key differs; typing in edit mode never touches them.
        md_cache_hash: Option<u64>,
        md_blocks: Vec<MdBlock>,
        /// Highlighted code-block jobs for this preview, keyed by a
        /// hash of (lang, truncated text, font); evict-oldest past
        /// 64 entries (`md_code_job_order` tracks insertion order).
        md_code_jobs: HashMap<u64, Arc<egui::text::LayoutJob>>,
        md_code_job_order: VecDeque<u64>,
        /// Find & Replace bar (edit mode only, never for truncated
        /// previews — find/replace are edit operations). Per-tab
        /// state, so each file keeps its own find session across
        /// tab switches. Matches are NOT stored: they are recomputed
        /// every frame while the bar is open (memmem over ≤2 MiB),
        /// and `find_current` is clamped into range after edits.
        find_bar_open: bool,
        find_query: String,
        replace_text: String,
        find_case: bool,
        /// Index into the current `find_all_matches` result.
        find_current: Option<usize>,
        /// Set when the bar is opened (toolbar button or
        /// Ctrl+Shift+F); consumed (and cleared) when the find
        /// field is next drawn, which then requests focus.
        find_focus_pending: bool,
        /// Single-entry cache for the wrapped text VIEW (≤
        /// `TEXT_VIEW_WRAP_MAX_LINES` lines): the laid-out galley
        /// keyed by (buffer content hash, width bucket) — see
        /// `text_view_cache_key`. A cheap `Arc` clone renders per
        /// frame instead of re-cloning/re-laying-out the whole
        /// buffer; any edit changes the hash and rebuilds.
        text_view_cache: Option<((u64, u32), Arc<egui::Galley>)>,
    },
    Mermaid {
        path: PathBuf,
        /// Raw `.mmd`/`.mermaid` source (also the parse input), shown
        /// verbatim in Source view and under unsupported diagrams.
        /// Last-saved contents: updated only on a successful save.
        source: String,
        /// Parsed diagram; `Unsupported { kind: "large-file" }` when
        /// the 2 MiB load cap truncated the source (see `truncated`).
        /// Rule: normally parsed from `source`, EXCEPT that toggling
        /// to Diagram view while editing re-parses from `draft` into
        /// this field as a non-persisted preview (so unsaved edits
        /// render before saving). Toggling never touches `source`;
        /// only Save does. Dirty is `editing && draft != source`
        /// regardless of which view is showing.
        diagram: crate::mermaid::Diagram,
        /// `true` = Source view, `false` = drawn Diagram view.
        show_source: bool,
        /// The load hit the 2 MiB cap, so `source` is incomplete:
        /// shown as a notice + the large-file fallback box. Editing
        /// is disabled while truncated (saving the partial `draft`
        /// would clobber the full file on disk).
        truncated: bool,
        /// Edit mode: Source view becomes an editable TextEdit over
        /// `draft`. Never set while truncated.
        editing: bool,
        /// Editable copy of `source`; preserved across
        /// Diagram/Source toggles (like the Text toggle buffer).
        draft: String,
        save_error: Option<String>,
        /// Set when a close was attempted with unsaved changes;
        /// shows the shared Save & Close / Discard / Batal dialog.
        confirm_close: bool,
    },
    Image {
        path: PathBuf,
        /// `None` while the decode/downscale worker is still running.
        texture: Option<egui::TextureHandle>,
        /// Original image size (points), for fit/zoom once loaded.
        size: egui::Vec2,
        zoom: f32,
        /// Worker result: downscaled RGBA + dims + original dims.
        rx: Option<mpsc::Receiver<ImageResult>>,
    },
    Pdf {
        path: PathBuf,
        /// Requested (target) page, shown in the header.
        page: u32,
        pages: u32,
        /// Page whose texture is on screen (may lag `page` while the
        /// target renders); `None` until the first page arrives.
        displayed_page: Option<u32>,
        /// Recently rendered page textures, capped at
        /// `PDF_CACHE_MAX_PAGES` (oldest inserted evicted first).
        cache: HashMap<u32, egui::TextureHandle>,
        cache_order: VecDeque<u32>,
        /// Pages wanted (target/pre-fetch) whose results have not
        /// landed yet. Rendered by the single app-level PDF worker;
        /// this session never holds a worker sender.
        pending: HashSet<u32>,
        /// Page whose render failure raised the current error
        /// banner (`reader_page_error`); `None` until a failure, and
        /// cleared on a successful current-page render, a Retry, or
        /// a turn to a cached page. Lets the poll-arm ensure
        /// re-enqueue a DIFFERENT target page while a stale banner
        /// is still up (the banner only blocks its own page, whose
        /// Retry owns re-enqueueing).
        failed_page: Option<u32>,
        /// Page-jump TextEdit draft in the toolbar (typed page;
        /// Enter jumps, clamped). Reseeded whenever Prev/Next/the
        /// jump itself changes the page.
        page_jump_draft: String,
    },
    Docx {
        path: PathBuf,
        paragraphs: Vec<DocxParagraph>,
        /// Full paragraph snapshot at load (updated on successful
        /// save); `docx_dirty` compares text/style/formatting/
        /// alignment against it.
        original: Vec<DocxParagraph>,
        editing: bool,
        save_error: Option<String>,
        confirm_close: bool,
        /// Paragraph the ribbon acts on (set by editor focus in edit
        /// mode, or a view-mode segment click).
        selected_para: Option<usize>,
        /// Ribbon font-name draft (Enter commits; reseeded when the
        /// selection changes and neither font field has focus).
        font_draft: String,
        /// Ribbon font-size draft (Enter commits a parsed f32 > 0).
        font_size_draft: String,
        /// Selection the font drafts were last reseeded for.
        font_drafts_for: Option<usize>,
        /// Previous-frame focus of the ribbon font fields (reseed
        /// suppression while typing).
        font_name_focused: bool,
        font_size_focused: bool,
        /// Bumped at every paragraph-model mutation site (ribbon
        /// applies; edit-mode text edits bump on the Edit->View
        /// transition — see the render arm). Load init is 0; save
        /// does not bump (the model is unchanged by saving).
        version: u64,
        /// Memoized view-mode layout jobs, keyed by
        /// (version, width bucket, base font, colors). Rebuilt only
        /// on a key miss; labels clone the cached jobs per frame.
        view_jobs_cache: Option<(DocxViewJobsKey, Vec<egui::text::LayoutJob>)>,
    },
    Csv {
        path: PathBuf,
        doc: CsvDocument,
        /// Set by every model mutation (cell/grid/sheet ops via the
        /// commit helpers and `apply_grid_op`), cleared only on a
        /// successful save. Manually reverting a cell to its original
        /// text does NOT auto-clear it (common editor semantics; save
        /// writes the current model regardless).
        dirty: bool,
        save_error: Option<String>,
        confirm_close: bool,
        grid: GridState,
    },
    Xlsx {
        path: PathBuf,
        doc: XlsxDocument,
        /// Same dirty-flag semantics as the Csv arm (see there).
        dirty: bool,
        active_sheet: usize,
        save_error: Option<String>,
        confirm_close: bool,
        grid: GridState,
        /// Sheet index being renamed inline, with its draft name.
        renaming_sheet: Option<usize>,
        rename_draft: String,
        /// Formula-bar input draft (the selected cell's formula, or
        /// its raw value when it has none; Enter commits through the
        /// grid-edit funnel).
        formula_bar_draft: String,
        /// Cell the formula-bar draft was last synced from.
        formula_bar_for: Option<(usize, usize)>,
        /// Previous-frame formula-bar focus (sync suppression while
        /// the bar is being edited).
        formula_bar_focused: bool,
        /// Name-box input draft (selected cell address, e.g. `B7`).
        name_box_draft: String,
        /// Style-toolbar font-name draft (Enter applies to the
        /// selection/range).
        xlsx_font_draft: String,
        /// Style-toolbar font-size draft (Enter applies, f32 > 0).
        xlsx_font_size_draft: String,
        /// Previous-frame focus of the style-toolbar font fields.
        xlsx_font_name_focused: bool,
        xlsx_font_size_focused: bool,
    },
    Archive {
        path: PathBuf,
        /// Entry metadata only (100k-entry zips stay cheap to list);
        /// rendering is virtualized via `ScrollArea::show_rows`.
        entries: Vec<crate::archive::ArchiveEntry>,
        selected: Option<String>,
        save_error: Option<String>,
    },
    Error {
        path: PathBuf,
        message: String,
    },
}

/// Cache key for memoized DOCX view layout jobs: the paragraph
/// model `version`, the wrap-width bucket the jobs were built with
/// (`build_docx_layout_jobs` sets `TextWrapping.max_width` from the
/// available width, so width IS a real builder input), plus the
/// other builder inputs (base font and text colors) so a theme /
/// font change cannot serve stale-colored jobs.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DocxViewJobsKey {
    version: u64,
    width_bucket: u32,
    base_font: egui::FontId,
    color: egui::Color32,
    strong_color: egui::Color32,
}

impl DocxViewJobsKey {
    fn new(
        version: u64,
        available_width: f32,
        base_font: &egui::FontId,
        color: egui::Color32,
        strong_color: egui::Color32,
    ) -> Self {
        Self {
            version,
            width_bucket: docx_width_bucket(available_width),
            base_font: base_font.clone(),
            color,
            strong_color,
        }
    }
}

/// 64px width bucket for the DOCX view cache key: sub-bucket width
/// differences only shift the jobs' `max_width` by <64px (egui wraps
/// at render inside that), while a bucket crossing rebuilds. The
/// bucket is wider than a scrollbar (~12-16px), so a scrollbar
/// appearing/disappearing cannot by itself cross one unless the
/// width already sat within that distance of a boundary, and the
/// view ScrollArea now keeps its scrollbar always visible, so the
/// measured width is stable while scrolling anyway.
fn docx_width_bucket(available_width: f32) -> u32 {
    if available_width.is_finite() && available_width > 0.0 {
        (available_width / 64.0) as u32
    } else {
        0
    }
}

/// Max row length over `rows` (0 for no rows / all-empty rows).
/// Pure helper behind the cached grid column count.
fn compute_col_count<T>(rows: &[Vec<T>]) -> usize {
    rows.iter().map(Vec::len).max().unwrap_or(0)
}

/// Shared spreadsheet-grid interaction state (CSV and XLSX). The editing
/// draft lives here, copied out of the model when editing starts and
/// copied back only on commit (Enter/Tab), so Esc and Ctrl+S never
/// mutate the model from an uncommitted draft.
#[derive(Debug, Clone, Default)]
pub(crate) struct GridState {
    selected: Option<(usize, usize)>,
    editing: Option<(usize, usize)>,
    draft: String,
    /// A newly started edit asks its TextEdit for focus that frame.
    edit_focus_requested: bool,
    /// Set when selection moves via Enter/Tab commit (or an edit is
    /// started) so the next grid frame scrolls that cell into view.
    scroll_to_cell: Option<(usize, usize)>,
    /// Anchor cell for shift-click range selection (the last
    /// plain-clicked cell); the range is anchor..selected inclusive
    /// while `range_active`.
    anchor: Option<(usize, usize)>,
    /// Whether shift-click extended the selection into a range.
    range_active: bool,
    /// Per-column pixel widths, computed from sampled display text
    /// on open / sheet switch and grown on commit. View-only: never
    /// marks the document dirty.
    col_widths: Vec<f32>,
    /// Last monospace char width (px) measured while rendering;
    /// the commit funnel uses it to grow columns. `0.0` = unmeasured
    /// (fallback 7.0).
    char_w: f32,
    /// Cached max row length of the active model, so per-frame
    /// rendering never rescans every row. Maintained at: reader
    /// open, XLSX sheet switch/add/delete, `apply_grid_op`
    /// (recomputed once per op), and `commit_grid_draft` (grows to
    /// `col + 1` when a commit pads a row further).
    col_count: usize,
}

impl GridState {
    /// Inclusive `(row_min, col_min, row_max, col_max)` selection
    /// rectangle: the single selected cell, or the anchor..selected
    /// rectangle while a shift range is active.
    fn selection_rect(&self) -> Option<(usize, usize, usize, usize)> {
        let (row, col) = self.selected?;
        if self.range_active {
            if let Some((arow, acol)) = self.anchor {
                return Some((row.min(arow), col.min(acol), row.max(arow), col.max(acol)));
            }
        }
        Some((row, col, row, col))
    }

    /// Whether `(row, col)` lies inside the current selection
    /// rectangle (single cell or shift range).
    fn in_selection(&self, row: usize, col: usize) -> bool {
        match self.selection_rect() {
            Some((r1, c1, r2, c2)) => (r1..=r2).contains(&row) && (c1..=c2).contains(&col),
            None => false,
        }
    }

    /// Collapse the selection to one cell (plain click, edit start,
    /// keyboard commit): anchor follows, any range clears.
    fn select_single(&mut self, row: usize, col: usize) {
        self.selected = Some((row, col));
        self.anchor = Some((row, col));
        self.range_active = false;
    }
}

/// Fallback spreadsheet column width for columns the width sampler
/// did not cover (columns added after open, or wider rows beyond
/// the sampled prefix). Sampled columns use content-based widths
/// (see `auto_column_widths`); rows keep the fixed height below, so
/// only viewport-intersecting cells are built.
const CELL_W: f32 = 110.0;
const CELL_H: f32 = 24.0;
/// Rows sampled for content-based column widths (and the grow
/// ceiling shared with `auto_column_widths`).
const GRID_SAMPLE_ROWS: usize = 1_000;
const GRID_COL_W_MAX: f32 = 420.0;
/// Row-number gutter width in front of column 0.
const GRID_GUTTER_W: f32 = 36.0;

/// Opacity of the central-panel blackhole background (≈32% white tint).
/// Tunable: raise for a stronger backdrop, lower to fade it out.
const BG_TINT_ALPHA: u8 = 82;

/// Cover-fit `img_size` inside `container`: scale the image by the larger
/// of the width/height ratios so it covers the container (overflowing in
/// one dimension, clipped by the painter), centered on the container.
/// A degenerate (zero/negative) image size returns the container rect.
fn cover_rect(container: egui::Rect, img_size: egui::Vec2) -> egui::Rect {
    if img_size.x <= 0.0 || img_size.y <= 0.0 {
        return container;
    }
    let scale = (container.width() / img_size.x).max(container.height() / img_size.y);
    egui::Rect::from_center_size(container.center(), img_size * scale)
}

/// Decode the embedded wide blackhole art into a texture. Returns `None`
/// on any decode failure; the caller records that permanently and never
/// retries (see `FileManagerApp::bg_texture`).
fn load_blackhole_bg(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let img = image::load_from_memory(include_bytes!("../assets/blackhole-bg.png")).ok()?;
    let img = img.to_rgba8();
    let (width, height) = img.dimensions();
    Some(ctx.load_texture(
        "blackhole-bg",
        egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], img.as_raw()),
        egui::TextureOptions::LINEAR,
    ))
}

/// OS-clipboard fetch result receiver: `(paths, cut)` from the
/// `wl-paste`/`xclip` worker thread.
type OsPasteReceiver = mpsc::Receiver<Result<(Vec<PathBuf>, bool), String>>;

pub struct FileManagerApp {
    navigator: Navigator,
    entries: Vec<Entry>,
    /// Multi-selection for the main listing (list + grid). Search
    /// results keep their own single `search_selected` selection.
    selection: HashSet<PathBuf>,
    /// Range anchor: set by plain click, Ctrl toggle-on, Space
    /// toggle-on; Shift+click / Shift+arrows extend from here.
    selection_anchor: Option<PathBuf>,
    /// Last clicked / keyboard-focused entry ("current" item for
    /// single-item ops like F2 rename and Enter-open fallback).
    cursor: Option<PathBuf>,
    /// Set by keyboard movement (arrows/Home/End/Page/type-ahead)
    /// when the cursor changes; consumed (taken) at the start of
    /// the next list/grid render so the cursor row/card scrolls
    /// into view exactly once. Mouse clicks never set it.
    cursor_scroll_pending: bool,
    /// Grid column count captured during the last grid render;
    /// drives grid arrow and PageUp/PageDown steps.
    grid_cols: usize,
    /// Rows that fit the viewport at the last list/grid render;
    /// drives PageUp/PageDown steps.
    page_rows: usize,
    /// Type-ahead prefix accumulated from printable Text events
    /// while no field is focused; reset after a 1s gap.
    typeahead_prefix: String,
    typeahead_last: Option<Instant>,
    /// In-flight OS-clipboard fetch (Ctrl+V / Paste with an empty
    /// internal clipboard). The worker always sends exactly one
    /// result; `os_paste_deadline` bounds the wait (700ms) without
    /// blocking the UI thread.
    os_paste_rx: Option<OsPasteReceiver>,
    os_paste_deadline: Option<Instant>,
    view_mode: ViewMode,
    sort_key: SortKey,
    sort_ascending: bool,
    search_text: String,
    /// Set by Ctrl+F; consumed (and cleared) when the search field is next drawn.
    search_focus: bool,
    show_hidden: bool,
    /// Internal clipboard: (sources, cut?).
    clipboard: Option<(Vec<PathBuf>, bool)>,
    /// Transient success line shown in the status bar (trash emptied,
    /// archive created/extracted). Cleared by `refresh()`; actions
    /// set it AFTER refreshing.
    status_notice: Option<String>,
    error: Option<String>,
    /// Last listing failure from `refresh()` (the same error that
    /// raises the error dialog). Unlike `error`, it survives the
    /// dialog being dismissed, so the main area can show a
    /// load-error placeholder instead of the empty-folder art for a
    /// folder that could not be opened at all. Cleared on the next
    /// successful listing.
    last_load_error: Option<String>,
    path_text: String,
    /// Set by Ctrl+L; consumed (and cleared) when the path field is next drawn.
    path_focus: bool,
    /// Select-all owed to the path field: set by Ctrl+L and by the
    /// focus-gain transition in `show_toolbar`; consumed (and
    /// cleared) there once the field has focus, by storing a full
    /// `0..len` cursor range under [`PATH_EDITOR_ID`] (the stored
    /// state takes effect on the following frame, before the next
    /// keystroke is processed).
    path_select_all_pending: bool,
    /// Last `current` value `path_text` was synced from.
    synced_to: PathBuf,
    /// Focus state seen on the previous frame, for the Backspace shortcut.
    path_has_focus: bool,
    search_has_focus: bool,
    /// Same previous-frame pattern for the Reader's text editor, so
    /// Backspace/Delete/Ctrl+letter shortcuts stay inert while typing.
    reader_has_focus: bool,
    /// Same previous-frame pattern for the run panel's stdin input
    /// row, so global shortcuts stay inert while typing there.
    run_input_has_focus: bool,
    /// Dialog awaiting input/confirmation while this is `Some(..)`.
    pending_op: Option<PendingOp>,
    /// Last rejected name-prompt attempt, shown inside the prompt dialog.
    name_prompt_error: Option<String>,
    /// Task 7: consumed by opening the Reader window for this path.
    reader_request: Option<PathBuf>,
    /// Set when a main-window close was cancelled because any open
    /// Reader session is dirty: the dirty confirmation then decides
    /// app exit (Save & Close saves all dirty sessions then exits,
    /// Discard exits without saving, Batal stays).
    quit_after_reader_confirm: bool,
    /// Open Reader tabs (U-D1 multi-tab sessions). Empty = no Reader
    /// window. Paths are stored absolutized for dedupe on open.
    sessions: Vec<ReaderState>,
    /// Index of the active session; valid only when `sessions` is
    /// non-empty (clamped in `show_reader`).
    active_session: usize,
    /// Last PDF page-change render failure, shown as a banner inside the
    /// Reader window (the previous page stays visible).
    reader_page_error: Option<String>,
    /// Single lazily-created PDF render worker (latest-wins queue).
    pdf_worker: Option<PdfWorker>,
    /// Monotonic tag stamped on every PDF request.
    pdf_tag_counter: u64,
    /// Worker results drained from the channel but not yet consumed
    /// by their session (background tabs drain on next activation;
    /// capped, oldest dropped).
    pdf_pending_results: VecDeque<PdfResult>,
    /// Global whole-disk search mode (toggled next to the search field).
    global_search: bool,
    /// Streaming results of the current global search.
    search_results: Vec<SearchHit>,
    /// Single-click-selected global result (full-row highlight in
    /// `show_global_results`); `None` until a row is clicked. A stale
    /// value matching nothing in a later result set simply highlights
    /// no row.
    search_selected: Option<PathBuf>,
    search_rx: Option<mpsc::Receiver<SearchBatch>>,
    search_cancel: Option<Arc<AtomicBool>>,
    search_scanning: bool,
    search_truncated: bool,
    /// `true` once a global search has been started and until it is
    /// cancelled/exited; distinguishes "no search yet" from "searched,
    /// zero hits".
    search_active: bool,
    /// Cancel flag of a running background filename-index build
    /// (`crate::search::build_index`); `Some` while a build runs.
    /// Started alongside a live global search when the cache is
    /// missing/stale, and kept running across searches (never
    /// cancelled by exiting global mode) so repeat searches get the
    /// near-instant indexed path once it lands.
    index_build: Option<Arc<AtomicBool>>,
    /// Receiver of the running index build, drained/discarded per
    /// frame by `poll_index_build` until its `Done`/disconnect.
    index_build_rx: Option<mpsc::Receiver<SearchBatch>>,
    /// Whether the current global search was served from the cached
    /// filename index (`true`) or a live walk (`false`); drives the
    /// status-bar suffix.
    search_used_index: bool,
    /// Interact ids of the listing rows/cards (or search-result
    /// rows) rendered last frame, rebuilt at the top of each
    /// list/grid/search render. `handle_keyboard` (pre-render, so
    /// it reads the previous frame's set) uses it to exempt any
    /// Tab-focused listing row/card — not just the cursor's — from
    /// Enter/Space suppression.
    row_focus_ids: HashSet<egui::Id>,
    /// Trash view (U-H4): central panel shows the trash table instead
    /// of the listing/search results while `true`. Selection/cursor
    /// key on info paths; anchor follows the main selection idiom.
    trash_view: bool,
    trash_entries: Vec<TrashEntry>,
    trash_selection: HashSet<PathBuf>,
    trash_cursor: Option<PathBuf>,
    trash_anchor: Option<PathBuf>,
    trash_scroll_pending: bool,
    /// Open-With dialog state: target + apps computed at open time.
    open_with_target: Option<PathBuf>,
    open_with_apps: Vec<DesktopApp>,
    open_with_default_id: Option<String>,
    /// Active/last run shown in the Reader's output panel, if any.
    /// Stopped and dropped whenever the reader closes or is replaced.
    run_state: Option<RunUiState>,
    /// Run-panel `Terminal (PTY)` toggle (default on); app-level,
    /// persisted across runs for the session. Never changed while
    /// a run is active (the checkbox is disabled then).
    use_pty: bool,
    /// Integrated shell terminal panel open flag (independent of
    /// the Git panel; both may be open and stack).
    shell_panel_open: bool,
    /// Whether the shell bottom panel was registered visible last
    /// frame; the panel is now registered every frame (height 0
    /// when hidden) and this gates clearing its stored PanelState
    /// on the hidden -> visible transition.
    shell_panel_was_visible: bool,
    /// Live shell session behind the terminal panel, if any.
    /// Closing the panel stops and drops it.
    shell_state: Option<ShellUiState>,
    /// Same previous-frame pattern as `run_input_has_focus`, for
    /// the shell panel's stdin row.
    shell_input_has_focus: bool,
    /// U-G3 capture mode: `Some(target)` while raw keystrokes are
    /// forwarded verbatim (`RunHandle::write_raw`) to that
    /// terminal instead of driving app shortcuts. Set during
    /// render when the user presses inside the target's output
    /// area, so it takes effect the NEXT frame (previous-frame
    /// semantics, like the focus flags above); cleared at the
    /// top of `update()` on an outside press, and whenever the
    /// target ends. See `forward_terminal_capture`.
    terminal_capture: Option<TerminalTarget>,
    /// Last rendered run-panel output rect (updated every frame
    /// the panel renders; the capture outside-press test reads
    /// it). The run stdin row sits below this rect, so clicking
    /// the row releases capture and focuses the field — the
    /// line-input fallback stays reachable.
    run_output_rect: Option<egui::Rect>,
    /// Same stored-rect pattern for the shell panel's output.
    shell_output_rect: Option<egui::Rect>,
    /// Same previous-frame pattern for the Reader Text find/replace
    /// fields, OR-ed into the run-input suppression flag in
    /// `handle_keyboard` so main-window shortcuts (incl. plain
    /// Ctrl+F file search) stay inert while typing there. Ctrl+S
    /// keeps its documented exception (the Text save handler is
    /// not gated on these flags).
    find_has_focus: bool,
    /// Whether the missing-toolchain dialog is open (its plan is read
    /// from the current Text reader's cached `run_plan`).
    show_missing_tools: bool,
    /// Git panel (bottom section) open flag; only rendered when
    /// `repo_info` is `Some` for the current folder.
    git_panel_open: bool,
    /// Whether the Git bottom panel was registered visible last
    /// frame (same every-frame registration as the shell panel).
    git_panel_was_visible: bool,
    /// Repo containing the current folder, recomputed (via the
    /// `repo_for_path` memo) whenever `navigator.current` changes.
    repo_info: Option<RepoInfo>,
    /// Last `navigator.current` value `repo_info` was computed for;
    /// `None` until the first sync, so the first frame/refresh runs
    /// detection exactly once instead of spawning `git` per frame.
    repo_for_path: Option<PathBuf>,
    git_entries: Vec<GitEntry>,
    /// Selected entry's repo-relative path, if any.
    git_selected: Option<PathBuf>,
    git_diff_text: String,
    git_log_lines: Vec<String>,
    git_error: Option<String>,
    /// Tonal success line (e.g. a commit summary) shown under the
    /// panel header; cleared at the start of every refresh/action.
    git_notice: Option<String>,
    /// Commit-message draft for the Changes-tab footer. Persists
    /// across panel close/reopen (and repo changes) within the
    /// session; cleared ONLY on a successful commit.
    git_commit_msg: String,
    /// Staged-path count from the core `staged_count`, refreshed on
    /// every `refresh_git_data`; `None` = unknown (count query
    /// failed), rendered as `? staged` with Commit disabled.
    git_staged_count: Option<usize>,
    /// Upstream `(ahead, behind)` from the core `upstream_status`,
    /// refreshed on every `refresh_git_data`; mirrors
    /// `git_staged_count`'s unknown handling with one more layer:
    /// outer `None` = unknown (query failed / not yet refreshed),
    /// rendered as `? upstream` muted with Push disabled; inner
    /// `None` = known no-upstream; inner `Some((ahead, behind))` =
    /// known counts via `upstream_label`.
    git_upstream: Option<Option<(usize, usize)>>,
    /// Previous-frame focus of the commit-message field, so global
    /// shortcuts (Backspace/Delete/Ctrl+L/F/H) stay inert while
    /// typing there. Reset whenever the panel renders without the
    /// field (Log tab / closed).
    git_commit_has_focus: bool,
    git_tab: GitTab,
    /// Toolbar `Respect .gitignore` checkbox (default unchecked).
    respect_gitignore: bool,
    /// Cached `.gitignore` matcher keyed by repo root; rebuilt when the
    /// repo root changes.
    gitignore_matcher: Option<(PathBuf, IgnoreMatcher)>,
    /// Grid-view image thumbnails (app-level, path-keyed). ONE lazily
    /// created worker thread drains a FIFO request queue (see
    /// `ThumbWorker`); `thumb_pending` dedupes per path so a path is
    /// enqueued at most once while queued/decoding, `thumb_failed`
    /// stops retries.
    thumbs: HashMap<PathBuf, egui::TextureHandle>,
    thumb_order: VecDeque<PathBuf>,
    thumb_pending: HashSet<PathBuf>,
    thumb_failed: HashSet<PathBuf>,
    thumb_worker: Option<ThumbWorker>,
    /// Monotonic counter making each loaded texture name unique.
    thumb_counter: u64,
    /// In-flight archive extraction (at most one; `Some(rx)` = busy).
    extract_rx: Option<mpsc::Receiver<ExtractDone>>,
    /// Per-app counter making each temp extraction dir unique.
    archive_temp_counter: u64,
    /// Folder watcher: NON-recursive, current folder only (changes in
    /// subfolders do not auto-refresh; manual Refresh still works).
    watcher: Option<notify::RecommendedWatcher>,
    watch_rx: Option<mpsc::Receiver<notify::Result<notify::Event>>>,
    watched_path: Option<PathBuf>,
    last_watch_refresh: Instant,
    /// Trailing-edge debounce flag: events arrived inside the
    /// cooldown and are owed one refresh once it elapses.
    watch_pending: bool,
    /// Central-panel blackhole background texture, loaded lazily once:
    /// `None` = not attempted yet, `Some(None)` = load failed
    /// permanently (never retried), `Some(Some(tex))` = ready to draw.
    bg_texture: Option<Option<egui::TextureHandle>>,
    /// Settings persistence: config loaded at startup (the value
    /// last successfully written). `None` until
    /// `load_persisted_config()` runs — including in `Default` — so
    /// tests never read or write the real config file.
    persisted_snapshot: Option<PersistedConfig>,
    /// Last attempted write, possibly ahead of `persisted_snapshot`
    /// after a failed save: sync retries only when the live config
    /// changes again, never every frame against a broken path.
    persisted_attempted: Option<PersistedConfig>,
    /// Resolved once by `load_persisted_config()`; empty until then.
    config_path: PathBuf,
}

impl Default for FileManagerApp {
    fn default() -> Self {
        let start = home_dir();
        let mut app = Self {
            navigator: Navigator::new(start.clone()),
            entries: Vec::new(),
            selection: HashSet::new(),
            selection_anchor: None,
            cursor: None,
            cursor_scroll_pending: false,
            grid_cols: 1,
            page_rows: 1,
            typeahead_prefix: String::new(),
            typeahead_last: None,
            os_paste_rx: None,
            os_paste_deadline: None,
            view_mode: ViewMode::List,
            sort_key: SortKey::Name,
            sort_ascending: true,
            search_text: String::new(),
            search_focus: false,
            show_hidden: false,
            clipboard: None,
            status_notice: None,
            error: None,
            last_load_error: None,
            path_text: start.display().to_string(),
            path_focus: false,
            path_select_all_pending: false,
            synced_to: start,
            path_has_focus: false,
            search_has_focus: false,
            reader_has_focus: false,
            run_input_has_focus: false,
            pending_op: None,
            name_prompt_error: None,
            reader_request: None,
            quit_after_reader_confirm: false,
            sessions: Vec::new(),
            active_session: 0,
            reader_page_error: None,
            pdf_worker: None,
            pdf_tag_counter: 0,
            pdf_pending_results: VecDeque::new(),
            global_search: false,
            search_results: Vec::new(),
            search_selected: None,
            search_rx: None,
            search_cancel: None,
            search_scanning: false,
            search_truncated: false,
            search_active: false,
            index_build: None,
            index_build_rx: None,
            search_used_index: false,
            row_focus_ids: HashSet::new(),
            trash_view: false,
            trash_entries: Vec::new(),
            trash_selection: HashSet::new(),
            trash_cursor: None,
            trash_anchor: None,
            trash_scroll_pending: false,
            open_with_target: None,
            open_with_apps: Vec::new(),
            open_with_default_id: None,
            run_state: None,
            use_pty: true,
            shell_panel_open: false,
            shell_panel_was_visible: false,
            shell_state: None,
            shell_input_has_focus: false,
            terminal_capture: None,
            run_output_rect: None,
            shell_output_rect: None,
            find_has_focus: false,
            show_missing_tools: false,
            git_panel_open: false,
            git_panel_was_visible: false,
            repo_info: None,
            repo_for_path: None,
            git_entries: Vec::new(),
            git_selected: None,
            git_diff_text: String::new(),
            git_log_lines: Vec::new(),
            git_error: None,
            git_notice: None,
            git_commit_msg: String::new(),
            git_staged_count: None,
            git_upstream: None,
            git_commit_has_focus: false,
            git_tab: GitTab::Changes,
            respect_gitignore: false,
            gitignore_matcher: None,
            thumbs: HashMap::new(),
            thumb_order: VecDeque::new(),
            thumb_pending: HashSet::new(),
            thumb_failed: HashSet::new(),
            thumb_worker: None,
            thumb_counter: 0,
            extract_rx: None,
            archive_temp_counter: 0,
            watcher: None,
            watch_rx: None,
            watched_path: None,
            last_watch_refresh: Instant::now()
                .checked_sub(Duration::from_millis(301))
                .unwrap_or_else(Instant::now),
            watch_pending: false,
            bg_texture: None,
            persisted_snapshot: None,
            persisted_attempted: None,
            config_path: PathBuf::new(),
        };
        app.refresh();
        app
    }
}

fn home_dir() -> PathBuf {
    directories::UserDirs::new()
        .map(|dirs| dirs.home_dir().to_path_buf())
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/"))
}

impl FileManagerApp {
    /// Draws the subtle blackhole background across the central panel.
    /// Painter-only (no widget/interaction): called as the first thing
    /// in the CentralPanel closure so content drawn afterwards stays on
    /// top. The texture is decoded once, on the first frame; a decode
    /// failure is recorded (`Some(None)`) and never retried.
    fn show_central_background(&mut self, ui: &egui::Ui) {
        if self.bg_texture.is_none() {
            self.bg_texture = Some(load_blackhole_bg(ui.ctx()));
        }
        if let Some(Some(texture)) = &self.bg_texture {
            let rect = cover_rect(ui.available_rect_before_wrap(), texture.size_vec2());
            ui.painter().image(
                texture.id(),
                rect,
                egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::ONE),
                egui::Color32::from_white_alpha(BG_TINT_ALPHA),
            );
        }
    }

    /// Recomputes `repo_info` when `navigator.current` changed since the
    /// last sync (memoized on the path, so this never spawns `git` per
    /// frame). Returns `true` when detection re-ran. Per-repo panel
    /// state (entries/selection/diff/log/error, matcher cache) is reset
    /// on a change, and the panel closes when the new folder is not in
    /// a repo. Called from `update` (covers every navigation site,
    /// including future ones like a terminal `cd`) and from `refresh`.
    fn sync_repo(&mut self) -> bool {
        if self.repo_for_path.as_deref() == Some(self.navigator.current.as_path()) {
            return false;
        }
        self.repo_for_path = Some(self.navigator.current.clone());
        let new_repo = detect_repo(&self.navigator.current);
        // Keep the matcher cache when only the folder within the same
        // repo changed; it is keyed by repo root.
        let same_root = match (&self.repo_info, &new_repo) {
            (Some(old), Some(new)) => old.root == new.root,
            _ => false,
        };
        self.repo_info = new_repo;
        self.git_entries.clear();
        self.git_selected = None;
        self.git_diff_text.clear();
        self.git_log_lines.clear();
        self.git_error = None;
        // Per-repo transient state resets with the repo; the commit
        // draft intentionally survives (cleared only on commit).
        self.git_notice = None;
        self.git_staged_count = None;
        self.git_upstream = None;
        self.git_commit_has_focus = false;
        if !same_root {
            self.gitignore_matcher = None;
        }
        if self.repo_info.is_none() {
            self.git_panel_open = false;
        }
        true
    }

    /// (Re)create the folder watcher when `navigator.current` changed
    /// since the last sync (memoized on the path, like `sync_repo`).
    /// Non-recursive on the current folder only; dropping the old
    /// watcher on navigate replaces it implicitly. Creation failure
    /// leaves `watcher`/`watch_rx` as `None` with NO error UI (manual
    /// Refresh still works), and `watched_path` is still advanced so a
    /// failing watcher is not retried every frame — it is retried on
    /// the next navigation.
    fn sync_watcher(&mut self) {
        if self.watched_path.as_deref() == Some(self.navigator.current.as_path()) {
            return;
        }
        let current = self.navigator.current.clone();
        self.watcher = None;
        self.watch_rx = None;
        // An owed trailing refresh belonged to the old folder; the
        // navigation itself already refreshed via its own funnel.
        self.watch_pending = false;
        if let Some((watcher, rx)) = make_watcher(&current) {
            self.watcher = Some(watcher);
            self.watch_rx = Some(rx);
        }
        self.watched_path = Some(current);
    }

    /// Drain pending watcher events; any non-Access event (Create /
    /// Modify / Remove / Any / Other — Access is ignored to avoid
    /// refresh loops from our own reads) triggers a debounced
    /// `refresh()` (at most once per `WATCH_DEBOUNCE`, leading-edge
    /// immediate for the first event after startup). Events arriving
    /// inside the cooldown set `watch_pending` instead of being
    /// dropped (trailing edge): a repaint is scheduled for the rest
    /// of the cooldown and the owed refresh fires once it elapses
    /// (see `watch_debounce_decision`). Refresh runs even while
    /// global results are active (the folder listing behind them
    /// refreshes; harmless).
    fn poll_watcher(&mut self, ctx: &egui::Context) {
        let mut seen = false;
        if let Some(rx) = &self.watch_rx {
            loop {
                match rx.try_recv() {
                    Ok(Ok(event)) => {
                        if !matches!(event.kind, notify::EventKind::Access(_)) {
                            seen = true;
                        }
                    }
                    Ok(Err(_)) => seen = true,
                    Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => break,
                }
            }
        }
        let elapsed = self.last_watch_refresh.elapsed();
        let (refresh_now, pending) = watch_debounce_decision(seen, self.watch_pending, elapsed);
        self.watch_pending = pending;
        if refresh_now {
            self.last_watch_refresh = Instant::now();
            self.refresh();
        } else if self.watch_pending {
            // Wake exactly when the cooldown ends so the trailing
            // refresh fires even if no further event/frame arrives.
            ctx.request_repaint_after(WATCH_DEBOUNCE.saturating_sub(elapsed));
        }
    }

    /// Create the single thumbnail worker thread on first use. It
    /// exits when the request sender is dropped — the app state holds
    /// the only sender, so that is app shutdown.
    fn ensure_thumb_worker(&mut self) {
        if self.thumb_worker.is_some() {
            return;
        }
        let (req_tx, req_rx) = mpsc::channel::<PathBuf>();
        let (res_tx, res_rx) = mpsc::channel::<ThumbResult>();
        std::thread::spawn(move || thumb_worker_loop(req_rx, res_tx));
        self.thumb_worker = Some(ThumbWorker {
            tx: req_tx,
            rx: res_rx,
        });
    }

    /// Queue `path` on the single thumbnail worker (no-op when cached,
    /// pending, or previously failed). The pending set dedupes per
    /// path; the worker being single-threaded bounds concurrent
    /// decodes to one regardless of queue depth.
    fn request_thumb(&mut self, path: &Path) {
        if self.thumbs.contains_key(path)
            || self.thumb_pending.contains(path)
            || self.thumb_failed.contains(path)
        {
            return;
        }
        self.ensure_thumb_worker();
        let Some(worker) = self.thumb_worker.as_mut() else {
            return;
        };
        self.thumb_pending.insert(path.to_path_buf());
        if worker.tx.send(path.to_path_buf()).is_err() {
            // Worker thread gone: forget the request (and the worker,
            // so the next request lazily recreates it).
            self.thumb_pending.remove(path);
            self.thumb_worker = None;
        }
    }

    /// Create the single PDF worker thread on first use. It exits
    /// when every sender is dropped — the app state holds the only
    /// sender, so that is app shutdown (the process exits without
    /// joining, which is fine for egui).
    fn ensure_pdf_worker(&mut self) {
        if self.pdf_worker.is_some() {
            return;
        }
        let (req_tx, req_rx) = mpsc::sync_channel::<PdfRequest>(8);
        let (res_tx, res_rx) = mpsc::channel::<PdfResult>();
        std::thread::spawn(move || pdf_worker_loop(req_rx, res_tx));
        self.pdf_worker = Some(PdfWorker {
            tx: req_tx,
            rx: res_rx,
            in_flight: HashSet::new(),
        });
    }

    fn pdf_inflight_contains(&self, path: &Path, page: u32) -> bool {
        self.pdf_worker
            .as_ref()
            .is_some_and(|worker| worker.in_flight.contains(&(path.to_path_buf(), page)))
    }

    /// Enqueue a page render on the single worker. Returns `true`
    /// when enqueued or already in flight (a live in-flight request
    /// always eventually yields a `Rendered` or `Dropped` message,
    /// which clears the mark). Returns `false` when a prefetch is
    /// skipped by the in-flight cap, when the bounded queue
    /// (cap 8) is full, or when the send fails — in those cases
    /// nothing is marked in-flight, so the caller's pending entry
    /// (if any) is simply retried by the poll-arm ensure next frame.
    /// Target requests are never cap-skipped client-side; only the
    /// bounded queue can defer them, and the ensure converges.
    fn request_pdf_page(&mut self, path: &Path, page: u32, prefetch: bool) -> bool {
        self.ensure_pdf_worker();
        let key = (path.to_path_buf(), page);
        // Scope the worker borrow so a disconnected worker can be
        // dropped (and lazily recreated) below.
        enum Outcome {
            Sent,
            AlreadyInFlight,
            Skipped,
            Disconnected,
        }
        let outcome = {
            let Some(worker) = self.pdf_worker.as_mut() else {
                return false;
            };
            if worker.in_flight.contains(&key) {
                Outcome::AlreadyInFlight
            } else if prefetch && worker.in_flight.len() >= 2 {
                Outcome::Skipped
            } else {
                self.pdf_tag_counter = self.pdf_tag_counter.wrapping_add(1);
                let tag = self.pdf_tag_counter;
                match worker.tx.try_send(PdfRequest {
                    path: path.to_path_buf(),
                    page,
                    dpi: 150,
                    tag,
                }) {
                    Ok(()) => {
                        worker.in_flight.insert(key.clone());
                        Outcome::Sent
                    }
                    Err(mpsc::TrySendError::Full(_)) => Outcome::Skipped,
                    Err(mpsc::TrySendError::Disconnected(_)) => Outcome::Disconnected,
                }
            }
        };
        match outcome {
            Outcome::Sent | Outcome::AlreadyInFlight => true,
            Outcome::Skipped => false,
            Outcome::Disconnected => {
                self.pdf_worker = None;
                false
            }
        }
    }

    /// Drain finished worker results into the app-level buffer
    /// (cap 64, oldest dropped), clearing in-flight marks. Runs only
    /// while a PDF session is active; background sessions pick their
    /// results out of the buffer when next rendered.
    fn drain_pdf_worker(&mut self) {
        let mut incoming: Vec<PdfResult> = Vec::new();
        if let Some(worker) = self.pdf_worker.as_mut() {
            while let Ok(result) = worker.rx.try_recv() {
                // Rendered AND Dropped both clear the in-flight mark,
                // for every path (including closed tabs').
                let key = (result.path().to_path_buf(), result.page());
                worker.in_flight.remove(&key);
                incoming.push(result);
            }
        }
        for result in incoming {
            if self.pdf_pending_results.len() >= 64 {
                self.pdf_pending_results.pop_front();
            }
            self.pdf_pending_results.push_back(result);
        }
    }

    /// Prefetch the pages neighbouring `center` (next first, then
    /// previous) when in range and neither cached nor already
    /// pending. Opportunistic only: skipped neighbours become the
    /// target itself when the user turns to them.
    fn pdf_prefetch_neighbors(
        &mut self,
        path: &Path,
        pages: u32,
        center: u32,
        cache: &HashMap<u32, egui::TextureHandle>,
        pending: &mut HashSet<u32>,
    ) {
        if pending.len() >= 3 {
            return;
        }
        for neighbor in [center.saturating_add(1), center.saturating_sub(1)] {
            if pending.len() >= 3 {
                break;
            }
            if neighbor >= 1
                && neighbor <= pages
                && !cache.contains_key(&neighbor)
                && !pending.contains(&neighbor)
            {
                pending.insert(neighbor);
                if !self.request_pdf_page(path, neighbor, true) {
                    pending.remove(&neighbor);
                }
            }
        }
    }

    /// Drain finished thumbnails into textures (evicting oldest past
    /// [`THUMB_CACHE_MAX`]); failures land in `thumb_failed` (badge
    /// shown, never retried this session). Polled from `update()`
    /// every frame (so results land even in list view) and keeps
    /// repaints coming while any decode is still queued/in flight.
    fn poll_thumbs(&mut self, ctx: &egui::Context) {
        let mut disconnected = false;
        if let Some(worker) = &self.thumb_worker {
            loop {
                match worker.rx.try_recv() {
                    Ok(result) => {
                        self.thumb_pending.remove(&result.path);
                        match result.result {
                            Ok((rgba, w, h)) => {
                                self.thumb_counter = self.thumb_counter.wrapping_add(1);
                                let texture = ctx.load_texture(
                                    format!("thumb-{}", self.thumb_counter),
                                    egui::ColorImage::from_rgba_unmultiplied(
                                        [w as usize, h as usize],
                                        &rgba,
                                    ),
                                    egui::TextureOptions::default(),
                                );
                                thumb_cache_insert(
                                    &mut self.thumbs,
                                    &mut self.thumb_order,
                                    result.path,
                                    texture,
                                    THUMB_CACHE_MAX,
                                );
                            }
                            Err(_) => {
                                self.thumb_failed.insert(result.path);
                            }
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            // Worker thread exited without reporting (should not
            // happen): drop it (recreated lazily on next request) and
            // forget pending marks so paths can be re-requested.
            self.thumb_worker = None;
            self.thumb_pending.clear();
        }
        if !self.thumb_pending.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }

    /// Start the (single) in-flight archive extraction on a worker
    /// thread; returns false (no-op) when one is already running.
    /// `dest_dir` for the double-click flow is a fresh unique temp
    /// dir (created by the caller); for Extract… it is the current
    /// folder. The worker owns only paths/strings + the result
    /// sender, so closing/navigating away mid-extraction cannot
    /// panic — the result routes back by `archive_path`.
    fn start_extract(
        &mut self,
        archive_path: PathBuf,
        entry_name: String,
        dest_dir: PathBuf,
        open_after: bool,
    ) -> bool {
        if self.extract_rx.is_some() {
            return false;
        }
        let (tx, rx) = mpsc::channel();
        self.extract_rx = Some(rx);
        std::thread::spawn(move || {
            let (dest, result) =
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::archive::extract_entry(&archive_path, &entry_name, &dest_dir)
                })) {
                    Ok(Ok(file_path)) => (file_path, Ok(())),
                    Ok(Err(err)) => (dest_dir, Err(err)),
                    Err(_) => (
                        dest_dir,
                        Err("arsipnya gagal diekstrak (extract error)".to_string()),
                    ),
                };
            let _ = tx.send(ExtractDone {
                archive_path,
                dest,
                entry_name,
                result,
                open_after,
            });
        });
        true
    }

    /// Poll the in-flight extraction (mirrors the other pollers):
    /// completion frees the busy slot and applies the result;
    /// while running, keep repainting at ~20fps.
    fn poll_extract(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.extract_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(done) => {
                self.extract_rx = None;
                self.apply_extract_done(done);
            }
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.extract_rx = None;
            }
        }
    }

    /// Apply one finished extraction. Success clears the archive
    /// session's save_error and either opens the copy
    /// (`open_after`) or refreshes the current folder listing.
    /// Failure routes the wrapped error to the session whose path
    /// matches `archive_path`; if that tab was closed meanwhile the
    /// error is dropped silently.
    fn apply_extract_done(&mut self, done: ExtractDone) {
        let archive_abs = absolutize(&done.archive_path);
        let session_idx = self
            .sessions
            .iter()
            .position(|s| absolutize(reader_path(s)) == archive_abs);
        match done.result {
            Ok(()) => {
                if let Some(idx) = session_idx {
                    if let ReaderState::Archive { save_error, .. } = &mut self.sessions[idx] {
                        *save_error = None;
                    }
                }
                if done.open_after {
                    self.open_file_path(&absolutize(&done.dest));
                } else {
                    self.refresh();
                }
            }
            Err(err) => {
                if let Some(idx) = session_idx {
                    reader_set_save_error(
                        &mut self.sessions[idx],
                        wrap_reader_error(ReaderKind::Archive, &err),
                    );
                }
            }
        }
    }

    /// Reloads status entries, (selected) diff and log lines for the
    /// current repo. Errors land in `git_error` (Indonesian) instead of
    /// crashing; the listing/log simply render empty beside the error.
    fn refresh_git_data(&mut self) {
        let Some(info) = self.repo_info.clone() else {
            return;
        };
        self.git_error = None;
        // A notice never survives a refresh; success paths set it
        // AFTER refreshing.
        self.git_notice = None;
        // Staged count for the Commit gate/label. On Err the count is
        // unknown (`None` → `? staged`, Commit disabled) and no error
        // line is shown: a failing count query alongside a healthy
        // status would only spam the panel; real status/log/diff
        // failures still surface via `git_error` below.
        self.git_staged_count = staged_count(&info.root).ok();
        // Upstream counts for the Push gate/label, same cadence and
        // same silent-unknown handling as the staged count above:
        // `Err` (e.g. a non-repo/racing root or a failing `rev-list`
        // in a repo context) → outer `None` (`? upstream`, Push
        // disabled) with no error line, so a refresh never spams a
        // dialog; a real push failure still surfaces via `git_error`.
        self.git_upstream = upstream_status(&info.root).ok();
        match status_entries(&info.root) {
            Ok(entries) => {
                self.git_entries = entries;
                let still_selected = self
                    .git_selected
                    .as_ref()
                    .is_some_and(|sel| self.git_entries.iter().any(|e| &e.path == sel));
                if !still_selected {
                    self.git_selected = None;
                    self.git_diff_text.clear();
                }
            }
            Err(err) => {
                self.git_entries.clear();
                self.git_selected = None;
                self.git_diff_text.clear();
                self.git_error = Some(format!("status Git-nya nggak bisa dibaca: {err}"));
            }
        }
        match recent_commits(&info.root, 50) {
            Ok(lines) => self.git_log_lines = lines,
            Err(err) => {
                self.git_log_lines.clear();
                if self.git_error.is_none() {
                    // HEAD-less repos (no commits yet) land here.
                    self.git_error = Some(format!("log Git-nya nggak bisa dibaca: {err}"));
                }
            }
        }
        if let Some(entry) = self
            .git_selected
            .as_ref()
            .and_then(|sel| self.git_entries.iter().find(|e| &e.path == sel).cloned())
        {
            self.load_git_diff(&entry);
        }
    }

    /// Loads the diff for one entry into `git_diff_text`. Untracked
    /// entries show the `(untracked)` placeholder (core would return
    /// `""`); a HEAD-less repo makes the core return `Err`, which
    /// becomes `git_error`.
    fn load_git_diff(&mut self, entry: &GitEntry) {
        if entry.status == '?' {
            self.git_diff_text = "(untracked)".to_string();
            return;
        }
        let Some(info) = self.repo_info.clone() else {
            return;
        };
        match diff_for_file(&info.root, &entry.path) {
            Ok(diff) => {
                self.git_diff_text = if diff.is_empty() {
                    "(no diff)".to_string()
                } else {
                    diff
                };
            }
            Err(err) => {
                self.git_diff_text.clear();
                // Error and notice never co-display.
                self.git_notice = None;
                self.git_error = Some(format!("diff-nya nggak bisa dimuat: {err}"));
            }
        }
    }

    /// Stages (`entry.staged == false`, incl. untracked `?`) or
    /// unstages (`staged == true`) one status entry synchronously on
    /// the UI thread (local `git add`/`reset` is fast; acceptable v1,
    /// no async machinery). The repo root is captured from
    /// `repo_info` at click time, never from `navigator.current`.
    /// Success funnels through `refresh_git_data` (selection/diff
    /// preserved while the entry still exists); failure keeps the
    /// panel intact and only sets `git_error`.
    fn git_stage_toggle(&mut self, entry: &GitEntry) {
        if !self.git_panel_open {
            return;
        }
        let Some(info) = self.repo_info.clone() else {
            return;
        };
        self.git_notice = None;
        self.git_error = None;
        let result = if entry.staged {
            unstage_file(&info.root, &entry.path)
        } else {
            stage_file(&info.root, &entry.path)
        };
        match result {
            Ok(()) => self.refresh_git_data(),
            Err(err) => {
                self.git_error = Some(format!("Gagal mengubah stage, ya.\nDetail: {err}"));
            }
        }
    }

    /// Commits the staged changes with the footer draft message.
    /// Synchronous on the UI thread (see `git_stage_toggle`). The
    /// button is gated by `commit_enabled`, and the core re-validates
    /// (empty message / nothing staged) as defense in depth. Success
    /// clears the draft, refreshes (clean status, updated log) and
    /// shows the core's summary line as `git_notice` (set after the
    /// refresh, which clears notices). Failure keeps the draft and
    /// sets `git_error`, panel otherwise intact.
    fn git_commit(&mut self) {
        if !self.git_panel_open {
            return;
        }
        let Some(info) = self.repo_info.clone() else {
            return;
        };
        if !commit_enabled(self.git_staged_count.unwrap_or(0), &self.git_commit_msg) {
            return;
        }
        self.git_notice = None;
        self.git_error = None;
        // The gate above trims for enablement; pass the trimmed
        // subject so padding is not committed verbatim. The draft
        // itself stays untouched on failure (only success clears).
        match commit_staged(&info.root, self.git_commit_msg.trim()) {
            Ok(summary) => {
                self.git_commit_msg.clear();
                self.refresh_git_data();
                // A refresh failure wins: never co-display the
                // success notice beside a fresh `git_error`.
                if self.git_error.is_none() {
                    self.git_notice = Some(if summary.is_empty() {
                        "Commit berhasil, ya.".to_string()
                    } else {
                        summary
                    });
                }
            }
            Err(err) => {
                self.git_error = Some(format!("Commit gagal, ya.\nDetail: {err}"));
            }
        }
    }

    /// Pushes the current branch to its upstream. Synchronous on the
    /// UI thread (see `git_stage_toggle`/`git_commit`): a local
    /// `git push` blocks the panel until git answers, acceptable v1
    /// with no async worker machinery. The button is gated by
    /// `push_enabled`, and the core re-validates the upstream before
    /// pushing (plain `git push`, never force) as defense in depth.
    /// Success refreshes (counts go to `(0, 0)`) and shows the
    /// Indonesian notice — appended with the core's summary line when
    /// it is non-empty (usually empty: git writes its summary to
    /// stderr). Failure keeps the panel intact and sets `git_error`.
    fn git_push(&mut self) {
        if !self.git_panel_open {
            return;
        }
        let Some(info) = self.repo_info.clone() else {
            return;
        };
        let Some(status) = self.git_upstream else {
            return;
        };
        if !push_enabled(status) {
            return;
        }
        self.git_notice = None;
        self.git_error = None;
        match push_current(&info.root) {
            Ok(summary) => {
                self.refresh_git_data();
                // A refresh failure wins: never co-display the
                // success notice beside a fresh `git_error`.
                if self.git_error.is_none() {
                    let summary = summary.trim();
                    self.git_notice = Some(if summary.is_empty() {
                        "Push berhasil, ya.".to_string()
                    } else {
                        format!("Push berhasil, ya. {summary}")
                    });
                }
            }
            Err(err) => {
                self.git_error = Some(format!("Push gagal, ya.\nDetail: {err}"));
            }
        }
    }

    /// Builds the include filter for global search when `.gitignore`
    /// must be respected: only when the checkbox is on and the CURRENT
    /// folder is inside a repo (matcher cached per repo root). Hits
    /// outside that repo root are not ignored by the matcher (its
    /// contract: absolute-outside → not ignored), so global search from
    /// `/` respects this repo's gitignore for its files and leaves
    /// everything else untouched.
    fn gitignore_include_filter(&mut self) -> Option<HitFilter> {
        if !self.respect_gitignore {
            return None;
        }
        self.sync_repo();
        let info = self.repo_info.clone()?;
        let matcher = match &self.gitignore_matcher {
            Some((root, matcher)) if *root == info.root => matcher.clone(),
            _ => {
                let matcher = load_ignore_matcher(&info.root);
                self.gitignore_matcher = Some((info.root.clone(), matcher.clone()));
                matcher
            }
        };
        Some(Arc::new(move |path: &Path, is_dir: bool| {
            !matcher.is_ignored(path, is_dir)
        }))
    }

    fn refresh(&mut self) {
        self.status_notice = None;
        self.sync_repo();
        match list_entries(&self.navigator.current, self.show_hidden) {
            Ok(mut entries) => {
                sort_entries(&mut entries, self.sort_key, self.sort_ascending);
                let present: HashSet<PathBuf> =
                    entries.iter().map(|entry| entry.path.clone()).collect();
                prune_selection_state(
                    &mut self.selection,
                    &mut self.selection_anchor,
                    &mut self.cursor,
                    &present,
                );
                self.entries = entries;
                self.error = None;
                self.last_load_error = None;
            }
            Err(err) => {
                self.entries.clear();
                self.clear_selection();
                self.last_load_error = Some(err.clone());
                self.error = Some(err);
            }
        }
        // Every file mutation in this app funnels through `refresh()`,
        // so this also auto-refreshes the Git panel after main-window
        // ops (and after navigation, which calls `refresh()` too).
        if self.git_panel_open && self.repo_info.is_some() {
            self.refresh_git_data();
        }
    }

    /// Startup settings load: resolves the config path once, loads
    /// it, applies it, and records it as both the last-written and
    /// last-attempted snapshot so the first `update()` sync does not
    /// immediately rewrite an identical file. Only called explicitly
    /// from `main.rs` — `Default` never touches the config file.
    pub fn load_persisted_config(&mut self) {
        let path = config_file_path();
        self.load_persisted_config_from(&path);
    }

    /// Path-parameterized [`Self::load_persisted_config`] (tests
    /// pass a temp path; no env mutation). The snapshot/attempted
    /// are taken from `current_persisted_config()` AFTER apply —
    /// not the verbatim loaded config — so a loaded-but-unapplied
    /// value (e.g. a dead `current_path`, unknown enum strings
    /// already normalized by `load_config`) never triggers a
    /// heal write on an unchanged startup, including first launch
    /// (the file is created only after the first real change).
    fn load_persisted_config_from(&mut self, path: &Path) {
        self.config_path = path.to_path_buf();
        let cfg = load_config(path);
        self.apply_persisted_config(&cfg);
        let applied = self.current_persisted_config();
        self.persisted_snapshot = Some(applied.clone());
        self.persisted_attempted = Some(applied);
    }

    /// Applies persisted values to the live fields. A saved
    /// `current_path` that is still a directory becomes the start
    /// folder with a fresh back-stack (`Navigator::new`, matching
    /// fresh-start semantics); a stale/non-directory path keeps the
    /// default home start. Ends with `refresh()` (the same call
    /// `Default` uses for its initial listing) so the restored
    /// folder, hidden-files flag, and sort order take effect now.
    fn apply_persisted_config(&mut self, cfg: &PersistedConfig) {
        self.view_mode = view_mode_from_str(&cfg.view_mode);
        self.sort_key = sort_key_from_str(&cfg.sort_key);
        self.sort_ascending = cfg.sort_ascending;
        self.show_hidden = cfg.show_hidden;
        self.respect_gitignore = cfg.respect_gitignore;
        self.use_pty = cfg.use_pty;
        if let Some(saved) = &cfg.current_path {
            let candidate = PathBuf::from(saved);
            if candidate.is_dir() {
                self.navigator = Navigator::new(candidate);
                self.clear_selection();
                self.path_text = self.navigator.current.display().to_string();
                self.synced_to = self.navigator.current.clone();
            }
        }
        self.refresh();
    }

    /// Builds the config that the live fields currently represent.
    /// A current folder that is no longer a directory (deleted
    /// mid-session) keeps the snapshot's last persisted path instead
    /// of persisting a nonexistent one.
    fn current_persisted_config(&self) -> PersistedConfig {
        let current_path = if self.navigator.current.is_dir() {
            Some(self.navigator.current.display().to_string())
        } else {
            self.persisted_snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.current_path.clone())
        };
        PersistedConfig {
            view_mode: view_mode_to_str(self.view_mode).to_string(),
            sort_key: sort_key_to_str(self.sort_key).to_string(),
            sort_ascending: self.sort_ascending,
            show_hidden: self.show_hidden,
            current_path,
            respect_gitignore: self.respect_gitignore,
            use_pty: self.use_pty,
        }
    }

    /// End-of-`update()` persistence sync (no-op until
    /// `load_persisted_config()` has run). Writes only when the live
    /// config differs from `persisted_snapshot`; a failed write
    /// leaves the snapshot untouched but records the attempt in
    /// `persisted_attempted`, so the next retry happens only once
    /// the config changes again — not every frame. Save errors are
    /// discarded here: persistence is best-effort.
    fn sync_persisted_config(&mut self) {
        let Some(snapshot) = self.persisted_snapshot.clone() else {
            return;
        };
        if self.config_path.as_os_str().is_empty() {
            return;
        }
        let cfg = self.current_persisted_config();
        if cfg == snapshot || self.persisted_attempted.as_ref() == Some(&cfg) {
            return;
        }
        self.persisted_attempted = Some(cfg.clone());
        if save_config(&self.config_path, &cfg).is_ok() {
            self.persisted_snapshot = Some(cfg);
        }
    }

    fn go_to(&mut self, target: PathBuf) {
        // Any navigation closes the trash view (U-H4). Bookmarks,
        // the path field, breadcrumbs and folder opens all funnel
        // through here; toolbar Back/Forward/Up and Backspace-up
        // set it inline where they navigate.
        self.trash_view = false;
        self.exit_global_search();
        self.navigator.navigate_to(target);
        self.clear_selection();
        self.search_text.clear();
        self.refresh();
    }

    /// Clears the main-listing selection, anchor and cursor.
    fn clear_selection(&mut self) {
        self.selection.clear();
        self.selection_anchor = None;
        self.cursor = None;
    }

    /// Derived single "current" item: the cursor entry, when it is
    /// part of the visible listing. For call sites that need the
    /// one focused item (rename, single open fallback).
    fn selected(&self) -> Option<PathBuf> {
        self.cursor.clone()
    }

    fn set_single_selection(&mut self, path: &Path) {
        self.selection.clear();
        self.selection.insert(path.to_path_buf());
        self.selection_anchor = Some(path.to_path_buf());
        self.cursor = Some(path.to_path_buf());
    }

    /// Ctrl/Cmd+click toggle: anchor moves to the clicked item.
    fn toggle_selection(&mut self, path: &Path) {
        self.cursor = Some(path.to_path_buf());
        self.selection_anchor = Some(path.to_path_buf());
        if !self.selection.remove(path) {
            self.selection.insert(path.to_path_buf());
        }
    }

    /// Shift+click / Shift+arrow range: selection becomes the
    /// inclusive range between the anchor and `target` in the
    /// current visible order; the anchor itself does not move.
    fn range_select_to(&mut self, target: &Path, visible_paths: &[PathBuf]) {
        let anchor = self
            .selection_anchor
            .clone()
            .filter(|path| visible_paths.contains(path))
            .unwrap_or_else(|| target.to_path_buf());
        let range = selection_range(visible_paths, &anchor, target);
        if range.is_empty() {
            self.set_single_selection(target);
            return;
        }
        self.selection = range.into_iter().collect();
        self.selection_anchor = Some(anchor);
        self.cursor = Some(target.to_path_buf());
    }

    /// Mouse click selection dispatch (plain / Ctrl-or-Cmd toggle /
    /// Shift range) over the current visible order.
    fn apply_click_selection(
        &mut self,
        path: &Path,
        visible_paths: &[PathBuf],
        toggle: bool,
        shift: bool,
    ) {
        if shift && self.selection_anchor.is_some() {
            self.range_select_to(path, visible_paths);
        } else if toggle {
            self.toggle_selection(path);
        } else {
            self.set_single_selection(path);
        }
    }

    /// Retargets selection/anchor/cursor after a rename of `from`
    /// to `to` (entries that mentioned the old path follow it).
    fn retarget_selection_path(&mut self, from: &Path, to: &Path) {
        if self.selection.remove(from) {
            self.selection.insert(to.to_path_buf());
        }
        if self.selection_anchor.as_deref() == Some(from) {
            self.selection_anchor = Some(to.to_path_buf());
        }
        if self.cursor.as_deref() == Some(from) {
            self.cursor = Some(to.to_path_buf());
        }
    }

    /// Paths of the whole selection in listing order (which is
    /// the visible order whenever no search filter hides entries;
    /// filtered-out selected paths are still included, so
    /// delete/copy act on ALL selected). Falls back to set order
    /// for paths no longer in the listing.
    fn selected_paths_in_visible_order(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = self
            .entries
            .iter()
            .map(|entry| entry.path.clone())
            .filter(|path| self.selection.contains(path))
            .collect();
        if out.len() < self.selection.len() {
            for path in &self.selection {
                if !out.contains(path) {
                    out.push(path.clone());
                }
            }
        }
        out
    }

    /// Entries behind `paths`, looked up in the full listing.
    fn entries_for_paths(&self, paths: &[PathBuf]) -> Vec<Entry> {
        paths
            .iter()
            .filter_map(|path| {
                self.entries
                    .iter()
                    .find(|entry| &entry.path == path)
                    .cloned()
            })
            .collect()
    }

    /// Targets for an entry context-menu action: the whole
    /// selection (visible order) when the clicked entry belongs to
    /// a multi-selection, otherwise just the clicked entry.
    fn context_target_paths(&self, entry: &Entry) -> Vec<PathBuf> {
        if self.selection.len() > 1 && self.selection.contains(&entry.path) {
            self.selected_paths_in_visible_order()
        } else {
            vec![entry.path.clone()]
        }
    }

    fn visible_paths(&self) -> Vec<PathBuf> {
        self.visible_entries()
            .into_iter()
            .map(|entry| entry.path)
            .collect()
    }

    /// Cancels any running global scan, drops its receiver (so no stale
    /// batch can arrive), clears results and turns global mode off.
    fn exit_global_search(&mut self) {
        if let Some(cancel) = &self.search_cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        self.search_rx = None;
        self.search_cancel = None;
        self.search_scanning = false;
        self.search_truncated = false;
        self.search_active = false;
        self.search_used_index = false;
        self.search_results.clear();
        self.global_search = false;
    }

    fn global_results_active(&self) -> bool {
        self.global_search && self.search_active
    }

    fn start_global_search(&mut self) {
        if let Some(cancel) = &self.search_cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        self.search_results.clear();
        self.search_truncated = false;
        let cancel = Arc::new(AtomicBool::new(false));
        let include_filter = self.gitignore_include_filter();
        // Cache policy: a fresh-enough index (exists and younger than
        // INDEX_CACHE_MAX_AGE_SECS) serves this search near-instantly;
        // otherwise stream live results as before AND kick off a
        // background build (unless one is already running) so the
        // NEXT search can use the index. The build never blocks or
        // delays the live walk. Cold start does no index I/O at all:
        // a missing/stale cache is only built here, at first search.
        let cache_path = index_cache_path();
        if cache_path.exists() && !index_is_stale(&cache_path, INDEX_CACHE_MAX_AGE_SECS) {
            self.search_rx = Some(search_indexed_filtered(
                &cache_path,
                Path::new("/"),
                self.search_text.clone(),
                cancel.clone(),
                include_filter,
            ));
            self.search_used_index = true;
        } else {
            self.search_rx = Some(start_search_filtered(
                PathBuf::from("/"),
                self.search_text.clone(),
                cancel.clone(),
                include_filter,
            ));
            self.search_used_index = false;
            self.start_index_build(&cache_path);
        }
        self.search_cancel = Some(cancel);
        self.search_scanning = true;
        self.search_active = true;
    }

    fn stop_global_search(&mut self) {
        if let Some(cancel) = &self.search_cancel {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Drains pending batches from the current receiver without blocking.
    /// Batches from a superseded search cannot arrive: starting a new
    /// search (or exiting global mode) drops the old receiver, and only
    /// the current receiver is ever drained here.
    fn poll_search(&mut self, ctx: &egui::Context) {
        if !self.search_scanning {
            return;
        }
        let mut done_truncated: Option<bool> = None;
        let mut disconnected = false;
        if let Some(rx) = &self.search_rx {
            loop {
                match rx.try_recv() {
                    Ok(SearchBatch::Hits(batch)) => {
                        self.search_results.extend(batch);
                    }
                    Ok(SearchBatch::Done { truncated }) => {
                        done_truncated = Some(truncated);
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if done_truncated.is_some() || disconnected {
            self.search_scanning = false;
            if let Some(truncated) = done_truncated {
                self.search_truncated = truncated;
            }
            self.search_rx = None;
            self.search_cancel = None;
        }
        if self.search_scanning {
            // Throttled, not immediate: an unconditional repaint here
            // would spin the frame loop (rebuilding every result row
            // each frame) and compete with the scan thread. Input
            // events still cause immediate repaints, so Stop stays
            // responsive during long scans.
            ctx.request_repaint_after(SEARCH_REPAINT_INTERVAL);
        }
    }

    /// Cheap per-frame drain of the background index build while one
    /// runs: events are discarded (the build sends no `Hits`, only
    /// `Done`); `Done`/disconnect clears the build state so the next
    /// stale-cache search may spawn a fresh build and the status-bar
    /// suffix drops. No repaint is requested here on its own — while
    /// a live search scans, `poll_search` already keeps the throttled
    /// repaint loop going.
    fn poll_index_build(&mut self) {
        if self.index_build_rx.is_none() {
            return;
        }
        let mut finished = false;
        if let Some(rx) = &self.index_build_rx {
            loop {
                match rx.try_recv() {
                    Ok(SearchBatch::Done { .. }) => {
                        finished = true;
                        break;
                    }
                    Ok(SearchBatch::Hits(_)) => continue,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        finished = true;
                        break;
                    }
                }
            }
        }
        if finished {
            self.index_build = None;
            self.index_build_rx = None;
        }
    }

    /// Spawn the background filename-index build unless one is
    /// already running (search-time stale-cache path only, so the
    /// token/`index_build` dedupe holds across searches).
    fn start_index_build(&mut self, cache_path: &Path) {
        if self.index_build.is_some() {
            return;
        }
        let build_cancel = Arc::new(AtomicBool::new(false));
        self.index_build_rx = Some(build_index(
            cache_path,
            Path::new("/"),
            build_cancel.clone(),
        ));
        self.index_build = Some(build_cancel);
    }

    /// Status-bar suffix for the current global search: which path
    /// served it (cached index vs live walk still building one).
    fn global_search_index_suffix(&self) -> &'static str {
        if self.search_used_index {
            " (cached index)"
        } else if self.index_build.is_some() {
            " (building index\u{2026})"
        } else {
            ""
        }
    }

    fn open_file_path(&mut self, path: &Path) {
        if reader_kind_for_open(path) != ReaderKind::Unsupported {
            self.reader_request = Some(path.to_path_buf());
        } else if let Err(err) = opener::open(path) {
            self.error = Some(format!("tidak bisa membuka {}: {err}", path.display()));
        }
    }

    fn open_entry(&mut self, entry: &Entry) {
        if entry.is_dir {
            let target = entry.path.clone();
            self.go_to(target);
        } else {
            self.open_file_path(&entry.path);
        }
    }

    fn open_hit(&mut self, hit: &SearchHit) {
        if hit.is_dir {
            let target = hit.path.clone();
            self.go_to(target);
        } else {
            self.open_file_path(&hit.path);
        }
    }

    fn toggle_sort(&mut self, key: SortKey) {
        if self.sort_key == key {
            self.sort_ascending = !self.sort_ascending;
        } else {
            self.sort_key = key;
            self.sort_ascending = true;
        }
        sort_entries(&mut self.entries, self.sort_key, self.sort_ascending);
    }

    fn sort_label(&self, label: &str, key: SortKey) -> String {
        if self.sort_key == key {
            if self.sort_ascending {
                format!("{label} \u{2191}")
            } else {
                format!("{label} \u{2193}")
            }
        } else {
            label.to_string()
        }
    }

    /// Active Reader session, if any tab is open.
    fn reader(&self) -> Option<&ReaderState> {
        self.sessions.get(self.active_session)
    }

    fn reader_mut(&mut self) -> Option<&mut ReaderState> {
        self.sessions.get_mut(self.active_session)
    }

    /// `true` when any open session (active or background) is dirty.
    fn any_session_dirty(&self) -> bool {
        sessions_any_dirty(&self.sessions)
    }

    /// App-quit guard (Decision 9, extended to the main window):
    /// closing the main window / OS quit while a dirty reader is
    /// open in the Reader cancels the close and arms the
    /// Reader's dirty confirmation with `quit_after_reader_confirm`, so
    /// its Save & Close saves then exits, Discard exits without saving,
    /// and Batal stays with edits intact. Repeated close requests while
    /// dirty keep being cancelled. With no dirty reader, the close is
    /// untouched and the app exits immediately as before.
    fn handle_app_close_request(&mut self, ctx: &egui::Context) {
        if !ctx.input(|input| input.viewport().close_requested()) {
            return;
        }
        // Commit any pending spreadsheet drafts first, so a
        // draft-only edit counts as dirty for the quit guard below
        // instead of being silently discarded on exit.
        if let Some(state) = self.reader_mut() {
            commit_reader_draft(state);
        }
        if reader_blocks_app_close(&self.sessions) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.quit_after_reader_confirm = true;
            if let Some(state) = self.reader_mut() {
                reader_set_confirm_close(state, true);
            }
        } else {
            // Not dirty: the app really exits now, so stop any run
            // (and the shell session) first — dropping the handle
            // alone would orphan the child process (the runner core
            // only kills on `stop()`).
            self.stop_run();
            self.stop_shell();
        }
    }

    /// Stop the active run (if any) and drop its UI state.
    /// Capture for the run panel (if active) is released here;
    /// the direct `stop_run_ui` sites inside `show_reader` are
    /// backstopped by the dead-target check in
    /// `forward_terminal_capture` (and by nothing ever reusing a
    /// captured target across a fresh run — see the run-start
    /// clear in `show_reader`).
    fn stop_run(&mut self) {
        stop_run_ui(&mut self.run_state);
        if self.terminal_capture == Some(TerminalTarget::Run) {
            self.terminal_capture = None;
        }
    }

    /// Stop the shell session (if any) and drop its UI state.
    /// Capture for the shell panel (if active) is released here.
    fn stop_shell(&mut self) {
        stop_shell_ui(&mut self.shell_state);
        if self.terminal_capture == Some(TerminalTarget::Shell) {
            self.terminal_capture = None;
        }
    }

    /// Spawn the shell session if none exists (first open / reopen
    /// after a stop); an existing session is kept as-is. The PTY
    /// starts at 120×32 and is resized to the measured panel size
    /// by the per-frame bucket retry in `show_shell_panel`.
    fn ensure_shell_state(&mut self) {
        if self.shell_state.is_some() {
            return;
        }
        let cwd = absolutize(&self.navigator.current);
        let program = crate::runner::shell_program_from(std::env::var("SHELL").ok().as_deref());
        let program_label = Path::new(&program)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| program.clone());
        let run = match crate::runner::start_shell_pty(&cwd, 120, 32) {
            Ok(handle) => RunUiState {
                handle: Some(handle),
                lines: Vec::new(),
                running: true,
                status: None,
                failed: false,
                output_changed: false,
                input_draft: String::new(),
                stdin_closed: false,
                run_used_pty: true,
                run_cwd: cwd.clone(),
                pty_size: (120, 32),
            },
            Err(err) => {
                let mut failed = failed_run_ui(&format_run_start_error(&err));
                failed.run_used_pty = true;
                failed.run_cwd = cwd.clone();
                failed
            }
        };
        self.shell_state = Some(ShellUiState {
            run,
            cwd_label: cwd,
            program_label,
            pty_size: (120, 32),
        });
    }

    /// U-G3 capture forwarding, run at the very top of `update()`,
    /// BEFORE `handle_keyboard`. Frame order: egui hands out one
    /// input snapshot per frame and `key_pressed()` reads it
    /// without consuming, so forwarding cannot "eat" events from
    /// the shortcut handlers — suppression instead rides the
    /// previous-frame pattern: the capture state at frame entry
    /// (set last frame by an output-area press during render, or
    /// cleared below) is passed to `handle_keyboard`, which ORs
    /// it into the same suppression chain as the input-focus
    /// flags. A click this frame therefore captures from the
    /// NEXT frame, exactly like the focus flags.
    ///
    /// Per event: `Text(s)` forwards `s.as_bytes()` verbatim in
    /// one `write_raw` (a multi-char paste is one write);
    /// `Key{pressed:true}` forwards `key_to_bytes` when it maps
    /// (releases ignored; key repeat arrives as repeated
    /// pressed events and forwards each, terminal-like; plain
    /// letters/digits map to `None` so the `Text` path is the
    /// only sender and nothing double-sends). Escape forwards as
    /// the ESC byte — capture exits via an outside press or the
    /// header chip, never via Escape. Errors (the child finished
    /// between frames) are ignored silently; a dead target
    /// clears capture outright (this backstops every stop site,
    /// including the direct `stop_run_ui` calls in `show_reader`
    /// and terminal `Finished`/`Failed` events landing in
    /// `poll_run_ui` during render).
    ///
    /// Works for piped runs too (`write_raw` is verbatim on a
    /// pipe): note Ctrl+C (0x03) to a piped child does nothing —
    /// there is no line discipline to turn it into SIGINT; TUIs
    /// and signal keys need the PTY run/shell.
    fn forward_terminal_capture(&mut self, ctx: &egui::Context) {
        let Some(target) = self.terminal_capture else {
            return;
        };
        let handle = match target {
            TerminalTarget::Run => self
                .run_state
                .as_ref()
                .filter(|run| run.running)
                .and_then(|run| run.handle.as_ref())
                .filter(|handle| handle.is_running()),
            TerminalTarget::Shell => self
                .shell_state
                .as_ref()
                .filter(|shell| shell.run.running)
                .and_then(|shell| shell.run.handle.as_ref())
                .filter(|handle| handle.is_running()),
        };
        let Some(handle) = handle else {
            self.terminal_capture = None;
            return;
        };
        let rect = match target {
            TerminalTarget::Run => self.run_output_rect,
            TerminalTarget::Shell => self.shell_output_rect,
        };
        // Exit before forwarding this frame: a primary press
        // outside the captured panel's stored rect (including
        // the stdin row below it, which then takes focus during
        // render as the line-input fallback).
        let pressed_outside = ctx.input(|input| {
            input.pointer.primary_pressed()
                && match (rect, input.pointer.interact_pos()) {
                    (Some(rect), Some(pos)) => !rect.contains(pos),
                    (Some(_), None) => false,
                    (None, _) => true,
                }
        });
        if pressed_outside {
            self.terminal_capture = None;
            return;
        }
        // Double-send guard: surrender egui focus from whichever
        // widget holds it, on EVERY captured frame, before
        // forwarding. Without this a still-focused TextEdit would
        // process the same keystrokes during render (egui's
        // SurrenderFocusOn::Clicks only saves ordinary
        // click-release entries — press-drag-out/long-press entry
        // has no qualifying click, and a compile-error-line click
        // re-requests editor focus via `place_editor_cursor`).
        // Frame order in `update()` is forwarding (here,
        // pre-render) → renders (a render-phase widget such as the
        // editor may request focus again) → next frame forwarding
        // surrenders before that widget's render-phase event
        // processing, so capture always wins the keystrokes.
        if let Some(id) = ctx.memory(|m| m.focused()) {
            ctx.memory_mut(|m| m.surrender_focus(id));
        }
        let events = ctx.input(|input| input.events.clone());
        for event in &events {
            match event {
                egui::Event::Text(text) if !text.is_empty() => {
                    let _ = handle.write_raw(text.as_bytes());
                }
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    if let Some(bytes) = key_to_bytes(*key, modifiers) {
                        let _ = handle.write_raw(&bytes);
                    }
                }
                _ => {}
            }
        }
    }

    fn handle_keyboard(&mut self, ctx: &egui::Context, capture_active: bool) {
        #[allow(clippy::type_complexity)]
        let (
            ctrl_l,
            ctrl_f,
            ctrl_h,
            backspace,
            delete,
            key_up,
            key_down,
            key_left,
            key_right,
            key_home,
            key_end,
            key_page_up,
            key_page_down,
            key_enter,
            key_space,
            key_f2,
            ctrl_a,
            ctrl_c,
            ctrl_x,
            ctrl_v,
            ctrl_shift_n,
            shift_held,
            text_events,
        ) = ctx.input(|input| {
            let m = input.modifiers;
            let cmd = m.ctrl || m.command;
            (
                cmd && input.key_pressed(egui::Key::L),
                // Plain Ctrl+F only: Ctrl+Shift+F is the Reader Text
                // find bar's toggle (handled in the Text arm), and
                // must not also trigger the main-window file search.
                cmd && !m.shift && input.key_pressed(egui::Key::F),
                cmd && input.key_pressed(egui::Key::H),
                input.key_pressed(egui::Key::Backspace),
                input.key_pressed(egui::Key::Delete),
                input.key_pressed(egui::Key::ArrowUp),
                input.key_pressed(egui::Key::ArrowDown),
                input.key_pressed(egui::Key::ArrowLeft),
                input.key_pressed(egui::Key::ArrowRight),
                input.key_pressed(egui::Key::Home),
                input.key_pressed(egui::Key::End),
                input.key_pressed(egui::Key::PageUp),
                input.key_pressed(egui::Key::PageDown),
                input.key_pressed(egui::Key::Enter),
                input.key_pressed(egui::Key::Space),
                input.key_pressed(egui::Key::F2),
                cmd && !m.shift && !m.alt && input.key_pressed(egui::Key::A),
                cmd && !m.shift && !m.alt && input.key_pressed(egui::Key::C),
                cmd && !m.shift && !m.alt && input.key_pressed(egui::Key::X),
                cmd && !m.shift && !m.alt && input.key_pressed(egui::Key::V),
                cmd && m.shift && input.key_pressed(egui::Key::N),
                m.shift,
                input
                    .events
                    .iter()
                    .filter_map(|event| match event {
                        egui::Event::Text(text) if !m.ctrl && !m.alt && !m.command => {
                            Some(text.clone())
                        }
                        _ => None,
                    })
                    .collect::<Vec<String>>(),
            )
        });
        // Pdf has no editing flag: its page-jump field focus is
        // captured into `reader_has_focus` during render (same
        // previous-frame pattern), so including Pdf here suppresses
        // list keys/type-ahead while the jump field is focused.
        let reader_focus = self.reader_has_focus
            && matches!(
                self.reader(),
                Some(ReaderState::Text { editing: true, .. })
                    | Some(ReaderState::Mermaid { editing: true, .. })
                    | Some(ReaderState::Docx { editing: true, .. })
                    | Some(ReaderState::Csv { .. })
                    | Some(ReaderState::Xlsx { .. })
                    | Some(ReaderState::Pdf { .. })
            );
        // Typing in the run panel's stdin row must not trigger the
        // global shortcuts below (same previous-frame guard as the
        // path/search/reader fields). Ctrl+S intentionally keeps
        // working there: its handler lives in the Text reader arm
        // and saving the code buffer while answering a prompt is
        // desirable; only the handlers here are suppressed.
        let run_input_focus = self.run_input_has_focus
            && self
                .run_state
                .as_ref()
                .is_some_and(|run| stdin_submit_allowed(run.running, run.stdin_closed));
        // The shell panel's stdin row shares the same suppression
        // (combined into one flag for all handlers below).
        let run_input_focus = run_input_focus
            || (self.shell_input_has_focus
                && self.shell_state.as_ref().is_some_and(|shell| {
                    stdin_submit_allowed(shell.run.running, shell.run.stdin_closed)
                }));
        // The Text find/replace fields share the same suppression
        // (previous-frame flag + the bar actually open in edit mode).
        let run_input_focus = run_input_focus
            || (self.find_has_focus
                && matches!(
                    self.reader(),
                    Some(ReaderState::Text {
                        editing: true,
                        find_bar_open: true,
                        ..
                    })
                ));
        // The Git panel's commit-message field shares the same
        // suppression (previous-frame flag; the panel render resets
        // it whenever the field is not drawn).
        let run_input_focus = run_input_focus
            || (self.git_commit_has_focus && self.git_panel_open && self.repo_info.is_some());
        // U-G3 capture (previous-frame state passed in by
        // `update`, captured before this frame's forwarding may
        // have cleared it): every shortcut below stays inert
        // while keystrokes belong to the captured terminal.
        let run_input_focus = run_input_focus || capture_active;
        if ctrl_l && !reader_focus && !run_input_focus {
            self.path_focus = true;
            // Select-all rides along: consumed in `show_toolbar`
            // once the field actually has focus (same frame the
            // focus request lands; selection paints next frame).
            self.path_select_all_pending = true;
        }
        if ctrl_f && !reader_focus && !run_input_focus {
            self.search_focus = true;
        }
        if ctrl_h && !reader_focus && !run_input_focus {
            self.show_hidden = !self.show_hidden;
            self.refresh();
        }
        if backspace
            && !self.trash_view
            && !self.path_has_focus
            && !self.search_has_focus
            && !reader_focus
            && !run_input_focus
            && !matches!(
                self.pending_op,
                Some(PendingOp::NamePrompt { .. }) | Some(PendingOp::CopyMoveTo { .. })
            )
        {
            if self.navigator.current.parent().is_some() {
                if self.navigator.go_up() {
                    self.trash_view = false;
                    self.exit_global_search();
                    self.clear_selection();
                    self.search_text.clear();
                    self.refresh();
                }
            }
        }
        if delete
            && !self.trash_view
            && !self.path_has_focus
            && !self.search_has_focus
            && !reader_focus
            && !run_input_focus
            && self.pending_op.is_none()
            && !self.global_results_active()
        {
            let targets = self.selected_paths_in_visible_order();
            if !targets.is_empty() {
                self.trash_paths(&targets);
            }
        }
        // Main-listing keyboard navigation + shortcuts. Active only
        // when no text field is focused (previous-frame flags:
        // path/search + the combined reader/run/shell/find/git/commit
        // chain above), no dialog is pending, and global search
        // results (single-select, out of scope) are not showing.
        // Left/Right do nothing in list view (grid only); Backspace
        // keeps its up-folder behavior above.
        let list_keys_active = !self.trash_view
            && !self.path_has_focus
            && !self.search_has_focus
            && !reader_focus
            && !run_input_focus
            && self.pending_op.is_none()
            && !self.global_results_active();
        // Trash-view keys (U-H4): only Up/Down (move the trash
        // cursor, plain collapses selection to it / Shift extends
        // the range) and Ctrl+A (select all). No Enter/Space in
        // trash, so `row_focus_ids` exemption never applies here.
        if self.trash_view
            && !self.path_has_focus
            && !self.search_has_focus
            && !reader_focus
            && !run_input_focus
            && self.pending_op.is_none()
        {
            let order = self.trash_info_paths();
            if !order.is_empty() {
                if ctrl_a {
                    self.trash_selection = order.iter().cloned().collect();
                    if self
                        .trash_anchor
                        .as_ref()
                        .is_none_or(|anchor| !order.contains(anchor))
                    {
                        self.trash_anchor = order.first().cloned();
                    }
                    if self
                        .trash_cursor
                        .as_ref()
                        .is_none_or(|cursor| !order.contains(cursor))
                    {
                        self.trash_cursor = order.first().cloned();
                    }
                } else if key_up || key_down {
                    let current = self
                        .trash_cursor
                        .as_ref()
                        .and_then(|cursor| order.iter().position(|info| info == cursor));
                    let delta = if key_down { 1 } else { -1 };
                    if let Some(next) = clamped_move_index(current, delta, order.len()) {
                        self.trash_scroll_pending = true;
                        let target = order[next].clone();
                        if shift_held {
                            if self.trash_anchor.is_none() {
                                self.trash_anchor = current
                                    .map(|idx| order[idx].clone())
                                    .or_else(|| Some(target.clone()));
                            }
                            let anchor =
                                self.trash_anchor.clone().unwrap_or_else(|| target.clone());
                            let range = selection_range(&order, &anchor, &target);
                            if !range.is_empty() {
                                self.trash_selection = range.into_iter().collect();
                            }
                            self.trash_cursor = Some(target);
                        } else {
                            self.set_single_trash_selection(&target);
                        }
                    }
                }
            }
        }
        // Enter/Space double-trigger guard: egui also activates a
        // keyboard-focused button (toolbar/dialog) on Enter/Space
        // during the render pass, after this pre-render handler.
        // Suppress the LIST Enter/Space actions whenever a widget
        // currently has focus, EXCEPT when that focused id is any
        // listing row/card rendered last frame (`row_focus_ids`,
        // rebuilt each list/grid/search render; read here
        // pre-render so it is the previous frame's set) — rows/cards
        // activate nothing themselves. (Mouse clicks here are
        // unaffected: rows don't retain focus in egui 0.33, so a
        // clicked row's Enter still opens the selection as intended
        // via this same exemption when it does hold focus.)
        // Arrows/type-ahead are unaffected here (text fields are
        // already covered by the flags above).
        let focused_id = ctx.memory(|memory| memory.focused());
        let focused_is_listing = focused_id.is_some_and(|id| self.row_focus_ids.contains(&id));
        let suppress_activation = focused_id.is_some() && !focused_is_listing;
        if list_keys_active {
            if ctrl_shift_n {
                self.name_prompt_error = None;
                self.pending_op = Some(PendingOp::NamePrompt {
                    mode: NamePromptMode::NewFolder {
                        dest_dir: self.navigator.current.clone(),
                    },
                    text: String::new(),
                });
            } else if ctrl_a {
                let visible = self.visible_paths();
                if !visible.is_empty() {
                    self.selection = visible.iter().cloned().collect();
                    if self
                        .selection_anchor
                        .as_ref()
                        .is_none_or(|anchor| !visible.contains(anchor))
                    {
                        self.selection_anchor = visible.first().cloned();
                    }
                    if self
                        .cursor
                        .as_ref()
                        .is_none_or(|cursor| !visible.contains(cursor))
                    {
                        self.cursor = visible.first().cloned();
                    }
                }
            } else if ctrl_c || ctrl_x {
                let targets = self.clipboard_targets();
                if !targets.is_empty() {
                    self.set_clipboard(targets, ctrl_x);
                }
            } else if ctrl_v {
                self.request_paste();
            } else if key_f2 {
                // Rename acts on the cursor item alone, even when
                // several items are selected.
                if let Some(entry) = self.cursor_entry().cloned() {
                    self.name_prompt_error = None;
                    self.pending_op = Some(PendingOp::NamePrompt {
                        mode: NamePromptMode::Rename {
                            from: entry.path.clone(),
                        },
                        text: entry.name.clone(),
                    });
                }
            } else if key_enter && !suppress_activation {
                self.open_selection(ctx);
            } else if key_space && !suppress_activation {
                if let Some(cursor) = self.cursor.clone() {
                    if self.selection.contains(&cursor) {
                        self.selection.remove(&cursor);
                    } else {
                        self.selection.insert(cursor.clone());
                        self.selection_anchor = Some(cursor);
                    }
                }
            } else if key_down {
                if let Some(delta) = arrow_delta(
                    self.view_mode == ViewMode::Grid,
                    self.grid_cols,
                    egui::Key::ArrowDown,
                ) {
                    self.move_cursor_by(delta, shift_held);
                }
            } else if key_up {
                if let Some(delta) = arrow_delta(
                    self.view_mode == ViewMode::Grid,
                    self.grid_cols,
                    egui::Key::ArrowUp,
                ) {
                    self.move_cursor_by(delta, shift_held);
                }
            } else if key_left {
                if let Some(delta) = arrow_delta(
                    self.view_mode == ViewMode::Grid,
                    self.grid_cols,
                    egui::Key::ArrowLeft,
                ) {
                    self.move_cursor_by(delta, shift_held);
                }
            } else if key_right {
                if let Some(delta) = arrow_delta(
                    self.view_mode == ViewMode::Grid,
                    self.grid_cols,
                    egui::Key::ArrowRight,
                ) {
                    self.move_cursor_by(delta, shift_held);
                }
            } else if key_home {
                self.move_cursor_to(0, shift_held);
            } else if key_end {
                let count = self.visible_paths().len();
                if count > 0 {
                    self.move_cursor_to(count - 1, shift_held);
                }
            } else if key_page_up {
                let step = self.page_step() as isize;
                self.move_cursor_by(-step, shift_held);
            } else if key_page_down {
                let step = self.page_step() as isize;
                self.move_cursor_by(step, shift_held);
            } else {
                self.apply_typeahead(&text_events);
            }
        }
    }

    fn cursor_entry(&self) -> Option<&Entry> {
        let cursor = self.cursor.as_ref()?;
        self.entries.iter().find(|entry| &entry.path == cursor)
    }

    fn page_step(&self) -> usize {
        let rows = self.page_rows.max(1);
        if self.view_mode == ViewMode::Grid {
            rows * self.grid_cols.max(1)
        } else {
            rows
        }
    }

    /// Moves the cursor by `delta` in visible order (clamped, no
    /// wrap). With `extend`, the selection becomes the range from
    /// the anchor to the new cursor; otherwise it collapses to the
    /// cursor. From no cursor: positive delta lands on the first
    /// entry, negative on the last.
    fn move_cursor_by(&mut self, delta: isize, extend: bool) {
        let visible = self.visible_paths();
        if visible.is_empty() {
            return;
        }
        let current = self
            .cursor
            .as_ref()
            .and_then(|cursor| visible.iter().position(|path| path == cursor));
        let Some(next) = clamped_move_index(current, delta, visible.len()) else {
            return;
        };
        self.move_cursor_to_index(next, &visible, extend, current);
    }

    fn move_cursor_to(&mut self, index: usize, extend: bool) {
        let visible = self.visible_paths();
        if index >= visible.len() {
            return;
        }
        let current = self
            .cursor
            .as_ref()
            .and_then(|cursor| visible.iter().position(|path| path == cursor));
        self.move_cursor_to_index(index, &visible, extend, current);
    }

    fn move_cursor_to_index(
        &mut self,
        index: usize,
        visible: &[PathBuf],
        extend: bool,
        current: Option<usize>,
    ) {
        let target = visible[index].clone();
        // Keyboard movement (this helper is keyboard-only): ask
        // the next list/grid render to scroll the cursor into view.
        self.cursor_scroll_pending = true;
        if extend {
            if self.selection_anchor.is_none() {
                self.selection_anchor = current
                    .map(|idx| visible[idx].clone())
                    .or_else(|| self.cursor.clone())
                    .or_else(|| Some(target.clone()));
            }
            self.range_select_to(&target, visible);
        } else {
            self.set_single_selection(&target);
        }
    }

    /// Enter dispatch: a single target keeps the existing
    /// `open_entry` behavior. For a multi-selection, files are
    /// opened first (in visible order; Reader-supported files open
    /// as tabs via `open_reader`, respecting the 20-session cap
    /// with the existing Indonesian error dialog), then navigation
    /// goes to the first directory in visible order.
    fn open_selection(&mut self, ctx: &egui::Context) {
        let targets = if self.selection.is_empty() {
            self.cursor.clone().into_iter().collect()
        } else {
            self.selected_paths_in_visible_order()
        };
        if targets.len() == 1 {
            if let Some(entry) = self
                .entries
                .iter()
                .find(|entry| entry.path == targets[0])
                .cloned()
            {
                self.open_entry(&entry);
            }
            return;
        }
        let entries = self.entries_for_paths(&targets);
        let first_dir = entries
            .iter()
            .find(|entry| entry.is_dir)
            .map(|e| e.path.clone());
        for entry in &entries {
            if !entry.is_dir {
                self.open_file_multi(ctx, &entry.path);
            }
        }
        if let Some(dir) = first_dir {
            self.go_to(dir);
        }
    }

    /// Multi-open for one file: Reader-supported kinds open as a
    /// tab directly (each `open_reader` call is honored until the
    /// session cap, which raises the existing error dialog);
    /// unsupported kinds fall back to the OS opener like the
    /// single-open path.
    fn open_file_multi(&mut self, ctx: &egui::Context, path: &Path) {
        if reader_kind_for_open(path) != ReaderKind::Unsupported {
            self.open_reader(ctx, path.to_path_buf());
        } else if let Err(err) = opener::open(path) {
            self.error = Some(format!("tidak bisa membuka {}: {err}", path.display()));
        }
    }

    /// Copy/cut targets: the whole selection, or the cursor item
    /// when the selection is empty (cursor toggled off).
    fn clipboard_targets(&self) -> Vec<PathBuf> {
        let selected = self.selected_paths_in_visible_order();
        if !selected.is_empty() {
            selected
        } else {
            self.cursor.clone().into_iter().collect()
        }
    }

    /// Sets the internal clipboard and mirrors it to the OS
    /// clipboard (best effort, never blocks the UI).
    fn set_clipboard(&mut self, paths: Vec<PathBuf>, cut: bool) {
        self.clipboard = Some((paths.clone(), cut));
        write_os_clipboard(&paths, cut);
    }

    /// Type-ahead: printable Text events (no ctrl/alt/command)
    /// accumulate a prefix (reset after a 1s gap); the next match
    /// after the current cursor (wrapping) becomes the single
    /// selection. Whitespace-only text (the Space key's Text event)
    /// is skipped so Space-toggle typing does not poison the prefix.
    fn apply_typeahead(&mut self, text_events: &[String]) {
        let now = Instant::now();
        let mut prefix = match self.typeahead_last {
            Some(last) if now.duration_since(last) <= Duration::from_secs(1) => {
                self.typeahead_prefix.clone()
            }
            _ => String::new(),
        };
        let mut changed = false;
        for text in text_events {
            for ch in text.chars() {
                if ch.is_control() || (ch.is_whitespace() && prefix.is_empty()) {
                    continue;
                }
                if ch == ' ' && !prefix.is_empty() {
                    continue;
                }
                prefix.push(ch);
                changed = true;
            }
        }
        if !changed {
            return;
        }
        self.typeahead_last = Some(now);
        self.typeahead_prefix = prefix.clone();
        let visible = self.visible_entries();
        if visible.is_empty() {
            return;
        }
        let names: Vec<String> = visible.iter().map(|entry| entry.name.clone()).collect();
        let after = self
            .cursor
            .as_ref()
            .and_then(|cursor| visible.iter().position(|entry| &entry.path == cursor));
        if let Some(idx) = typeahead_match(&names, &prefix.to_lowercase(), after) {
            let path = visible[idx].path.clone();
            self.set_single_selection(&path);
            self.cursor_scroll_pending = true;
        }
    }

    fn show_toolbar(&mut self, ui: &mut egui::Ui) {
        // Single stable row, never rewrapped by path length: the
        // whole row lives in one horizontal ScrollArea (the chosen
        // narrow-width strategy — flex fields keep their computed
        // widths via `add_sized`, fixed controls keep natural sizes,
        // and anything past the right edge stays on this row,
        // reachable by scrolling the row itself). There is no
        // window minimum size (`eframe::NativeOptions::default()` in
        // `main.rs` sets none), so at extreme widths the row simply
        // scrolls instead of reflowing checkboxes/buttons to a
        // second row. Flex widths are computed from the REMAINING
        // width (outer width minus the measured fixed controls and
        // gaps — percentages of the total width alone would overflow
        // by that fixed ~950px on narrow windows): breadcrumbs
        // (80..400px, internally scrollable with the tail pinned),
        // the path field (min 140px) and search (min 110px) share
        // what's left (`flex_widths`); below the sum of the mins the
        // mins win and the row scrolls. The Search/Stop buttons that
        // appear in global mode sit at the very end of the row, so
        // they appear/disappear in place without shifting anything
        // else.
        let outer_width = ui.available_width();
        let fixed_w = toolbar_fixed_width(
            ui,
            self.repo_info.is_some(),
            self.global_search,
            self.search_scanning,
        );
        let (crumbs_w, path_w, search_w) = flex_widths(outer_width - fixed_w);
        let field_h = 30.0;
        egui::ScrollArea::horizontal()
            .id_salt("toolbar-row")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if ui.button("Back").clicked() {
                        if self.navigator.go_back() {
                            self.trash_view = false;
                            self.exit_global_search();
                            self.clear_selection();
                            self.search_text.clear();
                            self.refresh();
                        }
                    }
                    if ui.button("Forward").clicked() {
                        if self.navigator.go_forward() {
                            self.trash_view = false;
                            self.exit_global_search();
                            self.clear_selection();
                            self.search_text.clear();
                            self.refresh();
                        }
                    }
                    if ui.button("Up").clicked() {
                        if self.navigator.go_up() {
                            self.trash_view = false;
                            self.exit_global_search();
                            self.clear_selection();
                            self.search_text.clear();
                            self.refresh();
                        }
                    }

                    // Breadcrumbs in a bounded share of the row: internally
                    // horizontally scrollable, pinned to the tail (current
                    // folder) via `stick_to_right`, scrollbar shown only
                    // when the chips overflow. The chips coexist with the
                    // editable path field on purpose (click a segment to
                    // jump, or type a whole path).
                    ui.allocate_ui_with_layout(
                        egui::vec2(crumbs_w, field_h),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            egui::ScrollArea::horizontal()
                        .id_salt("toolbar-breadcrumbs")
                        .max_width(crumbs_w)
                        .stick_to_right(true)
                        .scroll_bar_visibility(
                            egui::containers::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                        )
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                self.show_breadcrumbs(ui);
                            });
                        });
                        },
                    );

                    // Editable path field; Enter commits. Gaining focus —
                    // by click or by Ctrl+L — selects all existing text, so
                    // typing replaces the whole path instead of inserting
                    // mid-path. The selection is stored under the field's
                    // stable id after the widget was drawn, so it takes
                    // effect next frame, before the next keystroke lands.
                    let path_response = ui.add_sized(
                        [path_w, field_h],
                        egui::TextEdit::singleline(&mut self.path_text)
                            .id(egui::Id::new(PATH_EDITOR_ID))
                            .hint_text("/")
                            .desired_width(path_w),
                    );
                    let focus_requested = self.path_focus;
                    if focus_requested {
                        path_response.request_focus();
                        self.path_focus = false;
                    }
                    if path_response.has_focus() && !self.path_has_focus {
                        self.path_select_all_pending = true;
                    }
                    if self.path_select_all_pending
                        && (path_response.has_focus() || focus_requested)
                    {
                        select_all_text_edit(
                            ui.ctx(),
                            egui::Id::new(PATH_EDITOR_ID),
                            &self.path_text.clone(),
                        );
                        self.path_select_all_pending = false;
                    }
                    self.path_has_focus = path_response.has_focus() || focus_requested;
                    if path_response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        self.commit_path();
                    } else if path_response.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Escape))
                    {
                        // Esc surrenders focus (egui default); cancel the
                        // edit by restoring the current path text. Other
                        // lost-focus paths keep their existing behavior.
                        self.path_text = self.navigator.current.display().to_string();
                        self.synced_to = self.navigator.current.clone();
                    }

                    if ui.button("Refresh").clicked() {
                        self.refresh();
                    }
                    if self.repo_info.is_some() {
                        let toggled = ui.selectable_label(self.git_panel_open, "Git").clicked();
                        if toggled {
                            self.git_panel_open = !self.git_panel_open;
                            if self.git_panel_open {
                                self.sync_repo();
                                self.refresh_git_data();
                            } else {
                                self.git_commit_has_focus = false;
                            }
                        }
                    }
                    // Terminal toggle is always visible (the shell works in
                    // any folder, repo or not). Opening spawns the session
                    // (or keeps a live one); closing the panel ends it.
                    {
                        let toggled = ui
                            .selectable_label(self.shell_panel_open, "Terminal")
                            .clicked();
                        if toggled {
                            if self.shell_panel_open {
                                self.shell_panel_open = false;
                                self.shell_input_has_focus = false;
                                self.stop_shell();
                            } else {
                                self.shell_panel_open = true;
                                self.ensure_shell_state();
                            }
                        }
                    }
                    if ui.button("New Folder").clicked() {
                        self.name_prompt_error = None;
                        self.pending_op = Some(PendingOp::NamePrompt {
                            mode: NamePromptMode::NewFolder {
                                dest_dir: self.navigator.current.clone(),
                            },
                            text: String::new(),
                        });
                    }
                    if ui.button("New File").clicked() {
                        self.name_prompt_error = None;
                        self.pending_op = Some(PendingOp::NamePrompt {
                            mode: NamePromptMode::NewFile {
                                dest_dir: self.navigator.current.clone(),
                            },
                            text: String::new(),
                        });
                    }

                    ui.selectable_value(&mut self.view_mode, ViewMode::List, "List");
                    ui.selectable_value(&mut self.view_mode, ViewMode::Grid, "Grid");

                    let search_response = ui.add_sized(
                        [search_w, field_h],
                        egui::TextEdit::singleline(&mut self.search_text)
                            .hint_text("Search")
                            .desired_width(search_w),
                    );
                    if self.search_focus {
                        search_response.request_focus();
                        self.search_focus = false;
                    }
                    self.search_has_focus = search_response.has_focus();

                    // Global whole-disk search: Enter (or the Search button) runs
                    // it from `/` instead of filtering the current folder.
                    if self.global_search
                        && search_response.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    {
                        self.start_global_search();
                    }

                    let global_response = ui.checkbox(&mut self.global_search, "Global");
                    // Only takes effect with Global on, this checked, and the
                    // current folder inside a repo (see gitignore_include_filter).
                    ui.checkbox(&mut self.respect_gitignore, "Respect .gitignore");
                    if global_response.changed() && !self.global_search {
                        self.exit_global_search();
                    }

                    let hidden_response = ui.checkbox(&mut self.show_hidden, "Hidden");
                    if hidden_response.changed() {
                        self.refresh();
                    }

                    // Search/Stop sit at the very end of the row: appearing
                    // or disappearing with global mode / an active scan
                    // never shifts any other control.
                    if self.global_search {
                        if ui.button("Search").clicked() {
                            self.start_global_search();
                        }
                        if self.search_scanning && ui.button("Stop").clicked() {
                            self.stop_global_search();
                        }
                    }
                    if self.search_scanning {
                        // Kick off (and keep throttling) the poll loop; without
                        // this the frame that started the search could be the
                        // last one until the next input event.
                        ui.ctx().request_repaint_after(SEARCH_REPAINT_INTERVAL);
                    }
                });
            });
    }

    fn show_breadcrumbs(&mut self, ui: &mut egui::Ui) {
        let mut prefixes: Vec<PathBuf> = self
            .navigator
            .current
            .ancestors()
            .map(Path::to_path_buf)
            .collect();
        prefixes.reverse();
        for (index, prefix) in prefixes.iter().enumerate() {
            if index > 0 {
                // Separator labels only between chips (the root
                // chip carries the leading "/"): ` / ` joins, never
                // doubled up against a segment's own slash.
                ui.label(" / ");
            }
            let label = if prefix.as_path() == Path::new("/") {
                "/".to_string()
            } else {
                prefix
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| prefix.display().to_string())
            };
            if ui.button(label).clicked() {
                let target = prefix.clone();
                self.go_to(target);
            }
        }
    }

    /// Integrated shell terminal: header (shell + cwd folder name,
    /// status, Stop/Clear/Close), scrolling output (ANSI stripped
    /// at render time; storage stays raw), and the same stdin row
    /// UX as the run panel. Closing via X (or Stop, or the toolbar
    /// toggle) hides the panel AND ends the shell session; the
    /// next open spawns a fresh one in the then-current folder.
    /// The PTY is resized whenever the measured output rect's
    /// bucket (cols×rows from the mono cell size) changes.
    fn show_shell_panel(&mut self, ui: &mut egui::Ui) {
        if !self.shell_panel_open {
            self.shell_output_rect = None;
            return;
        }
        self.ensure_shell_state();
        let mut shell_opt = self.shell_state.take();
        let mut shell_input_focus = false;
        let mut end_session = false;
        // U-G3 capture locals (applied to `self` after the taken
        // state block below, like `shell_input_focus`): this
        // frame's output rect, a press inside it (enters capture
        // for the shell from the next frame), and the header
        // chip's toggle-off. `capture_active` is the
        // previous-frame state for the header indicator/border.
        let mut shell_capture_active = self.terminal_capture == Some(TerminalTarget::Shell);
        let mut shell_output_rect_local: Option<egui::Rect> = None;
        let mut shell_capture_pressed = false;
        let mut shell_capture_off = false;
        {
            let Some(shell) = shell_opt.as_mut() else {
                return;
            };
            poll_run_ui(&mut shell.run, ui.ctx());
            // U-G3: a terminal event just polled ends capture
            // for the shell panel this same frame.
            if !shell.run.running && self.terminal_capture == Some(TerminalTarget::Shell) {
                self.terminal_capture = None;
                shell_capture_active = false;
            }
            let folder_name = shell
                .cwd_label
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| shell.cwd_label.display().to_string());
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Terminal").strong());
                ui.label(
                    egui::RichText::new(format!("{} \u{b7} {}", shell.program_label, folder_name))
                        .small()
                        .color(egui::Color32::GRAY),
                );
                if let Some(status) = &shell.run.status {
                    let mut rich = egui::RichText::new(status).strong();
                    if shell.run.failed {
                        rich = rich.color(egui::Color32::from_rgb(255, 120, 120));
                    }
                    ui.label(rich);
                } else if shell.run.running {
                    ui.label("Running\u{2026}");
                }
                if shell_capture_active {
                    if ui
                        .add(egui::Button::new("Terminal capture").selected(true))
                        .clicked()
                    {
                        shell_capture_off = true;
                    }
                    ui.label(
                        egui::RichText::new("capture \u{2014} klik di luar untuk keluar")
                            .small()
                            .color(egui::Color32::from_rgb(70, 120, 200)),
                    );
                }
                if ui.button("Stop").clicked() {
                    end_session = true;
                }
                if ui.button("Clear").clicked() {
                    shell.run.lines.clear();
                }
                if ui.button("X").clicked() {
                    end_session = true;
                }
            });
            if end_session {
                // Handled after the block: stop + drop, hide panel.
            } else {
                let (char_w, line_h) = mono_char_size(ui);
                let stick_to_bottom = shell.run.running || shell.run.output_changed;
                let scroll_height = (ui.available_height() - 40.0).max(60.0);
                let inner = egui::ScrollArea::vertical()
                    .scroll_bar_visibility(
                        egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                    )
                    .id_salt("shell-output")
                    .auto_shrink([false, false])
                    .max_height(scroll_height)
                    .show(ui, |ui| {
                        let mut last_response = None;
                        let hidden = shell
                            .run
                            .lines
                            .len()
                            .saturating_sub(RUN_OUTPUT_DISPLAY_MAX_LINES);
                        if hidden > 0 {
                            ui.label(
                                egui::RichText::new(format!(
                                    "\u{2026} {hidden} earlier lines hidden"
                                ))
                                .small()
                                .color(egui::Color32::GRAY),
                            );
                        }
                        for (kind, text) in &shell.run.lines[hidden..] {
                            let stripped = strip_ansi(text);
                            let shown = if stripped.is_empty() {
                                " ".to_string()
                            } else {
                                stripped
                            };
                            last_response = Some(
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(shown)
                                            .monospace()
                                            .color(run_line_color(*kind)),
                                    )
                                    .wrap_mode(egui::TextWrapMode::Extend),
                                ),
                            );
                        }
                        if stick_to_bottom {
                            if let Some(response) = last_response {
                                response.scroll_to_me(Some(egui::Align::BOTTOM));
                            }
                        }
                    });
                // Resize the PTY when the output rect's bucket
                // changed since the size last sent. Only record
                // the new size on success — a failed resize (e.g.
                // the first frame, before the size landed) leaves
                // the stored size unchanged so the next frame
                // retries instead of believing the resize happened.
                let rect = inner.inner_rect;
                // U-G3: remember this frame's output rect (the
                // outside-press exit test reads it next frame)
                // and note a press inside it — entering capture
                // takes effect next frame (see
                // `forward_terminal_capture`). Pressed, not
                // clicked: a press-and-drag-out still captures.
                // While captured, outline the output area.
                shell_output_rect_local = Some(rect);
                if shell.run.running
                    && ui.input(|i| {
                        i.pointer.primary_pressed()
                            && i.pointer
                                .interact_pos()
                                .is_some_and(|pos| rect.contains(pos))
                    })
                {
                    shell_capture_pressed = true;
                }
                if shell_capture_active {
                    ui.painter().rect_stroke(
                        rect.expand(1.0),
                        egui::CornerRadius::same(4),
                        egui::Stroke::new(1.5_f32, egui::Color32::from_rgb(70, 120, 200)),
                        egui::StrokeKind::Inside,
                    );
                }
                let desired = pty_size_for_area(rect.width(), rect.height(), char_w, line_h);
                if desired != shell.pty_size {
                    let resize_ok = shell
                        .run
                        .handle
                        .as_ref()
                        .is_some_and(|handle| handle.resize_pty(desired.0, desired.1).is_ok());
                    shell.pty_size = pty_size_after_resize(shell.pty_size, desired, resize_ok);
                }
                shell.run.output_changed = false;
                // Stdin row: identical UX to the run panel.
                let enabled = stdin_submit_allowed(shell.run.running, shell.run.stdin_closed);
                let hint = if !shell.run.running {
                    "Shell tidak berjalan"
                } else if shell.run.stdin_closed {
                    "Input ditutup (EOF)"
                } else {
                    "Ketik perintah, Enter untuk jalankan"
                };
                ui.horizontal(|ui| {
                    let width = (ui.available_width() - 130.0).max(120.0);
                    let response = ui.add_enabled(
                        enabled,
                        egui::TextEdit::singleline(&mut shell.run.input_draft)
                            .hint_text(hint)
                            .desired_width(width),
                    );
                    shell_input_focus = response.has_focus();
                    let enter_pressed =
                        response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let send_clicked = ui
                        .add_enabled(enabled, egui::Button::new("Kirim"))
                        .clicked();
                    let eof_clicked = ui.add_enabled(enabled, egui::Button::new("EOF")).clicked();
                    if eof_clicked {
                        close_run_stdin(&mut shell.run);
                    } else if enter_pressed || send_clicked {
                        submit_stdin_draft_echo(&mut shell.run, "[in]");
                        if stdin_submit_allowed(shell.run.running, shell.run.stdin_closed) {
                            response.request_focus();
                            shell_input_focus = true;
                        }
                    }
                });
            }
        }
        if end_session {
            if let Some(shell) = shell_opt.as_mut() {
                if let Some(handle) = shell.run.handle.as_ref() {
                    handle.stop();
                }
            }
            self.shell_state = None;
            self.shell_panel_open = false;
            self.shell_input_has_focus = false;
            if self.terminal_capture == Some(TerminalTarget::Shell) {
                self.terminal_capture = None;
            }
        } else {
            self.shell_state = shell_opt;
            self.shell_input_has_focus = shell_input_focus;
        }
        self.shell_output_rect = shell_output_rect_local;
        if shell_capture_pressed {
            self.terminal_capture = Some(TerminalTarget::Shell);
        }
        if shell_capture_off && self.terminal_capture == Some(TerminalTarget::Shell) {
            self.terminal_capture = None;
        }
    }

    fn commit_path(&mut self) {
        let typed = self.path_text.trim();
        let target = expand_tilde(PathBuf::from(typed));
        if target.is_dir() {
            let target = std::fs::canonicalize(&target).unwrap_or(target);
            self.go_to(target);
        } else {
            self.error = Some(format!("foldernya nggak ada: {}", target.display()));
            // Resync the field with the real current path.
            self.path_text = self.navigator.current.display().to_string();
            self.synced_to = self.navigator.current.clone();
        }
    }

    fn show_sidebar(&mut self, ui: &mut egui::Ui) {
        ui.heading("Places");
        ui.separator();
        for (label, path) in bookmarks() {
            let is_current = self.navigator.current == path;
            // Full-row places entries: the interact rect spans the
            // whole sidebar width (highlight and click target
            // included), with the label drawn left-aligned inside
            // it (non-interactive) over the selection fill.
            let row_h = 24.0;
            let (row_rect, row_response) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), row_h),
                egui::Sense::click(),
            );
            if is_current {
                ui.painter().rect_filled(
                    row_rect,
                    egui::CornerRadius::same(4),
                    ui.visuals().selection.bg_fill,
                );
            } else if row_response.hovered() {
                ui.painter().rect_filled(
                    row_rect,
                    egui::CornerRadius::same(4),
                    ui.visuals().widgets.hovered.weak_bg_fill,
                );
            }
            let pad = ui.spacing().button_padding.x;
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(row_rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                |ui| {
                    ui.add_space(pad);
                    ui.add(egui::Label::new(label).selectable(false));
                },
            );
            if row_response.clicked() {
                self.go_to(path);
            }
        }
        // Trash row (U-H4): same full-row idiom as the bookmarks.
        // Clicking opens the trash view (main listing untouched);
        // any navigation via `go_to`/toolbar closes it again.
        let row_h = 24.0;
        let (row_rect, row_response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), row_h),
            egui::Sense::click(),
        );
        if self.trash_view {
            ui.painter().rect_filled(
                row_rect,
                egui::CornerRadius::same(4),
                ui.visuals().selection.bg_fill,
            );
        } else if row_response.hovered() {
            ui.painter().rect_filled(
                row_rect,
                egui::CornerRadius::same(4),
                ui.visuals().widgets.hovered.weak_bg_fill,
            );
        }
        let pad = ui.spacing().button_padding.x;
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(row_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                ui.add_space(pad);
                ui.add(egui::Label::new("Trash").selectable(false));
            },
        );
        if row_response.clicked() {
            self.open_trash_view();
        }
    }

    fn show_status_bar(&mut self, ui: &mut egui::Ui) {
        if self.trash_view {
            ui.horizontal(|ui| {
                ui.label(format!("Trash: {} item", self.trash_entries.len()));
                ui.separator();
                ui.label(format!("{} selected", self.trash_selection.len()));
                if let Some(notice) = &self.status_notice {
                    ui.separator();
                    ui.label(
                        egui::RichText::new(notice).color(egui::Color32::from_rgb(110, 200, 110)),
                    );
                }
            });
            return;
        }
        if self.global_results_active() {
            ui.horizontal(|ui| {
                ui.label(format!(
                    "{} hits{}",
                    self.search_results.len(),
                    self.global_search_index_suffix()
                ));
                if self.search_scanning {
                    ui.label("Scanning\u{2026}");
                }
                if self.search_truncated {
                    ui.label(format!("Results capped at {MAX_RESULTS}"));
                }
                ui.separator();
                ui.label(self.navigator.current.display().to_string());
            });
            return;
        }
        let visible_count = filter_entries(&self.entries, &self.search_text).len();
        ui.horizontal(|ui| {
            ui.label(format!("{visible_count} items"));
            ui.separator();
            if self.selection.is_empty() {
                ui.label("No selection");
            } else if self.selection.len() == 1 {
                match self.selected_entry() {
                    Some(entry) => match entry.size {
                        Some(size) => {
                            ui.label(format!("{} ({})", entry.name, format_size(size)));
                        }
                        None => {
                            ui.label(&entry.name);
                        }
                    },
                    None => {
                        ui.label("No selection");
                    }
                }
            } else {
                let total: u64 = self
                    .selection
                    .iter()
                    .filter_map(|path| {
                        self.entries
                            .iter()
                            .find(|entry| &entry.path == path)
                            .and_then(|entry| entry.size)
                    })
                    .sum();
                ui.label(format!(
                    "{} selected ({})",
                    self.selection.len(),
                    format_size(total)
                ));
            }
            ui.separator();
            ui.label(self.navigator.current.display().to_string());
            if let Some(notice) = &self.status_notice {
                ui.separator();
                ui.label(egui::RichText::new(notice).color(egui::Color32::from_rgb(110, 200, 110)));
            }
        });
    }

    /// Git panel: header (branch/root name, Refresh, close), Changes
    /// tab (status list with per-entry Stage/Unstage buttons + diff,
    /// plus the commit footer — Changes-only; the Log tab hides it)
    /// and Log tab. Rendered in a resizable bottom panel above the
    /// status bar when open. Write actions run synchronously via
    /// `git_stage_toggle` / `git_commit`; no push/pull/fetch here.
    fn show_git_panel(&mut self, ui: &mut egui::Ui) {
        // The commit field (Changes tab only) re-sets this below when
        // drawn; resetting here keeps the keyboard suppression from
        // going stale on the Log tab or after close.
        self.git_commit_has_focus = false;
        let Some(info) = self.repo_info.clone() else {
            return;
        };
        let branch = info
            .branch
            .clone()
            .unwrap_or_else(|| "detached HEAD".to_string());
        let root_name = info
            .root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| info.root.display().to_string());
        let mut close = false;
        let mut refresh = false;
        ui.horizontal(|ui| {
            ui.heading("Git");
            ui.label(format!("{branch} \u{b7} {root_name}"));
            if ui.button("Refresh").clicked() {
                refresh = true;
            }
            if ui.button("X").clicked() {
                close = true;
            }
            ui.separator();
            ui.selectable_value(&mut self.git_tab, GitTab::Changes, "Changes");
            ui.selectable_value(&mut self.git_tab, GitTab::Log, "Log");
        });
        if refresh {
            self.refresh_git_data();
        }
        if close {
            self.git_panel_open = false;
            return;
        }
        // Upstream/Push row under the header (both tabs, like the
        // header itself — pushing is not Changes-specific; the
        // Commit footer would hide it on the Log tab and squeeze
        // the commit-message field). Unknown (`Err` on refresh)
        // shows muted `? upstream` with Push disabled, mirroring
        // `? staged`; known no-upstream shows muted `no upstream`.
        let mut push_clicked = false;
        ui.horizontal(|ui| {
            let (text, muted, enabled) = match self.git_upstream {
                Some(status) => (
                    upstream_label(status),
                    status.is_none(),
                    push_enabled(status),
                ),
                None => ("? upstream".to_string(), true, false),
            };
            let text = if muted {
                egui::RichText::new(text).color(egui::Color32::GRAY)
            } else {
                egui::RichText::new(text)
            };
            ui.label(text);
            if ui.add_enabled(enabled, egui::Button::new("Push")).clicked() {
                push_clicked = true;
            }
        });
        if push_clicked {
            self.git_push();
        }
        if let Some(notice) = &self.git_notice {
            ui.label(egui::RichText::new(notice).color(egui::Color32::from_rgb(110, 200, 110)));
        }
        if let Some(err) = &self.git_error {
            ui.label(egui::RichText::new(err).color(egui::Color32::from_rgb(230, 100, 100)));
        }
        match self.git_tab {
            GitTab::Log => {
                if self.git_log_lines.is_empty() {
                    ui.label("No commits yet.");
                }
                egui::ScrollArea::vertical()
                    .scroll_bar_visibility(
                        egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                    )
                    .id_salt("git-log")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for line in &self.git_log_lines {
                            let shown = if line.is_empty() { " " } else { line.as_str() };
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(shown)
                                        .monospace()
                                        .color(egui::Color32::LIGHT_GRAY),
                                )
                                .wrap_mode(egui::TextWrapMode::Extend),
                            );
                        }
                    });
            }
            GitTab::Changes => {
                let avail = ui.available_size();
                // Reserve the commit footer (separator + spacings +
                // one ~28px row ≈ 48-52px; 56 leaves slack) below the
                // list/diff columns: the columns get only what
                // remains, so the footer can never be pushed below
                // the panel's bottom edge.
                const GIT_FOOTER_H: f32 = 56.0;
                let body_h = (avail.y - GIT_FOOTER_H).max(0.0);
                let left_width = (avail.x * 0.35).clamp(avail.x.min(120.0), avail.x.max(0.0));
                let mut clicked: Option<GitEntry> = None;
                let mut stage_clicked: Option<GitEntry> = None;
                ui.horizontal_top(|ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(left_width, body_h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            // The scroll area gets only the column
                            // height left after the optional label,
                            // so label + scroll can never exceed the
                            // reserved body height.
                            let label_h = if self.git_entries.is_empty() {
                                28.0
                            } else {
                                0.0
                            };
                            if self.git_entries.is_empty() {
                                ui.label("No changes.");
                            }
                            egui::ScrollArea::vertical()
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                )
                                .id_salt("git-changes")
                                .auto_shrink([false, false])
                                .max_height((body_h - label_h).max(0.0))
                                .show(ui, |ui| {
                                    let total = self.git_entries.len();
                                    for entry in self.git_entries.iter().take(1_000) {
                                        let is_selected =
                                            self.git_selected.as_ref() == Some(&entry.path);
                                        let path_text = match &entry.orig_path {
                                            Some(orig) => format!(
                                                "{} \u{2192} {}",
                                                orig.display(),
                                                entry.path.display()
                                            ),
                                            None => entry.path.display().to_string(),
                                        };
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(entry.status.to_string())
                                                    .monospace()
                                                    .color(git_status_color(entry.status)),
                                            );
                                            // Filled dot = staged, hollow = unstaged.
                                            ui.label(if entry.staged { "\u{25CF}" } else { "\u{25CB}" });
                                            if ui.selectable_label(is_selected, path_text).clicked() {
                                                clicked = Some(entry.clone());
                                            }
                                            // Right-edge Stage/Unstage toggle
                                            // (renames: entry.path is the dest).
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    let label =
                                                        if entry.staged { "Unstage" } else { "Stage" };
                                                    if ui.small_button(label).clicked() {
                                                        stage_clicked = Some(entry.clone());
                                                    }
                                                },
                                            );
                                        });
                                    }
                                    if total > 1_000 {
                                        ui.label(format!(
                                            "\u{2026} showing first 1,000 of {total} changes"
                                        ));
                                    }
                                });
                        },
                    );
                    ui.separator();
                    let right_width = (avail.x - left_width - 16.0).max(40.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(right_width, body_h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            let label_h = if self.git_selected.is_none() {
                                28.0
                            } else {
                                0.0
                            };
                            if self.git_selected.is_none() {
                                ui.label("Select a change to see its diff.");
                            }
                            egui::ScrollArea::vertical()
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                )
                                .id_salt("git-diff")
                                .auto_shrink([false, false])
                                .max_height((body_h - label_h).max(0.0))
                                .show(ui, |ui| {
                                    let total_lines = self.git_diff_text.lines().count();
                                    for line in self.git_diff_text.lines().take(2_000) {
                                        let shown = if line.is_empty() { " " } else { line };
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(shown)
                                                    .monospace()
                                                    .color(git_diff_line_color(line)),
                                            )
                                            .wrap_mode(egui::TextWrapMode::Extend),
                                        );
                                    }
                                    if total_lines > 2_000 {
                                        ui.label(format!(
                                            "\u{2026} showing first 2,000 of {total_lines} diff lines"
                                        ));
                                    }
                                });
                        },
                    );
                });
                // Commit footer (Changes tab only): staged count,
                // single-line message draft, Commit button.
                ui.separator();
                let mut commit_clicked = false;
                let staged_label = match self.git_staged_count {
                    Some(count) => format!("{count} staged"),
                    None => "? staged".to_string(),
                };
                ui.horizontal(|ui| {
                    ui.label(staged_label);
                    let msg_response = ui.add(
                        egui::TextEdit::singleline(&mut self.git_commit_msg)
                            .hint_text("Commit message")
                            .desired_width((avail.x * 0.45).clamp(80.0, 480.0)),
                    );
                    self.git_commit_has_focus = msg_response.has_focus();
                    let enabled =
                        commit_enabled(self.git_staged_count.unwrap_or(0), &self.git_commit_msg);
                    if ui
                        .add_enabled(enabled, egui::Button::new("Commit"))
                        .clicked()
                    {
                        commit_clicked = true;
                    }
                });
                if let Some(entry) = clicked {
                    self.git_selected = Some(entry.path.clone());
                    self.git_error = None;
                    self.load_git_diff(&entry);
                }
                if let Some(entry) = stage_clicked {
                    self.git_stage_toggle(&entry);
                }
                if commit_clicked {
                    self.git_commit();
                }
            }
        }
    }

    /// The cursor entry (derived single "current" item).
    fn selected_entry(&self) -> Option<&Entry> {
        let cursor = self.cursor.as_ref()?;
        self.entries.iter().find(|entry| &entry.path == cursor)
    }

    fn visible_entries(&self) -> Vec<Entry> {
        filter_entries(&self.entries, &self.search_text)
            .into_iter()
            .cloned()
            .collect()
    }

    /// Global results rows: badge, file name, full path in dim text.
    /// Results stream in via `poll_search`; they are already capped by
    /// the search core, and this never re-sorts or rebuilds the vec.
    /// Only the first `MAX_RENDERED_SEARCH_ROWS` rows are built per
    /// frame (the rest are summarised by an indicator row), so frame
    /// cost stays bounded at the 5,000-hit cap while scanning.
    fn show_global_results(&mut self, ui: &mut egui::Ui) {
        self.row_focus_ids.clear();
        if self.search_results.is_empty() {
            if self.search_scanning {
                ui.label("Scanning\u{2026}");
            } else {
                ui.label(format!("No matches for \"{}\"", self.search_text));
            }
            return;
        }
        let rendered = self.search_results.len().min(MAX_RENDERED_SEARCH_ROWS);
        // Fixed column layout (mirrors `show_list` widths): badge
        // 52px, name 360px (char-truncated to fit), then the path at
        // a fixed offset on every row instead of drifting with the
        // name length.
        const SEARCH_BADGE_W: f32 = 52.0;
        const SEARCH_NAME_W: f32 = 360.0;
        const SEARCH_COL_GAP: f32 = 8.0;
        let row_h = ui.text_style_height(&egui::TextStyle::Body);
        let (char_w, _) = mono_char_size(ui);
        let name_max_chars = if char_w > 0.0 {
            ((SEARCH_NAME_W / char_w) as usize).max(1)
        } else {
            1
        };
        let mut pending_open: Option<SearchHit> = None;
        let mut pending_select: Option<PathBuf> = None;
        for hit in self.search_results.iter().take(rendered) {
            let badge_text = badge_for_path(&hit.path, hit.is_dir);
            let name = hit
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| hit.path.display().to_string());
            let name = truncate_to_width(&name, name_max_chars);
            let path_text = hit.path.display().to_string();
            // Full-row click area reserved BEFORE the cells are drawn
            // (mirrors `show_list`): the rect spans the full available
            // width, the selection wash paints under the content, and
            // the interact id is path-based so a refresh/reorder can
            // never retarget the row's click handling to another hit.
            // Inner labels are non-interactive. Single click selects
            // the hit (row highlight), double-click opens it.
            let (row_rect, _) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), row_h),
                egui::Sense::hover(),
            );
            let row_response = ui.interact(
                row_rect.expand(2.0),
                egui::Id::new(("search-hit-row", hit.path.clone())),
                egui::Sense::click(),
            );
            self.row_focus_ids.insert(row_response.id);
            row_response
                .clone()
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if self.search_selected.as_ref() == Some(&hit.path) {
                ui.painter().rect_filled(
                    row_rect,
                    egui::CornerRadius::same(4),
                    ui.visuals().selection.bg_fill.gamma_multiply(0.35),
                );
            }
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(row_rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.add_sized(
                        [SEARCH_BADGE_W, row_h],
                        egui::Label::new(badge_text).selectable(false),
                    );
                    ui.add_space(SEARCH_COL_GAP);
                    ui.add_sized(
                        [SEARCH_NAME_W, row_h],
                        egui::Label::new(name).selectable(false).truncate(),
                    );
                    ui.add_space(SEARCH_COL_GAP);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(path_text).color(egui::Color32::from_gray(145)),
                        )
                        .selectable(false),
                    );
                },
            );
            if row_response.clicked() {
                pending_select = Some(hit.path.clone());
            }
            if row_response.double_clicked() {
                pending_open = Some(hit.clone());
            }
            if pending_open.is_some() {
                break;
            }
        }
        if let Some(path) = pending_select {
            self.search_selected = Some(path);
        }
        let unrendered = self.search_results.len() - rendered;
        if unrendered > 0 && pending_open.is_none() {
            ui.label(format!("+{unrendered} more \u{2014} refine your query"));
        }
        if let Some(hit) = pending_open {
            self.open_hit(&hit);
        }
    }

    fn show_list(&mut self, ui: &mut egui::Ui) {
        self.row_focus_ids.clear();
        // Consume any keyboard scroll request once, even if this
        // render draws no rows (flag must not leak to a later view).
        let scroll_pending = std::mem::take(&mut self.cursor_scroll_pending);
        let visible = self.visible_entries();
        if visible.is_empty() {
            self.show_empty_message(ui);
            return;
        }
        // Manual rows (not `egui::Grid`) so each row's full-width
        // rect can be reserved with `Sense::click` BEFORE its cells
        // are drawn: single click anywhere on the row selects,
        // double-click anywhere opens, right-click anywhere gets
        // the context menu (`handle_entry_response`). Inner labels
        // are non-interactive and never steal those clicks.
        let badge_w = 52.0;
        let size_w = 110.0;
        let modified_w = 150.0;
        let gap = 8.0;
        let row_h = 24.0;
        let name_w = (ui.available_width() - badge_w - size_w - modified_w - 3.0 * gap).max(80.0);

        // Header (sort buttons keep their click behavior).
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_sized([badge_w, row_h], egui::Label::new("").selectable(false));
            ui.add_space(gap);
            if ui
                .add_sized(
                    [name_w, row_h],
                    egui::Button::new(self.sort_label("Name", SortKey::Name)),
                )
                .clicked()
            {
                self.toggle_sort(SortKey::Name);
            }
            ui.add_space(gap);
            if ui
                .add_sized(
                    [size_w, row_h],
                    egui::Button::new(self.sort_label("Size", SortKey::Size)),
                )
                .clicked()
            {
                self.toggle_sort(SortKey::Size);
            }
            ui.add_space(gap);
            if ui
                .add_sized(
                    [modified_w, row_h],
                    egui::Button::new(self.sort_label("Modified", SortKey::Modified)),
                )
                .clicked()
            {
                self.toggle_sort(SortKey::Modified);
            }
        });
        ui.add_space(4.0);
        // Page-step capture + click modifiers for this frame's rows.
        let est_rows = (ui.available_height() / (row_h + 4.0)) as usize;
        self.page_rows = if est_rows == 0 {
            1
        } else {
            est_rows.min(visible.len().max(1))
        };
        let click_toggle = ui.input(|input| input.modifiers.ctrl || input.modifiers.command);
        let click_shift = ui.input(|input| input.modifiers.shift);
        let visible_paths: Vec<PathBuf> = visible.iter().map(|entry| entry.path.clone()).collect();

        for (index, entry) in visible.iter().enumerate() {
            let is_selected = self.selection.contains(&entry.path);
            let (row_rect, _) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), row_h),
                egui::Sense::hover(),
            );
            // Path-based interact id (not allocation-order-based), so
            // a refresh/reorder can never retarget this row's clicks
            // or context menu to another entry.
            let row_response = ui.interact(
                row_rect,
                egui::Id::new(("entry-row", entry.path.clone())),
                egui::Sense::click(),
            );
            self.row_focus_ids.insert(row_response.id);
            if scroll_pending && self.cursor.as_ref() == Some(&entry.path) {
                row_response.scroll_to_me(Some(egui::Align::Center));
            }
            // Row background first (selection wins over striping),
            // then the non-interactive cells on top.
            let bg = if is_selected {
                Some(ui.visuals().selection.bg_fill)
            } else if index % 2 == 1 {
                Some(ui.visuals().faint_bg_color)
            } else if row_response.hovered() {
                Some(ui.visuals().widgets.hovered.weak_bg_fill)
            } else {
                None
            };
            if let Some(bg) = bg {
                ui.painter()
                    .rect_filled(row_rect, egui::CornerRadius::same(4), bg);
            }
            row_response
                .clone()
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            // Folders have no size: a dim `-` instead of a blank cell.
            let size_text = match entry.size {
                Some(size) => format_size(size),
                None => "-".to_string(),
            };
            let size_label = if entry.is_dir {
                egui::Label::new(
                    egui::RichText::new(size_text).color(egui::Color32::from_gray(145)),
                )
                .selectable(false)
            } else {
                egui::Label::new(size_text).selectable(false)
            };
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(row_rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.add_sized(
                        [badge_w, row_h],
                        egui::Label::new(badge(entry)).selectable(false),
                    );
                    ui.add_space(gap);
                    ui.add_sized(
                        [name_w, row_h],
                        egui::Label::new(&entry.name).selectable(false).truncate(),
                    );
                    ui.add_space(gap);
                    ui.add_sized([size_w, row_h], size_label);
                    ui.add_space(gap);
                    ui.add_sized(
                        [modified_w, row_h],
                        egui::Label::new(format_modified(entry.modified)).selectable(false),
                    );
                },
            );
            ui.add_space(4.0);
            self.handle_entry_response(
                row_response,
                entry,
                &visible_paths,
                click_toggle,
                click_shift,
            );
        }
    }

    fn show_grid(&mut self, ui: &mut egui::Ui) {
        self.row_focus_ids.clear();
        let scroll_pending = std::mem::take(&mut self.cursor_scroll_pending);
        let visible = self.visible_entries();
        if visible.is_empty() {
            self.show_empty_message(ui);
            return;
        }
        // Manual rows (mirrors `show_list`): each card's rect is
        // allocated BEFORE its content paints — height measured up
        // front (thumbnail/badge + inter-item gap + wrapped name,
        // inside the old group-frame margins and 120x64 minimum) —
        // so the selection wash goes UNDER the thumbnail/text
        // instead of tinting over them, and the border stroke goes
        // after the content. The interact id is path-based, so a
        // refresh/reorder can never retarget the card's clicks or
        // context menu to another entry.
        let columns = ((ui.available_width() / 160.0) as usize).max(1);
        let spacing_x = 8.0;
        let cell_w =
            ((ui.available_width() - (columns - 1) as f32 * spacing_x) / columns as f32).max(132.0);
        let pad = 6.0; // `Frame::group` inner margin
        let inner_w = (cell_w - 2.0 * pad).max(1.0);
        let item_gap_y = ui.spacing().item_spacing.y;
        self.grid_cols = columns;
        let chunk_count = visible.len().div_ceil(columns).max(1);
        let est_rows = (ui.available_height() / 92.0) as usize;
        self.page_rows = if est_rows == 0 {
            1
        } else {
            est_rows.min(chunk_count)
        };
        let click_toggle = ui.input(|input| input.modifiers.ctrl || input.modifiers.command);
        let click_shift = ui.input(|input| input.modifiers.shift);
        let visible_paths: Vec<PathBuf> = visible.iter().map(|entry| entry.path.clone()).collect();
        let mut pending_open: Option<Entry> = None;
        for chunk in visible.chunks(columns) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                for (pos, entry) in chunk.iter().enumerate() {
                    if pos > 0 {
                        ui.add_space(spacing_x);
                    }
                    let is_selected = self.selection.contains(&entry.path);
                    // Image cells show their thumbnail once ready
                    // (requested on first encounter); while loading
                    // or after a failure the usual extension badge
                    // stands in.
                    let is_image = !entry.is_dir && classify(&entry.path) == ReaderKind::Image;
                    let thumb_info = self
                        .thumbs
                        .get(&entry.path)
                        .map(|texture| (texture.id(), texture.size_vec2()));
                    if is_image && thumb_info.is_none() {
                        self.request_thumb(&entry.path);
                    }
                    let media_h = match thumb_info {
                        Some((_, size)) => fit_size(size, egui::vec2(120.0, 96.0)).y,
                        None => text_block_height(ui, &badge(entry), f32::INFINITY),
                    };
                    let name_h = text_block_height(ui, &entry.name, inner_w);
                    let card_h = (2.0 * pad + media_h + item_gap_y + name_h).max(76.0);
                    let (card_rect, _) =
                        ui.allocate_exact_size(egui::vec2(cell_w, card_h), egui::Sense::hover());
                    let card_response = ui.interact(
                        card_rect,
                        egui::Id::new(("grid-card", entry.path.clone())),
                        egui::Sense::click(),
                    );
                    self.row_focus_ids.insert(card_response.id);
                    if scroll_pending && self.cursor.as_ref() == Some(&entry.path) {
                        card_response.scroll_to_me(Some(egui::Align::Center));
                    }
                    card_response
                        .clone()
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    if is_selected {
                        ui.painter().rect_filled(
                            card_rect,
                            egui::CornerRadius::same(6),
                            ui.visuals().selection.bg_fill.gamma_multiply(0.35),
                        );
                    }
                    // Non-interactive content: the whole card rect
                    // (thumbnail, padding, label) carries the click
                    // senses above.
                    ui.scope_builder(
                        egui::UiBuilder::new()
                            .max_rect(card_rect.shrink(pad))
                            .layout(egui::Layout::top_down(egui::Align::Center)),
                        |ui| {
                            match thumb_info {
                                Some((id, size)) => {
                                    let fitted = fit_size(size, egui::vec2(120.0, 96.0));
                                    ui.image((id, fitted));
                                }
                                None => {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(badge(entry)).strong(),
                                        )
                                        .selectable(false),
                                    );
                                }
                            }
                            ui.add(egui::Label::new(&entry.name).selectable(false));
                        },
                    );
                    // Card border after the content (as the group
                    // frame painted it before).
                    ui.painter().rect_stroke(
                        card_rect,
                        egui::CornerRadius::same(6),
                        ui.visuals().widgets.noninteractive.bg_stroke,
                        egui::StrokeKind::Inside,
                    );
                    if card_response.double_clicked() {
                        self.set_single_selection(&entry.path.clone());
                        pending_open = Some(entry.clone());
                    } else if card_response.clicked() {
                        let path = entry.path.clone();
                        self.apply_click_selection(
                            &path,
                            &visible_paths,
                            click_toggle,
                            click_shift,
                        );
                    }
                    self.show_context_menu_on(card_response, entry);
                }
            });
            // Rows were 8px apart under `egui::Grid`; the horizontal
            // scope already consumed one `item_spacing.y` after it.
            let extra_gap = (8.0 - item_gap_y).max(0.0);
            if extra_gap > 0.0 {
                ui.add_space(extra_gap);
            }
        }
        if let Some(entry) = pending_open {
            self.open_entry(&entry);
        }
    }

    fn show_empty_message(&self, ui: &mut egui::Ui) {
        // The empty-listing/no-error case never reaches here: the central
        // panel renders `show_empty_state_art` for it instead.
        if !self.search_text.is_empty() {
            ui.label(format!("No matches for \"{}\"", self.search_text));
        } else if self.error.is_some() {
            ui.label("Folder could not be loaded");
        }
    }

    /// Empty-listing decoration: dim gray monospace ASCII art, centered,
    /// non-interactive. Only reached when the listing itself is empty.
    fn show_empty_state_art(&self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            let spacer = (ui.available_height() / 2.0 - 90.0).max(0.0);
            ui.add_space(spacer);
            ui.label(
                egui::RichText::new(EMPTY_STATE_ART)
                    .monospace()
                    .color(egui::Color32::from_gray(115)),
            );
            ui.label(
                egui::RichText::new("No items in this folder").color(egui::Color32::from_gray(115)),
            );
        });
    }

    /// Load-failure placeholder: shown instead of the empty-folder
    /// art when the last listing failed (`last_load_error`), so a
    /// folder that could not be opened does not look like an empty
    /// one. Same relaxed tone as the error dialog.
    fn show_load_error_placeholder(&self, ui: &mut egui::Ui) {
        let detail = self.last_load_error.as_deref().unwrap_or("");
        let first_line = detail.lines().next().unwrap_or(detail);
        ui.vertical_centered(|ui| {
            let spacer = (ui.available_height() / 2.0 - 60.0).max(0.0);
            ui.add_space(spacer);
            ui.label(
                egui::RichText::new("Foldernya nggak bisa dibuka")
                    .color(egui::Color32::from_rgb(190, 100, 100)),
            );
            ui.label(
                egui::RichText::new(self.navigator.current.display().to_string())
                    .color(egui::Color32::from_gray(140)),
            );
            if !first_line.is_empty() {
                ui.label(
                    egui::RichText::new(first_line)
                        .small()
                        .color(egui::Color32::from_rgb(160, 90, 90)),
                );
            }
        });
    }

    /// Handles click / double-click after a row is drawn, and attaches the
    /// right-click context menu. `entry` is an owned clone, so mutating
    /// `self` here cannot conflict with the cached listing.
    fn handle_entry_response(
        &mut self,
        response: egui::Response,
        entry: &Entry,
        visible_paths: &[PathBuf],
        toggle: bool,
        shift: bool,
    ) {
        if response.double_clicked() {
            self.set_single_selection(&entry.path);
            self.open_entry(entry);
        } else if response.clicked() {
            let path = entry.path.clone();
            self.apply_click_selection(&path, visible_paths, toggle, shift);
        }
        self.show_context_menu_on(response, entry);
    }

    fn show_context_menu_on(&mut self, response: egui::Response, entry: &Entry) {
        response.context_menu(|ui| {
            self.show_context_menu(ui, entry);
        });
    }

    fn show_context_menu(&mut self, ui: &mut egui::Ui, entry: &Entry) {
        if ui.button("Open").clicked() {
            ui.close();
            let targets = self.context_target_paths(entry);
            if targets.len() > 1 {
                // Multi-selection open: same dispatch as Enter.
                let ctx = ui.ctx().clone();
                self.open_selection(&ctx);
            } else {
                self.open_entry(entry);
            }
        }
        if !entry.is_dir && classify(&entry.path) != ReaderKind::Unsupported {
            if ui.button("Open in Reader").clicked() {
                ui.close();
                self.reader_request = Some(entry.path.clone());
            }
        }
        // Rename is single-only (F2 renames the cursor alone);
        // with a multi-selection the menu item is greyed out.
        if ui
            .add_enabled(self.selection.len() <= 1, egui::Button::new("Rename"))
            .clicked()
        {
            ui.close();
            self.name_prompt_error = None;
            self.pending_op = Some(PendingOp::NamePrompt {
                mode: NamePromptMode::Rename {
                    from: entry.path.clone(),
                },
                text: entry.name.clone(),
            });
        }
        if ui.button("Copy").clicked() {
            ui.close();
            let targets = self.context_target_paths(entry);
            self.set_clipboard(targets, false);
        }
        if ui.button("Cut").clicked() {
            ui.close();
            let targets = self.context_target_paths(entry);
            self.set_clipboard(targets, true);
        }
        if ui.button("Paste").clicked() {
            ui.close();
            self.request_paste();
        }
        if ui.button("Copy Path").clicked() {
            ui.close();
            ui.ctx().copy_text(entry.path.display().to_string());
        }
        if ui.button("Open With\u{2026}").clicked() {
            ui.close();
            let target = entry.path.clone();
            let is_dir = entry.is_dir;
            self.open_open_with(&target, is_dir);
        }
        if ui.button("Open Terminal Here").clicked() {
            ui.close();
            let dir = if entry.is_dir {
                entry.path.clone()
            } else {
                entry
                    .path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| self.navigator.current.clone())
            };
            self.open_terminal_here(&dir);
        }
        if ui.button("Compress\u{2026}").clicked() {
            ui.close();
            let sources = self.context_target_paths(entry);
            self.name_prompt_error = None;
            let text = compress_default_name(&sources);
            self.pending_op = Some(PendingOp::NamePrompt {
                mode: NamePromptMode::Compress {
                    sources,
                    dest_dir: self.navigator.current.clone(),
                },
                text,
            });
        }
        if archive_kind(&entry.path).is_some() && ui.button("Extract Here").clicked() {
            ui.close();
            let archive = entry.path.clone();
            self.extract_here(&archive);
        }
        if ui.button("Copy to\u{2026}").clicked() {
            ui.close();
            let sources = self.context_target_paths(entry);
            self.pending_op = Some(PendingOp::CopyMoveTo {
                sources,
                cut: false,
                text: self.navigator.current.display().to_string(),
            });
        }
        if ui.button("Move to\u{2026}").clicked() {
            ui.close();
            let sources = self.context_target_paths(entry);
            self.pending_op = Some(PendingOp::CopyMoveTo {
                sources,
                cut: true,
                text: self.navigator.current.display().to_string(),
            });
        }
        if !entry.is_dir
            && classify(&entry.path) == ReaderKind::Image
            && ui.button("Set as Wallpaper").clicked()
        {
            ui.close();
            let target = entry.path.clone();
            self.set_wallpaper_action(&target);
        }
        if ui.button("Properties").clicked() {
            ui.close();
            let targets = self.context_target_paths(entry);
            if targets.len() > 1 {
                let entries = self.entries_for_paths(&targets);
                self.pending_op = Some(PendingOp::PropertiesMulti { entries });
            } else {
                self.pending_op = Some(PendingOp::Properties {
                    entry: entry.clone(),
                });
            }
        }
        if ui.button("Delete").clicked() {
            ui.close();
            let targets = self.context_target_paths(entry);
            self.trash_paths(&targets);
        }
        ui.separator();
        if ui
            .button(egui::RichText::new("Delete Permanently…").color(egui::Color32::RED))
            .clicked()
        {
            ui.close();
            let targets = self.context_target_paths(entry);
            self.pending_op = Some(PendingOp::ConfirmPermanentDelete { targets });
        }
    }

    /// Right-click menu for empty central-panel area (works in an empty
    /// folder too, where there is no entry to right-click). Paste reuses
    /// the normal `paste`/`execute_paste` collision routing.
    fn show_central_context_menu(&mut self, ui: &mut egui::Ui) {
        if ui.button("Open Terminal Here").clicked() {
            ui.close();
            let dir = self.navigator.current.clone();
            self.open_terminal_here(&dir);
        }
        if ui.button("Paste").clicked() {
            ui.close();
            self.request_paste();
        }
        if ui.button("New Folder").clicked() {
            ui.close();
            self.name_prompt_error = None;
            self.pending_op = Some(PendingOp::NamePrompt {
                mode: NamePromptMode::NewFolder {
                    dest_dir: self.navigator.current.clone(),
                },
                text: String::new(),
            });
        }
        if ui.button("New File").clicked() {
            ui.close();
            self.name_prompt_error = None;
            self.pending_op = Some(PendingOp::NamePrompt {
                mode: NamePromptMode::NewFile {
                    dest_dir: self.navigator.current.clone(),
                },
                text: String::new(),
            });
        }
    }

    /// Opens the trash view: reloads entries and clears the trash
    /// selection. The main listing/selection stay untouched behind
    /// it (search results are simply not rendered while open).
    fn open_trash_view(&mut self) {
        self.trash_view = true;
        self.trash_selection.clear();
        self.trash_cursor = None;
        self.trash_anchor = None;
        self.reload_trash_entries();
    }

    /// Reloads trash entries and prunes selection/anchor/cursor to
    /// the info paths still listed.
    fn reload_trash_entries(&mut self) {
        self.trash_entries = list_trash();
        let present: HashSet<PathBuf> = self
            .trash_entries
            .iter()
            .map(|entry| entry.info_path.clone())
            .collect();
        prune_selection_state(
            &mut self.trash_selection,
            &mut self.trash_anchor,
            &mut self.trash_cursor,
            &present,
        );
    }

    fn trash_info_paths(&self) -> Vec<PathBuf> {
        self.trash_entries
            .iter()
            .map(|entry| entry.info_path.clone())
            .collect()
    }

    /// Selected trash entries in displayed order.
    fn trash_selected_in_order(&self) -> Vec<PathBuf> {
        self.trash_entries
            .iter()
            .map(|entry| entry.info_path.clone())
            .filter(|info| self.trash_selection.contains(info))
            .collect()
    }

    /// Row targets for a trash context-menu action: the whole
    /// selection (displayed order) when the clicked row is in it,
    /// otherwise just that row (mirrors `context_target_paths`).
    fn trash_context_targets(&self, entry: &TrashEntry) -> Vec<TrashEntry> {
        if !self.trash_selection.is_empty() && self.trash_selection.contains(&entry.info_path) {
            let infos = self.trash_selected_in_order();
            self.trash_entries
                .iter()
                .filter(|candidate| infos.contains(&candidate.info_path))
                .cloned()
                .collect()
        } else {
            vec![entry.clone()]
        }
    }

    fn set_single_trash_selection(&mut self, info: &Path) {
        self.trash_selection.clear();
        self.trash_selection.insert(info.to_path_buf());
        self.trash_anchor = Some(info.to_path_buf());
        self.trash_cursor = Some(info.to_path_buf());
    }

    /// Trash-row click dispatch (plain / Ctrl-or-Cmd toggle / Shift
    /// range over displayed order), mirroring the main list.
    fn apply_trash_click(&mut self, info: &Path, toggle: bool, shift: bool) {
        if shift && self.trash_anchor.is_some() {
            let order = self.trash_info_paths();
            let anchor = self
                .trash_anchor
                .clone()
                .unwrap_or_else(|| info.to_path_buf());
            let range = selection_range(&order, &anchor, info);
            if range.is_empty() {
                self.set_single_trash_selection(info);
            } else {
                self.trash_selection = range.into_iter().collect();
                self.trash_cursor = Some(info.to_path_buf());
            }
        } else if toggle {
            self.trash_cursor = Some(info.to_path_buf());
            self.trash_anchor = Some(info.to_path_buf());
            if !self.trash_selection.remove(info) {
                self.trash_selection.insert(info.to_path_buf());
            }
        } else {
            self.set_single_trash_selection(info);
        }
    }

    /// Restores each info path in the given (displayed) order,
    /// collecting failures instead of stopping at the first. After:
    /// reloads trash, refreshes the main listing, and shows the
    /// existing error dialog with up to 3 failure messages + count.
    fn restore_trash_infos(&mut self, infos: &[PathBuf]) {
        let mut failures: Vec<String> = Vec::new();
        for info in infos {
            if let Err(err) = restore_trash_entry(info) {
                failures.push(err);
            }
        }
        self.reload_trash_entries();
        self.refresh();
        if !failures.is_empty() {
            let shown = failures[..failures.len().min(3)].join("\n");
            let extra = if failures.len() > 3 {
                format!("\ndan {} lainnya gagal dipulihkan", failures.len() - 3)
            } else {
                String::new()
            };
            self.error = Some(format!("Sebagian item gagal dipulihkan:\n{shown}{extra}"));
        }
    }

    /// Permanently deletes trash entries: payload via
    /// `delete_permanent` (traced: it keys off `symlink_metadata`,
    /// so a symlink payload — even to a dir — is unlinked, never
    /// followed; a real dir payload goes through `remove_dir_all`),
    /// then the info file. All entries are attempted; the first
    /// error is reported after reloading the list.
    fn execute_trash_delete(&mut self, entries: &[TrashEntry]) {
        let mut first_err: Option<String> = None;
        for entry in entries {
            match delete_permanent(&entry.payload_path) {
                Ok(()) => {
                    if let Err(err) = std::fs::remove_file(&entry.info_path) {
                        if first_err.is_none() {
                            first_err = Some(format!("{}: {err}", entry.info_path.display()));
                        }
                    }
                }
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        self.reload_trash_entries();
        if let Some(err) = first_err {
            self.error = Some(format!("gagal menghapus permanen: {err}"));
        }
    }

    fn empty_trash_now(&mut self) {
        match empty_trash() {
            Ok(count) => {
                self.reload_trash_entries();
                self.trash_selection.clear();
                self.trash_cursor = None;
                self.trash_anchor = None;
                self.status_notice = Some(format!("Sampah dikosongkan ({count} item)"));
            }
            Err(err) => {
                // Core partial semantics: everything attempted, the
                // first error returned. Reload so the (possibly
                // partial) remainder is what the table shows.
                self.reload_trash_entries();
                self.error = Some(format!("Sampah tidak sepenuhnya kosong, ya. ({err})"));
            }
        }
    }

    /// Trash table (U-H4): toolbar + manual rows mirroring
    /// `show_list`. Clears `row_focus_ids` (trash rows are not
    /// main-list rows, so no stale main-row ids may linger).
    fn show_trash(&mut self, ui: &mut egui::Ui) {
        self.row_focus_ids.clear();
        let scroll_pending = std::mem::take(&mut self.trash_scroll_pending);
        let entries = self.trash_entries.clone();
        let mut do_restore = false;
        let mut do_empty = false;
        let mut do_refresh = false;
        ui.horizontal(|ui| {
            ui.label(format!("Sampah \u{2014} {} item", entries.len()));
            if ui
                .add_enabled(
                    !self.trash_selection.is_empty(),
                    egui::Button::new("Restore"),
                )
                .clicked()
            {
                do_restore = true;
            }
            if ui
                .add_enabled(
                    !entries.is_empty(),
                    egui::Button::new("Empty Trash\u{2026}"),
                )
                .clicked()
            {
                do_empty = true;
            }
            if ui.button("Refresh").clicked() {
                do_refresh = true;
            }
        });
        ui.separator();
        if do_refresh {
            self.reload_trash_entries();
        }
        if do_restore {
            let infos = self.trash_selected_in_order();
            self.restore_trash_infos(&infos);
        }
        if do_empty {
            self.pending_op = Some(PendingOp::ConfirmEmptyTrash);
        }
        if entries.is_empty() && !do_refresh && !do_restore {
            ui.vertical_centered(|ui| {
                let spacer = (ui.available_height() / 2.0 - 40.0).max(0.0);
                ui.add_space(spacer);
                ui.label(egui::RichText::new("Trash kosong").color(egui::Color32::from_gray(115)));
            });
            return;
        }
        let deleted_w = 170.0;
        let size_w = 90.0;
        let gap = 8.0;
        let row_h = 24.0;
        let rest = (ui.available_width() - deleted_w - size_w - 3.0 * gap).max(120.0);
        let name_w = rest * 0.4;
        let orig_w = (rest - name_w).max(60.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_sized([name_w, row_h], egui::Label::new("Name").selectable(false));
            ui.add_space(gap);
            ui.add_sized(
                [orig_w, row_h],
                egui::Label::new("Original Location").selectable(false),
            );
            ui.add_space(gap);
            ui.add_sized(
                [deleted_w, row_h],
                egui::Label::new("Deleted").selectable(false),
            );
            ui.add_space(gap);
            ui.add_sized([size_w, row_h], egui::Label::new("Size").selectable(false));
        });
        ui.add_space(4.0);
        let click_toggle = ui.input(|input| input.modifiers.ctrl || input.modifiers.command);
        let click_shift = ui.input(|input| input.modifiers.shift);
        for (index, entry) in entries.iter().enumerate() {
            let is_selected = self.trash_selection.contains(&entry.info_path);
            let is_cursor = self.trash_cursor.as_deref() == Some(entry.info_path.as_path());
            let (row_rect, _) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), row_h),
                egui::Sense::hover(),
            );
            let row_response = ui.interact(
                row_rect,
                egui::Id::new(("trash-row", entry.info_path.clone())),
                egui::Sense::click(),
            );
            if scroll_pending && is_cursor {
                row_response.scroll_to_me(Some(egui::Align::Center));
            }
            let bg = if is_selected {
                Some(ui.visuals().selection.bg_fill)
            } else if index % 2 == 1 {
                Some(ui.visuals().faint_bg_color)
            } else if row_response.hovered() {
                Some(ui.visuals().widgets.hovered.weak_bg_fill)
            } else {
                None
            };
            if let Some(bg) = bg {
                ui.painter()
                    .rect_filled(row_rect, egui::CornerRadius::same(4), bg);
            }
            if is_cursor && !is_selected {
                ui.painter().rect_stroke(
                    row_rect,
                    egui::CornerRadius::same(4),
                    egui::Stroke::new(1.0_f32, ui.visuals().selection.stroke.color),
                    egui::StrokeKind::Inside,
                );
            }
            row_response
                .clone()
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            let deleted_text = entry.deletion_date.as_deref().unwrap_or("-");
            let size_text = trash_size_text(entry);
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(row_rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.add_sized(
                        [name_w, row_h],
                        egui::Label::new(&entry.trashed_name)
                            .selectable(false)
                            .truncate(),
                    );
                    ui.add_space(gap);
                    ui.add_sized(
                        [orig_w, row_h],
                        egui::Label::new(trash_original_parent(entry))
                            .selectable(false)
                            .truncate(),
                    );
                    ui.add_space(gap);
                    ui.add_sized(
                        [deleted_w, row_h],
                        egui::Label::new(deleted_text).selectable(false).truncate(),
                    );
                    ui.add_space(gap);
                    ui.add_sized(
                        [size_w, row_h],
                        egui::Label::new(size_text).selectable(false),
                    );
                },
            );
            ui.add_space(4.0);
            if row_response.double_clicked() {
                let info = entry.info_path.clone();
                self.restore_trash_infos(std::slice::from_ref(&info));
            } else if row_response.clicked() {
                let info = entry.info_path.clone();
                self.apply_trash_click(&info, click_toggle, click_shift);
            }
            let entry_clone = entry.clone();
            row_response.context_menu(|ui| {
                self.show_trash_context_menu(ui, &entry_clone);
            });
        }
    }

    fn show_trash_context_menu(&mut self, ui: &mut egui::Ui, entry: &TrashEntry) {
        if ui.button("Restore").clicked() {
            ui.close();
            let targets = self.trash_context_targets(entry);
            let infos: Vec<PathBuf> = targets.iter().map(|t| t.info_path.clone()).collect();
            self.restore_trash_infos(&infos);
        }
        if ui
            .button(egui::RichText::new("Delete Permanently\u{2026}").color(egui::Color32::RED))
            .clicked()
        {
            ui.close();
            let targets = self.trash_context_targets(entry);
            self.pending_op = Some(PendingOp::ConfirmTrashDelete { entries: targets });
        }
        if ui.button("Open Original Folder").clicked() {
            ui.close();
            match entry.original_path.parent() {
                Some(parent) if parent.is_dir() => {
                    self.trash_view = false;
                    self.go_to(parent.to_path_buf());
                }
                Some(parent) => {
                    self.error = Some(format!("Folder asalnya tidak ada: {}", parent.display()));
                }
                None => {
                    self.error = Some(format!(
                        "Folder asalnya tidak jelas untuk {}",
                        entry.original_path.display()
                    ));
                }
            }
        }
        if ui.button("Copy Original Path").clicked() {
            ui.close();
            ui.ctx()
                .copy_text(entry.original_path.display().to_string());
        }
    }

    fn show_confirm_trash_delete(&mut self, ctx: &egui::Context, entries: Vec<TrashEntry>) {
        #[derive(PartialEq)]
        enum Outcome {
            Stay,
            Confirm,
            Cancel,
        }
        let mut outcome = Outcome::Stay;
        let mut open = true;
        egui::Window::new("Hapus Permanen")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(format!(
                    "{} item dari sampah akan dihapus permanen dan tidak bisa dikembalikan:",
                    entries.len()
                ));
                for entry in &entries {
                    ui.label(&entry.trashed_name);
                }
                ui.horizontal(|ui| {
                    if ui.button("Batal").clicked() {
                        outcome = Outcome::Cancel;
                    }
                    if ui
                        .button(egui::RichText::new("Hapus Permanen").color(egui::Color32::RED))
                        .clicked()
                    {
                        outcome = Outcome::Confirm;
                    }
                });
            });
        match outcome {
            Outcome::Confirm => self.execute_trash_delete(&entries),
            Outcome::Cancel => {}
            Outcome::Stay => {
                if open {
                    self.pending_op = Some(PendingOp::ConfirmTrashDelete { entries });
                }
            }
        }
    }

    fn show_confirm_empty_trash(&mut self, ctx: &egui::Context) {
        #[derive(PartialEq)]
        enum Outcome {
            Stay,
            Confirm,
            Cancel,
        }
        let mut outcome = Outcome::Stay;
        let mut open = true;
        let count = self.trash_entries.len();
        egui::Window::new("Kosongkan Sampah")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(format!(
                    "Sampah berisi {count} item. Mengosongkan sampah akan menghapus semuanya permanen dan tidak bisa dikembalikan."
                ));
                ui.horizontal(|ui| {
                    if ui.button("Batal").clicked() {
                        outcome = Outcome::Cancel;
                    }
                    if ui
                        .button(egui::RichText::new("Kosongkan Sampah").color(egui::Color32::RED))
                        .clicked()
                    {
                        outcome = Outcome::Confirm;
                    }
                });
            });
        match outcome {
            Outcome::Confirm => self.empty_trash_now(),
            Outcome::Cancel => {}
            Outcome::Stay => {
                if open {
                    self.pending_op = Some(PendingOp::ConfirmEmptyTrash);
                }
            }
        }
    }

    /// Copy-to/Move-to destination picker: path field (`~` expands
    /// via `expand_tilde`), bookmark quick buttons, and the
    /// one-level subfolder list of the typed folder.
    fn show_copy_move_to(
        &mut self,
        ctx: &egui::Context,
        sources: Vec<PathBuf>,
        cut: bool,
        mut text: String,
    ) {
        #[derive(PartialEq)]
        enum Outcome {
            Stay,
            Confirm,
            Cancel,
        }
        let mut outcome = Outcome::Stay;
        let mut open = true;
        let title = if cut {
            "Move to\u{2026}"
        } else {
            "Copy to\u{2026}"
        };
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label("Folder tujuan:");
                let response = ui.add(egui::TextEdit::singleline(&mut text).desired_width(320.0));
                if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    outcome = Outcome::Confirm;
                }
                ui.horizontal_wrapped(|ui| {
                    for (label, path) in bookmarks() {
                        if ui.button(label).clicked() {
                            text = path.display().to_string();
                        }
                    }
                });
                let resolved = resolve_dest_input(&text, &self.navigator.current);
                if resolved.is_dir() {
                    let subs = subdir_names(&resolved);
                    if !subs.is_empty() {
                        ui.separator();
                        ui.label("Subfolder:");
                        for sub in subs {
                            if ui.button(&sub).clicked() {
                                text = resolved.join(&sub).display().to_string();
                            }
                        }
                    }
                }
                ui.horizontal(|ui| {
                    if ui.button("Batal").clicked() {
                        outcome = Outcome::Cancel;
                    }
                    if ui.button("OK").clicked() {
                        outcome = Outcome::Confirm;
                    }
                });
            });
        match outcome {
            Outcome::Confirm => {
                let dest = resolve_dest_input(&text, &self.navigator.current);
                if dest.is_dir() {
                    // Direct action, not a paste: never consumes the
                    // internal clipboard (see `execute_paste_to`).
                    self.execute_paste_to(sources, cut, &dest, false);
                } else {
                    self.error = Some(format!("Folder tujuan tidak ada: {}", dest.display()));
                }
            }
            Outcome::Cancel => {}
            Outcome::Stay => {
                if open {
                    self.pending_op = Some(PendingOp::CopyMoveTo { sources, cut, text });
                }
            }
        }
    }

    /// Opens the Open-With dialog for `target` (apps and the default
    /// computed now; no apps at all becomes the error dialog).
    fn open_open_with(&mut self, target: &Path, is_dir: bool) {
        let mime = mime_of_target(target, is_dir);
        let apps = scan_desktop_apps(&mime, &desktop_app_dirs());
        if apps.is_empty() {
            self.error = Some(format!(
                "Tidak ada aplikasi yang bisa membuka {} ({mime}), ya.",
                target.display()
            ));
            return;
        }
        self.open_with_default_id = default_desktop_id(&mime, &mimeapps_config_path());
        self.open_with_apps = apps;
        self.open_with_target = Some(target.to_path_buf());
    }

    fn show_open_with(&mut self, ctx: &egui::Context) {
        let Some(target) = self.open_with_target.clone() else {
            return;
        };
        let apps = self.open_with_apps.clone();
        let default_id = self.open_with_default_id.clone();
        let mut chosen: Option<DesktopApp> = None;
        let mut cancelled = false;
        let mut open = true;
        egui::Window::new("Open With\u{2026}")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(target.display().to_string());
                ui.separator();
                for app in &apps {
                    let label = if default_id.as_deref() == Some(app.desktop_id.as_str()) {
                        format!("{} (default)", app.name)
                    } else {
                        app.name.clone()
                    };
                    if ui.button(label).clicked() {
                        chosen = Some(app.clone());
                    }
                }
                ui.separator();
                if ui.button("Batal").clicked() {
                    cancelled = true;
                }
            });
        if let Some(app) = chosen {
            self.open_with_target = None;
            self.open_with_apps.clear();
            let argv = exec_argv(&app.exec, &target, &app.name);
            if let Err(err) = spawn_detached(&argv) {
                self.error = Some(format!("gagal membuka dengan {}: {err}", app.name));
            }
        } else if cancelled || !open {
            self.open_with_target = None;
            self.open_with_apps.clear();
            self.open_with_default_id = None;
        }
    }

    /// Spawns an external terminal in `dir` (detached, no shell),
    /// trying each present candidate in order (`$TERMINAL` first,
    /// then the built-in list) until one spawns. None present → the
    /// not-found dialog; all spawns fail → dialog with the last error.
    fn open_terminal_here(&mut self, dir: &Path) {
        let path_var = std::env::var("PATH").unwrap_or_default();
        let terminal_env = std::env::var("TERMINAL")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let programs = present_terminal_programs(terminal_env.as_deref(), &path_var);
        if programs.is_empty() {
            self.error = Some(
                "Terminal eksternal tidak ditemukan. Pakai panel Terminal terintegrasi di bawah, ya."
                    .to_string(),
            );
            return;
        }
        let mut last_err: Option<std::io::Error> = None;
        for program in &programs {
            let spawned = std::process::Command::new(program)
                .current_dir(dir)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            match spawned {
                Ok(_) => return,
                Err(err) => last_err = Some(err),
            }
        }
        if let Some(err) = last_err {
            self.error = Some(format!(
                "gagal membuka terminal di {}: {err}",
                dir.display()
            ));
        }
    }

    /// Sets an image file as wallpaper with the detected tool
    /// (swww on this machine class). No verified tool → error dialog.
    fn set_wallpaper_action(&mut self, path: &Path) {
        let path_var = std::env::var("PATH").unwrap_or_default();
        match detect_wallpaper_tool(&path_var) {
            Some(tool) => {
                let argv = wallpaper_argv(path, tool);
                if let Err(err) = spawn_detached(&argv) {
                    self.error = Some(format!("gagal memasang wallpaper: {err}"));
                }
            }
            None => {
                self.error = Some(
                    "swww tidak ditemukan, jadi wallpaper tidak bisa dipasang dari sini, ya."
                        .to_string(),
                );
            }
        }
    }

    fn extract_here(&mut self, archive: &Path) {
        // Sync on the UI thread (v1 documented): the existing
        // Reader extract worker handles single entries only.
        match extract_all_to(archive, &self.navigator.current.clone()) {
            Ok(count) => {
                self.refresh();
                self.status_notice = Some(format!("{count} item diekstrak"));
            }
            Err(err) => {
                // Partial extraction stays on disk (core semantics);
                // refresh so those files become visible too.
                self.refresh();
                self.error = Some(format!("gagal mengekstrak: {err}"));
            }
        }
    }

    fn trash_path(&mut self, path: &Path) {
        let result = trash_entry(path);
        self.refresh();
        if let Err(err) = result {
            self.error = Some(format!("gagal memindahkan ke sampah: {err}"));
        }
    }

    /// Trashes every target (one refresh at the end; first error
    /// wins). Used by Delete key / context menu on a selection.
    fn trash_paths(&mut self, paths: &[PathBuf]) {
        let mut first_err: Option<String> = None;
        for path in paths {
            if let Err(err) = trash_entry(path) {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        self.refresh();
        if let Some(err) = first_err {
            self.error = Some(format!("gagal memindahkan ke sampah: {err}"));
        }
    }

    /// Unified paste entry: the internal clipboard takes
    /// precedence; with none set, fetch the OS clipboard
    /// asynchronously (`start_os_paste`/`poll_os_paste`).
    fn request_paste(&mut self) {
        if self.clipboard.is_some() {
            self.paste();
        } else {
            self.start_os_paste();
        }
    }

    /// Starts the OS-clipboard fetch worker (at most one in
    /// flight). The worker always sends exactly one result.
    fn start_os_paste(&mut self) {
        if self.os_paste_rx.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.os_paste_rx = Some(rx);
        self.os_paste_deadline = Some(Instant::now() + Duration::from_millis(700));
        let spawned = std::thread::Builder::new()
            .name("folder-os-paste".to_string())
            .spawn(move || {
                let _ = tx.send(fetch_os_clipboard());
            });
        if let Err(err) = spawned {
            // Thread could not start: resolve immediately so the
            // poll never hangs waiting for a result that cannot come.
            self.os_paste_rx = None;
            self.os_paste_deadline = None;
            self.error = Some(format!(
                "Clipboard tidak berisi file. (gagal memulai proses clipboard: {err})"
            ));
        }
    }

    /// Drains the OS-clipboard fetch without blocking the UI:
    /// `recv_timeout(0)` plus the 700ms deadline. On success the
    /// surviving paths become the internal clipboard and the
    /// existing paste path runs (overwrite confirms included).
    /// Every completed failure of this user-initiated fetch (no
    /// files, no uri-list type, tool missing/failed, disconnect,
    /// timeout) raises the same Indonesian error dialog, with the
    /// core error appended as detail where there is one.
    fn poll_os_paste(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.os_paste_rx.as_ref() else {
            return;
        };
        match rx.recv_timeout(Duration::ZERO) {
            Ok(Ok((paths, cut))) => {
                self.os_paste_rx = None;
                self.os_paste_deadline = None;
                if self.clipboard.is_some() {
                    // Internal clipboard won the race; keep it.
                    return;
                }
                let existing: Vec<PathBuf> = paths
                    .into_iter()
                    .filter(|path| std::fs::metadata(path).is_ok())
                    .collect();
                if existing.is_empty() {
                    self.error = Some("Clipboard tidak berisi file.".to_string());
                } else {
                    self.clipboard = Some((existing, cut));
                    self.paste();
                }
            }
            Ok(Err(err)) => {
                self.os_paste_rx = None;
                self.os_paste_deadline = None;
                if self.clipboard.is_none() {
                    self.error = Some(format!("Clipboard tidak berisi file. ({err})"));
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.os_paste_rx = None;
                self.os_paste_deadline = None;
                if self.clipboard.is_none() {
                    self.error = Some(
                        "Clipboard tidak berisi file. (proses clipboard berakhir sebelum selesai)"
                            .to_string(),
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if self
                    .os_paste_deadline
                    .is_some_and(|deadline| Instant::now() >= deadline)
                {
                    self.os_paste_rx = None;
                    self.os_paste_deadline = None;
                    if self.clipboard.is_none() {
                        self.error = Some(
                            "Clipboard tidak berisi file. (waktu tunggu clipboard habis)"
                                .to_string(),
                        );
                    }
                } else {
                    ctx.request_repaint_after(Duration::from_millis(50));
                }
            }
        }
    }

    fn paste(&mut self) {
        let Some((sources, cut)) = self.clipboard.clone() else {
            return;
        };
        let dest_dir = self.navigator.current.clone();
        self.execute_paste_to(sources, cut, &dest_dir, true);
    }

    /// Paste routing with an explicit destination (internal
    /// clipboard paste passes the current folder; Copy-to/Move-to
    /// pass the picked folder). Collisions route to the existing
    /// confirm dialog. `consume_clipboard` is `true` only for the
    /// internal-clipboard flow: a Copy/Move-to cut must not clear
    /// the user's internal clipboard.
    fn execute_paste_to(
        &mut self,
        sources: Vec<PathBuf>,
        cut: bool,
        dest_dir: &Path,
        consume_clipboard: bool,
    ) {
        let collisions = find_collisions(&sources, dest_dir);
        if collisions.is_empty() {
            self.execute_paste(&sources, cut, dest_dir, &[], consume_clipboard);
        } else {
            self.pending_op = Some(PendingOp::ConfirmOverwrite {
                sources,
                cut,
                dest_dir: dest_dir.to_path_buf(),
                collisions,
                consume_clipboard,
            });
        }
    }

    /// Copies/moves each source into `dest_dir`, removing that item's
    /// colliding destination immediately before replacing it (never all
    /// destinations up front, so a later failure cannot leave the user
    /// with neither old nor new for not-yet-reached items). Stops at the
    /// first error.
    fn execute_paste(
        &mut self,
        sources: &[PathBuf],
        cut: bool,
        dest_dir: &Path,
        collisions: &[PathBuf],
        consume_clipboard: bool,
    ) {
        let mut result: Result<(), String> = Ok(());
        for source in sources {
            let Some(file_name) = source.file_name() else {
                continue;
            };
            let dst = dest_dir.join(file_name);
            if source == &dst {
                continue;
            }
            if collisions.contains(&dst) {
                if let Err(err) = delete_permanent(&dst) {
                    result = Err(err);
                    break;
                }
            }
            let op_result = if cut {
                move_entry(source, &dst)
            } else {
                copy_entry(source, &dst)
            };
            if let Err(err) = op_result {
                result = Err(err);
                break;
            }
        }
        self.refresh();
        if let Err(err) = result {
            let verb = if cut {
                "gagal memindahkan"
            } else {
                "gagal menyalin"
            };
            self.error = Some(format!("{verb}: {err}"));
        } else if cut && consume_clipboard {
            self.clipboard = None;
        }
    }

    /// Returns `true` when the name was accepted (executed or routed to an
    /// overwrite confirmation); `false` keeps the prompt open.
    fn confirm_name_prompt(&mut self, mode: &NamePromptMode, text: &str) -> bool {
        let name = text.trim();
        if !is_valid_name(name) {
            self.name_prompt_error =
                Some("Nama tidak boleh kosong atau mengandung '/'".to_string());
            return false;
        }
        self.name_prompt_error = None;
        match mode {
            NamePromptMode::NewFolder { dest_dir } => {
                self.create_named(CreateKind::Folder, dest_dir, name)
            }
            NamePromptMode::NewFile { dest_dir } => {
                self.create_named(CreateKind::File, dest_dir, name)
            }
            NamePromptMode::Rename { from } => self.rename_named(from, name),
            NamePromptMode::Compress { sources, dest_dir } => {
                let dest = dest_dir.join(name);
                match compress_to_zip(sources, &dest) {
                    Ok(()) => {
                        self.refresh();
                        // Set AFTER refresh (refresh clears notices).
                        self.status_notice = Some(format!("Arsip dibuat: {name}"));
                    }
                    Err(err) => {
                        self.error = Some(format!("gagal membuat arsip: {err}"));
                    }
                }
            }
        }
        true
    }

    fn create_named(&mut self, kind: CreateKind, dest_dir: &Path, name: &str) {
        let dest = dest_dir.join(name);
        if path_exists(&dest) {
            self.pending_op = Some(PendingOp::ConfirmOverwriteNamed {
                from: None,
                to: dest,
                create_kind: Some(kind),
            });
            return;
        }
        let result = match kind {
            CreateKind::Folder => create_dir(&dest),
            CreateKind::File => create_empty_file(&dest),
        };
        if result.is_ok() {
            self.set_single_selection(&dest);
        }
        self.refresh();
        if let Err(err) = result {
            let what = match kind {
                CreateKind::Folder => "gagal membuat folder",
                CreateKind::File => "gagal membuat file",
            };
            self.error = Some(format!("{what}: {err}"));
        }
    }

    fn rename_named(&mut self, from: &Path, name: &str) {
        let parent = from
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.navigator.current.clone());
        let to = parent.join(name);
        if to == from {
            return;
        }
        if path_exists(&to) {
            self.pending_op = Some(PendingOp::ConfirmOverwriteNamed {
                from: Some(from.to_path_buf()),
                to,
                create_kind: None,
            });
            return;
        }
        let result = rename_entry(from, &to);
        if result.is_ok() {
            self.retarget_selection_path(from, &to);
            // Retarget every open session of the renamed file
            // (active or background), or a later save would recreate
            // the old path. Cached RunPlan: same-dir rename keeps
            // extension/cwd, so no recompute (see helper).
            retarget_sessions(&mut self.sessions, from, &to);
        }
        self.refresh();
        if let Err(err) = result {
            self.error = Some(format!("gagal mengganti nama: {err}"));
        }
    }

    fn execute_overwrite_named(
        &mut self,
        from: Option<PathBuf>,
        to: PathBuf,
        create_kind: Option<CreateKind>,
    ) {
        let context = match (&from, create_kind) {
            (Some(_), _) => "gagal mengganti nama",
            (None, Some(CreateKind::Folder)) => "gagal membuat folder",
            (None, Some(CreateKind::File)) => "gagal membuat file",
            (None, None) => "gagal menimpa",
        };
        if matches!((&from, create_kind), (None, None)) {
            // Unreachable today; refuse before touching `to` so a future
            // construction cannot silently destroy the destination.
            self.error = Some("gagal menimpa: tidak ada sumber untuk ditimpa, ya.".to_string());
            return;
        }
        let mut result = delete_permanent(&to);
        if result.is_ok() {
            result = match (&from, create_kind) {
                (Some(from), _) => rename_entry(from, &to),
                (None, Some(CreateKind::Folder)) => create_dir(&to),
                (None, Some(CreateKind::File)) => create_empty_file(&to),
                (None, None) => Err("tidak ada sumber untuk ditimpa, ya.".to_string()),
            };
        }
        if result.is_ok() {
            if let Some(from) = &from {
                self.retarget_selection_path(from, &to);
                // Same rename retarget as `rename_named` (overwrite-
                // confirmed rename of the open file, any tab).
                retarget_sessions(&mut self.sessions, from, &to);
            } else {
                self.set_single_selection(&to);
            }
        }
        self.refresh();
        if let Err(err) = result {
            self.error = Some(format!("{context}: {err}"));
        }
    }

    fn execute_permanent_delete(&mut self, targets: &[PathBuf]) {
        let mut result: Result<(), String> = Ok(());
        for target in targets {
            if let Err(err) = delete_permanent(target) {
                result = Err(err);
                break;
            }
        }
        self.refresh();
        if let Err(err) = result {
            self.error = Some(format!("gagal menghapus permanen: {err}"));
        }
    }

    fn show_pending_op(&mut self, ctx: &egui::Context) {
        let Some(op) = self.pending_op.take() else {
            return;
        };
        match op {
            PendingOp::NamePrompt { mode, text } => self.show_name_prompt(ctx, mode, text),
            PendingOp::ConfirmOverwrite {
                sources,
                cut,
                dest_dir,
                collisions,
                consume_clipboard,
            } => self.show_confirm_overwrite(
                ctx,
                sources,
                cut,
                dest_dir,
                collisions,
                consume_clipboard,
            ),
            PendingOp::ConfirmOverwriteNamed {
                from,
                to,
                create_kind,
            } => self.show_confirm_overwrite_named(ctx, from, to, create_kind),
            PendingOp::ConfirmPermanentDelete { targets } => {
                self.show_confirm_permanent_delete(ctx, targets)
            }
            PendingOp::Properties { entry } => self.show_properties(ctx, entry),
            PendingOp::PropertiesMulti { entries } => self.show_properties_multi(ctx, entries),
            PendingOp::ConfirmTrashDelete { entries } => {
                self.show_confirm_trash_delete(ctx, entries)
            }
            PendingOp::ConfirmEmptyTrash => self.show_confirm_empty_trash(ctx),
            PendingOp::CopyMoveTo { sources, cut, text } => {
                self.show_copy_move_to(ctx, sources, cut, text)
            }
        }
    }

    fn show_name_prompt(&mut self, ctx: &egui::Context, mode: NamePromptMode, mut text: String) {
        let title = match &mode {
            NamePromptMode::NewFolder { .. } => "New Folder",
            NamePromptMode::NewFile { .. } => "New File",
            NamePromptMode::Rename { .. } => "Rename",
            NamePromptMode::Compress { .. } => "Compress",
        };
        let prompt_error = self.name_prompt_error.clone();
        let original = text.clone();
        #[derive(PartialEq)]
        enum Outcome {
            Stay,
            Confirm,
            Cancel,
        }
        let mut outcome = Outcome::Stay;
        let mut open = true;
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label("Nama:");
                let response = ui.add(egui::TextEdit::singleline(&mut text).desired_width(220.0));
                if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    outcome = Outcome::Confirm;
                }
                if let Some(err) = &prompt_error {
                    ui.label(egui::RichText::new(err).color(egui::Color32::RED));
                }
                ui.horizontal(|ui| {
                    if ui.button("Batal").clicked() {
                        outcome = Outcome::Cancel;
                    }
                    let valid = is_valid_name(&text);
                    if ui.add_enabled(valid, egui::Button::new("OK")).clicked() {
                        outcome = Outcome::Confirm;
                    }
                });
            });
        if text != original {
            self.name_prompt_error = None;
        }
        match outcome {
            Outcome::Confirm => {
                if !self.confirm_name_prompt(&mode, &text) {
                    self.pending_op = Some(PendingOp::NamePrompt { mode, text });
                }
            }
            Outcome::Cancel => {}
            Outcome::Stay => {
                if open {
                    self.pending_op = Some(PendingOp::NamePrompt { mode, text });
                }
            }
        }
    }

    fn show_confirm_overwrite(
        &mut self,
        ctx: &egui::Context,
        sources: Vec<PathBuf>,
        cut: bool,
        dest_dir: PathBuf,
        collisions: Vec<PathBuf>,
        consume_clipboard: bool,
    ) {
        #[derive(PartialEq)]
        enum Outcome {
            Stay,
            Confirm,
            Cancel,
        }
        let mut outcome = Outcome::Stay;
        let mut open = true;
        egui::Window::new("Timpa?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label("Item berikut sudah ada di folder tujuan dan akan ditimpa:");
                for collision in &collisions {
                    ui.label(collision.display().to_string());
                }
                ui.horizontal(|ui| {
                    if ui.button("Batal").clicked() {
                        outcome = Outcome::Cancel;
                    }
                    if ui.button("Timpa").clicked() {
                        outcome = Outcome::Confirm;
                    }
                });
            });
        match outcome {
            Outcome::Confirm => {
                self.execute_paste(&sources, cut, &dest_dir, &collisions, consume_clipboard);
            }
            Outcome::Cancel => {}
            Outcome::Stay => {
                if open {
                    self.pending_op = Some(PendingOp::ConfirmOverwrite {
                        sources,
                        cut,
                        dest_dir,
                        collisions,
                        consume_clipboard,
                    });
                }
            }
        }
    }

    fn show_confirm_overwrite_named(
        &mut self,
        ctx: &egui::Context,
        from: Option<PathBuf>,
        to: PathBuf,
        create_kind: Option<CreateKind>,
    ) {
        #[derive(PartialEq)]
        enum Outcome {
            Stay,
            Confirm,
            Cancel,
        }
        let mut outcome = Outcome::Stay;
        let mut open = true;
        egui::Window::new("Timpa?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label("Item berikut sudah ada dan akan ditimpa:");
                ui.label(to.display().to_string());
                ui.horizontal(|ui| {
                    if ui.button("Batal").clicked() {
                        outcome = Outcome::Cancel;
                    }
                    if ui.button("Timpa").clicked() {
                        outcome = Outcome::Confirm;
                    }
                });
            });
        match outcome {
            Outcome::Confirm => {
                self.execute_overwrite_named(from, to, create_kind);
            }
            Outcome::Cancel => {}
            Outcome::Stay => {
                if open {
                    self.pending_op = Some(PendingOp::ConfirmOverwriteNamed {
                        from,
                        to,
                        create_kind,
                    });
                }
            }
        }
    }

    fn show_confirm_permanent_delete(&mut self, ctx: &egui::Context, targets: Vec<PathBuf>) {
        #[derive(PartialEq)]
        enum Outcome {
            Stay,
            Confirm,
            Cancel,
        }
        let mut outcome = Outcome::Stay;
        let mut open = true;
        egui::Window::new("Hapus Permanen")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label("Item berikut akan dihapus permanen dan tidak bisa dikembalikan:");
                for target in &targets {
                    ui.label(target.display().to_string());
                }
                ui.horizontal(|ui| {
                    if ui.button("Batal").clicked() {
                        outcome = Outcome::Cancel;
                    }
                    if ui
                        .button(egui::RichText::new("Hapus Permanen").color(egui::Color32::RED))
                        .clicked()
                    {
                        outcome = Outcome::Confirm;
                    }
                });
            });
        match outcome {
            Outcome::Confirm => {
                self.execute_permanent_delete(&targets);
            }
            Outcome::Cancel => {}
            Outcome::Stay => {
                if open {
                    self.pending_op = Some(PendingOp::ConfirmPermanentDelete { targets });
                }
            }
        }
    }

    fn show_properties(&mut self, ctx: &egui::Context, entry: Entry) {
        let mut open = true;
        let mut close_clicked = false;
        egui::Window::new("Properties")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                egui::Grid::new("properties").num_columns(2).show(ui, |ui| {
                    ui.label("Name");
                    ui.label(&entry.name);
                    ui.end_row();
                    ui.label("Type");
                    ui.label(entry_type_label(&entry));
                    ui.end_row();
                    ui.label(if entry.is_dir { "Contents" } else { "Size" });
                    if entry.is_dir {
                        match count_dir_entries(&entry.path) {
                            Some(count) => {
                                ui.label(format!("{count} items"));
                            }
                            None => {
                                ui.label("-");
                            }
                        }
                    } else {
                        ui.label(
                            entry
                                .size
                                .map(format_size)
                                .unwrap_or_else(|| "-".to_string()),
                        );
                    }
                    ui.end_row();
                    ui.label("Modified");
                    let modified = format_modified(entry.modified);
                    ui.label(if modified.is_empty() {
                        "-"
                    } else {
                        modified.as_str()
                    });
                    ui.end_row();
                    ui.label("Mode (octal)");
                    ui.label(
                        entry
                            .mode
                            .map(|mode| format!("0o{:o}", mode & 0o7777))
                            .unwrap_or_else(|| "-".to_string()),
                    );
                    ui.end_row();
                });
                if ui.button("Close").clicked() {
                    close_clicked = true;
                }
            });
        if open && !close_clicked {
            self.pending_op = Some(PendingOp::Properties { entry });
        }
    }

    /// Aggregate properties for a multi-selection: item count,
    /// folder count, and total size of the selected files
    /// (directories carry no size and are skipped).
    fn show_properties_multi(&mut self, ctx: &egui::Context, entries: Vec<Entry>) {
        let folder_count = entries.iter().filter(|entry| entry.is_dir).count();
        let total_size: u64 = entries
            .iter()
            .filter(|entry| !entry.is_dir)
            .filter_map(|entry| entry.size)
            .sum();
        let count = entries.len();
        let mut open = true;
        let mut close_clicked = false;
        egui::Window::new("Properties")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                egui::Grid::new("properties-multi")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.label("Items");
                        ui.label(format!("{count}"));
                        ui.end_row();
                        ui.label("Folders");
                        ui.label(format!("{folder_count}"));
                        ui.end_row();
                        ui.label("Files");
                        ui.label(format!("{}", count - folder_count));
                        ui.end_row();
                        ui.label("Total size");
                        ui.label(format_size(total_size));
                        ui.end_row();
                    });
                if ui.button("Close").clicked() {
                    close_clicked = true;
                }
            });
        if open && !close_clicked {
            self.pending_op = Some(PendingOp::PropertiesMulti { entries });
        }
    }

    /// Opens `path` in a Reader tab (U-D1): activates an existing
    /// session for the same absolutized path, otherwise builds and
    /// pushes a new one. Activating/opening commits the outgoing
    /// session's drafts first and stops any active run (preserved
    /// from the single-reader replace behavior). At `MAX_SESSIONS`
    /// a new path fails with the existing error dialog and existing
    /// sessions are preserved.
    fn open_reader(&mut self, ctx: &egui::Context, path: PathBuf) {
        let abs_path = absolutize(&path);
        if let Some(idx) = session_index_by_path(&self.sessions, &abs_path) {
            self.activate_session(idx);
            return;
        }
        if self.sessions.len() >= MAX_SESSIONS {
            self.error = Some(format!(
                "Sudah {MAX_SESSIONS} tab terbuka. Tutup dulu salah satu tab."
            ));
            return;
        }
        // Commit outgoing drafts before switching, like tab clicks.
        if let Some(state) = self.reader_mut() {
            commit_reader_draft(state);
            reader_set_confirm_close(state, false);
        }
        self.quit_after_reader_confirm = false;
        self.reader_page_error = None;
        self.stop_run();
        self.show_missing_tools = false;
        let state = build_reader_state(ctx, abs_path);
        self.sessions.push(state);
        self.active_session = self.sessions.len() - 1;
    }

    /// Activates session `idx`: commits the outgoing session's
    /// drafts (switching tabs must not lose a grid/rename draft),
    /// disarms its close confirmation and any pending quit, stops
    /// the active run, and clears per-session transient banners.
    fn activate_session(&mut self, idx: usize) {
        if idx >= self.sessions.len() {
            return;
        }
        if idx != self.active_session {
            if let Some(state) = self.reader_mut() {
                commit_reader_draft(state);
                reader_set_confirm_close(state, false);
            }
            self.active_session = idx;
        } else if let Some(state) = self.reader_mut() {
            commit_reader_draft(state);
        }
        self.quit_after_reader_confirm = false;
        self.reader_page_error = None;
        self.stop_run();
        self.show_missing_tools = false;
    }

    fn show_reader(&mut self, ctx: &egui::Context) {
        // Whether the dirty confirmation was already showing before this
        // frame's routing (an open requested this frame does not count).
        let confirm_was_showing = reader_confirm_showing(self.reader());
        if let Some(path) = self.reader_request.take() {
            // Tabs keep dirty sessions open, so opening another file
            // never needs a dirty confirmation (U-D1): `open_reader`
            // dedupes/activates or adds a tab (committing drafts and
            // stopping any run on the way).
            self.open_reader(ctx, path);
        }
        if self.sessions.is_empty() {
            self.quit_after_reader_confirm = false;
            self.stop_run();
            self.run_output_rect = None;
            self.show_missing_tools = false;
            return;
        }
        if self.active_session >= self.sessions.len() {
            self.active_session = self.sessions.len() - 1;
        }
        let active_idx = self.active_session;
        // Tab-bar data for this frame (labels + dirty dots), taken
        // before the active state is removed for rendering below.
        let tab_infos: Vec<(String, bool)> = self
            .sessions
            .iter()
            .map(|s| (tab_label(reader_path(s)), reader_is_dirty(s)))
            .collect();
        // Remove the active session so the window closure can borrow
        // `self` freely; it is reinserted at `active_idx` on every
        // non-closing path below (closing paths drop it and activate
        // a neighbour instead).
        let mut state = self.sessions.remove(active_idx);
        let state_path = match &state {
            ReaderState::Text { path, .. }
            | ReaderState::Image { path, .. }
            | ReaderState::Pdf { path, .. }
            | ReaderState::Docx { path, .. }
            | ReaderState::Csv { path, .. }
            | ReaderState::Xlsx { path, .. }
            | ReaderState::Mermaid { path, .. }
            | ReaderState::Archive { path, .. }
            | ReaderState::Error { path, .. } => path.clone(),
        };
        // Poll async image/PDF workers before rendering: results land
        // as textures (errors via the existing Error state / page-error
        // banner), and a pending worker keeps frames coming.
        let mut image_error: Option<String> = None;
        match &mut state {
            ReaderState::Image {
                path: image_path,
                texture,
                size,
                rx,
                ..
            } => {
                let poll = rx.as_ref().map(|r| r.try_recv());
                match poll {
                    Some(Ok(Ok((rgba, dw, dh, ow, oh)))) => {
                        *rx = None;
                        let image = egui::ColorImage::from_rgba_unmultiplied(
                            [dw as usize, dh as usize],
                            &rgba,
                        );
                        *texture = Some(ctx.load_texture(
                            format!("reader-image-{}", image_path.display()),
                            image,
                            egui::TextureOptions::default(),
                        ));
                        *size = egui::vec2(ow as f32, oh as f32);
                    }
                    Some(Ok(Err(err))) => {
                        *rx = None;
                        image_error = Some(wrap_reader_error(ReaderKind::Image, &err));
                    }
                    Some(Err(mpsc::TryRecvError::Disconnected)) => {
                        *rx = None;
                        image_error = Some(wrap_reader_error(
                            ReaderKind::Image,
                            "gambarnya nggak selesai dimuat",
                        ));
                    }
                    Some(Err(mpsc::TryRecvError::Empty)) => {
                        ctx.request_repaint_after(Duration::from_millis(50));
                    }
                    None => {}
                }
            }
            ReaderState::Pdf {
                path: pdf_path,
                page,
                pages,
                displayed_page,
                cache,
                cache_order,
                pending,
                failed_page,
                page_jump_draft,
                ..
            } => {
                // Drain the single worker into the app buffer, then
                // take this session's results out of it (other tabs'
                // results stay buffered until they activate).
                self.drain_pdf_worker();
                let mut results: Vec<PdfResult> = Vec::new();
                let mut remaining: VecDeque<PdfResult> = VecDeque::new();
                while let Some(result) = self.pdf_pending_results.pop_front() {
                    if result.path() == *pdf_path {
                        results.push(result);
                    } else {
                        remaining.push_back(result);
                    }
                }
                self.pdf_pending_results = remaining;
                for result in results {
                    let result_page = result.page();
                    pending.remove(&result_page);
                    match result {
                        // Superseded while queued: clear pending, no
                        // banner, no cache entry. The ensure below
                        // re-enqueues if this was the current target.
                        PdfResult::Dropped { .. } => {}
                        PdfResult::Rendered {
                            page: result_page,
                            result: Ok((rgba, w, h)),
                            ..
                        } => {
                            let texture = ctx.load_texture(
                                format!("pdf-{}", result_page),
                                egui::ColorImage::from_rgba_unmultiplied(
                                    [w as usize, h as usize],
                                    &rgba,
                                ),
                                egui::TextureOptions::default(),
                            );
                            let is_current = result_page == *page;
                            pdf_cache_insert(
                                cache,
                                cache_order,
                                result_page,
                                texture,
                                [Some(*page), *displayed_page],
                            );
                            if is_current {
                                *displayed_page = Some(result_page);
                                *failed_page = None;
                                self.reader_page_error = None;
                                self.pdf_prefetch_neighbors(
                                    pdf_path,
                                    *pages,
                                    result_page,
                                    cache,
                                    pending,
                                );
                            }
                        }
                        PdfResult::Rendered {
                            page: result_page,
                            result: Err(err),
                            ..
                        } => {
                            // Only a failure of the requested page uses
                            // the banner (and keeps the previous page on
                            // screen); prefetch failures stay silent.
                            if result_page == *page {
                                if let Some(shown) = *displayed_page {
                                    *page = shown;
                                    // Reseed the jump field too, so it
                                    // matches the restored Page label
                                    // (same formatting as Prev/Next).
                                    *page_jump_draft = shown.to_string();
                                }
                                *failed_page = Some(result_page);
                                self.reader_page_error =
                                    Some(wrap_reader_error(ReaderKind::Pdf, &err));
                            }
                        }
                    }
                }
                // Ensure the current page is actually queued: covers
                // the initial page-1 request, requests the worker
                // collapse dropped (Dropped notice above), lost
                // buffer entries, and bounded-queue `Full` deferrals.
                // Runs after result processing, so a failure landing
                // this frame sets the banner and blocks the ensure
                // FOR THE FAILED PAGE — the Retry button owns
                // re-enqueueing that page. A stale banner must not
                // strand a different target page (turn away and back
                // before the worker drains left it pending but never
                // re-enqueued, with Retry hidden behind a shown
                // page), so the ensure also runs when the target
                // differs from `failed_page`.
                if !cache.contains_key(page)
                    && !self.pdf_inflight_contains(pdf_path, *page)
                    && (self.reader_page_error.is_none() || *failed_page != Some(*page))
                {
                    pending.insert(*page);
                    self.request_pdf_page(pdf_path, *page, false);
                }
                if !pending.is_empty() {
                    ctx.request_repaint_after(Duration::from_millis(50));
                }
            }
            _ => {}
        }
        if let Some(message) = image_error {
            state = ReaderState::Error {
                path: state_path.clone(),
                message,
            };
        }
        // Poll the run (if any) before rendering, then take the run
        // state out so the window closure below can render/mutate the
        // output panel; it is put back at the end of this fn (or
        // stopped + dropped on every reader-closing return path).
        if let Some(run) = self.run_state.as_mut() {
            poll_run_ui(run, ctx);
        }
        // U-G3: a terminal event just polled (Finished/Failed/
        // disconnect sets `running = false`) ends capture for
        // the run panel this same frame.
        if self.terminal_capture == Some(TerminalTarget::Run)
            && self.run_state.as_ref().is_none_or(|run| !run.running)
        {
            self.terminal_capture = None;
        }
        let mut run_ui = self.run_state.take();
        let mut run_clicked = false;
        // Local copy of the app-level PTY toggle (the window
        // closure cannot borrow `self`); written back after the
        // window, before the run-start handling below.
        let mut use_pty_local = self.use_pty;
        // Same shell-input focus condition as `handle_keyboard`
        // (previous-frame flag + still-allowed state), OR-ed into
        // both spreadsheet `render_grid` calls below so an Enter
        // submitting a shell command cannot start editing the
        // selected cell. Frame order in `update` is
        // handle_keyboard -> shell panel -> show_reader, and the
        // shell panel updates `shell_input_has_focus` as it
        // renders, so by reader render time this flag is current.
        let shell_input_suppresses_grid_keys = (self.shell_input_has_focus
            && self.shell_state.as_ref().is_some_and(|shell| {
                stdin_submit_allowed(shell.run.running, shell.run.stdin_closed)
            }))
            || self.terminal_capture.is_some();
        // A clicked compile-error location in the run output,
        // acted on after the window (same-file cursor placement
        // needs the buffer; other files go through the guarded
        // `reader_request` dispatch).
        let mut location_click: Option<(PathBuf, usize)> = None;
        let spreadsheet_sized = matches!(state, ReaderState::Csv { .. } | ReaderState::Xlsx { .. });
        let no_dialog_open = self.pending_op.is_none();
        let title = format!(
            "Reader — {}",
            state_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| state_path.display().to_string())
        );
        let page_error = self.reader_page_error.clone();
        let mut open = true;
        let mut close_clicked = false;
        let mut pending_page: Option<u32> = None;
        let mut pdf_retry_clicked = false;
        #[derive(PartialEq)]
        enum ConfirmAction {
            None,
            SaveAndClose,
            Discard,
            Cancel,
        }
        let mut confirm_action = ConfirmAction::None;
        let mut dirty_close_attempted = false;
        // Tab-bar clicks this frame (chip activation / active-tab X).
        let mut clicked_tab: Option<usize> = None;
        let mut tab_close_clicked = false;
        let mut reader_editor_focus = false;
        let mut find_input_focus = false;
        let mut run_input_focus = false;
        // U-G3 capture locals, applied to `self` right after the
        // window (before every closing return path below):
        // this frame's run output rect, a press inside it
        // (capture from the next frame), and the header chip's
        // toggle-off. `run_capture_active` is the
        // previous-frame state for the header indicator/border
        // and the Ctrl+Shift+F find-toggle gate.
        let run_capture_active = self.terminal_capture == Some(TerminalTarget::Run);
        let mut run_output_rect_local: Option<egui::Rect> = None;
        let mut run_capture_pressed = false;
        let mut run_capture_off = false;
        // Archive actions requested inside the window closure, acted
        // on after it closes (extraction + open/refresh need `self`).
        let mut archive_open_request: Option<String> = None;
        let mut archive_extract_clicked = false;
        // Extraction in flight (any archive): the Archive view's
        // Extract button + double-click extraction disable meanwhile.
        let extracting_now = self.extract_rx.is_some();
        // First-open placement/size: centered on screen and bounded
        // by it (screen minus 24px margins), wider for spreadsheets,
        // aspect-fitted for a PDF page whose texture is known.
        // `default_*` only applies the first time this window id is
        // shown in the session; afterwards the window stays freely
        // movable/resizable.
        // `content_rect` is what the deprecated `screen_rect` returned.
        let screen_rect = ctx.content_rect();
        let screen_size = screen_rect.size();
        let mut reader_size = reader_window_size(screen_size, spreadsheet_sized);
        // PDF: when a page texture is already known (tab switch back
        // to a cached page), fit the default size to the page aspect
        // inside those bounds. On first open the render is async and
        // the generic default applies; the page itself fits the
        // viewport at render time regardless.
        if let ReaderState::Pdf {
            cache,
            displayed_page,
            page,
            ..
        } = &state
        {
            if let Some(texture) = displayed_page
                .and_then(|p| cache.get(&p))
                .or_else(|| cache.get(page))
            {
                reader_size = fit_size(texture.size_vec2(), reader_size);
            }
        }
        let reader_pos = screen_rect.min + reader_window_pos(screen_size, reader_size).to_vec2();
        let window = egui::Window::new(title)
            .open(&mut open)
            .default_size(reader_size)
            .default_pos(reader_pos)
            .constrain(true);
        window.show(ctx, |ui| {
            // Tab bar (U-D1 v1): horiz. scrollable chips; the X is
            // rendered only on the active chip (documented
            // limitation) and closes the active tab like the
            // Reader window's own X.
            // id_salt: without it this always-present bar shares its
            // persistent ScrollArea id with the (mutually exclusive)
            // content scroll area below, whose vertical offset the
            // horizontal bar then resets every frame.
            egui::ScrollArea::horizontal()
                .id_salt("reader-tab-bar")
                .show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (idx, (label, dirty)) in tab_infos.iter().enumerate() {
                        let text = if *dirty {
                            format!("\u{25cf} {label}")
                        } else {
                            label.clone()
                        };
                        if ui
                            .add(egui::Button::new(text).selected(idx == active_idx))
                            .clicked()
                        {
                            clicked_tab = Some(idx);
                        }
                        if idx == active_idx && ui.button("\u{00d7}").clicked() {
                            tab_close_clicked = true;
                        }
                    }
                });
            });
            ui.separator();
            match &mut state {
                ReaderState::Text {
                    path,
                    preview,
                    buffer,
                    original,
                    editing,
                    save_error,
                    confirm_close,
                    highlight_cache,
                    line_ranges,
                    run_plan,
                    is_markdown,
                    preview_md,
                    md_cache_hash,
                    md_blocks,
                    md_code_jobs,
                    md_code_job_order,
                    find_bar_open,
                    find_query,
                    replace_text,
                    find_case,
                    find_current,
                    find_focus_pending,
                    text_view_cache,
                } => {
                    let truncated = preview.truncated;
                    let dirty = text_dirty(buffer, original);
                    if truncated {
                        ui.label(
                            "File-nya kepanjangan, jadi yang ditampilkan baru 2 MB pertama, ya.",
                        );
                        ui.separator();
                    }
                    // Toolbar. Toggling Edit <-> View only switches the
                    // rendering below: the buffer stays in memory either
                    // way (never discarded silently), so unsaved changes
                    // survive the toggle and the dirty-close guard below
                    // still applies in view mode.
                    ui.horizontal(|ui| {
                        if !truncated {
                            if *editing {
                                let save_clicked =
                                    ui.add_enabled(dirty, egui::Button::new("Save")).clicked();
                                if ui.button("View").clicked() {
                                    *editing = false;
                                    // View rows slice `buffer`; refresh
                                    // ranges after any edits made above.
                                    *line_ranges = compute_line_ranges(buffer);
                                }
                                // Find & Replace: edit mode only
                                // (truncated previews never edit).
                                if ui.button("Find").clicked() {
                                    *find_bar_open = !*find_bar_open;
                                    if *find_bar_open {
                                        *find_focus_pending = true;
                                    }
                                }
                                if save_clicked {
                                    match save_text_file(path, buffer) {
                                        Ok(()) => {
                                            *original = buffer.clone();
                                            *save_error = None;
                                        }
                                        Err(err) => {
                                            *save_error = Some(format!(
                                                "File-nya gagal disimpan, ya.\nDetail: {err}"
                                            ));
                                        }
                                    }
                                }
                            } else if ui.button("Edit").clicked() {
                                *editing = true;
                            }
                        }
                        // Markdown preview: view mode only (never while
                        // editing), markdown files only. It swaps the
                        // line view for rendered markdown over the same
                        // buffer; dirty/close guards are untouched.
                        if !*editing && *is_markdown {
                            let label = if *preview_md { "Text" } else { "Preview" };
                            if ui.button(label).clicked() {
                                *preview_md = !*preview_md;
                            }
                        }
                        if run_plan.is_some() {
                            let running_now = run_ui.as_ref().is_some_and(|run| run.running);
                            let run_label = if running_now { "Running…" } else { "Run" };
                            if ui
                                .add_enabled(!running_now, egui::Button::new(run_label))
                                .clicked()
                            {
                                run_clicked = true;
                            }
                            // PTY toggle: app-level (persisted via the
                            // local write-back after the window),
                            // disabled while a run is active. This
                            // toolbar checkbox (next to Run) is the
                            // single toggle — no duplicate in the
                            // output panel header.
                            ui.add_enabled(
                                !running_now,
                                egui::Checkbox::new(&mut use_pty_local, "Terminal (PTY)"),
                            );
                        }
                        if dirty {
                            ui.label("\u{2022} modified");
                        }
                        if ui.button("Close").clicked() {
                            if dirty {
                                *confirm_close = true;
                                dirty_close_attempted = true;
                            } else {
                                close_clicked = true;
                            }
                        }
                    });
                    if let Some(err) = save_error.clone() {
                        ui.label(egui::RichText::new(err).color(egui::Color32::RED));
                    }
                    if *editing && buffer.len() > HIGHLIGHT_MAX_BYTES {
                        ui.label("Highlight off (large file)");
                    }
                    // Ctrl+Shift+F toggles the find bar (plain Ctrl+F
                    // stays the main-window file search; see
                    // `handle_keyboard`). Edit mode only: truncated
                    // previews cannot edit, so they cannot find/replace.
                    if *editing && !truncated && no_dialog_open && !run_capture_active {
                        let toggle_find = ui.input(|i| {
                            i.modifiers.ctrl && i.modifiers.shift && i.key_pressed(egui::Key::F)
                        });
                        if toggle_find {
                            *find_bar_open = !*find_bar_open;
                            if *find_bar_open {
                                *find_focus_pending = true;
                            }
                        }
                    }
                    if *editing && !truncated && *find_bar_open {
                        // Recomputed every frame while open (cheap
                        // memmem over ≤2 MiB); the current index is
                        // clamped back into range after any edit.
                        let matches = find_all_matches(buffer, find_query, *find_case);
                        *find_current = clamp_find_current(*find_current, matches.len());
                        let has_matches = !matches.is_empty();
                        let query_len = find_query.len();
                        let mut prev_clicked = false;
                        let mut next_clicked = false;
                        let mut replace_clicked = false;
                        let mut replace_all_clicked = false;
                        let mut close_clicked_bar = false;
                        ui.horizontal_wrapped(|ui| {
                            let find_resp = ui.add(
                                egui::TextEdit::singleline(find_query)
                                    .hint_text("Find")
                                    .desired_width(160.0),
                            );
                            if *find_focus_pending {
                                find_resp.request_focus();
                                *find_focus_pending = false;
                            }
                            find_input_focus = find_input_focus || find_resp.has_focus();
                            if find_resp.has_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                            {
                                next_clicked = true;
                            }
                            ui.checkbox(find_case, "Match case");
                            prev_clicked = ui
                                .add_enabled(has_matches, egui::Button::new("Prev"))
                                .clicked();
                            next_clicked = next_clicked
                                || ui
                                    .add_enabled(has_matches, egui::Button::new("Next"))
                                    .clicked();
                            if !find_query.is_empty() {
                                if matches.is_empty() {
                                    ui.label("No matches");
                                } else {
                                    match *find_current {
                                        Some(idx) => {
                                            ui.label(format!(
                                                "{} of {} matches",
                                                idx + 1,
                                                matches.len()
                                            ));
                                        }
                                        None => {
                                            ui.label(format!("{} matches", matches.len()));
                                        }
                                    }
                                }
                            }
                            let replace_resp = ui.add(
                                egui::TextEdit::singleline(replace_text)
                                    .hint_text("Replace")
                                    .desired_width(160.0),
                            );
                            find_input_focus = find_input_focus || replace_resp.has_focus();
                            replace_clicked = ui
                                .add_enabled(has_matches, egui::Button::new("Replace"))
                                .clicked();
                            replace_all_clicked = ui
                                .add_enabled(has_matches, egui::Button::new("Replace All"))
                                .clicked();
                            close_clicked_bar = ui.button("\u{00d7}").clicked();
                        });
                        if close_clicked_bar {
                            *find_bar_open = false;
                        } else if prev_clicked {
                            if let Some(idx) = find_prev_index(*find_current, matches.len()) {
                                *find_current = Some(idx);
                                let start = matches[idx];
                                set_editor_cursor(ui.ctx(), buffer, start, start + query_len);
                            }
                        } else if next_clicked {
                            if let Some(idx) = find_next_index(*find_current, matches.len()) {
                                *find_current = Some(idx);
                                let start = matches[idx];
                                set_editor_cursor(ui.ctx(), buffer, start, start + query_len);
                            }
                        } else if replace_clicked {
                            let current_start =
                                (*find_current).and_then(|idx| matches.get(idx).copied());
                            if let Some(start) = current_start {
                                buffer
                                    .replace_range(start..start + query_len, replace_text.as_str());
                                // Advance to the next match after the
                                // inserted text (no wrap: if none, the
                                // current index clears and Next wraps
                                // to the first match).
                                let new_matches = find_all_matches(buffer, find_query, *find_case);
                                let after = start + replace_text.len();
                                match find_index_at_or_after(&new_matches, after) {
                                    Some(next_idx) => {
                                        *find_current = Some(next_idx);
                                        let next_start = new_matches[next_idx];
                                        set_editor_cursor(
                                            ui.ctx(),
                                            buffer,
                                            next_start,
                                            next_start + query_len,
                                        );
                                    }
                                    None => {
                                        *find_current = None;
                                    }
                                }
                            }
                        } else if replace_all_clicked && has_matches {
                            let first = matches[0];
                            *buffer =
                                replace_all_matches(buffer, &matches, query_len, replace_text);
                            let new_matches = find_all_matches(buffer, find_query, *find_case);
                            *find_current = if new_matches.is_empty() {
                                None
                            } else {
                                Some(0)
                            };
                            let end = first + replace_text.len();
                            set_editor_cursor(ui.ctx(), buffer, first, end);
                        }
                    }
                    // Ctrl+S saves only from edit mode on a non-truncated
                    // text file; opening/viewing/toggling never writes.
                    if *editing && !truncated && dirty && no_dialog_open {
                        let ctrl_s = ui.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::S));
                        if ctrl_s {
                            match save_text_file(path, buffer) {
                                Ok(()) => {
                                    *original = buffer.clone();
                                    *save_error = None;
                                }
                                Err(err) => {
                                    *save_error = Some(format!(
                                        "File-nya gagal disimpan, ya.\nDetail: {err}"
                                    ));
                                }
                            }
                        }
                    }
                    // When the output panel is showing it gets the
                    // bottom strip; the editor/view area takes the rest.
                    // Always finite: an unbounded ScrollArea inside the
                    // Reader Window grows to its content height (window
                    // capped by screen), leaving zero scroll range.
                    let run_reserve = if run_ui.is_some() {
                        RUN_OUTPUT_PANEL_HEIGHT
                    } else {
                        0.0
                    };
                    let editor_max_height =
                        (ui.available_height() - run_reserve).max(60.0);
                    if *editing && !truncated {
                        // Highlighted editable editor. The layouter caches
                        // the syntect job per buffer hash (in the state's
                        // Arc<Mutex<..>>), so unchanged text is not
                        // re-highlighted every frame.
                        let cache = Arc::clone(highlight_cache);
                        let edit_path = path.clone();
                        let mut layouter =
                            |ui: &egui::Ui, text: &dyn egui::TextBuffer, wrap_width: f32| {
                                let font_id = ui
                                    .style()
                                    .text_styles
                                    .get(&egui::TextStyle::Monospace)
                                    .cloned()
                                    .unwrap_or_else(|| egui::FontId::monospace(14.0));
                                let text_str = text.as_str();
                                if text_str.len() > HIGHLIGHT_MAX_BYTES {
                                    // Large buffer: plain job, no syntect
                                    // call and no cache entry (see toolbar notice).
                                    let mut job = build_plain_layout_job(
                                        text_str,
                                        &font_id,
                                        egui::Color32::LIGHT_GRAY,
                                    );
                                    job.wrap.max_width = wrap_width;
                                    job.wrap.break_anywhere = true;
                                    return ui.fonts_mut(|f| f.layout_job(job));
                                }
                                let mut hasher = DefaultHasher::new();
                                text_str.hash(&mut hasher);
                                let hash = hasher.finish();
                                let cached = cache.lock().ok().and_then(|guard| {
                                    guard.as_ref().and_then(|entry| {
                                        if entry.hash == hash && entry.font_id == font_id {
                                            Some(entry.job.clone())
                                        } else {
                                            None
                                        }
                                    })
                                });
                                let template = cached.unwrap_or_else(|| {
                                    let job = build_highlighted_layout_job(
                                        text_str, &edit_path, &font_id,
                                    );
                                    if let Ok(mut guard) = cache.lock() {
                                        *guard = Some(HighlightCache {
                                            hash,
                                            font_id: font_id.clone(),
                                            job: job.clone(),
                                        });
                                    }
                                    job
                                });
                                let mut job = template;
                                job.wrap.max_width = wrap_width;
                                job.wrap.break_anywhere = true;
                                ui.fonts_mut(|f| f.layout_job(job))
                            };
                        egui::ScrollArea::both()
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                )
                            .max_height(editor_max_height)
                            .show(ui, |ui| {
                                let editor_font = ui
                                    .style()
                                    .text_styles
                                    .get(&egui::TextStyle::Monospace)
                                    .cloned()
                                    .unwrap_or_else(|| egui::FontId::monospace(14.0));
                                let editor_response = ui.add(
                                    egui::TextEdit::multiline(buffer)
                                        .id(egui::Id::new(READER_EDITOR_ID))
                                        .font(editor_font)
                                        .desired_width(f32::INFINITY)
                                        .layouter(&mut layouter),
                                );
                                reader_editor_focus = editor_response.has_focus();
                            });
                    } else if *preview_md && *is_markdown {
                        // Rendered markdown over the current view buffer
                        // (the same buffer the line view slices):
                        // read-only, so dirty state cannot change here.
                        // Memoized: pulldown parsing (and mermaid
                        // parsing inside it) re-runs only when the
                        // buffer hash changed; per-frame work is
                        // widget rendering over the cached blocks.
                        let file_dir = path.parent().map(|dir| dir.to_path_buf());
                        let base_dir = file_dir.as_deref().unwrap_or_else(|| Path::new(""));
                        if md_cache_needs_rebuild(*md_cache_hash, buffer, base_dir) {
                            *md_blocks = build_markdown_blocks(buffer, base_dir);
                            *md_cache_hash = Some(md_cache_key(buffer, base_dir));
                        }
                        egui::ScrollArea::vertical()
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                )
                            .max_height(editor_max_height)
                            .show(ui, |ui| {
                                render_markdown_blocks(
                                    ui,
                                    md_blocks,
                                    md_code_jobs,
                                    md_code_job_order,
                                    0,
                                );
                            });
                    } else if buffer.is_empty() {
                        egui::ScrollArea::both()
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                )
                            .max_height(editor_max_height)
                            .show(ui, |ui| {
                                ui.label("(file kosong)");
                            });
                    } else if line_ranges.len() <= TEXT_VIEW_WRAP_MAX_LINES {
                        // Wrapped view (normal-sized files): one
                        // wrapped label of the full buffer, so long
                        // lines wrap instead of clipping at the right
                        // edge with an invisible horizontal scroll.
                        // The galley comes from the single-entry
                        // cache (`wrapped_text_galley`): rendering
                        // the cached `Arc` avoids cloning the whole
                        // buffer into a fresh `RichText` every frame.
                        egui::ScrollArea::vertical()
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                )
                            .max_height(editor_max_height)
                            .show(ui, |ui| {
                                let galley = wrapped_text_galley(
                                    ui,
                                    text_view_cache,
                                    buffer,
                                    ui.available_width(),
                                );
                                ui.add(egui::Label::new(galley));
                            });
                    } else {
                        // Virtualized view (large files): only visible
                        // lines are laid out, sliced from `buffer` via
                        // the ranges computed at open / on returning
                        // to view. Long lines do not wrap
                        // (`TextWrapMode::Extend` plus horizontal
                        // scrolling), which reads sanely for code/log
                        // files; the hint points at Edit's wrapping.
                        ui.label(
                            egui::RichText::new(
                                "Baris panjang terpotong \u{2014} pakai Edit untuk wrap",
                            )
                            .weak(),
                        );
                        let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
                        let total_rows = line_ranges.len();
                        egui::ScrollArea::both()
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                )
                            .max_height(editor_max_height)
                            .show_rows(ui, row_height, total_rows, |ui, row_range| {
                                for row in row_range {
                                    let Some(&(start, end)) = line_ranges.get(row) else {
                                        continue;
                                    };
                                    let slice = line_display_slice(buffer, (start, end));
                                    let text = if slice.is_empty() { " " } else { slice };
                                    ui.add(
                                        egui::Label::new(egui::RichText::new(text).monospace())
                                            .wrap_mode(egui::TextWrapMode::Extend),
                                    );
                                }
                            });
                    }
                    if run_ui.is_some() {
                        ui.separator();
                        let (status_text, status_failed, is_running, run_used_pty) =
                            run_ui.as_ref().map_or((None, false, false, false), |run| {
                                (
                                    run.status.clone(),
                                    run.failed,
                                    run.running,
                                    run.run_used_pty,
                                )
                            });
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Output").strong());
                            if run_used_pty {
                                ui.label(
                                    egui::RichText::new("PTY: stdout+stderr merged")
                                        .small()
                                        .color(egui::Color32::GRAY),
                                );
                            }
                            if let Some(status) = &status_text {
                                let mut rich = egui::RichText::new(status).strong();
                                if status_failed {
                                    rich = rich.color(egui::Color32::from_rgb(255, 120, 120));
                                }
                                ui.label(rich);
                            } else if is_running {
                                ui.label("Running…");
                            }
                            if run_capture_active {
                                // Piped runs have no line discipline:
                                // Ctrl+C arrives as a plain 0x03 byte,
                                // so say so instead of implying a
                                // working interrupt (PTY runs/shell
                                // are unaffected).
                                let (chip, hint) = if run_used_pty {
                                    (
                                        "Terminal capture",
                                        "capture \u{2014} klik di luar untuk keluar",
                                    )
                                } else {
                                    (
                                        "Terminal capture (pipe)",
                                        "capture (pipe) \u{2014} Ctrl+C tidak berlaku di mode pipe; klik di luar untuk keluar",
                                    )
                                };
                                if ui.add(egui::Button::new(chip).selected(true)).clicked() {
                                    run_capture_off = true;
                                }
                                ui.label(
                                    egui::RichText::new(hint)
                                        .small()
                                        .color(egui::Color32::from_rgb(70, 120, 200)),
                                );
                            }
                            if is_running && ui.button("Stop").clicked() {
                                if let Some(run) = run_ui.as_mut() {
                                    if let Some(handle) = run.handle.as_ref() {
                                        handle.stop();
                                    }
                                }
                            }
                            if ui.button("Clear").clicked() {
                                if let Some(run) = run_ui.as_mut() {
                                    run.lines.clear();
                                }
                            }
                        });
                        let stick_to_bottom = run_ui
                            .as_ref()
                            .is_some_and(|run| run.running || run.output_changed);
                        let (mono_cw, mono_lh) = mono_char_size(ui);
                        let run_inner = egui::ScrollArea::vertical()
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                )
                            .id_salt("reader-run-output")
                            .auto_shrink([false, false])
                            .max_height(RUN_OUTPUT_PANEL_HEIGHT - 84.0)
                            .show(ui, |ui| {
                                let mut last_response = None;
                                if let Some(run) = run_ui.as_ref() {
                                    // Display window only: render the
                                    // trailing lines, note the hidden rest.
                                    let hidden = run
                                        .lines
                                        .len()
                                        .saturating_sub(RUN_OUTPUT_DISPLAY_MAX_LINES);
                                    if hidden > 0 {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "… {hidden} earlier lines hidden"
                                            ))
                                            .small()
                                            .color(egui::Color32::GRAY),
                                        );
                                    }
                                    for (kind, text) in &run.lines[hidden..] {
                                        let color = run_line_color(*kind);
                                        // ANSI stripped at render time
                                        // (storage stays raw): PTY
                                        // programs and `--color` compiler
                                        // output become readable here.
                                        let stripped = strip_ansi(text);
                                        let shown = if stripped.is_empty() {
                                            " ".to_string()
                                        } else {
                                            stripped
                                        };
                                        let location = match kind {
                                            RunLineKind::Stdout | RunLineKind::Stderr => {
                                                parse_location_ref(&shown, &run.run_cwd)
                                            }
                                            _ => None,
                                        };
                                        if let Some(target) = location {
                                            let response = ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(shown)
                                                        .monospace()
                                                        .color(color)
                                                        .underline(),
                                                )
                                                .wrap_mode(egui::TextWrapMode::Extend)
                                                .sense(egui::Sense::click()),
                                            );
                                            if response.hovered() {
                                                ui.ctx().set_cursor_icon(
                                                    egui::CursorIcon::PointingHand,
                                                );
                                            }
                                            if response.clicked() {
                                                location_click = Some(target);
                                            }
                                            last_response = Some(response);
                                        } else {
                                            last_response = Some(
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(shown)
                                                            .monospace()
                                                            .color(color),
                                                    )
                                                    .wrap_mode(egui::TextWrapMode::Extend),
                                                ),
                                            );
                                        }
                                    }
                                }
                                if stick_to_bottom {
                                    if let Some(response) = last_response {
                                        response.scroll_to_me(Some(egui::Align::BOTTOM));
                                    }
                                }
                            });
                        // U-G3: remember this frame's output rect
                        // (the outside-press exit test reads it
                        // next frame) and note a press inside it —
                        // pressed, not clicked, so a press-drag-out
                        // still captures; capture itself takes
                        // effect next frame. While captured,
                        // outline the output area. Applied to
                        // `self` right after the window closes.
                        run_output_rect_local = Some(run_inner.inner_rect);
                        if is_running
                            && ui.input(|i| {
                                i.pointer.primary_pressed()
                                    && i.pointer
                                        .interact_pos()
                                        .is_some_and(|pos| run_inner.inner_rect.contains(pos))
                            })
                        {
                            run_capture_pressed = true;
                        }
                        if run_capture_active {
                            ui.painter().rect_stroke(
                                run_inner.inner_rect.expand(1.0),
                                egui::CornerRadius::same(4),
                                egui::Stroke::new(
                                    1.5_f32,
                                    egui::Color32::from_rgb(70, 120, 200),
                                ),
                                egui::StrokeKind::Inside,
                            );
                        }
                        // PTY resize: when the measured output rect's
                        // bucket differs from the size last sent, push
                        // the new size (SIGWINCH). The stored size is
                        // only updated on success: while compile steps
                        // run piped there is no PTY master yet, so the
                        // resize Errs and the stored 120x32 start size
                        // stays put — the next frame retries, and once
                        // the final PTY step exists its size is
                        // corrected to the panel bucket (retried every
                        // frame until it succeeds, not just on bucket
                        // changes).
                        if run_used_pty && is_running {
                            let rect = run_inner.inner_rect;
                            let desired =
                                pty_size_for_area(rect.width(), rect.height(), mono_cw, mono_lh);
                            if let Some(run) = run_ui.as_mut() {
                                if desired != run.pty_size {
                                    let resize_ok = run.handle.as_ref().is_some_and(|handle| {
                                        handle.resize_pty(desired.0, desired.1).is_ok()
                                    });
                                    run.pty_size =
                                        pty_size_after_resize(run.pty_size, desired, resize_ok);
                                }
                            }
                        }
                        if let Some(run) = run_ui.as_mut() {
                            run.output_changed = false;
                        }
                        // Stdin input row, below the output scroll area.
                        // Enter (singleline lost-focus, as elsewhere) or
                        // Kirim submits through `submit_stdin_draft`;
                        // EOF closes the child's stdin for this run.
                        // Submits happen after the scroll area above, so
                        // the echo/error line they append sticks to the
                        // bottom via `output_changed` on the next frame.
                        if let Some(run) = run_ui.as_mut() {
                            let enabled = stdin_submit_allowed(run.running, run.stdin_closed);
                            let hint = if !run.running {
                                "Jalankan program dulu untuk memberi input"
                            } else if run.stdin_closed {
                                "Input ditutup (EOF)"
                            } else {
                                "Ketik input, Enter untuk kirim"
                            };
                            ui.horizontal(|ui| {
                                let width = (ui.available_width() - 130.0).max(120.0);
                                let response = ui.add_enabled(
                                    enabled,
                                    egui::TextEdit::singleline(&mut run.input_draft)
                                        .hint_text(hint)
                                        .desired_width(width),
                                );
                                run_input_focus = response.has_focus();
                                let enter_pressed = response.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                let send_clicked = ui
                                    .add_enabled(enabled, egui::Button::new("Kirim"))
                                    .clicked();
                                let eof_clicked =
                                    ui.add_enabled(enabled, egui::Button::new("EOF")).clicked();
                                if eof_clicked {
                                    close_run_stdin(run);
                                } else if enter_pressed || send_clicked {
                                    submit_stdin_draft(run);
                                    // A singleline Enter drops focus;
                                    // keep typing into the row so the
                                    // next line can be answered right
                                    // away (also after a kept-draft Err).
                                    if stdin_submit_allowed(run.running, run.stdin_closed) {
                                        response.request_focus();
                                        run_input_focus = true;
                                    }
                                }
                            });
                        }
                    }
                }
                ReaderState::Docx {
                    path,
                    paragraphs,
                    original,
                    editing,
                    save_error,
                    confirm_close,
                    selected_para,
                    font_draft,
                    font_size_draft,
                    font_drafts_for,
                    font_name_focused,
                    font_size_focused,
                    version,
                    view_jobs_cache,
                } => {
                    let dirty = docx_dirty(paragraphs, original);
                    // Toolbar mirrors Text mode: Edit/View only switches
                    // rendering; paragraph texts stay in memory either
                    // way, so the dirty-close guard still applies in
                    // view mode.
                    // One save path for the Edit toolbar button, the
                    // View-mode Save button (ribbon formatting can mark
                    // the document dirty in view mode, which has no
                    // editors — without it a mode flip would be required
                    // just to save), and Ctrl+S.
                    let docx_save =
                        |path: &Path,
                         paragraphs: &[DocxParagraph],
                         original: &mut Vec<DocxParagraph>,
                         save_error: &mut Option<String>| {
                            match save_docx_guarded(path, paragraphs) {
                                Ok(()) => {
                                    *original = paragraphs.to_vec();
                                    *save_error = None;
                                }
                                Err(err) => {
                                    *save_error = Some(format!(
                                        "File-nya gagal disimpan, ya.\nDetail: {err}"
                                    ));
                                }
                            }
                        };
                    ui.horizontal(|ui| {
                        if *editing {
                            let save_clicked =
                                ui.add_enabled(dirty, egui::Button::new("Save")).clicked();
                            if ui.button("View").clicked() {
                                *editing = false;
                                // Edit-mode TextEdits bind `para.text`
                                // directly (no explicit commit site);
                                // bump here so the view cache built
                                // from pre-edit texts is never served.
                                *version = version.wrapping_add(1);
                            }
                            if save_clicked {
                                docx_save(path, paragraphs, original, save_error);
                            }
                        } else {
                            if ui.button("Edit").clicked() {
                                *editing = true;
                            }
                            if ui.add_enabled(dirty, egui::Button::new("Save")).clicked() {
                                docx_save(path, paragraphs, original, save_error);
                            }
                        }
                        if dirty {
                            ui.label("\u{2022} modified");
                        }
                        if ui.button("Close").clicked() {
                            if dirty {
                                *confirm_close = true;
                                dirty_close_attempted = true;
                            } else {
                                close_clicked = true;
                            }
                        }
                    });
                    if let Some(err) = save_error.clone() {
                        ui.label(egui::RichText::new(err).color(egui::Color32::RED));
                    }
                    // Office-style ribbon (both modes): acts on the
                    // selected paragraph's model fields directly; the
                    // paragraph editors below stay plain text. Controls
                    // are disabled with a hint when nothing is selected
                    // (selection comes from editor focus in Edit mode or
                    // a segment click in View mode).
                    {
                        let has_sel = selected_para.is_some_and(|i| i < paragraphs.len());
                        // Reseed the font drafts when the selection
                        // changes (suppressed while a font field has
                        // focus, so typing is never clobbered).
                        if *font_drafts_for != *selected_para
                            && !*font_name_focused
                            && !*font_size_focused
                        {
                            match selected_para.and_then(|i| paragraphs.get(i)) {
                                Some(para) => {
                                    *font_draft = para.font_name.clone().unwrap_or_default();
                                    *font_size_draft = para
                                        .font_size_pt
                                        .map(|pt| format_number_trim(pt as f64))
                                        .unwrap_or_default();
                                }
                                None => {
                                    font_draft.clear();
                                    font_size_draft.clear();
                                }
                            }
                            *font_drafts_for = *selected_para;
                        }
                        let cur = selected_para.and_then(|i| paragraphs.get(i)).map(|para| {
                            (
                                para.bold,
                                para.italic,
                                para.underline,
                                para.style_id.clone(),
                                para.alignment,
                            )
                        });
                        let mut toggle: Option<DocxToggle> = None;
                        let mut new_style: Option<(Option<String>, Option<u8>)> = None;
                        let mut new_alignment: Option<DocxAlignment> = None;
                        let mut commit_font_name = false;
                        let mut commit_font_size = false;
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Font:");
                            let (bold, italic, underline) = cur
                                .as_ref()
                                .map(|c| (c.0, c.1, c.2))
                                .unwrap_or((false, false, false));
                            if ui
                                .add_enabled(has_sel, egui::Button::new("B").selected(bold))
                                .on_hover_text("Bold")
                                .clicked()
                            {
                                toggle = Some(DocxToggle::Bold);
                            }
                            if ui
                                .add_enabled(has_sel, egui::Button::new("I").selected(italic))
                                .on_hover_text("Italic")
                                .clicked()
                            {
                                toggle = Some(DocxToggle::Italic);
                            }
                            if ui
                                .add_enabled(has_sel, egui::Button::new("U").selected(underline))
                                .on_hover_text("Underline")
                                .clicked()
                            {
                                toggle = Some(DocxToggle::Underline);
                            }
                            let name_resp = ui.add_enabled(
                                has_sel,
                                egui::TextEdit::singleline(font_draft)
                                    .desired_width(120.0)
                                    .hint_text("Font name"),
                            );
                            *font_name_focused = name_resp.has_focus();
                            if name_resp.has_focus() {
                                reader_editor_focus = true;
                                commit_font_name = ui.input(|i| i.key_pressed(egui::Key::Enter));
                            }
                            let size_resp = ui.add_enabled(
                                has_sel,
                                egui::TextEdit::singleline(font_size_draft)
                                    .desired_width(48.0)
                                    .hint_text("Size"),
                            );
                            *font_size_focused = size_resp.has_focus();
                            if size_resp.has_focus() {
                                reader_editor_focus = true;
                                commit_font_size = ui.input(|i| i.key_pressed(egui::Key::Enter));
                            }
                            ui.label("pt");
                            ui.separator();
                            ui.label("Paragraph:");
                            let styles: [(&str, Option<&str>, Option<u8>); 5] = [
                                ("Normal", None, None),
                                ("Heading 1", Some("Heading1"), Some(1)),
                                ("Heading 2", Some("Heading2"), Some(2)),
                                ("Heading 3", Some("Heading3"), Some(3)),
                                ("Title", Some("Title"), None),
                            ];
                            for (label, style_id, level) in styles {
                                let active =
                                    cur.as_ref().is_some_and(|c| c.3.as_deref() == style_id);
                                if ui
                                    .add_enabled(has_sel, egui::Button::new(label).selected(active))
                                    .clicked()
                                {
                                    new_style = Some((style_id.map(str::to_string), level));
                                }
                            }
                            ui.separator();
                            ui.label("Alignment:");
                            for (label, alignment) in [
                                ("Left", DocxAlignment::Left),
                                ("Center", DocxAlignment::Center),
                                ("Right", DocxAlignment::Right),
                                ("Justify", DocxAlignment::Justify),
                            ] {
                                let active = cur.as_ref().is_some_and(|c| c.4 == alignment);
                                if ui
                                    .add_enabled(has_sel, egui::Button::new(label).selected(active))
                                    .clicked()
                                {
                                    new_alignment = Some(alignment);
                                }
                            }
                            if !has_sel {
                                ui.label("Select a paragraph to format");
                            }
                        });
                        if has_sel {
                            // Captured before `new_style` moves below:
                            // any requested ribbon apply (toggle /
                            // style / alignment / font commits) bumps
                            // the model version so the view-jobs cache
                            // rebuilds, even for a same-value apply.
                            let ribbon_changed = toggle.is_some()
                                || new_style.is_some()
                                || new_alignment.is_some()
                                || commit_font_name
                                || commit_font_size;
                            if let Some(para) = selected_para.and_then(|i| paragraphs.get_mut(i)) {
                                match toggle {
                                    Some(DocxToggle::Bold) => para.bold = !para.bold,
                                    Some(DocxToggle::Italic) => para.italic = !para.italic,
                                    Some(DocxToggle::Underline) => para.underline = !para.underline,
                                    None => {}
                                }
                                if let Some((style_id, level)) = new_style {
                                    para.style_id = style_id;
                                    para.heading_level = level;
                                }
                                if let Some(alignment) = new_alignment {
                                    para.alignment = alignment;
                                }
                                if commit_font_name {
                                    let name = font_draft.trim();
                                    para.font_name = if name.is_empty() {
                                        None
                                    } else {
                                        Some(name.to_string())
                                    };
                                }
                                if commit_font_size {
                                    // Unparseable / non-positive sizes are
                                    // ignored (draft kept as typed).
                                    if let Ok(pt) = font_size_draft.trim().parse::<f32>() {
                                        if pt > 0.0 && pt.is_finite() {
                                            para.font_size_pt = Some(pt);
                                        }
                                    }
                                }
                            }
                            if ribbon_changed {
                                *version = version.wrapping_add(1);
                            }
                        }
                    }
                    // Ctrl+S mirrors Text mode: checked before the
                    // editors render below, only in edit mode + dirty.
                    if *editing && dirty && no_dialog_open {
                        let ctrl_s = ui.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::S));
                        if ctrl_s {
                            docx_save(path, paragraphs, original, save_error);
                        }
                    }
                    if *editing {
                        if paragraphs.len() > DOCX_EDIT_MAX_PARAGRAPHS {
                            // Pinned above the scroll area; paragraphs past
                            // the cap are not rendered but stay in the
                            // model unchanged (core save preserves them).
                            ui.label(
                                "Showing first 1,000 paragraphs — the rest are unchanged on save",
                            );
                        }
                        egui::ScrollArea::vertical()
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                )
                                .max_height(ui.available_height().max(60.0))
                                .show(ui, |ui| {
                            if paragraphs.is_empty() {
                                ui.label("(dokumen kosong)");
                            }
                            for (para_idx, para) in paragraphs
                                .iter_mut()
                                .take(DOCX_EDIT_MAX_PARAGRAPHS)
                                .enumerate()
                            {
                                let mut edit = |ui: &mut egui::Ui, text: &mut String| {
                                    let resp = ui.add(
                                        egui::TextEdit::multiline(text)
                                            .desired_width(f32::INFINITY),
                                    );
                                    if resp.has_focus() {
                                        reader_editor_focus = true;
                                    }
                                    resp
                                };
                                let resp = if para.in_table {
                                    ui.indent(para_idx, |ui| edit(ui, &mut para.text)).inner
                                } else {
                                    edit(ui, &mut para.text)
                                };
                                if resp.has_focus() {
                                    *selected_para = Some(para_idx);
                                }
                                ui.add_space(6.0);
                            }
                        });
                    } else {
                        egui::ScrollArea::vertical()
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                )
                                .max_height(ui.available_height().max(60.0))
                                .show(ui, |ui| {
                            if paragraphs.is_empty() {
                                ui.label("(dokumen kosong)");
                            } else {
                                let mono_font = ui
                                    .style()
                                    .text_styles
                                    .get(&egui::TextStyle::Monospace)
                                    .cloned()
                                    .unwrap_or_else(|| egui::FontId::monospace(14.0));
                                let color = ui.visuals().text_color();
                                let strong_color = ui.visuals().strong_text_color();
                                // Memoized on (model version, wrap
                                // width bucket, font, colors): hits
                                // skip rebuilding grouped jobs over
                                // every paragraph; labels below clone
                                // the cached job per frame.
                                let key = DocxViewJobsKey::new(
                                    *version,
                                    ui.available_width(),
                                    &mono_font,
                                    color,
                                    strong_color,
                                );
                                let cache_hit =
                                    matches!(view_jobs_cache, Some((k, _)) if *k == key);
                                if !cache_hit {
                                    let jobs = build_docx_layout_jobs(
                                        paragraphs,
                                        &mono_font,
                                        color,
                                        strong_color,
                                        ui.available_width(),
                                    );
                                    *view_jobs_cache = Some((key, jobs));
                                }
                                let jobs = &view_jobs_cache
                                    .as_ref()
                                    .expect("view jobs cache just populated")
                                    .1;
                                // Segment (consecutive same-alignment run)
                                // starts, parallel to `jobs`: clicking a
                                // view block selects its first paragraph
                                // for the ribbon.
                                let mut segment_starts: Vec<usize> = Vec::new();
                                for (idx, para) in paragraphs.iter().enumerate() {
                                    if idx == 0 || para.alignment != paragraphs[idx - 1].alignment {
                                        segment_starts.push(idx);
                                    }
                                }
                                for (job_idx, job) in jobs.iter().enumerate() {
                                    let resp = ui.label(job.clone());
                                    if resp.clicked() {
                                        if let Some(&start) = segment_starts.get(job_idx) {
                                            *selected_para = Some(start);
                                        }
                                    }
                                    ui.add_space(6.0);
                                }
                            }
                        });
                    }
                }
                ReaderState::Csv {
                    path,
                    doc,
                    dirty,
                    save_error,
                    confirm_close,
                    grid,
                } => {
                    // An uncommitted draft counts for the toolbar (Save
                    // enable / modified label); it is committed into
                    // the model on Save/Close/Ctrl+S below.
                    let draft_dirty = grid_has_dirty_draft(grid, &CsvGridAdapter { doc });
                    let toolbar_dirty = *dirty || draft_dirty;
                    let mut save_clicked = false;
                    let mut close_button_clicked = false;
                    ui.horizontal(|ui| {
                        save_clicked = ui
                            .add_enabled(toolbar_dirty, egui::Button::new("Save"))
                            .clicked();
                        if toolbar_dirty {
                            ui.label("\u{2022} modified");
                        }
                        close_button_clicked = ui.button("Close").clicked();
                    });
                    if save_clicked || close_button_clicked {
                        commit_grid_draft(grid, &mut CsvGridAdapter { doc }, dirty);
                    }
                    if close_button_clicked {
                        if *dirty {
                            *confirm_close = true;
                            dirty_close_attempted = true;
                        } else {
                            close_clicked = true;
                        }
                    }
                    if save_clicked && *dirty {
                        match save_csv(path, doc) {
                            Ok(()) => {
                                *dirty = false;
                                *save_error = None;
                            }
                            Err(err) => {
                                *save_error =
                                    Some(format!("File-nya gagal disimpan, ya.\nDetail: {err}"));
                            }
                        }
                    }
                    if let Some(err) = save_error.clone() {
                        ui.label(egui::RichText::new(err).color(egui::Color32::RED));
                    }
                    // Grid row/column ops (model-only until save).
                    if let Some(op) = render_grid_ops(ui, grid) {
                        apply_grid_op(op, grid, &mut CsvGridAdapter { doc }, dirty);
                    }
                    // Ctrl+S: checked before any cell TextEdit renders,
                    // so a focused cell editor cannot swallow it; the
                    // editing draft is committed first, then saved.
                    if toolbar_dirty && no_dialog_open {
                        let ctrl_s = ui.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::S));
                        if ctrl_s {
                            commit_grid_draft(grid, &mut CsvGridAdapter { doc }, dirty);
                            match save_csv(path, doc) {
                                Ok(()) => {
                                    *dirty = false;
                                    *save_error = None;
                                }
                                Err(err) => {
                                    *save_error = Some(format!(
                                        "File-nya gagal disimpan, ya.\nDetail: {err}"
                                    ));
                                }
                            }
                        }
                    }
                    let mut adapter = CsvGridAdapter { doc };
                    if render_grid(
                        ui,
                        &mut adapter,
                        grid,
                        dirty,
                        true,
                        shell_input_suppresses_grid_keys,
                    ) {
                        reader_editor_focus = true;
                    }
                }
                ReaderState::Xlsx {
                    path,
                    doc,
                    dirty,
                    active_sheet,
                    save_error,
                    confirm_close,
                    grid,
                    renaming_sheet,
                    rename_draft,
                    formula_bar_draft,
                    formula_bar_for,
                    formula_bar_focused,
                    name_box_draft,
                    xlsx_font_draft,
                    xlsx_font_size_draft,
                    xlsx_font_name_focused,
                    xlsx_font_size_focused,
                } => {
                    if doc.sheets.is_empty() {
                        // Normalising a sheet-less workbook at load is
                        // not a user edit, so the dirty flag stays as-is.
                        doc.sheets.push(XlsxSheet {
                            name: "Sheet1".to_string(),
                            rows: Vec::new(),
                        });
                    }
                    if *active_sheet >= doc.sheets.len() {
                        *active_sheet = 0;
                    }
                    let draft_dirty = grid_has_dirty_draft(
                        grid,
                        &XlsxGridAdapter {
                            sheet: &mut doc.sheets[*active_sheet],
                        },
                    );
                    let rename_dirty = match *renaming_sheet {
                        Some(idx) if idx < doc.sheets.len() => {
                            rename_draft.as_str() != doc.sheets[idx].name.as_str()
                        }
                        _ => false,
                    };
                    let formula_dirty = formula_bar_is_dirty(
                        &doc.sheets[*active_sheet],
                        formula_bar_for,
                        formula_bar_draft,
                    );
                    let toolbar_dirty = *dirty || draft_dirty || rename_dirty || formula_dirty;
                    let mut save_clicked = false;
                    let mut close_button_clicked = false;
                    ui.horizontal(|ui| {
                        save_clicked = ui
                            .add_enabled(toolbar_dirty, egui::Button::new("Save"))
                            .clicked();
                        if toolbar_dirty {
                            ui.label("\u{2022} modified");
                        }
                        close_button_clicked = ui.button("Close").clicked();
                    });
                    if save_clicked || close_button_clicked {
                        preseed_formula_commit(
                            grid,
                            doc,
                            *active_sheet,
                            formula_bar_for,
                            formula_bar_draft,
                        );
                        commit_xlsx_drafts(
                            doc,
                            *active_sheet,
                            grid,
                            renaming_sheet,
                            rename_draft,
                            dirty,
                        );
                    }
                    if close_button_clicked {
                        if *dirty {
                            *confirm_close = true;
                            dirty_close_attempted = true;
                        } else {
                            close_clicked = true;
                        }
                    }
                    if save_clicked && *dirty {
                        match save_xlsx(path, doc) {
                            Ok(()) => {
                                *dirty = false;
                                *save_error = None;
                            }
                            Err(err) => {
                                *save_error =
                                    Some(format!("File-nya gagal disimpan, ya.\nDetail: {err}"));
                            }
                        }
                    }
                    if let Some(err) = save_error.clone() {
                        ui.label(egui::RichText::new(err).color(egui::Color32::RED));
                    }
                    // Captured before the tab loop below can clear it
                    // (Enter/Esc commit/cancel the rename in the same
                    // frame the grid renders): grid keys stay
                    // suppressed for the whole rename frame.
                    let grid_keys_suppressed_at_frame_start = renaming_sheet.is_some();
                    // Sheet tabs: click selects, double-click renames
                    // inline (validation surfaces on save).
                    let only_sheet = doc.sheets.len() <= 1;
                    let mut switch_to: Option<usize> = None;
                    let mut add_sheet_clicked = false;
                    let mut delete_sheet_clicked = false;
                    ui.horizontal_wrapped(|ui| {
                        for idx in 0..doc.sheets.len() {
                            let label = doc.sheets[idx].name.clone();
                            if *renaming_sheet == Some(idx) {
                                let resp = ui.add(
                                    egui::TextEdit::singleline(rename_draft).desired_width(120.0),
                                );
                                let rename_focused = resp.has_focus();
                                if rename_focused {
                                    reader_editor_focus = true;
                                }
                                // egui single-line surrendered focus
                                // synchronously on Enter inside `add`
                                // (has_focus=false, lost_focus=true,
                                // enter_pressed=true), so the commit/
                                // cancel gate must accept lost focus too
                                // (same pattern as path/search fields).
                                let rename_gate = resp.has_focus() || resp.lost_focus();
                                let (enter, esc) = ui.input(|i| {
                                    (
                                        i.key_pressed(egui::Key::Enter),
                                        i.key_pressed(egui::Key::Escape),
                                    )
                                });
                                // Key handling is gated on the rename
                                // field itself having focus: `key_pressed`
                                // is frame-wide, so an Enter meant for
                                // another focused field (e.g. the shell
                                // panel's stdin row) must not commit or
                                // cancel a stale rename draft.
                                if enter && rename_gate {
                                    // Whitespace-only draft = cancel,
                                    // matching `commit_xlsx_drafts`.
                                    if !rename_draft.trim().is_empty()
                                        && doc.sheets[idx].name != *rename_draft
                                    {
                                        doc.sheets[idx].name = rename_draft.clone();
                                        *dirty = true;
                                    }
                                    *renaming_sheet = None;
                                    rename_draft.clear();
                                } else if esc && rename_gate {
                                    *renaming_sheet = None;
                                    rename_draft.clear();
                                }
                            } else {
                                let btn = egui::Button::new(label).selected(idx == *active_sheet);
                                let resp = ui.add(btn);
                                if resp.double_clicked() {
                                    *renaming_sheet = Some(idx);
                                    *rename_draft = doc.sheets[idx].name.clone();
                                } else if resp.clicked() {
                                    switch_to = Some(idx);
                                }
                            }
                        }
                        if ui.button("+ Sheet").clicked() {
                            add_sheet_clicked = true;
                        }
                        if ui
                            .add_enabled(!only_sheet, egui::Button::new("Delete Sheet"))
                            .clicked()
                        {
                            delete_sheet_clicked = true;
                        }
                    });
                    if let Some(idx) = switch_to {
                        if idx != *active_sheet {
                            // Commit drafts into the OLD sheet's model
                            // before switching/resetting, so a cell or
                            // rename draft typed against it is kept.
                            preseed_formula_commit(
                                grid,
                                doc,
                                *active_sheet,
                                formula_bar_for,
                                formula_bar_draft,
                            );
                            commit_xlsx_drafts(
                                doc,
                                *active_sheet,
                                grid,
                                renaming_sheet,
                                rename_draft,
                                dirty,
                            );
                            *active_sheet = idx;
                            // Content widths are per-sheet view state:
                            // resample the newly active sheet.
                            grid.char_w = measure_char_w(ui);
                            grid.col_widths = sampled_column_widths(
                                &XlsxGridAdapter {
                                    sheet: &mut doc.sheets[idx],
                                },
                                grid.char_w,
                            );
                            grid.col_count = compute_col_count(&doc.sheets[idx].rows);
                            reset_grid_editing(grid);
                            clear_selection_on_sheet_change(grid);
                            *formula_bar_for = None;
                            // Selection is gone, so the bar/name-box must
                            // not keep showing the old sheet's cell text
                            // (the reseed below only fires on a selection
                            // CHANGE, and None -> None is not one).
                            formula_bar_draft.clear();
                            name_box_draft.clear();
                            // Same stale-display trap for the style
                            // toolbar drafts (they reseed under the same
                            // selection-change condition): blank them too.
                            // Empty + no selection stays blank; the first
                            // selection reseeds from its cell as before.
                            xlsx_font_draft.clear();
                            xlsx_font_size_draft.clear();
                        }
                    }
                    if add_sheet_clicked {
                        preseed_formula_commit(
                            grid,
                            doc,
                            *active_sheet,
                            formula_bar_for,
                            formula_bar_draft,
                        );
                        commit_xlsx_drafts(
                            doc,
                            *active_sheet,
                            grid,
                            renaming_sheet,
                            rename_draft,
                            dirty,
                        );
                        let name = unique_sheet_name(doc);
                        doc.sheets.push(XlsxSheet {
                            name,
                            rows: Vec::new(),
                        });
                        *dirty = true;
                        *active_sheet = doc.sheets.len() - 1;
                        grid.char_w = measure_char_w(ui);
                        grid.col_widths = sampled_column_widths(
                            &XlsxGridAdapter {
                                sheet: &mut doc.sheets[*active_sheet],
                            },
                            grid.char_w,
                        );
                        grid.col_count =
                            compute_col_count(&doc.sheets[*active_sheet].rows);
                        reset_grid_editing(grid);
                        clear_selection_on_sheet_change(grid);
                        *formula_bar_for = None;
                        // See the sheet-switch site: no selection means
                        // no stale bar/name-box text from the old sheet.
                        formula_bar_draft.clear();
                        name_box_draft.clear();
                        xlsx_font_draft.clear();
                        xlsx_font_size_draft.clear();
                    }
                    if delete_sheet_clicked && doc.sheets.len() > 1 {
                        // Commit drafts first (like sheet switch / +Sheet):
                        // a rename draft for a surviving sheet must land
                        // in the model before the active sheet is removed.
                        // The grid draft lands in the sheet about to be
                        // deleted, which is harmless.
                        preseed_formula_commit(
                            grid,
                            doc,
                            *active_sheet,
                            formula_bar_for,
                            formula_bar_draft,
                        );
                        commit_xlsx_drafts(
                            doc,
                            *active_sheet,
                            grid,
                            renaming_sheet,
                            rename_draft,
                            dirty,
                        );
                        doc.sheets.remove(*active_sheet);
                        *dirty = true;
                        if *active_sheet >= doc.sheets.len() {
                            *active_sheet = doc.sheets.len() - 1;
                        }
                        grid.char_w = measure_char_w(ui);
                        grid.col_widths = sampled_column_widths(
                            &XlsxGridAdapter {
                                sheet: &mut doc.sheets[*active_sheet],
                            },
                            grid.char_w,
                        );
                        grid.col_count =
                            compute_col_count(&doc.sheets[*active_sheet].rows);
                        reset_grid_editing(grid);
                        clear_selection_on_sheet_change(grid);
                        *formula_bar_for = None;
                        // See the sheet-switch site: no selection means
                        // no stale bar/name-box text from the old sheet.
                        formula_bar_draft.clear();
                        name_box_draft.clear();
                        xlsx_font_draft.clear();
                        xlsx_font_size_draft.clear();
                    }
                    if let Some(op) = render_grid_ops(ui, grid) {
                        apply_grid_op(
                            op,
                            grid,
                            &mut XlsxGridAdapter {
                                sheet: &mut doc.sheets[*active_sheet],
                            },
                            dirty,
                        );
                    }
                    // Frame-local: a bar/toolbar field consumed Enter or
                    // Esc this frame. `key_pressed` reads the whole-frame
                    // input snapshot, so without this the same Enter that
                    // commits a bar field would leak into `render_grid`'s
                    // "Enter starts editing" block (and Esc/Tab into its
                    // edit keys) below — mirroring the rename capture
                    // `grid_keys_suppressed_at_frame_start` above.
                    let mut bar_key_consumed = false;
                    // Formula bar + name box (above the grid) and the
                    // cell-style toolbar (below it, above the grid).
                    // Drafts reseed from the selection whenever it
                    // changes and no bar field has focus; the formula
                    // bar commits through the same `commit_grid_draft`
                    // funnel as grid editing (leading `=` -> formula),
                    // preseeded via `preseed_formula_commit` on
                    // Enter/Save/Ctrl+S/close. Gaining focus in the bar
                    // first commits any active grid draft so the two
                    // editors never hold competing drafts.
                    {
                        let row_count = doc.sheets[*active_sheet].rows.len();
                        let col_count = grid.col_count;
                        let sel = grid.selected;
                        let for_valid = match *formula_bar_for {
                            None => sel.is_none(),
                            Some((r, c)) => r < row_count && c < col_count,
                        };
                        let bar_focused = *formula_bar_focused
                            || *xlsx_font_name_focused
                            || *xlsx_font_size_focused;
                        if (sel != *formula_bar_for || !for_valid) && !bar_focused {
                            *formula_bar_for = sel;
                            let cell = sel.and_then(|(r, c)| {
                                doc.sheets[*active_sheet]
                                    .rows
                                    .get(r)
                                    .and_then(|row| row.get(c))
                            });
                            *formula_bar_draft = match cell {
                                Some(cell) => {
                                    cell.formula.clone().unwrap_or_else(|| cell.value.clone())
                                }
                                None => String::new(),
                            };
                            *name_box_draft =
                                sel.map(|(r, c)| cell_address(c, r)).unwrap_or_default();
                            *xlsx_font_draft =
                                cell.and_then(|c| c.font_name.clone()).unwrap_or_default();
                            *xlsx_font_size_draft = cell
                                .and_then(|c| c.font_size_pt)
                                .map(|pt| format_number_trim(pt as f64))
                                .unwrap_or_default();
                        }
                        ui.horizontal(|ui| {
                            let nb_resp = ui.add(
                                egui::TextEdit::singleline(name_box_draft).desired_width(70.0),
                            );
                            if nb_resp.has_focus() {
                                reader_editor_focus = true;
                                if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                                    bar_key_consumed = true;
                                    nb_resp.surrender_focus();
                                }
                                if ui.input(|i| i.key_pressed(egui::Key::Tab)) {
                                    bar_key_consumed = true;
                                }
                                if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                    bar_key_consumed = true;
                                    let target = parse_cell_address(name_box_draft)
                                        .filter(|&(r, c)| r < row_count && c < col_count);
                                    match target {
                                        Some((r, c)) => {
                                            preseed_formula_commit(
                                                grid,
                                                doc,
                                                *active_sheet,
                                                formula_bar_for,
                                                formula_bar_draft,
                                            );
                                            commit_grid_draft(
                                                grid,
                                                &mut XlsxGridAdapter {
                                                    sheet: &mut doc.sheets[*active_sheet],
                                                },
                                                dirty,
                                            );
                                            grid.select_single(r, c);
                                            grid.scroll_to_cell = Some((r, c));
                                            *name_box_draft = cell_address(c, r);
                                        }
                                        None => {
                                            *name_box_draft = grid
                                                .selected
                                                .map(|(r, c)| cell_address(c, r))
                                                .unwrap_or_default();
                                        }
                                    }
                                    nb_resp.surrender_focus();
                                }
                            }
                            ui.label("fx");
                            let fb_resp = ui.add(
                                egui::TextEdit::singleline(formula_bar_draft)
                                    .desired_width(f32::INFINITY),
                            );
                            let fb_focused_now = fb_resp.has_focus();
                            if fb_focused_now {
                                reader_editor_focus = true;
                                if ui.input(|i| {
                                    i.key_pressed(egui::Key::Escape)
                                        || i.key_pressed(egui::Key::Tab)
                                }) {
                                    bar_key_consumed = true;
                                    fb_resp.surrender_focus();
                                }
                                if !*formula_bar_focused {
                                    commit_grid_draft(
                                        grid,
                                        &mut XlsxGridAdapter {
                                            sheet: &mut doc.sheets[*active_sheet],
                                        },
                                        dirty,
                                    );
                                }
                                if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                    bar_key_consumed = true;
                                    preseed_formula_commit(
                                        grid,
                                        doc,
                                        *active_sheet,
                                        formula_bar_for,
                                        formula_bar_draft,
                                    );
                                    commit_grid_draft(
                                        grid,
                                        &mut XlsxGridAdapter {
                                            sheet: &mut doc.sheets[*active_sheet],
                                        },
                                        dirty,
                                    );
                                    fb_resp.surrender_focus();
                                }
                            }
                            *formula_bar_focused = fb_focused_now;
                        });
                        // Style toolbar: applies to the selection rect
                        // (single cell or shift range) through
                        // `apply_xlsx_style`, dirty only on real change.
                        let rect = grid.selection_rect();
                        let seed = grid.selected.and_then(|(r, c)| {
                            doc.sheets[*active_sheet]
                                .rows
                                .get(r)
                                .and_then(|row| row.get(c))
                                .cloned()
                        });
                        ui.horizontal_wrapped(|ui| {
                            // Defensive: a rect outside the sheet bounds
                            // (stale selection after a shrink that bypassed
                            // `apply_grid_op`'s clamp) must not enable the
                            // toolbar and pad the model.
                            let has_sel =
                                rect.is_some_and(|(_, _, r2, c2)| r2 < row_count && c2 < col_count);
                            let (bold, italic, underline, wrap) = seed
                                .as_ref()
                                .map(|c| (c.bold, c.italic, c.underline, c.wrap_text))
                                .unwrap_or((false, false, false, false));
                            if ui
                                .add_enabled(has_sel, egui::Button::new("B").selected(bold))
                                .on_hover_text("Bold")
                                .clicked()
                            {
                                if let Some(rect) = rect {
                                    let new = !bold;
                                    if apply_xlsx_style(
                                        &mut doc.sheets[*active_sheet],
                                        rect,
                                        |cell| cell.bold = new,
                                    ) {
                                        *dirty = true;
                                    }
                                }
                            }
                            if ui
                                .add_enabled(has_sel, egui::Button::new("I").selected(italic))
                                .on_hover_text("Italic")
                                .clicked()
                            {
                                if let Some(rect) = rect {
                                    let new = !italic;
                                    if apply_xlsx_style(
                                        &mut doc.sheets[*active_sheet],
                                        rect,
                                        |cell| cell.italic = new,
                                    ) {
                                        *dirty = true;
                                    }
                                }
                            }
                            if ui
                                .add_enabled(has_sel, egui::Button::new("U").selected(underline))
                                .on_hover_text("Underline")
                                .clicked()
                            {
                                if let Some(rect) = rect {
                                    let new = !underline;
                                    if apply_xlsx_style(
                                        &mut doc.sheets[*active_sheet],
                                        rect,
                                        |cell| cell.underline = new,
                                    ) {
                                        *dirty = true;
                                    }
                                }
                            }
                            let font_resp = ui.add_enabled(
                                has_sel,
                                egui::TextEdit::singleline(xlsx_font_draft)
                                    .desired_width(120.0)
                                    .hint_text("Font name"),
                            );
                            *xlsx_font_name_focused = font_resp.has_focus();
                            if font_resp.has_focus() {
                                reader_editor_focus = true;
                                if ui.input(|i| {
                                    i.key_pressed(egui::Key::Escape)
                                        || i.key_pressed(egui::Key::Tab)
                                }) {
                                    bar_key_consumed = true;
                                    font_resp.surrender_focus();
                                }
                                if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                    bar_key_consumed = true;
                                    if let Some(rect) = rect {
                                        let name = xlsx_font_draft.trim();
                                        let value = if name.is_empty() {
                                            None
                                        } else {
                                            Some(name.to_string())
                                        };
                                        if apply_xlsx_style(
                                            &mut doc.sheets[*active_sheet],
                                            rect,
                                            |cell| cell.font_name = value.clone(),
                                        ) {
                                            *dirty = true;
                                        }
                                    }
                                    font_resp.surrender_focus();
                                }
                            }
                            let size_resp = ui.add_enabled(
                                has_sel,
                                egui::TextEdit::singleline(xlsx_font_size_draft)
                                    .desired_width(48.0)
                                    .hint_text("Size"),
                            );
                            *xlsx_font_size_focused = size_resp.has_focus();
                            if size_resp.has_focus() {
                                reader_editor_focus = true;
                                if ui.input(|i| {
                                    i.key_pressed(egui::Key::Escape)
                                        || i.key_pressed(egui::Key::Tab)
                                }) {
                                    bar_key_consumed = true;
                                    size_resp.surrender_focus();
                                }
                                if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                    bar_key_consumed = true;
                                    if let Some(rect) = rect {
                                        // Unparseable / non-positive sizes
                                        // are ignored (draft kept).
                                        let pt = xlsx_font_size_draft
                                            .trim()
                                            .parse::<f32>()
                                            .ok()
                                            .filter(|pt| *pt > 0.0 && pt.is_finite());
                                        if let Some(pt) = pt {
                                            if apply_xlsx_style(
                                                &mut doc.sheets[*active_sheet],
                                                rect,
                                                |cell| cell.font_size_pt = Some(pt),
                                            ) {
                                                *dirty = true;
                                            }
                                        }
                                    }
                                    size_resp.surrender_focus();
                                }
                            }
                            ui.label("Fill:");
                            let mut fill = seed
                                .as_ref()
                                .and_then(|c| c.fill_color.as_deref())
                                .and_then(parse_hex_color)
                                .unwrap_or(egui::Color32::TRANSPARENT);
                            let fill_resp = ui.add_enabled_ui(has_sel, |ui| {
                                ui.color_edit_button_srgba(&mut fill)
                                    .on_hover_text("Fill color")
                            });
                            if fill_resp.inner.changed() {
                                if let Some(rect) = rect {
                                    let value = format_hex_color(fill);
                                    if apply_xlsx_style(
                                        &mut doc.sheets[*active_sheet],
                                        rect,
                                        |cell| cell.fill_color = Some(value.clone()),
                                    ) {
                                        *dirty = true;
                                    }
                                }
                            }
                            if ui
                                .add_enabled(has_sel, egui::Button::new("No fill"))
                                .on_hover_text("Clear fill color")
                                .clicked()
                            {
                                if let Some(rect) = rect {
                                    if apply_xlsx_style(
                                        &mut doc.sheets[*active_sheet],
                                        rect,
                                        |cell| cell.fill_color = None,
                                    ) {
                                        *dirty = true;
                                    }
                                }
                            }
                            ui.label("Align:");
                            for (label, alignment) in [
                                ("General", XlsxAlign::General),
                                ("Left", XlsxAlign::Left),
                                ("Center", XlsxAlign::Center),
                                ("Right", XlsxAlign::Right),
                            ] {
                                let active =
                                    seed.as_ref().is_some_and(|c| c.alignment == alignment);
                                if ui
                                    .add_enabled(has_sel, egui::Button::new(label).selected(active))
                                    .clicked()
                                {
                                    if let Some(rect) = rect {
                                        if apply_xlsx_style(
                                            &mut doc.sheets[*active_sheet],
                                            rect,
                                            |cell| cell.alignment = alignment,
                                        ) {
                                            *dirty = true;
                                        }
                                    }
                                }
                            }
                            if ui
                                .add_enabled(has_sel, egui::Button::new("Wrap").selected(wrap))
                                .on_hover_text("Wrap text")
                                .clicked()
                            {
                                if let Some(rect) = rect {
                                    let new = !wrap;
                                    if apply_xlsx_style(
                                        &mut doc.sheets[*active_sheet],
                                        rect,
                                        |cell| cell.wrap_text = new,
                                    ) {
                                        *dirty = true;
                                    }
                                }
                            }
                            ui.label("Number:");
                            for (label, code) in [
                                ("General", None),
                                ("0", Some("0")),
                                ("0.00", Some("0.00")),
                                ("0%", Some("0%")),
                                ("0.00%", Some("0.00%")),
                                ("#,##0", Some("#,##0")),
                                ("#,##0.00", Some("#,##0.00")),
                            ] {
                                let active = match code {
                                    None => matches!(
                                        seed.as_ref().and_then(|c| c.number_format.as_deref()),
                                        None | Some("General")
                                    ),
                                    Some(code) => {
                                        seed.as_ref().and_then(|c| c.number_format.as_deref())
                                            == Some(code)
                                    }
                                };
                                if ui
                                    .add_enabled(has_sel, egui::Button::new(label).selected(active))
                                    .on_hover_text(label)
                                    .clicked()
                                {
                                    if let Some(rect) = rect {
                                        let value = code.map(str::to_string);
                                        if apply_xlsx_style(
                                            &mut doc.sheets[*active_sheet],
                                            rect,
                                            |cell| cell.number_format = value.clone(),
                                        ) {
                                            *dirty = true;
                                        }
                                    }
                                }
                            }
                            if !has_sel {
                                ui.label("Select a cell to style");
                            }
                        });
                    }
                    // Ctrl+S before cell editors render (see Csv arm).
                    if toolbar_dirty && no_dialog_open {
                        let ctrl_s = ui.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::S));
                        if ctrl_s {
                            preseed_formula_commit(
                                grid,
                                doc,
                                *active_sheet,
                                formula_bar_for,
                                formula_bar_draft,
                            );
                            commit_xlsx_drafts(
                                doc,
                                *active_sheet,
                                grid,
                                renaming_sheet,
                                rename_draft,
                                dirty,
                            );
                            match save_xlsx(path, doc) {
                                Ok(()) => {
                                    *dirty = false;
                                    *save_error = None;
                                }
                                Err(err) => {
                                    *save_error = Some(format!(
                                        "File-nya gagal disimpan, ya.\nDetail: {err}"
                                    ));
                                }
                            }
                        }
                    }
                    let mut adapter = XlsxGridAdapter {
                        sheet: &mut doc.sheets[*active_sheet],
                    };
                    if render_grid(
                        ui,
                        &mut adapter,
                        grid,
                        dirty,
                        false,
                        grid_keys_suppressed_at_frame_start
                            || renaming_sheet.is_some()
                            || bar_key_consumed
                            || shell_input_suppresses_grid_keys,
                    ) {
                        reader_editor_focus = true;
                    }
                    let status =
                        range_status_text(&doc.sheets[*active_sheet], grid.selection_rect());
                    if !status.is_empty() {
                        ui.label(status);
                    }
                }
                ReaderState::Mermaid {
                    path,
                    source,
                    diagram,
                    show_source,
                    truncated,
                    editing,
                    draft,
                    save_error,
                    confirm_close,
                } => {
                    let mmd_dirty = *editing && !*truncated && draft != source;
                    // Diagram draws the parsed geometry, Source shows
                    // the raw text (read-only label unless editing).
                    // Toggle rule: `diagram` normally reflects the
                    // last-saved `source`; while editing, toggling to
                    // Diagram re-parses from `draft` as a non-persisted
                    // preview. `draft` is preserved across toggles and
                    // only Save writes it to `source`/disk.
                    ui.horizontal(|ui| {
                        if ui
                            .add(egui::Button::new("Diagram").selected(!*show_source))
                            .clicked()
                        {
                            *show_source = false;
                            if *editing {
                                *diagram = crate::mermaid::parse_mermaid(draft);
                            }
                        }
                        if ui
                            .add(egui::Button::new("Source").selected(*show_source))
                            .clicked()
                        {
                            *show_source = true;
                        }
                        // Edit is unavailable for truncated sources:
                        // saving the partial draft would clobber the
                        // full file on disk.
                        if !*truncated && !*editing && ui.button("Edit").clicked() {
                            *editing = true;
                            *show_source = true;
                        }
                        if *editing {
                            let save_clicked = ui
                                .add_enabled(mmd_dirty, egui::Button::new("Save"))
                                .clicked();
                            if mmd_dirty {
                                ui.label("\u{2022} modified");
                            }
                            if save_clicked {
                                match save_text_file(path, draft) {
                                    Ok(()) => {
                                        *source = draft.clone();
                                        *diagram = crate::mermaid::parse_mermaid(source);
                                        *save_error = None;
                                    }
                                    Err(err) => {
                                        *save_error = Some(format!(
                                            "File-nya gagal disimpan, ya.\nDetail: {err}"
                                        ));
                                    }
                                }
                            }
                        }
                        if ui.button("Close").clicked() {
                            if mmd_dirty {
                                *confirm_close = true;
                                dirty_close_attempted = true;
                            } else {
                                close_clicked = true;
                            }
                        }
                    });
                    if let Some(err) = save_error.clone() {
                        ui.label(egui::RichText::new(err).color(egui::Color32::RED));
                    }
                    if *truncated {
                        ui.label(
                            "File-nya kepanjangan, jadi yang ditampilkan baru 2 MB pertama, ya.",
                        );
                        ui.separator();
                    }
                    // Ctrl+S saves only from edit mode on a
                    // non-truncated Mermaid file (Text-scoped handler
                    // lives in the Text arm; the two never cross-fire).
                    if *editing && !*truncated && mmd_dirty && no_dialog_open {
                        let ctrl_s = ui.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::S));
                        if ctrl_s {
                            match save_text_file(path, draft) {
                                Ok(()) => {
                                    *source = draft.clone();
                                    *diagram = crate::mermaid::parse_mermaid(source);
                                    *save_error = None;
                                }
                                Err(err) => {
                                    *save_error = Some(format!(
                                        "File-nya gagal disimpan, ya.\nDetail: {err}"
                                    ));
                                }
                            }
                        }
                    }
                    if *show_source {
                        if *editing && !*truncated {
                            egui::ScrollArea::both()
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                )
                                .max_height(ui.available_height().max(60.0))
                                .show(ui, |ui| {
                                let editor_font = ui
                                    .style()
                                    .text_styles
                                    .get(&egui::TextStyle::Monospace)
                                    .cloned()
                                    .unwrap_or_else(|| egui::FontId::monospace(14.0));
                                let editor_response = ui.add(
                                    egui::TextEdit::multiline(draft)
                                        .id(egui::Id::new("reader-mermaid-source-editor"))
                                        .font(editor_font)
                                        .desired_width(f32::INFINITY),
                                );
                                reader_editor_focus = editor_response.has_focus();
                            });
                        } else {
                            egui::ScrollArea::both()
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                )
                                .max_height(ui.available_height().max(60.0))
                                .show(ui, |ui| {
                                let shown = if source.is_empty() {
                                    " "
                                } else {
                                    source.as_str()
                                };
                                ui.add(
                                    egui::Label::new(egui::RichText::new(shown).monospace())
                                        .wrap_mode(egui::TextWrapMode::Extend),
                                );
                            });
                        }
                    } else {
                        // Fallback text follows the same
                        // source-vs-draft-preview rule as `diagram`.
                        let fallback = if *editing {
                            draft.as_str()
                        } else {
                            source.as_str()
                        };
                        egui::ScrollArea::vertical()
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                )
                                .max_height(ui.available_height().max(60.0))
                                .show(ui, |ui| {
                            show_mermaid_diagram(ui, diagram, fallback);
                        });
                    }
                }
                ReaderState::Image {
                    texture,
                    size,
                    zoom,
                    ..
                } => {
                    ui.horizontal(|ui| {
                        if ui.button("Zoom -").clicked() {
                            *zoom = (*zoom / 1.25).clamp(0.1, 8.0);
                        }
                        ui.label(format!("{}%", (*zoom * 100.0).round() as i32));
                        if ui.button("Zoom +").clicked() {
                            *zoom = (*zoom * 1.25).clamp(0.1, 8.0);
                        }
                        if ui.button("Fit").clicked() {
                            *zoom = 1.0;
                        }
                    });
                    egui::ScrollArea::both()
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                )
                                .max_height(ui.available_height().max(60.0))
                                .show(ui, |ui| match texture {
                        Some(texture) => {
                            let fitted = fit_size(*size, ui.available_size());
                            ui.image((texture.id(), fitted * *zoom));
                        }
                        None => {
                            ui.label("Loading image…");
                        }
                    });
                }
                ReaderState::Pdf {
                    page,
                    pages,
                    displayed_page,
                    cache,
                    pending,
                    page_jump_draft,
                    ..
                } => {
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(*page > 1, egui::Button::new("Prev"))
                            .clicked()
                        {
                            pending_page = Some(*page - 1);
                            *page_jump_draft = (*page - 1).to_string();
                        }
                        ui.label(format!("Page {} of {}", page, pages));
                        if ui
                            .add_enabled(*page < *pages, egui::Button::new("Next"))
                            .clicked()
                        {
                            pending_page = Some(*page + 1);
                            *page_jump_draft = (*page + 1).to_string();
                        }
                        ui.label("Go to:");
                        let jump_response = ui.add(
                            egui::TextEdit::singleline(page_jump_draft).desired_width(52.0),
                        );
                        reader_editor_focus = jump_response.has_focus();
                        if jump_response.lost_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter))
                        {
                            if let Some(target) = parse_pdf_page_jump(page_jump_draft, *pages)
                            {
                                pending_page = Some(target);
                                *page_jump_draft = target.to_string();
                            }
                        }
                    });
                    if let Some(err) = &page_error {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(err).color(egui::Color32::RED));
                            // Page 1 never landed (nothing on screen,
                            // Prev disabled): offer an explicit retry.
                            if displayed_page.is_none()
                                && !pending.contains(page)
                                && ui.button("Retry").clicked()
                            {
                                pdf_retry_clicked = true;
                            }
                        });
                    }
                    // Current page if cached; otherwise keep showing the
                    // previously displayed page while the target renders.
                    let shown = cache
                        .get(page)
                        .filter(|_| *displayed_page == Some(*page))
                        .or_else(|| displayed_page.and_then(|p| cache.get(&p)));
                    match shown {
                        Some(texture) => {
                            // Fit (default; the Pdf state has no zoom
                            // field): the whole page scales into the
                            // viewport both axes, centered
                            // horizontally, inside a vertical scroll
                            // area as a safety net for non-finite
                            // available sizes. The fit HEIGHT comes
                            // from the outer (window) ui (inside the
                            // scroll area the height is unbounded),
                            // but the fit WIDTH is measured inside
                            // the scroll closure, where the available
                            // width already excludes the AlwaysVisible
                            // scrollbar gutter — fitting against the
                            // outer width would let a width-driven
                            // page run under the scrollbar.
                            let outer_height = ui.available_size().y;
                            egui::ScrollArea::vertical()
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                )
                                .max_height(outer_height.max(60.0))
                                .id_salt("pdf-page")
                                .show(ui, |ui| {
                                    let fitted = pdf_page_fit_size(
                                        texture.size_vec2(),
                                        egui::vec2(ui.available_width(), outer_height),
                                    );
                                    ui.horizontal(|ui| {
                                        let offset =
                                            ((ui.available_width() - fitted.x) / 2.0).max(0.0);
                                        ui.add_space(offset);
                                        ui.image((texture.id(), fitted));
                                    });
                                    if *displayed_page != Some(*page) {
                                        ui.label(format!("Rendering page {}…", page));
                                    }
                                });
                        }
                        None => {
                            if pending.contains(page) {
                                ui.label("Rendering…");
                            } else {
                                ui.label("Halaman PDF-nya belum bisa ditampilkan, ya.");
                            }
                        }
                    }
                }
                ReaderState::Archive {
                    entries,
                    selected,
                    save_error,
                    ..
                } => {
                    ui.label(
                        egui::RichText::new(
                            "Extracted files are copies \u{2014} editing them does not change the archive",
                        )
                        .weak(),
                    );
                    ui.horizontal(|ui| {
                        let label = if extracting_now {
                            "Extracting\u{2026}"
                        } else {
                            "Extract\u{2026}"
                        };
                        if ui
                            .add_enabled(
                                selected.is_some() && !extracting_now,
                                egui::Button::new(label),
                            )
                            .clicked()
                        {
                            archive_extract_clicked = true;
                        }
                    });
                    if let Some(err) = save_error {
                        ui.label(egui::RichText::new(err.as_str()).color(egui::Color32::RED));
                    }
                    let row_height = ui.text_style_height(&egui::TextStyle::Body);
                    egui::ScrollArea::vertical()
                                .scroll_bar_visibility(
                                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                )
                                .max_height(ui.available_height().max(60.0))
                        .id_salt("archive-entries")
                        .show_rows(ui, row_height, entries.len(), |ui, row_range| {
                            for row in row_range {
                                let Some(entry) = entries.get(row) else {
                                    continue;
                                };
                                let is_selected = selected.as_deref() == Some(entry.name.as_str());
                                let resp = ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(badge_for_path(
                                            Path::new(&entry.name),
                                            entry.is_dir,
                                        ))
                                        .strong(),
                                    );
                                    let name_resp =
                                        ui.selectable_label(is_selected, &entry.name);
                                    if entry.is_dir {
                                        ui.label(egui::RichText::new("").weak());
                                    } else {
                                        ui.label(
                                            egui::RichText::new(format_size(entry.size))
                                                .weak(),
                                        );
                                    }
                                    name_resp
                                });
                                let name_resp = resp.inner;
                                if name_resp.clicked() {
                                    *selected = Some(entry.name.clone());
                                }
                                if name_resp.double_clicked()
                                    && !entry.is_dir
                                    && !extracting_now
                                {
                                    archive_open_request = Some(entry.name.clone());
                                }
                            }
                        });
                }
                ReaderState::Error { message, .. } => {
                    ui.label(egui::RichText::new(message.as_str()).color(egui::Color32::RED));
                    if ui.button("Close").clicked() {
                        close_clicked = true;
                    }
                }
            }
        });
        // U-G3: apply this frame's run-output rect and capture
        // changes now (before every closing return below, which
        // stops the run and is backstopped by the dead-target
        // check in `forward_terminal_capture`). A press inside
        // the output only captures a still-running run; a fresh
        // run start below clears capture explicitly.
        self.run_output_rect = run_output_rect_local;
        if run_capture_pressed && run_ui.as_ref().is_some_and(|run| run.running) {
            self.terminal_capture = Some(TerminalTarget::Run);
        }
        if run_capture_off && self.terminal_capture == Some(TerminalTarget::Run) {
            self.terminal_capture = None;
        }
        // Archive actions (see the `Archive` arm above): both flows
        // start a worker-thread extraction (never on the UI thread);
        // completion is applied by `poll_extract`/`apply_extract_done`
        // in a later frame. Double-click extracts into a fresh unique
        // temp dir (hash+counter, 0o700) and opens the copy on
        // success; Extract… extracts into the current folder and
        // refreshes the listing on success.
        if archive_extract_clicked {
            let selected_name = match &state {
                ReaderState::Archive { selected, .. } => selected.clone(),
                _ => None,
            };
            if let Some(entry_name) = selected_name {
                let dest_dir = self.navigator.current.clone();
                self.start_extract(state_path.clone(), entry_name, dest_dir, false);
            }
        }
        if let Some(entry_name) = archive_open_request {
            self.archive_temp_counter = self.archive_temp_counter.wrapping_add(1);
            let base = archive_temp_base(&state_path, self.archive_temp_counter);
            match create_archive_temp_dir(&base) {
                Ok(created) => {
                    self.start_extract(state_path.clone(), entry_name, created, true);
                }
                Err(err) => {
                    if let ReaderState::Archive { save_error, .. } = &mut state {
                        *save_error = Some(wrap_reader_error(ReaderKind::Archive, &err));
                    }
                }
            }
        }
        self.reader_has_focus = reader_editor_focus;
        self.find_has_focus = find_input_focus;
        self.run_input_has_focus = run_input_focus;
        self.use_pty = use_pty_local;
        if let Some((target, line_no)) = location_click {
            // Clickable compile-error location: same file as the
            // open reader switches to edit mode with the cursor at
            // the line start; any other file goes through the
            // normal open dispatch (dirty guards apply).
            let current = reader_path(&state).to_path_buf();
            let same_file = absolutize(&target) == absolutize(&current)
                || matches!(
                    (
                        std::fs::canonicalize(&target),
                        std::fs::canonicalize(&current)
                    ),
                    (Ok(a), Ok(b)) if a == b
                );
            if same_file {
                if let ReaderState::Text {
                    preview,
                    buffer,
                    editing,
                    ..
                } = &mut state
                {
                    *editing = true;
                    // Truncated previews never render the editor
                    // (the `!truncated` gate), so storing cursor
                    // state + a focus request under the fixed
                    // editor id would only linger and could apply
                    // to a different file's editor later. Skip it.
                    if !preview.truncated {
                        place_editor_cursor(ctx, buffer, line_no);
                    }
                }
            } else {
                self.open_file_path(&target);
            }
        }
        if run_clicked {
            // Run was clicked in the toolbar; the actual start happens
            // here (outside the window closure) so it can use `self`
            // and the taken run state freely.
            let target = match &state {
                ReaderState::Text {
                    path,
                    preview,
                    buffer,
                    original,
                    run_plan,
                    ..
                } => Some((
                    path.clone(),
                    preview.truncated,
                    text_dirty(buffer, original),
                    run_plan.clone(),
                )),
                _ => None,
            };
            if let Some((path, truncated, dirty, plan)) = target {
                // Missing-toolchain check FIRST (the plan is cached at
                // open, so this is free): saving before it would write
                // the dirty buffer to disk and then run nothing, after
                // which Discard could no longer protect the on-disk
                // file. Missing tools => dialog only, no save, no run.
                if matches!(&plan, Some(plan) if !plan.missing.is_empty()) {
                    self.show_missing_tools = true;
                } else if plan.is_some() {
                    // Dirty non-truncated buffer: save first via the same
                    // write + snapshot refresh as the Save button; on
                    // failure show the save error and do not run.
                    // Truncated previews run the on-disk file as-is.
                    let mut may_run = true;
                    if !truncated && dirty {
                        may_run = match &mut state {
                            ReaderState::Text {
                                path: save_path,
                                buffer,
                                original,
                                save_error,
                                ..
                            } => match save_text_file(save_path, buffer) {
                                Ok(()) => {
                                    *original = buffer.clone();
                                    *save_error = None;
                                    true
                                }
                                Err(err) => {
                                    *save_error = Some(format!(
                                        "File-nya gagal disimpan, ya.\nDetail: {err}"
                                    ));
                                    false
                                }
                            },
                            _ => false,
                        };
                    }
                    if may_run {
                        match plan {
                            None => {}
                            // Unreachable (missing handled above, before
                            // any save); kept as a defensive arm.
                            Some(plan) if !plan.missing.is_empty() => {
                                self.show_missing_tools = true;
                            }
                            Some(plan) => {
                                let absolutized = absolutize(&path);
                                // Compile errors resolve against
                                // the first step's cwd (the Cargo
                                // root for cargo plans), falling
                                // back to the file's parent dir.
                                let run_cwd = plan
                                    .steps
                                    .first()
                                    .map(|step| step.cwd.clone())
                                    .filter(|cwd| !cwd.as_os_str().is_empty())
                                    .unwrap_or_else(|| {
                                        absolutized
                                            .parent()
                                            .map(|p| p.to_path_buf())
                                            .unwrap_or_else(|| PathBuf::from("."))
                                    });
                                // Start size 120x32; the output
                                // panel's bucket resize retries
                                // every frame until it succeeds,
                                // then corrects it to the measured
                                // rect (the PTY step may not exist
                                // yet during compile steps).
                                let (cols, rows) = (120u16, 32u16);
                                // A fresh run replaces the old one
                                // (stopped below): never let capture
                                // survive onto the new target.
                                if self.terminal_capture == Some(TerminalTarget::Run) {
                                    self.terminal_capture = None;
                                }
                                let start_result = if self.use_pty {
                                    crate::runner::start_pty(&plan, &absolutized, cols, rows)
                                } else {
                                    crate::runner::start(&plan, &absolutized)
                                };
                                match start_result {
                                    Ok(handle) => {
                                        stop_run_ui(&mut run_ui);
                                        run_ui = Some(RunUiState {
                                            handle: Some(handle),
                                            lines: Vec::new(),
                                            running: true,
                                            status: None,
                                            failed: false,
                                            output_changed: false,
                                            input_draft: String::new(),
                                            stdin_closed: false,
                                            run_used_pty: self.use_pty,
                                            run_cwd,
                                            pty_size: (cols, rows),
                                        });
                                    }
                                    Err(err) => {
                                        stop_run_ui(&mut run_ui);
                                        let mut failed =
                                            failed_run_ui(&format_run_start_error(&err));
                                        // `run_used_pty` stays false:
                                        // this run never started, so
                                        // the panel must not claim
                                        // PTY-merged streams.
                                        failed.run_cwd = run_cwd;
                                        failed.pty_size = (cols, rows);
                                        run_ui = Some(failed);
                                    }
                                }
                                ctx.request_repaint();
                            }
                        }
                    }
                }
            }
        }
        // Tab-switch: a chip click for another tab commits the
        // outgoing session's drafts (like open-other), stops any
        // run, reinserts the outgoing state and activates the
        // clicked tab for the next frame. Clicking the active chip
        // is a no-op.
        if let Some(idx) = clicked_tab {
            if idx != active_idx && idx < tab_infos.len() {
                commit_reader_draft(&mut state);
                reader_set_confirm_close(&mut state, false);
                stop_run_ui(&mut run_ui);
                self.sessions.insert(active_idx, state);
                self.active_session = idx;
                self.quit_after_reader_confirm = false;
                self.reader_page_error = None;
                self.show_missing_tools = false;
                return;
            }
        }
        // Dirty-close guard: a close attempt (window X, active-tab
        // X, or a per-state Close button) on a dirty session arms
        // the confirmation instead of closing; the session (and
        // edits) is kept either way. A close attempt first commits
        // any spreadsheet cell draft, so the dirty check below sees
        // it instead of silently discarding it.
        let close_attempted = !open || close_clicked || dirty_close_attempted || tab_close_clicked;
        if close_attempted {
            commit_reader_draft(&mut state);
        }
        let dirty_now = reader_is_dirty(&state);
        let any_dirty_now = dirty_now || sessions_any_dirty(&self.sessions);
        // Stale confirmation: no session is dirty any more while
        // armed (reverted to `original`, or a toolbar/Ctrl+S save
        // cleared tracking), so disarm it and any pending quit.
        // Clean-only, so a just-armed same-frame close (armed only
        // when dirty) is never fought.
        if !any_dirty_now && reader_confirm_showing(Some(&state)) {
            reader_set_confirm_close(&mut state, false);
            self.quit_after_reader_confirm = false;
        }
        if close_attempted && dirty_now {
            // A close attempt while the confirmation is showing is
            // the newer intent and supersedes a pending app quit:
            // Discard then only closes the active tab, as before.
            if confirm_was_showing {
                self.quit_after_reader_confirm = false;
            }
            reader_set_confirm_close(&mut state, true);
        }
        // A pending quit with a dirty background session also shows
        // the dialog even when the active session itself is clean
        // (or non-editable and cannot carry `confirm_close`).
        let show_confirm = reader_confirm_showing(Some(&state))
            || (self.quit_after_reader_confirm && any_dirty_now);
        if show_confirm {
            let confirm_error = reader_save_error(&state)
                .or_else(|| self.sessions.iter().find_map(reader_save_error));
            let mut confirm_open = true;
            egui::Window::new("Perubahan belum disimpan")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .open(&mut confirm_open)
                .show(ctx, |ui| {
                    ui.label("Ada perubahan yang belum disimpan. Simpan dulu sebelum ditutup, ya?");
                    if let Some(err) = &confirm_error {
                        ui.label(egui::RichText::new(err).color(egui::Color32::RED));
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Save & Close").clicked() {
                            confirm_action = ConfirmAction::SaveAndClose;
                        }
                        if ui.button("Discard").clicked() {
                            confirm_action = ConfirmAction::Discard;
                        }
                        if ui.button("Batal").clicked() {
                            confirm_action = ConfirmAction::Cancel;
                        }
                    });
                });
            // Closing the confirmation via its own X is a Batal.
            if !confirm_open && confirm_action == ConfirmAction::None {
                confirm_action = ConfirmAction::Cancel;
            }
        }
        match confirm_action {
            ConfirmAction::Discard => {
                // Closing the session stops any active run;
                // dropping the handle alone would orphan the child.
                stop_run_ui(&mut run_ui);
                self.show_missing_tools = false;
                self.reader_page_error = None;
                // Discard of a pending app quit exits without saving
                // (all sessions dropped with the app).
                if self.quit_after_reader_confirm {
                    self.quit_after_reader_confirm = false;
                    self.stop_shell();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
                // Close the active tab; activate its neighbour.
                self.active_session =
                    neighbor_after_close(active_idx, self.sessions.len()).unwrap_or(0);
                return;
            }
            ConfirmAction::SaveAndClose => {
                commit_reader_draft(&mut state);
                if self.quit_after_reader_confirm {
                    // Quit: save the active session, then every
                    // remaining dirty session (partial progress is
                    // honest: already-saved sessions stay saved).
                    let active_result = if reader_is_dirty(&state) {
                        save_reader_state(&mut state)
                    } else {
                        Ok(())
                    };
                    match active_result {
                        Err(err) => {
                            reader_set_save_error(
                                &mut state,
                                format!("File-nya gagal disimpan, ya.\nDetail: {err}"),
                            );
                            open = true;
                            close_clicked = false;
                            tab_close_clicked = false;
                        }
                        Ok(()) => match save_all_dirty_sessions(&mut self.sessions) {
                            Ok(()) => {
                                stop_run_ui(&mut run_ui);
                                self.show_missing_tools = false;
                                self.reader_page_error = None;
                                self.quit_after_reader_confirm = false;
                                self.stop_shell();
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                return;
                            }
                            Err(err) => {
                                if reader_save_error(&state).is_none() {
                                    reader_set_save_error(
                                        &mut state,
                                        format!("File-nya gagal disimpan, ya.\nDetail: {err}"),
                                    );
                                }
                                reader_set_confirm_close(&mut state, true);
                                open = true;
                                close_clicked = false;
                                tab_close_clicked = false;
                            }
                        },
                    }
                } else if reader_is_dirty(&state) {
                    // Tab close: save this session, then close it.
                    match save_reader_state(&mut state) {
                        Ok(()) => {
                            stop_run_ui(&mut run_ui);
                            self.show_missing_tools = false;
                            self.reader_page_error = None;
                            self.active_session =
                                neighbor_after_close(active_idx, self.sessions.len()).unwrap_or(0);
                            return;
                        }
                        Err(err) => {
                            reader_set_save_error(
                                &mut state,
                                format!("File-nya gagal disimpan, ya.\nDetail: {err}"),
                            );
                            open = true;
                            close_clicked = false;
                            tab_close_clicked = false;
                        }
                    }
                } else {
                    // Not dirty: nothing to write, just close the tab.
                    stop_run_ui(&mut run_ui);
                    self.show_missing_tools = false;
                    self.reader_page_error = None;
                    self.active_session =
                        neighbor_after_close(active_idx, self.sessions.len()).unwrap_or(0);
                    return;
                }
            }
            ConfirmAction::Cancel => {
                // Batal: the current session and its edits stay
                // untouched; a pending app quit is cancelled too.
                self.quit_after_reader_confirm = false;
                reader_set_confirm_close(&mut state, false);
                open = true;
                close_clicked = false;
                tab_close_clicked = false;
            }
            ConfirmAction::None => {}
        }
        // Clean close of the active tab (window X / tab X / Close
        // button): drop it and activate its neighbour (no Reader
        // window when the last tab closes).
        if (!open || close_clicked || tab_close_clicked) && !dirty_now {
            stop_run_ui(&mut run_ui);
            self.show_missing_tools = false;
            self.quit_after_reader_confirm = false;
            self.reader_page_error = None;
            self.active_session =
                neighbor_after_close(active_idx, self.sessions.len()).unwrap_or(0);
            return;
        }
        if pdf_retry_clicked {
            // Re-enqueue the current page on the worker and clear
            // the failure banner; the poll arm above drives the
            // result back in like any other render.
            if let ReaderState::Pdf {
                path,
                page,
                pages,
                pending,
                failed_page,
                ..
            } = &mut state
            {
                if *page >= 1 && *page <= *pages {
                    *failed_page = None;
                    self.reader_page_error = None;
                    pending.insert(*page);
                    self.request_pdf_page(path, *page, false);
                    ctx.request_repaint_after(Duration::from_millis(50));
                }
            }
        }
        if let Some(target) = pending_page {
            // Async page turn: show a cached page immediately (+prefetch
            // neighbours), otherwise spawn the render worker and keep
            // the previous texture on screen until it lands (a failure
            // then restores the previous page + banner in the poll).
            if let ReaderState::Pdf {
                path,
                page,
                pages,
                displayed_page,
                cache,
                pending,
                failed_page,
                ..
            } = &mut state
            {
                if target >= 1 && target <= *pages {
                    *page = target;
                    if cache.contains_key(&target) {
                        *displayed_page = Some(target);
                        *failed_page = None;
                        self.reader_page_error = None;
                        self.pdf_prefetch_neighbors(path, *pages, target, cache, pending);
                    } else if !pending.contains(&target) {
                        pending.insert(target);
                        self.request_pdf_page(path, target, false);
                    }
                    // Already pending: the poll arm re-enqueues if
                    // the worker dropped it during a collapse.
                    ctx.request_repaint_after(Duration::from_millis(50));
                }
            }
        }
        self.run_state = run_ui;
        self.sessions.insert(active_idx, state);
        self.active_session = active_idx;
    }

    fn show_missing_tools_window(&mut self, ctx: &egui::Context) {
        if !self.show_missing_tools {
            return;
        }
        let plan = match self.reader() {
            Some(ReaderState::Text {
                run_plan: Some(plan),
                ..
            }) => plan.clone(),
            _ => {
                self.show_missing_tools = false;
                return;
            }
        };
        if plan.missing.is_empty() {
            self.show_missing_tools = false;
            return;
        }
        let mut open = true;
        let mut close_clicked = false;
        egui::Window::new("Toolchain needed")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(format!(
                    "Supaya file ini ({}) bisa dijalankan, tool berikut belum terpasang di komputer ini, ya.",
                    plan.language
                ));
                for tool in &plan.missing {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(&tool.tool).strong());
                    if !tool.install_command.is_empty() {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&tool.install_command).monospace(),
                            )
                            .selectable(true),
                        );
                        ui.horizontal(|ui| {
                            if ui.button("Salin perintah").clicked() {
                                ctx.copy_text(tool.install_command.clone());
                            }
                            if let Some(url) = &tool.download_url {
                                if ui.button("Download…").clicked() {
                                    let _ = opener::open(url);
                                }
                            }
                        });
                    } else if let Some(url) = &tool.download_url {
                        if ui.button("Download…").clicked() {
                            let _ = opener::open(url);
                        }
                    }
                }
                ui.add_space(4.0);
                if ui.button("Tutup").clicked() {
                    close_clicked = true;
                }
            });
        if close_clicked || !open {
            self.show_missing_tools = false;
        }
    }

    fn show_error_window(&mut self, ctx: &egui::Context) {
        let Some(error) = self.error.clone() else {
            return;
        };
        let mut open = true;
        let mut confirmed = false;
        egui::Window::new("Error")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(error);
                if ui.button("OK").clicked() {
                    confirmed = true;
                }
            });
        if confirmed || !open {
            self.error = None;
        }
    }
}

impl eframe::App for FileManagerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_app_close_request(ctx);
        // U-G3: snapshot the previous-frame capture state for
        // shortcut suppression, then forward this frame's events
        // to the captured terminal BEFORE any shortcut handler
        // reads the same input snapshot (events are not consumed
        // by cloning, so suppression — not consumption — is what
        // keeps the two apart).
        let capture_active = self.terminal_capture.is_some();
        self.forward_terminal_capture(ctx);
        self.handle_keyboard(ctx, capture_active);
        self.poll_os_paste(ctx);
        self.poll_search(ctx);
        self.poll_index_build();

        if self.synced_to != self.navigator.current {
            self.path_text = self.navigator.current.display().to_string();
            self.synced_to = self.navigator.current.clone();
        }

        // Repo memo sync: covers navigation sites that did not go
        // through `refresh()` (their `sync_repo()` here is then a no-op
        // because `refresh()` already synced). Reloads panel data only
        // when detection actually re-ran.
        if self.sync_repo() && self.git_panel_open && self.repo_info.is_some() {
            self.refresh_git_data();
        }

        // Folder watcher: same memo-sync spot as the repo sync above
        // (covers navigation that bypassed `refresh()`), then drain
        // events into a debounced auto-refresh.
        self.sync_watcher();
        self.poll_watcher(ctx);
        // Thumbnail + extraction results drain every frame (not only
        // while their views are on screen), with 50ms repaints while
        // workers are busy (inside the pollers).
        self.poll_thumbs(ctx);
        self.poll_extract(ctx);

        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            self.show_toolbar(ui);
        });

        // First bottom panel added is outermost (closest to the screen
        // edge), so the status bar goes first and the Git panel stacks
        // directly above it.
        egui::TopBottomPanel::bottom("statusbar").show(ctx, |ui| {
            self.show_status_bar(ui);
        });

        // Terminal panel before the Git panel, so Git stacks above
        // it (first panel added is outermost/closest to the edge):
        // status bar, then Terminal, then Git.
        //
        // Both bottom panels are registered EVERY frame in this
        // same order (hidden ones at exact height 0): egui panel
        // layout is order-sensitive, and conditionally skipping a
        // panel made the Git panel jump when it reappeared after
        // navigating between repos. A hidden panel's stored
        // PanelState (height 0 from the exact-height frames) is
        // cleared on the hidden -> visible transition so the
        // resizable panel reopens at its default height.
        let shell_visible = self.shell_panel_open;
        if shell_visible && !self.shell_panel_was_visible {
            ctx.data_mut(|data| {
                data.remove::<egui::containers::panel::PanelState>(egui::Id::new("shell-panel"));
            });
        }
        self.shell_panel_was_visible = shell_visible;
        if shell_visible {
            egui::TopBottomPanel::bottom("shell-panel")
                .resizable(true)
                .default_height(220.0)
                .min_height(80.0)
                .show(ctx, |ui| {
                    self.show_shell_panel(ui);
                });
        } else {
            self.shell_output_rect = None;
            egui::TopBottomPanel::bottom("shell-panel")
                .exact_height(0.0)
                .show_separator_line(false)
                .frame(egui::Frame::NONE)
                .show(ctx, |_ui| {});
        }

        let git_visible = self.git_panel_open && self.repo_info.is_some();
        if git_visible && !self.git_panel_was_visible {
            ctx.data_mut(|data| {
                data.remove::<egui::containers::panel::PanelState>(egui::Id::new("git-panel"));
            });
        }
        self.git_panel_was_visible = git_visible;
        if git_visible {
            egui::TopBottomPanel::bottom("git-panel")
                .resizable(true)
                .default_height(240.0)
                .min_height(80.0)
                .show(ctx, |ui| {
                    self.show_git_panel(ui);
                });
        } else {
            self.git_commit_has_focus = false;
            egui::TopBottomPanel::bottom("git-panel")
                .exact_height(0.0)
                .show_separator_line(false)
                .frame(egui::Frame::NONE)
                .show(ctx, |_ui| {});
        }

        egui::SidePanel::left("sidebar")
            .default_width(160.0)
            .show(ctx, |ui| {
                self.show_sidebar(ui);
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            // Painter-only background first, so all content below it
            // (including the context-menu interact) draws on top.
            self.show_central_background(ui);
            // Registered before the content below, so entry widgets drawn
            // afterwards stay on top for their own right-clicks, while
            // right-clicks on empty panel area get this menu. The empty
            // state's ASCII art is non-interactive and does not claim it.
            let bg_rect = ui.available_rect_before_wrap();
            let bg_response = ui.interact(
                bg_rect,
                egui::Id::new("central-context"),
                egui::Sense::click(),
            );
            // No central menu during global results: its Paste/New
            // effects would invisibly hit the folder behind the results.
            // Same while the trash view is open.
            if !self.global_results_active() && !self.trash_view {
                bg_response.context_menu(|ui| {
                    self.show_central_context_menu(ui);
                });
            }
            if self.trash_view {
                // Trash replaces list/grid AND search results: while
                // open, the search field stays usable but its results
                // are not rendered (dispatch order decides).
                egui::ScrollArea::vertical()
                    .scroll_bar_visibility(
                        egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                    )
                    .show(ui, |ui| {
                        self.show_trash(ui);
                    });
            } else if self.global_results_active() {
                egui::ScrollArea::vertical()
                    .scroll_bar_visibility(
                        egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                    )
                    .show(ui, |ui| {
                        self.show_global_results(ui);
                    });
            } else if self.entries.is_empty() && self.last_load_error.is_some() {
                // The listing failed: an error placeholder, not the
                // empty-folder art (which is for genuinely empty
                // successful listings). Checked before the art and
                // independent of the (dismissable) error dialog.
                // Neither placeholder renders rows, so clear the
                // row-focus set (invariant: set = last rendered rows).
                self.row_focus_ids.clear();
                self.show_load_error_placeholder(ui);
            } else if self.entries.is_empty() && self.error.is_none() {
                self.row_focus_ids.clear();
                self.show_empty_state_art(ui);
            } else {
                egui::ScrollArea::vertical()
                    .scroll_bar_visibility(
                        egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible,
                    )
                    .show(ui, |ui| match self.view_mode {
                        ViewMode::List => self.show_list(ui),
                        ViewMode::Grid => self.show_grid(ui),
                    });
            }
        });

        self.show_error_window(ctx);
        self.show_pending_op(ctx);
        self.show_open_with(ctx);
        self.show_reader(ctx);
        self.show_missing_tools_window(ctx);
        // Settings persistence last, so every interaction this frame
        // (view/sort/hidden toggles, navigation, PTY checkbox) is
        // captured; unchanged configs cost one comparison.
        self.sync_persisted_config();
    }
}

/// Presents a `reader::*` error in relaxed Indonesian at display time.
/// The raw error stays in `reader.rs` (test-pinned); it is only echoed
/// after `Detail:` so nothing diagnostic is lost.
fn wrap_reader_error(kind: ReaderKind, err: &str) -> String {
    match kind {
        ReaderKind::Text if err.contains("UTF-8") => {
            "File ini bukan teks UTF-8 (binary), jadi nggak bisa ditampilkan sebagai teks, ya."
                .to_string()
        }
        ReaderKind::Pdf if err.contains("poppler") => format!(
            "PDF-nya nggak bisa dibuka karena poppler-utils belum terpasang. Pasang dulu paket poppler-utils, ya.\nDetail: {err}"
        ),
        ReaderKind::Pdf => format!(
            "PDF-nya nggak bisa dibaca, mungkin file-nya rusak atau bukan PDF yang valid.\nDetail: {err}"
        ),
        ReaderKind::Image => format!(
            "Gambarnya nggak bisa dibaca, mungkin file-nya rusak atau formatnya nggak didukung.\nDetail: {err}"
        ),
        ReaderKind::Docx if err.contains("word/document.xml") => format!(
            "Dokumen DOCX-nya nggak bisa dibaca, mungkin file-nya rusak atau bukan DOCX yang valid.\nDetail: {err}"
        ),
        ReaderKind::Docx => format!(
            "Dokumen DOCX-nya nggak bisa dibuka, mungkin file-nya rusak atau bukan DOCX yang valid.\nDetail: {err}"
        ),
        ReaderKind::Xlsx => format!(
            "Workbook XLSX-nya nggak bisa dibaca, mungkin file-nya rusak atau bukan XLSX yang valid.\nDetail: {err}"
        ),
        ReaderKind::Csv if err.contains("UTF-8") => format!(
            "File CSV ini bukan teks UTF-8, jadi nggak bisa dibaca, ya.\nDetail: {err}"
        ),
        ReaderKind::Csv => format!("CSV-nya nggak bisa dibuka.\nDetail: {err}"),
        ReaderKind::Text => format!("Teksnya nggak bisa dibuka.\nDetail: {err}"),
        ReaderKind::Mermaid => format!("Diagramnya nggak bisa dibuka.\nDetail: {err}"),
        ReaderKind::Archive => format!("Arsipnya tidak bisa dibuka, ya.\nDetail: {err}"),
        ReaderKind::Unsupported => {
            "Jenis file ini belum didukung Reader, ya.".to_string()
        }
    }
}

/// One ribbon B/I/U toggle requested for the selected DOCX paragraph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DocxToggle {
    Bold,
    Italic,
    Underline,
}

/// One grid row/column operation requested from the toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GridOp {
    AddRow,
    DeleteRow,
    AddColumn,
    DeleteColumn,
}

/// Per-cell visual style the grid painter applies beyond the text
/// itself (text-level bold/italic/underline/size ride along in the
/// [`GridModel::cell_rich_text`] RichText). Default (all-`None`/`false`)
/// is the plain fast path: no fill painted, alignment falls back to
/// the type heuristic, single-line truncated text. Only XLSX cells
/// ever produce a non-default value; CSV cells always get the default.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct GridCellVisual {
    /// Full-cell-rect background fill (parsed `#RRGGBB`), if any.
    fill: Option<egui::Color32>,
    /// Explicit alignment from the cell style; `None` = heuristic.
    align: Option<CellAlign>,
    /// Wrap display text to the column width (up to 2 rows, clipped
    /// to the cell rect) instead of truncating to one line.
    wrap: bool,
}

/// String-cell adapter shared by the CSV and XLSX grids. Display text
/// is the cell string for CSV, and the number-formatted cached value
/// for XLSX (formula cells show their cached result, not the formula
/// text — see [`format_cell_display`]); the text an editor starts
/// from ([`GridModel::cell_edit_text`]) stays the raw formula-or-value
/// for XLSX so editing never round-trips through a formatted string.
/// Committing a draft applies the format's own semantics.
trait GridModel {
    fn row_count(&self) -> usize;
    fn col_count(&self) -> usize;
    fn cell_display(&self, row: usize, col: usize) -> String;
    /// Text a cell editor / the formula bar starts from.
    fn cell_edit_text(&self, row: usize, col: usize) -> String {
        self.cell_display(row, col)
    }
    /// Visual style (fill/alignment/wrap) for one cell; default for
    /// CSV and for plain XLSX cells. Cheap field checks only, so the
    /// plain path gains no allocations.
    fn cell_visual_style(&self, _row: usize, _col: usize) -> GridCellVisual {
        GridCellVisual::default()
    }
    /// Styled display text for a grid cell button (CSV: plain, with
    /// the header row strong; XLSX: cell bold/italic/underline/
    /// font-size where set; fill/alignment/wrap go through
    /// [`GridModel::cell_visual_style`] instead).
    fn cell_rich_text(
        &self,
        row: usize,
        _col: usize,
        display: String,
        bold_first_row: bool,
    ) -> egui::RichText {
        let text = egui::RichText::new(display);
        if bold_first_row && row == 0 {
            text.strong()
        } else {
            text
        }
    }
    fn set_cell(&mut self, row: usize, col: usize, draft: String);
    fn add_row(&mut self);
    fn delete_row(&mut self, row: usize);
    fn add_column(&mut self);
    fn delete_column(&mut self, col: usize);
}

struct CsvGridAdapter<'a> {
    doc: &'a mut CsvDocument,
}

impl GridModel for CsvGridAdapter<'_> {
    fn row_count(&self) -> usize {
        self.doc.rows.len()
    }
    fn col_count(&self) -> usize {
        compute_col_count(&self.doc.rows)
    }
    fn cell_display(&self, row: usize, col: usize) -> String {
        self.doc
            .rows
            .get(row)
            .and_then(|r| r.get(col))
            .cloned()
            .unwrap_or_default()
    }
    fn set_cell(&mut self, row: usize, col: usize, draft: String) {
        while self.doc.rows.len() <= row {
            self.doc.rows.push(Vec::new());
        }
        while self.doc.rows[row].len() <= col {
            self.doc.rows[row].push(String::new());
        }
        self.doc.rows[row][col] = draft;
    }
    fn add_row(&mut self) {
        let width = self.col_count().max(1);
        self.doc.rows.push(vec![String::new(); width]);
    }
    fn delete_row(&mut self, row: usize) {
        if row < self.doc.rows.len() {
            self.doc.rows.remove(row);
        }
    }
    fn add_column(&mut self) {
        if self.doc.rows.is_empty() {
            self.doc.rows.push(vec![String::new()]);
        } else {
            for row in &mut self.doc.rows {
                row.push(String::new());
            }
        }
    }
    fn delete_column(&mut self, col: usize) {
        for row in &mut self.doc.rows {
            if col < row.len() {
                row.remove(col);
            }
        }
    }
}

struct XlsxGridAdapter<'a> {
    sheet: &'a mut XlsxSheet,
}

impl GridModel for XlsxGridAdapter<'_> {
    fn row_count(&self) -> usize {
        self.sheet.rows.len()
    }
    fn col_count(&self) -> usize {
        compute_col_count(&self.sheet.rows)
    }
    fn cell_display(&self, row: usize, col: usize) -> String {
        self.sheet
            .rows
            .get(row)
            .and_then(|r| r.get(col))
            .map(format_cell_display)
            .unwrap_or_default()
    }
    fn cell_edit_text(&self, row: usize, col: usize) -> String {
        self.sheet
            .rows
            .get(row)
            .and_then(|r| r.get(col))
            .map(|cell| cell.formula.clone().unwrap_or_else(|| cell.value.clone()))
            .unwrap_or_default()
    }
    fn cell_rich_text(
        &self,
        row: usize,
        col: usize,
        display: String,
        bold_first_row: bool,
    ) -> egui::RichText {
        let mut text = egui::RichText::new(display);
        if bold_first_row && row == 0 {
            text = text.strong();
        }
        if let Some(cell) = self.sheet.rows.get(row).and_then(|r| r.get(col)) {
            if cell.bold {
                text = text.strong();
            }
            if cell.italic {
                text = text.italics();
            }
            if cell.underline {
                text = text.underline();
            }
            // Fill is painted as the full cell rect by the grid (see
            // `cell_visual_style`), not as a text background; on light
            // fills force dark text so the glyphs stay readable.
            if let Some(dark) = cell
                .fill_color
                .as_deref()
                .and_then(parse_hex_color)
                .and_then(fill_text_color)
            {
                text = text.color(dark);
            }
            if let Some(size) = cell.font_size_pt {
                if size.is_finite() {
                    // egui font sizes are points-ish pixels; use the
                    // stored pt size directly, clamped to a sane grid
                    // range so an outlier size cannot blow up the row.
                    text = text.size(size.clamp(8.0, 32.0));
                }
            }
            // `font_name` is intentionally NOT honoured here: only
            // faces loaded into egui exist in the preview, and loading
            // a named system font per cell is out of scope. The saved
            // file still carries the name; the preview uses the UI font.
        }
        text
    }
    fn cell_visual_style(&self, row: usize, col: usize) -> GridCellVisual {
        let Some(cell) = self.sheet.rows.get(row).and_then(|r| r.get(col)) else {
            return GridCellVisual::default();
        };
        GridCellVisual {
            fill: cell.fill_color.as_deref().and_then(parse_hex_color),
            align: match cell.alignment {
                XlsxAlign::General => None,
                XlsxAlign::Left => Some(CellAlign::Left),
                XlsxAlign::Center => Some(CellAlign::Center),
                XlsxAlign::Right => Some(CellAlign::Right),
            },
            wrap: cell.wrap_text,
        }
    }
    fn set_cell(&mut self, row: usize, col: usize, draft: String) {
        while self.sheet.rows.len() <= row {
            self.sheet.rows.push(Vec::new());
        }
        while self.sheet.rows[row].len() <= col {
            self.sheet.rows[row].push(XlsxCell::default());
        }
        let cell = &mut self.sheet.rows[row][col];
        if draft.starts_with('=') {
            // Preserve the cached baseline value: core diff logic and
            // the on-disk cached result both rely on it staying.
            cell.formula = Some(draft);
        } else {
            cell.formula = None;
            cell.value = draft;
        }
    }
    fn add_row(&mut self) {
        let width = self.col_count().max(1);
        self.sheet.rows.push(vec![XlsxCell::default(); width]);
    }
    fn delete_row(&mut self, row: usize) {
        if row < self.sheet.rows.len() {
            self.sheet.rows.remove(row);
        }
    }
    fn add_column(&mut self) {
        if self.sheet.rows.is_empty() {
            self.sheet.rows.push(vec![XlsxCell::default()]);
        } else {
            for row in &mut self.sheet.rows {
                row.push(XlsxCell::default());
            }
        }
    }
    fn delete_column(&mut self, col: usize) {
        for row in &mut self.sheet.rows {
            if col < row.len() {
                row.remove(col);
            }
        }
    }
}

fn reset_grid_editing(grid: &mut GridState) {
    grid.editing = None;
    grid.draft.clear();
    grid.edit_focus_requested = false;
    grid.scroll_to_cell = None;
}

/// Clear the selection itself (unlike `reset_grid_editing`, which
/// only clears the in-progress edit). Called on XLSX sheet switch/
///add/delete alongside `reset_grid_editing`: a selection made on
/// another sheet may fall outside this sheet's bounds, and a stale
/// invisible rect would otherwise enable the style toolbar, whose
/// `apply_xlsx_style` pads the model and marks dirty for a cell
/// that does not exist on screen.
fn clear_selection_on_sheet_change(grid: &mut GridState) {
    grid.selected = None;
    grid.anchor = None;
    grid.range_active = false;
}

fn start_grid_edit(grid: &mut GridState, row: usize, col: usize, display: String) {
    grid.select_single(row, col);
    grid.editing = Some((row, col));
    grid.draft = display;
    grid.edit_focus_requested = true;
}

/// Commit any in-progress cell draft into the model (used by
/// Enter/Tab in the grid and by Ctrl+S before saving). Sets
/// `dirty` only when the draft actually changes the cell's display
/// value (for XLSX an identical formula text is therefore clean);
/// an identical draft is not written at all. This is the one funnel
/// every draft commit goes through, so dirty marking lives here
/// rather than in the `reader_is_dirty` predicate, which only reads
/// the flag they set.
fn commit_grid_draft(grid: &mut GridState, model: &mut dyn GridModel, dirty: &mut bool) {
    if let Some((row, col)) = grid.editing.take() {
        let draft = std::mem::take(&mut grid.draft);
        if draft != model.cell_edit_text(row, col) {
            model.set_cell(row, col, draft);
            // `set_cell` pads the row to `col`, so the cached count
            // can only grow to `col + 1` here (no rescan).
            grid.col_count = grid.col_count.max(col + 1);
            *dirty = true;
            // Grow-on-edit (view-only, never dirty): widen the
            // column if the committed display text no longer fits.
            let display = model.cell_display(row, col);
            grow_column_to_fit(grid, col, &display);
        }
    }
    grid.edit_focus_requested = false;
}

/// Stage the formula-bar draft as the grid draft (when no grid edit
/// is active) so the next `commit_grid_draft`/`commit_xlsx_drafts`
/// funnel call commits it with the usual `=` -> formula semantics.
/// No-op otherwise: an active grid draft always wins over the bar
/// draft. The bar's cell may sit beyond a ragged row's length (the
/// virtual grid selects by max-column count) or even beyond the
/// last row: no bound is checked here because the funnel's
/// `set_cell` pads rows/columns on commit, exactly like typed grid
/// edits — staging unconditionally (sheet must exist) is what keeps
/// a typed formula-bar commit from silently vanishing.
fn preseed_formula_commit(
    grid: &mut GridState,
    doc: &XlsxDocument,
    active_sheet: usize,
    formula_bar_for: &Option<(usize, usize)>,
    formula_bar_draft: &str,
) {
    if grid.editing.is_some() {
        return;
    }
    if doc.sheets.get(active_sheet).is_none() {
        return;
    }
    if let Some((row, col)) = *formula_bar_for {
        grid.editing = Some((row, col));
        grid.draft = formula_bar_draft.to_string();
    }
}

/// Whether the formula-bar draft differs from its cell's current
/// edit text (missing/ragged cells read as empty, so any non-empty
/// staged draft counts dirty and enables Save).
fn formula_bar_is_dirty(
    sheet: &XlsxSheet,
    formula_bar_for: &Option<(usize, usize)>,
    formula_bar_draft: &str,
) -> bool {
    let Some((row, col)) = *formula_bar_for else {
        return false;
    };
    let current = sheet
        .rows
        .get(row)
        .and_then(|r| r.get(col))
        .map(|cell| cell.formula.clone().unwrap_or_else(|| cell.value.clone()))
        .unwrap_or_default();
    current != formula_bar_draft
}

/// Whether an in-progress draft differs from the cell's current
/// display text (toolbar enable/label only; the model itself is
/// untouched until commit).
fn grid_has_dirty_draft(grid: &GridState, model: &dyn GridModel) -> bool {
    match grid.editing {
        Some((row, col)) => grid.draft != model.cell_edit_text(row, col),
        None => false,
    }
}

/// Commit every pending spreadsheet draft held in a Reader state
/// into its model: the cell-edit draft (CSV string; XLSX `=` →
/// formula with cached value preserved, else plain value) and, for
/// XLSX, the sheet-rename draft. Quit/open/save consumers call this
/// BEFORE evaluating `reader_is_dirty`, so a draft-only edit is
/// never silently discarded without the dirty confirmation firing.
/// Rename choice: a whitespace-only rename draft is treated as
/// cancelling the rename (no model change); a non-empty-after-trim
/// draft is applied verbatim (core validation surfaces on save).
/// Either way the rename state is cleared.
fn commit_reader_draft(state: &mut ReaderState) {
    match state {
        ReaderState::Csv {
            doc, grid, dirty, ..
        } => {
            commit_grid_draft(grid, &mut CsvGridAdapter { doc }, dirty);
        }
        ReaderState::Xlsx {
            doc,
            dirty,
            active_sheet,
            grid,
            renaming_sheet,
            rename_draft,
            formula_bar_for,
            formula_bar_draft,
            ..
        } => {
            preseed_formula_commit(grid, doc, *active_sheet, formula_bar_for, formula_bar_draft);
            commit_xlsx_drafts(
                doc,
                *active_sheet,
                grid,
                renaming_sheet,
                rename_draft,
                dirty,
            );
        }
        _ => {}
    }
}

/// Commit the grid draft into the *active* sheet's model, then the
/// rename draft into its sheet's name (see `commit_reader_draft`
/// for the whitespace-only-is-cancel choice). Sheet switches call
/// this while the old sheet is still active, so the draft lands in
/// the sheet it was typed against.
fn commit_xlsx_drafts(
    doc: &mut XlsxDocument,
    active_sheet: usize,
    grid: &mut GridState,
    renaming_sheet: &mut Option<usize>,
    rename_draft: &mut String,
    dirty: &mut bool,
) {
    if active_sheet < doc.sheets.len() {
        let sheet = &mut doc.sheets[active_sheet];
        commit_grid_draft(grid, &mut XlsxGridAdapter { sheet }, dirty);
    }
    if let Some(idx) = *renaming_sheet {
        let valid = idx < doc.sheets.len() && !rename_draft.trim().is_empty();
        if valid && doc.sheets[idx].name != *rename_draft {
            doc.sheets[idx].name = rename_draft.clone();
            *dirty = true;
        }
        *renaming_sheet = None;
        rename_draft.clear();
    }
}

fn render_grid_ops(ui: &mut egui::Ui, grid: &GridState) -> Option<GridOp> {
    let mut op = None;
    ui.horizontal(|ui| {
        if ui.button("Add Row").clicked() {
            op = Some(GridOp::AddRow);
        }
        if ui
            .add_enabled(grid.selected.is_some(), egui::Button::new("Delete Row"))
            .clicked()
        {
            op = Some(GridOp::DeleteRow);
        }
        if ui.button("Add Column").clicked() {
            op = Some(GridOp::AddColumn);
        }
        if ui
            .add_enabled(grid.selected.is_some(), egui::Button::new("Delete Column"))
            .clicked()
        {
            op = Some(GridOp::DeleteColumn);
        }
    });
    op
}

fn apply_grid_op(op: GridOp, grid: &mut GridState, model: &mut dyn GridModel, dirty: &mut bool) {
    match op {
        GridOp::AddRow => {
            model.add_row();
            *dirty = true;
        }
        GridOp::AddColumn => {
            model.add_column();
            *dirty = true;
            grid.col_widths.push(CELL_W);
        }
        GridOp::DeleteRow => {
            if let Some((row, _)) = grid.selected {
                if row < model.row_count() {
                    *dirty = true;
                }
                model.delete_row(row);
                reset_grid_editing(grid);
            }
        }
        GridOp::DeleteColumn => {
            if let Some((_, col)) = grid.selected {
                if col < model.col_count() {
                    *dirty = true;
                }
                model.delete_column(col);
                if col < grid.col_widths.len() {
                    grid.col_widths.remove(col);
                }
                reset_grid_editing(grid);
            }
        }
    }
    // Refresh the cached column count once per op (user-paced, not
    // per frame); the clamp below reads the cache.
    grid.col_count = model.col_count();
    // Keep the selection inside the (possibly shrunk) model; an
    // empty axis (no rows or no columns) clears it entirely.
    if model.row_count() == 0 || grid.col_count == 0 {
        grid.selected = None;
        grid.anchor = None;
        grid.range_active = false;
    } else {
        let clamp = |cell: (usize, usize)| {
            (
                cell.0.min(model.row_count() - 1),
                cell.1.min(grid.col_count - 1),
            )
        };
        if let Some(selected) = grid.selected {
            grid.selected = Some(clamp(selected));
        }
        if let Some(anchor) = grid.anchor {
            grid.anchor = Some(clamp(anchor));
        }
    }
}

/// `Sheet{n}` by trying suffixes from 1 up, case-insensitively unique.
fn unique_sheet_name(doc: &XlsxDocument) -> String {
    let mut n = 1usize;
    loop {
        let candidate = format!("Sheet{n}");
        if !doc
            .sheets
            .iter()
            .any(|sheet| sheet.name.eq_ignore_ascii_case(&candidate))
        {
            return candidate;
        }
        n += 1;
    }
}

/// Spreadsheet column label: 0 -> "A", 25 -> "Z", 26 -> "AA".
fn column_label(col: usize) -> String {
    let mut n = col + 1;
    let mut bytes = Vec::new();
    while n > 0 {
        n -= 1;
        bytes.push(b'A' + (n % 26) as u8);
        n /= 26;
    }
    bytes.reverse();
    String::from_utf8(bytes).expect("column label bytes are ASCII")
}

/// A1-style address for a 0-based cell: `cell_address(1, 6) == "B7"`.
fn cell_address(col: usize, row: usize) -> String {
    format!("{}{}", column_label(col), row + 1)
}

/// Parse an A1-style address (`B7`, case-insensitive, surrounding
/// whitespace ignored) into 0-based `(row, col)`. Letters first,
/// then digits with row >= 1; anything else is `None`.
fn parse_cell_address(text: &str) -> Option<(usize, usize)> {
    let text = text.trim();
    let split = text.find(|c: char| !c.is_ascii_alphabetic())?;
    let (letters, digits) = text.split_at(split);
    if letters.is_empty() || digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut col: usize = 0;
    for b in letters.bytes() {
        col = col
            .checked_mul(26)?
            .checked_add((b.to_ascii_uppercase() - b'A') as usize + 1)?;
    }
    let row_num: usize = digits.parse().ok()?;
    if row_num == 0 {
        return None;
    }
    Some((row_num - 1, col - 1))
}

/// Parse `"#RRGGBB"` (the `#` is optional) into an opaque colour;
/// anything else is `None`.
fn parse_hex_color(text: &str) -> Option<egui::Color32> {
    let hex = text.strip_prefix('#').unwrap_or(text);
    if hex.len() != 6 {
        return None;
    }
    let value = u32::from_str_radix(hex, 16).ok()?;
    Some(egui::Color32::from_rgb(
        ((value >> 16) & 0xFF) as u8,
        ((value >> 8) & 0xFF) as u8,
        (value & 0xFF) as u8,
    ))
}

/// Text colour to paint on a cell with fill `fill`: dark text on
/// light fills (where the theme's light text would be unreadable),
/// `None` on dark fills (keep the theme default). Threshold:
/// perceived brightness `(0.299R + 0.587G + 0.114B) / 255 > 0.6`
/// (grey 153 sits exactly on the boundary and keeps theme text).
fn fill_text_color(fill: egui::Color32) -> Option<egui::Color32> {
    let brightness =
        (0.299 * f32::from(fill.r()) + 0.587 * f32::from(fill.g()) + 0.114 * f32::from(fill.b()))
            / 255.0;
    if brightness > 0.6 {
        Some(egui::Color32::from_rgb(24, 24, 24))
    } else {
        None
    }
}

/// Format a colour as uppercase `"#RRGGBB"` (alpha dropped), the
/// shape `XlsxCell::fill_color` carries.
fn format_hex_color(color: egui::Color32) -> String {
    format!("#{:02X}{:02X}{:02X}", color.r(), color.g(), color.b())
}

/// Insert thousands separators into an integer string (sign aware).
fn add_thousands(int_part: &str) -> String {
    let (sign, digits) = match int_part.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", int_part),
    };
    let mut grouped = String::new();
    for (i, ch) in digits.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    format!("{}{}", sign, grouped.chars().rev().collect::<String>())
}

fn format_thousands(value: f64, decimals: usize) -> String {
    let raw = format!("{value:.decimals$}");
    match raw.split_once('.') {
        Some((int, frac)) => format!("{}.{}", add_thousands(int), frac),
        None => add_thousands(&raw),
    }
}

/// Format `value` under one of the supported number-format codes;
/// `None` for any other code (caller keeps the raw text).
fn format_number_with_code(value: f64, code: &str) -> Option<String> {
    Some(match code {
        "0" => format!("{value:.0}"),
        "0.00" => format!("{value:.2}"),
        "#,##0" => format_thousands(value, 0),
        "#,##0.00" => format_thousands(value, 2),
        "0%" => format!("{:.0}%", value * 100.0),
        "0.00%" => format!("{:.2}%", value * 100.0),
        _ => return None,
    })
}

/// Whether a number-format code is a date/time code this formatter
/// handles: (ignoring `"…"` quoted literals, `\x` escapes and
/// `[...]` bracketed prefixes — colour/locale instructions whose
/// letters never count) it contains `y` or `d`, or `m` together
/// with `h`/`s`. Elapsed-time codes (`[h]:mm:ss`, `[hh]:mm`) are
/// explicitly NOT date codes here: their hour is a total, not a
/// clock hour, so they keep the raw/numeric passthrough.
/// Allocation-free single char scan (called per formatted cell).
fn is_date_format_code(code: &str) -> bool {
    let (mut has_y, mut has_d, mut has_m, mut has_h, mut has_s) =
        (false, false, false, false, false);
    let mut in_quote = false;
    let mut in_bracket = false;
    // Bracket content so far: elapsed means exactly `h` or `hh`.
    let (mut bracket_len, mut bracket_all_h) = (0usize, true);
    let mut escaped = false;
    for ch in code.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_bracket {
            if ch == ']' {
                if bracket_all_h && (bracket_len == 1 || bracket_len == 2) {
                    return false;
                }
                in_bracket = false;
            } else {
                bracket_len += 1;
                bracket_all_h &= ch.eq_ignore_ascii_case(&'h');
            }
            continue;
        }
        if in_quote {
            if ch == '"' {
                in_quote = false;
            }
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => in_quote = true,
            '[' => {
                in_bracket = true;
                bracket_len = 0;
                bracket_all_h = true;
            }
            _ => match ch.to_ascii_lowercase() {
                'y' => has_y = true,
                'd' => has_d = true,
                'm' => has_m = true,
                'h' => has_h = true,
                's' => has_s = true,
                _ => {}
            },
        }
    }
    has_y || has_d || (has_m && (has_h || has_s))
}

/// Format an Excel date serial under a date/time format code.
///
/// Epoch note: the serial is treated uniformly as days since
/// 1899-12-30. Real Excel has the 1900 leap-year bug (serials before
/// 1900-03-01 are off by one vs. this mapping); modern dates
/// (>= 1900-03-01, effectively every real file) agree either way, so
/// the simplification is invisible in practice. Negative or
/// non-finite serials yield `None` (caller keeps the raw text).
///
/// Token replacement is case-insensitive: `yyyy`/`yy` year, `mm`/`m`
/// month or minutes (minutes when the previous field is an hour or
/// the next field is seconds, per Excel's rule), `dd`/`d` day,
/// `hh`/`h` hour (12-hour when an `am/pm`/`a/p` token is present),
/// `ss`/`s` second — doubled letters zero-pad, single letters don't.
/// `"…"` quoted segments and `\x` escapes copy literally without
/// tokenizing inside; everything else copies verbatim. Bracketed
/// prefixes (`[Red]`, `[$-409]`) are dropped from the output (they
/// are instructions, not display text); elapsed `[h]`/`[hh]` codes
/// return `None` (not formattable — see `is_date_format_code`).
/// `;` section splits are not interpreted (out of scope).
fn format_excel_date(serial: f64, code: &str) -> Option<String> {
    if !serial.is_finite() || serial < 0.0 {
        return None;
    }
    let mut days = serial.floor() as i64;
    let frac = serial - days as f64;
    let mut secs_of_day = (frac * 86_400.0).round() as i64;
    if secs_of_day >= 86_400 {
        days += 1;
        secs_of_day -= 86_400;
    }
    let hour24 = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    // 1899-12-30 is 25569 days before the Unix epoch (1970-01-01).
    let (year, month, day) = civil_from_days(days - 25_569);

    #[derive(Clone, Copy, PartialEq)]
    enum Tok {
        Lit(char),
        /// `(letter, run length)` for y/m/d/h/s runs.
        Field(char, usize),
        /// `am/pm` (5) or `a/p` (3), by source length.
        AmPm(usize),
    }
    let chars: Vec<char> = code.chars().collect();
    let mut tokens: Vec<Tok> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '"' {
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                tokens.push(Tok::Lit(chars[i]));
                i += 1;
            }
            i += 1; // closing quote (or one past the end)
            continue;
        }
        if ch == '\\' && i + 1 < chars.len() {
            tokens.push(Tok::Lit(chars[i + 1]));
            i += 2;
            continue;
        }
        if ch == '[' {
            // Bracketed prefix (colour/locale): dropped from the
            // display entirely, never tokenised. Elapsed `[h]`/`[hh]`
            // makes the whole code unformattable here (see
            // `is_date_format_code`).
            let start = i + 1;
            let mut end = start;
            while end < chars.len() && chars[end] != ']' {
                end += 1;
            }
            let content = &chars[start..end];
            let is_elapsed = (content.len() == 1 || content.len() == 2)
                && content.iter().all(|c| c.eq_ignore_ascii_case(&'h'));
            if is_elapsed {
                return None;
            }
            i = if end < chars.len() { end + 1 } else { end };
            continue;
        }
        let starts_with = |pat: &str| {
            chars.get(i..i + pat.len()).is_some_and(|s| {
                s.iter()
                    .zip(pat.chars())
                    .all(|(a, b)| a.to_ascii_lowercase() == b)
            })
        };
        if starts_with("am/pm") {
            tokens.push(Tok::AmPm(5));
            i += 5;
            continue;
        }
        if starts_with("a/p") {
            tokens.push(Tok::AmPm(3));
            i += 3;
            continue;
        }
        let lower = ch.to_ascii_lowercase();
        if matches!(lower, 'y' | 'm' | 'd' | 'h' | 's') {
            let mut len = 1;
            while i + len < chars.len() && chars[i + len].to_ascii_lowercase() == lower {
                len += 1;
            }
            tokens.push(Tok::Field(lower, len));
            i += len;
            continue;
        }
        tokens.push(Tok::Lit(ch));
        i += 1;
    }

    let has_ampm = tokens.iter().any(|t| matches!(t, Tok::AmPm(_)));
    let hour12 = match hour24 % 12 {
        0 => 12,
        h => h,
    };
    let pad = |value: i64, len: usize| {
        if len >= 2 {
            format!("{value:02}")
        } else {
            value.to_string()
        }
    };

    let mut out = String::new();
    let mut prev_field: Option<char> = None;
    for (idx, tok) in tokens.iter().enumerate() {
        match *tok {
            Tok::Lit(ch) => out.push(ch),
            Tok::AmPm(len) => {
                if len == 5 {
                    out.push_str(if hour24 < 12 { "AM" } else { "PM" });
                } else {
                    out.push(if hour24 < 12 { 'A' } else { 'P' });
                }
            }
            Tok::Field(letter, len) => {
                let next_field = tokens[idx + 1..].iter().find_map(|t| match t {
                    Tok::Field(c, _) => Some(*c),
                    Tok::AmPm(_) => Some('a'),
                    Tok::Lit(_) => None,
                });
                let text = match letter {
                    'y' => {
                        if len >= 4 {
                            format!("{year:04}")
                        } else {
                            format!("{:02}", year.rem_euclid(100))
                        }
                    }
                    'm' => {
                        let is_minutes = prev_field == Some('h') || next_field == Some('s');
                        if is_minutes {
                            pad(minute, len)
                        } else {
                            pad(i64::from(month), len)
                        }
                    }
                    'd' => pad(i64::from(day), len),
                    'h' => pad(if has_ampm { hour12 } else { hour24 }, len),
                    's' => pad(second, len),
                    _ => unreachable!(),
                };
                out.push_str(&text);
                prev_field = Some(letter);
            }
        }
    }
    Some(out)
}

/// Grid display text for an XLSX cell: the stored (cached) value,
/// run through its number format when one is present and the value
/// parses as f64. Date/time codes take precedence over numeric
/// codes. Formula cells display their cached result like any other
/// cell (the formula itself lives in the formula bar / cell editor);
/// unrecognised codes and non-numeric values pass through unchanged.
fn format_cell_display(cell: &XlsxCell) -> String {
    if let Some(code) = &cell.number_format {
        if let Ok(value) = cell.value.trim().parse::<f64>() {
            if value.is_finite() && is_date_format_code(code) {
                if let Some(formatted) = format_excel_date(value, code) {
                    return formatted;
                }
                // Negative/non-finite serials keep the raw text
                // (and never fall through to numeric codes).
                return cell.value.clone();
            }
            if let Some(formatted) = format_number_with_code(value, code) {
                return formatted;
            }
        }
    }
    cell.value.clone()
}

/// Trimmed number for status text: integers plain, otherwise up to
/// 2 decimal places with trailing zeros dropped (`2.50` -> `"2.5"`,
/// `-0.0` -> `"0"`).
fn format_number_trim(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    if value.fract() == 0.0 && value.abs() < 1e15 {
        return format!("{}", value as i64);
    }
    let fixed = format!("{value:.2}");
    let trimmed = fixed.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-" {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// `(sum, average, numeric_count)` over the inclusive rect: cells
/// whose stored value parses as a finite f64 contribute (formula
/// cells use their cached value; non-finite parses such as
/// `"inf"`/`"NaN"` are skipped); text and missing cells are ignored.
/// The rect is clamped to the sheet by the iteration itself.
fn range_aggregates(sheet: &XlsxSheet, rect: (usize, usize, usize, usize)) -> (f64, f64, usize) {
    let (r1, c1, r2, c2) = rect;
    let mut sum = 0.0;
    let mut count = 0usize;
    for row in sheet.rows.iter().skip(r1).take(r2 - r1 + 1) {
        for cell in row.iter().skip(c1).take(c2 - c1 + 1) {
            if let Ok(value) = cell.value.trim().parse::<f64>() {
                // Non-finite parses ("inf"/"NaN"/...) never enter the
                // aggregates: one would poison Sum/Average for the range.
                if value.is_finite() {
                    sum += value;
                    count += 1;
                }
            }
        }
    }
    let average = if count > 0 { sum / count as f64 } else { 0.0 };
    (sum, average, count)
}

/// Status-bar text for a selection rectangle (blank with no
/// selection; count-only when nothing in it is numeric).
fn range_status_text(sheet: &XlsxSheet, rect: Option<(usize, usize, usize, usize)>) -> String {
    let Some(rect) = rect else {
        return String::new();
    };
    let (sum, average, count) = range_aggregates(sheet, rect);
    if count == 0 {
        return "Count: 0".to_string();
    }
    format!(
        "Sum: {} \u{00B7} Average: {} \u{00B7} Count: {}",
        format_number_trim(sum),
        format_number_trim(average),
        count
    )
}

/// Grow `sheet` so `(row, col)` exists (mirrors the grid adapter's
/// `set_cell` padding) and return that cell.
fn ensure_xlsx_cell(sheet: &mut XlsxSheet, row: usize, col: usize) -> &mut XlsxCell {
    while sheet.rows.len() <= row {
        sheet.rows.push(Vec::new());
    }
    while sheet.rows[row].len() <= col {
        sheet.rows[row].push(XlsxCell::default());
    }
    &mut sheet.rows[row][col]
}

/// Apply a style mutation to every cell in the inclusive rect;
/// returns whether any cell actually changed (the dirty funnel for
/// style-toolbar actions: compare-before-write per cell).
fn apply_xlsx_style(
    sheet: &mut XlsxSheet,
    rect: (usize, usize, usize, usize),
    mut f: impl FnMut(&mut XlsxCell),
) -> bool {
    let mut changed = false;
    for row in rect.0..=rect.2 {
        for col in rect.1..=rect.3 {
            let cell = ensure_xlsx_cell(sheet, row, col);
            let before = cell.clone();
            f(cell);
            if *cell != before {
                changed = true;
            }
        }
    }
    changed
}

/// Per-type horizontal alignment of a cell's display text: text
/// reads left, numbers/dates right (Excel's convention), booleans
/// centered.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum CellAlign {
    Left,
    Center,
    Right,
}

/// Classify `text` for [`CellAlign`]: ASCII-trimmed empty → Left;
/// `true`/`false` (case-insensitive) → Center; numeric (optional
/// sign, thousand commas, decimal part, trailing `%`, or finite
/// scientific notation like `1e5`; `inf`/`NaN` never count) or
/// date-like (`2026-01-15`, `15/01/2026`: digit-led, only
/// `[0-9./-]`, a `/`/`-` separator with digits on both sides) →
/// Right; anything else → Left.
/// Alignment for one grid cell: the CSV header row always centers;
/// an explicit XLSX cell alignment wins next; otherwise the
/// [`cell_align`] type heuristic applies.
fn resolve_cell_align(
    header_center: bool,
    explicit: Option<CellAlign>,
    display: &str,
) -> CellAlign {
    if header_center {
        CellAlign::Center
    } else if let Some(align) = explicit {
        align
    } else {
        cell_align(display)
    }
}

pub fn cell_align(text: &str) -> CellAlign {
    let trimmed = text.trim_matches(|c: char| c.is_ascii_whitespace());
    if trimmed.is_empty() {
        return CellAlign::Left;
    }
    if trimmed.eq_ignore_ascii_case("true") || trimmed.eq_ignore_ascii_case("false") {
        return CellAlign::Center;
    }
    if is_numeric_display(trimmed) || is_date_display(trimmed) {
        return CellAlign::Right;
    }
    CellAlign::Left
}

/// Numeric-display check for [`cell_align`]: strip one trailing
/// `%`, drop thousand commas, then require a finite `f64` parse
/// whose first char is a digit or sign and which contains a digit
/// (the finiteness check is what keeps `inf`/`NaN` out; the parse
/// itself keeps alphabetic tokens other than the `e`/`E` exponent
/// out).
fn is_numeric_display(trimmed: &str) -> bool {
    let unsigned = trimmed.strip_suffix('%').unwrap_or(trimmed);
    let cleaned: String = unsigned.chars().filter(|c| *c != ',').collect();
    let mut chars = cleaned.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_digit() || first == '-' || first == '+') {
        return false;
    }
    if !cleaned.chars().any(|c| c.is_ascii_digit()) {
        return false;
    }
    cleaned
        .parse::<f64>()
        .map(|value| value.is_finite())
        .unwrap_or(false)
}

/// Date-like check for [`cell_align`]: digit-led, only `[0-9./-]`,
/// with at least one `/`/`-` separator flanked by digits.
fn is_date_display(trimmed: &str) -> bool {
    if !trimmed.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return false;
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_digit() || c == '.' || c == '/' || c == '-')
    {
        return false;
    }
    let bytes: Vec<char> = trimmed.chars().collect();
    bytes
        .windows(3)
        .any(|w| (w[1] == '/' || w[1] == '-') && w[0].is_ascii_digit() && w[2].is_ascii_digit())
}

/// Content-based column widths from sampled display rows: column
/// count is the max row length (no rows / all-empty rows → empty
/// vec); each column's width is its longest cell (in Unicode
/// chars, not bytes) times `char_w` plus 16px padding, clamped to
/// [56, 420]. `char_w <= 0` (or non-finite) falls back to 7.0px,
/// the measured width of the bundled monospace at the default
/// size, so headless callers/tests still get sane widths.
pub fn auto_column_widths(rows: &[Vec<String>], char_w: f32) -> Vec<f32> {
    let char_w = if char_w > 0.0 && char_w.is_finite() {
        char_w
    } else {
        7.0
    };
    let col_count = rows.iter().map(Vec::len).max().unwrap_or(0);
    (0..col_count)
        .map(|col| {
            let max_len = rows
                .iter()
                .filter_map(|row| row.get(col))
                .map(|cell| cell.chars().count())
                .max()
                .unwrap_or(0);
            (max_len as f32 * char_w + 16.0).clamp(56.0, GRID_COL_W_MAX)
        })
        .collect()
}

/// Columns intersecting `[scroll, scroll + viewport)` given each
/// column's x-start `offsets[i]` (prefix sums; `offsets.len()` is
/// the column count and the last offset is <= `total`). Scroll is
/// clamped to `[0, total]`; a non-positive viewport or zero
/// columns yields an empty range at the clamped start column. A
/// column starting exactly at the viewport's far edge does not
/// intersect it.
pub fn visible_range_var(
    offsets: &[f32],
    total: f32,
    scroll: f32,
    viewport: f32,
) -> std::ops::Range<usize> {
    let count = offsets.len();
    if count == 0 {
        return 0..0;
    }
    let total = if total.is_finite() && total > 0.0 {
        total
    } else {
        0.0
    };
    let clamped = if scroll.is_finite() {
        scroll.clamp(0.0, total)
    } else if scroll > 0.0 {
        total
    } else {
        0.0
    };
    // Column containing `clamped` (or `count` when scrolled to/past
    // the very end): last offset <= clamped, shifted by one.
    let start = if clamped >= total {
        count
    } else {
        offsets
            .partition_point(|&off| off <= clamped)
            .saturating_sub(1)
            .min(count)
    };
    if viewport <= 0.0 || !viewport.is_finite() {
        return start..start;
    }
    let end_pos = clamped + viewport;
    let end = offsets.partition_point(|&off| off < end_pos).min(count);
    start..end.max(start)
}

/// Prefix-sum x-starts for `widths` (`offsets[i]` = sum of the
/// widths before column i).
fn column_offsets(widths: &[f32]) -> Vec<f32> {
    let mut offsets = Vec::with_capacity(widths.len());
    let mut acc = 0.0f32;
    for width in widths {
        offsets.push(acc);
        acc += *width;
    }
    offsets
}

/// Monospace char width (px) measured from a 10-digit layout job
/// in the UI's monospace style; 7.0 fallback if the measurement
/// is degenerate.
fn measure_char_w(ui: &egui::Ui) -> f32 {
    let font_id = ui
        .style()
        .text_styles
        .get(&egui::TextStyle::Monospace)
        .cloned()
        .unwrap_or_else(|| egui::FontId::monospace(14.0));
    let job = egui::text::LayoutJob::single_section(
        "0123456789".to_string(),
        egui::text::TextFormat {
            font_id,
            ..Default::default()
        },
    );
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    let width = galley.size().x / 10.0;
    if width > 0.0 && width.is_finite() {
        width
    } else {
        7.0
    }
}

/// Same measurement as [`measure_char_w`] but from a bare
/// `Context` (reader open, before any `Ui` exists): default
/// monospace style at 14px, 7.0 fallback.
fn measure_char_w_ctx(ctx: &egui::Context) -> f32 {
    let job = egui::text::LayoutJob::single_section(
        "0123456789".to_string(),
        egui::text::TextFormat {
            font_id: egui::FontId::monospace(14.0),
            ..Default::default()
        },
    );
    let galley = ctx.fonts_mut(|f| f.layout_job(job));
    let width = galley.size().x / 10.0;
    if width > 0.0 && width.is_finite() {
        width
    } else {
        7.0
    }
}

/// Sampled content widths for a grid model: display strings of
/// the first [`GRID_SAMPLE_ROWS`] rows (CSV raw cells; XLSX
/// number-formatted display, via the model's own
/// `cell_display`), measured once per open / sheet switch.
fn sampled_column_widths(model: &dyn GridModel, char_w: f32) -> Vec<f32> {
    let rows = model.row_count().min(GRID_SAMPLE_ROWS);
    let cols = model.col_count();
    let sample: Vec<Vec<String>> = (0..rows)
        .map(|row| (0..cols).map(|col| model.cell_display(row, col)).collect())
        .collect();
    auto_column_widths(&sample, char_w)
}

/// Immutable CSV sampling for reader open: display strings are
/// the raw cells of the first [`GRID_SAMPLE_ROWS`] rows.
fn sampled_csv_widths(doc: &CsvDocument, char_w: f32) -> Vec<f32> {
    let n = doc.rows.len().min(GRID_SAMPLE_ROWS);
    auto_column_widths(&doc.rows[..n], char_w)
}

/// Immutable XLSX sampling for reader open: display strings are
/// the number-formatted cells of the first
/// [`GRID_SAMPLE_ROWS`] rows.
fn sampled_xlsx_widths(sheet: &XlsxSheet, char_w: f32) -> Vec<f32> {
    let sample: Vec<Vec<String>> = sheet
        .rows
        .iter()
        .take(GRID_SAMPLE_ROWS)
        .map(|row| row.iter().map(format_cell_display).collect())
        .collect();
    auto_column_widths(&sample, char_w)
}

/// Grow-on-edit: widen `grid.col_widths[col]` (extending with the
/// fallback width up to `col`) when the committed `text` needs
/// more room than the column has. View-only; never dirty.
fn grow_column_to_fit(grid: &mut GridState, col: usize, text: &str) {
    let char_w = if grid.char_w > 0.0 && grid.char_w.is_finite() {
        grid.char_w
    } else {
        7.0
    };
    while grid.col_widths.len() <= col {
        grid.col_widths.push(CELL_W);
    }
    let needed = text.chars().count() as f32 * char_w + 16.0;
    if needed > grid.col_widths[col] && grid.col_widths[col] < GRID_COL_W_MAX {
        grid.col_widths[col] = needed.min(GRID_COL_W_MAX);
    }
}

/// Cells intersecting a viewport span: given the scroll `offset`
/// (points) of the viewport's near edge within the content, the
/// `viewport` length, the fixed `cell` stride, and the total cell
/// `count`, returns the clamped `[start, end)` cell range to build.
/// Empty-safe (zero count, zero/negative viewport, zero cell) and
/// past-end safe (offset beyond the content clamps to `count..count`).
fn visible_range(offset: f32, viewport: f32, cell: f32, count: usize) -> std::ops::Range<usize> {
    if count == 0 || cell <= 0.0 || !cell.is_finite() {
        return 0..0;
    }
    let start = if offset <= 0.0 {
        0
    } else {
        (offset / cell).floor() as usize
    }
    .min(count);
    if viewport <= 0.0 || !viewport.is_finite() {
        return start..start;
    }
    let end = ((offset.max(0.0) + viewport) / cell).ceil() as usize;
    let end = end.min(count).max(start);
    start..end
}

/// Expand a visible range by one cell on each side (clamped), as
/// cheap insurance against sub-pixel rounding at the viewport
/// edges. An empty range stays empty.
fn expand_visible_range(range: std::ops::Range<usize>, count: usize) -> std::ops::Range<usize> {
    if range.is_empty() {
        return range;
    }
    range.start.saturating_sub(1)..(range.end + 1).min(count)
}

/// A cell's rect in grid-content coordinates: the row-number
/// gutter plus the column's prefix offset / sampled width, and
/// the header row height plus fixed row strides.
fn grid_cell_rect(row: usize, col: usize, offsets: &[f32], widths: &[f32]) -> egui::Rect {
    let x = offsets.get(col).copied().unwrap_or(0.0);
    let w = widths.get(col).copied().unwrap_or(CELL_W);
    egui::Rect::from_min_size(
        egui::pos2(GRID_GUTTER_W + x, CELL_H + row as f32 * CELL_H),
        egui::vec2(w, CELL_H),
    )
}

/// Layout-input cap (chars) for wrapped cells: at most 2 rows are
/// ever shown, and 2 rows at any sane column width hold far fewer
/// than this, so laying out a 10k-char cell in full every frame
/// would be wasted work. Display-only — the editor path reads the
/// full text via `cell_edit_text`.
const WRAP_LAYOUT_MAX_CHARS: usize = 1024;

/// The first [`WRAP_LAYOUT_MAX_CHARS`] chars of `display` (whole
/// string when shorter), never splitting a char.
fn wrap_layout_text(display: &str) -> &str {
    match display.char_indices().nth(WRAP_LAYOUT_MAX_CHARS) {
        Some((idx, _)) => &display[..idx],
        None => display,
    }
}

/// Shared spreadsheet grid, virtualised in both axes: only cells
/// intersecting the scroll viewport are built, so rendering cost
/// depends on the window size, not the model size (100k rows x 200
/// columns stays instant). Mechanics, chosen for egui 0.33:
/// `ScrollArea::both().show_viewport` hands the closure the
/// viewport rect (`min` == scroll offset, `size` == inner size),
/// which is what BOTH ranges need — `show_rows` only exposes a row
/// range and cannot report the horizontal offset, and its pinned
/// row rect would fight the per-row horizontal spacer + header
/// alignment. Total content size is preserved with spacers
/// (above/below the rendered rows, before/after the rendered
/// columns in each row), so scrollbars and offsets stay exact.
/// Item spacing is zeroed inside the scroll content so each row's
/// stride is exactly [`CELL_H`] and each column's width is its
/// sampled entry in `grid.col_widths` (prefix-summed per frame).
/// `keys_suppressed` (an XLSX
/// sheet rename is in progress) makes all grid key handling inert
/// this frame, so a rename Enter/Esc cannot leak into a cell edit —
/// egui `key_pressed` lasts the whole frame. Returns whether a cell
/// editor had focus this frame.
fn render_grid(
    ui: &mut egui::Ui,
    model: &mut dyn GridModel,
    grid: &mut GridState,
    dirty: &mut bool,
    bold_first_row: bool,
    keys_suppressed: bool,
) -> bool {
    let row_count = model.row_count();
    // Cached column count (maintained at open / sheet switch /
    // grid ops / commits): per-frame rendering must not rescan
    // every row for the max length.
    let mut col_count = grid.col_count;
    // Measure once per render: the commit funnel below (and any
    // other funnel call this frame) grows columns from it.
    grid.char_w = measure_char_w(ui);
    // Keep widths aligned with the model's columns (sampling on
    // open / sheet switch, `apply_grid_op` and grow-on-edit keep
    // them in step; this only covers paths that bypassed those).
    if grid.col_widths.len() < col_count {
        grid.col_widths.resize(col_count, CELL_W);
    } else if grid.col_widths.len() > col_count {
        grid.col_widths.truncate(col_count);
    }

    // Hoisted edit keys: Enter/Tab/Esc for an active edit are handled
    // here, before the (virtualised) cells render, so the draft
    // commits/cancels by keyboard even when its cell has scrolled
    // off-screen and its TextEdit is not mounted this frame.
    let mut edit_key_consumed = false;
    if !keys_suppressed {
        if let Some((row, col)) = grid.editing {
            let (enter, esc, tab) = ui.input(|input| {
                (
                    input.key_pressed(egui::Key::Enter),
                    input.key_pressed(egui::Key::Escape),
                    input.key_pressed(egui::Key::Tab),
                )
            });
            if esc {
                reset_grid_editing(grid);
                edit_key_consumed = true;
            } else if enter || tab {
                commit_grid_draft(grid, model, dirty);
                // The commit may have padded a row further.
                col_count = grid.col_count;
                edit_key_consumed = true;
                if row_count > 0 && col_count > 0 {
                    let new_selection = if enter {
                        ((row + 1).min(row_count - 1), col.min(col_count - 1))
                    } else {
                        (row.min(row_count - 1), (col + 1).min(col_count - 1))
                    };
                    grid.select_single(new_selection.0, new_selection.1);
                    grid.scroll_to_cell = Some(new_selection);
                }
            }
        }
    }

    // Enter/F2 on the selected cell starts editing it.
    if grid.editing.is_none() && !keys_suppressed && !edit_key_consumed {
        if let Some((row, col)) = grid.selected {
            if row < row_count && col < col_count {
                let (enter, f2) = ui.input(|input| {
                    (
                        input.key_pressed(egui::Key::Enter),
                        input.key_pressed(egui::Key::F2),
                    )
                });
                if enter || f2 {
                    let display = model.cell_edit_text(row, col);
                    start_grid_edit(grid, row, col, display);
                    grid.scroll_to_cell = Some((row, col));
                }
            }
        }
    }
    let pending_scroll = grid.scroll_to_cell.take();
    let mut editor_focused = false;

    // Prefix offsets per frame from the (possibly just-grown)
    // widths: O(cols), and always consistent with the live Vec.
    let col_offsets = column_offsets(&grid.col_widths);
    let cols_total_w = grid.col_widths.iter().sum::<f32>();
    let total_w = GRID_GUTTER_W + cols_total_w;
    let total_h = (row_count + 1) as f32 * CELL_H;

    // Finite bound (see Reader scroll fix): without it the viewport
    // grows to the full grid height and wheel scrolling/virtualisation
    // break. The small reserve leaves room for the XLSX status label
    // rendered after this grid at its call site.
    let grid_max_height = (ui.available_height() - 20.0).max(60.0);
    let output = egui::ScrollArea::both()
        .scroll_bar_visibility(egui::containers::scroll_area::ScrollBarVisibility::AlwaysVisible)
        .max_height(grid_max_height)
        .show_viewport(ui, |ui, viewport| {
            ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
            if row_count == 0 || col_count == 0 {
                ui.label("Belum ada sel — pakai Add Row / Add Column, ya.");
                return editor_focused;
            }
            // Content origin in screen coordinates, for scroll targets.
            let origin = ui.min_rect().min;
            if let Some((row, col)) = pending_scroll {
                if row < row_count && col < col_count {
                    let rect = grid_cell_rect(row, col, &col_offsets, &grid.col_widths)
                        .translate(origin.to_vec2());
                    ui.scroll_to_rect_animation(rect, None, egui::style::ScrollAnimation::none());
                }
            }
            let row_range = expand_visible_range(
                visible_range(
                    viewport.min.y - CELL_H,
                    viewport.height(),
                    CELL_H,
                    row_count,
                ),
                row_count,
            );
            let col_range = expand_visible_range(
                visible_range_var(
                    &col_offsets,
                    cols_total_w,
                    viewport.min.x - GRID_GUTTER_W,
                    viewport.width(),
                ),
                col_count,
            );
            let leading_w = col_offsets
                .get(col_range.start)
                .copied()
                .unwrap_or(cols_total_w);
            let trailing_end_x = col_offsets
                .get(col_range.end)
                .copied()
                .unwrap_or(cols_total_w);
            let trailing_w = total_w - (GRID_GUTTER_W + trailing_end_x);

            if row_range.start == 0 {
                // Column header row (A, B, ..., Z, AA, ...) for the
                // visible columns, aligned under their cells.
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [GRID_GUTTER_W, CELL_H],
                        egui::Label::new("").selectable(false),
                    );
                    ui.add_space(leading_w);
                    for col in col_range.clone() {
                        let w = grid.col_widths.get(col).copied().unwrap_or(CELL_W);
                        ui.add_sized(
                            [w, CELL_H],
                            egui::Label::new(column_label(col))
                                .halign(egui::Align::Center)
                                .selectable(false),
                        );
                    }
                    ui.add_space(trailing_w);
                });
            } else {
                ui.add_space(CELL_H + row_range.start as f32 * CELL_H);
            }

            for row in row_range.clone() {
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [GRID_GUTTER_W, CELL_H],
                        egui::Label::new(format!("{}", row + 1)).selectable(false),
                    );
                    ui.add_space(leading_w);
                    for col in col_range.clone() {
                        let col_w = grid.col_widths.get(col).copied().unwrap_or(CELL_W);
                        if grid.editing == Some((row, col)) {
                            // Enter/Tab/Esc are handled by the hoisted
                            // block at the top of `render_grid` (so they
                            // work off-screen too); this branch only
                            // renders the editor.
                            let resp = ui.add_sized(
                                [col_w, CELL_H],
                                egui::TextEdit::singleline(&mut grid.draft)
                                    .id(egui::Id::new(("grid-cell-editor", row, col)))
                                    .desired_width(col_w),
                            );
                            if grid.edit_focus_requested {
                                resp.request_focus();
                                grid.edit_focus_requested = false;
                            }
                            if resp.has_focus() {
                                editor_focused = true;
                            }
                        } else {
                            let display = model.cell_display(row, col);
                            // Per-type alignment (numeric/date right,
                            // booleans centered, text left); the CSV
                            // header row (`bold_first_row`) always
                            // centers. The empty Button keeps the
                            // sized rect, frame/selection fill and
                            // click sense; the text itself is painted
                            // as a truncated galley positioned by its
                            // measured width (6px padding, mirroring
                            // the sampled-width padding), because
                            // Button centers its atoms.
                            // XLSX-only visual style (CSV always default):
                            // explicit alignment wins over the heuristic,
                            // fill paints the whole cell rect, wrap texts
                            // flow to a second row. Plain cells take the
                            // exact pre-existing path (Truncate, no fill).
                            let visual = model.cell_visual_style(row, col);
                            let align = resolve_cell_align(
                                bold_first_row && row == 0,
                                visual.align,
                                &display,
                            );
                            // Wrapped cells only ever show 2 rows: cap the
                            // layout input so a huge cell is not re-laid
                            // out in full every frame (display-only).
                            let display = if visual.wrap {
                                wrap_layout_text(&display).to_owned()
                            } else {
                                display
                            };
                            let text = model.cell_rich_text(row, col, display, bold_first_row);
                            let selected = grid.in_selection(row, col);
                            let resp = ui.add_sized(
                                [col_w, CELL_H],
                                egui::Button::new("")
                                    .min_size(egui::vec2(col_w, CELL_H))
                                    .selected(selected),
                            );
                            // Cell fill over the Button background, then a
                            // translucent selection tint over the fill, so
                            // the selection stays discernible on filled
                            // cells (plus a border after the text below).
                            if let Some(fill) = visual.fill {
                                ui.painter().rect_filled(
                                    resp.rect,
                                    egui::CornerRadius::same(0),
                                    fill,
                                );
                                if selected {
                                    ui.painter().rect_filled(
                                        resp.rect,
                                        egui::CornerRadius::same(0),
                                        egui::Color32::from_rgba_unmultiplied(80, 130, 210, 90),
                                    );
                                }
                            }
                            let mut galley = egui::WidgetText::from(text).into_galley(
                                ui,
                                Some(if visual.wrap {
                                    egui::TextWrapMode::Wrap
                                } else {
                                    egui::TextWrapMode::Truncate
                                }),
                                (col_w - 12.0).max(0.0),
                                egui::FontSelection::from(egui::TextStyle::Button),
                            );
                            if visual.wrap && galley.rows.len() > 2 {
                                // Up to 2 visible rows; the rest is clipped
                                // away by the cell-rect clip below anyway.
                                let galley_mut = std::sync::Arc::make_mut(&mut galley);
                                galley_mut.rows.truncate(2);
                                if let Some(last) = galley_mut.rows.last() {
                                    galley_mut.rect.max.y = last.rect().max.y;
                                }
                            }
                            let text_w = galley.size().x;
                            let x = match align {
                                CellAlign::Left => resp.rect.left() + 6.0,
                                CellAlign::Center => resp.rect.center().x - text_w / 2.0,
                                CellAlign::Right => resp.rect.right() - 6.0 - text_w,
                            };
                            let y = if visual.wrap {
                                // A wrapped block taller than the fixed row
                                // top-aligns (then clips) instead of
                                // centering its overflow over neighbours.
                                resp.rect.top() + ((CELL_H - galley.size().y) / 2.0).max(0.0)
                            } else {
                                resp.rect.center().y - galley.size().y / 2.0
                            };
                            // Fallback colour for galley sections whose
                            // RichText carries no explicit colour: a
                            // plain RichText becomes `Color32::PLACEHOLDER`
                            // (egui's neon-green sentinel) at layout, so
                            // passing PLACEHOLDER here would paint data
                            // cells green. Theme text colour instead
                            // (strong colour on the bold header row);
                            // explicit colours (light-fill dark text,
                            // strong cells) still win over the fallback.
                            let fallback_color = if bold_first_row && row == 0 {
                                ui.visuals().strong_text_color()
                            } else {
                                ui.visuals().text_color()
                            };
                            if visual.wrap {
                                ui.painter().with_clip_rect(resp.rect).galley(
                                    egui::pos2(x, y),
                                    galley,
                                    fallback_color,
                                );
                            } else {
                                ui.painter()
                                    .galley(egui::pos2(x, y), galley, fallback_color);
                            }
                            if visual.fill.is_some() && selected {
                                ui.painter().rect_stroke(
                                    resp.rect,
                                    egui::CornerRadius::same(0),
                                    egui::Stroke::new(
                                        1.5_f32,
                                        egui::Color32::from_rgb(70, 120, 200),
                                    ),
                                    egui::StrokeKind::Inside,
                                );
                            }
                            if resp.double_clicked() {
                                let display = model.cell_edit_text(row, col);
                                start_grid_edit(grid, row, col, display);
                            } else if resp.clicked() {
                                let shift = ui.input(|input| input.modifiers.shift);
                                if shift {
                                    // Extend the range from the anchor
                                    // (last plain-clicked cell; fall back
                                    // to the previous selection).
                                    if grid.anchor.is_none() {
                                        grid.anchor = grid.selected;
                                    }
                                    grid.selected = Some((row, col));
                                    grid.range_active = true;
                                } else {
                                    grid.select_single(row, col);
                                }
                            }
                        }
                    }
                    ui.add_space(trailing_w);
                });
            }
            ui.add_space(total_h - (CELL_H + row_range.end as f32 * CELL_H));
            editor_focused
        });
    output.inner
}

fn text_dirty(buffer: &str, original: &str) -> bool {
    buffer != original
}

/// Make `path` absolute (`std::path::absolute`: joins the current dir
/// for relative paths and lexically normalizes `.`/`..` best-effort).
/// Runner steps execute with cwd = the file's parent directory and
/// receive the file path verbatim, so a relative path would
/// double-descend; both `plan_for` and `start` get this absolute form.
fn absolutize(path: &Path) -> PathBuf {
    match std::path::absolute(path) {
        Ok(absolute) => absolute,
        Err(_) => {
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                match std::env::current_dir() {
                    Ok(cwd) => cwd.join(path),
                    Err(_) => path.to_path_buf(),
                }
            }
        }
    }
}

/// Append one output line, dropping the oldest lines past
/// [`RUN_OUTPUT_MAX_LINES`] so a chatty program cannot grow the
/// panel's stored lines without bound.
fn push_output_line(lines: &mut Vec<RunOutputLine>, line: RunOutputLine) {
    lines.push(line);
    if lines.len() > RUN_OUTPUT_MAX_LINES {
        let excess = lines.len() - RUN_OUTPUT_MAX_LINES;
        lines.drain(..excess);
    }
}

/// Stop the run behind `run` (if any) and drop the whole state.
/// Dropping a `RunHandle` alone does NOT kill the child process.
fn stop_run_ui(run: &mut Option<RunUiState>) {
    if let Some(state) = run.take() {
        if let Some(handle) = state.handle.as_ref() {
            handle.stop();
        }
    }
}

/// Stop the shell behind `shell` (if any) and drop the whole
/// session (see [`stop_run_ui`]).
fn stop_shell_ui(shell: &mut Option<ShellUiState>) {
    if let Some(state) = shell.take() {
        if let Some(handle) = state.run.handle.as_ref() {
            handle.stop();
        }
    }
}

/// Remove ANSI escape sequences from `s` for display: CSI
/// (`ESC [ …` final byte `@`–`~`), OSC (`ESC ] …` terminated by
/// BEL or ST `ESC \`), and single-char escapes (`ESC` + one byte
/// in `@`–`_`); an incomplete trailing escape is dropped. Other
/// text (including unicode) passes through untouched. Applied at
/// render time only — stored lines keep their raw text.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            None => break, // trailing lone ESC: dropped
            Some('[') => {
                chars.next();
                for e in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&e) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                let mut prev_esc = false;
                for e in chars.by_ref() {
                    if e == '\u{7}' || (prev_esc && e == '\\') {
                        break;
                    }
                    prev_esc = e == '\u{1b}';
                }
            }
            Some(&n) if ('\u{40}'..='\u{5f}').contains(&n) => {
                chars.next();
            }
            Some(_) => {
                // ESC before a non-escape byte: drop only the ESC.
            }
        }
    }
    out
}

/// Source extensions a `path:line` reference may point at (see
/// [`parse_location_ref`]).
const SOURCE_EXTENSIONS: &[&str] = &[
    "rs", "c", "cc", "cpp", "h", "hpp", "py", "js", "ts", "go", "java", "sh", "rb", "pl", "php",
    "lua",
];

/// Resolve `path` against `cwd` (when relative) and normalize away
/// `.` components, without touching the filesystem.
fn resolve_source_path(path: &str, cwd: &Path) -> PathBuf {
    let raw = Path::new(path);
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        cwd.join(raw)
    };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        use std::path::Component;
        match comp {
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// Parse a clickable `path:line` reference out of one output line.
/// Supports gcc/rustc style `path:line[:col]` anywhere in the line
/// (the path is the whitespace-delimited token before the first
/// `:<digits>` whose extension is a known source extension or
/// which contains `/`, trimmed of leading `-->`/quotes) and
/// Python's `File "<path>", line <N>`. Relative paths resolve
/// against `cwd`. Returns `(absolute-ish path, 1-based line)` only
/// when the resolved path exists, so ordinary program output
/// (`time 12:30`, prose) never becomes a false link.
fn parse_location_ref(line: &str, cwd: &Path) -> Option<(PathBuf, usize)> {
    // Python traceback style: File "<path>", line <N>
    if let Some(start) = line.find("File \"") {
        let rest = &line[start + "File \"".len()..];
        if let Some(end) = rest.find('"') {
            let path_part = &rest[..end];
            let after = &rest[end + 1..];
            if let Some(line_at) = after.find(", line ") {
                let digits: String = after[line_at + ", line ".len()..]
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(n) = digits.parse::<usize>() {
                    if n > 0 {
                        let resolved = resolve_source_path(path_part, cwd);
                        if resolved.exists() {
                            return Some((resolved, n));
                        }
                        return None;
                    }
                }
            }
        }
    }
    // gcc/rustc style: scan each `:<digits>` left to right.
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b':' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if let Ok(n) = line[i + 1..j].parse::<usize>() {
                if n > 0 {
                    let prefix = &line[..i];
                    let token = prefix.split_whitespace().last().unwrap_or("");
                    let token = token.trim_start_matches(['-', '>', '"', '\'', '(']);
                    let token = token.trim_end_matches(['"', '\'', ')', ',']);
                    let ext_ok = Path::new(token)
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| {
                            SOURCE_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str())
                        });
                    if ext_ok || token.contains('/') {
                        let resolved = resolve_source_path(token, cwd);
                        if resolved.exists() {
                            return Some((resolved, n));
                        }
                    }
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    None
}

/// Byte offset of the start of 1-based `line` in `text` (one past
/// the previous `\n`), clamped to `text.len()` — the position is a
/// char boundary by construction.
fn line_byte_offset(text: &str, line: usize) -> usize {
    if line <= 1 {
        return 0;
    }
    let mut seen = 0usize;
    for (idx, ch) in text.char_indices() {
        if ch == '\n' {
            seen += 1;
            if seen == line - 1 {
                return (idx + ch.len_utf8()).min(text.len());
            }
        }
    }
    text.len()
}

/// Char offset (egui `CCursor` units are chars, not bytes) of the
/// start of 1-based `line` in `text`.
fn line_char_offset(text: &str, line: usize) -> usize {
    let byte = line_byte_offset(text, line);
    text[..byte].chars().count()
}

/// Place the Text reader editor's cursor at byte range
/// `[start_byte, end_byte)` of `buffer` (clamped to char
/// boundaries) and focus the editor. The editor is drawn with the
/// stable [`READER_EDITOR_ID`], so storing the state now (after
/// this frame's editor was drawn) takes effect next frame; storing
/// before the editor is drawn takes effect the same frame. Shared
/// by clickable compile-error placement ([`place_editor_cursor`])
/// and Find & Replace navigation. Focusing matters: egui only
/// paints the selection and scrolls the enclosing ScrollArea to
/// the cursor while the editor has focus.
fn set_editor_cursor(ctx: &egui::Context, buffer: &str, start_byte: usize, end_byte: usize) {
    set_text_edit_cursor_range(
        ctx,
        egui::Id::new(READER_EDITOR_ID),
        buffer,
        start_byte,
        end_byte,
    );
}

/// Select all of `buffer` in the TextEdit drawn with the stable
/// `id` (the path field; see [`PATH_EDITOR_ID`]): the whole-buffer
/// cursor range, focusing the field. Shared core of
/// [`set_editor_cursor`] so both editors use one state-storing path.
fn select_all_text_edit(ctx: &egui::Context, id: egui::Id, buffer: &str) {
    set_text_edit_cursor_range(ctx, id, buffer, 0, buffer.len());
}

/// Place the cursor of the TextEdit drawn with the stable `id` at
/// byte range `[start_byte, end_byte)` of `buffer` (clamped to char
/// boundaries) and focus it. Storing the state before the editor is
/// drawn takes effect the same frame; after it, the next frame
/// (see [`set_editor_cursor`]).
fn set_text_edit_cursor_range(
    ctx: &egui::Context,
    id: egui::Id,
    buffer: &str,
    start_byte: usize,
    end_byte: usize,
) {
    use egui::text::{CCursor, CCursorRange};
    fn byte_to_char(text: &str, byte: usize) -> usize {
        let byte = byte.min(text.len());
        let byte = if text.is_char_boundary(byte) {
            byte
        } else {
            (0..=byte)
                .rev()
                .find(|&b| text.is_char_boundary(b))
                .unwrap_or(0)
        };
        text[..byte].chars().count()
    }
    let start = byte_to_char(buffer, start_byte);
    let end = byte_to_char(buffer, end_byte.max(start_byte));
    let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
    state.cursor.set_char_range(Some(CCursorRange::two(
        CCursor::new(start),
        CCursor::new(end),
    )));
    egui::TextEdit::store_state(ctx, id, state);
    ctx.memory_mut(|m| m.request_focus(id));
}

/// Place the Text reader editor's cursor at the start of 1-based
/// `line` of `buffer` and focus the editor (clickable
/// compile-error placement; see [`set_editor_cursor`]).
fn place_editor_cursor(ctx: &egui::Context, buffer: &str, line: usize) {
    let byte = line_byte_offset(buffer, line);
    set_editor_cursor(ctx, buffer, byte, byte);
}

/// Byte offsets of all non-overlapping matches of `query` in
/// `text`, left to right (after a match, the search advances past
/// it). Empty query yields no matches.
///
/// Case-insensitive matching is ASCII-only: both sides are folded
/// byte-wise with `to_ascii_lowercase`, which preserves byte
/// offsets 1:1, while non-ASCII bytes pass through unchanged and
/// compare equal only when identical. Unicode case folding is
/// intentionally not attempted (its length-changing mappings, e.g.
/// 'İ', would break the byte-offset guarantee). Offsets are
/// guaranteed char boundaries in `text`: a match's first byte is
/// either ASCII or a UTF-8 lead byte of `query`, neither of which
/// can occur inside a multibyte sequence of `text` (continuation
/// bytes are ≥ 0x80 and never equal an ASCII byte or a lead byte);
/// the case-sensitive path is plain `str` search. A boundary
/// check is kept as a safety net regardless.
fn find_all_matches(text: &str, query: &str, case_sensitive: bool) -> Vec<usize> {
    if query.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    if case_sensitive {
        let mut from = 0usize;
        while from < text.len() {
            match text[from..].find(query) {
                Some(rel) => {
                    let start = from + rel;
                    matches.push(start);
                    from = start + query.len();
                }
                None => break,
            }
        }
    } else {
        let haystack: Vec<u8> = text.bytes().map(|b| b.to_ascii_lowercase()).collect();
        let needle: Vec<u8> = query.bytes().map(|b| b.to_ascii_lowercase()).collect();
        let mut from = 0usize;
        while from + needle.len() <= haystack.len() {
            match find_subslice(&haystack[from..], &needle) {
                Some(rel) => {
                    let start = from + rel;
                    if text.is_char_boundary(start) {
                        matches.push(start);
                        from = start + needle.len();
                    } else {
                        from = start + 1;
                    }
                }
                None => break,
            }
        }
    }
    matches
}

/// First raw byte offset of `needle` in `haystack` (memmem-style
/// scan; the inputs here are ≤2 MiB and only queried while the
/// find bar is open).
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Single-pass replacement of every match (byte offsets into the
/// original `text`, from [`find_all_matches`]) with `replacement`.
/// The replacement is never rescanned, so replacement text
/// containing the query does not re-trigger. Matches that are out
/// of bounds, overlapping, or off a char boundary (only possible
/// for hand-built match lists) are skipped.
fn replace_all_matches(
    text: &str,
    matches: &[usize],
    query_len: usize,
    replacement: &str,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    for &start in matches {
        let Some(end) = start.checked_add(query_len) else {
            continue;
        };
        if start < last
            || end > text.len()
            || !text.is_char_boundary(start)
            || !text.is_char_boundary(end)
        {
            continue;
        }
        out.push_str(&text[last..start]);
        out.push_str(replacement);
        last = end;
    }
    out.push_str(&text[last..]);
    out
}

/// Next match index with wrap-around; `None` when there are no
/// matches. `None` current starts at the first match.
fn find_next_index(current: Option<usize>, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match current {
        Some(idx) => (idx + 1) % len,
        None => 0,
    })
}

/// Previous match index with wrap-around; `None` when there are
/// no matches. `None` current starts at the last match.
fn find_prev_index(current: Option<usize>, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match current {
        Some(idx) => (idx + len - 1) % len,
        None => len - 1,
    })
}

/// Clamp a current-match index into `0..len` after the buffer or
/// query changed (`None` when there are no matches).
fn clamp_find_current(current: Option<usize>, len: usize) -> Option<usize> {
    if len == 0 {
        None
    } else {
        Some(current.unwrap_or(0).min(len - 1))
    }
}

/// Index of the first match at or after byte offset `pos`
/// (used to advance past a just-replaced range). No wrap-around:
/// `None` when every match starts before `pos`.
fn find_index_at_or_after(matches: &[usize], pos: usize) -> Option<usize> {
    matches.iter().position(|&start| start >= pos)
}

/// PTY size for a panel of `width`×`height` px with monospace
/// cells of `char_w`×`line_h` px, clamped to at least 10×5 (and
/// sane maxima). Pure; non-positive cell sizes fall back to
/// 8×16 px so the result is always usable.
fn pty_size_for_area(width: f32, height: f32, char_w: f32, line_h: f32) -> (u16, u16) {
    let cw = if char_w > 0.0 { char_w } else { 8.0 };
    let lh = if line_h > 0.0 { line_h } else { 16.0 };
    let cols = (width / cw).floor();
    let rows = (height / lh).floor();
    let cols = cols.clamp(10.0, 500.0) as u16;
    let rows = rows.clamp(5.0, 200.0) as u16;
    (cols, rows)
}

/// The PTY size to store after a resize attempt: `desired` only
/// when the resize succeeded, otherwise the previously stored
/// size — so a failed resize (no PTY master yet, e.g. compile
/// steps still running, or the shell's first frame) is retried
/// on the next frame instead of being recorded as sent. Pure.
fn pty_size_after_resize(stored: (u16, u16), desired: (u16, u16), resize_ok: bool) -> (u16, u16) {
    if resize_ok {
        desired
    } else {
        stored
    }
}

/// Measure the current monospace cell: (char width, line height)
/// in px. Char width is measured from a 10-`M` layout job (falls
/// back to 0.6× font size when the job has no width); line height
/// is the monospace text-style height.
fn mono_char_size(ui: &egui::Ui) -> (f32, f32) {
    let font_id = ui
        .style()
        .text_styles
        .get(&egui::TextStyle::Monospace)
        .cloned()
        .unwrap_or_else(|| egui::FontId::monospace(14.0));
    let font_size = font_id.size;
    let mut job = egui::text::LayoutJob::default();
    job.append(
        "MMMMMMMMMM",
        0.0,
        egui::TextFormat {
            font_id: font_id.clone(),
            ..Default::default()
        },
    );
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    let measured = galley.rect.width() / 10.0;
    let char_w = if measured > 0.0 {
        measured
    } else {
        font_size * 0.6
    };
    (char_w, ui.text_style_height(&egui::TextStyle::Monospace))
}

/// Status label text for a `Finished(code)` event.
fn finished_status_text(code: Option<i32>) -> String {
    match code {
        Some(0) => "Finished".to_string(),
        Some(n) => format!("Exited with code {n}"),
        None => "Stopped".to_string(),
    }
}

/// Status label text for a `Failed(msg)` event.
fn failed_status_text(msg: &str) -> String {
    format!("Failed: {msg}")
}

/// Display text for a `runner::start` error: relaxed-Indonesian
/// headline plus the raw detail, matching the save-error pattern.
fn format_run_start_error(err: &str) -> String {
    format!("File-nya gagal dijalankan, ya.\nDetail: {err}")
}

/// Synthetic failed run state for a `runner::start` error, so the
/// message renders in the output panel as red (stderr) lines.
fn failed_run_ui(message: &str) -> RunUiState {
    let mut lines: Vec<RunOutputLine> = message
        .lines()
        .map(|line| (RunLineKind::Stderr, line.to_string()))
        .collect();
    if lines.is_empty() {
        lines.push((RunLineKind::Stderr, message.to_string()));
    }
    RunUiState {
        handle: None,
        lines,
        running: false,
        status: Some("Failed".to_string()),
        failed: true,
        output_changed: true,
        input_draft: String::new(),
        stdin_closed: true,
        run_used_pty: false,
        run_cwd: PathBuf::from("."),
        pty_size: (120, 32),
    }
}

/// Lowercase ASCII byte for a letter key (`A`→`a` … `Z`→`z`);
/// `None` for every non-letter key.
fn letter_key_byte(key: egui::Key) -> Option<u8> {
    Some(match key {
        egui::Key::A => b'a',
        egui::Key::B => b'b',
        egui::Key::C => b'c',
        egui::Key::D => b'd',
        egui::Key::E => b'e',
        egui::Key::F => b'f',
        egui::Key::G => b'g',
        egui::Key::H => b'h',
        egui::Key::I => b'i',
        egui::Key::J => b'j',
        egui::Key::K => b'k',
        egui::Key::L => b'l',
        egui::Key::M => b'm',
        egui::Key::N => b'n',
        egui::Key::O => b'o',
        egui::Key::P => b'p',
        egui::Key::Q => b'q',
        egui::Key::R => b'r',
        egui::Key::S => b's',
        egui::Key::T => b't',
        egui::Key::U => b'u',
        egui::Key::V => b'v',
        egui::Key::W => b'w',
        egui::Key::X => b'x',
        egui::Key::Y => b'y',
        egui::Key::Z => b'z',
        _ => return None,
    })
}

/// Map a key press to the raw bytes a terminal would send (U-G3
/// capture mode). Pure; unit-tested.
///
/// Covers ONLY non-text keys and modifier combos — plain
/// letters/digits/punctuation return `None` because those arrive
/// as `Event::Text` (forwarded verbatim by the caller), and
/// returning bytes here too would double-send. Ctrl chords are
/// recognized via `modifiers.ctrl && !modifiers.alt` (`cmd` is
/// ignored: Windows/Linux Ctrl is the terminal chord there);
/// Alt+letter forwards ESC + the lowercase letter byte (meta).
/// Accepted ambiguities, identical to a real terminal encoding:
/// Ctrl+I is the Tab byte, Ctrl+M is the Enter byte. Escape maps
/// to the ESC byte itself — it does NOT exit capture (exit is an
/// outside press, the header chip, or the target ending).
fn key_to_bytes(key: egui::Key, modifiers: &egui::Modifiers) -> Option<Vec<u8>> {
    if modifiers.ctrl && !modifiers.alt {
        if let Some(letter) = letter_key_byte(key) {
            return Some(vec![letter - b'a' + 1]);
        }
        if key == egui::Key::Space {
            return Some(vec![0x00]);
        }
    }
    if modifiers.alt && !modifiers.ctrl {
        if let Some(letter) = letter_key_byte(key) {
            return Some(vec![0x1b, letter]);
        }
    }
    Some(match key {
        egui::Key::Enter => b"\r".to_vec(),
        egui::Key::Backspace => vec![0x7f],
        egui::Key::Tab => {
            if modifiers.shift {
                b"\x1b[Z".to_vec()
            } else {
                b"\t".to_vec()
            }
        }
        egui::Key::Escape => vec![0x1b],
        egui::Key::ArrowUp => b"\x1b[A".to_vec(),
        egui::Key::ArrowDown => b"\x1b[B".to_vec(),
        egui::Key::ArrowRight => b"\x1b[C".to_vec(),
        egui::Key::ArrowLeft => b"\x1b[D".to_vec(),
        egui::Key::Home => b"\x1b[H".to_vec(),
        egui::Key::End => b"\x1b[F".to_vec(),
        egui::Key::PageUp => b"\x1b[5~".to_vec(),
        egui::Key::PageDown => b"\x1b[6~".to_vec(),
        egui::Key::Delete => b"\x1b[3~".to_vec(),
        egui::Key::Insert => b"\x1b[2~".to_vec(),
        egui::Key::F1 => b"\x1bOP".to_vec(),
        egui::Key::F2 => b"\x1bOQ".to_vec(),
        egui::Key::F3 => b"\x1bOR".to_vec(),
        egui::Key::F4 => b"\x1bOS".to_vec(),
        egui::Key::F5 => b"\x1b[15~".to_vec(),
        egui::Key::F6 => b"\x1b[17~".to_vec(),
        egui::Key::F7 => b"\x1b[18~".to_vec(),
        egui::Key::F8 => b"\x1b[19~".to_vec(),
        egui::Key::F9 => b"\x1b[20~".to_vec(),
        egui::Key::F10 => b"\x1b[21~".to_vec(),
        egui::Key::F11 => b"\x1b[23~".to_vec(),
        egui::Key::F12 => b"\x1b[24~".to_vec(),
        _ => return None,
    })
}

/// Whether stdin may be written to right now: the program is still
/// running and its stdin has not been closed (EOF). Shared guard
/// for the input row's enabled state, the Enter/Kirim submit, the
/// EOF button, and the keyboard-focus suppression.
fn stdin_submit_allowed(running: bool, stdin_closed: bool) -> bool {
    running && !stdin_closed
}

/// Submit the current stdin draft (Enter key or Kirim button).
/// On success the draft is cleared and a blue-gray `> …` echo
/// line is appended (distinct from program stdout). On write
/// error the draft is KEPT and a dim-red `[stdin] …` line is
/// appended: an early Enter can still Err "program is not
/// running" while the program is in fact starting (the core now
/// stores its stdin slot before announcing `StepStarted`, but UI
/// state can lag a frame), so the user can simply press Enter
/// again. Returns whether the draft was
/// sent. No-op (no line, draft kept) when not allowed.
fn submit_stdin_draft(state: &mut RunUiState) -> bool {
    submit_stdin_draft_echo(state, ">")
}

/// [`submit_stdin_draft`] with a custom echo prefix: the run panel
/// echoes `> …`, the shell panel echoes `[in] …`.
fn submit_stdin_draft_echo(state: &mut RunUiState, echo_prefix: &str) -> bool {
    if !stdin_submit_allowed(state.running, state.stdin_closed) {
        return false;
    }
    let result = match state.handle.as_ref() {
        Some(handle) => handle.write_stdin(&state.input_draft),
        None => Err("program is not running".to_string()),
    };
    match result {
        Ok(()) => {
            let draft = std::mem::take(&mut state.input_draft);
            push_output_line(
                &mut state.lines,
                (RunLineKind::InputEcho, format!("{echo_prefix} {draft}")),
            );
            state.output_changed = true;
            true
        }
        Err(err) => {
            push_output_line(
                &mut state.lines,
                (RunLineKind::InputError, format!("[stdin] {err}")),
            );
            state.output_changed = true;
            false
        }
    }
}

/// Close the running program's stdin (EOF button): the child sees
/// EOF and the input row stays disabled for the rest of the run.
/// No-op when not allowed (not running / already closed).
fn close_run_stdin(state: &mut RunUiState) {
    if !stdin_submit_allowed(state.running, state.stdin_closed) {
        return;
    }
    if let Some(handle) = state.handle.as_ref() {
        handle.close_stdin();
    }
    state.stdin_closed = true;
    push_output_line(
        &mut state.lines,
        (RunLineKind::Marker, "[stdin] EOF".to_string()),
    );
    state.output_changed = true;
}

/// Drain pending runner events into `state` (called once per frame
/// while the Reader is drawn) and keep repainting while running so
/// output streams live without further input.
fn poll_run_ui(state: &mut RunUiState, ctx: &egui::Context) {
    let mut events: Vec<RunEvent> = Vec::new();
    let mut disconnected = false;
    if let Some(handle) = state.handle.as_ref() {
        loop {
            match handle.rx.try_recv() {
                Ok(event) => events.push(event),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
    }
    for event in events {
        match event {
            RunEvent::StepStarted(label) => {
                push_output_line(
                    &mut state.lines,
                    (RunLineKind::Marker, format!("[{label}]")),
                );
                state.output_changed = true;
            }
            RunEvent::Line(stream, text) => {
                push_output_line(&mut state.lines, (RunLineKind::from(stream), text));
                state.output_changed = true;
            }
            RunEvent::Finished(code) => {
                state.running = false;
                state.stdin_closed = true;
                state.failed = false;
                state.status = Some(finished_status_text(code));
            }
            RunEvent::Failed(msg) => {
                state.running = false;
                state.stdin_closed = true;
                state.failed = true;
                state.status = Some(failed_status_text(&msg));
            }
        }
    }
    if disconnected && state.running {
        // The runner thread is gone without a terminal event (should
        // not happen — the core always sends one); don't spin forever.
        state.running = false;
        state.stdin_closed = true;
        state.status = Some(finished_status_text(None));
    }
    if state.running {
        // Throttled like the search/PDF pollers: a chatty program
        // must not peg a core repainting every frame. Terminal
        // events repaint immediately via the normal frame flow.
        ctx.request_repaint_after(SEARCH_REPAINT_INTERVAL);
    }
}

/// Open-time classification (spec decision 16): `classify` keeps
/// claimed extensions IO-free for per-frame grid use, so a zip-magic
/// file misnamed `.txt` classifies as Text there. At open time (once
/// per click, file IO acceptable) the full `archive_kind` magic sniff
/// promotes such a file to Archive. Grid icons still show Text for
/// misnamed zips until clicked — accepted.
///
/// Only Text/Unsupported promote: DOCX/XLSX are zip-based by design,
/// and Pdf/Image/Csv/Mermaid keep their claimed classification (a
/// misnamed zip under those extensions surfaces as that reader's load
/// error, per decision 16's claimed-extension rule).
fn reader_kind_for_open(path: &Path) -> ReaderKind {
    let kind = classify(path);
    if matches!(kind, ReaderKind::Text | ReaderKind::Unsupported)
        && crate::archive::archive_kind(path) == Some(crate::archive::ArchiveKind::Zip)
    {
        ReaderKind::Archive
    } else {
        kind
    }
}

/// DOCX load on the UI thread, panic-guarded like the XLSX reader
/// (`xlsx.rs` `load_workbook`): a panicking parse becomes an ordinary
/// `Err` (wrapped by `wrap_reader_error` at the call site) instead of
/// crashing the app. Effective because Cargo.toml sets no
/// `panic = "abort"` profile override (default unwind).
fn load_docx_guarded(path: &Path) -> Result<DocxDocument, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| load_docx(path))) {
        Ok(result) => result,
        Err(_) => Err(format!(
            "failed to read docx {}: internal error while parsing",
            path.display()
        )),
    }
}

/// DOCX save counterpart of [`load_docx_guarded`]: callers surface
/// the `Err` via the existing `save_error` path and leave the dirty
/// flag/`original` snapshot untouched, so an edit is never marked
/// saved after a panicking write.
fn save_docx_guarded(path: &Path, paragraphs: &[DocxParagraph]) -> Result<(), String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| save_docx(path, paragraphs))) {
        Ok(result) => result,
        Err(_) => Err(format!(
            "failed to save docx {}: internal error while parsing",
            path.display()
        )),
    }
}

/// Builds one Reader state for `path` (no session bookkeeping;
/// `open_reader` pushes/activates it). Failure becomes an `Error`
/// state shown inside the Reader window.
fn build_reader_state(ctx: &egui::Context, path: PathBuf) -> ReaderState {
    match reader_kind_for_open(&path) {
        ReaderKind::Text => match load_text(&path) {
            Ok(preview) => {
                let text = preview.text.clone();
                let line_ranges = compute_line_ranges(&preview.text);
                // Plan once, from the absolutized path: runner steps
                // run with cwd = the file's directory, so a relative
                // file arg would double-descend into it.
                let run_plan = crate::runner::plan_for(&absolutize(&path));
                let is_markdown = is_markdown_path(&path);
                ReaderState::Text {
                    path,
                    preview,
                    buffer: text.clone(),
                    original: text,
                    editing: false,
                    save_error: None,
                    confirm_close: false,
                    highlight_cache: Arc::new(Mutex::new(None)),
                    line_ranges,
                    run_plan,
                    is_markdown,
                    preview_md: false,
                    md_cache_hash: None,
                    md_blocks: Vec::new(),
                    md_code_jobs: HashMap::new(),
                    md_code_job_order: VecDeque::new(),
                    find_bar_open: false,
                    find_query: String::new(),
                    replace_text: String::new(),
                    find_case: false,
                    find_current: None,
                    find_focus_pending: false,
                    text_view_cache: None,
                }
            }
            Err(err) => ReaderState::Error {
                message: wrap_reader_error(ReaderKind::Text, &err),
                path,
            },
        },
        ReaderKind::Image => {
            // Async decode+downscale on a worker thread; the UI
            // shows "Loading image…" until the result lands (and
            // then switches to the existing Error state on failure).
            // `std::thread::spawn` only panics on OS thread failure,
            // accepted here as elsewhere in the codebase.
            let (tx, rx) = mpsc::channel();
            spawn_image_load(&path, tx);
            ReaderState::Image {
                path,
                texture: None,
                size: egui::Vec2::ZERO,
                zoom: 1.0,
                rx: Some(rx),
            }
        }
        ReaderKind::Pdf => match pdf_page_count(&path) {
            Ok(0) => ReaderState::Error {
                message: "PDF-nya nggak punya halaman, ya.".to_string(),
                path,
            },
            Ok(pages) => {
                // Page 1 is marked wanted; the poll arm in
                // `show_reader` enqueues it on the app-level worker
                // on the first frame (sessions hold no sender).
                let mut pending = HashSet::new();
                pending.insert(1);
                ReaderState::Pdf {
                    path,
                    page: 1,
                    pages,
                    displayed_page: None,
                    cache: HashMap::new(),
                    cache_order: VecDeque::new(),
                    pending,
                    failed_page: None,
                    page_jump_draft: "1".to_string(),
                }
            }
            Err(err) => ReaderState::Error {
                message: wrap_reader_error(ReaderKind::Pdf, &err),
                path,
            },
        },
        ReaderKind::Docx => match load_docx_guarded(&path) {
            Ok(doc) => ReaderState::Docx {
                original: doc.paragraphs.clone(),
                path,
                paragraphs: doc.paragraphs,
                editing: false,
                save_error: None,
                confirm_close: false,
                selected_para: None,
                font_draft: String::new(),
                font_size_draft: String::new(),
                font_drafts_for: None,
                font_name_focused: false,
                font_size_focused: false,
                version: 0,
                view_jobs_cache: None,
            },
            Err(err) => ReaderState::Error {
                message: wrap_reader_error(ReaderKind::Docx, &err),
                path,
            },
        },
        ReaderKind::Csv => match load_csv(&path) {
            Ok(doc) => {
                let char_w = measure_char_w_ctx(ctx);
                let col_widths = sampled_csv_widths(&doc, char_w);
                let col_count = compute_col_count(&doc.rows);
                ReaderState::Csv {
                    path,
                    doc,
                    dirty: false,
                    save_error: None,
                    confirm_close: false,
                    grid: GridState {
                        col_widths,
                        char_w,
                        col_count,
                        ..Default::default()
                    },
                }
            }
            Err(err) => ReaderState::Error {
                message: wrap_reader_error(ReaderKind::Csv, &err),
                path,
            },
        },
        ReaderKind::Xlsx => match load_xlsx(&path) {
            Ok(doc) => {
                let char_w = measure_char_w_ctx(ctx);
                let col_widths = match doc.sheets.first() {
                    Some(sheet) => sampled_xlsx_widths(sheet, char_w),
                    None => Vec::new(),
                };
                let col_count = match doc.sheets.first() {
                    Some(sheet) => compute_col_count(&sheet.rows),
                    None => 0,
                };
                ReaderState::Xlsx {
                    path,
                    doc,
                    dirty: false,
                    active_sheet: 0,
                    save_error: None,
                    confirm_close: false,
                    grid: GridState {
                        col_widths,
                        char_w,
                        col_count,
                        ..Default::default()
                    },
                    renaming_sheet: None,
                    rename_draft: String::new(),
                    formula_bar_draft: String::new(),
                    formula_bar_for: None,
                    formula_bar_focused: false,
                    name_box_draft: String::new(),
                    xlsx_font_draft: String::new(),
                    xlsx_font_size_draft: String::new(),
                    xlsx_font_name_focused: false,
                    xlsx_font_size_focused: false,
                }
            }
            Err(err) => ReaderState::Error {
                message: wrap_reader_error(ReaderKind::Xlsx, &err),
                path,
            },
        },
        ReaderKind::Mermaid => match load_text(&path) {
            Ok(preview) => {
                let truncated = preview.truncated;
                let source = preview.text;
                let diagram = if truncated {
                    crate::mermaid::Diagram::Unsupported {
                        kind: "large-file".to_string(),
                    }
                } else {
                    crate::mermaid::parse_mermaid(&source)
                };
                ReaderState::Mermaid {
                    path,
                    draft: source.clone(),
                    source,
                    diagram,
                    show_source: false,
                    truncated,
                    editing: false,
                    save_error: None,
                    confirm_close: false,
                }
            }
            Err(err) => ReaderState::Error {
                message: wrap_reader_error(ReaderKind::Text, &err),
                path,
            },
        },
        ReaderKind::Archive => match crate::archive::list_archive(&path) {
            Ok(entries) => ReaderState::Archive {
                path,
                entries,
                selected: None,
                save_error: None,
            },
            Err(err) => ReaderState::Error {
                message: wrap_reader_error(ReaderKind::Archive, &err),
                path,
            },
        },
        ReaderKind::Unsupported => ReaderState::Error {
            message: wrap_reader_error(ReaderKind::Unsupported, ""),
            path,
        },
    }
}

/// The path an open Reader state refers to (every variant carries
/// one, including `Error`).
fn reader_path(state: &ReaderState) -> &Path {
    match state {
        ReaderState::Text { path, .. }
        | ReaderState::Image { path, .. }
        | ReaderState::Pdf { path, .. }
        | ReaderState::Docx { path, .. }
        | ReaderState::Csv { path, .. }
        | ReaderState::Xlsx { path, .. }
        | ReaderState::Mermaid { path, .. }
        | ReaderState::Archive { path, .. }
        | ReaderState::Error { path, .. } => path,
    }
}

/// Retarget an open Reader state from `old` to `new` after a
/// successful main-window rename, returning whether it matched.
/// Without this, saving the open (edited) reader would recreate
/// the OLD path while the renamed file keeps pre-edit content.
/// A Text state's cached `RunPlan` IS recomputed here: a rename
/// across directories changes the cwd a run would use, and an
/// extension change (`.rs` -> `.txt`) changes the runner entirely
/// (`plan_for` is cheap PATH/disk-stat work, rename events only).
/// The markdown flag is recomputed with it for the same reason.
fn retarget_reader_path(state: &mut ReaderState, old: &Path, new: &Path) -> bool {
    match state {
        ReaderState::Text {
            path,
            run_plan,
            is_markdown,
            ..
        } => {
            if path == old {
                *path = new.to_path_buf();
                *run_plan = crate::runner::plan_for(&absolutize(new));
                *is_markdown = is_markdown_path(new);
                true
            } else {
                false
            }
        }
        ReaderState::Image { path, .. }
        | ReaderState::Pdf { path, .. }
        | ReaderState::Docx { path, .. }
        | ReaderState::Csv { path, .. }
        | ReaderState::Xlsx { path, .. }
        | ReaderState::Mermaid { path, .. }
        | ReaderState::Archive { path, .. }
        | ReaderState::Error { path, .. } => {
            if path == old {
                *path = new.to_path_buf();
                true
            } else {
                false
            }
        }
    }
}

/// Retarget every matching session (active or background) after a
/// rename; returns whether any session matched.
fn retarget_sessions(sessions: &mut [ReaderState], old: &Path, new: &Path) -> bool {
    let mut matched = false;
    for session in sessions.iter_mut() {
        if retarget_reader_path(session, old, new) {
            matched = true;
        }
    }
    matched
}

/// `true` when any session in the slice is dirty (see
/// [`reader_is_dirty`]).
fn sessions_any_dirty(sessions: &[ReaderState]) -> bool {
    sessions.iter().any(reader_is_dirty)
}

/// Index of the session whose absolutized path equals `abs_path`
/// (which the caller has already absolutized), if any. Session
/// paths are absolutized both sides so a relative stored path
/// still dedupes against an absolute request.
fn session_index_by_path(sessions: &[ReaderState], abs_path: &Path) -> Option<usize> {
    sessions
        .iter()
        .position(|s| absolutize(reader_path(s)) == abs_path)
}

/// Tab chip label: file basename, falling back to the full path.
fn tab_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path.display().to_string())
}

/// Active index after closing the session at `closed_idx` from a
/// list that now has `len_after` sessions: the previous tab if one
/// exists, else the next tab (now at index 0), else `None`.
fn neighbor_after_close(closed_idx: usize, len_after: usize) -> Option<usize> {
    if len_after == 0 {
        None
    } else if closed_idx == 0 {
        Some(0)
    } else {
        Some((closed_idx - 1).min(len_after - 1))
    }
}

/// `true` when closing the main window must be blocked behind the
/// dirty confirmation: any open session is dirty (see
/// [`reader_is_dirty`]). Opening another file never blocks any
/// more (tabs keep dirty sessions open), so there is no separate
/// open-confirm predicate.
fn reader_blocks_app_close(sessions: &[ReaderState]) -> bool {
    sessions_any_dirty(sessions)
}

/// The one dirty predicate for every editable Reader state. Text
/// keeps its existing rule (truncated previews can never be dirty);
/// Docx compares full paragraphs (text/style/formatting/alignment);
/// Csv/Xlsx read the dirty flag set
/// by their mutation funnels (`commit_grid_draft`,
/// `commit_xlsx_drafts`, `apply_grid_op`, sheet ops) and cleared
/// only on successful save. Semantic change vs the old snapshot
/// compare: manually reverting an edit to its original text does
/// not auto-clear the flag (save writes the current model anyway;
/// XLSX core diffs against the on-disk baseline regardless).
/// Mermaid is dirty while editing with `draft != source`.
fn reader_is_dirty(state: &ReaderState) -> bool {
    match state {
        ReaderState::Text {
            buffer,
            original,
            preview,
            ..
        } => !preview.truncated && text_dirty(buffer, original),
        ReaderState::Docx {
            paragraphs,
            original,
            ..
        } => docx_dirty(paragraphs, original),
        ReaderState::Csv { dirty, .. } => *dirty,
        ReaderState::Xlsx { dirty, .. } => *dirty,
        // Mermaid: dirty while editing with an unsaved draft
        // (truncated sources can never enter edit mode, and the
        // guard keeps a hand-built truncated state clean too).
        ReaderState::Mermaid {
            editing,
            draft,
            source,
            truncated,
            ..
        } => *editing && !*truncated && draft != source,
        ReaderState::Image { .. }
        | ReaderState::Pdf { .. }
        | ReaderState::Archive { .. }
        | ReaderState::Error { .. } => false,
    }
}

/// Whether two paragraphs differ in any user-editable, saved
/// aspect: text, style, run formatting, or alignment. Mirrors the
/// core save's changed test — `heading_level`/`in_table` are
/// load-derived only (the ribbon sets `style_id` alongside
/// `heading_level`, and `style_id` is what compares here).
fn docx_para_dirty(a: &DocxParagraph, b: &DocxParagraph) -> bool {
    a.text != b.text
        || a.style_id != b.style_id
        || a.bold != b.bold
        || a.italic != b.italic
        || a.underline != b.underline
        || a.font_name != b.font_name
        || a.font_size_pt != b.font_size_pt
        || a.alignment != b.alignment
}

fn docx_dirty(paragraphs: &[DocxParagraph], original: &[DocxParagraph]) -> bool {
    paragraphs.len() != original.len()
        || paragraphs
            .iter()
            .zip(original)
            .any(|(para, orig)| docx_para_dirty(para, orig))
}

/// Whether the dirty-close confirmation is armed on an editable state.
fn reader_confirm_showing(reader: Option<&ReaderState>) -> bool {
    matches!(
        reader,
        Some(ReaderState::Text {
            confirm_close: true,
            ..
        }) | Some(ReaderState::Docx {
            confirm_close: true,
            ..
        }) | Some(ReaderState::Csv {
            confirm_close: true,
            ..
        }) | Some(ReaderState::Xlsx {
            confirm_close: true,
            ..
        }) | Some(ReaderState::Mermaid {
            confirm_close: true,
            ..
        })
    )
}

fn reader_set_confirm_close(state: &mut ReaderState, value: bool) {
    match state {
        ReaderState::Text { confirm_close, .. }
        | ReaderState::Docx { confirm_close, .. }
        | ReaderState::Csv { confirm_close, .. }
        | ReaderState::Mermaid { confirm_close, .. }
        | ReaderState::Xlsx { confirm_close, .. } => *confirm_close = value,
        _ => {}
    }
}

fn reader_save_error(state: &ReaderState) -> Option<String> {
    match state {
        ReaderState::Text { save_error, .. }
        | ReaderState::Docx { save_error, .. }
        | ReaderState::Csv { save_error, .. }
        | ReaderState::Mermaid { save_error, .. }
        | ReaderState::Xlsx { save_error, .. }
        | ReaderState::Archive { save_error, .. } => save_error.clone(),
        _ => None,
    }
}

fn reader_set_save_error(state: &mut ReaderState, error: String) {
    match state {
        ReaderState::Text { save_error, .. }
        | ReaderState::Docx { save_error, .. }
        | ReaderState::Csv { save_error, .. }
        | ReaderState::Mermaid { save_error, .. }
        | ReaderState::Xlsx { save_error, .. }
        | ReaderState::Archive { save_error, .. } => *save_error = Some(error),
        _ => {}
    }
}

/// Save the current Reader state's model through its core save fn and
/// clear its dirty tracking on success (snapshot refresh for
/// Text/Docx, flag clear for Csv/Xlsx). The only write path shared
/// by toolbar Save, Ctrl+S and the dirty confirmation.
fn save_reader_state(state: &mut ReaderState) -> Result<(), String> {
    // A pending spreadsheet cell draft is part of what the user asked
    // to save (confirm dialogs can be reached while editing a cell).
    commit_reader_draft(state);
    match state {
        ReaderState::Text {
            path,
            buffer,
            original,
            ..
        } => {
            save_text_file(path, buffer)?;
            *original = buffer.clone();
            Ok(())
        }
        ReaderState::Docx {
            path,
            paragraphs,
            original,
            save_error,
            ..
        } => {
            save_docx_guarded(path, paragraphs)?;
            *original = paragraphs.clone();
            *save_error = None;
            Ok(())
        }
        ReaderState::Csv {
            path,
            doc,
            dirty,
            save_error,
            ..
        } => {
            save_csv(path, doc)?;
            *dirty = false;
            *save_error = None;
            Ok(())
        }
        ReaderState::Xlsx {
            path,
            doc,
            dirty,
            save_error,
            ..
        } => {
            save_xlsx(path, doc)?;
            *dirty = false;
            *save_error = None;
            Ok(())
        }
        ReaderState::Mermaid {
            path,
            source,
            draft,
            diagram,
            save_error,
            ..
        } => {
            save_text_file(path, draft)?;
            *source = draft.clone();
            *diagram = crate::mermaid::parse_mermaid(source);
            *save_error = None;
            Ok(())
        }
        _ => Err("reader ini nggak bisa disimpan".to_string()),
    }
}

/// Save every dirty session in the slice (committing drafts
/// first); already-saved sessions stay saved on a later failure
/// (honest partial progress). Returns the first error, if any,
/// after recording it on the failing session.
fn save_all_dirty_sessions(sessions: &mut [ReaderState]) -> Result<(), String> {
    let mut first_err: Option<String> = None;
    for session in sessions.iter_mut() {
        commit_reader_draft(session);
        if reader_is_dirty(session) {
            if let Err(err) = save_reader_state(session) {
                if first_err.is_none() {
                    first_err = Some(err.clone());
                }
                reader_set_save_error(
                    session,
                    format!("File-nya gagal disimpan, ya.\nDetail: {err}"),
                );
            }
        }
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// temp-file counter for `save_text_file` (unique temp names).
static TEXT_TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Writes exactly `text` to `path` atomically (temp file in the same
/// directory, `sync_all`, original permissions copied when the file
/// exists, then rename over). On any failure only the temp this call
/// created is deleted and the original is left intact. Errors name
/// the target path plus the OS error; callers wrap them for display
/// in relaxed Indonesian.
fn save_text_file(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let (temp_path, mut file) = create_text_temp_file(parent, path)?;
    let result = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|err| format!("{}: {err}", path.display()))
        .and_then(|()| {
            drop(file);
            if let Ok(metadata) = std::fs::metadata(path) {
                std::fs::set_permissions(&temp_path, metadata.permissions())
                    .map_err(|err| format!("{}: {err}", path.display()))?;
            }
            std::fs::rename(&temp_path, path).map_err(|err| format!("{}: {err}", path.display()))
        });
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

/// Create a fresh temp file next to the target, retrying with the
/// next counter value if the name collides with a stale temp from
/// another run. Errors name the TARGET path, not the temp path.
fn create_text_temp_file(parent: &Path, target: &Path) -> Result<(PathBuf, std::fs::File), String> {
    let mut last_err: Option<std::io::Error> = None;
    for _ in 0..16 {
        let counter = TEXT_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let stem = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "text".to_string());
        let temp_path = parent.join(format!(".{stem}.tmp-{}-{counter}", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => return Ok((temp_path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
            }
            Err(err) => return Err(format!("{}: {err}", target.display())),
        }
    }
    Err(format!(
        "{}: {}",
        target.display(),
        last_err.expect("at least one attempt ran")
    ))
}

/// Inclusive range between `anchor` and `target` in `order`
/// (visible order), as paths in that order. Empty when either
/// path is absent from `order`.
fn selection_range(order: &[PathBuf], anchor: &Path, target: &Path) -> Vec<PathBuf> {
    let Some(anchor_idx) = order.iter().position(|path| path == anchor) else {
        return Vec::new();
    };
    let Some(target_idx) = order.iter().position(|path| path == target) else {
        return Vec::new();
    };
    let (lo, hi) = if anchor_idx <= target_idx {
        (anchor_idx, target_idx)
    } else {
        (target_idx, anchor_idx)
    };
    order[lo..=hi].to_vec()
}

/// One launchable `.desktop` application for the Open-With dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopApp {
    /// Desktop id = the `.desktop` file name (dedupe key).
    pub desktop_id: String,
    pub name: String,
    pub exec: String,
    pub mime_types: Vec<String>,
}

/// Parses the `[Desktop Entry]` section of a `.desktop` file body
/// (keys after the next `[` section are ignored). `Type` must be
/// `Application`; an absent `Type` is treated as `Application`
/// (documented leniency — real-world launchers occasionally omit
/// it). `NoDisplay=true` / `Hidden=true` entries are skipped, as
/// are entries without a `Name` or `Exec`. Localized keys
/// (`Name[de]`) do not match. The returned `desktop_id` is empty;
/// `scan_desktop_apps` fills it with the file name.
fn desktop_entry_parse(content: &str) -> Option<DesktopApp> {
    let mut in_entry = false;
    let mut seen_entry = false;
    let mut name: Option<String> = None;
    let mut exec: Option<String> = None;
    let mut mime_types: Vec<String> = Vec::new();
    let mut no_display = false;
    let mut hidden = false;
    let mut type_ok = true;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            if in_entry {
                break;
            }
            if trimmed == "[Desktop Entry]" {
                in_entry = true;
                seen_entry = true;
            }
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Name" => name = Some(value.to_string()),
            "Exec" => exec = Some(value.to_string()),
            "MimeType" => {
                mime_types = value
                    .split(';')
                    .map(|part| part.trim().to_string())
                    .filter(|part| !part.is_empty())
                    .collect();
            }
            "NoDisplay" => no_display = value.eq_ignore_ascii_case("true"),
            "Hidden" => hidden = value.eq_ignore_ascii_case("true"),
            "Type" => type_ok = value.eq_ignore_ascii_case("Application"),
            _ => {}
        }
    }
    if !seen_entry || no_display || hidden || !type_ok {
        return None;
    }
    let name = name.filter(|value| !value.is_empty())?;
    let exec = exec.filter(|value| !value.is_empty())?;
    Some(DesktopApp {
        desktop_id: String::new(),
        name,
        exec,
        mime_types,
    })
}

/// Default desktop id for `mime` from a mimeapps.list-style file:
/// the first `;`-entry of `<mime>=id.desktop` under
/// `[Default Applications]` (parsing stops at the next section).
fn default_desktop_id(mime: &str, config_path: &Path) -> Option<String> {
    let content = std::fs::read(config_path).ok()?;
    let text = String::from_utf8_lossy(&content);
    let mut in_default = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            if in_default {
                break;
            }
            in_default = trimmed == "[Default Applications]";
            continue;
        }
        if !in_default {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            if key.trim() == mime {
                return value
                    .split(';')
                    .map(|part| part.trim())
                    .find(|part| !part.is_empty())
                    .map(str::to_string);
            }
        }
    }
    None
}

/// `mimeapps.list` location: `$XDG_CONFIG_HOME/mimeapps.list` when
/// set (and absolute), else `~/.config/mimeapps.list`.
fn mimeapps_config_path() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            return path.join("mimeapps.list");
        }
    }
    home_dir().join(".config/mimeapps.list")
}

/// Application dirs in priority order (earlier wins on dedupe):
/// `$XDG_DATA_HOME/applications` (when absolute), then
/// `~/.local/share/applications`, then `/usr/share/applications`.
fn desktop_app_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            dirs.push(path.join("applications"));
        }
    }
    dirs.push(home_dir().join(".local/share/applications"));
    dirs.push(PathBuf::from("/usr/share/applications"));
    dirs
}

/// Scans `dirs` (in priority order) for `.desktop` apps matching
/// `mime`, using the real mimeapps.list for default-first ordering.
/// See `scan_desktop_apps_with_config`.
fn scan_desktop_apps(mime: &str, dirs: &[PathBuf]) -> Vec<DesktopApp> {
    scan_desktop_apps_with_config(mime, dirs, &mimeapps_config_path())
}

/// Reads `*.desktop` files in `dirs` (missing dir skipped),
/// dedupes by desktop id (file name; earlier dir wins — the id is
/// marked seen before parsing, so an earlier shadowing entry wins
/// wholly), filters by exact `MimeType` membership (an empty
/// MimeType list matches nothing for typed files — every real
/// handler declares its types), and sorts default-app first (per
/// `config_path`), then name ascending.
fn scan_desktop_apps_with_config(
    mime: &str,
    dirs: &[PathBuf],
    config_path: &Path,
) -> Vec<DesktopApp> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut apps: Vec<DesktopApp> = Vec::new();
    for dir in dirs {
        let Ok(read_dir) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = read_dir.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            let Some(file_name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
                continue;
            };
            if !file_name.ends_with(".desktop") || !seen.insert(file_name.clone()) {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let Some(mut app) = desktop_entry_parse(&String::from_utf8_lossy(&bytes)) else {
                continue;
            };
            if !app.mime_types.iter().any(|entry| entry == mime) {
                continue;
            }
            app.desktop_id = file_name;
            apps.push(app);
        }
    }
    let default_id = default_desktop_id(mime, config_path);
    apps.sort_by(|a, b| {
        let a_default = default_id.as_deref() == Some(a.desktop_id.as_str());
        let b_default = default_id.as_deref() == Some(b.desktop_id.as_str());
        b_default
            .cmp(&a_default)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.desktop_id.cmp(&b.desktop_id))
    });
    apps
}

/// Fallback extension → mime table (≤30 entries), used only when
/// `xdg-mime query filetype` fails or answers empty. `xdg-mime` is
/// the primary source.
fn fallback_mime_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .map(|value| value.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        "txt" | "log" => "text/plain",
        "md" => "text/markdown",
        "rs" => "text/rustscript",
        "py" => "text/x-python",
        "js" => "text/javascript",
        "ts" => "text/typescript",
        "c" => "text/x-csrc",
        "cpp" => "text/x-c++src",
        "java" => "text/x-java",
        "go" => "text/x-go",
        "html" => "text/html",
        "css" => "text/css",
        "json" => "application/json",
        "xml" => "application/xml",
        "csv" => "text/csv",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odt" => "application/vnd.oasis.opendocument.text",
        _ => "application/octet-stream",
    }
}

/// Mime type of `path`: dirs are `inode/directory`; files go through
/// external `xdg-mime query filetype` (argv, stdout trimmed), with
/// the small fallback table on any failure/empty answer. This runs
/// at menu-open time only, never per frame.
fn mime_of_target(path: &Path, is_dir: bool) -> String {
    if is_dir {
        return "inode/directory".to_string();
    }
    let queried = std::process::Command::new("xdg-mime")
        .args(["query", "filetype"])
        .arg(path)
        .output();
    if let Ok(output) = queried {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    fallback_mime_for_path(path).to_string()
}

/// Tokenizes a desktop `Exec` value respecting double quotes
/// (desktop-entry spec: double-quoted arguments, `\"` escapes
/// inside quotes). Single quotes are ordinary characters.
fn exec_tokenize(exec: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut in_quotes = false;
    let mut chars = exec.chars();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                in_quotes = false;
            } else if ch == '\\' {
                match chars.next() {
                    Some(escaped) => current.push(escaped),
                    None => current.push('\\'),
                }
            } else {
                current.push(ch);
            }
        } else if ch == '"' {
            in_quotes = true;
            started = true;
        } else if ch.is_whitespace() {
            if started {
                tokens.push(std::mem::take(&mut current));
                started = false;
            }
        } else {
            current.push(ch);
            started = true;
        }
    }
    if started {
        tokens.push(current);
    }
    tokens
}

/// Builds the launch argv from a desktop `Exec` template with
/// substring field-code semantics (desktop-entry spec): codes are
/// replaced INSIDE tokens, scanning left-to-right in a single pass
/// (output is never rescanned, so `%%` is placeholder-safe: `%%f`
/// yields the literal text `%f`). `%f`/`%F` → target path,
/// `%u`/`%U` → `file://` URI, `%c` → app name, `%i`/`%k` and any
/// other `%<char>` → removed, `%%` → literal `%`, a trailing lone
/// `%` stays literal. Only the FIRST `%f`/`%F`/`%u`/`%U` code
/// across the whole argv substitutes (the spec allows one target);
/// later such codes are removed. A token left empty by removal
/// (it was purely field codes) is dropped; a token that merely
/// becomes empty from an originally-empty quoted arg is kept.
fn exec_argv(exec: &str, target: &Path, name: &str) -> Vec<String> {
    let abs = absolutize(target);
    let target_text = abs.display().to_string();
    let uri = file_uri_list_payload(std::slice::from_ref(&abs));
    let mut used_target = false;
    let mut argv: Vec<String> = Vec::new();
    for token in exec_tokenize(exec) {
        let mut out = String::with_capacity(token.len());
        let mut chars = token.chars();
        while let Some(ch) = chars.next() {
            if ch != '%' {
                out.push(ch);
                continue;
            }
            match chars.next() {
                Some('%') => out.push('%'),
                Some('f' | 'F') => {
                    if !used_target {
                        out.push_str(&target_text);
                        used_target = true;
                    }
                }
                Some('u' | 'U') => {
                    if !used_target {
                        out.push_str(&uri);
                        used_target = true;
                    }
                }
                Some('c') => out.push_str(name),
                Some(_) => {}
                None => out.push('%'),
            }
        }
        if out.is_empty() && !token.is_empty() {
            continue;
        }
        argv.push(out);
    }
    argv
}

/// Spawns `argv` detached (stdin/stdout/stderr null). Err names the
/// program when argv is empty or the spawn fails.
fn spawn_detached(argv: &[String]) -> Result<(), String> {
    let Some(program) = argv.first() else {
        return Err("empty Exec".to_string());
    };
    std::process::Command::new(program)
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("{program}: {err}"))
}

/// Executable candidate: a regular file with any execute bit (unix).
fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Finds `name` on a PATH string (split on `:`): a name containing
/// `/` is checked directly; an empty PATH segment means the current
/// directory. Pure over the given PATH string (testable).
fn which_in_path(name: &str, path_var: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let candidate = PathBuf::from(name);
        return is_executable_file(&candidate).then_some(candidate);
    }
    for segment in path_var.split(':') {
        let dir = if segment.is_empty() {
            PathBuf::from(".")
        } else {
            PathBuf::from(segment)
        };
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// External-terminal candidates after `$TERMINAL`, in order.
const TERMINAL_CANDIDATES: [&str; 9] = [
    "alacritty",
    "kitty",
    "wezterm",
    "ghostty",
    "foot",
    "gnome-terminal",
    "konsole",
    "xfce4-terminal",
    "xterm",
];

/// Candidate terminal names in preference order: `$TERMINAL`
/// (trimmed, when set and non-empty) first, then the built-in list.
fn terminal_candidates_in_order(terminal_env: Option<&str>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    if let Some(env_value) = terminal_env {
        let program = env_value.trim();
        if !program.is_empty() {
            names.push(program.to_string());
        }
    }
    for name in TERMINAL_CANDIDATES {
        if !names.iter().any(|existing| existing == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// The subsequence of `candidates` for which `present` holds, in
/// order. Pure over the injected predicate (spawn-loop test seam).
fn present_terminals(candidates: &[&str], present: &dyn Fn(&str) -> bool) -> Vec<String> {
    candidates
        .iter()
        .filter(|name| present(name))
        .map(|name| name.to_string())
        .collect()
}

/// All present terminal programs in preference order, resolved
/// against `path_var` (try-next spawn loop iterates these).
fn present_terminal_programs(terminal_env: Option<&str>, path_var: &str) -> Vec<PathBuf> {
    let names = terminal_candidates_in_order(terminal_env);
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    present_terminals(&refs, &|name| which_in_path(name, path_var).is_some())
        .iter()
        .filter_map(|name| which_in_path(name, path_var))
        .collect()
}

/// Wallpaper tools we actually verified: only `swww` (argv
/// `swww img <path>`). `hyprpaper`'s IPC syntax
/// (`hyprctl hyprpaper wallpaper ...`) is unverified, so no
/// hyprpaper branch is implemented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WallpaperTool {
    Swww,
}

fn detect_wallpaper_tool(path_var: &str) -> Option<WallpaperTool> {
    which_in_path("swww", path_var).map(|_| WallpaperTool::Swww)
}

fn wallpaper_argv(path: &Path, tool: WallpaperTool) -> Vec<String> {
    match tool {
        WallpaperTool::Swww => vec![
            "swww".to_string(),
            "img".to_string(),
            path.display().to_string(),
        ],
    }
}

/// Default archive name for the Compress prompt: a single source
/// becomes `<full file name>.zip` (`a.txt` → `a.txt.zip`,
/// `my.dir` → `my.dir.zip`); multiple sources become `Archive.zip`.
fn compress_default_name(sources: &[PathBuf]) -> String {
    if sources.len() == 1 {
        let source = &sources[0];
        let name = source
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "Archive".to_string());
        format!("{name}.zip")
    } else {
        "Archive.zip".to_string()
    }
}

/// Resolves a Copy/Move-to destination input: tilde-expands (`~`,
/// `~/x` become absolute via `expand_tilde`), then joins relative
/// results onto `current` lexically. Absolute inputs pass through.
fn resolve_dest_input(input: &str, current: &Path) -> PathBuf {
    let expanded = expand_tilde(PathBuf::from(input.trim()));
    if expanded.is_absolute() {
        expanded
    } else {
        current.join(expanded)
    }
}

/// Sorted names of the subdirectories directly inside `dir`
/// (one level; unreadable dir yields an empty vec).
fn subdir_names(dir: &Path) -> Vec<String> {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = read_dir
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Trash Size column: formatted length for files (via
/// `symlink_metadata`, so payload size is the link's own for a
/// symlink payload), `-` for dirs (and on metadata failure).
fn trash_size_text(entry: &TrashEntry) -> String {
    if entry.is_dir {
        return "-".to_string();
    }
    match std::fs::symlink_metadata(&entry.payload_path) {
        Ok(metadata) => format_size(metadata.len()),
        Err(_) => "-".to_string(),
    }
}

/// Trash Original Location column: the original parent's display,
/// `/` for the root.
fn trash_original_parent(entry: &TrashEntry) -> String {
    match entry.original_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.display().to_string(),
        _ => "/".to_string(),
    }
}

/// Drops selection/anchor/cursor paths no longer present (after a
/// listing refresh); survivors are kept untouched.
fn prune_selection_state(
    selection: &mut HashSet<PathBuf>,
    anchor: &mut Option<PathBuf>,
    cursor: &mut Option<PathBuf>,
    present: &HashSet<PathBuf>,
) {
    selection.retain(|path| present.contains(path));
    if anchor.as_ref().is_some_and(|path| !present.contains(path)) {
        *anchor = None;
    }
    if cursor.as_ref().is_some_and(|path| !present.contains(path)) {
        *cursor = None;
    }
}

/// Arrow-key step in the linear visible order. List view:
/// Up/Down ±1, Left/Right no-op (`None`). Grid view (row-major):
/// Left/Right ±1 within the row, Up/Down ±column count.
fn arrow_delta(is_grid: bool, grid_cols: usize, key: egui::Key) -> Option<isize> {
    let cols = grid_cols.max(1) as isize;
    match key {
        egui::Key::ArrowDown => Some(if is_grid { cols } else { 1 }),
        egui::Key::ArrowUp => Some(if is_grid { -cols } else { -1 }),
        egui::Key::ArrowLeft if is_grid => Some(-1),
        egui::Key::ArrowRight if is_grid => Some(1),
        _ => None,
    }
}

/// Cursor index after applying `delta` (clamped to the list, no
/// wrap). From no cursor, a non-negative delta lands on the first
/// entry and a negative one on the last.
fn clamped_move_index(current: Option<usize>, delta: isize, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match current {
        None => Some(if delta >= 0 { 0 } else { len - 1 }),
        Some(idx) => {
            let next = idx as isize + delta;
            Some(next.clamp(0, len as isize - 1) as usize)
        }
    }
}

/// Next index (starting after `after`, wrapping) whose name in
/// `names` starts with `prefix_lower` (already lowercased). Names
/// are compared lowercased. `None` when nothing matches.
fn typeahead_match(names: &[String], prefix_lower: &str, after: Option<usize>) -> Option<usize> {
    if names.is_empty() || prefix_lower.is_empty() {
        return None;
    }
    let start = after.map(|idx| idx + 1).unwrap_or(0);
    for offset in 0..names.len() {
        let idx = (start + offset) % names.len();
        if names[idx].to_lowercase().starts_with(prefix_lower) {
            return Some(idx);
        }
    }
    None
}

/// Percent-encodes every byte except unreserved characters
/// (alphanumerics and `/._-~`), as uppercase `%XX`.
fn percent_encode_path_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &byte in bytes {
        let unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-' | b'~');
        if unreserved {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Percent-decodes `%XX` sequences; an invalid sequence (non-hex
/// digits or truncated) keeps its `%` literally and never panics.
fn percent_decode_bytes(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        let decoded = if bytes[idx] == b'%' && idx + 2 < bytes.len() {
            match (
                (bytes[idx + 1] as char).to_digit(16),
                (bytes[idx + 2] as char).to_digit(16),
            ) {
                (Some(hi), Some(lo)) => Some((hi * 16 + lo) as u8),
                _ => None,
            }
        } else {
            None
        };
        match decoded {
            Some(byte) => {
                out.push(byte);
                idx += 3;
            }
            None => {
                out.push(bytes[idx]);
                idx += 1;
            }
        }
    }
    out
}

/// Builds a `text/uri-list` payload: one `file://` URI per path
/// (percent-encoded absolute path), CRLF-joined.
fn file_uri_list_payload(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| {
            let abs = absolutize(path);
            format!(
                "file://{}",
                percent_encode_path_bytes(abs.to_string_lossy().as_bytes())
            )
        })
        .collect::<Vec<String>>()
        .join("\r\n")
}

/// Parses a `text/uri-list` payload back into paths: `file://`
/// lines only, blank lines and `#` comments ignored, trailing
/// `\r` stripped, percent-decoded.
fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix("file://") else {
            continue;
        };
        // `file:///abs/path` -> rest starts with '/'; a host form
        // `file://host/abs/path` drops the host segment.
        let path_part = if rest.starts_with('/') {
            rest.to_string()
        } else if let Some(slash) = rest.find('/') {
            rest[slash..].to_string()
        } else {
            continue;
        };
        let decoded = percent_decode_bytes(&path_part);
        out.push(PathBuf::from(
            String::from_utf8_lossy(&decoded).into_owned(),
        ));
    }
    out
}

/// Whether an executable named `tool` is on PATH.
fn tool_on_path(tool: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| {
        let candidate = dir.join(tool);
        candidate.is_file()
            && std::fs::metadata(&candidate)
                .map(|meta| meta.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    })
}

/// Spawns `tool` with `args`, feeds `payload` on stdin, and does
/// not wait (the tool daemonizes/forks to hold the selection).
/// The child handle is dropped without waiting; errors are
/// silent by design (the internal clipboard still works).
fn spawn_clipboard_writer(tool: &str, args: &[&str], payload: &[u8]) {
    use std::io::Write;
    let child = std::process::Command::new(tool)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Ok(mut child) = child {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(payload);
        }
        // Deliberately no wait(): wl-copy forks to background
        // holding the selection; xclip daemonizes similarly.
    }
}

/// Mirrors the internal clipboard to the OS clipboard:
/// `wl-copy --type text/uri-list` first choice, `xclip` fallback,
/// silent skip when neither exists. For CUT an additional
/// best-effort `wl-copy` sets `application/x-kde-cutselection`
/// to `1` (a second selection owner may replace the first on
/// some compositors — best effort only).
fn write_os_clipboard(paths: &[PathBuf], cut: bool) {
    if paths.is_empty() {
        return;
    }
    let payload = file_uri_list_payload(paths);
    if tool_on_path("wl-copy") {
        spawn_clipboard_writer("wl-copy", &["--type", "text/uri-list"], payload.as_bytes());
        if cut {
            spawn_clipboard_writer(
                "wl-copy",
                &["--type", "application/x-kde-cutselection"],
                b"1",
            );
        }
    } else if tool_on_path("xclip") {
        spawn_clipboard_writer(
            "xclip",
            &["-selection", "clipboard", "-t", "text/uri-list"],
            payload.as_bytes(),
        );
    }
}

/// Fetches the OS clipboard in the paste worker: `wl-paste`
/// (with cut detection via `--list-types`) or the `xclip`
/// fallback (cut undetectable there). Returns `(paths, cut)`.
fn fetch_os_clipboard() -> Result<(Vec<PathBuf>, bool), String> {
    if tool_on_path("wl-paste") {
        let mut cut = false;
        if let Ok(output) = std::process::Command::new("wl-paste")
            .args(["--list-types"])
            .output()
        {
            if output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line.trim() == "application/x-kde-cutselection")
            {
                cut = true;
            }
        }
        let output = std::process::Command::new("wl-paste")
            .args(["--type", "text/uri-list"])
            .output()
            .map_err(|err| err.to_string())?;
        if !output.status.success() {
            return Err(format!("wl-paste exited with {}", output.status));
        }
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        Ok((parse_uri_list(&text), cut))
    } else if tool_on_path("xclip") {
        let output = std::process::Command::new("xclip")
            .args(["-selection", "clipboard", "-o", "-t", "text/uri-list"])
            .output()
            .map_err(|err| err.to_string())?;
        if !output.status.success() {
            return Err(format!("xclip exited with {}", output.status));
        }
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        Ok((parse_uri_list(&text), false))
    } else {
        Err("no wl-paste or xclip on PATH".to_string())
    }
}

/// Byte range of every line in `text` (each range includes its
/// trailing `\n` when present; the last line may have none). Empty
/// text yields no ranges. Ranges cover `text` exactly, in order.
fn compute_line_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    for (idx, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            ranges.push((start, idx + 1));
            start = idx + 1;
        }
    }
    if start < text.len() {
        ranges.push((start, text.len()));
    }
    ranges
}

/// The display slice for one line range: trailing `\n` (and a `\r`
/// before it, for CRLF files) stripped. No allocation.
fn line_display_slice(text: &str, range: (usize, usize)) -> &str {
    let slice = &text[range.0..range.1];
    let slice = slice.strip_suffix('\n').unwrap_or(slice);
    slice.strip_suffix('\r').unwrap_or(slice)
}

/// `(w, h)` scaled down so the longest side is at most `max`
/// (aspect preserved, never upscaled, each side at least 1).
fn fit_dimensions(w: u32, h: u32, max: u32) -> (u32, u32) {
    let max = max.max(1);
    let (w, h) = (w.max(1), h.max(1));
    if w <= max && h <= max {
        return (w, h);
    }
    if w >= h {
        (max, ((h as u64 * max as u64) / w as u64).max(1) as u32)
    } else {
        (((w as u64 * max as u64) / h as u64).max(1) as u32, max)
    }
}

/// Decode a rendered PDF page PNG from memory and downscale it
/// (longest side at most `PDF_MAX_DIMENSION`) to RGBA bytes + dims.
fn decode_pdf_page_rgba(png: &[u8]) -> Result<(Vec<u8>, u32, u32), String> {
    let decoded = image::load_from_memory(png).map_err(|err| err.to_string())?;
    let (w, h) = (decoded.width(), decoded.height());
    if w == 0 || h == 0 {
        return Err("halaman PDF kosong".to_string());
    }
    let (fw, fh) = fit_dimensions(w, h, PDF_MAX_DIMENSION);
    let thumb = decoded.thumbnail(fw, fh);
    Ok((thumb.to_rgba8().into_raw(), thumb.width(), thumb.height()))
}

/// Downscale decoded RGBA (worker thread) to `IMAGE_MAX_DIMENSION`;
/// returns `(rgba, disp_w, disp_h, orig_w, orig_h)` for [`ImageResult`].
fn downscale_image_rgba(
    rgba: Vec<u8>,
    width: u32,
    height: u32,
) -> Result<(Vec<u8>, u32, u32, u32, u32), String> {
    if width == 0 || height == 0 {
        return Err("gambar kosong".to_string());
    }
    let buffer = image::RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| "gambar kosong".to_string())?;
    let dyn_image = image::DynamicImage::ImageRgba8(buffer);
    let (fw, fh) = fit_dimensions(width, height, IMAGE_MAX_DIMENSION);
    let thumb = dyn_image.thumbnail(fw, fh);
    Ok((
        thumb.to_rgba8().into_raw(),
        thumb.width(),
        thumb.height(),
        width,
        height,
    ))
}

/// Render one PDF page thumbnail: pdftoppm PNG + decode +
/// downscale to `PDF_MAX_DIMENSION`. Runs on the single PDF worker
/// thread (see `pdf_worker_loop`), never the UI thread.
fn render_pdf_thumb(path: &Path, page: u32, dpi: u32) -> Result<(Vec<u8>, u32, u32), String> {
    render_pdf_page_png(path, page, dpi).and_then(|png| decode_pdf_page_rgba(&png))
}

/// Pure trailing-edge debounce decision for the folder watcher:
/// given whether (relevant) events were just seen, whether a refresh
/// is already owed (`pending`), and the time since the last refresh,
/// returns `(refresh_now, pending_after)`. Inside the cooldown the
/// debt is carried in `pending_after` (never dropped); once the
/// cooldown has elapsed the debt — fresh or carried — refreshes now
/// and clears the flag. The first-ever event refreshes immediately
/// because `last_watch_refresh` starts 301ms in the past.
fn watch_debounce_decision(event_seen: bool, pending: bool, elapsed: Duration) -> (bool, bool) {
    let owed = pending || event_seen;
    if owed && elapsed >= WATCH_DEBOUNCE {
        (true, false)
    } else {
        (false, owed)
    }
}

/// Create a NON-recursive watcher on `dir` (current folder only;
/// recursive watching is deliberately out) reporting events on a new
/// std mpsc channel. `None` when the platform watcher cannot be
/// created or the watch cannot be installed.
fn make_watcher(
    dir: &Path,
) -> Option<(
    notify::RecommendedWatcher,
    mpsc::Receiver<notify::Result<notify::Event>>,
)> {
    use notify::Watcher as _;
    let (tx, rx) = mpsc::channel();
    let mut watcher = notify::recommended_watcher(tx).ok()?;
    watcher
        .watch(dir, notify::RecursiveMode::NonRecursive)
        .ok()?;
    Some((watcher, rx))
}

/// Decode `path` directly and downscale to [`THUMB_MAX_DIMENSION`]
/// (cheaper than the Reader's full `load_image_rgba` path: one decode,
/// thumbnail in place; a huge image still fully decodes in the worker
/// thread, same as the existing Reader image behavior).
fn load_thumbnail_rgba(path: &Path) -> Result<(Vec<u8>, u32, u32), String> {
    let decoded = image::ImageReader::open(path)
        .map_err(|err| err.to_string())?
        .decode()
        .map_err(|err| err.to_string())?;
    let (w, h) = (decoded.width(), decoded.height());
    if w == 0 || h == 0 {
        return Err("gambar kosong".to_string());
    }
    let (fw, fh) = fit_dimensions(w, h, THUMB_MAX_DIMENSION);
    let thumb = decoded.thumbnail(fw, fh);
    Ok((thumb.to_rgba8().into_raw(), thumb.width(), thumb.height()))
}

/// Evict oldest-inserted entries until `cache.len() <= max`.
fn evict_thumb_cache<T>(
    cache: &mut HashMap<PathBuf, T>,
    order: &mut VecDeque<PathBuf>,
    max: usize,
) {
    while cache.len() > max {
        let Some(victim) = order.pop_front() else {
            break;
        };
        cache.remove(&victim);
    }
}

/// Insert `value` into the thumbnail cache, evicting oldest-inserted
/// entries past `max`. Generic over the value type (production:
/// `egui::TextureHandle`; tests exercise this same fn with dummy
/// values). Thumbnails are all expendable (re-requestable), so no
/// entry is protected.
fn thumb_cache_insert<T>(
    cache: &mut HashMap<PathBuf, T>,
    order: &mut VecDeque<PathBuf>,
    path: PathBuf,
    value: T,
    max: usize,
) {
    if !cache.contains_key(&path) {
        order.push_back(path.clone());
    }
    cache.insert(path, value);
    evict_thumb_cache(cache, order, max);
}

/// Stable 16-hex-char hash of an archive's canonical path (std
/// `DefaultHasher` over the path string; canonicalize falls back to
/// the absolutized path when the file cannot be canonicalized).
fn archive_path_hash(archive: &Path) -> String {
    let canonical = std::fs::canonicalize(archive).unwrap_or_else(|_| absolutize(archive));
    let mut hasher = DefaultHasher::new();
    canonical.to_string_lossy().hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Directory NAME for one temp extraction: `<hash>-<counter>`. The
/// counter makes every extraction's dir unique (never reused), so a
/// second archive with the same file name — or a re-open of the same
/// archive — can never truncate the copy behind an already-open tab
/// (which dedupe would otherwise re-activate with stale content).
fn archive_temp_dir_name(hash: &str, counter: u64) -> String {
    format!("{hash}-{counter}")
}

/// Temp base dir for one double-click extraction:
/// `<temp>/folder-archive-open/<hash>-<counter>`. Old dirs are left
/// in /tmp (leaking disposable copies is accepted v1; deleting
/// same-hash siblings instead could unlink the dir backing a copy
/// that is currently open in a tab — the hazard uniqueness fixes).
fn archive_temp_base(archive: &Path, counter: u64) -> PathBuf {
    std::env::temp_dir()
        .join("folder-archive-open")
        .join(archive_temp_dir_name(&archive_path_hash(archive), counter))
}

/// The `attempt`-th candidate for `dir` (0 = `dir` itself): later
/// attempts bump the trailing `-<counter>` in the leaf name
/// (`<hash>-<counter>` → `<hash>-<counter+attempt>`), falling back to
/// a `-retry<attempt>` suffix when the leaf has no numeric counter.
fn archive_temp_retry_candidate(dir: &Path, attempt: u64) -> PathBuf {
    if attempt == 0 {
        return dir.to_path_buf();
    }
    let parent = dir.parent().unwrap_or_else(|| Path::new(""));
    let leaf = dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archive".to_string());
    let next = match leaf.rsplit_once('-') {
        Some((prefix, counter)) if counter.parse::<u64>().is_ok() => {
            let base: u64 = counter.parse().expect("checked parse above");
            format!("{prefix}-{}", base.wrapping_add(attempt))
        }
        _ => format!("{leaf}-retry{attempt}"),
    };
    parent.join(next)
}

/// Create a temp extraction dir with owner-only permissions (0o700 on
/// unix) — the path is predictable, so it must not be pre-plantable
/// or world-readable. The shared parent `folder-archive-open` is
/// likewise created 0o700; both leaf and parent are created with
/// `create` (never reused): if the leaf name collides
/// (`AlreadyExists` — a stale dir from an earlier run, or a planted
/// file/dir/symlink at the predictable path), retry with the NEXT
/// counter value (bounded to 16 attempts, mirroring the csv temp
/// pattern) instead of silently reusing the existing leaf. Returns
/// the directory actually created, which may differ from `dir` on a
/// retry; the caller must extract into the returned path. If all
/// attempts collide, `Err`.
fn create_archive_temp_dir(dir: &Path) -> Result<PathBuf, String> {
    if let Some(parent) = dir.parent() {
        // Never follow a symlinked shared parent: creating the
        // leaf through it would extract into wherever it points.
        if parent.is_symlink() {
            return Err(format!("{}: parent is a symlink", parent.display()));
        }
        let parent_existed = parent.exists();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(parent)
                .map_err(|err| format!("{}: {err}", parent.display()))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("{}: {err}", parent.display()))?;
        }
        #[cfg(unix)]
        if parent_existed {
            // Best-effort tightening of a pre-existing parent
            // (a freshly created one already got 0o700 above):
            // a failure here (e.g. owned by another user) is
            // ignored — the leaf itself is still created 0o700
            // and never reused, which is the load-bearing part.
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let mut last_err: Option<std::io::Error> = None;
    for attempt in 0..16u64 {
        let candidate = archive_temp_retry_candidate(dir, attempt);
        #[cfg(unix)]
        let result = {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&candidate)
        };
        #[cfg(not(unix))]
        let result = std::fs::DirBuilder::new().create(&candidate);
        match result {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
            }
            Err(err) => return Err(format!("{}: {err}", candidate.display())),
        }
    }
    Err(format!(
        "{}: {}",
        dir.display(),
        last_err.expect("at least one attempt ran")
    ))
}

/// Spawn the image decode+downscale worker reporting on `tx`.
fn spawn_image_load(path: &Path, tx: mpsc::Sender<ImageResult>) {
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            load_image_rgba(&path).and_then(|(rgba, w, h)| downscale_image_rgba(rgba, w, h))
        })) {
            Ok(result) => result,
            Err(_) => Err("gambarnya gagal dimuat (decode error)".to_string()),
        };
        let _ = tx.send(result);
    });
}

/// Insert a page texture into the PDF cache, evicting oldest-inserted
/// pages beyond `PDF_CACHE_MAX_PAGES` (never the displayed/target page).
fn pdf_cache_insert(
    cache: &mut HashMap<u32, egui::TextureHandle>,
    order: &mut VecDeque<u32>,
    page: u32,
    texture: egui::TextureHandle,
    protected: [Option<u32>; 2],
) {
    if !cache.contains_key(&page) {
        order.push_back(page);
    }
    cache.insert(page, texture);
    while cache.len() > PDF_CACHE_MAX_PAGES {
        let Some(victim) = order
            .iter()
            .copied()
            .find(|p| !protected.contains(&Some(*p)))
        else {
            break;
        };
        order.retain(|p| *p != victim);
        cache.remove(&victim);
    }
}

/// Grouped DOCX view jobs: one `LayoutJob` per run of consecutive
/// paragraphs sharing an alignment (job `halign`/`justify` carries
/// it). Paragraphs inside a job are sections separated by blank-line
/// breaks; heading level picks the size/bold mapping the old
/// per-paragraph view used (H1 22pt bold, H2 18pt bold, other
/// headings bold at base size); table paragraphs get a leading
/// indent (four spaces in the monospace face).
fn build_docx_layout_jobs(
    paragraphs: &[DocxParagraph],
    base_font: &egui::FontId,
    color: egui::Color32,
    strong_color: egui::Color32,
    wrap_width: f32,
) -> Vec<egui::text::LayoutJob> {
    let mut jobs: Vec<egui::text::LayoutJob> = Vec::new();
    let mut segment_alignment: Option<DocxAlignment> = None;
    for (idx, para) in paragraphs.iter().enumerate() {
        if segment_alignment != Some(para.alignment) {
            let job = egui::text::LayoutJob {
                halign: match para.alignment {
                    DocxAlignment::Center => egui::Align::Center,
                    DocxAlignment::Right => egui::Align::Max,
                    DocxAlignment::Left | DocxAlignment::Justify => egui::Align::Min,
                },
                justify: para.alignment == DocxAlignment::Justify,
                wrap: egui::text::TextWrapping {
                    max_width: wrap_width,
                    ..Default::default()
                },
                ..Default::default()
            };
            jobs.push(job);
            segment_alignment = Some(para.alignment);
        }
        let job = jobs.last_mut().expect("segment job just pushed");
        if idx > 0 && paragraphs[idx - 1].alignment == para.alignment {
            job.append(
                "\n\n",
                0.0,
                egui::TextFormat {
                    font_id: base_font.clone(),
                    color,
                    ..Default::default()
                },
            );
        }
        let text = if para.text.is_empty() {
            " "
        } else {
            para.text.as_str()
        };
        if para.in_table {
            // Indent is its own leading-spaces section (monospace face).
            job.append(
                "    ",
                0.0,
                egui::TextFormat {
                    font_id: base_font.clone(),
                    color,
                    ..Default::default()
                },
            );
        }
        let mut font_id = base_font.clone();
        // An explicit run size wins (clamped to a sane preview
        // range); headings keep their mapped sizes when unset.
        // `font_name` cannot be honoured here (only loaded faces
        // exist) — the saved file carries the name, the preview
        // approximates with the base face.
        if let Some(pt) = para.font_size_pt {
            font_id.size = pt.clamp(6.0, 96.0);
        } else if para.heading_level == Some(1) {
            font_id.size = 22.0;
        } else if para.heading_level == Some(2) {
            font_id.size = 18.0;
        } else if para.heading_level == Some(3) {
            font_id.size = 16.0;
        }
        // `TextFormat` has no bold flag; egui's strong treatment is the
        // strong text colour, applied to headings/bold paragraphs here.
        let color = if para.heading_level.is_some() || para.bold {
            strong_color
        } else {
            color
        };
        let format = egui::TextFormat {
            font_id,
            color,
            italics: para.italic,
            underline: if para.underline {
                egui::Stroke::new(1.0_f32, color)
            } else {
                egui::Stroke::NONE
            },
            ..Default::default()
        };
        job.append(text, 0.0, format);
    }
    jobs
}

/// Plain (unhighlighted) monospace layout job for one buffer: used
/// for editor buffers over `HIGHLIGHT_MAX_BYTES`.
fn build_plain_layout_job(
    text: &str,
    font_id: &egui::FontId,
    color: egui::Color32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    append_plain_section(&mut job, text, font_id, color);
    job
}

fn syntect_color_to_egui(color: syntect::highlighting::Color) -> egui::Color32 {
    // syntect uses alpha 0 as its "unset" sentinel for some style
    // fields; foregrounds must stay opaque to remain visible.
    let alpha = if color.a == 0 { 255 } else { color.a };
    egui::Color32::from_rgba_unmultiplied(color.r, color.g, color.b, alpha)
}

fn reader_syntax_set() -> &'static syntect::parsing::SyntaxSet {
    static SET: OnceLock<syntect::parsing::SyntaxSet> = OnceLock::new();
    SET.get_or_init(syntect::parsing::SyntaxSet::load_defaults_newlines)
}

fn reader_theme_set() -> &'static syntect::highlighting::ThemeSet {
    static SET: OnceLock<syntect::highlighting::ThemeSet> = OnceLock::new();
    SET.get_or_init(syntect::highlighting::ThemeSet::load_defaults)
}

fn append_plain_section(
    job: &mut egui::text::LayoutJob,
    text: &str,
    font_id: &egui::FontId,
    color: egui::Color32,
) {
    if text.is_empty() {
        return;
    }
    job.append(
        text,
        0.0,
        egui::TextFormat {
            font_id: font_id.clone(),
            color,
            ..Default::default()
        },
    );
}

/// Builds a highlighted `LayoutJob` for `text` using syntect's built-in
/// syntaxes/themes (dark `base16-ocean.dark`). Unknown extensions fall
/// back to plain text; highlighting errors also degrade to a plain
/// section instead of ever panicking.
fn build_highlighted_layout_job(
    text: &str,
    path: &Path,
    font_id: &egui::FontId,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    if text.is_empty() {
        return job;
    }
    if text.len() > HIGHLIGHT_MAX_BYTES {
        return build_plain_layout_job(text, font_id, egui::Color32::LIGHT_GRAY);
    }
    let syntax_set = reader_syntax_set();
    let theme_set = reader_theme_set();
    let fallback_color = egui::Color32::LIGHT_GRAY;
    let Some(theme) = theme_set
        .themes
        .get("base16-ocean.dark")
        .or_else(|| theme_set.themes.values().next())
    else {
        append_plain_section(&mut job, text, font_id, fallback_color);
        return job;
    };
    let syntax = syntax_set
        .find_syntax_for_file(path)
        .ok()
        .flatten()
        .unwrap_or_else(|| syntax_set.find_syntax_plain_text());
    let mut highlighter = syntect::easy::HighlightLines::new(syntax, theme);
    for line in syntect::util::LinesWithEndings::from(text) {
        match highlighter.highlight_line(line, syntax_set) {
            Ok(ranges) => {
                for (style, piece) in ranges {
                    append_plain_section(
                        &mut job,
                        piece,
                        font_id,
                        syntect_color_to_egui(style.foreground),
                    );
                }
            }
            Err(_) => {
                append_plain_section(
                    &mut job,
                    line,
                    font_id,
                    theme
                        .settings
                        .foreground
                        .map(syntect_color_to_egui)
                        .unwrap_or(fallback_color),
                );
            }
        }
    }
    job
}

// ---------------------------------------------------------------------------
// Markdown preview (Text state) + Mermaid drawing
//
// `show_markdown` walks pulldown-cmark events with a small state
// machine and renders into the current vertical ScrollArea. Inline
// content is collected into styled segments and laid out one label
// per segment inside `horizontal_wrapped` (spec'd simple rendering:
// segment-granular wrapping, no full layout engine). Links are
// clickable labels in that same flow.
// ---------------------------------------------------------------------------

use pulldown_cmark::{
    CodeBlockKind, Event, HeadingLevel, Options as MdOptions, Parser, Tag, TagEnd,
};

/// One styled inline run inside a paragraph/heading/table cell.
#[derive(Clone)]
pub(crate) struct MdSegment {
    text: String,
    strong: bool,
    italics: bool,
    strike: bool,
    code: bool,
    /// Link destination, resolved at block-build time against the
    /// markdown file's directory (`None` outside a `Link`).
    link: Option<String>,
    /// `[image: alt]` placeholder: rendered dim (no image fetching).
    dim: bool,
    /// HardBreak marker attached to this segment: ends the current
    /// wrapped row after it.
    break_after: bool,
}

impl MdSegment {
    fn plain(text: String) -> Self {
        Self {
            text,
            strong: false,
            italics: false,
            strike: false,
            code: false,
            link: None,
            dim: false,
            break_after: false,
        }
    }
}

/// Spec-facing name for one styled inline run in a cached block.
pub(crate) type InlineSeg = MdSegment;

/// One memoized markdown block: data only, no widgets. Built once per
/// distinct buffer contents (see `md_cache_needs_rebuild`); rendering
/// walks these blocks every frame without re-parsing pulldown-cmark
/// or re-parsing mermaid diagrams. Link destinations are resolved at
/// build time against the markdown file's directory (unresolvable
/// destinations such as `#anchor`s are kept raw so they still render
/// as links and simply do nothing when clicked).
#[derive(Clone)]
pub(crate) enum MdBlock {
    Heading {
        level: HeadingLevel,
        segments: Vec<InlineSeg>,
    },
    Paragraph {
        segments: Vec<InlineSeg>,
        /// Inside a blockquote at build time: renders weak.
        dim_block: bool,
        /// Blank-line spacing after the paragraph (not for list items).
        space_after: bool,
    },
    Code {
        text: String,
        lang: Option<String>,
    },
    Mermaid {
        text: String,
        diagram: crate::mermaid::Diagram,
    },
    List {
        items: Vec<ListItem>,
    },
    Table {
        rows: Vec<Vec<Vec<InlineSeg>>>,
        header_rows: usize,
        /// More than 1,000 rows existed; the notice is rendered.
        overflow: bool,
    },
    BlockQuote {
        blocks: Vec<MdBlock>,
    },
    Hr,
    Image {
        alt: String,
    },
}

/// One list item: `indent` is the nesting depth (0 = outermost; the
/// rendered bullet/number prefix is already the first segment of the
/// first body paragraph, as in the old per-frame renderer). `body`
/// is the item's content in source order (paragraphs, code blocks,
/// nested lists, quotes, ...), so rendering is ordered by construction.
#[derive(Clone)]
pub(crate) struct ListItem {
    indent: usize,
    body: Vec<MdBlock>,
}

/// Memo key for the markdown preview: hash of the buffer text plus
/// the file's parent directory (link targets resolve against it, so
/// a rename/move retarget must rebuild even for identical text).
fn md_cache_key(text: &str, base_dir: &Path) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    base_dir.hash(&mut hasher);
    hasher.finish()
}

/// Whether the cached blocks no longer match `(text, base_dir)`.
/// `None` means never built.
fn md_cache_needs_rebuild(cached_key: Option<u64>, text: &str, base_dir: &Path) -> bool {
    cached_key != Some(md_cache_key(text, base_dir))
}

/// Cache key for the wrapped text-view galley: hash of the buffer
/// contents plus the 64px width bucket (`docx_width_bucket`, shared
/// with the DOCX view cache). Any edit changes the hash (rebuild);
/// resizes inside one bucket reuse the galley, which is laid out at
/// the bucket floor width so it never exceeds the viewport.
fn text_view_cache_key(text: &str, width: f32) -> (u64, u32) {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    (hasher.finish(), docx_width_bucket(width))
}

/// The wrapped-view galley for `buffer` at `width`, from the
/// single-entry `cache` (keyed by `text_view_cache_key`) when it
/// still matches, else rebuilt via one fonts layout and stored.
/// The returned `Arc` clone is what the per-frame label renders, so
/// an unchanged buffer costs a hash + an `Arc` bump per frame
/// instead of cloning and re-laying-out the whole text.
fn wrapped_text_galley(
    ui: &egui::Ui,
    cache: &mut Option<((u64, u32), Arc<egui::Galley>)>,
    buffer: &str,
    width: f32,
) -> Arc<egui::Galley> {
    let key = text_view_cache_key(buffer, width);
    if let Some((cached_key, galley)) = cache.as_ref() {
        if *cached_key == key {
            return galley.clone();
        }
    }
    let font_id = ui
        .style()
        .text_styles
        .get(&egui::TextStyle::Monospace)
        .cloned()
        .unwrap_or_else(|| egui::FontId::monospace(14.0));
    let mut job = egui::text::LayoutJob::default();
    job.append(
        buffer,
        0.0,
        egui::TextFormat {
            font_id,
            ..Default::default()
        },
    );
    job.wrap.max_width = (key.1 as f32 * 64.0).max(1.0);
    let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
    *cache = Some((key, galley.clone()));
    galley
}

/// Resolve a markdown link destination to something `opener::open`
/// accepts: http(s)/mailto URLs verbatim, other `#anchor`s dropped,
/// absolute paths verbatim, relative paths joined onto the markdown
/// file's directory (fragment stripped; no percent-decoding).
fn resolve_md_link(dest: &str, file_dir: Option<&Path>) -> Option<String> {
    let dest = dest.trim();
    if dest.is_empty() || dest.starts_with('#') {
        return None;
    }
    if dest.starts_with("http://") || dest.starts_with("https://") || dest.starts_with("mailto:") {
        return Some(dest.to_string());
    }
    let path_part = dest.split('#').next().unwrap_or("");
    if path_part.is_empty() {
        return None;
    }
    let path = Path::new(path_part);
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match file_dir {
            Some(dir) => dir.join(path),
            None => path.to_path_buf(),
        }
    };
    Some(resolved.to_string_lossy().into_owned())
}

fn md_rich_text(
    seg: &MdSegment,
    size: Option<f32>,
    force_strong: bool,
    dim_block: bool,
) -> egui::RichText {
    let mut rt = egui::RichText::new(seg.text.as_str());
    if seg.code {
        rt = rt
            .code()
            .background_color(egui::Color32::from_rgb(60, 60, 68));
    }
    if seg.strong || force_strong {
        rt = rt.strong();
    }
    if seg.italics {
        rt = rt.italics();
    }
    if seg.strike {
        rt = rt.strikethrough();
    }
    if seg.link.is_some() {
        rt = rt.color(egui::Color32::from_rgb(120, 170, 255)).underline();
    } else if seg.dim {
        rt = rt.color(egui::Color32::GRAY);
    } else if dim_block {
        rt = rt.weak();
    }
    if let Some(size) = size {
        rt = rt.size(size);
    }
    rt
}

/// Render one inline segment as a label; link segments are clickable
/// and open their resolved destination.
fn show_md_segment(
    ui: &mut egui::Ui,
    seg: &MdSegment,
    size: Option<f32>,
    force_strong: bool,
    dim_block: bool,
) {
    if seg.text.is_empty() {
        return;
    }
    let rt = md_rich_text(seg, size, force_strong, dim_block);
    if let Some(dest) = &seg.link {
        let resp = ui.add(egui::Label::new(rt).sense(egui::Sense::click()));
        if resp.clicked() {
            // Already resolved at build time; re-resolving is a no-op
            // for absolute/http targets and only drops raw anchors.
            if let Some(target) = resolve_md_link(dest, None) {
                let _ = opener::open(target);
            }
        }
    } else {
        ui.label(rt);
    }
}

/// Render collected inline segments as wrapped rows (one
/// `horizontal_wrapped` per row; `break_after` segments end a row).
fn flush_md_segments(
    ui: &mut egui::Ui,
    segments: &[MdSegment],
    size: Option<f32>,
    force_strong: bool,
    dim_block: bool,
) {
    if segments.is_empty() {
        return;
    }
    let mut rows: Vec<Vec<&MdSegment>> = vec![Vec::new()];
    for seg in segments {
        rows.last_mut().expect("row exists").push(seg);
        if seg.break_after {
            rows.push(Vec::new());
        }
    }
    for row in rows {
        if row.iter().all(|seg| seg.text.is_empty()) {
            continue;
        }
        ui.horizontal_wrapped(|ui| {
            // Zero horizontal item spacing: pulldown segment texts
            // already carry their own spaces, so the default item
            // spacing would add a gap before punctuation (", " etc.).
            ui.spacing_mut().item_spacing = egui::vec2(0.0, 2.0);
            for seg in row {
                show_md_segment(ui, seg, size, force_strong, dim_block);
            }
        });
    }
}

/// Pure alias table: markdown fence info token (already lowercased
/// by the caller match) -> syntect file extension. `None` for plain
/// tokens (`text`/`txt`/empty) and for anything not listed (the
/// caller then tries the raw token as a name/extension).
fn md_info_token_extension(token: &str) -> Option<&'static str> {
    Some(match token {
        "rust" => "rs",
        "python" => "py",
        "javascript" | "js" => "js",
        "typescript" | "ts" => "ts",
        "c" => "c",
        "cpp" | "c++" => "cpp",
        "go" => "go",
        "java" => "java",
        "bash" | "sh" | "shell" => "sh",
        "html" => "html",
        "css" => "css",
        "json" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "markdown" | "md" => "md",
        _ => return None,
    })
}

/// First lookup token of a fence info string: split on whitespace
/// AND on `,`/`{`/`}` (so pandoc-style attributes like
/// ```` ```rust,ignore ```` and ```` ```{.rust} ```` resolve via their
/// language token), first non-empty piece, leading `.`s stripped.
fn first_info_token(info: &str) -> &str {
    info.split(|c: char| c.is_whitespace() || c == ',' || c == '{' || c == '}')
        .find(|piece| !piece.is_empty())
        .unwrap_or("")
        .trim_start_matches('.')
}

/// Resolve a fenced-code info string to a syntax: first token of
/// `info` (`first_info_token`), matched case-insensitively by
/// syntax NAME, then via the alias table (`md_info_token_extension`)
/// by extension, then the raw token as an extension / syntect
/// token. Plain tokens (`text`/`txt`/empty) and unknown tokens
/// yield `None` (caller falls back to the plain-text syntax).
fn syntax_for_info_token<'a>(
    syntax_set: &'a syntect::parsing::SyntaxSet,
    info: &str,
) -> Option<&'a syntect::parsing::SyntaxReference> {
    let token = first_info_token(info);
    if token.is_empty() || token.eq_ignore_ascii_case("text") || token.eq_ignore_ascii_case("txt") {
        return None;
    }
    // By name first (syntect names like "Rust", "Python").
    if let Some(found) = syntax_set
        .syntaxes()
        .iter()
        .find(|syntax| syntax.name.eq_ignore_ascii_case(token))
    {
        return Some(found);
    }
    // Alias table -> extension.
    if let Some(ext) = md_info_token_extension(&token.to_ascii_lowercase()) {
        if let Some(found) = syntax_set.find_syntax_by_extension(ext) {
            return Some(found);
        }
    }
    // Raw token as extension, then syntect's own token lookup.
    syntax_set
        .find_syntax_by_extension(token)
        .or_else(|| syntax_set.find_syntax_by_token(token))
}

/// Highlighted layout job for a fenced code block, by info-string
/// token (`syntax_for_info_token`, else the plain-text syntax). Same
/// syntect theme/loop as the edit-mode highlighter, bounded by the
/// caller (line-capped text).
fn build_highlighted_job_for_token(
    text: &str,
    token: &str,
    font_id: &egui::FontId,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    if text.is_empty() {
        return job;
    }
    let syntax_set = reader_syntax_set();
    let theme_set = reader_theme_set();
    let fallback_color = egui::Color32::LIGHT_GRAY;
    let Some(theme) = theme_set
        .themes
        .get("base16-ocean.dark")
        .or_else(|| theme_set.themes.values().next())
    else {
        append_plain_section(&mut job, text, font_id, fallback_color);
        return job;
    };
    let syntax = syntax_for_info_token(syntax_set, token)
        .unwrap_or_else(|| syntax_set.find_syntax_plain_text());
    let mut highlighter = syntect::easy::HighlightLines::new(syntax, theme);
    for line in syntect::util::LinesWithEndings::from(text) {
        match highlighter.highlight_line(line, syntax_set) {
            Ok(ranges) => {
                for (style, piece) in ranges {
                    append_plain_section(
                        &mut job,
                        piece,
                        font_id,
                        syntect_color_to_egui(style.foreground),
                    );
                }
            }
            Err(_) => append_plain_section(
                &mut job,
                line,
                font_id,
                theme
                    .settings
                    .foreground
                    .map(syntect_color_to_egui)
                    .unwrap_or(fallback_color),
            ),
        }
    }
    job
}

/// Render one non-mermaid code block: line-capped highlighted text
/// (pre-truncated to 1,000 lines to bound highlighting cost) plus a
/// dim note when the block was longer. The highlighted `LayoutJob`
/// is memoized in `cache` keyed by a hash of (lang token, truncated
/// text, font), so idle frames reuse it instead of re-running syntect.
fn show_md_code_block(
    ui: &mut egui::Ui,
    raw: &str,
    lang: Option<&str>,
    cache: &mut HashMap<u64, Arc<egui::text::LayoutJob>>,
    order: &mut VecDeque<u64>,
) {
    const MAX_CODE_LINES: usize = 1_000;
    let token = lang.unwrap_or("");
    let total_lines = raw.lines().count();
    let shown: String = raw
        .lines()
        .take(MAX_CODE_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    if shown.is_empty() && total_lines == 0 {
        ui.label(egui::RichText::new("(empty code block)").weak());
        return;
    }
    let font_id = ui
        .style()
        .text_styles
        .get(&egui::TextStyle::Monospace)
        .cloned()
        .unwrap_or_else(|| egui::FontId::monospace(14.0));
    let mut hasher = DefaultHasher::new();
    token.hash(&mut hasher);
    shown.hash(&mut hasher);
    format!("{font_id:?}").hash(&mut hasher);
    let key = hasher.finish();
    let job = if let Some(cached) = cache.get(&key) {
        Arc::clone(cached)
    } else {
        let built = Arc::new(build_highlighted_job_for_token(&shown, token, &font_id));
        cache.insert(key, Arc::clone(&built));
        if !order.contains(&key) {
            order.push_back(key);
        }
        // Evict oldest-inserted past the cap (never clear-all: a
        // document with >64 code blocks keeps its most recent jobs).
        while cache.len() > 64 {
            let Some(victim) = order.pop_front() else {
                break;
            };
            cache.remove(&victim);
        }
        built
    };
    ui.add(egui::Label::new((*job).clone()));
    if total_lines > MAX_CODE_LINES {
        ui.label(
            egui::RichText::new(format!(
                "\u{2026} {} more lines (code preview capped at {MAX_CODE_LINES} lines)",
                total_lines - MAX_CODE_LINES
            ))
            .small()
            .weak(),
        );
    }
}

/// Walking state for the markdown event stream: inline style depths
/// plus the segment sinks (paragraph / heading / table cell). Code
/// blocks and image alt text are handled by the caller loop.
struct MdWalk {
    base_dir: PathBuf,
    strong: i32,
    italics: i32,
    strike: i32,
    link_stack: Vec<Option<String>>,
    para: Vec<MdSegment>,
    heading: Option<(HeadingLevel, Vec<MdSegment>)>,
    in_cell: bool,
    cell: Vec<MdSegment>,
}

impl MdWalk {
    fn new(base_dir: &Path) -> Self {
        Self {
            base_dir: base_dir.to_path_buf(),
            strong: 0,
            italics: 0,
            strike: 0,
            link_stack: Vec::new(),
            para: Vec::new(),
            heading: None,
            in_cell: false,
            cell: Vec::new(),
        }
    }

    fn sink(&mut self) -> &mut Vec<MdSegment> {
        if let Some((_, segs)) = &mut self.heading {
            segs
        } else if self.in_cell {
            &mut self.cell
        } else {
            &mut self.para
        }
    }

    fn push_styled(&mut self, text: String, code: bool) {
        // Resolve now (build time) against the file's directory;
        // unresolvable destinations stay raw (rendered as links,
        // clicking them is a no-op — same as the old render-time path).
        let link = self
            .link_stack
            .last()
            .cloned()
            .flatten()
            .and_then(|dest| resolve_md_link(&dest, Some(&self.base_dir)).or(Some(dest)));
        let (strong, italics, strike) = (self.strong > 0, self.italics > 0, self.strike > 0);
        self.sink().push(MdSegment {
            text,
            strong,
            italics,
            strike,
            code,
            link,
            dim: false,
            break_after: false,
        });
    }

    fn push_plain(&mut self, text: String) {
        self.sink().push(MdSegment::plain(text));
    }
}

fn md_heading_size(level: HeadingLevel) -> f32 {
    match level {
        HeadingLevel::H1 => 26.0,
        HeadingLevel::H2 => 22.0,
        HeadingLevel::H3 => 18.0,
        HeadingLevel::H4 => 16.0,
        HeadingLevel::H5 | HeadingLevel::H6 => 14.0,
    }
}

/// Builder state for the markdown event walk: the old per-frame
/// renderer state, plus block/container accumulators. Output is a
/// flat block list per container; blockquotes nest via `quote_stack`
/// and list items collect inline text plus following blocks.
struct MdListCtx {
    ordered: bool,
    next: u64,
    items: Vec<ListItem>,
}

struct MdBuilder {
    walk: MdWalk,
    in_paragraph: bool,
    blockquote_depth: usize,
    quote_prefix_on_line: bool,
    html_block_depth: i32,
    code_block: Option<(String, String)>,
    image_alt: Option<String>,
    image_depth: i32,
    list_stack: Vec<MdListCtx>,
    /// Lists opened beyond [`MAX_MD_NESTING`] are not pushed onto
    /// `list_stack` (their items flatten into the capped list); this
    /// counts them so their `End(List)` events don't pop a real list.
    list_ignored_depth: usize,
    item_stack: Vec<Option<ListItem>>,
    quote_stack: Vec<Vec<MdBlock>>,
    root: Vec<MdBlock>,
    row_cells: Vec<Vec<InlineSeg>>,
    table_rows: Vec<Vec<Vec<InlineSeg>>>,
    table_header_rows: usize,
    table_overflow: bool,
    table_rows_seen: usize,
}

impl MdBuilder {
    fn new(base_dir: &Path) -> Self {
        Self {
            walk: MdWalk::new(base_dir),
            in_paragraph: false,
            blockquote_depth: 0,
            quote_prefix_on_line: false,
            html_block_depth: 0,
            code_block: None,
            image_alt: None,
            image_depth: 0,
            list_stack: Vec::new(),
            list_ignored_depth: 0,
            item_stack: Vec::new(),
            quote_stack: Vec::new(),
            root: Vec::new(),
            row_cells: Vec::new(),
            table_rows: Vec::new(),
            table_header_rows: 0,
            table_overflow: false,
            table_rows_seen: 0,
        }
    }

    /// Effective quote depth for prefixes: raw depth clamped to
    /// [`MAX_MD_NESTING`], so `"│ ".repeat(..)` is never quadratic in
    /// crafted nesting.
    fn quote_prefix(&self) -> String {
        "\u{2502} ".repeat(self.blockquote_depth.min(MAX_MD_NESTING))
    }

    /// Push a finished block into the current destination: the
    /// deepest open list item first (even inside a blockquote —
    /// the finished list is what the quote wraps at its close),
    /// else the innermost blockquote, else the root. Item-first
    /// applies to EVERY block kind, matching `flush_para`:
    /// quote-first here stranded non-paragraph blocks (fenced
    /// code, nested lists) in the quote's list, ahead of the List
    /// they belong to.
    fn dest_push(&mut self, block: MdBlock) {
        if let Some(item) = self
            .item_stack
            .iter_mut()
            .rev()
            .find_map(|pending| pending.as_mut())
        {
            item.body.push(block);
        } else if let Some(quote) = self.quote_stack.last_mut() {
            quote.push(block);
        } else {
            self.root.push(block);
        }
    }

    /// Move the pending paragraph segments to their block: the open
    /// list item's body (even inside a blockquote — the finished
    /// list is what gets wrapped by the quote at render time), a
    /// standalone `Image` block, or a `Paragraph` block in the
    /// current destination.
    fn flush_para(&mut self, space_after: bool) {
        if self.walk.para.is_empty() {
            return;
        }
        let segs = std::mem::take(&mut self.walk.para);
        if let Some(item) = self
            .item_stack
            .iter_mut()
            .rev()
            .find_map(|pending| pending.as_mut())
        {
            let dim_block = self.blockquote_depth > 0;
            item.body.push(MdBlock::Paragraph {
                segments: segs,
                dim_block,
                space_after: false,
            });
            return;
        }
        if segs.len() == 1 && segs[0].dim {
            let text = segs[0].text.clone();
            let alt = text
                .strip_prefix("[image: ")
                .and_then(|a| a.strip_suffix(']'))
                .unwrap_or("")
                .to_string();
            self.dest_push(MdBlock::Image { alt });
            return;
        }
        let dim_block = self.blockquote_depth > 0;
        self.dest_push(MdBlock::Paragraph {
            segments: segs,
            dim_block,
            space_after,
        });
    }
}

/// Parse markdown `text` into cached blocks (link targets resolve
/// against `base_dir`, the markdown file's parent directory):
/// headings, paragraphs, lists (incl. task markers), blockquotes,
/// tables (capped at 1,000 rows), rules, code blocks, and ```mermaid
/// blocks parsed once into `MdBlock::Mermaid`. Images become dim
/// `[image: alt]` inline segments (or a standalone `Image` block);
/// raw HTML blocks/tags are skipped; footnote definitions render in
/// place. This is the old `show_markdown` walk with every egui call
/// replaced by a block push, so rendering stays identical.
fn build_markdown_blocks(text: &str, base_dir: &Path) -> Vec<MdBlock> {
    const MAX_TABLE_ROWS: usize = 1_000;
    let options =
        MdOptions::ENABLE_TABLES | MdOptions::ENABLE_STRIKETHROUGH | MdOptions::ENABLE_TASKLISTS;
    let parser = Parser::new_ext(text, options);
    let mut b = MdBuilder::new(base_dir);

    for event in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {
                    b.in_paragraph = true;
                    if b.blockquote_depth > 0 && !b.quote_prefix_on_line {
                        let pre = b.quote_prefix();
                        b.walk.push_plain(pre);
                        b.quote_prefix_on_line = true;
                    }
                }
                Tag::Heading { level, .. } => {
                    b.quote_prefix_on_line = false;
                    b.walk.heading = Some((level, Vec::new()));
                    if b.blockquote_depth > 0 {
                        let pre = b.quote_prefix();
                        b.walk.push_plain(pre);
                        b.quote_prefix_on_line = true;
                    }
                }
                Tag::BlockQuote(_) => {
                    b.blockquote_depth += 1;
                    // Beyond the cap the level flattens into the
                    // innermost capped quote: no new container, so
                    // the block tree (and renderer recursion) stays
                    // ≤ MAX_MD_NESTING quotes deep.
                    if b.blockquote_depth <= MAX_MD_NESTING {
                        b.quote_stack.push(Vec::new());
                    }
                }
                Tag::CodeBlock(kind) => {
                    b.quote_prefix_on_line = false;
                    if !b.in_paragraph
                        && b.walk.heading.is_none()
                        && !b.walk.in_cell
                        && !b.walk.para.is_empty()
                    {
                        b.flush_para(false);
                    }
                    let info = match kind {
                        CodeBlockKind::Fenced(info) => info.to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    b.code_block = Some((info, String::new()));
                }
                Tag::HtmlBlock => {
                    b.html_block_depth += 1;
                }
                Tag::List(start) => {
                    if !b.in_paragraph
                        && b.walk.heading.is_none()
                        && !b.walk.in_cell
                        && !b.walk.para.is_empty()
                    {
                        b.flush_para(false);
                    }
                    if b.list_stack.len() >= MAX_MD_NESTING {
                        // Flatten deeper lists into the capped list
                        // (items still render); counted so the
                        // matching End(List) doesn't pop a real list.
                        b.list_ignored_depth += 1;
                    } else {
                        b.list_stack.push(MdListCtx {
                            ordered: start.is_some(),
                            next: start.unwrap_or(1),
                            items: Vec::new(),
                        });
                    }
                }
                Tag::Item => {
                    b.quote_prefix_on_line = false;
                    if b.blockquote_depth > 0 {
                        let pre = b.quote_prefix();
                        b.walk.push_plain(pre);
                        b.quote_prefix_on_line = true;
                    }
                    let depth = b.list_stack.len();
                    let prefix = match b.list_stack.last_mut() {
                        Some(ctx) if ctx.ordered => {
                            let text =
                                format!("{} {}. ", "  ".repeat(depth.saturating_sub(1)), ctx.next);
                            ctx.next += 1;
                            text
                        }
                        Some(_) => {
                            format!("{}\u{2022} ", "  ".repeat(depth.saturating_sub(1)))
                        }
                        None => "\u{2022} ".to_string(),
                    };
                    b.walk.push_plain(prefix);
                    b.item_stack.push(Some(ListItem {
                        indent: depth.saturating_sub(1),
                        body: Vec::new(),
                    }));
                }
                Tag::Table(_) => {
                    b.table_rows_seen = 0;
                    b.table_header_rows = 0;
                    b.table_overflow = false;
                    b.table_rows.clear();
                }
                Tag::TableHead => {
                    b.row_cells.clear();
                }
                Tag::TableRow => {
                    b.row_cells.clear();
                }
                Tag::TableCell => {
                    b.walk.cell.clear();
                    b.walk.in_cell = true;
                }
                Tag::Emphasis => b.walk.italics += 1,
                Tag::Strong => b.walk.strong += 1,
                Tag::Strikethrough => b.walk.strike += 1,
                Tag::Link { dest_url, .. } => {
                    b.walk.link_stack.push(Some(dest_url.to_string()));
                }
                Tag::Image { .. } => {
                    if b.image_depth == 0 {
                        b.image_alt = Some(String::new());
                    }
                    b.image_depth += 1;
                }
                _ => {}
            },
            Event::End(end) => match end {
                TagEnd::Paragraph => {
                    b.in_paragraph = false;
                    b.quote_prefix_on_line = false;
                    if !b.walk.para.is_empty() {
                        let space_after = b.list_stack.is_empty();
                        b.flush_para(space_after);
                    }
                }
                TagEnd::Heading(_) => {
                    if let Some((level, segs)) = b.walk.heading.take() {
                        b.dest_push(MdBlock::Heading {
                            level,
                            segments: segs,
                        });
                    }
                    b.quote_prefix_on_line = false;
                }
                TagEnd::BlockQuote(_) => {
                    let raw_depth = b.blockquote_depth;
                    b.blockquote_depth = b.blockquote_depth.saturating_sub(1);
                    // Flattened levels (> cap) pushed no container:
                    // only pop/wrap when this close matches a push.
                    if raw_depth <= MAX_MD_NESTING {
                        if let Some(blocks) = b.quote_stack.pop() {
                            b.dest_push(MdBlock::BlockQuote { blocks });
                        }
                    }
                }
                TagEnd::CodeBlock => {
                    if let Some((info, raw)) = b.code_block.take() {
                        b.quote_prefix_on_line = false;
                        let token = info.split_whitespace().next().unwrap_or("");
                        if token.eq_ignore_ascii_case("mermaid") {
                            let diagram = crate::mermaid::parse_mermaid(&raw);
                            b.dest_push(MdBlock::Mermaid { text: raw, diagram });
                        } else {
                            b.dest_push(MdBlock::Code {
                                lang: if token.is_empty() {
                                    None
                                } else {
                                    Some(token.to_string())
                                },
                                text: raw,
                            });
                        }
                    }
                }
                TagEnd::HtmlBlock => {
                    b.html_block_depth = b.html_block_depth.saturating_sub(1);
                }
                TagEnd::List(_) => {
                    if b.list_ignored_depth > 0 {
                        b.list_ignored_depth -= 1;
                    } else if let Some(ctx) = b.list_stack.pop() {
                        b.dest_push(MdBlock::List { items: ctx.items });
                    }
                }
                TagEnd::Item => {
                    b.quote_prefix_on_line = false;
                    let tight = if !b.in_paragraph
                        && b.walk.heading.is_none()
                        && !b.walk.in_cell
                        && !b.walk.para.is_empty()
                    {
                        Some(std::mem::take(&mut b.walk.para))
                    } else {
                        None
                    };
                    let item = b.item_stack.pop().flatten();
                    match item {
                        Some(mut item) => {
                            if let Some(segs) = tight {
                                let dim_block = b.blockquote_depth > 0;
                                item.body.push(MdBlock::Paragraph {
                                    segments: segs,
                                    dim_block,
                                    space_after: false,
                                });
                            }
                            if let Some(ctx) = b.list_stack.last_mut() {
                                ctx.items.push(item);
                            }
                        }
                        None => {
                            if let Some(segs) = tight {
                                b.walk.para = segs;
                                b.flush_para(false);
                            }
                        }
                    }
                }
                TagEnd::TableHead | TagEnd::TableRow => {
                    let is_header = matches!(end, TagEnd::TableHead);
                    if b.table_rows_seen >= MAX_TABLE_ROWS {
                        b.table_overflow = true;
                    } else {
                        b.table_rows_seen += 1;
                        let cells = std::mem::take(&mut b.row_cells);
                        if is_header {
                            b.table_header_rows += 1;
                        }
                        b.table_rows.push(cells);
                    }
                    b.row_cells.clear();
                }
                TagEnd::TableCell => {
                    b.walk.in_cell = false;
                    let cell = std::mem::take(&mut b.walk.cell);
                    b.row_cells.push(cell);
                }
                TagEnd::Table => {
                    let rows = std::mem::take(&mut b.table_rows);
                    let header_rows = b.table_header_rows;
                    let overflow = b.table_overflow;
                    b.table_header_rows = 0;
                    b.table_overflow = false;
                    b.dest_push(MdBlock::Table {
                        rows,
                        header_rows,
                        overflow,
                    });
                }
                TagEnd::Emphasis => b.walk.italics = (b.walk.italics - 1).max(0),
                TagEnd::Strong => b.walk.strong = (b.walk.strong - 1).max(0),
                TagEnd::Strikethrough => b.walk.strike = (b.walk.strike - 1).max(0),
                TagEnd::Link => {
                    b.walk.link_stack.pop();
                }
                TagEnd::Image => {
                    b.image_depth = (b.image_depth - 1).max(0);
                    if b.image_depth == 0 {
                        if let Some(alt) = b.image_alt.take() {
                            let alt = alt.trim();
                            let placeholder = if alt.is_empty() {
                                "[image]".to_string()
                            } else {
                                format!("[image: {alt}]")
                            };
                            let mut seg = InlineSeg::plain(placeholder);
                            seg.dim = true;
                            b.walk.sink().push(seg);
                        }
                    }
                }
                _ => {}
            },
            Event::Text(t) => {
                if let Some((_, raw)) = &mut b.code_block {
                    raw.push_str(&t);
                } else if b.html_block_depth > 0 {
                    // Raw HTML block content: skipped.
                } else if let Some(alt) = &mut b.image_alt {
                    alt.push_str(&t);
                } else {
                    b.walk.push_styled(t.to_string(), false);
                }
            }
            Event::Code(t) => {
                if let Some((_, raw)) = &mut b.code_block {
                    raw.push_str(&t);
                } else if let Some(alt) = &mut b.image_alt {
                    alt.push_str(&t);
                } else {
                    b.walk.push_styled(t.to_string(), true);
                }
            }
            Event::InlineMath(t) | Event::DisplayMath(t) => {
                if b.code_block.is_none() && b.html_block_depth == 0 && b.image_alt.is_none() {
                    b.walk.push_styled(t.to_string(), false);
                }
            }
            Event::SoftBreak => {
                if b.code_block.is_none() && b.image_alt.is_none() {
                    b.walk.push_plain(" ".to_string());
                }
            }
            Event::HardBreak => {
                if b.code_block.is_none() && b.image_alt.is_none() {
                    let mut seg = InlineSeg::plain(String::new());
                    seg.break_after = true;
                    b.walk.sink().push(seg);
                }
            }
            Event::Rule => {
                if !b.in_paragraph && b.walk.heading.is_none() && !b.walk.para.is_empty() {
                    b.flush_para(false);
                }
                b.dest_push(MdBlock::Hr);
            }
            Event::TaskListMarker(checked) => {
                if b.code_block.is_none() {
                    b.walk.push_plain(if checked {
                        "[x] ".to_string()
                    } else {
                        "[ ] ".to_string()
                    });
                }
            }
            Event::FootnoteReference(name) => {
                if b.code_block.is_none() {
                    b.walk.push_plain(format!("[{name}]"));
                }
            }
            Event::Html(_) | Event::InlineHtml(_) => {}
        }
    }
    // Leftovers (unbalanced input cannot occur from pulldown, but a
    // trailing tight item / heading flush is cheap insurance).
    if let Some((level, segs)) = b.walk.heading.take() {
        b.dest_push(MdBlock::Heading {
            level,
            segments: segs,
        });
    }
    if !b.walk.para.is_empty() {
        b.flush_para(false);
    }
    b.root
}

/// Render cached markdown blocks into `ui` (the memoized counterpart
/// of the old per-frame `show_markdown` walk: same widgets, styles,
/// spacing and caps). `quote_depth` (>0 inside a blockquote) drives
/// the weak styling and the `│ ` code-bar label.
fn render_markdown_blocks(
    ui: &mut egui::Ui,
    blocks: &[MdBlock],
    code_cache: &mut HashMap<u64, Arc<egui::text::LayoutJob>>,
    code_order: &mut VecDeque<u64>,
    quote_depth: usize,
) {
    const MAX_TABLE_ROWS: usize = 1_000;
    for block in blocks {
        match block {
            MdBlock::Heading { level, segments } => {
                flush_md_segments(
                    ui,
                    segments,
                    Some(md_heading_size(*level)),
                    true,
                    quote_depth > 0,
                );
                ui.add_space(6.0);
            }
            MdBlock::Paragraph {
                segments,
                dim_block,
                space_after,
            } => {
                flush_md_segments(ui, segments, None, false, *dim_block);
                if *space_after {
                    ui.add_space(4.0);
                }
            }
            MdBlock::Code { text, lang } => {
                if quote_depth > 0 {
                    ui.label(
                        egui::RichText::new("\u{2502} ".repeat(quote_depth.min(MAX_MD_NESTING)))
                            .weak(),
                    );
                }
                show_md_code_block(ui, text, lang.as_deref(), code_cache, code_order);
                ui.add_space(4.0);
            }
            MdBlock::Mermaid { text, diagram } => {
                if quote_depth > 0 {
                    ui.label(
                        egui::RichText::new("\u{2502} ".repeat(quote_depth.min(MAX_MD_NESTING)))
                            .weak(),
                    );
                }
                show_mermaid_diagram(ui, diagram, text);
                ui.add_space(4.0);
            }
            MdBlock::List { items } => {
                // Ordered body: the first paragraph carries the
                // bullet prefix; every block renders in source order.
                for item in items {
                    for block in &item.body {
                        render_markdown_blocks(
                            ui,
                            std::slice::from_ref(block),
                            code_cache,
                            code_order,
                            quote_depth,
                        );
                    }
                }
            }
            MdBlock::Table {
                rows,
                header_rows,
                overflow,
            } => {
                for (idx, cells) in rows.iter().enumerate() {
                    let is_header = idx < *header_rows;
                    ui.horizontal_wrapped(|ui| {
                        // Zero horizontal item spacing, as in
                        // `flush_md_segments`: segment texts (and the
                        // " · " separator below) carry their own spaces.
                        ui.spacing_mut().item_spacing = egui::vec2(0.0, 2.0);
                        for (cell_idx, cell_segs) in cells.iter().enumerate() {
                            if cell_idx > 0 {
                                ui.label(egui::RichText::new(" \u{00b7} ").weak());
                            }
                            if cell_segs.is_empty() {
                                ui.label(" ");
                            } else {
                                for seg in cell_segs {
                                    show_md_segment(ui, seg, None, is_header, false);
                                }
                            }
                        }
                    });
                }
                if *overflow {
                    ui.label(
                        egui::RichText::new(format!(
                            "\u{2026} (table preview capped at {MAX_TABLE_ROWS} rows)"
                        ))
                        .small()
                        .weak(),
                    );
                }
            }
            MdBlock::BlockQuote { blocks } => {
                render_markdown_blocks(ui, blocks, code_cache, code_order, quote_depth + 1);
            }
            MdBlock::Hr => {
                ui.separator();
                ui.add_space(2.0);
            }
            MdBlock::Image { alt } => {
                let placeholder = if alt.is_empty() {
                    "[image]".to_string()
                } else {
                    format!("[image: {alt}]")
                };
                let mut seg = InlineSeg::plain(placeholder);
                seg.dim = true;
                flush_md_segments(ui, std::slice::from_ref(&seg), None, false, quote_depth > 0);
                ui.add_space(4.0);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Mermaid drawing
//
// `show_mermaid_diagram` lays each supported diagram kind out in its
// own unit space, then scales it down (never up) to the available
// width and paints with the egui painter. It serves both the
// Mermaid reader state and ```mermaid blocks in markdown preview.
// ---------------------------------------------------------------------------

const MERMAID_NODE_FILL: egui::Color32 = egui::Color32::from_rgb(38, 42, 52);
const MERMAID_EDGE_COLOR: egui::Color32 = egui::Color32::from_rgb(170, 175, 185);
const MERMAID_TEXT_COLOR: egui::Color32 = egui::Color32::from_rgb(232, 232, 238);

/// Scale/offset mapping layout units to screen points for one
/// diagram allocation.
#[derive(Clone, Copy)]
struct DiagramScale {
    origin: egui::Pos2,
    scale: f32,
}

impl DiagramScale {
    fn pt(&self, x: f32, y: f32) -> egui::Pos2 {
        egui::pos2(
            self.origin.x + x * self.scale,
            self.origin.y + y * self.scale,
        )
    }

    fn stroke(&self, width: f32, color: egui::Color32) -> egui::Stroke {
        egui::Stroke {
            width: (width * self.scale).max(1.0),
            color,
        }
    }

    fn corner(&self, radius: f32) -> egui::CornerRadius {
        egui::CornerRadius::same(((radius * self.scale).max(0.0)) as u8)
    }
}

/// Allocate `total_w x total_h` (layout units) scaled down to the
/// available width (scale capped at 1.0 — never upscale). Returns
/// the rect plus the mapping; `None` for a degenerate total width.
fn allocate_diagram(
    ui: &mut egui::Ui,
    total_w: f32,
    total_h: f32,
) -> Option<(egui::Rect, DiagramScale)> {
    if total_w <= 0.0 || total_h <= 0.0 {
        return None;
    }
    let avail_w = ui.available_width().max(1.0);
    let scale = (avail_w / total_w).min(1.0);
    let size = egui::vec2(total_w * scale, total_h * scale);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    Some((
        rect,
        DiagramScale {
            origin: rect.min,
            scale,
        },
    ))
}

/// Lay out `text` (optionally wrapped to `wrap_width` screen px).
fn diagram_galley(
    ui: &mut egui::Ui,
    text: &str,
    size: f32,
    color: egui::Color32,
    wrap_width: Option<f32>,
) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::default();
    job.append(
        text,
        0.0,
        egui::TextFormat {
            font_id: egui::FontId::proportional(size),
            color,
            ..Default::default()
        },
    );
    if let Some(wrap_width) = wrap_width {
        job.wrap.max_width = wrap_width;
    }
    ui.fonts_mut(|fonts| fonts.layout_job(job))
}

/// Draw `text` centered on `center` (may overflow its box visibly).
fn draw_centered_text(
    painter: &egui::Painter,
    ui: &mut egui::Ui,
    center: egui::Pos2,
    text: &str,
    size: f32,
    color: egui::Color32,
    wrap_width: Option<f32>,
) {
    let galley = diagram_galley(ui, text, size, color, wrap_width);
    let pos = center - galley.size() / 2.0;
    painter.galley(pos, galley, color);
}

/// Stroke a polyline; when `dashed`, walk the segments emitting
/// 6px screen-space dashes with 4px gaps along the whole path.
fn stroke_polyline(
    painter: &egui::Painter,
    points: &[egui::Pos2],
    stroke: egui::Stroke,
    dashed: bool,
) {
    if points.len() < 2 {
        return;
    }
    if !dashed {
        painter.add(egui::Shape::line(points.to_vec(), stroke));
        return;
    }
    const DASH: f32 = 6.0;
    const GAP: f32 = 4.0;
    let mut drawing = true;
    let mut left_in_phase = DASH;
    for pair in points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let seg_len = a.distance(b);
        if seg_len <= f32::EPSILON {
            continue;
        }
        let mut t = 0.0f32;
        while t < seg_len {
            let step = left_in_phase.min(seg_len - t);
            if drawing && step > 0.0 {
                let start = a.lerp(b, t / seg_len);
                let end = a.lerp(b, (t + step) / seg_len);
                painter.line_segment([start, end], stroke);
            }
            t += step;
            left_in_phase -= step;
            if left_in_phase <= f32::EPSILON {
                drawing = !drawing;
                left_in_phase = if drawing { DASH } else { GAP };
            }
        }
    }
}

/// Filled triangle arrowhead at `tip`, pointing away from `from`
/// (size in screen px).
fn draw_arrowhead(
    painter: &egui::Painter,
    tip: egui::Pos2,
    from: egui::Pos2,
    color: egui::Color32,
    size: f32,
) {
    let dir = tip - from;
    let len = dir.length();
    if len <= f32::EPSILON {
        return;
    }
    let unit = dir / len;
    let perp = egui::vec2(-unit.y, unit.x);
    let base = tip - unit * size;
    let wing = size * 0.45;
    painter.add(egui::Shape::convex_polygon(
        vec![tip, base + perp * wing, base - perp * wing],
        color,
        egui::Stroke::NONE,
    ));
}

/// Midpoint of a polyline BY LENGTH: walk the segments
/// accumulating length and interpolate the point (and its segment)
/// at half the total length. For a 2-point straight edge that is
/// the midpoint; for an elbow it lands mid-longest-segment instead
/// of on a vertex. `None` for fewer than 2 points; a zero-length
/// polyline yields its first point.
fn polyline_midpoint(points: &[(f32, f32)]) -> Option<(f32, f32)> {
    let first = *points.first()?;
    if points.len() < 2 {
        return None;
    }
    let mut total = 0.0f32;
    for pair in points.windows(2) {
        let (ax, ay) = pair[0];
        let (bx, by) = pair[1];
        total += ((bx - ax).powi(2) + (by - ay).powi(2)).sqrt();
    }
    if total <= 0.0 {
        return Some(first);
    }
    let mut remaining = total / 2.0;
    for pair in points.windows(2) {
        let (ax, ay) = pair[0];
        let (bx, by) = pair[1];
        let seg_len = ((bx - ax).powi(2) + (by - ay).powi(2)).sqrt();
        if remaining <= seg_len {
            let t = if seg_len > 0.0 {
                remaining / seg_len
            } else {
                0.0
            };
            return Some((ax + (bx - ax) * t, ay + (by - ay) * t));
        }
        remaining -= seg_len;
    }
    Some(*points.last().expect("at least two points"))
}

fn draw_flowchart(ui: &mut egui::Ui, g: &crate::mermaid::Flowchart) {
    use crate::mermaid::MermaidShape;
    let (placed, edges, (total_w, total_h)) =
        crate::mermaid::layout_flowchart(g, 150.0, 40.0, 36.0, 18.0);
    if placed.is_empty() {
        ui.label(egui::RichText::new("(no nodes)").weak());
        return;
    }
    let Some((rect, sc)) = allocate_diagram(ui, total_w, total_h) else {
        return;
    };
    let painter = ui.painter_at(rect);
    let edge_stroke = sc.stroke(1.5, MERMAID_EDGE_COLOR);
    // Edges first so node fills cover the edge entry/exit ends.
    for edge in &edges {
        let pts: Vec<egui::Pos2> = edge.points.iter().map(|&(x, y)| sc.pt(x, y)).collect();
        stroke_polyline(&painter, &pts, edge_stroke, edge.dashed);
        if edge.arrow && pts.len() >= 2 {
            let n = pts.len();
            draw_arrowhead(
                &painter,
                pts[n - 1],
                pts[n - 2],
                MERMAID_EDGE_COLOR,
                (9.0 * sc.scale).max(4.0),
            );
        }
    }
    let stroke = sc.stroke(1.0, egui::Color32::LIGHT_GRAY);
    for (node, shape) in placed.iter().zip(g.nodes.iter()) {
        let rect = egui::Rect::from_min_max(
            sc.pt(node.x, node.y),
            sc.pt(node.x + node.w, node.y + node.h),
        );
        match shape.shape {
            MermaidShape::Rect => {
                painter.add(egui::Shape::rect_filled(
                    rect,
                    egui::CornerRadius::same(0),
                    MERMAID_NODE_FILL,
                ));
                painter.add(egui::Shape::rect_stroke(
                    rect,
                    egui::CornerRadius::same(0),
                    stroke,
                    egui::StrokeKind::Inside,
                ));
            }
            MermaidShape::Rounded => {
                painter.add(egui::Shape::rect_filled(
                    rect,
                    sc.corner(10.0),
                    MERMAID_NODE_FILL,
                ));
                painter.add(egui::Shape::rect_stroke(
                    rect,
                    sc.corner(10.0),
                    stroke,
                    egui::StrokeKind::Inside,
                ));
            }
            MermaidShape::Stadium => {
                let radius = sc.corner(node.h / 2.0);
                painter.add(egui::Shape::rect_filled(rect, radius, MERMAID_NODE_FILL));
                painter.add(egui::Shape::rect_stroke(
                    rect,
                    radius,
                    stroke,
                    egui::StrokeKind::Inside,
                ));
            }
            MermaidShape::Circle => {
                let radii = egui::vec2(rect.width() / 2.0, rect.height() / 2.0);
                painter.add(egui::Shape::ellipse_filled(
                    rect.center(),
                    radii,
                    MERMAID_NODE_FILL,
                ));
                painter.add(egui::Shape::ellipse_stroke(rect.center(), radii, stroke));
            }
            MermaidShape::Diamond => {
                let c = rect.center();
                let pts = vec![
                    egui::pos2(c.x, rect.top()),
                    egui::pos2(rect.right(), c.y),
                    egui::pos2(c.x, rect.bottom()),
                    egui::pos2(rect.left(), c.y),
                ];
                painter.add(egui::Shape::convex_polygon(pts, MERMAID_NODE_FILL, stroke));
            }
        }
        if !shape.label.is_empty() {
            draw_centered_text(
                &painter,
                ui,
                rect.center(),
                &shape.label,
                13.0 * sc.scale,
                MERMAID_TEXT_COLOR,
                Some(((node.w - 16.0) * sc.scale).max(10.0)),
            );
        }
    }
    // Edge labels LAST, on top of node fills: a long label chip at
    // the elbow can extend over a neighboring node, and drawing it
    // before the nodes would let the node fill cover it.
    for edge in &edges {
        if let Some(label) = &edge.label {
            if !label.is_empty() {
                // Anchor by polyline length, not by vertex index: a
                // middle vertex can sit on a node corner (diamond
                // vertex) or behind a node, while the length
                // midpoint lands mid-segment and stays visible.
                let Some((mx, my)) = polyline_midpoint(&edge.points) else {
                    continue;
                };
                let mid = sc.pt(mx, my);
                let size = 11.0 * sc.scale;
                let galley = diagram_galley(ui, label, size, MERMAID_TEXT_COLOR, None);
                let bg = egui::Rect::from_center_size(mid, galley.size() + egui::vec2(8.0, 4.0));
                painter.rect_filled(
                    bg,
                    egui::CornerRadius::same(3),
                    egui::Color32::from_rgba_unmultiplied(24, 24, 28, 220),
                );
                painter.galley(mid - galley.size() / 2.0, galley, MERMAID_TEXT_COLOR);
            }
        }
    }
}

fn draw_sequence(ui: &mut egui::Ui, d: &crate::mermaid::SequenceDiagram) {
    if d.participants.is_empty() {
        ui.label(egui::RichText::new("(no participants)").weak());
        return;
    }
    const GAP: f32 = 44.0;
    const MARGIN: f32 = 12.0;
    const HEADER_H: f32 = 36.0;
    const ROW_H: f32 = 36.0;
    // Uniform header width from the longest label estimate.
    let box_w = d
        .participants
        .iter()
        .map(|p| (p.label.chars().count() as f32 * 8.0 + 32.0).clamp(120.0, 240.0))
        .fold(0.0f32, f32::max);
    let n = d.participants.len();
    let self_loop_extra = if d.messages.iter().any(|m| m.from == m.to) {
        70.0
    } else {
        0.0
    };
    let total_w =
        MARGIN * 2.0 + n as f32 * box_w + (n as f32 - 1.0).max(0.0) * GAP + self_loop_extra;
    let header_bottom = MARGIN + HEADER_H;
    let note_rows = d
        .notes
        .iter()
        .map(|note| note.message_index + 1)
        .max()
        .unwrap_or(0);
    let rows = d.messages.len().max(note_rows);
    let total_h = if rows == 0 {
        header_bottom + 24.0
    } else {
        header_bottom + 24.0 + rows as f32 * ROW_H + 16.0
    };
    let Some((rect, sc)) = allocate_diagram(ui, total_w, total_h) else {
        return;
    };
    let painter = ui.painter_at(rect);
    let center_x = |i: usize| MARGIN + i as f32 * (box_w + GAP) + box_w / 2.0;
    let msg_y = |idx: usize| header_bottom + 24.0 + idx as f32 * ROW_H;
    let lifeline_bottom = total_h - 8.0;

    // Lifelines (dashed, full height inside the diagram).
    let life_stroke = sc.stroke(1.0, egui::Color32::GRAY);
    for i in 0..n {
        stroke_polyline(
            &painter,
            &[
                sc.pt(center_x(i), header_bottom),
                sc.pt(center_x(i), lifeline_bottom),
            ],
            life_stroke,
            true,
        );
    }
    // Participant headers.
    let stroke = sc.stroke(1.0, egui::Color32::LIGHT_GRAY);
    for (i, participant) in d.participants.iter().enumerate() {
        let rect = egui::Rect::from_min_max(
            sc.pt(center_x(i) - box_w / 2.0, MARGIN),
            sc.pt(center_x(i) + box_w / 2.0, header_bottom),
        );
        painter.add(egui::Shape::rect_filled(
            rect,
            sc.corner(8.0),
            MERMAID_NODE_FILL,
        ));
        painter.add(egui::Shape::rect_stroke(
            rect,
            sc.corner(8.0),
            stroke,
            egui::StrokeKind::Inside,
        ));
        draw_centered_text(
            &painter,
            ui,
            rect.center(),
            &participant.label,
            13.0 * sc.scale,
            MERMAID_TEXT_COLOR,
            Some((box_w - 12.0) * sc.scale),
        );
    }
    // Notes (under messages): centered on the target lifeline at
    // their recorded message row.
    for note in &d.notes {
        if note.target >= n {
            continue;
        }
        let center = sc.pt(center_x(note.target), msg_y(note.message_index));
        let note_w = 220.0 * sc.scale;
        let galley = diagram_galley(
            ui,
            &note.text,
            12.0 * sc.scale,
            MERMAID_TEXT_COLOR,
            Some((note_w - 16.0 * sc.scale).max(10.0)),
        );
        let size = egui::vec2(note_w, galley.size().y + 12.0 * sc.scale);
        let rect = egui::Rect::from_center_size(center, size);
        painter.add(egui::Shape::rect_filled(
            rect,
            sc.corner(6.0),
            egui::Color32::from_rgb(90, 80, 30),
        ));
        painter.galley(center - galley.size() / 2.0, galley, MERMAID_TEXT_COLOR);
    }
    // Messages.
    let msg_stroke = |dashed: bool| {
        sc.stroke(
            1.5,
            if dashed {
                egui::Color32::from_rgb(190, 170, 90)
            } else {
                MERMAID_EDGE_COLOR
            },
        )
    };
    for (idx, msg) in d.messages.iter().enumerate() {
        if msg.from >= n || msg.to >= n {
            continue;
        }
        let y = msg_y(idx);
        let x1 = center_x(msg.from);
        let x2 = center_x(msg.to);
        let text_size = 12.0 * sc.scale;
        if msg.from == msg.to {
            // Self-message: small loop to the right, arrow back into
            // the lifeline; text above the loop.
            let pts = vec![
                sc.pt(x1, y),
                sc.pt(x1 + 56.0, y),
                sc.pt(x1 + 56.0, y - 16.0),
                sc.pt(x1, y - 16.0),
            ];
            stroke_polyline(&painter, &pts, msg_stroke(msg.dashed), msg.dashed);
            if msg.arrow_head {
                draw_arrowhead(
                    &painter,
                    pts[3],
                    pts[2],
                    MERMAID_EDGE_COLOR,
                    (9.0 * sc.scale).max(4.0),
                );
            }
            if !msg.text.is_empty() {
                draw_centered_text(
                    &painter,
                    ui,
                    sc.pt(x1 + 28.0, y - 24.0),
                    &msg.text,
                    text_size,
                    MERMAID_TEXT_COLOR,
                    None,
                );
            }
            continue;
        }
        let a = sc.pt(x1, y);
        let b = sc.pt(x2, y);
        stroke_polyline(&painter, &[a, b], msg_stroke(msg.dashed), msg.dashed);
        if msg.arrow_head {
            draw_arrowhead(
                &painter,
                b,
                a,
                MERMAID_EDGE_COLOR,
                (9.0 * sc.scale).max(4.0),
            );
        }
        if !msg.text.is_empty() {
            let mid = sc.pt((x1 + x2) / 2.0, y - 10.0);
            draw_centered_text(
                &painter,
                ui,
                mid,
                &msg.text,
                text_size,
                MERMAID_TEXT_COLOR,
                None,
            );
        }
    }
}

fn draw_gitgraph(ui: &mut egui::Ui, events: &[crate::mermaid::GitEvent]) {
    use crate::mermaid::GitEventKind;
    let layout = crate::mermaid::layout_gitgraph(events);
    if layout.points.is_empty() {
        ui.label(egui::RichText::new("(no commits)").weak());
        return;
    }
    const LANE_W: f32 = 56.0;
    const MARGIN_X: f32 = 16.0;
    const ROW_H: f32 = 36.0;
    const TOP: f32 = 44.0;
    let lane_x = |lane: usize| MARGIN_X + lane as f32 * LANE_W;
    let point_y = |seq: usize| TOP + seq as f32 * ROW_H;
    let max_seq = layout.points.iter().map(|p| p.seq).max().unwrap_or(0);
    let total_w = MARGIN_X + layout.lanes.len() as f32 * LANE_W + 130.0;
    let total_h = point_y(max_seq) + 36.0;
    let Some((rect, sc)) = allocate_diagram(ui, total_w, total_h) else {
        return;
    };
    let painter = ui.painter_at(rect);
    // Lane names above the first point row.
    for (idx, name) in layout.lanes.iter().enumerate() {
        draw_centered_text(
            &painter,
            ui,
            sc.pt(lane_x(idx), 20.0),
            name,
            11.0 * sc.scale,
            egui::Color32::GRAY,
            None,
        );
    }
    let lane_stroke = sc.stroke(1.5, egui::Color32::from_rgb(150, 155, 165));
    let merge_stroke = sc.stroke(1.5, egui::Color32::from_rgb(230, 140, 60));
    // Latest drawn point (layout units) per lane.
    let mut last: Vec<Option<(f32, f32)>> = vec![None; layout.lanes.len()];
    for point in &layout.points {
        let p = (lane_x(point.lane), point_y(point.seq));
        // Vertical continuation on the same lane.
        if let Some(prev) = last[point.lane] {
            stroke_polyline(
                &painter,
                &[sc.pt(prev.0, prev.1), sc.pt(p.0, p.1)],
                lane_stroke,
                false,
            );
        }
        // Merge elbow from the source lane's latest point.
        if point.kind == GitEventKind::Merge {
            if let Some(src_lane) = point.from_lane {
                if let Some(src) = last.get(src_lane).copied().flatten() {
                    stroke_polyline(
                        &painter,
                        &[sc.pt(src.0, src.1), sc.pt(src.0, p.1), sc.pt(p.0, p.1)],
                        merge_stroke,
                        false,
                    );
                }
            }
        }
        let center = sc.pt(p.0, p.1);
        let radius = (6.0 * sc.scale).max(2.0);
        match point.kind {
            GitEventKind::Commit => {
                painter.add(egui::Shape::circle_filled(
                    center,
                    radius,
                    egui::Color32::from_rgb(205, 208, 218),
                ));
            }
            GitEventKind::Merge => {
                painter.add(egui::Shape::circle_filled(
                    center,
                    radius,
                    egui::Color32::from_rgb(230, 140, 60),
                ));
            }
            GitEventKind::Tag => {
                // Flag: pole up from the point, small rect on top.
                let flag_size = egui::vec2(16.0, 10.0) * sc.scale;
                let flag_bottom = center.y - 14.0 * sc.scale;
                painter.line_segment([center, egui::pos2(center.x, flag_bottom)], merge_stroke);
                let flag_rect = egui::Rect::from_min_size(
                    egui::pos2(center.x, flag_bottom - flag_size.y),
                    flag_size,
                );
                painter.add(egui::Shape::rect_filled(
                    flag_rect,
                    egui::CornerRadius::same(2),
                    egui::Color32::from_rgb(230, 140, 60),
                ));
                painter.add(egui::Shape::circle_filled(
                    center,
                    radius,
                    egui::Color32::from_rgb(205, 208, 218),
                ));
            }
        }
        if !point.label.is_empty() {
            let label_color = MERMAID_TEXT_COLOR;
            let label_size = 12.0 * sc.scale;
            if point.kind == GitEventKind::Tag {
                // Above the point/flag.
                draw_centered_text(
                    &painter,
                    ui,
                    sc.pt(p.0 + 8.0, p.1 - 34.0),
                    &point.label,
                    label_size,
                    label_color,
                    None,
                );
            } else {
                let galley = diagram_galley(ui, &point.label, label_size, label_color, None);
                let pos = egui::pos2(
                    center.x + radius + 6.0 * sc.scale,
                    center.y - galley.size().y / 2.0,
                );
                painter.galley(pos, galley, label_color);
            }
        }
        if point.lane < last.len() {
            last[point.lane] = Some(p);
        }
    }
}

/// Clamp a pie label's anchor (its center) so a label of
/// `label_size` centered there stays inside `rect` (2px margin).
/// A label larger than the rect on an axis centers on that axis
/// (overflow is then unavoidable, but it stays centered on screen
/// rather than pushed off one edge).
fn clamp_pie_label_pos(pos: egui::Pos2, rect: egui::Rect, label_size: egui::Vec2) -> egui::Pos2 {
    fn clamp_axis(v: f32, min: f32, max: f32, half: f32, center: f32) -> f32 {
        let lo = min + half + 2.0;
        let hi = max - half - 2.0;
        if lo <= hi {
            v.clamp(lo, hi)
        } else {
            center
        }
    }
    egui::pos2(
        clamp_axis(
            pos.x,
            rect.min.x,
            rect.max.x,
            label_size.x / 2.0,
            rect.center().x,
        ),
        clamp_axis(
            pos.y,
            rect.min.y,
            rect.max.y,
            label_size.y / 2.0,
            rect.center().y,
        ),
    )
}

fn draw_pie(ui: &mut egui::Ui, d: &crate::mermaid::PieDiagram) {
    const PALETTE: [egui::Color32; 8] = [
        egui::Color32::from_rgb(96, 140, 190),
        egui::Color32::from_rgb(190, 120, 80),
        egui::Color32::from_rgb(110, 170, 110),
        egui::Color32::from_rgb(180, 160, 80),
        egui::Color32::from_rgb(150, 110, 180),
        egui::Color32::from_rgb(90, 170, 170),
        egui::Color32::from_rgb(190, 100, 130),
        egui::Color32::from_rgb(130, 140, 150),
    ];
    let avail_w = ui.available_width().max(1.0);
    // Never wider than the allocation: at tiny widths the pie
    // shrinks with the window instead of overflowing the rect.
    let diameter = avail_w.clamp(0.0, 320.0);
    let radius = diameter / 2.0;
    let title_h = if d.title.is_some() { 28.0 } else { 0.0 };
    let total_h = title_h + diameter + 44.0;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(avail_w, total_h), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    let center = egui::pos2(
        rect.min.x + avail_w / 2.0,
        rect.min.y + title_h + radius + 12.0,
    );
    if let Some(title) = &d.title {
        if !title.is_empty() {
            draw_centered_text(
                &painter,
                ui,
                egui::pos2(center.x, rect.min.y + 14.0),
                title,
                15.0,
                MERMAID_TEXT_COLOR,
                Some((avail_w - 16.0).max(10.0)),
            );
        }
    }
    let total: f64 = d.slices.iter().map(|s| s.value.max(0.0)).sum();
    if total <= 0.0 {
        painter.add(egui::Shape::circle_stroke(
            center,
            radius,
            egui::Stroke {
                width: 1.5,
                color: egui::Color32::GRAY,
            },
        ));
        let galley = diagram_galley(ui, "(no data)", 13.0, egui::Color32::GRAY, None);
        let anchor = clamp_pie_label_pos(center, rect, galley.size());
        painter.galley(anchor - galley.size() / 2.0, galley, egui::Color32::GRAY);
        return;
    }
    let mut angle = -std::f32::consts::FRAC_PI_2;
    for (idx, slice) in d.slices.iter().enumerate() {
        if slice.value <= 0.0 {
            continue;
        }
        let sweep = (slice.value / total) as f32 * std::f32::consts::TAU;
        let color = PALETTE[idx % PALETTE.len()];
        // Fan of triangles from the center along the arc.
        let steps = ((sweep / std::f32::consts::TAU) * 48.0).ceil().max(2.0) as usize;
        let arc_point =
            |a: f32| egui::pos2(center.x + radius * a.cos(), center.y + radius * a.sin());
        for step in 0..steps {
            let a0 = angle + sweep * step as f32 / steps as f32;
            let a1 = angle + sweep * (step + 1) as f32 / steps as f32;
            painter.add(egui::Shape::convex_polygon(
                vec![center, arc_point(a0), arc_point(a1)],
                color,
                egui::Stroke::NONE,
            ));
        }
        let mid_angle = angle + sweep / 2.0;
        let label_pos = egui::pos2(
            center.x + (radius + 18.0) * mid_angle.cos(),
            center.y + (radius + 18.0) * mid_angle.sin(),
        );
        let percent = slice.value / total * 100.0;
        let text = format!("{} {percent:.0}%", slice.label);
        let galley = diagram_galley(ui, &text, 12.0, MERMAID_TEXT_COLOR, None);
        let anchor = clamp_pie_label_pos(label_pos, rect, galley.size());
        painter.galley(anchor - galley.size() / 2.0, galley, MERMAID_TEXT_COLOR);
        angle += sweep;
    }
}

/// First `max_lines` lines of `source` (plus whether more remain),
/// for the unsupported-diagram fallback dump.
fn capped_source(source: &str, max_lines: usize) -> (String, bool) {
    let total = source.lines().count();
    let capped = source
        .lines()
        .take(max_lines)
        .collect::<Vec<_>>()
        .join("\n");
    (capped, total > max_lines)
}

/// Draw a parsed mermaid diagram: flowchart/sequence/gitGraph/pie
/// per their layout helpers; anything else gets a bordered notice
/// plus the raw source (`source_for_fallback`, capped at 200 lines).
fn show_mermaid_diagram(
    ui: &mut egui::Ui,
    diagram: &crate::mermaid::Diagram,
    source_for_fallback: &str,
) {
    use crate::mermaid::Diagram;
    match diagram {
        Diagram::Flowchart(g) => draw_flowchart(ui, g),
        Diagram::Sequence(d) => draw_sequence(ui, d),
        Diagram::GitGraph(events) => draw_gitgraph(ui, events),
        Diagram::Pie(d) => draw_pie(ui, d),
        Diagram::Unsupported { kind } => {
            ui.label(
                egui::RichText::new(format!("Diagram type not supported here: {kind}"))
                    .strong()
                    .color(egui::Color32::GRAY),
            );
            let (capped, more) = capped_source(source_for_fallback, 200);
            if !capped.is_empty() {
                ui.label(egui::RichText::new(capped).monospace().small().weak());
            }
            if more {
                ui.label(
                    egui::RichText::new("\u{2026} (source truncated)")
                        .small()
                        .weak(),
                );
            }
        }
    }
}

/// `original` scaled to fit inside `available`, preserving aspect ratio.
fn fit_size(original: egui::Vec2, available: egui::Vec2) -> egui::Vec2 {
    if original.x <= 0.0 || original.y <= 0.0 {
        return egui::Vec2::ZERO;
    }
    let available = egui::vec2(available.x.max(1.0), available.y.max(1.0));
    let scale = (available.x / original.x).min(available.y / original.y);
    original * scale
}

/// Default Reader window size for a `screen`-sized display: width
/// is `clamp(screen_w * 0.68, 560, 980)` (spreadsheets:
/// `min(screen_w * 0.88, 1180)`) and height is
/// `clamp(screen_h * 0.78, 420, 760)`, never exceeding the screen
/// minus 24px margins on each side. Pure helper behind the Reader
/// window's `default_size` (first open only; the window stays
/// freely resizable/movable afterwards).
fn reader_window_size(screen: egui::Vec2, wide: bool) -> egui::Vec2 {
    let screen = egui::vec2(
        if screen.x.is_finite() && screen.x > 0.0 {
            screen.x
        } else {
            800.0
        },
        if screen.y.is_finite() && screen.y > 0.0 {
            screen.y
        } else {
            600.0
        },
    );
    // 160px floor: on tiny screens the 24px margins win over a large
    // minimum window (the clamp() ranges above stay constant-ordered,
    // so they cannot panic; the margin cap is applied via .min()).
    let max_w = (screen.x - 48.0).max(160.0);
    let max_h = (screen.y - 48.0).max(160.0);
    egui::vec2(
        if wide {
            (screen.x * 0.88).min(1180.0)
        } else {
            (screen.x * 0.68).clamp(560.0, 980.0)
        }
        .min(max_w),
        (screen.y * 0.78).clamp(420.0, 760.0).min(max_h),
    )
}

/// Top-left corner that centers a `size` window on a `screen`-sized
/// display, clamped so the corner stays at least 12px from the
/// screen edges. Pure helper behind the Reader window's
/// `default_pos`. Non-finite/degenerate screens fall back to the
/// same 800x600 the size helper uses.
fn reader_window_pos(screen: egui::Vec2, size: egui::Vec2) -> egui::Pos2 {
    let screen_x = if screen.x.is_finite() && screen.x > 0.0 {
        screen.x
    } else {
        800.0
    };
    let screen_y = if screen.y.is_finite() && screen.y > 0.0 {
        screen.y
    } else {
        600.0
    };
    let size_x = if size.x.is_finite() && size.x > 0.0 {
        size.x
    } else {
        0.0
    };
    let size_y = if size.y.is_finite() && size.y > 0.0 {
        size.y
    } else {
        0.0
    };
    egui::pos2(
        ((screen_x - size_x) / 2.0).max(12.0),
        ((screen_y - size_y) / 2.0).max(12.0),
    )
}

/// PDF page display size: the page fitted into `available` (both
/// axes), preserving aspect, upscaling by at most 1.5x for small
/// pages. Non-finite/non-positive available axes (an unbounded
/// scroll viewport) fall back to the page's own size on that axis,
/// so the other axis alone drives the scale instead of producing
/// an infinite size. Callers pass the content viewport size (for a
/// page inside a ScrollArea: the inner width, which excludes the
/// reserved scrollbar gutter), so a width-driven page fits exactly
/// instead of running under the scrollbar.
fn pdf_page_fit_size(page: egui::Vec2, available: egui::Vec2) -> egui::Vec2 {
    if page.x <= 0.0 || page.y <= 0.0 || !page.x.is_finite() || !page.y.is_finite() {
        return egui::Vec2::ZERO;
    }
    let available = egui::vec2(
        if available.x.is_finite() && available.x > 0.0 {
            available.x
        } else {
            page.x
        },
        if available.y.is_finite() && available.y > 0.0 {
            available.y
        } else {
            page.y
        },
    );
    let scale = (available.x / page.x)
        .min(available.y / page.y)
        .min(1.5_f32);
    page * scale
}

/// Parses a typed PDF page number, clamped into `1..=pages`.
/// Non-numeric or empty input (and a page-less document) yields
/// `None` (no jump).
fn parse_pdf_page_jump(draft: &str, pages: u32) -> Option<u32> {
    if pages == 0 {
        return None;
    }
    let parsed: u32 = draft.trim().parse().ok()?;
    Some(parsed.clamp(1, pages))
}

fn path_exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// A name is accepted when its trimmed form is non-empty, contains no
/// `/`, and is not `.` or `..`.
fn is_valid_name(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty() && !name.contains('/') && name != "." && name != ".."
}

fn entry_type_label(entry: &Entry) -> String {
    if entry.is_dir {
        return "Folder".to_string();
    }
    entry
        .path
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| !ext.is_empty())
        .map(|ext| ext.to_ascii_uppercase())
        .unwrap_or_else(|| "File".to_string())
}

fn count_dir_entries(path: &Path) -> Option<usize> {
    std::fs::read_dir(path)
        .ok()
        .map(|read_dir| read_dir.count())
}

fn expand_tilde(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if text == "~" {
        home_dir()
    } else if let Some(rest) = text.strip_prefix("~/") {
        home_dir().join(rest)
    } else {
        path
    }
}

fn badge(entry: &Entry) -> String {
    badge_for_path(&entry.path, entry.is_dir)
}

/// Truncate `text` to at most `max_chars` chars (char-count based,
/// never splitting a char): unchanged when it already fits, else
/// the first `max_chars - 1` chars plus a single `\u{2026}` ellipsis
/// (so the result is exactly `max_chars` chars when truncated).
/// `max_chars == 0` yields empty; `1` yields just the ellipsis.
fn truncate_to_width(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars == 1 {
        return "\u{2026}".to_string();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('\u{2026}');
    out
}

fn badge_for_path(path: &Path, is_dir: bool) -> String {
    if is_dir {
        return "DIR".to_string();
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| !ext.is_empty())
        .map(|ext| ext.to_ascii_uppercase().chars().take(5).collect())
        .unwrap_or_else(|| "FILE".to_string())
}

/// Formats `ts` (unix seconds) as `YYYY-MM-DD HH:MM` at a fixed
/// `offset_secs` east of UTC. Pure: no timezone lookup, so tests are
/// deterministic in any environment. The offset shift is applied
/// before the civil conversion, so day/month/year rollovers fall out
/// of [`civil_from_days`].
fn format_modified_at(ts: i64, offset_secs: i32) -> String {
    let shifted = ts.saturating_add(i64::from(offset_secs));
    let days = shifted.div_euclid(86_400);
    let time_of_day = shifted.rem_euclid(86_400);
    let hour = time_of_day / 3_600;
    let minute = (time_of_day % 3_600) / 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

/// UTC offset (seconds east) in effect locally at `ts`, via chrono's
/// `Local`. Returns 0 if `ts` is outside chrono's representable range.
fn local_offset_secs(ts: i64) -> i32 {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|dt| dt.with_timezone(&chrono::Local).offset().local_minus_utc())
        .unwrap_or(0)
}

/// Formats a timestamp as local `YYYY-MM-DD HH:MM` (no zone suffix;
/// local time is implied). Missing timestamps render as an empty
/// cell. Used by the file list and the Properties dialog.
fn format_modified(modified: Option<SystemTime>) -> String {
    let Some(modified) = modified else {
        return String::new();
    };
    let secs = match modified.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        Err(err) => {
            // The error duration is the magnitude before the epoch;
            // floor it to whole seconds so fractional pre-epoch
            // stamps land in the correct minute.
            let duration = err.duration();
            let whole = i64::try_from(duration.as_secs()).unwrap_or(i64::MAX);
            if duration.subsec_nanos() > 0 {
                whole.saturating_add(1).saturating_neg()
            } else {
                whole.saturating_neg()
            }
        }
    };
    format_modified_at(secs, local_offset_secs(secs))
}

/// Days since 1970-01-01 -> (year, month, day); Howard Hinnant's algorithm.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn cover_rect_wide_container_scales_by_width() {
        // Container aspect (4:1) is wider than the image (2:1), so the
        // width ratio drives the scale and height overflows both sides.
        let container = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 100.0));
        let rect = cover_rect(container, egui::vec2(200.0, 100.0));
        assert_eq!(
            rect,
            egui::Rect::from_min_max(egui::pos2(0.0, -50.0), egui::pos2(400.0, 150.0))
        );
    }

    #[test]
    fn cover_rect_tall_container_scales_by_height() {
        // Container aspect (1:4) is taller than the image (2:1), so the
        // height ratio drives the scale and width overflows.
        let container = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 400.0));
        let rect = cover_rect(container, egui::vec2(200.0, 100.0));
        assert_eq!(
            rect,
            egui::Rect::from_min_max(egui::pos2(-350.0, 0.0), egui::pos2(450.0, 400.0))
        );
    }

    #[test]
    fn cover_rect_exact_aspect_matches_container() {
        let container = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(800.0, 400.0));
        let rect = cover_rect(container, egui::vec2(1600.0, 800.0));
        assert_eq!(rect, container);
    }

    #[test]
    fn cover_rect_zero_image_size_returns_container() {
        let container = egui::Rect::from_min_size(egui::pos2(5.0, 5.0), egui::vec2(300.0, 200.0));
        assert_eq!(cover_rect(container, egui::Vec2::ZERO), container);
        assert_eq!(cover_rect(container, egui::vec2(0.0, 100.0)), container);
    }

    #[test]
    fn md_blocks_builder_sample_document() {
        let md = "# Title\n\n\
            Para with **bold**, *em*, ~~gone~~, `code` and [link](other.md).\n\n\
            ```rust\nfn main() {}\n```\n\n\
            ```mermaid\ngraph TD; A-->B;\n```\n\n\
            | A | B |\n|---|---|\n| 1 | 2 |\n\n\
            - one\n- two\n\n\
            > quoted text\n";
        let blocks = build_markdown_blocks(md, Path::new("/tmp/docs"));
        let joined = |segs: &[InlineSeg]| segs.iter().map(|s| s.text.as_str()).collect::<String>();
        assert_eq!(blocks.len(), 7);
        match &blocks[0] {
            MdBlock::Heading { level, segments } => {
                assert!(matches!(level, HeadingLevel::H1));
                assert_eq!(joined(segments), "Title");
            }
            _ => panic!("expected heading"),
        }
        match &blocks[1] {
            MdBlock::Paragraph { segments, .. } => {
                let bold = segments
                    .iter()
                    .find(|s| s.text == "bold")
                    .expect("bold seg");
                assert!(bold.strong);
                let em = segments.iter().find(|s| s.text == "em").expect("em seg");
                assert!(em.italics);
                let gone = segments
                    .iter()
                    .find(|s| s.text == "gone")
                    .expect("strike seg");
                assert!(gone.strike);
                let code = segments
                    .iter()
                    .find(|s| s.text == "code")
                    .expect("code seg");
                assert!(code.code);
                let link_seg = segments
                    .iter()
                    .find(|s| s.text == "link")
                    .expect("link seg");
                assert_eq!(link_seg.link.as_deref(), Some("/tmp/docs/other.md"));
            }
            _ => panic!("expected paragraph"),
        }
        match &blocks[2] {
            MdBlock::Code { text, lang } => {
                assert_eq!(lang.as_deref(), Some("rust"));
                assert!(text.contains("fn main() {}"), "code text: {text}");
            }
            _ => panic!("expected code block"),
        }
        match &blocks[3] {
            MdBlock::Mermaid { text, diagram } => {
                assert!(text.contains("graph TD"), "mermaid text: {text}");
                assert!(
                    matches!(diagram, crate::mermaid::Diagram::Flowchart(_)),
                    "mermaid diagram parsed once at build time"
                );
            }
            _ => panic!("expected mermaid block"),
        }
        match &blocks[4] {
            MdBlock::Table {
                rows,
                header_rows,
                overflow,
            } => {
                assert_eq!(*header_rows, 1);
                assert!(!overflow);
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0][1][0].text, "B");
                assert_eq!(rows[1][0][0].text, "1");
            }
            _ => panic!("expected table"),
        }
        match &blocks[5] {
            MdBlock::List { items } => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].indent, 0);
                match &items[0].body[0] {
                    MdBlock::Paragraph { segments, .. } => {
                        assert!(joined(segments).contains("\u{2022} one"));
                    }
                    _ => panic!("expected item paragraph"),
                }
                match &items[1].body[0] {
                    MdBlock::Paragraph { segments, .. } => {
                        assert!(joined(segments).contains("\u{2022} two"));
                    }
                    _ => panic!("expected item paragraph"),
                }
            }
            _ => panic!("expected list"),
        }
        match &blocks[6] {
            MdBlock::BlockQuote { blocks } => {
                assert_eq!(blocks.len(), 1);
                match &blocks[0] {
                    MdBlock::Paragraph { segments, .. } => {
                        let text = joined(segments);
                        assert!(text.contains("\u{2502}"), "bar prefix: {text}");
                        assert!(text.contains("quoted text"), "quote text: {text}");
                    }
                    _ => panic!("expected quoted paragraph"),
                }
            }
            _ => panic!("expected blockquote"),
        }
    }

    #[test]
    fn md_deep_nesting_is_capped_and_content_survives() {
        fn max_prefix(blocks: &[MdBlock]) -> usize {
            let segs_prefix = |segs: &[InlineSeg]| {
                segs.iter()
                    .map(|s| s.text.matches("\u{2502} ").count())
                    .max()
                    .unwrap_or(0)
            };
            let mut max = 0usize;
            for block in blocks {
                max = max.max(match block {
                    MdBlock::Paragraph { segments, .. } => segs_prefix(segments),
                    MdBlock::Heading { segments, .. } => segs_prefix(segments),
                    MdBlock::BlockQuote { blocks } => max_prefix(blocks),
                    MdBlock::List { items } => items
                        .iter()
                        .map(|item| max_prefix(&item.body))
                        .max()
                        .unwrap_or(0),
                    _ => 0,
                });
            }
            max
        }
        fn all_text(blocks: &[MdBlock], out: &mut String) {
            for block in blocks {
                match block {
                    MdBlock::Paragraph { segments, .. } | MdBlock::Heading { segments, .. } => {
                        for seg in segments {
                            out.push_str(&seg.text);
                        }
                    }
                    MdBlock::BlockQuote { blocks } => all_text(blocks, out),
                    MdBlock::List { items } => {
                        for item in items {
                            all_text(&item.body, out);
                        }
                    }
                    _ => {}
                }
            }
        }
        fn nesting_depth(blocks: &[MdBlock]) -> usize {
            let mut max = 0usize;
            for block in blocks {
                max = max.max(match block {
                    MdBlock::BlockQuote { blocks } => 1 + nesting_depth(blocks),
                    MdBlock::List { items } => {
                        1 + items
                            .iter()
                            .map(|item| nesting_depth(&item.body))
                            .max()
                            .unwrap_or(0)
                    }
                    _ => 0,
                });
            }
            max
        }

        // 500 nested blockquotes: builder must clamp, not overflow.
        let quoted = format!("{}deepquote", "> ".repeat(500));
        let blocks = build_markdown_blocks(&quoted, Path::new("/tmp/docs"));
        let mut text = String::new();
        all_text(&blocks, &mut text);
        assert!(text.contains("deepquote"), "quoted text survives: {text:?}");
        assert!(
            nesting_depth(&blocks) <= MAX_MD_NESTING,
            "quote nesting {} exceeds cap",
            nesting_depth(&blocks)
        );
        assert!(
            max_prefix(&blocks) <= MAX_MD_NESTING,
            "quote prefix exceeds cap"
        );

        // 500-level nested list (2-space indent per level).
        let mut list_md = String::new();
        for level in 0..500 {
            list_md.push_str(&"  ".repeat(level));
            list_md.push_str("- deeplist\n");
        }
        let blocks = build_markdown_blocks(&list_md, Path::new("/tmp/docs"));
        let mut text = String::new();
        all_text(&blocks, &mut text);
        assert!(text.contains("deeplist"), "list text survives");
        assert!(
            nesting_depth(&blocks) <= MAX_MD_NESTING,
            "list nesting {} exceeds cap",
            nesting_depth(&blocks)
        );
    }

    #[test]
    fn pdf_collapse_keeps_latest_tag_per_path() {
        let req = |path: &str, page: u32, tag: u64| PdfRequest {
            path: PathBuf::from(path),
            page,
            dpi: 150,
            tag,
        };
        let tags = |reqs: &[PdfRequest]| reqs.iter().map(|r| r.tag).collect::<Vec<_>>();
        // Same path, tags 1,2,3: survivor is tag 3, dropped are 1 and 2.
        let (survivors, dropped) = collapse_requests(vec![
            req("/a.pdf", 1, 1),
            req("/a.pdf", 2, 2),
            req("/a.pdf", 3, 3),
        ]);
        assert_eq!(tags(&survivors), [3]);
        assert_eq!(tags(&dropped), [1, 2]);
        // Two paths interleaved: latest per path survives, rest dropped.
        let (survivors, dropped) = collapse_requests(vec![
            req("/a.pdf", 1, 1),
            req("/a.pdf", 5, 3),
            req("/b.pdf", 2, 2),
            req("/a.pdf", 3, 2),
        ]);
        assert_eq!(tags(&survivors), [2, 3]);
        assert_eq!(survivors[0].path, PathBuf::from("/b.pdf"));
        assert_eq!(survivors[1].page, 5);
        assert_eq!(tags(&dropped), [1, 2]);
        let (survivors, dropped) = collapse_requests(Vec::new());
        assert!(survivors.is_empty() && dropped.is_empty());
    }

    #[test]
    fn md_cache_hash_stable_and_change_sensitive() {
        let dir = Path::new("/tmp/docs");
        assert_eq!(
            md_cache_key("same text", dir),
            md_cache_key("same text", dir)
        );
        assert!(!md_cache_needs_rebuild(
            Some(md_cache_key("same text", dir)),
            "same text",
            dir
        ));
        assert!(md_cache_needs_rebuild(
            Some(md_cache_key("same text", dir)),
            "changed text",
            dir
        ));
        // Never-built sentinel and a changed base dir (rename/move
        // retarget) both require a rebuild.
        assert!(md_cache_needs_rebuild(None, "same text", dir));
        assert!(md_cache_needs_rebuild(
            Some(md_cache_key("same text", dir)),
            "same text",
            Path::new("/tmp/other")
        ));
    }

    #[test]
    fn md_quoted_lists_keep_bar_bullet_order_and_structure() {
        let joined = |segs: &[InlineSeg]| segs.iter().map(|s| s.text.as_str()).collect::<String>();
        for md in ["> - one\n>\n> - two\n", "> - one\n> - two\n"] {
            let blocks = build_markdown_blocks(md, Path::new("/tmp/docs"));
            assert_eq!(blocks.len(), 1, "one top-level block for {md:?}");
            match &blocks[0] {
                MdBlock::BlockQuote { blocks } => {
                    assert_eq!(blocks.len(), 1, "no standalone paragraphs in quote");
                    match &blocks[0] {
                        MdBlock::List { items } => {
                            assert_eq!(items.len(), 2);
                            for (item, want) in items.iter().zip(["one", "two"]) {
                                match &item.body[0] {
                                    MdBlock::Paragraph { segments, .. } => {
                                        assert_eq!(
                                            joined(segments),
                                            format!("\u{2502} \u{2022} {want}")
                                        );
                                    }
                                    _ => panic!("expected item paragraph"),
                                }
                            }
                        }
                        _ => panic!("expected list inside blockquote"),
                    }
                }
                _ => panic!("expected blockquote"),
            }
        }
    }

    #[test]
    fn md_quoted_list_item_code_block_stays_in_item_body_in_order() {
        // F: a fenced code block inside a quoted list item must land
        // in the item body (between its paragraphs), not in the
        // quote's block list before the finished List.
        let md = "> - one\n>\n>   ```\n>   code\n>   ```\n>\n>   second\n";
        let blocks = build_markdown_blocks(md, Path::new("/tmp/docs"));
        let joined = |segs: &[InlineSeg]| segs.iter().map(|s| s.text.as_str()).collect::<String>();
        assert_eq!(blocks.len(), 1, "one top-level block");
        match &blocks[0] {
            MdBlock::BlockQuote { blocks } => {
                assert_eq!(blocks.len(), 1, "only the finished List in the quote");
                match &blocks[0] {
                    MdBlock::List { items } => {
                        assert_eq!(items.len(), 1);
                        let kinds: Vec<&str> = items[0]
                            .body
                            .iter()
                            .map(|block| match block {
                                MdBlock::Paragraph { .. } => "paragraph",
                                MdBlock::Code { .. } => "code",
                                _ => "other",
                            })
                            .collect();
                        assert_eq!(kinds, ["paragraph", "code", "paragraph"]);
                        match &items[0].body[2] {
                            MdBlock::Paragraph { segments, .. } => {
                                assert!(joined(segments).contains("second"));
                            }
                            _ => panic!("expected second paragraph in item body"),
                        }
                    }
                    _ => panic!("expected list inside blockquote"),
                }
            }
            _ => panic!("expected blockquote"),
        }
    }

    #[test]
    fn md_list_item_body_keeps_source_order() {
        let md = "- first\n\n  ```\n  code\n  ```\n\n  second\n";
        let blocks = build_markdown_blocks(md, Path::new("/tmp/docs"));
        let joined = |segs: &[InlineSeg]| segs.iter().map(|s| s.text.as_str()).collect::<String>();
        match &blocks[0] {
            MdBlock::List { items } => {
                assert_eq!(items.len(), 1);
                let kinds: Vec<&str> = items[0]
                    .body
                    .iter()
                    .map(|block| match block {
                        MdBlock::Paragraph { .. } => "paragraph",
                        MdBlock::Code { .. } => "code",
                        _ => "other",
                    })
                    .collect();
                assert_eq!(kinds, ["paragraph", "code", "paragraph"]);
                match &items[0].body[0] {
                    MdBlock::Paragraph { segments, .. } => {
                        assert!(joined(segments).contains("first"));
                    }
                    _ => panic!("expected first paragraph"),
                }
                match &items[0].body[2] {
                    MdBlock::Paragraph { segments, .. } => {
                        assert_eq!(joined(segments), "second");
                    }
                    _ => panic!("expected second paragraph"),
                }
            }
            _ => panic!("expected list"),
        }
    }

    #[test]
    fn valid_name_rejects_empty_slash_and_dots() {
        assert!(is_valid_name("folder baru"));
        assert!(is_valid_name("  a.txt  "));
        assert!(!is_valid_name(""));
        assert!(!is_valid_name("   "));
        assert!(!is_valid_name("a/b"));
        assert!(!is_valid_name("/"));
        assert!(!is_valid_name("."));
        assert!(!is_valid_name(".."));
    }

    #[test]
    fn count_dir_entries_counts_children() {
        let dir = std::env::temp_dir().join(format!(
            "folder-ui-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time before epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        std::fs::write(dir.join("a.txt"), b"a").unwrap();
        std::fs::create_dir(dir.join("sub")).unwrap();

        assert_eq!(count_dir_entries(&dir), Some(2));
        assert_eq!(count_dir_entries(&dir.join("missing")), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reader_errors_are_displayed_in_relaxed_indonesian() {
        let binary = wrap_reader_error(ReaderKind::Text, "file bukan teks UTF-8 (binary)");
        assert!(binary.contains("bukan teks UTF-8"), "unexpected: {binary}");
        assert!(binary.contains("binary"), "unexpected: {binary}");

        let poppler = wrap_reader_error(
            ReaderKind::Pdf,
            "gagal menjalankan pdftoppm (poppler-utils): No such file or directory",
        );
        assert!(poppler.contains("poppler-utils"), "unexpected: {poppler}");
        assert!(poppler.contains("belum terpasang"), "unexpected: {poppler}");

        let corrupt = wrap_reader_error(ReaderKind::Pdf, "Syntax Error: Invalid PDF");
        assert!(corrupt.contains("rusak"), "unexpected: {corrupt}");
        assert!(corrupt.contains("Syntax Error"), "detail kept: {corrupt}");

        let image = wrap_reader_error(
            ReaderKind::Image,
            "The image format could not be determined",
        );
        assert!(image.contains("Gambarnya"), "unexpected: {image}");
    }

    #[test]
    fn find_all_matches_basic_and_empty_cases() {
        assert_eq!(
            find_all_matches("foo bar foo baz foo", "foo", true),
            vec![0, 8, 16]
        );
        assert_eq!(find_all_matches("foo bar", "foo", true), vec![0]);
        assert!(find_all_matches("foo bar", "qux", true).is_empty());
        assert!(find_all_matches("abc", "", true).is_empty());
        assert!(find_all_matches("abc", "", false).is_empty());
        assert!(find_all_matches("", "x", true).is_empty());
        // Non-overlapping: overlapping candidates are skipped.
        assert_eq!(find_all_matches("aaaa", "aa", true), vec![0, 2]);
        assert_eq!(find_all_matches("aaa", "aa", true), vec![0]);
        assert_eq!(find_all_matches("aaaa", "aa", false), vec![0, 2]);
    }

    #[test]
    fn find_all_matches_case_sensitivity_is_ascii() {
        let text = "Hello hello HELLO";
        assert_eq!(find_all_matches(text, "hello", true), vec![6]);
        assert_eq!(find_all_matches(text, "hello", false), vec![0, 6, 12]);
        assert_eq!(find_all_matches(text, "HELLO", false), vec![0, 6, 12]);
        // Non-ASCII bytes compare only when identical: 'É' != 'é'
        // even case-insensitively (no Unicode folding attempted).
        let uni = "É é";
        assert_eq!(find_all_matches(uni, "é", false), vec![3]);
        assert_eq!(find_all_matches(uni, "É", false), vec![0]);
        assert_eq!(find_all_matches(uni, "é", true), vec![3]);
    }

    #[test]
    fn find_all_matches_unicode_offsets_are_boundaries() {
        let text = "héllo wörld hello";
        for case in [true, false] {
            let matches = find_all_matches(text, "hello", case);
            assert_eq!(matches, vec![14], "case={case}");
            for &start in &matches {
                assert!(text.is_char_boundary(start));
                assert_eq!(&text[start..start + "hello".len()], "hello");
            }
        }
        // ASCII query inside/after multibyte text, case-insensitive.
        let text2 = "café CAFÉ";
        let matches = find_all_matches(text2, "caf", false);
        assert_eq!(matches, vec![0, 6]);
        for &start in &matches {
            assert!(text2.is_char_boundary(start));
            assert!(text2.is_char_boundary(start + 3));
        }
    }

    #[test]
    fn replace_all_matches_single_pass_semantics() {
        let text = "foo bar foo";
        let matches = find_all_matches(text, "foo", true);
        assert_eq!(
            replace_all_matches(text, &matches, "foo".len(), "baz"),
            "baz bar baz"
        );
        // Replacement containing the query does not re-trigger.
        let text = "aaaa";
        let matches = find_all_matches(text, "aa", true);
        assert_eq!(matches, vec![0, 2]);
        assert_eq!(replace_all_matches(text, &matches, 2, "aaa"), "aaaaaa");
        // Empty replacement deletes the matches.
        assert_eq!(replace_all_matches("foo bar foo", &[0, 8], 3, ""), " bar ");
        // No matches: identity.
        assert_eq!(replace_all_matches("abc", &[], 1, "x"), "abc");
    }

    #[test]
    fn find_navigation_wraps_and_clamps() {
        assert_eq!(find_next_index(None, 3), Some(0));
        assert_eq!(find_next_index(Some(0), 3), Some(1));
        assert_eq!(find_next_index(Some(2), 3), Some(0));
        assert_eq!(find_next_index(Some(0), 0), None);
        assert_eq!(find_prev_index(None, 3), Some(2));
        assert_eq!(find_prev_index(Some(0), 3), Some(2));
        assert_eq!(find_prev_index(Some(2), 3), Some(1));
        assert_eq!(find_prev_index(Some(0), 0), None);
        assert_eq!(clamp_find_current(Some(5), 3), Some(2));
        assert_eq!(clamp_find_current(Some(1), 3), Some(1));
        assert_eq!(clamp_find_current(None, 3), Some(0));
        assert_eq!(clamp_find_current(Some(1), 0), None);
        assert_eq!(find_index_at_or_after(&[2, 5, 9], 5), Some(1));
        assert_eq!(find_index_at_or_after(&[2, 5, 9], 6), Some(2));
        assert_eq!(find_index_at_or_after(&[2, 5, 9], 10), None);
        assert_eq!(find_index_at_or_after(&[], 0), None);
    }

    #[test]
    fn mermaid_dirty_and_save_dispatch() {
        let dir = std::env::temp_dir().join(format!(
            "folder-ui-mermaid-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time before epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        let path = dir.join("diagram.mmd");
        let mermaid_state =
            |source: &str, draft: &str, editing: bool, truncated: bool| ReaderState::Mermaid {
                path: path.clone(),
                draft: draft.to_string(),
                source: source.to_string(),
                diagram: crate::mermaid::parse_mermaid(source),
                show_source: editing,
                truncated,
                editing,
                save_error: None,
                confirm_close: false,
            };
        // Dirty iff editing && draft != source (any view/truncation off).
        assert!(reader_is_dirty(&mermaid_state("a", "b", true, false)));
        assert!(!reader_is_dirty(&mermaid_state("a", "a", true, false)));
        assert!(!reader_is_dirty(&mermaid_state("a", "b", false, false)));
        assert!(!reader_is_dirty(&mermaid_state("a", "b", true, true)));
        // Save dispatch writes the draft and re-parses from source.
        std::fs::write(&path, "graph TD; A-->B").unwrap();
        let mut state = mermaid_state("graph TD; A-->B", "graph TD; A-->C", true, false);
        save_reader_state(&mut state).expect("mermaid save should succeed");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "graph TD; A-->C");
        assert!(!reader_is_dirty(&state));
        match &state {
            ReaderState::Mermaid {
                source, diagram, ..
            } => {
                assert_eq!(source, "graph TD; A-->C");
                assert!(matches!(diagram, crate::mermaid::Diagram::Flowchart(_)));
            }
            _ => unreachable!("mermaid state"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_text_file_writes_exact_contents_and_overwrites() {
        let dir = std::env::temp_dir().join(format!(
            "folder-ui-save-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time before epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        let path = dir.join("note.txt");
        std::fs::write(&path, b"old contents that should disappear").unwrap();

        save_text_file(&path, "halo\nbaris kedua\n").expect("save should succeed");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "halo\nbaris kedua\n"
        );

        save_text_file(&path, "").expect("empty save should succeed");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");

        let missing = dir.join("nope").join("missing.txt");
        let err = save_text_file(&missing, "x").expect_err("missing parent must fail");
        assert!(err.contains("missing.txt"), "error names path: {err}");

        assert!(text_dirty("a", "b"));
        assert!(!text_dirty("a", "a"));
        assert_eq!(
            syntect_color_to_egui(syntect::highlighting::Color {
                r: 10,
                g: 20,
                b: 30,
                a: 255
            }),
            egui::Color32::from_rgb(10, 20, 30)
        );
        assert_eq!(
            syntect_color_to_egui(syntect::highlighting::Color {
                r: 10,
                g: 20,
                b: 30,
                a: 0
            }),
            egui::Color32::from_rgba_unmultiplied(10, 20, 30, 255)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_uri_list_payload_encodes_spaces_hash_and_percent() {
        let payload = file_uri_list_payload(&[PathBuf::from("/tmp/my folder/a#b%c.txt")]);
        assert_eq!(payload, "file:///tmp/my%20folder/a%23b%25c.txt");
    }

    #[test]
    fn uri_list_roundtrip_and_ignores_non_file_lines() {
        let paths = vec![
            PathBuf::from("/tmp/my folder/a#b%c.txt"),
            PathBuf::from("/home/kastra/notes.txt"),
        ];
        let payload = file_uri_list_payload(&paths);
        assert_eq!(parse_uri_list(&payload), paths);

        let mixed = "# comment\r\nhttps://example.invalid/x\r\n\r\nfile:///tmp/a%20b.txt\r\n";
        assert_eq!(parse_uri_list(mixed), vec![PathBuf::from("/tmp/a b.txt")]);
    }

    #[test]
    fn parse_uri_list_invalid_percent_sequences_stay_literal() {
        let parsed = parse_uri_list("file:///tmp/a%zz%2.txt\nfile:///tmp/b%\n");
        assert_eq!(
            parsed,
            vec![PathBuf::from("/tmp/a%zz%2.txt"), PathBuf::from("/tmp/b%"),]
        );
    }

    #[test]
    fn selection_range_is_inclusive_in_either_direction() {
        let order: Vec<PathBuf> = ["a", "b", "c", "d"]
            .iter()
            .map(|name| PathBuf::from(format!("/{name}")))
            .collect();
        assert_eq!(
            selection_range(&order, Path::new("/b"), Path::new("/d")),
            vec![
                PathBuf::from("/b"),
                PathBuf::from("/c"),
                PathBuf::from("/d")
            ]
        );
        assert_eq!(
            selection_range(&order, Path::new("/d"), Path::new("/b")),
            vec![
                PathBuf::from("/b"),
                PathBuf::from("/c"),
                PathBuf::from("/d")
            ]
        );
        assert!(selection_range(&order, Path::new("/missing"), Path::new("/b")).is_empty());
    }

    #[test]
    fn prune_selection_state_drops_only_missing_paths() {
        let mut selection: HashSet<PathBuf> = ["/a", "/gone"].iter().map(PathBuf::from).collect();
        let mut anchor = Some(PathBuf::from("/gone"));
        let mut cursor = Some(PathBuf::from("/a"));
        let present: HashSet<PathBuf> = ["/a", "/b"].iter().map(PathBuf::from).collect();
        prune_selection_state(&mut selection, &mut anchor, &mut cursor, &present);
        assert_eq!(selection, HashSet::from([PathBuf::from("/a")]));
        assert_eq!(anchor, None);
        assert_eq!(cursor, Some(PathBuf::from("/a")));
    }

    #[test]
    fn arrow_deltas_match_list_and_grid_spec() {
        // List: Up/Down ±1, Left/Right no-op.
        assert_eq!(arrow_delta(false, 4, egui::Key::ArrowDown), Some(1));
        assert_eq!(arrow_delta(false, 4, egui::Key::ArrowUp), Some(-1));
        assert_eq!(arrow_delta(false, 4, egui::Key::ArrowLeft), None);
        assert_eq!(arrow_delta(false, 4, egui::Key::ArrowRight), None);
        // Grid (row-major): Left/Right ±1, Up/Down ±column count.
        assert_eq!(arrow_delta(true, 4, egui::Key::ArrowRight), Some(1));
        assert_eq!(arrow_delta(true, 4, egui::Key::ArrowLeft), Some(-1));
        assert_eq!(arrow_delta(true, 4, egui::Key::ArrowDown), Some(4));
        assert_eq!(arrow_delta(true, 4, egui::Key::ArrowUp), Some(-4));
        // Degenerate column count clamps to a single column.
        assert_eq!(arrow_delta(true, 0, egui::Key::ArrowDown), Some(1));
        assert_eq!(arrow_delta(true, 3, egui::Key::Enter), None);
    }

    #[test]
    fn clamped_move_and_typeahead_match_wrap() {
        assert_eq!(clamped_move_index(None, 1, 3), Some(0));
        assert_eq!(clamped_move_index(None, -1, 3), Some(2));
        assert_eq!(clamped_move_index(Some(0), -5, 3), Some(0));
        assert_eq!(clamped_move_index(Some(2), 5, 3), Some(2));
        assert_eq!(clamped_move_index(Some(0), 1, 0), None);

        let names = vec![
            "apple".to_string(),
            "Notes".to_string(),
            "notes-archive".to_string(),
        ];
        assert_eq!(typeahead_match(&names, "no", Some(0)), Some(1));
        assert_eq!(typeahead_match(&names, "notes", Some(1)), Some(2));
        assert_eq!(typeahead_match(&names, "ap", Some(2)), Some(0));
        assert_eq!(typeahead_match(&names, "zz", None), None);
    }

    #[cfg(unix)]
    #[test]
    fn save_text_file_preserves_mode_and_leaves_no_temp() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "folder-ui-save-mode-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time before epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        let path = dir.join("note.txt");
        std::fs::write(&path, b"old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();

        save_text_file(&path, "new contents").expect("save should succeed");

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o640);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new contents");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .collect();
        assert_eq!(leftovers.len(), 1, "no temp files left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_text_file_unwritable_dir_errs_and_keeps_original() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "folder-ui-save-ro-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time before epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        let path = dir.join("note.txt");
        std::fs::write(&path, b"original").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();

        let result = save_text_file(&path, "changed");
        // Restore writability before any early return / assertion.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        if result.is_ok() {
            // chmod did not block (e.g. running as root): nothing to prove.
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let err = result.expect_err("unwritable parent must fail");
        assert!(err.contains("note.txt"), "error names path: {err}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name() != "note.txt")
            .collect();
        assert!(leftovers.is_empty(), "no temp files left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn highlighted_job_preserves_text_for_known_and_unknown_paths() {
        let font = egui::FontId::monospace(14.0);
        let code = "fn main() { println!(\"halo\"); }\n";
        let job = build_highlighted_layout_job(code, Path::new("main.rs"), &font);
        assert_eq!(job.text, code);
        let joined: String = job
            .sections
            .iter()
            .map(|section| &job.text[section.byte_range.clone()])
            .collect();
        assert_eq!(joined, code);
        assert!(!job.sections.is_empty());

        // Unknown extension / no extension / empty: plain fallback, no panic.
        let weird = build_highlighted_layout_job(
            "caf\u{00e9} \u{1f600}\nsecond line",
            Path::new("notes.unknownext"),
            &font,
        );
        assert_eq!(weird.text, "caf\u{00e9} \u{1f600}\nsecond line");
        let joined: String = weird
            .sections
            .iter()
            .map(|section| &weird.text[section.byte_range.clone()])
            .collect();
        assert_eq!(joined, "caf\u{00e9} \u{1f600}\nsecond line");

        let empty = build_highlighted_layout_job("", Path::new("a.txt"), &font);
        assert!(empty.sections.is_empty());
    }

    #[test]
    fn pie_label_anchor_clamps_inside_rect() {
        let rect = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(200.0, 100.0));
        let label = egui::vec2(40.0, 12.0);
        // Outside right/bottom: pulled in so the whole label fits
        // (half-width 20 + 2px margin from each edge).
        assert_eq!(
            clamp_pie_label_pos(egui::pos2(500.0, 500.0), rect, label),
            egui::pos2(178.0, 92.0)
        );
        // Outside left/top.
        assert_eq!(
            clamp_pie_label_pos(egui::pos2(-50.0, -50.0), rect, label),
            egui::pos2(22.0, 8.0)
        );
        // Inside: unchanged.
        assert_eq!(
            clamp_pie_label_pos(egui::pos2(100.0, 50.0), rect, label),
            egui::pos2(100.0, 50.0)
        );
        // Label larger than the rect on an axis: centered there.
        assert_eq!(
            clamp_pie_label_pos(egui::pos2(999.0, 50.0), rect, egui::vec2(300.0, 12.0)),
            egui::pos2(100.0, 50.0)
        );
    }

    #[test]
    fn app_close_blocked_only_by_dirty_non_truncated_text_session() {
        let text_state = |buffer: &str, original: &str, truncated: bool| ReaderState::Text {
            path: PathBuf::from("/tmp/a.txt"),
            preview: TextPreview {
                text: original.to_string(),
                truncated,
            },
            buffer: buffer.to_string(),
            original: original.to_string(),
            editing: true,
            save_error: None,
            confirm_close: false,
            highlight_cache: Arc::new(Mutex::new(None)),
            line_ranges: compute_line_ranges(original),
            run_plan: None,
            is_markdown: false,
            preview_md: false,
            md_cache_hash: None,
            md_blocks: Vec::new(),
            md_code_jobs: HashMap::new(),
            md_code_job_order: VecDeque::new(),
            find_bar_open: false,
            find_query: String::new(),
            replace_text: String::new(),
            find_case: false,
            find_current: None,
            find_focus_pending: false,
            text_view_cache: None,
        };
        // Only a dirty, non-truncated text session blocks app close.
        assert!(reader_blocks_app_close(std::slice::from_ref(&text_state(
            "edited", "orig", false
        ))));
        assert!(!reader_blocks_app_close(std::slice::from_ref(&text_state(
            "orig", "orig", false
        ))));
        assert!(!reader_blocks_app_close(std::slice::from_ref(&text_state(
            "edited", "orig", true
        ))));
        assert!(!reader_blocks_app_close(&[]));
        let pdf = ReaderState::Pdf {
            path: PathBuf::from("/tmp/a.pdf"),
            page: 1,
            pages: 3,
            displayed_page: None,
            cache: HashMap::new(),
            cache_order: VecDeque::new(),
            pending: HashSet::new(),
            failed_page: None,
            page_jump_draft: "1".to_string(),
        };
        assert!(!reader_blocks_app_close(std::slice::from_ref(&pdf)));
        let error = ReaderState::Error {
            path: PathBuf::from("/tmp/a.bin"),
            message: "x".to_string(),
        };
        assert!(!reader_blocks_app_close(std::slice::from_ref(&error)));
        // Mixed sessions: one dirty background blocks even if the
        // first session is clean.
        let mixed = vec![
            text_state("orig", "orig", false),
            text_state("edited", "orig", false),
        ];
        assert!(reader_blocks_app_close(&mixed));
        assert!(sessions_any_dirty(&mixed));
        let clean = vec![
            text_state("orig", "orig", false),
            text_state("same", "same", false),
        ];
        assert!(!reader_blocks_app_close(&clean));
        assert!(!sessions_any_dirty(&clean));
        assert!(!sessions_any_dirty(&[]));
        // Dedupe lookup by absolutized path over the same states.
        assert_eq!(
            session_index_by_path(&mixed, &absolutize(Path::new("/tmp/a.txt"))),
            Some(0)
        );
        assert_eq!(
            session_index_by_path(&mixed, &absolutize(Path::new("/tmp/missing.txt"))),
            None
        );
    }

    #[test]
    fn neighbor_after_close_selects_previous_else_next() {
        // Only tab.
        assert_eq!(neighbor_after_close(0, 0), None);
        // Close first: next tab (now index 0).
        assert_eq!(neighbor_after_close(0, 2), Some(0));
        assert_eq!(neighbor_after_close(0, 1), Some(0));
        // Close middle/last: previous tab.
        assert_eq!(neighbor_after_close(1, 2), Some(0));
        assert_eq!(neighbor_after_close(2, 2), Some(1));
        assert_eq!(neighbor_after_close(1, 3), Some(0));
        assert_eq!(neighbor_after_close(3, 3), Some(2));
    }

    #[test]
    fn reader_dirty_covers_docx_csv_xlsx_states() {
        let para = |text: &str| DocxParagraph {
            text: text.to_string(),
            heading_level: None,
            in_table: false,
            style_id: None,
            bold: false,
            italic: false,
            underline: false,
            font_name: None,
            font_size_pt: None,
            alignment: DocxAlignment::Left,
        };
        let docx_state = |texts: &[&str], originals: &[&str]| ReaderState::Docx {
            path: PathBuf::from("/tmp/a.docx"),
            paragraphs: texts.iter().map(|t| para(t)).collect(),
            original: originals.iter().map(|t| para(t)).collect(),
            editing: true,
            save_error: None,
            confirm_close: false,
            selected_para: None,
            font_draft: String::new(),
            font_size_draft: String::new(),
            font_drafts_for: None,
            font_name_focused: false,
            font_size_focused: false,
            version: 0,
            view_jobs_cache: None,
        };
        // Docx: any paragraph text differing from load-time texts is dirty.
        assert!(reader_is_dirty(&docx_state(&["edited"], &["orig"])));
        assert!(reader_is_dirty(&docx_state(
            &["same", "edited"],
            &["same", "orig"]
        )));
        assert!(reader_is_dirty(&docx_state(&["a", "b"], &["a"])));
        assert!(!reader_is_dirty(&docx_state(&["orig"], &["orig"])));
        assert!(!reader_is_dirty(&docx_state(&[], &[])));
        assert!(reader_blocks_app_close(std::slice::from_ref(&docx_state(
            &["x"],
            &["y"]
        ))));
        assert!(!reader_blocks_app_close(std::slice::from_ref(&docx_state(
            &["x"],
            &["x"]
        ))));

        let csv_rows = |rows: &[&[&str]]| -> Vec<Vec<String>> {
            rows.iter()
                .map(|r| r.iter().map(|c| c.to_string()).collect())
                .collect()
        };
        // Csv predicate reads the dirty flag only (mutation helpers
        // set it; see commit_reader_draft test below).
        let csv_state = |rows: &[&[&str]], dirty: bool| ReaderState::Csv {
            path: PathBuf::from("/tmp/a.csv"),
            doc: CsvDocument {
                rows: csv_rows(rows),
                delimiter: b',',
            },
            dirty,
            save_error: None,
            confirm_close: false,
            grid: GridState::default(),
        };
        assert!(!reader_is_dirty(&csv_state(&[&["x"]], false)));
        assert!(reader_is_dirty(&csv_state(&[&["x"]], true)));
        assert!(reader_blocks_app_close(std::slice::from_ref(&csv_state(
            &[&["x"]],
            true
        ))));
        assert!(!reader_blocks_app_close(std::slice::from_ref(&csv_state(
            &[&["x"]],
            false
        ))));

        let cell = |value: &str, formula: Option<&str>| XlsxCell {
            value: value.to_string(),
            formula: formula.map(str::to_string),
            ..Default::default()
        };
        let xlsx_doc = |sheets: Vec<XlsxSheet>| XlsxDocument { sheets };
        let sheet = |name: &str, rows: Vec<Vec<XlsxCell>>| XlsxSheet {
            name: name.to_string(),
            rows,
        };
        let base = xlsx_doc(vec![sheet("Sheet1", vec![vec![cell("1", None)]])]);
        let mut state = ReaderState::Xlsx {
            path: PathBuf::from("/tmp/a.xlsx"),
            doc: base,
            dirty: false,
            active_sheet: 0,
            save_error: None,
            confirm_close: false,
            grid: GridState::default(),
            renaming_sheet: None,
            rename_draft: String::new(),
            formula_bar_draft: String::new(),
            formula_bar_for: None,
            formula_bar_focused: false,
            name_box_draft: String::new(),
            xlsx_font_draft: String::new(),
            xlsx_font_size_draft: String::new(),
            xlsx_font_name_focused: false,
            xlsx_font_size_focused: false,
        };
        // Clean on load; direct model writes bypass the funnel and do
        // not flip the flag — only commit helpers / grid ops do.
        assert!(!reader_is_dirty(&state));
        assert!(!reader_blocks_app_close(std::slice::from_ref(&state)));
        if let ReaderState::Xlsx { grid, .. } = &mut state {
            grid.editing = Some((0, 0));
            grid.draft = "2".to_string();
        }
        assert!(!reader_is_dirty(&state));
        commit_reader_draft(&mut state);
        assert!(reader_is_dirty(&state));
        assert!(reader_blocks_app_close(std::slice::from_ref(&state)));
        // Identical formula-text commit does not dirty again, and
        // manually reverting to the original text does not clear
        // the flag (documented semantic change).
        if let ReaderState::Xlsx { grid, dirty, .. } = &mut state {
            *dirty = false;
            grid.editing = Some((0, 0));
            grid.draft = "2".to_string();
        }
        commit_reader_draft(&mut state);
        assert!(!reader_is_dirty(&state));
        if let ReaderState::Xlsx {
            grid,
            renaming_sheet,
            rename_draft,
            ..
        } = &mut state
        {
            grid.editing = Some((0, 0));
            grid.draft = "1".to_string();
            *renaming_sheet = Some(0);
            *rename_draft = "Renamed".to_string();
        }
        commit_reader_draft(&mut state);
        assert!(reader_is_dirty(&state));
        // Save-reset path (what successful save_reader_state does):
        // clearing the flag makes the predicate clean again.
        if let ReaderState::Xlsx { dirty, .. } = &mut state {
            *dirty = false;
        }
        assert!(!reader_is_dirty(&state));
        assert!(!reader_blocks_app_close(std::slice::from_ref(&state)));
    }

    #[test]
    fn commit_reader_draft_commits_grid_and_rename_drafts() {
        // CSV: a draft-only edit is model-clean until the commit step
        // runs, then the cell changes and the predicate flips dirty.
        let mut csv = ReaderState::Csv {
            path: PathBuf::from("/tmp/a.csv"),
            doc: CsvDocument {
                rows: vec![vec!["orig".to_string()]],
                delimiter: b',',
            },
            dirty: false,
            save_error: None,
            confirm_close: false,
            grid: GridState {
                selected: Some((0, 0)),
                editing: Some((0, 0)),
                draft: "edited".to_string(),
                edit_focus_requested: true,
                scroll_to_cell: None,
                anchor: None,
                range_active: false,
                col_widths: Vec::new(),
                char_w: 0.0,
                col_count: 0,
            },
        };
        assert!(!reader_is_dirty(&csv));
        commit_reader_draft(&mut csv);
        match &csv {
            ReaderState::Csv { doc, grid, .. } => {
                assert_eq!(doc.rows[0][0], "edited");
                assert_eq!(grid.editing, None);
                assert!(grid.draft.is_empty());
            }
            _ => unreachable!(),
        }
        assert!(reader_is_dirty(&csv));

        // XLSX: a `=` draft commits as formula, preserving the cached
        // baseline value; dirty flips only after commit.
        let sheet = XlsxSheet {
            name: "Sheet1".to_string(),
            rows: vec![vec![XlsxCell {
                value: "3.5".to_string(),
                formula: Some("=SUM(A1:A1)".to_string()),
                ..Default::default()
            }]],
        };
        let base = XlsxDocument {
            sheets: vec![sheet],
        };
        let mut xlsx = ReaderState::Xlsx {
            path: PathBuf::from("/tmp/a.xlsx"),
            doc: base,
            dirty: false,
            active_sheet: 0,
            save_error: None,
            confirm_close: false,
            grid: GridState {
                selected: Some((0, 0)),
                editing: Some((0, 0)),
                draft: "=SUM(B1:B1)".to_string(),
                edit_focus_requested: false,
                scroll_to_cell: None,
                anchor: None,
                range_active: false,
                col_widths: Vec::new(),
                char_w: 0.0,
                col_count: 0,
            },
            renaming_sheet: None,
            rename_draft: String::new(),
            formula_bar_draft: String::new(),
            formula_bar_for: None,
            formula_bar_focused: false,
            name_box_draft: String::new(),
            xlsx_font_draft: String::new(),
            xlsx_font_size_draft: String::new(),
            xlsx_font_name_focused: false,
            xlsx_font_size_focused: false,
        };
        assert!(!reader_is_dirty(&xlsx));
        commit_reader_draft(&mut xlsx);
        match &xlsx {
            ReaderState::Xlsx { doc, grid, .. } => {
                assert_eq!(
                    doc.sheets[0].rows[0][0].formula.as_deref(),
                    Some("=SUM(B1:B1)")
                );
                assert_eq!(doc.sheets[0].rows[0][0].value, "3.5");
                assert_eq!(grid.editing, None);
            }
            _ => unreachable!(),
        }
        assert!(reader_is_dirty(&xlsx));

        // XLSX rename draft: whitespace-only cancels (no model change,
        // still clean, rename state cleared); a real name applies and
        // flips dirty. The grid draft is committed against the sheet
        // that was active when it was typed.
        if let ReaderState::Xlsx {
            renaming_sheet,
            rename_draft,
            ..
        } = &mut xlsx
        {
            *renaming_sheet = Some(0);
            *rename_draft = "   ".to_string();
        }
        // Reset the flag (the successful-save path) first so the
        // rename assertions below isolate the rename draft.
        if let ReaderState::Xlsx { dirty, .. } = &mut xlsx {
            *dirty = false;
        }
        commit_reader_draft(&mut xlsx);
        match &xlsx {
            ReaderState::Xlsx {
                doc,
                renaming_sheet,
                rename_draft,
                ..
            } => {
                assert_eq!(doc.sheets[0].name, "Sheet1");
                assert_eq!(*renaming_sheet, None);
                assert!(rename_draft.is_empty());
            }
            _ => unreachable!(),
        }
        assert!(!reader_is_dirty(&xlsx));
        if let ReaderState::Xlsx {
            renaming_sheet,
            rename_draft,
            ..
        } = &mut xlsx
        {
            *renaming_sheet = Some(0);
            *rename_draft = "Data".to_string();
        }
        commit_reader_draft(&mut xlsx);
        match &xlsx {
            ReaderState::Xlsx { doc, .. } => assert_eq!(doc.sheets[0].name, "Data"),
            _ => unreachable!(),
        }
        assert!(reader_is_dirty(&xlsx));
    }

    #[test]
    fn delete_sheet_commit_preserves_rename_of_surviving_sheet() {
        // Delete Sheet path: commit drafts (incl. a rename draft for a
        // surviving non-active sheet) BEFORE removing the active sheet,
        // so the rename survives into the model.
        let mut doc = XlsxDocument {
            sheets: vec![
                XlsxSheet {
                    name: "Sheet1".to_string(),
                    rows: vec![vec![XlsxCell::default()]],
                },
                XlsxSheet {
                    name: "Other".to_string(),
                    rows: vec![vec![XlsxCell::default()]],
                },
            ],
        };
        let mut grid = GridState {
            selected: Some((0, 0)),
            editing: Some((0, 0)),
            draft: "typed".to_string(),
            edit_focus_requested: false,
            scroll_to_cell: None,
            anchor: None,
            range_active: false,
            col_widths: Vec::new(),
            char_w: 0.0,
            col_count: 0,
        };
        let mut renaming_sheet = Some(1);
        let mut rename_draft = "Survivor Renamed".to_string();
        let mut dirty = false;
        commit_xlsx_drafts(
            &mut doc,
            0,
            &mut grid,
            &mut renaming_sheet,
            &mut rename_draft,
            &mut dirty,
        );
        assert!(dirty);
        assert_eq!(renaming_sheet, None);
        assert_eq!(doc.sheets[1].name, "Survivor Renamed");
        doc.sheets.remove(0);
        assert_eq!(doc.sheets.len(), 1);
        assert_eq!(doc.sheets[0].name, "Survivor Renamed");
    }

    #[test]
    fn clear_selection_on_sheet_change_clears_selection_only() {
        let mut grid = GridState {
            selected: Some((5, 5)),
            editing: Some((5, 5)),
            draft: "x".to_string(),
            edit_focus_requested: false,
            scroll_to_cell: None,
            anchor: Some((1, 1)),
            range_active: true,
            col_widths: Vec::new(),
            char_w: 0.0,
            col_count: 0,
        };
        clear_selection_on_sheet_change(&mut grid);
        assert_eq!(grid.selected, None);
        assert_eq!(grid.anchor, None);
        assert!(!grid.range_active);
        // Editing state is reset_grid_editing's job, untouched here.
        assert_eq!(grid.editing, Some((5, 5)));
    }

    #[test]
    fn retarget_reader_path_only_on_match() {
        let mut error = ReaderState::Error {
            path: PathBuf::from("/tmp/old.bin"),
            message: "x".to_string(),
        };
        assert!(!retarget_reader_path(
            &mut error,
            Path::new("/tmp/other.bin"),
            Path::new("/tmp/new.bin")
        ));
        assert_eq!(reader_path(&error), Path::new("/tmp/old.bin"));
        assert!(retarget_reader_path(
            &mut error,
            Path::new("/tmp/old.bin"),
            Path::new("/tmp/new.bin")
        ));
        assert_eq!(reader_path(&error), Path::new("/tmp/new.bin"));

        let mut pdf = ReaderState::Pdf {
            path: PathBuf::from("/tmp/old.pdf"),
            page: 1,
            pages: 3,
            displayed_page: None,
            cache: HashMap::new(),
            cache_order: VecDeque::new(),
            pending: HashSet::new(),
            failed_page: None,
            page_jump_draft: "1".to_string(),
        };
        assert!(retarget_reader_path(
            &mut pdf,
            Path::new("/tmp/old.pdf"),
            Path::new("/tmp/new.pdf")
        ));
        assert_eq!(reader_path(&pdf), Path::new("/tmp/new.pdf"));
    }

    #[test]
    fn retarget_sessions_retargets_background_session() {
        // Index 1 is the active tab; index 0 is a background tab
        // whose path must still follow a rename.
        let mut sessions = vec![
            ReaderState::Error {
                path: PathBuf::from("/tmp/old.bin"),
                message: "x".to_string(),
            },
            ReaderState::Error {
                path: PathBuf::from("/tmp/other.bin"),
                message: "y".to_string(),
            },
        ];
        assert!(retarget_sessions(
            &mut sessions,
            Path::new("/tmp/old.bin"),
            Path::new("/tmp/new.bin")
        ));
        assert_eq!(reader_path(&sessions[0]), Path::new("/tmp/new.bin"));
        assert_eq!(reader_path(&sessions[1]), Path::new("/tmp/other.bin"));
        assert!(!retarget_sessions(
            &mut sessions,
            Path::new("/tmp/absent.bin"),
            Path::new("/tmp/newer.bin")
        ));
    }

    #[test]
    fn apply_grid_op_clears_selection_at_zero_columns_or_rows() {
        let mut doc = CsvDocument {
            rows: vec![vec!["a".to_string()]],
            delimiter: b',',
        };
        let mut grid = GridState {
            selected: Some((0, 0)),
            editing: None,
            draft: String::new(),
            edit_focus_requested: false,
            scroll_to_cell: None,
            anchor: None,
            range_active: false,
            col_widths: Vec::new(),
            char_w: 0.0,
            col_count: 0,
        };
        let mut dirty = false;
        apply_grid_op(
            GridOp::DeleteColumn,
            &mut grid,
            &mut CsvGridAdapter { doc: &mut doc },
            &mut dirty,
        );
        assert!(dirty);
        assert_eq!(doc.rows[0].len(), 0);
        assert_eq!(grid.selected, None);

        let mut doc = CsvDocument {
            rows: vec![vec!["a".to_string()]],
            delimiter: b',',
        };
        let mut grid = GridState {
            selected: Some((0, 0)),
            editing: None,
            draft: String::new(),
            edit_focus_requested: false,
            scroll_to_cell: None,
            anchor: None,
            range_active: false,
            col_widths: Vec::new(),
            char_w: 0.0,
            col_count: 0,
        };
        let mut dirty = false;
        apply_grid_op(
            GridOp::DeleteRow,
            &mut grid,
            &mut CsvGridAdapter { doc: &mut doc },
            &mut dirty,
        );
        assert!(dirty);
        assert!(doc.rows.is_empty());
        assert_eq!(grid.selected, None);

        // AddRow/AddColumn mark dirty; an out-of-bounds delete does not.
        let mut dirty = false;
        apply_grid_op(
            GridOp::AddRow,
            &mut grid,
            &mut CsvGridAdapter { doc: &mut doc },
            &mut dirty,
        );
        assert!(dirty);
        let mut dirty = false;
        let mut stale_grid = GridState {
            selected: Some((99, 0)),
            editing: None,
            draft: String::new(),
            edit_focus_requested: false,
            scroll_to_cell: None,
            anchor: None,
            range_active: false,
            col_widths: Vec::new(),
            char_w: 0.0,
            col_count: 0,
        };
        apply_grid_op(
            GridOp::DeleteRow,
            &mut stale_grid,
            &mut CsvGridAdapter { doc: &mut doc },
            &mut dirty,
        );
        assert!(!dirty);
    }

    #[test]
    fn wrap_reader_error_covers_docx_xlsx_csv() {
        let docx = wrap_reader_error(
            ReaderKind::Docx,
            "missing word/document.xml in DOCX /tmp/a.docx: nope",
        );
        assert!(docx.contains("DOCX"), "unexpected: {docx}");
        assert!(docx.contains("word/document.xml"), "detail kept: {docx}");

        let xlsx = wrap_reader_error(
            ReaderKind::Xlsx,
            "failed to read xlsx workbook /tmp/a.xlsx: bad zip",
        );
        assert!(xlsx.contains("XLSX"), "unexpected: {xlsx}");
        assert!(xlsx.contains("bad zip"), "detail kept: {xlsx}");

        let csv = wrap_reader_error(
            ReaderKind::Csv,
            "/tmp/a.csv: file bukan teks UTF-8: invalid utf-8",
        );
        assert!(csv.contains("UTF-8"), "unexpected: {csv}");
        assert!(csv.contains("invalid utf-8"), "detail kept: {csv}");
    }

    #[test]
    fn docx_guarded_load_corrupt_errs_and_valid_ok() {
        use std::io::Write as _;
        let root = persisted_temp_root("docx-guarded");
        std::fs::create_dir_all(&root).expect("temp dir");

        let corrupt = root.join("corrupt.docx");
        std::fs::write(&corrupt, b"not a zip").expect("corrupt docx");
        assert!(load_docx_guarded(&corrupt).is_err());

        let valid = root.join("valid.docx");
        {
            let file = std::fs::File::create(&valid).expect("valid docx file");
            let mut zip = zip::ZipWriter::new(file);
            zip.start_file(
                "word/document.xml",
                zip::write::SimpleFileOptions::default(),
            )
            .expect("zip entry");
            zip.write_all(
                b"<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body><w:p><w:r><w:t>hi</w:t></w:r></w:p></w:body></w:document>",
            )
            .expect("xml");
            zip.finish().expect("zip finish");
        }
        let doc = load_docx_guarded(&valid).expect("valid minimal docx loads");
        assert_eq!(doc.paragraphs.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn grid_helpers_label_columns_and_unique_sheet_names() {
        assert_eq!(column_label(0), "A");
        assert_eq!(column_label(25), "Z");
        assert_eq!(column_label(26), "AA");
        assert_eq!(column_label(27), "AB");
        assert_eq!(column_label(51), "AZ");
        assert_eq!(column_label(52), "BA");

        let doc = XlsxDocument {
            sheets: vec![
                XlsxSheet {
                    name: "Sheet1".to_string(),
                    rows: Vec::new(),
                },
                XlsxSheet {
                    name: "sheet2".to_string(),
                    rows: Vec::new(),
                },
            ],
        };
        assert_eq!(unique_sheet_name(&doc), "Sheet3");
    }

    #[test]
    fn visible_range_clamps_to_viewport_and_count() {
        // Start / middle / partial-cell spans.
        assert_eq!(visible_range(0.0, 240.0, 24.0, 100), 0..10);
        assert_eq!(visible_range(240.0, 240.0, 24.0, 100), 10..20);
        assert_eq!(visible_range(250.0, 240.0, 24.0, 100), 10..21);
        // End clamps at count; overscroll past the end is empty there.
        assert_eq!(visible_range(2352.0, 240.0, 24.0, 100), 98..100);
        assert_eq!(visible_range(10_000.0, 240.0, 24.0, 100), 100..100);
        // Zero count / zero viewport / zero cell / negative offset.
        assert_eq!(visible_range(0.0, 240.0, 24.0, 0), 0..0);
        assert_eq!(visible_range(240.0, 0.0, 24.0, 100), 10..10);
        assert_eq!(visible_range(240.0, 240.0, 0.0, 100), 0..0);
        assert_eq!(visible_range(-50.0, 240.0, 24.0, 100), 0..10);
        // One-cell overscan expansion, clamped; empty stays empty.
        assert_eq!(expand_visible_range(10..20, 100), 9..21);
        assert_eq!(expand_visible_range(0..10, 100), 0..11);
        assert_eq!(expand_visible_range(99..100, 100), 98..100);
        assert_eq!(expand_visible_range(100..100, 100), 100..100);
    }

    #[test]
    fn grid_cell_rect_strides_by_cell_size_past_gutter_and_header() {
        let widths = vec![110.0, 56.0, 200.0];
        let offsets = column_offsets(&widths);
        assert_eq!(
            grid_cell_rect(0, 0, &offsets, &widths),
            egui::Rect::from_min_size(egui::pos2(36.0, 24.0), egui::vec2(110.0, 24.0))
        );
        assert_eq!(
            grid_cell_rect(1, 2, &offsets, &widths),
            egui::Rect::from_min_size(egui::pos2(36.0 + 166.0, 48.0), egui::vec2(200.0, 24.0))
        );
    }

    #[test]
    fn cell_align_classifies_by_type() {
        // Numbers (signs, commas, decimals, percent, exponent) right.
        for text in [
            "42", "-3.5", "+7", "1,234.56", "50%", "-12.5%", "1e5", "1E-3", " 42 ", "0", "1,000",
        ] {
            assert_eq!(cell_align(text), CellAlign::Right, "{text:?}");
        }
        // Dates (digit-led, `/`/`-` separated) right.
        for text in ["2026-01-15", "15/01/2026", "2026/1/5", "01-02-2000"] {
            assert_eq!(cell_align(text), CellAlign::Right, "{text:?}");
        }
        // Booleans center (case-insensitive, trimmed).
        for text in ["true", "True", "FALSE", " false ", "TrUe"] {
            assert_eq!(cell_align(text), CellAlign::Center, "{text:?}");
        }
        // Text, empty, and non-finite/alphabetic tokens left.
        for text in [
            "", "   ", "hello", "inf", "-inf", "NaN", "infinity", "12a", "2026-", "--1", "1.2.3",
            "trueish", "-abc",
        ] {
            assert_eq!(cell_align(text), CellAlign::Left, "{text:?}");
        }
    }

    #[test]
    fn auto_column_widths_clamps_and_counts_chars() {
        // Empty input / all-empty rows -> no columns.
        assert!(auto_column_widths(&[], 7.0).is_empty());
        assert!(auto_column_widths(&[vec![], vec![]], 7.0).is_empty());
        // Short cols clamp to 56; ragged rows count missing as absent.
        let rows = vec![
            vec!["a".to_string(), "bb".to_string()],
            vec!["cccc".to_string()],
        ];
        assert_eq!(auto_column_widths(&rows, 7.0), vec![56.0, 56.0]);
        // Unclamped: 10 chars * 7 + 16 = 86.
        let rows = vec![vec!["0123456789".to_string()]];
        assert_eq!(auto_column_widths(&rows, 7.0), vec![86.0]);
        // Very long clamps to 420.
        let rows = vec![vec!["x".repeat(200)]];
        assert_eq!(auto_column_widths(&rows, 7.0), vec![420.0]);
        // Unicode length counts chars, not bytes: 10 three-byte
        // chars -> 86, not clamped-by-bytes.
        let rows = vec![vec!["\u{20AC}".repeat(10)]];
        assert_eq!(auto_column_widths(&rows, 7.0), vec![86.0]);
        // char_w <= 0 falls back to 7.0.
        let rows = vec![vec!["0123456789".to_string()]];
        assert_eq!(auto_column_widths(&rows, 0.0), vec![86.0]);
        assert_eq!(auto_column_widths(&rows, -3.0), vec![86.0]);
    }

    #[test]
    fn compute_col_count_empty_and_ragged() {
        assert_eq!(compute_col_count::<String>(&[]), 0);
        assert_eq!(compute_col_count::<String>(&[vec![], vec![]]), 0);
        assert_eq!(
            compute_col_count(&[
                vec!["a".to_string()],
                vec![],
                vec!["a".into(), "b".into(), "c".into()]
            ]),
            3
        );
        // Element-type generic (XLSX cells ride the same helper).
        let rows = vec![vec![XlsxCell::default(); 2]];
        assert_eq!(compute_col_count(&rows), 2);
    }

    #[test]
    fn docx_view_jobs_key_buckets_width_and_version() {
        let font = egui::FontId::monospace(14.0);
        let key = |version, width| {
            DocxViewJobsKey::new(
                version,
                width,
                &font,
                egui::Color32::WHITE,
                egui::Color32::LIGHT_GRAY,
            )
        };
        // Same 64px bucket (100/64=1, 103/64=1, 127/64=1) hits; the
        // next bucket misses. A scrollbar-width shift (~16px) from
        // 100px stays inside the bucket.
        assert_eq!(key(1, 100.0), key(1, 103.0));
        assert_eq!(key(1, 100.0), key(1, 116.0));
        assert_eq!(key(1, 100.0), key(1, 127.0));
        assert_ne!(key(1, 100.0), key(1, 128.0));
        // A model-version bump always misses.
        assert_ne!(key(1, 100.0), key(2, 100.0));
        assert_eq!(docx_width_bucket(0.0), 0);
        assert_eq!(docx_width_bucket(-5.0), 0);
        assert_eq!(docx_width_bucket(f32::NAN), 0);
    }

    #[test]
    fn visible_range_var_finds_intersecting_columns() {
        // Widths 50/30/70/60 -> offsets below, total 210.
        let offsets = vec![0.0, 50.0, 80.0, 150.0];
        let total = 210.0;
        // Middle window [60, 110) covers cols 1 and 2.
        assert_eq!(visible_range_var(&offsets, total, 60.0, 50.0), 1..3);
        // Window starting exactly at a column edge [50, 80): only
        // col 1 (col 2 starts at the far edge, excluded).
        assert_eq!(visible_range_var(&offsets, total, 50.0, 30.0), 1..2);
        // Window from the very start.
        assert_eq!(visible_range_var(&offsets, total, 0.0, 50.0), 0..1);
        // Overscroll past the end clamps to empty at count.
        assert_eq!(visible_range_var(&offsets, total, 999.0, 50.0), 4..4);
        // Exactly at total also empty at count.
        assert_eq!(visible_range_var(&offsets, total, 210.0, 50.0), 4..4);
        // Zero viewport: empty at the column containing scroll.
        assert_eq!(visible_range_var(&offsets, total, 60.0, 0.0), 1..1);
        assert_eq!(visible_range_var(&offsets, total, 60.0, -5.0), 1..1);
        // Negative scroll clamps to the start.
        assert_eq!(visible_range_var(&offsets, total, -20.0, 60.0), 0..2);
        // Single column.
        assert_eq!(visible_range_var(&[0.0], 80.0, 10.0, 20.0), 0..1);
        assert_eq!(visible_range_var(&[0.0], 80.0, 90.0, 20.0), 1..1);
        // No columns.
        assert_eq!(visible_range_var(&[], 0.0, 0.0, 100.0), 0..0);
    }

    #[test]
    fn commit_grows_column_only_when_text_outgrows_it() {
        let mut doc = CsvDocument {
            rows: vec![vec!["a".to_string()]],
            delimiter: b',',
        };
        let mut grid = GridState {
            selected: Some((0, 0)),
            editing: Some((0, 0)),
            draft: "0123456789ABCDEF".to_string(),
            col_widths: vec![56.0],
            char_w: 7.0,
            ..Default::default()
        };
        let mut dirty = false;
        commit_grid_draft(&mut grid, &mut CsvGridAdapter { doc: &mut doc }, &mut dirty);
        assert!(dirty);
        // 16 chars * 7 + 16 = 128 > 56 -> grown.
        assert_eq!(grid.col_widths, vec![128.0]);
        // A short commit never shrinks a wide column.
        grid.editing = Some((0, 0));
        grid.draft = "x".to_string();
        commit_grid_draft(&mut grid, &mut CsvGridAdapter { doc: &mut doc }, &mut dirty);
        assert_eq!(grid.col_widths, vec![128.0]);
        // Growth past the cap clamps at 420.
        grid.editing = Some((0, 0));
        grid.draft = "y".repeat(200);
        commit_grid_draft(&mut grid, &mut CsvGridAdapter { doc: &mut doc }, &mut dirty);
        assert_eq!(grid.col_widths, vec![420.0]);
    }

    #[test]
    fn identical_draft_commit_does_not_mark_dirty() {
        // CSV: committing the text already in the cell is clean.
        let mut csv = ReaderState::Csv {
            path: PathBuf::from("/tmp/a.csv"),
            doc: CsvDocument {
                rows: vec![vec!["same".to_string()]],
                delimiter: b',',
            },
            dirty: false,
            save_error: None,
            confirm_close: false,
            grid: GridState {
                selected: Some((0, 0)),
                editing: Some((0, 0)),
                draft: "same".to_string(),
                edit_focus_requested: false,
                scroll_to_cell: None,
                anchor: None,
                range_active: false,
                col_widths: Vec::new(),
                char_w: 0.0,
                col_count: 0,
            },
        };
        commit_reader_draft(&mut csv);
        assert!(!reader_is_dirty(&csv));

        // XLSX: committing the identical formula text is clean and
        // preserves the cached baseline value.
        let mut xlsx = ReaderState::Xlsx {
            path: PathBuf::from("/tmp/a.xlsx"),
            doc: XlsxDocument {
                sheets: vec![XlsxSheet {
                    name: "Sheet1".to_string(),
                    rows: vec![vec![XlsxCell {
                        value: "3.5".to_string(),
                        formula: Some("=SUM(A1:A1)".to_string()),
                        ..Default::default()
                    }]],
                }],
            },
            dirty: false,
            active_sheet: 0,
            save_error: None,
            confirm_close: false,
            grid: GridState {
                selected: Some((0, 0)),
                editing: Some((0, 0)),
                draft: "=SUM(A1:A1)".to_string(),
                edit_focus_requested: false,
                scroll_to_cell: None,
                anchor: None,
                range_active: false,
                col_widths: Vec::new(),
                char_w: 0.0,
                col_count: 0,
            },
            renaming_sheet: None,
            rename_draft: String::new(),
            formula_bar_draft: String::new(),
            formula_bar_for: None,
            formula_bar_focused: false,
            name_box_draft: String::new(),
            xlsx_font_draft: String::new(),
            xlsx_font_size_draft: String::new(),
            xlsx_font_name_focused: false,
            xlsx_font_size_focused: false,
        };
        commit_reader_draft(&mut xlsx);
        assert!(!reader_is_dirty(&xlsx));
        match &xlsx {
            ReaderState::Xlsx { doc, .. } => {
                assert_eq!(doc.sheets[0].rows[0][0].value, "3.5");
                assert_eq!(
                    doc.sheets[0].rows[0][0].formula.as_deref(),
                    Some("=SUM(A1:A1)")
                );
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn fit_dimensions_caps_longest_side_without_upscale() {
        // Wide / tall downscale, aspect preserved.
        assert_eq!(fit_dimensions(4400, 2200, 2200), (2200, 1100));
        assert_eq!(fit_dimensions(1100, 4400, 2200), (550, 2200));
        // Exact fit and smaller inputs are unchanged (no upscale).
        assert_eq!(fit_dimensions(2200, 1000, 2200), (2200, 1000));
        assert_eq!(fit_dimensions(800, 600, 2200), (800, 600));
        assert_eq!(fit_dimensions(1, 1, 2200), (1, 1));
        assert_eq!(fit_dimensions(0, 0, 2200), (1, 1));
        // Odd ratio floors the short side but keeps it >= 1.
        assert_eq!(fit_dimensions(2201, 3, 2200), (2200, 2));
        assert_eq!(fit_dimensions(10000, 1, 2200), (2200, 1));
    }

    #[test]
    fn line_ranges_cover_text_exactly_incl_last_line_and_crlf() {
        assert_eq!(compute_line_ranges(""), Vec::<(usize, usize)>::new());
        assert_eq!(compute_line_ranges("abc"), vec![(0, 3)]);
        assert_eq!(compute_line_ranges("a\nbc\n"), vec![(0, 2), (2, 5)]);
        assert_eq!(compute_line_ranges("a\n\n"), vec![(0, 2), (2, 3)]);
        assert_eq!(compute_line_ranges("\n"), vec![(0, 1)]);
        assert_eq!(compute_line_ranges("a\r\nb"), vec![(0, 3), (3, 4)]);
        // Ranges tile the text with no gaps/overlaps.
        let text = "one\ntwo\r\nthree";
        let ranges = compute_line_ranges(text);
        let joined: String = ranges
            .iter()
            .map(|&(s, e)| &text[s..e])
            .collect::<Vec<_>>()
            .concat();
        assert_eq!(joined, text);
        // Display slices strip LF and CRLF endings.
        assert_eq!(line_display_slice(text, ranges[0]), "one");
        assert_eq!(line_display_slice(text, ranges[1]), "two");
        assert_eq!(line_display_slice(text, ranges[2]), "three");
        assert_eq!(line_display_slice("x\n", (0, 2)), "x");
        assert_eq!(line_display_slice("x\r\n", (0, 3)), "x");
        assert_eq!(line_display_slice("\n", (0, 1)), "");
    }

    #[test]
    fn docx_layout_jobs_group_by_alignment_with_heading_sizes() {
        let para = |text: &str, alignment: DocxAlignment, heading: Option<u8>| DocxParagraph {
            text: text.to_string(),
            heading_level: heading,
            in_table: false,
            style_id: None,
            bold: false,
            italic: false,
            underline: false,
            font_name: None,
            font_size_pt: None,
            alignment,
        };
        let paras = vec![
            para("Title", DocxAlignment::Left, Some(1)),
            para("body", DocxAlignment::Left, None),
            para("centered", DocxAlignment::Center, None),
            para("justified", DocxAlignment::Justify, None),
            para("right", DocxAlignment::Right, Some(2)),
        ];
        let font = egui::FontId::monospace(14.0);
        let jobs = build_docx_layout_jobs(
            &paras,
            &font,
            egui::Color32::WHITE,
            egui::Color32::LIGHT_GRAY,
            400.0,
        );
        // Consecutive same-alignment paragraphs share one job.
        assert_eq!(jobs.len(), 4);
        assert_eq!(jobs[0].halign, egui::Align::Min);
        assert!(!jobs[0].justify);
        assert_eq!(jobs[1].halign, egui::Align::Center);
        assert_eq!(jobs[2].halign, egui::Align::Min);
        assert!(jobs[2].justify);
        assert_eq!(jobs[3].halign, egui::Align::Max);
        // Heading sizes follow the old per-paragraph mapping.
        let h1 = jobs[0]
            .sections
            .iter()
            .find(|s| jobs[0].text[s.byte_range.clone()] == *"Title")
            .expect("H1 section");
        assert_eq!(h1.format.font_id.size, 22.0);
        let h2 = jobs[3]
            .sections
            .iter()
            .find(|s| jobs[3].text[s.byte_range.clone()] == *"right")
            .expect("H2 section");
        assert_eq!(h2.format.font_id.size, 18.0);
        // The grouped job text equals the paragraph texts joined by breaks.
        assert_eq!(jobs[0].text, "Title\n\nbody");
    }

    #[test]
    fn absolutize_absolute_path_passthrough() {
        let p = Path::new("/tmp/some/dir/main.py");
        assert_eq!(absolutize(p), p);
    }

    #[test]
    fn absolutize_relative_path_becomes_absolute() {
        let abs = absolutize(Path::new("sub/dir/main.py"));
        assert!(abs.is_absolute(), "{abs:?}");
        assert_eq!(
            abs.file_name().and_then(|n| n.to_str()),
            Some("main.py"),
            "{abs:?}"
        );
        assert_eq!(
            abs.parent()
                .and_then(|parent| parent.file_name())
                .and_then(|n| n.to_str()),
            Some("dir"),
            "{abs:?}"
        );
    }

    #[test]
    fn push_output_line_caps_at_max_and_drops_oldest() {
        let mut lines: Vec<RunOutputLine> = Vec::new();
        for i in 0..(RUN_OUTPUT_MAX_LINES + 3) {
            push_output_line(&mut lines, (RunLineKind::Stdout, i.to_string()));
        }
        assert_eq!(lines.len(), RUN_OUTPUT_MAX_LINES);
        assert_eq!(lines.first().map(|(_, t)| t.as_str()), Some("3"));
        assert_eq!(
            lines.last().map(|(_, t)| t.as_str()),
            Some((RUN_OUTPUT_MAX_LINES + 2).to_string().as_str())
        );
    }

    #[test]
    fn run_status_texts_format() {
        assert_eq!(finished_status_text(Some(0)), "Finished");
        assert_eq!(finished_status_text(Some(3)), "Exited with code 3");
        assert_eq!(finished_status_text(None), "Stopped");
        assert_eq!(failed_status_text("boom"), "Failed: boom");
        let formatted = format_run_start_error("nope");
        assert!(formatted.contains("gagal dijalankan"), "{formatted}");
        assert!(formatted.contains("Detail: nope"), "{formatted}");
        let failed = failed_run_ui(&formatted);
        assert!(!failed.running);
        assert!(failed.failed);
        assert!(failed.handle.is_none());
        assert_eq!(failed.lines.len(), 2);
        assert!(failed
            .lines
            .iter()
            .all(|(kind, _)| *kind == RunLineKind::Stderr));
    }

    #[test]
    fn stdin_submit_allowed_truth_table() {
        assert!(stdin_submit_allowed(true, false));
        assert!(!stdin_submit_allowed(true, true));
        assert!(!stdin_submit_allowed(false, false));
        assert!(!stdin_submit_allowed(false, true));
    }

    #[test]
    fn stdin_draft_submit_and_eof_guards_without_handle() {
        // Synthetic state (no spawned program): running but no
        // handle exercises the not-running Err path — draft kept,
        // dim-red error line appended.
        let mut state = RunUiState {
            handle: None,
            lines: Vec::new(),
            running: true,
            status: None,
            failed: false,
            output_changed: false,
            input_draft: "halo".to_string(),
            stdin_closed: false,
            run_used_pty: false,
            run_cwd: PathBuf::from("."),
            pty_size: (120, 32),
        };
        assert!(!submit_stdin_draft(&mut state));
        assert_eq!(state.input_draft, "halo");
        assert_eq!(state.lines.len(), 1);
        assert_eq!(state.lines[0].0, RunLineKind::InputError);
        assert!(state.output_changed);

        // EOF closes stdin for this run and marks the panel.
        close_run_stdin(&mut state);
        assert!(state.stdin_closed);
        assert_eq!(state.lines[1].0, RunLineKind::Marker);

        // Once closed, submit/EOF are no-ops: draft kept, no lines.
        let line_count = state.lines.len();
        assert!(!submit_stdin_draft(&mut state));
        close_run_stdin(&mut state);
        assert_eq!(state.input_draft, "halo");
        assert_eq!(state.lines.len(), line_count);

        // Terminal state likewise refuses submit/EOF.
        state.running = false;
        state.stdin_closed = false;
        assert!(!submit_stdin_draft(&mut state));
        close_run_stdin(&mut state);
        assert!(!state.stdin_closed);
        assert_eq!(state.lines.len(), line_count);
    }

    #[test]
    fn strip_ansi_removes_csi_osc_and_escapes() {
        assert_eq!(strip_ansi("\u{1b}[1;31mred\u{1b}[0m plain"), "red plain");
        assert_eq!(strip_ansi("\u{1b}[38;5;196mX\u{1b}[m"), "X");
        // OSC hyperlink terminated by BEL, and by ST (ESC \).
        assert_eq!(
            strip_ansi("\u{1b}]8;;http://example.com\u{7}link\u{1b}]8;;\u{7}"),
            "link"
        );
        assert_eq!(strip_ansi("\u{1b}]0;title\u{1b}\\after"), "after");
        assert_eq!(strip_ansi("plain text"), "plain text");
        assert_eq!(strip_ansi("héllo→world"), "héllo→world");
        // Incomplete trailing escapes dropped safely.
        assert_eq!(strip_ansi("abc\u{1b}"), "abc");
        assert_eq!(strip_ansi("abc\u{1b}[31"), "abc");
        assert_eq!(strip_ansi(""), "");
        // Single-char escape (ESC + byte in @-_).
        assert_eq!(strip_ansi("a\u{1b}Mb"), "ab");
    }

    fn location_test_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "folder-ui-loc-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time before epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("src")).expect("temp loc dir");
        std::fs::write(dir.join("src").join("main.rs"), b"fn main(){}").unwrap();
        std::fs::write(dir.join("main.c"), b"int main(void){return 0;}").unwrap();
        std::fs::write(dir.join("script.py"), b"raise SystemExit(1)\n").unwrap();
        dir
    }

    #[test]
    fn parse_location_ref_rustc_gcc_python_and_false_positives() {
        let dir = location_test_dir("cases");
        // rustc `-->` line:col style, relative to cwd.
        assert_eq!(
            parse_location_ref("  --> src/main.rs:12:5", &dir),
            Some((dir.join("src/main.rs"), 12))
        );
        // gcc `path:line:col: error:` style.
        assert_eq!(
            parse_location_ref("main.c:42:10: error: boom", &dir),
            Some((dir.join("main.c"), 42))
        );
        // Line-only variant (no column).
        assert_eq!(
            parse_location_ref("src/main.rs:12", &dir),
            Some((dir.join("src/main.rs"), 12))
        );
        // Python traceback style, relative and absolute paths.
        assert_eq!(
            parse_location_ref("  File \"script.py\", line 7, in <module>", &dir),
            Some((dir.join("script.py"), 7))
        );
        let abs_py = dir.join("script.py");
        assert_eq!(
            parse_location_ref(&format!("  File \"{}\", line 3", abs_py.display()), &dir),
            Some((abs_py, 3))
        );
        // No source extension / no path: ordinary output stays unlinked.
        assert_eq!(parse_location_ref("hello 12:30", &dir), None);
        assert_eq!(parse_location_ref("time 12:30 done", &dir), None);
        assert_eq!(parse_location_ref("just some output", &dir), None);
        // Known extension but the file does not exist: not clickable.
        assert_eq!(parse_location_ref("nope.rs:9:1", &dir), None);
        assert_eq!(parse_location_ref("missing/main.rs:9", &dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn line_offsets_are_byte_and_char_based() {
        let text = "ab\ncdé\nx";
        assert_eq!(line_byte_offset(text, 1), 0);
        assert_eq!(line_char_offset(text, 1), 0);
        assert_eq!(line_byte_offset(text, 2), 3);
        assert_eq!(line_char_offset(text, 2), 3);
        // é is 2 bytes: line 3 starts at byte 8, char 7.
        assert_eq!(line_byte_offset(text, 3), 8);
        assert_eq!(line_char_offset(text, 3), 7);
        assert_eq!(line_byte_offset(text, 99), text.len());
        assert_eq!(line_byte_offset("", 4), 0);
    }

    #[test]
    fn pty_size_for_area_clamps() {
        assert_eq!(pty_size_for_area(800.0, 400.0, 8.0, 16.0), (100, 25));
        assert_eq!(pty_size_for_area(10.0, 10.0, 8.0, 16.0), (10, 5));
        assert_eq!(pty_size_for_area(80.0, 80.0, 0.0, 0.0), (10, 5));
        assert_eq!(pty_size_for_area(0.0, 0.0, 8.0, 16.0), (10, 5));
    }

    #[test]
    fn pty_size_after_resize_retries_on_error() {
        // Success records the desired size.
        assert_eq!(pty_size_after_resize((120, 32), (100, 25), true), (100, 25));
        // Failure (no PTY master yet / first frame) keeps the
        // stored size so the next frame retries the same bucket.
        assert_eq!(
            pty_size_after_resize((120, 32), (100, 25), false),
            (120, 32)
        );
        assert_eq!(
            pty_size_after_resize((100, 25), (100, 25), false),
            (100, 25)
        );
    }

    #[test]
    fn key_to_bytes_maps_non_text_and_modifier_keys() {
        let none = egui::Modifiers::default();
        let ctrl = egui::Modifiers {
            ctrl: true,
            ..Default::default()
        };
        let alt = egui::Modifiers {
            alt: true,
            ..Default::default()
        };
        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        // Editing/navigation keys.
        assert_eq!(key_to_bytes(egui::Key::Enter, &none), Some(b"\r".to_vec()));
        assert_eq!(key_to_bytes(egui::Key::Backspace, &none), Some(vec![0x7f]));
        assert_eq!(key_to_bytes(egui::Key::Tab, &none), Some(b"\t".to_vec()));
        assert_eq!(
            key_to_bytes(egui::Key::Tab, &shift),
            Some(b"\x1b[Z".to_vec())
        );
        assert_eq!(key_to_bytes(egui::Key::Escape, &none), Some(vec![0x1b]));
        assert_eq!(
            key_to_bytes(egui::Key::ArrowUp, &none),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            key_to_bytes(egui::Key::ArrowDown, &none),
            Some(b"\x1b[B".to_vec())
        );
        assert_eq!(
            key_to_bytes(egui::Key::ArrowRight, &none),
            Some(b"\x1b[C".to_vec())
        );
        assert_eq!(
            key_to_bytes(egui::Key::ArrowLeft, &none),
            Some(b"\x1b[D".to_vec())
        );
        assert_eq!(
            key_to_bytes(egui::Key::Home, &none),
            Some(b"\x1b[H".to_vec())
        );
        assert_eq!(
            key_to_bytes(egui::Key::End, &none),
            Some(b"\x1b[F".to_vec())
        );
        assert_eq!(
            key_to_bytes(egui::Key::PageUp, &none),
            Some(b"\x1b[5~".to_vec())
        );
        assert_eq!(
            key_to_bytes(egui::Key::PageDown, &none),
            Some(b"\x1b[6~".to_vec())
        );
        assert_eq!(
            key_to_bytes(egui::Key::Delete, &none),
            Some(b"\x1b[3~".to_vec())
        );
        assert_eq!(
            key_to_bytes(egui::Key::Insert, &none),
            Some(b"\x1b[2~".to_vec())
        );
        // Function keys.
        assert_eq!(key_to_bytes(egui::Key::F1, &none), Some(b"\x1bOP".to_vec()));
        assert_eq!(key_to_bytes(egui::Key::F4, &none), Some(b"\x1bOS".to_vec()));
        assert_eq!(
            key_to_bytes(egui::Key::F5, &none),
            Some(b"\x1b[15~".to_vec())
        );
        assert_eq!(
            key_to_bytes(egui::Key::F12, &none),
            Some(b"\x1b[24~".to_vec())
        );
        // Ctrl chords: letter offset, plus Ctrl+Space NUL.
        assert_eq!(key_to_bytes(egui::Key::C, &ctrl), Some(vec![0x03]));
        assert_eq!(key_to_bytes(egui::Key::D, &ctrl), Some(vec![0x04]));
        assert_eq!(key_to_bytes(egui::Key::Z, &ctrl), Some(vec![0x1a]));
        assert_eq!(key_to_bytes(egui::Key::L, &ctrl), Some(vec![0x0c]));
        assert_eq!(key_to_bytes(egui::Key::U, &ctrl), Some(vec![0x15]));
        assert_eq!(key_to_bytes(egui::Key::W, &ctrl), Some(vec![0x17]));
        assert_eq!(key_to_bytes(egui::Key::A, &ctrl), Some(vec![0x01]));
        assert_eq!(key_to_bytes(egui::Key::Space, &ctrl), Some(vec![0x00]));
        // Alt+letter is ESC-prefixed meta (lowercase).
        assert_eq!(key_to_bytes(egui::Key::B, &alt), Some(vec![0x1b, b'b']));
        assert_eq!(key_to_bytes(egui::Key::X, &alt), Some(vec![0x1b, b'x']));
        // Plain printable keys are the Text-event path: no bytes
        // here, or typing would double-send.
        assert_eq!(key_to_bytes(egui::Key::A, &none), None);
        assert_eq!(key_to_bytes(egui::Key::Num5, &none), None);
        assert_eq!(key_to_bytes(egui::Key::Space, &none), None);
    }

    #[test]
    fn run_line_echo_and_error_colors_differ_from_streams() {
        assert_ne!(
            run_line_color(RunLineKind::InputEcho),
            run_line_color(RunLineKind::Stdout)
        );
        assert_ne!(
            run_line_color(RunLineKind::InputError),
            run_line_color(RunLineKind::Stderr)
        );
        assert_ne!(
            run_line_color(RunLineKind::InputError),
            run_line_color(RunLineKind::Marker)
        );
    }

    #[test]
    fn format_cell_display_applies_number_codes() {
        let cell = |value: &str, code: Option<&str>| XlsxCell {
            value: value.to_string(),
            number_format: code.map(str::to_string),
            ..Default::default()
        };
        assert_eq!(format_cell_display(&cell("Pi", Some("0"))), "Pi");
        assert_eq!(format_cell_display(&cell("3.6", Some("0"))), "4");
        assert_eq!(format_cell_display(&cell("-3.6", Some("0"))), "-4");
        assert_eq!(format_cell_display(&cell("3.14159", Some("0.00"))), "3.14");
        assert_eq!(
            format_cell_display(&cell("1234567.5", Some("#,##0"))),
            "1,234,568"
        );
        assert_eq!(
            format_cell_display(&cell("-1234567.891", Some("#,##0"))),
            "-1,234,568"
        );
        assert_eq!(
            format_cell_display(&cell("1234567.891", Some("#,##0.00"))),
            "1,234,567.89"
        );
        assert_eq!(
            format_cell_display(&cell("999.9", Some("#,##0.00"))),
            "999.90"
        );
        assert_eq!(format_cell_display(&cell("0.356", Some("0%"))), "36%");
        assert_eq!(
            format_cell_display(&cell("0.3567", Some("0.00%"))),
            "35.67%"
        );
        assert_eq!(format_cell_display(&cell("-0.5", Some("0%"))), "-50%");
        // No code / General / unknown code / non-numeric: raw text.
        assert_eq!(format_cell_display(&cell("3.50", None)), "3.50");
        assert_eq!(format_cell_display(&cell("3.50", Some("General"))), "3.50");
        assert_eq!(
            format_cell_display(&cell("2026-01-02", Some("yyyy-mm-dd"))),
            "2026-01-02"
        );
        assert_eq!(format_cell_display(&cell("abc", Some("0.00"))), "abc");
        assert_eq!(format_cell_display(&cell("", Some("0"))), "");
    }

    #[test]
    fn format_cell_display_formula_cells_use_cached_value_with_format() {
        let cell = XlsxCell {
            value: "0.5".to_string(),
            formula: Some("=1/2".to_string()),
            number_format: Some("0%".to_string()),
            ..Default::default()
        };
        assert_eq!(format_cell_display(&cell), "50%");
        let plain = XlsxCell {
            formula: Some("=SUM(A1:A2)".to_string()),
            ..cell.clone()
        };
        assert_eq!(format_cell_display(&plain), "50%");
        let no_format = XlsxCell {
            number_format: None,
            ..plain
        };
        assert_eq!(format_cell_display(&no_format), "0.5");
    }

    #[test]
    fn is_date_format_code_detects_date_and_time_codes() {
        assert!(is_date_format_code("yyyy-mm-dd"));
        assert!(is_date_format_code("m/d/yyyy"));
        assert!(is_date_format_code("mm/yyyy"));
        assert!(is_date_format_code("hh:mm:ss"));
        assert!(is_date_format_code("mm:ss"));
        assert!(is_date_format_code("h:mm AM/PM"));
        assert!(is_date_format_code("YYYY-MM-DD"));
        assert!(!is_date_format_code("0.00"));
        assert!(!is_date_format_code("0%"));
        assert!(!is_date_format_code("#,##0.00"));
        assert!(!is_date_format_code("General"));
        // Quoted literal letters do not make a numeric code a date.
        assert!(!is_date_format_code("0.00 \"days\""));
        // Bracketed prefixes never count toward detection: `[Red]`
        // contains a `d`, but it is a colour instruction.
        assert!(!is_date_format_code("[Red]#,##0.00"));
        assert!(is_date_format_code("[Red]yyyy-mm-dd"));
        assert!(is_date_format_code("[$-409]mm/yyyy"));
        // Elapsed-time brackets are not clock-date codes.
        assert!(!is_date_format_code("[h]:mm:ss"));
        assert!(!is_date_format_code("[HH]:mm"));
    }

    #[test]
    fn format_excel_date_formats_serials() {
        // 44927 = 2023-01-01, 45292 = 2024-01-01 (Excel serials).
        assert_eq!(
            format_excel_date(44927.0, "yyyy-mm-dd").as_deref(),
            Some("2023-01-01")
        );
        assert_eq!(
            format_excel_date(45292.5, "yyyy-mm-dd hh:mm").as_deref(),
            Some("2024-01-01 12:00")
        );
        assert_eq!(
            format_excel_date(44927.0, "m/d/yyyy").as_deref(),
            Some("1/1/2023")
        );
        assert_eq!(
            format_excel_date(44927.0, "yy-mm-dd").as_deref(),
            Some("23-01-01")
        );
        assert_eq!(
            format_excel_date(0.75, "hh:mm:ss").as_deref(),
            Some("18:00:00")
        );
        // Minutes vs month: after `hh` it is minutes, elsewhere month.
        assert_eq!(
            format_excel_date(45292.5, "yyyy-mm-dd hh:mm").as_deref(),
            Some("2024-01-01 12:00")
        );
        assert_eq!(
            format_excel_date(45292.0, "mm/yyyy").as_deref(),
            Some("01/2024")
        );
        // Before `ss` it is minutes (time-only code, no date fields).
        assert_eq!(
            format_excel_date(3661.0 / 86_400.0, "mm:ss").as_deref(),
            Some("01:01")
        );
        assert_eq!(
            format_excel_date(3661.0 / 86_400.0, "m:ss").as_deref(),
            Some("1:01")
        );
        // AM/PM switch.
        assert_eq!(
            format_excel_date(0.75, "h:mm AM/PM").as_deref(),
            Some("6:00 PM")
        );
        assert_eq!(
            format_excel_date(0.0, "h:mm AM/PM").as_deref(),
            Some("12:00 AM")
        );
        assert_eq!(
            format_excel_date(0.75, "hh:mm a/p").as_deref(),
            Some("06:00 P")
        );
        // Quoted literals copy verbatim and are not tokenised.
        assert_eq!(
            format_excel_date(44927.0, "yyyy\" year\"").as_deref(),
            Some("2023 year")
        );
        assert_eq!(
            format_excel_date(44927.0, "d \"day\" m").as_deref(),
            Some("1 day 1")
        );
        // Seconds round up and carry into the next day.
        assert_eq!(
            format_excel_date(44927.0 + 86_399.9 / 86_400.0, "yyyy-mm-dd hh:mm:ss").as_deref(),
            Some("2023-01-02 00:00:00")
        );
        // Serial 0 is the epoch itself (1899-12-30).
        assert_eq!(
            format_excel_date(0.0, "yyyy-mm-dd").as_deref(),
            Some("1899-12-30")
        );
        // Bracketed prefixes are dropped, never tokenised as fields.
        assert_eq!(
            format_excel_date(44927.0, "[Red]yyyy-mm-dd").as_deref(),
            Some("2023-01-01")
        );
        assert_eq!(
            format_excel_date(45292.0, "[$-409]yyyy-mm-dd").as_deref(),
            Some("2024-01-01")
        );
        // Elapsed `[h]`/`[hh]` codes are not formattable here.
        assert_eq!(format_excel_date(0.75, "[h]:mm:ss"), None);
        assert_eq!(format_excel_date(0.75, "[hh]:mm"), None);
        // Negative / non-finite serials have no date rendering.
        assert_eq!(format_excel_date(-1.0, "yyyy-mm-dd"), None);
        assert_eq!(format_excel_date(f64::NAN, "yyyy-mm-dd"), None);
        assert_eq!(format_excel_date(f64::INFINITY, "yyyy-mm-dd"), None);
    }

    #[test]
    fn format_cell_display_applies_date_codes() {
        let cell = |value: &str, code: Option<&str>| XlsxCell {
            value: value.to_string(),
            number_format: code.map(str::to_string),
            ..Default::default()
        };
        assert_eq!(
            format_cell_display(&cell("44927", Some("yyyy-mm-dd"))),
            "2023-01-01"
        );
        assert_eq!(
            format_cell_display(&cell("0.75", Some("hh:mm:ss"))),
            "18:00:00"
        );
        // Negative serial passes the raw text through.
        assert_eq!(format_cell_display(&cell("-1", Some("yyyy-mm-dd"))), "-1");
        // A date code over a non-numeric value stays raw (also the
        // pre-existing `2026-01-02` case above).
        assert_eq!(
            format_cell_display(&cell("tomorrow", Some("yyyy-mm-dd"))),
            "tomorrow"
        );
        // Formula cells format their cached serial too.
        let formula = XlsxCell {
            value: "45292.5".to_string(),
            formula: Some("=DATE(2024,1,1)+0.5".to_string()),
            number_format: Some("yyyy-mm-dd hh:mm".to_string()),
            ..Default::default()
        };
        assert_eq!(format_cell_display(&formula), "2024-01-01 12:00");
        // Bracketed colour prefix: dropped for dates, and a numeric
        // code with a prefix falls back to the raw value (exact-match
        // numeric codes do not include the prefix) — never `[Re…`
        // corruption from tokenising the `d` in `Red`.
        assert_eq!(
            format_cell_display(&cell("44927", Some("[Red]yyyy-mm-dd"))),
            "2023-01-01"
        );
        assert_eq!(
            format_cell_display(&cell("1234.5", Some("[Red]#,##0.00"))),
            "1234.5"
        );
        // Elapsed-time code passes the raw serial through.
        assert_eq!(
            format_cell_display(&cell("0.75", Some("[h]:mm:ss"))),
            "0.75"
        );
    }

    #[test]
    fn resolve_cell_align_prefers_header_then_explicit_then_heuristic() {
        // CSV header row always centers, even over a numeric heuristic.
        assert_eq!(
            resolve_cell_align(true, Some(CellAlign::Left), "42"),
            CellAlign::Center
        );
        // Explicit XLSX alignment wins over the type heuristic.
        assert_eq!(
            resolve_cell_align(false, Some(CellAlign::Left), "42"),
            CellAlign::Left
        );
        assert_eq!(
            resolve_cell_align(false, Some(CellAlign::Right), "hello"),
            CellAlign::Right
        );
        assert_eq!(
            resolve_cell_align(false, Some(CellAlign::Center), "42"),
            CellAlign::Center
        );
        // General falls back to the heuristic.
        assert_eq!(resolve_cell_align(false, None, "42"), CellAlign::Right);
        assert_eq!(resolve_cell_align(false, None, "hello"), CellAlign::Left);
    }

    #[test]
    fn xlsx_visual_style_maps_fill_align_and_wrap() {
        let mut sheet = XlsxSheet {
            name: "S".to_string(),
            rows: vec![vec![
                XlsxCell::default(),
                XlsxCell {
                    fill_color: Some("#FF8800".to_string()),
                    alignment: XlsxAlign::Center,
                    wrap_text: true,
                    ..Default::default()
                },
                XlsxCell {
                    fill_color: Some("not-a-color".to_string()),
                    alignment: XlsxAlign::Right,
                    ..Default::default()
                },
            ]],
        };
        let adapter = XlsxGridAdapter { sheet: &mut sheet };
        // Plain cell: the cheap default (no fill/align/wrap).
        assert_eq!(adapter.cell_visual_style(0, 0), GridCellVisual::default());
        assert_eq!(
            adapter.cell_visual_style(0, 1),
            GridCellVisual {
                fill: Some(egui::Color32::from_rgb(0xFF, 0x88, 0x00)),
                align: Some(CellAlign::Center),
                wrap: true,
            }
        );
        // Invalid fill parses to no fill; alignment still applies.
        assert_eq!(
            adapter.cell_visual_style(0, 2),
            GridCellVisual {
                fill: None,
                align: Some(CellAlign::Right),
                wrap: false,
            }
        );
        // Missing cells are plain.
        assert_eq!(adapter.cell_visual_style(9, 9), GridCellVisual::default());
    }

    #[test]
    fn fill_text_color_picks_dark_text_on_light_fills() {
        let dark = egui::Color32::from_rgb(24, 24, 24);
        // Light fills (the common Excel highlights) need dark text.
        assert_eq!(
            fill_text_color(egui::Color32::from_rgb(255, 255, 255)),
            Some(dark)
        );
        assert_eq!(
            fill_text_color(egui::Color32::from_rgb(255, 255, 0xE0)),
            Some(dark)
        );
        assert_eq!(
            fill_text_color(egui::Color32::from_rgb(255, 255, 0)),
            Some(dark)
        );
        // Dark fills keep the theme text colour (None).
        assert_eq!(fill_text_color(egui::Color32::from_rgb(0, 0, 0)), None);
        assert_eq!(
            fill_text_color(egui::Color32::from_rgb(0x20, 0x20, 0x80)),
            None
        );
        // Boundary (documented threshold > 0.6 perceived brightness):
        // grey 153 is exactly 0.6 -> theme text; 154 is just over.
        assert_eq!(fill_text_color(egui::Color32::from_gray(153)), None);
        assert_eq!(fill_text_color(egui::Color32::from_gray(154)), Some(dark));
    }

    #[test]
    fn truncate_to_width_fits_and_ellipsizes_by_chars() {
        assert_eq!(truncate_to_width("abc", 10), "abc");
        assert_eq!(truncate_to_width("abcde", 5), "abcde");
        assert_eq!(truncate_to_width("abcdef", 5), "abcd\u{2026}");
        assert_eq!(truncate_to_width("abcdef", 5).chars().count(), 5);
        assert_eq!(truncate_to_width("abcdef", 1), "\u{2026}");
        assert_eq!(truncate_to_width("abcdef", 0), "");
        assert_eq!(truncate_to_width("", 3), "");
        // Multibyte chars count as one char and are never split.
        let cut = truncate_to_width("\u{e9}\u{e9}\u{e9}\u{e9}", 3);
        assert_eq!(cut, "\u{e9}\u{e9}\u{2026}");
        assert_eq!(cut.chars().count(), 3);
    }

    #[test]
    fn polyline_midpoint_by_length_straight_and_elbow() {
        // Straight 2-point edge: plain midpoint.
        assert_eq!(
            polyline_midpoint(&[(0.0, 0.0), (10.0, 0.0)]),
            Some((5.0, 0.0))
        );
        // Elbow with a long vertical leg: total 30 + 10 = 40, half
        // (20) lands 20 down the vertical segment, not on the
        // middle vertex (which is 30 along).
        assert_eq!(
            polyline_midpoint(&[(0.0, 0.0), (0.0, 30.0), (10.0, 30.0)]),
            Some((0.0, 20.0))
        );
        // Degenerate inputs.
        assert_eq!(polyline_midpoint(&[]), None);
        assert_eq!(polyline_midpoint(&[(1.0, 2.0)]), None);
        assert_eq!(
            polyline_midpoint(&[(1.0, 2.0), (1.0, 2.0)]),
            Some((1.0, 2.0))
        );
    }

    #[test]
    fn md_info_token_mapping_resolves_known_and_rejects_gibberish() {
        // Pure alias table.
        for (token, ext) in [
            ("rust", "rs"),
            ("python", "py"),
            ("javascript", "js"),
            ("js", "js"),
            ("typescript", "ts"),
            ("ts", "ts"),
            ("c", "c"),
            ("cpp", "cpp"),
            ("c++", "cpp"),
            ("go", "go"),
            ("java", "java"),
            ("bash", "sh"),
            ("sh", "sh"),
            ("shell", "sh"),
            ("html", "html"),
            ("css", "css"),
            ("json", "json"),
            ("toml", "toml"),
            ("yaml", "yaml"),
            ("yml", "yaml"),
            ("markdown", "md"),
            ("md", "md"),
        ] {
            assert_eq!(md_info_token_extension(token), Some(ext), "{token}");
        }
        for token in ["", "text", "txt", "gibberish", "rustacean"] {
            assert_eq!(md_info_token_extension(token), None, "{token}");
        }
        // Wrapper against the real (static) syntax set: known fence
        // tokens resolve (by name or extension), gibberish/plain do not.
        let set = reader_syntax_set();
        // ("ts"/"typescript" map to extension "ts" in the pure table
        // above, but syntect's default set ships no TypeScript
        // syntax, so the wrapper legitimately falls back to plain.)
        for info in [
            "rust",
            "Rust",
            "python",
            "py",
            "javascript",
            "js",
            "c++",
            "bash        ",
            "json",
            "md",
            "rust,ignore",
            "{.rust}",
        ] {
            assert!(syntax_for_info_token(set, info).is_some(), "{info}");
        }
        for info in ["", "text", "txt", "gibberish-not-a-lang"] {
            assert!(
                syntax_for_info_token(set, info).is_none(),
                "{info} should stay plain"
            );
        }
        // The resolved Rust fence is the Rust syntax, and its job
        // carries more than one colour (i.e. really highlighted).
        assert_eq!(
            syntax_for_info_token(set, "rust").map(|s| s.name.as_str()),
            Some("Rust")
        );
        for info in ["rust,ignore", "{.rust}", "{rust}", "rust {linenos}"] {
            assert_eq!(
                syntax_for_info_token(set, info).map(|s| s.name.as_str()),
                Some("Rust"),
                "{info}"
            );
            assert_eq!(first_info_token(info), "rust", "{info}");
        }
        let font = egui::FontId::monospace(14.0);
        let code = "fn main() { let x: i32 = 42; println!(\"{x}\"); } // halo\n";
        let job = build_highlighted_job_for_token(code, "rust", &font);
        assert_eq!(job.text, code);
        let mut colors: Vec<egui::Color32> = job.sections.iter().map(|s| s.format.color).collect();
        colors.dedup();
        assert!(colors.len() > 1, "rust fence should highlight: {colors:?}");
    }

    #[test]
    fn wrap_layout_text_caps_at_1024_chars_on_char_boundaries() {
        let long: String = "a".repeat(5_000);
        assert_eq!(wrap_layout_text(&long).chars().count(), 1024);
        assert_eq!(wrap_layout_text("short"), "short");
        // Multibyte chars are never split.
        let wide: String = "é".repeat(5_000);
        let capped = wrap_layout_text(&wide);
        assert_eq!(capped.chars().count(), 1024);
        assert_eq!(capped.len(), 2048);
    }

    #[test]
    fn hex_color_roundtrip_and_invalid() {
        for hex in ["#000000", "#FFFFFF", "#FF8800", "#123ABC", "#00FF7F"] {
            let color = parse_hex_color(hex).expect("valid hex");
            assert_eq!(format_hex_color(color), hex);
        }
        assert_eq!(
            parse_hex_color("#FF8800"),
            Some(egui::Color32::from_rgb(0xFF, 0x88, 0x00))
        );
        // `#` optional, case-insensitive digits.
        assert_eq!(parse_hex_color("ff8800"), parse_hex_color("#FF8800"));
        assert_eq!(parse_hex_color("#ff8800"), parse_hex_color("#FF8800"));
        for bad in [
            "", "#12345", "#1234567", "#GGGGGG", "red", "#12 456", "#-12345",
        ] {
            assert_eq!(parse_hex_color(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn cell_address_parse_roundtrip() {
        assert_eq!(cell_address(0, 0), "A1");
        assert_eq!(cell_address(1, 6), "B7");
        assert_eq!(cell_address(26, 9), "AA10");
        assert_eq!(cell_address(27, 0), "AB1");
        assert_eq!(parse_cell_address("A1"), Some((0, 0)));
        assert_eq!(parse_cell_address("b7"), Some((6, 1)));
        assert_eq!(parse_cell_address(" AA10 "), Some((9, 26)));
        assert_eq!(parse_cell_address("zz999"), Some((998, 701)));
        for bad in ["", "A", "1", "1A", "A0", "A1B", "A-1", "A 1", "#A1"] {
            assert_eq!(parse_cell_address(bad), None, "{bad:?}");
        }
        for (row, col) in [(0, 0), (6, 1), (99, 52)] {
            assert_eq!(
                parse_cell_address(&cell_address(col, row)),
                Some((row, col))
            );
        }
    }

    #[test]
    fn format_number_trim_cases() {
        assert_eq!(format_number_trim(0.0), "0");
        assert_eq!(format_number_trim(-0.0), "0");
        assert_eq!(format_number_trim(3.0), "3");
        assert_eq!(format_number_trim(-42.0), "-42");
        assert_eq!(format_number_trim(2.5), "2.5");
        assert_eq!(format_number_trim(2.567), "2.57");
        assert_eq!(format_number_trim(2.501), "2.5");
        assert_eq!(format_number_trim(0.004), "0");
        assert_eq!(format_number_trim(1234.5), "1234.5");
    }

    #[test]
    fn docx_para_dirty_compares_saved_fields_only() {
        let base = DocxParagraph {
            text: "body".to_string(),
            heading_level: None,
            in_table: false,
            style_id: None,
            bold: false,
            italic: false,
            underline: false,
            font_name: None,
            font_size_pt: None,
            alignment: DocxAlignment::Left,
        };
        assert!(!docx_para_dirty(&base, &base.clone()));
        // Load-derived fields never count.
        let mut derived = base.clone();
        derived.heading_level = Some(1);
        derived.in_table = true;
        assert!(!docx_para_dirty(&base, &derived));
        let mut changed = base.clone();
        changed.text = "other".to_string();
        assert!(docx_para_dirty(&base, &changed));
        let mut styled = base.clone();
        styled.style_id = Some("Heading1".to_string());
        styled.heading_level = Some(1);
        assert!(docx_para_dirty(&base, &styled));
        let mut fmt = base.clone();
        fmt.bold = true;
        assert!(docx_para_dirty(&base, &fmt));
        let mut fmt = base.clone();
        fmt.italic = true;
        assert!(docx_para_dirty(&base, &fmt));
        let mut fmt = base.clone();
        fmt.underline = true;
        assert!(docx_para_dirty(&base, &fmt));
        let mut fmt = base.clone();
        fmt.font_name = Some("Serif".to_string());
        assert!(docx_para_dirty(&base, &fmt));
        let mut fmt = base.clone();
        fmt.font_size_pt = Some(14.0);
        assert!(docx_para_dirty(&base, &fmt));
        let mut fmt = base.clone();
        fmt.alignment = DocxAlignment::Center;
        assert!(docx_para_dirty(&base, &fmt));
        // Whole-document compare: length mismatch is dirty.
        assert!(docx_dirty(&[base.clone()], &[]));
        assert!(!docx_dirty(&[base.clone()], &[base]));
    }

    #[test]
    fn range_aggregates_numeric_only() {
        let cell = |value: &str, formula: Option<&str>| XlsxCell {
            value: value.to_string(),
            formula: formula.map(str::to_string),
            ..Default::default()
        };
        let sheet = XlsxSheet {
            name: "S".to_string(),
            rows: vec![
                vec![
                    cell("1.5", None),
                    cell("text", None),
                    cell("2.5", Some("=B1")),
                ],
                vec![cell("-4", None), cell("", None)],
            ],
        };
        assert_eq!(range_aggregates(&sheet, (0, 0, 1, 2)), (0.0, 0.0, 3));
        assert_eq!(range_aggregates(&sheet, (0, 0, 0, 0)), (1.5, 1.5, 1));
        assert_eq!(range_aggregates(&sheet, (1, 1, 1, 1)), (0.0, 0.0, 0));
        // Out-of-bounds rect clamps by iteration.
        assert_eq!(range_aggregates(&sheet, (0, 0, 99, 99)), (0.0, 0.0, 3));
        assert_eq!(
            range_status_text(&sheet, Some((0, 0, 1, 2))),
            "Sum: 0 \u{00B7} Average: 0 \u{00B7} Count: 3"
        );
        assert_eq!(range_status_text(&sheet, Some((1, 1, 1, 1))), "Count: 0");
        assert_eq!(range_status_text(&sheet, None), "");
    }

    #[test]
    fn range_aggregates_skips_non_finite_values() {
        let cell = |value: &str| XlsxCell {
            value: value.to_string(),
            ..Default::default()
        };
        let sheet = XlsxSheet {
            name: "S".to_string(),
            rows: vec![
                vec![cell("inf"), cell("NaN"), cell("-Infinity")],
                vec![cell("2"), cell("1e999"), cell("text")],
            ],
        };
        assert_eq!(range_aggregates(&sheet, (0, 0, 1, 2)), (2.0, 2.0, 1));
        assert_eq!(range_aggregates(&sheet, (0, 0, 0, 2)), (0.0, 0.0, 0));
        assert_eq!(
            range_status_text(&sheet, Some((0, 0, 1, 2))),
            "Sum: 2 \u{00B7} Average: 2 \u{00B7} Count: 1"
        );
    }

    #[test]
    fn format_modified_at_applies_fixed_offsets() {
        // Zero offset reproduces the old UTC output (minus the suffix).
        assert_eq!(format_modified_at(0, 0), "1970-01-01 00:00");
        // +7h / -5h from the epoch.
        assert_eq!(format_modified_at(0, 7 * 3_600), "1970-01-01 07:00");
        assert_eq!(format_modified_at(0, -5 * 3_600), "1969-12-31 19:00");
        // 2026-01-01 00:30 UTC: +7 stays on the day, -2 crosses into 2025.
        assert_eq!(
            format_modified_at(1_767_227_400, 7 * 3_600),
            "2026-01-01 07:30"
        );
        assert_eq!(
            format_modified_at(1_767_227_400, -2 * 3_600),
            "2025-12-31 22:30"
        );
        // 2026-01-31 23:30 UTC at +2 rolls into February.
        assert_eq!(
            format_modified_at(1_769_902_200, 2 * 3_600),
            "2026-02-01 01:30"
        );
        // 2026-01-15 12:30 UTC at +7.
        assert_eq!(
            format_modified_at(1_768_480_200, 7 * 3_600),
            "2026-01-15 19:30"
        );
    }

    #[test]
    fn format_modified_at_handles_pre_epoch_and_far_dates() {
        assert_eq!(format_modified_at(-1, 0), "1969-12-31 23:59");
        // 1960-06-15 12:00 UTC, plain and shifted.
        assert_eq!(format_modified_at(-301_233_600, 0), "1960-06-15 12:00");
        assert_eq!(
            format_modified_at(-301_233_600, 7 * 3_600),
            "1960-06-15 19:00"
        );
        // 1900-01-01 00:00 UTC and 2100-01-01 00:00 UTC.
        assert_eq!(format_modified_at(-2_208_988_800, 0), "1900-01-01 00:00");
        assert_eq!(format_modified_at(4_102_444_800, 0), "2100-01-01 00:00");
    }

    #[test]
    fn format_modified_matches_local_time() {
        assert_eq!(format_modified(None), "");
        // Independent oracle: chrono's own Local conversion. This
        // does not hardcode the host offset (+7 on the dev machine),
        // so it passes in any timezone configuration.
        let oracle = |ts: i64| {
            chrono::DateTime::from_timestamp(ts, 0)
                .unwrap()
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        };
        assert_eq!(format_modified(Some(UNIX_EPOCH)), oracle(0));
        // 2026-01-15 12:30:00 UTC
        let stamp = UNIX_EPOCH + Duration::from_secs(1_768_480_200);
        let rendered = format_modified(Some(stamp));
        assert_eq!(rendered, oracle(1_768_480_200));
        assert!(!rendered.contains("UTC"));
        // Pre-epoch stamps, whole-second and fractional.
        let before = UNIX_EPOCH - Duration::from_secs(1);
        assert_eq!(format_modified(Some(before)), oracle(-1));
        let fractional = UNIX_EPOCH - Duration::new(0, 500_000_000);
        assert_eq!(format_modified(Some(fractional)), oracle(-1));
    }

    #[test]
    fn apply_xlsx_style_reports_only_real_changes() {
        let mut sheet = XlsxSheet {
            name: "S".to_string(),
            rows: vec![vec![XlsxCell::default(), XlsxCell::default()]],
        };
        assert!(apply_xlsx_style(&mut sheet, (0, 0, 0, 1), |c| c.bold = true));
        assert!(!apply_xlsx_style(&mut sheet, (0, 0, 0, 1), |c| c.bold = true));
        assert!(sheet.rows[0].iter().all(|c| c.bold));
        assert!(apply_xlsx_style(&mut sheet, (0, 0, 0, 0), |c| {
            c.fill_color = Some("#FF0000".to_string())
        }));
        assert_eq!(sheet.rows[0][1].fill_color, None);
    }

    #[test]
    fn preseed_formula_commit_stages_uncommitted_bar_draft() {
        let doc = XlsxDocument {
            sheets: vec![XlsxSheet {
                name: "S".to_string(),
                rows: vec![vec![XlsxCell {
                    value: "1".to_string(),
                    ..Default::default()
                }]],
            }],
        };
        let mut grid = GridState::default();
        preseed_formula_commit(&mut grid, &doc, 0, &Some((0, 0)), "=A1+1");
        assert_eq!(grid.editing, Some((0, 0)));
        assert_eq!(grid.draft, "=A1+1");
        // An active grid draft wins: preseed is a no-op.
        let mut grid = GridState {
            editing: Some((0, 0)),
            draft: "grid".to_string(),
            ..Default::default()
        };
        preseed_formula_commit(&mut grid, &doc, 0, &Some((0, 0)), "=A1+1");
        assert_eq!(grid.draft, "grid");
        // Beyond-model bar targets still stage: the funnel's
        // `set_cell` pads on commit (ragged cells selectable via the
        // virtual grid's max-column count must not lose bar text).
        let mut grid = GridState::default();
        preseed_formula_commit(&mut grid, &doc, 0, &Some((9, 9)), "x");
        assert_eq!(grid.editing, Some((9, 9)));
        assert_eq!(grid.draft, "x");
    }

    #[test]
    fn preseeded_bar_commit_pads_ragged_and_beyond_row_cells() {
        // Ragged sheet: row 0 has one cell, row 1 has three; (0, 2)
        // is selectable in the virtual grid but missing in the model.
        let mut doc = XlsxDocument {
            sheets: vec![XlsxSheet {
                name: "S".to_string(),
                rows: vec![
                    vec![XlsxCell {
                        value: "1".to_string(),
                        ..Default::default()
                    }],
                    vec![
                        XlsxCell::default(),
                        XlsxCell::default(),
                        XlsxCell::default(),
                    ],
                ],
            }],
        };
        let sheet = &doc.sheets[0];
        assert!(formula_bar_is_dirty(sheet, &Some((0, 2)), "typed"));
        assert!(!formula_bar_is_dirty(sheet, &Some((0, 2)), ""));
        assert!(!formula_bar_is_dirty(sheet, &Some((0, 0)), "1"));
        assert!(formula_bar_is_dirty(sheet, &Some((0, 0)), "=1+1"));
        assert!(!formula_bar_is_dirty(sheet, &None, "typed"));

        let mut grid = GridState::default();
        preseed_formula_commit(&mut grid, &doc, 0, &Some((0, 2)), "=SUM(A1:A1)");
        let mut dirty = false;
        commit_grid_draft(
            &mut grid,
            &mut XlsxGridAdapter {
                sheet: &mut doc.sheets[0],
            },
            &mut dirty,
        );
        assert!(dirty);
        assert_eq!(doc.sheets[0].rows[0].len(), 3);
        assert_eq!(
            doc.sheets[0].rows[0][2].formula.as_deref(),
            Some("=SUM(A1:A1)")
        );

        // Row beyond the model: commit pads intermediate rows.
        let mut grid = GridState::default();
        preseed_formula_commit(&mut grid, &doc, 0, &Some((4, 1)), "deep");
        assert!(formula_bar_is_dirty(&doc.sheets[0], &Some((4, 1)), "deep"));
        let mut dirty = false;
        commit_grid_draft(
            &mut grid,
            &mut XlsxGridAdapter {
                sheet: &mut doc.sheets[0],
            },
            &mut dirty,
        );
        assert!(dirty);
        assert_eq!(doc.sheets[0].rows.len(), 5);
        assert_eq!(doc.sheets[0].rows[4][1].value, "deep");
    }

    #[test]
    fn docx_layout_jobs_size_heading3_between_h2_and_base() {
        let para = |text: &str, heading: Option<u8>| DocxParagraph {
            text: text.to_string(),
            heading_level: heading,
            in_table: false,
            style_id: None,
            bold: false,
            italic: false,
            underline: false,
            font_name: None,
            font_size_pt: None,
            alignment: DocxAlignment::Left,
        };
        let paras = vec![
            para("h3", Some(3)),
            para("plain", None),
            para("title-ish", Some(1)),
        ];
        // Last para gets an explicit size, which must win over H1.
        let mut paras = paras;
        paras[2].font_size_pt = Some(30.0);
        let jobs = build_docx_layout_jobs(
            &paras,
            &egui::FontId::monospace(14.0),
            egui::Color32::WHITE,
            egui::Color32::LIGHT_GRAY,
            400.0,
        );
        let size_of = |text: &str| {
            for job in &jobs {
                for section in &job.sections {
                    if job.text[section.byte_range.clone()] == *text {
                        return section.format.font_id.size;
                    }
                }
            }
            panic!("section for {text:?} present");
        };
        assert_eq!(size_of("h3"), 16.0);
        assert_eq!(size_of("plain"), 14.0);
        assert_eq!(size_of("title-ish"), 30.0);
    }

    #[test]
    fn fit_size_preserves_aspect_and_fits() {
        let fitted = fit_size(egui::vec2(200.0, 100.0), egui::vec2(100.0, 100.0));
        assert_eq!(fitted, egui::vec2(100.0, 50.0));
        let fitted = fit_size(egui::vec2(100.0, 200.0), egui::vec2(100.0, 100.0));
        assert_eq!(fitted, egui::vec2(50.0, 100.0));
        assert_eq!(
            fit_size(egui::Vec2::ZERO, egui::vec2(100.0, 100.0)),
            egui::Vec2::ZERO
        );
    }

    #[test]
    fn reader_window_size_clamps_to_screen_and_centers() {
        // Large screen: 68%/78% inside the 560..=980 / 420..=760 clamps.
        let size = reader_window_size(egui::vec2(1920.0, 1080.0), false);
        assert_eq!(size, egui::vec2(980.0, 760.0));
        // Small screen: never exceeds the screen minus 24px margins.
        let size = reader_window_size(egui::vec2(800.0, 600.0), false);
        // 68% of 800 (544) is below the 560 floor, so the floor wins.
        assert_eq!(size.x, 560.0);
        assert_eq!(size.y, 600.0 * 0.78);
        let size = reader_window_size(egui::vec2(640.0, 480.0), false);
        assert!(size.x <= 640.0 - 48.0 && size.y <= 480.0 - 48.0);
        // Tiny screen: the 24px margins win over the minimum sizes.
        let size = reader_window_size(egui::vec2(320.0, 240.0), false);
        assert_eq!(size, egui::vec2(320.0 - 48.0, 240.0 - 48.0));
        assert!(size.x <= 320.0 - 48.0 && size.y <= 240.0 - 48.0);
        // Centered position: pos + size/2 == screen center.
        let pos = reader_window_pos(egui::vec2(640.0, 480.0), size);
        assert_eq!(pos.x + size.x / 2.0, 320.0);
        assert_eq!(pos.y + size.y / 2.0, 240.0);
        assert!(pos.x >= 24.0 - f32::EPSILON && pos.y >= 24.0 - f32::EPSILON);
        // Degenerate/oversized requests clamp the corner to >= 12px.
        let pos = reader_window_pos(egui::vec2(640.0, 480.0), egui::vec2(900.0, 700.0));
        assert_eq!(pos, egui::pos2(12.0, 12.0));
        let pos = reader_window_pos(egui::Vec2::ZERO, egui::vec2(100.0, 100.0));
        assert!(pos.x.is_finite() && pos.y.is_finite() && pos.x >= 12.0 && pos.y >= 12.0);
        // Spreadsheet: wider formula, still margin-clamped.
        let wide = reader_window_size(egui::vec2(1920.0, 1080.0), true);
        assert_eq!(wide.x, 1180.0);
        let wide_small = reader_window_size(egui::vec2(800.0, 600.0), true);
        assert_eq!(wide_small.x, (800.0f32 * 0.88).min(800.0f32 - 48.0));
        // Degenerate screen sizes fall back instead of NaN/negative.
        let fallback = reader_window_size(egui::Vec2::ZERO, false);
        assert!(fallback.x > 0.0 && fallback.y > 0.0);
        assert!(fallback.x.is_finite() && fallback.y.is_finite());
    }

    #[test]
    fn pdf_page_fit_size_handles_unbounded_axes() {
        let page = egui::vec2(595.0, 842.0);
        // Both axes bounded: the whole page fits (height-driven).
        assert_eq!(
            pdf_page_fit_size(page, egui::vec2(700.0, 400.0)),
            fit_size(page, egui::vec2(700.0, 400.0))
        );
        // Unbounded height: width drives the scale (aspect preserved).
        let fitted = pdf_page_fit_size(page, egui::vec2(700.0, f32::INFINITY));
        assert_eq!(fitted, page * (700.0 / page.x).min(1.0));
        // Both unbounded: natural page size, never infinite.
        assert_eq!(
            pdf_page_fit_size(page, egui::vec2(f32::INFINITY, f32::INFINITY)),
            page
        );
        // Upscaling a small page is capped at 1.5x.
        assert_eq!(
            pdf_page_fit_size(egui::vec2(100.0, 200.0), egui::vec2(2_000.0, 2_000.0)),
            egui::vec2(150.0, 300.0)
        );
        assert_eq!(
            pdf_page_fit_size(egui::Vec2::ZERO, egui::vec2(700.0, 400.0)),
            egui::Vec2::ZERO
        );
        // Width-driven (landscape page, narrow window): the fitted
        // page fills the available width exactly and never exceeds
        // it — callers pass the scrollbar-gutter-excluded inner
        // width, so the page cannot run under the scrollbar.
        let landscape = egui::vec2(842.0, 595.0);
        let fitted = pdf_page_fit_size(landscape, egui::vec2(700.0, 2_000.0));
        assert!((fitted.x - 700.0).abs() < 0.01);
        assert!(fitted.x <= 700.0 && fitted.y <= 2_000.0);
        let fitted = pdf_page_fit_size(page, egui::vec2(300.0, 1_000.0));
        assert!((fitted.x - 300.0).abs() < 0.01);
        assert!(fitted.x <= 300.0 + 0.01 && fitted.y <= 1_000.0 + 0.01);
    }

    #[test]
    fn parse_pdf_page_jump_clamps_and_rejects_junk() {
        assert_eq!(parse_pdf_page_jump("3", 10), Some(3));
        assert_eq!(parse_pdf_page_jump(" 7 ", 10), Some(7));
        assert_eq!(parse_pdf_page_jump("999", 10), Some(10));
        assert_eq!(parse_pdf_page_jump("0", 10), Some(1));
        assert_eq!(parse_pdf_page_jump("", 10), None);
        assert_eq!(parse_pdf_page_jump("abc", 10), None);
        assert_eq!(parse_pdf_page_jump("2.5", 10), None);
        assert_eq!(parse_pdf_page_jump("3", 0), None);
    }

    #[test]
    fn git_status_and_diff_line_colors_map_expected_chars() {
        assert_eq!(git_status_color('M'), egui::Color32::from_rgb(217, 164, 65));
        assert_eq!(
            git_status_color('A'),
            egui::Color32::from_rgb(110, 200, 110)
        );
        assert_eq!(
            git_status_color('D'),
            egui::Color32::from_rgb(230, 100, 100)
        );
        assert_eq!(
            git_status_color('R'),
            egui::Color32::from_rgb(130, 160, 255)
        );
        assert_eq!(
            git_status_color('?'),
            egui::Color32::from_rgb(160, 160, 160)
        );
        assert_eq!(
            git_status_color('!'),
            egui::Color32::from_rgb(160, 160, 160)
        );

        let green = egui::Color32::from_rgb(110, 200, 110);
        let red = egui::Color32::from_rgb(230, 100, 100);
        let dim = egui::Color32::from_gray(160);
        assert_eq!(git_diff_line_color("+added"), green);
        assert_eq!(git_diff_line_color("-removed"), red);
        assert_eq!(git_diff_line_color("+++ b/file.txt"), dim);
        assert_eq!(git_diff_line_color("--- a/file.txt"), dim);
        assert_eq!(git_diff_line_color(" context"), dim);
        assert_eq!(git_diff_line_color(""), dim);
    }

    #[test]
    fn commit_enabled_requires_staged_and_real_message() {
        assert!(!commit_enabled(0, "a real message"));
        assert!(!commit_enabled(1, ""));
        assert!(!commit_enabled(1, "   \t\n "));
        assert!(commit_enabled(1, "a real message"));
        assert!(commit_enabled(3, "  padded message  "));
    }

    #[test]
    fn upstream_label_covers_all_shapes() {
        assert_eq!(upstream_label(None), "no upstream");
        assert_eq!(upstream_label(Some((0, 0))), "up to date");
        assert_eq!(upstream_label(Some((2, 0))), "ahead 2");
        assert_eq!(upstream_label(Some((0, 3))), "behind 3");
        assert_eq!(upstream_label(Some((2, 1))), "ahead 2, behind 1");
    }

    #[test]
    fn push_enabled_requires_known_ahead() {
        assert!(!push_enabled(None));
        assert!(!push_enabled(Some((0, 0))));
        assert!(!push_enabled(Some((0, 5))));
        assert!(push_enabled(Some((1, 0))));
        assert!(push_enabled(Some((3, 2))));
    }

    #[test]
    fn flex_widths_below_min_sum_returns_mins() {
        for remaining in [-50.0, 0.0, 100.0, 329.0, 330.0] {
            assert_eq!(
                flex_widths(remaining),
                (80.0, 140.0, 110.0),
                "remaining={remaining}"
            );
        }
        assert_eq!(flex_widths(f32::NAN), (80.0, 140.0, 110.0));
        assert_eq!(flex_widths(f32::INFINITY), (80.0, 140.0, 110.0));
    }

    #[test]
    fn flex_widths_sums_to_remaining_between_mins_and_caps() {
        for remaining in [400.0, 500.0, 600.0, 800.0, 1000.0] {
            let (crumbs, path, search) = flex_widths(remaining);
            let sum = crumbs + path + search;
            assert!(
                (sum - remaining).abs() < 0.01,
                "remaining={remaining} sum={sum}"
            );
            assert!((80.0..=400.0).contains(&crumbs), "crumbs={crumbs}");
            assert!((140.0..=360.0).contains(&path), "path={path}");
            assert!((110.0..=240.0).contains(&search), "search={search}");
        }
        // Just above the mins the surplus splits 24:18:13 over the
        // mins: at 385 the extra 55 gives +24/+18/+13 exactly.
        let (crumbs, path, search) = flex_widths(385.0);
        assert!((crumbs - 104.0).abs() < 0.01, "crumbs={crumbs}");
        assert!((path - 158.0).abs() < 0.01, "path={path}");
        assert!((search - 123.0).abs() < 0.01, "search={search}");
        // Mid-range keeps roughly the historical 24:18:13 split of
        // the surplus over the mins.
        let (crumbs, path, search) = flex_widths(600.0);
        assert!(
            crumbs - 80.0 > path - 140.0 && path - 140.0 > search - 110.0,
            "surplus order {crumbs}/{path}/{search}"
        );
    }

    #[test]
    fn flex_widths_at_and_above_caps_sum_returns_caps() {
        for remaining in [1000.0, 1400.0, 10_000.0] {
            assert_eq!(
                flex_widths(remaining),
                (400.0, 360.0, 240.0),
                "remaining={remaining}"
            );
        }
    }

    #[test]
    fn text_view_cache_key_tracks_content_and_width_bucket() {
        let a = text_view_cache_key("hello\nworld", 1000.0);
        // Same content, same 64px width bucket -> same key.
        assert_eq!(a, text_view_cache_key("hello\nworld", 1001.0));
        assert_eq!(a, text_view_cache_key("hello\nworld", 1023.0));
        // An edit changes the hash; a bucket crossing changes the bucket.
        assert_ne!(a, text_view_cache_key("hello\nworle", 1000.0));
        assert_ne!(a, text_view_cache_key("hello\nworld", 1024.0));
    }

    #[test]
    fn git_panel_state_syncs_and_gitignore_filter_excludes_ignored() {
        use std::process::Command;
        let git_available = Command::new("git")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !git_available {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "folder-ui-git-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp repo");
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "T"]);
        std::fs::write(dir.join(".gitignore"), "*.log\n").unwrap();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "init"]);
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.join("debug.log"), "x\n").unwrap();

        let mut app = FileManagerApp::default();
        app.go_to(dir.clone());
        assert!(app.repo_info.is_some(), "repo must be detected after go_to");
        assert_eq!(
            app.repo_info.as_ref().unwrap().branch.as_deref(),
            Some("main")
        );

        app.git_panel_open = true;
        app.refresh_git_data();
        assert!(
            app.git_entries
                .iter()
                .any(|e| e.path == Path::new("a.txt") && e.status == 'M'),
            "{:?}",
            app.git_entries
        );
        assert_eq!(app.git_log_lines.len(), 1, "{:?}", app.git_log_lines);

        // Render-drive one frame with the panel open (headless egui):
        // must not panic and must keep the panel open above the repo.
        use eframe::App as _;
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 600.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            app.update(ctx, &mut frame);
        });
        assert!(app.git_panel_open);
        assert!(app.repo_info.is_some());

        // Gitignore-aware global-search filter: ignored log excluded,
        // regular file and outside-repo path included.
        app.respect_gitignore = true;
        let filter = app
            .gitignore_include_filter()
            .expect("filter active in repo");
        assert!(!filter(&dir.join("debug.log"), false));
        assert!(filter(&dir.join("a.txt"), false));
        assert!(filter(Path::new("/etc/hosts"), false));

        // Checkbox off -> no filter.
        app.respect_gitignore = false;
        assert!(app.gitignore_include_filter().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thumb_cache_insert_evicts_oldest_beyond_cap() {
        // Exercises the REAL insert fn (generic over dummy values).
        let mut cache: HashMap<PathBuf, String> = HashMap::new();
        let mut order: VecDeque<PathBuf> = VecDeque::new();
        for name in ["a.png", "b.png", "c.png"] {
            thumb_cache_insert(
                &mut cache,
                &mut order,
                PathBuf::from(name),
                name.to_string(),
                2,
            );
        }
        assert_eq!(cache.len(), 2);
        assert!(!cache.contains_key(Path::new("a.png")), "oldest first out");
        assert!(cache.contains_key(Path::new("b.png")));
        assert!(cache.contains_key(Path::new("c.png")));
        // Re-inserting an existing key must not grow the order deque.
        thumb_cache_insert(
            &mut cache,
            &mut order,
            PathBuf::from("b.png"),
            "b2".to_string(),
            2,
        );
        assert_eq!(order.len(), 2);
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn archive_temp_dirs_are_unique_and_hash_stable() {
        let hash = archive_path_hash(Path::new("/tmp/some/folder/archive.zip"));
        assert_eq!(hash.len(), 16);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
        // Stable for the same path, different for a different path.
        assert_eq!(
            hash,
            archive_path_hash(Path::new("/tmp/some/folder/archive.zip"))
        );
        assert_ne!(hash, archive_path_hash(Path::new("/tmp/other/archive.zip")));
        // Same archive, successive counters → different dirs.
        let first = archive_temp_base(Path::new("/tmp/some/folder/archive.zip"), 1);
        let second = archive_temp_base(Path::new("/tmp/some/folder/archive.zip"), 2);
        assert_ne!(first, second);
        assert_eq!(
            first.file_name().unwrap().to_string_lossy(),
            format!("{hash}-1")
        );
        assert_eq!(archive_temp_dir_name(&hash, 7), format!("{hash}-7"));
    }

    #[cfg(unix)]
    #[test]
    fn create_archive_temp_dir_retries_past_planted_leaf_and_modes_0700() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "folder-ui-archive-temp-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        ));
        let parent = root.join("folder-archive-open");
        std::fs::create_dir_all(&parent).expect("temp parent");
        // Pre-plant the predictable leaf (counter 41) with a sentinel
        // file and loose permissions; it must NOT be reused.
        let planted = parent.join("deadbeefcafe0000-41");
        std::fs::create_dir_all(&planted).expect("planted leaf");
        std::fs::write(planted.join("sentinel.txt"), b"keep me").expect("sentinel");
        std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o755))
            .expect("chmod planted");

        let created = create_archive_temp_dir(&planted).expect("create retries next counter");
        assert_ne!(created, planted, "planted leaf must not be reused");
        assert_eq!(created, parent.join("deadbeefcafe0000-42"));
        assert!(created.is_dir());
        // Planted contents/permissions untouched.
        assert_eq!(
            std::fs::read(planted.join("sentinel.txt")).expect("sentinel still there"),
            b"keep me"
        );
        assert_eq!(
            std::fs::metadata(&planted)
                .expect("planted metadata")
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::metadata(&created)
                .expect("created metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700,
            "created leaf must be 0700"
        );

        // All 16 attempts collide (counters 100..116 planted) -> Err.
        let first = parent.join("deadbeefcafe0000-100");
        for counter in 100..116u64 {
            std::fs::create_dir_all(parent.join(format!("deadbeefcafe0000-{counter}")))
                .expect("plant collision");
        }
        assert!(
            create_archive_temp_dir(&first).is_err(),
            "exhausted retries must Err, not reuse"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn create_archive_temp_dir_parent_created_0700() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "folder-ui-archive-parent-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        ));
        let leaf = root.join("folder-archive-open").join("abc-1");
        let created = create_archive_temp_dir(&leaf).expect("create leaf+parent");
        assert_eq!(created, leaf);
        assert_eq!(
            std::fs::metadata(root.join("folder-archive-open"))
                .expect("parent metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700,
            "shared parent must be created 0700"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn create_archive_temp_dir_existing_parent_chmodded_0700_and_symlink_parent_rejected() {
        use std::os::unix::fs::PermissionsExt;
        let stamp = format!(
            "{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        );
        // Existing parent with loose mode is tightened best-effort.
        let root = std::env::temp_dir().join(format!("folder-ui-archive-parent2-{stamp}"));
        let parent = root.join("folder-archive-open");
        std::fs::create_dir_all(&parent).expect("temp parent");
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755))
            .expect("loosen parent");
        let leaf = parent.join("abc-1");
        let created = create_archive_temp_dir(&leaf).expect("create leaf under existing parent");
        assert_eq!(created, leaf);
        assert_eq!(
            std::fs::metadata(&parent)
                .expect("parent metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700,
            "existing parent must be tightened to 0700"
        );
        let _ = std::fs::remove_dir_all(&root);

        // A symlinked parent is refused outright (never followed).
        let root2 = std::env::temp_dir().join(format!("folder-ui-archive-parent3-{stamp}"));
        let real = root2.join("real");
        std::fs::create_dir_all(&real).expect("real dir");
        let link_parent = root2.join("folder-archive-open");
        std::os::unix::fs::symlink(&real, &link_parent).expect("symlink parent");
        assert!(
            create_archive_temp_dir(&link_parent.join("abc-1")).is_err(),
            "symlink parent must Err"
        );
        assert!(
            !real.join("abc-1").exists(),
            "nothing may be created through the symlink"
        );
        let _ = std::fs::remove_dir_all(&root2);
    }

    #[test]
    fn watch_debounce_decision_trailing_edge() {
        let within = Duration::from_millis(100);
        let past = Duration::from_millis(301);
        // Nothing seen, nothing owed.
        assert_eq!(
            watch_debounce_decision(false, false, within),
            (false, false)
        );
        assert_eq!(watch_debounce_decision(false, false, past), (false, false));
        // First event (last refresh 301ms ago at startup): immediate.
        assert_eq!(watch_debounce_decision(true, false, past), (true, false));
        // Event inside cooldown: owed, carried as pending (not dropped).
        assert_eq!(watch_debounce_decision(true, false, within), (false, true));
        // Carried debt fires once the cooldown elapses, no new event needed.
        assert_eq!(watch_debounce_decision(false, true, past), (true, false));
        assert_eq!(watch_debounce_decision(false, true, within), (false, true));
        // Event + already-owed inside cooldown stays owed.
        assert_eq!(watch_debounce_decision(true, true, within), (false, true));
        assert_eq!(watch_debounce_decision(true, true, past), (true, false));
    }

    #[test]
    fn reader_kind_for_open_sniffs_misnamed_zip() {
        // Decision 16: classify() says Text for a claimed .txt (grid
        // icon), but open-time dispatch promotes zip magic to Archive.
        let dir = std::env::temp_dir().join(format!(
            "folder-ui-misnamed-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let misnamed = dir.join("actually-a-zip.txt");
        {
            use std::io::Write as _;
            let file = std::fs::File::create(&misnamed).expect("create");
            let mut zip = zip::ZipWriter::new(file);
            zip.start_file("in.txt", zip::write::SimpleFileOptions::default())
                .expect("start");
            zip.write_all(b"x").expect("write");
            zip.finish().expect("finish");
        }
        assert_eq!(classify(&misnamed), ReaderKind::Text);
        assert_eq!(reader_kind_for_open(&misnamed), ReaderKind::Archive);
        // A genuine text file stays Text at open time too.
        let plain = dir.join("plain.txt");
        std::fs::write(&plain, b"hello\n").expect("write plain");
        assert_eq!(reader_kind_for_open(&plain), ReaderKind::Text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reader_kind_for_open_keeps_zip_based_docx_xlsx() {
        // Regression: DOCX/XLSX are zip packages by design — the
        // open-time zip sniff must never promote them to Archive.
        let dir = std::env::temp_dir().join(format!(
            "folder-ui-zipkinds-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        for (name, expected) in [
            ("real.docx", ReaderKind::Docx),
            ("real.xlsx", ReaderKind::Xlsx),
            ("data.csv", ReaderKind::Csv),
            ("deck.pptx", ReaderKind::Archive),
        ] {
            let p = dir.join(name);
            {
                use std::io::Write as _;
                let file = std::fs::File::create(&p).expect("create");
                let mut zip = zip::ZipWriter::new(file);
                zip.start_file("inner.xml", zip::write::SimpleFileOptions::default())
                    .expect("start");
                zip.write_all(b"<x/>").expect("write");
                zip.finish().expect("finish");
            }
            assert_eq!(reader_kind_for_open(&p), expected, "{name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn make_watcher_reports_created_file() {
        let dir = std::env::temp_dir().join(format!(
            "folder-ui-watch-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp watch dir");
        let Some((_watcher, rx)) = make_watcher(&dir) else {
            // inotify unavailable: skip (manual refresh still works).
            let _ = std::fs::remove_dir_all(&dir);
            return;
        };
        let target = dir.join("watched-file.txt");
        std::fs::write(&target, b"hello").expect("write watched file");
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut seen = false;
        while Instant::now() < deadline && !seen {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Ok(event)) => {
                    seen |= event
                        .paths
                        .iter()
                        .any(|p| p.file_name().is_some_and(|n| n == "watched-file.txt"));
                }
                Ok(Err(_)) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            seen,
            "watcher should report creation of watched-file.txt within 3s"
        );
    }

    fn persisted_temp_root(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "folder-ui-persisted-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        ))
    }

    #[test]
    fn persisted_config_serde_roundtrip_non_defaults() {
        let cfg = PersistedConfig {
            view_mode: "Grid".to_string(),
            sort_key: "Size".to_string(),
            sort_ascending: false,
            show_hidden: true,
            current_path: Some("/tmp/somewhere".to_string()),
            respect_gitignore: true,
            use_pty: false,
        };
        let text = serde_json::to_string(&cfg).expect("serialize");
        let back: PersistedConfig = serde_json::from_str(&text).expect("deserialize");
        assert_eq!(back, cfg);
    }

    #[test]
    fn load_config_missing_and_corrupt_give_defaults() {
        let root = persisted_temp_root("load");
        let missing = root.join("folder").join("config.json");
        assert_eq!(load_config(&missing), PersistedConfig::default());

        std::fs::create_dir_all(missing.parent().expect("parent")).expect("temp parent");
        std::fs::write(&missing, b"{not json").expect("corrupt config");
        assert_eq!(load_config(&missing), PersistedConfig::default());

        std::fs::write(&missing, b"[1, 2, 3]").expect("non-object config");
        assert_eq!(load_config(&missing), PersistedConfig::default());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn load_config_tolerates_bad_field_types_per_field() {
        let root = persisted_temp_root("tolerant");
        std::fs::create_dir_all(&root).expect("temp dir");
        let path = root.join("config.json");
        std::fs::write(
            &path,
            br#"{"view_mode":"Bogus","sort_key":123,"sort_ascending":false,
                 "show_hidden":true,"current_path":42,"respect_gitignore":true,
                 "use_pty":"no"}"#,
        )
        .expect("config");
        let cfg = load_config(&path);
        // Bad-typed / unknown fields fall back per-field (unknown
        // enum strings normalize to the default variant's string);
        // good fields survive.
        assert_eq!(cfg.view_mode, "List");
        assert_eq!(view_mode_from_str(&cfg.view_mode), ViewMode::List);
        assert_eq!(cfg.sort_key, "Name");
        assert!(!cfg.sort_ascending);
        assert!(cfg.show_hidden);
        assert_eq!(cfg.current_path, None);
        assert!(cfg.respect_gitignore);
        assert!(cfg.use_pty);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn config_path_from_resolution_order() {
        assert_eq!(
            config_path_from(Some(PathBuf::from("/cfg")), Some(PathBuf::from("/home/x"))),
            PathBuf::from("/cfg/folder/config.json")
        );
        assert_eq!(
            config_path_from(None, Some(PathBuf::from("/home/x"))),
            PathBuf::from("/home/x/.config/folder/config.json")
        );
        assert_eq!(
            config_path_from(None, None),
            std::env::temp_dir().join("folder-config.json")
        );
    }

    #[test]
    fn apply_persisted_config_sets_fields_and_navigates() {
        let root = persisted_temp_root("apply");
        std::fs::create_dir_all(&root).expect("temp dir");
        let mut app = FileManagerApp::default();
        let cfg = PersistedConfig {
            view_mode: "Grid".to_string(),
            sort_key: "Size".to_string(),
            sort_ascending: false,
            show_hidden: true,
            current_path: Some(root.display().to_string()),
            respect_gitignore: true,
            use_pty: false,
        };
        app.apply_persisted_config(&cfg);
        assert_eq!(app.view_mode, ViewMode::Grid);
        assert_eq!(app.sort_key, SortKey::Size);
        assert!(!app.sort_ascending);
        assert!(app.show_hidden);
        assert!(app.respect_gitignore);
        assert!(!app.use_pty);
        assert_eq!(app.navigator.current, root);
        assert!(!app.navigator.go_back(), "restored folder is a fresh root");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_persisted_config_nonexistent_path_keeps_home() {
        let fresh_home = FileManagerApp::default().navigator.current;
        let root = persisted_temp_root("apply-missing");
        let mut app = FileManagerApp::default();
        let cfg = PersistedConfig {
            current_path: Some(root.join("does-not-exist").display().to_string()),
            ..PersistedConfig::default()
        };
        app.apply_persisted_config(&cfg);
        assert_eq!(app.navigator.current, fresh_home);
    }

    #[test]
    fn save_config_creates_parents_and_reloads_equal() {
        let root = persisted_temp_root("save");
        let path = root.join("deep").join("folder").join("config.json");
        let cfg = PersistedConfig {
            view_mode: "Grid".to_string(),
            sort_key: "Modified".to_string(),
            sort_ascending: false,
            show_hidden: true,
            current_path: Some("/tmp/somewhere".to_string()),
            respect_gitignore: true,
            use_pty: false,
        };
        save_config(&path, &cfg).expect("save");
        assert!(path.is_file());
        assert_eq!(load_config(&path), cfg);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn current_persisted_config_keeps_snapshot_path_when_folder_gone() {
        let root = persisted_temp_root("gone");
        let saved = root.join("was-here");
        let app = FileManagerApp {
            persisted_snapshot: Some(PersistedConfig {
                current_path: Some(saved.display().to_string()),
                ..PersistedConfig::default()
            }),
            navigator: Navigator::new(root.join("deleted")),
            ..Default::default()
        };
        assert_eq!(
            app.current_persisted_config().current_path,
            Some(saved.display().to_string())
        );
    }

    #[test]
    fn sync_persisted_config_writes_on_change_only() {
        let root = persisted_temp_root("sync");
        let mut app = FileManagerApp {
            config_path: root.join("folder").join("config.json"),
            ..Default::default()
        };
        let base = app.current_persisted_config();
        app.persisted_snapshot = Some(base.clone());
        app.persisted_attempted = Some(base);

        app.sync_persisted_config();
        assert!(!app.config_path.exists(), "unchanged config is not written");

        app.show_hidden = true;
        app.sync_persisted_config();
        assert!(app.config_path.is_file(), "change is written");
        assert!(load_config(&app.config_path).show_hidden);
        assert_eq!(app.persisted_snapshot, Some(app.current_persisted_config()));

        // Unchanged again: deleting the file is not "repaired" until
        // the live config actually changes.
        std::fs::remove_file(&app.config_path).expect("remove config");
        app.sync_persisted_config();
        assert!(!app.config_path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_persisted_config_failed_write_retries_only_on_next_change() {
        let root = persisted_temp_root("sync-fail");
        std::fs::create_dir_all(&root).expect("temp dir");
        let blocker = root.join("blocker");
        std::fs::write(&blocker, b"file, not a dir").expect("blocker");

        let mut app = FileManagerApp {
            config_path: blocker.join("config.json"),
            ..Default::default()
        };
        let base = app.current_persisted_config();
        app.persisted_snapshot = Some(base.clone());
        app.persisted_attempted = Some(base.clone());

        app.show_hidden = true;
        app.sync_persisted_config();
        assert_eq!(
            app.persisted_snapshot,
            Some(base.clone()),
            "snapshot survives failure"
        );
        let attempted = app.current_persisted_config();
        assert_eq!(app.persisted_attempted, Some(attempted.clone()));

        // Same live config again: no retry (attempted already matches).
        app.sync_persisted_config();
        assert_eq!(app.persisted_snapshot, Some(base));

        // A further change is a new attempt.
        app.view_mode = ViewMode::Grid;
        app.sync_persisted_config();
        assert_eq!(
            app.persisted_attempted,
            Some(app.current_persisted_config())
        );
        assert_ne!(app.persisted_attempted, Some(attempted));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn load_persisted_config_from_dead_path_is_idempotent_no_heal_write() {
        let root = persisted_temp_root("load-idempotent");
        std::fs::create_dir_all(root.join("folder")).expect("temp dirs");
        let path = root.join("folder").join("config.json");
        let dead = root.join("does-not-exist");
        let original = format!(
            "{{\"view_mode\":\"Grid\",\"sort_key\":\"Size\",\"sort_ascending\":false,\
             \"show_hidden\":true,\"current_path\":\"{}\",\"respect_gitignore\":true,\
             \"use_pty\":false}}",
            dead.display()
        );
        std::fs::write(&path, &original).expect("config");

        let mut app = FileManagerApp::default();
        app.load_persisted_config_from(&path);

        // Applied fields took effect; snapshot/attempted come from
        // the live config (dead path dropped), not the file bytes.
        assert_eq!(app.view_mode, ViewMode::Grid);
        assert!(app.show_hidden);
        let applied = app.current_persisted_config();
        // Dead saved path was not applied: the live folder is the
        // default home, which is what the snapshot now records.
        assert_eq!(
            applied.current_path,
            Some(app.navigator.current.display().to_string())
        );
        assert_eq!(app.persisted_snapshot, Some(applied.clone()));
        assert_eq!(app.persisted_attempted, Some(applied));

        let before = std::fs::read(&path).expect("config bytes");
        app.sync_persisted_config();
        let after = std::fs::read(&path).expect("config bytes after sync");
        assert_eq!(before, after, "unchanged startup must not heal-write");
        assert_eq!(app.persisted_snapshot, Some(app.current_persisted_config()));
        let _ = std::fs::remove_dir_all(&root);
    }

    fn uh4_temp_dir(tag: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before epoch")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("folder-uh4-{tag}-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn desktop_entry_parse_sections_and_skips() {
        let content = "[Desktop Entry]\nType=Application\nName=Zed Editor\nExec=zed %f\nMimeType=text/plain;inode/directory;\n[Desktop Action new]\nName=Ignored\nExec=nope\n";
        let app = desktop_entry_parse(content).expect("parses");
        assert_eq!(app.name, "Zed Editor");
        assert_eq!(app.exec, "zed %f");
        assert_eq!(app.mime_types, ["text/plain", "inode/directory"]);

        // Keys before [Desktop Entry] or in a later section ignored;
        // absent Type treated as Application.
        let other_first =
            "[Other]\nName=Wrong\nExec=wrong\n[Desktop Entry]\nName=Right\nExec=right %u\n";
        let app = desktop_entry_parse(other_first).expect("parses");
        assert_eq!(app.name, "Right");

        assert!(desktop_entry_parse("[Desktop Entry]\nName=X\nExec=x\nNoDisplay=true\n").is_none());
        assert!(desktop_entry_parse("[Desktop Entry]\nName=X\nExec=x\nHidden=true\n").is_none());
        assert!(desktop_entry_parse("[Desktop Entry]\nType=Link\nName=X\nExec=x\n").is_none());
        assert!(desktop_entry_parse("[Desktop Entry]\nExec=x\n").is_none());
        assert!(desktop_entry_parse("[Desktop Entry]\nName=X\n").is_none());
        assert!(desktop_entry_parse("Name=X\nExec=x\n").is_none());
    }

    #[test]
    fn exec_argv_field_codes_and_quoting() {
        let target = Path::new("/tmp/some file.txt");
        assert_eq!(
            exec_argv("app %f", target, "App"),
            ["app", "/tmp/some file.txt"]
        );
        assert_eq!(
            exec_argv("app --opt %F", target, "App"),
            ["app", "--opt", "/tmp/some file.txt"]
        );
        // Only the first %f is substituted; later field codes drop.
        assert_eq!(
            exec_argv("app %f %f", target, "App"),
            ["app", "/tmp/some file.txt"]
        );
        assert_eq!(
            exec_argv("app \"a b\" %f", target, "App"),
            ["app", "a b", "/tmp/some file.txt"]
        );
        assert_eq!(
            exec_argv("app %c %i %k %u", target, "App"),
            ["app", "App", "file:///tmp/some%20file.txt"]
        );
        assert_eq!(exec_argv("app %%", target, "App"), ["app", "%"]);
        assert_eq!(
            exec_argv("app \"say \\\"hi\\\"\" %f", target, "App"),
            ["app", "say \"hi\"", "/tmp/some file.txt"]
        );
        // Embedded (substring) field codes.
        assert_eq!(
            exec_argv("app --file=%f", target, "App"),
            ["app", "--file=/tmp/some file.txt"]
        );
        assert_eq!(exec_argv("app %c", target, "App"), ["app", "App"]);
        // Second target-family code in the same token is removed.
        assert_eq!(
            exec_argv("app %f%f", target, "App"),
            ["app", "/tmp/some file.txt"]
        );
        assert_eq!(exec_argv("app a%ib", target, "App"), ["app", "ab"]);
        // %% is placeholder-safe: %%f is literal "%f", no substitution.
        assert_eq!(exec_argv("app %%f", target, "App"), ["app", "%f"]);
        // Pure-code token that empties out is dropped entirely.
        assert_eq!(
            exec_argv("app %i %f", target, "App"),
            ["app", "/tmp/some file.txt"]
        );
        // Unknown %<char> removed inside a token.
        assert_eq!(exec_argv("app x%zy", target, "App"), ["app", "xy"]);
    }

    #[test]
    fn scan_desktop_apps_dedupe_default_first_and_mime_filter() {
        let root = uh4_temp_dir("scan");
        let user_dir = root.join("user");
        let sys_dir = root.join("sys");
        std::fs::create_dir_all(&user_dir).unwrap();
        std::fs::create_dir_all(&sys_dir).unwrap();
        let write_app = |dir: &Path, id: &str, name: &str, mime: &str| {
            std::fs::write(
                dir.join(id),
                format!("[Desktop Entry]\nType=Application\nName={name}\nExec={id} %f\nMimeType={mime}\n"),
            )
            .unwrap();
        };
        write_app(&user_dir, "zed.desktop", "Zed User", "text/plain;");
        write_app(&sys_dir, "zed.desktop", "Zed Sys", "text/plain;");
        write_app(&sys_dir, "alpha.desktop", "Alpha", "text/plain;");
        write_app(&sys_dir, "pic.desktop", "Pic", "image/png;");
        write_app(&sys_dir, "plain.desktop", "Plain", "");

        let config = root.join("mimeapps.list");
        std::fs::write(
            &config,
            "[Default Applications]\ntext/plain=alpha.desktop;zed.desktop;\n[Added Associations]\ntext/plain=zed.desktop\n",
        )
        .unwrap();
        assert_eq!(
            default_desktop_id("text/plain", &config).as_deref(),
            Some("alpha.desktop")
        );

        let apps = scan_desktop_apps_with_config(
            "text/plain",
            &[user_dir.clone(), sys_dir.clone()],
            &config,
        );
        let names: Vec<&str> = apps.iter().map(|app| app.name.as_str()).collect();
        // Default first, then name asc; zed deduped to the user-dir
        // entry; image/empty-mime apps filtered out.
        assert_eq!(names, ["Alpha", "Zed User"]);
        assert_eq!(apps[1].desktop_id, "zed.desktop");

        assert!(
            scan_desktop_apps_with_config("application/pdf", &[user_dir, sys_dir], &config,)
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn which_in_path_and_terminal_candidates() {
        let root = uh4_temp_dir("which");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let make_exec = |name: &str| {
            let path = bin.join(name);
            std::fs::write(&path, b"#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            path
        };
        let kitty = make_exec("kitty");
        let _alacritty = make_exec("alacritty");
        let path_var = format!("{}:/usr/bin", bin.display());
        assert_eq!(which_in_path("kitty", &path_var), Some(kitty.clone()));
        assert_eq!(which_in_path("no-such-term", &path_var), None);
        // Try-next order: ALL present candidates, $TERMINAL first
        // when found, built-in list order otherwise.
        assert_eq!(
            present_terminal_programs(None, &path_var),
            [bin.join("alacritty"), kitty.clone()]
        );
        assert_eq!(
            present_terminal_programs(Some("kitty"), &path_var),
            [kitty.clone(), bin.join("alacritty")]
        );
        // Unknown $TERMINAL falls through to the built-in present set.
        assert_eq!(
            present_terminal_programs(Some("no-such-term-xyz"), &path_var),
            [bin.join("alacritty"), kitty.clone()]
        );
        assert!(present_terminal_programs(None, "/nonexistent-dir-xyz").is_empty());
        // A non-executable file does not count.
        let not_exec = bin.join("notexec");
        std::fs::write(&not_exec, b"x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&not_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        assert_eq!(which_in_path("notexec", &path_var), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wallpaper_argv_and_detection() {
        assert_eq!(
            wallpaper_argv(Path::new("/tmp/a b.png"), WallpaperTool::Swww),
            ["swww", "img", "/tmp/a b.png"]
        );
        let root = uh4_temp_dir("wallpaper");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let swww = bin.join("swww");
        std::fs::write(&swww, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&swww, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(
            detect_wallpaper_tool(&bin.display().to_string()),
            Some(WallpaperTool::Swww)
        );
        assert_eq!(detect_wallpaper_tool("/nonexistent-dir-xyz"), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn compress_default_name_single_and_multi() {
        assert_eq!(
            compress_default_name(&[PathBuf::from("/tmp/mydir")]),
            "mydir.zip"
        );
        assert_eq!(
            compress_default_name(&[PathBuf::from("/tmp/a.txt")]),
            "a.txt.zip"
        );
        assert_eq!(
            compress_default_name(&[PathBuf::from("/tmp/my.dir")]),
            "my.dir.zip"
        );
        assert_eq!(
            compress_default_name(&[PathBuf::from("/tmp/a"), PathBuf::from("/tmp/b")]),
            "Archive.zip"
        );
    }

    #[test]
    fn trash_helpers_range_size_and_parent() {
        let make_entry = |name: &str, original: &str, is_dir: bool| TrashEntry {
            info_path: PathBuf::from(format!("/trash/info/{name}.trashinfo")),
            payload_path: PathBuf::from(format!("/trash/files/{name}")),
            trashed_name: name.to_string(),
            original_path: PathBuf::from(original),
            deletion_date: None,
            is_dir,
        };
        let entries = vec![
            make_entry("a.txt", "/home/u/docs/a.txt", false),
            make_entry("b.txt", "/b.txt", false),
            make_entry("dir", "/home/u/dir", true),
        ];
        assert_eq!(trash_original_parent(&entries[0]), "/home/u/docs");
        assert_eq!(trash_original_parent(&entries[1]), "/");
        assert_eq!(trash_size_text(&entries[2]), "-");
        assert_eq!(trash_size_text(&entries[0]), "-"); // missing payload

        // Range selection over displayed info order (reuses the
        // shared `selection_range` helper, either direction).
        let order: Vec<PathBuf> = entries.iter().map(|e| e.info_path.clone()).collect();
        let range = selection_range(&order, &order[2], &order[0]);
        assert_eq!(range.len(), 3);
        assert!(selection_range(&order, &order[0], Path::new("/nope")).is_empty());
    }

    #[test]
    fn subdir_names_dirs_only_sorted() {
        let root = uh4_temp_dir("subs");
        std::fs::create_dir_all(root.join("zeta")).unwrap();
        std::fs::create_dir_all(root.join("alpha")).unwrap();
        std::fs::write(root.join("file.txt"), b"x").unwrap();
        assert_eq!(subdir_names(&root), ["alpha", "zeta"]);
        assert!(subdir_names(&root.join("missing")).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fallback_mime_table_common_types() {
        assert_eq!(fallback_mime_for_path(Path::new("a.PNG")), "image/png");
        assert_eq!(fallback_mime_for_path(Path::new("a.md")), "text/markdown");
        assert_eq!(
            fallback_mime_for_path(Path::new("a.docx")),
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        );
        assert_eq!(
            fallback_mime_for_path(Path::new("a.zzz")),
            "application/octet-stream"
        );
        assert_eq!(mime_of_target(Path::new("/tmp"), true), "inode/directory");
    }

    #[test]
    fn present_terminals_filters_injected_presence_in_order() {
        let candidates = ["myterm", "alacritty", "kitty", "xterm"];
        let present = present_terminals(&candidates, &|name| name == "kitty" || name == "xterm");
        assert_eq!(present, ["kitty", "xterm"]);
        assert!(present_terminals(&candidates, &|_| false).is_empty());
        assert_eq!(
            present_terminals(&candidates, &|_| true),
            ["myterm", "alacritty", "kitty", "xterm"]
        );
        // Candidates-in-order: $TERMINAL first, then the built-ins.
        let ordered = terminal_candidates_in_order(Some("  kitty "));
        assert_eq!(ordered[0], "kitty");
        // env program deduped against the built-in list (kitty once).
        assert_eq!(ordered.iter().filter(|n| n.as_str() == "kitty").count(), 1);
        assert_eq!(ordered.len(), TERMINAL_CANDIDATES.len());
        let ordered_custom = terminal_candidates_in_order(Some("myterm"));
        assert_eq!(ordered_custom.len(), TERMINAL_CANDIDATES.len() + 1);
        assert_eq!(
            terminal_candidates_in_order(Some("   ")).len(),
            TERMINAL_CANDIDATES.len()
        );
        assert_eq!(
            terminal_candidates_in_order(None).len(),
            TERMINAL_CANDIDATES.len()
        );
    }

    #[test]
    fn resolve_dest_input_absolute_relative_and_tilde() {
        let current = Path::new("/home/user/project");
        // Absolute passes through unchanged.
        assert_eq!(
            resolve_dest_input("/srv/data", current),
            PathBuf::from("/srv/data")
        );
        // Relative joins onto current lexically.
        assert_eq!(
            resolve_dest_input("sub/dir", current),
            PathBuf::from("/home/user/project/sub/dir")
        );
        assert_eq!(
            resolve_dest_input("  sub  ", current),
            PathBuf::from("/home/user/project/sub")
        );
        // ~/x and ~ expand to absolute home paths (no join).
        assert_eq!(resolve_dest_input("~", current), home_dir());
        assert_eq!(resolve_dest_input("~/x", current), home_dir().join("x"));
        assert!(resolve_dest_input("~/x", current).is_absolute());
    }
}
