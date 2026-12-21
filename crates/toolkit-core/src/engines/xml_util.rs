use std::borrow::Cow;
use std::io::{Read, Seek};

use quick_xml::escape::escape;
use quick_xml::events::{BytesRef, BytesStart};
use quick_xml::XmlVersion;
use zip::ZipArchive;

use crate::engines::text_util::decode_text_bytes;
use crate::engines::CancellationToken;
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::DocFormat;
use crate::ir::EmbeddedImage;

pub(crate) const MAX_XML_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_MEDIA_ENTRY_BYTES: u64 = 128 * 1024 * 1024;
const ZIP_READ_CHUNK_BYTES: usize = 64 * 1024;
const MAX_IMAGE_WIDTH_PT: f32 = 450.0;
const DEFAULT_IMAGE_WIDTH_PT: f32 = 360.0;
const DEFAULT_IMAGE_HEIGHT_PT: f32 = 240.0;

pub(crate) fn decode_general_ref(reference: &BytesRef<'_>) -> String {
    if let Ok(Some(ch)) = reference.resolve_char_ref() {
        return ch.to_string();
    }
    match &**reference {
        "amp" => "&".to_string(),
        "lt" => "<".to_string(),
        "gt" => ">".to_string(),
        "quot" => "\"".to_string(),
        "apos" => "'".to_string(),
        "nbsp" => "\u{00A0}".to_string(),
        other => format!("&{other};"),
    }
}

pub(crate) fn attr_by_qname_or_local(
    element: &BytesStart<'_>,
    qname: &str,
    local: &str,
) -> Option<String> {
    let mut local_fallback: Option<String> = None;
    for attr in element.attributes().with_checks(false) {
        let Ok(attr) = attr else {
            continue;
        };
        let key = attr.key.as_ref();
        if key == qname {
            return Some(
                attr.normalized_value(XmlVersion::Implicit1_0)
                    .map(Cow::into_owned)
                    .unwrap_or_else(|_| attr.value.into_owned()),
            );
        }
        if local_fallback.is_none() && attr.key.local_name().as_ref() == local {
            local_fallback = Some(
                attr.normalized_value(XmlVersion::Implicit1_0)
                    .map(Cow::into_owned)
                    .unwrap_or_else(|_| attr.value.into_owned()),
            );
        }
    }
    local_fallback
}

pub(crate) fn attr_by_local(element: &BytesStart<'_>, local: &str) -> Option<String> {
    for attr in element.attributes().with_checks(false) {
        let Ok(attr) = attr else {
            continue;
        };
        if attr.key.local_name().as_ref() == local {
            return Some(
                attr.normalized_value(XmlVersion::Implicit1_0)
                    .map(Cow::into_owned)
                    .unwrap_or_else(|_| attr.value.into_owned()),
            );
        }
    }
    None
}

pub(crate) fn sanitize_xml_chars(input: &str) -> Cow<'_, str> {
    let has_illegal = input.chars().any(is_illegal_xml10_char);
    if !has_illegal {
        return Cow::Borrowed(input);
    }
    Cow::Owned(
        input
            .chars()
            .filter(|&ch| !is_illegal_xml10_char(ch))
            .collect(),
    )
}

fn is_illegal_xml10_char(ch: char) -> bool {
    let code = ch as u32;
    matches!(
        code,
        0x0000..=0x0008 | 0x000B | 0x000C | 0x000E..=0x001F | 0xFFFE | 0xFFFF
    )
}

pub(crate) fn escape_xml_text(input: &str) -> String {
    let sanitized = sanitize_xml_chars(input);
    escape(sanitized.as_ref()).into_owned()
}

pub(crate) fn escape_xml_attr(input: &str) -> String {
    let sanitized = sanitize_xml_chars(input);
    escape(sanitized.as_ref()).into_owned()
}

pub(crate) fn normalize_zip_path(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    let trimmed = replaced.trim_start_matches('/');
    let mut parts: Vec<&str> = Vec::new();
    for segment in trimmed.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

pub(crate) fn find_zip_entry_index<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    target: &str,
) -> Option<usize> {
    let normalized = normalize_zip_path(target);
    let target_lower = normalized.to_ascii_lowercase();
    let mut ci_match: Option<usize> = None;
    for idx in 0..archive.len() {
        let Ok(entry) = archive.by_index(idx) else {
            continue;
        };
        let entry_norm = normalize_zip_path(entry.name());
        if entry_norm == normalized {
            return Some(idx);
        }
        if ci_match.is_none() && entry_norm.to_ascii_lowercase() == target_lower {
            ci_match = Some(idx);
        }
    }
    ci_match
}

pub(crate) fn read_zip_entry_bytes<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
    max_bytes: u64,
    cancel: &CancellationToken,
    format: DocFormat,
) -> ToolkitResult<Option<Vec<u8>>> {
    cancel.check()?;
    let Some(idx) = find_zip_entry_index(archive, name) else {
        return Ok(None);
    };
    let mut entry = archive
        .by_index(idx)
        .map_err(|err| ToolkitError::MalformedDocument {
            format,
            reason: format!("Failed to open archive entry '{name}': {err}"),
        })?;
    if entry.size() > max_bytes {
        return Err(ToolkitError::MalformedDocument {
            format,
            reason: format!(
                "Archive entry '{name}' exceeds size limit ({} > {max_bytes} bytes)",
                entry.size()
            ),
        });
    }

    let mut out = Vec::new();
    let mut buf = [0u8; ZIP_READ_CHUNK_BYTES];
    loop {
        cancel.check()?;
        match entry.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if (out.len() as u64).saturating_add(n as u64) > max_bytes {
                    return Err(ToolkitError::MalformedDocument {
                        format,
                        reason: format!(
                            "Archive entry '{name}' expanded beyond size limit ({max_bytes} bytes)"
                        ),
                    });
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(ToolkitError::MalformedDocument {
                    format,
                    reason: format!("Failed reading archive entry '{name}': {err}"),
                });
            }
        }
    }
    Ok(Some(out))
}

pub(crate) fn read_zip_entry_string<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
    max_bytes: u64,
    cancel: &CancellationToken,
    format: DocFormat,
) -> ToolkitResult<Option<String>> {
    Ok(read_zip_entry_bytes(archive, name, max_bytes, cancel, format)?
        .map(|bytes| decode_text_bytes(&bytes)))
}

pub(crate) fn is_external_uri(target: &str) -> bool {
    let lower = target.trim().to_ascii_lowercase();
    lower.starts_with("http:")
        || lower.starts_with("https:")
        || lower.starts_with("file:")
        || lower.starts_with("mailto:")
        || lower.starts_with("ftp:")
        || lower.starts_with("data:")
        || lower.starts_with("javascript:")
}

pub(crate) fn resolve_zip_relative_path(base_dir: &str, rel_target: &str) -> Option<String> {
    let trimmed = rel_target.trim();
    if trimmed.is_empty() || is_external_uri(trimmed) {
        return None;
    }
    let without_fragment = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let decoded = percent_decode(without_fragment);
    let replaced = decoded.replace('\\', "/");

    let mut stack: Vec<String> = Vec::new();
    if !replaced.starts_with('/') {
        for segment in base_dir.replace('\\', "/").split('/') {
            if !segment.is_empty() && segment != "." {
                if segment == ".." {
                    stack.pop();
                } else {
                    stack.push(segment.to_string());
                }
            }
        }
    }

    for segment in replaced.trim_start_matches('/').split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                stack.pop()?;
            }
            other => stack.push(other.to_string()),
        }
    }

    if stack.is_empty() {
        None
    } else {
        Some(stack.join("/"))
    }
}

fn percent_decode(input: &str) -> String {
    if !input.contains('%') {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn is_monospace_font(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    lower.contains("mono")
        || lower.contains("consolas")
        || lower.contains("courier")
        || lower.contains("menlo")
        || lower.contains("monaco")
        || lower.contains("fira code")
        || lower.contains("source code")
        || lower.contains("inconsolata")
        || lower.contains("dejavu sans mono")
        || lower.contains("liberation mono")
}

pub(crate) fn probe_image_dimensions_pt(data: &[u8]) -> Option<(f32, f32)> {
    let (px_w, px_h) = probe_png_size(data).or_else(|| probe_jpeg_size(data))?;
    if px_w == 0 || px_h == 0 {
        return None;
    }
    let mut w_pt = (px_w as f32) * (72.0 / 96.0);
    let mut h_pt = (px_h as f32) * (72.0 / 96.0);
    if w_pt > MAX_IMAGE_WIDTH_PT {
        let scale = MAX_IMAGE_WIDTH_PT / w_pt;
        w_pt = MAX_IMAGE_WIDTH_PT;
        h_pt *= scale;
    }
    Some((w_pt.max(1.0), h_pt.max(1.0)))
}

pub(crate) fn image_dimensions_or_default(image: &EmbeddedImage) -> (f32, f32) {
    if let (Some(w), Some(h)) = (image.width_pt, image.height_pt) {
        if w > 0.0 && h > 0.0 {
            return (w, h);
        }
    }
    probe_image_dimensions_pt(&image.data)
        .unwrap_or((DEFAULT_IMAGE_WIDTH_PT, DEFAULT_IMAGE_HEIGHT_PT))
}

fn probe_png_size(data: &[u8]) -> Option<(u32, u32)> {
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if data.len() < 24 || &data[..8] != PNG_SIG || &data[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
    let height = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
    Some((width, height))
}

fn probe_jpeg_size(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 3 < data.len() {
        while i < data.len() && data[i] != 0xFF {
            i += 1;
        }
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        if i >= data.len() {
            break;
        }
        let marker = data[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if marker == 0x00 || (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if i + 2 > data.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([data[i], data[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > data.len() {
            break;
        }
        let is_sof = matches!(
            marker,
            0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF
        );
        if is_sof && seg_len >= 7 {
            let height = u16::from_be_bytes([data[i + 3], data[i + 4]]) as u32;
            let width = u16::from_be_bytes([data[i + 5], data[i + 6]]) as u32;
            return Some((width, height));
        }
        i += seg_len;
    }
    None
}

pub(crate) fn safe_media_extension(mime: &str, filename: Option<&str>) -> &'static str {
    match mime.to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        _ => {
            if let Some(name) = filename {
                let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
                match ext.as_str() {
                    "png" => "png",
                    "jpg" | "jpeg" => "jpg",
                    "gif" => "gif",
                    "webp" => "webp",
                    "svg" => "svg",
                    "bmp" => "bmp",
                    "tif" | "tiff" => "tiff",
                    _ => "png",
                }
            } else {
                "png"
            }
        }
    }
}

pub(crate) fn mime_for_media_extension(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        _ => "application/octet-stream",
    }
}
