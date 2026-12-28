use std::fmt;
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use serde::{Deserialize, Serialize};
use symphonia::core::codecs::CODEC_TYPE_NULL;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use super::{ConversionOptionSpec, EngineTier, FormatRole};

const AUDIO_PREFIX_PROBE_BYTES: usize = 8192;
const MAX_ID3_TAGS: usize = 4;
const MAX_ID3_ZERO_PADDING_BYTES: usize = 64 * 1024;
const MAX_FTYP_BYTES: usize = 64 * 1024;
const MAX_EBML_PROBE_BYTES: usize = 4096;
const MAX_EBML_ELEMENTS: usize = 64;
const MAX_ISOBMFF_BOXES: usize = 1024;
const MAX_RIFF_CHUNKS: usize = 256;
const MAX_SYMPHONIA_MEMORY_PROBE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_OGG_HEAD_PROBE_BYTES: u64 = 64 * 1024;
const MAX_OGG_TAIL_PROBE_BYTES: u64 = 64 * 1024;
const ID3V1_TAG_BYTES: u64 = 128;

const IMAGE_ISOBMFF_BRANDS: &[&[u8; 4]] = &[
    b"avif", b"avis", b"avio", b"MA1A", b"MA1B", b"heic", b"heix", b"hevc", b"hevx", b"heis",
    b"hevs", b"heim", b"hevm", b"mif1", b"msf1", b"mif2", b"miaf",
];

const M4A_MAJOR_BRANDS: &[&[u8; 4]] = &[b"M4A ", b"M4B ", b"M4R "];

const GENERIC_MP4_BRANDS: &[&[u8; 4]] = &[
    b"isom", b"iso2", b"iso3", b"iso4", b"iso5", b"iso6", b"mp41", b"mp42", b"avc1", b"dash",
    b"mp71", b"3gp4", b"3gp5", b"mmp4", b"f4v ", b"M4V ",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioFormat {
    Mp3,
    Wav,
    Flac,
    M4a,
    Aac,
    Ogg,
    Opus,
    Aiff,
    Mp4,
    Mov,
    Mkv,
    Webm,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioFormatInfo {
    pub id: AudioFormat,
    pub code: String,
    pub display_name: String,
    pub role: FormatRole,
    pub primary_extension: String,
    pub extensions: Vec<String>,
    pub is_output_supported: bool,
    pub is_lossy: bool,
    pub supports_bit_depth: bool,
    pub is_video_container: bool,
    pub default_target: AudioFormat,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioConversionPair {
    pub source_format: AudioFormat,
    pub target_format: AudioFormat,
    pub source_role: FormatRole,
    pub engine_tier: EngineTier,
    pub configurable_options: Vec<ConversionOptionSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioCapabilityMatrix {
    pub formats: Vec<AudioFormatInfo>,
    pub pairs: Vec<AudioConversionPair>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioHeaderMetadata {
    pub format: AudioFormat,
    pub duration_ms: Option<u64>,
    pub sample_rate_hz: Option<u32>,
    pub channels: Option<u8>,
    pub bitrate_kbps: Option<u32>,
    pub has_audio_track: bool,
}

impl fmt::Display for AudioFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl AudioFormat {
    pub const ALL: [AudioFormat; 12] = [
        AudioFormat::Mp3,
        AudioFormat::Wav,
        AudioFormat::Flac,
        AudioFormat::M4a,
        AudioFormat::Aac,
        AudioFormat::Ogg,
        AudioFormat::Opus,
        AudioFormat::Aiff,
        AudioFormat::Mp4,
        AudioFormat::Mov,
        AudioFormat::Mkv,
        AudioFormat::Webm,
    ];

    pub const CORE_TWO_WAY: [AudioFormat; 8] = [
        AudioFormat::Mp3,
        AudioFormat::Wav,
        AudioFormat::Flac,
        AudioFormat::M4a,
        AudioFormat::Aac,
        AudioFormat::Ogg,
        AudioFormat::Opus,
        AudioFormat::Aiff,
    ];

    pub const INPUT_ONLY: [AudioFormat; 4] = [
        AudioFormat::Mp4,
        AudioFormat::Mov,
        AudioFormat::Mkv,
        AudioFormat::Webm,
    ];

    pub const fn role(self) -> FormatRole {
        match self {
            AudioFormat::Mp3
            | AudioFormat::Wav
            | AudioFormat::Flac
            | AudioFormat::M4a
            | AudioFormat::Aac
            | AudioFormat::Ogg
            | AudioFormat::Opus
            | AudioFormat::Aiff => FormatRole::TwoWay,
            AudioFormat::Mp4 | AudioFormat::Mov | AudioFormat::Mkv | AudioFormat::Webm => {
                FormatRole::InputOnly
            }
        }
    }

    pub const fn is_output_supported(self) -> bool {
        matches!(self.role(), FormatRole::TwoWay)
    }

    pub const fn code(self) -> &'static str {
        match self {
            AudioFormat::Mp3 => "MP3",
            AudioFormat::Wav => "WAV",
            AudioFormat::Flac => "FLAC",
            AudioFormat::M4a => "M4A",
            AudioFormat::Aac => "AAC",
            AudioFormat::Ogg => "OGG",
            AudioFormat::Opus => "OPUS",
            AudioFormat::Aiff => "AIFF",
            AudioFormat::Mp4 => "MP4",
            AudioFormat::Mov => "MOV",
            AudioFormat::Mkv => "MKV",
            AudioFormat::Webm => "WEBM",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            AudioFormat::Mp3 => "MPEG Audio Layer III",
            AudioFormat::Wav => "Waveform Audio File Format",
            AudioFormat::Flac => "Free Lossless Audio Codec",
            AudioFormat::M4a => "MPEG-4 Audio Container",
            AudioFormat::Aac => "Advanced Audio Coding (ADTS)",
            AudioFormat::Ogg => "Ogg Vorbis Audio",
            AudioFormat::Opus => "Ogg Opus Audio",
            AudioFormat::Aiff => "Audio Interchange File Format",
            AudioFormat::Mp4 => "MPEG-4 Video (Audio Extract)",
            AudioFormat::Mov => "Apple QuickTime Video (Audio Extract)",
            AudioFormat::Mkv => "Matroska Container (Audio Extract)",
            AudioFormat::Webm => "WebM Media Container (Audio Extract)",
        }
    }

    pub const fn primary_extension(self) -> &'static str {
        match self {
            AudioFormat::Mp3 => "mp3",
            AudioFormat::Wav => "wav",
            AudioFormat::Flac => "flac",
            AudioFormat::M4a => "m4a",
            AudioFormat::Aac => "aac",
            AudioFormat::Ogg => "ogg",
            AudioFormat::Opus => "opus",
            AudioFormat::Aiff => "aiff",
            AudioFormat::Mp4 => "mp4",
            AudioFormat::Mov => "mov",
            AudioFormat::Mkv => "mkv",
            AudioFormat::Webm => "webm",
        }
    }

    pub const fn extensions(self) -> &'static [&'static str] {
        match self {
            AudioFormat::Mp3 => &["mp3"],
            AudioFormat::Wav => &["wav", "wave"],
            AudioFormat::Flac => &["flac"],
            AudioFormat::M4a => &["m4a", "m4b"],
            AudioFormat::Aac => &["aac"],
            AudioFormat::Ogg => &["ogg", "oga"],
            AudioFormat::Opus => &["opus"],
            AudioFormat::Aiff => &["aiff", "aif", "aifc"],
            AudioFormat::Mp4 => &["mp4", "m4v"],
            AudioFormat::Mov => &["mov", "qt"],
            AudioFormat::Mkv => &["mkv", "mka"],
            AudioFormat::Webm => &["webm"],
        }
    }

    pub fn from_extension(ext: &str) -> Option<Self> {
        let normalized = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        match normalized.as_str() {
            "mp3" => Some(AudioFormat::Mp3),
            "wav" | "wave" => Some(AudioFormat::Wav),
            "flac" => Some(AudioFormat::Flac),
            "m4a" | "m4b" => Some(AudioFormat::M4a),
            "aac" => Some(AudioFormat::Aac),
            "ogg" | "oga" => Some(AudioFormat::Ogg),
            "opus" => Some(AudioFormat::Opus),
            "aiff" | "aif" | "aifc" => Some(AudioFormat::Aiff),
            "mp4" | "m4v" => Some(AudioFormat::Mp4),
            "mov" | "qt" => Some(AudioFormat::Mov),
            "mkv" | "mka" => Some(AudioFormat::Mkv),
            "webm" => Some(AudioFormat::Webm),
            _ => None,
        }
    }

    pub const fn is_lossy(self) -> bool {
        matches!(
            self,
            AudioFormat::Mp3
                | AudioFormat::M4a
                | AudioFormat::Aac
                | AudioFormat::Ogg
                | AudioFormat::Opus
        )
    }

    pub const fn supports_bit_depth(self) -> bool {
        matches!(
            self,
            AudioFormat::Wav | AudioFormat::Flac | AudioFormat::Aiff
        )
    }

    pub const fn is_video_container(self) -> bool {
        matches!(
            self,
            AudioFormat::Mp4 | AudioFormat::Mov | AudioFormat::Mkv | AudioFormat::Webm
        )
    }

    pub const fn default_target(self) -> AudioFormat {
        match self {
            AudioFormat::Wav | AudioFormat::Aiff => AudioFormat::Flac,
            AudioFormat::Mp3 => AudioFormat::Wav,
            AudioFormat::Aac => AudioFormat::M4a,
            AudioFormat::Flac
            | AudioFormat::M4a
            | AudioFormat::Ogg
            | AudioFormat::Opus
            | AudioFormat::Mp4
            | AudioFormat::Mov
            | AudioFormat::Mkv
            | AudioFormat::Webm => AudioFormat::Mp3,
        }
    }

    pub fn info(self) -> AudioFormatInfo {
        AudioFormatInfo {
            id: self,
            code: self.code().to_string(),
            display_name: self.display_name().to_string(),
            role: self.role(),
            primary_extension: self.primary_extension().to_string(),
            extensions: self.extensions().iter().map(|ext| (*ext).to_string()).collect(),
            is_output_supported: self.is_output_supported(),
            is_lossy: self.is_lossy(),
            supports_bit_depth: self.supports_bit_depth(),
            is_video_container: self.is_video_container(),
            default_target: self.default_target(),
        }
    }
}

impl Default for AudioCapabilityMatrix {
    fn default() -> Self {
        let formats: Vec<AudioFormatInfo> = AudioFormat::ALL
            .into_iter()
            .map(AudioFormat::info)
            .collect();
        let mut pairs = Vec::with_capacity(
            AudioFormat::CORE_TWO_WAY.len() * (AudioFormat::CORE_TWO_WAY.len() - 1)
                + AudioFormat::INPUT_ONLY.len() * AudioFormat::CORE_TWO_WAY.len(),
        );

        for source in AudioFormat::ALL {
            for target in AudioFormat::CORE_TWO_WAY {
                if source == target {
                    continue;
                }
                pairs.push(AudioConversionPair {
                    source_format: source,
                    target_format: target,
                    source_role: source.role(),
                    engine_tier: EngineTier::Embedded,
                    configurable_options: default_options_for_audio_target(target),
                });
            }
        }

        Self { formats, pairs }
    }
}

impl AudioCapabilityMatrix {
    pub fn supported_targets_for(source: AudioFormat) -> Vec<AudioFormat> {
        AudioFormat::CORE_TWO_WAY
            .into_iter()
            .filter(|&target| target != source)
            .collect()
    }

    pub fn get_supported_targets(&self, source: AudioFormat) -> Vec<AudioFormat> {
        self.pairs
            .iter()
            .filter(|pair| pair.source_format == source)
            .map(|pair| pair.target_format)
            .collect()
    }

    pub fn is_pair_supported(&self, source: AudioFormat, target: AudioFormat) -> bool {
        if source == target || !target.is_output_supported() {
            return false;
        }
        self.pairs
            .iter()
            .any(|pair| pair.source_format == source && pair.target_format == target)
    }
}

fn default_options_for_audio_target(target: AudioFormat) -> Vec<ConversionOptionSpec> {
    let mut options = Vec::with_capacity(4);

    if target.is_lossy() {
        let (default_value, allowed_values) = if target == AudioFormat::Opus {
            (
                "128".to_string(),
                vec![
                    "64".to_string(),
                    "128".to_string(),
                    "192".to_string(),
                    "256".to_string(),
                ],
            )
        } else {
            (
                "192".to_string(),
                vec![
                    "64".to_string(),
                    "128".to_string(),
                    "192".to_string(),
                    "256".to_string(),
                    "320".to_string(),
                ],
            )
        };
        options.push(ConversionOptionSpec {
            id: "bitrateKbps".to_string(),
            label: "Bitrate".to_string(),
            kind: "select".to_string(),
            default_value,
            allowed_values,
        });
    }

    if target.supports_bit_depth() {
        let allowed_values = if target == AudioFormat::Wav {
            vec![
                "bit16".to_string(),
                "bit24".to_string(),
                "float32".to_string(),
            ]
        } else {
            vec!["bit16".to_string(), "bit24".to_string()]
        };
        options.push(ConversionOptionSpec {
            id: "bitDepth".to_string(),
            label: "Bit depth".to_string(),
            kind: "select".to_string(),
            default_value: "bit16".to_string(),
            allowed_values,
        });
    }

    options.push(ConversionOptionSpec {
        id: "sampleRateHz".to_string(),
        label: "Sample rate".to_string(),
        kind: "select".to_string(),
        default_value: "original".to_string(),
        allowed_values: vec![
            "original".to_string(),
            "48000".to_string(),
            "44100".to_string(),
            "24000".to_string(),
            "16000".to_string(),
        ],
    });
    options.push(ConversionOptionSpec {
        id: "channels".to_string(),
        label: "Channels".to_string(),
        kind: "select".to_string(),
        default_value: "auto".to_string(),
        allowed_values: vec![
            "auto".to_string(),
            "stereo".to_string(),
            "mono".to_string(),
        ],
    });
    options.push(ConversionOptionSpec {
        id: "stripMetadata".to_string(),
        label: "Strip ID3 & metadata tags".to_string(),
        kind: "boolean".to_string(),
        default_value: "true".to_string(),
        allowed_values: vec!["true".to_string(), "false".to_string()],
    });

    options
}

#[derive(Debug, Clone, Copy)]
struct DetectedAudio {
    format: AudioFormat,
    payload_pos: u64,
    stream_end: u64,
}

pub fn detect_audio_format_from_path(path: &Path) -> Option<AudioFormat> {
    let mut file = File::open(path).ok()?;
    let filename = path.file_name().and_then(|name| name.to_str());
    detect_audio_format(&mut file, filename)
}

pub fn detect_audio_format_from_bytes(
    bytes: &[u8],
    filename_hint: Option<&str>,
) -> Option<AudioFormat> {
    let mut cursor = Cursor::new(bytes);
    detect_audio_format(&mut cursor, filename_hint)
}

pub fn detect_audio_format<R: Read + Seek>(
    reader: &mut R,
    _filename_hint: Option<&str>,
) -> Option<AudioFormat> {
    let start_pos = reader.stream_position().ok()?;
    let result = detect_audio_format_inner(reader, start_pos).map(|detected| detected.format);
    let _ = reader.seek(SeekFrom::Start(start_pos));
    result
}

pub fn probe_audio_header_from_path(path: &Path) -> Option<AudioHeaderMetadata> {
    let file = File::open(path).ok()?;
    let filename = path.file_name().and_then(|name| name.to_str());
    probe_audio_header_from_file(file, filename)
}

pub fn probe_audio_header_from_file(
    mut file: File,
    filename_hint: Option<&str>,
) -> Option<AudioHeaderMetadata> {
    let start_pos = file.stream_position().ok()?;
    let stream_end = file.seek(SeekFrom::End(0)).ok()?;
    file.seek(SeekFrom::Start(start_pos)).ok()?;

    let detected = detect_audio_format_inner(&mut file, start_pos)?;
    let _ = file.seek(SeekFrom::Start(start_pos));

    match detected.format {
        AudioFormat::Wav => Some(probe_wav_header(&mut file, detected)),
        AudioFormat::Aiff => Some(probe_aiff_header(&mut file, detected)),
        AudioFormat::Flac => Some(probe_flac_header(&mut file, detected)),
        AudioFormat::Opus => Some(probe_opus_header(&mut file, detected)),
        AudioFormat::Mp3 => Some(probe_mp3_header(&mut file, detected)),
        AudioFormat::Ogg
        | AudioFormat::M4a
        | AudioFormat::Aac
        | AudioFormat::Mp4
        | AudioFormat::Mov
        | AudioFormat::Mkv
        | AudioFormat::Webm => {
            let meta = probe_container_header_owned_file(file, start_pos, stream_end, detected, filename_hint);
            Some(meta)
        }
    }
}

pub fn probe_audio_header_from_bytes(
    bytes: &[u8],
    filename_hint: Option<&str>,
) -> Option<AudioHeaderMetadata> {
    let mut cursor = Cursor::new(bytes);
    probe_audio_header(&mut cursor, filename_hint)
}

pub fn probe_audio_header<R: Read + Seek>(
    reader: &mut R,
    filename_hint: Option<&str>,
) -> Option<AudioHeaderMetadata> {
    let start_pos = reader.stream_position().ok()?;
    let result = probe_audio_header_inner(reader, start_pos, filename_hint);
    let _ = reader.seek(SeekFrom::Start(start_pos));
    result
}

fn probe_audio_header_inner<R: Read + Seek>(
    reader: &mut R,
    start_pos: u64,
    _filename_hint: Option<&str>,
) -> Option<AudioHeaderMetadata> {
    let detected = detect_audio_format_inner(reader, start_pos)?;
    let _ = reader.seek(SeekFrom::Start(start_pos));

    let meta = match detected.format {
        AudioFormat::Wav => probe_wav_header(reader, detected),
        AudioFormat::Aiff => probe_aiff_header(reader, detected),
        AudioFormat::Flac => probe_flac_header(reader, detected),
        AudioFormat::Opus => probe_opus_header(reader, detected),
        AudioFormat::Mp3 => probe_mp3_header(reader, detected),
        AudioFormat::Ogg
        | AudioFormat::M4a
        | AudioFormat::Aac
        | AudioFormat::Mp4
        | AudioFormat::Mov
        | AudioFormat::Mkv
        | AudioFormat::Webm => probe_container_header_generic(reader, start_pos, detected),
    };

    Some(meta)
}

fn detect_audio_format_inner<R: Read + Seek>(
    reader: &mut R,
    start_pos: u64,
) -> Option<DetectedAudio> {
    let stream_end = reader.seek(SeekFrom::End(0)).ok()?;
    if stream_end <= start_pos {
        return None;
    }

    let payload_pos = skip_id3v2_and_zero_padding(reader, start_pos, stream_end)?;
    if payload_pos >= stream_end {
        return None;
    }

    reader.seek(SeekFrom::Start(payload_pos)).ok()?;
    let mut prefix = vec![0u8; AUDIO_PREFIX_PROBE_BYTES];
    let bytes_read = read_up_to(reader, &mut prefix).ok()?;
    prefix.truncate(bytes_read);

    if prefix.is_empty() {
        return None;
    }

    let format = if is_flac_header(&prefix) {
        Some(AudioFormat::Flac)
    } else if is_wav_header(&prefix) {
        Some(AudioFormat::Wav)
    } else if is_aiff_header(&prefix) {
        Some(AudioFormat::Aiff)
    } else if let Some(ogg_fmt) = detect_ogg_format(&prefix) {
        Some(ogg_fmt)
    } else if prefix.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        detect_ebml_format(reader, payload_pos, stream_end)
    } else if let Some(isobmff_fmt) =
        detect_isobmff_audio_format(reader, payload_pos, stream_end, &prefix)
    {
        Some(isobmff_fmt)
    } else if is_valid_adts_aac(reader, payload_pos, stream_end, &prefix) {
        Some(AudioFormat::Aac)
    } else if is_valid_mpeg_mp3(reader, payload_pos, stream_end, &prefix) {
        Some(AudioFormat::Mp3)
    } else {
        None
    }?;

    Some(DetectedAudio {
        format,
        payload_pos,
        stream_end,
    })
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

fn skip_id3v2_and_zero_padding<R: Read + Seek>(
    reader: &mut R,
    start_pos: u64,
    stream_end: u64,
) -> Option<u64> {
    let mut pos = start_pos;
    let mut saw_id3 = false;

    for _ in 0..MAX_ID3_TAGS {
        if stream_end.saturating_sub(pos) < 10 {
            break;
        }
        reader.seek(SeekFrom::Start(pos)).ok()?;
        let mut hdr = [0u8; 10];
        reader.read_exact(&mut hdr).ok()?;
        if &hdr[0..3] != b"ID3" {
            break;
        }
        let major_ver = hdr[3];
        let rev_ver = hdr[4];
        let flags = hdr[5];
        if major_ver == 0xFF
            || rev_ver == 0xFF
            || (hdr[6] & 0x80) != 0
            || (hdr[7] & 0x80) != 0
            || (hdr[8] & 0x80) != 0
            || (hdr[9] & 0x80) != 0
        {
            return None;
        }
        let tag_size = ((hdr[6] as u64) << 21)
            | ((hdr[7] as u64) << 14)
            | ((hdr[8] as u64) << 7)
            | (hdr[9] as u64);
        let footer = if (flags & 0x10) != 0 { 10u64 } else { 0u64 };
        let next_pos = pos.checked_add(10)?.checked_add(tag_size)?.checked_add(footer)?;
        if next_pos > stream_end {
            return None;
        }
        pos = next_pos;
        saw_id3 = true;
    }

    if saw_id3 {
        reader.seek(SeekFrom::Start(pos)).ok()?;
        let mut remaining = (stream_end.saturating_sub(pos)).min(MAX_ID3_ZERO_PADDING_BYTES as u64);
        let mut chunk = [0u8; 4096];
        while remaining > 0 {
            let to_read = (remaining as usize).min(chunk.len());
            let n = read_up_to(reader, &mut chunk[..to_read]).ok()?;
            if n == 0 {
                break;
            }
            if let Some(non_zero_idx) = chunk[..n].iter().position(|&b| b != 0) {
                pos = pos.checked_add(non_zero_idx as u64)?;
                break;
            }
            pos = pos.checked_add(n as u64)?;
            remaining -= n as u64;
        }
    }

    Some(pos)
}

fn is_flac_header(prefix: &[u8]) -> bool {
    if prefix.len() < 8 || &prefix[0..4] != b"fLaC" {
        return false;
    }
    let block_type = prefix[4] & 0x7F;
    let block_len = ((prefix[5] as u32) << 16) | ((prefix[6] as u32) << 8) | (prefix[7] as u32);
    block_type == 0 && block_len == 34
}

fn is_wav_header(prefix: &[u8]) -> bool {
    prefix.len() >= 12
        && (&prefix[0..4] == b"RIFF" || &prefix[0..4] == b"RF64")
        && &prefix[8..12] == b"WAVE"
}

fn is_aiff_header(prefix: &[u8]) -> bool {
    prefix.len() >= 12
        && &prefix[0..4] == b"FORM"
        && (&prefix[8..12] == b"AIFF" || &prefix[8..12] == b"AIFC")
}

fn detect_ogg_format(prefix: &[u8]) -> Option<AudioFormat> {
    if prefix.len() < 28 || &prefix[0..4] != b"OggS" || prefix[4] != 0 {
        return None;
    }
    let page_segments = prefix[26] as usize;
    let packet_start = 27usize.checked_add(page_segments)?;
    let packet = prefix.get(packet_start..)?;

    if packet.starts_with(b"OpusHead") {
        Some(AudioFormat::Opus)
    } else if packet.starts_with(b"\x01vorbis") || packet.starts_with(b"\x7FFLAC") {
        Some(AudioFormat::Ogg)
    } else {
        None
    }
}

fn detect_ebml_format<R: Read + Seek>(
    reader: &mut R,
    payload_pos: u64,
    stream_end: u64,
) -> Option<AudioFormat> {
    let available = stream_end.saturating_sub(payload_pos);
    let read_len = (available.min(MAX_EBML_PROBE_BYTES as u64)) as usize;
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
    for _ in 0..MAX_EBML_ELEMENTS {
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
                "webm" => Some(AudioFormat::Webm),
                "matroska" => Some(AudioFormat::Mkv),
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
    let mask = if len == 8 {
        0u8
    } else {
        0xFFu8 >> len
    };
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

fn detect_isobmff_audio_format<R: Read + Seek>(
    reader: &mut R,
    payload_pos: u64,
    stream_end: u64,
    prefix: &[u8],
) -> Option<AudioFormat> {
    if prefix.len() < 8 {
        return None;
    }

    let box_type = &prefix[4..8];
    if box_type != b"ftyp" {
        if matches!(
            box_type,
            b"moov" | b"mdat" | b"wide" | b"free" | b"skip" | b"pnot"
        ) && has_legacy_quicktime_moov(reader, payload_pos, stream_end)
        {
            return Some(AudioFormat::Mov);
        }
        return None;
    }

    let (major, compat_brands, ftyp_end) = read_ftyp_brands(reader, payload_pos, stream_end)?;

    if IMAGE_ISOBMFF_BRANDS.contains(&&major) {
        return None;
    }

    let has_image_compat = compat_brands
        .iter()
        .any(|brand| IMAGE_ISOBMFF_BRANDS.contains(&brand));
    if has_image_compat {
        return None;
    }

    if M4A_MAJOR_BRANDS.contains(&&major) {
        return Some(AudioFormat::M4a);
    }

    if &major == b"qt  " {
        return Some(AudioFormat::Mov);
    }

    if &major == b"M4V " {
        return Some(AudioFormat::Mp4);
    }

    let is_known_generic = GENERIC_MP4_BRANDS.contains(&&major)
        || compat_brands
            .iter()
            .any(|b| GENERIC_MP4_BRANDS.contains(&b) || M4A_MAJOR_BRANDS.contains(&b) || b == b"qt  ");
    if !is_known_generic {
        return None;
    }

    let tracks = scan_isobmff_tracks(reader, ftyp_end.max(payload_pos), stream_end);
    if tracks.saw_video {
        return Some(AudioFormat::Mp4);
    }
    if tracks.saw_audio {
        return Some(AudioFormat::M4a);
    }

    if compat_brands
        .iter()
        .any(|b| M4A_MAJOR_BRANDS.contains(&b))
    {
        Some(AudioFormat::M4a)
    } else if compat_brands.iter().any(|b| b == b"qt  ") {
        Some(AudioFormat::Mov)
    } else {
        Some(AudioFormat::Mp4)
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

fn has_legacy_quicktime_moov<R: Read + Seek>(
    reader: &mut R,
    start_pos: u64,
    stream_end: u64,
) -> bool {
    if reader.seek(SeekFrom::Start(start_pos)).is_err() {
        return false;
    }
    let mut boxes_seen = 0usize;
    while let Some((box_type, payload_start, box_end)) =
        read_isobmff_box_header(reader, stream_end, &mut boxes_seen)
    {
        if &box_type == b"moov" {
            if reader.seek(SeekFrom::Start(payload_start)).is_err() {
                return false;
            }
            while let Some((child_type, _, child_end)) =
                read_isobmff_box_header(reader, box_end, &mut boxes_seen)
            {
                if &child_type == b"mvhd" {
                    return true;
                }
                if reader.seek(SeekFrom::Start(child_end)).is_err() {
                    return false;
                }
            }
            return false;
        }
        if reader.seek(SeekFrom::Start(box_end)).is_err() {
            return false;
        }
    }
    false
}

#[derive(Default)]
struct IsobmffTrackScan {
    saw_video: bool,
    saw_audio: bool,
    duration_ms: Option<u64>,
    sample_rate_hz: Option<u32>,
    channels: Option<u8>,
}

fn scan_isobmff_tracks<R: Read + Seek>(
    reader: &mut R,
    scan_start: u64,
    stream_end: u64,
) -> IsobmffTrackScan {
    let mut result = IsobmffTrackScan::default();
    if reader.seek(SeekFrom::Start(scan_start)).is_err() {
        return result;
    }

    let mut boxes_seen = 0usize;
    while let Some((box_type, payload_start, box_end)) =
        read_isobmff_box_header(reader, stream_end, &mut boxes_seen)
    {
        if &box_type == b"moov" {
            parse_moov_box(reader, payload_start, box_end, &mut boxes_seen, &mut result);
            break;
        }
        if reader.seek(SeekFrom::Start(box_end)).is_err() {
            break;
        }
    }

    result
}

fn parse_moov_box<R: Read + Seek>(
    reader: &mut R,
    moov_start: u64,
    moov_end: u64,
    boxes_seen: &mut usize,
    out: &mut IsobmffTrackScan,
) {
    if reader.seek(SeekFrom::Start(moov_start)).is_err() {
        return;
    }

    while let Some((child_type, child_start, child_end)) =
        read_isobmff_box_header(reader, moov_end, boxes_seen)
    {
        if &child_type == b"mvhd" && out.duration_ms.is_none() {
            out.duration_ms = parse_mvhd_duration_ms(reader, child_start, child_end);
        } else if &child_type == b"trak" {
            parse_trak_box(reader, child_start, child_end, boxes_seen, out);
        }
        if reader.seek(SeekFrom::Start(child_end)).is_err() {
            break;
        }
    }
}

fn parse_mvhd_duration_ms<R: Read + Seek>(
    reader: &mut R,
    payload_start: u64,
    box_end: u64,
) -> Option<u64> {
    let len = box_end.saturating_sub(payload_start);
    if len < 20 || reader.seek(SeekFrom::Start(payload_start)).is_err() {
        return None;
    }
    let mut header = [0u8; 32];
    let to_read = len.min(header.len() as u64) as usize;
    read_up_to(reader, &mut header[..to_read]).ok()?;

    let version = header[0];
    let (timescale, duration) = if version == 0 && to_read >= 20 {
        let ts = u32::from_be_bytes([header[12], header[13], header[14], header[15]]) as u64;
        let dur = u32::from_be_bytes([header[16], header[17], header[18], header[19]]) as u64;
        (ts, dur)
    } else if version == 1 && to_read >= 32 {
        let ts = u32::from_be_bytes([header[20], header[21], header[22], header[23]]) as u64;
        let dur = u64::from_be_bytes([
            header[24], header[25], header[26], header[27], header[28], header[29], header[30],
            header[31],
        ]);
        (ts, dur)
    } else {
        return None;
    };

    if timescale == 0 || duration == 0 || duration == u64::MAX {
        return None;
    }
    Some(scale_to_ms(duration, timescale))
}

fn parse_trak_box<R: Read + Seek>(
    reader: &mut R,
    trak_start: u64,
    trak_end: u64,
    boxes_seen: &mut usize,
    out: &mut IsobmffTrackScan,
) {
    if reader.seek(SeekFrom::Start(trak_start)).is_err() {
        return;
    }

    while let Some((child_type, child_start, child_end)) =
        read_isobmff_box_header(reader, trak_end, boxes_seen)
    {
        if &child_type == b"mdia" {
            parse_mdia_box(reader, child_start, child_end, boxes_seen, out);
        }
        if reader.seek(SeekFrom::Start(child_end)).is_err() {
            break;
        }
    }
}

fn parse_mdia_box<R: Read + Seek>(
    reader: &mut R,
    mdia_start: u64,
    mdia_end: u64,
    boxes_seen: &mut usize,
    out: &mut IsobmffTrackScan,
) {
    if reader.seek(SeekFrom::Start(mdia_start)).is_err() {
        return;
    }

    let mut is_audio_track = false;
    let mut is_video_track = false;
    let mut mdhd_duration_ms: Option<u64> = None;
    let mut stsd_info: Option<(Option<u32>, Option<u8>)> = None;

    while let Some((child_type, child_start, child_end)) =
        read_isobmff_box_header(reader, mdia_end, boxes_seen)
    {
        match &child_type {
            b"hdlr" => {
                if child_end.saturating_sub(child_start) >= 12
                    && reader.seek(SeekFrom::Start(child_start)).is_ok()
                {
                    let mut hdlr = [0u8; 12];
                    if reader.read_exact(&mut hdlr).is_ok() {
                        match &hdlr[8..12] {
                            b"vide" => is_video_track = true,
                            b"soun" => is_audio_track = true,
                            _ => {}
                        }
                    }
                }
            }
            b"mdhd" => {
                mdhd_duration_ms = parse_mvhd_duration_ms(reader, child_start, child_end);
            }
            b"minf" if stsd_info.is_none() => {
                stsd_info = parse_minf_audio_stsd(reader, child_start, child_end, boxes_seen);
            }
            _ => {}
        }

        if reader.seek(SeekFrom::Start(child_end)).is_err() {
            break;
        }
    }

    if is_video_track {
        out.saw_video = true;
    }
    if is_audio_track {
        out.saw_audio = true;
        if out.duration_ms.is_none() {
            out.duration_ms = mdhd_duration_ms;
        }
        if let Some((sr, ch)) = stsd_info {
            if out.sample_rate_hz.is_none() {
                out.sample_rate_hz = sr;
            }
            if out.channels.is_none() {
                out.channels = ch;
            }
        }
    }
}

fn parse_minf_audio_stsd<R: Read + Seek>(
    reader: &mut R,
    minf_start: u64,
    minf_end: u64,
    boxes_seen: &mut usize,
) -> Option<(Option<u32>, Option<u8>)> {
    reader.seek(SeekFrom::Start(minf_start)).ok()?;
    while let Some((child_type, child_start, child_end)) =
        read_isobmff_box_header(reader, minf_end, boxes_seen)
    {
        if &child_type == b"stbl" {
            reader.seek(SeekFrom::Start(child_start)).ok()?;
            while let Some((stbl_type, stbl_start, stbl_end)) =
                read_isobmff_box_header(reader, child_end, boxes_seen)
            {
                if &stbl_type == b"stsd" {
                    let entries_start = stbl_start.checked_add(8)?;
                    if entries_start >= stbl_end {
                        return None;
                    }
                    reader.seek(SeekFrom::Start(entries_start)).ok()?;
                    let (_, entry_start, entry_end) =
                        read_isobmff_box_header(reader, stbl_end, boxes_seen)?;
                    if entry_end.saturating_sub(entry_start) < 28 {
                        return None;
                    }
                    reader.seek(SeekFrom::Start(entry_start)).ok()?;
                    let mut entry = [0u8; 28];
                    reader.read_exact(&mut entry).ok()?;
                    let channels = u16::from_be_bytes([entry[16], entry[17]]);
                    let sample_rate_fixed =
                        u32::from_be_bytes([entry[24], entry[25], entry[26], entry[27]]);
                    let sample_rate = sample_rate_fixed >> 16;
                    return Some((
                        (sample_rate > 0).then_some(sample_rate),
                        u8::try_from(channels).ok().filter(|&c| c > 0),
                    ));
                }
                reader.seek(SeekFrom::Start(stbl_end)).ok()?;
            }
        }
        reader.seek(SeekFrom::Start(child_end)).ok()?;
    }
    None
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AdtsFrameHeader {
    id: u8,
    profile: u8,
    sampling_freq_index: u8,
    channel_config: u8,
    frame_length: usize,
    sample_rate_hz: u32,
}

const ADTS_SAMPLE_RATES: [u32; 13] = [
    96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025, 8_000,
    7_350,
];

fn parse_adts_header(bytes: &[u8]) -> Option<AdtsFrameHeader> {
    if bytes.len() < 7 {
        return None;
    }
    if bytes[0] != 0xFF || (bytes[1] & 0xF0) != 0xF0 {
        return None;
    }
    let id = (bytes[1] >> 3) & 0x01;
    let layer = (bytes[1] >> 1) & 0x03;
    let protection_absent = bytes[1] & 0x01;
    if layer != 0 {
        return None;
    }
    let profile = (bytes[2] >> 6) & 0x03;
    let sampling_freq_index = (bytes[2] >> 2) & 0x0F;
    if sampling_freq_index as usize >= ADTS_SAMPLE_RATES.len() {
        return None;
    }
    let channel_config = ((bytes[2] & 0x01) << 2) | ((bytes[3] >> 6) & 0x03);
    let frame_length = (((bytes[3] & 0x03) as usize) << 11)
        | ((bytes[4] as usize) << 3)
        | (((bytes[5] >> 5) & 0x07) as usize);
    let header_len = if protection_absent == 1 { 7 } else { 9 };
    if frame_length < header_len {
        return None;
    }
    Some(AdtsFrameHeader {
        id,
        profile,
        sampling_freq_index,
        channel_config,
        frame_length,
        sample_rate_hz: ADTS_SAMPLE_RATES[sampling_freq_index as usize],
    })
}

fn is_valid_adts_aac<R: Read + Seek>(
    reader: &mut R,
    payload_pos: u64,
    stream_end: u64,
    prefix: &[u8],
) -> bool {
    let Some(first) = parse_adts_header(prefix) else {
        return false;
    };
    let Some(next_pos) = payload_pos.checked_add(first.frame_length as u64) else {
        return false;
    };
    if next_pos == stream_end {
        return true;
    }
    if stream_end.saturating_sub(next_pos) < 7 {
        return false;
    }

    let mut second_bytes = [0u8; 7];
    let ok = if let Some(slice) = prefix.get(first.frame_length..first.frame_length + 7) {
        second_bytes.copy_from_slice(slice);
        true
    } else if reader.seek(SeekFrom::Start(next_pos)).is_ok() {
        reader.read_exact(&mut second_bytes).is_ok()
    } else {
        false
    };
    if !ok {
        return false;
    }

    let Some(second) = parse_adts_header(&second_bytes) else {
        return false;
    };
    first.id == second.id
        && first.profile == second.profile
        && first.sampling_freq_index == second.sampling_freq_index
        && first.channel_config == second.channel_config
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MpegFrameHeader {
    version: u8,
    layer: u8,
    crc_protected: bool,
    bitrate_kbps: u32,
    sample_rate_hz: u32,
    channels: u8,
    samples_per_frame: u64,
    frame_size: usize,
}

fn parse_mpeg_audio_header(bytes: &[u8]) -> Option<MpegFrameHeader> {
    if bytes.len() < 4 {
        return None;
    }
    if bytes[0] != 0xFF || (bytes[1] & 0xE0) != 0xE0 {
        return None;
    }
    let version = (bytes[1] >> 3) & 0x03; // 3=MPEG1, 2=MPEG2, 0=MPEG2.5
    let layer = (bytes[1] >> 1) & 0x03; // 3=LayerI, 2=LayerII, 1=LayerIII
    let crc_protected = (bytes[1] & 0x01) == 0;
    if version == 0b01 || layer == 0b00 {
        return None;
    }

    let bitrate_idx = ((bytes[2] >> 4) & 0x0F) as usize;
    let sr_idx = ((bytes[2] >> 2) & 0x03) as usize;
    let padding = ((bytes[2] >> 1) & 0x01) as usize;
    if bitrate_idx == 0 || bitrate_idx == 15 || sr_idx >= 3 {
        return None;
    }

    let channel_mode = (bytes[3] >> 6) & 0x03;
    let channels = if channel_mode == 0b11 { 1 } else { 2 };

    let sample_rate_hz = match version {
        0b11 => [44_100, 48_000, 32_000][sr_idx],
        0b10 => [22_050, 24_000, 16_000][sr_idx],
        0b00 => [11_025, 12_000, 8_000][sr_idx],
        _ => return None,
    };

    const MPEG1_L1: [u32; 16] = [
        0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448, 0,
    ];
    const MPEG1_L2: [u32; 16] = [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 0,
    ];
    const MPEG1_L3: [u32; 16] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
    ];
    const MPEG2_L1: [u32; 16] = [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256, 0,
    ];
    const MPEG2_L2_L3: [u32; 16] = [
        0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
    ];

    let bitrate_kbps = match (version, layer) {
        (0b11, 0b11) => MPEG1_L1[bitrate_idx],
        (0b11, 0b10) => MPEG1_L2[bitrate_idx],
        (0b11, 0b01) => MPEG1_L3[bitrate_idx],
        (_, 0b11) => MPEG2_L1[bitrate_idx],
        (_, 0b10 | 0b01) => MPEG2_L2_L3[bitrate_idx],
        _ => return None,
    };
    if bitrate_kbps == 0 {
        return None;
    }

    let bitrate_bps = bitrate_kbps * 1000;
    let (samples_per_frame, frame_size) = match (version, layer) {
        (_, 0b11) => {
            let slots = (12 * bitrate_bps) / sample_rate_hz + padding as u32;
            (384, (slots * 4) as usize)
        }
        (0b11, 0b10 | 0b01) => {
            let size = (144 * bitrate_bps) / sample_rate_hz + padding as u32;
            (1152, size as usize)
        }
        (_, 0b10) => {
            let size = (144 * bitrate_bps) / sample_rate_hz + padding as u32;
            (1152, size as usize)
        }
        (_, 0b01) => {
            let size = (72 * bitrate_bps) / sample_rate_hz + padding as u32;
            (576, size as usize)
        }
        _ => return None,
    };

    if frame_size < 4 {
        return None;
    }

    Some(MpegFrameHeader {
        version,
        layer,
        crc_protected,
        bitrate_kbps,
        sample_rate_hz,
        channels,
        samples_per_frame,
        frame_size,
    })
}

fn is_valid_mpeg_mp3<R: Read + Seek>(
    reader: &mut R,
    payload_pos: u64,
    stream_end: u64,
    prefix: &[u8],
) -> bool {
    let Some(first) = parse_mpeg_audio_header(prefix) else {
        return false;
    };
    let Some(next_pos) = payload_pos.checked_add(first.frame_size as u64) else {
        return false;
    };

    // Single-frame EOF match is allowed strictly for Layer III so UTF-16LE BOM
    // sequences (0xFF 0xFE, Layer I bits) can never false-match at any file length.
    if first.layer == 0b01 && first.frame_size >= 24 {
        if next_pos == stream_end {
            return true;
        }
        if next_pos.checked_add(ID3V1_TAG_BYTES) == Some(stream_end)
            && has_id3v1_tag(reader, next_pos)
        {
            return true;
        }
    }

    if stream_end.saturating_sub(next_pos) < 4 {
        return false;
    }

    let mut second_bytes = [0u8; 4];
    let ok = if let Some(slice) = prefix.get(first.frame_size..first.frame_size + 4) {
        second_bytes.copy_from_slice(slice);
        true
    } else if reader.seek(SeekFrom::Start(next_pos)).is_ok() {
        reader.read_exact(&mut second_bytes).is_ok()
    } else {
        false
    };
    if !ok {
        return false;
    }

    let Some(second) = parse_mpeg_audio_header(&second_bytes) else {
        return false;
    };
    first.version == second.version
        && first.layer == second.layer
        && first.sample_rate_hz == second.sample_rate_hz
}

fn has_id3v1_tag<R: Read + Seek>(reader: &mut R, pos: u64) -> bool {
    let mut tag = [0u8; 3];
    reader.seek(SeekFrom::Start(pos)).is_ok()
        && reader.read_exact(&mut tag).is_ok()
        && &tag == b"TAG"
}

fn probe_wav_header<R: Read + Seek>(reader: &mut R, detected: DetectedAudio) -> AudioHeaderMetadata {
    let mut meta = AudioHeaderMetadata {
        format: AudioFormat::Wav,
        duration_ms: None,
        sample_rate_hz: None,
        channels: None,
        bitrate_kbps: None,
        has_audio_track: true,
    };

    let Some(chunks_start) = detected.payload_pos.checked_add(12) else {
        return meta;
    };
    if reader.seek(SeekFrom::Start(chunks_start)).is_err() {
        return meta;
    }

    let mut byte_rate: Option<u32> = None;
    let mut data_size: Option<u64> = None;
    let mut ds64_data_size: Option<u64> = None;
    let mut ds64_sample_count: Option<u64> = None;
    let mut fact_samples: Option<u64> = None;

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

        match chunk_id {
            b"ds64" if chunk_size >= 24 => {
                let mut ds64 = [0u8; 24];
                if reader.read_exact(&mut ds64).is_ok() {
                    ds64_data_size = Some(u64::from_le_bytes([
                        ds64[8], ds64[9], ds64[10], ds64[11], ds64[12], ds64[13], ds64[14], ds64[15],
                    ]));
                    ds64_sample_count = Some(u64::from_le_bytes([
                        ds64[16], ds64[17], ds64[18], ds64[19], ds64[20], ds64[21], ds64[22], ds64[23],
                    ]));
                }
            }
            b"fmt " if chunk_size >= 16 => {
                let mut fmt = [0u8; 16];
                if reader.read_exact(&mut fmt).is_ok() {
                    let channels = u16::from_le_bytes([fmt[2], fmt[3]]);
                    let sample_rate = u32::from_le_bytes([fmt[4], fmt[5], fmt[6], fmt[7]]);
                    let avg_byte_rate = u32::from_le_bytes([fmt[8], fmt[9], fmt[10], fmt[11]]);
                    meta.channels = u8::try_from(channels).ok().filter(|&c| c > 0);
                    meta.sample_rate_hz = (sample_rate > 0).then_some(sample_rate);
                    byte_rate = (avg_byte_rate > 0).then_some(avg_byte_rate);
                    meta.bitrate_kbps = byte_rate.map(|br| (br.saturating_mul(8)) / 1000);
                }
            }
            b"fact" if chunk_size >= 4 => {
                let mut fact = [0u8; 4];
                if reader.read_exact(&mut fact).is_ok() {
                    let samples = u32::from_le_bytes(fact) as u64;
                    if samples > 0 {
                        fact_samples = Some(samples);
                    }
                }
            }
            b"data" => {
                let actual = if chunk_size == u32::MAX as u64 {
                    ds64_data_size.unwrap_or_else(|| detected.stream_end.saturating_sub(payload_start))
                } else {
                    chunk_size.min(detected.stream_end.saturating_sub(payload_start))
                };
                data_size = Some(actual);
            }
            _ => {}
        }

        if next_pos > detected.stream_end || reader.seek(SeekFrom::Start(next_pos)).is_err() {
            break;
        }
    }

    if let (Some(sr), Some(samples)) = (meta.sample_rate_hz, ds64_sample_count.or(fact_samples)) {
        if sr > 0 && samples > 0 {
            meta.duration_ms = Some(scale_to_ms(samples, sr as u64));
        }
    }
    if meta.duration_ms.is_none() {
        if let (Some(bytes), Some(br)) = (data_size, byte_rate) {
            if br > 0 {
                meta.duration_ms = Some(scale_to_ms(bytes, br as u64));
            }
        }
    }

    meta
}

fn probe_aiff_header<R: Read + Seek>(
    reader: &mut R,
    detected: DetectedAudio,
) -> AudioHeaderMetadata {
    let mut meta = AudioHeaderMetadata {
        format: AudioFormat::Aiff,
        duration_ms: None,
        sample_rate_hz: None,
        channels: None,
        bitrate_kbps: None,
        has_audio_track: true,
    };

    let Some(chunks_start) = detected.payload_pos.checked_add(12) else {
        return meta;
    };
    if reader.seek(SeekFrom::Start(chunks_start)).is_err() {
        return meta;
    }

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
        let chunk_size = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
        let payload_start = pos.saturating_add(8);
        let padded_size = chunk_size.saturating_add(chunk_size & 1);
        let next_pos = payload_start.saturating_add(padded_size);

        if chunk_id == b"COMM" && chunk_size >= 18 {
            let mut comm = [0u8; 18];
            if reader.read_exact(&mut comm).is_ok() {
                let channels = u16::from_be_bytes([comm[0], comm[1]]);
                let num_frames = u32::from_be_bytes([comm[2], comm[3], comm[4], comm[5]]) as u64;
                let sample_bits = u16::from_be_bytes([comm[6], comm[7]]) as u64;
                let sample_rate = parse_ieee80_extended(&comm[8..18]);

                meta.channels = u8::try_from(channels).ok().filter(|&c| c > 0);
                meta.sample_rate_hz = sample_rate;
                if let Some(sr) = sample_rate {
                    if sr > 0 && num_frames > 0 {
                        meta.duration_ms = Some(scale_to_ms(num_frames, sr as u64));
                    }
                    if channels > 0 && sample_bits > 0 {
                        let bps = (sr as u64)
                            .saturating_mul(channels as u64)
                            .saturating_mul(sample_bits);
                        meta.bitrate_kbps = u32::try_from(bps / 1000).ok().filter(|&b| b > 0);
                    }
                }
            }
            break;
        }

        if next_pos > detected.stream_end || reader.seek(SeekFrom::Start(next_pos)).is_err() {
            break;
        }
    }

    meta
}

fn parse_ieee80_extended(bytes: &[u8]) -> Option<u32> {
    if bytes.len() < 10 {
        return None;
    }
    let sign = (bytes[0] & 0x80) != 0;
    let exponent = (((bytes[0] & 0x7F) as i32) << 8) | (bytes[1] as i32);
    let mantissa = u64::from_be_bytes([
        bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9],
    ]);
    if sign || (exponent == 0 && mantissa == 0) || exponent == 0x7FFF {
        return None;
    }
    let exp = exponent - 16_383 - 63;
    let val = if exp >= 0 {
        if exp >= 64 {
            return None;
        }
        (mantissa as f64) * 2.0_f64.powi(exp)
    } else {
        (mantissa as f64) * 2.0_f64.powi(exp)
    };
    if !val.is_finite() || val < 1.0 || val > u32::MAX as f64 {
        return None;
    }
    Some(val.round() as u32)
}

fn probe_flac_header<R: Read + Seek>(
    reader: &mut R,
    detected: DetectedAudio,
) -> AudioHeaderMetadata {
    let mut meta = AudioHeaderMetadata {
        format: AudioFormat::Flac,
        duration_ms: None,
        sample_rate_hz: None,
        channels: None,
        bitrate_kbps: None,
        has_audio_track: true,
    };

    let Some(info_pos) = detected.payload_pos.checked_add(8) else {
        return meta;
    };
    if detected.stream_end.saturating_sub(info_pos) < 34
        || reader.seek(SeekFrom::Start(info_pos)).is_err()
    {
        return meta;
    }

    let mut info = [0u8; 34];
    if reader.read_exact(&mut info).is_err() {
        return meta;
    }

    let sample_rate = ((info[10] as u32) << 12) | ((info[11] as u32) << 4) | ((info[12] as u32) >> 4);
    let channels = ((info[12] >> 1) & 0x07) + 1;
    let total_samples = (((info[13] & 0x0F) as u64) << 32)
        | ((info[14] as u64) << 24)
        | ((info[15] as u64) << 16)
        | ((info[16] as u64) << 8)
        | (info[17] as u64);

    if sample_rate > 0 {
        meta.sample_rate_hz = Some(sample_rate);
    }
    meta.channels = Some(channels);

    if sample_rate > 0 && total_samples > 0 {
        let duration_ms = scale_to_ms(total_samples, sample_rate as u64);
        meta.duration_ms = Some(duration_ms);
        let audio_bytes = detected.stream_end.saturating_sub(detected.payload_pos);
        meta.bitrate_kbps = compute_bitrate_kbps(audio_bytes, duration_ms);
    }

    meta
}

fn probe_opus_header<R: Read + Seek>(
    reader: &mut R,
    detected: DetectedAudio,
) -> AudioHeaderMetadata {
    let mut meta = AudioHeaderMetadata {
        format: AudioFormat::Opus,
        duration_ms: None,
        sample_rate_hz: Some(48_000),
        channels: None,
        bitrate_kbps: None,
        has_audio_track: true,
    };

    if reader.seek(SeekFrom::Start(detected.payload_pos)).is_err() {
        return meta;
    }
    let prefix_len = detected
        .stream_end
        .saturating_sub(detected.payload_pos)
        .min(512) as usize;
    let mut prefix = vec![0u8; prefix_len];
    let Ok(n) = read_up_to(reader, &mut prefix) else {
        return meta;
    };
    prefix.truncate(n);

    if prefix.len() < 28 || &prefix[0..4] != b"OggS" {
        return meta;
    }
    let serial = u32::from_le_bytes([prefix[14], prefix[15], prefix[16], prefix[17]]);
    let page_segments = prefix[26] as usize;
    let Some(packet_start) = 27usize.checked_add(page_segments) else {
        return meta;
    };
    let Some(packet) = prefix.get(packet_start..) else {
        return meta;
    };
    if packet.len() < 19 || &packet[0..8] != b"OpusHead" {
        return meta;
    }
    let channels = packet[9];
    let pre_skip = u16::from_le_bytes([packet[10], packet[11]]) as u64;
    if channels > 0 {
        meta.channels = Some(channels);
    }

    if let Some(last_granule) =
        find_last_ogg_granulepos(reader, detected.payload_pos, detected.stream_end, Some(serial))
    {
        let total_samples_48k = last_granule.saturating_sub(pre_skip);
        let duration_ms = scale_to_ms(total_samples_48k, 48_000);
        meta.duration_ms = Some(duration_ms);
        let audio_bytes = detected.stream_end.saturating_sub(detected.payload_pos);
        meta.bitrate_kbps = compute_bitrate_kbps(audio_bytes, duration_ms);
    }

    meta
}

fn find_last_ogg_granulepos<R: Read + Seek>(
    reader: &mut R,
    start_pos: u64,
    stream_end: u64,
    expected_serial: Option<u32>,
) -> Option<u64> {
    let available = stream_end.saturating_sub(start_pos);
    let tail_len = available.min(MAX_OGG_TAIL_PROBE_BYTES);
    let tail_start = stream_end.saturating_sub(tail_len);
    reader.seek(SeekFrom::Start(tail_start)).ok()?;

    let mut tail = vec![0u8; tail_len as usize];
    let n = read_up_to(reader, &mut tail).ok()?;
    tail.truncate(n);

    if tail.len() < 27 {
        return None;
    }

    let mut idx = tail.len() - 27;
    loop {
        if &tail[idx..idx + 4] == b"OggS" && tail[idx + 4] == 0 {
            let serial = u32::from_le_bytes([
                tail[idx + 14],
                tail[idx + 15],
                tail[idx + 16],
                tail[idx + 17],
            ]);
            let serial_ok = expected_serial.is_none_or(|exp| exp == serial);
            let page_segments = tail[idx + 26] as usize;
            let header_ok = idx.saturating_add(27).saturating_add(page_segments) <= tail.len();
            if serial_ok && header_ok {
                let granule = u64::from_le_bytes([
                    tail[idx + 6],
                    tail[idx + 7],
                    tail[idx + 8],
                    tail[idx + 9],
                    tail[idx + 10],
                    tail[idx + 11],
                    tail[idx + 12],
                    tail[idx + 13],
                ]);
                if granule != u64::MAX && granule > 0 {
                    return Some(granule);
                }
            }
        }
        if idx == 0 {
            break;
        }
        idx -= 1;
    }

    None
}

fn probe_mp3_header<R: Read + Seek>(reader: &mut R, detected: DetectedAudio) -> AudioHeaderMetadata {
    let mut meta = AudioHeaderMetadata {
        format: AudioFormat::Mp3,
        duration_ms: None,
        sample_rate_hz: None,
        channels: None,
        bitrate_kbps: None,
        has_audio_track: true,
    };

    if reader.seek(SeekFrom::Start(detected.payload_pos)).is_err() {
        return meta;
    }
    let read_len = (detected.stream_end.saturating_sub(detected.payload_pos)).min(512) as usize;
    let mut buf = vec![0u8; read_len];
    let Ok(n) = read_up_to(reader, &mut buf) else {
        return meta;
    };
    buf.truncate(n);

    let Some(hdr) = parse_mpeg_audio_header(&buf) else {
        return meta;
    };
    meta.sample_rate_hz = Some(hdr.sample_rate_hz);
    meta.channels = Some(hdr.channels);

    let mut audio_end = detected.stream_end;
    if audio_end.saturating_sub(detected.payload_pos) >= ID3V1_TAG_BYTES
        && has_id3v1_tag(reader, audio_end - ID3V1_TAG_BYTES)
    {
        audio_end -= ID3V1_TAG_BYTES;
    }
    let audio_bytes = audio_end.saturating_sub(detected.payload_pos);

    if let Some((total_frames, vbr_bytes)) = parse_mp3_vbr_header(&buf, hdr) {
        let total_samples = (total_frames as u64).saturating_mul(hdr.samples_per_frame);
        let duration_ms = scale_to_ms(total_samples, hdr.sample_rate_hz as u64);
        meta.duration_ms = Some(duration_ms);
        let payload_bytes = vbr_bytes.map(u64::from).unwrap_or(audio_bytes);
        meta.bitrate_kbps = compute_bitrate_kbps(payload_bytes, duration_ms);
    } else if hdr.bitrate_kbps > 0 {
        meta.bitrate_kbps = Some(hdr.bitrate_kbps);
        let bitrate_bps = (hdr.bitrate_kbps as u64) * 1000;
        meta.duration_ms = Some(scale_to_ms(audio_bytes.saturating_mul(8), bitrate_bps));
    }

    meta
}

fn parse_mp3_vbr_header(frame: &[u8], hdr: MpegFrameHeader) -> Option<(u32, Option<u32>)> {
    let side_info_len = match (hdr.version, hdr.channels) {
        (0b11, 1) => 17,
        (0b11, _) => 32,
        (_, 1) => 9,
        (_, _) => 17,
    };
    let crc_len = if hdr.crc_protected { 2 } else { 0 };
    let xing_offset = 4usize.checked_add(crc_len)?.checked_add(side_info_len)?;

    if let Some(xing) = frame.get(xing_offset..) {
        if xing.len() >= 12 && (&xing[0..4] == b"Xing" || &xing[0..4] == b"Info") {
            let flags = u32::from_be_bytes([xing[4], xing[5], xing[6], xing[7]]);
            let mut offset = 8usize;
            let frames = if (flags & 0x01) != 0 {
                let slice = xing.get(offset..offset + 4)?;
                offset += 4;
                Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
            } else {
                None
            };
            let bytes = if (flags & 0x02) != 0 {
                xing.get(offset..offset + 4)
                    .map(|slice| u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
            } else {
                None
            };
            if let Some(frame_count) = frames.filter(|&c| c > 0) {
                return Some((frame_count, bytes));
            }
        }
    }

    // VBRI header always resides at offset 36 inside MPEG1 Layer III frames.
    if let Some(vbri) = frame.get(36..) {
        if vbri.len() >= 18 && &vbri[0..4] == b"VBRI" {
            let bytes = u32::from_be_bytes([vbri[10], vbri[11], vbri[12], vbri[13]]);
            let frames = u32::from_be_bytes([vbri[14], vbri[15], vbri[16], vbri[17]]);
            if frames > 0 {
                return Some((frames, (bytes > 0).then_some(bytes)));
            }
        }
    }

    None
}

fn probe_container_header_owned_file(
    mut file: File,
    start_pos: u64,
    stream_end: u64,
    detected: DetectedAudio,
    _filename_hint: Option<&str>,
) -> AudioHeaderMetadata {
    let fallback = fill_container_fallbacks(
        &mut file,
        detected,
        AudioHeaderMetadata {
            format: detected.format,
            duration_ms: None,
            sample_rate_hz: None,
            channels: None,
            bitrate_kbps: None,
            has_audio_track: !detected.format.is_video_container(),
        },
    );
    let ogg_tail_granule = if detected.format == AudioFormat::Ogg {
        find_last_ogg_granulepos(&mut file, detected.payload_pos, detected.stream_end, None)
    } else {
        None
    };

    let seek_target = if detected.format == AudioFormat::Aac && detected.payload_pos > start_pos {
        detected.payload_pos
    } else {
        start_pos
    };
    let _ = file.seek(SeekFrom::Start(seek_target));
    let audio_bytes = stream_end.saturating_sub(detected.payload_pos);

    let symphonia_meta = probe_with_symphonia(Box::new(file), detected.format, audio_bytes, None);

    if let Some(mut meta) = symphonia_meta {
        if detected.format == AudioFormat::Ogg && meta.duration_ms.is_none() {
            if let (Some(sr), Some(last_granule)) = (meta.sample_rate_hz, ogg_tail_granule) {
                if sr > 0 {
                    let dur = scale_to_ms(last_granule, sr as u64);
                    meta.duration_ms = Some(dur);
                    meta.bitrate_kbps = compute_bitrate_kbps(audio_bytes, dur);
                }
            }
        }
        if meta.has_audio_track {
            if fallback.has_audio_track {
                meta.sample_rate_hz = meta.sample_rate_hz.or(fallback.sample_rate_hz);
                meta.channels = meta.channels.or(fallback.channels);
                meta.duration_ms = meta.duration_ms.or(fallback.duration_ms);
                meta.bitrate_kbps = meta.bitrate_kbps.or(fallback.bitrate_kbps);
            }
            return meta;
        }
        return if fallback.has_audio_track {
            fallback
        } else {
            meta
        };
    }

    fallback
}

fn probe_container_header_generic<R: Read + Seek>(
    reader: &mut R,
    start_pos: u64,
    detected: DetectedAudio,
) -> AudioHeaderMetadata {
    let seek_target = if detected.format == AudioFormat::Aac && detected.payload_pos > start_pos {
        detected.payload_pos
    } else {
        start_pos
    };
    let available = detected.stream_end.saturating_sub(seek_target);
    let audio_bytes = detected.stream_end.saturating_sub(detected.payload_pos);

    let mut symphonia_meta = None;
    if available <= MAX_SYMPHONIA_MEMORY_PROBE_BYTES
        && reader.seek(SeekFrom::Start(seek_target)).is_ok()
    {
        let mut buf = vec![0u8; available as usize];
        if let Ok(n) = read_up_to(reader, &mut buf) {
            buf.truncate(n);
            symphonia_meta = probe_with_symphonia(
                Box::new(Cursor::new(buf)),
                detected.format,
                audio_bytes,
                None,
            );
        }
    } else if detected.format == AudioFormat::Ogg
        && reader.seek(SeekFrom::Start(seek_target)).is_ok()
    {
        let head_len = available.min(MAX_OGG_HEAD_PROBE_BYTES) as usize;
        let mut head = vec![0u8; head_len];
        if let Ok(n) = read_up_to(reader, &mut head) {
            head.truncate(n);
            let mut partial = probe_with_symphonia(
                Box::new(Cursor::new(head)),
                AudioFormat::Ogg,
                audio_bytes,
                None,
            );
            if let Some(meta) = partial.as_mut() {
                if meta.duration_ms.is_none() {
                    if let (Some(sr), Some(last_granule)) = (
                        meta.sample_rate_hz,
                        find_last_ogg_granulepos(reader, detected.payload_pos, detected.stream_end, None),
                    ) {
                        if sr > 0 {
                            let dur = scale_to_ms(last_granule, sr as u64);
                            meta.duration_ms = Some(dur);
                            meta.bitrate_kbps = compute_bitrate_kbps(audio_bytes, dur);
                        }
                    }
                }
            }
            symphonia_meta = partial;
        }
    }

    if let Some(meta) = symphonia_meta {
        if meta.has_audio_track && (meta.sample_rate_hz.is_some() || !detected.format.is_video_container()) {
            return fill_container_fallbacks(reader, detected, meta);
        }
        if detected.format.is_video_container() && !meta.has_audio_track {
            return meta;
        }
    }

    fill_container_fallbacks(
        reader,
        detected,
        AudioHeaderMetadata {
            format: detected.format,
            duration_ms: None,
            sample_rate_hz: None,
            channels: None,
            bitrate_kbps: None,
            has_audio_track: !detected.format.is_video_container(),
        },
    )
}

fn fill_container_fallbacks<R: Read + Seek>(
    reader: &mut R,
    detected: DetectedAudio,
    mut meta: AudioHeaderMetadata,
) -> AudioHeaderMetadata {
    match detected.format {
        AudioFormat::Aac => {
            if (meta.sample_rate_hz.is_none() || meta.channels.is_none())
                && reader.seek(SeekFrom::Start(detected.payload_pos)).is_ok()
            {
                let mut hdr = [0u8; 7];
                if reader.read_exact(&mut hdr).is_ok() {
                    if let Some(adts) = parse_adts_header(&hdr) {
                        meta.has_audio_track = true;
                        meta.sample_rate_hz.get_or_insert(adts.sample_rate_hz);
                        if adts.channel_config > 0 {
                            meta.channels.get_or_insert(adts.channel_config);
                        }
                    }
                }
            }
        }
        AudioFormat::Mp4 | AudioFormat::Mov | AudioFormat::M4a => {
            let scan = scan_isobmff_tracks(reader, detected.payload_pos, detected.stream_end);
            if scan.saw_audio {
                meta.has_audio_track = true;
                meta.sample_rate_hz = meta.sample_rate_hz.or(scan.sample_rate_hz);
                meta.channels = meta.channels.or(scan.channels);
                meta.duration_ms = meta.duration_ms.or(scan.duration_ms);
                if detected.format == AudioFormat::M4a {
                    if let Some(dur) = meta.duration_ms {
                        let audio_bytes = detected.stream_end.saturating_sub(detected.payload_pos);
                        meta.bitrate_kbps = meta.bitrate_kbps.or_else(|| compute_bitrate_kbps(audio_bytes, dur));
                    }
                }
            } else if scan.saw_video {
                meta.has_audio_track = false;
                meta.duration_ms = None;
                meta.sample_rate_hz = None;
                meta.channels = None;
                meta.bitrate_kbps = None;
            }
        }
        _ => {}
    }
    meta
}

fn probe_with_symphonia(
    source: Box<dyn MediaSource>,
    format: AudioFormat,
    audio_bytes: u64,
    filename_hint: Option<&str>,
) -> Option<AudioHeaderMetadata> {
    let mss = MediaSourceStream::new(source, Default::default());
    let mut hint = Hint::new();
    let ext = filename_hint
        .and_then(|name| Path::new(name).extension().and_then(|e| e.to_str()))
        .unwrap_or_else(|| format.primary_extension());
    hint.with_extension(ext);

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .ok()
        .or_else(|| {
            // If caller passed a misleading extension hint, Symphonia may fail on hint mismatch;
            // we only have owned source here so callers using File should prefer format extension.
            None
        })?;

    let track = probed.format.tracks().iter().find(|t| {
        t.codec_params.codec != CODEC_TYPE_NULL
            || t.codec_params.sample_rate.is_some()
            || t.codec_params.channels.is_some()
    });

    let Some(track) = track else {
        return Some(AudioHeaderMetadata {
            format,
            duration_ms: None,
            sample_rate_hz: None,
            channels: None,
            bitrate_kbps: None,
            has_audio_track: false,
        });
    };

    let params = &track.codec_params;
    let sample_rate_hz = params.sample_rate;
    let channels = params
        .channels
        .map(|ch| ch.count())
        .or_else(|| params.channel_layout.map(|layout| layout.into_channels().count()))
        .and_then(|count| u8::try_from(count).ok())
        .filter(|&c| c > 0);

    let duration_ms = match (params.time_base, params.n_frames, sample_rate_hz) {
        (Some(tb), Some(frames), _) => {
            let time = tb.calc_time(frames);
            let secs_ms = time.seconds.saturating_mul(1000);
            let frac_ms = (time.frac * 1000.0).round().max(0.0) as u64;
            Some(secs_ms.saturating_add(frac_ms))
        }
        (None, Some(frames), Some(sr)) if sr > 0 => Some(scale_to_ms(frames, sr as u64)),
        _ => None,
    };

    let bitrate_kbps = if !format.is_video_container() {
        duration_ms.and_then(|dur| compute_bitrate_kbps(audio_bytes, dur))
    } else {
        None
    };

    Some(AudioHeaderMetadata {
        format,
        duration_ms,
        sample_rate_hz,
        channels,
        bitrate_kbps,
        has_audio_track: true,
    })
}

fn scale_to_ms(units: u64, units_per_sec: u64) -> u64 {
    if units_per_sec == 0 {
        return 0;
    }
    let ms = (units as u128).saturating_mul(1000) / (units_per_sec as u128);
    ms.min(u64::MAX as u128) as u64
}

fn compute_bitrate_kbps(bytes: u64, duration_ms: u64) -> Option<u32> {
    if duration_ms == 0 || bytes == 0 {
        return None;
    }
    let kbps = (bytes as u128).saturating_mul(8) / (duration_ms as u128);
    u32::try_from(kbps).ok().filter(|&b| b > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_id3v2_tag(major_ver: u8, flags: u8, body: &[u8], zero_pad: usize) -> Vec<u8> {
        let size = body.len() as u32;
        let synchsafe = [
            ((size >> 21) & 0x7F) as u8,
            ((size >> 14) & 0x7F) as u8,
            ((size >> 7) & 0x7F) as u8,
            (size & 0x7F) as u8,
        ];
        let mut out = Vec::with_capacity(10 + body.len() + 10 + zero_pad);
        out.extend_from_slice(b"ID3");
        out.push(major_ver);
        out.push(0);
        out.push(flags);
        out.extend_from_slice(&synchsafe);
        out.extend_from_slice(body);
        if (flags & 0x10) != 0 {
            out.extend_from_slice(b"3DI");
            out.push(major_ver);
            out.push(0);
            out.push(flags);
            out.extend_from_slice(&synchsafe);
        }
        out.resize(out.len() + zero_pad, 0);
        out
    }

    fn build_wav(sample_rate: u32, channels: u16, bits_per_sample: u16, frames: u32) -> Vec<u8> {
        let block_align = channels * (bits_per_sample / 8);
        let byte_rate = sample_rate * block_align as u32;
        let data_len = frames * block_align as u32;
        let riff_len = 4 + (8 + 16) + (8 + data_len);

        let mut out = Vec::with_capacity((riff_len + 8) as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_len.to_le_bytes());
        out.extend_from_slice(b"WAVE");

        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits_per_sample.to_le_bytes());

        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        out.resize(out.len() + data_len as usize, 0);
        out
    }

    fn encode_ieee80_sample_rate(sample_rate: u32) -> [u8; 10] {
        // Valid for positive integer sample rates (e.g. 44100, 48000).
        let leading = sample_rate.leading_zeros();
        let shift = 32 + leading;
        let mantissa = (sample_rate as u64) << shift;
        let exp = (16_383u16 + 31 - leading as u16) & 0x7FFF;
        let mut out = [0u8; 10];
        out[0..2].copy_from_slice(&exp.to_be_bytes());
        out[2..10].copy_from_slice(&mantissa.to_be_bytes());
        out
    }

    fn build_aiff(sample_rate: u32, channels: u16, sample_bits: u16, num_frames: u32) -> Vec<u8> {
        let mut comm = Vec::with_capacity(18);
        comm.extend_from_slice(&channels.to_be_bytes());
        comm.extend_from_slice(&num_frames.to_be_bytes());
        comm.extend_from_slice(&sample_bits.to_be_bytes());
        comm.extend_from_slice(&encode_ieee80_sample_rate(sample_rate));

        let form_len = 4 + 8 + comm.len() as u32;
        let mut out = Vec::with_capacity((form_len + 8) as usize);
        out.extend_from_slice(b"FORM");
        out.extend_from_slice(&form_len.to_be_bytes());
        out.extend_from_slice(b"AIFF");
        out.extend_from_slice(b"COMM");
        out.extend_from_slice(&(comm.len() as u32).to_be_bytes());
        out.extend_from_slice(&comm);
        out
    }

    fn build_flac(sample_rate: u32, channels: u8, bits_per_sample: u8, total_samples: u64, audio_len: usize) -> Vec<u8> {
        let mut info = [0u8; 34];
        info[0..2].copy_from_slice(&4096u16.to_be_bytes());
        info[2..4].copy_from_slice(&4096u16.to_be_bytes());
        info[10] = (sample_rate >> 12) as u8;
        info[11] = (sample_rate >> 4) as u8;
        info[12] = (((sample_rate & 0x0F) as u8) << 4)
            | (((channels - 1) & 0x07) << 1)
            | (((bits_per_sample - 1) >> 4) & 0x01);
        info[13] = (((bits_per_sample - 1) & 0x0F) << 4) | (((total_samples >> 32) & 0x0F) as u8);
        info[14..18].copy_from_slice(&(total_samples as u32).to_be_bytes());

        let mut out = Vec::with_capacity(8 + 34 + audio_len);
        out.extend_from_slice(b"fLaC");
        out.push(0x80); // last-metadata-block = 1, type = 0 (STREAMINFO)
        out.extend_from_slice(&[0x00, 0x00, 34]);
        out.extend_from_slice(&info);
        out.resize(out.len() + audio_len, 0xAA);
        out
    }

    fn build_ogg_page(header_type: u8, granulepos: u64, serial: u32, seq: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(27 + 1 + payload.len());
        out.extend_from_slice(b"OggS");
        out.push(0); // version
        out.push(header_type);
        out.extend_from_slice(&granulepos.to_le_bytes());
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&seq.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // CRC (unused by sniffing/tail granule probe)
        out.push(1); // 1 segment
        out.push(payload.len() as u8);
        out.extend_from_slice(payload);
        out
    }

    fn build_opus(channels: u8, pre_skip: u16, end_granule_48k: u64) -> Vec<u8> {
        let mut opus_head = Vec::with_capacity(19);
        opus_head.extend_from_slice(b"OpusHead");
        opus_head.push(1); // version
        opus_head.push(channels);
        opus_head.extend_from_slice(&pre_skip.to_le_bytes());
        opus_head.extend_from_slice(&44_100u32.to_le_bytes()); // input_sample_rate
        opus_head.extend_from_slice(&0i16.to_le_bytes()); // output_gain
        opus_head.push(0); // mapping family 0

        let mut out = build_ogg_page(0x02, 0, 42, 0, &opus_head);
        out.extend_from_slice(&build_ogg_page(0x00, 0, 42, 1, b"OpusTags\x00\x00\x00\x00\x00\x00\x00\x00"));
        out.extend_from_slice(&build_ogg_page(0x04, end_granule_48k, 42, 2, &[0xFC, 0x00, 0x00]));
        out
    }

    fn build_vorbis_ogg_header() -> Vec<u8> {
        let mut ident = Vec::with_capacity(30);
        ident.push(0x01);
        ident.extend_from_slice(b"vorbis");
        ident.extend_from_slice(&0u32.to_le_bytes()); // version
        ident.push(2); // channels
        ident.extend_from_slice(&44_100u32.to_le_bytes()); // sample rate
        ident.extend_from_slice(&0i32.to_le_bytes()); // max bitrate
        ident.extend_from_slice(&128_000i32.to_le_bytes()); // nominal bitrate
        ident.extend_from_slice(&0i32.to_le_bytes()); // min bitrate
        ident.push(0xB8); // blocksize_0/1
        ident.push(0x01); // framing flag

        let mut out = build_ogg_page(0x02, 0, 9, 0, &ident);
        out.extend_from_slice(&build_ogg_page(0x04, 88_200, 9, 1, b"\x03vorbis\x00\x00\x00\x00\x00\x00\x00\x00\x01"));
        out
    }

    fn build_adts_frame(sr_idx: u8, channel_config: u8, payload_len: usize) -> Vec<u8> {
        let frame_len = 7 + payload_len;
        let mut out = vec![0u8; frame_len];
        out[0] = 0xFF;
        out[1] = 0xF1; // MPEG-4, layer 0, no CRC
        out[2] = (1 << 6) | ((sr_idx & 0x0F) << 2) | ((channel_config >> 2) & 0x01);
        out[3] = ((channel_config & 0x03) << 6) | (((frame_len >> 11) & 0x03) as u8);
        out[4] = ((frame_len >> 3) & 0xFF) as u8;
        out[5] = (((frame_len & 0x07) as u8) << 5) | 0x1F;
        out[6] = 0xFC;
        out
    }

    fn build_mp3_frame_mpeg1_l3(bitrate_idx: u8, sr_idx: u8, stereo: bool) -> Vec<u8> {
        let sr = [44_100u32, 48_000, 32_000][sr_idx as usize];
        let br = [
            0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
        ][bitrate_idx as usize]
            * 1000;
        let size = (144 * br / sr) as usize;
        let mut frame = vec![0u8; size];
        frame[0] = 0xFF;
        frame[1] = 0xFB; // MPEG-1, Layer III, no CRC
        frame[2] = (bitrate_idx << 4) | (sr_idx << 2);
        frame[3] = if stereo { 0x00 } else { 0xC0 };
        frame
    }

    fn build_isobmff_box(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let total = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(total as usize);
        out.extend_from_slice(&total.to_be_bytes());
        out.extend_from_slice(box_type);
        out.extend_from_slice(payload);
        out
    }

    fn build_isobmff_ftyp(major: &[u8; 4], compat: &[&[u8; 4]]) -> Vec<u8> {
        let mut payload = Vec::with_capacity(8 + compat.len() * 4);
        payload.extend_from_slice(major);
        payload.extend_from_slice(&0u32.to_be_bytes());
        for brand in compat {
            payload.extend_from_slice(*brand);
        }
        build_isobmff_box(b"ftyp", &payload)
    }

    fn build_mvhd_v0(timescale: u32, duration: u32) -> Vec<u8> {
        let mut payload = vec![0u8; 100];
        payload[12..16].copy_from_slice(&timescale.to_be_bytes());
        payload[16..20].copy_from_slice(&duration.to_be_bytes());
        build_isobmff_box(b"mvhd", &payload)
    }

    fn build_hdlr(handler: &[u8; 4]) -> Vec<u8> {
        let mut payload = vec![0u8; 24];
        payload[8..12].copy_from_slice(handler);
        build_isobmff_box(b"hdlr", &payload)
    }

    fn build_audio_trak(timescale: u32, duration: u32, channels: u16, sample_rate: u32) -> Vec<u8> {
        let mut mdhd_payload = vec![0u8; 24];
        mdhd_payload[12..16].copy_from_slice(&timescale.to_be_bytes());
        mdhd_payload[16..20].copy_from_slice(&duration.to_be_bytes());
        let mdhd = build_isobmff_box(b"mdhd", &mdhd_payload);
        let hdlr = build_hdlr(b"soun");

        let mut mp4a_entry = vec![0u8; 28];
        mp4a_entry[16..18].copy_from_slice(&channels.to_be_bytes());
        mp4a_entry[24..28].copy_from_slice(&(sample_rate << 16).to_be_bytes());
        let mp4a = build_isobmff_box(b"mp4a", &mp4a_entry);

        let mut stsd_payload = vec![0u8; 8];
        stsd_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_payload.extend_from_slice(&mp4a);
        let stsd = build_isobmff_box(b"stsd", &stsd_payload);
        let stbl = build_isobmff_box(b"stbl", &stsd);
        let minf = build_isobmff_box(b"minf", &stbl);

        let mut mdia_payload = Vec::new();
        mdia_payload.extend_from_slice(&mdhd);
        mdia_payload.extend_from_slice(&hdlr);
        mdia_payload.extend_from_slice(&minf);
        let mdia = build_isobmff_box(b"mdia", &mdia_payload);
        build_isobmff_box(b"trak", &mdia)
    }

    fn build_video_trak() -> Vec<u8> {
        let hdlr = build_hdlr(b"vide");
        let mdia = build_isobmff_box(b"mdia", &hdlr);
        build_isobmff_box(b"trak", &mdia)
    }

    fn build_ebml(doc_type: &str) -> Vec<u8> {
        let dt_bytes = doc_type.as_bytes();
        let mut header_body = Vec::with_capacity(3 + dt_bytes.len());
        header_body.extend_from_slice(&[0x42, 0x82]); // DocType ID
        header_body.push(0x80 | (dt_bytes.len() as u8)); // 1-byte VINT size
        header_body.extend_from_slice(dt_bytes);

        let mut out = Vec::with_capacity(5 + header_body.len());
        out.extend_from_slice(&[0x1A, 0x45, 0xDF, 0xA3]);
        out.push(0x80 | (header_body.len() as u8));
        out.extend_from_slice(&header_body);
        out
    }

    #[test]
    fn audio_format_catalog_roles_extensions_and_matrix() {
        assert_eq!(AudioFormat::ALL.len(), 12);
        assert_eq!(AudioFormat::CORE_TWO_WAY.len(), 8);
        assert_eq!(AudioFormat::INPUT_ONLY.len(), 4);

        for fmt in AudioFormat::CORE_TWO_WAY {
            assert_eq!(fmt.role(), FormatRole::TwoWay);
            assert!(fmt.is_output_supported());
            assert!(!fmt.is_video_container());
        }
        for fmt in AudioFormat::INPUT_ONLY {
            assert_eq!(fmt.role(), FormatRole::InputOnly);
            assert!(!fmt.is_output_supported());
            assert!(fmt.is_video_container());
        }

        assert_eq!(AudioFormat::from_extension(".WAVE"), Some(AudioFormat::Wav));
        assert_eq!(AudioFormat::from_extension("m4b"), Some(AudioFormat::M4a));
        assert_eq!(AudioFormat::from_extension("oga"), Some(AudioFormat::Ogg));
        assert_eq!(AudioFormat::from_extension("aif"), Some(AudioFormat::Aiff));
        assert_eq!(AudioFormat::from_extension("aifc"), Some(AudioFormat::Aiff));
        assert_eq!(AudioFormat::from_extension("m4v"), Some(AudioFormat::Mp4));
        assert_eq!(AudioFormat::from_extension("qt"), Some(AudioFormat::Mov));
        assert_eq!(AudioFormat::from_extension("mka"), Some(AudioFormat::Mkv));
        assert_eq!(AudioFormat::from_extension("wma"), None);

        assert_eq!(AudioFormat::Wav.default_target(), AudioFormat::Flac);
        assert_eq!(AudioFormat::Aiff.default_target(), AudioFormat::Flac);
        assert_eq!(AudioFormat::Flac.default_target(), AudioFormat::Mp3);
        assert_eq!(AudioFormat::Mp3.default_target(), AudioFormat::Wav);
        assert_eq!(AudioFormat::M4a.default_target(), AudioFormat::Mp3);
        assert_eq!(AudioFormat::Aac.default_target(), AudioFormat::M4a);
        assert_eq!(AudioFormat::Ogg.default_target(), AudioFormat::Mp3);
        assert_eq!(AudioFormat::Opus.default_target(), AudioFormat::Mp3);
        for video in AudioFormat::INPUT_ONLY {
            assert_eq!(video.default_target(), AudioFormat::Mp3);
        }

        let matrix = AudioCapabilityMatrix::default();
        assert_eq!(matrix.formats.len(), 12);
        assert_eq!(matrix.pairs.len(), 88);

        for source in AudioFormat::ALL {
            assert!(!matrix.is_pair_supported(source, source));
            let targets = matrix.get_supported_targets(source);
            assert!(!targets.contains(&source));
            for video in AudioFormat::INPUT_ONLY {
                assert!(!targets.contains(&video));
                assert!(!matrix.is_pair_supported(source, video));
            }
            assert_eq!(targets, AudioCapabilityMatrix::supported_targets_for(source));
        }

        let mp3_pair = matrix
            .pairs
            .iter()
            .find(|p| p.source_format == AudioFormat::Wav && p.target_format == AudioFormat::Mp3)
            .expect("wav->mp3 pair");
        assert!(mp3_pair.configurable_options.iter().any(|o| o.id == "bitrateKbps"));
        assert!(!mp3_pair.configurable_options.iter().any(|o| o.id == "bitDepth"));

        let wav_pair = matrix
            .pairs
            .iter()
            .find(|p| p.source_format == AudioFormat::Mp3 && p.target_format == AudioFormat::Wav)
            .expect("mp3->wav pair");
        assert!(!wav_pair.configurable_options.iter().any(|o| o.id == "bitrateKbps"));
        assert!(wav_pair.configurable_options.iter().any(|o| o.id == "bitDepth"));
    }

    #[test]
    fn detects_audio_formats_ignoring_extensions_and_unwrapping_id3v2() {
        let flac = build_flac(44_100, 2, 16, 44_100, 2048);
        assert_eq!(
            detect_audio_format_from_bytes(&flac, Some("song.mp3")),
            Some(AudioFormat::Flac)
        );

        let mut id3_flac = build_id3v2_tag(4, 0x10, b"TIT2\x00\x00\x00\x05\x00\x00\x03Test", 32);
        id3_flac.extend_from_slice(&flac);
        assert_eq!(
            detect_audio_format_from_bytes(&id3_flac, Some("renamed.mp3")),
            Some(AudioFormat::Flac)
        );

        let mut aac = build_adts_frame(4, 2, 10);
        aac.extend_from_slice(&build_adts_frame(4, 2, 10));
        assert_eq!(
            detect_audio_format_from_bytes(&aac, Some("clip.bin")),
            Some(AudioFormat::Aac)
        );

        let mut id3_aac = build_id3v2_tag(3, 0x00, b"TEST", 16);
        id3_aac.extend_from_slice(&aac);
        assert_eq!(
            detect_audio_format_from_bytes(&id3_aac, Some("track.mp3")),
            Some(AudioFormat::Aac)
        );

        let mut mp3 = build_mp3_frame_mpeg1_l3(9, 0, true);
        mp3.extend_from_slice(&build_mp3_frame_mpeg1_l3(9, 0, true));
        assert_eq!(
            detect_audio_format_from_bytes(&mp3, Some("notes.txt")),
            Some(AudioFormat::Mp3)
        );

        let mut id3_mp3 = build_id3v2_tag(3, 0x00, b"TAGDATA", 8);
        id3_mp3.extend_from_slice(&mp3);
        assert_eq!(
            detect_audio_format_from_bytes(&id3_mp3, Some("audio.flac")),
            Some(AudioFormat::Mp3)
        );

        let wav = build_wav(48_000, 2, 16, 480);
        assert_eq!(
            detect_audio_format_from_bytes(&wav, Some("audio.ogg")),
            Some(AudioFormat::Wav)
        );

        let aiff = build_aiff(44_100, 2, 24, 44_100);
        assert_eq!(
            detect_audio_format_from_bytes(&aiff, Some("audio.wav")),
            Some(AudioFormat::Aiff)
        );

        let opus = build_opus(1, 312, 48_312);
        assert_eq!(
            detect_audio_format_from_bytes(&opus, Some("voice.ogg")),
            Some(AudioFormat::Opus)
        );

        let ogg_vorbis = build_vorbis_ogg_header();
        assert_eq!(
            detect_audio_format_from_bytes(&ogg_vorbis, Some("music.opus")),
            Some(AudioFormat::Ogg)
        );

        let ogg_flac = build_ogg_page(0x02, 0, 1, 0, b"\x7FFLAC\x01\x00\x00\x01fLaC");
        assert_eq!(
            detect_audio_format_from_bytes(&ogg_flac, Some("archive.mp3")),
            Some(AudioFormat::Ogg)
        );

        let webm = build_ebml("webm");
        assert_eq!(
            detect_audio_format_from_bytes(&webm, Some("recording.mkv")),
            Some(AudioFormat::Webm)
        );

        let mkv = build_ebml("matroska");
        assert_eq!(
            detect_audio_format_from_bytes(&mkv, Some("recording.webm")),
            Some(AudioFormat::Mkv)
        );
    }

    #[test]
    fn rejects_non_audio_files_and_false_sync_words() {
        // UTF-16LE BOM text (0xFF 0xFE looks like MPEG Layer I sync bits).
        for pad in [0usize, 16, 64, 128, 512] {
            let mut utf16 = vec![0xFF, 0xFE, b'H', 0x00, b'i', 0x00];
            utf16.resize(utf16.len() + pad, 0x20);
            assert_eq!(
                detect_audio_format_from_bytes(&utf16, Some("fake.mp3")),
                None,
                "utf16 len {} must not match mp3",
                utf16.len()
            );
        }

        // Single random sync headers with trailing junk.
        let random_mp3 = [0xFF, 0xFB, 0x90, 0x00, 0x01, 0x02, 0x03, 0x04];
        assert_eq!(detect_audio_format_from_bytes(&random_mp3, Some("x.mp3")), None);

        let random_aac = [0xFF, 0xF1, 0x50, 0x80, 0x02, 0x1F, 0xFC, 0xDE, 0xAD];
        assert_eq!(detect_audio_format_from_bytes(&random_aac, Some("x.aac")), None);

        // Non-WAVE RIFF containers.
        assert_eq!(
            detect_audio_format_from_bytes(b"RIFF\x20\x00\x00\x00WEBPxxxx", Some("img.wav")),
            None
        );
        assert_eq!(
            detect_audio_format_from_bytes(b"RIFF\x20\x00\x00\x00AVI xxxx", Some("vid.wav")),
            None
        );

        // Image ISOBMFF containers (AVIF / HEIC).
        let avif = build_isobmff_ftyp(b"avif", &[b"mif1"]);
        assert_eq!(detect_audio_format_from_bytes(&avif, Some("a.mp4")), None);
        let heic = build_isobmff_ftyp(b"heic", &[b"mif1"]);
        assert_eq!(detect_audio_format_from_bytes(&heic, Some("a.mov")), None);
        let mif1_avif = build_isobmff_ftyp(b"mif1", &[b"avif"]);
        assert_eq!(detect_audio_format_from_bytes(&mif1_avif, Some("a.m4a")), None);
        let mif1_heic = build_isobmff_ftyp(b"mif1", &[b"heic"]);
        assert_eq!(detect_audio_format_from_bytes(&mif1_heic, Some("a.mp4")), None);

        // Unknown Ogg and EBML.
        let ogv = build_ogg_page(0x02, 0, 1, 0, b"\x80theora\x03\x02");
        assert_eq!(detect_audio_format_from_bytes(&ogv, Some("v.ogg")), None);
        let unknown_ebml = build_ebml("custom");
        assert_eq!(detect_audio_format_from_bytes(&unknown_ebml, Some("x.mkv")), None);
    }

    #[test]
    fn distinguishes_isobmff_m4a_mp4_mov_and_restores_cursor() {
        let m4a_brand = build_isobmff_ftyp(b"M4A ", &[b"isom"]);
        assert_eq!(
            detect_audio_format_from_bytes(&m4a_brand, Some("audio.mp4")),
            Some(AudioFormat::M4a)
        );

        let mov_brand = build_isobmff_ftyp(b"qt  ", &[b"qt  "]);
        assert_eq!(
            detect_audio_format_from_bytes(&mov_brand, Some("video.mp4")),
            Some(AudioFormat::Mov)
        );

        // Generic isom with audio-only track -> M4A.
        let mut isom_audio = build_isobmff_ftyp(b"isom", &[b"mp42"]);
        let moov_audio = build_isobmff_box(
            b"moov",
            &[build_mvhd_v0(1000, 5000), build_audio_trak(44_100, 220_500, 2, 44_100)].concat(),
        );
        isom_audio.extend_from_slice(&moov_audio);
        assert_eq!(
            detect_audio_format_from_bytes(&isom_audio, Some("voice.mp4")),
            Some(AudioFormat::M4a)
        );

        // Generic isom with video + audio -> MP4.
        let mut isom_video = build_isobmff_ftyp(b"isom", &[b"mp42"]);
        let moov_video = build_isobmff_box(
            b"moov",
            &[
                build_mvhd_v0(1000, 10_000),
                build_video_trak(),
                build_audio_trak(48_000, 480_000, 2, 48_000),
            ]
            .concat(),
        );
        isom_video.extend_from_slice(&moov_video);
        assert_eq!(
            detect_audio_format_from_bytes(&isom_video, Some("movie.m4a")),
            Some(AudioFormat::Mp4)
        );

        // Legacy QuickTime without ftyp.
        let legacy_mov = build_isobmff_box(b"moov", &build_mvhd_v0(600, 3000));
        assert_eq!(
            detect_audio_format_from_bytes(&legacy_mov, Some("old.bin")),
            Some(AudioFormat::Mov)
        );

        // Extended 64-bit ftyp header.
        let mut ext_ftyp = Vec::new();
        ext_ftyp.extend_from_slice(&1u32.to_be_bytes());
        ext_ftyp.extend_from_slice(b"ftyp");
        ext_ftyp.extend_from_slice(&28u64.to_be_bytes());
        ext_ftyp.extend_from_slice(b"M4B ");
        ext_ftyp.extend_from_slice(&0u32.to_be_bytes());
        ext_ftyp.extend_from_slice(b"isom");
        assert_eq!(
            detect_audio_format_from_bytes(&ext_ftyp, Some("book.bin")),
            Some(AudioFormat::M4a)
        );

        // Verify stream position restoration.
        let mut cursor = Cursor::new(isom_video);
        cursor.set_position(0);
        assert_eq!(detect_audio_format(&mut cursor, None), Some(AudioFormat::Mp4));
        assert_eq!(cursor.position(), 0);
    }

    #[test]
    fn probes_audio_headers_accurately_including_silent_mp4() {
        // WAV: 48 kHz, stereo, 16-bit, 96,000 frames = 2,000 ms
        let wav = build_wav(48_000, 2, 16, 96_000);
        let wav_meta = probe_audio_header_from_bytes(&wav, Some("x.wav")).expect("wav probe");
        assert_eq!(wav_meta.format, AudioFormat::Wav);
        assert_eq!(wav_meta.sample_rate_hz, Some(48_000));
        assert_eq!(wav_meta.channels, Some(2));
        assert_eq!(wav_meta.duration_ms, Some(2_000));
        assert_eq!(wav_meta.bitrate_kbps, Some(1536));
        assert!(wav_meta.has_audio_track);

        // AIFF: 44.1 kHz, stereo, 24-bit, 88,200 frames = 2,000 ms
        let aiff = build_aiff(44_100, 2, 24, 88_200);
        let aiff_meta = probe_audio_header_from_bytes(&aiff, Some("x.aiff")).expect("aiff probe");
        assert_eq!(aiff_meta.format, AudioFormat::Aiff);
        assert_eq!(aiff_meta.sample_rate_hz, Some(44_100));
        assert_eq!(aiff_meta.channels, Some(2));
        assert_eq!(aiff_meta.duration_ms, Some(2_000));
        assert!(aiff_meta.has_audio_track);

        // ID3v2-prefixed FLAC: 44.1 kHz, stereo, 44,100 samples = 1,000 ms
        let mut id3_flac = build_id3v2_tag(4, 0, b"TAG", 12);
        id3_flac.extend_from_slice(&build_flac(44_100, 2, 16, 44_100, 8000));
        let flac_meta = probe_audio_header_from_bytes(&id3_flac, Some("x.mp3")).expect("flac probe");
        assert_eq!(flac_meta.format, AudioFormat::Flac);
        assert_eq!(flac_meta.sample_rate_hz, Some(44_100));
        assert_eq!(flac_meta.channels, Some(2));
        assert_eq!(flac_meta.duration_ms, Some(1_000));
        assert!(flac_meta.bitrate_kbps.is_some());
        assert!(flac_meta.has_audio_track);

        // OPUS: pre_skip 312, end granule 96,312 => 96,000 @ 48 kHz = 2,000 ms
        let opus = build_opus(2, 312, 96_312);
        let opus_meta = probe_audio_header_from_bytes(&opus, Some("x.ogg")).expect("opus probe");
        assert_eq!(opus_meta.format, AudioFormat::Opus);
        assert_eq!(opus_meta.sample_rate_hz, Some(48_000));
        assert_eq!(opus_meta.channels, Some(2));
        assert_eq!(opus_meta.duration_ms, Some(2_000));
        assert!(opus_meta.has_audio_track);

        // MP3 Xing VBR: 100 frames * 1152 / 44100 = 2612 ms
        let mut vbr_frame = build_mp3_frame_mpeg1_l3(9, 0, true);
        let xing_pos = 4 + 32; // MPEG-1 stereo side info
        vbr_frame[xing_pos..xing_pos + 4].copy_from_slice(b"Xing");
        vbr_frame[xing_pos + 4..xing_pos + 8].copy_from_slice(&0x03u32.to_be_bytes());
        vbr_frame[xing_pos + 8..xing_pos + 12].copy_from_slice(&100u32.to_be_bytes());
        vbr_frame[xing_pos + 12..xing_pos + 16].copy_from_slice(&40_000u32.to_be_bytes());
        let mut mp3_vbr = vbr_frame;
        mp3_vbr.extend_from_slice(&build_mp3_frame_mpeg1_l3(9, 0, true));
        let mp3_meta = probe_audio_header_from_bytes(&mp3_vbr, Some("vbr.mp3")).expect("mp3 probe");
        assert_eq!(mp3_meta.format, AudioFormat::Mp3);
        assert_eq!(mp3_meta.sample_rate_hz, Some(44_100));
        assert_eq!(mp3_meta.channels, Some(2));
        assert_eq!(mp3_meta.duration_ms, Some(2_612));
        assert!(mp3_meta.has_audio_track);

        // MP3 CBR with trailing ID3v1
        let mut mp3_cbr = Vec::new();
        for _ in 0..10 {
            mp3_cbr.extend_from_slice(&build_mp3_frame_mpeg1_l3(9, 0, false));
        }
        mp3_cbr.extend_from_slice(b"TAG");
        mp3_cbr.resize(mp3_cbr.len() + 125, 0);
        let cbr_meta = probe_audio_header_from_bytes(&mp3_cbr, Some("cbr.mp3")).expect("cbr probe");
        assert_eq!(cbr_meta.format, AudioFormat::Mp3);
        assert_eq!(cbr_meta.channels, Some(1));
        assert_eq!(cbr_meta.bitrate_kbps, Some(128));
        assert!(cbr_meta.duration_ms.is_some());

        // Silent video-only MP4 -> has_audio_track == false
        let mut silent_mp4 = build_isobmff_ftyp(b"isom", &[b"mp42"]);
        silent_mp4.extend_from_slice(&build_isobmff_box(
            b"moov",
            &[build_mvhd_v0(1000, 5000), build_video_trak()].concat(),
        ));
        let silent_meta =
            probe_audio_header_from_bytes(&silent_mp4, Some("silent.mp4")).expect("silent mp4");
        assert_eq!(silent_meta.format, AudioFormat::Mp4);
        assert!(!silent_meta.has_audio_track);

        // Audio-only generic isom -> M4A with duration and sample rate
        let mut m4a = build_isobmff_ftyp(b"isom", &[b"mp42"]);
        m4a.extend_from_slice(&build_isobmff_box(
            b"moov",
            &[build_mvhd_v0(1000, 3000), build_audio_trak(48_000, 144_000, 2, 48_000)].concat(),
        ));
        let m4a_meta = probe_audio_header_from_bytes(&m4a, Some("voice.mp4")).expect("m4a probe");
        assert_eq!(m4a_meta.format, AudioFormat::M4a);
        assert!(m4a_meta.has_audio_track);
        assert_eq!(m4a_meta.sample_rate_hz, Some(48_000));
        assert_eq!(m4a_meta.channels, Some(2));
        assert_eq!(m4a_meta.duration_ms, Some(3_000));
    }

    #[test]
    fn probe_audio_header_from_file_matches_fallbacks_and_ignores_wrong_extension() {
        let dir = std::env::temp_dir().join(format!(
            "localconvert-audio-probe-file-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create probe temp dir");

        let silent_path = dir.join("silent.mp4");
        let mut silent_mp4 = build_isobmff_ftyp(b"isom", &[b"mp42"]);
        silent_mp4.extend_from_slice(&build_isobmff_box(
            b"moov",
            &[build_mvhd_v0(1000, 5000), build_video_trak()].concat(),
        ));
        std::fs::write(&silent_path, &silent_mp4).expect("write silent mp4");

        let m4a_path = dir.join("voice.bin");
        let mut m4a = build_isobmff_ftyp(b"isom", &[b"mp42"]);
        m4a.extend_from_slice(&build_isobmff_box(
            b"moov",
            &[build_mvhd_v0(1000, 3000), build_audio_trak(48_000, 144_000, 2, 48_000)].concat(),
        ));
        std::fs::write(&m4a_path, &m4a).expect("write m4a");

        let wav_path = dir.join("tone.wav");
        std::fs::write(&wav_path, build_wav(48_000, 2, 16, 48_000)).expect("write wav");

        let silent_meta = probe_audio_header_from_file(
            File::open(&silent_path).expect("open silent"),
            Some("silent.mp4"),
        )
        .expect("probe silent file");
        assert_eq!(silent_meta.format, AudioFormat::Mp4);
        assert!(!silent_meta.has_audio_track);

        let m4a_meta = probe_audio_header_from_file(
            File::open(&m4a_path).expect("open m4a"),
            Some("voice.bin"),
        )
        .expect("probe m4a file");
        assert_eq!(m4a_meta.format, AudioFormat::M4a);
        assert!(m4a_meta.has_audio_track);
        assert_eq!(m4a_meta.sample_rate_hz, Some(48_000));
        assert_eq!(m4a_meta.channels, Some(2));
        assert_eq!(m4a_meta.duration_ms, Some(3_000));

        let wav_meta = probe_audio_header_from_file(
            File::open(&wav_path).expect("open wav"),
            Some("tone.wav"),
        )
        .expect("probe wav file");
        assert_eq!(wav_meta.format, AudioFormat::Wav);
        assert!(wav_meta.has_audio_track);
        assert_eq!(wav_meta.sample_rate_hz, Some(48_000));
        assert_eq!(wav_meta.channels, Some(2));
        assert_eq!(wav_meta.duration_ms, Some(1_000));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
