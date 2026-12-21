use std::borrow::Cow;
use std::cell::{Cell, Ref, RefCell};
use std::collections::HashSet;
use std::io::Write;

use html5ever::interface::tree_builder::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::{parse_document, Attribute, ParseOpts, QualName};

use crate::engines::text_util::{
    collapse_whitespace, decode_data_uri, decode_text_bytes, image_source, infer_mime_from_path,
    inlines_have_visible_content, normalize_inlines, promote_standalone_image_paragraph,
    read_all_bytes, trim_inlines,
};
use crate::engines::{ConversionContext, DocumentReader, DocumentWriter, ReadSeek};
use crate::error::ToolkitResult;
use crate::formats::DocFormat;
use crate::ir::{
    Block, DocumentIR, DocumentMeta, EmbeddedImage, Inline, ListItem, ListKind, TableAlignment,
    TableBlock, TableCell, TableRow, TextStyle,
};

pub struct HtmlReader;

impl DocumentReader for HtmlReader {
    fn format(&self) -> DocFormat {
        DocFormat::Html
    }

    fn read(
        &self,
        input: &mut dyn ReadSeek,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<DocumentIR> {
        let bytes = read_all_bytes(input, ctx.cancel)?;
        let text = decode_text_bytes(&bytes);
        ctx.cancel.check()?;

        let tree = parse_document(DomSink::new(), ParseOpts::default())
            .from_utf8()
            .one(text.as_bytes());

        let mut meta = DocumentMeta {
            source_format: Some(DocFormat::Html),
            ..DocumentMeta::default()
        };
        extract_metadata(&tree, tree.document, &mut meta);

        let mut converter = HtmlToIr {
            tree: &tree,
            cancel: ctx.cancel,
            image_counter: 0,
            node_visits: 0,
        };
        let body = find_first_element(&tree, tree.document, "body").unwrap_or(tree.document);
        let mut blocks = Vec::new();
        let mut inline_buf = Vec::new();
        converter.walk_block_children(body, TextStyle::default(), &mut blocks, &mut inline_buf)?;
        flush_inline_buf(&mut inline_buf, &mut blocks);

        Ok(DocumentIR { meta, blocks })
    }
}

pub struct HtmlWriter;

impl DocumentWriter for HtmlWriter {
    fn format(&self) -> DocFormat {
        DocFormat::Html
    }

    fn write(
        &self,
        doc: &DocumentIR,
        output: &mut dyn Write,
        ctx: &ConversionContext<'_>,
    ) -> ToolkitResult<()> {
        let html = render_html_document(doc, ctx)?;
        output.write_all(html.as_bytes())?;
        Ok(())
    }
}

enum NodeData {
    Document,
    Doctype,
    Text(String),
    Comment(String),
    Element {
        name: QualName,
        attrs: Vec<Attribute>,
        template_contents: Option<usize>,
        mathml_annotation_xml_integration_point: bool,
    },
    ProcessingInstruction,
}

struct DomNode {
    parent: Option<usize>,
    children: Vec<usize>,
    data: NodeData,
}

struct DomTree {
    document: usize,
    nodes: Vec<DomNode>,
}

struct DomSink {
    document: usize,
    nodes: RefCell<Vec<DomNode>>,
    quirks_mode: Cell<QuirksMode>,
}

impl DomSink {
    fn new() -> Self {
        let doc_node = DomNode {
            parent: None,
            children: Vec::new(),
            data: NodeData::Document,
        };
        Self {
            document: 0,
            nodes: RefCell::new(vec![doc_node]),
            quirks_mode: Cell::new(QuirksMode::NoQuirks),
        }
    }

    fn alloc(&self, data: NodeData) -> usize {
        let mut nodes = self.nodes.borrow_mut();
        let id = nodes.len();
        nodes.push(DomNode {
            parent: None,
            children: Vec::new(),
            data,
        });
        id
    }

    fn detach_locked(nodes: &mut [DomNode], target: usize) {
        if let Some(parent_id) = nodes[target].parent.take() {
            nodes[parent_id].children.retain(|&child| child != target);
        }
    }
}

impl TreeSink for DomSink {
    type Handle = usize;
    type Output = DomTree;
    type ElemName<'a> = Ref<'a, QualName>;

    fn finish(self) -> Self::Output {
        DomTree {
            document: self.document,
            nodes: self.nodes.into_inner(),
        }
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn get_document(&self) -> Self::Handle {
        self.document
    }

    fn elem_name<'a>(&'a self, target: &'a Self::Handle) -> Self::ElemName<'a> {
        let id = *target;
        Ref::map(self.nodes.borrow(), |nodes| match &nodes[id].data {
            NodeData::Element { name, .. } => name,
            _ => panic!("elem_name called on non-element node"),
        })
    }

    fn create_element(
        &self,
        name: QualName,
        attrs: Vec<Attribute>,
        flags: ElementFlags,
    ) -> Self::Handle {
        let template_contents = if flags.template {
            Some(self.alloc(NodeData::Document))
        } else {
            None
        };
        self.alloc(NodeData::Element {
            name,
            attrs,
            template_contents,
            mathml_annotation_xml_integration_point: flags.mathml_annotation_xml_integration_point,
        })
    }

    fn create_comment(&self, text: StrTendril) -> Self::Handle {
        self.alloc(NodeData::Comment(text.to_string()))
    }

    fn create_pi(&self, _target: StrTendril, _data: StrTendril) -> Self::Handle {
        self.alloc(NodeData::ProcessingInstruction)
    }

    fn append(&self, parent: &Self::Handle, child: NodeOrText<Self::Handle>) {
        let mut nodes = self.nodes.borrow_mut();
        match child {
            NodeOrText::AppendText(text) => {
                if let Some(&last_id) = nodes[*parent].children.last() {
                    if let NodeData::Text(existing) = &mut nodes[last_id].data {
                        existing.push_str(&text);
                        return;
                    }
                }
                let id = nodes.len();
                nodes.push(DomNode {
                    parent: Some(*parent),
                    children: Vec::new(),
                    data: NodeData::Text(text.to_string()),
                });
                nodes[*parent].children.push(id);
            }
            NodeOrText::AppendNode(node_id) => {
                Self::detach_locked(&mut nodes, node_id);
                nodes[node_id].parent = Some(*parent);
                nodes[*parent].children.push(node_id);
            }
        }
    }

    fn append_based_on_parent_node(
        &self,
        element: &Self::Handle,
        prev_element: &Self::Handle,
        child: NodeOrText<Self::Handle>,
    ) {
        let has_parent = self.nodes.borrow()[*element].parent.is_some();
        if has_parent {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        _name: StrTendril,
        _public_id: StrTendril,
        _system_id: StrTendril,
    ) {
        let id = self.alloc(NodeData::Doctype);
        let mut nodes = self.nodes.borrow_mut();
        nodes[id].parent = Some(self.document);
        nodes[self.document].children.push(id);
    }

    fn get_template_contents(&self, target: &Self::Handle) -> Self::Handle {
        match &self.nodes.borrow()[*target].data {
            NodeData::Element {
                template_contents: Some(id),
                ..
            } => *id,
            _ => panic!("get_template_contents called on non-template node"),
        }
    }

    fn same_node(&self, x: &Self::Handle, y: &Self::Handle) -> bool {
        *x == *y
    }

    fn set_quirks_mode(&self, mode: QuirksMode) {
        self.quirks_mode.set(mode);
    }

    fn append_before_sibling(&self, sibling: &Self::Handle, new_node: NodeOrText<Self::Handle>) {
        let mut nodes = self.nodes.borrow_mut();
        let Some(parent_id) = nodes[*sibling].parent else {
            return;
        };
        let Some(pos) = nodes[parent_id]
            .children
            .iter()
            .position(|&id| id == *sibling)
        else {
            return;
        };

        match new_node {
            NodeOrText::AppendText(text) => {
                if pos > 0 {
                    let prev_id = nodes[parent_id].children[pos - 1];
                    if let NodeData::Text(existing) = &mut nodes[prev_id].data {
                        existing.push_str(&text);
                        return;
                    }
                }
                let id = nodes.len();
                nodes.push(DomNode {
                    parent: Some(parent_id),
                    children: Vec::new(),
                    data: NodeData::Text(text.to_string()),
                });
                nodes[parent_id].children.insert(pos, id);
            }
            NodeOrText::AppendNode(node_id) => {
                Self::detach_locked(&mut nodes, node_id);
                let Some(updated_pos) = nodes[parent_id]
                    .children
                    .iter()
                    .position(|&id| id == *sibling)
                else {
                    return;
                };
                nodes[node_id].parent = Some(parent_id);
                nodes[parent_id].children.insert(updated_pos, node_id);
            }
        }
    }

    fn add_attrs_if_missing(&self, target: &Self::Handle, attrs: Vec<Attribute>) {
        let mut nodes = self.nodes.borrow_mut();
        if let NodeData::Element {
            attrs: existing, ..
        } = &mut nodes[*target].data
        {
            let names: HashSet<QualName> = existing.iter().map(|a| a.name.clone()).collect();
            for attr in attrs {
                if !names.contains(&attr.name) {
                    existing.push(attr);
                }
            }
        }
    }

    fn remove_from_parent(&self, target: &Self::Handle) {
        let mut nodes = self.nodes.borrow_mut();
        Self::detach_locked(&mut nodes, *target);
    }

    fn reparent_children(&self, node: &Self::Handle, new_parent: &Self::Handle) {
        let mut nodes = self.nodes.borrow_mut();
        let children = std::mem::take(&mut nodes[*node].children);
        for child_id in children {
            nodes[child_id].parent = Some(*new_parent);
            nodes[*new_parent].children.push(child_id);
        }
    }

    fn is_mathml_annotation_xml_integration_point(&self, handle: &Self::Handle) -> bool {
        match &self.nodes.borrow()[*handle].data {
            NodeData::Element {
                mathml_annotation_xml_integration_point,
                ..
            } => *mathml_annotation_xml_integration_point,
            _ => false,
        }
    }
}

fn elem_tag(tree: &DomTree, id: usize) -> Option<&str> {
    match &tree.nodes[id].data {
        NodeData::Element { name, .. } => Some(name.local.as_ref()),
        _ => None,
    }
}

fn get_attr<'a>(tree: &'a DomTree, id: usize, attr_name: &str) -> Option<&'a str> {
    match &tree.nodes[id].data {
        NodeData::Element { attrs, .. } => attrs
            .iter()
            .find(|attr| str::eq_ignore_ascii_case(&attr.name.local, attr_name))
            .map(|attr| attr.value.as_ref()),
        _ => None,
    }
}

fn collect_raw_text(tree: &DomTree, id: usize, out: &mut String) {
    match &tree.nodes[id].data {
        NodeData::Text(text) => out.push_str(text),
        NodeData::Element { name, .. } if str::eq_ignore_ascii_case(&name.local, "br") => {
            out.push('\n');
        }
        NodeData::Element { .. } | NodeData::Document => {
            for &child in &tree.nodes[id].children {
                collect_raw_text(tree, child, out);
            }
        }
        _ => {}
    }
}

fn find_first_element(tree: &DomTree, root: usize, tag_name: &str) -> Option<usize> {
    if let Some(tag) = elem_tag(tree, root) {
        if tag.eq_ignore_ascii_case(tag_name) {
            return Some(root);
        }
    }
    for &child in &tree.nodes[root].children {
        if let Some(found) = find_first_element(tree, child, tag_name) {
            return Some(found);
        }
    }
    None
}

fn extract_metadata(tree: &DomTree, root: usize, meta: &mut DocumentMeta) {
    if let Some(html_id) = find_first_element(tree, root, "html") {
        if let Some(lang) = get_attr(tree, html_id, "lang") {
            let trimmed = lang.trim();
            if !trimmed.is_empty() {
                meta.language = Some(trimmed.to_string());
            }
        }
    }

    if let Some(head_id) = find_first_element(tree, root, "head") {
        if let Some(title_id) = find_first_element(tree, head_id, "title") {
            let mut raw = String::new();
            collect_raw_text(tree, title_id, &mut raw);
            let collapsed = collapse_whitespace(&raw).trim().to_string();
            if !collapsed.is_empty() {
                meta.title = Some(collapsed);
            }
        }
        for &child in &tree.nodes[head_id].children {
            if elem_tag(tree, child).is_some_and(|t| t.eq_ignore_ascii_case("meta")) {
                let name = get_attr(tree, child, "name")
                    .map(|s| s.trim().to_ascii_lowercase());
                let content = get_attr(tree, child, "content")
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                if let (Some(name), Some(content)) = (name, content) {
                    match name.as_str() {
                        "author" => meta.author = Some(content),
                        "subject" | "description" if meta.subject.is_none() => {
                            meta.subject = Some(content);
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

struct HtmlToIr<'a> {
    tree: &'a DomTree,
    cancel: &'a crate::engines::CancellationToken,
    image_counter: usize,
    node_visits: usize,
}

impl<'a> HtmlToIr<'a> {
    fn tick(&mut self) -> ToolkitResult<()> {
        self.node_visits += 1;
        if self.node_visits.is_multiple_of(256) {
            self.cancel.check()?;
        }
        Ok(())
    }

    fn walk_block_children(
        &mut self,
        parent: usize,
        style: TextStyle,
        blocks: &mut Vec<Block>,
        inline_buf: &mut Vec<Inline>,
    ) -> ToolkitResult<()> {
        for &child in &self.tree.nodes[parent].children {
            self.tick()?;
            match &self.tree.nodes[child].data {
                NodeData::Text(raw) => {
                    let collapsed = collapse_whitespace(raw);
                    if !collapsed.is_empty() {
                        inline_buf.push(Inline::Text {
                            text: collapsed,
                            style,
                        });
                    }
                }
                NodeData::Comment(comment) => {
                    let lower = comment.trim().to_ascii_lowercase();
                    if lower == "pagebreak" || lower == "page-break" {
                        flush_inline_buf(inline_buf, blocks);
                        blocks.push(Block::PageBreak);
                    }
                }
                NodeData::Element { name, .. } => {
                    let tag = str::to_ascii_lowercase(&name.local);
                    if is_ignored_tag(&tag) {
                        continue;
                    }
                    if is_page_break_element(self.tree, child) {
                        flush_inline_buf(inline_buf, blocks);
                        blocks.push(Block::PageBreak);
                        continue;
                    }
                    if is_math_block_element(self.tree, child, &tag) {
                        flush_inline_buf(inline_buf, blocks);
                        let latex = extract_math_latex(self.tree, child);
                        if !latex.is_empty() {
                            blocks.push(Block::MathBlock { latex });
                        }
                        continue;
                    }
                    match tag.as_str() {
                        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                            flush_inline_buf(inline_buf, blocks);
                            let level = tag[1..].parse::<u8>().unwrap_or(1);
                            let mut inlines = Vec::new();
                            self.collect_inlines(child, style, &mut inlines)?;
                            let cleaned = trim_inlines(normalize_inlines(inlines));
                            if inlines_have_visible_content(&cleaned) {
                                blocks.push(Block::Heading {
                                    level,
                                    inlines: cleaned,
                                });
                            }
                        }
                        "p" => {
                            flush_inline_buf(inline_buf, blocks);
                            let mut inlines = Vec::new();
                            self.collect_inlines(child, style, &mut inlines)?;
                            let cleaned = trim_inlines(normalize_inlines(inlines));
                            if inlines_have_visible_content(&cleaned) {
                                blocks.push(promote_standalone_image_paragraph(cleaned));
                            }
                        }
                        "blockquote" => {
                            flush_inline_buf(inline_buf, blocks);
                            let mut inner_blocks = Vec::new();
                            let mut inner_inlines = Vec::new();
                            self.walk_block_children(
                                child,
                                style,
                                &mut inner_blocks,
                                &mut inner_inlines,
                            )?;
                            flush_inline_buf(&mut inner_inlines, &mut inner_blocks);
                            if !inner_blocks.is_empty() {
                                blocks.push(Block::BlockQuote(inner_blocks));
                            }
                        }
                        "ul" | "ol" => {
                            flush_inline_buf(inline_buf, blocks);
                            let kind = if tag == "ul" {
                                ListKind::Unordered
                            } else {
                                let start = get_attr(self.tree, child, "start")
                                    .and_then(|s| s.trim().parse::<u32>().ok())
                                    .unwrap_or(1);
                                ListKind::Ordered { start }
                            };
                            let items = self.parse_list_items(child, style)?;
                            if !items.is_empty() {
                                blocks.push(Block::List { kind, items });
                            }
                        }
                        "pre" => {
                            flush_inline_buf(inline_buf, blocks);
                            let (language, code) = extract_pre_code(self.tree, child);
                            blocks.push(Block::CodeBlock { language, code });
                        }
                        "table" => {
                            flush_inline_buf(inline_buf, blocks);
                            let table = self.parse_table(child, style)?;
                            if !table.headers.is_empty() || !table.rows.is_empty() {
                                blocks.push(Block::Table(table));
                            }
                        }
                        "hr" => {
                            flush_inline_buf(inline_buf, blocks);
                            blocks.push(Block::HorizontalRule);
                        }
                        "div" | "section" | "article" | "main" | "header" | "footer" | "aside"
                        | "figure" | "figcaption" | "address" | "details" | "summary" => {
                            flush_inline_buf(inline_buf, blocks);
                            let mut inner_inlines = Vec::new();
                            self.walk_block_children(child, style, blocks, &mut inner_inlines)?;
                            flush_inline_buf(&mut inner_inlines, blocks);
                        }
                        "img" => {
                            let img = self.parse_image(child);
                            if inline_buf.is_empty() {
                                blocks.push(Block::Image(img));
                            } else {
                                inline_buf.push(Inline::Image(img));
                            }
                        }
                        _ => {
                            self.collect_inline_element(child, &tag, style, inline_buf)?;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn collect_inlines(
        &mut self,
        parent: usize,
        style: TextStyle,
        out: &mut Vec<Inline>,
    ) -> ToolkitResult<()> {
        for &child in &self.tree.nodes[parent].children {
            self.tick()?;
            match &self.tree.nodes[child].data {
                NodeData::Text(raw) => {
                    let collapsed = collapse_whitespace(raw);
                    if !collapsed.is_empty() {
                        out.push(Inline::Text {
                            text: collapsed,
                            style,
                        });
                    }
                }
                NodeData::Element { name, .. } => {
                    let tag = str::to_ascii_lowercase(&name.local);
                    if is_ignored_tag(&tag) {
                        continue;
                    }
                    self.collect_inline_element(child, &tag, style, out)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn collect_inline_element(
        &mut self,
        node: usize,
        tag: &str,
        style: TextStyle,
        out: &mut Vec<Inline>,
    ) -> ToolkitResult<()> {
        if is_math_inline_element(self.tree, node, tag) {
            let latex = extract_math_latex(self.tree, node);
            if !latex.is_empty() {
                out.push(Inline::MathInline(latex));
            }
            return Ok(());
        }

        match tag {
            "strong" | "b" => {
                let mut next = style;
                next.bold = true;
                self.collect_inlines(node, next, out)?;
            }
            "em" | "i" => {
                let mut next = style;
                next.italic = true;
                self.collect_inlines(node, next, out)?;
            }
            "u" | "ins" => {
                let mut next = style;
                next.underline = true;
                self.collect_inlines(node, next, out)?;
            }
            "s" | "del" | "strike" => {
                let mut next = style;
                next.strikethrough = true;
                self.collect_inlines(node, next, out)?;
            }
            "sup" => {
                let mut next = style;
                next.superscript = true;
                self.collect_inlines(node, next, out)?;
            }
            "sub" => {
                let mut next = style;
                next.subscript = true;
                self.collect_inlines(node, next, out)?;
            }
            "code" | "kbd" | "samp" | "tt" => {
                let mut raw = String::new();
                collect_raw_text(self.tree, node, &mut raw);
                if !raw.is_empty() {
                    out.push(Inline::Code(raw));
                }
            }
            "a" => {
                let url = get_attr(self.tree, node, "href")
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let title = get_attr(self.tree, node, "title")
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let mut text = Vec::new();
                self.collect_inlines(node, style, &mut text)?;
                let text = normalize_inlines(text);
                if url.is_empty() {
                    out.extend(text);
                } else {
                    out.push(Inline::Link { text, url, title });
                }
            }
            "img" => {
                out.push(Inline::Image(self.parse_image(node)));
            }
            "br" => out.push(Inline::LineBreak),
            _ => {
                self.collect_inlines(node, style, out)?;
            }
        }
        Ok(())
    }

    fn parse_list_items(&mut self, list_node: usize, style: TextStyle) -> ToolkitResult<Vec<ListItem>> {
        let mut items = Vec::new();
        for &child in &self.tree.nodes[list_node].children {
            self.tick()?;
            if elem_tag(self.tree, child).is_some_and(|t| t.eq_ignore_ascii_case("li")) {
                let mut blocks = Vec::new();
                let mut inline_buf = Vec::new();
                self.walk_block_children(child, style, &mut blocks, &mut inline_buf)?;
                flush_inline_buf(&mut inline_buf, &mut blocks);
                items.push(ListItem { blocks });
            }
        }
        Ok(items)
    }

    fn parse_table(&mut self, table_node: usize, style: TextStyle) -> ToolkitResult<TableBlock> {
        let mut headers = Vec::new();
        let mut rows = Vec::new();
        let mut alignments = Vec::new();

        for &child in &self.tree.nodes[table_node].children {
            self.tick()?;
            let Some(tag) = elem_tag(self.tree, child).map(str::to_ascii_lowercase) else {
                continue;
            };
            match tag.as_str() {
                "thead" => {
                    for &row_id in &self.tree.nodes[child].children {
                        if elem_tag(self.tree, row_id).is_some_and(|t| t.eq_ignore_ascii_case("tr"))
                        {
                            let row = self.parse_table_row(row_id, style, true, &mut alignments)?;
                            headers.push(row);
                        }
                    }
                }
                "tbody" | "tfoot" => {
                    for &row_id in &self.tree.nodes[child].children {
                        if elem_tag(self.tree, row_id).is_some_and(|t| t.eq_ignore_ascii_case("tr"))
                        {
                            let row =
                                self.parse_table_row(row_id, style, false, &mut alignments)?;
                            rows.push(row);
                        }
                    }
                }
                "tr" => {
                    let row = self.parse_table_row(child, style, false, &mut alignments)?;
                    rows.push(row);
                }
                _ => {}
            }
        }

        // Promote leading all-<th> rows to headers when no explicit <thead> exists.
        if headers.is_empty() {
            while let Some(first) = rows.first() {
                if !first.cells.is_empty() && first.cells.iter().all(|c| c.is_header) {
                    headers.push(rows.remove(0));
                } else {
                    break;
                }
            }
        }

        Ok(TableBlock {
            headers,
            rows,
            alignments,
        })
    }

    fn parse_table_row(
        &mut self,
        row_id: usize,
        style: TextStyle,
        force_header: bool,
        alignments: &mut Vec<TableAlignment>,
    ) -> ToolkitResult<TableRow> {
        let mut cells = Vec::new();
        for &cell_id in &self.tree.nodes[row_id].children {
            self.tick()?;
            let Some(tag) = elem_tag(self.tree, cell_id).map(str::to_ascii_lowercase) else {
                continue;
            };
            if tag != "td" && tag != "th" {
                continue;
            }
            let is_header = force_header || tag == "th";
            let colspan = get_attr(self.tree, cell_id, "colspan")
                .and_then(|s| s.trim().parse::<u32>().ok())
                .filter(|&v| v > 0)
                .unwrap_or(1);
            let rowspan = get_attr(self.tree, cell_id, "rowspan")
                .and_then(|s| s.trim().parse::<u32>().ok())
                .filter(|&v| v > 0)
                .unwrap_or(1);
            let align = extract_cell_alignment(self.tree, cell_id);
            let col_idx = cells.len();
            if col_idx >= alignments.len() {
                alignments.resize(col_idx + 1, TableAlignment::Auto);
            }
            if alignments[col_idx] == TableAlignment::Auto && align != TableAlignment::Auto {
                alignments[col_idx] = align;
            }

            let mut blocks = Vec::new();
            let mut inline_buf = Vec::new();
            self.walk_block_children(cell_id, style, &mut blocks, &mut inline_buf)?;
            flush_inline_buf(&mut inline_buf, &mut blocks);

            cells.push(TableCell {
                blocks,
                is_header,
                colspan,
                rowspan,
            });
        }
        Ok(TableRow { cells })
    }

    fn parse_image(&mut self, node: usize) -> EmbeddedImage {
        self.image_counter += 1;
        let id = format!("img-{}", self.image_counter);
        let alt = get_attr(self.tree, node, "alt").unwrap_or("").to_string();
        let src = get_attr(self.tree, node, "src").unwrap_or("").trim();

        if src.starts_with("data:") {
            if let Some(img) = decode_data_uri(src, id.clone(), alt.clone()) {
                return img;
            }
        }

        EmbeddedImage {
            id,
            mime_type: infer_mime_from_path(src),
            filename: (!src.is_empty()).then(|| src.to_string()),
            data: Vec::new(),
            alt,
            width_pt: None,
            height_pt: None,
        }
    }
}

fn flush_inline_buf(inline_buf: &mut Vec<Inline>, blocks: &mut Vec<Block>) {
    if inline_buf.is_empty() {
        return;
    }
    let drained = std::mem::take(inline_buf);
    let cleaned = trim_inlines(normalize_inlines(drained));
    if inlines_have_visible_content(&cleaned) {
        blocks.push(promote_standalone_image_paragraph(cleaned));
    }
}

fn is_ignored_tag(tag: &str) -> bool {
    matches!(
        tag,
        "script" | "style" | "noscript" | "template" | "head" | "iframe" | "svg"
    )
}

fn is_page_break_element(tree: &DomTree, node: usize) -> bool {
    if let Some(class) = get_attr(tree, node, "class") {
        if class
            .split_whitespace()
            .any(|c| c.eq_ignore_ascii_case("page-break") || c.eq_ignore_ascii_case("pagebreak"))
        {
            return true;
        }
    }
    if let Some(style) = get_attr(tree, node, "style") {
        let lower = style.to_ascii_lowercase().replace(' ', "");
        if lower.contains("page-break-before:always") || lower.contains("break-before:page") {
            return true;
        }
    }
    false
}

fn is_math_block_element(tree: &DomTree, node: usize, tag: &str) -> bool {
    if tag == "math" {
        return get_attr(tree, node, "display")
            .is_some_and(|d| d.trim().eq_ignore_ascii_case("block"));
    }
    if let Some(class) = get_attr(tree, node, "class") {
        return class
            .split_whitespace()
            .any(|c| c.eq_ignore_ascii_case("math-block"));
    }
    false
}

fn is_math_inline_element(tree: &DomTree, node: usize, tag: &str) -> bool {
    if tag == "math" {
        return !get_attr(tree, node, "display")
            .is_some_and(|d| d.trim().eq_ignore_ascii_case("block"));
    }
    if let Some(class) = get_attr(tree, node, "class") {
        return class
            .split_whitespace()
            .any(|c| c.eq_ignore_ascii_case("math-inline"));
    }
    false
}

fn extract_math_latex(tree: &DomTree, node: usize) -> String {
    if let Some(attr) = get_attr(tree, node, "data-latex") {
        let trimmed = attr.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let mut text = String::new();
    collect_raw_text(tree, node, &mut text);
    text.trim().to_string()
}

fn extract_pre_code(tree: &DomTree, pre_node: usize) -> (Option<String>, String) {
    let element_children: Vec<usize> = tree.nodes[pre_node]
        .children
        .iter()
        .copied()
        .filter(|&id| elem_tag(tree, id).is_some())
        .collect();

    let mut language = None;
    if element_children.len() == 1 {
        let child = element_children[0];
        if elem_tag(tree, child).is_some_and(|t| t.eq_ignore_ascii_case("code")) {
            if let Some(class) = get_attr(tree, child, "class") {
                for token in class.split_whitespace() {
                    if let Some(lang) = token
                        .strip_prefix("language-")
                        .or_else(|| token.strip_prefix("lang-"))
                    {
                        if !lang.is_empty() {
                            language = Some(lang.to_string());
                            break;
                        }
                    }
                }
            }
        }
    }

    let mut code = String::new();
    collect_raw_text(tree, pre_node, &mut code);
    if code.ends_with('\n') {
        code.pop();
    }
    (language, code)
}

fn extract_cell_alignment(tree: &DomTree, cell_id: usize) -> TableAlignment {
    if let Some(align) = get_attr(tree, cell_id, "align") {
        match align.trim().to_ascii_lowercase().as_str() {
            "left" => return TableAlignment::Left,
            "center" => return TableAlignment::Center,
            "right" => return TableAlignment::Right,
            _ => {}
        }
    }
    if let Some(style) = get_attr(tree, cell_id, "style") {
        let lower = style.to_ascii_lowercase();
        for decl in lower.split(';') {
            let Some((prop, val)) = decl.split_once(':') else {
                continue;
            };
            if prop.trim() == "text-align" {
                match val.trim() {
                    "left" => return TableAlignment::Left,
                    "center" => return TableAlignment::Center,
                    "right" => return TableAlignment::Right,
                    _ => {}
                }
            }
        }
    }
    TableAlignment::Auto
}

const PRINT_FRIENDLY_CSS: &str = "\
body { font-family: system-ui, -apple-system, 'Segoe UI', Roboto, sans-serif; line-height: 1.6; color: #18181b; max-width: 780px; margin: 2rem auto; padding: 0 1.25rem; }
h1, h2, h3, h4, h5, h6 { line-height: 1.25; margin-top: 1.6em; margin-bottom: 0.5em; }
p { margin: 0.75em 0; }
blockquote { margin: 1em 0; padding: 0.25em 1em; border-left: 3px solid #a1a1aa; color: #52525b; }
pre { background: #f4f4f5; padding: 0.9rem 1rem; border-radius: 6px; overflow-x: auto; }
code { font-family: ui-monospace, 'Cascadia Mono', Consolas, monospace; font-size: 0.92em; }
p code, li code, td code, th code { background: #f4f4f5; padding: 0.1em 0.35em; border-radius: 4px; }
table { border-collapse: collapse; width: 100%; margin: 1em 0; }
th, td { border: 1px solid #d4d4d8; padding: 0.5rem 0.75rem; vertical-align: top; }
th { background: #f4f4f5; font-weight: 600; text-align: left; }
img { max-width: 100%; height: auto; }
.math-block { font-family: 'Cambria Math', 'Times New Roman', serif; margin: 1em 0; text-align: center; }
.math-inline { font-family: 'Cambria Math', 'Times New Roman', serif; }
.page-break { break-before: page; page-break-before: always; height: 0; }
hr { border: 0; border-top: 1px solid #d4d4d8; margin: 1.5rem 0; }
@media print { body { margin: 0; max-width: none; padding: 0; } pre, blockquote, table { break-inside: avoid; } }";

fn render_html_document(doc: &DocumentIR, ctx: &ConversionContext<'_>) -> ToolkitResult<String> {
    let lang = doc
        .meta
        .language
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("en");
    let title = doc
        .meta
        .title
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Document");

    let mut out = String::new();
    out.push_str("<!DOCTYPE html>\n");
    out.push_str(&format!("<html lang=\"{}\">\n", escape_attr(lang)));
    out.push_str("<head>\n");
    out.push_str("  <meta charset=\"utf-8\">\n");
    out.push_str("  <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n");
    out.push_str(&format!("  <title>{}</title>\n", escape_html(title)));
    if let Some(author) = doc.meta.author.as_deref().filter(|s| !s.trim().is_empty()) {
        out.push_str(&format!(
            "  <meta name=\"author\" content=\"{}\">\n",
            escape_attr(author)
        ));
    }
    if let Some(subject) = doc.meta.subject.as_deref().filter(|s| !s.trim().is_empty()) {
        out.push_str(&format!(
            "  <meta name=\"description\" content=\"{}\">\n",
            escape_attr(subject)
        ));
    }
    out.push_str("  <style>\n");
    for line in PRINT_FRIENDLY_CSS.lines() {
        out.push_str("    ");
        out.push_str(line);
        out.push('\n');
    }
    out.push_str("  </style>\n");
    out.push_str("</head>\n<body>\n");

    for block in &doc.blocks {
        ctx.cancel.check()?;
        render_block(block, &mut out);
        out.push('\n');
    }

    out.push_str("</body>\n</html>\n");
    Ok(out)
}

fn render_block(block: &Block, out: &mut String) {
    match block {
        Block::Heading { level, inlines } => {
            let clamped = (*level).clamp(1, 6);
            out.push_str(&format!("<h{clamped}>"));
            render_inlines(inlines, out);
            out.push_str(&format!("</h{clamped}>"));
        }
        Block::Paragraph(inlines) => {
            out.push_str("<p>");
            render_inlines(inlines, out);
            out.push_str("</p>");
        }
        Block::BlockQuote(blocks) => {
            out.push_str("<blockquote>\n");
            for inner in blocks {
                render_block(inner, out);
                out.push('\n');
            }
            out.push_str("</blockquote>");
        }
        Block::List { kind, items } => {
            let tag = match kind {
                ListKind::Unordered => {
                    out.push_str("<ul>\n");
                    "ul"
                }
                ListKind::Ordered { start } => {
                    if *start == 1 {
                        out.push_str("<ol>\n");
                    } else {
                        out.push_str(&format!("<ol start=\"{start}\">\n"));
                    }
                    "ol"
                }
            };
            for item in items {
                out.push_str("<li>");
                if item.blocks.len() == 1 {
                    if let Some(Block::Paragraph(inlines)) = item.blocks.first() {
                        render_inlines(inlines, out);
                        out.push_str("</li>\n");
                        continue;
                    }
                }
                for inner in &item.blocks {
                    render_block(inner, out);
                }
                out.push_str("</li>\n");
            }
            out.push_str(&format!("</{tag}>"));
        }
        Block::Table(table) => {
            out.push_str("<table>\n");
            if !table.headers.is_empty() {
                out.push_str("<thead>\n");
                for row in &table.headers {
                    render_table_row(row, true, &table.alignments, out);
                }
                out.push_str("</thead>\n");
            }
            if !table.rows.is_empty() {
                out.push_str("<tbody>\n");
                for row in &table.rows {
                    render_table_row(row, false, &table.alignments, out);
                }
                out.push_str("</tbody>\n");
            }
            out.push_str("</table>");
        }
        Block::CodeBlock { language, code } => {
            out.push_str("<pre><code");
            if let Some(lang) = language.as_deref().filter(|s| !s.is_empty()) {
                out.push_str(&format!(" class=\"language-{}\"", escape_attr(lang)));
            }
            out.push('>');
            out.push_str(&escape_html(code));
            out.push_str("</code></pre>");
        }
        Block::MathBlock { latex } => {
            let trimmed = latex.trim();
            out.push_str(&format!(
                "<div class=\"math-block\" data-latex=\"{}\">{}</div>",
                escape_attr(trimmed),
                escape_html(trimmed)
            ));
        }
        Block::Image(img) => {
            render_image(img, out);
        }
        Block::HorizontalRule => out.push_str("<hr>"),
        Block::PageBreak => out.push_str("<div class=\"page-break\" aria-hidden=\"true\"></div>"),
    }
}

fn render_table_row(
    row: &TableRow,
    force_header: bool,
    alignments: &[TableAlignment],
    out: &mut String,
) {
    out.push_str("<tr>");
    for (col_idx, cell) in row.cells.iter().enumerate() {
        let tag = if force_header || cell.is_header {
            "th"
        } else {
            "td"
        };
        out.push('<');
        out.push_str(tag);
        if cell.colspan > 1 {
            out.push_str(&format!(" colspan=\"{}\"", cell.colspan));
        }
        if cell.rowspan > 1 {
            out.push_str(&format!(" rowspan=\"{}\"", cell.rowspan));
        }
        match alignments.get(col_idx).copied().unwrap_or(TableAlignment::Auto) {
            TableAlignment::Left => out.push_str(" style=\"text-align: left;\""),
            TableAlignment::Center => out.push_str(" style=\"text-align: center;\""),
            TableAlignment::Right => out.push_str(" style=\"text-align: right;\""),
            TableAlignment::Auto => {}
        }
        out.push('>');
        if cell.blocks.len() == 1 {
            if let Some(Block::Paragraph(inlines)) = cell.blocks.first() {
                render_inlines(inlines, out);
            } else {
                render_block(&cell.blocks[0], out);
            }
        } else {
            for inner in &cell.blocks {
                render_block(inner, out);
            }
        }
        out.push_str(&format!("</{tag}>"));
    }
    out.push_str("</tr>\n");
}

fn render_inlines(inlines: &[Inline], out: &mut String) {
    for inline in inlines {
        match inline {
            Inline::Text { text, style } => {
                if style.bold {
                    out.push_str("<strong>");
                }
                if style.italic {
                    out.push_str("<em>");
                }
                if style.underline {
                    out.push_str("<u>");
                }
                if style.strikethrough {
                    out.push_str("<s>");
                }
                if style.superscript {
                    out.push_str("<sup>");
                }
                if style.subscript {
                    out.push_str("<sub>");
                }
                out.push_str(&escape_html(text));
                if style.subscript {
                    out.push_str("</sub>");
                }
                if style.superscript {
                    out.push_str("</sup>");
                }
                if style.strikethrough {
                    out.push_str("</s>");
                }
                if style.underline {
                    out.push_str("</u>");
                }
                if style.italic {
                    out.push_str("</em>");
                }
                if style.bold {
                    out.push_str("</strong>");
                }
            }
            Inline::Code(code) => {
                out.push_str("<code>");
                out.push_str(&escape_html(code));
                out.push_str("</code>");
            }
            Inline::MathInline(latex) => {
                out.push_str(&format!(
                    "<span class=\"math-inline\" data-latex=\"{}\">{}</span>",
                    escape_attr(latex),
                    escape_html(latex)
                ));
            }
            Inline::Link { text, url, title } => {
                out.push_str(&format!("<a href=\"{}\"", escape_attr(url)));
                if let Some(title) = title.as_deref().filter(|t| !t.is_empty()) {
                    out.push_str(&format!(" title=\"{}\"", escape_attr(title)));
                }
                out.push('>');
                render_inlines(text, out);
                out.push_str("</a>");
            }
            Inline::Image(img) => render_image(img, out),
            Inline::LineBreak => out.push_str("<br>"),
        }
    }
}

fn render_image(img: &EmbeddedImage, out: &mut String) {
    let src = image_source(img).unwrap_or_default();
    out.push_str(&format!(
        "<img src=\"{}\" alt=\"{}\">",
        escape_attr(&src),
        escape_attr(&img.alt)
    ));
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_attr(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}
