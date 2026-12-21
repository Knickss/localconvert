use std::io::{SeekFrom, Write};
use std::sync::{Arc, OnceLock};

use crate::engines::pages::{self, PagesReader};
use crate::engines::{
    ConversionContext, ConversionEngine, DocumentReader, DocumentWriter, ReadSeek,
};
use crate::error::ToolkitResult;
use crate::fonts::{DefaultFontProvider, FontProvider};
use crate::formats::{DocFormat, EngineTier};
use crate::ir::DocumentIR;

mod cmap;
mod layout;
mod reader;
mod writer;

pub use reader::PdfReader;
pub use writer::render_document_to_pdf_bytes;

enum FontSource {
    Explicit(Arc<dyn FontProvider>),
    LazyGlobal(OnceLock<DefaultFontProvider>),
}

impl FontSource {
    fn as_provider(&self) -> &dyn FontProvider {
        match self {
            FontSource::Explicit(provider) => provider.as_ref(),
            FontSource::LazyGlobal(cell) => cell.get_or_init(DefaultFontProvider::global),
        }
    }
}

/// Writes any [`DocumentIR`] to PDF via in-process pure-Rust Typst typesetting
/// and bundled offline fallback fonts.
pub struct PdfWriter {
    font_source: FontSource,
}

impl PdfWriter {
    pub fn with_font_provider(font_provider: Arc<dyn FontProvider>) -> Self {
        Self {
            font_source: FontSource::Explicit(font_provider),
        }
    }
}

impl Default for PdfWriter {
    fn default() -> Self {
        Self {
            font_source: FontSource::LazyGlobal(OnceLock::new()),
        }
    }
}

impl DocumentWriter for PdfWriter {
    fn format(&self) -> DocFormat {
        DocFormat::Pdf
    }

    fn write(
        &self,
        doc: &DocumentIR,
        output: &mut dyn Write,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<()> {
        let bytes = render_document_to_pdf_bytes(doc, self.font_source.as_provider(), ctx)?;
        ctx.cancel.check()?;
        output.write_all(&bytes)?;
        Ok(())
    }
}

/// Lossless `PAGES -> PDF` fast path that extracts `QuickLook/Preview.pdf`
/// directly when present, falling back to `PagesReader -> PdfWriter` otherwise.
pub struct PagesToPdfEngine {
    writer: PdfWriter,
}

impl PagesToPdfEngine {
    pub fn with_font_provider(font_provider: Arc<dyn FontProvider>) -> Self {
        Self {
            writer: PdfWriter::with_font_provider(font_provider),
        }
    }
}

impl Default for PagesToPdfEngine {
    fn default() -> Self {
        Self {
            writer: PdfWriter::default(),
        }
    }
}

impl ConversionEngine for PagesToPdfEngine {
    fn name(&self) -> &str {
        "pages-quicklook-pdf-fast-path"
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
        input: &mut dyn ReadSeek,
        output: &mut dyn Write,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<()> {
        ctx.cancel.check()?;
        if let Some(preview_pdf) = pages::extract_quicklook_preview_pdf(input, ctx.cancel)? {
            ctx.cancel.check()?;
            output.write_all(&preview_pdf)?;
            return Ok(());
        }

        input.seek(SeekFrom::Start(0))?;
        let doc = PagesReader.read(input, ctx)?;
        ctx.cancel.check()?;
        self.writer.write(&doc, output, ctx)
    }
}
