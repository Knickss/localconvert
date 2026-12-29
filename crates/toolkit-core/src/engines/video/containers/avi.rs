//! Streaming `AVI` (`RIFF....AVI ` + OpenDML `AVIX`) demuxer and indexed `MJPG` + `PCM` muxer.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use crate::engines::audio::{stream_copy_with_cancel, StagingFileGuard, STREAM_COPY_CHUNK_BYTES};
use crate::engines::video::containers::isobmff::parse_aac_asc_rate_channels;
use crate::engines::video::nal_bitstream::{
    h264_avcc_sample_is_keyframe, is_annexb_stream, is_hevc_irap_type, iter_length_prefixed_nalus,
    split_annexb_nalus, AvccConfig, HvccConfig, H264_NAL_IDR,
};
use crate::engines::video::{
    next_video_stage_seq, AudioTrackConfig, DemuxedPacket, TrackKind, VideoContainerInfo,
    VideoConversionContext, VideoDemuxStream, VideoDemuxer, VideoMediaSource, VideoMuxStream,
    VideoMuxer, VideoTrackConfig,
};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{AudioCodecSummary, VideoCodecId, VideoFormat};

const MAX_RIFF_CHUNKS: usize = 8_192;
const MAX_AVIX_CHUNKS: usize = 4_096;
const MAX_STREAMS: usize = 32;
const MAX_INDEX_ENTRIES: usize = 2_000_000;
const MAX_PACKET_BYTES: usize = 64 * 1024 * 1024;
const MAX_CODEC_CONFIG_BYTES: usize = 256 * 1024;
const MAX_INDEX_CHUNK_BYTES: usize = 16 * 1024 * 1024;

const AVIF_HASINDEX: u32 = 0x0000_0010;
const AVIF_ISINTERLEAVED: u32 = 0x0000_0100;
const AVIIF_KEYFRAME: u32 = 0x0000_0010;
const AVI_SUPERINDEX_OF_INDEXES: u8 = 0x00;
const AVI_INDEX_OF_CHUNKS: u8 = 0x01;
const OPENDML_NON_KEYFRAME_FLAG: u32 = 0x8000_0000;

const KSDATAFORMAT_SUBTYPE_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

const AVIH_PAYLOAD_BYTES: usize = 56;
const STRH_PAYLOAD_BYTES: usize = 56;
const BITMAPINFOHEADER_BYTES: usize = 40;
const WAVEFORMATEX_BYTES: usize = 18;

pub struct AviDemuxer;
pub struct AviMuxer;

impl VideoDemuxer for AviDemuxer {
    fn format(&self) -> VideoFormat {
        VideoFormat::Avi
    }

    fn open(
        &self,
        input: Box<dyn VideoMediaSource>,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoDemuxStream>> {
        open_avi_demuxer(input, ctx)
    }
}

impl VideoMuxer for AviMuxer {
    fn format(&self) -> VideoFormat {
        VideoFormat::Avi
    }

    fn open<'w>(
        &self,
        video_track: &VideoTrackConfig,
        audio_track: Option<&AudioTrackConfig>,
        output: &'w mut dyn Write,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoMuxStream + 'w>> {
        open_avi_muxer(video_track, audio_track, output, ctx)
    }
}

// ---------------------------------------------------------------------------
// Shared RIFF helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct RiffChunkHeader {
    id: [u8; 4],
    size: u32,
    payload_start: u64,
    payload_end: u64,
    next_pos: u64,
}

fn read_riff_chunk_header<R: Read + Seek + ?Sized>(
    reader: &mut R,
    limit_end: u64,
) -> Option<RiffChunkHeader> {
    let pos = reader.stream_position().ok()?;
    if pos >= limit_end || limit_end.saturating_sub(pos) < 8 {
        return None;
    }
    let mut hdr = [0u8; 8];
    reader.read_exact(&mut hdr).ok()?;
    let id = [hdr[0], hdr[1], hdr[2], hdr[3]];
    let size = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    let payload_start = pos.checked_add(8)?;
    let payload_end = payload_start.checked_add(size as u64)?;
    if payload_end > limit_end {
        return None;
    }
    let padded = (size as u64).saturating_add((size & 1) as u64);
    let next_pos = payload_start.checked_add(padded)?.min(limit_end);
    Some(RiffChunkHeader {
        id,
        size,
        payload_start,
        payload_end,
        next_pos,
    })
}

fn read_bounded_bytes<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    end: u64,
    max_len: usize,
) -> Option<Vec<u8>> {
    let len = end.checked_sub(start)?;
    if len > max_len as u64 {
        return None;
    }
    reader.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = vec![0u8; len as usize];
    reader.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn hex_nibble(b: u8) -> Option<usize> {
    match b {
        b'0'..=b'9' => Some((b - b'0') as usize),
        b'a'..=b'f' => Some((b - b'a' + 10) as usize),
        b'A'..=b'F' => Some((b - b'A' + 10) as usize),
        _ => None,
    }
}

fn parse_stream_chunk_id(id: &[u8; 4]) -> Option<(usize, [u8; 2])> {
    let hi = hex_nibble(id[0])?;
    let lo = hex_nibble(id[1])?;
    let stream_idx = (hi << 4) | lo;
    let kind = [id[2].to_ascii_lowercase(), id[3].to_ascii_lowercase()];
    Some((stream_idx, kind))
}

fn format_fourcc(fourcc: &[u8; 4]) -> String {
    if fourcc.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        let s = std::str::from_utf8(fourcc).unwrap_or("????").trim();
        if !s.is_empty() {
            return s.to_string();
        }
    }
    format!(
        "0x{:02X}{:02X}{:02X}{:02X}",
        fourcc[0], fourcc[1], fourcc[2], fourcc[3]
    )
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
        _ => None,
    }
}

fn strip_adts_if_matching(data: &[u8]) -> Option<&[u8]> {
    if data.len() < 7 || data[0] != 0xFF || (data[1] & 0xF6) != 0xF0 {
        return None;
    }
    let protection_absent = (data[1] & 0x01) != 0;
    let hdr_len = if protection_absent { 7 } else { 9 };
    let frame_len =
        (((data[3] & 0x03) as usize) << 11) | ((data[4] as usize) << 3) | ((data[5] >> 5) as usize);
    if frame_len == data.len() && frame_len > hdr_len {
        data.get(hdr_len..)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// AVI Demuxer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct AviStreamHeader {
    stream_idx: usize,
    kind: TrackKind,
    fcc_handler: [u8; 4],
    scale: u32,
    rate: u32,
    start: u32,
    length: u32,
    sample_size: u32,
    video_config: Option<VideoTrackConfig>,
    unsupported_video_codec: Option<String>,
    audio_config: Option<AudioTrackConfig>,
    audio_format_tag: u16,
    audio_block_align: u16,
    audio_avg_bytes_per_sec: u32,
    indx_keyframes: Vec<bool>,
}

#[derive(Debug, Default)]
struct AvihInfo {
    us_per_frame: u32,
    total_frames: u32,
    width: u32,
    height: u32,
}

fn parse_avih(bytes: &[u8]) -> Option<AvihInfo> {
    if bytes.len() < 40 {
        return None;
    }
    Some(AvihInfo {
        us_per_frame: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        total_frames: u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]),
        width: u32::from_le_bytes([bytes[32], bytes[33], bytes[34], bytes[35]]),
        height: u32::from_le_bytes([bytes[36], bytes[37], bytes[38], bytes[39]]),
    })
}

fn parse_opendml_std_index_bytes(bytes: &[u8], out: &mut Vec<bool>) {
    if bytes.len() < 24 || out.len() >= MAX_INDEX_ENTRIES {
        return;
    }
    let longs_per_entry = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
    let index_type = bytes[3];
    if index_type != AVI_INDEX_OF_CHUNKS || longs_per_entry < 2 {
        return;
    }
    let entry_bytes = longs_per_entry.saturating_mul(4);
    let declared = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    let avail = bytes.len().saturating_sub(24) / entry_bytes;
    let count = declared
        .min(avail)
        .min(MAX_INDEX_ENTRIES.saturating_sub(out.len()));

    let mut pos = 24usize;
    for _ in 0..count {
        let Some(size_bytes) = bytes.get(pos + 4..pos + 8) else {
            break;
        };
        let dw_size = u32::from_le_bytes([size_bytes[0], size_bytes[1], size_bytes[2], size_bytes[3]]);
        out.push((dw_size & OPENDML_NON_KEYFRAME_FLAG) == 0);
        pos = pos.saturating_add(entry_bytes);
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_opendml_indx<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    end: u64,
    stream_end: u64,
    out: &mut Vec<bool>,
    remaining_index_bytes: &mut usize,
    visited_offsets: &mut HashSet<u64>,
    cancel: &crate::engines::CancellationToken,
) -> ToolkitResult<()> {
    cancel.check()?;
    let chunk_len = end.saturating_sub(start).min(MAX_INDEX_CHUNK_BYTES as u64) as usize;
    if chunk_len == 0 || chunk_len > *remaining_index_bytes {
        return Ok(());
    }
    let Some(indx_bytes) = read_bounded_bytes(reader, start, end, MAX_INDEX_CHUNK_BYTES) else {
        return Ok(());
    };
    *remaining_index_bytes = remaining_index_bytes.saturating_sub(indx_bytes.len());
    if indx_bytes.len() < 24 || out.len() >= MAX_INDEX_ENTRIES {
        return Ok(());
    }
    let longs_per_entry = u16::from_le_bytes([indx_bytes[0], indx_bytes[1]]) as usize;
    let index_type = indx_bytes[3];

    if index_type == AVI_INDEX_OF_CHUNKS {
        parse_opendml_std_index_bytes(&indx_bytes, out);
        return Ok(());
    }

    if index_type != AVI_SUPERINDEX_OF_INDEXES || longs_per_entry < 4 {
        return Ok(());
    }
    let entry_bytes = longs_per_entry.saturating_mul(4);
    let declared = u32::from_le_bytes([indx_bytes[4], indx_bytes[5], indx_bytes[6], indx_bytes[7]]) as usize;
    let avail = indx_bytes.len().saturating_sub(24) / entry_bytes;
    let count = declared.min(avail).min(MAX_RIFF_CHUNKS);

    let saved_pos = reader.stream_position().ok();
    let mut pos = 24usize;
    for _ in 0..count {
        cancel.check()?;
        if out.len() >= MAX_INDEX_ENTRIES || *remaining_index_bytes == 0 {
            break;
        }
        let Some(entry) = indx_bytes.get(pos..pos + 16) else {
            break;
        };
        let qw_offset = u64::from_le_bytes([
            entry[0], entry[1], entry[2], entry[3], entry[4], entry[5], entry[6], entry[7],
        ]);
        let dw_size = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as u64;
        pos = pos.saturating_add(entry_bytes);

        if qw_offset >= stream_end || dw_size < 32 || !visited_offsets.insert(qw_offset) {
            continue;
        }
        if reader.seek(SeekFrom::Start(qw_offset)).is_err() {
            continue;
        }
        if let Some(ix_hdr) = read_riff_chunk_header(reader, stream_end) {
            let ix_len = ix_hdr
                .payload_end
                .saturating_sub(ix_hdr.payload_start)
                .min(MAX_INDEX_CHUNK_BYTES as u64) as usize;
            if ix_len == 0 || ix_len > *remaining_index_bytes {
                continue;
            }
            if let Some(ix_bytes) = read_bounded_bytes(
                reader,
                ix_hdr.payload_start,
                ix_hdr.payload_end,
                (*remaining_index_bytes).min(MAX_INDEX_CHUNK_BYTES),
            ) {
                *remaining_index_bytes = remaining_index_bytes.saturating_sub(ix_bytes.len());
                parse_opendml_std_index_bytes(&ix_bytes, out);
            }
        }
    }

    if let Some(p) = saved_pos {
        let _ = reader.seek(SeekFrom::Start(p));
    }
    Ok(())
}

fn parse_video_strf(
    strf: &[u8],
    stream: &mut AviStreamHeader,
    avih: &AvihInfo,
) {
    if strf.len() < BITMAPINFOHEADER_BYTES {
        return;
    }
    let width = i32::from_le_bytes([strf[4], strf[5], strf[6], strf[7]]).unsigned_abs();
    let height = i32::from_le_bytes([strf[8], strf[9], strf[10], strf[11]]).unsigned_abs();
    let compression = [strf[16], strf[17], strf[18], strf[19]];

    let coded_width = if width > 0 { width } else { avih.width };
    let coded_height = if height > 0 { height } else { avih.height };

    let codec = match map_avi_video_fourcc(&compression) {
        Some(c) => c,
        None => {
            // Fall back to strh.fccHandler only when biCompression is blank/non-printable.
            let comp_blank = compression == *b"    ";
            if comp_blank {
                if let Some(c) = map_avi_video_fourcc(&stream.fcc_handler) {
                    c
                } else {
                    stream.unsupported_video_codec = Some(format_fourcc(&stream.fcc_handler));
                    return;
                }
            } else {
                stream.unsupported_video_codec = Some(format_fourcc(&compression));
                return;
            }
        }
    };

    let mut codec_config = Vec::new();
    match codec {
        VideoCodecId::RawVideo => {
            codec_config = strf[..BITMAPINFOHEADER_BYTES].to_vec();
        }
        VideoCodecId::H264 if strf.len() > BITMAPINFOHEADER_BYTES => {
            let extra = &strf[BITMAPINFOHEADER_BYTES..];
            if extra.len() <= MAX_CODEC_CONFIG_BYTES && AvccConfig::parse(extra).is_some() {
                codec_config = extra.to_vec();
            }
        }
        VideoCodecId::Hevc if strf.len() > BITMAPINFOHEADER_BYTES => {
            let extra = &strf[BITMAPINFOHEADER_BYTES..];
            if extra.len() <= MAX_CODEC_CONFIG_BYTES && HvccConfig::parse(extra).is_some() {
                codec_config = extra.to_vec();
            }
        }
        _ => {}
    }

    let fps = if stream.scale > 0 && stream.rate > 0 {
        let f = (stream.rate as f64) / (stream.scale as f64);
        (f.is_finite() && f > 0.0 && f <= 240.0).then_some(f)
    } else if avih.us_per_frame > 0 {
        let f = 1_000_000.0 / (avih.us_per_frame as f64);
        (f.is_finite() && f > 0.0 && f <= 240.0).then_some(f)
    } else {
        None
    };

    let timescale = if stream.rate > 0 { stream.rate } else { 1_000 };
    stream.video_config = Some(VideoTrackConfig {
        codec,
        coded_width,
        coded_height,
        rotation_degrees: 0,
        fps,
        timescale,
        codec_config,
    });
}

fn parse_audio_strf(strf: &[u8], stream: &mut AviStreamHeader) {
    if strf.len() < 16 {
        return;
    }
    let format_tag = u16::from_le_bytes([strf[0], strf[1]]);
    let mut channels = u16::from_le_bytes([strf[2], strf[3]]).min(u8::MAX as u16) as u8;
    let mut sample_rate_hz = u32::from_le_bytes([strf[4], strf[5], strf[6], strf[7]]);
    let avg_bytes_per_sec = u32::from_le_bytes([strf[8], strf[9], strf[10], strf[11]]);
    let block_align = u16::from_le_bytes([strf[12], strf[13]]);
    let w_bits = u16::from_le_bytes([strf[14], strf[15]]);

    let extra: &[u8] = if strf.len() >= 18 {
        let cb_size = u16::from_le_bytes([strf[16], strf[17]]) as usize;
        let end = 18usize.saturating_add(cb_size).min(strf.len());
        &strf[18..end]
    } else {
        &[]
    };

    stream.audio_format_tag = format_tag;
    stream.audio_block_align = block_align;
    stream.audio_avg_bytes_per_sec = avg_bytes_per_sec;

    let mut bits_per_sample = (w_bits > 0 && w_bits <= u8::MAX as u16).then_some(w_bits as u8);
    let mut codec_config = Vec::new();

    let resolved_tag = if format_tag == 0xFFFE && strf.len() >= 40 {
        let subformat = &strf[24..40];
        if subformat == KSDATAFORMAT_SUBTYPE_PCM {
            0x0001
        } else if subformat == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            0x0003
        } else {
            format_tag
        }
    } else {
        format_tag
    };

    let codec = match resolved_tag {
        0x0001 => {
            let bits = bits_per_sample.unwrap_or(16);
            bits_per_sample = Some(bits);
            codec_config = match bits {
                8 => b"u8  ".to_vec(),
                16 => b"sowt".to_vec(),
                24 => b"s24l".to_vec(),
                32 => b"s32l".to_vec(),
                _ => b"sowt".to_vec(),
            };
            AudioCodecSummary::Pcm
        }
        0x0003 => {
            let bits = if bits_per_sample == Some(64) { 64 } else { 32 };
            bits_per_sample = Some(bits);
            codec_config = if bits == 64 {
                b"fl64".to_vec()
            } else {
                b"fl32".to_vec()
            };
            AudioCodecSummary::Pcm
        }
        0x0002 | 0x0011 => {
            codec_config = strf.to_vec();
            AudioCodecSummary::Adpcm
        }
        0x0055 => AudioCodecSummary::Mp3,
        0x00FF | 0x1600 | 0x1602 | 0x706D => {
            if !extra.is_empty() && extra.len() <= MAX_CODEC_CONFIG_BYTES {
                let (asc_sr, asc_ch) = parse_aac_asc_rate_channels(extra);
                if let Some(sr) = asc_sr {
                    sample_rate_hz = sr;
                }
                if let Some(ch) = asc_ch {
                    channels = ch;
                }
                codec_config = extra.to_vec();
            }
            AudioCodecSummary::Aac
        }
        0x674F..=0x6771 => AudioCodecSummary::Vorbis,
        0xF1AC => AudioCodecSummary::Flac,
        other => AudioCodecSummary::Other(format!("0x{other:04X}")),
    };

    if sample_rate_hz == 0 {
        sample_rate_hz = stream.rate.max(1);
    }
    if channels == 0 {
        channels = 2;
    }

    stream.audio_config = Some(AudioTrackConfig {
        codec,
        sample_rate_hz,
        channels,
        bits_per_sample,
        codec_config,
    });
}

#[allow(clippy::too_many_arguments)]
fn parse_strl<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    end: u64,
    stream_end: u64,
    stream_idx: usize,
    avih: &AvihInfo,
    remaining_index_bytes: &mut usize,
    visited_offsets: &mut HashSet<u64>,
    cancel: &crate::engines::CancellationToken,
) -> ToolkitResult<Option<AviStreamHeader>> {
    if reader.seek(SeekFrom::Start(start)).is_err() {
        return Ok(None);
    }
    let mut header: Option<AviStreamHeader> = None;
    let mut strf_bytes: Option<Vec<u8>> = None;
    let mut indx_keyframes = Vec::new();

    for _ in 0..MAX_RIFF_CHUNKS {
        cancel.check()?;
        let Some(chunk) = read_riff_chunk_header(reader, end) else {
            break;
        };
        match &chunk.id {
            b"strh" => {
                if let Some(buf) = read_bounded_bytes(
                    reader,
                    chunk.payload_start,
                    chunk.payload_end,
                    MAX_CODEC_CONFIG_BYTES,
                ) {
                    if buf.len() >= 36 {
                        let fcc_type = [buf[0], buf[1], buf[2], buf[3]];
                        let kind = match &fcc_type {
                            b"vids" => Some(TrackKind::Video),
                            b"auds" => Some(TrackKind::Audio),
                            _ => None,
                        };
                        if let Some(track_kind) = kind {
                            let sample_size = if buf.len() >= 48 {
                                u32::from_le_bytes([buf[44], buf[45], buf[46], buf[47]])
                            } else {
                                0
                            };
                            header = Some(AviStreamHeader {
                                stream_idx,
                                kind: track_kind,
                                fcc_handler: [buf[4], buf[5], buf[6], buf[7]],
                                scale: u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]),
                                rate: u32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]),
                                start: u32::from_le_bytes([buf[28], buf[29], buf[30], buf[31]]),
                                length: u32::from_le_bytes([buf[32], buf[33], buf[34], buf[35]]),
                                sample_size,
                                video_config: None,
                                unsupported_video_codec: None,
                                audio_config: None,
                                audio_format_tag: 0,
                                audio_block_align: 0,
                                audio_avg_bytes_per_sec: 0,
                                indx_keyframes: Vec::new(),
                            });
                        }
                    }
                }
            }
            b"strf" => {
                strf_bytes = read_bounded_bytes(
                    reader,
                    chunk.payload_start,
                    chunk.payload_end,
                    MAX_CODEC_CONFIG_BYTES,
                );
            }
            b"indx"
                if header.as_ref().is_none_or(|h| h.kind == TrackKind::Video) => {
                    parse_opendml_indx(
                        reader,
                        chunk.payload_start,
                        chunk.payload_end,
                        stream_end,
                        &mut indx_keyframes,
                        remaining_index_bytes,
                        visited_offsets,
                        cancel,
                    )?;
                }
            _ => {}
        }
        if reader.seek(SeekFrom::Start(chunk.next_pos)).is_err() {
            break;
        }
    }

    let mut stream = match header {
        Some(h) => h,
        None => return Ok(None),
    };
    if stream.kind == TrackKind::Video {
        stream.indx_keyframes = indx_keyframes;
    }
    if let Some(strf) = strf_bytes.as_deref() {
        match stream.kind {
            TrackKind::Video => parse_video_strf(strf, &mut stream, avih),
            TrackKind::Audio => parse_audio_strf(strf, &mut stream),
        }
    }
    Ok(Some(stream))
}

fn parse_hdrl<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    end: u64,
    stream_end: u64,
    cancel: &crate::engines::CancellationToken,
) -> ToolkitResult<(AvihInfo, Vec<AviStreamHeader>)> {
    let mut avih = AvihInfo::default();
    let mut streams = Vec::new();
    let mut next_stream_idx = 0usize;
    let mut remaining_index_bytes = MAX_INDEX_CHUNK_BYTES;
    let mut visited_offsets = HashSet::new();

    if reader.seek(SeekFrom::Start(start)).is_err() {
        return Ok((avih, streams));
    }

    for _ in 0..MAX_RIFF_CHUNKS {
        cancel.check()?;
        let Some(chunk) = read_riff_chunk_header(reader, end) else {
            break;
        };
        match &chunk.id {
            b"avih" => {
                if let Some(buf) = read_bounded_bytes(reader, chunk.payload_start, chunk.payload_end, 1024) {
                    if let Some(parsed) = parse_avih(&buf) {
                        avih = parsed;
                    }
                }
            }
            b"LIST" if chunk.size >= 4 => {
                let mut list_type = [0u8; 4];
                if reader.read_exact(&mut list_type).is_ok() && &list_type == b"strl" {
                    let stream_idx = next_stream_idx;
                    next_stream_idx = next_stream_idx.saturating_add(1);
                    if streams.len() < MAX_STREAMS {
                        if let Some(stream) = parse_strl(
                            reader,
                            chunk.payload_start.saturating_add(4),
                            chunk.payload_end,
                            stream_end,
                            stream_idx,
                            &avih,
                            &mut remaining_index_bytes,
                            &mut visited_offsets,
                            cancel,
                        )? {
                            streams.push(stream);
                        }
                    }
                }
            }
            _ => {}
        }
        if reader.seek(SeekFrom::Start(chunk.next_pos)).is_err() {
            break;
        }
    }

    Ok((avih, streams))
}

fn parse_idx1_keyframes<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    end: u64,
    video_stream_idx: usize,
    cancel: &crate::engines::CancellationToken,
) -> ToolkitResult<Vec<bool>> {
    let len = end.saturating_sub(start);
    let count = ((len / 16) as usize).min(MAX_INDEX_ENTRIES);
    if count == 0 || reader.seek(SeekFrom::Start(start)).is_err() {
        return Ok(Vec::new());
    }
    let mut keyframes = Vec::new();
    let mut entry = [0u8; 16];
    for i in 0..count {
        if i.is_multiple_of(4_096) {
            cancel.check()?;
        }
        if reader.read_exact(&mut entry).is_err() {
            break;
        }
        let ckid = [entry[0], entry[1], entry[2], entry[3]];
        if let Some((idx, kind)) = parse_stream_chunk_id(&ckid) {
            if idx == video_stream_idx && (&kind == b"dc" || &kind == b"db") {
                let flags = u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]);
                keyframes.push((flags & AVIIF_KEYFRAME) != 0);
            }
        }
    }
    Ok(keyframes)
}

fn collect_avix_movi_spans<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    stream_end: u64,
    movi_spans: &mut Vec<(u64, u64)>,
    cancel: &crate::engines::CancellationToken,
) -> ToolkitResult<()> {
    let mut pos = start;
    for _ in 0..MAX_AVIX_CHUNKS {
        cancel.check()?;
        if movi_spans.len() >= MAX_AVIX_CHUNKS
            || stream_end.saturating_sub(pos) < 12
            || reader.seek(SeekFrom::Start(pos)).is_err()
        {
            break;
        }
        let Some(riff) = read_riff_chunk_header(reader, stream_end) else {
            break;
        };
        if &riff.id == b"RIFF" && riff.size >= 4 {
            let mut form = [0u8; 4];
            if reader.read_exact(&mut form).is_ok() && &form == b"AVIX" {
                let inner_start = riff.payload_start.saturating_add(4);
                let _ = reader.seek(SeekFrom::Start(inner_start));
                for _ in 0..MAX_RIFF_CHUNKS {
                    cancel.check()?;
                    if movi_spans.len() >= MAX_AVIX_CHUNKS {
                        break;
                    }
                    let Some(sub) = read_riff_chunk_header(reader, riff.payload_end) else {
                        break;
                    };
                    if &sub.id == b"LIST" && sub.size >= 4 {
                        let mut lt = [0u8; 4];
                        if reader.read_exact(&mut lt).is_ok() && &lt == b"movi" {
                            movi_spans.push((sub.payload_start.saturating_add(4), sub.payload_end));
                        }
                    }
                    if reader.seek(SeekFrom::Start(sub.next_pos)).is_err() {
                        break;
                    }
                }
            }
        }
        if riff.next_pos <= pos {
            break;
        }
        pos = riff.next_pos;
    }
    Ok(())
}

fn infer_video_keyframe(
    codec: &VideoCodecId,
    codec_config: &[u8],
    data: &[u8],
    frame_idx: u64,
) -> bool {
    match codec {
        VideoCodecId::Mjpeg | VideoCodecId::RawVideo => true,
        VideoCodecId::H264 => {
            if let Some(avcc) = AvccConfig::parse(codec_config) {
                if iter_length_prefixed_nalus(data, avcc.nal_length_size).is_some() {
                    return h264_avcc_sample_is_keyframe(data, avcc.nal_length_size);
                }
            }
            if is_annexb_stream(data) {
                split_annexb_nalus(data)
                    .iter()
                    .any(|n| (n[0] & 0x1F) == H264_NAL_IDR)
            } else {
                frame_idx == 0
            }
        }
        VideoCodecId::Hevc => {
            if is_annexb_stream(data) {
                split_annexb_nalus(data)
                    .iter()
                    .any(|n| n.first().is_some_and(|&b| is_hevc_irap_type((b >> 1) & 0x3F)))
            } else {
                frame_idx == 0
            }
        }
        VideoCodecId::Vp8 => data.first().is_some_and(|&b| (b & 0x01) == 0),
        _ => frame_idx == 0,
    }
}

struct AviDemuxStream {
    input: Box<dyn VideoMediaSource>,
    info: VideoContainerInfo,
    avih_us_per_frame: u32,
    video_stream_idx: usize,
    video_scale: u32,
    video_rate: u32,
    video_start: u32,
    video_codec: VideoCodecId,
    video_codec_config: Vec<u8>,
    video_keyframes: Vec<bool>,
    audio_stream_idx: Option<usize>,
    audio_scale: u32,
    audio_rate: u32,
    audio_start: u32,
    audio_sample_size: u32,
    audio_block_align: u16,
    audio_avg_bytes_per_sec: u32,
    audio_format_tag: u16,
    audio_codec: Option<AudioCodecSummary>,
    audio_sample_rate_hz: u32,
    audio_has_config: bool,
    movi_spans: Vec<(u64, u64)>,
    next_span_idx: usize,
    list_stack: Vec<(u64, u64)>,
    video_frame_idx: u64,
    video_chunk_ordinal: usize,
    audio_frames_seen: u64,
    audio_bytes_seen: u64,
    audio_chunk_idx: u64,
}

impl AviDemuxStream {
    fn video_pts_us(&self, frame_idx: u64) -> i64 {
        let idx = frame_idx.saturating_add(self.video_start as u64);
        if self.video_scale > 0 && self.video_rate > 0 {
            ((idx as i128)
                .saturating_mul(self.video_scale as i128)
                .saturating_mul(1_000_000)
                / (self.video_rate as i128))
                .clamp(0, i64::MAX as i128) as i64
        } else {
            let us = if self.avih_us_per_frame > 0 {
                self.avih_us_per_frame as u64
            } else {
                33_333
            };
            idx.saturating_mul(us).min(i64::MAX as u64) as i64
        }
    }

    fn video_duration_us(&self) -> Option<u64> {
        if self.video_scale > 0 && self.video_rate > 0 {
            Some(
                ((self.video_scale as u128).saturating_mul(1_000_000) / (self.video_rate as u128))
                    .max(1)
                    .min(u64::MAX as u128) as u64,
            )
        } else if self.avih_us_per_frame > 0 {
            Some(self.avih_us_per_frame as u64)
        } else {
            None
        }
    }

    fn audio_pts_and_advance(&mut self, chunk_len: u64) -> (i64, Option<u64>) {
        if self.audio_codec == Some(AudioCodecSummary::Pcm)
            && self.audio_block_align > 0
            && self.audio_sample_rate_hz > 0
        {
            let frames_in_chunk = chunk_len / (self.audio_block_align as u64);
            let pts_us = ((self.audio_frames_seen as i128).saturating_mul(1_000_000)
                / (self.audio_sample_rate_hz as i128))
                .clamp(0, i64::MAX as i128) as i64;
            let dur_us = (frames_in_chunk > 0).then(|| {
                ((frames_in_chunk as u128).saturating_mul(1_000_000)
                    / (self.audio_sample_rate_hz as u128))
                    .min(u64::MAX as u128) as u64
            });
            self.audio_frames_seen = self.audio_frames_seen.saturating_add(frames_in_chunk);
            self.audio_bytes_seen = self.audio_bytes_seen.saturating_add(chunk_len);
            self.audio_chunk_idx = self.audio_chunk_idx.saturating_add(1);
            return (pts_us, dur_us);
        }

        if self.audio_sample_size > 0 && self.audio_scale > 0 && self.audio_rate > 0 {
            let units_before = self.audio_bytes_seen / (self.audio_sample_size as u64);
            let pts_us = (((units_before.saturating_add(self.audio_start as u64)) as i128)
                .saturating_mul(self.audio_scale as i128)
                .saturating_mul(1_000_000)
                / (self.audio_rate as i128))
                .clamp(0, i64::MAX as i128) as i64;
            self.audio_bytes_seen = self.audio_bytes_seen.saturating_add(chunk_len);
            let units_after = self.audio_bytes_seen / (self.audio_sample_size as u64);
            let delta_units = units_after.saturating_sub(units_before);
            let dur_us = (delta_units > 0).then(|| {
                ((delta_units as u128)
                    .saturating_mul(self.audio_scale as u128)
                    .saturating_mul(1_000_000)
                    / (self.audio_rate as u128))
                    .min(u64::MAX as u128) as u64
            });
            self.audio_chunk_idx = self.audio_chunk_idx.saturating_add(1);
            return (pts_us, dur_us);
        }

        if self.audio_scale > 0 && self.audio_rate > 0 {
            let idx = self.audio_chunk_idx.saturating_add(self.audio_start as u64);
            let pts_us = ((idx as i128)
                .saturating_mul(self.audio_scale as i128)
                .saturating_mul(1_000_000)
                / (self.audio_rate as i128))
                .clamp(0, i64::MAX as i128) as i64;
            let dur_us = Some(
                ((self.audio_scale as u128).saturating_mul(1_000_000) / (self.audio_rate as u128))
                    .max(1)
                    .min(u64::MAX as u128) as u64,
            );
            self.audio_chunk_idx = self.audio_chunk_idx.saturating_add(1);
            self.audio_bytes_seen = self.audio_bytes_seen.saturating_add(chunk_len);
            return (pts_us, dur_us);
        }

        if self.audio_avg_bytes_per_sec > 0 {
            let pts_us = ((self.audio_bytes_seen as i128).saturating_mul(1_000_000)
                / (self.audio_avg_bytes_per_sec as i128))
                .clamp(0, i64::MAX as i128) as i64;
            let dur_us = Some(
                ((chunk_len as u128).saturating_mul(1_000_000)
                    / (self.audio_avg_bytes_per_sec as u128))
                    .min(u64::MAX as u128) as u64,
            );
            self.audio_bytes_seen = self.audio_bytes_seen.saturating_add(chunk_len);
            self.audio_chunk_idx = self.audio_chunk_idx.saturating_add(1);
            return (pts_us, dur_us);
        }

        self.audio_chunk_idx = self.audio_chunk_idx.saturating_add(1);
        self.audio_bytes_seen = self.audio_bytes_seen.saturating_add(chunk_len);
        (0, None)
    }

    fn ensure_active_span(&mut self) -> bool {
        while self.list_stack.is_empty() {
            let Some(&span) = self.movi_spans.get(self.next_span_idx) else {
                return false;
            };
            self.next_span_idx += 1;
            if span.0 < span.1 {
                self.list_stack.push(span);
                return true;
            }
        }
        true
    }
}

impl VideoDemuxStream for AviDemuxStream {
    fn info(&self) -> &VideoContainerInfo {
        &self.info
    }

    fn next_packet(
        &mut self,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Option<DemuxedPacket>> {
        loop {
            ctx.cancel.check()?;
            if !self.ensure_active_span() {
                return Ok(None);
            }
            let Some((cur_pos, limit_end)) = self.list_stack.pop() else {
                return Ok(None);
            };
            if limit_end.saturating_sub(cur_pos) < 8 {
                continue;
            }
            self.input.seek(SeekFrom::Start(cur_pos))?;
            let Some(chunk) = read_riff_chunk_header(self.input.as_mut(), limit_end) else {
                continue;
            };
            if chunk.next_pos > cur_pos && chunk.next_pos < limit_end {
                self.list_stack.push((chunk.next_pos, limit_end));
            }

            // Descend into interleaved LIST....rec containers (bounded depth <= 2).
            if &chunk.id == b"LIST" && chunk.size >= 4 && self.list_stack.len() < 2 {
                let mut list_type = [0u8; 4];
                if self.input.read_exact(&mut list_type).is_ok() && &list_type == b"rec " {
                    let rec_start = chunk.payload_start.saturating_add(4);
                    if rec_start < chunk.payload_end {
                        self.list_stack.push((rec_start, chunk.payload_end));
                    }
                }
                continue;
            }

            let Some((stream_idx, kind)) = parse_stream_chunk_id(&chunk.id) else {
                continue;
            };

            if stream_idx == self.video_stream_idx && (&kind == b"dc" || &kind == b"db") {
                let ordinal = self.video_chunk_ordinal;
                let frame_idx = self.video_frame_idx;
                self.video_chunk_ordinal = self.video_chunk_ordinal.saturating_add(1);
                self.video_frame_idx = self.video_frame_idx.saturating_add(1);

                // 0-byte drop frame advances timing without emitting an empty packet.
                if chunk.size == 0 {
                    continue;
                }
                let size_usize = chunk.size as usize;
                if size_usize > MAX_PACKET_BYTES {
                    return Err(ToolkitError::MalformedVideo {
                        format: VideoFormat::Avi,
                        reason: format!("Video chunk size ({size_usize} bytes) exceeds safety limit."),
                    });
                }
                let mut data = vec![0u8; size_usize];
                self.input.read_exact(&mut data)?;

                let is_keyframe = self
                    .video_keyframes
                    .get(ordinal)
                    .copied()
                    .unwrap_or_else(|| {
                        infer_video_keyframe(
                            &self.video_codec,
                            &self.video_codec_config,
                            &data,
                            frame_idx,
                        )
                    });
                let pts_us = self.video_pts_us(frame_idx);
                let duration_us = self.video_duration_us();

                return Ok(Some(DemuxedPacket {
                    track: TrackKind::Video,
                    pts_us,
                    dts_us: pts_us,
                    duration_us,
                    is_keyframe,
                    data,
                }));
            }

            if Some(stream_idx) == self.audio_stream_idx && &kind == b"wb" {
                if chunk.size == 0 {
                    continue;
                }
                let size_usize = chunk.size as usize;
                if size_usize > MAX_PACKET_BYTES {
                    return Err(ToolkitError::MalformedVideo {
                        format: VideoFormat::Avi,
                        reason: format!("Audio chunk size ({size_usize} bytes) exceeds safety limit."),
                    });
                }
                let mut data = vec![0u8; size_usize];
                self.input.read_exact(&mut data)?;

                let is_aac = self.audio_codec == Some(AudioCodecSummary::Aac);
                if is_aac && (self.audio_format_tag == 0x1600 || !self.audio_has_config) {
                    if let Some(raw_aac) = strip_adts_if_matching(&data) {
                        data = raw_aac.to_vec();
                    }
                }

                let (pts_us, duration_us) = self.audio_pts_and_advance(chunk.size as u64);
                return Ok(Some(DemuxedPacket {
                    track: TrackKind::Audio,
                    pts_us,
                    dts_us: pts_us,
                    duration_us,
                    is_keyframe: true,
                    data,
                }));
            }
        }
    }
}

fn open_avi_demuxer(
    mut input: Box<dyn VideoMediaSource>,
    ctx: &VideoConversionContext<'_>,
) -> ToolkitResult<Box<dyn VideoDemuxStream>> {
    ctx.cancel.check()?;
    let stream_end = input.seek(SeekFrom::End(0))?;
    if stream_end < 12 {
        return Err(ToolkitError::MalformedVideo {
            format: VideoFormat::Avi,
            reason: "File is too small to be a valid AVI container.".to_string(),
        });
    }
    input.seek(SeekFrom::Start(0))?;
    let mut riff_hdr = [0u8; 12];
    input.read_exact(&mut riff_hdr)?;
    if &riff_hdr[0..4] != b"RIFF" || &riff_hdr[8..12] != b"AVI " {
        return Err(ToolkitError::MalformedVideo {
            format: VideoFormat::Avi,
            reason: "Missing RIFF/AVI header signature.".to_string(),
        });
    }
    let riff_size = u32::from_le_bytes([riff_hdr[4], riff_hdr[5], riff_hdr[6], riff_hdr[7]]) as u64;
    let first_riff_end = 8u64.saturating_add(riff_size).min(stream_end);

    let mut avih = AvihInfo::default();
    let mut streams: Vec<AviStreamHeader> = Vec::new();
    let mut movi_spans: Vec<(u64, u64)> = Vec::new();
    let mut idx1_span: Option<(u64, u64)> = None;

    for _ in 0..MAX_RIFF_CHUNKS {
        ctx.cancel.check()?;
        let Some(chunk) = read_riff_chunk_header(input.as_mut(), first_riff_end) else {
            break;
        };
        match &chunk.id {
            b"LIST" if chunk.size >= 4 => {
                let mut list_type = [0u8; 4];
                if input.read_exact(&mut list_type).is_ok() {
                    let inner_start = chunk.payload_start.saturating_add(4);
                    match &list_type {
                        b"hdrl" => {
                            let (parsed_avih, parsed_streams) = parse_hdrl(
                                input.as_mut(),
                                inner_start,
                                chunk.payload_end,
                                stream_end,
                                ctx.cancel,
                            )?;
                            avih = parsed_avih;
                            streams = parsed_streams;
                        }
                        b"movi" => {
                            movi_spans.push((inner_start, chunk.payload_end));
                        }
                        _ => {}
                    }
                }
            }
            b"idx1" => {
                idx1_span = Some((chunk.payload_start, chunk.payload_end));
            }
            _ => {}
        }
        if input.seek(SeekFrom::Start(chunk.next_pos)).is_err() {
            break;
        }
    }

    // Scan OpenDML AVIX continuation RIFF chunks if present.
    let avix_start = first_riff_end.saturating_add(riff_size & 1);
    if avix_start < stream_end {
        collect_avix_movi_spans(
            input.as_mut(),
            avix_start,
            stream_end,
            &mut movi_spans,
            ctx.cancel,
        )?;
    }

    let Some(video_stream) = streams.iter().find(|s| s.kind == TrackKind::Video).cloned() else {
        return Err(ToolkitError::NoVideoTrack {
            format: VideoFormat::Avi,
        });
    };
    if let Some(ref unsupported) = video_stream.unsupported_video_codec {
        return Err(ToolkitError::UnsupportedVideoCodec {
            format: VideoFormat::Avi,
            codec: unsupported.clone(),
        });
    }
    let Some(video_cfg) = video_stream.video_config.clone() else {
        return Err(ToolkitError::MalformedVideo {
            format: VideoFormat::Avi,
            reason: "AVI video stream is missing BITMAPINFOHEADER.".to_string(),
        });
    };
    if movi_spans.is_empty() {
        return Err(ToolkitError::MalformedVideo {
            format: VideoFormat::Avi,
            reason: "AVI container is missing a movi media list.".to_string(),
        });
    }

    let video_keyframes = if !video_stream.indx_keyframes.is_empty() {
        video_stream.indx_keyframes
    } else if let Some((idx_start, idx_end)) = idx1_span {
        parse_idx1_keyframes(
            input.as_mut(),
            idx_start,
            idx_end,
            video_stream.stream_idx,
            ctx.cancel,
        )?
    } else {
        Vec::new()
    };

    let audio_stream = streams
        .iter()
        .find(|s| s.kind == TrackKind::Audio && s.audio_config.is_some())
        .cloned();
    let audio_cfg = audio_stream.as_ref().and_then(|s| s.audio_config.clone());

    let duration_ms = if video_stream.scale > 0 && video_stream.rate > 0 && video_stream.length > 0 {
        Some(
            ((video_stream.length as u128)
                .saturating_mul(video_stream.scale as u128)
                .saturating_mul(1_000)
                / (video_stream.rate as u128))
                .min(u64::MAX as u128) as u64,
        )
    } else if avih.total_frames > 0 && avih.us_per_frame > 0 {
        Some(
            ((avih.total_frames as u128).saturating_mul(avih.us_per_frame as u128) / 1_000)
                .min(u64::MAX as u128) as u64,
        )
    } else {
        None
    };

    let info = VideoContainerInfo {
        format: VideoFormat::Avi,
        duration_ms,
        video_track: Some(video_cfg.clone()),
        audio_track: audio_cfg.clone(),
    };

    Ok(Box::new(AviDemuxStream {
        input,
        info,
        avih_us_per_frame: avih.us_per_frame,
        video_stream_idx: video_stream.stream_idx,
        video_scale: video_stream.scale,
        video_rate: video_stream.rate,
        video_start: video_stream.start,
        video_codec: video_cfg.codec,
        video_codec_config: video_cfg.codec_config,
        video_keyframes,
        audio_stream_idx: audio_stream.as_ref().map(|s| s.stream_idx),
        audio_scale: audio_stream.as_ref().map_or(0, |s| s.scale),
        audio_rate: audio_stream.as_ref().map_or(0, |s| s.rate),
        audio_start: audio_stream.as_ref().map_or(0, |s| s.start),
        audio_sample_size: audio_stream.as_ref().map_or(0, |s| s.sample_size),
        audio_block_align: audio_stream.as_ref().map_or(0, |s| s.audio_block_align),
        audio_avg_bytes_per_sec: audio_stream
            .as_ref()
            .map_or(0, |s| s.audio_avg_bytes_per_sec),
        audio_format_tag: audio_stream.as_ref().map_or(0, |s| s.audio_format_tag),
        audio_codec: audio_cfg.as_ref().map(|a| a.codec.clone()),
        audio_sample_rate_hz: audio_cfg.as_ref().map_or(0, |a| a.sample_rate_hz),
        audio_has_config: audio_cfg
            .as_ref()
            .is_some_and(|a| !a.codec_config.is_empty()),
        movi_spans,
        next_span_idx: 0,
        list_stack: Vec::new(),
        video_frame_idx: 0,
        video_chunk_ordinal: 0,
        audio_frames_seen: 0,
        audio_bytes_seen: 0,
        audio_chunk_idx: 0,
    }))
}

// ---------------------------------------------------------------------------
// AVI Muxer (MJPG + 16-bit LE PCM, idx1, no LIST/INFO metadata)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct AviIndexEntry {
    chunk_id: [u8; 4],
    flags: u32,
    offset_from_movi: u32,
    size: u32,
}

fn fps_to_scale_rate(fps: f64) -> (u32, u32) {
    if !fps.is_finite() || fps <= 0.0 {
        return (1, 30);
    }
    if (fps - (24_000.0 / 1_001.0)).abs() < 0.01 {
        return (1_001, 24_000);
    }
    if (fps - (30_000.0 / 1_001.0)).abs() < 0.01 {
        return (1_001, 30_000);
    }
    if (fps - (60_000.0 / 1_001.0)).abs() < 0.01 {
        return (1_001, 60_000);
    }
    let rounded = fps.round();
    if (fps - rounded).abs() < 1e-4 {
        return (1, rounded.clamp(1.0, 240.0) as u32);
    }
    (1_000, (fps * 1_000.0).round().clamp(1.0, 240_000.0) as u32)
}

fn hdrl_total_chunk_bytes(has_audio: bool) -> u64 {
    let avih_chunk = 8 + AVIH_PAYLOAD_BYTES;
    let video_strl = 12 + (8 + STRH_PAYLOAD_BYTES) + (8 + BITMAPINFOHEADER_BYTES);
    let audio_strl = if has_audio {
        12 + (8 + STRH_PAYLOAD_BYTES) + (8 + WAVEFORMATEX_BYTES)
    } else {
        0
    };
    (12 + avih_chunk + video_strl + audio_strl) as u64
}

/// Validates that adding a chunk keeps both `LIST movi` and outer `RIFF AVI ` within 32-bit limits.
pub fn check_avi_riff_size_limit(
    hdrl_total_bytes: u64,
    new_movi_payload_bytes: u64,
    new_idx1_entry_count: usize,
) -> ToolkitResult<()> {
    let limit = u32::MAX as u64;
    let too_large = || ToolkitError::VideoOutputTooLarge {
        format: VideoFormat::Avi,
        max_bytes: limit,
    };

    let movi_chunk_size = 4u64
        .checked_add(new_movi_payload_bytes)
        .ok_or_else(too_large)?;
    if movi_chunk_size > limit {
        return Err(too_large());
    }
    let idx1_payload_bytes = (new_idx1_entry_count as u64)
        .checked_mul(16)
        .ok_or_else(too_large)?;
    let riff_payload = 4u64
        .checked_add(hdrl_total_bytes)
        .and_then(|v| v.checked_add(8))
        .and_then(|v| v.checked_add(movi_chunk_size))
        .and_then(|v| v.checked_add(8))
        .and_then(|v| v.checked_add(idx1_payload_bytes))
        .ok_or_else(too_large)?;
    if riff_payload > limit {
        return Err(too_large());
    }
    Ok(())
}

fn push_chunk(out: &mut Vec<u8>, id: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(id);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    if (payload.len() & 1) != 0 {
        out.push(0);
    }
}

struct AviHdrlStats {
    scale: u32,
    rate: u32,
    video_frame_count: u32,
    audio_payload_bytes: u64,
    max_video_chunk_size: u32,
    max_audio_chunk_size: u32,
    max_bytes_per_sec: u32,
}

fn build_hdrl_bytes(
    video_track: &VideoTrackConfig,
    audio_track: Option<&AudioTrackConfig>,
    stats: &AviHdrlStats,
) -> Vec<u8> {
    let AviHdrlStats {
        scale,
        rate,
        video_frame_count,
        audio_payload_bytes,
        max_video_chunk_size,
        max_audio_chunk_size,
        max_bytes_per_sec,
    } = *stats;
    let us_per_frame = if rate > 0 {
        ((scale as u128).saturating_mul(1_000_000) / (rate as u128))
            .clamp(1, u32::MAX as u128) as u32
    } else {
        33_333
    };
    let num_streams: u32 = if audio_track.is_some() { 2 } else { 1 };

    let mut avih = [0u8; AVIH_PAYLOAD_BYTES];
    avih[0..4].copy_from_slice(&us_per_frame.to_le_bytes());
    avih[4..8].copy_from_slice(&max_bytes_per_sec.to_le_bytes());
    avih[12..16].copy_from_slice(&(AVIF_HASINDEX | AVIF_ISINTERLEAVED).to_le_bytes());
    avih[16..20].copy_from_slice(&video_frame_count.to_le_bytes());
    avih[24..28].copy_from_slice(&num_streams.to_le_bytes());
    avih[28..32].copy_from_slice(&max_video_chunk_size.max(max_audio_chunk_size).to_le_bytes());
    avih[32..36].copy_from_slice(&video_track.coded_width.to_le_bytes());
    avih[36..40].copy_from_slice(&video_track.coded_height.to_le_bytes());

    let mut v_strh = [0u8; STRH_PAYLOAD_BYTES];
    v_strh[0..4].copy_from_slice(b"vids");
    v_strh[4..8].copy_from_slice(b"MJPG");
    v_strh[20..24].copy_from_slice(&scale.to_le_bytes());
    v_strh[24..28].copy_from_slice(&rate.to_le_bytes());
    v_strh[32..36].copy_from_slice(&video_frame_count.to_le_bytes());
    v_strh[36..40].copy_from_slice(&max_video_chunk_size.to_le_bytes());
    v_strh[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
    let frame_w = video_track.coded_width.min(i16::MAX as u32) as i16;
    let frame_h = video_track.coded_height.min(i16::MAX as u32) as i16;
    v_strh[52..54].copy_from_slice(&frame_w.to_le_bytes());
    v_strh[54..56].copy_from_slice(&frame_h.to_le_bytes());

    let mut bih = [0u8; BITMAPINFOHEADER_BYTES];
    bih[0..4].copy_from_slice(&(BITMAPINFOHEADER_BYTES as u32).to_le_bytes());
    bih[4..8].copy_from_slice(&(video_track.coded_width as i32).to_le_bytes());
    bih[8..12].copy_from_slice(&(video_track.coded_height as i32).to_le_bytes());
    bih[12..14].copy_from_slice(&1u16.to_le_bytes());
    bih[14..16].copy_from_slice(&24u16.to_le_bytes());
    bih[16..20].copy_from_slice(b"MJPG");
    let size_image = if max_video_chunk_size > 0 {
        max_video_chunk_size
    } else {
        video_track
            .coded_width
            .saturating_mul(video_track.coded_height)
            .saturating_mul(3)
    };
    bih[20..24].copy_from_slice(&size_image.to_le_bytes());

    let mut v_strl_body = Vec::with_capacity(4 + 8 + STRH_PAYLOAD_BYTES + 8 + BITMAPINFOHEADER_BYTES);
    v_strl_body.extend_from_slice(b"strl");
    push_chunk(&mut v_strl_body, b"strh", &v_strh);
    push_chunk(&mut v_strl_body, b"strf", &bih);

    let mut hdrl_body = Vec::with_capacity(hdrl_total_chunk_bytes(audio_track.is_some()) as usize);
    hdrl_body.extend_from_slice(b"hdrl");
    push_chunk(&mut hdrl_body, b"avih", &avih);
    push_chunk(&mut hdrl_body, b"LIST", &v_strl_body);

    if let Some(acfg) = audio_track {
        let channels = acfg.channels.max(1) as u16;
        let block_align = channels.saturating_mul(2);
        let sample_rate = acfg.sample_rate_hz.max(1);
        let avg_bytes_per_sec = sample_rate.saturating_mul(block_align as u32);
        let total_samples = (audio_payload_bytes / (block_align.max(1) as u64)).min(u32::MAX as u64) as u32;

        let mut a_strh = [0u8; STRH_PAYLOAD_BYTES];
        a_strh[0..4].copy_from_slice(b"auds");
        a_strh[20..24].copy_from_slice(&1u32.to_le_bytes());
        a_strh[24..28].copy_from_slice(&sample_rate.to_le_bytes());
        a_strh[32..36].copy_from_slice(&total_samples.to_le_bytes());
        a_strh[36..40].copy_from_slice(&max_audio_chunk_size.to_le_bytes());
        a_strh[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        a_strh[44..48].copy_from_slice(&(block_align as u32).to_le_bytes());

        let mut wf = [0u8; WAVEFORMATEX_BYTES];
        wf[0..2].copy_from_slice(&1u16.to_le_bytes()); // WAVE_FORMAT_PCM
        wf[2..4].copy_from_slice(&channels.to_le_bytes());
        wf[4..8].copy_from_slice(&sample_rate.to_le_bytes());
        wf[8..12].copy_from_slice(&avg_bytes_per_sec.to_le_bytes());
        wf[12..14].copy_from_slice(&block_align.to_le_bytes());
        wf[14..16].copy_from_slice(&16u16.to_le_bytes());
        // cbSize = 0

        let mut a_strl_body = Vec::with_capacity(4 + 8 + STRH_PAYLOAD_BYTES + 8 + WAVEFORMATEX_BYTES);
        a_strl_body.extend_from_slice(b"strl");
        push_chunk(&mut a_strl_body, b"strh", &a_strh);
        push_chunk(&mut a_strl_body, b"strf", &wf);
        push_chunk(&mut hdrl_body, b"LIST", &a_strl_body);
    }

    let mut out = Vec::with_capacity(8 + hdrl_body.len());
    push_chunk(&mut out, b"LIST", &hdrl_body);
    out
}

struct AviMuxStream<'w> {
    video_track: VideoTrackConfig,
    audio_track: Option<AudioTrackConfig>,
    // Declare writer BEFORE `_guard` so Windows closes the handle before unlink on drop.
    movi_writer: Option<BufWriter<File>>,
    staged_path: PathBuf,
    _guard: StagingFileGuard,
    output: &'w mut dyn Write,
    index_entries: Vec<AviIndexEntry>,
    hdrl_total_bytes: u64,
    movi_payload_bytes: u64,
    video_frame_count: u32,
    audio_payload_bytes: u64,
    max_video_chunk_size: u32,
    max_audio_chunk_size: u32,
}

impl VideoMuxStream for AviMuxStream<'_> {
    fn write_packet(
        &mut self,
        packet: &DemuxedPacket,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if packet.track == TrackKind::Audio && self.audio_track.is_none() {
            return Ok(());
        }
        let payload_len = u32::try_from(packet.data.len()).map_err(|_| {
            ToolkitError::VideoOutputTooLarge {
                format: VideoFormat::Avi,
                max_bytes: u32::MAX as u64,
            }
        })?;
        let pad_len = (payload_len & 1) as u64;
        let chunk_total = 8u64
            .saturating_add(payload_len as u64)
            .saturating_add(pad_len);
        let new_movi_bytes = self
            .movi_payload_bytes
            .checked_add(chunk_total)
            .ok_or(ToolkitError::VideoOutputTooLarge {
                format: VideoFormat::Avi,
                max_bytes: u32::MAX as u64,
            })?;
        let new_idx_count = self.index_entries.len().saturating_add(1);
        check_avi_riff_size_limit(self.hdrl_total_bytes, new_movi_bytes, new_idx_count)?;

        let (chunk_id, flags) = match packet.track {
            TrackKind::Video => (
                *b"00dc",
                if packet.is_keyframe {
                    AVIIF_KEYFRAME
                } else {
                    0
                },
            ),
            TrackKind::Audio => (*b"01wb", AVIIF_KEYFRAME),
        };
        let offset_from_movi = 4u64
            .checked_add(self.movi_payload_bytes)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or(ToolkitError::VideoOutputTooLarge {
                format: VideoFormat::Avi,
                max_bytes: u32::MAX as u64,
            })?;

        let writer = self
            .movi_writer
            .as_mut()
            .ok_or_else(|| ToolkitError::MalformedVideo {
                format: VideoFormat::Avi,
                reason: "AVI staging writer already closed.".to_string(),
            })?;
        writer.write_all(&chunk_id)?;
        writer.write_all(&payload_len.to_le_bytes())?;
        writer.write_all(&packet.data)?;
        if pad_len != 0 {
            writer.write_all(&[0u8])?;
        }

        self.movi_payload_bytes = new_movi_bytes;
        self.index_entries.push(AviIndexEntry {
            chunk_id,
            flags,
            offset_from_movi,
            size: payload_len,
        });

        match packet.track {
            TrackKind::Video => {
                self.video_frame_count = self.video_frame_count.saturating_add(1);
                self.max_video_chunk_size = self.max_video_chunk_size.max(payload_len);
            }
            TrackKind::Audio => {
                self.audio_payload_bytes = self
                    .audio_payload_bytes
                    .saturating_add(payload_len as u64);
                self.max_audio_chunk_size = self.max_audio_chunk_size.max(payload_len);
            }
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>, ctx: &VideoConversionContext<'_>) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if let Some(mut writer) = self.movi_writer.take() {
            writer.flush()?;
        }
        if self.video_frame_count == 0 {
            return Err(ToolkitError::MalformedVideo {
                format: VideoFormat::Avi,
                reason: "Cannot finalize AVI container with zero video frames.".to_string(),
            });
        }

        check_avi_riff_size_limit(
            self.hdrl_total_bytes,
            self.movi_payload_bytes,
            self.index_entries.len(),
        )?;

        let (scale, rate) = fps_to_scale_rate(self.video_track.fps.unwrap_or(30.0));
        let duration_secs = ((self.video_frame_count as f64) * (scale as f64) / (rate as f64)).max(0.001);
        let max_bytes_per_sec = ((self.movi_payload_bytes as f64) / duration_secs)
            .clamp(0.0, u32::MAX as f64) as u32;

        // Zero LIST/INFO metadata tags emitted by design for privacy-default output.
        let hdrl = build_hdrl_bytes(
            &self.video_track,
            self.audio_track.as_ref(),
            &AviHdrlStats {
                scale,
                rate,
                video_frame_count: self.video_frame_count,
                audio_payload_bytes: self.audio_payload_bytes,
                max_video_chunk_size: self.max_video_chunk_size,
                max_audio_chunk_size: self.max_audio_chunk_size,
                max_bytes_per_sec,
            },
        );

        let movi_chunk_size = (4u64 + self.movi_payload_bytes) as u32;
        let idx1_payload_bytes = (self.index_entries.len() as u64 * 16) as u32;
        let riff_size = (4u64
            + hdrl.len() as u64
            + 8
            + movi_chunk_size as u64
            + 8
            + idx1_payload_bytes as u64) as u32;

        self.output.write_all(b"RIFF")?;
        self.output.write_all(&riff_size.to_le_bytes())?;
        self.output.write_all(b"AVI ")?;
        self.output.write_all(&hdrl)?;
        self.output.write_all(b"LIST")?;
        self.output.write_all(&movi_chunk_size.to_le_bytes())?;
        self.output.write_all(b"movi")?;

        let mut staged_file = File::open(&self.staged_path)?;
        stream_copy_with_cancel(&mut staged_file, self.output, ctx.cancel)?;

        self.output.write_all(b"idx1")?;
        self.output.write_all(&idx1_payload_bytes.to_le_bytes())?;
        let mut idx_buf = Vec::with_capacity(4_096);
        for (i, entry) in self.index_entries.iter().enumerate() {
            if (i & 0x3FF) == 0 {
                ctx.cancel.check()?;
            }
            idx_buf.extend_from_slice(&entry.chunk_id);
            idx_buf.extend_from_slice(&entry.flags.to_le_bytes());
            idx_buf.extend_from_slice(&entry.offset_from_movi.to_le_bytes());
            idx_buf.extend_from_slice(&entry.size.to_le_bytes());
            if idx_buf.len() >= 4_096 {
                self.output.write_all(&idx_buf)?;
                idx_buf.clear();
            }
        }
        if !idx_buf.is_empty() {
            self.output.write_all(&idx_buf)?;
        }
        self.output.flush()?;
        Ok(())
    }
}

fn open_avi_muxer<'w>(
    video_track: &VideoTrackConfig,
    audio_track: Option<&AudioTrackConfig>,
    output: &'w mut dyn Write,
    ctx: &VideoConversionContext<'_>,
) -> ToolkitResult<Box<dyn VideoMuxStream + 'w>> {
    ctx.cancel.check()?;
    if video_track.codec != VideoCodecId::Mjpeg {
        return Err(ToolkitError::UnsupportedVideoCodec {
            format: VideoFormat::Avi,
            codec: video_track.codec.label().to_string(),
        });
    }
    if video_track.coded_width == 0 || video_track.coded_height == 0 {
        return Err(ToolkitError::MalformedVideo {
            format: VideoFormat::Avi,
            reason: "AVI video dimensions must be non-zero.".to_string(),
        });
    }
    if let Some(acfg) = audio_track {
        let valid_pcm = acfg.codec == AudioCodecSummary::Pcm
            && matches!(acfg.bits_per_sample, None | Some(16))
            && (acfg.codec_config.is_empty() || acfg.codec_config.as_slice() == b"sowt");
        if !valid_pcm {
            return Err(ToolkitError::UnsupportedAudioCodec {
                format: crate::formats::AudioFormat::Wav,
                codec: acfg.codec.label().to_string(),
            });
        }
    }

    let staged_path = ctx
        .staging_dir
        .file_path(&format!("avi-movi-{}.bin", next_video_stage_seq()));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged_path)?;
    let guard = StagingFileGuard {
        path: staged_path.clone(),
    };

    Ok(Box::new(AviMuxStream {
        video_track: video_track.clone(),
        audio_track: audio_track.cloned(),
        movi_writer: Some(BufWriter::with_capacity(STREAM_COPY_CHUNK_BYTES, file)),
        staged_path,
        _guard: guard,
        output,
        index_entries: Vec::new(),
        hdrl_total_bytes: hdrl_total_chunk_bytes(audio_track.is_some()),
        movi_payload_bytes: 0,
        video_frame_count: 0,
        audio_payload_bytes: 0,
        max_video_chunk_size: 0,
        max_audio_chunk_size: 0,
    }))
}
