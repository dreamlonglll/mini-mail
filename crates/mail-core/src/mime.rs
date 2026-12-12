//! RFC 5322 信头与 MIME 正文解析（支持 RFC 2047 编码词、GBK/GB18030/UTF-8 等字符集、Base64 与 Quoted-Printable）。

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use encoding_rs::Encoding;

use crate::model::{Address, Attachment, AttachmentData, MessageBody};

/// 解析后的常见邮件信头。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedHeaders {
    pub message_id: Option<String>,
    pub subject: String,
    pub from: Option<Address>,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    /// Unix 秒（UTC），无法解析时为 0。
    pub date: i64,
    pub content_type: ContentType,
    pub transfer_encoding: String,
    pub disposition: Option<String>,
    pub filename: Option<String>,
    pub content_id: Option<String>,
}

/// 解析后的 Content-Type。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentType {
    pub mime_type: String,
    pub charset: Option<String>,
    pub boundary: Option<String>,
    pub name: Option<String>,
}

impl Default for ContentType {
    fn default() -> Self {
        ContentType {
            mime_type: "text/plain".into(),
            charset: None,
            boundary: None,
            name: None,
        }
    }
}

/// 仅解析信头块（供 IMAP `BODY.PEEK[HEADER.FIELDS (...)]` 使用）。
pub fn parse_headers(raw: &[u8]) -> ParsedHeaders {
    let mut out = ParsedHeaders::default();
    for (name, raw_val) in split_header_fields(raw) {
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "message-id" => {
                let s = decode_bytes_utf8_fallback(&raw_val);
                let trimmed = s
                    .trim()
                    .trim_start_matches('<')
                    .trim_end_matches('>')
                    .trim();
                if !trimmed.is_empty() {
                    out.message_id = Some(trimmed.to_owned());
                }
            }
            "subject" => {
                out.subject = decode_header_text(&raw_val);
            }
            "from" => {
                let list = parse_address_list(&raw_val);
                if let Some(first) = list.into_iter().next() {
                    out.from = Some(first);
                }
            }
            "to" => {
                out.to.extend(parse_address_list(&raw_val));
            }
            "cc" => {
                out.cc.extend(parse_address_list(&raw_val));
            }
            "date" => {
                let s = decode_bytes_utf8_fallback(&raw_val);
                out.date = parse_email_date(s.trim()).unwrap_or(0);
            }
            "content-type" => {
                let s = decode_bytes_utf8_fallback(&raw_val);
                out.content_type = parse_content_type(&s);
            }
            "content-transfer-encoding" => {
                let s = decode_bytes_utf8_fallback(&raw_val);
                out.transfer_encoding = s.trim().to_ascii_lowercase();
            }
            "content-disposition" => {
                let s = decode_bytes_utf8_fallback(&raw_val);
                let (disp, fname) = parse_content_disposition(&s);
                out.disposition = Some(disp);
                if fname.is_some() {
                    out.filename = fname;
                }
            }
            "content-id" => {
                let s = decode_bytes_utf8_fallback(&raw_val);
                let cid = s
                    .trim()
                    .trim_start_matches('<')
                    .trim_end_matches('>')
                    .trim();
                if !cid.is_empty() {
                    out.content_id = Some(cid.to_owned());
                }
            }
            _ => {}
        }
    }
    if out.filename.is_none() {
        out.filename = out.content_type.name.clone();
    }
    out
}

/// 解析完整的 RFC 5322 / MIME 邮件，返回 `(信头, 正文与附件清单, 列表纯文本预览)`。
pub fn parse_message(raw: &[u8]) -> (ParsedHeaders, MessageBody, String) {
    let (headers, body, _attachments, preview) = parse_message_full(raw);
    (headers, body, preview)
}

/// 解析完整的 RFC 5322 / MIME 邮件，同时保留所有附件与 `cid:` 内嵌资源的原始字节。
pub fn parse_message_full(raw: &[u8]) -> (ParsedHeaders, MessageBody, Vec<AttachmentData>, String) {
    let (header_bytes, body_bytes) = split_header_and_body(raw);
    let headers = parse_headers(header_bytes);
    let mut body = MessageBody::default();
    let mut attachments = Vec::new();
    collect_part(&headers, body_bytes, &mut body, &mut attachments, 0);
    let preview = build_preview(&body);
    (headers, body, attachments, preview)
}

const MAX_MIME_DEPTH: usize = 16;

fn collect_part(
    headers: &ParsedHeaders,
    body_bytes: &[u8],
    out: &mut MessageBody,
    data_out: &mut Vec<AttachmentData>,
    depth: usize,
) {
    if depth >= MAX_MIME_DEPTH {
        return;
    }
    let mime = headers.content_type.mime_type.as_str();
    if mime.starts_with("multipart/") {
        if let Some(boundary) = &headers.content_type.boundary {
            for part in split_multipart(body_bytes, boundary) {
                let (part_hdr, part_body) = split_header_and_body(part);
                let sub_headers = parse_headers(part_hdr);
                collect_part(&sub_headers, part_body, out, data_out, depth + 1);
            }
        }
        return;
    }

    let decoded = decode_transfer(body_bytes, &headers.transfer_encoding);
    let is_attachment = headers.disposition.as_deref() == Some("attachment")
        || (headers.filename.is_some() && !matches!(mime, "text/plain" | "text/html"));
    let is_inline_media =
        headers.content_id.is_some() && !matches!(mime, "text/plain" | "text/html");

    if is_attachment || is_inline_media {
        let filename = headers.filename.clone().unwrap_or_else(|| {
            if let Some(cid) = &headers.content_id {
                format!("inline-{cid}")
            } else {
                format!("attachment-{}", out.attachments.len() + 1)
            }
        });
        let index = out.attachments.len();
        let inline = is_inline_media && headers.disposition.as_deref() != Some("attachment");
        out.attachments.push(Attachment {
            index,
            filename: filename.clone(),
            mime_type: mime.to_owned(),
            size: decoded.len(),
            content_id: headers.content_id.clone(),
            inline,
        });
        data_out.push(AttachmentData {
            index,
            filename,
            mime_type: mime.to_owned(),
            content_id: headers.content_id.clone(),
            inline,
            data: decoded,
        });
        return;
    }

    match mime {
        "text/plain" => {
            let text = decode_charset(&decoded, headers.content_type.charset.as_deref());
            match &mut out.text {
                Some(existing) if !existing.is_empty() => {
                    existing.push_str("\n\n");
                    existing.push_str(&text);
                }
                slot => *slot = Some(text),
            }
        }
        "text/html" => {
            let sniffed = headers
                .content_type
                .charset
                .clone()
                .or_else(|| sniff_html_meta_charset(&decoded));
            let html = decode_charset(&decoded, sniffed.as_deref());
            match &mut out.html {
                Some(existing) if !existing.is_empty() => {
                    existing.push('\n');
                    existing.push_str(&html);
                }
                slot => *slot = Some(html),
            }
        }
        _ => {
            // 未标记 disposition 的二进制非文本部分视为附件。
            let filename = headers
                .filename
                .clone()
                .unwrap_or_else(|| format!("part-{}", out.attachments.len() + 1));
            let index = out.attachments.len();
            out.attachments.push(Attachment {
                index,
                filename: filename.clone(),
                mime_type: mime.to_owned(),
                size: decoded.len(),
                content_id: headers.content_id.clone(),
                inline: false,
            });
            data_out.push(AttachmentData {
                index,
                filename,
                mime_type: mime.to_owned(),
                content_id: headers.content_id.clone(),
                inline: false,
                data: decoded,
            });
        }
    }
}

/// 按空行把原始邮件切成 `(信头字节, 正文字节)`。
fn split_header_and_body(raw: &[u8]) -> (&[u8], &[u8]) {
    let mut i = 0;
    while i < raw.len() {
        if raw[i..].starts_with(b"\r\n\r\n") {
            return (&raw[..i], &raw[i + 4..]);
        }
        if raw[i..].starts_with(b"\n\n") {
            return (&raw[..i], &raw[i + 2..]);
        }
        i += 1;
    }
    (raw, &[])
}

/// 展开 RFC 5322 折叠信头（续行以空格或制表符开头）。
fn split_header_fields(raw: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut fields: Vec<(String, Vec<u8>)> = Vec::new();
    for raw_line in raw.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.is_empty() {
            continue;
        }
        if matches!(line[0], b' ' | b'\t') {
            if let Some((_, value)) = fields.last_mut() {
                value.push(b' ');
                value.extend_from_slice(trim_ascii(line));
            }
            continue;
        }
        if let Some(colon) = line.iter().position(|&b| b == b':') {
            let name = String::from_utf8_lossy(&line[..colon]).trim().to_owned();
            let val = trim_ascii(&line[colon + 1..]).to_vec();
            fields.push((name, val));
        }
    }
    fields
}

fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while let Some(&first) = bytes.first() {
        if first.is_ascii_whitespace() {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = bytes.last() {
        if last.is_ascii_whitespace() {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    bytes
}

/// 解码任意信头文本（处理 RFC 2047 `=?charset?B|Q?...?=` 与原始 GB18030/UTF-8 字节）。
pub fn decode_header_text(raw: &[u8]) -> String {
    let base = decode_bytes_utf8_fallback(raw);
    decode_rfc2047(&base).trim().to_owned()
}

/// 解码 RFC 2047 编码词；相邻编码词之间的空白按规范忽略。
pub fn decode_rfc2047(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut prev_encoded = false;

    while let Some(start) = rest.find("=?") {
        let before = &rest[..start];
        if !(prev_encoded && before.chars().all(char::is_whitespace)) {
            out.push_str(before);
        }
        let after_start = &rest[start + 2..];
        if let Some((decoded, consumed)) = parse_encoded_word(after_start) {
            out.push_str(&decoded);
            rest = &after_start[consumed..];
            prev_encoded = true;
        } else {
            out.push_str("=?");
            rest = after_start;
            prev_encoded = false;
        }
    }
    out.push_str(rest);
    out
}

fn parse_encoded_word(s: &str) -> Option<(String, usize)> {
    let q1 = s.find('?')?;
    let charset = &s[..q1];
    if charset.is_empty() || charset.contains(char::is_whitespace) {
        return None;
    }
    let after_q1 = &s[q1 + 1..];
    let q2 = after_q1.find('?')?;
    let encoding = &after_q1[..q2];
    if encoding.len() != 1 {
        return None;
    }
    let after_q2 = &after_q1[q2 + 1..];
    let end = after_q2.find("?=")?;
    let payload = &after_q2[..end];

    let bytes = match encoding.as_bytes()[0].to_ascii_uppercase() {
        b'B' => decode_base64_lenient(payload.as_bytes()),
        b'Q' => decode_q_encoding(payload.as_bytes()),
        _ => return None,
    };
    let text = decode_charset(&bytes, Some(charset));
    let consumed = q1 + 1 + q2 + 1 + end + 2;
    Some((text, consumed))
}

fn decode_q_encoding(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'_' => {
                out.push(b' ');
                i += 1;
            }
            b'=' if i + 2 < bytes.len() => {
                if let Some(val) = hex_byte(bytes[i + 1], bytes[i + 2]) {
                    out.push(val);
                    i += 3;
                } else {
                    out.push(b'=');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    out
}

fn decode_quoted_printable(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'=' {
            if i + 2 < bytes.len() && bytes[i + 1] == b'\r' && bytes[i + 2] == b'\n' {
                i += 3;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < bytes.len()
                && let Some(val) = hex_byte(bytes[i + 1], bytes[i + 2])
            {
                out.push(val);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn hex_byte(hi: u8, lo: u8) -> Option<u8> {
    let h = hex_digit(hi)?;
    let l = hex_digit(lo)?;
    Some((h << 4) | l)
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_base64_lenient(bytes: &[u8]) -> Vec<u8> {
    let cleaned: Vec<u8> = bytes
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if let Ok(decoded) = STANDARD.decode(&cleaned) {
        return decoded;
    }
    let no_pad: Vec<u8> = cleaned.into_iter().filter(|&b| b != b'=').collect();
    STANDARD_NO_PAD.decode(&no_pad).unwrap_or_default()
}

fn decode_transfer(bytes: &[u8], encoding: &str) -> Vec<u8> {
    match encoding.trim().to_ascii_lowercase().as_str() {
        "base64" => decode_base64_lenient(bytes),
        "quoted-printable" => decode_quoted_printable(bytes),
        _ => bytes.to_vec(),
    }
}

/// 按声明的字符集解码字节（支持 GBK/GB2312/GB18030/Big5/UTF-8 等），未知字符集回落 UTF-8 / GB18030。
pub fn decode_charset(bytes: &[u8], charset: Option<&str>) -> String {
    if let Some(label) = charset.map(str::trim).filter(|s| !s.is_empty()) {
        // 去除 RFC 2231 语言标签（如 `utf-8*zh-cn`）
        let label = label.split('*').next().unwrap_or(label);
        if let Some(enc) = Encoding::for_label(label.as_bytes()) {
            let (cow, _, _) = enc.decode(bytes);
            return cow.into_owned();
        }
    }
    decode_bytes_utf8_fallback(bytes)
}

fn decode_bytes_utf8_fallback(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_owned();
    }
    // 中文老旧邮件常不标 charset 直接发 GBK/GB18030。
    let (cow, _, _) = encoding_rs::GB18030.decode(bytes);
    cow.into_owned()
}

/// 从 HTML 前 2 KB 里嗅探 `<meta charset="…">` 或 `content="text/html; charset=…"`。
fn sniff_html_meta_charset(bytes: &[u8]) -> Option<String> {
    let prefix = &bytes[..bytes.len().min(2048)];
    let ascii: String = prefix
        .iter()
        .map(|&b| {
            if b.is_ascii() {
                (b as char).to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect();
    let mut rest = ascii.as_str();
    while let Some(idx) = rest.find("charset") {
        let after = rest[idx + "charset".len()..].trim_start();
        if let Some(after_eq) = after.strip_prefix('=') {
            let after_eq = after_eq.trim_start().trim_start_matches(['"', '\'']);
            let end = after_eq
                .find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '.'))
                .unwrap_or(after_eq.len());
            let label = &after_eq[..end];
            if !label.is_empty() && Encoding::for_label(label.as_bytes()).is_some() {
                return Some(label.to_owned());
            }
        }
        rest = &rest[idx + "charset".len()..];
    }
    None
}

/// 解析逗号分隔的地址列表（处理带引号与尖括号的显示名）。
pub fn parse_address_list(raw: &[u8]) -> Vec<Address> {
    let text = decode_bytes_utf8_fallback(raw);
    let mut out = Vec::new();
    for item in split_outside_quotes(&text, ',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        if let Some(addr) = parse_single_address(item) {
            out.push(addr);
        }
    }
    out
}

fn parse_single_address(item: &str) -> Option<Address> {
    if let (Some(lt), Some(gt)) = (item.rfind('<'), item.rfind('>'))
        && lt < gt
    {
        let email = item[lt + 1..gt].trim().to_owned();
        if email.is_empty() {
            return None;
        }
        let raw_name = item[..lt].trim().trim_matches('"').trim();
        let name = decode_rfc2047(raw_name);
        let name = name.trim().trim_matches('"').trim();
        return Some(Address::new(name, email));
    }
    // 裸地址（可带括号注释，如 `user@example.com (Name)`）。
    let (addr_part, comment) = match (item.find('('), item.rfind(')')) {
        (Some(a), Some(b)) if a < b => (item[..a].trim(), item[a + 1..b].trim()),
        _ => (item.trim(), ""),
    };
    let email = addr_part.trim_matches('"').trim();
    if email.is_empty() || !email.contains('@') {
        return None;
    }
    let name = decode_rfc2047(comment);
    Some(Address::new(name.trim(), email))
}

fn split_outside_quotes(input: &str, delim: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut angle_depth = 0u32;
    let mut start = 0usize;

    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '<' if !in_quotes => angle_depth = angle_depth.saturating_add(1),
            '>' if !in_quotes => angle_depth = angle_depth.saturating_sub(1),
            c if c == delim && !in_quotes && angle_depth == 0 => {
                out.push(&input[start..idx]);
                start = idx + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&input[start..]);
    out
}

fn parse_content_type(val: &str) -> ContentType {
    let parts = split_outside_quotes(val, ';');
    let mime_type = parts
        .first()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "text/plain".into());
    let mut ct = ContentType {
        mime_type,
        ..ContentType::default()
    };
    for param in parts.into_iter().skip(1) {
        if let Some((k, v)) = param.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let v = v.trim().trim_matches('"');
            match key.as_str() {
                "charset" => ct.charset = Some(v.to_owned()),
                "boundary" => ct.boundary = Some(v.to_owned()),
                "name" => ct.name = Some(decode_rfc2047(v)),
                "name*" => ct.name = Some(decode_rfc2231(v)),
                _ => {}
            }
        }
    }
    ct
}

fn parse_content_disposition(val: &str) -> (String, Option<String>) {
    let parts = split_outside_quotes(val, ';');
    let disp = parts
        .first()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let mut filename = None;
    for param in parts.into_iter().skip(1) {
        if let Some((k, v)) = param.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let v = v.trim().trim_matches('"');
            match key.as_str() {
                "filename*" => filename = Some(decode_rfc2231(v)),
                "filename" if filename.is_none() => filename = Some(decode_rfc2047(v)),
                _ => {}
            }
        }
    }
    (disp, filename)
}

/// 解码 RFC 2231 参数值，如 `UTF-8''%E5%8F%91%E7%A5%A8.pdf`。
fn decode_rfc2231(val: &str) -> String {
    let Some((charset, rest)) = val.split_once('\'') else {
        return decode_rfc2047(val);
    };
    let Some((_, encoded)) = rest.split_once('\'') else {
        return decode_rfc2047(val);
    };
    let bytes = percent_decode(encoded.as_bytes());
    decode_charset(&bytes, Some(charset))
}

fn percent_decode(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Some(val) = hex_byte(bytes[i + 1], bytes[i + 2])
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// 按 `--boundary` 切出 multipart 内的各个子块。
fn split_multipart<'a>(body: &'a [u8], boundary: &str) -> Vec<&'a [u8]> {
    let marker = format!("--{boundary}");
    let marker_bytes = marker.as_bytes();
    let mut parts = Vec::new();
    let mut positions = Vec::new();

    let mut i = 0;
    while i + marker_bytes.len() <= body.len() {
        let at_line_start = i == 0 || body[i - 1] == b'\n';
        if at_line_start && body[i..].starts_with(marker_bytes) {
            let after = i + marker_bytes.len();
            let is_end = body[after..].starts_with(b"--");
            positions.push((i, after, is_end));
            i = after;
            continue;
        }
        i += 1;
    }

    for win in positions.windows(2) {
        let (_, mut start, is_end) = win[0];
        if is_end {
            break;
        }
        // 跳过 boundary 行末尾的换行。
        while start < body.len() && body[start] != b'\n' {
            start += 1;
        }
        if start < body.len() && body[start] == b'\n' {
            start += 1;
        }
        let mut end = win[1].0;
        if end > start && body[end - 1] == b'\n' {
            end -= 1;
        }
        if end > start && body[end - 1] == b'\r' {
            end -= 1;
        }
        if start <= end {
            parts.push(&body[start..end]);
        }
    }
    parts
}

/// 解析 RFC 2822 日期头为 Unix 秒。
pub fn parse_email_date(text: &str) -> Option<i64> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(text) {
        return Some(dt.timestamp());
    }
    // 去掉尾部括号时区注释，如 `Sat, 12 Dec 2026 10:24:00 +0800 (CST)`。
    let cleaned = match text.find('(') {
        Some(idx) => text[..idx].trim(),
        None => text.trim(),
    };
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(cleaned) {
        return Some(dt.timestamp());
    }
    // 兼容部分服务器发出的 `12 Dec 2026 10:24:00 +0800`（无星期）或 `GMT`/`UTC`。
    let normalized = cleaned
        .replace(" GMT", " +0000")
        .replace(" UTC", " +0000")
        .replace(" CST", " +0800");
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(&normalized) {
        return Some(dt.timestamp());
    }
    chrono::DateTime::parse_from_str(&normalized, "%d %b %Y %H:%M:%S %z")
        .or_else(|_| chrono::DateTime::parse_from_str(&normalized, "%a, %d %b %Y %H:%M:%S %z"))
        .ok()
        .map(|dt| dt.timestamp())
}

/// 从正文生成列表用的单行短预览（最多 140 字符）。
pub fn build_preview(body: &MessageBody) -> String {
    let source = match (&body.text, &body.html) {
        (Some(t), _) if !t.trim().is_empty() => t.clone(),
        (_, Some(h)) => strip_html_tags(h),
        _ => return String::new(),
    };
    let collapsed: String = source.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (i, ch) in collapsed.chars().enumerate() {
        if i >= 140 {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn strip_html_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len().min(512));
    let mut in_tag = false;
    let mut in_style_or_script = false;
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !in_tag && bytes[i] == b'<' {
            let rest = &lower[i..];
            if rest.starts_with("<style") || rest.starts_with("<script") {
                in_style_or_script = true;
            } else if rest.starts_with("</style") || rest.starts_with("</script") {
                in_style_or_script = false;
            }
            in_tag = true;
            out.push(' ');
            i += 1;
            continue;
        }
        if in_tag {
            if bytes[i] == b'>' {
                in_tag = false;
            }
            i += 1;
            continue;
        }
        if !in_style_or_script {
            let ch = html[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        } else {
            i += 1;
        }
    }
    out.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_rfc2047_utf8_and_gbk_headers() {
        // UTF-8 Base64: "你好世界"
        let b64 = STANDARD.encode("你好世界");
        let encoded = format!("=?UTF-8?B?{b64}?=");
        assert_eq!(decode_rfc2047(&encoded), "你好世界");

        // GBK Base64: "周报已更新"
        let (gbk_bytes, _, _) = encoding_rs::GBK.encode("周报已更新");
        let gbk_b64 = STANDARD.encode(&*gbk_bytes);
        let subject = format!("Re: =?GBK?B?{gbk_b64}?=");
        assert_eq!(decode_rfc2047(&subject), "Re: 周报已更新");

        // 相邻编码词间空白被 RFC 2047 忽略。
        let split = format!(
            "=?UTF-8?B?{}?=  =?UTF-8?B?{}?=",
            STANDARD.encode("你好"),
            STANDARD.encode("世界")
        );
        assert_eq!(decode_rfc2047(&split), "你好世界");
    }

    #[test]
    fn parses_multipart_mixed_with_gbk_html_and_attachment() {
        let (gbk_text, _, _) = encoding_rs::GBK.encode("您好，附件是电子发票。");
        let gbk_b64 = STANDARD.encode(&*gbk_text);
        let raw = format!(
            "Message-ID: <abc-1@example.com>\r\n\
             From: =?UTF-8?B?{}?= <billing@example.com>\r\n\
             To: alice@163.com\r\n\
             Date: Sat, 12 Dec 2026 10:24:00 +0800 (CST)\r\n\
             Subject: =?UTF-8?B?{}?=\r\n\
             Content-Type: multipart/mixed; boundary=\"bnd-42\"\r\n\
             \r\n\
             --bnd-42\r\n\
             Content-Type: text/plain; charset=gbk\r\n\
             Content-Transfer-Encoding: base64\r\n\
             \r\n\
             {gbk_b64}\r\n\
             --bnd-42\r\n\
             Content-Type: text/html; charset=utf-8\r\n\
             Content-Transfer-Encoding: quoted-printable\r\n\
             \r\n\
             <p>Hello=20=E4=B8=96=E7=95=8C</p>\r\n\
             --bnd-42\r\n\
             Content-Type: application/pdf\r\n\
             Content-Disposition: attachment; filename*=UTF-8''%E5%8F%91%E7%A5%A8.pdf\r\n\
             Content-Transfer-Encoding: base64\r\n\
             \r\n\
             JVBERi0xLjQK\r\n\
             --bnd-42--\r\n",
            STANDARD.encode("云购商城"),
            STANDARD.encode("订单发票")
        );

        let (headers, body, preview) = parse_message(raw.as_bytes());
        assert_eq!(headers.message_id.as_deref(), Some("abc-1@example.com"));
        assert_eq!(headers.subject, "订单发票");
        assert_eq!(headers.from.as_ref().unwrap().short(), "云购商城");
        assert!(headers.date > 1_700_000_000);
        assert_eq!(body.text.as_deref(), Some("您好，附件是电子发票。"));
        assert_eq!(body.html.as_deref(), Some("<p>Hello 世界</p>"));
        assert_eq!(body.attachments.len(), 1);
        assert_eq!(body.attachments[0].filename, "发票.pdf");
        assert!(preview.contains("电子发票"));
    }

    #[test]
    fn parse_message_full_keeps_attachment_and_inline_cid_bytes_and_sniffs_meta_charset() {
        let (big5_html, _, _) = encoding_rs::BIG5
            .encode("<meta charset=\"big5\"><p>繁體中文測試</p><img src=\"cid:logo@test\">");
        let mut raw = Vec::new();
        raw.extend_from_slice(
            b"From: sender@example.com\r\n\
              Subject: Inline Test\r\n\
              Content-Type: multipart/related; boundary=\"rel\"\r\n\
              \r\n\
              --rel\r\n\
              Content-Type: text/html\r\n\
              \r\n",
        );
        raw.extend_from_slice(&big5_html);
        raw.extend_from_slice(
            b"\r\n--rel\r\n\
              Content-Type: image/png; name=\"logo.png\"\r\n\
              Content-ID: <logo@test>\r\n\
              Content-Disposition: inline; filename=\"logo.png\"\r\n\
              Content-Transfer-Encoding: base64\r\n\
              \r\n\
              iVBORw0KGgo=\r\n\
              --rel--\r\n",
        );

        let (_headers, body, parts, _preview) = parse_message_full(&raw);
        assert!(body.html.as_deref().unwrap().contains("繁體中文測試"));
        assert_eq!(body.attachments.len(), 1);
        assert!(body.attachments[0].inline);
        assert_eq!(body.attachments[0].content_id.as_deref(), Some("logo@test"));
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].data, b"\x89PNG\r\n\x1a\n");
    }
}
