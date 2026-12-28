//! Pure-Rust HEVC / H.265 rescue frame decoder backed by `heifer-hevc-dec`.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use heifer_hevc_dec::{DecodeOptions, Error as HevcError, Frame as HevcFrame, SequenceDecoder};

use crate::engines::video::frame::yuv420_from_u16_planes;
use crate::engines::video::nal_bitstream::{
    hvcc_sample_to_annexb, is_annexb_stream, split_annexb_nalus, HvccConfig,
};
use crate::engines::video::{
    DemuxedPacket, VideoConversionContext, VideoFrameDecodeSession, VideoFrameDecoder,
    VideoSafetyLimits, VideoTrackConfig, Yuv420Frame,
};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{VideoCodecId, VideoFormat};

const MAX_HEVC_PTS_QUEUE: usize = 64;

pub struct HevcFrameDecoder;

struct HevcDecodeSession {
    decoder: SequenceDecoder,
    hvcc: Option<HvccConfig>,
    pts_heap: BinaryHeap<Reverse<(i64, Option<u64>)>>,
    last_pts_us: i64,
}

fn build_hvcc_param_annexb(hvcc: &HvccConfig) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in hvcc
        .vps_list
        .iter()
        .chain(&hvcc.sps_list)
        .chain(&hvcc.pps_list)
    {
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(nal);
    }
    out
}

fn convert_hevc_frame(
    f: &HevcFrame,
    pts_us: i64,
    duration_us: Option<u64>,
    limits: &VideoSafetyLimits,
) -> ToolkitResult<Yuv420Frame> {
    let w = f.widths[0];
    let h = f.heights[0];
    yuv420_from_u16_planes(
        w,
        h,
        &f.planes[0],
        &f.planes[1],
        &f.planes[2],
        w as usize,
        f.widths[1] as usize,
        f.widths[2] as usize,
        f.bit_depth[0],
        f.bit_depth[1],
        f.chroma_format,
        f.full_range,
        pts_us,
        duration_us,
        limits,
    )
}

fn map_hevc_error(err: HevcError, limits: &VideoSafetyLimits) -> ToolkitError {
    match err {
        HevcError::Cancelled => ToolkitError::Canceled,
        HevcError::Unimplemented(msg) if msg.contains("larger than the configured size limit") => {
            ToolkitError::VideoDimensionsTooLarge {
                width: 0,
                height: 0,
                max_dimension: limits.max_dimension,
                max_pixels: limits.max_pixels,
            }
        }
        other => ToolkitError::MalformedVideo {
            format: VideoFormat::Mov,
            reason: format!("HEVC decode error: {other}"),
        },
    }
}

impl VideoFrameDecoder for HevcFrameDecoder {
    fn codec(&self) -> VideoCodecId {
        VideoCodecId::Hevc
    }

    fn open(
        &self,
        config: &VideoTrackConfig,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoFrameDecodeSession>> {
        ctx.cancel.check()?;
        if ctx.limits.max_pixels == 0 {
            return Err(ToolkitError::VideoDimensionsTooLarge {
                width: 0,
                height: 0,
                max_dimension: ctx.limits.max_dimension,
                max_pixels: 0,
            });
        }
        let opts = DecodeOptions::new()
            .with_max_threads(1)
            .with_max_pixels(ctx.limits.max_pixels);
        let mut decoder = SequenceDecoder::new(opts);
        decoder.set_cancel(ctx.cancel.as_atomic());

        let hvcc = HvccConfig::parse(&config.codec_config);
        if let Some(ref cfg) = hvcc {
            let params = build_hvcc_param_annexb(cfg);
            if !params.is_empty() {
                decoder
                    .add_parameter_sets(&params)
                    .map_err(|err| map_hevc_error(err, ctx.limits))?;
            }
        }

        Ok(Box::new(HevcDecodeSession {
            decoder,
            hvcc,
            pts_heap: BinaryHeap::new(),
            last_pts_us: 0,
        }))
    }
}

impl VideoFrameDecodeSession for HevcDecodeSession {
    fn push_packet(
        &mut self,
        packet: &DemuxedPacket,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<Yuv420Frame>> {
        ctx.cancel.check()?;
        if packet.data.is_empty() {
            return Ok(Vec::new());
        }

        let annexb = if let Some(ref hvcc) = self.hvcc {
            if let Some(converted) = hvcc_sample_to_annexb(&packet.data, hvcc, true) {
                converted
            } else if is_annexb_stream(&packet.data) {
                packet.data.clone()
            } else {
                return Err(ToolkitError::MalformedVideo {
                    format: VideoFormat::Mov,
                    reason: "Invalid length-prefixed HEVC sample.".to_string(),
                });
            }
        } else {
            packet.data.clone()
        };

        let has_base_vcl = split_annexb_nalus(&annexb).iter().any(|nal| {
            if nal.len() < 2 {
                return false;
            }
            let nal_type = (nal[0] >> 1) & 0x3F;
            let layer_id = ((nal[0] & 0x01) << 5) | (nal[1] >> 3);
            nal_type <= 31 && layer_id == 0
        });

        if !has_base_vcl {
            let _ = self.decoder.add_parameter_sets(&annexb);
            return Ok(Vec::new());
        }

        let decoded_frames = match self.decoder.decode_in_display_order(&annexb) {
            Ok(frames) => frames,
            Err(HevcError::Unimplemented(msg)) if msg.contains("RASL") => {
                return Ok(Vec::new());
            }
            Err(err) => return Err(map_hevc_error(err, ctx.limits)),
        };

        self.pts_heap
            .push(Reverse((packet.pts_us, packet.duration_us)));
        while self.pts_heap.len() > MAX_HEVC_PTS_QUEUE {
            let _ = self.pts_heap.pop();
        }

        let mut out = Vec::with_capacity(decoded_frames.len());
        for frame in decoded_frames {
            let (pts_us, duration_us) = self
                .pts_heap
                .pop()
                .map(|Reverse(v)| v)
                .unwrap_or((self.last_pts_us, packet.duration_us));
            self.last_pts_us = pts_us;
            out.push(convert_hevc_frame(&frame, pts_us, duration_us, ctx.limits)?);
        }
        Ok(out)
    }

    fn flush(&mut self, ctx: &VideoConversionContext<'_>) -> ToolkitResult<Vec<Yuv420Frame>> {
        ctx.cancel.check()?;
        let remaining = self.decoder.flush();
        let mut out = Vec::with_capacity(remaining.len());
        for frame in remaining {
            let (pts_us, duration_us) = self
                .pts_heap
                .pop()
                .map(|Reverse(v)| v)
                .unwrap_or((self.last_pts_us, None));
            self.last_pts_us = pts_us;
            out.push(convert_hevc_frame(&frame, pts_us, duration_us, ctx.limits)?);
        }
        Ok(out)
    }
}
