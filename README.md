# Folder

<p align="center"><img src="assets/blackhole.png" width="180" alt="Black hole"></p>

Folder is a desktop file manager written in Rust. It runs as one native
binary built with egui. The same binary holds the file operations and a
built-in reader for text, code, images, PDF, DOCX, XLSX, and CSV files, so
most opening, checking, and small editing happens without leaving the app.

## File operations

- Starts in the last folder you visited (your home directory on first
  launch). View mode, sort order, the hidden-files toggle, and the search
  and runner toggles persist in `~/.config/folder/config.json`. The
  sidebar lists the XDG user folders (Desktop, Documents, Downloads,
  Pictures, Music, Videos), `/`, and Trash.
- Breadcrumbs, an editable path field, Back, Forward, and Up navigation.
- List and grid views, folders first, sortable by name, size, or modified
  time. `Ctrl+F` filters the current folder by name. `Ctrl+H` toggles
  hidden files.
- Create folders and empty files, rename, copy, cut, paste, and copy a
  path from the context menu.
- Select several files at once (Ctrl+click toggles, Shift+click extends a
  range, Ctrl+A selects all) and operate on the whole selection. The list
  works from the keyboard: arrow keys, Home/End, PageUp/PageDown, Enter
  to open, Space to toggle, F2 to rename, and typing jumps to matching
  names. Ctrl+C, Ctrl+X, and Ctrl+V copy, cut, and paste, and copied
  files also land on the system clipboard as a file list that other apps
  can paste from; files copied elsewhere paste back in with Ctrl+V.
- The context menu also has Open With (other registered apps for the
  file type), Open Terminal Here, Compress (into a zip), Extract Here
  for archives, Copy to and Move to a folder you pick, and Set as
  Wallpaper for images when `swww` is installed.
- Delete moves files to the trash. The Trash view in the sidebar lists
  what is trashed with each file's original location and deletion date:
  restore entries from there, delete permanently, or empty the trash.
  Permanent delete and overwriting an
  existing file both ask first, and cancelling either changes nothing on
  disk.
- Files open in their default application, except the types the Reader
  below handles natively.

## Search everything

Ctrl+F filters the current folder. Turning on **Global** next to the search
field searches file names across the whole disk instead. The scan runs on
background threads with the `jwalk` walker, skips `/proc`, `/sys`, `/dev`,
and `/run`, and streams matches into the list while it runs. Press Enter
in the search field to start, Stop to cancel. Results cap at 5,000 hits,
the first 500 are rendered, and the status bar keeps the true total. This
search matches names and paths only. It does not read file contents.
Repeat searches use a cached filename index. When the cache is missing
or older than a week, the search runs live and the index rebuilds in the
background for next time. Nothing is indexed at startup: a launch with
no search does no disk-wide walk.

## Reader

Double-clicking a supported file opens it in the Reader window.

- Text and code open as highlighted, read-only text first. The Edit button
  switches to an editable view with syntect highlighting (dark theme,
  JetBrains Mono). Save with the Save button or Ctrl+S. Closing with
  unsaved changes asks first, including when you quit the whole app.
  Files over 2 MiB preview truncated and stay read-only, so a partial
  buffer can never overwrite the full file.
- Images open fit to the window with zoom controls.
- PDF files render page by page through poppler, with previous/next
  buttons and a page counter. Editing, annotating, and searching inside
  PDF files are not supported.
- DOCX files open as paragraphs. Headings keep their level, table cells
  are indented, and Edit mode edits one paragraph at a time. Saving
  rewrites the paragraphs inside the original package, so styles, images,
  and the rest of the document stay where they were. Text boxes are not
  separate entries: their text folds into the enclosing paragraph.
- XLSX files open as a grid with one tab per sheet. Click a cell twice
  (or press Enter on it) to edit. A value starting with `=` is stored as a
  formula and keeps its cached result. Save applies only the cells you
  changed, straight into the original workbook. Rows and columns can be
  added and removed, sheets can be added, deleted, and renamed.
- CSV and TSV files open as a grid too. The delimiter (comma, semicolon,
  tab, or pipe) is detected from the first line and written back on save,
  with quoting handled by the `csv` crate.

Every editor in the Reader is manual-save. Nothing writes to disk while
you type, and the dirty indicator plus the close confirmation cover the
Reader window, opening another file, and quitting the app.

## Built for large files

Opening a big file should not hang the window. Text view renders only the
lines on screen and previews at most 2 MiB. Syntax highlighting turns off
above 256 KiB so typing stays responsive. Spreadsheet grids build only
the cells inside the viewport, so a 100,000 row by 200 column CSV scrolls
like a small one. Column widths are sampled from the content when a sheet
opens and grow as cells grow, numbers and dates align right, and booleans
center. PDF pages render on a background thread, cache the last
few pages, and prefetch the next one. DOCX view draws paragraphs as
grouped text jobs instead of one widget per paragraph.

## Run code from the Reader

Text and code files get a Run button. Folder looks for a toolchain on your
system and compiles or runs the file in its own folder: Rust (single file
with rustc, or cargo run inside a Cargo project), C and C++ with
cc/gcc/clang or c++/g++/clang++, Go, Java single-file programs, Python,
Node.js, TypeScript through tsx, bash, Ruby, Perl, PHP, and Lua. Output
streams into a panel under the editor with a Stop button. Programs that
read input get a line field in that panel: type, press Enter, and the line
goes to the program. The EOF button closes its input. Runs use a
pseudo-terminal by default (toggle it off for a plain pipe), so programs
that check for a terminal see one, and Stop kills the whole process
group. Click the output area to capture the keyboard: keystrokes,
Ctrl+C, and arrow keys go straight to the program until you click
outside. The Terminal button in the toolbar opens a shell in the current
folder with the same input and capture behavior.

If the toolchain is missing, Run opens a dialog instead of failing
silently. Each missing tool lists the Arch install command with a copy
button and a download link to the official page. Folder never downloads
or runs installers by itself. A dirty buffer is saved before a run starts,
and only when the toolchain is actually there.

## Editing documents, Office style

DOCX and XLSX editing presents ribbon-style toolbars.

For DOCX, select a paragraph and use the ribbon to toggle bold, italic,
and underline, set the font name and size, align left, center, right, or
justify, and apply paragraph styles (Normal, Heading 1 to 3, Title).
Saving writes the formatting into the paragraph's first run in the
original package. The preview inside Folder approximates fonts it does
not have installed; the saved file carries the real names.

For XLSX, the formula bar shows the selected cell's formula or value,
the name box jumps to an address like `B7`, and grid cells show computed
values with number formats applied (0, 0.00, percent, thousands
separators). The style toolbar sets bold, italic, underline, font, size,
fill, alignment, wrap, and number format on the selection. Shift-click
extends a selection, and the status line reports Sum, Average, and Count
over the numeric cells in it. Renaming a sheet recreates it, so charts
and drawings on that sheet are not carried over.

## Markdown and Mermaid

Markdown files open in the text editor as before, with a Preview toggle
that renders headings, lists, tables, task lists, code blocks, and links
in place. Fenced `mermaid` blocks and `.mmd` files render as diagrams:
flowcharts, sequence diagrams, git graphs, and pie charts. Diagram types
outside that subset fall back to showing the source text.

## How this repo grew

```mermaid
gitGraph
  commit id: "spec + plan"
  commit id: "file manager core"
  commit id: "confirmation dialogs"
  tag: "v1"
  commit id: "global search"
  commit id: "reader edit mode"
  commit id: "docx, xlsx, csv"
  commit id: "performance overhaul"
  commit id: "run panel"
  commit id: "office ribbon"
  commit id: "markdown + mermaid"
```

## Git panel

When the current folder is inside a Git repository, a Git button appears
in the toolbar. The panel lists working tree changes with staged marks,
shows the diff for the selected file, and lists recent commits. Files can
be staged and unstaged per entry, and staged changes can be committed
from the panel message field. The panel also shows how far the branch is
ahead of or behind its upstream and can push to it (plain `git push`, no
force flags). Global search can also respect the repo's `.gitignore`
with the checkbox next to the search field.

## Build

You need a stable Rust toolchain. PDF rendering needs poppler at runtime
(`pdftoppm` and `pdfinfo`, package name `poppler-utils` on Arch):

```bash
cargo build --release
./target/release/folder
```

The UI uses JetBrains Mono when it is installed on your system and falls
back to a bundled monospace font when it is not.

## Add it to your app launcher

Copy the binary somewhere on your PATH and add a desktop entry:

```bash
cp target/release/folder ~/.local/bin/folder
```

`~/.local/share/applications/folder.desktop`:

```ini
[Desktop Entry]
Name=Folder
Comment=File manager with built-in reader and whole-disk search
Exec=/home/kastra/.local/bin/folder
Icon=folder
Terminal=false
Type=Application
Categories=Utility;FileManager;
Keywords=files;search;explorer;reader;
StartupWMClass=folder
```

On Ryoku (Super+Space) and other launchers that read desktop entries, the
app then shows up in search as **Folder**. After rebuilding, copy the new
binary over `~/.local/bin/folder` to update it.

## Shortcuts

- Ctrl+F: focus search
- Ctrl+H: toggle hidden files
- Ctrl+L: focus the path field
- Ctrl+A: select all in the current folder
- Ctrl+C / Ctrl+X / Ctrl+V: copy, cut, paste (system clipboard aware)
- Ctrl+Shift+N: new folder
- Arrow keys, Home/End, PageUp/PageDown: move through the file list
- Enter: open the selected file or folder
- Space: toggle the current file in the selection
- F2: rename the current file
- Delete: send the selection to trash
- Backspace: go to the parent folder
- Typing a name: jump to the first file starting with it
- Ctrl+S: save, while editing in the Reader

## License

Copyright 2026 SoonOver. All rights reserved.

Dibuat oleh SoonOver.
