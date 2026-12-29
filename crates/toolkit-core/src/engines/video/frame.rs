//! Bounded 8-bit planar `YUV 4:2:0` frame constructors and fixed-point color conversions.

use std::borrow::Cow;

use crate::engines::video::{RgbaFrame, VideoSafetyLimits, Yuv420Frame};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::VideoFormat;

/// YCbCr ↔ RGB matrix standard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMatrix {
    Bt601,
    Bt709,
}

impl ColorMatrix {
    /// Selects `BT.709` for HD (`>= 1280` wide or `>= 720` tall) and `BT.601` for SD.
    pub const fn for_dimensions(width: u32, height: u32) -> Self {
        if width >= 1_280 || height >= 720 {
            Self::Bt709
        } else {
            Self::Bt601
        }
    }

    /// Maps an ITU-T H.273 / VUI `matrix_coeffs` tag, falling back by resolution when unspecified.
    pub const fn from_matrix_coeffs(matrix_coeffs: u8, width: u32, height: u32) -> Self {
        match matrix_coeffs {
            1 => Self::Bt709,
            5 | 6 => Self::Bt601,
            _ => Self::for_dimensions(width, height),
        }
    }
}

#[inline]
fn clamp_u8(val: i32) -> u8 {
    val.clamp(0, 255) as u8
}

#[inline]
fn shift_u16_to_u8(val: u16, bit_depth: u8) -> u8 {
    if bit_depth <= 8 {
        val.min(255) as u8
    } else {
        let shift = (bit_depth - 8).min(8) as u32;
        let round = 1u32 << (shift - 1);
        (((val as u32).saturating_add(round)) >> shift).min(255) as u8
    }
}

#[inline]
fn full_to_studio_y(y: u8) -> u8 {
    (16u32 + ((y as u32 * 219 + 128) / 255)).min(235) as u8
}

#[inline]
fn full_to_studio_c(c: u8) -> u8 {
    (16u32 + ((c as u32 * 224 + 128) / 255)).min(240) as u8
}

fn malformed_frame(reason: &str) -> ToolkitError {
    ToolkitError::MalformedVideo {
        format: VideoFormat::Mp4,
        reason: reason.to_string(),
    }
}

/// Builds a tight-packed 8-bit `Yuv420Frame` from arbitrarily strided `u8` planes.
#[allow(clippy::too_many_arguments)]
pub fn yuv420_from_strided_u8(
    width: u32,
    height: u32,
    y: &[u8],
    u: &[u8],
    v: &[u8],
    y_stride: usize,
    u_stride: usize,
    v_stride: usize,
    pts_us: i64,
    duration_us: Option<u64>,
    limits: &VideoSafetyLimits,
) -> ToolkitResult<Yuv420Frame> {
    limits.validate_dimensions(width, height)?;
    let w = width as usize;
    let h = height as usize;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    if y_stride < w || u_stride < cw || v_stride < cw {
        return Err(malformed_frame("Decoded YUV plane stride is smaller than plane width."));
    }

    let mut frame = Yuv420Frame::new_packed(width, height, pts_us)
        .ok_or_else(|| malformed_frame("Decoded YUV frame buffer allocation overflow."))?;
    frame.duration_us = duration_us;

    for row in 0..h {
        let src_start = row
            .checked_mul(y_stride)
            .ok_or_else(|| malformed_frame("Y plane row offset overflow."))?;
        let src_end = src_start
            .checked_add(w)
            .ok_or_else(|| malformed_frame("Y plane row end overflow."))?;
        let src_row = y
            .get(src_start..src_end)
            .ok_or_else(|| malformed_frame("Decoded Y plane is truncated."))?;
        let dst_start = row * w;
        if let Some(dst_row) = frame.y_plane.get_mut(dst_start..dst_start + w) {
            dst_row.copy_from_slice(src_row);
        }
    }

    for row in 0..ch {
        let u_start = row
            .checked_mul(u_stride)
            .ok_or_else(|| malformed_frame("U plane row offset overflow."))?;
        let u_end = u_start
            .checked_add(cw)
            .ok_or_else(|| malformed_frame("U plane row end overflow."))?;
        let u_row = u
            .get(u_start..u_end)
            .ok_or_else(|| malformed_frame("Decoded U plane is truncated."))?;

        let v_start = row
            .checked_mul(v_stride)
            .ok_or_else(|| malformed_frame("V plane row offset overflow."))?;
        let v_end = v_start
            .checked_add(cw)
            .ok_or_else(|| malformed_frame("V plane row end overflow."))?;
        let v_row = v
            .get(v_start..v_end)
            .ok_or_else(|| malformed_frame("Decoded V plane is truncated."))?;

        let dst_start = row * cw;
        if let Some(dst_u) = frame.u_plane.get_mut(dst_start..dst_start + cw) {
            dst_u.copy_from_slice(u_row);
        }
        if let Some(dst_v) = frame.v_plane.get_mut(dst_start..dst_start + cw) {
            dst_v.copy_from_slice(v_row);
        }
    }

    Ok(frame)
}

/// Converts 8-bit or high-bit-depth (`u16`) YCbCr planes (`chroma_format`: 0/1/2/3) into a
/// canonical studio-range 8-bit packed `Yuv420Frame`.
#[allow(clippy::too_many_arguments)]
pub fn yuv420_from_u16_planes(
    width: u32,
    height: u32,
    y: &[u16],
    u: &[u16],
    v: &[u16],
    y_stride: usize,
    u_stride: usize,
    v_stride: usize,
    bit_depth_luma: u8,
    bit_depth_chroma: u8,
    chroma_format: u8,
    full_range: bool,
    pts_us: i64,
    duration_us: Option<u64>,
    limits: &VideoSafetyLimits,
) -> ToolkitResult<Yuv420Frame> {
    limits.validate_dimensions(width, height)?;
    let w = width as usize;
    let h = height as usize;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    if y_stride < w {
        return Err(malformed_frame("Decoded luma plane stride is smaller than width."));
    }

    let mut frame = Yuv420Frame::new_packed(width, height, pts_us)
        .ok_or_else(|| malformed_frame("Decoded YUV frame buffer allocation overflow."))?;
    frame.duration_us = duration_us;

    for row in 0..h {
        let src_start = row
            .checked_mul(y_stride)
            .ok_or_else(|| malformed_frame("Luma row offset overflow."))?;
        let src_end = src_start
            .checked_add(w)
            .ok_or_else(|| malformed_frame("Luma row end overflow."))?;
        let src_row = y
            .get(src_start..src_end)
            .ok_or_else(|| malformed_frame("Decoded luma plane is truncated."))?;
        let dst_start = row * w;
        if let Some(dst_row) = frame.y_plane.get_mut(dst_start..dst_start + w) {
            for (dst, &sample) in dst_row.iter_mut().zip(src_row.iter()) {
                let s8 = shift_u16_to_u8(sample, bit_depth_luma);
                *dst = if full_range { full_to_studio_y(s8) } else { s8 };
            }
        }
    }

    match chroma_format {
        0 => {
            // Monochrome: keep neutral 128 chroma filled by `new_packed`.
        }
        1 => {
            if u_stride < cw || v_stride < cw {
                return Err(malformed_frame("Decoded 4:2:0 chroma stride is smaller than width."));
            }
            for row in 0..ch {
                let u_start = row
                    .checked_mul(u_stride)
                    .ok_or_else(|| malformed_frame("Chroma U row offset overflow."))?;
                let v_start = row
                    .checked_mul(v_stride)
                    .ok_or_else(|| malformed_frame("Chroma V row offset overflow."))?;
                let u_end = u_start
                    .checked_add(cw)
                    .ok_or_else(|| malformed_frame("Chroma U row end overflow."))?;
                let v_end = v_start
                    .checked_add(cw)
                    .ok_or_else(|| malformed_frame("Chroma V row end overflow."))?;
                let u_row = u
                    .get(u_start..u_end)
                    .ok_or_else(|| malformed_frame("Decoded 4:2:0 U plane is truncated."))?;
                let v_row = v
                    .get(v_start..v_end)
                    .ok_or_else(|| malformed_frame("Decoded 4:2:0 V plane is truncated."))?;
                let dst_start = row * cw;
                if let (Some(dst_u), Some(dst_v)) = (
                    frame.u_plane.get_mut(dst_start..dst_start + cw),
                    frame.v_plane.get_mut(dst_start..dst_start + cw),
                ) {
                    for i in 0..cw {
                        let u8_val = shift_u16_to_u8(u_row[i], bit_depth_chroma);
                        let v8_val = shift_u16_to_u8(v_row[i], bit_depth_chroma);
                        dst_u[i] = if full_range { full_to_studio_c(u8_val) } else { u8_val };
                        dst_v[i] = if full_range { full_to_studio_c(v8_val) } else { v8_val };
                    }
                }
            }
        }
        2 => {
            // 4:2:2: vertical 2-row average into 4:2:0.
            if u_stride < cw || v_stride < cw {
                return Err(malformed_frame("Decoded 4:2:2 chroma stride is smaller than width."));
            }
            for cy in 0..ch {
                let y0 = cy * 2;
                let y1 = (y0 + 1).min(h - 1);
                let dst_start = cy * cw;
                for cx in 0..cw {
                    let u0 = *u
                        .get(y0.saturating_mul(u_stride).saturating_add(cx))
                        .ok_or_else(|| malformed_frame("Decoded 4:2:2 U plane is truncated."))?;
                    let u1 = *u
                        .get(y1.saturating_mul(u_stride).saturating_add(cx))
                        .ok_or_else(|| malformed_frame("Decoded 4:2:2 U plane is truncated."))?;
                    let v0 = *v
                        .get(y0.saturating_mul(v_stride).saturating_add(cx))
                        .ok_or_else(|| malformed_frame("Decoded 4:2:2 V plane is truncated."))?;
                    let v1 = *v
                        .get(y1.saturating_mul(v_stride).saturating_add(cx))
                        .ok_or_else(|| malformed_frame("Decoded 4:2:2 V plane is truncated."))?;
                    let u_avg = (u0 as u32 + u1 as u32).div_ceil(2) as u16;
                    let v_avg = (v0 as u32 + v1 as u32).div_ceil(2) as u16;
                    let u8_val = shift_u16_to_u8(u_avg, bit_depth_chroma);
                    let v8_val = shift_u16_to_u8(v_avg, bit_depth_chroma);
                    frame.u_plane[dst_start + cx] = if full_range {
                        full_to_studio_c(u8_val)
                    } else {
                        u8_val
                    };
                    frame.v_plane[dst_start + cx] = if full_range {
                        full_to_studio_c(v8_val)
                    } else {
                        v8_val
                    };
                }
            }
        }
        3 => {
            // 4:4:4: 2x2 box average into 4:2:0.
            if u_stride < w || v_stride < w {
                return Err(malformed_frame("Decoded 4:4:4 chroma stride is smaller than width."));
            }
            for cy in 0..ch {
                let y0 = cy * 2;
                let y1 = (y0 + 1).min(h - 1);
                let dst_start = cy * cw;
                for cx in 0..cw {
                    let x0 = cx * 2;
                    let x1 = (x0 + 1).min(w - 1);
                    let mut u_sum = 0u32;
                    let mut v_sum = 0u32;
                    for &sy in &[y0, y1] {
                        let u_off = sy.saturating_mul(u_stride);
                        let v_off = sy.saturating_mul(v_stride);
                        for &sx in &[x0, x1] {
                            let us = *u
                                .get(u_off.saturating_add(sx))
                                .ok_or_else(|| malformed_frame("Decoded 4:4:4 U plane is truncated."))?;
                            let vs = *v
                                .get(v_off.saturating_add(sx))
                                .ok_or_else(|| malformed_frame("Decoded 4:4:4 V plane is truncated."))?;
                            u_sum += us as u32;
                            v_sum += vs as u32;
                        }
                    }
                    let u8_val = shift_u16_to_u8(((u_sum + 2) / 4) as u16, bit_depth_chroma);
                    let v8_val = shift_u16_to_u8(((v_sum + 2) / 4) as u16, bit_depth_chroma);
                    frame.u_plane[dst_start + cx] = if full_range {
                        full_to_studio_c(u8_val)
                    } else {
                        u8_val
                    };
                    frame.v_plane[dst_start + cx] = if full_range {
                        full_to_studio_c(v8_val)
                    } else {
                        v8_val
                    };
                }
            }
        }
        other => {
            return Err(ToolkitError::MalformedVideo {
                format: VideoFormat::Mp4,
                reason: format!("Unsupported chroma_format_idc ({other})."),
            });
        }
    }

    Ok(frame)
}

/// Returns a borrowed view if `frame` is already tight-packed, or a packed clone if strided.
pub fn pack_yuv420_if_strided(frame: &Yuv420Frame) -> ToolkitResult<Cow<'_, Yuv420Frame>> {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    if w == 0 || h == 0 {
        return Err(malformed_frame("YUV frame dimensions must be non-zero."));
    }
    let tight = frame.y_stride == w
        && frame.u_stride == cw
        && frame.v_stride == cw
        && frame.y_plane.len() == w.saturating_mul(h)
        && frame.u_plane.len() == cw.saturating_mul(ch)
        && frame.v_plane.len() == cw.saturating_mul(ch);
    if tight {
        return Ok(Cow::Borrowed(frame));
    }

    if frame.y_stride < w || frame.u_stride < cw || frame.v_stride < cw {
        return Err(malformed_frame("YUV plane stride is smaller than row width."));
    }
    let mut packed = Yuv420Frame::new_packed(frame.width, frame.height, frame.pts_us)
        .ok_or_else(|| malformed_frame("YUV frame pack allocation overflow."))?;
    packed.duration_us = frame.duration_us;
    for row in 0..h {
        let start = row
            .checked_mul(frame.y_stride)
            .ok_or_else(|| malformed_frame("YUV Y row offset overflow."))?;
        let end = start
            .checked_add(w)
            .ok_or_else(|| malformed_frame("YUV Y row end overflow."))?;
        let src = frame
            .y_plane
            .get(start..end)
            .ok_or_else(|| malformed_frame("YUV Y plane is truncated."))?;
        packed.y_plane[row * w..(row + 1) * w].copy_from_slice(src);
    }
    for row in 0..ch {
        let u_start = row
            .checked_mul(frame.u_stride)
            .ok_or_else(|| malformed_frame("YUV U row offset overflow."))?;
        let u_end = u_start
            .checked_add(cw)
            .ok_or_else(|| malformed_frame("YUV U row end overflow."))?;
        let v_start = row
            .checked_mul(frame.v_stride)
            .ok_or_else(|| malformed_frame("YUV V row offset overflow."))?;
        let v_end = v_start
            .checked_add(cw)
            .ok_or_else(|| malformed_frame("YUV V row end overflow."))?;
        let u_src = frame
            .u_plane
            .get(u_start..u_end)
            .ok_or_else(|| malformed_frame("YUV U plane is truncated."))?;
        let v_src = frame
            .v_plane
            .get(v_start..v_end)
            .ok_or_else(|| malformed_frame("YUV V plane is truncated."))?;
        packed.u_plane[row * cw..(row + 1) * cw].copy_from_slice(u_src);
        packed.v_plane[row * cw..(row + 1) * cw].copy_from_slice(v_src);
    }
    Ok(Cow::Owned(packed))
}

#[inline]
const fn yuv_to_rgb_coeffs(matrix: ColorMatrix, full_range: bool) -> (i32, i32, i32, i32, i32, i32) {
    // (y_offset, y_scale, r_v, g_u, g_v, b_u) in Q16 fixed-point.
    match (matrix, full_range) {
        (ColorMatrix::Bt601, false) => (16, 76_309, 104_597, -25_675, -53_279, 132_201),
        (ColorMatrix::Bt709, false) => (16, 76_309, 117_489, -13_975, -34_925, 138_438),
        (ColorMatrix::Bt601, true) => (0, 65_536, 91_881, -22_554, -46_802, 116_130),
        (ColorMatrix::Bt709, true) => (0, 65_536, 103_206, -12_277, -30_679, 121_609),
    }
}

#[inline]
fn yuv_sample_to_rgb(y: u8, u: u8, v: u8, coeffs: (i32, i32, i32, i32, i32, i32)) -> [u8; 3] {
    let (y_off, y_scale, rv, gu, gv, bu) = coeffs;
    let c = (y as i32) - y_off;
    let c_scaled = if y_off == 0 {
        c.saturating_mul(y_scale)
    } else {
        c.max(0).saturating_mul(y_scale)
    };
    let d = (u as i32) - 128;
    let e = (v as i32) - 128;
    let r = (c_scaled + rv * e + 32_768) >> 16;
    let g = (c_scaled + gu * d + gv * e + 32_768) >> 16;
    let b = (c_scaled + bu * d + 32_768) >> 16;
    [clamp_u8(r), clamp_u8(g), clamp_u8(b)]
}

#[inline]
const fn rgb_to_yuv_coeffs(matrix: ColorMatrix) -> (i32, i32, i32, i32, i32, i32, i32, i32, i32) {
    // Studio-range Q16 coefficients: (yr, yg, yb, ur, ug, ub, vr, vg, vb).
    match matrix {
        ColorMatrix::Bt601 => (
            16_829, 33_039, 6_416, -9_714, -19_071, 28_784, 28_784, -24_103, -4_681,
        ),
        ColorMatrix::Bt709 => (
            11_966, 40_254, 4_064, -6_596, -22_189, 28_784, 28_784, -26_145, -2_639,
        ),
    }
}

/// Converts a `Yuv420Frame` into packed `RGBA` (`4` bytes per pixel, opaque alpha `255`).
pub fn yuv420_to_rgba(
    frame: &Yuv420Frame,
    matrix: ColorMatrix,
    full_range: bool,
) -> ToolkitResult<RgbaFrame> {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    if w == 0 || h == 0 {
        return Err(malformed_frame("YUV frame dimensions must be non-zero."));
    }
    if frame.y_stride < w || frame.u_stride < cw || frame.v_stride < cw {
        return Err(malformed_frame("YUV plane stride is smaller than row width."));
    }
    let out_len = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| malformed_frame("RGBA output buffer size overflow."))?;
    let coeffs = yuv_to_rgb_coeffs(matrix, full_range);
    let mut pixels = vec![0u8; out_len];

    for y in 0..h {
        let cy = (y >> 1).min(ch - 1);
        let y_start = y
            .checked_mul(frame.y_stride)
            .ok_or_else(|| malformed_frame("YUV Y row offset overflow."))?;
        let y_end = y_start
            .checked_add(w)
            .ok_or_else(|| malformed_frame("YUV Y row end overflow."))?;
        let u_start = cy
            .checked_mul(frame.u_stride)
            .ok_or_else(|| malformed_frame("YUV U row offset overflow."))?;
        let u_end = u_start
            .checked_add(cw)
            .ok_or_else(|| malformed_frame("YUV U row end overflow."))?;
        let v_start = cy
            .checked_mul(frame.v_stride)
            .ok_or_else(|| malformed_frame("YUV V row offset overflow."))?;
        let v_end = v_start
            .checked_add(cw)
            .ok_or_else(|| malformed_frame("YUV V row end overflow."))?;
        let y_row = frame
            .y_plane
            .get(y_start..y_end)
            .ok_or_else(|| malformed_frame("YUV Y plane is truncated."))?;
        let u_row = frame
            .u_plane
            .get(u_start..u_end)
            .ok_or_else(|| malformed_frame("YUV U plane is truncated."))?;
        let v_row = frame
            .v_plane
            .get(v_start..v_end)
            .ok_or_else(|| malformed_frame("YUV V plane is truncated."))?;
        let dst_off = y * w * 4;
        for (x, &y_val) in y_row.iter().enumerate().take(w) {
            let cx = (x >> 1).min(cw - 1);
            let [r, g, b] = yuv_sample_to_rgb(y_val, u_row[cx], v_row[cx], coeffs);
            let p = dst_off + x * 4;
            pixels[p] = r;
            pixels[p + 1] = g;
            pixels[p + 2] = b;
            pixels[p + 3] = 255;
        }
    }

    let mut out = RgbaFrame::new(frame.width, frame.height, pixels, frame.pts_us)
        .ok_or_else(|| malformed_frame("Failed to construct RGBA frame."))?;
    out.duration_us = frame.duration_us;
    Ok(out)
}

/// Converts a studio-range `Yuv420Frame` into packed `RGB24` (`3` bytes per pixel).
pub fn yuv420_to_rgb24(frame: &Yuv420Frame, matrix: ColorMatrix) -> ToolkitResult<Vec<u8>> {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    if w == 0 || h == 0 {
        return Err(malformed_frame("YUV frame dimensions must be non-zero."));
    }
    if frame.y_stride < w || frame.u_stride < cw || frame.v_stride < cw {
        return Err(malformed_frame("YUV plane stride is smaller than row width."));
    }
    let out_len = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| malformed_frame("RGB24 output buffer size overflow."))?;
    let coeffs = yuv_to_rgb_coeffs(matrix, false);
    let mut rgb = vec![0u8; out_len];

    for y in 0..h {
        let cy = (y >> 1).min(ch - 1);
        let y_start = y
            .checked_mul(frame.y_stride)
            .ok_or_else(|| malformed_frame("YUV Y row offset overflow."))?;
        let y_end = y_start
            .checked_add(w)
            .ok_or_else(|| malformed_frame("YUV Y row end overflow."))?;
        let u_start = cy
            .checked_mul(frame.u_stride)
            .ok_or_else(|| malformed_frame("YUV U row offset overflow."))?;
        let u_end = u_start
            .checked_add(cw)
            .ok_or_else(|| malformed_frame("YUV U row end overflow."))?;
        let v_start = cy
            .checked_mul(frame.v_stride)
            .ok_or_else(|| malformed_frame("YUV V row offset overflow."))?;
        let v_end = v_start
            .checked_add(cw)
            .ok_or_else(|| malformed_frame("YUV V row end overflow."))?;
        let y_row = frame
            .y_plane
            .get(y_start..y_end)
            .ok_or_else(|| malformed_frame("YUV Y plane is truncated."))?;
        let u_row = frame
            .u_plane
            .get(u_start..u_end)
            .ok_or_else(|| malformed_frame("YUV U plane is truncated."))?;
        let v_row = frame
            .v_plane
            .get(v_start..v_end)
            .ok_or_else(|| malformed_frame("YUV V plane is truncated."))?;
        let dst_off = y * w * 3;
        for (x, &y_val) in y_row.iter().enumerate().take(w) {
            let cx = (x >> 1).min(cw - 1);
            let [r, g, b] = yuv_sample_to_rgb(y_val, u_row[cx], v_row[cx], coeffs);
            let p = dst_off + x * 3;
            rgb[p] = r;
            rgb[p + 1] = g;
            rgb[p + 2] = b;
        }
    }
    Ok(rgb)
}

fn interleaved_rgb_to_yuv420(
    width: u32,
    height: u32,
    pixels: &[u8],
    bpp: usize,
    matrix: ColorMatrix,
    pts_us: i64,
    duration_us: Option<u64>,
) -> ToolkitResult<Yuv420Frame> {
    let w = width as usize;
    let h = height as usize;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    let expected = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(bpp))
        .ok_or_else(|| malformed_frame("RGB input buffer size overflow."))?;
    if width == 0 || height == 0 || pixels.len() != expected {
        return Err(malformed_frame("RGB input buffer size does not match frame dimensions."));
    }

    let (yr, yg, yb, ur, ug, ub, vr, vg, vb) = rgb_to_yuv_coeffs(matrix);
    let mut frame = Yuv420Frame::new_packed(width, height, pts_us)
        .ok_or_else(|| malformed_frame("YUV output buffer allocation overflow."))?;
    frame.duration_us = duration_us;

    for y in 0..h {
        let row_src = y * w * bpp;
        let row_dst = y * w;
        for x in 0..w {
            let p = row_src + x * bpp;
            let r = pixels[p] as i32;
            let g = pixels[p + 1] as i32;
            let b = pixels[p + 2] as i32;
            frame.y_plane[row_dst + x] =
                clamp_u8(((yr * r + yg * g + yb * b + 32_768) >> 16) + 16);
        }
    }

    for cy in 0..ch {
        let y0 = cy * 2;
        let y1 = (y0 + 1).min(h - 1);
        let dst_row = cy * cw;
        for cx in 0..cw {
            let x0 = cx * 2;
            let x1 = (x0 + 1).min(w - 1);
            let p00 = (y0 * w + x0) * bpp;
            let p01 = (y0 * w + x1) * bpp;
            let p10 = (y1 * w + x0) * bpp;
            let p11 = (y1 * w + x1) * bpp;
            let r = (pixels[p00] as i32
                + pixels[p01] as i32
                + pixels[p10] as i32
                + pixels[p11] as i32
                + 2)
                >> 2;
            let g = (pixels[p00 + 1] as i32
                + pixels[p01 + 1] as i32
                + pixels[p10 + 1] as i32
                + pixels[p11 + 1] as i32
                + 2)
                >> 2;
            let b = (pixels[p00 + 2] as i32
                + pixels[p01 + 2] as i32
                + pixels[p10 + 2] as i32
                + pixels[p11 + 2] as i32
                + 2)
                >> 2;
            frame.u_plane[dst_row + cx] =
                clamp_u8(((ur * r + ug * g + ub * b + 32_768) >> 16) + 128);
            frame.v_plane[dst_row + cx] =
                clamp_u8(((vr * r + vg * g + vb * b + 32_768) >> 16) + 128);
        }
    }

    Ok(frame)
}

/// Converts an `RgbaFrame` (ignoring alpha) into studio-range 8-bit `Yuv420Frame`.
pub fn rgba_to_yuv420(frame: &RgbaFrame, matrix: ColorMatrix) -> ToolkitResult<Yuv420Frame> {
    interleaved_rgb_to_yuv420(
        frame.width,
        frame.height,
        &frame.pixels,
        4,
        matrix,
        frame.pts_us,
        frame.duration_us,
    )
}

/// Converts packed `RGB24` pixels into studio-range 8-bit `Yuv420Frame` after validating safety limits.
pub fn rgb24_to_yuv420(
    width: u32,
    height: u32,
    rgb: &[u8],
    matrix: ColorMatrix,
    pts_us: i64,
    duration_us: Option<u64>,
    limits: &VideoSafetyLimits,
) -> ToolkitResult<Yuv420Frame> {
    limits.validate_dimensions(width, height)?;
    interleaved_rgb_to_yuv420(width, height, rgb, 3, matrix, pts_us, duration_us)
}
