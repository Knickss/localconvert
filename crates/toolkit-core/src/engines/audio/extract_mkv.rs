use std::io::{ErrorKind, Read, Seek, SeekFrom};

use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatReader;

use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::AudioFormat;

use super::aac_m4a::{open_aac_packet_stream, ContainerAacConfig};
use super::dsp::sanitize_finite;
use super::mp3::open_mpeg_packet_stream;
use super::opus::{open_container_opus_stream, ContainerOpusConfig};
use super::symphonia_decoder::{open_symphonia_track_stream, probe_symphonia_format};
use super::{
    AudioConversionContext, AudioDecodeStream, AudioDecoder, AudioMediaSource, AudioStreamInfo,
    AudioTags, PcmChunk,
};

const MAX_EBML_ELEMENTS: usize = 4_096;
const MAX_CODEC_PRIVATE_BYTES: usize = 1_048_576;
const MAX_SEEKHEAD_JUMPS: usize = 16;
const MAX_CONSECUTIVE_DECODE_ERRORS: usize = 16;
const DEFAULT_TIMESTAMP_SCALE_NS: u64 = 1_000_000;
const OPUS_SAMPLE_RATE_HZ: u32 = 48_000;
const MAX_AAC_PRIMING_DELAY_SAMPLES: u64 = 8_192;

// EBML / Matroska element IDs
const ID_EBML: u64 = 0x1A45_DFA3;
const ID_SEGMENT: u64 = 0x1853_8067;
const ID_SEEK_HEAD: u64 = 0x114D_9B74;
const ID_SEEK: u64 = 0x4DBB;
const ID_SEEK_ID: u64 = 0x53AB;
const ID_SEEK_POSITION: u64 = 0x53AC;
const ID_INFO: u64 = 0x1549_A966;
const ID_TIMESTAMP_SCALE: u64 = 0x2A_D7B1;
const ID_DURATION: u64 = 0x4489;
const ID_CLUSTER: u64 = 0x1F43_B675;
const ID_TRACKS: u64 = 0x1654_AE6B;
const ID_TRACK_ENTRY: u64 = 0xAE;
const ID_TRACK_NUMBER: u64 = 0xD7;
const ID_TRACK_TYPE: u64 = 0x83;
const ID_FLAG_ENABLED: u64 = 0xB9;
const ID_FLAG_DEFAULT: u64 = 0x88;
const ID_CODEC_ID: u64 = 0x86;
const ID_CODEC_PRIVATE: u64 = 0x63A2;
const ID_CODEC_DELAY: u64 = 0x56AA;
const ID_SEEK_PRE_ROLL: u64 = 0x56BB;
const ID_AUDIO: u64 = 0xE1;
const ID_SAMPLING_FREQUENCY: u64 = 0xB5;
const ID_OUTPUT_SAMPLING_FREQUENCY: u64 = 0x78B5;
const ID_CHANNELS: u64 = 0x9F;
const ID_BIT_DEPTH: u64 = 0x6264;

pub struct MkvAudioExtractor;
pub struct WebmAudioExtractor;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MkvPcmFormat {
    U8,
    S16Le,
    S24Le,
    S32Le,
    S16Be,
    S24Be,
    S32Be,
    F32Le,
    F64Le,
}

impl MkvPcmFormat {
    fn bytes_per_sample(self) -> usize {
        match self {
            Self::U8 => 1,
            Self::S16Le | Self::S16Be => 2,
            Self::S24Le | Self::S24Be => 3,
            Self::S32Le | Self::S32Be | Self::F32Le => 4,
            Self::F64Le => 8,
        }
    }

    fn bits_per_sample(self) -> Option<u8> {
        match self {
            Self::U8 => Some(8),
            Self::S16Le | Self::S16Be => Some(16),
            Self::S24Le | Self::S24Be => Some(24),
            Self::S32Le | Self::S32Be => Some(32),
            Self::F32Le | Self::F64Le => None,
        }
    }

    fn decode_sample(self, bytes: &[u8]) -> f32 {
        match self {
            Self::U8 => (bytes[0] as f32 - 128.0) / 128.0,
            Self::S16Le => (i16::from_le_bytes([bytes[0], bytes[1]]) as f32) / 32_768.0,
            Self::S24Le => {
                let raw = (bytes[0] as i32) | ((bytes[1] as i32) << 8) | ((bytes[2] as i32) << 16);
                let signed = (raw << 8) >> 8;
                (signed as f32) / 8_388_608.0
            }
            Self::S32Le => {
                let v = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                ((v as f64) / 2_147_483_648.0) as f32
            }
            Self::S16Be => (i16::from_be_bytes([bytes[0], bytes[1]]) as f32) / 32_768.0,
            Self::S24Be => {
                let raw = ((bytes[0] as i32) << 16) | ((bytes[1] as i32) << 8) | (bytes[2] as i32);
                let signed = (raw << 8) >> 8;
                (signed as f32) / 8_388_608.0
            }
            Self::S32Be => {
                let v = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                ((v as f64) / 2_147_483_648.0) as f32
            }
            Self::F32Le => sanitize_finite(f32::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3],
            ])),
            Self::F64Le => sanitize_finite(
                f64::from_le_bytes([
                    bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
                ]) as f32,
            ),
        }
    }
}

#[derive(Debug, Clone)]
struct MkvTrackPreScan {
    track_number: u64,
    track_type: Option<u64>,
    flag_enabled: bool,
    flag_default: bool,
    codec_id: String,
    codec_private: Option<Vec<u8>>,
    codec_delay_ns: u64,
    _seek_pre_roll_ns: u64,
    has_audio_element: bool,
    sampling_frequency: Option<f64>,
    output_sampling_frequency: Option<f64>,
    channels: Option<u8>,
    bit_depth: Option<u8>,
}

impl Default for MkvTrackPreScan {
    fn default() -> Self {
        Self {
            track_number: 0,
            track_type: None,
            flag_enabled: true,
            flag_default: true,
            codec_id: String::new(),
            codec_private: None,
            codec_delay_ns: 0,
            _seek_pre_roll_ns: 0,
            has_audio_element: false,
            sampling_frequency: None,
            output_sampling_frequency: None,
            channels: None,
            bit_depth: None,
        }
    }
}

impl MkvTrackPreScan {
    fn is_audio(&self) -> bool {
        self.track_type == Some(2) || self.has_audio_element || self.codec_id.starts_with("A_")
    }

    fn effective_sample_rate_hz(&self) -> Option<u32> {
        let freq = self
            .output_sampling_frequency
            .filter(|f| f.is_finite() && *f >= 1.0)
            .or_else(|| self.sampling_frequency.filter(|f| f.is_finite() && *f >= 1.0))?;
        if freq > u32::MAX as f64 {
            return None;
        }
        Some(freq.round() as u32)
    }
}

#[derive(Debug)]
struct MkvPreScan {
    timestamp_scale_ns: u64,
    duration_ticks: Option<f64>,
    tracks: Vec<MkvTrackPreScan>,
}

impl Default for MkvPreScan {
    fn default() -> Self {
        Self {
            timestamp_scale_ns: DEFAULT_TIMESTAMP_SCALE_NS,
            duration_ticks: None,
            tracks: Vec::new(),
        }
    }
}

fn read_vint_id<R: Read + Seek + ?Sized>(reader: &mut R, limit_end: u64) -> Option<(u64, u64)> {
    let pos = reader.stream_position().ok()?;
    if pos >= limit_end {
        return None;
    }
    let mut first = [0u8; 1];
    reader.read_exact(&mut first).ok()?;
    if first[0] == 0 {
        return None;
    }
    let len = (first[0].leading_zeros() as usize) + 1;
    if len > 4 || limit_end.saturating_sub(pos) < len as u64 {
        return None;
    }
    let mut value = first[0] as u64;
    if len > 1 {
        let mut rest = [0u8; 3];
        reader.read_exact(&mut rest[..len - 1]).ok()?;
        for &b in &rest[..len - 1] {
            value = (value << 8) | (b as u64);
        }
    }
    Some((value, len as u64))
}

fn read_vint_size<R: Read + Seek + ?Sized>(reader: &mut R, limit_end: u64) -> Option<(Option<u64>, u64)> {
    let pos = reader.stream_position().ok()?;
    if pos >= limit_end {
        return None;
    }
    let mut first = [0u8; 1];
    reader.read_exact(&mut first).ok()?;
    if first[0] == 0 {
        return None;
    }
    let len = (first[0].leading_zeros() as usize) + 1;
    if len > 8 || limit_end.saturating_sub(pos) < len as u64 {
        return None;
    }
    let mask = if len == 8 { 0u8 } else { 0xFFu8 >> len };
    let mut value = (first[0] & mask) as u64;
    let mut all_ones = (first[0] & mask) == mask;
    if len > 1 {
        let mut rest = [0u8; 7];
        reader.read_exact(&mut rest[..len - 1]).ok()?;
        for &b in &rest[..len - 1] {
            value = (value << 8) | (b as u64);
            if b != 0xFF {
                all_ones = false;
            }
        }
    }
    if all_ones {
        Some((None, len as u64))
    } else {
        Some((Some(value), len as u64))
    }
}

struct EbmlHeader {
    id: u64,
    data_start: u64,
    data_end: Option<u64>,
}

fn read_ebml_header<R: Read + Seek + ?Sized>(
    reader: &mut R,
    limit_end: u64,
    elements_seen: &mut usize,
) -> Option<EbmlHeader> {
    if *elements_seen >= MAX_EBML_ELEMENTS {
        return None;
    }
    let (id, _) = read_vint_id(reader, limit_end)?;
    let (size_opt, _) = read_vint_size(reader, limit_end)?;
    let data_start = reader.stream_position().ok()?;
    let data_end = match size_opt {
        Some(sz) => {
            let end = data_start.checked_add(sz)?;
            if end > limit_end {
                return None;
            }
            Some(end)
        }
        None => None,
    };
    *elements_seen += 1;
    Some(EbmlHeader {
        id,
        data_start,
        data_end,
    })
}

fn read_uint_be<R: Read + Seek + ?Sized>(reader: &mut R, len: u64) -> Option<u64> {
    if len > 8 {
        return None;
    }
    let mut buf = [0u8; 8];
    let n = len as usize;
    if n > 0 {
        reader.read_exact(&mut buf[..n]).ok()?;
    }
    let mut value = 0u64;
    for &b in &buf[..n] {
        value = (value << 8) | (b as u64);
    }
    Some(value)
}

fn read_float_be<R: Read + Seek + ?Sized>(reader: &mut R, len: u64) -> Option<f64> {
    match len {
        4 => {
            let mut b = [0u8; 4];
            reader.read_exact(&mut b).ok()?;
            let v = f32::from_be_bytes(b) as f64;
            v.is_finite().then_some(v)
        }
        8 => {
            let mut b = [0u8; 8];
            reader.read_exact(&mut b).ok()?;
            let v = f64::from_be_bytes(b);
            v.is_finite().then_some(v)
        }
        _ => None,
    }
}

fn read_ascii_string<R: Read + Seek + ?Sized>(reader: &mut R, len: u64) -> Option<String> {
    let n = usize::try_from(len.min(1_024)).ok()?;
    let mut buf = vec![0u8; n];
    reader.read_exact(&mut buf).ok()?;
    let trimmed = match buf.iter().position(|&b| b == 0) {
        Some(idx) => &buf[..idx],
        None => &buf,
    };
    std::str::from_utf8(trimmed).ok().map(str::to_string)
}

fn parse_seek_head<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    end: u64,
    elements_seen: &mut usize,
    out_positions: &mut Vec<(u64, u64)>,
) {
    if reader.seek(SeekFrom::Start(start)).is_err() {
        return;
    }
    while let Some(hdr) = read_ebml_header(reader, end, elements_seen) {
        let Some(elem_end) = hdr.data_end else {
            break;
        };
        if hdr.id == ID_SEEK {
            let mut seek_id: Option<u64> = None;
            let mut seek_pos: Option<u64> = None;
            while let Some(sub) = read_ebml_header(reader, elem_end, elements_seen) {
                let Some(sub_end) = sub.data_end else {
                    break;
                };
                let sub_len = sub_end.saturating_sub(sub.data_start);
                match sub.id {
                    ID_SEEK_ID => seek_id = read_uint_be(reader, sub_len),
                    ID_SEEK_POSITION => seek_pos = read_uint_be(reader, sub_len),
                    _ => {}
                }
                if reader.seek(SeekFrom::Start(sub_end)).is_err() {
                    break;
                }
            }
            if let (Some(id), Some(pos)) = (seek_id, seek_pos) {
                if id == ID_INFO || id == ID_TRACKS {
                    out_positions.push((id, pos));
                }
            }
        }
        if reader.seek(SeekFrom::Start(elem_end)).is_err() {
            break;
        }
    }
}

fn parse_info<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    end: u64,
    elements_seen: &mut usize,
    scan: &mut MkvPreScan,
) {
    if reader.seek(SeekFrom::Start(start)).is_err() {
        return;
    }
    while let Some(hdr) = read_ebml_header(reader, end, elements_seen) {
        let Some(elem_end) = hdr.data_end else {
            break;
        };
        let len = elem_end.saturating_sub(hdr.data_start);
        match hdr.id {
            ID_TIMESTAMP_SCALE => {
                if let Some(scale) = read_uint_be(reader, len).filter(|&s| s > 0) {
                    scan.timestamp_scale_ns = scale;
                }
            }
            ID_DURATION => {
                if let Some(dur) = read_float_be(reader, len).filter(|&d| d > 0.0) {
                    scan.duration_ticks = Some(dur);
                }
            }
            _ => {}
        }
        if reader.seek(SeekFrom::Start(elem_end)).is_err() {
            break;
        }
    }
}

fn parse_audio_element<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    end: u64,
    elements_seen: &mut usize,
    track: &mut MkvTrackPreScan,
) {
    track.has_audio_element = true;
    track.sampling_frequency.get_or_insert(8_000.0);
    track.channels.get_or_insert(1);

    if reader.seek(SeekFrom::Start(start)).is_err() {
        return;
    }
    while let Some(hdr) = read_ebml_header(reader, end, elements_seen) {
        let Some(elem_end) = hdr.data_end else {
            break;
        };
        let len = elem_end.saturating_sub(hdr.data_start);
        match hdr.id {
            ID_SAMPLING_FREQUENCY => {
                if let Some(freq) = read_float_be(reader, len).filter(|&f| f > 0.0) {
                    track.sampling_frequency = Some(freq);
                }
            }
            ID_OUTPUT_SAMPLING_FREQUENCY => {
                if let Some(freq) = read_float_be(reader, len).filter(|&f| f > 0.0) {
                    track.output_sampling_frequency = Some(freq);
                }
            }
            ID_CHANNELS => {
                if let Some(ch) = read_uint_be(reader, len).and_then(|v| u8::try_from(v).ok()) {
                    track.channels = Some(ch);
                }
            }
            ID_BIT_DEPTH => {
                if let Some(bd) = read_uint_be(reader, len).and_then(|v| u8::try_from(v).ok()) {
                    track.bit_depth = Some(bd);
                }
            }
            _ => {}
        }
        if reader.seek(SeekFrom::Start(elem_end)).is_err() {
            break;
        }
    }
}

fn parse_track_entry<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    end: u64,
    elements_seen: &mut usize,
) -> Option<MkvTrackPreScan> {
    if reader.seek(SeekFrom::Start(start)).is_err() {
        return None;
    }
    let mut track = MkvTrackPreScan::default();
    let mut saw_number = false;
    while let Some(hdr) = read_ebml_header(reader, end, elements_seen) {
        let Some(elem_end) = hdr.data_end else {
            break;
        };
        let len = elem_end.saturating_sub(hdr.data_start);
        match hdr.id {
            ID_TRACK_NUMBER => {
                if let Some(num) = read_uint_be(reader, len) {
                    track.track_number = num;
                    saw_number = true;
                }
            }
            ID_TRACK_TYPE => {
                track.track_type = read_uint_be(reader, len);
            }
            ID_FLAG_ENABLED => {
                if let Some(v) = read_uint_be(reader, len) {
                    track.flag_enabled = v != 0;
                }
            }
            ID_FLAG_DEFAULT => {
                if let Some(v) = read_uint_be(reader, len) {
                    track.flag_default = v != 0;
                }
            }
            ID_CODEC_ID => {
                if let Some(id) = read_ascii_string(reader, len) {
                    track.codec_id = id;
                }
            }
            ID_CODEC_PRIVATE => {
                if len as usize <= MAX_CODEC_PRIVATE_BYTES {
                    let mut buf = vec![0u8; len as usize];
                    if reader.read_exact(&mut buf).is_ok() {
                        track.codec_private = Some(buf);
                    }
                }
            }
            ID_CODEC_DELAY => {
                if let Some(ns) = read_uint_be(reader, len) {
                    track.codec_delay_ns = ns;
                }
            }
            ID_SEEK_PRE_ROLL => {
                if let Some(ns) = read_uint_be(reader, len) {
                    track._seek_pre_roll_ns = ns;
                }
            }
            ID_AUDIO => {
                parse_audio_element(reader, hdr.data_start, elem_end, elements_seen, &mut track);
            }
            _ => {}
        }
        if reader.seek(SeekFrom::Start(elem_end)).is_err() {
            break;
        }
    }
    saw_number.then_some(track)
}

fn parse_tracks<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    end: u64,
    elements_seen: &mut usize,
) -> Vec<MkvTrackPreScan> {
    let mut tracks = Vec::new();
    if reader.seek(SeekFrom::Start(start)).is_err() {
        return tracks;
    }
    while let Some(hdr) = read_ebml_header(reader, end, elements_seen) {
        let Some(elem_end) = hdr.data_end else {
            break;
        };
        if hdr.id == ID_TRACK_ENTRY {
            if let Some(track) = parse_track_entry(reader, hdr.data_start, elem_end, elements_seen)
            {
                tracks.push(track);
            }
        }
        if reader.seek(SeekFrom::Start(elem_end)).is_err() {
            break;
        }
    }
    tracks
}

fn inspect_mkv_header(reader: &mut dyn AudioMediaSource) -> MkvPreScan {
    let mut scan = MkvPreScan::default();
    let Ok(stream_end) = reader.seek(SeekFrom::End(0)) else {
        let _ = reader.seek(SeekFrom::Start(0));
        return scan;
    };
    if reader.seek(SeekFrom::Start(0)).is_err() {
        return scan;
    }

    let mut elements_seen = 0usize;
    let Some(ebml_hdr) = read_ebml_header(reader, stream_end, &mut elements_seen) else {
        let _ = reader.seek(SeekFrom::Start(0));
        return scan;
    };
    if ebml_hdr.id != ID_EBML {
        let _ = reader.seek(SeekFrom::Start(0));
        return scan;
    }
    let Some(ebml_end) = ebml_hdr.data_end else {
        let _ = reader.seek(SeekFrom::Start(0));
        return scan;
    };
    if reader.seek(SeekFrom::Start(ebml_end)).is_err() {
        let _ = reader.seek(SeekFrom::Start(0));
        return scan;
    }

    let Some(seg_hdr) = read_ebml_header(reader, stream_end, &mut elements_seen) else {
        let _ = reader.seek(SeekFrom::Start(0));
        return scan;
    };
    if seg_hdr.id != ID_SEGMENT {
        let _ = reader.seek(SeekFrom::Start(0));
        return scan;
    }
    let seg_data_pos = seg_hdr.data_start;
    let seg_end = seg_hdr.data_end.unwrap_or(stream_end).min(stream_end);

    let mut seek_targets: Vec<(u64, u64)> = Vec::new();
    let mut saw_info = false;
    let mut saw_tracks = false;

    while let Some(hdr) = read_ebml_header(reader, seg_end, &mut elements_seen) {
        if hdr.id == ID_CLUSTER {
            break;
        }
        let Some(elem_end) = hdr.data_end else {
            break;
        };
        match hdr.id {
            ID_SEEK_HEAD => {
                parse_seek_head(reader, hdr.data_start, elem_end, &mut elements_seen, &mut seek_targets);
            }
            ID_INFO => {
                parse_info(reader, hdr.data_start, elem_end, &mut elements_seen, &mut scan);
                saw_info = true;
            }
            ID_TRACKS => {
                scan.tracks = parse_tracks(reader, hdr.data_start, elem_end, &mut elements_seen);
                saw_tracks = true;
            }
            _ => {}
        }
        if reader.seek(SeekFrom::Start(elem_end)).is_err() {
            break;
        }
    }

    // Follow SeekHead references if Info or Tracks were placed after Clusters.
    if !saw_tracks || !saw_info {
        for (target_id, rel_pos) in seek_targets.into_iter().take(MAX_SEEKHEAD_JUMPS) {
            if (target_id == ID_TRACKS && saw_tracks) || (target_id == ID_INFO && saw_info) {
                continue;
            }
            let Some(abs_pos) = seg_data_pos.checked_add(rel_pos) else {
                continue;
            };
            if abs_pos >= seg_end || reader.seek(SeekFrom::Start(abs_pos)).is_err() {
                continue;
            }
            let Some(hdr) = read_ebml_header(reader, seg_end, &mut elements_seen) else {
                continue;
            };
            let Some(elem_end) = hdr.data_end else {
                continue;
            };
            if hdr.id == ID_TRACKS && !saw_tracks {
                scan.tracks = parse_tracks(reader, hdr.data_start, elem_end, &mut elements_seen);
                saw_tracks = true;
            } else if hdr.id == ID_INFO && !saw_info {
                parse_info(reader, hdr.data_start, elem_end, &mut elements_seen, &mut scan);
                saw_info = true;
            }
        }
    }

    let _ = reader.seek(SeekFrom::Start(0));
    scan
}

#[derive(Debug, Clone)]
enum MkvCodecKind {
    Opus,
    Aac,
    Vorbis,
    Flac,
    Mp3,
    MpegL1L2,
    Pcm(MkvPcmFormat),
    Unsupported(String),
}

fn friendly_mkv_codec_name(codec_id: &str) -> String {
    match codec_id {
        "A_AC3" => "AC-3 (Dolby Digital)".to_string(),
        "A_EAC3" => "E-AC-3 (Dolby Digital Plus)".to_string(),
        id if id == "A_DTS" || id.starts_with("A_DTS/") => "DTS".to_string(),
        "A_TRUEHD" => "Dolby TrueHD".to_string(),
        "A_ALAC" => "ALAC (Matroska)".to_string(),
        "A_MLP" => "MLP".to_string(),
        "A_TTA1" => "True Audio (TTA)".to_string(),
        "A_WAVPACK4" => "WavPack".to_string(),
        "" => "unknown audio codec".to_string(),
        other => other.to_string(),
    }
}

fn classify_mkv_codec(track: &MkvTrackPreScan) -> MkvCodecKind {
    let id = track.codec_id.as_str();
    match id {
        "A_OPUS" => MkvCodecKind::Opus,
        "A_AAC" => MkvCodecKind::Aac,
        s if s.starts_with("A_AAC/") => MkvCodecKind::Aac,
        "A_VORBIS" => MkvCodecKind::Vorbis,
        "A_FLAC" => MkvCodecKind::Flac,
        "A_MPEG/L3" => MkvCodecKind::Mp3,
        "A_MPEG/L1" | "A_MPEG/L2" => MkvCodecKind::MpegL1L2,
        "A_PCM/INT/LIT" => match track.bit_depth {
            Some(8) => MkvCodecKind::Pcm(MkvPcmFormat::U8),
            Some(16) => MkvCodecKind::Pcm(MkvPcmFormat::S16Le),
            Some(24) => MkvCodecKind::Pcm(MkvPcmFormat::S24Le),
            Some(32) => MkvCodecKind::Pcm(MkvPcmFormat::S32Le),
            _ => MkvCodecKind::Unsupported(format!(
                "A_PCM/INT/LIT ({}-bit)",
                track.bit_depth.unwrap_or(0)
            )),
        },
        "A_PCM/INT/BIG" => match track.bit_depth {
            Some(8) => MkvCodecKind::Pcm(MkvPcmFormat::U8),
            Some(16) => MkvCodecKind::Pcm(MkvPcmFormat::S16Be),
            Some(24) => MkvCodecKind::Pcm(MkvPcmFormat::S24Be),
            Some(32) => MkvCodecKind::Pcm(MkvPcmFormat::S32Be),
            _ => MkvCodecKind::Unsupported(format!(
                "A_PCM/INT/BIG ({}-bit)",
                track.bit_depth.unwrap_or(0)
            )),
        },
        "A_PCM/FLOAT/IEEE" => match track.bit_depth {
            Some(32) => MkvCodecKind::Pcm(MkvPcmFormat::F32Le),
            Some(64) => MkvCodecKind::Pcm(MkvPcmFormat::F64Le),
            _ => MkvCodecKind::Unsupported(format!(
                "A_PCM/FLOAT/IEEE ({}-bit)",
                track.bit_depth.unwrap_or(0)
            )),
        },
        _ => MkvCodecKind::Unsupported(friendly_mkv_codec_name(id)),
    }
}

struct ContainerPcmDecodeStream {
    source_format: AudioFormat,
    format_reader: Box<dyn FormatReader>,
    track_id: u32,
    pcm_format: MkvPcmFormat,
    info: AudioStreamInfo,
    tags: AudioTags,
    pending_samples: Vec<f32>,
    pending_offset: usize,
    decoded_any_frame: bool,
    consecutive_errors: usize,
    eof: bool,
}

struct ContainerPcmConfig {
    track_id: u32,
    pcm_format: MkvPcmFormat,
    sample_rate_hz: u32,
    channels: u8,
    total_frames: Option<u64>,
}

impl ContainerPcmDecodeStream {
    fn open(
        source_format: AudioFormat,
        format_reader: Box<dyn FormatReader>,
        config: ContainerPcmConfig,
        tags: AudioTags,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        let ContainerPcmConfig {
            track_id,
            pcm_format,
            sample_rate_hz,
            channels,
            total_frames,
        } = config;
        if sample_rate_hz == 0 || sample_rate_hz > ctx.limits.max_sample_rate_hz {
            return Err(ToolkitError::MalformedAudio {
                format: source_format,
                reason: format!(
                    "Invalid or unsupported PCM sample rate ({sample_rate_hz} Hz; max {} Hz).",
                    ctx.limits.max_sample_rate_hz
                ),
            });
        }
        if channels == 0 || channels > ctx.limits.max_channels {
            return Err(ToolkitError::MalformedAudio {
                format: source_format,
                reason: format!(
                    "Invalid or unsupported PCM channel count ({channels}; max {}).",
                    ctx.limits.max_channels
                ),
            });
        }

        Ok(Box::new(Self {
            source_format,
            format_reader,
            track_id,
            pcm_format,
            info: AudioStreamInfo {
                source_format,
                sample_rate_hz,
                channels,
                total_frames,
                bits_per_sample: pcm_format.bits_per_sample(),
            },
            tags,
            pending_samples: Vec::new(),
            pending_offset: 0,
            decoded_any_frame: false,
            consecutive_errors: 0,
            eof: false,
        }))
    }

    fn drain_pending(&mut self, max_frames: usize) -> Option<PcmChunk> {
        let channels = self.info.channels as usize;
        if channels == 0 {
            return None;
        }
        let avail_samples = self.pending_samples.len().saturating_sub(self.pending_offset);
        let avail_frames = avail_samples / channels;
        if avail_frames == 0 {
            return None;
        }
        let take_frames = avail_frames.min(max_frames.max(1));
        let start = self.pending_offset;
        let end = start + take_frames * channels;
        let slice = self.pending_samples[start..end].to_vec();
        self.pending_offset = end;
        if self.pending_offset >= self.pending_samples.len() {
            self.pending_samples.clear();
            self.pending_offset = 0;
        }
        PcmChunk::new_interleaved(slice, channels)
    }
}

impl AudioDecodeStream for ContainerPcmDecodeStream {
    fn stream_info(&self) -> &AudioStreamInfo {
        &self.info
    }

    fn tags(&self) -> &AudioTags {
        &self.tags
    }

    fn next_chunk(&mut self, ctx: &AudioConversionContext<'_>) -> ToolkitResult<Option<PcmChunk>> {
        if let Some(chunk) = self.drain_pending(ctx.limits.max_chunk_frames) {
            return Ok(Some(chunk));
        }
        let channels = self.info.channels as usize;
        let bps = self.pcm_format.bytes_per_sample();
        let frame_bytes = channels.saturating_mul(bps);
        if frame_bytes == 0 {
            return Ok(None);
        }

        while !self.eof {
            ctx.cancel.check()?;
            let packet = match self.format_reader.next_packet() {
                Ok(pkt) => pkt,
                Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                    self.eof = true;
                    break;
                }
                Err(SymphoniaError::ResetRequired) => continue,
                Err(SymphoniaError::DecodeError(msg)) => {
                    self.consecutive_errors += 1;
                    if !self.decoded_any_frame
                        || self.consecutive_errors > MAX_CONSECUTIVE_DECODE_ERRORS
                    {
                        return Err(ToolkitError::MalformedAudio {
                            format: self.source_format,
                            reason: msg.to_string(),
                        });
                    }
                    continue;
                }
                Err(err) => {
                    return Err(ToolkitError::MalformedAudio {
                        format: self.source_format,
                        reason: err.to_string(),
                    });
                }
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            let buf = packet.buf();
            let aligned_len = (buf.len() / frame_bytes) * frame_bytes;
            if aligned_len == 0 {
                continue;
            }
            self.decoded_any_frame = true;
            self.consecutive_errors = 0;
            self.pending_samples.reserve(aligned_len / bps);
            for sample_bytes in buf[..aligned_len].chunks_exact(bps) {
                self.pending_samples
                    .push(self.pcm_format.decode_sample(sample_bytes));
            }
            if let Some(chunk) = self.drain_pending(ctx.limits.max_chunk_frames) {
                return Ok(Some(chunk));
            }
        }
        Ok(None)
    }
}

fn ns_to_samples(ns: u64, sample_rate_hz: u32) -> u64 {
    if ns == 0 || sample_rate_hz == 0 {
        return 0;
    }
    let val = ((ns as u128).saturating_mul(sample_rate_hz as u128).saturating_add(500_000_000))
        / 1_000_000_000;
    val.min(u64::MAX as u128) as u64
}

fn estimate_mkv_frames_hint(scan: &MkvPreScan, sample_rate_hz: u32) -> Option<u64> {
    if sample_rate_hz == 0 {
        return None;
    }
    let dur = scan.duration_ticks?;
    if !dur.is_finite() || dur <= 0.0 {
        return None;
    }
    let ns = dur * (scan.timestamp_scale_ns as f64);
    let frames = (ns * (sample_rate_hz as f64)) / 1_000_000_000.0;
    if !frames.is_finite() || frames <= 0.0 || frames > u64::MAX as f64 {
        return None;
    }
    Some(frames.round() as u64)
}

fn open_mkv_audio_stream(
    format: AudioFormat,
    mut input: Box<dyn AudioMediaSource>,
    ctx: &AudioConversionContext<'_>,
) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
    ctx.cancel.check()?;
    let pre_scan = inspect_mkv_header(input.as_mut());
    input.seek(SeekFrom::Start(0))?;

    let (format_reader, tags) = match probe_symphonia_format(format, input, AudioTags::default(), ctx)
    {
        Ok(res) => res,
        Err(ToolkitError::UnsupportedAudioCodec { codec, .. })
            if codec.contains("not a matroska") || codec.contains("missing segment") =>
        {
            return Err(ToolkitError::MalformedAudio {
                format,
                reason: codec,
            });
        }
        Err(err) => return Err(err),
    };

    let audio_tracks: Vec<&MkvTrackPreScan> = pre_scan
        .tracks
        .iter()
        .filter(|t| t.is_audio())
        .collect();

    if audio_tracks.is_empty() {
        return Err(ToolkitError::NoAudioTrack { format });
    }

    let is_supported = |t: &&MkvTrackPreScan| !matches!(classify_mkv_codec(t), MkvCodecKind::Unsupported(_));

    let selected = audio_tracks
        .iter()
        .copied()
        .find(|t| t.flag_enabled && t.flag_default && is_supported(t))
        .or_else(|| {
            audio_tracks
                .iter()
                .copied()
                .find(|t| t.flag_enabled && is_supported(t))
        })
        .or_else(|| audio_tracks.iter().copied().find(is_supported));

    let Some(track_meta) = selected else {
        let name = match classify_mkv_codec(audio_tracks[0]) {
            MkvCodecKind::Unsupported(codec) => codec,
            _ => friendly_mkv_codec_name(&audio_tracks[0].codec_id),
        };
        return Err(ToolkitError::UnsupportedAudioCodec {
            format,
            codec: name,
        });
    };

    let track_id = u32::try_from(track_meta.track_number).map_err(|_| {
        ToolkitError::MalformedAudio {
            format,
            reason: format!("MKV track number {} out of range.", track_meta.track_number),
        }
    })?;
    let mut codec_params = format_reader
        .tracks()
        .iter()
        .find(|t| t.id == track_id)
        .map(|t| t.codec_params.clone())
        .ok_or(ToolkitError::MalformedAudio {
            format,
            reason: format!("Selected audio track #{track_id} missing from demuxer."),
        })?;

    let codec_kind = classify_mkv_codec(track_meta);
    let sample_rate_hz = track_meta
        .effective_sample_rate_hz()
        .or(codec_params.sample_rate)
        .unwrap_or(0);
    let channels = track_meta
        .channels
        .or_else(|| codec_params.channels.and_then(|c| u8::try_from(c.count()).ok()));

    match codec_kind {
        MkvCodecKind::Opus => {
            if codec_params
                .extra_data
                .as_deref()
                .is_none_or(|b| b.is_empty())
            {
                if let Some(cp) = track_meta.codec_private.as_deref() {
                    codec_params.with_extra_data(cp.to_vec().into_boxed_slice());
                }
            }
            let delay_samples = ns_to_samples(track_meta.codec_delay_ns, OPUS_SAMPLE_RATE_HZ);
            let total_frames_hint = estimate_mkv_frames_hint(&pre_scan, OPUS_SAMPLE_RATE_HZ);
            open_container_opus_stream(
                format,
                format_reader,
                track_id,
                codec_params,
                tags,
                ContainerOpusConfig {
                    is_isobmff_dops: false,
                    codec_delay_samples: (delay_samples > 0).then_some(delay_samples),
                    total_frames_hint,
                    // Never truncate audio using container Info.Duration ticks.
                    enforce_frame_limit: false,
                    fallback_channels: channels.unwrap_or(2),
                },
                ctx,
            )
        }
        MkvCodecKind::Aac => {
            if codec_params
                .extra_data
                .as_deref()
                .is_none_or(|b| b.is_empty())
            {
                if let Some(cp) = track_meta.codec_private.as_deref() {
                    codec_params.with_extra_data(cp.to_vec().into_boxed_slice());
                }
            }
            let delay_samples = ns_to_samples(track_meta.codec_delay_ns, sample_rate_hz)
                .min(MAX_AAC_PRIMING_DELAY_SAMPLES);
            let total_frames_hint = estimate_mkv_frames_hint(&pre_scan, sample_rate_hz);
            open_aac_packet_stream(
                format,
                format_reader,
                track_id,
                codec_params,
                tags,
                ContainerAacConfig {
                    total_frames_hint,
                    enforce_frame_limit: false,
                    priming_delay_samples: delay_samples,
                    fallback_sample_rate_hz: (sample_rate_hz > 0).then_some(sample_rate_hz),
                    fallback_channels: channels,
                },
                ctx,
            )
        }
        MkvCodecKind::Vorbis | MkvCodecKind::Flac => {
            // Clear MKV Info.Duration ticks so open_symphonia_track_stream uses accurate rate/frames.
            codec_params.n_frames = estimate_mkv_frames_hint(&pre_scan, sample_rate_hz);
            codec_params.time_base = None;
            open_symphonia_track_stream(format, format_reader, track_id, codec_params, tags, ctx)
        }
        MkvCodecKind::Mp3 | MkvCodecKind::MpegL1L2 => {
            codec_params.n_frames = estimate_mkv_frames_hint(&pre_scan, sample_rate_hz);
            codec_params.time_base = None;
            open_mpeg_packet_stream(format, format_reader, track_id, codec_params, tags, ctx)
        }
        MkvCodecKind::Pcm(pcm_format) => {
            let total_frames = estimate_mkv_frames_hint(&pre_scan, sample_rate_hz);
            ContainerPcmDecodeStream::open(
                format,
                format_reader,
                ContainerPcmConfig {
                    track_id,
                    pcm_format,
                    sample_rate_hz,
                    channels: channels.unwrap_or(0),
                    total_frames,
                },
                tags,
                ctx,
            )
        }
        MkvCodecKind::Unsupported(codec) => {
            Err(ToolkitError::UnsupportedAudioCodec { format, codec })
        }
    }
}

impl AudioDecoder for MkvAudioExtractor {
    fn format(&self) -> AudioFormat {
        AudioFormat::Mkv
    }

    fn open(
        &self,
        input: Box<dyn AudioMediaSource>,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        open_mkv_audio_stream(AudioFormat::Mkv, input, ctx)
    }
}

impl AudioDecoder for WebmAudioExtractor {
    fn format(&self) -> AudioFormat {
        AudioFormat::Webm
    }

    fn open(
        &self,
        input: Box<dyn AudioMediaSource>,
        ctx: &AudioConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn AudioDecodeStream>> {
        open_mkv_audio_stream(AudioFormat::Webm, input, ctx)
    }
}
