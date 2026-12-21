use std::collections::{HashMap, HashSet};
use std::io::Cursor;

use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder};
use lopdf::content::Content;
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};

use crate::engines::pdf::cmap::PdfFont;
use crate::engines::pdf::layout::{
    reconstruct_document_blocks, LinkAnnotation, PageImage, ParsedPage, PositionedSpan,
};
use crate::engines::text_util::read_all_bytes;
use crate::engines::{ConversionContext, DocumentReader, ReadSeek};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::DocFormat;
use crate::ir::{DocumentIR, DocumentMeta, EmbeddedImage};

pub(crate) const MAX_PDF_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
const MAX_FORM_RECURSION_DEPTH: usize = 16;

pub struct PdfReader;

impl DocumentReader for PdfReader {
    fn format(&self) -> DocFormat {
        DocFormat::Pdf
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<DocumentIR> {
        read_pdf_document(input, ctx)
    }
}

fn read_pdf_document(
    input: &mut dyn ReadSeek,
    ctx: &ConversionContext<'_>,
) -> ToolkitResult<DocumentIR> {
    ctx.cancel.check()?;
    let bytes = read_all_bytes(input, ctx.cancel)?;
    ctx.cancel.check()?;

    let mut doc = match Document::load_mem(&bytes) {
        Ok(doc) => doc,
        Err(lopdf::Error::Decryption(_))
        | Err(lopdf::Error::InvalidPassword)
        | Err(lopdf::Error::AlreadyEncrypted) => {
            return Err(ToolkitError::EncryptedPdf);
        }
        Err(err) => {
            if bytes.windows(5).any(|w| w == b"%PDF-")
                && bytes.windows(8).any(|w| w == b"/Encrypt")
            {
                return Err(ToolkitError::EncryptedPdf);
            }
            return Err(ToolkitError::MalformedDocument {
                format: DocFormat::Pdf,
                reason: err.to_string(),
            });
        }
    };

    if doc.is_encrypted() && doc.decrypt("").is_err() {
        return Err(ToolkitError::EncryptedPdf);
    }

    let meta = extract_metadata(&doc);
    let pages = doc.get_pages();
    let mut parsed_pages = Vec::with_capacity(pages.len());
    let mut total_non_ws_chars = 0usize;
    let mut total_images_seen = 0usize;
    let mut next_image_id = 0usize;

    for (_page_num, page_id) in pages {
        ctx.cancel.check()?;
        let (page_box, _rotate) = resolve_page_box(&doc, page_id);
        let resources = build_page_resources(&doc, page_id);
        let links = extract_page_links(&doc, page_id, page_box);

        let content_bytes = doc
            .get_page_content_with_limit(page_id, MAX_PDF_DECOMPRESSED_BYTES)
            .unwrap_or_default();
        let ops = Content::decode(&content_bytes)
            .map(|c| c.operations)
            .unwrap_or_default();

        let mut collector = PageCollector {
            doc: &doc,
            page_box,
            spans: Vec::new(),
            images: Vec::new(),
            total_images_seen: &mut total_images_seen,
            next_image_id: &mut next_image_id,
            cancel: ctx.cancel,
            visited_forms: HashSet::new(),
        };
        collector.interpret_ops(&ops, &resources, GraphicsState::identity(), 0)?;

        for span in &collector.spans {
            total_non_ws_chars += span.text.chars().filter(|c| !c.is_whitespace()).count();
        }

        parsed_pages.push(ParsedPage {
            spans: collector.spans,
            images: collector.images,
            links,
        });
    }

    if total_non_ws_chars == 0 && total_images_seen > 0 {
        return Err(ToolkitError::ScannedPdfNoTextLayer);
    }

    ctx.cancel.check()?;
    let blocks = reconstruct_document_blocks(parsed_pages);

    Ok(DocumentIR { meta, blocks })
}

fn extract_metadata(doc: &Document) -> DocumentMeta {
    let mut meta = DocumentMeta {
        source_format: Some(DocFormat::Pdf),
        ..DocumentMeta::default()
    };

    let info_dict = doc
        .trailer
        .get(b"Info")
        .ok()
        .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))
        .and_then(|o| o.as_dict().ok());

    if let Some(info) = info_dict {
        meta.title = decode_dict_text(doc, info, b"Title");
        meta.author = decode_dict_text(doc, info, b"Author");
        meta.subject = decode_dict_text(doc, info, b"Subject");
    }

    meta
}

fn decode_dict_text(doc: &Document, dict: &Dictionary, key: &[u8]) -> Option<String> {
    let obj = dict.get(key).ok()?;
    let (_, resolved) = doc.dereference(obj).ok()?;
    let decoded = lopdf::decode_text_string(resolved).ok()?;
    let trimmed = decoded.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[derive(Debug, Clone, Copy)]
struct PageBox {
    x0: f32,
    y0: f32,
    height: f32,
}

impl PageBox {
    fn to_top_y(self, pdf_y: f32) -> f32 {
        (self.y0 + self.height) - pdf_y
    }

    fn to_left_x(self, pdf_x: f32) -> f32 {
        pdf_x - self.x0
    }
}

fn resolve_page_box(doc: &Document, page_id: ObjectId) -> (PageBox, i64) {
    let mut current = Some(page_id);
    let mut rect: Option<[f32; 4]> = None;
    let mut rotate: i64 = 0;
    let mut depth = 0usize;

    while let Some(id) = current {
        if depth > 32 {
            break;
        }
        depth += 1;
        let Ok(dict) = doc.get_dictionary(id) else {
            break;
        };

        if rect.is_none() {
            rect = read_rect(doc, dict, b"CropBox").or_else(|| read_rect(doc, dict, b"MediaBox"));
        }
        if rotate == 0 {
            if let Ok(r) = dict.get(b"Rotate").and_then(|o| doc.dereference(o).map(|(_, v)| v)) {
                rotate = r.as_i64().unwrap_or(0);
            }
        }
        current = dict.get(b"Parent").ok().and_then(|o| o.as_reference().ok());
    }

    let [x0, y0, x1, y1] = rect.unwrap_or([0.0, 0.0, 595.28, 841.89]);
    let min_x = x0.min(x1);
    let min_y = y0.min(y1);
    let height = (y1 - y0).abs().max(1.0);
    (
        PageBox {
            x0: min_x,
            y0: min_y,
            height,
        },
        rotate,
    )
}

fn read_rect(doc: &Document, dict: &Dictionary, key: &[u8]) -> Option<[f32; 4]> {
    let obj = dict.get(key).ok()?;
    let (_, resolved) = doc.dereference(obj).ok()?;
    let arr = resolved.as_array().ok()?;
    if arr.len() < 4 {
        return None;
    }
    let mut out = [0.0f32; 4];
    for (idx, item) in arr.iter().take(4).enumerate() {
        let (_, val) = doc.dereference(item).ok()?;
        out[idx] = object_as_f32(val)?;
    }
    Some(out)
}

fn object_as_f32(obj: &Object) -> Option<f32> {
    match obj {
        Object::Real(v) => Some(*v as f32),
        Object::Integer(v) => Some(*v as f32),
        _ => None,
    }
}

#[derive(Clone, Default)]
struct ResourceScope {
    fonts: HashMap<Vec<u8>, PdfFont>,
    xobjects: HashMap<Vec<u8>, ObjectId>,
    properties: HashMap<Vec<u8>, Dictionary>,
}

fn build_page_resources(doc: &Document, page_id: ObjectId) -> ResourceScope {
    let mut scope = ResourceScope::default();

    if let Ok(page_fonts) = doc.get_page_fonts(page_id) {
        for (name, dict) in page_fonts {
            scope.fonts.insert(name, PdfFont::from_dict(doc, dict));
        }
    }

    if let Ok((maybe_dict, resource_ids)) = doc.get_page_resources(page_id) {
        for res_id in resource_ids {
            if let Ok(res_dict) = doc.get_dictionary(res_id) {
                merge_resource_dict(doc, res_dict, &mut scope);
            }
        }
        if let Some(res_dict) = maybe_dict {
            merge_resource_dict(doc, res_dict, &mut scope);
        }
    }

    scope
}

fn merge_resource_dict(doc: &Document, res_dict: &Dictionary, scope: &mut ResourceScope) {
    if let Ok(fonts_obj) = res_dict
        .get(b"Font")
        .and_then(|o| doc.dereference(o).map(|(_, v)| v))
    {
        if let Ok(fonts_dict) = fonts_obj.as_dict() {
            for (name, val) in fonts_dict.iter() {
                if let Ok((_, resolved)) = doc.dereference(val) {
                    if let Ok(fdict) = resolved.as_dict() {
                        scope.fonts.insert(name.clone(), PdfFont::from_dict(doc, fdict));
                    }
                }
            }
        }
    }

    if let Ok(xo_obj) = res_dict
        .get(b"XObject")
        .and_then(|o| doc.dereference(o).map(|(_, v)| v))
    {
        if let Ok(xo_dict) = xo_obj.as_dict() {
            for (name, val) in xo_dict.iter() {
                if let Ok(id) = val.as_reference() {
                    scope.xobjects.insert(name.clone(), id);
                }
            }
        }
    }

    if let Ok(props_obj) = res_dict
        .get(b"Properties")
        .and_then(|o| doc.dereference(o).map(|(_, v)| v))
    {
        if let Ok(props_dict) = props_obj.as_dict() {
            for (name, val) in props_dict.iter() {
                if let Ok((_, resolved)) = doc.dereference(val) {
                    if let Ok(pdict) = resolved.as_dict() {
                        scope.properties.insert(name.clone(), pdict.clone());
                    }
                }
            }
        }
    }
}

fn extract_page_links(doc: &Document, page_id: ObjectId, page_box: PageBox) -> Vec<LinkAnnotation> {
    let Ok(page_dict) = doc.get_dictionary(page_id) else {
        return Vec::new();
    };
    let Ok(annots_obj) = page_dict
        .get(b"Annots")
        .and_then(|o| doc.dereference(o).map(|(_, v)| v))
    else {
        return Vec::new();
    };
    let Ok(annots) = annots_obj.as_array() else {
        return Vec::new();
    };

    let mut links = Vec::new();
    for item in annots {
        let Ok((_, resolved)) = doc.dereference(item) else {
            continue;
        };
        let Ok(annot_dict) = resolved.as_dict() else {
            continue;
        };
        let subtype = annot_dict
            .get(b"Subtype")
            .ok()
            .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))
            .and_then(|o| o.as_name().ok());
        if subtype != Some(b"Link".as_slice()) {
            continue;
        }
        let Some(rect) = read_rect(doc, annot_dict, b"Rect") else {
            continue;
        };
        let url = annot_dict
            .get(b"A")
            .ok()
            .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))
            .and_then(|o| o.as_dict().ok())
            .and_then(|a| a.get(b"URI").ok())
            .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))
            .and_then(|o| o.as_str().ok())
            .map(|bytes| String::from_utf8_lossy(bytes).trim().to_string())
            .filter(|s| !s.is_empty());

        if let Some(url) = url {
            let x0 = page_box.to_left_x(rect[0].min(rect[2]));
            let x1 = page_box.to_left_x(rect[0].max(rect[2]));
            let y0 = page_box.to_top_y(rect[1].max(rect[3]));
            let y1 = page_box.to_top_y(rect[1].min(rect[3]));
            links.push(LinkAnnotation { x0, y0, x1, y1, url });
        }
    }

    links
}

#[derive(Debug, Clone)]
struct GraphicsState {
    ctm: [f32; 6],
    tm: [f32; 6],
    tlm: [f32; 6],
    font_name: Vec<u8>,
    font_size: f32,
    char_space: f32,
    word_space: f32,
    horiz_scale: f32,
    leading: f32,
    rise: f32,
}

impl GraphicsState {
    fn identity() -> Self {
        Self {
            ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            tm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            tlm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            font_name: Vec::new(),
            font_size: 11.0,
            char_space: 0.0,
            word_space: 0.0,
            horiz_scale: 100.0,
            leading: 0.0,
            rise: 0.0,
        }
    }
}

#[derive(Debug, Clone)]
struct MarkedContentEntry {
    actual_text: Option<String>,
    emitted: bool,
}

fn mat_mul(m1: [f32; 6], m2: [f32; 6]) -> [f32; 6] {
    [
        m1[0] * m2[0] + m1[1] * m2[2],
        m1[0] * m2[1] + m1[1] * m2[3],
        m1[2] * m2[0] + m1[3] * m2[2],
        m1[2] * m2[1] + m1[3] * m2[3],
        m1[4] * m2[0] + m1[5] * m2[2] + m2[4],
        m1[4] * m2[1] + m1[5] * m2[3] + m2[5],
    ]
}

fn transform_point(m: [f32; 6], x: f32, y: f32) -> (f32, f32) {
    (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
}

struct PageCollector<'a> {
    doc: &'a Document,
    page_box: PageBox,
    spans: Vec<PositionedSpan>,
    images: Vec<PageImage>,
    total_images_seen: &'a mut usize,
    next_image_id: &'a mut usize,
    cancel: &'a crate::engines::CancellationToken,
    visited_forms: HashSet<ObjectId>,
}

impl<'a> PageCollector<'a> {
    fn interpret_ops(
        &mut self,
        ops: &[lopdf::content::Operation],
        resources: &ResourceScope,
        initial_state: GraphicsState,
        depth: usize,
    ) -> ToolkitResult<()> {
        if depth > MAX_FORM_RECURSION_DEPTH {
            return Ok(());
        }

        let mut state = initial_state;
        let mut stack: Vec<GraphicsState> = Vec::new();
        let mut mc_stack: Vec<MarkedContentEntry> = Vec::new();
        let default_font = PdfFont::default();

        for (idx, op) in ops.iter().enumerate() {
            if idx % 1024 == 0 {
                self.cancel.check()?;
            }

            match op.operator.as_str() {
                "q" => stack.push(state.clone()),
                "Q" => {
                    if let Some(prev) = stack.pop() {
                        state = prev;
                    }
                }
                "cm" => {
                    if let Some(m) = read_matrix(&op.operands) {
                        state.ctm = mat_mul(m, state.ctm);
                    }
                }
                "BT" => {
                    state.tm = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
                    state.tlm = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
                }
                "ET" => {}
                "Tf" => {
                    if let Some(name) = op.operands.first().and_then(|o| o.as_name().ok()) {
                        state.font_name = name.to_vec();
                    }
                    if let Some(size) = op.operands.get(1).and_then(object_as_f32) {
                        state.font_size = size;
                    }
                }
                "Tc" => {
                    if let Some(v) = op.operands.first().and_then(object_as_f32) {
                        state.char_space = v;
                    }
                }
                "Tw" => {
                    if let Some(v) = op.operands.first().and_then(object_as_f32) {
                        state.word_space = v;
                    }
                }
                "Tz" => {
                    if let Some(v) = op.operands.first().and_then(object_as_f32) {
                        state.horiz_scale = v;
                    }
                }
                "TL" => {
                    if let Some(v) = op.operands.first().and_then(object_as_f32) {
                        state.leading = v;
                    }
                }
                "Ts" => {
                    if let Some(v) = op.operands.first().and_then(object_as_f32) {
                        state.rise = v;
                    }
                }
                "Tm" => {
                    if let Some(m) = read_matrix(&op.operands) {
                        state.tm = m;
                        state.tlm = m;
                    }
                }
                "Td" => {
                    if let (Some(tx), Some(ty)) = (
                        op.operands.first().and_then(object_as_f32),
                        op.operands.get(1).and_then(object_as_f32),
                    ) {
                        state.tlm = mat_mul([1.0, 0.0, 0.0, 1.0, tx, ty], state.tlm);
                        state.tm = state.tlm;
                    }
                }
                "TD" => {
                    if let (Some(tx), Some(ty)) = (
                        op.operands.first().and_then(object_as_f32),
                        op.operands.get(1).and_then(object_as_f32),
                    ) {
                        state.leading = -ty;
                        state.tlm = mat_mul([1.0, 0.0, 0.0, 1.0, tx, ty], state.tlm);
                        state.tm = state.tlm;
                    }
                }
                "T*" => {
                    state.tlm = mat_mul([1.0, 0.0, 0.0, 1.0, 0.0, -state.leading], state.tlm);
                    state.tm = state.tlm;
                }
                "Tj" => {
                    if let Some(raw) = op.operands.first().and_then(|o| o.as_str().ok()) {
                        let font = resources.fonts.get(&state.font_name).unwrap_or(&default_font);
                        self.emit_text_bytes(raw, font, &mut state, &mut mc_stack);
                    }
                }
                "'" => {
                    state.tlm = mat_mul([1.0, 0.0, 0.0, 1.0, 0.0, -state.leading], state.tlm);
                    state.tm = state.tlm;
                    if let Some(raw) = op.operands.first().and_then(|o| o.as_str().ok()) {
                        let font = resources.fonts.get(&state.font_name).unwrap_or(&default_font);
                        self.emit_text_bytes(raw, font, &mut state, &mut mc_stack);
                    }
                }
                "\"" => {
                    if let (Some(aw), Some(ac)) = (
                        op.operands.first().and_then(object_as_f32),
                        op.operands.get(1).and_then(object_as_f32),
                    ) {
                        state.word_space = aw;
                        state.char_space = ac;
                    }
                    state.tlm = mat_mul([1.0, 0.0, 0.0, 1.0, 0.0, -state.leading], state.tlm);
                    state.tm = state.tlm;
                    if let Some(raw) = op.operands.get(2).and_then(|o| o.as_str().ok()) {
                        let font = resources.fonts.get(&state.font_name).unwrap_or(&default_font);
                        self.emit_text_bytes(raw, font, &mut state, &mut mc_stack);
                    }
                }
                "TJ" => {
                    if let Some(arr) = op.operands.first().and_then(|o| o.as_array().ok()) {
                        let font = resources.fonts.get(&state.font_name).unwrap_or(&default_font);
                        self.emit_tj_array(arr, font, &mut state, &mut mc_stack);
                    }
                }
                "BMC" => {
                    mc_stack.push(MarkedContentEntry {
                        actual_text: None,
                        emitted: false,
                    });
                }
                "BDC" => {
                    let actual_text = extract_actual_text(self.doc, resources, &op.operands);
                    mc_stack.push(MarkedContentEntry {
                        actual_text,
                        emitted: false,
                    });
                }
                "EMC" => {
                    mc_stack.pop();
                }
                "BI" => {
                    *self.total_images_seen += 1;
                }
                "Do" => {
                    if let Some(name) = op.operands.first().and_then(|o| o.as_name().ok()) {
                        if let Some(&xo_id) = resources.xobjects.get(name) {
                            self.handle_xobject(xo_id, resources, &state, depth)?;
                        }
                    }
                }
                _ => {}
            }
        }

        Ok(())
    }

    fn emit_text_bytes(
        &mut self,
        raw: &[u8],
        font: &PdfFont,
        state: &mut GraphicsState,
        mc_stack: &mut [MarkedContentEntry],
    ) {
        let trm = mat_mul(state.tm, state.ctm);
        let (pdf_x, pdf_y) = transform_point(trm, 0.0, state.rise);
        let eff_scale = (trm[0] * trm[0] + trm[1] * trm[1])
            .sqrt()
            .max((trm[2] * trm[2] + trm[3] * trm[3]).sqrt())
            .max(0.01);
        let eff_font_size = (state.font_size.abs() * eff_scale).max(1.0);
        let horiz_factor = state.horiz_scale / 100.0;

        let glyph_w_thousandths = font.width_of_string(raw);
        let glyph_count = if raw.is_empty() { 0.0 } else { raw.len() as f32 };
        let space_count = raw.iter().filter(|&&b| b == b' ').count() as f32;
        let text_advance = ((glyph_w_thousandths / 1000.0) * state.font_size
            + state.char_space * glyph_count
            + state.word_space * space_count)
            * horiz_factor;
        let user_width = (text_advance * eff_scale).abs();

        // Advance text matrix in text space.
        state.tm = mat_mul([1.0, 0.0, 0.0, 1.0, text_advance, 0.0], state.tm);

        if let Some(actual) = take_or_suppress_actual_text(mc_stack) {
            if let Some(text) = actual {
                if !text.is_empty() {
                    self.spans.push(PositionedSpan {
                        x: self.page_box.to_left_x(pdf_x),
                        top_y: self.page_box.to_top_y(pdf_y),
                        width: user_width,
                        font_size: eff_font_size,
                        is_bold: font.is_bold,
                        is_italic: font.is_italic,
                        is_monospace: font.is_monospace,
                        text,
                        url: None,
                    });
                }
            }
            return;
        }

        let decoded: String = font
            .decode_string(raw)
            .into_iter()
            .map(|(s, _)| s)
            .collect();
        if !decoded.is_empty() {
            self.spans.push(PositionedSpan {
                x: self.page_box.to_left_x(pdf_x),
                top_y: self.page_box.to_top_y(pdf_y),
                width: user_width,
                font_size: eff_font_size,
                is_bold: font.is_bold,
                is_italic: font.is_italic,
                is_monospace: font.is_monospace,
                text: decoded,
                url: None,
            });
        }
    }

    fn emit_tj_array(
        &mut self,
        arr: &[Object],
        font: &PdfFont,
        state: &mut GraphicsState,
        mc_stack: &mut [MarkedContentEntry],
    ) {
        let horiz_factor = state.horiz_scale / 100.0;
        let mut active_text = String::new();
        let mut active_start_x = 0.0f32;
        let mut active_top_y = 0.0f32;
        let mut active_font_size = 11.0f32;
        let mut active_end_x = 0.0f32;
        let mut has_active = false;

        let flush = |spans: &mut Vec<PositionedSpan>,
                     active_text: &mut String,
                     has_active: &mut bool,
                     start_x: f32,
                     top_y: f32,
                     end_x: f32,
                     font_size: f32| {
            if *has_active && !active_text.is_empty() {
                spans.push(PositionedSpan {
                    x: start_x,
                    top_y,
                    width: (end_x - start_x).max(0.0),
                    font_size,
                    is_bold: font.is_bold,
                    is_italic: font.is_italic,
                    is_monospace: font.is_monospace,
                    text: std::mem::take(active_text),
                    url: None,
                });
                *has_active = false;
            }
        };

        for item in arr {
            match item {
                Object::String(raw, _) => {
                    let trm = mat_mul(state.tm, state.ctm);
                    let (pdf_x, pdf_y) = transform_point(trm, 0.0, state.rise);
                    let eff_scale = (trm[0] * trm[0] + trm[1] * trm[1])
                        .sqrt()
                        .max((trm[2] * trm[2] + trm[3] * trm[3]).sqrt())
                        .max(0.01);
                    let eff_font_size = (state.font_size.abs() * eff_scale).max(1.0);
                    let x = self.page_box.to_left_x(pdf_x);
                    let top_y = self.page_box.to_top_y(pdf_y);

                    let glyph_w_thousandths = font.width_of_string(raw);
                    let glyph_count = raw.len() as f32;
                    let space_count = raw.iter().filter(|&&b| b == b' ').count() as f32;
                    let text_advance = ((glyph_w_thousandths / 1000.0) * state.font_size
                        + state.char_space * glyph_count
                        + state.word_space * space_count)
                        * horiz_factor;
                    let user_w = (text_advance * eff_scale).abs();

                    state.tm = mat_mul([1.0, 0.0, 0.0, 1.0, text_advance, 0.0], state.tm);

                    if let Some(actual) = take_or_suppress_actual_text(mc_stack) {
                        if let Some(text) = actual {
                            if !has_active {
                                active_start_x = x;
                                active_top_y = top_y;
                                active_font_size = eff_font_size;
                                has_active = true;
                            }
                            active_text.push_str(&text);
                            active_end_x = x + user_w;
                        } else if has_active {
                            active_end_x = x + user_w;
                        }
                        continue;
                    }

                    let decoded: String = font
                        .decode_string(raw)
                        .into_iter()
                        .map(|(s, _)| s)
                        .collect();
                    if !decoded.is_empty() {
                        if !has_active {
                            active_start_x = x;
                            active_top_y = top_y;
                            active_font_size = eff_font_size;
                            has_active = true;
                        }
                        active_text.push_str(&decoded);
                        active_end_x = x + user_w;
                    }
                }
                Object::Real(_) | Object::Integer(_) => {
                    let Some(adj) = object_as_f32(item) else {
                        continue;
                    };
                    let tx = -(adj / 1000.0) * state.font_size * horiz_factor;
                    state.tm = mat_mul([1.0, 0.0, 0.0, 1.0, tx, 0.0], state.tm);

                    let gap_em = -adj;
                    if gap_em > 1500.0 {
                        flush(
                            &mut self.spans,
                            &mut active_text,
                            &mut has_active,
                            active_start_x,
                            active_top_y,
                            active_end_x,
                            active_font_size,
                        );
                    } else if gap_em >= 180.0
                        && has_active
                        && !active_text.ends_with(char::is_whitespace)
                    {
                        active_text.push(' ');
                    }
                }
                _ => {}
            }
        }

        flush(
            &mut self.spans,
            &mut active_text,
            &mut has_active,
            active_start_x,
            active_top_y,
            active_end_x,
            active_font_size,
        );
    }

    fn handle_xobject(
        &mut self,
        xo_id: ObjectId,
        parent_resources: &ResourceScope,
        state: &GraphicsState,
        depth: usize,
    ) -> ToolkitResult<()> {
        let Ok(obj) = self.doc.get_object(xo_id) else {
            return Ok(());
        };
        let Ok(stream) = obj.as_stream() else {
            return Ok(());
        };
        let subtype = stream
            .dict
            .get(b"Subtype")
            .ok()
            .and_then(|o| self.doc.dereference(o).ok().map(|(_, v)| v))
            .and_then(|o| o.as_name().ok());

        match subtype {
            Some(b"Form") => {
                if depth >= MAX_FORM_RECURSION_DEPTH || !self.visited_forms.insert(xo_id) {
                    return Ok(());
                }
                let mut child_state = state.clone();
                if let Ok(mat_obj) = stream
                    .dict
                    .get(b"Matrix")
                    .and_then(|o| self.doc.dereference(o).map(|(_, v)| v))
                {
                    if let Ok(arr) = mat_obj.as_array() {
                        if let Some(m) = read_matrix(arr) {
                            child_state.ctm = mat_mul(m, child_state.ctm);
                        }
                    }
                }

                let mut child_resources = parent_resources.clone();
                if let Ok(res_obj) = stream
                    .dict
                    .get(b"Resources")
                    .and_then(|o| self.doc.dereference(o).map(|(_, v)| v))
                {
                    if let Ok(res_dict) = res_obj.as_dict() {
                        merge_resource_dict(self.doc, res_dict, &mut child_resources);
                    }
                }

                if let Ok(decoded) = stream.decompressed_content_with_limit(MAX_PDF_DECOMPRESSED_BYTES) {
                    if let Ok(ops) = Content::decode(&decoded).map(|c| c.operations) {
                        self.interpret_ops(&ops, &child_resources, child_state, depth + 1)?;
                    }
                }
                self.visited_forms.remove(&xo_id);
            }
            Some(b"Image") => {
                *self.total_images_seen += 1;
                if let Some(img) = extract_image_xobject(self.doc, stream, *self.next_image_id) {
                    *self.next_image_id += 1;
                    let (x0, y0) = transform_point(state.ctm, 0.0, 0.0);
                    let (x1, y1) = transform_point(state.ctm, 1.0, 1.0);
                    let top_y = self.page_box.to_top_y(y0.max(y1));
                    let width_pt = (x1 - x0).abs();
                    let height_pt = (y1 - y0).abs();
                    self.images.push(PageImage {
                        top_y,
                        width_pt,
                        height_pt,
                        image: EmbeddedImage {
                            width_pt: Some(width_pt.max(1.0)),
                            height_pt: Some(height_pt.max(1.0)),
                            ..img
                        },
                    });
                }
            }
            _ => {}
        }

        Ok(())
    }
}

fn read_matrix(operands: &[Object]) -> Option<[f32; 6]> {
    if operands.len() < 6 {
        return None;
    }
    Some([
        object_as_f32(&operands[0])?,
        object_as_f32(&operands[1])?,
        object_as_f32(&operands[2])?,
        object_as_f32(&operands[3])?,
        object_as_f32(&operands[4])?,
        object_as_f32(&operands[5])?,
    ])
}

fn extract_actual_text(
    doc: &Document,
    resources: &ResourceScope,
    operands: &[Object],
) -> Option<String> {
    let props_operand = operands.get(1)?;
    let dict = match props_operand {
        Object::Dictionary(d) => d,
        Object::Name(name) => resources.properties.get(name)?,
        Object::Reference(_) => doc
            .dereference(props_operand)
            .ok()
            .and_then(|(_, obj)| obj.as_dict().ok())?,
        _ => return None,
    };
    decode_dict_text(doc, dict, b"ActualText")
}

/// Checks if the innermost active marked-content entry carries `/ActualText`.
///
/// - Returns `None` if no `/ActualText` scope is active (caller should decode raw glyphs).
/// - Returns `Some(Some(text))` on the first text op inside `/ActualText`.
/// - Returns `Some(None)` on subsequent text ops inside the same `/ActualText` (suppresses duplicates).
fn take_or_suppress_actual_text(mc_stack: &mut [MarkedContentEntry]) -> Option<Option<String>> {
    for entry in mc_stack.iter_mut().rev() {
        if let Some(text) = &entry.actual_text {
            if !entry.emitted {
                entry.emitted = true;
                return Some(Some(text.clone()));
            }
            return Some(None);
        }
    }
    None
}

fn extract_image_xobject(doc: &Document, stream: &Stream, image_id: usize) -> Option<EmbeddedImage> {
    let width = stream
        .dict
        .get(b"Width")
        .ok()
        .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))
        .and_then(|o| o.as_i64().ok())? as u32;
    let height = stream
        .dict
        .get(b"Height")
        .ok()
        .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))
        .and_then(|o| o.as_i64().ok())? as u32;
    if width == 0 || height == 0 || width > 16_384 || height > 16_384 {
        return None;
    }

    let filters = read_filter_names(doc, &stream.dict);
    if filters.iter().any(|f| f == b"DCTDecode") {
        let jpeg_data = if filters.len() == 1 {
            stream.content.clone()
        } else {
            stream
                .decompressed_content_with_limit(MAX_PDF_DECOMPRESSED_BYTES)
                .ok()?
        };
        if jpeg_data.len() >= 2 && jpeg_data[0] == 0xFF && jpeg_data[1] == 0xD8 {
            return Some(EmbeddedImage {
                id: format!("pdf_img_{image_id}"),
                mime_type: "image/jpeg".to_string(),
                filename: Some(format!("pdf_img_{image_id}.jpg")),
                data: jpeg_data,
                alt: String::new(),
                width_pt: None,
                height_pt: None,
            });
        }
        return None;
    }

    // Reject JPX/JBIG2/CCITT here so we don't fabricate corrupt PNG pixels.
    if filters
        .iter()
        .any(|f| matches!(f.as_slice(), b"JPXDecode" | b"JBIG2Decode" | b"CCITTFaxDecode"))
    {
        return None;
    }

    let bpc = stream
        .dict
        .get(b"BitsPerComponent")
        .ok()
        .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))
        .and_then(|o| o.as_i64().ok())
        .unwrap_or(8);
    if bpc != 8 && bpc != 1 {
        return None;
    }

    let raw_bytes = if filters.is_empty() {
        stream.content.clone()
    } else {
        stream
            .decompressed_content_with_limit(MAX_PDF_DECOMPRESSED_BYTES)
            .ok()?
    };

    let channels = resolve_colorspace_channels(doc, &stream.dict)?;
    if bpc == 1 {
        if channels != 1 {
            return None;
        }
        let row_bytes = (width as usize).div_ceil(8);
        let expected = row_bytes.checked_mul(height as usize)?;
        if raw_bytes.len() < expected {
            return None;
        }
        let mut gray = Vec::with_capacity((width as usize) * (height as usize));
        for y in 0..(height as usize) {
            for x in 0..(width as usize) {
                let bit = (raw_bytes[y * row_bytes + x / 8] >> (7 - (x % 8))) & 1;
                gray.push(if bit == 1 { 255 } else { 0 });
            }
        }
        let png = encode_png(&gray, width, height, ColorType::L8)?;
        return Some(EmbeddedImage {
            id: format!("pdf_img_{image_id}"),
            mime_type: "image/png".to_string(),
            filename: Some(format!("pdf_img_{image_id}.png")),
            data: png,
            alt: String::new(),
            width_pt: None,
            height_pt: None,
        });
    }

    // lopdf already runs PNG predictor decoding on FlateDecode streams, so raw_bytes
    // matches raw pixels directly unless Predictor >= 10 wasn't stripped.
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(channels)?;
    let pixel_bytes = if raw_bytes.len() == expected {
        raw_bytes
    } else if raw_bytes.len() == expected + height as usize {
        unfilter_png_rows(&raw_bytes, width as usize, height as usize, channels)?
    } else {
        return None;
    };

    let smask_alpha = extract_smask_alpha(doc, &stream.dict, width, height);

    let (encoded_pixels, color_type) = match (channels, smask_alpha) {
        (3, Some(alpha)) => {
            let mut rgba = Vec::with_capacity((width as usize) * (height as usize) * 4);
            for (rgb, a) in pixel_bytes.chunks_exact(3).zip(alpha.into_iter()) {
                rgba.extend_from_slice(rgb);
                rgba.push(a);
            }
            (rgba, ColorType::Rgba8)
        }
        (3, None) => (pixel_bytes, ColorType::Rgb8),
        (1, Some(alpha)) => {
            let mut la = Vec::with_capacity((width as usize) * (height as usize) * 2);
            for (l, a) in pixel_bytes.into_iter().zip(alpha.into_iter()) {
                la.push(l);
                la.push(a);
            }
            (la, ColorType::La8)
        }
        (1, None) => (pixel_bytes, ColorType::L8),
        (4, _) => {
            // Convert DeviceCMYK -> RGB (or RGBA if SMask exists).
            let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
            for cmyk in pixel_bytes.chunks_exact(4) {
                let c = cmyk[0] as f32 / 255.0;
                let m = cmyk[1] as f32 / 255.0;
                let y = cmyk[2] as f32 / 255.0;
                let k = cmyk[3] as f32 / 255.0;
                let r = ((1.0 - c) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8;
                let g = ((1.0 - m) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8;
                let b = ((1.0 - y) * (1.0 - k) * 255.0).round().clamp(0.0, 255.0) as u8;
                rgb.push(r);
                rgb.push(g);
                rgb.push(b);
            }
            (rgb, ColorType::Rgb8)
        }
        _ => return None,
    };

    let png = encode_png(&encoded_pixels, width, height, color_type)?;
    Some(EmbeddedImage {
        id: format!("pdf_img_{image_id}"),
        mime_type: "image/png".to_string(),
        filename: Some(format!("pdf_img_{image_id}.png")),
        data: png,
        alt: String::new(),
        width_pt: None,
        height_pt: None,
    })
}

fn read_filter_names(doc: &Document, dict: &Dictionary) -> Vec<Vec<u8>> {
    let Ok(filter_obj) = dict
        .get(b"Filter")
        .and_then(|o| doc.dereference(o).map(|(_, v)| v))
    else {
        return Vec::new();
    };
    if let Ok(name) = filter_obj.as_name() {
        vec![name.to_vec()]
    } else if let Ok(arr) = filter_obj.as_array() {
        arr.iter()
            .filter_map(|item| {
                doc.dereference(item)
                    .ok()
                    .and_then(|(_, v)| v.as_name().ok().map(|n| n.to_vec()))
            })
            .collect()
    } else {
        Vec::new()
    }
}

fn resolve_colorspace_channels(doc: &Document, dict: &Dictionary) -> Option<usize> {
    let cs_obj = dict
        .get(b"ColorSpace")
        .ok()
        .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))?;
    if let Ok(name) = cs_obj.as_name() {
        return match name {
            b"DeviceGray" | b"CalGray" => Some(1),
            b"DeviceRGB" | b"CalRGB" | b"Lab" => Some(3),
            b"DeviceCMYK" => Some(4),
            _ => None,
        };
    }
    if let Ok(arr) = cs_obj.as_array() {
        let first_name = arr
            .first()
            .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))
            .and_then(|o| o.as_name().ok())?;
        if first_name == b"ICCBased" {
            let icc_stream = arr
                .get(1)
                .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))
                .and_then(|o| o.as_stream().ok())?;
            let n = icc_stream
                .dict
                .get(b"N")
                .ok()
                .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))
                .and_then(|o| o.as_i64().ok())?;
            return match n {
                1 => Some(1),
                3 => Some(3),
                4 => Some(4),
                _ => None,
            };
        }
        if first_name == b"CalGray" {
            return Some(1);
        }
        if first_name == b"CalRGB" || first_name == b"Lab" {
            return Some(3);
        }
    }
    None
}

fn extract_smask_alpha(doc: &Document, dict: &Dictionary, width: u32, height: u32) -> Option<Vec<u8>> {
    let smask = dict
        .get(b"SMask")
        .ok()
        .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))
        .and_then(|o| o.as_stream().ok())?;
    let sw = smask
        .dict
        .get(b"Width")
        .ok()
        .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))
        .and_then(|o| o.as_i64().ok())? as u32;
    let sh = smask
        .dict
        .get(b"Height")
        .ok()
        .and_then(|o| doc.dereference(o).ok().map(|(_, v)| v))
        .and_then(|o| o.as_i64().ok())? as u32;
    if sw != width || sh != height {
        return None;
    }
    let data = smask
        .decompressed_content_with_limit(MAX_PDF_DECOMPRESSED_BYTES)
        .ok()?;
    let expected = (width as usize).checked_mul(height as usize)?;
    if data.len() == expected {
        Some(data)
    } else if data.len() == expected + height as usize {
        unfilter_png_rows(&data, width as usize, height as usize, 1)
    } else {
        None
    }
}

fn unfilter_png_rows(data: &[u8], width: usize, height: usize, bpp: usize) -> Option<Vec<u8>> {
    let row_len = width.checked_mul(bpp)?;
    let stride = row_len + 1;
    if data.len() < stride.checked_mul(height)? {
        return None;
    }

    let mut out = vec![0u8; row_len * height];
    for y in 0..height {
        let filter = data[y * stride];
        let src = &data[y * stride + 1..y * stride + stride];
        let row_start = y * row_len;

        for x in 0..row_len {
            let raw = src[x];
            let left = if x >= bpp { out[row_start + x - bpp] } else { 0 };
            let up = if y > 0 {
                out[row_start - row_len + x]
            } else {
                0
            };
            let up_left = if y > 0 && x >= bpp {
                out[row_start - row_len + x - bpp]
            } else {
                0
            };

            out[row_start + x] = match filter {
                0 => raw,
                1 => raw.wrapping_add(left),
                2 => raw.wrapping_add(up),
                3 => raw.wrapping_add(((left as u16 + up as u16) / 2) as u8),
                4 => raw.wrapping_add(paeth_predictor(left, up, up_left)),
                _ => return None,
            };
        }
    }

    Some(out)
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let a = a as i32;
    let b = b as i32;
    let c = c as i32;
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

fn encode_png(pixels: &[u8], width: u32, height: u32, color_type: ColorType) -> Option<Vec<u8>> {
    let mut cursor = Cursor::new(Vec::new());
    let encoder = PngEncoder::new(&mut cursor);
    encoder
        .write_image(pixels, width, height, color_type.into())
        .ok()?;
    Some(cursor.into_inner())
}
