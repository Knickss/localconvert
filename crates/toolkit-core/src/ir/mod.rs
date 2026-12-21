use serde::{Deserialize, Serialize};

use crate::formats::DocFormat;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DocumentIR {
    pub meta: DocumentMeta,
    pub blocks: Vec<Block>,
}

impl DocumentIR {
    pub fn plain_text(&self) -> String {
        let mut parts = Vec::new();
        for block in &self.blocks {
            let text = block.plain_text();
            if !text.is_empty() {
                parts.push(text);
            }
        }
        parts.join("\n\n")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentMeta {
    pub title: Option<String>,
    pub author: Option<String>,
    pub subject: Option<String>,
    pub language: Option<String>,
    pub source_format: Option<DocFormat>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextStyle {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub superscript: bool,
    pub subscript: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddedImage {
    pub id: String,
    pub mime_type: String,
    pub filename: Option<String>,
    pub data: Vec<u8>,
    pub alt: String,
    pub width_pt: Option<f32>,
    pub height_pt: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Inline {
    Text {
        text: String,
        style: TextStyle,
    },
    Code(String),
    MathInline(String),
    Link {
        text: Vec<Inline>,
        url: String,
        title: Option<String>,
    },
    Image(EmbeddedImage),
    LineBreak,
}

impl Inline {
    pub fn plain(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            style: TextStyle::default(),
        }
    }

    pub fn bold(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            style: TextStyle {
                bold: true,
                ..TextStyle::default()
            },
        }
    }

    pub fn italic(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            style: TextStyle {
                italic: true,
                ..TextStyle::default()
            },
        }
    }

    pub fn plain_text(&self) -> String {
        match self {
            Inline::Text { text, .. } | Inline::Code(text) | Inline::MathInline(text) => {
                text.clone()
            }
            Inline::Link { text, .. } => inlines_plain_text(text),
            Inline::Image(img) => img.alt.clone(),
            Inline::LineBreak => "\n".to_string(),
        }
    }
}

pub fn inlines_plain_text(inlines: &[Inline]) -> String {
    let mut out = String::new();
    for inline in inlines {
        out.push_str(&inline.plain_text());
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ListKind {
    Ordered { start: u32 },
    Unordered,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListItem {
    pub blocks: Vec<Block>,
}

impl ListItem {
    pub fn from_inlines(inlines: Vec<Inline>) -> Self {
        Self {
            blocks: vec![Block::Paragraph(inlines)],
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TableAlignment {
    Left,
    Center,
    Right,
    #[default]
    Auto,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableCell {
    pub blocks: Vec<Block>,
    pub is_header: bool,
    pub colspan: u32,
    pub rowspan: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableRow {
    pub cells: Vec<TableCell>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TableBlock {
    pub headers: Vec<TableRow>,
    pub rows: Vec<TableRow>,
    pub alignments: Vec<TableAlignment>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Block {
    Heading {
        level: u8,
        inlines: Vec<Inline>,
    },
    Paragraph(Vec<Inline>),
    BlockQuote(Vec<Block>),
    List {
        kind: ListKind,
        items: Vec<ListItem>,
    },
    Table(TableBlock),
    CodeBlock {
        language: Option<String>,
        code: String,
    },
    MathBlock {
        latex: String,
    },
    Image(EmbeddedImage),
    HorizontalRule,
    PageBreak,
}

impl Block {
    pub fn plain_text(&self) -> String {
        match self {
            Block::Heading { inlines, .. } | Block::Paragraph(inlines) => {
                inlines_plain_text(inlines)
            }
            Block::BlockQuote(blocks) => blocks
                .iter()
                .map(Block::plain_text)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n"),
            Block::List { items, .. } => items
                .iter()
                .map(|item| {
                    item.blocks
                        .iter()
                        .map(Block::plain_text)
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .collect::<Vec<_>>()
                .join("\n"),
            Block::Table(table) => table
                .headers
                .iter()
                .chain(table.rows.iter())
                .map(|row| {
                    row.cells
                        .iter()
                        .map(|cell| {
                            cell.blocks
                                .iter()
                                .map(Block::plain_text)
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .collect::<Vec<_>>()
                        .join("\t")
                })
                .collect::<Vec<_>>()
                .join("\n"),
            Block::CodeBlock { code, .. } => code.clone(),
            Block::MathBlock { latex } => latex.clone(),
            Block::Image(img) => img.alt.clone(),
            Block::HorizontalRule | Block::PageBreak => String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_ir_extracts_plain_text() {
        let doc = DocumentIR {
            meta: DocumentMeta {
                title: Some("Sample".to_string()),
                source_format: Some(DocFormat::Md),
                ..DocumentMeta::default()
            },
            blocks: vec![
                Block::Heading {
                    level: 1,
                    inlines: vec![Inline::plain("Hello")],
                },
                Block::Paragraph(vec![
                    Inline::bold("World"),
                    Inline::plain(" "),
                    Inline::italic("test"),
                ]),
                Block::List {
                    kind: ListKind::Unordered,
                    items: vec![ListItem::from_inlines(vec![Inline::plain("Item 1")])],
                },
            ],
        };

        assert_eq!(doc.plain_text(), "Hello\n\nWorld test\n\nItem 1");
    }
}
