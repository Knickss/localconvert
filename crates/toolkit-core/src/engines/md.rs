use std::io::Write;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::engines::text_util::{
    cell_inlines, decode_data_uri, decode_text_bytes, image_source, infer_mime_from_path,
    normalize_inlines, normalize_line_endings, promote_standalone_image_paragraph, read_all_bytes,
};
use crate::engines::{ConversionContext, DocumentReader, DocumentWriter, ReadSeek};
use crate::error::ToolkitResult;
use crate::formats::DocFormat;
use crate::ir::{
    Block, DocumentIR, DocumentMeta, EmbeddedImage, Inline, ListItem, ListKind, TableAlignment,
    TableBlock, TableCell, TableRow, TextStyle,
};

pub struct MarkdownReader;

impl DocumentReader for MarkdownReader {
    fn format(&self) -> DocFormat {
        DocFormat::Md
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<DocumentIR> {
        let bytes = read_all_bytes(input, ctx.cancel)?;
        let decoded = decode_text_bytes(&bytes);
        let normalized = normalize_line_endings(&decoded);
        let (mut meta, body) = extract_yaml_frontmatter(&normalized);
        meta.source_format = Some(DocFormat::Md);

        let blocks = parse_markdown_blocks(body, ctx)?;
        Ok(DocumentIR { meta, blocks })
    }
}

pub struct MarkdownWriter;

impl DocumentWriter for MarkdownWriter {
    fn format(&self) -> DocFormat {
        DocFormat::Md
    }

    fn write(
        &self,
        doc: &DocumentIR,
        output: &mut dyn Write,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<()> {
        let rendered = render_markdown_document(doc, ctx)?;
        output.write_all(rendered.as_bytes())?;
        Ok(())
    }
}

fn extract_yaml_frontmatter(text: &str) -> (DocumentMeta, &str) {
    let mut meta = DocumentMeta::default();
    let Some(rest) = text.strip_prefix("---\n") else {
        return (meta, text);
    };
    let end_pos = rest.find("\n---\n").or_else(|| rest.find("\n...\n"));
    let Some(idx) = end_pos else {
        return (meta, text);
    };

    let header = &rest[..idx];
    let body = &rest[idx + 5..];
    for line in header.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let cleaned_value = unquote_yaml_value(value.trim());
        if cleaned_value.is_empty() {
            continue;
        }
        match key.trim().to_ascii_lowercase().as_str() {
            "title" => meta.title = Some(cleaned_value),
            "author" => meta.author = Some(cleaned_value),
            "subject" | "description" => meta.subject = Some(cleaned_value),
            "lang" | "language" => meta.language = Some(cleaned_value),
            _ => {}
        }
    }

    (meta, body)
}

fn unquote_yaml_value(value: &str) -> String {
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return value[1..value.len() - 1].to_string();
        }
    }
    value.to_string()
}

enum Frame {
    BlockQuote {
        blocks: Vec<Block>,
    },
    List {
        kind: ListKind,
        items: Vec<ListItem>,
    },
    ListItem {
        blocks: Vec<Block>,
        pending_inlines: Vec<Inline>,
    },
    Paragraph {
        inlines: Vec<Inline>,
    },
    Heading {
        level: u8,
        inlines: Vec<Inline>,
    },
    CodeBlock {
        language: Option<String>,
        code: String,
    },
    Table {
        table: TableBlock,
        in_head: bool,
        head_cells: Vec<TableCell>,
    },
    TableRow {
        cells: Vec<TableCell>,
    },
    TableCell {
        inlines: Vec<Inline>,
        is_header: bool,
    },
    Link {
        url: String,
        title: Option<String>,
        inlines: Vec<Inline>,
    },
    Image {
        url: String,
        alt: String,
    },
}

fn parse_markdown_blocks(text: &str, ctx: &ConversionContext<'_>) -> ToolkitResult<Vec<Block>> {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_MATH);
    options.insert(Options::ENABLE_SUPERSCRIPT);
    options.insert(Options::ENABLE_SUBSCRIPT);

    let parser = Parser::new_ext(text, options);
    let mut root_blocks: Vec<Block> = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut style = TextStyle::default();
    let mut image_counter: usize = 0;

    for (idx, event) in parser.enumerate() {
        if idx % 256 == 0 {
            ctx.cancel.check()?;
        }

        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {
                    flush_pending_list_item_inlines(&mut stack);
                    stack.push(Frame::Paragraph {
                        inlines: Vec::new(),
                    });
                }
                Tag::Heading { level, .. } => {
                    flush_pending_list_item_inlines(&mut stack);
                    stack.push(Frame::Heading {
                        level: heading_level_to_u8(level),
                        inlines: Vec::new(),
                    });
                }
                Tag::BlockQuote(_) => {
                    flush_pending_list_item_inlines(&mut stack);
                    stack.push(Frame::BlockQuote { blocks: Vec::new() });
                }
                Tag::List(first) => {
                    flush_pending_list_item_inlines(&mut stack);
                    let kind = match first {
                        Some(start) => ListKind::Ordered {
                            start: start.min(u32::MAX as u64) as u32,
                        },
                        None => ListKind::Unordered,
                    };
                    stack.push(Frame::List {
                        kind,
                        items: Vec::new(),
                    });
                }
                Tag::Item => {
                    stack.push(Frame::ListItem {
                        blocks: Vec::new(),
                        pending_inlines: Vec::new(),
                    });
                }
                Tag::CodeBlock(kind) => {
                    flush_pending_list_item_inlines(&mut stack);
                    let language = match kind {
                        CodeBlockKind::Indented => None,
                        CodeBlockKind::Fenced(info) => info
                            .split_whitespace()
                            .next()
                            .filter(|s| !s.is_empty())
                            .map(str::to_string),
                    };
                    stack.push(Frame::CodeBlock {
                        language,
                        code: String::new(),
                    });
                }
                Tag::Table(alignments) => {
                    flush_pending_list_item_inlines(&mut stack);
                    let mapped = alignments.into_iter().map(map_alignment).collect();
                    stack.push(Frame::Table {
                        table: TableBlock {
                            headers: Vec::new(),
                            rows: Vec::new(),
                            alignments: mapped,
                        },
                        in_head: false,
                        head_cells: Vec::new(),
                    });
                }
                Tag::TableHead => {
                    if let Some(Frame::Table { in_head, .. }) = stack.last_mut() {
                        *in_head = true;
                    }
                }
                Tag::TableRow => {
                    stack.push(Frame::TableRow { cells: Vec::new() });
                }
                Tag::TableCell => {
                    let is_header = stack
                        .iter()
                        .rev()
                        .find_map(|frame| match frame {
                            Frame::Table { in_head, .. } => Some(*in_head),
                            _ => None,
                        })
                        .unwrap_or(false);
                    stack.push(Frame::TableCell {
                        inlines: Vec::new(),
                        is_header,
                    });
                }
                Tag::Strong => style.bold = true,
                Tag::Emphasis => style.italic = true,
                Tag::Strikethrough => style.strikethrough = true,
                Tag::Superscript => style.superscript = true,
                Tag::Subscript => style.subscript = true,
                Tag::Link {
                    dest_url, title, ..
                } => {
                    let title_opt = if title.is_empty() {
                        None
                    } else {
                        Some(title.to_string())
                    };
                    stack.push(Frame::Link {
                        url: dest_url.to_string(),
                        title: title_opt,
                        inlines: Vec::new(),
                    });
                }
                Tag::Image { dest_url, .. } => {
                    stack.push(Frame::Image {
                        url: dest_url.to_string(),
                        alt: String::new(),
                    });
                }
                Tag::HtmlBlock
                | Tag::FootnoteDefinition(_)
                | Tag::DefinitionList
                | Tag::DefinitionListTitle
                | Tag::DefinitionListDefinition
                | Tag::MetadataBlock(_) => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Paragraph => {
                    if let Some(Frame::Paragraph { inlines }) = stack.pop() {
                        let block = promote_standalone_image_paragraph(inlines);
                        push_block(block, &mut stack, &mut root_blocks);
                    }
                }
                TagEnd::Heading(_) => {
                    if let Some(Frame::Heading { level, inlines }) = stack.pop() {
                        let block = Block::Heading {
                            level,
                            inlines: normalize_inlines(inlines),
                        };
                        push_block(block, &mut stack, &mut root_blocks);
                    }
                }
                TagEnd::BlockQuote(_) => {
                    if let Some(Frame::BlockQuote { blocks }) = stack.pop() {
                        push_block(Block::BlockQuote(blocks), &mut stack, &mut root_blocks);
                    }
                }
                TagEnd::List(_) => {
                    if let Some(Frame::List { kind, items }) = stack.pop() {
                        if !items.is_empty() {
                            push_block(Block::List { kind, items }, &mut stack, &mut root_blocks);
                        }
                    }
                }
                TagEnd::Item => {
                    if let Some(Frame::ListItem {
                        mut blocks,
                        pending_inlines,
                    }) = stack.pop()
                    {
                        let normalized = normalize_inlines(pending_inlines);
                        if !normalized.is_empty() {
                            blocks.push(promote_standalone_image_paragraph(normalized));
                        }
                        if let Some(Frame::List { items, .. }) = stack.last_mut() {
                            items.push(ListItem { blocks });
                        } else {
                            for block in blocks {
                                push_block(block, &mut stack, &mut root_blocks);
                            }
                        }
                    }
                }
                TagEnd::CodeBlock => {
                    if let Some(Frame::CodeBlock { language, mut code }) = stack.pop() {
                        if code.ends_with('\n') {
                            code.pop();
                        }
                        push_block(
                            Block::CodeBlock { language, code },
                            &mut stack,
                            &mut root_blocks,
                        );
                    }
                }
                TagEnd::TableCell => {
                    if let Some(Frame::TableCell { inlines, is_header }) = stack.pop() {
                        let normalized = normalize_inlines(inlines);
                        let cell = TableCell {
                            blocks: if normalized.is_empty() {
                                Vec::new()
                            } else {
                                vec![Block::Paragraph(normalized)]
                            },
                            is_header,
                            colspan: 1,
                            rowspan: 1,
                        };
                        match stack.last_mut() {
                            Some(Frame::TableRow { cells }) => cells.push(cell),
                            Some(Frame::Table {
                                head_cells,
                                in_head: true,
                                ..
                            }) => head_cells.push(cell),
                            _ => {}
                        }
                    }
                }
                TagEnd::TableHead => {
                    if let Some(Frame::Table {
                        table,
                        in_head,
                        head_cells,
                    }) = stack.last_mut()
                    {
                        *in_head = false;
                        if !head_cells.is_empty() {
                            let cells = std::mem::take(head_cells);
                            table.headers.push(TableRow { cells });
                        }
                    }
                }
                TagEnd::TableRow => {
                    if let Some(Frame::TableRow { cells }) = stack.pop() {
                        if let Some(Frame::Table { table, in_head, .. }) = stack.last_mut() {
                            if *in_head {
                                table.headers.push(TableRow { cells });
                            } else {
                                table.rows.push(TableRow { cells });
                            }
                        }
                    }
                }
                TagEnd::Table => {
                    if let Some(Frame::Table {
                        mut table,
                        head_cells,
                        ..
                    }) = stack.pop()
                    {
                        if !head_cells.is_empty() {
                            table.headers.push(TableRow { cells: head_cells });
                        }
                        push_block(Block::Table(table), &mut stack, &mut root_blocks);
                    }
                }
                TagEnd::Strong => style.bold = false,
                TagEnd::Emphasis => style.italic = false,
                TagEnd::Strikethrough => style.strikethrough = false,
                TagEnd::Superscript => style.superscript = false,
                TagEnd::Subscript => style.subscript = false,
                TagEnd::Link => {
                    if let Some(Frame::Link {
                        url,
                        title,
                        inlines,
                    }) = stack.pop()
                    {
                        push_inline(
                            Inline::Link {
                                text: normalize_inlines(inlines),
                                url,
                                title,
                            },
                            &mut stack,
                            &mut root_blocks,
                        );
                    }
                }
                TagEnd::Image => {
                    if let Some(Frame::Image { url, alt }) = stack.pop() {
                        image_counter += 1;
                        let id = format!("img-{image_counter}");
                        let image = if url.starts_with("data:") {
                            decode_data_uri(&url, id.clone(), alt.clone()).unwrap_or_else(|| {
                                EmbeddedImage {
                                    id,
                                    mime_type: "application/octet-stream".to_string(),
                                    filename: Some(url),
                                    data: Vec::new(),
                                    alt,
                                    width_pt: None,
                                    height_pt: None,
                                }
                            })
                        } else {
                            EmbeddedImage {
                                id,
                                mime_type: infer_mime_from_path(&url),
                                filename: Some(url),
                                data: Vec::new(),
                                alt,
                                width_pt: None,
                                height_pt: None,
                            }
                        };
                        push_inline(Inline::Image(image), &mut stack, &mut root_blocks);
                    }
                }
                TagEnd::HtmlBlock
                | TagEnd::FootnoteDefinition
                | TagEnd::DefinitionList
                | TagEnd::DefinitionListTitle
                | TagEnd::DefinitionListDefinition
                | TagEnd::MetadataBlock(_) => {}
            },
            Event::Text(text) => {
                if let Some(Frame::CodeBlock { code, .. }) = stack.last_mut() {
                    code.push_str(&text);
                } else if let Some(Frame::Image { alt, .. }) = stack.last_mut() {
                    alt.push_str(&text);
                } else {
                    push_inline(
                        Inline::Text {
                            text: text.to_string(),
                            style,
                        },
                        &mut stack,
                        &mut root_blocks,
                    );
                }
            }
            Event::Code(code) => {
                if let Some(Frame::Image { alt, .. }) = stack.last_mut() {
                    alt.push_str(&code);
                } else {
                    push_inline(Inline::Code(code.to_string()), &mut stack, &mut root_blocks);
                }
            }
            Event::InlineMath(math) => {
                push_inline(
                    Inline::MathInline(math.to_string()),
                    &mut stack,
                    &mut root_blocks,
                );
            }
            Event::DisplayMath(math) => {
                let latex = math.trim().to_string();
                if matches!(stack.last(), Some(Frame::Paragraph { .. })) {
                    if let Some(Frame::Paragraph { inlines }) = stack.pop() {
                        let normalized = normalize_inlines(inlines);
                        if !normalized.is_empty() {
                            push_block(
                                promote_standalone_image_paragraph(normalized),
                                &mut stack,
                                &mut root_blocks,
                            );
                        }
                    }
                    push_block(Block::MathBlock { latex }, &mut stack, &mut root_blocks);
                    stack.push(Frame::Paragraph {
                        inlines: Vec::new(),
                    });
                } else {
                    push_block(Block::MathBlock { latex }, &mut stack, &mut root_blocks);
                }
            }
            Event::SoftBreak => {
                if let Some(Frame::CodeBlock { code, .. }) = stack.last_mut() {
                    code.push('\n');
                } else if let Some(Frame::Image { alt, .. }) = stack.last_mut() {
                    alt.push(' ');
                } else {
                    push_inline(
                        Inline::Text {
                            text: " ".to_string(),
                            style,
                        },
                        &mut stack,
                        &mut root_blocks,
                    );
                }
            }
            Event::HardBreak => {
                if let Some(Frame::CodeBlock { code, .. }) = stack.last_mut() {
                    code.push('\n');
                } else {
                    push_inline(Inline::LineBreak, &mut stack, &mut root_blocks);
                }
            }
            Event::Rule => {
                flush_pending_list_item_inlines(&mut stack);
                push_block(Block::HorizontalRule, &mut stack, &mut root_blocks);
            }
            Event::TaskListMarker(checked) => {
                let marker = if checked { "[x] " } else { "[ ] " };
                push_inline(
                    Inline::Text {
                        text: marker.to_string(),
                        style,
                    },
                    &mut stack,
                    &mut root_blocks,
                );
            }
            Event::InlineHtml(raw) | Event::Html(raw) => {
                handle_raw_html_token(&raw, &mut style, &mut stack, &mut root_blocks);
            }
            Event::FootnoteReference(label) => {
                push_inline(
                    Inline::Text {
                        text: format!("[^{label}]"),
                        style,
                    },
                    &mut stack,
                    &mut root_blocks,
                );
            }
        }
    }

    Ok(root_blocks)
}

fn handle_raw_html_token(
    raw: &str,
    style: &mut TextStyle,
    stack: &mut [Frame],
    root_blocks: &mut Vec<Block>,
) {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "<u>" => style.underline = true,
        "</u>" => style.underline = false,
        "<sup>" => style.superscript = true,
        "</sup>" => style.superscript = false,
        "<sub>" => style.subscript = true,
        "</sub>" => style.subscript = false,
        "<br>" | "<br/>" | "<br />" => push_inline(Inline::LineBreak, stack, root_blocks),
        "<!-- pagebreak -->" | "<!-- page-break -->" => {
            flush_pending_list_item_inlines(stack);
            push_block(Block::PageBreak, stack, root_blocks);
        }
        _ => {
            if lower.contains("page-break") && lower.starts_with("<div") {
                flush_pending_list_item_inlines(stack);
                push_block(Block::PageBreak, stack, root_blocks);
            }
        }
    }
}

fn flush_pending_list_item_inlines(stack: &mut [Frame]) {
    if let Some(Frame::ListItem {
        blocks,
        pending_inlines,
    }) = stack.last_mut()
    {
        if !pending_inlines.is_empty() {
            let drained = std::mem::take(pending_inlines);
            let normalized = normalize_inlines(drained);
            if !normalized.is_empty() {
                blocks.push(promote_standalone_image_paragraph(normalized));
            }
        }
    }
}

fn push_block(block: Block, stack: &mut [Frame], root_blocks: &mut Vec<Block>) {
    if matches!(&block, Block::Paragraph(inlines) if inlines.is_empty()) {
        return;
    }
    for frame in stack.iter_mut().rev() {
        match frame {
            Frame::BlockQuote { blocks } | Frame::ListItem { blocks, .. } => {
                blocks.push(block);
                return;
            }
            _ => {}
        }
    }
    root_blocks.push(block);
}

fn push_inline(inline: Inline, stack: &mut [Frame], root_blocks: &mut Vec<Block>) {
    if let Some(frame) = stack.last_mut() {
        match frame {
            Frame::Paragraph { inlines }
            | Frame::Heading { inlines, .. }
            | Frame::TableCell { inlines, .. }
            | Frame::Link { inlines, .. } => {
                inlines.push(inline);
                return;
            }
            Frame::ListItem {
                pending_inlines, ..
            } => {
                pending_inlines.push(inline);
                return;
            }
            Frame::CodeBlock { code, .. } => {
                code.push_str(&inline.plain_text());
                return;
            }
            Frame::Image { alt, .. } => {
                alt.push_str(&inline.plain_text());
                return;
            }
            Frame::BlockQuote { .. } | Frame::List { .. } | Frame::Table { .. } | Frame::TableRow { .. } => {}
        }
    }
    if let Inline::Text { text, .. } = &inline {
        if text.trim().is_empty() {
            return;
        }
    }
    root_blocks.push(Block::Paragraph(vec![inline]));
}

fn heading_level_to_u8(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn map_alignment(alignment: Alignment) -> TableAlignment {
    match alignment {
        Alignment::None => TableAlignment::Auto,
        Alignment::Left => TableAlignment::Left,
        Alignment::Center => TableAlignment::Center,
        Alignment::Right => TableAlignment::Right,
    }
}

fn render_markdown_document(doc: &DocumentIR, ctx: &ConversionContext<'_>) -> ToolkitResult<String> {
    let mut parts = Vec::new();
    for block in &doc.blocks {
        ctx.cancel.check()?;
        let rendered = render_block(block, false);
        if !rendered.is_empty() {
            parts.push(rendered);
        }
    }
    if parts.is_empty() {
        Ok(String::new())
    } else {
        let mut out = parts.join("\n\n");
        out.push('\n');
        Ok(out)
    }
}

fn render_block(block: &Block, in_table_cell: bool) -> String {
    match block {
        Block::Heading { level, inlines } => {
            let hashes = "#".repeat((*level).clamp(1, 6) as usize);
            format!("{hashes} {}", render_inlines(inlines, in_table_cell))
        }
        Block::Paragraph(inlines) => render_inlines(inlines, in_table_cell),
        Block::BlockQuote(blocks) => {
            let inner = blocks
                .iter()
                .map(|b| render_block(b, false))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            inner
                .lines()
                .map(|line| {
                    if line.is_empty() {
                        ">".to_string()
                    } else {
                        format!("> {line}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        }
        Block::List { kind, items } => render_list(*kind, items),
        Block::Table(table) => render_table(table),
        Block::CodeBlock { language, code } => {
            let fence = backtick_fence(code, 3);
            let lang = language.as_deref().unwrap_or("");
            let trimmed_code = code.trim_end_matches('\n');
            if trimmed_code.is_empty() {
                format!("{fence}{lang}\n{fence}")
            } else {
                format!("{fence}{lang}\n{trimmed_code}\n{fence}")
            }
        }
        Block::MathBlock { latex } => format!("$$\n{}\n$$", latex.trim()),
        Block::Image(img) => render_image(img),
        Block::HorizontalRule => "---".to_string(),
        Block::PageBreak => "<!-- pagebreak -->".to_string(),
    }
}

fn render_list(kind: ListKind, items: &[ListItem]) -> String {
    let mut out_lines = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let marker = match kind {
            ListKind::Unordered => "- ".to_string(),
            ListKind::Ordered { start } => format!("{}. ", start.saturating_add(idx as u32)),
        };
        let cont_indent = " ".repeat(marker.len());
        let mut first_written = false;

        for block in &item.blocks {
            if let Block::List {
                kind: nested_kind,
                items: nested_items,
            } = block
            {
                let nested = render_list(*nested_kind, nested_items);
                if !nested.is_empty() {
                    if !first_written {
                        out_lines.push(marker.trim_end().to_string());
                        first_written = true;
                    }
                    for line in nested.lines() {
                        out_lines.push(format!("{cont_indent}{line}"));
                    }
                }
                continue;
            }

            let rendered = render_block(block, false);
            if rendered.is_empty() {
                continue;
            }
            for line in rendered.lines() {
                if !first_written {
                    out_lines.push(format!("{marker}{line}"));
                    first_written = true;
                } else {
                    out_lines.push(format!("{cont_indent}{line}"));
                }
            }
        }

        if !first_written {
            out_lines.push(marker.trim_end().to_string());
        }
    }
    out_lines.join("\n")
}

fn render_table(table: &TableBlock) -> String {
    let col_count = table
        .headers
        .iter()
        .chain(table.rows.iter())
        .map(|row| row.cells.len())
        .max()
        .unwrap_or(0);
    if col_count == 0 {
        return String::new();
    }

    let mut lines = Vec::new();
    if let Some(first_header) = table.headers.first() {
        lines.push(render_table_row(first_header, col_count));
        lines.push(render_alignment_row(col_count, &table.alignments));
        for extra_header in table.headers.iter().skip(1) {
            lines.push(render_table_row(extra_header, col_count));
        }
    } else {
        let empty = vec![String::new(); col_count];
        lines.push(format!("| {} |", empty.join(" | ")));
        lines.push(render_alignment_row(col_count, &table.alignments));
    }

    for row in &table.rows {
        lines.push(render_table_row(row, col_count));
    }
    lines.join("\n")
}

fn render_table_row(row: &TableRow, col_count: usize) -> String {
    let mut cells = Vec::with_capacity(col_count);
    for col in 0..col_count {
        let content = row
            .cells
            .get(col)
            .map(|cell| {
                let inlines = cell_inlines(cell);
                render_inlines(&inlines, true)
                    .replace('\n', "<br>")
                    .trim()
                    .to_string()
            })
            .unwrap_or_default();
        cells.push(content);
    }
    format!("| {} |", cells.join(" | "))
}

fn render_alignment_row(col_count: usize, alignments: &[TableAlignment]) -> String {
    let mut cells = Vec::with_capacity(col_count);
    for col in 0..col_count {
        let align = alignments.get(col).copied().unwrap_or(TableAlignment::Auto);
        let marker = match align {
            TableAlignment::Left => ":---",
            TableAlignment::Center => ":---:",
            TableAlignment::Right => "---:",
            TableAlignment::Auto => "---",
        };
        cells.push(marker);
    }
    format!("| {} |", cells.join(" | "))
}

fn render_inlines(inlines: &[Inline], in_table_cell: bool) -> String {
    let mut out = String::new();
    for inline in inlines {
        match inline {
            Inline::Text { text, style } => {
                let escaped = escape_markdown_text(text, in_table_cell);
                out.push_str(&apply_text_style(&escaped, *style));
            }
            Inline::Code(code) => {
                let rendered_code = if in_table_cell {
                    code.replace('|', "\\|")
                } else {
                    code.clone()
                };
                let delim = backtick_fence(&rendered_code, 1);
                if rendered_code.starts_with('`')
                    || rendered_code.ends_with('`')
                    || (rendered_code.starts_with(' ') && rendered_code.ends_with(' '))
                {
                    out.push_str(&format!("{delim} {rendered_code} {delim}"));
                } else {
                    out.push_str(&format!("{delim}{rendered_code}{delim}"));
                }
            }
            Inline::MathInline(latex) => {
                out.push('$');
                out.push_str(latex);
                out.push('$');
            }
            Inline::Link { text, url, title } => {
                let label = render_inlines(text, in_table_cell);
                if let Some(title) = title.as_deref().filter(|t| !t.is_empty()) {
                    let escaped_title = title.replace('"', "\\\"");
                    out.push_str(&format!("[{label}]({url} \"{escaped_title}\")"));
                } else {
                    out.push_str(&format!("[{label}]({url})"));
                }
            }
            Inline::Image(img) => out.push_str(&render_image(img)),
            Inline::LineBreak => {
                if in_table_cell {
                    out.push_str("<br>");
                } else {
                    out.push_str("  \n");
                }
            }
        }
    }
    out
}

fn render_image(img: &EmbeddedImage) -> String {
    let alt = escape_markdown_text(&img.alt, false);
    if let Some(src) = image_source(img) {
        format!("![{alt}]({src})")
    } else {
        format!("![{alt}]()")
    }
}

fn apply_text_style(text: &str, style: TextStyle) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut out = text.to_string();
    if style.superscript {
        out = format!("<sup>{out}</sup>");
    }
    if style.subscript {
        out = format!("<sub>{out}</sub>");
    }
    if style.underline {
        out = format!("<u>{out}</u>");
    }
    if style.strikethrough {
        out = format!("~~{out}~~");
    }
    if style.italic {
        out = format!("*{out}*");
    }
    if style.bold {
        out = format!("**{out}**");
    }
    out
}

fn escape_markdown_text(text: &str, in_table_cell: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' | '*' | '_' | '`' | '[' | ']' | '$' | '~' | '<' => {
                out.push('\\');
                out.push(ch);
            }
            '|' if in_table_cell => {
                out.push('\\');
                out.push('|');
            }
            _ => out.push(ch),
        }
    }
    out
}

fn backtick_fence(content: &str, min_len: usize) -> String {
    let mut max_run = 0usize;
    let mut current = 0usize;
    for ch in content.chars() {
        if ch == '`' {
            current += 1;
            max_run = max_run.max(current);
        } else {
            current = 0;
        }
    }
    "`".repeat(min_len.max(max_run + 1))
}
