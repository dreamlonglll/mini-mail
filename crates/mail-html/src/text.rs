//! 纯文本正文转成 HTML，好让纯文本邮件与 HTML 邮件走同一条渲染路径。
//!
//! 只做三件事：转义、行首 `>` 变成嵌套的 `<blockquote>`、网址变成链接。
//! 换行和空白由 `white-space: pre-wrap` 保留。

/// 把纯文本正文转成一段 HTML。
pub fn plain_text_to_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 256);
    out.push_str("<div style=\"white-space:pre-wrap;font-family:inherit\">");
    let mut depth = 0usize;
    for line in text.lines() {
        let (level, rest) = quote_level(line);
        while depth < level {
            out.push_str("<blockquote>");
            depth += 1;
        }
        while depth > level {
            out.push_str("</blockquote>");
            depth -= 1;
        }
        push_linkified(&mut out, rest);
        out.push('\n');
    }
    while depth > 0 {
        out.push_str("</blockquote>");
        depth -= 1;
    }
    out.push_str("</div>");
    out
}

fn quote_level(line: &str) -> (usize, &str) {
    let mut level = 0;
    let mut rest = line;
    while let Some(after) = rest.trim_start_matches(' ').strip_prefix('>') {
        level += 1;
        rest = after;
    }
    if level > 0 {
        rest = rest.strip_prefix(' ').unwrap_or(rest);
    }
    (level, rest)
}

fn push_linkified(out: &mut String, text: &str) {
    let mut rest = text;
    while let Some(start) = find_url(rest) {
        push_escaped(out, &rest[..start]);
        let len = rest[start..]
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '）' | '，' | '。'))
            .unwrap_or(rest.len() - start);
        let mut url = &rest[start..start + len];
        while let Some(last) = url.chars().last() {
            if matches!(last, '.' | ',' | ')' | ';' | ':' | '!' | '?' | '\'') {
                url = &url[..url.len() - last.len_utf8()];
            } else {
                break;
            }
        }
        out.push_str("<a href=\"");
        push_escaped(out, url);
        out.push_str("\">");
        push_escaped(out, url);
        out.push_str("</a>");
        rest = &rest[start + url.len()..];
    }
    push_escaped(out, rest);
}

fn find_url(text: &str) -> Option<usize> {
    match (text.find("http://"), text.find("https://")) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn push_escaped(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_links_and_escaping() {
        let html = plain_text_to_html("见 https://a.b/c. <好>\n> 引用\n>> 两层\n正文");
        assert!(html.contains("<a href=\"https://a.b/c\">https://a.b/c</a>. &lt;好&gt;"));
        assert!(
            html.contains("<blockquote>引用\n<blockquote>两层\n</blockquote></blockquote>正文")
        );
    }
}
