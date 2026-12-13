//! XLSX (Excel) in-place sheet/cell reader/editor core.
//!
//! `load_xlsx` reads a workbook into a plain model (`XlsxDocument`):
//! sheets in workbook order (hidden sheets included), each sheet's `rows`
//! covering the bounding box of its non-empty cells (empty positions inside
//! the box are default cells; a completely empty sheet has `rows = vec![]`).
//!
//! `save_xlsx` is an *in-place diff application*: it reloads the workbook
//! from disk as the baseline, then applies only cells whose edited
//! value/formula or style fields differ from the baseline, and writes the
//! workbook back via a temp file + rename. Untouched cells are never
//! rewritten by us, so their styles, formulas and cached results survive as
//! much as the underlying library (umya-spreadsheet 3.1) preserves them
//! through a read/write cycle.
//!
//! Cell styles (umya 3.1.1 `Style`/`Font`/`Fill`/`Alignment`/
//! `NumberingFormat`): `bold`/`italic` come from `Font::bold/italic`;
//! `underline` from `Font::font_underline().val()` (not `Font::underline()`:
//! the latter reports `"single"` for an unset underline because
//! `EnumValue`'s default is `Single`, while `Underline::val()` returns
//! `None` when unset). `font_name`/`font_size_pt` are the library-reported
//! values when a font is present (`Some("Calibri")`/`Some(11.0)` for a
//! cell whose style was created from the library default font); a missing
//! font, an empty name, or a zero size maps to `None`. `fill_color` is set
//! only for a solid pattern fill with a resolvable foreground colour
//! (ARGB via the workbook theme, alpha dropped, `"#RRGGBB"` uppercase);
//! gradient and non-solid pattern fills map to `None`. `alignment` maps
//! the library horizontal alignment, with `fill`/`justify`/
//! `centerContinuous`/`distributed` collapsing to `General`; `wrap_text`
//! is the alignment wrap flag. `number_format` is the library's format
//! code (`NumberingFormat::format_code`, built-in codes included, e.g.
//! `"General"` for id 0 when the library reports one); no code is ever
//! invented. Style aspects the model does not carry (font colour/strike,
//! borders, vertical alignment, rotation, indent, protection) are not
//! touched on load and are preserved on save for cells we edit.
//!
//! Limitations: the bounding box is still defined by non-empty cells, so a
//! completely empty cell carrying only a style is not represented in the
//! model (it survives untouched on disk as long as the save is a no-op for
//! it). When a *style-edited* cell has `font_name`/`font_size_pt` = `None`,
//! save resets them to the library default font (`Calibri`, 11pt), so a
//! reload reports `Some(..)` for those fields; likewise clearing
//! `number_format` reloads as `Some("General")` because umya's reader
//! treats an unset `applyNumberFormat` as applying format id 0.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use umya_spreadsheet::{
    HorizontalAlignmentValues, PatternValues, Style, UnderlineValues, Workbook, Worksheet,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Maximum XLSX file size accepted on load (256 MiB), checked via
/// metadata before umya parses anything, so a huge or sparse file is
/// rejected without loading the whole workbook into memory. Generous
/// enough for real workbooks while bounding the parse. Note this caps
/// the on-disk file size only: a small-but-dense zip whose inflated
/// sheets are huge can still expand well past this under umya.
pub(crate) const MAX_XLSX_BYTES: u64 = 256 * 1024 * 1024;

/// Reject `path` when its metadata length exceeds `max` bytes. A
/// metadata failure falls through (`Ok`) so the existing read produces
/// the proper cannot-read error instead of a misleading size error for
/// a file that vanished between dialog and load.
fn check_file_size(path: &Path, max: u64, kind: &str) -> Result<(), String> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.len() > max => Err(format!(
            "{}: file too large for {kind} editor ({} bytes > {max} byte limit)",
            path.display(),
            metadata.len()
        )),
        _ => Ok(()),
    }
}

/// Horizontal alignment of a cell's text (see module docs for how the
/// library's other horizontal values collapse to `General`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum XlsxAlign {
    #[default]
    General,
    Left,
    Center,
    Right,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct XlsxCell {
    pub value: String,
    pub formula: Option<String>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub font_name: Option<String>,
    pub font_size_pt: Option<f32>,
    /// Solid fill colour as `"#RRGGBB"` (uppercase, no alpha).
    pub fill_color: Option<String>,
    pub alignment: XlsxAlign,
    pub wrap_text: bool,
    /// Number-format code, e.g. `"0.00"`, `"0%"`, `"yyyy-mm-dd"`.
    pub number_format: Option<String>,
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
/// else `None`; `value` is then the formula's cached result. Style fields
/// are derived per cell from the umya style (see module docs for the exact
/// mapping and its limits).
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

/// A1-style reference for a 0-based `(row, col)` cell, e.g. `(0, 0)` →
/// `"A1"`, `(0, 27)` → `"AB1"`.
fn cell_ref(row: usize, col: usize) -> String {
    let mut n = col + 1;
    let mut letters = String::new();
    while n > 0 {
        let rem = (n - 1) % 26;
        letters.push((b'A' + rem as u8) as char);
        n = (n - 1) / 26;
    }
    let letters: String = letters.chars().rev().collect();
    format!("{letters}{}", row + 1)
}

/// Whether an edited cell's literal `value` parses as a non-finite
/// f64 (`inf`/`infinity`/`nan`, case-insensitive per Rust's parser,
/// trimmed first). Such literals must never reach the file: umya's
/// `set_value` would type-guess them as numbers and write a
/// non-finite numeric cell. Formula cells are exempt — their
/// `value` is a cached result, not a typed literal — as are values
/// starting with `=` (formula strings, not values).
fn cell_value_is_non_finite(cell: &XlsxCell) -> bool {
    if cell.formula.is_some() {
        return false;
    }
    let trimmed = cell.value.trim();
    if trimmed.starts_with('=') {
        return false;
    }
    matches!(trimmed.parse::<f64>(), Ok(value) if !value.is_finite())
}

/// Save `doc` back to `path` *in place*.
///
/// The workbook is reloaded from `path` as the baseline; only cells whose
/// edited value/formula or style fields differ from the baseline are
/// written into the workbook object, so untouched sheets, cells, formulas
/// and styles survive as much as the library's read/write cycle preserves
/// them. When a cell's style fields differ, the model's style is applied
/// wholesale to that cell (font bold/italic/underline/name/size, solid
/// fill or none, horizontal alignment + wrap, number-format code or none;
/// `font_name`/`font_size_pt` = `None` resets to the library default font)
/// while unmodelled style aspects are left in place; a value/formula-only
/// edit does not touch the cell's style. Cells cleared
/// in the model (empty value, no formula) are cleared on disk. Writing a
/// literal follows umya's `set_value` type guessing: `""` clears the cell,
/// an `f64`-parseable string becomes a number, `TRUE`/`FALSE` become a
/// boolean, an Excel error literal becomes an error cell, anything else
/// becomes a string; setting a literal also removes any formula. The
/// `formula` field is authoritative: when it is `Some`, the formula is set
/// (leading `=` stripped, as the library expects) and a changed `value`
/// becomes its cached result.
///
/// Sheets are matched by name, with one exception: a genuine rename is
/// applied in place (via umya's `Workbook::set_sheet_name`, which retitles
/// the existing `Worksheet` object), so the renamed sheet keeps its
/// position, styles, charts and everything else the library preserves.
/// Rename detection is positional: with baseline (on-disk) names `B[]` and
/// edited names `E[]`, position `i` is a rename `B[i] → E[i]` when the
/// names differ, `B[i]` no longer exists in `E` and `E[i]` is not on disk.
/// Renames are applied before the cell diffs, against a baseline model
/// whose sheet names have been renamed to match, so diffs then match
/// sheets by their new names. Any removed/added names that do not pair up
/// positionally (including when the counts differ) fall back to the
/// previous behaviour: removed sheets are deleted, added sheets are
/// created (appended at the end, in `doc` order, with umya defaults).
/// Note a delete + add at the same position is indistinguishable from a
/// rename by this rule; that is acceptable — indeed preferable — because
/// the sheet's contents and unmodelled aspects then move with it instead
/// of being dropped. Existing sheets are never reordered. Renaming
/// retitles the worksheet object in place, preserving its styles, charts
/// and position as far as the library carries them, but workbook-level
/// defined names and formula references to the old sheet name are not
/// rewritten by the library's retitle — a renamed sheet referenced by
/// other sheets' formulas can break those references. An empty `doc`, an invalid or
/// case-insensitively duplicate sheet name (see `validate_sheet_name`), a
/// non-formula cell value that parses as a non-finite f64 (see
/// `cell_value_is_non_finite`), or a missing/corrupt `path` file is an `Err`
/// before anything is written — validation happens before any file access.
///
/// If nothing differs from the on-disk baseline (no sheets added, removed
/// or renamed and no cell changed), the save is a no-op: it returns `Ok(())` without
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
    // Fill colours must be "#RRGGBB" (the library's colour parser would
    // otherwise panic inside the mutation phase on a malformed value),
    // and a non-formula cell value must not parse as a non-finite f64.
    for sheet in &doc.sheets {
        for (row_idx, row) in sheet.rows.iter().enumerate() {
            for (col_idx, cell) in row.iter().enumerate() {
                if cell_value_is_non_finite(cell) {
                    return Err(format!(
                        "failed to save xlsx workbook {}: non-finite numeric value {:?} in sheet {:?} cell {}",
                        path.display(),
                        cell.value,
                        sheet.name,
                        cell_ref(row_idx, col_idx)
                    ));
                }
                if let Some(color) = &cell.fill_color {
                    let valid = color.len() == 7
                        && color.starts_with('#')
                        && color[1..].chars().all(|c| c.is_ascii_hexdigit());
                    if !valid {
                        return Err(format!(
                            "failed to save xlsx workbook {}: invalid fill_color {color:?}: expected \"#RRGGBB\"",
                            path.display()
                        ));
                    }
                }
            }
        }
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

    // Positional rename detection: position i renames B[i] -> E[i] when
    // the names differ, B[i] was removed (not in the edited doc) and E[i]
    // was added (not on disk). The pairing is deterministic by index; a
    // delete + add at the same position is indistinguishable from a rename
    // (and renaming in place is the better outcome there too). Renames
    // target names absent from the baseline, so sequential
    // `set_sheet_name` calls can never collide with a not-yet-renamed
    // sheet. Unpaired removed/added names fall back to remove + add.
    let baseline_names: HashSet<&str> = baseline.sheets.iter().map(|s| s.name.as_str()).collect();
    let mut renames: Vec<(usize, String)> = Vec::new(); // (baseline index, new name)
    let mut renamed_old: HashSet<&str> = HashSet::new();
    for i in 0..baseline.sheets.len().min(doc.sheets.len()) {
        let old = baseline.sheets[i].name.as_str();
        let new = doc.sheets[i].name.as_str();
        if old != new && !doc_names.contains(old) && !baseline_names.contains(new) {
            renames.push((i, new.to_string()));
            renamed_old.insert(old);
        }
    }
    // Sheets on disk but missing from the document (and not renamed away
    // positionally) are removed.
    let to_remove: Vec<String> = baseline
        .sheets
        .iter()
        .filter(|s| !doc_names.contains(s.name.as_str()) && !renamed_old.contains(s.name.as_str()))
        .map(|s| s.name.clone())
        .collect();

    // Baseline model for the cell diffs, with renamed sheets carrying
    // their new names so diffs match by the new name and the style/value
    // comparisons align with the renamed worksheet objects. The baseline
    // is moved (not cloned) and retitled in place; with no renames this
    // loop is empty and the baseline is used as-is.
    let mut effective_baseline = baseline;
    for (i, new) in &renames {
        effective_baseline.sheets[*i].name.clone_from(new);
    }

    // Mutation phase: removes, sheet creations and cell diffs. Wrapped so
    // a library panic becomes a contextual Err; nothing has been written
    // yet at this point, so the original file remains untouched.
    let display = path.display().to_string();
    let mutation = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ctx =
            |e: umya_spreadsheet::XlsxError| format!("failed to save xlsx workbook {display}: {e}");
        let mut changed = !to_remove.is_empty() || !renames.is_empty();
        // Renames first, while sheet indices still match the baseline
        // order: `set_sheet_name` retitles the existing worksheet object
        // in place, preserving its styles/charts/position.
        for (index, new_name) in &renames {
            book.set_sheet_name(*index, new_name.clone()).map_err(ctx)?;
        }
        for name in &to_remove {
            book.remove_sheet_by_name(name).map_err(ctx)?;
        }
        // Apply cell diffs to common sheets; create sheets missing on disk.
        for edited in &doc.sheets {
            match effective_baseline
                .sheets
                .iter()
                .find(|s| s.name == edited.name)
            {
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
    // Choke point for both `load_xlsx` and the `save_xlsx` baseline
    // reload: capping here bounds every whole-workbook parse. The
    // save-baseline re-read is the same file the user loaded (under
    // this cap), so no reachable edited document is affected; saving
    // itself has no separate size gate.
    check_file_size(path, MAX_XLSX_BYTES, "XLSX")?;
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
            let mut model = XlsxCell {
                value,
                formula,
                ..Default::default()
            };
            apply_style_to_model(cell.style(), book.theme(), &mut model);
            cells.insert((row, col), model);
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

/// Derive the model's style fields from a library cell style. See the
/// module docs for the exact mapping (including the underline quirk).
fn apply_style_to_model(
    style: &Style,
    theme: &umya_spreadsheet::drawing::Theme,
    model: &mut XlsxCell,
) {
    if let Some(font) = style.font() {
        model.bold = font.bold();
        model.italic = font.italic();
        // `Font::underline()` reports "single" when unset (EnumValue
        // default); `Underline::val()` returns the `None` variant then.
        model.underline = *font.font_underline().val() != UnderlineValues::None;
        if !font.name().is_empty() {
            model.font_name = Some(font.name().to_string());
        }
        let size = font.size();
        if size > 0.0 && size.is_finite() {
            model.font_size_pt = Some(size as f32);
        }
    }
    model.fill_color = solid_fill_color(style, theme);
    if let Some(alignment) = style.alignment() {
        model.alignment = match alignment.horizontal() {
            HorizontalAlignmentValues::Left => XlsxAlign::Left,
            HorizontalAlignmentValues::Center => XlsxAlign::Center,
            HorizontalAlignmentValues::Right => XlsxAlign::Right,
            _ => XlsxAlign::General,
        };
        model.wrap_text = alignment.wrap_text();
    }
    if let Some(format) = style.number_format() {
        let code = format.format_code();
        if !code.is_empty() {
            model.number_format = Some(code.to_string());
        }
    }
}

/// The solid-fill foreground colour as `"#RRGGBB"` (alpha dropped), or
/// `None` for a gradient/non-solid pattern fill, a missing foreground
/// colour, or an all-zero (unset/transparent) colour.
fn solid_fill_color(style: &Style, theme: &umya_spreadsheet::drawing::Theme) -> Option<String> {
    let fill = style.fill()?;
    let pattern = fill.pattern_fill()?;
    if *pattern.pattern_type() != PatternValues::Solid {
        return None;
    }
    let foreground = pattern.foreground_color()?;
    // Resolves indexed and theme (+tint) colours against the workbook
    // theme; the result is AARRGGBB (or RRGGBB for a raw theme entry).
    let hex = foreground.argb_with_theme(theme).into_owned();
    fill_color_from_hex(hex.trim().trim_start_matches('#'))
}

/// Normalise an AARRGGBB/RRGGBB hex colour to `"#RRGGBB"` (alpha
/// dropped), or `None` when invalid. Non-ASCII input is rejected
/// before slicing: a multibyte string of byte-length 6/8 would
/// otherwise panic on a non-char-boundary at `hex[2..]`.
fn fill_color_from_hex(hex: &str) -> Option<String> {
    if !hex.is_ascii() {
        return None;
    }
    match hex.len() {
        8 if hex != "00000000" => Some(format!("#{}", hex[2..].to_ascii_uppercase())),
        6 if hex != "000000" => Some(format!("#{}", hex.to_ascii_uppercase())),
        _ => None,
    }
}

/// Whether any style field of `edited` differs from `baseline`.
fn style_differs(edited: &XlsxCell, baseline: &XlsxCell) -> bool {
    edited.bold != baseline.bold
        || edited.italic != baseline.italic
        || edited.underline != baseline.underline
        || edited.font_name != baseline.font_name
        || edited.font_size_pt != baseline.font_size_pt
        || edited.fill_color != baseline.fill_color
        || edited.alignment != baseline.alignment
        || edited.wrap_text != baseline.wrap_text
        || edited.number_format != baseline.number_format
}

/// Apply the model's style wholesale to a library style (edited cells
/// only). `font_name`/`font_size_pt` = `None` (or empty/non-positive)
/// resets to the library default font, taken from
/// `Style::default_value()`; `fill_color`/`number_format` = `None` clears
/// the fill / number format. Unmodelled aspects already on the style
/// (borders, protection, font colour, vertical alignment, ...) are kept.
fn apply_model_style(style: &mut Style, cell: &XlsxCell) {
    let default_font = Style::default_value();
    let (default_name, default_size) = default_font.font().map_or_else(
        || (String::new(), 11.0),
        |f| (f.name().to_string(), f.size()),
    );
    let font = style.font_mut();
    font.set_bold(cell.bold);
    font.set_italic(cell.italic);
    font.font_underline_mut().set_val(if cell.underline {
        UnderlineValues::Single
    } else {
        UnderlineValues::None
    });
    let name = cell
        .font_name
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or(&default_name);
    font.font_name_mut().set_val(name);
    let size = cell
        .font_size_pt
        .filter(|size| size.is_finite() && *size > 0.0)
        .map_or(default_size, f64::from);
    font.font_size_mut().set_val(size);

    match &cell.fill_color {
        // Validated as "#RRGGBB" before any file access in `save_xlsx`.
        Some(color) => {
            style.set_background_color_solid(format!("FF{}", &color[1..]));
        }
        None => {
            style.remove_fill();
        }
    }

    let horizontal = match cell.alignment {
        XlsxAlign::General => HorizontalAlignmentValues::General,
        XlsxAlign::Left => HorizontalAlignmentValues::Left,
        XlsxAlign::Center => HorizontalAlignmentValues::Center,
        XlsxAlign::Right => HorizontalAlignmentValues::Right,
    };
    style.alignment_mut().set_horizontal(horizontal);
    style.alignment_mut().set_wrap_text(cell.wrap_text);

    match &cell.number_format {
        Some(code) => {
            style.number_format_mut().set_format_code(code.clone());
        }
        None => {
            style.remove_number_format();
        }
    }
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
            if edited_cell.value != baseline_cell.value
                || edited_cell.formula != baseline_cell.formula
            {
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
            if style_differs(&edited_cell, &baseline_cell) {
                apply_model_style(cell.style_mut(), &edited_cell);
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
        file.sync_all()
            .map_err(|e| format!("failed to write xlsx workbook {}: {e}", tmp.display()))?;
        // Copy the original file's permissions onto the temp before rename
        // (mirrors `save_docx`: unreadable metadata is an Err).
        let permissions = std::fs::metadata(path)
            .map(|m| m.permissions())
            .map_err(|e| format!("failed to save xlsx workbook {}: {e}", path.display()))?;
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
    fn load_oversized_sparse_file_rejected_by_size() {
        let dir = temp_dir("toobigbytes");
        let path = dir.join("big.xlsx");
        let file = fs::File::create(&path).expect("create sparse xlsx");
        file.set_len(MAX_XLSX_BYTES + 1).expect("set sparse len");
        drop(file);
        let err = load_xlsx(&path).expect_err("oversized xlsx must fail");
        assert!(err.contains("too large"), "unexpected error: {err}");
        assert!(
            err.contains(&MAX_XLSX_BYTES.to_string()),
            "error should name the byte limit: {err}"
        );
        // A missing file still gets the cannot-read error, not a size one.
        let missing = load_xlsx(&dir.join("nope.xlsx")).expect_err("missing xlsx must fail");
        assert!(
            !missing.contains("too large"),
            "unexpected error: {missing}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fill_color_from_hex_rejects_multibyte() {
        // Byte-length 8 with a multibyte char: slicing at [2..] would
        // panic on a non-char-boundary without the ASCII guard.
        assert_eq!(fill_color_from_hex("Fé12345"), None);
        assert_eq!(fill_color_from_hex("FFé1234"), None);
        assert_eq!(fill_color_from_hex("FFFF0000").as_deref(), Some("#FF0000"));
        assert_eq!(fill_color_from_hex("ff0000").as_deref(), Some("#FF0000"));
        assert_eq!(fill_color_from_hex("00000000"), None);
        assert_eq!(fill_color_from_hex("12345"), None);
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
                ..Default::default()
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
    fn non_finite_literal_detection_and_formula_exemption() {
        let cell = |value: &str, formula: Option<&str>| XlsxCell {
            value: value.to_string(),
            formula: formula.map(str::to_string),
            ..Default::default()
        };
        for bad in ["inf", "Infinity", "-INFINITY", "NaN", "+inf", " inf "] {
            assert!(cell_value_is_non_finite(&cell(bad, None)), "{bad:?}");
        }
        for ok in ["", "1.5", "-4", "1e3", "hello", "TRUE"] {
            assert!(!cell_value_is_non_finite(&cell(ok, None)), "{ok:?}");
        }
        // Formula cells are exempt: `value` is a cached result there.
        assert!(!cell_value_is_non_finite(&cell("inf", Some("=SUM(A1:A2)"))));
        // Formula strings starting '=' are exempt too.
        assert!(!cell_value_is_non_finite(&cell("=inf", None)));
        assert_eq!(cell_ref(0, 0), "A1");
        assert_eq!(cell_ref(0, 1), "B1");
        assert_eq!(cell_ref(2, 27), "AB3");
    }

    #[test]
    fn save_rejects_non_finite_cell_value_and_leaves_file_unchanged() {
        let dir = temp_dir("nonfinite");
        let path = dir.join("sample.xlsx");
        build_sample(&path);
        let original_bytes = fs::read(&path).expect("read sample bytes");

        for bad in ["inf", "NaN", "-Infinity"] {
            let mut doc = load_xlsx(&path).expect("load_xlsx");
            doc.sheets[0].rows[0][1].value = bad.to_string();
            let err = save_xlsx(&path, &doc).expect_err("non-finite value must be rejected");
            assert!(err.contains("Sheet1"), "{err}");
            assert!(err.contains("B1"), "{err}");
            assert_eq!(
                fs::read(&path).expect("re-read sample bytes"),
                original_bytes,
                "file must be unchanged after rejecting {bad:?}"
            );
        }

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

    /// Build a workbook with a fully styled numeric cell:
    /// Sheet1!A1 = 2.5, Arial 14pt bold+italic+underline, solid yellow fill,
    /// centered + wrap, number format `0.00`. Sheet1!B1 = "plain" (unstyled).
    /// Second!A1 = "other" with bold only (default font otherwise).
    fn build_styled_sample(path: &Path) {
        let mut book = umya_spreadsheet::new_file();
        {
            let sheet = book.sheet_by_name_mut("Sheet1").unwrap();
            sheet.cell_mut("A1").set_value_number(2.5);
            let style = sheet.style_mut("A1");
            style
                .font_mut()
                .set_bold(true)
                .set_italic(true)
                .set_underline("single")
                .set_name("Arial")
                .set_size(14.0);
            style.set_background_color("#FFFF00");
            style
                .alignment_mut()
                .set_horizontal(umya_spreadsheet::HorizontalAlignmentValues::Center);
            style.alignment_mut().set_wrap_text(true);
            style
                .number_format_mut()
                .set_format_code(umya_spreadsheet::NumberingFormat::FORMAT_NUMBER_00);
            sheet.cell_mut("B1").set_value("plain");
        }
        book.new_sheet("Second").unwrap();
        {
            let sheet = book.sheet_by_name_mut("Second").unwrap();
            sheet.cell_mut("A1").set_value("other");
            sheet.style_mut("A1").font_mut().set_bold(true);
        }
        umya_spreadsheet::writer::xlsx::write(&book, path).expect("write styled sample xlsx");
    }

    #[test]
    fn style_round_trip_load() {
        let dir = temp_dir("styleload");
        let path = dir.join("styled.xlsx");
        build_styled_sample(&path);

        let doc = load_xlsx(&path).expect("load_xlsx");
        let a1 = &doc.sheets[0].rows[0][0];
        assert_eq!(a1.value, "2.5");
        assert!(a1.bold);
        assert!(a1.italic);
        assert!(a1.underline);
        assert_eq!(a1.font_name.as_deref(), Some("Arial"));
        assert_eq!(a1.font_size_pt, Some(14.0));
        assert_eq!(a1.fill_color.as_deref(), Some("#FFFF00"));
        assert_eq!(a1.alignment, XlsxAlign::Center);
        assert!(a1.wrap_text);
        assert_eq!(a1.number_format.as_deref(), Some("0.00"));

        // Unstyled cell: style fields are the model defaults.
        let b1 = &doc.sheets[0].rows[0][1];
        assert_eq!(b1.value, "plain");
        assert!(!b1.bold && !b1.italic && !b1.underline);
        assert_eq!(b1.font_name, None);
        assert_eq!(b1.font_size_pt, None);
        assert_eq!(b1.fill_color, None);
        assert_eq!(b1.alignment, XlsxAlign::General);
        assert!(!b1.wrap_text);
        assert_eq!(b1.number_format, None);

        // Bold-only cell: library default font name/size are reported.
        let other = &doc.sheets[1].rows[0][0];
        assert!(other.bold);
        assert_eq!(other.font_name.as_deref(), Some("Calibri"));
        assert_eq!(other.font_size_pt, Some(11.0));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_sheet_in_place_preserves_styles_and_position() {
        let dir = temp_dir("rename");
        let path = dir.join("styled.xlsx");
        build_styled_sample(&path);

        let mut doc = load_xlsx(&path).expect("load_xlsx");
        doc.sheets[0].name = "Data".to_string();
        // Edit a different (unstyled) cell on the renamed sheet.
        doc.sheets[0].rows[0][1].value = "edited".to_string();
        save_xlsx(&path, &doc).expect("save_xlsx");

        let reloaded = load_xlsx(&path).expect("reload");
        let names: Vec<&str> = reloaded.sheets.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["Data", "Second"]);
        let a1 = &reloaded.sheets[0].rows[0][0];
        assert!(a1.bold);
        assert_eq!(a1.fill_color.as_deref(), Some("#FFFF00"));
        assert_eq!(a1.value, "2.5");
        assert_eq!(reloaded.sheets[0].rows[0][1].value, "edited");
        assert_eq!(reloaded.sheets[1].rows[0][0].value, "other");
        assert!(reloaded.sheets[1].rows[0][0].bold);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_only_counts_as_changed() {
        let dir = temp_dir("renameonly");
        let path = dir.join("styled.xlsx");
        build_styled_sample(&path);
        let before = fs::read(&path).expect("read styled bytes");

        let mut doc = load_xlsx(&path).expect("load_xlsx");
        doc.sheets[0].name = "Data".to_string();
        save_xlsx(&path, &doc).expect("save_xlsx");

        assert_ne!(
            fs::read(&path).expect("re-read styled bytes"),
            before,
            "rename alone must rewrite the file"
        );
        let reloaded = load_xlsx(&path).expect("reload");
        let names: Vec<&str> = reloaded.sheets.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["Data", "Second"]);
        let a1 = &reloaded.sheets[0].rows[0][0];
        assert!(a1.bold);
        assert_eq!(a1.fill_color.as_deref(), Some("#FFFF00"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_middle_add_at_end_no_positional_pairing() {
        // Baseline [Sheet1, Sheet2, Third]; edited removes the middle
        // Sheet2 and appends NewSheet at the end. No index pairs a removed
        // name with an added name (index 1: Third is not added; index 2:
        // Third is not removed), so current remove+add semantics apply.
        let dir = temp_dir("deladd");
        let path = dir.join("three.xlsx");
        {
            let mut book = umya_spreadsheet::new_file();
            book.sheet_by_name_mut("Sheet1")
                .unwrap()
                .cell_mut("A1")
                .set_value("one");
            book.new_sheet("Sheet2").unwrap();
            book.sheet_by_name_mut("Sheet2")
                .unwrap()
                .cell_mut("A1")
                .set_value("two");
            book.new_sheet("Third").unwrap();
            book.sheet_by_name_mut("Third")
                .unwrap()
                .cell_mut("A1")
                .set_value("three");
            umya_spreadsheet::writer::xlsx::write(&book, &path).expect("write three-sheet xlsx");
        }

        let mut doc = load_xlsx(&path).expect("load_xlsx");
        doc.sheets.retain(|s| s.name != "Sheet2");
        doc.sheets.push(XlsxSheet {
            name: "NewSheet".to_string(),
            rows: vec![vec![XlsxCell {
                value: "new".to_string(),
                ..Default::default()
            }]],
        });
        save_xlsx(&path, &doc).expect("save_xlsx");

        let reloaded = load_xlsx(&path).expect("reload");
        let names: Vec<&str> = reloaded.sheets.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["Sheet1", "Third", "NewSheet"]);
        assert_eq!(reloaded.sheets[2].rows[0][0].value, "new");
        assert_eq!(reloaded.sheets[1].rows[0][0].value, "three");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multiple_simultaneous_positional_renames() {
        // B = [Sheet1, Second] -> E = [X, Y]: both positions pair as
        // renames; cell edits on each renamed sheet land correctly.
        let dir = temp_dir("multirename");
        let path = dir.join("styled.xlsx");
        build_styled_sample(&path);

        let mut doc = load_xlsx(&path).expect("load_xlsx");
        doc.sheets[0].name = "X".to_string();
        doc.sheets[0].rows[0][1].value = "edited-x".to_string();
        doc.sheets[1].name = "Y".to_string();
        doc.sheets[1].rows[0][0].value = "edited-y".to_string();
        save_xlsx(&path, &doc).expect("save_xlsx");

        let reloaded = load_xlsx(&path).expect("reload");
        let names: Vec<&str> = reloaded.sheets.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["X", "Y"]);
        // Renamed first sheet keeps its position and styles.
        let a1 = &reloaded.sheets[0].rows[0][0];
        assert!(a1.bold);
        assert_eq!(a1.fill_color.as_deref(), Some("#FFFF00"));
        assert_eq!(reloaded.sheets[0].rows[0][1].value, "edited-x");
        // Renamed second sheet: edit present, bold style preserved.
        assert_eq!(reloaded.sheets[1].rows[0][0].value, "edited-y");
        assert!(reloaded.sheets[1].rows[0][0].bold);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_plus_genuine_add_appends_new_sheet() {
        // B = [A] -> E = [X, BrandNew]: X is an in-place rename of A
        // (styled cell preserved, position kept); BrandNew is a genuine
        // addition appended at the end.
        let dir = temp_dir("renameadd");
        let path = dir.join("one.xlsx");
        {
            let mut book = umya_spreadsheet::new_file();
            let sheet = book.sheet_by_name_mut("Sheet1").unwrap();
            sheet.cell_mut("A1").set_value("orig");
            let style = sheet.style_mut("A1");
            style.font_mut().set_bold(true);
            style.set_background_color("#FFFF00");
            umya_spreadsheet::writer::xlsx::write(&book, &path).expect("write one-sheet xlsx");
        }

        let mut doc = load_xlsx(&path).expect("load_xlsx");
        assert_eq!(doc.sheets.len(), 1);
        doc.sheets[0].name = "Data".to_string();
        doc.sheets.push(XlsxSheet {
            name: "BrandNew".to_string(),
            rows: vec![vec![XlsxCell {
                value: "brand".to_string(),
                ..Default::default()
            }]],
        });
        save_xlsx(&path, &doc).expect("save_xlsx");

        let reloaded = load_xlsx(&path).expect("reload");
        let names: Vec<&str> = reloaded.sheets.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["Data", "BrandNew"]);
        let a1 = &reloaded.sheets[0].rows[0][0];
        assert_eq!(a1.value, "orig");
        assert!(a1.bold);
        assert_eq!(a1.fill_color.as_deref(), Some("#FFFF00"));
        assert_eq!(reloaded.sheets[1].rows[0][0].value, "brand");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn name_swap_is_noop_and_edits_match_by_name() {
        // B = [Sheet1, Second] -> E = [Second, Sheet1]: a pure reorder.
        // Both names exist on both sides, so nothing is removed, added or
        // renamed; existing sheets are never reordered on disk.
        let dir = temp_dir("swap");
        let path = dir.join("sample.xlsx");
        build_sample(&path);
        let before = fs::read(&path).expect("read sample bytes");

        // No-edit swap save is a no-op: original bytes untouched.
        let mut doc = load_xlsx(&path).expect("load_xlsx");
        doc.sheets.reverse();
        save_xlsx(&path, &doc).expect("save_xlsx");
        assert_eq!(
            fs::read(&path).expect("re-read sample bytes"),
            before,
            "pure reorder with no cell edits must be a no-op save"
        );
        let reloaded = load_xlsx(&path).expect("reload");
        let names: Vec<&str> = reloaded.sheets.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["Sheet1", "Second"]);
        assert_eq!(reloaded.sheets[0].rows[0][1].value, "hello");
        assert_eq!(reloaded.sheets[1].rows[0][0].value, "other sheet");

        // After swapping the model order again, a cell edit addressed by
        // sheet name still lands on the correct sheet.
        let mut doc = load_xlsx(&path).expect("load_xlsx 2");
        doc.sheets.reverse();
        let sheet1 = doc
            .sheets
            .iter_mut()
            .find(|s| s.name == "Sheet1")
            .expect("Sheet1 present");
        sheet1.rows[0][1].value = "swapped-edit".to_string();
        save_xlsx(&path, &doc).expect("save_xlsx 2");

        let reloaded = load_xlsx(&path).expect("reload 2");
        let names: Vec<&str> = reloaded.sheets.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["Sheet1", "Second"]);
        assert_eq!(reloaded.sheets[0].rows[0][1].value, "swapped-edit");
        assert_eq!(reloaded.sheets[1].rows[0][0].value, "other sheet");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn style_only_edit() {
        let dir = temp_dir("styleedit");
        let path = dir.join("styled.xlsx");
        build_styled_sample(&path);

        // Style-identical save is still a no-op (bytes untouched).
        let before = fs::read(&path).expect("read styled bytes");
        let doc = load_xlsx(&path).expect("load_xlsx");
        save_xlsx(&path, &doc).expect("noop save");
        assert_eq!(fs::read(&path).expect("re-read styled bytes"), before);

        // Change only style fields on A1.
        let mut doc = load_xlsx(&path).expect("load_xlsx");
        let a1 = &mut doc.sheets[0].rows[0][0];
        a1.bold = false;
        a1.underline = false;
        a1.fill_color = Some("#00FF00".to_string());
        a1.alignment = XlsxAlign::Right;
        a1.wrap_text = false;
        a1.number_format = Some("0%".to_string());
        save_xlsx(&path, &doc).expect("save_xlsx");

        let reloaded = load_xlsx(&path).expect("reload");
        let a1 = &reloaded.sheets[0].rows[0][0];
        assert_eq!(a1.value, "2.5");
        assert!(!a1.bold);
        assert!(a1.italic);
        assert!(!a1.underline);
        assert_eq!(a1.font_name.as_deref(), Some("Arial"));
        assert_eq!(a1.font_size_pt, Some(14.0));
        assert_eq!(a1.fill_color.as_deref(), Some("#00FF00"));
        assert_eq!(a1.alignment, XlsxAlign::Right);
        assert!(!a1.wrap_text);
        assert_eq!(a1.number_format.as_deref(), Some("0%"));

        // Untouched cells/sheets keep their styles.
        let b1 = &reloaded.sheets[0].rows[0][1];
        assert_eq!(b1.value, "plain");
        assert_eq!(b1.font_name, None);
        assert_eq!(b1.number_format, None);
        let other = &reloaded.sheets[1].rows[0][0];
        assert!(other.bold);
        assert_eq!(other.font_name.as_deref(), Some("Calibri"));

        // Clearing the fill round-trips back to None.
        let mut doc = load_xlsx(&path).expect("load_xlsx 2");
        doc.sheets[0].rows[0][0].fill_color = None;
        save_xlsx(&path, &doc).expect("save_xlsx 2");
        let reloaded = load_xlsx(&path).expect("reload 2");
        let a1 = &reloaded.sheets[0].rows[0][0];
        assert_eq!(a1.fill_color, None);
        assert_eq!(a1.value, "2.5");
        assert!(a1.italic);
        assert_eq!(a1.number_format.as_deref(), Some("0%"));

        let _ = fs::remove_dir_all(&dir);
    }
}
