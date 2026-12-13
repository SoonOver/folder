//! CSV/TSV delimited-text reader/editor model.
//!
//! The model is a rectangular grid of cell strings plus the delimiter the
//! file uses. There is no header semantics: row 0 is ordinary data. Loading
//! detects the delimiter, parses strictly as UTF-8, and pads ragged rows to
//! a rectangle; saving writes rows back as-is (ragged stays ragged) with
//! standard quoting, atomically via a temp file in the target directory.

use std::fs::OpenOptions;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// A parsed delimited-text file: cell grid plus its delimiter byte.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsvDocument {
    pub rows: Vec<Vec<String>>,
    pub delimiter: u8,
}

/// Delimiter candidates in tie-break priority order.
const CANDIDATES: &[u8] = b",;\t|";

/// Maximum CSV/TSV file size accepted by [`load_csv`] (256 MiB), checked
/// via metadata before any bytes are read, so a huge or sparse file is
/// rejected without being read into memory. Generous enough for real
/// spreadsheet exports while bounding the `fs::read` + UTF-8 validation
/// materialization that follows.
pub(crate) const MAX_CSV_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum total cell count accepted by [`load_csv`], counted
/// incrementally while parsing records stream in (not after the full
/// model is built). 25M cells admits e.g. 100k rows x 200 cols (20M) —
/// this app aims to stay responsive on files like that — while still
/// bounding the fully materialized `Vec<Vec<String>>` model (and its
/// padding to a rectangle, which is checked against the same cap).
pub(crate) const MAX_CSV_CELLS: usize = 25_000_000;

/// Reject `path` when its metadata length exceeds `max` bytes. A
/// metadata failure falls through (`Ok`) so the caller's existing read
/// produces the proper cannot-read error instead of a misleading
/// size error for a file that vanished between dialog and load.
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

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Pick a delimiter by counting `,`, `;`, `\t`, `|` outside double quotes on
/// the first non-empty line of `sample` (up to the first `\n`, trailing `\r`
/// stripped; a leading UTF-8 BOM is stripped first). Highest count wins;
/// ties resolve `,` > `;` > `\t` > `|`; no candidate at all (including empty
/// input) falls back to `b','`.
///
/// A quote only opens a quoted field at field start (line start or right
/// after a candidate delimiter); a mid-field quote is literal, matching the
/// csv crate. Inside quotes, `""` is an escaped quote and a lone `"` closes.
pub fn detect_delimiter(sample: &[u8]) -> u8 {
    let mut line: &[u8] = strip_bom(sample);
    loop {
        let end = line.iter().position(|&b| b == b'\n').unwrap_or(line.len());
        let candidate = strip_cr(&line[..end]);
        if !candidate.is_empty() {
            line = candidate;
            break;
        }
        if end >= line.len() {
            return b',';
        }
        line = &line[end + 1..];
    }

    let mut counts = [0usize; CANDIDATES.len()];
    let mut in_quotes = false;
    let mut at_field_start = true;
    let mut i = 0;
    while i < line.len() {
        let byte = line[i];
        if in_quotes {
            if byte == b'"' {
                if line.get(i + 1) == Some(&b'"') {
                    i += 1; // escaped quote: consume the pair, stay in quotes
                } else {
                    in_quotes = false;
                }
            }
        } else if at_field_start && byte == b'"' {
            in_quotes = true;
            at_field_start = false;
        } else if let Some(pos) = CANDIDATES.iter().position(|&c| c == byte) {
            counts[pos] += 1;
            at_field_start = true;
        } else {
            at_field_start = false;
        }
        i += 1;
    }

    // Strict `>` keeps the earliest (highest-priority) candidate on ties.
    let mut best = 0;
    for pos in 1..CANDIDATES.len() {
        if counts[pos] > counts[best] {
            best = pos;
        }
    }
    CANDIDATES[best]
}

fn strip_cr(line: &[u8]) -> &[u8] {
    match line.last() {
        Some(b'\r') => &line[..line.len() - 1],
        _ => line,
    }
}

/// Load and parse a CSV/TSV file into a rectangular grid.
///
/// A UTF-8 BOM is stripped. Invalid UTF-8 is an error (never lossy
/// conversion), as is any parse error anywhere in the file. An empty file
/// yields `rows: vec![]` with delimiter `b','`. Shorter rows are padded
/// with empty strings up to the widest row. Files over
/// [`MAX_CSV_BYTES`] bytes or [`MAX_CSV_CELLS`] cells are rejected with a
/// "too large" error before/independently of reading the oversized
/// model into memory.
pub fn load_csv(path: &Path) -> Result<CsvDocument, String> {
    load_csv_with_limits(path, MAX_CSV_BYTES, MAX_CSV_CELLS)
}

/// [`load_csv`] with explicit caps, so tests can exercise the rejection
/// paths with tiny limits instead of 256 MiB fixtures. The byte cap is
/// checked via metadata before reading; the cell cap is counted as
/// records stream in and errors as soon as it is exceeded, before the
/// oversized model (or its rectangular padding) is built. Saving is
/// deliberately not size-gated here.
fn load_csv_with_limits(
    path: &Path,
    max_bytes: u64,
    max_cells: usize,
) -> Result<CsvDocument, String> {
    check_file_size(path, max_bytes, "CSV")?;
    let bytes =
        std::fs::read(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
    let bytes = strip_bom(&bytes);
    let text = std::str::from_utf8(bytes)
        .map_err(|err| format!("{}: file bukan teks UTF-8: {err}", path.display()))?;

    let delimiter = detect_delimiter(bytes);
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .flexible(true)
        .has_headers(false)
        .from_reader(text.as_bytes());

    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut total_cells: usize = 0;
    for record in reader.records() {
        let record = record.map_err(|err| format!("{}: parse CSV gagal: {err}", path.display()))?;
        total_cells = total_cells.saturating_add(record.len());
        if total_cells > max_cells {
            return Err(format!(
                "{}: file too large for CSV editor: cell count {total_cells} exceeds {max_cells} cell limit",
                path.display()
            ));
        }
        rows.push(record.iter().map(str::to_string).collect());
    }

    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    // Padding ragged rows to the widest row can multiply the cell count
    // far past the raw total (one wide row, many short rows); hold the
    // padded model to the same cap before materializing it.
    let padded_cells = rows.len().saturating_mul(width);
    if padded_cells > max_cells {
        return Err(format!(
            "{}: file too large for CSV editor: cell count {padded_cells} exceeds {max_cells} cell limit",
            path.display()
        ));
    }
    for row in &mut rows {
        row.resize(width, String::new());
    }

    Ok(CsvDocument { rows, delimiter })
}

fn strip_bom(bytes: &[u8]) -> &[u8] {
    match bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        Some(rest) => rest,
        None => bytes,
    }
}

/// Save a document back to `path` with its own delimiter and standard
/// (`QuoteStyle::Necessary`) quoting. Rows are written as-is, ragged or not.
///
/// The write goes to a unique temp file in the target directory and is then
/// renamed over `path`; on any failure the temp file is deleted and the
/// original (if any) is left intact. Empty `rows` writes an empty file.
pub fn save_csv(path: &Path, doc: &CsvDocument) -> Result<(), String> {
    validate_delimiter(path, doc.delimiter)?;

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    // Only a temp this call created is ever removed (below); creation
    // failures (incl. a missing target directory) create nothing.
    let (temp_path, file) = create_temp_file(parent, path)?;
    let result = write_to_file(file, path, doc).and_then(|()| {
        // Mirror docx/xlsx save: copy the original file's permissions
        // onto the temp before rename, so a fresh temp does not
        // silently widen e.g. 0600 to the umask default (~0644).
        if let Ok(metadata) = std::fs::metadata(path) {
            std::fs::set_permissions(&temp_path, metadata.permissions())
                .map_err(|err| format!("cannot save {}: {err}", path.display()))?;
        }
        std::fs::rename(&temp_path, path)
            .map_err(|err| format!("cannot save {}: {err}", path.display()))
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

/// Create a fresh temp file next to the target, retrying with the next
/// counter value if the name collides with a stale temp from another run.
/// Errors name the TARGET path, not the temp path.
fn create_temp_file(
    parent: &Path,
    target: &Path,
) -> Result<(std::path::PathBuf, std::fs::File), String> {
    let mut last_err: Option<std::io::Error> = None;
    for _ in 0..16 {
        let temp_path = temp_path_in(parent, target);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => return Ok((temp_path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
            }
            Err(err) => {
                return Err(format!("cannot create {}: {err}", target.display()));
            }
        }
    }
    Err(format!(
        "cannot create {}: {}",
        target.display(),
        last_err.expect("at least one attempt ran")
    ))
}

fn validate_delimiter(path: &Path, delimiter: u8) -> Result<(), String> {
    match delimiter {
        b'"' | b'\n' | b'\r' => Err(format!(
            "{}: invalid CSV delimiter byte 0x{delimiter:02x}",
            path.display()
        )),
        _ => Ok(()),
    }
}

fn temp_path_in(parent: &Path, target: &Path) -> std::path::PathBuf {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let stem = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "csv".to_string());
    parent.join(format!(".{stem}.tmp-{}-{counter}", std::process::id()))
}

fn write_to_file(file: std::fs::File, path: &Path, doc: &CsvDocument) -> Result<(), String> {
    let mut writer = csv::WriterBuilder::new()
        .delimiter(doc.delimiter)
        .quote_style(csv::QuoteStyle::Necessary)
        .flexible(true)
        .from_writer(file);
    for row in &doc.rows {
        writer
            .write_record(row.as_slice())
            .map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    }
    writer
        .flush()
        .map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    let file = writer
        .into_inner()
        .map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    file.sync_all()
        .map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    drop(file);
    Ok(())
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
            std::env::temp_dir().join(format!("folder-csv-{tag}-{}-{unique}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, bytes).expect("write temp csv file");
        path
    }

    fn doc(rows: &[&[&str]], delimiter: u8) -> CsvDocument {
        CsvDocument {
            rows: rows
                .iter()
                .map(|r| r.iter().map(|c| c.to_string()).collect())
                .collect(),
            delimiter,
        }
    }

    #[test]
    fn detect_each_delimiter() {
        assert_eq!(detect_delimiter(b"a,b,c"), b',');
        assert_eq!(detect_delimiter(b"a;b;c"), b';');
        assert_eq!(detect_delimiter(b"a\tb\tc"), b'\t');
        assert_eq!(detect_delimiter(b"a|b|c"), b'|');
    }

    #[test]
    fn detect_delimiter_ignores_quoted_and_tie_breaks() {
        // The comma is inside quotes; only the semicolon counts.
        assert_eq!(detect_delimiter(b"\"a,b\";c"), b';');
        assert_eq!(detect_delimiter(b"\"a;b\",c"), b',');
        // Ties resolve by priority: comma > semicolon > tab > pipe.
        assert_eq!(detect_delimiter(b"a,b;c"), b',');
        assert_eq!(detect_delimiter(b"a;b\tc"), b';');
        assert_eq!(detect_delimiter(b"a\tb|c"), b'\t');
        // Highest count wins over priority.
        assert_eq!(detect_delimiter(b"a,b;c;d"), b';');
    }

    #[test]
    fn detect_delimiter_fallbacks_and_first_nonempty_line() {
        assert_eq!(detect_delimiter(b"abc"), b',');
        assert_eq!(detect_delimiter(b""), b',');
        assert_eq!(detect_delimiter(b"\n"), b',');
        // Blank leading lines are skipped.
        assert_eq!(detect_delimiter(b"\n\na;b\nc,d"), b';');
        assert_eq!(detect_delimiter(b"\r\na|b\r\n"), b'|');
        // Only the first non-empty line is examined.
        assert_eq!(detect_delimiter(b"a,b\nc;d;e"), b',');
    }

    #[test]
    fn detect_delimiter_field_start_quotes_only() {
        // A mid-field quote is literal (the csv crate parses this cleanly
        // with ';'): counts are ';'=2 > ','=1.
        assert_eq!(detect_delimiter(b"a\"b;c;d,e"), b';');
        // Doubled quote inside a quoted field is an escaped quote and does
        // not end the quoted field: the ';' after `""` is still in quotes,
        // only the ';' after the closing quote counts.
        assert_eq!(detect_delimiter(b"\"a\"\";b\";c"), b';');
        // A quote right after a delimiter starts a quoted field.
        assert_eq!(detect_delimiter(b"a;\"b,c\";d"), b';');
        assert_eq!(detect_delimiter(b"a,\"b;c\",d"), b',');
    }

    #[test]
    fn load_stray_midfield_quote_uses_detected_delimiter() {
        let dir = temp_dir("strayquote");
        let path = write_file(&dir, "in.csv", b"a\"b;c;d,e\n");
        let loaded = load_csv(&path).expect("load stray-quote csv");
        assert_eq!(loaded.delimiter, b';');
        assert_eq!(
            loaded.rows,
            vec![vec!["a\"b".to_string(), "c".to_string(), "d,e".to_string()]]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_delimiter_strips_bom_itself() {
        // BOM + blank first line: without stripping, the BOM bytes make the
        // first line "non-empty" and detection falls back to ','.
        assert_eq!(detect_delimiter(b"\xef\xbb\xbf\na;b\n"), b';');
        assert_eq!(detect_delimiter(b"\xef\xbb\xbfa;b;c"), b';');
        assert_eq!(detect_delimiter(b"\xef\xbb\xbf"), b',');
    }

    #[test]
    fn load_quoted_delimiter_and_embedded_newline() {
        let dir = temp_dir("quoted");
        let path = write_file(&dir, "in.csv", b"\"x,y\nz\",w\nplain,cell\n");
        let loaded = load_csv(&path).expect("load quoted csv");
        assert_eq!(loaded.delimiter, b',');
        assert_eq!(
            loaded.rows,
            vec![
                vec!["x,y\nz".to_string(), "w".to_string()],
                vec!["plain".to_string(), "cell".to_string()],
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_ragged_rows_padded_to_rectangle() {
        let dir = temp_dir("ragged");
        let path = write_file(&dir, "in.csv", b"a,b,c\nx\ny,z\n");
        let loaded = load_csv(&path).expect("load ragged csv");
        assert_eq!(
            loaded.rows,
            vec![
                vec!["a".to_string(), "b".to_string(), "c".to_string()],
                vec!["x".to_string(), String::new(), String::new()],
                vec!["y".to_string(), "z".to_string(), String::new()],
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_strips_bom() {
        let dir = temp_dir("bom");
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(b"name,value\nx,1\n");
        let path = write_file(&dir, "bom.csv", &bytes);
        let loaded = load_csv(&path).expect("load bom csv");
        assert_eq!(loaded.rows[0][0], "name");
        assert!(!loaded.rows[0][0].contains('\u{feff}'));
        assert_eq!(loaded.delimiter, b',');
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_handles_crlf() {
        let dir = temp_dir("crlf");
        let path = write_file(&dir, "in.csv", b"a,b\r\nc,d\r\n");
        let loaded = load_csv(&path).expect("load crlf csv");
        assert_eq!(
            loaded.rows,
            vec![
                vec!["a".to_string(), "b".to_string()],
                vec!["c".to_string(), "d".to_string()],
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_empty_file_yields_no_rows_and_comma() {
        let dir = temp_dir("empty");
        let path = write_file(&dir, "empty.csv", b"");
        let loaded = load_csv(&path).expect("load empty csv");
        assert_eq!(loaded.rows, Vec::<Vec<String>>::new());
        assert_eq!(loaded.delimiter, b',');
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_tsv_by_tab_detection() {
        let dir = temp_dir("tsv");
        let path = write_file(&dir, "in.tsv", b"a\tb\tc\n1\t2\t3\n");
        let loaded = load_csv(&path).expect("load tsv");
        assert_eq!(loaded.delimiter, b'\t');
        assert_eq!(
            loaded.rows,
            vec![
                vec!["a".to_string(), "b".to_string(), "c".to_string()],
                vec!["1".to_string(), "2".to_string(), "3".to_string()],
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_semicolon_and_pipe_files() {
        let dir = temp_dir("semi");
        let path = write_file(&dir, "in.csv", "a;b\nx;y\n".as_bytes());
        let loaded = load_csv(&path).expect("load semicolon csv");
        assert_eq!(loaded.delimiter, b';');
        assert_eq!(loaded.rows[0], vec!["a".to_string(), "b".to_string()]);
        let _ = fs::remove_dir_all(&dir);

        let dir = temp_dir("pipe");
        let path = write_file(&dir, "in.csv", b"a|b\nx|y\n");
        let loaded = load_csv(&path).expect("load pipe csv");
        assert_eq!(loaded.delimiter, b'|');
        assert_eq!(loaded.rows[1], vec!["x".to_string(), "y".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_load_round_trip_special_chars_and_unicode() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("out.csv");
        let original = doc(
            &[
                &["plain", "with,comma", "with\"quote"],
                &["multi\nline", "héllo", "世界"],
                &["", " trailing space ", ";semicolon"],
            ],
            b',',
        );
        save_csv(&path, &original).expect("save csv");
        let loaded = load_csv(&path).expect("reload csv");
        assert_eq!(loaded.delimiter, b',');
        assert_eq!(loaded.rows, original.rows);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_load_semicolon_stays_semicolon() {
        let dir = temp_dir("semirt");
        let path = dir.join("out.csv");
        let original = doc(&[&["a,b", "c;d", "e"], &["f", "g", "h"]], b';');
        save_csv(&path, &original).expect("save semicolon csv");
        let raw = fs::read(&path).expect("read saved csv");
        // The semicolon delimiter means "a,b" needs no quoting as a field,
        // but "c;d" must be quoted. Two semicolons vs one comma on the first
        // line also keeps detection unambiguous.
        assert_eq!(raw, b"a,b;\"c;d\";e\nf;g;h\n");
        let loaded = load_csv(&path).expect("reload semicolon csv");
        assert_eq!(loaded.delimiter, b';');
        assert_eq!(loaded.rows, original.rows);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_tab_and_empty_rows() {
        let dir = temp_dir("tabrt");
        let path = dir.join("out.tsv");
        let original = doc(&[&["a", "b\tc"], &["d", "e"]], b'\t');
        save_csv(&path, &original).expect("save tsv");
        let loaded = load_csv(&path).expect("reload tsv");
        assert_eq!(loaded.delimiter, b'\t');
        assert_eq!(loaded.rows, original.rows);
        let _ = fs::remove_dir_all(&dir);

        let dir = temp_dir("saveempty");
        let path = dir.join("empty.csv");
        save_csv(&path, &doc(&[], b',')).expect("save empty rows");
        assert_eq!(fs::read(&path).expect("read empty save"), b"");
        let loaded = load_csv(&path).expect("reload empty save");
        assert_eq!(loaded.rows, Vec::<Vec<String>>::new());
        assert_eq!(loaded.delimiter, b',');
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_ragged_rows_written_ragged() {
        let dir = temp_dir("saveragged");
        let path = dir.join("out.csv");
        save_csv(&path, &doc(&[&["a", "b", "c"], &["x"]], b',')).expect("save ragged");
        assert_eq!(fs::read(&path).expect("read ragged save"), b"a,b,c\nx\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_invalid_utf8_is_err() {
        let dir = temp_dir("badutf8");
        let path = write_file(&dir, "bad.csv", &[0xFF, 0xFE, b'a', b'\n']);
        let err = load_csv(&path).expect_err("invalid UTF-8 must fail");
        assert!(err.contains("UTF-8"), "unexpected error: {err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_missing_file_is_err() {
        let dir = temp_dir("missing");
        assert!(load_csv(&dir.join("nope.csv")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_oversized_sparse_file_rejected_by_size() {
        let dir = temp_dir("toobigbytes");
        let path = dir.join("big.csv");
        let file = fs::File::create(&path).expect("create sparse csv");
        file.set_len(MAX_CSV_BYTES + 1).expect("set sparse len");
        drop(file);
        let err = load_csv(&path).expect_err("oversized csv must fail");
        assert!(err.contains("too large"), "unexpected error: {err}");
        assert!(
            err.contains(&MAX_CSV_BYTES.to_string()),
            "error should name the byte limit: {err}"
        );
        assert!(
            !err.contains("UTF-8"),
            "size error must not be masked as a UTF-8 error: {err}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_with_tiny_cell_limit_rejected_and_at_limit_ok() {
        let dir = temp_dir("tinycells");
        let path = write_file(&dir, "in.csv", b"a,b,c,d\ne,f,g,h\ni,j,k,l\nm,n,o,p\n");
        // 16 cells > 10: rejected while streaming, not after building.
        let err = load_csv_with_limits(&path, MAX_CSV_BYTES, 10)
            .expect_err("cell count over tiny limit must fail");
        assert!(err.contains("too large"), "unexpected error: {err}");
        assert!(err.contains("10"), "error should name the limit: {err}");
        // Exactly at the limit still loads.
        let loaded = load_csv_with_limits(&path, MAX_CSV_BYTES, 16).expect("at-limit load");
        assert_eq!(loaded.rows.len(), 4);
        assert_eq!(loaded.rows[0].len(), 4);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_with_tiny_byte_limit_rejected() {
        let dir = temp_dir("tinybytes");
        let path = write_file(&dir, "in.csv", b"a,b,c\n");
        let err =
            load_csv_with_limits(&path, 4, MAX_CSV_CELLS).expect_err("tiny byte cap must fail");
        assert!(err.contains("too large"), "unexpected error: {err}");
        assert!(
            err.contains("4 byte limit"),
            "error should name the byte limit: {err}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_into_missing_directory_is_err_and_creates_nothing() {
        let dir = temp_dir("missdir");
        let missing_dir = dir.join("nope");
        let path = missing_dir.join("out.csv");
        let err = save_csv(&path, &doc(&[&["a"]], b',')).expect_err("missing dir must fail");
        // The error names the TARGET path, not the temp path.
        assert!(
            err.contains(&path.display().to_string()),
            "unexpected error: {err}"
        );
        assert!(!path.exists());
        assert!(!missing_dir.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_retries_past_stale_temp_and_preserves_it() {
        let dir = temp_dir("stalecollision");
        let path = dir.join("out.csv");
        // Plant a stale temp at the next counter value this process will try.
        let counter = 4_000_000_000u64;
        TEMP_COUNTER.store(counter, Ordering::SeqCst);
        let stale = dir.join(format!(".out.csv.tmp-{}-{counter}", std::process::id()));
        fs::write(&stale, b"stale-sentinel").expect("plant stale temp");
        save_csv(&path, &doc(&[&["a", "b"]], b',')).expect("save retries past collision");
        assert_eq!(fs::read(&path).expect("read saved"), b"a,b\n");
        // The stale file is not ours: it must survive untouched.
        assert_eq!(
            fs::read(&stale).expect("stale temp preserved"),
            b"stale-sentinel"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_preserves_original_file_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("perms");
        let path = write_file(&dir, "in.csv", b"a,b\n");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("chmod 600");
        save_csv(&path, &doc(&[&["x", "y"]], b',')).expect("save csv");
        assert_eq!(fs::read(&path).expect("read saved"), b"x,y\n");
        let mode = fs::metadata(&path).expect("metadata").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_invalid_delimiter_is_err_before_writing() {
        let dir = temp_dir("baddelim");
        for bad in *b"\"\n\r" {
            let path = dir.join("out.csv");
            let err =
                save_csv(&path, &doc(&[&["a"]], bad)).expect_err("invalid delimiter must fail");
            assert!(!err.is_empty());
            assert!(
                !path.exists(),
                "no file may be created for delimiter {bad:?}"
            );
        }
        // No temp files left behind either.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
