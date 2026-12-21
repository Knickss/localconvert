use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, Write};

use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::engines::text_util::{
    inlines_have_visible_content, infer_mime_from_path, normalize_inlines,
};
use crate::engines::xml_util::{
    attr_by_local, attr_by_qname_or_local, decode_general_ref, escape_xml_attr, escape_xml_text,
    image_dimensions_or_default, is_monospace_font, mime_for_media_extension,
    read_zip_entry_bytes, read_zip_entry_string, resolve_zip_relative_path, safe_media_extension,
    MAX_MEDIA_ENTRY_BYTES, MAX_XML_ENTRY_BYTES,
};
use crate::engines::{
    CancellationToken, ConversionContext, DocumentReader, DocumentWriter, PageSize, ReadSeek,
};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::DocFormat;
use crate::ir::{
    Block, DocumentIR, DocumentMeta, EmbeddedImage, Inline, ListItem, ListKind, TableAlignment,
    TableBlock, TableCell, TableRow, TextStyle,
};

const EMU_PER_PT: f32 = 12700.0;
const TWIPS_PER_PT: f32 = 20.0;
const MAX_STYLE_INHERIT_DEPTH: usize = 16;

pub struct DocxReader;

impl DocumentReader for DocxReader {
    fn format(&self) -> DocFormat {
        DocFormat::Docx
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<DocumentIR> {
        read_ooxml_document(input, ctx, DocFormat::Docx)
    }
}

pub struct DocmReader;

impl DocumentReader for DocmReader {
    fn format(&self) -> DocFormat {
        DocFormat::Docm
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<DocumentIR> {
        read_ooxml_document(input, ctx, DocFormat::Docm)
    }
}

pub struct DotxReader;

impl DocumentReader for DotxReader {
    fn format(&self) -> DocFormat {
        DocFormat::Dotx
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<DocumentIR> {
        read_ooxml_document(input, ctx, DocFormat::Dotx)
    }
}

pub struct DocxWriter;

impl DocumentWriter for DocxWriter {
    fn format(&self) -> DocFormat {
        DocFormat::Docx
    }

    fn write(
        &self,
        doc: &DocumentIR,
        output: &mut dyn Write,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<()> {
        write_docx_archive(doc, output, ctx)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelKind {
    Hyperlink,
    Image,
    Other,
}

#[derive(Debug, Clone)]
struct RelTarget {
    kind: RelKind,
    target: String,
    external: bool,
}

#[derive(Debug, Clone, Default)]
struct StyleInfo {
    style_type: String,
    name: Option<String>,
    based_on: Option<String>,
    outline_lvl: Option<u8>,
    num_id: Option<String>,
    ilvl: Option<usize>,
    run_style: TextStyle,
    monospace: bool,
    is_code_block: bool,
    is_block_quote: bool,
    is_code_char: bool,
    heading_level: Option<u8>,
}

#[derive(Debug, Clone, Default)]
struct NumberingMap {
    abstract_levels: HashMap<String, HashMap<usize, ListKind>>,
    nums: HashMap<String, (String, HashMap<usize, ListKind>)>,
}

impl NumberingMap {
    fn lookup(&self, num_id: &str, ilvl: usize) -> ListKind {
        if let Some((abs_id, overrides)) = self.nums.get(num_id) {
            if let Some(kind) = overrides.get(&ilvl) {
                return *kind;
            }
            if let Some(levels) = self.abstract_levels.get(abs_id) {
                if let Some(kind) = levels.get(&ilvl) {
                    return *kind;
                }
            }
        }
        ListKind::Unordered
    }
}

fn read_ooxml_document(
    input: &mut dyn ReadSeek,
    ctx: &ConversionContext<'_>,
    source_format: DocFormat,
) -> ToolkitResult<DocumentIR> {
    ctx.cancel.check()?;
    let mut archive = ZipArchive::new(input).map_err(|err| ToolkitError::MalformedDocument {
        format: source_format,
        reason: format!("Invalid OpenXML ZIP package: {err}"),
    })?;

    let mut meta = DocumentMeta {
        source_format: Some(source_format),
        ..DocumentMeta::default()
    };
    if let Some(core_xml) = read_zip_entry_string(
        &mut archive,
        "docProps/core.xml",
        MAX_XML_ENTRY_BYTES,
        ctx.cancel,
        source_format,
    )? {
        parse_core_properties(&core_xml, &mut meta, ctx.cancel)?;
    }

    let rels = if let Some(rels_xml) = read_zip_entry_string(
        &mut archive,
        "word/_rels/document.xml.rels",
        MAX_XML_ENTRY_BYTES,
        ctx.cancel,
        source_format,
    )? {
        parse_relationships(&rels_xml, ctx.cancel)?
    } else {
        HashMap::new()
    };

    let styles = if let Some(styles_xml) = read_zip_entry_string(
        &mut archive,
        "word/styles.xml",
        MAX_XML_ENTRY_BYTES,
        ctx.cancel,
        source_format,
    )? {
        parse_styles(&styles_xml, ctx.cancel)?
    } else {
        HashMap::new()
    };

    let numbering = if let Some(numbering_xml) = read_zip_entry_string(
        &mut archive,
        "word/numbering.xml",
        MAX_XML_ENTRY_BYTES,
        ctx.cancel,
        source_format,
    )? {
        parse_numbering(&numbering_xml, ctx.cancel)?
    } else {
        NumberingMap::default()
    };

    let document_xml = read_zip_entry_string(
        &mut archive,
        "word/document.xml",
        MAX_XML_ENTRY_BYTES,
        ctx.cancel,
        source_format,
    )?
    .ok_or_else(|| ToolkitError::MalformedDocument {
        format: source_format,
        reason: "Missing required word/document.xml entry".to_string(),
    })?;

    let mut parser = OoxmlBodyParser {
        archive: &mut archive,
        rels: &rels,
        styles: &styles,
        numbering: &numbering,
        cancel: ctx.cancel,
        source_format,
        image_counter: 0,
    };
    let blocks = parser.parse_document(&document_xml)?;
    Ok(DocumentIR { meta, blocks })
}

fn parse_core_properties(
    xml: &str,
    meta: &mut DocumentMeta,
    cancel: &CancellationToken,
) -> ToolkitResult<()> {
    let mut reader = Reader::from_str(xml);
    let mut current: Option<&'static str> = None;
    let mut buf = String::new();
    let mut events = 0usize;

    loop {
        events += 1;
        if events % 256 == 0 {
            cancel.check()?;
        }
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                buf.clear();
                current = match e.local_name().as_ref() {
                    "title" => Some("title"),
                    "creator" => Some("creator"),
                    "subject" => Some("subject"),
                    "language" => Some("language"),
                    _ => None,
                };
            }
            Ok(Event::Text(t)) if current.is_some() => {
                buf.push_str(&t.xml10_content());
            }
            Ok(Event::GeneralRef(r)) if current.is_some() => {
                buf.push_str(&decode_general_ref(&r));
            }
            Ok(Event::CData(c)) if current.is_some() => {
                buf.push_str(&c.xml10_content());
            }
            Ok(Event::End(_)) => {
                if let Some(field) = current.take() {
                    let trimmed = buf.trim().to_string();
                    if !trimmed.is_empty() {
                        match field {
                            "title" => meta.title = Some(trimmed),
                            "creator" => meta.author = Some(trimmed),
                            "subject" => meta.subject = Some(trimmed),
                            "language" => meta.language = Some(trimmed),
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    Ok(())
}

fn parse_relationships(
    xml: &str,
    cancel: &CancellationToken,
) -> ToolkitResult<HashMap<String, RelTarget>> {
    let mut rels = HashMap::new();
    let mut reader = Reader::from_str(xml);
    let mut events = 0usize;

    loop {
        events += 1;
        if events % 256 == 0 {
            cancel.check()?;
        }
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e))
                if e.local_name().as_ref() == "Relationship" =>
            {
                let Some(id) = attr_by_local(&e, "Id") else {
                    continue;
                };
                let rel_type = attr_by_local(&e, "Type").unwrap_or_default();
                let target = attr_by_local(&e, "Target").unwrap_or_default();
                let mode = attr_by_local(&e, "TargetMode").unwrap_or_default();
                let external = mode.eq_ignore_ascii_case("external");

                let type_lower = rel_type.to_ascii_lowercase();
                // Explicitly strip/ignore macros, templates, ActiveX controls, and OLE payloads.
                if type_lower.ends_with("/vbaproject")
                    || type_lower.ends_with("/vbadata")
                    || type_lower.ends_with("/attachedtemplate")
                    || type_lower.ends_with("/oleobject")
                    || type_lower.ends_with("/control")
                    || target.to_ascii_lowercase().contains("vbaproject")
                    || target.to_ascii_lowercase().contains("vbadata")
                {
                    continue;
                }

                let kind = if type_lower.ends_with("/hyperlink") {
                    RelKind::Hyperlink
                } else if type_lower.ends_with("/image") {
                    RelKind::Image
                } else {
                    RelKind::Other
                };
                rels.insert(
                    id,
                    RelTarget {
                        kind,
                        target,
                        external,
                    },
                );
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    Ok(rels)
}

fn parse_styles(xml: &str, cancel: &CancellationToken) -> ToolkitResult<HashMap<String, StyleInfo>> {
    let mut raw: HashMap<String, StyleInfo> = HashMap::new();
    let mut reader = Reader::from_str(xml);
    let mut current_id: Option<String> = None;
    let mut current = StyleInfo::default();
    let mut in_ppr = false;
    let mut in_rpr = false;
    let mut in_numpr = false;
    let mut events = 0usize;

    loop {
        events += 1;
        if events % 256 == 0 {
            cancel.check()?;
        }
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    "style" => {
                        current_id = attr_by_qname_or_local(&e, "w:styleId", "styleId");
                        current = StyleInfo {
                            style_type: attr_by_qname_or_local(&e, "w:type", "type")
                                .unwrap_or_default(),
                            ..StyleInfo::default()
                        };
                        in_ppr = false;
                        in_rpr = false;
                        in_numpr = false;
                    }
                    "pPr" if current_id.is_some() => in_ppr = true,
                    "rPr" if current_id.is_some() => in_rpr = true,
                    "numPr" if in_ppr => in_numpr = true,
                    "name" if current_id.is_some() => {
                        current.name = attr_by_qname_or_local(&e, "w:val", "val");
                    }
                    "basedOn" if current_id.is_some() => {
                        current.based_on = attr_by_qname_or_local(&e, "w:val", "val");
                    }
                    "outlineLvl" if in_ppr => {
                        current.outline_lvl = attr_by_qname_or_local(&e, "w:val", "val")
                            .and_then(|v| v.parse::<u8>().ok());
                    }
                    "numId" if in_numpr => {
                        current.num_id = attr_by_qname_or_local(&e, "w:val", "val");
                    }
                    "ilvl" if in_numpr => {
                        current.ilvl = attr_by_qname_or_local(&e, "w:val", "val")
                            .and_then(|v| v.parse::<usize>().ok());
                    }
                    _ if in_rpr => apply_rpr_element(&e, &mut current.run_style, &mut current.monospace),
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let local = e.local_name();
                match local.as_ref() {
                    "name" if current_id.is_some() => {
                        current.name = attr_by_qname_or_local(&e, "w:val", "val");
                    }
                    "basedOn" if current_id.is_some() => {
                        current.based_on = attr_by_qname_or_local(&e, "w:val", "val");
                    }
                    "outlineLvl" if in_ppr => {
                        current.outline_lvl = attr_by_qname_or_local(&e, "w:val", "val")
                            .and_then(|v| v.parse::<u8>().ok());
                    }
                    "numId" if in_numpr => {
                        current.num_id = attr_by_qname_or_local(&e, "w:val", "val");
                    }
                    "ilvl" if in_numpr => {
                        current.ilvl = attr_by_qname_or_local(&e, "w:val", "val")
                            .and_then(|v| v.parse::<usize>().ok());
                    }
                    _ if in_rpr => apply_rpr_element(&e, &mut current.run_style, &mut current.monospace),
                    _ => {}
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "style" => {
                    if let Some(id) = current_id.take() {
                        raw.insert(id, std::mem::take(&mut current));
                    }
                    in_ppr = false;
                    in_rpr = false;
                    in_numpr = false;
                }
                "pPr" => {
                    in_ppr = false;
                    in_numpr = false;
                }
                "rPr" => in_rpr = false,
                "numPr" => in_numpr = false,
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }

    let mut resolved = HashMap::with_capacity(raw.len());
    for id in raw.keys() {
        let mut chain: Vec<&StyleInfo> = Vec::new();
        let mut cursor = Some(id.as_str());
        while let Some(cid) = cursor {
            if chain.len() >= MAX_STYLE_INHERIT_DEPTH {
                break;
            }
            let Some(info) = raw.get(cid) else {
                break;
            };
            chain.push(info);
            cursor = info.based_on.as_deref();
        }
        chain.reverse();

        let mut merged = StyleInfo::default();
        for info in &chain {
            if !info.style_type.is_empty() {
                merged.style_type = info.style_type.clone();
            }
            if info.name.is_some() {
                merged.name = info.name.clone();
            }
            if info.outline_lvl.is_some() {
                merged.outline_lvl = info.outline_lvl;
            }
            if info.num_id.is_some() {
                merged.num_id = info.num_id.clone();
            }
            if info.ilvl.is_some() {
                merged.ilvl = info.ilvl;
            }
            merge_text_style(&mut merged.run_style, &info.run_style);
            if info.monospace {
                merged.monospace = true;
            }
        }

        if let Some(lvl) = merged.outline_lvl {
            if lvl <= 8 {
                merged.heading_level = Some((lvl + 1).min(6));
            }
        }
        if merged.heading_level.is_none() {
            merged.heading_level = classify_heading_name(id)
                .or_else(|| merged.name.as_deref().and_then(classify_heading_name));
        }
        merged.is_code_block = classify_code_block(id, merged.name.as_deref(), &merged.style_type);
        merged.is_block_quote =
            classify_block_quote(id, merged.name.as_deref(), &merged.style_type);
        merged.is_code_char = classify_code_char(id, merged.name.as_deref(), &merged.style_type);
        resolved.insert(id.clone(), merged);
    }

    Ok(resolved)
}

fn classify_heading_name(raw: &str) -> Option<u8> {
    let lower = raw.trim().to_ascii_lowercase();
    let compact: String = lower
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect();
    match compact.as_str() {
        "heading1" | "title" | "head1" => Some(1),
        "heading2" | "subtitle" | "head2" => Some(2),
        "heading3" | "head3" => Some(3),
        "heading4" | "head4" => Some(4),
        "heading5" | "head5" => Some(5),
        "heading6" | "heading7" | "heading8" | "heading9" | "head6" => Some(6),
        _ => None,
    }
}

fn classify_code_block(id: &str, name: Option<&str>, style_type: &str) -> bool {
    if style_type.eq_ignore_ascii_case("character") {
        return false;
    }
    for candidate in std::iter::once(id).chain(name) {
        let lower = candidate.trim().to_ascii_lowercase();
        let compact: String = lower
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric())
            .collect();
        if matches!(
            compact.as_str(),
            "codeblock" | "code" | "sourcecode" | "preformatted" | "htmlpreformatted" | "verbatim"
        ) {
            return true;
        }
    }
    false
}

fn classify_block_quote(id: &str, name: Option<&str>, style_type: &str) -> bool {
    if style_type.eq_ignore_ascii_case("character") {
        return false;
    }
    for candidate in std::iter::once(id).chain(name) {
        let lower = candidate.trim().to_ascii_lowercase();
        let compact: String = lower
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric())
            .collect();
        if matches!(
            compact.as_str(),
            "quote" | "intensequote" | "blocktext" | "blockquote"
        ) {
            return true;
        }
    }
    false
}

fn classify_code_char(id: &str, name: Option<&str>, _style_type: &str) -> bool {
    for candidate in std::iter::once(id).chain(name) {
        let lower = candidate.trim().to_ascii_lowercase();
        let compact: String = lower
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric())
            .collect();
        if matches!(
            compact.as_str(),
            "codechar" | "verbatimchar" | "htmlcode" | "macrotext" | "inlinecode"
        ) {
            return true;
        }
    }
    false
}

fn merge_text_style(dst: &mut TextStyle, src: &TextStyle) {
    if src.bold {
        dst.bold = true;
    }
    if src.italic {
        dst.italic = true;
    }
    if src.underline {
        dst.underline = true;
    }
    if src.strikethrough {
        dst.strikethrough = true;
    }
    if src.superscript {
        dst.superscript = true;
        dst.subscript = false;
    }
    if src.subscript {
        dst.subscript = true;
        dst.superscript = false;
    }
}

fn parse_toggle_val(element: &BytesStart<'_>) -> bool {
    match attr_by_qname_or_local(element, "w:val", "val") {
        None => true,
        Some(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "none"
        ),
    }
}

fn apply_rpr_element(element: &BytesStart<'_>, style: &mut TextStyle, monospace: &mut bool) {
    match element.local_name().as_ref() {
        "b" | "bCs" => style.bold = parse_toggle_val(element),
        "i" | "iCs" => style.italic = parse_toggle_val(element),
        "u" => style.underline = parse_toggle_val(element),
        "strike" | "dstrike" => style.strikethrough = parse_toggle_val(element),
        "vertAlign" => {
            if let Some(val) = attr_by_qname_or_local(element, "w:val", "val") {
                match val.trim().to_ascii_lowercase().as_str() {
                    "superscript" => {
                        style.superscript = true;
                        style.subscript = false;
                    }
                    "subscript" => {
                        style.subscript = true;
                        style.superscript = false;
                    }
                    _ => {
                        style.superscript = false;
                        style.subscript = false;
                    }
                }
            }
        }
        "rFonts" => {
            for attr_name in ["ascii", "hAnsi", "cs"] {
                if let Some(font) = attr_by_local(element, attr_name) {
                    if is_monospace_font(&font) {
                        *monospace = true;
                    }
                }
            }
        }
        _ => {}
    }
}

fn parse_numbering(xml: &str, cancel: &CancellationToken) -> ToolkitResult<NumberingMap> {
    let mut map = NumberingMap::default();
    let mut reader = Reader::from_str(xml);

    let mut cur_abs: Option<String> = None;
    let mut cur_num: Option<String> = None;
    let mut cur_lvl: Option<usize> = None;
    let mut cur_num_fmt: Option<String> = None;
    let mut cur_start: u32 = 1;
    let mut in_override_lvl = false;
    let mut events = 0usize;

    loop {
        events += 1;
        if events % 256 == 0 {
            cancel.check()?;
        }
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "abstractNum" => {
                    cur_abs = attr_by_qname_or_local(&e, "w:abstractNumId", "abstractNumId");
                }
                "num" => {
                    cur_num = attr_by_qname_or_local(&e, "w:numId", "numId");
                }
                "abstractNumId" if cur_num.is_some() => {
                    if let (Some(num_id), Some(abs_id)) =
                        (&cur_num, attr_by_qname_or_local(&e, "w:val", "val"))
                    {
                        map.nums
                            .entry(num_id.clone())
                            .or_insert_with(|| (abs_id, HashMap::new()));
                    }
                }
                "lvlOverride" if cur_num.is_some() => {
                    cur_lvl = attr_by_qname_or_local(&e, "w:ilvl", "ilvl")
                        .and_then(|v| v.parse::<usize>().ok());
                    in_override_lvl = true;
                    cur_num_fmt = None;
                    cur_start = 1;
                }
                "lvl" if cur_abs.is_some() || in_override_lvl => {
                    cur_lvl = attr_by_qname_or_local(&e, "w:ilvl", "ilvl")
                        .and_then(|v| v.parse::<usize>().ok())
                        .or(cur_lvl);
                    cur_num_fmt = None;
                    cur_start = 1;
                }
                "numFmt" if cur_lvl.is_some() => {
                    cur_num_fmt = attr_by_qname_or_local(&e, "w:val", "val");
                }
                "start" if cur_lvl.is_some() => {
                    if let Some(s) = attr_by_qname_or_local(&e, "w:val", "val")
                        .and_then(|v| v.parse::<u32>().ok())
                    {
                        cur_start = s;
                    }
                }
                "startOverride" if in_override_lvl && cur_lvl.is_some() => {
                    if let Some(s) = attr_by_qname_or_local(&e, "w:val", "val")
                        .and_then(|v| v.parse::<u32>().ok())
                    {
                        cur_start = s;
                        if cur_num_fmt.is_none() {
                            cur_num_fmt = Some("decimal".to_string());
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                "abstractNumId" if cur_num.is_some() => {
                    if let (Some(num_id), Some(abs_id)) =
                        (&cur_num, attr_by_qname_or_local(&e, "w:val", "val"))
                    {
                        map.nums
                            .entry(num_id.clone())
                            .or_insert_with(|| (abs_id, HashMap::new()));
                    }
                }
                "numFmt" if cur_lvl.is_some() => {
                    cur_num_fmt = attr_by_qname_or_local(&e, "w:val", "val");
                }
                "start" if cur_lvl.is_some() => {
                    if let Some(s) = attr_by_qname_or_local(&e, "w:val", "val")
                        .and_then(|v| v.parse::<u32>().ok())
                    {
                        cur_start = s;
                    }
                }
                "startOverride" if in_override_lvl && cur_lvl.is_some() => {
                    if let Some(s) = attr_by_qname_or_local(&e, "w:val", "val")
                        .and_then(|v| v.parse::<u32>().ok())
                    {
                        cur_start = s;
                        if cur_num_fmt.is_none() {
                            cur_num_fmt = Some("decimal".to_string());
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "lvl" => {
                    if let Some(lvl) = cur_lvl {
                        let kind = num_fmt_to_list_kind(cur_num_fmt.as_deref(), cur_start);
                        if in_override_lvl {
                            if let Some(num_id) = &cur_num {
                                if let Some((_, overrides)) = map.nums.get_mut(num_id) {
                                    overrides.insert(lvl, kind);
                                }
                            }
                        } else if let Some(abs_id) = &cur_abs {
                            map.abstract_levels
                                .entry(abs_id.clone())
                                .or_default()
                                .insert(lvl, kind);
                        }
                    }
                    if !in_override_lvl {
                        cur_lvl = None;
                    }
                }
                "lvlOverride" => {
                    if let (Some(num_id), Some(lvl)) = (&cur_num, cur_lvl.take()) {
                        if cur_num_fmt.is_some() {
                            let kind = num_fmt_to_list_kind(cur_num_fmt.as_deref(), cur_start);
                            if let Some((_, overrides)) = map.nums.get_mut(num_id) {
                                overrides.entry(lvl).or_insert(kind);
                            }
                        }
                    }
                    in_override_lvl = false;
                }
                "abstractNum" => {
                    cur_abs = None;
                    cur_lvl = None;
                }
                "num" => {
                    cur_num = None;
                    cur_lvl = None;
                    in_override_lvl = false;
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }

    Ok(map)
}

fn num_fmt_to_list_kind(fmt: Option<&str>, start: u32) -> ListKind {
    match fmt.unwrap_or("bullet").trim().to_ascii_lowercase().as_str() {
        "bullet" | "none" | "" => ListKind::Unordered,
        _ => ListKind::Ordered { start },
    }
}

#[derive(Debug, Clone)]
enum RawItem {
    Block(Block),
    Paragraph {
        inlines: Vec<Inline>,
        heading_level: Option<u8>,
        list_info: Option<(String, usize, ListKind)>,
        is_code_block: bool,
        is_block_quote: bool,
        page_break_before: bool,
        has_bottom_border: bool,
        has_math_para: bool,
        align: TableAlignment,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VMerge {
    Restart,
    Continue,
}

#[derive(Debug, Clone)]
struct RawCell {
    blocks: Vec<Block>,
    colspan: u32,
    v_merge: Option<VMerge>,
    align: TableAlignment,
}

#[derive(Debug, Clone)]
struct RawRow {
    cells: Vec<RawCell>,
    is_header: bool,
}

#[derive(Debug, Clone)]
struct FieldState {
    in_instr: bool,
    in_result: bool,
    instr: String,
    result_inlines: Vec<Inline>,
}

struct OoxmlBodyParser<'a, R: Read + Seek> {
    archive: &'a mut ZipArchive<R>,
    rels: &'a HashMap<String, RelTarget>,
    styles: &'a HashMap<String, StyleInfo>,
    numbering: &'a NumberingMap,
    cancel: &'a CancellationToken,
    source_format: DocFormat,
    image_counter: usize,
}

impl<'a, R: Read + Seek> OoxmlBodyParser<'a, R> {
    fn parse_document(&mut self, xml: &str) -> ToolkitResult<Vec<Block>> {
        let mut reader = Reader::from_str(xml);
        let mut events = 0usize;
        let mut items: Vec<RawItem> = Vec::new();

        loop {
            events += 1;
            if events % 256 == 0 {
                self.cancel.check()?;
            }
            match reader.read_event() {
                Ok(Event::Start(e)) if e.local_name().as_ref() == "body" => {
                    items = self.parse_container(&mut reader, "body")?;
                    break;
                }
                Ok(Event::Eof) => break,
                Err(err) => {
                    return Err(ToolkitError::MalformedDocument {
                        format: self.source_format,
                        reason: format!("Malformed XML in word/document.xml: {err}"),
                    });
                }
                _ => {}
            }
        }

        Ok(group_raw_items(items))
    }

    fn parse_container(
        &mut self,
        reader: &mut Reader<&[u8]>,
        end_tag: &str,
    ) -> ToolkitResult<Vec<RawItem>> {
        let mut items = Vec::new();
        let mut events = 0usize;
        loop {
            events += 1;
            if events % 256 == 0 {
                self.cancel.check()?;
            }
            match reader.read_event() {
                Ok(Event::Start(e)) => {
                    let local = e.local_name().as_ref().to_string();
                    match local.as_str() {
                        "p" => {
                            let parsed = self.parse_paragraph(reader)?;
                            items.extend(parsed);
                        }
                        "tbl" => {
                            let table = self.parse_table(reader)?;
                            items.push(RawItem::Block(Block::Table(table)));
                        }
                        "sdt" | "sdtContent" | "ins" => {
                            let nested = self.parse_container(reader, &local)?;
                            items.extend(nested);
                        }
                        "AlternateContent" => {
                            let nested = self.parse_alternate_content_blocks(reader)?;
                            items.extend(nested);
                        }
                        "del" | "moveFrom" | "sectPr" => {
                            skip_element(reader, &local, self.cancel)?;
                        }
                        _ => {}
                    }
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == end_tag => break,
                Ok(Event::Eof) => break,
                Err(err) => {
                    return Err(ToolkitError::MalformedDocument {
                        format: self.source_format,
                        reason: format!("XML parse error in word/document.xml: {err}"),
                    });
                }
                _ => {}
            }
        }
        Ok(items)
    }

    fn parse_alternate_content_blocks(
        &mut self,
        reader: &mut Reader<&[u8]>,
    ) -> ToolkitResult<Vec<RawItem>> {
        let mut items = Vec::new();
        let mut took_choice = false;
        loop {
            self.cancel.check()?;
            match reader.read_event() {
                Ok(Event::Start(e)) => {
                    let local = e.local_name().as_ref().to_string();
                    if local == "Choice" && !took_choice {
                        took_choice = true;
                        items.extend(self.parse_container(reader, "Choice")?);
                    } else if local == "Fallback" && !took_choice {
                        items.extend(self.parse_container(reader, "Fallback")?);
                    } else {
                        skip_element(reader, &local, self.cancel)?;
                    }
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == "AlternateContent" => break,
                Ok(Event::Eof) => break,
                Err(err) => {
                    return Err(ToolkitError::MalformedDocument {
                        format: self.source_format,
                        reason: format!("XML error inside AlternateContent: {err}"),
                    });
                }
                _ => {}
            }
        }
        Ok(items)
    }

    fn parse_paragraph(&mut self, reader: &mut Reader<&[u8]>) -> ToolkitResult<Vec<RawItem>> {
        let mut p_style_id: Option<String> = None;
        let mut direct_outline_lvl: Option<u8> = None;
        let mut direct_num_id: Option<String> = None;
        let mut direct_ilvl: Option<usize> = None;
        let mut page_break_before = false;
        let mut has_bottom_border = false;
        let mut align = TableAlignment::Auto;

        let mut inlines: Vec<Inline> = Vec::new();
        let mut out_items: Vec<RawItem> = Vec::new();
        let mut link_stack: Vec<(String, Vec<Inline>)> = Vec::new();
        let mut field_stack: Vec<FieldState> = Vec::new();

        let mut in_ppr = false;
        let mut in_numpr = false;
        let mut in_pbdr = false;
        let mut in_run = false;
        let mut in_rpr = false;
        let mut in_t = false;
        let mut in_instr_text = false;
        let mut in_math = false;
        let mut in_math_t = false;
        let mut math_para_depth = 0usize;
        let mut saw_math_para = false;
        let mut math_buf = String::new();
        let mut text_buf = String::new();
        let mut instr_buf = String::new();

        let mut run_style = TextStyle::default();
        let mut run_monospace = false;
        let mut run_code_char = false;

        let mut events = 0usize;
        loop {
            events += 1;
            if events % 256 == 0 {
                self.cancel.check()?;
            }
            match reader.read_event() {
                Ok(Event::Start(e)) => {
                    let local = e.local_name().as_ref().to_string();
                    match local.as_str() {
                        "del" | "moveFrom" | "bookmarkStart" | "bookmarkEnd" | "proofErr" => {
                            skip_element(reader, &local, self.cancel)?;
                        }
                        "pPr" => in_ppr = true,
                        "numPr" if in_ppr => in_numpr = true,
                        "pBdr" if in_ppr => in_pbdr = true,
                        "pStyle" if in_ppr => {
                            p_style_id = attr_by_qname_or_local(&e, "w:val", "val");
                        }
                        "outlineLvl" if in_ppr => {
                            direct_outline_lvl = attr_by_qname_or_local(&e, "w:val", "val")
                                .and_then(|v| v.parse::<u8>().ok());
                        }
                        "numId" if in_numpr => {
                            direct_num_id = attr_by_qname_or_local(&e, "w:val", "val");
                        }
                        "ilvl" if in_numpr => {
                            direct_ilvl = attr_by_qname_or_local(&e, "w:val", "val")
                                .and_then(|v| v.parse::<usize>().ok());
                        }
                        "pageBreakBefore" if in_ppr => {
                            page_break_before = parse_toggle_val(&e);
                        }
                        "bottom" if in_pbdr => {
                            let val = attr_by_qname_or_local(&e, "w:val", "val")
                                .unwrap_or_default()
                                .to_ascii_lowercase();
                            if !val.is_empty() && val != "none" && val != "nil" {
                                has_bottom_border = true;
                            }
                        }
                        "jc" if in_ppr => {
                            align = parse_alignment(&e);
                        }
                        "hyperlink" => {
                            let url = resolve_hyperlink_element(&e, self.rels);
                            if let Some(url) = url {
                                link_stack.push((url, Vec::new()));
                            }
                        }
                        "fldSimple" => {
                            let instr = attr_by_qname_or_local(&e, "w:instr", "instr")
                                .unwrap_or_default();
                            if let Some(url) = extract_hyperlink_field_url(&instr) {
                                link_stack.push((url, Vec::new()));
                            } else {
                                link_stack.push((String::new(), Vec::new()));
                            }
                        }
                        "r" => {
                            in_run = true;
                            run_style = TextStyle::default();
                            run_monospace = false;
                            run_code_char = false;
                            if let Some(sid) = &p_style_id {
                                if let Some(s) = self.styles.get(sid) {
                                    merge_text_style(&mut run_style, &s.run_style);
                                }
                            }
                        }
                        "rPr" if in_run && !in_ppr => in_rpr = true,
                        "rStyle" if in_rpr => {
                            if let Some(sid) = attr_by_qname_or_local(&e, "w:val", "val") {
                                if let Some(s) = self.styles.get(&sid) {
                                    merge_text_style(&mut run_style, &s.run_style);
                                    if s.monospace {
                                        run_monospace = true;
                                    }
                                    if s.is_code_char {
                                        run_code_char = true;
                                    }
                                }
                            }
                        }
                        _ if in_rpr => {
                            apply_rpr_element(&e, &mut run_style, &mut run_monospace);
                        }
                        "t" if in_run && !in_math => {
                            in_t = true;
                            text_buf.clear();
                        }
                        "instrText" if in_run => {
                            in_instr_text = true;
                            instr_buf.clear();
                        }
                        "fldChar" if in_run => {
                            handle_fld_char(&e, &mut field_stack, &mut inlines, &mut link_stack);
                        }
                        "drawing" | "pict" => {
                            let is_drawing = local == "drawing";
                            let img = if is_drawing {
                                self.parse_drawing(reader)?
                            } else {
                                self.parse_pict(reader)?
                            };
                            if let Some(image) = img {
                                push_inline(
                                    Inline::Image(image),
                                    &mut inlines,
                                    &mut link_stack,
                                    &mut field_stack,
                                );
                            }
                        }
                        "AlternateContent" => {
                            if let Some(image) = self.parse_alternate_content_inline(reader)? {
                                push_inline(
                                    Inline::Image(image),
                                    &mut inlines,
                                    &mut link_stack,
                                    &mut field_stack,
                                );
                            }
                        }
                        "oMathPara" => {
                            math_para_depth += 1;
                            saw_math_para = true;
                        }
                        "oMath" => {
                            in_math = true;
                            math_buf.clear();
                        }
                        "t" if in_math => {
                            in_math_t = true;
                        }
                        _ => {}
                    }
                }
                Ok(Event::Empty(e)) => {
                    let local_name = e.local_name();
                    let local = local_name.as_ref();
                    match local {
                        "pStyle" if in_ppr => {
                            p_style_id = attr_by_qname_or_local(&e, "w:val", "val");
                        }
                        "outlineLvl" if in_ppr => {
                            direct_outline_lvl = attr_by_qname_or_local(&e, "w:val", "val")
                                .and_then(|v| v.parse::<u8>().ok());
                        }
                        "numId" if in_numpr => {
                            direct_num_id = attr_by_qname_or_local(&e, "w:val", "val");
                        }
                        "ilvl" if in_numpr => {
                            direct_ilvl = attr_by_qname_or_local(&e, "w:val", "val")
                                .and_then(|v| v.parse::<usize>().ok());
                        }
                        "pageBreakBefore" if in_ppr => {
                            page_break_before = parse_toggle_val(&e);
                        }
                        "bottom" if in_pbdr => {
                            let val = attr_by_qname_or_local(&e, "w:val", "val")
                                .unwrap_or_default()
                                .to_ascii_lowercase();
                            if !val.is_empty() && val != "none" && val != "nil" {
                                has_bottom_border = true;
                            }
                        }
                        "jc" if in_ppr => {
                            align = parse_alignment(&e);
                        }
                        "rStyle" if in_rpr => {
                            if let Some(sid) = attr_by_qname_or_local(&e, "w:val", "val") {
                                if let Some(s) = self.styles.get(&sid) {
                                    merge_text_style(&mut run_style, &s.run_style);
                                    if s.monospace {
                                        run_monospace = true;
                                    }
                                    if s.is_code_char {
                                        run_code_char = true;
                                    }
                                }
                            }
                        }
                        _ if in_rpr => {
                            apply_rpr_element(&e, &mut run_style, &mut run_monospace);
                        }
                        "fldChar" if in_run => {
                            handle_fld_char(&e, &mut field_stack, &mut inlines, &mut link_stack);
                        }
                        "tab" if in_run => {
                            push_text_inline(
                                "\t".to_string(),
                                run_style,
                                run_code_char || run_monospace,
                                is_style_code_block(p_style_id.as_deref(), self.styles),
                                &mut inlines,
                                &mut link_stack,
                                &mut field_stack,
                            );
                        }
                        "noBreakHyphen" if in_run => {
                            push_text_inline(
                                "-".to_string(),
                                run_style,
                                run_code_char || run_monospace,
                                is_style_code_block(p_style_id.as_deref(), self.styles),
                                &mut inlines,
                                &mut link_stack,
                                &mut field_stack,
                            );
                        }
                        "br" | "cr" if in_run => {
                            let br_type = attr_by_qname_or_local(&e, "w:type", "type")
                                .unwrap_or_default()
                                .to_ascii_lowercase();
                            if br_type == "page" {
                                if inlines_have_visible_content(&inlines) {
                                    out_items.push(build_raw_paragraph(
                                        std::mem::take(&mut inlines),
                                        p_style_id.as_deref(),
                                        direct_outline_lvl,
                                        direct_num_id.as_deref(),
                                        direct_ilvl,
                                        page_break_before,
                                        false,
                                        false,
                                        align,
                                        self.styles,
                                        self.numbering,
                                    ));
                                    page_break_before = false;
                                } else {
                                    inlines.clear();
                                }
                                out_items.push(RawItem::Block(Block::PageBreak));
                            } else {
                                push_inline(
                                    Inline::LineBreak,
                                    &mut inlines,
                                    &mut link_stack,
                                    &mut field_stack,
                                );
                            }
                        }
                        "imagedata" => {
                            if let Some(rel_id) = attr_by_qname_or_local(&e, "r:id", "id") {
                                if let Some(img) = self.load_image_rel(&rel_id, None, None, "")? {
                                    push_inline(
                                        Inline::Image(img),
                                        &mut inlines,
                                        &mut link_stack,
                                        &mut field_stack,
                                    );
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Event::Text(t)) => {
                    let content = t.xml10_content();
                    if in_t {
                        text_buf.push_str(&content);
                    } else if in_instr_text {
                        instr_buf.push_str(&content);
                    } else if in_math_t {
                        math_buf.push_str(&content);
                    }
                }
                Ok(Event::GeneralRef(r)) => {
                    let decoded = decode_general_ref(&r);
                    if in_t {
                        text_buf.push_str(&decoded);
                    } else if in_instr_text {
                        instr_buf.push_str(&decoded);
                    } else if in_math_t {
                        math_buf.push_str(&decoded);
                    }
                }
                Ok(Event::CData(c)) => {
                    let content = c.xml10_content();
                    if in_t {
                        text_buf.push_str(&content);
                    } else if in_instr_text {
                        instr_buf.push_str(&content);
                    } else if in_math_t {
                        math_buf.push_str(&content);
                    }
                }
                Ok(Event::End(e)) => match e.local_name().as_ref() {
                    "t" if in_t => {
                        in_t = false;
                        if !text_buf.is_empty() {
                            push_text_inline(
                                std::mem::take(&mut text_buf),
                                run_style,
                                run_code_char || run_monospace,
                                is_style_code_block(p_style_id.as_deref(), self.styles),
                                &mut inlines,
                                &mut link_stack,
                                &mut field_stack,
                            );
                        }
                    }
                    "t" if in_math_t => {
                        in_math_t = false;
                    }
                    "oMath" if in_math => {
                        in_math = false;
                        let expr = math_buf.trim().to_string();
                        if !expr.is_empty() {
                            push_inline(
                                Inline::MathInline(expr),
                                &mut inlines,
                                &mut link_stack,
                                &mut field_stack,
                            );
                        }
                    }
                    "oMathPara" if math_para_depth > 0 => {
                        math_para_depth -= 1;
                    }
                    "instrText" if in_instr_text => {
                        in_instr_text = false;
                        if let Some(top) = field_stack.last_mut() {
                            if top.in_instr {
                                top.instr.push_str(&instr_buf);
                            }
                        }
                        instr_buf.clear();
                    }
                    "rPr" if in_rpr => in_rpr = false,
                    "r" if in_run => in_run = false,
                    "numPr" if in_numpr => in_numpr = false,
                    "pBdr" if in_pbdr => in_pbdr = false,
                    "pPr" if in_ppr => {
                        in_ppr = false;
                        in_numpr = false;
                        in_pbdr = false;
                    }
                    "hyperlink" | "fldSimple" => {
                        if let Some((url, text)) = link_stack.pop() {
                            if url.is_empty() {
                                for item in text {
                                    push_inline(item, &mut inlines, &mut link_stack, &mut field_stack);
                                }
                            } else {
                                push_inline(
                                    Inline::Link {
                                        text: normalize_inlines(text),
                                        url,
                                        title: None,
                                    },
                                    &mut inlines,
                                    &mut link_stack,
                                    &mut field_stack,
                                );
                            }
                        }
                    }
                    "p" => break,
                    _ => {}
                },
                Ok(Event::Eof) => break,
                Err(err) => {
                    return Err(ToolkitError::MalformedDocument {
                        format: self.source_format,
                        reason: format!("XML parse error inside paragraph: {err}"),
                    });
                }
                _ => {}
            }
        }

        // Flush any unclosed hyperlink/field frames gracefully.
        while let Some((url, text)) = link_stack.pop() {
            if url.is_empty() {
                inlines.extend(text);
            } else {
                inlines.push(Inline::Link {
                    text: normalize_inlines(text),
                    url,
                    title: None,
                });
            }
        }

        if page_break_before && out_items.is_empty() {
            out_items.push(RawItem::Block(Block::PageBreak));
            page_break_before = false;
        }

        let para = build_raw_paragraph(
            inlines,
            p_style_id.as_deref(),
            direct_outline_lvl,
            direct_num_id.as_deref(),
            direct_ilvl,
            page_break_before,
            has_bottom_border,
            saw_math_para,
            align,
            self.styles,
            self.numbering,
        );
        out_items.push(para);
        Ok(out_items)
    }

    fn parse_alternate_content_inline(
        &mut self,
        reader: &mut Reader<&[u8]>,
    ) -> ToolkitResult<Option<EmbeddedImage>> {
        let mut image = None;
        let mut took_choice = false;
        loop {
            self.cancel.check()?;
            match reader.read_event() {
                Ok(Event::Start(e)) => {
                    let local = e.local_name().as_ref().to_string();
                    if local == "Choice" && !took_choice {
                        took_choice = true;
                        image = self.scan_inline_image(reader, "Choice")?;
                    } else if local == "Fallback" && !took_choice {
                        image = self.scan_inline_image(reader, "Fallback")?;
                    } else {
                        skip_element(reader, &local, self.cancel)?;
                    }
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == "AlternateContent" => break,
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
        }
        Ok(image)
    }

    fn scan_inline_image(
        &mut self,
        reader: &mut Reader<&[u8]>,
        end_tag: &str,
    ) -> ToolkitResult<Option<EmbeddedImage>> {
        let mut image = None;
        loop {
            self.cancel.check()?;
            match reader.read_event() {
                Ok(Event::Start(e)) => {
                    let local = e.local_name().as_ref().to_string();
                    if local == "drawing" {
                        if image.is_none() {
                            image = self.parse_drawing(reader)?;
                        } else {
                            skip_element(reader, "drawing", self.cancel)?;
                        }
                    } else if local == "pict" {
                        if image.is_none() {
                            image = self.parse_pict(reader)?;
                        } else {
                            skip_element(reader, "pict", self.cancel)?;
                        }
                    }
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == end_tag => break,
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
        }
        Ok(image)
    }

    fn parse_drawing(&mut self, reader: &mut Reader<&[u8]>) -> ToolkitResult<Option<EmbeddedImage>> {
        let mut width_pt: Option<f32> = None;
        let mut height_pt: Option<f32> = None;
        let mut alt = String::new();
        let mut embed_rel_id: Option<String> = None;

        loop {
            self.cancel.check()?;
            match reader.read_event() {
                Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                    match e.local_name().as_ref() {
                        "extent" => {
                            if width_pt.is_none() {
                                width_pt = attr_by_local(&e, "cx")
                                    .and_then(|v| v.parse::<f32>().ok())
                                    .filter(|&cx| cx > 0.0)
                                    .map(|cx| cx / EMU_PER_PT);
                            }
                            if height_pt.is_none() {
                                height_pt = attr_by_local(&e, "cy")
                                    .and_then(|v| v.parse::<f32>().ok())
                                    .filter(|&cy| cy > 0.0)
                                    .map(|cy| cy / EMU_PER_PT);
                            }
                        }
                        "docPr" if alt.is_empty() => {
                            alt = attr_by_local(&e, "descr")
                                .filter(|s| !s.trim().is_empty())
                                .or_else(|| {
                                    attr_by_local(&e, "title").filter(|s| !s.trim().is_empty())
                                })
                                .or_else(|| {
                                    attr_by_local(&e, "name").filter(|s| !s.trim().is_empty())
                                })
                                .unwrap_or_default();
                        }
                        "blip" if embed_rel_id.is_none() => {
                            embed_rel_id = attr_by_qname_or_local(&e, "r:embed", "embed");
                        }
                        _ => {}
                    }
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == "drawing" => break,
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
        }

        if let Some(rel_id) = embed_rel_id {
            self.load_image_rel(&rel_id, width_pt, height_pt, &alt)
        } else {
            Ok(None)
        }
    }

    fn parse_pict(&mut self, reader: &mut Reader<&[u8]>) -> ToolkitResult<Option<EmbeddedImage>> {
        let mut rel_id: Option<String> = None;
        let mut alt = String::new();
        loop {
            self.cancel.check()?;
            match reader.read_event() {
                Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                    if e.local_name().as_ref() == "imagedata" && rel_id.is_none() {
                        rel_id = attr_by_qname_or_local(&e, "r:id", "id");
                        if let Some(title) = attr_by_local(&e, "title") {
                            alt = title;
                        }
                    }
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == "pict" => break,
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
        }
        if let Some(id) = rel_id {
            self.load_image_rel(&id, None, None, &alt)
        } else {
            Ok(None)
        }
    }

    fn load_image_rel(
        &mut self,
        rel_id: &str,
        width_pt: Option<f32>,
        height_pt: Option<f32>,
        alt: &str,
    ) -> ToolkitResult<Option<EmbeddedImage>> {
        let Some(rel) = self.rels.get(rel_id) else {
            return Ok(None);
        };
        if rel.kind != RelKind::Image || rel.external {
            return Ok(None);
        }
        let Some(zip_path) = resolve_zip_relative_path("word", &rel.target) else {
            return Ok(None);
        };
        let Some(data) = read_zip_entry_bytes(
            self.archive,
            &zip_path,
            MAX_MEDIA_ENTRY_BYTES,
            self.cancel,
            self.source_format,
        )?
        else {
            return Ok(None);
        };

        self.image_counter += 1;
        let filename = zip_path.rsplit('/').next().map(|s| s.to_string());
        let mime_type = infer_mime_from_path(&zip_path);
        Ok(Some(EmbeddedImage {
            id: format!("img_{}", self.image_counter),
            mime_type,
            filename,
            data,
            alt: alt.to_string(),
            width_pt,
            height_pt,
        }))
    }

    fn parse_table(&mut self, reader: &mut Reader<&[u8]>) -> ToolkitResult<TableBlock> {
        let mut raw_rows: Vec<RawRow> = Vec::new();
        loop {
            self.cancel.check()?;
            match reader.read_event() {
                Ok(Event::Start(e)) => {
                    let local = e.local_name().as_ref().to_string();
                    match local.as_str() {
                        "tr" => {
                            let row = self.parse_table_row(reader)?;
                            raw_rows.push(row);
                        }
                        "tblPr" | "tblGrid" => skip_element(reader, &local, self.cancel)?,
                        _ => {}
                    }
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == "tbl" => break,
                Ok(Event::Eof) => break,
                Err(err) => {
                    return Err(ToolkitError::MalformedDocument {
                        format: self.source_format,
                        reason: format!("XML error inside table: {err}"),
                    });
                }
                _ => {}
            }
        }

        let mut header_raw = Vec::new();
        let mut body_raw = Vec::new();
        for row in raw_rows {
            if row.is_header {
                header_raw.push(row);
            } else {
                body_raw.push(row);
            }
        }

        let alignments = header_raw
            .first()
            .or_else(|| body_raw.first())
            .map(|row| {
                let mut cols = Vec::new();
                for cell in &row.cells {
                    let span = cell.colspan.max(1) as usize;
                    for _ in 0..span {
                        cols.push(cell.align);
                    }
                }
                cols
            })
            .unwrap_or_default();

        Ok(TableBlock {
            headers: finalize_table_rows(header_raw, true),
            rows: finalize_table_rows(body_raw, false),
            alignments,
        })
    }

    fn parse_table_row(&mut self, reader: &mut Reader<&[u8]>) -> ToolkitResult<RawRow> {
        let mut is_header = false;
        let mut cells = Vec::new();
        let mut in_trpr = false;

        loop {
            self.cancel.check()?;
            match reader.read_event() {
                Ok(Event::Start(e)) => match e.local_name().as_ref() {
                    "trPr" => in_trpr = true,
                    "tblHeader" if in_trpr => is_header = parse_toggle_val(&e),
                    "tc" => cells.push(self.parse_table_cell(reader)?),
                    _ => {}
                },
                Ok(Event::Empty(e)) => {
                    if e.local_name().as_ref() == "tblHeader" && in_trpr {
                        is_header = parse_toggle_val(&e);
                    }
                }
                Ok(Event::End(e)) => match e.local_name().as_ref() {
                    "trPr" => in_trpr = false,
                    "tr" => break,
                    _ => {}
                },
                Ok(Event::Eof) => break,
                Err(err) => {
                    return Err(ToolkitError::MalformedDocument {
                        format: self.source_format,
                        reason: format!("XML error inside table row: {err}"),
                    });
                }
                _ => {}
            }
        }

        Ok(RawRow { cells, is_header })
    }

    fn parse_table_cell(&mut self, reader: &mut Reader<&[u8]>) -> ToolkitResult<RawCell> {
        let mut colspan = 1u32;
        let mut v_merge: Option<VMerge> = None;
        let mut in_tcpr = false;
        let mut items: Vec<RawItem> = Vec::new();

        loop {
            self.cancel.check()?;
            match reader.read_event() {
                Ok(Event::Start(e)) => {
                    let local = e.local_name().as_ref().to_string();
                    match local.as_str() {
                        "tcPr" => in_tcpr = true,
                        "gridSpan" if in_tcpr => {
                            if let Some(span) = attr_by_qname_or_local(&e, "w:val", "val")
                                .and_then(|v| v.parse::<u32>().ok())
                            {
                                colspan = span.max(1);
                            }
                        }
                        "vMerge" if in_tcpr => {
                            let val = attr_by_qname_or_local(&e, "w:val", "val")
                                .unwrap_or_default()
                                .to_ascii_lowercase();
                            v_merge = Some(if val == "restart" {
                                VMerge::Restart
                            } else {
                                VMerge::Continue
                            });
                        }
                        "p" => items.extend(self.parse_paragraph(reader)?),
                        "tbl" => items.push(RawItem::Block(Block::Table(self.parse_table(reader)?))),
                        "sdt" | "sdtContent" => {
                            items.extend(self.parse_container(reader, &local)?);
                        }
                        _ => {}
                    }
                }
                Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                    "gridSpan" if in_tcpr => {
                        if let Some(span) = attr_by_qname_or_local(&e, "w:val", "val")
                            .and_then(|v| v.parse::<u32>().ok())
                        {
                            colspan = span.max(1);
                        }
                    }
                    "vMerge" if in_tcpr => {
                        let val = attr_by_qname_or_local(&e, "w:val", "val")
                            .unwrap_or_default()
                            .to_ascii_lowercase();
                        v_merge = Some(if val == "restart" {
                            VMerge::Restart
                        } else {
                            VMerge::Continue
                        });
                    }
                    _ => {}
                },
                Ok(Event::End(e)) => match e.local_name().as_ref() {
                    "tcPr" => in_tcpr = false,
                    "tc" => break,
                    _ => {}
                },
                Ok(Event::Eof) => break,
                Err(err) => {
                    return Err(ToolkitError::MalformedDocument {
                        format: self.source_format,
                        reason: format!("XML error inside table cell: {err}"),
                    });
                }
                _ => {}
            }
        }

        let align = items
            .iter()
            .find_map(|item| match item {
                RawItem::Paragraph { align, .. } => Some(*align),
                _ => None,
            })
            .unwrap_or(TableAlignment::Auto);

        Ok(RawCell {
            blocks: group_raw_items(items),
            colspan,
            v_merge,
            align,
        })
    }
}

fn finalize_table_rows(raw_rows: Vec<RawRow>, is_header: bool) -> Vec<TableRow> {
    let mut rows: Vec<TableRow> = Vec::with_capacity(raw_rows.len());
    // Maps grid column index -> (row_idx, cell_idx) of an active vertically merged cell.
    let mut active_vmerge: HashMap<u32, (usize, usize)> = HashMap::new();

    for raw_row in raw_rows {
        let mut cells: Vec<TableCell> = Vec::new();
        let mut col = 0u32;
        let row_idx = rows.len();

        for raw_cell in raw_row.cells {
            let span = raw_cell.colspan.max(1);
            if raw_cell.v_merge == Some(VMerge::Continue) {
                if let Some(&(origin_row, origin_cell)) = active_vmerge.get(&col) {
                    if let Some(target) = rows
                        .get_mut(origin_row)
                        .and_then(|r| r.cells.get_mut(origin_cell))
                    {
                        target.rowspan += 1;
                    }
                    col += span;
                    continue;
                }
            }

            let cell_idx = cells.len();
            cells.push(TableCell {
                blocks: raw_cell.blocks,
                is_header,
                colspan: span,
                rowspan: 1,
            });

            if raw_cell.v_merge == Some(VMerge::Restart) {
                for offset in 0..span {
                    active_vmerge.insert(col + offset, (row_idx, cell_idx));
                }
            } else {
                for offset in 0..span {
                    active_vmerge.remove(&(col + offset));
                }
            }
            col += span;
        }

        rows.push(TableRow { cells });
    }

    rows
}

fn skip_element(
    reader: &mut Reader<&[u8]>,
    target: &str,
    cancel: &CancellationToken,
) -> ToolkitResult<()> {
    let mut depth = 1usize;
    let mut events = 0usize;
    while depth > 0 {
        events += 1;
        if events % 256 == 0 {
            cancel.check()?;
        }
        match reader.read_event() {
            Ok(Event::Start(e)) if e.local_name().as_ref() == target => depth += 1,
            Ok(Event::End(e)) if e.local_name().as_ref() == target => depth -= 1,
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    Ok(())
}

fn parse_alignment(element: &BytesStart<'_>) -> TableAlignment {
    match attr_by_qname_or_local(element, "w:val", "val")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "center" => TableAlignment::Center,
        "right" | "end" => TableAlignment::Right,
        "left" | "start" => TableAlignment::Left,
        _ => TableAlignment::Auto,
    }
}

fn resolve_hyperlink_element(
    element: &BytesStart<'_>,
    rels: &HashMap<String, RelTarget>,
) -> Option<String> {
    if let Some(rel_id) = attr_by_qname_or_local(element, "r:id", "id") {
        if let Some(rel) = rels.get(&rel_id) {
            if rel.kind == RelKind::Hyperlink {
                return Some(rel.target.clone());
            }
        }
    }
    attr_by_qname_or_local(element, "w:anchor", "anchor").map(|anchor| format!("#{anchor}"))
}

fn extract_hyperlink_field_url(instr: &str) -> Option<String> {
    let trimmed = instr.trim();
    let upper = trimmed.to_ascii_uppercase();
    let idx = upper.find("HYPERLINK")?;
    let rest = trimmed[idx + "HYPERLINK".len()..].trim();
    if let Some(after_quote) = rest.strip_prefix('"') {
        let end = after_quote.find('"')?;
        return Some(after_quote[..end].to_string());
    }
    let first = rest.split_whitespace().next()?;
    if !first.is_empty() && !first.starts_with('\\') {
        Some(first.to_string())
    } else {
        None
    }
}

fn handle_fld_char(
    element: &BytesStart<'_>,
    field_stack: &mut Vec<FieldState>,
    inlines: &mut Vec<Inline>,
    link_stack: &mut Vec<(String, Vec<Inline>)>,
) {
    let kind = attr_by_qname_or_local(element, "w:fldCharType", "fldCharType")
        .unwrap_or_default()
        .to_ascii_lowercase();
    match kind.as_str() {
        "begin" => field_stack.push(FieldState {
            in_instr: true,
            in_result: false,
            instr: String::new(),
            result_inlines: Vec::new(),
        }),
        "separate" => {
            if let Some(top) = field_stack.last_mut() {
                top.in_instr = false;
                top.in_result = true;
            }
        }
        "end" => {
            if let Some(finished) = field_stack.pop() {
                let maybe_url = extract_hyperlink_field_url(&finished.instr);
                if let Some(url) = maybe_url {
                    let text = normalize_inlines(finished.result_inlines);
                    push_inline(
                        Inline::Link {
                            text,
                            url,
                            title: None,
                        },
                        inlines,
                        link_stack,
                        field_stack,
                    );
                } else {
                    for item in finished.result_inlines {
                        push_inline(item, inlines, link_stack, field_stack);
                    }
                }
            }
        }
        _ => {}
    }
}

fn push_inline(
    inline: Inline,
    inlines: &mut Vec<Inline>,
    link_stack: &mut [(String, Vec<Inline>)],
    field_stack: &mut [FieldState],
) {
    if let Some(top) = field_stack.last_mut() {
        if top.in_result {
            top.result_inlines.push(inline);
            return;
        }
        if top.in_instr {
            return;
        }
    }
    if let Some((_, buf)) = link_stack.last_mut() {
        buf.push(inline);
    } else {
        inlines.push(inline);
    }
}

fn push_text_inline(
    text: String,
    style: TextStyle,
    is_code_run: bool,
    in_code_block: bool,
    inlines: &mut Vec<Inline>,
    link_stack: &mut [(String, Vec<Inline>)],
    field_stack: &mut [FieldState],
) {
    let inline = if is_code_run && !in_code_block {
        Inline::Code(text)
    } else {
        Inline::Text { text, style }
    };
    push_inline(inline, inlines, link_stack, field_stack);
}

fn is_style_code_block(p_style_id: Option<&str>, styles: &HashMap<String, StyleInfo>) -> bool {
    p_style_id
        .and_then(|sid| styles.get(sid))
        .is_some_and(|s| s.is_code_block)
}

#[allow(clippy::too_many_arguments)]
fn build_raw_paragraph(
    inlines: Vec<Inline>,
    p_style_id: Option<&str>,
    direct_outline_lvl: Option<u8>,
    direct_num_id: Option<&str>,
    direct_ilvl: Option<usize>,
    page_break_before: bool,
    has_bottom_border: bool,
    has_math_para: bool,
    align: TableAlignment,
    styles: &HashMap<String, StyleInfo>,
    numbering: &NumberingMap,
) -> RawItem {
    let style = p_style_id.and_then(|id| styles.get(id));
    let heading_level = direct_outline_lvl
        .filter(|&lvl| lvl <= 8)
        .map(|lvl| (lvl + 1).min(6))
        .or_else(|| style.and_then(|s| s.heading_level));
    let is_code_block = style.is_some_and(|s| s.is_code_block);
    let is_block_quote = style.is_some_and(|s| s.is_block_quote);

    let effective_num_id = direct_num_id.or_else(|| style.and_then(|s| s.num_id.as_deref()));
    let list_info = match effective_num_id {
        Some(num_id) if !num_id.is_empty() && num_id != "0" => {
            let ilvl = direct_ilvl
                .or_else(|| style.and_then(|s| s.ilvl))
                .unwrap_or(0);
            let kind = numbering.lookup(num_id, ilvl);
            Some((num_id.to_string(), ilvl, kind))
        }
        _ => None,
    };

    RawItem::Paragraph {
        inlines: normalize_inlines(inlines),
        heading_level,
        list_info,
        is_code_block,
        is_block_quote,
        page_break_before,
        has_bottom_border,
        has_math_para,
        align,
    }
}

fn group_raw_items(items: Vec<RawItem>) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut idx = 0usize;

    while idx < items.len() {
        match &items[idx] {
            RawItem::Block(block) => {
                blocks.push(block.clone());
                idx += 1;
            }
            RawItem::Paragraph {
                list_info: Some((root_num_id, _, _)),
                ..
            } => {
                let mut entries: Vec<(usize, ListKind, Vec<Inline>)> = Vec::new();
                while let Some(RawItem::Paragraph {
                    inlines,
                    list_info: Some((num_id, ilvl, kind)),
                    ..
                }) = items.get(idx)
                {
                    if *ilvl == 0 && num_id != root_num_id {
                        break;
                    }
                    entries.push((*ilvl, *kind, inlines.clone()));
                    idx += 1;
                }
                blocks.extend(build_nested_lists(&entries));
            }
            RawItem::Paragraph {
                is_code_block: true,
                ..
            } => {
                let mut lines: Vec<String> = Vec::new();
                while let Some(RawItem::Paragraph {
                    inlines,
                    is_code_block: true,
                    list_info: None,
                    ..
                }) = items.get(idx)
                {
                    let line = inlines
                        .iter()
                        .map(|inline| inline.plain_text())
                        .collect::<String>();
                    lines.push(line);
                    idx += 1;
                }
                blocks.push(Block::CodeBlock {
                    language: None,
                    code: lines.join("\n"),
                });
            }
            RawItem::Paragraph {
                is_block_quote: true,
                ..
            } => {
                let mut quote_blocks: Vec<Block> = Vec::new();
                while let Some(RawItem::Paragraph {
                    inlines,
                    is_block_quote: true,
                    list_info: None,
                    heading_level,
                    ..
                }) = items.get(idx)
                {
                    if let Some(level) = heading_level {
                        quote_blocks.push(Block::Heading {
                            level: *level,
                            inlines: inlines.clone(),
                        });
                    } else if !inlines.is_empty() {
                        quote_blocks.push(Block::Paragraph(inlines.clone()));
                    }
                    idx += 1;
                }
                if !quote_blocks.is_empty() {
                    blocks.push(Block::BlockQuote(quote_blocks));
                }
            }
            RawItem::Paragraph {
                inlines,
                heading_level,
                page_break_before,
                has_bottom_border,
                has_math_para,
                ..
            } => {
                if *page_break_before {
                    blocks.push(Block::PageBreak);
                }
                let visible = inlines_have_visible_content(inlines);
                if *has_bottom_border && !visible {
                    blocks.push(Block::HorizontalRule);
                } else if *has_math_para
                    && inlines.len() == 1
                    && matches!(inlines.first(), Some(Inline::MathInline(_)))
                {
                    if let Some(Inline::MathInline(latex)) = inlines.first() {
                        blocks.push(Block::MathBlock {
                            latex: latex.clone(),
                        });
                    }
                } else if let Some(level) = heading_level {
                    if visible {
                        blocks.push(Block::Heading {
                            level: *level,
                            inlines: inlines.clone(),
                        });
                    }
                } else if inlines.len() == 1 && matches!(inlines.first(), Some(Inline::Image(_))) {
                    if let Some(Inline::Image(img)) = inlines.first() {
                        blocks.push(Block::Image(img.clone()));
                    }
                } else if visible {
                    blocks.push(Block::Paragraph(inlines.clone()));
                }
                idx += 1;
            }
        }
    }

    blocks
}

fn build_nested_lists(entries: &[(usize, ListKind, Vec<Inline>)]) -> Vec<Block> {
    if entries.is_empty() {
        return Vec::new();
    }
    let min_level = entries.iter().map(|(lvl, _, _)| *lvl).min().unwrap_or(0);
    let mut stack: Vec<(usize, ListKind, Vec<ListItem>)> = Vec::new();
    let mut result: Vec<Block> = Vec::new();

    for (raw_lvl, kind, inlines) in entries {
        let level = raw_lvl.saturating_sub(min_level);

        while stack.last().is_some_and(|(top_lvl, _, _)| *top_lvl > level) {
            let (_, closed_kind, closed_items) = stack.pop().expect("stack non-empty");
            let list_block = Block::List {
                kind: closed_kind,
                items: closed_items,
            };
            if let Some((_, _, parent_items)) = stack.last_mut() {
                if let Some(last_item) = parent_items.last_mut() {
                    last_item.blocks.push(list_block);
                } else {
                    parent_items.push(ListItem {
                        blocks: vec![list_block],
                    });
                }
            } else {
                result.push(list_block);
            }
        }

        if let Some((top_lvl, top_kind, _)) = stack.last() {
            if *top_lvl == level && std::mem::discriminant(top_kind) != std::mem::discriminant(kind) {
                let (_, closed_kind, closed_items) = stack.pop().expect("stack non-empty");
                let list_block = Block::List {
                    kind: closed_kind,
                    items: closed_items,
                };
                if let Some((_, _, parent_items)) = stack.last_mut() {
                    if let Some(last_item) = parent_items.last_mut() {
                        last_item.blocks.push(list_block);
                    } else {
                        parent_items.push(ListItem {
                            blocks: vec![list_block],
                        });
                    }
                } else {
                    result.push(list_block);
                }
            }
        }

        if stack.last().is_none_or(|(top_lvl, _, _)| *top_lvl < level) {
            stack.push((level, *kind, Vec::new()));
        }

        let item = ListItem {
            blocks: vec![Block::Paragraph(inlines.clone())],
        };
        stack.last_mut().expect("stack initialized").2.push(item);
    }

    while let Some((_, closed_kind, closed_items)) = stack.pop() {
        let list_block = Block::List {
            kind: closed_kind,
            items: closed_items,
        };
        if let Some((_, _, parent_items)) = stack.last_mut() {
            if let Some(last_item) = parent_items.last_mut() {
                last_item.blocks.push(list_block);
            } else {
                parent_items.push(ListItem {
                    blocks: vec![list_block],
                });
            }
        } else {
            result.push(list_block);
        }
    }

    result
}

// =============================================================================
// DOCX Writer
// =============================================================================

struct DocxMediaItem {
    zip_path: String,
    data: Vec<u8>,
}

struct DocxRelItem {
    id: String,
    rel_type: &'static str,
    target: String,
    external: bool,
}

struct DocxListDef {
    num_id: usize,
    levels: Vec<ListKind>,
}

struct DocxBuildState<'a> {
    cancel: &'a CancellationToken,
    rels: Vec<DocxRelItem>,
    media: Vec<DocxMediaItem>,
    media_exts: BTreeMap<String, &'static str>,
    lists: Vec<DocxListDef>,
    next_rel_id: usize,
    next_media_id: usize,
    next_doc_pr_id: usize,
}

impl<'a> DocxBuildState<'a> {
    fn new(cancel: &'a CancellationToken) -> Self {
        let rels = vec![
            DocxRelItem {
                id: "rId1".to_string(),
                rel_type: "http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles",
                target: "styles.xml".to_string(),
                external: false,
            },
            DocxRelItem {
                id: "rId2".to_string(),
                rel_type: "http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering",
                target: "numbering.xml".to_string(),
                external: false,
            },
        ];
        Self {
            cancel,
            rels,
            media: Vec::new(),
            media_exts: BTreeMap::new(),
            lists: Vec::new(),
            next_rel_id: 3,
            next_media_id: 1,
            next_doc_pr_id: 1,
        }
    }

    fn add_hyperlink(&mut self, url: &str) -> String {
        let id = format!("rId{}", self.next_rel_id);
        self.next_rel_id += 1;
        self.rels.push(DocxRelItem {
            id: id.clone(),
            rel_type: "http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink",
            target: url.to_string(),
            external: true,
        });
        id
    }

    fn add_image(&mut self, img: &EmbeddedImage) -> Option<(String, usize)> {
        if img.data.is_empty() {
            return None;
        }
        let ext = safe_media_extension(&img.mime_type, img.filename.as_deref());
        let mime = mime_for_media_extension(ext);
        let media_idx = self.next_media_id;
        self.next_media_id += 1;
        let doc_pr_id = self.next_doc_pr_id;
        self.next_doc_pr_id += 1;

        let rel_target = format!("media/image{media_idx}.{ext}");
        let zip_path = format!("word/{rel_target}");
        self.media_exts.insert(ext.to_string(), mime);
        self.media.push(DocxMediaItem {
            zip_path,
            data: img.data.clone(),
        });

        let id = format!("rId{}", self.next_rel_id);
        self.next_rel_id += 1;
        self.rels.push(DocxRelItem {
            id: id.clone(),
            rel_type: "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image",
            target: rel_target,
            external: false,
        });
        Some((id, doc_pr_id))
    }

    fn allocate_list(&mut self, root_kind: ListKind) -> usize {
        let num_id = self.lists.len() + 1;
        let mut levels = vec![ListKind::Unordered; 9];
        levels[0] = root_kind;
        self.lists.push(DocxListDef { num_id, levels });
        num_id
    }

    fn set_list_level(&mut self, num_id: usize, level: usize, kind: ListKind) {
        if let Some(def) = self.lists.get_mut(num_id - 1) {
            if let Some(slot) = def.levels.get_mut(level.min(8)) {
                *slot = kind;
            }
        }
    }
}

fn write_docx_archive(
    doc: &DocumentIR,
    output: &mut dyn Write,
    ctx: &ConversionContext<'_>,
) -> ToolkitResult<()> {
    ctx.cancel.check()?;
    let mut state = DocxBuildState::new(ctx.cancel);
    let mut body = String::new();
    for block in &doc.blocks {
        ctx.cancel.check()?;
        write_block_xml(block, None, &mut state, &mut body)?;
    }

    let (page_w, page_h) = match ctx.options.page_size {
        PageSize::A4 => (11906u32, 16838u32),
        PageSize::Letter => (12240u32, 15840u32),
    };
    let margin = (ctx.options.margin_pt.max(18.0) * TWIPS_PER_PT).round() as u32;
    body.push_str(&format!(
        "<w:sectPr><w:pgSz w:w=\"{page_w}\" w:h=\"{page_h}\"/><w:pgMar w:top=\"{margin}\" w:right=\"{margin}\" w:bottom=\"{margin}\" w:left=\"{margin}\" w:header=\"720\" w:footer=\"720\" w:gutter=\"0\"/></w:sectPr>"
    ));

    let document_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" \
xmlns:wp=\"http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing\" \
xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
xmlns:pic=\"http://schemas.openxmlformats.org/drawingml/2006/picture\" \
xmlns:m=\"http://schemas.openxmlformats.org/officeDocument/2006/math\">\
<w:body>{body}</w:body></w:document>"
    );

    let content_types = build_content_types_xml(&state.media_exts);
    let root_rels = build_root_rels_xml();
    let doc_rels = build_document_rels_xml(&state.rels);
    let core_xml = build_core_props_xml(&doc.meta);
    let app_xml = build_app_props_xml();
    let styles_xml = build_styles_xml();
    let numbering_xml = build_numbering_xml(&state.lists);

    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut buffer);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        let entries: [(&str, &str); 8] = [
            ("[Content_Types].xml", &content_types),
            ("_rels/.rels", &root_rels),
            ("docProps/core.xml", &core_xml),
            ("docProps/app.xml", &app_xml),
            ("word/styles.xml", &styles_xml),
            ("word/numbering.xml", &numbering_xml),
            ("word/_rels/document.xml.rels", &doc_rels),
            ("word/document.xml", &document_xml),
        ];

        for (name, xml) in entries {
            ctx.cancel.check()?;
            zip.start_file(name, opts)
                .map_err(|err| ToolkitError::MalformedDocument {
                    format: DocFormat::Docx,
                    reason: format!("Failed writing DOCX entry '{name}': {err}"),
                })?;
            zip.write_all(xml.as_bytes())?;
        }

        for media in &state.media {
            ctx.cancel.check()?;
            zip.start_file(&media.zip_path, opts)
                .map_err(|err| ToolkitError::MalformedDocument {
                    format: DocFormat::Docx,
                    reason: format!("Failed writing DOCX media '{}': {err}", media.zip_path),
                })?;
            zip.write_all(&media.data)?;
        }

        zip.finish().map_err(|err| ToolkitError::MalformedDocument {
            format: DocFormat::Docx,
            reason: format!("Failed finalizing DOCX archive: {err}"),
        })?;
    }

    output.write_all(&buffer.into_inner())?;
    Ok(())
}

fn write_block_xml(
    block: &Block,
    p_style_override: Option<&str>,
    state: &mut DocxBuildState<'_>,
    out: &mut String,
) -> ToolkitResult<()> {
    state.cancel.check()?;
    match block {
        Block::Heading { level, inlines } => {
            let clamped = (*level).clamp(1, 6);
            out.push_str("<w:p><w:pPr>");
            out.push_str(&format!("<w:pStyle w:val=\"Heading{clamped}\"/>"));
            out.push_str(&format!("<w:outlineLvl w:val=\"{}\"/>", clamped - 1));
            out.push_str("</w:pPr>");
            write_inlines_xml(inlines, TextStyle::default(), state, out);
            out.push_str("</w:p>");
        }
        Block::Paragraph(inlines) => {
            out.push_str("<w:p>");
            if let Some(style_id) = p_style_override {
                out.push_str(&format!("<w:pPr><w:pStyle w:val=\"{style_id}\"/></w:pPr>"));
            }
            write_inlines_xml(inlines, TextStyle::default(), state, out);
            out.push_str("</w:p>");
        }
        Block::BlockQuote(blocks) => {
            for inner in blocks {
                match inner {
                    Block::Paragraph(inlines) => {
                        out.push_str("<w:p><w:pPr><w:pStyle w:val=\"Quote\"/></w:pPr>");
                        write_inlines_xml(inlines, TextStyle::default(), state, out);
                        out.push_str("</w:p>");
                    }
                    other => write_block_xml(other, Some("Quote"), state, out)?,
                }
            }
        }
        Block::List { kind, items } => {
            let num_id = state.allocate_list(*kind);
            write_list_items_xml(items, num_id, 0, *kind, state, out)?;
        }
        Block::Table(table) => write_table_xml(table, state, out)?,
        Block::CodeBlock { code, .. } => {
            for line in code.split('\n') {
                let clean = line.strip_suffix('\r').unwrap_or(line);
                out.push_str("<w:p><w:pPr><w:pStyle w:val=\"CodeBlock\"/></w:pPr>");
                write_text_run_xml(clean, TextStyle::default(), false, out);
                out.push_str("</w:p>");
            }
        }
        Block::MathBlock { latex } => {
            let escaped = escape_xml_text(latex);
            out.push_str(&format!(
                "<w:p><m:oMathPara><m:oMath><m:r><m:t xml:space=\"preserve\">{escaped}</m:t></m:r></m:oMath></m:oMathPara></w:p>"
            ));
        }
        Block::Image(img) => {
            out.push_str("<w:p>");
            write_image_inline_xml(img, state, out);
            out.push_str("</w:p>");
        }
        Block::HorizontalRule => {
            out.push_str(
                "<w:p><w:pPr><w:pBdr><w:bottom w:val=\"single\" w:sz=\"6\" w:space=\"1\" w:color=\"auto\"/></w:pBdr></w:pPr></w:p>",
            );
        }
        Block::PageBreak => {
            out.push_str("<w:p><w:r><w:br w:type=\"page\"/></w:r></w:p>");
        }
    }
    Ok(())
}

fn write_list_items_xml(
    items: &[ListItem],
    num_id: usize,
    level: usize,
    kind: ListKind,
    state: &mut DocxBuildState<'_>,
    out: &mut String,
) -> ToolkitResult<()> {
    let clamped = level.min(8);
    state.set_list_level(num_id, clamped, kind);

    for item in items {
        state.cancel.check()?;
        let mut emitted_first = false;
        for block in &item.blocks {
            match block {
                Block::Paragraph(inlines) if !emitted_first => {
                    out.push_str(&format!(
                        "<w:p><w:pPr><w:numPr><w:ilvl w:val=\"{clamped}\"/><w:numId w:val=\"{num_id}\"/></w:numPr></w:pPr>"
                    ));
                    write_inlines_xml(inlines, TextStyle::default(), state, out);
                    out.push_str("</w:p>");
                    emitted_first = true;
                }
                Block::List {
                    kind: nested_kind,
                    items: nested_items,
                } => {
                    if !emitted_first {
                        out.push_str(&format!(
                            "<w:p><w:pPr><w:numPr><w:ilvl w:val=\"{clamped}\"/><w:numId w:val=\"{num_id}\"/></w:numPr></w:pPr></w:p>"
                        ));
                        emitted_first = true;
                    }
                    write_list_items_xml(
                        nested_items,
                        num_id,
                        clamped + 1,
                        *nested_kind,
                        state,
                        out,
                    )?;
                }
                other => {
                    if !emitted_first {
                        out.push_str(&format!(
                            "<w:p><w:pPr><w:numPr><w:ilvl w:val=\"{clamped}\"/><w:numId w:val=\"{num_id}\"/></w:numPr></w:pPr></w:p>"
                        ));
                        emitted_first = true;
                    }
                    write_block_xml(other, None, state, out)?;
                }
            }
        }
        if !emitted_first {
            out.push_str(&format!(
                "<w:p><w:pPr><w:numPr><w:ilvl w:val=\"{clamped}\"/><w:numId w:val=\"{num_id}\"/></w:numPr></w:pPr></w:p>"
            ));
        }
    }
    Ok(())
}

fn write_table_xml(
    table: &TableBlock,
    state: &mut DocxBuildState<'_>,
    out: &mut String,
) -> ToolkitResult<()> {
    out.push_str(
        "<w:tbl><w:tblPr><w:tblBorders>\
<w:top w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"auto\"/>\
<w:left w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"auto\"/>\
<w:bottom w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"auto\"/>\
<w:right w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"auto\"/>\
<w:insideH w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"auto\"/>\
<w:insideV w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"auto\"/>\
</w:tblBorders></w:tblPr>",
    );

    write_table_section_xml(&table.headers, true, &table.alignments, state, out)?;
    write_table_section_xml(&table.rows, false, &table.alignments, state, out)?;

    out.push_str("</w:tbl>");
    Ok(())
}

fn write_table_section_xml(
    rows: &[TableRow],
    is_header: bool,
    alignments: &[TableAlignment],
    state: &mut DocxBuildState<'_>,
    out: &mut String,
) -> ToolkitResult<()> {
    // Track remaining vertical-merge continuation rows per grid column: remaining_rows -> colspan
    let mut pending_vmerge: HashMap<u32, (u32, u32)> = HashMap::new();

    for row in rows {
        state.cancel.check()?;
        out.push_str("<w:tr>");
        if is_header {
            out.push_str("<w:trPr><w:tblHeader/></w:trPr>");
        }

        let mut col = 0u32;
        for cell in &row.cells {
            while let Some((rem, span)) = pending_vmerge.get(&col).copied() {
                out.push_str("<w:tc><w:tcPr>");
                if span > 1 {
                    out.push_str(&format!("<w:gridSpan w:val=\"{span}\"/>"));
                }
                out.push_str("<w:vMerge/></w:tcPr><w:p/></w:tc>");
                if rem <= 1 {
                    pending_vmerge.remove(&col);
                } else {
                    pending_vmerge.insert(col, (rem - 1, span));
                }
                col += span;
            }

            let colspan = cell.colspan.max(1);
            let rowspan = cell.rowspan.max(1);
            out.push_str("<w:tc><w:tcPr>");
            if colspan > 1 {
                out.push_str(&format!("<w:gridSpan w:val=\"{colspan}\"/>"));
            }
            if rowspan > 1 {
                out.push_str("<w:vMerge w:val=\"restart\"/>");
                pending_vmerge.insert(col, (rowspan - 1, colspan));
            }
            out.push_str("</w:tcPr>");

            let align = alignments.get(col as usize).copied().unwrap_or(TableAlignment::Auto);
            if cell.blocks.is_empty() {
                out.push_str("<w:p/>");
            } else {
                for block in &cell.blocks {
                    if let Block::Paragraph(inlines) = block {
                        out.push_str("<w:p>");
                        if let Some(jc) = alignment_to_jc(align) {
                            out.push_str(&format!("<w:pPr><w:jc w:val=\"{jc}\"/></w:pPr>"));
                        }
                        let base_style = if is_header || cell.is_header {
                            TextStyle {
                                bold: true,
                                ..TextStyle::default()
                            }
                        } else {
                            TextStyle::default()
                        };
                        write_inlines_xml(inlines, base_style, state, out);
                        out.push_str("</w:p>");
                    } else {
                        write_block_xml(block, None, state, out)?;
                    }
                }
            }
            out.push_str("</w:tc>");
            col += colspan;
        }

        // Flush any trailing vertically merged columns at the end of the row.
        let mut trailing_cols: Vec<u32> = pending_vmerge
            .keys()
            .copied()
            .filter(|&c| c >= col)
            .collect();
        trailing_cols.sort_unstable();
        for tcol in trailing_cols {
            if let Some((rem, span)) = pending_vmerge.get(&tcol).copied() {
                out.push_str("<w:tc><w:tcPr>");
                if span > 1 {
                    out.push_str(&format!("<w:gridSpan w:val=\"{span}\"/>"));
                }
                out.push_str("<w:vMerge/></w:tcPr><w:p/></w:tc>");
                if rem <= 1 {
                    pending_vmerge.remove(&tcol);
                } else {
                    pending_vmerge.insert(tcol, (rem - 1, span));
                }
            }
        }

        out.push_str("</w:tr>");
    }

    Ok(())
}

fn alignment_to_jc(align: TableAlignment) -> Option<&'static str> {
    match align {
        TableAlignment::Left => Some("left"),
        TableAlignment::Center => Some("center"),
        TableAlignment::Right => Some("right"),
        TableAlignment::Auto => None,
    }
}

fn write_inlines_xml(
    inlines: &[Inline],
    base_style: TextStyle,
    state: &mut DocxBuildState<'_>,
    out: &mut String,
) {
    for inline in inlines {
        match inline {
            Inline::Text { text, style } => {
                let mut merged = base_style;
                merge_text_style(&mut merged, style);
                write_text_run_xml(text, merged, false, out);
            }
            Inline::Code(text) => {
                write_text_run_xml(text, base_style, true, out);
            }
            Inline::MathInline(expr) => {
                let escaped = escape_xml_text(expr);
                out.push_str(&format!(
                    "<m:oMath><m:r><m:t xml:space=\"preserve\">{escaped}</m:t></m:r></m:oMath>"
                ));
            }
            Inline::Link { text, url, .. } => {
                let rel_id = state.add_hyperlink(url);
                out.push_str(&format!("<w:hyperlink r:id=\"{rel_id}\">"));
                let mut link_style = base_style;
                link_style.underline = true;
                write_inlines_xml(text, link_style, state, out);
                out.push_str("</w:hyperlink>");
            }
            Inline::Image(img) => {
                write_image_inline_xml(img, state, out);
            }
            Inline::LineBreak => {
                out.push_str("<w:r><w:br/></w:r>");
            }
        }
    }
}

fn write_text_run_xml(text: &str, style: TextStyle, is_code: bool, out: &mut String) {
    if text.is_empty() {
        return;
    }
    out.push_str("<w:r>");
    let has_rpr = is_code
        || style.bold
        || style.italic
        || style.underline
        || style.strikethrough
        || style.superscript
        || style.subscript;
    if has_rpr {
        out.push_str("<w:rPr>");
        if is_code {
            out.push_str("<w:rStyle w:val=\"CodeChar\"/>");
            out.push_str("<w:rFonts w:ascii=\"Consolas\" w:hAnsi=\"Consolas\" w:cs=\"Consolas\"/>");
        }
        if style.bold {
            out.push_str("<w:b/>");
        }
        if style.italic {
            out.push_str("<w:i/>");
        }
        if style.underline {
            out.push_str("<w:u w:val=\"single\"/>");
        }
        if style.strikethrough {
            out.push_str("<w:strike/>");
        }
        if style.superscript {
            out.push_str("<w:vertAlign w:val=\"superscript\"/>");
        } else if style.subscript {
            out.push_str("<w:vertAlign w:val=\"subscript\"/>");
        }
        out.push_str("</w:rPr>");
    }

    let mut seg = String::new();
    for ch in text.chars() {
        match ch {
            '\t' => {
                if !seg.is_empty() {
                    out.push_str(&format!(
                        "<w:t xml:space=\"preserve\">{}</w:t>",
                        escape_xml_text(&seg)
                    ));
                    seg.clear();
                }
                out.push_str("<w:tab/>");
            }
            '\n' => {
                if !seg.is_empty() {
                    out.push_str(&format!(
                        "<w:t xml:space=\"preserve\">{}</w:t>",
                        escape_xml_text(&seg)
                    ));
                    seg.clear();
                }
                out.push_str("<w:br/>");
            }
            '\r' => {}
            other => seg.push(other),
        }
    }
    if !seg.is_empty() {
        out.push_str(&format!(
            "<w:t xml:space=\"preserve\">{}</w:t>",
            escape_xml_text(&seg)
        ));
    }
    out.push_str("</w:r>");
}

fn write_image_inline_xml(img: &EmbeddedImage, state: &mut DocxBuildState<'_>, out: &mut String) {
    let Some((rel_id, doc_pr_id)) = state.add_image(img) else {
        if !img.alt.is_empty() {
            write_text_run_xml(&img.alt, TextStyle::default(), false, out);
        }
        return;
    };
    let (w_pt, h_pt) = image_dimensions_or_default(img);
    let cx = (w_pt * EMU_PER_PT).round().max(12700.0) as u64;
    let cy = (h_pt * EMU_PER_PT).round().max(12700.0) as u64;
    let alt = escape_xml_attr(&img.alt);
    let name = escape_xml_attr(img.filename.as_deref().unwrap_or(&img.id));

    out.push_str(&format!(
        "<w:r><w:drawing><wp:inline distT=\"0\" distB=\"0\" distL=\"0\" distR=\"0\">\
<wp:extent cx=\"{cx}\" cy=\"{cy}\"/>\
<wp:docPr id=\"{doc_pr_id}\" name=\"{name}\" descr=\"{alt}\"/>\
<a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/picture\">\
<pic:pic>\
<pic:nvPicPr><pic:cNvPr id=\"{doc_pr_id}\" name=\"{name}\" descr=\"{alt}\"/><pic:cNvPicPr/></pic:nvPicPr>\
<pic:blipFill><a:blip r:embed=\"{rel_id}\"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill>\
<pic:spPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></pic:spPr>\
</pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r>"
    ));
}

fn build_content_types_xml(media_exts: &BTreeMap<String, &'static str>) -> String {
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
<Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
<Default Extension=\"xml\" ContentType=\"application/xml\"/>",
    );
    for (ext, mime) in media_exts {
        xml.push_str(&format!(
            "<Default Extension=\"{}\" ContentType=\"{mime}\"/>",
            escape_xml_attr(ext)
        ));
    }
    xml.push_str(
        "<Override PartName=\"/word/document.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/>\
<Override PartName=\"/word/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml\"/>\
<Override PartName=\"/word/numbering.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml\"/>\
<Override PartName=\"/docProps/core.xml\" ContentType=\"application/vnd.openxmlformats-package.core-properties+xml\"/>\
<Override PartName=\"/docProps/app.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.extended-properties+xml\"/>\
</Types>",
    );
    xml
}

fn build_root_rels_xml() -> String {
    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/>\
<Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties\" Target=\"docProps/core.xml\"/>\
<Relationship Id=\"rId3\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/extended-properties\" Target=\"docProps/app.xml\"/>\
</Relationships>"
        .to_string()
}

fn build_document_rels_xml(rels: &[DocxRelItem]) -> String {
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">",
    );
    for rel in rels {
        let mode = if rel.external {
            " TargetMode=\"External\""
        } else {
            ""
        };
        xml.push_str(&format!(
            "<Relationship Id=\"{}\" Type=\"{}\" Target=\"{}\"{mode}/>",
            escape_xml_attr(&rel.id),
            rel.rel_type,
            escape_xml_attr(&rel.target),
        ));
    }
    xml.push_str("</Relationships>");
    xml
}

fn build_core_props_xml(meta: &DocumentMeta) -> String {
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<cp:coreProperties xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\" \
xmlns:dc=\"http://purl.org/dc/elements/1.1/\">",
    );
    if let Some(title) = &meta.title {
        xml.push_str(&format!("<dc:title>{}</dc:title>", escape_xml_text(title)));
    }
    if let Some(author) = &meta.author {
        xml.push_str(&format!(
            "<dc:creator>{}</dc:creator>",
            escape_xml_text(author)
        ));
    }
    if let Some(subject) = &meta.subject {
        xml.push_str(&format!(
            "<dc:subject>{}</dc:subject>",
            escape_xml_text(subject)
        ));
    }
    if let Some(language) = &meta.language {
        xml.push_str(&format!(
            "<dc:language>{}</dc:language>",
            escape_xml_text(language)
        ));
    }
    xml.push_str("</cp:coreProperties>");
    xml
}

fn build_app_props_xml() -> String {
    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Properties xmlns=\"http://schemas.openxmlformats.org/officeDocument/2006/extended-properties\">\
<Application>LocalConvert</Application></Properties>"
        .to_string()
}

fn build_styles_xml() -> String {
    "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<w:styles xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\
<w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:ascii=\"Calibri\" w:hAnsi=\"Calibri\" w:cs=\"Calibri\"/><w:sz w:val=\"22\"/></w:rPr></w:rPrDefault></w:docDefaults>\
<w:style w:type=\"paragraph\" w:default=\"1\" w:styleId=\"Normal\"><w:name w:val=\"Normal\"/></w:style>\
<w:style w:type=\"paragraph\" w:styleId=\"Heading1\"><w:name w:val=\"heading 1\"/><w:basedOn w:val=\"Normal\"/><w:pPr><w:outlineLvl w:val=\"0\"/></w:pPr><w:rPr><w:b/><w:sz w:val=\"40\"/></w:rPr></w:style>\
<w:style w:type=\"paragraph\" w:styleId=\"Heading2\"><w:name w:val=\"heading 2\"/><w:basedOn w:val=\"Normal\"/><w:pPr><w:outlineLvl w:val=\"1\"/></w:pPr><w:rPr><w:b/><w:sz w:val=\"32\"/></w:rPr></w:style>\
<w:style w:type=\"paragraph\" w:styleId=\"Heading3\"><w:name w:val=\"heading 3\"/><w:basedOn w:val=\"Normal\"/><w:pPr><w:outlineLvl w:val=\"2\"/></w:pPr><w:rPr><w:b/><w:sz w:val=\"28\"/></w:rPr></w:style>\
<w:style w:type=\"paragraph\" w:styleId=\"Heading4\"><w:name w:val=\"heading 4\"/><w:basedOn w:val=\"Normal\"/><w:pPr><w:outlineLvl w:val=\"3\"/></w:pPr><w:rPr><w:b/><w:sz w:val=\"24\"/></w:rPr></w:style>\
<w:style w:type=\"paragraph\" w:styleId=\"Heading5\"><w:name w:val=\"heading 5\"/><w:basedOn w:val=\"Normal\"/><w:pPr><w:outlineLvl w:val=\"4\"/></w:pPr><w:rPr><w:b/><w:sz w:val=\"22\"/></w:rPr></w:style>\
<w:style w:type=\"paragraph\" w:styleId=\"Heading6\"><w:name w:val=\"heading 6\"/><w:basedOn w:val=\"Normal\"/><w:pPr><w:outlineLvl w:val=\"5\"/></w:pPr><w:rPr><w:b/><w:sz w:val=\"20\"/></w:rPr></w:style>\
<w:style w:type=\"paragraph\" w:styleId=\"Quote\"><w:name w:val=\"Quote\"/><w:basedOn w:val=\"Normal\"/><w:pPr><w:ind w:left=\"720\"/></w:pPr><w:rPr><w:i/></w:rPr></w:style>\
<w:style w:type=\"paragraph\" w:styleId=\"CodeBlock\"><w:name w:val=\"Code Block\"/><w:basedOn w:val=\"Normal\"/><w:rPr><w:rFonts w:ascii=\"Consolas\" w:hAnsi=\"Consolas\" w:cs=\"Consolas\"/><w:sz w:val=\"20\"/></w:rPr></w:style>\
<w:style w:type=\"character\" w:styleId=\"CodeChar\"><w:name w:val=\"Code Char\"/><w:rPr><w:rFonts w:ascii=\"Consolas\" w:hAnsi=\"Consolas\" w:cs=\"Consolas\"/></w:rPr></w:style>\
<w:style w:type=\"character\" w:styleId=\"Hyperlink\"><w:name w:val=\"Hyperlink\"/><w:rPr><w:color w:val=\"047857\"/><w:u w:val=\"single\"/></w:rPr></w:style>\
</w:styles>"
        .to_string()
}

fn build_numbering_xml(lists: &[DocxListDef]) -> String {
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<w:numbering xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">",
    );
    for list in lists {
        let abs_id = list.num_id - 1;
        xml.push_str(&format!("<w:abstractNum w:abstractNumId=\"{abs_id}\">"));
        for (ilvl, kind) in list.levels.iter().enumerate() {
            let indent = (ilvl + 1) * 720;
            match kind {
                ListKind::Unordered => {
                    xml.push_str(&format!(
                        "<w:lvl w:ilvl=\"{ilvl}\"><w:start w:val=\"1\"/><w:numFmt w:val=\"bullet\"/><w:lvlText w:val=\"&#x2022;\"/><w:pPr><w:ind w:left=\"{indent}\" w:hanging=\"360\"/></w:pPr></w:lvl>"
                    ));
                }
                ListKind::Ordered { start } => {
                    let lvl_marker = ilvl + 1;
                    xml.push_str(&format!(
                        "<w:lvl w:ilvl=\"{ilvl}\"><w:start w:val=\"{start}\"/><w:numFmt w:val=\"decimal\"/><w:lvlText w:val=\"%{lvl_marker}.\"/><w:pPr><w:ind w:left=\"{indent}\" w:hanging=\"360\"/></w:pPr></w:lvl>"
                    ));
                }
            }
        }
        xml.push_str("</w:abstractNum>");
    }
    for list in lists {
        let abs_id = list.num_id - 1;
        xml.push_str(&format!(
            "<w:num w:numId=\"{}\"><w:abstractNumId w:val=\"{abs_id}\"/></w:num>",
            list.num_id
        ));
    }
    xml.push_str("</w:numbering>");
    xml
}
