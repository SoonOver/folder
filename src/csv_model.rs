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

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Pick a delimiter by counting `,`, `;`, `\t`, `|` outside double quotes on
/// the first non-empty line of `sample` (up to the first `\n`, trailing `\r`
/// stripped). Highest count wins; ties resolve `,` > `;` > `\t` > `|`; no
/// candidate at all (including empty input) falls back to `b','`.
pub fn detect_delimiter(sample: &[u8]) -> u8 {
    let mut line: &[u8] = sample;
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
    for &byte in line {
        match byte {
            b'"' => in_quotes = !in_quotes,
            _ if !in_quotes => {
                if let Some(pos) = CANDIDATES.iter().position(|&c| c == byte) {
                    counts[pos] += 1;
                }
            }
            _ => {}
        }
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
/// with empty strings up to the widest row.
pub fn load_csv(path: &Path) -> Result<CsvDocument, String> {
    let bytes = std::fs::read(path)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;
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
    for record in reader.records() {
        let record = record
            .map_err(|err| format!("{}: parse CSV gagal: {err}", path.display()))?;
        rows.push(record.iter().map(str::to_string).collect());
    }

    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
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
    let temp_path = temp_path_in(parent, path);
    let result = write_then_rename(&temp_path, path, doc);
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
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
    parent.join(format!(
        ".{stem}.tmp-{}-{counter}",
        std::process::id()
    ))
}

fn write_then_rename(
    temp_path: &Path,
    path: &Path,
    doc: &CsvDocument,
) -> Result<(), String> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp_path)
        .map_err(|err| format!("cannot create {}: {err}", temp_path.display()))?;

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
    drop(file);

    std::fs::rename(temp_path, path)
        .map_err(|err| format!("cannot save {}: {err}", path.display()))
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
        let dir = std::env::temp_dir()
            .join(format!("folder-csv-{tag}-{}-{unique}", std::process::id()));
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
        assert_eq!(
            fs::read(&path).expect("read ragged save"),
            b"a,b,c\nx\n"
        );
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
    fn save_into_missing_directory_is_err_and_creates_nothing() {
        let dir = temp_dir("missdir");
        let missing_dir = dir.join("nope");
        let path = missing_dir.join("out.csv");
        let err = save_csv(&path, &doc(&[&["a"]], b',')).expect_err("missing dir must fail");
        assert!(err.contains("out.csv"), "unexpected error: {err}");
        assert!(!path.exists());
        assert!(!missing_dir.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_invalid_delimiter_is_err_before_writing() {
        let dir = temp_dir("baddelim");
        for bad in *b"\"\n\r" {
            let path = dir.join("out.csv");
            let err = save_csv(&path, &doc(&[&["a"]], bad))
                .expect_err("invalid delimiter must fail");
            assert!(!err.is_empty());
            assert!(!path.exists(), "no file may be created for delimiter {bad:?}");
        }
        // No temp files left behind either.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .collect();
        assert!(leftovers.is_empty(), "temp files left behind: {leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
