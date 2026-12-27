use std::io::{BufReader, Cursor, Read, Seek, SeekFrom, Write};

use ::image::codecs::ico::IcoDecoder;
use ::image::codecs::png::PngDecoder;
use ::image::imageops::{overlay, resize, FilterType};
use ::image::{DynamicImage, ImageDecoder, Rgba, RgbaImage};
use ico::{IconDir, IconDirEntry, IconImage, ResourceType};

use crate::engines::ReadSeek;
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::ImageFormat;

use super::transform::{build_image_limits, map_image_error, validate_decoder_limits};
use super::{DecodedImage, ImageConversionContext, ImageReader, ImageSafetyLimits, ImageWriter};

const MAX_ICO_ENTRIES: u16 = 256;
const STANDARD_ICO_SIZES: [u32; 4] = [16, 32, 48, 256];

pub struct IcoReader;
pub struct IcoWriter;

impl ImageReader for IcoReader {
    fn format(&self) -> ImageFormat {
        ImageFormat::Ico
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<DecodedImage> {
        ctx.cancel.check()?;
        let start_pos = input.stream_position()?;
        validate_ico_directory_bounds(input, start_pos, ctx.limits)?;
        input.seek(SeekFrom::Start(start_pos))?;

        let icon_dir_result = IconDir::read(&mut *input);
        let icon_dir = match icon_dir_result {
            Ok(dir) => dir,
            Err(_) => {
                // Some .NET-generated ICO files set ICONDIRENTRY.reserved = 255, which
                // ico::IconDir::read rejects. Fall back to image's IcoDecoder.
                input.seek(SeekFrom::Start(start_pos))?;
                let mut decoder = IcoDecoder::new(BufReader::new(&mut *input))
                    .map_err(|err| map_image_error(err, ImageFormat::Ico, None, ctx.limits))?;
                let dims = decoder.dimensions();
                validate_decoder_limits(&decoder, ImageFormat::Ico, ctx.limits)?;
                decoder
                    .set_limits(build_image_limits(ctx.limits))
                    .map_err(|err| {
                        map_image_error(err, ImageFormat::Ico, Some(dims), ctx.limits)
                    })?;
                ctx.cancel.check()?;
                let image = DynamicImage::from_decoder(decoder).map_err(|err| {
                    map_image_error(err, ImageFormat::Ico, Some(dims), ctx.limits)
                })?;
                return Ok(DecodedImage::new(image, ImageFormat::Ico));
            }
        };

        let best = icon_dir
            .entries()
            .iter()
            .max_by_key(|entry| {
                let area = u64::from(entry.width()).saturating_mul(u64::from(entry.height()));
                (area, entry.bits_per_pixel())
            })
            .ok_or_else(|| ToolkitError::MalformedImage {
                format: ImageFormat::Ico,
                reason: "ICO directory contains no image entries.".to_string(),
            })?;

        ctx.limits
            .validate_dimensions_for_format(ImageFormat::Ico, best.width(), best.height())?;
        ctx.cancel.check()?;

        let image = if best.is_png() {
            // Decode PNG entries via image's PngDecoder to support indexed, RGB, grayscale,
            // and 16-bit PNGs that ico 0.6.0's read_png rejects.
            let mut png_decoder = PngDecoder::with_limits(
                BufReader::new(Cursor::new(best.data())),
                build_image_limits(ctx.limits),
            )
            .map_err(|err| {
                map_image_error(
                    err,
                    ImageFormat::Ico,
                    Some((best.width(), best.height())),
                    ctx.limits,
                )
            })?;
            let dims = png_decoder.dimensions();
            validate_decoder_limits(&png_decoder, ImageFormat::Ico, ctx.limits)?;
            let _ = png_decoder.set_limits(build_image_limits(ctx.limits));
            DynamicImage::from_decoder(png_decoder).map_err(|err| {
                map_image_error(err, ImageFormat::Ico, Some(dims), ctx.limits)
            })?
        } else {
            let icon_img = best.decode().map_err(|err| ToolkitError::MalformedImage {
                format: ImageFormat::Ico,
                reason: err.to_string(),
            })?;
            let rgba =
                RgbaImage::from_raw(icon_img.width(), icon_img.height(), icon_img.rgba_data().to_vec())
                    .ok_or_else(|| ToolkitError::MalformedImage {
                        format: ImageFormat::Ico,
                        reason: "Decoded ICO entry buffer length did not match dimensions."
                            .to_string(),
                    })?;
            DynamicImage::ImageRgba8(rgba)
        };

        ctx.cancel.check()?;
        Ok(DecodedImage::new(image, ImageFormat::Ico))
    }
}

impl ImageWriter for IcoWriter {
    fn format(&self) -> ImageFormat {
        ImageFormat::Ico
    }

    fn write(
        &self,
        decoded: &DecodedImage,
        output: &mut dyn Write,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        let src_w = decoded.image.width();
        let src_h = decoded.image.height();
        if src_w == 0 || src_h == 0 {
            return Err(ToolkitError::MalformedImage {
                format: ImageFormat::Ico,
                reason: "Image dimensions must be non-zero.".to_string(),
            });
        }

        let sizes = select_ico_sizes(src_w, src_h, ctx.options.ico_multi_size);
        let rgba_src = decoded.image.to_rgba8();
        let mut icon_dir = IconDir::new(ResourceType::Icon);

        for side in sizes {
            ctx.cancel.check()?;
            let canvas = render_ico_frame(&rgba_src, side);
            let icon_img = IconImage::from_rgba_data(side, side, canvas.into_raw());
            let entry = IconDirEntry::encode(&icon_img).map_err(|err| {
                ToolkitError::MalformedImage {
                    format: ImageFormat::Ico,
                    reason: format!("Failed to encode {side}x{side} ICO entry: {err}"),
                }
            })?;
            icon_dir.add_entry(entry);
        }

        ctx.cancel.check()?;
        icon_dir.write(output)?;
        Ok(())
    }
}

pub fn select_ico_sizes(src_w: u32, src_h: u32, multi_size: bool) -> Vec<u32> {
    let max_dim = src_w.max(src_h).max(1);
    if !multi_size {
        return vec![max_dim.min(256)];
    }

    let sizes: Vec<u32> = STANDARD_ICO_SIZES
        .into_iter()
        .filter(|&size| size <= max_dim)
        .collect();
    if sizes.is_empty() {
        vec![max_dim]
    } else {
        sizes
    }
}

fn render_ico_frame(rgba_src: &RgbaImage, side: u32) -> RgbaImage {
    let src_w = rgba_src.width();
    let src_h = rgba_src.height();
    let scale = (f64::from(side) / f64::from(src_w)).min(f64::from(side) / f64::from(src_h));
    let fit_w = (f64::from(src_w) * scale).round().clamp(1.0, f64::from(side)) as u32;
    let fit_h = (f64::from(src_h) * scale).round().clamp(1.0, f64::from(side)) as u32;

    let mut canvas = RgbaImage::from_pixel(side, side, Rgba([0, 0, 0, 0]));
    let offset_x = i64::from((side - fit_w) / 2);
    let offset_y = i64::from((side - fit_h) / 2);

    if (fit_w, fit_h) == (src_w, src_h) {
        overlay(&mut canvas, rgba_src, offset_x, offset_y);
    } else {
        let resized = resize(rgba_src, fit_w, fit_h, FilterType::Lanczos3);
        overlay(&mut canvas, &resized, offset_x, offset_y);
    }

    canvas
}

/// Validates ICONDIR and all ICONDIRENTRY spans before calling `ico::IconDir::read`,
/// which allocates `Vec::with_capacity(num_entries)` and buffers all entry payloads eagerly.
fn validate_ico_directory_bounds<R: Read + Seek + ?Sized>(
    input: &mut R,
    start_pos: u64,
    limits: &ImageSafetyLimits,
) -> ToolkitResult<()> {
    let end_pos = input.seek(SeekFrom::End(0))?;
    let rel_len = end_pos.saturating_sub(start_pos);
    if rel_len < 6 {
        return Err(ToolkitError::MalformedImage {
            format: ImageFormat::Ico,
            reason: "Truncated ICO directory header.".to_string(),
        });
    }

    input.seek(SeekFrom::Start(start_pos))?;
    let mut header = [0u8; 6];
    input.read_exact(&mut header)?;

    let reserved = u16::from_le_bytes([header[0], header[1]]);
    let resource_type = u16::from_le_bytes([header[2], header[3]]);
    let count = u16::from_le_bytes([header[4], header[5]]);

    if reserved != 0 || resource_type != 1 {
        return Err(ToolkitError::MalformedImage {
            format: ImageFormat::Ico,
            reason: "Invalid ICO header signature or resource type.".to_string(),
        });
    }
    if count == 0 || count > MAX_ICO_ENTRIES {
        return Err(ToolkitError::MalformedImage {
            format: ImageFormat::Ico,
            reason: format!("Invalid ICO entry count: {count}."),
        });
    }

    let dir_end = 6u64 + u64::from(count) * 16;
    if rel_len < dir_end {
        return Err(ToolkitError::MalformedImage {
            format: ImageFormat::Ico,
            reason: "Truncated ICO entry directory table.".to_string(),
        });
    }

    let mut total_payload = 0u64;
    let mut entry_buf = [0u8; 16];
    for _ in 0..count {
        input.read_exact(&mut entry_buf)?;
        let data_size = u64::from(u32::from_le_bytes([
            entry_buf[8],
            entry_buf[9],
            entry_buf[10],
            entry_buf[11],
        ]));
        let data_offset = u64::from(u32::from_le_bytes([
            entry_buf[12],
            entry_buf[13],
            entry_buf[14],
            entry_buf[15],
        ]));
        if data_size == 0
            || data_offset < dir_end
            || data_offset
                .checked_add(data_size)
                .is_none_or(|end| end > rel_len)
        {
            return Err(ToolkitError::MalformedImage {
                format: ImageFormat::Ico,
                reason: "ICO entry data span is invalid or out of bounds.".to_string(),
            });
        }

        total_payload = total_payload
            .checked_add(data_size)
            .ok_or_else(|| ToolkitError::MalformedImage {
                format: ImageFormat::Ico,
                reason: "ICO payload size overflow.".to_string(),
            })?;
        if total_payload > limits.max_decoded_bytes {
            return Err(ToolkitError::ImageDimensionsTooLarge {
                width: 0,
                height: 0,
                max_dimension: limits.max_dimension,
                max_pixels: limits.max_pixels,
            });
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_ico_sizes_matches_source_bounds_and_mode() {
        assert_eq!(select_ico_sizes(1200, 800, true), vec![16, 32, 48, 256]);
        assert_eq!(select_ico_sizes(1200, 800, false), vec![256]);
        assert_eq!(select_ico_sizes(40, 24, true), vec![16, 32]);
        assert_eq!(select_ico_sizes(12, 8, true), vec![12]);
        assert_eq!(select_ico_sizes(64, 64, false), vec![64]);
    }
}
