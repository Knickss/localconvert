//! Streaming Matroska (`MKV`) and WebM (`WEBM`) demuxer and indexed muxer.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use crate::engines::audio::{stream_copy_with_cancel, StagingFileGuard, STREAM_COPY_CHUNK_BYTES};
use crate::engines::video::{
    next_video_stage_seq, AudioTrackConfig, DemuxedPacket, TrackKind, VideoContainerInfo,
    VideoConversionContext, VideoDemuxStream, VideoDemuxer, VideoMediaSource, VideoMuxStream,
    VideoMuxer, VideoTrackConfig,
};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{AudioCodecSummary, VideoCodecId, VideoFormat};

const MAX_EBML_HEADER_ELEMENTS: usize = 256;
const MAX_SEEKHEAD_JUMPS: usize = 16;
const MAX_CODEC_PRIVATE_BYTES: usize = 2 * 1024 * 1024;
const MAX_BLOCK_BYTES: usize = 64 * 1024 * 1024;
const MAX_LACED_FRAMES: usize = 256;
const DEFAULT_TIMESTAMP_SCALE_NS: u64 = 1_000_000; // 1 ms ticks
const MAX_CLUSTER_SPAN_MS: i64 = 5_000;
const MIN_CLUSTER_REL_MS: i64 = -30_000;
const MAX_CLUSTER_BYTES: usize = 4 * 1024 * 1024;
const OPUS_SAMPLE_RATE_HZ: u32 = 48_000;
const OPUS_SEEK_PRE_ROLL_NS: u64 = 80_000_000; // 80 ms

// EBML / Matroska Element IDs
const ID_EBML: u64 = 0x1A45_DFA3;
const ID_EBML_VERSION: u64 = 0x4286;
const ID_EBML_READ_VERSION: u64 = 0x42F7;
const ID_EBML_MAX_ID_LENGTH: u64 = 0x42F2;
const ID_EBML_MAX_SIZE_LENGTH: u64 = 0x42F3;
const ID_DOC_TYPE: u64 = 0x4282;
const ID_DOC_TYPE_VERSION: u64 = 0x4287;
const ID_DOC_TYPE_READ_VERSION: u64 = 0x4285;

const ID_SEGMENT: u64 = 0x1853_8067;
const ID_SEEK_HEAD: u64 = 0x114D_9B74;
const ID_SEEK: u64 = 0x4DBB;
const ID_SEEK_ID: u64 = 0x53AB;
const ID_SEEK_POSITION: u64 = 0x53AC;
const ID_INFO: u64 = 0x1549_A966;
const ID_TIMESTAMP_SCALE: u64 = 0x2A_D7B1;
const ID_DURATION: u64 = 0x4489;
const ID_MUXING_APP: u64 = 0x4D80;
const ID_WRITING_APP: u64 = 0x5741;

const ID_TRACKS: u64 = 0x1654_AE6B;
const ID_TRACK_ENTRY: u64 = 0xAE;
const ID_TRACK_NUMBER: u64 = 0xD7;
const ID_TRACK_UID: u64 = 0x73C5;
const ID_TRACK_TYPE: u64 = 0x83;
const ID_FLAG_ENABLED: u64 = 0xB9;
const ID_FLAG_DEFAULT: u64 = 0x88;
const ID_FLAG_LACING: u64 = 0x9C;
const ID_DEFAULT_DURATION: u64 = 0x23E383;
const ID_CODEC_ID: u64 = 0x86;
const ID_CODEC_PRIVATE: u64 = 0x63A2;
const ID_CODEC_DELAY: u64 = 0x56AA;
const ID_SEEK_PRE_ROLL: u64 = 0x56BB;
const ID_VIDEO: u64 = 0xE0;
const ID_PIXEL_WIDTH: u64 = 0xB0;
const ID_PIXEL_HEIGHT: u64 = 0xBA;
const ID_AUDIO: u64 = 0xE1;
const ID_SAMPLING_FREQUENCY: u64 = 0xB5;
const ID_OUTPUT_SAMPLING_FREQUENCY: u64 = 0x78B5;
const ID_CHANNELS: u64 = 0x9F;
const ID_BIT_DEPTH: u64 = 0x6264;

const ID_CONTENT_ENCODINGS: u64 = 0x6D80;
const ID_CONTENT_ENCODING: u64 = 0x6240;
const ID_CONTENT_ENCODING_TYPE: u64 = 0x5033;
const ID_CONTENT_COMPRESSION: u64 = 0x5034;
const ID_CONTENT_COMP_ALGO: u64 = 0x4254;
const ID_CONTENT_COMP_SETTINGS: u64 = 0x4255;
const ID_CONTENT_ENCRYPTION: u64 = 0x5035;

const ID_CLUSTER: u64 = 0x1F43_B675;
const ID_CLUSTER_TIMESTAMP: u64 = 0xE7;
const ID_SIMPLE_BLOCK: u64 = 0xA3;
const ID_BLOCK_GROUP: u64 = 0xA0;
const ID_BLOCK: u64 = 0xA1;
const ID_BLOCK_DURATION: u64 = 0x9B;
const ID_REFERENCE_BLOCK: u64 = 0xFB;

const ID_CUES: u64 = 0x1C53_BB6B;
const ID_CUE_POINT: u64 = 0xBB;
const ID_CUE_TIME: u64 = 0xB3;
const ID_CUE_TRACK_POSITIONS: u64 = 0xB7;
const ID_CUE_TRACK: u64 = 0xF7;
const ID_CUE_CLUSTER_POSITION: u64 = 0xF1;

const ID_CHAPTERS: u64 = 0x1043_A770;
const ID_TAGS: u64 = 0x1254_C367;
const ID_ATTACHMENTS: u64 = 0x1941_A469;

pub struct MkvDemuxer;
pub struct WebmDemuxer;
pub struct MkvMuxer;
pub struct WebmMuxer;

impl VideoDemuxer for MkvDemuxer {
    fn format(&self) -> VideoFormat {
        VideoFormat::Mkv
    }

    fn open(
        &self,
        input: Box<dyn VideoMediaSource>,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoDemuxStream>> {
        open_ebml_demuxer(VideoFormat::Mkv, input, ctx)
    }
}

impl VideoDemuxer for WebmDemuxer {
    fn format(&self) -> VideoFormat {
        VideoFormat::Webm
    }

    fn open(
        &self,
        input: Box<dyn VideoMediaSource>,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoDemuxStream>> {
        open_ebml_demuxer(VideoFormat::Webm, input, ctx)
    }
}

impl VideoMuxer for MkvMuxer {
    fn format(&self) -> VideoFormat {
        VideoFormat::Mkv
    }

    fn open<'w>(
        &self,
        video_track: &VideoTrackConfig,
        audio_track: Option<&AudioTrackConfig>,
        output: &'w mut dyn Write,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoMuxStream + 'w>> {
        open_ebml_muxer(VideoFormat::Mkv, video_track, audio_track, output, ctx)
    }
}

impl VideoMuxer for WebmMuxer {
    fn format(&self) -> VideoFormat {
        VideoFormat::Webm
    }

    fn open<'w>(
        &self,
        video_track: &VideoTrackConfig,
        audio_track: Option<&AudioTrackConfig>,
        output: &'w mut dyn Write,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoMuxStream + 'w>> {
        open_ebml_muxer(VideoFormat::Webm, video_track, audio_track, output, ctx)
    }
}

// ---------------------------------------------------------------------------
// EBML VINT Reading Helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct ElemHeader {
    id: u64,
    header_start: u64,
    data_start: u64,
    data_end: Option<u64>,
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

fn read_vint_size<R: Read + Seek + ?Sized>(
    reader: &mut R,
    limit_end: u64,
) -> Option<(Option<u64>, u64)> {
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

fn read_elem_header<R: Read + Seek + ?Sized>(reader: &mut R, limit_end: u64) -> Option<ElemHeader> {
    let header_start = reader.stream_position().ok()?;
    if header_start >= limit_end {
        return None;
    }
    let (id, id_len) = read_vint_id(reader, limit_end)?;
    let (size_opt, size_len) = read_vint_size(reader, limit_end)?;
    let data_start = header_start.checked_add(id_len)?.checked_add(size_len)?;
    if data_start > limit_end {
        return None;
    }
    let data_end = match size_opt {
        Some(s) => {
            let end = data_start.checked_add(s)?;
            if end > limit_end {
                return None;
            }
            Some(end)
        }
        None => None,
    };
    Some(ElemHeader {
        id,
        header_start,
        data_start,
        data_end,
    })
}

fn read_slice_vint(bytes: &[u8]) -> Option<(u64, usize)> {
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
    for &b in &bytes[1..len] {
        value = (value << 8) | (b as u64);
    }
    Some((value, len))
}

fn read_uint_be<R: Read + ?Sized>(reader: &mut R, len: u64) -> Option<u64> {
    if len == 0 || len > 8 {
        return None;
    }
    let mut buf = [0u8; 8];
    reader.read_exact(&mut buf[..len as usize]).ok()?;
    let mut value = 0u64;
    for &b in &buf[..len as usize] {
        value = (value << 8) | (b as u64);
    }
    Some(value)
}

fn read_float_be<R: Read + ?Sized>(reader: &mut R, len: u64) -> Option<f64> {
    match len {
        4 => {
            let mut buf = [0u8; 4];
            reader.read_exact(&mut buf).ok()?;
            Some(f32::from_be_bytes(buf) as f64)
        }
        8 => {
            let mut buf = [0u8; 8];
            reader.read_exact(&mut buf).ok()?;
            Some(f64::from_be_bytes(buf))
        }
        _ => None,
    }
}

fn read_ascii_string<R: Read + ?Sized>(reader: &mut R, len: u64) -> Option<String> {
    if len > 4_096 {
        return None;
    }
    let mut buf = vec![0u8; len as usize];
    reader.read_exact(&mut buf).ok()?;
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    std::str::from_utf8(&buf[..end])
        .ok()
        .map(|s| s.trim().to_string())
}

fn is_top_level_segment_element(id: u64) -> bool {
    matches!(
        id,
        ID_SEEK_HEAD | ID_INFO | ID_TRACKS | ID_CLUSTER | ID_CUES | ID_CHAPTERS | ID_TAGS | ID_ATTACHMENTS
    )
}

// ---------------------------------------------------------------------------
// Demuxer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct TrackMeta {
    track_number: u64,
    track_type: u64,
    enabled: bool,
    default_flag: bool,
    default_duration_ns: Option<u64>,
    codec_id: String,
    codec_private: Vec<u8>,
    pixel_width: u32,
    pixel_height: u32,
    sampling_freq: f64,
    output_sampling_freq: Option<f64>,
    channels: u8,
    bit_depth: Option<u8>,
    is_encrypted: bool,
    unsupported_compression: Option<u64>,
    header_strip_prefix: Vec<u8>,
}

impl Default for TrackMeta {
    fn default() -> Self {
        Self {
            track_number: 0,
            track_type: 0,
            enabled: true,
            default_flag: true,
            default_duration_ns: None,
            codec_id: String::new(),
            codec_private: Vec::new(),
            pixel_width: 0,
            pixel_height: 0,
            sampling_freq: 8_000.0,
            output_sampling_freq: None,
            channels: 1,
            bit_depth: None,
            is_encrypted: false,
            unsupported_compression: None,
            header_strip_prefix: Vec::new(),
        }
    }
}

fn parse_seek_head<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    end: u64,
    info_rel: &mut Option<u64>,
    tracks_rel: &mut Option<u64>,
    remaining: &mut usize,
    cancel: &crate::engines::CancellationToken,
) -> ToolkitResult<()> {
    if reader.seek(SeekFrom::Start(start)).is_err() {
        return Ok(());
    }
    while *remaining > 0 {
        cancel.check()?;
        let Some(hdr) = read_elem_header(reader, end) else {
            break;
        };
        *remaining -= 1;
        let Some(elem_end) = hdr.data_end else {
            break;
        };
        if hdr.id == ID_SEEK {
            let mut seek_id: Option<u64> = None;
            let mut seek_pos: Option<u64> = None;
            while *remaining > 0 {
                cancel.check()?;
                let Some(ch) = read_elem_header(reader, elem_end) else {
                    break;
                };
                *remaining -= 1;
                let Some(ce) = ch.data_end else {
                    break;
                };
                let len = ce.saturating_sub(ch.data_start);
                match ch.id {
                    ID_SEEK_ID => seek_id = read_uint_be(reader, len),
                    ID_SEEK_POSITION => seek_pos = read_uint_be(reader, len),
                    _ => {}
                }
                if reader.seek(SeekFrom::Start(ce)).is_err() {
                    break;
                }
            }
            match (seek_id, seek_pos) {
                (Some(ID_INFO), Some(pos)) if info_rel.is_none() => *info_rel = Some(pos),
                (Some(ID_TRACKS), Some(pos)) if tracks_rel.is_none() => *tracks_rel = Some(pos),
                _ => {}
            }
        }
        if reader.seek(SeekFrom::Start(elem_end)).is_err() {
            break;
        }
    }
    Ok(())
}

fn parse_info<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    end: u64,
    remaining: &mut usize,
    cancel: &crate::engines::CancellationToken,
) -> ToolkitResult<(u64, Option<f64>)> {
    let mut scale = DEFAULT_TIMESTAMP_SCALE_NS;
    let mut duration_ticks = None;
    if reader.seek(SeekFrom::Start(start)).is_err() {
        return Ok((scale, duration_ticks));
    }
    while *remaining > 0 {
        cancel.check()?;
        let Some(hdr) = read_elem_header(reader, end) else {
            break;
        };
        *remaining -= 1;
        let Some(elem_end) = hdr.data_end else {
            break;
        };
        let len = elem_end.saturating_sub(hdr.data_start);
        match hdr.id {
            ID_TIMESTAMP_SCALE => {
                if let Some(s) = read_uint_be(reader, len).filter(|&v| v > 0) {
                    scale = s;
                }
            }
            ID_DURATION => {
                if let Some(d) = read_float_be(reader, len).filter(|d| d.is_finite() && *d > 0.0) {
                    duration_ticks = Some(d);
                }
            }
            _ => {}
        }
        if reader.seek(SeekFrom::Start(elem_end)).is_err() {
            break;
        }
    }
    Ok((scale, duration_ticks))
}

fn parse_content_encodings<R: Read + Seek + ?Sized>(
    format: VideoFormat,
    reader: &mut R,
    start: u64,
    end: u64,
    track: &mut TrackMeta,
    remaining: &mut usize,
    cancel: &crate::engines::CancellationToken,
) -> ToolkitResult<()> {
    if reader.seek(SeekFrom::Start(start)).is_err() {
        return Ok(());
    }
    let mut seen = 0usize;
    while seen < 32 && *remaining > 0 {
        cancel.check()?;
        let Some(hdr) = read_elem_header(reader, end) else {
            break;
        };
        seen += 1;
        *remaining -= 1;
        let Some(elem_end) = hdr.data_end else {
            break;
        };
        if hdr.id == ID_CONTENT_ENCODING {
            let mut enc_type = 0u64;
            let mut saw_encryption = false;
            let mut comp_algo: Option<u64> = None;
            let mut comp_settings = Vec::new();
            while *remaining > 0 {
                cancel.check()?;
                let Some(ch) = read_elem_header(reader, elem_end) else {
                    break;
                };
                *remaining -= 1;
                let Some(ce) = ch.data_end else {
                    break;
                };
                let len = ce.saturating_sub(ch.data_start);
                match ch.id {
                    ID_CONTENT_ENCODING_TYPE => {
                        if let Some(v) = read_uint_be(reader, len) {
                            enc_type = v;
                        }
                    }
                    ID_CONTENT_ENCRYPTION => {
                        saw_encryption = true;
                    }
                    ID_CONTENT_COMPRESSION => {
                        let mut algo = 0u64; // Matroska default is zlib (0)
                        while *remaining > 0 {
                            cancel.check()?;
                            let Some(cc) = read_elem_header(reader, ce) else {
                                break;
                            };
                            *remaining -= 1;
                            let Some(cce) = cc.data_end else {
                                break;
                            };
                            let clen = cce.saturating_sub(cc.data_start);
                            match cc.id {
                                ID_CONTENT_COMP_ALGO => {
                                    if let Some(v) = read_uint_be(reader, clen) {
                                        algo = v;
                                    }
                                }
                                ID_CONTENT_COMP_SETTINGS => {
                                    if clen > 1_024 {
                                        return Err(ToolkitError::MalformedVideo {
                                            format,
                                            reason: "Matroska ContentCompSettings exceeds safety limit.".to_string(),
                                        });
                                    }
                                    let mut buf = vec![0u8; clen as usize];
                                    if reader.read_exact(&mut buf).is_ok() {
                                        comp_settings = buf;
                                    }
                                }
                                _ => {}
                            }
                            if reader.seek(SeekFrom::Start(cce)).is_err() {
                                break;
                            }
                        }
                        comp_algo = Some(algo);
                    }
                    _ => {}
                }
                if reader.seek(SeekFrom::Start(ce)).is_err() {
                    break;
                }
            }
            if enc_type == 1 || saw_encryption {
                track.is_encrypted = true;
            } else if let Some(algo) = comp_algo {
                if algo == 3 {
                    track.header_strip_prefix = comp_settings;
                } else {
                    track.unsupported_compression = Some(algo);
                }
            }
        }
        if reader.seek(SeekFrom::Start(elem_end)).is_err() {
            break;
        }
    }
    Ok(())
}

fn parse_tracks<R: Read + Seek + ?Sized>(
    format: VideoFormat,
    reader: &mut R,
    start: u64,
    end: u64,
    remaining: &mut usize,
    cancel: &crate::engines::CancellationToken,
) -> ToolkitResult<Vec<TrackMeta>> {
    let mut tracks = Vec::new();
    if reader.seek(SeekFrom::Start(start)).is_err() {
        return Ok(tracks);
    }
    let mut seen = 0usize;
    while seen < 128 && *remaining > 0 {
        cancel.check()?;
        let Some(hdr) = read_elem_header(reader, end) else {
            break;
        };
        seen += 1;
        *remaining -= 1;
        let Some(elem_end) = hdr.data_end else {
            break;
        };
        if hdr.id == ID_TRACK_ENTRY {
            let mut track = TrackMeta::default();
            while *remaining > 0 {
                cancel.check()?;
                let Some(ch) = read_elem_header(reader, elem_end) else {
                    break;
                };
                *remaining -= 1;
                let Some(ce) = ch.data_end else {
                    break;
                };
                let len = ce.saturating_sub(ch.data_start);
                match ch.id {
                    ID_TRACK_NUMBER => {
                        if let Some(n) = read_uint_be(reader, len) {
                            track.track_number = n;
                        }
                    }
                    ID_TRACK_TYPE => {
                        if let Some(t) = read_uint_be(reader, len) {
                            track.track_type = t;
                        }
                    }
                    ID_FLAG_ENABLED => {
                        if let Some(v) = read_uint_be(reader, len) {
                            track.enabled = v != 0;
                        }
                    }
                    ID_FLAG_DEFAULT => {
                        if let Some(v) = read_uint_be(reader, len) {
                            track.default_flag = v != 0;
                        }
                    }
                    ID_DEFAULT_DURATION => {
                        track.default_duration_ns = read_uint_be(reader, len).filter(|&v| v > 0);
                    }
                    ID_CODEC_ID => {
                        if let Some(id) = read_ascii_string(reader, len) {
                            track.codec_id = id;
                        }
                    }
                    ID_CODEC_PRIVATE => {
                        if len > MAX_CODEC_PRIVATE_BYTES as u64 {
                            return Err(ToolkitError::MalformedVideo {
                                format,
                                reason: "Matroska CodecPrivate exceeds safety limit.".to_string(),
                            });
                        }
                        let mut buf = vec![0u8; len as usize];
                        if reader.read_exact(&mut buf).is_ok() {
                            track.codec_private = buf;
                        }
                    }
                    ID_VIDEO => {
                        while *remaining > 0 {
                            cancel.check()?;
                            let Some(vh) = read_elem_header(reader, ce) else {
                                break;
                            };
                            *remaining -= 1;
                            let Some(ve) = vh.data_end else {
                                break;
                            };
                            let vlen = ve.saturating_sub(vh.data_start);
                            match vh.id {
                                ID_PIXEL_WIDTH => {
                                    if let Some(w) =
                                        read_uint_be(reader, vlen).and_then(|v| u32::try_from(v).ok())
                                    {
                                        track.pixel_width = w;
                                    }
                                }
                                ID_PIXEL_HEIGHT => {
                                    if let Some(h) =
                                        read_uint_be(reader, vlen).and_then(|v| u32::try_from(v).ok())
                                    {
                                        track.pixel_height = h;
                                    }
                                }
                                _ => {}
                            }
                            if reader.seek(SeekFrom::Start(ve)).is_err() {
                                break;
                            }
                        }
                    }
                    ID_AUDIO => {
                        while *remaining > 0 {
                            cancel.check()?;
                            let Some(ah) = read_elem_header(reader, ce) else {
                                break;
                            };
                            *remaining -= 1;
                            let Some(ae) = ah.data_end else {
                                break;
                            };
                            let alen = ae.saturating_sub(ah.data_start);
                            match ah.id {
                                ID_SAMPLING_FREQUENCY => {
                                    if let Some(f) = read_float_be(reader, alen)
                                        .filter(|f| f.is_finite() && *f > 0.0)
                                    {
                                        track.sampling_freq = f;
                                    }
                                }
                                ID_OUTPUT_SAMPLING_FREQUENCY => {
                                    track.output_sampling_freq = read_float_be(reader, alen)
                                        .filter(|f| f.is_finite() && *f > 0.0);
                                }
                                ID_CHANNELS => {
                                    if let Some(c) =
                                        read_uint_be(reader, alen).and_then(|v| u8::try_from(v).ok())
                                    {
                                        track.channels = c.max(1);
                                    }
                                }
                                ID_BIT_DEPTH => {
                                    track.bit_depth = read_uint_be(reader, alen)
                                        .and_then(|v| u8::try_from(v).ok())
                                        .filter(|&b| b > 0);
                                }
                                _ => {}
                            }
                            if reader.seek(SeekFrom::Start(ae)).is_err() {
                                break;
                            }
                        }
                    }
                    ID_CONTENT_ENCODINGS => {
                        parse_content_encodings(
                            format,
                            reader,
                            ch.data_start,
                            ce,
                            &mut track,
                            remaining,
                            cancel,
                        )?;
                    }
                    _ => {}
                }
                if reader.seek(SeekFrom::Start(ce)).is_err() {
                    break;
                }
            }
            if track.track_number > 0 {
                tracks.push(track);
            }
        }
        if reader.seek(SeekFrom::Start(elem_end)).is_err() {
            break;
        }
    }
    Ok(tracks)
}

fn map_ebml_video_codec(format: VideoFormat, codec_id: &str) -> ToolkitResult<VideoCodecId> {
    match codec_id {
        "V_MPEG4/ISO/AVC" => Ok(VideoCodecId::H264),
        "V_MPEGH/ISO/HEVC" => Ok(VideoCodecId::Hevc),
        "V_VP9" => Ok(VideoCodecId::Vp9),
        "V_VP8" => Ok(VideoCodecId::Vp8),
        "V_AV1" => Ok(VideoCodecId::Av1),
        "V_MJPEG" => Ok(VideoCodecId::Mjpeg),
        "V_UNCOMPRESSED" => Ok(VideoCodecId::RawVideo),
        other => Err(ToolkitError::UnsupportedVideoCodec {
            format,
            codec: other.to_string(),
        }),
    }
}

fn map_ebml_audio_track(track: &TrackMeta) -> AudioTrackConfig {
    let raw_sr = track
        .output_sampling_freq
        .unwrap_or(track.sampling_freq)
        .round()
        .max(1.0) as u32;
    let mut codec_config = track.codec_private.clone();
    let mut sample_rate_hz = raw_sr;
    let mut bits_per_sample = track.bit_depth;

    let codec = match track.codec_id.as_str() {
        "A_OPUS" => {
            sample_rate_hz = OPUS_SAMPLE_RATE_HZ;
            AudioCodecSummary::Opus
        }
        s if s.starts_with("A_AAC") => AudioCodecSummary::Aac,
        "A_VORBIS" => AudioCodecSummary::Vorbis,
        "A_FLAC" => AudioCodecSummary::Flac,
        "A_ALAC" => AudioCodecSummary::Alac,
        s if s.starts_with("A_MPEG/L") => AudioCodecSummary::Mp3,
        "A_PCM/INT/LIT" => {
            let bits = bits_per_sample.unwrap_or(16);
            bits_per_sample = Some(bits);
            codec_config = match bits {
                8 => b"u8  ".to_vec(),
                24 => b"s24l".to_vec(),
                32 => b"s32l".to_vec(),
                _ => b"sowt".to_vec(),
            };
            AudioCodecSummary::Pcm
        }
        "A_PCM/INT/BIG" => {
            let bits = bits_per_sample.unwrap_or(16);
            bits_per_sample = Some(bits);
            codec_config = match bits {
                8 => b"u8  ".to_vec(),
                24 => b"s24b".to_vec(),
                32 => b"s32b".to_vec(),
                _ => b"twos".to_vec(),
            };
            AudioCodecSummary::Pcm
        }
        "A_PCM/FLOAT/IEEE" => {
            let bits = bits_per_sample.unwrap_or(32);
            bits_per_sample = Some(bits);
            codec_config = match bits {
                64 => b"fl64".to_vec(),
                _ => b"fl32".to_vec(),
            };
            AudioCodecSummary::Pcm
        }
        other => AudioCodecSummary::Other(other.to_string()),
    };

    AudioTrackConfig {
        codec,
        sample_rate_hz,
        channels: track.channels.max(1),
        bits_per_sample,
        codec_config,
    }
}

fn decode_laced_frame_slices(
    format: VideoFormat,
    payload: &[u8],
    lacing: u8,
) -> ToolkitResult<Vec<&[u8]>> {
    match lacing {
        0 => Ok(vec![payload]),
        1 => {
            // Xiph lacing
            let (&count_minus1, rest) = payload.split_first().ok_or_else(|| {
                ToolkitError::MalformedVideo {
                    format,
                    reason: "Truncated Xiph lacing header.".to_string(),
                }
            })?;
            let num_frames = (count_minus1 as usize) + 1;
            if num_frames > MAX_LACED_FRAMES {
                return Err(ToolkitError::MalformedVideo {
                    format,
                    reason: "Laced frame count exceeds safety limit.".to_string(),
                });
            }
            let mut cursor = 0usize;
            let mut sizes = Vec::with_capacity(num_frames);
            for _ in 0..(num_frames - 1) {
                let mut sz = 0usize;
                loop {
                    let b = *rest.get(cursor).ok_or_else(|| ToolkitError::MalformedVideo {
                        format,
                        reason: "Truncated Xiph lace size.".to_string(),
                    })?;
                    cursor += 1;
                    sz = sz.checked_add(b as usize).ok_or_else(|| {
                        ToolkitError::MalformedVideo {
                            format,
                            reason: "Xiph lace size overflow.".to_string(),
                        }
                    })?;
                    if b < 0xFF {
                        break;
                    }
                }
                sizes.push(sz);
            }
            let data = rest.get(cursor..).unwrap_or(&[]);
            let mut out = Vec::with_capacity(num_frames);
            let mut off = 0usize;
            for sz in sizes {
                let end = off.checked_add(sz).ok_or_else(|| ToolkitError::MalformedVideo {
                    format,
                    reason: "Xiph frame offset overflow.".to_string(),
                })?;
                let slice = data.get(off..end).ok_or_else(|| ToolkitError::MalformedVideo {
                    format,
                    reason: "Xiph laced frame extends past block.".to_string(),
                })?;
                out.push(slice);
                off = end;
            }
            out.push(data.get(off..).unwrap_or(&[]));
            Ok(out)
        }
        2 => {
            // Fixed-size lacing
            let (&count_minus1, data) = payload.split_first().ok_or_else(|| {
                ToolkitError::MalformedVideo {
                    format,
                    reason: "Truncated fixed lacing header.".to_string(),
                }
            })?;
            let num_frames = (count_minus1 as usize) + 1;
            if num_frames > MAX_LACED_FRAMES || data.is_empty() || !data.len().is_multiple_of(num_frames) {
                return Err(ToolkitError::MalformedVideo {
                    format,
                    reason: "Fixed lacing payload size is not divisible by frame count.".to_string(),
                });
            }
            let frame_sz = data.len() / num_frames;
            Ok(data.chunks_exact(frame_sz).collect())
        }
        3 => {
            // EBML differential lacing
            let (&count_minus1, rest) = payload.split_first().ok_or_else(|| {
                ToolkitError::MalformedVideo {
                    format,
                    reason: "Truncated EBML lacing header.".to_string(),
                }
            })?;
            let num_frames = (count_minus1 as usize) + 1;
            if num_frames > MAX_LACED_FRAMES {
                return Err(ToolkitError::MalformedVideo {
                    format,
                    reason: "Laced frame count exceeds safety limit.".to_string(),
                });
            }
            let mut cursor = 0usize;
            let mut sizes = Vec::with_capacity(num_frames);
            if num_frames > 1 {
                let (first_sz, first_len) =
                    read_slice_vint(rest).ok_or_else(|| ToolkitError::MalformedVideo {
                        format,
                        reason: "Invalid initial EBML lace size.".to_string(),
                    })?;
                cursor += first_len;
                let mut prev = i64::try_from(first_sz).map_err(|_| ToolkitError::MalformedVideo {
                    format,
                    reason: "EBML lace size overflow.".to_string(),
                })?;
                let first_usize = usize::try_from(prev)
                    .ok()
                    .filter(|&sz| sz <= rest.len())
                    .ok_or_else(|| ToolkitError::MalformedVideo {
                        format,
                        reason: "EBML initial lace frame size exceeds block.".to_string(),
                    })?;
                sizes.push(first_usize);

                for _ in 1..(num_frames - 1) {
                    let slice = rest.get(cursor..).ok_or_else(|| ToolkitError::MalformedVideo {
                        format,
                        reason: "Truncated EBML lace delta.".to_string(),
                    })?;
                    let (raw, raw_len) =
                        read_slice_vint(slice).ok_or_else(|| ToolkitError::MalformedVideo {
                            format,
                            reason: "Invalid EBML lace delta.".to_string(),
                        })?;
                    cursor += raw_len;
                    let bias = (1i64 << (7 * raw_len - 1)) - 1;
                    let delta = (raw as i64).saturating_sub(bias);
                    prev = prev.checked_add(delta).ok_or_else(|| {
                        ToolkitError::MalformedVideo {
                            format,
                            reason: "EBML lace delta overflow.".to_string(),
                        }
                    })?;
                    let sz = usize::try_from(prev)
                        .ok()
                        .filter(|&s| s <= rest.len())
                        .ok_or_else(|| ToolkitError::MalformedVideo {
                            format,
                            reason: "EBML lace produced an invalid frame size.".to_string(),
                        })?;
                    sizes.push(sz);
                }
            }

            let data = rest.get(cursor..).unwrap_or(&[]);
            let mut out = Vec::with_capacity(num_frames);
            let mut off = 0usize;
            for sz in sizes {
                let end = off.checked_add(sz).ok_or_else(|| ToolkitError::MalformedVideo {
                    format,
                    reason: "EBML laced frame offset overflow.".to_string(),
                })?;
                let slice = data.get(off..end).ok_or_else(|| ToolkitError::MalformedVideo {
                    format,
                    reason: "EBML laced frame extends past block.".to_string(),
                })?;
                out.push(slice);
                off = end;
            }
            out.push(data.get(off..).unwrap_or(&[]));
            Ok(out)
        }
        _ => Err(ToolkitError::MalformedVideo {
            format,
            reason: format!("Unknown Matroska lacing mode: {lacing}"),
        }),
    }
}

struct EbmlDemuxStream {
    format: VideoFormat,
    input: Box<dyn VideoMediaSource>,
    segment_end: u64,
    timestamp_scale_ns: u64,
    info: VideoContainerInfo,
    video_track_num: u64,
    video_default_dur_us: Option<u64>,
    video_strip_prefix: Vec<u8>,
    audio_track_num: Option<u64>,
    audio_default_dur_us: Option<u64>,
    audio_strip_prefix: Vec<u8>,
    in_cluster: bool,
    cluster_end: Option<u64>,
    cluster_timestamp: u64,
    pending: VecDeque<DemuxedPacket>,
}

impl EbmlDemuxStream {
    fn ticks_to_us(&self, ticks: i128) -> i64 {
        ticks
            .saturating_mul(self.timestamp_scale_ns as i128)
            .div_euclid(1_000)
            .clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }

    fn enqueue_block(
        &mut self,
        block_bytes: &[u8],
        is_simple_block: bool,
        block_group_keyframe: bool,
        block_duration_ticks: Option<u64>,
    ) -> ToolkitResult<()> {
        let (track_num, vint_len) =
            read_slice_vint(block_bytes).ok_or_else(|| ToolkitError::MalformedVideo {
                format: self.format,
                reason: "Invalid Matroska block track number VINT.".to_string(),
            })?;
        let hdr_end = vint_len.checked_add(3).ok_or_else(|| ToolkitError::MalformedVideo {
            format: self.format,
            reason: "Matroska block header overflow.".to_string(),
        })?;
        let header_tail = block_bytes.get(vint_len..hdr_end).ok_or_else(|| {
            ToolkitError::MalformedVideo {
                format: self.format,
                reason: "Truncated Matroska block header.".to_string(),
            }
        })?;

        let (kind, default_dur_us, strip_prefix) = if track_num == self.video_track_num {
            (TrackKind::Video, self.video_default_dur_us, &self.video_strip_prefix)
        } else if Some(track_num) == self.audio_track_num {
            (TrackKind::Audio, self.audio_default_dur_us, &self.audio_strip_prefix)
        } else {
            return Ok(());
        };

        let rel_ts = i16::from_be_bytes([header_tail[0], header_tail[1]]) as i128;
        let flags = header_tail[2];
        let lacing = (flags >> 1) & 0x03;
        let is_keyframe = if is_simple_block {
            (flags & 0x80) != 0
        } else {
            block_group_keyframe
        };

        let payload = block_bytes.get(hdr_end..).unwrap_or(&[]);
        let slices = decode_laced_frame_slices(self.format, payload, lacing)?;
        let base_ticks = (self.cluster_timestamp as i128).saturating_add(rel_ts);
        let base_pts_us = self.ticks_to_us(base_ticks);

        let per_frame_dur_us = if let Some(dur_ticks) = block_duration_ticks.filter(|&d| d > 0) {
            let total_us = ((dur_ticks as u128).saturating_mul(self.timestamp_scale_ns as u128)
                / 1_000)
                .min(u64::MAX as u128) as u64;
            Some(total_us / (slices.len().max(1) as u64))
        } else {
            default_dur_us
        };

        for (idx, slice) in slices.into_iter().enumerate() {
            let pts_us = if idx == 0 {
                base_pts_us
            } else if let Some(fd) = per_frame_dur_us {
                base_pts_us.saturating_add((idx as i64).saturating_mul(fd as i64))
            } else {
                base_pts_us
            };

            let data = if strip_prefix.is_empty() {
                slice.to_vec()
            } else {
                let mut combined = Vec::with_capacity(strip_prefix.len().saturating_add(slice.len()));
                combined.extend_from_slice(strip_prefix);
                combined.extend_from_slice(slice);
                combined
            };

            self.pending.push_back(DemuxedPacket {
                track: kind,
                pts_us,
                dts_us: pts_us,
                duration_us: per_frame_dur_us,
                is_keyframe: is_keyframe && idx == 0,
                data,
            });
        }

        Ok(())
    }

    fn read_block_group(
        &mut self,
        group_end: u64,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<()> {
        let mut block_data: Option<Vec<u8>> = None;
        let mut block_duration: Option<u64> = None;
        let mut saw_ref_block = false;

        while let Some(hdr) = read_elem_header(self.input.as_mut(), group_end) {
            ctx.cancel.check()?;
            let Some(elem_end) = hdr.data_end else {
                break;
            };
            let len = elem_end.saturating_sub(hdr.data_start);
            match hdr.id {
                ID_BLOCK => {
                    if len > MAX_BLOCK_BYTES as u64 {
                        return Err(ToolkitError::MalformedVideo {
                            format: self.format,
                            reason: "Matroska BlockGroup payload exceeds safety limit.".to_string(),
                        });
                    }
                    let mut buf = vec![0u8; len as usize];
                    self.input.read_exact(&mut buf)?;
                    block_data = Some(buf);
                }
                ID_BLOCK_DURATION => {
                    block_duration = read_uint_be(self.input.as_mut(), len);
                }
                ID_REFERENCE_BLOCK => {
                    saw_ref_block = true;
                }
                _ => {}
            }
            if self.input.seek(SeekFrom::Start(elem_end)).is_err() {
                break;
            }
        }

        if let Some(bytes) = block_data {
            self.enqueue_block(&bytes, false, !saw_ref_block, block_duration)?;
        }
        Ok(())
    }
}

impl VideoDemuxStream for EbmlDemuxStream {
    fn info(&self) -> &VideoContainerInfo {
        &self.info
    }

    fn next_packet(
        &mut self,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Option<DemuxedPacket>> {
        loop {
            ctx.cancel.check()?;
            if let Some(pkt) = self.pending.pop_front() {
                return Ok(Some(pkt));
            }

            if !self.in_cluster {
                let mut found_cluster = false;
                while let Some(hdr) = read_elem_header(self.input.as_mut(), self.segment_end) {
                    ctx.cancel.check()?;
                    if hdr.id == ID_CLUSTER {
                        self.in_cluster = true;
                        self.cluster_end = hdr.data_end;
                        self.cluster_timestamp = 0;
                        found_cluster = true;
                        break;
                    }
                    let Some(next) = hdr.data_end else {
                        return Ok(None);
                    };
                    if self.input.seek(SeekFrom::Start(next)).is_err() {
                        return Ok(None);
                    }
                }
                if !found_cluster {
                    return Ok(None);
                }
            }

            let limit = self.cluster_end.unwrap_or(self.segment_end);
            let Some(hdr) = read_elem_header(self.input.as_mut(), limit) else {
                if let Some(ce) = self.cluster_end.take() {
                    if self.input.seek(SeekFrom::Start(ce)).is_err() {
                        return Err(ToolkitError::MalformedVideo {
                            format: self.format,
                            reason: "Failed to advance past Matroska Cluster boundary.".to_string(),
                        });
                    }
                }
                self.in_cluster = false;
                continue;
            };

            if self.cluster_end.is_none() && is_top_level_segment_element(hdr.id) {
                let _ = self.input.seek(SeekFrom::Start(hdr.header_start));
                self.in_cluster = false;
                continue;
            }

            let Some(elem_end) = hdr.data_end else {
                if let Some(ce) = self.cluster_end.take() {
                    if self.input.seek(SeekFrom::Start(ce)).is_err() {
                        return Err(ToolkitError::MalformedVideo {
                            format: self.format,
                            reason: "Failed to advance past unknown-size Cluster child.".to_string(),
                        });
                    }
                    self.in_cluster = false;
                    continue;
                }
                return Ok(None);
            };
            let len = elem_end.saturating_sub(hdr.data_start);

            match hdr.id {
                ID_CLUSTER_TIMESTAMP => {
                    if let Some(ts) = read_uint_be(self.input.as_mut(), len) {
                        self.cluster_timestamp = ts;
                    }
                }
                ID_SIMPLE_BLOCK => {
                    if len > MAX_BLOCK_BYTES as u64 {
                        return Err(ToolkitError::MalformedVideo {
                            format: self.format,
                            reason: "Matroska SimpleBlock exceeds safety limit.".to_string(),
                        });
                    }
                    let mut buf = vec![0u8; len as usize];
                    self.input.read_exact(&mut buf)?;
                    self.enqueue_block(&buf, true, false, None)?;
                }
                ID_BLOCK_GROUP => {
                    self.read_block_group(elem_end, ctx)?;
                }
                _ => {}
            }

            if self.input.seek(SeekFrom::Start(elem_end)).is_err() {
                self.in_cluster = false;
            }
        }
    }
}

fn open_ebml_demuxer(
    format: VideoFormat,
    mut input: Box<dyn VideoMediaSource>,
    ctx: &VideoConversionContext<'_>,
) -> ToolkitResult<Box<dyn VideoDemuxStream>> {
    ctx.cancel.check()?;
    let stream_end = input.seek(SeekFrom::End(0))?;
    input.seek(SeekFrom::Start(0))?;

    let ebml_hdr = read_elem_header(input.as_mut(), stream_end).ok_or_else(|| {
        ToolkitError::MalformedVideo {
            format,
            reason: "Missing EBML header.".to_string(),
        }
    })?;
    if ebml_hdr.id != ID_EBML {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: "File does not begin with an EBML header.".to_string(),
        });
    }
    let ebml_end = ebml_hdr.data_end.ok_or_else(|| ToolkitError::MalformedVideo {
        format,
        reason: "EBML header cannot have unknown size.".to_string(),
    })?;
    input.seek(SeekFrom::Start(ebml_end))?;

    let seg_hdr = read_elem_header(input.as_mut(), stream_end).ok_or_else(|| {
        ToolkitError::MalformedVideo {
            format,
            reason: "Missing Matroska/WebM Segment element.".to_string(),
        }
    })?;
    if seg_hdr.id != ID_SEGMENT {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: "Expected Matroska/WebM Segment element after EBML header.".to_string(),
        });
    }
    let segment_data_start = seg_hdr.data_start;
    let segment_end = seg_hdr.data_end.unwrap_or(stream_end);

    let mut timestamp_scale_ns = DEFAULT_TIMESTAMP_SCALE_NS;
    let mut duration_ticks: Option<f64> = None;
    let mut tracks: Vec<TrackMeta> = Vec::new();
    let mut saw_info = false;
    let mut saw_tracks = false;
    let mut seek_info_rel: Option<u64> = None;
    let mut seek_tracks_rel: Option<u64> = None;
    let mut first_cluster_pos: Option<u64> = None;
    let mut seek_jumps = 0usize;

    input.seek(SeekFrom::Start(segment_data_start))?;
    let mut elem_budget = MAX_EBML_HEADER_ELEMENTS;
    while elem_budget > 0 {
        ctx.cancel.check()?;
        let Some(hdr) = read_elem_header(input.as_mut(), segment_end) else {
            break;
        };
        elem_budget -= 1;
        if hdr.id == ID_CLUSTER {
            first_cluster_pos = Some(hdr.header_start);
            break;
        }
        let Some(elem_end) = hdr.data_end else {
            break;
        };
        match hdr.id {
            ID_SEEK_HEAD => {
                parse_seek_head(
                    input.as_mut(),
                    hdr.data_start,
                    elem_end,
                    &mut seek_info_rel,
                    &mut seek_tracks_rel,
                    &mut elem_budget,
                    ctx.cancel,
                )?;
            }
            ID_INFO => {
                let (s, d) = parse_info(
                    input.as_mut(),
                    hdr.data_start,
                    elem_end,
                    &mut elem_budget,
                    ctx.cancel,
                )?;
                timestamp_scale_ns = s;
                duration_ticks = d;
                saw_info = true;
            }
            ID_TRACKS => {
                tracks = parse_tracks(
                    format,
                    input.as_mut(),
                    hdr.data_start,
                    elem_end,
                    &mut elem_budget,
                    ctx.cancel,
                )?;
                saw_tracks = true;
            }
            _ => {}
        }
        if input.seek(SeekFrom::Start(elem_end)).is_err() {
            break;
        }
    }

    if !saw_info {
        if let Some(rel) = seek_info_rel {
            if seek_jumps < MAX_SEEKHEAD_JUMPS {
                seek_jumps += 1;
                if let Some(abs) = segment_data_start.checked_add(rel).filter(|&p| p < segment_end) {
                    if input.seek(SeekFrom::Start(abs)).is_ok() {
                        if let Some(hdr) = read_elem_header(input.as_mut(), segment_end) {
                            if hdr.id == ID_INFO {
                                if let Some(elem_end) = hdr.data_end {
                                    let (s, d) = parse_info(
                                        input.as_mut(),
                                        hdr.data_start,
                                        elem_end,
                                        &mut elem_budget,
                                        ctx.cancel,
                                    )?;
                                    timestamp_scale_ns = s;
                                    duration_ticks = d;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if !saw_tracks {
        if let Some(rel) = seek_tracks_rel {
            if seek_jumps < MAX_SEEKHEAD_JUMPS {
                if let Some(abs) = segment_data_start.checked_add(rel).filter(|&p| p < segment_end) {
                    if input.seek(SeekFrom::Start(abs)).is_ok() {
                        if let Some(hdr) = read_elem_header(input.as_mut(), segment_end) {
                            if hdr.id == ID_TRACKS {
                                if let Some(elem_end) = hdr.data_end {
                                    tracks = parse_tracks(
                                        format,
                                        input.as_mut(),
                                        hdr.data_start,
                                        elem_end,
                                        &mut elem_budget,
                                        ctx.cancel,
                                    )?;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let video_track = tracks
        .iter()
        .find(|t| t.track_type == 1 && t.enabled && t.default_flag)
        .or_else(|| tracks.iter().find(|t| t.track_type == 1 && t.enabled))
        .or_else(|| tracks.iter().find(|t| t.track_type == 1))
        .cloned()
        .ok_or(ToolkitError::NoVideoTrack { format })?;

    if video_track.is_encrypted {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: "Encrypted Matroska/WebM video tracks are not supported.".to_string(),
        });
    }
    if let Some(algo) = video_track.unsupported_compression {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: format!("Unsupported Matroska video content compression algorithm ({algo})."),
        });
    }

    let video_codec = map_ebml_video_codec(format, &video_track.codec_id)?;
    let video_fps = video_track
        .default_duration_ns
        .map(|ns| 1_000_000_000.0 / (ns as f64))
        .filter(|f| f.is_finite() && *f > 0.0 && *f <= 240.0);
    let video_cfg = VideoTrackConfig {
        codec: video_codec,
        coded_width: video_track.pixel_width,
        coded_height: video_track.pixel_height,
        rotation_degrees: 0,
        fps: video_fps,
        timescale: 1_000_000,
        codec_config: video_track.codec_private.clone(),
    };

    let audio_track = tracks
        .iter()
        .find(|t| t.track_type == 2 && t.enabled && t.default_flag)
        .or_else(|| tracks.iter().find(|t| t.track_type == 2 && t.enabled))
        .or_else(|| tracks.iter().find(|t| t.track_type == 2))
        .cloned();

    let (audio_cfg, audio_track_num, audio_default_dur_us, audio_strip_prefix) =
        if let Some(at) = audio_track {
            if at.is_encrypted {
                return Err(ToolkitError::MalformedVideo {
                    format,
                    reason: "Encrypted Matroska/WebM audio tracks are not supported.".to_string(),
                });
            }
            if let Some(algo) = at.unsupported_compression {
                return Err(ToolkitError::MalformedVideo {
                    format,
                    reason: format!(
                        "Unsupported Matroska audio content compression algorithm ({algo})."
                    ),
                });
            }
            let cfg = map_ebml_audio_track(&at);
            let dur_us = at.default_duration_ns.map(|ns| ns / 1_000);
            (Some(cfg), Some(at.track_number), dur_us, at.header_strip_prefix)
        } else {
            (None, None, None, Vec::new())
        };

    let duration_ms = duration_ticks.and_then(|d| {
        let ms = (d * (timestamp_scale_ns as f64)) / 1_000_000.0;
        (ms.is_finite() && ms > 0.0 && ms <= u64::MAX as f64).then_some(ms.round() as u64)
    });

    // Seek directly to the first Cluster (or back to segment start if no Cluster was encountered yet).
    let cluster_seek = first_cluster_pos.unwrap_or(segment_data_start);
    input.seek(SeekFrom::Start(cluster_seek))?;

    Ok(Box::new(EbmlDemuxStream {
        format,
        input,
        segment_end,
        timestamp_scale_ns,
        info: VideoContainerInfo {
            format,
            duration_ms,
            video_track: Some(video_cfg),
            audio_track: audio_cfg,
        },
        video_track_num: video_track.track_number,
        video_default_dur_us: video_track.default_duration_ns.map(|ns| ns / 1_000),
        video_strip_prefix: video_track.header_strip_prefix,
        audio_track_num,
        audio_default_dur_us,
        audio_strip_prefix,
        in_cluster: false,
        cluster_end: None,
        cluster_timestamp: 0,
        pending: VecDeque::new(),
    }))
}

// ---------------------------------------------------------------------------
// EBML Muxer (Indexed with SeekHead + Cues)
// ---------------------------------------------------------------------------

fn encode_ebml_id(id: u64) -> Vec<u8> {
    if id <= 0xFF {
        vec![id as u8]
    } else if id <= 0xFFFF {
        (id as u16).to_be_bytes().to_vec()
    } else if id <= 0xFF_FFFF {
        let b = (id as u32).to_be_bytes();
        vec![b[1], b[2], b[3]]
    } else {
        (id as u32).to_be_bytes().to_vec()
    }
}

fn encode_ebml_size(size: u64) -> Vec<u8> {
    if size < 0x7F {
        vec![0x80 | (size as u8)]
    } else if size < 0x3FFF {
        vec![0x40 | ((size >> 8) as u8), (size & 0xFF) as u8]
    } else if size < 0x1F_FFFF {
        vec![
            0x20 | ((size >> 16) as u8),
            ((size >> 8) & 0xFF) as u8,
            (size & 0xFF) as u8,
        ]
    } else if size < 0x0FFF_FFFF {
        vec![
            0x10 | ((size >> 24) as u8),
            ((size >> 16) & 0xFF) as u8,
            ((size >> 8) & 0xFF) as u8,
            (size & 0xFF) as u8,
        ]
    } else {
        encode_ebml_size_8(size)
    }
}

fn encode_ebml_size_8(size: u64) -> Vec<u8> {
    let bytes = size.to_be_bytes();
    vec![
        0x01, bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]
}

fn ebml_elem(id: u64, payload: &[u8]) -> Vec<u8> {
    let id_b = encode_ebml_id(id);
    let sz_b = encode_ebml_size(payload.len() as u64);
    let mut out = Vec::with_capacity(id_b.len() + sz_b.len() + payload.len());
    out.extend_from_slice(&id_b);
    out.extend_from_slice(&sz_b);
    out.extend_from_slice(payload);
    out
}

fn ebml_uint_min(val: u64) -> Vec<u8> {
    if val == 0 {
        return vec![0];
    }
    let bytes = val.to_be_bytes();
    let first = bytes.iter().position(|&b| b != 0).unwrap_or(7);
    bytes[first..].to_vec()
}

fn ebml_uint(id: u64, val: u64) -> Vec<u8> {
    ebml_elem(id, &ebml_uint_min(val))
}

fn ebml_uint_fixed8(id: u64, val: u64) -> Vec<u8> {
    ebml_elem(id, &val.to_be_bytes())
}

fn ebml_float64(id: u64, val: f64) -> Vec<u8> {
    ebml_elem(id, &val.to_be_bytes())
}

fn ebml_str(id: u64, text: &str) -> Vec<u8> {
    ebml_elem(id, text.as_bytes())
}

fn build_ebml_header(doc_type: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&ebml_uint(ID_EBML_VERSION, 1));
    body.extend_from_slice(&ebml_uint(ID_EBML_READ_VERSION, 1));
    body.extend_from_slice(&ebml_uint(ID_EBML_MAX_ID_LENGTH, 4));
    body.extend_from_slice(&ebml_uint(ID_EBML_MAX_SIZE_LENGTH, 8));
    body.extend_from_slice(&ebml_str(ID_DOC_TYPE, doc_type));
    body.extend_from_slice(&ebml_uint(ID_DOC_TYPE_VERSION, 4));
    body.extend_from_slice(&ebml_uint(ID_DOC_TYPE_READ_VERSION, 2));
    ebml_elem(ID_EBML, &body)
}

fn build_seek_head(info_pos: u64, tracks_pos: u64, cues_pos: u64) -> Vec<u8> {
    let make_entry = |target_id: u64, pos: u64| -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&ebml_elem(ID_SEEK_ID, &encode_ebml_id(target_id)));
        p.extend_from_slice(&ebml_uint_fixed8(ID_SEEK_POSITION, pos));
        ebml_elem(ID_SEEK, &p)
    };
    let mut body = Vec::new();
    body.extend_from_slice(&make_entry(ID_INFO, info_pos));
    body.extend_from_slice(&make_entry(ID_TRACKS, tracks_pos));
    body.extend_from_slice(&make_entry(ID_CUES, cues_pos));
    ebml_elem(ID_SEEK_HEAD, &body)
}

fn build_info(duration_ms: f64) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&ebml_uint(ID_TIMESTAMP_SCALE, DEFAULT_TIMESTAMP_SCALE_NS));
    body.extend_from_slice(&ebml_float64(ID_DURATION, duration_ms.max(0.0)));
    // Zero-PII application identifiers only (no timestamps, hostnames, or user strings).
    body.extend_from_slice(&ebml_str(ID_MUXING_APP, "LocalConvert"));
    body.extend_from_slice(&ebml_str(ID_WRITING_APP, "LocalConvert"));
    ebml_elem(ID_INFO, &body)
}

fn vp9_codec_private_for_mkv(config: &[u8]) -> Option<Vec<u8>> {
    if config.is_empty() {
        return None;
    }
    // Check if already formatted as Matroska VP9 TLV feature records (IDs 1..=4, length byte 1).
    if config.len().is_multiple_of(3)
        && config
            .as_chunks::<3>()
            .0
            .iter()
            .all(|&[id, len, _]| (1..=4).contains(&id) && len == 1)
    {
        return Some(config.to_vec());
    }
    // Convert ISOBMFF vpcC v1 FullBox payload (12+ bytes) to Matroska VP9 TLV.
    if config.len() >= 12 && config[0] == 1 {
        let profile = config[4];
        let level = config[5];
        let bit_depth = (config[6] >> 4) & 0x0F;
        let chroma_subsampling = (config[6] >> 1) & 0x07;
        return Some(vec![
            1, 1, profile, 2, 1, level, 3, 1, bit_depth, 4, 1, chroma_subsampling,
        ]);
    }
    None
}

fn extract_opus_pre_skip_from_head(head: &[u8]) -> u16 {
    if head.len() >= 12 && &head[0..8] == b"OpusHead" {
        u16::from_le_bytes([head[10], head[11]])
    } else {
        312
    }
}

fn build_tracks(
    video_track: &VideoTrackConfig,
    audio_track: Option<&AudioTrackConfig>,
) -> Vec<u8> {
    let mut body = Vec::new();

    // Video track #1
    let mut v_entry = Vec::new();
    v_entry.extend_from_slice(&ebml_uint(ID_TRACK_NUMBER, 1));
    v_entry.extend_from_slice(&ebml_uint(ID_TRACK_UID, 1));
    v_entry.extend_from_slice(&ebml_uint(ID_TRACK_TYPE, 1));
    v_entry.extend_from_slice(&ebml_uint(ID_FLAG_LACING, 0));
    let v_codec_id = match video_track.codec {
        VideoCodecId::H264 => "V_MPEG4/ISO/AVC",
        VideoCodecId::Vp9 => "V_VP9",
        VideoCodecId::Vp8 => "V_VP8",
        _ => "V_VP9",
    };
    v_entry.extend_from_slice(&ebml_str(ID_CODEC_ID, v_codec_id));
    if let Some(fps) = video_track.fps.filter(|f| f.is_finite() && *f > 0.0) {
        let dur_ns = (1_000_000_000.0 / fps).round().max(1.0) as u64;
        v_entry.extend_from_slice(&ebml_uint(ID_DEFAULT_DURATION, dur_ns));
    }
    match video_track.codec {
        VideoCodecId::H264 if !video_track.codec_config.is_empty() => {
            v_entry.extend_from_slice(&ebml_elem(ID_CODEC_PRIVATE, &video_track.codec_config));
        }
        VideoCodecId::Vp9 => {
            if let Some(tlv) = vp9_codec_private_for_mkv(&video_track.codec_config) {
                v_entry.extend_from_slice(&ebml_elem(ID_CODEC_PRIVATE, &tlv));
            }
        }
        _ => {}
    }
    let mut v_info = Vec::new();
    v_info.extend_from_slice(&ebml_uint(ID_PIXEL_WIDTH, video_track.coded_width as u64));
    v_info.extend_from_slice(&ebml_uint(ID_PIXEL_HEIGHT, video_track.coded_height as u64));
    v_entry.extend_from_slice(&ebml_elem(ID_VIDEO, &v_info));
    body.extend_from_slice(&ebml_elem(ID_TRACK_ENTRY, &v_entry));

    // Optional audio track #2
    if let Some(acfg) = audio_track {
        let mut a_entry = Vec::new();
        a_entry.extend_from_slice(&ebml_uint(ID_TRACK_NUMBER, 2));
        a_entry.extend_from_slice(&ebml_uint(ID_TRACK_UID, 2));
        a_entry.extend_from_slice(&ebml_uint(ID_TRACK_TYPE, 2));
        let a_codec_id = match acfg.codec {
            AudioCodecSummary::Opus => "A_OPUS",
            AudioCodecSummary::Aac => "A_AAC",
            AudioCodecSummary::Vorbis => "A_VORBIS",
            _ => "A_OPUS",
        };
        a_entry.extend_from_slice(&ebml_str(ID_CODEC_ID, a_codec_id));
        if !acfg.codec_config.is_empty() {
            a_entry.extend_from_slice(&ebml_elem(ID_CODEC_PRIVATE, &acfg.codec_config));
        }
        if acfg.codec == AudioCodecSummary::Opus {
            let pre_skip = extract_opus_pre_skip_from_head(&acfg.codec_config) as u64;
            let codec_delay_ns = pre_skip.saturating_mul(1_000_000_000) / (OPUS_SAMPLE_RATE_HZ as u64);
            a_entry.extend_from_slice(&ebml_uint(ID_CODEC_DELAY, codec_delay_ns));
            a_entry.extend_from_slice(&ebml_uint(ID_SEEK_PRE_ROLL, OPUS_SEEK_PRE_ROLL_NS));
        }
        let mut a_info = Vec::new();
        a_info.extend_from_slice(&ebml_float64(
            ID_SAMPLING_FREQUENCY,
            acfg.sample_rate_hz as f64,
        ));
        a_info.extend_from_slice(&ebml_uint(ID_CHANNELS, acfg.channels.max(1) as u64));
        a_entry.extend_from_slice(&ebml_elem(ID_AUDIO, &a_info));
        body.extend_from_slice(&ebml_elem(ID_TRACK_ENTRY, &a_entry));
    }

    ebml_elem(ID_TRACKS, &body)
}

#[derive(Debug, Clone, Copy)]
struct CueEntry {
    time_ms: u64,
    cluster_rel_offset: u64,
}

fn build_cues(entries: &[CueEntry], clusters_offset: u64) -> Vec<u8> {
    let mut body = Vec::new();
    for entry in entries {
        let mut pos_body = Vec::new();
        pos_body.extend_from_slice(&ebml_uint(ID_CUE_TRACK, 1));
        pos_body.extend_from_slice(&ebml_uint(
            ID_CUE_CLUSTER_POSITION,
            clusters_offset.saturating_add(entry.cluster_rel_offset),
        ));
        let mut point = Vec::new();
        point.extend_from_slice(&ebml_uint(ID_CUE_TIME, entry.time_ms));
        point.extend_from_slice(&ebml_elem(ID_CUE_TRACK_POSITIONS, &pos_body));
        body.extend_from_slice(&ebml_elem(ID_CUE_POINT, &point));
    }
    ebml_elem(ID_CUES, &body)
}

struct EbmlMuxStream<'w> {
    format: VideoFormat,
    video_track: VideoTrackConfig,
    audio_track: Option<AudioTrackConfig>,
    // Field drop order matters on Windows: close writer handle before StagingFileGuard removes the file.
    clusters_writer: Option<BufWriter<File>>,
    staged_path: PathBuf,
    _guard: StagingFileGuard,
    output: &'w mut dyn Write,
    base_pts_us: Option<i64>,
    current_cluster_ts_ms: u64,
    current_cluster_blocks: Vec<u8>,
    current_cluster_has_keyframe: bool,
    staged_clusters_bytes: u64,
    cues: Vec<CueEntry>,
    max_end_ms: u64,
    video_packet_count: u64,
}

impl EbmlMuxStream<'_> {
    fn flush_current_cluster(&mut self) -> ToolkitResult<()> {
        if self.current_cluster_blocks.is_empty() {
            return Ok(());
        }
        let mut cluster_body = Vec::with_capacity(12 + self.current_cluster_blocks.len());
        cluster_body.extend_from_slice(&ebml_uint(ID_CLUSTER_TIMESTAMP, self.current_cluster_ts_ms));
        cluster_body.extend_from_slice(&self.current_cluster_blocks);
        let cluster_elem = ebml_elem(ID_CLUSTER, &cluster_body);

        let cluster_rel_offset = self.staged_clusters_bytes;
        let writer = self.clusters_writer.as_mut().ok_or_else(|| {
            ToolkitError::MalformedVideo {
                format: self.format,
                reason: "EBML staging writer is already closed.".to_string(),
            }
        })?;
        writer.write_all(&cluster_elem)?;
        self.staged_clusters_bytes = self
            .staged_clusters_bytes
            .saturating_add(cluster_elem.len() as u64);

        if self.current_cluster_has_keyframe {
            self.cues.push(CueEntry {
                time_ms: self.current_cluster_ts_ms,
                cluster_rel_offset,
            });
        }

        self.current_cluster_blocks.clear();
        self.current_cluster_has_keyframe = false;
        Ok(())
    }
}

impl VideoMuxStream for EbmlMuxStream<'_> {
    fn write_packet(
        &mut self,
        packet: &DemuxedPacket,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if packet.track == TrackKind::Audio && self.audio_track.is_none() {
            return Ok(());
        }
        let base = *self.base_pts_us.get_or_insert(packet.pts_us);
        let shifted_us = packet.pts_us.saturating_sub(base).max(0);
        let pts_ms = (shifted_us / 1_000) as u64;
        let dur_ms = packet.duration_us.map(|d| d.div_ceil(1_000)).unwrap_or(0);
        self.max_end_ms = self.max_end_ms.max(pts_ms.saturating_add(dur_ms));

        let rel_ms = (pts_ms as i128) - (self.current_cluster_ts_ms as i128);
        let start_new_cluster = self.current_cluster_blocks.is_empty()
            || (packet.track == TrackKind::Video && packet.is_keyframe)
            || rel_ms > MAX_CLUSTER_SPAN_MS as i128
            || rel_ms < MIN_CLUSTER_REL_MS as i128
            || self.current_cluster_blocks.len() >= MAX_CLUSTER_BYTES;

        if start_new_cluster {
            self.flush_current_cluster()?;
            self.current_cluster_ts_ms = pts_ms;
        }

        let block_rel_ms = ((pts_ms as i128) - (self.current_cluster_ts_ms as i128))
            .clamp(i16::MIN as i128, i16::MAX as i128) as i16;
        let track_vint: u8 = if packet.track == TrackKind::Video {
            self.video_packet_count = self.video_packet_count.saturating_add(1);
            if packet.is_keyframe {
                self.current_cluster_has_keyframe = true;
            }
            0x81 // track 1
        } else {
            0x82 // track 2
        };
        let flags: u8 = if packet.is_keyframe { 0x80 } else { 0x00 };

        let mut sb_payload = Vec::with_capacity(4 + packet.data.len());
        sb_payload.push(track_vint);
        sb_payload.extend_from_slice(&block_rel_ms.to_be_bytes());
        sb_payload.push(flags);
        sb_payload.extend_from_slice(&packet.data);

        let sb_elem = ebml_elem(ID_SIMPLE_BLOCK, &sb_payload);
        self.current_cluster_blocks.extend_from_slice(&sb_elem);
        Ok(())
    }

    fn finish(mut self: Box<Self>, ctx: &VideoConversionContext<'_>) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        self.flush_current_cluster()?;
        if let Some(mut writer) = self.clusters_writer.take() {
            writer.flush()?;
        }

        if self.video_packet_count == 0 {
            return Err(ToolkitError::MalformedVideo {
                format: self.format,
                reason: "Cannot finalize container with zero video packets.".to_string(),
            });
        }

        let doc_type = if self.format == VideoFormat::Webm {
            "webm"
        } else {
            "matroska"
        };
        let ebml_header = build_ebml_header(doc_type);
        let info = build_info(self.max_end_ms as f64);
        let tracks = build_tracks(&self.video_track, self.audio_track.as_ref());

        // Fixed 8-byte SeekPosition values guarantee a constant SeekHead byte length.
        let seek_head_len = build_seek_head(0, 0, 0).len() as u64;
        let info_offset = seek_head_len;
        let tracks_offset = info_offset.saturating_add(info.len() as u64);
        let clusters_offset = tracks_offset.saturating_add(tracks.len() as u64);
        let cues_offset = clusters_offset.saturating_add(self.staged_clusters_bytes);

        let seek_head = build_seek_head(info_offset, tracks_offset, cues_offset);
        let cues = build_cues(&self.cues, clusters_offset);

        const MAX_EBML_SEGMENT_SIZE: u64 = (1u64 << 56) - 2;
        let segment_payload_len = (seek_head.len() as u64)
            .checked_add(info.len() as u64)
            .and_then(|v| v.checked_add(tracks.len() as u64))
            .and_then(|v| v.checked_add(self.staged_clusters_bytes))
            .and_then(|v| v.checked_add(cues.len() as u64))
            .filter(|&len| len <= MAX_EBML_SEGMENT_SIZE)
            .ok_or(ToolkitError::VideoOutputTooLarge {
                format: self.format,
                max_bytes: MAX_EBML_SEGMENT_SIZE,
            })?;

        self.output.write_all(&ebml_header)?;
        self.output.write_all(&encode_ebml_id(ID_SEGMENT))?;
        self.output.write_all(&encode_ebml_size_8(segment_payload_len))?;
        self.output.write_all(&seek_head)?;
        self.output.write_all(&info)?;
        self.output.write_all(&tracks)?;

        let mut staged_file = File::open(&self.staged_path)?;
        stream_copy_with_cancel(&mut staged_file, self.output, ctx.cancel)?;

        self.output.write_all(&cues)?;
        self.output.flush()?;
        Ok(())
    }
}

fn open_ebml_muxer<'w>(
    format: VideoFormat,
    video_track: &VideoTrackConfig,
    audio_track: Option<&AudioTrackConfig>,
    output: &'w mut dyn Write,
    ctx: &VideoConversionContext<'_>,
) -> ToolkitResult<Box<dyn VideoMuxStream + 'w>> {
    ctx.cancel.check()?;
    let valid_video = match format {
        VideoFormat::Webm => matches!(video_track.codec, VideoCodecId::Vp9 | VideoCodecId::Vp8),
        VideoFormat::Mkv => matches!(
            video_track.codec,
            VideoCodecId::H264 | VideoCodecId::Vp9 | VideoCodecId::Vp8
        ),
        _ => false,
    };
    if !valid_video {
        return Err(ToolkitError::UnsupportedVideoCodec {
            format,
            codec: video_track.codec.label().to_string(),
        });
    }
    if video_track.coded_width == 0 || video_track.coded_height == 0 {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: "Video track dimensions must be non-zero.".to_string(),
        });
    }
    if let Some(acfg) = audio_track {
        let valid_audio = match format {
            VideoFormat::Webm => {
                matches!(acfg.codec, AudioCodecSummary::Opus | AudioCodecSummary::Vorbis)
            }
            VideoFormat::Mkv => matches!(
                acfg.codec,
                AudioCodecSummary::Opus | AudioCodecSummary::Aac | AudioCodecSummary::Vorbis
            ),
            _ => false,
        };
        if !valid_audio {
            return Err(ToolkitError::UnsupportedAudioCodec {
                format: if format == VideoFormat::Webm {
                    crate::formats::AudioFormat::Webm
                } else {
                    crate::formats::AudioFormat::Mkv
                },
                codec: acfg.codec.label().to_string(),
            });
        }
    }

    let staged_path = ctx
        .staging_dir
        .file_path(&format!("ebml-clusters-{}.bin", next_video_stage_seq()));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged_path)?;
    let guard = StagingFileGuard {
        path: staged_path.clone(),
    };

    Ok(Box::new(EbmlMuxStream {
        format,
        video_track: video_track.clone(),
        audio_track: audio_track.cloned(),
        clusters_writer: Some(BufWriter::with_capacity(STREAM_COPY_CHUNK_BYTES, file)),
        staged_path,
        _guard: guard,
        output,
        base_pts_us: None,
        current_cluster_ts_ms: 0,
        current_cluster_blocks: Vec::new(),
        current_cluster_has_keyframe: false,
        staged_clusters_bytes: 0,
        cues: Vec::new(),
        max_end_ms: 0,
        video_packet_count: 0,
    }))
}
