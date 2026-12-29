use std::io::{Cursor, Write};
use std::sync::Arc;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder};
use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Document, EncryptionState, EncryptionVersion, Object, Permissions, Stream};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use toolkit_core::engines::docx::{DocxReader, DocxWriter};
use toolkit_core::engines::html::{HtmlReader, HtmlWriter};
use toolkit_core::engines::md::{MarkdownReader, MarkdownWriter};
use toolkit_core::engines::odt::{OdtReader, OdtWriter};
use toolkit_core::engines::pdf::{PdfReader, PdfWriter};
use toolkit_core::engines::rtf::{RtfReader, RtfWriter};
use toolkit_core::engines::tex::{LatexReader, LatexWriter};
use toolkit_core::engines::txt::{TxtReader, TxtWriter};
use toolkit_core::engines::{
    CancellationToken, ConversionContext, ConversionOptions, ConverterRegistry, DocumentReader,
    DocumentWriter, PageSize,
};
use toolkit_core::error::ToolkitError;
use toolkit_core::fonts::DefaultFontProvider;
use toolkit_core::formats::{detect_format_from_bytes, CapabilityMatrix, DocFormat};
use toolkit_core::io::TempJobDir;
use toolkit_core::ir::{
    Block, DocumentIR, DocumentMeta, EmbeddedImage, Inline, ListItem, ListKind, TableAlignment,
    TableBlock, TableCell, TableRow, TextStyle,
};

fn with_options<T>(
    job_name: &str,
    options: ConversionOptions,
    f: impl FnOnce(&ConversionContext<'_>) -> T,
) -> T {
    let cancel = CancellationToken::new();
    let staging = TempJobDir::new(job_name).expect("create staging dir");
    let ctx = ConversionContext {
        options: &options,
        cancel: &cancel,
        staging_dir: &staging,
    };
    f(&ctx)
}

fn with_ctx<T>(job_name: &str, f: impl FnOnce(&ConversionContext<'_>) -> T) -> T {
    with_options(job_name, ConversionOptions::default(), f)
}

fn cell(text: &str, is_header: bool) -> TableCell {
    TableCell {
        blocks: vec![Block::Paragraph(vec![Inline::plain(text)])],
        is_header,
        colspan: 1,
        rowspan: 1,
    }
}

fn make_png_bytes(width: u32, height: u32) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((width * height * 3) as usize);
    for y in 0..height {
        for x in 0..width {
            pixels.push((x * 8) as u8);
            pixels.push((y * 12) as u8);
            pixels.push(140);
        }
    }
    let mut out = Cursor::new(Vec::new());
    PngEncoder::new(&mut out)
        .write_image(&pixels, width, height, ColorType::Rgb8.into())
        .expect("encode PNG");
    out.into_inner()
}

fn make_jpeg_bytes(width: u32, height: u32) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((width * height * 3) as usize);
    for y in 0..height {
        for x in 0..width {
            pixels.push(200);
            pixels.push((x * 6) as u8);
            pixels.push((y * 10) as u8);
        }
    }
    let mut out = Cursor::new(Vec::new());
    JpegEncoder::new(&mut out)
        .write_image(&pixels, width, height, ColorType::Rgb8.into())
        .expect("encode JPEG");
    out.into_inner()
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

fn build_rich_ir(source_format: DocFormat, include_images: bool) -> DocumentIR {
    let mut blocks = vec![
        Block::Heading {
            level: 1,
            inlines: vec![Inline::plain("Quarterly Engineering Report")],
        },
        Block::Paragraph(vec![
            Inline::plain("This opening paragraph explains how "),
            Inline::bold("LocalConvert"),
            Inline::plain(" processes sensitive files completely offline with "),
            Inline::italic("zero network access"),
            Inline::plain(", preserving "),
            Inline::Text {
                text: "underlined".to_string(),
                style: TextStyle {
                    underline: true,
                    ..TextStyle::default()
                },
            },
            Inline::plain(" and "),
            Inline::Text {
                text: "struck".to_string(),
                style: TextStyle {
                    strikethrough: true,
                    ..TextStyle::default()
                },
            },
            Inline::plain(" phrases plus inline "),
            Inline::Code("cargo test".to_string()),
            Inline::plain(" commands and "),
            Inline::Link {
                text: vec![Inline::plain("Reference Spec")],
                url: "https://example.org/spec".to_string(),
                title: None,
            },
            Inline::plain(". This extra sentence ensures the paragraph wraps naturally across multiple visual lines inside the rendered PDF output."),
        ]),
        Block::Paragraph(vec![Inline::plain(
            "Second distinct paragraph separated by vertical spacing so paragraph boundaries stay clear during reconstruction.",
        )]),
        Block::Heading {
            level: 2,
            inlines: vec![Inline::plain("Action Checklist")],
        },
        Block::List {
            kind: ListKind::Unordered,
            items: vec![
                ListItem {
                    blocks: vec![
                        Block::Paragraph(vec![Inline::plain("Verify offline fonts")]),
                        Block::List {
                            kind: ListKind::Ordered { start: 1 },
                            items: vec![
                                ListItem::from_inlines(vec![Inline::plain("Check Noto Sans")]),
                                ListItem::from_inlines(vec![Inline::plain("Check DejaVu Mono")]),
                            ],
                        },
                    ],
                },
                ListItem::from_inlines(vec![Inline::plain("Validate PDF output")]),
            ],
        },
        Block::Heading {
            level: 3,
            inlines: vec![Inline::plain("Summary Metrics")],
        },
        Block::Table(TableBlock {
            headers: vec![TableRow {
                cells: vec![cell("Metric", true), cell("Quarter", true), cell("Value", true)],
            }],
            rows: vec![
                TableRow {
                    cells: vec![cell("Latency", false), cell("Q4", false), cell("42ms", false)],
                },
                TableRow {
                    cells: vec![cell("Coverage", false), cell("Q4", false), cell("98%", false)],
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
            code: "fn main() {\n    println!(\"100% offline\");\n}".to_string(),
        },
        Block::PageBreak,
        Block::Heading {
            level: 2,
            inlines: vec![Inline::plain("Page Two Appendix")],
        },
        Block::Paragraph(vec![
            Inline::plain("Unicode check: Café naïve α + β. Math check: "),
            Inline::MathInline("E = mc^2".to_string()),
        ]),
        Block::MathBlock {
            latex: "\\frac{a + b}{c} = \\sum_{i=1}^{n} i^2".to_string(),
        },
    ];

    if include_images {
        blocks.push(Block::Image(EmbeddedImage {
            id: "png_chart".to_string(),
            mime_type: "image/png".to_string(),
            filename: Some("chart.png".to_string()),
            data: make_png_bytes(64, 32),
            alt: "Sample PNG Chart".to_string(),
            width_pt: Some(96.0),
            height_pt: Some(48.0),
        }));
        blocks.push(Block::Image(EmbeddedImage {
            id: "jpg_photo".to_string(),
            mime_type: "image/jpeg".to_string(),
            filename: Some("photo.jpg".to_string()),
            data: make_jpeg_bytes(64, 32),
            alt: "Sample JPEG Photo".to_string(),
            width_pt: Some(96.0),
            height_pt: Some(48.0),
        }));
    }

    DocumentIR {
        meta: DocumentMeta {
            title: Some("Quarterly Engineering Report".to_string()),
            author: Some("LocalConvert".to_string()),
            subject: Some("Phase 5 Verification".to_string()),
            language: Some("en".to_string()),
            source_format: Some(source_format),
        },
        blocks,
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

fn has_table_cell(doc: &DocumentIR, needle: &str) -> bool {
    doc.blocks.iter().any(|b| match b {
        Block::Table(table) => table.headers.iter().chain(table.rows.iter()).any(|row| {
            row.cells
                .iter()
                .any(|c| c.blocks.iter().any(|cb| cb.plain_text().contains(needle)))
        }),
        _ => false,
    })
}

fn has_list_containing(doc: &DocumentIR, needle: &str) -> bool {
    fn search_blocks(blocks: &[Block], needle: &str) -> bool {
        blocks.iter().any(|b| match b {
            Block::List { items, .. } => items.iter().any(|it| {
                it.blocks
                    .iter()
                    .any(|inner| inner.plain_text().contains(needle))
                    || search_blocks(&it.blocks, needle)
            }),
            _ => false,
        })
    }
    search_blocks(&doc.blocks, needle)
}

fn count_images(doc: &DocumentIR) -> usize {
    doc.blocks
        .iter()
        .map(|b| match b {
            Block::Image(_) => 1,
            Block::Paragraph(inlines) => inlines
                .iter()
                .filter(|i| matches!(i, Inline::Image(_)))
                .count(),
            _ => 0,
        })
        .sum()
}

fn assert_valid_pdf_with_fonts_and_text(pdf_bytes: &[u8], min_pages: usize, needle: &str) {
    assert_eq!(detect_format_from_bytes(pdf_bytes, Some("out.pdf")), Some(DocFormat::Pdf));
    let parsed = Document::load_mem(pdf_bytes).expect("parse generated PDF with lopdf");
    let pages = parsed.get_pages();
    assert!(
        pages.len() >= min_pages,
        "expected >= {min_pages} pages, got {}",
        pages.len()
    );
    let has_font = parsed.objects.values().any(|obj| {
        obj.as_dict()
            .ok()
            .and_then(|d| d.get(b"Type").ok())
            .and_then(|t| t.as_name().ok())
            == Some(b"Font".as_slice())
    });
    assert!(has_font, "expected embedded /Font dictionaries in generated PDF");

    with_ctx("verify-pdf-text", |ctx| {
        let reparsed = PdfReader
            .read(&mut Cursor::new(pdf_bytes), ctx)
            .expect("PdfReader must read generated PDF");
        let plain = reparsed.plain_text();
        assert!(
            plain.contains(needle),
            "expected text '{needle}' in extracted PDF text:\n{plain}"
        );
    });
}

fn build_minimal_doc_bytes(text: &str) -> Vec<u8> {
    let para_text = format!("{text}\r");
    let text_bytes = para_text.as_bytes();
    let fc_min: u32 = 1536;
    let fc_mac: u32 = fc_min + text_bytes.len() as u32;
    let cp_mac: u32 = text_bytes.len() as u32;

    let mut word_doc = vec![0u8; 2048];
    word_doc[0..2].copy_from_slice(&0xA5ECu16.to_le_bytes()); // Word 97-2003 FIB
    let flags: u16 = 0x0200; // fWhichTblStm = 1Table
    word_doc[0x000A..0x000C].copy_from_slice(&flags.to_le_bytes());
    word_doc[0x0018..0x001C].copy_from_slice(&fc_min.to_le_bytes());
    word_doc[0x001C..0x0020].copy_from_slice(&fc_mac.to_le_bytes());

    // FibRgW97 (csw = 14)
    word_doc[0x0020..0x0022].copy_from_slice(&14u16.to_le_bytes());
    let lw_pos = 0x0022 + 14 * 2;
    // FibRgLw97 (cslw = 22), ccpText at index 3 (+12)
    word_doc[lw_pos..lw_pos + 2].copy_from_slice(&22u16.to_le_bytes());
    let lw_base = lw_pos + 2;
    word_doc[lw_base + 12..lw_base + 16].copy_from_slice(&cp_mac.to_le_bytes());

    // FibRgFcLcb97 (34 pairs minimum; index 33 = fcClx/lcbClx)
    let fc_count_pos = lw_base + 22 * 4;
    word_doc[fc_count_pos..fc_count_pos + 2].copy_from_slice(&34u16.to_le_bytes());
    let fc_base = fc_count_pos + 2;

    word_doc[fc_min as usize..fc_mac as usize].copy_from_slice(text_bytes);

    // 1Table: Clx with single compressed CP1252 piece
    let mut table_stream = Vec::new();
    table_stream.push(0x02); // Pcdt
    let plc_pcd_len: u32 = 2 * 4 + 8;
    table_stream.extend_from_slice(&plc_pcd_len.to_le_bytes());
    table_stream.extend_from_slice(&0u32.to_le_bytes());
    table_stream.extend_from_slice(&cp_mac.to_le_bytes());
    let pcd_fc = 0x4000_0000u32 | (fc_min * 2);
    table_stream.extend_from_slice(&[0, 0]);
    table_stream.extend_from_slice(&pcd_fc.to_le_bytes());
    table_stream.extend_from_slice(&[0, 0]);
    let clx_len = table_stream.len() as u32;

    word_doc[fc_base + 33 * 8..fc_base + 33 * 8 + 4].copy_from_slice(&0u32.to_le_bytes());
    word_doc[fc_base + 33 * 8 + 4..fc_base + 33 * 8 + 8].copy_from_slice(&clx_len.to_le_bytes());

    let cursor = Cursor::new(Vec::new());
    let mut comp = cfb::CompoundFile::create(cursor).expect("create CFB");
    comp.create_stream("WordDocument")
        .expect("create WordDocument")
        .write_all(&word_doc)
        .expect("write WordDocument");
    comp.create_stream("1Table")
        .expect("create 1Table")
        .write_all(&table_stream)
        .expect("write 1Table");
    comp.into_inner().into_inner()
}

fn build_scanned_image_only_pdf() -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let image_stream = Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 2,
            "Height" => 2,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8,
        },
        vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255],
    );
    let image_id = doc.add_object(image_stream);
    let content = Content {
        operations: vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![
                    200.into(),
                    0.into(),
                    0.into(),
                    100.into(),
                    72.into(),
                    600.into(),
                ],
            ),
            Operation::new("Do", vec![Object::Name(b"Im0".to_vec())]),
            Operation::new("Q", vec![]),
        ],
    };
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
    let resources_id = doc.add_object(dictionary! {
        "XObject" => dictionary! { "Im0" => image_id },
    });
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
        "Resources" => resources_id,
        "Contents" => content_id,
    });
    let pages = dictionary! {
        "Type" => "Pages",
        "Kids" => vec![page_id.into()],
        "Count" => 1,
    };
    doc.objects.insert(pages_id, Object::Dictionary(pages));
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    doc.compress();
    let mut out = Vec::new();
    doc.save_to(&mut out).expect("save scanned PDF");
    out
}

fn build_encrypted_pdf() -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let content = Content {
        operations: vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![72.into(), 720.into()]),
            Operation::new("Tj", vec![Object::string_literal("Confidential")]),
            Operation::new("ET", vec![]),
        ],
    };
    let content_id = doc.add_object(Stream::new(dictionary! {}, content.encode().unwrap()));
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    });
    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font_id },
    });
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        "Resources" => resources_id,
        "Contents" => content_id,
    });
    let pages = dictionary! {
        "Type" => "Pages",
        "Kids" => vec![page_id.into()],
        "Count" => 1,
    };
    doc.objects.insert(pages_id, Object::Dictionary(pages));
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    doc.trailer.set("ID", vec![
        Object::String(b"0123456789abcdef".to_vec(), lopdf::StringFormat::Hexadecimal),
        Object::String(b"0123456789abcdef".to_vec(), lopdf::StringFormat::Hexadecimal),
    ]);

    let state = EncryptionState::try_from(EncryptionVersion::V1 {
        document: &doc,
        owner_password: "owner-password",
        user_password: "user-secret",
        permissions: Permissions::empty(),
    })
    .expect("create V1 encryption state");
    doc.encrypt(&state).expect("encrypt PDF fixture");

    let mut out = Vec::new();
    doc.save_to(&mut out).expect("save encrypted PDF");
    out
}

#[test]
fn bundled_only_font_provider_renders_offline_pdf_with_math_code_and_unicode() {
    let provider = Arc::new(DefaultFontProvider::bundled_only());
    let writer = PdfWriter::with_font_provider(provider);

    with_ctx("bundled-only-pdf", |ctx| {
        let doc = build_rich_ir(DocFormat::Tex, false);
        let mut pdf_bytes = Vec::new();
        writer.write(&doc, &mut pdf_bytes, ctx).expect("write bundled PDF");
        assert_valid_pdf_with_fonts_and_text(&pdf_bytes, 2, "Quarterly Engineering Report");
        assert_valid_pdf_with_fonts_and_text(&pdf_bytes, 2, "Page Two Appendix");
        assert_valid_pdf_with_fonts_and_text(&pdf_bytes, 2, "Café");
    });
}

#[test]
fn all_88_matrix_pairs_are_registered_and_all_11_sources_convert_to_pdf() {
    let registry = ConverterRegistry::with_builtin_engines();
    let matrix = CapabilityMatrix::default();
    assert_eq!(matrix.pairs.len(), 88);

    for pair in &matrix.pairs {
        assert!(
            registry.can_convert(pair.source_format, pair.target_format),
            "missing registered pair {} -> {}",
            pair.source_format,
            pair.target_format
        );
    }
    for fmt in DocFormat::ALL {
        assert!(!registry.can_convert(fmt, fmt));
        for rescue in DocFormat::RESCUE_INPUT_ONLY {
            assert!(!registry.can_convert(fmt, rescue));
        }
    }

    with_ctx("all-sources-to-pdf", |ctx| {
        let rich = build_rich_ir(DocFormat::Docx, false);

        // Two-way non-PDF sources.
        let mut docx_bytes = Vec::new();
        DocxWriter.write(&rich, &mut docx_bytes, ctx).unwrap();
        let mut odt_bytes = Vec::new();
        OdtWriter.write(&rich, &mut odt_bytes, ctx).unwrap();
        let mut md_bytes = Vec::new();
        MarkdownWriter.write(&rich, &mut md_bytes, ctx).unwrap();
        let mut html_bytes = Vec::new();
        HtmlWriter.write(&rich, &mut html_bytes, ctx).unwrap();
        let mut rtf_bytes = Vec::new();
        RtfWriter.write(&rich, &mut rtf_bytes, ctx).unwrap();
        let mut txt_bytes = Vec::new();
        TxtWriter.write(&rich, &mut txt_bytes, ctx).unwrap();
        let mut tex_bytes = Vec::new();
        LatexWriter.write(&rich, &mut tex_bytes, ctx).unwrap();

        for (src, payload) in [
            (DocFormat::Docx, docx_bytes.as_slice()),
            (DocFormat::Odt, odt_bytes.as_slice()),
            (DocFormat::Md, md_bytes.as_slice()),
            (DocFormat::Html, html_bytes.as_slice()),
            (DocFormat::Rtf, rtf_bytes.as_slice()),
            (DocFormat::Txt, txt_bytes.as_slice()),
            (DocFormat::Tex, tex_bytes.as_slice()),
        ] {
            let mut out = Vec::new();
            registry
                .convert(src, DocFormat::Pdf, &mut Cursor::new(payload), &mut out, ctx)
                .unwrap_or_else(|e| panic!("{src} -> PDF failed: {e}"));
            assert_valid_pdf_with_fonts_and_text(&out, 1, "Quarterly Engineering Report");
        }

        // DOCM & DOTX rescue archives (with dummy vbaProject.bin macro payload).
        let docm_bytes = build_zip(&[
            (
                "[Content_Types].xml",
                br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.ms-word.document.macroEnabled.main+xml"/></Types>"#,
            ),
            (
                "word/document.xml",
                br#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Macro Free Rescue PDF</w:t></w:r></w:p></w:body></w:document>"#,
            ),
            ("word/vbaProject.bin", b"ignored-macros"),
        ]);
        let mut docm_pdf = Vec::new();
        registry
            .convert(
                DocFormat::Docm,
                DocFormat::Pdf,
                &mut Cursor::new(&docm_bytes),
                &mut docm_pdf,
                ctx,
            )
            .expect("DOCM -> PDF");
        assert_valid_pdf_with_fonts_and_text(&docm_pdf, 1, "Macro Free Rescue PDF");

        let dotx_bytes = build_zip(&[
            (
                "[Content_Types].xml",
                br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.template.main+xml"/></Types>"#,
            ),
            (
                "word/document.xml",
                br#"<?xml version="1.0"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>Template Rescue PDF</w:t></w:r></w:p></w:body></w:document>"#,
            ),
        ]);
        let mut dotx_pdf = Vec::new();
        registry
            .convert(
                DocFormat::Dotx,
                DocFormat::Pdf,
                &mut Cursor::new(&dotx_bytes),
                &mut dotx_pdf,
                ctx,
            )
            .expect("DOTX -> PDF");
        assert_valid_pdf_with_fonts_and_text(&dotx_pdf, 1, "Template Rescue PDF");

        // Legacy OLE2 .doc -> PDF rescue.
        let doc_bytes = build_minimal_doc_bytes("Legacy Binary Rescue PDF");
        assert_eq!(
            detect_format_from_bytes(&doc_bytes, Some("legacy.doc")),
            Some(DocFormat::Doc)
        );
        let mut doc_pdf = Vec::new();
        registry
            .convert(
                DocFormat::Doc,
                DocFormat::Pdf,
                &mut Cursor::new(&doc_bytes),
                &mut doc_pdf,
                ctx,
            )
            .expect("DOC -> PDF");
        assert_valid_pdf_with_fonts_and_text(&doc_pdf, 1, "Legacy Binary Rescue PDF");

        // PAGES -> PDF fast path (with QuickLook/Preview.pdf) returns exact embedded PDF bytes.
        let mut fast_pdf_seed = Vec::new();
        PdfWriter::default()
            .write(&rich, &mut fast_pdf_seed, ctx)
            .expect("seed preview pdf");
        let pages_with_preview = build_zip(&[("QuickLook/Preview.pdf", &fast_pdf_seed)]);
        let mut pages_fast_out = Vec::new();
        registry
            .convert(
                DocFormat::Pages,
                DocFormat::Pdf,
                &mut Cursor::new(&pages_with_preview),
                &mut pages_fast_out,
                ctx,
            )
            .expect("PAGES -> PDF fast path");
        assert_eq!(pages_fast_out, fast_pdf_seed);

        // PAGES -> PDF fallback (legacy index.xml, no QuickLook/Preview.pdf) uses Typst.
        let legacy_xml = br#"<?xml version="1.0"?>
<sl:document xmlns:sl="http://developer.apple.com/namespaces/sl" xmlns:sf="http://developer.apple.com/namespaces/sf">
  <sf:text-body><sf:p sf:style="heading-1">Pages Fallback Heading</sf:p><sf:p sf:style="body">Rendered via Typst fallback.</sf:p></sf:text-body>
</sl:document>"#;
        let pages_no_preview = build_zip(&[("index.xml", legacy_xml)]);
        let mut pages_fallback_out = Vec::new();
        registry
            .convert(
                DocFormat::Pages,
                DocFormat::Pdf,
                &mut Cursor::new(&pages_no_preview),
                &mut pages_fallback_out,
                ctx,
            )
            .expect("PAGES -> PDF fallback");
        assert_valid_pdf_with_fonts_and_text(&pages_fallback_out, 1, "Pages Fallback Heading");
    });
}

#[test]
fn pdf_page_size_and_margin_options_apply_accurately() {
    let doc = DocumentIR {
        meta: DocumentMeta::default(),
        blocks: vec![Block::Paragraph(vec![Inline::plain(
            "Page dimension verification.",
        )])],
    };

    let mut a4_bytes = Vec::new();
    with_options(
        "page-size-a4",
        ConversionOptions {
            page_size: PageSize::A4,
            margin_pt: 36.0,
        },
        |ctx| PdfWriter::default().write(&doc, &mut a4_bytes, ctx).unwrap(),
    );

    let mut letter_bytes = Vec::new();
    with_options(
        "page-size-letter",
        ConversionOptions {
            page_size: PageSize::Letter,
            margin_pt: 72.0,
        },
        |ctx| PdfWriter::default().write(&doc, &mut letter_bytes, ctx).unwrap(),
    );

    let a4 = Document::load_mem(&a4_bytes).unwrap();
    let letter = Document::load_mem(&letter_bytes).unwrap();

    let a4_box = media_box(&a4);
    let letter_box = media_box(&letter);

    assert!((a4_box.0 - 595.28).abs() < 2.0, "A4 width: {}", a4_box.0);
    assert!((a4_box.1 - 841.89).abs() < 2.0, "A4 height: {}", a4_box.1);
    assert!((letter_box.0 - 612.0).abs() < 2.0, "Letter width: {}", letter_box.0);
    assert!((letter_box.1 - 792.0).abs() < 2.0, "Letter height: {}", letter_box.1);
}

fn media_box(doc: &Document) -> (f32, f32) {
    let &page_id = doc.get_pages().values().next().expect("at least one page");
    let dict = doc.get_dictionary(page_id).unwrap();
    let arr = dict.get(b"MediaBox").unwrap().as_array().unwrap();
    let to_f32 = |obj: &Object| match obj {
        Object::Real(v) => *v as f32,
        Object::Integer(v) => *v as f32,
        _ => 0.0,
    };
    (to_f32(&arr[2]) - to_f32(&arr[0]), to_f32(&arr[3]) - to_f32(&arr[1]))
}

#[test]
fn pdf_to_editable_formats_reconstructs_structure_and_images() {
    let registry = ConverterRegistry::with_builtin_engines();

    with_ctx("pdf-to-editable", |ctx| {
        let source = build_rich_ir(DocFormat::Docx, true);
        let mut pdf_bytes = Vec::new();
        PdfWriter::default()
            .write(&source, &mut pdf_bytes, ctx)
            .expect("generate rich multi-page PDF");

        // Verify direct PDF -> DocumentIR structure.
        let ir = PdfReader
            .read(&mut Cursor::new(&pdf_bytes), ctx)
            .expect("PdfReader read rich PDF");
        assert!(has_heading(&ir, "Quarterly Engineering Report"), "missing H1");
        assert!(has_heading(&ir, "Action Checklist"), "missing H2");
        assert!(has_heading(&ir, "Summary Metrics"), "missing H3");
        assert!(has_list_containing(&ir, "Verify offline fonts"), "missing bullet list");
        assert!(has_list_containing(&ir, "Check Noto Sans"), "missing nested ordered item");
        assert!(has_table_cell(&ir, "Latency"), "missing table header/cell Latency");
        assert!(has_table_cell(&ir, "42ms"), "missing table cell 42ms");
        assert!(ir.plain_text().contains("100% offline"), "missing code block text");
        assert!(
            ir.blocks
                .iter()
                .any(|b| matches!(b, Block::PageBreak)),
            "missing PageBreak between pages"
        );
        assert!(
            count_images(&ir) >= 2,
            "expected PNG and JPEG images extracted from PDF, got {}",
            count_images(&ir)
        );

        let targets: [(DocFormat, Box<dyn DocumentReader>); 7] = [
            (DocFormat::Docx, Box::new(DocxReader)),
            (DocFormat::Odt, Box::new(OdtReader)),
            (DocFormat::Md, Box::new(MarkdownReader)),
            (DocFormat::Html, Box::new(HtmlReader)),
            (DocFormat::Rtf, Box::new(RtfReader)),
            (DocFormat::Txt, Box::new(TxtReader)),
            (DocFormat::Tex, Box::new(LatexReader)),
        ];

        for (dst, reader) in targets {
            let mut out = Vec::new();
            registry
                .convert(
                    DocFormat::Pdf,
                    dst,
                    &mut Cursor::new(&pdf_bytes),
                    &mut out,
                    ctx,
                )
                .unwrap_or_else(|e| panic!("PDF -> {dst} failed: {e}"));
            let reparsed = reader
                .read(&mut Cursor::new(&out), ctx)
                .unwrap_or_else(|e| panic!("reparse {dst} from PDF failed: {e}"));
            let plain = reparsed.plain_text();
            assert!(
                plain.contains("Quarterly Engineering Report"),
                "PDF -> {dst} lost title: {plain}"
            );
            assert!(
                plain.contains("Second distinct paragraph"),
                "PDF -> {dst} lost paragraph: {plain}"
            );
            assert!(
                plain.contains("Verify offline fonts"),
                "PDF -> {dst} lost list item: {plain}"
            );
            assert!(
                plain.contains("42ms"),
                "PDF -> {dst} lost table value: {plain}"
            );
            if dst != DocFormat::Txt {
                assert!(
                    has_heading(&reparsed, "Quarterly Engineering Report"),
                    "PDF -> {dst} lost heading block"
                );
                assert!(
                    has_table_cell(&reparsed, "Latency"),
                    "PDF -> {dst} lost table block"
                );
            }
        }
    });
}

#[test]
fn encrypted_scanned_malformed_and_canceled_pdfs_return_typed_errors() {
    let scanned_bytes = build_scanned_image_only_pdf();
    let encrypted_bytes = build_encrypted_pdf();

    with_ctx("pdf-error-cases", |ctx| {
        let scanned_err = PdfReader
            .read(&mut Cursor::new(&scanned_bytes), ctx)
            .expect_err("image-only PDF must return ScannedPdfNoTextLayer");
        assert!(
            matches!(scanned_err, ToolkitError::ScannedPdfNoTextLayer),
            "expected ScannedPdfNoTextLayer, got {scanned_err:?}"
        );

        let encrypted_err = PdfReader
            .read(&mut Cursor::new(&encrypted_bytes), ctx)
            .expect_err("encrypted PDF must return EncryptedPdf");
        assert!(
            matches!(encrypted_err, ToolkitError::EncryptedPdf),
            "expected EncryptedPdf, got {encrypted_err:?}"
        );

        let malformed_err = PdfReader
            .read(&mut Cursor::new(b"%PDF-1.7\nnot a valid pdf body"), ctx)
            .expect_err("malformed PDF must fail");
        assert!(
            matches!(
                malformed_err,
                ToolkitError::MalformedDocument {
                    format: DocFormat::Pdf,
                    ..
                }
            ),
            "expected MalformedDocument(Pdf), got {malformed_err:?}"
        );
    });

    // Cancellation checks on both reader and writer.
    let options = ConversionOptions::default();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let staging = TempJobDir::new("pdf-cancel").expect("staging dir");
    let ctx = ConversionContext {
        options: &options,
        cancel: &cancel,
        staging_dir: &staging,
    };

    let read_err = PdfReader
        .read(&mut Cursor::new(&scanned_bytes), &ctx)
        .expect_err("canceled read must fail");
    assert!(matches!(read_err, ToolkitError::Canceled));

    let mut out = Vec::new();
    let write_err = PdfWriter::default()
        .write(&DocumentIR::default(), &mut out, &ctx)
        .expect_err("canceled write must fail");
    assert!(matches!(write_err, ToolkitError::Canceled));
    assert!(out.is_empty());
}
