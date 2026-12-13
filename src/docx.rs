//! DOCX (Word) in-place paragraph reader/editor.
//!
//! Paragraphs are read from (and edited directly in) the original package's
//! `word/document.xml`; every other zip entry is preserved unchanged. An
//! unchanged paragraph is copied through verbatim, events untouched.
//!
//! Run-level preservation for changed paragraphs (localized edit
//! mapping, based on the edited text `new` vs the original text `old`):
//! the longest common character prefix/suffix between `old` and `new`
//! (suffix shrunk so prefix+suffix never overlap) delimits the old
//! middle segment that actually changed. Runs fully before the prefix
//! or fully after the suffix pass through verbatim. Runs overlapping
//! the old middle are rebuilt around the new middle segment: the first
//! overlapped run keeps its head fragment (chars before the prefix),
//! the last keeps its tail fragment (chars after the old middle), runs
//! in between are emptied but keep their element and `w:rPr`. A pure
//! insertion (empty old middle) lands in exactly one run — at the
//! paragraph start the first run, at the end the last run, at a run
//! boundary the following run, otherwise the run containing the point
//! (splitting its `w:t` there) — so pure append/prepend fall out as
//! the end/start subcases. Joining (merging into a boundary `w:t`)
//! happens only when that `w:t` is at the run's textual boundary — no
//! `w:t`/`w:br`/`w:cr`/`w:tab` after it (append) or before it besides
//! the `w:rPr` (prepend). Otherwise (e.g. a run ending
//! `<w:t>a</w:t><w:br/>`, appending "b") the segmented chunk is inserted
//! as new `w:t`/`w:br`/`w:tab` content at the run end (append) or
//! immediately after the `w:rPr` (prepend), so text never lands on the
//! wrong side of an existing break. `\n`/`\t`/`\r` in inserted text are
//! segmented into `w:br`/`w:tab` elements. A format-only edit
//! (`new == old`) keeps every run verbatim. An empty original text
//! keeps the historical synthesized-run/append behavior. Text living
//! outside any run (unmappable spans) takes the collapse fallback:
//! the first run is rebuilt with the full new text, other runs are
//! emptied, and text-bearing events outside runs (bare `w:t` text,
//! `w:br`/`w:cr`/`w:tab`) are neutralized so reload yields exactly
//! the new text. Limitation: inside a
//! *rebuilt* (overlapped) run the content is re-emitted as
//! head/new-middle/tail text and non-`w:rPr` non-text children are
//! dropped (the historical collapse convention), so an overlapped
//! run's internal `w:br`/`w:tab` structure is re-segmented from the
//! plain head/tail strings rather than preserved event-for-event;
//! untouched runs are never rebuilt. Formatting from the model always
//! targets the FIRST run's `w:rPr` (whole-paragraph formatting = first
//! run); later runs keep their own formatting, which the derived model
//! does not represent.
//!
//! Inserted modelled elements (`w:rFonts`/`w:b`/`w:i`/`w:sz`/`w:szCs`/
//! `w:u` in `w:rPr`; `w:pStyle`/`w:jc` in `w:pPr`) are emitted at their
//! ECMA-376 CT_RPr/CT_PPr schema positions relative to preserved
//! siblings (unknown preserved tags rank after all known ones and keep
//! their relative order; preserved elements are never reordered). On a
//! changed paragraph all existing `w:pStyle` elements are removed before
//! a new one is inserted (including a valueless `<w:pStyle/>`, which
//! parses as `style_id: None`), and duplicate `w:pStyle` elements are
//! collapsed to at most one.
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

/// Maximum DOCX file size accepted by [`load_docx`] (256 MiB), checked
/// via metadata before the zip is opened, so a huge or sparse file is
/// rejected without parsing anything. Generous enough for real
/// documents while bounding the parse. Note this caps the on-disk file
/// size only: a small-but-dense zip whose inflated `document.xml` is
/// huge can still expand well past this when read.
pub(crate) const MAX_DOCX_BYTES: u64 = 256 * 1024 * 1024;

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

/// Load every outermost paragraph in document order.
///
/// Files over [`MAX_DOCX_BYTES`] are rejected with a "too large" error
/// before the package is opened. The save path is deliberately not
/// gated here: `save_docx` re-reads via `read_document_xml` directly.
pub fn load_docx(path: &Path) -> Result<DocxDocument, String> {
    check_file_size(path, MAX_DOCX_BYTES, "DOCX")?;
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

// ---- Schema-ordered emission + run-preserving edits -----------------------
//
// Rank tables follow ECMA-376 CT_RPr / CT_PPr child sequences. Inserted
// modelled elements are placed before the first preserved sibling with a
// strictly higher rank. Unknown (unlisted) preserved tags are treated as
// rank 500: inserted known elements land before unknowns, unknowns keep
// their relative order among themselves, and preserved untouched elements
// are never reordered.

const UNKNOWN_RANK: usize = 500;

const RPR_ORDER: &[&str] = &[
    "rStyle",
    "rFonts",
    "b",
    "bCs",
    "i",
    "iCs",
    "caps",
    "smallCaps",
    "strike",
    "dstrike",
    "outline",
    "shadow",
    "emboss",
    "imprint",
    "noProof",
    "snapToGrid",
    "vanish",
    "webHidden",
    "color",
    "spacing",
    "w",
    "kern",
    "position",
    "sz",
    "szCs",
    "highlight",
    "u",
    "effect",
    "bdr",
    "shd",
    "fitText",
    "vertAlign",
    "rtl",
    "cs",
    "em",
    "lang",
    "eastAsiaLayout",
    "specVanish",
    "oMath",
];

const PPR_ORDER: &[&str] = &[
    "pStyle",
    "keepNext",
    "keepLines",
    "pageBreakBefore",
    "framePr",
    "widowControl",
    "numPr",
    "suppressLineNumbers",
    "pBdr",
    "shd",
    "tabs",
    "suppressAutoHyphens",
    "kinsoku",
    "wordWrap",
    "overflowPunct",
    "topLinePunct",
    "autoSpaceDE",
    "autoSpaceDN",
    "bidi",
    "adjustRightInd",
    "snapToGrid",
    "spacing",
    "ind",
    "contextualSpacing",
    "mirrorIndents",
    "suppressOverlap",
    "jc",
    "textDirection",
    "textAlignment",
    "textboxTightWrap",
    "outlineLvl",
    "divId",
    "cnfStyle",
    "rPr",
    "sectPr",
    "pPrChange",
];

fn local_name(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

fn rpr_rank(name: &str) -> usize {
    RPR_ORDER
        .iter()
        .position(|&n| n == local_name(name))
        .unwrap_or(UNKNOWN_RANK)
}

fn ppr_rank(name: &str) -> usize {
    PPR_ORDER
        .iter()
        .position(|&n| n == local_name(name))
        .unwrap_or(UNKNOWN_RANK)
}

#[derive(Clone, PartialEq)]
enum EvKind {
    Start,
    Empty,
    End,
    Other,
}

/// One buffered XML event with its verbatim serialization.
#[derive(Clone)]
struct Ev {
    kind: EvKind,
    name: String,
    attrs: Vec<(String, String)>,
    raw: Vec<u8>,
}

fn serialize_event(event: &Event<'_>) -> Vec<u8> {
    let mut w = Writer::new(Vec::<u8>::new());
    let _ = w.write_event(event.borrow());
    w.into_inner()
}

fn attrs_of(e: &BytesStart<'_>) -> Vec<(String, String)> {
    e.attributes()
        .flatten()
        .map(|a| {
            let k = a.key.as_ref().to_string();
            let v = a
                .normalized_value(XmlVersion::Implicit1_0)
                .map(|c| c.into_owned())
                .unwrap_or_else(|_| a.value.to_string());
            (k, v)
        })
        .collect()
}

fn ev_from_event(event: &Event<'_>) -> Ev {
    let raw = serialize_event(event);
    match event {
        Event::Start(e) => Ev {
            kind: EvKind::Start,
            name: e.name().as_ref().to_string(),
            attrs: attrs_of(e),
            raw,
        },
        Event::Empty(e) => Ev {
            kind: EvKind::Empty,
            name: e.name().as_ref().to_string(),
            attrs: attrs_of(e),
            raw,
        },
        Event::End(e) => Ev {
            kind: EvKind::End,
            name: e.name().as_ref().to_string(),
            attrs: Vec::new(),
            raw,
        },
        _ => Ev {
            kind: EvKind::Other,
            name: String::new(),
            attrs: Vec::new(),
            raw,
        },
    }
}

fn gen_start(name: &str, attrs: &[(String, String)]) -> Ev {
    let mut e = BytesStart::new(name);
    for (k, v) in attrs {
        e.push_attribute((k.as_str(), v.as_str()));
    }
    Ev {
        kind: EvKind::Start,
        name: name.to_string(),
        attrs: attrs.to_vec(),
        raw: serialize_event(&Event::Start(e)),
    }
}

fn gen_empty(name: &str, attrs: &[(&str, &str)]) -> Ev {
    let mut e = BytesStart::new(name);
    for &(k, v) in attrs {
        e.push_attribute((k, v));
    }
    Ev {
        kind: EvKind::Empty,
        name: name.to_string(),
        attrs: attrs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        raw: serialize_event(&Event::Empty(e)),
    }
}

fn gen_end(name: &str) -> Ev {
    Ev {
        kind: EvKind::End,
        name: name.to_string(),
        attrs: Vec::new(),
        raw: serialize_event(&Event::End(BytesStart::new(name).to_end())),
    }
}

fn gen_text(s: &str) -> Ev {
    Ev {
        kind: EvKind::Other,
        name: String::new(),
        attrs: Vec::new(),
        raw: serialize_event(&Event::Text(BytesText::new(s))),
    }
}

fn with_preserve(ev: Ev) -> Ev {
    if ev.attrs.iter().any(|(k, _)| k == "xml:space") {
        return ev;
    }
    let mut attrs = ev.attrs.clone();
    attrs.push(("xml:space".to_string(), "preserve".to_string()));
    gen_start(&ev.name.clone(), &attrs)
}

#[derive(Clone)]
enum Tok {
    Plain(String),
    Br,
    Tab,
}

fn tokenize(text: &str) -> Vec<Tok> {
    let mut toks: Vec<Tok> = Vec::new();
    let mut plain = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => {
                if !plain.is_empty() {
                    toks.push(Tok::Plain(std::mem::take(&mut plain)));
                }
                toks.push(Tok::Br);
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                if !plain.is_empty() {
                    toks.push(Tok::Plain(std::mem::take(&mut plain)));
                }
                toks.push(Tok::Br);
            }
            '\t' => {
                if !plain.is_empty() {
                    toks.push(Tok::Plain(std::mem::take(&mut plain)));
                }
                toks.push(Tok::Tab);
            }
            _ => plain.push(c),
        }
    }
    if !plain.is_empty() {
        toks.push(Tok::Plain(plain));
    }
    toks
}

fn segment_evs(tokens: &[Tok]) -> Vec<Ev> {
    let mut out: Vec<Ev> = Vec::new();
    for tok in tokens {
        match tok {
            Tok::Plain(s) => {
                if s.is_empty() {
                    continue;
                }
                let mut attrs: Vec<(String, String)> = Vec::new();
                if s.starts_with(' ') || s.ends_with(' ') {
                    attrs.push(("xml:space".to_string(), "preserve".to_string()));
                }
                out.push(gen_start("w:t", &attrs));
                out.push(gen_text(s));
                out.push(gen_end("w:t"));
            }
            Tok::Br => out.push(gen_empty("w:br", &[])),
            Tok::Tab => out.push(gen_empty("w:tab", &[])),
        }
    }
    out
}

fn text_evs(text: &str) -> Vec<Ev> {
    segment_evs(&tokenize(text))
}

/// Modelled `w:rPr` children in ECMA rank order (rFonts, b, i, sz, szCs, u).
fn modelled_rpr_evs(p: &DocxParagraph) -> Vec<(String, Ev)> {
    let mut out: Vec<(String, Ev)> = Vec::new();
    if let Some(name) = p.font_name.as_deref().filter(|s| !s.is_empty()) {
        out.push((
            "w:rFonts".to_string(),
            gen_empty("w:rFonts", &[("w:ascii", name), ("w:hAnsi", name)]),
        ));
    }
    if p.bold {
        out.push(("w:b".to_string(), gen_empty("w:b", &[])));
    }
    if p.italic {
        out.push(("w:i".to_string(), gen_empty("w:i", &[])));
    }
    if let Some(pt) = p.font_size_pt.filter(|pt| *pt > 0.0) {
        let val = format!("{}", (f64::from(pt) * 2.0).round() as i64);
        out.push(("w:sz".to_string(), gen_empty("w:sz", &[("w:val", &val)])));
        out.push((
            "w:szCs".to_string(),
            gen_empty("w:szCs", &[("w:val", &val)]),
        ));
    }
    if p.underline {
        out.push(("w:u".to_string(), gen_empty("w:u", &[("w:val", "single")])));
    }
    out
}

fn build_rpr_element_evs(p: &DocxParagraph) -> Vec<Ev> {
    let mut out = vec![gen_start("w:rPr", &[])];
    for (_, ev) in modelled_rpr_evs(p) {
        out.push(ev);
    }
    out.push(gen_end("w:rPr"));
    out
}

/// A synthesized `<w:r>` carrying the edited text (and model rPr if needed).
fn build_run_evs(p: &DocxParagraph) -> Vec<Ev> {
    let mut out = vec![gen_start("w:r", &[])];
    if needs_rpr_insert(p) {
        out.extend(build_rpr_element_evs(p));
    }
    out.extend(text_evs(&p.text));
    out.push(gen_end("w:r"));
    out
}

#[derive(Clone)]
enum Item {
    Elem {
        name: String,
        evs: Vec<Ev>,
    },
    /// Non-element event (text, comment, ...) between elements.
    Trivia(Ev),
}

/// Inclusive index of the end event matching the start at `start`.
fn span_end(evs: &[Ev], start: usize) -> usize {
    let mut depth = 0usize;
    for (i, ev) in evs.iter().enumerate().skip(start) {
        match ev.kind {
            EvKind::Start => depth += 1,
            EvKind::End => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
    }
    evs.len() - 1
}

fn parse_items(evs: &[Ev]) -> Vec<Item> {
    let mut items: Vec<Item> = Vec::new();
    let mut i = 0;
    while i < evs.len() {
        match evs[i].kind {
            EvKind::Start => {
                let end = span_end(evs, i);
                items.push(Item::Elem {
                    name: evs[i].name.clone(),
                    evs: evs[i..=end].to_vec(),
                });
                i = end + 1;
            }
            EvKind::Empty => {
                items.push(Item::Elem {
                    name: evs[i].name.clone(),
                    evs: vec![evs[i].clone()],
                });
                i += 1;
            }
            _ => {
                items.push(Item::Trivia(evs[i].clone()));
                i += 1;
            }
        }
    }
    items
}

fn flatten_items(items: Vec<Item>) -> Vec<Ev> {
    let mut out: Vec<Ev> = Vec::new();
    for item in items {
        match item {
            Item::Elem { evs, .. } => out.extend(evs),
            Item::Trivia(ev) => out.push(ev),
        }
    }
    out
}

fn insert_modelled(items: &mut Vec<Item>, name: &str, ev: Ev, rank: fn(&str) -> usize) {
    let mine = rank(name);
    let position = items
        .iter()
        .position(|it| matches!(it, Item::Elem { name: n, .. } if rank(n) > mine))
        .unwrap_or(items.len());
    items.insert(
        position,
        Item::Elem {
            name: name.to_string(),
            evs: vec![ev],
        },
    );
}

fn transform_rpr_items(mut items: Vec<Item>, p: &DocxParagraph) -> Vec<Item> {
    const STRIPPED: [&str; 6] = ["w:b", "w:i", "w:u", "w:rFonts", "w:sz", "w:szCs"];
    items.retain(|it| !matches!(it, Item::Elem { name, .. } if STRIPPED.contains(&name.as_str())));
    for (name, ev) in modelled_rpr_evs(p) {
        insert_modelled(&mut items, &name, ev, rpr_rank);
    }
    items
}

fn transform_ppr_items(
    mut items: Vec<Item>,
    edited: &DocxParagraph,
    orig: &DocxParagraph,
) -> Vec<Item> {
    let style_diff = edited.style_id != orig.style_id;
    let align_diff = edited.alignment != orig.alignment;
    if style_diff {
        // Remove ALL existing pStyle elements (covers the valueless
        // `<w:pStyle/>` case, which parses as style_id None but exists).
        items.retain(|it| !matches!(it, Item::Elem { name, .. } if name == "w:pStyle"));
        if let Some(s) = edited.style_id.as_deref() {
            insert_modelled(
                &mut items,
                "w:pStyle",
                gen_empty("w:pStyle", &[("w:val", s)]),
                ppr_rank,
            );
        }
    } else {
        // Style unchanged: still collapse duplicate pStyle elements on a
        // changed paragraph to at most one. Keep the element the parser
        // would derive the style from: the last one carrying @w:val,
        // else the first pStyle element.
        let pstyle_idx: Vec<usize> = items
            .iter()
            .enumerate()
            .filter_map(|(i, it)| match it {
                Item::Elem { name, .. } if name == "w:pStyle" => Some(i),
                _ => None,
            })
            .collect();
        if pstyle_idx.len() > 1 {
            let chosen = pstyle_idx
                .iter()
                .rposition(|&i| match &items[i] {
                    Item::Elem { evs, .. } => evs[0].attrs.iter().any(|(k, _)| k == "w:val"),
                    _ => false,
                })
                .unwrap_or(0);
            let mut counter = 0usize;
            items.retain(|it| {
                if matches!(it, Item::Elem { name, .. } if name == "w:pStyle") {
                    let keep = counter == chosen;
                    counter += 1;
                    keep
                } else {
                    true
                }
            });
        }
    }
    if align_diff {
        items.retain(|it| !matches!(it, Item::Elem { name, .. } if name == "w:jc"));
        insert_modelled(
            &mut items,
            "w:jc",
            gen_empty("w:jc", &[("w:val", alignment_to_val(edited.alignment))]),
            ppr_rank,
        );
    }
    items
}

fn ppr_change_needed(edited: &DocxParagraph, orig: &DocxParagraph) -> bool {
    edited.style_id != orig.style_id || edited.alignment != orig.alignment
}

/// Apply the pPr transform to the top-level item list of a paragraph,
/// creating/expanding the pPr element where needed.
fn transform_ppr_in_items(
    mut items: Vec<Item>,
    edited: &DocxParagraph,
    orig: &DocxParagraph,
) -> Vec<Item> {
    let ppr_pos = items
        .iter()
        .position(|it| matches!(it, Item::Elem { name, .. } if name == "w:pPr"));
    match ppr_pos {
        Some(idx) => {
            let (name, evs) = match items.remove(idx) {
                Item::Elem { name, evs } => (name, evs),
                Item::Trivia(_) => unreachable!(),
            };
            let new_evs = if evs.len() == 1 {
                // Empty <w:pPr/>: expand only if something is inserted.
                let inner = flatten_items(transform_ppr_items(Vec::new(), edited, orig));
                if inner.is_empty() {
                    evs
                } else {
                    let mut v = vec![gen_start("w:pPr", &evs[0].attrs)];
                    v.extend(inner);
                    v.push(gen_end("w:pPr"));
                    v
                }
            } else {
                let inner = flatten_items(transform_ppr_items(
                    parse_items(&evs[1..evs.len() - 1]),
                    edited,
                    orig,
                ));
                let mut v = vec![evs[0].clone()];
                v.extend(inner);
                v.push(evs[evs.len() - 1].clone());
                v
            };
            items.insert(idx, Item::Elem { name, evs: new_evs });
            items
        }
        None => {
            if ppr_change_needed(edited, orig) {
                let mut v = vec![gen_start("w:pPr", &[])];
                v.extend(flatten_items(transform_ppr_items(Vec::new(), edited, orig)));
                v.push(gen_end("w:pPr"));
                items.insert(
                    0,
                    Item::Elem {
                        name: "w:pPr".to_string(),
                        evs: v,
                    },
                );
            }
            items
        }
    }
}

fn find_run_span(evs: &[Ev]) -> Option<(usize, usize)> {
    evs.iter()
        .position(|ev| ev.name == "w:r" && matches!(ev.kind, EvKind::Start | EvKind::Empty))
        .map(|i| {
            if evs[i].kind == EvKind::Empty {
                (i, i)
            } else {
                (i, span_end(evs, i))
            }
        })
}

fn find_last_run_span(evs: &[Ev]) -> Option<(usize, usize)> {
    evs.iter()
        .rposition(|ev| ev.name == "w:r" && matches!(ev.kind, EvKind::Start | EvKind::Empty))
        .map(|i| {
            if evs[i].kind == EvKind::Empty {
                (i, i)
            } else {
                (i, span_end(evs, i))
            }
        })
}

/// Spans of `w:t` elements (start, end inclusive, is_empty) inside a run.
fn find_ts_in_run(evs: &[Ev], run: (usize, usize)) -> Vec<(usize, usize, bool)> {
    let mut out: Vec<(usize, usize, bool)> = Vec::new();
    let mut i = run.0 + 1;
    while i < run.1 {
        let ev = &evs[i];
        if ev.name == "w:t" && matches!(ev.kind, EvKind::Start | EvKind::Empty) {
            if ev.kind == EvKind::Empty {
                out.push((i, i, true));
                i += 1;
            } else {
                let end = span_end(evs, i);
                out.push((i, end, false));
                i = end + 1;
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Transform the first run's rPr inside a run's events (run start..end),
/// expanding an empty run / empty rPr and creating an rPr when the model
/// needs one. Run content other than rPr is untouched.
fn transform_first_run_rpr(run_evs: Vec<Ev>, edited: &DocxParagraph) -> Vec<Ev> {
    if run_evs.len() == 1 {
        // Empty <w:r/>.
        let mut out = vec![gen_start("w:r", &run_evs[0].attrs)];
        if needs_rpr_insert(edited) {
            out.extend(build_rpr_element_evs(edited));
        }
        out.push(gen_end("w:r"));
        return out;
    }
    let mut items = parse_items(&run_evs[1..run_evs.len() - 1]);
    let rpr_pos = items
        .iter()
        .position(|it| matches!(it, Item::Elem { name, .. } if name == "w:rPr"));
    match rpr_pos {
        Some(idx) => {
            if let Item::Elem { evs, .. } = &items[idx] {
                let new_evs = if evs.len() == 1 {
                    let inner = flatten_items(transform_rpr_items(Vec::new(), edited));
                    if inner.is_empty() {
                        vec![evs[0].clone()]
                    } else {
                        let mut v = vec![gen_start("w:rPr", &evs[0].attrs)];
                        v.extend(inner);
                        v.push(gen_end("w:rPr"));
                        v
                    }
                } else {
                    let inner = flatten_items(transform_rpr_items(
                        parse_items(&evs[1..evs.len() - 1]),
                        edited,
                    ));
                    let mut v = vec![evs[0].clone()];
                    v.extend(inner);
                    v.push(evs[evs.len() - 1].clone());
                    v
                };
                if let Item::Elem { evs: slot, .. } = &mut items[idx] {
                    *slot = new_evs;
                }
            }
        }
        None => {
            if needs_rpr_insert(edited) {
                items.insert(
                    0,
                    Item::Elem {
                        name: "w:rPr".to_string(),
                        evs: build_rpr_element_evs(edited),
                    },
                );
            }
        }
    }
    let mut out = vec![run_evs[0].clone()];
    out.extend(flatten_items(items));
    out.push(run_evs[run_evs.len() - 1].clone());
    out
}

/// Whether a `w:t` span already carries text content.
fn wt_has_content(evs: &[Ev], start: usize, end: usize) -> bool {
    if end <= start + 1 {
        return false;
    }
    evs[start + 1..end]
        .iter()
        .any(|e| e.kind == EvKind::Other && !e.raw.is_empty())
}

/// Text-bearing run content for boundary purposes (mirrors the loader,
/// which derives `\n`/`\t` from `w:br`/`w:cr`/`w:tab` and text from `w:t`).
fn is_text_bearing(name: &str) -> bool {
    matches!(name, "w:t" | "w:br" | "w:cr" | "w:tab")
}

/// Append may JOIN the last `w:t` only when it is the final text-bearing
/// element before `</w:r>` (non-text content after it is fine). Otherwise
/// (e.g. the run ends `<w:t>a</w:t><w:br/>`) joining would put appended
/// text on the wrong side of the break.
fn append_at_text_boundary(inner: &[Ev], span: (usize, usize), ts_end: usize) -> bool {
    if ts_end + 1 >= span.1 {
        return true;
    }
    inner[ts_end + 1..span.1]
        .iter()
        .all(|ev| !(matches!(ev.kind, EvKind::Start | EvKind::Empty) && is_text_bearing(&ev.name)))
}

/// Prepend may JOIN the first `w:t` only when it is the first text-bearing
/// element of the run after an optional `w:rPr` (only non-text content
/// before it is fine). Otherwise (e.g. the run starts `<w:br/><w:t>abc</w:t>`)
/// joining would put prepended text on the wrong side of the break.
fn prepend_at_text_boundary(inner: &[Ev], span: (usize, usize), ts_start: usize) -> bool {
    let mut i = span.0 + 1;
    while i < ts_start {
        let ev = &inner[i];
        if ev.name == "w:rPr" && matches!(ev.kind, EvKind::Start | EvKind::Empty) {
            if ev.kind == EvKind::Start {
                i = span_end(inner, i) + 1;
            } else {
                i += 1;
            }
            continue;
        }
        if matches!(ev.kind, EvKind::Start | EvKind::Empty) && is_text_bearing(&ev.name) {
            return false;
        }
        i += 1;
    }
    true
}

/// Index just after the run's direct `w:rPr` child (or right after the run
/// start when there is none). Guards the empty-inner case so no slicing
/// arithmetic can panic on an empty run.
fn after_rpr_pos(inner: &[Ev], span: (usize, usize)) -> usize {
    let pos = span.0 + 1;
    if span.1 <= pos {
        return pos;
    }
    let mut cursor = pos;
    for item in parse_items(&inner[pos..span.1]) {
        match &item {
            Item::Trivia(_) => cursor += 1,
            Item::Elem { name, evs } if name == "w:rPr" => return cursor + evs.len(),
            Item::Elem { .. } => return cursor,
        }
    }
    cursor
}

fn apply_append(inner: &mut Vec<Ev>, suffix: &str) {
    if let Some(span) = find_last_run_span(inner) {
        apply_append_to_run(inner, span, suffix);
    }
}

/// Append `suffix` to the run at `span_in` (indices into `inner`).
fn apply_append_to_run(inner: &mut Vec<Ev>, span_in: (usize, usize), suffix: &str) {
    let mut span = span_in;
    if span.0 == span.1 {
        // Empty run: expand it (its own formatting is untouched).
        let attrs = inner[span.0].attrs.clone();
        inner.splice(span.0..=span.1, [gen_start("w:r", &attrs), gen_end("w:r")]);
        span = (span.0, span.0 + 1);
    }
    let tokens = tokenize(suffix);
    let ts = find_ts_in_run(inner, span);
    if let Some(&(_, ts_end, _)) = ts.last() {
        if !append_at_text_boundary(inner, span, ts_end) {
            // Last w:t is not at the run's textual boundary (e.g. a
            // trailing w:br/w:tab follows it): insert the whole segmented
            // suffix as new content at the run end instead of joining.
            let seg = segment_evs(&tokens);
            inner.splice(span.1..span.1, seg);
            return;
        }
    }
    if let Some(&(ts_start, ts_end, ts_empty)) = ts.last() {
        // First plain token (if any) joins the existing w:t text.
        let (first_plain, rest): (Option<String>, &[Tok]) = match tokens.first() {
            Some(Tok::Plain(s)) => (Some(s.clone()), &tokens[1..]),
            _ => (None, &tokens[..]),
        };
        let target: Vec<Ev> = if ts_empty {
            match &first_plain {
                Some(s) => {
                    let mut start = gen_start("w:t", &inner[ts_start].attrs);
                    if s.starts_with(' ') || s.ends_with(' ') {
                        start = with_preserve(start);
                    }
                    vec![start, gen_text(s), gen_end("w:t")]
                }
                None => vec![inner[ts_start].clone()],
            }
        } else {
            let mut v: Vec<Ev> = Vec::new();
            let mut start = inner[ts_start].clone();
            if let Some(s) = &first_plain {
                // Preserve needed only if the joined text ends with a
                // space, or (empty existing text) starts with one.
                if s.ends_with(' ')
                    || (s.starts_with(' ') && !wt_has_content(inner, ts_start, ts_end))
                {
                    start = with_preserve(start);
                }
            }
            v.push(start);
            v.extend(inner[ts_start + 1..ts_end].iter().cloned());
            if let Some(s) = &first_plain {
                v.push(gen_text(s));
            }
            v.push(inner[ts_end].clone());
            v
        };
        let mut replacement = target;
        replacement.extend(segment_evs(rest));
        inner.splice(ts_start..=ts_end, replacement);
    } else {
        // No w:t in the last run: create segmented text at its end.
        let seg = segment_evs(&tokens);
        inner.splice(span.1..span.1, seg);
    }
}

/// Prepend `prefix` to the run at `span_in` (indices into `inner`).
fn apply_prepend_to_run(inner: &mut Vec<Ev>, span_in: (usize, usize), prefix: &str) {
    let mut span = span_in;
    if span.0 == span.1 {
        // Empty run: expand it (mirrors apply_append_to_run's empty-run
        // handling) so no code below slices an empty inner range. Via
        // process_paragraph the first-run case is currently unreachable
        // (empty first runs are expanded by transform_first_run_rpr
        // beforehand), but the guard keeps this safe standalone and
        // covers empty non-first target runs.
        let attrs = inner[span.0].attrs.clone();
        inner.splice(span.0..=span.1, [gen_start("w:r", &attrs), gen_end("w:r")]);
        span = (span.0, span.0 + 1);
    }
    let tokens = tokenize(prefix);
    let ts = find_ts_in_run(inner, span);
    if let Some(&(ts_start, _, _)) = ts.first() {
        if !prepend_at_text_boundary(inner, span, ts_start) {
            // First w:t is not at the run's textual start (e.g. a leading
            // w:br/w:tab precedes it): insert the whole segmented prefix
            // as new content immediately after the rPr instead of joining.
            let seg = segment_evs(&tokens);
            let at = after_rpr_pos(inner, span);
            inner.splice(at..at, seg);
            return;
        }
    }
    if let Some(&(ts_start, ts_end, ts_empty)) = ts.first() {
        let (last_plain, before): (Option<String>, &[Tok]) = match tokens.last() {
            Some(Tok::Plain(s)) => (Some(s.clone()), &tokens[..tokens.len() - 1]),
            _ => (None, &tokens[..]),
        };
        let target: Vec<Ev> = if ts_empty {
            match &last_plain {
                Some(s) => {
                    let mut start = gen_start("w:t", &inner[ts_start].attrs);
                    if s.starts_with(' ') || s.ends_with(' ') {
                        start = with_preserve(start);
                    }
                    vec![start, gen_text(s), gen_end("w:t")]
                }
                None => vec![inner[ts_start].clone()],
            }
        } else {
            let mut v: Vec<Ev> = Vec::new();
            let mut start = inner[ts_start].clone();
            if let Some(s) = &last_plain {
                // Preserve needed only if the joined text starts with a
                // space, or (empty existing text) ends with one.
                if s.starts_with(' ')
                    || (s.ends_with(' ') && !wt_has_content(inner, ts_start, ts_end))
                {
                    start = with_preserve(start);
                }
            }
            v.push(start);
            if let Some(s) = &last_plain {
                v.push(gen_text(s));
            }
            v.extend(inner[ts_start + 1..ts_end].iter().cloned());
            v.push(inner[ts_end].clone());
            v
        };
        let mut replacement = segment_evs(before);
        replacement.extend(target);
        inner.splice(ts_start..=ts_end, replacement);
    } else {
        // No w:t in the first run: create segmented text after its rPr
        // (or right after the run start when there is none).
        let at = after_rpr_pos(inner, span);
        let seg = segment_evs(&tokens);
        inner.splice(at..at, seg);
    }
}

/// All run spans (start, end inclusive) in document order, including
/// runs inside hyperlink/textbox wrappers; a run nested inside another
/// run folds into the outer span (mirrors the loader's text folding).
fn find_all_run_spans(evs: &[Ev]) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < evs.len() {
        if evs[i].name == "w:r" && matches!(evs[i].kind, EvKind::Start | EvKind::Empty) {
            let end = if evs[i].kind == EvKind::Empty {
                i
            } else {
                span_end(evs, i)
            };
            out.push((i, end));
            i = end + 1;
        } else {
            i += 1;
        }
    }
    out
}

/// Decode a buffered text event's raw bytes (entities resolved, CDATA
/// unwrapped) to the characters the loader would have derived.
fn decode_ev_text(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    if let Some(rest) = s.strip_prefix("<![CDATA[") {
        if let Some(inner) = rest.strip_suffix("]]>") {
            return inner.to_string();
        }
    }
    match quick_xml::escape::unescape(&s) {
        Ok(v) => v.into_owned(),
        Err(_) => s.into_owned(),
    }
}

/// The paragraph text a run contributes, mirroring the loader:
/// `w:t` text as-is, `w:br`/`w:cr` as `\n`, `w:tab` as `\t`.
fn run_text(evs: &[Ev], span: (usize, usize)) -> String {
    let mut out = String::new();
    let mut in_t = 0usize;
    for ev in &evs[span.0..=span.1] {
        match ev.name.as_str() {
            "w:t" => match ev.kind {
                EvKind::Start => in_t += 1,
                EvKind::End => in_t = in_t.saturating_sub(1),
                _ => {}
            },
            "w:br" | "w:cr" if matches!(ev.kind, EvKind::Start | EvKind::Empty) => out.push('\n'),
            "w:tab" if matches!(ev.kind, EvKind::Start | EvKind::Empty) => out.push('\t'),
            _ if in_t > 0 && ev.kind == EvKind::Other => out.push_str(&decode_ev_text(&ev.raw)),
            _ => {}
        }
    }
    out
}

/// Longest common prefix/suffix lengths (chars) with no overlap:
/// prefix+suffix never exceeds the shorter text.
fn common_prefix_suffix(old: &[char], new: &[char]) -> (usize, usize) {
    let min_len = old.len().min(new.len());
    let mut prefix = 0;
    while prefix < min_len && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < min_len - prefix && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix] {
        suffix += 1;
    }
    (prefix, suffix)
}

/// Rebuild a run as its element + first `w:rPr` (verbatim) + `text`
/// segmented into `w:t`/`w:br`/`w:tab`. Other (non-text) children are
/// dropped — the historical collapse convention for touched runs.
fn rebuild_run_with_text(run_evs: &[Ev], text: &str) -> Vec<Ev> {
    if run_evs.len() == 1 {
        // Empty <w:r/>: expand it.
        let mut out = vec![gen_start("w:r", &run_evs[0].attrs)];
        out.extend(text_evs(text));
        out.push(gen_end("w:r"));
        return out;
    }
    let items = parse_items(&run_evs[1..run_evs.len() - 1]);
    let mut out = vec![run_evs[0].clone()];
    for item in items {
        if matches!(&item, Item::Elem { name, .. } if name == "w:rPr") {
            if let Item::Elem { evs, .. } = item {
                out.extend(evs);
            }
            break;
        }
    }
    out.extend(text_evs(text));
    out.push(run_evs[run_evs.len() - 1].clone());
    out
}

/// Insert `inserted` at char `offset` inside a run: split the `w:t`
/// containing the point (re-emitting it as head+inserted+tail), or
/// splice the segmented insertion between text-bearing elements.
fn apply_insert_into_run(inner: &mut Vec<Ev>, span: (usize, usize), offset: usize, inserted: &str) {
    let ts = find_ts_in_run(inner, span);
    // Offsets are in run-text coordinates: each w:br/w:cr/w:tab between
    // w:t elements counts as 1 char (mirroring run_text / the fallback
    // splice loop below), as does each w:t's text.
    let mut off = 0usize;
    let mut prev_end = span.0;
    let mut infos: Vec<(usize, usize, bool, usize, String)> = Vec::new();
    for &(ts_start, ts_end, ts_empty) in &ts {
        for ev in &inner[prev_end + 1..ts_start] {
            if matches!(ev.kind, EvKind::Start | EvKind::Empty)
                && matches!(ev.name.as_str(), "w:br" | "w:cr" | "w:tab")
            {
                off += 1;
            }
        }
        prev_end = ts_end;
        let content = if ts_empty {
            String::new()
        } else {
            let mut s = String::new();
            for ev in &inner[ts_start + 1..ts_end] {
                if ev.kind == EvKind::Other {
                    s.push_str(&decode_ev_text(&ev.raw));
                }
            }
            s
        };
        let len = content.chars().count();
        infos.push((ts_start, ts_end, ts_empty, off, content));
        off += len;
    }
    for (ts_start, ts_end, ts_empty, start_off, content) in &infos {
        let len = content.chars().count();
        if !ts_empty && offset >= *start_off && offset <= start_off + len {
            let local = offset - start_off;
            let chars: Vec<char> = content.chars().collect();
            let mut combined: String = chars[..local].iter().collect();
            combined.push_str(inserted);
            combined.extend(&chars[local..]);
            inner.splice(*ts_start..=*ts_end, text_evs(&combined));
            return;
        }
    }
    // Insertion point sits between text-bearing elements: splice the
    // segmented text before the first element starting at/after it.
    let seg = segment_evs(&tokenize(inserted));
    let mut off = 0usize;
    let mut i = span.0 + 1;
    while i < span.1 {
        let ev = inner[i].clone();
        if ev.name == "w:rPr" && ev.kind == EvKind::Start {
            i = span_end(inner, i) + 1;
            continue;
        }
        if ev.name == "w:t" && matches!(ev.kind, EvKind::Start | EvKind::Empty) {
            if off >= offset {
                inner.splice(i..i, seg);
                return;
            }
            if ev.kind == EvKind::Empty {
                i += 1;
            } else {
                let end = span_end(inner, i);
                let len: usize = inner[i + 1..end]
                    .iter()
                    .filter(|e| e.kind == EvKind::Other)
                    .map(|e| decode_ev_text(&e.raw).chars().count())
                    .sum();
                off += len;
                i = end + 1;
            }
            continue;
        }
        if matches!(ev.kind, EvKind::Start | EvKind::Empty)
            && matches!(ev.name.as_str(), "w:br" | "w:cr" | "w:tab")
        {
            if off >= offset {
                inner.splice(i..i, seg);
                return;
            }
            off += 1;
        }
        i += 1;
    }
    inner.splice(span.1..span.1, seg);
}

/// Localized edit mapping (see module docs): apply the
/// prefix/suffix-delimited text change to `inner` (paragraph events
/// after the pPr transform and the first run's rPr transform),
/// rebuilding only runs overlapped by the old middle segment.
fn apply_localized_edit(inner: &mut Vec<Ev>, old_text: &str, new_text: &str) {
    let old_chars: Vec<char> = old_text.chars().collect();
    let new_chars: Vec<char> = new_text.chars().collect();
    let (prefix_len, suffix_len) = common_prefix_suffix(&old_chars, &new_chars);
    let old_mid_start = prefix_len;
    let old_mid_end = old_chars.len() - suffix_len;
    let new_mid: String = new_chars[prefix_len..new_chars.len() - suffix_len]
        .iter()
        .collect();

    let spans = find_all_run_spans(inner);
    if spans.is_empty() {
        return;
    }
    let texts: Vec<String> = spans.iter().map(|&s| run_text(inner, s)).collect();
    let starts: Vec<usize> = {
        let mut v = Vec::with_capacity(spans.len());
        let mut acc = 0usize;
        for t in &texts {
            v.push(acc);
            acc += t.chars().count();
        }
        v
    };

    // Collapse fallback: rebuild runs (first carries the full new
    // text, others emptied) AND neutralize text-bearing events
    // OUTSIDE run spans — bare w:t (text emptied) and w:br/w:cr/w:tab
    // (dropped) — because the loader counts those too, leaving them
    // would duplicate outside-run text on reload.
    let collapse_all = |inner: &mut Vec<Ev>| {
        let mut in_run = vec![false; inner.len()];
        for &(s, e) in &spans {
            for slot in &mut in_run[s..=e] {
                *slot = true;
            }
        }
        let span_starts: std::collections::HashMap<usize, usize> = spans
            .iter()
            .enumerate()
            .map(|(idx, &(s, _))| (s, idx))
            .collect();
        let mut out: Vec<Ev> = Vec::with_capacity(inner.len());
        let mut i = 0;
        while i < inner.len() {
            if in_run[i] {
                if let Some(&idx) = span_starts.get(&i) {
                    let e = spans[idx].1;
                    out.extend(rebuild_run_with_text(
                        &inner[i..=e],
                        if idx == 0 { new_text } else { "" },
                    ));
                    i = e + 1;
                    continue;
                }
                i += 1; // unreachable: run interiors consumed above
                continue;
            }
            let ev = &inner[i];
            if ev.name == "w:t" && ev.kind == EvKind::Start {
                let end = span_end(inner, i);
                out.push(ev.clone());
                out.push(gen_end("w:t"));
                i = end + 1;
            } else if ev.name == "w:t" && ev.kind == EvKind::Empty {
                out.push(ev.clone());
                i += 1;
            } else if matches!(ev.name.as_str(), "w:br" | "w:cr" | "w:tab")
                && matches!(ev.kind, EvKind::Start | EvKind::Empty)
            {
                // Drop the break/tab (whole element if Start-form).
                i = if ev.kind == EvKind::Start {
                    span_end(inner, i) + 1
                } else {
                    i + 1
                };
            } else {
                out.push(ev.clone());
                i += 1;
            }
        }
        *inner = out;
    };

    // Text living outside any run (or decoding drift) cannot be mapped
    // run-by-run: collapse to the first run (see collapse_all).
    if starts[spans.len() - 1] + texts[texts.len() - 1].chars().count() != old_chars.len() {
        collapse_all(inner);
        return;
    }

    if old_mid_start == old_mid_end {
        // Pure insertion at prefix_len: land in exactly one run.
        if new_mid.is_empty() {
            return;
        }
        let run_len = |i: usize| texts[i].chars().count();
        let target = if prefix_len == 0 {
            0
        } else if prefix_len == old_chars.len() {
            spans.len() - 1
        } else if let Some(i) = (0..spans.len())
            .find(|&i| starts[i] == prefix_len && starts[i] + run_len(i) > prefix_len)
        {
            i // run boundary: the following run
        } else if let Some(i) = (0..spans.len())
            .find(|&i| starts[i] < prefix_len && prefix_len < starts[i] + run_len(i))
        {
            i // strictly inside a run
        } else {
            spans.len() - 1
        };
        let span = spans[target];
        let k = prefix_len - starts[target];
        if k == 0 {
            apply_prepend_to_run(inner, span, &new_mid);
        } else if k >= run_len(target) {
            apply_append_to_run(inner, span, &new_mid);
        } else {
            apply_insert_into_run(inner, span, k, &new_mid);
        }
        return;
    }

    // Replacement/deletion: rebuild overlapped runs (reverse order so
    // earlier spans stay valid). First keeps its head, last its tail.
    let overlapped: Vec<usize> = (0..spans.len())
        .filter(|&i| starts[i] < old_mid_end && starts[i] + run_len_of(&texts, i) > old_mid_start)
        .collect();
    if overlapped.is_empty() {
        collapse_all(inner);
        return;
    }
    let first = overlapped[0];
    let last = overlapped[overlapped.len() - 1];
    for &i in overlapped.iter().rev() {
        let run_chars: Vec<char> = texts[i].chars().collect();
        let run_end = starts[i] + run_chars.len();
        let mut text_new = String::new();
        if i == first && starts[i] < prefix_len {
            text_new.extend(&run_chars[..prefix_len - starts[i]]);
        }
        if i == first {
            text_new.push_str(&new_mid);
        }
        if i == last && run_end > old_mid_end {
            text_new.extend(&run_chars[old_mid_end - starts[i]..]);
        }
        let span = spans[i];
        let rebuilt = rebuild_run_with_text(&inner[span.0..=span.1], &text_new);
        inner.splice(span.0..=span.1, rebuilt);
    }
}

fn run_len_of(texts: &[String], i: usize) -> usize {
    texts[i].chars().count()
}

fn process_paragraph(buf: Vec<Ev>, edited: &DocxParagraph, orig: &DocxParagraph) -> Vec<u8> {
    let concat = |evs: &[Ev]| -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        for ev in evs {
            out.extend_from_slice(&ev.raw);
        }
        out
    };
    if !para_changed(edited, orig) {
        return concat(&buf);
    }
    if buf.len() == 1 {
        // Empty <w:p/> expanded so the edited text has a home.
        let mut out: Vec<Ev> = vec![gen_start("w:p", &buf[0].attrs)];
        if ppr_change_needed(edited, orig) {
            let mut ppr = vec![gen_start("w:pPr", &[])];
            ppr.extend(flatten_items(transform_ppr_items(Vec::new(), edited, orig)));
            ppr.push(gen_end("w:pPr"));
            out.extend(ppr);
        }
        if !edited.text.is_empty() || needs_rpr_insert(edited) {
            out.extend(build_run_evs(edited));
        }
        out.push(gen_end("w:p"));
        return concat(&out);
    }
    let inner: Vec<Ev> = buf[1..buf.len() - 1].to_vec();

    let new_inner: Vec<Ev> = {
        let items = transform_ppr_in_items(parse_items(&inner), edited, orig);
        let mut inner = flatten_items(items);
        match find_run_span(&inner) {
            Some(span) => {
                let run_evs = inner[span.0..=span.1].to_vec();
                let new_run = transform_first_run_rpr(run_evs, edited);
                inner.splice(span.0..=span.1, new_run);
                if edited.text == orig.text {
                    // Format-only: runs verbatim, rPr/pPr already applied.
                } else if orig.text.is_empty() {
                    // Empty original: historical append behavior (whole
                    // edited text is the suffix into the last run).
                    apply_append(&mut inner, &edited.text);
                } else {
                    apply_localized_edit(&mut inner, &orig.text, &edited.text);
                }
            }
            None => {
                // No runs to preserve: synthesized run as before.
                inner.extend(build_run_evs(edited));
            }
        }
        inner
    };

    let mut out: Vec<u8> = Vec::new();
    out.extend_from_slice(&buf[0].raw);
    for ev in &new_inner {
        out.extend_from_slice(&ev.raw);
    }
    out.extend_from_slice(&buf[buf.len() - 1].raw);
    out
}

fn transform_document_xml(
    xml: &str,
    paragraphs: &[DocxParagraph],
    original: &[DocxParagraph],
    path: &Path,
) -> Result<Vec<u8>, String> {
    let malformed = |detail: &str| {
        format!(
            "malformed XML in {DOCUMENT_ENTRY} of {}: {detail}",
            path.display()
        )
    };
    let mut reader = Reader::from_str(xml);
    let mut out: Vec<u8> = Vec::new();
    let mut para_index: usize = 0;
    let mut buffer: Option<Vec<Ev>> = None;
    let mut p_depth: usize = 0;

    loop {
        let event = reader.read_event().map_err(|e| malformed(&e.to_string()))?;
        if matches!(event, Event::Eof) {
            if buffer.is_some() {
                return Err(malformed("unclosed <w:p>"));
            }
            break;
        }
        let name = match &event {
            Event::Start(e) | Event::Empty(e) => e.name().as_ref().to_string(),
            Event::End(e) => e.name().as_ref().to_string(),
            _ => String::new(),
        };
        let is_p_start = matches!(event, Event::Start(_)) && name == "w:p";
        let is_p_end = matches!(event, Event::End(_)) && name == "w:p";
        let is_p_empty = matches!(event, Event::Empty(_)) && name == "w:p";

        if buffer.is_some() {
            let mut finished = false;
            if let Some(buf) = &mut buffer {
                buf.push(ev_from_event(&event));
                if is_p_start {
                    p_depth += 1;
                } else if is_p_end {
                    p_depth = p_depth.saturating_sub(1);
                    if p_depth == 0 {
                        finished = true;
                    }
                }
            }
            if finished {
                let done = buffer.take().unwrap_or_default();
                match (paragraphs.get(para_index), original.get(para_index)) {
                    (Some(ed), Some(orig)) => {
                        out.extend(process_paragraph(done, ed, orig));
                    }
                    _ => {
                        for ev in &done {
                            out.extend_from_slice(&ev.raw);
                        }
                    }
                }
                para_index += 1;
            }
        } else if is_p_start {
            buffer = Some(vec![ev_from_event(&event)]);
            p_depth = 1;
        } else if is_p_empty {
            let done = vec![ev_from_event(&event)];
            match (paragraphs.get(para_index), original.get(para_index)) {
                (Some(ed), Some(orig)) => {
                    out.extend(process_paragraph(done, ed, orig));
                }
                _ => {
                    for ev in &done {
                        out.extend_from_slice(&ev.raw);
                    }
                }
            }
            para_index += 1;
        } else {
            out.extend(serialize_event(&event));
        }
    }

    if para_index != paragraphs.len() {
        return Err(malformed("paragraph count changed during rewrite"));
    }
    Ok(out)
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
    fn load_oversized_sparse_file_rejected_by_size() {
        let dir = temp_dir("toobigbytes");
        let path = dir.join("big.docx");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_DOCX_BYTES + 1).unwrap();
        drop(file);
        let err = load_docx(&path).err().expect("oversized docx must fail");
        assert!(err.contains("too large"), "unexpected error: {err}");
        assert!(
            err.contains(&MAX_DOCX_BYTES.to_string()),
            "error should name the byte limit: {err}"
        );
        // A missing file still gets the cannot-open error, not a size one.
        let missing = load_docx(&dir.join("nope.docx"))
            .err()
            .expect("missing docx must fail");
        assert!(
            !missing.contains("too large"),
            "unexpected error: {missing}"
        );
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
        // Format-only change: all runs and their texts are preserved, the
        // first run's formatting is applied, and other rPr children
        // (color) are preserved.
        assert!(
            xml.contains("<w:t> second</w:t>"),
            "second run lost on format-only edit: {xml}"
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

    fn pos(xml: &str, needle: &str) -> usize {
        xml.find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not found in {xml}"))
    }

    #[test]
    fn save_schema_ordered_rpr_and_ppr_insertion() {
        let dir = temp_dir("schemaorder");
        let path = dir.join("schema.docx");
        write_zip(
            &path,
            Some(concat!(
                "<w:document xmlns:w=\"urn:x\"><w:body>",
                "<w:p><w:pPr><w:spacing w:after=\"100\"/>",
                "<w:sectPr><w:pgSz w:w=\"12240\"/></w:sectPr></w:pPr>",
                "<w:r><w:rPr><w:color w:val=\"FF0000\"/><w:lang w:val=\"en-US\"/></w:rPr>",
                "<w:t>Old</w:t></w:r></w:p>",
                "</w:body></w:document>",
            )),
        );
        let mut doc = load_docx(&path).unwrap();
        doc.paragraphs[0].text = "Completely new wording".to_string();
        doc.paragraphs[0].bold = true;
        doc.paragraphs[0].underline = true;
        doc.paragraphs[0].font_name = Some("Arial".to_string());
        doc.paragraphs[0].font_size_pt = Some(12.0);
        doc.paragraphs[0].alignment = DocxAlignment::Center;
        doc.paragraphs[0].style_id = Some("Heading2".to_string());
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        // rPr schema order per the CT_RPr rank list:
        // rFonts < b < color < sz < szCs < u < lang.
        assert!(pos(&xml, "<w:rFonts") < pos(&xml, "<w:b/>"), "{xml}");
        assert!(pos(&xml, "<w:b/>") < pos(&xml, "<w:color"), "{xml}");
        assert!(pos(&xml, "<w:color") < pos(&xml, "<w:sz "), "{xml}");
        assert!(pos(&xml, "<w:sz ") < pos(&xml, "<w:szCs"), "{xml}");
        assert!(pos(&xml, "<w:szCs") < pos(&xml, "<w:u "), "{xml}");
        assert!(pos(&xml, "<w:u ") < pos(&xml, "<w:lang"), "{xml}");
        // pPr schema order: pStyle < spacing < jc < sectPr.
        assert!(pos(&xml, "<w:pStyle") < pos(&xml, "<w:spacing"), "{xml}");
        assert!(pos(&xml, "<w:spacing") < pos(&xml, "<w:jc"), "{xml}");
        assert!(pos(&xml, "<w:jc") < pos(&xml, "<w:sectPr"), "{xml}");

        let reloaded = load_docx(&path).unwrap();
        let p = &reloaded.paragraphs[0];
        assert_eq!(p.text, "Completely new wording");
        assert!(p.bold && p.underline);
        assert_eq!(p.font_name.as_deref(), Some("Arial"));
        assert_eq!(p.font_size_pt, Some(12.0));
        assert_eq!(p.alignment, DocxAlignment::Center);
        assert_eq!(p.style_id.as_deref(), Some("Heading2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    const TWO_RUN_DOC: &str = concat!(
        "<w:document xmlns:w=\"urn:x\"><w:body>",
        "<w:p><w:r><w:rPr><w:b/></w:rPr><w:t>bold </w:t></w:r>",
        "<w:r><w:rPr><w:i/></w:rPr><w:t>italic</w:t></w:r></w:p>",
        "</w:body></w:document>",
    );

    #[test]
    fn save_append_preserves_all_runs() {
        let dir = temp_dir("append");
        let path = dir.join("append.docx");
        write_zip(&path, Some(TWO_RUN_DOC));
        let mut doc = load_docx(&path).unwrap();
        assert_eq!(doc.paragraphs[0].text, "bold italic");
        doc.paragraphs[0].text = "bold italic tail".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(
            xml.contains("<w:r><w:rPr><w:b/></w:rPr><w:t>bold </w:t></w:r>"),
            "first run not preserved verbatim: {xml}"
        );
        assert!(
            xml.contains("<w:r><w:rPr><w:i/></w:rPr><w:t>italic tail</w:t></w:r>"),
            "second run not preserved/extended: {xml}"
        );
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "bold italic tail");
        assert!(reloaded.paragraphs[0].bold);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_append_with_newline_segments_into_last_run() {
        let dir = temp_dir("appendnl");
        let path = dir.join("appendnl.docx");
        write_zip(&path, Some(TWO_RUN_DOC));
        let mut doc = load_docx(&path).unwrap();
        doc.paragraphs[0].text = "bold italic\nnext line".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(xml.contains("<w:i/>"), "second run markup lost: {xml}");
        // Locality: the w:br is inside the second (italic) run, after its
        // "italic" text and before the appended segment.
        let run2_start = pos(&xml, "<w:r><w:rPr><w:i/>");
        let run2 = &xml[run2_start..];
        assert!(
            pos(run2, "<w:t>italic</w:t>") < pos(run2, "<w:br"),
            "w:br not after italic text in second run: {run2}"
        );
        assert!(
            pos(run2, "<w:br") < pos(run2, "next line"),
            "w:br not before appended segment in second run: {run2}"
        );
        assert!(
            xml.contains("<w:t>italic</w:t><w:br/><w:t>next line</w:t>"),
            "appended segment not segmented in second run: {xml}"
        );
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "bold italic\nnext line");
        let _ = std::fs::remove_dir_all(&dir);
    }

    const RUN_ENDING_IN_BR_DOC: &str = concat!(
        "<w:document xmlns:w=\"urn:x\"><w:body>",
        "<w:p><w:r><w:t>a</w:t><w:br/></w:r></w:p>",
        "</w:body></w:document>",
    );

    #[test]
    fn save_append_to_run_ending_in_br_keeps_break_before_suffix() {
        let dir = temp_dir("appendbrend");
        let path = dir.join("appendbrend.docx");
        write_zip(&path, Some(RUN_ENDING_IN_BR_DOC));
        let mut doc = load_docx(&path).unwrap();
        assert_eq!(doc.paragraphs[0].text, "a\n");
        doc.paragraphs[0].text = "a\nb".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(
            xml.contains("<w:r><w:t>a</w:t><w:br/><w:t>b</w:t></w:r>"),
            "suffix not inserted after trailing br as new w:t: {xml}"
        );
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "a\nb");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_append_newline_suffix_to_run_ending_in_br_keeps_order() {
        let dir = temp_dir("appendbrnl");
        let path = dir.join("appendbrnl.docx");
        write_zip(&path, Some(RUN_ENDING_IN_BR_DOC));
        let mut doc = load_docx(&path).unwrap();
        assert_eq!(doc.paragraphs[0].text, "a\n");
        doc.paragraphs[0].text = "a\nx\ny".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(
            xml.contains("<w:t>a</w:t><w:br/><w:t>x</w:t><w:br/><w:t>y</w:t>"),
            "newline suffix not segmented after trailing br: {xml}"
        );
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "a\nx\ny");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_prepend_to_run_starting_with_br_keeps_prefix_before_break() {
        let dir = temp_dir("prependbrstart");
        let path = dir.join("prependbrstart.docx");
        write_zip(
            &path,
            Some(concat!(
                "<w:document xmlns:w=\"urn:x\"><w:body>",
                "<w:p><w:r><w:br/><w:t>abc</w:t></w:r></w:p>",
                "</w:body></w:document>",
            )),
        );
        let mut doc = load_docx(&path).unwrap();
        assert_eq!(doc.paragraphs[0].text, "\nabc");
        doc.paragraphs[0].text = "x\nabc".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(
            xml.contains("<w:r><w:t>x</w:t><w:br/><w:t>abc</w:t></w:r>"),
            "prefix not inserted before leading br as new w:t: {xml}"
        );
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "x\nabc");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_prepend_preserves_all_runs() {
        let dir = temp_dir("prepend");
        let path = dir.join("prepend.docx");
        write_zip(&path, Some(TWO_RUN_DOC));
        let mut doc = load_docx(&path).unwrap();
        doc.paragraphs[0].text = "head bold italic".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(
            xml.contains("<w:t>head bold </w:t>"),
            "prefix not inserted into first run: {xml}"
        );
        assert!(
            xml.contains("<w:r><w:rPr><w:i/></w:rPr><w:t>italic</w:t></w:r>"),
            "second run markup not intact: {xml}"
        );
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "head bold italic");
        assert!(reloaded.paragraphs[0].bold);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_fmt_only_preserves_all_runs() {
        let dir = temp_dir("fmtonly");
        let path = dir.join("fmtonly.docx");
        write_zip(&path, Some(TWO_RUN_DOC));
        let mut doc = load_docx(&path).unwrap();
        doc.paragraphs[0].underline = true;
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(
            xml.contains("<w:t>bold </w:t>"),
            "first run text lost: {xml}"
        );
        assert!(
            xml.contains("<w:r><w:rPr><w:i/></w:rPr><w:t>italic</w:t></w:r>"),
            "second run markup lost on fmt-only edit: {xml}"
        );
        assert!(
            xml.contains("<w:b/><w:u w:val=\"single\"/>"),
            "underline not applied to first rPr: {xml}"
        );
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "bold italic");
        assert!(reloaded.paragraphs[0].underline);
        assert!(reloaded.paragraphs[0].bold);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_valueless_pstyle_is_deduped_on_style_change() {
        let dir = temp_dir("valueless");
        let path = dir.join("valueless.docx");
        write_zip(
            &path,
            Some(concat!(
                "<w:document xmlns:w=\"urn:x\"><w:body>",
                "<w:p><w:pPr><w:pStyle/></w:pPr><w:r><w:t>Body</w:t></w:r></w:p>",
                "</w:body></w:document>",
            )),
        );
        let mut doc = load_docx(&path).unwrap();
        assert_eq!(doc.paragraphs[0].style_id, None);
        doc.paragraphs[0].style_id = Some("Heading2".to_string());
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert_eq!(
            xml.matches("<w:pStyle").count(),
            1,
            "exactly one pStyle expected: {xml}"
        );
        assert!(
            xml.contains("<w:pStyle w:val=\"Heading2\"/>"),
            "new pStyle missing: {xml}"
        );
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].style_id.as_deref(), Some("Heading2"));
        assert_eq!(reloaded.paragraphs[0].heading_level, Some(2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    const THREE_RUN_DOC: &str = concat!(
        "<w:document xmlns:w=\"urn:x\"><w:body>",
        "<w:p><w:r><w:t>Hello </w:t></w:r>",
        "<w:r><w:rPr><w:i/></w:rPr><w:t>bold world</w:t></w:r>",
        "<w:r><w:rPr><w:b/></w:rPr><w:t> tail</w:t></w:r></w:p>",
        "</w:body></w:document>",
    );

    #[test]
    fn save_middle_edit_preserves_untouched_runs() {
        let dir = temp_dir("middleedit");
        let path = dir.join("middleedit.docx");
        write_zip(&path, Some(THREE_RUN_DOC));
        let mut doc = load_docx(&path).unwrap();
        assert_eq!(doc.paragraphs[0].text, "Hello bold world tail");
        doc.paragraphs[0].text = "Hello bold Folder tail".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(
            xml.contains("<w:r><w:t>Hello </w:t></w:r>"),
            "run1 not preserved verbatim: {xml}"
        );
        assert!(
            xml.contains("<w:r><w:rPr><w:b/></w:rPr><w:t> tail</w:t></w:r>"),
            "run3 markup not intact: {xml}"
        );
        assert!(
            xml.contains("<w:r><w:rPr><w:i/></w:rPr><w:t>bold Folder</w:t></w:r>"),
            "run2 italic rPr/text not retained: {xml}"
        );
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "Hello bold Folder tail");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_middle_insertion_preserves_untouched_runs() {
        let dir = temp_dir("middleinsert");
        let path = dir.join("middleinsert.docx");
        write_zip(&path, Some(THREE_RUN_DOC));
        let mut doc = load_docx(&path).unwrap();
        doc.paragraphs[0].text = "Hello bold big world tail".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(
            xml.contains("<w:r><w:t>Hello </w:t></w:r>"),
            "run1 not preserved verbatim: {xml}"
        );
        assert!(
            xml.contains("<w:r><w:rPr><w:b/></w:rPr><w:t> tail</w:t></w:r>"),
            "run3 markup not intact: {xml}"
        );
        assert!(
            xml.contains("<w:r><w:rPr><w:i/></w:rPr><w:t>bold big world</w:t></w:r>"),
            "run2 did not receive insertion / lost italic: {xml}"
        );
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "Hello bold big world tail");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_insertion_at_run_boundary_goes_to_following_run() {
        let dir = temp_dir("boundaryinsert");
        let path = dir.join("boundaryinsert.docx");
        write_zip(&path, Some(THREE_RUN_DOC));
        let mut doc = load_docx(&path).unwrap();
        doc.paragraphs[0].text = "Hello Xbold world tail".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(
            xml.contains("<w:r><w:t>Hello </w:t></w:r>"),
            "run1 not preserved verbatim: {xml}"
        );
        assert!(
            xml.contains("<w:r><w:rPr><w:b/></w:rPr><w:t> tail</w:t></w:r>"),
            "run3 markup not intact: {xml}"
        );
        assert!(
            xml.contains("<w:r><w:rPr><w:i/></w:rPr><w:t>Xbold world</w:t></w:r>"),
            "insertion did not land at start of following run: {xml}"
        );
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "Hello Xbold world tail");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_middle_deletion_across_run_boundary_preserves_tail() {
        let dir = temp_dir("middledelete");
        let path = dir.join("middledelete.docx");
        write_zip(
            &path,
            Some(concat!(
                "<w:document xmlns:w=\"urn:x\"><w:body>",
                "<w:p><w:r><w:t>Hello </w:t></w:r>",
                "<w:r><w:rPr><w:i/></w:rPr><w:t>world</w:t></w:r>",
                "<w:r><w:rPr><w:b/></w:rPr><w:t> tail</w:t></w:r></w:p>",
                "</w:body></w:document>",
            )),
        );
        let mut doc = load_docx(&path).unwrap();
        assert_eq!(doc.paragraphs[0].text, "Hello world tail");
        // Delete "lo wor" across the run1/run2 boundary.
        doc.paragraphs[0].text = "Held tail".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(
            xml.contains("<w:r><w:t>Hel</w:t></w:r>"),
            "first overlapped run head not retained: {xml}"
        );
        assert!(
            xml.contains("<w:r><w:rPr><w:i/></w:rPr><w:t>d</w:t></w:r>"),
            "last overlapped run tail fragment not retained: {xml}"
        );
        assert!(
            xml.contains("<w:r><w:rPr><w:b/></w:rPr><w:t> tail</w:t></w:r>"),
            "untouched tail run markup not intact: {xml}"
        );
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "Held tail");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_middle_edit_newline_segments_in_overlapped_run() {
        let dir = temp_dir("middlenl");
        let path = dir.join("middlenl.docx");
        write_zip(&path, Some(THREE_RUN_DOC));
        let mut doc = load_docx(&path).unwrap();
        doc.paragraphs[0].text = "Hello bold big\nFolder tail".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(
            xml.contains("<w:r><w:t>Hello </w:t></w:r>"),
            "run1 not preserved verbatim: {xml}"
        );
        assert!(
            xml.contains("<w:r><w:rPr><w:b/></w:rPr><w:t> tail</w:t></w:r>"),
            "run3 markup not intact: {xml}"
        );
        let run2_start = pos(&xml, "<w:r><w:rPr><w:i/>");
        let run2_end = pos(&xml[run2_start..], "</w:r>") + run2_start;
        let run2 = &xml[run2_start..run2_end];
        assert!(
            run2.contains("<w:br/>") && run2.contains("big") && run2.contains("Folder"),
            "newline not segmented inside overlapped run2: {run2}"
        );
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "Hello bold big\nFolder tail");
        let _ = std::fs::remove_dir_all(&dir);
    }

    const BREAK_MID_RUN_DOC: &str = concat!(
        "<w:document xmlns:w=\"urn:x\"><w:body>",
        "<w:p><w:r><w:t>ab</w:t><w:br/><w:t>cd</w:t></w:r></w:p>",
        "</w:body></w:document>",
    );

    const TAB_MID_RUN_DOC: &str = concat!(
        "<w:document xmlns:w=\"urn:x\"><w:body>",
        "<w:p><w:r><w:t>ab</w:t><w:tab/><w:t>cd</w:t></w:r></w:p>",
        "</w:body></w:document>",
    );

    #[test]
    fn save_insert_after_break_in_run_lands_in_following_wt() {
        let dir = temp_dir("insertbr");
        let path = dir.join("insertbr.docx");
        write_zip(&path, Some(BREAK_MID_RUN_DOC));
        let mut doc = load_docx(&path).unwrap();
        assert_eq!(doc.paragraphs[0].text, "ab\ncd");
        // Insert "X" at char offset 3 (just after the break).
        doc.paragraphs[0].text = "ab\nXcd".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(
            xml.contains("<w:t>ab</w:t><w:br/><w:t>Xcd</w:t>"),
            "X not inside second w:t before cd: {xml}"
        );
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "ab\nXcd");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_insert_after_tab_in_run_lands_in_following_wt() {
        let dir = temp_dir("inserttab");
        let path = dir.join("inserttab.docx");
        write_zip(&path, Some(TAB_MID_RUN_DOC));
        let mut doc = load_docx(&path).unwrap();
        assert_eq!(doc.paragraphs[0].text, "ab\tcd");
        // Insert "X" at char offset 3 (just after the tab).
        doc.paragraphs[0].text = "ab\tXcd".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(
            xml.contains("<w:t>ab</w:t><w:tab/><w:t>Xcd</w:t>"),
            "X not inside second w:t before cd: {xml}"
        );
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "ab\tXcd");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_insert_before_break_in_run_joins_first_wt() {
        let dir = temp_dir("insertbeforebr");
        let path = dir.join("insertbeforebr.docx");
        write_zip(&path, Some(BREAK_MID_RUN_DOC));
        let mut doc = load_docx(&path).unwrap();
        assert_eq!(doc.paragraphs[0].text, "ab\ncd");
        // Insert "X" at char offset 2 (just before the break).
        doc.paragraphs[0].text = "abX\ncd".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(
            xml.contains("<w:t>abX</w:t><w:br/><w:t>cd</w:t>"),
            "X not joined into first w:t: {xml}"
        );
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "abX\ncd");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_bare_text_outside_runs_neutralized_on_collapse_fallback() {
        let dir = temp_dir("bareoutside");
        let path = dir.join("bareoutside.docx");
        // Exotic structure: bare w:t / w:br outside any w:r. The loader
        // counts them ("HelloXYZ\n"), so the localized mapping cannot
        // map them to runs and takes the collapse fallback; the
        // fallback must neutralize them so reload == new text exactly.
        write_zip(
            &path,
            Some(concat!(
                "<w:document xmlns:w=\"urn:x\"><w:body>",
                "<w:p><w:r><w:t>Hello</w:t></w:r><w:t>XYZ</w:t><w:br/></w:p>",
                "</w:body></w:document>",
            )),
        );
        let mut doc = load_docx(&path).unwrap();
        assert_eq!(doc.paragraphs[0].text, "HelloXYZ\n");
        doc.paragraphs[0].text = "Changed".to_string();
        save_docx(&path, &doc.paragraphs).unwrap();

        let xml = String::from_utf8(read_entry(&path, "word/document.xml")).unwrap();
        assert!(
            !xml.contains("XYZ"),
            "outside-run bare w:t text not neutralized: {xml}"
        );
        let reloaded = load_docx(&path).unwrap();
        assert_eq!(reloaded.paragraphs[0].text, "Changed");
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
