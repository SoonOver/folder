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
//!
//! Formatting (`bold`/`italic`/`underline`/`font_name`/`font_size_pt`) is
//! derived on load from the FIRST `w:r` descendant of the paragraph in
//! document order (including runs inside hyperlink/nested content — first
//! encountered wins, even if that run sits inside a nested textbox
//! paragraph of the outermost paragraph). On save, a paragraph counts as
//! changed if its text or any formatting field differs from the parsed
//! original; for changed paragraphs the five run properties are applied
//! wholesale from the model (a model `None`/false removes the corresponding
//! original markup), while other `w:rPr` children are preserved.

use std::io::{Read, Write};
use std::path::Path;

use quick_xml::events::{BytesStart, BytesText, Event};
use quick_xml::reader::Reader;
use quick_xml::writer::Writer;
use quick_xml::XmlVersion;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum DocxAlignment {
    #[default]
    Left,
    Center,
    Right,
    Justify,
}

/// One outermost `w:p` paragraph. Paragraphs nested inside another
/// paragraph (e.g. textbox content) are folded into the enclosing
/// paragraph's `text` and never appear as separate entries.
#[derive(Clone, PartialEq, Debug)]
pub struct DocxParagraph {
    pub text: String,
    pub heading_level: Option<u8>,
    pub in_table: bool,
    /// Raw `w:pStyle/@w:val`, e.g. `"Heading1"`, `"Normal"`.
    pub style_id: Option<String>,
    /// From the first run's `w:rPr`.
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    /// First run `w:rFonts` `@w:ascii` (first non-empty of ascii/hAnsi).
    pub font_name: Option<String>,
    /// First run `w:sz/@w:val` half-points / 2.0.
    pub font_size_pt: Option<f32>,
    /// `w:pPr/w:jc`: both maps to Justify; absent/other maps to Left.
    pub alignment: DocxAlignment,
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

/// Save edited paragraphs in place. `heading_level`/`in_table` are
/// ignored on save (the original structure is preserved); the formatting
/// fields are applied to changed paragraphs (see module docs). `\r` and `\r\n`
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

fn attr_val(e: &BytesStart, name: &str) -> Option<String> {
    match e.try_get_attribute(name) {
        Ok(Some(attr)) => match attr.normalized_value(XmlVersion::Implicit1_0) {
            Ok(v) => Some(v.into_owned()),
            Err(_) => Some(attr.value.into_owned()),
        },
        _ => None,
    }
}

fn alignment_from_val(val: &str) -> DocxAlignment {
    match val {
        "center" => DocxAlignment::Center,
        "right" => DocxAlignment::Right,
        "both" => DocxAlignment::Justify,
        _ => DocxAlignment::Left,
    }
}

fn alignment_to_val(alignment: DocxAlignment) -> &'static str {
    match alignment {
        DocxAlignment::Left => "left",
        DocxAlignment::Center => "center",
        DocxAlignment::Right => "right",
        DocxAlignment::Justify => "both",
    }
}

/// `w:b`/`w:i` toggle: absent `@w:val` is true; false-ish values are off.
fn toggle_is_on(e: &BytesStart) -> bool {
    match style_attr(e) {
        None => true,
        Some(v) => !matches!(v.as_str(), "false" | "0" | "off" | "none"),
    }
}

fn underline_is_on(e: &BytesStart) -> bool {
    match style_attr(e) {
        None => true,
        Some(v) => v != "none",
    }
}

fn font_name_from_rfonts(e: &BytesStart) -> Option<String> {
    for name in ["w:ascii", "w:hAnsi"] {
        if let Some(v) = attr_val(e, name) {
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

fn font_size_from_sz(e: &BytesStart) -> Option<f32> {
    style_attr(e)?.parse::<f32>().ok().map(|hp| hp / 2.0)
}

struct ParaBuilder {
    text: String,
    heading_level: Option<u8>,
    in_table: bool,
    in_text: usize,
    style_id: Option<String>,
    alignment: DocxAlignment,
    bold: bool,
    italic: bool,
    underline: bool,
    font_name: Option<String>,
    font_size_pt: Option<f32>,
    first_run_seen: bool,
    in_first_run: bool,
    /// `w:r` nesting depth inside the first run (textbox runs can nest).
    first_run_r_depth: usize,
    first_rpr_seen: bool,
    in_first_rpr: bool,
}

impl ParaBuilder {
    fn new(in_table: bool) -> Self {
        Self {
            text: String::new(),
            heading_level: None,
            in_table,
            in_text: 0,
            style_id: None,
            alignment: DocxAlignment::Left,
            bold: false,
            italic: false,
            underline: false,
            font_name: None,
            font_size_pt: None,
            first_run_seen: false,
            in_first_run: false,
            first_run_r_depth: 0,
            first_rpr_seen: false,
            in_first_rpr: false,
        }
    }

    fn into_paragraph(self) -> DocxParagraph {
        DocxParagraph {
            text: self.text,
            heading_level: self.heading_level,
            in_table: self.in_table,
            style_id: self.style_id,
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            font_name: self.font_name,
            font_size_pt: self.font_size_pt,
            alignment: self.alignment,
        }
    }

    /// Record a direct child of the first run's `w:rPr`.
    fn apply_rpr_child(&mut self, name: &str, e: &BytesStart) {
        match name {
            "w:b" => self.bold = toggle_is_on(e),
            "w:i" => self.italic = toggle_is_on(e),
            "w:u" => self.underline = underline_is_on(e),
            "w:rFonts" => self.font_name = font_name_from_rfonts(e),
            "w:sz" => self.font_size_pt = font_size_from_sz(e),
            _ => {}
        }
    }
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
                            stack.push(ParaBuilder::new(table_depth > 0));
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
                                        para.style_id = Some(val);
                                    }
                                }
                            }
                        }
                    }
                    "w:jc" => {
                        if p_depth == 1 {
                            if let Some(para) = stack.last_mut() {
                                let n = elements.len();
                                if n >= 2 && elements[n - 1] == "w:pPr" && elements[n - 2] == "w:p"
                                {
                                    if let Some(val) = style_attr(&e) {
                                        para.alignment = alignment_from_val(&val);
                                    }
                                }
                            }
                        }
                    }
                    "w:r" => {
                        if let Some(para) = stack.last_mut() {
                            if !para.first_run_seen {
                                para.first_run_seen = true;
                                para.in_first_run = true;
                                para.first_run_r_depth = 1;
                            } else if para.in_first_run {
                                para.first_run_r_depth += 1;
                            }
                        }
                    }
                    "w:rPr" => {
                        if let Some(para) = stack.last_mut() {
                            if para.in_first_run
                                && para.first_run_r_depth == 1
                                && !para.first_rpr_seen
                            {
                                para.first_rpr_seen = true;
                                para.in_first_rpr = true;
                            }
                        }
                    }
                    "w:b" | "w:i" | "w:u" | "w:rFonts" | "w:sz" => {
                        if let Some(para) = stack.last_mut() {
                            if para.in_first_rpr {
                                para.apply_rpr_child(&name, &e);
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
                            paragraphs.push(ParaBuilder::new(table_depth > 0).into_paragraph());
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
                                        para.style_id = Some(val);
                                    }
                                }
                            }
                        }
                    }
                    "w:jc" => {
                        if p_depth == 1 {
                            if let Some(para) = stack.last_mut() {
                                let n = elements.len();
                                if n >= 2 && elements[n - 1] == "w:pPr" && elements[n - 2] == "w:p"
                                {
                                    if let Some(val) = style_attr(&e) {
                                        para.alignment = alignment_from_val(&val);
                                    }
                                }
                            }
                        }
                    }
                    "w:r" => {
                        if let Some(para) = stack.last_mut() {
                            if !para.first_run_seen {
                                para.first_run_seen = true;
                            }
                        }
                    }
                    "w:rPr" => {
                        if let Some(para) = stack.last_mut() {
                            if para.in_first_run && para.first_run_r_depth == 1 {
                                para.first_rpr_seen = true;
                            }
                        }
                    }
                    "w:b" | "w:i" | "w:u" | "w:rFonts" | "w:sz" => {
                        if let Some(para) = stack.last_mut() {
                            if para.in_first_rpr {
                                para.apply_rpr_child(&name, &e);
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
                    "w:rPr" => {
                        if let Some(para) = stack.last_mut() {
                            para.in_first_rpr = false;
                        }
                    }
                    "w:r" => {
                        if let Some(para) = stack.last_mut() {
                            if para.in_first_run {
                                para.first_run_r_depth = para.first_run_r_depth.saturating_sub(1);
                                if para.first_run_r_depth == 0 {
                                    para.in_first_run = false;
                                    para.in_first_rpr = false;
                                }
                            }
                        }
                    }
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
                            paragraphs.push(para.into_paragraph());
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
    /// Copying `w:pPr` with style/jc adjustments. `skip_depth` > 0 while
    /// dropping a removed `w:pStyle` subtree; `jc_seen` records whether a
    /// `w:jc` was already written (insert one on close if needed).
    CopyingPPr {
        depth: usize,
        skip_depth: usize,
        jc_seen: bool,
    },
    /// Copying the first run's `w:rPr`, dropping the five modelled
    /// properties (re-inserted from the model on close); other children
    /// pass through untouched.
    CopyingRPr { depth: usize, skip_depth: usize },
    /// Inside a paragraph, before its first `<w:r>`.
    BeforeFirstRun { ppr_seen: bool },
    /// Inside the first `<w:r>`, looking for its w:rPr.
    InFirstRun { depth: usize },
    /// First run located; skipping everything until the paragraph ends.
    /// `run_open` is true while a replacement `<w:r>` still needs closing.
    SkippingRest { nested_p: usize, run_open: bool },
}

fn para_changed(edited: &DocxParagraph, orig: &DocxParagraph) -> bool {
    edited.text != orig.text
        || edited.bold != orig.bold
        || edited.italic != orig.italic
        || edited.underline != orig.underline
        || edited.font_name != orig.font_name
        || edited.font_size_pt != orig.font_size_pt
        || edited.alignment != orig.alignment
        || edited.style_id != orig.style_id
}

fn needs_rpr_insert(p: &DocxParagraph) -> bool {
    p.bold
        || p.italic
        || p.underline
        || p.font_name.as_deref().is_some_and(|s| !s.is_empty())
        || p.font_size_pt.is_some_and(|pt| pt > 0.0)
}

fn empty_with_val<'a>(name: &'static str, val: &'a str) -> BytesStart<'a> {
    let mut e = BytesStart::new(name);
    e.push_attribute(("w:val", val));
    e
}

/// Emit the modelled run-property elements (b/i/u/rFonts/sz/szCs) that
/// belong inside a `w:rPr`. Callers strip any originals first (wholesale
/// application for changed paragraphs; see module docs).
fn emit_rpr_model_elements(
    writer: &mut Writer<Vec<u8>>,
    p: &DocxParagraph,
    path: &Path,
) -> Result<(), String> {
    let write_empty = |writer: &mut Writer<Vec<u8>>, e: BytesStart<'_>| {
        writer
            .write_event(Event::Empty(e))
            .map_err(|er| write_io_err(er, path))
    };
    if p.bold {
        write_empty(writer, BytesStart::new("w:b"))?;
    }
    if p.italic {
        write_empty(writer, BytesStart::new("w:i"))?;
    }
    if p.underline {
        write_empty(writer, empty_with_val("w:u", "single"))?;
    }
    if let Some(name) = p.font_name.as_deref().filter(|s| !s.is_empty()) {
        let mut e = BytesStart::new("w:rFonts");
        e.push_attribute(("w:ascii", name));
        e.push_attribute(("w:hAnsi", name));
        write_empty(writer, e)?;
    }
    if let Some(pt) = p.font_size_pt.filter(|pt| *pt > 0.0) {
        let val = format!("{}", (f64::from(pt) * 2.0).round() as i64);
        write_empty(writer, empty_with_val("w:sz", &val))?;
        write_empty(writer, empty_with_val("w:szCs", &val))?;
    }
    Ok(())
}

fn emit_rpr_element(
    writer: &mut Writer<Vec<u8>>,
    p: &DocxParagraph,
    path: &Path,
) -> Result<(), String> {
    writer
        .write_event(Event::Start(BytesStart::new("w:rPr")))
        .map_err(|e| write_io_err(e, path))?;
    emit_rpr_model_elements(writer, p, path)?;
    writer
        .write_event(Event::End(BytesStart::new("w:rPr").to_end()))
        .map_err(|e| write_io_err(e, path))?;
    Ok(())
}

/// A synthesized `<w:r>` carrying the edited text and, when the model
/// needs any run formatting inserted, a leading `w:rPr`.
fn emit_replacement_run(
    writer: &mut Writer<Vec<u8>>,
    p: &DocxParagraph,
    path: &Path,
) -> Result<(), String> {
    writer
        .write_event(Event::Start(BytesStart::new("w:r")))
        .map_err(|e| write_io_err(e, path))?;
    if needs_rpr_insert(p) {
        emit_rpr_element(writer, p, path)?;
    }
    emit_text_content(writer, &p.text, path)?;
    writer
        .write_event(Event::End(BytesStart::new("w:r").to_end()))
        .map_err(|e| write_io_err(e, path))?;
    Ok(())
}

/// Create a `w:pPr` containing only the changed style/alignment parts.
fn emit_created_ppr(
    writer: &mut Writer<Vec<u8>>,
    edited: &DocxParagraph,
    orig: &DocxParagraph,
    path: &Path,
) -> Result<(), String> {
    writer
        .write_event(Event::Start(BytesStart::new("w:pPr")))
        .map_err(|e| write_io_err(e, path))?;
    if edited.style_id != orig.style_id {
        if let Some(s) = edited.style_id.as_deref() {
            writer
                .write_event(Event::Empty(empty_with_val("w:pStyle", s)))
                .map_err(|e| write_io_err(e, path))?;
        }
    }
    if edited.alignment != orig.alignment {
        writer
            .write_event(Event::Empty(empty_with_val(
                "w:jc",
                alignment_to_val(edited.alignment),
            )))
            .map_err(|e| write_io_err(e, path))?;
    }
    writer
        .write_event(Event::End(BytesStart::new("w:pPr").to_end()))
        .map_err(|e| write_io_err(e, path))?;
    Ok(())
}

fn ppr_change_needed(edited: &DocxParagraph, orig: &DocxParagraph) -> bool {
    edited.style_id != orig.style_id || edited.alignment != orig.alignment
}

fn transform_document_xml(
    xml: &str,
    paragraphs: &[DocxParagraph],
    original: &[DocxParagraph],
    path: &Path,
) -> Result<Vec<u8>, String> {
    // A paragraph whose edited text AND formatting equal the original is
    // copied through verbatim (unlike a changed paragraph, which collapses
    // to its first run with modelled formatting applied). Both vectors
    // were validated to the same length in `save_docx` against the
    // pre-parsed original.
    let is_unchanged = |idx: usize| -> bool {
        match (paragraphs.get(idx), original.get(idx)) {
            (Some(edited), Some(orig)) => !para_changed(edited, orig),
            _ => false,
        }
    };
    // Run properties stripped from a changed paragraph's first-run rPr
    // and re-inserted from the model (other rPr children preserved).
    const STRIPPED_RPR: [&str; 6] = ["w:b", "w:i", "w:u", "w:rFonts", "w:sz", "w:szCs"];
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
                                CopyState::BeforeFirstRun { ppr_seen: false }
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
                    Some(CopyState::CopyingPPr {
                        depth,
                        skip_depth,
                        jc_seen,
                    }) => {
                        if *skip_depth > 0 {
                            *skip_depth += 1;
                            *depth += 1;
                        } else if name == "w:pStyle"
                            && paragraphs
                                .get(para_index - 1)
                                .zip(original.get(para_index - 1))
                                .is_some_and(|(ed, orig)| {
                                    ed.style_id != orig.style_id && ed.style_id.is_none()
                                })
                        {
                            // Style removal: drop the whole pStyle subtree.
                            *skip_depth = 1;
                            *depth += 1;
                        } else {
                            if name == "w:jc" {
                                *jc_seen = true;
                            }
                            let style_diff = paragraphs
                                .get(para_index - 1)
                                .zip(original.get(para_index - 1))
                                .is_some_and(|(ed, orig)| ed.style_id != orig.style_id);
                            let align_diff = paragraphs
                                .get(para_index - 1)
                                .zip(original.get(para_index - 1))
                                .is_some_and(|(ed, orig)| ed.alignment != orig.alignment);
                            if name == "w:pStyle" && style_diff {
                                let s = paragraphs
                                    .get(para_index - 1)
                                    .and_then(|ed| ed.style_id.as_deref())
                                    .unwrap_or("");
                                writer
                                    .write_event(Event::Start(empty_with_val("w:pStyle", s)))
                                    .map_err(|er| write_io_err(er, path))?;
                            } else if name == "w:jc" && align_diff {
                                let v = paragraphs
                                    .get(para_index - 1)
                                    .map(|ed| alignment_to_val(ed.alignment))
                                    .unwrap_or("left");
                                writer
                                    .write_event(Event::Start(empty_with_val("w:jc", v)))
                                    .map_err(|er| write_io_err(er, path))?;
                            } else {
                                writer
                                    .write_event(Event::Start(e))
                                    .map_err(|er| write_io_err(er, path))?;
                            }
                            *depth += 1;
                        }
                    }
                    Some(CopyState::CopyingRPr { depth, skip_depth }) => {
                        if *skip_depth > 0 {
                            *skip_depth += 1;
                            *depth += 1;
                        } else if STRIPPED_RPR.contains(&name.as_str()) {
                            *skip_depth = 1;
                            *depth += 1;
                        } else {
                            writer
                                .write_event(Event::Start(e))
                                .map_err(|er| write_io_err(er, path))?;
                            *depth += 1;
                        }
                    }
                    Some(CopyState::BeforeFirstRun { .. }) => {
                        if name == "w:pPr" {
                            writer
                                .write_event(Event::Start(e))
                                .map_err(|er| write_io_err(er, path))?;
                            // Insert a new pStyle as first child of pPr when
                            // the original had none (style_id None on load).
                            let insert_style = paragraphs
                                .get(para_index - 1)
                                .zip(original.get(para_index - 1))
                                .is_some_and(|(ed, orig)| {
                                    ed.style_id != orig.style_id
                                        && orig.style_id.is_none()
                                        && ed.style_id.is_some()
                                });
                            if insert_style {
                                let s = paragraphs
                                    .get(para_index - 1)
                                    .and_then(|ed| ed.style_id.as_deref())
                                    .unwrap_or("");
                                writer
                                    .write_event(Event::Empty(empty_with_val("w:pStyle", s)))
                                    .map_err(|er| write_io_err(er, path))?;
                            }
                            state = Some(CopyState::CopyingPPr {
                                depth: 1,
                                skip_depth: 0,
                                jc_seen: false,
                            });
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
                            state = Some(CopyState::CopyingRPr {
                                depth: 1,
                                skip_depth: 0,
                            });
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
                            let edited = paragraphs.get(para_index);
                            let orig = original.get(para_index);
                            writer
                                .write_event(Event::Start(e.clone()))
                                .map_err(|er| write_io_err(er, path))?;
                            if let (Some(ed), Some(orig)) = (edited, orig) {
                                if ppr_change_needed(ed, orig) {
                                    emit_created_ppr(&mut writer, ed, orig, path)?;
                                }
                                if !ed.text.is_empty() || needs_rpr_insert(ed) {
                                    emit_replacement_run(&mut writer, ed, path)?;
                                }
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
                    Some(CopyState::Verbatim { .. }) => {
                        writer
                            .write_event(Event::Empty(e))
                            .map_err(|er| write_io_err(er, path))?;
                    }
                    Some(CopyState::CopyingPPr {
                        skip_depth,
                        jc_seen,
                        ..
                    }) => {
                        if *skip_depth > 0 {
                            // inside a removed pStyle subtree: drop
                        } else if name == "w:pStyle"
                            && paragraphs
                                .get(para_index - 1)
                                .zip(original.get(para_index - 1))
                                .is_some_and(|(ed, orig)| {
                                    ed.style_id != orig.style_id && ed.style_id.is_none()
                                })
                        {
                            // style removal: drop empty pStyle
                        } else if name == "w:jc" {
                            *jc_seen = true;
                            let align_diff = paragraphs
                                .get(para_index - 1)
                                .zip(original.get(para_index - 1))
                                .is_some_and(|(ed, orig)| ed.alignment != orig.alignment);
                            if align_diff {
                                let v = paragraphs
                                    .get(para_index - 1)
                                    .map(|ed| alignment_to_val(ed.alignment))
                                    .unwrap_or("left");
                                writer
                                    .write_event(Event::Empty(empty_with_val("w:jc", v)))
                                    .map_err(|er| write_io_err(er, path))?;
                            } else {
                                writer
                                    .write_event(Event::Empty(e))
                                    .map_err(|er| write_io_err(er, path))?;
                            }
                        } else if name == "w:pStyle"
                            && paragraphs
                                .get(para_index - 1)
                                .zip(original.get(para_index - 1))
                                .is_some_and(|(ed, orig)| ed.style_id != orig.style_id)
                        {
                            let s = paragraphs
                                .get(para_index - 1)
                                .and_then(|ed| ed.style_id.as_deref())
                                .unwrap_or("");
                            writer
                                .write_event(Event::Empty(empty_with_val("w:pStyle", s)))
                                .map_err(|er| write_io_err(er, path))?;
                        } else {
                            writer
                                .write_event(Event::Empty(e))
                                .map_err(|er| write_io_err(er, path))?;
                        }
                    }
                    Some(CopyState::CopyingRPr { skip_depth, .. }) => {
                        if *skip_depth == 0 && !STRIPPED_RPR.contains(&name.as_str()) {
                            writer
                                .write_event(Event::Empty(e))
                                .map_err(|er| write_io_err(er, path))?;
                        }
                    }
                    Some(CopyState::BeforeFirstRun { ppr_seen }) => {
                        if name == "w:pPr" {
                            *ppr_seen = true;
                            let needs = paragraphs
                                .get(para_index - 1)
                                .zip(original.get(para_index - 1))
                                .is_some_and(|(ed, orig)| ppr_change_needed(ed, orig));
                            if needs {
                                // Expand <w:pPr/> to hold inserted children.
                                writer
                                    .write_event(Event::Start(e.clone()))
                                    .map_err(|er| write_io_err(er, path))?;
                                let ed = paragraphs.get(para_index - 1);
                                let orig = original.get(para_index - 1);
                                if let (Some(ed), Some(orig)) = (ed, orig) {
                                    if ed.style_id != orig.style_id {
                                        if let Some(s) = ed.style_id.as_deref() {
                                            writer
                                                .write_event(Event::Empty(empty_with_val(
                                                    "w:pStyle", s,
                                                )))
                                                .map_err(|er| write_io_err(er, path))?;
                                        }
                                    }
                                    if ed.alignment != orig.alignment {
                                        writer
                                            .write_event(Event::Empty(empty_with_val(
                                                "w:jc",
                                                alignment_to_val(ed.alignment),
                                            )))
                                            .map_err(|er| write_io_err(er, path))?;
                                    }
                                }
                                writer
                                    .write_event(Event::End(e.to_end()))
                                    .map_err(|er| write_io_err(er, path))?;
                            } else {
                                writer
                                    .write_event(Event::Empty(e))
                                    .map_err(|er| write_io_err(er, path))?;
                            }
                        } else if name == "w:r" {
                            // First run is empty: emit the replacement run.
                            if let Some(ed) = paragraphs.get(para_index - 1) {
                                emit_replacement_run(&mut writer, ed, path)?;
                            }
                            state = Some(CopyState::SkippingRest {
                                nested_p: 0,
                                run_open: false,
                            });
                        }
                    }
                    Some(CopyState::InFirstRun { .. }) => {
                        if name == "w:rPr" {
                            // Expand <w:rPr/> so modelled formatting fits.
                            writer
                                .write_event(Event::Start(e.clone()))
                                .map_err(|er| write_io_err(er, path))?;
                            if let Some(ed) = paragraphs.get(para_index - 1) {
                                emit_rpr_model_elements(&mut writer, ed, path)?;
                            }
                            writer
                                .write_event(Event::End(e.to_end()))
                                .map_err(|er| write_io_err(er, path))?;
                            if let Some(ed) = paragraphs.get(para_index - 1) {
                                let text = ed.text.clone();
                                emit_text_content(&mut writer, &text, path)?;
                            }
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
                    Some(CopyState::CopyingPPr {
                        depth,
                        skip_depth,
                        jc_seen,
                    }) => {
                        if *skip_depth > 0 {
                            *skip_depth -= 1;
                            *depth = depth.saturating_sub(1);
                        } else if name == "w:pPr" && *depth == 1 {
                            // Append jc as last child of pPr if none seen
                            // (Word tolerance acceptable; see task notes).
                            let align_diff = paragraphs
                                .get(para_index - 1)
                                .zip(original.get(para_index - 1))
                                .is_some_and(|(ed, orig)| ed.alignment != orig.alignment);
                            if align_diff && !*jc_seen {
                                let v = paragraphs
                                    .get(para_index - 1)
                                    .map(|ed| alignment_to_val(ed.alignment))
                                    .unwrap_or("left");
                                writer
                                    .write_event(Event::Empty(empty_with_val("w:jc", v)))
                                    .map_err(|er| write_io_err(er, path))?;
                            }
                            writer
                                .write_event(Event::End(e))
                                .map_err(|er| write_io_err(er, path))?;
                            state = Some(CopyState::BeforeFirstRun { ppr_seen: true });
                        } else {
                            writer
                                .write_event(Event::End(e))
                                .map_err(|er| write_io_err(er, path))?;
                            *depth = depth.saturating_sub(1);
                        }
                    }
                    Some(CopyState::CopyingRPr { depth, skip_depth }) => {
                        if *skip_depth > 0 {
                            *skip_depth -= 1;
                            *depth = depth.saturating_sub(1);
                        } else if name == "w:rPr" && *depth == 1 {
                            if let Some(ed) = paragraphs.get(para_index - 1) {
                                emit_rpr_model_elements(&mut writer, ed, path)?;
                            }
                            writer
                                .write_event(Event::End(e))
                                .map_err(|er| write_io_err(er, path))?;
                            state = Some(CopyState::SkippingRest {
                                nested_p: 0,
                                run_open: true,
                            });
                            if let Some(ed) = paragraphs.get(para_index - 1) {
                                let text = ed.text.clone();
                                emit_text_content(&mut writer, &text, path)?;
                            }
                        } else {
                            writer
                                .write_event(Event::End(e))
                                .map_err(|er| write_io_err(er, path))?;
                            *depth = depth.saturating_sub(1);
                        }
                    }
                    Some(CopyState::BeforeFirstRun { ppr_seen }) => {
                        if name == "w:p" {
                            let ed = paragraphs.get(para_index - 1);
                            let orig = original.get(para_index - 1);
                            if !*ppr_seen {
                                if let (Some(ed), Some(orig)) = (ed, orig) {
                                    if ppr_change_needed(ed, orig) {
                                        emit_created_ppr(&mut writer, ed, orig, path)?;
                                    }
                                }
                            }
                            if let Some(ed) = ed {
                                emit_replacement_run(&mut writer, ed, path)?;
                            }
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
                            if let Some(ed) = paragraphs.get(para_index - 1) {
                                emit_replacement_run(&mut writer, ed, path)?;
                            }
                            writer
                                .write_event(Event::End(e))
                                .map_err(|er| write_io_err(er, path))?;
                            state = None;
                        } else if name == "w:r" && *depth == 1 {
                            // First run had no rPr: create one as its first
                            // (output) child if formatting needs inserting,
                            // then emit content inside the run.
                            if let Some(ed) = paragraphs.get(para_index - 1) {
                                if needs_rpr_insert(ed) {
                                    emit_rpr_element(&mut writer, ed, path)?;
                                }
                                let text = ed.text.clone();
                                emit_text_content(&mut writer, &text, path)?;
                            }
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
                    Some(CopyState::Verbatim { .. }) => {
                        writer
                            .write_event(other.borrow())
                            .map_err(|er| write_io_err(er, path))?;
                    }
                    Some(
                        CopyState::CopyingPPr { skip_depth, .. }
                        | CopyState::CopyingRPr { skip_depth, .. },
                    ) if *skip_depth == 0 => {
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
    fn load_derives_paragraph_formatting_from_first_run_and_ppr() {
        let dir = temp_dir("fmtload");
        let path = dir.join("fmtload.docx");
        write_zip(
            &path,
            Some(concat!(
                "<w:document xmlns:w=\"urn:x\"><w:body>",
                "<w:p><w:pPr><w:pStyle w:val=\"Heading1\"/><w:jc w:val=\"center\"/></w:pPr>",
                "<w:r><w:rPr><w:b/><w:i w:val=\"false\"/><w:u w:val=\"single\"/>",
                "<w:rFonts w:ascii=\"Consolas\" w:hAnsi=\"Consolas\"/>",
                "<w:sz w:val=\"28\"/><w:szCs w:val=\"28\"/></w:rPr><w:t>Formatted</w:t></w:r>",
                "<w:r><w:t> tail</w:t></w:r></w:p>",
                "<w:p><w:r><w:t>Plain</w:t></w:r></w:p>",
                "</w:body></w:document>",
            )),
        );
        let doc = load_docx(&path).unwrap();
        assert_eq!(doc.paragraphs.len(), 2);
        let p = &doc.paragraphs[0];
        assert_eq!(p.style_id.as_deref(), Some("Heading1"));
        assert_eq!(p.alignment, DocxAlignment::Center);
        assert!(p.bold);
        assert!(!p.italic);
        assert!(p.underline);
        assert_eq!(p.font_name.as_deref(), Some("Consolas"));
        assert_eq!(p.font_size_pt, Some(14.0));
        assert_eq!(p.heading_level, Some(1));
        // No pPr/rPr: documented defaults.
        let q = &doc.paragraphs[1];
        assert_eq!(q.style_id, None);
        assert_eq!(q.alignment, DocxAlignment::Left);
        assert!(!q.bold && !q.italic && !q.underline);
        assert_eq!(q.font_name, None);
        assert_eq!(q.font_size_pt, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_formatting_round_trip_fmt_only_change_not_verbatim() {
        let dir = temp_dir("fmtsave");
        let path = dir.join("fmtsave.docx");
        write_zip(
            &path,
            Some(concat!(
                "<w:document xmlns:w=\"urn:x\"><w:body>",
                "<w:p><w:r><w:t>Plain </w:t></w:r>",
                "<w:r><w:rPr><w:b/></w:rPr><w:t>boldtail</w:t></w:r></w:p>",
                "<w:p><w:pPr><w:pStyle w:val=\"Heading1\"/><w:jc w:val=\"center\"/></w:pPr>",
                "<w:r><w:rPr><w:b/><w:color w:val=\"FF0000\"/></w:rPr><w:t>To format</w:t></w:r>",
                "<w:r><w:t> second</w:t></w:r></w:p>",
                "</w:body></w:document>",
            )),
        );
        let mut doc = load_docx(&path).unwrap();
        assert_eq!(doc.paragraphs.len(), 2);
        assert!(doc.paragraphs[1].bold);
        assert_eq!(doc.paragraphs[1].alignment, DocxAlignment::Center);
        // Format-only mutation of paragraph 1 (text untouched).
        doc.paragraphs[1].bold = false;
        doc.paragraphs[1].italic = true;
        doc.paragraphs[1].underline = true;
        doc.paragraphs[1].font_name = Some("Arial".to_string());
        doc.paragraphs[1].font_size_pt = Some(16.0);
        doc.paragraphs[1].alignment = DocxAlignment::Right;
        doc.paragraphs[1].style_id = Some("Heading2".to_string());
        save_docx(&path, &doc.paragraphs).unwrap();

        let reloaded = load_docx(&path).unwrap();
        let p = &reloaded.paragraphs[1];
        assert_eq!(p.text, "To format second");
        assert!(!p.bold);
        assert!(p.italic);
        assert!(p.underline);
        assert_eq!(p.font_name.as_deref(), Some("Arial"));
        assert_eq!(p.font_size_pt, Some(16.0));
        assert_eq!(p.alignment, DocxAlignment::Right);
        assert_eq!(p.style_id.as_deref(), Some("Heading2"));
        assert_eq!(p.heading_level, Some(2));

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        // Unchanged sibling paragraph is verbatim, second-run markup intact.
        assert!(
            xml.contains("<w:r><w:rPr><w:b/></w:rPr><w:t>boldtail</w:t></w:r>"),
            "unchanged sibling lost verbatim second-run markup: {xml}"
        );
        // Changed paragraph collapsed and its formatting applied; other
        // rPr children (color) preserved.
        assert!(
            !xml.contains("<w:t> second</w:t>"),
            "changed paragraph was not collapsed (verbatim leak): {xml}"
        );
        assert!(
            xml.contains("<w:color w:val=\"FF0000\"/>"),
            "color lost: {xml}"
        );
        assert!(
            xml.contains("w:val=\"32\""),
            "sz 32pt-halfpoints missing: {xml}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_style_removal_clears_heading_on_reload() {
        let (dir, path) = fixture("stylerm");
        let mut doc = load_docx(&path).unwrap();
        assert_eq!(doc.paragraphs[0].heading_level, Some(1));
        doc.paragraphs[0].style_id = None;
        save_docx(&path, &doc.paragraphs).unwrap();
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "My Title");
        assert_eq!(reloaded.paragraphs[0].style_id, None);
        assert_eq!(reloaded.paragraphs[0].heading_level, None);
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
