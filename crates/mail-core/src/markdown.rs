//! Markdown → 邮件高兼容内联样式 HTML 与纯文本后备转换器（不依赖任何界面库）。
//!
//! 主流网页邮箱（Gmail / Outlook / QQ / 163）经常会剥离 `<style>` 块与 class 属性，
//! 因此这里直接把标题、段落、引用、代码块、表格与图片样式内联到标签 `style="..."` 中，
//! 同时对链接协议与原始 HTML 进行严格净化，确保发送安全且多端渲染一致。

use std::collections::HashSet;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::smtp::sanitize_quoted_html;

/// 将 Markdown 原文编译为适合邮件发送的 HTML 片段（不含外层 `<html>/<body>`，所有样式均内联）。
pub fn markdown_to_email_html(md: &str) -> String {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let parser = Parser::new_ext(md, opts);

    let mut out = String::with_capacity(md.len().saturating_mul(2) + 128);
    let mut table_alignments: Vec<Alignment> = Vec::new();
    let mut in_table_head = false;
    let mut table_col: usize = 0;
    let mut in_code_block = false;
    // 遇到被安全策略拦截的危险链接时，跳过其 `<a>` 包裹但保留内部可见文字。
    let mut link_open_stack: Vec<bool> = Vec::new();
    // 图片事件会把 alt 文本作为子 Text 事件吐出，缓冲后一并写入 `alt="..."`。
    let mut active_image: Option<(String, String, String)> = None;

    for event in parser {
        if let Some((ref mut _url, ref mut _title, ref mut alt)) = active_image {
            match event {
                Event::Text(t) | Event::Code(t) => {
                    alt.push_str(&t);
                    continue;
                }
                Event::SoftBreak | Event::HardBreak => {
                    alt.push(' ');
                    continue;
                }
                Event::End(TagEnd::Image) => {
                    let (url, title, alt_text) = active_image.take().unwrap();
                    if let Some(safe_src) = sanitize_image_url(&url) {
                        out.push_str("<img src=\"");
                        push_escaped_attr(&mut out, &safe_src);
                        out.push_str("\" alt=\"");
                        push_escaped_attr(&mut out, &alt_text);
                        if !title.is_empty() {
                            out.push_str("\" title=\"");
                            push_escaped_attr(&mut out, &title);
                        }
                        out.push_str(
                            "\" style=\"max-width: 100%; height: auto; border-radius: 4px; vertical-align: middle;\" />",
                        );
                    } else if !alt_text.is_empty() {
                        push_escaped_text(&mut out, &alt_text);
                    }
                    continue;
                }
                _ => continue,
            }
        }

        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {
                    out.push_str("<p style=\"margin: 0 0 10px 0; line-height: 1.6;\">");
                }
                Tag::Heading { level, .. } => {
                    let (tag_name, size, margin) = match level {
                        HeadingLevel::H1 => ("h1", "22px", "16px 0 10px 0"),
                        HeadingLevel::H2 => ("h2", "18px", "14px 0 8px 0"),
                        HeadingLevel::H3 => ("h3", "16px", "12px 0 6px 0"),
                        HeadingLevel::H4 => ("h4", "15px", "10px 0 6px 0"),
                        HeadingLevel::H5 => ("h5", "14px", "8px 0 4px 0"),
                        HeadingLevel::H6 => ("h6", "13px", "8px 0 4px 0"),
                    };
                    out.push_str(&format!(
                        "<{tag_name} style=\"margin: {margin}; font-size: {size}; font-weight: 600; line-height: 1.35;\">"
                    ));
                }
                Tag::BlockQuote(_) => {
                    out.push_str(
                        "<blockquote style=\"margin: 8px 0 10px 0; padding: 2px 0 2px 12px; border-left: 3px solid #d0d7de; color: #57606a;\">",
                    );
                }
                Tag::CodeBlock(kind) => {
                    in_code_block = true;
                    let _ = kind;
                    let lang_attr = match &kind {
                        CodeBlockKind::Fenced(lang) if !lang.trim().is_empty() => {
                            format!(
                                " data-lang=\"{}\"",
                                escape_attr_owned(lang.split_whitespace().next().unwrap_or(""))
                            )
                        }
                        _ => String::new(),
                    };
                    out.push_str(&format!(
                        "<pre{lang_attr} style=\"margin: 8px 0 10px 0; padding: 10px 12px; background: #f6f8fa; border: 1px solid #d0d7de; border-radius: 6px; overflow-x: auto; white-space: pre-wrap; font-family: ui-monospace, SFMono-Regular, Consolas, 'Liberation Mono', Menlo, monospace; font-size: 13px; line-height: 1.5;\"><code style=\"font-family: inherit; background: transparent;\">"
                    ));
                }
                Tag::List(Some(start)) => {
                    if start == 1 {
                        out.push_str("<ol style=\"margin: 0 0 10px 0; padding-left: 22px;\">");
                    } else {
                        out.push_str(&format!(
                            "<ol start=\"{start}\" style=\"margin: 0 0 10px 0; padding-left: 22px;\">"
                        ));
                    }
                }
                Tag::List(None) => {
                    out.push_str("<ul style=\"margin: 0 0 10px 0; padding-left: 22px;\">");
                }
                Tag::Item => {
                    out.push_str("<li style=\"margin: 2px 0; line-height: 1.6;\">");
                }
                Tag::Emphasis => out.push_str("<em>"),
                Tag::Strong => out.push_str("<strong>"),
                Tag::Strikethrough => out.push_str("<del>"),
                Tag::Link {
                    dest_url, title, ..
                } => {
                    if let Some(safe_href) = sanitize_link_url(&dest_url) {
                        out.push_str("<a href=\"");
                        push_escaped_attr(&mut out, &safe_href);
                        if !title.is_empty() {
                            out.push_str("\" title=\"");
                            push_escaped_attr(&mut out, &title);
                        }
                        out.push_str("\" style=\"color: #2563eb; text-decoration: underline;\">");
                        link_open_stack.push(true);
                    } else {
                        link_open_stack.push(false);
                    }
                }
                Tag::Image {
                    dest_url, title, ..
                } => {
                    active_image =
                        Some((dest_url.into_string(), title.into_string(), String::new()));
                }
                Tag::Table(aligns) => {
                    table_alignments = aligns;
                    out.push_str(
                        "<table style=\"border-collapse: collapse; margin: 10px 0; width: auto; max-width: 100%; font-size: 13px;\">",
                    );
                }
                Tag::TableHead => {
                    in_table_head = true;
                    table_col = 0;
                    out.push_str("<thead><tr>");
                }
                Tag::TableRow => {
                    table_col = 0;
                    out.push_str("<tr>");
                }
                Tag::TableCell => {
                    let align_css = match table_alignments.get(table_col).copied() {
                        Some(Alignment::Left) => " text-align: left;",
                        Some(Alignment::Center) => " text-align: center;",
                        Some(Alignment::Right) => " text-align: right;",
                        _ => "",
                    };
                    table_col += 1;
                    if in_table_head {
                        out.push_str(&format!(
                            "<th style=\"border: 1px solid #d0d7de; padding: 6px 10px; background: #f6f8fa; font-weight: 600;{align_css}\">"
                        ));
                    } else {
                        out.push_str(&format!(
                            "<td style=\"border: 1px solid #d0d7de; padding: 6px 10px;{align_css}\">"
                        ));
                    }
                }
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph => out.push_str("</p>"),
                TagEnd::Heading(level) => {
                    let tag_name = match level {
                        HeadingLevel::H1 => "h1",
                        HeadingLevel::H2 => "h2",
                        HeadingLevel::H3 => "h3",
                        HeadingLevel::H4 => "h4",
                        HeadingLevel::H5 => "h5",
                        HeadingLevel::H6 => "h6",
                    };
                    out.push_str(&format!("</{tag_name}>"));
                }
                TagEnd::BlockQuote(_) => out.push_str("</blockquote>"),
                TagEnd::CodeBlock => {
                    in_code_block = false;
                    out.push_str("</code></pre>");
                }
                TagEnd::List(ordered) => {
                    out.push_str(if ordered { "</ol>" } else { "</ul>" });
                }
                TagEnd::Item => out.push_str("</li>"),
                TagEnd::Emphasis => out.push_str("</em>"),
                TagEnd::Strong => out.push_str("</strong>"),
                TagEnd::Strikethrough => out.push_str("</del>"),
                TagEnd::Link => {
                    if link_open_stack.pop().unwrap_or(false) {
                        out.push_str("</a>");
                    }
                }
                TagEnd::Table => {
                    table_alignments.clear();
                    out.push_str("</tbody></table>");
                }
                TagEnd::TableHead => {
                    in_table_head = false;
                    out.push_str("</tr></thead><tbody>");
                }
                TagEnd::TableRow => out.push_str("</tr>"),
                TagEnd::TableCell => {
                    out.push_str(if in_table_head { "</th>" } else { "</td>" });
                }
                _ => {}
            },
            Event::Text(text) => {
                push_escaped_text(&mut out, &text);
            }
            Event::Code(code) => {
                out.push_str(
                    "<code style=\"padding: 1px 5px; background: #f3f4f6; border-radius: 4px; font-family: ui-monospace, SFMono-Regular, Consolas, 'Liberation Mono', Menlo, monospace; font-size: 90%;\">",
                );
                push_escaped_text(&mut out, &code);
                out.push_str("</code>");
            }
            Event::Html(raw) | Event::InlineHtml(raw) => {
                let cleaned = sanitize_quoted_html(&raw);
                out.push_str(&cleaned);
            }
            Event::SoftBreak => {
                if in_code_block {
                    out.push('\n');
                } else {
                    out.push_str("<br>");
                }
            }
            Event::HardBreak => out.push_str("<br>"),
            Event::Rule => {
                out.push_str(
                    "<hr style=\"border: 0; border-top: 1px solid #d0d7de; margin: 14px 0;\">",
                );
            }
            Event::TaskListMarker(checked) => {
                out.push_str(if checked { "☑ " } else { "☐ " });
            }
            _ => {}
        }
    }

    out
}

/// 将 Markdown 编译为清晰可读的 `text/plain` 后备正文（供不支持 HTML 的收件端与摘要使用）。
pub fn markdown_to_plain_text(md: &str) -> String {
    let opts = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let parser = Parser::new_ext(md, opts);

    let mut out = String::with_capacity(md.len());
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut link_urls: Vec<String> = Vec::new();
    let mut in_table_row = false;
    let mut cell_in_row = 0usize;

    for event in parser {
        match event {
            Event::Start(Tag::Paragraph | Tag::Heading { .. } | Tag::BlockQuote(_)) => {
                if !out.is_empty() && !out.ends_with("\n\n") {
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push('\n');
                }
            }
            Event::Start(Tag::List(start)) => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                list_stack.push(start);
            }
            Event::End(TagEnd::List(_)) => {
                list_stack.pop();
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            Event::Start(Tag::Item) => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                let indent = "  ".repeat(list_stack.len().saturating_sub(1));
                out.push_str(&indent);
                match list_stack.last_mut() {
                    Some(Some(num)) => {
                        out.push_str(&format!("{num}. "));
                        *num += 1;
                    }
                    _ => out.push_str("- "),
                }
            }
            Event::Start(Tag::CodeBlock(_)) => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            Event::Start(Tag::Link { dest_url, .. }) => {
                link_urls.push(dest_url.into_string());
            }
            Event::End(TagEnd::Link) => {
                if let Some(url) = link_urls.pop()
                    && !url.trim().is_empty()
                    && sanitize_link_url(&url).is_some()
                    && !out.ends_with(&url)
                {
                    out.push_str(&format!(" ({url})"));
                }
            }
            Event::Start(Tag::TableHead | Tag::TableRow) => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                in_table_row = true;
                cell_in_row = 0;
            }
            Event::End(TagEnd::TableHead | TagEnd::TableRow) => {
                in_table_row = false;
                out.push('\n');
            }
            Event::Start(Tag::TableCell) => {
                if in_table_row && cell_in_row > 0 {
                    out.push_str(" | ");
                }
                cell_in_row += 1;
            }
            Event::Text(t) | Event::Code(t) => out.push_str(&t),
            Event::SoftBreak | Event::HardBreak => out.push('\n'),
            Event::Rule => {
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str("---\n");
            }
            Event::TaskListMarker(checked) => {
                out.push_str(if checked { "[x] " } else { "[ ] " });
            }
            _ => {}
        }
    }
    out.trim().to_owned()
}

/// 将编排好的正文 HTML 片段与可选的回复/转发引用组装为完整的 HTML 邮件文档。
pub fn build_composed_html(
    body_inner_html: &str,
    quote_header: Option<&str>,
    quoted_html: Option<&str>,
) -> String {
    let quote_cleaned = quoted_html
        .map(sanitize_quoted_html)
        .filter(|s| !s.trim().is_empty());
    let mut html = String::with_capacity(
        body_inner_html.len() + quote_cleaned.as_ref().map_or(0, String::len) + 320,
    );
    html.push_str("<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head><body>");
    html.push_str("<div style=\"font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', 'Microsoft YaHei', sans-serif; font-size: 14px; line-height: 1.6; color: #1f2328;\">");
    html.push_str(body_inner_html);
    html.push_str("</div>");
    if let Some(cleaned) = quote_cleaned {
        if let Some(header) = quote_header.filter(|h| !h.trim().is_empty()) {
            html.push_str("<div style=\"margin-top: 16px; color: #57606a; font-size: 12px;\">");
            for (idx, line) in header.replace("\r\n", "\n").split('\n').enumerate() {
                if idx > 0 {
                    html.push_str("<br>");
                }
                push_escaped_text(&mut html, line);
            }
            html.push_str("</div>");
        }
        html.push_str(
            "<blockquote style=\"margin: 8px 0 0 0; padding: 0 0 0 12px; border-left: 3px solid #d0d7de;\">",
        );
        html.push_str(&cleaned);
        html.push_str("</blockquote>");
    }
    html.push_str("</body></html>");
    html
}

/// 提取正文（Markdown 或 HTML）中引用的所有 `cid:` 标识符（小写归一化），用于发信时剔除已删掉的孤儿贴图。
pub fn extract_referenced_cids(text: &str) -> HashSet<String> {
    let mut cids = HashSet::new();
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i + 4 <= bytes.len() {
        if &bytes[i..i + 4] == b"cid:" {
            let start = i + 4;
            let mut end = start;
            while end < text.len() {
                let b = bytes[end];
                if b.is_ascii_whitespace() || matches!(b, b')' | b'"' | b'\'' | b'>' | b']' | b'<')
                {
                    break;
                }
                end += 1;
            }
            let cid = text[start..end]
                .trim()
                .trim_matches(|c| c == '<' || c == '>');
            if !cid.is_empty() {
                cids.insert(cid.to_ascii_lowercase());
            }
            i = end;
        } else {
            i += 1;
        }
    }
    cids
}

fn sanitize_link_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
    {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

fn sanitize_image_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("cid:")
        || lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("data:image/")
    {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

fn push_escaped_text(out: &mut String, input: &str) {
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

fn push_escaped_attr(out: &mut String, input: &str) {
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
}

fn escape_attr_owned(input: &str) -> String {
    let mut s = String::with_capacity(input.len());
    push_escaped_attr(&mut s, input);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_headings_lists_code_tables_and_inline_styles() {
        let md = "# 项目周报\n\n- **进展**：已完成 `v0.2.1`\n- ~~旧计划~~\n\n> 引用提示\n\n| 模块 | 状态 |\n|---|---:|\n| 邮件 | 完成 |\n\n![截图](cid:img-1@mini-mail)";
        let html = markdown_to_email_html(md);
        assert!(html.contains("<h1 style="));
        assert!(html.contains("<strong>进展</strong>"));
        assert!(html.contains("<code style="));
        assert!(html.contains("<del>旧计划</del>"));
        assert!(html.contains("<blockquote style="));
        assert!(html.contains("<table style="));
        assert!(html.contains("text-align: right;"));
        assert!(html.contains("<img src=\"cid:img-1@mini-mail\" alt=\"截图\""));

        let plain = markdown_to_plain_text(md);
        assert!(plain.contains("项目周报"));
        assert!(plain.contains("- 进展：已完成 v0.2.1"));
        assert!(plain.contains("模块 | 状态"));
    }

    #[test]
    fn blocks_javascript_links_and_sanitizes_raw_html() {
        let md = "[危险点击](javascript:alert(1)) [正常](https://example.com) <script>evil()</script><b>安全</b>";
        let html = markdown_to_email_html(md);
        assert!(!html.contains("javascript:"));
        assert!(!html.contains("<script"));
        assert!(html.contains("危险点击"));
        assert!(html.contains("href=\"https://example.com\""));
        assert!(html.contains("<b>安全</b>"));
    }

    #[test]
    fn extracts_referenced_cids_from_markdown_and_html() {
        let text = "见图 ![a](cid:Img-1@mini-mail) 以及 <img src=\"cid:img-2@mini-mail\">";
        let cids = extract_referenced_cids(text);
        assert!(cids.contains("img-1@mini-mail"));
        assert!(cids.contains("img-2@mini-mail"));
        assert_eq!(cids.len(), 2);
    }
}
