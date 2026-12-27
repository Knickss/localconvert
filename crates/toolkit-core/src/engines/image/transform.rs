use std::io::{BufReader, ErrorKind, Read, Seek, SeekFrom};

use ::image::imageops::FilterType;
use ::image::metadata::Orientation;
use ::image::{DynamicImage, ImageDecoder, ImageError, Limits, Rgb, RgbImage};

use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{probe_image_header, ImageFormat};

use super::{
    DecodedImage, ImageConversionContext, ImageResizeSpec, ImageSafetyLimits, RgbColor,
    MAX_SCALE_PERCENT, MIN_SCALE_PERCENT,
};

pub fn build_image_limits(limits: &ImageSafetyLimits) -> Limits {
    let mut img_limits = Limits::default();
    img_limits.max_image_width = Some(limits.max_dimension);
    img_limits.max_image_height = Some(limits.max_dimension);
    img_limits.max_alloc = Some(limits.max_decoded_bytes);
    img_limits
}

/// Probes header dimensions before invoking format decoders so oversized synthetic
/// headers fail with `ImageDimensionsTooLarge` without allocating or buffering inputs.
pub fn check_header_limits<R: Read + Seek + ?Sized>(
    input: &mut R,
    format: ImageFormat,
    limits: &ImageSafetyLimits,
) -> ToolkitResult<Option<(u32, u32)>> {
    let mut reader_ref = &mut *input;
    let Some(meta) = probe_image_header(&mut reader_ref, None) else {
        return Ok(None);
    };
    if let (Some(width), Some(height)) = (meta.width, meta.height) {
        limits.validate_dimensions_for_format(format, width, height)?;
        return Ok(Some((width, height)));
    }
    Ok(None)
}

pub fn validate_decoder_limits<D: ImageDecoder>(
    decoder: &D,
    format: ImageFormat,
    limits: &ImageSafetyLimits,
) -> ToolkitResult<()> {
    let (width, height) = decoder.dimensions();
    limits.validate_dimensions_for_format(format, width, height)?;
    if decoder.total_bytes() > limits.max_decoded_bytes {
        return Err(ToolkitError::ImageDimensionsTooLarge {
            width,
            height,
            max_dimension: limits.max_dimension,
            max_pixels: limits.max_pixels,
        });
    }
    Ok(())
}

pub fn map_image_error(
    err: ImageError,
    format: ImageFormat,
    dims_hint: Option<(u32, u32)>,
    limits: &ImageSafetyLimits,
) -> ToolkitError {
    match err {
        ImageError::Limits(_) => ToolkitError::ImageDimensionsTooLarge {
            width: dims_hint.map(|d| d.0).unwrap_or(0),
            height: dims_hint.map(|d| d.1).unwrap_or(0),
            max_dimension: limits.max_dimension,
            max_pixels: limits.max_pixels,
        },
        ImageError::IoError(io_err)
            if matches!(
                io_err.kind(),
                ErrorKind::UnexpectedEof | ErrorKind::InvalidData
            ) =>
        {
            ToolkitError::MalformedImage {
                format,
                reason: io_err.to_string(),
            }
        }
        ImageError::IoError(io_err) => ToolkitError::Io(io_err),
        other => ToolkitError::MalformedImage {
            format,
            reason: other.to_string(),
        },
    }
}

/// Extracts EXIF `Orientation` (`1..=8`) from container formats supported by `kamadak-exif`
/// without loading full TIFF payloads into memory (`TiffDecoder::orientation()` handles TIFF).
pub fn read_exif_orientation<R: Read + Seek + ?Sized>(input: &mut R, format: ImageFormat) -> u8 {
    if !matches!(
        format,
        ImageFormat::Jpg | ImageFormat::Png | ImageFormat::Webp
    ) {
        return 1;
    }

    let Ok(start_pos) = input.stream_position() else {
        return 1;
    };

    let orientation = {
        let mut buf_reader = BufReader::new(&mut *input);
        let parsed = exif::Reader::new()
            .continue_on_error(true)
            .read_from_container(&mut buf_reader)
            .or_else(|err| err.distill_partial_result(|_| {}));

        match parsed {
            Ok(exif_data) => exif_data
                .get_field(exif::Tag::Orientation, exif::In::PRIMARY)
                .and_then(|field| field.value.get_uint(0))
                .and_then(|value| match value {
                    v @ 1..=8 => Some(v as u8),
                    _ => None,
                })
                .unwrap_or(1),
            Err(_) => 1,
        }
    };

    let _ = input.seek(SeekFrom::Start(start_pos));
    orientation
}

pub fn apply_exif_orientation(image: &mut DynamicImage, orientation: u8) {
    if let Some(orient) = Orientation::from_exif(orientation) {
        if orient != Orientation::NoTransforms {
            image.apply_orientation(orient);
        }
    }
}

/// Resets the EXIF `Orientation` tag to `NoTransforms` (1) when metadata is kept after
/// baking orientation into pixels. Drops raw EXIF if the tag could not be cleared safely
/// after applying a transform, preventing double-rotation in downstream viewers.
pub fn sanitize_preserved_exif(
    exif: Option<Vec<u8>>,
    applied_orientation: Orientation,
) -> Option<Vec<u8>> {
    let mut raw = exif?;
    let removed = Orientation::remove_from_exif_chunk(&mut raw);
    if applied_orientation != Orientation::NoTransforms && removed.is_none() {
        return None;
    }
    Some(raw)
}

pub fn compute_target_dimensions(
    src_width: u32,
    src_height: u32,
    spec: ImageResizeSpec,
    limits: &ImageSafetyLimits,
) -> ToolkitResult<(u32, u32)> {
    if src_width == 0 || src_height == 0 {
        return Ok((src_width, src_height));
    }

    match spec {
        ImageResizeSpec::Original => Ok((src_width, src_height)),
        ImageResizeSpec::FitWithin {
            max_width,
            max_height,
            do_not_upscale,
        } => {
            let max_w = max_width.filter(|&w| w > 0);
            let max_h = max_height.filter(|&h| h > 0);
            if max_w.is_none() && max_h.is_none() {
                return Ok((src_width, src_height));
            }

            let scale = match (max_w, max_h) {
                (Some(mw), Some(mh)) => (f64::from(mw) / f64::from(src_width))
                    .min(f64::from(mh) / f64::from(src_height)),
                (Some(mw), None) => f64::from(mw) / f64::from(src_width),
                (None, Some(mh)) => f64::from(mh) / f64::from(src_height),
                (None, None) => unreachable!(),
            };

            if do_not_upscale && scale >= 1.0 {
                return Ok((src_width, src_height));
            }

            let mut dst_w = (f64::from(src_width) * scale).round().max(1.0) as u32;
            let mut dst_h = (f64::from(src_height) * scale).round().max(1.0) as u32;

            if let Some(mw) = max_w {
                dst_w = dst_w.min(mw);
            }
            if let Some(mh) = max_h {
                dst_h = dst_h.min(mh);
            }

            limits.validate_dimensions(dst_w, dst_h)?;
            Ok((dst_w, dst_h))
        }
        ImageResizeSpec::ScalePercent { percent } => {
            let clamped = percent.clamp(MIN_SCALE_PERCENT, MAX_SCALE_PERCENT);
            if clamped == 100 {
                return Ok((src_width, src_height));
            }

            let factor = f64::from(clamped) / 100.0;
            let dst_w_f = (f64::from(src_width) * factor).round().max(1.0);
            let dst_h_f = (f64::from(src_height) * factor).round().max(1.0);

            if dst_w_f > f64::from(u32::MAX) || dst_h_f > f64::from(u32::MAX) {
                return Err(ToolkitError::ImageDimensionsTooLarge {
                    width: dst_w_f.min(f64::from(u32::MAX)) as u32,
                    height: dst_h_f.min(f64::from(u32::MAX)) as u32,
                    max_dimension: limits.max_dimension,
                    max_pixels: limits.max_pixels,
                });
            }

            let dst_w = dst_w_f as u32;
            let dst_h = dst_h_f as u32;
            limits.validate_dimensions(dst_w, dst_h)?;
            Ok((dst_w, dst_h))
        }
    }
}

pub fn apply_resize_if_needed(
    decoded: &mut DecodedImage,
    ctx: &ImageConversionContext<'_>,
) -> ToolkitResult<()> {
    if decoded.resize_applied {
        return Ok(());
    }

    ctx.cancel.check()?;
    let src_w = decoded.image.width();
    let src_h = decoded.image.height();
    let (dst_w, dst_h) = compute_target_dimensions(src_w, src_h, ctx.options.resize, ctx.limits)?;

    if (dst_w, dst_h) == (src_w, src_h) {
        decoded.resize_applied = true;
        return Ok(());
    }

    let estimated_bytes = u64::from(dst_w)
        .saturating_mul(u64::from(dst_h))
        .saturating_mul(u64::from(decoded.image.color().bytes_per_pixel()));
    if estimated_bytes > ctx.limits.max_decoded_bytes {
        return Err(ToolkitError::ImageDimensionsTooLarge {
            width: dst_w,
            height: dst_h,
            max_dimension: ctx.limits.max_dimension,
            max_pixels: ctx.limits.max_pixels,
        });
    }

    decoded.image = decoded
        .image
        .resize_exact(dst_w, dst_h, FilterType::Lanczos3);
    ctx.cancel.check()?;
    decoded.resize_applied = true;
    Ok(())
}

pub fn image_has_transparency(image: &DynamicImage) -> bool {
    if !image.color().has_alpha() {
        return false;
    }

    match image {
        DynamicImage::ImageRgba8(buf) => buf.pixels().any(|px| px[3] < u8::MAX),
        DynamicImage::ImageLumaA8(buf) => buf.pixels().any(|px| px[1] < u8::MAX),
        DynamicImage::ImageRgba16(buf) => buf.pixels().any(|px| px[3] < u16::MAX),
        DynamicImage::ImageLumaA16(buf) => buf.pixels().any(|px| px[1] < u16::MAX),
        DynamicImage::ImageRgba32F(buf) => buf.pixels().any(|px| px[3] < 1.0 - 1e-6),
        _ => false,
    }
}

pub fn flatten_to_rgb8(image: &DynamicImage, background: RgbColor) -> RgbImage {
    let blend = |fg: u8, bg: u8, alpha: u8| -> u8 {
        match alpha {
            0 => bg,
            255 => fg,
            a => {
                let a = u16::from(a);
                ((u16::from(fg) * a + u16::from(bg) * (255 - a) + 127) / 255) as u8
            }
        }
    };

    match image {
        DynamicImage::ImageRgb8(rgb) => rgb.clone(),
        DynamicImage::ImageRgba8(rgba) => {
            RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
                let [r, g, b, a] = rgba.get_pixel(x, y).0;
                Rgb([
                    blend(r, background.r, a),
                    blend(g, background.g, a),
                    blend(b, background.b, a),
                ])
            })
        }
        DynamicImage::ImageLumaA8(luma_a) => {
            RgbImage::from_fn(luma_a.width(), luma_a.height(), |x, y| {
                let [l, a] = luma_a.get_pixel(x, y).0;
                Rgb([
                    blend(l, background.r, a),
                    blend(l, background.g, a),
                    blend(l, background.b, a),
                ])
            })
        }
        DynamicImage::ImageRgba16(_)
        | DynamicImage::ImageLumaA16(_)
        | DynamicImage::ImageRgba32F(_) => {
            let rgba = image.to_rgba8();
            RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
                let [r, g, b, a] = rgba.get_pixel(x, y).0;
                Rgb([
                    blend(r, background.r, a),
                    blend(g, background.g, a),
                    blend(b, background.b, a),
                ])
            })
        }
        _ => image.to_rgb8(),
    }
}

#[cfg(test)]
mod tests {
    use ::image::{Rgba, RgbaImage};

    use super::*;

    fn distinct_2x3_image() -> DynamicImage {
        // Row 0: [1, 2]
        // Row 1: [3, 4]
        // Row 2: [5, 6]
        let mut img = RgbaImage::new(2, 3);
        let values: [(u32, u32, u8); 6] = [
            (0, 0, 1),
            (1, 0, 2),
            (0, 1, 3),
            (1, 1, 4),
            (0, 2, 5),
            (1, 2, 6),
        ];
        for (x, y, id) in values {
            img.put_pixel(x, y, Rgba([id, 0, 0, 255]));
        }
        DynamicImage::ImageRgba8(img)
    }

    fn ids_grid(img: &DynamicImage) -> Vec<Vec<u8>> {
        let rgba = img.to_rgba8();
        (0..rgba.height())
            .map(|y| (0..rgba.width()).map(|x| rgba.get_pixel(x, y)[0]).collect())
            .collect()
    }

    #[test]
    fn apply_exif_orientation_handles_all_eight_values() {
        let expected: [(u8, Vec<Vec<u8>>); 8] = [
            (1, vec![vec![1, 2], vec![3, 4], vec![5, 6]]),
            (2, vec![vec![2, 1], vec![4, 3], vec![6, 5]]),
            (3, vec![vec![6, 5], vec![4, 3], vec![2, 1]]),
            (4, vec![vec![5, 6], vec![3, 4], vec![1, 2]]),
            // Rotate90FlipH (transpose)
            (5, vec![vec![1, 3, 5], vec![2, 4, 6]]),
            // Rotate90 (CW)
            (6, vec![vec![5, 3, 1], vec![6, 4, 2]]),
            // Rotate270FlipH (transverse)
            (7, vec![vec![6, 4, 2], vec![5, 3, 1]]),
            // Rotate270 (CW = 90 CCW)
            (8, vec![vec![2, 4, 6], vec![1, 3, 5]]),
        ];

        for (code, grid) in expected {
            let mut img = distinct_2x3_image();
            apply_exif_orientation(&mut img, code);
            assert_eq!(ids_grid(&img), grid, "mismatch for orientation {code}");
        }
    }

    #[test]
    fn compute_target_dimensions_covers_fit_within_and_scale_percent() {
        let limits = ImageSafetyLimits::desktop();

        assert_eq!(
            compute_target_dimensions(400, 200, ImageResizeSpec::Original, &limits).unwrap(),
            (400, 200)
        );

        assert_eq!(
            compute_target_dimensions(
                400,
                200,
                ImageResizeSpec::FitWithin {
                    max_width: Some(100),
                    max_height: Some(100),
                    do_not_upscale: true,
                },
                &limits,
            )
            .unwrap(),
            (100, 50)
        );

        // Single bound and zero treated as None.
        assert_eq!(
            compute_target_dimensions(
                400,
                200,
                ImageResizeSpec::FitWithin {
                    max_width: Some(0),
                    max_height: Some(50),
                    do_not_upscale: true,
                },
                &limits,
            )
            .unwrap(),
            (100, 50)
        );
        assert_eq!(
            compute_target_dimensions(
                400,
                200,
                ImageResizeSpec::FitWithin {
                    max_width: Some(0),
                    max_height: Some(0),
                    do_not_upscale: true,
                },
                &limits,
            )
            .unwrap(),
            (400, 200)
        );

        // Do-not-upscale prevents enlarging smaller images.
        assert_eq!(
            compute_target_dimensions(
                60,
                40,
                ImageResizeSpec::FitWithin {
                    max_width: Some(200),
                    max_height: Some(200),
                    do_not_upscale: true,
                },
                &limits,
            )
            .unwrap(),
            (60, 40)
        );
        assert_eq!(
            compute_target_dimensions(
                60,
                40,
                ImageResizeSpec::FitWithin {
                    max_width: Some(200),
                    max_height: Some(200),
                    do_not_upscale: false,
                },
                &limits,
            )
            .unwrap(),
            (200, 133)
        );

        // ScalePercent downscale, upscale, clamping, and safety rejection.
        assert_eq!(
            compute_target_dimensions(
                400,
                200,
                ImageResizeSpec::ScalePercent { percent: 50 },
                &limits,
            )
            .unwrap(),
            (200, 100)
        );
        assert_eq!(
            compute_target_dimensions(
                100,
                100,
                ImageResizeSpec::ScalePercent { percent: 999 },
                &limits,
            )
            .unwrap(),
            (400, 400)
        );
        assert!(matches!(
            compute_target_dimensions(
                10_000,
                10_000,
                ImageResizeSpec::ScalePercent { percent: 200 },
                &limits,
            ),
            Err(ToolkitError::ImageDimensionsTooLarge { .. })
        ));
    }

    #[test]
    fn flatten_to_rgb8_composites_alpha_against_background() {
        let mut rgba = RgbaImage::new(3, 1);
        rgba.put_pixel(0, 0, Rgba([200, 100, 50, 0]));
        rgba.put_pixel(1, 0, Rgba([200, 100, 50, 128]));
        rgba.put_pixel(2, 0, Rgba([200, 100, 50, 255]));
        let dyn_img = DynamicImage::ImageRgba8(rgba);

        assert!(image_has_transparency(&dyn_img));

        let on_white = flatten_to_rgb8(&dyn_img, RgbColor::WHITE);
        assert_eq!(on_white.get_pixel(0, 0).0, [255, 255, 255]);
        assert_eq!(on_white.get_pixel(1, 0).0, [227, 177, 152]);
        assert_eq!(on_white.get_pixel(2, 0).0, [200, 100, 50]);

        let on_black = flatten_to_rgb8(&dyn_img, RgbColor::BLACK);
        assert_eq!(on_black.get_pixel(0, 0).0, [0, 0, 0]);
        assert_eq!(on_black.get_pixel(1, 0).0, [100, 50, 25]);
        assert_eq!(on_black.get_pixel(2, 0).0, [200, 100, 50]);

        let custom = RgbColor::new(10, 20, 30);
        let on_custom = flatten_to_rgb8(&dyn_img, custom);
        assert_eq!(on_custom.get_pixel(0, 0).0, [10, 20, 30]);
        assert_eq!(on_custom.get_pixel(2, 0).0, [200, 100, 50]);

        let opaque = DynamicImage::ImageRgb8(on_white);
        assert!(!image_has_transparency(&opaque));
    }
}
