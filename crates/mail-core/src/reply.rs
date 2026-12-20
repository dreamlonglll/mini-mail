//! 回复 / 全部回复 / 转发时预填的内容：收件人、主题前缀、引用抬头与引用原文、回复头。
//!
//! 桌面端写信窗口（`mini-mail/src/app/compose_glue.rs`）与手机端桥接层（`mobile/rust`）共用，规则只写这一份：
//! - 回复对象遵循 RFC 5322：原邮件有 Reply-To 时回复 Reply-To，否则回复 From；
//! - 全部回复再把原邮件的收件人、抄送放进抄送，去掉自己和重复的地址（不区分大小写）；
//! - 主题加 `Re:` / `Fwd:`，已经带了同类前缀（含中文客户端的「回复：」「转发：」）就不重复加；
//! - 引用原文每行前加 `> `；原邮件有 HTML 时另外给出清洗过的 HTML（[`sanitize_quoted_html`]），界面可以保留原排版引用，
//!   发信时由 [`crate::smtp::build_reply_html`] 拼成 HTML 正文；
//! - 保留原排版时，引用 HTML 里的 `cid:` 图片要把原邮件对应的内嵌部分一起发出（[`quote_inline_images`]），
//!   取不到数据的图片从引用里去掉，收件人不会看到裂图；
//! - 草稿里保留原排版的引用：`body_html` 存引用 HTML，前面一段注释记下引用抬头与纯文本引用
//!   （[`encode_draft_quote`] / [`decode_draft_quote`]），草稿重新打开后发出的邮件仍然完整。
//!
//! 签名不在这里加：签名属于发件账户，由界面加在正文开头。引用抬头里的时间由界面按本地时区格式化后传进来。

use std::collections::HashSet;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;

use crate::model::MessageSummary;
use crate::security::build_references_chain;
use crate::smtp::sanitize_quoted_html;

/// 回复 / 转发预填的内容（不含签名）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuotedDraft {
    /// 收件人（只有邮箱地址）；转发时为空
    pub to: Vec<String>,
    /// 抄送：全部回复时是原邮件除自己以外的收件人与抄送
    pub cc: Vec<String>,
    pub subject: String,
    /// 引用抬头：回复是「在 …，… 写道：」，转发是「---------- 转发的邮件 ----------」加发件人、日期、主题
    pub quote_header: String,
    /// 纯文本引用：抬头 + 每行以 `> ` 开头的原文
    pub quoted_plain: String,
    /// 清洗过的原邮件 HTML；原邮件没有 HTML 或清洗后为空时为 `None`
    pub quoted_html: Option<String>,
    /// 回复时的 In-Reply-To（原邮件的 Message-ID）；转发为空
    pub in_reply_to: Option<String>,
    /// 回复时的 References 链（原邮件的 References 后面接上它的 Message-ID）；转发为空
    pub references: Option<String>,
}

/// 主题前加 `prefix`；已经带了 `known` 里的任一前缀（小写比较）就原样返回。
fn prefixed(subject: &str, prefix: &str, known: &[&str]) -> String {
    let lower = subject.trim_start().to_lowercase();
    if known.iter().any(|p| lower.starts_with(p)) {
        subject.to_owned()
    } else {
        format!("{prefix} {subject}")
    }
}

/// 回复的主题：加 `Re:`，已经是回复（`Re:`、「回复：」「答复：」）时不重复加。
pub fn reply_subject(subject: &str) -> String {
    prefixed(
        subject,
        "Re:",
        &["re:", "回复：", "回复:", "答复：", "答复:"],
    )
}

/// 转发的主题：加 `Fwd:`，已经是转发（`Fw:`、`Fwd:`、「转发：」）时不重复加。
pub fn forward_subject(subject: &str) -> String {
    prefixed(subject, "Fwd:", &["fw:", "fwd:", "转发：", "转发:"])
}

/// 每行前加 `> `（空行也加，保持引用块连续）。
fn quote_lines(text: &str) -> String {
    text.lines().map(|l| format!("> {l}\n")).collect()
}

fn sender_text(message: &MessageSummary) -> String {
    message
        .from
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default()
}

fn cleaned_html(original_html: Option<&str>) -> Option<String> {
    original_html
        .map(sanitize_quoted_html)
        .filter(|h| !h.trim().is_empty())
}

/// 回复（`all = true` 为全部回复）。
///
/// - `full_text`：原邮件的纯文本正文（没有下载正文时界面传预览文字）；
/// - `original_html`：原邮件的 HTML 正文（未清洗），没有时传 `None`；
/// - `self_email`：发件账户的邮箱，全部回复时不抄送给自己；
/// - `date_text`：原邮件时间按本地时区格式化后的文字，用在引用抬头里。
pub fn reply(
    message: &MessageSummary,
    full_text: &str,
    original_html: Option<&str>,
    self_email: &str,
    all: bool,
    date_text: &str,
) -> QuotedDraft {
    let to: Vec<String> = if message.reply_to.is_empty() {
        message.from.iter().map(|a| a.email.clone()).collect()
    } else {
        message.reply_to.iter().map(|a| a.email.clone()).collect()
    };
    let mut seen: HashSet<String> = to.iter().map(|e| e.trim().to_ascii_lowercase()).collect();
    let self_lower = self_email.trim().to_ascii_lowercase();
    if !self_lower.is_empty() {
        seen.insert(self_lower);
    }
    let mut cc = Vec::new();
    if all {
        for addr in message.to.iter().chain(&message.cc) {
            let lower = addr.email.trim().to_ascii_lowercase();
            if !lower.is_empty() && seen.insert(lower) {
                cc.push(addr.email.clone());
            }
        }
    }

    let quote_header = format!("在 {date_text}，{} 写道：", sender_text(message));
    let quoted_plain = format!("{quote_header}\n{}", quote_lines(full_text));
    QuotedDraft {
        to,
        cc,
        subject: reply_subject(&message.subject),
        quote_header,
        quoted_plain,
        quoted_html: cleaned_html(original_html),
        in_reply_to: message.message_id.clone(),
        references: build_references_chain(
            message.references.as_deref(),
            message.message_id.as_deref(),
        ),
    }
}

/// 转发：收件人留空，引用抬头带上原邮件的发件人、日期与主题。参数含义同 [`reply`]。
pub fn forward(
    message: &MessageSummary,
    full_text: &str,
    original_html: Option<&str>,
    date_text: &str,
) -> QuotedDraft {
    let quote_header = format!(
        "---------- 转发的邮件 ----------\n发件人：{}\n日期：{date_text}\n主题：{}",
        sender_text(message),
        message.subject
    );
    let quoted_plain = format!("{quote_header}\n\n{}", quote_lines(full_text));
    QuotedDraft {
        subject: forward_subject(&message.subject),
        quote_header,
        quoted_plain,
        quoted_html: cleaned_html(original_html),
        ..QuotedDraft::default()
    }
}

/// 原排版引用里用到的内嵌图片：从 `resources` 里挑出引用 HTML 用到的那些，随信作为内嵌部分（`multipart/related`）发出。
///
/// 引用保留了原邮件的 HTML，里面的 `cid:` 图片指向原邮件的内嵌部分；回复、转发出去的邮件不带上这些部分，收件人看到的就是
/// 裂图。`resources` 是本机取得到数据的内嵌资源（原邮件的，或草稿自己存下的），`content_id` 取出每项的 Content-ID。
/// 匹配规则与正文渲染一致：`cid:` 后面的百分号编码先还原，Content-ID 去掉尖括号、不区分大小写。同一个 Content-ID
/// 只取第一项，其余保持 `resources` 的顺序。引用里用到、却取不到数据的 `<img>` 从 HTML 里去掉。
///
/// 返回（去掉取不到的图片后的 HTML，要随信发出的内嵌资源）。
pub fn quote_inline_images<T>(
    html: &str,
    resources: Vec<T>,
    content_id: impl Fn(&T) -> Option<&str>,
) -> (String, Vec<T>) {
    let wanted = referenced_content_ids(html);
    if wanted.is_empty() {
        return (html.to_owned(), Vec::new());
    }
    let mut kept = HashSet::new();
    let mut picked = Vec::new();
    for item in resources {
        let Some(key) = content_id(&item)
            .map(content_id_key)
            .filter(|k| !k.is_empty())
        else {
            continue;
        };
        if wanted.contains(&key) && kept.insert(key) {
            picked.push(item);
        }
    }
    let html = if kept.len() == wanted.len() {
        html.to_owned()
    } else {
        drop_missing_cid_images(html, &kept)
    };
    (html, picked)
}

/// 草稿 `body_html` 开头记下引用抬头与纯文本引用的 HTML 注释：`<!--mini-mail-quote h=<base64> p=<base64>-->`。
const DRAFT_QUOTE_OPEN: &str = "<!--mini-mail-quote ";
const DRAFT_QUOTE_CLOSE: &str = "-->";

/// 草稿里存下的原排版引用。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DraftQuote {
    /// 引用抬头（[`QuotedDraft::quote_header`]）
    pub header: String,
    /// 纯文本引用（[`QuotedDraft::quoted_plain`]）
    pub plain: String,
    /// 引用 HTML，原样取出、没有清洗：界面用之前要过 [`sanitize_quoted_html`]
    pub html: String,
}

/// 保留原排版引用的草稿 → 草稿的 `body_html`：引用 HTML 前面加一段注释，记下引用抬头与纯文本引用
/// （base64，不会出现 `-->`）。
///
/// 草稿里只存引用 HTML 的话，重新打开后抬头和纯文本引用就没了：发出的 HTML 少了「在 …，… 写道：」，纯文本部分也没有引用。
/// 不认识这段注释的旧版本读到这样的草稿时，清洗 HTML 会去掉注释，照旧只恢复引用 HTML。
pub fn encode_draft_quote(header: &str, plain: &str, html: &str) -> String {
    format!(
        "{DRAFT_QUOTE_OPEN}h={} p={}{DRAFT_QUOTE_CLOSE}{html}",
        BASE64.encode(header),
        BASE64.encode(plain),
    )
}

/// [`encode_draft_quote`] 的反向。没有这段注释（旧版本、别的客户端存的草稿），或注释不完整时返回 `None`。
pub fn decode_draft_quote(body_html: &str) -> Option<DraftQuote> {
    let rest = body_html.strip_prefix(DRAFT_QUOTE_OPEN)?;
    let (mark, html) = rest.split_once(DRAFT_QUOTE_CLOSE)?;
    let decode = |value: &str| {
        BASE64
            .decode(value)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
    };
    let (mut header, mut plain) = (None, None);
    for field in mark.split_whitespace() {
        if let Some(value) = field.strip_prefix("h=") {
            header = decode(value);
        } else if let Some(value) = field.strip_prefix("p=") {
            plain = decode(value);
        }
    }
    Some(DraftQuote {
        header: header?,
        plain: plain?,
        html: html.to_owned(),
    })
}

/// Content-ID 的比较形式：去掉首尾空白与尖括号、转小写（与正文渲染 `mail_html::Resources` 一致）。
fn content_id_key(cid: &str) -> String {
    let cid = cid.trim();
    let cid = cid.strip_prefix('<').unwrap_or(cid);
    let cid = cid.strip_suffix('>').unwrap_or(cid);
    cid.to_ascii_lowercase()
}

/// 还原百分号编码（`cid:` 后面的 Content-ID 按 RFC 2392 编码），无效的序列原样保留。
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(value) = bytes
                .get(i + 1..i + 3)
                .and_then(|h| std::str::from_utf8(h).ok())
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(value);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `cid:` 地址在哪里结束（属性值的引号、CSS 的括号、空白等）。
fn is_cid_end(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'(' | b')' | b'<' | b'>' | b',' | b';')
}

/// HTML 里所有 `cid:` 引用的 Content-ID（比较形式）：`<img src>`，也包括背景图等其它写法。
fn referenced_content_ids(html: &str) -> HashSet<String> {
    let bytes = html.as_bytes();
    let mut out = HashSet::new();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        if !bytes[i..i + 4].eq_ignore_ascii_case(b"cid:") {
            i += 1;
            continue;
        }
        // `cid:` 全是 ASCII，前后都落在字符边界上
        let start = i + 4;
        let end = bytes[start..]
            .iter()
            .position(|&b| is_cid_end(b))
            .map_or(bytes.len(), |p| start + p);
        let key = content_id_key(&percent_decode(&html[start..end]));
        if !key.is_empty() {
            out.insert(key);
        }
        i = end;
    }
    out
}

/// 下一个 `<img` 标签的起点（标签名后面是空白、`/` 或 `>`）。
fn find_img_tag(html: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut from = 0;
    while let Some(rel) = html[from..].find('<') {
        let at = from + rel;
        let name_end = at + 4;
        if bytes
            .get(at + 1..name_end)
            .is_some_and(|n| n.eq_ignore_ascii_case(b"img"))
            && bytes
                .get(name_end)
                .is_none_or(|&b| b.is_ascii_whitespace() || b == b'/' || b == b'>')
        {
            return Some(at);
        }
        from = at + 1;
    }
    None
}

/// 从 `<` 开始的标签有多长（含 `>`；引号里的 `>` 不算）。没有结尾时为 `None`。
fn tag_len(tag: &str) -> Option<usize> {
    let mut quote = None;
    for (idx, b) in tag.bytes().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(idx + 1),
            None => {}
        }
    }
    None
}

/// `<img …>` 标签的 `src` 属性值（不解码字符引用）。
fn img_src(tag: &str) -> Option<&str> {
    let inner = tag.strip_suffix('>').unwrap_or(tag);
    let bytes = inner.as_bytes();
    let mut i = 4; // 跳过 `<img`
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && !matches!(bytes[i], b'=' | b'/')
        {
            i += 1;
        }
        let name = &inner[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            if name.is_empty() {
                i += 1;
            }
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let value = match bytes.get(i) {
            Some(&q) if q == b'"' || q == b'\'' => {
                let start = i + 1;
                let end = bytes[start..]
                    .iter()
                    .position(|&b| b == q)
                    .map_or(bytes.len(), |p| start + p);
                i = (end + 1).min(bytes.len());
                &inner[start..end]
            }
            _ => {
                let start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                &inner[start..i]
            }
        };
        if name.eq_ignore_ascii_case("src") {
            return Some(value);
        }
    }
    None
}

/// 去掉 `src` 指向 `kept` 以外 Content-ID 的 `<img>`；其它内容原样保留。
fn drop_missing_cid_images(html: &str, kept: &HashSet<String>) -> String {
    let mut out = String::with_capacity(html.len());
    let mut copied = 0;
    let mut from = 0;
    while let Some(rel) = find_img_tag(&html[from..]) {
        let start = from + rel;
        let Some(len) = tag_len(&html[start..]) else {
            break;
        };
        let end = start + len;
        let missing = img_src(&html[start..end]).is_some_and(|src| {
            let src = src.trim();
            src.len() >= 4
                && src.as_bytes()[..4].eq_ignore_ascii_case(b"cid:")
                && !kept.contains(&content_id_key(&percent_decode(&src[4..])))
        });
        if missing {
            out.push_str(&html[copied..start]);
            copied = end;
        }
        from = end;
    }
    out.push_str(&html[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Address, Flags};

    fn message() -> MessageSummary {
        MessageSummary {
            id: 42,
            account_id: 1,
            folder_id: 2,
            uid: 10,
            message_id: Some("leaf@example.com".into()),
            subject: "周报".into(),
            from: Some(Address::new("通知", "noreply@example.com")),
            reply_to: vec![Address::new("客服", "support@example.com")],
            to: vec![
                Address::new("我", "Me@Example.com"),
                Address::new("同事", "peer@example.com"),
            ],
            cc: vec![
                Address::new("抄送", "cc@example.com"),
                Address::new("客服", "SUPPORT@example.com"),
            ],
            date: 1_700_000_000,
            preview: String::new(),
            flags: Flags::default(),
            has_attachments: false,
            size: 128,
            in_reply_to: Some("mid@example.com".into()),
            references: Some("<root@example.com> <mid@example.com>".into()),
            sender_auth_aligned: true,
            sender_auth_failed: false,
        }
    }

    #[test]
    fn subjects_get_one_prefix() {
        assert_eq!(reply_subject("周报"), "Re: 周报");
        assert_eq!(reply_subject("RE: 周报"), "RE: 周报");
        assert_eq!(reply_subject("回复：周报"), "回复：周报");
        assert_eq!(reply_subject("  答复:周报"), "  答复:周报");
        assert_eq!(forward_subject("周报"), "Fwd: 周报");
        assert_eq!(forward_subject("FW: 周报"), "FW: 周报");
        assert_eq!(forward_subject("转发：周报"), "转发：周报");
        assert_eq!(forward_subject("Re: 周报"), "Fwd: Re: 周报");
    }

    #[test]
    fn reply_goes_to_reply_to_and_reply_all_skips_self_and_duplicates() {
        let msg = message();
        let one = reply(
            &msg,
            "正文",
            None,
            "me@example.com",
            false,
            "2023年11月15日",
        );
        assert_eq!(one.to, vec!["support@example.com".to_owned()]);
        assert!(one.cc.is_empty());

        let all = reply(&msg, "正文", None, "me@example.com", true, "2023年11月15日");
        assert_eq!(all.to, vec!["support@example.com".to_owned()]);
        assert_eq!(
            all.cc,
            vec!["peer@example.com".to_owned(), "cc@example.com".to_owned()],
            "自己（不区分大小写）与已在收件人里的地址不再抄送"
        );
        assert_eq!(all.subject, "Re: 周报");
        assert_eq!(all.in_reply_to.as_deref(), Some("leaf@example.com"));
        assert_eq!(
            all.references.as_deref(),
            Some("<root@example.com> <mid@example.com> <leaf@example.com>")
        );

        // 没有 Reply-To 时回复 From
        let mut msg = message();
        msg.reply_to.clear();
        let one = reply(&msg, "正文", None, "me@example.com", false, "x");
        assert_eq!(one.to, vec!["noreply@example.com".to_owned()]);
    }

    #[test]
    fn reply_quotes_text_and_keeps_sanitized_html() {
        let msg = message();
        let draft = reply(
            &msg,
            "第一行\n\n第三行",
            Some("<p>原文</p><script>evil()</script>"),
            "me@example.com",
            false,
            "2023年11月15日 周三 06:13",
        );
        assert_eq!(
            draft.quote_header,
            "在 2023年11月15日 周三 06:13，通知 <noreply@example.com> 写道："
        );
        assert_eq!(
            draft.quoted_plain,
            format!("{}\n> 第一行\n> \n> 第三行\n", draft.quote_header)
        );
        assert_eq!(draft.quoted_html.as_deref(), Some("<p>原文</p>"));

        // 清洗后没有内容的 HTML 不保留
        let blank = reply(&msg, "x", Some("<script>a()</script>"), "", false, "x");
        assert_eq!(blank.quoted_html, None);
    }

    #[test]
    fn forward_has_header_with_original_metadata_and_no_recipients() {
        let msg = message();
        let draft = forward(&msg, "正文", Some("<b>原文</b>"), "2023年11月15日");
        assert!(draft.to.is_empty() && draft.cc.is_empty());
        assert_eq!(draft.subject, "Fwd: 周报");
        assert_eq!(
            draft.quote_header,
            "---------- 转发的邮件 ----------\n发件人：通知 <noreply@example.com>\n日期：2023年11月15日\n主题：周报"
        );
        assert!(draft.quoted_plain.ends_with("主题：周报\n\n> 正文\n"));
        assert_eq!(draft.quoted_html.as_deref(), Some("<b>原文</b>"));
        assert_eq!(draft.in_reply_to, None);
        assert_eq!(draft.references, None);
    }

    /// 内嵌资源：(Content-ID, 文件名)
    type Res = (Option<&'static str>, &'static str);

    #[test]
    fn quote_keeps_referenced_inline_images_once_in_order() {
        let html = "<p>新版 Logo：</p><img src=\"cid:Logo@Example\" alt=\"Logo\">\
                    <img src='cid:%3Cbanner%40x%3E'><div style=\"background:url(cid:bg@x)\"></div>";
        let resources: Vec<Res> = vec![
            (Some("<bg@x>"), "bg.png"),
            (Some("unused@x"), "unused.png"),
            (Some("<logo@example>"), "logo.png"),
            (Some("LOGO@EXAMPLE"), "重复的 logo.png"),
            (Some("banner@x"), "banner.png"),
            (None, "附件.pdf"),
        ];
        let (out, picked) = quote_inline_images(html, resources, |r| r.0);
        assert_eq!(out, html, "全都取得到时 HTML 不变");
        let names: Vec<&str> = picked.iter().map(|r| r.1).collect();
        assert_eq!(
            names,
            ["bg.png", "logo.png", "banner.png"],
            "按 resources 的顺序、同一个 Content-ID 只取一份；没被引用的、普通附件不带"
        );
    }

    #[test]
    fn quote_drops_images_whose_data_is_missing() {
        let html = "<p>图一<IMG SRC=\"cid:one@x\" width=64 /></p>\
                    <p>图二<img alt=\"a > b\" src=cid:two@x></p>\
                    <img src=\"https://example.com/remote.png\"><img src=\"data:image/png;base64,AA==\">";
        let one: Vec<Res> = vec![(Some("one@x"), "one.png")];
        let (out, picked) = quote_inline_images(html, one.clone(), |r| r.0);
        assert_eq!(picked.len(), 1);
        assert_eq!(
            out,
            "<p>图一<IMG SRC=\"cid:one@x\" width=64 /></p><p>图二</p>\
             <img src=\"https://example.com/remote.png\"><img src=\"data:image/png;base64,AA==\">",
            "只去掉取不到数据的 cid 图片，远程图片、data: 图片不动"
        );

        // 没有 cid 引用：什么都不带，HTML 原样返回
        let plain = "<p>没有图片</p>";
        let (out, picked) = quote_inline_images(plain, one, |r| r.0);
        assert_eq!(out, plain);
        assert!(picked.is_empty());
    }

    #[test]
    fn draft_quote_keeps_header_and_plain_quote() {
        let header = "在 2026年12月17日 周四 10:39，Bob <bob@example.test> 写道：";
        let plain = format!("{header}\n> 箭头 --> 不会截断注释\n> 第二行");
        let html = "<p>新版 Logo：</p><img src=\"cid:logo@x\">";
        let stored = encode_draft_quote(header, &plain, html);
        assert!(stored.ends_with(html), "引用 HTML 原样接在注释后面");
        assert_eq!(
            decode_draft_quote(&stored),
            Some(DraftQuote {
                header: header.into(),
                plain: plain.clone(),
                html: html.into(),
            })
        );
        assert_eq!(
            decode_draft_quote(&encode_draft_quote("", "", "")),
            Some(DraftQuote {
                header: String::new(),
                plain: String::new(),
                html: String::new(),
            })
        );

        // 旧版本存的草稿（只有 HTML）、注释不完整、内容不是 base64：都当作没有记下
        assert_eq!(decode_draft_quote(html), None);
        assert_eq!(decode_draft_quote("<!--mini-mail-quote h=5Zyo-->x"), None);
        assert_eq!(decode_draft_quote("<!--mini-mail-quote h=!!! p=-->x"), None);
        assert_eq!(decode_draft_quote("<!--mini-mail-quote h= p="), None);

        // 不认识注释的旧版本：清洗会去掉注释，照旧只恢复引用 HTML
        assert_eq!(sanitize_quoted_html(&stored), sanitize_quoted_html(html));
    }
}
