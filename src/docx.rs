//! DOCX (Word) in-place paragraph reader/editor.
//!
//! Paragraphs are read from (and edited directly in) the original package's
//! `word/document.xml`; every other zip entry is preserved unchanged. An
//! unchanged paragraph (edited text equal to its original text) is copied
//! through verbatim, events untouched. A changed paragraph keeps its
//! paragraph properties and the first run's properties; any other runs in
//! that paragraph collapse into the first run.
//!
//! Only outermost `w:p` elements become paragraphs: a `w:p` nested inside
//! another `w:p` (e.g. in a textbox) is not separately editable — its text
//! folds into the enclosing paragraph's text, and saving an edited enclosing
//! paragraph may collapse the textbox structure (same fidelity class as the
//! hyperlink-wrapper drop above). `heading_level` and `in_table` are
//! load-derived only; saving preserves the original structure.

use std::io::{Read, Write};
use std::path::Path;

use quick_xml::events::{BytesStart, BytesText, Event};
use quick_xml::reader::Reader;
use quick_xml::writer::Writer;
use quick_xml::XmlVersion;

/// One outermost `w:p` paragraph. Paragraphs nested inside another
/// paragraph (e.g. textbox content) are folded into the enclosing
/// paragraph's `text` and never appear as separate entries.
pub struct DocxParagraph {
    pub text: String,
    pub heading_level: Option<u8>,
    pub in_table: bool,
}

pub struct DocxDocument {
    pub paragraphs: Vec<DocxParagraph>,
}

const DOCUMENT_ENTRY: &str = "word/document.xml";

/// Load every outermost paragraph in document order.
pub fn load_docx(path: &Path) -> Result<DocxDocument, String> {
    let xml = read_document_xml(path)?;
    let paragraphs = parse_document_xml(&xml, path)?;
    Ok(DocxDocument { paragraphs })
}

/// Save edited paragraph texts in place. `heading_level`/`in_table` are
/// ignored on save (the original structure is preserved). `\r` and `\r\n`
/// in edited text are normalized to a single `\n` on reload. Edited text
/// containing XML-1.0-invalid characters is rejected before anything is
/// written.
pub fn save_docx(path: &Path, paragraphs: &[DocxParagraph]) -> Result<(), String> {
    for (i, para) in paragraphs.iter().enumerate() {
        if let Some(bad) = para.text.chars().find(|c| is_xml_invalid_char(*c)) {
            return Err(format!(
                "paragraph {i} of {} contains XML-invalid character U+{:04X} \
                 (control characters other than tab/newline are not allowed)",
                path.display(),
                bad as u32
            ));
        }
    }
    let xml = read_document_xml(path)?;
    // Validates the XML and gives the original paragraph count. Nothing has
    // been written yet, so a mismatch leaves the original file untouched.
    let original = parse_document_xml(&xml, path)?;
    if paragraphs.len() != original.len() {
        return Err(format!(
            "paragraph count mismatch for {}: document has {} paragraphs, \
             refusing to save {} edited paragraphs",
            path.display(),
            original.len(),
            paragraphs.len()
        ));
    }
    let new_xml = transform_document_xml(&xml, paragraphs, &original, path)?;

    // Write the new zip to a temp file in the same directory, then rename it
    // over the original. On any failure the temp file is removed and the
    // original stays intact.
    let temp_path = temp_path_for(path);
    // create_new refuses to follow a pre-planted symlink/file at temp_path.
    // If creation fails we did not create anything, so nothing is removed.
    let temp_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .map_err(|e| format!("cannot create temporary file {}: {e}", temp_path.display()))?;
    let result = (|| -> Result<(), String> {
        write_repacked_zip(path, &temp_path, temp_file, &new_xml)?;
        let permissions = std::fs::metadata(path)
            .map(|m| m.permissions())
            .map_err(|e| format!("cannot read permissions of {}: {e}", path.display()))?;
        std::fs::set_permissions(&temp_path, permissions).map_err(|e| {
            format!(
                "cannot copy permissions of {} onto {}: {e}",
                path.display(),
                temp_path.display()
            )
        })?;
        std::fs::rename(&temp_path, path).map_err(|e| {
            format!(
                "cannot replace {} with edited DOCX ({temp_path:?}): {e}",
                path.display()
            )
        })
    })();
    match result {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&temp_path);
            Err(e)
        }
    }
}

fn temp_path_for(path: &Path) -> std::path::PathBuf {
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .map(|d| d.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dir.join(format!(".folder-docx-{}-{nanos}.tmp", std::process::id()))
}

fn write_repacked_zip(
    path: &Path,
    temp_path: &Path,
    dst: std::fs::File,
    new_document_xml: &[u8],
) -> Result<(), String> {
    let src = std::fs::File::open(path)
        .map_err(|e| format!("cannot open DOCX file {}: {e}", path.display()))?;
    let mut archive = zip::ZipArchive::new(src)
        .map_err(|e| format!("cannot read DOCX zip archive {}: {e}", path.display()))?;
    let mut writer = zip::ZipWriter::new(dst);
    let count = archive.len();
    for i in 0..count {
        let file = archive
            .by_index(i)
            .map_err(|e| format!("cannot read entry {i} of {}: {e}", path.display()))?;
        let name = file
            .name()
            .map(|n| n.into_owned())
            .map_err(|e| format!("cannot decode entry name {i} of {}: {e}", path.display()))?;
        if name == DOCUMENT_ENTRY {
            writer
                .start_file(DOCUMENT_ENTRY, zip::write::SimpleFileOptions::default())
                .map_err(|e| {
                    format!("cannot write {DOCUMENT_ENTRY} into {}: {e}", path.display())
                })?;
            writer.write_all(new_document_xml).map_err(|e| {
                format!("cannot write {DOCUMENT_ENTRY} into {}: {e}", path.display())
            })?;
        } else {
            // raw_copy_file transfers the stored (compressed) bytes verbatim.
            writer.raw_copy_file(file).map_err(|e| {
                format!(
                    "cannot copy entry {name} of {} unchanged: {e}",
                    path.display()
                )
            })?;
        }
    }
    let file = writer
        .finish()
        .map_err(|e| format!("cannot finish rewritten DOCX for {}: {e}", path.display()))?;
    file.sync_all()
        .map_err(|e| format!("cannot flush temporary DOCX {}: {e}", temp_path.display()))
}

fn read_document_xml(path: &Path) -> Result<String, String> {
    let file = std::fs::File::open(path)
        .map_err(|e| format!("cannot open DOCX file {}: {e}", path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| format!("cannot read DOCX zip archive {}: {e}", path.display()))?;
    let mut entry = archive
        .by_name(DOCUMENT_ENTRY)
        .map_err(|e| format!("missing {DOCUMENT_ENTRY} in DOCX {}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    entry
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read {DOCUMENT_ENTRY} from {}: {e}", path.display()))?;
    let xml = String::from_utf8(bytes).map_err(|e| {
        format!(
            "{DOCUMENT_ENTRY} in {} is not valid UTF-8: {e}",
            path.display()
        )
    })?;
    Ok(xml.strip_prefix('\u{feff}').unwrap_or(&xml).to_string())
}

fn is_xml_invalid_char(c: char) -> bool {
    (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') || matches!(c, '\u{fffe}' | '\u{ffff}')
}

fn heading_level_from_style(val: &str) -> Option<u8> {
    let normalized: String = val
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_')
        .collect::<String>()
        .to_ascii_lowercase();
    let rest = normalized.strip_prefix("heading")?;
    match rest {
        "1" => Some(1),
        "2" => Some(2),
        "3" => Some(3),
        "4" => Some(4),
        "5" => Some(5),
        "6" => Some(6),
        _ => None,
    }
}

fn style_attr(e: &BytesStart) -> Option<String> {
    match e.try_get_attribute("w:val") {
        Ok(Some(attr)) => match attr.normalized_value(XmlVersion::Implicit1_0) {
            Ok(v) => Some(v.into_owned()),
            Err(_) => Some(attr.value.into_owned()),
        },
        _ => None,
    }
}

struct ParaBuilder {
    text: String,
    heading_level: Option<u8>,
    in_table: bool,
    in_text: usize,
}

fn parse_document_xml(xml: &str, path: &Path) -> Result<Vec<DocxParagraph>, String> {
    let mut reader = Reader::from_str(xml);
    let mut paragraphs: Vec<DocxParagraph> = Vec::new();
    let mut stack: Vec<ParaBuilder> = Vec::new();
    let mut elements: Vec<String> = Vec::new();
    let mut table_depth: usize = 0;
    // Depth of w:p nesting; only the outermost w:p gets a ParaBuilder, so
    // nested (e.g. textbox) paragraphs fold their text into the outer one
    // instead of becoming separate entries.
    let mut p_depth: usize = 0;

    loop {
        let event = reader.read_event().map_err(|e| {
            format!(
                "malformed XML in {DOCUMENT_ENTRY} of {}: {e}",
                path.display()
            )
        })?;
        match event {
            Event::Eof => break,
            Event::Start(e) => {
                let name = e.name().as_ref().to_string();
                match name.as_str() {
                    "w:tbl" => table_depth += 1,
                    "w:p" => {
                        if p_depth == 0 {
                            stack.push(ParaBuilder {
                                text: String::new(),
                                heading_level: None,
                                in_table: table_depth > 0,
                                in_text: 0,
                            });
                        }
                        p_depth += 1;
                    }
                    "w:pStyle" => {
                        if p_depth == 1 {
                            if let Some(para) = stack.last_mut() {
                                let n = elements.len();
                                if n >= 2 && elements[n - 1] == "w:pPr" && elements[n - 2] == "w:p"
                                {
                                    if let Some(val) = style_attr(&e) {
                                        para.heading_level = heading_level_from_style(&val);
                                    }
                                }
                            }
                        }
                    }
                    "w:t" => {
                        if let Some(para) = stack.last_mut() {
                            para.in_text += 1;
                        }
                    }
                    "w:br" | "w:cr" => {
                        if let Some(para) = stack.last_mut() {
                            para.text.push('\n');
                        }
                    }
                    "w:tab" => {
                        if let Some(para) = stack.last_mut() {
                            para.text.push('\t');
                        }
                    }
                    _ => {}
                }
                elements.push(name);
            }
            Event::Empty(e) => {
                let name = e.name().as_ref().to_string();
                match name.as_str() {
                    "w:p" => {
                        if p_depth == 0 {
                            paragraphs.push(DocxParagraph {
                                text: String::new(),
                                heading_level: None,
                                in_table: table_depth > 0,
                            });
                        }
                    }
                    "w:pStyle" => {
                        if p_depth == 1 {
                            if let Some(para) = stack.last_mut() {
                                let n = elements.len();
                                if n >= 2 && elements[n - 1] == "w:pPr" && elements[n - 2] == "w:p"
                                {
                                    if let Some(val) = style_attr(&e) {
                                        para.heading_level = heading_level_from_style(&val);
                                    }
                                }
                            }
                        }
                    }
                    "w:br" | "w:cr" => {
                        if let Some(para) = stack.last_mut() {
                            para.text.push('\n');
                        }
                    }
                    "w:tab" => {
                        if let Some(para) = stack.last_mut() {
                            para.text.push('\t');
                        }
                    }
                    _ => {}
                }
            }
            Event::Text(e) => {
                if let Some(para) = stack.last_mut() {
                    if para.in_text > 0 {
                        let raw = e.xml10_content();
                        match quick_xml::escape::unescape(&raw) {
                            Ok(v) => para.text.push_str(&v),
                            Err(_) => para.text.push_str(&raw),
                        }
                    }
                }
            }
            Event::CData(e) => {
                if let Some(para) = stack.last_mut() {
                    if para.in_text > 0 {
                        para.text.push_str(e.xml10_content().as_ref());
                    }
                }
            }
            Event::GeneralRef(e) => {
                if let Some(para) = stack.last_mut() {
                    if para.in_text > 0 {
                        match e.resolve_char_ref() {
                            Ok(Some(ch)) => para.text.push(ch),
                            Ok(None) => match e.as_ref() {
                                "amp" => para.text.push('&'),
                                "lt" => para.text.push('<'),
                                "gt" => para.text.push('>'),
                                "quot" => para.text.push('"'),
                                "apos" => para.text.push('\''),
                                other => {
                                    return Err(format!(
                                        "unknown entity &{other}; in {DOCUMENT_ENTRY} of {}",
                                        path.display()
                                    ))
                                }
                            },
                            Err(err) => {
                                return Err(format!(
                                    "bad character reference in {DOCUMENT_ENTRY} of {}: {err}",
                                    path.display()
                                ))
                            }
                        }
                    }
                }
            }
            Event::End(e) => {
                let name = e.name().as_ref().to_string();
                match name.as_str() {
                    "w:tbl" => table_depth = table_depth.saturating_sub(1),
                    "w:t" => {
                        if let Some(para) = stack.last_mut() {
                            para.in_text = para.in_text.saturating_sub(1);
                        }
                    }
                    "w:p" => {
                        if p_depth == 0 {
                            return Err(format!(
                                "malformed XML in {DOCUMENT_ENTRY} of {}: </w:p> without <w:p>",
                                path.display()
                            ));
                        }
                        p_depth -= 1;
                        if p_depth == 0 {
                            let Some(para) = stack.pop() else {
                                return Err(format!(
                                    "malformed XML in {DOCUMENT_ENTRY} of {}: </w:p> without <w:p>",
                                    path.display()
                                ));
                            };
                            paragraphs.push(DocxParagraph {
                                text: para.text,
                                heading_level: para.heading_level,
                                in_table: para.in_table,
                            });
                        }
                    }
                    _ => {}
                }
                elements.pop();
            }
            _ => {}
        }
    }
    if p_depth > 0 || !stack.is_empty() {
        return Err(format!(
            "malformed XML in {DOCUMENT_ENTRY} of {}: unclosed <w:p>",
            path.display()
        ));
    }
    Ok(paragraphs)
}

fn write_io_err(e: std::io::Error, path: &Path) -> String {
    format!(
        "cannot write edited {DOCUMENT_ENTRY} for {}: {e}",
        path.display()
    )
}

/// Emit edited text as `w:t` segments separated by `w:br` (newline) and
/// `w:tab` elements, with `xml:space="preserve"` where needed.
fn emit_text_content(writer: &mut Writer<Vec<u8>>, text: &str, path: &Path) -> Result<(), String> {
    fn flush(writer: &mut Writer<Vec<u8>>, segment: &str, path: &Path) -> Result<(), String> {
        if segment.is_empty() {
            return Ok(());
        }
        let mut t = BytesStart::new("w:t");
        if segment.starts_with(' ') || segment.ends_with(' ') {
            t.push_attribute(("xml:space", "preserve"));
        }
        writer
            .write_event(Event::Start(t.clone()))
            .map_err(|e| write_io_err(e, path))?;
        writer
            .write_event(Event::Text(BytesText::new(segment)))
            .map_err(|e| write_io_err(e, path))?;
        writer
            .write_event(Event::End(t.to_end()))
            .map_err(|e| write_io_err(e, path))?;
        Ok(())
    }

    let mut segment = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => {
                flush(writer, &segment, path)?;
                segment.clear();
                writer
                    .write_event(Event::Empty(BytesStart::new("w:br")))
                    .map_err(|e| write_io_err(e, path))?;
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                flush(writer, &segment, path)?;
                segment.clear();
                writer
                    .write_event(Event::Empty(BytesStart::new("w:br")))
                    .map_err(|e| write_io_err(e, path))?;
            }
            '\t' => {
                flush(writer, &segment, path)?;
                segment.clear();
                writer
                    .write_event(Event::Empty(BytesStart::new("w:tab")))
                    .map_err(|e| write_io_err(e, path))?;
            }
            _ => segment.push(c),
        }
    }
    flush(writer, &segment, path)
}

#[derive(PartialEq)]
enum CopyState {
    /// Inside an unchanged paragraph: every event passes through verbatim
    /// until the outermost `w:p` ends. `nested_p` counts nested `w:p`
    /// starts (e.g. textbox paragraphs) still open inside it.
    Verbatim { nested_p: usize },
    /// Copying a preserved subtree (w:pPr or first run's w:rPr) verbatim.
    Copying { depth: usize },
    /// Inside a paragraph, before its first `<w:r>`.
    BeforeFirstRun,
    /// Inside the first `<w:r>`, looking for its w:rPr.
    InFirstRun { depth: usize },
    /// First run located; skipping everything until the paragraph ends.
    /// `run_open` is true while a replacement `<w:r>` still needs closing.
    SkippingRest { nested_p: usize, run_open: bool },
}

fn emit_replacement_run(
    writer: &mut Writer<Vec<u8>>,
    text: &str,
    path: &Path,
) -> Result<(), String> {
    writer
        .write_event(Event::Start(BytesStart::new("w:r")))
        .map_err(|e| write_io_err(e, path))?;
    emit_text_content(writer, text, path)?;
    writer
        .write_event(Event::End(BytesStart::new("w:r").to_end()))
        .map_err(|e| write_io_err(e, path))?;
    Ok(())
}

fn transform_document_xml(
    xml: &str,
    paragraphs: &[DocxParagraph],
    original: &[DocxParagraph],
    path: &Path,
) -> Result<Vec<u8>, String> {
    // A paragraph whose edited text equals its original text is copied
    // through verbatim (unlike a changed paragraph, which collapses to
    // its first run). Both vectors were validated to the same length in
    // `save_docx` against the pre-parsed original.
    let is_unchanged = |idx: usize| -> bool {
        match (paragraphs.get(idx), original.get(idx)) {
            (Some(edited), Some(orig)) => edited.text == orig.text,
            _ => false,
        }
    };
    let malformed = |detail: &str| {
        format!(
            "malformed XML in {DOCUMENT_ENTRY} of {}: {detail}",
            path.display()
        )
    };
    let mut reader = Reader::from_str(xml);
    let mut writer = Writer::new(Vec::<u8>::new());
    let mut para_index: usize = 0;
    // Some(..) while the event stream is inside a w:p being rewritten.
    let mut state: Option<CopyState> = None;

    loop {
        let event = reader.read_event().map_err(|e| malformed(&e.to_string()))?;
        // Paragraph finished previously: fall through to normal copying.
        let in_para = state.is_some();

        match event {
            Event::Eof => {
                if in_para {
                    return Err(malformed("unclosed <w:p>"));
                }
                break;
            }
            Event::Start(e) => {
                let name = e.name().as_ref().to_string();
                match &mut state {
                    None => {
                        if name == "w:p" {
                            writer
                                .write_event(Event::Start(e.clone()))
                                .map_err(|er| write_io_err(er, path))?;
                            state = Some(if is_unchanged(para_index) {
                                CopyState::Verbatim { nested_p: 0 }
                            } else {
                                CopyState::BeforeFirstRun
                            });
                            para_index += 1;
                        } else {
                            writer
                                .write_event(Event::Start(e))
                                .map_err(|er| write_io_err(er, path))?;
                        }
                    }
                    Some(CopyState::Verbatim { nested_p }) => {
                        if name == "w:p" {
                            *nested_p += 1;
                        }
                        writer
                            .write_event(Event::Start(e))
                            .map_err(|er| write_io_err(er, path))?;
                    }
                    Some(CopyState::Copying { depth }) => {
                        writer
                            .write_event(Event::Start(e))
                            .map_err(|er| write_io_err(er, path))?;
                        *depth += 1;
                    }
                    Some(CopyState::BeforeFirstRun) => {
                        if name == "w:pPr" {
                            writer
                                .write_event(Event::Start(e))
                                .map_err(|er| write_io_err(er, path))?;
                            state = Some(CopyState::Copying { depth: 1 });
                        } else if name == "w:r" {
                            writer
                                .write_event(Event::Start(e))
                                .map_err(|er| write_io_err(er, path))?;
                            state = Some(CopyState::InFirstRun { depth: 1 });
                        }
                        // Anything else before the first run is dropped.
                    }
                    Some(CopyState::InFirstRun { depth }) => {
                        if name == "w:rPr" && *depth == 1 {
                            writer
                                .write_event(Event::Start(e))
                                .map_err(|er| write_io_err(er, path))?;
                            state = Some(CopyState::Copying { depth: 1 });
                        } else {
                            *depth += 1;
                        }
                    }
                    Some(CopyState::SkippingRest { nested_p, .. }) => {
                        if name == "w:p" {
                            *nested_p += 1;
                        }
                    }
                }
            }
            Event::Empty(e) => {
                let name = e.name().as_ref().to_string();
                match &mut state {
                    None => {
                        if name == "w:p" && is_unchanged(para_index) {
                            writer
                                .write_event(Event::Empty(e))
                                .map_err(|er| write_io_err(er, path))?;
                            para_index += 1;
                        } else if name == "w:p" {
                            // Expand <w:p/> so the edited text has a home.
                            let text = paragraphs
                                .get(para_index)
                                .map(|p| p.text.as_str())
                                .unwrap_or("");
                            writer
                                .write_event(Event::Start(e.clone()))
                                .map_err(|er| write_io_err(er, path))?;
                            if !text.is_empty() {
                                emit_replacement_run(&mut writer, text, path)?;
                            }
                            writer
                                .write_event(Event::End(e.to_end()))
                                .map_err(|er| write_io_err(er, path))?;
                            para_index += 1;
                        } else {
                            writer
                                .write_event(Event::Empty(e))
                                .map_err(|er| write_io_err(er, path))?;
                        }
                    }
                    Some(CopyState::Verbatim { .. } | CopyState::Copying { .. }) => {
                        writer
                            .write_event(Event::Empty(e))
                            .map_err(|er| write_io_err(er, path))?;
                    }
                    Some(CopyState::BeforeFirstRun) => {
                        if name == "w:pPr" {
                            writer
                                .write_event(Event::Empty(e))
                                .map_err(|er| write_io_err(er, path))?;
                        } else if name == "w:r" {
                            // First run is empty: emit the replacement run.
                            let text = paragraphs
                                .get(para_index - 1)
                                .map(|p| p.text.as_str())
                                .unwrap_or("");
                            emit_replacement_run(&mut writer, text, path)?;
                            state = Some(CopyState::SkippingRest {
                                nested_p: 0,
                                run_open: false,
                            });
                        }
                    }
                    Some(CopyState::InFirstRun { .. }) => {
                        if name == "w:rPr" {
                            writer
                                .write_event(Event::Empty(e))
                                .map_err(|er| write_io_err(er, path))?;
                            let text = paragraphs
                                .get(para_index - 1)
                                .map(|p| p.text.as_str())
                                .unwrap_or("");
                            emit_text_content(&mut writer, text, path)?;
                            state = Some(CopyState::SkippingRest {
                                nested_p: 0,
                                run_open: true,
                            });
                        }
                    }
                    Some(CopyState::SkippingRest { .. }) => {}
                }
            }
            Event::End(e) => {
                let name = e.name().as_ref().to_string();
                match &mut state {
                    None => {
                        writer
                            .write_event(Event::End(e))
                            .map_err(|er| write_io_err(er, path))?;
                    }
                    Some(CopyState::Verbatim { nested_p }) => {
                        writer
                            .write_event(Event::End(e))
                            .map_err(|er| write_io_err(er, path))?;
                        if name == "w:p" {
                            if *nested_p > 0 {
                                *nested_p -= 1;
                            } else {
                                state = None;
                            }
                        }
                    }
                    Some(CopyState::Copying { depth }) => {
                        writer
                            .write_event(Event::End(e))
                            .map_err(|er| write_io_err(er, path))?;
                        *depth = depth.saturating_sub(1);
                        if *depth == 0 {
                            // The copied subtree root tells us what is due:
                            // w:rPr means the first run's content follows,
                            // w:pPr means we still await the first run.
                            state = match name.as_str() {
                                "w:rPr" => Some(CopyState::SkippingRest {
                                    nested_p: 0,
                                    run_open: true,
                                }),
                                _ => Some(CopyState::BeforeFirstRun),
                            };
                            if name == "w:rPr" {
                                let text = paragraphs
                                    .get(para_index - 1)
                                    .map(|p| p.text.as_str())
                                    .unwrap_or("");
                                emit_text_content(&mut writer, text, path)?;
                            }
                        }
                    }
                    Some(CopyState::BeforeFirstRun) => {
                        if name == "w:p" {
                            let text = paragraphs
                                .get(para_index - 1)
                                .map(|p| p.text.as_str())
                                .unwrap_or("");
                            emit_replacement_run(&mut writer, text, path)?;
                            writer
                                .write_event(Event::End(e))
                                .map_err(|er| write_io_err(er, path))?;
                            state = None;
                        }
                    }
                    Some(CopyState::InFirstRun { depth }) => {
                        if name == "w:p" && *depth == 1 {
                            // First run never closed before paragraph end
                            // (malformed nesting): close replacement run.
                            let text = paragraphs
                                .get(para_index - 1)
                                .map(|p| p.text.as_str())
                                .unwrap_or("");
                            emit_replacement_run(&mut writer, text, path)?;
                            writer
                                .write_event(Event::End(e))
                                .map_err(|er| write_io_err(er, path))?;
                            state = None;
                        } else if name == "w:r" && *depth == 1 {
                            // First run had no rPr: emit content inside it.
                            let text = paragraphs
                                .get(para_index - 1)
                                .map(|p| p.text.as_str())
                                .unwrap_or("");
                            emit_text_content(&mut writer, text, path)?;
                            writer
                                .write_event(Event::End(e))
                                .map_err(|er| write_io_err(er, path))?;
                            state = Some(CopyState::SkippingRest {
                                nested_p: 0,
                                run_open: false,
                            });
                        } else {
                            *depth = depth.saturating_sub(1);
                        }
                    }
                    Some(CopyState::SkippingRest { nested_p, run_open }) => {
                        if name == "w:p" {
                            if *nested_p > 0 {
                                *nested_p -= 1;
                            } else {
                                if *run_open {
                                    writer
                                        .write_event(Event::End(BytesStart::new("w:r").to_end()))
                                        .map_err(|er| write_io_err(er, path))?;
                                }
                                writer
                                    .write_event(Event::End(e))
                                    .map_err(|er| write_io_err(er, path))?;
                                state = None;
                            }
                        }
                    }
                }
            }
            other => {
                // Text, CData, comments, declarations, PIs, refs...
                match &state {
                    None => {
                        writer
                            .write_event(other.borrow())
                            .map_err(|er| write_io_err(er, path))?;
                    }
                    Some(CopyState::Verbatim { .. } | CopyState::Copying { .. }) => {
                        writer
                            .write_event(other.borrow())
                            .map_err(|er| write_io_err(er, path))?;
                    }
                    _ => {}
                }
            }
        }
    }

    if para_index != paragraphs.len() {
        return Err(malformed("paragraph count changed during rewrite"));
    }
    Ok(writer.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::path::PathBuf;
    use zip::write::SimpleFileOptions;
    use zip::{ZipArchive, ZipWriter};

    const SENTINEL: &[u8] = b"SENTINEL\x00\xff\x10-do-not-change";

    const DOCUMENT_XML: &str = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n",
        "<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">",
        "<w:body>",
        // 0: Heading1
        "<w:p><w:pPr><w:pStyle w:val=\"Heading1\"/></w:pPr>",
        "<w:r><w:t>My Title</w:t></w:r></w:p>",
        // 1: two+ runs, first run bold, split word, entity ref
        "<w:p><w:r><w:rPr><w:b/></w:rPr><w:t>Hel</w:t></w:r>",
        "<w:r><w:t>lo &amp; wo</w:t></w:r><w:r><w:t>rld</w:t></w:r></w:p>",
        // 2: empty paragraph
        "<w:p/>",
        // 3: table cell paragraph
        "<w:tbl><w:tr><w:tc><w:p><w:r><w:t>Cell text</w:t></w:r></w:p></w:tc></w:tr></w:tbl>",
        // 4: br + tab inside a run
        "<w:p><w:r><w:t>Line1</w:t><w:br/><w:t>Line2</w:t><w:tab/><w:t>Tabbed</w:t></w:r></w:p>",
        // 5: Heading 2 (spaced style spelling)
        "<w:p><w:pPr><w:pStyle w:val=\"Heading 2\"/></w:pPr>",
        "<w:r><w:t>Sub Heading</w:t></w:r></w:p>",
        "</w:body></w:document>",
    );

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "folder-docx-test-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_zip(path: &Path, document_xml: Option<&str>) {
        let file = std::fs::File::create(path).unwrap();
        let mut zip = ZipWriter::new(file);
        zip.start_file("[Content_Types].xml", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"<Types/>").unwrap();
        if let Some(xml) = document_xml {
            zip.start_file("word/document.xml", SimpleFileOptions::default())
                .unwrap();
            zip.write_all(xml.as_bytes()).unwrap();
        }
        zip.start_file("sentinel.bin", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(SENTINEL).unwrap();
        zip.finish().unwrap();
    }

    fn fixture(label: &str) -> (PathBuf, PathBuf) {
        let dir = temp_dir(label);
        let path = dir.join("fixture.docx");
        write_zip(&path, Some(DOCUMENT_XML));
        (dir, path)
    }

    fn read_entry(path: &Path, name: &str) -> Vec<u8> {
        let file = std::fs::File::open(path).unwrap();
        let mut archive = ZipArchive::new(file).unwrap();
        let mut entry = archive.by_name(name).unwrap();
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf).unwrap();
        buf
    }

    #[test]
    fn load_collects_paragraphs_headings_tables_runs_and_br() {
        let (dir, path) = fixture("load");
        let doc = load_docx(&path).unwrap();
        assert_eq!(doc.paragraphs.len(), 6);

        assert_eq!(doc.paragraphs[0].text, "My Title");
        assert_eq!(doc.paragraphs[0].heading_level, Some(1));
        assert!(!doc.paragraphs[0].in_table);

        // Runs concatenated, &amp; resolved to &
        assert_eq!(doc.paragraphs[1].text, "Hello & world");
        assert_eq!(doc.paragraphs[1].heading_level, None);
        assert!(!doc.paragraphs[1].in_table);

        assert_eq!(doc.paragraphs[2].text, "");
        assert_eq!(doc.paragraphs[2].heading_level, None);

        assert_eq!(doc.paragraphs[3].text, "Cell text");
        assert!(doc.paragraphs[3].in_table);

        assert_eq!(doc.paragraphs[4].text, "Line1\nLine2\tTabbed");

        assert_eq!(doc.paragraphs[5].text, "Sub Heading");
        assert_eq!(doc.paragraphs[5].heading_level, Some(2));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_round_trip_preserves_other_entries_and_first_run_formatting() {
        let (dir, path) = fixture("save");
        let mut doc = load_docx(&path).unwrap();
        doc.paragraphs[0].text = "New Title".to_string();
        doc.paragraphs[1].text = "Bold & <new> text".to_string();
        doc.paragraphs[2].text = "Was empty".to_string();
        doc.paragraphs[3].text = "Edited cell".to_string();
        doc.paragraphs[4].text = "  lead line1\nline2\tTabbed end  ".to_string();
        doc.paragraphs[5].text = "Edited sub".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();

        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs.len(), 6);
        assert_eq!(reloaded.paragraphs[0].text, "New Title");
        assert_eq!(reloaded.paragraphs[0].heading_level, Some(1));
        assert_eq!(reloaded.paragraphs[1].text, "Bold & <new> text");
        assert_eq!(reloaded.paragraphs[2].text, "Was empty");
        assert_eq!(reloaded.paragraphs[3].text, "Edited cell");
        assert!(reloaded.paragraphs[3].in_table);
        assert_eq!(
            reloaded.paragraphs[4].text,
            "  lead line1\nline2\tTabbed end  "
        );
        assert_eq!(reloaded.paragraphs[5].text, "Edited sub");
        assert_eq!(reloaded.paragraphs[5].heading_level, Some(2));

        // Sentinel non-document entry bytes unchanged.
        assert_eq!(read_entry(&path, "sentinel.bin"), SENTINEL);

        // First-run bold marker still present; edited two-run text collapsed,
        // so the second-run fragment is gone; newline emitted via w:br and
        // leading/trailing spaces protected with xml:space="preserve".
        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(xml.contains("<w:b/>"), "first run <w:b/> lost: {xml}");
        assert!(
            !xml.contains("lo &amp; wo"),
            "un-collapsed second run remains: {xml}"
        );
        assert!(xml.contains("<w:br"), "newline not emitted as w:br: {xml}");
        assert!(
            xml.contains("xml:space=\"preserve\""),
            "xml:space preserve missing: {xml}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_count_mismatch_errors_and_leaves_file_unchanged() {
        let (dir, path) = fixture("mismatch");
        let before = std::fs::read(&path).unwrap();
        let mut doc = load_docx(&path).unwrap();
        doc.paragraphs.pop();
        let err = save_docx(&path, &doc.paragraphs).unwrap_err();
        assert!(err.contains("paragraph"), "unexpected error: {err}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_document_xml_and_not_a_zip_error_without_panic() {
        let dir = temp_dir("bad");

        let missing = dir.join("missing.docx");
        write_zip(&missing, None);
        let err = load_docx(&missing)
            .err()
            .expect("missing document.xml must error");
        assert!(
            err.contains("word/document.xml"),
            "missing-document error should name the entry: {err}"
        );
        assert!(save_docx(&missing, &[]).is_err());

        let notzip = dir.join("notzip.docx");
        std::fs::write(&notzip, b"this is not a zip archive").unwrap();
        assert!(load_docx(&notzip).is_err());
        assert!(save_docx(&notzip, &[]).is_err());

        // Malformed document.xml inside a valid zip.
        let badxml = dir.join("badxml.docx");
        write_zip(&badxml, Some("<w:document><w:body><w:p><w:r>"));
        assert!(load_docx(&badxml).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn title_style_is_not_a_heading() {
        let dir = temp_dir("title");
        let path = dir.join("title.docx");
        write_zip(
            &path,
            Some(concat!(
                "<w:document xmlns:w=\"urn:x\"><w:body>",
                "<w:p><w:pPr><w:pStyle w:val=\"Title\"/></w:pPr>",
                "<w:r><w:t>Big Title</w:t></w:r></w:p>",
                "</w:body></w:document>",
            )),
        );
        let doc = load_docx(&path).unwrap();
        assert_eq!(doc.paragraphs.len(), 1);
        assert_eq!(doc.paragraphs[0].text, "Big Title");
        assert_eq!(doc.paragraphs[0].heading_level, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_textbox_paragraph_folds_into_outer_paragraph() {
        let dir = temp_dir("nested");
        let path = dir.join("nested.docx");
        write_zip(
            &path,
            Some(concat!(
                "<w:document xmlns:w=\"urn:x\"><w:body>",
                "<w:p><w:r><w:t>Outer </w:t>",
                "<w:txbxContent><w:p><w:r><w:t>Inner</w:t></w:r></w:p></w:txbxContent>",
                "</w:r><w:r><w:t> tail</w:t></w:r></w:p>",
                "<w:p><w:r><w:t>Other</w:t></w:r></w:p>",
                "</w:body></w:document>",
            )),
        );
        let mut doc = load_docx(&path).unwrap();
        // Inner textbox paragraph is not its own entry; its text folds in.
        assert_eq!(doc.paragraphs.len(), 2);
        assert_eq!(doc.paragraphs[0].text, "Outer Inner tail");
        assert_eq!(doc.paragraphs[1].text, "Other");

        // Editing a different paragraph must save successfully.
        doc.paragraphs[1].text = "Other edited".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs.len(), 2);
        assert_eq!(reloaded.paragraphs[1].text, "Other edited");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_preserves_original_file_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, path) = fixture("perms");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let mut doc = load_docx(&path).unwrap();
        doc.paragraphs[0].text = "Perms kept".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unchanged_paragraph_keeps_inner_formatting_when_sibling_edited() {
        let dir = temp_dir("verbatim");
        let path = dir.join("verbatim.docx");
        write_zip(
            &path,
            Some(concat!(
                "<w:document xmlns:w=\"urn:x\"><w:body>",
                "<w:p><w:r><w:t>Plain </w:t></w:r>",
                "<w:r><w:rPr><w:b/></w:rPr><w:t>boldtail</w:t></w:r></w:p>",
                "<w:p><w:r><w:t>To edit</w:t></w:r></w:p>",
                "</w:body></w:document>",
            )),
        );
        let mut doc = load_docx(&path).unwrap();
        assert_eq!(doc.paragraphs.len(), 2);
        doc.paragraphs[1].text = "Edited B".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "Plain boldtail");
        assert_eq!(reloaded.paragraphs[1].text, "Edited B");
        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(
            xml.contains("<w:r><w:rPr><w:b/></w:rPr><w:t>boldtail</w:t></w:r>"),
            "unchanged paragraph's second-run bold markup lost: {xml}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_rejects_xml_invalid_control_characters() {
        let (dir, path) = fixture("control");
        let before = std::fs::read(&path).unwrap();
        let mut doc = load_docx(&path).unwrap();
        doc.paragraphs[1].text = "bad\u{b}text".to_string();
        let err = save_docx(&path, &doc.paragraphs).unwrap_err();
        assert!(err.contains("XML"), "unexpected error: {err}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
