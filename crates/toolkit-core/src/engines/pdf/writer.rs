use std::collections::{HashMap, HashSet};
use std::fmt::Write as FmtWrite;
use std::path::PathBuf;
use std::sync::OnceLock;

use image::ImageFormat;
use typst::diag::{FileError, FileResult};
use typst::foundations::{Bytes, Datetime, Duration};
use typst::syntax::{FileId, RootedPath, Source, VirtualPath, VirtualRoot};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, LibraryExt, World};
use typst_layout::PagedDocument;
use typst_pdf::PdfOptions;

use crate::engines::{ConversionContext, PageSize};
use crate::error::{ToolkitError, ToolkitResult};
use crate::fonts::FontProvider;
use crate::formats::DocFormat;
use crate::ir::{
    Block, DocumentIR, EmbeddedImage, Inline, ListItem, ListKind, TableAlignment, TableBlock,
    TableRow, TextStyle,
};

static TYPST_LIBRARY: OnceLock<LazyHash<Library>> = OnceLock::new();

fn shared_library() -> &'static LazyHash<Library> {
    TYPST_LIBRARY.get_or_init(|| LazyHash::new(Library::default()))
}

struct InMemoryTypstWorld<'a> {
    font_provider: &'a dyn FontProvider,
    main_id: FileId,
    main_source: Source,
    main_bytes: Bytes,
    assets: HashMap<FileId, Bytes>,
}

impl<'a> InMemoryTypstWorld<'a> {
    fn new(
        markup: String,
        assets: HashMap<FileId, Bytes>,
        font_provider: &'a dyn FontProvider,
    ) -> Self {
        let vpath = VirtualPath::new("main.typ").expect("valid static main.typ path");
        let main_id = FileId::new(RootedPath::new(VirtualRoot::Project, vpath));
        let main_bytes = Bytes::from_string(markup.clone());
        let main_source = Source::new(main_id, markup);
        Self {
            font_provider,
            main_id,
            main_source,
            main_bytes,
            assets,
        }
    }
}

impl World for InMemoryTypstWorld<'_> {
    fn library(&self) -> &LazyHash<Library> {
        shared_library()
    }

    fn book(&self) -> &LazyHash<FontBook> {
        self.font_provider.book()
    }

    fn main(&self) -> FileId {
        self.main_id
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        if id == self.main_id {
            Ok(self.main_source.clone())
        } else {
            Err(FileError::NotFound(PathBuf::from(id.vpath().get_with_slash())))
        }
    }

    fn file(&self, id: FileId) -> FileResult<Bytes> {
        if id == self.main_id {
            Ok(self.main_bytes.clone())
        } else if let Some(bytes) = self.assets.get(&id) {
            Ok(bytes.clone())
        } else {
            Err(FileError::NotFound(PathBuf::from(id.vpath().get_with_slash())))
        }
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.font_provider.font(index)
    }

    fn today(&self, _offset: Option<Duration>) -> Option<Datetime> {
        Datetime::from_ymd(2026, 1, 1)
    }
}

struct TypstRenderOptions {
    page_width_pt: f32,
    page_height_pt: f32,
    margin_pt: f32,
    math_fallback: bool,
}

impl TypstRenderOptions {
    fn printable_width_pt(&self) -> f32 {
        (self.page_width_pt - 2.0 * self.margin_pt).max(72.0)
    }

    fn printable_height_pt(&self) -> f32 {
        (self.page_height_pt - 2.0 * self.margin_pt).max(72.0)
    }
}

struct TypstBuilder<'a> {
    opts: TypstRenderOptions,
    cancel: &'a crate::engines::CancellationToken,
    assets: HashMap<FileId, Bytes>,
    next_asset_idx: usize,
    used_math: bool,
}

impl<'a> TypstBuilder<'a> {
    fn new(opts: TypstRenderOptions, cancel: &'a crate::engines::CancellationToken) -> Self {
        Self {
            opts,
            cancel,
            assets: HashMap::new(),
            next_asset_idx: 0,
            used_math: false,
        }
    }

    fn build(&mut self, doc: &DocumentIR) -> ToolkitResult<String> {
        let mut out = String::with_capacity(4096);
        self.write_preamble(doc, &mut out);

        for (idx, block) in doc.blocks.iter().enumerate() {
            if idx % 32 == 0 {
                self.cancel.check()?;
            }
            self.write_block(block, &mut out, false)?;
            out.push('\n');
        }

        Ok(out)
    }

    fn write_preamble(&self, doc: &DocumentIR, out: &mut String) {
        let paper = if (self.opts.page_width_pt - 612.0).abs() < 1.0
            && (self.opts.page_height_pt - 792.0).abs() < 1.0
        {
            "us-letter"
        } else {
            "a4"
        };

        let _ = writeln!(
            out,
            "#set page(paper: \"{paper}\", margin: {:.2}pt)",
            self.opts.margin_pt
        );

        let title = doc
            .meta
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let author = doc
            .meta
            .author
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if title.is_some() || author.is_some() {
            let mut args = Vec::new();
            if let Some(t) = title {
                args.push(format!("title: \"{}\"", escape_typst_str(t)));
            }
            if let Some(a) = author {
                args.push(format!("author: \"{}\"", escape_typst_str(a)));
            }
            let _ = writeln!(out, "#set document({})", args.join(", "));
        }

        let body_fonts = if doc.meta.source_format == Some(DocFormat::Tex) {
            "(\"New Computer Modern\", \"Libertinus Serif\", \"Noto Sans\")"
        } else {
            "(\"Noto Sans\", \"Libertinus Serif\", \"New Computer Modern\")"
        };
        let _ = writeln!(
            out,
            "#set text(font: {body_fonts}, size: 11pt, fallback: true)"
        );
        out.push_str("#set par(justify: false, leading: 0.65em, spacing: 1.25em)\n");
        out.push_str("#set block(spacing: 1.15em)\n");
        out.push_str(
            "#show raw: set text(font: (\"DejaVu Sans Mono\", \"Noto Sans\"), size: 9.5pt)\n",
        );
        out.push_str(
            "#show math.equation: set text(font: (\"New Computer Modern Math\", \"Libertinus Serif\", \"Noto Sans\"))\n",
        );
        out.push_str("#show heading.where(level: 1): set text(size: 20pt, weight: \"bold\")\n");
        out.push_str("#show heading.where(level: 2): set text(size: 16pt, weight: \"bold\")\n");
        out.push_str("#show heading.where(level: 3): set text(size: 13.5pt, weight: \"bold\")\n");
        out.push_str("#show heading.where(level: 4): set text(size: 12pt, weight: \"bold\")\n");
        out.push_str("#show heading.where(level: 5): set text(size: 11pt, weight: \"bold\")\n");
        out.push_str("#show heading.where(level: 6): set text(size: 10.5pt, weight: \"bold\")\n");
        out.push_str("#show heading: set block(above: 1.4em, below: 0.7em)\n\n");
    }

    fn write_block(
        &mut self,
        block: &Block,
        out: &mut String,
        inline_container: bool,
    ) -> ToolkitResult<()> {
        self.cancel.check()?;
        match block {
            Block::Heading { level, inlines } => {
                if !inlines_have_renderable(inlines) {
                    return Ok(());
                }
                let lvl = (*level).clamp(1, 6);
                let _ = write!(out, "#heading(level: {lvl})[");
                self.write_inlines(inlines, out)?;
                out.push(']');
                if !inline_container {
                    out.push('\n');
                }
            }
            Block::Paragraph(inlines) => {
                if !inlines_have_renderable(inlines) {
                    return Ok(());
                }
                if inline_container {
                    self.write_inlines(inlines, out)?;
                } else {
                    out.push_str("#par[");
                    self.write_inlines(inlines, out)?;
                    out.push_str("]\n");
                }
            }
            Block::BlockQuote(blocks) => {
                let mut inner = String::new();
                for (i, b) in blocks.iter().enumerate() {
                    if i > 0 {
                        inner.push('\n');
                    }
                    self.write_block(b, &mut inner, false)?;
                }
                if !inner.trim().is_empty() {
                    let _ = write!(
                        out,
                        "#pad(left: 14pt)[#block(stroke: (left: 2pt + luma(160)), inset: (left: 10pt, y: 2pt))[\n{inner}\n]]"
                    );
                    if !inline_container {
                        out.push('\n');
                    }
                }
            }
            Block::List { kind, items } => {
                if items.is_empty() {
                    return Ok(());
                }
                self.write_list(*kind, items, out)?;
                if !inline_container {
                    out.push('\n');
                }
            }
            Block::Table(table) => {
                self.write_table(table, out)?;
                if !inline_container {
                    out.push('\n');
                }
            }
            Block::CodeBlock { language, code } => {
                let cleaned = code.trim_end_matches(['\r', '\n']);
                let lang_arg = language
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= 32)
                    .map(|l| format!(", lang: \"{}\"", escape_typst_str(l)))
                    .unwrap_or_default();
                let _ = write!(
                    out,
                    "#block(fill: luma(245), inset: 8pt, radius: 3pt, width: 100%, breakable: true)[#raw(\"{}\", block: true{lang_arg})]",
                    escape_typst_str(cleaned)
                );
                if !inline_container {
                    out.push('\n');
                }
            }
            Block::MathBlock { latex } => {
                let trimmed = latex.trim();
                if trimmed.is_empty() {
                    return Ok(());
                }
                if self.opts.math_fallback {
                    let _ = write!(
                        out,
                        "#align(center)[#raw(\"{}\", block: true)]",
                        escape_typst_str(trimmed)
                    );
                } else {
                    match translate_latex_math(trimmed) {
                        Some(typst_math) => {
                            self.used_math = true;
                            let _ = write!(out, "$ {typst_math} $");
                        }
                        None => {
                            let _ = write!(
                                out,
                                "#align(center)[#raw(\"{}\", block: true)]",
                                escape_typst_str(trimmed)
                            );
                        }
                    }
                }
                if !inline_container {
                    out.push('\n');
                }
            }
            Block::Image(img) => {
                self.write_image(img, out, true);
                if !inline_container {
                    out.push('\n');
                }
            }
            Block::HorizontalRule => {
                out.push_str("#line(length: 100%, stroke: 0.6pt + luma(180))");
                if !inline_container {
                    out.push('\n');
                }
            }
            Block::PageBreak => {
                out.push_str("#pagebreak(weak: true)");
                if !inline_container {
                    out.push('\n');
                }
            }
        }
        Ok(())
    }

    fn write_list(&mut self, kind: ListKind, items: &[ListItem], out: &mut String) -> ToolkitResult<()> {
        match kind {
            ListKind::Unordered => out.push_str("#list(marker: [•]"),
            ListKind::Ordered { start } => {
                let _ = write!(out, "#enum(start: {}", start.max(1));
            }
        }
        for item in items {
            self.cancel.check()?;
            out.push_str(", [");
            let mut wrote_any = false;
            for block in &item.blocks {
                let mut part = String::new();
                let is_para = matches!(block, Block::Paragraph(_));
                self.write_block(block, &mut part, is_para)?;
                let trimmed = part.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if wrote_any {
                    out.push_str("\n\n");
                }
                out.push_str(trimmed);
                wrote_any = true;
            }
            out.push(']');
        }
        out.push(')');
        Ok(())
    }

    fn write_table(&mut self, table: &TableBlock, out: &mut String) -> ToolkitResult<()> {
        let header_cols = measure_max_cols(&table.headers);
        let body_cols = measure_max_cols(&table.rows);
        let cols = header_cols.max(body_cols);
        if cols == 0 || (table.headers.is_empty() && table.rows.is_empty()) {
            return Ok(());
        }

        let align_values: Vec<&str> = (0..cols)
            .map(|c| match table.alignments.get(c).copied().unwrap_or_default() {
                TableAlignment::Left | TableAlignment::Auto => "left",
                TableAlignment::Center => "center",
                TableAlignment::Right => "right",
            })
            .collect();

        let _ = write!(
            out,
            "#table(columns: {cols}, align: ({}), stroke: 0.5pt + luma(180), inset: 6pt",
            align_values.join(", ")
        );

        if !table.headers.is_empty() {
            out.push_str(", table.header(");
            self.write_table_rows(&table.headers, cols, true, out)?;
            out.push(')');
        }
        if !table.rows.is_empty() {
            out.push_str(", ");
            self.write_table_rows(&table.rows, cols, false, out)?;
        }

        out.push(')');
        Ok(())
    }

    fn write_table_rows(
        &mut self,
        rows: &[TableRow],
        total_cols: usize,
        is_header_section: bool,
        out: &mut String,
    ) -> ToolkitResult<()> {
        let mut occupied: HashSet<(usize, usize)> = HashSet::new();
        let row_count = rows.len();
        let mut first_arg = true;

        for (r_idx, row) in rows.iter().enumerate() {
            self.cancel.check()?;
            let mut col = 0usize;

            for cell in &row.cells {
                while col < total_cols && occupied.contains(&(r_idx, col)) {
                    col += 1;
                }
                if col >= total_cols {
                    break;
                }

                // Compute contiguous free horizontal slots starting at `col`.
                let mut free_span = 0usize;
                while col + free_span < total_cols && !occupied.contains(&(r_idx, col + free_span))
                {
                    free_span += 1;
                }
                let colspan = (cell.colspan.max(1) as usize).min(free_span.max(1));
                let max_rowspan = row_count.saturating_sub(r_idx).max(1);
                let rowspan = (cell.rowspan.max(1) as usize).min(max_rowspan);

                for dr in 0..rowspan {
                    for dc in 0..colspan {
                        occupied.insert((r_idx + dr, col + dc));
                    }
                }

                let mut body = String::new();
                let mut wrote_any = false;
                for block in &cell.blocks {
                    let mut part = String::new();
                    let is_para = matches!(block, Block::Paragraph(_));
                    self.write_block(block, &mut part, is_para)?;
                    let trimmed = part.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if wrote_any {
                        body.push_str("\n\n");
                    }
                    body.push_str(trimmed);
                    wrote_any = true;
                }

                if !first_arg {
                    out.push_str(", ");
                }
                first_arg = false;

                let cell_content = if (is_header_section || cell.is_header) && !body.is_empty() {
                    format!("#strong[{body}]")
                } else {
                    body
                };

                if colspan > 1 || rowspan > 1 {
                    let mut span_args = Vec::new();
                    if colspan > 1 {
                        span_args.push(format!("colspan: {colspan}"));
                    }
                    if rowspan > 1 {
                        span_args.push(format!("rowspan: {rowspan}"));
                    }
                    let _ = write!(
                        out,
                        "table.cell({})[{cell_content}]",
                        span_args.join(", ")
                    );
                } else {
                    let _ = write!(out, "[{cell_content}]");
                }

                col += colspan;
            }

            // Fill remaining unoccupied slots in this row so grid columns stay aligned.
            while col < total_cols {
                if !occupied.contains(&(r_idx, col)) {
                    if !first_arg {
                        out.push_str(", ");
                    }
                    first_arg = false;
                    out.push_str("[]");
                    occupied.insert((r_idx, col));
                }
                col += 1;
            }
        }

        Ok(())
    }

    fn write_inlines(&mut self, inlines: &[Inline], out: &mut String) -> ToolkitResult<()> {
        for inline in inlines {
            match inline {
                Inline::Text { text, style } => {
                    if !text.is_empty() {
                        write_styled_text(text, *style, out);
                    }
                }
                Inline::Code(code) => {
                    let _ = write!(out, "#raw(\"{}\", block: false)", escape_typst_str(code));
                }
                Inline::MathInline(latex) => {
                    let trimmed = latex.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if self.opts.math_fallback {
                        let _ = write!(
                            out,
                            "#emph[#raw(\"{}\", block: false)]",
                            escape_typst_str(trimmed)
                        );
                    } else if let Some(typst_math) = translate_latex_math(trimmed) {
                        let compact = typst_math.trim();
                        if !compact.is_empty()
                            && !compact.starts_with('$')
                            && !compact.ends_with('$')
                        {
                            self.used_math = true;
                            let _ = write!(out, "${compact}$");
                        } else {
                            let _ = write!(
                                out,
                                "#emph[#raw(\"{}\", block: false)]",
                                escape_typst_str(trimmed)
                            );
                        }
                    } else {
                        let _ = write!(
                            out,
                            "#emph[#raw(\"{}\", block: false)]",
                            escape_typst_str(trimmed)
                        );
                    }
                }
                Inline::Link { text, url, .. } => {
                    let mut label = String::new();
                    self.write_inlines(text, &mut label)?;
                    let trimmed_url = url.trim();
                    if has_valid_uri_scheme(trimmed_url) {
                        let link_label = if label.is_empty() {
                            format!("#(\"{}\")", escape_typst_str(trimmed_url))
                        } else {
                            label
                        };
                        let _ = write!(
                            out,
                            "#link(\"{}\")[{link_label}]",
                            escape_typst_str(trimmed_url)
                        );
                    } else if !label.is_empty() {
                        out.push_str(&label);
                    } else if !trimmed_url.is_empty() {
                        let _ = write!(out, "#(\"{}\")", escape_typst_str(trimmed_url));
                    }
                }
                Inline::Image(img) => {
                    self.write_image(img, out, false);
                }
                Inline::LineBreak => {
                    out.push_str("#linebreak()");
                }
            }
        }
        Ok(())
    }

    fn write_image(&mut self, img: &EmbeddedImage, out: &mut String, block_level: bool) {
        if let Some((ext, raw_bytes)) = validate_image_for_typst(img) {
            let idx = self.next_asset_idx;
            self.next_asset_idx += 1;
            let rel_path = format!("/assets/img_{idx}.{ext}");
            if let Ok(vpath) = VirtualPath::new(&rel_path) {
                let id = FileId::new(RootedPath::new(VirtualRoot::Project, vpath));
                self.assets.insert(id, Bytes::new(raw_bytes));

                let max_w = self.opts.printable_width_pt();
                let max_h = self.opts.printable_height_pt();
                let mut args = vec![format!("\"{rel_path}\"")];
                if let Some(w) = img.width_pt.filter(|v| v.is_finite() && *v > 0.0) {
                    args.push(format!("width: {:.2}pt", w.min(max_w)));
                } else if block_level {
                    args.push(format!("width: {:.2}pt", max_w.min(460.0)));
                }
                if let Some(h) = img.height_pt.filter(|v| v.is_finite() && *v > 0.0) {
                    args.push(format!("height: {:.2}pt", h.min(max_h)));
                    args.push("fit: \"contain\"".to_string());
                }
                let _ = write!(out, "#image({})", args.join(", "));
                return;
            }
        }

        let alt = img.alt.trim();
        if !alt.is_empty() {
            let label = format!("[Image: {alt}]");
            let _ = write!(out, "#emph[#(\"{}\")]", escape_typst_str(&label));
        }
    }
}

fn validate_image_for_typst(img: &EmbeddedImage) -> Option<(&'static str, Vec<u8>)> {
    if img.data.is_empty() {
        return None;
    }

    let is_svg_mime = img.mime_type.eq_ignore_ascii_case("image/svg+xml");
    let trimmed_start = img
        .data
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map(|i| &img.data[i..])
        .unwrap_or(&[]);
    let looks_svg = is_svg_mime
        || trimmed_start.starts_with(b"<svg")
        || (trimmed_start.starts_with(b"<?xml")
            && std::str::from_utf8(trimmed_start)
                .ok()
                .is_some_and(|s| s.contains("<svg")));

    if looks_svg && std::str::from_utf8(&img.data).is_ok() {
        return Some(("svg", img.data.clone()));
    }

    let format = image::guess_format(&img.data).ok()?;
    let ext = match format {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpg",
        ImageFormat::Gif => "gif",
        ImageFormat::WebP => "webp",
        _ => return None,
    };

    // Confirm the image actually decodes cleanly so stub headers in synthetic
    // documents never abort PDF compilation.
    image::load_from_memory(&img.data).ok()?;
    Some((ext, img.data.clone()))
}

fn translate_latex_math(latex: &str) -> Option<String> {
    let converted = mitex::convert_math(latex, None).ok()?;
    let collapsed = converted
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn write_styled_text(text: &str, style: TextStyle, out: &mut String) {
    let mut expr = format!("#(\"{}\")", escape_typst_str(text));
    if style.bold {
        expr = format!("#strong[{expr}]");
    }
    if style.italic {
        expr = format!("#emph[{expr}]");
    }
    if style.underline {
        expr = format!("#underline[{expr}]");
    }
    if style.strikethrough {
        expr = format!("#strike[{expr}]");
    }
    if style.superscript {
        expr = format!("#super[{expr}]");
    } else if style.subscript {
        expr = format!("#sub[{expr}]");
    }
    out.push_str(&expr);
}

fn escape_typst_str(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push_str("\\n");
            }
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\x7F' => {}
            c => out.push(c),
        }
    }
    out
}

fn has_valid_uri_scheme(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    if scheme.is_empty() || rest.is_empty() {
        return false;
    }
    let mut chars = scheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn measure_max_cols(rows: &[TableRow]) -> usize {
    rows.iter()
        .map(|r| r.cells.iter().map(|c| c.colspan.max(1) as usize).sum())
        .max()
        .unwrap_or(0)
}

fn inlines_have_renderable(inlines: &[Inline]) -> bool {
    inlines.iter().any(|inline| match inline {
        Inline::Text { text, .. } => !text.is_empty(),
        Inline::Code(code) => !code.is_empty(),
        Inline::MathInline(expr) => !expr.trim().is_empty(),
        Inline::Link { text, url, .. } => !url.trim().is_empty() || inlines_have_renderable(text),
        Inline::Image(_) => true,
        Inline::LineBreak => true,
    })
}

fn format_typst_errors(errors: &[typst::diag::SourceDiagnostic]) -> String {
    errors
        .iter()
        .map(|d| d.message.as_str())
        .collect::<Vec<_>>()
        .join("; ")
}

fn compile_with_options(
    doc: &DocumentIR,
    font_provider: &dyn FontProvider,
    ctx: &ConversionContext<'_>,
    math_fallback: bool,
) -> ToolkitResult<(Vec<u8>, bool)> {
    let (page_width_pt, page_height_pt) = match ctx.options.page_size {
        PageSize::A4 => (595.28, 841.89),
        PageSize::Letter => (612.0, 792.0),
    };
    let margin_pt = ctx.options.margin_pt.clamp(0.0, 180.0);

    let mut builder = TypstBuilder::new(
        TypstRenderOptions {
            page_width_pt,
            page_height_pt,
            margin_pt,
            math_fallback,
        },
        ctx.cancel,
    );
    let markup = builder.build(doc)?;
    let used_math = builder.used_math;

    ctx.cancel.check()?;
    let world = InMemoryTypstWorld::new(markup, builder.assets, font_provider);
    let warned = typst::compile::<PagedDocument>(&world);
    let paged_doc = warned.output.map_err(|errors| ToolkitError::MalformedDocument {
        format: DocFormat::Pdf,
        reason: format!("Typst compilation failed: {}", format_typst_errors(&errors)),
    })?;

    ctx.cancel.check()?;
    let pdf_options = PdfOptions {
        tagged: true,
        ..PdfOptions::default()
    };
    let bytes = typst_pdf::pdf(&paged_doc, &pdf_options).map_err(|errors| {
        ToolkitError::MalformedDocument {
            format: DocFormat::Pdf,
            reason: format!("PDF export failed: {}", format_typst_errors(&errors)),
        }
    })?;

    Ok((bytes, used_math))
}

/// Renders a [`DocumentIR`] to PDF bytes via pure-Rust Typst typesetting.
pub fn render_document_to_pdf_bytes(
    doc: &DocumentIR,
    font_provider: &dyn FontProvider,
    ctx: &ConversionContext<'_>,
) -> ToolkitResult<Vec<u8>> {
    ctx.cancel.check()?;

    if doc.blocks.is_empty() {
        let (bytes, _) = compile_with_options(doc, font_provider, ctx, true)?;
        return Ok(bytes);
    }

    match compile_with_options(doc, font_provider, ctx, false) {
        Ok((bytes, _)) => Ok(bytes),
        Err(ToolkitError::Canceled) => Err(ToolkitError::Canceled),
        Err(first_err) => {
            // Retry once with LaTeX math rendered as styled monospace literals so
            // exotic/unparseable user macros never block PDF generation.
            match compile_with_options(doc, font_provider, ctx, true) {
                Ok((bytes, _)) => Ok(bytes),
                Err(ToolkitError::Canceled) => Err(ToolkitError::Canceled),
                Err(_) => Err(first_err),
            }
        }
    }
}
