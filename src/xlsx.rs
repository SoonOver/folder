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
use std::time::{SystemTime, UNIX_EPOCH};

use umya_spreadsheet::{Workbook, Worksheet};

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
    Ok(workbook_to_document(&book))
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
/// Existing sheets are never reordered. An empty `doc`, duplicate sheet
/// names, or a missing/corrupt `path` file is an `Err` before anything is
/// written.
///
/// Output goes to a temp file in the same directory, renamed over the
/// original; any failure deletes the temp file and leaves the original
/// intact.
pub fn save_xlsx(path: &Path, doc: &XlsxDocument) -> Result<(), String> {
    if doc.sheets.is_empty() {
        return Err(format!(
            "failed to save xlsx workbook {}: document has no sheets",
            path.display()
        ));
    }
    let mut doc_names: HashSet<&str> = HashSet::new();
    for sheet in &doc.sheets {
        if !doc_names.insert(sheet.name.as_str()) {
            return Err(format!(
                "failed to save xlsx workbook {}: duplicate sheet name {:?}",
                path.display(),
                sheet.name
            ));
        }
    }

    let mut book = load_workbook(path)?;
    let baseline = workbook_to_document(&book);

    // Remove sheets that are on disk but missing from the document.
    let to_remove: Vec<String> = baseline
        .sheets
        .iter()
        .filter(|s| !doc_names.contains(s.name.as_str()))
        .map(|s| s.name.clone())
        .collect();
    for name in &to_remove {
        book.remove_sheet_by_name(name)
            .map_err(|e| format!("failed to save xlsx workbook {}: {e}", path.display()))?;
    }

    // Apply cell diffs to common sheets; create sheets missing on disk.
    for edited in &doc.sheets {
        match baseline.sheets.iter().find(|s| s.name == edited.name) {
            Some(base) => {
                let worksheet = book
                    .sheet_by_name_mut(&edited.name)
                    .map_err(|e| format!("failed to save xlsx workbook {}: {e}", path.display()))?;
                apply_sheet_diff(worksheet, edited, base);
            }
            None => {
                let worksheet = book
                    .new_sheet(edited.name.clone())
                    .map_err(|e| format!("failed to save xlsx workbook {}: {e}", path.display()))?;
                let empty = XlsxSheet {
                    name: edited.name.clone(),
                    rows: Vec::new(),
                };
                apply_sheet_diff(worksheet, edited, &empty);
            }
        }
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
fn apply_sheet_diff(worksheet: &mut Worksheet, edited: &XlsxSheet, baseline: &XlsxSheet) {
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
}

fn write_via_temp(path: &Path, book: &Workbook) -> Result<(), String> {
    let tmp = temp_path_for(path);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let file = std::fs::File::create(&tmp)
            .map_err(|e| format!("failed to write xlsx workbook {}: {e}", tmp.display()))?;
        umya_spreadsheet::writer::xlsx::write_writer(book, file)
            .map_err(|e| format!("failed to write xlsx workbook {}: {e}", path.display()))?;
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
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn temp_path_for(path: &Path) -> PathBuf {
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
        ".{file_name}.folder-tmp-{}-{unique}",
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
