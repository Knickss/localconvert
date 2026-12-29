use std::collections::HashMap;
use std::io::{Read, Seek, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::{DocFormat, EngineTier, FormatRole};
use crate::io::TempJobDir;
use crate::ir::DocumentIR;

pub mod audio;
pub mod doc;
pub mod docx;
pub mod html;
pub mod image;
pub mod md;
pub mod odt;
pub mod pages;
pub mod pdf;
pub mod rtf;
pub mod tex;
mod text_util;
pub mod txt;
pub mod video;
mod xml_util;

pub use audio::{
    AudioBitDepth, AudioChannelMode, AudioConversionContext, AudioConversionOptions,
    AudioConverterRegistry, AudioDecodeStream, AudioDecoder, AudioEncodeSpec, AudioEncodeStream,
    AudioEncoder, AudioMediaSource, AudioSafetyLimits, AudioStreamInfo, AudioTags, AudioTrimRange,
    DirectAudioEngine, PcmChunk, DEFAULT_BITRATE_KBPS, DEFAULT_CHUNK_FRAMES, MAX_BITRATE_KBPS,
    MAX_CHUNK_FRAMES, MAX_SAMPLE_RATE_HZ, MIN_BITRATE_KBPS, MIN_SAMPLE_RATE_HZ,
};
pub use image::{
    DecodedImage, ImageConversionContext, ImageConversionEngine, ImageConversionOptions,
    ImageConverterRegistry, ImageReader, ImageResizeSpec, ImageSafetyLimits, ImageWriter,
    RgbColor,
};
pub use video::{
    AudioTrackConfig, DemuxedPacket, DirectVideoEngine, RgbaFrame, TrackKind, VideoContainerInfo,
    VideoConversionContext, VideoConversionOptions, VideoConverterRegistry, VideoDemuxStream,
    VideoDemuxer, VideoFrameDecodeSession, VideoFrameDecoder, VideoFrameEncodeSession,
    VideoFrameEncoder, VideoMediaSource, VideoMuxStream, VideoMuxer, VideoQualityPreset,
    VideoResolutionPreset, VideoSafetyLimits, VideoTrackConfig, VideoTrimRange, Yuv420Frame,
    DEFAULT_GIF_FPS, MAX_VIDEO_FPS, MIN_VIDEO_FPS,
};

pub trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    canceled: Arc<AtomicBool>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.canceled.store(true, Ordering::Release);
    }

    pub fn is_canceled(&self) -> bool {
        self.canceled.load(Ordering::Acquire)
    }

    pub fn check(&self) -> ToolkitResult<()> {
        if self.is_canceled() {
            Err(ToolkitError::Canceled)
        } else {
            Ok(())
        }
    }

    pub(crate) fn as_atomic(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.canceled)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PageSize {
    #[default]
    A4,
    Letter,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversionOptions {
    pub page_size: PageSize,
    pub margin_pt: f32,
}

impl Default for ConversionOptions {
    fn default() -> Self {
        Self {
            page_size: PageSize::A4,
            margin_pt: 54.0,
        }
    }
}

pub struct ConversionContext<'a> {
    pub options: &'a ConversionOptions,
    pub cancel: &'a CancellationToken,
    pub staging_dir: &'a TempJobDir,
}

pub trait DocumentReader: Send + Sync {
    fn format(&self) -> DocFormat;

    fn read(&self, input: &mut dyn ReadSeek, ctx: &ConversionContext<'_>)
        -> ToolkitResult<DocumentIR>;
}

pub trait DocumentWriter: Send + Sync {
    fn format(&self) -> DocFormat;

    fn write(
        &self,
        doc: &DocumentIR,
        output: &mut dyn Write,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<()>;
}

pub trait ConversionEngine: Send + Sync {
    fn name(&self) -> &str;

    fn tier(&self) -> EngineTier;

    fn supports(&self, source: DocFormat, target: DocFormat) -> bool;

    fn convert(
        &self,
        source: DocFormat,
        target: DocFormat,
        input: &mut dyn ReadSeek,
        output: &mut dyn Write,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<()>;
}

#[derive(Default)]
pub struct ConverterRegistry {
    readers: HashMap<DocFormat, Arc<dyn DocumentReader>>,
    writers: HashMap<DocFormat, Arc<dyn DocumentWriter>>,
    direct_engines: Vec<Arc<dyn ConversionEngine>>,
}

impl ConverterRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_builtin_engines() -> Self {
        let mut registry = Self::new();
        registry.register_text_markup_engines();
        registry.register_office_and_rescue_engines();
        registry.register_pdf_engines();
        registry
    }

    pub fn register_pdf_engines(&mut self) {
        self.register_reader(Arc::new(pdf::PdfReader));
        let _ = self.register_writer(Arc::new(pdf::PdfWriter::default()));
        self.register_direct_engine(Arc::new(pdf::PagesToPdfEngine::default()));
    }

    pub fn register_office_and_rescue_engines(&mut self) {
        self.register_reader(Arc::new(docx::DocxReader));
        let _ = self.register_writer(Arc::new(docx::DocxWriter));

        self.register_reader(Arc::new(odt::OdtReader));
        let _ = self.register_writer(Arc::new(odt::OdtWriter));

        self.register_reader(Arc::new(docx::DocmReader));
        self.register_reader(Arc::new(docx::DotxReader));
        self.register_reader(Arc::new(doc::DocReader));
        self.register_reader(Arc::new(pages::PagesReader));
    }

    pub fn register_text_markup_engines(&mut self) {
        self.register_reader(Arc::new(txt::TxtReader));
        let _ = self.register_writer(Arc::new(txt::TxtWriter));

        self.register_reader(Arc::new(md::MarkdownReader));
        let _ = self.register_writer(Arc::new(md::MarkdownWriter));

        self.register_reader(Arc::new(html::HtmlReader));
        let _ = self.register_writer(Arc::new(html::HtmlWriter));

        self.register_reader(Arc::new(rtf::RtfReader));
        let _ = self.register_writer(Arc::new(rtf::RtfWriter));

        self.register_reader(Arc::new(tex::LatexReader));
        let _ = self.register_writer(Arc::new(tex::LatexWriter));
    }

    pub fn register_reader(&mut self, reader: Arc<dyn DocumentReader>) {
        self.readers.insert(reader.format(), reader);
    }

    pub fn register_writer(&mut self, writer: Arc<dyn DocumentWriter>) -> ToolkitResult<()> {
        let format = writer.format();
        if format.role() == FormatRole::InputOnly {
            return Err(ToolkitError::CannotRegisterInputOnlyWriter(format));
        }
        self.writers.insert(format, writer);
        Ok(())
    }

    pub fn register_direct_engine(&mut self, engine: Arc<dyn ConversionEngine>) {
        self.direct_engines.push(engine);
    }

    pub fn has_reader(&self, format: DocFormat) -> bool {
        self.readers.contains_key(&format)
    }

    pub fn has_writer(&self, format: DocFormat) -> bool {
        self.writers.contains_key(&format)
    }

    pub fn can_convert(&self, source: DocFormat, target: DocFormat) -> bool {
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
        source: DocFormat,
        target: DocFormat,
        input: &mut dyn ReadSeek,
        output: &mut dyn Write,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<()> {
        self.convert_with_progress(source, target, input, output, ctx, |_, _| {})
    }

    pub fn convert_with_progress<F>(
        &self,
        source: DocFormat,
        target: DocFormat,
        input: &mut dyn ReadSeek,
        output: &mut dyn Write,
        ctx: &ConversionContext<'_>,
        mut on_progress: F,
    ) -> ToolkitResult<()>
    where
        F: FnMut(u8, &str),
    {
        if source == target || !target.is_output_supported() {
            return Err(ToolkitError::UnsupportedConversion {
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
            on_progress(85, "Finalizing output…");
            return Ok(());
        }

        let reader = self
            .readers
            .get(&source)
            .ok_or(ToolkitError::MissingReader(source))?;
        let writer = self
            .writers
            .get(&target)
            .ok_or(ToolkitError::MissingWriter(target))?;

        let read_stage = format!("Reading {} document…", source.code());
        on_progress(20, &read_stage);
        let doc = reader.read(input, ctx)?;
        ctx.cancel.check()?;

        let write_stage = if target == DocFormat::Pdf {
            "Typesetting PDF…".to_string()
        } else {
            format!("Writing {} document…", target.code())
        };
        on_progress(60, &write_stage);
        writer.write(&doc, output, ctx)?;
        ctx.cancel.check()?;
        on_progress(85, "Finalizing output…");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use crate::ir::{Block, DocumentMeta, Inline};

    use super::*;

    struct MockReader {
        format: DocFormat,
        cancel_after_read: bool,
    }

    impl DocumentReader for MockReader {
        fn format(&self) -> DocFormat {
            self.format
        }

        fn read(
            &self,
            input: &mut dyn ReadSeek,
            ctx: &ConversionContext<'_>,
        ) -> ToolkitResult<DocumentIR> {
            let mut text = String::new();
            input.read_to_string(&mut text)?;
            if self.cancel_after_read {
                ctx.cancel.cancel();
            }
            Ok(DocumentIR {
                meta: DocumentMeta {
                    source_format: Some(self.format),
                    ..DocumentMeta::default()
                },
                blocks: vec![Block::Paragraph(vec![Inline::plain(text)])],
            })
        }
    }

    struct MockWriter {
        format: DocFormat,
    }

    impl DocumentWriter for MockWriter {
        fn format(&self) -> DocFormat {
            self.format
        }

        fn write(
            &self,
            doc: &DocumentIR,
            output: &mut dyn Write,
            _ctx: &ConversionContext<'_>,
        ) -> ToolkitResult<()> {
            output.write_all(doc.plain_text().as_bytes())?;
            Ok(())
        }
    }

    struct DirectOverrideEngine;

    impl ConversionEngine for DirectOverrideEngine {
        fn name(&self) -> &str {
            "mock-direct"
        }

        fn tier(&self) -> EngineTier {
            EngineTier::Embedded
        }

        fn supports(&self, source: DocFormat, target: DocFormat) -> bool {
            source == DocFormat::Pages && target == DocFormat::Pdf
        }

        fn convert(
            &self,
            _source: DocFormat,
            _target: DocFormat,
            _input: &mut dyn ReadSeek,
            output: &mut dyn Write,
            _ctx: &ConversionContext<'_>,
        ) -> ToolkitResult<()> {
            output.write_all(b"%PDF-fast-path")?;
            Ok(())
        }
    }

    #[test]
    fn registry_rejects_input_only_writer() {
        let mut registry = ConverterRegistry::new();
        for fmt in DocFormat::RESCUE_INPUT_ONLY {
            let err = registry
                .register_writer(Arc::new(MockWriter { format: fmt }))
                .expect_err("input-only writer must fail");
            assert!(matches!(err, ToolkitError::CannotRegisterInputOnlyWriter(f) if f == fmt));
        }
    }

    #[test]
    fn registry_runs_ir_pipeline_direct_engine_and_cancellation() {
        let mut registry = ConverterRegistry::new();
        registry.register_reader(Arc::new(MockReader {
            format: DocFormat::Md,
            cancel_after_read: false,
        }));
        registry
            .register_writer(Arc::new(MockWriter {
                format: DocFormat::Txt,
            }))
            .expect("register txt writer");
        registry.register_direct_engine(Arc::new(DirectOverrideEngine));

        assert!(registry.can_convert(DocFormat::Md, DocFormat::Txt));
        assert!(registry.can_convert(DocFormat::Pages, DocFormat::Pdf));
        assert!(!registry.can_convert(DocFormat::Md, DocFormat::Md));
        assert!(!registry.can_convert(DocFormat::Md, DocFormat::Docm));

        let options = ConversionOptions::default();
        let cancel = CancellationToken::new();
        let staging = TempJobDir::new("registry-test").expect("create staging dir");
        let ctx = ConversionContext {
            options: &options,
            cancel: &cancel,
            staging_dir: &staging,
        };

        let mut input = Cursor::new(b"hello pipeline");
        let mut output = Vec::new();
        registry
            .convert(DocFormat::Md, DocFormat::Txt, &mut input, &mut output, &ctx)
            .expect("ir pipeline convert");
        assert_eq!(output, b"hello pipeline");

        let mut direct_input = Cursor::new(b"pages archive");
        let mut direct_output = Vec::new();
        registry
            .convert(
                DocFormat::Pages,
                DocFormat::Pdf,
                &mut direct_input,
                &mut direct_output,
                &ctx,
            )
            .expect("direct convert");
        assert_eq!(direct_output, b"%PDF-fast-path");

        // Cancel before conversion
        cancel.cancel();
        let mut canceled_input = Cursor::new(b"ignored");
        let mut canceled_output = Vec::new();
        let err = registry
            .convert(
                DocFormat::Md,
                DocFormat::Txt,
                &mut canceled_input,
                &mut canceled_output,
                &ctx,
            )
            .expect_err("canceled conversion must fail");
        assert!(matches!(err, ToolkitError::Canceled));

        // Cancel between read and write
        let mut mid_registry = ConverterRegistry::new();
        mid_registry.register_reader(Arc::new(MockReader {
            format: DocFormat::Md,
            cancel_after_read: true,
        }));
        mid_registry
            .register_writer(Arc::new(MockWriter {
                format: DocFormat::Txt,
            }))
            .expect("register txt writer");
        let fresh_cancel = CancellationToken::new();
        let mid_ctx = ConversionContext {
            options: &options,
            cancel: &fresh_cancel,
            staging_dir: &staging,
        };
        let mut mid_input = Cursor::new(b"mid cancel");
        let mut mid_output = Vec::new();
        let mid_err = mid_registry
            .convert(
                DocFormat::Md,
                DocFormat::Txt,
                &mut mid_input,
                &mut mid_output,
                &mid_ctx,
            )
            .expect_err("mid-pipeline cancellation must fail");
        assert!(matches!(mid_err, ToolkitError::Canceled));
        assert!(mid_output.is_empty());
    }
}
