//! 极简 MIME 解析：给 IMAP 的 `BODYSTRUCTURE` / `ENVELOPE` / `BODY[部件]` 与 `SEARCH` 文本匹配用。
//!
//! 只做服务器端需要的事：切分信头与正文、展开折行、按 boundary 拆 multipart、
//! 解码 RFC 2047 编码词与 Base64 / Quoted-Printable 正文。

use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use encoding_rs::Encoding;

/// 嵌套层数上限，防止恶意构造的邮件把递归撑爆。
const MAX_DEPTH: usize = 16;

/// 一个信头字段。
#[derive(Clone, Debug)]
pub(crate) struct HeaderField<'a> {
    /// 字段名（保持原样大小写）。
    pub name: String,
    /// 整个字段的原文（含折行与行尾），`HEADER.FIELDS` 原样返回。
    pub raw: &'a [u8],
    /// 展开折行、去掉首尾空白后的值。
    pub value: Vec<u8>,
}

/// `Content-Type` 解析结果，类型与子类型统一小写。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ContentType {
    pub mime_type: String,
    pub subtype: String,
    pub params: Vec<(String, String)>,
}

impl ContentType {
    fn default_text() -> ContentType {
        ContentType {
            mime_type: "text".into(),
            subtype: "plain".into(),
            params: vec![("charset".into(), "us-ascii".into())],
        }
    }

    fn default_message() -> ContentType {
        ContentType {
            mime_type: "message".into(),
            subtype: "rfc822".into(),
            params: Vec::new(),
        }
    }

    pub fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// 邮件或其中一个 MIME 部件。
#[derive(Clone, Debug)]
pub(crate) struct MimePart<'a> {
    /// 信头原文（含结尾空行）。
    pub header: &'a [u8],
    /// 信头之后的全部内容。
    pub body: &'a [u8],
    pub fields: Vec<HeaderField<'a>>,
    pub ctype: ContentType,
    /// multipart 的子部件。
    pub children: Vec<MimePart<'a>>,
    /// `message/rfc822` 内嵌的邮件。
    pub message: Option<Box<MimePart<'a>>>,
}

impl<'a> MimePart<'a> {
    /// 解析整封邮件。
    pub fn parse(raw: &'a [u8]) -> MimePart<'a> {
        Self::parse_with(raw, false, 0)
    }

    fn parse_with(raw: &'a [u8], digest_child: bool, depth: usize) -> MimePart<'a> {
        let (header, body) = split_header_body(raw);
        let fields = parse_fields(header);
        let ctype = fields
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case("content-type"))
            .map(|f| parse_content_type(&f.value))
            .filter(|ct| !ct.mime_type.is_empty() && !ct.subtype.is_empty())
            .unwrap_or_else(|| {
                if digest_child {
                    ContentType::default_message()
                } else {
                    ContentType::default_text()
                }
            });
        let mut children = Vec::new();
        let mut message = None;
        if depth < MAX_DEPTH {
            if ctype.mime_type == "multipart" {
                if let Some(boundary) = ctype.param("boundary").filter(|b| !b.is_empty()) {
                    let digest = ctype.subtype == "digest";
                    for chunk in split_multipart(body, boundary.as_bytes()) {
                        children.push(Self::parse_with(chunk, digest, depth + 1));
                    }
                }
            } else if ctype.mime_type == "message" && ctype.subtype == "rfc822" {
                message = Some(Box::new(Self::parse_with(body, false, depth + 1)));
            }
        }
        MimePart {
            header,
            body,
            fields,
            ctype,
            children,
            message,
        }
    }

    /// 第一个同名字段的值。
    pub fn field(&self, name: &str) -> Option<&[u8]> {
        self.fields
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(name))
            .map(|f| f.value.as_slice())
    }

    /// 真正有子部件的 multipart（拆不出部件的按单部件处理）。
    pub fn is_multipart(&self) -> bool {
        self.ctype.mime_type == "multipart" && !self.children.is_empty()
    }

    /// 按 IMAP 部件编号（如 `[2, 1]`）定位部件。
    pub fn resolve(&self, path: &[u32]) -> Option<&MimePart<'a>> {
        let Some((&first, rest)) = path.split_first() else {
            return Some(self);
        };
        let idx = usize::try_from(first).ok()?.checked_sub(1)?;
        let container = match &self.message {
            Some(inner) => inner.as_ref(),
            None => self,
        };
        let next = if container.is_multipart() {
            container.children.get(idx)?
        } else if idx == 0 {
            container
        } else {
            return None;
        };
        if rest.is_empty() {
            Some(next)
        } else {
            next.resolve(rest)
        }
    }

    /// 解码 Content-Transfer-Encoding 后的正文字节。
    pub fn decoded_body(&self) -> Vec<u8> {
        let encoding = self
            .field("content-transfer-encoding")
            .map(|v| String::from_utf8_lossy(v).trim().to_ascii_lowercase())
            .unwrap_or_default();
        match encoding.as_str() {
            "base64" => decode_base64_lenient(self.body),
            "quoted-printable" => decode_quoted_printable(self.body, false),
            _ => self.body.to_vec(),
        }
    }

    /// 把全部文本部件（非附件）的正文解码成字符串拼起来，给 SEARCH BODY / TEXT 用。
    pub fn collect_text(&self, out: &mut String) {
        if let Some(inner) = &self.message {
            out.push_str(&decode_header_text(inner.header));
            inner.collect_text(out);
            return;
        }
        if self.is_multipart() {
            for child in &self.children {
                child.collect_text(out);
            }
            return;
        }
        let is_attachment = self.field("content-disposition").is_some_and(|v| {
            String::from_utf8_lossy(v)
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("attachment")
        });
        if self.ctype.mime_type == "text" && !is_attachment {
            let bytes = self.decoded_body();
            out.push_str(&decode_charset(&bytes, self.ctype.param("charset")));
            out.push('\n');
        }
    }
}

/// 把邮件切成信头（含结尾空行）与正文。
pub(crate) fn split_header_body(raw: &[u8]) -> (&[u8], &[u8]) {
    if raw.starts_with(b"\r\n") {
        return raw.split_at(2);
    }
    if raw.starts_with(b"\n") {
        return raw.split_at(1);
    }
    let mut pos = 0;
    while let Some(rel) = raw[pos..].iter().position(|&b| b == b'\n') {
        let next = pos + rel + 1;
        if raw[next..].starts_with(b"\r\n") {
            return raw.split_at(next + 2);
        }
        if raw[next..].starts_with(b"\n") {
            return raw.split_at(next + 1);
        }
        pos = next;
    }
    (raw, &[])
}

/// 解析信头里的全部字段（含折行）。
pub(crate) fn parse_fields(header: &[u8]) -> Vec<HeaderField<'_>> {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0;
    while pos < header.len() {
        let end = header[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(header.len(), |rel| pos + rel + 1);
        let line = trim_eol(&header[pos..end]);
        if line.is_empty() {
            break;
        }
        if matches!(line[0], b' ' | b'\t') {
            if let Some(last) = spans.last_mut() {
                last.1 = end;
            }
        } else {
            spans.push((pos, end));
        }
        pos = end;
    }
    spans
        .into_iter()
        .filter_map(|(start, end)| {
            let raw = &header[start..end];
            let colon = raw.iter().position(|&b| b == b':')?;
            let name = String::from_utf8_lossy(&raw[..colon]).trim().to_owned();
            if name.is_empty() {
                return None;
            }
            let mut value = Vec::with_capacity(raw.len() - colon);
            for &b in &raw[colon + 1..] {
                if b != b'\r' && b != b'\n' {
                    value.push(b);
                }
            }
            let value = trim_bytes(&value).to_vec();
            Some(HeaderField { name, raw, value })
        })
        .collect()
}

fn trim_eol(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn trim_bytes(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |p| p + 1);
    &bytes[start..end]
}

/// 只保留（或排除）指定名字的字段，原样拼接并补结尾空行（`BODY[HEADER.FIELDS (...)]`）。
pub(crate) fn filter_header(header: &[u8], names: &[String], exclude: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for field in parse_fields(header) {
        let listed = names.iter().any(|n| n.eq_ignore_ascii_case(&field.name));
        if listed != exclude {
            out.extend_from_slice(field.raw);
            if !field.raw.ends_with(b"\n") {
                out.extend_from_slice(b"\r\n");
            }
        }
    }
    out.extend_from_slice(b"\r\n");
    out
}

/// 解析 `Content-Type` / `Content-Disposition` 这类「值; 参数=值」字段。
pub(crate) fn parse_content_type(value: &[u8]) -> ContentType {
    let text = String::from_utf8_lossy(value);
    let mut pieces = split_params(&text).into_iter();
    let head = pieces.next().unwrap_or_default();
    let (mime_type, subtype) = head
        .split_once('/')
        .map(|(t, s)| (t.trim().to_ascii_lowercase(), s.trim().to_ascii_lowercase()))
        .unwrap_or_default();
    ContentType {
        mime_type,
        subtype,
        params: pieces.filter_map(|p| parse_param(&p)).collect(),
    }
}

/// 解析 `Content-Disposition`：返回（类型, 参数）。
pub(crate) fn parse_disposition(value: &[u8]) -> (String, Vec<(String, String)>) {
    let text = String::from_utf8_lossy(value);
    let mut pieces = split_params(&text).into_iter();
    let kind = pieces
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    (kind, pieces.filter_map(|p| parse_param(&p)).collect())
}

fn split_params(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in text.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => {
                current.push(ch);
                escaped = true;
            }
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            ';' if !in_quotes => out.push(std::mem::take(&mut current)),
            _ => current.push(ch),
        }
    }
    out.push(current);
    out.into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_param(piece: &str) -> Option<(String, String)> {
    let (name, value) = piece.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let value = value.trim();
    let value = match value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        Some(inner) => unescape_quoted(inner),
        None => value.to_owned(),
    };
    Some((name.to_owned(), value))
}

fn unescape_quoted(inner: &str) -> String {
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
    out
}

/// 按 boundary 拆 multipart 正文，返回每个部件的原文（含部件信头）。
fn split_multipart<'a>(body: &'a [u8], boundary: &[u8]) -> Vec<&'a [u8]> {
    let mut delimiter = b"--".to_vec();
    delimiter.extend_from_slice(boundary);
    let mut parts = Vec::new();
    let mut current: Option<usize> = None;
    let mut closed = false;
    let mut pos = 0;
    while pos < body.len() {
        let next = body[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(body.len(), |rel| pos + rel + 1);
        let line = trim_eol(&body[pos..next]);
        if let Some(rest) = line.strip_prefix(delimiter.as_slice()) {
            let is_close = rest.starts_with(b"--");
            let tail = if is_close { &rest[2..] } else { rest };
            if tail.iter().all(|&b| b == b' ' || b == b'\t') {
                if let Some(start) = current {
                    // 分隔行前面的换行属于分隔符，不算部件内容。
                    let mut end = pos;
                    if end >= start + 2 && body[..end].ends_with(b"\r\n") {
                        end -= 2;
                    } else if end > start && body[..end].ends_with(b"\n") {
                        end -= 1;
                    }
                    parts.push(&body[start..end.max(start)]);
                }
                if is_close {
                    closed = true;
                    break;
                }
                current = Some(next);
            }
        }
        pos = next;
    }
    if !closed && let Some(start) = current.filter(|&s| s <= body.len()) {
        parts.push(&body[start..]);
    }
    parts
}

/// 宽松的 Base64 解码：忽略空白与非法字符、补齐与否都接受。
pub(crate) fn decode_base64_lenient(input: &[u8]) -> Vec<u8> {
    let cleaned: Vec<u8> = input
        .iter()
        .copied()
        .filter(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/')
        .collect();
    // 余 1 个字符凑不成字节，丢掉。
    let mut len = cleaned.len();
    if len % 4 == 1 {
        len -= 1;
    }
    STANDARD_NO_PAD.decode(&cleaned[..len]).unwrap_or_default()
}

/// Quoted-Printable 解码；`underscore_space` 用于 RFC 2047 的 Q 编码。
pub(crate) fn decode_quoted_printable(input: &[u8], underscore_space: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let b = input[i];
        if b == b'=' {
            if input[i + 1..].starts_with(b"\r\n") {
                i += 3;
                continue;
            }
            if input[i + 1..].starts_with(b"\n") {
                i += 2;
                continue;
            }
            if let (Some(h), Some(l)) = (
                input.get(i + 1).and_then(|c| (*c as char).to_digit(16)),
                input.get(i + 2).and_then(|c| (*c as char).to_digit(16)),
            ) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
            out.push(b);
        } else if b == b'_' && underscore_space {
            out.push(b' ');
        } else {
            out.push(b);
        }
        i += 1;
    }
    out
}

/// 按声明的字符集解码；未知字符集先试 UTF-8，再按 GB18030。
pub(crate) fn decode_charset(bytes: &[u8], charset: Option<&str>) -> String {
    if let Some(label) = charset
        && let Some(enc) = Encoding::for_label(label.trim().as_bytes())
    {
        return enc.decode(bytes).0.into_owned();
    }
    bytes_to_string(bytes)
}

fn bytes_to_string(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_owned(),
        Err(_) => encoding_rs::GB18030.decode(bytes).0.into_owned(),
    }
}

/// 解码信头文本：RFC 2047 编码词（相邻编码词之间的空白忽略），原始 8 位字节按 UTF-8 / GB18030。
pub(crate) fn decode_header_text(value: &[u8]) -> String {
    let text = bytes_to_string(value);
    let mut out = String::with_capacity(text.len());
    let mut pending: Option<(String, Vec<u8>)> = None;
    let mut rest = text.as_str();
    loop {
        let Some(start) = rest.find("=?") else {
            flush_pending(&mut out, &mut pending);
            out.push_str(rest);
            break;
        };
        let (before, after) = rest.split_at(start);
        match parse_encoded_word(after) {
            Some((charset, bytes, used)) => {
                let only_space = before.chars().all(char::is_whitespace);
                if !(only_space && pending.is_some()) {
                    flush_pending(&mut out, &mut pending);
                    out.push_str(before);
                }
                match &mut pending {
                    Some((cs, buf)) if cs.eq_ignore_ascii_case(&charset) => {
                        buf.extend_from_slice(&bytes);
                    }
                    _ => {
                        flush_pending(&mut out, &mut pending);
                        pending = Some((charset, bytes));
                    }
                }
                rest = &after[used..];
            }
            None => {
                flush_pending(&mut out, &mut pending);
                out.push_str(before);
                out.push_str("=?");
                rest = &after[2..];
            }
        }
    }
    out
}

fn flush_pending(out: &mut String, pending: &mut Option<(String, Vec<u8>)>) {
    if let Some((charset, bytes)) = pending.take() {
        out.push_str(&decode_charset(&bytes, Some(&charset)));
    }
}

/// 解析 `=?charset?B|Q?text?=`，返回（字符集, 解码后字节, 消耗的长度）。
fn parse_encoded_word(s: &str) -> Option<(String, Vec<u8>, usize)> {
    let inner = s.strip_prefix("=?")?;
    let q1 = inner.find('?')?;
    let charset = inner[..q1].split('*').next().unwrap_or_default();
    let after_charset = &inner[q1 + 1..];
    let mut chars = after_charset.chars();
    let enc = chars.next()?.to_ascii_uppercase();
    if chars.next()? != '?' {
        return None;
    }
    let text_start = &after_charset[2..];
    let end = text_start.find("?=")?;
    let encoded = &text_start[..end];
    if encoded.contains(char::is_whitespace) || charset.is_empty() {
        return None;
    }
    let bytes = match enc {
        'B' => decode_base64_lenient(encoded.as_bytes()),
        'Q' => decode_quoted_printable(encoded.as_bytes(), true),
        _ => return None,
    };
    let used = 2 + q1 + 1 + 2 + end + 2;
    Some((charset.to_owned(), bytes, used))
}

/// 地址列表里的一个地址（给 ENVELOPE 用，保留原始文本，不解码编码词）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EnvelopeAddress {
    pub name: Option<String>,
    pub mailbox: String,
    pub host: Option<String>,
}

/// 粗略解析 RFC 5322 地址列表：`名字 <a@b>`、`"引号, 名字" <a@b>`、裸地址，以及组语法。
pub(crate) fn parse_address_list(value: &[u8]) -> Vec<EnvelopeAddress> {
    let text = String::from_utf8_lossy(value);
    let mut items = Vec::new();
    let mut current = String::new();
    let (mut in_quotes, mut in_angle, mut comment_depth, mut escaped) = (false, false, 0u32, false);
    for ch in text.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => {
                escaped = true;
                current.push(ch);
            }
            '"' if comment_depth == 0 => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            '<' if !in_quotes && comment_depth == 0 => {
                in_angle = true;
                current.push(ch);
            }
            '>' if !in_quotes && comment_depth == 0 => {
                in_angle = false;
                current.push(ch);
            }
            '(' if !in_quotes => comment_depth += 1,
            ')' if !in_quotes && comment_depth > 0 => comment_depth -= 1,
            _ if comment_depth > 0 => {}
            ',' | ';' if !in_quotes && !in_angle => items.push(std::mem::take(&mut current)),
            ':' if !in_quotes && !in_angle => current.clear(),
            _ => current.push(ch),
        }
    }
    items.push(current);
    items
        .into_iter()
        .filter_map(|item| parse_one_address(item.trim()))
        .collect()
}

fn parse_one_address(item: &str) -> Option<EnvelopeAddress> {
    if item.is_empty() {
        return None;
    }
    let (name, addr) = match (item.rfind('<'), item.rfind('>')) {
        (Some(lt), Some(gt)) if lt < gt => {
            let name = item[..lt].trim();
            let name = name
                .strip_prefix('"')
                .and_then(|n| n.strip_suffix('"'))
                .map_or_else(|| name.to_owned(), unescape_quoted);
            (
                (!name.is_empty()).then_some(name),
                item[lt + 1..gt].trim().to_owned(),
            )
        }
        _ => (None, item.to_owned()),
    };
    if addr.is_empty() {
        return None;
    }
    let (mailbox, host) = match addr.rsplit_once('@') {
        Some((m, h)) => (m.to_owned(), Some(h.to_owned())),
        None => (addr, None),
    };
    Some(EnvelopeAddress {
        name,
        mailbox,
        host,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &[u8] = b"From: =?UTF-8?B?5byg5Lyf?= <zhang@example.cn>\r\n\
Subject: =?UTF-8?B?5ZGo5Lya?=\r\n =?UTF-8?B?57qq6KaB?=\r\n\
Content-Type: multipart/mixed; boundary=\"b1\"\r\n\
\r\n\
preamble\r\n\
--b1\r\n\
Content-Type: text/plain; charset=gbk\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
1tzLxA==\r\n\
--b1\r\n\
Content-Type: application/pdf; name=\"a.pdf\"\r\n\
Content-Disposition: attachment; filename=\"a.pdf\"\r\n\
\r\n\
PDF\r\n\
--b1--\r\n";

    #[test]
    fn parses_multipart_tree_and_decodes_text() {
        let part = MimePart::parse(SAMPLE);
        assert!(part.is_multipart());
        assert_eq!(part.children.len(), 2);
        assert_eq!(part.children[1].body, b"PDF");
        assert_eq!(part.resolve(&[2]).unwrap().body, b"PDF");
        assert!(part.resolve(&[3]).is_none());
        assert_eq!(
            decode_header_text(part.field("subject").unwrap()),
            "周会纪要"
        );
        let mut text = String::new();
        part.collect_text(&mut text);
        assert!(text.contains("周四"), "{text}");
    }

    #[test]
    fn filters_header_fields_and_parses_addresses() {
        let (header, _) = split_header_body(SAMPLE);
        let filtered = filter_header(header, &["SUBJECT".into()], false);
        assert!(filtered.starts_with(b"Subject: "));
        assert!(filtered.ends_with(b"\r\n\r\n"));
        assert!(!filtered.windows(5).any(|w| w == b"From:"));

        let addrs =
            parse_address_list(b"\"Li, Na\" <li@example.com>, bob@example.test, Group: c@d.e;");
        assert_eq!(addrs.len(), 3);
        assert_eq!(addrs[0].name.as_deref(), Some("Li, Na"));
        assert_eq!(addrs[1].mailbox, "bob");
        assert_eq!(addrs[2].host.as_deref(), Some("d.e"));
    }

    #[test]
    fn decodes_q_words_and_qp_bodies() {
        assert_eq!(decode_header_text(b"=?utf-8?Q?=F0=9F=8E=84_Hi?="), "🎄 Hi");
        assert_eq!(decode_quoted_printable(b"a=3Db=\r\nc", false), b"a=bc");
        assert_eq!(decode_base64_lenient(b"5Lit\r\n5paH"), "中文".as_bytes());
    }
}
