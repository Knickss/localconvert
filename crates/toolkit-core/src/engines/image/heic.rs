use crate::engines::ReadSeek;
use crate::error::ToolkitResult;
use crate::formats::ImageFormat;

use super::isobmff_heifer::read_isobmff_image;
use super::{DecodedImage, ImageConversionContext, ImageReader};

pub struct HeicReader;

impl ImageReader for HeicReader {
    fn format(&self) -> ImageFormat {
        ImageFormat::Heic
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<DecodedImage> {
        read_isobmff_image(input, ImageFormat::Heic, ctx)
    }
}
