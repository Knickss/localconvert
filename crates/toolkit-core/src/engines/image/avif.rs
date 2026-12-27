use std::io::Write;

use ::image::codecs::avif::AvifEncoder;
use ::image::{ExtendedColorType, ImageEncoder};

use crate::engines::ReadSeek;
use crate::error::ToolkitResult;
use crate::formats::ImageFormat;

use super::isobmff_heifer::read_isobmff_image;
use super::transform::{image_has_transparency, map_image_error};
use super::{DecodedImage, ImageConversionContext, ImageReader, ImageWriter};

const AVIF_ENCODE_SPEED: u8 = 7;

pub struct AvifReader;
pub struct AvifWriter;

impl ImageReader for AvifReader {
    fn format(&self) -> ImageFormat {
        ImageFormat::Avif
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<DecodedImage> {
        read_isobmff_image(input, ImageFormat::Avif, ctx)
    }
}

impl ImageWriter for AvifWriter {
    fn format(&self) -> ImageFormat {
        ImageFormat::Avif
    }

    fn write(
        &self,
        decoded: &DecodedImage,
        output: &mut dyn Write,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        let dims = (decoded.image.width(), decoded.image.height());
        let mut encoder = AvifEncoder::new_with_speed_quality(
            output,
            AVIF_ENCODE_SPEED,
            ctx.options.clamped_quality(),
        )
        .with_num_threads(Some(1));

        if !ctx.options.strip_metadata {
            if let Some(ref icc) = decoded.icc_profile {
                let _ = encoder.set_icc_profile(icc.clone());
            }
            if let Some(ref exif) = decoded.exif_metadata {
                let _ = encoder.set_exif_metadata(exif.clone());
            }
        }

        let encode_result = if image_has_transparency(&decoded.image) {
            let rgba = decoded.image.to_rgba8();
            encoder.write_image(rgba.as_raw(), dims.0, dims.1, ExtendedColorType::Rgba8)
        } else {
            let rgb = decoded.image.to_rgb8();
            encoder.write_image(rgb.as_raw(), dims.0, dims.1, ExtendedColorType::Rgb8)
        };

        encode_result.map_err(|err| map_image_error(err, ImageFormat::Avif, Some(dims), ctx.limits))
    }
}
