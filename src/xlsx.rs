//! XLSX (Excel) in-place sheet/cell reader/editor core.
//!
//! `load_xlsx` reads a workbook into a plain model (`XlsxDocument`):
//! sheets in workbook order (hidden sheets included), each sheet's `rows`
//! covering the bounding box of its non-empty cells (empty positions inside
//! the box are default cells; a completely empty sheet has `rows = vec![]`).
//!
//! `save_xlsx` is an *in-place diff application*: it reloads the workbook
//! from disk as the baseline, then applies only cells whose edited
//! value/formula differ from the baseline, and writes the workbook back via
//! a temp file + rename. Untouched cells are never rewritten by us, so their
//! styles, formulas and cached results survive as much as the underlying
//! library (umya-spreadsheet 3.1) preserves them through a read/write cycle.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use umya_spreadsheet::{Workbook, Worksheet};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, PartialEq, Debug, Default)]
pub struct XlsxCell {
    pub value: String,
    pub formula: Option<String>,
}

#[derive(Clone, PartialEq, Debug)]
pub struct XlsxSheet {
    pub name: String,
    pub rows: Vec<Vec<XlsxCell>>,
}

#[derive(Clone, PartialEq, Debug)]
pub struct XlsxDocument {
    pub sheets: Vec<XlsxSheet>,
}

/// Load an xlsx workbook into the plain model.
///
/// Sheets appear in workbook order; hidden sheets are included (they are
/// data). Each sheet's `rows` covers the bounding box (from A1) of its
/// non-empty cells: every position inside the box is present, empty ones as
/// default cells. A completely empty sheet yields `rows = vec![]`.
///
/// `XlsxCell::value` is the library's raw string form of the cell
/// (`umya_spreadsheet` `Cell::value()`): numbers rendered plainly (`"1"`,
/// `"2.5"`), booleans as `TRUE`/`FALSE`, dates as their underlying serial
/// number string (no date formatting is invented). `formula` is
/// `Some("=SUM(A1:A2)")` (leading `=` added) when the cell holds a formula,
/// else `None`; `value` is then the formula's cached result.
///
/// Errors (missing file, corrupt/not-xlsx content) return `Err` with the
/// path; this never panics on bad input.
pub fn load_xlsx(path: &Path) -> Result<XlsxDocument, String> {
    let book = load_workbook(path)?;
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| workbook_to_document(&book))) {
        Ok(doc) => Ok(doc),
        Err(_) => Err(format!(
            "failed to read xlsx workbook {}: conversion panicked on corrupt input",
            path.display()
        )),
    }
}

/// Validate one edited sheet name for saving (Excel rules): non-empty with
/// no leading/trailing whitespace (conservative: `name` must equal its own
/// trim and the trimmed form must be non-empty, so all-whitespace names are
/// rejected too), at most 31 *characters*, and none of `[]:*?/\`.
///
/// Save-side only by design: loading deliberately does not reject existing
/// files whose sheet names are odd but readable.
fn validate_sheet_name(path: &Path, name: &str) -> Result<(), String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || name != trimmed {
        return Err(format!(
            "failed to save xlsx workbook {}: invalid sheet name {name:?}: must be non-empty and have no leading/trailing whitespace",
            path.display()
        ));
    }
    if name.chars().count() > 31 {
        return Err(format!(
            "failed to save xlsx workbook {}: invalid sheet name {name:?}: longer than 31 characters",
            path.display()
        ));
    }
    if name.contains(['[', ']', ':', '*', '?', '/', '\\']) {
        return Err(format!(
            "failed to save xlsx workbook {}: invalid sheet name {name:?}: contains one of []:*?/\\",
            path.display()
        ));
    }
    Ok(())
}

/// Save `doc` back to `path` *in place*.
///
/// The workbook is reloaded from `path` as the baseline; only cells whose
/// edited value/formula differ from the baseline are written into the
/// workbook object, so untouched sheets, cells, formulas and styles survive
/// as much as the library's read/write cycle preserves them. Cells cleared
/// in the model (empty value, no formula) are cleared on disk. Writing a
/// literal follows umya's `set_value` type guessing: `""` clears the cell,
/// an `f64`-parseable string becomes a number, `TRUE`/`FALSE` become a
/// boolean, an Excel error literal becomes an error cell, anything else
/// becomes a string; setting a literal also removes any formula. The
/// `formula` field is authoritative: when it is `Some`, the formula is set
/// (leading `=` stripped, as the library expects) and a changed `value`
/// becomes its cached result.
///
/// Sheets are matched by name — never renamed. A sheet in `doc` that is not
/// on disk is created (appended at the end, in `doc` order, with umya
/// defaults); a sheet on disk missing from `doc` is removed. Consequently
/// "renaming" a sheet in the model is expressed as remove + add: the new
/// sheet carries the edited cell contents but not the old sheet's styles.
/// Existing sheets are never reordered. An empty `doc`, an invalid or
/// case-insensitively duplicate sheet name (see `validate_sheet_name`), or
/// a missing/corrupt `path` file is an `Err` before anything is written —
/// validation happens before any file access.
///
/// If nothing differs from the on-disk baseline (no sheets added/removed
/// and no cell changed), the save is a no-op: it returns `Ok(())` without
/// rewriting the file, so the original bytes are untouched.
///
/// Output goes to a temp file in the same directory, renamed over the
/// original; any failure deletes the temp file and leaves the original
/// intact. The load conversion and the whole mutation phase are wrapped
/// in `catch_unwind`: a panic there becomes an `Err` and, because the
/// rename only happens after successful serialization, the original file
/// is still untouched.
pub fn save_xlsx(path: &Path, doc: &XlsxDocument) -> Result<(), String> {
    if doc.sheets.is_empty() {
        return Err(format!(
            "failed to save xlsx workbook {}: document has no sheets",
            path.display()
        ));
    }
    // Pre-validation, before any file access: Excel sheet-name rules plus
    // case-insensitive uniqueness within the edited doc.
    let mut doc_names: HashSet<&str> = HashSet::new();
    let mut doc_names_lower: HashSet<String> = HashSet::new();
    for sheet in &doc.sheets {
        validate_sheet_name(path, &sheet.name)?;
        if !doc_names_lower.insert(sheet.name.to_lowercase()) {
            return Err(format!(
                "failed to save xlsx workbook {}: duplicate sheet name {:?}",
                path.display(),
                sheet.name
            ));
        }
        doc_names.insert(sheet.name.as_str());
    }

    let mut book = load_workbook(path)?;
    let baseline = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        workbook_to_document(&book)
    })) {
        Ok(doc_model) => doc_model,
        Err(_) => {
            return Err(format!(
                "failed to save xlsx workbook {}: baseline conversion panicked on corrupt input",
                path.display()
            ));
        }
    };

    // Sheets on disk but missing from the document are removed.
    let to_remove: Vec<String> = baseline
        .sheets
        .iter()
        .filter(|s| !doc_names.contains(s.name.as_str()))
        .map(|s| s.name.clone())
        .collect();

    // Mutation phase: removes, sheet creations and cell diffs. Wrapped so
    // a library panic becomes a contextual Err; nothing has been written
    // yet at this point, so the original file remains untouched.
    let display = path.display().to_string();
    let mutation = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx =
            |e: umya_spreadsheet::XlsxError| format!("failed to save xlsx workbook {display}: {e}");
        let mut changed = !to_remove.is_empty();
        for name in &to_remove {
            book.remove_sheet_by_name(name).map_err(ctx)?;
        }
        // Apply cell diffs to common sheets; create sheets missing on disk.
        for edited in &doc.sheets {
            match baseline.sheets.iter().find(|s| s.name == edited.name) {
                Some(base) => {
                    let worksheet = book.sheet_by_name_mut(&edited.name).map_err(ctx)?;
                    changed |= apply_sheet_diff(worksheet, edited, base);
                }
                None => {
                    let worksheet = book.new_sheet(edited.name.clone()).map_err(ctx)?;
                    changed = true;
                    let empty = XlsxSheet {
                        name: edited.name.clone(),
                        rows: Vec::new(),
                    };
                    apply_sheet_diff(worksheet, edited, &empty);
                }
            }
        }
        Ok::<bool, String>(changed)
    }));
    let changed = match mutation {
        Ok(Ok(changed)) => changed,
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            return Err(format!(
                "failed to save xlsx workbook {}: applying changes panicked; original file untouched",
                path.display()
            ));
        }
    };

    if !changed {
        return Ok(());
    }
    write_via_temp(path, &book)
}

fn load_workbook(path: &Path) -> Result<Workbook, String> {
    let owned = path.to_path_buf();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        umya_spreadsheet::reader::xlsx::read(&owned)
    })) {
        Ok(Ok(book)) => Ok(book),
        Ok(Err(e)) => Err(format!(
            "failed to read xlsx workbook {}: {e}",
            path.display()
        )),
        Err(_) => Err(format!(
            "failed to read xlsx workbook {}: parser panicked on corrupt input",
            path.display()
        )),
    }
}

fn workbook_to_document(book: &Workbook) -> XlsxDocument {
    let mut sheets = Vec::new();
    for worksheet in book.sheet_collection() {
        let mut cells: HashMap<(u32, u32), XlsxCell> = HashMap::new();
        let mut max_row: u32 = 0;
        let mut max_col: u32 = 0;
        for cell in worksheet.cells() {
            let coord = cell.coordinate();
            let (col, row) = (coord.col_num(), coord.row_num());
            let formula = if cell.is_formula() {
                Some(format!("={}", cell.formula()))
            } else {
                None
            };
            let value = cell.value().into_owned();
            if value.is_empty() && formula.is_none() {
                continue;
            }
            max_row = max_row.max(row);
            max_col = max_col.max(col);
            cells.insert((row, col), XlsxCell { value, formula });
        }

        let mut rows: Vec<Vec<XlsxCell>> = Vec::new();
        for row in 1..=max_row {
            let mut row_cells = Vec::with_capacity(max_col as usize);
            for col in 1..=max_col {
                row_cells.push(cells.get(&(row, col)).cloned().unwrap_or_default());
            }
            rows.push(row_cells);
        }
        sheets.push(XlsxSheet {
            name: worksheet.name().to_string(),
            rows,
        });
    }
    XlsxDocument { sheets }
}

/// Write only the cells that differ between `edited` and `baseline`.
/// Returns whether any cell was changed.
fn apply_sheet_diff(worksheet: &mut Worksheet, edited: &XlsxSheet, baseline: &XlsxSheet) -> bool {
    let mut changed = false;
    let cell_at = |sheet: &XlsxSheet, row: usize, col: usize| -> XlsxCell {
        sheet
            .rows
            .get(row)
            .and_then(|r| r.get(col))
            .cloned()
            .unwrap_or_default()
    };

    let n_rows = edited.rows.len().max(baseline.rows.len());
    for row in 0..n_rows {
        let edited_cols = edited.rows.get(row).map_or(0, Vec::len);
        let baseline_cols = baseline.rows.get(row).map_or(0, Vec::len);
        for col in 0..edited_cols.max(baseline_cols) {
            let edited_cell = cell_at(edited, row, col);
            let baseline_cell = cell_at(baseline, row, col);
            if edited_cell == baseline_cell {
                continue;
            }
            changed = true;
            let cell = worksheet.cell_mut((col as u32 + 1, row as u32 + 1));
            match &edited_cell.formula {
                Some(formula) => {
                    let text = formula.strip_prefix('=').unwrap_or(formula.as_str());
                    cell.set_formula(text);
                    if edited_cell.value != baseline_cell.value {
                        cell.set_formula_result_default(edited_cell.value.clone());
                    }
                }
                None => {
                    cell.set_value(edited_cell.value.clone());
                }
            }
        }
    }
    changed
}

fn write_via_temp(path: &Path, book: &Workbook) -> Result<(), String> {
    // create_new refuses to follow a pre-planted symlink/file at the temp
    // path; if creation fails we created nothing, so nothing is removed.
    // Only a temp this call created is ever removed (below).
    let (tmp, mut file) = create_temp_file(path)?;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        umya_spreadsheet::writer::xlsx::write_writer(book, &mut file)
            .map_err(|e| format!("failed to write xlsx workbook {}: {e}", path.display()))?;
        file.sync_all().map_err(|e| {
            format!("failed to write xlsx workbook {}: {e}", tmp.display())
        })?;
        // Copy the original file's permissions onto the temp before rename
        // (mirrors `save_docx`: unreadable metadata is an Err).
        let permissions = std::fs::metadata(path)
            .map(|m| m.permissions())
            .map_err(|e| {
                format!("failed to save xlsx workbook {}: {e}", path.display())
            })?;
        std::fs::set_permissions(&tmp, permissions)
            .map_err(|e| format!("failed to save xlsx workbook {}: {e}", path.display()))?;
        std::fs::rename(&tmp, path)
            .map_err(|e| format!("failed to save xlsx workbook {}: {e}", path.display()))?;
        Ok::<(), String>(())
    }));
    let result = match result {
        Ok(r) => r,
        Err(_) => Err(format!(
            "failed to save xlsx workbook {}: writer panicked",
            path.display()
        )),
    };
    if result.is_err() {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Create a fresh temp file next to the target, retrying with the next
/// counter value if the name collides with a stale temp from another run
/// (mirrors `csv_model::create_temp_file`).
fn create_temp_file(path: &Path) -> Result<(PathBuf, std::fs::File), String> {
    let mut last_err: Option<std::io::Error> = None;
    for _ in 0..16 {
        let tmp = temp_path_for(path);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => return Ok((tmp, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
            }
            Err(err) => {
                return Err(format!(
                    "failed to write xlsx workbook {}: {err}",
                    tmp.display()
                ));
            }
        }
    }
    Err(format!(
        "failed to write xlsx workbook {}: {}",
        path.display(),
        last_err.expect("at least one attempt ran")
    ))
}

fn temp_path_for(path: &Path) -> PathBuf {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let file_name = path.file_name().map_or_else(
        || "workbook.xlsx".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    dir.join(format!(
        ".{file_name}.folder-tmp-{}-{unique}-{counter}",
        std::process::id()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before epoch")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("folder-xlsx-{tag}-{}-{unique}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    /// Build a 2-sheet workbook with umya:
    /// Sheet1: A1=1 (number), B1="hello", C1=TRUE (bool), A2=2.5,
    ///         A3 formula `=SUM(A1:A2)` with cached result 3.5.
    ///         B2 intentionally empty (inside the bounding box).
    /// Second: A1="other sheet".
    fn build_sample(path: &Path) {
        let mut book = umya_spreadsheet::new_file();
        {
            let sheet = book.sheet_by_name_mut("Sheet1").unwrap();
            sheet.cell_mut("A1").set_value_number(1);
            sheet.cell_mut("B1").set_value("hello");
            sheet.cell_mut("C1").set_value_bool(true);
            sheet.cell_mut("A2").set_value_number(2.5);
            let formula_cell = sheet.cell_mut("A3");
            formula_cell.set_formula("SUM(A1:A2)");
            formula_cell.set_formula_result_number(3.5);
        }
        book.new_sheet("Second").unwrap();
        book.sheet_by_name_mut("Second")
            .unwrap()
            .cell_mut("A1")
            .set_value("other sheet");
        umya_spreadsheet::writer::xlsx::write(&book, path).expect("write sample xlsx");
    }

    #[test]
    fn round_trip_load() {
        let dir = temp_dir("load");
        let path = dir.join("sample.xlsx");
        build_sample(&path);

        let doc = load_xlsx(&path).expect("load_xlsx");
        assert_eq!(doc.sheets.len(), 2);
        assert_eq!(doc.sheets[0].name, "Sheet1");
        assert_eq!(doc.sheets[1].name, "Second");

        let s1 = &doc.sheets[0];
        // bounding box A1:C3
        assert_eq!(s1.rows.len(), 3);
        assert!(s1.rows.iter().all(|r| r.len() == 3));
        assert_eq!(s1.rows[0][0].value, "1");
        assert_eq!(s1.rows[0][1].value, "hello");
        assert_eq!(s1.rows[0][2].value, "TRUE");
        assert_eq!(s1.rows[0][0].formula, None);
        assert_eq!(s1.rows[1][0].value, "2.5");
        // B2 empty position inside the box -> default cell
        assert_eq!(s1.rows[1][1], XlsxCell::default());
        // formula cell: value is cached result, formula with leading '='
        assert_eq!(s1.rows[2][0].value, "3.5");
        assert_eq!(s1.rows[2][0].formula.as_deref(), Some("=SUM(A1:A2)"));

        let s2 = &doc.sheets[1];
        assert_eq!(s2.rows.len(), 1);
        assert_eq!(s2.rows[0][0].value, "other sheet");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn in_place_edit() {
        let dir = temp_dir("edit");
        let path = dir.join("sample.xlsx");
        build_sample(&path);

        let mut doc = load_xlsx(&path).expect("load_xlsx");
        doc.sheets[0].rows[0][1].value = "changed".to_string();
        doc.sheets[0].rows[2][0].formula = Some("=SUM(A1:B1)".to_string());
        save_xlsx(&path, &doc).expect("save_xlsx");

        let reloaded = load_xlsx(&path).expect("reload");
        let s1 = &reloaded.sheets[0];
        assert_eq!(s1.rows[0][1].value, "changed");
        assert_eq!(s1.rows[2][0].formula.as_deref(), Some("=SUM(A1:B1)"));
        // cached result of the formula cell is preserved (value untouched)
        assert_eq!(s1.rows[2][0].value, "3.5");
        // untouched cells intact
        assert_eq!(s1.rows[0][0].value, "1");
        assert_eq!(s1.rows[0][2].value, "TRUE");
        assert_eq!(s1.rows[1][0].value, "2.5");
        // other sheet intact
        assert_eq!(reloaded.sheets[1].rows[0][0].value, "other sheet");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sheet_add_and_remove() {
        let dir = temp_dir("sheets");
        let path = dir.join("sample.xlsx");
        build_sample(&path);

        let mut doc = load_xlsx(&path).expect("load_xlsx");
        doc.sheets.push(XlsxSheet {
            name: "Added".to_string(),
            rows: vec![vec![XlsxCell {
                value: "new".to_string(),
                formula: None,
            }]],
        });
        doc.sheets.retain(|s| s.name != "Second");
        save_xlsx(&path, &doc).expect("save_xlsx");

        let reloaded = load_xlsx(&path).expect("reload");
        let names: Vec<&str> = reloaded.sheets.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["Sheet1", "Added"]);
        assert_eq!(reloaded.sheets[1].rows[0][0].value, "new");
        // surviving sheet untouched
        assert_eq!(reloaded.sheets[0].rows[0][1].value, "hello");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_sheet_names_rejected_and_file_unchanged() {
        let dir = temp_dir("badnames");
        let path = dir.join("sample.xlsx");
        build_sample(&path);
        let original_bytes = fs::read(&path).expect("read sample bytes");

        // Each case renames the second sheet to an invalid name; save must
        // Err before touching disk and leave the file byte-identical.
        let bad_names: Vec<String> = vec![
            String::new(),            // empty
            "   ".to_string(),        // all-whitespace
            format!(" {}", "Second"), // leading space (name != trim)
            "a".repeat(32),           // 32 chars > Excel's 31-char limit
            "Bad/Name".to_string(),   // illegal '/'
            "Bad:Name".to_string(),   // illegal ':'
            "Bad[Name".to_string(),   // illegal '['
        ];
        for bad in &bad_names {
            let mut doc = load_xlsx(&path).expect("load_xlsx");
            doc.sheets[1].name.clone_from(bad);
            assert!(
                save_xlsx(&path, &doc).is_err(),
                "sheet name {bad:?} must be rejected"
            );
            assert_eq!(
                fs::read(&path).expect("re-read sample bytes"),
                original_bytes,
                "file must be unchanged after rejecting sheet name {bad:?}"
            );
        }

        // Case-variant duplicate of an existing sheet name.
        let mut doc = load_xlsx(&path).expect("load_xlsx");
        doc.sheets[1].name = doc.sheets[0].name.to_uppercase();
        assert!(save_xlsx(&path, &doc).is_err());
        assert_eq!(
            fs::read(&path).expect("re-read sample bytes"),
            original_bytes
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn noop_save_leaves_file_bytes_unchanged() {
        let dir = temp_dir("noop");
        let path = dir.join("sample.xlsx");
        build_sample(&path);
        let before = fs::read(&path).expect("read sample bytes");

        let doc = load_xlsx(&path).expect("load_xlsx");
        save_xlsx(&path, &doc).expect("save unchanged doc");

        assert_eq!(fs::read(&path).expect("re-read sample bytes"), before);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_preserves_original_file_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("perms");
        let path = dir.join("sample.xlsx");
        build_sample(&path);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).expect("chmod 640");
        let mut doc = load_xlsx(&path).expect("load_xlsx");
        doc.sheets[0].rows[0][1].value = "changed".to_string();
        save_xlsx(&path, &doc).expect("save_xlsx");
        let reloaded = load_xlsx(&path).expect("reload");
        assert_eq!(reloaded.sheets[0].rows[0][1].value, "changed");
        let mode = fs::metadata(&path).expect("metadata").permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_workbook_does_not_panic() {
        let dir = temp_dir("truncated");
        let path = dir.join("sample.xlsx");
        build_sample(&path);
        let bytes = fs::read(&path).expect("read sample bytes");
        let truncated = dir.join("truncated.xlsx");
        fs::write(&truncated, &bytes[..bytes.len() / 2]).expect("write truncated xlsx");

        // Must return (Ok or Err), never panic. If it happened to load,
        // a save attempt must likewise not panic.
        if let Ok(doc) = load_xlsx(&truncated) {
            let _ = save_xlsx(&truncated, &doc);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn errors_do_not_panic() {
        let dir = temp_dir("errors");
        let garbage = dir.join("garbage.xlsx");
        fs::write(&garbage, b"this is not a zip file at all").expect("write garbage");
        assert!(load_xlsx(&garbage).is_err());

        let missing_dir_path = dir.join("no-such-dir").join("x.xlsx");
        assert!(load_xlsx(&missing_dir_path).is_err());

        // save to a path in a missing directory -> Err
        let path = dir.join("sample.xlsx");
        build_sample(&path);
        let doc = load_xlsx(&path).expect("load_xlsx");
        assert!(save_xlsx(&missing_dir_path, &doc).is_err());
        // and the original file is untouched by that failed save
        assert!(load_xlsx(&path).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }
}
