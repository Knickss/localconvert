use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;

use crate::engines::{CancellationToken, ReadSeek};
use crate::error::ToolkitResult;
use crate::ir::{Block, EmbeddedImage, Inline, TableCell};

const READ_CHUNK_BYTES: usize = 64 * 1024;

pub(crate) fn read_all_bytes(
    input: &mut dyn ReadSeek,
    cancel: &CancellationToken,
) -> ToolkitResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; READ_CHUNK_BYTES];
    loop {
        cancel.check()?;
        match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(out)
}

pub(crate) fn decode_text_bytes(bytes: &[u8]) -> String {
    if let Some((encoding, bom_len)) = encoding_rs::Encoding::for_bom(bytes) {
        let (decoded, _, _) = encoding.decode(&bytes[bom_len..]);
        return decoded.into_owned();
    }

    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return utf8.to_string();
    }

    let (decoded, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(bytes);
    decoded.into_owned()
}

pub(crate) fn normalize_line_endings(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

pub(crate) fn normalize_inlines(inlines: Vec<Inline>) -> Vec<Inline> {
    let mut out: Vec<Inline> = Vec::with_capacity(inlines.len());
    for inline in inlines {
        match inline {
            Inline::Text { text, style } => {
                if text.is_empty() {
                    continue;
                }
                if let Some(Inline::Text {
                    text: prev_text,
                    style: prev_style,
                }) = out.last_mut()
                {
                    if *prev_style == style {
                        prev_text.push_str(&text);
                        continue;
                    }
                }
                out.push(Inline::Text { text, style });
            }
            Inline::Link { text, url, title } => {
                out.push(Inline::Link {
                    text: normalize_inlines(text),
                    url,
                    title,
                });
            }
            other => out.push(other),
        }
    }
    out
}

pub(crate) fn trim_inlines(mut inlines: Vec<Inline>) -> Vec<Inline> {
    while let Some(first) = inlines.first_mut() {
        match first {
            Inline::Text { text, .. } => {
                let trimmed = text.trim_start_matches([' ', '\t', '\n', '\r']);
                if trimmed.is_empty() {
                    inlines.remove(0);
                } else {
                    if trimmed.len() != text.len() {
                        *text = trimmed.to_string();
                    }
                    break;
                }
            }
            _ => break,
        }
    }
    while let Some(last) = inlines.last_mut() {
        match last {
            Inline::Text { text, .. } => {
                let trimmed = text.trim_end_matches([' ', '\t', '\n', '\r']);
                if trimmed.is_empty() {
                    inlines.pop();
                } else {
                    if trimmed.len() != text.len() {
                        *text = trimmed.to_string();
                    }
                    break;
                }
            }
            _ => break,
        }
    }
    inlines
}

pub(crate) fn promote_standalone_image_paragraph(inlines: Vec<Inline>) -> Block {
    let mut normalized = normalize_inlines(inlines);
    if normalized.len() == 1 && matches!(normalized.first(), Some(Inline::Image(_))) {
        if let Some(Inline::Image(img)) = normalized.pop() {
            return Block::Image(img);
        }
    }
    Block::Paragraph(normalized)
}

pub(crate) fn decode_data_uri(uri: &str, id: String, alt: String) -> Option<EmbeddedImage> {
    let rest = uri.strip_prefix("data:")?;
    let (header, payload) = rest.split_once(',')?;
    let header_lower = header.to_ascii_lowercase();
    let base64_marker = ";base64";
    if !header_lower.ends_with(base64_marker) {
        return None;
    }

    let mime_raw = header[..header.len() - base64_marker.len()].trim();
    let mime_type = if mime_raw.is_empty() {
        "application/octet-stream".to_string()
    } else {
        mime_raw
            .split(';')
            .next()
            .unwrap_or("application/octet-stream")
            .trim()
            .to_ascii_lowercase()
    };

    let cleaned: Vec<u8> = payload
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let data = BASE64_STANDARD.decode(cleaned).ok()?;
    let ext = extension_for_mime(&mime_type);
    let filename = Some(format!("{id}.{ext}"));

    Some(EmbeddedImage {
        id,
        mime_type,
        filename,
        data,
        alt,
        width_pt: None,
        height_pt: None,
    })
}

pub(crate) fn encode_data_uri(image: &EmbeddedImage) -> String {
    let encoded = BASE64_STANDARD.encode(&image.data);
    let mime = if image.mime_type.trim().is_empty() {
        "application/octet-stream"
    } else {
        image.mime_type.trim()
    };
    format!("data:{mime};base64,{encoded}")
}

pub(crate) fn infer_mime_from_path(path: &str) -> String {
    let without_query = path
        .split(['?', '#'])
        .next()
        .unwrap_or(path)
        .trim();
    let ext = without_query
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" | "svgz" => "image/svg+xml",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "ico" => "image/x-icon",
        _ => "application/octet-stream",
    }
    .to_string()
}

pub(crate) fn extension_for_mime(mime: &str) -> &'static str {
    match mime.to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        _ => "bin",
    }
}

pub(crate) fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_ws = false;
    for ch in text.chars() {
        if ch.is_ascii_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

pub(crate) fn cell_inlines(cell: &TableCell) -> Vec<Inline> {
    let mut out = Vec::new();
    for (idx, block) in cell.blocks.iter().enumerate() {
        if idx > 0 && !out.is_empty() {
            out.push(Inline::LineBreak);
        }
        append_block_inlines(block, &mut out);
    }
    normalize_inlines(out)
}

fn append_block_inlines(block: &Block, out: &mut Vec<Inline>) {
    match block {
        Block::Heading { inlines, .. } | Block::Paragraph(inlines) => {
            out.extend(inlines.iter().cloned());
        }
        Block::BlockQuote(blocks) => {
            for (idx, inner) in blocks.iter().enumerate() {
                if idx > 0 {
                    out.push(Inline::LineBreak);
                }
                append_block_inlines(inner, out);
            }
        }
        Block::List { items, .. } => {
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(Inline::LineBreak);
                }
                for (bidx, inner) in item.blocks.iter().enumerate() {
                    if bidx > 0 {
                        out.push(Inline::LineBreak);
                    }
                    append_block_inlines(inner, out);
                }
            }
        }
        Block::Table(table) => {
            for (idx, row) in table.headers.iter().chain(table.rows.iter()).enumerate() {
                if idx > 0 {
                    out.push(Inline::LineBreak);
                }
                for (cidx, cell) in row.cells.iter().enumerate() {
                    if cidx > 0 {
                        out.push(Inline::plain(" | "));
                    }
                    out.extend(cell_inlines(cell));
                }
            }
        }
        Block::CodeBlock { code, .. } => out.push(Inline::Code(code.clone())),
        Block::MathBlock { latex } => out.push(Inline::MathInline(latex.clone())),
        Block::Image(img) => out.push(Inline::Image(img.clone())),
        Block::HorizontalRule => out.push(Inline::plain("---")),
        Block::PageBreak => {}
    }
}

pub(crate) fn image_source(img: &EmbeddedImage) -> Option<String> {
    if !img.data.is_empty() {
        Some(encode_data_uri(img))
    } else {
        img.filename.clone().filter(|s| !s.is_empty())
    }
}

pub(crate) fn inlines_have_visible_content(inlines: &[Inline]) -> bool {
    inlines.iter().any(|inline| match inline {
        Inline::Text { text, .. } => !text.trim().is_empty(),
        Inline::Code(text) | Inline::MathInline(text) => !text.is_empty(),
        Inline::Link { text, url, .. } => !url.is_empty() || inlines_have_visible_content(text),
        Inline::Image(_) => true,
        Inline::LineBreak => false,
    })
}
