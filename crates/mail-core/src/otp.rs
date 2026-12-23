//! 邮件验证码（OTP）本地识别模块。
//!
//! 覆盖中文与英文邮件中的常见验证码形式：
//! - 纯数字（4~8 位，含 `041 305`、`123-456`、`1 2 3 4 5 6`、`G-583920` 等分组/前缀形式）；
//! - 英文数字字母混合码（4~10 位，如 `A7K9M2`、`X7K9-P2M4`、`A3F 9K2`）；
//! - 纯英文大写字母验证码（4~8 位或 `XXXX-XXXX` 设备码，如 `KMPQRT`、`WDJB-MJHT`）。
//!
//! 所有规则完全本地离线执行，结合上下文关键词、孤立大字行特征与负样本过滤（日期、时间、
//! URL、邮箱、金额、色值、版本号、订单号、优惠码、发件人名称等）严格控制误报。

use std::cell::OnceCell;
use std::collections::HashSet;

use crate::content::Document;

/// 从邮件中识别出的验证码。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedOtp {
    /// 规整后可直接粘贴使用的验证码文本（例如 `041 305` → `041305`，`G-583920` → `583920`）。
    pub code: String,
}

/// 仅凭邮件主题与发件人判断是否疑似验证码邮件（用于收件箱增量同步时决定是否静默预取正文）。
pub fn looks_like_otp_header(
    subject: &str,
    sender_email: Option<&str>,
    sender_name: Option<&str>,
) -> bool {
    let subj_lower = subject.to_ascii_lowercase();
    if has_negative_code_context(&subj_lower, subject) {
        return false;
    }
    if contains_strong_otp_keyword(&subj_lower, subject)
        || contains_header_otp_hint(&subj_lower, subject)
    {
        return true;
    }
    // 某些服务商主题仅写 "Link" / "Your request"，结合认证类发件人前缀做轻量兜底。
    if contains_generic_code_word(&subj_lower) {
        let sender_blob = format!(
            "{} {}",
            sender_email.unwrap_or_default().to_ascii_lowercase(),
            sender_name.unwrap_or_default().to_ascii_lowercase()
        );
        if [
            "verify",
            "auth",
            "security",
            "otp",
            "login",
            "account",
            "noreply",
            "no-reply",
            "notification",
        ]
        .iter()
        .any(|k| sender_blob.contains(k))
        {
            return true;
        }
    }
    false
}

/// 仅从邮件主题中提取验证码（无需下载正文）。
pub fn extract_from_subject(subject: &str) -> Option<DetectedOtp> {
    extract_from_message_with_sender(subject, None, None, None, None)
}

/// 从邮件主题与可选正文（纯文本 / HTML）中提取最可信的验证码。
pub fn extract_from_message(
    subject: &str,
    body_text: Option<&str>,
    body_html: Option<&str>,
) -> Option<DetectedOtp> {
    extract_from_message_with_sender(subject, body_text, body_html, None, None)
}

/// 带发件人信息的验证码提取：会排除发件人名称与域名词汇，避免把纯大写品牌名误判成字母验证码。
pub fn extract_from_message_with_sender(
    subject: &str,
    body_text: Option<&str>,
    body_html: Option<&str>,
    sender_name: Option<&str>,
    sender_email: Option<&str>,
) -> Option<DetectedOtp> {
    let sender_tokens = collect_sender_tokens(sender_name, sender_email);
    let clean_subject = normalize_unicode_spaces(subject);

    let mut body_sources: Vec<String> = Vec::new();
    if let Some(text) = body_text
        && !text.trim().is_empty()
    {
        body_sources.push(normalize_unicode_spaces(text));
    }
    if let Some(html) = body_html
        && !html.trim().is_empty()
    {
        let plain = Document::from_html(html).plain_text();
        if !plain.trim().is_empty() {
            body_sources.push(normalize_unicode_spaces(&plain));
        }
    }

    let subject_has_otp = has_otp_context(&clean_subject);
    let subject_candidates = score_lines(
        &[clean_subject.as_str()],
        subject_has_otp,
        &sender_tokens,
        true,
    );

    let mut body_candidates: Vec<ScoredCandidate> = Vec::new();
    for source in &body_sources {
        let lines: Vec<&str> = source
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if lines.is_empty() {
            continue;
        }
        let body_has_otp = subject_has_otp || lines.iter().any(|l| has_otp_context(l));
        if !body_has_otp {
            continue;
        }
        body_candidates.extend(score_lines(&lines, body_has_otp, &sender_tokens, false));
    }

    // 合并主题与正文候选：若两者提取到同一个规整验证码（例如主题 `041 305` 与正文 `041305`），
    // 说明交叉印证，给予显著加分。
    // 正文可以有几万行候选，用集合查而不是逐对比较。
    let codes = |list: &[ScoredCandidate]| -> HashSet<String> {
        list.iter().map(|c| c.code.to_ascii_uppercase()).collect()
    };
    let subject_codes = codes(&subject_candidates);
    let body_codes = codes(&body_candidates);
    let mut best: Option<ScoredCandidate> = None;
    let mut all = subject_candidates;
    all.extend(body_candidates);

    for cand in &mut all {
        let code = cand.code.to_ascii_uppercase();
        if subject_codes.contains(&code) && body_codes.contains(&code) {
            cand.score += 25;
        }
    }

    for cand in all {
        if cand.score < MIN_ACCEPT_SCORE {
            continue;
        }
        let replace = match &best {
            None => true,
            Some(prev) => {
                cand.score > prev.score
                    || (cand.score == prev.score && cand.prefer_rank() > prev.prefer_rank())
            }
        };
        if replace {
            best = Some(cand);
        }
    }

    best.map(|b| DetectedOtp { code: b.code })
}

const MIN_ACCEPT_SCORE: i32 = 75;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TokenKind {
    Digits,
    AlnumMixed,
    UpperLetters,
    LowerOrMixedLetters,
}

#[derive(Clone, Debug)]
struct Candidate {
    start: usize,
    end: usize,
    code: String,
    kind: TokenKind,
    /// 是否由多个分隔段拼接而成（如 `041 305`、`X7K9-P2M4`）。
    grouped: bool,
}

#[derive(Clone, Debug)]
struct ScoredCandidate {
    code: String,
    kind: TokenKind,
    score: i32,
}

impl ScoredCandidate {
    fn prefer_rank(&self) -> (u8, u8) {
        let kind_rank = match self.kind {
            TokenKind::Digits => 3,
            TokenKind::AlnumMixed => 2,
            TokenKind::UpperLetters => 1,
            TokenKind::LowerOrMixedLetters => 0,
        };
        let len_rank = if self.code.len() == 6 { 2 } else { 1 };
        (kind_rank, len_rank)
    }
}

fn collect_sender_tokens(name: Option<&str>, email: Option<&str>) -> HashSet<String> {
    let mut out = HashSet::new();
    for raw in [name, email].into_iter().flatten() {
        for part in raw.split(|c: char| !c.is_ascii_alphanumeric()) {
            if part.len() >= 3 {
                out.insert(part.to_ascii_uppercase());
            }
        }
    }
    out
}

/// 规整 Unicode 空白并剥离零宽字符（部分 HTML 验证码邮件会在数字间插入 `&nbsp;` 或零宽空格）。
fn normalize_unicode_spaces(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}' | '\u{00ad}' => {}
            '\u{00a0}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => {
                out.push(' ');
            }
            '\r' => {}
            _ => out.push(ch),
        }
    }
    out
}

fn score_lines(
    lines: &[&str],
    doc_has_otp: bool,
    sender_tokens: &HashSet<String>,
    is_subject: bool,
) -> Vec<ScoredCandidate> {
    let mut results = Vec::new();
    if !doc_has_otp {
        return results;
    }

    let line_otp_flags: Vec<bool> = lines.iter().map(|l| has_otp_context(l)).collect();
    let line_neg_flags: Vec<bool> = lines
        .iter()
        .map(|l| {
            let lower = l.to_ascii_lowercase();
            has_negative_code_context(&lower, l)
        })
        .collect();

    for (idx, &raw_line) in lines.iter().enumerate() {
        if raw_line.trim().is_empty() {
            continue;
        }
        // 整行是明显的促销/订单/错误码上下文且没有强验证码词时跳过。
        let line_lower = raw_line.to_ascii_lowercase();
        let line_has_strong = contains_strong_otp_keyword(&line_lower, raw_line);
        if line_neg_flags[idx] && !line_has_strong {
            continue;
        }

        let masked = mask_noise_spans(raw_line);
        let candidates = extract_line_candidates(&masked, sender_tokens);
        if candidates.is_empty() {
            continue;
        }

        let line_has_otp = line_otp_flags[idx];
        let prev_has_otp = idx > 0 && line_otp_flags[idx - 1];
        let nearby_has_otp =
            (idx.saturating_sub(6)..=(idx + 6).min(lines.len() - 1)).any(|j| line_otp_flags[j]);
        let prev_ends_with_label = idx > 0 && line_ends_with_otp_prompt(lines[idx - 1]);
        let context = LineContext::new(&masked);

        for cand in candidates {
            let before = &masked[..cand.start];
            let after = &masked[cand.end..];

            if has_negative_prefix(before) || has_negative_suffix(after) {
                continue;
            }

            // 检查是否是一行中仅包含该验证码本身（允许少量包裹标点，如 `[041305]`、`041305`）。
            let standalone = !is_subject && context.is_standalone(cand.start, cand.end);
            let direct_after_label = context.is_direct_label_before(cand.start);
            let direct_before_label = is_direct_label_after(after);

            // 4 位年份（1990..=2099）若非紧跟显式标签或孤立行（且上行是验证码提示），直接排除。
            if cand.kind == TokenKind::Digits
                && cand.code.len() == 4
                && !cand.grouped
                && is_plausible_year(&cand.code)
                && !direct_after_label
                && !(standalone && prev_ends_with_label)
            {
                continue;
            }

            // 纯小写/混合大小写字母码仅在紧跟明确强标签时才放行，防误匹配正文英文词。
            if cand.kind == TokenKind::LowerOrMixedLetters
                && !(direct_after_label && line_has_strong)
            {
                continue;
            }

            let mut score: i32 = 0;

            if direct_after_label {
                score = match cand.kind {
                    TokenKind::Digits => {
                        if cand.code.len() == 6 {
                            120
                        } else {
                            110
                        }
                    }
                    TokenKind::AlnumMixed => 114,
                    TokenKind::UpperLetters => 102,
                    TokenKind::LowerOrMixedLetters => 84,
                };
                if line_has_strong {
                    score += 8;
                }
            } else if direct_before_label {
                score = match cand.kind {
                    TokenKind::Digits => {
                        if cand.code.len() == 6 {
                            115
                        } else {
                            105
                        }
                    }
                    TokenKind::AlnumMixed => 108,
                    TokenKind::UpperLetters => 94,
                    TokenKind::LowerOrMixedLetters => 0,
                };
            } else if standalone && (prev_ends_with_label || nearby_has_otp) {
                score = match cand.kind {
                    TokenKind::Digits => {
                        if cand.code.len() == 6 {
                            112
                        } else {
                            98
                        }
                    }
                    TokenKind::AlnumMixed => 104,
                    TokenKind::UpperLetters => 92,
                    TokenKind::LowerOrMixedLetters => 0,
                };
                if prev_ends_with_label {
                    score += 10;
                }
            } else if line_has_otp || prev_has_otp {
                let near_kw = has_otp_keyword_near(before, after);
                if near_kw || prev_ends_with_label {
                    score = match cand.kind {
                        TokenKind::Digits => {
                            if cand.code.len() == 6 {
                                96
                            } else {
                                86
                            }
                        }
                        TokenKind::AlnumMixed => 90,
                        TokenKind::UpperLetters => {
                            if prev_ends_with_label || (line_has_strong && cand.grouped) {
                                84
                            } else if line_has_strong {
                                78
                            } else {
                                0
                            }
                        }
                        TokenKind::LowerOrMixedLetters => 0,
                    };
                }
            }

            if score >= MIN_ACCEPT_SCORE {
                if is_subject {
                    // 主题直接给出验证码时通常高度可信。
                    score += 5;
                }
                results.push(ScoredCandidate {
                    code: cand.code,
                    kind: cand.kind,
                    score,
                });
            }
        }
    }

    results
}

/// 把 URL、邮箱、十六进制颜色、日期与时间替换成等长空格，保留原字符位置索引。
fn mask_noise_spans(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut masked = bytes.to_vec();
    let len = bytes.len();

    // 1. URL: http://, https://, mailto:, www.
    let mut i = 0;
    while i < len {
        let rest = &bytes[i..];
        let lower_prefix = rest.len() >= 4
            && (starts_with_ascii_ci(rest, b"http://")
                || starts_with_ascii_ci(rest, b"https://")
                || starts_with_ascii_ci(rest, b"mailto:")
                || (starts_with_ascii_ci(rest, b"www.")
                    && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())));
        if lower_prefix {
            let start = i;
            while i < len {
                let b = bytes[i];
                if !b.is_ascii()
                    || b.is_ascii_whitespace()
                    || matches!(b, b'<' | b'>' | b'"' | b'\'' | b')' | b']')
                {
                    break;
                }
                i += 1;
            }
            blank_ascii_range(&mut masked, start, i);
            continue;
        }
        i += 1;
    }

    // 2. 邮箱地址: local@domain.tld
    let mut i = 0;
    while i < len {
        if masked[i] == b'@' {
            let mut start = i;
            while start > 0 && is_email_byte(masked[start - 1]) {
                start -= 1;
            }
            let mut end = i + 1;
            while end < len && is_email_byte(masked[end]) {
                end += 1;
            }
            if start < i && end > i + 2 && masked[i + 1..end].contains(&b'.') {
                blank_ascii_range(&mut masked, start, end);
                i = end;
                continue;
            }
        }
        i += 1;
    }

    // 3. 十六进制颜色或 #编号（如 #ffffff、#1200、#041305）
    let mut i = 0;
    while i < len {
        if masked[i] == b'#' && (i == 0 || !masked[i - 1].is_ascii_alphanumeric()) {
            let start = i;
            let mut end = i + 1;
            while end < len && masked[end].is_ascii_alphanumeric() {
                end += 1;
            }
            if end > start + 1 {
                blank_ascii_range(&mut masked, start, end);
                i = end;
                continue;
            }
        }
        i += 1;
    }

    // 4. 日期（2026-12-14 / 2026/12/14 / 12/14/2026 / 14.12.2026）
    let mut i = 0;
    while i < len {
        if masked[i].is_ascii_digit()
            && (i == 0 || !masked[i - 1].is_ascii_alphanumeric())
            && let Some(end) = match_date_at(&masked, i)
        {
            blank_ascii_range(&mut masked, i, end);
            i = end;
            continue;
        }
        i += 1;
    }

    // 5. 时间（18:40 / 10:24:00）
    let mut i = 0;
    while i < len {
        if masked[i].is_ascii_digit()
            && (i == 0 || !masked[i - 1].is_ascii_alphanumeric())
            && let Some(end) = match_time_at(&masked, i)
        {
            blank_ascii_range(&mut masked, i, end);
            i = end;
            continue;
        }
        i += 1;
    }

    // 仅替换了纯 ASCII 字节，UTF-8 合法性始终保持不变。
    String::from_utf8(masked).unwrap_or_else(|_| line.to_owned())
}

fn starts_with_ascii_ci(haystack: &[u8], prefix: &[u8]) -> bool {
    haystack
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn blank_ascii_range(buf: &mut [u8], start: usize, end: usize) {
    for b in &mut buf[start..end] {
        if b.is_ascii() {
            *b = b' ';
        }
    }
}

fn is_email_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+')
}

fn match_date_at(bytes: &[u8], start: usize) -> Option<usize> {
    let mut p = start;
    let d1_start = p;
    while p < bytes.len() && bytes[p].is_ascii_digit() {
        p += 1;
    }
    let d1 = p - d1_start;
    if !(d1 == 4 || (1..=2).contains(&d1)) || p >= bytes.len() {
        return None;
    }
    let sep = bytes[p];
    if !matches!(sep, b'-' | b'/' | b'.') {
        return None;
    }
    p += 1;
    let d2_start = p;
    while p < bytes.len() && bytes[p].is_ascii_digit() {
        p += 1;
    }
    let d2 = p - d2_start;
    if !(1..=2).contains(&d2) || p >= bytes.len() || bytes[p] != sep {
        return None;
    }
    p += 1;
    let d3_start = p;
    while p < bytes.len() && bytes[p].is_ascii_digit() {
        p += 1;
    }
    let d3 = p - d3_start;
    let valid =
        (d1 == 4 && (1..=2).contains(&d3)) || ((1..=2).contains(&d1) && (d3 == 4 || d3 == 2));
    if !valid {
        return None;
    }
    if p < bytes.len() && bytes[p].is_ascii_alphanumeric() {
        return None;
    }
    Some(p)
}

fn match_time_at(bytes: &[u8], start: usize) -> Option<usize> {
    let mut p = start;
    let h_start = p;
    while p < bytes.len() && bytes[p].is_ascii_digit() {
        p += 1;
    }
    let h_len = p - h_start;
    if !(1..=2).contains(&h_len) || p >= bytes.len() || bytes[p] != b':' {
        return None;
    }
    p += 1;
    let m_start = p;
    while p < bytes.len() && bytes[p].is_ascii_digit() {
        p += 1;
    }
    if p - m_start != 2 {
        return None;
    }
    if p < bytes.len() && bytes[p] == b':' {
        let s_start = p + 1;
        let mut s_end = s_start;
        while s_end < bytes.len() && bytes[s_end].is_ascii_digit() {
            s_end += 1;
        }
        if s_end - s_start == 2 {
            p = s_end;
        }
    }
    if p < bytes.len() && bytes[p].is_ascii_alphanumeric() {
        return None;
    }
    Some(p)
}

/// 从单行（已做噪声掩码）中抽取所有合法的验证码候选片段。
fn extract_line_candidates(line: &str, sender_tokens: &HashSet<String>) -> Vec<Candidate> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut tokens: Vec<(usize, usize)> = Vec::new();

    // 先切出所有连续 ASCII 字母数字（含连字符）词元。
    let mut i = 0;
    while i < len {
        if bytes[i].is_ascii_alphanumeric() {
            let start = i;
            i += 1;
            while i < len
                && (bytes[i].is_ascii_alphanumeric()
                    || (bytes[i] == b'-' && i + 1 < len && bytes[i + 1].is_ascii_alphanumeric()))
            {
                i += 1;
            }
            // 不能紧邻下划线或小数点版本号（如 `v1.2.3`、`foo_123456`）。
            let left_glued = start > 0 && matches!(bytes[start - 1], b'_' | b'.');
            let right_glued = i < len && matches!(bytes[i], b'_' | b'.');
            if !left_glued && !right_glued {
                tokens.push((start, i));
            }
        } else {
            i += 1;
        }
    }

    let mut out = Vec::new();
    let mut covered_until = 0usize;

    // 1. 先尝试空格分组的多段验证码：
    //    - `041 305` (3+3) / `1234 5678` (4+4) / `12 34 56` (2+2+2) / `1 2 3 4 5 6` (1x4..8)
    //    - `A3F 9K2` (3+3 大写混合) / `A 3 F 9 K 2` (1x4..8 大写字母或混合)
    let mut t = 0;
    while t < tokens.len() {
        if tokens[t].0 < covered_until {
            t += 1;
            continue;
        }
        if let Some((cand, consumed)) = try_match_spaced_group(line, &tokens[t..], sender_tokens) {
            covered_until = cand.end;
            out.push(cand);
            t += consumed;
            continue;
        }
        t += 1;
    }

    // 2. 再处理单个词元（含带连字符形式，如 `041305`、`041-305`、`G-583920`、`A7K9M2`、`X7K9-P2M4`、`KMPQRT`、`WDJB-MJHT`）。
    let groups = out.len();
    let mut group = 0usize;
    for (start, end) in tokens {
        // 如果已经被某个空格分组候选覆盖，避免把半截（例如 `041` 与 `305`）重复当成独立候选。
        // 词元与分组都从左到右排好且互不重叠，只需看第一个结束位置不早于本词元的分组。
        while group < groups && out[group].end < end {
            group += 1;
        }
        if group < groups && out[group].start <= start {
            continue;
        }
        let raw = &line[start..end];
        if let Some(cand) = classify_single_token(start, end, raw, sender_tokens) {
            out.push(cand);
        }
    }

    out
}

fn try_match_spaced_group(
    line: &str,
    tokens: &[(usize, usize)],
    sender_tokens: &HashSet<String>,
) -> Option<(Candidate, usize)> {
    if tokens.len() < 2 {
        return None;
    }
    let first = &line[tokens[0].0..tokens[0].1];
    if first.contains('-') {
        return None;
    }

    // 情况 A：单字符空格分隔（`1 2 3 4 5 6` 或 `A 3 F 9 K 2` 或 `K M P Q R T`），4~8 个。
    if first.len() == 1 {
        let mut count = 1;
        while count < tokens.len() && count < 8 {
            let prev = tokens[count - 1];
            let curr = tokens[count];
            let gap = &line[prev.1..curr.0];
            let seg = &line[curr.0..curr.1];
            if seg.len() == 1 && !seg.contains('-') && is_single_space_sep(gap) {
                count += 1;
            } else {
                break;
            }
        }
        if (4..=8).contains(&count) {
            let joined: String = tokens[..count].iter().map(|&(s, e)| &line[s..e]).collect();
            let all_digits = joined.bytes().all(|b| b.is_ascii_digit());
            let all_upper_alnum = joined
                .bytes()
                .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase());
            if all_digits {
                return Some((
                    Candidate {
                        start: tokens[0].0,
                        end: tokens[count - 1].1,
                        code: joined,
                        kind: TokenKind::Digits,
                        grouped: true,
                    },
                    count,
                ));
            }
            if all_upper_alnum {
                let has_digit = joined.bytes().any(|b| b.is_ascii_digit());
                let has_alpha = joined.bytes().any(|b| b.is_ascii_uppercase());
                if has_digit && has_alpha && !is_tech_non_otp(&joined) {
                    return Some((
                        Candidate {
                            start: tokens[0].0,
                            end: tokens[count - 1].1,
                            code: joined,
                            kind: TokenKind::AlnumMixed,
                            grouped: true,
                        },
                        count,
                    ));
                }
                if has_alpha && !has_digit && !is_rejected_letter_word(&joined, sender_tokens) {
                    return Some((
                        Candidate {
                            start: tokens[0].0,
                            end: tokens[count - 1].1,
                            code: joined,
                            kind: TokenKind::UpperLetters,
                            grouped: true,
                        },
                        count,
                    ));
                }
            }
        }
    }

    // 情况 B：等长 2~3 组空格分隔：
    // - 3+3 数字 (`041 305`)、4+4 数字 (`1234 5678`)、2+2+2 数字 (`12 34 56`)
    // - 3+3 或 4+4 大写字母数字混合 (`A3F 9K2`、`AB12 CD34`)
    let seg_len = first.len();
    if matches!(seg_len, 2..=4) {
        let max_groups = if seg_len == 2 { 4 } else { 2 };
        let mut count = 1;
        while count < tokens.len() && count < max_groups {
            let prev = tokens[count - 1];
            let curr = tokens[count];
            let gap = &line[prev.1..curr.0];
            let seg = &line[curr.0..curr.1];
            if seg.len() == seg_len && !seg.contains('-') && is_single_space_sep(gap) {
                count += 1;
            } else {
                break;
            }
        }
        // 对于 2 字符段，至少需要 3 组（6 字符）避免把普通两位数误拼；3/4 字符段需要 2 组。
        let min_groups = if seg_len == 2 { 3 } else { 2 };
        if count >= min_groups {
            let joined: String = tokens[..count].iter().map(|&(s, e)| &line[s..e]).collect();
            let all_digits = joined.bytes().all(|b| b.is_ascii_digit());
            if all_digits && (4..=8).contains(&joined.len()) {
                return Some((
                    Candidate {
                        start: tokens[0].0,
                        end: tokens[count - 1].1,
                        code: joined,
                        kind: TokenKind::Digits,
                        grouped: true,
                    },
                    count,
                ));
            }
            let all_upper_alnum = joined
                .bytes()
                .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase());
            let has_digit = joined.bytes().any(|b| b.is_ascii_digit());
            let has_alpha = joined.bytes().any(|b| b.is_ascii_uppercase());
            if all_upper_alnum
                && has_digit
                && has_alpha
                && (6..=8).contains(&joined.len())
                && !is_tech_non_otp(&joined)
            {
                return Some((
                    Candidate {
                        start: tokens[0].0,
                        end: tokens[count - 1].1,
                        code: joined,
                        kind: TokenKind::AlnumMixed,
                        grouped: true,
                    },
                    count,
                ));
            }
        }
    }

    // 情况 C：两段纯数字以单个空格分隔且总长恰好 6 位（如 `04 1305`、`041 305`、`0413 05`，常见于 HTML span 混排 `&nbsp;`）。
    if tokens.len() >= 2 && !first.contains('-') && first.bytes().all(|b| b.is_ascii_digit()) {
        let second = &line[tokens[1].0..tokens[1].1];
        let gap = &line[tokens[0].1..tokens[1].0];
        if !second.contains('-')
            && second.bytes().all(|b| b.is_ascii_digit())
            && is_single_space_sep(gap)
            && first.len() + second.len() == 6
            && !(first.len() == 4 && is_plausible_year(first))
            && !(second.len() == 4 && is_plausible_year(second))
        {
            let joined = format!("{first}{second}");
            return Some((
                Candidate {
                    start: tokens[0].0,
                    end: tokens[1].1,
                    code: joined,
                    kind: TokenKind::Digits,
                    grouped: true,
                },
                2,
            ));
        }
    }

    None
}

fn is_single_space_sep(gap: &str) -> bool {
    !gap.is_empty() && gap.len() <= 2 && gap.bytes().all(|b| b == b' ')
}

fn classify_single_token(
    start: usize,
    end: usize,
    raw: &str,
    sender_tokens: &HashSet<String>,
) -> Option<Candidate> {
    if raw.contains('-') {
        let parts: Vec<&str> = raw.split('-').collect();
        if parts.iter().any(|p| p.is_empty()) {
            return None;
        }
        // Google 风格：`G-583920`（单字母前缀 + 4~8 位数字）→ 规整为 `583920`。
        if parts.len() == 2
            && parts[0].len() == 1
            && parts[0].bytes().all(|b| b.is_ascii_uppercase())
            && (4..=8).contains(&parts[1].len())
            && parts[1].bytes().all(|b| b.is_ascii_digit())
        {
            return Some(Candidate {
                start,
                end,
                code: parts[1].to_owned(),
                kind: TokenKind::Digits,
                grouped: true,
            });
        }
        // 纯数字连字符分组：`041-305` (3-3)、`1234-5678` (4-4)、`12-34-56` (2-2-2) → 去掉连字符。
        if parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_digit())) {
            let same_len = parts.iter().all(|p| p.len() == parts[0].len());
            let total: usize = parts.iter().map(|p| p.len()).sum();
            if same_len && (2..=4).contains(&parts[0].len()) && (4..=8).contains(&total) {
                return Some(Candidate {
                    start,
                    end,
                    code: parts.concat(),
                    kind: TokenKind::Digits,
                    grouped: true,
                });
            }
            return None;
        }
        // 英文/字母数字连字符分组：`X7K9-P2M4`、`AB12-CD34`、`WDJB-MJHT`（保留连字符）。
        if (2..=3).contains(&parts.len()) {
            let same_len = parts.iter().all(|p| p.len() == parts[0].len());
            let seg_len = parts[0].len();
            let total: usize = parts.iter().map(|p| p.len()).sum();
            let all_upper_alnum = parts.iter().all(|p| {
                p.bytes()
                    .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
            });
            if same_len
                && (3..=4).contains(&seg_len)
                && (6..=12).contains(&total)
                && all_upper_alnum
            {
                let has_digit = raw.bytes().any(|b| b.is_ascii_digit());
                let has_alpha = raw.bytes().any(|b| b.is_ascii_uppercase());
                if has_digit && has_alpha {
                    return Some(Candidate {
                        start,
                        end,
                        code: raw.to_owned(),
                        kind: TokenKind::AlnumMixed,
                        grouped: true,
                    });
                }
                if has_alpha
                    && !has_digit
                    && parts
                        .iter()
                        .all(|p| !is_rejected_letter_word(p, sender_tokens))
                {
                    return Some(Candidate {
                        start,
                        end,
                        code: raw.to_owned(),
                        kind: TokenKind::UpperLetters,
                        grouped: true,
                    });
                }
            }
        }
        return None;
    }

    let len = raw.len();
    let all_digits = raw.bytes().all(|b| b.is_ascii_digit());
    if all_digits {
        if (4..=8).contains(&len) {
            return Some(Candidate {
                start,
                end,
                code: raw.to_owned(),
                kind: TokenKind::Digits,
                grouped: false,
            });
        }
        return None;
    }

    let has_digit = raw.bytes().any(|b| b.is_ascii_digit());
    let has_alpha = raw.bytes().any(|b| b.is_ascii_alphabetic());

    if has_digit && has_alpha {
        if (4..=10).contains(&len) && !is_tech_non_otp(raw) && !is_version_like(raw) {
            return Some(Candidate {
                start,
                end,
                code: raw.to_owned(),
                kind: TokenKind::AlnumMixed,
                grouped: false,
            });
        }
        return None;
    }

    if has_alpha && !has_digit && (4..=8).contains(&len) {
        if is_rejected_letter_word(raw, sender_tokens) {
            return None;
        }
        if raw.bytes().all(|b| b.is_ascii_uppercase()) {
            return Some(Candidate {
                start,
                end,
                code: raw.to_owned(),
                kind: TokenKind::UpperLetters,
                grouped: false,
            });
        }
        return Some(Candidate {
            start,
            end,
            code: raw.to_owned(),
            kind: TokenKind::LowerOrMixedLetters,
            grouped: false,
        });
    }

    None
}

fn is_version_like(token: &str) -> bool {
    let bytes = token.as_bytes();
    matches!(bytes.first(), Some(b'v' | b'V'))
        && bytes.len() >= 2
        && bytes[1..].iter().all(|b| b.is_ascii_digit())
}

fn is_plausible_year(digits: &str) -> bool {
    digits
        .parse::<u32>()
        .is_ok_and(|y| (1990..=2099).contains(&y))
}

/// 一行（已做噪声掩码）里所有候选共用的上下文。
///
/// 一行能塞下几万个候选，每个候选都对它前面的全文转小写、查词就是平方级；这里整行只算一次，候选只比较位置。
struct LineContext<'a> {
    line: &'a str,
    lower: String,
    /// 候选起点不超过它，说明前面只有包裹标点与空白。
    wrap_head: usize,
    /// 候选终点不小于它，说明后面只有包裹标点与空白。
    wrap_tail: usize,
    /// 负面词最早在哪里结束（没有则为 `usize::MAX`）：不短于它的前缀就含有负面词。用到才算。
    negative_end: OnceCell<usize>,
    /// 同上，[`CODE_ACTION_WORDS`]。
    action_end: OnceCell<usize>,
}

impl<'a> LineContext<'a> {
    fn new(line: &'a str) -> Self {
        let head = line.trim_start().trim_start_matches(is_wrap_punct);
        let tail = line.trim_end().trim_end_matches(is_wrap_punct);
        LineContext {
            line,
            lower: line.to_ascii_lowercase(),
            wrap_head: line.len() - head.trim_start().len(),
            wrap_tail: tail.trim_end().len(),
            negative_end: OnceCell::new(),
            action_end: OnceCell::new(),
        }
    }

    /// 这一行除了候选只有包裹标点（如 `[041305]`）。
    fn is_standalone(&self, start: usize, end: usize) -> bool {
        start <= self.wrap_head && end >= self.wrap_tail
    }

    /// 行首起 `len` 字节里有没有负面词，等价于对这段前缀调用 [`has_negative_code_context`]。
    fn prefix_has_negative(&self, len: usize) -> bool {
        *self.negative_end.get_or_init(|| {
            first_match_end(self.line, CN_NEGATIVE_CODE_WORDS)
                .min(first_match_end(&self.lower, EN_NEGATIVE_CODE_WORDS))
        }) <= len
    }

    fn prefix_has_action(&self, len: usize) -> bool {
        *self
            .action_end
            .get_or_init(|| first_match_end(&self.lower, CODE_ACTION_WORDS))
            <= len
    }

    /// 候选前是否紧跟验证码标签与分隔符（例如 `verification code: `、`code is `、`验证码：`、`验证码为 `）。
    fn is_direct_label_before(&self, start: usize) -> bool {
        let before = &self.line[..start];
        let trimmed = before.trim_end_matches(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    ':' | '：' | '-' | '—' | '–' | '[' | '【' | '(' | '（' | '"' | '\'' | '`' | '*'
                )
        });
        if trimmed.is_empty() {
            return false;
        }
        // 转小写只动 ASCII，不改变长度，前缀可以直接按位置从整行的小写里取。
        let lower = &self.lower[..trimmed.len()];
        // 去掉紧贴在后面的系动词（`is` / `为` / `是` / `:`），再查标签尾部。
        let stripped = strip_trailing_copula(lower, trimmed);
        let stripped_lower = &self.lower[..stripped.len()];
        let separator = &before[trimmed.len()..];
        let has_separator = !separator.is_empty()
            || lower.ends_with(" is")
            || trimmed.ends_with('为')
            || trimmed.ends_with('是')
            || trimmed.ends_with("如下");
        if !has_separator {
            return false;
        }

        if CN_DIRECT_SUFFIXES.iter().any(|s| stripped.ends_with(s)) {
            return true;
        }
        if EN_DIRECT_SUFFIXES
            .iter()
            .any(|s| ends_with_ascii_phrase(stripped_lower, s))
        {
            return !self.prefix_has_negative(stripped.len());
        }
        // 例如 `Use code 041305` / `Enter code 041305` / `Your code: 041305`
        if ends_with_ascii_phrase(stripped_lower, "code")
            || ends_with_ascii_phrase(stripped_lower, "pin")
        {
            return !self.prefix_has_negative(stripped.len())
                && (separator.contains([':', '：']) || self.prefix_has_action(stripped.len()));
        }
        false
    }
}

/// `words` 里任一词在 `text` 中最早的结束位置；都没有时为 `usize::MAX`。
fn first_match_end(text: &str, words: &[&str]) -> usize {
    words
        .iter()
        .filter_map(|w| text.find(w).map(|at| at + w.len()))
        .min()
        .unwrap_or(usize::MAX)
}

fn is_wrap_punct(c: char) -> bool {
    matches!(
        c,
        '[' | ']'
            | '【'
            | '】'
            | '('
            | ')'
            | '（'
            | '）'
            | '"'
            | '\''
            | '`'
            | '*'
            | '—'
            | '-'
            | '·'
    )
}

fn strip_trailing_copula<'a>(lower: &str, orig: &'a str) -> &'a str {
    for suffix in [" is", " be"] {
        if lower.ends_with(suffix) {
            return orig[..orig.len() - suffix.len()].trim_end();
        }
    }
    for suffix in ["如下", "为", "是", "為"] {
        if let Some(rest) = orig.strip_suffix(suffix) {
            return rest.trim_end();
        }
    }
    orig
}

/// 候选后是否紧跟前置验证码句式（例如 `041305 is your verification code`、`839201 是您的验证码`）。
fn is_direct_label_after(after: &str) -> bool {
    let trimmed = after.trim_start_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ']' | '】' | ')' | '）' | '"' | '\'' | '`' | '*' | ',' | '，' | '-' | '—'
            )
    });
    if trimmed.is_empty() {
        return false;
    }
    let window: String = trimmed.chars().take(64).collect();
    let lower = window.to_ascii_lowercase();
    if has_negative_code_context(&lower, &window) {
        return false;
    }
    let en_lead = lower.starts_with("is your ")
        || lower.starts_with("is the ")
        || lower.starts_with("to verify ")
        || lower.starts_with("to confirm ")
        || lower.starts_with("to sign in")
        || lower.starts_with("to log in");
    if en_lead
        && (contains_strong_otp_keyword(&lower, &window) || contains_generic_code_word(&lower))
    {
        return true;
    }
    let cn_lead = window.starts_with("是您的")
        || window.starts_with("为您的")
        || window.starts_with("是你")
        || window.starts_with("为你")
        || window.starts_with("為您的")
        || window.starts_with("是您")
        || window.starts_with("为您");
    if cn_lead && contains_strong_otp_keyword(&lower, &window) {
        return true;
    }
    false
}

fn line_ends_with_otp_prompt(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if has_negative_code_context(&lower, trimmed) {
        return false;
    }
    if contains_strong_otp_keyword(&lower, trimmed) {
        return true;
    }
    [
        "code below",
        "following code",
        "this code will expire",
        "code will expire",
        "code expires",
        "never share this code",
        "enter this code",
        "enter the code",
        "your code:",
        "your code is",
    ]
    .iter()
    .any(|p| lower.contains(p))
}

fn has_otp_context(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if has_negative_code_context(&lower, text) && !contains_strong_otp_keyword(&lower, text) {
        return false;
    }
    if contains_strong_otp_keyword(&lower, text) {
        return true;
    }
    [
        "your code",
        "this code will expire",
        "code will expire",
        "code expires",
        "never share this code",
        "enter this code",
        "enter the code",
        "enter the following code",
        "following code",
        "code below",
        "code is",
        "code:",
        "use code",
        "enter code",
    ]
    .iter()
    .any(|p| lower.contains(p))
}

fn has_otp_keyword_near(before: &str, after: &str) -> bool {
    let b_tail: String = before
        .chars()
        .rev()
        .take(80)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let a_head: String = after.chars().take(80).collect();
    let combined = format!("{b_tail} {a_head}");
    has_otp_context(&combined)
}

fn contains_strong_otp_keyword(lower: &str, orig: &str) -> bool {
    if CN_STRONG_KEYWORDS.iter().any(|k| orig.contains(k)) {
        return true;
    }
    EN_STRONG_KEYWORDS
        .iter()
        .any(|k| contains_ascii_phrase(lower, k))
}

fn contains_header_otp_hint(lower: &str, orig: &str) -> bool {
    if ["验证", "校验", "安全确认", "登录确认", "驗證", "校驗"]
        .iter()
        .any(|k| orig.contains(k))
    {
        return true;
    }
    [
        "verify your email",
        "verify your account",
        "verify your identity",
        "confirm your email",
        "confirm your sign",
        "confirm your login",
        "sign-in attempt",
        "login attempt",
        "security verification",
        "two-factor",
        "two factor",
        "one-time",
        "one time",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

fn contains_generic_code_word(lower: &str) -> bool {
    contains_ascii_phrase(lower, "code") || contains_ascii_phrase(lower, "pin")
}

fn has_negative_code_context(lower: &str, orig: &str) -> bool {
    CN_NEGATIVE_CODE_WORDS.iter().any(|k| orig.contains(k))
        || EN_NEGATIVE_CODE_WORDS.iter().any(|k| lower.contains(k))
}

fn has_negative_prefix(before: &str) -> bool {
    let trimmed = before.trim_end();
    if trimmed.ends_with(['$', '¥', '￥', '€', '£', '#', '@', '/', '\\', '=']) {
        return true;
    }
    let tail: String = trimmed
        .chars()
        .rev()
        .take(28)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let lower = tail.to_ascii_lowercase();
    let neg_words = [
        "order",
        "invoice",
        "receipt",
        "tracking",
        "ticket",
        "issue",
        "build",
        "port",
        "zip",
        "postal",
        "tel",
        "phone",
        "fax",
        "price",
        "total",
        "amount",
        "copyright",
        "©",
        "usd",
        "cny",
        "eur",
        "rmb",
        "promo",
        "coupon",
        "discount",
        "referral",
        "voucher",
    ];
    if neg_words.iter().any(|w| ends_with_ascii_label(&lower, w)) {
        return true;
    }
    let cn_neg = [
        "订单",
        "订单号",
        "运单",
        "运单号",
        "单号",
        "发票",
        "构建",
        "报告",
        "电话",
        "手机",
        "邮编",
        "金额",
        "合计",
        "实付",
        "第",
        "优惠码",
        "折扣码",
        "邀请码",
        "兑换码",
        "错误码",
        "状态码",
    ];
    let stripped = tail.trim_end_matches([':', '：', '#', ' ', '号']);
    cn_neg.iter().any(|w| stripped.ends_with(w))
}

fn ends_with_ascii_label(lower: &str, word: &str) -> bool {
    let cleaned = lower.trim_end_matches([':', '#', '-', '.', ' ']);
    ends_with_ascii_phrase(cleaned, word)
}

fn has_negative_suffix(after: &str) -> bool {
    let trimmed = after.trim_start();
    if trimmed.starts_with([
        '%', '元', '块', '年', '月', '日', '期', '条', '封', '次', '个', '人', '位',
    ]) {
        return true;
    }
    for cn_unit in ["分钟", "小时", "秒", "天", "周", "万", "亿"] {
        if trimmed.starts_with(cn_unit) {
            return true;
        }
    }
    let head: String = trimmed.chars().take(16).collect();
    let lower = head.to_ascii_lowercase();
    [
        "min", "mins", "minute", "minutes", "sec", "secs", "second", "seconds", "hr", "hrs",
        "hour", "hours", "day", "days", "week", "weeks", "month", "months", "year", "years", "px",
        "em", "pt", "mb", "kb", "gb", "tb", "ms", "usd", "cny", "eur", "gbp", "jpy", "rmb",
    ]
    .iter()
    .any(|u| starts_with_ascii_word(&lower, u))
}

fn contains_ascii_phrase(haystack_lower: &str, needle: &str) -> bool {
    let hb = haystack_lower.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() || nb.len() > hb.len() {
        return false;
    }
    let mut start = 0;
    while let Some(pos) = haystack_lower[start..].find(needle) {
        let abs = start + pos;
        let left_ok = abs == 0 || !hb[abs - 1].is_ascii_alphanumeric();
        let right = abs + nb.len();
        let right_ok = right == hb.len() || !hb[right].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn ends_with_ascii_phrase(haystack_lower: &str, needle: &str) -> bool {
    if !haystack_lower.ends_with(needle) {
        return false;
    }
    let prefix_len = haystack_lower.len() - needle.len();
    prefix_len == 0 || !haystack_lower.as_bytes()[prefix_len - 1].is_ascii_alphanumeric()
}

fn starts_with_ascii_word(haystack_lower: &str, word: &str) -> bool {
    if !haystack_lower.starts_with(word) {
        return false;
    }
    let rest = haystack_lower.as_bytes().get(word.len());
    rest.is_none_or(|b| !b.is_ascii_alphanumeric())
}

fn is_tech_non_otp(token: &str) -> bool {
    let upper = token.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "UTF8"
            | "UTF16"
            | "SHA1"
            | "SHA256"
            | "SHA512"
            | "BASE64"
            | "OAUTH2"
            | "TLS12"
            | "TLS13"
            | "HTTP2"
            | "HTTP3"
            | "IMAP4"
            | "POP3"
            | "WIN32"
            | "WIN64"
            | "ARM64"
            | "X8664"
            | "H264"
            | "H265"
            | "IPV4"
            | "IPV6"
            | "HTML5"
            | "CSS3"
            | "EC2"
            | "S3"
            | "RFC5322"
            | "RFC2047"
            | "ISO8601"
            | "FTS5"
            | "A11Y"
            | "I18N"
            | "L10N"
            | "B2B"
            | "B2C"
    )
}

fn is_rejected_letter_word(token: &str, sender_tokens: &HashSet<String>) -> bool {
    let upper = token.to_ascii_uppercase();
    if sender_tokens.contains(&upper) {
        return true;
    }
    ENGLISH_STOPLIST.contains(&upper.as_str())
}

/// 「…码」「… code」但不是验证码的说法。
const CN_NEGATIVE_CODE_WORDS: &[&str] = &[
    "优惠码",
    "折扣码",
    "兑换码",
    "邀请码",
    "推荐码",
    "福利码",
    "邮政编码",
    "邮编",
    "错误码",
    "状态码",
    "源代码",
    "代码审查",
    "二维码",
    "条形码",
];

const EN_NEGATIVE_CODE_WORDS: &[&str] = &[
    "promo code",
    "coupon code",
    "discount code",
    "referral code",
    "invite code",
    "voucher code",
    "gift code",
    "postal code",
    "zip code",
    "area code",
    "country code",
    "error code",
    "status code",
    "exit code",
    "source code",
    "code review",
    "code of conduct",
    "qr code",
    "bar code",
    "barcode",
    "color code",
];

/// 单独一个 `code` / `pin` 前面要出现这些词之一，才算验证码标签。
const CODE_ACTION_WORDS: &[&str] = &[
    "your",
    "this",
    "the",
    "use",
    "enter",
    "following",
    "one-time",
    "one time",
    "single-use",
    "single use",
    "temporary",
    "verify",
    "verification",
    "login",
    "sign-in",
    "sign in",
    "security",
    "confirm",
    "confirmation",
    "auth",
    "launch",
    "device",
    "access",
    "activation",
];

const CN_STRONG_KEYWORDS: &[&str] = &[
    "验证码",
    "校验码",
    "动态码",
    "动态密码",
    "安全码",
    "确认码",
    "登录码",
    "注册码",
    "激活码",
    "一次性密码",
    "一次性代码",
    "验证代码",
    "身份验证",
    "安全验证",
    "邮箱验证",
    "登录验证",
    "二次验证",
    "两步验证",
    "驗證碼",
    "校驗碼",
    "動態碼",
    "動態密碼",
    "安全碼",
    "確認碼",
    "一次性密碼",
    "身份驗證",
    "安全驗證",
];

const CN_DIRECT_SUFFIXES: &[&str] = &[
    "验证码",
    "校验码",
    "动态码",
    "动态密码",
    "安全码",
    "确认码",
    "登录码",
    "注册码",
    "激活码",
    "一次性密码",
    "一次性代码",
    "验证代码",
    "授權碼",
    "授权码",
    "驗證碼",
    "校驗碼",
    "動態碼",
    "動態密碼",
    "安全碼",
    "確認碼",
];

const EN_STRONG_KEYWORDS: &[&str] = &[
    "verification code",
    "verify code",
    "confirmation code",
    "confirm code",
    "security code",
    "login code",
    "log-in code",
    "log in code",
    "sign-in code",
    "sign in code",
    "signin code",
    "authentication code",
    "auth code",
    "access code",
    "activation code",
    "validation code",
    "recovery code",
    "reset code",
    "registration code",
    "email code",
    "account code",
    "launch code",
    "device code",
    "backup code",
    "temporary code",
    "single-use code",
    "single use code",
    "one-time code",
    "one time code",
    "onetime code",
    "one-time password",
    "one time password",
    "one-time passcode",
    "one time passcode",
    "2fa code",
    "mfa code",
    "otp code",
    "pin code",
    "security pin",
    "passcode",
    "otp",
];

const EN_DIRECT_SUFFIXES: &[&str] = &[
    "verification code",
    "verify code",
    "confirmation code",
    "confirm code",
    "security code",
    "login code",
    "log-in code",
    "log in code",
    "sign-in code",
    "sign in code",
    "signin code",
    "authentication code",
    "auth code",
    "access code",
    "activation code",
    "validation code",
    "recovery code",
    "reset code",
    "registration code",
    "email code",
    "account code",
    "launch code",
    "device code",
    "backup code",
    "temporary code",
    "single-use code",
    "single use code",
    "one-time code",
    "one time code",
    "onetime code",
    "one-time password",
    "one time password",
    "one-time passcode",
    "one time passcode",
    "2fa code",
    "mfa code",
    "otp code",
    "pin code",
    "security pin",
    "passcode",
    "otp",
];

/// 常见 4~8 字母英文高频词、邮件文案词与品牌/技术缩写：防止把正常英文单词误识别为纯字母验证码。
const ENGLISH_STOPLIST: &[&str] = &[
    "ABOUT", "ABOVE", "ACCESS", "ACCOUNT", "ACTION", "ACTIVE", "ACTIVATE", "ADDRESS", "AFTER",
    "AGAIN", "ALERT", "ALLOW", "ALWAYS", "AMAZON", "AMOUNT", "ANDROID", "ANYONE", "APPLE", "APPLY",
    "ARCHIVE", "ASCII", "AUTH", "AUTHOR", "BACK", "BACKUP", "BANK", "BEEN", "BEFORE", "BEGIN",
    "BELOW", "BILL", "BODY", "BOTH", "BROWSER", "BUILD", "BUTTON", "CALL", "CANCEL", "CARD",
    "CASE", "CENTER", "CHANGE", "CHECK", "CHROME", "CLAIM", "CLAUDE", "CLICK", "CLIENT", "CLOSE",
    "CLOUD", "CODE", "COLOR", "COME", "COMPANY", "CONFIRM", "CONTACT", "CONTENT", "CONTINUE",
    "COPY", "COUPON", "CREATE", "CREDIT", "CURSOR", "CUSTOM", "DAILY", "DATA", "DATE", "DAYS",
    "DEFAULT", "DELETE", "DEMO", "DESKTOP", "DETAIL", "DEVICE", "DIRECT", "DISCORD", "DKIM",
    "DMARC", "DOCS", "DOMAIN", "DONE", "DOWN", "DOWNLOAD", "DRAFT", "DRAFTS", "DROPBOX", "EACH",
    "EDIT", "ELSE", "EMAIL", "ENABLE", "ENTER", "ERROR", "EVEN", "EVER", "EVERY", "EXAMPLE",
    "EXPIRE", "EXPIRED", "EXPIRES", "EXPORT", "FAILED", "FAILURE", "FALSE", "FAST", "FILE", "FIND",
    "FINISH", "FIRST", "FLAG", "FOLDER", "FOLLOW", "FOOTER", "FORGET", "FORGOT", "FORM", "FORMAT",
    "FORWARD", "FOUND", "FREE", "FROM", "FULL", "GEMINI", "GIFT", "GITHUB", "GIVE", "GLOBAL",
    "GMAIL", "GOOD", "GOOGLE", "GROUP", "GUIDE", "HAVE", "HEAD", "HEADER", "HELLO", "HELP", "HERE",
    "HIDE", "HIGH", "HOME", "HOST", "HOUR", "HOURS", "HTML", "HTTP", "HTTPS", "ICON", "IDEA",
    "IGNORE", "IMAGE", "IMAP", "IMPORT", "INBOX", "INFO", "INPUT", "INSIDE", "INSTALL", "INTO",
    "INVALID", "INVITE", "INVOICE", "IPHONE", "ISSUE", "ITEM", "ITEMS", "JAVA", "JOIN", "JSON",
    "JUST", "KEEP", "KEY", "KEYS", "KIND", "KNOW", "LABEL", "LAST", "LATER", "LAUNCH", "LEARN",
    "LEFT", "LESS", "LETTER", "LEVEL", "LIFE", "LIGHT", "LIKE", "LIMIT", "LINE", "LINEAR", "LINK",
    "LIST", "LIVE", "LOAD", "LOCAL", "LOCK", "LOGIN", "LOGO", "LOGOUT", "LONG", "LOOK", "LOVE",
    "MADE", "MAIL", "MAIN", "MAKE", "MANAGE", "MANY", "MARK", "MATCH", "MEMBER", "MENU", "MESSAGE",
    "METHOD", "MINUTE", "MINUTES", "MOBILE", "MODE", "MONTH", "MORE", "MOST", "MOVE", "MUCH",
    "MUST", "NAME", "NEED", "NETFLIX", "NEVER", "NEWS", "NEXT", "NICE", "NODE", "NONE", "NOTE",
    "NOTICE", "NOTION", "NULL", "NUMBER", "OAUTH", "OFFER", "OFFICE", "ONCE", "ONLINE", "ONLY",
    "OPEN", "OPENAI", "OPTION", "ORDER", "OTHER", "OUTLOOK", "OVER", "OWNER", "PAGE", "PAID",
    "PART", "PASS", "PASSCODE", "PASSWORD", "PASTE", "PATH", "PAYMENT", "PAYPAL", "PENDING",
    "PEOPLE", "PERIOD", "PERSON", "PHONE", "PHOTO", "PICK", "PLAN", "PLEASE", "POINT", "POLICY",
    "PORT", "POST", "POSTAL", "POWER", "PRESS", "PREVIEW", "PRICE", "PRINT", "PRIVACY", "PRIVATE",
    "PROCESS", "PRODUCT", "PROFILE", "PROJECT", "PROMO", "PROMPT", "PROTECT", "PROVIDE", "PUBLIC",
    "PUSH", "PYTHON", "QUERY", "QUICK", "QUIT", "RATE", "READ", "READY", "REAL", "REASON",
    "RECEIPT", "RECEIVE", "RECENT", "RECORD", "RECOVER", "REFRESH", "REGARDS", "REGION", "REJECT",
    "RELEASE", "REMAIN", "REMIND", "REMOVE", "RENAME", "REPEAT", "REPLY", "REPORT", "REQUEST",
    "REQUIRE", "RESET", "RESOLVE", "RESULT", "RESUME", "RETURN", "REVIEW", "RIGHT", "ROLE", "ROOT",
    "RULE", "RUST", "SAFE", "SAFARI", "SAFETY", "SAME", "SAMPLE", "SAVE", "SAVED", "SCAN",
    "SCHEME", "SCREEN", "SCRIPT", "SCROLL", "SEARCH", "SECOND", "SECONDS", "SECRET", "SECTION",
    "SECURE", "SECURITY", "SELECT", "SELF", "SEND", "SENDER", "SENT", "SERVER", "SERVICE",
    "SESSION", "SETTING", "SHARE", "SHARED", "SHIELD", "SHOPIFY", "SHORT", "SHOULD", "SHOW",
    "SIGN", "SIGNED", "SIGNIN", "SIGNING", "SIGNUP", "SIMPLE", "SINCE", "SINGLE", "SITE", "SIZE",
    "SKIP", "SLACK", "SMALL", "SMTP", "SOME", "SOON", "SORT", "SOURCE", "SPACE", "SPAM", "SPOTIFY",
    "START", "STATE", "STATIC", "STATUS", "STAY", "STEP", "STILL", "STOP", "STORE", "STRIPE",
    "STRONG", "STYLE", "SUBJECT", "SUBMIT", "SUCCESS", "SUCH", "SUMMARY", "SUPPORT", "SURE",
    "SWITCH", "SYNC", "SYSTEM", "TABLE", "TAKE", "TARGET", "TASK", "TEAM", "TECH", "TEMP", "TERMS",
    "TEST", "TEXT", "THAN", "THANK", "THANKS", "THAT", "THEIR", "THEM", "THEME", "THEN", "THERE",
    "THESE", "THEY", "THING", "THINK", "THIS", "THOSE", "THREAD", "THREE", "THROUGH", "TICKET",
    "TIME", "TITLE", "TODAY", "TOKEN", "TOML", "TOOL", "TOTAL", "TRACK", "TRASH", "TRAY", "TRUE",
    "TRUST", "TRUSTED", "TRYING", "TURN", "TWICE", "TWITTER", "TYPE", "UNABLE", "UNDER", "UNDO",
    "UNIT", "UNKNOWN", "UNLESS", "UNLOCK", "UNREAD", "UNTIL", "UPDATE", "UPLOAD", "UPON", "USED",
    "USER", "USERNAME", "USERS", "USING", "VALID", "VALUE", "VERCEL", "VERIFY", "VERSION", "VERY",
    "VIDEO", "VIEW", "VISIT", "VOUCHER", "WAIT", "WANT", "WARN", "WARNING", "WATCH", "WATER",
    "WEEK", "WEEKLY", "WELCOME", "WELL", "WERE", "WHAT", "WHEN", "WHERE", "WHICH", "WHILE",
    "WHITE", "WHOLE", "WHOM", "WHOSE", "WIDE", "WILL", "WINDOW", "WINDOWS", "WITH", "WITHIN",
    "WITHOUT", "WORD", "WORK", "WORLD", "WOULD", "WRITE", "WRONG", "YAHOO", "YAML", "YEAR",
    "YEARS", "YOUR", "YOURS", "ZERO", "ZONE",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_screenshot_link_verification_email() {
        let subject = "Your Link verification code: 041 305";
        let html = r#"
            <div>
                <h2>Verification code</h2>
                <p>This code will expire in 10 minutes and can only be used once. Never share this code with anyone.</p>
                <div style="font-size: 32px;">041305</div>
            </div>
        "#;
        assert_eq!(extract_from_subject(subject).unwrap().code, "041305");
        assert_eq!(
            extract_from_message_with_sender(
                subject,
                None,
                Some(html),
                Some("Link"),
                Some("notifications@link.com"),
            )
            .unwrap()
            .code,
            "041305"
        );
    }

    #[test]
    fn extracts_english_numeric_and_alphanumeric_and_letter_codes() {
        // 纯数字（仅正文，主题无码）
        assert_eq!(
            extract_from_message(
                "Verify your email address",
                Some("Hi,\n\nUse the verification code below to continue:\n\n849201\n\nThis code expires in 10 minutes."),
                None,
            )
            .unwrap()
            .code,
            "849201"
        );
        // 英文前置句式
        assert_eq!(
            extract_from_message(
                "Instagram",
                Some("482910 is your Instagram security code."),
                None
            )
            .unwrap()
            .code,
            "482910"
        );
        // Google G- 前缀
        assert_eq!(
            extract_from_message(
                "Google Verification Code",
                Some("G-583920 is your Google verification code."),
                None,
            )
            .unwrap()
            .code,
            "583920"
        );
        // 英文数字连字符分组
        assert_eq!(
            extract_from_subject("Your Stripe verification code is 123-456")
                .unwrap()
                .code,
            "123456"
        );
        // 英文数字字母混合验证码
        assert_eq!(
            extract_from_message(
                "Your verification code",
                Some("Enter this security code to sign in: A7K9M2"),
                None,
            )
            .unwrap()
            .code,
            "A7K9M2"
        );
        // 英文带连字符字母数字验证码
        assert_eq!(
            extract_from_message(
                "Device verification",
                Some(
                    "Please enter the following device code:\n\nX7K9-P2M4\n\nNever share this code."
                ),
                None,
            )
            .unwrap()
            .code,
            "X7K9-P2M4"
        );
        // 纯英文大写字母验证码（标签后与孤立行）
        assert_eq!(
            extract_from_subject("Your verification code: KMPQRT")
                .unwrap()
                .code,
            "KMPQRT"
        );
        assert_eq!(
            extract_from_message(
                "GitHub device verification",
                Some("Enter the device code below to authorize:\n\nWDJB-MJHT\n\nExpires in 15 minutes."),
                None,
            )
            .unwrap()
            .code,
            "WDJB-MJHT"
        );
        // 空格分隔单字符英文混合码
        assert_eq!(
            extract_from_message(
                "Verification code",
                Some("Your code is:\n\nA 3 F 9 K 2"),
                None,
            )
            .unwrap()
            .code,
            "A3F9K2"
        );
    }

    #[test]
    fn extracts_chinese_verification_codes() {
        assert_eq!(
            extract_from_message(
                "登录验证码",
                Some("【阿里云】您的登录验证码为 628491，5分钟内有效，请勿泄露给他人。"),
                None,
            )
            .unwrap()
            .code,
            "628491"
        );
        assert_eq!(
            extract_from_message(
                "安全验证提醒",
                Some("592014 是您的邮箱验证码，10 分钟内有效。"),
                None,
            )
            .unwrap()
            .code,
            "592014"
        );
        assert_eq!(
            extract_from_message(
                "【某平台】安全验证",
                Some("本次动态码：K8M2P5，请在页面中输入完成验证。"),
                None,
            )
            .unwrap()
            .code,
            "K8M2P5"
        );
        assert_eq!(
            extract_from_message("身份驗證碼", Some("您的驗證碼為：739204"), None,)
                .unwrap()
                .code,
            "739204"
        );
        // 中文内嵌链接 + 验证码（确保非 ASCII 字符与 URL 混排无 UTF-8 边界问题）
        assert_eq!(
            extract_from_message(
                "邮箱安全验证",
                Some(
                    "请访问 https://example.com/auth?id=999888 或直接输入验证码：314159，勿泄露。"
                ),
                None,
            )
            .unwrap()
            .code,
            "314159"
        );
    }

    #[test]
    fn handles_obfuscated_html_spans_and_nbsp_and_lowercase_explicit_codes() {
        let html = "<p>Your verification code:</p><p><span>0</span>&#8203;<span>4</span>&nbsp;<span>1</span><span>3</span><span>0</span><span>5</span></p>";
        assert_eq!(
            extract_from_message("Verification", None, Some(html))
                .unwrap()
                .code,
            "041305"
        );
        // 显式标签后的小写英文验证码
        assert_eq!(
            extract_from_subject("Your verification code: kmpqrt")
                .unwrap()
                .code,
            "kmpqrt"
        );
        // 4 位数字紧跟显式标签即使落在年份区间也应识别
        assert_eq!(
            extract_from_subject("Verification code: 2026")
                .unwrap()
                .code,
            "2026"
        );
    }

    #[test]
    fn rejects_false_positives_in_regular_emails() {
        // 订单、发票、日期、时间、构建号、优惠码、安全提醒（无验证码）、URL 参数、色值
        let cases = [
            (
                "您的订单 202612120042 已付款成功",
                "尊敬的张三，您的订单已于 2026-12-12 10:24 付款成功，实付 627.80 元。",
            ),
            (
                "每日构建报告 #1200：全部通过",
                "构建耗时 4 分 12 秒，测试 312 个全部通过，产物大小 15.4 MB。",
            ),
            (
                "Security alert: new sign-in on Windows",
                "Your Google Account was just signed in to from Windows at 18:40 on 2026-12-14. Review at https://myaccount.google.com/notifications?token=839201",
            ),
            (
                "Your 20% discount promo code inside",
                "Use promo code SAVE2026 at checkout! Valid until 2026-12-31.",
            ),
            (
                "This Week in Rust 640",
                "Copyright 2026 Rust Foundation. Primary color #041305. Release v1.98.1.",
            ),
            (
                "购票成功通知",
                "您已成功购买 12 月 20 日 G1 次列车车票，请按时乘车。",
            ),
            (
                "Your verification completed",
                "Thank you for verifying your account with LINK. Contact support@link.com if you have questions.",
            ),
        ];
        for (subject, body) in cases {
            assert_eq!(
                extract_from_message_with_sender(
                    subject,
                    Some(body),
                    None,
                    Some("Link"),
                    Some("support@link.com"),
                ),
                None,
                "不应误识别为验证码：subject={subject:?}"
            );
        }
    }

    /// 整行只算一次的上下文，必须和「每个候选只看自己前后那段」的结果一致。
    #[test]
    fn line_context_matches_per_candidate_checks() {
        let parts = [
            "your code",
            "security code",
            "Verification Code",
            "验证码",
            "pin",
            "promo code",
            "BARCODE",
            "优惠码",
            "use",
            " is",
            "为",
            "如下",
            ":",
            "：",
            "[",
            "】",
            "-",
            "·",
            " ",
            " ",
            "\u{3000}",
            "x",
            "123456",
        ];
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        for case in 0..4000 {
            let mut line = String::new();
            let mut cuts = vec![0];
            for _ in 0..case % 12 + 1 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                line.push_str(parts[(seed >> 11) as usize % parts.len()]);
                cuts.push(line.len());
            }
            let context = LineContext::new(&line);
            for &cut in &cuts {
                let before = &line[..cut];
                assert_eq!(
                    context.is_direct_label_before(cut),
                    LineContext::new(before).is_direct_label_before(cut),
                    "{line:?} 前 {cut} 字节"
                );
                assert_eq!(
                    context.prefix_has_negative(cut),
                    has_negative_code_context(&before.to_ascii_lowercase(), before),
                    "{line:?} 前 {cut} 字节"
                );
                for &end in cuts.iter().filter(|&&end| end >= cut) {
                    let only_wrap = |s: &str| s.trim().chars().all(is_wrap_punct);
                    assert_eq!(
                        context.is_standalone(cut, end),
                        only_wrap(before) && only_wrap(&line[end..]),
                        "{line:?} {cut}..{end}"
                    );
                }
            }
        }
    }

    #[test]
    fn spaced_groups_hide_their_own_segments_only() {
        let codes: Vec<String> =
            extract_line_candidates("987654 041 305, 1 2 3 4 A7K9M2 041", &HashSet::new())
                .into_iter()
                .map(|c| c.code)
                .collect();
        assert_eq!(codes, ["041305", "1234", "987654", "A7K9M2"]);
    }

    /// 单行或多行塞满候选的邮件会被自动预取并识别，耗时必须随长度线性增长。
    ///
    /// 上限按调试编译给足余量；平方级的旧实现在同样的输入上每一例都要几十秒以上。
    #[test]
    fn hostile_bodies_stay_linear() {
        const LEN: usize = 256 * 1024;
        let numbered = |f: &dyn Fn(usize) -> String| {
            let mut out = String::from("otp\n");
            for i in 0.. {
                if out.len() >= LEN {
                    return out;
                }
                out.push_str(&f(i));
            }
            unreachable!()
        };
        let cases = [
            (
                "一行全是带标签的候选",
                numbered(&|i| format!("your code {i:06} ")),
            ),
            (
                "每行一个候选",
                numbered(&|i| format!("{}{i:06}\n", if i % 8 == 0 { "otp\n" } else { "" })),
            ),
            (
                "长串包裹标点后全是候选",
                format!("otp\n{}{}", "[".repeat(LEN / 2), "123456]".repeat(LEN / 14)),
            ),
        ];
        for (name, body) in &cases {
            let start = std::time::Instant::now();
            let _ = extract_from_message("Your verification code", Some(body), None);
            let elapsed = start.elapsed();
            assert!(elapsed.as_secs() < 20, "{name}：耗时 {elapsed:?}");
        }
    }

    #[test]
    fn header_heuristic_identifies_otp_emails_without_body() {
        assert!(looks_like_otp_header(
            "Your Link verification code: 041 305",
            Some("notifications@link.com"),
            Some("Link")
        ));
        assert!(looks_like_otp_header(
            "登录验证码",
            Some("noreply@example.com"),
            None
        ));
        assert!(looks_like_otp_header(
            "Verify your email address",
            Some("no-reply@github.com"),
            Some("GitHub")
        ));
        assert!(!looks_like_otp_header(
            "Your promo code for 20% off",
            Some("marketing@shop.example"),
            Some("Shop")
        ));
        assert!(!looks_like_otp_header(
            "您的订单 202612120042 已付款成功",
            Some("service@example.com"),
            Some("云购商城")
        ));
    }
}
