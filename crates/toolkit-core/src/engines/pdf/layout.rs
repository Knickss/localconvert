use std::collections::BTreeMap;

use crate::engines::text_util::{inlines_have_visible_content, normalize_inlines, trim_inlines};
use crate::ir::{
    Block, EmbeddedImage, Inline, ListItem, ListKind, TableAlignment, TableBlock, TableCell,
    TableRow, TextStyle,
};

#[derive(Debug, Clone)]
pub(crate) struct PositionedSpan {
    pub x: f32,
    pub top_y: f32,
    pub width: f32,
    pub font_size: f32,
    pub is_bold: bool,
    pub is_italic: bool,
    pub is_monospace: bool,
    pub text: String,
    pub url: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct PageImage {
    pub top_y: f32,
    pub width_pt: f32,
    pub height_pt: f32,
    pub image: EmbeddedImage,
}

#[derive(Debug, Clone)]
pub(crate) struct LinkAnnotation {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub url: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedPage {
    pub spans: Vec<PositionedSpan>,
    pub images: Vec<PageImage>,
    pub links: Vec<LinkAnnotation>,
}

#[derive(Debug, Clone)]
struct LineSegment {
    x: f32,
    end_x: f32,
    font_size: f32,
    is_all_bold: bool,
    is_all_mono: bool,
    text: String,
    mono_text: String,
    inlines: Vec<Inline>,
}

#[derive(Debug, Clone)]
struct VisualLine {
    top_y: f32,
    font_size: f32,
    segments: Vec<LineSegment>,
}

impl VisualLine {
    fn first_x(&self) -> f32 {
        self.segments.first().map(|s| s.x).unwrap_or(0.0)
    }

    fn is_all_mono(&self) -> bool {
        !self.segments.is_empty() && self.segments.iter().all(|s| s.is_all_mono)
    }

    fn is_all_bold(&self) -> bool {
        !self.segments.is_empty() && self.segments.iter().all(|s| s.is_all_bold)
    }

    fn combined_inlines(&self) -> Vec<Inline> {
        let mut out = Vec::new();
        for (idx, seg) in self.segments.iter().enumerate() {
            if idx > 0 && !out.is_empty() {
                out.push(Inline::plain(" "));
            }
            out.extend(seg.inlines.iter().cloned());
        }
        trim_inlines(normalize_inlines(out))
    }

    fn combined_mono_text(&self) -> String {
        let mut out = String::new();
        let approx_char_w = (self.font_size * 0.6).max(3.5);
        let mut prev_end: Option<f32> = None;
        for seg in &self.segments {
            if let Some(end) = prev_end {
                let gap = (seg.x - end).max(0.0);
                let spaces = ((gap / approx_char_w).round() as usize).clamp(1, 24);
                for _ in 0..spaces {
                    out.push(' ');
                }
            }
            out.push_str(&seg.mono_text);
            prev_end = Some(seg.end_x);
        }
        out
    }
}

#[derive(Debug, Clone)]
struct ListLine {
    marker_x: f32,
    content_x: f32,
    kind: ListKind,
    inlines: Vec<Inline>,
}

enum PageItem {
    Line(VisualLine),
    Image(PageImage),
}

pub(crate) fn reconstruct_document_blocks(mut pages: Vec<ParsedPage>) -> Vec<Block> {
    let mut page_lines: Vec<Vec<VisualLine>> = Vec::with_capacity(pages.len());

    for page in &mut pages {
        attach_links(&mut page.spans, &page.links);
        page_lines.push(group_spans_into_lines(std::mem::take(&mut page.spans)));
    }

    let body_font_size = compute_body_font_size(&page_lines);
    let heading_sizes = compute_heading_tiers(&page_lines, body_font_size);
    let median_line_step = compute_median_body_line_step(&page_lines, body_font_size);

    let mut all_blocks = Vec::new();
    let mut emitted_pages = 0usize;

    for (page_idx, page) in pages.into_iter().enumerate() {
        let lines = std::mem::take(&mut page_lines[page_idx]);
        let mut items: Vec<PageItem> = Vec::with_capacity(lines.len() + page.images.len());
        for line in lines {
            items.push(PageItem::Line(line));
        }
        for img in page.images {
            if img.width_pt >= 4.0 && img.height_pt >= 4.0 && !img.image.data.is_empty() {
                items.push(PageItem::Image(img));
            }
        }
        items.sort_by(|a, b| {
            let ya = match a {
                PageItem::Line(l) => l.top_y,
                PageItem::Image(i) => i.top_y,
            };
            let yb = match b {
                PageItem::Line(l) => l.top_y,
                PageItem::Image(i) => i.top_y,
            };
            ya.partial_cmp(&yb).unwrap_or(std::cmp::Ordering::Equal)
        });

        let blocks = reconstruct_page_blocks(items, body_font_size, &heading_sizes, median_line_step);
        if !blocks.is_empty() {
            if emitted_pages > 0 {
                all_blocks.push(Block::PageBreak);
            }
            all_blocks.extend(blocks);
            emitted_pages += 1;
        }
    }

    all_blocks
}

fn attach_links(spans: &mut [PositionedSpan], links: &[LinkAnnotation]) {
    if links.is_empty() {
        return;
    }
    for span in spans {
        let cx = span.x + span.width * 0.5;
        let cy = span.top_y - span.font_size * 0.3;
        for link in links {
            if cx >= link.x0 - 2.0
                && cx <= link.x1 + 2.0
                && cy >= link.y0 - 2.0
                && cy <= link.y1 + 2.0
            {
                span.url = Some(link.url.clone());
                break;
            }
        }
    }
}

fn group_spans_into_lines(mut spans: Vec<PositionedSpan>) -> Vec<VisualLine> {
    spans.retain(|s| !s.text.trim().is_empty());
    if spans.is_empty() {
        return Vec::new();
    }

    spans.sort_by(|a, b| {
        a.top_y
            .partial_cmp(&b.top_y)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal))
    });

    let mut row_groups: Vec<Vec<PositionedSpan>> = Vec::new();
    for span in spans {
        if let Some(group) = row_groups.last_mut() {
            let ref_y = group[0].top_y;
            let tol = group[0].font_size.max(span.font_size) * 0.45;
            if (span.top_y - ref_y).abs() <= tol {
                group.push(span);
                continue;
            }
        }
        row_groups.push(vec![span]);
    }

    let mut lines = Vec::with_capacity(row_groups.len());
    for mut group in row_groups {
        group.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));

        // Deduplicate synthetic-bold double-printed shadows at identical positions.
        let mut deduped: Vec<PositionedSpan> = Vec::with_capacity(group.len());
        for span in group {
            if let Some(prev) = deduped.last() {
                if (span.x - prev.x).abs() < 1.0
                    && (span.font_size - prev.font_size).abs() < 0.8
                    && span.text == prev.text
                {
                    continue;
                }
            }
            deduped.push(span);
        }

        let top_y = deduped.iter().map(|s| s.top_y).sum::<f32>() / deduped.len() as f32;
        let line_font_size = weighted_font_size(&deduped);
        let segment_gap = (line_font_size * 1.8).max(18.0);

        let mut raw_segments: Vec<Vec<PositionedSpan>> = Vec::new();
        for span in deduped {
            if let Some(seg) = raw_segments.last_mut() {
                let prev = seg.last().unwrap();
                let gap = span.x - (prev.x + prev.width);
                if gap <= segment_gap {
                    seg.push(span);
                    continue;
                }
            }
            raw_segments.push(vec![span]);
        }

        let segments: Vec<LineSegment> = raw_segments
            .into_iter()
            .filter_map(build_segment)
            .collect();
        if segments.is_empty() {
            continue;
        }

        lines.push(VisualLine {
            top_y,
            font_size: line_font_size,
            segments,
        });
    }

    lines
}

fn build_segment(spans: Vec<PositionedSpan>) -> Option<LineSegment> {
    if spans.is_empty() {
        return None;
    }

    let seg_x = spans[0].x;
    let mut seg_end_x = spans[0].x + spans[0].width;
    let seg_font_size = weighted_font_size(&spans);
    let is_all_mono = spans.iter().all(|s| s.is_monospace);
    let is_all_bold = spans
        .iter()
        .filter(|s| !s.text.trim().is_empty())
        .all(|s| s.is_bold);

    let mut plain_text = String::new();
    let mut mono_text = String::new();
    let mut inlines: Vec<Inline> = Vec::new();
    let approx_mono_w = (seg_font_size * 0.6).max(3.5);

    let mut current_url: Option<String> = None;
    let mut link_buf: Vec<Inline> = Vec::new();

    for (idx, span) in spans.iter().enumerate() {
        let needs_space = if idx > 0 {
            let prev = &spans[idx - 1];
            let gap = span.x - (prev.x + prev.width);
            if is_all_mono {
                let spaces = ((gap.max(0.0) / approx_mono_w).round() as usize).clamp(0, 16);
                for _ in 0..spaces {
                    mono_text.push(' ');
                }
            }
            gap > span.font_size.min(prev.font_size) * 0.16
                && !plain_text.ends_with(char::is_whitespace)
                && !span.text.starts_with(char::is_whitespace)
        } else {
            false
        };

        if needs_space {
            plain_text.push(' ');
            if !is_all_mono {
                let space_inline = Inline::plain(" ");
                if current_url.is_some() && span.url == current_url {
                    link_buf.push(space_inline);
                } else {
                    flush_link_buf(&mut current_url, &mut link_buf, &mut inlines);
                    inlines.push(space_inline);
                }
            }
        }

        plain_text.push_str(&span.text);
        mono_text.push_str(&span.text);
        seg_end_x = seg_end_x.max(span.x + span.width);

        let inline = if span.is_monospace && !is_all_mono {
            Inline::Code(span.text.clone())
        } else {
            Inline::Text {
                text: span.text.clone(),
                style: TextStyle {
                    bold: span.is_bold,
                    italic: span.is_italic,
                    ..TextStyle::default()
                },
            }
        };

        if span.url != current_url {
            flush_link_buf(&mut current_url, &mut link_buf, &mut inlines);
            current_url = span.url.clone();
        }
        if current_url.is_some() {
            link_buf.push(inline);
        } else {
            inlines.push(inline);
        }
    }

    flush_link_buf(&mut current_url, &mut link_buf, &mut inlines);

    let trimmed = plain_text.trim().to_string();
    if trimmed.is_empty() {
        return None;
    }

    Some(LineSegment {
        x: seg_x,
        end_x: seg_end_x,
        font_size: seg_font_size,
        is_all_bold,
        is_all_mono,
        text: trimmed,
        mono_text,
        inlines: trim_inlines(normalize_inlines(inlines)),
    })
}

fn flush_link_buf(
    current_url: &mut Option<String>,
    link_buf: &mut Vec<Inline>,
    out: &mut Vec<Inline>,
) {
    if let Some(url) = current_url.take() {
        let content = normalize_inlines(std::mem::take(link_buf));
        if inlines_have_visible_content(&content) {
            out.push(Inline::Link {
                text: content,
                url,
                title: None,
            });
        }
    }
}

fn weighted_font_size(spans: &[PositionedSpan]) -> f32 {
    let mut total_w = 0.0f32;
    let mut weighted_sum = 0.0f32;
    for s in spans {
        let count = s.text.chars().filter(|c| !c.is_whitespace()).count() as f32;
        if count > 0.0 {
            total_w += count;
            weighted_sum += s.font_size * count;
        }
    }
    if total_w > 0.0 {
        weighted_sum / total_w
    } else {
        spans.first().map(|s| s.font_size).unwrap_or(11.0)
    }
}

fn compute_body_font_size(page_lines: &[Vec<VisualLine>]) -> f32 {
    let mut histogram: BTreeMap<i32, usize> = BTreeMap::new();
    for lines in page_lines {
        for line in lines {
            if line.is_all_mono() {
                continue;
            }
            for seg in &line.segments {
                let chars = seg.text.chars().filter(|c| !c.is_whitespace()).count();
                if chars == 0 {
                    continue;
                }
                let bucket = (seg.font_size * 2.0).round() as i32;
                *histogram.entry(bucket).or_insert(0) += chars;
            }
        }
    }

    if histogram.is_empty() {
        return 11.0;
    }

    // If a short sample doc has only 2 font sizes (e.g., heading + body), prefer the smaller.
    let significant: Vec<(i32, usize)> = histogram
        .iter()
        .map(|(&b, &c)| (b, c))
        .filter(|(_, c)| *c >= 2)
        .collect();
    if significant.len() == 2 {
        let smaller = significant[0].0 as f32 / 2.0;
        let larger = significant[1].0 as f32 / 2.0;
        if larger >= smaller * 1.18 {
            return smaller;
        }
    }

    histogram
        .into_iter()
        .max_by_key(|&(_, count)| count)
        .map(|(bucket, _)| bucket as f32 / 2.0)
        .unwrap_or(11.0)
}

fn compute_heading_tiers(page_lines: &[Vec<VisualLine>], body_size: f32) -> Vec<i32> {
    let min_heading_bucket = ((body_size * 1.15) * 2.0).round() as i32;
    let mut sizes: Vec<i32> = Vec::new();
    for lines in page_lines {
        for line in lines {
            if line.segments.len() != 1 || line.is_all_mono() {
                continue;
            }
            let bucket = (line.font_size * 2.0).round() as i32;
            if bucket >= min_heading_bucket && !sizes.contains(&bucket) {
                sizes.push(bucket);
            }
        }
    }
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    sizes.truncate(3);
    sizes
}

fn heading_level_for(line: &VisualLine, heading_sizes: &[i32], body_size: f32) -> Option<u8> {
    if line.segments.len() != 1 || line.is_all_mono() {
        return None;
    }
    let bucket = (line.font_size * 2.0).round() as i32;
    if line.font_size < body_size * 1.15 {
        return None;
    }
    if let Some(pos) = heading_sizes.iter().position(|&s| (s - bucket).abs() <= 1) {
        Some((pos as u8 + 1).min(3))
    } else {
        Some(3)
    }
}

fn compute_median_body_line_step(page_lines: &[Vec<VisualLine>], body_size: f32) -> f32 {
    let mut steps = Vec::new();
    for lines in page_lines {
        for pair in lines.windows(2) {
            let a = &pair[0];
            let b = &pair[1];
            if (a.font_size - body_size).abs() > 1.5 || (b.font_size - body_size).abs() > 1.5 {
                continue;
            }
            if a.segments.len() != 1 || b.segments.len() != 1 {
                continue;
            }
            let dy = b.top_y - a.top_y;
            if dy >= body_size * 0.8 && dy <= body_size * 2.2 {
                steps.push(dy);
            }
        }
    }
    if steps.is_empty() {
        return body_size * 1.35;
    }
    steps.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    steps[steps.len() / 2]
}

fn reconstruct_page_blocks(
    items: Vec<PageItem>,
    body_size: f32,
    heading_sizes: &[i32],
    median_line_step: f32,
) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut i = 0usize;

    while i < items.len() {
        let line = match &items[i] {
            PageItem::Image(img) => {
                blocks.push(Block::Image(img.image.clone()));
                i += 1;
                continue;
            }
            PageItem::Line(line) => line,
        };

        // 1) Heading (merge tightly wrapped heading lines of identical level).
        if let Some(level) = heading_level_for(line, heading_sizes, body_size) {
            let mut inlines = line.combined_inlines();
            let mut last_y = line.top_y;
            let last_size = line.font_size;
            i += 1;
            while i < items.len() {
                let PageItem::Line(next) = &items[i] else {
                    break;
                };
                if heading_level_for(next, heading_sizes, body_size) == Some(level)
                    && (next.top_y - last_y) <= last_size * 1.65
                {
                    inlines.push(Inline::plain(" "));
                    inlines.extend(next.combined_inlines());
                    last_y = next.top_y;
                    i += 1;
                } else {
                    break;
                }
            }
            let normalized = trim_inlines(normalize_inlines(inlines));
            if inlines_have_visible_content(&normalized) {
                blocks.push(Block::Heading {
                    level,
                    inlines: normalized,
                });
            }
            continue;
        }

        // 2) List items (must run BEFORE table detection so bullet+text aren't misread as 2-col table).
        if parse_list_line(line).is_some() {
            let mut parsed_items: Vec<(ListLine, f32)> = Vec::new();
            let mut last_y = line.top_y;

            while i < items.len() {
                let PageItem::Line(curr) = &items[i] else {
                    break;
                };
                if heading_level_for(curr, heading_sizes, body_size).is_some() {
                    break;
                }
                if let Some(list_line) = parse_list_line(curr) {
                    if !parsed_items.is_empty()
                        && (curr.top_y - last_y) > body_size * 3.0
                    {
                        break;
                    }
                    last_y = curr.top_y;
                    parsed_items.push((list_line, curr.font_size));
                    i += 1;
                } else if curr.segments.len() == 1 && !curr.is_all_mono() {
                    let dy = curr.top_y - last_y;
                    let content_x = parsed_items
                        .last()
                        .map(|(it, _)| it.content_x)
                        .unwrap_or(0.0);
                    if dy <= median_line_step * 1.32
                        && dy <= body_size * 1.85
                        && curr.first_x() >= content_x - 6.0
                    {
                        if let Some((last_item, _)) = parsed_items.last_mut() {
                            last_item.inlines.push(Inline::plain(" "));
                            last_item.inlines.extend(curr.combined_inlines());
                        }
                        last_y = curr.top_y;
                        i += 1;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }

            blocks.extend(build_nested_lists(parsed_items));
            continue;
        }

        // 3) Table reconstruction for multi-column aligned runs.
        if line.segments.len() >= 2 && !line.is_all_mono() {
            let start = i;
            let mut end = i;
            let mut multi_seg_count = 0usize;
            while end < items.len() {
                let PageItem::Line(curr) = &items[end] else {
                    break;
                };
                if heading_level_for(curr, heading_sizes, body_size).is_some()
                    || parse_list_line(curr).is_some()
                {
                    break;
                }
                if end > start {
                    if let PageItem::Line(prev) = &items[end - 1] {
                        let dy = curr.top_y - prev.top_y;
                        if dy > (body_size * 3.5).max(median_line_step * 2.8) {
                            break;
                        }
                    }
                }
                if curr.segments.len() >= 2 {
                    multi_seg_count += 1;
                    end += 1;
                } else {
                    break;
                }
            }

            if multi_seg_count >= 2 {
                let table_lines: Vec<&VisualLine> = items[start..end]
                    .iter()
                    .filter_map(|it| match it {
                        PageItem::Line(l) => Some(l),
                        PageItem::Image(_) => None,
                    })
                    .collect();
                if let Some(table) = build_table_block(&table_lines, body_size) {
                    blocks.push(Block::Table(table));
                    i = end;
                    continue;
                }
            }
        }

        // 4) Monospace code block.
        if line.is_all_mono() {
            let mut code_lines: Vec<(f32, String)> = Vec::new();
            let mut last_y = line.top_y;
            let font_size = line.font_size;
            while i < items.len() {
                let PageItem::Line(curr) = &items[i] else {
                    break;
                };
                if !curr.is_all_mono() {
                    break;
                }
                if !code_lines.is_empty() && (curr.top_y - last_y) > font_size * 2.4 {
                    break;
                }
                code_lines.push((curr.first_x(), curr.combined_mono_text()));
                last_y = curr.top_y;
                i += 1;
            }
            let min_x = code_lines
                .iter()
                .map(|(x, _)| *x)
                .fold(f32::INFINITY, f32::min);
            let approx_char_w = (font_size * 0.6).max(3.5);
            let code = code_lines
                .into_iter()
                .map(|(x, txt)| {
                    let indent = ((x - min_x).max(0.0) / approx_char_w).round() as usize;
                    format!("{}{}", " ".repeat(indent.min(32)), txt.trim_end())
                })
                .collect::<Vec<_>>()
                .join("\n");
            if !code.trim().is_empty() {
                blocks.push(Block::CodeBlock {
                    language: None,
                    code,
                });
            }
            continue;
        }

        // 5) Paragraph soft-wrap joining.
        let mut inlines = line.combined_inlines();
        let mut last_y = line.top_y;
        let para_x = line.first_x();
        let para_size = line.font_size;
        i += 1;

        while i < items.len() {
            let PageItem::Line(next) = &items[i] else {
                break;
            };
            if heading_level_for(next, heading_sizes, body_size).is_some()
                || parse_list_line(next).is_some()
                || next.is_all_mono()
                || next.segments.len() >= 2
            {
                break;
            }
            let dy = next.top_y - last_y;
            let max_wrap_step = (median_line_step * 1.28).min(para_size * 1.75);
            if dy > max_wrap_step || (next.font_size - para_size).abs() > 1.5 {
                break;
            }
            if (next.first_x() - para_x).abs() > para_size * 2.5 {
                break;
            }
            inlines.push(Inline::plain(" "));
            inlines.extend(next.combined_inlines());
            last_y = next.top_y;
            i += 1;
        }

        let normalized = trim_inlines(normalize_inlines(inlines));
        if inlines_have_visible_content(&normalized) {
            blocks.push(Block::Paragraph(normalized));
        }
    }

    blocks
}

fn parse_list_line(line: &VisualLine) -> Option<ListLine> {
    let first = line.segments.first()?;
    let marker_text = first.text.trim();

    if line.segments.len() >= 2 {
        if let Some(kind) = parse_standalone_marker(marker_text) {
            let mut inlines = Vec::new();
            for (idx, seg) in line.segments[1..].iter().enumerate() {
                if idx > 0 {
                    inlines.push(Inline::plain(" "));
                }
                inlines.extend(seg.inlines.iter().cloned());
            }
            let trimmed = trim_inlines(normalize_inlines(inlines));
            if inlines_have_visible_content(&trimmed) {
                return Some(ListLine {
                    marker_x: first.x,
                    content_x: line.segments[1].x,
                    kind,
                    inlines: trimmed,
                });
            }
        }
    }

    // Single-segment marker prefix (e.g., "• Item text", "1. Step one", "- Bullet").
    if line.segments.len() == 1 {
        if let Some((kind, strip_len)) = parse_prefixed_marker(&first.text) {
            let stripped = strip_leading_inlines(&first.inlines, strip_len);
            let trimmed = trim_inlines(normalize_inlines(stripped));
            if inlines_have_visible_content(&trimmed) {
                return Some(ListLine {
                    marker_x: first.x,
                    content_x: first.x + line.font_size * 1.1,
                    kind,
                    inlines: trimmed,
                });
            }
        }
    }

    None
}

fn parse_standalone_marker(marker: &str) -> Option<ListKind> {
    match marker {
        "•" | "●" | "◦" | "▪" | "▫" | "‣" | "○" | "■" | "-" | "–" | "—" | "*" => {
            return Some(ListKind::Unordered);
        }
        _ => {}
    }

    let trimmed = marker.trim_start_matches('(');
    let has_open_paren = marker.starts_with('(');
    let digits_end = trimmed
        .char_indices()
        .find(|(_, c)| !c.is_ascii_digit())
        .map(|(i, _)| i)?;
    if digits_end == 0 {
        return None;
    }
    let digits = &trimmed[..digits_end];
    let suffix = &trimmed[digits_end..];
    let valid_suffix = if has_open_paren {
        suffix == ")"
    } else {
        suffix == "." || suffix == ")"
    };
    if valid_suffix {
        let start = digits.parse::<u32>().ok()?;
        Some(ListKind::Ordered { start: start.max(1) })
    } else {
        None
    }
}

fn parse_prefixed_marker(text: &str) -> Option<(ListKind, usize)> {
    for bullet in ["• ", "● ", "◦ ", "▪ ", "▫ ", "‣ ", "○ ", "■ ", "- ", "– ", "* "] {
        if text.starts_with(bullet) {
            return Some((ListKind::Unordered, bullet.len()));
        }
    }

    let has_open_paren = text.starts_with('(');
    let rest = if has_open_paren { &text[1..] } else { text };
    let digits_end = rest
        .char_indices()
        .find(|(_, c)| !c.is_ascii_digit())
        .map(|(i, _)| i)?;
    if digits_end == 0 || digits_end > 4 {
        return None;
    }
    let start = rest[..digits_end].parse::<u32>().ok()?;
    let after = &rest[digits_end..];
    let delim = if has_open_paren {
        after.strip_prefix(") ")?;
        ") "
    } else if after.starts_with(". ") {
        ". "
    } else if after.starts_with(") ") {
        ") "
    } else {
        return None;
    };
    let strip_len = (if has_open_paren { 1 } else { 0 }) + digits_end + delim.len();
    Some((ListKind::Ordered { start: start.max(1) }, strip_len))
}

fn strip_leading_inlines(inlines: &[Inline], mut bytes_to_strip: usize) -> Vec<Inline> {
    let mut out = Vec::with_capacity(inlines.len());
    for inline in inlines {
        if bytes_to_strip == 0 {
            out.push(inline.clone());
            continue;
        }
        match inline {
            Inline::Text { text, style } => {
                if text.len() <= bytes_to_strip {
                    bytes_to_strip -= text.len();
                } else {
                    out.push(Inline::Text {
                        text: text[bytes_to_strip..].to_string(),
                        style: *style,
                    });
                    bytes_to_strip = 0;
                }
            }
            Inline::Code(text) => {
                if text.len() <= bytes_to_strip {
                    bytes_to_strip -= text.len();
                } else {
                    out.push(Inline::Code(text[bytes_to_strip..].to_string()));
                    bytes_to_strip = 0;
                }
            }
            other => {
                bytes_to_strip = 0;
                out.push(other.clone());
            }
        }
    }
    out
}

fn build_nested_lists(items: Vec<(ListLine, f32)>) -> Vec<Block> {
    if items.is_empty() {
        return Vec::new();
    }

    let mut stack: Vec<(f32, ListKind, Vec<ListItem>)> = Vec::new();
    let mut roots: Vec<Block> = Vec::new();

    for (entry, _font_size) in items {
        let x = entry.marker_x;
        while stack.len() > 1 && x + 10.0 < stack.last().unwrap().0 {
            let (_, kind, list_items) = stack.pop().unwrap();
            let list_block = Block::List {
                kind,
                items: list_items,
            };
            if let Some(parent_item) = stack.last_mut().and_then(|(_, _, items)| items.last_mut()) {
                parent_item.blocks.push(list_block);
            } else {
                roots.push(list_block);
            }
        }

        if let Some((top_x, top_kind, _)) = stack.last() {
            let same_level = (x - *top_x).abs() < 10.0;
            let same_family = matches!(
                (top_kind, entry.kind),
                (ListKind::Unordered, ListKind::Unordered)
                    | (ListKind::Ordered { .. }, ListKind::Ordered { .. })
            );
            if same_level && !same_family {
                let (_, kind, list_items) = stack.pop().unwrap();
                let list_block = Block::List {
                    kind,
                    items: list_items,
                };
                if let Some(parent_item) =
                    stack.last_mut().and_then(|(_, _, items)| items.last_mut())
                {
                    parent_item.blocks.push(list_block);
                } else {
                    roots.push(list_block);
                }
                stack.push((x, entry.kind, Vec::new()));
            } else if x >= *top_x + 10.0 {
                stack.push((x, entry.kind, Vec::new()));
            }
        } else {
            stack.push((x, entry.kind, Vec::new()));
        }

        if let Some((_, _, list_items)) = stack.last_mut() {
            list_items.push(ListItem::from_inlines(entry.inlines));
        }
    }

    while let Some((_, kind, list_items)) = stack.pop() {
        let list_block = Block::List {
            kind,
            items: list_items,
        };
        if let Some(parent_item) = stack.last_mut().and_then(|(_, _, items)| items.last_mut()) {
            parent_item.blocks.push(list_block);
        } else {
            roots.push(list_block);
        }
    }

    roots
}

fn build_table_block(lines: &[&VisualLine], body_size: f32) -> Option<TableBlock> {
    let col_tol = (body_size * 1.2).max(12.0);
    let mut col_anchors: Vec<f32> = Vec::new();

    for line in lines {
        for seg in &line.segments {
            if let Some(anchor) = col_anchors.iter_mut().find(|a| (**a - seg.x).abs() <= col_tol) {
                *anchor = (*anchor + seg.x) * 0.5;
            } else {
                col_anchors.push(seg.x);
            }
        }
    }

    col_anchors.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let col_count = col_anchors.len();
    if col_count < 2 {
        return None;
    }

    let first_is_header = if lines.len() >= 2 {
        let first_bold = lines[0].is_all_bold();
        let body_has_non_bold = lines[1..].iter().any(|l| !l.is_all_bold());
        let first_larger = lines[0].font_size > lines[1].font_size + 0.5;
        (first_bold && body_has_non_bold) || first_larger
    } else {
        false
    };

    let mut headers = Vec::new();
    let mut rows = Vec::new();

    for (row_idx, line) in lines.iter().enumerate() {
        let is_header = row_idx == 0 && first_is_header;
        let mut buckets: Vec<Vec<Inline>> = vec![Vec::new(); col_count];
        for seg in &line.segments {
            let best_col = col_anchors
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| {
                    (**a - seg.x)
                        .abs()
                        .partial_cmp(&(**b - seg.x).abs())
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(idx, _)| idx)
                .unwrap_or(0);
            if !buckets[best_col].is_empty() {
                buckets[best_col].push(Inline::plain(" "));
            }
            buckets[best_col].extend(seg.inlines.iter().cloned());
        }

        let cells = buckets
            .into_iter()
            .map(|inlines| {
                let normalized = trim_inlines(normalize_inlines(inlines));
                let blocks = if inlines_have_visible_content(&normalized) {
                    vec![Block::Paragraph(normalized)]
                } else {
                    Vec::new()
                };
                TableCell {
                    blocks,
                    is_header,
                    colspan: 1,
                    rowspan: 1,
                }
            })
            .collect();

        let table_row = TableRow { cells };
        if is_header {
            headers.push(table_row);
        } else {
            rows.push(table_row);
        }
    }

    Some(TableBlock {
        headers,
        rows,
        alignments: vec![TableAlignment::Auto; col_count],
    })
}
