use std::collections::HashMap;
use std::io::Write;

use encoding_rs::Encoding;

use crate::engines::text_util::{
    cell_inlines, inlines_have_visible_content, normalize_inlines, read_all_bytes, trim_inlines,
};
use crate::engines::{ConversionContext, DocumentReader, DocumentWriter, ReadSeek};
use crate::error::{ToolkitError, ToolkitResult};
use crate::formats::DocFormat;
use crate::ir::{
    Block, DocumentIR, DocumentMeta, Inline, ListItem, ListKind, TableBlock, TableCell, TableRow,
    TextStyle,
};

pub struct RtfReader;

impl DocumentReader for RtfReader {
    fn format(&self) -> DocFormat {
        DocFormat::Rtf
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<DocumentIR> {
        let bytes = read_all_bytes(input, ctx.cancel)?;
        let stripped = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        let start = stripped
            .iter()
            .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
            .unwrap_or(stripped.len());
        let data = &stripped[start..];

        if !data.starts_with(b"{\\rtf") {
            return Err(ToolkitError::MalformedDocument {
                format: DocFormat::Rtf,
                reason: "missing {\\rtf header".to_string(),
            });
        }

        let mut parser = RtfParser::new(data, ctx.cancel);
        parser.parse()
    }
}

pub struct RtfWriter;

impl DocumentWriter for RtfWriter {
    fn format(&self) -> DocFormat {
        DocFormat::Rtf
    }

    fn write(
        &self,
        doc: &DocumentIR,
        output: &mut dyn Write,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<()> {
        let rtf = render_rtf_document(doc, ctx)?;
        output.write_all(rtf.as_bytes())?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Destination {
    Body,
    Ignorable,
    FontTbl,
    Info,
    InfoTitle,
    InfoAuthor,
    InfoSubject,
    Field,
    FieldInst,
    FieldResult,
    ListText,
}

#[derive(Debug, Clone)]
struct FontInfo {
    is_mono: bool,
    codepage: Option<&'static Encoding>,
}

#[derive(Debug, Clone)]
struct RtfState {
    style: TextStyle,
    font_size_half_pt: u32,
    font_id: i32,
    uc: usize,
    in_table: bool,
    row_is_header: bool,
    outline_level: Option<u8>,
    left_indent_twips: i32,
    destination: Destination,
    default_codepage: &'static Encoding,
    skip_star_pending: bool,
}

impl Default for RtfState {
    fn default() -> Self {
        Self {
            style: TextStyle::default(),
            font_size_half_pt: 24,
            font_id: 0,
            uc: 1,
            in_table: false,
            row_is_header: false,
            outline_level: None,
            left_indent_twips: 0,
            destination: Destination::Body,
            default_codepage: encoding_rs::WINDOWS_1252,
            skip_star_pending: false,
        }
    }
}

#[derive(Debug)]
struct PendingPara {
    inlines: Vec<Inline>,
    uniform_font_size: Option<u32>,
    uniform_bold: bool,
    uniform_mono: bool,
    has_text: bool,
    outline_level: Option<u8>,
    left_indent_twips: i32,
    has_list_text: bool,
}

impl PendingPara {
    fn new() -> Self {
        Self {
            inlines: Vec::new(),
            uniform_font_size: None,
            uniform_bold: true,
            uniform_mono: true,
            has_text: false,
            outline_level: None,
            left_indent_twips: 0,
            has_list_text: false,
        }
    }

    fn is_empty(&self) -> bool {
        !self.has_text && self.inlines.is_empty()
    }

    fn record_style(&mut self, style: TextStyle, font_size: u32, is_mono: bool) {
        match self.uniform_font_size {
            None => self.uniform_font_size = Some(font_size),
            Some(prev) if prev == font_size => {}
            Some(_) => self.uniform_font_size = Some(0),
        }
        if !style.bold {
            self.uniform_bold = false;
        }
        if !is_mono {
            self.uniform_mono = false;
        }
        self.has_text = true;
    }

    fn reset(&mut self) {
        *self = Self::new();
    }
}

struct RtfParser<'a> {
    data: &'a [u8],
    pos: usize,
    cancel: &'a crate::engines::CancellationToken,
    stack: Vec<RtfState>,
    state: RtfState,
    fonts: HashMap<i32, FontInfo>,
    active_font_entry: Option<(i32, bool, Option<&'static Encoding>, String)>,
    pending_hex: Vec<u8>,
    pending_surrogate: Option<u16>,
    skip_fallback: usize,
    meta: DocumentMeta,
    meta_buf: String,
    field_inst_buf: String,
    field_url: Option<String>,
    field_result_inlines: Vec<Inline>,
    in_field_result: bool,
    para: PendingPara,
    blocks: Vec<Block>,
    current_row_cells: Vec<TableCell>,
    current_table_headers: Vec<TableRow>,
    current_table_rows: Vec<TableRow>,
    current_list_items: Vec<(usize, ListKind, ListItem)>,
    step_count: usize,
}

impl<'a> RtfParser<'a> {
    fn new(data: &'a [u8], cancel: &'a crate::engines::CancellationToken) -> Self {
        Self {
            data,
            pos: 0,
            cancel,
            stack: Vec::new(),
            state: RtfState::default(),
            fonts: HashMap::new(),
            active_font_entry: None,
            pending_hex: Vec::new(),
            pending_surrogate: None,
            skip_fallback: 0,
            meta: DocumentMeta {
                source_format: Some(DocFormat::Rtf),
                ..DocumentMeta::default()
            },
            meta_buf: String::new(),
            field_inst_buf: String::new(),
            field_url: None,
            field_result_inlines: Vec::new(),
            in_field_result: false,
            para: PendingPara::new(),
            blocks: Vec::new(),
            current_row_cells: Vec::new(),
            current_table_headers: Vec::new(),
            current_table_rows: Vec::new(),
            current_list_items: Vec::new(),
            step_count: 0,
        }
    }

    fn active_encoding(&self) -> &'static Encoding {
        self.fonts
            .get(&self.state.font_id)
            .and_then(|f| f.codepage)
            .unwrap_or(self.state.default_codepage)
    }

    fn active_is_mono(&self) -> bool {
        self.fonts
            .get(&self.state.font_id)
            .is_some_and(|f| f.is_mono)
    }

    fn flush_pending_hex(&mut self) {
        if self.pending_hex.is_empty() {
            return;
        }
        let bytes = std::mem::take(&mut self.pending_hex);
        let enc = self.active_encoding();
        let (decoded, _) = enc.decode_without_bom_handling(&bytes);
        self.emit_text(&decoded);
    }

    fn flush_pending_surrogate(&mut self) {
        if self.pending_surrogate.take().is_some() {
            self.emit_text("\u{FFFD}");
        }
    }

    fn emit_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        match self.state.destination {
            Destination::Body => {
                let is_mono = self.active_is_mono();
                if self.para.inlines.is_empty() {
                    self.para.outline_level = self.state.outline_level;
                    self.para.left_indent_twips = self.state.left_indent_twips;
                }
                if text.chars().any(|c| !c.is_whitespace()) {
                    self.para
                        .record_style(self.state.style, self.state.font_size_half_pt, is_mono);
                }
                self.para.inlines.push(Inline::Text {
                    text: text.to_string(),
                    style: self.state.style,
                });
            }
            Destination::FieldResult => {
                self.field_result_inlines.push(Inline::Text {
                    text: text.to_string(),
                    style: self.state.style,
                });
            }
            Destination::FieldInst => {
                self.field_inst_buf.push_str(text);
            }
            Destination::FontTbl => {
                if let Some((_, is_mono, _, name)) = &mut self.active_font_entry {
                    name.push_str(text);
                    if text.contains(';') {
                        if let Some((fid, mono, cp, full_name)) = self.active_font_entry.take() {
                            let clean_name = full_name.trim_end_matches(';').trim().to_ascii_lowercase();
                            let detected_mono = mono || is_mono_font_name(&clean_name);
                            self.fonts.insert(
                                fid,
                                FontInfo {
                                    is_mono: detected_mono,
                                    codepage: cp,
                                },
                            );
                        }
                    } else if is_mono_font_name(&name.to_ascii_lowercase()) {
                        *is_mono = true;
                    }
                }
            }
            Destination::InfoTitle | Destination::InfoAuthor | Destination::InfoSubject => {
                self.meta_buf.push_str(text);
            }
            Destination::ListText => {
                self.para.has_list_text = true;
            }
            Destination::Ignorable | Destination::Info | Destination::Field => {}
        }
    }

    fn emit_inline(&mut self, inline: Inline) {
        match self.state.destination {
            Destination::Body => {
                self.para.has_text = true;
                self.para.inlines.push(inline);
            }
            Destination::FieldResult => {
                self.field_result_inlines.push(inline);
            }
            Destination::FieldInst => {
                self.field_inst_buf.push_str(&inline.plain_text());
            }
            Destination::InfoTitle | Destination::InfoAuthor | Destination::InfoSubject => {
                self.meta_buf.push_str(&inline.plain_text());
            }
            _ => {}
        }
    }

    fn parse(&mut self) -> ToolkitResult<DocumentIR> {
        while self.pos < self.data.len() {
            self.step_count += 1;
            if self.step_count.is_multiple_of(512) {
                self.cancel.check()?;
            }

            let b = self.data[self.pos];
            match b {
                b'{' => {
                    self.flush_pending_hex();
                    self.pos += 1;
                    self.stack.push(self.state.clone());
                    self.state.skip_star_pending = false;
                }
                b'}' => {
                    self.flush_pending_hex();
                    self.flush_pending_surrogate();
                    self.pos += 1;
                    self.exit_destination();
                    if let Some(prev) = self.stack.pop() {
                        let keep_row_header = self.state.row_is_header;
                        let keep_default_cp = self.state.default_codepage;
                        self.state = prev;
                        if self.state.destination == Destination::Body {
                            self.state.row_is_header |= keep_row_header;
                            self.state.default_codepage = keep_default_cp;
                        }
                    }
                }
                b'\\' => {
                    self.pos += 1;
                    if self.pos >= self.data.len() {
                        break;
                    }
                    let next = self.data[self.pos];
                    if next.is_ascii_alphabetic() {
                        self.flush_pending_hex();
                        self.flush_pending_surrogate_if_not_u();
                        let (word, param) = self.read_control_word();
                        self.handle_control_word(&word, param);
                    } else {
                        self.handle_control_symbol(next);
                    }
                }
                b'\r' | b'\n' => {
                    self.pos += 1;
                }
                _ => {
                    self.pos += 1;
                    if self.skip_fallback > 0 {
                        self.skip_fallback -= 1;
                        continue;
                    }
                    self.flush_pending_surrogate();
                    if b < 0x80 {
                        self.flush_pending_hex();
                        let ch = b as char;
                        let mut buf = [0u8; 1];
                        let s = ch.encode_utf8(&mut buf);
                        self.emit_text(s);
                    } else {
                        self.pending_hex.push(b);
                    }
                }
            }
        }

        self.flush_pending_hex();
        self.flush_pending_surrogate();
        self.finalize_pending_content();

        Ok(DocumentIR {
            meta: self.meta.clone(),
            blocks: std::mem::take(&mut self.blocks),
        })
    }

    fn flush_pending_surrogate_if_not_u(&mut self) {
        if self.pos < self.data.len() && self.data[self.pos] == b'u' {
            let after_u = self.data.get(self.pos + 1).copied();
            if after_u.is_some_and(|c| c == b'-' || c.is_ascii_digit()) {
                return;
            }
        }
        self.flush_pending_surrogate();
    }

    fn exit_destination(&mut self) {
        match self.state.destination {
            Destination::InfoTitle => {
                let title = std::mem::take(&mut self.meta_buf).trim().to_string();
                if !title.is_empty() {
                    self.meta.title = Some(title);
                }
            }
            Destination::InfoAuthor => {
                let author = std::mem::take(&mut self.meta_buf).trim().to_string();
                if !author.is_empty() {
                    self.meta.author = Some(author);
                }
            }
            Destination::InfoSubject => {
                let subject = std::mem::take(&mut self.meta_buf).trim().to_string();
                if !subject.is_empty() {
                    self.meta.subject = Some(subject);
                }
            }
            Destination::FieldInst => {
                let inst = std::mem::take(&mut self.field_inst_buf);
                if let Some(url) = extract_hyperlink_url(&inst) {
                    self.field_url = Some(url);
                }
            }
            Destination::FieldResult => {
                self.in_field_result = false;
            }
            Destination::Field => {
                let url = self.field_url.take();
                let result_inlines = std::mem::take(&mut self.field_result_inlines);
                let normalized = normalize_inlines(result_inlines);
                let parent_dest = self
                    .stack
                    .last()
                    .map(|s| s.destination)
                    .unwrap_or(Destination::Body);
                let prev_dest = self.state.destination;
                self.state.destination = parent_dest;
                if let Some(url) = url {
                    self.emit_inline(Inline::Link {
                        text: if normalized.is_empty() {
                            vec![Inline::plain(url.clone())]
                        } else {
                            normalized
                        },
                        url,
                        title: None,
                    });
                } else {
                    for inline in normalized {
                        self.emit_inline(inline);
                    }
                }
                self.state.destination = prev_dest;
            }
            Destination::FontTbl => {
                if let Some((fid, mono, cp, full_name)) = self.active_font_entry.take() {
                    let clean_name = full_name.trim_end_matches(';').trim().to_ascii_lowercase();
                    let detected_mono = mono || is_mono_font_name(&clean_name);
                    self.fonts.insert(
                        fid,
                        FontInfo {
                            is_mono: detected_mono,
                            codepage: cp,
                        },
                    );
                }
            }
            _ => {}
        }
    }

    fn read_control_word(&mut self) -> (String, Option<i32>) {
        let start = self.pos;
        while self.pos < self.data.len() && self.data[self.pos].is_ascii_alphabetic() {
            self.pos += 1;
        }
        let word = String::from_utf8_lossy(&self.data[start..self.pos]).into_owned();

        let mut negative = false;
        let num_start = self.pos;
        if self.pos < self.data.len() && self.data[self.pos] == b'-' {
            negative = true;
            self.pos += 1;
        }
        let digits_start = self.pos;
        while self.pos < self.data.len() && self.data[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        let param = if self.pos > digits_start {
            let digits = std::str::from_utf8(&self.data[digits_start..self.pos]).ok();
            digits.and_then(|d| {
                d.parse::<i32>()
                    .ok()
                    .map(|v| if negative { -v } else { v })
            })
        } else {
            self.pos = num_start;
            None
        };

        // Single trailing space is a control-word delimiter.
        if self.pos < self.data.len() && self.data[self.pos] == b' ' {
            self.pos += 1;
        }

        (word, param)
    }

    fn handle_control_symbol(&mut self, sym: u8) {
        self.pos += 1;
        match sym {
            b'*' => {
                self.state.skip_star_pending = true;
            }
            b'\'' => {
                let Some(hex_slice) = self.data.get(self.pos..self.pos + 2) else {
                    return;
                };
                self.pos += 2;
                if self.skip_fallback > 0 {
                    self.skip_fallback -= 1;
                    return;
                }
                if let Some(byte) = parse_hex_byte(hex_slice) {
                    self.flush_pending_surrogate();
                    self.pending_hex.push(byte);
                }
            }
            b'\\' => self.emit_literal_symbol("\\"),
            b'{' => self.emit_literal_symbol("{"),
            b'}' => self.emit_literal_symbol("}"),
            b'~' => self.emit_literal_symbol("\u{00A0}"),
            b'_' => self.emit_literal_symbol("-"),
            b'-' => {}
            b'\r' | b'\n' if self.state.destination == Destination::Body => {
                self.flush_pending_hex();
                self.flush_paragraph();
            }
            b'\r' | b'\n' => {}
            _ => {}
        }
    }

    fn emit_literal_symbol(&mut self, s: &str) {
        if self.skip_fallback > 0 {
            self.skip_fallback -= 1;
            return;
        }
        self.flush_pending_hex();
        self.flush_pending_surrogate();
        self.emit_text(s);
    }

    fn handle_control_word(&mut self, word: &str, param: Option<i32>) {
        // Handle \* ignorable destination markers first.
        if self.state.skip_star_pending {
            self.state.skip_star_pending = false;
            if word == "fldinst" {
                self.state.destination = Destination::FieldInst;
                self.field_inst_buf.clear();
                return;
            }
            if word == "listtext" || word == "pntext" {
                self.state.destination = Destination::ListText;
                return;
            }
            self.state.destination = Destination::Ignorable;
            return;
        }

        // Destination switchers
        match word {
            "fonttbl" => {
                self.state.destination = Destination::FontTbl;
                return;
            }
            "colortbl" | "stylesheet" | "listtable" | "listoverridetable" | "revtbl"
            | "rsidtbl" | "generator" | "themedata" | "colorschememapping" | "datastore"
            | "pict" | "object" | "header" | "headerl" | "headerr" | "headerf" | "footer"
            | "footerl" | "footerr" | "footerf" | "xmlnstbl" | "mmathPr" | "filetbl" => {
                self.state.destination = Destination::Ignorable;
                return;
            }
            "info" => {
                self.state.destination = Destination::Info;
                return;
            }
            "title" if self.state.destination == Destination::Info => {
                self.state.destination = Destination::InfoTitle;
                self.meta_buf.clear();
                return;
            }
            "author" if self.state.destination == Destination::Info => {
                self.state.destination = Destination::InfoAuthor;
                self.meta_buf.clear();
                return;
            }
            "subject" if self.state.destination == Destination::Info => {
                self.state.destination = Destination::InfoSubject;
                self.meta_buf.clear();
                return;
            }
            "field" if self.state.destination == Destination::Body => {
                self.state.destination = Destination::Field;
                self.field_url = None;
                self.field_result_inlines.clear();
                self.field_inst_buf.clear();
                return;
            }
            "fldinst" if self.state.destination == Destination::Field => {
                self.state.destination = Destination::FieldInst;
                self.field_inst_buf.clear();
                return;
            }
            "fldrslt" if self.state.destination == Destination::Field => {
                self.state.destination = Destination::FieldResult;
                self.in_field_result = true;
                return;
            }
            "listtext" | "pntext" if self.state.destination == Destination::Body => {
                self.state.destination = Destination::ListText;
                return;
            }
            _ => {}
        }

        // Handle font table metadata entries
        if self.state.destination == Destination::FontTbl {
            match word {
                "f" => {
                    if let Some((fid, mono, cp, full_name)) = self.active_font_entry.take() {
                        let clean_name = full_name.trim_end_matches(';').trim().to_ascii_lowercase();
                        let detected_mono = mono || is_mono_font_name(&clean_name);
                        self.fonts.insert(
                            fid,
                            FontInfo {
                                is_mono: detected_mono,
                                codepage: cp,
                            },
                        );
                    }
                    self.active_font_entry = Some((param.unwrap_or(0), false, None, String::new()));
                }
                "fmodern" => {
                    if let Some((_, mono, _, _)) = &mut self.active_font_entry {
                        *mono = true;
                    }
                }
                "cpg" => {
                    if let Some(cp) = param.and_then(encoding_for_codepage) {
                        if let Some((_, _, slot, _)) = &mut self.active_font_entry {
                            *slot = Some(cp);
                        }
                    }
                }
                "fcharset" => {
                    if let Some(cp) = param.and_then(encoding_for_charset) {
                        if let Some((_, _, slot, _)) = &mut self.active_font_entry {
                            if slot.is_none() {
                                *slot = Some(cp);
                            }
                        }
                    }
                }
                _ => {}
            }
            return;
        }

        if matches!(self.state.destination, Destination::Ignorable | Destination::Info) {
            return;
        }

        match word {
            "ansicpg" => {
                if let Some(cp) = param.and_then(encoding_for_codepage) {
                    self.state.default_codepage = cp;
                }
            }
            "mac" => self.state.default_codepage = encoding_rs::MACINTOSH,
            "uc" => self.state.uc = param.unwrap_or(1).max(0) as usize,
            "u" => {
                if let Some(raw_n) = param {
                    let unit = if raw_n < 0 {
                        (raw_n as i64 + 65536) as u16
                    } else {
                        raw_n as u16
                    };
                    self.handle_unicode_unit(unit);
                    self.skip_fallback = self.state.uc;
                }
            }
            "plain" => {
                self.state.style = TextStyle::default();
                self.state.font_size_half_pt = 24;
                self.state.font_id = 0;
            }
            "pard" => {
                self.state.in_table = false;
                self.state.outline_level = None;
                self.state.left_indent_twips = 0;
                self.para.outline_level = None;
                self.para.left_indent_twips = 0;
            }
            "f" => self.state.font_id = param.unwrap_or(0),
            "fs" => {
                if let Some(sz) = param.filter(|&v| v > 0) {
                    self.state.font_size_half_pt = sz as u32;
                }
            }
            "b" => self.state.style.bold = param.unwrap_or(1) != 0,
            "i" => self.state.style.italic = param.unwrap_or(1) != 0,
            "ul" => self.state.style.underline = param.unwrap_or(1) != 0,
            "ulnone" | "ul0" => self.state.style.underline = false,
            "strike" => self.state.style.strikethrough = param.unwrap_or(1) != 0,
            "super" => {
                self.state.style.superscript = true;
                self.state.style.subscript = false;
            }
            "sub" => {
                self.state.style.subscript = true;
                self.state.style.superscript = false;
            }
            "nosupersub" => {
                self.state.style.superscript = false;
                self.state.style.subscript = false;
            }
            "outlinelevel" => {
                if let Some(lvl) = param.filter(|&v| (0..=5).contains(&v)) {
                    self.state.outline_level = Some(lvl as u8);
                    self.para.outline_level = Some(lvl as u8);
                } else {
                    self.state.outline_level = None;
                }
            }
            "li" => {
                self.state.left_indent_twips = param.unwrap_or(0).max(0);
                self.para.left_indent_twips = self.state.left_indent_twips;
            }
            "trowd" => {
                self.flush_pending_list();
                self.flush_paragraph_if_not_table();
                self.state.row_is_header = false;
            }
            "trhdr" => self.state.row_is_header = true,
            "intbl" => self.state.in_table = true,
            "cell" => {
                self.finish_table_cell();
            }
            "row" => {
                self.finish_table_row();
            }
            "par" => {
                if self.state.destination == Destination::Body {
                    if self.state.in_table {
                        if !self.para.is_empty() {
                            self.emit_inline(Inline::LineBreak);
                        }
                    } else {
                        self.flush_paragraph();
                    }
                }
            }
            "line" => self.emit_inline(Inline::LineBreak),
            "tab" => self.emit_text("\t"),
            "page" => {
                if self.state.destination == Destination::Body {
                    self.flush_paragraph();
                    self.flush_pending_list();
                    self.flush_pending_table();
                    self.blocks.push(Block::PageBreak);
                }
            }
            "emdash" => self.emit_text("\u{2014}"),
            "endash" => self.emit_text("\u{2013}"),
            "lquote" => self.emit_text("\u{2018}"),
            "rquote" => self.emit_text("\u{2019}"),
            "ldblquote" => self.emit_text("\u{201C}"),
            "rdblquote" => self.emit_text("\u{201D}"),
            "bullet" => self.emit_text("\u{2022}"),
            "enspace" | "emspace" | "qmspace" => self.emit_text(" "),
            _ => {}
        }
    }

    fn handle_unicode_unit(&mut self, unit: u16) {
        if (0xD800..=0xDBFF).contains(&unit) {
            self.flush_pending_surrogate();
            self.pending_surrogate = Some(unit);
            return;
        }
        if (0xDC00..=0xDFFF).contains(&unit) {
            if let Some(hi) = self.pending_surrogate.take() {
                let decoded: String = char::decode_utf16([hi, unit])
                    .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
                    .collect();
                self.emit_text(&decoded);
            } else {
                self.emit_text("\u{FFFD}");
            }
            return;
        }
        self.flush_pending_surrogate();
        let ch = char::from_u32(unit as u32).unwrap_or(char::REPLACEMENT_CHARACTER);
        let mut buf = [0u8; 4];
        self.emit_text(ch.encode_utf8(&mut buf));
    }

    fn flush_paragraph_if_not_table(&mut self) {
        if !self.para.is_empty() && !self.state.in_table {
            self.flush_paragraph();
        }
    }

    fn finish_table_cell(&mut self) {
        let inlines = trim_inlines(normalize_inlines(std::mem::take(&mut self.para.inlines)));
        self.para.reset();
        let blocks = if inlines_have_visible_content(&inlines) {
            vec![Block::Paragraph(inlines)]
        } else {
            Vec::new()
        };
        self.current_row_cells.push(TableCell {
            blocks,
            is_header: self.state.row_is_header,
            colspan: 1,
            rowspan: 1,
        });
    }

    fn finish_table_row(&mut self) {
        if !self.para.is_empty() {
            self.finish_table_cell();
        }
        if self.current_row_cells.is_empty() {
            return;
        }
        let cells = std::mem::take(&mut self.current_row_cells);
        let row = TableRow { cells };
        if self.state.row_is_header {
            self.current_table_headers.push(row);
        } else {
            self.current_table_rows.push(row);
        }
        self.state.row_is_header = false;
        self.state.in_table = false;
    }

    fn flush_pending_table(&mut self) {
        if !self.current_row_cells.is_empty() {
            self.finish_table_row();
        }
        if self.current_table_headers.is_empty() && self.current_table_rows.is_empty() {
            return;
        }
        let headers = std::mem::take(&mut self.current_table_headers);
        let rows = std::mem::take(&mut self.current_table_rows);
        let col_count = headers
            .iter()
            .chain(rows.iter())
            .map(|r| r.cells.len())
            .max()
            .unwrap_or(0);
        self.blocks.push(Block::Table(TableBlock {
            headers,
            rows,
            alignments: vec![crate::ir::TableAlignment::Auto; col_count],
        }));
    }

    fn flush_pending_list(&mut self) {
        if self.current_list_items.is_empty() {
            return;
        }
        let entries = std::mem::take(&mut self.current_list_items);
        let blocks = build_nested_lists(&entries, 0, entries[0].0).0;
        self.blocks.extend(blocks);
    }

    fn flush_paragraph(&mut self) {
        if self.para.is_empty() {
            self.para.reset();
            return;
        }

        let outline_level = self.para.outline_level;
        let uniform_size = self.para.uniform_font_size.unwrap_or(0);
        let uniform_bold = self.para.uniform_bold;
        let uniform_mono = self.para.uniform_mono;
        let left_indent = self.para.left_indent_twips;
        let has_list_text = self.para.has_list_text;
        let raw_inlines = std::mem::take(&mut self.para.inlines);
        self.para.reset();

        let normalized = normalize_inlines(raw_inlines);
        let cleaned = trim_inlines(normalized);
        if !inlines_have_visible_content(&cleaned) {
            return;
        }

        // Flush any open table before emitting a normal paragraph.
        self.flush_pending_table();

        // Check for list item prefixes (e.g. "\u{2022}\tItem" or "1.\tItem").
        if let Some((kind, stripped_inlines)) = strip_rtf_list_marker(&cleaned, has_list_text) {
            let depth = ((left_indent / 360).max(0)) as usize;
            self.current_list_items.push((
                depth,
                kind,
                ListItem {
                    blocks: vec![Block::Paragraph(stripped_inlines)],
                },
            ));
            return;
        }

        self.flush_pending_list();

        // Check for explicit outline heading level or clear heading font sizing.
        if let Some(level_idx) = outline_level {
            self.blocks.push(Block::Heading {
                level: (level_idx + 1).clamp(1, 6),
                inlines: cleaned,
            });
            return;
        }
        if uniform_size >= 40 {
            self.blocks.push(Block::Heading {
                level: 1,
                inlines: cleaned,
            });
            return;
        }
        if uniform_size >= 34 {
            self.blocks.push(Block::Heading {
                level: 2,
                inlines: cleaned,
            });
            return;
        }
        if uniform_size >= 28 && uniform_bold {
            self.blocks.push(Block::Heading {
                level: 3,
                inlines: cleaned,
            });
            return;
        }

        // Monospace paragraphs map cleanly to code blocks.
        if uniform_mono && self.fonts.values().any(|f| f.is_mono) {
            let code = crate::ir::inlines_plain_text(&cleaned);
            self.blocks.push(Block::CodeBlock {
                language: None,
                code,
            });
            return;
        }

        // Indented plain paragraphs represent blockquotes cleanly.
        if left_indent >= 720 {
            self.blocks
                .push(Block::BlockQuote(vec![Block::Paragraph(cleaned)]));
            return;
        }

        self.blocks.push(Block::Paragraph(cleaned));
    }

    fn finalize_pending_content(&mut self) {
        if self.state.in_table && !self.para.is_empty() {
            self.finish_table_cell();
        } else {
            self.flush_paragraph();
        }
        self.flush_pending_table();
        self.flush_pending_list();
    }
}

fn build_nested_lists(
    entries: &[(usize, ListKind, ListItem)],
    start_idx: usize,
    base_depth: usize,
) -> (Vec<Block>, usize) {
    let mut blocks = Vec::new();
    let mut i = start_idx;

    while i < entries.len() {
        let (depth, kind, _) = entries[i];
        if depth < base_depth {
            break;
        }
        let current_depth = depth;
        let current_kind = kind;
        let mut items: Vec<ListItem> = Vec::new();

        while i < entries.len() {
            let (d, k, ref item) = entries[i];
            if d < current_depth {
                break;
            }
            if d > current_depth {
                let (nested, next_i) = build_nested_lists(entries, i, d);
                if let Some(last) = items.last_mut() {
                    last.blocks.extend(nested);
                } else {
                    blocks.extend(nested);
                }
                i = next_i;
                continue;
            }
            if !same_list_family(k, current_kind) {
                break;
            }
            items.push(item.clone());
            i += 1;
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

fn same_list_family(a: ListKind, b: ListKind) -> bool {
    matches!(
        (a, b),
        (ListKind::Unordered, ListKind::Unordered)
            | (ListKind::Ordered { .. }, ListKind::Ordered { .. })
    )
}

fn strip_rtf_list_marker(inlines: &[Inline], has_list_text: bool) -> Option<(ListKind, Vec<Inline>)> {
    let Some(Inline::Text { text, style }) = inlines.first() else {
        return None;
    };

    for bullet in ["\u{2022}\t", "\u{2022} ", "-\t", "*\t", "▪\t", "▪ "] {
        if let Some(rest) = text.strip_prefix(bullet) {
            return Some((ListKind::Unordered, replace_first_text(inlines, rest, *style)));
        }
    }

    let digit_end = text
        .char_indices()
        .find(|(_, ch)| !ch.is_ascii_digit())
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    if digit_end > 0 {
        let after_digits = &text[digit_end..];
        let rest_opt = after_digits
            .strip_prefix(".\t")
            .or_else(|| after_digits.strip_prefix(")\t"))
            .or_else(|| {
                if has_list_text {
                    after_digits
                        .strip_prefix(". ")
                        .or_else(|| after_digits.strip_prefix(") "))
                } else {
                    None
                }
            });
        if let Some(rest) = rest_opt {
            if let Ok(start) = text[..digit_end].parse::<u32>() {
                return Some((
                    ListKind::Ordered { start },
                    replace_first_text(inlines, rest, *style),
                ));
            }
        }
    }

    None
}

fn replace_first_text(inlines: &[Inline], rest: &str, style: TextStyle) -> Vec<Inline> {
    let mut out = Vec::with_capacity(inlines.len());
    if !rest.is_empty() {
        out.push(Inline::Text {
            text: rest.to_string(),
            style,
        });
    }
    out.extend(inlines.iter().skip(1).cloned());
    normalize_inlines(out)
}

fn is_mono_font_name(name: &str) -> bool {
    name.contains("courier")
        || name.contains("consolas")
        || name.contains("menlo")
        || name.contains("monaco")
        || name.contains("mono")
        || name.contains("lucide console")
        || name.contains("lucida console")
}

fn parse_hex_byte(bytes: &[u8]) -> Option<u8> {
    let s = std::str::from_utf8(bytes).ok()?;
    u8::from_str_radix(s, 16).ok()
}

fn encoding_for_codepage(cpg: i32) -> Option<&'static Encoding> {
    match cpg {
        65001 => Some(encoding_rs::UTF_8),
        1250 => Some(encoding_rs::WINDOWS_1250),
        1251 => Some(encoding_rs::WINDOWS_1251),
        1252 => Some(encoding_rs::WINDOWS_1252),
        1253 => Some(encoding_rs::WINDOWS_1253),
        1254 => Some(encoding_rs::WINDOWS_1254),
        1255 => Some(encoding_rs::WINDOWS_1255),
        1256 => Some(encoding_rs::WINDOWS_1256),
        1257 => Some(encoding_rs::WINDOWS_1257),
        1258 => Some(encoding_rs::WINDOWS_1258),
        874 => Some(encoding_rs::WINDOWS_874),
        932 => Some(encoding_rs::SHIFT_JIS),
        936 => Some(encoding_rs::GBK),
        949 => Some(encoding_rs::EUC_KR),
        950 => Some(encoding_rs::BIG5),
        _ => None,
    }
}

fn encoding_for_charset(charset: i32) -> Option<&'static Encoding> {
    match charset {
        0 => Some(encoding_rs::WINDOWS_1252),
        128 => Some(encoding_rs::SHIFT_JIS),
        129 => Some(encoding_rs::EUC_KR),
        134 => Some(encoding_rs::GBK),
        136 => Some(encoding_rs::BIG5),
        161 => Some(encoding_rs::WINDOWS_1253),
        162 => Some(encoding_rs::WINDOWS_1254),
        163 => Some(encoding_rs::WINDOWS_1258),
        177 => Some(encoding_rs::WINDOWS_1255),
        178 => Some(encoding_rs::WINDOWS_1256),
        186 => Some(encoding_rs::WINDOWS_1257),
        204 => Some(encoding_rs::WINDOWS_1251),
        222 => Some(encoding_rs::WINDOWS_874),
        238 => Some(encoding_rs::WINDOWS_1250),
        _ => None,
    }
}

fn extract_hyperlink_url(inst: &str) -> Option<String> {
    let upper = inst.to_ascii_uppercase();
    let idx = upper.find("HYPERLINK")?;
    let rest = inst[idx + "HYPERLINK".len()..].trim();
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        let url = quoted[..end].trim();
        return (!url.is_empty()).then(|| url.to_string());
    }
    let token = rest.split_whitespace().next()?;
    let trimmed = token.trim_matches('"');
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn render_rtf_document(doc: &DocumentIR, ctx: &ConversionContext<'_>) -> ToolkitResult<String> {
    let mut out = String::new();
    out.push_str("{\\rtf1\\ansi\\ansicpg1252\\deff0\\uc1\n");
    out.push_str("{\\fonttbl{\\f0\\fswiss\\fcharset0 Helvetica;}{\\f1\\fmodern\\fcharset0 Courier New;}}\n");
    out.push_str("{\\colortbl;\\red0\\green0\\blue0;\\red4\\green120\\blue87;\\red100\\green116\\blue139;}\n");

    if doc.meta.title.is_some() || doc.meta.author.is_some() || doc.meta.subject.is_some() {
        out.push_str("{\\info");
        if let Some(title) = doc.meta.title.as_deref().filter(|s| !s.is_empty()) {
            out.push_str("{\\title ");
            escape_rtf_text(title, &mut out);
            out.push('}');
        }
        if let Some(author) = doc.meta.author.as_deref().filter(|s| !s.is_empty()) {
            out.push_str("{\\author ");
            escape_rtf_text(author, &mut out);
            out.push('}');
        }
        if let Some(subject) = doc.meta.subject.as_deref().filter(|s| !s.is_empty()) {
            out.push_str("{\\subject ");
            escape_rtf_text(subject, &mut out);
            out.push('}');
        }
        out.push_str("}\n");
    }

    for block in &doc.blocks {
        ctx.cancel.check()?;
        render_block(block, 0, &mut out);
    }

    out.push_str("}\n");
    Ok(out)
}

fn render_block(block: &Block, quote_depth: usize, out: &mut String) {
    let quote_indent = quote_depth * 720;
    match block {
        Block::Heading { level, inlines } => {
            let clamped = (*level).clamp(1, 6);
            let font_size = match clamped {
                1 => 44,
                2 => 36,
                3 => 30,
                4 => 26,
                _ => 24,
            };
            let outline = clamped - 1;
            out.push_str(&format!(
                "\\pard\\sa160\\sb200\\outlinelevel{outline}"
            ));
            if quote_indent > 0 {
                out.push_str(&format!("\\li{quote_indent}"));
            }
            out.push_str(&format!("\\f0\\b\\fs{font_size} "));
            render_inlines(inlines, TextStyle { bold: true, ..TextStyle::default() }, out);
            out.push_str("\\par\n");
        }
        Block::Paragraph(inlines) => {
            out.push_str("\\pard\\sa120");
            if quote_indent > 0 {
                out.push_str(&format!("\\li{quote_indent}"));
            }
            out.push_str("\\f0\\fs24 ");
            render_inlines(inlines, TextStyle::default(), out);
            out.push_str("\\par\n");
        }
        Block::BlockQuote(blocks) => {
            for inner in blocks {
                render_block(inner, quote_depth + 1, out);
            }
        }
        Block::List { kind, items } => {
            render_list(*kind, items, 0, quote_depth, out);
        }
        Block::Table(table) => {
            render_table(table, out);
        }
        Block::CodeBlock { code, .. } => {
            out.push_str("\\pard\\sa120\\sb120");
            if quote_indent > 0 {
                out.push_str(&format!("\\li{quote_indent}"));
            }
            out.push_str("\\f1\\fs20 ");
            let trimmed = code.trim_end_matches('\n');
            for (idx, line) in trimmed.split('\n').enumerate() {
                if idx > 0 {
                    out.push_str("\\line ");
                }
                escape_rtf_text(line, out);
            }
            out.push_str("\\par\n");
        }
        Block::MathBlock { latex } => {
            out.push_str("\\pard\\qc\\sa120\\sb120\\f0\\fs24 ");
            escape_rtf_text(latex.trim(), out);
            out.push_str("\\par\n");
        }
        Block::Image(img) => {
            out.push_str("\\pard\\sa120\\f0\\fs22\\cf3 ");
            let label = if img.alt.trim().is_empty() {
                "[Image]".to_string()
            } else {
                format!("[Image: {}]", img.alt.trim())
            };
            escape_rtf_text(&label, out);
            out.push_str("\\cf1\\par\n");
        }
        Block::HorizontalRule => {
            out.push_str("\\pard\\brdrb\\brdrs\\brdrw10\\brsp20\\sa120\\par\n");
        }
        Block::PageBreak => {
            out.push_str("\\pard\\page\\par\n");
        }
    }
}

fn render_list(
    kind: ListKind,
    items: &[ListItem],
    depth: usize,
    quote_depth: usize,
    out: &mut String,
) {
    let indent = quote_depth * 720 + depth * 360;
    for (idx, item) in items.iter().enumerate() {
        let marker = match kind {
            ListKind::Unordered => "\\bullet\\tab ".to_string(),
            ListKind::Ordered { start } => {
                format!("{}.\\tab ", start.saturating_add(idx as u32))
            }
        };

        let mut first_para_emitted = false;
        for block in &item.blocks {
            match block {
                Block::List {
                    kind: nested_kind,
                    items: nested_items,
                } => {
                    render_list(*nested_kind, nested_items, depth + 1, quote_depth, out);
                }
                Block::Paragraph(inlines) => {
                    out.push_str(&format!("\\pard\\li{indent}\\sa60\\f0\\fs24 "));
                    if !first_para_emitted {
                        out.push_str(&marker);
                        first_para_emitted = true;
                    }
                    render_inlines(inlines, TextStyle::default(), out);
                    out.push_str("\\par\n");
                }
                other => {
                    if !first_para_emitted {
                        out.push_str(&format!("\\pard\\li{indent}\\sa60\\f0\\fs24 {marker}\\par\n"));
                        first_para_emitted = true;
                    }
                    render_block(other, quote_depth, out);
                }
            }
        }
    }
}

fn render_table(table: &TableBlock, out: &mut String) {
    let col_count = table
        .headers
        .iter()
        .chain(table.rows.iter())
        .map(|row| row.cells.len())
        .max()
        .unwrap_or(0);
    if col_count == 0 {
        return;
    }

    let total_width = 9360usize; // ~6.5 in content width in twips
    let col_width = (total_width / col_count).max(720);

    for row in &table.headers {
        render_table_row(row, col_count, col_width, true, out);
    }
    for row in &table.rows {
        render_table_row(row, col_count, col_width, false, out);
    }
}

fn render_table_row(
    row: &TableRow,
    col_count: usize,
    col_width: usize,
    is_header: bool,
    out: &mut String,
) {
    out.push_str("\\trowd\\trgaph108");
    if is_header {
        out.push_str("\\trhdr");
    }
    for col in 0..col_count {
        let right_edge = (col + 1) * col_width;
        out.push_str(&format!("\\cellx{right_edge}"));
    }
    out.push('\n');
    for col in 0..col_count {
        out.push_str("\\pard\\intbl\\f0\\fs22 ");
        let base_style = if is_header {
            TextStyle {
                bold: true,
                ..TextStyle::default()
            }
        } else {
            TextStyle::default()
        };
        if is_header {
            out.push_str("\\b ");
        }
        if let Some(cell) = row.cells.get(col) {
            let inlines = cell_inlines(cell);
            render_inlines(&inlines, base_style, out);
        }
        if is_header {
            out.push_str("\\b0 ");
        }
        out.push_str("\\cell");
    }
    out.push_str("\\row\n");
}

fn render_inlines(inlines: &[Inline], base_style: TextStyle, out: &mut String) {
    for inline in inlines {
        match inline {
            Inline::Text { text, style } => {
                let mut open = String::new();
                let mut close = String::new();
                if style.bold && !base_style.bold {
                    open.push_str("\\b ");
                    close.push_str("\\b0 ");
                }
                if style.italic && !base_style.italic {
                    open.push_str("\\i ");
                    close.push_str("\\i0 ");
                }
                if style.underline && !base_style.underline {
                    open.push_str("\\ul ");
                    close.push_str("\\ulnone ");
                }
                if style.strikethrough && !base_style.strikethrough {
                    open.push_str("\\strike ");
                    close.push_str("\\strike0 ");
                }
                if style.superscript && !base_style.superscript {
                    open.push_str("\\super ");
                    close.push_str("\\nosupersub ");
                }
                if style.subscript && !base_style.subscript {
                    open.push_str("\\sub ");
                    close.push_str("\\nosupersub ");
                }
                out.push_str(&open);
                escape_rtf_text(text, out);
                out.push_str(&close);
            }
            Inline::Code(code) => {
                out.push_str("{\\f1\\fs22 ");
                escape_rtf_text(code, out);
                out.push('}');
            }
            Inline::MathInline(latex) => {
                escape_rtf_text(latex, out);
            }
            Inline::Link { text, url, .. } => {
                out.push_str("{\\field{\\*\\fldinst {HYPERLINK \"");
                escape_rtf_text(url, out);
                out.push_str("\"}}{\\fldrslt {\\cf2\\ul ");
                render_inlines(text, TextStyle { underline: true, ..base_style }, out);
                out.push_str("}}}");
            }
            Inline::Image(img) => {
                let label = if img.alt.trim().is_empty() {
                    "[Image]".to_string()
                } else {
                    format!("[Image: {}]", img.alt.trim())
                };
                escape_rtf_text(&label, out);
            }
            Inline::LineBreak => out.push_str("\\line "),
        }
    }
}

fn escape_rtf_text(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            '\t' => out.push_str("\\tab "),
            '\n' => out.push_str("\\line "),
            '\r' => {}
            c if c.is_ascii() => out.push(c),
            c => {
                let mut utf16 = [0u16; 2];
                for &mut unit in c.encode_utf16(&mut utf16) {
                    let signed = unit as i16;
                    out.push_str(&format!("\\u{signed}?"));
                }
            }
        }
    }
}
