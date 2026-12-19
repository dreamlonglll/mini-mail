//! IMAP 响应的编码：字符串 / literal、标记列表、INTERNALDATE、ENVELOPE、BODYSTRUCTURE 与 FETCH 数据。

use chrono::{DateTime, FixedOffset};

use super::parser::{FetchAtt, Section, SectionKind};
use crate::mime::{self, MimePart};
use crate::state::{FlagSet, StoredMessage};

/// 写一个字符串：可打印 ASCII 用双引号，否则（含 8 位字节、换行）用 literal。
pub(crate) fn push_string(out: &mut Vec<u8>, bytes: &[u8]) {
    let quotable = bytes
        .iter()
        .all(|&b| (0x20..0x7f).contains(&b) && b != b'\r' && b != b'\n');
    if quotable {
        out.push(b'"');
        for &b in bytes {
            if b == b'"' || b == b'\\' {
                out.push(b'\\');
            }
            out.push(b);
        }
        out.push(b'"');
    } else {
        push_literal(out, bytes);
    }
}

/// 写 nstring：`None` 为 `NIL`。
pub(crate) fn push_nstring(out: &mut Vec<u8>, bytes: Option<&[u8]>) {
    match bytes {
        Some(b) => push_string(out, b),
        None => out.extend_from_slice(b"NIL"),
    }
}

pub(crate) fn push_literal(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(format!("{{{}}}\r\n", bytes.len()).as_bytes());
    out.extend_from_slice(bytes);
}

/// 带转义的双引号字符串（文件夹名等纯 ASCII 文本）。
pub(crate) fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        if ch == '"' || ch == '\\' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

pub(crate) fn flags_list(flags: &FlagSet) -> String {
    let items: Vec<&str> = flags.iter().map(String::as_str).collect();
    format!("({})", items.join(" "))
}

/// INTERNALDATE 格式：`17-Dec-2026 10:24:00 +0800`。
pub(crate) fn internal_date(dt: &DateTime<FixedOffset>) -> String {
    dt.format("%d-%b-%Y %H:%M:%S %z").to_string()
}

fn header_value<'a>(part: &'a MimePart<'_>, name: &str) -> Option<&'a [u8]> {
    part.field(name).filter(|v| !v.is_empty())
}

fn push_address_list(out: &mut Vec<u8>, value: Option<&[u8]>) {
    let addrs = value.map(mime::parse_address_list).unwrap_or_default();
    if addrs.is_empty() {
        out.extend_from_slice(b"NIL");
        return;
    }
    out.push(b'(');
    for addr in addrs {
        out.push(b'(');
        push_nstring(out, addr.name.as_deref().map(str::as_bytes));
        out.extend_from_slice(b" NIL ");
        push_string(out, addr.mailbox.as_bytes());
        out.push(b' ');
        push_nstring(out, addr.host.as_deref().map(str::as_bytes));
        out.push(b')');
    }
    out.push(b')');
}

/// ENVELOPE：`(date subject from sender reply-to to cc bcc in-reply-to message-id)`。
pub(crate) fn push_envelope(out: &mut Vec<u8>, part: &MimePart<'_>) {
    let from = header_value(part, "from");
    out.push(b'(');
    push_nstring(out, header_value(part, "date"));
    out.push(b' ');
    push_nstring(out, header_value(part, "subject"));
    out.push(b' ');
    push_address_list(out, from);
    out.push(b' ');
    push_address_list(out, header_value(part, "sender").or(from));
    out.push(b' ');
    push_address_list(out, header_value(part, "reply-to").or(from));
    for name in ["to", "cc", "bcc"] {
        out.push(b' ');
        push_address_list(out, header_value(part, name));
    }
    out.push(b' ');
    push_nstring(out, header_value(part, "in-reply-to"));
    out.push(b' ');
    push_nstring(out, header_value(part, "message-id"));
    out.push(b')');
}

fn push_params(out: &mut Vec<u8>, params: &[(String, String)]) {
    if params.is_empty() {
        out.extend_from_slice(b"NIL");
        return;
    }
    out.push(b'(');
    for (idx, (name, value)) in params.iter().enumerate() {
        if idx > 0 {
            out.push(b' ');
        }
        push_string(out, name.to_ascii_uppercase().as_bytes());
        out.push(b' ');
        push_string(out, value.as_bytes());
    }
    out.push(b')');
}

fn push_disposition(out: &mut Vec<u8>, part: &MimePart<'_>) {
    match header_value(part, "content-disposition") {
        Some(value) => {
            let (kind, params) = mime::parse_disposition(value);
            out.push(b'(');
            push_string(out, kind.to_ascii_uppercase().as_bytes());
            out.push(b' ');
            push_params(out, &params);
            out.push(b')');
        }
        None => out.extend_from_slice(b"NIL"),
    }
}

/// 文本行数：换行符个数，最后一行没有换行也算一行。
fn line_count(bytes: &[u8]) -> usize {
    let newlines = bytes.iter().filter(|&&b| b == b'\n').count();
    if bytes.last().is_some_and(|&b| b != b'\n') {
        newlines + 1
    } else {
        newlines
    }
}

/// BODYSTRUCTURE（`extended`）或 BODY（不带扩展字段）。
pub(crate) fn push_body_structure(out: &mut Vec<u8>, part: &MimePart<'_>, extended: bool) {
    if part.is_multipart() {
        out.push(b'(');
        for child in &part.children {
            push_body_structure(out, child, extended);
        }
        out.push(b' ');
        push_string(out, part.ctype.subtype.to_ascii_uppercase().as_bytes());
        if extended {
            out.push(b' ');
            push_params(out, &part.ctype.params);
            out.push(b' ');
            push_disposition(out, part);
            out.extend_from_slice(b" NIL NIL");
        }
        out.push(b')');
        return;
    }

    // 声明为 multipart 却拆不出部件的，按纯文本处理。
    let (mime_type, subtype, params) = if part.ctype.mime_type == "multipart" {
        ("TEXT".to_owned(), "PLAIN".to_owned(), Vec::new())
    } else {
        (
            part.ctype.mime_type.to_ascii_uppercase(),
            part.ctype.subtype.to_ascii_uppercase(),
            part.ctype.params.clone(),
        )
    };
    let encoding = header_value(part, "content-transfer-encoding")
        .map(|v| String::from_utf8_lossy(v).trim().to_ascii_uppercase())
        .unwrap_or_else(|| "7BIT".to_owned());
    out.push(b'(');
    push_string(out, mime_type.as_bytes());
    out.push(b' ');
    push_string(out, subtype.as_bytes());
    out.push(b' ');
    push_params(out, &params);
    out.push(b' ');
    push_nstring(out, header_value(part, "content-id"));
    out.push(b' ');
    push_nstring(out, header_value(part, "content-description"));
    out.push(b' ');
    push_string(out, encoding.as_bytes());
    out.extend_from_slice(format!(" {}", part.body.len()).as_bytes());
    if mime_type == "TEXT" {
        out.extend_from_slice(format!(" {}", line_count(part.body)).as_bytes());
    } else if let Some(inner) = &part.message {
        out.push(b' ');
        push_envelope(out, inner);
        out.push(b' ');
        push_body_structure(out, inner, extended);
        out.extend_from_slice(format!(" {}", line_count(part.body)).as_bytes());
    }
    if extended {
        out.extend_from_slice(b" NIL ");
        push_disposition(out, part);
        out.extend_from_slice(b" NIL NIL");
    }
    out.push(b')');
}

/// 取出 `BODY[section]` 对应的字节。
pub(crate) fn section_bytes(raw: &[u8], root: Option<&MimePart<'_>>, section: &Section) -> Vec<u8> {
    if section.path.is_empty() {
        let (header, body) = mime::split_header_body(raw);
        return match &section.kind {
            SectionKind::Full => raw.to_vec(),
            SectionKind::Header => header.to_vec(),
            SectionKind::Text => body.to_vec(),
            SectionKind::HeaderFields { not, fields } => mime::filter_header(header, fields, *not),
            SectionKind::Mime => Vec::new(),
        };
    }
    let Some(part) = root.and_then(|r| r.resolve(&section.path)) else {
        return Vec::new();
    };
    // `.HEADER` / `.TEXT` 针对 message/rfc822 部件里的那封邮件。
    let inner = part.message.as_deref().unwrap_or(part);
    match &section.kind {
        SectionKind::Full => part.body.to_vec(),
        SectionKind::Mime => part.header.to_vec(),
        SectionKind::Header => inner.header.to_vec(),
        SectionKind::Text => inner.body.to_vec(),
        SectionKind::HeaderFields { not, fields } => {
            mime::filter_header(inner.header, fields, *not)
        }
    }
}

fn needs_mime(att: &FetchAtt) -> bool {
    match att {
        FetchAtt::Envelope | FetchAtt::BodyStructure | FetchAtt::Body => true,
        FetchAtt::Section { section, .. } => !section.path.is_empty(),
        _ => false,
    }
}

/// 生成一条 `* <seq> FETCH (...)` 响应。`force_flags` 为真时即使没请求也带上 FLAGS（隐式置 `\Seen` 时）。
pub(crate) fn push_fetch(
    out: &mut Vec<u8>,
    seq: usize,
    msg: &StoredMessage,
    atts: &[FetchAtt],
    force_flags: bool,
) {
    let parsed = atts
        .iter()
        .any(needs_mime)
        .then(|| MimePart::parse(&msg.raw));
    let mut items: Vec<Vec<u8>> = Vec::with_capacity(atts.len() + 1);
    let mut wrote_flags = false;
    for att in atts {
        let mut item = Vec::new();
        match att {
            FetchAtt::Uid => item.extend_from_slice(format!("UID {}", msg.uid).as_bytes()),
            FetchAtt::Flags => {
                wrote_flags = true;
                item.extend_from_slice(format!("FLAGS {}", flags_list(&msg.flags)).as_bytes());
            }
            FetchAtt::InternalDate => item.extend_from_slice(
                format!("INTERNALDATE \"{}\"", internal_date(&msg.internal_date)).as_bytes(),
            ),
            FetchAtt::Rfc822Size => {
                item.extend_from_slice(format!("RFC822.SIZE {}", msg.size()).as_bytes());
            }
            FetchAtt::Envelope => {
                item.extend_from_slice(b"ENVELOPE ");
                if let Some(part) = &parsed {
                    push_envelope(&mut item, part);
                }
            }
            FetchAtt::BodyStructure => {
                item.extend_from_slice(b"BODYSTRUCTURE ");
                if let Some(part) = &parsed {
                    push_body_structure(&mut item, part, true);
                }
            }
            FetchAtt::Body => {
                item.extend_from_slice(b"BODY ");
                if let Some(part) = &parsed {
                    push_body_structure(&mut item, part, false);
                }
            }
            FetchAtt::Rfc822 => {
                item.extend_from_slice(b"RFC822 ");
                push_literal(&mut item, &msg.raw);
            }
            FetchAtt::Rfc822Header => {
                item.extend_from_slice(b"RFC822.HEADER ");
                push_literal(&mut item, mime::split_header_body(&msg.raw).0);
            }
            FetchAtt::Rfc822Text => {
                item.extend_from_slice(b"RFC822.TEXT ");
                push_literal(&mut item, mime::split_header_body(&msg.raw).1);
            }
            FetchAtt::Section {
                section, partial, ..
            } => {
                let data = section_bytes(&msg.raw, parsed.as_ref(), section);
                item.extend_from_slice(format!("BODY[{}]", section.spec()).as_bytes());
                let data = match partial {
                    Some((start, count)) => {
                        item.extend_from_slice(format!("<{start}>").as_bytes());
                        let start = (*start as usize).min(data.len());
                        let end = start.saturating_add(*count as usize).min(data.len());
                        data[start..end].to_vec()
                    }
                    None => data,
                };
                item.push(b' ');
                push_literal(&mut item, &data);
            }
        }
        items.push(item);
    }
    if force_flags && !wrote_flags {
        items.push(format!("FLAGS {}", flags_list(&msg.flags)).into_bytes());
    }
    out.extend_from_slice(format!("* {seq} FETCH (").as_bytes());
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push(b' ');
        }
        out.extend_from_slice(item);
    }
    out.extend_from_slice(b")\r\n");
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::imap::parser::{Parser, parse_fetch_atts};

    const MAIL: &[u8] = b"From: \"Li Na\" <li@example.com>\r\n\
To: alice@example.test\r\n\
Subject: Hello\r\n\
Message-ID: <m1@example.com>\r\n\
Content-Type: multipart/mixed; boundary=\"b\"\r\n\
\r\n\
--b\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
hi\r\n\
--b\r\n\
Content-Type: image/png\r\n\
Content-ID: <logo@x>\r\n\
Content-Disposition: inline; filename=\"logo.png\"\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
iVBORw==\r\n\
--b--\r\n";

    fn message() -> StoredMessage {
        StoredMessage {
            uid: 7,
            flags: [r"\Seen".to_owned()].into_iter().collect(),
            internal_date: DateTime::parse_from_rfc3339("2026-12-05T08:09:10+08:00").unwrap(),
            raw: Arc::from(MAIL),
        }
    }

    fn fetch(items: &[u8]) -> String {
        let mut p = Parser::new(items, &[]);
        let atts = parse_fetch_atts(&mut p).unwrap();
        let mut out = Vec::new();
        push_fetch(&mut out, 3, &message(), &atts, false);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn renders_client_header_fetch_and_body() {
        let text = fetch(
            b"(UID FLAGS RFC822.SIZE INTERNALDATE BODY.PEEK[HEADER.FIELDS (SUBJECT MESSAGE-ID)])",
        );
        assert!(
            text.starts_with("* 3 FETCH (UID 7 FLAGS (\\Seen) RFC822.SIZE "),
            "{text}"
        );
        assert!(
            text.contains("INTERNALDATE \"05-Dec-2026 08:09:10 +0800\""),
            "{text}"
        );
        assert!(
            text.contains("BODY[HEADER.FIELDS (SUBJECT MESSAGE-ID)] {48}\r\nSubject: Hello\r\nMessage-ID: <m1@example.com>\r\n\r\n)"),
            "{text}"
        );

        let part = fetch(b"(BODY.PEEK[2.MIME] BODY[1]<0.1>)");
        assert!(part.contains("BODY[2.MIME] {"), "{part}");
        assert!(part.contains("BODY[1]<0> {1}\r\nh"), "{part}");
    }

    #[test]
    fn renders_envelope_and_bodystructure() {
        let text = fetch(b"(ENVELOPE BODYSTRUCTURE)");
        assert!(
            text.contains("((\"Li Na\" NIL \"li\" \"example.com\"))"),
            "{text}"
        );
        assert!(text.contains("\"<m1@example.com>\")"), "{text}");
        assert!(
            text.contains(
                "(\"TEXT\" \"PLAIN\" (\"CHARSET\" \"utf-8\") NIL NIL \"7BIT\" 2 1 NIL NIL NIL NIL)"
            ),
            "{text}"
        );
        assert!(
            text.contains("\"<logo@x>\" NIL \"BASE64\" 8 NIL (\"INLINE\" (\"FILENAME\" \"logo.png\")) NIL NIL) \"MIXED\" (\"BOUNDARY\" \"b\") NIL NIL NIL)"),
            "{text}"
        );
    }
}
