//! SMTP 异步发信客户端与 RFC 5322 / MIME 邮件构造器。
//!
//! - 支持 SMTPS（465 直接 TLS）、STARTTLS（587 明文升级）与本地测试明文；
//! - 自动识别服务端 `EHLO` 能力，按需选择 `AUTH PLAIN` 或 `AUTH LOGIN`；
//! - 生成符合 RFC 5322 / RFC 2047 / RFC 2231 的纯文本及带附件 `multipart/mixed` 原始邮件，
//!   发信成功后同一份原文可直接交给 IMAP `APPEND` 保存到服务器“已发送”。

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ring::rand::{SecureRandom, SystemRandom};
use rustls_pki_types::ServerName;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use crate::model::{Address, Security, ServerConfig};
use crate::oauth::xoauth2_sasl_b64;
use crate::tls::{configure_tcp_keepalive, tls_connector};

/// SMTP 流式发送大附件时的分块大小（32 KiB），按无进展超时计时。
const SMTP_CHUNK_BYTES: usize = 32 * 1024;

/// SMTP 认证方式。
#[derive(Clone, Copy, Debug)]
pub enum SmtpAuth<'a> {
    Password(&'a str),
    XOAuth2(&'a str),
}

/// 单封待发送的邮件附件（`content_id` 非空时作为 `multipart/related` 内嵌资源）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutgoingAttachment {
    pub filename: String,
    pub mime_type: String,
    pub data: Vec<u8>,
    /// 内嵌图片（`cid:`）的 Content-ID（不含尖括号）；普通附件为 `None`。
    pub content_id: Option<String>,
}

/// 可选的 RFC 6047 iMIP 日历部分（用于发送会议邀请 `REQUEST`、回复 `REPLY` 或取消 `CANCEL`）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CalendarMimePart {
    /// 如 `REQUEST` / `REPLY` / `CANCEL`。
    pub method: String,
    /// 符合 RFC 5545 的完整 `VCALENDAR` 文本。
    pub ics_content: String,
}

/// 一封待发送的邮件。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutgoingMessage {
    pub from: Address,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub subject: String,
    pub body_text: String,
    /// 可选的 HTML 正文；非空时自动构造 `multipart/alternative`（同时携带 `text/plain` 与 `text/html`）。
    pub body_html: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Option<String>,
    pub attachments: Vec<OutgoingAttachment>,
    /// 可选 iMIP 日历部分（自动按 `multipart/alternative` 中的 `text/calendar; method=...` 封装）。
    pub calendar_part: Option<CalendarMimePart>,
}

/// 发信成功后的回执：包含生成的 `Message-ID` 与完整 RFC 5322 原文（供保存到已发送）。
#[derive(Clone, Debug)]
pub struct SentReceipt {
    pub message_id: String,
    pub raw_rfc5322: Vec<u8>,
}

/// 解析收件人输入框（支持中英文逗号、分号分隔，支持 `张三 <a@b.com>` 或裸地址 `a@b.com`）。
pub fn parse_recipient_input(input: &str) -> Result<Vec<Address>> {
    let mut out = Vec::new();
    for raw in split_recipients(input) {
        let item = raw.trim();
        if item.is_empty() {
            continue;
        }
        let addr = parse_single_recipient(item)?;
        out.push(addr);
    }
    Ok(out)
}

fn split_recipients(input: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_quotes = false;
    let mut start = 0usize;
    for (idx, ch) in input.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ',' | ';' | '，' | '；' | '\n' if !in_quotes => {
                out.push(&input[start..idx]);
                start = idx + ch.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&input[start..]);
    out
}

fn parse_single_recipient(item: &str) -> Result<Address> {
    if let (Some(lt), Some(gt)) = (item.rfind('<'), item.rfind('>'))
        && lt < gt
    {
        let email = item[lt + 1..gt].trim();
        validate_email(email)?;
        let name = item[..lt].trim().trim_matches('"').trim();
        return Ok(Address::new(name, email));
    }
    let email = item.trim().trim_matches('"').trim();
    validate_email(email)?;
    Ok(Address::new("", email))
}

fn validate_email(email: &str) -> Result<()> {
    if email.contains(['\r', '\n', ' ']) {
        bail!("邮箱地址格式无效：{email}");
    }
    let Some((local, domain)) = email.split_once('@') else {
        bail!("邮箱地址缺少 @：{email}");
    };
    if local.is_empty() || domain.is_empty() || !domain.contains('.') {
        bail!("邮箱地址不完整：{email}");
    }
    Ok(())
}

/// 根据文件扩展名猜测常见 MIME 类型。
pub fn guess_mime_type(filename: &str) -> &'static str {
    let ext = filename
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "txt" | "log" | "md" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "7z" => "application/x-7z-compressed",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "ics" => "text/calendar",
        _ => "application/octet-stream",
    }
}

/// 将 [`OutgoingMessage`] 编码为完整的 RFC 5322 / MIME 原文，返回 `(Message-ID, 原始字节)`。
pub fn build_mime_message(msg: &OutgoingMessage) -> Result<SentReceipt> {
    validate_email(&msg.from.email)?;
    if msg.to.is_empty() && msg.cc.is_empty() && msg.bcc.is_empty() {
        bail!("请至少填写一位收件人");
    }
    for addr in msg.to.iter().chain(&msg.cc).chain(&msg.bcc) {
        validate_email(&addr.email)?;
    }

    let domain = msg
        .from
        .email
        .split_once('@')
        .map_or("mini-mail.local", |(_, d)| d);
    let message_id = generate_message_id(domain);
    let date = chrono::Local::now().to_rfc2822();

    let mut raw = String::with_capacity(msg.body_text.len() + 512);
    raw.push_str(&format!("From: {}\r\n", format_header_address(&msg.from)));
    if !msg.to.is_empty() {
        let to: Vec<String> = msg.to.iter().map(format_header_address).collect();
        raw.push_str(&format!("To: {}\r\n", to.join(", ")));
    }
    if !msg.cc.is_empty() {
        let cc: Vec<String> = msg.cc.iter().map(format_header_address).collect();
        raw.push_str(&format!("Cc: {}\r\n", cc.join(", ")));
    }
    // Bcc 按 RFC 5322 规定绝不写入邮件头，仅用于 SMTP RCPT TO。
    raw.push_str(&format!(
        "Subject: {}\r\n",
        encode_header_text(&msg.subject)
    ));
    raw.push_str(&format!("Date: {date}\r\n"));
    raw.push_str(&format!("Message-ID: <{message_id}>\r\n"));
    if let Some(irt) = msg.in_reply_to.as_deref().filter(|s| !s.trim().is_empty()) {
        raw.push_str(&format!("In-Reply-To: {}\r\n", wrap_angle_id(irt)));
    }
    if let Some(refs) = msg.references.as_deref().filter(|s| !s.trim().is_empty()) {
        raw.push_str(&format!("References: {}\r\n", sanitize_header_line(refs)));
    }
    raw.push_str("MIME-Version: 1.0\r\n");
    raw.push_str("X-Mailer: mini-mail/0.1\r\n");

    let normalized_body = msg.body_text.replace("\r\n", "\n").replace('\n', "\r\n");
    let normalized_html = msg
        .body_html
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.replace("\r\n", "\n").replace('\n', "\r\n"));

    let (inline_atts, regular_atts): (Vec<&OutgoingAttachment>, Vec<&OutgoingAttachment>) =
        if normalized_html.is_some() {
            msg.attachments.iter().partition(|a| {
                a.content_id
                    .as_deref()
                    .is_some_and(|c| !c.trim().is_empty())
            })
        } else {
            (Vec::new(), msg.attachments.iter().collect())
        };

    let write_html_or_related = |out: &mut String, html: &str, inlines: &[&OutgoingAttachment]| {
        if inlines.is_empty() {
            out.push_str("Content-Type: text/html; charset=utf-8\r\n");
            out.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
            out.push_str(&wrap_base64(html.as_bytes()));
            out.push_str("\r\n");
            return;
        }
        let rel_boundary = format!("----=_mini_mail_rel_{}", random_hex(12));
        out.push_str(&format!(
            "Content-Type: multipart/related; type=\"text/html\"; boundary=\"{rel_boundary}\"\r\n\r\n"
        ));
        out.push_str(&format!("--{rel_boundary}\r\n"));
        out.push_str("Content-Type: text/html; charset=utf-8\r\n");
        out.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
        out.push_str(&wrap_base64(html.as_bytes()));
        out.push_str("\r\n");
        for att in inlines {
            let safe_name = sanitize_header_line(&att.filename);
            let encoded_name = encode_header_text(&safe_name);
            let rfc2231_name = percent_encode_utf8(&safe_name);
            let mime = if att.mime_type.trim().is_empty() {
                guess_mime_type(&safe_name)
            } else {
                att.mime_type.trim()
            };
            let cid = att
                .content_id
                .as_deref()
                .map(sanitize_header_line)
                .unwrap_or_default();
            out.push_str(&format!("--{rel_boundary}\r\n"));
            out.push_str(&format!(
                "Content-Type: {mime}; name=\"{encoded_name}\"\r\n"
            ));
            out.push_str(&format!(
                "Content-Disposition: inline; filename=\"{encoded_name}\"; filename*=UTF-8''{rfc2231_name}\r\n"
            ));
            out.push_str(&format!("Content-ID: {}\r\n", wrap_angle_id(&cid)));
            out.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
            out.push_str(&wrap_base64(&att.data));
            out.push_str("\r\n");
        }
        out.push_str(&format!("--{rel_boundary}--\r\n"));
    };

    let write_body_part = |out: &mut String,
                           plain: &str,
                           html: Option<&str>,
                           inlines: &[&OutgoingAttachment],
                           cal: Option<&CalendarMimePart>| {
        if html.is_some() || cal.is_some() {
            let alt_boundary = format!("----=_mini_mail_alt_{}", random_hex(12));
            out.push_str(&format!(
                "Content-Type: multipart/alternative; boundary=\"{alt_boundary}\"\r\n\r\n"
            ));
            out.push_str(&format!("--{alt_boundary}\r\n"));
            out.push_str("Content-Type: text/plain; charset=utf-8\r\n");
            out.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
            out.push_str(&wrap_base64(plain.as_bytes()));
            out.push_str("\r\n");
            if let Some(html) = html {
                out.push_str(&format!("--{alt_boundary}\r\n"));
                write_html_or_related(out, html, inlines);
            }
            if let Some(cal_part) = cal {
                let method = sanitize_header_line(&cal_part.method).to_ascii_uppercase();
                let method = if method.is_empty() {
                    "REQUEST".to_owned()
                } else {
                    method
                };
                out.push_str(&format!("--{alt_boundary}\r\n"));
                out.push_str(&format!(
                    "Content-Type: text/calendar; charset=\"utf-8\"; method={method}\r\n"
                ));
                out.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
                out.push_str(&wrap_base64(cal_part.ics_content.as_bytes()));
                out.push_str("\r\n");
            }
            out.push_str(&format!("--{alt_boundary}--\r\n"));
        } else {
            out.push_str("Content-Type: text/plain; charset=utf-8\r\n");
            out.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
            out.push_str(&wrap_base64(plain.as_bytes()));
        }
    };

    if regular_atts.is_empty() {
        write_body_part(
            &mut raw,
            &normalized_body,
            normalized_html.as_deref(),
            &inline_atts,
            msg.calendar_part.as_ref(),
        );
    } else {
        let boundary = format!("----=_mini_mail_{}", random_hex(12));
        raw.push_str(&format!(
            "Content-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\r\n"
        ));
        raw.push_str(&format!("--{boundary}\r\n"));
        write_body_part(
            &mut raw,
            &normalized_body,
            normalized_html.as_deref(),
            &inline_atts,
            msg.calendar_part.as_ref(),
        );
        raw.push_str("\r\n");

        for att in &regular_atts {
            let safe_name = sanitize_header_line(&att.filename);
            let encoded_name = encode_header_text(&safe_name);
            let rfc2231_name = percent_encode_utf8(&safe_name);
            let mime = if att.mime_type.trim().is_empty() {
                guess_mime_type(&safe_name)
            } else {
                att.mime_type.trim()
            };
            raw.push_str(&format!("--{boundary}\r\n"));
            raw.push_str(&format!(
                "Content-Type: {mime}; name=\"{encoded_name}\"\r\n"
            ));
            raw.push_str(&format!(
                "Content-Disposition: attachment; filename=\"{encoded_name}\"; filename*=UTF-8''{rfc2231_name}\r\n"
            ));
            raw.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
            raw.push_str(&wrap_base64(&att.data));
            raw.push_str("\r\n");
        }
        raw.push_str(&format!("--{boundary}--\r\n"));
    }

    Ok(SentReceipt {
        message_id,
        raw_rfc5322: raw.into_bytes(),
    })
}

/// 转义纯文本中的 HTML 特殊字符。
fn escape_html_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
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
    out
}

/// 清洗被引用/转发的原邮件 HTML：
/// - 若存在 `<body>...</body>` 仅提取正文内部片段，避免嵌套 `<html>/<head>`；
/// - 剥离 `<script>`、`<iframe>`、`<object>`、`<embed>`、`<applet>`、`<form>`、`<base>`、`<meta>`、`<link>`；
/// - 移除所有 `on*` 事件属性与 `javascript:` / `vbscript:` / `data:text/html` 危险协议链接。
pub fn sanitize_quoted_html(raw: &str) -> String {
    let body_slice = extract_body_inner(raw);
    let lower_bytes = body_slice.as_bytes();
    let mut out = String::with_capacity(body_slice.len());
    let mut i = 0usize;
    let mut skip_until_tag: Option<&'static str> = None;

    while i < body_slice.len() {
        if let Some(end_tag) = skip_until_tag {
            if let Some(rel) = find_ascii_ci(&body_slice[i..], end_tag) {
                let after = i + rel + end_tag.len();
                if let Some(gt) = body_slice[after..].find('>') {
                    i = after + gt + 1;
                } else {
                    i = body_slice.len();
                }
                skip_until_tag = None;
            } else {
                break;
            }
            continue;
        }
        if lower_bytes[i] != b'<' {
            let next_lt = body_slice[i..]
                .find('<')
                .map_or(body_slice.len(), |p| i + p);
            out.push_str(&body_slice[i..next_lt]);
            i = next_lt;
            continue;
        }
        // HTML 注释直接跳过
        if body_slice[i..].starts_with("<!--") {
            if let Some(end) = body_slice[i + 4..].find("-->") {
                i = i + 4 + end + 3;
            } else {
                break;
            }
            continue;
        }
        let Some(tag_end_rel) = find_tag_end(&body_slice[i..]) else {
            break;
        };
        let tag_raw = &body_slice[i..i + tag_end_rel + 1];
        i += tag_end_rel + 1;

        let inner = tag_raw[1..tag_raw.len() - 1].trim();
        if inner.is_empty() || inner.starts_with('!') || inner.starts_with('?') {
            continue;
        }
        let is_closing = inner.starts_with('/');
        let name_start = if is_closing { 1 } else { 0 };
        let rest = inner[name_start..].trim_start();
        let name_end = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(rest.len());
        let tag_name = rest[..name_end].to_ascii_lowercase();
        let attrs_raw = &rest[name_end..];

        match tag_name.as_str() {
            "script" => {
                if !is_closing {
                    skip_until_tag = Some("</script");
                }
                continue;
            }
            "iframe" => {
                if !is_closing {
                    skip_until_tag = Some("</iframe");
                }
                continue;
            }
            "object" => {
                if !is_closing {
                    skip_until_tag = Some("</object");
                }
                continue;
            }
            "applet" => {
                if !is_closing {
                    skip_until_tag = Some("</applet");
                }
                continue;
            }
            "head" | "title" => {
                if !is_closing {
                    skip_until_tag = Some(if tag_name == "head" {
                        "</head"
                    } else {
                        "</title"
                    });
                }
                continue;
            }
            "embed" | "form" | "input" | "button" | "textarea" | "select" | "meta" | "base"
            | "link" | "html" | "body" => {
                continue;
            }
            _ => {}
        }

        if is_closing {
            out.push_str("</");
            out.push_str(&tag_name);
            out.push('>');
        } else {
            let self_closing = attrs_raw.trim_end().ends_with('/');
            let attr_part = if self_closing {
                attrs_raw.trim_end().trim_end_matches('/')
            } else {
                attrs_raw
            };
            let cleaned_attrs = sanitize_tag_attrs(attr_part);
            out.push('<');
            out.push_str(&tag_name);
            if !cleaned_attrs.is_empty() {
                out.push(' ');
                out.push_str(&cleaned_attrs);
            }
            if self_closing {
                out.push_str(" />");
            } else {
                out.push('>');
            }
        }
    }
    out
}

/// 将用户输入的纯文本回复/转发说明与清洗后的原邮件 HTML 组合成完整 HTML 正文。
pub fn build_reply_html(reply_text: &str, quote_header: &str, original_html: &str) -> String {
    let mut html = String::with_capacity(reply_text.len() + original_html.len() + 320);
    html.push_str("<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head><body>");
    html.push_str("<div style=\"font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', 'Microsoft YaHei', sans-serif; font-size: 14px; line-height: 1.6;\">");
    for (idx, line) in reply_text.replace("\r\n", "\n").split('\n').enumerate() {
        if idx > 0 {
            html.push_str("<br>");
        }
        html.push_str(&escape_html_text(line));
    }
    html.push_str("</div>");
    let cleaned = sanitize_quoted_html(original_html);
    if !cleaned.trim().is_empty() {
        html.push_str("<div style=\"margin-top: 16px; color: #57606a; font-size: 12px;\">");
        for (idx, line) in quote_header.replace("\r\n", "\n").split('\n').enumerate() {
            if idx > 0 {
                html.push_str("<br>");
            }
            html.push_str(&escape_html_text(line));
        }
        html.push_str("</div>");
        html.push_str(
            "<blockquote style=\"margin: 8px 0 0 0; padding: 0 0 0 12px; border-left: 3px solid #d0d7de;\">",
        );
        html.push_str(&cleaned);
        html.push_str("</blockquote>");
    }
    html.push_str("</body></html>");
    html
}

fn extract_body_inner(raw: &str) -> &str {
    let Some(body_open) = find_ascii_ci(raw, "<body") else {
        return raw;
    };
    let Some(gt_rel) = find_tag_end(&raw[body_open..]) else {
        return raw;
    };
    let start = body_open + gt_rel + 1;
    let end = find_ascii_ci(&raw[start..], "</body").map_or(raw.len(), |p| start + p);
    &raw[start..end]
}

fn find_ascii_ci(haystack: &str, needle_lower: &str) -> Option<usize> {
    let nb = needle_lower.as_bytes();
    if nb.is_empty() || haystack.len() < nb.len() {
        return None;
    }
    let hb = haystack.as_bytes();
    for i in 0..=hb.len() - nb.len() {
        if hb[i..i + nb.len()]
            .iter()
            .zip(nb.iter())
            .all(|(&a, &b)| a.to_ascii_lowercase() == b)
            && haystack.is_char_boundary(i)
        {
            return Some(i);
        }
    }
    None
}

fn find_tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (idx, b) in s.bytes().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(idx),
            None => {}
        }
    }
    None
}

fn sanitize_tag_attrs(attrs: &str) -> String {
    let bytes = attrs.as_bytes();
    let mut i = 0usize;
    let mut out = Vec::new();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = &attrs[name_start..i];
        if name.is_empty() {
            i += 1;
            continue;
        }
        let name_lower = name.to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let value = if i < bytes.len() && bytes[i] == b'=' {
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
                let val = &attrs[vstart..i];
                if i < bytes.len() {
                    i += 1;
                }
                Some((Some(q as char), val))
            } else {
                let vstart = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                Some((None, &attrs[vstart..i]))
            }
        } else {
            None
        };

        // 剥离所有 on* 事件属性（onclick/onload/onerror 等）与 srcdoc。
        if name_lower.starts_with("on") || name_lower == "srcdoc" {
            continue;
        }
        if let Some((q, val)) = value {
            let compact: String = val
                .chars()
                .filter(|c| !c.is_ascii_control() && !c.is_whitespace())
                .collect::<String>()
                .to_ascii_lowercase();
            let is_url_attr = matches!(
                name_lower.as_str(),
                "href" | "src" | "xlink:href" | "action" | "formaction" | "poster" | "background"
            );
            if is_url_attr
                && (compact.starts_with("javascript:")
                    || compact.starts_with("vbscript:")
                    || compact.starts_with("data:text/html"))
            {
                continue;
            }
            if name_lower == "style"
                && (compact.contains("expression(") || compact.contains("javascript:"))
            {
                continue;
            }
            let quote_char = q.unwrap_or('"');
            out.push(format!("{name}={quote_char}{val}{quote_char}"));
        } else {
            out.push(name.to_owned());
        }
    }
    out.join(" ")
}

/// 在后台独立线程上同步调用的发信入口（密码/授权码认证）。
pub fn send_mail_blocking(
    server: &ServerConfig,
    login: &str,
    secret: &str,
    msg: &OutgoingMessage,
    timeout: Duration,
) -> Result<SentReceipt> {
    send_mail_blocking_with_auth(server, login, SmtpAuth::Password(secret), msg, timeout)
}

/// 在后台独立线程上同步调用的发信入口（支持密码或 `XOAUTH2`）。
pub fn send_mail_blocking_with_auth(
    server: &ServerConfig,
    login: &str,
    auth: SmtpAuth<'_>,
    msg: &OutgoingMessage,
    timeout: Duration,
) -> Result<SentReceipt> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建发信异步运行时失败")?;
    runtime.block_on(send_mail_with_auth(server, login, auth, msg, timeout))
}

/// 通过 SMTP 发送邮件（密码/授权码认证）。
pub async fn send_mail(
    server: &ServerConfig,
    login: &str,
    secret: &str,
    msg: &OutgoingMessage,
    timeout: Duration,
) -> Result<SentReceipt> {
    send_mail_with_auth(server, login, SmtpAuth::Password(secret), msg, timeout).await
}

/// 通过 SMTP 发送邮件（支持 TLS / STARTTLS / 明文、AUTH PLAIN / LOGIN / XOAUTH2 与 RFC 5321 点填充）。
pub async fn send_mail_with_auth(
    server: &ServerConfig,
    login: &str,
    auth: SmtpAuth<'_>,
    msg: &OutgoingMessage,
    timeout: Duration,
) -> Result<SentReceipt> {
    let receipt = build_mime_message(msg)?;
    let recipients = collect_envelope_recipients(msg);
    if recipients.is_empty() {
        bail!("请至少填写一位有效收件人");
    }
    deliver(
        server,
        login,
        auth,
        &msg.from.email,
        &recipients,
        &receipt.raw_rfc5322,
        timeout,
    )
    .await?;
    Ok(receipt)
}

/// 邮件正文和结束标记已经发出、但没拿到服务器的最终确认：邮件**可能已经投递**，调用方不要自动重发。
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct DeliveryUncertain(pub String);

/// 错误链里是否有 [`DeliveryUncertain`]（邮件可能已经发出）。
pub fn is_delivery_uncertain(err: &anyhow::Error) -> bool {
    err.downcast_ref::<DeliveryUncertain>().is_some()
        || err
            .chain()
            .any(|cause| cause.downcast_ref::<DeliveryUncertain>().is_some())
}

/// 按调用方给的信封发送一封已经编码好的原始邮件：`MAIL FROM` 用 `mail_from`，
/// `RCPT TO` 逐个用 `recipients`（含密送）；`raw_message` 原样作为 `DATA`（自动点填充）。
///
/// 给 mail-server 转发客户端用 [`build_mime_message`] 生成的 MIME 用。密送只出现在信封里，
/// 调用方要保证 `raw_message` 里没有 `Bcc` 头。失败时：
/// - 投递前（连接、认证、收件人被拒、`DATA` 被拒等）失败：普通错误，可以安全重试；
/// - 结束标记发出后没拿到确认：[`DeliveryUncertain`]，邮件可能已经发出，不要自动重发。
pub async fn send_raw_mail_with_auth(
    server: &ServerConfig,
    login: &str,
    auth: SmtpAuth<'_>,
    mail_from: &str,
    recipients: &[String],
    raw_message: &[u8],
    timeout: Duration,
) -> Result<()> {
    validate_email(mail_from.trim())?;
    let recipients: Vec<String> = {
        let mut seen = HashSet::new();
        recipients
            .iter()
            .map(|r| r.trim().to_owned())
            .filter(|r| !r.is_empty() && seen.insert(r.to_ascii_lowercase()))
            .collect()
    };
    if recipients.is_empty() {
        bail!("请至少填写一位有效收件人");
    }
    for rcpt in &recipients {
        validate_email(rcpt)?;
    }
    if raw_message.is_empty() {
        bail!("邮件内容为空");
    }
    deliver(
        server,
        login,
        auth,
        mail_from.trim(),
        &recipients,
        raw_message,
        timeout,
    )
    .await
}

/// 建立 SMTP 连接（TLS / STARTTLS / 明文）并完成一次投递。
async fn deliver(
    server: &ServerConfig,
    login: &str,
    auth: SmtpAuth<'_>,
    mail_from: &str,
    recipients: &[String],
    raw_message: &[u8],
    timeout: Duration,
) -> Result<()> {
    let host = server.host.trim();
    if host.is_empty() || server.port == 0 {
        bail!("SMTP 服务器配置不完整");
    }

    let tcp = tokio::time::timeout(timeout, TcpStream::connect((host, server.port)))
        .await
        .map_err(|_| anyhow!("连接 SMTP 服务器 {host}:{} 超时", server.port))?
        .with_context(|| format!("无法连接 SMTP 服务器 {host}:{}", server.port))?;
    configure_tcp_keepalive(&tcp);

    match server.security {
        Security::Tls => {
            let connector = tls_connector()?;
            let tls = tokio::time::timeout(timeout, connector.connect(server_name(host)?, tcp))
                .await
                .map_err(|_| anyhow!("SMTP TLS 握手超时"))?
                .context("SMTP TLS 握手失败")?;
            smtp_session(
                BufReader::new(tls),
                login,
                auth,
                mail_from,
                recipients,
                raw_message,
                false,
                timeout,
            )
            .await
        }
        Security::StartTls => {
            let mut reader = BufReader::new(tcp);
            let _ = expect_code(&mut reader, 220, "欢迎语", timeout).await?;
            let _ = send_cmd(&mut reader, "EHLO mini-mail.local", 250, "EHLO", timeout).await?;
            let _ = send_cmd(&mut reader, "STARTTLS", 220, "STARTTLS", timeout).await?;
            let tcp = reader.into_inner();
            let connector = tls_connector()?;
            let tls = tokio::time::timeout(timeout, connector.connect(server_name(host)?, tcp))
                .await
                .map_err(|_| anyhow!("SMTP STARTTLS 握手超时"))?
                .context("SMTP STARTTLS 升级失败")?;
            smtp_session(
                BufReader::new(tls),
                login,
                auth,
                mail_from,
                recipients,
                raw_message,
                true,
                timeout,
            )
            .await
        }
        Security::None => {
            smtp_session(
                BufReader::new(tcp),
                login,
                auth,
                mail_from,
                recipients,
                raw_message,
                false,
                timeout,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn smtp_session<S>(
    mut reader: BufReader<S>,
    login: &str,
    auth: SmtpAuth<'_>,
    mail_from: &str,
    recipients: &[String],
    raw_message: &[u8],
    after_starttls: bool,
    io_timeout: Duration,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if !after_starttls {
        let _ = expect_code(&mut reader, 220, "欢迎语", io_timeout).await?;
    }
    let ehlo_lines = send_cmd(&mut reader, "EHLO mini-mail.local", 250, "EHLO", io_timeout).await?;

    // RFC 1870：发信前检查服务器 EHLO 声明的 SIZE 上限，避免白传几十 MB 后被拒。
    if let Some(max_size) = parse_ehlo_size(&ehlo_lines)
        && max_size > 0
        && raw_message.len() as u64 > max_size
    {
        let actual_mb = raw_message.len() as f64 / (1024.0 * 1024.0);
        let limit_mb = max_size as f64 / (1024.0 * 1024.0);
        bail!(
            "邮件编码后体积（{actual_mb:.1} MB）超过服务器限制（{limit_mb:.1} MB），请精简附件后再发送"
        );
    }

    match auth {
        SmtpAuth::Password(secret) if !login.trim().is_empty() && !secret.is_empty() => {
            let caps = ehlo_lines.join("\n").to_ascii_uppercase();
            if caps.contains("AUTH") && caps.contains("LOGIN") && !caps.contains("PLAIN") {
                auth_login(&mut reader, login, secret, io_timeout).await?;
            } else {
                // 优先 AUTH PLAIN；若服务端不支持（504），自动回退 AUTH LOGIN。
                let plain_bytes = format!("\0{login}\0{secret}");
                let b64 = STANDARD.encode(plain_bytes.as_bytes());
                let (code, text) =
                    send_cmd_any(&mut reader, &format!("AUTH PLAIN {b64}"), io_timeout).await?;
                if code == 235 {
                    // 认证通过
                } else if code == 504 {
                    auth_login(&mut reader, login, secret, io_timeout).await?;
                } else {
                    bail!("SMTP 认证失败（{code}）：{text}");
                }
            }
        }
        SmtpAuth::XOAuth2(token) if !login.trim().is_empty() && !token.is_empty() => {
            let b64 = xoauth2_sasl_b64(login, token);
            let (code, text) =
                send_cmd_any(&mut reader, &format!("AUTH XOAUTH2 {b64}"), io_timeout).await?;
            if code == 334 {
                // 服务器返回错误挑战，发送空行获取最终 535 错误文本。
                let (err_code, err_text) = send_cmd_any(&mut reader, "", io_timeout).await?;
                bail!("SMTP XOAUTH2 认证失败（{err_code}）：{err_text}");
            }
            if code != 235 {
                bail!("SMTP XOAUTH2 认证失败（{code}）：{text}");
            }
        }
        _ => {}
    }

    let _ = send_cmd(
        &mut reader,
        &format!("MAIL FROM:<{mail_from}>"),
        250,
        "MAIL FROM",
        io_timeout,
    )
    .await?;

    for rcpt in recipients {
        let (code, text) =
            send_cmd_any(&mut reader, &format!("RCPT TO:<{rcpt}>"), io_timeout).await?;
        if code != 250 && code != 251 {
            bail!("服务器拒绝收件人 {rcpt}（{code}）：{text}");
        }
    }

    let _ = send_cmd(&mut reader, "DATA", 354, "DATA", io_timeout).await?;

    // 按块流式写出正文，每块只要有进展即刷新无进展超时，大附件不再受限于整个会话固定时长。
    let stuffed = dot_stuff(raw_message);
    write_all_progress(&mut reader, &stuffed, io_timeout)
        .await
        .context("写入邮件正文失败")?;
    if !stuffed.ends_with(b"\r\n") {
        write_all_progress(&mut reader, b"\r\n", io_timeout).await?;
    }
    // 结束标记写到一半断开时，服务器可能已经收全，同样按「可能已发送」处理。
    if let Err(err) = write_all_progress(&mut reader, b".\r\n", io_timeout).await {
        return Err(DeliveryUncertain(format!(
            "结束邮件正文传输失败（邮件可能已发送，请检查“已发送”后再决定是否重发）：{err:#}"
        ))
        .into());
    }

    // 结束标记 `.\r\n` 已经发完，此时超时说明服务器可能已经投递成功，明确提示用户避免误重发。
    match tokio::time::timeout(io_timeout, read_smtp_reply(&mut reader, io_timeout)).await {
        Ok(Ok((250, _))) => {}
        Ok(Ok((code, lines))) => {
            bail!("SMTP 提交邮件失败（{code}）：{}", lines.join(" "));
        }
        Ok(Err(err)) => {
            return Err(DeliveryUncertain(format!(
                "邮件正文已发出但读取提交确认失败（邮件可能已发送，请检查“已发送”后再决定是否重发）：{err:#}"
            ))
            .into());
        }
        Err(_) => {
            return Err(DeliveryUncertain(
                "邮件正文已发送，但等待服务器最终确认超时（邮件可能已发送，请检查“已发送”后再决定是否重发）"
                    .into(),
            )
            .into());
        }
    }

    let _ = write_all_progress(&mut reader, b"QUIT\r\n", Duration::from_secs(3)).await;
    Ok(())
}

async fn write_all_progress<S>(
    reader: &mut BufReader<S>,
    data: &[u8],
    io_timeout: Duration,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    for chunk in data.chunks(SMTP_CHUNK_BYTES) {
        tokio::time::timeout(io_timeout, reader.get_mut().write_all(chunk))
            .await
            .map_err(|_| anyhow!("向 SMTP 服务器发送数据超时（无进展）"))??;
    }
    tokio::time::timeout(io_timeout, reader.get_mut().flush())
        .await
        .map_err(|_| anyhow!("刷新 SMTP 发送缓冲超时"))??;
    Ok(())
}

/// 解析 EHLO 响应中的 RFC 1870 `SIZE <bytes>` 最大邮件体积声明。
fn parse_ehlo_size(ehlo_lines: &[String]) -> Option<u64> {
    for line in ehlo_lines {
        let mut tokens = line.split_whitespace();
        if let Some(first) = tokens.next()
            && first.eq_ignore_ascii_case("SIZE")
            && let Some(val) = tokens.next()
            && let Ok(bytes) = val.parse::<u64>()
        {
            return Some(bytes);
        }
    }
    None
}

async fn auth_login<S>(
    reader: &mut BufReader<S>,
    login: &str,
    secret: &str,
    io_timeout: Duration,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let _ = send_cmd(reader, "AUTH LOGIN", 334, "AUTH LOGIN", io_timeout).await?;
    let user_b64 = STANDARD.encode(login.as_bytes());
    let _ = send_cmd(reader, &user_b64, 334, "AUTH LOGIN 用户名", io_timeout).await?;
    let pass_b64 = STANDARD.encode(secret.as_bytes());
    let _ = send_cmd(reader, &pass_b64, 235, "AUTH LOGIN 密码", io_timeout).await?;
    Ok(())
}

async fn send_cmd<S>(
    reader: &mut BufReader<S>,
    cmd: &str,
    expected: u16,
    stage: &str,
    io_timeout: Duration,
) -> Result<Vec<String>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_line(reader, cmd, io_timeout).await?;
    expect_code(reader, expected, stage, io_timeout).await
}

async fn send_cmd_any<S>(
    reader: &mut BufReader<S>,
    cmd: &str,
    io_timeout: Duration,
) -> Result<(u16, String)>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_line(reader, cmd, io_timeout).await?;
    let (code, lines) = read_smtp_reply(reader, io_timeout).await?;
    Ok((code, lines.join(" ")))
}

async fn write_line<S>(reader: &mut BufReader<S>, cmd: &str, io_timeout: Duration) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut wire = Vec::with_capacity(cmd.len() + 2);
    wire.extend_from_slice(cmd.as_bytes());
    wire.extend_from_slice(b"\r\n");
    write_all_progress(reader, &wire, io_timeout).await
}

async fn expect_code<S>(
    reader: &mut BufReader<S>,
    expected: u16,
    stage: &str,
    io_timeout: Duration,
) -> Result<Vec<String>>
where
    S: AsyncRead + Unpin,
{
    let (code, lines) = read_smtp_reply(reader, io_timeout).await?;
    if code == expected {
        Ok(lines)
    } else {
        bail!("SMTP {stage} 失败（{code}）：{}", lines.join(" "))
    }
}

async fn read_smtp_reply<S>(
    reader: &mut BufReader<S>,
    io_timeout: Duration,
) -> Result<(u16, Vec<String>)>
where
    S: AsyncRead + Unpin,
{
    let mut lines = Vec::new();
    for _ in 0..64 {
        let mut line = String::new();
        let n = tokio::time::timeout(io_timeout, reader.read_line(&mut line))
            .await
            .map_err(|_| anyhow!("等待 SMTP 响应超时"))?
            .context("读取 SMTP 响应失败")?;
        if n == 0 {
            bail!("SMTP 服务器提前断开连接");
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.len() < 3 {
            bail!("SMTP 响应格式异常：{trimmed}");
        }
        let code = trimmed[..3]
            .parse::<u16>()
            .map_err(|_| anyhow!("SMTP 状态码无效：{trimmed}"))?;
        let text = trimmed.get(4..).unwrap_or("").trim().to_owned();
        lines.push(text);
        if trimmed.as_bytes().get(3) != Some(&b'-') {
            return Ok((code, lines));
        }
    }
    bail!("SMTP 多行响应过长")
}

/// RFC 5321 §4.5.2 点填充：行首的 `.` 改为 `..`，防止正文中的孤立句点提前结束 DATA。
fn dot_stuff(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 16);
    let mut at_line_start = true;
    for &b in raw {
        if at_line_start && b == b'.' {
            out.push(b'.');
        }
        out.push(b);
        at_line_start = b == b'\n';
    }
    out
}

fn collect_envelope_recipients(msg: &OutgoingMessage) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for addr in msg.to.iter().chain(&msg.cc).chain(&msg.bcc) {
        let lower = addr.email.trim().to_ascii_lowercase();
        if !lower.is_empty() && seen.insert(lower) {
            out.push(addr.email.trim().to_owned());
        }
    }
    out
}

fn format_header_address(addr: &Address) -> String {
    match addr
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => format!("{} <{}>", encode_header_text(name), addr.email.trim()),
        None => addr.email.trim().to_owned(),
    }
}

fn encode_header_text(text: &str) -> String {
    let cleaned = sanitize_header_line(text);
    if cleaned.is_ascii() {
        return cleaned;
    }
    format!("=?UTF-8?B?{}?=", STANDARD.encode(cleaned.as_bytes()))
}

fn sanitize_header_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ").trim().to_owned()
}

fn wrap_angle_id(id: &str) -> String {
    let trimmed = sanitize_header_line(id);
    if trimmed.starts_with('<') && trimmed.ends_with('>') {
        trimmed
    } else {
        format!("<{trimmed}>")
    }
}

fn wrap_base64(bytes: &[u8]) -> String {
    let encoded = STANDARD.encode(bytes);
    let mut out = String::with_capacity(encoded.len() + encoded.len() / 38);
    for (i, chunk) in encoded.as_bytes().chunks(76).enumerate() {
        if i > 0 {
            out.push_str("\r\n");
        }
        out.push_str(std::str::from_utf8(chunk).unwrap_or(""));
    }
    out
}

fn percent_encode_utf8(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn generate_message_id(domain: &str) -> String {
    let ts = chrono::Utc::now().timestamp_millis();
    format!("{ts}.{}@{domain}", random_hex(8))
}

fn random_hex(len_bytes: usize) -> String {
    let mut bytes = vec![0u8; len_bytes];
    let rng = SystemRandom::new();
    let _ = rng.fill(&mut bytes);
    let mut out = String::with_capacity(len_bytes * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn server_name(host: &str) -> Result<ServerName<'static>> {
    ServerName::try_from(host.trim().to_owned()).map_err(|_| anyhow!("无效的 SMTP 主机名：{host}"))
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    use super::*;
    use crate::mime::parse_message_full;

    #[test]
    fn builds_and_roundtrips_chinese_mime_with_attachment_and_hides_bcc() {
        let msg = OutgoingMessage {
            from: Address::new("李雷", "lilei@example.com"),
            to: vec![Address::new("韩梅梅", "han@example.com")],
            cc: vec![Address::new("", "cc@example.com")],
            bcc: vec![Address::new("", "secret@example.com")],
            subject: "Re: 项目进度与附件".into(),
            body_text: "你好，\n.这一行以句点开头\n请查收附件。".into(),
            body_html: None,
            in_reply_to: Some("orig-1@example.com".into()),
            references: Some("<orig-1@example.com>".into()),
            attachments: vec![OutgoingAttachment {
                filename: "季度报告.pdf".into(),
                mime_type: "application/pdf".into(),
                data: b"%PDF-1.4 sample".to_vec(),
                content_id: None,
            }],
            calendar_part: None,
        };

        let receipt = build_mime_message(&msg).unwrap();
        let raw_text = String::from_utf8_lossy(&receipt.raw_rfc5322);
        assert!(!raw_text.contains("secret@example.com"));
        assert!(raw_text.contains("In-Reply-To: <orig-1@example.com>"));

        let (headers, body, parts, _preview) = parse_message_full(&receipt.raw_rfc5322);
        assert_eq!(headers.subject, "Re: 项目进度与附件");
        assert_eq!(headers.from.unwrap().short(), "李雷");
        assert_eq!(
            body.text.as_deref().unwrap().replace("\r\n", "\n"),
            msg.body_text
        );
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].filename, "季度报告.pdf");
        assert_eq!(parts[0].data, b"%PDF-1.4 sample");
    }

    #[test]
    fn parses_mixed_chinese_and_english_recipients() {
        let list = parse_recipient_input("张三 <z@ex.com>，lisi@ex.com; 王五 <w@ex.com>").unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].short(), "张三");
        assert_eq!(list[1].email, "lisi@ex.com");
        assert_eq!(list[2].email, "w@ex.com");
        assert!(parse_recipient_input("not-an-email").is_err());
    }

    #[tokio::test]
    async fn smtp_sends_with_auth_and_dot_stuffing_against_local_mock() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let (tx, rx) = tokio::sync::oneshot::channel::<(Vec<String>, String)>();
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(sock);
            reader
                .get_mut()
                .write_all(b"220 mock-smtp ready\r\n")
                .await
                .unwrap();
            let mut rcpts = Vec::new();
            let mut data_buf = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                let trimmed = line.trim();
                let upper = trimmed.to_ascii_uppercase();
                if upper.starts_with("EHLO") {
                    reader
                        .get_mut()
                        .write_all(b"250-mock\r\n250 AUTH PLAIN LOGIN\r\n")
                        .await
                        .unwrap();
                } else if upper.starts_with("AUTH PLAIN") {
                    reader
                        .get_mut()
                        .write_all(b"235 2.7.0 Auth OK\r\n")
                        .await
                        .unwrap();
                } else if upper.starts_with("MAIL FROM:") {
                    reader.get_mut().write_all(b"250 OK\r\n").await.unwrap();
                } else if upper.starts_with("RCPT TO:") {
                    rcpts.push(trimmed.to_owned());
                    reader.get_mut().write_all(b"250 OK\r\n").await.unwrap();
                } else if upper == "DATA" {
                    reader
                        .get_mut()
                        .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                        .await
                        .unwrap();
                    loop {
                        let mut dline = String::new();
                        if reader.read_line(&mut dline).await.unwrap() == 0 {
                            break;
                        }
                        if dline == ".\r\n" {
                            break;
                        }
                        data_buf.push_str(&dline);
                    }
                    reader
                        .get_mut()
                        .write_all(b"250 2.0.0 Queued\r\n")
                        .await
                        .unwrap();
                } else if upper == "QUIT" {
                    reader.get_mut().write_all(b"221 Bye\r\n").await.unwrap();
                    break;
                }
            }
            let _ = tx.send((rcpts, data_buf));
        });

        let server = ServerConfig {
            host: "127.0.0.1".into(),
            port,
            security: Security::None,
        };
        let msg = OutgoingMessage {
            from: Address::new("测试", "me@mock.local"),
            to: vec![Address::new("", "to@mock.local")],
            cc: vec![Address::new("", "cc@mock.local")],
            bcc: vec![Address::new("", "bcc@mock.local")],
            subject: "SMTP 端到端测试".into(),
            body_text: "正文第一行\n.单独句点测试\n结束".into(),
            ..OutgoingMessage::default()
        };

        let receipt = send_mail(&server, "me@mock.local", "pw", &msg, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(!receipt.message_id.is_empty());

        let (rcpts, data) = rx.await.unwrap();
        assert_eq!(rcpts.len(), 3);
        assert!(rcpts.iter().any(|r| r.contains("bcc@mock.local")));
        // Message-ID 形如 `<时间戳.随机十六进制@mock.local>`，随机部分恰好以 `bcc` 结尾时也会
        // 「包含」密送地址，所以先去掉这一行再检查（否则约 1/4096 的概率误报）。
        let without_message_id: Vec<&str> = data
            .lines()
            .filter(|line| !line.to_ascii_lowercase().starts_with("message-id:"))
            .collect();
        assert!(!without_message_id.join("\n").contains("bcc@mock.local"));
    }

    #[tokio::test]
    async fn smtp_checks_ehlo_size_limit_and_reports_ambiguous_post_data_timeout() {
        // 1. 服务器声明 SIZE 64，邮件远超 64 字节时在 MAIL FROM 前提前拒绝。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv1 = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(sock);
            let _ = reader.get_mut().write_all(b"220 ready\r\n").await;
            let mut line = String::new();
            let _ = reader.read_line(&mut line).await;
            let _ = reader
                .get_mut()
                .write_all(b"250-mock\r\n250 SIZE 64\r\n")
                .await;
        });

        let server = ServerConfig {
            host: "127.0.0.1".into(),
            port,
            security: Security::None,
        };
        let msg = OutgoingMessage {
            from: Address::new("", "me@mock.local"),
            to: vec![Address::new("", "to@mock.local")],
            subject: "大邮件".into(),
            body_text: "x".repeat(200),
            ..OutgoingMessage::default()
        };
        let err = send_mail(&server, "", "", &msg, Duration::from_secs(3))
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("超过服务器限制"),
            "应因 EHLO SIZE 超限被拒，实际错误：{err:#}"
        );
        srv1.abort();

        // 2. DATA 结束发送 `.\r\n` 后服务器迟迟不回 250：提示「可能已发送」。
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        let srv2 = tokio::spawn(async move {
            let (sock, _) = listener2.accept().await.unwrap();
            let mut reader = BufReader::new(sock);
            let _ = reader.get_mut().write_all(b"220 ready\r\n").await;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    break;
                }
                let upper = line.trim().to_ascii_uppercase();
                if upper.starts_with("EHLO")
                    || upper.starts_with("MAIL FROM")
                    || upper.starts_with("RCPT TO")
                {
                    let _ = reader.get_mut().write_all(b"250 OK\r\n").await;
                } else if upper == "DATA" {
                    let _ = reader.get_mut().write_all(b"354 Go ahead\r\n").await;
                    loop {
                        let mut d = String::new();
                        if reader.read_line(&mut d).await.unwrap_or(0) == 0 || d == ".\r\n" {
                            break;
                        }
                    }
                    // 故意卡住不回 250，触发 DATA 提交后的超时提示。
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        });

        let server2 = ServerConfig {
            host: "127.0.0.1".into(),
            port: port2,
            security: Security::None,
        };
        let err2 = send_mail(&server2, "", "", &msg, Duration::from_millis(250))
            .await
            .unwrap_err();
        assert!(
            format!("{err2:#}").contains("可能已发送"),
            "DATA 结束等待确认超时应提示可能已发送，实际：{err2:#}"
        );
        assert!(
            is_delivery_uncertain(&err2),
            "DATA 提交后超时应标记为 DeliveryUncertain"
        );
        assert!(!is_delivery_uncertain(&err), "SIZE 超限不算可能已发送");
        srv2.abort();
    }

    #[tokio::test]
    async fn send_raw_uses_given_envelope_and_keeps_message_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel::<(String, Vec<String>, String)>();
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(sock);
            let _ = reader.get_mut().write_all(b"220 ready\r\n").await;
            let mut mail_from = String::new();
            let mut rcpts = Vec::new();
            let mut data = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim().to_owned();
                let upper = trimmed.to_ascii_uppercase();
                if upper.starts_with("EHLO") {
                    let _ = reader
                        .get_mut()
                        .write_all(b"250-mock\r\n250 AUTH PLAIN\r\n")
                        .await;
                } else if upper.starts_with("AUTH PLAIN") {
                    let _ = reader.get_mut().write_all(b"235 OK\r\n").await;
                } else if upper.starts_with("MAIL FROM:") {
                    mail_from = trimmed;
                    let _ = reader.get_mut().write_all(b"250 OK\r\n").await;
                } else if upper.starts_with("RCPT TO:") {
                    rcpts.push(trimmed);
                    let _ = reader.get_mut().write_all(b"250 OK\r\n").await;
                } else if upper == "DATA" {
                    let _ = reader.get_mut().write_all(b"354 Go ahead\r\n").await;
                    loop {
                        let mut d = String::new();
                        if reader.read_line(&mut d).await.unwrap_or(0) == 0 || d == ".\r\n" {
                            break;
                        }
                        data.push_str(&d);
                    }
                    let _ = reader.get_mut().write_all(b"250 Queued\r\n").await;
                } else if upper == "QUIT" {
                    let _ = reader.get_mut().write_all(b"221 Bye\r\n").await;
                    break;
                }
            }
            let _ = tx.send((mail_from, rcpts, data));
        });

        let server = ServerConfig {
            host: "127.0.0.1".into(),
            port,
            security: Security::None,
        };
        let raw = b"From: me@mock.local\r\nTo: to@mock.local\r\nSubject: raw\r\n\r\n.leading dot\r\nbody\r\n";
        let recipients = vec![
            "to@mock.local".to_owned(),
            "secret@mock.local".to_owned(),
            "TO@mock.local".to_owned(),
        ];
        send_raw_mail_with_auth(
            &server,
            "me@mock.local",
            SmtpAuth::Password("pw"),
            "me@mock.local",
            &recipients,
            raw,
            Duration::from_secs(5),
        )
        .await
        .unwrap();

        let (mail_from, rcpts, data) = rx.await.unwrap();
        assert!(mail_from.contains("<me@mock.local>"), "{mail_from}");
        // 大小写不同的同一地址只投一次；密送只在信封里。
        assert_eq!(rcpts.len(), 2, "{rcpts:?}");
        assert!(rcpts.iter().any(|r| r.contains("secret@mock.local")));
        assert!(!data.contains("secret@mock.local"));
        // 以句点开头的行经过点填充，服务器收到的是 `..leading dot`。
        assert!(data.contains("..leading dot"), "{data}");

        // 信封不合法时在连接前就报错。
        let err = send_raw_mail_with_auth(
            &server,
            "",
            SmtpAuth::Password("pw"),
            "me@mock.local",
            &[],
            raw,
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("收件人"), "{err:#}");
    }

    #[test]
    fn builds_multipart_alternative_html_with_and_without_attachments_and_sanitizes_quote() {
        let dirty = r#"<html><head><title>x</title></head><body><p onclick="evil()">你好 <b>世界</b></p><script>alert(1)</script><iframe src="https://evil.test"></iframe><a href="javascript:alert(2)">坏链</a><a href="https://example.com">好链</a></body></html>"#;
        let html = build_reply_html("收到，谢谢！\n明天见", "2026-12-14 李雷 写道：", dirty);
        assert!(html.contains("收到，谢谢！<br>明天见"));
        assert!(html.contains("<b>世界</b>"));
        assert!(html.contains("https://example.com"));
        assert!(!html.contains("<script"));
        assert!(!html.contains("<iframe"));
        assert!(!html.contains("onclick"));
        assert!(!html.contains("javascript:"));

        // 1. 不带附件时生成 multipart/alternative。
        let msg = OutgoingMessage {
            from: Address::new("我", "me@example.com"),
            to: vec![Address::new("李雷", "lilei@example.com")],
            subject: "Re: 方案评审".into(),
            body_text: "收到，谢谢！".into(),
            body_html: Some(html.clone()),
            ..OutgoingMessage::default()
        };
        let receipt = build_mime_message(&msg).unwrap();
        let (_, parsed, _, _) = parse_message_full(&receipt.raw_rfc5322);
        assert!(
            parsed
                .text
                .as_deref()
                .unwrap_or("")
                .contains("收到，谢谢！")
        );
        assert!(parsed.html.as_deref().unwrap_or("").contains("<b>世界</b>"));

        // 2. 带附件时外层为 multipart/mixed，内层嵌套 multipart/alternative。
        let msg_att = OutgoingMessage {
            attachments: vec![OutgoingAttachment {
                filename: "方案.pdf".into(),
                mime_type: "application/pdf".into(),
                data: b"%PDF-1.4".to_vec(),
                content_id: None,
            }],
            ..msg.clone()
        };
        let receipt_att = build_mime_message(&msg_att).unwrap();
        let (_, parsed_att, _, _) = parse_message_full(&receipt_att.raw_rfc5322);
        assert!(
            parsed_att
                .text
                .as_deref()
                .unwrap_or("")
                .contains("收到，谢谢！")
        );
        assert!(
            parsed_att
                .html
                .as_deref()
                .unwrap_or("")
                .contains("<b>世界</b>")
        );
        assert_eq!(parsed_att.attachments.len(), 1);
        assert_eq!(parsed_att.attachments[0].filename, "方案.pdf");

        // 3. 同时含内嵌 cid 图片与普通附件时，外层 mixed，内层 alternative -> related + inline cid。
        let msg_rel = OutgoingMessage {
            body_html: Some("<p>看图 <img src=\"cid:shot-1@mini-mail\"></p>".into()),
            attachments: vec![
                OutgoingAttachment {
                    filename: "screenshot.png".into(),
                    mime_type: "image/png".into(),
                    data: vec![0x89, b'P', b'N', b'G', 1, 2, 3],
                    content_id: Some("shot-1@mini-mail".into()),
                },
                OutgoingAttachment {
                    filename: "说明.txt".into(),
                    mime_type: "text/plain".into(),
                    data: b"hello".to_vec(),
                    content_id: None,
                },
            ],
            ..msg
        };
        let receipt_rel = build_mime_message(&msg_rel).unwrap();
        let raw_rel = String::from_utf8_lossy(&receipt_rel.raw_rfc5322);
        assert!(raw_rel.contains("multipart/related"));
        assert!(raw_rel.contains("Content-ID: <shot-1@mini-mail>"));
        let (_, parsed_rel, parts_rel, _) = parse_message_full(&receipt_rel.raw_rfc5322);
        assert!(
            parsed_rel
                .html
                .as_deref()
                .unwrap_or("")
                .contains("cid:shot-1@mini-mail")
        );
        assert!(parts_rel.iter().any(|p| p.inline
            && p.content_id.as_deref() == Some("shot-1@mini-mail")
            && p.data == vec![0x89, b'P', b'N', b'G', 1, 2, 3]));
        assert!(
            parts_rel
                .iter()
                .any(|p| !p.inline && p.filename == "说明.txt" && p.data == b"hello")
        );
    }

    #[test]
    fn builds_and_roundtrips_imip_calendar_invite_and_reply() {
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REPLY\r\nBEGIN:VEVENT\r\nUID:imip-rt-1@test\r\nDTSTART:20261217T070000Z\r\nDTEND:20261217T080000Z\r\nSUMMARY:架构评审\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let msg = OutgoingMessage {
            from: Address::new("李雷", "lilei@example.com"),
            to: vec![Address::new("韩梅梅", "han@example.com")],
            subject: "已接受：架构评审".into(),
            body_text: "我已接受本次会议邀请。".into(),
            calendar_part: Some(CalendarMimePart {
                method: "REPLY".into(),
                ics_content: ics.into(),
            }),
            ..OutgoingMessage::default()
        };
        let receipt = build_mime_message(&msg).unwrap();
        let raw_str = String::from_utf8_lossy(&receipt.raw_rfc5322);
        assert!(raw_str.contains("text/calendar; charset=\"utf-8\"; method=REPLY"));
        let (_, body, parts, _) = parse_message_full(&receipt.raw_rfc5322);
        assert!(body.text.as_deref().unwrap_or("").contains("已接受"));
        let cal_part = parts
            .iter()
            .find(|p| {
                p.mime_type
                    .to_ascii_lowercase()
                    .starts_with("text/calendar")
            })
            .expect("解析后应保留 text/calendar 部分");
        assert!(cal_part.mime_type.contains("method=REPLY"));
        let invite = crate::calendar::ics::parse_invite(
            &String::from_utf8_lossy(&cal_part.data),
            Some("REPLY"),
            Some(cal_part.index),
        )
        .expect("应可从解析后的 MIME 还原会议邀请");
        assert_eq!(invite.event.uid, "imip-rt-1@test");
        assert_eq!(invite.event.title, "架构评审");
    }
}
