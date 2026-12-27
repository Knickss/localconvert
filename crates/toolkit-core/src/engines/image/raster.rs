use std::fs::{self, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use ::image::codecs::bmp::{BmpDecoder, BmpEncoder};
use ::image::codecs::gif::{GifDecoder, GifEncoder};
use ::image::codecs::jpeg::{JpegDecoder, JpegEncoder};
use ::image::codecs::png::{CompressionType, FilterType, PngDecoder, PngEncoder};
use ::image::codecs::tiff::{TiffDecoder, TiffEncoder};
use ::image::codecs::webp::{WebPDecoder, WebPEncoder};
use ::image::metadata::Orientation;
use ::image::{AnimationDecoder, DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder};

use crate::engines::ReadSeek;
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::ImageFormat;

use super::transform::{
    apply_exif_orientation, build_image_limits, check_header_limits, flatten_to_rgb8,
    image_has_transparency, map_image_error, read_exif_orientation, sanitize_preserved_exif,
    validate_decoder_limits,
};
use super::{DecodedImage, ImageConversionContext, ImageReader, ImageWriter};

const MAX_JPEG_EXIF_BYTES: usize = 65_520;
const GIF_ENCODE_SPEED: i32 = 10;
const STREAM_COPY_CHUNK_BYTES: usize = 64 * 1024;

static TIFF_STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

struct StagingFileGuard {
    path: PathBuf,
}

impl Drop for StagingFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub struct PngReader;
pub struct PngWriter;
pub struct JpgReader;
pub struct JpgWriter;
pub struct WebpReader;
pub struct WebpWriter;
pub struct GifReader;
pub struct GifWriter;
pub struct BmpReader;
pub struct BmpWriter;
pub struct TiffReader;
pub struct TiffWriter;

impl ImageReader for PngReader {
    fn format(&self) -> ImageFormat {
        ImageFormat::Png
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<DecodedImage> {
        ctx.cancel.check()?;
        let dims_hint = check_header_limits(input, ImageFormat::Png, ctx.limits)?;
        let container_orientation = read_exif_orientation(input, ImageFormat::Png);

        let mut decoder = PngDecoder::with_limits(
            BufReader::new(&mut *input),
            build_image_limits(ctx.limits),
        )
        .map_err(|err| map_image_error(err, ImageFormat::Png, dims_hint, ctx.limits))?;
        let dims = decoder.dimensions();
        validate_decoder_limits(&decoder, ImageFormat::Png, ctx.limits)?;

        let (exif_metadata, icc_profile) = if ctx.options.strip_metadata {
            (None, None)
        } else {
            (
                decoder.exif_metadata().ok().flatten(),
                decoder.icc_profile().ok().flatten(),
            )
        };

        ctx.cancel.check()?;
        let mut image = DynamicImage::from_decoder(decoder)
            .map_err(|err| map_image_error(err, ImageFormat::Png, Some(dims), ctx.limits))?;
        ctx.cancel.check()?;

        let applied_orientation =
            Orientation::from_exif(container_orientation).unwrap_or(Orientation::NoTransforms);
        apply_exif_orientation(&mut image, container_orientation);

        let mut decoded = DecodedImage::new(image, ImageFormat::Png);
        decoded.exif_metadata = sanitize_preserved_exif(exif_metadata, applied_orientation);
        decoded.icc_profile = icc_profile;
        Ok(decoded)
    }
}

impl ImageWriter for PngWriter {
    fn format(&self) -> ImageFormat {
        ImageFormat::Png
    }

    fn write(
        &self,
        decoded: &DecodedImage,
        output: &mut dyn Write,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        let mut encoder =
            PngEncoder::new_with_quality(output, CompressionType::Default, FilterType::Adaptive);
        if !ctx.options.strip_metadata {
            if let Some(ref icc) = decoded.icc_profile {
                let _ = encoder.set_icc_profile(icc.clone());
            }
            if let Some(ref exif) = decoded.exif_metadata {
                let _ = encoder.set_exif_metadata(exif.clone());
            }
        }

        let dims = (decoded.image.width(), decoded.image.height());
        let encode_result = match &decoded.image {
            DynamicImage::ImageLuma8(buf) => {
                encoder.write_image(buf.as_raw(), dims.0, dims.1, ExtendedColorType::L8)
            }
            DynamicImage::ImageLumaA8(buf) => {
                encoder.write_image(buf.as_raw(), dims.0, dims.1, ExtendedColorType::La8)
            }
            DynamicImage::ImageRgb8(buf) => {
                encoder.write_image(buf.as_raw(), dims.0, dims.1, ExtendedColorType::Rgb8)
            }
            DynamicImage::ImageRgba8(buf) => {
                encoder.write_image(buf.as_raw(), dims.0, dims.1, ExtendedColorType::Rgba8)
            }
            DynamicImage::ImageLuma16(buf) => encoder.write_image(
                bytemuck_u16_to_ne_bytes(buf.as_raw()).as_slice(),
                dims.0,
                dims.1,
                ExtendedColorType::L16,
            ),
            DynamicImage::ImageLumaA16(buf) => encoder.write_image(
                bytemuck_u16_to_ne_bytes(buf.as_raw()).as_slice(),
                dims.0,
                dims.1,
                ExtendedColorType::La16,
            ),
            DynamicImage::ImageRgb16(buf) => encoder.write_image(
                bytemuck_u16_to_ne_bytes(buf.as_raw()).as_slice(),
                dims.0,
                dims.1,
                ExtendedColorType::Rgb16,
            ),
            DynamicImage::ImageRgba16(buf) => encoder.write_image(
                bytemuck_u16_to_ne_bytes(buf.as_raw()).as_slice(),
                dims.0,
                dims.1,
                ExtendedColorType::Rgba16,
            ),
            DynamicImage::ImageRgb32F(_) => {
                let converted = decoded.image.to_rgb16();
                encoder.write_image(
                    bytemuck_u16_to_ne_bytes(converted.as_raw()).as_slice(),
                    dims.0,
                    dims.1,
                    ExtendedColorType::Rgb16,
                )
            }
            DynamicImage::ImageRgba32F(_) => {
                let converted = decoded.image.to_rgba16();
                encoder.write_image(
                    bytemuck_u16_to_ne_bytes(converted.as_raw()).as_slice(),
                    dims.0,
                    dims.1,
                    ExtendedColorType::Rgba16,
                )
            }
            _ => {
                let converted = decoded.image.to_rgba8();
                encoder.write_image(converted.as_raw(), dims.0, dims.1, ExtendedColorType::Rgba8)
            }
        };

        encode_result.map_err(|err| map_image_error(err, ImageFormat::Png, Some(dims), ctx.limits))
    }
}

impl ImageReader for JpgReader {
    fn format(&self) -> ImageFormat {
        ImageFormat::Jpg
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<DecodedImage> {
        ctx.cancel.check()?;
        // Validate header dimensions BEFORE JpegDecoder::new buffers the stream.
        let dims_hint = check_header_limits(input, ImageFormat::Jpg, ctx.limits)?;
        let container_orientation = read_exif_orientation(input, ImageFormat::Jpg);

        let mut decoder = JpegDecoder::new(BufReader::new(&mut *input))
            .map_err(|err| map_image_error(err, ImageFormat::Jpg, dims_hint, ctx.limits))?;
        let dims = decoder.dimensions();
        validate_decoder_limits(&decoder, ImageFormat::Jpg, ctx.limits)?;
        decoder
            .set_limits(build_image_limits(ctx.limits))
            .map_err(|err| map_image_error(err, ImageFormat::Jpg, Some(dims), ctx.limits))?;

        let applied_orientation = if container_orientation != 1 {
            Orientation::from_exif(container_orientation).unwrap_or(Orientation::NoTransforms)
        } else {
            decoder.orientation().unwrap_or(Orientation::NoTransforms)
        };

        let (exif_metadata, icc_profile) = if ctx.options.strip_metadata {
            (None, None)
        } else {
            (
                decoder.exif_metadata().ok().flatten(),
                decoder.icc_profile().ok().flatten(),
            )
        };

        ctx.cancel.check()?;
        let mut image = DynamicImage::from_decoder(decoder)
            .map_err(|err| map_image_error(err, ImageFormat::Jpg, Some(dims), ctx.limits))?;
        ctx.cancel.check()?;

        apply_exif_orientation(&mut image, applied_orientation.to_exif());

        let mut decoded = DecodedImage::new(image, ImageFormat::Jpg);
        decoded.exif_metadata = sanitize_preserved_exif(exif_metadata, applied_orientation);
        decoded.icc_profile = icc_profile;
        Ok(decoded)
    }
}

impl ImageWriter for JpgWriter {
    fn format(&self) -> ImageFormat {
        ImageFormat::Jpg
    }

    fn write(
        &self,
        decoded: &DecodedImage,
        output: &mut dyn Write,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        let mut encoder = JpegEncoder::new_with_quality(output, ctx.options.clamped_quality());
        if !ctx.options.strip_metadata {
            if let Some(ref icc) = decoded.icc_profile {
                let _ = encoder.set_icc_profile(icc.clone());
            }
            if let Some(ref exif) = decoded.exif_metadata {
                // Guard JPEG APP1 segment u16 length limit (65,535 - 2 len - 6 "Exif\0\0").
                if exif.len() <= MAX_JPEG_EXIF_BYTES {
                    let _ = encoder.set_exif_metadata(exif.clone());
                }
            }
        }

        let dims = (decoded.image.width(), decoded.image.height());
        let encode_result = match &decoded.image {
            DynamicImage::ImageLuma8(gray) => {
                encoder.write_image(gray.as_raw(), dims.0, dims.1, ExtendedColorType::L8)
            }
            _ => {
                let rgb = flatten_to_rgb8(&decoded.image, ctx.options.background);
                encoder.write_image(rgb.as_raw(), dims.0, dims.1, ExtendedColorType::Rgb8)
            }
        };

        encode_result.map_err(|err| map_image_error(err, ImageFormat::Jpg, Some(dims), ctx.limits))
    }
}

impl ImageReader for WebpReader {
    fn format(&self) -> ImageFormat {
        ImageFormat::Webp
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<DecodedImage> {
        ctx.cancel.check()?;
        let dims_hint = check_header_limits(input, ImageFormat::Webp, ctx.limits)?;
        let container_orientation = read_exif_orientation(input, ImageFormat::Webp);

        let mut decoder = WebPDecoder::new(BufReader::new(&mut *input))
            .map_err(|err| map_image_error(err, ImageFormat::Webp, dims_hint, ctx.limits))?;
        let dims = decoder.dimensions();
        validate_decoder_limits(&decoder, ImageFormat::Webp, ctx.limits)?;

        let applied_orientation = if container_orientation != 1 {
            Orientation::from_exif(container_orientation).unwrap_or(Orientation::NoTransforms)
        } else {
            decoder.orientation().unwrap_or(Orientation::NoTransforms)
        };

        let (exif_metadata, icc_profile) = if ctx.options.strip_metadata {
            (None, None)
        } else {
            (
                decoder.exif_metadata().ok().flatten(),
                decoder.icc_profile().ok().flatten(),
            )
        };

        ctx.cancel.check()?;
        let mut image = DynamicImage::from_decoder(decoder)
            .map_err(|err| map_image_error(err, ImageFormat::Webp, Some(dims), ctx.limits))?;
        ctx.cancel.check()?;

        apply_exif_orientation(&mut image, applied_orientation.to_exif());

        let mut decoded = DecodedImage::new(image, ImageFormat::Webp);
        decoded.exif_metadata = sanitize_preserved_exif(exif_metadata, applied_orientation);
        decoded.icc_profile = icc_profile;
        Ok(decoded)
    }
}

impl ImageWriter for WebpWriter {
    fn format(&self) -> ImageFormat {
        ImageFormat::Webp
    }

    fn write(
        &self,
        decoded: &DecodedImage,
        output: &mut dyn Write,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        let mut encoder = WebPEncoder::new_lossless(output);
        if !ctx.options.strip_metadata {
            if let Some(ref icc) = decoded.icc_profile {
                let _ = encoder.set_icc_profile(icc.clone());
            }
            if let Some(ref exif) = decoded.exif_metadata {
                let _ = encoder.set_exif_metadata(exif.clone());
            }
        }

        let dims = (decoded.image.width(), decoded.image.height());
        let encode_result = match &decoded.image {
            DynamicImage::ImageLuma8(buf) => {
                encoder.write_image(buf.as_raw(), dims.0, dims.1, ExtendedColorType::L8)
            }
            DynamicImage::ImageLumaA8(buf) => {
                encoder.write_image(buf.as_raw(), dims.0, dims.1, ExtendedColorType::La8)
            }
            DynamicImage::ImageRgb8(buf) => {
                encoder.write_image(buf.as_raw(), dims.0, dims.1, ExtendedColorType::Rgb8)
            }
            DynamicImage::ImageRgba8(buf) => {
                encoder.write_image(buf.as_raw(), dims.0, dims.1, ExtendedColorType::Rgba8)
            }
            DynamicImage::ImageLuma16(_) => {
                let buf = decoded.image.to_luma8();
                encoder.write_image(buf.as_raw(), dims.0, dims.1, ExtendedColorType::L8)
            }
            DynamicImage::ImageLumaA16(_) => {
                let buf = decoded.image.to_luma_alpha8();
                encoder.write_image(buf.as_raw(), dims.0, dims.1, ExtendedColorType::La8)
            }
            DynamicImage::ImageRgb16(_) | DynamicImage::ImageRgb32F(_) => {
                let buf = decoded.image.to_rgb8();
                encoder.write_image(buf.as_raw(), dims.0, dims.1, ExtendedColorType::Rgb8)
            }
            DynamicImage::ImageRgba16(_) | DynamicImage::ImageRgba32F(_) => {
                let buf = decoded.image.to_rgba8();
                encoder.write_image(buf.as_raw(), dims.0, dims.1, ExtendedColorType::Rgba8)
            }
            _ => {
                let buf = decoded.image.to_rgba8();
                encoder.write_image(buf.as_raw(), dims.0, dims.1, ExtendedColorType::Rgba8)
            }
        };

        encode_result.map_err(|err| map_image_error(err, ImageFormat::Webp, Some(dims), ctx.limits))
    }
}

impl ImageReader for GifReader {
    fn format(&self) -> ImageFormat {
        ImageFormat::Gif
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<DecodedImage> {
        ctx.cancel.check()?;
        let dims_hint = check_header_limits(input, ImageFormat::Gif, ctx.limits)?;

        let mut decoder = GifDecoder::new(BufReader::new(&mut *input))
            .map_err(|err| map_image_error(err, ImageFormat::Gif, dims_hint, ctx.limits))?;
        let dims = decoder.dimensions();
        validate_decoder_limits(&decoder, ImageFormat::Gif, ctx.limits)?;
        decoder
            .set_limits(build_image_limits(ctx.limits))
            .map_err(|err| map_image_error(err, ImageFormat::Gif, Some(dims), ctx.limits))?;

        ctx.cancel.check()?;
        let mut frames = decoder.into_frames();
        let first_frame = frames
            .next()
            .ok_or_else(|| ToolkitError::MalformedImage {
                format: ImageFormat::Gif,
                reason: "GIF contains no image frames.".to_string(),
            })?
            .map_err(|err| map_image_error(err, ImageFormat::Gif, Some(dims), ctx.limits))?;
        ctx.cancel.check()?;

        Ok(DecodedImage::new(
            DynamicImage::ImageRgba8(first_frame.into_buffer()),
            ImageFormat::Gif,
        ))
    }
}

impl ImageWriter for GifWriter {
    fn format(&self) -> ImageFormat {
        ImageFormat::Gif
    }

    fn write(
        &self,
        decoded: &DecodedImage,
        output: &mut dyn Write,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        let dims = (decoded.image.width(), decoded.image.height());
        let encoder = GifEncoder::new_with_speed(output, GIF_ENCODE_SPEED);

        let encode_result = if image_has_transparency(&decoded.image) {
            let rgba = decoded.image.to_rgba8();
            encoder.write_image(rgba.as_raw(), dims.0, dims.1, ExtendedColorType::Rgba8)
        } else {
            let rgb = decoded.image.to_rgb8();
            encoder.write_image(rgb.as_raw(), dims.0, dims.1, ExtendedColorType::Rgb8)
        };

        encode_result.map_err(|err| map_image_error(err, ImageFormat::Gif, Some(dims), ctx.limits))
    }
}

impl ImageReader for BmpReader {
    fn format(&self) -> ImageFormat {
        ImageFormat::Bmp
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<DecodedImage> {
        ctx.cancel.check()?;
        // Probe first because BmpDecoder enforces a hardcoded 65,535 cap as DecodingError.
        let dims_hint = check_header_limits(input, ImageFormat::Bmp, ctx.limits)?;

        let decoder = BmpDecoder::new(BufReader::new(&mut *input))
            .map_err(|err| map_image_error(err, ImageFormat::Bmp, dims_hint, ctx.limits))?;
        let dims = decoder.dimensions();
        validate_decoder_limits(&decoder, ImageFormat::Bmp, ctx.limits)?;

        ctx.cancel.check()?;
        let image = DynamicImage::from_decoder(decoder)
            .map_err(|err| map_image_error(err, ImageFormat::Bmp, Some(dims), ctx.limits))?;
        ctx.cancel.check()?;

        Ok(DecodedImage::new(image, ImageFormat::Bmp))
    }
}

impl ImageWriter for BmpWriter {
    fn format(&self) -> ImageFormat {
        ImageFormat::Bmp
    }

    fn write(
        &self,
        decoded: &DecodedImage,
        output: &mut dyn Write,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        let dims = (decoded.image.width(), decoded.image.height());
        let mut out_ref = output;
        let encoder = BmpEncoder::new(&mut out_ref);

        let encode_result = if image_has_transparency(&decoded.image) {
            let rgba = decoded.image.to_rgba8();
            encoder.write_image(rgba.as_raw(), dims.0, dims.1, ExtendedColorType::Rgba8)
        } else {
            let rgb = decoded.image.to_rgb8();
            encoder.write_image(rgb.as_raw(), dims.0, dims.1, ExtendedColorType::Rgb8)
        };

        encode_result.map_err(|err| map_image_error(err, ImageFormat::Bmp, Some(dims), ctx.limits))
    }
}

impl ImageReader for TiffReader {
    fn format(&self) -> ImageFormat {
        ImageFormat::Tiff
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<DecodedImage> {
        ctx.cancel.check()?;
        let dims_hint = check_header_limits(input, ImageFormat::Tiff, ctx.limits)?;

        let mut decoder = TiffDecoder::new(BufReader::new(&mut *input))
            .map_err(|err| map_image_error(err, ImageFormat::Tiff, dims_hint, ctx.limits))?;
        let dims = decoder.dimensions();
        validate_decoder_limits(&decoder, ImageFormat::Tiff, ctx.limits)?;
        decoder
            .set_limits(build_image_limits(ctx.limits))
            .map_err(|err| map_image_error(err, ImageFormat::Tiff, Some(dims), ctx.limits))?;

        let applied_orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
        let icc_profile = if ctx.options.strip_metadata {
            None
        } else {
            decoder.icc_profile().ok().flatten()
        };

        ctx.cancel.check()?;
        let mut image = DynamicImage::from_decoder(decoder)
            .map_err(|err| map_image_error(err, ImageFormat::Tiff, Some(dims), ctx.limits))?;
        ctx.cancel.check()?;

        apply_exif_orientation(&mut image, applied_orientation.to_exif());

        let mut decoded = DecodedImage::new(image, ImageFormat::Tiff);
        decoded.icc_profile = icc_profile;
        Ok(decoded)
    }
}

impl ImageWriter for TiffWriter {
    fn format(&self) -> ImageFormat {
        ImageFormat::Tiff
    }

    fn write(
        &self,
        decoded: &DecodedImage,
        output: &mut dyn Write,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        let dims = (decoded.image.width(), decoded.image.height());

        // TiffEncoder requires Write + Seek; stage into a guarded temp file inside TempJobDir.
        let seq = TIFF_STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let stage_path = ctx.staging_dir.file_path(&format!("tiff-encode-{seq}.tmp"));
        let _guard = StagingFileGuard {
            path: stage_path.clone(),
        };

        let mut stage_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&stage_path)?;

        {
            let writer = BufWriter::new(&mut stage_file);
            let mut encoder = TiffEncoder::new(writer);
            if !ctx.options.strip_metadata {
                if let Some(ref icc) = decoded.icc_profile {
                    let _ = encoder.set_icc_profile(icc.clone());
                }
            }

            // TiffEncoder does not support La8/La16 directly; expand those to Rgba8/Rgba16.
            let encode_result = match &decoded.image {
                DynamicImage::ImageLuma8(buf) => {
                    encoder.write_image(buf.as_raw(), dims.0, dims.1, ExtendedColorType::L8)
                }
                DynamicImage::ImageLuma16(buf) => encoder.write_image(
                    bytemuck_u16_to_ne_bytes(buf.as_raw()).as_slice(),
                    dims.0,
                    dims.1,
                    ExtendedColorType::L16,
                ),
                DynamicImage::ImageLumaA8(_) => {
                    let rgba = decoded.image.to_rgba8();
                    encoder.write_image(rgba.as_raw(), dims.0, dims.1, ExtendedColorType::Rgba8)
                }
                DynamicImage::ImageLumaA16(_) => {
                    let rgba16 = decoded.image.to_rgba16();
                    encoder.write_image(
                        bytemuck_u16_to_ne_bytes(rgba16.as_raw()).as_slice(),
                        dims.0,
                        dims.1,
                        ExtendedColorType::Rgba16,
                    )
                }
                DynamicImage::ImageRgb8(buf) => {
                    encoder.write_image(buf.as_raw(), dims.0, dims.1, ExtendedColorType::Rgb8)
                }
                DynamicImage::ImageRgba8(buf) => {
                    encoder.write_image(buf.as_raw(), dims.0, dims.1, ExtendedColorType::Rgba8)
                }
                DynamicImage::ImageRgb16(buf) => encoder.write_image(
                    bytemuck_u16_to_ne_bytes(buf.as_raw()).as_slice(),
                    dims.0,
                    dims.1,
                    ExtendedColorType::Rgb16,
                ),
                DynamicImage::ImageRgba16(buf) => encoder.write_image(
                    bytemuck_u16_to_ne_bytes(buf.as_raw()).as_slice(),
                    dims.0,
                    dims.1,
                    ExtendedColorType::Rgba16,
                ),
                DynamicImage::ImageRgb32F(buf) => encoder.write_image(
                    bytemuck_f32_to_ne_bytes(buf.as_raw()).as_slice(),
                    dims.0,
                    dims.1,
                    ExtendedColorType::Rgb32F,
                ),
                DynamicImage::ImageRgba32F(buf) => encoder.write_image(
                    bytemuck_f32_to_ne_bytes(buf.as_raw()).as_slice(),
                    dims.0,
                    dims.1,
                    ExtendedColorType::Rgba32F,
                ),
                _ => {
                    let rgba = decoded.image.to_rgba8();
                    encoder.write_image(rgba.as_raw(), dims.0, dims.1, ExtendedColorType::Rgba8)
                }
            };

            encode_result
                .map_err(|err| map_image_error(err, ImageFormat::Tiff, Some(dims), ctx.limits))?;
        }

        stage_file.seek(SeekFrom::Start(0))?;
        let mut chunk = vec![0u8; STREAM_COPY_CHUNK_BYTES];
        loop {
            ctx.cancel.check()?;
            let read = match stage_file.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err.into()),
            };
            output.write_all(&chunk[..read])?;
        }
        output.flush()?;
        drop(stage_file);
        Ok(())
    }
}

fn bytemuck_u16_to_ne_bytes(samples: &[u16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for &sample in samples {
        bytes.extend_from_slice(&sample.to_ne_bytes());
    }
    bytes
}

fn bytemuck_f32_to_ne_bytes(samples: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 4);
    for &sample in samples {
        bytes.extend_from_slice(&sample.to_ne_bytes());
    }
    bytes
}
