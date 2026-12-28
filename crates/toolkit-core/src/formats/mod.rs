pub mod audio;
pub use audio::*;
pub mod image;
pub use image::*;
pub mod video;
pub use video::*;

use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::{Deserialize, Serialize};
use zip::ZipArchive;

const PDF_MAGIC: &[u8] = b"%PDF-";
const OLE2_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
const MAX_CONTENT_TYPES_BYTES: u64 = 256 * 1024;
const MAX_ZIP_TEXT_PROBE_BYTES: u64 = 256 * 1024;
const PREFIX_PROBE_BYTES: usize = 8192;
const NON_WORD_OLE2_EXTENSIONS: &[&str] = &["xls", "ppt", "msi", "msg"];
const WORD_DOCUMENT_UTF16LE: &[u8] = &[
    b'W', 0, b'o', 0, b'r', 0, b'd', 0, b'D', 0, b'o', 0, b'c', 0, b'u', 0, b'm', 0, b'e', 0,
    b'n', 0, b't', 0,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DocFormat {
    Pdf,
    Docx,
    Odt,
    Rtf,
    Html,
    Md,
    Txt,
    Tex,
    Doc,
    Docm,
    Dotx,
    Pages,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormatRole {
    TwoWay,
    InputOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineTier {
    Embedded,
    DesktopExt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversionOptionSpec {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub default_value: String,
    pub allowed_values: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormatInfo {
    pub id: DocFormat,
    pub code: String,
    pub display_name: String,
    pub role: FormatRole,
    pub primary_extension: String,
    pub extensions: Vec<String>,
    pub is_output_supported: bool,
    pub default_target: DocFormat,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversionPair {
    pub source_format: DocFormat,
    pub target_format: DocFormat,
    pub source_role: FormatRole,
    pub engine_tier: EngineTier,
    pub configurable_options: Vec<ConversionOptionSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilityMatrix {
    pub formats: Vec<FormatInfo>,
    pub pairs: Vec<ConversionPair>,
}

impl fmt::Display for DocFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl DocFormat {
    pub const ALL: [DocFormat; 12] = [
        DocFormat::Pdf,
        DocFormat::Docx,
        DocFormat::Odt,
        DocFormat::Rtf,
        DocFormat::Html,
        DocFormat::Md,
        DocFormat::Txt,
        DocFormat::Tex,
        DocFormat::Doc,
        DocFormat::Docm,
        DocFormat::Dotx,
        DocFormat::Pages,
    ];

    pub const CORE_TWO_WAY: [DocFormat; 8] = [
        DocFormat::Pdf,
        DocFormat::Docx,
        DocFormat::Odt,
        DocFormat::Rtf,
        DocFormat::Html,
        DocFormat::Md,
        DocFormat::Txt,
        DocFormat::Tex,
    ];

    pub const RESCUE_INPUT_ONLY: [DocFormat; 4] = [
        DocFormat::Doc,
        DocFormat::Docm,
        DocFormat::Dotx,
        DocFormat::Pages,
    ];

    pub const fn role(self) -> FormatRole {
        match self {
            DocFormat::Pdf
            | DocFormat::Docx
            | DocFormat::Odt
            | DocFormat::Rtf
            | DocFormat::Html
            | DocFormat::Md
            | DocFormat::Txt
            | DocFormat::Tex => FormatRole::TwoWay,
            DocFormat::Doc | DocFormat::Docm | DocFormat::Dotx | DocFormat::Pages => {
                FormatRole::InputOnly
            }
        }
    }

    pub const fn is_output_supported(self) -> bool {
        matches!(self.role(), FormatRole::TwoWay)
    }

    pub const fn code(self) -> &'static str {
        match self {
            DocFormat::Pdf => "PDF",
            DocFormat::Docx => "DOCX",
            DocFormat::Odt => "ODT",
            DocFormat::Rtf => "RTF",
            DocFormat::Html => "HTML",
            DocFormat::Md => "MD",
            DocFormat::Txt => "TXT",
            DocFormat::Tex => "TEX",
            DocFormat::Doc => "DOC",
            DocFormat::Docm => "DOCM",
            DocFormat::Dotx => "DOTX",
            DocFormat::Pages => "PAGES",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            DocFormat::Pdf => "Portable Document Format",
            DocFormat::Docx => "Microsoft Word Open XML",
            DocFormat::Odt => "OpenDocument Text",
            DocFormat::Rtf => "Rich Text Format",
            DocFormat::Html => "HyperText Markup Language",
            DocFormat::Md => "Markdown",
            DocFormat::Txt => "Plain Text",
            DocFormat::Tex => "LaTeX Source",
            DocFormat::Doc => "Word 97–2003 Binary Document",
            DocFormat::Docm => "Word Macro-Enabled Open XML",
            DocFormat::Dotx => "Word Open XML Template",
            DocFormat::Pages => "Apple Pages Document",
        }
    }

    pub const fn primary_extension(self) -> &'static str {
        match self {
            DocFormat::Pdf => "pdf",
            DocFormat::Docx => "docx",
            DocFormat::Odt => "odt",
            DocFormat::Rtf => "rtf",
            DocFormat::Html => "html",
            DocFormat::Md => "md",
            DocFormat::Txt => "txt",
            DocFormat::Tex => "tex",
            DocFormat::Doc => "doc",
            DocFormat::Docm => "docm",
            DocFormat::Dotx => "dotx",
            DocFormat::Pages => "pages",
        }
    }

    pub const fn extensions(self) -> &'static [&'static str] {
        match self {
            DocFormat::Pdf => &["pdf"],
            DocFormat::Docx => &["docx"],
            DocFormat::Odt => &["odt"],
            DocFormat::Rtf => &["rtf"],
            DocFormat::Html => &["html", "htm"],
            DocFormat::Md => &["md", "markdown"],
            DocFormat::Txt => &["txt", "text"],
            DocFormat::Tex => &["tex", "latex"],
            DocFormat::Doc => &["doc"],
            DocFormat::Docm => &["docm"],
            DocFormat::Dotx => &["dotx"],
            DocFormat::Pages => &["pages"],
        }
    }

    pub fn from_extension(ext: &str) -> Option<Self> {
        let normalized = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        match normalized.as_str() {
            "pdf" => Some(DocFormat::Pdf),
            "docx" => Some(DocFormat::Docx),
            "odt" => Some(DocFormat::Odt),
            "rtf" => Some(DocFormat::Rtf),
            "html" | "htm" => Some(DocFormat::Html),
            "md" | "markdown" => Some(DocFormat::Md),
            "txt" | "text" => Some(DocFormat::Txt),
            "tex" | "latex" => Some(DocFormat::Tex),
            "doc" => Some(DocFormat::Doc),
            "docm" => Some(DocFormat::Docm),
            "dotx" => Some(DocFormat::Dotx),
            "pages" => Some(DocFormat::Pages),
            _ => None,
        }
    }

    pub const fn default_target(self) -> DocFormat {
        match self {
            DocFormat::Pdf => DocFormat::Docx,
            _ => DocFormat::Pdf,
        }
    }

    pub fn info(self) -> FormatInfo {
        FormatInfo {
            id: self,
            code: self.code().to_string(),
            display_name: self.display_name().to_string(),
            role: self.role(),
            primary_extension: self.primary_extension().to_string(),
            extensions: self.extensions().iter().map(|ext| (*ext).to_string()).collect(),
            is_output_supported: self.is_output_supported(),
            default_target: self.default_target(),
        }
    }
}

impl Default for CapabilityMatrix {
    fn default() -> Self {
        let formats: Vec<FormatInfo> = DocFormat::ALL.into_iter().map(DocFormat::info).collect();
        let mut pairs = Vec::with_capacity(
            DocFormat::CORE_TWO_WAY.len() * (DocFormat::CORE_TWO_WAY.len() - 1)
                + DocFormat::RESCUE_INPUT_ONLY.len() * DocFormat::CORE_TWO_WAY.len(),
        );

        for source in DocFormat::ALL {
            for target in DocFormat::CORE_TWO_WAY {
                if source == target {
                    continue;
                }
                pairs.push(ConversionPair {
                    source_format: source,
                    target_format: target,
                    source_role: source.role(),
                    engine_tier: EngineTier::Embedded,
                    configurable_options: default_options_for_target(target),
                });
            }
        }

        Self { formats, pairs }
    }
}

impl CapabilityMatrix {
    pub fn supported_targets_for(source: DocFormat) -> Vec<DocFormat> {
        DocFormat::CORE_TWO_WAY
            .into_iter()
            .filter(|&target| target != source)
            .collect()
    }

    pub fn get_supported_targets(&self, source: DocFormat) -> Vec<DocFormat> {
        self.pairs
            .iter()
            .filter(|pair| pair.source_format == source)
            .map(|pair| pair.target_format)
            .collect()
    }

    pub fn is_pair_supported(&self, source: DocFormat, target: DocFormat) -> bool {
        if source == target || !target.is_output_supported() {
            return false;
        }
        self.pairs
            .iter()
            .any(|pair| pair.source_format == source && pair.target_format == target)
    }
}

fn default_options_for_target(target: DocFormat) -> Vec<ConversionOptionSpec> {
    if target == DocFormat::Pdf {
        vec![ConversionOptionSpec {
            id: "pageSize".to_string(),
            label: "Page size".to_string(),
            kind: "select".to_string(),
            default_value: "a4".to_string(),
            allowed_values: vec!["a4".to_string(), "letter".to_string()],
        }]
    } else {
        Vec::new()
    }
}

pub fn detect_format_from_path(path: &Path) -> Option<DocFormat> {
    let mut file = File::open(path).ok()?;
    let filename = path.file_name().and_then(|name| name.to_str());
    detect_format(&mut file, filename)
}

pub fn detect_format_from_bytes(bytes: &[u8], filename_hint: Option<&str>) -> Option<DocFormat> {
    let mut cursor = std::io::Cursor::new(bytes);
    detect_format(&mut cursor, filename_hint)
}

pub fn detect_format<R: Read + Seek>(
    reader: &mut R,
    filename_hint: Option<&str>,
) -> Option<DocFormat> {
    let start_pos = reader.stream_position().ok()?;
    let mut prefix = vec![0u8; PREFIX_PROBE_BYTES];
    let bytes_read = read_up_to(reader, &mut prefix).ok()?;
    prefix.truncate(bytes_read);

    let ext_hint = filename_hint.and_then(extract_extension);

    if prefix.is_empty() {
        return ext_hint.as_deref().and_then(DocFormat::from_extension);
    }

    if is_zip_signature(&prefix) {
        if reader.seek(SeekFrom::Start(start_pos)).is_ok() {
            return detect_zip_format(reader);
        }
        return None;
    }

    let pdf_window = &prefix[..prefix.len().min(1024)];
    if contains_subslice(pdf_window, PDF_MAGIC) {
        return Some(DocFormat::Pdf);
    }

    if prefix.len() >= OLE2_MAGIC.len() && prefix[..OLE2_MAGIC.len()] == OLE2_MAGIC {
        let is_known_non_word = ext_hint
            .as_deref()
            .is_some_and(|ext| NON_WORD_OLE2_EXTENSIONS.contains(&ext));
        if is_known_non_word {
            let mut probe = Vec::new();
            let _ = reader.seek(SeekFrom::Start(start_pos));
            let _ = reader.take(256 * 1024).read_to_end(&mut probe);
            if probe.len() >= 512 && !contains_subslice(&probe, WORD_DOCUMENT_UTF16LE) {
                return None;
            }
        }
        return Some(DocFormat::Doc);
    }

    if starts_with_rtf(&prefix) {
        return Some(DocFormat::Rtf);
    }

    detect_text_format(&prefix, ext_hint.as_deref())
}

fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(total)
}

fn extract_extension(filename: &str) -> Option<String> {
    Path::new(filename)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|window| window == needle)
}

fn is_zip_signature(prefix: &[u8]) -> bool {
    prefix.len() >= 4
        && matches!(
            &prefix[..4],
            [b'P', b'K', 0x03, 0x04] | [b'P', b'K', 0x05, 0x06] | [b'P', b'K', 0x07, 0x08]
        )
}

fn detect_zip_format<R: Read + Seek>(reader: &mut R) -> Option<DocFormat> {
    let mut archive = ZipArchive::new(reader).ok()?;

    let mut has_manifest = false;
    let mut has_content_xml = false;
    let mut has_word_document = false;
    let mut has_vba_project = false;
    let mut has_pages_iwa = false;
    let mut has_quicklook_pdf = false;
    let mut has_legacy_index_xml = false;
    let mut has_content_types = false;
    let mut has_mimetype = false;

    for idx in 0..archive.len() {
        let Ok(entry) = archive.by_index(idx) else {
            continue;
        };
        let name = entry.name();
        let lower = name.to_ascii_lowercase();

        match lower.as_str() {
            "mimetype" => has_mimetype = true,
            "meta-inf/manifest.xml" => has_manifest = true,
            "content.xml" => has_content_xml = true,
            "word/document.xml" => has_word_document = true,
            "word/vbaproject.bin" => has_vba_project = true,
            "index/document.iwa" => has_pages_iwa = true,
            "quicklook/preview.pdf" => has_quicklook_pdf = true,
            "index.xml" => has_legacy_index_xml = true,
            "[content_types].xml" => has_content_types = true,
            _ => {
                if lower.starts_with("index/") && lower.ends_with(".iwa") {
                    has_pages_iwa = true;
                }
            }
        }
    }

    if has_mimetype {
        if let Some(mime) = read_zip_entry_text(&mut archive, "mimetype", 256) {
            if mime.trim().starts_with("application/vnd.oasis.opendocument.text") {
                return Some(DocFormat::Odt);
            }
        }
    }

    if has_manifest && has_content_xml {
        let manifest_text =
            read_zip_entry_text_ci(&mut archive, "meta-inf/manifest.xml", MAX_ZIP_TEXT_PROBE_BYTES)
                .unwrap_or_default();
        let content_text =
            read_zip_entry_text_ci(&mut archive, "content.xml", MAX_ZIP_TEXT_PROBE_BYTES)
                .unwrap_or_default();
        if manifest_text.contains("opendocument.text") || content_text.contains("office:text") {
            return Some(DocFormat::Odt);
        }
    }

    if has_pages_iwa || (has_quicklook_pdf && !has_word_document) {
        return Some(DocFormat::Pages);
    }

    if has_legacy_index_xml && !has_word_document {
        if let Some(index_xml) =
            read_zip_entry_text_ci(&mut archive, "index.xml", MAX_ZIP_TEXT_PROBE_BYTES)
        {
            if index_xml.contains("sl:document") {
                return Some(DocFormat::Pages);
            }
        }
    }

    if has_vba_project {
        return Some(DocFormat::Docm);
    }

    if has_content_types {
        if let Some(content_types) =
            read_zip_entry_text_ci(&mut archive, "[content_types].xml", MAX_CONTENT_TYPES_BYTES)
        {
            let lower = content_types.to_ascii_lowercase();
            if lower.contains("application/vnd.ms-word.document.macroenabled.main+xml") {
                return Some(DocFormat::Docm);
            }
            if lower.contains(
                "application/vnd.openxmlformats-officedocument.wordprocessingml.template.main+xml",
            ) {
                return Some(DocFormat::Dotx);
            }
            if lower.contains(
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
            ) {
                return Some(DocFormat::Docx);
            }
        }
    }

    if has_word_document {
        return Some(DocFormat::Docx);
    }

    None
}

fn read_zip_entry_text<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    entry_name: &str,
    max_bytes: u64,
) -> Option<String> {
    let entry = archive.by_name(entry_name).ok()?;
    let mut buf = Vec::new();
    entry.take(max_bytes).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn read_zip_entry_text_ci<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    target_lower: &str,
    max_bytes: u64,
) -> Option<String> {
    for idx in 0..archive.len() {
        let entry = archive.by_index(idx).ok()?;
        if entry.name().to_ascii_lowercase() == target_lower {
            let mut buf = Vec::new();
            entry.take(max_bytes).read_to_end(&mut buf).ok()?;
            return Some(String::from_utf8_lossy(&buf).into_owned());
        }
    }
    None
}

fn starts_with_rtf(prefix: &[u8]) -> bool {
    let stripped = prefix.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(prefix);
    let trimmed = trim_ascii_start(stripped);
    trimmed.starts_with(b"{\\rtf")
}

fn trim_ascii_start(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .unwrap_or(bytes.len());
    &bytes[start..]
}

fn detect_text_format(prefix: &[u8], ext_hint: Option<&str>) -> Option<DocFormat> {
    let text = decode_text_prefix(prefix)?;
    let lower = text.to_ascii_lowercase();
    let trimmed_lower = lower.trim_start();

    if trimmed_lower.starts_with("<!doctype html")
        || trimmed_lower.starts_with("<html")
        || lower.contains("<!doctype html")
        || lower.contains("<html")
    {
        return Some(DocFormat::Html);
    }

    if text.contains("\\documentclass") || text.contains("\\begin{document}") {
        return Some(DocFormat::Tex);
    }

    if let Some(ext) = ext_hint {
        if let Some(fmt @ (DocFormat::Html | DocFormat::Md | DocFormat::Tex | DocFormat::Txt)) =
            DocFormat::from_extension(ext)
        {
            return Some(fmt);
        }
    }

    if has_secondary_html_tag(&lower) {
        return Some(DocFormat::Html);
    }

    if text.contains("\\section{") || text.contains("\\usepackage{") {
        return Some(DocFormat::Tex);
    }

    if looks_like_markdown(&text) {
        return Some(DocFormat::Md);
    }

    Some(DocFormat::Txt)
}

fn decode_text_prefix(prefix: &[u8]) -> Option<String> {
    if prefix.starts_with(&[0xFF, 0xFE]) {
        return Some(decode_utf16_prefix(&prefix[2..], true));
    }
    if prefix.starts_with(&[0xFE, 0xFF]) {
        return Some(decode_utf16_prefix(&prefix[2..], false));
    }

    let stripped = prefix.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(prefix);
    if stripped.contains(&0x00) {
        return None;
    }

    let slice = match std::str::from_utf8(stripped) {
        Ok(valid) => valid.to_string(),
        Err(err) => {
            if err.error_len().is_some() {
                // Allow single-byte legacy encodings (e.g., Windows-1252) if control bytes are absent.
                let suspicious_control_count = stripped
                    .iter()
                    .filter(|&&b| b < 0x09 || (b > 0x0D && b < 0x20 && b != 0x1B))
                    .count();
                if suspicious_control_count > 0 {
                    return None;
                }
                String::from_utf8_lossy(stripped).into_owned()
            } else {
                // Truncated multi-byte UTF-8 sequence at the end of our probe buffer.
                String::from_utf8_lossy(&stripped[..err.valid_up_to()]).into_owned()
            }
        }
    };

    let suspicious_controls = slice
        .bytes()
        .filter(|&b| b < 0x09 || (b > 0x0D && b < 0x20 && b != 0x1B))
        .count();
    if suspicious_controls > 0 {
        return None;
    }

    Some(slice)
}

fn decode_utf16_prefix(bytes: &[u8], little_endian: bool) -> String {
    let units = bytes.chunks_exact(2).map(|pair| {
        if little_endian {
            u16::from_le_bytes([pair[0], pair[1]])
        } else {
            u16::from_be_bytes([pair[0], pair[1]])
        }
    });
    char::decode_utf16(units)
        .map(|res| res.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

fn has_secondary_html_tag(lower: &str) -> bool {
    const TAGS: &[&str] = &[
        "<head",
        "<body",
        "<div",
        "<p>",
        "<h1",
        "<table",
        "<article",
    ];
    TAGS.iter().any(|tag| lower.contains(tag))
}

fn looks_like_markdown(text: &str) -> bool {
    text.lines().any(|line| {
        let trimmed = line.trim_start();
        trimmed.starts_with("# ") || trimmed.starts_with("## ") || trimmed.starts_with("```")
    })
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Write};

    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    use super::*;

    fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ZipWriter::new(cursor);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, data) in entries {
            writer.start_file(*name, options).expect("start zip entry");
            writer.write_all(data).expect("write zip entry");
        }
        writer.finish().expect("finish zip").into_inner()
    }

    #[test]
    fn format_catalog_roles_and_counts() {
        assert_eq!(DocFormat::ALL.len(), 12);
        assert_eq!(DocFormat::CORE_TWO_WAY.len(), 8);
        assert_eq!(DocFormat::RESCUE_INPUT_ONLY.len(), 4);

        for fmt in DocFormat::CORE_TWO_WAY {
            assert_eq!(fmt.role(), FormatRole::TwoWay);
            assert!(fmt.is_output_supported());
        }
        for fmt in DocFormat::RESCUE_INPUT_ONLY {
            assert_eq!(fmt.role(), FormatRole::InputOnly);
            assert!(!fmt.is_output_supported());
        }
        assert_eq!(DocFormat::Pdf.default_target(), DocFormat::Docx);
        assert_eq!(DocFormat::Docx.default_target(), DocFormat::Pdf);
        assert_eq!(DocFormat::Pages.default_target(), DocFormat::Pdf);
    }

    #[test]
    fn capability_matrix_excludes_rescue_targets_and_identity_pairs() {
        let matrix = CapabilityMatrix::default();
        assert_eq!(matrix.formats.len(), 12);
        assert_eq!(matrix.pairs.len(), 88);

        for fmt in DocFormat::ALL {
            assert!(!matrix.is_pair_supported(fmt, fmt));
            let targets = matrix.get_supported_targets(fmt);
            assert!(!targets.contains(&fmt));
            for rescue in DocFormat::RESCUE_INPUT_ONLY {
                assert!(!targets.contains(&rescue));
                assert!(!matrix.is_pair_supported(fmt, rescue));
            }
            assert_eq!(targets, CapabilityMatrix::supported_targets_for(fmt));
        }

        assert_eq!(matrix.get_supported_targets(DocFormat::Pdf).len(), 7);
        assert_eq!(matrix.get_supported_targets(DocFormat::Doc).len(), 8);
    }

    #[test]
    fn detects_pdf_and_ole2_doc() {
        let pdf = b"\x00\x00%PDF-1.7\n1 0 obj\n";
        assert_eq!(
            detect_format_from_bytes(pdf, Some("mystery.bin")),
            Some(DocFormat::Pdf)
        );

        let mut doc = OLE2_MAGIC.to_vec();
        doc.resize(600, 0);
        assert_eq!(
            detect_format_from_bytes(&doc, Some("legacy.doc")),
            Some(DocFormat::Doc)
        );
        assert_eq!(detect_format_from_bytes(&doc, Some("sheet.xls")), None);

        doc[200..200 + WORD_DOCUMENT_UTF16LE.len()].copy_from_slice(WORD_DOCUMENT_UTF16LE);
        assert_eq!(
            detect_format_from_bytes(&doc, Some("sheet.xls")),
            Some(DocFormat::Doc)
        );
    }

    #[test]
    fn detects_zip_office_and_pages_containers() {
        let docx = build_zip(&[
            (
                "[Content_Types].xml",
                b"<Types><Override ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/></Types>",
            ),
            ("word/document.xml", b"<w:document/>"),
        ]);
        assert_eq!(
            detect_format_from_bytes(&docx, Some("report.bin")),
            Some(DocFormat::Docx)
        );

        // Even if renamed to .docx, macro payload must identify it as DOCM.
        let docm = build_zip(&[
            (
                "[Content_Types].xml",
                b"<Types><Override ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/></Types>",
            ),
            ("word/document.xml", b"<w:document/>"),
            ("word/vbaProject.bin", b"macro"),
        ]);
        assert_eq!(
            detect_format_from_bytes(&docm, Some("sneaky.docx")),
            Some(DocFormat::Docm)
        );

        let dotx = build_zip(&[(
            "[Content_Types].xml",
            b"<Types><Override ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.template.main+xml\"/></Types>",
        )]);
        assert_eq!(
            detect_format_from_bytes(&dotx, Some("template.bin")),
            Some(DocFormat::Dotx)
        );

        let odt = build_zip(&[(
            "mimetype",
            b"application/vnd.oasis.opendocument.text",
        )]);
        assert_eq!(
            detect_format_from_bytes(&odt, Some("note.bin")),
            Some(DocFormat::Odt)
        );

        let odt_fallback = build_zip(&[
            (
                "META-INF/manifest.xml",
                b"application/vnd.oasis.opendocument.text",
            ),
            ("content.xml", b"<office:text/>"),
        ]);
        assert_eq!(
            detect_format_from_bytes(&odt_fallback, None),
            Some(DocFormat::Odt)
        );

        let pages_iwa = build_zip(&[("Index/Document.iwa", b"snappy")]);
        assert_eq!(
            detect_format_from_bytes(&pages_iwa, Some("deck.bin")),
            Some(DocFormat::Pages)
        );

        let pages_other_iwa = build_zip(&[("Index/Metadata.iwa", b"snappy")]);
        assert_eq!(
            detect_format_from_bytes(&pages_other_iwa, None),
            Some(DocFormat::Pages)
        );

        let pages_quicklook = build_zip(&[("QuickLook/Preview.pdf", b"%PDF-1.4")]);
        assert_eq!(
            detect_format_from_bytes(&pages_quicklook, None),
            Some(DocFormat::Pages)
        );

        let pages_legacy = build_zip(&[("index.xml", b"<sl:document></sl:document>")]);
        assert_eq!(
            detect_format_from_bytes(&pages_legacy, None),
            Some(DocFormat::Pages)
        );

        let generic_zip = build_zip(&[("hello.txt", b"not a document")]);
        assert_eq!(
            detect_format_from_bytes(&generic_zip, Some("archive.zip")),
            None
        );
    }

    #[test]
    fn detects_rtf_markup_text_and_rejects_binary() {
        assert_eq!(
            detect_format_from_bytes(b"\xEF\xBB\xBF  {\\rtf1\\ansi Hello}", None),
            Some(DocFormat::Rtf)
        );
        assert_eq!(
            detect_format_from_bytes(b"<!DOCTYPE html><html><body>Hi</body></html>", Some("x.txt")),
            Some(DocFormat::Html)
        );
        assert_eq!(
            detect_format_from_bytes(b"\\documentclass{article}\\begin{document}Hi", Some("x.txt")),
            Some(DocFormat::Tex)
        );
        assert_eq!(
            detect_format_from_bytes(b"<div><p>Snippet</p></div>", None),
            Some(DocFormat::Html)
        );
        assert_eq!(
            detect_format_from_bytes(b"\\usepackage{amsmath}\n\\section{Intro}", None),
            Some(DocFormat::Tex)
        );
        assert_eq!(
            detect_format_from_bytes(b"# Title\nSome paragraph.", None),
            Some(DocFormat::Md)
        );
        assert_eq!(
            detect_format_from_bytes(b"Just plain text.", Some("notes.md")),
            Some(DocFormat::Md)
        );
        assert_eq!(
            detect_format_from_bytes(b"Just plain text.", None),
            Some(DocFormat::Txt)
        );
        assert_eq!(
            detect_format_from_bytes(b"\xFF\xFEH\x00i\x00", Some("utf16.txt")),
            Some(DocFormat::Txt)
        );
        assert_eq!(
            detect_format_from_bytes(b"", Some("empty.tex")),
            Some(DocFormat::Tex)
        );
        assert_eq!(detect_format_from_bytes(b"", None), None);

        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00];
        assert_eq!(detect_format_from_bytes(&png, Some("image.png")), None);
    }
}
