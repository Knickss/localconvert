use std::io::Cursor;

use toolkit_core::engines::html::{HtmlReader, HtmlWriter};
use toolkit_core::engines::md::{MarkdownReader, MarkdownWriter};
use toolkit_core::engines::rtf::{RtfReader, RtfWriter};
use toolkit_core::engines::tex::{LatexReader, LatexWriter};
use toolkit_core::engines::txt::{TxtReader, TxtWriter};
use toolkit_core::engines::{
    CancellationToken, ConversionContext, ConversionOptions, ConverterRegistry, DocumentReader,
    DocumentWriter,
};
use toolkit_core::error::ToolkitError;
use toolkit_core::formats::DocFormat;
use toolkit_core::io::TempJobDir;
use toolkit_core::ir::{
    Block, DocumentIR, DocumentMeta, EmbeddedImage, Inline, ListItem, ListKind, TableAlignment,
    TableBlock, TableCell, TableRow, TextStyle,
};

const PHASE3_FORMATS: [DocFormat; 5] = [
    DocFormat::Txt,
    DocFormat::Md,
    DocFormat::Html,
    DocFormat::Rtf,
    DocFormat::Tex,
];

fn with_ctx<T>(
    job_name: &str,
    f: impl FnOnce(&ConversionContext<'_>) -> T,
) -> T {
    let options = ConversionOptions::default();
    let cancel = CancellationToken::new();
    let staging = TempJobDir::new(job_name).expect("create staging dir");
    let ctx = ConversionContext {
        options: &options,
        cancel: &cancel,
        staging_dir: &staging,
    };
    f(&ctx)
}

fn reader_for(format: DocFormat) -> Box<dyn DocumentReader> {
    match format {
        DocFormat::Txt => Box::new(TxtReader),
        DocFormat::Md => Box::new(MarkdownReader),
        DocFormat::Html => Box::new(HtmlReader),
        DocFormat::Rtf => Box::new(RtfReader),
        DocFormat::Tex => Box::new(LatexReader),
        _ => panic!("unexpected format {format}"),
    }
}

fn writer_for(format: DocFormat) -> Box<dyn DocumentWriter> {
    match format {
        DocFormat::Txt => Box::new(TxtWriter),
        DocFormat::Md => Box::new(MarkdownWriter),
        DocFormat::Html => Box::new(HtmlWriter),
        DocFormat::Rtf => Box::new(RtfWriter),
        DocFormat::Tex => Box::new(LatexWriter),
        _ => panic!("unexpected format {format}"),
    }
}

fn cell(text: &str, is_header: bool) -> TableCell {
    TableCell {
        blocks: vec![Block::Paragraph(vec![Inline::plain(text)])],
        is_header,
        colspan: 1,
        rowspan: 1,
    }
}

fn rich_sample_doc(source_format: DocFormat) -> DocumentIR {
    DocumentIR {
        meta: DocumentMeta {
            title: Some("Phase 3 Report".to_string()),
            author: Some("LocalConvert".to_string()),
            subject: Some("Converter verification".to_string()),
            language: Some("en".to_string()),
            source_format: Some(source_format),
        },
        blocks: vec![
            Block::Heading {
                level: 1,
                inlines: vec![Inline::plain("Quarterly Summary")],
            },
            Block::Paragraph(vec![
                Inline::plain("Unicode check: Café naïve α + β 東京 🚀 "),
                Inline::bold("bold"),
                Inline::plain(" "),
                Inline::italic("italic"),
                Inline::plain(" "),
                Inline::Text {
                    text: "under".to_string(),
                    style: TextStyle {
                        underline: true,
                        ..TextStyle::default()
                    },
                },
                Inline::plain(" "),
                Inline::Text {
                    text: "strike".to_string(),
                    style: TextStyle {
                        strikethrough: true,
                        ..TextStyle::default()
                    },
                },
                Inline::plain(" "),
                Inline::Code("let x = 1;".to_string()),
                Inline::plain(" "),
                Inline::Link {
                    text: vec![Inline::plain("Docs")],
                    url: "https://example.org/docs".to_string(),
                    title: None,
                },
                Inline::plain(" "),
                Inline::MathInline("E = mc^2".to_string()),
            ]),
            Block::Heading {
                level: 2,
                inlines: vec![Inline::plain("Action Items")],
            },
            Block::List {
                kind: ListKind::Unordered,
                items: vec![
                    ListItem {
                        blocks: vec![
                            Block::Paragraph(vec![Inline::plain("Parent item")]),
                            Block::List {
                                kind: ListKind::Ordered { start: 1 },
                                items: vec![
                                    ListItem::from_inlines(vec![Inline::plain("Nested first")]),
                                    ListItem::from_inlines(vec![Inline::plain("Nested second")]),
                                ],
                            },
                        ],
                    },
                    ListItem::from_inlines(vec![Inline::plain("Top sibling")]),
                ],
            },
            Block::Table(TableBlock {
                headers: vec![TableRow {
                    cells: vec![cell("Metric", true), cell("Value", true)],
                }],
                rows: vec![
                    TableRow {
                        cells: vec![cell("Revenue", false), cell("42", false)],
                    },
                    TableRow {
                        cells: vec![cell("Growth", false), cell("15%", false)],
                    },
                ],
                alignments: vec![TableAlignment::Left, TableAlignment::Right],
            }),
            Block::CodeBlock {
                language: Some("rust".to_string()),
                code: "fn greet() {\n    println!(\"100% offline <ok> & $safe\");\n}".to_string(),
            },
            Block::MathBlock {
                latex: "\\int_0^1 x^2 \\, dx = \\frac{1}{3}".to_string(),
            },
            Block::BlockQuote(vec![Block::Paragraph(vec![Inline::plain(
                "Privacy stays on-device.",
            )])]),
            Block::HorizontalRule,
        ],
    }
}

fn has_heading(doc: &DocumentIR, needle: &str) -> bool {
    doc.blocks.iter().any(|b| match b {
        Block::Heading { inlines, .. } => {
            toolkit_core::ir::inlines_plain_text(inlines).contains(needle)
        }
        _ => false,
    })
}

fn has_nested_list(doc: &DocumentIR) -> bool {
    doc.blocks.iter().any(|b| match b {
        Block::List { items, .. } => items.iter().any(|item| {
            item.blocks
                .iter()
                .any(|inner| matches!(inner, Block::List { .. }))
        }),
        _ => false,
    })
}

fn has_table_cell(doc: &DocumentIR, needle: &str) -> bool {
    doc.blocks.iter().any(|b| match b {
        Block::Table(table) => table.headers.iter().chain(table.rows.iter()).any(|row| {
            row.cells.iter().any(|c| {
                c.blocks
                    .iter()
                    .any(|cb| cb.plain_text().contains(needle))
            })
        }),
        _ => false,
    })
}

fn has_code_block(doc: &DocumentIR, needle: &str) -> bool {
    doc.blocks.iter().any(|b| match b {
        Block::CodeBlock { code, .. } => code.contains(needle),
        _ => false,
    })
}

fn has_math(doc: &DocumentIR, needle: &str) -> bool {
    doc.plain_text().contains(needle)
}

#[test]
fn txt_reader_decodes_encodings_and_normalizes_crlf() {
    with_ctx("txt-encodings", |ctx| {
        let sample = "Heading One\r\n===========\r\n\r\nCafé naïve\r\n\r\n- Alpha\r\n  1. Beta\r\n";

        // UTF-8 BOM
        let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
        utf8_bom.extend_from_slice(sample.as_bytes());
        let doc_utf8 = TxtReader
            .read(&mut Cursor::new(utf8_bom), ctx)
            .expect("read utf8 bom");
        assert!(has_heading(&doc_utf8, "Heading One"));
        assert!(doc_utf8.plain_text().contains("Café naïve"));
        assert!(has_nested_list(&doc_utf8));

        // UTF-16LE BOM
        let mut utf16le = vec![0xFF, 0xFE];
        for unit in sample.encode_utf16() {
            utf16le.extend_from_slice(&unit.to_le_bytes());
        }
        let doc_le = TxtReader
            .read(&mut Cursor::new(utf16le), ctx)
            .expect("read utf16le");
        assert!(doc_le.plain_text().contains("Café naïve"));
        assert!(has_nested_list(&doc_le));

        // UTF-16BE BOM
        let mut utf16be = vec![0xFE, 0xFF];
        for unit in sample.encode_utf16() {
            utf16be.extend_from_slice(&unit.to_be_bytes());
        }
        let doc_be = TxtReader
            .read(&mut Cursor::new(utf16be), ctx)
            .expect("read utf16be");
        assert!(doc_be.plain_text().contains("Café naïve"));

        // Windows-1252 fallback (0xE9 = é, 0x93/0x94 = smart quotes)
        let cp1252: Vec<u8> = b"Caf\xe9 \x93quoted\x94".to_vec();
        let doc_cp = TxtReader
            .read(&mut Cursor::new(cp1252), ctx)
            .expect("read cp1252");
        assert_eq!(doc_cp.plain_text(), "Café \u{201C}quoted\u{201D}");
    });
}

#[test]
fn md_and_html_preserve_data_uri_images_and_strip_noise() {
    with_ctx("md-html-img", |ctx| {
        let png_bytes = vec![137u8, 80, 78, 71, 13, 10, 26, 10, 1, 2, 3, 4];
        let doc = DocumentIR {
            meta: DocumentMeta {
                title: Some("Image Doc".to_string()),
                ..DocumentMeta::default()
            },
            blocks: vec![Block::Image(EmbeddedImage {
                id: "logo".to_string(),
                mime_type: "image/png".to_string(),
                filename: Some("logo.png".to_string()),
                data: png_bytes.clone(),
                alt: "Sample Logo".to_string(),
                width_pt: None,
                height_pt: None,
            })],
        };

        let registry = ConverterRegistry::with_builtin_engines();
        let mut md_bytes = Vec::new();
        MarkdownWriter
            .write(&doc, &mut md_bytes, ctx)
            .expect("write md");
        let md_str = String::from_utf8(md_bytes.clone()).expect("utf8 md");
        assert!(md_str.contains("data:image/png;base64,"));

        let mut html_bytes = Vec::new();
        registry
            .convert(
                DocFormat::Md,
                DocFormat::Html,
                &mut Cursor::new(&md_bytes),
                &mut html_bytes,
                ctx,
            )
            .expect("md -> html");
        let html_str = String::from_utf8(html_bytes.clone()).expect("utf8 html");
        assert!(html_str.contains("data:image/png;base64,"));

        let parsed_html = HtmlReader
            .read(&mut Cursor::new(&html_bytes), ctx)
            .expect("read html");
        let found_img = parsed_html.blocks.iter().find_map(|b| match b {
            Block::Image(img) => Some(img),
            _ => None,
        });
        let img = found_img.expect("embedded image preserved");
        assert_eq!(img.data, png_bytes);
        assert_eq!(img.alt, "Sample Logo");

        // HTML -> MD preserves embedded bytes too.
        let mut roundtrip_md = Vec::new();
        registry
            .convert(
                DocFormat::Html,
                DocFormat::Md,
                &mut Cursor::new(&html_bytes),
                &mut roundtrip_md,
                ctx,
            )
            .expect("html -> md");
        let parsed_md = MarkdownReader
            .read(&mut Cursor::new(&roundtrip_md), ctx)
            .expect("read roundtrip md");
        let md_img = parsed_md
            .blocks
            .iter()
            .find_map(|b| match b {
                Block::Image(img) => Some(img),
                _ => None,
            })
            .expect("image preserved in html -> md");
        assert_eq!(md_img.data, png_bytes);

        // Strip <script> and <style> noise and parse bare HTML fragment.
        let fragment = b"<h1>Fragment</h1><style>body{color:red}</style><script>alert(1)</script><p>Clean <strong>text</strong>.</p>";
        let parsed_frag = HtmlReader
            .read(&mut Cursor::new(fragment), ctx)
            .expect("read fragment");
        let plain = parsed_frag.plain_text();
        assert!(plain.contains("Fragment"));
        assert!(plain.contains("Clean text."));
        assert!(!plain.contains("alert(1)"));
        assert!(!plain.contains("color:red"));
    });
}

#[test]
fn rtf_rejects_invalid_header_and_skips_ignorable_groups() {
    with_ctx("rtf-checks", |ctx| {
        let err = RtfReader
            .read(&mut Cursor::new(b"not an rtf document"), ctx)
            .expect_err("invalid rtf must fail");
        assert!(matches!(
            err,
            ToolkitError::MalformedDocument {
                format: DocFormat::Rtf,
                ..
            }
        ));

        let rtf = br#"{\rtf1\ansi\ansicpg1252\uc1
{\*\generator FakeGenerator 1.0;}
{\*\themedata 01020304}
{\info{\title Secret Report}{\author Alice}}
\pard\outlinelevel0\b\fs40 Hello RTF\par
\pard\fs24 Caf\'e9 \u-279?\u8212? \u55357?\u56960? ok\par
}"#;
        let doc = RtfReader
            .read(&mut Cursor::new(rtf.as_slice()), ctx)
            .expect("parse valid rtf");
        assert_eq!(doc.meta.title.as_deref(), Some("Secret Report"));
        assert_eq!(doc.meta.author.as_deref(), Some("Alice"));
        assert!(has_heading(&doc, "Hello RTF"));
        let plain = doc.plain_text();
        assert!(!plain.contains("FakeGenerator"));
        assert!(!plain.contains("01020304"));
        assert!(plain.contains("Café"));
        assert!(plain.contains("🚀"));
    });
}

#[test]
fn latex_escapes_and_roundtrips_all_special_characters() {
    with_ctx("latex-specials", |ctx| {
        let specials = "100% $5 & foo_bar #1 {braces} ~tilde^caret \\slash";
        let doc = DocumentIR {
            meta: DocumentMeta {
                title: Some("Specials & Escaping".to_string()),
                ..DocumentMeta::default()
            },
            blocks: vec![
                Block::Heading {
                    level: 1,
                    inlines: vec![Inline::plain("Escaping")],
                },
                Block::Paragraph(vec![Inline::plain(specials)]),
                Block::CodeBlock {
                    language: Some("python".to_string()),
                    code: "x = 100 % 3 # comment stays intact".to_string(),
                },
            ],
        };

        let mut tex_bytes = Vec::new();
        LatexWriter
            .write(&doc, &mut tex_bytes, ctx)
            .expect("write tex");
        let tex_str = String::from_utf8(tex_bytes.clone()).expect("utf8 tex");
        assert!(tex_str.contains("\\%"));
        assert!(tex_str.contains("\\$"));
        assert!(tex_str.contains("\\&"));
        assert!(tex_str.contains("\\_"));
        assert!(tex_str.contains("\\#"));
        assert!(tex_str.contains("\\{braces\\}"));
        assert!(tex_str.contains("\\textasciitilde{}"));
        assert!(tex_str.contains("\\textasciicircum{}"));
        assert!(tex_str.contains("\\textbackslash{}"));

        let reparsed = LatexReader
            .read(&mut Cursor::new(&tex_bytes), ctx)
            .expect("read tex");
        assert_eq!(reparsed.meta.title.as_deref(), Some("Specials & Escaping"));
        assert!(reparsed.plain_text().contains(specials));
        assert!(has_code_block(&reparsed, "# comment stays intact"));
    });
}

#[test]
fn registry_converts_all_20_phase3_pairs_and_preserves_structure() {
    let registry = ConverterRegistry::with_builtin_engines();

    for &src in &PHASE3_FORMATS {
        assert!(!registry.can_convert(src, src));
        for &dst in &PHASE3_FORMATS {
            if src == dst {
                continue;
            }
            assert!(
                registry.can_convert(src, dst),
                "expected registry to support {src} -> {dst}"
            );
        }
    }

    with_ctx("all-20-pairs", |ctx| {
        let base_doc = rich_sample_doc(DocFormat::Md);
        let mut source_payloads: Vec<(DocFormat, Vec<u8>)> = Vec::new();
        for &fmt in &PHASE3_FORMATS {
            let mut bytes = Vec::new();
            writer_for(fmt)
                .write(&base_doc, &mut bytes, ctx)
                .unwrap_or_else(|e| panic!("failed to write seed {fmt}: {e}"));
            assert!(!bytes.is_empty(), "empty seed output for {fmt}");
            source_payloads.push((fmt, bytes));
        }

        let mut pair_count = 0usize;
        for (src, src_bytes) in &source_payloads {
            for &dst in &PHASE3_FORMATS {
                if *src == dst {
                    continue;
                }
                pair_count += 1;
                let mut out = Vec::new();
                registry
                    .convert(*src, dst, &mut Cursor::new(src_bytes), &mut out, ctx)
                    .unwrap_or_else(|e| panic!("conversion {src} -> {dst} failed: {e}"));
                assert!(!out.is_empty(), "{src} -> {dst} produced empty output");

                let reparsed = reader_for(dst)
                    .read(&mut Cursor::new(&out), ctx)
                    .unwrap_or_else(|e| panic!("failed to reparse {dst} from {src}->{dst}: {e}"));
                let plain = reparsed.plain_text();

                // Content survival assertions across all 20 pairs (including lossy TXT).
                assert!(
                    plain.contains("Quarterly Summary"),
                    "{src} -> {dst} lost heading text: {plain}"
                );
                assert!(
                    plain.contains("Café naïve α + β 東京 🚀"),
                    "{src} -> {dst} lost unicode text: {plain}"
                );
                assert!(
                    plain.contains("Parent item") && plain.contains("Nested first"),
                    "{src} -> {dst} lost list content: {plain}"
                );
                assert!(
                    plain.contains("Revenue") && plain.contains("15%"),
                    "{src} -> {dst} lost table values: {plain}"
                );
                assert!(
                    plain.contains("100% offline"),
                    "{src} -> {dst} lost code block content: {plain}"
                );
                assert!(
                    has_math(&reparsed, "E = mc^2") && has_math(&reparsed, "\\frac{1}{3}"),
                    "{src} -> {dst} lost math expressions: {plain}"
                );

                // Rich-format structural assertions whenever neither endpoint is plain TXT.
                if *src != DocFormat::Txt && dst != DocFormat::Txt {
                    assert!(
                        has_heading(&reparsed, "Quarterly Summary"),
                        "{src} -> {dst} lost Heading block"
                    );
                    assert!(
                        has_nested_list(&reparsed),
                        "{src} -> {dst} lost nested list structure"
                    );
                    assert!(
                        has_table_cell(&reparsed, "Revenue"),
                        "{src} -> {dst} lost Table block"
                    );
                    assert!(
                        has_code_block(&reparsed, "100% offline"),
                        "{src} -> {dst} lost CodeBlock structure"
                    );
                }
            }
        }
        assert_eq!(pair_count, 20);
    });
}

#[test]
fn cancellation_stops_phase3_conversion_promptly() {
    let registry = ConverterRegistry::with_builtin_engines();
    let options = ConversionOptions::default();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let staging = TempJobDir::new("phase3-cancel").expect("staging dir");
    let ctx = ConversionContext {
        options: &options,
        cancel: &cancel,
        staging_dir: &staging,
    };

    for &src in &PHASE3_FORMATS {
        let target = if src == DocFormat::Txt {
            DocFormat::Md
        } else {
            DocFormat::Txt
        };
        let mut out = Vec::new();
        let err = registry
            .convert(
                src,
                target,
                &mut Cursor::new(b"test"),
                &mut out,
                &ctx,
            )
            .expect_err("canceled conversion must return Canceled");
        assert!(matches!(err, ToolkitError::Canceled));
        assert!(out.is_empty());
    }
}
