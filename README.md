# Folder

```
  +------------+
  |  folder    +-----------------+
  |  .txt  .rs   .pdf            |
  |                              |
  +------------------------------+
```

Folder is a desktop file manager written in Rust. It runs as one native
binary built with egui. The same binary holds the file operations and a
built-in reader for text, code, images, PDF, DOCX, XLSX, and CSV files, so
most opening, checking, and small editing happens without leaving the app.

## File operations

- Starts at your home directory, with sidebar bookmarks for the XDG user
  folders (Desktop, Documents, Downloads, Pictures, Music, Videos) and `/`.
- Breadcrumbs, an editable path field, Back, Forward, and Up navigation.
- List and grid views, folders first, sortable by name, size, or modified
  time. `Ctrl+F` filters the current folder by name. `Ctrl+H` toggles
  hidden files.
- Create folders and empty files, rename, copy, cut, paste, and copy a
  path from the context menu.
- Delete moves files to the trash. Permanent delete and overwriting an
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
- Delete: send the selection to trash
- Ctrl+S: save, while editing in the Reader

## License

Copyright 2026 SoonOver. All rights reserved.

Dibuat oleh SoonOver.
