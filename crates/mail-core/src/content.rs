//! 可直接排版的正文：HTML 或纯文本正文转换成的块序列。
//!
//! CPUI 没有 HTML 引擎，界面按这里的块逐个声明 `rich_text`、`image` 等组件。
//! 转换只保留阅读需要的结构（段落、标题、列表、引用、预排版、表格、图片、链接
//! 与粗斜体），样式表、脚本、表单等一律丢弃。

use serde::{Deserialize, Serialize};

use crate::model::MessageBody;

/// 转换后的整封正文。
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Document {
    pub blocks: Vec<Block>,
    /// 引用了多少张远程图片（`http(s)://`）。默认不加载，界面据此提示“显示图片”。
    pub remote_images: usize,
}

/// 一个块，以及它所在的引用层数（回复里 `>` 或 `<blockquote>` 的嵌套）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    pub kind: BlockKind,
    pub quote: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockKind {
    Paragraph(Vec<Span>),
    Heading {
        level: u8,
        spans: Vec<Span>,
    },
    /// 列表项。`marker` 是“•”或“3.”这类已经算好的前缀。
    ListItem {
        marker: String,
        depth: u8,
        spans: Vec<Span>,
    },
    /// 等宽、保留空白的文字（`<pre>`、代码）。
    Preformatted(String),
    Rule,
    Image {
        /// `http(s)://…`、`cid:…` 或 `data:` URL。
        src: String,
        alt: String,
    },
    /// 表格：行 → 单元格 → 片段。排版类表格（邮件模板里常见）会被拍平成段落，
    /// 只有看起来像数据的表格才保留成这个块。
    Table(Vec<Vec<Vec<Span>>>),
}

/// 同一样式的一段文字。
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Span {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub code: bool,
    /// 链接目标。
    pub link: Option<String>,
}

impl Span {
    pub fn plain(text: impl Into<String>) -> Span {
        Span {
            text: text.into(),
            ..Span::default()
        }
    }
}

impl Document {
    /// 纯文本正文：空行分段，行首 `>` 计为引用层数，`http(s)://` 识别成链接。
    pub fn from_plain_text(text: &str) -> Document {
        let mut blocks = Vec::new();
        let mut lines: Vec<&str> = Vec::new();
        let mut quote = 0u8;

        let flush = |blocks: &mut Vec<Block>, lines: &mut Vec<&str>, quote: u8| {
            if lines.is_empty() {
                return;
            }
            let joined = lines.join("\n");
            blocks.push(Block {
                kind: BlockKind::Paragraph(linkify(&joined)),
                quote,
            });
            lines.clear();
        };

        for raw in text.lines() {
            let (depth, line) = strip_quote(raw);
            if depth != quote {
                flush(&mut blocks, &mut lines, quote);
                quote = depth;
            }
            if line.trim().is_empty() {
                flush(&mut blocks, &mut lines, quote);
            } else {
                lines.push(line);
            }
        }
        flush(&mut blocks, &mut lines, quote);
        Document {
            blocks,
            remote_images: 0,
        }
    }

    /// 从整封邮件正文构建后备块文档：有 HTML 转 HTML，否则转纯文本。
    pub fn from_body(body: &MessageBody) -> Document {
        match (&body.html, &body.text) {
            (Some(html), _) if !html.trim().is_empty() => Document::from_html(html),
            (_, Some(text)) if !text.trim().is_empty() => Document::from_plain_text(text),
            _ => Document {
                blocks: vec![Block {
                    kind: BlockKind::Paragraph(vec![Span::plain("（没有正文）")]),
                    quote: 0,
                }],
                remote_images: 0,
            },
        }
    }

    /// 轻量 HTML → 结构化块序列，用于 Blitz 异常回落、纯文本模式、搜索与“复制全文”。
    ///
    /// 丢弃 `<style>` / `<script>` / `<head>`，保留段落、标题、列表、引用、代码块、分隔线、
    /// 简单数据表、图片与内联粗斜体/代码/链接；排版型表格（`role="presentation"` 或嵌套表）自动拍平。
    pub fn from_html(html: &str) -> Document {
        let mut parser = HtmlToBlocks::default();
        parser.parse(html);
        parser.finish()
    }

    /// 全部文字连起来的纯文本，用于复制和搜索。
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for block in &self.blocks {
            let line = match &block.kind {
                BlockKind::Paragraph(spans)
                | BlockKind::Heading { spans, .. }
                | BlockKind::ListItem { spans, .. } => spans_text(spans),
                BlockKind::Preformatted(text) => text.clone(),
                BlockKind::Rule => "----".to_owned(),
                BlockKind::Image { alt, .. } => alt.clone(),
                BlockKind::Table(rows) => rows
                    .iter()
                    .map(|row| {
                        row.iter()
                            .map(|c| spans_text(c))
                            .collect::<Vec<_>>()
                            .join("  |  ")
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            };
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(&line);
        }
        out
    }
}

fn spans_text(spans: &[Span]) -> String {
    spans.iter().map(|s| s.text.as_str()).collect()
}

/// 去掉行首的引用标记，返回层数和剩下的文字。`> > 文字` 与 `>> 文字` 都算两层。
fn strip_quote(line: &str) -> (u8, &str) {
    let mut depth = 0u8;
    let mut rest = line;
    loop {
        let trimmed = rest.trim_start_matches(' ');
        match trimmed.strip_prefix('>') {
            Some(after) => {
                depth = depth.saturating_add(1);
                rest = after;
            }
            None => break,
        }
    }
    if depth > 0 {
        rest = rest.strip_prefix(' ').unwrap_or(rest);
    }
    (depth, rest)
}

/// 把文字里的 `http://`、`https://` 网址切成链接片段。
pub fn linkify(text: &str) -> Vec<Span> {
    let mut spans = Vec::new();
    let mut rest = text;
    while let Some(start) = find_url(rest) {
        if start > 0 {
            spans.push(Span::plain(&rest[..start]));
        }
        let url_len = rest[start..]
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '）' | '，' | '。'))
            .unwrap_or(rest.len() - start);
        let mut url = &rest[start..start + url_len];
        // 句末标点不算网址的一部分。
        while let Some(last) = url.chars().last() {
            if matches!(last, '.' | ',' | ')' | ';' | ':' | '!' | '?' | '\'') {
                url = &url[..url.len() - last.len_utf8()];
            } else {
                break;
            }
        }
        spans.push(Span {
            text: url.to_owned(),
            link: Some(url.to_owned()),
            ..Span::default()
        });
        rest = &rest[start + url.len()..];
    }
    if !rest.is_empty() {
        spans.push(Span::plain(rest));
    }
    spans
}

fn find_url(text: &str) -> Option<usize> {
    match (text.find("http://"), text.find("https://")) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

// ---------------------------------------------------------------------------
// 轻量 HTML → Block 解析器
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct InlineStyle {
    bold: u8,
    italic: u8,
    underline: u8,
    strike: u8,
    code: u8,
    links: Vec<String>,
}

#[derive(Clone, Debug)]
enum ListKind {
    Unordered,
    Ordered(usize),
}

#[derive(Default)]
struct HtmlToBlocks {
    blocks: Vec<Block>,
    remote_images: usize,
    spans: Vec<Span>,
    style: InlineStyle,
    quote: u8,
    heading: Option<u8>,
    lists: Vec<ListKind>,
    pending_list_marker: Option<(String, u8)>,
    pre_depth: u8,
    pre_buf: String,
    skip_tag: Option<String>,
    /// 仅当最外层是非排版表时收集单元格；遇到嵌套表时拍平。
    table_depth: usize,
    collecting_table: Option<Vec<Vec<Vec<Span>>>>,
    current_row: Option<Vec<Vec<Span>>>,
    in_cell: bool,
}

impl HtmlToBlocks {
    fn parse(&mut self, input: &str) {
        let bytes = input.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'<' {
                if input[i..].starts_with("<!--") {
                    if let Some(end) = input[i + 4..].find("-->") {
                        i += 4 + end + 3;
                    } else {
                        break;
                    }
                    continue;
                }
                if let Some(tag_end) = find_tag_end(input, i) {
                    let raw_tag = &input[i + 1..tag_end];
                    self.handle_tag(raw_tag);
                    i = tag_end + 1;
                    continue;
                }
                // 找不到闭合 `>`（例如 `a < b` 或截断的 `<img src="x`）：
                // 把当前 `<` 当成普通文本，从 `i + 1` 开始继续搜索，确保游标严格前进不死循环。
                let next_lt = input[i + 1..]
                    .find('<')
                    .map_or(bytes.len(), |rel| i + 1 + rel);
                self.handle_text(&input[i..next_lt]);
                i = next_lt;
                continue;
            }
            let next_lt = input[i..].find('<').map_or(bytes.len(), |rel| i + rel);
            let text_slice = &input[i..next_lt];
            self.handle_text(text_slice);
            i = next_lt;
        }
    }

    fn finish(mut self) -> Document {
        self.flush_pre();
        self.flush_table();
        self.flush_inline();
        Document {
            blocks: self.blocks,
            remote_images: self.remote_images,
        }
    }

    fn handle_tag(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('!') || trimmed.starts_with('?') {
            return;
        }
        let closing = trimmed.starts_with('/');
        let inner = trimmed.trim_start_matches('/').trim_end_matches('/').trim();
        let name_end = inner
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(inner.len());
        let name = inner[..name_end].to_ascii_lowercase();
        let attrs = &inner[name_end..];

        if let Some(skip) = &self.skip_tag {
            if closing && skip == &name {
                self.skip_tag = None;
            }
            return;
        }
        if !closing
            && matches!(
                name.as_str(),
                "head" | "style" | "script" | "noscript" | "title"
            )
        {
            self.skip_tag = Some(name);
            return;
        }

        match name.as_str() {
            "br" => {
                if self.pre_depth > 0 {
                    self.pre_buf.push('\n');
                } else {
                    self.push_span_text("\n");
                }
            }
            "hr" => {
                self.flush_inline();
                self.blocks.push(Block {
                    kind: BlockKind::Rule,
                    quote: self.quote,
                });
            }
            "img" if !closing => {
                let src = extract_attr(attrs, "src").unwrap_or_default();
                let alt = extract_attr(attrs, "alt").unwrap_or_default();
                let lower = src.to_ascii_lowercase();
                if lower.starts_with("http://") || lower.starts_with("https://") {
                    self.remote_images += 1;
                }
                // 跳过 1×1 跟踪像素和无 alt 的空图，减少纯文本模式噪音。
                let is_tracker = extract_attr(attrs, "width").as_deref() == Some("1")
                    && extract_attr(attrs, "height").as_deref() == Some("1");
                if !is_tracker && (!alt.is_empty() || !src.is_empty()) {
                    if self.in_cell {
                        if !alt.is_empty() {
                            self.push_span_text(&format!("[图片：{alt}]"));
                        }
                    } else {
                        self.flush_inline();
                        self.blocks.push(Block {
                            kind: BlockKind::Image { src, alt },
                            quote: self.quote,
                        });
                    }
                }
            }
            "b" | "strong" => {
                if closing {
                    self.style.bold = self.style.bold.saturating_sub(1);
                } else {
                    self.style.bold = self.style.bold.saturating_add(1);
                }
            }
            "i" | "em" => {
                if closing {
                    self.style.italic = self.style.italic.saturating_sub(1);
                } else {
                    self.style.italic = self.style.italic.saturating_add(1);
                }
            }
            "u" => {
                if closing {
                    self.style.underline = self.style.underline.saturating_sub(1);
                } else {
                    self.style.underline = self.style.underline.saturating_add(1);
                }
            }
            "s" | "strike" | "del" => {
                if closing {
                    self.style.strike = self.style.strike.saturating_sub(1);
                } else {
                    self.style.strike = self.style.strike.saturating_add(1);
                }
            }
            "code" => {
                if self.pre_depth == 0 {
                    if closing {
                        self.style.code = self.style.code.saturating_sub(1);
                    } else {
                        self.style.code = self.style.code.saturating_add(1);
                    }
                }
            }
            "a" => {
                if closing {
                    self.style.links.pop();
                } else if let Some(href) = extract_attr(attrs, "href") {
                    let href = href.trim().to_owned();
                    if !href.is_empty() {
                        self.style.links.push(href);
                    }
                }
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let level = name.as_bytes()[1].saturating_sub(b'0').clamp(1, 6);
                if closing {
                    self.flush_inline();
                    self.heading = None;
                } else {
                    self.flush_inline();
                    self.heading = Some(level);
                }
            }
            "blockquote" => {
                self.flush_inline();
                if closing {
                    self.quote = self.quote.saturating_sub(1);
                } else {
                    self.quote = self.quote.saturating_add(1);
                }
            }
            "pre" => {
                if closing {
                    self.pre_depth = self.pre_depth.saturating_sub(1);
                    if self.pre_depth == 0 {
                        self.flush_pre();
                    }
                } else {
                    self.flush_inline();
                    self.pre_depth = self.pre_depth.saturating_add(1);
                }
            }
            "ul" => {
                self.flush_inline();
                if closing {
                    self.lists.pop();
                } else {
                    self.lists.push(ListKind::Unordered);
                }
            }
            "ol" => {
                self.flush_inline();
                if closing {
                    self.lists.pop();
                } else {
                    self.lists.push(ListKind::Ordered(0));
                }
            }
            "li" => {
                self.flush_inline();
                if !closing {
                    let depth = self.lists.len().saturating_sub(1) as u8;
                    let marker = match self.lists.last_mut() {
                        Some(ListKind::Ordered(n)) => {
                            *n += 1;
                            format!("{n}.")
                        }
                        _ => "•".to_owned(),
                    };
                    self.pending_list_marker = Some((marker, depth));
                }
            }
            "table" => {
                if !closing {
                    self.table_depth += 1;
                    let is_layout = extract_attr(attrs, "role")
                        .is_some_and(|r| r.eq_ignore_ascii_case("presentation"));
                    if self.table_depth == 1 && !is_layout && self.collecting_table.is_none() {
                        self.flush_inline();
                        self.collecting_table = Some(Vec::new());
                    } else if self.table_depth > 1 && self.collecting_table.is_some() {
                        // 遇到嵌套表说明这是排版布局表，拍平为普通段落。
                        self.flatten_collecting_table();
                    }
                } else {
                    if self.table_depth == 1 {
                        self.flush_table();
                    }
                    self.table_depth = self.table_depth.saturating_sub(1);
                }
            }
            "tr" => {
                if self.collecting_table.is_some() {
                    if closing {
                        self.finish_cell();
                        if let Some(row) = self.current_row.take()
                            && !row.is_empty()
                            && let Some(tbl) = &mut self.collecting_table
                        {
                            tbl.push(row);
                        }
                    } else {
                        self.current_row = Some(Vec::new());
                    }
                } else {
                    self.flush_inline();
                }
            }
            "td" | "th" => {
                if self.collecting_table.is_some() {
                    if closing {
                        self.finish_cell();
                    } else {
                        self.finish_cell();
                        self.in_cell = true;
                        if name == "th" {
                            self.style.bold = self.style.bold.saturating_add(1);
                        }
                    }
                    if closing && name == "th" {
                        self.style.bold = self.style.bold.saturating_sub(1);
                    }
                } else {
                    self.flush_inline();
                }
            }
            "p" | "div" | "section" | "article" | "header" | "footer" | "main" => {
                if !self.in_cell {
                    self.flush_inline();
                } else if !self.spans.is_empty() {
                    self.push_span_text(" ");
                }
            }
            _ => {}
        }
    }

    fn handle_text(&mut self, raw: &str) {
        if self.skip_tag.is_some() || raw.is_empty() {
            return;
        }
        let decoded = decode_html_entities(raw);
        if self.pre_depth > 0 {
            self.pre_buf.push_str(&decoded);
            return;
        }
        let collapsed = collapse_html_whitespace(&decoded);
        if collapsed.is_empty() {
            return;
        }
        // 避免块首出现孤立空格。
        let text = if self.spans.is_empty() {
            collapsed.trim_start()
        } else {
            collapsed.as_str()
        };
        if text.is_empty() {
            return;
        }
        self.push_span_text(text);
    }

    fn push_span_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let span = Span {
            text: text.to_owned(),
            bold: self.style.bold > 0,
            italic: self.style.italic > 0,
            underline: self.style.underline > 0,
            strike: self.style.strike > 0,
            code: self.style.code > 0,
            link: self.style.links.last().cloned(),
        };
        if let Some(last) = self.spans.last_mut()
            && last.bold == span.bold
            && last.italic == span.italic
            && last.underline == span.underline
            && last.strike == span.strike
            && last.code == span.code
            && last.link == span.link
        {
            if last.text.ends_with(' ') && span.text.starts_with(' ') {
                last.text.push_str(span.text.trim_start_matches(' '));
            } else {
                last.text.push_str(&span.text);
            }
        } else {
            self.spans.push(span);
        }
    }

    fn finish_cell(&mut self) {
        if !self.in_cell {
            return;
        }
        self.in_cell = false;
        let spans = trim_spans(std::mem::take(&mut self.spans));
        if let Some(row) = &mut self.current_row {
            row.push(spans);
        }
    }

    fn flatten_collecting_table(&mut self) {
        self.finish_cell();
        if let Some(row) = self.current_row.take()
            && let Some(tbl) = &mut self.collecting_table
        {
            tbl.push(row);
        }
        if let Some(rows) = self.collecting_table.take() {
            for row in rows {
                for cell in row {
                    if !cell.is_empty() {
                        self.blocks.push(Block {
                            kind: BlockKind::Paragraph(cell),
                            quote: self.quote,
                        });
                    }
                }
            }
        }
    }

    fn flush_table(&mut self) {
        self.finish_cell();
        if let Some(row) = self.current_row.take()
            && !row.is_empty()
            && let Some(tbl) = &mut self.collecting_table
        {
            tbl.push(row);
        }
        let Some(rows) = self.collecting_table.take() else {
            return;
        };
        if rows.is_empty() {
            return;
        }
        // 单列或空表拍平为段落，多列且非空才保留为数据表。
        let max_cols = rows.iter().map(Vec::len).max().unwrap_or(0);
        if max_cols <= 1 {
            for row in rows {
                for cell in row {
                    if !cell.is_empty() {
                        self.blocks.push(Block {
                            kind: BlockKind::Paragraph(cell),
                            quote: self.quote,
                        });
                    }
                }
            }
        } else {
            self.blocks.push(Block {
                kind: BlockKind::Table(rows),
                quote: self.quote,
            });
        }
    }

    fn flush_pre(&mut self) {
        if self.pre_buf.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.pre_buf);
        let trimmed = text.trim_matches('\n').to_owned();
        if !trimmed.is_empty() {
            self.blocks.push(Block {
                kind: BlockKind::Preformatted(trimmed),
                quote: self.quote,
            });
        }
    }

    fn flush_inline(&mut self) {
        let spans = trim_spans(std::mem::take(&mut self.spans));
        if spans.is_empty() {
            self.pending_list_marker = None;
            return;
        }
        let kind = if let Some(level) = self.heading {
            BlockKind::Heading { level, spans }
        } else if let Some((marker, depth)) = self.pending_list_marker.take() {
            BlockKind::ListItem {
                marker,
                depth,
                spans,
            }
        } else {
            BlockKind::Paragraph(spans)
        };
        self.blocks.push(Block {
            kind,
            quote: self.quote,
        });
    }
}

fn trim_spans(mut spans: Vec<Span>) -> Vec<Span> {
    while let Some(first) = spans.first_mut() {
        let t = first.text.trim_start_matches([' ', '\n']);
        if t.is_empty() {
            spans.remove(0);
        } else {
            first.text = t.to_owned();
            break;
        }
    }
    while let Some(last) = spans.last_mut() {
        let t = last.text.trim_end_matches([' ', '\n']);
        if t.is_empty() {
            spans.pop();
        } else {
            last.text = t.to_owned();
            break;
        }
    }
    spans
}

fn find_tag_end(input: &str, start: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    let bytes = input.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

fn extract_attr(attrs: &str, name: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        if key_start == i {
            i += 1;
            continue;
        }
        let key = &attrs[key_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let val = if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let vstart = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                let slice = &attrs[vstart..i];
                if i < bytes.len() {
                    i += 1;
                }
                slice
            } else {
                let vstart = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                &attrs[vstart..i]
            }
        } else {
            ""
        };
        if key.eq_ignore_ascii_case(name) {
            return Some(decode_html_entities(val));
        }
    }
    None
}

fn collapse_html_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out
}

fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';').filter(|&s| s <= 12) {
            let entity = &after[..semi];
            if let Some(decoded) = decode_single_entity(entity) {
                out.push_str(&decoded);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn decode_single_entity(entity: &str) -> Option<String> {
    if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        let code = u32::from_str_radix(hex, 16).ok()?;
        return char::from_u32(code).map(|c| c.to_string());
    }
    if let Some(dec) = entity.strip_prefix('#') {
        let code: u32 = dec.parse().ok()?;
        return char::from_u32(code).map(|c| c.to_string());
    }
    let s = match entity {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" | "#39" => "'",
        "nbsp" => " ",
        "copy" => "©",
        "reg" => "®",
        "middot" => "·",
        "ndash" => "–",
        "mdash" => "—",
        "hellip" => "…",
        "laquo" => "«",
        "raquo" => "»",
        "rarr" => "→",
        "larr" => "←",
        _ => return None,
    };
    Some(s.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_paragraphs_and_quotes() {
        let doc = Document::from_plain_text("你好\n第二行\n\n> 引用\n>> 两层\n正文");
        let quotes: Vec<u8> = doc.blocks.iter().map(|b| b.quote).collect();
        assert_eq!(quotes, vec![0, 1, 2, 0]);
        assert_eq!(doc.plain_text(), "你好\n第二行\n\n引用\n\n两层\n\n正文");
    }

    #[test]
    fn linkify_trims_trailing_punctuation() {
        let spans = linkify("见 https://cpui.io/guides. 谢谢");
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[1].link.as_deref(), Some("https://cpui.io/guides"));
        assert_eq!(spans[2].text, ". 谢谢");
    }

    #[test]
    fn from_html_extracts_blocks_links_quotes_tables_and_remote_image_count() {
        let html = r#"
        <html><head><style>body{color:red}</style><title>忽略</title></head>
        <body>
          <h2>每周精选 &middot; 第 128 期</h2>
          <p>请阅读 <strong>重点</strong> 与 <a href="https://cpui.io">CPUI 官网</a>。</p>
          <blockquote><p>引用正文 &amp; <code>cargo test</code></p></blockquote>
          <ul><li>第一项</li><li>第二项</li></ul>
          <img src="https://example.com/banner.png" alt="横幅">
          <img src="https://track.example.com/px.gif" width="1" height="1" alt="">
          <table>
            <tr><th>商品</th><th>价格</th></tr>
            <tr><td>机械键盘</td><td>¥399</td></tr>
          </table>
        </body></html>"#;

        let doc = Document::from_html(html);
        assert_eq!(doc.remote_images, 2);
        let text = doc.plain_text();
        assert!(text.contains("每周精选 · 第 128 期"));
        assert!(text.contains("请阅读 重点 与 CPUI 官网。"));
        assert!(!text.contains("color:red"));
        assert!(doc.blocks.iter().any(|b| b.quote == 1));
        assert!(
            doc.blocks
                .iter()
                .any(|b| matches!(b.kind, BlockKind::Table(_)))
        );
        assert!(
            doc.blocks
                .iter()
                .any(|b| matches!(b.kind, BlockKind::ListItem { .. }))
        );
    }

    #[test]
    fn from_html_does_not_hang_on_unclosed_angle_brackets_or_quotes() {
        for sample in [
            "a < b",
            "<",
            "<<<",
            r#"<img src="https://example.com/x"#,
            "<a href='https://example.com/x>",
            "<p>前文 a < b</p><img src=\"unterminated",
            "<!-- unclosed comment < <",
        ] {
            let doc = Document::from_html(sample);
            let _ = doc.plain_text();
        }
        let math = Document::from_html("a < b");
        assert_eq!(math.plain_text(), "a < b");
        let broken = Document::from_html("<p>正常段落</p><a href='x>");
        assert!(broken.plain_text().contains("正常段落"));
    }

    #[test]
    fn fuzz_malformed_html_never_panics_or_hangs() {
        let alphabet: &[&str] = &[
            "<",
            ">",
            "</",
            "/>",
            "\"",
            "'",
            "<!--",
            "-->",
            "&",
            ";",
            "=",
            " ",
            "\n",
            "a",
            "p",
            "div",
            "table",
            "tr",
            "td",
            "img",
            "src",
            "href",
            "style",
            "script",
            "blockquote",
            "pre",
            "中",
            "文",
            "\u{202E}",
        ];
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let start = std::time::Instant::now();
        for case in 0..1500 {
            let len = (case % 64) + 1;
            let mut s = String::with_capacity(len * 4);
            for _ in 0..len {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                s.push_str(alphabet[(seed as usize) % alphabet.len()]);
            }
            let doc = Document::from_html(&s);
            let _ = doc.plain_text();
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "1500 组畸形 HTML 解析耗时过长：{:?}",
            start.elapsed()
        );
    }
}
