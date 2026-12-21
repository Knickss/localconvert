use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};

use quick_xml::events::Event;
use quick_xml::Reader;
use zip::ZipArchive;

use crate::engines::text_util::{
    inlines_have_visible_content, infer_mime_from_path, normalize_inlines,
};
use crate::engines::xml_util::{
    attr_by_local, decode_general_ref, read_zip_entry_bytes, read_zip_entry_string,
    resolve_zip_relative_path, MAX_MEDIA_ENTRY_BYTES, MAX_XML_ENTRY_BYTES,
};
use crate::engines::{CancellationToken, ConversionContext, DocumentReader, ReadSeek};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::DocFormat;
use crate::ir::{
    Block, DocumentIR, DocumentMeta, EmbeddedImage, Inline, ListItem, ListKind, TableBlock,
    TableCell, TableRow,
};

const MAX_IWA_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
const PDF_MAGIC: &[u8] = b"%PDF-";

pub struct PagesReader;

impl DocumentReader for PagesReader {
    fn format(&self) -> DocFormat {
        DocFormat::Pages
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<DocumentIR> {
        read_pages_document(input, ctx)
    }
}

/// Extracts `QuickLook/Preview.pdf` bytes from an Apple `.pages` package when present.
///
/// Phase 5 can call this helper as a lossless fast path for `PAGES -> PDF` conversions.
pub fn extract_quicklook_preview_pdf(
    input: &mut dyn ReadSeek,
    cancel: &CancellationToken,
) -> ToolkitResult<Option<Vec<u8>>> {
    cancel.check()?;
    let _ = input.seek(SeekFrom::Start(0));
    let mut archive = ZipArchive::new(input).map_err(|err| ToolkitError::MalformedDocument {
        format: DocFormat::Pages,
        reason: format!("Invalid Apple Pages ZIP package: {err}"),
    })?;

    for candidate in ["QuickLook/Preview.pdf", "preview.pdf"] {
        if let Some(bytes) = read_zip_entry_bytes(
            &mut archive,
            candidate,
            MAX_MEDIA_ENTRY_BYTES,
            cancel,
            DocFormat::Pages,
        )? {
            let window = &bytes[..bytes.len().min(1024)];
            if window.windows(PDF_MAGIC.len()).any(|w| w == PDF_MAGIC) {
                return Ok(Some(bytes));
            }
        }
    }
    Ok(None)
}

fn read_pages_document(
    input: &mut dyn ReadSeek,
    ctx: &ConversionContext<'_>,
) -> ToolkitResult<DocumentIR> {
    ctx.cancel.check()?;
    let mut archive = ZipArchive::new(input).map_err(|err| ToolkitError::MalformedDocument {
        format: DocFormat::Pages,
        reason: format!("Invalid Apple Pages ZIP package: {err}"),
    })?;

    let mut iwa_entries: Vec<String> = Vec::new();
    let mut media_entries: Vec<String> = Vec::new();
    let mut legacy_xml_entry: Option<String> = None;

    for idx in 0..archive.len() {
        let Ok(entry) = archive.by_index(idx) else {
            continue;
        };
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().replace('\\', "/");
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".iwa") {
            iwa_entries.push(name);
        } else if (lower == "index.xml" || lower == "index.apxl") && legacy_xml_entry.is_none() {
            legacy_xml_entry = Some(name);
        } else if is_document_data_image(&lower) {
            media_entries.push(name);
        }
    }

    // Read Document.iwa first so referenced body storage IDs are prioritized.
    iwa_entries.sort_by(|a, b| {
        let a_doc = a.to_ascii_lowercase().ends_with("document.iwa");
        let b_doc = b.to_ascii_lowercase().ends_with("document.iwa");
        b_doc.cmp(&a_doc).then_with(|| a.cmp(b))
    });
    media_entries.sort();

    let mut meta = DocumentMeta {
        source_format: Some(DocFormat::Pages),
        ..DocumentMeta::default()
    };
    let mut blocks: Vec<Block> = Vec::new();
    let mut saw_valid_iwa = false;

    if !iwa_entries.is_empty() {
        let mut preferred_body_ids: HashSet<u64> = HashSet::new();
        let mut extracted_storages: Vec<ExtractedStorage> = Vec::new();

        for name in &iwa_entries {
            ctx.cancel.check()?;
            let Some(raw) = read_zip_entry_bytes(
                &mut archive,
                name,
                MAX_XML_ENTRY_BYTES,
                ctx.cancel,
                DocFormat::Pages,
            )?
            else {
                continue;
            };
            let Ok(decompressed) = decompress_iwa_bytes(&raw, ctx.cancel) else {
                continue;
            };
            let packets = parse_iwa_archive_stream(&decompressed, ctx.cancel)?;
            if !packets.is_empty() {
                saw_valid_iwa = true;
            }
            for packet in packets {
                collect_from_iwa_packet(
                    &packet,
                    &mut preferred_body_ids,
                    &mut extracted_storages,
                );
            }
        }

        // Order storages: Document.iwa body refs first, then kind==0 (body), then remaining.
        extracted_storages.sort_by_key(|s| {
            let is_ref = preferred_body_ids.contains(&s.archive_id);
            let is_body_kind = s.kind == Some(0);
            let is_header_footer = matches!(s.kind, Some(1) | Some(2));
            (!is_ref, !is_body_kind, is_header_footer, s.order)
        });

        let mut seen_texts: HashSet<String> = HashSet::new();
        for storage in extracted_storages {
            let trimmed = storage.text.trim();
            if trimmed.is_empty() || !seen_texts.insert(trimmed.to_string()) {
                continue;
            }
            blocks.extend(segment_pages_text(trimmed));
        }

        // Attach embedded document images from Data/* (excluding preview thumbnails).
        let mut img_counter = 0usize;
        for media_name in media_entries {
            ctx.cancel.check()?;
            if let Some(data) = read_zip_entry_bytes(
                &mut archive,
                &media_name,
                MAX_MEDIA_ENTRY_BYTES,
                ctx.cancel,
                DocFormat::Pages,
            )? {
                img_counter += 1;
                let filename = media_name.rsplit('/').next().map(|s| s.to_string());
                let mime_type = infer_mime_from_path(&media_name);
                blocks.push(Block::Image(EmbeddedImage {
                    id: format!("pages_img_{img_counter}"),
                    mime_type,
                    filename,
                    data,
                    alt: String::new(),
                    width_pt: None,
                    height_pt: None,
                }));
            }
        }
    }

    if blocks.is_empty() {
        if let Some(xml_name) = legacy_xml_entry {
            if let Some(xml) = read_zip_entry_string(
                &mut archive,
                &xml_name,
                MAX_XML_ENTRY_BYTES,
                ctx.cancel,
                DocFormat::Pages,
            )? {
                let legacy_blocks = parse_legacy_index_xml(
                    &xml,
                    &mut archive,
                    &mut meta,
                    ctx.cancel,
                )?;
                if !legacy_blocks.is_empty() {
                    return Ok(DocumentIR {
                        meta,
                        blocks: legacy_blocks,
                    });
                }
            }
        }
    }

    if !saw_valid_iwa && blocks.is_empty() {
        return Err(ToolkitError::MalformedDocument {
            format: DocFormat::Pages,
            reason: "Archive contains neither readable iWork .iwa streams nor legacy index.xml"
                .to_string(),
        });
    }

    Ok(DocumentIR { meta, blocks })
}

fn is_document_data_image(lower_path: &str) -> bool {
    if lower_path.starts_with("quicklook/") || lower_path.starts_with("metadata/") {
        return false;
    }
    let filename = lower_path.rsplit('/').next().unwrap_or(lower_path);
    if matches!(
        filename,
        "preview.jpg" | "preview-micro.jpg" | "preview-web.jpg" | "preview.png"
    ) {
        return false;
    }
    let in_data = lower_path.starts_with("data/");
    if !in_data {
        return false;
    }
    let ext = filename.rsplit('.').next().unwrap_or("");
    matches!(ext, "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff")
}

// =============================================================================
// Apple `.iwa` Framed Snappy Decompression
// =============================================================================

fn decompress_iwa_bytes(raw: &[u8], cancel: &CancellationToken) -> ToolkitResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut saw_snappy_header = false;
    let mut decoder = snap::raw::Decoder::new();

    while pos < raw.len() {
        cancel.check()?;
        if pos + 4 > raw.len() {
            return Err(ToolkitError::MalformedDocument {
                format: DocFormat::Pages,
                reason: "Truncated .iwa Snappy chunk header".to_string(),
            });
        }
        let chunk_type = raw[pos];
        let chunk_len = (raw[pos + 1] as usize)
            | ((raw[pos + 2] as usize) << 8)
            | ((raw[pos + 3] as usize) << 16);
        pos += 4;
        if pos + chunk_len > raw.len() {
            return Err(ToolkitError::MalformedDocument {
                format: DocFormat::Pages,
                reason: "Truncated .iwa Snappy chunk payload".to_string(),
            });
        }
        let payload = &raw[pos..pos + chunk_len];
        pos += chunk_len;

        match chunk_type {
            0xFF => {
                if payload == b"sNaPpY" {
                    saw_snappy_header = true;
                }
            }
            0x00 => {
                let decoded = if saw_snappy_header && payload.len() > 4 {
                    decoder
                        .decompress_vec(&payload[4..])
                        .or_else(|_| decoder.decompress_vec(payload))
                } else {
                    decoder.decompress_vec(payload).or_else(|e| {
                        if payload.len() > 4 {
                            decoder.decompress_vec(&payload[4..])
                        } else {
                            Err(e)
                        }
                    })
                }
                .map_err(|err| ToolkitError::MalformedDocument {
                    format: DocFormat::Pages,
                    reason: format!("Failed to decompress .iwa Snappy block: {err}"),
                })?;

                if out.len().saturating_add(decoded.len()) > MAX_IWA_DECOMPRESSED_BYTES {
                    return Err(ToolkitError::MalformedDocument {
                        format: DocFormat::Pages,
                        reason: "Decompressed .iwa stream exceeds size limit".to_string(),
                    });
                }
                out.extend_from_slice(&decoded);
            }
            0x01 => {
                let slice = if saw_snappy_header && payload.len() >= 4 {
                    &payload[4..]
                } else {
                    payload
                };
                if out.len().saturating_add(slice.len()) > MAX_IWA_DECOMPRESSED_BYTES {
                    return Err(ToolkitError::MalformedDocument {
                        format: DocFormat::Pages,
                        reason: "Decompressed .iwa stream exceeds size limit".to_string(),
                    });
                }
                out.extend_from_slice(slice);
            }
            _ => {
                // Skip unknown metadata/padding chunk types per Snappy framing spec.
            }
        }
    }

    Ok(out)
}

// =============================================================================
// Minimal Bounds-Checked Protobuf Wire-Format Reader
// =============================================================================

#[derive(Debug, Clone, Copy)]
enum ProtoVal<'a> {
    Varint(u64),
    Fixed64,
    LenDelim(&'a [u8]),
    Fixed32,
}

fn read_varint(data: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    for _ in 0..10 {
        let byte = *data.get(*pos)?;
        *pos += 1;
        result |= u64::from(byte & 0x7F).checked_shl(shift)?;
        if (byte & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
    }
    None
}

fn parse_proto_fields(data: &[u8]) -> Option<Vec<(u32, ProtoVal<'_>)>> {
    let mut fields = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let tag = read_varint(data, &mut pos)?;
        let field_num = (tag >> 3) as u32;
        if field_num == 0 {
            return None;
        }
        let wire_type = tag & 0x07;
        let val = match wire_type {
            0 => ProtoVal::Varint(read_varint(data, &mut pos)?),
            1 => {
                data.get(pos..pos + 8)?;
                pos += 8;
                ProtoVal::Fixed64
            }
            2 => {
                let len = read_varint(data, &mut pos)? as usize;
                let end = pos.checked_add(len)?;
                let slice = data.get(pos..end)?;
                pos = end;
                ProtoVal::LenDelim(slice)
            }
            5 => {
                data.get(pos..pos + 4)?;
                pos += 4;
                ProtoVal::Fixed32
            }
            _ => return None,
        };
        fields.push((field_num, val));
    }
    Some(fields)
}

#[derive(Debug)]
struct IwaMessage<'a> {
    message_type: u32,
    payload: &'a [u8],
}

#[derive(Debug)]
struct IwaPacket<'a> {
    archive_id: u64,
    messages: Vec<IwaMessage<'a>>,
}

fn parse_iwa_archive_stream<'a>(
    data: &'a [u8],
    cancel: &CancellationToken,
) -> ToolkitResult<Vec<IwaPacket<'a>>> {
    let mut packets = Vec::new();
    let mut pos = 0usize;

    while pos < data.len() {
        cancel.check()?;
        let Some(info_len) = read_varint(data, &mut pos).and_then(|v| usize::try_from(v).ok())
        else {
            break;
        };
        let Some(info_end) = pos.checked_add(info_len) else {
            break;
        };
        let Some(info_bytes) = data.get(pos..info_end) else {
            break;
        };
        pos = info_end;

        let Some(info_fields) = parse_proto_fields(info_bytes) else {
            break;
        };

        let mut archive_id = 0u64;
        let mut msg_specs: Vec<(u32, usize)> = Vec::new();
        for (field_num, val) in info_fields {
            match (field_num, val) {
                (1, ProtoVal::Varint(id)) => archive_id = id,
                (2, ProtoVal::LenDelim(mi_bytes)) => {
                    if let Some(mi_fields) = parse_proto_fields(mi_bytes) {
                        let mut msg_type = 0u32;
                        let mut msg_len = 0usize;
                        for (mnum, mval) in mi_fields {
                            match (mnum, mval) {
                                (1, ProtoVal::Varint(t)) => msg_type = t as u32,
                                (3, ProtoVal::Varint(l)) => msg_len = l as usize,
                                _ => {}
                            }
                        }
                        msg_specs.push((msg_type, msg_len));
                    }
                }
                _ => {}
            }
        }

        let mut messages = Vec::with_capacity(msg_specs.len());
        let mut truncated = false;
        for (msg_type, msg_len) in msg_specs {
            let Some(end) = pos.checked_add(msg_len) else {
                truncated = true;
                break;
            };
            let Some(payload) = data.get(pos..end) else {
                truncated = true;
                break;
            };
            pos = end;
            messages.push(IwaMessage {
                message_type: msg_type,
                payload,
            });
        }
        if truncated {
            break;
        }
        packets.push(IwaPacket {
            archive_id,
            messages,
        });
    }

    Ok(packets)
}

struct ExtractedStorage {
    archive_id: u64,
    kind: Option<u64>,
    text: String,
    order: usize,
}

fn collect_from_iwa_packet(
    packet: &IwaPacket<'_>,
    preferred_body_ids: &mut HashSet<u64>,
    storages: &mut Vec<ExtractedStorage>,
) {
    for msg in &packet.messages {
        let Some(fields) = parse_proto_fields(msg.payload) else {
            continue;
        };

        // Pages DocumentArchive (10000): collect body_storage TSP.Reference (field 15).
        if msg.message_type == 10000 {
            for (fnum, val) in &fields {
                if *fnum == 15 {
                    if let ProtoVal::LenDelim(ref_bytes) = val {
                        if let Some(ref_fields) = parse_proto_fields(ref_bytes) {
                            for (rf, rv) in ref_fields {
                                if rf == 1 {
                                    if let ProtoVal::Varint(id) = rv {
                                        preferred_body_ids.insert(id);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // TSWP.StorageArchive uses message types 2001..=2025 (field 1 = kind, field 3 = text).
        let is_tswp_storage = (2001..=2025).contains(&msg.message_type);
        if is_tswp_storage {
            let mut kind: Option<u64> = None;
            let mut text = String::new();
            for (fnum, val) in fields {
                match (fnum, val) {
                    (1, ProtoVal::Varint(k)) if kind.is_none() => kind = Some(k),
                    (3, ProtoVal::LenDelim(bytes)) => {
                        if let Ok(chunk) = std::str::from_utf8(bytes) {
                            text.push_str(chunk);
                        }
                    }
                    _ => {}
                }
            }
            if has_readable_text(&text) {
                let order = storages.len();
                storages.push(ExtractedStorage {
                    archive_id: packet.archive_id,
                    kind,
                    text,
                    order,
                });
            }
        }
    }
}

fn has_readable_text(text: &str) -> bool {
    text.chars().any(|ch| ch.is_alphanumeric())
}

fn segment_pages_text(raw: &str) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut list_buf: Option<(ListKind, Vec<ListItem>)> = None;
    let mut table_buf: Vec<Vec<String>> = Vec::new();

    let flush_list = |list_buf: &mut Option<(ListKind, Vec<ListItem>)>, blocks: &mut Vec<Block>| {
        if let Some((kind, items)) = list_buf.take() {
            if !items.is_empty() {
                blocks.push(Block::List { kind, items });
            }
        }
    };

    let flush_table = |table_buf: &mut Vec<Vec<String>>, blocks: &mut Vec<Block>| {
        if !table_buf.is_empty() {
            let drained = std::mem::take(table_buf);
            if drained.len() == 1 {
                let text = drained[0].join("\t");
                blocks.push(Block::Paragraph(vec![Inline::plain(text)]));
            } else {
                let mut rows_iter = drained.into_iter();
                let header_row = rows_iter.next().map(|cols| TableRow {
                    cells: cols
                        .into_iter()
                        .map(|c| TableCell {
                            blocks: if c.is_empty() {
                                Vec::new()
                            } else {
                                vec![Block::Paragraph(vec![Inline::plain(c)])]
                            },
                            is_header: true,
                            colspan: 1,
                            rowspan: 1,
                        })
                        .collect(),
                });
                let body_rows: Vec<TableRow> = rows_iter
                    .map(|cols| TableRow {
                        cells: cols
                            .into_iter()
                            .map(|c| TableCell {
                                blocks: if c.is_empty() {
                                    Vec::new()
                                } else {
                                    vec![Block::Paragraph(vec![Inline::plain(c)])]
                                },
                                is_header: false,
                                colspan: 1,
                                rowspan: 1,
                            })
                            .collect(),
                    })
                    .collect();
                blocks.push(Block::Table(TableBlock {
                    headers: header_row.into_iter().collect(),
                    rows: body_rows,
                    alignments: Vec::new(),
                }));
            }
        }
    };

    for page_chunk in raw.split(['\x0C', '\x04']) {
        if !blocks.is_empty() || list_buf.is_some() || !table_buf.is_empty() {
            // Only emit page break between non-empty segments.
            if !page_chunk.trim().is_empty() && !blocks.is_empty() {
                flush_list(&mut list_buf, &mut blocks);
                flush_table(&mut table_buf, &mut blocks);
                blocks.push(Block::PageBreak);
            }
        }

        let normalized = page_chunk
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\u{2029}', "\n");

        for line in normalized.split('\n') {
            let cleaned: String = line
                .chars()
                .filter(|&ch| {
                    !matches!(
                        ch,
                        '\u{FFFC}' | '\x00'..='\x08' | '\x0E'..='\x1F'
                    )
                })
                .collect();
            let trimmed = cleaned.trim();
            if trimmed.is_empty() {
                flush_list(&mut list_buf, &mut blocks);
                flush_table(&mut table_buf, &mut blocks);
                continue;
            }

            if trimmed.contains('\t') {
                flush_list(&mut list_buf, &mut blocks);
                let cols: Vec<String> = trimmed
                    .split('\t')
                    .map(|c| c.trim().to_string())
                    .collect();
                table_buf.push(cols);
                continue;
            }
            flush_table(&mut table_buf, &mut blocks);

            if let Some(rest) = strip_bullet_prefix(trimmed) {
                let inlines = line_break_inlines(rest);
                match &mut list_buf {
                    Some((ListKind::Unordered, items)) => {
                        items.push(ListItem::from_inlines(inlines));
                    }
                    _ => {
                        flush_list(&mut list_buf, &mut blocks);
                        list_buf = Some((
                            ListKind::Unordered,
                            vec![ListItem::from_inlines(inlines)],
                        ));
                    }
                }
                continue;
            }

            if let Some((num, rest)) = strip_ordered_prefix(trimmed) {
                let inlines = line_break_inlines(rest);
                match &mut list_buf {
                    Some((ListKind::Ordered { .. }, items)) => {
                        items.push(ListItem::from_inlines(inlines));
                    }
                    _ => {
                        flush_list(&mut list_buf, &mut blocks);
                        list_buf = Some((
                            ListKind::Ordered { start: num },
                            vec![ListItem::from_inlines(inlines)],
                        ));
                    }
                }
                continue;
            }

            flush_list(&mut list_buf, &mut blocks);
            blocks.push(Block::Paragraph(line_break_inlines(trimmed)));
        }
    }

    flush_list(&mut list_buf, &mut blocks);
    flush_table(&mut table_buf, &mut blocks);
    blocks
}

fn line_break_inlines(text: &str) -> Vec<Inline> {
    let mut inlines = Vec::new();
    for (idx, part) in text.split('\u{2028}').enumerate() {
        if idx > 0 {
            inlines.push(Inline::LineBreak);
        }
        if !part.is_empty() {
            inlines.push(Inline::plain(part));
        }
    }
    normalize_inlines(inlines)
}

fn strip_bullet_prefix(line: &str) -> Option<&str> {
    for prefix in ["• ", "◦ ", "▪ ", "- ", "* "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            return Some(rest.trim());
        }
    }
    None
}

fn strip_ordered_prefix(line: &str) -> Option<(u32, &str)> {
    let dot_idx = line.find(". ")?;
    if dot_idx == 0 || dot_idx > 4 {
        return None;
    }
    let num_str = &line[..dot_idx];
    if !num_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let num = num_str.parse::<u32>().ok()?;
    let rest = line[dot_idx + 2..].trim();
    if rest.is_empty() {
        return None;
    }
    Some((num, rest))
}

// =============================================================================
// Legacy iWork '09 XML (`index.xml` / `index.apxl`) Fallback Reader
// =============================================================================

fn parse_legacy_index_xml<R: Read + Seek>(
    xml: &str,
    archive: &mut ZipArchive<R>,
    meta: &mut DocumentMeta,
    cancel: &CancellationToken,
) -> ToolkitResult<Vec<Block>> {
    let mut reader = Reader::from_str(xml);
    let mut blocks: Vec<Block> = Vec::new();
    let mut list_buf: Option<(ListKind, Vec<ListItem>)> = None;
    let mut in_text_body = 0usize;
    let mut in_metadata = false;
    let mut current_meta_key: Option<&'static str> = None;
    let mut meta_buf = String::new();
    let mut img_counter = 0usize;
    let mut events = 0usize;

    let flush_list = |list_buf: &mut Option<(ListKind, Vec<ListItem>)>, blocks: &mut Vec<Block>| {
        if let Some((kind, items)) = list_buf.take() {
            if !items.is_empty() {
                blocks.push(Block::List { kind, items });
            }
        }
    };

    loop {
        events += 1;
        if events % 256 == 0 {
            cancel.check()?;
        }
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let local = e.local_name().as_ref().to_string();
                match local.as_str() {
                    "metadata" => in_metadata = true,
                    "title" if in_metadata => {
                        current_meta_key = Some("title");
                        meta_buf.clear();
                    }
                    "authors" | "author" if in_metadata => {
                        current_meta_key = Some("author");
                        meta_buf.clear();
                    }
                    "text-body" => in_text_body += 1,
                    "p" if in_text_body > 0 => {
                        let style = attr_by_local(&e, "style").unwrap_or_default();
                        let (inlines, has_pgbr) =
                            parse_legacy_paragraph(&mut reader, cancel)?;
                        if inlines_have_visible_content(&inlines) {
                            let lower = style.to_ascii_lowercase();
                            if lower.contains("title") || lower.contains("heading1") || lower.contains("heading-1") {
                                flush_list(&mut list_buf, &mut blocks);
                                blocks.push(Block::Heading { level: 1, inlines });
                            } else if lower.contains("subtitle") || lower.contains("heading2") || lower.contains("heading-2") {
                                flush_list(&mut list_buf, &mut blocks);
                                blocks.push(Block::Heading { level: 2, inlines });
                            } else if lower.contains("heading") {
                                flush_list(&mut list_buf, &mut blocks);
                                blocks.push(Block::Heading { level: 3, inlines });
                            } else if lower.contains("bullet") || lower.contains("list") {
                                match &mut list_buf {
                                    Some((ListKind::Unordered, items)) => {
                                        items.push(ListItem::from_inlines(inlines));
                                    }
                                    _ => {
                                        flush_list(&mut list_buf, &mut blocks);
                                        list_buf = Some((
                                            ListKind::Unordered,
                                            vec![ListItem::from_inlines(inlines)],
                                        ));
                                    }
                                }
                            } else if lower.contains("number") {
                                match &mut list_buf {
                                    Some((ListKind::Ordered { .. }, items)) => {
                                        items.push(ListItem::from_inlines(inlines));
                                    }
                                    _ => {
                                        flush_list(&mut list_buf, &mut blocks);
                                        list_buf = Some((
                                            ListKind::Ordered { start: 1 },
                                            vec![ListItem::from_inlines(inlines)],
                                        ));
                                    }
                                }
                            } else {
                                flush_list(&mut list_buf, &mut blocks);
                                blocks.push(Block::Paragraph(inlines));
                            }
                        }
                        if has_pgbr {
                            flush_list(&mut list_buf, &mut blocks);
                            blocks.push(Block::PageBreak);
                        }
                    }
                    "grid" => {
                        flush_list(&mut list_buf, &mut blocks);
                        let table = parse_legacy_grid(&mut reader, cancel)?;
                        if !table.rows.is_empty() || !table.headers.is_empty() {
                            blocks.push(Block::Table(table));
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                "data" => {
                    if let Some(path) = attr_by_local(&e, "path") {
                        if let Some(zip_path) = resolve_zip_relative_path("", &path) {
                            let lower = zip_path.to_ascii_lowercase();
                            let ext = lower.rsplit('.').next().unwrap_or("");
                            if matches!(
                                ext,
                                "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff"
                            ) && !lower.contains("preview")
                            {
                                if let Some(data) = read_zip_entry_bytes(
                                    archive,
                                    &zip_path,
                                    MAX_MEDIA_ENTRY_BYTES,
                                    cancel,
                                    DocFormat::Pages,
                                )? {
                                    img_counter += 1;
                                    blocks.push(Block::Image(EmbeddedImage {
                                        id: format!("pages_legacy_img_{img_counter}"),
                                        mime_type: infer_mime_from_path(&zip_path),
                                        filename: zip_path
                                            .rsplit('/')
                                            .next()
                                            .map(|s| s.to_string()),
                                        data,
                                        alt: String::new(),
                                        width_pt: None,
                                        height_pt: None,
                                    }));
                                }
                            }
                        }
                    }
                }
                "pgbr" if in_text_body > 0 => {
                    flush_list(&mut list_buf, &mut blocks);
                    blocks.push(Block::PageBreak);
                }
                _ => {}
            },
            Ok(Event::Text(t)) if current_meta_key.is_some() => {
                meta_buf.push_str(&t.xml10_content());
            }
            Ok(Event::GeneralRef(r)) if current_meta_key.is_some() => {
                meta_buf.push_str(&decode_general_ref(&r));
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "metadata" => in_metadata = false,
                "title" | "authors" | "author" if current_meta_key.is_some() => {
                    if let Some(key) = current_meta_key.take() {
                        let val = meta_buf.trim().to_string();
                        if !val.is_empty() {
                            if key == "title" {
                                meta.title = Some(val);
                            } else if key == "author" {
                                meta.author = Some(val);
                            }
                        }
                    }
                }
                "text-body" => in_text_body = in_text_body.saturating_sub(1),
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }

    flush_list(&mut list_buf, &mut blocks);
    Ok(blocks)
}

fn parse_legacy_paragraph(
    reader: &mut Reader<&[u8]>,
    cancel: &CancellationToken,
) -> ToolkitResult<(Vec<Inline>, bool)> {
    let mut inlines = Vec::new();
    let mut link_stack: Vec<(String, Vec<Inline>)> = Vec::new();
    let mut has_pgbr = false;

    loop {
        cancel.check()?;
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                if e.local_name().as_ref() == "link" {
                    let href = attr_by_local(&e, "href").unwrap_or_default();
                    link_stack.push((href, Vec::new()));
                }
            }
            Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                "tab" => push_legacy_inline(Inline::plain("\t"), &mut inlines, &mut link_stack),
                "br" | "lnbr" => {
                    push_legacy_inline(Inline::LineBreak, &mut inlines, &mut link_stack)
                }
                "pgbr" => has_pgbr = true,
                _ => {}
            },
            Ok(Event::Text(t)) => {
                let content = t.xml10_content();
                if !content.is_empty() {
                    push_legacy_inline(
                        Inline::plain(content.into_owned()),
                        &mut inlines,
                        &mut link_stack,
                    );
                }
            }
            Ok(Event::GeneralRef(r)) => {
                push_legacy_inline(
                    Inline::plain(decode_general_ref(&r)),
                    &mut inlines,
                    &mut link_stack,
                );
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "link" => {
                    if let Some((url, text)) = link_stack.pop() {
                        if url.is_empty() {
                            for item in text {
                                push_legacy_inline(item, &mut inlines, &mut link_stack);
                            }
                        } else {
                            push_legacy_inline(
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
                }
                "p" => break,
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(_) => break,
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

    Ok((normalize_inlines(inlines), has_pgbr))
}

fn push_legacy_inline(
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

fn parse_legacy_grid(
    reader: &mut Reader<&[u8]>,
    cancel: &CancellationToken,
) -> ToolkitResult<TableBlock> {
    let mut rows: Vec<TableRow> = Vec::new();
    let mut cur_cells: Vec<TableCell> = Vec::new();
    let mut in_row = false;
    let mut in_cell = false;
    let mut cell_text = String::new();

    loop {
        cancel.check()?;
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "row" | "tr" => {
                    in_row = true;
                    cur_cells.clear();
                }
                "cell" | "g" if in_row => {
                    in_cell = true;
                    cell_text.clear();
                }
                _ => {}
            },
            Ok(Event::Text(t)) if in_cell => {
                cell_text.push_str(&t.xml10_content());
            }
            Ok(Event::GeneralRef(r)) if in_cell => {
                cell_text.push_str(&decode_general_ref(&r));
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "cell" | "g" if in_cell => {
                    in_cell = false;
                    let trimmed = cell_text.trim().to_string();
                    cur_cells.push(TableCell {
                        blocks: if trimmed.is_empty() {
                            Vec::new()
                        } else {
                            vec![Block::Paragraph(vec![Inline::plain(trimmed)])]
                        },
                        is_header: false,
                        colspan: 1,
                        rowspan: 1,
                    });
                }
                "row" | "tr" if in_row => {
                    in_row = false;
                    if !cur_cells.is_empty() {
                        rows.push(TableRow {
                            cells: std::mem::take(&mut cur_cells),
                        });
                    }
                }
                "grid" => break,
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }

    Ok(TableBlock {
        headers: Vec::new(),
        rows,
        alignments: Vec::new(),
    })
}
