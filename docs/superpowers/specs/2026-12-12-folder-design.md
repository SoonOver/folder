# Folder — Desktop File Manager (Rust)

Date: 2026-12-12
Status: awaiting owner approval

## Intent and why

A personal file manager built from scratch in Rust, as a native desktop
executable. The owner wants their own folder/file manager instead of relying
only on the system's file manager, running on this Linux desktop
(Arch-based, Wayland/Hyprland, Rust 1.100 available).

## Goals (v1)

- Native desktop window (no browser) in a single Rust binary.
- Browse the real filesystem starting at `$HOME`.
- Sidebar bookmarks: Home, Desktop, Documents, Downloads, Pictures,
  Music, Videos (resolved from XDG user dirs when available), plus root `/`.
- Path bar with breadcrumbs and an editable text path; Back / Forward /
  Up navigation with history.
- Main panel: list view and grid view (toggle). Folders first, then files.
  Sort by name / size / modified time, ascending or descending.
- Show/hide hidden files (dotfiles), off by default, toggle in toolbar
  (Ctrl+H).
- Filter/search files by name within the current folder (Ctrl+F).
- Open a folder by double-click. Open a file by double-click: supported
  types (text/code, images, PDF) open in the built-in File Reader (see
  below); anything else opens with the OS default application
  (`xdg-open` via `opener` crate).
- Built-in File Reader (owner addition, 2026-12-12), opened from a file's
  double-click or its context menu ("Open in Reader" / Preview):
  - Text/code: read as UTF-8 text in a scrollable view. Non-UTF-8/binary
    content shows a notice instead of garbage. Very large files are
    capped (read a bounded prefix) with a "truncated" notice.
  - Images: decode with the `image` crate, fit-to-window by default,
    zoom in/out controls.
  - PDF: page navigation (prev/next, "page N of M"). Pages are rendered
    by the system `pdftoppm` (poppler, verified present on this machine)
    to PNG and shown as textures; if `pdftoppm` is missing, an error
    tells the owner poppler-utils is required. No PDF editing,
    annotation, or in-PDF text search in v1.
- Content menu (right-click) and toolbar actions:
  New Folder, New File (empty), Rename, Copy, Cut, Paste, Delete to Trash,
  Copy Path, Properties, Open in Reader (supported types).
- Rename via a small edit dialog/window. If the destination name already
  exists (rename, copy, cut/paste), show a confirmation dialog first —
  "overwrite or cancel" — never overwrite silently. Cancel aborts the
  whole operation before anything is changed.
- Delete has two actions: move to the system trash (`trash` crate,
  the default Delete key/action), and permanent delete as a separate
  explicit action behind a confirmation dialog naming the item(s).
  Failures are reported, not fatal.
- Status bar: item count, selected item name/size, current path.
- Properties view: name, type, size (folders: entry count, no recursive
  size in v1), modified time, permissions (unix mode bits as text).
- Errors (permission denied, file vanished, collision) shown to the user;
  the app never crashes on an unreadable directory — it shows the error
  and stays on the last readable path metadata it has.

## Non-goals (v1)

- No zip/unzip, no remote/SFTP/network places, no sudo/root operations.
- No built-in file editing (the Reader is read-only), no image thumbnails
  in the file list (type badge + extension label there; the Reader shows
  the full image when opened), no drag-and-drop between windows or from
  the OS.
- No silent overwrite and no unconfirmed permanent delete (see Decisions).
- Not a general desktop feature: no custom icons theme, no plugins.

## Constraints

- Linux/Wayland on this machine; build with Cargo, no frontend toolchain.
- UI language is mixed file-manager style (owner decision): common terms
  stay English (Open, Rename, Copy, …), error/confirmation messages in
  relaxed Indonesian.
- Must compile and run with the Rust 1.100.1 toolchain present here.
- Single binary produced by `cargo build --release`; no installer needed.

## Approaches considered

1. **Native egui/eframe (chosen).** Immediate-mode GUI in Rust, one
   `cargo` binary, fast iteration, no webview/frontend build chain.
   Trade-off: less "native OS look", self-drawn widgets; acceptable for v1.
2. **Tauri (web UI + Rust backend).** Prettiest UI potential and the owner
   mentioned a browser earlier, but it means a JS/HTML frontend plus a
   webview dependency chain. Rejected for v1: heavier setup, and the
   owner explicitly chose desktop native over the browser-local route.
3. **Iced / Slint / TUI (ratatui).** Iced/Slint are viable Rust GUIs but
   more boilerplate / a second UI language for this scope; TUI was offered
   and not chosen (owner wants a desktop file manager, not terminal UI).

## How it is built (builder's structure)

- One Cargo binary crate (`folder`), modules roughly:
  - `main` — eframe app bootstrap, window size/title.
  - `app` — state: current path, history stacks, selection, view mode,
    sort/filter/hidden settings, clipboard (internal), pending dialogs.
  - `fs_ops` — list/read directory entries (name, is_dir, size, mtime,
    mode), create folder/file, rename, copy/cut/paste, trash/permanent
    delete, open file, copy path. All filesystem errors returned as
    `Result<_, String>` for display; operations check for destination
    collisions up front and the UI asks overwrite/cancel before any
    overwrite happens.
  - `ui` — sidebar, toolbar, path bar, list/grid rendering, context menu,
    dialogs (rename, properties, new folder/file name prompt, overwrite
    confirmation, permanent-delete confirmation, error).
  - `reader` — classifies a file (text / image / PDF / other) by
    extension with content sniffing fallback; loads bounded UTF-8 text,
    decodes images via `image`, renders PDF pages by shelling out to
    `pdftoppm`/`pdfinfo` and decoding the PNG; exposes egui textures.
- Dependencies (builder may adjust versions, keep minimal): `eframe`,
  `egui`, `directories` (home/XDG user dirs), `opener`, `trash`, `image`.
  Runtime (not Cargo): `pdftoppm` + `pdfinfo` from poppler-utils for PDF.
- Listing is re-read from disk after every mutating operation and on
  Refresh; no file watcher in v1.
- Iconography v1 (builder's call): text/extension badges and simple drawn
  markers, not emoji glyphs (font-dependent) and no icon theme.

## Success looks like

`cargo run --release` opens a window at `$HOME`; the owner can navigate,
create/rename/trash/copy files, permanently delete only after confirming,
open files in their default apps, read text/image/PDF files in the
built-in Reader, search the current folder, and nothing crashes on
permission-denied folders or unreadable files.

## Decisions (owner, 2026-12-12)

1. **GUI:** egui/eframe, single native Rust binary (not Tauri, not browser).
2. **Name collision:** ask first — overwrite or cancel (see Goals).
3. **Delete:** trash by default, plus permanent delete behind a
   confirmation dialog.
4. **UI language:** mixed file-manager style — common terms English,
   error/confirmation messages relaxed Indonesian.
5. **App/binary name:** `folder` (project folder name) — builder's call,
   owner may rename later.
6. **File Reader:** built-in, read-only, for text/code + images + PDF
   ("semua yang bisa"). PDF rendering via system poppler (`pdftoppm`)
   in v1; double-click on supported types opens the Reader, other
   files keep opening in their default app.
7. **Look & feel (owner, 2026-12-13):** ASCII art (inspired by ryoku.dev
   / GitHub references) used ONLY as background/decoration — e.g. the
   empty-folder state — while the rest of the UI stays a normal file
   manager. Font is JetBrains Mono everywhere.
8. **Global search (owner, 2026-12-13):** besides filtering the current
   folder, a search mode scans the whole disk from `/` by file name
   (skipping `/proc`, `/sys`, `/dev`, `/run`; permission errors skipped),
   running parallel/streaming on a background thread with cancellation
   and a result cap, so it stays fast. Content (grep) search is out.
9. **Reader edit mode (owner, 2026-12-13):** text/code files can be
   edited in the Reader with syntax highlighting (syntect, dark theme
   matching the UI). Saving is manual (Ctrl+S / Save button); closing
   or discarding with unsaved changes asks first. Truncated (>2 MiB)
   and binary previews stay read-only — editing a partial buffer must
   never overwrite the full file. Images/PDF stay read-only.
10. **Performance for large files (owner, 2026-12-13):** opening and
    scrolling large text, DOCX, CSV/XLSX grids, images, and PDFs must
    stay responsive. Rendering is virtualized (only visible rows/cells
    are built), PDF pages render on a background thread with a small
    page cache and prefetch, images are downscaled for display, and
    syntax highlighting switches off above a size cap (plain editing
    instead) rather than stalling keystrokes.
11. **Run code from the Reader (owner, 2026-12-13):** text/code files
    can be compiled/run from inside Folder using toolchains found on
    the system (rustc/cargo, cc/g++, python3, node, go, java, bash, and
    other interpreters by extension). Output streams into a panel in
    the Reader with Stop. If a toolchain is missing, a dialog offers
    to open the official download page and copy the install command —
    Folder never downloads or executes installers by itself. A dirty
    buffer is saved before running.
12. **Office-style editing surfaces (owner, 2026-12-13):** DOCX and
    XLSX editing presents ribbon-style toolbars like Microsoft Office:
    DOCX gains paragraph formatting (bold/italic/underline, font name
    and size, alignment, paragraph styles) applied in place; XLSX
    gains a formula bar, name box, cell styles (bold/italic/underline,
    font, fill, alignment, number formats), and a status bar. Grid
    cells show computed values like Excel, formulas live in the
    formula bar.
13. **Speed round two (owner, 2026-12-13):** CSV grids of 100k+ rows by
    200 columns must open and scroll smoothly (virtualized rendering,
    dirty-flag, content-sized columns). Large text/DOCX/PDF views are
    virtualized or async. A filename index cache makes repeat global
    searches near-instant.
14. **Real terminals where they belong (owner, 2026-12-13):** the code
    runner gains PTY mode (programs see a real terminal, Stop kills the
    whole process group) with piped line input as fallback, plus an
    integrated shell. Interactive input works by typing in the panel.
15. **Repo-aware Folder (owner, 2026-12-13):** a Git panel shows status
    and diffs for the current folder's repository, and global search can
    respect `.gitignore`. Archives (zip/tar) can be browsed and
    extracted. Image thumbnails appear in grid view, the current folder
    auto-refreshes on disk changes, and the editor gains find/replace
    and multiple open files in tabs.
16. **Archive classification precedence (controller ruling, 2026-12-13):**
    known extensions win in per-frame classification (no magic sniffing
    per grid cell); a zip-magic file with a claimed extension (e.g. a
    misnamed `.txt`) still opens as an archive via an open-time sniff in
    the double-click dispatch.

## Left to the builder

- Exact egui widget layout/polish, badge design, keyboard shortcuts beyond
  Ctrl+F / Ctrl+H / Delete / Ctrl+L, internal module split, error wording.
- Whether list-view columns are name/size/modified (proposed) — builder
  may trim if egui layout fights it, keeping name+size+modified if possible.
