use std::io::{Cursor, Read, Write};
use std::sync::{Arc, OnceLock};

use ::image::{DynamicImage, RgbaImage};
use flate2::read::GzDecoder;
use ico::{IconDir, IconDirEntry, IconImage, ResourceType};
use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{self, fontdb, ImageHrefResolver};

use crate::engines::ReadSeek;
use crate::error::{ToolkitError, ToolkitResult};
use crate::fonts::{bundled_font_slices, system_font_dirs};
use crate::formats::{EngineTier, ImageFormat};

use super::ico_codec::select_ico_sizes;
use super::{
    DecodedImage, ImageConversionContext, ImageConversionEngine, ImageReader, ImageResizeSpec,
    ImageSafetyLimits, MAX_SCALE_PERCENT, MIN_SCALE_PERCENT,
};

const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const GZIP_MAGIC: [u8; 2] = [0x1F, 0x8B];
const STANDARD_SVG_ICO_SIZES: [u32; 4] = [16, 32, 48, 256];

static SVG_FONTDB: OnceLock<Arc<fontdb::Database>> = OnceLock::new();

pub struct SvgReader;
pub struct SvgToIcoEngine;

/// Lazily initializes a cross-platform offline `fontdb::Database` seeded with
/// LocalConvert's bundled fonts first, then optional local OS font directories
/// for CJK and regional scripts.
fn svg_fontdb() -> &'static Arc<fontdb::Database> {
    SVG_FONTDB.get_or_init(|| {
        let mut db = fontdb::Database::new();
        for slice in bundled_font_slices() {
            db.load_font_source(fontdb::Source::Binary(Arc::new(slice)));
        }

        db.set_sans_serif_family("Noto Sans");
        db.set_serif_family("Libertinus Serif");
        db.set_monospace_family("DejaVu Sans Mono");
        db.set_cursive_family("Libertinus Serif");
        db.set_fantasy_family("Noto Sans");

        for dir in system_font_dirs() {
            if dir.is_dir() {
                db.load_fonts_dir(&dir);
            }
        }

        Arc::new(db)
    })
}

fn offline_usvg_options() -> usvg::Options<'static> {
    usvg::Options {
        resources_dir: None,
        font_family: "Noto Sans".to_string(),
        fontdb: Arc::clone(svg_fontdb()),
        image_href_resolver: ImageHrefResolver {
            resolve_data: ImageHrefResolver::default_data_resolver(),
            // Block all network URLs and local filesystem reads from <image href="...">.
            resolve_string: Box::new(|_, _| None),
        },
        ..usvg::Options::default()
    }
}

fn read_svg_xml_bounded(
    input: &mut dyn ReadSeek,
    ctx: &ImageConversionContext<'_>,
) -> ToolkitResult<Vec<u8>> {
    let max_bytes = ctx.limits.max_svg_xml_bytes;
    let raw = read_stream_bounded(
        input,
        max_bytes,
        ctx,
        "SVG input exceeds maximum allowed XML size.",
    )?;
    if raw.is_empty() {
        return Err(ToolkitError::MalformedImage {
            format: ImageFormat::Svg,
            reason: "SVG input is empty.".to_string(),
        });
    }

    let xml_bytes = if raw.starts_with(&GZIP_MAGIC) {
        decompress_svgz_bounded(&raw, max_bytes, ctx)?
    } else {
        raw
    };

    if xml_bytes.is_empty() {
        return Err(ToolkitError::MalformedImage {
            format: ImageFormat::Svg,
            reason: "SVG XML payload is empty.".to_string(),
        });
    }

    decode_utf16_bom_to_utf8(xml_bytes)
}

fn read_stream_bounded(
    input: &mut dyn ReadSeek,
    max_bytes: u64,
    ctx: &ImageConversionContext<'_>,
    limit_message: &str,
) -> ToolkitResult<Vec<u8>> {
    let mut out = Vec::new();
    let mut chunk = [0u8; STREAM_CHUNK_BYTES];

    loop {
        ctx.cancel.check()?;
        let n = match input.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        };

        let next_len = (out.len() as u64).saturating_add(n as u64);
        if next_len > max_bytes {
            return Err(ToolkitError::MalformedImage {
                format: ImageFormat::Svg,
                reason: limit_message.to_string(),
            });
        }
        out.extend_from_slice(&chunk[..n]);
    }

    Ok(out)
}

fn decompress_svgz_bounded(
    gzip_bytes: &[u8],
    max_bytes: u64,
    ctx: &ImageConversionContext<'_>,
) -> ToolkitResult<Vec<u8>> {
    let mut decoder = GzDecoder::new(Cursor::new(gzip_bytes));
    let mut out = Vec::new();
    let mut chunk = [0u8; STREAM_CHUNK_BYTES];

    loop {
        ctx.cancel.check()?;
        let n = match decoder.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(ToolkitError::MalformedImage {
                    format: ImageFormat::Svg,
                    reason: format!("Invalid compressed SVGZ stream: {err}"),
                });
            }
        };

        let next_len = (out.len() as u64).saturating_add(n as u64);
        if next_len > max_bytes {
            return Err(ToolkitError::MalformedImage {
                format: ImageFormat::Svg,
                reason: "Decompressed SVGZ exceeds maximum allowed XML size.".to_string(),
            });
        }
        out.extend_from_slice(&chunk[..n]);
    }

    Ok(out)
}

fn decode_utf16_bom_to_utf8(bytes: Vec<u8>) -> ToolkitResult<Vec<u8>> {
    let (rest, little_endian) = if let Some(stripped) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        (stripped, true)
    } else if let Some(stripped) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        (stripped, false)
    } else {
        return Ok(bytes);
    };

    if rest.len() % 2 != 0 {
        return Err(ToolkitError::MalformedImage {
            format: ImageFormat::Svg,
            reason: "Truncated UTF-16 SVG XML payload.".to_string(),
        });
    }

    let units = rest.chunks_exact(2).map(|pair| {
        if little_endian {
            u16::from_le_bytes([pair[0], pair[1]])
        } else {
            u16::from_be_bytes([pair[0], pair[1]])
        }
    });
    let mut utf8 = String::with_capacity(rest.len());
    for decoded in char::decode_utf16(units) {
        let ch = decoded.map_err(|_| ToolkitError::MalformedImage {
            format: ImageFormat::Svg,
            reason: "Invalid UTF-16 sequence in SVG XML.".to_string(),
        })?;
        utf8.push(ch);
    }
    Ok(utf8.into_bytes())
}

fn parse_svg_tree(
    input: &mut dyn ReadSeek,
    ctx: &ImageConversionContext<'_>,
) -> ToolkitResult<usvg::Tree> {
    let xml_bytes = read_svg_xml_bounded(input, ctx)?;
    ctx.cancel.check()?;
    let options = offline_usvg_options();
    let tree = usvg::Tree::from_data(&xml_bytes, &options).map_err(|err| {
        ToolkitError::MalformedImage {
            format: ImageFormat::Svg,
            reason: err.to_string(),
        }
    })?;
    ctx.cancel.check()?;
    Ok(tree)
}

fn positive_finite_f64_to_u32(
    value: f64,
    limits: &ImageSafetyLimits,
) -> ToolkitResult<u32> {
    if !value.is_finite() || value <= 0.0 {
        return Err(ToolkitError::MalformedImage {
            format: ImageFormat::Svg,
            reason: "SVG dimensions must be positive finite numbers.".to_string(),
        });
    }
    let rounded = value.round().max(1.0);
    if rounded > f64::from(u32::MAX) {
        return Err(ToolkitError::ImageDimensionsTooLarge {
            width: u32::MAX,
            height: 0,
            max_dimension: limits.max_dimension,
            max_pixels: limits.max_pixels,
        });
    }
    Ok(rounded as u32)
}

fn validate_rgba_budget(
    width: u32,
    height: u32,
    limits: &ImageSafetyLimits,
) -> ToolkitResult<()> {
    limits.validate_dimensions_for_format(ImageFormat::Svg, width, height)?;
    let bytes = u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(4);
    if bytes > limits.max_decoded_bytes {
        return Err(ToolkitError::ImageDimensionsTooLarge {
            width,
            height,
            max_dimension: limits.max_dimension,
            max_pixels: limits.max_pixels,
        });
    }
    Ok(())
}

/// Computes target raster dimensions directly from vector `tree.size()` and `resize`
/// so scaled vector exports rasterize sharp paths instead of upscaling a tiny bitmap.
fn compute_svg_target_dimensions(
    src_w: f64,
    src_h: f64,
    spec: ImageResizeSpec,
    limits: &ImageSafetyLimits,
) -> ToolkitResult<(u32, u32)> {
    if !src_w.is_finite() || !src_h.is_finite() || src_w <= 0.0 || src_h <= 0.0 {
        return Err(ToolkitError::MalformedImage {
            format: ImageFormat::Svg,
            reason: "SVG size must be positive and finite.".to_string(),
        });
    }

    let (dst_w, dst_h) = match spec {
        ImageResizeSpec::Original => (
            positive_finite_f64_to_u32(src_w, limits)?,
            positive_finite_f64_to_u32(src_h, limits)?,
        ),
        ImageResizeSpec::FitWithin {
            max_width,
            max_height,
            do_not_upscale,
        } => {
            let max_w = max_width.filter(|&w| w > 0);
            let max_h = max_height.filter(|&h| h > 0);
            if max_w.is_none() && max_h.is_none() {
                (
                    positive_finite_f64_to_u32(src_w, limits)?,
                    positive_finite_f64_to_u32(src_h, limits)?,
                )
            } else {
                let scale = match (max_w, max_h) {
                    (Some(mw), Some(mh)) => (f64::from(mw) / src_w).min(f64::from(mh) / src_h),
                    (Some(mw), None) => f64::from(mw) / src_w,
                    (None, Some(mh)) => f64::from(mh) / src_h,
                    (None, None) => unreachable!(),
                };

                if do_not_upscale && scale >= 1.0 {
                    (
                        positive_finite_f64_to_u32(src_w, limits)?,
                        positive_finite_f64_to_u32(src_h, limits)?,
                    )
                } else {
                    let mut w = positive_finite_f64_to_u32(src_w * scale, limits)?;
                    let mut h = positive_finite_f64_to_u32(src_h * scale, limits)?;
                    if let Some(mw) = max_w {
                        w = w.min(mw);
                    }
                    if let Some(mh) = max_h {
                        h = h.min(mh);
                    }
                    (w, h)
                }
            }
        }
        ImageResizeSpec::ScalePercent { percent } => {
            let clamped = percent.clamp(MIN_SCALE_PERCENT, MAX_SCALE_PERCENT);
            let factor = f64::from(clamped) / 100.0;
            (
                positive_finite_f64_to_u32(src_w * factor, limits)?,
                positive_finite_f64_to_u32(src_h * factor, limits)?,
            )
        }
    };

    validate_rgba_budget(dst_w, dst_h, limits)?;
    Ok((dst_w, dst_h))
}

fn pixmap_to_straight_rgba(pixmap: &Pixmap) -> ToolkitResult<RgbaImage> {
    let mut straight = Vec::with_capacity(pixmap.data().len());
    // tiny-skia stores premultiplied RGBA; image::RgbaImage expects straight RGBA.
    for px in pixmap.pixels() {
        let color = px.demultiply();
        straight.push(color.red());
        straight.push(color.green());
        straight.push(color.blue());
        straight.push(color.alpha());
    }
    RgbaImage::from_raw(pixmap.width(), pixmap.height(), straight).ok_or_else(|| {
        ToolkitError::MalformedImage {
            format: ImageFormat::Svg,
            reason: "Rasterized SVG pixel buffer size mismatch.".to_string(),
        }
    })
}

fn render_svg_to_rgba(
    tree: &usvg::Tree,
    dst_w: u32,
    dst_h: u32,
    limits: &ImageSafetyLimits,
) -> ToolkitResult<RgbaImage> {
    validate_rgba_budget(dst_w, dst_h, limits)?;
    let mut pixmap = Pixmap::new(dst_w, dst_h).ok_or_else(|| ToolkitError::MalformedImage {
        format: ImageFormat::Svg,
        reason: "Could not allocate rasterization surface for SVG.".to_string(),
    })?;

    let scale_x = dst_w as f32 / tree.size().width();
    let scale_y = dst_h as f32 / tree.size().height();
    resvg::render(tree, Transform::from_scale(scale_x, scale_y), &mut pixmap.as_mut());

    pixmap_to_straight_rgba(&pixmap)
}

fn render_svg_to_square_rgba(
    tree: &usvg::Tree,
    side: u32,
    limits: &ImageSafetyLimits,
) -> ToolkitResult<RgbaImage> {
    validate_rgba_budget(side, side, limits)?;
    let mut pixmap = Pixmap::new(side, side).ok_or_else(|| ToolkitError::MalformedImage {
        format: ImageFormat::Svg,
        reason: "Could not allocate icon surface for SVG.".to_string(),
    })?;

    let src_w = tree.size().width();
    let src_h = tree.size().height();
    let scale = (side as f32 / src_w).min(side as f32 / src_h);
    let draw_w = src_w * scale;
    let draw_h = src_h * scale;
    let tx = (side as f32 - draw_w) * 0.5;
    let ty = (side as f32 - draw_h) * 0.5;
    let transform = Transform::from_scale(scale, scale).post_translate(tx, ty);
    resvg::render(tree, transform, &mut pixmap.as_mut());

    pixmap_to_straight_rgba(&pixmap)
}

impl ImageReader for SvgReader {
    fn format(&self) -> ImageFormat {
        ImageFormat::Svg
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<DecodedImage> {
        let tree = parse_svg_tree(input, ctx)?;
        let src_w = f64::from(tree.size().width());
        let src_h = f64::from(tree.size().height());
        let (dst_w, dst_h) =
            compute_svg_target_dimensions(src_w, src_h, ctx.options.resize, ctx.limits)?;

        ctx.cancel.check()?;
        let rgba = render_svg_to_rgba(&tree, dst_w, dst_h, ctx.limits)?;
        ctx.cancel.check()?;

        let mut decoded = DecodedImage::new(DynamicImage::ImageRgba8(rgba), ImageFormat::Svg);
        decoded.resize_applied = true;
        Ok(decoded)
    }
}

impl ImageConversionEngine for SvgToIcoEngine {
    fn name(&self) -> &str {
        "svg-to-ico-vector"
    }

    fn tier(&self) -> EngineTier {
        EngineTier::Embedded
    }

    fn supports(&self, source: ImageFormat, target: ImageFormat) -> bool {
        source == ImageFormat::Svg && target == ImageFormat::Ico
    }

    fn convert(
        &self,
        _source: ImageFormat,
        _target: ImageFormat,
        input: &mut dyn ReadSeek,
        output: &mut dyn Write,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<()> {
        let tree = parse_svg_tree(input, ctx)?;
        let src_w = f64::from(tree.size().width());
        let src_h = f64::from(tree.size().height());

        let sizes = if ctx.options.resize == ImageResizeSpec::Original {
            // Validate natural viewBox/dimensions so oversized SVG bombs still fail safety checks.
            let nat_w = positive_finite_f64_to_u32(src_w, ctx.limits)?;
            let nat_h = positive_finite_f64_to_u32(src_h, ctx.limits)?;
            ctx.limits
                .validate_dimensions_for_format(ImageFormat::Svg, nat_w, nat_h)?;
            if ctx.options.ico_multi_size {
                STANDARD_SVG_ICO_SIZES.to_vec()
            } else {
                vec![256]
            }
        } else {
            let (dst_w, dst_h) =
                compute_svg_target_dimensions(src_w, src_h, ctx.options.resize, ctx.limits)?;
            select_ico_sizes(dst_w, dst_h, ctx.options.ico_multi_size)
        };

        let mut icon_dir = IconDir::new(ResourceType::Icon);
        for side in sizes {
            ctx.cancel.check()?;
            let rgba = render_svg_to_square_rgba(&tree, side, ctx.limits)?;
            let icon_img = IconImage::from_rgba_data(side, side, rgba.into_raw());
            let entry = IconDirEntry::encode(&icon_img).map_err(|err| {
                ToolkitError::MalformedImage {
                    format: ImageFormat::Ico,
                    reason: format!("Failed to encode {side}x{side} SVG ICO entry: {err}"),
                }
            })?;
            icon_dir.add_entry(entry);
        }

        ctx.cancel.check()?;
        icon_dir.write(output)?;
        Ok(())
    }
}
