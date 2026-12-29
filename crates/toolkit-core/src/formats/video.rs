use std::fmt;
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{ConversionOptionSpec, EngineTier, FormatRole};

const VIDEO_PREFIX_PROBE_BYTES: usize = 8192;
const TS_SCAN_WINDOW_BYTES: usize = 4096;
const TS_PACKET_SIZE: usize = 188;
const M2TS_PACKET_SIZE: usize = 192;
const TS_MIN_CONSECUTIVE_PACKETS: usize = 5;
const MAX_FTYP_BYTES: usize = 64 * 1024;
const MAX_EBML_PROBE_BYTES: usize = 4096;
const MAX_EBML_HEADER_ELEMENTS: usize = 64;
const MAX_EBML_TOP_ELEMENTS: usize = 128;
const MAX_EBML_SCAN_BYTES: u64 = 512 * 1024;
const MAX_ISOBMFF_BOXES: usize = 1024;
const MAX_STTS_ENTRIES: usize = 65_536;
const MAX_RIFF_CHUNKS: usize = 256;
const MAX_GIF_BLOCKS: usize = 100_000;
const MAX_FLV_HEADER_OFFSET: u64 = 1024;
const MAX_FLV_PROBE_TAGS: usize = 64;
const MAX_FLV_PROBE_BYTES: u64 = 256 * 1024;
const MAX_FLV_METADATA_BYTES: usize = 64 * 1024;
const MAX_FLV_VIDEO_TAG_READ_BYTES: usize = 8 * 1024;
const MAX_TS_SCAN_BYTES: usize = 256 * 1024;
const MAX_TS_PES_SPS_BYTES: usize = 4 * 1024;
const MAX_H264_RBSP_BYTES: usize = 1024;
const PTS_MOD_33: u64 = 1u64 << 33;

const IMAGE_ISOBMFF_BRANDS: &[&[u8; 4]] = &[
    b"avif", b"avis", b"avio", b"MA1A", b"MA1B", b"heic", b"heix", b"hevc", b"hevx", b"heis",
    b"hevs", b"heim", b"hevm", b"mif1", b"msf1", b"mif2", b"miaf",
];

const AUDIO_ONLY_ISOBMFF_BRANDS: &[&[u8; 4]] = &[
    b"M4A ", b"m4a ", b"M4B ", b"m4b ", b"M4R ", b"m4r ", b"M4P ", b"F4A ", b"F4B ",
];

const GENERIC_MP4_BRANDS: &[&[u8; 4]] = &[
    b"isom", b"iso2", b"iso3", b"iso4", b"iso5", b"iso6", b"mp41", b"mp42", b"avc1", b"hvc1",
    b"hev1", b"M4V ", b"m4v ", b"dash", b"mp71", b"MSNV", b"XAVC", b"mmp4", b"av01", b"vp09",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoFormat {
    Mp4,
    Mkv,
    Webm,
    Mov,
    Avi,
    Gif,
    Ts,
    Flv,
    #[serde(rename = "3gp")]
    ThreeGp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoFormatInfo {
    pub id: VideoFormat,
    pub code: String,
    pub display_name: String,
    pub role: FormatRole,
    pub primary_extension: String,
    pub extensions: Vec<String>,
    pub is_output_supported: bool,
    pub supports_audio: bool,
    pub supports_stream_copy: bool,
    pub default_target: VideoFormat,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoConversionPair {
    pub source_format: VideoFormat,
    pub target_format: VideoFormat,
    pub source_role: FormatRole,
    pub engine_tier: EngineTier,
    pub configurable_options: Vec<ConversionOptionSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoCapabilityMatrix {
    pub formats: Vec<VideoFormatInfo>,
    pub pairs: Vec<VideoConversionPair>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodecId {
    H264,
    Hevc,
    Vp9,
    Vp8,
    Av1,
    Mjpeg,
    RawVideo,
    Gif,
    Other(String),
}

impl VideoCodecId {
    pub fn label(&self) -> &str {
        match self {
            VideoCodecId::H264 => "H.264",
            VideoCodecId::Hevc => "HEVC",
            VideoCodecId::Vp9 => "VP9",
            VideoCodecId::Vp8 => "VP8",
            VideoCodecId::Av1 => "AV1",
            VideoCodecId::Mjpeg => "MJPEG",
            VideoCodecId::RawVideo => "Raw Video",
            VideoCodecId::Gif => "GIF",
            VideoCodecId::Other(name) => name.as_str(),
        }
    }
}

impl fmt::Display for VideoCodecId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodecSummary {
    Aac,
    Opus,
    Mp3,
    Vorbis,
    Flac,
    Alac,
    Pcm,
    Adpcm,
    Other(String),
}

impl AudioCodecSummary {
    pub fn label(&self) -> &str {
        match self {
            AudioCodecSummary::Aac => "AAC",
            AudioCodecSummary::Opus => "Opus",
            AudioCodecSummary::Mp3 => "MP3",
            AudioCodecSummary::Vorbis => "Vorbis",
            AudioCodecSummary::Flac => "FLAC",
            AudioCodecSummary::Alac => "ALAC",
            AudioCodecSummary::Pcm => "PCM",
            AudioCodecSummary::Adpcm => "ADPCM",
            AudioCodecSummary::Other(name) => name.as_str(),
        }
    }
}

impl fmt::Display for AudioCodecSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoHeaderMetadata {
    pub format: VideoFormat,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub coded_width: Option<u32>,
    pub coded_height: Option<u32>,
    pub rotation_degrees: u16,
    pub duration_ms: Option<u64>,
    pub fps: Option<f64>,
    pub frame_count: Option<u64>,
    pub video_codec: Option<VideoCodecId>,
    pub audio_codec: Option<AudioCodecSummary>,
    pub has_video_track: bool,
    pub has_audio_track: bool,
}

impl VideoHeaderMetadata {
    fn empty(format: VideoFormat) -> Self {
        Self {
            format,
            width: None,
            height: None,
            coded_width: None,
            coded_height: None,
            rotation_degrees: 0,
            duration_ms: None,
            fps: None,
            frame_count: None,
            video_codec: None,
            audio_codec: None,
            has_video_track: false,
            has_audio_track: false,
        }
    }

    fn apply_coded_dimensions(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.coded_width = Some(width);
        self.coded_height = Some(height);
        self.update_display_dimensions();
    }

    fn update_display_dimensions(&mut self) {
        let (Some(cw), Some(ch)) = (self.coded_width, self.coded_height) else {
            return;
        };
        if self.rotation_degrees == 90 || self.rotation_degrees == 270 {
            self.width = Some(ch);
            self.height = Some(cw);
        } else {
            self.width = Some(cw);
            self.height = Some(ch);
        }
    }
}

impl fmt::Display for VideoFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl VideoFormat {
    pub const ALL: [VideoFormat; 9] = [
        VideoFormat::Mp4,
        VideoFormat::Mkv,
        VideoFormat::Webm,
        VideoFormat::Mov,
        VideoFormat::Avi,
        VideoFormat::Gif,
        VideoFormat::Ts,
        VideoFormat::Flv,
        VideoFormat::ThreeGp,
    ];

    pub const CORE_TWO_WAY: [VideoFormat; 6] = [
        VideoFormat::Mp4,
        VideoFormat::Mkv,
        VideoFormat::Webm,
        VideoFormat::Mov,
        VideoFormat::Avi,
        VideoFormat::Gif,
    ];

    pub const INPUT_ONLY: [VideoFormat; 3] = [
        VideoFormat::Ts,
        VideoFormat::Flv,
        VideoFormat::ThreeGp,
    ];

    pub const fn role(self) -> FormatRole {
        match self {
            VideoFormat::Mp4
            | VideoFormat::Mkv
            | VideoFormat::Webm
            | VideoFormat::Mov
            | VideoFormat::Avi
            | VideoFormat::Gif => FormatRole::TwoWay,
            VideoFormat::Ts | VideoFormat::Flv | VideoFormat::ThreeGp => FormatRole::InputOnly,
        }
    }

    pub const fn is_output_supported(self) -> bool {
        matches!(self.role(), FormatRole::TwoWay)
    }

    pub const fn code(self) -> &'static str {
        match self {
            VideoFormat::Mp4 => "MP4",
            VideoFormat::Mkv => "MKV",
            VideoFormat::Webm => "WEBM",
            VideoFormat::Mov => "MOV",
            VideoFormat::Avi => "AVI",
            VideoFormat::Gif => "GIF",
            VideoFormat::Ts => "TS",
            VideoFormat::Flv => "FLV",
            VideoFormat::ThreeGp => "3GP",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            VideoFormat::Mp4 => "MPEG-4 Video Container",
            VideoFormat::Mkv => "Matroska Multimedia Container",
            VideoFormat::Webm => "WebM Open Web Media",
            VideoFormat::Mov => "Apple QuickTime Movie",
            VideoFormat::Avi => "Audio Video Interleave",
            VideoFormat::Gif => "Animated GIF (GIF89a)",
            VideoFormat::Ts => "MPEG Transport Stream / AVCHD",
            VideoFormat::Flv => "Flash Video / RTMP Recording",
            VideoFormat::ThreeGp => "3GPP Mobile Video",
        }
    }

    pub const fn primary_extension(self) -> &'static str {
        match self {
            VideoFormat::Mp4 => "mp4",
            VideoFormat::Mkv => "mkv",
            VideoFormat::Webm => "webm",
            VideoFormat::Mov => "mov",
            VideoFormat::Avi => "avi",
            VideoFormat::Gif => "gif",
            VideoFormat::Ts => "ts",
            VideoFormat::Flv => "flv",
            VideoFormat::ThreeGp => "3gp",
        }
    }

    pub const fn extensions(self) -> &'static [&'static str] {
        match self {
            VideoFormat::Mp4 => &["mp4", "m4v"],
            VideoFormat::Mkv => &["mkv"],
            VideoFormat::Webm => &["webm"],
            VideoFormat::Mov => &["mov", "qt"],
            VideoFormat::Avi => &["avi"],
            VideoFormat::Gif => &["gif"],
            VideoFormat::Ts => &["ts", "mts", "m2ts"],
            VideoFormat::Flv => &["flv", "f4v"],
            VideoFormat::ThreeGp => &["3gp", "3g2"],
        }
    }

    pub fn from_extension(ext: &str) -> Option<Self> {
        let normalized = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        match normalized.as_str() {
            "mp4" | "m4v" => Some(VideoFormat::Mp4),
            "mkv" => Some(VideoFormat::Mkv),
            "webm" => Some(VideoFormat::Webm),
            "mov" | "qt" => Some(VideoFormat::Mov),
            "avi" => Some(VideoFormat::Avi),
            "gif" => Some(VideoFormat::Gif),
            "ts" | "mts" | "m2ts" => Some(VideoFormat::Ts),
            "flv" | "f4v" => Some(VideoFormat::Flv),
            "3gp" | "3g2" => Some(VideoFormat::ThreeGp),
            _ => None,
        }
    }

    pub const fn supports_audio(self) -> bool {
        !matches!(self, VideoFormat::Gif)
    }

    pub const fn supports_stream_copy(self) -> bool {
        matches!(
            self,
            VideoFormat::Mp4
                | VideoFormat::Mkv
                | VideoFormat::Webm
                | VideoFormat::Mov
                | VideoFormat::Ts
                | VideoFormat::Flv
                | VideoFormat::ThreeGp
        )
    }

    pub const fn default_target(self) -> VideoFormat {
        match self {
            VideoFormat::Mp4 => VideoFormat::Webm,
            VideoFormat::Mkv
            | VideoFormat::Webm
            | VideoFormat::Mov
            | VideoFormat::Avi
            | VideoFormat::Gif
            | VideoFormat::Ts
            | VideoFormat::Flv
            | VideoFormat::ThreeGp => VideoFormat::Mp4,
        }
    }

    pub fn info(self) -> VideoFormatInfo {
        VideoFormatInfo {
            id: self,
            code: self.code().to_string(),
            display_name: self.display_name().to_string(),
            role: self.role(),
            primary_extension: self.primary_extension().to_string(),
            extensions: self.extensions().iter().map(|ext| (*ext).to_string()).collect(),
            is_output_supported: self.is_output_supported(),
            supports_audio: self.supports_audio(),
            supports_stream_copy: self.supports_stream_copy(),
            default_target: self.default_target(),
        }
    }
}

impl Default for VideoCapabilityMatrix {
    fn default() -> Self {
        let formats: Vec<VideoFormatInfo> = VideoFormat::ALL
            .into_iter()
            .map(VideoFormat::info)
            .collect();
        let mut pairs = Vec::with_capacity(
            VideoFormat::CORE_TWO_WAY.len() * (VideoFormat::CORE_TWO_WAY.len() - 1)
                + VideoFormat::INPUT_ONLY.len() * VideoFormat::CORE_TWO_WAY.len(),
        );

        for source in VideoFormat::ALL {
            for target in VideoFormat::CORE_TWO_WAY {
                if source == target {
                    continue;
                }
                pairs.push(VideoConversionPair {
                    source_format: source,
                    target_format: target,
                    source_role: source.role(),
                    engine_tier: EngineTier::Embedded,
                    configurable_options: default_options_for_video_target(target),
                });
            }
        }

        Self { formats, pairs }
    }
}

impl VideoCapabilityMatrix {
    pub fn supported_targets_for(source: VideoFormat) -> Vec<VideoFormat> {
        VideoFormat::CORE_TWO_WAY
            .into_iter()
            .filter(|&target| target != source)
            .collect()
    }

    pub fn get_supported_targets(&self, source: VideoFormat) -> Vec<VideoFormat> {
        self.pairs
            .iter()
            .filter(|pair| pair.source_format == source)
            .map(|pair| pair.target_format)
            .collect()
    }

    pub fn is_pair_supported(&self, source: VideoFormat, target: VideoFormat) -> bool {
        if source == target || !target.is_output_supported() {
            return false;
        }
        self.pairs
            .iter()
            .any(|pair| pair.source_format == source && pair.target_format == target)
    }
}

fn default_options_for_video_target(target: VideoFormat) -> Vec<ConversionOptionSpec> {
    let mut options = vec![
        ConversionOptionSpec {
            id: "quality".to_string(),
            label: "Quality / Mode".to_string(),
            kind: "select".to_string(),
            default_value: "auto".to_string(),
            allowed_values: vec![
                "auto".to_string(),
                "high".to_string(),
                "balanced".to_string(),
                "compact".to_string(),
            ],
        },
        ConversionOptionSpec {
            id: "resolution".to_string(),
            label: "Resolution".to_string(),
            kind: "select".to_string(),
            default_value: "original".to_string(),
            allowed_values: vec![
                "original".to_string(),
                "1080p".to_string(),
                "720p".to_string(),
                "480p".to_string(),
                "360p".to_string(),
            ],
        },
        ConversionOptionSpec {
            id: "fps".to_string(),
            label: "Frame rate".to_string(),
            kind: "select".to_string(),
            default_value: "original".to_string(),
            allowed_values: vec![
                "original".to_string(),
                "60".to_string(),
                "30".to_string(),
                "24".to_string(),
                "15".to_string(),
                "10".to_string(),
            ],
        },
        ConversionOptionSpec {
            id: "trim".to_string(),
            label: "Trim clip".to_string(),
            kind: "range".to_string(),
            default_value: String::new(),
            allowed_values: Vec::new(),
        },
    ];

    if target.supports_audio() {
        options.push(ConversionOptionSpec {
            id: "muteAudio".to_string(),
            label: "Remove audio".to_string(),
            kind: "boolean".to_string(),
            default_value: "false".to_string(),
            allowed_values: vec!["true".to_string(), "false".to_string()],
        });
    }

    if target == VideoFormat::Gif {
        options.push(ConversionOptionSpec {
            id: "gifLoop".to_string(),
            label: "Loop GIF".to_string(),
            kind: "boolean".to_string(),
            default_value: "true".to_string(),
            allowed_values: vec!["true".to_string(), "false".to_string()],
        });
    }

    options.push(ConversionOptionSpec {
        id: "stripMetadata".to_string(),
        label: "Strip metadata & GPS".to_string(),
        kind: "boolean".to_string(),
        default_value: "true".to_string(),
        allowed_values: vec!["true".to_string(), "false".to_string()],
    });

    options
}

#[derive(Debug, Clone, Copy)]
struct DetectedVideo {
    format: VideoFormat,
    payload_pos: u64,
    stream_end: u64,
    is_isobmff: bool,
    ts_offset: u64,
    ts_packet_size: usize,
}

pub fn detect_video_format_from_path(path: &Path) -> Option<VideoFormat> {
    let mut file = File::open(path).ok()?;
    let filename = path.file_name().and_then(|name| name.to_str());
    detect_video_format(&mut file, filename)
}

pub fn detect_video_format_from_bytes(
    bytes: &[u8],
    filename_hint: Option<&str>,
) -> Option<VideoFormat> {
    let mut cursor = Cursor::new(bytes);
    detect_video_format(&mut cursor, filename_hint)
}

pub fn detect_video_format<R: Read + Seek>(
    reader: &mut R,
    _filename_hint: Option<&str>,
) -> Option<VideoFormat> {
    let start_pos = reader.stream_position().ok()?;
    let result = detect_video_format_inner(reader, start_pos).map(|detected| detected.format);
    let _ = reader.seek(SeekFrom::Start(start_pos));
    result
}

pub fn probe_video_header_from_path(path: &Path) -> Option<VideoHeaderMetadata> {
    let file = File::open(path).ok()?;
    let filename = path.file_name().and_then(|name| name.to_str());
    probe_video_header_from_file(file, filename)
}

pub fn probe_video_header_from_file(
    mut file: File,
    filename_hint: Option<&str>,
) -> Option<VideoHeaderMetadata> {
    probe_video_header(&mut file, filename_hint)
}

pub fn probe_video_header_from_bytes(
    bytes: &[u8],
    filename_hint: Option<&str>,
) -> Option<VideoHeaderMetadata> {
    let mut cursor = Cursor::new(bytes);
    probe_video_header(&mut cursor, filename_hint)
}

pub fn probe_video_header<R: Read + Seek>(
    reader: &mut R,
    _filename_hint: Option<&str>,
) -> Option<VideoHeaderMetadata> {
    let start_pos = reader.stream_position().ok()?;
    let detected = detect_video_format_inner(reader, start_pos);
    let meta = detected.map(|info| match info.format {
        VideoFormat::Mp4 | VideoFormat::Mov | VideoFormat::ThreeGp => {
            probe_isobmff_header(reader, info)
        }
        VideoFormat::Flv if info.is_isobmff => probe_isobmff_header(reader, info),
        VideoFormat::Flv => probe_flv_header(reader, info),
        VideoFormat::Mkv | VideoFormat::Webm => probe_ebml_header(reader, info),
        VideoFormat::Avi => probe_avi_header(reader, info),
        VideoFormat::Gif => probe_gif_header(reader, info),
        VideoFormat::Ts => probe_ts_header(reader, info),
    });
    let _ = reader.seek(SeekFrom::Start(start_pos));
    meta
}

fn detect_video_format_inner<R: Read + Seek>(
    reader: &mut R,
    start_pos: u64,
) -> Option<DetectedVideo> {
    let stream_end = reader.seek(SeekFrom::End(0)).ok()?;
    if stream_end <= start_pos {
        return None;
    }

    reader.seek(SeekFrom::Start(start_pos)).ok()?;
    let mut prefix = vec![0u8; VIDEO_PREFIX_PROBE_BYTES];
    let bytes_read = read_up_to(reader, &mut prefix).ok()?;
    prefix.truncate(bytes_read);
    if prefix.is_empty() {
        return None;
    }

    if is_gif_header(&prefix) {
        return Some(DetectedVideo {
            format: VideoFormat::Gif,
            payload_pos: start_pos,
            stream_end,
            is_isobmff: false,
            ts_offset: 0,
            ts_packet_size: 0,
        });
    }

    if is_avi_header(&prefix) {
        return Some(DetectedVideo {
            format: VideoFormat::Avi,
            payload_pos: start_pos,
            stream_end,
            is_isobmff: false,
            ts_offset: 0,
            ts_packet_size: 0,
        });
    }

    if is_flv_header(reader, start_pos, stream_end, &prefix) {
        return Some(DetectedVideo {
            format: VideoFormat::Flv,
            payload_pos: start_pos,
            stream_end,
            is_isobmff: false,
            ts_offset: 0,
            ts_packet_size: 0,
        });
    }

    if prefix.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        let format = detect_ebml_format(reader, start_pos, stream_end)?;
        return Some(DetectedVideo {
            format,
            payload_pos: start_pos,
            stream_end,
            is_isobmff: false,
            ts_offset: 0,
            ts_packet_size: 0,
        });
    }

    if let Some(format) = detect_isobmff_video_format(reader, start_pos, stream_end, &prefix) {
        return Some(DetectedVideo {
            format,
            payload_pos: start_pos,
            stream_end,
            is_isobmff: true,
            ts_offset: 0,
            ts_packet_size: 0,
        });
    }

    let total_len = stream_end.saturating_sub(start_pos);
    if let Some((offset, packet_size)) = detect_mpeg_ts_sync(&prefix, total_len) {
        return Some(DetectedVideo {
            format: VideoFormat::Ts,
            payload_pos: start_pos,
            stream_end,
            is_isobmff: false,
            ts_offset: start_pos.saturating_add(offset as u64),
            ts_packet_size: packet_size,
        });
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

fn scale_to_ms(units: u64, units_per_second: u64) -> u64 {
    if units_per_second == 0 {
        return 0;
    }
    let ms = (units as u128).saturating_mul(1000) / (units_per_second as u128);
    ms.min(u64::MAX as u128) as u64
}

fn is_gif_header(prefix: &[u8]) -> bool {
    if prefix.len() < 13 {
        return false;
    }
    if &prefix[0..6] != b"GIF87a" && &prefix[0..6] != b"GIF89a" {
        return false;
    }
    let width = u16::from_le_bytes([prefix[6], prefix[7]]);
    let height = u16::from_le_bytes([prefix[8], prefix[9]]);
    width > 0 && height > 0
}

fn is_avi_header(prefix: &[u8]) -> bool {
    prefix.len() >= 12
        && &prefix[0..4] == b"RIFF"
        && (&prefix[8..12] == b"AVI " || &prefix[8..12] == b"AVIX")
}

fn is_flv_header<R: Read + Seek>(
    reader: &mut R,
    start_pos: u64,
    stream_end: u64,
    prefix: &[u8],
) -> bool {
    if prefix.len() < 13 || &prefix[0..4] != b"FLV\x01" {
        return false;
    }
    let flags = prefix[4];
    if (flags & 0xFA) != 0 {
        return false;
    }
    let data_offset = u32::from_be_bytes([prefix[5], prefix[6], prefix[7], prefix[8]]) as u64;
    if !(9..=MAX_FLV_HEADER_OFFSET).contains(&data_offset) {
        return false;
    }
    let Some(prev_tag_pos) = start_pos.checked_add(data_offset) else {
        return false;
    };
    if stream_end.saturating_sub(prev_tag_pos) < 4 {
        return false;
    }

    let offset_usize = data_offset as usize;
    if let Some(prev_bytes) = prefix.get(offset_usize..offset_usize + 4) {
        return prev_bytes == [0, 0, 0, 0];
    }

    let mut prev_bytes = [0u8; 4];
    reader.seek(SeekFrom::Start(prev_tag_pos)).is_ok()
        && reader.read_exact(&mut prev_bytes).is_ok()
        && prev_bytes == [0, 0, 0, 0]
}

fn is_valid_ts_packet_header(bytes: &[u8]) -> bool {
    if bytes.len() < 5 || bytes[0] != 0x47 || (bytes[1] & 0x80) != 0 {
        return false;
    }
    let tsc = (bytes[3] >> 6) & 0x03;
    if tsc == 0b01 {
        return false;
    }
    let afc = (bytes[3] >> 4) & 0x03;
    match afc {
        0b00 => false,
        0b10 => bytes[4] == 183,
        0b11 => bytes[4] <= 182,
        _ => true,
    }
}

fn is_pure_printable_ascii(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|&b| b == b'\t' || b == b'\n' || b == b'\r' || (0x20..=0x7E).contains(&b))
}

fn detect_mpeg_ts_sync(prefix: &[u8], total_len: u64) -> Option<(usize, usize)> {
    let scan_limit = TS_SCAN_WINDOW_BYTES.min(prefix.len());
    for offset in 0..scan_limit {
        let end_188 = offset.saturating_add(TS_MIN_CONSECUTIVE_PACKETS * TS_PACKET_SIZE);
        if end_188 <= prefix.len() {
            let mut ok = true;
            for k in 0..TS_MIN_CONSECUTIVE_PACKETS {
                let pos = offset + k * TS_PACKET_SIZE;
                if !is_valid_ts_packet_header(&prefix[pos..pos + 5]) {
                    ok = false;
                    break;
                }
            }
            if ok {
                return Some((offset, TS_PACKET_SIZE));
            }
        }

        let end_192 = offset.saturating_add(TS_MIN_CONSECUTIVE_PACKETS * M2TS_PACKET_SIZE);
        if end_192 <= prefix.len() {
            let mut ok = true;
            for k in 0..TS_MIN_CONSECUTIVE_PACKETS {
                let pos = offset + 4 + k * M2TS_PACKET_SIZE;
                if !is_valid_ts_packet_header(&prefix[pos..pos + 5]) {
                    ok = false;
                    break;
                }
            }
            if ok {
                return Some((offset, M2TS_PACKET_SIZE));
            }
        }
    }

    if total_len < (TS_MIN_CONSECUTIVE_PACKETS * TS_PACKET_SIZE) as u64
        && total_len >= (2 * TS_PACKET_SIZE) as u64
        && total_len.is_multiple_of(TS_PACKET_SIZE as u64)
        && prefix.len() as u64 == total_len
        && !is_pure_printable_ascii(prefix)
    {
        let packet_count = (total_len as usize) / TS_PACKET_SIZE;
        let all_valid = (0..packet_count)
            .all(|k| is_valid_ts_packet_header(&prefix[k * TS_PACKET_SIZE..k * TS_PACKET_SIZE + 5]));
        if all_valid {
            return Some((0, TS_PACKET_SIZE));
        }
    }

    if total_len < (TS_MIN_CONSECUTIVE_PACKETS * M2TS_PACKET_SIZE) as u64
        && total_len >= (2 * M2TS_PACKET_SIZE) as u64
        && total_len.is_multiple_of(M2TS_PACKET_SIZE as u64)
        && prefix.len() as u64 == total_len
        && !is_pure_printable_ascii(prefix)
    {
        let packet_count = (total_len as usize) / M2TS_PACKET_SIZE;
        let all_valid = (0..packet_count).all(|k| {
            let pos = 4 + k * M2TS_PACKET_SIZE;
            is_valid_ts_packet_header(&prefix[pos..pos + 5])
        });
        if all_valid {
            return Some((0, M2TS_PACKET_SIZE));
        }
    }

    None
}

fn detect_ebml_format<R: Read + Seek>(
    reader: &mut R,
    payload_pos: u64,
    stream_end: u64,
) -> Option<VideoFormat> {
    let available = stream_end.saturating_sub(payload_pos);
    let read_len = available.min(MAX_EBML_PROBE_BYTES as u64) as usize;
    if read_len < 8 {
        return None;
    }

    reader.seek(SeekFrom::Start(payload_pos)).ok()?;
    let mut buf = vec![0u8; read_len];
    let n = read_up_to(reader, &mut buf).ok()?;
    buf.truncate(n);

    let (ebml_id, id_len) = read_ebml_vint_id(&buf)?;
    if ebml_id != 0x1A45_DFA3 {
        return None;
    }
    let (header_size, size_len) = read_ebml_vint_size(&buf[id_len..])?;
    let header_start = id_len.checked_add(size_len)?;
    let header_end = header_size
        .map(|sz| {
            let sz_usize = usize::try_from(sz).unwrap_or(buf.len());
            header_start.saturating_add(sz_usize).min(buf.len())
        })
        .unwrap_or(buf.len());

    let mut cursor = header_start;
    for _ in 0..MAX_EBML_HEADER_ELEMENTS {
        if cursor >= header_end {
            break;
        }
        let (elem_id, elem_id_len) = read_ebml_vint_id(&buf[cursor..header_end])?;
        cursor = cursor.checked_add(elem_id_len)?;
        let (elem_size_opt, elem_size_len) = read_ebml_vint_size(&buf[cursor..header_end])?;
        cursor = cursor.checked_add(elem_size_len)?;
        let elem_size = usize::try_from(elem_size_opt?).ok()?;
        let data_end = cursor.checked_add(elem_size)?;
        if data_end > header_end {
            return None;
        }
        if elem_id == 0x4282 {
            let raw = &buf[cursor..data_end];
            let trimmed = match raw.iter().position(|&b| b == 0) {
                Some(idx) => &raw[..idx],
                None => raw,
            };
            let doc_type = std::str::from_utf8(trimmed).ok()?.trim().to_ascii_lowercase();
            return match doc_type.as_str() {
                "webm" => Some(VideoFormat::Webm),
                "matroska" => Some(VideoFormat::Mkv),
                _ => None,
            };
        }
        cursor = data_end;
    }

    None
}

fn read_ebml_vint_id(bytes: &[u8]) -> Option<(u64, usize)> {
    let first = *bytes.first()?;
    if first == 0 {
        return None;
    }
    let len = (first.leading_zeros() as usize) + 1;
    if len > 4 || bytes.len() < len {
        return None;
    }
    let mut value = 0u64;
    for &byte in &bytes[..len] {
        value = (value << 8) | (byte as u64);
    }
    Some((value, len))
}

fn read_ebml_vint_size(bytes: &[u8]) -> Option<(Option<u64>, usize)> {
    let first = *bytes.first()?;
    if first == 0 {
        return None;
    }
    let len = (first.leading_zeros() as usize) + 1;
    if len > 8 || bytes.len() < len {
        return None;
    }
    let mask = if len == 8 { 0u8 } else { 0xFFu8 >> len };
    let mut value = (first & mask) as u64;
    let mut all_ones = (first & mask) == mask;
    for &byte in &bytes[1..len] {
        value = (value << 8) | (byte as u64);
        if byte != 0xFF {
            all_ones = false;
        }
    }
    if all_ones {
        Some((None, len))
    } else {
        Some((Some(value), len))
    }
}

fn read_ebml_header_from_reader<R: Read + Seek>(
    reader: &mut R,
    limit_end: u64,
) -> Option<(u64, u64, Option<u64>)> {
    let pos = reader.stream_position().ok()?;
    if pos >= limit_end {
        return None;
    }
    let avail = limit_end.saturating_sub(pos).min(12) as usize;
    let mut buf = [0u8; 12];
    let n = read_up_to(reader, &mut buf[..avail]).ok()?;
    let slice = &buf[..n];
    let (id, id_len) = read_ebml_vint_id(slice)?;
    let (size, size_len) = read_ebml_vint_size(&slice[id_len..])?;
    let payload_start = pos.checked_add((id_len + size_len) as u64)?;
    if payload_start > limit_end {
        return None;
    }
    let elem_end = size.and_then(|s| payload_start.checked_add(s).map(|end| end.min(limit_end)));
    Some((id, payload_start, elem_end))
}

fn read_ebml_uint(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() || bytes.len() > 8 {
        return None;
    }
    let mut value = 0u64;
    for &byte in bytes {
        value = (value << 8) | (byte as u64);
    }
    Some(value)
}

fn read_ebml_float(bytes: &[u8]) -> Option<f64> {
    match bytes.len() {
        4 => Some(f32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f64),
        8 => Some(f64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ])),
        _ => None,
    }
}

fn map_ebml_video_codec(codec_id: &str) -> VideoCodecId {
    match codec_id {
        "V_MPEG4/ISO/AVC" => VideoCodecId::H264,
        "V_MPEGH/ISO/HEVC" => VideoCodecId::Hevc,
        "V_VP9" => VideoCodecId::Vp9,
        "V_VP8" => VideoCodecId::Vp8,
        "V_AV1" => VideoCodecId::Av1,
        "V_MJPEG" => VideoCodecId::Mjpeg,
        "V_UNCOMPRESSED" => VideoCodecId::RawVideo,
        other => VideoCodecId::Other(other.to_string()),
    }
}

fn map_ebml_audio_codec(codec_id: &str) -> AudioCodecSummary {
    match codec_id {
        "A_OPUS" => AudioCodecSummary::Opus,
        s if s.starts_with("A_AAC") => AudioCodecSummary::Aac,
        "A_VORBIS" => AudioCodecSummary::Vorbis,
        "A_FLAC" => AudioCodecSummary::Flac,
        "A_ALAC" => AudioCodecSummary::Alac,
        s if s.starts_with("A_MPEG/L") => AudioCodecSummary::Mp3,
        s if s.starts_with("A_PCM/") => AudioCodecSummary::Pcm,
        other => AudioCodecSummary::Other(other.to_string()),
    }
}

fn probe_ebml_header<R: Read + Seek>(
    reader: &mut R,
    detected: DetectedVideo,
) -> VideoHeaderMetadata {
    let mut meta = VideoHeaderMetadata::empty(detected.format);
    if reader.seek(SeekFrom::Start(detected.payload_pos)).is_err() {
        return meta;
    }

    let Some((ebml_id, _, Some(ebml_end))) =
        read_ebml_header_from_reader(reader, detected.stream_end)
    else {
        return meta;
    };
    if ebml_id != 0x1A45_DFA3 || reader.seek(SeekFrom::Start(ebml_end)).is_err() {
        return meta;
    }

    let Some((seg_id, segment_data_start, seg_end_opt)) =
        read_ebml_header_from_reader(reader, detected.stream_end)
    else {
        return meta;
    };
    if seg_id != 0x1853_8067 {
        return meta;
    }
    let segment_end = seg_end_opt.unwrap_or(detected.stream_end);
    if reader.seek(SeekFrom::Start(segment_data_start)).is_err() {
        return meta;
    }

    let mut saw_info = false;
    let mut saw_tracks = false;
    let mut seek_info_pos: Option<u64> = None;
    let mut seek_tracks_pos: Option<u64> = None;

    for _ in 0..MAX_EBML_TOP_ELEMENTS {
        let Some((elem_id, payload_start, elem_end_opt)) =
            read_ebml_header_from_reader(reader, segment_end)
        else {
            break;
        };

        if elem_id == 0x1F43_B675 {
            // Stop sequential walk at the first Cluster.
            break;
        }

        let Some(elem_end) = elem_end_opt else {
            break;
        };
        let elem_len = elem_end.saturating_sub(payload_start);

        match elem_id {
            0x114D_9B74 if elem_len <= MAX_EBML_SCAN_BYTES => {
                if let Some(buf) = read_exact_bounded(reader, payload_start, elem_len as usize) {
                    parse_ebml_seek_head(&buf, &mut seek_info_pos, &mut seek_tracks_pos);
                }
            }
            0x1549_A966 if elem_len <= MAX_EBML_SCAN_BYTES => {
                if let Some(buf) = read_exact_bounded(reader, payload_start, elem_len as usize) {
                    parse_ebml_info(&buf, &mut meta);
                    saw_info = true;
                }
            }
            0x1654_AE6B if elem_len <= MAX_EBML_SCAN_BYTES => {
                if let Some(buf) = read_exact_bounded(reader, payload_start, elem_len as usize) {
                    parse_ebml_tracks(&buf, &mut meta);
                    saw_tracks = true;
                }
            }
            _ => {}
        }

        if saw_info && saw_tracks {
            break;
        }
        if reader.seek(SeekFrom::Start(elem_end)).is_err() {
            break;
        }
    }

    if !saw_info {
        if let Some(rel) = seek_info_pos {
            if let Some(abs) = segment_data_start.checked_add(rel).filter(|&p| p < segment_end) {
                if reader.seek(SeekFrom::Start(abs)).is_ok() {
                    if let Some((0x1549_A966, ps, Some(pe))) =
                        read_ebml_header_from_reader(reader, segment_end)
                    {
                        let len = pe.saturating_sub(ps);
                        if len <= MAX_EBML_SCAN_BYTES {
                            if let Some(buf) = read_exact_bounded(reader, ps, len as usize) {
                                parse_ebml_info(&buf, &mut meta);
                            }
                        }
                    }
                }
            }
        }
    }

    if !saw_tracks {
        if let Some(rel) = seek_tracks_pos {
            if let Some(abs) = segment_data_start.checked_add(rel).filter(|&p| p < segment_end) {
                if reader.seek(SeekFrom::Start(abs)).is_ok() {
                    if let Some((0x1654_AE6B, ps, Some(pe))) =
                        read_ebml_header_from_reader(reader, segment_end)
                    {
                        let len = pe.saturating_sub(ps);
                        if len <= MAX_EBML_SCAN_BYTES {
                            if let Some(buf) = read_exact_bounded(reader, ps, len as usize) {
                                parse_ebml_tracks(&buf, &mut meta);
                            }
                        }
                    }
                }
            }
        }
    }

    meta
}

fn read_exact_bounded<R: Read + Seek>(reader: &mut R, start: u64, len: usize) -> Option<Vec<u8>> {
    reader.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = vec![0u8; len];
    let n = read_up_to(reader, &mut buf).ok()?;
    buf.truncate(n);
    Some(buf)
}

fn iter_ebml_children(buf: &[u8], mut f: impl FnMut(u64, &[u8])) {
    let mut cursor = 0usize;
    let mut count = 0usize;
    while cursor < buf.len() && count < 512 {
        let Some((id, id_len)) = read_ebml_vint_id(&buf[cursor..]) else {
            break;
        };
        cursor = cursor.saturating_add(id_len);
        let Some((size_opt, size_len)) = read_ebml_vint_size(&buf[cursor..]) else {
            break;
        };
        cursor = cursor.saturating_add(size_len);
        let Some(size) = size_opt.and_then(|s| usize::try_from(s).ok()) else {
            break;
        };
        let Some(end) = cursor.checked_add(size).filter(|&e| e <= buf.len()) else {
            break;
        };
        f(id, &buf[cursor..end]);
        cursor = end;
        count += 1;
    }
}

fn parse_ebml_seek_head(
    buf: &[u8],
    info_pos: &mut Option<u64>,
    tracks_pos: &mut Option<u64>,
) {
    iter_ebml_children(buf, |id, data| {
        if id != 0x4DBB {
            return;
        }
        let mut seek_id: Option<u64> = None;
        let mut seek_pos: Option<u64> = None;
        iter_ebml_children(data, |cid, cdata| match cid {
            0x53AB => seek_id = read_ebml_uint(cdata),
            0x53AC => seek_pos = read_ebml_uint(cdata),
            _ => {}
        });
        match (seek_id, seek_pos) {
            (Some(0x1549_A966), Some(pos)) if info_pos.is_none() => *info_pos = Some(pos),
            (Some(0x1654_AE6B), Some(pos)) if tracks_pos.is_none() => *tracks_pos = Some(pos),
            _ => {}
        }
    });
}

fn parse_ebml_info(buf: &[u8], meta: &mut VideoHeaderMetadata) {
    let mut timestamp_scale: u64 = 1_000_000;
    let mut raw_duration: Option<f64> = None;

    iter_ebml_children(buf, |id, data| match id {
        0x2AD7B1 => {
            if let Some(scale) = read_ebml_uint(data).filter(|&v| v > 0) {
                timestamp_scale = scale;
            }
        }
        0x4489 => {
            if let Some(dur) = read_ebml_float(data).filter(|d| d.is_finite() && *d > 0.0) {
                raw_duration = Some(dur);
            }
        }
        _ => {}
    });

    if let Some(dur) = raw_duration {
        let ms = (dur * (timestamp_scale as f64)) / 1_000_000.0;
        if ms.is_finite() && ms > 0.0 && ms <= u64::MAX as f64 {
            meta.duration_ms = Some(ms.round() as u64);
        }
    }
}

fn parse_ebml_tracks(buf: &[u8], meta: &mut VideoHeaderMetadata) {
    iter_ebml_children(buf, |id, entry| {
        if id != 0xAE {
            return;
        }
        let mut track_type: Option<u64> = None;
        let mut default_duration_ns: Option<u64> = None;
        let mut codec_id: Option<String> = None;
        let mut pixel_w: Option<u32> = None;
        let mut pixel_h: Option<u32> = None;

        iter_ebml_children(entry, |cid, cdata| match cid {
            0x83 => track_type = read_ebml_uint(cdata),
            0x23E383 => default_duration_ns = read_ebml_uint(cdata).filter(|&v| v > 0),
            0x86 => {
                let end = cdata.iter().position(|&b| b == 0).unwrap_or(cdata.len());
                if let Ok(s) = std::str::from_utf8(&cdata[..end]) {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        codec_id = Some(trimmed.to_string());
                    }
                }
            }
            0xE0 => {
                iter_ebml_children(cdata, |vid, vdata| match vid {
                    0xB0 => pixel_w = read_ebml_uint(vdata).and_then(|v| u32::try_from(v).ok()),
                    0xBA => pixel_h = read_ebml_uint(vdata).and_then(|v| u32::try_from(v).ok()),
                    _ => {}
                });
            }
            _ => {}
        });

        match track_type {
            Some(1) => {
                if !meta.has_video_track {
                    meta.has_video_track = true;
                    if let (Some(w), Some(h)) = (pixel_w, pixel_h) {
                        meta.apply_coded_dimensions(w, h);
                    }
                    if let Some(ns) = default_duration_ns {
                        let fps = 1_000_000_000.0 / (ns as f64);
                        if fps.is_finite() && fps > 0.0 && fps <= 240.0 {
                            meta.fps = Some(fps);
                        }
                    }
                    if let Some(cid) = codec_id {
                        meta.video_codec = Some(map_ebml_video_codec(&cid));
                    }
                }
            }
            Some(2) if !meta.has_audio_track => {
                meta.has_audio_track = true;
                if let Some(cid) = codec_id {
                    meta.audio_codec = Some(map_ebml_audio_codec(&cid));
                }
            }
            _ => {}
        }
    });
}

fn detect_isobmff_video_format<R: Read + Seek>(
    reader: &mut R,
    payload_pos: u64,
    stream_end: u64,
    prefix: &[u8],
) -> Option<VideoFormat> {
    if prefix.len() < 8 {
        return None;
    }

    let box_type = &prefix[4..8];
    if box_type != b"ftyp" {
        if matches!(
            box_type,
            b"moov" | b"mdat" | b"wide" | b"free" | b"skip" | b"pnot"
        ) {
            let scan = scan_isobmff_header(reader, payload_pos, stream_end);
            if scan.saw_video {
                return Some(VideoFormat::Mov);
            }
        }
        return None;
    }

    let (major, compat_brands, ftyp_end) = read_ftyp_brands(reader, payload_pos, stream_end)?;

    if IMAGE_ISOBMFF_BRANDS.contains(&&major)
        || compat_brands
            .iter()
            .any(|brand| IMAGE_ISOBMFF_BRANDS.contains(&brand))
    {
        return None;
    }

    if AUDIO_ONLY_ISOBMFF_BRANDS.contains(&&major) {
        return None;
    }

    if &major == b"qt  " {
        let scan = scan_isobmff_header(reader, ftyp_end.max(payload_pos), stream_end);
        if scan.saw_audio && !scan.saw_video {
            return None;
        }
        return Some(VideoFormat::Mov);
    }

    if matches!(&major[..3], b"3gp" | b"3g2" | b"3ge" | b"3gg") {
        let scan = scan_isobmff_header(reader, ftyp_end.max(payload_pos), stream_end);
        if scan.saw_audio && !scan.saw_video {
            return None;
        }
        return Some(VideoFormat::ThreeGp);
    }

    if &major == b"f4v " || &major == b"F4V " {
        let scan = scan_isobmff_header(reader, ftyp_end.max(payload_pos), stream_end);
        if scan.saw_audio && !scan.saw_video {
            return None;
        }
        return Some(VideoFormat::Flv);
    }

    let major_is_generic = GENERIC_MP4_BRANDS.contains(&&major);
    let compat_has_generic = compat_brands
        .iter()
        .any(|brand| GENERIC_MP4_BRANDS.contains(&brand));
    let compat_has_qt = compat_brands.iter().any(|brand| brand == b"qt  ");
    let compat_has_audio_only = compat_brands
        .iter()
        .any(|brand| AUDIO_ONLY_ISOBMFF_BRANDS.contains(&brand));

    if !major_is_generic && !compat_has_generic && !compat_has_qt {
        return None;
    }

    let scan = scan_isobmff_header(reader, ftyp_end.max(payload_pos), stream_end);
    if (scan.saw_audio || compat_has_audio_only) && !scan.saw_video {
        return None;
    }

    if !major_is_generic && !compat_has_generic && compat_has_qt {
        Some(VideoFormat::Mov)
    } else {
        Some(VideoFormat::Mp4)
    }
}

fn read_ftyp_brands<R: Read + Seek>(
    reader: &mut R,
    payload_pos: u64,
    stream_end: u64,
) -> Option<([u8; 4], Vec<[u8; 4]>, u64)> {
    let available = stream_end.saturating_sub(payload_pos);
    if available < 16 {
        return None;
    }

    reader.seek(SeekFrom::Start(payload_pos)).ok()?;
    let mut hdr = [0u8; 16];
    reader.read_exact(&mut hdr).ok()?;
    if &hdr[4..8] != b"ftyp" {
        return None;
    }

    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let (brands_start, box_end) = if size32 == 1 {
        if available < 24 {
            return None;
        }
        let size64 = u64::from_be_bytes([
            hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
        ]);
        if size64 < 24 {
            return None;
        }
        let end = payload_pos.checked_add(size64)?;
        if end > stream_end {
            return None;
        }
        (payload_pos.checked_add(16)?, end)
    } else if size32 == 0 {
        (payload_pos.checked_add(8)?, stream_end)
    } else {
        if size32 < 16 {
            return None;
        }
        let end = payload_pos.checked_add(size32 as u64)?;
        if end > stream_end {
            return None;
        }
        (payload_pos.checked_add(8)?, end)
    };

    let brands_len = box_end.saturating_sub(brands_start);
    if brands_len < 8 {
        return None;
    }

    let read_len = brands_len.min(MAX_FTYP_BYTES as u64) as usize;
    reader.seek(SeekFrom::Start(brands_start)).ok()?;
    let mut brand_buf = vec![0u8; read_len];
    let n = read_up_to(reader, &mut brand_buf).ok()?;
    brand_buf.truncate(n);
    if brand_buf.len() < 8 {
        return None;
    }

    let major = [brand_buf[0], brand_buf[1], brand_buf[2], brand_buf[3]];
    let mut compat = Vec::new();
    for &chunk in brand_buf[8..].as_chunks::<4>().0 {
        compat.push(chunk);
    }

    Some((major, compat, box_end))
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

#[derive(Default)]
struct IsobmffVideoScan {
    saw_video: bool,
    saw_audio: bool,
    duration_ms: Option<u64>,
    coded_width: Option<u32>,
    coded_height: Option<u32>,
    rotation_degrees: u16,
    fps: Option<f64>,
    frame_count: Option<u64>,
    video_codec: Option<VideoCodecId>,
    audio_codec: Option<AudioCodecSummary>,
}

fn scan_isobmff_header<R: Read + Seek>(
    reader: &mut R,
    scan_start: u64,
    stream_end: u64,
) -> IsobmffVideoScan {
    let mut scan = IsobmffVideoScan::default();
    if reader.seek(SeekFrom::Start(scan_start)).is_err() {
        return scan;
    }

    let mut boxes_seen = 0usize;
    while let Some((box_type, payload_start, box_end)) =
        read_isobmff_box_header(reader, stream_end, &mut boxes_seen)
    {
        if &box_type == b"moov" {
            parse_moov_video(reader, payload_start, box_end, &mut boxes_seen, &mut scan);
            break;
        }
        if reader.seek(SeekFrom::Start(box_end)).is_err() {
            break;
        }
    }

    scan
}

fn parse_moov_video<R: Read + Seek>(
    reader: &mut R,
    moov_start: u64,
    moov_end: u64,
    boxes_seen: &mut usize,
    scan: &mut IsobmffVideoScan,
) {
    if reader.seek(SeekFrom::Start(moov_start)).is_err() {
        return;
    }
    while let Some((child_type, child_start, child_end)) =
        read_isobmff_box_header(reader, moov_end, boxes_seen)
    {
        if &child_type == b"mvhd" && scan.duration_ms.is_none() {
            scan.duration_ms = parse_mvhd_mdhd_timing(reader, child_start, child_end)
                .and_then(|(ts, dur)| (ts > 0 && dur > 0).then(|| scale_to_ms(dur, ts)));
        } else if &child_type == b"trak" {
            parse_trak_video(reader, child_start, child_end, boxes_seen, scan);
        }
        if reader.seek(SeekFrom::Start(child_end)).is_err() {
            break;
        }
    }
}

fn parse_mvhd_mdhd_timing<R: Read + Seek>(
    reader: &mut R,
    payload_start: u64,
    box_end: u64,
) -> Option<(u64, u64)> {
    let len = box_end.saturating_sub(payload_start);
    if len < 20 || reader.seek(SeekFrom::Start(payload_start)).is_err() {
        return None;
    }
    let mut header = [0u8; 32];
    let to_read = len.min(header.len() as u64) as usize;
    let n = read_up_to(reader, &mut header[..to_read]).ok()?;

    let version = header[0];
    let (timescale, duration) = if version == 0 && n >= 20 {
        let ts = u32::from_be_bytes([header[12], header[13], header[14], header[15]]) as u64;
        let dur = u32::from_be_bytes([header[16], header[17], header[18], header[19]]) as u64;
        (ts, dur)
    } else if version == 1 && n >= 32 {
        let ts = u32::from_be_bytes([header[20], header[21], header[22], header[23]]) as u64;
        let dur = u64::from_be_bytes([
            header[24], header[25], header[26], header[27], header[28], header[29], header[30],
            header[31],
        ]);
        (ts, dur)
    } else {
        return None;
    };

    if timescale == 0 {
        return None;
    }
    let is_unknown_duration =
        (version == 0 && duration == u32::MAX as u64) || duration == u64::MAX;
    Some((timescale, if is_unknown_duration { 0 } else { duration }))
}

fn parse_tkhd_rotation_and_dims<R: Read + Seek>(
    reader: &mut R,
    payload_start: u64,
    box_end: u64,
) -> Option<(u16, Option<u32>, Option<u32>)> {
    let len = box_end.saturating_sub(payload_start);
    if len < 84 || reader.seek(SeekFrom::Start(payload_start)).is_err() {
        return None;
    }
    let mut buf = [0u8; 96];
    let to_read = len.min(buf.len() as u64) as usize;
    let n = read_up_to(reader, &mut buf[..to_read]).ok()?;

    let version = buf[0];
    let matrix_offset = match version {
        0 if n >= 84 => 40,
        1 if n >= 96 => 52,
        _ => return None,
    };
    let dims_offset = matrix_offset + 36;

    let a = i32::from_be_bytes([
        buf[matrix_offset],
        buf[matrix_offset + 1],
        buf[matrix_offset + 2],
        buf[matrix_offset + 3],
    ]) as f64;
    let b = i32::from_be_bytes([
        buf[matrix_offset + 4],
        buf[matrix_offset + 5],
        buf[matrix_offset + 6],
        buf[matrix_offset + 7],
    ]) as f64;

    let rotation_degrees = if a == 0.0 && b == 0.0 {
        0
    } else {
        let deg = b.atan2(a).to_degrees().rem_euclid(360.0);
        ((((deg + 45.0) / 90.0).floor() as u16) % 4) * 90
    };

    let width_fixed = u32::from_be_bytes([
        buf[dims_offset],
        buf[dims_offset + 1],
        buf[dims_offset + 2],
        buf[dims_offset + 3],
    ]);
    let height_fixed = u32::from_be_bytes([
        buf[dims_offset + 4],
        buf[dims_offset + 5],
        buf[dims_offset + 6],
        buf[dims_offset + 7],
    ]);
    let width = (width_fixed >> 16).gt(&0).then_some(width_fixed >> 16);
    let height = (height_fixed >> 16).gt(&0).then_some(height_fixed >> 16);

    Some((rotation_degrees, width, height))
}

fn parse_trak_video<R: Read + Seek>(
    reader: &mut R,
    trak_start: u64,
    trak_end: u64,
    boxes_seen: &mut usize,
    scan: &mut IsobmffVideoScan,
) {
    if reader.seek(SeekFrom::Start(trak_start)).is_err() {
        return;
    }

    let mut tkhd_info: Option<(u16, Option<u32>, Option<u32>)> = None;
    let mut is_video = false;
    let mut is_audio = false;
    let mut mdhd_timescale: Option<u64> = None;
    let mut mdhd_duration: Option<u64> = None;
    let mut stbl = TrackStblInfo::default();

    while let Some((child_type, child_start, child_end)) =
        read_isobmff_box_header(reader, trak_end, boxes_seen)
    {
        match &child_type {
            b"tkhd" => {
                tkhd_info = parse_tkhd_rotation_and_dims(reader, child_start, child_end);
            }
            b"mdia" if reader.seek(SeekFrom::Start(child_start)).is_ok() => {
                while let Some((mdia_type, mdia_start, mdia_end)) =
                    read_isobmff_box_header(reader, child_end, boxes_seen)
                {
                    match &mdia_type {
                        b"hdlr" => {
                            if mdia_end.saturating_sub(mdia_start) >= 12
                                && reader.seek(SeekFrom::Start(mdia_start)).is_ok()
                            {
                                let mut hdlr = [0u8; 12];
                                if reader.read_exact(&mut hdlr).is_ok() {
                                    match &hdlr[8..12] {
                                        b"vide" => is_video = true,
                                        b"soun" => is_audio = true,
                                        _ => {}
                                    }
                                }
                            }
                        }
                        b"mdhd" => {
                            if let Some((ts, dur)) =
                                parse_mvhd_mdhd_timing(reader, mdia_start, mdia_end)
                            {
                                mdhd_timescale = Some(ts);
                                mdhd_duration = (dur > 0).then_some(dur);
                            }
                        }
                        b"minf" => {
                            parse_minf_video(reader, mdia_start, mdia_end, boxes_seen, &mut stbl);
                        }
                        _ => {}
                    }
                    if reader.seek(SeekFrom::Start(mdia_end)).is_err() {
                        break;
                    }
                }
            }
            _ => {}
        }
        if reader.seek(SeekFrom::Start(child_end)).is_err() {
            break;
        }
    }

    if is_video && !scan.saw_video {
        scan.saw_video = true;
        let (rot, tkhd_w, tkhd_h) = tkhd_info.unwrap_or((0, None, None));
        scan.rotation_degrees = rot;
        if let Some((codec, stsd_w, stsd_h)) = stbl.video {
            scan.video_codec = codec;
            scan.coded_width = stsd_w.or(tkhd_w);
            scan.coded_height = stsd_h.or(tkhd_h);
        } else if let Some((ref name, stsd_w, stsd_h)) = stbl.unknown {
            scan.video_codec = Some(VideoCodecId::Other(name.clone()));
            scan.coded_width = stsd_w.or(tkhd_w);
            scan.coded_height = stsd_h.or(tkhd_h);
        } else {
            scan.coded_width = tkhd_w;
            scan.coded_height = tkhd_h;
        }
        if scan.duration_ms.is_none() {
            if let (Some(ts), Some(dur)) = (mdhd_timescale, mdhd_duration) {
                scan.duration_ms = Some(scale_to_ms(dur, ts));
            }
        }
        if let Some((samples, total_ticks)) = stbl.stts_summary {
            if samples > 0 {
                scan.frame_count = Some(samples);
                if let Some(ts) = mdhd_timescale.filter(|&v| v > 0) {
                    if total_ticks > 0 {
                        let fps = (samples as f64) * (ts as f64) / (total_ticks as f64);
                        if fps.is_finite() && fps > 0.0 && fps <= 240.0 {
                            scan.fps = Some(fps);
                        }
                    }
                }
            }
        }
    }

    if is_audio && !scan.saw_audio {
        scan.saw_audio = true;
        scan.audio_codec = stbl
            .audio
            .or_else(|| stbl.unknown.map(|(name, _, _)| AudioCodecSummary::Other(name)));
        if scan.duration_ms.is_none() {
            if let (Some(ts), Some(dur)) = (mdhd_timescale, mdhd_duration) {
                scan.duration_ms = Some(scale_to_ms(dur, ts));
            }
        }
    }
}

#[derive(Default)]
struct TrackStblInfo {
    video: Option<(Option<VideoCodecId>, Option<u32>, Option<u32>)>,
    audio: Option<AudioCodecSummary>,
    unknown: Option<(String, Option<u32>, Option<u32>)>,
    stts_summary: Option<(u64, u128)>,
}

fn read_visual_sample_entry_dims<R: Read + Seek>(
    reader: &mut R,
    entry_start: u64,
    entry_end: u64,
) -> (Option<u32>, Option<u32>) {
    if entry_end.saturating_sub(entry_start) >= 28
        && reader.seek(SeekFrom::Start(entry_start + 24)).is_ok()
    {
        let mut dims = [0u8; 4];
        if reader.read_exact(&mut dims).is_ok() {
            let w = u16::from_be_bytes([dims[0], dims[1]]) as u32;
            let h = u16::from_be_bytes([dims[2], dims[3]]) as u32;
            return ((w > 0).then_some(w), (h > 0).then_some(h));
        }
    }
    (None, None)
}

fn parse_minf_video<R: Read + Seek>(
    reader: &mut R,
    minf_start: u64,
    minf_end: u64,
    boxes_seen: &mut usize,
    stbl: &mut TrackStblInfo,
) {
    if reader.seek(SeekFrom::Start(minf_start)).is_err() {
        return;
    }
    while let Some((child_type, child_start, child_end)) =
        read_isobmff_box_header(reader, minf_end, boxes_seen)
    {
        if &child_type == b"stbl" && reader.seek(SeekFrom::Start(child_start)).is_ok() {
            while let Some((stbl_type, stbl_start, stbl_end)) =
                read_isobmff_box_header(reader, child_end, boxes_seen)
            {
                match &stbl_type {
                    b"stsd" => {
                        let entries_start = stbl_start.saturating_add(8);
                        if entries_start < stbl_end
                            && reader.seek(SeekFrom::Start(entries_start)).is_ok()
                        {
                            if let Some((fmt_fourcc, entry_start, entry_end)) =
                                read_isobmff_box_header(reader, stbl_end, boxes_seen)
                            {
                                if let Some(vcodec) = map_isobmff_video_fourcc(&fmt_fourcc) {
                                    let (w, h) = read_visual_sample_entry_dims(
                                        reader,
                                        entry_start,
                                        entry_end,
                                    );
                                    stbl.video = Some((Some(vcodec), w, h));
                                } else if let Some(mut acodec) =
                                    map_isobmff_audio_fourcc(&fmt_fourcc)
                                {
                                    if &fmt_fourcc == b"mp4a"
                                        && isobmff_mp4a_is_mp3(
                                            reader,
                                            entry_start,
                                            entry_end,
                                            boxes_seen,
                                        )
                                    {
                                        acodec = AudioCodecSummary::Mp3;
                                    }
                                    stbl.audio = Some(acodec);
                                } else if fmt_fourcc
                                    .iter()
                                    .all(|b| b.is_ascii_graphic() || *b == b' ')
                                {
                                    if let Ok(raw) = std::str::from_utf8(&fmt_fourcc) {
                                        let trimmed = raw.trim();
                                        if !trimmed.is_empty() {
                                            let (w, h) = read_visual_sample_entry_dims(
                                                reader,
                                                entry_start,
                                                entry_end,
                                            );
                                            stbl.unknown = Some((trimmed.to_string(), w, h));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    b"stts" if stbl.stts_summary.is_none() => {
                        stbl.stts_summary = parse_stts_summary(reader, stbl_start, stbl_end);
                    }
                    _ => {}
                }
                if reader.seek(SeekFrom::Start(stbl_end)).is_err() {
                    break;
                }
            }
        }
        if reader.seek(SeekFrom::Start(child_end)).is_err() {
            break;
        }
    }
}

fn map_isobmff_video_fourcc(fourcc: &[u8; 4]) -> Option<VideoCodecId> {
    match fourcc {
        b"avc1" | b"avc3" => Some(VideoCodecId::H264),
        b"hvc1" | b"hev1" => Some(VideoCodecId::Hevc),
        b"vp09" => Some(VideoCodecId::Vp9),
        b"vp08" => Some(VideoCodecId::Vp8),
        b"av01" => Some(VideoCodecId::Av1),
        b"jpeg" | b"mjpa" | b"mjpb" | b"MJPG" => Some(VideoCodecId::Mjpeg),
        b"raw " | b"yuv2" => Some(VideoCodecId::RawVideo),
        b"mp4v" => Some(VideoCodecId::Other("MPEG-4".to_string())),
        b"drmi" | b"encv" => Some(VideoCodecId::Other("Encrypted".to_string())),
        _ => None,
    }
}

fn map_isobmff_audio_fourcc(fourcc: &[u8; 4]) -> Option<AudioCodecSummary> {
    match fourcc {
        b"mp4a" => Some(AudioCodecSummary::Aac),
        b"Opus" => Some(AudioCodecSummary::Opus),
        b"alac" => Some(AudioCodecSummary::Alac),
        b"fLaC" => Some(AudioCodecSummary::Flac),
        b".mp3" | b"ms\x00\x55" => Some(AudioCodecSummary::Mp3),
        b"sowt" | b"twos" | b"lpcm" | b"ipcm" | b"fpcm" | b"fl32" | b"fl64" | b"in24"
        | b"in32" | b"ulaw" | b"alaw" => Some(AudioCodecSummary::Pcm),
        _ => None,
    }
}

fn isobmff_mp4a_is_mp3<R: Read + Seek>(
    reader: &mut R,
    entry_start: u64,
    entry_end: u64,
    boxes_seen: &mut usize,
) -> bool {
    let len = entry_end.saturating_sub(entry_start);
    if len < 36 || reader.seek(SeekFrom::Start(entry_start + 8)).is_err() {
        return false;
    }
    let mut ver_bytes = [0u8; 2];
    if reader.read_exact(&mut ver_bytes).is_err() {
        return false;
    }
    let version = u16::from_be_bytes(ver_bytes);
    let fixed_len = match version {
        0 => 28u64,
        1 => 44u64,
        2 => 64u64,
        _ => return false,
    };
    let children_start = entry_start.saturating_add(fixed_len);
    if children_start >= entry_end || reader.seek(SeekFrom::Start(children_start)).is_err() {
        return false;
    }

    while let Some((child_type, child_start, child_end)) =
        read_isobmff_box_header(reader, entry_end, boxes_seen)
    {
        if &child_type == b"esds" {
            let esds_len = child_end.saturating_sub(child_start).min(512) as usize;
            if let Some(buf) = read_exact_bounded(reader, child_start, esds_len) {
                if let Some(oti) = parse_esds_object_type_indication(&buf) {
                    return oti == 0x6B || oti == 0x69;
                }
            }
            return false;
        }
        if reader.seek(SeekFrom::Start(child_end)).is_err() {
            break;
        }
    }
    false
}

fn parse_esds_object_type_indication(esds: &[u8]) -> Option<u8> {
    // FullBox header is 4 bytes (version + flags), followed by ES_Descriptor (tag 0x03).
    let mut idx = 4usize;
    let (tag, len_end) = read_mp4_descriptor_header(esds, idx)?;
    if tag != 0x03 {
        return None;
    }
    // ES_ID (2 bytes) + flags (1 byte).
    idx = len_end.checked_add(3)?;
    let flags = *esds.get(len_end + 2)?;
    if (flags & 0x80) != 0 {
        idx = idx.checked_add(2)?; // dependsOn_ES_ID
    }
    if (flags & 0x40) != 0 {
        let url_len = *esds.get(idx)? as usize;
        idx = idx.checked_add(1 + url_len)?;
    }
    if (flags & 0x20) != 0 {
        idx = idx.checked_add(2)?; // OCR_ES_ID
    }
    let (dc_tag, dc_start) = read_mp4_descriptor_header(esds, idx)?;
    if dc_tag != 0x04 {
        return None;
    }
    esds.get(dc_start).copied()
}

fn read_mp4_descriptor_header(bytes: &[u8], mut idx: usize) -> Option<(u8, usize)> {
    let tag = *bytes.get(idx)?;
    idx += 1;
    // Skip up to 4 expandable size bytes (MSB continuation bit).
    for _ in 0..4 {
        let b = *bytes.get(idx)?;
        idx += 1;
        if (b & 0x80) == 0 {
            return Some((tag, idx));
        }
    }
    None
}

fn parse_stts_summary<R: Read + Seek>(
    reader: &mut R,
    payload_start: u64,
    box_end: u64,
) -> Option<(u64, u128)> {
    let len = box_end.saturating_sub(payload_start);
    if len < 8 || reader.seek(SeekFrom::Start(payload_start)).is_err() {
        return None;
    }
    let mut hdr = [0u8; 8];
    reader.read_exact(&mut hdr).ok()?;
    let entry_count = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
    let max_in_box = ((len - 8) / 8).min(MAX_STTS_ENTRIES as u64) as usize;
    let count = entry_count.min(MAX_STTS_ENTRIES).min(max_in_box);
    if count == 0 {
        return None;
    }

    let mut total_samples = 0u64;
    let mut total_ticks = 0u128;
    let mut entry = [0u8; 8];
    for _ in 0..count {
        if reader.read_exact(&mut entry).is_err() {
            break;
        }
        let sample_count = u32::from_be_bytes([entry[0], entry[1], entry[2], entry[3]]) as u64;
        let sample_delta = u32::from_be_bytes([entry[4], entry[5], entry[6], entry[7]]) as u64;
        total_samples = total_samples.saturating_add(sample_count);
        total_ticks =
            total_ticks.saturating_add((sample_count as u128).saturating_mul(sample_delta as u128));
    }

    (total_samples > 0).then_some((total_samples, total_ticks))
}

fn probe_isobmff_header<R: Read + Seek>(
    reader: &mut R,
    detected: DetectedVideo,
) -> VideoHeaderMetadata {
    let scan = scan_isobmff_header(reader, detected.payload_pos, detected.stream_end);
    let mut meta = VideoHeaderMetadata::empty(detected.format);
    meta.has_video_track = scan.saw_video;
    meta.has_audio_track = scan.saw_audio;
    meta.rotation_degrees = scan.rotation_degrees;
    meta.duration_ms = scan.duration_ms;
    meta.fps = scan.fps;
    meta.frame_count = scan.frame_count;
    meta.video_codec = scan.video_codec;
    meta.audio_codec = scan.audio_codec;
    if let (Some(w), Some(h)) = (scan.coded_width, scan.coded_height) {
        meta.apply_coded_dimensions(w, h);
    }
    meta
}

fn probe_avi_header<R: Read + Seek>(
    reader: &mut R,
    detected: DetectedVideo,
) -> VideoHeaderMetadata {
    let mut meta = VideoHeaderMetadata::empty(VideoFormat::Avi);
    let Some(chunks_start) = detected.payload_pos.checked_add(12) else {
        return meta;
    };
    if reader.seek(SeekFrom::Start(chunks_start)).is_err() {
        return meta;
    }

    let mut avih_us_per_frame: Option<u32> = None;
    let mut avih_total_frames: Option<u32> = None;
    let mut avih_dims: Option<(u32, u32)> = None;

    for _ in 0..MAX_RIFF_CHUNKS {
        let Ok(pos) = reader.stream_position() else {
            break;
        };
        if detected.stream_end.saturating_sub(pos) < 8 {
            break;
        }
        let mut hdr = [0u8; 8];
        if reader.read_exact(&mut hdr).is_err() {
            break;
        }
        let chunk_id = &hdr[0..4];
        let chunk_size = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
        let payload_start = pos.saturating_add(8);
        let padded_size = chunk_size.saturating_add(chunk_size & 1);
        let next_pos = payload_start.saturating_add(padded_size);

        if chunk_id == b"LIST" && chunk_size >= 4 {
            let mut list_type = [0u8; 4];
            if reader.read_exact(&mut list_type).is_ok() && &list_type == b"hdrl" {
                let list_end = payload_start
                    .saturating_add(chunk_size)
                    .min(detected.stream_end);
                parse_avi_hdrl(
                    reader,
                    payload_start.saturating_add(4),
                    list_end,
                    &mut meta,
                    &mut avih_us_per_frame,
                    &mut avih_total_frames,
                    &mut avih_dims,
                );
                break;
            }
        }

        if next_pos > detected.stream_end || reader.seek(SeekFrom::Start(next_pos)).is_err() {
            break;
        }
    }

    if meta.coded_width.is_none() {
        if let Some((w, h)) = avih_dims {
            meta.apply_coded_dimensions(w, h);
        }
    }
    if meta.fps.is_none() {
        if let Some(us) = avih_us_per_frame.filter(|&v| v > 0) {
            let fps = 1_000_000.0 / (us as f64);
            if fps.is_finite() && fps > 0.0 && fps <= 240.0 {
                meta.fps = Some(fps);
            }
        }
    }
    if meta.frame_count.is_none() {
        meta.frame_count = avih_total_frames.filter(|&f| f > 0).map(u64::from);
    }
    if meta.duration_ms.is_none() {
        if let (Some(frames), Some(us)) = (avih_total_frames.filter(|&f| f > 0), avih_us_per_frame.filter(|&v| v > 0)) {
            let ms = (frames as u128).saturating_mul(us as u128) / 1000;
            meta.duration_ms = Some(ms.min(u64::MAX as u128) as u64);
        }
    }

    meta
}

fn parse_avi_hdrl<R: Read + Seek>(
    reader: &mut R,
    start: u64,
    limit_end: u64,
    meta: &mut VideoHeaderMetadata,
    avih_us_per_frame: &mut Option<u32>,
    avih_total_frames: &mut Option<u32>,
    avih_dims: &mut Option<(u32, u32)>,
) {
    if reader.seek(SeekFrom::Start(start)).is_err() {
        return;
    }

    for _ in 0..MAX_RIFF_CHUNKS {
        let Ok(pos) = reader.stream_position() else {
            break;
        };
        if limit_end.saturating_sub(pos) < 8 {
            break;
        }
        let mut hdr = [0u8; 8];
        if reader.read_exact(&mut hdr).is_err() {
            break;
        }
        let chunk_id = &hdr[0..4];
        let chunk_size = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
        let payload_start = pos.saturating_add(8);
        let padded_size = chunk_size.saturating_add(chunk_size & 1);
        let next_pos = payload_start.saturating_add(padded_size);

        match chunk_id {
            b"avih" if chunk_size >= 40 && limit_end.saturating_sub(payload_start) >= 40 => {
                let mut avih = [0u8; 40];
                if reader.read_exact(&mut avih).is_ok() {
                    let us_per_frame = u32::from_le_bytes([avih[0], avih[1], avih[2], avih[3]]);
                    let total_frames = u32::from_le_bytes([avih[16], avih[17], avih[18], avih[19]]);
                    let width = u32::from_le_bytes([avih[32], avih[33], avih[34], avih[35]]);
                    let height = u32::from_le_bytes([avih[36], avih[37], avih[38], avih[39]]);
                    *avih_us_per_frame = (us_per_frame > 0).then_some(us_per_frame);
                    *avih_total_frames = (total_frames > 0).then_some(total_frames);
                    if width > 0 && height > 0 {
                        *avih_dims = Some((width, height));
                    }
                }
            }
            b"LIST" if chunk_size >= 4 && limit_end.saturating_sub(payload_start) >= 4 => {
                let mut list_type = [0u8; 4];
                if reader.read_exact(&mut list_type).is_ok() && &list_type == b"strl" {
                    let strl_end = payload_start.saturating_add(chunk_size).min(limit_end);
                    parse_avi_strl(reader, payload_start.saturating_add(4), strl_end, meta);
                }
            }
            _ => {}
        }

        if next_pos > limit_end || reader.seek(SeekFrom::Start(next_pos)).is_err() {
            break;
        }
    }
}

fn parse_avi_strl<R: Read + Seek>(
    reader: &mut R,
    start: u64,
    limit_end: u64,
    meta: &mut VideoHeaderMetadata,
) {
    if reader.seek(SeekFrom::Start(start)).is_err() {
        return;
    }

    let mut stream_type: Option<[u8; 4]> = None;
    let mut is_primary_video = false;

    for _ in 0..MAX_RIFF_CHUNKS {
        let Ok(pos) = reader.stream_position() else {
            break;
        };
        if limit_end.saturating_sub(pos) < 8 {
            break;
        }
        let mut hdr = [0u8; 8];
        if reader.read_exact(&mut hdr).is_err() {
            break;
        }
        let chunk_id = &hdr[0..4];
        let chunk_size = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
        let payload_start = pos.saturating_add(8);
        let padded_size = chunk_size.saturating_add(chunk_size & 1);
        let next_pos = payload_start.saturating_add(padded_size);

        match chunk_id {
            b"strh" if chunk_size >= 36 && limit_end.saturating_sub(payload_start) >= 36 => {
                let mut strh = [0u8; 36];
                if reader.read_exact(&mut strh).is_ok() {
                    stream_type = Some([strh[0], strh[1], strh[2], strh[3]]);
                    is_primary_video = false;
                    let fcc_handler = [strh[4], strh[5], strh[6], strh[7]];
                    let scale = u32::from_le_bytes([strh[20], strh[21], strh[22], strh[23]]);
                    let rate = u32::from_le_bytes([strh[24], strh[25], strh[26], strh[27]]);
                    let length = u32::from_le_bytes([strh[32], strh[33], strh[34], strh[35]]);

                    if stream_type == Some(*b"vids") && !meta.has_video_track {
                        meta.has_video_track = true;
                        is_primary_video = true;
                        if scale > 0 && rate > 0 {
                            let fps = (rate as f64) / (scale as f64);
                            if fps.is_finite() && fps > 0.0 && fps <= 240.0 {
                                meta.fps = Some(fps);
                            }
                            if length > 0 {
                                meta.frame_count = Some(length as u64);
                                let ms = (length as u128)
                                    .saturating_mul(scale as u128)
                                    .saturating_mul(1000)
                                    / (rate as u128);
                                meta.duration_ms = Some(ms.min(u64::MAX as u128) as u64);
                            }
                        }
                        meta.video_codec = map_avi_video_fourcc(&fcc_handler);
                    } else if stream_type == Some(*b"auds") && !meta.has_audio_track {
                        meta.has_audio_track = true;
                    }
                }
            }
            b"strf" => {
                if is_primary_video
                    && chunk_size >= 40
                    && limit_end.saturating_sub(payload_start) >= 40
                {
                    let mut bih = [0u8; 40];
                    if reader.read_exact(&mut bih).is_ok() {
                        let w = i32::from_le_bytes([bih[4], bih[5], bih[6], bih[7]]).unsigned_abs();
                        let h =
                            i32::from_le_bytes([bih[8], bih[9], bih[10], bih[11]]).unsigned_abs();
                        meta.apply_coded_dimensions(w, h);
                        let compression = [bih[16], bih[17], bih[18], bih[19]];
                        if let Some(codec) = map_avi_video_fourcc(&compression) {
                            meta.video_codec = Some(codec);
                        }
                    }
                } else if stream_type == Some(*b"auds")
                    && chunk_size >= 2
                    && limit_end.saturating_sub(payload_start) >= 2
                    && meta.audio_codec.is_none()
                {
                    let mut tag_bytes = [0u8; 2];
                    if reader.read_exact(&mut tag_bytes).is_ok() {
                        let tag = u16::from_le_bytes(tag_bytes);
                        meta.audio_codec = Some(map_avi_audio_tag(tag));
                    }
                }
            }
            _ => {}
        }

        if next_pos > limit_end || reader.seek(SeekFrom::Start(next_pos)).is_err() {
            break;
        }
    }
}

fn map_avi_video_fourcc(fourcc: &[u8; 4]) -> Option<VideoCodecId> {
    if fourcc == &[0, 0, 0, 0] {
        return Some(VideoCodecId::RawVideo);
    }
    let upper = [
        fourcc[0].to_ascii_uppercase(),
        fourcc[1].to_ascii_uppercase(),
        fourcc[2].to_ascii_uppercase(),
        fourcc[3].to_ascii_uppercase(),
    ];
    match &upper {
        b"MJPG" | b"JPEG" => Some(VideoCodecId::Mjpeg),
        b"H264" | b"X264" | b"AVC1" => Some(VideoCodecId::H264),
        b"HEVC" | b"H265" | b"HVC1" | b"HEV1" => Some(VideoCodecId::Hevc),
        b"VP90" | b"VP09" => Some(VideoCodecId::Vp9),
        b"VP80" | b"VP08" => Some(VideoCodecId::Vp8),
        b"AV01" => Some(VideoCodecId::Av1),
        b"DIB " | b"RGB " | b"YUY2" | b"I420" | b"YV12" => Some(VideoCodecId::RawVideo),
        _ => {
            if fourcc.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
                let s = std::str::from_utf8(fourcc).ok()?.trim();
                (!s.is_empty()).then(|| VideoCodecId::Other(s.to_string()))
            } else {
                None
            }
        }
    }
}

fn map_avi_audio_tag(tag: u16) -> AudioCodecSummary {
    match tag {
        0x0001 | 0x0003 => AudioCodecSummary::Pcm,
        0x0002 | 0x0011 => AudioCodecSummary::Adpcm,
        0x0055 => AudioCodecSummary::Mp3,
        0x00FF | 0x1600 | 0x1602 | 0x706D => AudioCodecSummary::Aac,
        0x674F..=0x6771 => AudioCodecSummary::Vorbis,
        0xF1AC => AudioCodecSummary::Flac,
        other => AudioCodecSummary::Other(format!("0x{other:04X}")),
    }
}

fn probe_gif_header<R: Read + Seek>(
    reader: &mut R,
    detected: DetectedVideo,
) -> VideoHeaderMetadata {
    let mut meta = VideoHeaderMetadata::empty(VideoFormat::Gif);
    meta.video_codec = Some(VideoCodecId::Gif);
    meta.has_video_track = true;

    if reader.seek(SeekFrom::Start(detected.payload_pos)).is_err() {
        return meta;
    }
    let mut hdr = [0u8; 13];
    if reader.read_exact(&mut hdr).is_err() {
        return meta;
    }
    let width = u16::from_le_bytes([hdr[6], hdr[7]]) as u32;
    let height = u16::from_le_bytes([hdr[8], hdr[9]]) as u32;
    meta.apply_coded_dimensions(width, height);

    let packed = hdr[10];
    if (packed & 0x80) != 0 {
        let gct_bytes = 3u64 * (1u64 << ((packed & 0x07) + 1));
        if reader.seek(SeekFrom::Current(gct_bytes as i64)).is_err() {
            return meta;
        }
    }

    let mut frame_count: u64 = 0;
    let mut sum_nonzero_delay_ms: u64 = 0;
    let mut zero_delay_frames: u64 = 0;
    let mut pending_delay_cs: Option<u16> = None;
    let mut remaining_blocks = MAX_GIF_BLOCKS;

    while remaining_blocks > 0 {
        remaining_blocks -= 1;
        let mut introducer = [0u8; 1];
        if reader.read_exact(&mut introducer).is_err() {
            break;
        }
        match introducer[0] {
            0x3B => break,
            0x21 => {
                let mut label = [0u8; 1];
                if reader.read_exact(&mut label).is_err() {
                    break;
                }
                if label[0] == 0xF9 {
                    let mut size_byte = [0u8; 1];
                    if reader.read_exact(&mut size_byte).is_err() {
                        break;
                    }
                    let sz = size_byte[0] as usize;
                    if sz == 0 {
                        continue;
                    }
                    if sz >= 4 {
                        let mut gce = [0u8; 4];
                        if reader.read_exact(&mut gce).is_err() {
                            break;
                        }
                        pending_delay_cs = Some(u16::from_le_bytes([gce[1], gce[2]]));
                        if sz > 4 && reader.seek(SeekFrom::Current((sz - 4) as i64)).is_err() {
                            break;
                        }
                    } else if reader.seek(SeekFrom::Current(sz as i64)).is_err() {
                        break;
                    }
                }
                if !skip_gif_sub_blocks(reader, detected.stream_end, &mut remaining_blocks) {
                    break;
                }
            }
            0x2C => {
                let mut desc = [0u8; 9];
                if reader.read_exact(&mut desc).is_err() {
                    break;
                }
                frame_count = frame_count.saturating_add(1);
                let delay_cs = pending_delay_cs.take().unwrap_or(0);
                if delay_cs > 0 {
                    sum_nonzero_delay_ms =
                        sum_nonzero_delay_ms.saturating_add((delay_cs as u64).saturating_mul(10));
                } else {
                    zero_delay_frames = zero_delay_frames.saturating_add(1);
                }

                let img_packed = desc[8];
                if (img_packed & 0x80) != 0 {
                    let lct_bytes = 3u64 * (1u64 << ((img_packed & 0x07) + 1));
                    if reader.seek(SeekFrom::Current(lct_bytes as i64)).is_err() {
                        break;
                    }
                }
                // Skip LZW minimum code size byte, then LZW sub-blocks without decompressing.
                if reader.seek(SeekFrom::Current(1)).is_err() {
                    break;
                }
                if !skip_gif_sub_blocks(reader, detected.stream_end, &mut remaining_blocks) {
                    break;
                }
            }
            _ => break,
        }
    }

    if frame_count > 0 {
        meta.frame_count = Some(frame_count);
    }
    if frame_count > 1 {
        let total_ms = sum_nonzero_delay_ms.saturating_add(zero_delay_frames.saturating_mul(100));
        if total_ms > 0 {
            meta.duration_ms = Some(total_ms);
            meta.fps = Some((frame_count as f64) * 1000.0 / (total_ms as f64));
        }
    } else if frame_count == 1 && sum_nonzero_delay_ms > 0 {
        meta.duration_ms = Some(sum_nonzero_delay_ms);
        meta.fps = Some(1000.0 / (sum_nonzero_delay_ms as f64));
    }

    meta
}

fn skip_gif_sub_blocks<R: Read + Seek>(
    reader: &mut R,
    stream_end: u64,
    remaining_blocks: &mut usize,
) -> bool {
    while *remaining_blocks > 0 {
        *remaining_blocks -= 1;
        let mut len_byte = [0u8; 1];
        if reader.read_exact(&mut len_byte).is_err() {
            return false;
        }
        let sub_len = len_byte[0] as u64;
        if sub_len == 0 {
            return true;
        }
        let Ok(pos) = reader.stream_position() else {
            return false;
        };
        let Some(next_pos) = pos.checked_add(sub_len).filter(|&p| p <= stream_end) else {
            return false;
        };
        if reader.seek(SeekFrom::Start(next_pos)).is_err() {
            return false;
        }
    }
    false
}

fn probe_flv_header<R: Read + Seek>(
    reader: &mut R,
    detected: DetectedVideo,
) -> VideoHeaderMetadata {
    let mut meta = VideoHeaderMetadata::empty(VideoFormat::Flv);
    if reader.seek(SeekFrom::Start(detected.payload_pos)).is_err() {
        return meta;
    }

    let mut hdr = [0u8; 9];
    if reader.read_exact(&mut hdr).is_err() {
        return meta;
    }
    let flags = hdr[4];
    meta.has_audio_track = (flags & 0x04) != 0;
    meta.has_video_track = (flags & 0x01) != 0;
    let data_offset = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as u64;
    let Some(tags_start) = detected
        .payload_pos
        .checked_add(data_offset)
        .and_then(|p| p.checked_add(4))
    else {
        return meta;
    };
    if tags_start >= detected.stream_end || reader.seek(SeekFrom::Start(tags_start)).is_err() {
        return meta;
    }

    let mut meta_width: Option<u32> = None;
    let mut meta_height: Option<u32> = None;
    let mut meta_duration_ms: Option<u64> = None;
    let mut meta_fps: Option<f64> = None;
    let mut sps_parsed = false;
    let mut bytes_scanned: u64 = 0;

    for _ in 0..MAX_FLV_PROBE_TAGS {
        if bytes_scanned >= MAX_FLV_PROBE_BYTES {
            break;
        }
        let Ok(pos) = reader.stream_position() else {
            break;
        };
        if detected.stream_end.saturating_sub(pos) < 11 {
            break;
        }
        let mut tag_hdr = [0u8; 11];
        if reader.read_exact(&mut tag_hdr).is_err() {
            break;
        }
        let tag_type = tag_hdr[0];
        let data_size = ((tag_hdr[1] as u64) << 16) | ((tag_hdr[2] as u64) << 8) | (tag_hdr[3] as u64);
        let payload_start = pos.saturating_add(11);
        let Some(next_pos) = payload_start
            .checked_add(data_size)
            .and_then(|p| p.checked_add(4))
            .filter(|&p| p <= detected.stream_end)
        else {
            break;
        };

        match tag_type {
            18 if data_size > 0 && data_size <= MAX_FLV_METADATA_BYTES as u64 => {
                if let Some(buf) = read_exact_bounded(reader, payload_start, data_size as usize) {
                    parse_flv_on_metadata(
                        &buf,
                        &mut meta_width,
                        &mut meta_height,
                        &mut meta_duration_ms,
                        &mut meta_fps,
                    );
                }
            }
            9 if data_size > 0 => {
                meta.has_video_track = true;
                let read_len = data_size.min(MAX_FLV_VIDEO_TAG_READ_BYTES as u64) as usize;
                if let Some(buf) = read_exact_bounded(reader, payload_start, read_len) {
                    let Some(&b0) = buf.first() else {
                        break;
                    };
                    if (b0 & 0x80) != 0 {
                        // Enhanced-RTMP video header: [1b Ex][3b FrameType][4b PacketType][4B FourCC]
                        if buf.len() >= 5 {
                            let fourcc = [buf[1], buf[2], buf[3], buf[4]];
                            if let Some(codec) = map_isobmff_video_fourcc(&fourcc) {
                                meta.video_codec = Some(codec);
                            }
                        }
                    } else {
                        let codec_id = b0 & 0x0F;
                        if meta.video_codec.is_none() {
                            meta.video_codec = Some(match codec_id {
                                7 => VideoCodecId::H264,
                                2 => VideoCodecId::Other("H.263".to_string()),
                                3 => VideoCodecId::Other("ScreenVideo".to_string()),
                                4 => VideoCodecId::Other("VP6".to_string()),
                                5 => VideoCodecId::Other("VP6A".to_string()),
                                6 => VideoCodecId::Other("ScreenVideo2".to_string()),
                                other => VideoCodecId::Other(format!("FLV#{other}")),
                            });
                        }
                        if codec_id == 7 && !sps_parsed && buf.len() >= 6 && buf[1] == 0 {
                            if let Some(sps) = extract_avcc_first_sps(&buf[5..]) {
                                if let Some(info) = parse_h264_sps_dimensions_and_fps(sps) {
                                    meta.apply_coded_dimensions(info.width, info.height);
                                    if info.fps.is_some() {
                                        meta.fps = info.fps;
                                    }
                                    sps_parsed = true;
                                }
                            }
                        }
                    }
                }
            }
            8 if data_size > 0 => {
                meta.has_audio_track = true;
                if meta.audio_codec.is_none() {
                    let mut sound_byte = [0u8; 1];
                    if reader.seek(SeekFrom::Start(payload_start)).is_ok()
                        && reader.read_exact(&mut sound_byte).is_ok()
                    {
                        let sound_format = sound_byte[0] >> 4;
                        meta.audio_codec = Some(match sound_format {
                            10 => AudioCodecSummary::Aac,
                            2 | 14 => AudioCodecSummary::Mp3,
                            0 | 3 => AudioCodecSummary::Pcm,
                            1 => AudioCodecSummary::Adpcm,
                            4..=6 => AudioCodecSummary::Other("Nellymoser".to_string()),
                            7 | 8 => AudioCodecSummary::Other("G.711".to_string()),
                            11 => AudioCodecSummary::Other("Speex".to_string()),
                            other => AudioCodecSummary::Other(format!("FLV#{other}")),
                        });
                    }
                }
            }
            _ => {}
        }

        bytes_scanned = bytes_scanned.saturating_add(11 + data_size + 4);
        if reader.seek(SeekFrom::Start(next_pos)).is_err() {
            break;
        }
    }

    if meta.coded_width.is_none() {
        if let (Some(w), Some(h)) = (meta_width, meta_height) {
            meta.apply_coded_dimensions(w, h);
        }
    }
    if meta.fps.is_none() {
        meta.fps = meta_fps;
    }

    let tail_ts_ms = read_flv_tail_timestamp_ms(reader, tags_start, detected.stream_end);
    meta.duration_ms = match (tail_ts_ms.filter(|&ts| ts > 0), meta_duration_ms) {
        (Some(ts), _) => Some(ts),
        (None, dur) => dur,
    };

    meta
}

fn read_flv_tail_timestamp_ms<R: Read + Seek>(
    reader: &mut R,
    tags_start: u64,
    stream_end: u64,
) -> Option<u64> {
    if stream_end.saturating_sub(tags_start) < 15 {
        return None;
    }
    reader.seek(SeekFrom::Start(stream_end - 4)).ok()?;
    let mut prev_bytes = [0u8; 4];
    reader.read_exact(&mut prev_bytes).ok()?;
    let prev_tag_size = u32::from_be_bytes(prev_bytes) as u64;
    if prev_tag_size < 11 {
        return None;
    }
    let last_tag_pos = stream_end.checked_sub(4)?.checked_sub(prev_tag_size)?;
    if last_tag_pos < tags_start {
        return None;
    }
    reader.seek(SeekFrom::Start(last_tag_pos)).ok()?;
    let mut tag_hdr = [0u8; 11];
    reader.read_exact(&mut tag_hdr).ok()?;
    let data_size = ((tag_hdr[1] as u64) << 16) | ((tag_hdr[2] as u64) << 8) | (tag_hdr[3] as u64);
    if !matches!(tag_hdr[0], 8 | 9 | 18)
        || tag_hdr[8..11] != [0, 0, 0]
        || 11u64.saturating_add(data_size) != prev_tag_size
    {
        return None;
    }
    let ts_lo = ((tag_hdr[4] as u32) << 16) | ((tag_hdr[5] as u32) << 8) | (tag_hdr[6] as u32);
    let ts_ext = tag_hdr[7] as u32;
    Some(((ts_ext << 24) | ts_lo) as u64)
}

fn parse_flv_on_metadata(
    data: &[u8],
    width: &mut Option<u32>,
    height: &mut Option<u32>,
    duration_ms: &mut Option<u64>,
    fps: &mut Option<f64>,
) {
    let mut pos = 0usize;
    let Some(&name_type) = data.get(pos) else {
        return;
    };
    if name_type != 0x02 {
        return;
    }
    pos += 1;
    let Some(name_bytes) = read_amf0_short_string(data, &mut pos) else {
        return;
    };
    if name_bytes != b"onMetaData" {
        return;
    }
    let Some(&val_type) = data.get(pos) else {
        return;
    };
    pos += 1;
    match val_type {
        0x08 => {
            // ECMA Array: 4-byte count hint followed by object properties.
            if pos.checked_add(4).is_none_or(|e| e > data.len()) {
                return;
            }
            pos += 4;
            parse_amf0_object_fields(data, &mut pos, 0, width, height, duration_ms, fps);
        }
        0x03 => {
            parse_amf0_object_fields(data, &mut pos, 0, width, height, duration_ms, fps);
        }
        _ => {}
    }
}

fn read_amf0_short_string<'a>(data: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let len_bytes = data.get(*pos..pos.checked_add(2)?)?;
    let len = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
    *pos += 2;
    let end = pos.checked_add(len)?;
    let slice = data.get(*pos..end)?;
    *pos = end;
    Some(slice)
}

fn parse_amf0_object_fields(
    data: &[u8],
    pos: &mut usize,
    depth: usize,
    width: &mut Option<u32>,
    height: &mut Option<u32>,
    duration_ms: &mut Option<u64>,
    fps: &mut Option<f64>,
) {
    if depth > 4 {
        return;
    }
    for _ in 0..256 {
        let Some(key) = read_amf0_short_string(data, pos) else {
            return;
        };
        if key.is_empty() && data.get(*pos) == Some(&0x09) {
            *pos += 1;
            return;
        }
        let Some(&val_type) = data.get(*pos) else {
            return;
        };
        *pos += 1;
        match val_type {
            0x00 => {
                let Some(num_bytes) = data.get(*pos..pos.saturating_add(8)) else {
                    return;
                };
                *pos += 8;
                let value = f64::from_be_bytes([
                    num_bytes[0],
                    num_bytes[1],
                    num_bytes[2],
                    num_bytes[3],
                    num_bytes[4],
                    num_bytes[5],
                    num_bytes[6],
                    num_bytes[7],
                ]);
                if value.is_finite() && value > 0.0 && depth == 0 {
                    match key {
                        b"width" if value <= u32::MAX as f64 => {
                            *width = Some(value.round() as u32);
                        }
                        b"height" if value <= u32::MAX as f64 => {
                            *height = Some(value.round() as u32);
                        }
                        b"duration" => {
                            let ms = value * 1000.0;
                            if ms.is_finite() && ms <= u64::MAX as f64 {
                                *duration_ms = Some(ms.round() as u64);
                            }
                        }
                        b"framerate" if value <= 240.0 => {
                            *fps = Some(value);
                        }
                        _ => {}
                    }
                }
            }
            0x01 => {
                if *pos + 1 > data.len() {
                    return;
                }
                *pos += 1;
            }
            0x02 => {
                if read_amf0_short_string(data, pos).is_none() {
                    return;
                }
            }
            0x03 => {
                let mut ignored_w = None;
                let mut ignored_h = None;
                let mut ignored_d = None;
                let mut ignored_f = None;
                parse_amf0_object_fields(
                    data,
                    pos,
                    depth + 1,
                    &mut ignored_w,
                    &mut ignored_h,
                    &mut ignored_d,
                    &mut ignored_f,
                );
            }
            0x05 | 0x06 => {}
            0x08 => {
                if pos.checked_add(4).is_none_or(|e| e > data.len()) {
                    return;
                }
                *pos += 4;
                let mut ignored_w = None;
                let mut ignored_h = None;
                let mut ignored_d = None;
                let mut ignored_f = None;
                parse_amf0_object_fields(
                    data,
                    pos,
                    depth + 1,
                    &mut ignored_w,
                    &mut ignored_h,
                    &mut ignored_d,
                    &mut ignored_f,
                );
            }
            0x0A => {
                let Some(cnt_bytes) = data.get(*pos..pos.saturating_add(4)) else {
                    return;
                };
                *pos += 4;
                let count = u32::from_be_bytes([cnt_bytes[0], cnt_bytes[1], cnt_bytes[2], cnt_bytes[3]]);
                for _ in 0..count.min(256) {
                    if !skip_amf0_value(data, pos, depth + 1) {
                        return;
                    }
                }
            }
            0x0B => {
                if pos.checked_add(10).is_none_or(|e| e > data.len()) {
                    return;
                }
                *pos += 10;
            }
            0x0C => {
                let Some(len_bytes) = data.get(*pos..pos.saturating_add(4)) else {
                    return;
                };
                let len = u32::from_be_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]])
                    as usize;
                *pos += 4;
                if pos.checked_add(len).is_none_or(|e| e > data.len()) {
                    return;
                }
                *pos += len;
            }
            _ => return,
        }
    }
}

fn skip_amf0_value(data: &[u8], pos: &mut usize, depth: usize) -> bool {
    if depth > 4 {
        return false;
    }
    let Some(&val_type) = data.get(*pos) else {
        return false;
    };
    *pos += 1;
    match val_type {
        0x00 => {
            *pos = pos.saturating_add(8);
            *pos <= data.len()
        }
        0x01 => {
            *pos = pos.saturating_add(1);
            *pos <= data.len()
        }
        0x02 => read_amf0_short_string(data, pos).is_some(),
        0x05 | 0x06 => true,
        0x0B => {
            *pos = pos.saturating_add(10);
            *pos <= data.len()
        }
        _ => false,
    }
}

fn extract_avcc_first_sps(avcc: &[u8]) -> Option<&[u8]> {
    if avcc.len() < 8 {
        return None;
    }
    let num_sps = avcc[5] & 0x1F;
    if num_sps == 0 {
        return None;
    }
    let sps_len = u16::from_be_bytes([avcc[6], avcc[7]]) as usize;
    if sps_len < 4 {
        return None;
    }
    let nal = avcc.get(8..8usize.checked_add(sps_len)?)?;
    // Strip the NAL header byte (0x67 / type 7) before RBSP parsing.
    nal.get(1..)
}

fn probe_ts_header<R: Read + Seek>(
    reader: &mut R,
    detected: DetectedVideo,
) -> VideoHeaderMetadata {
    let mut meta = VideoHeaderMetadata::empty(VideoFormat::Ts);
    let packet_size = detected.ts_packet_size;
    if packet_size != TS_PACKET_SIZE && packet_size != M2TS_PACKET_SIZE {
        return meta;
    }
    let sync_shift = if packet_size == M2TS_PACKET_SIZE { 4 } else { 0 };
    let available = detected.stream_end.saturating_sub(detected.ts_offset);
    let head_len = available.min(MAX_TS_SCAN_BYTES as u64) as usize;
    let Some(head_buf) = read_exact_bounded(reader, detected.ts_offset, head_len) else {
        return meta;
    };

    let mut pmt_pid: Option<u16> = None;
    let mut video_pid: Option<u16> = None;
    let mut audio_pid: Option<u16> = None;

    for pkt in head_buf.chunks_exact(packet_size) {
        let ts = &pkt[sync_shift..];
        if !is_valid_ts_packet_header(ts) {
            continue;
        }
        let pusi = (ts[1] & 0x40) != 0;
        let pid = (((ts[1] & 0x1F) as u16) << 8) | (ts[2] as u16);
        let Some(payload) = ts_packet_payload(ts) else {
            continue;
        };
        if pid == 0x0000 && pusi && pmt_pid.is_none() {
            pmt_pid = parse_ts_pat(payload);
        } else if Some(pid) == pmt_pid && pusi && video_pid.is_none() && audio_pid.is_none() {
            let parsed = parse_ts_pmt(payload);
            if let Some((vpid, vcodec)) = parsed.video {
                video_pid = Some(vpid);
                meta.has_video_track = true;
                meta.video_codec = Some(vcodec);
            }
            if let Some((apid, acodec)) = parsed.audio {
                audio_pid = Some(apid);
                meta.has_audio_track = true;
                meta.audio_codec = Some(acodec);
            }
            if video_pid.is_some() || audio_pid.is_some() {
                break;
            }
        }
    }

    let pts_pid = video_pid.or(audio_pid);
    let mut first_pts: Option<u64> = None;
    let mut pes_sps_buf: Vec<u8> = Vec::new();
    let mut collecting_sps = false;
    let want_h264_sps = matches!(meta.video_codec, Some(VideoCodecId::H264));

    for pkt in head_buf.chunks_exact(packet_size) {
        let ts = &pkt[sync_shift..];
        if !is_valid_ts_packet_header(ts) {
            continue;
        }
        let pusi = (ts[1] & 0x40) != 0;
        let pid = (((ts[1] & 0x1F) as u16) << 8) | (ts[2] as u16);
        let Some(payload) = ts_packet_payload(ts) else {
            continue;
        };

        if Some(pid) == pts_pid && first_pts.is_none() && pusi {
            first_pts = parse_pes_pts(payload);
        }

        if want_h264_sps && Some(pid) == video_pid {
            if pusi {
                if collecting_sps && !pes_sps_buf.is_empty() {
                    break;
                }
                if let Some(es_data) = parse_pes_payload(payload) {
                    collecting_sps = true;
                    let remaining = MAX_TS_PES_SPS_BYTES.saturating_sub(pes_sps_buf.len());
                    let take = es_data.len().min(remaining);
                    pes_sps_buf.extend_from_slice(&es_data[..take]);
                }
            } else if collecting_sps && pes_sps_buf.len() < MAX_TS_PES_SPS_BYTES {
                let remaining = MAX_TS_PES_SPS_BYTES.saturating_sub(pes_sps_buf.len());
                let take = payload.len().min(remaining);
                pes_sps_buf.extend_from_slice(&payload[..take]);
            }
        }
    }

    if !pes_sps_buf.is_empty() {
        if let Some(sps_rbsp) = find_annexb_h264_sps(&pes_sps_buf) {
            if let Some(info) = parse_h264_sps_dimensions_and_fps(sps_rbsp) {
                meta.apply_coded_dimensions(info.width, info.height);
                meta.fps = info.fps;
            }
        }
    }

    if let (Some(target_pid), Some(start_pts)) = (pts_pid, first_pts) {
        let total_packets = available / (packet_size as u64);
        let tail_packets = (MAX_TS_SCAN_BYTES / packet_size) as u64;
        let skip_packets = total_packets.saturating_sub(tail_packets);
        let tail_start = detected
            .ts_offset
            .saturating_add(skip_packets.saturating_mul(packet_size as u64));
        let tail_len = detected
            .stream_end
            .saturating_sub(tail_start)
            .min(MAX_TS_SCAN_BYTES as u64) as usize;

        if let Some(tail_buf) = read_exact_bounded(reader, tail_start, tail_len) {
            let mut last_pts: Option<u64> = None;
            for pkt in tail_buf.chunks_exact(packet_size) {
                let ts = &pkt[sync_shift..];
                if !is_valid_ts_packet_header(ts) {
                    continue;
                }
                let pusi = (ts[1] & 0x40) != 0;
                let pid = (((ts[1] & 0x1F) as u16) << 8) | (ts[2] as u16);
                if pid == target_pid && pusi {
                    if let Some(payload) = ts_packet_payload(ts) {
                        if let Some(pts) = parse_pes_pts(payload) {
                            last_pts = Some(pts);
                        }
                    }
                }
            }
            if let Some(end_pts) = last_pts {
                let delta = end_pts.wrapping_sub(start_pts) & (PTS_MOD_33 - 1);
                if delta > 0 && delta < PTS_MOD_33 / 2 {
                    meta.duration_ms = Some(delta / 90);
                }
            }
        }
    }

    meta
}

fn ts_packet_payload(ts: &[u8]) -> Option<&[u8]> {
    if ts.len() < TS_PACKET_SIZE {
        return None;
    }
    let afc = (ts[3] >> 4) & 0x03;
    match afc {
        0b01 => ts.get(4..TS_PACKET_SIZE),
        0b11 => {
            let af_len = *ts.get(4)? as usize;
            let payload_start = 5usize.checked_add(af_len)?;
            (payload_start < TS_PACKET_SIZE)
                .then(|| ts.get(payload_start..TS_PACKET_SIZE))
                .flatten()
        }
        _ => None,
    }
}

fn parse_ts_pat(payload: &[u8]) -> Option<u16> {
    let pointer = *payload.first()? as usize;
    let sec = payload.get(1usize.checked_add(pointer)?..)?;
    if sec.len() < 12 || sec[0] != 0x00 {
        return None;
    }
    let section_length = (((sec[1] & 0x0F) as usize) << 8) | (sec[2] as usize);
    if section_length < 9 {
        return None;
    }
    let end = (3 + section_length).min(sec.len()).saturating_sub(4);
    let mut idx = 8usize;
    while idx + 4 <= end {
        let program_number = u16::from_be_bytes([sec[idx], sec[idx + 1]]);
        let pmt_pid = u16::from_be_bytes([sec[idx + 2], sec[idx + 3]]) & 0x1FFF;
        if program_number != 0 && pmt_pid != 0 {
            return Some(pmt_pid);
        }
        idx += 4;
    }
    None
}

struct TsPmtStreams {
    video: Option<(u16, VideoCodecId)>,
    audio: Option<(u16, AudioCodecSummary)>,
}

fn parse_ts_pmt(payload: &[u8]) -> TsPmtStreams {
    let mut out = TsPmtStreams {
        video: None,
        audio: None,
    };
    let Some(&pointer) = payload.first() else {
        return out;
    };
    let Some(sec) = payload.get(1usize.saturating_add(pointer as usize)..) else {
        return out;
    };
    if sec.len() < 16 || sec[0] != 0x02 {
        return out;
    }
    let section_length = (((sec[1] & 0x0F) as usize) << 8) | (sec[2] as usize);
    if section_length < 13 {
        return out;
    }
    let end = (3 + section_length).min(sec.len()).saturating_sub(4);
    let prog_info_len = (((sec[10] & 0x0F) as usize) << 8) | (sec[11] as usize);
    let mut idx = 12usize.saturating_add(prog_info_len);

    while idx + 5 <= end {
        let stream_type = sec[idx];
        let elem_pid = (((sec[idx + 1] & 0x1F) as u16) << 8) | (sec[idx + 2] as u16);
        let es_info_len = (((sec[idx + 3] & 0x0F) as usize) << 8) | (sec[idx + 4] as usize);

        match stream_type {
            0x1B if out.video.is_none() => out.video = Some((elem_pid, VideoCodecId::H264)),
            0x24 if out.video.is_none() => out.video = Some((elem_pid, VideoCodecId::Hevc)),
            0x01 | 0x02 if out.video.is_none() => {
                out.video = Some((elem_pid, VideoCodecId::Other("MPEG-2".to_string())))
            }
            0x0F | 0x11 if out.audio.is_none() => out.audio = Some((elem_pid, AudioCodecSummary::Aac)),
            0x03 | 0x04 if out.audio.is_none() => out.audio = Some((elem_pid, AudioCodecSummary::Mp3)),
            0x80 if out.audio.is_none() => out.audio = Some((elem_pid, AudioCodecSummary::Pcm)),
            0x81 if out.audio.is_none() => {
                out.audio = Some((elem_pid, AudioCodecSummary::Other("AC-3".to_string())))
            }
            _ => {}
        }

        idx = idx.saturating_add(5).saturating_add(es_info_len);
    }

    out
}

fn parse_pes_pts(payload: &[u8]) -> Option<u64> {
    if payload.len() < 14 || payload[0..3] != [0x00, 0x00, 0x01] {
        return None;
    }
    let pts_dts_flags = (payload[7] >> 6) & 0x03;
    let header_data_len = payload[8] as usize;
    if (pts_dts_flags & 0x02) == 0 || header_data_len < 5 {
        return None;
    }
    let b = &payload[9..14];
    if (b[0] & 0x01) != 1 || (b[2] & 0x01) != 1 || (b[4] & 0x01) != 1 {
        return None;
    }
    let pts = (((b[0] >> 1) as u64 & 0x07) << 30)
        | ((b[1] as u64) << 22)
        | (((b[2] >> 1) as u64) << 15)
        | ((b[3] as u64) << 7)
        | ((b[4] >> 1) as u64);
    Some(pts)
}

fn parse_pes_payload(payload: &[u8]) -> Option<&[u8]> {
    if payload.len() < 9 || payload[0..3] != [0x00, 0x00, 0x01] {
        return None;
    }
    let header_data_len = payload[8] as usize;
    payload.get(9usize.checked_add(header_data_len)?..)
}

fn find_annexb_h264_sps(bytes: &[u8]) -> Option<&[u8]> {
    let mut i = 0usize;
    while i + 4 <= bytes.len() {
        let (sc_len, nal_start) = if bytes[i] == 0 && bytes[i + 1] == 0 && bytes[i + 2] == 1 {
            (3, i + 3)
        } else if i + 4 < bytes.len()
            && bytes[i] == 0
            && bytes[i + 1] == 0
            && bytes[i + 2] == 0
            && bytes[i + 3] == 1
        {
            (4, i + 4)
        } else {
            i += 1;
            continue;
        };

        if let Some(&nal_hdr) = bytes.get(nal_start) {
            if (nal_hdr & 0x1F) == 7 {
                // Find the next start code to bound this SPS NAL unit.
                let mut end = bytes.len();
                let mut scan = nal_start + 1;
                while scan + 3 <= bytes.len() {
                    if bytes[scan] == 0
                        && bytes[scan + 1] == 0
                        && (bytes[scan + 2] == 1
                            || (scan + 3 < bytes.len()
                                && bytes[scan + 2] == 0
                                && bytes[scan + 3] == 1))
                    {
                        end = scan;
                        break;
                    }
                    scan += 1;
                }
                return bytes.get(nal_start + 1..end);
            }
        }
        i += sc_len;
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct H264SpsSummary {
    pub width: u32,
    pub height: u32,
    pub fps: Option<f64>,
}

struct BitReader<'a> {
    bytes: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7 - (self.bit_pos % 8);
        let byte = *self.bytes.get(byte_idx)?;
        self.bit_pos += 1;
        Some(((byte >> bit_idx) & 1) as u32)
    }

    fn read_bits(&mut self, count: usize) -> Option<u32> {
        if count > 32 {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..count {
            val = (val << 1) | self.read_bit()?;
        }
        Some(val)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(zeros)?;
        (1u32.checked_shl(zeros as u32))?
            .checked_sub(1)?
            .checked_add(suffix)
    }

    fn read_se(&mut self) -> Option<i32> {
        let code = self.read_ue()?;
        if (code & 1) == 1 {
            Some(((code / 2) + 1) as i32)
        } else {
            Some(-((code / 2) as i32))
        }
    }

    fn skip_scaling_list(&mut self, size: usize) -> Option<()> {
        let mut last_scale = 8i32;
        let mut next_scale = 8i32;
        for _ in 0..size {
            if next_scale != 0 {
                let delta = self.read_se()?;
                if !(-128..=127).contains(&delta) {
                    return None;
                }
                next_scale = (last_scale + delta).rem_euclid(256);
            }
            if next_scale != 0 {
                last_scale = next_scale;
            }
        }
        Some(())
    }
}

/// Parses an H.264 SPS payload (excluding the 1-byte NAL header) into cropped display
/// dimensions and optional VUI frame rate.
pub(crate) fn parse_h264_sps_dimensions_and_fps(sps_payload: &[u8]) -> Option<H264SpsSummary> {
    let mut rbsp = Vec::with_capacity(sps_payload.len().min(MAX_H264_RBSP_BYTES));
    let mut zeros = 0usize;
    for &byte in sps_payload {
        if rbsp.len() >= MAX_H264_RBSP_BYTES {
            break;
        }
        if zeros == 2 && byte == 0x03 {
            zeros = 0;
            continue;
        }
        if byte == 0x00 {
            zeros = (zeros + 1).min(2);
        } else {
            zeros = 0;
        }
        rbsp.push(byte);
    }

    let mut br = BitReader::new(&rbsp);
    let profile_idc = br.read_bits(8)?;
    let _constraint_flags = br.read_bits(8)?;
    let _level_idc = br.read_bits(8)?;
    let _sps_id = br.read_ue()?;

    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane_flag = 0u32;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = br.read_ue()?;
        if chroma_format_idc == 3 {
            separate_colour_plane_flag = br.read_bit()?;
        }
        let _bit_depth_luma_minus8 = br.read_ue()?;
        let _bit_depth_chroma_minus8 = br.read_ue()?;
        let _qpprime_y_zero = br.read_bit()?;
        let scaling_matrix_present = br.read_bit()?;
        if scaling_matrix_present == 1 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if br.read_bit()? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    br.skip_scaling_list(size)?;
                }
            }
        }
    }

    let _log2_max_frame_num_minus4 = br.read_ue()?;
    let pic_order_cnt_type = br.read_ue()?;
    if pic_order_cnt_type == 0 {
        let _log2_max_poc_lsb_minus4 = br.read_ue()?;
    } else if pic_order_cnt_type == 1 {
        let _delta_pic_order_always_zero = br.read_bit()?;
        let _offset_for_non_ref_pic = br.read_se()?;
        let _offset_for_top_to_bottom = br.read_se()?;
        let num_ref = br.read_ue()?;
        if num_ref > 255 {
            return None;
        }
        for _ in 0..num_ref {
            let _offset = br.read_se()?;
        }
    }

    let _max_num_ref_frames = br.read_ue()?;
    let _gaps_in_frame_num_allowed = br.read_bit()?;
    let pic_width_in_mbs_minus1 = br.read_ue()?;
    let pic_height_in_map_units_minus1 = br.read_ue()?;
    let frame_mbs_only_flag = br.read_bit()?;
    if frame_mbs_only_flag == 0 {
        let _mb_adaptive_frame_field = br.read_bit()?;
    }
    let _direct_8x8_inference = br.read_bit()?;

    let frame_cropping_flag = br.read_bit()?;
    let (crop_left, crop_right, crop_top, crop_bottom) = if frame_cropping_flag == 1 {
        (br.read_ue()?, br.read_ue()?, br.read_ue()?, br.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };

    let chroma_array_type = if separate_colour_plane_flag == 1 {
        0
    } else {
        chroma_format_idc
    };
    let (crop_unit_x, crop_unit_y) = match chroma_array_type {
        0 => (1u32, 2 - frame_mbs_only_flag),
        1 => (2u32, 2 * (2 - frame_mbs_only_flag)),
        2 => (2u32, 2 - frame_mbs_only_flag),
        3 => (1u32, 2 - frame_mbs_only_flag),
        _ => return None,
    };

    let coded_w = pic_width_in_mbs_minus1.checked_add(1)?.checked_mul(16)?;
    let coded_h = (2 - frame_mbs_only_flag)
        .checked_mul(pic_height_in_map_units_minus1.checked_add(1)?)?
        .checked_mul(16)?;
    let crop_x = crop_left.checked_add(crop_right)?.checked_mul(crop_unit_x)?;
    let crop_y = crop_top.checked_add(crop_bottom)?.checked_mul(crop_unit_y)?;
    let width = coded_w.checked_sub(crop_x).filter(|&w| w > 0)?;
    let height = coded_h.checked_sub(crop_y).filter(|&h| h > 0)?;

    let fps = parse_h264_vui_fps(&mut br);
    Some(H264SpsSummary { width, height, fps })
}

fn parse_h264_vui_fps(br: &mut BitReader<'_>) -> Option<f64> {
    if br.read_bit()? == 0 {
        return None;
    }
    if br.read_bit()? == 1 {
        let aspect_ratio_idc = br.read_bits(8)?;
        if aspect_ratio_idc == 255 {
            let _sar_w = br.read_bits(16)?;
            let _sar_h = br.read_bits(16)?;
        }
    }
    if br.read_bit()? == 1 {
        let _overscan_appropriate = br.read_bit()?;
    }
    if br.read_bit()? == 1 {
        let _video_format = br.read_bits(3)?;
        let _video_full_range = br.read_bit()?;
        if br.read_bit()? == 1 {
            let _colour_primaries = br.read_bits(8)?;
            let _transfer_chars = br.read_bits(8)?;
            let _matrix_coeffs = br.read_bits(8)?;
        }
    }
    if br.read_bit()? == 1 {
        let _chroma_sample_loc_top = br.read_ue()?;
        let _chroma_sample_loc_bottom = br.read_ue()?;
    }
    if br.read_bit()? == 1 {
        let num_units_in_tick = br.read_bits(32)?;
        let time_scale = br.read_bits(32)?;
        if num_units_in_tick > 0 && time_scale > 0 {
            let fps = (time_scale as f64) / (2.0 * (num_units_in_tick as f64));
            if fps.is_finite() && fps > 0.0 && fps <= 240.0 {
                return Some(fps);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BitWriter {
        bytes: Vec<u8>,
        cur: u8,
        bits_in_cur: u8,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                cur: 0,
                bits_in_cur: 0,
            }
        }

        fn push_bit(&mut self, bit: u32) {
            self.cur = (self.cur << 1) | ((bit & 1) as u8);
            self.bits_in_cur += 1;
            if self.bits_in_cur == 8 {
                self.bytes.push(self.cur);
                self.cur = 0;
                self.bits_in_cur = 0;
            }
        }

        fn push_bits(&mut self, val: u32, count: usize) {
            for i in (0..count).rev() {
                self.push_bit((val >> i) & 1);
            }
        }

        fn push_ue(&mut self, val: u32) {
            let code = val + 1;
            let len = 32 - code.leading_zeros() as usize;
            for _ in 0..(len - 1) {
                self.push_bit(0);
            }
            self.push_bits(code, len);
        }

        fn finish(mut self) -> Vec<u8> {
            if self.bits_in_cur > 0 {
                self.cur <<= 8 - self.bits_in_cur;
                self.bytes.push(self.cur);
            }
            self.bytes
        }
    }

    fn build_h264_sps_nal(
        width_mbs: u32,
        height_mbs: u32,
        crop_right_px: u32,
        crop_bottom_px: u32,
        fps: Option<(u32, u32)>,
    ) -> Vec<u8> {
        let mut bw = BitWriter::new();
        bw.push_bits(66, 8); // Baseline profile
        bw.push_bits(0xC0, 8);
        bw.push_bits(40, 8); // Level 4.0
        bw.push_ue(0); // sps_id
        bw.push_ue(0); // log2_max_frame_num_minus4
        bw.push_ue(0); // pic_order_cnt_type
        bw.push_ue(0); // log2_max_poc_lsb_minus4
        bw.push_ue(1); // max_num_ref_frames
        bw.push_bit(0); // gaps_in_frame_num_value_allowed_flag
        bw.push_ue(width_mbs - 1);
        bw.push_ue(height_mbs - 1);
        bw.push_bit(1); // frame_mbs_only_flag
        bw.push_bit(1); // direct_8x8_inference_flag

        if crop_right_px > 0 || crop_bottom_px > 0 {
            bw.push_bit(1);
            bw.push_ue(0);
            bw.push_ue(crop_right_px / 2);
            bw.push_ue(0);
            bw.push_ue(crop_bottom_px / 2);
        } else {
            bw.push_bit(0);
        }

        if let Some((num_units, time_scale)) = fps {
            bw.push_bit(1); // vui_parameters_present_flag
            bw.push_bit(0); // aspect_ratio_info
            bw.push_bit(0); // overscan_info
            bw.push_bit(0); // video_signal_type
            bw.push_bit(0); // chroma_loc_info
            bw.push_bit(1); // timing_info_present_flag
            bw.push_bits(num_units, 32);
            bw.push_bits(time_scale, 32);
            bw.push_bit(1); // fixed_frame_rate_flag
        } else {
            bw.push_bit(0);
        }

        let rbsp = bw.finish();
        let mut nal = vec![0x67];
        let mut zeros = 0usize;
        for byte in rbsp {
            if zeros == 2 && byte <= 0x03 {
                nal.push(0x03);
                zeros = 0;
            }
            if byte == 0x00 {
                zeros = (zeros + 1).min(2);
            } else {
                zeros = 0;
            }
            nal.push(byte);
        }
        nal
    }

    fn box_wrap(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(box_type);
        out.extend_from_slice(payload);
        out
    }

    fn build_ftyp(major: &[u8; 4], compat: &[&[u8; 4]]) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(major);
        p.extend_from_slice(&0u32.to_be_bytes());
        for brand in compat {
            p.extend_from_slice(*brand);
        }
        box_wrap(b"ftyp", &p)
    }

    fn build_tkhd_v0(matrix_a: i32, matrix_b: i32, width: u32, height: u32) -> Vec<u8> {
        let mut p = vec![0u8; 84];
        p[0] = 0; // version 0
        p[40..44].copy_from_slice(&matrix_a.to_be_bytes());
        p[44..48].copy_from_slice(&matrix_b.to_be_bytes());
        p[76..80].copy_from_slice(&(width << 16).to_be_bytes());
        p[80..84].copy_from_slice(&(height << 16).to_be_bytes());
        box_wrap(b"tkhd", &p)
    }

    fn build_mvhd_v0(timescale: u32, duration: u32) -> Vec<u8> {
        let mut p = vec![0u8; 100];
        p[12..16].copy_from_slice(&timescale.to_be_bytes());
        p[16..20].copy_from_slice(&duration.to_be_bytes());
        box_wrap(b"mvhd", &p)
    }

    fn build_mdhd_v0(timescale: u32, duration: u32) -> Vec<u8> {
        let mut p = vec![0u8; 24];
        p[12..16].copy_from_slice(&timescale.to_be_bytes());
        p[16..20].copy_from_slice(&duration.to_be_bytes());
        box_wrap(b"mdhd", &p)
    }

    fn build_hdlr(handler: &[u8; 4]) -> Vec<u8> {
        let mut p = vec![0u8; 24];
        p[8..12].copy_from_slice(handler);
        box_wrap(b"hdlr", &p)
    }

    fn build_visual_stsd(fourcc: &[u8; 4], width: u16, height: u16) -> Vec<u8> {
        let mut entry = vec![0u8; 78];
        entry[24..26].copy_from_slice(&width.to_be_bytes());
        entry[26..28].copy_from_slice(&height.to_be_bytes());
        let sample_box = box_wrap(fourcc, &entry);
        let mut p = Vec::new();
        p.extend_from_slice(&[0u8; 4]);
        p.extend_from_slice(&1u32.to_be_bytes());
        p.extend_from_slice(&sample_box);
        box_wrap(b"stsd", &p)
    }

    fn build_audio_stsd(fourcc: &[u8; 4]) -> Vec<u8> {
        let entry = vec![0u8; 28];
        let sample_box = box_wrap(fourcc, &entry);
        let mut p = Vec::new();
        p.extend_from_slice(&[0u8; 4]);
        p.extend_from_slice(&1u32.to_be_bytes());
        p.extend_from_slice(&sample_box);
        box_wrap(b"stsd", &p)
    }

    fn build_stts(sample_count: u32, sample_delta: u32) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&[0u8; 4]);
        p.extend_from_slice(&1u32.to_be_bytes());
        p.extend_from_slice(&sample_count.to_be_bytes());
        p.extend_from_slice(&sample_delta.to_be_bytes());
        box_wrap(b"stts", &p)
    }

    type TestVideoTrack<'a> = (&'a [u8; 4], u16, u16, (i32, i32), u32, u32);

    fn build_isobmff_sample(
        major: &[u8; 4],
        compat: &[&[u8; 4]],
        video: Option<TestVideoTrack<'_>>,
        audio: Option<&[u8; 4]>,
    ) -> Vec<u8> {
        let mut moov_payload = build_mvhd_v0(1000, 5000);
        if let Some((vfourcc, vw, vh, (ma, mb), sample_count, sample_delta)) = video {
            let mut stbl_p = build_visual_stsd(vfourcc, vw, vh);
            stbl_p.extend_from_slice(&build_stts(sample_count, sample_delta));
            let minf = box_wrap(b"minf", &box_wrap(b"stbl", &stbl_p));
            let mut mdia_p = build_mdhd_v0(30_000, sample_count * sample_delta);
            mdia_p.extend_from_slice(&build_hdlr(b"vide"));
            mdia_p.extend_from_slice(&minf);
            let mut trak_p = build_tkhd_v0(ma, mb, vw as u32, vh as u32);
            trak_p.extend_from_slice(&box_wrap(b"mdia", &mdia_p));
            moov_payload.extend_from_slice(&box_wrap(b"trak", &trak_p));
        }
        if let Some(afourcc) = audio {
            let minf = box_wrap(b"minf", &box_wrap(b"stbl", &build_audio_stsd(afourcc)));
            let mut mdia_p = build_mdhd_v0(48_000, 240_000);
            mdia_p.extend_from_slice(&build_hdlr(b"soun"));
            mdia_p.extend_from_slice(&minf);
            let mut trak_p = build_tkhd_v0(0x0001_0000, 0, 0, 0);
            trak_p.extend_from_slice(&box_wrap(b"mdia", &mdia_p));
            moov_payload.extend_from_slice(&box_wrap(b"trak", &trak_p));
        }
        let mut out = if major == b"NONE" {
            Vec::new()
        } else {
            build_ftyp(major, compat)
        };
        out.extend_from_slice(&box_wrap(b"moov", &moov_payload));
        out
    }

    fn ebml_vint_size(size: usize) -> Vec<u8> {
        if size < 0x7F {
            vec![0x80 | (size as u8)]
        } else if size < 0x3FFF {
            let v = (size as u16) | 0x4000;
            v.to_be_bytes().to_vec()
        } else {
            let v = (size as u32) | 0x2000_0000;
            v.to_be_bytes().to_vec()
        }
    }

    fn ebml_elem(id: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(id);
        out.extend_from_slice(&ebml_vint_size(payload.len()));
        out.extend_from_slice(payload);
        out
    }

    fn build_ebml_sample(
        doc_type: &str,
        include_video: bool,
        include_audio: bool,
        use_seek_head_after_cluster: bool,
    ) -> Vec<u8> {
        let header = ebml_elem(&[0x1A, 0x45, 0xDF, 0xA3], &ebml_elem(&[0x42, 0x82], doc_type.as_bytes()));

        let mut info_p = ebml_elem(&[0x2A, 0xD7, 0xB1], &1_000_000u32.to_be_bytes());
        info_p.extend_from_slice(&ebml_elem(&[0x44, 0x89], &4200.0f64.to_be_bytes()));
        let info = ebml_elem(&[0x15, 0x49, 0xA9, 0x66], &info_p);

        let mut tracks_p = Vec::new();
        if include_video {
            let mut video_el = ebml_elem(&[0xB0], &1280u16.to_be_bytes());
            video_el.extend_from_slice(&ebml_elem(&[0xBA], &720u16.to_be_bytes()));
            let mut entry = ebml_elem(&[0x83], &[1u8]);
            entry.extend_from_slice(&ebml_elem(&[0x23, 0xE3, 0x83], &33_333_333u32.to_be_bytes()));
            let codec = if doc_type == "webm" { "V_VP9" } else { "V_MPEG4/ISO/AVC" };
            entry.extend_from_slice(&ebml_elem(&[0x86], codec.as_bytes()));
            entry.extend_from_slice(&ebml_elem(&[0xE0], &video_el));
            tracks_p.extend_from_slice(&ebml_elem(&[0xAE], &entry));
        }
        if include_audio {
            let mut entry = ebml_elem(&[0x83], &[2u8]);
            let codec = if doc_type == "webm" { "A_OPUS" } else { "A_AAC" };
            entry.extend_from_slice(&ebml_elem(&[0x86], codec.as_bytes()));
            tracks_p.extend_from_slice(&ebml_elem(&[0xAE], &entry));
        }
        let tracks = ebml_elem(&[0x16, 0x54, 0xAE, 0x6B], &tracks_p);

        let seg_payload = if use_seek_head_after_cluster {
            let cluster = ebml_elem(&[0x1F, 0x43, 0xB6, 0x75], &[0u8; 32]);
            let make_seek = |id: &[u8; 4], pos: u8| {
                let mut s = ebml_elem(&[0x53, 0xAB], id);
                s.extend_from_slice(&ebml_elem(&[0x53, 0xAC], &[pos]));
                ebml_elem(&[0x4D, 0xBB], &s)
            };
            let placeholder_len = make_seek(&[0x15, 0x49, 0xA9, 0x66], 0).len()
                + make_seek(&[0x16, 0x54, 0xAE, 0x6B], 0).len();
            let seek_head_len = 4 + 1 + placeholder_len;
            let info_rel = (seek_head_len + cluster.len()) as u8;
            let tracks_rel = info_rel + (info.len() as u8);
            let mut sh_p = make_seek(&[0x15, 0x49, 0xA9, 0x66], info_rel);
            sh_p.extend_from_slice(&make_seek(&[0x16, 0x54, 0xAE, 0x6B], tracks_rel));
            let mut seg = ebml_elem(&[0x11, 0x4D, 0x9B, 0x74], &sh_p);
            seg.extend_from_slice(&cluster);
            seg.extend_from_slice(&info);
            seg.extend_from_slice(&tracks);
            seg
        } else {
            let mut seg = info;
            seg.extend_from_slice(&tracks);
            seg
        };

        let mut out = header;
        out.extend_from_slice(&ebml_elem(&[0x18, 0x53, 0x80, 0x67], &seg_payload));
        out
    }

    fn build_avi_sample() -> Vec<u8> {
        let mut avih = vec![0u8; 56];
        avih[0..4].copy_from_slice(&40_000u32.to_le_bytes()); // 25 fps fallback
        avih[16..20].copy_from_slice(&100u32.to_le_bytes());
        avih[32..36].copy_from_slice(&640u32.to_le_bytes());
        avih[36..40].copy_from_slice(&480u32.to_le_bytes());

        let mut vstrh = vec![0u8; 56];
        vstrh[0..4].copy_from_slice(b"vids");
        vstrh[4..8].copy_from_slice(b"MJPG");
        vstrh[20..24].copy_from_slice(&1u32.to_le_bytes());
        vstrh[24..28].copy_from_slice(&25u32.to_le_bytes());
        vstrh[32..36].copy_from_slice(&75u32.to_le_bytes());

        let mut vstrf = vec![0u8; 40];
        vstrf[0..4].copy_from_slice(&40u32.to_le_bytes());
        vstrf[4..8].copy_from_slice(&640i32.to_le_bytes());
        vstrf[8..12].copy_from_slice(&(-360i32).to_le_bytes()); // top-down negative height
        vstrf[16..20].copy_from_slice(b"MJPG");

        let mut vstrl_p = Vec::new();
        vstrl_p.extend_from_slice(b"strl");
        vstrl_p.extend_from_slice(b"strh");
        vstrl_p.extend_from_slice(&(vstrh.len() as u32).to_le_bytes());
        vstrl_p.extend_from_slice(&vstrh);
        vstrl_p.extend_from_slice(b"strf");
        vstrl_p.extend_from_slice(&(vstrf.len() as u32).to_le_bytes());
        vstrl_p.extend_from_slice(&vstrf);

        let mut astrh = vec![0u8; 56];
        astrh[0..4].copy_from_slice(b"auds");
        let mut astrf = vec![0u8; 16];
        astrf[0..2].copy_from_slice(&0x0001u16.to_le_bytes()); // PCM

        let mut astrl_p = Vec::new();
        astrl_p.extend_from_slice(b"strl");
        astrl_p.extend_from_slice(b"strh");
        astrl_p.extend_from_slice(&(astrh.len() as u32).to_le_bytes());
        astrl_p.extend_from_slice(&astrh);
        astrl_p.extend_from_slice(b"strf");
        astrl_p.extend_from_slice(&(astrf.len() as u32).to_le_bytes());
        astrl_p.extend_from_slice(&astrf);

        let mut hdrl_p = Vec::new();
        hdrl_p.extend_from_slice(b"hdrl");
        hdrl_p.extend_from_slice(b"avih");
        hdrl_p.extend_from_slice(&(avih.len() as u32).to_le_bytes());
        hdrl_p.extend_from_slice(&avih);
        hdrl_p.extend_from_slice(b"LIST");
        hdrl_p.extend_from_slice(&(vstrl_p.len() as u32).to_le_bytes());
        hdrl_p.extend_from_slice(&vstrl_p);
        hdrl_p.extend_from_slice(b"LIST");
        hdrl_p.extend_from_slice(&(astrl_p.len() as u32).to_le_bytes());
        hdrl_p.extend_from_slice(&astrl_p);

        let mut body = Vec::new();
        body.extend_from_slice(b"AVI ");
        body.extend_from_slice(b"LIST");
        body.extend_from_slice(&(hdrl_p.len() as u32).to_le_bytes());
        body.extend_from_slice(&hdrl_p);

        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    fn build_gif_sample(delays_cs: &[u16]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"GIF89a");
        out.extend_from_slice(&320u16.to_le_bytes());
        out.extend_from_slice(&240u16.to_le_bytes());
        out.push(0x00); // no GCT
        out.push(0x00);
        out.push(0x00);
        for &delay in delays_cs {
            out.extend_from_slice(&[0x21, 0xF9, 0x04, 0x00]);
            out.extend_from_slice(&delay.to_le_bytes());
            out.extend_from_slice(&[0x00, 0x00]);
            out.push(0x2C);
            out.extend_from_slice(&[0, 0, 0, 0, 10, 0, 10, 0, 0]);
            out.push(0x02); // LZW min code size
            out.push(0x03); // sub-block length
            out.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
            out.push(0x00); // sub-block terminator
        }
        out.push(0x3B);
        out
    }

    fn write_flv_tag(out: &mut Vec<u8>, tag_type: u8, ts_ms: u32, payload: &[u8]) {
        let sz = payload.len() as u32;
        out.push(tag_type);
        out.push(((sz >> 16) & 0xFF) as u8);
        out.push(((sz >> 8) & 0xFF) as u8);
        out.push((sz & 0xFF) as u8);
        out.push(((ts_ms >> 16) & 0xFF) as u8);
        out.push(((ts_ms >> 8) & 0xFF) as u8);
        out.push((ts_ms & 0xFF) as u8);
        out.push(((ts_ms >> 24) & 0xFF) as u8);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(payload);
        out.extend_from_slice(&(11 + sz).to_be_bytes());
    }

    fn build_flv_sample() -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"FLV\x01\x05"); // audio + video
        out.extend_from_slice(&9u32.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());

        // onMetaData ECMA array with duration fallback
        let mut meta = vec![0x02, 0x00, 10];
        meta.extend_from_slice(b"onMetaData");
        meta.push(0x08);
        meta.extend_from_slice(&1u32.to_be_bytes());
        meta.extend_from_slice(&[0x00, 8]);
        meta.extend_from_slice(b"duration");
        meta.push(0x00);
        meta.extend_from_slice(&9.5f64.to_be_bytes());
        meta.extend_from_slice(&[0x00, 0x00, 0x09]);
        write_flv_tag(&mut out, 18, 0, &meta);

        // AVC sequence header with 1920x1080 SPS (68 MB rows = 1088, cropped bottom 8 px)
        let sps = build_h264_sps_nal(120, 68, 0, 8, Some((1, 60)));
        let mut avcc = vec![1, 66, 0xC0, 40, 0xFF, 0xE1];
        avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&sps);
        avcc.push(0); // 0 PPS
        let mut video_tag = vec![0x17, 0x00, 0x00, 0x00, 0x00];
        video_tag.extend_from_slice(&avcc);
        write_flv_tag(&mut out, 9, 0, &video_tag);

        // Audio tag (AAC)
        write_flv_tag(&mut out, 8, 2500, &[0xAF, 0x00, 0x12, 0x10]);
        out
    }

    fn encode_pes_pts(pts: u64) -> [u8; 5] {
        [
            0x20 | ((((pts >> 30) & 0x07) as u8) << 1) | 0x01,
            ((pts >> 22) & 0xFF) as u8,
            ((((pts >> 15) & 0x7F) as u8) << 1) | 0x01,
            ((pts >> 7) & 0xFF) as u8,
            (((pts & 0x7F) as u8) << 1) | 0x01,
        ]
    }

    fn build_ts_packet(pid: u16, pusi: bool, payload: &[u8], m2ts: bool) -> Vec<u8> {
        let mut pkt = Vec::with_capacity(if m2ts { 192 } else { 188 });
        if m2ts {
            pkt.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        }
        pkt.push(0x47);
        pkt.push((if pusi { 0x40 } else { 0x00 }) | ((pid >> 8) as u8 & 0x1F));
        pkt.push((pid & 0xFF) as u8);
        pkt.push(0x10); // payload only
        let copy_len = payload.len().min(184);
        pkt.extend_from_slice(&payload[..copy_len]);
        pkt.resize(if m2ts { 192 } else { 188 }, 0xFF);
        pkt
    }

    fn build_ts_sample(m2ts: bool, first_pts: u64, last_pts: u64) -> Vec<u8> {
        let mut out = Vec::new();
        // PAT -> PMT PID 0x1000
        let pat = [
            0x00, // pointer
            0x00, // table_id
            0xB0, 0x0D, // section_length = 13
            0x00, 0x01, // transport_stream_id
            0xC1, 0x00, 0x00,
            0x00, 0x01, // program_number = 1
            0xF0, 0x00, // pmt_pid = 0x1000
            0x00, 0x00, 0x00, 0x00, // CRC placeholder
        ];
        out.extend_from_slice(&build_ts_packet(0x0000, true, &pat, m2ts));

        // PMT -> H.264 PID 0x0100, AAC PID 0x0101
        let pmt = [
            0x00, // pointer
            0x02, // table_id
            0xB0, 0x17, // section_length = 23
            0x00, 0x01, // program_number
            0xC1, 0x00, 0x00,
            0xE1, 0x00, // PCR PID
            0xF0, 0x00, // program_info_length = 0
            0x1B, 0xE1, 0x00, 0xF0, 0x00, // H.264
            0x0F, 0xE1, 0x01, 0xF0, 0x00, // AAC
            0x00, 0x00, 0x00, 0x00, // CRC placeholder
        ];
        out.extend_from_slice(&build_ts_packet(0x1000, true, &pmt, m2ts));

        // First video PES with PTS and Annex-B 1280x720 SPS
        let sps = build_h264_sps_nal(80, 45, 0, 0, Some((1, 50)));
        let mut pes1 = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05];
        pes1.extend_from_slice(&encode_pes_pts(first_pts));
        pes1.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        pes1.extend_from_slice(&sps);
        pes1.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C, 0x80]);
        out.extend_from_slice(&build_ts_packet(0x0100, true, &pes1, m2ts));

        // Filler packet + final video PES with last_pts (5 packets total)
        out.extend_from_slice(&build_ts_packet(0x0100, false, &[0x00; 10], m2ts));
        let mut pes_last = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0x80, 0x05];
        pes_last.extend_from_slice(&encode_pes_pts(last_pts));
        out.extend_from_slice(&build_ts_packet(0x0100, true, &pes_last, m2ts));
        out
    }

    #[test]
    fn video_catalog_and_matrix_counts_and_serde() {
        assert_eq!(VideoFormat::ALL.len(), 9);
        assert_eq!(VideoFormat::CORE_TWO_WAY.len(), 6);
        assert_eq!(VideoFormat::INPUT_ONLY.len(), 3);

        let matrix = VideoCapabilityMatrix::default();
        assert_eq!(matrix.formats.len(), 9);
        assert_eq!(matrix.pairs.len(), 48);

        let parsed: VideoFormat = VideoFormat::deserialize(
            serde::de::value::StrDeserializer::<serde::de::value::Error>::new("3gp"),
        )
        .expect("deserialize 3gp");
        assert_eq!(parsed, VideoFormat::ThreeGp);

        for fmt in VideoFormat::ALL {
            assert!(!matrix.is_pair_supported(fmt, fmt));
            for rescue in VideoFormat::INPUT_ONLY {
                assert!(!matrix.is_pair_supported(fmt, rescue));
                assert!(!matrix.get_supported_targets(fmt).contains(&rescue));
            }
        }

        let gif_pair = matrix
            .pairs
            .iter()
            .find(|p| p.source_format == VideoFormat::Mp4 && p.target_format == VideoFormat::Gif)
            .expect("mp4->gif pair");
        assert!(gif_pair.configurable_options.iter().any(|o| o.id == "gifLoop"));
        assert!(!gif_pair.configurable_options.iter().any(|o| o.id == "muteAudio"));

        let mp4_pair = matrix
            .pairs
            .iter()
            .find(|p| p.source_format == VideoFormat::Mkv && p.target_format == VideoFormat::Mp4)
            .expect("mkv->mp4 pair");
        assert!(mp4_pair.configurable_options.iter().any(|o| o.id == "muteAudio"));
        assert!(!mp4_pair.configurable_options.iter().any(|o| o.id == "gifLoop"));
        assert!(mp4_pair.configurable_options.iter().any(|o| o.id == "stripMetadata"));
    }

    #[test]
    fn sniffs_all_nine_formats_ignoring_extensions_and_rejects_false_positives() {
        let mp4 = build_isobmff_sample(b"isom", &[b"mp42"], Some((b"avc1", 640, 360, (0x10000, 0), 30, 1000)), None);
        assert_eq!(detect_video_format_from_bytes(&mp4, Some("video.txt")), Some(VideoFormat::Mp4));

        let mov = build_isobmff_sample(b"qt  ", &[b"qt  "], Some((b"hvc1", 640, 360, (0x10000, 0), 30, 1000)), None);
        assert_eq!(detect_video_format_from_bytes(&mov, Some("clip.mp4")), Some(VideoFormat::Mov));

        let legacy_mov = build_isobmff_sample(b"NONE", &[], Some((b"avc1", 640, 360, (0x10000, 0), 30, 1000)), None);
        assert_eq!(detect_video_format_from_bytes(&legacy_mov, Some("old.bin")), Some(VideoFormat::Mov));

        let legacy_qt_audio_only = build_isobmff_sample(b"NONE", &[], None, Some(b"sowt"));
        assert_eq!(detect_video_format_from_bytes(&legacy_qt_audio_only, Some("snd.mov")), None);

        let three_gp = build_isobmff_sample(b"3gp5", &[b"isom"], Some((b"avc1", 320, 240, (0x10000, 0), 15, 2000)), None);
        assert_eq!(detect_video_format_from_bytes(&three_gp, Some("cam.bin")), Some(VideoFormat::ThreeGp));

        let f4v = build_isobmff_sample(b"f4v ", &[b"isom"], Some((b"avc1", 320, 240, (0x10000, 0), 30, 1000)), None);
        assert_eq!(detect_video_format_from_bytes(&f4v, Some("stream.mp4")), Some(VideoFormat::Flv));

        let mkv = build_ebml_sample("matroska", true, true, false);
        assert_eq!(detect_video_format_from_bytes(&mkv, Some("clip.avi")), Some(VideoFormat::Mkv));

        let webm = build_ebml_sample("webm", true, true, false);
        assert_eq!(detect_video_format_from_bytes(&webm, Some("clip.mkv")), Some(VideoFormat::Webm));

        let avi = build_avi_sample();
        assert_eq!(detect_video_format_from_bytes(&avi, Some("old.mp4")), Some(VideoFormat::Avi));

        let gif = build_gif_sample(&[10, 10]);
        assert_eq!(detect_video_format_from_bytes(&gif, Some("anim.bin")), Some(VideoFormat::Gif));

        let flv = build_flv_sample();
        assert_eq!(detect_video_format_from_bytes(&flv, Some("dump.txt")), Some(VideoFormat::Flv));

        let ts = build_ts_sample(false, 0, 90_000 * 3);
        assert_eq!(detect_video_format_from_bytes(&ts, Some("stream.bin")), Some(VideoFormat::Ts));

        let m2ts = build_ts_sample(true, 0, 90_000 * 4);
        assert_eq!(detect_video_format_from_bytes(&m2ts, Some("cam.mp4")), Some(VideoFormat::Ts));

        // Small exact-multiple 2-packet TS & M2TS fallback
        let small_ts = [&ts[..188], &ts[188..376]].concat();
        assert_eq!(detect_video_format_from_bytes(&small_ts, None), Some(VideoFormat::Ts));
        let small_m2ts = [&m2ts[..192], &m2ts[192..384]].concat();
        assert_eq!(detect_video_format_from_bytes(&small_m2ts, None), Some(VideoFormat::Ts));

        // Rejections: plain text, WAV, WEBP, HEIC, AVIF, M4A, audio-only isom
        assert_eq!(detect_video_format_from_bytes(b"Git commit notes for release", Some("file.ts")), None);
        assert_eq!(detect_video_format_from_bytes(b"FLV notes from meeting", Some("notes.flv")), None);
        assert_eq!(detect_video_format_from_bytes(b"RIFF\x24\x00\x00\x00WAVEfmt ", Some("bad.avi")), None);
        assert_eq!(detect_video_format_from_bytes(b"RIFF\x24\x00\x00\x00WEBP", Some("bad.avi")), None);
        assert_eq!(detect_video_format_from_bytes(&build_ftyp(b"heic", &[b"mif1"]), Some("pic.mov")), None);
        assert_eq!(detect_video_format_from_bytes(&build_ftyp(b"mif1", &[b"avif"]), Some("pic.mp4")), None);
        assert_eq!(detect_video_format_from_bytes(&build_ftyp(b"M4A ", &[b"isom"]), Some("song.mp4")), None);
        let audio_only_isom = build_isobmff_sample(b"isom", &[b"mp42"], None, Some(b"mp4a"));
        assert_eq!(detect_video_format_from_bytes(&audio_only_isom, Some("audio.mp4")), None);
    }

    #[test]
    fn probes_headers_across_all_containers_including_rotation_and_wrap() {
        // MP4 with 0°, 90°, 180°, 270° tkhd rotation matrices
        let rotations = [
            (0x0001_0000, 0, 0u16, 1920u32, 1080u32),
            (0, 0x0001_0000, 90, 1080, 1920),
            (-0x0001_0000, 0, 180, 1920, 1080),
            (0, -0x0001_0000, 270, 1080, 1920),
        ];
        for (ma, mb, expected_rot, exp_w, exp_h) in rotations {
            let mp4 = build_isobmff_sample(
                b"isom",
                &[b"avc1"],
                Some((b"avc1", 1920, 1080, (ma, mb), 150, 1000)),
                Some(b"mp4a"),
            );
            let meta = probe_video_header_from_bytes(&mp4, None).expect("probe mp4");
            assert_eq!(meta.format, VideoFormat::Mp4);
            assert_eq!(meta.rotation_degrees, expected_rot);
            assert_eq!(meta.coded_width, Some(1920));
            assert_eq!(meta.coded_height, Some(1080));
            assert_eq!(meta.width, Some(exp_w));
            assert_eq!(meta.height, Some(exp_h));
            assert_eq!(meta.duration_ms, Some(5000));
            assert_eq!(meta.frame_count, Some(150));
            assert_eq!(meta.fps, Some(30.0));
            assert_eq!(meta.video_codec, Some(VideoCodecId::H264));
            assert_eq!(meta.audio_codec, Some(AudioCodecSummary::Aac));
            assert!(meta.has_video_track && meta.has_audio_track);
        }

        // MOV with HEVC + PCM
        let mov = build_isobmff_sample(
            b"qt  ",
            &[b"qt  "],
            Some((b"hvc1", 1280, 720, (0x10000, 0), 60, 1000)),
            Some(b"sowt"),
        );
        let mov_meta = probe_video_header_from_bytes(&mov, None).expect("probe mov");
        assert_eq!(mov_meta.video_codec, Some(VideoCodecId::Hevc));
        assert_eq!(mov_meta.audio_codec, Some(AudioCodecSummary::Pcm));

        // MKV with SeekHead pointing past Cluster
        let mkv = build_ebml_sample("matroska", true, true, true);
        let mkv_meta = probe_video_header_from_bytes(&mkv, None).expect("probe mkv");
        assert_eq!(mkv_meta.format, VideoFormat::Mkv);
        assert!(mkv_meta.has_video_track && mkv_meta.has_audio_track);
        assert_eq!(mkv_meta.width, Some(1280));
        assert_eq!(mkv_meta.height, Some(720));
        assert_eq!(mkv_meta.duration_ms, Some(4200));
        assert_eq!(mkv_meta.video_codec, Some(VideoCodecId::H264));
        assert_eq!(mkv_meta.audio_codec, Some(AudioCodecSummary::Aac));
        let mkv_fps = mkv_meta.fps.expect("mkv fps");
        assert!((mkv_fps - 30.0).abs() < 0.1);

        // Audio-only WEBM keeps has_video_track == false
        let audio_webm = build_ebml_sample("webm", false, true, false);
        let webm_meta = probe_video_header_from_bytes(&audio_webm, None).expect("probe audio webm");
        assert_eq!(webm_meta.format, VideoFormat::Webm);
        assert!(!webm_meta.has_video_track);
        assert!(webm_meta.has_audio_track);
        assert_eq!(webm_meta.audio_codec, Some(AudioCodecSummary::Opus));

        // AVI with negative top-down biHeight
        let avi = build_avi_sample();
        let avi_meta = probe_video_header_from_bytes(&avi, None).expect("probe avi");
        assert_eq!(avi_meta.format, VideoFormat::Avi);
        assert_eq!(avi_meta.width, Some(640));
        assert_eq!(avi_meta.height, Some(360));
        assert_eq!(avi_meta.duration_ms, Some(3000));
        assert_eq!(avi_meta.fps, Some(25.0));
        assert_eq!(avi_meta.frame_count, Some(75));
        assert_eq!(avi_meta.video_codec, Some(VideoCodecId::Mjpeg));
        assert_eq!(avi_meta.audio_codec, Some(AudioCodecSummary::Pcm));

        // Animated GIF & static GIF
        let anim_gif = build_gif_sample(&[10, 20, 0]);
        let gif_meta = probe_video_header_from_bytes(&anim_gif, None).expect("probe anim gif");
        assert_eq!(gif_meta.width, Some(320));
        assert_eq!(gif_meta.height, Some(240));
        assert_eq!(gif_meta.frame_count, Some(3));
        assert_eq!(gif_meta.duration_ms, Some(400)); // 100 + 200 + 100
        assert_eq!(gif_meta.fps, Some(7.5));

        let static_gif = build_gif_sample(&[0]);
        let static_meta = probe_video_header_from_bytes(&static_gif, None).expect("probe static gif");
        assert_eq!(static_meta.frame_count, Some(1));
        assert_eq!(static_meta.duration_ms, None);
        assert_eq!(static_meta.fps, None);

        // FLV with avcC SPS 1920x1080 cropped from 1088 + AAC + tail timestamp
        let flv = build_flv_sample();
        let flv_meta = probe_video_header_from_bytes(&flv, None).expect("probe flv");
        assert_eq!(flv_meta.format, VideoFormat::Flv);
        assert_eq!(flv_meta.width, Some(1920));
        assert_eq!(flv_meta.height, Some(1080));
        assert_eq!(flv_meta.fps, Some(30.0));
        assert_eq!(flv_meta.duration_ms, Some(2500));
        assert_eq!(flv_meta.video_codec, Some(VideoCodecId::H264));
        assert_eq!(flv_meta.audio_codec, Some(AudioCodecSummary::Aac));

        // TS 188-byte and M2TS 192-byte with 33-bit 90 kHz PTS wrap-around (10s delta)
        let first_pts = PTS_MOD_33 - (90_000 * 4);
        let last_pts = 90_000 * 6;
        let ts = build_ts_sample(false, first_pts, last_pts);
        let ts_meta = probe_video_header_from_bytes(&ts, None).expect("probe ts");
        assert_eq!(ts_meta.format, VideoFormat::Ts);
        assert_eq!(ts_meta.width, Some(1280));
        assert_eq!(ts_meta.height, Some(720));
        assert_eq!(ts_meta.fps, Some(25.0));
        assert_eq!(ts_meta.duration_ms, Some(10_000));
        assert_eq!(ts_meta.video_codec, Some(VideoCodecId::H264));
        assert_eq!(ts_meta.audio_codec, Some(AudioCodecSummary::Aac));

        let m2ts = build_ts_sample(true, first_pts, last_pts);
        let m2ts_meta = probe_video_header_from_bytes(&m2ts, None).expect("probe m2ts");
        assert_eq!(m2ts_meta.duration_ms, Some(10_000));
        assert_eq!(m2ts_meta.width, Some(1280));
        assert_eq!(m2ts_meta.height, Some(720));

        // 3GP with mvhd v0 u32::MAX unknown duration sentinel and unknown FourCCs (s263 + ac-3)
        let mut moov_p = build_mvhd_v0(1000, u32::MAX);
        let mut v_stbl = build_visual_stsd(b"s263", 320, 240);
        v_stbl.extend_from_slice(&build_stts(30, 1000));
        let mut v_mdia = build_mdhd_v0(30_000, 30_000);
        v_mdia.extend_from_slice(&build_hdlr(b"vide"));
        v_mdia.extend_from_slice(&box_wrap(b"minf", &box_wrap(b"stbl", &v_stbl)));
        let mut v_trak = build_tkhd_v0(0x0001_0000, 0, 0, 0);
        v_trak.extend_from_slice(&box_wrap(b"mdia", &v_mdia));
        moov_p.extend_from_slice(&box_wrap(b"trak", &v_trak));

        let mut a_mdia = build_mdhd_v0(48_000, 48_000);
        a_mdia.extend_from_slice(&build_hdlr(b"soun"));
        a_mdia.extend_from_slice(&box_wrap(
            b"minf",
            &box_wrap(b"stbl", &build_audio_stsd(b"ac-3")),
        ));
        let mut a_trak = build_tkhd_v0(0x0001_0000, 0, 0, 0);
        a_trak.extend_from_slice(&box_wrap(b"mdia", &a_mdia));
        moov_p.extend_from_slice(&box_wrap(b"trak", &a_trak));

        let mut three_gp_unknown = build_ftyp(b"3gp5", &[b"isom"]);
        three_gp_unknown.extend_from_slice(&box_wrap(b"moov", &moov_p));
        let gp_meta = probe_video_header_from_bytes(&three_gp_unknown, None).expect("probe 3gp");
        assert_eq!(gp_meta.format, VideoFormat::ThreeGp);
        assert_eq!(gp_meta.video_codec, Some(VideoCodecId::Other("s263".to_string())));
        assert_eq!(gp_meta.audio_codec, Some(AudioCodecSummary::Other("ac-3".to_string())));
        assert_eq!(gp_meta.width, Some(320));
        assert_eq!(gp_meta.height, Some(240));
        assert_eq!(gp_meta.fps, Some(30.0));
        assert_eq!(gp_meta.duration_ms, Some(1000));

        // Corrupt FLV tail tag (invalid stream_id) falls back to onMetaData duration (9500 ms)
        let mut corrupt_flv = flv.clone();
        let tail_stream_id_idx = corrupt_flv.len() - 4 - 4 - 1;
        corrupt_flv[tail_stream_id_idx] = 0x01;
        let corrupt_flv_meta =
            probe_video_header_from_bytes(&corrupt_flv, None).expect("probe corrupt flv");
        assert_eq!(corrupt_flv_meta.duration_ms, Some(9500));
    }
}
