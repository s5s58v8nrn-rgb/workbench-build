//! Lossless surgical OOXML (`.docx`) reader and writer.
//!
//! Built on the MIT-licensed `zip` (`zip-rs/zip2`) and `quick-xml`
//! (`tafia/quick-xml`) crates. Every untouched ZIP part (headers, footers,
//! styles, themes, fonts, numbering, media, charts, embeddings, comments,
//! footnotes, relationships, `[Content_Types].xml`) is copied byte-for-byte
//! via `ZipWriter::raw_copy_file`. Inside `word/document.xml`, only modified
//! editable paragraphs are patched while preserving `<w:pPr>`, `<w:rPr>`,
//! bookmarks, table structure, `<w:sectPr>`/`<w:docGrid>`, and every
//! protected/complex element verbatim.

use std::borrow::Cow;
use std::io::{Cursor, Read, Write};
use std::ops::Range;
use std::time::{Duration, Instant};

use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use super::text_merge::{changes, Change};

pub const MAX_DOCX_BYTES: usize = 32 * 1024 * 1024;
const MAX_DOCUMENT_XML_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TOTAL_UNCOMPRESSED_BYTES: u64 = 128 * 1024 * 1024;
const DOCUMENT_XML_PATH: &str = "word/document.xml";
const OLE2_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocxAlignment {
    Left,
    Center,
    Right,
    Justify,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParagraphStyleHint {
    pub heading_level: Option<u8>,
    pub alignment: DocxAlignment,
    pub bold: bool,
    pub italic: bool,
    pub list_item: bool,
    pub mixed_runs: bool,
}

impl Default for ParagraphStyleHint {
    fn default() -> Self {
        Self {
            heading_level: None,
            alignment: DocxAlignment::Left,
            bold: false,
            italic: false,
            list_item: false,
            mixed_runs: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProtectionReason {
    EmbeddedObject,
    TrackedChanges,
    Field,
    Ruby,
    Equation,
    Hyperlink,
    Comment,
    Footnote,
    ContentControl,
    PageBreak,
    NestedTable,
    UnsupportedElement(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlotMode {
    /// Each `\n` separates `<w:p>` elements inside the same parent container.
    Paragraphs,
    /// Single `<w:p>` containing soft line breaks (`<w:br/>`); `\n` writes `<w:br/>`.
    SoftBreakParagraph,
}

#[derive(Clone, Debug)]
pub(crate) struct RunTemplate {
    pub rpr_xml: Option<String>,
    pub text: String,
}

#[derive(Clone, Debug)]
pub(crate) struct ParagraphTemplate {
    pub raw_xml: String,
    pub open_tag: String,
    pub ppr_xml: Option<String>,
    pub bookmarks_xml: String,
    pub runs: Vec<RunTemplate>,
    pub text: String,
}

// Only edited slots need run formatting, bookmarks and raw XML at save time.
// The slot's public decoded text remains available to callers and alignment.
#[derive(Clone, Debug)]
struct ParagraphRef {
    range: Range<usize>,
    id: Option<u32>,
    has_bookmarks: bool,
}
impl ParagraphRef {
    fn new(range: Range<usize>, template: &ParagraphTemplate) -> Self {
        let mut reader = Reader::from_str(&template.open_tag);
        let id = match reader.read_event() {
            Ok(Event::Start(tag) | Event::Empty(tag)) => attr_val(&tag, "paraId")
                .and_then(|s| u32::from_str_radix(&s, 16).ok())
                .filter(|id| *id != 0),
            _ => None,
        };
        Self {
            range,
            id,
            has_bookmarks: !template.bookmarks_xml.is_empty(),
        }
    }
    fn materialize(&self, xml: &str) -> Result<ParagraphTemplate, String> {
        let raw = xml
            .get(self.range.clone())
            .ok_or("Invalid DOCX paragraph range; refusing to write.")?;
        if raw.ends_with("/>") {
            return Ok(empty_paragraph_template(raw));
        }
        match parse_paragraph(raw) {
            ParsedParagraph::Editable { template, .. } => Ok(template),
            ParsedParagraph::Protected(_) => {
                Err("DOCX paragraph is no longer editable; refusing to write.".into())
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct DocxEditableSlot {
    pub id: usize,
    pub original_text: String,
    pub style: ParagraphStyleHint,
    pub mode: SlotMode,
    pub in_table_cell: bool,
    pub(crate) byte_range: Range<usize>,
    paragraphs: Vec<ParagraphRef>,
}

impl DocxEditableSlot {
    /// A Word paragraph identity is optional (and can be duplicated by a
    /// producer cloning XML). Callers must check uniqueness in both versions.
    pub fn paragraph_id(&self) -> Option<u32> {
        let [paragraph] = self.paragraphs.as_slice() else {
            return None;
        };
        paragraph.id
    }

    /// Whether `next` can follow this slot inside one multi-paragraph slot.
    fn joins(&self, next: &Self, xml: &str) -> bool {
        self.mode == SlotMode::Paragraphs
            && next.mode == SlotMode::Paragraphs
            && next.id == self.id + 1
            && next.byte_range.start >= self.byte_range.end
            && xml[self.byte_range.end..next.byte_range.start]
                .trim()
                .is_empty()
            // A bookmark must never become the last element of a table cell.
            && (!self.in_table_cell
                || [self, next]
                    .iter()
                    .flat_map(|slot| &slot.paragraphs)
                    .all(|paragraph| !paragraph.has_bookmarks))
    }

    fn absorb(&mut self, next: Self) {
        self.original_text.push('\n');
        self.original_text.push_str(&next.original_text);
        self.style.mixed_runs |= next.style.mixed_runs;
        self.byte_range.end = next.byte_range.end;
        self.paragraphs.extend(next.paragraphs);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocxProtectedBlock {
    pub reason: ProtectionReason,
    pub preview_text: String,
}

#[derive(Clone, Debug)]
pub enum DocxCellItem {
    Editable(DocxEditableSlot),
    Protected(DocxProtectedBlock),
}

#[derive(Clone, Debug)]
pub struct DocxTableCell {
    pub col_span: usize,
    pub v_merge_continue: bool,
    pub items: Vec<DocxCellItem>,
}

#[derive(Clone, Debug)]
pub struct DocxTableRow {
    pub cells: Vec<DocxTableCell>,
}

#[derive(Clone, Debug)]
pub struct DocxTable {
    pub rows: Vec<DocxTableRow>,
}

#[derive(Clone, Debug)]
pub enum DocxBlock {
    Editable(DocxEditableSlot),
    Table(DocxTable),
    Protected(DocxProtectedBlock),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DocxPackageSummary {
    pub has_headers: bool,
    pub has_footers: bool,
    pub has_media: bool,
    pub has_embeddings: bool,
    pub has_comments: bool,
    pub has_footnotes: bool,
    pub table_count: usize,
    pub editable_slot_count: usize,
    pub protected_block_count: usize,
}

#[derive(Clone, Debug)]
pub struct DocxDocument {
    pub blocks: Vec<DocxBlock>,
    pub summary: DocxPackageSummary,
    /// Original `word/document.xml` text for surgical byte-range splicing.
    pub(crate) document_xml: std::sync::Arc<String>,
    /// Original on-disk ZIP bytes, retained for external-change detection and raw part copying.
    pub disk: Vec<u8>,
}

impl DocxDocument {
    /// A sync client can re-pack the ZIP or change other parts while leaving
    /// the exact paragraph/cell layout untouched. The UI also checks the
    /// saved texts, since local saves may retain the original edit template.
    pub fn same_body_xml(&self, other: &Self) -> bool {
        self.document_xml == other.document_xml
    }

    /// Returns the ordered list of original editable slot texts indexed by `slot.id`.
    pub fn original_slot_texts(&self) -> Vec<String> {
        let mut texts = vec![String::new(); self.summary.editable_slot_count];
        for slot in self.editable_slots() {
            if let Some(target) = texts.get_mut(slot.id) {
                *target = slot.original_text.clone();
            }
        }
        texts
    }

    pub fn editable_slots(&self) -> Vec<&DocxEditableSlot> {
        let mut slots = Vec::with_capacity(self.summary.editable_slot_count);
        for block in &self.blocks {
            match block {
                DocxBlock::Editable(slot) => slots.push(slot),
                DocxBlock::Table(table) => {
                    for row in &table.rows {
                        for cell in &row.cells {
                            for item in &cell.items {
                                if let DocxCellItem::Editable(slot) = item {
                                    slots.push(slot);
                                }
                            }
                        }
                    }
                }
                DocxBlock::Protected(_) => {}
            }
        }
        slots
    }

    /// Whether these slots are neighbouring plain paragraphs of one container,
    /// with nothing between them that a joined slot would lose.
    pub fn can_join(&self, slots: &Range<usize>) -> bool {
        let pairs = slots.len().saturating_sub(1);
        let count = |container: &[&DocxEditableSlot]| {
            container
                .windows(2)
                .filter(|pair| slots.contains(&pair[0].id) && slots.contains(&pair[1].id))
                .filter(|pair| pair[0].joins(pair[1], &self.document_xml))
                .count()
        };
        let mut joined = 0;
        let mut run: Vec<&DocxEditableSlot> = Vec::new();
        for block in &self.blocks {
            match block {
                DocxBlock::Editable(slot) => run.push(slot),
                DocxBlock::Protected(_) => joined += count(&std::mem::take(&mut run)),
                DocxBlock::Table(table) => {
                    joined += count(&std::mem::take(&mut run));
                    for cell in table.rows.iter().flat_map(|row| &row.cells) {
                        let mut run: Vec<&DocxEditableSlot> = Vec::new();
                        for item in &cell.items {
                            match item {
                                DocxCellItem::Editable(slot) => run.push(slot),
                                DocxCellItem::Protected(_) => {
                                    joined += count(&std::mem::take(&mut run));
                                }
                            }
                        }
                        joined += count(&run);
                    }
                }
            }
        }
        joined += count(&run);
        joined == pairs
    }

    /// Present each range of paragraphs as one slot, as the editor does after a
    /// new line was typed into a paragraph and saved: the file has two
    /// paragraphs then, the text field is still one. Every range must pass
    /// [`Self::can_join`] and they must not overlap. Returns the new slot id
    /// of every former one.
    pub fn join_paragraphs(&mut self, ranges: &[Range<usize>]) -> Vec<usize> {
        let absorbed = |id: usize| ranges.iter().any(|r| r.start < id && id < r.end);
        let mut ids = Vec::with_capacity(self.summary.editable_slot_count);
        let mut count = 0usize;
        for id in 0..self.summary.editable_slot_count {
            if !absorbed(id) {
                count += 1;
            }
            ids.push(count.saturating_sub(1));
        }
        if ranges.iter().all(|range| range.len() < 2) {
            return ids;
        }
        let mut blocks: Vec<DocxBlock> = Vec::with_capacity(self.blocks.len());
        for block in std::mem::take(&mut self.blocks) {
            match block {
                DocxBlock::Editable(mut slot) => {
                    let joins = absorbed(slot.id);
                    slot.id = ids[slot.id];
                    match blocks.last_mut() {
                        Some(DocxBlock::Editable(head)) if joins => head.absorb(slot),
                        _ => blocks.push(DocxBlock::Editable(slot)),
                    }
                }
                DocxBlock::Table(mut table) => {
                    for cell in table.rows.iter_mut().flat_map(|row| &mut row.cells) {
                        let mut items: Vec<DocxCellItem> = Vec::with_capacity(cell.items.len());
                        for item in std::mem::take(&mut cell.items) {
                            match item {
                                DocxCellItem::Editable(mut slot) => {
                                    let joins = absorbed(slot.id);
                                    slot.id = ids[slot.id];
                                    match items.last_mut() {
                                        Some(DocxCellItem::Editable(head)) if joins => {
                                            head.absorb(slot)
                                        }
                                        _ => items.push(DocxCellItem::Editable(slot)),
                                    }
                                }
                                protected => items.push(protected),
                            }
                        }
                        cell.items = items;
                    }
                    blocks.push(DocxBlock::Table(table));
                }
                protected => blocks.push(protected),
            }
        }
        self.blocks = blocks;
        self.summary.editable_slot_count = count;
        ids
    }

    /// Character count across all editable text (useful for Japanese/Chinese SOP limits).
    pub fn char_count(slot_texts: &[String]) -> usize {
        slot_texts
            .iter()
            .map(|text| text.chars().filter(|c| *c != '\n' && *c != '\r').count())
            .sum()
    }

    /// Produces updated `.docx` bytes by surgically patching only changed editable slots
    /// in `word/document.xml` and copying every other ZIP entry byte-for-byte.
    pub fn encode_with_edits(&self, slot_texts: &[String]) -> Result<Vec<u8>, String> {
        let slots = self.editable_slots();
        if slot_texts.len() != slots.len() {
            return Err("DOCX edit state does not match document structure.".into());
        }

        let mut patches: Vec<(Range<usize>, String)> = Vec::new();
        for slot in &slots {
            let updated = &slot_texts[slot.id];
            if updated == &slot.original_text {
                continue;
            }
            let paragraphs = slot
                .paragraphs
                .iter()
                .map(|p| p.materialize(&self.document_xml))
                .collect::<Result<Vec<_>, _>>()?;
            let replacement = render_slot_xml(slot, &paragraphs, updated);
            patches.push((slot.byte_range.clone(), replacement));
        }

        // Apply byte-range patches in ascending order while checking non-overlap.
        patches.sort_by_key(|(range, _)| range.start);
        let new_xml = if patches.is_empty() {
            Cow::Borrowed(self.document_xml.as_str())
        } else {
            let mut out = String::with_capacity(self.document_xml.len() + 256);
            let mut cursor = 0usize;
            for (range, replacement) in patches {
                if range.start < cursor || range.end > self.document_xml.len() {
                    return Err("Internal DOCX XML range error; refusing to write.".into());
                }
                out.push_str(&self.document_xml[cursor..range.start]);
                out.push_str(&replacement);
                cursor = range.end;
            }
            out.push_str(&self.document_xml[cursor..]);
            Cow::Owned(out)
        };

        validate_xml_well_formed(&new_xml)?;
        repack_docx(&self.disk, &new_xml)
    }
}

pub fn is_docx_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("docx"))
}

pub fn parse_docx(bytes: Vec<u8>) -> Result<DocxDocument, String> {
    if bytes.len() > MAX_DOCX_BYTES {
        return Err("This Word document is too large to edit (maximum 32 MB).".into());
    }
    if bytes.starts_with(&OLE2_MAGIC) {
        return Err(
            "This Word file is encrypted or uses the legacy .doc binary format and cannot be edited safely."
                .into(),
        );
    }
    if bytes.len() < 4 || !(bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06")) {
        return Err("This .docx file is corrupted or not a valid Word document.".into());
    }

    let mut archive = ZipArchive::new(Cursor::new(&bytes))
        .map_err(|_| "This .docx file is corrupted or not a valid Word document.".to_string())?;

    let mut summary = DocxPackageSummary::default();
    let mut total_uncompressed: u64 = 0;
    let mut has_document_xml = false;

    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(|_| {
            "This .docx file is corrupted or not a valid Word document.".to_string()
        })?;
        let name = entry
            .name()
            .map_err(|_| "This .docx file contains an invalid entry name.".to_string())?;
        let lower = name.to_ascii_lowercase();

        total_uncompressed = total_uncompressed.saturating_add(entry.size());
        if total_uncompressed > MAX_TOTAL_UNCOMPRESSED_BYTES {
            return Err("This Word document expands past the safe size limit.".into());
        }

        if lower.contains("vbaproject.bin") || lower.contains("vbadata.xml") {
            return Err(
                "Macro-enabled Word documents cannot be edited directly to keep your file safe."
                    .into(),
            );
        }
        if name == DOCUMENT_XML_PATH {
            if entry.size() > MAX_DOCUMENT_XML_BYTES {
                return Err("This Word document body is too large to edit safely.".into());
            }
            has_document_xml = true;
        } else if lower.starts_with("word/header") && lower.ends_with(".xml") {
            summary.has_headers = true;
        } else if lower.starts_with("word/footer") && lower.ends_with(".xml") {
            summary.has_footers = true;
        } else if lower.starts_with("word/media/") {
            summary.has_media = true;
        } else if lower.starts_with("word/embeddings/")
            || lower.starts_with("word/charts/")
            || lower.starts_with("word/diagrams/")
        {
            summary.has_embeddings = true;
        } else if lower.starts_with("word/comments") && lower.ends_with(".xml") {
            summary.has_comments = true;
        } else if lower == "word/footnotes.xml" || lower == "word/endnotes.xml" {
            summary.has_footnotes = true;
        }
    }

    if !has_document_xml {
        return Err("This .docx file is missing word/document.xml.".into());
    }

    let document_xml = {
        let entry = archive
            .by_name(DOCUMENT_XML_PATH)
            .map_err(|_| "This .docx file is missing word/document.xml.".to_string())?;
        let mut xml_bytes = Vec::new();
        entry
            .take(MAX_DOCUMENT_XML_BYTES + 1)
            .read_to_end(&mut xml_bytes)
            .map_err(|e| format!("Could not read Word document XML: {e}"))?;
        if xml_bytes.len() as u64 > MAX_DOCUMENT_XML_BYTES {
            return Err("This Word document body is too large to edit safely.".into());
        }
        String::from_utf8(xml_bytes)
            .map_err(|_| "This Word document XML is not valid UTF-8.".to_string())?
    };

    validate_xml_well_formed(&document_xml)?;
    let (blocks, slot_count, table_count, protected_count) = parse_document_xml(&document_xml)?;
    summary.editable_slot_count = slot_count;
    summary.table_count = table_count;
    summary.protected_block_count = protected_count;

    Ok(DocxDocument {
        blocks,
        summary,
        document_xml: std::sync::Arc::new(document_xml),
        disk: bytes,
    })
}

fn validate_xml_well_formed(xml: &str) -> Result<(), String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().check_end_names = true;
    loop {
        match reader.read_event() {
            Ok(Event::Eof) => return Ok(()),
            Ok(_) => {}
            Err(error) => {
                return Err(format!("Word document XML is malformed: {error}"));
            }
        }
    }
}

fn repack_docx(original_zip: &[u8], new_document_xml: &str) -> Result<Vec<u8>, String> {
    let mut archive = ZipArchive::new(Cursor::new(original_zip))
        .map_err(|e| format!("Failed to read original .docx archive: {e}"))?;
    let mut output = Cursor::new(Vec::with_capacity(original_zip.len() + 1024));
    {
        let mut writer = ZipWriter::new(&mut output);
        let mut replaced = false;
        for i in 0..archive.len() {
            let entry = archive
                .by_index(i)
                .map_err(|e| format!("Failed to read .docx entry: {e}"))?;
            let name = entry
                .name()
                .map_err(|_| "This .docx file contains an invalid entry name.".to_string())?;
            if name == DOCUMENT_XML_PATH {
                let method = match entry.compression() {
                    CompressionMethod::Stored => CompressionMethod::Stored,
                    _ => CompressionMethod::Deflated,
                };
                drop(entry);
                let options = SimpleFileOptions::default().compression_method(method);
                writer
                    .start_file(DOCUMENT_XML_PATH, options)
                    .map_err(|e| format!("Failed to write word/document.xml: {e}"))?;
                writer
                    .write_all(new_document_xml.as_bytes())
                    .map_err(|e| format!("Failed to write word/document.xml: {e}"))?;
                replaced = true;
            } else {
                writer
                    .raw_copy_file(entry)
                    .map_err(|e| format!("Failed to preserve .docx package part: {e}"))?;
            }
        }
        if !replaced {
            return Err("Original .docx archive is missing word/document.xml.".into());
        }
        writer
            .finish()
            .map_err(|e| format!("Failed to finalize .docx archive: {e}"))?;
    }
    let bytes = output.into_inner();
    // Sanity-check the produced ZIP before allowing atomic save to disk.
    let mut verify = ZipArchive::new(Cursor::new(&bytes))
        .map_err(|e| format!("Generated .docx archive failed validation: {e}"))?;
    verify
        .by_name(DOCUMENT_XML_PATH)
        .map_err(|e| format!("Generated .docx archive missing word/document.xml: {e}"))?;
    Ok(bytes)
}

fn parse_document_xml(xml: &str) -> Result<(Vec<DocxBlock>, usize, usize, usize), String> {
    let mut reader = Reader::from_str(xml);
    let mut in_body = false;
    let mut blocks = Vec::new();
    let mut next_slot_id = 0usize;
    let mut table_count = 0usize;
    let mut protected_count = 0usize;

    loop {
        let start_pos = reader.buffer_position() as usize;
        let event = reader
            .read_event()
            .map_err(|e| format!("Failed to parse Word document XML: {e}"))?;
        match event {
            Event::Eof => break,
            Event::Start(e) => {
                let local = e.local_name();
                let name = local.into_inner();
                if !in_body {
                    if name == "body" {
                        in_body = true;
                    }
                    continue;
                }
                let end_tag = e.to_end().into_owned();
                let _ = reader
                    .read_to_end(end_tag.name())
                    .map_err(|err| format!("Failed to read <{name}> element: {err}"))?;
                let end_pos = reader.buffer_position() as usize;
                let elem_range = start_pos..end_pos;
                let elem_xml = &xml[elem_range.clone()];

                match name {
                    "p" => match parse_paragraph(elem_xml) {
                        ParsedParagraph::Editable {
                            template,
                            style,
                            mode,
                        } => {
                            let id = next_slot_id;
                            next_slot_id += 1;
                            blocks.push(DocxBlock::Editable(DocxEditableSlot {
                                id,
                                paragraphs: vec![ParagraphRef::new(elem_range.clone(), &template)],
                                original_text: template.text,
                                style,
                                mode,
                                in_table_cell: false,
                                byte_range: elem_range,
                            }));
                        }
                        ParsedParagraph::Protected(block) => {
                            protected_count += 1;
                            blocks.push(DocxBlock::Protected(block));
                        }
                    },
                    "tbl" => {
                        table_count += 1;
                        let table = parse_table(
                            xml,
                            elem_range.start,
                            elem_xml,
                            &mut next_slot_id,
                            &mut protected_count,
                        )?;
                        blocks.push(DocxBlock::Table(table));
                    }
                    "sectPr" | "bookmarkStart" | "bookmarkEnd" => {
                        // Section layout (page margins, A4/B5, header/footer refs, docGrid)
                        // and body bookmarks are always preserved untouched.
                    }
                    other => {
                        protected_count += 1;
                        blocks.push(DocxBlock::Protected(DocxProtectedBlock {
                            reason: classify_body_protection(other),
                            preview_text: extract_preview_text(elem_xml),
                        }));
                    }
                }
            }
            Event::Empty(e) if in_body => {
                let local = e.local_name();
                let name = local.into_inner();
                let end_pos = reader.buffer_position() as usize;
                let elem_range = start_pos..end_pos;
                let elem_xml = &xml[elem_range.clone()];
                if name == "p" {
                    let id = next_slot_id;
                    next_slot_id += 1;
                    blocks.push(DocxBlock::Editable(DocxEditableSlot {
                        id,
                        original_text: String::new(),
                        style: ParagraphStyleHint::default(),
                        mode: SlotMode::Paragraphs,
                        in_table_cell: false,
                        paragraphs: vec![ParagraphRef::new(
                            elem_range.clone(),
                            &empty_paragraph_template(elem_xml),
                        )],
                        byte_range: elem_range,
                    }));
                }
            }
            Event::End(e) if in_body && e.local_name().into_inner() == "body" => {
                break;
            }
            _ => {}
        }
    }

    if !in_body {
        return Err("This .docx file is missing <w:body> in word/document.xml.".into());
    }

    Ok((blocks, next_slot_id, table_count, protected_count))
}

fn classify_body_protection(tag: &str) -> ProtectionReason {
    match tag {
        "sdt" => ProtectionReason::ContentControl,
        "ins" | "del" | "moveFrom" | "moveTo" => ProtectionReason::TrackedChanges,
        "oMath" | "oMathPara" => ProtectionReason::Equation,
        "AlternateContent" => ProtectionReason::EmbeddedObject,
        other => ProtectionReason::UnsupportedElement(other.to_owned()),
    }
}

fn parse_table(
    full_xml: &str,
    table_offset: usize,
    table_xml: &str,
    next_slot_id: &mut usize,
    protected_count: &mut usize,
) -> Result<DocxTable, String> {
    let mut reader = Reader::from_str(table_xml);
    let mut in_tbl = false;
    let mut rows = Vec::new();

    loop {
        let rel_start = reader.buffer_position() as usize;
        let event = reader
            .read_event()
            .map_err(|e| format!("Failed to parse table XML: {e}"))?;
        match event {
            Event::Eof => break,
            Event::Start(e) => {
                let local = e.local_name();
                let name = local.into_inner();
                if !in_tbl {
                    if name == "tbl" {
                        in_tbl = true;
                    }
                    continue;
                }
                let end_tag = e.to_end().into_owned();
                let _ = reader
                    .read_to_end(end_tag.name())
                    .map_err(|err| format!("Failed to read table <{name}>: {err}"))?;
                let rel_end = reader.buffer_position() as usize;
                if name == "tr" {
                    let row_xml = &table_xml[rel_start..rel_end];
                    let row = parse_table_row(
                        full_xml,
                        table_offset + rel_start,
                        row_xml,
                        next_slot_id,
                        protected_count,
                    )?;
                    rows.push(row);
                }
            }
            Event::End(e) if in_tbl && e.local_name().into_inner() == "tbl" => break,
            _ => {}
        }
    }

    Ok(DocxTable { rows })
}

fn parse_table_row(
    full_xml: &str,
    row_offset: usize,
    row_xml: &str,
    next_slot_id: &mut usize,
    protected_count: &mut usize,
) -> Result<DocxTableRow, String> {
    let mut reader = Reader::from_str(row_xml);
    let mut in_tr = false;
    let mut cells = Vec::new();

    loop {
        let rel_start = reader.buffer_position() as usize;
        let event = reader
            .read_event()
            .map_err(|e| format!("Failed to parse table row XML: {e}"))?;
        match event {
            Event::Eof => break,
            Event::Start(e) => {
                let local = e.local_name();
                let name = local.into_inner();
                if !in_tr {
                    if name == "tr" {
                        in_tr = true;
                    }
                    continue;
                }
                let end_tag = e.to_end().into_owned();
                let _ = reader
                    .read_to_end(end_tag.name())
                    .map_err(|err| format!("Failed to read row <{name}>: {err}"))?;
                let rel_end = reader.buffer_position() as usize;
                if name == "tc" {
                    let cell_xml = &row_xml[rel_start..rel_end];
                    let cell = parse_table_cell(
                        full_xml,
                        row_offset + rel_start,
                        cell_xml,
                        next_slot_id,
                        protected_count,
                    )?;
                    cells.push(cell);
                }
            }
            Event::End(e) if in_tr && e.local_name().into_inner() == "tr" => break,
            _ => {}
        }
    }

    Ok(DocxTableRow { cells })
}

fn parse_table_cell(
    full_xml: &str,
    cell_offset: usize,
    cell_xml: &str,
    next_slot_id: &mut usize,
    protected_count: &mut usize,
) -> Result<DocxTableCell, String> {
    let mut reader = Reader::from_str(cell_xml);
    let mut in_tc = false;
    let mut col_span = 1usize;
    let mut v_merge_continue = false;

    enum RawCellChild {
        EditableParagraph {
            range: Range<usize>,
            template: ParagraphTemplate,
            style: ParagraphStyleHint,
            mode: SlotMode,
        },
        Protected(DocxProtectedBlock),
    }

    let mut raw_children: Vec<RawCellChild> = Vec::new();
    let mut has_non_paragraph_between = false;

    loop {
        let rel_start = reader.buffer_position() as usize;
        let event = reader
            .read_event()
            .map_err(|e| format!("Failed to parse table cell XML: {e}"))?;
        match event {
            Event::Eof => break,
            Event::Start(e) => {
                let local = e.local_name();
                let name = local.into_inner();
                if !in_tc {
                    if name == "tc" {
                        in_tc = true;
                    }
                    continue;
                }
                let end_tag = e.to_end().into_owned();
                let _ = reader
                    .read_to_end(end_tag.name())
                    .map_err(|err| format!("Failed to read cell <{name}>: {err}"))?;
                let rel_end = reader.buffer_position() as usize;
                let abs_range = (cell_offset + rel_start)..(cell_offset + rel_end);
                let child_xml = &full_xml[abs_range.clone()];

                match name {
                    "tcPr" => {
                        let (span, vmerge) = parse_tc_pr(child_xml);
                        col_span = span;
                        v_merge_continue = vmerge;
                    }
                    "p" => match parse_paragraph(child_xml) {
                        ParsedParagraph::Editable {
                            template,
                            style,
                            mode,
                        } => raw_children.push(RawCellChild::EditableParagraph {
                            range: abs_range,
                            template,
                            style,
                            mode,
                        }),
                        ParsedParagraph::Protected(block) => {
                            *protected_count += 1;
                            raw_children.push(RawCellChild::Protected(block));
                        }
                    },
                    "tbl" => {
                        *protected_count += 1;
                        raw_children.push(RawCellChild::Protected(DocxProtectedBlock {
                            reason: ProtectionReason::NestedTable,
                            preview_text: extract_preview_text(child_xml),
                        }));
                    }
                    "bookmarkStart" | "bookmarkEnd" => {
                        if !raw_children.is_empty() {
                            has_non_paragraph_between = true;
                        }
                    }
                    other => {
                        *protected_count += 1;
                        raw_children.push(RawCellChild::Protected(DocxProtectedBlock {
                            reason: classify_body_protection(other),
                            preview_text: extract_preview_text(child_xml),
                        }));
                    }
                }
            }
            Event::Empty(e) if in_tc => {
                let local = e.local_name();
                let name = local.into_inner();
                let rel_end = reader.buffer_position() as usize;
                let abs_range = (cell_offset + rel_start)..(cell_offset + rel_end);
                let child_xml = &full_xml[abs_range.clone()];
                if name == "p" {
                    raw_children.push(RawCellChild::EditableParagraph {
                        range: abs_range,
                        template: empty_paragraph_template(child_xml),
                        style: ParagraphStyleHint::default(),
                        mode: SlotMode::Paragraphs,
                    });
                } else if matches!(name, "bookmarkStart" | "bookmarkEnd")
                    && !raw_children.is_empty()
                {
                    has_non_paragraph_between = true;
                }
            }
            Event::End(e) if in_tc && e.local_name().into_inner() == "tc" => break,
            _ => {}
        }
    }

    // When a cell contains only ordinary editable `<w:p>` elements with no interleaved
    // bookmarks/protected elements, merge them into one natural multi-paragraph cell editor
    // so pressing Enter adds/edits paragraphs seamlessly inside the cell.
    let can_merge_cell = !raw_children.is_empty()
        && !has_non_paragraph_between
        && raw_children.iter().all(|child| {
            matches!(
                child,
                RawCellChild::EditableParagraph {
                    mode: SlotMode::Paragraphs,
                    template,
                    ..
                } if template.bookmarks_xml.is_empty()
            )
        });

    let items = if can_merge_cell {
        let mut first_start = usize::MAX;
        let mut last_end = 0usize;
        let mut paragraphs = Vec::with_capacity(raw_children.len());
        let mut combined = String::new();
        let mut first_style = ParagraphStyleHint::default();
        let mut any_mixed = false;

        for (ix, child) in raw_children.into_iter().enumerate() {
            if let RawCellChild::EditableParagraph {
                range,
                template,
                style,
                ..
            } = child
            {
                if ix == 0 {
                    first_start = range.start;
                    first_style = style.clone();
                } else {
                    combined.push('\n');
                }
                last_end = range.end;
                any_mixed |= style.mixed_runs;
                combined.push_str(&template.text);
                paragraphs.push(ParagraphRef::new(range, &template));
            }
        }
        first_style.mixed_runs = any_mixed;
        let id = *next_slot_id;
        *next_slot_id += 1;
        vec![DocxCellItem::Editable(DocxEditableSlot {
            id,
            original_text: combined,
            style: first_style,
            mode: SlotMode::Paragraphs,
            in_table_cell: true,
            byte_range: first_start..last_end,
            paragraphs,
        })]
    } else {
        let mut out = Vec::with_capacity(raw_children.len());
        for child in raw_children {
            match child {
                RawCellChild::EditableParagraph {
                    range,
                    template,
                    style,
                    mode,
                } => {
                    let id = *next_slot_id;
                    *next_slot_id += 1;
                    out.push(DocxCellItem::Editable(DocxEditableSlot {
                        id,
                        paragraphs: vec![ParagraphRef::new(range.clone(), &template)],
                        original_text: template.text,
                        style,
                        mode,
                        in_table_cell: true,
                        byte_range: range,
                    }));
                }
                RawCellChild::Protected(block) => out.push(DocxCellItem::Protected(block)),
            }
        }
        out
    };

    Ok(DocxTableCell {
        col_span,
        v_merge_continue,
        items,
    })
}

fn parse_tc_pr(tc_pr_xml: &str) -> (usize, bool) {
    let mut reader = Reader::from_str(tc_pr_xml);
    let mut col_span = 1usize;
    let mut v_merge_continue = false;
    loop {
        match reader.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let local = e.local_name();
                match local.into_inner() {
                    "gridSpan" => {
                        if let Some(val) = attr_val(&e, "val") {
                            if let Ok(span) = val.parse::<usize>() {
                                if span >= 1 {
                                    col_span = span;
                                }
                            }
                        }
                    }
                    "vMerge" => {
                        let restart =
                            attr_val(&e, "val").is_some_and(|v| v.eq_ignore_ascii_case("restart"));
                        if !restart {
                            v_merge_continue = true;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    (col_span, v_merge_continue)
}

enum ParsedParagraph {
    Editable {
        template: ParagraphTemplate,
        style: ParagraphStyleHint,
        mode: SlotMode,
    },
    Protected(DocxProtectedBlock),
}

fn empty_paragraph_template(raw_xml: &str) -> ParagraphTemplate {
    ParagraphTemplate {
        raw_xml: raw_xml.to_owned(),
        open_tag: "<w:p>".into(),
        ppr_xml: None,
        bookmarks_xml: String::new(),
        runs: Vec::new(),
        text: String::new(),
    }
}

fn parse_paragraph(p_xml: &str) -> ParsedParagraph {
    let mut reader = Reader::from_str(p_xml);
    let mut in_p = false;
    let mut open_tag = "<w:p>".to_owned();
    let mut ppr_xml: Option<String> = None;
    let mut bookmarks_xml = String::new();
    let mut runs: Vec<RunTemplate> = Vec::new();
    let mut has_soft_break = false;
    let mut style = ParagraphStyleHint::default();

    loop {
        let start = reader.buffer_position() as usize;
        let event = match reader.read_event() {
            Ok(ev) => ev,
            Err(_) => {
                return ParsedParagraph::Protected(DocxProtectedBlock {
                    reason: ProtectionReason::UnsupportedElement("malformed-paragraph".into()),
                    preview_text: extract_preview_text(p_xml),
                });
            }
        };
        match event {
            Event::Eof => break,
            Event::Start(e) => {
                let local = e.local_name();
                let name = local.into_inner();
                if !in_p {
                    if name == "p" {
                        in_p = true;
                        let end = reader.buffer_position() as usize;
                        open_tag = p_xml[start..end].to_owned();
                    }
                    continue;
                }
                let end_tag = e.to_end().into_owned();
                if reader.read_to_end(end_tag.name()).is_err() {
                    return ParsedParagraph::Protected(DocxProtectedBlock {
                        reason: ProtectionReason::UnsupportedElement(name.to_owned()),
                        preview_text: extract_preview_text(p_xml),
                    });
                }
                let end = reader.buffer_position() as usize;
                let child_xml = &p_xml[start..end];

                match name {
                    "pPr" => {
                        if let Some(reason) = parse_p_pr(child_xml, &mut style) {
                            return ParsedParagraph::Protected(DocxProtectedBlock {
                                reason,
                                preview_text: extract_preview_text(p_xml),
                            });
                        }
                        ppr_xml = Some(child_xml.to_owned());
                    }
                    "bookmarkStart" | "bookmarkEnd" => {
                        bookmarks_xml.push_str(child_xml);
                    }
                    "proofErr" | "permStart" | "permEnd" => {}
                    "r" => match parse_run(child_xml) {
                        ParsedRun::Editable {
                            template,
                            has_soft_br,
                        } => {
                            has_soft_break |= has_soft_br;
                            runs.push(template);
                        }
                        ParsedRun::Protected(reason) => {
                            return ParsedParagraph::Protected(DocxProtectedBlock {
                                reason,
                                preview_text: extract_preview_text(p_xml),
                            });
                        }
                    },
                    "ins" | "del" | "moveFrom" | "moveTo" => {
                        return ParsedParagraph::Protected(DocxProtectedBlock {
                            reason: ProtectionReason::TrackedChanges,
                            preview_text: extract_preview_text(p_xml),
                        });
                    }
                    "hyperlink" => {
                        return ParsedParagraph::Protected(DocxProtectedBlock {
                            reason: ProtectionReason::Hyperlink,
                            preview_text: extract_preview_text(p_xml),
                        });
                    }
                    "fldSimple" => {
                        return ParsedParagraph::Protected(DocxProtectedBlock {
                            reason: ProtectionReason::Field,
                            preview_text: extract_preview_text(p_xml),
                        });
                    }
                    "oMath" | "oMathPara" => {
                        return ParsedParagraph::Protected(DocxProtectedBlock {
                            reason: ProtectionReason::Equation,
                            preview_text: extract_preview_text(p_xml),
                        });
                    }
                    "sdt" => {
                        return ParsedParagraph::Protected(DocxProtectedBlock {
                            reason: ProtectionReason::ContentControl,
                            preview_text: extract_preview_text(p_xml),
                        });
                    }
                    "commentRangeStart" | "commentRangeEnd" => {
                        return ParsedParagraph::Protected(DocxProtectedBlock {
                            reason: ProtectionReason::Comment,
                            preview_text: extract_preview_text(p_xml),
                        });
                    }
                    "AlternateContent" => {
                        return ParsedParagraph::Protected(DocxProtectedBlock {
                            reason: ProtectionReason::EmbeddedObject,
                            preview_text: extract_preview_text(p_xml),
                        });
                    }
                    other => {
                        return ParsedParagraph::Protected(DocxProtectedBlock {
                            reason: ProtectionReason::UnsupportedElement(other.to_owned()),
                            preview_text: extract_preview_text(p_xml),
                        });
                    }
                }
            }
            Event::Empty(e) if in_p => {
                let local = e.local_name();
                let name = local.into_inner();
                let end = reader.buffer_position() as usize;
                let child_xml = &p_xml[start..end];
                match name {
                    "bookmarkStart" | "bookmarkEnd" => bookmarks_xml.push_str(child_xml),
                    "proofErr" | "pPr" | "r" => {}
                    "commentRangeStart" | "commentRangeEnd" => {
                        return ParsedParagraph::Protected(DocxProtectedBlock {
                            reason: ProtectionReason::Comment,
                            preview_text: extract_preview_text(p_xml),
                        });
                    }
                    other => {
                        return ParsedParagraph::Protected(DocxProtectedBlock {
                            reason: ProtectionReason::UnsupportedElement(other.to_owned()),
                            preview_text: extract_preview_text(p_xml),
                        });
                    }
                }
            }
            Event::End(e) if in_p && e.local_name().into_inner() == "p" => break,
            _ => {}
        }
    }

    let text: String = runs.iter().map(|r| r.text.as_str()).collect();
    let non_empty_rprs: Vec<&Option<String>> = runs
        .iter()
        .filter(|r| !r.text.is_empty())
        .map(|r| &r.rpr_xml)
        .collect();
    if let Some(first_rpr) = non_empty_rprs.first() {
        style.mixed_runs = non_empty_rprs.iter().any(|rpr| rpr != first_rpr);
        if let Some(rpr) = first_rpr.as_deref() {
            let (bold, italic) = parse_r_pr_flags(rpr);
            style.bold |= bold;
            style.italic |= italic;
        }
    }

    ParsedParagraph::Editable {
        template: ParagraphTemplate {
            raw_xml: p_xml.to_owned(),
            open_tag,
            ppr_xml,
            bookmarks_xml,
            runs,
            text,
        },
        style,
        mode: if has_soft_break {
            SlotMode::SoftBreakParagraph
        } else {
            SlotMode::Paragraphs
        },
    }
}

enum ParsedRun {
    Editable {
        template: RunTemplate,
        has_soft_br: bool,
    },
    Protected(ProtectionReason),
}

fn parse_run(run_xml: &str) -> ParsedRun {
    let mut reader = Reader::from_str(run_xml);
    let mut in_r = false;
    let mut rpr_xml: Option<String> = None;
    let mut text = String::new();
    let mut has_soft_br = false;

    loop {
        let start = reader.buffer_position() as usize;
        let event = match reader.read_event() {
            Ok(ev) => ev,
            Err(_) => {
                return ParsedRun::Protected(ProtectionReason::UnsupportedElement(
                    "malformed-run".into(),
                ));
            }
        };
        match event {
            Event::Eof => break,
            Event::Start(e) => {
                let local = e.local_name();
                let name = local.into_inner();
                if !in_r {
                    if name == "r" {
                        in_r = true;
                    }
                    continue;
                }
                match name {
                    "rPr" => {
                        let end_tag = e.to_end().into_owned();
                        if reader.read_to_end(end_tag.name()).is_err() {
                            return ParsedRun::Protected(ProtectionReason::UnsupportedElement(
                                "rPr".into(),
                            ));
                        }
                        let end = reader.buffer_position() as usize;
                        let rpr = &run_xml[start..end];
                        if has_rpr_tracked_change(rpr) {
                            return ParsedRun::Protected(ProtectionReason::TrackedChanges);
                        }
                        rpr_xml = Some(rpr.to_owned());
                    }
                    "t" => {
                        if let Err(reason) = read_text_element(&mut reader, &mut text) {
                            return ParsedRun::Protected(reason);
                        }
                    }
                    "br" => {
                        let br_type = attr_val(&e, "type");
                        let end_tag = e.to_end().into_owned();
                        let _ = reader.read_to_end(end_tag.name());
                        if matches!(br_type.as_deref(), Some("page" | "column")) {
                            return ParsedRun::Protected(ProtectionReason::PageBreak);
                        }
                        text.push('\n');
                        has_soft_br = true;
                    }
                    "tab" => {
                        let end_tag = e.to_end().into_owned();
                        let _ = reader.read_to_end(end_tag.name());
                        text.push('\t');
                    }
                    "cr" => {
                        let end_tag = e.to_end().into_owned();
                        let _ = reader.read_to_end(end_tag.name());
                        text.push('\n');
                        has_soft_br = true;
                    }
                    "lastRenderedPageBreak" => {
                        let end_tag = e.to_end().into_owned();
                        let _ = reader.read_to_end(end_tag.name());
                    }
                    "drawing" | "pict" | "object" | "AlternateContent" => {
                        return ParsedRun::Protected(ProtectionReason::EmbeddedObject);
                    }
                    "ruby" => return ParsedRun::Protected(ProtectionReason::Ruby),
                    "fldChar" | "instrText" => {
                        return ParsedRun::Protected(ProtectionReason::Field)
                    }
                    "footnoteReference" | "endnoteReference" => {
                        return ParsedRun::Protected(ProtectionReason::Footnote);
                    }
                    "commentReference" => return ParsedRun::Protected(ProtectionReason::Comment),
                    other => {
                        return ParsedRun::Protected(ProtectionReason::UnsupportedElement(
                            other.to_owned(),
                        ));
                    }
                }
            }
            Event::Empty(e) if in_r => {
                let local = e.local_name();
                let name = local.into_inner();
                match name {
                    "t" | "rPr" | "lastRenderedPageBreak" => {}
                    "tab" => {
                        text.push('\t');
                    }
                    "br" => {
                        let br_type = attr_val(&e, "type");
                        if matches!(br_type.as_deref(), Some("page" | "column")) {
                            return ParsedRun::Protected(ProtectionReason::PageBreak);
                        }
                        text.push('\n');
                        has_soft_br = true;
                    }
                    "cr" => {
                        text.push('\n');
                        has_soft_br = true;
                    }
                    "noBreakHyphen" => text.push('\u{2011}'),
                    "drawing" | "pict" | "object" => {
                        return ParsedRun::Protected(ProtectionReason::EmbeddedObject);
                    }
                    "fldChar" | "instrText" => {
                        return ParsedRun::Protected(ProtectionReason::Field)
                    }
                    "footnoteReference" | "endnoteReference" => {
                        return ParsedRun::Protected(ProtectionReason::Footnote);
                    }
                    "commentReference" => return ParsedRun::Protected(ProtectionReason::Comment),
                    other => {
                        return ParsedRun::Protected(ProtectionReason::UnsupportedElement(
                            other.to_owned(),
                        ));
                    }
                }
            }
            Event::End(e) if in_r && e.local_name().into_inner() == "r" => break,
            _ => {}
        }
    }

    ParsedRun::Editable {
        template: RunTemplate { rpr_xml, text },
        has_soft_br,
    }
}

fn read_text_element(reader: &mut Reader<&[u8]>, out: &mut String) -> Result<(), ProtectionReason> {
    loop {
        match reader.read_event() {
            Ok(Event::Text(e)) => out.push_str(&e.xml10_content()),
            Ok(Event::CData(e)) => out.push_str(&e.xml10_content()),
            Ok(Event::GeneralRef(e)) => {
                if let Ok(Some(ch)) = e.resolve_char_ref() {
                    out.push(ch);
                } else {
                    match e.xml10_content().as_ref() {
                        "amp" => out.push('&'),
                        "lt" => out.push('<'),
                        "gt" => out.push('>'),
                        "quot" => out.push('"'),
                        "apos" => out.push('\''),
                        other => {
                            out.push('&');
                            out.push_str(other);
                            out.push(';');
                        }
                    }
                }
            }
            Ok(Event::End(e)) if e.local_name().into_inner() == "t" => return Ok(()),
            Ok(Event::Eof) | Err(_) => {
                return Err(ProtectionReason::UnsupportedElement("t".into()));
            }
            Ok(_) => {}
        }
    }
}

fn parse_p_pr(ppr_xml: &str, style: &mut ParagraphStyleHint) -> Option<ProtectionReason> {
    let mut reader = Reader::from_str(ppr_xml);
    loop {
        match reader.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => match e.local_name().into_inner() {
                "sectPr" => return Some(ProtectionReason::PageBreak),
                // A paragraph mark inserted, deleted or moved with tracking on is a
                // revision too; copying it to a new paragraph would forge one.
                "pPrChange" | "rPrChange" | "ins" | "del" | "moveFrom" | "moveTo" => {
                    return Some(ProtectionReason::TrackedChanges)
                }
                "pStyle" => {
                    if let Some(val) = attr_val(&e, "val") {
                        style.heading_level = heading_level_from_style(&val);
                    }
                }
                "jc" => {
                    if let Some(val) = attr_val(&e, "val") {
                        style.alignment = match val.to_ascii_lowercase().as_str() {
                            "center" => DocxAlignment::Center,
                            "right" | "end" => DocxAlignment::Right,
                            "both" | "distribute" => DocxAlignment::Justify,
                            _ => DocxAlignment::Left,
                        };
                    }
                }
                "numPr" => style.list_item = true,
                _ => {}
            },
            _ => {}
        }
    }
    None
}

fn has_rpr_tracked_change(rpr_xml: &str) -> bool {
    let mut reader = Reader::from_str(rpr_xml);
    loop {
        match reader.read_event() {
            Ok(Event::Eof) | Err(_) => return false,
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if e.local_name().into_inner() == "rPrChange" {
                    return true;
                }
            }
            _ => {}
        }
    }
}

fn parse_r_pr_flags(rpr_xml: &str) -> (bool, bool) {
    let mut reader = Reader::from_str(rpr_xml);
    let mut bold = false;
    let mut italic = false;
    loop {
        match reader.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => match e.local_name().into_inner() {
                "b" => {
                    bold = !attr_val(&e, "val")
                        .is_some_and(|v| v == "0" || v.eq_ignore_ascii_case("false"));
                }
                "i" => {
                    italic = !attr_val(&e, "val")
                        .is_some_and(|v| v == "0" || v.eq_ignore_ascii_case("false"));
                }
                _ => {}
            },
            _ => {}
        }
    }
    (bold, italic)
}

fn heading_level_from_style(style_id: &str) -> Option<u8> {
    let lower = style_id.to_ascii_lowercase();
    if lower == "title" || style_id == "表題" || style_id == "标题" {
        return Some(1);
    }
    for prefix in ["heading", "見出し", "标题"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let digits: String = rest.chars().filter(|c| c.is_ascii_digit()).collect();
            if let Ok(level) = digits.parse::<u8>() {
                if (1..=6).contains(&level) {
                    return Some(level);
                }
            }
        }
    }
    None
}

fn attr_val(element: &BytesStart<'_>, local_target: &str) -> Option<String> {
    for attr in element.attributes().with_checks(false).flatten() {
        if attr.key.local_name().into_inner() == local_target {
            return attr.unescape_value().ok().map(|v| v.into_owned());
        }
    }
    None
}

fn extract_preview_text(xml: &str) -> String {
    let mut reader = Reader::from_str(xml);
    let mut in_text = false;
    let mut out = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Eof) | Err(_) => break,
            Ok(Event::Start(e)) => {
                let name = e.local_name().into_inner();
                if name == "t" || name == "delText" {
                    in_text = true;
                } else if name == "p" && !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
            }
            Ok(Event::End(e)) => {
                let name = e.local_name().into_inner();
                if name == "t" || name == "delText" {
                    in_text = false;
                }
            }
            Ok(Event::Text(e)) if in_text => out.push_str(&e.xml10_content()),
            Ok(Event::GeneralRef(e)) if in_text => {
                if let Ok(Some(ch)) = e.resolve_char_ref() {
                    out.push(ch);
                } else {
                    match e.xml10_content().as_ref() {
                        "amp" => out.push('&'),
                        "lt" => out.push('<'),
                        "gt" => out.push('>'),
                        "quot" => out.push('"'),
                        "apos" => out.push('\''),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    out.trim().to_owned()
}

/// A text as the file has it after a save: one kind of line break, and none of
/// the control characters XML cannot hold. Texts that differ in nothing else
/// are the same paragraph.
pub fn clean_text(raw: &str) -> Cow<'_, str> {
    let kept = |ch: char| {
        matches!(ch, '\t' | '\n') || (ch >= '\u{20}' && ch != '\u{FFFE}' && ch != '\u{FFFF}')
    };
    if raw.chars().all(kept) {
        return Cow::Borrowed(raw);
    }
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    Cow::Owned(normalized.chars().filter(|&ch| kept(ch)).collect())
}

fn render_slot_xml(
    slot: &DocxEditableSlot,
    paragraphs: &[ParagraphTemplate],
    updated: &str,
) -> String {
    let sanitized = clean_text(updated);
    let empty = empty_paragraph_template("<w:p/>");
    let fallback = paragraphs.first().unwrap_or(&empty);
    match slot.mode {
        SlotMode::SoftBreakParagraph => render_paragraph_with_text(fallback, &sanitized, true),
        SlotMode::Paragraphs => {
            let new_lines: Vec<&str> = sanitized.split('\n').collect();
            let old_count = paragraphs.len();
            let new_count = new_lines.len();

            // Keep exact original bytes for matching leading and trailing paragraphs
            // inside multi-paragraph slots (e.g. an 800-character essay table cell).
            let mut prefix = 0usize;
            while prefix < old_count
                && prefix < new_count
                && paragraphs[prefix].text == new_lines[prefix]
            {
                prefix += 1;
            }
            let mut suffix = 0usize;
            while suffix + prefix < old_count
                && suffix + prefix < new_count
                && paragraphs[old_count - 1 - suffix].text == new_lines[new_count - 1 - suffix]
            {
                suffix += 1;
            }

            let mut out = String::new();
            for p in &paragraphs[..prefix] {
                out.push_str(&p.raw_xml);
            }

            let old_mid = &paragraphs[prefix..old_count - suffix];
            let new_mid = &new_lines[prefix..new_count - suffix];
            for (idx, line) in new_mid.iter().enumerate() {
                if let Some(template) = old_mid.get(idx) {
                    out.push_str(&render_paragraph_with_text(template, line, false));
                } else {
                    let clone_base = old_mid
                        .last()
                        .or_else(|| prefix.checked_sub(1).and_then(|i| paragraphs.get(i)))
                        .unwrap_or(fallback);
                    out.push_str(&render_cloned_paragraph(clone_base, line));
                }
            }
            // The text of a removed paragraph is gone; a bookmark on it that
            // links and references elsewhere point to is not.
            for removed in old_mid.iter().skip(new_mid.len()) {
                out.push_str(&removed.bookmarks_xml);
            }

            for p in &paragraphs[old_count - suffix..] {
                out.push_str(&p.raw_xml);
            }

            // OOXML requires every `<w:tc>` to contain at least one `<w:p>`.
            if out.is_empty() && slot.in_table_cell {
                out.push_str(&render_cloned_paragraph(fallback, ""));
            }
            out
        }
    }
}

fn render_cloned_paragraph(template: &ParagraphTemplate, text: &str) -> String {
    let mut out = String::from("<w:p>");
    if let Some(ppr) = &template.ppr_xml {
        out.push_str(ppr);
    }
    if !text.is_empty() {
        let rpr = primary_rpr(template);
        emit_run_xml(&mut out, rpr.as_deref(), text, false);
    }
    out.push_str("</w:p>");
    out
}

fn primary_rpr(template: &ParagraphTemplate) -> Option<String> {
    template
        .runs
        .iter()
        .find(|r| !r.text.is_empty() && r.rpr_xml.is_some())
        .or_else(|| template.runs.iter().find(|r| r.rpr_xml.is_some()))
        .and_then(|r| r.rpr_xml.clone())
        .or_else(|| {
            // Blank form cells hold no run: their font and size live on the
            // paragraph mark, which Word applies to the first text typed there.
            if !template.text.is_empty() {
                return None;
            }
            paragraph_mark_rpr(template.ppr_xml.as_deref()?)
        })
}

/// The run properties of the paragraph mark (`w:pPr/w:rPr`, ECMA-376-1 17.3.1.29).
fn paragraph_mark_rpr(ppr_xml: &str) -> Option<String> {
    let mut reader = Reader::from_str(ppr_xml);
    let mut in_ppr = false;
    loop {
        let start = reader.buffer_position() as usize;
        let event = reader.read_event().ok()?;
        match event {
            Event::Eof => return None,
            Event::Start(e) => {
                if !in_ppr {
                    in_ppr = true;
                    continue;
                }
                let is_rpr = e.local_name().into_inner() == "rPr";
                let end_tag = e.to_end().into_owned();
                reader.read_to_end(end_tag.name()).ok()?;
                if is_rpr {
                    let end = reader.buffer_position() as usize;
                    return Some(ppr_xml[start..end].to_owned());
                }
            }
            _ => {}
        }
    }
}

/// Surgically updates one `<w:p>` while keeping `<w:pPr>`, bookmarks, and
/// distinct `<w:rPr>` formatting on untouched prefix/suffix runs.
fn render_paragraph_with_text(
    template: &ParagraphTemplate,
    new_text: &str,
    soft_breaks: bool,
) -> String {
    if template.text == new_text {
        return template.raw_xml.clone();
    }

    let mut out = String::new();
    out.push_str(&template.open_tag);
    if let Some(ppr) = &template.ppr_xml {
        out.push_str(ppr);
    }
    out.push_str(&template.bookmarks_xml);

    if !new_text.is_empty() {
        let non_empty_runs: Vec<&RunTemplate> = template
            .runs
            .iter()
            .filter(|r| !r.text.is_empty())
            .collect();
        let has_distinct_rprs = non_empty_runs
            .first()
            .is_some_and(|first| non_empty_runs.iter().any(|r| r.rpr_xml != first.rpr_xml));

        if has_distinct_rprs {
            emit_run_preserving_diff(
                &mut out,
                &non_empty_runs,
                &template.text,
                new_text,
                soft_breaks,
            );
        } else {
            let rpr = primary_rpr(template);
            emit_run_xml(&mut out, rpr.as_deref(), new_text, soft_breaks);
        }
    } else if let Some(rpr) = primary_rpr(template) {
        // An empty run keeps the font of cleared text for whatever is typed next.
        emit_run_xml(&mut out, Some(&rpr), "", soft_breaks);
    }

    out.push_str("</w:p>");
    out
}

/// The one region between the common start and the common end of two texts.
fn changed_region(old: &str, new: &str) -> Change {
    let prefix: usize = old
        .chars()
        .zip(new.chars())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum();
    let suffix: usize = old[prefix..]
        .chars()
        .rev()
        .zip(new[prefix..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum();
    Change {
        old: prefix..old.len() - suffix,
        new: prefix..new.len() - suffix,
    }
}

/// Preserves distinct `<w:rPr>` styles on all unchanged text (e.g. a bold
/// `【志望理由】` prefix followed by regular edited body text). Edits in several
/// places, such as an unsaved one merged with another program's, keep the
/// formatting between them too.
fn emit_run_preserving_diff(
    out: &mut String,
    runs: &[&RunTemplate],
    old_text: &str,
    new_text: &str,
    soft_breaks: bool,
) {
    let deadline = Some(Instant::now() + Duration::from_millis(200));
    let mut edits = changes(old_text, new_text, deadline);
    if edits.len() < 2 {
        edits = vec![changed_region(old_text, new_text)];
    } else {
        for edit in &mut edits {
            // Only part of a Latin word may have changed.
            let inner = changed_region(&old_text[edit.old.clone()], &new_text[edit.new.clone()]);
            edit.old = edit.old.start + inner.old.start..edit.old.start + inner.old.end;
            edit.new = edit.new.start + inner.new.start..edit.new.start + inner.new.end;
        }
    }

    let emit_kept = |out: &mut String, kept: Range<usize>| {
        let mut start = 0usize;
        for run in runs {
            let end = start + run.text.len();
            let (from, to) = (kept.start.max(start), kept.end.min(end));
            if from < to {
                let text = &run.text[from - start..to - start];
                emit_run_xml(out, run.rpr_xml.as_deref(), text, soft_breaks);
            }
            start = end;
        }
    };
    // Replaced text gives its formatting to the replacement. A pure insertion
    // continues the run it follows (including `None` for an unstyled run), so a
    // later bold run cannot bleed into it.
    let rpr_at = |replaced: &Range<usize>| {
        let mut end = 0usize;
        runs.iter()
            .find(|run| {
                end += run.text.len();
                if replaced.is_empty() {
                    end >= replaced.start
                } else {
                    end > replaced.start
                }
            })
            .or(runs.last())
            .and_then(|run| run.rpr_xml.as_deref())
    };

    let mut at = 0usize;
    for edit in edits {
        emit_kept(out, at..edit.old.start);
        if !edit.new.is_empty() {
            let inserted = &new_text[edit.new.clone()];
            emit_run_xml(out, rpr_at(&edit.old), inserted, soft_breaks);
        }
        at = edit.old.end;
    }
    emit_kept(out, at..old_text.len());
}

fn emit_run_xml(out: &mut String, rpr_xml: Option<&str>, text: &str, soft_breaks: bool) {
    out.push_str("<w:r>");
    if let Some(rpr) = rpr_xml {
        out.push_str(rpr);
    }
    let mut segment = String::new();
    let flush = |out: &mut String, seg: &mut String| {
        if seg.is_empty() {
            return;
        }
        let needs_preserve = seg.starts_with(' ')
            || seg.ends_with(' ')
            || seg.starts_with('\u{3000}')
            || seg.ends_with('\u{3000}')
            || seg.contains("  ");
        if needs_preserve {
            out.push_str("<w:t xml:space=\"preserve\">");
        } else {
            out.push_str("<w:t>");
        }
        out.push_str(&quick_xml::escape::escape(seg.as_str()));
        out.push_str("</w:t>");
        seg.clear();
    };

    for ch in text.chars() {
        match ch {
            '\t' => {
                flush(out, &mut segment);
                out.push_str("<w:tab/>");
            }
            '\n' if soft_breaks => {
                flush(out, &mut segment);
                out.push_str("<w:br/>");
            }
            '\u{2011}' => {
                flush(out, &mut segment);
                out.push_str("<w:noBreakHyphen/>");
            }
            _ => segment.push(ch),
        }
    }
    flush(out, &mut segment);
    out.push_str("</w:r>");
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Builds a realistic synthetic Japanese application essay `.docx` containing:
    /// - Headers and footers (`word/header1.xml`, `word/footer1.xml`)
    /// - Styles, settings, theme, and embedded PNG media (`word/media/seal.png`)
    /// - Japanese East Asian fonts (`游明朝`) and `w:docGrid` page layout
    /// - Mixed-style lead-in paragraph (`【志望動機】` bold + regular body)
    /// - Application table with merged cells (`w:gridSpan`) and multi-paragraph essay cell
    /// - Protected elements: embedded drawing (`w:drawing`), Japanese furigana (`w:ruby`),
    ///   and Word tracked change (`w:ins`)
    pub(crate) fn synthetic_japanese_sop_docx() -> Vec<u8> {
        let content_types = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Default Extension="png" ContentType="image/png"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
  <Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/>
  <Override PartName="/word/header1.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.header+xml"/>
  <Override PartName="/word/footer1.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.footer+xml"/>
</Types>"#;

        let rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;

        let doc_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/header" Target="header1.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footer" Target="footer1.xml"/>
  <Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/seal.png"/>
</Relationships>"#;

        let styles = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:eastAsia="游明朝"/><w:sz w:val="21"/></w:rPr></w:rPrDefault></w:docDefaults>
</w:styles>"#;

        let header = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:hdr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:p><w:r><w:t>2027年度 テスト用ヘッダー見出し</w:t></w:r></w:p>
</w:hdr>"#;

        let footer = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:ftr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:p><w:pPr><w:jc w:val="right"/></w:pPr><w:r><w:t>様式第1号（保護用フッター）</w:t></w:r></w:p>
</w:ftr>"#;

        let document = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <w:body>
    <w:p w:rsidR="00AA1122">
      <w:pPr><w:pStyle w:val="Title"/><w:jc w:val="center"/></w:pPr>
      <w:r><w:rPr><w:rFonts w:eastAsia="游明朝"/><w:b/><w:sz w:val="32"/></w:rPr><w:t>サンプル文書</w:t></w:r>
    </w:p>
    <w:p>
      <w:pPr><w:spacing w:line="360" w:lineRule="auto"/></w:pPr>
      <w:r><w:rPr><w:rFonts w:eastAsia="游明朝"/><w:b/></w:rPr><w:t>【志望動機】</w:t></w:r>
      <w:r><w:rPr><w:rFonts w:eastAsia="游明朝"/></w:rPr><w:t>私が貴学の工学部を志望した理由は、</w:t></w:r>
      <w:r><w:rPr><w:rFonts w:eastAsia="游明朝"/></w:rPr><w:t>持続可能な社会基盤を学びたいからです。</w:t></w:r>
    </w:p>
    <w:tbl>
      <w:tblPr><w:tblW w:w="9000" w:type="dxa"/></w:tblPr>
      <w:tblGrid><w:gridCol w:w="2200"/><w:gridCol w:w="6800"/></w:tblGrid>
      <w:tr>
        <w:tc>
          <w:tcPr><w:tcW w:w="2200" w:type="dxa"/></w:tcPr>
          <w:p><w:r><w:rPr><w:b/></w:rPr><w:t>氏名</w:t></w:r></w:p>
        </w:tc>
        <w:tc>
          <w:tcPr><w:tcW w:w="6800" w:type="dxa"/></w:tcPr>
          <w:p><w:r><w:rPr><w:rFonts w:eastAsia="游明朝"/></w:rPr><w:t>山田 太郎</w:t></w:r></w:p>
        </w:tc>
      </w:tr>
      <w:tr>
        <w:tc>
          <w:tcPr><w:gridSpan w:val="2"/><w:tcW w:w="9000" w:type="dxa"/></w:tcPr>
          <w:p><w:pPr><w:ind w:firstLineChars="100"/></w:pPr><w:r><w:rPr><w:rFonts w:eastAsia="游明朝"/></w:rPr><w:t>第一段落：高校時代に情報工学とAI &amp; 統計を学びました。</w:t></w:r></w:p>
          <w:p><w:pPr><w:ind w:firstLineChars="100"/></w:pPr><w:r><w:rPr><w:rFonts w:eastAsia="游明朝"/></w:rPr><w:t>第二段落：入学後は研究室で自然言語処理を専攻したいです。</w:t></w:r></w:p>
        </w:tc>
      </w:tr>
    </w:tbl>
    <w:p>
      <w:r><w:ruby><w:rt><w:r><w:t>しぼう</w:t></w:r></w:rt><w:rubyBase><w:r><w:t>志望</w:t></w:r></w:rubyBase></w:ruby></w:r>
    </w:p>
    <w:p>
      <w:r><w:drawing><wp:inline xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"/></w:drawing></w:r>
    </w:p>
    <w:p>
      <w:ins w:id="1" w:author="Reviewer"><w:r><w:t>添削コメント付き段落</w:t></w:r></w:ins>
    </w:p>
    <w:sectPr>
      <w:headerReference w:type="default" r:id="rId2"/>
      <w:footerReference w:type="default" r:id="rId3"/>
      <w:pgSz w:w="11906" w:h="16838"/>
      <w:pgMar w:top="1440" w:right="1440" w:bottom="1440" w:left="1440"/>
      <w:docGrid w:type="linesAndChars" w:linePitch="360" w:charSpace="0"/>
    </w:sectPr>
  </w:body>
</w:document>"#;

        let png_stub: &[u8] = b"\x89PNG\r\n\x1a\nFAKE_SEAL_BYTES";
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut buf);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            for (name, data) in [
                ("[Content_Types].xml", content_types.as_bytes()),
                ("_rels/.rels", rels.as_bytes()),
                ("word/_rels/document.xml.rels", doc_rels.as_bytes()),
                ("word/styles.xml", styles.as_bytes()),
                ("word/header1.xml", header.as_bytes()),
                ("word/footer1.xml", footer.as_bytes()),
                ("word/document.xml", document.as_bytes()),
                ("word/media/seal.png", png_stub),
            ] {
                zip.start_file(name, opts).unwrap();
                zip.write_all(data).unwrap();
            }
            zip.finish().unwrap();
        }
        buf.into_inner()
    }

    #[test]
    fn japanese_sop_round_trip_preserves_formatting_tables_headers_media_and_protected_elements() {
        let original = synthetic_japanese_sop_docx();
        let doc = parse_docx(original.clone()).unwrap();

        assert!(doc.summary.has_headers);
        assert!(doc.summary.has_footers);
        assert!(doc.summary.has_media);
        assert_eq!(doc.summary.table_count, 1);
        assert_eq!(doc.summary.protected_block_count, 3); // ruby, drawing, tracked change
        assert_eq!(doc.summary.editable_slot_count, 5); // title, lead-in, 氏名, 山田太郎, 2-paragraph essay cell

        let mut texts = doc.original_slot_texts();
        assert_eq!(texts[0], "サンプル文書");
        assert_eq!(
            texts[1],
            "【志望動機】私が貴学の工学部を志望した理由は、持続可能な社会基盤を学びたいからです。"
        );
        assert_eq!(texts[2], "氏名");
        assert_eq!(texts[3], "山田 太郎");
        assert_eq!(
            texts[4],
            "第一段落：高校時代に情報工学とAI & 統計を学びました。\n第二段落：入学後は研究室で自然言語処理を専攻したいです。"
        );

        // Edit the mixed-style lead-in paragraph, applicant name, and add a third paragraph in the merged table cell.
        texts[1] = "【志望動機】私が貴学の情報工学科を志望した理由は、持続可能な社会基盤を学びたいからです。".into();
        texts[3] = "佐藤 花子（さとう はなこ）".into();
        texts[4] = "第一段落：高校時代に情報工学とAI & 統計を学びました。\n第二段落：入学後は研究室で生成AIと教育工学を専攻したいです。\n第三段落：将来は日中間の架け橋となる研究者を目指します。".into();

        let saved = doc.encode_with_edits(&texts).unwrap();
        let reopened = parse_docx(saved.clone()).unwrap();
        assert_eq!(reopened.original_slot_texts(), texts);
        assert_eq!(reopened.summary.table_count, 1);
        assert_eq!(reopened.summary.protected_block_count, 3);

        // Verify untouched ZIP parts are 100% byte-for-byte preserved.
        let mut orig_zip = ZipArchive::new(Cursor::new(&original)).unwrap();
        let mut new_zip = ZipArchive::new(Cursor::new(&saved)).unwrap();
        for part in [
            "word/header1.xml",
            "word/footer1.xml",
            "word/styles.xml",
            "word/media/seal.png",
            "word/_rels/document.xml.rels",
            "[Content_Types].xml",
        ] {
            let mut a = Vec::new();
            let mut b = Vec::new();
            orig_zip.by_name(part).unwrap().read_to_end(&mut a).unwrap();
            new_zip.by_name(part).unwrap().read_to_end(&mut b).unwrap();
            assert_eq!(
                a, b,
                "package part {part} must remain byte-for-byte identical"
            );
        }

        // Verify surgical XML preservation inside word/document.xml.
        let xml = &reopened.document_xml;
        // Bold lead-in run kept separate from edited regular body run.
        assert!(xml.contains("<w:r><w:rPr><w:rFonts w:eastAsia=\"游明朝\"/><w:b/></w:rPr><w:t>【志望動機】</w:t></w:r>"));
        // Cloned third paragraph inherited firstLineChars indentation and East Asian font.
        assert!(xml.contains("<w:pPr><w:ind w:firstLineChars=\"100\"/></w:pPr>"));
        assert!(xml.contains("AI &amp; 統計"));
        // Page layout, merged cell span, furigana, drawing, and tracked change preserved verbatim.
        assert!(xml.contains("<w:gridSpan w:val=\"2\"/>"));
        assert!(xml.contains(
            "<w:docGrid w:type=\"linesAndChars\" w:linePitch=\"360\" w:charSpace=\"0\"/>"
        ));
        assert!(xml.contains("<w:ruby>"));
        assert!(xml.contains("<w:drawing>"));
        assert!(xml.contains("<w:ins w:id=\"1\" w:author=\"Reviewer\">"));
    }

    #[test]
    fn empty_table_cell_keeps_valid_ooxml_paragraph_and_rejects_corrupt_encrypted_or_macro_files() {
        let original = synthetic_japanese_sop_docx();
        let doc = parse_docx(original).unwrap();
        let mut texts = doc.original_slot_texts();
        texts[3] = String::new(); // Clear table cell completely.
        let saved = doc.encode_with_edits(&texts).unwrap();
        let reopened = parse_docx(saved).unwrap();
        assert_eq!(reopened.original_slot_texts()[3], "");

        // Encrypted / legacy OLE2 .doc rejected.
        let mut ole = OLE2_MAGIC.to_vec();
        ole.extend_from_slice(b"encrypted payload");
        assert!(parse_docx(ole).unwrap_err().contains("encrypted"));

        // Corrupt / plain text disguised as .docx rejected.
        assert!(parse_docx(b"plain text not a zip".to_vec())
            .unwrap_err()
            .contains("corrupted"));

        // Macro-enabled .docx with vbaProject.bin rejected.
        let mut macro_buf = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut macro_buf);
            let opts = SimpleFileOptions::default();
            zip.start_file("word/document.xml", opts).unwrap();
            zip.write_all(b"<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body><w:p/></w:body></w:document>")
                .unwrap();
            zip.start_file("word/vbaProject.bin", opts).unwrap();
            zip.write_all(b"VBA").unwrap();
            zip.finish().unwrap();
        }
        assert!(parse_docx(macro_buf.into_inner())
            .unwrap_err()
            .contains("Macro-enabled"));
    }

    fn docx_with_body(body: &str) -> Vec<u8> {
        let document = format!(
            "<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body>{body}</w:body></w:document>"
        );
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut buf);
            zip.start_file(DOCUMENT_XML_PATH, SimpleFileOptions::default())
                .unwrap();
            zip.write_all(document.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        buf.into_inner()
    }

    #[test]
    fn two_thousand_paragraph_ranges_rehydrate_only_edited_templates() {
        let body: String = (1..=2000).map(|id| format!(r#"<w:p w:paraId="{id:08x}"><w:r><w:rPr><w:b/></w:rPr><w:t>第{id}段 &amp; 🙂</w:t></w:r></w:p>"#)).collect();
        let mut doc = parse_docx(docx_with_body(&body)).unwrap();
        let slots = doc.editable_slots();
        assert_eq!(slots.len(), 2000);
        assert_eq!(slots[1500].paragraph_id(), Some(1501));
        assert!(slots.iter().all(|s| s.paragraphs[0].range == s.byte_range));
        let mut texts = doc.original_slot_texts();
        texts[1500] = "書き直し & 🙂".into();
        let saved = parse_docx(doc.encode_with_edits(&texts).unwrap()).unwrap();
        assert_eq!(saved.original_slot_texts(), texts);
        assert_eq!(saved.document_xml.matches("<w:b/>").count(), 2000);
        let DocxBlock::Editable(slot) = &mut doc.blocks[1500] else {
            panic!("missing paragraph")
        };
        slot.paragraphs[0].range.end = usize::MAX;
        assert!(doc.encode_with_edits(&texts).is_err());
    }

    #[test]
    fn blank_and_cleared_paragraphs_keep_their_font_for_typed_text() {
        let mark = "<w:rPr><w:rFonts w:eastAsia=\"ＭＳ 明朝\"/><w:sz w:val=\"24\"/></w:rPr>";
        let run = "<w:rPr><w:rFonts w:eastAsia=\"游明朝\"/></w:rPr>";
        let body = format!(
            "<w:tbl><w:tr><w:tc><w:p><w:pPr><w:jc w:val=\"left\"/>{mark}</w:pPr></w:p></w:tc></w:tr></w:tbl>\
             <w:p><w:r>{run}<w:t>本文</w:t></w:r></w:p>\
             <w:p><w:pPr>{mark}</w:pPr><w:r><w:t>既定</w:t></w:r></w:p>"
        );
        let doc = parse_docx(docx_with_body(&body)).unwrap();
        let mut texts = doc.original_slot_texts();
        assert_eq!(texts, ["", "本文", "既定"]);

        // Two lines typed in a blank form cell both take the paragraph mark's font.
        texts[0] = "山田\n太郎".into();
        texts[1] = String::new();
        // A run with no properties of its own must not pick up the mark's.
        texts[2] = "既定値".into();
        let cleared = parse_docx(doc.encode_with_edits(&texts).unwrap()).unwrap();
        let xml = &cleared.document_xml;
        assert!(xml.contains(&format!("<w:r>{mark}<w:t>山田</w:t></w:r>")));
        assert!(xml.contains(&format!("<w:r>{mark}<w:t>太郎</w:t></w:r>")));
        assert!(xml.contains("<w:r><w:t>既定値</w:t></w:r>"));
        assert_eq!(cleared.original_slot_texts(), texts);

        // Text typed after the cleared file was reopened still has its font.
        texts[1] = "再入力".into();
        let retyped = parse_docx(cleared.encode_with_edits(&texts).unwrap()).unwrap();
        assert!(retyped
            .document_xml
            .contains(&format!("<w:r>{run}<w:t>再入力</w:t></w:r>")));
    }

    #[test]
    fn edits_in_two_places_keep_the_formatting_between_them() {
        let bold = "<w:r><w:rPr><w:b/></w:rPr><w:t>重要語</w:t></w:r>";
        let doc = parse_docx(docx_with_body(&format!(
            "<w:p><w:r><w:t>前文です。</w:t></w:r>{bold}<w:r><w:t>後文です。</w:t></w:r></w:p>"
        )))
        .unwrap();
        let edited = "新前文です。重要語後文でした。".to_owned();
        let saved = parse_docx(doc.encode_with_edits(&[edited.clone()]).unwrap()).unwrap();
        assert_eq!(saved.original_slot_texts(), [edited]);
        assert!(saved.document_xml.contains(bold));
        assert_eq!(saved.document_xml.matches("<w:b/>").count(), 1);
    }

    #[test]
    fn joined_paragraphs_edit_like_one_field_and_keep_their_bookmarks() {
        let paragraph = |text: &str| format!("<w:p><w:r><w:t>{text}</w:t></w:r></w:p>");
        let marked = concat!(
            r#"<w:p><w:bookmarkStart w:id="1" w:name="mark"/>"#,
            r#"<w:r><w:t>甲</w:t></w:r><w:bookmarkEnd w:id="1"/></w:p>"#
        );
        let mut doc = parse_docx(docx_with_body(&format!(
            "{marked}{}<w:tbl><w:tr><w:tc>{}</w:tc></w:tr></w:tbl>{}<w:bookmarkEnd w:id=\"9\"/>{}",
            paragraph("乙"),
            paragraph("表"),
            paragraph("丙"),
            paragraph("丁"),
        )))
        .unwrap();
        assert!(doc.can_join(&(0..2)));
        assert!(!doc.can_join(&(0..3)), "a table is in between");
        assert!(!doc.can_join(&(2..4)));
        assert!(!doc.can_join(&(3..5)), "a bookmark is in between");

        assert_eq!(doc.join_paragraphs(&[0..2]), [0, 0, 1, 2, 3]);
        assert_eq!(doc.summary.editable_slot_count, 4);
        let texts = doc.original_slot_texts();
        assert_eq!(texts, ["甲\n乙", "表", "丙", "丁"]);
        let unchanged = parse_docx(doc.encode_with_edits(&texts).unwrap()).unwrap();
        assert_eq!(unchanged.document_xml, doc.document_xml);

        let mut edited = texts.clone();
        edited[0] = "甲\n新\n乙改".into();
        edited[3] = "丁改".into();
        let saved = parse_docx(doc.encode_with_edits(&edited).unwrap()).unwrap();
        assert_eq!(
            saved.original_slot_texts(),
            ["甲", "新", "乙改", "表", "丙", "丁改"]
        );
        edited[0] = "乙".into();
        let saved = parse_docx(doc.encode_with_edits(&edited).unwrap()).unwrap();
        assert_eq!(saved.original_slot_texts(), ["乙", "表", "丙", "丁改"]);
        assert!(saved.document_xml.contains(r#"w:name="mark""#));
    }

    #[test]
    fn tracked_paragraph_marks_are_protected() {
        let doc = parse_docx(docx_with_body(
            "<w:p><w:pPr><w:rPr><w:ins w:id=\"1\" w:author=\"Reviewer\"/></w:rPr></w:pPr><w:r><w:t>追加段落</w:t></w:r></w:p>",
        ))
        .unwrap();
        assert_eq!(doc.summary.editable_slot_count, 0);
        assert_eq!(doc.summary.protected_block_count, 1);
    }

    #[test]
    fn mixed_runs_soft_breaks_control_chars_and_section_break_paragraphs_are_handled_safely() {
        let document = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p>
      <w:r><w:t>通常本文</w:t></w:r>
      <w:r><w:rPr><w:b/></w:rPr><w:t>強調語</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:rPr><w:b/></w:rPr><w:t>【要点】</w:t></w:r>
      <w:r><w:t>一行目</w:t><w:br/><w:t>二行目</w:t></w:r>
    </w:p>
    <w:p>
      <w:pPr><w:sectPr><w:pgSz w:w="16838" w:h="11906"/></w:sectPr></w:pPr>
      <w:r><w:t>セクション区切り付き段落</w:t></w:r>
    </w:p>
    <w:p>
      <w:r><w:rPr><w:b/><w:rPrChange w:id="2" w:author="Reviewer"><w:rPr/></w:rPrChange></w:rPr><w:t>書式変更履歴</w:t></w:r>
    </w:p>
  </w:body>
</w:document>"#;
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut buf);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            zip.start_file("word/document.xml", opts).unwrap();
            zip.write_all(document.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        let doc = parse_docx(buf.into_inner()).unwrap();
        // Section-break paragraph and tracked rPrChange paragraph are protected read-only.
        assert_eq!(doc.summary.editable_slot_count, 2);
        assert_eq!(doc.summary.protected_block_count, 2);

        let mut texts = doc.original_slot_texts();
        // Insert right at the boundary of the plain run (before the bold run) + include CRLF & PDF control chars.
        texts[0] = "通常本文追記\u{000B}\u{000C}強調語".into();
        // Edit the regular second line inside a mixed-run soft-break paragraph.
        texts[1] = "【要点】一行目\r\n二行目改訂".into();

        let saved = doc.encode_with_edits(&texts).unwrap();
        let reopened = parse_docx(saved).unwrap();
        let xml = &reopened.document_xml;

        // Inserted text at the end of the plain run stays unstyled (no bold bleed) and control chars stripped.
        assert!(xml.contains("<w:r><w:t>通常本文</w:t></w:r><w:r><w:t>追記</w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t>強調語</w:t></w:r>"));
        assert!(!xml.contains('\u{000B}'));
        assert!(!xml.contains('\u{000C}'));
        assert!(!xml.contains('\r'));
        // Mixed-run soft-break paragraph preserves bold lead-in AND emits `<w:br/>` for regular text.
        assert!(xml.contains("<w:r><w:rPr><w:b/></w:rPr><w:t>【要点】</w:t></w:r>"));
        assert!(xml.contains("<w:br/>"));
        // Protected section break and tracked rPrChange remain untouched.
        assert!(xml.contains("<w:pgSz w:w=\"16838\" w:h=\"11906\"/>"));
        assert!(xml.contains("w:rPrChange"));
        assert_eq!(reopened.original_slot_texts()[0], "通常本文追記強調語");
        assert_eq!(
            reopened.original_slot_texts()[1],
            "【要点】一行目\n二行目改訂"
        );
    }
}
