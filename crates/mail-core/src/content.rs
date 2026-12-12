//! 可直接排版的正文：HTML 或纯文本正文转换成的块序列。
//!
//! CPUI 没有 HTML 引擎，界面按这里的块逐个声明 `rich_text`、`image` 等组件。
//! 转换只保留阅读需要的结构（段落、标题、列表、引用、预排版、表格、图片、链接
//! 与粗斜体），样式表、脚本、表单等一律丢弃。

use serde::{Deserialize, Serialize};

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
                            .join("\t")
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
}
