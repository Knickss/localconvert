use std::io::Write;

use crate::engines::text_util::{
    decode_text_bytes, normalize_line_endings, read_all_bytes,
};
use crate::engines::{ConversionContext, DocumentReader, DocumentWriter, ReadSeek};
use crate::error::ToolkitResult;
use crate::formats::DocFormat;
use crate::ir::{
    Block, DocumentIR, DocumentMeta, Inline, ListItem, ListKind, TableAlignment, TableBlock,
};

const MAX_TABLE_COL_WIDTH: usize = 60;

pub struct TxtReader;

impl DocumentReader for TxtReader {
    fn format(&self) -> DocFormat {
        DocFormat::Txt
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<DocumentIR> {
        let bytes = read_all_bytes(input, ctx.cancel)?;
        let decoded = decode_text_bytes(&bytes);
        let normalized = normalize_line_endings(&decoded);
        let blocks = parse_txt_blocks(&normalized, ctx)?;

        Ok(DocumentIR {
            meta: DocumentMeta {
                source_format: Some(DocFormat::Txt),
                ..DocumentMeta::default()
            },
            blocks,
        })
    }
}

pub struct TxtWriter;

impl DocumentWriter for TxtWriter {
    fn format(&self) -> DocFormat {
        DocFormat::Txt
    }

    fn write(
        &self,
        doc: &DocumentIR,
        output: &mut dyn Write,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<()> {
        let rendered = render_txt_document(doc, ctx)?;
        output.write_all(rendered.as_bytes())?;
        Ok(())
    }
}

fn parse_txt_blocks(text: &str, ctx: &ConversionContext<'_>) -> ToolkitResult<Vec<Block>> {
    let raw_lines: Vec<&str> = text.split('\n').collect();
    let mut expanded_lines: Vec<&str> = Vec::with_capacity(raw_lines.len());
    for line in raw_lines {
        if line.contains('\x0c') {
            for (idx, segment) in line.split('\x0c').enumerate() {
                if idx > 0 {
                    expanded_lines.push("\x0c");
                }
                if !segment.is_empty() || idx == 0 {
                    expanded_lines.push(segment);
                }
            }
        } else {
            expanded_lines.push(line);
        }
    }

    let mut blocks = Vec::new();
    let mut paragraph_lines: Vec<&str> = Vec::new();
    let mut i = 0;

    while i < expanded_lines.len() {
        if i % 256 == 0 {
            ctx.cancel.check()?;
        }

        let line = expanded_lines[i];
        if line == "\x0c" {
            flush_paragraph(&mut paragraph_lines, &mut blocks);
            blocks.push(Block::PageBreak);
            i += 1;
            continue;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush_paragraph(&mut paragraph_lines, &mut blocks);
            i += 1;
            continue;
        }

        if let Some(level) = setext_underline_level(trimmed) {
            if paragraph_lines.len() == 1 {
                let heading_text = paragraph_lines.pop().unwrap_or_default().trim();
                blocks.push(Block::Heading {
                    level,
                    inlines: vec![Inline::plain(heading_text)],
                });
                i += 1;
                continue;
            }
        }

        if is_horizontal_rule(trimmed) {
            flush_paragraph(&mut paragraph_lines, &mut blocks);
            blocks.push(Block::HorizontalRule);
            i += 1;
            continue;
        }

        if parse_list_marker(line).is_some() {
            flush_paragraph(&mut paragraph_lines, &mut blocks);
            let mut list_lines = Vec::new();
            while i < expanded_lines.len() {
                if i % 256 == 0 {
                    ctx.cancel.check()?;
                }
                let candidate = expanded_lines[i];
                if candidate == "\x0c" || candidate.trim().is_empty() {
                    break;
                }
                if parse_list_marker(candidate).is_some()
                    || (is_indented_continuation(candidate) && !list_lines.is_empty())
                {
                    list_lines.push(candidate);
                    i += 1;
                } else {
                    break;
                }
            }
            let (parsed_blocks, _) = parse_list_lines(&list_lines, 0, min_indent(&list_lines));
            blocks.extend(parsed_blocks);
            continue;
        }

        paragraph_lines.push(trimmed);
        i += 1;
    }

    flush_paragraph(&mut paragraph_lines, &mut blocks);
    Ok(blocks)
}

fn flush_paragraph(lines: &mut Vec<&str>, blocks: &mut Vec<Block>) {
    if lines.is_empty() {
        return;
    }
    let joined = lines.join(" ");
    lines.clear();
    if !joined.is_empty() {
        blocks.push(Block::Paragraph(vec![Inline::plain(joined)]));
    }
}

fn setext_underline_level(trimmed: &str) -> Option<u8> {
    if trimmed.len() >= 3 && trimmed.chars().all(|ch| ch == '=') {
        Some(1)
    } else if trimmed.len() >= 3 && trimmed.chars().all(|ch| ch == '-') {
        Some(2)
    } else {
        None
    }
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let chars: Vec<char> = trimmed.chars().filter(|ch| !ch.is_ascii_whitespace()).collect();
    if chars.len() < 3 {
        return false;
    }
    let first = chars[0];
    matches!(first, '-' | '*' | '_') && chars.iter().all(|&ch| ch == first)
}

struct ParsedMarker<'a> {
    indent: usize,
    kind: ListKind,
    content: &'a str,
}

fn leading_indent(line: &str) -> usize {
    let mut width = 0;
    for ch in line.chars() {
        match ch {
            ' ' => width += 1,
            '\t' => width += 2,
            _ => break,
        }
    }
    width
}

fn strip_leading_ws(line: &str) -> &str {
    line.trim_start_matches([' ', '\t'])
}

fn is_indented_continuation(line: &str) -> bool {
    leading_indent(line) > 0
}

fn min_indent(lines: &[&str]) -> usize {
    lines
        .iter()
        .filter_map(|line| parse_list_marker(line).map(|m| m.indent))
        .min()
        .unwrap_or(0)
}

fn parse_list_marker(line: &str) -> Option<ParsedMarker<'_>> {
    let indent = leading_indent(line);
    let rest = strip_leading_ws(line);

    for bullet in ["- ", "* ", "+ ", "• ", "▪ "] {
        if let Some(content) = rest.strip_prefix(bullet) {
            return Some(ParsedMarker {
                indent,
                kind: ListKind::Unordered,
                content: content.trim_end(),
            });
        }
    }

    let digit_end = rest
        .char_indices()
        .find(|(_, ch)| !ch.is_ascii_digit())
        .map(|(idx, _)| idx)?;
    if digit_end == 0 {
        return None;
    }
    let digits = &rest[..digit_end];
    let after_digits = &rest[digit_end..];
    let delim_rest = after_digits
        .strip_prefix(". ")
        .or_else(|| after_digits.strip_prefix(") "))?;
    let start = digits.parse::<u32>().ok()?;
    Some(ParsedMarker {
        indent,
        kind: ListKind::Ordered { start },
        content: delim_rest.trim_end(),
    })
}

fn same_list_family(a: ListKind, b: ListKind) -> bool {
    matches!(
        (a, b),
        (ListKind::Unordered, ListKind::Unordered)
            | (ListKind::Ordered { .. }, ListKind::Ordered { .. })
    )
}

fn parse_list_lines(lines: &[&str], start_idx: usize, base_indent: usize) -> (Vec<Block>, usize) {
    let mut blocks = Vec::new();
    let mut i = start_idx;

    while i < lines.len() {
        let Some(first_marker) = parse_list_marker(lines[i]) else {
            break;
        };
        if first_marker.indent < base_indent {
            break;
        }
        let current_indent = first_marker.indent;
        let current_kind = first_marker.kind;
        let mut items: Vec<ListItem> = Vec::new();

        while i < lines.len() {
            let Some(marker) = parse_list_marker(lines[i]) else {
                break;
            };
            if marker.indent < current_indent {
                break;
            }
            if marker.indent > current_indent {
                let (nested, next_i) = parse_list_lines(lines, i, marker.indent);
                if let Some(last) = items.last_mut() {
                    last.blocks.extend(nested);
                } else {
                    blocks.extend(nested);
                }
                i = next_i;
                continue;
            }
            if !same_list_family(marker.kind, current_kind) {
                break;
            }

            let mut text_parts = vec![marker.content.trim().to_string()];
            i += 1;

            while i < lines.len() {
                if let Some(next_marker) = parse_list_marker(lines[i]) {
                    if next_marker.indent > current_indent {
                        break;
                    }
                    if next_marker.indent <= current_indent {
                        break;
                    }
                }
                let cont_indent = leading_indent(lines[i]);
                if cont_indent > current_indent {
                    text_parts.push(lines[i].trim().to_string());
                    i += 1;
                } else {
                    break;
                }
            }

            let mut item_blocks = vec![Block::Paragraph(vec![Inline::plain(
                text_parts.join(" "),
            )])];

            if i < lines.len() {
                if let Some(next_marker) = parse_list_marker(lines[i]) {
                    if next_marker.indent > current_indent {
                        let (nested, next_i) = parse_list_lines(lines, i, next_marker.indent);
                        item_blocks.extend(nested);
                        i = next_i;
                    }
                }
            }

            items.push(ListItem {
                blocks: item_blocks,
            });
        }

        if !items.is_empty() {
            blocks.push(Block::List {
                kind: current_kind,
                items,
            });
        }
    }

    (blocks, i)
}

fn render_txt_document(doc: &DocumentIR, ctx: &ConversionContext<'_>) -> ToolkitResult<String> {
    let mut sections = Vec::new();
    for block in &doc.blocks {
        ctx.cancel.check()?;
        let rendered = render_block(block, 0);
        if !rendered.is_empty() {
            sections.push(rendered);
        }
    }
    if sections.is_empty() {
        Ok(String::new())
    } else {
        let mut out = sections.join("\n\n");
        out.push('\n');
        Ok(out)
    }
}

fn render_block(block: &Block, list_depth: usize) -> String {
    match block {
        Block::Heading { inlines, .. } | Block::Paragraph(inlines) => {
            render_inlines(inlines).trim_end().to_string()
        }
        Block::BlockQuote(blocks) => {
            let inner = blocks
                .iter()
                .map(|b| render_block(b, list_depth))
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
        Block::List { kind, items } => render_list(*kind, items, list_depth),
        Block::Table(table) => render_table(table),
        Block::CodeBlock { code, .. } => code.trim_end_matches('\n').to_string(),
        Block::MathBlock { latex } => latex.trim().to_string(),
        Block::Image(img) => format_image_placeholder(&img.alt),
        Block::HorizontalRule => "---".to_string(),
        Block::PageBreak => "\x0c".to_string(),
    }
}

fn render_list(kind: ListKind, items: &[ListItem], depth: usize) -> String {
    let indent = "  ".repeat(depth);
    let mut out_lines = Vec::new();

    for (idx, item) in items.iter().enumerate() {
        let marker = match kind {
            ListKind::Unordered => "- ".to_string(),
            ListKind::Ordered { start } => format!("{}. ", start.saturating_add(idx as u32)),
        };
        let cont_indent = format!("{indent}{}", " ".repeat(marker.len()));

        let mut first_written = false;
        for block in &item.blocks {
            if let Block::List {
                kind: nested_kind,
                items: nested_items,
            } = block
            {
                let nested = render_list(*nested_kind, nested_items, depth + 1);
                if !nested.is_empty() {
                    if !first_written {
                        out_lines.push(format!("{indent}{marker}"));
                        first_written = true;
                    }
                    out_lines.push(nested);
                }
                continue;
            }

            let rendered = render_block(block, depth + 1);
            if rendered.is_empty() {
                continue;
            }
            for line in rendered.lines() {
                if !first_written {
                    out_lines.push(format!("{indent}{marker}{line}"));
                    first_written = true;
                } else {
                    out_lines.push(format!("{cont_indent}{line}"));
                }
            }
        }

        if !first_written {
            out_lines.push(format!("{indent}{}", marker.trim_end()));
        }
    }

    out_lines.join("\n")
}

fn render_table(table: &TableBlock) -> String {
    let header_rows: Vec<Vec<String>> = table
        .headers
        .iter()
        .map(|row| row.cells.iter().map(render_cell).collect())
        .collect();
    let body_rows: Vec<Vec<String>> = table
        .rows
        .iter()
        .map(|row| row.cells.iter().map(render_cell).collect())
        .collect();

    let col_count = header_rows
        .iter()
        .chain(body_rows.iter())
        .map(Vec::len)
        .max()
        .unwrap_or(0);
    if col_count == 0 {
        return String::new();
    }

    let mut widths = vec![0usize; col_count];
    for row in header_rows.iter().chain(body_rows.iter()) {
        for (col, cell) in row.iter().enumerate() {
            widths[col] = widths[col].max(cell.chars().count().min(MAX_TABLE_COL_WIDTH));
        }
    }
    for width in &mut widths {
        if *width == 0 {
            *width = 1;
        }
    }

    let mut lines = Vec::new();
    for row in &header_rows {
        lines.push(format_table_row(row, &widths, &table.alignments));
    }
    if !header_rows.is_empty() {
        let sep = widths
            .iter()
            .map(|&w| "-".repeat(w))
            .collect::<Vec<_>>()
            .join("-+-");
        lines.push(sep);
    }
    for row in &body_rows {
        lines.push(format_table_row(row, &widths, &table.alignments));
    }
    lines.join("\n")
}

fn render_cell(cell: &crate::ir::TableCell) -> String {
    cell.blocks
        .iter()
        .map(|b| render_block(b, 0))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .replace('\n', " ")
        .trim()
        .to_string()
}

fn format_table_row(row: &[String], widths: &[usize], alignments: &[TableAlignment]) -> String {
    let mut parts = Vec::with_capacity(widths.len());
    for (col, &width) in widths.iter().enumerate() {
        let text = row.get(col).map(String::as_str).unwrap_or("");
        let len = text.chars().count();
        let pad = width.saturating_sub(len);
        let align = alignments.get(col).copied().unwrap_or(TableAlignment::Auto);
        let formatted = match align {
            TableAlignment::Right => format!("{}{}", " ".repeat(pad), text),
            TableAlignment::Center => {
                let left = pad / 2;
                let right = pad - left;
                format!("{}{}{}", " ".repeat(left), text, " ".repeat(right))
            }
            TableAlignment::Left | TableAlignment::Auto => {
                format!("{}{}", text, " ".repeat(pad))
            }
        };
        parts.push(formatted);
    }
    parts.join(" | ").trim_end().to_string()
}

fn render_inlines(inlines: &[Inline]) -> String {
    let mut out = String::new();
    for inline in inlines {
        match inline {
            Inline::Text { text, .. } | Inline::Code(text) | Inline::MathInline(text) => {
                out.push_str(text);
            }
            Inline::Link { text, url, .. } => {
                let label = render_inlines(text);
                if url.is_empty() || label == *url {
                    out.push_str(&label);
                } else if label.is_empty() {
                    out.push_str(url);
                } else {
                    out.push_str(&format!("{label} ({url})"));
                }
            }
            Inline::Image(img) => out.push_str(&format_image_placeholder(&img.alt)),
            Inline::LineBreak => out.push('\n'),
        }
    }
    out
}

fn format_image_placeholder(alt: &str) -> String {
    let trimmed = alt.trim();
    if trimmed.is_empty() {
        "[Image]".to_string()
    } else {
        format!("[Image: {trimmed}]")
    }
}
