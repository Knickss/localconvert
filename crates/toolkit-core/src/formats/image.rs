use std::fmt;
use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use flate2::read::GzDecoder;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader as XmlReader, XmlVersion};
use serde::{Deserialize, Serialize};

use super::{ConversionOptionSpec, EngineTier, FormatRole};

const IMAGE_PREFIX_PROBE_BYTES: usize = 4096;
const MAX_SVG_PROBE_BYTES: usize = 64 * 1024;
const MAX_ICO_PROBE_ENTRIES: usize = 256;
const MAX_ISOBMFF_BOXES: usize = 1024;

const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1A\n";
const JPEG_MAGIC: &[u8] = &[0xFF, 0xD8, 0xFF];
const GIF87A_MAGIC: &[u8] = b"GIF87a";
const GIF89A_MAGIC: &[u8] = b"GIF89a";
const GZIP_MAGIC: &[u8] = &[0x1F, 0x8B];

const AVIF_BRANDS: &[&[u8; 4]] = &[b"avif", b"avis", b"avio", b"MA1A", b"MA1B"];
const HEIC_BRANDS: &[&[u8; 4]] = &[
    b"heic", b"heix", b"hevc", b"hevx", b"heis", b"hevs", b"heim", b"hevm",
];
const GENERIC_HEIF_BRANDS: &[&[u8; 4]] = &[b"mif1", b"msf1", b"mif2"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    Png,
    Jpg,
    Webp,
    Avif,
    Gif,
    Bmp,
    Tiff,
    Ico,
    Heic,
    Svg,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageFormatInfo {
    pub id: ImageFormat,
    pub code: String,
    pub display_name: String,
    pub role: FormatRole,
    pub primary_extension: String,
    pub extensions: Vec<String>,
    pub is_output_supported: bool,
    pub supports_lossy_quality: bool,
    pub supports_alpha: bool,
    pub default_target: ImageFormat,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageConversionPair {
    pub source_format: ImageFormat,
    pub target_format: ImageFormat,
    pub source_role: FormatRole,
    pub engine_tier: EngineTier,
    pub configurable_options: Vec<ConversionOptionSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageCapabilityMatrix {
    pub formats: Vec<ImageFormatInfo>,
    pub pairs: Vec<ImageConversionPair>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageHeaderMetadata {
    pub format: ImageFormat,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

impl fmt::Display for ImageFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl ImageFormat {
    pub const ALL: [ImageFormat; 10] = [
        ImageFormat::Png,
        ImageFormat::Jpg,
        ImageFormat::Webp,
        ImageFormat::Avif,
        ImageFormat::Gif,
        ImageFormat::Bmp,
        ImageFormat::Tiff,
        ImageFormat::Ico,
        ImageFormat::Heic,
        ImageFormat::Svg,
    ];

    pub const CORE_TWO_WAY: [ImageFormat; 8] = [
        ImageFormat::Png,
        ImageFormat::Jpg,
        ImageFormat::Webp,
        ImageFormat::Avif,
        ImageFormat::Gif,
        ImageFormat::Bmp,
        ImageFormat::Tiff,
        ImageFormat::Ico,
    ];

    pub const INPUT_ONLY: [ImageFormat; 2] = [ImageFormat::Heic, ImageFormat::Svg];

    pub const fn role(self) -> FormatRole {
        match self {
            ImageFormat::Png
            | ImageFormat::Jpg
            | ImageFormat::Webp
            | ImageFormat::Avif
            | ImageFormat::Gif
            | ImageFormat::Bmp
            | ImageFormat::Tiff
            | ImageFormat::Ico => FormatRole::TwoWay,
            ImageFormat::Heic | ImageFormat::Svg => FormatRole::InputOnly,
        }
    }

    pub const fn is_output_supported(self) -> bool {
        matches!(self.role(), FormatRole::TwoWay)
    }

    pub const fn code(self) -> &'static str {
        match self {
            ImageFormat::Png => "PNG",
            ImageFormat::Jpg => "JPG",
            ImageFormat::Webp => "WEBP",
            ImageFormat::Avif => "AVIF",
            ImageFormat::Gif => "GIF",
            ImageFormat::Bmp => "BMP",
            ImageFormat::Tiff => "TIFF",
            ImageFormat::Ico => "ICO",
            ImageFormat::Heic => "HEIC",
            ImageFormat::Svg => "SVG",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            ImageFormat::Png => "Portable Network Graphics",
            ImageFormat::Jpg => "JPEG Image",
            ImageFormat::Webp => "WebP Image",
            ImageFormat::Avif => "AV1 Image File Format",
            ImageFormat::Gif => "Graphics Interchange Format",
            ImageFormat::Bmp => "Bitmap Image",
            ImageFormat::Tiff => "Tagged Image File Format",
            ImageFormat::Ico => "Windows / Web Icon",
            ImageFormat::Heic => "High Efficiency Image Container",
            ImageFormat::Svg => "Scalable Vector Graphics",
        }
    }

    pub const fn primary_extension(self) -> &'static str {
        match self {
            ImageFormat::Png => "png",
            ImageFormat::Jpg => "jpg",
            ImageFormat::Webp => "webp",
            ImageFormat::Avif => "avif",
            ImageFormat::Gif => "gif",
            ImageFormat::Bmp => "bmp",
            ImageFormat::Tiff => "tiff",
            ImageFormat::Ico => "ico",
            ImageFormat::Heic => "heic",
            ImageFormat::Svg => "svg",
        }
    }

    pub const fn extensions(self) -> &'static [&'static str] {
        match self {
            ImageFormat::Png => &["png"],
            ImageFormat::Jpg => &["jpg", "jpeg", "jfif"],
            ImageFormat::Webp => &["webp"],
            ImageFormat::Avif => &["avif"],
            ImageFormat::Gif => &["gif"],
            ImageFormat::Bmp => &["bmp", "dib"],
            ImageFormat::Tiff => &["tiff", "tif"],
            ImageFormat::Ico => &["ico"],
            ImageFormat::Heic => &["heic", "heif"],
            ImageFormat::Svg => &["svg", "svgz"],
        }
    }

    pub fn from_extension(ext: &str) -> Option<Self> {
        let normalized = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        match normalized.as_str() {
            "png" => Some(ImageFormat::Png),
            "jpg" | "jpeg" | "jfif" => Some(ImageFormat::Jpg),
            "webp" => Some(ImageFormat::Webp),
            "avif" => Some(ImageFormat::Avif),
            "gif" => Some(ImageFormat::Gif),
            "bmp" | "dib" => Some(ImageFormat::Bmp),
            "tiff" | "tif" => Some(ImageFormat::Tiff),
            "ico" => Some(ImageFormat::Ico),
            "heic" | "heif" => Some(ImageFormat::Heic),
            "svg" | "svgz" => Some(ImageFormat::Svg),
            _ => None,
        }
    }

    pub const fn supports_lossy_quality(self) -> bool {
        matches!(self, ImageFormat::Jpg | ImageFormat::Avif)
    }

    pub const fn supports_alpha(self) -> bool {
        !matches!(self, ImageFormat::Jpg)
    }

    pub const fn default_target(self) -> ImageFormat {
        match self {
            ImageFormat::Heic => ImageFormat::Jpg,
            ImageFormat::Svg => ImageFormat::Png,
            ImageFormat::Png | ImageFormat::Jpg => ImageFormat::Webp,
            ImageFormat::Webp
            | ImageFormat::Avif
            | ImageFormat::Gif
            | ImageFormat::Bmp
            | ImageFormat::Tiff
            | ImageFormat::Ico => ImageFormat::Png,
        }
    }

    pub fn info(self) -> ImageFormatInfo {
        ImageFormatInfo {
            id: self,
            code: self.code().to_string(),
            display_name: self.display_name().to_string(),
            role: self.role(),
            primary_extension: self.primary_extension().to_string(),
            extensions: self.extensions().iter().map(|ext| (*ext).to_string()).collect(),
            is_output_supported: self.is_output_supported(),
            supports_lossy_quality: self.supports_lossy_quality(),
            supports_alpha: self.supports_alpha(),
            default_target: self.default_target(),
        }
    }
}

impl Default for ImageCapabilityMatrix {
    fn default() -> Self {
        let formats: Vec<ImageFormatInfo> = ImageFormat::ALL
            .into_iter()
            .map(ImageFormat::info)
            .collect();
        let mut pairs = Vec::with_capacity(
            ImageFormat::CORE_TWO_WAY.len() * (ImageFormat::CORE_TWO_WAY.len() - 1)
                + ImageFormat::INPUT_ONLY.len() * ImageFormat::CORE_TWO_WAY.len(),
        );

        for source in ImageFormat::ALL {
            for target in ImageFormat::CORE_TWO_WAY {
                if source == target {
                    continue;
                }
                pairs.push(ImageConversionPair {
                    source_format: source,
                    target_format: target,
                    source_role: source.role(),
                    engine_tier: EngineTier::Embedded,
                    configurable_options: default_options_for_image_target(target),
                });
            }
        }

        Self { formats, pairs }
    }
}

impl ImageCapabilityMatrix {
    pub fn supported_targets_for(source: ImageFormat) -> Vec<ImageFormat> {
        ImageFormat::CORE_TWO_WAY
            .into_iter()
            .filter(|&target| target != source)
            .collect()
    }

    pub fn get_supported_targets(&self, source: ImageFormat) -> Vec<ImageFormat> {
        self.pairs
            .iter()
            .filter(|pair| pair.source_format == source)
            .map(|pair| pair.target_format)
            .collect()
    }

    pub fn is_pair_supported(&self, source: ImageFormat, target: ImageFormat) -> bool {
        if source == target || !target.is_output_supported() {
            return false;
        }
        self.pairs
            .iter()
            .any(|pair| pair.source_format == source && pair.target_format == target)
    }
}

fn default_options_for_image_target(target: ImageFormat) -> Vec<ConversionOptionSpec> {
    let mut options = Vec::with_capacity(4);

    if target.supports_lossy_quality() {
        options.push(ConversionOptionSpec {
            id: "quality".to_string(),
            label: "Quality".to_string(),
            kind: "number".to_string(),
            default_value: if target == ImageFormat::Avif {
                "80".to_string()
            } else {
                "85".to_string()
            },
            allowed_values: vec![
                "60".to_string(),
                "75".to_string(),
                "80".to_string(),
                "85".to_string(),
                "95".to_string(),
            ],
        });
    }

    if matches!(target, ImageFormat::Jpg | ImageFormat::Bmp) {
        options.push(ConversionOptionSpec {
            id: "background".to_string(),
            label: "Background fill".to_string(),
            kind: "select".to_string(),
            default_value: "#ffffff".to_string(),
            allowed_values: vec!["#ffffff".to_string(), "#000000".to_string()],
        });
    }

    if target == ImageFormat::Ico {
        options.push(ConversionOptionSpec {
            id: "icoPreset".to_string(),
            label: "Icon sizes".to_string(),
            kind: "select".to_string(),
            default_value: "multi".to_string(),
            allowed_values: vec!["multi".to_string(), "single".to_string()],
        });
    }

    options.push(ConversionOptionSpec {
        id: "resize".to_string(),
        label: "Resize".to_string(),
        kind: "select".to_string(),
        default_value: "original".to_string(),
        allowed_values: vec![
            "original".to_string(),
            "fit_within".to_string(),
            "scale_percent".to_string(),
        ],
    });
    options.push(ConversionOptionSpec {
        id: "stripMetadata".to_string(),
        label: "Strip EXIF & GPS metadata".to_string(),
        kind: "boolean".to_string(),
        default_value: "true".to_string(),
        allowed_values: vec!["true".to_string(), "false".to_string()],
    });

    options
}

pub fn detect_image_format_from_path(path: &Path) -> Option<ImageFormat> {
    let mut file = File::open(path).ok()?;
    let filename = path.file_name().and_then(|name| name.to_str());
    detect_image_format(&mut file, filename)
}

pub fn detect_image_format_from_bytes(
    bytes: &[u8],
    filename_hint: Option<&str>,
) -> Option<ImageFormat> {
    let mut cursor = Cursor::new(bytes);
    detect_image_format(&mut cursor, filename_hint)
}

pub fn detect_image_format<R: Read + Seek>(
    reader: &mut R,
    _filename_hint: Option<&str>,
) -> Option<ImageFormat> {
    let start_pos = reader.stream_position().ok()?;
    let result = detect_image_format_inner(reader, start_pos).map(|(format, _)| format);
    let _ = reader.seek(SeekFrom::Start(start_pos));
    result
}

pub fn probe_image_header_from_path(path: &Path) -> Option<ImageHeaderMetadata> {
    let mut file = File::open(path).ok()?;
    let filename = path.file_name().and_then(|name| name.to_str());
    probe_image_header(&mut file, filename)
}

pub fn probe_image_header_from_bytes(
    bytes: &[u8],
    filename_hint: Option<&str>,
) -> Option<ImageHeaderMetadata> {
    let mut cursor = Cursor::new(bytes);
    probe_image_header(&mut cursor, filename_hint)
}

pub fn probe_image_header<R: Read + Seek>(
    reader: &mut R,
    _filename_hint: Option<&str>,
) -> Option<ImageHeaderMetadata> {
    let start_pos = reader.stream_position().ok()?;
    let result = probe_image_header_inner(reader, start_pos);
    let _ = reader.seek(SeekFrom::Start(start_pos));
    result
}

fn probe_image_header_inner<R: Read + Seek>(
    reader: &mut R,
    start_pos: u64,
) -> Option<ImageHeaderMetadata> {
    let (format, svg_dims) = detect_image_format_inner(reader, start_pos)?;
    let _ = reader.seek(SeekFrom::Start(start_pos));

    let dims = match format {
        ImageFormat::Svg => svg_dims,
        ImageFormat::Ico => {
            probe_ico_dimensions(reader, start_pos).or_else(|| probe_with_imagesize(reader, start_pos))
        }
        ImageFormat::Bmp => probe_bmp_dimensions(reader, start_pos),
        ImageFormat::Avif | ImageFormat::Heic => probe_isobmff_dimensions(reader, start_pos)
            .or_else(|| probe_with_imagesize(reader, start_pos)),
        ImageFormat::Png
        | ImageFormat::Jpg
        | ImageFormat::Webp
        | ImageFormat::Gif
        | ImageFormat::Tiff => probe_with_imagesize(reader, start_pos),
    };

    let (width, height) = match dims {
        Some((w, h)) if w > 0 && h > 0 => (Some(w), Some(h)),
        _ => (None, None),
    };

    Some(ImageHeaderMetadata {
        format,
        width,
        height,
    })
}

fn detect_image_format_inner<R: Read + Seek>(
    reader: &mut R,
    start_pos: u64,
) -> Option<(ImageFormat, Option<(u32, u32)>)> {
    let mut prefix = vec![0u8; IMAGE_PREFIX_PROBE_BYTES];
    let bytes_read = read_up_to(reader, &mut prefix).ok()?;
    prefix.truncate(bytes_read);

    if prefix.is_empty() {
        return None;
    }

    if prefix.starts_with(PNG_MAGIC) {
        return Some((ImageFormat::Png, None));
    }

    if prefix.starts_with(JPEG_MAGIC) {
        return Some((ImageFormat::Jpg, None));
    }

    if prefix.starts_with(GIF87A_MAGIC) || prefix.starts_with(GIF89A_MAGIC) {
        return Some((ImageFormat::Gif, None));
    }

    if prefix.len() >= 12 && &prefix[0..4] == b"RIFF" && &prefix[8..12] == b"WEBP" {
        return Some((ImageFormat::Webp, None));
    }

    if is_tiff_header(&prefix) {
        return Some((ImageFormat::Tiff, None));
    }

    if let Some(isobmff_format) = detect_isobmff_image_format(&prefix) {
        return Some((isobmff_format, None));
    }

    if is_valid_ico_header(&prefix) {
        return Some((ImageFormat::Ico, None));
    }

    if is_valid_bmp_header(&prefix) {
        return Some((ImageFormat::Bmp, None));
    }

    if prefix.starts_with(GZIP_MAGIC) {
        if let Some(svg_dims) = probe_svgz_header(reader, start_pos) {
            return Some((ImageFormat::Svg, svg_dims));
        }
        return None;
    }

    if let Some(svg_dims) = probe_svg_plain_header(reader, start_pos, &prefix) {
        return Some((ImageFormat::Svg, svg_dims));
    }

    None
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

fn is_tiff_header(prefix: &[u8]) -> bool {
    if prefix.len() >= 8 && (prefix.starts_with(b"II\x2A\x00") || prefix.starts_with(b"MM\x00\x2A"))
    {
        return true;
    }
    if prefix.len() >= 16 {
        if prefix.starts_with(b"II\x2B\x00") {
            return u16::from_le_bytes([prefix[4], prefix[5]]) == 8
                && u16::from_le_bytes([prefix[6], prefix[7]]) == 0;
        }
        if prefix.starts_with(b"MM\x00\x2B") {
            return u16::from_be_bytes([prefix[4], prefix[5]]) == 8
                && u16::from_be_bytes([prefix[6], prefix[7]]) == 0;
        }
    }
    false
}

fn detect_isobmff_image_format(prefix: &[u8]) -> Option<ImageFormat> {
    if prefix.len() < 16 || &prefix[4..8] != b"ftyp" {
        return None;
    }

    let box_size_32 = u32::from_be_bytes([prefix[0], prefix[1], prefix[2], prefix[3]]);
    let (major_bytes, compat_bytes) = if box_size_32 == 1 {
        if prefix.len() < 24 {
            return None;
        }
        let ext_size = u64::from_be_bytes([
            prefix[8], prefix[9], prefix[10], prefix[11], prefix[12], prefix[13], prefix[14],
            prefix[15],
        ]);
        if ext_size < 24 {
            return None;
        }
        let compat_end = ext_size.min(prefix.len() as u64) as usize;
        let compat = if compat_end > 24 {
            &prefix[24..compat_end]
        } else {
            &[]
        };
        (&prefix[16..20], compat)
    } else if box_size_32 == 0 {
        (&prefix[8..12], &prefix[16..])
    } else {
        if box_size_32 < 16 {
            return None;
        }
        let compat_end = (box_size_32 as usize).min(prefix.len());
        let compat = if compat_end > 16 {
            &prefix[16..compat_end]
        } else {
            &[]
        };
        (&prefix[8..12], compat)
    };

    let major: &[u8; 4] = major_bytes.try_into().ok()?;
    if AVIF_BRANDS.contains(&major) {
        return Some(ImageFormat::Avif);
    }
    if HEIC_BRANDS.contains(&major) {
        return Some(ImageFormat::Heic);
    }

    if GENERIC_HEIF_BRANDS.contains(&major) || major == b"miaf" {
        let mut saw_heic = false;
        for chunk in compat_bytes.chunks_exact(4) {
            let Ok(brand) = <&[u8; 4]>::try_from(chunk) else {
                continue;
            };
            if AVIF_BRANDS.contains(&brand) {
                return Some(ImageFormat::Avif);
            }
            if HEIC_BRANDS.contains(&brand) {
                saw_heic = true;
            }
        }
        if saw_heic || major == b"mif1" || major == b"msf1" {
            return Some(ImageFormat::Heic);
        }
    }

    None
}

fn is_valid_ico_header(prefix: &[u8]) -> bool {
    if prefix.len() < 22 || prefix[0..4] != [0x00, 0x00, 0x01, 0x00] {
        return false;
    }

    let count = u16::from_le_bytes([prefix[4], prefix[5]]);
    if count == 0 {
        return false;
    }

    let planes = u16::from_le_bytes([prefix[10], prefix[11]]);
    let bytes_in_res = u32::from_le_bytes([prefix[14], prefix[15], prefix[16], prefix[17]]);
    let image_offset = u32::from_le_bytes([prefix[18], prefix[19], prefix[20], prefix[21]]);

    let min_data_offset = 6u64 + (count as u64) * 16;
    planes <= 1 && bytes_in_res > 0 && (image_offset as u64) >= min_data_offset
}

fn is_valid_bmp_header(prefix: &[u8]) -> bool {
    if prefix.len() < 26 || &prefix[0..2] != b"BM" {
        return false;
    }

    let file_size = u32::from_le_bytes([prefix[2], prefix[3], prefix[4], prefix[5]]);
    let reserved1 = u16::from_le_bytes([prefix[6], prefix[7]]);
    let reserved2 = u16::from_le_bytes([prefix[8], prefix[9]]);
    if reserved1 != 0 || reserved2 != 0 {
        return false;
    }

    let data_offset = u32::from_le_bytes([prefix[10], prefix[11], prefix[12], prefix[13]]);
    let dib_size = u32::from_le_bytes([prefix[14], prefix[15], prefix[16], prefix[17]]);
    if !matches!(dib_size, 12 | 16 | 40 | 52 | 56 | 64 | 108 | 124) {
        return false;
    }

    let min_offset = 14u32.saturating_add(dib_size);
    if data_offset < min_offset || (file_size != 0 && file_size < data_offset) {
        return false;
    }

    if dib_size == 12 {
        let width = u16::from_le_bytes([prefix[18], prefix[19]]);
        let height = u16::from_le_bytes([prefix[20], prefix[21]]);
        let planes = u16::from_le_bytes([prefix[22], prefix[23]]);
        width > 0 && height > 0 && planes == 1
    } else {
        if prefix.len() < 28 {
            return false;
        }
        let width = i32::from_le_bytes([prefix[18], prefix[19], prefix[20], prefix[21]]);
        let height = i32::from_le_bytes([prefix[22], prefix[23], prefix[24], prefix[25]]);
        let planes = u16::from_le_bytes([prefix[26], prefix[27]]);
        width > 0 && height != 0 && height != i32::MIN && planes == 1
    }
}

fn probe_svgz_header<R: Read + Seek>(
    reader: &mut R,
    start_pos: u64,
) -> Option<Option<(u32, u32)>> {
    reader.seek(SeekFrom::Start(start_pos)).ok()?;
    let limited = reader.take(MAX_SVG_PROBE_BYTES as u64);
    let mut decoder = GzDecoder::new(limited);
    let mut decompressed = Vec::new();
    let mut chunk = [0u8; 4096];

    while decompressed.len() < MAX_SVG_PROBE_BYTES {
        let remaining = MAX_SVG_PROBE_BYTES - decompressed.len();
        let target_len = remaining.min(chunk.len());
        match decoder.read(&mut chunk[..target_len]) {
            Ok(0) => break,
            Ok(n) => decompressed.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                if decompressed.is_empty() {
                    return None;
                }
                break;
            }
            Err(_) => return None,
        }
    }

    let text = decode_svg_text_prefix(&decompressed)?;
    parse_svg_root_header(&text)
}

fn probe_svg_plain_header<R: Read + Seek>(
    reader: &mut R,
    start_pos: u64,
    prefix: &[u8],
) -> Option<Option<(u32, u32)>> {
    let has_utf16_bom = prefix.starts_with(&[0xFF, 0xFE]) || prefix.starts_with(&[0xFE, 0xFF]);
    if !has_utf16_bom && prefix.contains(&0x00) {
        return None;
    }

    let owned_buf;
    let slice = if prefix.len() == IMAGE_PREFIX_PROBE_BYTES {
        reader.seek(SeekFrom::Start(start_pos)).ok()?;
        let mut expanded = vec![0u8; MAX_SVG_PROBE_BYTES];
        let n = read_up_to(reader, &mut expanded).ok()?;
        expanded.truncate(n);
        owned_buf = expanded;
        &owned_buf[..]
    } else {
        prefix
    };

    let text = decode_svg_text_prefix(slice)?;
    parse_svg_root_header(&text)
}

fn decode_svg_text_prefix(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }

    let text = if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        decode_utf16_lossy(rest, true)
    } else if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        decode_utf16_lossy(rest, false)
    } else {
        let stripped = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        if stripped.contains(&0x00) {
            return None;
        }
        match std::str::from_utf8(stripped) {
            Ok(valid) => valid.to_string(),
            Err(err) => {
                if err.error_len().is_some() {
                    return None;
                }
                std::str::from_utf8(&stripped[..err.valid_up_to()])
                    .ok()?
                    .to_string()
            }
        }
    };

    let has_illegal_control = text.chars().any(|ch| {
        let code = ch as u32;
        code < 0x09 || (code > 0x0D && code < 0x20)
    });
    if has_illegal_control {
        return None;
    }

    Some(text)
}

fn decode_utf16_lossy(bytes: &[u8], little_endian: bool) -> String {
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

fn parse_svg_root_header(xml: &str) -> Option<Option<(u32, u32)>> {
    let mut reader = XmlReader::from_str(xml);
    reader.config_mut().check_end_names = false;

    loop {
        match reader.read_event() {
            Ok(Event::Decl(_)) | Ok(Event::PI(_)) | Ok(Event::Comment(_)) => continue,
            Ok(Event::DocType(dt)) => {
                let raw = dt.trim_start();
                let first_token = raw
                    .split(|ch: char| ch.is_ascii_whitespace() || ch == '[' || ch == '>')
                    .next()
                    .unwrap_or("");
                if !first_token.eq_ignore_ascii_case("svg") {
                    return None;
                }
            }
            Ok(Event::Text(t)) => {
                if t.trim().is_empty() {
                    continue;
                }
                return None;
            }
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if !e.local_name().as_ref().eq_ignore_ascii_case("svg") {
                    return None;
                }
                let dims = extract_svg_dimensions(&e);
                return Some(dims);
            }
            Ok(Event::Eof) | Ok(Event::End(_)) | Ok(Event::CData(_)) | Ok(Event::GeneralRef(_))
            | Err(_) => {
                return None;
            }
        }
    }
}

fn extract_svg_dimensions(element: &BytesStart<'_>) -> Option<(u32, u32)> {
    let mut width_px: Option<f64> = None;
    let mut height_px: Option<f64> = None;
    let mut view_box: Option<(f64, f64)> = None;

    for attr in element.attributes().with_checks(false) {
        let Ok(attr) = attr else {
            continue;
        };
        if attr.key.prefix().is_some() {
            continue;
        }
        let local = attr.key.local_name();
        let Ok(value) = attr.normalized_value(XmlVersion::Implicit1_0) else {
            continue;
        };
        match local.as_ref() {
            "width" => width_px = parse_svg_length(&value),
            "height" => height_px = parse_svg_length(&value),
            name if name.eq_ignore_ascii_case("viewbox") => {
                view_box = parse_svg_view_box(&value);
            }
            _ => {}
        }
    }

    let (w, h) = match (width_px, height_px, view_box) {
        (Some(w), Some(h), _) => (w, h),
        (Some(w), None, Some((vb_w, vb_h))) => (w, w * vb_h / vb_w),
        (None, Some(h), Some((vb_w, vb_h))) => (h * vb_w / vb_h, h),
        (None, None, Some((vb_w, vb_h))) => (vb_w, vb_h),
        _ => return None,
    };

    Some((positive_f64_to_u32(w)?, positive_f64_to_u32(h)?))
}

fn parse_svg_length(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.ends_with('%') {
        return None;
    }

    let unit_start = trimmed
        .find(|ch: char| ch.is_ascii_alphabetic())
        .unwrap_or(trimmed.len());
    let number_str = trimmed[..unit_start].trim();
    let unit = trimmed[unit_start..].trim().to_ascii_lowercase();

    // Reject scientific notation split where 'e'/'E' was caught as unit start.
    let (num_part, unit_part) = if (unit.starts_with('e'))
        && unit
            .as_bytes()
            .get(1)
            .is_some_and(|b| matches!(b, b'+' | b'-' | b'0'..=b'9'))
    {
        let real_unit_start = trimmed[unit_start + 1..]
            .find(|ch: char| ch.is_ascii_alphabetic())
            .map(|offset| unit_start + 1 + offset)
            .unwrap_or(trimmed.len());
        (
            trimmed[..real_unit_start].trim(),
            trimmed[real_unit_start..].trim().to_ascii_lowercase(),
        )
    } else {
        (number_str, unit)
    };

    let factor = match unit_part.as_str() {
        "" | "px" => 1.0,
        "pt" => 96.0 / 72.0,
        "pc" => 16.0,
        "in" => 96.0,
        "cm" => 96.0 / 2.54,
        "mm" => 96.0 / 25.4,
        "q" => 96.0 / 101.6,
        _ => return None,
    };

    let value: f64 = num_part.parse().ok()?;
    let px = value * factor;
    if px.is_finite() && px > 0.0 {
        Some(px)
    } else {
        None
    }
}

fn parse_svg_view_box(raw: &str) -> Option<(f64, f64)> {
    let mut parts = raw
        .split(|ch: char| ch.is_ascii_whitespace() || ch == ',')
        .filter(|part| !part.is_empty());

    let min_x: f64 = parts.next()?.parse().ok()?;
    let min_y: f64 = parts.next()?.parse().ok()?;
    let width: f64 = parts.next()?.parse().ok()?;
    let height: f64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }

    if min_x.is_finite() && min_y.is_finite() && width.is_finite() && height.is_finite()
        && width > 0.0
        && height > 0.0
    {
        Some((width, height))
    } else {
        None
    }
}

fn positive_f64_to_u32(value: f64) -> Option<u32> {
    if !value.is_finite() || value <= 0.0 {
        return None;
    }
    let rounded = value.round();
    if rounded >= 1.0 && rounded <= u32::MAX as f64 {
        Some(rounded as u32)
    } else {
        None
    }
}

fn probe_ico_dimensions<R: Read + Seek>(reader: &mut R, start_pos: u64) -> Option<(u32, u32)> {
    reader.seek(SeekFrom::Start(start_pos)).ok()?;
    let mut header = [0u8; 6];
    reader.read_exact(&mut header).ok()?;
    if header[0..4] != [0x00, 0x00, 0x01, 0x00] {
        return None;
    }

    let count = (u16::from_le_bytes([header[4], header[5]]) as usize).min(MAX_ICO_PROBE_ENTRIES);
    let mut best: Option<(u64, u16, u32, u32)> = None;
    let mut entry = [0u8; 16];

    for _ in 0..count {
        if reader.read_exact(&mut entry).is_err() {
            break;
        }
        let width = if entry[0] == 0 { 256u32 } else { entry[0] as u32 };
        let height = if entry[1] == 0 { 256u32 } else { entry[1] as u32 };
        let bpp = u16::from_le_bytes([entry[6], entry[7]]);
        let area = (width as u64) * (height as u64);

        let is_better = match best {
            None => true,
            Some((best_area, best_bpp, _, _)) => area > best_area || (area == best_area && bpp > best_bpp),
        };
        if is_better {
            best = Some((area, bpp, width, height));
        }
    }

    best.map(|(_, _, w, h)| (w, h))
}

fn probe_bmp_dimensions<R: Read + Seek>(reader: &mut R, start_pos: u64) -> Option<(u32, u32)> {
    reader.seek(SeekFrom::Start(start_pos)).ok()?;
    let mut header = [0u8; 26];
    reader.read_exact(&mut header).ok()?;
    if &header[0..2] != b"BM" {
        return None;
    }

    let dib_size = u32::from_le_bytes([header[14], header[15], header[16], header[17]]);
    if dib_size == 12 {
        let width = u16::from_le_bytes([header[18], header[19]]) as u32;
        let height = u16::from_le_bytes([header[20], header[21]]) as u32;
        if width > 0 && height > 0 {
            Some((width, height))
        } else {
            None
        }
    } else if dib_size >= 16 {
        let width = i32::from_le_bytes([header[18], header[19], header[20], header[21]]);
        let height = i32::from_le_bytes([header[22], header[23], header[24], header[25]]);
        if width > 0 && height != 0 && height != i32::MIN {
            Some((width as u32, height.unsigned_abs()))
        } else {
            None
        }
    } else {
        None
    }
}

fn probe_isobmff_dimensions<R: Read + Seek>(reader: &mut R, start_pos: u64) -> Option<(u32, u32)> {
    let stream_end = reader.seek(SeekFrom::End(0)).ok()?;
    if stream_end <= start_pos {
        return None;
    }
    reader.seek(SeekFrom::Start(start_pos)).ok()?;

    let mut boxes_seen = 0usize;
    let mut best_dims: Option<(u64, u32, u32)> = None;
    let mut rotation: u8 = 0;

    while let Some((box_type, payload_start, box_end)) =
        read_isobmff_box_header(reader, stream_end, &mut boxes_seen)
    {
        if &box_type == b"meta" {
            let Some(meta_children_start) = payload_start.checked_add(4) else {
                break;
            };
            if meta_children_start > box_end {
                let _ = reader.seek(SeekFrom::Start(box_end));
                continue;
            }
            reader.seek(SeekFrom::Start(meta_children_start)).ok()?;

            while let Some((meta_type, iprp_start, iprp_end)) =
                read_isobmff_box_header(reader, box_end, &mut boxes_seen)
            {
                if &meta_type == b"iprp" {
                    reader.seek(SeekFrom::Start(iprp_start)).ok()?;
                    while let Some((iprp_type, ipco_start, ipco_end)) =
                        read_isobmff_box_header(reader, iprp_end, &mut boxes_seen)
                    {
                        if &iprp_type == b"ipco" {
                            reader.seek(SeekFrom::Start(ipco_start)).ok()?;
                            while let Some((prop_type, prop_start, prop_end)) =
                                read_isobmff_box_header(reader, ipco_end, &mut boxes_seen)
                            {
                                if &prop_type == b"ispe" && prop_end.saturating_sub(prop_start) >= 12
                                {
                                    let mut ispe_buf = [0u8; 12];
                                    if reader.read_exact(&mut ispe_buf).is_ok() {
                                        let w = u32::from_be_bytes([
                                            ispe_buf[4],
                                            ispe_buf[5],
                                            ispe_buf[6],
                                            ispe_buf[7],
                                        ]);
                                        let h = u32::from_be_bytes([
                                            ispe_buf[8],
                                            ispe_buf[9],
                                            ispe_buf[10],
                                            ispe_buf[11],
                                        ]);
                                        if w > 0 && h > 0 {
                                            let area = (w as u64).saturating_mul(h as u64);
                                            if best_dims.is_none_or(|(best_area, _, _)| area > best_area)
                                            {
                                                best_dims = Some((area, w, h));
                                            }
                                        }
                                    }
                                } else if &prop_type == b"irot"
                                    && prop_end.saturating_sub(prop_start) >= 1
                                {
                                    let mut angle_buf = [0u8; 1];
                                    if reader.read_exact(&mut angle_buf).is_ok() {
                                        rotation = angle_buf[0] & 0x03;
                                    }
                                }
                                if reader.seek(SeekFrom::Start(prop_end)).is_err() {
                                    break;
                                }
                            }
                        }
                        if reader.seek(SeekFrom::Start(ipco_end)).is_err() {
                            break;
                        }
                    }
                }
                if reader.seek(SeekFrom::Start(iprp_end)).is_err() {
                    break;
                }
            }
        }

        if best_dims.is_some() {
            break;
        }
        if reader.seek(SeekFrom::Start(box_end)).is_err() {
            break;
        }
    }

    let (_, mut width, mut height) = best_dims?;
    if rotation == 1 || rotation == 3 {
        std::mem::swap(&mut width, &mut height);
    }
    Some((width, height))
}

fn read_isobmff_box_header<R: Read + Seek>(
    reader: &mut R,
    limit_end: u64,
    boxes_seen: &mut usize,
) -> Option<([u8; 4], u64, u64)> {
    if *boxes_seen >= MAX_ISOBMFF_BOXES {
        return None;
    }
    let pos = reader.stream_position().ok()?;
    if pos >= limit_end || limit_end.saturating_sub(pos) < 8 {
        return None;
    }

    let mut hdr = [0u8; 8];
    reader.read_exact(&mut hdr).ok()?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];

    let (payload_start, box_end) = if size32 == 1 {
        if limit_end.saturating_sub(pos) < 16 {
            return None;
        }
        let mut ext = [0u8; 8];
        reader.read_exact(&mut ext).ok()?;
        let size64 = u64::from_be_bytes(ext);
        if size64 < 16 {
            return None;
        }
        let end = pos.checked_add(size64)?;
        (pos.checked_add(16)?, end)
    } else if size32 == 0 {
        (pos.checked_add(8)?, limit_end)
    } else {
        if size32 < 8 {
            return None;
        }
        let end = pos.checked_add(size32 as u64)?;
        (pos.checked_add(8)?, end)
    };

    if box_end > limit_end || payload_start > box_end {
        return None;
    }

    *boxes_seen += 1;
    Some((box_type, payload_start, box_end))
}

struct SubStream<'a, R: Read + Seek> {
    inner: &'a mut R,
    base_offset: u64,
}

impl<R: Read + Seek> Read for SubStream<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf)
    }
}

impl<R: Read + Seek> Seek for SubStream<'_, R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let target = match pos {
            SeekFrom::Start(offset) => self.base_offset.checked_add(offset).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek offset overflow")
            })?,
            SeekFrom::Current(delta) => {
                let current = self.inner.stream_position()?;
                let next = if delta >= 0 {
                    current.checked_add(delta as u64)
                } else {
                    current.checked_sub(delta.unsigned_abs())
                }
                .ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek offset overflow")
                })?;
                if next < self.base_offset {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "cannot seek before stream start",
                    ));
                }
                next
            }
            SeekFrom::End(delta) => {
                let actual = self.inner.seek(SeekFrom::End(delta))?;
                if actual < self.base_offset {
                    self.inner.seek(SeekFrom::Start(self.base_offset))?;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "cannot seek before stream start",
                    ));
                }
                return Ok(actual - self.base_offset);
            }
        };
        let actual = self.inner.seek(SeekFrom::Start(target))?;
        Ok(actual.saturating_sub(self.base_offset))
    }
}

fn probe_with_imagesize<R: Read + Seek>(reader: &mut R, start_pos: u64) -> Option<(u32, u32)> {
    reader.seek(SeekFrom::Start(start_pos)).ok()?;
    let sub = SubStream {
        inner: reader,
        base_offset: start_pos,
    };
    let buf_reader = BufReader::new(sub);
    let size = imagesize::reader_size(buf_reader).ok()?;
    let width = u32::try_from(size.width).ok()?;
    let height = u32::try_from(size.height).ok()?;
    if width > 0 && height > 0 {
        Some((width, height))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::write::GzEncoder;
    use flate2::Compression;

    use super::*;

    fn gzip_bytes(data: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).expect("write gzip payload");
        encoder.finish().expect("finish gzip")
    }

    fn build_isobmff_box(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let total = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(total as usize);
        out.extend_from_slice(&total.to_be_bytes());
        out.extend_from_slice(box_type);
        out.extend_from_slice(payload);
        out
    }

    fn build_isobmff_box_ext64(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let total = (16 + payload.len()) as u64;
        let mut out = Vec::with_capacity(total as usize);
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(box_type);
        out.extend_from_slice(&total.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn build_ftyp(major: &[u8; 4], compatible: &[&[u8; 4]]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(major);
        payload.extend_from_slice(&0u32.to_be_bytes());
        for brand in compatible {
            payload.extend_from_slice(*brand);
        }
        build_isobmff_box(b"ftyp", &payload)
    }

    fn build_isobmff_image(
        major: &[u8; 4],
        compatible: &[&[u8; 4]],
        width: u32,
        height: u32,
        rotation: Option<u8>,
        use_ext64_ftyp: bool,
    ) -> Vec<u8> {
        let mut ftyp_payload = Vec::new();
        ftyp_payload.extend_from_slice(major);
        ftyp_payload.extend_from_slice(&0u32.to_be_bytes());
        for brand in compatible {
            ftyp_payload.extend_from_slice(*brand);
        }
        let ftyp = if use_ext64_ftyp {
            build_isobmff_box_ext64(b"ftyp", &ftyp_payload)
        } else {
            build_isobmff_box(b"ftyp", &ftyp_payload)
        };

        let mut ispe_payload = Vec::with_capacity(12);
        ispe_payload.extend_from_slice(&0u32.to_be_bytes()); // version + flags
        ispe_payload.extend_from_slice(&width.to_be_bytes());
        ispe_payload.extend_from_slice(&height.to_be_bytes());
        let ispe = build_isobmff_box(b"ispe", &ispe_payload);

        let mut thumb_ispe_payload = Vec::with_capacity(12);
        thumb_ispe_payload.extend_from_slice(&0u32.to_be_bytes());
        thumb_ispe_payload.extend_from_slice(&160u32.to_be_bytes());
        thumb_ispe_payload.extend_from_slice(&120u32.to_be_bytes());
        let thumb_ispe = build_isobmff_box(b"ispe", &thumb_ispe_payload);

        let mut ipco_payload = Vec::new();
        ipco_payload.extend_from_slice(&thumb_ispe);
        ipco_payload.extend_from_slice(&ispe);
        if let Some(angle) = rotation {
            ipco_payload.extend_from_slice(&build_isobmff_box(b"irot", &[angle]));
        }
        let ipco = build_isobmff_box(b"ipco", &ipco_payload);
        let iprp = build_isobmff_box(b"iprp", &ipco);

        let mut meta_payload = Vec::new();
        meta_payload.extend_from_slice(&0u32.to_be_bytes()); // FullBox version + flags
        meta_payload.extend_from_slice(&iprp);
        let meta = build_isobmff_box(b"meta", &meta_payload);

        let mut out = ftyp;
        out.extend_from_slice(&meta);
        out
    }

    fn build_png_header(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(PNG_MAGIC);
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(b"IHDR");
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        out
    }

    fn build_jpeg_sof0(width: u16, height: u16) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00];
        out.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08]);
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
        out
    }

    fn build_webp_vp8x(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&22u32.to_le_bytes());
        out.extend_from_slice(b"WEBP");
        out.extend_from_slice(b"VP8X");
        out.extend_from_slice(&10u32.to_le_bytes());
        out.extend_from_slice(&[0, 0, 0, 0]);
        let wm = width - 1;
        let hm = height - 1;
        out.extend_from_slice(&[wm as u8, (wm >> 8) as u8, (wm >> 16) as u8]);
        out.extend_from_slice(&[hm as u8, (hm >> 8) as u8, (hm >> 16) as u8]);
        out
    }

    fn build_webp_vp8l(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&17u32.to_le_bytes());
        out.extend_from_slice(b"WEBP");
        out.extend_from_slice(b"VP8L");
        out.extend_from_slice(&5u32.to_le_bytes());
        out.push(0x2F);
        let dims = (width - 1) | ((height - 1) << 14);
        out.extend_from_slice(&dims.to_le_bytes());
        out
    }

    fn build_gif_header(width: u16, height: u16) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(GIF89A_MAGIC);
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.extend_from_slice(&[0, 0, 0]);
        out
    }

    fn build_bmp_v3(width: i32, height: i32) -> Vec<u8> {
        let mut out = Vec::with_capacity(54);
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&54u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&54u32.to_le_bytes());
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&24u16.to_le_bytes());
        out.resize(54, 0);
        out
    }

    fn build_bmp_core(width: u16, height: u16) -> Vec<u8> {
        let mut out = Vec::with_capacity(26);
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&26u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&26u32.to_le_bytes());
        out.extend_from_slice(&12u32.to_le_bytes());
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&24u16.to_le_bytes());
        out
    }

    fn build_tiff_le(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"II\x2A\x00");
        out.extend_from_slice(&8u32.to_le_bytes()); // IFD offset
        out.extend_from_slice(&2u16.to_le_bytes()); // entry count
        // Width tag 0x100, LONG (4)
        out.extend_from_slice(&0x0100u16.to_le_bytes());
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&width.to_le_bytes());
        // Height tag 0x101, LONG (4)
        out.extend_from_slice(&0x0101u16.to_le_bytes());
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // next IFD
        out
    }

    fn build_ico(entries: &[(u8, u8, u16)]) -> Vec<u8> {
        let count = entries.len() as u16;
        let mut offset = 6u32 + (entries.len() as u32) * 16;
        let mut out = Vec::new();
        out.extend_from_slice(&[0x00, 0x00, 0x01, 0x00]);
        out.extend_from_slice(&count.to_le_bytes());
        for &(w, h, bpp) in entries {
            out.push(w);
            out.push(h);
            out.push(0); // color count
            out.push(0); // reserved
            out.extend_from_slice(&1u16.to_le_bytes()); // planes
            out.extend_from_slice(&bpp.to_le_bytes()); // bpp
            out.extend_from_slice(&100u32.to_le_bytes()); // bytes_in_res
            out.extend_from_slice(&offset.to_le_bytes());
            offset += 100;
        }
        out
    }

    #[test]
    fn image_format_catalog_roles_extensions_and_matrix_counts() {
        assert_eq!(ImageFormat::ALL.len(), 10);
        assert_eq!(ImageFormat::CORE_TWO_WAY.len(), 8);
        assert_eq!(ImageFormat::INPUT_ONLY.len(), 2);

        for fmt in ImageFormat::CORE_TWO_WAY {
            assert_eq!(fmt.role(), FormatRole::TwoWay);
            assert!(fmt.is_output_supported());
        }
        for fmt in ImageFormat::INPUT_ONLY {
            assert_eq!(fmt.role(), FormatRole::InputOnly);
            assert!(!fmt.is_output_supported());
        }

        assert_eq!(ImageFormat::from_extension(".JPEG"), Some(ImageFormat::Jpg));
        assert_eq!(ImageFormat::from_extension("jfif"), Some(ImageFormat::Jpg));
        assert_eq!(ImageFormat::from_extension("tif"), Some(ImageFormat::Tiff));
        assert_eq!(ImageFormat::from_extension("dib"), Some(ImageFormat::Bmp));
        assert_eq!(ImageFormat::from_extension("heif"), Some(ImageFormat::Heic));
        assert_eq!(ImageFormat::from_extension("svgz"), Some(ImageFormat::Svg));
        assert_eq!(ImageFormat::from_extension("unknown"), None);

        assert!(ImageFormat::Jpg.supports_lossy_quality());
        assert!(ImageFormat::Avif.supports_lossy_quality());
        assert!(!ImageFormat::Png.supports_lossy_quality());
        assert!(!ImageFormat::Webp.supports_lossy_quality());

        assert!(!ImageFormat::Jpg.supports_alpha());
        assert!(ImageFormat::Png.supports_alpha());
        assert!(ImageFormat::Bmp.supports_alpha());

        assert_eq!(ImageFormat::Heic.default_target(), ImageFormat::Jpg);
        assert_eq!(ImageFormat::Svg.default_target(), ImageFormat::Png);
        assert_eq!(ImageFormat::Png.default_target(), ImageFormat::Webp);
        assert_eq!(ImageFormat::Jpg.default_target(), ImageFormat::Webp);
        assert_eq!(ImageFormat::Bmp.default_target(), ImageFormat::Png);

        let matrix = ImageCapabilityMatrix::default();
        assert_eq!(matrix.formats.len(), 10);
        assert_eq!(matrix.pairs.len(), 72);

        for fmt in ImageFormat::ALL {
            assert!(!matrix.is_pair_supported(fmt, fmt));
            let targets = matrix.get_supported_targets(fmt);
            assert!(!targets.contains(&fmt));
            for input_only in ImageFormat::INPUT_ONLY {
                assert!(!targets.contains(&input_only));
                assert!(!matrix.is_pair_supported(fmt, input_only));
            }
            assert_eq!(targets, ImageCapabilityMatrix::supported_targets_for(fmt));
        }

        let jpg_pair = matrix
            .pairs
            .iter()
            .find(|p| p.source_format == ImageFormat::Png && p.target_format == ImageFormat::Jpg)
            .expect("PNG -> JPG pair");
        let jpg_ids: Vec<&str> = jpg_pair
            .configurable_options
            .iter()
            .map(|o| o.id.as_str())
            .collect();
        assert_eq!(jpg_ids, vec!["quality", "background", "resize", "stripMetadata"]);
        assert_eq!(jpg_pair.configurable_options[0].default_value, "85");

        let avif_pair = matrix
            .pairs
            .iter()
            .find(|p| p.source_format == ImageFormat::Png && p.target_format == ImageFormat::Avif)
            .expect("PNG -> AVIF pair");
        assert_eq!(avif_pair.configurable_options[0].default_value, "80");

        let ico_pair = matrix
            .pairs
            .iter()
            .find(|p| p.source_format == ImageFormat::Svg && p.target_format == ImageFormat::Ico)
            .expect("SVG -> ICO pair");
        assert!(ico_pair
            .configurable_options
            .iter()
            .any(|o| o.id == "icoPreset"));
    }

    #[test]
    fn detects_all_image_formats_ignoring_misnamed_extensions() {
        let png = build_png_header(120, 80);
        assert_eq!(
            detect_image_format_from_bytes(&png, Some("avatar.jpeg")),
            Some(ImageFormat::Png)
        );

        let jpg = build_jpeg_sof0(640, 480);
        assert_eq!(
            detect_image_format_from_bytes(&jpg, Some("image.png")),
            Some(ImageFormat::Jpg)
        );

        let webp = build_webp_vp8x(300, 200);
        assert_eq!(
            detect_image_format_from_bytes(&webp, Some("photo.jpg")),
            Some(ImageFormat::Webp)
        );

        let gif = build_gif_header(32, 32);
        assert_eq!(
            detect_image_format_from_bytes(&gif, Some("anim.bmp")),
            Some(ImageFormat::Gif)
        );

        let bmp_v3 = build_bmp_v3(64, 48);
        assert_eq!(
            detect_image_format_from_bytes(&bmp_v3, Some("pic.txt")),
            Some(ImageFormat::Bmp)
        );
        let bmp_top_down = build_bmp_v3(64, -48);
        assert_eq!(
            detect_image_format_from_bytes(&bmp_top_down, None),
            Some(ImageFormat::Bmp)
        );
        let bmp_core = build_bmp_core(16, 16);
        assert_eq!(
            detect_image_format_from_bytes(&bmp_core, None),
            Some(ImageFormat::Bmp)
        );

        // Plain text starting with "BM" must never be misclassified as BMP.
        assert_eq!(
            detect_image_format_from_bytes(
                b"BM: This is just a plain text memo about benchmarks.",
                Some("fake.bmp")
            ),
            None
        );

        let tiff_le = build_tiff_le(800, 600);
        assert_eq!(
            detect_image_format_from_bytes(&tiff_le, Some("scan.jpg")),
            Some(ImageFormat::Tiff)
        );
        let tiff_be = b"MM\x00\x2A\x00\x00\x00\x08";
        assert_eq!(
            detect_image_format_from_bytes(tiff_be, None),
            Some(ImageFormat::Tiff)
        );
        let bigtiff_le = b"II\x2B\x00\x08\x00\x00\x00\x10\x00\x00\x00\x00\x00\x00\x00";
        assert_eq!(
            detect_image_format_from_bytes(bigtiff_le, None),
            Some(ImageFormat::Tiff)
        );
        let bigtiff_be = b"MM\x00\x2B\x00\x08\x00\x00\x00\x00\x00\x00\x00\x00\x00\x10";
        assert_eq!(
            detect_image_format_from_bytes(bigtiff_be, None),
            Some(ImageFormat::Tiff)
        );

        // ICO accepted; CUR and malformed ICO rejected.
        let ico = build_ico(&[(16, 16, 32), (0, 0, 32)]);
        assert_eq!(
            detect_image_format_from_bytes(&ico, Some("favicon.png")),
            Some(ImageFormat::Ico)
        );
        let mut cur = ico.clone();
        cur[2] = 0x02;
        assert_eq!(detect_image_format_from_bytes(&cur, Some("arrow.cur")), None);
        let mut zero_ico = ico.clone();
        zero_ico[4] = 0;
        zero_ico[5] = 0;
        assert_eq!(detect_image_format_from_bytes(&zero_ico, None), None);
        let mut bad_offset_ico = ico;
        bad_offset_ico[18..22].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(detect_image_format_from_bytes(&bad_offset_ico, None), None);
    }

    #[test]
    fn detects_isobmff_avif_heic_and_rejects_mp4() {
        assert_eq!(
            detect_image_format_from_bytes(&build_ftyp(b"avif", &[b"mif1"]), Some("banner.png")),
            Some(ImageFormat::Avif)
        );
        assert_eq!(
            detect_image_format_from_bytes(&build_ftyp(b"avis", &[b"msf1"]), None),
            Some(ImageFormat::Avif)
        );
        assert_eq!(
            detect_image_format_from_bytes(&build_ftyp(b"heic", &[b"mif1"]), Some("photo.jpg")),
            Some(ImageFormat::Heic)
        );
        assert_eq!(
            detect_image_format_from_bytes(&build_ftyp(b"heix", &[]), None),
            Some(ImageFormat::Heic)
        );
        assert_eq!(
            detect_image_format_from_bytes(&build_ftyp(b"hevc", &[]), None),
            Some(ImageFormat::Heic)
        );
        assert_eq!(
            detect_image_format_from_bytes(&build_ftyp(b"hevx", &[]), None),
            Some(ImageFormat::Heic)
        );

        // Compatible brand scan distinguishes mif1-wrapped AVIF vs HEIC.
        assert_eq!(
            detect_image_format_from_bytes(&build_ftyp(b"mif1", &[b"miaf", b"avif"]), None),
            Some(ImageFormat::Avif)
        );
        assert_eq!(
            detect_image_format_from_bytes(&build_ftyp(b"mif1", &[b"miaf", b"heic"]), None),
            Some(ImageFormat::Heic)
        );
        assert_eq!(
            detect_image_format_from_bytes(&build_ftyp(b"mif1", &[]), None),
            Some(ImageFormat::Heic)
        );
        assert_eq!(
            detect_image_format_from_bytes(&build_ftyp(b"msf1", &[]), None),
            Some(ImageFormat::Heic)
        );

        // Extended 64-bit ftyp box.
        let ext64 = build_isobmff_image(b"mif1", &[b"avif"], 512, 256, None, true);
        assert_eq!(
            detect_image_format_from_bytes(&ext64, Some("ext.bin")),
            Some(ImageFormat::Avif)
        );

        // Video containers must not be detected as images.
        assert_eq!(
            detect_image_format_from_bytes(&build_ftyp(b"isom", &[b"mp42"]), Some("clip.mp4")),
            None
        );
        assert_eq!(
            detect_image_format_from_bytes(&build_ftyp(b"mp42", &[b"isom"]), None),
            None
        );
    }

    #[test]
    fn detects_svg_svgz_and_rejects_html_and_prose() {
        let svg_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<!-- vector comment -->
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M0 0h24v24H0z"/></svg>"#;
        assert_eq!(
            detect_image_format_from_bytes(svg_xml, Some("icon.txt")),
            Some(ImageFormat::Svg)
        );

        // UTF-16LE BOM SVG.
        let mut utf16 = vec![0xFF, 0xFE];
        for unit in r#"<svg width="64" height="32"></svg>"#.encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(
            detect_image_format_from_bytes(&utf16, None),
            Some(ImageFormat::Svg)
        );

        // Gzipped .svgz
        let svgz = gzip_bytes(svg_xml);
        assert_eq!(
            detect_image_format_from_bytes(&svgz, Some("logo.bin")),
            Some(ImageFormat::Svg)
        );

        // HTML with inline SVG must be rejected.
        assert_eq!(
            detect_image_format_from_bytes(
                b"<!DOCTYPE html><html><body><svg width='10' height='10'></svg></body></html>",
                Some("page.svg")
            ),
            None
        );
        assert_eq!(
            detect_image_format_from_bytes(b"<div><svg></svg></div>", None),
            None
        );
        assert_eq!(
            detect_image_format_from_bytes(b"hello <svg width='10' height='10'></svg>", None),
            None
        );

        let gzipped_html = gzip_bytes(b"<!DOCTYPE html><html><svg></svg></html>");
        assert_eq!(
            detect_image_format_from_bytes(&gzipped_html, Some("fake.svgz")),
            None
        );
    }

    #[test]
    fn probes_dimensions_across_all_formats_and_preserves_stream_position() {
        let cases = vec![
            (build_png_header(1920, 1080), ImageFormat::Png, Some(1920), Some(1080)),
            (build_jpeg_sof0(1280, 720), ImageFormat::Jpg, Some(1280), Some(720)),
            (build_webp_vp8x(640, 480), ImageFormat::Webp, Some(640), Some(480)),
            (build_webp_vp8l(320, 240), ImageFormat::Webp, Some(320), Some(240)),
            (build_gif_header(128, 96), ImageFormat::Gif, Some(128), Some(96)),
            (build_bmp_v3(400, 300), ImageFormat::Bmp, Some(400), Some(300)),
            (build_bmp_v3(400, -300), ImageFormat::Bmp, Some(400), Some(300)),
            (build_bmp_core(64, 32), ImageFormat::Bmp, Some(64), Some(32)),
            (build_tiff_le(1024, 768), ImageFormat::Tiff, Some(1024), Some(768)),
            (
                build_ico(&[(16, 16, 32), (48, 48, 32), (0, 0, 32)]),
                ImageFormat::Ico,
                Some(256),
                Some(256),
            ),
            (
                build_isobmff_image(b"mif1", &[b"heic"], 4032, 3024, Some(1), false),
                ImageFormat::Heic,
                Some(3024),
                Some(4032),
            ),
            (
                build_isobmff_image(b"avif", &[b"mif1"], 1600, 900, None, true),
                ImageFormat::Avif,
                Some(1600),
                Some(900),
            ),
        ];

        for (bytes, expected_fmt, expected_w, expected_h) in cases {
            let meta = probe_image_header_from_bytes(&bytes, None).expect("probe header");
            assert_eq!(meta.format, expected_fmt);
            assert_eq!(meta.width, expected_w, "width mismatch for {expected_fmt}");
            assert_eq!(meta.height, expected_h, "height mismatch for {expected_fmt}");

            // Ensure non-zero starting stream position works and is restored.
            let mut prefixed = vec![0xAA; 17];
            prefixed.extend_from_slice(&bytes);
            let mut cursor = Cursor::new(prefixed);
            cursor.seek(SeekFrom::Start(17)).expect("seek to start");
            let offset_meta = probe_image_header(&mut cursor, None).expect("offset probe");
            assert_eq!(offset_meta, meta);
            assert_eq!(cursor.stream_position().expect("stream pos"), 17);
        }

        // SVG dimension resolution cases.
        let svg_px = br#"<svg width="200px" height="100px" viewBox="0 0 10 10"></svg>"#;
        assert_eq!(
            probe_image_header_from_bytes(svg_px, None),
            Some(ImageHeaderMetadata {
                format: ImageFormat::Svg,
                width: Some(200),
                height: Some(100),
            })
        );

        let svg_in = br#"<svg width="2in" height="1in"></svg>"#;
        assert_eq!(
            probe_image_header_from_bytes(svg_in, None),
            Some(ImageHeaderMetadata {
                format: ImageFormat::Svg,
                width: Some(192),
                height: Some(96),
            })
        );

        let svg_percent_vb = br#"<svg width="100%" height="100%" viewBox="0 0 512 256"></svg>"#;
        assert_eq!(
            probe_image_header_from_bytes(svg_percent_vb, None),
            Some(ImageHeaderMetadata {
                format: ImageFormat::Svg,
                width: Some(512),
                height: Some(256),
            })
        );

        let svg_one_axis = br#"<svg width="400" viewBox="0 0 200 100"></svg>"#;
        assert_eq!(
            probe_image_header_from_bytes(svg_one_axis, None),
            Some(ImageHeaderMetadata {
                format: ImageFormat::Svg,
                width: Some(400),
                height: Some(200),
            })
        );

        let svgz_vb = gzip_bytes(br#"<svg viewBox="0 0 120 60"></svg>"#);
        assert_eq!(
            probe_image_header_from_bytes(&svgz_vb, Some("vector.svgz")),
            Some(ImageHeaderMetadata {
                format: ImageFormat::Svg,
                width: Some(120),
                height: Some(60),
            })
        );

        let svg_no_dims = br#"<svg xmlns="http://www.w3.org/2000/svg"></svg>"#;
        assert_eq!(
            probe_image_header_from_bytes(svg_no_dims, None),
            Some(ImageHeaderMetadata {
                format: ImageFormat::Svg,
                width: None,
                height: None,
            })
        );
    }
}
