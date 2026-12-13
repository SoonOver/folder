//! File reader core: classify a path, then load text, image, or PDF pages.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaderKind {
    Text,
    Image,
    Pdf,
    Docx,
    Xlsx,
    Csv,
    Mermaid,
    Archive,
    Unsupported,
}

/// Maximum number of bytes [`load_text`] reads into memory.
pub const MAX_TEXT_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextPreview {
    pub text: String,
    pub truncated: bool,
}

const TEXT_EXTENSIONS: &[&str] = &[
    "txt", "md", "markdown", "rs", "toml", "json", "yaml", "yml", "xml", "html", "css", "js", "ts",
    "py", "c", "h", "cpp", "java", "go", "sh", "log", "ini",
];

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp", "webp"];

/// Classify by lower-cased extension; extensionless files are sniffed as text.
///
/// Archive precedence (spec decision 16): archive *extensions*
/// (`.zip`/`.tar`/`.tar.gz`/`.tgz`, via the IO-free
/// `archive_kind_by_extension`) win over every other arm — a plain `.gz`
/// is not `TarGz`. Extensions claimed by a later arm (txt/png/pdf/…)
/// keep that arm's classification with NO magic sniff: `classify` runs
/// per grid cell per frame, so it must stay IO-free for ordinary files.
/// A zip-magic file misnamed with a claimed extension (e.g. `.txt`)
/// therefore classifies as Text here; it is routed to the Archive
/// reader at OPEN time instead (the dispatch checks full
/// `archive_kind`), so only its grid icon lies until clicked.
pub fn classify(path: &Path) -> ReaderKind {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase());
    let claimed = match extension.as_deref() {
        Some(ext) => {
            TEXT_EXTENSIONS.contains(&ext)
                || IMAGE_EXTENSIONS.contains(&ext)
                || matches!(
                    ext,
                    "pdf" | "docx" | "xlsx" | "csv" | "tsv" | "mmd" | "mermaid"
                )
        }
        None => false,
    };
    if crate::archive::archive_kind_by_extension(path).is_some()
        || (!claimed && crate::archive::archive_kind(path).is_some())
    {
        return ReaderKind::Archive;
    }

    match extension.as_deref() {
        Some(ext) if TEXT_EXTENSIONS.contains(&ext) => ReaderKind::Text,
        Some(ext) if IMAGE_EXTENSIONS.contains(&ext) => ReaderKind::Image,
        Some("pdf") => ReaderKind::Pdf,
        Some("docx") => ReaderKind::Docx,
        Some("xlsx") => ReaderKind::Xlsx,
        Some("csv" | "tsv") => ReaderKind::Csv,
        Some("mmd" | "mermaid") => ReaderKind::Mermaid,
        Some(_) => ReaderKind::Unsupported,
        None if sniff_as_text(path) => ReaderKind::Text,
        None => ReaderKind::Unsupported,
    }
}

/// Text iff the first 512 bytes contain no NUL and form a valid UTF-8 prefix
/// (a multi-byte character cut off at the 512-byte boundary still counts).
fn sniff_as_text(path: &Path) -> bool {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return false,
    };
    let mut buf = [0u8; 512];
    let read = match file.read(&mut buf) {
        Ok(read) => read,
        Err(_) => return false,
    };
    let bytes = &buf[..read];
    if bytes.contains(&0) {
        return false;
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        Err(err) => err.error_len().is_none(),
    }
}

/// Read at most [`MAX_TEXT_BYTES`] bytes; larger files come back truncated.
/// Invalid UTF-8 is an error, never lossy-converted garbage.
pub fn load_text(path: &Path) -> Result<TextPreview, String> {
    let file = File::open(path).map_err(|err| format!("cannot open {}: {err}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_TEXT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("cannot read {}: {err}", path.display()))?;

    let truncated = bytes.len() > MAX_TEXT_BYTES as usize;
    if truncated {
        bytes.truncate(MAX_TEXT_BYTES as usize);
    }

    let text = match std::str::from_utf8(&bytes) {
        Ok(valid) => valid.to_owned(),
        // The byte cap may cut a multi-byte character in half; keep the
        // valid prefix instead of rejecting an otherwise-text file.
        Err(err) if truncated && err.error_len().is_none() => {
            std::str::from_utf8(&bytes[..err.valid_up_to()])
                .expect("prefix up to valid_up_to is valid UTF-8")
                .to_owned()
        }
        Err(_) => return Err("file bukan teks UTF-8 (binary)".to_string()),
    };

    Ok(TextPreview { text, truncated })
}

/// Decode an image to RGBA bytes, returning `(rgba, width, height)`.
pub fn load_image_rgba(path: &Path) -> Result<(Vec<u8>, u32, u32), String> {
    let image = image::ImageReader::open(path)
        .map_err(|err| err.to_string())?
        .decode()
        .map_err(|err| err.to_string())?;
    let (width, height) = (image.width(), image.height());
    Ok((image.to_rgba8().into_raw(), width, height))
}

/// Extract the page count from `pdfinfo` output's `Pages:` line.
pub fn parse_pdfinfo_pages(output: &str) -> Option<u32> {
    for line in output.lines() {
        if let Some(rest) = line.trim_start().strip_prefix("Pages:") {
            return rest.trim().parse::<u32>().ok();
        }
    }
    None
}

/// Page count of a PDF, via `pdfinfo` (poppler-utils).
pub fn pdf_page_count(path: &Path) -> Result<u32, String> {
    let output = Command::new("pdfinfo")
        .arg(path)
        .output()
        .map_err(|err| format!("gagal menjalankan pdfinfo (poppler-utils): {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        return Err(if stderr.is_empty() {
            format!("pdfinfo gagal dengan status {}", output.status)
        } else {
            stderr.to_string()
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_pdfinfo_pages(&stdout).ok_or_else(|| "pdfinfo: baris Pages tidak ditemukan".to_string())
}

/// Render one PDF page to PNG bytes, via `pdftoppm` (poppler-utils).
pub fn render_pdf_page_png(path: &Path, page: u32, dpi: u32) -> Result<Vec<u8>, String> {
    // No output prefix: pdftoppm then writes the PNG to stdout. A literal
    // "-" prefix instead creates a file named "-.png" (poppler 26.11).
    let output = Command::new("pdftoppm")
        .args([
            "-png",
            "-f",
            &page.to_string(),
            "-l",
            &page.to_string(),
            "-r",
            &dpi.to_string(),
            "-singlefile",
        ])
        .arg(path)
        .output()
        .map_err(|err| format!("gagal menjalankan pdftoppm (poppler-utils): {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        return Err(if stderr.is_empty() {
            format!("pdftoppm gagal dengan status {}", output.status)
        } else {
            stderr.to_string()
        });
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "folder-reader-test-{}-{}",
            std::process::id(),
            name
        ))
    }

    fn write_temp(name: &str, bytes: &[u8]) -> PathBuf {
        let path = temp_path(name);
        let mut file = std::fs::File::create(&path).expect("create temp file");
        file.write_all(bytes).expect("write temp file");
        path
    }

    #[test]
    fn classify_by_extension_case_insensitive() {
        assert_eq!(classify(Path::new("A.TXT")), ReaderKind::Text);
        assert_eq!(classify(Path::new("x.PDF")), ReaderKind::Pdf);
        assert_eq!(classify(Path::new("p.Png")), ReaderKind::Image);
        assert_eq!(classify(Path::new("a.zip")), ReaderKind::Archive);
        assert_eq!(classify(Path::new("a.tar.gz")), ReaderKind::Archive);
        assert_eq!(classify(Path::new("a.tgz")), ReaderKind::Archive);
        assert_eq!(classify(Path::new("a.tar")), ReaderKind::Archive);
        assert_eq!(classify(Path::new("d.DOCX")), ReaderKind::Docx);
        assert_eq!(classify(Path::new("s.Xlsx")), ReaderKind::Xlsx);
        assert_eq!(classify(Path::new("t.CSV")), ReaderKind::Csv);
        assert_eq!(classify(Path::new("t.Tsv")), ReaderKind::Csv);
        // Markdown stays an editable Text file (preview is a view mode
        // inside Text); diagram sources get their own read-only state.
        assert_eq!(classify(Path::new("README.md")), ReaderKind::Text);
        assert_eq!(classify(Path::new("notes.markdown")), ReaderKind::Text);
        assert_eq!(classify(Path::new("flow.mmd")), ReaderKind::Mermaid);
        assert_eq!(classify(Path::new("flow.Mermaid")), ReaderKind::Mermaid);

        let makefile = write_temp("Makefile", b"all:\n\techo hi\n");
        assert_eq!(classify(&makefile), ReaderKind::Text);
        let _ = std::fs::remove_file(&makefile);

        let binary = write_temp("extensionless-binary", &[0x00, 0xFF, 0xFE]);
        assert_eq!(classify(&binary), ReaderKind::Unsupported);
        let _ = std::fs::remove_file(&binary);

        // Decision 16: zip magic is sniffed only for UNCLAIMED
        // extensions; a claimed extension (.txt) keeps its arm (the
        // open-time dispatch re-checks magic — see ui.rs). The grid
        // icon for a misnamed zip stays Text until clicked.
        let magic_bin = write_temp("misnamed.bin", b"PK\x03\x04rest");
        assert_eq!(classify(&magic_bin), ReaderKind::Archive);
        let _ = std::fs::remove_file(&magic_bin);
        let magic_txt = write_temp("misnamed.txt", b"PK\x03\x04rest");
        assert_eq!(classify(&magic_txt), ReaderKind::Text);
        let _ = std::fs::remove_file(&magic_txt);
    }

    #[test]
    fn load_text_truncates_and_flags_binary() {
        let small = write_temp("small.txt", b"hello\n");
        let preview = load_text(&small).expect("load small text");
        assert!(!preview.truncated);
        assert_eq!(preview.text, "hello\n");
        let _ = std::fs::remove_file(&small);

        let big = write_temp("big.txt", &vec![b'a'; MAX_TEXT_BYTES as usize + 10]);
        let preview = load_text(&big).expect("load big text");
        assert!(preview.truncated);
        assert!(preview.text.len() <= MAX_TEXT_BYTES as usize);
        let _ = std::fs::remove_file(&big);

        let binary = write_temp("binary.txt", &[0xFF, 0xFE]);
        let err = load_text(&binary).expect_err("binary must be rejected");
        assert!(err.contains("UTF-8"), "unexpected error: {err}");
        let _ = std::fs::remove_file(&binary);
    }

    #[test]
    fn parse_pdfinfo_pages_reads_pages_line() {
        assert_eq!(parse_pdfinfo_pages("Title: x\nPages: 42\n"), Some(42));
        assert_eq!(parse_pdfinfo_pages("garbage\nno pages here\n"), None);
    }

    #[test]
    fn load_image_rgba_on_missing_file_is_err() {
        let missing = temp_path("does-not-exist.png");
        let _ = std::fs::remove_file(&missing);
        assert!(load_image_rgba(&missing).is_err());
    }
}
