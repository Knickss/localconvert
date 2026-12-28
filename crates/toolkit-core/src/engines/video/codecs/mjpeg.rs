//! `MJPEG` and uncompressed `AVI` `DIB` frame decoders, plus `MJPEG` encoder.

use std::io::Cursor;

use image::codecs::jpeg::{JpegDecoder, JpegEncoder};
use image::{ColorType, DynamicImage, ImageDecoder, Limits as ImageLimits};

use crate::engines::video::frame::{
    rgb24_to_yuv420, yuv420_from_strided_u8, yuv420_to_rgb24, ColorMatrix,
};
use crate::engines::video::{
    DemuxedPacket, TrackKind, VideoConversionContext, VideoFrameDecodeSession, VideoFrameDecoder,
    VideoFrameEncodeSession, VideoFrameEncoder, VideoQualityPreset, VideoTrackConfig, Yuv420Frame,
};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{VideoCodecId, VideoFormat};

pub struct MjpegFrameDecoder;
pub struct RawDibFrameDecoder;
pub struct MjpegFrameEncoder;

struct MjpegDecodeSession;

impl VideoFrameDecoder for MjpegFrameDecoder {
    fn codec(&self) -> VideoCodecId {
        VideoCodecId::Mjpeg
    }

    fn open(
        &self,
        _config: &VideoTrackConfig,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoFrameDecodeSession>> {
        ctx.cancel.check()?;
        Ok(Box::new(MjpegDecodeSession))
    }
}

impl VideoFrameDecodeSession for MjpegDecodeSession {
    fn push_packet(
        &mut self,
        packet: &DemuxedPacket,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<Yuv420Frame>> {
        ctx.cancel.check()?;
        if packet.data.is_empty() {
            return Ok(Vec::new());
        }

        if let Ok(sz) = imagesize::blob_size(&packet.data) {
            let w = u32::try_from(sz.width).unwrap_or(0);
            let h = u32::try_from(sz.height).unwrap_or(0);
            if w > 0 && h > 0 {
                ctx.limits.validate_dimensions(w, h)?;
            }
        }

        let mut decoder = JpegDecoder::new(Cursor::new(&packet.data)).map_err(|err| {
            ToolkitError::MalformedVideo {
                format: VideoFormat::Avi,
                reason: format!("Invalid MJPEG frame: {err}"),
            }
        })?;
        let (w, h) = decoder.dimensions();
        ctx.limits.validate_dimensions(w, h)?;

        let mut img_limits = ImageLimits::default();
        img_limits.max_image_width = Some(ctx.limits.max_dimension);
        img_limits.max_image_height = Some(ctx.limits.max_dimension);
        img_limits.max_alloc = Some(ctx.limits.max_pixels.saturating_mul(8));
        decoder
            .set_limits(img_limits)
            .map_err(|err| ToolkitError::MalformedVideo {
                format: VideoFormat::Avi,
                reason: format!("MJPEG frame exceeds safety limits: {err}"),
            })?;

        let dynamic = DynamicImage::from_decoder(decoder).map_err(|err| {
            ToolkitError::MalformedVideo {
                format: VideoFormat::Avi,
                reason: format!("MJPEG decode error: {err}"),
            }
        })?;
        let rgb = dynamic.to_rgb8();
        let matrix = ColorMatrix::for_dimensions(w, h);
        let frame = rgb24_to_yuv420(
            w,
            h,
            rgb.as_raw(),
            matrix,
            packet.pts_us,
            packet.duration_us,
            ctx.limits,
        )?;
        Ok(vec![frame])
    }

    fn flush(&mut self, ctx: &VideoConversionContext<'_>) -> ToolkitResult<Vec<Yuv420Frame>> {
        ctx.cancel.check()?;
        Ok(Vec::new())
    }
}

#[derive(Debug, Clone, Copy)]
enum RawPixelFormat {
    Bgr24 { bottom_up: bool },
    Bgra32 { bottom_up: bool },
    Yuy2,
    I420,
    Yv12,
}

struct RawDibDecodeSession {
    width: u32,
    height: u32,
    pixel_format: RawPixelFormat,
}

fn parse_dib_format(config: &VideoTrackConfig) -> ToolkitResult<(u32, u32, RawPixelFormat)> {
    let bih = &config.codec_config;
    if bih.len() < 40 {
        if config.coded_width == 0 || config.coded_height == 0 {
            return Err(ToolkitError::MalformedVideo {
                format: VideoFormat::Avi,
                reason: "Raw video stream is missing BITMAPINFOHEADER.".to_string(),
            });
        }
        return Ok((
            config.coded_width,
            config.coded_height,
            RawPixelFormat::Bgr24 { bottom_up: true },
        ));
    }
    let width = i32::from_le_bytes([bih[4], bih[5], bih[6], bih[7]]).unsigned_abs();
    let height_signed = i32::from_le_bytes([bih[8], bih[9], bih[10], bih[11]]);
    let height = height_signed.unsigned_abs();
    let bottom_up = height_signed > 0;
    let bit_count = u16::from_le_bytes([bih[14], bih[15]]);
    let compression = [
        bih[16].to_ascii_uppercase(),
        bih[17].to_ascii_uppercase(),
        bih[18].to_ascii_uppercase(),
        bih[19].to_ascii_uppercase(),
    ];

    let pixel_format = match &compression {
        b"YUY2" => RawPixelFormat::Yuy2,
        b"I420" => RawPixelFormat::I420,
        b"YV12" => RawPixelFormat::Yv12,
        [0, 0, 0, 0] | b"DIB " | b"RGB " => match bit_count {
            24 => RawPixelFormat::Bgr24 { bottom_up },
            32 => RawPixelFormat::Bgra32 { bottom_up },
            other => {
                return Err(ToolkitError::UnsupportedVideoCodec {
                    format: VideoFormat::Avi,
                    codec: format!("DIB {other}-bit"),
                });
            }
        },
        _ => {
            let label = std::str::from_utf8(&compression).unwrap_or("unknown").trim();
            return Err(ToolkitError::UnsupportedVideoCodec {
                format: VideoFormat::Avi,
                codec: format!("raw ({label})"),
            });
        }
    };

    Ok((width, height, pixel_format))
}

impl VideoFrameDecoder for RawDibFrameDecoder {
    fn codec(&self) -> VideoCodecId {
        VideoCodecId::RawVideo
    }

    fn open(
        &self,
        config: &VideoTrackConfig,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Box<dyn VideoFrameDecodeSession>> {
        ctx.cancel.check()?;
        let (width, height, pixel_format) = parse_dib_format(config)?;
        ctx.limits.validate_dimensions(width, height)?;
        Ok(Box::new(RawDibDecodeSession {
            width,
            height,
            pixel_format,
        }))
    }
}

impl VideoFrameDecodeSession for RawDibDecodeSession {
    fn push_packet(
        &mut self,
        packet: &DemuxedPacket,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<Yuv420Frame>> {
        ctx.cancel.check()?;
        if packet.data.is_empty() {
            return Ok(Vec::new());
        }
        let w = self.width as usize;
        let h = self.height as usize;
        let data = &packet.data;

        match self.pixel_format {
            RawPixelFormat::Bgr24 { bottom_up } => {
                let row_stride = w
                    .checked_mul(3)
                    .and_then(|b| b.checked_add(3))
                    .map(|b| b & !3)
                    .ok_or_else(|| ToolkitError::MalformedVideo {
                        format: VideoFormat::Avi,
                        reason: "BGR24 row stride overflow.".to_string(),
                    })?;
                let needed = row_stride
                    .checked_mul(h)
                    .ok_or_else(|| ToolkitError::MalformedVideo {
                        format: VideoFormat::Avi,
                        reason: "BGR24 frame size overflow.".to_string(),
                    })?;
                if data.len() < needed {
                    return Err(ToolkitError::MalformedVideo {
                        format: VideoFormat::Avi,
                        reason: "Truncated BGR24 DIB frame.".to_string(),
                    });
                }
                let mut rgb = vec![0u8; w * h * 3];
                for y in 0..h {
                    let src_y = if bottom_up { h - 1 - y } else { y };
                    let src_row = &data[src_y * row_stride..src_y * row_stride + w * 3];
                    let dst_row = &mut rgb[y * w * 3..(y + 1) * w * 3];
                    for x in 0..w {
                        dst_row[x * 3] = src_row[x * 3 + 2];
                        dst_row[x * 3 + 1] = src_row[x * 3 + 1];
                        dst_row[x * 3 + 2] = src_row[x * 3];
                    }
                }
                let frame = rgb24_to_yuv420(
                    self.width,
                    self.height,
                    &rgb,
                    ColorMatrix::for_dimensions(self.width, self.height),
                    packet.pts_us,
                    packet.duration_us,
                    ctx.limits,
                )?;
                Ok(vec![frame])
            }
            RawPixelFormat::Bgra32 { bottom_up } => {
                let row_stride = w.checked_mul(4).ok_or_else(|| ToolkitError::MalformedVideo {
                    format: VideoFormat::Avi,
                    reason: "BGRA32 row stride overflow.".to_string(),
                })?;
                let needed = row_stride.checked_mul(h).ok_or_else(|| ToolkitError::MalformedVideo {
                    format: VideoFormat::Avi,
                    reason: "BGRA32 frame size overflow.".to_string(),
                })?;
                if data.len() < needed {
                    return Err(ToolkitError::MalformedVideo {
                        format: VideoFormat::Avi,
                        reason: "Truncated BGRA32 DIB frame.".to_string(),
                    });
                }
                let mut rgb = vec![0u8; w * h * 3];
                for y in 0..h {
                    let src_y = if bottom_up { h - 1 - y } else { y };
                    let src_row = &data[src_y * row_stride..(src_y + 1) * row_stride];
                    let dst_row = &mut rgb[y * w * 3..(y + 1) * w * 3];
                    for x in 0..w {
                        dst_row[x * 3] = src_row[x * 4 + 2];
                        dst_row[x * 3 + 1] = src_row[x * 4 + 1];
                        dst_row[x * 3 + 2] = src_row[x * 4];
                    }
                }
                let frame = rgb24_to_yuv420(
                    self.width,
                    self.height,
                    &rgb,
                    ColorMatrix::for_dimensions(self.width, self.height),
                    packet.pts_us,
                    packet.duration_us,
                    ctx.limits,
                )?;
                Ok(vec![frame])
            }
            RawPixelFormat::Yuy2 => {
                if w < 2 || !w.is_multiple_of(2) {
                    return Err(ToolkitError::MalformedVideo {
                        format: VideoFormat::Avi,
                        reason: "YUY2 frame width must be an even integer >= 2.".to_string(),
                    });
                }
                let row_stride = w.checked_mul(2).ok_or_else(|| ToolkitError::MalformedVideo {
                    format: VideoFormat::Avi,
                    reason: "YUY2 row stride overflow.".to_string(),
                })?;
                let needed = row_stride.checked_mul(h).ok_or_else(|| ToolkitError::MalformedVideo {
                    format: VideoFormat::Avi,
                    reason: "YUY2 frame size overflow.".to_string(),
                })?;
                if data.len() < needed {
                    return Err(ToolkitError::MalformedVideo {
                        format: VideoFormat::Avi,
                        reason: "Truncated YUY2 frame.".to_string(),
                    });
                }
                let mut frame = Yuv420Frame::new_packed(self.width, self.height, packet.pts_us)
                    .ok_or_else(|| ToolkitError::MalformedVideo {
                        format: VideoFormat::Avi,
                        reason: "YUY2 output frame allocation overflow.".to_string(),
                    })?;
                frame.duration_us = packet.duration_us;
                let cw = w / 2;
                let ch = h.div_ceil(2);
                for y in 0..h {
                    let src_row = &data[y * row_stride..(y + 1) * row_stride];
                    for x in 0..w {
                        frame.y_plane[y * w + x] = src_row[x * 2];
                    }
                }
                for cy in 0..ch {
                    let y0 = cy * 2;
                    let y1 = (y0 + 1).min(h - 1);
                    let r0 = &data[y0 * row_stride..(y0 + 1) * row_stride];
                    let r1 = &data[y1 * row_stride..(y1 + 1) * row_stride];
                    for cx in 0..cw {
                        let base = cx * 4;
                        let (Some(&u0), Some(&u1), Some(&v0), Some(&v1)) = (
                            r0.get(base + 1),
                            r1.get(base + 1),
                            r0.get(base + 3),
                            r1.get(base + 3),
                        ) else {
                            return Err(ToolkitError::MalformedVideo {
                                format: VideoFormat::Avi,
                                reason: "Truncated YUY2 macro-pixel row.".to_string(),
                            });
                        };
                        let u_avg = (u0 as u16 + u1 as u16).div_ceil(2) as u8;
                        let v_avg = (v0 as u16 + v1 as u16).div_ceil(2) as u8;
                        frame.u_plane[cy * cw + cx] = u_avg;
                        frame.v_plane[cy * cw + cx] = v_avg;
                    }
                }
                Ok(vec![frame])
            }
            RawPixelFormat::I420 | RawPixelFormat::Yv12 => {
                let cw = w.div_ceil(2);
                let ch = h.div_ceil(2);
                let y_len = w.checked_mul(h).ok_or_else(|| ToolkitError::MalformedVideo {
                    format: VideoFormat::Avi,
                    reason: "I420/YV12 size overflow.".to_string(),
                })?;
                let c_len = cw.checked_mul(ch).ok_or_else(|| ToolkitError::MalformedVideo {
                    format: VideoFormat::Avi,
                    reason: "I420/YV12 chroma size overflow.".to_string(),
                })?;
                let needed = y_len
                    .checked_add(c_len)
                    .and_then(|v| v.checked_add(c_len))
                    .ok_or_else(|| ToolkitError::MalformedVideo {
                        format: VideoFormat::Avi,
                        reason: "I420/YV12 total size overflow.".to_string(),
                    })?;
                if data.len() < needed {
                    return Err(ToolkitError::MalformedVideo {
                        format: VideoFormat::Avi,
                        reason: "Truncated I420/YV12 raw frame.".to_string(),
                    });
                }
                let y_slice = &data[..y_len];
                let p1 = &data[y_len..y_len + c_len];
                let p2 = &data[y_len + c_len..y_len + 2 * c_len];
                let (u_slice, v_slice) = if matches!(self.pixel_format, RawPixelFormat::I420) {
                    (p1, p2)
                } else {
                    (p2, p1)
                };
                let frame = yuv420_from_strided_u8(
                    self.width,
                    self.height,
                    y_slice,
                    u_slice,
                    v_slice,
                    w,
                    cw,
                    cw,
                    packet.pts_us,
                    packet.duration_us,
                    ctx.limits,
                )?;
                Ok(vec![frame])
            }
        }
    }

    fn flush(&mut self, ctx: &VideoConversionContext<'_>) -> ToolkitResult<Vec<Yuv420Frame>> {
        ctx.cancel.check()?;
        Ok(Vec::new())
    }
}

struct MjpegEncodeSession {
    track_config: VideoTrackConfig,
    quality: u8,
}

impl VideoFrameEncoder for MjpegFrameEncoder {
    fn codec(&self) -> VideoCodecId {
        VideoCodecId::Mjpeg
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
        let quality = match ctx.options.quality {
            VideoQualityPreset::High => 90,
            VideoQualityPreset::Auto | VideoQualityPreset::Balanced => 80,
            VideoQualityPreset::Compact => 65,
        };
        let safe_fps = if fps.is_finite() && fps > 0.0 {
            fps.clamp(1.0, 240.0)
        } else {
            30.0
        };

        Ok(Box::new(MjpegEncodeSession {
            track_config: VideoTrackConfig {
                codec: VideoCodecId::Mjpeg,
                coded_width: width,
                coded_height: height,
                rotation_degrees: 0,
                fps: Some(safe_fps),
                timescale: 1_000_000,
                codec_config: Vec::new(),
            },
            quality,
        }))
    }
}

impl VideoFrameEncodeSession for MjpegEncodeSession {
    fn track_config(&self) -> &VideoTrackConfig {
        &self.track_config
    }

    fn push_frame(
        &mut self,
        frame: &Yuv420Frame,
        ctx: &VideoConversionContext<'_>,
    ) -> ToolkitResult<Vec<DemuxedPacket>> {
        ctx.cancel.check()?;
        let matrix = ColorMatrix::for_dimensions(frame.width, frame.height);
        let rgb = yuv420_to_rgb24(frame, matrix)?;
        let mut jpeg_bytes = Vec::with_capacity(rgb.len() / 6);
        let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_bytes, self.quality);
        encoder
            .encode(&rgb, frame.width, frame.height, ColorType::Rgb8.into())
            .map_err(|err| ToolkitError::MalformedVideo {
                format: VideoFormat::Avi,
                reason: format!("MJPEG encode error: {err}"),
            })?;
        Ok(vec![DemuxedPacket {
            track: TrackKind::Video,
            pts_us: frame.pts_us,
            dts_us: frame.pts_us,
            duration_us: frame.duration_us,
            is_keyframe: true,
            data: jpeg_bytes,
        }])
    }

    fn finish(self: Box<Self>, ctx: &VideoConversionContext<'_>) -> ToolkitResult<Vec<DemuxedPacket>> {
        ctx.cancel.check()?;
        Ok(Vec::new())
    }
}
