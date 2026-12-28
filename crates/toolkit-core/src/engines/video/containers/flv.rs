//! Input-only streaming `FLV` (classic + Enhanced-RTMP) and `.f4v` (ISOBMFF) rescue demuxer.

use std::io::{Read, Seek, SeekFrom};

use rusty_aac::audio_specific_config_bytes;

use crate::engines::video::containers::isobmff::{
    open_isobmff_demuxer, parse_aac_asc_rate_channels,
};
use crate::engines::video::nal_bitstream::AvccConfig;
use crate::engines::video::{
    AudioTrackConfig, DemuxedPacket, TrackKind, VideoContainerInfo, VideoConversionContext,
    VideoDemuxStream, VideoDemuxer, VideoMediaSource, VideoTrackConfig,
};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{AudioCodecSummary, VideoCodecId, VideoFormat};

const MAX_FLV_HEADER_OFFSET: u64 = 1_024;
const MAX_PROBE_TAGS: usize = 128;
const MAX_PROBE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 64 * 1024;
const MAX_PACKET_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_FLV_TIMESCALE: u32 = 1_000;

pub struct FlvDemuxer;

impl VideoDemuxer for FlvDemuxer {
    fn format(&self) -> VideoFormat {
        VideoFormat::Flv
    }

    fn open(
        &self,
        input: Box<dyn VideoMediaSource>,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoDemuxStream>> {
        open_flv_demuxer(input, ctx)
    }
}

// ---------------------------------------------------------------------------
// Tag header & AMF0 numeric-only metadata helpers
// ---------------------------------------------------------------------------

struct FlvTagHeader {
    tag_type: u8,
    filtered: bool,
    data_size: u32,
    dts_ms: i64,
}

fn read_flv_tag_header<R: Read + ?Sized>(reader: &mut R) -> Option<FlvTagHeader> {
    let mut hdr = [0u8; 11];
    reader.read_exact(&mut hdr).ok()?;
    let filtered = (hdr[0] & 0x20) != 0;
    let tag_type = hdr[0] & 0x1F;
    let data_size = ((hdr[1] as u32) << 16) | ((hdr[2] as u32) << 8) | (hdr[3] as u32);
    let ts_lo = ((hdr[4] as u32) << 16) | ((hdr[5] as u32) << 8) | (hdr[6] as u32);
    let ts_ext = hdr[7] as u32;
    let dts_ms = ((ts_ext << 24) | ts_lo) as i64;
    Some(FlvTagHeader {
        tag_type,
        filtered,
        data_size,
        dts_ms,
    })
}

fn parse_signed_cts_ms(bytes: &[u8]) -> Option<i64> {
    if bytes.len() < 3 {
        return None;
    }
    let raw = ((bytes[0] as u32) << 16) | ((bytes[1] as u32) << 8) | (bytes[2] as u32);
    let signed = ((raw << 8) as i32) >> 8;
    Some(signed as i64)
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

fn parse_flv_on_metadata(
    data: &[u8],
    width: &mut Option<u32>,
    height: &mut Option<u32>,
    duration_ms: &mut Option<u64>,
    fps: &mut Option<f64>,
) {
    let mut pos = 0usize;
    if data.get(pos) != Some(&0x02) {
        return;
    }
    pos += 1;
    let Some(name) = read_amf0_short_string(data, &mut pos) else {
        return;
    };
    if name != b"onMetaData" {
        return;
    }
    let Some(&val_type) = data.get(pos) else {
        return;
    };
    pos += 1;
    match val_type {
        0x08 => {
            if pos.checked_add(4).is_none_or(|e| e > data.len()) {
                return;
            }
            pos += 4;
            parse_amf0_object_fields(data, &mut pos, 0, width, height, duration_ms, fps);
        }
        0x03 => parse_amf0_object_fields(data, &mut pos, 0, width, height, duration_ms, fps),
        _ => {}
    }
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
                            let ms = value * 1_000.0;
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
                if pos.checked_add(1).is_none_or(|e| e > data.len()) {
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
                let (mut iw, mut ih, mut id, mut ifps) = (None, None, None, None);
                parse_amf0_object_fields(
                    data,
                    pos,
                    depth + 1,
                    &mut iw,
                    &mut ih,
                    &mut id,
                    &mut ifps,
                );
            }
            0x05 | 0x06 => {}
            0x08 => {
                if pos.checked_add(4).is_none_or(|e| e > data.len()) {
                    return;
                }
                *pos += 4;
                let (mut iw, mut ih, mut id, mut ifps) = (None, None, None, None);
                parse_amf0_object_fields(
                    data,
                    pos,
                    depth + 1,
                    &mut iw,
                    &mut ih,
                    &mut id,
                    &mut ifps,
                );
            }
            0x0A => {
                let Some(cnt_bytes) = data.get(*pos..pos.saturating_add(4)) else {
                    return;
                };
                *pos += 4;
                let count =
                    u32::from_be_bytes([cnt_bytes[0], cnt_bytes[1], cnt_bytes[2], cnt_bytes[3]]);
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
                let len =
                    u32::from_be_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]])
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

fn read_tail_timestamp_ms<R: Read + Seek + ?Sized>(
    reader: &mut R,
    tags_start: u64,
    stream_end: u64,
) -> Option<u64> {
    if stream_end.saturating_sub(tags_start) < 15 {
        return None;
    }
    reader.seek(SeekFrom::Start(stream_end - 4)).ok()?;
    let mut prev = [0u8; 4];
    reader.read_exact(&mut prev).ok()?;
    let prev_tag_size = u32::from_be_bytes(prev) as u64;
    if prev_tag_size < 11 {
        return None;
    }
    let last_pos = stream_end.checked_sub(4)?.checked_sub(prev_tag_size)?;
    if last_pos < tags_start {
        return None;
    }
    reader.seek(SeekFrom::Start(last_pos)).ok()?;
    let tag = read_flv_tag_header(reader)?;
    if !matches!(tag.tag_type, 8 | 9 | 18) || 11u64.saturating_add(tag.data_size as u64) != prev_tag_size
    {
        return None;
    }
    (tag.dts_ms > 0).then_some(tag.dts_ms as u64)
}

fn map_enhanced_fourcc(fourcc: &[u8; 4]) -> Option<VideoCodecId> {
    match fourcc {
        b"hvc1" => Some(VideoCodecId::Hevc),
        b"vp09" => Some(VideoCodecId::Vp9),
        b"av01" => Some(VideoCodecId::Av1),
        b"avc1" => Some(VideoCodecId::H264),
        _ => None,
    }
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

fn classic_unsupported_video_label(codec_id: u8) -> String {
    match codec_id {
        2 => "Sorenson H.263".to_string(),
        3 => "ScreenVideo".to_string(),
        4 => "On2 VP6".to_string(),
        5 => "On2 VP6 Alpha".to_string(),
        6 => "ScreenVideo2".to_string(),
        other => format!("FLV#{other}"),
    }
}

fn flv_sound_rate_hz(sound_byte: u8) -> u32 {
    match (sound_byte >> 2) & 0x03 {
        0 => 5_512,
        1 => 11_025,
        2 => 22_050,
        _ => 44_100,
    }
}

fn parse_mp3_rate_channels(bytes: &[u8]) -> Option<(u32, u8)> {
    for i in 0..bytes.len().saturating_sub(3) {
        if bytes[i] == 0xFF && (bytes[i + 1] & 0xE0) == 0xE0 {
            let ver = (bytes[i + 1] >> 3) & 0x03;
            let layer = (bytes[i + 1] >> 1) & 0x03;
            let bitrate = (bytes[i + 2] >> 4) & 0x0F;
            let sr_idx = (bytes[i + 2] >> 2) & 0x03;
            if ver == 1 || layer == 0 || bitrate == 0 || bitrate == 15 || sr_idx == 3 {
                continue;
            }
            let base = match sr_idx {
                0 => 44_100u32,
                1 => 48_000,
                _ => 32_000,
            };
            let sr = match ver {
                3 => base,
                2 => base / 2,
                0 => base / 4,
                _ => continue,
            };
            let ch = if ((bytes[i + 3] >> 6) & 0x03) == 3 {
                1
            } else {
                2
            };
            return Some((sr, ch));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// FLV Demux Stream
// ---------------------------------------------------------------------------

struct FlvDemuxStream {
    input: Box<dyn VideoMediaSource>,
    stream_end: u64,
    info: VideoContainerInfo,
    video_codec: VideoCodecId,
    audio_codec: Option<AudioCodecSummary>,
    audio_sample_rate_hz: u32,
    audio_bytes_per_sample: u32,
    base_dts_ms: Option<i64>,
    audio_pcm_frames_seen: u64,
    eof: bool,
}

impl VideoDemuxStream for FlvDemuxStream {
    fn info(&self) -> &VideoContainerInfo {
        &self.info
    }

    fn next_packet(
        &mut self,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Option<DemuxedPacket>> {
        loop {
            ctx.cancel.check()?;
            if self.eof {
                return Ok(None);
            }
            let pos = self.input.stream_position()?;
            if self.stream_end.saturating_sub(pos) < 11 {
                self.eof = true;
                return Ok(None);
            }
            let Some(tag) = read_flv_tag_header(self.input.as_mut()) else {
                self.eof = true;
                return Ok(None);
            };
            if tag.filtered {
                return Err(ToolkitError::MalformedVideo {
                    format: VideoFormat::Flv,
                    reason: "Encrypted or filtered FLV tags are not supported.".to_string(),
                });
            }
            let payload_len = tag.data_size as usize;
            if payload_len > MAX_PACKET_BYTES {
                return Err(ToolkitError::MalformedVideo {
                    format: VideoFormat::Flv,
                    reason: format!("FLV tag payload ({payload_len} bytes) exceeds safety limit."),
                });
            }
            let payload_start = pos.saturating_add(11);
            let Some(payload_end) = payload_start.checked_add(tag.data_size as u64) else {
                return Err(ToolkitError::MalformedVideo {
                    format: VideoFormat::Flv,
                    reason: "FLV tag offset overflow.".to_string(),
                });
            };
            if payload_end > self.stream_end {
                self.eof = true;
                return Ok(None);
            }
            let next_pos = payload_end.saturating_add(4).min(self.stream_end);

            // Skip script / metadata tags completely (privacy-default stripping).
            if tag.tag_type == 18 || payload_len == 0 {
                self.input.seek(SeekFrom::Start(next_pos))?;
                continue;
            }

            let mut payload = vec![0u8; payload_len];
            self.input.read_exact(&mut payload)?;
            // Tolerate missing trailing 4-byte PreviousTagSize at EOF.
            let _ = self.input.seek(SeekFrom::Start(next_pos));

            match tag.tag_type {
                9 => {
                    let b0 = payload[0];
                    if (b0 & 0x80) != 0 {
                        // Enhanced-RTMP video tag.
                        let frame_type = (b0 >> 4) & 0x07;
                        let packet_type = b0 & 0x0F;
                        if frame_type == 5 || matches!(packet_type, 0 | 2 | 4 | 5) {
                            continue;
                        }
                        if payload.len() < 5 {
                            continue;
                        }
                        let fourcc = [payload[1], payload[2], payload[3], payload[4]];
                        let Some(codec) = map_enhanced_fourcc(&fourcc) else {
                            return Err(ToolkitError::UnsupportedVideoCodec {
                                format: VideoFormat::Flv,
                                codec: format_fourcc(&fourcc),
                            });
                        };
                        if codec != self.video_codec {
                            continue;
                        }
                        let (cts_ms, data_offset) = match (packet_type, &codec) {
                            (1, VideoCodecId::Hevc | VideoCodecId::H264) => {
                                let Some(cts) = payload.get(5..8).and_then(parse_signed_cts_ms) else {
                                    continue;
                                };
                                (cts, 8usize)
                            }
                            (1 | 3, _) => (0, 5usize),
                            _ => continue,
                        };
                        if data_offset >= payload.len() {
                            continue;
                        }
                        let base = *self.base_dts_ms.get_or_insert(tag.dts_ms);
                        let dts_ms = tag.dts_ms.saturating_sub(base);
                        let dts_us = dts_ms.saturating_mul(1_000);
                        let pts_us = dts_ms.saturating_add(cts_ms).saturating_mul(1_000);
                        return Ok(Some(DemuxedPacket {
                            track: TrackKind::Video,
                            pts_us,
                            dts_us,
                            duration_us: None,
                            is_keyframe: frame_type == 1,
                            data: payload[data_offset..].to_vec(),
                        }));
                    } else {
                        // Classic FLV video tag.
                        let frame_type = (b0 >> 4) & 0x0F;
                        let codec_id = b0 & 0x0F;
                        if frame_type == 5 {
                            continue;
                        }
                        if codec_id != 7 {
                            return Err(ToolkitError::UnsupportedVideoCodec {
                                format: VideoFormat::Flv,
                                codec: classic_unsupported_video_label(codec_id),
                            });
                        }
                        if payload.len() <= 5 {
                            continue;
                        }
                        let avc_packet_type = payload[1];
                        if avc_packet_type != 1 {
                            continue; // Skip sequence header (0) and end-of-sequence (2).
                        }
                        let Some(cts_ms) = parse_signed_cts_ms(&payload[2..5]) else {
                            continue;
                        };
                        let base = *self.base_dts_ms.get_or_insert(tag.dts_ms);
                        let dts_ms = tag.dts_ms.saturating_sub(base);
                        let dts_us = dts_ms.saturating_mul(1_000);
                        let pts_us = dts_ms.saturating_add(cts_ms).saturating_mul(1_000);
                        return Ok(Some(DemuxedPacket {
                            track: TrackKind::Video,
                            pts_us,
                            dts_us,
                            duration_us: None,
                            is_keyframe: frame_type == 1,
                            data: payload[5..].to_vec(),
                        }));
                    }
                }
                8 => {
                    let sound_byte = payload[0];
                    let sound_format = sound_byte >> 4;
                    let base = *self.base_dts_ms.get_or_insert(tag.dts_ms);
                    let dts_ms = tag.dts_ms.saturating_sub(base);
                    let dts_us = dts_ms.saturating_mul(1_000);

                    match sound_format {
                        10 => {
                            if payload.len() <= 2 || payload[1] != 1 {
                                continue; // Skip AACPacketType == 0 (AudioSpecificConfig).
                            }
                            let dur_us = (self.audio_sample_rate_hz > 0).then(|| {
                                ((1_024u128).saturating_mul(1_000_000)
                                    / (self.audio_sample_rate_hz as u128))
                                    as u64
                            });
                            return Ok(Some(DemuxedPacket {
                                track: TrackKind::Audio,
                                pts_us: dts_us,
                                dts_us,
                                duration_us: dur_us,
                                is_keyframe: true,
                                data: payload[2..].to_vec(),
                            }));
                        }
                        2 | 14 => {
                            if payload.len() <= 1 {
                                continue;
                            }
                            let data = payload[1..].to_vec();
                            let dur_us = (self.audio_sample_rate_hz > 0).then(|| {
                                let spf = if self.audio_sample_rate_hz >= 32_000 {
                                    1_152u128
                                } else {
                                    576u128
                                };
                                (spf.saturating_mul(1_000_000)
                                    / (self.audio_sample_rate_hz as u128))
                                    as u64
                            });
                            return Ok(Some(DemuxedPacket {
                                track: TrackKind::Audio,
                                pts_us: dts_us,
                                dts_us,
                                duration_us: dur_us,
                                is_keyframe: true,
                                data,
                            }));
                        }
                        0 | 3 => {
                            if payload.len() <= 1 {
                                continue;
                            }
                            let data = payload[1..].to_vec();
                            let frames = if self.audio_bytes_per_sample > 0 {
                                (data.len() as u64) / (self.audio_bytes_per_sample as u64)
                            } else {
                                0
                            };
                            let dur_us = (frames > 0 && self.audio_sample_rate_hz > 0).then(|| {
                                ((frames as u128).saturating_mul(1_000_000)
                                    / (self.audio_sample_rate_hz as u128))
                                    as u64
                            });
                            self.audio_pcm_frames_seen =
                                self.audio_pcm_frames_seen.saturating_add(frames);
                            return Ok(Some(DemuxedPacket {
                                track: TrackKind::Audio,
                                pts_us: dts_us,
                                dts_us,
                                duration_us: dur_us,
                                is_keyframe: true,
                                data,
                            }));
                        }
                        _ => {
                            if matches!(self.audio_codec, Some(AudioCodecSummary::Other(_)) | Some(AudioCodecSummary::Adpcm))
                                && payload.len() > 1
                            {
                                return Ok(Some(DemuxedPacket {
                                    track: TrackKind::Audio,
                                    pts_us: dts_us,
                                    dts_us,
                                    duration_us: None,
                                    is_keyframe: true,
                                    data: payload[1..].to_vec(),
                                }));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn open_flv_demuxer(
    mut input: Box<dyn VideoMediaSource>,
    ctx: &VideoConversionContext<'_>,
) -> ToolkitResult<Box<dyn VideoDemuxStream>> {
    ctx.cancel.check()?;
    let stream_end = input.seek(SeekFrom::End(0))?;
    if stream_end < 12 {
        return Err(ToolkitError::MalformedVideo {
            format: VideoFormat::Flv,
            reason: "File is too small to be a valid FLV or F4V container.".to_string(),
        });
    }

    // Transparently delegate ISOBMFF-based `.f4v` inputs to the ISOBMFF demuxer.
    input.seek(SeekFrom::Start(0))?;
    let mut prefix = [0u8; 12];
    input.read_exact(&mut prefix)?;
    input.seek(SeekFrom::Start(0))?;
    if &prefix[0..4] != b"FLV\x01"
        && matches!(&prefix[4..8], b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free")
    {
        return open_isobmff_demuxer(VideoFormat::Flv, input, ctx);
    }

    if &prefix[0..4] != b"FLV\x01" {
        return Err(ToolkitError::MalformedVideo {
            format: VideoFormat::Flv,
            reason: "Missing FLV header signature.".to_string(),
        });
    }
    let flags = prefix[4];
    if (flags & 0xFA) != 0 {
        return Err(ToolkitError::MalformedVideo {
            format: VideoFormat::Flv,
            reason: "Invalid FLV header flags byte.".to_string(),
        });
    }
    let data_offset = u32::from_be_bytes([prefix[5], prefix[6], prefix[7], prefix[8]]) as u64;
    if !(9..=MAX_FLV_HEADER_OFFSET).contains(&data_offset) {
        return Err(ToolkitError::MalformedVideo {
            format: VideoFormat::Flv,
            reason: "Invalid FLV header data offset.".to_string(),
        });
    }
    let tags_start = data_offset
        .checked_add(4)
        .filter(|&p| p <= stream_end)
        .ok_or_else(|| ToolkitError::MalformedVideo {
            format: VideoFormat::Flv,
            reason: "FLV header extends past end of file.".to_string(),
        })?;

    input.seek(SeekFrom::Start(tags_start))?;

    let mut meta_width: Option<u32> = None;
    let mut meta_height: Option<u32> = None;
    let mut meta_duration_ms: Option<u64> = None;
    let mut meta_fps: Option<f64> = None;

    let mut video_codec: Option<VideoCodecId> = None;
    let mut video_config = Vec::new();
    let mut coded_width = 0u32;
    let mut coded_height = 0u32;
    let mut video_fps: Option<f64> = None;
    let mut unsupported_video: Option<String> = None;

    let mut audio_cfg: Option<AudioTrackConfig> = None;
    let mut fallback_aac_sound_byte: Option<u8> = None;
    let mut audio_bytes_per_sample = 0u32;
    let mut bytes_scanned = 0u64;

    for _ in 0..MAX_PROBE_TAGS {
        ctx.cancel.check()?;
        if bytes_scanned >= MAX_PROBE_BYTES {
            break;
        }
        let pos = input.stream_position()?;
        if stream_end.saturating_sub(pos) < 11 {
            break;
        }
        let Some(tag) = read_flv_tag_header(input.as_mut()) else {
            break;
        };
        if tag.filtered {
            return Err(ToolkitError::MalformedVideo {
                format: VideoFormat::Flv,
                reason: "Encrypted or filtered FLV tags are not supported.".to_string(),
            });
        }
        let payload_start = pos.saturating_add(11);
        let Some(payload_end) = payload_start
            .checked_add(tag.data_size as u64)
            .filter(|&p| p <= stream_end)
        else {
            break;
        };
        let next_pos = payload_end.saturating_add(4).min(stream_end);

        match tag.tag_type {
            18 if tag.data_size > 0 && (tag.data_size as usize) <= MAX_METADATA_BYTES => {
                let mut buf = vec![0u8; tag.data_size as usize];
                if input.read_exact(&mut buf).is_ok() {
                    parse_flv_on_metadata(
                        &buf,
                        &mut meta_width,
                        &mut meta_height,
                        &mut meta_duration_ms,
                        &mut meta_fps,
                    );
                }
            }
            9 if tag.data_size > 0 && (video_codec.is_none() || video_config.is_empty()) => {
                let read_len = (tag.data_size as usize).min(256 * 1024);
                let mut buf = vec![0u8; read_len];
                if input.read_exact(&mut buf).is_ok() {
                    let b0 = buf[0];
                    if (b0 & 0x80) != 0 {
                        let frame_type = (b0 >> 4) & 0x07;
                        let packet_type = b0 & 0x0F;
                        if frame_type != 5 && buf.len() >= 5 {
                            let fourcc = [buf[1], buf[2], buf[3], buf[4]];
                            match map_enhanced_fourcc(&fourcc) {
                                Some(codec) => {
                                    if packet_type == 0 && buf.len() > 5 {
                                        let cfg = buf[5..].to_vec();
                                        if codec == VideoCodecId::H264 {
                                            if let Some(avcc) = AvccConfig::parse(&cfg) {
                                                if let Some(sps) = avcc.first_sps_info() {
                                                    coded_width = sps.width;
                                                    coded_height = sps.height;
                                                    video_fps = sps.fps;
                                                }
                                            }
                                        }
                                        video_config = cfg;
                                    }
                                    video_codec = Some(codec);
                                }
                                None => {
                                    unsupported_video = Some(format_fourcc(&fourcc));
                                }
                            }
                        }
                    } else {
                        let frame_type = (b0 >> 4) & 0x0F;
                        let codec_id = b0 & 0x0F;
                        if frame_type != 5 {
                            if codec_id == 7 {
                                if buf.len() > 5 && buf[1] == 0 {
                                    let cfg = buf[5..].to_vec();
                                    if let Some(avcc) = AvccConfig::parse(&cfg) {
                                        if let Some(sps) = avcc.first_sps_info() {
                                            coded_width = sps.width;
                                            coded_height = sps.height;
                                            video_fps = sps.fps;
                                        }
                                    }
                                    video_config = cfg;
                                }
                                video_codec = Some(VideoCodecId::H264);
                            } else {
                                unsupported_video = Some(classic_unsupported_video_label(codec_id));
                            }
                        }
                    }
                }
            }
            8 if tag.data_size > 0 && audio_cfg.is_none() => {
                let read_len = (tag.data_size as usize).min(64 * 1024);
                let mut buf = vec![0u8; read_len];
                if input.read_exact(&mut buf).is_ok() {
                    let sound_byte = buf[0];
                    let sound_format = sound_byte >> 4;
                    let is_16bit = (sound_byte & 0x02) != 0;
                    let is_stereo = (sound_byte & 0x01) != 0;
                    let channels = if is_stereo { 2u8 } else { 1u8 };
                    let flv_sr = flv_sound_rate_hz(sound_byte);

                    match sound_format {
                        10 => {
                            // Never trust dummy FLV 44.1 kHz / stereo flags for AAC — read AudioSpecificConfig.
                            if buf.len() > 2 && buf[1] == 0 {
                                let asc = buf[2..].to_vec();
                                let (asc_sr, asc_ch) = parse_aac_asc_rate_channels(&asc);
                                audio_cfg = Some(AudioTrackConfig {
                                    codec: AudioCodecSummary::Aac,
                                    sample_rate_hz: asc_sr.unwrap_or(flv_sr),
                                    channels: asc_ch.unwrap_or(channels),
                                    bits_per_sample: None,
                                    codec_config: asc,
                                });
                            } else if fallback_aac_sound_byte.is_none() {
                                fallback_aac_sound_byte = Some(sound_byte);
                            }
                        }
                        2 | 14 => {
                            let fallback = if sound_format == 14 {
                                (8_000, channels)
                            } else {
                                (flv_sr, channels)
                            };
                            let (sr, ch) =
                                parse_mp3_rate_channels(&buf[1..]).unwrap_or(fallback);
                            audio_cfg = Some(AudioTrackConfig {
                                codec: AudioCodecSummary::Mp3,
                                sample_rate_hz: sr,
                                channels: ch,
                                bits_per_sample: None,
                                codec_config: Vec::new(),
                            });
                        }
                        0 | 3 => {
                            let bits = if is_16bit { 16u8 } else { 8u8 };
                            let tag_bytes = if !is_16bit {
                                b"u8  ".to_vec()
                            } else if sound_format == 3 {
                                b"sowt".to_vec()
                            } else {
                                b"twos".to_vec()
                            };
                            audio_bytes_per_sample = (channels as u32) * ((bits as u32) / 8);
                            audio_cfg = Some(AudioTrackConfig {
                                codec: AudioCodecSummary::Pcm,
                                sample_rate_hz: flv_sr,
                                channels,
                                bits_per_sample: Some(bits),
                                codec_config: tag_bytes,
                            });
                        }
                        1 => {
                            audio_cfg = Some(AudioTrackConfig {
                                codec: AudioCodecSummary::Adpcm,
                                sample_rate_hz: flv_sr,
                                channels,
                                bits_per_sample: None,
                                codec_config: Vec::new(),
                            });
                        }
                        4..=6 => {
                            audio_cfg = Some(AudioTrackConfig {
                                codec: AudioCodecSummary::Other("Nellymoser".to_string()),
                                sample_rate_hz: flv_sr,
                                channels: 1,
                                bits_per_sample: None,
                                codec_config: Vec::new(),
                            });
                        }
                        7 | 8 => {
                            audio_cfg = Some(AudioTrackConfig {
                                codec: AudioCodecSummary::Other("G.711".to_string()),
                                sample_rate_hz: 8_000,
                                channels: 1,
                                bits_per_sample: Some(8),
                                codec_config: Vec::new(),
                            });
                        }
                        11 => {
                            audio_cfg = Some(AudioTrackConfig {
                                codec: AudioCodecSummary::Other("Speex".to_string()),
                                sample_rate_hz: 16_000,
                                channels: 1,
                                bits_per_sample: None,
                                codec_config: Vec::new(),
                            });
                        }
                        other => {
                            audio_cfg = Some(AudioTrackConfig {
                                codec: AudioCodecSummary::Other(format!("FLV#{other}")),
                                sample_rate_hz: flv_sr,
                                channels,
                                bits_per_sample: None,
                                codec_config: Vec::new(),
                            });
                        }
                    }
                }
            }
            _ => {}
        }

        bytes_scanned = bytes_scanned.saturating_add(11 + tag.data_size as u64 + 4);
        if video_codec.is_some()
            && (audio_cfg.is_some() || (flags & 0x04) == 0)
            && (meta_duration_ms.is_some() || coded_width > 0)
        {
            break;
        }
        if input.seek(SeekFrom::Start(next_pos)).is_err() {
            break;
        }
    }

    let Some(vcodec) = video_codec else {
        if let Some(unsupported) = unsupported_video {
            return Err(ToolkitError::UnsupportedVideoCodec {
                format: VideoFormat::Flv,
                codec: unsupported,
            });
        }
        return Err(ToolkitError::NoVideoTrack {
            format: VideoFormat::Flv,
        });
    };

    // Fallback synthesized ASC if AAC frames appeared without a sequence header.
    if audio_cfg.is_none() {
        if let Some(sb) = fallback_aac_sound_byte {
            let sr = flv_sound_rate_hz(sb);
            let ch = if (sb & 0x01) != 0 { 2u8 } else { 1u8 };
            let asc = audio_specific_config_bytes(sr, ch as u16);
            audio_cfg = Some(AudioTrackConfig {
                codec: AudioCodecSummary::Aac,
                sample_rate_hz: sr,
                channels: ch,
                bits_per_sample: None,
                codec_config: asc,
            });
        }
    }

    if coded_width == 0 || coded_height == 0 {
        if let (Some(w), Some(h)) = (meta_width, meta_height) {
            coded_width = w;
            coded_height = h;
        }
    }
    if video_fps.is_none() {
        video_fps = meta_fps;
    }

    let tail_ts_ms = read_tail_timestamp_ms(input.as_mut(), tags_start, stream_end);
    let duration_ms = match (tail_ts_ms, meta_duration_ms) {
        (Some(ts), _) => Some(ts),
        (None, dur) => dur,
    };

    input.seek(SeekFrom::Start(tags_start))?;

    let video_track = VideoTrackConfig {
        codec: vcodec.clone(),
        coded_width,
        coded_height,
        rotation_degrees: 0,
        fps: video_fps,
        timescale: DEFAULT_FLV_TIMESCALE,
        codec_config: video_config,
    };

    let audio_codec = audio_cfg.as_ref().map(|a| a.codec.clone());
    let audio_sample_rate_hz = audio_cfg.as_ref().map_or(0, |a| a.sample_rate_hz);

    Ok(Box::new(FlvDemuxStream {
        input,
        stream_end,
        info: VideoContainerInfo {
            format: VideoFormat::Flv,
            duration_ms,
            video_track: Some(video_track),
            audio_track: audio_cfg,
        },
        video_codec: vcodec,
        audio_codec,
        audio_sample_rate_hz,
        audio_bytes_per_sample,
        base_dts_ms: None,
        audio_pcm_frames_seen: 0,
        eof: false,
    }))
}
