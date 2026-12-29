//! Pure-Rust H.264 / AVC frame decoder and encoder backed by `rusty_h264`.

use std::collections::VecDeque;

use rusty_h264::{Decoder, Encoder, EncoderConfig, YuvFrame};

use crate::engines::video::frame::{pack_yuv420_if_strided, yuv420_from_strided_u8};
use crate::engines::video::nal_bitstream::{
    annexb_sample_to_avcc, avcc_sample_to_annexb, is_annexb_stream, parse_h264_sps,
    split_annexb_nalus, AvccConfig, H264_NAL_AUD, H264_NAL_IDR, H264_NAL_PPS, H264_NAL_SLICE,
    H264_NAL_SPS,
};
use crate::engines::video::{
    DemuxedPacket, TrackKind, VideoConversionContext, VideoFrameDecodeSession, VideoFrameDecoder,
    VideoFrameEncodeSession, VideoFrameEncoder, VideoQualityPreset, VideoTrackConfig, Yuv420Frame,
};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{VideoCodecId, VideoFormat};

const MAX_H264_REORDER: usize = 16;
const H264_TIMESCALE: u32 = 90_000;

pub struct H264FrameDecoder;
pub struct H264FrameEncoder;

struct PendingH264Frame {
    poc: i32,
    pts_us: i64,
    frame: Yuv420Frame,
}

struct H264DecodeSession {
    decoder: Decoder,
    avcc: Option<AvccConfig>,
    is_baseline: bool,
    reorder: Vec<PendingH264Frame>,
}

fn h264_malformed(reason: String) -> ToolkitError {
    ToolkitError::MalformedVideo {
        format: VideoFormat::Mp4,
        reason,
    }
}

fn build_param_set_annexb(avcc: &AvccConfig) -> Vec<u8> {
    let mut out = Vec::new();
    for sps in &avcc.sps_list {
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(sps);
    }
    for pps in &avcc.pps_list {
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(pps);
    }
    out
}

impl H264DecodeSession {
    fn drain_sorted(&mut self) -> Vec<Yuv420Frame> {
        self.reorder
            .sort_by_key(|entry| (entry.poc, entry.pts_us));
        self.reorder.drain(..).map(|entry| entry.frame).collect()
    }
}

impl VideoFrameDecoder for H264FrameDecoder {
    fn codec(&self) -> VideoCodecId {
        VideoCodecId::H264
    }

    fn open(
        &self,
        config: &VideoTrackConfig,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoFrameDecodeSession>> {
        ctx.cancel.check()?;
        let mut decoder = Decoder::new();
        let avcc = AvccConfig::parse(&config.codec_config);
        let is_baseline = avcc.as_ref().is_some_and(|a| a.profile_idc == 66);

        if let Some(ref cfg) = avcc {
            for sps in &cfg.sps_list {
                if let Some(info) = parse_h264_sps(sps) {
                    ctx.limits.validate_dimensions(info.width, info.height)?;
                    ctx.limits
                        .validate_dimensions(info.coded_width, info.coded_height)?;
                }
            }
            let params = build_param_set_annexb(cfg);
            if !params.is_empty() {
                let _ = decoder.decode(&params);
            }
        }

        Ok(Box::new(H264DecodeSession {
            decoder,
            avcc,
            is_baseline,
            reorder: Vec::new(),
        }))
    }
}

impl VideoFrameDecodeSession for H264DecodeSession {
    fn push_packet(
        &mut self,
        packet: &DemuxedPacket,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<Yuv420Frame>> {
        ctx.cancel.check()?;
        if packet.data.is_empty() {
            return Ok(Vec::new());
        }

        let annexb = if let Some(ref avcc) = self.avcc {
            if let Some(converted) = avcc_sample_to_annexb(&packet.data, avcc, false) {
                converted
            } else if is_annexb_stream(&packet.data) {
                packet.data.clone()
            } else {
                return Err(h264_malformed(
                    "Invalid length-prefixed H.264 sample.".to_string(),
                ));
            }
        } else {
            packet.data.clone()
        };

        let nalus = split_annexb_nalus(&annexb);
        let mut has_vcl = false;
        let mut is_idr = false;
        let mut switched_to_baseline = false;
        for nalu in &nalus {
            let nt = nalu[0] & 0x1F;
            if nt == H264_NAL_SPS {
                if let Some(info) = parse_h264_sps(nalu) {
                    ctx.limits.validate_dimensions(info.width, info.height)?;
                    ctx.limits
                        .validate_dimensions(info.coded_width, info.coded_height)?;
                }
                if let Some(&profile) = nalu.get(1) {
                    if profile == 66 && !self.is_baseline {
                        switched_to_baseline = true;
                    }
                    self.is_baseline = profile == 66;
                }
            } else if nt == H264_NAL_IDR {
                has_vcl = true;
                is_idr = true;
            } else if matches!(nt, H264_NAL_SLICE..=4) {
                has_vcl = true;
            }
        }

        let mut emitted = Vec::new();
        if (is_idr || switched_to_baseline) && !self.reorder.is_empty() {
            emitted.extend(self.drain_sorted());
        }

        let decoded = self
            .decoder
            .decode(&annexb)
            .map_err(|err| h264_malformed(format!("H.264 decode error: {err}")))?;

        let Some(yuv) = decoded else {
            let _ = has_vcl;
            return Ok(emitted);
        };

        let w = u32::try_from(yuv.width)
            .map_err(|_| h264_malformed("Decoded H.264 frame width overflow.".to_string()))?;
        let h = u32::try_from(yuv.height)
            .map_err(|_| h264_malformed("Decoded H.264 frame height overflow.".to_string()))?;
        let frame = yuv420_from_strided_u8(
            w,
            h,
            &yuv.y,
            &yuv.u,
            &yuv.v,
            yuv.width,
            yuv.chroma_width(),
            yuv.chroma_width(),
            packet.pts_us,
            packet.duration_us,
            ctx.limits,
        )?;

        if self.is_baseline {
            emitted.push(frame);
        } else {
            let poc = self.decoder.last_poc();
            self.reorder.push(PendingH264Frame {
                poc,
                pts_us: packet.pts_us,
                frame,
            });
            if self.reorder.len() > MAX_H264_REORDER {
                if let Some(min_idx) = self
                    .reorder
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, entry)| (entry.poc, entry.pts_us))
                    .map(|(i, _)| i)
                {
                    emitted.push(self.reorder.remove(min_idx).frame);
                }
            }
        }

        Ok(emitted)
    }

    fn flush(&mut self, ctx: &VideoConversionContext<'_>) -> ToolkitResult<Vec<Yuv420Frame>> {
        ctx.cancel.check()?;
        Ok(self.drain_sorted())
    }
}

fn quality_to_qp(quality: VideoQualityPreset) -> u8 {
    match quality {
        VideoQualityPreset::High => 20,
        VideoQualityPreset::Auto | VideoQualityPreset::Balanced => 25,
        VideoQualityPreset::Compact => 31,
    }
}

fn level_idc_for_size(width: u32, height: u32) -> u8 {
    let pixels = (width as u64).saturating_mul(height as u64);
    if pixels > 1_920 * 1_088 {
        51
    } else if pixels > 1_280 * 720 {
        40
    } else if pixels > 720 * 576 {
        31
    } else {
        30
    }
}

/// Splits a concatenated Annex-B byte buffer into individual picture access units.
fn split_annexb_access_units(bytes: &[u8]) -> Vec<Vec<u8>> {
    let nalus = split_annexb_nalus(bytes);
    if nalus.is_empty() {
        return Vec::new();
    }

    let mut aus = Vec::new();
    let mut cur = Vec::new();
    let mut cur_has_vcl = false;

    for nalu in nalus {
        let nt = nalu[0] & 0x1F;
        let is_vcl = matches!(nt, H264_NAL_SLICE..=H264_NAL_IDR);
        let is_first_slice = is_vcl && nalu.get(1).is_some_and(|&b| (b & 0x80) != 0);
        let is_delim = matches!(nt, H264_NAL_AUD | H264_NAL_SPS | H264_NAL_PPS);

        if cur_has_vcl && (is_delim || is_first_slice) {
            aus.push(core::mem::take(&mut cur));
            cur_has_vcl = false;
        }
        cur.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        cur.extend_from_slice(nalu);
        if is_vcl {
            cur_has_vcl = true;
        }
    }
    if cur_has_vcl && !cur.is_empty() {
        aus.push(cur);
    }
    aus
}

struct H264EncodeSession {
    encoder: Encoder,
    track_config: VideoTrackConfig,
    width: usize,
    height: usize,
    pending_pts: VecDeque<(i64, Option<u64>)>,
    last_pts_us: i64,
    default_dur_us: u64,
}

impl H264EncodeSession {
    fn convert_annexb_output(&mut self, bytes: &[u8]) -> ToolkitResult<Vec<DemuxedPacket>> {
        if bytes.is_empty() {
            return Ok(Vec::new());
        }
        let aus = split_annexb_access_units(bytes);
        let mut packets = Vec::with_capacity(aus.len());
        for au in aus {
            let res = annexb_sample_to_avcc(&au, 4, true)
                .ok_or_else(|| h264_malformed("Failed to frame encoded H.264 access unit.".to_string()))?;

            if self.track_config.codec_config.is_empty() && !res.sps_list.is_empty() {
                let sps_refs: Vec<&[u8]> = res.sps_list.iter().map(Vec::as_slice).collect();
                let pps_refs: Vec<&[u8]> = res.pps_list.iter().map(Vec::as_slice).collect();
                if let Some(avcc) = AvccConfig::from_sps_pps(&sps_refs, &pps_refs, 4) {
                    if let Some(avcc_bytes) = avcc.to_bytes() {
                        self.track_config.codec_config = avcc_bytes;
                    }
                }
            }

            if res.data.is_empty() {
                continue;
            }
            let (pts_us, dur_opt) = self
                .pending_pts
                .pop_front()
                .unwrap_or((self.last_pts_us, Some(self.default_dur_us)));
            self.last_pts_us = pts_us
                .saturating_add(dur_opt.unwrap_or(self.default_dur_us).min(i64::MAX as u64) as i64);
            packets.push(DemuxedPacket {
                track: TrackKind::Video,
                pts_us,
                dts_us: pts_us,
                duration_us: dur_opt.or(Some(self.default_dur_us)),
                is_keyframe: res.is_keyframe,
                data: res.data,
            });
        }
        Ok(packets)
    }
}

impl VideoFrameEncoder for H264FrameEncoder {
    fn codec(&self) -> VideoCodecId {
        VideoCodecId::H264
    }

    fn open(
        &self,
        width: u32,
        height: u32,
        fps: f64,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoFrameEncodeSession>> {
        ctx.cancel.check()?;
        ctx.limits.validate_dimensions(width, height)?;
        if width < 2 || height < 2 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(h264_malformed(
                "H.264 encoder requires even dimensions >= 2.".to_string(),
            ));
        }
        let safe_fps = if fps.is_finite() && fps > 0.0 {
            fps.clamp(1.0, 120.0)
        } else {
            30.0
        };

        let mut cfg = EncoderConfig::new(width as usize, height as usize);
        cfg.qp = quality_to_qp(ctx.options.quality);
        cfg.gop_size = ((safe_fps * 2.0).round() as u32).clamp(1, 240);
        cfg.framerate = safe_fps as f32;
        cfg.level_idc = level_idc_for_size(width, height);
        cfg.bframes = 0;
        cfg.mbtree = false;
        cfg.scenecut = 0;

        let encoder = Encoder::new(cfg)
            .map_err(|err| h264_malformed(format!("Failed to initialize H.264 encoder: {err}")))?;

        let track_config = VideoTrackConfig {
            codec: VideoCodecId::H264,
            coded_width: width,
            coded_height: height,
            rotation_degrees: 0,
            fps: Some(safe_fps),
            timescale: H264_TIMESCALE,
            codec_config: Vec::new(),
        };

        Ok(Box::new(H264EncodeSession {
            encoder,
            track_config,
            width: width as usize,
            height: height as usize,
            pending_pts: VecDeque::new(),
            last_pts_us: 0,
            default_dur_us: (1_000_000.0 / safe_fps).round().max(1.0) as u64,
        }))
    }
}

impl VideoFrameEncodeSession for H264EncodeSession {
    fn track_config(&self) -> &VideoTrackConfig {
        &self.track_config
    }

    fn push_frame(
        &mut self,
        frame: &Yuv420Frame,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<DemuxedPacket>> {
        ctx.cancel.check()?;
        let packed = pack_yuv420_if_strided(frame)?;
        let yuv = YuvFrame {
            width: self.width,
            height: self.height,
            y: packed.y_plane.clone(),
            u: packed.u_plane.clone(),
            v: packed.v_plane.clone(),
        };
        if yuv.width != packed.width as usize || yuv.height != packed.height as usize || !yuv.is_valid() {
            return Err(h264_malformed(
                "Input frame dimensions do not match H.264 encoder configuration.".to_string(),
            ));
        }

        self.pending_pts.push_back((frame.pts_us, frame.duration_us));
        let annexb = self
            .encoder
            .try_encode(&yuv)
            .map_err(|err| h264_malformed(format!("H.264 encode error: {err}")))?;
        self.convert_annexb_output(&annexb)
    }

    fn finish(mut self: Box<Self>, ctx: &VideoConversionContext<'_>) -> ToolkitResult<Vec<DemuxedPacket>> {
        ctx.cancel.check()?;
        let annexb = self
            .encoder
            .try_flush()
            .map_err(|err| h264_malformed(format!("H.264 flush error: {err}")))?;
        self.convert_annexb_output(&annexb)
    }
}
