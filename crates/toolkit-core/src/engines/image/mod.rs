use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::engines::{CancellationToken, ReadSeek};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{EngineTier, FormatRole, ImageFormat};
use crate::io::TempJobDir;

pub mod avif;
pub mod heic;
pub mod ico_codec;
mod isobmff_heifer;
pub mod raster;
pub mod svg;
pub mod transform;

pub const MIN_QUALITY: u8 = 1;
pub const MAX_QUALITY: u8 = 100;
pub const DEFAULT_QUALITY: u8 = 85;
pub const MIN_SCALE_PERCENT: u16 = 1;
pub const MAX_SCALE_PERCENT: u16 = 400;

fn default_true() -> bool {
    true
}

fn default_quality() -> u8 {
    DEFAULT_QUALITY
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RgbColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl RgbColor {
    pub const WHITE: Self = Self {
        r: 255,
        g: 255,
        b: 255,
    };
    pub const BLACK: Self = Self { r: 0, g: 0, b: 0 };

    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub fn from_hex(raw: &str) -> Option<Self> {
        let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
        let bytes = hex.as_bytes();
        match bytes.len() {
            3 => {
                let r = parse_hex_nibble(bytes[0])?;
                let g = parse_hex_nibble(bytes[1])?;
                let b = parse_hex_nibble(bytes[2])?;
                Some(Self::new((r << 4) | r, (g << 4) | g, (b << 4) | b))
            }
            6 => {
                let r = (parse_hex_nibble(bytes[0])? << 4) | parse_hex_nibble(bytes[1])?;
                let g = (parse_hex_nibble(bytes[2])? << 4) | parse_hex_nibble(bytes[3])?;
                let b = (parse_hex_nibble(bytes[4])? << 4) | parse_hex_nibble(bytes[5])?;
                Some(Self::new(r, g, b))
            }
            _ => None,
        }
    }

    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }
}

impl Default for RgbColor {
    fn default() -> Self {
        Self::WHITE
    }
}

fn parse_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ImageResizeSpec {
    #[default]
    Original,
    #[serde(rename_all = "camelCase")]
    FitWithin {
        max_width: Option<u32>,
        max_height: Option<u32>,
        #[serde(default = "default_true")]
        do_not_upscale: bool,
    },
    #[serde(rename_all = "camelCase")]
    ScalePercent { percent: u16 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageConversionOptions {
    #[serde(default = "default_quality")]
    pub quality: u8,
    #[serde(default)]
    pub resize: ImageResizeSpec,
    #[serde(default)]
    pub background: RgbColor,
    #[serde(default = "default_true")]
    pub strip_metadata: bool,
    #[serde(default = "default_true")]
    pub ico_multi_size: bool,
}

impl Default for ImageConversionOptions {
    fn default() -> Self {
        Self {
            quality: DEFAULT_QUALITY,
            resize: ImageResizeSpec::Original,
            background: RgbColor::WHITE,
            strip_metadata: true,
            ico_multi_size: true,
        }
    }
}

impl ImageConversionOptions {
    pub fn clamped_quality(&self) -> u8 {
        self.quality.clamp(MIN_QUALITY, MAX_QUALITY)
    }

    pub fn with_quality(mut self, quality: u8) -> Self {
        self.quality = quality.clamp(MIN_QUALITY, MAX_QUALITY);
        self
    }

    pub fn normalized(&self) -> Self {
        let resize = match self.resize {
            ImageResizeSpec::Original => ImageResizeSpec::Original,
            ImageResizeSpec::FitWithin {
                max_width,
                max_height,
                do_not_upscale,
            } => ImageResizeSpec::FitWithin {
                max_width: max_width.filter(|&w| w > 0),
                max_height: max_height.filter(|&h| h > 0),
                do_not_upscale,
            },
            ImageResizeSpec::ScalePercent { percent } => ImageResizeSpec::ScalePercent {
                percent: percent.clamp(MIN_SCALE_PERCENT, MAX_SCALE_PERCENT),
            },
        };
        Self {
            quality: self.clamped_quality(),
            resize,
            background: self.background,
            strip_metadata: self.strip_metadata,
            ico_multi_size: self.ico_multi_size,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageSafetyLimits {
    pub max_dimension: u32,
    pub max_pixels: u64,
    pub max_decoded_bytes: u64,
    pub max_svg_xml_bytes: u64,
}

impl ImageSafetyLimits {
    pub const fn desktop() -> Self {
        Self {
            max_dimension: 16_384,
            max_pixels: 100_000_000,
            max_decoded_bytes: 512 * 1024 * 1024,
            max_svg_xml_bytes: 32 * 1024 * 1024,
        }
    }

    pub const fn mobile() -> Self {
        Self {
            max_dimension: 8_192,
            max_pixels: 36_000_000,
            max_decoded_bytes: 192 * 1024 * 1024,
            max_svg_xml_bytes: 16 * 1024 * 1024,
        }
    }

    pub const fn for_current_platform() -> Self {
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            Self::mobile()
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            Self::desktop()
        }
    }

    pub fn validate_dimensions(&self, width: u32, height: u32) -> ToolkitResult<()> {
        let pixels = (width as u64).saturating_mul(height as u64);
        if width > self.max_dimension || height > self.max_dimension || pixels > self.max_pixels {
            return Err(ToolkitError::ImageDimensionsTooLarge {
                width,
                height,
                max_dimension: self.max_dimension,
                max_pixels: self.max_pixels,
            });
        }
        Ok(())
    }

    pub fn validate_dimensions_for_format(
        &self,
        format: ImageFormat,
        width: u32,
        height: u32,
    ) -> ToolkitResult<()> {
        if width == 0 || height == 0 {
            return Err(ToolkitError::MalformedImage {
                format,
                reason: "Image dimensions must be non-zero.".to_string(),
            });
        }
        self.validate_dimensions(width, height)
    }
}

impl Default for ImageSafetyLimits {
    fn default() -> Self {
        Self::for_current_platform()
    }
}

pub struct DecodedImage {
    pub image: ::image::DynamicImage,
    pub source_format: ImageFormat,
    pub resize_applied: bool,
    pub exif_metadata: Option<Vec<u8>>,
    pub icc_profile: Option<Vec<u8>>,
}

impl DecodedImage {
    pub fn new(image: ::image::DynamicImage, source_format: ImageFormat) -> Self {
        Self {
            image,
            source_format,
            resize_applied: false,
            exif_metadata: None,
            icc_profile: None,
        }
    }
}

pub struct ImageConversionContext<'a> {
    pub options: &'a ImageConversionOptions,
    pub limits: &'a ImageSafetyLimits,
    pub cancel: &'a CancellationToken,
    pub staging_dir: &'a TempJobDir,
}

pub trait ImageReader: Send + Sync {
    fn format(&self) -> ImageFormat;

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<DecodedImage>;
}

pub trait ImageWriter: Send + Sync {
    fn format(&self) -> ImageFormat;

    fn write(
        &self,
        image: &DecodedImage,
        output: &mut dyn Write,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<()>;
}

pub trait ImageConversionEngine: Send + Sync {
    fn name(&self) -> &str;

    fn tier(&self) -> EngineTier;

    fn supports(&self, source: ImageFormat, target: ImageFormat) -> bool;

    fn convert(
        &self,
        source: ImageFormat,
        target: ImageFormat,
        input: &mut dyn ReadSeek,
        output: &mut dyn Write,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<()>;
}

#[derive(Default)]
pub struct ImageConverterRegistry {
    readers: HashMap<ImageFormat, Arc<dyn ImageReader>>,
    writers: HashMap<ImageFormat, Arc<dyn ImageWriter>>,
    direct_engines: Vec<Arc<dyn ImageConversionEngine>>,
}

impl ImageConverterRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_builtin_engines() -> Self {
        let mut registry = Self::new();
        registry.register_core_raster_engines();
        registry.register_vector_and_modern_engines();
        registry
    }

    pub fn register_vector_and_modern_engines(&mut self) {
        self.register_reader(Arc::new(svg::SvgReader));
        self.register_direct_engine(Arc::new(svg::SvgToIcoEngine));

        self.register_reader(Arc::new(avif::AvifReader));
        let _ = self.register_writer(Arc::new(avif::AvifWriter));

        self.register_reader(Arc::new(heic::HeicReader));
    }

    pub fn register_core_raster_engines(&mut self) {
        self.register_reader(Arc::new(raster::PngReader));
        let _ = self.register_writer(Arc::new(raster::PngWriter));

        self.register_reader(Arc::new(raster::JpgReader));
        let _ = self.register_writer(Arc::new(raster::JpgWriter));

        self.register_reader(Arc::new(raster::WebpReader));
        let _ = self.register_writer(Arc::new(raster::WebpWriter));

        self.register_reader(Arc::new(raster::GifReader));
        let _ = self.register_writer(Arc::new(raster::GifWriter));

        self.register_reader(Arc::new(raster::BmpReader));
        let _ = self.register_writer(Arc::new(raster::BmpWriter));

        self.register_reader(Arc::new(raster::TiffReader));
        let _ = self.register_writer(Arc::new(raster::TiffWriter));

        self.register_reader(Arc::new(ico_codec::IcoReader));
        let _ = self.register_writer(Arc::new(ico_codec::IcoWriter));
    }

    pub fn register_reader(&mut self, reader: Arc<dyn ImageReader>) {
        self.readers.insert(reader.format(), reader);
    }

    pub fn register_writer(&mut self, writer: Arc<dyn ImageWriter>) -> ToolkitResult<()> {
        let format = writer.format();
        if format.role() == FormatRole::InputOnly {
            return Err(ToolkitError::CannotRegisterInputOnlyImageWriter(format));
        }
        self.writers.insert(format, writer);
        Ok(())
    }

    pub fn register_direct_engine(&mut self, engine: Arc<dyn ImageConversionEngine>) {
        self.direct_engines.push(engine);
    }

    pub fn has_reader(&self, format: ImageFormat) -> bool {
        self.readers.contains_key(&format)
    }

    pub fn has_writer(&self, format: ImageFormat) -> bool {
        self.writers.contains_key(&format)
    }

    pub fn can_convert(&self, source: ImageFormat, target: ImageFormat) -> bool {
        if source == target || !target.is_output_supported() {
            return false;
        }
        if self
            .direct_engines
            .iter()
            .any(|engine| engine.supports(source, target))
        {
            return true;
        }
        self.has_reader(source) && self.has_writer(target)
    }

    pub fn convert(
        &self,
        source: ImageFormat,
        target: ImageFormat,
        input: &mut dyn ReadSeek,
        output: &mut dyn Write,
        ctx: &ImageConversionContext<'_>,
    ) -> ToolkitResult<()> {
        self.convert_with_progress(source, target, input, output, ctx, |_, _| {})
    }

    pub fn convert_with_progress<F>(
        &self,
        source: ImageFormat,
        target: ImageFormat,
        input: &mut dyn ReadSeek,
        output: &mut dyn Write,
        ctx: &ImageConversionContext<'_>,
        mut on_progress: F,
    ) -> ToolkitResult<()>
    where
        F: FnMut(u8, &str),
    {
        if source == target || !target.is_output_supported() {
            return Err(ToolkitError::UnsupportedImageConversion {
                source_format: source,
                target_format: target,
            });
        }

        ctx.cancel.check()?;

        if let Some(engine) = self
            .direct_engines
            .iter()
            .find(|engine| engine.supports(source, target))
        {
            let stage = format!("Converting {} to {}…", source.code(), target.code());
            on_progress(25, &stage);
            engine.convert(source, target, input, output, ctx)?;
            ctx.cancel.check()?;
            on_progress(85, "Finalizing image…");
            return Ok(());
        }

        let reader = self
            .readers
            .get(&source)
            .ok_or(ToolkitError::MissingImageReader(source))?;
        let writer = self
            .writers
            .get(&target)
            .ok_or(ToolkitError::MissingImageWriter(target))?;

        let read_stage = format!("Reading {} image…", source.code());
        on_progress(20, &read_stage);
        let mut decoded = reader.read(input, ctx)?;
        ctx.cancel.check()?;

        let transform_stage = if ctx.options.resize != ImageResizeSpec::Original {
            "Resizing image…"
        } else {
            "Transforming image…"
        };
        on_progress(55, transform_stage);
        transform::apply_resize_if_needed(&mut decoded, ctx)?;
        ctx.cancel.check()?;

        let write_stage = format!("Encoding {} image…", target.code());
        on_progress(75, &write_stage);
        writer.write(&decoded, output, ctx)?;
        ctx.cancel.check()?;
        on_progress(90, "Finalizing image…");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    struct MockImageReader {
        format: ImageFormat,
        cancel_after_read: bool,
    }

    impl ImageReader for MockImageReader {
        fn format(&self) -> ImageFormat {
            self.format
        }

        fn read(
            &self,
            _input: &mut dyn ReadSeek,
            ctx: &ImageConversionContext<'_>,
        ) -> ToolkitResult<DecodedImage> {
            if self.cancel_after_read {
                ctx.cancel.cancel();
            }
            let img = ::image::DynamicImage::new_rgba8(2, 2);
            Ok(DecodedImage::new(img, self.format))
        }
    }

    struct MockImageWriter {
        format: ImageFormat,
    }

    impl ImageWriter for MockImageWriter {
        fn format(&self) -> ImageFormat {
            self.format
        }

        fn write(
            &self,
            decoded: &DecodedImage,
            output: &mut dyn Write,
            _ctx: &ImageConversionContext<'_>,
        ) -> ToolkitResult<()> {
            output.write_all(decoded.source_format.code().as_bytes())?;
            output.write_all(b"->")?;
            output.write_all(self.format.code().as_bytes())?;
            Ok(())
        }
    }

    struct MockDirectImageEngine;

    impl ImageConversionEngine for MockDirectImageEngine {
        fn name(&self) -> &str {
            "mock-direct-image"
        }

        fn tier(&self) -> EngineTier {
            EngineTier::Embedded
        }

        fn supports(&self, source: ImageFormat, target: ImageFormat) -> bool {
            source == ImageFormat::Svg && target == ImageFormat::Png
        }

        fn convert(
            &self,
            _source: ImageFormat,
            _target: ImageFormat,
            _input: &mut dyn ReadSeek,
            output: &mut dyn Write,
            _ctx: &ImageConversionContext<'_>,
        ) -> ToolkitResult<()> {
            output.write_all(b"direct-svg-png")?;
            Ok(())
        }
    }

    #[test]
    fn rgb_color_hex_roundtrip_and_validation() {
        assert_eq!(RgbColor::default(), RgbColor::WHITE);
        assert_eq!(RgbColor::WHITE.to_hex(), "#ffffff");
        assert_eq!(RgbColor::BLACK.to_hex(), "#000000");
        assert_eq!(RgbColor::from_hex("#10b981"), Some(RgbColor::new(0x10, 0xB9, 0x81)));
        assert_eq!(RgbColor::from_hex("10B981"), Some(RgbColor::new(0x10, 0xB9, 0x81)));
        assert_eq!(RgbColor::from_hex("#f0a"), Some(RgbColor::new(0xFF, 0x00, 0xAA)));
        assert_eq!(RgbColor::from_hex("000"), Some(RgbColor::BLACK));
        assert_eq!(RgbColor::from_hex("#12345"), None);
        assert_eq!(RgbColor::from_hex("#gggggg"), None);
        assert_eq!(RgbColor::from_hex("€"), None);
        assert_eq!(RgbColor::from_hex("€€"), None);
        assert_eq!(RgbColor::from_hex("#€€"), None);
        assert_eq!(RgbColor::from_hex("ééé"), None);
    }

    #[test]
    fn image_options_clamping_and_normalization() {
        let defaults = ImageConversionOptions::default();
        assert_eq!(defaults.quality, 85);
        assert_eq!(defaults.resize, ImageResizeSpec::Original);
        assert_eq!(defaults.background, RgbColor::WHITE);
        assert!(defaults.strip_metadata);
        assert!(defaults.ico_multi_size);

        let clamped_low = ImageConversionOptions::default().with_quality(0);
        assert_eq!(clamped_low.quality, 1);
        let clamped_high = ImageConversionOptions::default().with_quality(250);
        assert_eq!(clamped_high.quality, 100);

        let raw = ImageConversionOptions {
            quality: 0,
            resize: ImageResizeSpec::FitWithin {
                max_width: Some(0),
                max_height: Some(1080),
                do_not_upscale: true,
            },
            background: RgbColor::BLACK,
            strip_metadata: false,
            ico_multi_size: false,
        };
        let norm = raw.normalized();
        assert_eq!(norm.quality, 1);
        assert_eq!(
            norm.resize,
            ImageResizeSpec::FitWithin {
                max_width: None,
                max_height: Some(1080),
                do_not_upscale: true,
            }
        );

        let scale_norm = ImageConversionOptions {
            resize: ImageResizeSpec::ScalePercent { percent: 999 },
            ..ImageConversionOptions::default()
        }
        .normalized();
        assert_eq!(
            scale_norm.resize,
            ImageResizeSpec::ScalePercent { percent: 400 }
        );
    }

    #[test]
    fn safety_limits_enforce_desktop_and_mobile_budgets() {
        let desktop = ImageSafetyLimits::desktop();
        let mobile = ImageSafetyLimits::mobile();

        assert!(desktop.validate_dimensions(10_000, 10_000).is_ok());
        assert!(matches!(
            desktop.validate_dimensions(16_385, 100),
            Err(ToolkitError::ImageDimensionsTooLarge { .. })
        ));
        assert!(matches!(
            desktop.validate_dimensions(12_000, 10_000),
            Err(ToolkitError::ImageDimensionsTooLarge { .. })
        ));

        assert!(mobile.validate_dimensions(6_000, 6_000).is_ok());
        assert!(matches!(
            mobile.validate_dimensions(8_193, 100),
            Err(ToolkitError::ImageDimensionsTooLarge { .. })
        ));
        assert!(matches!(
            mobile.validate_dimensions(7_000, 6_000),
            Err(ToolkitError::ImageDimensionsTooLarge { .. })
        ));

        assert!(matches!(
            desktop.validate_dimensions_for_format(ImageFormat::Png, 0, 100),
            Err(ToolkitError::MalformedImage {
                format: ImageFormat::Png,
                ..
            })
        ));
    }

    #[test]
    fn registry_rejects_input_only_writers_and_runs_pipelines_with_cancellation() {
        let mut registry = ImageConverterRegistry::new();
        for fmt in ImageFormat::INPUT_ONLY {
            let err = registry
                .register_writer(Arc::new(MockImageWriter { format: fmt }))
                .expect_err("input-only writer must fail");
            assert!(
                matches!(err, ToolkitError::CannotRegisterInputOnlyImageWriter(f) if f == fmt)
            );
        }

        registry.register_reader(Arc::new(MockImageReader {
            format: ImageFormat::Png,
            cancel_after_read: false,
        }));
        registry
            .register_writer(Arc::new(MockImageWriter {
                format: ImageFormat::Webp,
            }))
            .expect("register webp writer");
        registry.register_direct_engine(Arc::new(MockDirectImageEngine));

        assert!(registry.can_convert(ImageFormat::Png, ImageFormat::Webp));
        assert!(registry.can_convert(ImageFormat::Svg, ImageFormat::Png));
        assert!(!registry.can_convert(ImageFormat::Png, ImageFormat::Png));
        assert!(!registry.can_convert(ImageFormat::Png, ImageFormat::Heic));
        assert!(!registry.can_convert(ImageFormat::Png, ImageFormat::Svg));

        let options = ImageConversionOptions::default();
        let limits = ImageSafetyLimits::desktop();
        let cancel = CancellationToken::new();
        let staging = TempJobDir::new("image-registry-test").expect("create staging dir");
        let ctx = ImageConversionContext {
            options: &options,
            limits: &limits,
            cancel: &cancel,
            staging_dir: &staging,
        };

        let mut stages = Vec::new();
        let mut input = Cursor::new(b"png");
        let mut output = Vec::new();
        registry
            .convert_with_progress(
                ImageFormat::Png,
                ImageFormat::Webp,
                &mut input,
                &mut output,
                &ctx,
                |pct, _| stages.push(pct),
            )
            .expect("pipeline convert");
        assert_eq!(output, b"PNG->WEBP");
        assert_eq!(stages, vec![20, 55, 75, 90]);

        let mut direct_in = Cursor::new(b"<svg/>");
        let mut direct_out = Vec::new();
        registry
            .convert(
                ImageFormat::Svg,
                ImageFormat::Png,
                &mut direct_in,
                &mut direct_out,
                &ctx,
            )
            .expect("direct convert");
        assert_eq!(direct_out, b"direct-svg-png");

        // Identity and input-only targets fail.
        let mut bad_out = Vec::new();
        assert!(matches!(
            registry.convert(
                ImageFormat::Png,
                ImageFormat::Png,
                &mut Cursor::new(b"x"),
                &mut bad_out,
                &ctx
            ),
            Err(ToolkitError::UnsupportedImageConversion { .. })
        ));
        assert!(matches!(
            registry.convert(
                ImageFormat::Png,
                ImageFormat::Heic,
                &mut Cursor::new(b"x"),
                &mut bad_out,
                &ctx
            ),
            Err(ToolkitError::UnsupportedImageConversion { .. })
        ));

        // Pre-canceled.
        cancel.cancel();
        let mut canceled_out = Vec::new();
        assert!(matches!(
            registry.convert(
                ImageFormat::Png,
                ImageFormat::Webp,
                &mut Cursor::new(b"x"),
                &mut canceled_out,
                &ctx
            ),
            Err(ToolkitError::Canceled)
        ));

        // Mid-pipeline cancellation.
        let mut mid_registry = ImageConverterRegistry::new();
        mid_registry.register_reader(Arc::new(MockImageReader {
            format: ImageFormat::Png,
            cancel_after_read: true,
        }));
        mid_registry
            .register_writer(Arc::new(MockImageWriter {
                format: ImageFormat::Webp,
            }))
            .expect("register webp writer");
        let fresh_cancel = CancellationToken::new();
        let mid_ctx = ImageConversionContext {
            options: &options,
            limits: &limits,
            cancel: &fresh_cancel,
            staging_dir: &staging,
        };
        let mut mid_out = Vec::new();
        assert!(matches!(
            mid_registry.convert(
                ImageFormat::Png,
                ImageFormat::Webp,
                &mut Cursor::new(b"x"),
                &mut mid_out,
                &mid_ctx
            ),
            Err(ToolkitError::Canceled)
        ));
        assert!(mid_out.is_empty());
    }
}
