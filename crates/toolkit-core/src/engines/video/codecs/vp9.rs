//! Pure-Rust VP9 frame decoder and encoder backed by `rusty_vp9`.

use std::collections::VecDeque;

use rusty_vp9::{DecodedFrame, Error as Vp9Error, Vp9Decoder, Vp9Encoder, Vp9EncoderConfig};

use crate::engines::video::frame::{
    pack_yuv420_if_strided, yuv420_from_strided_u8, yuv420_from_u16_planes,
};
use crate::engines::video::{
    DemuxedPacket, TrackKind, VideoConversionContext, VideoFrameDecodeSession, VideoFrameDecoder,
    VideoFrameEncodeSession, VideoFrameEncoder, VideoQualityPreset, VideoTrackConfig, Yuv420Frame,
};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{VideoCodecId, VideoFormat};

const VP9_TIMESCALE: u32 = 1_000_000;
const VP9_DEFAULT_SPEED: u32 = 5;

pub struct Vp9FrameDecoder;
pub struct Vp9FrameEncoder;

struct Vp9DecodeSession {
    decoder: Vp9Decoder,
    last_duration_us: Option<u64>,
    ref_dims: [(u32, u32); 8],
}

struct Vp9BitReader<'a> {
    bytes: &'a [u8],
    bit_pos: usize,
}

impl<'a> Vp9BitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7 - (self.bit_pos % 8);
        let b = *self.bytes.get(byte_idx)?;
        self.bit_pos = self.bit_pos.checked_add(1)?;
        Some(((b >> bit_idx) & 1) as u32)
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
}

fn vp9_skip_color_config(br: &mut Vp9BitReader<'_>, profile: u32) -> Option<()> {
    if profile >= 2 {
        let _ten_or_twelve_bit = br.read_bit()?;
    }
    let color_space = br.read_bits(3)?;
    if color_space != 7 {
        let _color_range = br.read_bit()?;
        if profile == 1 || profile == 3 {
            let _subsampling_x = br.read_bit()?;
            let _subsampling_y = br.read_bit()?;
            let _reserved_zero = br.read_bit()?;
        }
    } else if profile == 1 || profile == 3 {
        let _reserved_zero = br.read_bit()?;
    }
    Some(())
}

fn split_vp9_superframe_checked(data: &[u8]) -> ToolkitResult<Vec<&[u8]>> {
    if data.len() >= 2 {
        let marker = data[data.len() - 1];
        if (marker & 0xE0) == 0xC0 {
            let bytes_per_size = (((marker >> 3) & 0x03) + 1) as usize;
            let frame_count = ((marker & 0x07) + 1) as usize;
            let index_sz = 2usize
                .checked_add(frame_count.saturating_mul(bytes_per_size))
                .ok_or_else(|| vp9_malformed("VP9 superframe index overflow.".to_string()))?;
            if data.len() >= index_sz && data[data.len() - index_sz] == marker {
                let payload_len = data.len() - index_sz;
                let sizes_start = payload_len + 1;
                let mut frames = Vec::with_capacity(frame_count);
                let mut offset = 0usize;
                for i in 0..frame_count {
                    let entry_start = sizes_start + i * bytes_per_size;
                    let mut sz = 0usize;
                    for b in 0..bytes_per_size {
                        let byte = *data.get(entry_start + b).ok_or_else(|| {
                            vp9_malformed("Truncated VP9 superframe size entry.".to_string())
                        })?;
                        sz |= (byte as usize) << (b * 8);
                    }
                    // Reject 32-bit overflow or out-of-bounds spans before invoking `rusty_vp9`.
                    let end = offset.checked_add(sz).ok_or_else(|| {
                        vp9_malformed("VP9 superframe frame size overflow.".to_string())
                    })?;
                    if sz == 0 || end > payload_len {
                        return Err(vp9_malformed(
                            "VP9 superframe entry extends past packet bounds.".to_string(),
                        ));
                    }
                    let slice = data.get(offset..end).ok_or_else(|| {
                        vp9_malformed("VP9 superframe slice out of bounds.".to_string())
                    })?;
                    frames.push(slice);
                    offset = end;
                }
                return Ok(frames);
            }
        }
    }
    Ok(vec![data])
}

fn validate_vp9_subframe_header(
    subframe: &[u8],
    ref_dims: &mut [(u32, u32); 8],
    limits: &crate::engines::video::VideoSafetyLimits,
) -> ToolkitResult<()> {
    let mut br = Vp9BitReader::new(subframe);
    let Some(frame_marker) = br.read_bits(2) else {
        return Ok(());
    };
    if frame_marker != 2 {
        return Err(vp9_malformed("Invalid VP9 frame marker.".to_string()));
    }
    let Some(profile_low) = br.read_bit() else {
        return Ok(());
    };
    let Some(profile_high) = br.read_bit() else {
        return Ok(());
    };
    let profile = (profile_high << 1) | profile_low;
    if profile == 3 && br.read_bit().is_none() {
        return Ok(());
    }
    let Some(show_existing_frame) = br.read_bit() else {
        return Ok(());
    };
    if show_existing_frame == 1 {
        let Some(idx) = br.read_bits(3) else {
            return Ok(());
        };
        let (w, h) = ref_dims[idx as usize];
        if w > 0 && h > 0 {
            limits.validate_dimensions(w, h)?;
        }
        return Ok(());
    }
    let Some(frame_type) = br.read_bit() else {
        return Ok(());
    };
    let Some(show_frame) = br.read_bit() else {
        return Ok(());
    };
    let Some(error_resilient_mode) = br.read_bit() else {
        return Ok(());
    };

    if frame_type == 0 {
        let Some(sync) = br.read_bits(24) else {
            return Ok(());
        };
        if sync != 0x49_83_42 {
            return Err(vp9_malformed("Invalid VP9 keyframe sync code.".to_string()));
        }
        if vp9_skip_color_config(&mut br, profile).is_none() {
            return Ok(());
        }
        let (Some(w_m1), Some(h_m1)) = (br.read_bits(16), br.read_bits(16)) else {
            return Ok(());
        };
        let w = w_m1.saturating_add(1);
        let h = h_m1.saturating_add(1);
        limits.validate_dimensions(w, h)?;
        ref_dims.fill((w, h));
        return Ok(());
    }

    let intra_only = if show_frame == 0 {
        let Some(flag) = br.read_bit() else {
            return Ok(());
        };
        flag
    } else {
        0
    };
    if error_resilient_mode == 0 && br.read_bits(2).is_none() {
        return Ok(());
    }
    if intra_only == 1 {
        let Some(sync) = br.read_bits(24) else {
            return Ok(());
        };
        if sync != 0x49_83_42 {
            return Err(vp9_malformed("Invalid VP9 intra-only sync code.".to_string()));
        }
        if profile > 0 && vp9_skip_color_config(&mut br, profile).is_none() {
            return Ok(());
        }
        let Some(refresh_flags) = br.read_bits(8) else {
            return Ok(());
        };
        let (Some(w_m1), Some(h_m1)) = (br.read_bits(16), br.read_bits(16)) else {
            return Ok(());
        };
        let w = w_m1.saturating_add(1);
        let h = h_m1.saturating_add(1);
        limits.validate_dimensions(w, h)?;
        for (slot, dim) in ref_dims.iter_mut().enumerate() {
            if (refresh_flags & (1u32 << slot)) != 0 {
                *dim = (w, h);
            }
        }
        return Ok(());
    }

    let Some(refresh_flags) = br.read_bits(8) else {
        return Ok(());
    };
    let mut ref_idxs = [0usize; 3];
    for slot in &mut ref_idxs {
        let Some(idx) = br.read_bits(3) else {
            return Ok(());
        };
        let Some(_) = br.read_bit() else {
            return Ok(());
        };
        *slot = idx as usize;
    }
    let mut resolved_dims: Option<(u32, u32)> = None;
    for &idx in &ref_idxs {
        let Some(found) = br.read_bit() else {
            return Ok(());
        };
        if found == 1 {
            let dims = ref_dims[idx];
            if dims.0 > 0 && dims.1 > 0 {
                resolved_dims = Some(dims);
            }
            break;
        }
    }
    let (w, h) = match resolved_dims {
        Some(dims) => dims,
        None => {
            let (Some(w_m1), Some(h_m1)) = (br.read_bits(16), br.read_bits(16)) else {
                return Ok(());
            };
            (w_m1.saturating_add(1), h_m1.saturating_add(1))
        }
    };
    limits.validate_dimensions(w, h)?;
    for (slot, dim) in ref_dims.iter_mut().enumerate() {
        if (refresh_flags & (1u32 << slot)) != 0 {
            *dim = (w, h);
        }
    }
    Ok(())
}

fn vp9_malformed(reason: String) -> ToolkitError {
    ToolkitError::MalformedVideo {
        format: VideoFormat::Webm,
        reason,
    }
}

fn decode_le_u16_plane(bytes: &[u8], stride_bytes: usize, width: usize, height: usize) -> ToolkitResult<Vec<u16>> {
    let min_row_bytes = width
        .checked_mul(2)
        .ok_or_else(|| vp9_malformed("VP9 plane width overflow.".to_string()))?;
    if stride_bytes < min_row_bytes {
        return Err(vp9_malformed("VP9 16-bit plane stride is smaller than row width.".to_string()));
    }
    let out_len = width
        .checked_mul(height)
        .ok_or_else(|| vp9_malformed("VP9 16-bit plane size overflow.".to_string()))?;
    let mut out = Vec::with_capacity(out_len);
    for row in 0..height {
        let start = row
            .checked_mul(stride_bytes)
            .ok_or_else(|| vp9_malformed("VP9 16-bit row offset overflow.".to_string()))?;
        let end = start
            .checked_add(min_row_bytes)
            .ok_or_else(|| vp9_malformed("VP9 16-bit row end overflow.".to_string()))?;
        let slice = bytes
            .get(start..end)
            .ok_or_else(|| vp9_malformed("VP9 16-bit plane is truncated.".to_string()))?;
        for pair in slice.as_chunks::<2>().0 {
            out.push(u16::from_le_bytes(*pair));
        }
    }
    Ok(out)
}

fn vp9_decoded_to_yuv420(
    df: DecodedFrame,
    fallback_pts_us: i64,
    duration_us: Option<u64>,
    ctx: &VideoConversionContext<'_>,
) -> ToolkitResult<Yuv420Frame> {
    ctx.limits.validate_dimensions(df.width, df.height)?;
    let pts_us = df.pts.unwrap_or(fallback_pts_us);

    if df.planes.len() < 3 || df.strides.len() < 3 {
        return Err(vp9_malformed("VP9 decoded frame is missing Y/U/V planes.".to_string()));
    }

    let w = df.width as usize;
    let h = df.height as usize;

    // Fast path for standard Profile 0 8-bit 4:2:0 frames.
    if df.bit_depth == 8 && df.subsampling_x == 1 && df.subsampling_y == 1 {
        return yuv420_from_strided_u8(
            df.width,
            df.height,
            &df.planes[0],
            &df.planes[1],
            &df.planes[2],
            df.strides[0],
            df.strides[1],
            df.strides[2],
            pts_us,
            duration_us,
            ctx.limits,
        );
    }

    // Subsampling mapping: (1, 1) => 4:2:0, (1, 0) => 4:2:2, (0, 0) => 4:4:4,
    // (0, 1) => rare 4:4:0 (averaged horizontally to 4:2:0 below).
    let (cw, ch) = match (df.subsampling_x, df.subsampling_y) {
        (1, 1) => (w.div_ceil(2), h.div_ceil(2)),
        (1, 0) => (w.div_ceil(2), h),
        (0, 1) => (w, h.div_ceil(2)),
        (0, 0) => (w, h),
        _ => {
            return Err(vp9_malformed(format!(
                "Unsupported VP9 chroma subsampling ({}, {}).",
                df.subsampling_x, df.subsampling_y
            )));
        }
    };

    let (y_u16, u_u16, v_u16) = if df.bit_depth > 8 {
        let y = decode_le_u16_plane(&df.planes[0], df.strides[0], w, h)?;
        let u = decode_le_u16_plane(&df.planes[1], df.strides[1], cw, ch)?;
        let v = decode_le_u16_plane(&df.planes[2], df.strides[2], cw, ch)?;
        (y, u, v)
    } else {
        let copy_u8_to_u16 = |plane: &[u8], stride: usize, pw: usize, ph: usize| -> ToolkitResult<Vec<u16>> {
            if stride < pw {
                return Err(vp9_malformed("VP9 8-bit plane stride is smaller than width.".to_string()));
            }
            let out_len = pw
                .checked_mul(ph)
                .ok_or_else(|| vp9_malformed("VP9 8-bit plane size overflow.".to_string()))?;
            let mut out = Vec::with_capacity(out_len);
            for row in 0..ph {
                let start = row
                    .checked_mul(stride)
                    .ok_or_else(|| vp9_malformed("VP9 8-bit row offset overflow.".to_string()))?;
                let end = start
                    .checked_add(pw)
                    .ok_or_else(|| vp9_malformed("VP9 8-bit row end overflow.".to_string()))?;
                let slice = plane
                    .get(start..end)
                    .ok_or_else(|| vp9_malformed("VP9 8-bit plane is truncated.".to_string()))?;
                out.extend(slice.iter().map(|&b| b as u16));
            }
            Ok(out)
        };
        let y = copy_u8_to_u16(&df.planes[0], df.strides[0], w, h)?;
        let u = copy_u8_to_u16(&df.planes[1], df.strides[1], cw, ch)?;
        let v = copy_u8_to_u16(&df.planes[2], df.strides[2], cw, ch)?;
        (y, u, v)
    };

    let bit_depth = df.bit_depth.clamp(8, 12) as u8;
    if df.subsampling_x == 0 && df.subsampling_y == 1 {
        // Horizontal 2-pixel average converts rare 4:4:0 into 4:2:0.
        let dst_cw = w.div_ceil(2);
        let c_len = dst_cw
            .checked_mul(ch)
            .ok_or_else(|| vp9_malformed("VP9 4:4:0 chroma buffer overflow.".to_string()))?;
        let mut u_420 = Vec::with_capacity(c_len);
        let mut v_420 = Vec::with_capacity(c_len);
        for row in 0..ch {
            let base = row * cw;
            for cx in 0..dst_cw {
                let x0 = cx * 2;
                let x1 = (x0 + 1).min(cw.saturating_sub(1));
                let ua = (u_u16[base + x0] as u32 + u_u16[base + x1] as u32).div_ceil(2) as u16;
                let va = (v_u16[base + x0] as u32 + v_u16[base + x1] as u32).div_ceil(2) as u16;
                u_420.push(ua);
                v_420.push(va);
            }
        }
        return yuv420_from_u16_planes(
            df.width,
            df.height,
            &y_u16,
            &u_420,
            &v_420,
            w,
            dst_cw,
            dst_cw,
            bit_depth,
            bit_depth,
            1,
            false,
            pts_us,
            duration_us,
            ctx.limits,
        );
    }

    let chroma_format = match (df.subsampling_x, df.subsampling_y) {
        (1, 1) => 1,
        (1, 0) => 2,
        _ => 3,
    };

    yuv420_from_u16_planes(
        df.width,
        df.height,
        &y_u16,
        &u_u16,
        &v_u16,
        w,
        cw,
        cw,
        bit_depth,
        bit_depth,
        chroma_format,
        false,
        pts_us,
        duration_us,
        ctx.limits,
    )
}

impl Vp9DecodeSession {
    fn drain_visible(
        &mut self,
        fallback_pts_us: i64,
        duration_us: Option<u64>,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<Yuv420Frame>> {
        let mut out = Vec::new();
        loop {
            ctx.cancel.check()?;
            match self.decoder.next_frame() {
                Ok(frame) => {
                    out.push(vp9_decoded_to_yuv420(frame, fallback_pts_us, duration_us, ctx)?);
                }
                Err(Vp9Error::Again) | Err(Vp9Error::Eof) => break,
                Err(err) => {
                    return Err(vp9_malformed(format!("VP9 decode error: {err}")));
                }
            }
        }
        Ok(out)
    }
}

impl VideoFrameDecoder for Vp9FrameDecoder {
    fn codec(&self) -> VideoCodecId {
        VideoCodecId::Vp9
    }

    fn open(
        &self,
        _config: &VideoTrackConfig,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoFrameDecodeSession>> {
        ctx.cancel.check()?;
        Ok(Box::new(Vp9DecodeSession {
            decoder: Vp9Decoder::new(),
            last_duration_us: None,
            ref_dims: [(0, 0); 8],
        }))
    }
}

impl VideoFrameDecodeSession for Vp9DecodeSession {
    fn push_packet(
        &mut self,
        packet: &DemuxedPacket,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<Yuv420Frame>> {
        ctx.cancel.check()?;
        if packet.data.is_empty() {
            return Ok(Vec::new());
        }
        self.last_duration_us = packet.duration_us;
        for subframe in split_vp9_superframe_checked(&packet.data)? {
            validate_vp9_subframe_header(subframe, &mut self.ref_dims, ctx.limits)?;
        }
        self.decoder
            .push(&packet.data, Some(packet.pts_us))
            .map_err(|err| vp9_malformed(format!("VP9 packet error: {err}")))?;
        self.drain_visible(packet.pts_us, packet.duration_us, ctx)
    }

    fn flush(&mut self, ctx: &VideoConversionContext<'_>) -> ToolkitResult<Vec<Yuv420Frame>> {
        ctx.cancel.check()?;
        self.decoder.flush();
        self.drain_visible(0, self.last_duration_us, ctx)
    }
}

fn quality_to_crf(quality: VideoQualityPreset) -> u32 {
    match quality {
        VideoQualityPreset::High => 24,
        VideoQualityPreset::Auto | VideoQualityPreset::Balanced => 33,
        VideoQualityPreset::Compact => 44,
    }
}

fn vp9_level_for_size(width: u32, height: u32) -> u8 {
    let pixels = (width as u64).saturating_mul(height as u64);
    if pixels > 1_920 * 1_088 {
        50
    } else if pixels > 1_280 * 720 {
        40
    } else if pixels > 720 * 576 {
        31
    } else {
        30
    }
}

fn build_vp9_mkv_codec_private(width: u32, height: u32) -> Vec<u8> {
    let level = vp9_level_for_size(width, height);
    // Profile 0, level, 8-bit depth, 4:2:0 vertical chroma subsampling.
    vec![1, 1, 0, 2, 1, level, 3, 1, 8, 4, 1, 1]
}

struct Vp9EncodeSession {
    encoder: Vp9Encoder,
    track_config: VideoTrackConfig,
    width: u32,
    height: u32,
    pending_pts: VecDeque<(i64, Option<u64>)>,
    last_pts_us: i64,
    default_dur_us: u64,
}

impl Vp9EncodeSession {
    fn drain_packets(&mut self, ctx: &VideoConversionContext<'_>) -> ToolkitResult<Vec<DemuxedPacket>> {
        let mut out = Vec::new();
        loop {
            ctx.cancel.check()?;
            match self.encoder.next_packet() {
                Ok(pkt) => {
                    let (fallback_pts, dur_opt) = self
                        .pending_pts
                        .pop_front()
                        .unwrap_or((self.last_pts_us, Some(self.default_dur_us)));
                    let pts_us = pkt.pts.unwrap_or(fallback_pts);
                    let dur_us = dur_opt.unwrap_or(self.default_dur_us);
                    self.last_pts_us = pts_us.saturating_add(dur_us.min(i64::MAX as u64) as i64);
                    let is_keyframe = pkt.keyframe
                        || pkt
                            .data
                            .first()
                            .is_some_and(|&b| (b >> 6) == 2 && (b & 0x0C) == 0);
                    out.push(DemuxedPacket {
                        track: TrackKind::Video,
                        pts_us,
                        dts_us: pts_us,
                        duration_us: Some(dur_us),
                        is_keyframe,
                        data: pkt.data,
                    });
                }
                Err(Vp9Error::Again) | Err(Vp9Error::Eof) => break,
                Err(err) => {
                    return Err(vp9_malformed(format!("VP9 encode error: {err}")));
                }
            }
        }
        Ok(out)
    }
}

impl VideoFrameEncoder for Vp9FrameEncoder {
    fn codec(&self) -> VideoCodecId {
        VideoCodecId::Vp9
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
            return Err(vp9_malformed(
                "VP9 encoder requires even dimensions >= 2.".to_string(),
            ));
        }

        let safe_fps = if fps.is_finite() && fps > 0.0 {
            fps.clamp(1.0, 120.0)
        } else {
            30.0
        };
        let keyframe_interval = ((safe_fps * 2.0).round() as u32).clamp(1, 240);

        let mut encoder = Vp9Encoder::default();
        encoder
            .configure(&Vp9EncoderConfig {
                crf: Some(quality_to_crf(ctx.options.quality)),
                speed: Some(VP9_DEFAULT_SPEED),
                lag: Some(0), // Disable multi-frame lookahead for bounded O(1) memory streaming.
                fps: Some(safe_fps),
                keyframe_interval: Some(keyframe_interval),
                ..Vp9EncoderConfig::default()
            })
            .map_err(|err| vp9_malformed(format!("Failed to configure VP9 encoder: {err}")))?;

        let track_config = VideoTrackConfig {
            codec: VideoCodecId::Vp9,
            coded_width: width,
            coded_height: height,
            rotation_degrees: 0,
            fps: Some(safe_fps),
            timescale: VP9_TIMESCALE,
            codec_config: build_vp9_mkv_codec_private(width, height),
        };

        Ok(Box::new(Vp9EncodeSession {
            encoder,
            track_config,
            width,
            height,
            pending_pts: VecDeque::new(),
            last_pts_us: 0,
            default_dur_us: (1_000_000.0 / safe_fps).round().max(1.0) as u64,
        }))
    }
}

impl VideoFrameEncodeSession for Vp9EncodeSession {
    fn track_config(&self) -> &VideoTrackConfig {
        &self.track_config
    }

    fn push_frame(
        &mut self,
        frame: &Yuv420Frame,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<DemuxedPacket>> {
        ctx.cancel.check()?;
        if frame.width != self.width || frame.height != self.height {
            return Err(vp9_malformed(
                "Input frame dimensions do not match VP9 encoder configuration.".to_string(),
            ));
        }
        let packed = pack_yuv420_if_strided(frame)?;
        self.pending_pts.push_back((frame.pts_us, frame.duration_us));
        self.encoder
            .push_frame(
                [&packed.y_plane, &packed.u_plane, &packed.v_plane],
                [packed.y_stride, packed.u_stride, packed.v_stride],
                self.width,
                self.height,
            )
            .map_err(|err| vp9_malformed(format!("VP9 frame encode error: {err}")))?;
        self.drain_packets(ctx)
    }

    fn finish(mut self: Box<Self>, ctx: &VideoConversionContext<'_>) -> ToolkitResult<Vec<DemuxedPacket>> {
        ctx.cancel.check()?;
        self.encoder.flush();
        self.drain_packets(ctx)
    }
}
