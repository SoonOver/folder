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

/// Maximum total pixels [`load_image_rgba`] will fully decode.
///
/// OOM protection against decompression bombs: a tiny compressed file can
/// claim enormous dimensions in its header, so dimensions are read from the
/// header and checked *before* decode. 64M pixels bounds a single RGBA
/// buffer to ~256 MiB; transient peak can exceed this when a non-RGBA8
/// source buffer and the `to_rgba8()` output coexist during conversion.
pub const MAX_IMAGE_PIXELS: u64 = 64_000_000;

/// Maximum width or height (px) for a single dimension. Generous enough for
/// large photos/scans/panoramas while rejecting absurd headers outright.
pub const MAX_IMAGE_DIMENSION: u32 = 32_768;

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

fn check_image_dimensions(width: u32, height: u32) -> Result<(), String> {
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(format!(
            "image dimensions too large ({width}x{height}, over {MAX_IMAGE_DIMENSION}px dimension limit)"
        ));
    }
    // u64 multiplication: u32::MAX * u32::MAX cannot wrap a u64, and the
    // checked call keeps that guarantee explicit.
    let pixels = u64::from(width).checked_mul(u64::from(height));
    match pixels {
        Some(pixels) if pixels <= MAX_IMAGE_PIXELS => Ok(()),
        _ => Err(format!(
            "image dimensions too large ({width}x{height}, over {MAX_IMAGE_PIXELS} pixel limit)"
        )),
    }
}

/// Decode an image to RGBA bytes, returning `(rgba, width, height)`.
///
/// Header dimensions are checked against [`MAX_IMAGE_PIXELS`] /
/// [`MAX_IMAGE_DIMENSION`] before any full decode, so a forged header
/// cannot force a huge allocation. A file whose header cannot be read is
/// rejected here (it would not decode anyway) instead of falling through
/// to a decode attempt. For animated formats the dimensions are the
/// canvas/first-frame size reported by the decoder.
pub fn load_image_rgba(path: &Path) -> Result<(Vec<u8>, u32, u32), String> {
    let (width, height) = image::ImageReader::open(path)
        .map_err(|err| err.to_string())?
        .into_dimensions()
        .map_err(|err| err.to_string())?;
    check_image_dimensions(width, height)?;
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

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        // PNG CRC-32 (IEEE, reflected poly 0xEDB88320) over kind + data.
        let mut crc: u32 = 0xFFFF_FFFF;
        for &byte in kind.iter().chain(data) {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        let crc = crc ^ 0xFFFF_FFFF;
        let mut chunk = Vec::new();
        chunk.extend_from_slice(&(data.len() as u32).to_be_bytes());
        chunk.extend_from_slice(kind);
        chunk.extend_from_slice(data);
        chunk.extend_from_slice(&crc.to_be_bytes());
        chunk
    }

    #[test]
    fn load_image_rgba_valid_tiny_png_loads() {
        let image = image::DynamicImage::new_rgba8(3, 2);
        let mut bytes = Vec::new();
        image
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("encode tiny png");
        let path = write_temp("tiny.png", &bytes);
        let (rgba, width, height) = load_image_rgba(&path).expect("tiny png must load");
        assert_eq!((width, height), (3, 2));
        assert_eq!(rgba.len(), 3 * 2 * 4);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_image_rgba_rejects_forged_huge_png_header() {
        // Signature + IHDR claiming 20000x20000 + an empty IDAT (the png
        // crate reads chunks up to the first IDAT before reporting
        // dimensions; a file truncated right after IHDR errors generically
        // instead). This is a decompression-bomb header: the pre-decode
        // dimension check must reject it with the limit error, not a
        // generic decode failure, and without decoding any pixels.
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&20_000u32.to_be_bytes());
        ihdr.extend_from_slice(&20_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA, no interlace
        bytes.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
        bytes.extend_from_slice(&png_chunk(b"IDAT", &[]));
        let path = write_temp("forged-huge.png", &bytes);
        let err = load_image_rgba(&path).expect_err("huge header must be rejected");
        assert!(
            err.contains("dimensions too large")
                && err.contains("20000x20000")
                && err.contains(&format!("over {MAX_IMAGE_PIXELS} pixel limit")),
            "expected dimension-limit error naming the pixel cap, got: {err}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn check_image_dimensions_limits_and_overflow() {
        // Exactly at the pixel cap passes; one row over fails naming the cap.
        assert!(check_image_dimensions(8000, 8000).is_ok());
        let err = check_image_dimensions(8000, 8001).expect_err("over pixel cap");
        assert!(
            err.contains(&format!("over {MAX_IMAGE_PIXELS} pixel limit")),
            "got: {err}"
        );
        // Per-dimension cap boundary, pixel-ok but dimension-over names that cap.
        assert!(check_image_dimensions(MAX_IMAGE_DIMENSION, 1).is_ok());
        let err = check_image_dimensions(1, MAX_IMAGE_DIMENSION + 1).expect_err("over dim cap");
        assert!(
            err.contains(&format!("over {MAX_IMAGE_DIMENSION}px dimension limit")),
            "got: {err}"
        );
        // Max header values must not wrap the pixel count to a small pass.
        let err = check_image_dimensions(u32::MAX, u32::MAX).expect_err("overflow dims");
        assert!(err.contains("dimensions too large"), "got: {err}");
    }

    #[test]
    fn load_image_rgba_on_missing_file_is_err() {
        let missing = temp_path("does-not-exist.png");
        let _ = std::fs::remove_file(&missing);
        assert!(load_image_rgba(&missing).is_err());
    }
}
