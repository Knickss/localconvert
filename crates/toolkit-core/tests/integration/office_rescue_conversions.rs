use std::io::{Cursor, Write};

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use toolkit_core::engines::docx::{DocxReader, DocxWriter};
use toolkit_core::engines::html::HtmlReader;
use toolkit_core::engines::md::MarkdownReader;
use toolkit_core::engines::odt::{OdtReader, OdtWriter};
use toolkit_core::engines::pages::{extract_quicklook_preview_pdf, PagesReader};
use toolkit_core::engines::rtf::RtfReader;
use toolkit_core::engines::tex::LatexReader;
use toolkit_core::engines::txt::TxtReader;
use toolkit_core::engines::{
    CancellationToken, ConversionContext, ConversionOptions, ConverterRegistry, DocumentReader,
    DocumentWriter,
};
use toolkit_core::error::ToolkitError;
use toolkit_core::formats::{detect_format_from_bytes, DocFormat};
use toolkit_core::io::TempJobDir;
use toolkit_core::ir::{
    Block, DocumentIR, DocumentMeta, EmbeddedImage, Inline, ListItem, ListKind, TableAlignment,
    TableBlock, TableCell, TableRow, TextStyle,
};

const NON_PDF_TWO_WAY: [DocFormat; 7] = [
    DocFormat::Txt,
    DocFormat::Md,
    DocFormat::Html,
    DocFormat::Rtf,
    DocFormat::Tex,
    DocFormat::Docx,
    DocFormat::Odt,
];

const OFFICE_AND_RESCUE_SOURCES: [DocFormat; 6] = [
    DocFormat::Docx,
    DocFormat::Odt,
    DocFormat::Docm,
    DocFormat::Dotx,
    DocFormat::Doc,
    DocFormat::Pages,
];

const SAMPLE_PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, // signature
    0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R', // IHDR length + type
    0x00, 0x00, 0x00, 0x40, // width = 64
    0x00, 0x00, 0x00, 0x20, // height = 32
    0x08, 0x06, 0x00, 0x00, 0x00, // RGBA
    0x00, 0x00, 0x00, 0x00, // dummy CRC
];

fn with_ctx<T>(job_name: &str, f: impl FnOnce(&ConversionContext<'_>) -> T) -> T {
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
        DocFormat::Docx => Box::new(DocxReader),
        DocFormat::Odt => Box::new(OdtReader),
        _ => panic!("unexpected format {format}"),
    }
}

fn writer_for(format: DocFormat) -> Box<dyn DocumentWriter> {
    match format {
        DocFormat::Docx => Box::new(DocxWriter),
        DocFormat::Odt => Box::new(OdtWriter),
        _ => panic!("unexpected writer format {format}"),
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

fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, data) in entries {
            writer.start_file(*name, opts).expect("start zip entry");
            writer.write_all(data).expect("write zip entry");
        }
        writer.finish().expect("finish zip");
    }
    cursor.into_inner()
}

fn rich_office_doc(source_format: DocFormat) -> DocumentIR {
    DocumentIR {
        meta: DocumentMeta {
            title: Some("Phase 4 Report".to_string()),
            author: Some("LocalConvert".to_string()),
            subject: Some("Office & Rescue".to_string()),
            language: Some("en".to_string()),
            source_format: Some(source_format),
        },
        blocks: vec![
            Block::Heading {
                level: 1,
                inlines: vec![Inline::plain("Quarterly Summary")],
            },
            Block::Heading {
                level: 2,
                inlines: vec![Inline::plain("Formatting & Specials")],
            },
            Block::Paragraph(vec![
                Inline::plain("Unicode: Café naïve α + β 東京 🚀 & < > \" ' "),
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
                Inline::Text {
                    text: "sup".to_string(),
                    style: TextStyle {
                        superscript: true,
                        ..TextStyle::default()
                    },
                },
                Inline::plain(" "),
                Inline::Text {
                    text: "sub".to_string(),
                    style: TextStyle {
                        subscript: true,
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
                Inline::LineBreak,
                Inline::plain("Second line"),
            ]),
            Block::Heading {
                level: 6,
                inlines: vec![Inline::plain("Deep Heading")],
            },
            Block::List {
                kind: ListKind::Unordered,
                items: vec![
                    ListItem {
                        blocks: vec![
                            Block::Paragraph(vec![Inline::plain("Parent item")]),
                            Block::List {
                                kind: ListKind::Ordered { start: 3 },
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
                    cells: vec![cell("Metric", true), cell("Value", true), cell("Notes", true)],
                }],
                rows: vec![
                    TableRow {
                        cells: vec![
                            TableCell {
                                blocks: vec![Block::Paragraph(vec![Inline::plain("Combined")])],
                                is_header: false,
                                colspan: 1,
                                rowspan: 2,
                            },
                            TableCell {
                                blocks: vec![Block::Paragraph(vec![Inline::plain("Revenue")])],
                                is_header: false,
                                colspan: 2,
                                rowspan: 1,
                            },
                        ],
                    },
                    TableRow {
                        cells: vec![cell("Growth", false), cell("15%", false)],
                    },
                ],
                alignments: vec![
                    TableAlignment::Left,
                    TableAlignment::Center,
                    TableAlignment::Right,
                ],
            }),
            Block::CodeBlock {
                language: Some("rust".to_string()),
                code: "fn greet() {\n    println!(\"100% offline\");\n}".to_string(),
            },
            Block::MathBlock {
                latex: "\\int_0^1 x^2 \\, dx = \\frac{1}{3}".to_string(),
            },
            Block::BlockQuote(vec![Block::Paragraph(vec![Inline::plain(
                "Privacy stays on-device.",
            )])]),
            Block::HorizontalRule,
            Block::PageBreak,
            Block::Image(EmbeddedImage {
                id: "logo".to_string(),
                mime_type: "image/png".to_string(),
                filename: Some("logo.png".to_string()),
                data: SAMPLE_PNG.to_vec(),
                alt: "Sample Logo".to_string(),
                width_pt: Some(48.0),
                height_pt: Some(24.0),
            }),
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

fn find_first_image(doc: &DocumentIR) -> Option<&EmbeddedImage> {
    doc.blocks.iter().find_map(|b| match b {
        Block::Image(img) => Some(img),
        Block::Paragraph(inlines) => inlines.iter().find_map(|i| match i {
            Inline::Image(img) => Some(img),
            _ => None,
        }),
        _ => None,
    })
}

#[test]
fn docx_and_odt_roundtrip_rich_structure_and_package_rules() {
    let registry = ConverterRegistry::with_builtin_engines();

    with_ctx("docx-odt-rich", |ctx| {
        let base = rich_office_doc(DocFormat::Docx);

        let mut docx_bytes = Vec::new();
        DocxWriter
            .write(&base, &mut docx_bytes, ctx)
            .expect("write docx");
        assert_eq!(
            detect_format_from_bytes(&docx_bytes, Some("report.docx")),
            Some(DocFormat::Docx)
        );

        let mut odt_bytes = Vec::new();
        registry
            .convert(
                DocFormat::Docx,
                DocFormat::Odt,
                &mut Cursor::new(&docx_bytes),
                &mut odt_bytes,
                ctx,
            )
            .expect("docx -> odt");
        assert_eq!(
            detect_format_from_bytes(&odt_bytes, Some("report.odt")),
            Some(DocFormat::Odt)
        );

        // ODF 1.2/1.3 compliance: mimetype MUST be entry 0 and Stored uncompressed.
        {
            let mut zip = ZipArchive::new(Cursor::new(&odt_bytes)).expect("open odt zip");
            let first = zip.by_index(0).expect("first odt entry");
            assert_eq!(first.name(), "mimetype");
            assert_eq!(first.compression(), CompressionMethod::Stored);
            drop(first);
            let mut mime_entry = zip.by_name("mimetype").expect("mimetype entry");
            let mut mime_bytes = Vec::new();
            std::io::Read::read_to_end(&mut mime_entry, &mut mime_bytes).expect("read mimetype");
            assert_eq!(mime_bytes, b"application/vnd.oasis.opendocument.text");
        }

        // Convert back ODT -> DOCX and inspect full structural survival.
        let mut docx_back = Vec::new();
        registry
            .convert(
                DocFormat::Odt,
                DocFormat::Docx,
                &mut Cursor::new(&odt_bytes),
                &mut docx_back,
                ctx,
            )
            .expect("odt -> docx");

        let reparsed = DocxReader
            .read(&mut Cursor::new(&docx_back), ctx)
            .expect("read roundtripped docx");
        assert_eq!(reparsed.meta.title.as_deref(), Some("Phase 4 Report"));
        assert_eq!(reparsed.meta.author.as_deref(), Some("LocalConvert"));
        assert!(has_heading(&reparsed, "Quarterly Summary"));
        assert!(has_heading(&reparsed, "Deep Heading"));
        assert!(has_nested_list(&reparsed));
        assert!(has_table_cell(&reparsed, "Revenue"));
        assert!(has_table_cell(&reparsed, "Growth"));
        assert!(has_code_block(&reparsed, "    println!(\"100% offline\");"));
        assert!(reparsed.blocks.iter().any(|b| matches!(b, Block::BlockQuote(_))));
        assert!(reparsed.blocks.iter().any(|b| matches!(b, Block::HorizontalRule)));
        assert!(reparsed.blocks.iter().any(|b| matches!(b, Block::PageBreak)));
        assert!(reparsed.blocks.iter().any(|b| matches!(b, Block::MathBlock { .. })));

        // Verify nested ordered list start=3 survived DOCX -> ODT -> DOCX.
        let nested_start = reparsed.blocks.iter().find_map(|b| match b {
            Block::List { items, .. } => items.iter().find_map(|item| {
                item.blocks.iter().find_map(|inner| match inner {
                    Block::List {
                        kind: ListKind::Ordered { start },
                        ..
                    } => Some(*start),
                    _ => None,
                })
            }),
            _ => None,
        });
        assert_eq!(nested_start, Some(3));

        // Verify table colspan=2 and rowspan=2 survived roundtrip.
        let table = reparsed
            .blocks
            .iter()
            .find_map(|b| match b {
                Block::Table(t) => Some(t),
                _ => None,
            })
            .expect("table present");
        assert_eq!(table.headers.len(), 1);
        assert_eq!(table.rows[0].cells[0].rowspan, 2);
        assert_eq!(table.rows[0].cells[1].colspan, 2);

        // Verify inline formatting & XML specials survived.
        let plain = reparsed.plain_text();
        assert!(plain.contains("Café naïve α + β 東京 🚀 & < > \" '"));
        assert!(plain.contains("Second line"));
        assert!(plain.contains("E = mc^2"));

        let has_styles = reparsed.blocks.iter().any(|b| match b {
            Block::Paragraph(inlines) => {
                let bold = inlines.iter().any(|i| matches!(i, Inline::Text { style, .. } if style.bold));
                let italic = inlines.iter().any(|i| matches!(i, Inline::Text { style, .. } if style.italic));
                let underline = inlines.iter().any(|i| matches!(i, Inline::Text { style, .. } if style.underline));
                let strike = inlines.iter().any(|i| matches!(i, Inline::Text { style, .. } if style.strikethrough));
                let sup = inlines.iter().any(|i| matches!(i, Inline::Text { style, .. } if style.superscript));
                let sub = inlines.iter().any(|i| matches!(i, Inline::Text { style, .. } if style.subscript));
                let code = inlines.iter().any(|i| matches!(i, Inline::Code(c) if c.contains("let x = 1;")));
                let link = inlines.iter().any(|i| matches!(i, Inline::Link { url, .. } if url == "https://example.org/docs"));
                bold && italic && underline && strike && sup && sub && code && link
            }
            _ => false,
        });
        assert!(has_styles, "inline styles were lost during DOCX <-> ODT roundtrip");

        // Verify embedded PNG bytes survived byte-for-byte.
        let img = find_first_image(&reparsed).expect("embedded image preserved");
        assert_eq!(img.data, SAMPLE_PNG);
        assert_eq!(img.alt, "Sample Logo");
    });
}

#[test]
fn docx_reader_ignores_tracked_deletions_and_deduplicates_alternate_content() {
    let document_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"
            xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006">
  <w:body>
    <w:p>
      <w:r><w:t>Keep </w:t></w:r>
      <w:del><w:r><w:delText>DELETED</w:delText></w:r></w:del>
      <w:ins><w:r><w:t>Inserted</w:t></w:r></w:ins>
    </w:p>
    <mc:AlternateContent>
      <mc:Choice Requires="wps">
        <w:p><w:r><w:t>Modern Choice</w:t></w:r></w:p>
      </mc:Choice>
      <mc:Fallback>
        <w:p><w:r><w:t>Legacy Fallback</w:t></w:r></w:p>
      </mc:Fallback>
    </mc:AlternateContent>
  </w:body>
</w:document>"#;

    let docx = build_zip(&[
        (
            "[Content_Types].xml",
            br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#,
        ),
        ("word/document.xml", document_xml.as_bytes()),
    ]);

    with_ctx("docx-tracked-changes", |ctx| {
        let doc = DocxReader
            .read(&mut Cursor::new(&docx), ctx)
            .expect("read docx");
        let plain = doc.plain_text();
        assert!(plain.contains("Keep Inserted"), "got: {plain}");
        assert!(!plain.contains("DELETED"), "deleted text leaked: {plain}");
        assert!(plain.contains("Modern Choice"), "missing choice: {plain}");
        assert!(!plain.contains("Legacy Fallback"), "fallback duplicated: {plain}");
    });
}

#[test]
fn registry_converts_all_42_two_way_pairs_involving_office_formats() {
    let registry = ConverterRegistry::with_builtin_engines();

    // Confirm all 70 non-PDF pairs are registered and rescue formats are never targets.
    let mut supported_count = 0usize;
    for src in DocFormat::ALL {
        for dst in DocFormat::ALL {
            if src == DocFormat::Pdf || dst == DocFormat::Pdf {
                continue;
            }
            if src == dst || !dst.is_output_supported() {
                assert!(
                    !registry.can_convert(src, dst),
                    "unexpected conversion {src} -> {dst}"
                );
            } else {
                assert!(
                    registry.can_convert(src, dst),
                    "expected conversion {src} -> {dst}"
                );
                supported_count += 1;
            }
        }
    }
    assert_eq!(supported_count, 70);

    with_ctx("all-42-office-pairs", |ctx| {
        let base = rich_office_doc(DocFormat::Docx);
        let mut seed_payloads: Vec<(DocFormat, Vec<u8>)> = Vec::new();
        for &fmt in &NON_PDF_TWO_WAY {
            let mut out = Vec::new();
            match fmt {
                DocFormat::Docx | DocFormat::Odt => {
                    writer_for(fmt).write(&base, &mut out, ctx).expect("write seed");
                }
                other => {
                    let mut seed_docx = Vec::new();
                    DocxWriter
                        .write(&base, &mut seed_docx, ctx)
                        .expect("seed docx");
                    registry
                        .convert(
                            DocFormat::Docx,
                            other,
                            &mut Cursor::new(&seed_docx),
                            &mut out,
                            ctx,
                        )
                        .unwrap_or_else(|e| panic!("seed docx -> {other} failed: {e}"));
                }
            }
            seed_payloads.push((fmt, out));
        }

        let mut pairs = 0usize;
        for (src, src_bytes) in &seed_payloads {
            for &dst in &NON_PDF_TWO_WAY {
                if *src == dst {
                    continue;
                }
                pairs += 1;
                let mut out = Vec::new();
                registry
                    .convert(*src, dst, &mut Cursor::new(src_bytes), &mut out, ctx)
                    .unwrap_or_else(|e| panic!("{src} -> {dst} failed: {e}"));
                assert!(!out.is_empty(), "{src} -> {dst} produced empty output");

                if *src != DocFormat::Docx
                    && *src != DocFormat::Odt
                    && dst != DocFormat::Docx
                    && dst != DocFormat::Odt
                {
                    continue;
                }

                let reparsed = reader_for(dst)
                    .read(&mut Cursor::new(&out), ctx)
                    .unwrap_or_else(|e| panic!("reparse {dst} from {src}->{dst} failed: {e}"));
                let plain = reparsed.plain_text();
                assert!(
                    plain.contains("Quarterly Summary"),
                    "{src} -> {dst} lost heading: {plain}"
                );
                assert!(
                    plain.contains("Café naïve α + β 東京 🚀"),
                    "{src} -> {dst} lost unicode: {plain}"
                );
                assert!(
                    plain.contains("Parent item") && plain.contains("Nested first"),
                    "{src} -> {dst} lost list: {plain}"
                );
                assert!(
                    plain.contains("Revenue") && plain.contains("15%"),
                    "{src} -> {dst} lost table: {plain}"
                );
                assert!(
                    plain.contains("100% offline"),
                    "{src} -> {dst} lost code block: {plain}"
                );
                assert!(
                    plain.contains("E = mc^2") && plain.contains("\\frac{1}{3}"),
                    "{src} -> {dst} lost math: {plain}"
                );
            }
        }
        assert_eq!(pairs, 42);
    });
}

#[test]
fn docm_and_dotx_rescue_strip_macros_and_templates() {
    let registry = ConverterRegistry::with_builtin_engines();

    with_ctx("docm-dotx-rescue", |ctx| {
        let base = rich_office_doc(DocFormat::Docx);
        let mut clean_docx = Vec::new();
        DocxWriter
            .write(&base, &mut clean_docx, ctx)
            .expect("write base docx");

        // Repack as DOCM with vbaProject.bin, vbaData.xml, and macro relationship.
        let mut orig_zip = ZipArchive::new(Cursor::new(&clean_docx)).expect("open base docx");
        let mut docm_buf = Cursor::new(Vec::new());
        let mut dotx_buf = Cursor::new(Vec::new());
        {
            let mut docm_zip = ZipWriter::new(&mut docm_buf);
            let mut dotx_zip = ZipWriter::new(&mut dotx_buf);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

            for i in 0..orig_zip.len() {
                let mut entry = orig_zip.by_index(i).expect("entry");
                let name = entry.name().to_string();
                let mut data = Vec::new();
                std::io::Read::read_to_end(&mut entry, &mut data).expect("read entry");

                if name == "[Content_Types].xml" {
                    let s = String::from_utf8(data.clone()).expect("utf8");
                    let docm_ct = s.replace(
                        "wordprocessingml.document.main+xml",
                        "ms-word.document.macroEnabled.main+xml",
                    );
                    let dotx_ct = s.replace(
                        "wordprocessingml.document.main+xml",
                        "wordprocessingml.template.main+xml",
                    );
                    docm_zip.start_file(&name, opts).unwrap();
                    docm_zip.write_all(docm_ct.as_bytes()).unwrap();
                    dotx_zip.start_file(&name, opts).unwrap();
                    dotx_zip.write_all(dotx_ct.as_bytes()).unwrap();
                } else if name == "word/_rels/document.xml.rels" {
                    let s = String::from_utf8(data.clone()).expect("utf8");
                    let docm_rels = s.replace(
                        "</Relationships>",
                        "<Relationship Id=\"rIdMacro\" Type=\"http://schemas.microsoft.com/office/2006/relationships/vbaProject\" Target=\"vbaProject.bin\"/></Relationships>",
                    );
                    let dotx_rels = s.replace(
                        "</Relationships>",
                        "<Relationship Id=\"rIdTpl\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/attachedTemplate\" Target=\"http://evil.example/tpl.dotm\" TargetMode=\"External\"/></Relationships>",
                    );
                    docm_zip.start_file(&name, opts).unwrap();
                    docm_zip.write_all(docm_rels.as_bytes()).unwrap();
                    dotx_zip.start_file(&name, opts).unwrap();
                    dotx_zip.write_all(dotx_rels.as_bytes()).unwrap();
                } else {
                    docm_zip.start_file(&name, opts).unwrap();
                    docm_zip.write_all(&data).unwrap();
                    dotx_zip.start_file(&name, opts).unwrap();
                    dotx_zip.write_all(&data).unwrap();
                }
            }

            docm_zip.start_file("word/vbaProject.bin", opts).unwrap();
            docm_zip.write_all(b"MALICIOUS_MACRO_BYTES").unwrap();
            docm_zip.start_file("word/vbaData.xml", opts).unwrap();
            docm_zip.write_all(b"<wne:vbaSuppData/>").unwrap();
            docm_zip.finish().unwrap();
            dotx_zip.finish().unwrap();
        }

        let docm_bytes = docm_buf.into_inner();
        let dotx_bytes = dotx_buf.into_inner();
        assert_eq!(
            detect_format_from_bytes(&docm_bytes, Some("macro.docm")),
            Some(DocFormat::Docm)
        );
        assert_eq!(
            detect_format_from_bytes(&dotx_bytes, Some("template.dotx")),
            Some(DocFormat::Dotx)
        );

        // DOCM -> DOCX must strip all macros and classify as clean DOCX.
        let mut rescued_docx = Vec::new();
        registry
            .convert(
                DocFormat::Docm,
                DocFormat::Docx,
                &mut Cursor::new(&docm_bytes),
                &mut rescued_docx,
                ctx,
            )
            .expect("docm -> docx");
        assert_eq!(
            detect_format_from_bytes(&rescued_docx, Some("safe.docx")),
            Some(DocFormat::Docx)
        );
        {
            let mut zip = ZipArchive::new(Cursor::new(&rescued_docx)).expect("open rescued");
            assert!(zip.by_name("word/vbaProject.bin").is_err());
            assert!(zip.by_name("word/vbaData.xml").is_err());
            let mut rels_file = zip.by_name("word/_rels/document.xml.rels").unwrap();
            let mut rels_str = String::new();
            std::io::Read::read_to_string(&mut rels_file, &mut rels_str).unwrap();
            assert!(!rels_str.to_ascii_lowercase().contains("vbaproject"));
            assert!(!rels_str.to_ascii_lowercase().contains("vbadata"));
        }
        let parsed = DocxReader
            .read(&mut Cursor::new(&rescued_docx), ctx)
            .expect("read rescued docx");
        assert!(parsed.plain_text().contains("Quarterly Summary"));
        assert_eq!(find_first_image(&parsed).unwrap().data, SAMPLE_PNG);

        // DOCM -> ODT & MD, DOTX -> DOCX & HTML.
        for (src, bytes, dst) in [
            (DocFormat::Docm, &docm_bytes, DocFormat::Odt),
            (DocFormat::Docm, &docm_bytes, DocFormat::Md),
            (DocFormat::Dotx, &dotx_bytes, DocFormat::Docx),
            (DocFormat::Dotx, &dotx_bytes, DocFormat::Html),
        ] {
            let mut out = Vec::new();
            registry
                .convert(src, dst, &mut Cursor::new(bytes), &mut out, ctx)
                .unwrap_or_else(|e| panic!("{src} -> {dst} failed: {e}"));
            let out_str = String::from_utf8_lossy(&out);
            assert!(!out_str.contains("MALICIOUS_MACRO_BYTES"));
            let reparsed = reader_for(dst)
                .read(&mut Cursor::new(&out), ctx)
                .expect("reparse rescued output");
            assert!(reparsed.plain_text().contains("Quarterly Summary"));
        }
    });
}

fn build_synthetic_doc(encrypted: bool) -> Vec<u8> {
    // Piece 1 (compressed CP1252) at fc = 1536:
    //   "Heading One\r" (istd=1)
    //   "Caf\xe9 \x01\x1Fbold\x0Bline2 \x13 HYPERLINK \"https://example.org\" \x14LinkText\x15\r"
    let p1_bytes: Vec<u8> =
        b"Heading One\rCaf\xe9 \x01\x1Fbold\x0Bline2 \x13 HYPERLINK \"https://example.org\" \x14LinkText\x15\r"
            .to_vec();
    let p1_fc: u32 = 1536; // sector 3 (multiple of 512)

    // Piece 2 (uncompressed UTF-16LE) at fc = 2048:
    //   "Unicode 東京 🚀\rColA\x07ColB\x07\x07\x0CAfterBreak\r"
    let p2_text = "Unicode 東京 🚀\rColA\x07ColB\x07\x07\x0CAfterBreak\r";
    let p2_units: Vec<u16> = p2_text.encode_utf16().collect();
    let p2_bytes: Vec<u8> = p2_units.iter().flat_map(|u| u.to_le_bytes()).collect();
    let p2_fc: u32 = 2048;

    let cp0: u32 = 0;
    let cp1: u32 = p1_bytes.len() as u32;
    let cp2: u32 = cp1 + p2_units.len() as u32;

    // WordDocument stream size = 7 * 512 = 3584 bytes
    //   pages 0..3: FIB (1536 bytes)
    //   page 3 (1536..2048): piece 1 compressed bytes
    //   page 4 (2048..2560): piece 2 UTF-16LE bytes
    //   page 5 (2560..3072): PAPX FKP page (pn = 5)
    //   page 6 (3072..3584): CHPX FKP page (pn = 6)
    let mut word_doc = vec![0u8; 3584];
    word_doc[0..2].copy_from_slice(&0xA5ECu16.to_le_bytes()); // Word 97-2003 FIB
    let flags: u16 = 0x0200 | if encrypted { 0x0100 } else { 0 }; // fWhichTblStm = 1Table
    word_doc[0x000A..0x000C].copy_from_slice(&flags.to_le_bytes());
    word_doc[0x0018..0x001C].copy_from_slice(&p1_fc.to_le_bytes());
    word_doc[0x001C..0x0020].copy_from_slice(&(p2_fc + p2_bytes.len() as u32).to_le_bytes());

    // FibRgW97: csw = 14 (28 bytes)
    word_doc[0x0020..0x0022].copy_from_slice(&14u16.to_le_bytes());
    let lw_pos = 0x0022 + 14 * 2;
    // FibRgLw97: cslw = 22 (88 bytes), ccpText at index 3 (offset +12)
    word_doc[lw_pos..lw_pos + 2].copy_from_slice(&22u16.to_le_bytes());
    let lw_base = lw_pos + 2;
    word_doc[lw_base + 12..lw_base + 16].copy_from_slice(&cp2.to_le_bytes());

    let fc_count_pos = lw_base + 22 * 4;
    // FibRgFcLcb97: 34 pairs minimum (indices 0..=33)
    word_doc[fc_count_pos..fc_count_pos + 2].copy_from_slice(&34u16.to_le_bytes());
    let fc_base = fc_count_pos + 2;

    // Copy text pieces.
    word_doc[p1_fc as usize..p1_fc as usize + p1_bytes.len()].copy_from_slice(&p1_bytes);
    word_doc[p2_fc as usize..p2_fc as usize + p2_bytes.len()].copy_from_slice(&p2_bytes);

    // Build 1Table: [Clx] [PlcBtePapx] [PlcBteChpx]
    let mut table_stream = Vec::new();

    // Clx: 0x01 Prc (cb=2, dummy bytes) + 0x02 Pcdt (PlcPcd with 2 pieces)
    let clx_off = table_stream.len() as u32;
    table_stream.push(0x01);
    table_stream.extend_from_slice(&2u16.to_le_bytes());
    table_stream.extend_from_slice(&[0x00, 0x00]);
    table_stream.push(0x02);
    let plc_pcd_len: u32 = 3 * 4 + 2 * 8;
    table_stream.extend_from_slice(&plc_pcd_len.to_le_bytes());
    table_stream.extend_from_slice(&cp0.to_le_bytes());
    table_stream.extend_from_slice(&cp1.to_le_bytes());
    table_stream.extend_from_slice(&cp2.to_le_bytes());
    // Piece 1 PCD (compressed flag 0x4000_0000, fc * 2)
    let p1_pcd_fc = 0x4000_0000u32 | (p1_fc * 2);
    table_stream.extend_from_slice(&[0, 0]);
    table_stream.extend_from_slice(&p1_pcd_fc.to_le_bytes());
    table_stream.extend_from_slice(&[0, 0]);
    // Piece 2 PCD (uncompressed UTF-16LE)
    table_stream.extend_from_slice(&[0, 0]);
    table_stream.extend_from_slice(&p2_fc.to_le_bytes());
    table_stream.extend_from_slice(&[0, 0]);
    let clx_len = table_stream.len() as u32 - clx_off;

    // PlcBtePapx (1 entry pointing to pn = 5)
    let pap_plc_off = table_stream.len() as u32;
    table_stream.extend_from_slice(&p1_fc.to_le_bytes());
    table_stream.extend_from_slice(&(p2_fc + p2_bytes.len() as u32).to_le_bytes());
    table_stream.extend_from_slice(&5u32.to_le_bytes());
    let pap_plc_len = table_stream.len() as u32 - pap_plc_off;

    // PlcBteChpx (1 entry pointing to pn = 6)
    let chp_plc_off = table_stream.len() as u32;
    table_stream.extend_from_slice(&p1_fc.to_le_bytes());
    table_stream.extend_from_slice(&(p2_fc + p2_bytes.len() as u32).to_le_bytes());
    table_stream.extend_from_slice(&6u32.to_le_bytes());
    let chp_plc_len = table_stream.len() as u32 - chp_plc_off;

    // Write indices 12, 13, 33 in FibRgFcLcb.
    let write_pair = |buf: &mut [u8], idx: usize, fc: u32, lcb: u32| {
        let off = fc_base + idx * 8;
        buf[off..off + 4].copy_from_slice(&fc.to_le_bytes());
        buf[off + 4..off + 8].copy_from_slice(&lcb.to_le_bytes());
    };
    write_pair(&mut word_doc, 12, chp_plc_off, chp_plc_len);
    write_pair(&mut word_doc, 13, pap_plc_off, pap_plc_len);
    write_pair(&mut word_doc, 33, clx_off, clx_len);

    // Populate PAPX FKP page (pn = 5 -> offset 2560):
    // Run 0: Heading 1 (istd=1) over "Heading One\r" (p1_fc .. p1_fc + 12)
    let pap_page = &mut word_doc[2560..3072];
    pap_page[511] = 1; // crun = 1
    pap_page[0..4].copy_from_slice(&p1_fc.to_le_bytes());
    pap_page[4..8].copy_from_slice(&(p1_fc + 12).to_le_bytes());
    pap_page[8] = 40; // b_offset = 40 -> byte pos 80
    pap_page[80] = 2; // cb = 2 -> grpprl len = 3 bytes
    pap_page[81..83].copy_from_slice(&1u16.to_le_bytes()); // istd = 1 (Heading 1)

    // Populate CHPX FKP page (pn = 6 -> offset 3072):
    // Run 0: bold (sprmCFBold 0x0835 = 1) over "bold" inside piece 1
    let bold_fc_start = p1_fc + 19; // "Heading One\rCaf\xe9 \x01\x1F" = 19 bytes
    let bold_fc_end = bold_fc_start + 4;
    let chp_page = &mut word_doc[3072..3584];
    chp_page[511] = 1; // crun = 1
    chp_page[0..4].copy_from_slice(&bold_fc_start.to_le_bytes());
    chp_page[4..8].copy_from_slice(&bold_fc_end.to_le_bytes());
    chp_page[8] = 40; // b_offset = 40 -> byte pos 80
    chp_page[80] = 3; // cb = 3
    chp_page[81..83].copy_from_slice(&0x0835u16.to_le_bytes()); // sprmCFBold
    chp_page[83] = 1; // true

    let mut out = Cursor::new(Vec::new());
    {
        let mut comp = cfb::OpenOptions::new()
            .create_with(&mut out)
            .expect("create cfb");
        comp.create_stream("/WordDocument")
            .unwrap()
            .write_all(&word_doc)
            .unwrap();
        comp.create_stream("/1Table")
            .unwrap()
            .write_all(&table_stream)
            .unwrap();
        comp.flush().unwrap();
    }
    out.into_inner()
}

#[test]
fn doc_piece_table_rescue_and_encrypted_error() {
    let registry = ConverterRegistry::with_builtin_engines();
    let doc_bytes = build_synthetic_doc(false);
    assert_eq!(
        detect_format_from_bytes(&doc_bytes, Some("legacy.doc")),
        Some(DocFormat::Doc)
    );

    with_ctx("doc-rescue", |ctx| {
        for dst in [
            DocFormat::Docx,
            DocFormat::Odt,
            DocFormat::Md,
            DocFormat::Txt,
            DocFormat::Html,
        ] {
            let mut out = Vec::new();
            registry
                .convert(
                    DocFormat::Doc,
                    dst,
                    &mut Cursor::new(&doc_bytes),
                    &mut out,
                    ctx,
                )
                .unwrap_or_else(|e| panic!("DOC -> {dst} failed: {e}"));
            let reparsed = reader_for(dst)
                .read(&mut Cursor::new(&out), ctx)
                .unwrap_or_else(|e| panic!("reparse {dst} from DOC failed: {e}"));
            let plain = reparsed.plain_text();
            assert!(plain.contains("Heading One"), "DOC->{dst} missing heading: {plain}");
            assert!(plain.contains("Café"), "DOC->{dst} missing cp1252 char: {plain}");
            assert!(plain.contains("Unicode 東京 🚀"), "DOC->{dst} missing utf16 piece: {plain}");
            assert!(plain.contains("LinkText"), "DOC->{dst} missing hyperlink text: {plain}");
            assert!(plain.contains("ColA") && plain.contains("ColB"), "DOC->{dst} missing table: {plain}");
            assert!(plain.contains("AfterBreak"), "DOC->{dst} missing text after page break: {plain}");
            assert!(!plain.contains('\x01') && !plain.contains('\x1F'), "DOC->{dst} leaked control bytes");

            if dst == DocFormat::Docx || dst == DocFormat::Odt {
                assert!(has_heading(&reparsed, "Heading One"), "DOC->{dst} lost heading block");
                assert!(has_table_cell(&reparsed, "ColA"), "DOC->{dst} lost table block");
                assert!(reparsed.blocks.iter().any(|b| matches!(b, Block::PageBreak)));
            }
        }

        // Verify bold & hyperlink in direct Docx output.
        let mut docx_out = Vec::new();
        registry
            .convert(
                DocFormat::Doc,
                DocFormat::Docx,
                &mut Cursor::new(&doc_bytes),
                &mut docx_out,
                ctx,
            )
            .unwrap();
        let reparsed = DocxReader.read(&mut Cursor::new(&docx_out), ctx).unwrap();
        let has_bold_and_link = reparsed.blocks.iter().any(|b| match b {
            Block::Paragraph(inlines) => {
                let bold = inlines.iter().any(|i| matches!(i, Inline::Text { text, style } if text == "bold" && style.bold));
                let link = inlines.iter().any(|i| matches!(i, Inline::Link { url, .. } if url == "https://example.org"));
                bold && link
            }
            _ => false,
        });
        assert!(has_bold_and_link, "DOC -> DOCX lost bold or hyperlink");

        // Encrypted .doc must return MalformedDocument mentioning encryption.
        let enc_bytes = build_synthetic_doc(true);
        let mut err_out = Vec::new();
        let err = registry
            .convert(
                DocFormat::Doc,
                DocFormat::Txt,
                &mut Cursor::new(&enc_bytes),
                &mut err_out,
                ctx,
            )
            .expect_err("encrypted doc must fail");
        assert!(matches!(
            err,
            ToolkitError::MalformedDocument { format: DocFormat::Doc, ref reason }
                if reason.to_ascii_lowercase().contains("encrypted")
        ));

        // Corrupt non-OLE2 bytes must return MalformedDocument.
        let bad_err = registry
            .convert(
                DocFormat::Doc,
                DocFormat::Txt,
                &mut Cursor::new(b"not an ole2 file"),
                &mut err_out,
                ctx,
            )
            .expect_err("corrupt doc must fail");
        assert!(matches!(
            bad_err,
            ToolkitError::MalformedDocument {
                format: DocFormat::Doc,
                ..
            }
        ));
    });
}

fn encode_varint(mut val: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (val & 0x7F) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

fn proto_varint(field: u32, val: u64, out: &mut Vec<u8>) {
    encode_varint(u64::from(field) << 3, out);
    encode_varint(val, out);
}

fn proto_bytes(field: u32, bytes: &[u8], out: &mut Vec<u8>) {
    encode_varint((u64::from(field) << 3) | 2, out);
    encode_varint(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

fn build_iwa_packet(archive_id: u64, msg_type: u32, payload: &[u8]) -> Vec<u8> {
    let mut msg_info = Vec::new();
    proto_varint(1, u64::from(msg_type), &mut msg_info);
    proto_varint(3, payload.len() as u64, &mut msg_info);

    let mut archive_info = Vec::new();
    proto_varint(1, archive_id, &mut archive_info);
    proto_bytes(2, &msg_info, &mut archive_info);

    let mut stream = Vec::new();
    encode_varint(archive_info.len() as u64, &mut stream);
    stream.extend_from_slice(&archive_info);
    stream.extend_from_slice(payload);
    stream
}

fn wrap_apple_iwa_snappy(uncompressed: &[u8]) -> Vec<u8> {
    let compressed = snap::raw::Encoder::new()
        .compress_vec(uncompressed)
        .expect("snappy compress");
    let len = compressed.len();
    let mut framed = Vec::with_capacity(4 + len);
    framed.push(0x00); // compressed chunk (Apple CRC-less framing)
    framed.push((len & 0xFF) as u8);
    framed.push(((len >> 8) & 0xFF) as u8);
    framed.push(((len >> 16) & 0xFF) as u8);
    framed.extend_from_slice(&compressed);
    framed
}

#[test]
fn pages_iwa_quicklook_and_legacy_index_xml_rescue() {
    let registry = ConverterRegistry::with_builtin_engines();

    // 1) Modern iWork '13+ .pages package with Document.iwa, Data image, preview.jpg, and Preview.pdf
    let mut doc_archive_payload = Vec::new();
    let mut body_ref = Vec::new();
    proto_varint(1, 42, &mut body_ref);
    proto_bytes(15, &body_ref, &mut doc_archive_payload);

    let mut storage_payload = Vec::new();
    proto_varint(1, 0, &mut storage_payload); // kind = 0 (Body)
    proto_bytes(
        3,
        "Hello from Apple Pages\n• First bullet\n• Second bullet\nCol1\tCol2\nVal1\tVal2\x0CPage Two".as_bytes(),
        &mut storage_payload,
    );

    let mut header_payload = Vec::new();
    proto_varint(1, 1, &mut header_payload); // kind = 1 (Header)
    proto_bytes(3, b"Running Header", &mut header_payload);

    let mut iwa_raw = Vec::new();
    iwa_raw.extend_from_slice(&build_iwa_packet(1, 10000, &doc_archive_payload));
    iwa_raw.extend_from_slice(&build_iwa_packet(99, 2001, &header_payload));
    iwa_raw.extend_from_slice(&build_iwa_packet(42, 2001, &storage_payload));
    let iwa_framed = wrap_apple_iwa_snappy(&iwa_raw);

    let preview_pdf = b"%PDF-1.7\n1 0 obj<<>>endobj\n%%EOF\n";
    let modern_pages = build_zip(&[
        ("Index/Document.iwa", &iwa_framed),
        ("Data/diagram.png", SAMPLE_PNG),
        ("preview.jpg", b"JPEG_THUMBNAIL_SKIP_ME"),
        ("QuickLook/Preview.pdf", preview_pdf),
    ]);
    assert_eq!(
        detect_format_from_bytes(&modern_pages, Some("note.pages")),
        Some(DocFormat::Pages)
    );

    with_ctx("pages-modern", |ctx| {
        let extracted = extract_quicklook_preview_pdf(&mut Cursor::new(&modern_pages), ctx.cancel)
            .expect("extract preview pdf")
            .expect("preview pdf exists");
        assert_eq!(extracted, preview_pdf);

        for dst in [DocFormat::Docx, DocFormat::Odt, DocFormat::Md, DocFormat::Txt] {
            let mut out = Vec::new();
            registry
                .convert(
                    DocFormat::Pages,
                    dst,
                    &mut Cursor::new(&modern_pages),
                    &mut out,
                    ctx,
                )
                .unwrap_or_else(|e| panic!("PAGES -> {dst} failed: {e}"));
            let reparsed = reader_for(dst)
                .read(&mut Cursor::new(&out), ctx)
                .unwrap_or_else(|e| panic!("reparse {dst} from PAGES failed: {e}"));
            let plain = reparsed.plain_text();
            assert!(plain.contains("Hello from Apple Pages"), "PAGES->{dst}: {plain}");
            assert!(plain.contains("First bullet"), "PAGES->{dst}: {plain}");
            assert!(plain.contains("Val2"), "PAGES->{dst}: {plain}");
            assert!(plain.contains("Page Two"), "PAGES->{dst}: {plain}");
            // Body storage (id=42) must precede header storage (id=99).
            let body_idx = plain.find("Hello from Apple Pages").unwrap();
            let hdr_idx = plain.find("Running Header").unwrap();
            assert!(body_idx < hdr_idx);

            if dst == DocFormat::Docx || dst == DocFormat::Odt {
                let img = find_first_image(&reparsed).expect("diagram.png preserved");
                assert_eq!(img.data, SAMPLE_PNG);
                let img_count = reparsed
                    .blocks
                    .iter()
                    .filter(|b| matches!(b, Block::Image(_)))
                    .count();
                assert_eq!(img_count, 1, "thumbnail preview.jpg must be skipped");
            }
        }
    });

    // 2) Legacy iWork '09 index.xml fallback package
    let legacy_xml = r#"<?xml version="1.0"?>
<sl:document xmlns:sl="http://developer.apple.com/namespaces/sl" xmlns:sf="http://developer.apple.com/namespaces/sf">
  <sl:metadata><sf:title><sf:string>Legacy Pages Title</sf:string></sf:title></sl:metadata>
  <sf:text-body>
    <sf:p sf:style="heading-1">Legacy Heading</sf:p>
    <sf:p sf:style="body">Visit <sf:link href="https://apple.example">Apple Guide</sf:link></sf:p>
    <sf:p sf:style="bullet">Legacy bullet</sf:p>
    <sf:grid><sf:row><sf:cell>A1</sf:cell><sf:cell>B1</sf:cell></sf:row></sf:grid>
  </sf:text-body>
</sl:document>"#;
    let legacy_pages = build_zip(&[("index.xml", legacy_xml.as_bytes())]);
    assert_eq!(
        detect_format_from_bytes(&legacy_pages, Some("old.pages")),
        Some(DocFormat::Pages)
    );

    with_ctx("pages-legacy", |ctx| {
        let doc = PagesReader
            .read(&mut Cursor::new(&legacy_pages), ctx)
            .expect("read legacy pages");
        assert!(has_heading(&doc, "Legacy Heading"));
        assert!(has_table_cell(&doc, "A1"));
        assert!(doc.plain_text().contains("Apple Guide"));
        assert!(doc.plain_text().contains("Legacy bullet"));
    });
}

#[test]
fn cancellation_stops_office_and_rescue_conversions() {
    let registry = ConverterRegistry::with_builtin_engines();
    let options = ConversionOptions::default();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let staging = TempJobDir::new("phase4-cancel").expect("staging dir");
    let ctx = ConversionContext {
        options: &options,
        cancel: &cancel,
        staging_dir: &staging,
    };

    for &src in &OFFICE_AND_RESCUE_SOURCES {
        let target = if src == DocFormat::Docx {
            DocFormat::Odt
        } else {
            DocFormat::Docx
        };
        let mut out = Vec::new();
        let err = registry
            .convert(src, target, &mut Cursor::new(b"test"), &mut out, &ctx)
            .expect_err("canceled conversion must fail");
        assert!(matches!(err, ToolkitError::Canceled));
        assert!(out.is_empty());
    }
}
