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
    attr_by_qname_or_local, decode_general_ref, escape_xml_attr, escape_xml_text,
    image_dimensions_or_default, is_external_uri, is_monospace_font, mime_for_media_extension,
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

const ODT_MIMETYPE: &[u8] = b"application/vnd.oasis.opendocument.text";
const MAX_STYLE_INHERIT_DEPTH: usize = 16;
const MAX_SPACES_COUNT: usize = 4096;
const MAX_REPEAT_COUNT: usize = 64;

pub struct OdtReader;

impl DocumentReader for OdtReader {
    fn format(&self) -> DocFormat {
        DocFormat::Odt
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<DocumentIR> {
        read_odt_document(input, ctx)
    }
}

pub struct OdtWriter;

impl DocumentWriter for OdtWriter {
    fn format(&self) -> DocFormat {
        DocFormat::Odt
    }

    fn write(
        &self,
        doc: &DocumentIR,
        output: &mut dyn Write,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<()> {
        write_odt_archive(doc, output, ctx)
    }
}

#[derive(Debug, Clone, Default)]
struct OdtStyle {
    family: String,
    parent: Option<String>,
    outline_level: Option<u8>,
    text_style: TextStyle,
    monospace: bool,
    break_before_page: bool,
    break_after_page: bool,
    has_bottom_border: bool,
    is_code_block: bool,
    is_block_quote: bool,
    is_math_block: bool,
    is_hr: bool,
    align: TableAlignment,
}

#[derive(Debug, Clone, Default)]
struct OdtStyles {
    styles: HashMap<String, OdtStyle>,
    list_styles: HashMap<String, HashMap<usize, ListKind>>,
}

impl OdtStyles {
    fn resolve(&mut self) {
        let keys: Vec<String> = self.styles.keys().cloned().collect();
        let snapshot = self.styles.clone();

        for name in keys {
            let mut chain: Vec<&OdtStyle> = Vec::new();
            let mut cursor = Some(name.as_str());
            while let Some(cur) = cursor {
                if chain.len() >= MAX_STYLE_INHERIT_DEPTH {
                    break;
                }
                let Some(s) = snapshot.get(cur) else {
                    break;
                };
                chain.push(s);
                cursor = s.parent.as_deref();
            }
            chain.reverse();

            let mut merged = OdtStyle::default();
            for s in &chain {
                if !s.family.is_empty() {
                    merged.family = s.family.clone();
                }
                if s.outline_level.is_some() {
                    merged.outline_level = s.outline_level;
                }
                merge_text_style(&mut merged.text_style, &s.text_style);
                if s.monospace {
                    merged.monospace = true;
                }
                if s.break_before_page {
                    merged.break_before_page = true;
                }
                if s.break_after_page {
                    merged.break_after_page = true;
                }
                if s.has_bottom_border {
                    merged.has_bottom_border = true;
                }
                if s.align != TableAlignment::Auto {
                    merged.align = s.align;
                }
            }

            let name_and_parents: Vec<&str> = std::iter::once(name.as_str())
                .chain(
                    chain
                        .iter()
                        .filter_map(|s| s.parent.as_deref()),
                )
                .collect();

            merged.is_code_block = merged.family != "text"
                && name_and_parents.iter().any(|n| is_code_block_name(n));
            merged.is_block_quote = merged.family != "text"
                && name_and_parents.iter().any(|n| is_block_quote_name(n));
            merged.is_math_block = merged.family != "text"
                && name_and_parents.iter().any(|n| {
                    n.eq_ignore_ascii_case("MathBlock") || n.eq_ignore_ascii_case("Formula")
                });
            merged.is_hr = merged.family != "text"
                && (merged.has_bottom_border
                    || name_and_parents.iter().any(|n| is_hr_style_name(n)));

            self.styles.insert(name, merged);
        }
    }

    fn list_kind(&self, style_name: Option<&str>, level: usize) -> ListKind {
        let Some(name) = style_name else {
            return ListKind::Unordered;
        };
        if let Some(levels) = self.list_styles.get(name) {
            if let Some(kind) = levels.get(&level) {
                return *kind;
            }
            if let Some(kind) = levels.get(&1) {
                return *kind;
            }
        }
        ListKind::Unordered
    }
}

fn is_code_block_name(name: &str) -> bool {
    let compact: String = name
        .to_ascii_lowercase()
        .replace("_20_", "")
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect();
    matches!(
        compact.as_str(),
        "preformattedtext" | "preformatted" | "codeblock" | "sourcecode" | "sourcetext" | "code"
    )
}

fn is_block_quote_name(name: &str) -> bool {
    let compact: String = name
        .to_ascii_lowercase()
        .replace("_20_", "")
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect();
    matches!(
        compact.as_str(),
        "quotations" | "quotation" | "quote" | "blockquote" | "blocktext"
    )
}

fn is_hr_style_name(name: &str) -> bool {
    let compact: String = name
        .to_ascii_lowercase()
        .replace("_20_", "")
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect();
    matches!(compact.as_str(), "horizontalline" | "horizontalrule" | "hr")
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

fn read_odt_document(
    input: &mut dyn ReadSeek,
    ctx: &ConversionContext<'_>,
) -> ToolkitResult<DocumentIR> {
    ctx.cancel.check()?;
    let mut archive = ZipArchive::new(input).map_err(|err| ToolkitError::MalformedDocument {
        format: DocFormat::Odt,
        reason: format!("Invalid ODT ZIP package: {err}"),
    })?;

    let mut meta = DocumentMeta {
        source_format: Some(DocFormat::Odt),
        ..DocumentMeta::default()
    };
    if let Some(meta_xml) = read_zip_entry_string(
        &mut archive,
        "meta.xml",
        MAX_XML_ENTRY_BYTES,
        ctx.cancel,
        DocFormat::Odt,
    )? {
        parse_meta_xml(&meta_xml, &mut meta, ctx.cancel)?;
    }

    let mut styles = OdtStyles::default();
    if let Some(styles_xml) = read_zip_entry_string(
        &mut archive,
        "styles.xml",
        MAX_XML_ENTRY_BYTES,
        ctx.cancel,
        DocFormat::Odt,
    )? {
        parse_styles_xml(&styles_xml, &mut styles, ctx.cancel)?;
    }

    let content_xml = read_zip_entry_string(
        &mut archive,
        "content.xml",
        MAX_XML_ENTRY_BYTES,
        ctx.cancel,
        DocFormat::Odt,
    )?
    .ok_or_else(|| ToolkitError::MalformedDocument {
        format: DocFormat::Odt,
        reason: "Missing required content.xml entry".to_string(),
    })?;

    parse_styles_xml(&content_xml, &mut styles, ctx.cancel)?;
    styles.resolve();

    let mut parser = OdtBodyParser {
        archive: &mut archive,
        styles: &styles,
        cancel: ctx.cancel,
        image_counter: 0,
    };
    let blocks = parser.parse_content(&content_xml)?;
    Ok(DocumentIR { meta, blocks })
}

fn parse_meta_xml(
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
                    "initial-creator" if meta.author.is_none() => Some("initial-creator"),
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
            Ok(Event::End(_)) => {
                if let Some(field) = current.take() {
                    let trimmed = buf.trim().to_string();
                    if !trimmed.is_empty() {
                        match field {
                            "title" => meta.title = Some(trimmed),
                            "creator" => meta.author = Some(trimmed),
                            "initial-creator" if meta.author.is_none() => {
                                meta.author = Some(trimmed)
                            }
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

fn parse_styles_xml(
    xml: &str,
    out: &mut OdtStyles,
    cancel: &CancellationToken,
) -> ToolkitResult<()> {
    let mut reader = Reader::from_str(xml);
    let mut cur_style_name: Option<String> = None;
    let mut cur_style = OdtStyle::default();
    let mut cur_list_name: Option<String> = None;
    let mut cur_list_levels: HashMap<usize, ListKind> = HashMap::new();
    let mut events = 0usize;

    loop {
        events += 1;
        if events % 256 == 0 {
            cancel.check()?;
        }
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "style" => {
                    cur_style_name = attr_by_qname_or_local(&e, "style:name", "name");
                    cur_style = OdtStyle {
                        family: attr_by_qname_or_local(&e, "style:family", "family")
                            .unwrap_or_default(),
                        parent: attr_by_qname_or_local(
                            &e,
                            "style:parent-style-name",
                            "parent-style-name",
                        ),
                        outline_level: attr_by_qname_or_local(
                            &e,
                            "style:default-outline-level",
                            "default-outline-level",
                        )
                        .and_then(|v| v.parse::<u8>().ok()),
                        ..OdtStyle::default()
                    };
                }
                "paragraph-properties" if cur_style_name.is_some() => {
                    apply_paragraph_props(&e, &mut cur_style);
                }
                "text-properties" if cur_style_name.is_some() => {
                    apply_text_props(&e, &mut cur_style);
                }
                "list-style" => {
                    cur_list_name = attr_by_qname_or_local(&e, "style:name", "name");
                    cur_list_levels.clear();
                }
                "list-level-style-number" if cur_list_name.is_some() => {
                    let level = attr_by_qname_or_local(&e, "text:level", "level")
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(1);
                    let start = attr_by_qname_or_local(&e, "text:start-value", "start-value")
                        .and_then(|v| v.parse::<u32>().ok())
                        .unwrap_or(1);
                    cur_list_levels.insert(level, ListKind::Ordered { start });
                }
                "list-level-style-bullet" if cur_list_name.is_some() => {
                    let level = attr_by_qname_or_local(&e, "text:level", "level")
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(1);
                    cur_list_levels.insert(level, ListKind::Unordered);
                }
                _ => {}
            },
            Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                "paragraph-properties" if cur_style_name.is_some() => {
                    apply_paragraph_props(&e, &mut cur_style);
                }
                "text-properties" if cur_style_name.is_some() => {
                    apply_text_props(&e, &mut cur_style);
                }
                "list-level-style-number" if cur_list_name.is_some() => {
                    let level = attr_by_qname_or_local(&e, "text:level", "level")
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(1);
                    let start = attr_by_qname_or_local(&e, "text:start-value", "start-value")
                        .and_then(|v| v.parse::<u32>().ok())
                        .unwrap_or(1);
                    cur_list_levels.insert(level, ListKind::Ordered { start });
                }
                "list-level-style-bullet" if cur_list_name.is_some() => {
                    let level = attr_by_qname_or_local(&e, "text:level", "level")
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(1);
                    cur_list_levels.insert(level, ListKind::Unordered);
                }
                _ => {}
            },
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "style" => {
                    if let Some(name) = cur_style_name.take() {
                        out.styles.insert(name, std::mem::take(&mut cur_style));
                    }
                }
                "list-style" => {
                    if let Some(name) = cur_list_name.take() {
                        out.list_styles
                            .insert(name, std::mem::take(&mut cur_list_levels));
                    }
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }

    Ok(())
}

fn apply_paragraph_props(element: &BytesStart<'_>, style: &mut OdtStyle) {
    if let Some(bb) = attr_by_qname_or_local(element, "fo:break-before", "break-before") {
        if bb.eq_ignore_ascii_case("page") {
            style.break_before_page = true;
        }
    }
    if let Some(ba) = attr_by_qname_or_local(element, "fo:break-after", "break-after") {
        if ba.eq_ignore_ascii_case("page") {
            style.break_after_page = true;
        }
    }
    if let Some(border) = attr_by_qname_or_local(element, "fo:border-bottom", "border-bottom") {
        let lower = border.trim().to_ascii_lowercase();
        if !lower.is_empty() && lower != "none" {
            style.has_bottom_border = true;
        }
    }
    if let Some(align) = attr_by_qname_or_local(element, "fo:text-align", "text-align") {
        style.align = match align.trim().to_ascii_lowercase().as_str() {
            "center" => TableAlignment::Center,
            "end" | "right" => TableAlignment::Right,
            "start" | "left" => TableAlignment::Left,
            _ => TableAlignment::Auto,
        };
    }
}

fn apply_text_props(element: &BytesStart<'_>, style: &mut OdtStyle) {
    if let Some(weight) = attr_by_qname_or_local(element, "fo:font-weight", "font-weight") {
        let lower = weight.trim().to_ascii_lowercase();
        if lower == "bold" || lower.parse::<u32>().is_ok_and(|w| w >= 600) {
            style.text_style.bold = true;
        }
    }
    if let Some(fs) = attr_by_qname_or_local(element, "fo:font-style", "font-style") {
        let lower = fs.trim().to_ascii_lowercase();
        if lower == "italic" || lower == "oblique" {
            style.text_style.italic = true;
        }
    }
    if let Some(ul) =
        attr_by_qname_or_local(element, "style:text-underline-style", "text-underline-style")
    {
        if !ul.trim().is_empty() && !ul.eq_ignore_ascii_case("none") {
            style.text_style.underline = true;
        }
    }
    if let Some(lt) =
        attr_by_qname_or_local(element, "style:text-line-through-style", "text-line-through-style")
    {
        if !lt.trim().is_empty() && !lt.eq_ignore_ascii_case("none") {
            style.text_style.strikethrough = true;
        }
    }
    if let Some(pos) = attr_by_qname_or_local(element, "style:text-position", "text-position") {
        let first = pos.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
        if first == "super" || first.starts_with(|c: char| c.is_ascii_digit() && c != '0') {
            style.text_style.superscript = true;
            style.text_style.subscript = false;
        } else if first == "sub" || first.starts_with('-') {
            style.text_style.subscript = true;
            style.text_style.superscript = false;
        }
    }
    for (q, l) in [
        ("style:font-name", "font-name"),
        ("fo:font-family", "font-family"),
    ] {
        if let Some(font) = attr_by_qname_or_local(element, q, l) {
            if is_monospace_font(&font) {
                style.monospace = true;
            }
        }
    }
}

#[derive(Debug, Clone)]
enum OdtRawItem {
    Block(Block),
    CodeLine(String),
    QuoteBlock(Block),
}

struct OdtBodyParser<'a, R: Read + Seek> {
    archive: &'a mut ZipArchive<R>,
    styles: &'a OdtStyles,
    cancel: &'a CancellationToken,
    image_counter: usize,
}

impl<'a, R: Read + Seek> OdtBodyParser<'a, R> {
    fn parse_content(&mut self, xml: &str) -> ToolkitResult<Vec<Block>> {
        let mut reader = Reader::from_str(xml);
        let mut events = 0usize;
        let mut items = Vec::new();

        loop {
            events += 1;
            if events % 256 == 0 {
                self.cancel.check()?;
            }
            match reader.read_event() {
                Ok(Event::Start(e)) if e.local_name().as_ref() == "text" => {
                    items = self.parse_container(&mut reader, "text")?;
                    break;
                }
                Ok(Event::Eof) => break,
                Err(err) => {
                    return Err(ToolkitError::MalformedDocument {
                        format: DocFormat::Odt,
                        reason: format!("Malformed XML in content.xml: {err}"),
                    });
                }
                _ => {}
            }
        }

        Ok(group_odt_items(items))
    }

    fn parse_container(
        &mut self,
        reader: &mut Reader<&[u8]>,
        end_tag: &str,
    ) -> ToolkitResult<Vec<OdtRawItem>> {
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
                        "h" => {
                            let style_name =
                                attr_by_qname_or_local(&e, "text:style-name", "style-name");
                            let outline =
                                attr_by_qname_or_local(&e, "text:outline-level", "outline-level")
                                    .and_then(|v| v.parse::<u8>().ok())
                                    .or_else(|| {
                                        style_name
                                            .as_deref()
                                            .and_then(|n| self.styles.styles.get(n))
                                            .and_then(|s| s.outline_level)
                                    })
                                    .unwrap_or(1)
                                    .clamp(1, 6);
                            let style = style_name
                                .as_deref()
                                .and_then(|n| self.styles.styles.get(n));
                            if style.is_some_and(|s| s.break_before_page) {
                                items.push(OdtRawItem::Block(Block::PageBreak));
                            }
                            let inlines = self.parse_inlines(reader, "h", style, false)?;
                            if inlines_have_visible_content(&inlines) {
                                items.push(OdtRawItem::Block(Block::Heading {
                                    level: outline,
                                    inlines,
                                }));
                            }
                            if style.is_some_and(|s| s.break_after_page) {
                                items.push(OdtRawItem::Block(Block::PageBreak));
                            }
                        }
                        "p" => {
                            let parsed = self.parse_paragraph(&e, reader)?;
                            items.extend(parsed);
                        }
                        "list" => {
                            let style_name =
                                attr_by_qname_or_local(&e, "text:style-name", "style-name");
                            let list_block =
                                self.parse_list(reader, style_name.as_deref(), 1)?;
                            items.push(OdtRawItem::Block(list_block));
                        }
                        "table" => {
                            let table = self.parse_table(reader)?;
                            items.push(OdtRawItem::Block(Block::Table(table)));
                        }
                        "section" => {
                            items.extend(self.parse_container(reader, "section")?);
                        }
                        "sequence-decls" | "variable-decls" | "user-field-decls"
                        | "forms" | "tracked-changes" => {
                            skip_odt_element(reader, &local, self.cancel)?;
                        }
                        _ => {}
                    }
                }
                Ok(Event::Empty(e)) => {
                    if e.local_name().as_ref() == "p" {
                        let style_name =
                            attr_by_qname_or_local(&e, "text:style-name", "style-name");
                        if let Some(style) = style_name
                            .as_deref()
                            .and_then(|n| self.styles.styles.get(n))
                        {
                            if style.break_before_page || style.break_after_page {
                                items.push(OdtRawItem::Block(Block::PageBreak));
                            } else if style.is_hr {
                                items.push(OdtRawItem::Block(Block::HorizontalRule));
                            } else if style.is_code_block {
                                items.push(OdtRawItem::CodeLine(String::new()));
                            }
                        }
                    }
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == end_tag => break,
                Ok(Event::Eof) => break,
                Err(err) => {
                    return Err(ToolkitError::MalformedDocument {
                        format: DocFormat::Odt,
                        reason: format!("XML parse error in content.xml: {err}"),
                    });
                }
                _ => {}
            }
        }
        Ok(items)
    }

    fn parse_paragraph(
        &mut self,
        start: &BytesStart<'_>,
        reader: &mut Reader<&[u8]>,
    ) -> ToolkitResult<Vec<OdtRawItem>> {
        let style_name = attr_by_qname_or_local(start, "text:style-name", "style-name");
        let style = style_name
            .as_deref()
            .and_then(|n| self.styles.styles.get(n));
        let is_code_block = style.is_some_and(|s| s.is_code_block);
        let is_block_quote = style.is_some_and(|s| s.is_block_quote);
        let is_math_block = style.is_some_and(|s| s.is_math_block);
        let is_hr = style.is_some_and(|s| s.is_hr);

        let mut out = Vec::new();
        if style.is_some_and(|s| s.break_before_page) {
            out.push(OdtRawItem::Block(Block::PageBreak));
        }

        let inlines = self.parse_inlines(reader, "p", style, is_code_block)?;
        let visible = inlines_have_visible_content(&inlines);

        if is_code_block {
            let line = inlines
                .iter()
                .map(Inline::plain_text)
                .collect::<String>();
            for sub in line.split('\n') {
                out.push(OdtRawItem::CodeLine(sub.to_string()));
            }
        } else if is_hr && !visible {
            out.push(OdtRawItem::Block(Block::HorizontalRule));
        } else if is_math_block
            && inlines.len() == 1
            && matches!(inlines.first(), Some(Inline::MathInline(_)))
        {
            if let Some(Inline::MathInline(latex)) = inlines.first() {
                out.push(OdtRawItem::Block(Block::MathBlock {
                    latex: latex.clone(),
                }));
            }
        } else if is_block_quote && visible {
            out.push(OdtRawItem::QuoteBlock(Block::Paragraph(inlines)));
        } else if inlines.len() == 1 && matches!(inlines.first(), Some(Inline::Image(_))) {
            if let Some(Inline::Image(img)) = inlines.first() {
                out.push(OdtRawItem::Block(Block::Image(img.clone())));
            }
        } else if visible {
            out.push(OdtRawItem::Block(Block::Paragraph(inlines)));
        }

        if style.is_some_and(|s| s.break_after_page) {
            out.push(OdtRawItem::Block(Block::PageBreak));
        }

        Ok(out)
    }

    fn parse_inlines(
        &mut self,
        reader: &mut Reader<&[u8]>,
        end_tag: &str,
        p_style: Option<&OdtStyle>,
        in_code_block: bool,
    ) -> ToolkitResult<Vec<Inline>> {
        let base_style = p_style.map(|s| s.text_style).unwrap_or_default();
        let mut style_stack: Vec<(TextStyle, bool)> = vec![(base_style, false)];
        let mut inlines: Vec<Inline> = Vec::new();
        let mut link_stack: Vec<(String, Vec<Inline>)> = Vec::new();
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
                        "span" => {
                            let (mut next_style, mut next_mono) =
                                style_stack.last().copied().unwrap_or_default();
                            if let Some(sname) =
                                attr_by_qname_or_local(&e, "text:style-name", "style-name")
                            {
                                if let Some(s) = self.styles.styles.get(&sname) {
                                    merge_text_style(&mut next_style, &s.text_style);
                                    if s.monospace {
                                        next_mono = true;
                                    }
                                }
                            }
                            style_stack.push((next_style, next_mono));
                        }
                        "a" => {
                            let url = attr_by_qname_or_local(&e, "xlink:href", "href")
                                .unwrap_or_default();
                            link_stack.push((url, Vec::new()));
                        }
                        "frame" => {
                            let w_pt = attr_by_qname_or_local(&e, "svg:width", "width")
                                .and_then(|v| parse_odf_length_pt(&v));
                            let h_pt = attr_by_qname_or_local(&e, "svg:height", "height")
                                .and_then(|v| parse_odf_length_pt(&v));
                            if let Some(inline) = self.parse_frame(reader, w_pt, h_pt)? {
                                push_odt_inline(inline, &mut inlines, &mut link_stack);
                            }
                        }
                        "math" => {
                            if let Some(expr) = parse_math_element(reader, self.cancel)? {
                                push_odt_inline(
                                    Inline::MathInline(expr),
                                    &mut inlines,
                                    &mut link_stack,
                                );
                            }
                        }
                        "note" | "change-start" | "change-end" => {
                            skip_odt_element(reader, &local, self.cancel)?;
                        }
                        _ => {}
                    }
                }
                Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                    "s" => {
                        let count = attr_by_qname_or_local(&e, "text:c", "c")
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(1)
                            .min(MAX_SPACES_COUNT);
                        let (style, mono) = style_stack.last().copied().unwrap_or_default();
                        let text = " ".repeat(count);
                        push_odt_text(text, style, mono && !in_code_block, &mut inlines, &mut link_stack);
                    }
                    "tab" => {
                        let (style, mono) = style_stack.last().copied().unwrap_or_default();
                        push_odt_text(
                            "\t".to_string(),
                            style,
                            mono && !in_code_block,
                            &mut inlines,
                            &mut link_stack,
                        );
                    }
                    "line-break" => {
                        push_odt_inline(Inline::LineBreak, &mut inlines, &mut link_stack);
                    }
                    "image" => {
                        if let Some(href) = attr_by_qname_or_local(&e, "xlink:href", "href") {
                            if let Some(img) = self.load_picture(&href, None, None, "")? {
                                push_odt_inline(Inline::Image(img), &mut inlines, &mut link_stack);
                            }
                        }
                    }
                    _ => {}
                },
                Ok(Event::Text(t)) => {
                    let content = t.xml10_content();
                    if !content.is_empty() {
                        let (style, mono) = style_stack.last().copied().unwrap_or_default();
                        push_odt_text(
                            content.into_owned(),
                            style,
                            mono && !in_code_block,
                            &mut inlines,
                            &mut link_stack,
                        );
                    }
                }
                Ok(Event::GeneralRef(r)) => {
                    let decoded = decode_general_ref(&r);
                    let (style, mono) = style_stack.last().copied().unwrap_or_default();
                    push_odt_text(
                        decoded,
                        style,
                        mono && !in_code_block,
                        &mut inlines,
                        &mut link_stack,
                    );
                }
                Ok(Event::CData(c)) => {
                    let content = c.xml10_content();
                    let (style, mono) = style_stack.last().copied().unwrap_or_default();
                    push_odt_text(
                        content.into_owned(),
                        style,
                        mono && !in_code_block,
                        &mut inlines,
                        &mut link_stack,
                    );
                }
                Ok(Event::End(e)) => {
                    let local = e.local_name();
                    if local.as_ref() == "span" && style_stack.len() > 1 {
                        style_stack.pop();
                    } else if local.as_ref() == "a" {
                        if let Some((url, text)) = link_stack.pop() {
                            if url.is_empty() {
                                for item in text {
                                    push_odt_inline(item, &mut inlines, &mut link_stack);
                                }
                            } else {
                                push_odt_inline(
                                    Inline::Link {
                                        text: normalize_inlines(text),
                                        url,
                                        title: None,
                                    },
                                    &mut inlines,
                                    &mut link_stack,
                                );
                            }
                        }
                    } else if local.as_ref() == end_tag {
                        break;
                    }
                }
                Ok(Event::Eof) => break,
                Err(err) => {
                    return Err(ToolkitError::MalformedDocument {
                        format: DocFormat::Odt,
                        reason: format!("XML parse error inside paragraph: {err}"),
                    });
                }
                _ => {}
            }
        }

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

        Ok(normalize_inlines(inlines))
    }

    fn parse_frame(
        &mut self,
        reader: &mut Reader<&[u8]>,
        width_pt: Option<f32>,
        height_pt: Option<f32>,
    ) -> ToolkitResult<Option<Inline>> {
        let mut href: Option<String> = None;
        let mut alt = String::new();
        let mut math_expr: Option<String> = None;
        let mut cur_meta_tag: Option<&'static str> = None;
        let mut meta_buf = String::new();

        loop {
            self.cancel.check()?;
            match reader.read_event() {
                Ok(Event::Start(e)) => {
                    let local = e.local_name().as_ref().to_string();
                    match local.as_str() {
                        "image" => {
                            if href.is_none() {
                                href = attr_by_qname_or_local(&e, "xlink:href", "href");
                            }
                        }
                        "math" => {
                            math_expr = parse_math_element(reader, self.cancel)?;
                        }
                        "title" => {
                            meta_buf.clear();
                            cur_meta_tag = Some("title");
                        }
                        "desc" => {
                            meta_buf.clear();
                            cur_meta_tag = Some("desc");
                        }
                        _ => {}
                    }
                }
                Ok(Event::Empty(e)) => {
                    if e.local_name().as_ref() == "image" && href.is_none() {
                        href = attr_by_qname_or_local(&e, "xlink:href", "href");
                    }
                }
                Ok(Event::Text(t)) if cur_meta_tag.is_some() => {
                    meta_buf.push_str(&t.xml10_content());
                }
                Ok(Event::GeneralRef(r)) if cur_meta_tag.is_some() => {
                    meta_buf.push_str(&decode_general_ref(&r));
                }
                Ok(Event::End(e)) => match e.local_name().as_ref() {
                    "title" | "desc" => {
                        if let Some(tag) = cur_meta_tag.take() {
                            let val = meta_buf.trim();
                            if !val.is_empty() && (alt.is_empty() || tag == "desc") {
                                alt = val.to_string();
                            }
                        }
                    }
                    "frame" => break,
                    _ => {}
                },
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
        }

        if let Some(expr) = math_expr {
            return Ok(Some(Inline::MathInline(expr)));
        }
        if let Some(path) = href {
            if let Some(img) = self.load_picture(&path, width_pt, height_pt, &alt)? {
                return Ok(Some(Inline::Image(img)));
            }
        }
        Ok(None)
    }

    fn load_picture(
        &mut self,
        href: &str,
        width_pt: Option<f32>,
        height_pt: Option<f32>,
        alt: &str,
    ) -> ToolkitResult<Option<EmbeddedImage>> {
        if is_external_uri(href) {
            return Ok(None);
        }
        let Some(zip_path) = resolve_zip_relative_path("", href) else {
            return Ok(None);
        };
        let Some(data) = read_zip_entry_bytes(
            self.archive,
            &zip_path,
            MAX_MEDIA_ENTRY_BYTES,
            self.cancel,
            DocFormat::Odt,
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

    fn parse_list(
        &mut self,
        reader: &mut Reader<&[u8]>,
        style_name: Option<&str>,
        level: usize,
    ) -> ToolkitResult<Block> {
        let kind = self.styles.list_kind(style_name, level);
        let mut items: Vec<ListItem> = Vec::new();

        loop {
            self.cancel.check()?;
            match reader.read_event() {
                Ok(Event::Start(e)) if e.local_name().as_ref() == "list-item" => {
                    let blocks = self.parse_list_item(reader, style_name, level)?;
                    items.push(ListItem { blocks });
                }
                Ok(Event::Start(e)) if e.local_name().as_ref() == "list-header" => {
                    let blocks = self.parse_list_item_tag(reader, "list-header", style_name, level)?;
                    items.push(ListItem { blocks });
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == "list" => break,
                Ok(Event::Eof) => break,
                Err(err) => {
                    return Err(ToolkitError::MalformedDocument {
                        format: DocFormat::Odt,
                        reason: format!("XML error inside list: {err}"),
                    });
                }
                _ => {}
            }
        }

        Ok(Block::List { kind, items })
    }

    fn parse_list_item(
        &mut self,
        reader: &mut Reader<&[u8]>,
        inherited_style: Option<&str>,
        level: usize,
    ) -> ToolkitResult<Vec<Block>> {
        self.parse_list_item_tag(reader, "list-item", inherited_style, level)
    }

    fn parse_list_item_tag(
        &mut self,
        reader: &mut Reader<&[u8]>,
        end_tag: &str,
        inherited_style: Option<&str>,
        level: usize,
    ) -> ToolkitResult<Vec<Block>> {
        let mut raw_items: Vec<OdtRawItem> = Vec::new();
        loop {
            self.cancel.check()?;
            match reader.read_event() {
                Ok(Event::Start(e)) => {
                    let local = e.local_name().as_ref().to_string();
                    match local.as_str() {
                        "p" => raw_items.extend(self.parse_paragraph(&e, reader)?),
                        "h" => {
                            let sname = attr_by_qname_or_local(&e, "text:style-name", "style-name");
                            let style = sname.as_deref().and_then(|n| self.styles.styles.get(n));
                            let inlines = self.parse_inlines(reader, "h", style, false)?;
                            if inlines_have_visible_content(&inlines) {
                                raw_items.push(OdtRawItem::Block(Block::Paragraph(inlines)));
                            }
                        }
                        "list" => {
                            let own_style =
                                attr_by_qname_or_local(&e, "text:style-name", "style-name");
                            let effective = own_style.as_deref().or(inherited_style);
                            let nested = self.parse_list(reader, effective, level + 1)?;
                            raw_items.push(OdtRawItem::Block(nested));
                        }
                        "table" => {
                            let tbl = self.parse_table(reader)?;
                            raw_items.push(OdtRawItem::Block(Block::Table(tbl)));
                        }
                        _ => {}
                    }
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == end_tag => break,
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
        }
        Ok(group_odt_items(raw_items))
    }

    fn parse_table(&mut self, reader: &mut Reader<&[u8]>) -> ToolkitResult<TableBlock> {
        let mut headers = Vec::new();
        let mut rows = Vec::new();
        let mut in_header_rows = false;
        let mut alignments = Vec::new();

        loop {
            self.cancel.check()?;
            match reader.read_event() {
                Ok(Event::Start(e)) => match e.local_name().as_ref() {
                    "table-header-rows" => in_header_rows = true,
                    "table-row" => {
                        let (row, row_aligns) = self.parse_table_row(reader, in_header_rows)?;
                        if alignments.is_empty() && !row_aligns.is_empty() {
                            alignments = row_aligns;
                        }
                        if !row.cells.is_empty() {
                            if in_header_rows {
                                headers.push(row);
                            } else {
                                rows.push(row);
                            }
                        }
                    }
                    _ => {}
                },
                Ok(Event::End(e)) => match e.local_name().as_ref() {
                    "table-header-rows" => in_header_rows = false,
                    "table" => break,
                    _ => {}
                },
                Ok(Event::Eof) => break,
                Err(err) => {
                    return Err(ToolkitError::MalformedDocument {
                        format: DocFormat::Odt,
                        reason: format!("XML error inside table: {err}"),
                    });
                }
                _ => {}
            }
        }

        Ok(TableBlock {
            headers,
            rows,
            alignments,
        })
    }

    fn parse_table_row(
        &mut self,
        reader: &mut Reader<&[u8]>,
        is_header: bool,
    ) -> ToolkitResult<(TableRow, Vec<TableAlignment>)> {
        let mut cells: Vec<TableCell> = Vec::new();
        let mut aligns: Vec<TableAlignment> = Vec::new();

        loop {
            self.cancel.check()?;
            match reader.read_event() {
                Ok(Event::Start(e)) => match e.local_name().as_ref() {
                    "table-cell" => {
                        let colspan = attr_by_qname_or_local(
                            &e,
                            "table:number-columns-spanned",
                            "number-columns-spanned",
                        )
                        .and_then(|v| v.parse::<u32>().ok())
                        .unwrap_or(1)
                        .max(1);
                        let rowspan = attr_by_qname_or_local(
                            &e,
                            "table:number-rows-spanned",
                            "number-rows-spanned",
                        )
                        .and_then(|v| v.parse::<u32>().ok())
                        .unwrap_or(1)
                        .max(1);
                        let repeat = attr_by_qname_or_local(
                            &e,
                            "table:number-columns-repeated",
                            "number-columns-repeated",
                        )
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(1)
                        .min(MAX_REPEAT_COUNT);

                        let (raw_items, first_align) = self.parse_table_cell(reader)?;
                        let blocks = group_odt_items(raw_items);
                        let effective_repeat = if blocks.is_empty() && repeat > 8 {
                            repeat.min(8)
                        } else {
                            repeat
                        };
                        for _ in 0..effective_repeat {
                            cells.push(TableCell {
                                blocks: blocks.clone(),
                                is_header,
                                colspan,
                                rowspan,
                            });
                            for _ in 0..colspan {
                                aligns.push(first_align);
                            }
                        }
                    }
                    "covered-table-cell" => {
                        skip_odt_element(reader, "covered-table-cell", self.cancel)?;
                    }
                    _ => {}
                },
                Ok(Event::Empty(e)) => {
                    if e.local_name().as_ref() == "table-cell" {
                        let colspan = attr_by_qname_or_local(
                            &e,
                            "table:number-columns-spanned",
                            "number-columns-spanned",
                        )
                        .and_then(|v| v.parse::<u32>().ok())
                        .unwrap_or(1)
                        .max(1);
                        let rowspan = attr_by_qname_or_local(
                            &e,
                            "table:number-rows-spanned",
                            "number-rows-spanned",
                        )
                        .and_then(|v| v.parse::<u32>().ok())
                        .unwrap_or(1)
                        .max(1);
                        let repeat = attr_by_qname_or_local(
                            &e,
                            "table:number-columns-repeated",
                            "number-columns-repeated",
                        )
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(1);
                        if repeat <= 16 {
                            for _ in 0..repeat {
                                cells.push(TableCell {
                                    blocks: Vec::new(),
                                    is_header,
                                    colspan,
                                    rowspan,
                                });
                                aligns.push(TableAlignment::Auto);
                            }
                        }
                    }
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == "table-row" => break,
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
        }

        // Trim trailing empty cells generated by padding repeats.
        while cells
            .last()
            .is_some_and(|c| c.blocks.is_empty() && c.colspan == 1 && c.rowspan == 1)
        {
            cells.pop();
            aligns.pop();
        }

        Ok((TableRow { cells }, aligns))
    }

    fn parse_table_cell(
        &mut self,
        reader: &mut Reader<&[u8]>,
    ) -> ToolkitResult<(Vec<OdtRawItem>, TableAlignment)> {
        let mut raw_items = Vec::new();
        let mut first_align = TableAlignment::Auto;
        loop {
            self.cancel.check()?;
            match reader.read_event() {
                Ok(Event::Start(e)) => {
                    let local = e.local_name().as_ref().to_string();
                    match local.as_str() {
                        "p" => {
                            if first_align == TableAlignment::Auto {
                                if let Some(sname) =
                                    attr_by_qname_or_local(&e, "text:style-name", "style-name")
                                {
                                    if let Some(s) = self.styles.styles.get(&sname) {
                                        first_align = s.align;
                                    }
                                }
                            }
                            raw_items.extend(self.parse_paragraph(&e, reader)?);
                        }
                        "h" => {
                            let sname = attr_by_qname_or_local(&e, "text:style-name", "style-name");
                            let style = sname.as_deref().and_then(|n| self.styles.styles.get(n));
                            let inlines = self.parse_inlines(reader, "h", style, false)?;
                            if inlines_have_visible_content(&inlines) {
                                raw_items.push(OdtRawItem::Block(Block::Paragraph(inlines)));
                            }
                        }
                        "list" => {
                            let sname = attr_by_qname_or_local(&e, "text:style-name", "style-name");
                            raw_items.push(OdtRawItem::Block(self.parse_list(
                                reader,
                                sname.as_deref(),
                                1,
                            )?));
                        }
                        "table" => {
                            raw_items.push(OdtRawItem::Block(Block::Table(
                                self.parse_table(reader)?,
                            )));
                        }
                        _ => {}
                    }
                }
                Ok(Event::End(e)) if e.local_name().as_ref() == "table-cell" => break,
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
        }
        Ok((raw_items, first_align))
    }
}

fn parse_math_element(
    reader: &mut Reader<&[u8]>,
    cancel: &CancellationToken,
) -> ToolkitResult<Option<String>> {
    let mut annotation = String::new();
    let mut fallback = String::new();
    let mut in_annotation = false;
    let mut in_mtext = false;

    loop {
        cancel.check()?;
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "annotation" => in_annotation = true,
                "mtext" | "mi" | "mn" | "mo" => in_mtext = true,
                _ => {}
            },
            Ok(Event::Text(t)) => {
                let content = t.xml10_content();
                if in_annotation {
                    annotation.push_str(&content);
                } else if in_mtext {
                    fallback.push_str(&content);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                let decoded = decode_general_ref(&r);
                if in_annotation {
                    annotation.push_str(&decoded);
                } else if in_mtext {
                    fallback.push_str(&decoded);
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "annotation" => in_annotation = false,
                "mtext" | "mi" | "mn" | "mo" => in_mtext = false,
                "math" => break,
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }

    let picked = if !annotation.trim().is_empty() {
        annotation.trim().to_string()
    } else {
        fallback.trim().to_string()
    };
    Ok((!picked.is_empty()).then_some(picked))
}

fn parse_odf_length_pt(raw: &str) -> Option<f32> {
    let trimmed = raw.trim().to_ascii_lowercase();
    let unit_start = trimmed
        .find(|ch: char| !ch.is_ascii_digit() && ch != '.' && ch != '-')
        .unwrap_or(trimmed.len());
    let num = trimmed[..unit_start].parse::<f32>().ok()?;
    let unit = trimmed[unit_start..].trim();
    let pt = match unit {
        "pt" | "" => num,
        "in" => num * 72.0,
        "cm" => num * (72.0 / 2.54),
        "mm" => num * (72.0 / 25.4),
        "px" => num * (72.0 / 96.0),
        _ => return None,
    };
    (pt > 0.0).then_some(pt)
}

fn push_odt_inline(
    inline: Inline,
    inlines: &mut Vec<Inline>,
    link_stack: &mut [(String, Vec<Inline>)],
) {
    if let Some((_, buf)) = link_stack.last_mut() {
        buf.push(inline);
    } else {
        inlines.push(inline);
    }
}

fn push_odt_text(
    text: String,
    style: TextStyle,
    as_code: bool,
    inlines: &mut Vec<Inline>,
    link_stack: &mut [(String, Vec<Inline>)],
) {
    let inline = if as_code {
        Inline::Code(text)
    } else {
        Inline::Text { text, style }
    };
    push_odt_inline(inline, inlines, link_stack);
}

fn group_odt_items(items: Vec<OdtRawItem>) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut idx = 0usize;
    while idx < items.len() {
        match &items[idx] {
            OdtRawItem::Block(b) => {
                blocks.push(b.clone());
                idx += 1;
            }
            OdtRawItem::CodeLine(_) => {
                let mut lines = Vec::new();
                while let Some(OdtRawItem::CodeLine(line)) = items.get(idx) {
                    lines.push(line.clone());
                    idx += 1;
                }
                blocks.push(Block::CodeBlock {
                    language: None,
                    code: lines.join("\n"),
                });
            }
            OdtRawItem::QuoteBlock(_) => {
                let mut qblocks = Vec::new();
                while let Some(OdtRawItem::QuoteBlock(b)) = items.get(idx) {
                    qblocks.push(b.clone());
                    idx += 1;
                }
                blocks.push(Block::BlockQuote(qblocks));
            }
        }
    }
    blocks
}

fn skip_odt_element(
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

// =============================================================================
// ODT Writer
// =============================================================================

struct OdtMediaItem {
    zip_path: String,
    mime_type: &'static str,
    data: Vec<u8>,
}

struct OdtListStyle {
    name: String,
    levels: BTreeMap<usize, ListKind>,
}

struct OdtBuildState<'a> {
    cancel: &'a CancellationToken,
    text_styles: Vec<(String, TextStyle, bool)>,
    text_style_map: HashMap<(bool, bool, bool, bool, bool, bool, bool), String>,
    list_styles: Vec<OdtListStyle>,
    media: Vec<OdtMediaItem>,
    next_media_id: usize,
}

impl<'a> OdtBuildState<'a> {
    fn new(cancel: &'a CancellationToken) -> Self {
        Self {
            cancel,
            text_styles: Vec::new(),
            text_style_map: HashMap::new(),
            list_styles: Vec::new(),
            media: Vec::new(),
            next_media_id: 1,
        }
    }

    fn text_style_name(&mut self, style: TextStyle, is_code: bool) -> Option<String> {
        if !is_code
            && !style.bold
            && !style.italic
            && !style.underline
            && !style.strikethrough
            && !style.superscript
            && !style.subscript
        {
            return None;
        }
        let key = (
            style.bold,
            style.italic,
            style.underline,
            style.strikethrough,
            style.superscript,
            style.subscript,
            is_code,
        );
        if let Some(existing) = self.text_style_map.get(&key) {
            return Some(existing.clone());
        }
        let name = format!("T{}", self.text_styles.len() + 1);
        self.text_styles.push((name.clone(), style, is_code));
        self.text_style_map.insert(key, name.clone());
        Some(name)
    }

    fn allocate_list_style(&mut self, root_kind: ListKind) -> usize {
        let idx = self.list_styles.len();
        let name = format!("L{}", idx + 1);
        let mut levels = BTreeMap::new();
        levels.insert(1, root_kind);
        self.list_styles.push(OdtListStyle { name, levels });
        idx
    }

    fn set_list_level(&mut self, list_idx: usize, level: usize, kind: ListKind) {
        if let Some(ls) = self.list_styles.get_mut(list_idx) {
            ls.levels.entry(level).or_insert(kind);
        }
    }

    fn add_image(&mut self, img: &EmbeddedImage) -> Option<String> {
        if img.data.is_empty() {
            return None;
        }
        let ext = safe_media_extension(&img.mime_type, img.filename.as_deref());
        let mime = mime_for_media_extension(ext);
        let id = self.next_media_id;
        self.next_media_id += 1;
        let zip_path = format!("Pictures/image{id}.{ext}");
        self.media.push(OdtMediaItem {
            zip_path: zip_path.clone(),
            mime_type: mime,
            data: img.data.clone(),
        });
        Some(zip_path)
    }
}

fn write_odt_archive(
    doc: &DocumentIR,
    output: &mut dyn Write,
    ctx: &ConversionContext<'_>,
) -> ToolkitResult<()> {
    ctx.cancel.check()?;
    let mut state = OdtBuildState::new(ctx.cancel);
    let mut body = String::new();
    for block in &doc.blocks {
        ctx.cancel.check()?;
        write_odt_block(block, None, &mut state, &mut body)?;
    }

    let content_xml = build_odt_content_xml(&body, &state);
    let styles_xml = build_odt_styles_xml(ctx.options.page_size, ctx.options.margin_pt);
    let meta_xml = build_odt_meta_xml(&doc.meta);
    let manifest_xml = build_odt_manifest_xml(&state.media);

    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut buffer);

        // ODF 1.2/1.3 requirement: `mimetype` MUST be the very first entry, stored uncompressed.
        let stored_opts =
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zip.start_file("mimetype", stored_opts)
            .map_err(|err| ToolkitError::MalformedDocument {
                format: DocFormat::Odt,
                reason: format!("Failed writing ODT mimetype entry: {err}"),
            })?;
        zip.write_all(ODT_MIMETYPE)?;

        let deflated_opts =
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        let entries: [(&str, &str); 4] = [
            ("META-INF/manifest.xml", &manifest_xml),
            ("meta.xml", &meta_xml),
            ("styles.xml", &styles_xml),
            ("content.xml", &content_xml),
        ];
        for (name, xml) in entries {
            ctx.cancel.check()?;
            zip.start_file(name, deflated_opts)
                .map_err(|err| ToolkitError::MalformedDocument {
                    format: DocFormat::Odt,
                    reason: format!("Failed writing ODT entry '{name}': {err}"),
                })?;
            zip.write_all(xml.as_bytes())?;
        }

        for media in &state.media {
            ctx.cancel.check()?;
            zip.start_file(&media.zip_path, deflated_opts)
                .map_err(|err| ToolkitError::MalformedDocument {
                    format: DocFormat::Odt,
                    reason: format!("Failed writing ODT media '{}': {err}", media.zip_path),
                })?;
            zip.write_all(&media.data)?;
        }

        zip.finish().map_err(|err| ToolkitError::MalformedDocument {
            format: DocFormat::Odt,
            reason: format!("Failed finalizing ODT archive: {err}"),
        })?;
    }

    output.write_all(&buffer.into_inner())?;
    Ok(())
}

fn write_odt_block(
    block: &Block,
    p_style_override: Option<&str>,
    state: &mut OdtBuildState<'_>,
    out: &mut String,
) -> ToolkitResult<()> {
    state.cancel.check()?;
    match block {
        Block::Heading { level, inlines } => {
            let lvl = (*level).clamp(1, 6);
            out.push_str(&format!(
                "<text:h text:style-name=\"Heading_20_{lvl}\" text:outline-level=\"{lvl}\">"
            ));
            write_odt_inlines(inlines, TextStyle::default(), state, out);
            out.push_str("</text:h>");
        }
        Block::Paragraph(inlines) => {
            let style_name = p_style_override.unwrap_or("Standard");
            out.push_str(&format!("<text:p text:style-name=\"{style_name}\">"));
            write_odt_inlines(inlines, TextStyle::default(), state, out);
            out.push_str("</text:p>");
        }
        Block::BlockQuote(blocks) => {
            for inner in blocks {
                match inner {
                    Block::Paragraph(inlines) => {
                        out.push_str("<text:p text:style-name=\"Quotations\">");
                        write_odt_inlines(inlines, TextStyle::default(), state, out);
                        out.push_str("</text:p>");
                    }
                    other => write_odt_block(other, Some("Quotations"), state, out)?,
                }
            }
        }
        Block::List { kind, items } => {
            let list_idx = state.allocate_list_style(*kind);
            let style_name = state.list_styles[list_idx].name.clone();
            write_odt_list(items, list_idx, Some(&style_name), 1, *kind, state, out)?;
        }
        Block::Table(table) => write_odt_table(table, state, out)?,
        Block::CodeBlock { code, .. } => {
            for line in code.split('\n') {
                let clean = line.strip_suffix('\r').unwrap_or(line);
                out.push_str("<text:p text:style-name=\"Preformatted_20_Text\">");
                write_odt_encoded_text(clean, out);
                out.push_str("</text:p>");
            }
        }
        Block::MathBlock { latex } => {
            let escaped = escape_xml_text(latex);
            out.push_str(&format!(
                "<text:p text:style-name=\"MathBlock\"><draw:frame draw:style-name=\"fr1\" text:anchor-type=\"as-char\"><draw:object><math:math xmlns:math=\"http://www.w3.org/1998/Math/MathML\"><semantics><annotation encoding=\"application/x-tex\">{escaped}</annotation></semantics></math:math></draw:object></draw:frame></text:p>"
            ));
        }
        Block::Image(img) => {
            out.push_str("<text:p text:style-name=\"Standard\">");
            write_odt_image(img, state, out);
            out.push_str("</text:p>");
        }
        Block::HorizontalRule => {
            out.push_str("<text:p text:style-name=\"Horizontal_20_Line\"/>");
        }
        Block::PageBreak => {
            out.push_str("<text:p text:style-name=\"PageBreak\"/>");
        }
    }
    Ok(())
}

fn write_odt_list(
    items: &[ListItem],
    list_idx: usize,
    explicit_style: Option<&str>,
    level: usize,
    kind: ListKind,
    state: &mut OdtBuildState<'_>,
    out: &mut String,
) -> ToolkitResult<()> {
    state.set_list_level(list_idx, level, kind);
    if let Some(style_name) = explicit_style {
        out.push_str(&format!("<text:list text:style-name=\"{style_name}\">"));
    } else {
        out.push_str("<text:list>");
    }

    for item in items {
        state.cancel.check()?;
        out.push_str("<text:list-item>");
        for block in &item.blocks {
            match block {
                Block::List {
                    kind: nested_kind,
                    items: nested_items,
                } => {
                    write_odt_list(
                        nested_items,
                        list_idx,
                        None,
                        level + 1,
                        *nested_kind,
                        state,
                        out,
                    )?;
                }
                other => write_odt_block(other, None, state, out)?,
            }
        }
        out.push_str("</text:list-item>");
    }

    out.push_str("</text:list>");
    Ok(())
}

fn write_odt_table(
    table: &TableBlock,
    state: &mut OdtBuildState<'_>,
    out: &mut String,
) -> ToolkitResult<()> {
    let col_count = table
        .headers
        .iter()
        .chain(table.rows.iter())
        .map(|r| r.cells.iter().map(|c| c.colspan.max(1) as usize).sum::<usize>())
        .max()
        .unwrap_or(1)
        .max(1);

    out.push_str("<table:table table:style-name=\"Table1\">");
    out.push_str(&format!(
        "<table:table-column table:number-columns-repeated=\"{col_count}\"/>"
    ));

    if !table.headers.is_empty() {
        out.push_str("<table:table-header-rows>");
        write_odt_table_rows(&table.headers, true, &table.alignments, state, out)?;
        out.push_str("</table:table-header-rows>");
    }
    write_odt_table_rows(&table.rows, false, &table.alignments, state, out)?;
    out.push_str("</table:table>");
    Ok(())
}

fn write_odt_table_rows(
    rows: &[TableRow],
    is_header: bool,
    alignments: &[TableAlignment],
    state: &mut OdtBuildState<'_>,
    out: &mut String,
) -> ToolkitResult<()> {
    // Active rowspan coverage: col -> (remaining_rows, colspan)
    let mut active_rowspans: HashMap<u32, (u32, u32)> = HashMap::new();

    for row in rows {
        state.cancel.check()?;
        out.push_str("<table:table-row>");
        let mut col = 0u32;

        for cell in &row.cells {
            while let Some((rem, span)) = active_rowspans.get(&col).copied() {
                for _ in 0..span {
                    out.push_str("<table:covered-table-cell/>");
                }
                if rem <= 1 {
                    active_rowspans.remove(&col);
                } else {
                    active_rowspans.insert(col, (rem - 1, span));
                }
                col += span;
            }

            let colspan = cell.colspan.max(1);
            let rowspan = cell.rowspan.max(1);
            out.push_str("<table:table-cell office:value-type=\"string\"");
            if colspan > 1 {
                out.push_str(&format!(" table:number-columns-spanned=\"{colspan}\""));
            }
            if rowspan > 1 {
                out.push_str(&format!(" table:number-rows-spanned=\"{rowspan}\""));
                active_rowspans.insert(col, (rowspan - 1, colspan));
            }
            out.push('>');

            let align = alignments.get(col as usize).copied().unwrap_or(TableAlignment::Auto);
            let p_style = match align {
                TableAlignment::Left => "P_left",
                TableAlignment::Center => "P_center",
                TableAlignment::Right => "P_right",
                TableAlignment::Auto => "Standard",
            };
            let base_style = if is_header || cell.is_header {
                TextStyle {
                    bold: true,
                    ..TextStyle::default()
                }
            } else {
                TextStyle::default()
            };

            if cell.blocks.is_empty() {
                out.push_str(&format!("<text:p text:style-name=\"{p_style}\"/>"));
            } else {
                for block in &cell.blocks {
                    if let Block::Paragraph(inlines) = block {
                        out.push_str(&format!("<text:p text:style-name=\"{p_style}\">"));
                        write_odt_inlines(inlines, base_style, state, out);
                        out.push_str("</text:p>");
                    } else {
                        write_odt_block(block, Some(p_style), state, out)?;
                    }
                }
            }
            out.push_str("</table:table-cell>");

            for _ in 1..colspan {
                out.push_str("<table:covered-table-cell/>");
            }
            col += colspan;
        }

        let mut trailing_cols: Vec<u32> = active_rowspans
            .keys()
            .copied()
            .filter(|&c| c >= col)
            .collect();
        trailing_cols.sort_unstable();
        for tcol in trailing_cols {
            if let Some((rem, span)) = active_rowspans.get(&tcol).copied() {
                for _ in 0..span {
                    out.push_str("<table:covered-table-cell/>");
                }
                if rem <= 1 {
                    active_rowspans.remove(&tcol);
                } else {
                    active_rowspans.insert(tcol, (rem - 1, span));
                }
            }
        }

        out.push_str("</table:table-row>");
    }

    Ok(())
}

fn write_odt_inlines(
    inlines: &[Inline],
    base_style: TextStyle,
    state: &mut OdtBuildState<'_>,
    out: &mut String,
) {
    for inline in inlines {
        match inline {
            Inline::Text { text, style } => {
                let mut merged = base_style;
                merge_text_style(&mut merged, style);
                if let Some(sname) = state.text_style_name(merged, false) {
                    out.push_str(&format!("<text:span text:style-name=\"{sname}\">"));
                    write_odt_encoded_text(text, out);
                    out.push_str("</text:span>");
                } else {
                    write_odt_encoded_text(text, out);
                }
            }
            Inline::Code(text) => {
                if let Some(sname) = state.text_style_name(base_style, true) {
                    out.push_str(&format!("<text:span text:style-name=\"{sname}\">"));
                    write_odt_encoded_text(text, out);
                    out.push_str("</text:span>");
                } else {
                    write_odt_encoded_text(text, out);
                }
            }
            Inline::MathInline(expr) => {
                let escaped = escape_xml_text(expr);
                out.push_str(&format!(
                    "<draw:frame draw:style-name=\"fr1\" text:anchor-type=\"as-char\"><draw:object><math:math xmlns:math=\"http://www.w3.org/1998/Math/MathML\"><semantics><annotation encoding=\"application/x-tex\">{escaped}</annotation></semantics></math:math></draw:object></draw:frame>"
                ));
            }
            Inline::Link { text, url, .. } => {
                out.push_str(&format!(
                    "<text:a xlink:type=\"simple\" xlink:href=\"{}\">",
                    escape_xml_attr(url)
                ));
                write_odt_inlines(text, base_style, state, out);
                out.push_str("</text:a>");
            }
            Inline::Image(img) => {
                write_odt_image(img, state, out);
            }
            Inline::LineBreak => {
                out.push_str("<text:line-break/>");
            }
        }
    }
}

fn write_odt_image(img: &EmbeddedImage, state: &mut OdtBuildState<'_>, out: &mut String) {
    let Some(zip_path) = state.add_image(img) else {
        if !img.alt.is_empty() {
            write_odt_encoded_text(&img.alt, out);
        }
        return;
    };
    let (w_pt, h_pt) = image_dimensions_or_default(img);
    let name = escape_xml_attr(img.filename.as_deref().unwrap_or(&img.id));
    out.push_str(&format!(
        "<draw:frame draw:style-name=\"fr1\" draw:name=\"{name}\" text:anchor-type=\"as-char\" svg:width=\"{w_pt:.2}pt\" svg:height=\"{h_pt:.2}pt\">"
    ));
    out.push_str(&format!(
        "<draw:image xlink:href=\"{}\" xlink:type=\"simple\" xlink:show=\"embed\" xlink:actuate=\"onLoad\"/>",
        escape_xml_attr(&zip_path)
    ));
    if !img.alt.is_empty() {
        out.push_str(&format!(
            "<svg:desc>{}</svg:desc>",
            escape_xml_text(&img.alt)
        ));
    }
    out.push_str("</draw:frame>");
}

fn write_odt_encoded_text(text: &str, out: &mut String) {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '\t' => {
                out.push_str("<text:tab/>");
                i += 1;
            }
            '\n' => {
                out.push_str("<text:line-break/>");
                i += 1;
            }
            '\r' => {
                i += 1;
            }
            ' ' => {
                let start = i;
                while i < chars.len() && chars[i] == ' ' {
                    i += 1;
                }
                let run = i - start;
                let at_edge = start == 0 || i == chars.len();
                if run == 1 && !at_edge {
                    out.push(' ');
                } else if run == 1 {
                    out.push_str("<text:s/>");
                } else {
                    out.push_str(&format!("<text:s text:c=\"{run}\"/>"));
                }
            }
            _ => {
                let start = i;
                while i < chars.len() && !matches!(chars[i], '\t' | '\n' | '\r' | ' ') {
                    i += 1;
                }
                let slice: String = chars[start..i].iter().collect();
                out.push_str(&escape_xml_text(&slice));
            }
        }
    }
}

fn build_odt_content_xml(body: &str, state: &OdtBuildState<'_>) -> String {
    let mut auto_styles = String::from(
        "<style:style style:name=\"Table1\" style:family=\"table\"><style:table-properties style:width=\"16cm\" table:align=\"margins\"/></style:style>\
<style:style style:name=\"fr1\" style:family=\"graphic\" style:parent-style-name=\"Graphics\"><style:graphic-properties style:vertical-pos=\"middle\" style:vertical-rel=\"baseline\"/></style:style>\
<style:style style:name=\"P_left\" style:family=\"paragraph\" style:parent-style-name=\"Standard\"><style:paragraph-properties fo:text-align=\"start\"/></style:style>\
<style:style style:name=\"P_center\" style:family=\"paragraph\" style:parent-style-name=\"Standard\"><style:paragraph-properties fo:text-align=\"center\"/></style:style>\
<style:style style:name=\"P_right\" style:family=\"paragraph\" style:parent-style-name=\"Standard\"><style:paragraph-properties fo:text-align=\"end\"/></style:style>\
<style:style style:name=\"PageBreak\" style:family=\"paragraph\" style:parent-style-name=\"Standard\"><style:paragraph-properties fo:break-before=\"page\"/></style:style>",
    );

    for (name, style, is_code) in &state.text_styles {
        auto_styles.push_str(&format!(
            "<style:style style:name=\"{name}\" style:family=\"text\"><style:text-properties"
        ));
        if *is_code {
            auto_styles.push_str(" style:font-name=\"Courier New\" fo:font-family=\"monospace\"");
        }
        if style.bold {
            auto_styles.push_str(" fo:font-weight=\"bold\" style:font-weight-asian=\"bold\"");
        }
        if style.italic {
            auto_styles.push_str(" fo:font-style=\"italic\" style:font-style-asian=\"italic\"");
        }
        if style.underline {
            auto_styles.push_str(" style:text-underline-style=\"solid\" style:text-underline-width=\"auto\"");
        }
        if style.strikethrough {
            auto_styles.push_str(" style:text-line-through-style=\"solid\"");
        }
        if style.superscript {
            auto_styles.push_str(" style:text-position=\"super 58%\"");
        } else if style.subscript {
            auto_styles.push_str(" style:text-position=\"sub 58%\"");
        }
        auto_styles.push_str("/></style:style>");
    }

    for ls in &state.list_styles {
        auto_styles.push_str(&format!("<text:list-style style:name=\"{}\">", ls.name));
        for level in 1..=10 {
            let kind = ls
                .levels
                .get(&level)
                .copied()
                .unwrap_or(ListKind::Unordered);
            match kind {
                ListKind::Unordered => {
                    auto_styles.push_str(&format!(
                        "<text:list-level-style-bullet text:level=\"{level}\" text:bullet-char=\"&#x2022;\"/>"
                    ));
                }
                ListKind::Ordered { start } => {
                    auto_styles.push_str(&format!(
                        "<text:list-level-style-number text:level=\"{level}\" style:num-suffix=\".\" style:num-format=\"1\" text:start-value=\"{start}\"/>"
                    ));
                }
            }
        }
        auto_styles.push_str("</text:list-style>");
    }

    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<office:document-content \
xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" \
xmlns:style=\"urn:oasis:names:tc:opendocument:xmlns:style:1.0\" \
xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\" \
xmlns:table=\"urn:oasis:names:tc:opendocument:xmlns:table:1.0\" \
xmlns:draw=\"urn:oasis:names:tc:opendocument:xmlns:drawing:1.0\" \
xmlns:fo=\"urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0\" \
xmlns:xlink=\"http://www.w3.org/1999/xlink\" \
xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
xmlns:svg=\"urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0\" \
xmlns:math=\"http://www.w3.org/1998/Math/MathML\" \
office:version=\"1.2\">\
<office:font-face-decls>\
<style:font-face style:name=\"Liberation Sans\" svg:font-family=\"'Liberation Sans'\" style:font-family-generic=\"swiss\"/>\
<style:font-face style:name=\"Courier New\" svg:font-family=\"'Courier New'\" style:font-family-generic=\"modern\" style:font-pitch=\"fixed\"/>\
</office:font-face-decls>\
<office:automatic-styles>{auto_styles}</office:automatic-styles>\
<office:body><office:text>{body}</office:text></office:body>\
</office:document-content>"
    )
}

fn build_odt_styles_xml(page_size: PageSize, margin_pt: f32) -> String {
    let (w_cm, h_cm) = match page_size {
        PageSize::A4 => ("21.0cm", "29.7cm"),
        PageSize::Letter => ("21.59cm", "27.94cm"),
    };
    let margin_cm = (margin_pt.max(18.0) * 2.54) / 72.0;

    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<office:document-styles \
xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" \
xmlns:style=\"urn:oasis:names:tc:opendocument:xmlns:style:1.0\" \
xmlns:fo=\"urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0\" \
xmlns:svg=\"urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0\" \
office:version=\"1.2\">\
<office:styles>\
<style:style style:name=\"Standard\" style:family=\"paragraph\" style:class=\"text\"/>\
<style:style style:name=\"Heading\" style:family=\"paragraph\" style:parent-style-name=\"Standard\"><style:text-properties fo:font-weight=\"bold\"/></style:style>\
<style:style style:name=\"Heading_20_1\" style:display-name=\"Heading 1\" style:family=\"paragraph\" style:parent-style-name=\"Heading\" style:default-outline-level=\"1\"><style:text-properties fo:font-size=\"20pt\" fo:font-weight=\"bold\"/></style:style>\
<style:style style:name=\"Heading_20_2\" style:display-name=\"Heading 2\" style:family=\"paragraph\" style:parent-style-name=\"Heading\" style:default-outline-level=\"2\"><style:text-properties fo:font-size=\"16pt\" fo:font-weight=\"bold\"/></style:style>\
<style:style style:name=\"Heading_20_3\" style:display-name=\"Heading 3\" style:family=\"paragraph\" style:parent-style-name=\"Heading\" style:default-outline-level=\"3\"><style:text-properties fo:font-size=\"14pt\" fo:font-weight=\"bold\"/></style:style>\
<style:style style:name=\"Heading_20_4\" style:display-name=\"Heading 4\" style:family=\"paragraph\" style:parent-style-name=\"Heading\" style:default-outline-level=\"4\"><style:text-properties fo:font-size=\"12pt\" fo:font-weight=\"bold\"/></style:style>\
<style:style style:name=\"Heading_20_5\" style:display-name=\"Heading 5\" style:family=\"paragraph\" style:parent-style-name=\"Heading\" style:default-outline-level=\"5\"><style:text-properties fo:font-size=\"11pt\" fo:font-weight=\"bold\"/></style:style>\
<style:style style:name=\"Heading_20_6\" style:display-name=\"Heading 6\" style:family=\"paragraph\" style:parent-style-name=\"Heading\" style:default-outline-level=\"6\"><style:text-properties fo:font-size=\"10pt\" fo:font-weight=\"bold\"/></style:style>\
<style:style style:name=\"Quotations\" style:family=\"paragraph\" style:parent-style-name=\"Standard\"><style:paragraph-properties fo:margin-left=\"1cm\"/><style:text-properties fo:font-style=\"italic\"/></style:style>\
<style:style style:name=\"Preformatted_20_Text\" style:display-name=\"Preformatted Text\" style:family=\"paragraph\" style:parent-style-name=\"Standard\"><style:text-properties style:font-name=\"Courier New\" fo:font-family=\"monospace\" fo:font-size=\"10pt\"/></style:style>\
<style:style style:name=\"MathBlock\" style:family=\"paragraph\" style:parent-style-name=\"Standard\"><style:paragraph-properties fo:text-align=\"center\"/></style:style>\
<style:style style:name=\"Horizontal_20_Line\" style:display-name=\"Horizontal Line\" style:family=\"paragraph\" style:parent-style-name=\"Standard\"><style:paragraph-properties fo:border-bottom=\"0.5pt solid #888888\"/></style:style>\
<style:style style:name=\"Graphics\" style:family=\"graphic\"/>\
</office:styles>\
<office:automatic-styles>\
<style:page-layout style:name=\"pm1\">\
<style:page-layout-properties fo:page-width=\"{w_cm}\" fo:page-height=\"{h_cm}\" fo:margin-top=\"{margin_cm:.2}cm\" fo:margin-bottom=\"{margin_cm:.2}cm\" fo:margin-left=\"{margin_cm:.2}cm\" fo:margin-right=\"{margin_cm:.2}cm\"/>\
</style:page-layout>\
</office:automatic-styles>\
<office:master-styles>\
<style:master-page style:name=\"Standard\" style:page-layout-name=\"pm1\"/>\
</office:master-styles>\
</office:document-styles>"
    )
}

fn build_odt_meta_xml(meta: &DocumentMeta) -> String {
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<office:document-meta \
xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" \
xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
xmlns:meta=\"urn:oasis:names:tc:opendocument:xmlns:meta:1.0\" \
office:version=\"1.2\"><office:meta><meta:generator>LocalConvert</meta:generator>",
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
    xml.push_str("</office:meta></office:document-meta>");
    xml
}

fn build_odt_manifest_xml(media: &[OdtMediaItem]) -> String {
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<manifest:manifest xmlns:manifest=\"urn:oasis:names:tc:opendocument:xmlns:manifest:1.0\" manifest:version=\"1.2\">\
<manifest:file-entry manifest:full-path=\"/\" manifest:version=\"1.2\" manifest:media-type=\"application/vnd.oasis.opendocument.text\"/>\
<manifest:file-entry manifest:full-path=\"content.xml\" manifest:media-type=\"text/xml\"/>\
<manifest:file-entry manifest:full-path=\"styles.xml\" manifest:media-type=\"text/xml\"/>\
<manifest:file-entry manifest:full-path=\"meta.xml\" manifest:media-type=\"text/xml\"/>",
    );
    for item in media {
        xml.push_str(&format!(
            "<manifest:file-entry manifest:full-path=\"{}\" manifest:media-type=\"{}\"/>",
            escape_xml_attr(&item.zip_path),
            item.mime_type
        ));
    }
    xml.push_str("</manifest:manifest>");
    xml
}
