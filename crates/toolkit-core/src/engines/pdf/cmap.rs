use std::collections::HashMap;

use lopdf::{Dictionary, Document, Object};

use crate::engines::pdf::reader::MAX_PDF_DECOMPRESSED_BYTES;

#[derive(Debug, Clone)]
pub(crate) struct PdfFont {
    pub is_bold: bool,
    pub is_italic: bool,
    pub is_monospace: bool,
    default_width: f32,
    widths: HashMap<u32, f32>,
    to_unicode: Option<ToUnicodeCMap>,
    encoding_map: HashMap<u8, String>,
    is_two_byte: bool,
}

impl Default for PdfFont {
    fn default() -> Self {
        Self {
            is_bold: false,
            is_italic: false,
            is_monospace: false,
            default_width: 500.0,
            widths: HashMap::new(),
            to_unicode: None,
            encoding_map: win_ansi_encoding_map(),
            is_two_byte: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ToUnicodeCMap {
    /// Allowed byte lengths for character codes (e.g., `[2]` or `[1, 2]`).
    code_lengths: Vec<usize>,
    /// `(code_byte_len, code_value) -> unicode string`
    mappings: HashMap<(usize, u32), String>,
}

impl PdfFont {
    pub(crate) fn from_dict(doc: &Document, dict: &Dictionary) -> Self {
        let subtype = dict
            .get(b"Subtype")
            .ok()
            .and_then(|o| doc.dereference(o).ok().map(|(_, obj)| obj))
            .and_then(|o| o.as_name().ok())
            .unwrap_or(b"");

        let is_type0 = subtype == b"Type0";
        let base_font_raw = dict
            .get(b"BaseFont")
            .ok()
            .and_then(|o| doc.dereference(o).ok().map(|(_, obj)| obj))
            .and_then(|o| o.as_name().ok())
            .map(|n| String::from_utf8_lossy(n).into_owned())
            .unwrap_or_default();
        let base_font = strip_subset_prefix(&base_font_raw);

        let encoding_name = dict
            .get(b"Encoding")
            .ok()
            .and_then(|o| doc.dereference(o).ok().map(|(_, obj)| obj))
            .and_then(|o| o.as_name().ok())
            .unwrap_or(b"");
        let is_identity = encoding_name == b"Identity-H" || encoding_name == b"Identity-V";

        let mut is_bold = name_indicates_bold(base_font);
        let mut is_italic = name_indicates_italic(base_font);
        let mut is_monospace = name_indicates_mono(base_font);

        let descendant_dict = if is_type0 {
            dict.get(b"DescendantFonts")
                .ok()
                .and_then(|o| doc.dereference(o).ok().map(|(_, obj)| obj))
                .and_then(|o| o.as_array().ok())
                .and_then(|arr| arr.first())
                .and_then(|o| doc.dereference(o).ok().map(|(_, obj)| obj))
                .and_then(|o| o.as_dict().ok())
        } else {
            None
        };

        let desc_for_flags = descendant_dict.unwrap_or(dict);
        if let Some(fd) = desc_for_flags
            .get(b"FontDescriptor")
            .ok()
            .and_then(|o| doc.dereference(o).ok().map(|(_, obj)| obj))
            .and_then(|o| o.as_dict().ok())
        {
            if let Ok(flags_obj) = fd.get(b"Flags").and_then(|o| doc.dereference(o).map(|(_, v)| v))
            {
                if let Ok(flags) = flags_obj.as_i64() {
                    if flags & (1 << 0) != 0 {
                        is_monospace = true;
                    }
                    if flags & (1 << 6) != 0 {
                        is_italic = true;
                    }
                    if flags & (1 << 18) != 0 {
                        is_bold = true;
                    }
                }
            }
            if let Ok(weight_obj) = fd
                .get(b"FontWeight")
                .and_then(|o| doc.dereference(o).map(|(_, v)| v))
            {
                if let Ok(weight) = object_as_f32(weight_obj) {
                    if weight >= 600.0 {
                        is_bold = true;
                    }
                }
            }
            if let Ok(angle_obj) = fd
                .get(b"ItalicAngle")
                .and_then(|o| doc.dereference(o).map(|(_, v)| v))
            {
                if let Ok(angle) = object_as_f32(angle_obj) {
                    if angle.abs() >= 3.0 {
                        is_italic = true;
                    }
                }
            }
            if let Some(fd_name) = fd
                .get(b"FontName")
                .ok()
                .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))
                .and_then(|o| o.as_name().ok())
                .map(|n| String::from_utf8_lossy(n).into_owned())
            {
                let stripped = strip_subset_prefix(&fd_name);
                is_bold |= name_indicates_bold(stripped);
                is_italic |= name_indicates_italic(stripped);
                is_monospace |= name_indicates_mono(stripped);
            }
        }

        let mut default_width = if is_monospace { 600.0 } else { 500.0 };
        let mut widths = HashMap::new();
        if let Some(desc) = descendant_dict {
            if let Ok(dw_obj) = desc.get(b"DW").and_then(|o| doc.dereference(o).map(|(_, v)| v)) {
                if let Ok(dw) = object_as_f32(dw_obj) {
                    if dw > 0.0 {
                        default_width = dw;
                    }
                }
            }
            if let Ok(w_obj) = desc.get(b"W").and_then(|o| doc.dereference(o).map(|(_, v)| v)) {
                if let Ok(arr) = w_obj.as_array() {
                    parse_cid_widths(doc, arr, &mut widths);
                }
            }
        } else {
            let first_char = dict
                .get(b"FirstChar")
                .ok()
                .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))
                .and_then(|o| o.as_i64().ok())
                .unwrap_or(0);
            if let Ok(w_obj) = dict
                .get(b"Widths")
                .and_then(|o| doc.dereference(o).map(|(_, v)| v))
            {
                if let Ok(arr) = w_obj.as_array() {
                    for (idx, item) in arr.iter().enumerate() {
                        if let Ok((_, resolved)) = doc.dereference(item) {
                            if let Ok(w) = object_as_f32(resolved) {
                                if let Ok(code) = u32::try_from(first_char + idx as i64) {
                                    widths.insert(code, w);
                                }
                            }
                        }
                    }
                }
            }
        }

        let to_unicode = dict
            .get(b"ToUnicode")
            .ok()
            .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))
            .and_then(|o| o.as_stream().ok())
            .and_then(|stream| stream.decompressed_content_with_limit(MAX_PDF_DECOMPRESSED_BYTES).ok())
            .map(|bytes| parse_to_unicode_cmap(&bytes));

        let encoding_map = parse_font_encoding(doc, dict);
        let is_two_byte = is_type0
            || is_identity
            || to_unicode
                .as_ref()
                .is_some_and(|cmap| cmap.code_lengths.contains(&2) && !cmap.code_lengths.contains(&1));

        Self {
            is_bold,
            is_italic,
            is_monospace,
            default_width,
            widths,
            to_unicode,
            encoding_map,
            is_two_byte,
        }
    }

    pub(crate) fn decode_string(&self, raw: &[u8]) -> Vec<(String, f32)> {
        let mut out = Vec::new();
        let mut i = 0usize;

        while i < raw.len() {
            if let Some(cmap) = &self.to_unicode {
                let mut matched = None;
                for &len in &cmap.code_lengths {
                    if i + len <= raw.len() {
                        let code = read_be_code(&raw[i..i + len]);
                        if let Some(mapped) = cmap.mappings.get(&(len, code)) {
                            matched = Some((len, code, mapped.as_str()));
                            break;
                        }
                    }
                }
                if let Some((len, code, mapped)) = matched {
                    let width = self.widths.get(&code).copied().unwrap_or(self.default_width);
                    out.push((mapped.to_string(), width));
                    i += len;
                    continue;
                }
            }

            if self.is_two_byte && i + 2 <= raw.len() {
                let code = read_be_code(&raw[i..i + 2]);
                let width = self.widths.get(&code).copied().unwrap_or(self.default_width);
                let text = if let Some(ch) = char::from_u32(code).filter(|c| !is_drop_control(*c)) {
                    ch.to_string()
                } else {
                    String::new()
                };
                out.push((text, width));
                i += 2;
                continue;
            }

            let byte = raw[i];
            let width = self
                .widths
                .get(&(byte as u32))
                .copied()
                .unwrap_or(self.default_width);
            let text = self
                .encoding_map
                .get(&byte)
                .cloned()
                .or_else(|| {
                    if (0x20..=0x7E).contains(&byte) || byte == b'\t' {
                        Some((byte as char).to_string())
                    } else if byte >= 0xA0 {
                        Some((byte as char).to_string())
                    } else {
                        None
                    }
                })
                .unwrap_or_default();
            out.push((text, width));
            i += 1;
        }

        out
    }

    pub(crate) fn width_of_string(&self, raw: &[u8]) -> f32 {
        let mut total = 0.0f32;
        let mut i = 0usize;
        let step = if self.is_two_byte { 2 } else { 1 };
        while i + step <= raw.len() {
            let code = read_be_code(&raw[i..i + step]);
            total += self.widths.get(&code).copied().unwrap_or(self.default_width);
            i += step;
        }
        if i < raw.len() {
            total += self.default_width;
        }
        total
    }
}

fn is_drop_control(ch: char) -> bool {
    let code = ch as u32;
    (code < 0x20 && ch != '\t') || code == 0x7F || code == 0xFEFF
}

fn read_be_code(bytes: &[u8]) -> u32 {
    let mut val = 0u32;
    for &b in bytes {
        val = (val << 8) | (b as u32);
    }
    val
}

fn object_as_f32(obj: &Object) -> Result<f32, lopdf::Error> {
    match obj {
        Object::Real(v) => Ok(*v as f32),
        Object::Integer(v) => Ok(*v as f32),
        other => other.as_float(),
    }
}

fn strip_subset_prefix(name: &str) -> &str {
    let bytes = name.as_bytes();
    if bytes.len() > 7 && bytes[6] == b'+' && bytes[..6].iter().all(|b| b.is_ascii_uppercase()) {
        &name[7..]
    } else {
        name
    }
}

fn name_indicates_bold(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("bold")
        || lower.contains("semibold")
        || lower.contains("demibold")
        || lower.contains("extrabold")
        || lower.contains("heavy")
        || lower.contains("black")
        || lower.ends_with("-bd")
        || lower.ends_with("-b")
}

fn name_indicates_italic(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("italic")
        || lower.contains("oblique")
        || lower.contains("slanted")
        || lower.ends_with("-it")
        || lower.ends_with("-i")
}

fn name_indicates_mono(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("mono")
        || lower.contains("courier")
        || lower.contains("consolas")
        || lower.contains("menlo")
        || lower.contains("inconsolata")
        || lower.contains("fira code")
        || lower.contains("firacode")
        || lower.contains("source code")
        || lower.contains("cmtt")
        || lower.contains("fixed")
}

fn parse_cid_widths(doc: &Document, arr: &[Object], widths: &mut HashMap<u32, f32>) {
    let mut i = 0usize;
    while i < arr.len() {
        let Ok((_, first_obj)) = doc.dereference(&arr[i]) else {
            break;
        };
        let Ok(first_cid_i64) = first_obj.as_i64() else {
            i += 1;
            continue;
        };
        let Ok(first_cid) = u32::try_from(first_cid_i64) else {
            i += 1;
            continue;
        };
        let Some(next) = arr.get(i + 1) else {
            break;
        };
        let Ok((_, next_obj)) = doc.dereference(next) else {
            i += 1;
            continue;
        };

        if let Ok(list) = next_obj.as_array() {
            for (offset, w_item) in list.iter().enumerate() {
                if let Ok((_, w_obj)) = doc.dereference(w_item) {
                    if let Ok(w) = object_as_f32(w_obj) {
                        widths.insert(first_cid.saturating_add(offset as u32), w);
                    }
                }
            }
            i += 2;
        } else if let Ok(last_cid_i64) = next_obj.as_i64() {
            if let Some(w_entry) = arr.get(i + 2) {
                if let (Ok(last_cid), Ok((_, w_obj))) =
                    (u32::try_from(last_cid_i64), doc.dereference(w_entry))
                {
                    if let Ok(w) = object_as_f32(w_obj) {
                        if last_cid >= first_cid && last_cid - first_cid <= 65_535 {
                            for cid in first_cid..=last_cid {
                                widths.insert(cid, w);
                            }
                        }
                    }
                }
                i += 3;
            } else {
                break;
            }
        } else {
            i += 1;
        }
    }
}

fn parse_to_unicode_cmap(bytes: &[u8]) -> ToUnicodeCMap {
    let text = String::from_utf8_lossy(bytes);
    let tokens = tokenize_cmap(&text);
    let mut cmap = ToUnicodeCMap::default();
    let mut code_len_set = Vec::new();

    let mut i = 0usize;
    while i < tokens.len() {
        match tokens[i].as_str() {
            "begincodespacerange" => {
                i += 1;
                while i + 1 < tokens.len() && tokens[i] != "endcodespacerange" {
                    if let (Some(start), Some(_end)) =
                        (parse_hex_token(&tokens[i]), parse_hex_token(&tokens[i + 1]))
                    {
                        let len = start.len();
                        if matches!(len, 1 | 2 | 3 | 4) && !code_len_set.contains(&len) {
                            code_len_set.push(len);
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            "beginbfchar" => {
                i += 1;
                while i + 1 < tokens.len() && tokens[i] != "endbfchar" {
                    if let (Some(src), Some(dst)) =
                        (parse_hex_token(&tokens[i]), parse_hex_token(&tokens[i + 1]))
                    {
                        let decoded = decode_utf16be_hex(&dst);
                        if !decoded.is_empty() && matches!(src.len(), 1..=4) {
                            let code = read_be_code(&src);
                            cmap.mappings.insert((src.len(), code), decoded);
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            "beginbfrange" => {
                i += 1;
                while i + 2 < tokens.len() && tokens[i] != "endbfrange" {
                    let Some(start_bytes) = parse_hex_token(&tokens[i]) else {
                        i += 1;
                        continue;
                    };
                    let Some(end_bytes) = parse_hex_token(&tokens[i + 1]) else {
                        i += 1;
                        continue;
                    };
                    let code_len = start_bytes.len();
                    let start = read_be_code(&start_bytes);
                    let end = read_be_code(&end_bytes);
                    let count = end.saturating_sub(start).min(65_535);
                    i += 2;

                    if i < tokens.len() && tokens[i] == "[" {
                        i += 1;
                        let mut offset = 0u32;
                        while i < tokens.len() && tokens[i] != "]" {
                            if let Some(dst) = parse_hex_token(&tokens[i]) {
                                if offset <= count && matches!(code_len, 1..=4) {
                                    let decoded = decode_utf16be_hex(&dst);
                                    if !decoded.is_empty() {
                                        cmap.mappings
                                            .insert((code_len, start.saturating_add(offset)), decoded);
                                    }
                                }
                                offset = offset.saturating_add(1);
                            }
                            i += 1;
                        }
                        if i < tokens.len() && tokens[i] == "]" {
                            i += 1;
                        }
                    } else if i < tokens.len() {
                        if let Some(mut dst) = parse_hex_token(&tokens[i]) {
                            if matches!(code_len, 1..=4) && !dst.is_empty() {
                                for offset in 0..=count {
                                    let decoded = decode_utf16be_hex(&dst);
                                    if !decoded.is_empty() {
                                        cmap.mappings
                                            .insert((code_len, start.saturating_add(offset)), decoded);
                                    }
                                    if !increment_be_bytes(&mut dst) {
                                        break;
                                    }
                                }
                            }
                            i += 1;
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }

    if code_len_set.is_empty() {
        for &(len, _) in cmap.mappings.keys() {
            if !code_len_set.contains(&len) {
                code_len_set.push(len);
            }
        }
    }
    code_len_set.sort_unstable_by(|a, b| b.cmp(a));
    cmap.code_lengths = code_len_set;
    cmap
}

fn tokenize_cmap(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'%' {
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if b == b'<' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'>' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            tokens.push(text[start..i].to_string());
            continue;
        }
        if b == b'[' || b == b']' {
            tokens.push((b as char).to_string());
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'<' | b'>' | b'[' | b']' | b'%')
        {
            i += 1;
        }
        tokens.push(text[start..i].to_string());
    }

    tokens
}

fn parse_hex_token(token: &str) -> Option<Vec<u8>> {
    let inner = token.strip_prefix('<')?.strip_suffix('>')?;
    let hex_chars: Vec<u8> = inner
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if hex_chars.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(hex_chars.len().div_ceil(2));
    let mut i = 0usize;
    while i < hex_chars.len() {
        let hi = hex_digit(hex_chars[i])?;
        let lo = if i + 1 < hex_chars.len() {
            hex_digit(hex_chars[i + 1])?
        } else {
            0
        };
        out.push((hi << 4) | lo);
        i += 2;
    }
    Some(out)
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_utf16be_hex(bytes: &[u8]) -> String {
    if bytes.len() == 1 {
        return char::from_u32(bytes[0] as u32)
            .filter(|c| !is_drop_control(*c))
            .map(|c| c.to_string())
            .unwrap_or_default();
    }
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        units.push(u16::from_be_bytes([pair[0], pair[1]]));
    }
    char::decode_utf16(units)
        .filter_map(|res| res.ok())
        .filter(|ch| !is_drop_control(*ch))
        .collect()
}

fn increment_be_bytes(bytes: &mut [u8]) -> bool {
    for b in bytes.iter_mut().rev() {
        if *b < 0xFF {
            *b += 1;
            return true;
        }
        *b = 0;
    }
    false
}

fn parse_font_encoding(doc: &Document, font_dict: &Dictionary) -> HashMap<u8, String> {
    let Ok(enc_obj) = font_dict
        .get(b"Encoding")
        .and_then(|o| doc.dereference(o).map(|(_, v)| v))
    else {
        return win_ansi_encoding_map();
    };

    if let Ok(name) = enc_obj.as_name() {
        return base_encoding_map(name);
    }

    if let Ok(enc_dict) = enc_obj.as_dict() {
        let base_name = enc_dict
            .get(b"BaseEncoding")
            .ok()
            .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))
            .and_then(|o| o.as_name().ok())
            .unwrap_or(b"WinAnsiEncoding");
        let mut map = base_encoding_map(base_name);

        if let Ok(diffs_obj) = enc_dict
            .get(b"Differences")
            .and_then(|o| doc.dereference(o).map(|(_, v)| v))
        {
            if let Ok(diffs) = diffs_obj.as_array() {
                let mut code: i64 = 0;
                for item in diffs {
                    let Ok((_, resolved)) = doc.dereference(item) else {
                        continue;
                    };
                    if let Ok(next_code) = resolved.as_i64() {
                        code = next_code;
                    } else if let Ok(glyph_name) = resolved.as_name() {
                        if (0..=255).contains(&code) {
                            let name_str = String::from_utf8_lossy(glyph_name);
                            if let Some(unicode) = glyph_name_to_unicode(&name_str) {
                                map.insert(code as u8, unicode);
                            }
                        }
                        code += 1;
                    }
                }
            }
        }
        return map;
    }

    win_ansi_encoding_map()
}

fn base_encoding_map(name: &[u8]) -> HashMap<u8, String> {
    match name {
        b"MacRomanEncoding" => mac_roman_encoding_map(),
        b"StandardEncoding" => standard_encoding_map(),
        _ => win_ansi_encoding_map(),
    }
}

fn win_ansi_encoding_map() -> HashMap<u8, String> {
    let mut map = HashMap::with_capacity(224);
    for byte in 0x20u8..=0xFF {
        let buf = [byte];
        let (decoded, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(&buf);
        if !decoded.is_empty() && decoded != "\u{FFFD}" {
            map.insert(byte, decoded.into_owned());
        }
    }
    map
}

fn mac_roman_encoding_map() -> HashMap<u8, String> {
    let mut map = HashMap::with_capacity(224);
    for byte in 0x20u8..=0xFF {
        let buf = [byte];
        let (decoded, _) = encoding_rs::MACINTOSH.decode_without_bom_handling(&buf);
        if !decoded.is_empty() && decoded != "\u{FFFD}" {
            map.insert(byte, decoded.into_owned());
        }
    }
    map
}

fn standard_encoding_map() -> HashMap<u8, String> {
    let mut map = HashMap::with_capacity(180);
    for byte in 0x20u8..=0x7E {
        map.insert(byte, (byte as char).to_string());
    }
    const EXTRA: &[(u8, &str)] = &[
        (0x60, "\u{2018}"),
        (0x27, "\u{2019}"),
        (0xA1, "\u{00A1}"),
        (0xA2, "\u{00A2}"),
        (0xA3, "\u{00A3}"),
        (0xA4, "\u{2044}"),
        (0xA5, "\u{00A5}"),
        (0xA6, "\u{0192}"),
        (0xA7, "\u{00A7}"),
        (0xA8, "\u{00A4}"),
        (0xA9, "'"),
        (0xAA, "\u{201C}"),
        (0xAB, "\u{00AB}"),
        (0xAE, "fi"),
        (0xAF, "fl"),
        (0xB1, "\u{2013}"),
        (0xB2, "\u{2020}"),
        (0xB3, "\u{2021}"),
        (0xB4, "\u{00B7}"),
        (0xB6, "\u{00B6}"),
        (0xB7, "\u{2022}"),
        (0xB8, "\u{201A}"),
        (0xB9, "\u{201E}"),
        (0xBA, "\u{201D}"),
        (0xBB, "\u{00BB}"),
        (0xBC, "\u{2026}"),
        (0xBD, "\u{2030}"),
        (0xBF, "\u{00BF}"),
        (0xD0, "\u{2014}"),
        (0xE1, "\u{00C6}"),
        (0xE8, "\u{0141}"),
        (0xE9, "\u{00D8}"),
        (0xEA, "\u{0152}"),
        (0xF1, "\u{00E6}"),
        (0xF5, "\u{0131}"),
        (0xF8, "\u{0142}"),
        (0xF9, "\u{00F8}"),
        (0xFA, "\u{0153}"),
        (0xFB, "\u{00DF}"),
    ];
    for &(b, s) in EXTRA {
        map.insert(b, s.to_string());
    }
    map
}

fn glyph_name_to_unicode(name: &str) -> Option<String> {
    if name.len() == 1 {
        let ch = name.chars().next()?;
        if ch.is_ascii_alphanumeric() {
            return Some(ch.to_string());
        }
    }

    if let Some(rest) = name.strip_prefix("uni") {
        if rest.len() >= 4 && rest.len() % 4 == 0 {
            let mut units = Vec::with_capacity(rest.len() / 4);
            let mut ok = true;
            for chunk in rest.as_bytes().chunks_exact(4) {
                if let Ok(s) = std::str::from_utf8(chunk) {
                    if let Ok(u) = u16::from_str_radix(s, 16) {
                        units.push(u);
                        continue;
                    }
                }
                ok = false;
                break;
            }
            if ok {
                let decoded: String = char::decode_utf16(units).filter_map(Result::ok).collect();
                if !decoded.is_empty() {
                    return Some(decoded);
                }
            }
        }
    }

    if let Some(rest) = name.strip_prefix('u') {
        if (4..=6).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_hexdigit()) {
            if let Ok(code) = u32::from_str_radix(rest, 16) {
                if let Some(ch) = char::from_u32(code) {
                    return Some(ch.to_string());
                }
            }
        }
    }

    let mapped = match name {
        "space" | "nbspace" | "nonbreakingspace" => " ",
        "exclam" => "!",
        "quotedbl" => "\"",
        "numbersign" => "#",
        "dollar" => "$",
        "percent" => "%",
        "ampersand" => "&",
        "quotesingle" => "'",
        "parenleft" => "(",
        "parenright" => ")",
        "asterisk" => "*",
        "plus" => "+",
        "comma" => ",",
        "hyphen" | "minus" => "-",
        "period" => ".",
        "slash" => "/",
        "zero" => "0",
        "one" => "1",
        "two" => "2",
        "three" => "3",
        "four" => "4",
        "five" => "5",
        "six" => "6",
        "seven" => "7",
        "eight" => "8",
        "nine" => "9",
        "colon" => ":",
        "semicolon" => ";",
        "less" => "<",
        "equal" => "=",
        "greater" => ">",
        "question" => "?",
        "at" => "@",
        "bracketleft" => "[",
        "backslash" => "\\",
        "bracketright" => "]",
        "asciicircum" => "^",
        "underscore" => "_",
        "grave" => "`",
        "braceleft" => "{",
        "bar" => "|",
        "braceright" => "}",
        "asciitilde" => "~",
        "bullet" => "\u{2022}",
        "endash" => "\u{2013}",
        "emdash" => "\u{2014}",
        "quoteleft" => "\u{2018}",
        "quoteright" => "\u{2019}",
        "quotedblleft" => "\u{201C}",
        "quotedblright" => "\u{201D}",
        "ellipsis" => "\u{2026}",
        "Euro" => "\u{20AC}",
        "trademark" => "\u{2122}",
        "copyright" => "\u{00A9}",
        "registered" => "\u{00AE}",
        "degree" => "\u{00B0}",
        "plusminus" => "\u{00B1}",
        "multiply" => "\u{00D7}",
        "divide" => "\u{00F7}",
        "section" => "\u{00A7}",
        "paragraph" => "\u{00B6}",
        "dagger" => "\u{2020}",
        "daggerdbl" => "\u{2021}",
        "periodcentered" => "\u{00B7}",
        "guillemotleft" => "\u{00AB}",
        "guillemotright" => "\u{00BB}",
        "fi" => "fi",
        "fl" => "fl",
        "ff" => "ff",
        "ffi" => "ffi",
        "ffl" => "ffl",
        "Agrave" => "\u{00C0}",
        "Aacute" => "\u{00C1}",
        "Acircumflex" => "\u{00C2}",
        "Atilde" => "\u{00C3}",
        "Adieresis" => "\u{00C4}",
        "Aring" => "\u{00C5}",
        "AE" => "\u{00C6}",
        "Ccedilla" => "\u{00C7}",
        "Egrave" => "\u{00C8}",
        "Eacute" => "\u{00C9}",
        "Ecircumflex" => "\u{00CA}",
        "Edieresis" => "\u{00CB}",
        "Igrave" => "\u{00CC}",
        "Iacute" => "\u{00CD}",
        "Icircumflex" => "\u{00CE}",
        "Idieresis" => "\u{00CF}",
        "Ntilde" => "\u{00D1}",
        "Ograve" => "\u{00D2}",
        "Oacute" => "\u{00D3}",
        "Ocircumflex" => "\u{00D4}",
        "Otilde" => "\u{00D5}",
        "Odieresis" => "\u{00D6}",
        "Oslash" => "\u{00D8}",
        "Ugrave" => "\u{00D9}",
        "Uacute" => "\u{00DA}",
        "Ucircumflex" => "\u{00DB}",
        "Udieresis" => "\u{00DC}",
        "Yacute" => "\u{00DD}",
        "germandbls" => "\u{00DF}",
        "agrave" => "\u{00E0}",
        "aacute" => "\u{00E1}",
        "acircumflex" => "\u{00E2}",
        "atilde" => "\u{00E3}",
        "adieresis" => "\u{00E4}",
        "aring" => "\u{00E5}",
        "ae" => "\u{00E6}",
        "ccedilla" => "\u{00E7}",
        "egrave" => "\u{00E8}",
        "eacute" => "\u{00E9}",
        "ecircumflex" => "\u{00EA}",
        "edieresis" => "\u{00EB}",
        "igrave" => "\u{00EC}",
        "iacute" => "\u{00ED}",
        "icircumflex" => "\u{00EE}",
        "idieresis" => "\u{00EF}",
        "ntilde" => "\u{00F1}",
        "ograve" => "\u{00F2}",
        "oacute" => "\u{00F3}",
        "ocircumflex" => "\u{00F4}",
        "otilde" => "\u{00F5}",
        "odieresis" => "\u{00F6}",
        "oslash" => "\u{00F8}",
        "ugrave" => "\u{00F9}",
        "uacute" => "\u{00FA}",
        "ucircumflex" => "\u{00FB}",
        "udieresis" => "\u{00FC}",
        "yacute" => "\u{00FD}",
        "ydieresis" => "\u{00FF}",
        "OE" => "\u{0152}",
        "oe" => "\u{0153}",
        _ => return None,
    };
    Some(mapped.to_string())
}
