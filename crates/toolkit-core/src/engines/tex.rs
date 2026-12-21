use std::io::Write;

use crate::engines::text_util::{
    cell_inlines, decode_text_bytes, infer_mime_from_path, inlines_have_visible_content,
    normalize_inlines, normalize_line_endings, read_all_bytes, trim_inlines,
};
use crate::engines::{ConversionContext, DocumentReader, DocumentWriter, ReadSeek};
use crate::error::ToolkitResult;
use crate::formats::DocFormat;
use crate::ir::{
    Block, DocumentIR, DocumentMeta, EmbeddedImage, Inline, ListItem, ListKind, TableAlignment,
    TableBlock, TableCell, TableRow, TextStyle,
};

pub struct LatexReader;

impl DocumentReader for LatexReader {
    fn format(&self) -> DocFormat {
        DocFormat::Tex
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<DocumentIR> {
        let bytes = read_all_bytes(input, ctx.cancel)?;
        let decoded = decode_text_bytes(&bytes);
        let normalized = normalize_line_endings(&decoded);

        let (preamble, body) = split_preamble_and_body(&normalized);
        let mut meta = DocumentMeta {
            source_format: Some(DocFormat::Tex),
            ..DocumentMeta::default()
        };
        if let Some(pre) = preamble {
            extract_preamble_meta(pre, &mut meta);
        }

        let has_chapter = body.contains("\\chapter{") || body.contains("\\chapter*{");
        let mut parser = LatexParser::new(body, has_chapter, ctx.cancel);
        let blocks = parser.parse_blocks(None)?;
        Ok(DocumentIR { meta, blocks })
    }
}

pub struct LatexWriter;

impl DocumentWriter for LatexWriter {
    fn format(&self) -> DocFormat {
        DocFormat::Tex
    }

    fn write(
        &self,
        doc: &DocumentIR,
        output: &mut dyn Write,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<()> {
        let tex = render_latex_document(doc, ctx)?;
        output.write_all(tex.as_bytes())?;
        Ok(())
    }
}

fn split_preamble_and_body(text: &str) -> (Option<&str>, &str) {
    let Some(begin_idx) = text.find("\\begin{document}") else {
        return (None, text);
    };
    let preamble = &text[..begin_idx];
    let after_begin = &text[begin_idx + "\\begin{document}".len()..];
    let body = if let Some(end_idx) = after_begin.rfind("\\end{document}") {
        &after_begin[..end_idx]
    } else {
        after_begin
    };
    (Some(preamble), body)
}

fn extract_preamble_meta(preamble: &str, meta: &mut DocumentMeta) {
    let cleaned = strip_comments(preamble);
    if let Some(title) = extract_command_arg(&cleaned, "title") {
        let plain = render_meta_arg_plain(&title);
        if !plain.is_empty() {
            meta.title = Some(plain);
        }
    }
    if let Some(author) = extract_command_arg(&cleaned, "author") {
        let plain = render_meta_arg_plain(&author);
        if !plain.is_empty() {
            meta.author = Some(plain);
        }
    }
}

fn strip_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.split('\n') {
        let bytes = line.as_bytes();
        let mut i = 0;
        let mut cut = bytes.len();
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'%' {
                cut = i;
                break;
            }
            i += 1;
        }
        out.push_str(&line[..cut]);
        out.push('\n');
    }
    out
}

fn extract_command_arg(text: &str, cmd: &str) -> Option<String> {
    let needle = format!("\\{cmd}");
    let mut search_from = 0;
    while let Some(rel) = text[search_from..].find(&needle) {
        let start = search_from + rel;
        let after = start + needle.len();
        let next_ch = text[after..].chars().next();
        if next_ch.is_some_and(|c| c.is_ascii_alphabetic()) {
            search_from = after;
            continue;
        }
        let mut scanner = Scanner::new(&text[after..]);
        scanner.skip_ws();
        if scanner.peek() == Some('[') {
            let _ = scanner.read_delimited('[', ']');
            scanner.skip_ws();
        }
        if scanner.peek() == Some('{') {
            return scanner.read_delimited('{', '}');
        }
        search_from = after;
    }
    None
}

fn render_meta_arg_plain(raw: &str) -> String {
    let cancel = crate::engines::CancellationToken::new();
    let mut parser = LatexParser::new(raw, false, &cancel);
    if let Ok(inlines) = parser.parse_inlines(TextStyle::default()) {
        crate::ir::inlines_plain_text(&inlines).trim().to_string()
    } else {
        raw.trim().to_string()
    }
}

struct Scanner<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> Scanner<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.src.len()
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.peek() {
            if ch.is_ascii_whitespace() {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn read_command_name(&mut self) -> String {
        let start = self.pos;
        if let Some(ch) = self.peek() {
            if ch.is_ascii_alphabetic() || ch == '@' {
                while let Some(c) = self.peek() {
                    if c.is_ascii_alphabetic() || c == '@' {
                        self.pos += c.len_utf8();
                    } else {
                        break;
                    }
                }
            } else {
                self.pos += ch.len_utf8();
            }
        }
        self.src[start..self.pos].to_string()
    }

    fn read_delimited(&mut self, open: char, close: char) -> Option<String> {
        if self.peek() != Some(open) {
            return None;
        }
        self.bump();
        let start = self.pos;
        let mut depth = 1usize;
        while let Some(ch) = self.bump() {
            if ch == '\\' {
                let _ = self.bump();
                continue;
            }
            if ch == '%' {
                while let Some(c) = self.bump() {
                    if c == '\n' {
                        break;
                    }
                }
                continue;
            }
            if ch == open {
                depth += 1;
            } else if ch == close {
                depth -= 1;
                if depth == 0 {
                    let end = self.pos - close.len_utf8();
                    return Some(self.src[start..end].to_string());
                }
            }
        }
        Some(self.src[start..].to_string())
    }

    fn read_until(&mut self, delim: &str) -> Option<String> {
        let rel = self.rest().find(delim)?;
        let content = self.rest()[..rel].to_string();
        self.pos += rel + delim.len();
        Some(content)
    }

    fn read_until_unescaped_char(&mut self, target: char) -> Option<String> {
        let start = self.pos;
        while let Some(ch) = self.bump() {
            if ch == '\\' {
                let _ = self.bump();
                continue;
            }
            if ch == '%' {
                while let Some(c) = self.bump() {
                    if c == '\n' {
                        break;
                    }
                }
                continue;
            }
            if ch == target {
                let end = self.pos - target.len_utf8();
                return Some(self.src[start..end].to_string());
            }
        }
        None
    }
}

struct LatexParser<'a> {
    scanner: Scanner<'a>,
    has_chapter: bool,
    cancel: &'a crate::engines::CancellationToken,
    image_counter: usize,
    step_count: usize,
}

impl<'a> LatexParser<'a> {
    fn new(
        src: &'a str,
        has_chapter: bool,
        cancel: &'a crate::engines::CancellationToken,
    ) -> Self {
        Self {
            scanner: Scanner::new(src),
            has_chapter,
            cancel,
            image_counter: 0,
            step_count: 0,
        }
    }

    fn tick(&mut self) -> ToolkitResult<()> {
        self.step_count += 1;
        if self.step_count.is_multiple_of(256) {
            self.cancel.check()?;
        }
        Ok(())
    }

    fn section_level(&self, cmd: &str) -> Option<u8> {
        let base = match cmd {
            "chapter" => return Some(1),
            "section" => 1,
            "subsection" => 2,
            "subsubsection" => 3,
            "paragraph" => 4,
            "subparagraph" => 5,
            _ => return None,
        };
        let shift = u8::from(self.has_chapter);
        Some((base + shift).min(6))
    }

    fn parse_blocks(&mut self, stop_env: Option<&str>) -> ToolkitResult<Vec<Block>> {
        let mut blocks = Vec::new();
        let mut inlines: Vec<Inline> = Vec::new();
        let style = TextStyle::default();

        while !self.scanner.is_eof() {
            self.tick()?;
            let ch = match self.scanner.peek() {
                Some(c) => c,
                None => break,
            };

            match ch {
                '%' => {
                    while let Some(c) = self.scanner.bump() {
                        if c == '\n' {
                            break;
                        }
                    }
                }
                '\n' => {
                    let saved = self.scanner.pos;
                    let mut newlines = 0usize;
                    while let Some(c) = self.scanner.peek() {
                        if c == '\n' {
                            newlines += 1;
                            self.scanner.bump();
                        } else if c == ' ' || c == '\t' {
                            self.scanner.bump();
                        } else {
                            break;
                        }
                    }
                    if newlines >= 2 {
                        flush_inlines_to_paragraph(&mut inlines, &mut blocks);
                    } else if self.scanner.pos > saved && !inlines.is_empty() {
                        inlines.push(Inline::Text {
                            text: " ".to_string(),
                            style,
                        });
                    }
                }
                '$' => {
                    if self.scanner.rest().starts_with("$$") {
                        flush_inlines_to_paragraph(&mut inlines, &mut blocks);
                        self.scanner.pos += 2;
                        let math = self
                            .scanner
                            .read_until("$$")
                            .unwrap_or_else(|| {
                                let rem = self.scanner.rest().to_string();
                                self.scanner.pos = self.scanner.src.len();
                                rem
                            });
                        let trimmed = math.trim().to_string();
                        if !trimmed.is_empty() {
                            blocks.push(Block::MathBlock { latex: trimmed });
                        }
                    } else {
                        self.scanner.bump();
                        let math = self.scanner.read_until_unescaped_char('$').unwrap_or_default();
                        inlines.push(Inline::MathInline(math.trim().to_string()));
                    }
                }
                '\\' => {
                    self.scanner.bump();
                    if self.scanner.is_eof() {
                        break;
                    }
                    let cmd = self.scanner.read_command_name();
                    if cmd == "end" {
                        self.scanner.skip_ws();
                        let env_name = self.scanner.read_delimited('{', '}').unwrap_or_default();
                        if stop_env.is_some_and(|expected| expected == env_name.trim()) {
                            flush_inlines_to_paragraph(&mut inlines, &mut blocks);
                            return Ok(blocks);
                        }
                        continue;
                    }
                    if cmd == "begin" {
                        flush_inlines_to_paragraph(&mut inlines, &mut blocks);
                        self.scanner.skip_ws();
                        let env_name = self
                            .scanner
                            .read_delimited('{', '}')
                            .unwrap_or_default()
                            .trim()
                            .to_string();
                        let parsed = self.parse_environment(&env_name)?;
                        blocks.extend(parsed);
                        continue;
                    }
                    if cmd == "[" {
                        flush_inlines_to_paragraph(&mut inlines, &mut blocks);
                        let math = self.scanner.read_until("\\]").unwrap_or_default();
                        let trimmed = math.trim().to_string();
                        if !trimmed.is_empty() {
                            blocks.push(Block::MathBlock { latex: trimmed });
                        }
                        continue;
                    }
                    if let Some(level) = self.section_level(&cmd) {
                        flush_inlines_to_paragraph(&mut inlines, &mut blocks);
                        if self.scanner.peek() == Some('*') {
                            self.scanner.bump();
                        }
                        self.scanner.skip_ws();
                        if self.scanner.peek() == Some('[') {
                            let _ = self.scanner.read_delimited('[', ']');
                            self.scanner.skip_ws();
                        }
                        let raw_arg = self.scanner.read_delimited('{', '}').unwrap_or_default();
                        let mut sub = LatexParser::new(&raw_arg, self.has_chapter, self.cancel);
                        let heading_inlines = trim_inlines(normalize_inlines(sub.parse_inlines(style)?));
                        blocks.push(Block::Heading {
                            level,
                            inlines: heading_inlines,
                        });
                        continue;
                    }
                    match cmd.as_str() {
                        "hrule" => {
                            flush_inlines_to_paragraph(&mut inlines, &mut blocks);
                            blocks.push(Block::HorizontalRule);
                        }
                        "rule" => {
                            self.scanner.skip_ws();
                            if self.scanner.peek() == Some('[') {
                                let _ = self.scanner.read_delimited('[', ']');
                                self.scanner.skip_ws();
                            }
                            let _ = self.scanner.read_delimited('{', '}');
                            self.scanner.skip_ws();
                            let _ = self.scanner.read_delimited('{', '}');
                            flush_inlines_to_paragraph(&mut inlines, &mut blocks);
                            blocks.push(Block::HorizontalRule);
                        }
                        "newpage" | "clearpage" | "pagebreak" => {
                            flush_inlines_to_paragraph(&mut inlines, &mut blocks);
                            blocks.push(Block::PageBreak);
                        }
                        "maketitle" | "noindent" | "centering" | "raggedright" | "raggedleft"
                        | "tableofcontents" | "smallskip" | "medskip" | "bigskip" => {}
                        "label" | "vspace" | "hspace" => {
                            self.scanner.skip_ws();
                            if self.scanner.peek() == Some('*') {
                                self.scanner.bump();
                            }
                            if self.scanner.peek() == Some('{') {
                                let _ = self.scanner.read_delimited('{', '}');
                            }
                        }
                        "caption" => {
                            flush_inlines_to_paragraph(&mut inlines, &mut blocks);
                            self.scanner.skip_ws();
                            if self.scanner.peek() == Some('[') {
                                let _ = self.scanner.read_delimited('[', ']');
                                self.scanner.skip_ws();
                            }
                            let raw_arg = self.scanner.read_delimited('{', '}').unwrap_or_default();
                            let mut sub = LatexParser::new(&raw_arg, self.has_chapter, self.cancel);
                            let cap = trim_inlines(normalize_inlines(sub.parse_inlines(style)?));
                            if inlines_have_visible_content(&cap) {
                                blocks.push(Block::Paragraph(cap));
                            }
                        }
                        "includegraphics" => {
                            let img = self.read_includegraphics();
                            if inlines.is_empty() {
                                blocks.push(Block::Image(img));
                            } else {
                                inlines.push(Inline::Image(img));
                            }
                        }
                        _ => {
                            self.handle_inline_command(&cmd, style, &mut inlines)?;
                        }
                    }
                }
                '{' => {
                    let group = self.scanner.read_delimited('{', '}').unwrap_or_default();
                    let mut sub = LatexParser::new(&group, self.has_chapter, self.cancel);
                    inlines.extend(sub.parse_inlines(style)?);
                }
                _ => {
                    self.read_plain_text_run(style, &mut inlines, true);
                }
            }
        }

        flush_inlines_to_paragraph(&mut inlines, &mut blocks);
        Ok(blocks)
    }

    fn parse_inlines(&mut self, style: TextStyle) -> ToolkitResult<Vec<Inline>> {
        let mut out = Vec::new();
        while !self.scanner.is_eof() {
            self.tick()?;
            let Some(ch) = self.scanner.peek() else {
                break;
            };
            match ch {
                '%' => {
                    while let Some(c) = self.scanner.bump() {
                        if c == '\n' {
                            break;
                        }
                    }
                }
                '$' => {
                    self.scanner.bump();
                    let math = self.scanner.read_until_unescaped_char('$').unwrap_or_default();
                    out.push(Inline::MathInline(math.trim().to_string()));
                }
                '\\' => {
                    self.scanner.bump();
                    if self.scanner.is_eof() {
                        break;
                    }
                    let cmd = self.scanner.read_command_name();
                    if cmd == "includegraphics" {
                        out.push(Inline::Image(self.read_includegraphics()));
                    } else {
                        self.handle_inline_command(&cmd, style, &mut out)?;
                    }
                }
                '{' => {
                    let group = self.scanner.read_delimited('{', '}').unwrap_or_default();
                    let mut sub = LatexParser::new(&group, self.has_chapter, self.cancel);
                    out.extend(sub.parse_inlines(style)?);
                }
                _ => {
                    self.read_plain_text_run(style, &mut out, false);
                }
            }
        }
        Ok(normalize_inlines(out))
    }

    fn read_plain_text_run(
        &mut self,
        style: TextStyle,
        out: &mut Vec<Inline>,
        stop_on_newline: bool,
    ) {
        let mut buf = String::new();
        while let Some(ch) = self.scanner.peek() {
            if matches!(ch, '\\' | '$' | '{' | '}' | '%') || (stop_on_newline && ch == '\n') {
                break;
            }
            if ch == '-' {
                let rest = self.scanner.rest();
                if rest.starts_with("---") {
                    buf.push('\u{2014}');
                    self.scanner.pos += 3;
                    continue;
                } else if rest.starts_with("--") {
                    buf.push('\u{2013}');
                    self.scanner.pos += 2;
                    continue;
                }
            }
            if ch == '`' && self.scanner.rest().starts_with("``") {
                buf.push('\u{201C}');
                self.scanner.pos += 2;
                continue;
            }
            if ch == '\'' && self.scanner.rest().starts_with("''") {
                buf.push('\u{201D}');
                self.scanner.pos += 2;
                continue;
            }
            if ch.is_ascii_whitespace() {
                if !buf.ends_with(' ') {
                    buf.push(' ');
                }
                self.scanner.bump();
            } else {
                buf.push(ch);
                self.scanner.bump();
            }
        }
        if !buf.is_empty() {
            out.push(Inline::Text { text: buf, style });
        }
    }

    fn handle_inline_command(
        &mut self,
        cmd: &str,
        style: TextStyle,
        out: &mut Vec<Inline>,
    ) -> ToolkitResult<()> {
        match cmd {
            "textbf" => self.push_styled_arg(TextStyle { bold: true, ..style }, out)?,
            "textit" | "emph" => self.push_styled_arg(TextStyle { italic: true, ..style }, out)?,
            "underline" => self.push_styled_arg(TextStyle { underline: true, ..style }, out)?,
            "sout" | "st" => self.push_styled_arg(
                TextStyle {
                    strikethrough: true,
                    ..style
                },
                out,
            )?,
            "textsuperscript" => self.push_styled_arg(
                TextStyle {
                    superscript: true,
                    ..style
                },
                out,
            )?,
            "textsubscript" => self.push_styled_arg(
                TextStyle {
                    subscript: true,
                    ..style
                },
                out,
            )?,
            "texttt" => {
                self.scanner.skip_ws();
                let arg = self.scanner.read_delimited('{', '}').unwrap_or_default();
                let decoded = unescape_latex_literal(&arg);
                out.push(Inline::Code(decoded));
            }
            "verb" => {
                if self.scanner.peek() == Some('*') {
                    self.scanner.bump();
                }
                if let Some(delim) = self.scanner.bump() {
                    let mut code = String::new();
                    while let Some(c) = self.scanner.bump() {
                        if c == delim {
                            break;
                        }
                        code.push(c);
                    }
                    out.push(Inline::Code(code));
                }
            }
            "href" => {
                self.scanner.skip_ws();
                let url = self.scanner.read_delimited('{', '}').unwrap_or_default();
                self.scanner.skip_ws();
                let label_raw = self.scanner.read_delimited('{', '}').unwrap_or_default();
                let mut sub = LatexParser::new(&label_raw, self.has_chapter, self.cancel);
                let text = sub.parse_inlines(style)?;
                out.push(Inline::Link {
                    text,
                    url: unescape_latex_literal(&url),
                    title: None,
                });
            }
            "url" => {
                self.scanner.skip_ws();
                let url = self.scanner.read_delimited('{', '}').unwrap_or_default();
                let clean = unescape_latex_literal(&url);
                out.push(Inline::Link {
                    text: vec![Inline::plain(clean.clone())],
                    url: clean,
                    title: None,
                });
            }
            "(" => {
                let math = self.scanner.read_until("\\)").unwrap_or_default();
                out.push(Inline::MathInline(math.trim().to_string()));
            }
            "\\" | "newline" => {
                if cmd == "\\" {
                    if self.scanner.peek() == Some('*') {
                        self.scanner.bump();
                    }
                    if self.scanner.peek() == Some('[') {
                        let _ = self.scanner.read_delimited('[', ']');
                    }
                }
                out.push(Inline::LineBreak);
            }
            "%" | "$" | "&" | "_" | "#" | "{" | "}" => {
                out.push(Inline::Text {
                    text: cmd.to_string(),
                    style,
                });
            }
            "~" => {
                if let Some(ch) = self.try_accent_char('~') {
                    out.push(Inline::Text { text: ch, style });
                } else {
                    out.push(Inline::Text {
                        text: "\u{00A0}".to_string(),
                        style,
                    });
                }
            }
            "textbackslash" => {
                consume_empty_braces(&mut self.scanner);
                out.push(Inline::Text {
                    text: "\\".to_string(),
                    style,
                });
            }
            "textasciitilde" => {
                consume_empty_braces(&mut self.scanner);
                out.push(Inline::Text {
                    text: "~".to_string(),
                    style,
                });
            }
            "textasciicircum" => {
                consume_empty_braces(&mut self.scanner);
                out.push(Inline::Text {
                    text: "^".to_string(),
                    style,
                });
            }
            " " => out.push(Inline::Text {
                text: " ".to_string(),
                style,
            }),
            "'" | "`" | "\"" | "^" => {
                let mark = cmd.chars().next().unwrap_or('\'');
                if let Some(accented) = self.try_accent_char(mark) {
                    out.push(Inline::Text {
                        text: accented,
                        style,
                    });
                }
            }
            "c" => {
                self.scanner.skip_ws();
                let target = if self.scanner.peek() == Some('{') {
                    self.scanner.read_delimited('{', '}').unwrap_or_default()
                } else {
                    self.scanner.bump().map(|c| c.to_string()).unwrap_or_default()
                };
                let mapped = match target.trim() {
                    "c" => "ç",
                    "C" => "Ç",
                    other => other,
                };
                out.push(Inline::Text {
                    text: mapped.to_string(),
                    style,
                });
            }
            "quad" | "qquad" | "enspace" => out.push(Inline::Text {
                text: " ".to_string(),
                style,
            }),
            _ => {}
        }
        Ok(())
    }

    fn try_accent_char(&mut self, mark: char) -> Option<String> {
        let saved = self.scanner.pos;
        let target = if self.scanner.peek() == Some('{') {
            self.scanner.read_delimited('{', '}').unwrap_or_default()
        } else {
            self.scanner.bump().map(|c| c.to_string()).unwrap_or_default()
        };
        let ch = match (mark, target.trim()) {
            ('\'', "a") => "á",
            ('\'', "e") => "é",
            ('\'', "i") => "í",
            ('\'', "o") => "ó",
            ('\'', "u") => "ú",
            ('\'', "A") => "Á",
            ('\'', "E") => "É",
            ('\'', "I") => "Í",
            ('\'', "O") => "Ó",
            ('\'', "U") => "Ú",
            ('`', "a") => "à",
            ('`', "e") => "è",
            ('`', "i") => "ì",
            ('`', "o") => "ò",
            ('`', "u") => "ù",
            ('"', "a") => "ä",
            ('"', "e") => "ë",
            ('"', "i") => "ï",
            ('"', "o") => "ö",
            ('"', "u") => "ü",
            ('"', "A") => "Ä",
            ('"', "O") => "Ö",
            ('"', "U") => "Ü",
            ('^', "a") => "â",
            ('^', "e") => "ê",
            ('^', "i") => "î",
            ('^', "o") => "ô",
            ('^', "u") => "û",
            ('~', "n") => "ñ",
            ('~', "N") => "Ñ",
            ('~', "a") => "ã",
            ('~', "o") => "õ",
            _ => {
                self.scanner.pos = saved;
                return None;
            }
        };
        Some(ch.to_string())
    }

    fn push_styled_arg(&mut self, style: TextStyle, out: &mut Vec<Inline>) -> ToolkitResult<()> {
        self.scanner.skip_ws();
        let arg = self.scanner.read_delimited('{', '}').unwrap_or_default();
        let mut sub = LatexParser::new(&arg, self.has_chapter, self.cancel);
        out.extend(sub.parse_inlines(style)?);
        Ok(())
    }

    fn read_includegraphics(&mut self) -> EmbeddedImage {
        self.scanner.skip_ws();
        if self.scanner.peek() == Some('[') {
            let _ = self.scanner.read_delimited('[', ']');
            self.scanner.skip_ws();
        }
        let path = self
            .scanner
            .read_delimited('{', '}')
            .unwrap_or_default()
            .trim()
            .to_string();
        self.image_counter += 1;
        EmbeddedImage {
            id: format!("img-{}", self.image_counter),
            mime_type: infer_mime_from_path(&path),
            filename: (!path.is_empty()).then_some(path),
            data: Vec::new(),
            alt: String::new(),
            width_pt: None,
            height_pt: None,
        }
    }

    fn parse_environment(&mut self, env_name: &str) -> ToolkitResult<Vec<Block>> {
        match env_name {
            "verbatim" | "Verbatim" | "lstlisting" | "minted" => {
                let mut language = None;
                if env_name == "lstlisting" {
                    self.scanner.skip_ws();
                    if self.scanner.peek() == Some('[') {
                        if let Some(opts) = self.scanner.read_delimited('[', ']') {
                            for pair in opts.split(',') {
                                if let Some((k, v)) = pair.split_once('=') {
                                    if k.trim().eq_ignore_ascii_case("language") {
                                        let lang = v.trim();
                                        if !lang.is_empty() {
                                            language = Some(lang.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else if env_name == "minted" {
                    self.scanner.skip_ws();
                    if self.scanner.peek() == Some('[') {
                        let _ = self.scanner.read_delimited('[', ']');
                        self.scanner.skip_ws();
                    }
                    if let Some(lang) = self.scanner.read_delimited('{', '}') {
                        let trimmed = lang.trim();
                        if !trimmed.is_empty() {
                            language = Some(trimmed.to_string());
                        }
                    }
                }

                let end_marker = format!("\\end{{{env_name}}}");
                let mut raw = self.scanner.read_until(&end_marker).unwrap_or_else(|| {
                    let rem = self.scanner.rest().to_string();
                    self.scanner.pos = self.scanner.src.len();
                    rem
                });
                if let Some(stripped) = raw.strip_prefix('\n') {
                    raw = stripped.to_string();
                }
                if raw.ends_with('\n') {
                    raw.pop();
                }
                Ok(vec![Block::CodeBlock {
                    language,
                    code: raw,
                }])
            }
            "equation" | "equation*" | "align" | "align*" | "gather" | "gather*"
            | "displaymath" | "multline" | "multline*" => {
                let end_marker = format!("\\end{{{env_name}}}");
                let raw = self.scanner.read_until(&end_marker).unwrap_or_default();
                let trimmed = raw.trim().to_string();
                if trimmed.is_empty() {
                    Ok(Vec::new())
                } else {
                    Ok(vec![Block::MathBlock { latex: trimmed }])
                }
            }
            "itemize" | "enumerate" => {
                let body = self.read_balanced_environment(env_name);
                let kind = if env_name == "itemize" {
                    ListKind::Unordered
                } else {
                    ListKind::Ordered { start: 1 }
                };
                let items = parse_list_environment(&body, self.has_chapter, self.cancel)?;
                if items.is_empty() {
                    Ok(Vec::new())
                } else {
                    Ok(vec![Block::List { kind, items }])
                }
            }
            "quote" | "quotation" => {
                let inner = self.parse_blocks(Some(env_name))?;
                if inner.is_empty() {
                    Ok(Vec::new())
                } else {
                    Ok(vec![Block::BlockQuote(inner)])
                }
            }
            "tabular" | "tabularx" | "longtable" => {
                self.scanner.skip_ws();
                if self.scanner.peek() == Some('[') {
                    let _ = self.scanner.read_delimited('[', ']');
                    self.scanner.skip_ws();
                }
                if env_name == "tabularx" && self.scanner.peek() == Some('{') {
                    let _ = self.scanner.read_delimited('{', '}');
                    self.scanner.skip_ws();
                }
                let col_spec = self.scanner.read_delimited('{', '}').unwrap_or_default();
                let alignments = parse_col_spec(&col_spec);
                let body = self.read_balanced_environment(env_name);
                let table = parse_tabular_body(&body, alignments, self.has_chapter, self.cancel)?;
                if table.headers.is_empty() && table.rows.is_empty() {
                    Ok(Vec::new())
                } else {
                    Ok(vec![Block::Table(table)])
                }
            }
            "table" | "table*" | "figure" | "figure*" | "center" => {
                self.scanner.skip_ws();
                if self.scanner.peek() == Some('[') {
                    let _ = self.scanner.read_delimited('[', ']');
                }
                self.parse_blocks(Some(env_name))
            }
            _ => self.parse_blocks(Some(env_name)),
        }
    }

    fn read_balanced_environment(&mut self, env_name: &str) -> String {
        let start = self.scanner.pos;
        let begin_tag = format!("\\begin{{{env_name}}}");
        let end_tag = format!("\\end{{{env_name}}}");
        let mut depth = 1usize;

        while !self.scanner.is_eof() {
            let rest = self.scanner.rest();
            if rest.starts_with('%') {
                while let Some(c) = self.scanner.bump() {
                    if c == '\n' {
                        break;
                    }
                }
                continue;
            }
            if rest.starts_with('\\') {
                if rest.starts_with(&begin_tag) {
                    depth += 1;
                    self.scanner.pos += begin_tag.len();
                    continue;
                }
                if rest.starts_with(&end_tag) {
                    depth -= 1;
                    if depth == 0 {
                        let content = self.scanner.src[start..self.scanner.pos].to_string();
                        self.scanner.pos += end_tag.len();
                        return content;
                    }
                    self.scanner.pos += end_tag.len();
                    continue;
                }
                self.scanner.bump();
                let _ = self.scanner.bump();
                continue;
            }
            self.scanner.bump();
        }
        self.scanner.src[start..].to_string()
    }
}

fn consume_empty_braces(scanner: &mut Scanner<'_>) {
    if scanner.rest().starts_with("{}") {
        scanner.pos += 2;
    }
}

fn flush_inlines_to_paragraph(inlines: &mut Vec<Inline>, blocks: &mut Vec<Block>) {
    if inlines.is_empty() {
        return;
    }
    let drained = std::mem::take(inlines);
    let cleaned = trim_inlines(normalize_inlines(drained));
    if inlines_have_visible_content(&cleaned) {
        blocks.push(Block::Paragraph(cleaned));
    }
}

fn parse_list_environment(
    body: &str,
    has_chapter: bool,
    cancel: &crate::engines::CancellationToken,
) -> ToolkitResult<Vec<ListItem>> {
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut env_depth = 0usize;
    let mut pos = 0usize;
    let bytes = body.as_bytes();

    while pos < bytes.len() {
        let rest = &body[pos..];
        if rest.starts_with('%') {
            let nl = rest.find('\n').map(|i| i + 1).unwrap_or(rest.len());
            current.push_str(&rest[..nl]);
            pos += nl;
            continue;
        }
        if rest.starts_with("\\begin{") {
            env_depth += 1;
            current.push_str("\\begin{");
            pos += "\\begin{".len();
            continue;
        }
        if rest.starts_with("\\end{") {
            env_depth = env_depth.saturating_sub(1);
            current.push_str("\\end{");
            pos += "\\end{".len();
            continue;
        }
        if env_depth == 0 && rest.starts_with("\\item") {
            let after = pos + "\\item".len();
            let is_boundary = body[after..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphabetic());
            if is_boundary {
                if !current.trim().is_empty() {
                    chunks.push(std::mem::take(&mut current));
                }
                pos = after;
                // Skip optional [label] on \item
                let mut sc = Scanner::new(&body[pos..]);
                sc.skip_ws();
                if sc.peek() == Some('[') {
                    let _ = sc.read_delimited('[', ']');
                }
                pos += sc.pos;
                continue;
            }
        }
        let ch = rest.chars().next().unwrap();
        current.push(ch);
        pos += ch.len_utf8();
    }

    if !current.trim().is_empty() {
        chunks.push(current);
    }

    let mut items = Vec::new();
    for chunk in chunks {
        cancel.check()?;
        let mut parser = LatexParser::new(chunk.trim(), has_chapter, cancel);
        let blocks = parser.parse_blocks(None)?;
        if !blocks.is_empty() {
            items.push(ListItem { blocks });
        }
    }
    Ok(items)
}

fn parse_col_spec(spec: &str) -> Vec<TableAlignment> {
    let mut alignments = Vec::new();
    let mut chars = spec.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            'l' => alignments.push(TableAlignment::Left),
            'c' => alignments.push(TableAlignment::Center),
            'r' => alignments.push(TableAlignment::Right),
            'p' | 'm' | 'b' | 'X' => {
                alignments.push(TableAlignment::Left);
                if chars.peek() == Some(&'{') {
                    let mut depth = 0usize;
                    for c in chars.by_ref() {
                        if c == '{' {
                            depth += 1;
                        } else if c == '}' {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    alignments
}

fn parse_tabular_body(
    body: &str,
    alignments: Vec<TableAlignment>,
    has_chapter: bool,
    cancel: &crate::engines::CancellationToken,
) -> ToolkitResult<TableBlock> {
    let mut headers = Vec::new();
    let mut rows = Vec::new();
    let mut split_at_header = false;
    let mut saw_first_hline_after_row = false;

    let raw_rows = split_tabular_rows(body);
    let mut current_group: Vec<TableRow> = Vec::new();

    for raw_row in raw_rows {
        cancel.check()?;
        let cleaned = raw_row.trim();
        let has_midrule = cleaned.contains("\\midrule") || cleaned.contains("\\endhead");
        let has_hline = cleaned.contains("\\hline");

        if has_midrule && !current_group.is_empty() && !split_at_header {
            headers.append(&mut current_group);
            split_at_header = true;
        }

        let cleaned = strip_table_rule_commands(cleaned);
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            if has_hline && !current_group.is_empty() && !split_at_header && !saw_first_hline_after_row
            {
                saw_first_hline_after_row = true;
            }
            continue;
        }

        let cell_strs = split_tabular_cells(trimmed);
        let mut cells = Vec::new();
        for cell_str in cell_strs {
            let mut sc = Scanner::new(cell_str.trim());
            let (colspan, inner) = if sc.rest().starts_with("\\multicolumn") {
                sc.pos += "\\multicolumn".len();
                sc.skip_ws();
                let span_str = sc.read_delimited('{', '}').unwrap_or_default();
                sc.skip_ws();
                let _ = sc.read_delimited('{', '}');
                sc.skip_ws();
                let content = sc.read_delimited('{', '}').unwrap_or_default();
                let span = span_str.trim().parse::<u32>().unwrap_or(1).max(1);
                (span, content)
            } else {
                (1, cell_str.trim().to_string())
            };

            let mut sub = LatexParser::new(&inner, has_chapter, cancel);
            let inlines = trim_inlines(normalize_inlines(sub.parse_inlines(TextStyle::default())?));
            let blocks = if inlines_have_visible_content(&inlines) {
                vec![Block::Paragraph(inlines)]
            } else {
                Vec::new()
            };
            cells.push(TableCell {
                blocks,
                is_header: false,
                colspan,
                rowspan: 1,
            });
        }

        if cells.iter().any(|c| !c.blocks.is_empty()) {
            current_group.push(TableRow { cells });
            if has_hline && !split_at_header {
                saw_first_hline_after_row = true;
            }
        }
    }

    if !split_at_header && saw_first_hline_after_row && current_group.len() >= 2 {
        let header = current_group.remove(0);
        headers.push(header);
    }

    for row in &mut headers {
        for cell in &mut row.cells {
            cell.is_header = true;
        }
    }
    rows.extend(current_group);

    let col_count = headers
        .iter()
        .chain(rows.iter())
        .map(|r| r.cells.len())
        .max()
        .unwrap_or(0);
    let mut final_alignments = alignments;
    if final_alignments.len() < col_count {
        final_alignments.resize(col_count, TableAlignment::Auto);
    }

    Ok(TableBlock {
        headers,
        rows,
        alignments: final_alignments,
    })
}

fn split_tabular_rows(body: &str) -> Vec<String> {
    let mut rows = Vec::new();
    let mut current = String::new();
    let mut brace_depth = 0usize;
    let mut pos = 0usize;
    let bytes = body.as_bytes();

    while pos < bytes.len() {
        let rest = &body[pos..];
        if rest.starts_with('%') {
            let nl = rest.find('\n').map(|i| i + 1).unwrap_or(rest.len());
            pos += nl;
            continue;
        }
        if brace_depth == 0 && rest.starts_with("\\\\") {
            rows.push(std::mem::take(&mut current));
            pos += 2;
            if body[pos..].starts_with('*') {
                pos += 1;
            }
            if body[pos..].starts_with('[') {
                let mut sc = Scanner::new(&body[pos..]);
                let _ = sc.read_delimited('[', ']');
                pos += sc.pos;
            }
            continue;
        }
        if rest.starts_with('\\') {
            let mut chars = rest.chars();
            current.push(chars.next().unwrap());
            pos += 1;
            if let Some(next) = chars.next() {
                current.push(next);
                pos += next.len_utf8();
            }
            continue;
        }
        let ch = rest.chars().next().unwrap();
        if ch == '{' {
            brace_depth += 1;
        } else if ch == '}' {
            brace_depth = brace_depth.saturating_sub(1);
        }
        current.push(ch);
        pos += ch.len_utf8();
    }
    if !current.trim().is_empty() {
        rows.push(current);
    }
    rows
}

fn strip_table_rule_commands(row: &str) -> String {
    let mut out = row.to_string();
    for cmd in [
        "\\toprule",
        "\\midrule",
        "\\bottomrule",
        "\\hline",
        "\\endfirsthead",
        "\\endhead",
        "\\endfoot",
        "\\endlastfoot",
        "\\tabularnewline",
    ] {
        out = out.replace(cmd, "");
    }
    out
}

fn split_tabular_cells(row: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut brace_depth = 0usize;
    let mut pos = 0usize;

    while pos < row.len() {
        let rest = &row[pos..];
        if rest.starts_with('\\') {
            let mut chars = rest.chars();
            current.push(chars.next().unwrap());
            pos += 1;
            if let Some(next) = chars.next() {
                current.push(next);
                pos += next.len_utf8();
            }
            continue;
        }
        let ch = rest.chars().next().unwrap();
        if ch == '{' {
            brace_depth += 1;
            current.push(ch);
        } else if ch == '}' {
            brace_depth = brace_depth.saturating_sub(1);
            current.push(ch);
        } else if ch == '&' && brace_depth == 0 {
            cells.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
        pos += ch.len_utf8();
    }
    cells.push(current);
    cells
}

fn unescape_latex_literal(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut sc = Scanner::new(input);
    while !sc.is_eof() {
        let Some(ch) = sc.bump() else {
            break;
        };
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let cmd = sc.read_command_name();
        match cmd.as_str() {
            "%" | "$" | "&" | "_" | "#" | "{" | "}" => out.push_str(&cmd),
            "textbackslash" => {
                consume_empty_braces(&mut sc);
                out.push('\\');
            }
            "textasciitilde" => {
                consume_empty_braces(&mut sc);
                out.push('~');
            }
            "textasciicircum" => {
                consume_empty_braces(&mut sc);
                out.push('^');
            }
            other => {
                out.push('\\');
                out.push_str(other);
            }
        }
    }
    out
}

fn render_latex_document(doc: &DocumentIR, ctx: &ConversionContext<'_>) -> ToolkitResult<String> {
    let mut out = String::new();
    out.push_str("\\documentclass[11pt]{article}\n");
    out.push_str("\\usepackage[utf8]{inputenc}\n");
    out.push_str("\\usepackage[T1]{fontenc}\n");
    out.push_str("\\usepackage{amsmath,amssymb}\n");
    out.push_str("\\usepackage{booktabs,longtable}\n");
    out.push_str("\\usepackage[normalem]{ulem}\n");
    out.push_str("\\usepackage{hyperref}\n");
    out.push_str("\\usepackage{listings}\n");

    let has_title = doc.meta.title.as_deref().is_some_and(|s| !s.trim().is_empty());
    if let Some(title) = doc.meta.title.as_deref().filter(|s| !s.trim().is_empty()) {
        out.push_str(&format!("\\title{{{}}}\n", escape_latex(title)));
    }
    if let Some(author) = doc.meta.author.as_deref().filter(|s| !s.trim().is_empty()) {
        out.push_str(&format!("\\author{{{}}}\n", escape_latex(author)));
    }

    out.push_str("\n\\begin{document}\n");
    if has_title {
        out.push_str("\\maketitle\n\n");
    }

    for (idx, block) in doc.blocks.iter().enumerate() {
        ctx.cancel.check()?;
        if idx > 0 {
            out.push('\n');
        }
        render_block(block, &mut out);
        out.push('\n');
    }

    out.push_str("\\end{document}\n");
    Ok(out)
}

fn render_block(block: &Block, out: &mut String) {
    match block {
        Block::Heading { level, inlines } => {
            let cmd = match (*level).clamp(1, 6) {
                1 => "section",
                2 => "subsection",
                3 => "subsubsection",
                4 => "paragraph",
                _ => "subparagraph",
            };
            out.push_str(&format!("\\{cmd}{{{}}}", render_inlines(inlines)));
        }
        Block::Paragraph(inlines) => {
            out.push_str(&render_inlines(inlines));
        }
        Block::BlockQuote(blocks) => {
            out.push_str("\\begin{quote}\n");
            for (idx, inner) in blocks.iter().enumerate() {
                if idx > 0 {
                    out.push('\n');
                }
                render_block(inner, out);
                out.push('\n');
            }
            out.push_str("\\end{quote}");
        }
        Block::List { kind, items } => {
            let env = match kind {
                ListKind::Unordered => "itemize",
                ListKind::Ordered { .. } => "enumerate",
            };
            out.push_str(&format!("\\begin{{{env}}}\n"));
            for item in items {
                out.push_str("  \\item ");
                let mut first = true;
                for inner in &item.blocks {
                    if !first {
                        out.push('\n');
                    }
                    first = false;
                    render_block(inner, out);
                }
                out.push('\n');
            }
            out.push_str(&format!("\\end{{{env}}}"));
        }
        Block::Table(table) => render_table(table, out),
        Block::CodeBlock { language, code } => {
            let trimmed = code.trim_end_matches('\n');
            let lang = language
                .as_deref()
                .filter(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '#' || c == '-' || c == '_'));
            if let Some(lang) = lang {
                if !trimmed.contains("\\end{lstlisting}") {
                    out.push_str(&format!("\\begin{{lstlisting}}[language={lang}]\n{trimmed}\n\\end{{lstlisting}}"));
                    return;
                }
            }
            if !trimmed.contains("\\end{verbatim}") {
                out.push_str(&format!("\\begin{{verbatim}}\n{trimmed}\n\\end{{verbatim}}"));
            } else {
                out.push_str("\\begin{quote}\n");
                out.push_str(&format!("\\texttt{{{}}}", escape_latex(trimmed)));
                out.push_str("\n\\end{quote}");
            }
        }
        Block::MathBlock { latex } => {
            out.push_str(&format!("\\[\n{}\n\\]", latex.trim()));
        }
        Block::Image(img) => {
            if let Some(filename) = img.filename.as_deref().filter(|s| !s.is_empty()) {
                out.push_str(&format!(
                    "\\includegraphics{{{}}}",
                    escape_latex(filename)
                ));
            } else if !img.alt.trim().is_empty() {
                out.push_str(&escape_latex(&format!("[Image: {}]", img.alt.trim())));
            }
        }
        Block::HorizontalRule => {
            out.push_str("\\noindent\\rule{\\linewidth}{0.4pt}");
        }
        Block::PageBreak => {
            out.push_str("\\newpage");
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

    let mut spec = String::with_capacity(col_count);
    for col in 0..col_count {
        let ch = match table.alignments.get(col).copied().unwrap_or(TableAlignment::Auto) {
            TableAlignment::Center => 'c',
            TableAlignment::Right => 'r',
            TableAlignment::Left | TableAlignment::Auto => 'l',
        };
        spec.push(ch);
    }

    out.push_str(&format!("\\begin{{longtable}}{{{spec}}}\n"));
    out.push_str("\\toprule\n");
    if !table.headers.is_empty() {
        for row in &table.headers {
            out.push_str(&render_table_row(row, col_count, true));
            out.push_str(" \\\\\n");
        }
        out.push_str("\\midrule\n\\endhead\n");
    }
    for row in &table.rows {
        out.push_str(&render_table_row(row, col_count, false));
        out.push_str(" \\\\\n");
    }
    out.push_str("\\bottomrule\n");
    out.push_str("\\end{longtable}");
}

fn render_table_row(row: &TableRow, col_count: usize, bold: bool) -> String {
    let mut parts = Vec::new();
    let mut emitted_cols = 0usize;
    for cell in &row.cells {
        let inlines = cell_inlines(cell);
        let mut rendered = render_inlines(&inlines);
        if bold && !rendered.is_empty() {
            rendered = format!("\\textbf{{{rendered}}}");
        }
        if cell.colspan > 1 {
            parts.push(format!(
                "\\multicolumn{{{}}}{{l}}{{{rendered}}}",
                cell.colspan
            ));
            emitted_cols += cell.colspan as usize;
        } else {
            parts.push(rendered);
            emitted_cols += 1;
        }
    }
    while emitted_cols < col_count {
        parts.push(String::new());
        emitted_cols += 1;
    }
    parts.join(" & ")
}

fn render_inlines(inlines: &[Inline]) -> String {
    let mut out = String::new();
    for inline in inlines {
        match inline {
            Inline::Text { text, style } => {
                let mut wrapped = escape_latex(text);
                if style.superscript {
                    wrapped = format!("\\textsuperscript{{{wrapped}}}");
                }
                if style.subscript {
                    wrapped = format!("\\textsubscript{{{wrapped}}}");
                }
                if style.strikethrough {
                    wrapped = format!("\\sout{{{wrapped}}}");
                }
                if style.underline {
                    wrapped = format!("\\underline{{{wrapped}}}");
                }
                if style.italic {
                    wrapped = format!("\\textit{{{wrapped}}}");
                }
                if style.bold {
                    wrapped = format!("\\textbf{{{wrapped}}}");
                }
                out.push_str(&wrapped);
            }
            Inline::Code(code) => {
                out.push_str(&format!("\\texttt{{{}}}", escape_latex(code)));
            }
            Inline::MathInline(latex) => {
                out.push('$');
                out.push_str(latex);
                out.push('$');
            }
            Inline::Link { text, url, .. } => {
                let label = render_inlines(text);
                out.push_str(&format!("\\href{{{}}}{{{label}}}", escape_latex(url)));
            }
            Inline::Image(img) => {
                if let Some(filename) = img.filename.as_deref().filter(|s| !s.is_empty()) {
                    out.push_str(&format!("\\includegraphics{{{}}}", escape_latex(filename)));
                } else if !img.alt.trim().is_empty() {
                    out.push_str(&escape_latex(&format!("[Image: {}]", img.alt.trim())));
                }
            }
            Inline::LineBreak => out.push_str(" \\\\\n"),
        }
    }
    out
}

pub(crate) fn escape_latex(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\textbackslash{}"),
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            '$' => out.push_str("\\$"),
            '&' => out.push_str("\\&"),
            '%' => out.push_str("\\%"),
            '#' => out.push_str("\\#"),
            '_' => out.push_str("\\_"),
            '~' => out.push_str("\\textasciitilde{}"),
            '^' => out.push_str("\\textasciicircum{}"),
            _ => out.push(ch),
        }
    }
    out
}
