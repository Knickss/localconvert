//! Streaming ISOBMFF (`MP4`, `MOV`, `3GP`) video demuxer and fast-start muxer.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;

use rusty_aac::{audio_specific_config_bytes, sf_index_for_rate};

use crate::engines::audio::{stream_copy_with_cancel, StagingFileGuard, STREAM_COPY_CHUNK_BYTES};
use crate::engines::video::nal_bitstream::AvccConfig;
use crate::engines::video::{
    next_video_stage_seq, AudioTrackConfig, DemuxedPacket, TrackKind, VideoContainerInfo,
    VideoConversionContext, VideoDemuxStream, VideoDemuxer, VideoMediaSource, VideoMuxStream,
    VideoMuxer, VideoTrackConfig,
};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{AudioCodecSummary, VideoCodecId, VideoFormat};

const MAX_ISOBMFF_BOXES: usize = 4_096;
const MAX_TRACKS: usize = 32;
const MAX_TABLE_ENTRIES: usize = 2_000_000;
const MAX_PACKET_BYTES: usize = 64 * 1024 * 1024;
const MAX_CODEC_CONFIG_BYTES: usize = 256 * 1024;
const MAX_PCM_BATCH_FRAMES: u32 = 1_024;
const MAX_SAMPLES_PER_CHUNK: usize = 64;
const DEFAULT_VIDEO_TIMESCALE: u32 = 90_000;
const OPUS_SAMPLE_RATE_HZ: u32 = 48_000;

pub struct Mp4Demuxer;
pub struct MovDemuxer;
pub struct ThreeGpDemuxer;

pub struct Mp4Muxer;
pub struct MovMuxer;

impl VideoDemuxer for Mp4Demuxer {
    fn format(&self) -> VideoFormat {
        VideoFormat::Mp4
    }

    fn open(
        &self,
        input: Box<dyn VideoMediaSource>,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoDemuxStream>> {
        open_isobmff_demuxer(VideoFormat::Mp4, input, ctx)
    }
}

impl VideoDemuxer for MovDemuxer {
    fn format(&self) -> VideoFormat {
        VideoFormat::Mov
    }

    fn open(
        &self,
        input: Box<dyn VideoMediaSource>,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoDemuxStream>> {
        open_isobmff_demuxer(VideoFormat::Mov, input, ctx)
    }
}

impl VideoDemuxer for ThreeGpDemuxer {
    fn format(&self) -> VideoFormat {
        VideoFormat::ThreeGp
    }

    fn open(
        &self,
        input: Box<dyn VideoMediaSource>,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoDemuxStream>> {
        open_isobmff_demuxer(VideoFormat::ThreeGp, input, ctx)
    }
}

impl VideoMuxer for Mp4Muxer {
    fn format(&self) -> VideoFormat {
        VideoFormat::Mp4
    }

    fn open<'w>(
        &self,
        video_track: &VideoTrackConfig,
        audio_track: Option<&AudioTrackConfig>,
        output: &'w mut dyn Write,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoMuxStream + 'w>> {
        open_isobmff_muxer(VideoFormat::Mp4, video_track, audio_track, output, ctx)
    }
}

impl VideoMuxer for MovMuxer {
    fn format(&self) -> VideoFormat {
        VideoFormat::Mov
    }

    fn open<'w>(
        &self,
        video_track: &VideoTrackConfig,
        audio_track: Option<&AudioTrackConfig>,
        output: &'w mut dyn Write,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoMuxStream + 'w>> {
        open_isobmff_muxer(VideoFormat::Mov, video_track, audio_track, output, ctx)
    }
}

// ---------------------------------------------------------------------------
// Demuxer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct BoxHeader {
    box_type: [u8; 4],
    payload_start: u64,
    box_end: u64,
}

fn read_box_header<R: Read + Seek + ?Sized>(
    reader: &mut R,
    limit_end: u64,
    boxes_seen: &mut usize,
) -> Option<BoxHeader> {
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
    Some(BoxHeader {
        box_type,
        payload_start,
        box_end,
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

#[derive(Debug, Clone)]
struct SampleTable {
    stts: Vec<(u32, u32)>,
    ctts: Vec<(u32, i64)>,
    stss: Option<Vec<u32>>,
    stsc: Vec<(u32, u32)>, // (first_chunk_1based, samples_per_chunk)
    uniform_sample_size: u32,
    sample_sizes: Vec<u32>,
    sample_count: u64,
    chunk_offsets: Vec<u64>,
}

impl SampleTable {
    fn is_empty(&self) -> bool {
        self.sample_count == 0 || self.chunk_offsets.is_empty() || self.stsc.is_empty()
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct EditListOffset {
    empty_delay_us: i64,
    media_time_ticks: i64,
}

#[derive(Debug, Clone)]
struct ParsedTrack {
    enabled: bool,
    kind: TrackKind,
    timescale: u32,
    duration_ticks: u64,
    edit_offset: EditListOffset,
    video_config: Option<VideoTrackConfig>,
    audio_config: Option<AudioTrackConfig>,
    table: Option<SampleTable>,
}

fn parse_mvhd_timing<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    end: u64,
) -> Option<(u32, u64)> {
    let len = end.saturating_sub(start);
    if len < 20 || reader.seek(SeekFrom::Start(start)).is_err() {
        return None;
    }
    let mut buf = [0u8; 32];
    let to_read = len.min(buf.len() as u64) as usize;
    reader.read_exact(&mut buf[..to_read]).ok()?;
    let version = buf[0];
    let (ts, dur) = match version {
        0 if to_read >= 20 => (
            u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]),
            u32::from_be_bytes([buf[16], buf[17], buf[18], buf[19]]) as u64,
        ),
        1 if to_read >= 32 => (
            u32::from_be_bytes([buf[20], buf[21], buf[22], buf[23]]),
            u64::from_be_bytes([
                buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30], buf[31],
            ]),
        ),
        _ => return None,
    };
    if ts == 0 {
        return None;
    }
    let unknown = (version == 0 && dur == u32::MAX as u64) || dur == u64::MAX;
    Some((ts, if unknown { 0 } else { dur }))
}

fn parse_tkhd<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    end: u64,
) -> Option<(bool, u16, u32, u32)> {
    let len = end.saturating_sub(start);
    if len < 84 || reader.seek(SeekFrom::Start(start)).is_err() {
        return None;
    }
    let mut buf = [0u8; 96];
    let to_read = len.min(buf.len() as u64) as usize;
    reader.read_exact(&mut buf[..to_read]).ok()?;
    let version = buf[0];
    let flags = ((buf[1] as u32) << 16) | ((buf[2] as u32) << 8) | (buf[3] as u32);
    let enabled = (flags & 0x01) != 0;
    let matrix_offset = match version {
        0 if to_read >= 84 => 40,
        1 if to_read >= 96 => 52,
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
    let w_fixed = u32::from_be_bytes([
        buf[dims_offset],
        buf[dims_offset + 1],
        buf[dims_offset + 2],
        buf[dims_offset + 3],
    ]);
    let h_fixed = u32::from_be_bytes([
        buf[dims_offset + 4],
        buf[dims_offset + 5],
        buf[dims_offset + 6],
        buf[dims_offset + 7],
    ]);
    Some((enabled, rotation_degrees, w_fixed >> 16, h_fixed >> 16))
}

fn parse_elst<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    end: u64,
    movie_timescale: u32,
) -> Option<EditListOffset> {
    let data = read_bounded_bytes(reader, start, end, 4_096)?;
    if data.len() < 8 {
        return None;
    }
    let version = data[0];
    let entry_count = u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as usize;
    if entry_count == 0 || entry_count > 2 {
        return None;
    }

    let mut entries = Vec::with_capacity(entry_count);
    let mut cursor = 8usize;
    for _ in 0..entry_count {
        if version == 0 {
            let e = data.get(cursor..cursor.checked_add(12)?)?;
            let seg_dur = u32::from_be_bytes([e[0], e[1], e[2], e[3]]) as u64;
            let media_time = i32::from_be_bytes([e[4], e[5], e[6], e[7]]) as i64;
            entries.push((seg_dur, media_time));
            cursor += 12;
        } else if version == 1 {
            let e = data.get(cursor..cursor.checked_add(20)?)?;
            let seg_dur = u64::from_be_bytes([e[0], e[1], e[2], e[3], e[4], e[5], e[6], e[7]]);
            let media_time =
                i64::from_be_bytes([e[8], e[9], e[10], e[11], e[12], e[13], e[14], e[15]]);
            entries.push((seg_dur, media_time));
            cursor += 20;
        } else {
            return None;
        }
    }

    match entries.as_slice() {
        [(_, media_time)] if *media_time >= 0 => Some(EditListOffset {
            empty_delay_us: 0,
            media_time_ticks: *media_time,
        }),
        [(empty_dur, -1), (_, media_time)] if *media_time >= 0 => {
            let delay_us = if movie_timescale > 0 {
                (((*empty_dur) as i128).saturating_mul(1_000_000) / (movie_timescale as i128))
                    .clamp(i64::MIN as i128, i64::MAX as i128) as i64
            } else {
                0
            };
            Some(EditListOffset {
                empty_delay_us: delay_us,
                media_time_ticks: *media_time,
            })
        }
        _ => None,
    }
}

fn read_mp4_descriptor_header(bytes: &[u8], mut idx: usize) -> Option<(u8, usize, usize)> {
    let tag = *bytes.get(idx)?;
    idx = idx.checked_add(1)?;
    let mut size = 0usize;
    for _ in 0..4 {
        let b = *bytes.get(idx)?;
        idx = idx.checked_add(1)?;
        size = (size.checked_shl(7))?.checked_add((b & 0x7F) as usize)?;
        if (b & 0x80) == 0 {
            return Some((tag, idx, size));
        }
    }
    None
}

fn parse_esds_audio_config(esds: &[u8]) -> Option<(u8, Vec<u8>)> {
    if esds.len() < 4 {
        return None;
    }
    let (es_tag, es_start, es_size) = read_mp4_descriptor_header(esds, 4)?;
    if es_tag != 0x03 {
        return None;
    }
    let es_end = es_start.checked_add(es_size)?.min(esds.len());
    let mut idx = es_start.checked_add(3)?;
    let flags = *esds.get(es_start.checked_add(2)?)?;
    if (flags & 0x80) != 0 {
        idx = idx.checked_add(2)?;
    }
    if (flags & 0x40) != 0 {
        let url_len = *esds.get(idx)? as usize;
        idx = idx.checked_add(1)?.checked_add(url_len)?;
    }
    if (flags & 0x20) != 0 {
        idx = idx.checked_add(2)?;
    }
    if idx >= es_end {
        return None;
    }
    let (dc_tag, dc_start, dc_size) = read_mp4_descriptor_header(esds, idx)?;
    if dc_tag != 0x04 {
        return None;
    }
    let dc_end = dc_start.checked_add(dc_size)?.min(es_end);
    let oti = *esds.get(dc_start)?;
    let dsi_cursor = dc_start.checked_add(13)?;
    let asc = if dsi_cursor < dc_end {
        if let Some((dsi_tag, dsi_start, dsi_size)) = read_mp4_descriptor_header(esds, dsi_cursor) {
            if dsi_tag == 0x05 {
                let dsi_end = dsi_start.checked_add(dsi_size)?.min(dc_end);
                esds.get(dsi_start..dsi_end).unwrap_or(&[]).to_vec()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    Some((oti, asc))
}

pub(crate) fn parse_aac_asc_rate_channels(asc: &[u8]) -> (Option<u32>, Option<u8>) {
    const RATES: [u32; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];
    if asc.len() < 2 {
        return (None, None);
    }
    let mut aot = (asc[0] >> 3) & 0x1F;
    let mut bit_pos = 5usize;
    if aot == 31 {
        if asc.len() < 3 {
            return (None, None);
        }
        aot = 32 + ((((asc[0] & 0x07) << 3) | (asc[1] >> 5)) & 0x3F);
        bit_pos = 11;
    }
    let _ = aot;

    let read_bits = |data: &[u8], pos: &mut usize, count: usize| -> Option<u32> {
        let mut val = 0u32;
        for _ in 0..count {
            let b = *data.get(*pos / 8)?;
            let bit = (b >> (7 - (*pos % 8))) & 1;
            val = (val << 1) | (bit as u32);
            *pos += 1;
        }
        Some(val)
    };

    let sf_idx = read_bits(asc, &mut bit_pos, 4).unwrap_or(15) as usize;
    let sample_rate = if sf_idx == 0x0F {
        read_bits(asc, &mut bit_pos, 24).filter(|&r| r > 0)
    } else {
        RATES.get(sf_idx).copied()
    };
    let ch_cfg = read_bits(asc, &mut bit_pos, 4).unwrap_or(0) as u8;
    let channels = match ch_cfg {
        1..=6 => Some(ch_cfg),
        7 => Some(8),
        _ => None,
    };
    (sample_rate, channels)
}

/// Converts ISO/IEC 14496 / ISOBMFF `dOps` payload (big-endian) into RFC 7845 `OpusHead` v1 (little-endian).
fn dops_to_opus_head(dops: &[u8]) -> Option<Vec<u8>> {
    if dops.len() < 11 {
        return None;
    }
    let version = dops[0];
    if version != 0 {
        return None;
    }
    let channels = dops[1];
    if channels == 0 {
        return None;
    }
    let pre_skip = u16::from_be_bytes([dops[2], dops[3]]);
    let input_sample_rate = u32::from_be_bytes([dops[4], dops[5], dops[6], dops[7]]);
    let output_gain = i16::from_be_bytes([dops[8], dops[9]]);
    let mapping_family = dops[10];

    let mut head = Vec::with_capacity(19 + dops.len().saturating_sub(11));
    head.extend_from_slice(b"OpusHead");
    head.push(1); // RFC 7845 version 1
    head.push(channels);
    head.extend_from_slice(&pre_skip.to_le_bytes());
    head.extend_from_slice(&input_sample_rate.to_le_bytes());
    head.extend_from_slice(&output_gain.to_le_bytes());
    head.push(mapping_family);
    if mapping_family != 0 {
        let rest = dops.get(11..)?;
        if rest.len() < 2usize.saturating_add(channels as usize) {
            return None;
        }
        head.extend_from_slice(rest);
    }
    Some(head)
}

fn format_fourcc(fourcc: &[u8; 4]) -> String {
    if fourcc.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        std::str::from_utf8(fourcc)
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "unknown".to_string())
    } else {
        format!(
            "0x{:02X}{:02X}{:02X}{:02X}",
            fourcc[0], fourcc[1], fourcc[2], fourcc[3]
        )
    }
}

struct TrackHint {
    kind: TrackKind,
    tkhd_w: u32,
    tkhd_h: u32,
    rotation_degrees: u16,
    timescale: u32,
}

#[derive(Default)]
struct AudioStsdConfigs {
    esds: Option<Vec<u8>>,
    dops: Option<Vec<u8>>,
    alac: Option<Vec<u8>>,
    dfla: Option<Vec<u8>>,
}

fn parse_video_stsd<R: Read + Seek + ?Sized>(
    format: VideoFormat,
    reader: &mut R,
    start: u64,
    end: u64,
    boxes_seen: &mut usize,
    hint: &TrackHint,
) -> ToolkitResult<VideoTrackConfig> {
    let TrackHint {
        tkhd_w,
        tkhd_h,
        rotation_degrees,
        timescale,
        ..
    } = *hint;
    let entries_start = start.saturating_add(8);
    if entries_start >= end {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: "Truncated video stsd box.".to_string(),
        });
    }
    reader.seek(SeekFrom::Start(entries_start))?;
    let entry = read_box_header(reader, end, boxes_seen).ok_or_else(|| {
        ToolkitError::MalformedVideo {
            format,
            reason: "Missing video sample description entry.".to_string(),
        }
    })?;
    let entry_len = entry.box_end.saturating_sub(entry.payload_start);
    if entry_len < 78 {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: "VisualSampleEntry is shorter than 78 bytes.".to_string(),
        });
    }

    let mut fixed = [0u8; 78];
    reader.seek(SeekFrom::Start(entry.payload_start))?;
    reader.read_exact(&mut fixed)?;
    let mut coded_width = u16::from_be_bytes([fixed[24], fixed[25]]) as u32;
    let mut coded_height = u16::from_be_bytes([fixed[26], fixed[27]]) as u32;

    let codec = match &entry.box_type {
        b"avc1" | b"avc3" => VideoCodecId::H264,
        b"hvc1" | b"hev1" => VideoCodecId::Hevc,
        b"vp09" => VideoCodecId::Vp9,
        b"vp08" => VideoCodecId::Vp8,
        b"av01" => VideoCodecId::Av1,
        b"jpeg" | b"mjpa" | b"mjpb" | b"MJPG" => VideoCodecId::Mjpeg,
        b"raw " | b"yuv2" => VideoCodecId::RawVideo,
        b"encv" | b"drmi" => {
            return Err(ToolkitError::UnsupportedVideoCodec {
                format,
                codec: "Encrypted (DRM/CENC)".to_string(),
            });
        }
        other => {
            return Err(ToolkitError::UnsupportedVideoCodec {
                format,
                codec: format_fourcc(other),
            });
        }
    };

    let mut codec_config = Vec::new();
    let children_start = entry.payload_start.saturating_add(78);
    if children_start < entry.box_end && reader.seek(SeekFrom::Start(children_start)).is_ok() {
        while let Some(child) = read_box_header(reader, entry.box_end, boxes_seen) {
            let want = matches!(
                (&codec, &child.box_type),
                (VideoCodecId::H264, b"avcC")
                    | (VideoCodecId::Hevc, b"hvcC")
                    | (VideoCodecId::Vp9, b"vpcC")
                    | (VideoCodecId::Av1, b"av1C")
            );
            if want && codec_config.is_empty() {
                if let Some(payload) = read_bounded_bytes(
                    reader,
                    child.payload_start,
                    child.box_end,
                    MAX_CODEC_CONFIG_BYTES,
                ) {
                    codec_config = payload;
                }
            }
            if reader.seek(SeekFrom::Start(child.box_end)).is_err() {
                break;
            }
        }
    }

    let mut fps = None;
    if codec == VideoCodecId::H264 && !codec_config.is_empty() {
        if let Some(avcc) = AvccConfig::parse(&codec_config) {
            if let Some(sps) = avcc.first_sps_info() {
                if coded_width == 0 || coded_height == 0 {
                    coded_width = sps.width;
                    coded_height = sps.height;
                }
                fps = sps.fps;
            }
        }
    }

    if coded_width == 0 {
        coded_width = tkhd_w;
    }
    if coded_height == 0 {
        coded_height = tkhd_h;
    }

    Ok(VideoTrackConfig {
        codec,
        coded_width,
        coded_height,
        rotation_degrees,
        fps,
        timescale: timescale.max(1),
        codec_config,
    })
}

fn parse_audio_stsd_children<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    end: u64,
    boxes_seen: &mut usize,
    out: &mut AudioStsdConfigs,
    depth: usize,
) {
    if depth > 2 || start >= end || reader.seek(SeekFrom::Start(start)).is_err() {
        return;
    }
    while let Some(child) = read_box_header(reader, end, boxes_seen) {
        match &child.box_type {
            b"esds" if out.esds.is_none() => {
                out.esds = read_bounded_bytes(
                    reader,
                    child.payload_start,
                    child.box_end,
                    MAX_CODEC_CONFIG_BYTES,
                );
            }
            b"dOps" if out.dops.is_none() => {
                out.dops = read_bounded_bytes(
                    reader,
                    child.payload_start,
                    child.box_end,
                    MAX_CODEC_CONFIG_BYTES,
                );
            }
            b"alac" if out.alac.is_none() => {
                out.alac = read_bounded_bytes(
                    reader,
                    child.payload_start,
                    child.box_end,
                    MAX_CODEC_CONFIG_BYTES,
                );
            }
            b"dfLa" if out.dfla.is_none() => {
                out.dfla = read_bounded_bytes(
                    reader,
                    child.payload_start,
                    child.box_end,
                    MAX_CODEC_CONFIG_BYTES,
                );
            }
            b"wave" => {
                parse_audio_stsd_children(
                    reader,
                    child.payload_start,
                    child.box_end,
                    boxes_seen,
                    out,
                    depth + 1,
                );
            }
            _ => {}
        }
        if reader.seek(SeekFrom::Start(child.box_end)).is_err() {
            break;
        }
    }
}

fn parse_audio_stsd<R: Read + Seek + ?Sized>(
    reader: &mut R,
    start: u64,
    end: u64,
    boxes_seen: &mut usize,
    mdhd_timescale: u32,
) -> Option<AudioTrackConfig> {
    let entries_start = start.saturating_add(8);
    if entries_start >= end || reader.seek(SeekFrom::Start(entries_start)).is_err() {
        return None;
    }
    let entry = read_box_header(reader, end, boxes_seen)?;
    let entry_len = entry.box_end.saturating_sub(entry.payload_start);
    if entry_len < 28 || reader.seek(SeekFrom::Start(entry.payload_start)).is_err() {
        return None;
    }
    let mut header = [0u8; 64];
    let to_read = entry_len.min(header.len() as u64) as usize;
    reader.read_exact(&mut header[..to_read]).ok()?;

    let version = u16::from_be_bytes([header[8], header[9]]);
    let (fixed_len, mut channels, mut bits_per_sample, mut sample_rate_hz, lpcm_flags) =
        match version {
            0 => (
                28u64,
                u16::from_be_bytes([header[16], header[17]]).min(u8::MAX as u16) as u8,
                u8::try_from(u16::from_be_bytes([header[18], header[19]]))
                    .ok()
                    .filter(|&b| b > 0),
                u32::from_be_bytes([header[24], header[25], header[26], header[27]]) >> 16,
                0u32,
            ),
            1 if to_read >= 44 => (
                44u64,
                u16::from_be_bytes([header[16], header[17]]).min(u8::MAX as u16) as u8,
                u8::try_from(u16::from_be_bytes([header[18], header[19]]))
                    .ok()
                    .filter(|&b| b > 0),
                u32::from_be_bytes([header[24], header[25], header[26], header[27]]) >> 16,
                0u32,
            ),
            2 if to_read >= 64 => {
                let sr_f64 = f64::from_be_bytes([
                    header[32], header[33], header[34], header[35], header[36], header[37],
                    header[38], header[39],
                ]);
                let ch = u32::from_be_bytes([header[40], header[41], header[42], header[43]]);
                let bits = u32::from_be_bytes([header[48], header[49], header[50], header[51]]);
                let flags = u32::from_be_bytes([header[52], header[53], header[54], header[55]]);
                (
                    64u64,
                    ch.min(u8::MAX as u32) as u8,
                    u8::try_from(bits).ok().filter(|&b| b > 0),
                    if sr_f64.is_finite() && sr_f64 > 0.0 && sr_f64 <= u32::MAX as f64 {
                        sr_f64.round() as u32
                    } else {
                        0
                    },
                    flags,
                )
            }
            _ => return None,
        };

    let mut audio_cfgs = AudioStsdConfigs::default();
    parse_audio_stsd_children(
        reader,
        entry.payload_start.saturating_add(fixed_len),
        entry.box_end,
        boxes_seen,
        &mut audio_cfgs,
        0,
    );

    let mut codec_config = Vec::new();
    let codec = match &entry.box_type {
        b"mp4a" => {
            if let Some(esds) = audio_cfgs.esds.as_deref() {
                if let Some((oti, asc)) = parse_esds_audio_config(esds) {
                    if oti == 0x6B || oti == 0x69 {
                        AudioCodecSummary::Mp3
                    } else {
                        let (asc_sr, asc_ch) = parse_aac_asc_rate_channels(&asc);
                        if sample_rate_hz == 0 || sample_rate_hz == u16::MAX as u32 {
                            if let Some(sr) = asc_sr {
                                sample_rate_hz = sr;
                            }
                        }
                        if channels == 0 {
                            if let Some(ch) = asc_ch {
                                channels = ch;
                            }
                        }
                        codec_config = asc;
                        AudioCodecSummary::Aac
                    }
                } else {
                    AudioCodecSummary::Aac
                }
            } else {
                AudioCodecSummary::Aac
            }
        }
        b"Opus" => {
            sample_rate_hz = OPUS_SAMPLE_RATE_HZ;
            if let Some(dops) = audio_cfgs.dops.as_deref() {
                if let Some(opus_head) = dops_to_opus_head(dops) {
                    if channels == 0 {
                        channels = opus_head[9];
                    }
                    codec_config = opus_head;
                }
            }
            AudioCodecSummary::Opus
        }
        b"alac" => {
            if let Some(alac) = audio_cfgs.alac {
                codec_config = alac;
            }
            AudioCodecSummary::Alac
        }
        b"fLaC" => {
            if let Some(dfla) = audio_cfgs.dfla {
                codec_config = dfla;
            }
            AudioCodecSummary::Flac
        }
        b".mp3" | b"ms\x00\x55" => AudioCodecSummary::Mp3,
        b"sowt" => {
            bits_per_sample = Some(bits_per_sample.unwrap_or(16).max(16));
            codec_config = b"sowt".to_vec();
            AudioCodecSummary::Pcm
        }
        b"twos" => {
            bits_per_sample = Some(bits_per_sample.unwrap_or(16).max(16));
            codec_config = b"twos".to_vec();
            AudioCodecSummary::Pcm
        }
        b"raw " => {
            bits_per_sample = Some(8);
            codec_config = b"u8  ".to_vec();
            AudioCodecSummary::Pcm
        }
        b"in24" => {
            bits_per_sample = Some(24);
            codec_config = b"s24b".to_vec();
            AudioCodecSummary::Pcm
        }
        b"in32" => {
            bits_per_sample = Some(32);
            codec_config = b"s32b".to_vec();
            AudioCodecSummary::Pcm
        }
        b"fl32" => {
            bits_per_sample = Some(32);
            codec_config = b"fl3b".to_vec();
            AudioCodecSummary::Pcm
        }
        b"fl64" => {
            bits_per_sample = Some(64);
            codec_config = b"fl6b".to_vec();
            AudioCodecSummary::Pcm
        }
        b"lpcm" => {
            let is_float = (lpcm_flags & 0x01) != 0;
            let is_be = (lpcm_flags & 0x02) != 0;
            let bits = bits_per_sample.unwrap_or(16);
            bits_per_sample = Some(bits);
            let tag: &[u8; 4] = match (is_float, is_be, bits) {
                (true, false, 64) => b"fl64",
                (true, true, 64) => b"fl6b",
                (true, false, _) => b"fl32",
                (true, true, _) => b"fl3b",
                (false, _, 8) => b"u8  ",
                (false, false, 24) => b"s24l",
                (false, true, 24) => b"s24b",
                (false, false, 32) => b"s32l",
                (false, true, 32) => b"s32b",
                (false, true, _) => b"twos",
                _ => b"sowt",
            };
            codec_config = tag.to_vec();
            AudioCodecSummary::Pcm
        }
        other => AudioCodecSummary::Other(format_fourcc(other)),
    };

    if sample_rate_hz == 0 {
        sample_rate_hz = mdhd_timescale.max(1);
    }
    if channels == 0 {
        channels = 2;
    }

    Some(AudioTrackConfig {
        codec,
        sample_rate_hz,
        channels,
        bits_per_sample,
        codec_config,
    })
}

fn read_table_header<R: Read + Seek + ?Sized>(
    format: VideoFormat,
    reader: &mut R,
    start: u64,
    end: u64,
    entry_bytes: u64,
    box_name: &str,
) -> ToolkitResult<(u8, usize, u64)> {
    let len = end.saturating_sub(start);
    if len < 8 {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: format!("Truncated {box_name} box."),
        });
    }
    reader.seek(SeekFrom::Start(start))?;
    let mut hdr = [0u8; 8];
    reader.read_exact(&mut hdr)?;
    let version = hdr[0];
    let count = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
    if count > MAX_TABLE_ENTRIES as u64 {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: format!("{box_name} entry count ({count}) exceeds safety limit."),
        });
    }
    let avail = len - 8;
    let needed = count.checked_mul(entry_bytes).ok_or_else(|| {
        ToolkitError::MalformedVideo {
            format,
            reason: format!("{box_name} size overflow."),
        }
    })?;
    if needed > avail {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: format!("{box_name} declares more entries than box payload holds."),
        });
    }
    Ok((version, count as usize, start + 8))
}

fn parse_stts<R: Read + Seek + ?Sized>(
    format: VideoFormat,
    reader: &mut R,
    start: u64,
    end: u64,
) -> ToolkitResult<Vec<(u32, u32)>> {
    let (_, count, data_start) = read_table_header(format, reader, start, end, 8, "stts")?;
    reader.seek(SeekFrom::Start(data_start))?;
    let mut entries = Vec::with_capacity(count);
    let mut buf = [0u8; 8];
    for _ in 0..count {
        reader.read_exact(&mut buf)?;
        let n = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let delta = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        if n > 0 {
            entries.push((n, delta));
        }
    }
    Ok(entries)
}

fn parse_ctts<R: Read + Seek + ?Sized>(
    format: VideoFormat,
    reader: &mut R,
    start: u64,
    end: u64,
) -> ToolkitResult<Vec<(u32, i64)>> {
    let (version, count, data_start) = read_table_header(format, reader, start, end, 8, "ctts")?;
    reader.seek(SeekFrom::Start(data_start))?;
    let mut entries = Vec::with_capacity(count);
    let mut buf = [0u8; 8];
    for _ in 0..count {
        reader.read_exact(&mut buf)?;
        let n = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let raw = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let offset = if version == 1 || raw > i32::MAX as u32 {
            // Version 1 is signed i32; legacy encoders also occasionally encode negative offsets in v0.
            (raw as i32) as i64
        } else {
            raw as i64
        };
        if n > 0 {
            entries.push((n, offset));
        }
    }
    Ok(entries)
}

fn parse_stss<R: Read + Seek + ?Sized>(
    format: VideoFormat,
    reader: &mut R,
    start: u64,
    end: u64,
) -> ToolkitResult<Vec<u32>> {
    let (_, count, data_start) = read_table_header(format, reader, start, end, 4, "stss")?;
    reader.seek(SeekFrom::Start(data_start))?;
    let mut entries = Vec::with_capacity(count);
    let mut buf = [0u8; 4];
    for _ in 0..count {
        reader.read_exact(&mut buf)?;
        entries.push(u32::from_be_bytes(buf));
    }
    Ok(entries)
}

fn parse_stsc<R: Read + Seek + ?Sized>(
    format: VideoFormat,
    reader: &mut R,
    start: u64,
    end: u64,
) -> ToolkitResult<Vec<(u32, u32)>> {
    let (_, count, data_start) = read_table_header(format, reader, start, end, 12, "stsc")?;
    reader.seek(SeekFrom::Start(data_start))?;
    let mut entries = Vec::with_capacity(count);
    let mut buf = [0u8; 12];
    for _ in 0..count {
        reader.read_exact(&mut buf)?;
        let first_chunk = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let samples_per_chunk = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        if first_chunk > 0 && samples_per_chunk > 0 {
            entries.push((first_chunk, samples_per_chunk));
        }
    }
    Ok(entries)
}

fn parse_stsz<R: Read + Seek + ?Sized>(
    format: VideoFormat,
    reader: &mut R,
    start: u64,
    end: u64,
    stream_end: u64,
) -> ToolkitResult<(u32, Vec<u32>, u64)> {
    let len = end.saturating_sub(start);
    if len < 12 {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: "Truncated stsz box.".to_string(),
        });
    }
    reader.seek(SeekFrom::Start(start))?;
    let mut hdr = [0u8; 12];
    reader.read_exact(&mut hdr)?;
    let uniform_size = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    let count = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as u64;
    if uniform_size > 0 {
        if uniform_size as usize > MAX_PACKET_BYTES
            || (uniform_size as u128).saturating_mul(count as u128) > stream_end as u128
        {
            return Err(ToolkitError::MalformedVideo {
                format,
                reason: "Uniform stsz sample size/count exceeds container size.".to_string(),
            });
        }
        return Ok((uniform_size, Vec::new(), count));
    }
    if count > MAX_TABLE_ENTRIES as u64 {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: format!("stsz entry count ({count}) exceeds safety limit."),
        });
    }
    let avail = len - 12;
    let needed = count.checked_mul(4).ok_or_else(|| ToolkitError::MalformedVideo {
        format,
        reason: "stsz size overflow.".to_string(),
    })?;
    if needed > avail {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: "stsz declares more samples than box payload holds.".to_string(),
        });
    }
    let mut sizes = Vec::with_capacity(count as usize);
    let mut buf = [0u8; 4];
    for _ in 0..count {
        reader.read_exact(&mut buf)?;
        sizes.push(u32::from_be_bytes(buf));
    }
    Ok((0, sizes, count))
}

fn parse_stz2<R: Read + Seek + ?Sized>(
    format: VideoFormat,
    reader: &mut R,
    start: u64,
    end: u64,
) -> ToolkitResult<(u32, Vec<u32>, u64)> {
    let len = end.saturating_sub(start);
    if len < 12 {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: "Truncated stz2 box.".to_string(),
        });
    }
    reader.seek(SeekFrom::Start(start))?;
    let mut hdr = [0u8; 12];
    reader.read_exact(&mut hdr)?;
    let field_size = hdr[7];
    let count = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as u64;
    if !matches!(field_size, 4 | 8 | 16) {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: format!("Unsupported stz2 field_size: {field_size}."),
        });
    }
    if count > MAX_TABLE_ENTRIES as u64 {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: format!("stz2 entry count ({count}) exceeds safety limit."),
        });
    }
    let needed = match field_size {
        4 => count.div_ceil(2),
        8 => count,
        16 => count.saturating_mul(2),
        _ => 0,
    };
    if needed > len - 12 {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: "stz2 declares more samples than box payload holds.".to_string(),
        });
    }
    let mut raw = vec![0u8; needed as usize];
    reader.read_exact(&mut raw)?;
    let mut sizes = Vec::with_capacity(count as usize);
    match field_size {
        4 => {
            for i in 0..(count as usize) {
                let byte = raw[i / 2];
                let nibble = if i % 2 == 0 { byte >> 4 } else { byte & 0x0F };
                sizes.push(nibble as u32);
            }
        }
        8 => {
            for &b in &raw {
                sizes.push(b as u32);
            }
        }
        16 => {
            for pair in raw.as_chunks::<2>().0 {
                sizes.push(u16::from_be_bytes(*pair) as u32);
            }
        }
        _ => {}
    }
    Ok((0, sizes, count))
}

fn parse_stco<R: Read + Seek + ?Sized>(
    format: VideoFormat,
    reader: &mut R,
    start: u64,
    end: u64,
) -> ToolkitResult<Vec<u64>> {
    let (_, count, data_start) = read_table_header(format, reader, start, end, 4, "stco")?;
    reader.seek(SeekFrom::Start(data_start))?;
    let mut offsets = Vec::with_capacity(count);
    let mut buf = [0u8; 4];
    for _ in 0..count {
        reader.read_exact(&mut buf)?;
        offsets.push(u32::from_be_bytes(buf) as u64);
    }
    Ok(offsets)
}

fn parse_co64<R: Read + Seek + ?Sized>(
    format: VideoFormat,
    reader: &mut R,
    start: u64,
    end: u64,
) -> ToolkitResult<Vec<u64>> {
    let (_, count, data_start) = read_table_header(format, reader, start, end, 8, "co64")?;
    reader.seek(SeekFrom::Start(data_start))?;
    let mut offsets = Vec::with_capacity(count);
    let mut buf = [0u8; 8];
    for _ in 0..count {
        reader.read_exact(&mut buf)?;
        offsets.push(u64::from_be_bytes(buf));
    }
    Ok(offsets)
}

fn parse_stbl<R: Read + Seek + ?Sized>(
    format: VideoFormat,
    reader: &mut R,
    start: u64,
    end: u64,
    stream_end: u64,
    boxes_seen: &mut usize,
    hint: &TrackHint,
) -> ToolkitResult<(Option<VideoTrackConfig>, Option<AudioTrackConfig>, SampleTable)> {
    let mut video_cfg = None;
    let mut audio_cfg = None;
    let mut stts = Vec::new();
    let mut ctts = Vec::new();
    let mut stss = None;
    let mut stsc = Vec::new();
    let mut uniform_size = 0u32;
    let mut sample_sizes = Vec::new();
    let mut sample_count = 0u64;
    let mut chunk_offsets = Vec::new();

    reader.seek(SeekFrom::Start(start))?;
    while let Some(child) = read_box_header(reader, end, boxes_seen) {
        match &child.box_type {
            b"stsd" => match hint.kind {
                TrackKind::Video => {
                    video_cfg = Some(parse_video_stsd(
                        format,
                        reader,
                        child.payload_start,
                        child.box_end,
                        boxes_seen,
                        hint,
                    )?);
                }
                TrackKind::Audio => {
                    audio_cfg = parse_audio_stsd(
                        reader,
                        child.payload_start,
                        child.box_end,
                        boxes_seen,
                        hint.timescale,
                    );
                }
            },
            b"stts" => stts = parse_stts(format, reader, child.payload_start, child.box_end)?,
            b"ctts" => ctts = parse_ctts(format, reader, child.payload_start, child.box_end)?,
            b"stss" => stss = Some(parse_stss(format, reader, child.payload_start, child.box_end)?),
            b"stsc" => stsc = parse_stsc(format, reader, child.payload_start, child.box_end)?,
            b"stsz" => {
                let (u, s, c) =
                    parse_stsz(format, reader, child.payload_start, child.box_end, stream_end)?;
                uniform_size = u;
                sample_sizes = s;
                sample_count = c;
            }
            b"stz2" => {
                let (u, s, c) = parse_stz2(format, reader, child.payload_start, child.box_end)?;
                uniform_size = u;
                sample_sizes = s;
                sample_count = c;
            }
            b"stco" => {
                chunk_offsets = parse_stco(format, reader, child.payload_start, child.box_end)?;
            }
            b"co64" => {
                chunk_offsets = parse_co64(format, reader, child.payload_start, child.box_end)?;
            }
            _ => {}
        }
        if reader.seek(SeekFrom::Start(child.box_end)).is_err() {
            break;
        }
    }

    Ok((
        video_cfg,
        audio_cfg,
        SampleTable {
            stts,
            ctts,
            stss,
            stsc,
            uniform_sample_size: uniform_size,
            sample_sizes,
            sample_count,
            chunk_offsets,
        },
    ))
}

fn parse_trak<R: Read + Seek + ?Sized>(
    format: VideoFormat,
    reader: &mut R,
    start: u64,
    end: u64,
    stream_end: u64,
    boxes_seen: &mut usize,
    movie_timescale: u32,
) -> ToolkitResult<Option<ParsedTrack>> {
    let mut enabled = true;
    let mut rotation_degrees = 0u16;
    let mut tkhd_w = 0u32;
    let mut tkhd_h = 0u32;
    let mut edit_offset = EditListOffset::default();
    let mut mdhd_timescale = 0u32;
    let mut mdhd_duration = 0u64;
    let mut kind: Option<TrackKind> = None;
    let mut stbl_span: Option<(u64, u64)> = None;

    reader.seek(SeekFrom::Start(start))?;
    while let Some(child) = read_box_header(reader, end, boxes_seen) {
        match &child.box_type {
            b"tkhd" => {
                if let Some((en, rot, w, h)) = parse_tkhd(reader, child.payload_start, child.box_end)
                {
                    enabled = en;
                    rotation_degrees = rot;
                    tkhd_w = w;
                    tkhd_h = h;
                }
            }
            b"edts" if reader.seek(SeekFrom::Start(child.payload_start)).is_ok() => {
                while let Some(ec) = read_box_header(reader, child.box_end, boxes_seen) {
                    if &ec.box_type == b"elst" {
                        if let Some(off) =
                            parse_elst(reader, ec.payload_start, ec.box_end, movie_timescale)
                        {
                            edit_offset = off;
                        }
                    }
                    if reader.seek(SeekFrom::Start(ec.box_end)).is_err() {
                        break;
                    }
                }
            }
            b"mdia" if reader.seek(SeekFrom::Start(child.payload_start)).is_ok() => {
                while let Some(mc) = read_box_header(reader, child.box_end, boxes_seen) {
                    match &mc.box_type {
                        b"mdhd" => {
                            if let Some((ts, dur)) =
                                parse_mvhd_timing(reader, mc.payload_start, mc.box_end)
                            {
                                mdhd_timescale = ts;
                                mdhd_duration = dur;
                            }
                        }
                        b"hdlr" => {
                            if mc.box_end.saturating_sub(mc.payload_start) >= 12
                                && reader.seek(SeekFrom::Start(mc.payload_start)).is_ok()
                            {
                                let mut hdlr = [0u8; 12];
                                if reader.read_exact(&mut hdlr).is_ok() {
                                    match &hdlr[8..12] {
                                        b"vide" => kind = Some(TrackKind::Video),
                                        b"soun" => kind = Some(TrackKind::Audio),
                                        _ => {}
                                    }
                                }
                            }
                        }
                        b"minf" if reader.seek(SeekFrom::Start(mc.payload_start)).is_ok() => {
                            while let Some(minf_c) =
                                read_box_header(reader, mc.box_end, boxes_seen)
                            {
                                if &minf_c.box_type == b"stbl" {
                                    stbl_span = Some((minf_c.payload_start, minf_c.box_end));
                                }
                                if reader.seek(SeekFrom::Start(minf_c.box_end)).is_err() {
                                    break;
                                }
                            }
                        }
                        _ => {}
                    }
                    if reader.seek(SeekFrom::Start(mc.box_end)).is_err() {
                        break;
                    }
                }
            }
            _ => {}
        }
        if reader.seek(SeekFrom::Start(child.box_end)).is_err() {
            break;
        }
    }

    let (Some(track_kind), Some((stbl_start, stbl_end))) = (kind, stbl_span) else {
        return Ok(None);
    };
    let timescale = mdhd_timescale.max(1);
    let hint = TrackHint {
        kind: track_kind,
        tkhd_w,
        tkhd_h,
        rotation_degrees,
        timescale,
    };
    let (mut video_config, audio_config, table) = parse_stbl(
        format,
        reader,
        stbl_start,
        stbl_end,
        stream_end,
        boxes_seen,
        &hint,
    )?;

    if let Some(ref mut vcfg) = video_config {
        if vcfg.fps.is_none() && table.sample_count > 0 {
            let total_ticks: u128 = table
                .stts
                .iter()
                .map(|&(n, d)| (n as u128).saturating_mul(d as u128))
                .sum();
            if total_ticks > 0 {
                let fps = (table.sample_count as f64) * (timescale as f64) / (total_ticks as f64);
                if fps.is_finite() && fps > 0.0 && fps <= 240.0 {
                    vcfg.fps = Some(fps);
                }
            }
        }
    }

    Ok(Some(ParsedTrack {
        enabled,
        kind: track_kind,
        timescale,
        duration_ticks: mdhd_duration,
        edit_offset,
        video_config,
        audio_config,
        table: Some(table),
    }))
}

type SampleDescriptor = (u64, u32, i64, i64, Option<u64>, bool);

#[derive(Debug, Clone)]
struct SampleCursor {
    kind: TrackKind,
    timescale: u32,
    edit_offset: EditListOffset,
    table: Arc<SampleTable>,
    pcm_frame_bytes: Option<u32>,
    sample_idx: u64,
    // stts state
    stts_idx: usize,
    stts_in_run: u32,
    dts_ticks: u64,
    // ctts state
    ctts_idx: usize,
    ctts_in_run: u32,
    // stss state
    stss_idx: usize,
    // stsc / chunk state
    stsc_idx: usize,
    chunk_idx: usize,
    sample_in_chunk: u32,
    offset_in_chunk: u64,
}

impl SampleCursor {
    fn new(track: ParsedTrack) -> Option<Self> {
        let table = track.table?;
        if table.is_empty() {
            return None;
        }
        let pcm_frame_bytes = match track.audio_config.as_ref() {
            Some(ac)
                if ac.codec == AudioCodecSummary::Pcm
                    && table.uniform_sample_size > 0
                    && ac.channels > 0 =>
            {
                Some(table.uniform_sample_size)
            }
            _ => None,
        };
        Some(Self {
            kind: track.kind,
            timescale: track.timescale.max(1),
            edit_offset: track.edit_offset,
            table: Arc::new(table),
            pcm_frame_bytes,
            sample_idx: 0,
            stts_idx: 0,
            stts_in_run: 0,
            dts_ticks: 0,
            ctts_idx: 0,
            ctts_in_run: 0,
            stss_idx: 0,
            stsc_idx: 0,
            chunk_idx: 0,
            sample_in_chunk: 0,
            offset_in_chunk: 0,
        })
    }

    fn is_done(&self) -> bool {
        self.sample_idx >= self.table.sample_count
            || self.chunk_idx >= self.table.chunk_offsets.len()
    }

    fn reset(&mut self) {
        self.sample_idx = 0;
        self.stts_idx = 0;
        self.stts_in_run = 0;
        self.dts_ticks = 0;
        self.ctts_idx = 0;
        self.ctts_in_run = 0;
        self.stss_idx = 0;
        self.stsc_idx = 0;
        self.chunk_idx = 0;
        self.sample_in_chunk = 0;
        self.offset_in_chunk = 0;
    }

    fn seek_to_keyframe(
        &mut self,
        format: VideoFormat,
        target_us: i64,
        cancel: &crate::engines::CancellationToken,
    ) -> ToolkitResult<()> {
        let mut probe = self.clone();
        probe.reset();
        let mut best: Option<SampleCursor> = None;
        let mut iter = 0usize;
        while !probe.is_done() {
            if iter.is_multiple_of(4_096) {
                cancel.check()?;
            }
            iter = iter.wrapping_add(1);
            let snapshot = probe.clone();
            let Some((_, _, pts_us, _, _, is_keyframe)) = probe.next_descriptor(format)? else {
                break;
            };
            if is_keyframe {
                if pts_us <= target_us {
                    best = Some(snapshot);
                } else if best.is_some() {
                    break;
                }
            }
        }
        if let Some(cursor) = best {
            *self = cursor;
        } else {
            self.reset();
        }
        Ok(())
    }

    fn seek_to_dts(
        &mut self,
        format: VideoFormat,
        target_dts_us: i64,
        cancel: &crate::engines::CancellationToken,
    ) -> ToolkitResult<()> {
        let mut probe = self.clone();
        probe.reset();
        let mut best = probe.clone();
        let mut iter = 0usize;
        while !probe.is_done() {
            if iter.is_multiple_of(4_096) {
                cancel.check()?;
            }
            iter = iter.wrapping_add(1);
            let snapshot = probe.clone();
            let Some((_, _, _, dts_us, _, _)) = probe.next_descriptor(format)? else {
                break;
            };
            if dts_us <= target_dts_us {
                best = snapshot;
            } else {
                break;
            }
        }
        *self = best;
        Ok(())
    }

    fn ticks_to_us(&self, ticks: i128) -> i64 {
        let ts = self.timescale.max(1) as i128;
        ticks
            .saturating_mul(1_000_000)
            .div_euclid(ts)
            .clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }

    fn peek_dts_us(&self) -> Option<i64> {
        if self.is_done() {
            return None;
        }
        let shifted = (self.dts_ticks as i128) - (self.edit_offset.media_time_ticks as i128);
        Some(self.ticks_to_us(shifted).saturating_add(self.edit_offset.empty_delay_us))
    }

    fn current_samples_per_chunk(&self) -> u32 {
        let chunk_1based = (self.chunk_idx as u32).saturating_add(1);
        let mut idx = self.stsc_idx;
        while idx + 1 < self.table.stsc.len() && self.table.stsc[idx + 1].0 <= chunk_1based {
            idx += 1;
        }
        self.table
            .stsc
            .get(idx)
            .map(|e| e.1)
            .unwrap_or(1)
            .max(1)
    }

    fn current_stts_delta(&self) -> u32 {
        self.table
            .stts
            .get(self.stts_idx)
            .map(|e| e.1)
            .unwrap_or(1)
    }

    fn current_ctts_offset(&self) -> i64 {
        self.table
            .ctts
            .get(self.ctts_idx)
            .map(|e| e.1)
            .unwrap_or(0)
    }

    fn current_is_keyframe(&mut self) -> bool {
        let Some(ref stss) = self.table.stss else {
            return true;
        };
        let sample_1based = (self.sample_idx as u32).saturating_add(1);
        while self.stss_idx < stss.len() && stss[self.stss_idx] < sample_1based {
            self.stss_idx += 1;
        }
        stss.get(self.stss_idx) == Some(&sample_1based)
    }

    fn advance_stts_one(&mut self) {
        if let Some(&(run_len, delta)) = self.table.stts.get(self.stts_idx) {
            self.dts_ticks = self.dts_ticks.saturating_add(delta as u64);
            self.stts_in_run += 1;
            if self.stts_in_run >= run_len {
                self.stts_idx += 1;
                self.stts_in_run = 0;
            }
        }
    }

    fn advance_ctts_one(&mut self) {
        if let Some(&(run_len, _)) = self.table.ctts.get(self.ctts_idx) {
            self.ctts_in_run += 1;
            if self.ctts_in_run >= run_len {
                self.ctts_idx += 1;
                self.ctts_in_run = 0;
            }
        }
    }

    fn next_descriptor(&mut self, format: VideoFormat) -> ToolkitResult<Option<SampleDescriptor>> {
        if self.is_done() {
            return Ok(None);
        }

        let spc = self.current_samples_per_chunk();
        let Some(chunk_base) = self.table.chunk_offsets.get(self.chunk_idx) else {
            return Ok(None);
        };
        let file_offset = chunk_base.checked_add(self.offset_in_chunk).ok_or_else(|| {
            ToolkitError::MalformedVideo {
                format,
                reason: "Sample chunk offset overflow.".to_string(),
            }
        })?;

        // Batch uniform-size PCM samples within the same chunk for streaming efficiency.
        let batch_count = if self.pcm_frame_bytes.is_some() {
            let rem_in_chunk = spc.saturating_sub(self.sample_in_chunk);
            let rem_total = self.table.sample_count.saturating_sub(self.sample_idx);
            let stts_rem = self
                .table
                .stts
                .get(self.stts_idx)
                .map(|&(run, _)| run.saturating_sub(self.stts_in_run))
                .unwrap_or(1);
            let max_by_bytes = (MAX_PACKET_BYTES as u32)
                .checked_div(self.table.uniform_sample_size)
                .unwrap_or(1)
                .max(1);
            rem_in_chunk
                .min(rem_total.min(u32::MAX as u64) as u32)
                .min(stts_rem)
                .min(max_by_bytes)
                .clamp(1, MAX_PCM_BATCH_FRAMES)
        } else {
            1
        };

        let sample_size = if self.table.uniform_sample_size > 0 {
            self.table
                .uniform_sample_size
                .checked_mul(batch_count)
                .ok_or_else(|| ToolkitError::MalformedVideo {
                    format,
                    reason: "Uniform PCM sample batch size overflow.".to_string(),
                })?
        } else {
            match self.table.sample_sizes.get(self.sample_idx as usize) {
                Some(&sz) => sz,
                None => return Ok(None),
            }
        };

        let dts_ticks = self.dts_ticks as i128 - self.edit_offset.media_time_ticks as i128;
        let cts_ticks = if self.table.ctts.is_empty() {
            0i128
        } else {
            self.current_ctts_offset() as i128
        };
        let dts_us = self
            .ticks_to_us(dts_ticks)
            .saturating_add(self.edit_offset.empty_delay_us);
        let pts_us = self
            .ticks_to_us(dts_ticks.saturating_add(cts_ticks))
            .saturating_add(self.edit_offset.empty_delay_us);
        let delta_ticks = (self.current_stts_delta() as u64).saturating_mul(batch_count as u64);
        let duration_us = (delta_ticks > 0).then(|| {
            ((delta_ticks as u128).saturating_mul(1_000_000) / (self.timescale as u128))
                .min(u64::MAX as u128) as u64
        });
        let is_keyframe = self.current_is_keyframe();

        // Advance cursor state.
        if batch_count > 1 {
            let delta = self.current_stts_delta() as u64;
            self.dts_ticks = self
                .dts_ticks
                .saturating_add(delta.saturating_mul(batch_count as u64));
            self.stts_in_run = self.stts_in_run.saturating_add(batch_count);
            if let Some(&(run_len, _)) = self.table.stts.get(self.stts_idx) {
                if self.stts_in_run >= run_len {
                    self.stts_idx += 1;
                    self.stts_in_run = 0;
                }
            }
        } else {
            self.advance_stts_one();
            if !self.table.ctts.is_empty() {
                self.advance_ctts_one();
            }
        }

        self.sample_idx = self.sample_idx.saturating_add(batch_count as u64);
        self.sample_in_chunk = self.sample_in_chunk.saturating_add(batch_count);
        self.offset_in_chunk = self.offset_in_chunk.saturating_add(sample_size as u64);
        if self.sample_in_chunk >= spc {
            self.chunk_idx += 1;
            self.sample_in_chunk = 0;
            self.offset_in_chunk = 0;
            let next_chunk_1based = (self.chunk_idx as u32).saturating_add(1);
            while self.stsc_idx + 1 < self.table.stsc.len()
                && self.table.stsc[self.stsc_idx + 1].0 <= next_chunk_1based
            {
                self.stsc_idx += 1;
            }
        }

        Ok(Some((
            file_offset,
            sample_size,
            pts_us,
            dts_us,
            duration_us,
            is_keyframe,
        )))
    }
}

struct IsobmffDemuxStream {
    format: VideoFormat,
    input: Box<dyn VideoMediaSource>,
    stream_end: u64,
    info: VideoContainerInfo,
    video_cursor: Option<SampleCursor>,
    audio_cursor: Option<SampleCursor>,
}

impl VideoDemuxStream for IsobmffDemuxStream {
    fn info(&self) -> &VideoContainerInfo {
        &self.info
    }

    fn next_packet(
        &mut self,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Option<DemuxedPacket>> {
        ctx.cancel.check()?;
        let v_dts = self.video_cursor.as_ref().and_then(SampleCursor::peek_dts_us);
        let a_dts = self.audio_cursor.as_ref().and_then(SampleCursor::peek_dts_us);

        let chosen = match (v_dts, a_dts) {
            (Some(v), Some(a)) if v <= a => self.video_cursor.as_mut(),
            (Some(_), Some(_)) => self.audio_cursor.as_mut(),
            (Some(_), None) => self.video_cursor.as_mut(),
            (None, Some(_)) => self.audio_cursor.as_mut(),
            (None, None) => return Ok(None),
        };
        let Some(cursor) = chosen else {
            return Ok(None);
        };
        let track = cursor.kind;
        let Some((offset, size, pts_us, dts_us, duration_us, is_keyframe)) =
            cursor.next_descriptor(self.format)?
        else {
            return Ok(None);
        };

        let size_usize = size as usize;
        if size_usize > MAX_PACKET_BYTES {
            return Err(ToolkitError::MalformedVideo {
                format: self.format,
                reason: format!("Sample size ({size} bytes) exceeds safety limit."),
            });
        }
        let end = offset.checked_add(size as u64).ok_or_else(|| {
            ToolkitError::MalformedVideo {
                format: self.format,
                reason: "Sample byte offset overflow.".to_string(),
            }
        })?;
        if end > self.stream_end {
            return Err(ToolkitError::MalformedVideo {
                format: self.format,
                reason: "Sample payload extends past end of file.".to_string(),
            });
        }

        let mut data = vec![0u8; size_usize];
        if size_usize > 0 {
            self.input.seek(SeekFrom::Start(offset))?;
            self.input.read_exact(&mut data)?;
        }

        Ok(Some(DemuxedPacket {
            track,
            pts_us,
            dts_us,
            duration_us,
            is_keyframe,
            data,
        }))
    }

    fn seek_to_keyframe(
        &mut self,
        target_us: i64,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<bool> {
        ctx.cancel.check()?;
        let Some(video_cursor) = self.video_cursor.as_mut() else {
            return Ok(false);
        };
        video_cursor.seek_to_keyframe(self.format, target_us, ctx.cancel)?;
        if let Some(audio_cursor) = self.audio_cursor.as_mut() {
            // Prime audio decoders ~50 ms before the trim target.
            let audio_target = target_us.saturating_sub(50_000).max(0);
            audio_cursor.seek_to_dts(self.format, audio_target, ctx.cancel)?;
        }
        Ok(true)
    }
}

pub(crate) fn open_isobmff_demuxer(
    format: VideoFormat,
    mut input: Box<dyn VideoMediaSource>,
    ctx: &VideoConversionContext<'_>,
) -> ToolkitResult<Box<dyn VideoDemuxStream>> {
    ctx.cancel.check()?;
    let stream_end = input.seek(SeekFrom::End(0))?;
    if stream_end < 8 {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: "File is too small to be a valid ISOBMFF container.".to_string(),
        });
    }
    input.seek(SeekFrom::Start(0))?;

    let mut boxes_seen = 0usize;
    let mut moov_span: Option<(u64, u64)> = None;
    while let Some(hdr) = read_box_header(input.as_mut(), stream_end, &mut boxes_seen) {
        if &hdr.box_type == b"moov" {
            moov_span = Some((hdr.payload_start, hdr.box_end));
            break;
        }
        if input.seek(SeekFrom::Start(hdr.box_end)).is_err() {
            break;
        }
    }

    let Some((moov_start, moov_end)) = moov_span else {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: "Missing required moov metadata atom.".to_string(),
        });
    };

    let mut movie_timescale = 1_000u32;
    let mut movie_duration = 0u64;
    let mut saw_mvex = false;
    let mut video_track: Option<ParsedTrack> = None;
    let mut audio_track: Option<ParsedTrack> = None;
    let mut tracks_seen = 0usize;
    let mut video_track_err: Option<ToolkitError> = None;

    input.seek(SeekFrom::Start(moov_start))?;
    while let Some(child) = read_box_header(input.as_mut(), moov_end, &mut boxes_seen) {
        ctx.cancel.check()?;
        match &child.box_type {
            b"mvhd" => {
                if let Some((ts, dur)) =
                    parse_mvhd_timing(input.as_mut(), child.payload_start, child.box_end)
                {
                    movie_timescale = ts;
                    movie_duration = dur;
                }
            }
            b"mvex" => {
                saw_mvex = true;
            }
            b"trak" if tracks_seen < MAX_TRACKS => {
                tracks_seen += 1;
                match parse_trak(
                    format,
                    input.as_mut(),
                    child.payload_start,
                    child.box_end,
                    stream_end,
                    &mut boxes_seen,
                    movie_timescale,
                ) {
                    Ok(Some(track)) => match track.kind {
                        TrackKind::Video => {
                            let replace = match &video_track {
                                None => true,
                                Some(existing) => !existing.enabled && track.enabled,
                            };
                            if replace {
                                video_track = Some(track);
                            }
                        }
                        TrackKind::Audio => {
                            let replace = match &audio_track {
                                None => true,
                                Some(existing) => !existing.enabled && track.enabled,
                            };
                            if replace {
                                audio_track = Some(track);
                            }
                        }
                    },
                    Ok(None) => {}
                    Err(err) => {
                        if video_track_err.is_none() {
                            video_track_err = Some(err);
                        }
                    }
                }
            }
            _ => {}
        }
        if input.seek(SeekFrom::Start(child.box_end)).is_err() {
            break;
        }
    }

    let Some(v_track) = video_track else {
        if let Some(err) = video_track_err {
            return Err(err);
        }
        return Err(ToolkitError::NoVideoTrack { format });
    };
    if v_track.table.as_ref().is_none_or(SampleTable::is_empty) {
        if saw_mvex {
            return Err(ToolkitError::MalformedVideo {
                format,
                reason: "Fragmented MP4 streams (mvex/moof) are not supported yet.".to_string(),
            });
        }
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: "Video track contains no sample entries.".to_string(),
        });
    }

    let duration_ms = if movie_timescale > 0 && movie_duration > 0 {
        Some(
            ((movie_duration as u128).saturating_mul(1_000) / (movie_timescale as u128))
                .min(u64::MAX as u128) as u64,
        )
    } else if v_track.timescale > 0 && v_track.duration_ticks > 0 {
        Some(
            ((v_track.duration_ticks as u128).saturating_mul(1_000) / (v_track.timescale as u128))
                .min(u64::MAX as u128) as u64,
        )
    } else {
        None
    };

    let v_cfg = v_track.video_config.clone();
    let a_cfg = audio_track.as_ref().and_then(|t| t.audio_config.clone());
    let video_cursor = SampleCursor::new(v_track);
    let audio_cursor = audio_track.and_then(SampleCursor::new);

    Ok(Box::new(IsobmffDemuxStream {
        format,
        input,
        stream_end,
        info: VideoContainerInfo {
            format,
            duration_ms,
            video_track: v_cfg,
            audio_track: a_cfg,
        },
        video_cursor,
        audio_cursor,
    }))
}

// ---------------------------------------------------------------------------
// Fast-Start Muxer (ftyp -> moov -> mdat)
// ---------------------------------------------------------------------------

fn wrap_box(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = 8usize.saturating_add(payload.len());
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&(total as u32).to_be_bytes());
    out.extend_from_slice(box_type);
    out.extend_from_slice(payload);
    out
}

fn unity_matrix_bytes() -> [u8; 36] {
    [
        0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00, 0x00,
    ]
}

fn rotation_matrix_bytes(rotation_degrees: u16) -> [u8; 36] {
    let (a, b, c, d): (i32, i32, i32, i32) = match rotation_degrees % 360 {
        90 => (0, 0x0001_0000, -0x0001_0000, 0),
        180 => (-0x0001_0000, 0, 0, -0x0001_0000),
        270 => (0, -0x0001_0000, 0x0001_0000, 0),
        _ => return unity_matrix_bytes(),
    };
    let mut m = [0u8; 36];
    m[0..4].copy_from_slice(&a.to_be_bytes());
    m[4..8].copy_from_slice(&b.to_be_bytes());
    m[12..16].copy_from_slice(&c.to_be_bytes());
    m[16..20].copy_from_slice(&d.to_be_bytes());
    m[32..36].copy_from_slice(&0x4000_0000u32.to_be_bytes());
    m
}

fn build_ftyp(format: VideoFormat) -> Vec<u8> {
    let mut p = Vec::with_capacity(24);
    if format == VideoFormat::Mov {
        p.extend_from_slice(b"qt  ");
        p.extend_from_slice(&0x0000_0200u32.to_be_bytes());
        p.extend_from_slice(b"qt  ");
    } else {
        p.extend_from_slice(b"isom");
        p.extend_from_slice(&0x0000_0200u32.to_be_bytes());
        p.extend_from_slice(b"isom");
        p.extend_from_slice(b"iso2");
        p.extend_from_slice(b"avc1");
        p.extend_from_slice(b"mp41");
    }
    wrap_box(b"ftyp", &p)
}

fn encode_mp4_descriptor_len(len: usize) -> Vec<u8> {
    if len < 0x80 {
        vec![len as u8]
    } else if len < 0x4000 {
        vec![0x80 | ((len >> 7) as u8), (len & 0x7F) as u8]
    } else {
        vec![
            0x80 | ((len >> 21) as u8),
            0x80 | ((len >> 14) as u8),
            0x80 | ((len >> 7) as u8),
            (len & 0x7F) as u8,
        ]
    }
}

fn build_esds_box(asc: &[u8], avg_bitrate_bps: u32) -> Vec<u8> {
    let dsi_len_bytes = encode_mp4_descriptor_len(asc.len());
    let dcd_payload_len = 13 + 1 + dsi_len_bytes.len() + asc.len();
    let dcd_len_bytes = encode_mp4_descriptor_len(dcd_payload_len);
    let esd_payload_len = 3 + 1 + dcd_len_bytes.len() + dcd_payload_len + 3;
    let esd_len_bytes = encode_mp4_descriptor_len(esd_payload_len);

    let mut payload = Vec::with_capacity(4 + 1 + esd_len_bytes.len() + esd_payload_len);
    payload.extend_from_slice(&0u32.to_be_bytes());
    payload.push(0x03);
    payload.extend_from_slice(&esd_len_bytes);
    payload.extend_from_slice(&2u16.to_be_bytes()); // ES_ID
    payload.push(0x00);

    payload.push(0x04);
    payload.extend_from_slice(&dcd_len_bytes);
    payload.push(0x40); // Audio ISO/IEC 14496-3
    payload.push(0x15); // audio stream
    payload.extend_from_slice(&[0x00, 0x18, 0x00]); // bufferSizeDB
    payload.extend_from_slice(&avg_bitrate_bps.to_be_bytes());
    payload.extend_from_slice(&avg_bitrate_bps.to_be_bytes());

    payload.push(0x05);
    payload.extend_from_slice(&dsi_len_bytes);
    payload.extend_from_slice(asc);

    payload.extend_from_slice(&[0x06, 0x01, 0x02]);
    wrap_box(b"esds", &payload)
}

#[derive(Debug, Clone, Copy)]
struct PacketIndexEntry {
    mdat_rel_offset: u64,
    size: u32,
    pts_us: i64,
    dts_us: i64,
    duration_us: Option<u64>,
    is_keyframe: bool,
    track: TrackKind,
}

fn build_rle_stts(deltas: &[u32]) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = Vec::new();
    for &d in deltas {
        let delta = d.max(1);
        if let Some(last) = out.last_mut() {
            if last.1 == delta {
                last.0 = last.0.saturating_add(1);
                continue;
            }
        }
        out.push((1, delta));
    }
    out
}

fn build_rle_ctts(offsets: &[i64]) -> Vec<(u32, i64)> {
    let mut out: Vec<(u32, i64)> = Vec::new();
    for &o in offsets {
        if let Some(last) = out.last_mut() {
            if last.1 == o {
                last.0 = last.0.saturating_add(1);
                continue;
            }
        }
        out.push((1, o));
    }
    out
}

fn build_contiguous_chunks(
    entries: &[PacketIndexEntry],
    pcm_frame_bytes: Option<u32>,
) -> (Vec<u64>, Vec<(u32, u32)>) {
    let mut rel_offsets = Vec::new();
    let mut stsc_runs: Vec<(u32, u32)> = Vec::new();
    if entries.is_empty() {
        return (rel_offsets, stsc_runs);
    }

    let mut chunk_start = entries[0].mdat_rel_offset;
    let mut chunk_end = chunk_start.saturating_add(entries[0].size as u64);
    let mut count_in_chunk: u32 = match pcm_frame_bytes {
        Some(fb) if fb > 0 => entries[0].size / fb,
        _ => 1,
    };

    let push_chunk = |offsets: &mut Vec<u64>,
                      runs: &mut Vec<(u32, u32)>,
                      start: u64,
                      spc: u32| {
        if spc == 0 {
            return;
        }
        let chunk_1based = (offsets.len() as u32).saturating_add(1);
        offsets.push(start);
        if runs.last().map(|r| r.1) != Some(spc) {
            runs.push((chunk_1based, spc));
        }
    };

    for entry in &entries[1..] {
        let contiguous = entry.mdat_rel_offset == chunk_end;
        let under_cap = pcm_frame_bytes.is_some() || (count_in_chunk as usize) < MAX_SAMPLES_PER_CHUNK;
        if contiguous && under_cap {
            let add_count = match pcm_frame_bytes {
                Some(fb) if fb > 0 => entry.size / fb,
                _ => 1,
            };
            count_in_chunk = count_in_chunk.saturating_add(add_count);
            chunk_end = chunk_end.saturating_add(entry.size as u64);
        } else {
            push_chunk(&mut rel_offsets, &mut stsc_runs, chunk_start, count_in_chunk);
            chunk_start = entry.mdat_rel_offset;
            chunk_end = chunk_start.saturating_add(entry.size as u64);
            count_in_chunk = match pcm_frame_bytes {
                Some(fb) if fb > 0 => entry.size / fb,
                _ => 1,
            };
        }
    }
    push_chunk(&mut rel_offsets, &mut stsc_runs, chunk_start, count_in_chunk);
    (rel_offsets, stsc_runs)
}

struct PreparedVideoTables {
    timescale: u32,
    duration_ticks: u64,
    first_pts_ticks: u64,
    sample_sizes: Vec<u32>,
    stts: Vec<(u32, u32)>,
    ctts: Vec<(u32, i64)>,
    has_ctts: bool,
    ctts_signed: bool,
    stss: Vec<u32>,
    rel_chunk_offsets: Vec<u64>,
    stsc: Vec<(u32, u32)>,
}

fn prepare_video_tables(
    video_track: &VideoTrackConfig,
    entries: &[PacketIndexEntry],
) -> PreparedVideoTables {
    let timescale = if video_track.timescale > 0 {
        video_track.timescale
    } else {
        DEFAULT_VIDEO_TIMESCALE
    };
    let ts_f = timescale as i128;
    let us_to_ticks = |us: i64| -> i128 { (us as i128).saturating_mul(ts_f) / 1_000_000 };

    let dts_monotonic = entries.windows(2).all(|w| w[1].dts_us >= w[0].dts_us);
    let mut dts_ticks_list: Vec<i128> = Vec::with_capacity(entries.len());
    let mut pts_ticks_list: Vec<i128> = Vec::with_capacity(entries.len());

    if dts_monotonic {
        let base_dts = entries.first().map(|e| e.dts_us).unwrap_or(0);
        for entry in entries {
            dts_ticks_list.push(us_to_ticks(entry.dts_us.saturating_sub(base_dts)));
            pts_ticks_list.push(us_to_ticks(entry.pts_us.saturating_sub(base_dts)));
        }
    } else {
        // Reconstruct monotonic DTS when source container (e.g., MKV) lacks explicit DTS on B-frames.
        let min_pts = entries.iter().map(|e| e.pts_us).min().unwrap_or(0);
        let mut sorted_pts: Vec<i128> = entries
            .iter()
            .map(|e| us_to_ticks(e.pts_us.saturating_sub(min_pts)))
            .collect();
        sorted_pts.sort_unstable();
        let raw_pts: Vec<i128> = entries
            .iter()
            .map(|e| us_to_ticks(e.pts_us.saturating_sub(min_pts)))
            .collect();
        let mut shift = 0i128;
        for (sp, rp) in sorted_pts.iter().zip(raw_pts.iter()) {
            let diff = sp.saturating_sub(*rp);
            if diff > shift {
                shift = diff;
            }
        }
        dts_ticks_list = sorted_pts;
        pts_ticks_list = raw_pts.into_iter().map(|p| p.saturating_add(shift)).collect();
    }

    let default_delta_ticks = video_track
        .fps
        .filter(|f| f.is_finite() && *f > 0.0)
        .map(|f| ((timescale as f64) / f).round().max(1.0) as u32)
        .unwrap_or_else(|| (timescale / 30).max(1));

    let mut deltas = Vec::with_capacity(entries.len());
    for i in 0..entries.len() {
        let delta = if i + 1 < entries.len() {
            let d = dts_ticks_list[i + 1].saturating_sub(dts_ticks_list[i]);
            if d > 0 && d <= u32::MAX as i128 {
                d as u32
            } else {
                default_delta_ticks
            }
        } else if let Some(dur_us) = entries[i].duration_us.filter(|&d| d > 0) {
            let d = ((dur_us as u128).saturating_mul(timescale as u128) / 1_000_000)
                .clamp(1, u32::MAX as u128);
            d as u32
        } else {
            default_delta_ticks
        };
        deltas.push(delta);
    }

    let mut ctts_offsets = Vec::with_capacity(entries.len());
    let mut has_ctts = false;
    let mut ctts_signed = false;
    for (&pts_t, &dts_t) in pts_ticks_list.iter().zip(dts_ticks_list.iter()) {
        let diff = pts_t
            .saturating_sub(dts_t)
            .clamp(i32::MIN as i128, i32::MAX as i128) as i64;
        if diff != 0 {
            has_ctts = true;
        }
        if diff < 0 {
            ctts_signed = true;
        }
        ctts_offsets.push(diff);
    }

    let total_duration: u64 = deltas
        .iter()
        .fold(0u64, |acc, &d| acc.saturating_add(d as u64));
    let first_pts_ticks = pts_ticks_list
        .iter()
        .copied()
        .min()
        .filter(|&v| v > 0)
        .map(|v| v.clamp(0, i64::MAX as i128) as u64)
        .unwrap_or(0);

    let mut stss = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        if entry.is_keyframe {
            stss.push((idx as u32).saturating_add(1));
        }
    }

    let sample_sizes: Vec<u32> = entries.iter().map(|e| e.size).collect();
    let (rel_chunk_offsets, stsc) = build_contiguous_chunks(entries, None);

    PreparedVideoTables {
        timescale,
        duration_ticks: total_duration,
        first_pts_ticks,
        sample_sizes,
        stts: build_rle_stts(&deltas),
        ctts: build_rle_ctts(&ctts_offsets),
        has_ctts,
        ctts_signed,
        stss,
        rel_chunk_offsets,
        stsc,
    }
}

struct PreparedAudioTables {
    timescale: u32,
    duration_ticks: u64,
    is_pcm_sowt: bool,
    pcm_frame_bytes: u32,
    total_pcm_frames: u64,
    sample_sizes: Vec<u32>,
    stts: Vec<(u32, u32)>,
    rel_chunk_offsets: Vec<u64>,
    stsc: Vec<(u32, u32)>,
}

fn prepare_audio_tables(
    audio_track: &AudioTrackConfig,
    entries: &[PacketIndexEntry],
) -> PreparedAudioTables {
    let timescale = audio_track.sample_rate_hz.max(1);
    let is_pcm_sowt = audio_track.codec == AudioCodecSummary::Pcm
        && audio_track.bits_per_sample == Some(16)
        && audio_track.codec_config.as_slice() == b"sowt";

    if is_pcm_sowt {
        let frame_bytes = (audio_track.channels.max(1) as u32).saturating_mul(2);
        let (rel_chunk_offsets, stsc) = build_contiguous_chunks(entries, Some(frame_bytes));
        let total_frames: u64 = entries
            .iter()
            .fold(0u64, |acc, e| acc.saturating_add((e.size / frame_bytes) as u64));
        return PreparedAudioTables {
            timescale,
            duration_ticks: total_frames,
            is_pcm_sowt: true,
            pcm_frame_bytes: frame_bytes,
            total_pcm_frames: total_frames,
            sample_sizes: Vec::new(),
            stts: vec![(total_frames.min(u32::MAX as u64) as u32, 1)],
            rel_chunk_offsets,
            stsc,
        };
    }

    let mut deltas = Vec::with_capacity(entries.len());
    for entry in entries {
        let samples = match entry.duration_us {
            Some(dur_us) if dur_us > 0 => {
                let est = ((dur_us as u128).saturating_mul(timescale as u128) + 500_000) / 1_000_000;
                if (1_800..=2_300).contains(&est) {
                    2_048u32
                } else {
                    1_024u32
                }
            }
            _ => 1_024u32,
        };
        deltas.push(samples);
    }
    let duration_ticks: u64 = deltas
        .iter()
        .fold(0u64, |acc, &d| acc.saturating_add(d as u64));
    let sample_sizes: Vec<u32> = entries.iter().map(|e| e.size).collect();
    let (rel_chunk_offsets, stsc) = build_contiguous_chunks(entries, None);

    PreparedAudioTables {
        timescale,
        duration_ticks,
        is_pcm_sowt: false,
        pcm_frame_bytes: 0,
        total_pcm_frames: 0,
        sample_sizes,
        stts: build_rle_stts(&deltas),
        rel_chunk_offsets,
        stsc,
    }
}

fn build_moov_box(
    video_track: &VideoTrackConfig,
    video_tables: &PreparedVideoTables,
    audio_track: Option<&AudioTrackConfig>,
    audio_tables: Option<&PreparedAudioTables>,
    mdat_data_offset: u64,
    use_co64: bool,
) -> Vec<u8> {
    let movie_timescale = video_tables.timescale.max(1);
    let audio_dur_in_movie_ts = audio_tables
        .map(|a| {
            ((a.duration_ticks as u128).saturating_mul(movie_timescale as u128)
                / (a.timescale.max(1) as u128))
                .min(u64::MAX as u128) as u64
        })
        .unwrap_or(0);
    let movie_duration = video_tables.duration_ticks.max(audio_dur_in_movie_ts);
    let use_mvhd_v1 = movie_duration > u32::MAX as u64;
    let next_track_id = if audio_track.is_some() { 3u32 } else { 2u32 };

    // mvhd (creation_time = 0, modification_time = 0 for privacy)
    let mut mvhd_p = Vec::with_capacity(112);
    if use_mvhd_v1 {
        mvhd_p.push(1);
        mvhd_p.extend_from_slice(&[0u8; 3]);
        mvhd_p.extend_from_slice(&0u64.to_be_bytes());
        mvhd_p.extend_from_slice(&0u64.to_be_bytes());
        mvhd_p.extend_from_slice(&movie_timescale.to_be_bytes());
        mvhd_p.extend_from_slice(&movie_duration.to_be_bytes());
    } else {
        mvhd_p.push(0);
        mvhd_p.extend_from_slice(&[0u8; 3]);
        mvhd_p.extend_from_slice(&0u32.to_be_bytes());
        mvhd_p.extend_from_slice(&0u32.to_be_bytes());
        mvhd_p.extend_from_slice(&movie_timescale.to_be_bytes());
        mvhd_p.extend_from_slice(&(movie_duration as u32).to_be_bytes());
    }
    mvhd_p.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd_p.extend_from_slice(&0x0100u16.to_be_bytes());
    mvhd_p.extend_from_slice(&[0u8; 10]);
    mvhd_p.extend_from_slice(&unity_matrix_bytes());
    mvhd_p.extend_from_slice(&[0u8; 24]);
    mvhd_p.extend_from_slice(&next_track_id.to_be_bytes());
    let mvhd = wrap_box(b"mvhd", &mvhd_p);

    let video_trak = build_video_trak(video_track, video_tables, mdat_data_offset, use_co64);
    let audio_trak = match (audio_track, audio_tables) {
        (Some(acfg), Some(atab)) => Some(build_audio_trak(
            acfg,
            atab,
            movie_timescale,
            mdat_data_offset,
            use_co64,
        )),
        _ => None,
    };

    let mut moov_p = Vec::with_capacity(
        mvhd.len() + video_trak.len() + audio_trak.as_ref().map_or(0, Vec::len),
    );
    moov_p.extend_from_slice(&mvhd);
    moov_p.extend_from_slice(&video_trak);
    if let Some(at) = audio_trak {
        moov_p.extend_from_slice(&at);
    }
    wrap_box(b"moov", &moov_p)
}

fn build_chunk_offset_box(rel_offsets: &[u64], mdat_data_offset: u64, use_co64: bool) -> Vec<u8> {
    if use_co64 {
        let mut p = Vec::with_capacity(8usize.saturating_add(rel_offsets.len().saturating_mul(8)));
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&(rel_offsets.len() as u32).to_be_bytes());
        for &rel in rel_offsets {
            p.extend_from_slice(&mdat_data_offset.saturating_add(rel).to_be_bytes());
        }
        wrap_box(b"co64", &p)
    } else {
        let mut p = Vec::with_capacity(8usize.saturating_add(rel_offsets.len().saturating_mul(4)));
        p.extend_from_slice(&0u32.to_be_bytes());
        p.extend_from_slice(&(rel_offsets.len() as u32).to_be_bytes());
        for &rel in rel_offsets {
            p.extend_from_slice(&(mdat_data_offset.saturating_add(rel) as u32).to_be_bytes());
        }
        wrap_box(b"stco", &p)
    }
}

fn build_video_trak(
    video_track: &VideoTrackConfig,
    tables: &PreparedVideoTables,
    mdat_data_offset: u64,
    use_co64: bool,
) -> Vec<u8> {
    let use_v1 = tables.duration_ticks > u32::MAX as u64 || tables.first_pts_ticks > i32::MAX as u64;

    // tkhd
    let mut tkhd_p = Vec::with_capacity(96);
    if use_v1 {
        tkhd_p.push(1);
        tkhd_p.extend_from_slice(&[0x00, 0x00, 0x03]);
        tkhd_p.extend_from_slice(&0u64.to_be_bytes());
        tkhd_p.extend_from_slice(&0u64.to_be_bytes());
        tkhd_p.extend_from_slice(&1u32.to_be_bytes());
        tkhd_p.extend_from_slice(&0u32.to_be_bytes());
        tkhd_p.extend_from_slice(&tables.duration_ticks.to_be_bytes());
    } else {
        tkhd_p.push(0);
        tkhd_p.extend_from_slice(&[0x00, 0x00, 0x03]);
        tkhd_p.extend_from_slice(&0u32.to_be_bytes());
        tkhd_p.extend_from_slice(&0u32.to_be_bytes());
        tkhd_p.extend_from_slice(&1u32.to_be_bytes());
        tkhd_p.extend_from_slice(&0u32.to_be_bytes());
        tkhd_p.extend_from_slice(&(tables.duration_ticks as u32).to_be_bytes());
    }
    tkhd_p.extend_from_slice(&[0u8; 8]);
    tkhd_p.extend_from_slice(&0i16.to_be_bytes());
    tkhd_p.extend_from_slice(&0i16.to_be_bytes());
    tkhd_p.extend_from_slice(&0u16.to_be_bytes()); // volume = 0 for video
    tkhd_p.extend_from_slice(&0u16.to_be_bytes());
    tkhd_p.extend_from_slice(&rotation_matrix_bytes(video_track.rotation_degrees));
    tkhd_p.extend_from_slice(&(video_track.coded_width.min(u16::MAX as u32) << 16).to_be_bytes());
    tkhd_p.extend_from_slice(&(video_track.coded_height.min(u16::MAX as u32) << 16).to_be_bytes());
    let tkhd = wrap_box(b"tkhd", &tkhd_p);

    // Optional edts/elst when first PTS > 0
    let edts = if tables.first_pts_ticks > 0 {
        let mut elst_p = Vec::with_capacity(28);
        if use_v1 {
            elst_p.push(1);
            elst_p.extend_from_slice(&[0u8; 3]);
            elst_p.extend_from_slice(&1u32.to_be_bytes());
            elst_p.extend_from_slice(&tables.duration_ticks.to_be_bytes());
            elst_p.extend_from_slice(&(tables.first_pts_ticks as i64).to_be_bytes());
        } else {
            elst_p.push(0);
            elst_p.extend_from_slice(&[0u8; 3]);
            elst_p.extend_from_slice(&1u32.to_be_bytes());
            elst_p.extend_from_slice(&(tables.duration_ticks as u32).to_be_bytes());
            elst_p.extend_from_slice(&(tables.first_pts_ticks as i32).to_be_bytes());
        }
        elst_p.extend_from_slice(&1i16.to_be_bytes());
        elst_p.extend_from_slice(&0i16.to_be_bytes());
        Some(wrap_box(b"edts", &wrap_box(b"elst", &elst_p)))
    } else {
        None
    };

    // mdhd
    let mut mdhd_p = Vec::with_capacity(32);
    if use_v1 {
        mdhd_p.push(1);
        mdhd_p.extend_from_slice(&[0u8; 3]);
        mdhd_p.extend_from_slice(&0u64.to_be_bytes());
        mdhd_p.extend_from_slice(&0u64.to_be_bytes());
        mdhd_p.extend_from_slice(&tables.timescale.to_be_bytes());
        mdhd_p.extend_from_slice(&tables.duration_ticks.to_be_bytes());
    } else {
        mdhd_p.push(0);
        mdhd_p.extend_from_slice(&[0u8; 3]);
        mdhd_p.extend_from_slice(&0u32.to_be_bytes());
        mdhd_p.extend_from_slice(&0u32.to_be_bytes());
        mdhd_p.extend_from_slice(&tables.timescale.to_be_bytes());
        mdhd_p.extend_from_slice(&(tables.duration_ticks as u32).to_be_bytes());
    }
    mdhd_p.extend_from_slice(&0x55C4u16.to_be_bytes());
    mdhd_p.extend_from_slice(&0u16.to_be_bytes());
    let mdhd = wrap_box(b"mdhd", &mdhd_p);

    // hdlr
    let mut hdlr_p = Vec::with_capacity(37);
    hdlr_p.extend_from_slice(&0u32.to_be_bytes());
    hdlr_p.extend_from_slice(&0u32.to_be_bytes());
    hdlr_p.extend_from_slice(b"vide");
    hdlr_p.extend_from_slice(&[0u8; 12]);
    hdlr_p.extend_from_slice(b"VideoHandler\0");
    let hdlr = wrap_box(b"hdlr", &hdlr_p);

    // vmhd
    let vmhd = wrap_box(b"vmhd", &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);

    // dinf
    let url_box = wrap_box(b"url ", &[0, 0, 0, 1]);
    let mut dref_p = Vec::with_capacity(8 + url_box.len());
    dref_p.extend_from_slice(&0u32.to_be_bytes());
    dref_p.extend_from_slice(&1u32.to_be_bytes());
    dref_p.extend_from_slice(&url_box);
    let dinf = wrap_box(b"dinf", &wrap_box(b"dref", &dref_p));

    // stsd -> avc1 -> avcC
    let avcc_box = wrap_box(b"avcC", &video_track.codec_config);
    let mut avc1_p = Vec::with_capacity(78 + avcc_box.len());
    avc1_p.extend_from_slice(&[0u8; 6]); // reserved
    avc1_p.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    avc1_p.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
    avc1_p.extend_from_slice(&(video_track.coded_width.min(u16::MAX as u32) as u16).to_be_bytes());
    avc1_p.extend_from_slice(&(video_track.coded_height.min(u16::MAX as u32) as u16).to_be_bytes());
    avc1_p.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // 72 dpi horiz
    avc1_p.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // 72 dpi vert
    avc1_p.extend_from_slice(&0u32.to_be_bytes()); // reserved
    avc1_p.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    avc1_p.extend_from_slice(&[0u8; 32]); // compressorname
    avc1_p.extend_from_slice(&0x0018u16.to_be_bytes()); // depth = 24
    avc1_p.extend_from_slice(&(-1i16).to_be_bytes()); // pre_defined
    avc1_p.extend_from_slice(&avcc_box);
    let avc1 = wrap_box(b"avc1", &avc1_p);

    let mut stsd_p = Vec::with_capacity(8 + avc1.len());
    stsd_p.extend_from_slice(&0u32.to_be_bytes());
    stsd_p.extend_from_slice(&1u32.to_be_bytes());
    stsd_p.extend_from_slice(&avc1);
    let stsd = wrap_box(b"stsd", &stsd_p);

    // stts
    let mut stts_p = Vec::with_capacity(8usize.saturating_add(tables.stts.len().saturating_mul(8)));
    stts_p.extend_from_slice(&0u32.to_be_bytes());
    stts_p.extend_from_slice(&(tables.stts.len() as u32).to_be_bytes());
    for &(count, delta) in &tables.stts {
        stts_p.extend_from_slice(&count.to_be_bytes());
        stts_p.extend_from_slice(&delta.to_be_bytes());
    }
    let stts = wrap_box(b"stts", &stts_p);

    // ctts (emitted only when non-zero CTS offsets exist)
    let ctts = if tables.has_ctts {
        let mut ctts_p =
            Vec::with_capacity(8usize.saturating_add(tables.ctts.len().saturating_mul(8)));
        ctts_p.push(if tables.ctts_signed { 1 } else { 0 });
        ctts_p.extend_from_slice(&[0u8; 3]);
        ctts_p.extend_from_slice(&(tables.ctts.len() as u32).to_be_bytes());
        for &(count, offset) in &tables.ctts {
            ctts_p.extend_from_slice(&count.to_be_bytes());
            if tables.ctts_signed {
                ctts_p.extend_from_slice(&(offset as i32).to_be_bytes());
            } else {
                ctts_p.extend_from_slice(&(offset as u32).to_be_bytes());
            }
        }
        Some(wrap_box(b"ctts", &ctts_p))
    } else {
        None
    };

    // stss
    let stss = if !tables.stss.is_empty() {
        let mut stss_p =
            Vec::with_capacity(8usize.saturating_add(tables.stss.len().saturating_mul(4)));
        stss_p.extend_from_slice(&0u32.to_be_bytes());
        stss_p.extend_from_slice(&(tables.stss.len() as u32).to_be_bytes());
        for &idx in &tables.stss {
            stss_p.extend_from_slice(&idx.to_be_bytes());
        }
        Some(wrap_box(b"stss", &stss_p))
    } else {
        None
    };

    // stsc
    let mut stsc_p =
        Vec::with_capacity(8usize.saturating_add(tables.stsc.len().saturating_mul(12)));
    stsc_p.extend_from_slice(&0u32.to_be_bytes());
    stsc_p.extend_from_slice(&(tables.stsc.len() as u32).to_be_bytes());
    for &(first_chunk, spc) in &tables.stsc {
        stsc_p.extend_from_slice(&first_chunk.to_be_bytes());
        stsc_p.extend_from_slice(&spc.to_be_bytes());
        stsc_p.extend_from_slice(&1u32.to_be_bytes());
    }
    let stsc = wrap_box(b"stsc", &stsc_p);

    // stsz
    let mut stsz_p =
        Vec::with_capacity(12usize.saturating_add(tables.sample_sizes.len().saturating_mul(4)));
    stsz_p.extend_from_slice(&0u32.to_be_bytes());
    stsz_p.extend_from_slice(&0u32.to_be_bytes());
    stsz_p.extend_from_slice(&(tables.sample_sizes.len() as u32).to_be_bytes());
    for &sz in &tables.sample_sizes {
        stsz_p.extend_from_slice(&sz.to_be_bytes());
    }
    let stsz = wrap_box(b"stsz", &stsz_p);

    let chunk_offsets_box =
        build_chunk_offset_box(&tables.rel_chunk_offsets, mdat_data_offset, use_co64);

    let mut stbl_p = Vec::new();
    stbl_p.extend_from_slice(&stsd);
    stbl_p.extend_from_slice(&stts);
    if let Some(c) = ctts {
        stbl_p.extend_from_slice(&c);
    }
    if let Some(s) = stss {
        stbl_p.extend_from_slice(&s);
    }
    stbl_p.extend_from_slice(&stsc);
    stbl_p.extend_from_slice(&stsz);
    stbl_p.extend_from_slice(&chunk_offsets_box);
    let stbl = wrap_box(b"stbl", &stbl_p);

    let mut minf_p = Vec::with_capacity(vmhd.len() + dinf.len() + stbl.len());
    minf_p.extend_from_slice(&vmhd);
    minf_p.extend_from_slice(&dinf);
    minf_p.extend_from_slice(&stbl);
    let minf = wrap_box(b"minf", &minf_p);

    let mut mdia_p = Vec::with_capacity(mdhd.len() + hdlr.len() + minf.len());
    mdia_p.extend_from_slice(&mdhd);
    mdia_p.extend_from_slice(&hdlr);
    mdia_p.extend_from_slice(&minf);
    let mdia = wrap_box(b"mdia", &mdia_p);

    let mut trak_p = Vec::with_capacity(tkhd.len() + edts.as_ref().map_or(0, Vec::len) + mdia.len());
    trak_p.extend_from_slice(&tkhd);
    if let Some(e) = edts {
        trak_p.extend_from_slice(&e);
    }
    trak_p.extend_from_slice(&mdia);
    wrap_box(b"trak", &trak_p)
}

fn build_audio_trak(
    audio_track: &AudioTrackConfig,
    tables: &PreparedAudioTables,
    movie_timescale: u32,
    mdat_data_offset: u64,
    use_co64: bool,
) -> Vec<u8> {
    let tkhd_duration = ((tables.duration_ticks as u128)
        .saturating_mul(movie_timescale.max(1) as u128)
        / (tables.timescale.max(1) as u128))
        .min(u64::MAX as u128) as u64;
    let use_tkhd_v1 = tkhd_duration > u32::MAX as u64;
    let use_mdhd_v1 = tables.duration_ticks > u32::MAX as u64;

    let mut tkhd_p = Vec::with_capacity(96);
    if use_tkhd_v1 {
        tkhd_p.push(1);
        tkhd_p.extend_from_slice(&[0x00, 0x00, 0x03]);
        tkhd_p.extend_from_slice(&0u64.to_be_bytes());
        tkhd_p.extend_from_slice(&0u64.to_be_bytes());
        tkhd_p.extend_from_slice(&2u32.to_be_bytes());
        tkhd_p.extend_from_slice(&0u32.to_be_bytes());
        tkhd_p.extend_from_slice(&tkhd_duration.to_be_bytes());
    } else {
        tkhd_p.push(0);
        tkhd_p.extend_from_slice(&[0x00, 0x00, 0x03]);
        tkhd_p.extend_from_slice(&0u32.to_be_bytes());
        tkhd_p.extend_from_slice(&0u32.to_be_bytes());
        tkhd_p.extend_from_slice(&2u32.to_be_bytes());
        tkhd_p.extend_from_slice(&0u32.to_be_bytes());
        tkhd_p.extend_from_slice(&(tkhd_duration as u32).to_be_bytes());
    }
    tkhd_p.extend_from_slice(&[0u8; 8]);
    tkhd_p.extend_from_slice(&0i16.to_be_bytes());
    tkhd_p.extend_from_slice(&0i16.to_be_bytes());
    tkhd_p.extend_from_slice(&0x0100u16.to_be_bytes());
    tkhd_p.extend_from_slice(&0u16.to_be_bytes());
    tkhd_p.extend_from_slice(&unity_matrix_bytes());
    tkhd_p.extend_from_slice(&0u32.to_be_bytes());
    tkhd_p.extend_from_slice(&0u32.to_be_bytes());
    let tkhd = wrap_box(b"tkhd", &tkhd_p);

    let mut mdhd_p = Vec::with_capacity(32);
    if use_mdhd_v1 {
        mdhd_p.push(1);
        mdhd_p.extend_from_slice(&[0u8; 3]);
        mdhd_p.extend_from_slice(&0u64.to_be_bytes());
        mdhd_p.extend_from_slice(&0u64.to_be_bytes());
        mdhd_p.extend_from_slice(&tables.timescale.to_be_bytes());
        mdhd_p.extend_from_slice(&tables.duration_ticks.to_be_bytes());
    } else {
        mdhd_p.push(0);
        mdhd_p.extend_from_slice(&[0u8; 3]);
        mdhd_p.extend_from_slice(&0u32.to_be_bytes());
        mdhd_p.extend_from_slice(&0u32.to_be_bytes());
        mdhd_p.extend_from_slice(&tables.timescale.to_be_bytes());
        mdhd_p.extend_from_slice(&(tables.duration_ticks as u32).to_be_bytes());
    }
    mdhd_p.extend_from_slice(&0x55C4u16.to_be_bytes());
    mdhd_p.extend_from_slice(&0u16.to_be_bytes());
    let mdhd = wrap_box(b"mdhd", &mdhd_p);

    let mut hdlr_p = Vec::with_capacity(37);
    hdlr_p.extend_from_slice(&0u32.to_be_bytes());
    hdlr_p.extend_from_slice(&0u32.to_be_bytes());
    hdlr_p.extend_from_slice(b"soun");
    hdlr_p.extend_from_slice(&[0u8; 12]);
    hdlr_p.extend_from_slice(b"SoundHandler\0");
    let hdlr = wrap_box(b"hdlr", &hdlr_p);

    let smhd = wrap_box(b"smhd", &[0u8; 8]);
    let url_box = wrap_box(b"url ", &[0, 0, 0, 1]);
    let mut dref_p = Vec::with_capacity(8 + url_box.len());
    dref_p.extend_from_slice(&0u32.to_be_bytes());
    dref_p.extend_from_slice(&1u32.to_be_bytes());
    dref_p.extend_from_slice(&url_box);
    let dinf = wrap_box(b"dinf", &wrap_box(b"dref", &dref_p));

    let sample_entry = if tables.is_pcm_sowt {
        let mut p = Vec::with_capacity(28);
        p.extend_from_slice(&[0u8; 6]);
        p.extend_from_slice(&1u16.to_be_bytes());
        p.extend_from_slice(&[0u8; 8]);
        p.extend_from_slice(&(audio_track.channels.max(1) as u16).to_be_bytes());
        p.extend_from_slice(&16u16.to_be_bytes());
        p.extend_from_slice(&0u16.to_be_bytes());
        p.extend_from_slice(&0u16.to_be_bytes());
        p.extend_from_slice(&(audio_track.sample_rate_hz.min(65_535) << 16).to_be_bytes());
        wrap_box(b"sowt", &p)
    } else {
        let asc = if !audio_track.codec_config.is_empty() {
            audio_track.codec_config.clone()
        } else if sf_index_for_rate(audio_track.sample_rate_hz).is_some() {
            audio_specific_config_bytes(audio_track.sample_rate_hz, audio_track.channels.max(1) as u16)
        } else {
            audio_specific_config_bytes(48_000, audio_track.channels.max(1) as u16)
        };
        let esds = build_esds_box(&asc, 192_000);
        let mut p = Vec::with_capacity(28 + esds.len());
        p.extend_from_slice(&[0u8; 6]);
        p.extend_from_slice(&1u16.to_be_bytes());
        p.extend_from_slice(&[0u8; 8]);
        p.extend_from_slice(&(audio_track.channels.max(1) as u16).to_be_bytes());
        p.extend_from_slice(&16u16.to_be_bytes());
        p.extend_from_slice(&0u16.to_be_bytes());
        p.extend_from_slice(&0u16.to_be_bytes());
        p.extend_from_slice(&(audio_track.sample_rate_hz.min(65_535) << 16).to_be_bytes());
        p.extend_from_slice(&esds);
        wrap_box(b"mp4a", &p)
    };

    let mut stsd_p = Vec::with_capacity(8 + sample_entry.len());
    stsd_p.extend_from_slice(&0u32.to_be_bytes());
    stsd_p.extend_from_slice(&1u32.to_be_bytes());
    stsd_p.extend_from_slice(&sample_entry);
    let stsd = wrap_box(b"stsd", &stsd_p);

    let mut stts_p = Vec::with_capacity(8usize.saturating_add(tables.stts.len().saturating_mul(8)));
    stts_p.extend_from_slice(&0u32.to_be_bytes());
    stts_p.extend_from_slice(&(tables.stts.len() as u32).to_be_bytes());
    for &(count, delta) in &tables.stts {
        stts_p.extend_from_slice(&count.to_be_bytes());
        stts_p.extend_from_slice(&delta.to_be_bytes());
    }
    let stts = wrap_box(b"stts", &stts_p);

    let mut stsc_p =
        Vec::with_capacity(8usize.saturating_add(tables.stsc.len().saturating_mul(12)));
    stsc_p.extend_from_slice(&0u32.to_be_bytes());
    stsc_p.extend_from_slice(&(tables.stsc.len() as u32).to_be_bytes());
    for &(first_chunk, spc) in &tables.stsc {
        stsc_p.extend_from_slice(&first_chunk.to_be_bytes());
        stsc_p.extend_from_slice(&spc.to_be_bytes());
        stsc_p.extend_from_slice(&1u32.to_be_bytes());
    }
    let stsc = wrap_box(b"stsc", &stsc_p);

    let stsz = if tables.is_pcm_sowt {
        let mut stsz_p = Vec::with_capacity(12);
        stsz_p.extend_from_slice(&0u32.to_be_bytes());
        stsz_p.extend_from_slice(&tables.pcm_frame_bytes.to_be_bytes());
        stsz_p.extend_from_slice(&(tables.total_pcm_frames.min(u32::MAX as u64) as u32).to_be_bytes());
        wrap_box(b"stsz", &stsz_p)
    } else {
        let mut stsz_p =
            Vec::with_capacity(12usize.saturating_add(tables.sample_sizes.len().saturating_mul(4)));
        stsz_p.extend_from_slice(&0u32.to_be_bytes());
        stsz_p.extend_from_slice(&0u32.to_be_bytes());
        stsz_p.extend_from_slice(&(tables.sample_sizes.len() as u32).to_be_bytes());
        for &sz in &tables.sample_sizes {
            stsz_p.extend_from_slice(&sz.to_be_bytes());
        }
        wrap_box(b"stsz", &stsz_p)
    };

    let chunk_offsets_box =
        build_chunk_offset_box(&tables.rel_chunk_offsets, mdat_data_offset, use_co64);

    let mut stbl_p = Vec::new();
    stbl_p.extend_from_slice(&stsd);
    stbl_p.extend_from_slice(&stts);
    stbl_p.extend_from_slice(&stsc);
    stbl_p.extend_from_slice(&stsz);
    stbl_p.extend_from_slice(&chunk_offsets_box);
    let stbl = wrap_box(b"stbl", &stbl_p);

    let mut minf_p = Vec::with_capacity(smhd.len() + dinf.len() + stbl.len());
    minf_p.extend_from_slice(&smhd);
    minf_p.extend_from_slice(&dinf);
    minf_p.extend_from_slice(&stbl);
    let minf = wrap_box(b"minf", &minf_p);

    let mut mdia_p = Vec::with_capacity(mdhd.len() + hdlr.len() + minf.len());
    mdia_p.extend_from_slice(&mdhd);
    mdia_p.extend_from_slice(&hdlr);
    mdia_p.extend_from_slice(&minf);
    let mdia = wrap_box(b"mdia", &mdia_p);

    let mut trak_p = Vec::with_capacity(tkhd.len() + mdia.len());
    trak_p.extend_from_slice(&tkhd);
    trak_p.extend_from_slice(&mdia);
    wrap_box(b"trak", &trak_p)
}

struct IsobmffMuxStream<'w> {
    format: VideoFormat,
    video_track: VideoTrackConfig,
    audio_track: Option<AudioTrackConfig>,
    // Field drop order matters on Windows: close writer handle before StagingFileGuard removes the file.
    mdat_writer: Option<BufWriter<File>>,
    staged_path: PathBuf,
    _guard: StagingFileGuard,
    output: &'w mut dyn Write,
    entries: Vec<PacketIndexEntry>,
    mdat_payload_bytes: u64,
}

impl VideoMuxStream for IsobmffMuxStream<'_> {
    fn write_packet(
        &mut self,
        packet: &DemuxedPacket,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if packet.track == TrackKind::Audio && self.audio_track.is_none() {
            return Ok(());
        }
        let size = u32::try_from(packet.data.len()).map_err(|_| ToolkitError::VideoOutputTooLarge {
            format: self.format,
            max_bytes: u32::MAX as u64,
        })?;
        let writer = self.mdat_writer.as_mut().ok_or_else(|| {
            ToolkitError::MalformedVideo {
                format: self.format,
                reason: "ISOBMFF staging writer is already closed.".to_string(),
            }
        })?;
        writer.write_all(&packet.data)?;
        let offset = self.mdat_payload_bytes;
        self.mdat_payload_bytes = self.mdat_payload_bytes.saturating_add(size as u64);
        self.entries.push(PacketIndexEntry {
            mdat_rel_offset: offset,
            size,
            pts_us: packet.pts_us,
            dts_us: packet.dts_us,
            duration_us: packet.duration_us,
            is_keyframe: packet.is_keyframe,
            track: packet.track,
        });
        Ok(())
    }

    fn finish(mut self: Box<Self>, ctx: &VideoConversionContext<'_>) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if let Some(mut writer) = self.mdat_writer.take() {
            writer.flush()?;
        }

        let mut video_entries = Vec::new();
        let mut audio_entries = Vec::new();
        for entry in &self.entries {
            match entry.track {
                TrackKind::Video => video_entries.push(*entry),
                TrackKind::Audio => audio_entries.push(*entry),
            }
        }
        if video_entries.is_empty() {
            return Err(ToolkitError::MalformedVideo {
                format: self.format,
                reason: "Cannot finalize container with zero video packets.".to_string(),
            });
        }

        let video_tables = prepare_video_tables(&self.video_track, &video_entries);
        let (audio_cfg_opt, audio_tables_opt) = match self.audio_track.as_ref() {
            Some(acfg) if !audio_entries.is_empty() => {
                (Some(acfg), Some(prepare_audio_tables(acfg, &audio_entries)))
            }
            _ => (None, None),
        };

        let ftyp = build_ftyp(self.format);
        let mdat_ext = self.mdat_payload_bytes.saturating_add(8) > u32::MAX as u64;
        let mdat_hdr_len = if mdat_ext { 16u64 } else { 8u64 };

        // Two-pass moov sizing: start with stco, upgrade to co64 if any chunk offset exceeds u32::MAX.
        let moov_stco_len = build_moov_box(
            &self.video_track,
            &video_tables,
            audio_cfg_opt,
            audio_tables_opt.as_ref(),
            0,
            false,
        )
        .len() as u64;
        let tentative_mdat_offset = (ftyp.len() as u64)
            .saturating_add(moov_stco_len)
            .saturating_add(mdat_hdr_len);
        let max_rel_v = video_tables.rel_chunk_offsets.last().copied().unwrap_or(0);
        let max_rel_a = audio_tables_opt
            .as_ref()
            .and_then(|t| t.rel_chunk_offsets.last().copied())
            .unwrap_or(0);
        let use_co64 = tentative_mdat_offset.saturating_add(max_rel_v.max(max_rel_a))
            > u32::MAX as u64;

        let moov = if use_co64 {
            let moov_co64_len = build_moov_box(
                &self.video_track,
                &video_tables,
                audio_cfg_opt,
                audio_tables_opt.as_ref(),
                0,
                true,
            )
            .len() as u64;
            let mdat_data_offset = (ftyp.len() as u64)
                .saturating_add(moov_co64_len)
                .saturating_add(mdat_hdr_len);
            build_moov_box(
                &self.video_track,
                &video_tables,
                audio_cfg_opt,
                audio_tables_opt.as_ref(),
                mdat_data_offset,
                true,
            )
        } else {
            build_moov_box(
                &self.video_track,
                &video_tables,
                audio_cfg_opt,
                audio_tables_opt.as_ref(),
                tentative_mdat_offset,
                false,
            )
        };

        if moov.len() > u32::MAX as usize {
            return Err(ToolkitError::VideoOutputTooLarge {
                format: self.format,
                max_bytes: u32::MAX as u64,
            });
        }
        self.output.write_all(&ftyp)?;
        self.output.write_all(&moov)?;
        if mdat_ext {
            self.output.write_all(&1u32.to_be_bytes())?;
            self.output.write_all(b"mdat")?;
            let total_mdat = self.mdat_payload_bytes.saturating_add(16);
            self.output.write_all(&total_mdat.to_be_bytes())?;
        } else {
            let total_mdat = self.mdat_payload_bytes.saturating_add(8) as u32;
            self.output.write_all(&total_mdat.to_be_bytes())?;
            self.output.write_all(b"mdat")?;
        }

        let mut staged_file = File::open(&self.staged_path)?;
        stream_copy_with_cancel(&mut staged_file, self.output, ctx.cancel)?;
        self.output.flush()?;
        Ok(())
    }
}

fn open_isobmff_muxer<'w>(
    format: VideoFormat,
    video_track: &VideoTrackConfig,
    audio_track: Option<&AudioTrackConfig>,
    output: &'w mut dyn Write,
    ctx: &VideoConversionContext<'_>,
) -> ToolkitResult<Box<dyn VideoMuxStream + 'w>> {
    ctx.cancel.check()?;
    if video_track.codec != VideoCodecId::H264 {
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
    if AvccConfig::parse(&video_track.codec_config).is_none() {
        return Err(ToolkitError::MalformedVideo {
            format,
            reason: "H.264 track requires a valid avcC configuration record.".to_string(),
        });
    }

    if let Some(acfg) = audio_track {
        let valid_audio = match format {
            VideoFormat::Mp4 => acfg.codec == AudioCodecSummary::Aac,
            VideoFormat::Mov => {
                acfg.codec == AudioCodecSummary::Aac
                    || (acfg.codec == AudioCodecSummary::Pcm
                        && acfg.bits_per_sample == Some(16)
                        && acfg.codec_config.as_slice() == b"sowt")
            }
            _ => false,
        };
        if !valid_audio {
            let err_fmt = if format == VideoFormat::Mov {
                crate::formats::AudioFormat::Mov
            } else {
                crate::formats::AudioFormat::Mp4
            };
            return Err(ToolkitError::UnsupportedAudioCodec {
                format: err_fmt,
                codec: acfg.codec.label().to_string(),
            });
        }
    }

    let staged_path = ctx
        .staging_dir
        .file_path(&format!("isobmff-mdat-{}.bin", next_video_stage_seq()));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged_path)?;
    let guard = StagingFileGuard {
        path: staged_path.clone(),
    };

    Ok(Box::new(IsobmffMuxStream {
        format,
        video_track: video_track.clone(),
        audio_track: audio_track.cloned(),
        mdat_writer: Some(BufWriter::with_capacity(STREAM_COPY_CHUNK_BYTES, file)),
        staged_path,
        _guard: guard,
        output,
        entries: Vec::new(),
        mdat_payload_bytes: 0,
    }))
}
