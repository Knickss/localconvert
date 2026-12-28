//! Canonical rotation normalization, aspect-ratio downscaling, even-dimension alignment,
//! and constant-memory timestamp-driven A/V trim & CFR frame pacing.

use crate::engines::video::frame::pack_yuv420_if_strided;
use crate::engines::video::{
    RgbaFrame, VideoResolutionPreset, VideoSafetyLimits, VideoTrimRange, Yuv420Frame,
};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::VideoFormat;

const MAX_DUPLICATE_GAP_FRAMES: usize = 600;

/// Pre-decode dimension and duration validation against `VideoSafetyLimits`.
pub fn validate_video_input(
    coded_width: u32,
    coded_height: u32,
    duration_ms: Option<u64>,
    limits: &VideoSafetyLimits,
) -> ToolkitResult<()> {
    if coded_width > limits.max_dimension || coded_height > limits.max_dimension {
        return Err(ToolkitError::VideoDimensionsTooLarge {
            width: coded_width,
            height: coded_height,
            max_dimension: limits.max_dimension,
            max_pixels: limits.max_pixels,
        });
    }
    if coded_width > 0 && coded_height > 0 {
        limits.validate_dimensions(coded_width, coded_height)?;
    }
    if let Some(dur_ms) = duration_ms {
        limits.validate_duration_ms(dur_ms)?;
    }
    Ok(())
}

/// Validated absolute trim bounds in microseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedTrim {
    pub start_us: i64,
    pub end_us: Option<i64>,
}

/// Validates a trim range against syntax rules and (when known) total source duration.
pub fn validate_trim_against_duration(
    trim: Option<VideoTrimRange>,
    duration_ms: Option<u64>,
) -> ToolkitResult<Option<ResolvedTrim>> {
    let Some(range) = trim else {
        return Ok(None);
    };
    if range.is_empty() {
        return Ok(None);
    }
    range.validate()?;

    let start_ms = range.start_ms.unwrap_or(0);
    if let Some(dur_ms) = duration_ms.filter(|&d| d > 0) {
        if start_ms >= dur_ms {
            return Err(ToolkitError::InvalidVideoTrimRange {
                start_ms,
                end_ms: range.end_ms,
            });
        }
    }

    let start_us = start_ms.saturating_mul(1_000).min(i64::MAX as u64) as i64;
    let end_us = range
        .end_ms
        .map(|ms| ms.saturating_mul(1_000).min(i64::MAX as u64) as i64);
    Ok(Some(ResolvedTrim { start_us, end_us }))
}

/// Normalizes rotation degrees to `0`, `90`, `180`, or `270`.
pub const fn normalize_rotation(rotation_degrees: u16) -> u16 {
    let snapped = ((rotation_degrees % 360) + 45) / 90;
    (snapped % 4) * 90
}

/// Computes canonical upright display dimensions after applying clockwise `tkhd` rotation.
pub const fn upright_dimensions(coded_w: u32, coded_h: u32, rotation_degrees: u16) -> (u32, u32) {
    match normalize_rotation(rotation_degrees) {
        90 | 270 => (coded_h, coded_w),
        _ => (coded_w, coded_h),
    }
}

fn malformed_transform(reason: &str) -> ToolkitError {
    ToolkitError::MalformedVideo {
        format: VideoFormat::Mp4,
        reason: reason.to_string(),
    }
}

fn rotate_plane_u8(src: &[u8], w: usize, h: usize, stride: usize, rotation: u16) -> ToolkitResult<Vec<u8>> {
    if stride < w {
        return Err(malformed_transform("Source plane stride is smaller than width."));
    }
    let out_len = w
        .checked_mul(h)
        .ok_or_else(|| malformed_transform("Rotated plane buffer overflow."))?;
    let mut dst = vec![0u8; out_len];
    match rotation {
        90 => {
            for y in 0..h {
                let start = y
                    .checked_mul(stride)
                    .ok_or_else(|| malformed_transform("Source plane offset overflow."))?;
                let end = start
                    .checked_add(w)
                    .ok_or_else(|| malformed_transform("Source plane end overflow."))?;
                let row = src
                    .get(start..end)
                    .ok_or_else(|| malformed_transform("Source plane truncated during 90° rotate."))?;
                let dst_x = h - 1 - y;
                for (x, &px) in row.iter().enumerate() {
                    dst[x * h + dst_x] = px;
                }
            }
        }
        180 => {
            for y in 0..h {
                let start = y
                    .checked_mul(stride)
                    .ok_or_else(|| malformed_transform("Source plane offset overflow."))?;
                let end = start
                    .checked_add(w)
                    .ok_or_else(|| malformed_transform("Source plane end overflow."))?;
                let row = src
                    .get(start..end)
                    .ok_or_else(|| malformed_transform("Source plane truncated during 180° rotate."))?;
                let dst_y = h - 1 - y;
                let dst_base = dst_y * w;
                for (x, &px) in row.iter().enumerate() {
                    dst[dst_base + (w - 1 - x)] = px;
                }
            }
        }
        270 => {
            for y in 0..h {
                let start = y
                    .checked_mul(stride)
                    .ok_or_else(|| malformed_transform("Source plane offset overflow."))?;
                let end = start
                    .checked_add(w)
                    .ok_or_else(|| malformed_transform("Source plane end overflow."))?;
                let row = src
                    .get(start..end)
                    .ok_or_else(|| malformed_transform("Source plane truncated during 270° rotate."))?;
                for (x, &px) in row.iter().enumerate() {
                    let dst_y = w - 1 - x;
                    dst[dst_y * h + y] = px;
                }
            }
        }
        _ => {
            for y in 0..h {
                let start = y
                    .checked_mul(stride)
                    .ok_or_else(|| malformed_transform("Source plane offset overflow."))?;
                let end = start
                    .checked_add(w)
                    .ok_or_else(|| malformed_transform("Source plane end overflow."))?;
                let row = src
                    .get(start..end)
                    .ok_or_else(|| malformed_transform("Source plane truncated during copy."))?;
                dst[y * w..(y + 1) * w].copy_from_slice(row);
            }
        }
    }
    Ok(dst)
}

/// Rotates a `Yuv420Frame` clockwise into canonical upright orientation.
pub fn rotate_yuv420(frame: &Yuv420Frame, rotation_degrees: u16) -> ToolkitResult<Yuv420Frame> {
    if frame.width == 0 || frame.height == 0 {
        return Err(malformed_transform("YUV frame dimensions must be non-zero."));
    }
    let rot = normalize_rotation(rotation_degrees);
    if rot == 0 {
        return Ok(pack_yuv420_if_strided(frame)?.into_owned());
    }

    let w = frame.width as usize;
    let h = frame.height as usize;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    let (dst_w, dst_h) = match rot {
        90 | 270 => (frame.height, frame.width),
        _ => (frame.width, frame.height),
    };
    let dst_cw = (dst_w as usize).div_ceil(2);

    let y_plane = rotate_plane_u8(&frame.y_plane, w, h, frame.y_stride, rot)?;
    let u_plane = rotate_plane_u8(&frame.u_plane, cw, ch, frame.u_stride, rot)?;
    let v_plane = rotate_plane_u8(&frame.v_plane, cw, ch, frame.v_stride, rot)?;

    Ok(Yuv420Frame {
        width: dst_w,
        height: dst_h,
        y_plane,
        u_plane,
        v_plane,
        y_stride: dst_w as usize,
        u_stride: dst_cw,
        v_stride: dst_cw,
        pts_us: frame.pts_us,
        duration_us: frame.duration_us,
    })
}

/// Rotates an `RgbaFrame` clockwise into canonical upright orientation.
pub fn rotate_rgba(frame: &RgbaFrame, rotation_degrees: u16) -> ToolkitResult<RgbaFrame> {
    let rot = normalize_rotation(rotation_degrees);
    if rot == 0 {
        return Ok(frame.clone());
    }
    let w = frame.width as usize;
    let h = frame.height as usize;
    let out_len = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| malformed_transform("Rotated RGBA buffer overflow."))?;
    if frame.pixels.len() != out_len {
        return Err(malformed_transform("RGBA buffer length does not match dimensions."));
    }

    let (dst_w, dst_h) = match rot {
        90 | 270 => (frame.height, frame.width),
        _ => (frame.width, frame.height),
    };
    let mut dst = vec![0u8; out_len];
    match rot {
        90 => {
            for y in 0..h {
                let dst_x = h - 1 - y;
                for x in 0..w {
                    let s = (y * w + x) * 4;
                    let d = (x * h + dst_x) * 4;
                    dst[d..d + 4].copy_from_slice(&frame.pixels[s..s + 4]);
                }
            }
        }
        180 => {
            for y in 0..h {
                let dst_y = h - 1 - y;
                for x in 0..w {
                    let s = (y * w + x) * 4;
                    let d = (dst_y * w + (w - 1 - x)) * 4;
                    dst[d..d + 4].copy_from_slice(&frame.pixels[s..s + 4]);
                }
            }
        }
        270 => {
            for y in 0..h {
                for x in 0..w {
                    let s = (y * w + x) * 4;
                    let d = ((w - 1 - x) * h + y) * 4;
                    dst[d..d + 4].copy_from_slice(&frame.pixels[s..s + 4]);
                }
            }
        }
        _ => {}
    }

    let mut out = RgbaFrame::new(dst_w, dst_h, dst, frame.pts_us)
        .ok_or_else(|| malformed_transform("Failed to construct rotated RGBA frame."))?;
    out.duration_us = frame.duration_us;
    Ok(out)
}

/// Computes target output dimensions preserving aspect ratio, swapping preset bounds for portrait
/// videos, never upscaling, and aligning to even integers when `require_even` is true.
pub fn compute_target_dimensions(
    upright_w: u32,
    upright_h: u32,
    resolution: VideoResolutionPreset,
    require_even: bool,
    limits: &VideoSafetyLimits,
) -> ToolkitResult<(u32, u32)> {
    if upright_w == 0 || upright_h == 0 {
        return Err(malformed_transform("Video frame dimensions must be non-zero."));
    }

    let (mut w, mut h) = if let Some((box_long, box_short)) = resolution.max_bounds() {
        let (max_w, max_h) = if upright_h > upright_w {
            (box_short, box_long)
        } else {
            (box_long, box_short)
        };
        if upright_w > max_w || upright_h > max_h {
            let scale = (max_w as f64 / upright_w as f64).min(max_h as f64 / upright_h as f64);
            let sw = ((upright_w as f64) * scale).round().clamp(1.0, max_w as f64) as u32;
            let sh = ((upright_h as f64) * scale).round().clamp(1.0, max_h as f64) as u32;
            (sw, sh)
        } else {
            (upright_w, upright_h)
        }
    } else {
        (upright_w, upright_h)
    };

    if require_even {
        let max_even = (limits.max_dimension & !1).max(2);
        w = w.saturating_add(1).min(max_even) & !1;
        h = h.saturating_add(1).min(max_even) & !1;
        w = w.max(2);
        h = h.max(2);

        while (w as u64).saturating_mul(h as u64) > limits.max_pixels && (w > 2 || h > 2) {
            if w >= h && w > 2 {
                w -= 2;
            } else if h > 2 {
                h -= 2;
            } else {
                break;
            }
        }
    }

    limits.validate_dimensions(w, h)?;
    Ok((w, h))
}

/// Computes target dimensions for animated GIF output. When `resolution` is `Original`, caps
/// output proportionally to `limits.max_default_gif_width` without upscaling.
pub fn compute_gif_target_dimensions(
    upright_w: u32,
    upright_h: u32,
    resolution: VideoResolutionPreset,
    limits: &VideoSafetyLimits,
) -> ToolkitResult<(u32, u32)> {
    if resolution != VideoResolutionPreset::Original {
        return compute_target_dimensions(upright_w, upright_h, resolution, false, limits);
    }
    if upright_w == 0 || upright_h == 0 {
        return Err(malformed_transform("GIF frame dimensions must be non-zero."));
    }
    let cap = limits.max_default_gif_width.min(limits.max_dimension).max(1);
    let (w, h) = if upright_w > cap || upright_h > cap {
        let scale = (cap as f64 / upright_w as f64).min(cap as f64 / upright_h as f64);
        let sw = ((upright_w as f64) * scale).round().clamp(1.0, cap as f64) as u32;
        let sh = ((upright_h as f64) * scale).round().clamp(1.0, cap as f64) as u32;
        (sw, sh)
    } else {
        (upright_w, upright_h)
    };
    limits.validate_dimensions(w, h)?;
    Ok((w, h))
}

fn resample_axis_1d_into(
    src: &[u8],
    src_len: usize,
    src_stride: usize,
    dst: &mut [u8],
    dst_len: usize,
    dst_stride: usize,
) {
    if src_len == 0 || dst_len == 0 {
        return;
    }
    if src_len == dst_len {
        for i in 0..dst_len {
            dst[i * dst_stride] = src[i * src_stride];
        }
        return;
    }
    if src_len > dst_len {
        // Area-box averaging for crisp alias-free downscaling.
        let scale = src_len as f64 / dst_len as f64;
        for i in 0..dst_len {
            let start = (i as f64) * scale;
            let end = ((i + 1) as f64) * scale;
            let first = start.floor() as usize;
            let last = (end.ceil() as usize).min(src_len);
            let mut sum = 0.0f64;
            let mut weight_sum = 0.0f64;
            for sx in first..last {
                let s0 = sx as f64;
                let s1 = (sx + 1) as f64;
                let w = end.min(s1) - start.max(s0);
                if w > 0.0 {
                    sum += (src[sx * src_stride] as f64) * w;
                    weight_sum += w;
                }
            }
            let val = if weight_sum > 0.0 {
                (sum / weight_sum).round().clamp(0.0, 255.0) as u8
            } else {
                src[first.min(src_len - 1) * src_stride]
            };
            dst[i * dst_stride] = val;
        }
    } else {
        // Bilinear interpolation for upscaling (e.g., odd -> even +1px alignment).
        let max_src = (src_len - 1) as f64;
        let step = if dst_len > 1 {
            max_src / ((dst_len - 1) as f64)
        } else {
            0.0
        };
        for i in 0..dst_len {
            let pos = (i as f64 * step).clamp(0.0, max_src);
            let x0 = pos.floor() as usize;
            let x1 = (x0 + 1).min(src_len - 1);
            let frac = pos - (x0 as f64);
            let v0 = src[x0 * src_stride] as f64;
            let v1 = src[x1 * src_stride] as f64;
            dst[i * dst_stride] = (v0 + (v1 - v0) * frac).round().clamp(0.0, 255.0) as u8;
        }
    }
}

fn resize_plane_u8(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    src_stride: usize,
    dst_w: usize,
    dst_h: usize,
) -> ToolkitResult<Vec<u8>> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return Err(malformed_transform("Plane resize dimensions must be non-zero."));
    }
    if src_stride < src_w {
        return Err(malformed_transform("Source plane stride is smaller than width."));
    }
    let out_len = dst_w
        .checked_mul(dst_h)
        .ok_or_else(|| malformed_transform("Resized plane buffer overflow."))?;
    let mut dst = vec![0u8; out_len];

    if src_w == dst_w && src_h == dst_h {
        for y in 0..src_h {
            let start = y
                .checked_mul(src_stride)
                .ok_or_else(|| malformed_transform("Source plane offset overflow."))?;
            let end = start
                .checked_add(src_w)
                .ok_or_else(|| malformed_transform("Source plane end overflow."))?;
            let row = src
                .get(start..end)
                .ok_or_else(|| malformed_transform("Source plane truncated during resize."))?;
            dst[y * dst_w..(y + 1) * dst_w].copy_from_slice(row);
        }
        return Ok(dst);
    }

    // Horizontal pass into an intermediate buffer of size (dst_w * src_h).
    let mid_len = dst_w
        .checked_mul(src_h)
        .ok_or_else(|| malformed_transform("Intermediate resize buffer overflow."))?;
    let mut mid = vec![0u8; mid_len];
    for y in 0..src_h {
        let start = y
            .checked_mul(src_stride)
            .ok_or_else(|| malformed_transform("Source plane offset overflow."))?;
        let end = start
            .checked_add(src_w)
            .ok_or_else(|| malformed_transform("Source plane end overflow."))?;
        let src_row = src
            .get(start..end)
            .ok_or_else(|| malformed_transform("Source plane truncated during horizontal resize."))?;
        let mid_row = &mut mid[y * dst_w..(y + 1) * dst_w];
        resample_axis_1d_into(src_row, src_w, 1, mid_row, dst_w, 1);
    }

    if src_h == dst_h {
        return Ok(mid);
    }

    // Vertical pass column-by-column reusing a single column buffer for cache-friendly O(H) scratch.
    for x in 0..dst_w {
        resample_axis_1d_into(&mid[x..], src_h, dst_w, &mut dst[x..], dst_h, dst_w);
    }
    Ok(dst)
}

/// Resizes a `Yuv420Frame` directly in planar YUV space using separable area/bilinear filtering.
pub fn resize_yuv420(
    frame: &Yuv420Frame,
    target_w: u32,
    target_h: u32,
) -> ToolkitResult<Yuv420Frame> {
    if frame.width == target_w && frame.height == target_h {
        return Ok(pack_yuv420_if_strided(frame)?.into_owned());
    }
    let src_w = frame.width as usize;
    let src_h = frame.height as usize;
    let src_cw = src_w.div_ceil(2);
    let src_ch = src_h.div_ceil(2);
    let dst_w = target_w as usize;
    let dst_h = target_h as usize;
    let dst_cw = dst_w.div_ceil(2);
    let dst_ch = dst_h.div_ceil(2);

    let y_plane = resize_plane_u8(&frame.y_plane, src_w, src_h, frame.y_stride, dst_w, dst_h)?;
    let u_plane = resize_plane_u8(
        &frame.u_plane,
        src_cw,
        src_ch,
        frame.u_stride,
        dst_cw,
        dst_ch,
    )?;
    let v_plane = resize_plane_u8(
        &frame.v_plane,
        src_cw,
        src_ch,
        frame.v_stride,
        dst_cw,
        dst_ch,
    )?;

    Ok(Yuv420Frame {
        width: target_w,
        height: target_h,
        y_plane,
        u_plane,
        v_plane,
        y_stride: dst_w,
        u_stride: dst_cw,
        v_stride: dst_cw,
        pts_us: frame.pts_us,
        duration_us: frame.duration_us,
    })
}

/// Resizes an `RgbaFrame` using separable area/bilinear filtering per channel (reused by Phase 5 GIF).
pub fn resize_rgba(frame: &RgbaFrame, target_w: u32, target_h: u32) -> ToolkitResult<RgbaFrame> {
    if frame.width == target_w && frame.height == target_h {
        return Ok(frame.clone());
    }
    let src_w = frame.width as usize;
    let src_h = frame.height as usize;
    let dst_w = target_w as usize;
    let dst_h = target_h as usize;
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return Err(malformed_transform("RGBA resize dimensions must be non-zero."));
    }
    let src_expected = src_w
        .checked_mul(src_h)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| malformed_transform("RGBA source buffer overflow."))?;
    if frame.pixels.len() != src_expected {
        return Err(malformed_transform("RGBA source buffer length mismatch."));
    }
    let out_len = dst_w
        .checked_mul(dst_h)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| malformed_transform("RGBA output buffer overflow."))?;

    let mut dst = vec![0u8; out_len];
    let src_row_stride = src_w * 4;
    let dst_row_stride = dst_w * 4;
    let mut mid = vec![0u8; dst_w.checked_mul(src_h).and_then(|px| px.checked_mul(4)).ok_or_else(|| malformed_transform("RGBA scratch overflow."))?];

    for y in 0..src_h {
        for ch in 0..4 {
            resample_axis_1d_into(
                &frame.pixels[y * src_row_stride + ch..],
                src_w,
                4,
                &mut mid[y * dst_row_stride + ch..],
                dst_w,
                4,
            );
        }
    }
    for x in 0..dst_w {
        for ch in 0..4 {
            resample_axis_1d_into(
                &mid[x * 4 + ch..],
                src_h,
                dst_row_stride,
                &mut dst[x * 4 + ch..],
                dst_h,
                dst_row_stride,
            );
        }
    }

    let mut out = RgbaFrame::new(target_w, target_h, dst, frame.pts_us)
        .ok_or_else(|| malformed_transform("Failed to construct resized RGBA frame."))?;
    out.duration_us = frame.duration_us;
    Ok(out)
}

/// Constant-memory timestamp-driven frame trimmer and VFR→CFR pacer.
pub struct FramePacer {
    start_us: i64,
    end_us: Option<i64>,
    cfr: bool,
    fps_milli: u64,
    slot_dur_us: i64,
    half_slot_us: i64,
    next_slot: u64,
    last_vfr_pts_us: Option<i64>,
    pending_pre_start: Option<Yuv420Frame>,
    prev_frame: Option<Yuv420Frame>,
    emitted_count: u64,
    reached_end: bool,
}

impl FramePacer {
    pub fn new(trim: Option<ResolvedTrim>, target_fps: f64, cfr: bool) -> Self {
        let clamped_fps = if target_fps.is_finite() && target_fps > 0.0 {
            target_fps.clamp(1.0, 240.0)
        } else {
            30.0
        };
        let fps_milli = (clamped_fps * 1_000.0).round().max(1_000.0) as u64;
        let slot_dur_us = (1_000_000_000u64 / fps_milli).max(1) as i64;
        let half_slot_us = slot_dur_us / 2;
        Self {
            start_us: trim.map_or(0, |t| t.start_us),
            end_us: trim.and_then(|t| t.end_us),
            cfr,
            fps_milli,
            slot_dur_us,
            half_slot_us,
            next_slot: 0,
            last_vfr_pts_us: None,
            pending_pre_start: None,
            prev_frame: None,
            emitted_count: 0,
            reached_end: false,
        }
    }

    pub fn reached_end(&self) -> bool {
        self.reached_end
    }

    pub fn frame_duration_us(&self) -> u64 {
        self.slot_dur_us.max(1) as u64
    }

    #[inline]
    fn slot_pts_us(&self, slot: u64) -> i64 {
        (((slot as i128).saturating_mul(1_000_000_000)) / (self.fps_milli as i128))
            .clamp(0, i64::MAX as i128) as i64
    }

    #[inline]
    fn rel_end_us(&self) -> Option<i64> {
        self.end_us
            .map(|e| e.saturating_sub(self.start_us).max(0))
    }

    /// Streams zero or more paced frames shifted to `t = 0` without cloning frames on CFR gaps.
    pub fn push_frame_with<F>(&mut self, frame: Yuv420Frame, mut emit: F) -> ToolkitResult<()>
    where
        F: FnMut(&Yuv420Frame) -> ToolkitResult<()>,
    {
        if self.reached_end {
            return Ok(());
        }
        if let Some(end_us) = self.end_us {
            if frame.pts_us >= end_us {
                self.reached_end = true;
                return Ok(());
            }
        }
        if frame.pts_us < self.start_us {
            self.pending_pre_start = Some(frame);
            return Ok(());
        }

        let rel_pts_us = frame.pts_us.saturating_sub(self.start_us);

        // If the first post-start frame lands late, cover `t = 0` with the last pre-start frame.
        if self.emitted_count == 0 {
            if rel_pts_us > self.half_slot_us {
                if let Some(mut pre) = self.pending_pre_start.take() {
                    pre.pts_us = 0;
                    pre.duration_us = Some(self.frame_duration_us());
                    self.emitted_count = 1;
                    emit(&pre)?;
                    if self.cfr {
                        self.prev_frame = Some(pre);
                        self.next_slot = 1;
                    } else {
                        self.last_vfr_pts_us = Some(0);
                    }
                }
            } else {
                self.pending_pre_start = None;
            }
        }

        if !self.cfr {
            let pts_us = match self.last_vfr_pts_us {
                Some(prev) if rel_pts_us <= prev => prev.saturating_add(1),
                _ => rel_pts_us,
            };
            self.last_vfr_pts_us = Some(pts_us);
            let mut emitted = frame;
            emitted.pts_us = pts_us;
            if emitted.duration_us.is_none() {
                emitted.duration_us = Some(self.frame_duration_us());
            }
            self.emitted_count = self.emitted_count.saturating_add(1);
            emit(&emitted)?;
            return Ok(());
        }

        let rel_end = self.rel_end_us();
        let mut duplicates = 0usize;
        while duplicates < MAX_DUPLICATE_GAP_FRAMES {
            let slot_pts = self.slot_pts_us(self.next_slot);
            if rel_end.is_some_and(|limit| slot_pts >= limit) {
                self.reached_end = true;
                return Ok(());
            }
            if rel_pts_us < slot_pts.saturating_add(self.half_slot_us) {
                break;
            }
            let frame_dur = self.frame_duration_us();
            let Some(prev) = self.prev_frame.as_mut() else {
                break;
            };
            prev.pts_us = slot_pts;
            prev.duration_us = Some(frame_dur);
            self.next_slot = self.next_slot.saturating_add(1);
            self.emitted_count = self.emitted_count.saturating_add(1);
            duplicates += 1;
            emit(prev)?;
        }

        // Resync slot after a pathological PTS jump so subsequent frames do not re-emit 600 copies.
        if duplicates >= MAX_DUPLICATE_GAP_FRAMES {
            let slot_pts = self.slot_pts_us(self.next_slot);
            if rel_pts_us >= slot_pts.saturating_add(self.half_slot_us) {
                let target_slot = (((rel_pts_us.max(0) as i128)
                    .saturating_mul(self.fps_milli as i128))
                    / 1_000_000_000)
                    .clamp(0, u64::MAX as i128) as u64;
                self.next_slot = self.next_slot.max(target_slot);
            }
        }

        let slot_pts = self.slot_pts_us(self.next_slot);
        if rel_end.is_some_and(|limit| slot_pts >= limit) {
            self.reached_end = true;
            return Ok(());
        }
        let mut saved = frame;
        if rel_pts_us.saturating_add(self.half_slot_us) >= slot_pts {
            saved.pts_us = slot_pts;
            saved.duration_us = Some(self.frame_duration_us());
            self.next_slot = self.next_slot.saturating_add(1);
            self.emitted_count = self.emitted_count.saturating_add(1);
            emit(&saved)?;
        }
        self.prev_frame = Some(saved);
        Ok(())
    }

    /// Emits a coverage frame at `t = 0` when zero frames have been emitted (e.g., short clips).
    pub fn flush_with<F>(&mut self, mut emit: F) -> ToolkitResult<()>
    where
        F: FnMut(&Yuv420Frame) -> ToolkitResult<()>,
    {
        if self.emitted_count > 0 {
            return Ok(());
        }
        if let Some(mut pre) = self.pending_pre_start.take().or_else(|| self.prev_frame.take()) {
            pre.pts_us = 0;
            pre.duration_us = Some(self.frame_duration_us());
            self.emitted_count = 1;
            emit(&pre)?;
        }
        Ok(())
    }
}
