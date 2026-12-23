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
    pub reply_to: Vec<Address>,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    /// 密送。投递给收件人的邮件不带这个头，只有发件人「已发送」里的副本可能保留。
    pub bcc: Vec<Address>,
    /// Unix 秒（UTC），无法解析时为 0。
    pub date: i64,
    pub content_type: ContentType,
    pub transfer_encoding: String,
    pub disposition: Option<String>,
    pub filename: Option<String>,
    pub content_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    pub auth_results: Vec<String>,
}

/// 解析后的 Content-Type。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentType {
    pub mime_type: String,
    pub charset: Option<String>,
    pub boundary: Option<String>,
    pub name: Option<String>,
    /// `text/calendar` 的 `method` 参数（如 `REQUEST` / `REPLY` / `CANCEL`）。
    pub method: Option<String>,
}

impl Default for ContentType {
    fn default() -> Self {
        ContentType {
            mime_type: "text/plain".into(),
            charset: None,
            boundary: None,
            name: None,
            method: None,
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
            "reply-to" => {
                out.reply_to.extend(parse_address_list(&raw_val));
            }
            "to" => {
                out.to.extend(parse_address_list(&raw_val));
            }
            "cc" => {
                out.cc.extend(parse_address_list(&raw_val));
            }
            "bcc" => {
                out.bcc.extend(parse_address_list(&raw_val));
            }
            "in-reply-to" => {
                let s = decode_bytes_utf8_fallback(&raw_val);
                if let Some(first_id) = crate::security::extract_angle_ids(&s).into_iter().next() {
                    out.in_reply_to = Some(first_id);
                }
            }
            "references" => {
                let s = decode_bytes_utf8_fallback(&raw_val);
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    match &mut out.references {
                        Some(existing) => {
                            existing.push(' ');
                            existing.push_str(trimmed);
                        }
                        None => out.references = Some(trimmed.to_owned()),
                    }
                }
            }
            "authentication-results" => {
                let s = decode_bytes_utf8_fallback(&raw_val);
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    out.auth_results.push(trimmed.to_owned());
                }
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
    let is_calendar_part = mime == "text/calendar"
        || mime == "application/ics"
        || headers
            .filename
            .as_deref()
            .is_some_and(|f| f.to_ascii_lowercase().ends_with(".ics"));
    if is_calendar_part {
        // 统一按声明字符集转为 UTF-8 字节保存，确保后续 `.ics` 解析不乱码；
        // 把 `method` 参数保留在 `mime_type`（如 `text/calendar; method=REQUEST`）便于阅读区精准识别。
        let text = decode_charset(&decoded, headers.content_type.charset.as_deref());
        let utf8_bytes = text.into_bytes();
        let filename = headers
            .filename
            .clone()
            .unwrap_or_else(|| "invite.ics".to_owned());
        let stored_mime = match headers.content_type.method.as_deref() {
            Some(m) if !m.trim().is_empty() => {
                format!("text/calendar; method={}", m.trim().to_ascii_uppercase())
            }
            _ => "text/calendar".to_owned(),
        };
        let index = out.attachments.len();
        out.attachments.push(Attachment {
            index,
            filename: filename.clone(),
            mime_type: stored_mime.clone(),
            size: utf8_bytes.len(),
            content_id: headers.content_id.clone(),
            inline: false,
        });
        data_out.push(AttachmentData {
            index,
            filename,
            mime_type: stored_mime,
            content_id: headers.content_id.clone(),
            inline: false,
            data: utf8_bytes,
        });
        return;
    }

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

/// 解码 RFC 2047 编码词；相邻编码词之间的空白按规范忽略，且相邻同字符集编码词先拼接字节再解码，
/// 避免多字节 UTF-8 / GBK 字符被拆在相邻编码词边界时出现乱码。
pub fn decode_rfc2047(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut pending: Option<(String, Vec<u8>)> = None;
    // 后文已经没有 `?=`：剩下的 `=?` 都不会是编码词，不用每个再扫到末尾（否则大量 `=?a?Q?` 是平方级）。
    let mut unterminated = false;

    let flush_pending = |out: &mut String, pending: &mut Option<(String, Vec<u8>)>| {
        if let Some((charset, bytes)) = pending.take() {
            out.push_str(&decode_charset(&bytes, Some(&charset)));
        }
    };

    while let Some(start) = rest.find("=?") {
        let before = &rest[..start];
        let after_start = &rest[start + 2..];
        if let Some((charset, bytes, consumed)) = parse_encoded_word(after_start, &mut unterminated)
        {
            let only_ws = before.chars().all(char::is_whitespace);
            if let Some((prev_cs, prev_bytes)) = &mut pending {
                if only_ws {
                    if same_charset_family(prev_cs, &charset) {
                        prev_bytes.extend_from_slice(&bytes);
                    } else {
                        flush_pending(&mut out, &mut pending);
                        pending = Some((charset, bytes));
                    }
                } else {
                    flush_pending(&mut out, &mut pending);
                    out.push_str(before);
                    pending = Some((charset, bytes));
                }
            } else {
                out.push_str(before);
                pending = Some((charset, bytes));
            }
            rest = &after_start[consumed..];
        } else {
            flush_pending(&mut out, &mut pending);
            out.push_str(before);
            out.push_str("=?");
            rest = after_start;
        }
    }
    flush_pending(&mut out, &mut pending);
    out.push_str(rest);
    out
}

fn same_charset_family(a: &str, b: &str) -> bool {
    let na = a.split('*').next().unwrap_or(a).trim();
    let nb = b.split('*').next().unwrap_or(b).trim();
    if na.eq_ignore_ascii_case(nb) {
        return true;
    }
    match (
        Encoding::for_label(na.as_bytes()),
        Encoding::for_label(nb.as_bytes()),
    ) {
        (Some(ea), Some(eb)) => ea == eb,
        _ => false,
    }
}

/// `unterminated` 在找不到结尾 `?=` 时置为真；调用方从左到右解析，之后的编码词也一定没有结尾。
fn parse_encoded_word(s: &str, unterminated: &mut bool) -> Option<(String, Vec<u8>, usize)> {
    if *unterminated {
        return None;
    }
    let q1 = s.find('?')?;
    let charset = &s[..q1];
    if charset.is_empty() || charset.contains(char::is_whitespace) {
        return None;
    }
    let after_q1 = &s[q1 + 1..];
    let q2 = after_q1.find('?')?;
    let encoding = &after_q1[..q2];
    // 编码方式先查：不认识的不必去找结尾。
    if !matches!(encoding, "B" | "b" | "Q" | "q") {
        return None;
    }
    let after_q2 = &after_q1[q2 + 1..];
    let Some(end) = after_q2.find("?=") else {
        *unterminated = true;
        return None;
    };
    let payload = &after_q2[..end];

    let bytes = if encoding.eq_ignore_ascii_case("B") {
        decode_base64_lenient(payload.as_bytes())
    } else {
        decode_q_encoding(payload.as_bytes())
    };
    let consumed = q1 + 1 + q2 + 1 + end + 2;
    Some((charset.to_owned(), bytes, consumed))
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
    let params = parse_header_params(&parts[1..]);
    for (key, value) in &params {
        match key.as_str() {
            "charset" => ct.charset = Some(value.clone()),
            "boundary" => ct.boundary = Some(value.clone()),
            "method" => ct.method = Some(value.clone()),
            _ => {}
        }
    }
    ct.name = extract_rfc2231_or_plain_param(&params, "name");
    ct
}

fn parse_content_disposition(val: &str) -> (String, Option<String>) {
    let parts = split_outside_quotes(val, ';');
    let disp = parts
        .first()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let params = parse_header_params(&parts[1..]);
    let filename = extract_rfc2231_or_plain_param(&params, "filename");
    (disp, filename)
}

fn parse_header_params(parts: &[&str]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for param in parts {
        if let Some((k, v)) = param.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            let val = unquote_param_value(v.trim());
            out.push((key, val));
        }
    }
    out
}

fn unquote_param_value(v: &str) -> String {
    if let Some(inner) = v.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    v.to_owned()
}

/// 按 RFC 2231 优先级提取参数值：`<name>*` → 续行 `<name>*0*`/`<name>*1*`/`<name>*0` → 普通 `<name>`。
fn extract_rfc2231_or_plain_param(params: &[(String, String)], base: &str) -> Option<String> {
    let star_key = format!("{base}*");
    if let Some((_, val)) = params.iter().find(|(k, _)| k == &star_key) {
        return Some(decode_rfc2231(val));
    }

    // 收集 RFC 2231 续行分段，如 `filename*0*=UTF-8''%E5%8F%91; filename*1*=%E7%A5%A8.pdf`。
    let prefix = format!("{base}*");
    let mut segments: Vec<(usize, bool, &str)> = Vec::new();
    for (k, v) in params {
        let Some(rest) = k.strip_prefix(&prefix) else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        let (num_str, encoded) = match rest.strip_suffix('*') {
            Some(n) => (n, true),
            None => (rest, false),
        };
        if let Ok(idx) = num_str.parse::<usize>() {
            segments.push((idx, encoded, v.as_str()));
        }
    }
    if !segments.is_empty() {
        segments.sort_by_key(|(idx, _, _)| *idx);
        let any_encoded = segments.iter().any(|(_, enc, _)| *enc);
        if any_encoded {
            let mut charset: Option<String> = None;
            let mut raw_bytes: Vec<u8> = Vec::new();
            for (pos, (_, encoded, val)) in segments.into_iter().enumerate() {
                if pos == 0
                    && encoded
                    && let Some((cs, rest)) = val.split_once('\'')
                    && let Some((_, tail)) = rest.split_once('\'')
                {
                    charset = Some(cs.to_owned());
                    raw_bytes.extend_from_slice(&percent_decode(tail.as_bytes()));
                    continue;
                }
                if encoded {
                    raw_bytes.extend_from_slice(&percent_decode(val.as_bytes()));
                } else {
                    raw_bytes.extend_from_slice(val.as_bytes());
                }
            }
            return Some(decode_charset(&raw_bytes, charset.as_deref()));
        }
        let joined: String = segments.into_iter().map(|(_, _, v)| v).collect();
        return Some(decode_rfc2047(&joined));
    }

    params
        .iter()
        .find(|(k, _)| k == base)
        .map(|(_, v)| decode_rfc2047(v))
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

    // 畸形邮件缺少结束边界 `--boundary--` 时，保留最后一条普通边界之后的剩余内容，避免丢掉正文或附件。
    if let Some(&(_, mut start, is_end)) = positions.last()
        && !is_end
    {
        while start < body.len() && body[start] != b'\n' {
            start += 1;
        }
        if start < body.len() && body[start] == b'\n' {
            start += 1;
        }
        let mut end = body.len();
        while end > start && matches!(body[end - 1], b'\r' | b'\n') {
            end -= 1;
        }
        if start < end {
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
    fn parses_bcc_kept_in_sent_copy() {
        let name = STANDARD.encode("项目归档");
        let raw = format!(
            "From: lilei@qq.com\r\nTo: a@example.com\r\nCc: b@example.com\r\n\
             Bcc: =?UTF-8?B?{name}?= <archive@example.com>,\r\n boss@example.com\r\n\
             Subject: x\r\n\r\nbody"
        );
        let (headers, ..) = parse_message_full(raw.as_bytes());
        assert_eq!(
            headers.bcc,
            vec![
                Address::new("项目归档", "archive@example.com"),
                Address::new("", "boss@example.com"),
            ]
        );
        assert_eq!(headers.cc, vec![Address::new("", "b@example.com")]);
        assert!(parse_headers(b"From: a@example.com\r\n\r\n").bcc.is_empty());
    }

    #[test]
    fn malformed_encoded_words_stay_text_and_linear() {
        assert_eq!(
            decode_rfc2047("=?utf-8?X?a?= =?utf-8?q?b?= =?utf-8?Q?c"),
            "=?utf-8?X?a?= b =?utf-8?Q?c",
            "编码方式不认识、没有结尾的原样保留，不影响中间正常的编码词"
        );
        for tail in ["", "?="] {
            let unit = if tail.is_empty() {
                "=?a?Q? "
            } else {
                "=?a?X? "
            };
            let input = unit.repeat(200_000) + tail;
            let start = std::time::Instant::now();
            assert_eq!(decode_rfc2047(&input), input);
            // 平方级的旧实现在这个长度要几十秒以上
            assert!(start.elapsed().as_secs() < 20, "耗时 {:?}", start.elapsed());
        }
    }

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

    #[test]
    fn handles_missing_closing_boundary_rfc2231_continuations_and_split_multibyte_rfc2047() {
        // 1. 相邻 UTF-8 编码词把一个 3 字节汉字“中”(E4 B8 AD) 拆开在两个编码词中，合并字节解码不应乱码。
        let split_utf8 = format!(
            "=?UTF-8?B?{}?= =?UTF-8?B?{}?=",
            STANDARD.encode([0xE4u8, 0xB8]),
            STANDARD.encode([0xADu8, 0xE6, 0x96, 0x87])
        );
        assert_eq!(decode_rfc2047(&split_utf8), "中文");

        // 2. 缺结束边界的 multipart 仍保留最后一段，且解析 RFC 2231 续行 filename*0* / filename*1*，以及 Reply-To/In-Reply-To/References/Auth。
        let raw = b"From: alice@example.com\r\n\
            Reply-To: support@example.com\r\n\
            In-Reply-To: <parent-1@example.com>\r\n\
            References: <root@example.com> <parent-1@example.com>\r\n\
            Authentication-Results: mx.local; dmarc=pass header.from=example.com\r\n\
            Subject: Test\r\n\
            Content-Type: multipart/mixed; boundary=\"cut\"\r\n\
            \r\n\
            --cut\r\n\
            Content-Type: text/plain; charset=utf-8\r\n\
            \r\n\
            First part\r\n\
            --cut\r\n\
            Content-Type: application/pdf\r\n\
            Content-Disposition: attachment; filename*0*=UTF-8''%E5%AD%A3%E5%BA%A6; filename*1*=%E6%8A%A5%E5%91%8A.pdf\r\n\
            Content-Transfer-Encoding: base64\r\n\
            \r\n\
            JVBERi0xLjQK\r\n";

        let (headers, body, parts, _) = parse_message_full(raw);
        assert_eq!(headers.reply_to.len(), 1);
        assert_eq!(headers.reply_to[0].email, "support@example.com");
        assert_eq!(headers.in_reply_to.as_deref(), Some("parent-1@example.com"));
        assert!(
            headers
                .references
                .as_deref()
                .unwrap()
                .contains("<root@example.com>")
        );
        assert_eq!(headers.auth_results.len(), 1);
        assert_eq!(body.text.as_deref(), Some("First part"));
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].filename, "季度报告.pdf");
        assert_eq!(parts[0].data, b"%PDF-1.4\n");
    }

    #[test]
    fn fuzz_malformed_mime_bytes_never_panics_or_hangs() {
        let fragments: &[&[u8]] = &[
            b"From: ",
            b"Subject: =?UTF-8?B?==?=",
            b"=?GBK?Q?=A1?=",
            b"Content-Type: multipart/mixed; boundary=\"b\"\r\n",
            b"Content-Disposition: attachment; filename*0*=UTF-8''%ZZ; filename*1=x\r\n",
            b"\r\n--b\r\n",
            b"--b--\r\n",
            b"Content-Transfer-Encoding: quoted-printable\r\n\r\n=E4=\r\n=B8",
            b"Content-Transfer-Encoding: base64\r\n\r\n@@@===",
            b"\xFF\xFE\x80\x00\xC0\xAF",
            b"<style>body{</style><p>a < b",
            b"Date: invalid (comment (nested))\r\n",
        ];
        let mut seed = 0xD1B5_4A32_D192_ED03u64;
        let start = std::time::Instant::now();
        for case in 0..1000 {
            let count = (case % 24) + 1;
            let mut raw = Vec::with_capacity(count * 32);
            for _ in 0..count {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                raw.extend_from_slice(fragments[(seed as usize) % fragments.len()]);
            }
            let _ = parse_message_full(&raw);
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "1000 组畸形 MIME 解析耗时过长：{:?}",
            start.elapsed()
        );
    }
}
