//! 搜索关键词的拆分、匹配与命中片段。
//!
//! 存储层（判定命中、截取正文片段）和界面（列表高亮）共用这里的规则，
//! 保证界面上标出的位置就是搜索实际命中的位置。

use std::ops::Range;

use crate::model::MessageSummary;

/// 一条搜索结果。
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub message: MessageSummary,
    /// 有关键词只出现在正文里时，正文中第一个这类命中处的上下文（已压成一行）；
    /// 关键词都能在发件人、主题、预览里看到时为 `None`。
    pub snippet: Option<String>,
}

/// 片段在命中处之前保留的字符数。
const SNIPPET_LEAD_CHARS: usize = 12;
/// 片段最多保留的字符数（列表里只显示一行，够填满即可）。
const SNIPPET_MAX_CHARS: usize = 90;

/// 把搜索框里的内容拆成关键词：按空白切分、转小写、去掉空词。
pub fn query_terms(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(str::to_lowercase)
        .filter(|t| !t.is_empty())
        .collect()
}

/// 不区分大小写地在 `haystack` 里从字节偏移 `from` 起查找 `needle`（`needle` 须已转小写）。
///
/// 返回的是 `haystack` 原文中的字节范围，可直接用来切片。
pub fn find_ignore_case(haystack: &str, needle: &str, from: usize) -> Option<Range<usize>> {
    if needle.is_empty() || from > haystack.len() {
        return None;
    }
    let first = needle.chars().next()?;
    for (offset, c) in haystack[from..].char_indices() {
        let start = from + offset;
        // 快速排除：首字符转小写后对不上就跳过。
        if !c.to_lowercase().next().is_some_and(|lc| lc == first) {
            continue;
        }
        if let Some(end) = match_at(haystack, start, needle) {
            return Some(start..end);
        }
    }
    None
}

/// `haystack[start..]` 是否以 `needle` 开头（逐字符转小写比较）；是则返回匹配结束的字节偏移。
fn match_at(haystack: &str, start: usize, needle: &str) -> Option<usize> {
    let mut want = needle.chars();
    let mut pending = want.next();
    for (offset, c) in haystack[start..].char_indices() {
        for lc in c.to_lowercase() {
            match pending {
                Some(w) if w == lc => pending = want.next(),
                Some(_) => return None,
                // 需要的字符已经比完，但这个大写字符转小写后还多出字符：不算完整匹配。
                None => return None,
            }
        }
        if pending.is_none() {
            return Some(start + offset + c.len_utf8());
        }
    }
    None
}

/// `text` 中所有关键词出现的位置，按起点排序并合并重叠部分。
pub fn match_ranges(text: &str, terms: &[String]) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    for term in terms {
        let mut from = 0;
        while let Some(found) = find_ignore_case(text, term, from) {
            from = found.end;
            ranges.push(found);
        }
    }
    ranges.sort_by_key(|r| r.start);
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

/// 若有关键词在列表可见的文字（发件人、主题、预览）里都找不到、只在正文里，
/// 返回正文中第一个这类关键词附近的一行片段；否则返回 `None`。
pub fn body_snippet(message: &MessageSummary, body_text: &str, terms: &[String]) -> Option<String> {
    let from = message
        .from
        .as_ref()
        .map(|a| a.to_string())
        .unwrap_or_default();
    let visible = [
        from.as_str(),
        message.subject.as_str(),
        message.preview.as_str(),
    ];
    let hidden = terms.iter().find(|term| {
        visible
            .iter()
            .all(|text| find_ignore_case(text, term, 0).is_none())
    })?;
    let body = collapse_whitespace(body_text);
    let found = find_ignore_case(&body, hidden, 0)?;
    Some(snippet_around(&body, found.start))
}

/// 把连续空白（含换行）压成一个空格，并去掉首尾空白；两侧都是中日韩文字时直接相连，不插空格。
fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(64 * 1024));
    for word in text.split_whitespace() {
        let joins_cjk =
            out.chars().next_back().is_some_and(is_cjk) && word.chars().next().is_some_and(is_cjk);
        if !out.is_empty() && !joins_cjk {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// 中日韩文字与全角标点：换行处不需要用空格隔开。
fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{2E80}'..='\u{9FFF}'      // 部首、标点、假名、注音、统一汉字等
        | '\u{AC00}'..='\u{D7AF}'    // 韩文音节
        | '\u{F900}'..='\u{FAFF}'    // 兼容汉字
        | '\u{FF00}'..='\u{FFEF}'    // 全角字符
    )
}

/// 以字节偏移 `at` 处的命中为中心截一段：前面留 [`SNIPPET_LEAD_CHARS`] 个字符，总长不超过 [`SNIPPET_MAX_CHARS`]。
fn snippet_around(text: &str, at: usize) -> String {
    let lead_start = text[..at]
        .char_indices()
        .rev()
        .nth(SNIPPET_LEAD_CHARS - 1)
        .map_or(0, |(i, _)| i);
    let tail = &text[lead_start..];
    let end = tail
        .char_indices()
        .nth(SNIPPET_MAX_CHARS)
        .map_or(tail.len(), |(i, _)| i);
    let mut snippet = String::with_capacity(end + 6);
    if lead_start > 0 {
        snippet.push('…');
    }
    snippet.push_str(tail[..end].trim());
    if end < tail.len() {
        snippet.push('…');
    }
    snippet
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Address, Flags};

    fn summary(subject: &str, preview: &str) -> MessageSummary {
        MessageSummary {
            id: 1,
            account_id: 1,
            folder_id: 1,
            uid: 1,
            message_id: None,
            subject: subject.to_owned(),
            from: Some(Address::new("张伟", "zhang@example.com")),
            reply_to: Vec::new(),
            to: Vec::new(),
            cc: Vec::new(),
            date: 0,
            preview: preview.to_owned(),
            flags: Flags::default(),
            has_attachments: false,
            size: 0,
            in_reply_to: None,
            references: None,
            sender_auth_aligned: false,
        }
    }

    #[test]
    fn terms_split_and_lowercase() {
        assert_eq!(query_terms("  Rust  构建 "), vec!["rust", "构建"]);
        assert!(query_terms("   ").is_empty());
    }

    #[test]
    fn find_ignore_case_returns_original_byte_range() {
        let text = "每日 Build 报告";
        let range = find_ignore_case(text, "build", 0).unwrap();
        assert_eq!(&text[range], "Build");
        assert!(find_ignore_case(text, "build", 8).is_none());
        assert_eq!(&text[find_ignore_case(text, "报告", 0).unwrap()], "报告");
    }

    #[test]
    fn match_ranges_merges_overlaps() {
        let text = "Rust rustacean RUST";
        let ranges = match_ranges(text, &["rust".to_owned(), "rustacean".to_owned()]);
        assert_eq!(ranges, vec![0..4, 5..14, 15..19]);
    }

    #[test]
    fn snippet_only_when_term_hidden_in_body() {
        let msg = summary("每日构建报告", "构建耗时 4 分钟");
        let body = "第一行\n\n第二行写着：测试 312 个全部通过，产物已上传。";
        assert!(body_snippet(&msg, body, &["构建".to_owned()]).is_none());
        let snippet = body_snippet(&msg, body, &["产物".to_owned()]).unwrap();
        assert!(snippet.contains("产物已上传"), "{snippet}");
        assert!(!snippet.contains('\n'));
        // 中文换行处直接相连，英文单词之间仍保留空格。
        assert_eq!(
            collapse_whitespace("有空。\n  另外\n附上 the\n\nfile"),
            "有空。另外附上 the file"
        );
    }

    #[test]
    fn snippet_marks_cut_with_ellipsis() {
        let text = "甲".repeat(40) + "命中" + &"乙".repeat(200);
        let snippet = snippet_around(&text, "甲".len() * 40);
        assert!(snippet.starts_with('…') && snippet.ends_with('…'));
        assert!(snippet.contains("命中"));
        assert!(snippet.chars().count() <= SNIPPET_MAX_CHARS + 2);
    }
}
