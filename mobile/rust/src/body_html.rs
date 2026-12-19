//! HTML 正文 → 交给 WebView 显示的完整文档。
//!
//! 手机端没有 Blitz（`mail-html` 只用于桌面端），安全边界由 WebView 的设置（禁用 JavaScript、拦截全部导航）、
//! 这里注入的 CSP 与少量改写共同保证，约束与桌面端（`crates/mini-mail/src/body.rs`、`crates/mail-html`）一致：
//! - **脚本**：WebView 禁用 JavaScript；CSP `default-src 'none'` 再禁一层（同时禁止 XHR、框架、插件），
//!   `form-action 'none'` / `base-uri 'none'` 禁止表单提交与改基准地址；正文里的 `<script>` 直接去掉；
//! - **远程资源**：CSP 的 `img-src` 默认只有 `data:` / `cid:`，用户放行（或信任发件人且通过认证）时才加 `http:` / `https:`；
//!   远程样式表、字体始终不加载。CSP 由 WebView 内核对每一个子资源请求强制执行（`<img>`、`srcset`、CSS `url()`、
//!   `@import` 都拦得住），比逐个改写 HTML 里的地址可靠；它是文档里的第一个元素，正文自带的 CSP 只能更严、不能放宽；
//! - **链接**：`<a>` / `<area>` 的地址换成 [`LINK_PREFIX`] + 序号，点击时 WebView 的导航回调拿到序号，
//!   再按真实地址与链接文字做反钓鱼检查（`mail_core::security::inspect_link`）、弹二次确认；
//! - `<meta>`（refresh 自动跳转等）与 `<base>` 去掉；
//! - `cid:` 内嵌图片换成 data: URI（单张与合计都有上限，超过的保持 `cid:` 原样，显示为裂图）。
//!
//! 这里的扫描是简化的 HTML 分词（不建 DOM），遇到畸形标记时可能与 WebView 的解析不一致：那样最多是某个链接没被改写，
//! 点击时导航回调拿到的是原地址（界面照样弹确认、只是没有链接文字可比对），远程资源仍由 CSP 拦截，不影响上面的边界。

use std::collections::{HashMap, HashSet};

use base64::Engine as _;

/// 改写后的链接地址前缀，后面跟 [`PreparedHtml::links`] 的下标。`.invalid` 是保留域名，万一导航没被拦下也解析不到任何主机。
pub(crate) const LINK_PREFIX: &str = "https://link.mini-mail.invalid/";
/// 单张内嵌图片转成 data: URI 的上限（原始字节）。
pub(crate) const MAX_INLINE_ITEM_BYTES: usize = 4 * 1024 * 1024;
/// 一封邮件全部内嵌图片的合计上限（原始字节；base64 后约 4/3 倍，整份 HTML 要经桥接层与平台通道传给 WebView）。
pub(crate) const MAX_INLINE_TOTAL_BYTES: usize = 12 * 1024 * 1024;
/// 链接文字最多保留多少字符（只用于反钓鱼比对与确认框）。
const MAX_LINK_TEXT_CHARS: usize = 512;

/// 正文的底色与默认排版：白底原样显示，深色模式下也不反色。
///
/// TODO(深色适配)：桌面端按邮件内容三态选配色（原样 / 转深底 / 邮件自带深色，见 `mail_html::BodyScheme`），手机端以后再做。
const BASE_CSS: &str = "html{background:#ffffff;color:#1f1f1f}\
body{margin:0;padding:12px 16px;overflow-wrap:break-word;word-wrap:break-word;-webkit-text-size-adjust:100%}\
img{max-width:100%;height:auto}\
pre{white-space:pre-wrap}";

/// 一个 `cid:` 内嵌资源（`Store::inline_resources` + 附件列表里的 MIME 类型）。
pub(crate) struct InlineImage {
    pub content_id: String,
    pub mime_type: String,
    pub data: Vec<u8>,
}

/// 正文里的一个链接：真实地址与链接文字。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LinkTarget {
    pub href: String,
    pub text: String,
}

pub(crate) struct PreparedHtml {
    /// 完整的 HTML 文档
    pub html: String,
    /// 下标即 [`LINK_PREFIX`] 后面的序号
    pub links: Vec<LinkTarget>,
    /// 引用的远程图片数（`<img>`、`background` / `poster` 属性、CSS `url()`）
    pub remote_images: usize,
    /// 因超过大小上限没有内嵌的 `cid:` 图片数
    pub inline_omitted: usize,
}

/// 文档的 CSP。远程图片只在 `allow_remote` 时放行；脚本、框架、插件、XHR、表单提交、`<base>` 一律禁止。
pub(crate) fn content_security_policy(allow_remote: bool) -> String {
    let img = if allow_remote {
        "data: cid: http: https:"
    } else {
        "data: cid:"
    };
    format!(
        "default-src 'none'; img-src {img}; style-src 'unsafe-inline'; font-src data:; \
         form-action 'none'; base-uri 'none'"
    )
}

/// 把邮件的 HTML 正文整理成交给 WebView 的完整文档。
pub(crate) fn prepare(raw_html: &str, inline: &[InlineImage], allow_remote: bool) -> PreparedHtml {
    let (with_images, inline_omitted) = inline_cid_images(
        raw_html,
        inline,
        MAX_INLINE_ITEM_BYTES,
        MAX_INLINE_TOTAL_BYTES,
    );
    let rewritten = Rewriter::run(&with_images);
    let csp = content_security_policy(allow_remote);
    let mut html = String::with_capacity(rewritten.html.len() + 768);
    // CSP 必须是第一个元素：在它之前出现的资源引用不受约束。正文整体放进 body，
    // 正文自己的 <html> / <head> / <body> 标签按 HTML 解析规则合并进这里的元素（属性保留），不会跑到 CSP 前面
    html.push_str(
        "<!DOCTYPE html><html><head><meta http-equiv=\"Content-Security-Policy\" content=\"",
    );
    html.push_str(&csp);
    html.push_str(
        "\"><meta charset=\"utf-8\">\
         <meta http-equiv=\"x-dns-prefetch-control\" content=\"off\">\
         <meta name=\"referrer\" content=\"no-referrer\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><style>",
    );
    html.push_str(BASE_CSS);
    html.push_str("</style></head><body>");
    html.push_str(&rewritten.html);
    html.push_str("</body></html>");
    PreparedHtml {
        html,
        links: rewritten.links,
        remote_images: rewritten.remote_images,
        inline_omitted,
    }
}

// ---------------------------------------------------------------------------
// cid: → data: URI
// ---------------------------------------------------------------------------

/// Content-ID 的比较形式：去掉尖括号、转小写（与 `mail_html::Resources` 一致）。
fn normalize_cid(cid: &str) -> String {
    let cid = cid.trim();
    let cid = cid.strip_prefix('<').unwrap_or(cid);
    let cid = cid.strip_suffix('>').unwrap_or(cid);
    cid.to_ascii_lowercase()
}

/// 还原百分号编码（`cid:` 后面的 Content-ID 按 RFC 2392 编码；`mailto:` 地址也用它），无效的序列原样保留。
pub(crate) fn percent_decode(text: &str) -> String {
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

fn is_cid_terminator(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b')' | b'(' | b'<' | b'>' | b',' | b';')
}

/// data: URI 里的 MIME 类型：只认 `image/*`；声明成通用二进制的按文件头识别常见图片格式；其它类型不内嵌。
/// 只放行 `[a-z0-9.+-]`，类型会原样写进（可能不带引号的）属性值里。
fn image_mime(declared: &str, data: &[u8]) -> Option<String> {
    let declared = declared.trim().to_ascii_lowercase();
    let valid = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
    };
    if let Some(sub) = declared.strip_prefix("image/")
        && valid(sub)
    {
        return Some(declared);
    }
    let sniffed = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        "image/gif"
    } else if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        "image/webp"
    } else if data.starts_with(b"BM") {
        "image/bmp"
    } else {
        return None;
    };
    Some(sniffed.to_owned())
}

/// 正文里有没有 `cid:` 引用（没有就不必从本地库读内嵌资源）。
pub(crate) fn mentions_cid(html: &str) -> bool {
    find_ci(html, 0, "cid:").is_some()
}

/// 把正文里引用到的 `cid:` 换成 data: URI。返回（新正文，因超限没有内嵌的图片数）。
fn inline_cid_images(
    html: &str,
    inline: &[InlineImage],
    item_limit: usize,
    total_limit: usize,
) -> (String, usize) {
    if inline.is_empty() || find_ci(html, 0, "cid:").is_none() {
        return (html.to_owned(), 0);
    }
    let by_cid: HashMap<String, &InlineImage> = inline
        .iter()
        .map(|res| (normalize_cid(&res.content_id), res))
        .collect();
    let mut encoded: HashMap<String, String> = HashMap::new();
    let mut omitted: HashSet<String> = HashSet::new();
    let mut total = 0usize;
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len());
    let mut copied = 0usize;
    let mut from = 0usize;
    while let Some(start) = find_ci(html, from, "cid:") {
        let mut end = start + 4;
        while end < bytes.len() && !is_cid_terminator(bytes[end]) {
            end += 1;
        }
        from = end;
        let at_boundary = start == 0
            || bytes[start - 1].is_ascii_whitespace()
            || matches!(bytes[start - 1], b'"' | b'\'' | b'(' | b'=' | b',');
        if !at_boundary || end == start + 4 {
            continue;
        }
        let cid = normalize_cid(&percent_decode(&html[start + 4..end]));
        let Some(res) = by_cid.get(&cid) else {
            continue;
        };
        let Some(mime) = image_mime(&res.mime_type, &res.data) else {
            continue;
        };
        // 同一张图被引用多次时每处都算进合计：每处都会展开成一整份 data: URI
        if res.data.len() > item_limit || total + res.data.len() > total_limit {
            omitted.insert(cid);
            continue;
        }
        total += res.data.len();
        let uri = encoded.entry(cid).or_insert_with(|| {
            format!(
                "data:{mime};base64,{}",
                base64::engine::general_purpose::STANDARD.encode(&res.data)
            )
        });
        out.push_str(&html[copied..start]);
        out.push_str(uri);
        copied = end;
    }
    out.push_str(&html[copied..]);
    (out, omitted.len())
}

/// 从 `from` 起不区分 ASCII 大小写查找 `needle`（`needle` 必须是 ASCII），返回字节下标。
fn find_ci(haystack: &str, from: usize, needle: &str) -> Option<usize> {
    let hay = haystack.as_bytes();
    let needle = needle.as_bytes();
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (from..=hay.len() - needle.len())
        .find(|&i| hay[i..i + needle.len()].eq_ignore_ascii_case(needle))
}

// ---------------------------------------------------------------------------
// 标签扫描与改写
// ---------------------------------------------------------------------------

struct Attr {
    /// 小写的属性名
    name: String,
    /// 解码过字符引用的值；只有属性名时为 `None`
    value: Option<String>,
    /// 属性在原文里的字节范围（原样拷回）
    raw: std::ops::Range<usize>,
}

struct Tag {
    /// 小写的标签名
    name: String,
    closing: bool,
    attrs: Vec<Attr>,
    /// `>` 之后的字节下标
    end: usize,
}

impl Tag {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|a| a.name == name)
            .and_then(|a| a.value.as_deref())
    }
}

/// 解析从 `lt`（`<` 的位置）开始的开始 / 结束标签，大体按 HTML 分词规则（只有 `=` 后面的引号才算值的边界）。
/// 不是标签（`<` 后面不是字母）或标签没有闭合时返回 `None`。
fn parse_tag(input: &str, lt: usize) -> Option<Tag> {
    let b = input.as_bytes();
    let len = b.len();
    let mut p = lt + 1;
    let closing = b.get(p) == Some(&b'/');
    if closing {
        p += 1;
    }
    if !b.get(p).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    let name_start = p;
    while p < len && !b[p].is_ascii_whitespace() && b[p] != b'/' && b[p] != b'>' {
        p += 1;
    }
    let name = input[name_start..p].to_ascii_lowercase();
    let mut attrs = Vec::new();
    loop {
        while p < len && (b[p].is_ascii_whitespace() || b[p] == b'/') {
            p += 1;
        }
        if p >= len {
            return None;
        }
        if b[p] == b'>' {
            return Some(Tag {
                name,
                closing,
                attrs,
                end: p + 1,
            });
        }
        let attr_start = p;
        // 属性名的第一个字符可以是 `=`（分词规则如此），之后到空白、`/`、`>`、`=` 为止
        p += 1;
        while p < len && !b[p].is_ascii_whitespace() && !matches!(b[p], b'/' | b'>' | b'=') {
            p += 1;
        }
        let attr_name = input[attr_start..p].to_ascii_lowercase();
        let mut q = p;
        while q < len && b[q].is_ascii_whitespace() {
            q += 1;
        }
        let mut value = None;
        if q < len && b[q] == b'=' {
            q += 1;
            while q < len && b[q].is_ascii_whitespace() {
                q += 1;
            }
            if q >= len {
                return None;
            }
            match b[q] {
                quote @ (b'"' | b'\'') => {
                    let value_start = q + 1;
                    let close = input[value_start..].find(quote as char)? + value_start;
                    value = Some(decode_entities(&input[value_start..close]));
                    p = close + 1;
                }
                b'>' => {
                    value = Some(String::new());
                    p = q;
                }
                _ => {
                    let value_start = q;
                    while q < len && !b[q].is_ascii_whitespace() && b[q] != b'>' {
                        q += 1;
                    }
                    value = Some(decode_entities(&input[value_start..q]));
                    p = q;
                }
            }
        }
        attrs.push(Attr {
            name: attr_name,
            value,
            raw: attr_start..p,
        });
    }
}

/// 原始文本元素（内容里的 `<` 不是标签）的结束位置：返回（内容结束、`</name ...>` 之后）。没有结束标签时都到末尾。
fn raw_text_end(input: &str, from: usize, name: &str) -> (usize, usize) {
    let b = input.as_bytes();
    let pattern = format!("</{name}");
    let mut search = from;
    while let Some(pos) = find_ci(input, search, &pattern) {
        let after = pos + pattern.len();
        if after >= b.len() || b[after].is_ascii_whitespace() || matches!(b[after], b'/' | b'>') {
            let close = input[after..].find('>').map_or(b.len(), |e| after + e + 1);
            return (pos, close);
        }
        search = after;
    }
    (b.len(), b.len())
}

/// 解码常见的字符引用（`&amp;`、`&lt;`、`&gt;`、`&quot;`、`&apos;`、`&nbsp;`、十进制 / 十六进制数值引用），其它原样保留。
fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let (decoded, consumed) = decode_one_entity(after);
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &after[consumed..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// 解码 `&` 之后的一个字符引用，返回（字符，消耗的字节数）。
fn decode_one_entity(after: &str) -> (Option<char>, usize) {
    const NAMED: &[(&str, char)] = &[
        ("amp", '&'),
        ("lt", '<'),
        ("gt", '>'),
        ("quot", '"'),
        ("apos", '\''),
        ("nbsp", '\u{a0}'),
    ];
    if let Some(num) = after.strip_prefix('#') {
        let (digits_start, radix) = match num.as_bytes().first() {
            Some(b'x' | b'X') => (1, 16),
            _ => (0, 10),
        };
        let digits: String = num[digits_start..]
            .chars()
            .take_while(|c| c.is_digit(radix))
            .take(8)
            .collect();
        if digits.is_empty() {
            return (None, 0);
        }
        let mut consumed = 1 + digits_start + digits.len();
        if after[consumed..].starts_with(';') {
            consumed += 1;
        }
        let c = u32::from_str_radix(&digits, radix)
            .ok()
            .and_then(char::from_u32)
            .filter(|c| *c != '\0')
            .unwrap_or('\u{fffd}');
        return (Some(c), consumed);
    }
    for (name, c) in NAMED {
        if after.len() > name.len()
            && after[..name.len()].eq_ignore_ascii_case(name)
            && after.as_bytes()[name.len()] == b';'
        {
            return (Some(*c), name.len() + 1);
        }
    }
    (None, 0)
}

/// 地址是否指向网络（`http:`、`https:`，或省略协议的 `//host/...`）。
fn is_remote_url(url: &str) -> bool {
    let url = url.trim_start();
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("//")
}

/// CSS 里引用远程地址的 `url(...)` 个数。
fn count_css_remote(css: &str) -> usize {
    let mut count = 0;
    let mut from = 0;
    while let Some(pos) = find_ci(css, from, "url(") {
        from = pos + 4;
        let rest =
            css[from..].trim_start_matches(|c: char| c.is_whitespace() || c == '"' || c == '\'');
        if is_remote_url(rest) {
            count += 1;
        }
    }
    count
}

/// 压缩空白、截断后的链接文字。
fn tidy_link_text(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_LINK_TEXT_CHARS).collect()
}

struct Rewritten {
    html: String,
    links: Vec<LinkTarget>,
    remote_images: usize,
}

struct Rewriter<'a> {
    input: &'a str,
    out: String,
    links: Vec<LinkTarget>,
    remote_images: usize,
    /// 正在收集文字的 `<a>`（`links` 的下标）
    open_link: Option<usize>,
}

impl<'a> Rewriter<'a> {
    fn run(input: &'a str) -> Rewritten {
        let mut w = Rewriter {
            input,
            out: String::with_capacity(input.len() + 256),
            links: Vec::new(),
            remote_images: 0,
            open_link: None,
        };
        w.scan();
        w.close_link();
        Rewritten {
            html: w.out,
            links: w.links,
            remote_images: w.remote_images,
        }
    }

    fn scan(&mut self) {
        let input = self.input;
        let len = input.len();
        let mut i = 0;
        while i < len {
            let Some(rel) = input[i..].find('<') else {
                self.text(&input[i..]);
                return;
            };
            let lt = i + rel;
            self.text(&input[i..lt]);
            let rest = &input[lt..];
            if let Some(comment) = rest.strip_prefix("<!--") {
                let end = comment.find("-->").map_or(len, |e| lt + 4 + e + 3);
                self.out.push_str(&input[lt..end]);
                i = end;
            } else if rest.starts_with("<!") || rest.starts_with("<?") {
                let end = rest.find('>').map_or(len, |e| lt + e + 1);
                self.out.push_str(&input[lt..end]);
                i = end;
            } else if let Some(tag) = parse_tag(input, lt) {
                i = self.tag(lt, &tag);
            } else {
                self.text("<");
                i = lt + 1;
            }
        }
    }

    fn text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.out.push_str(text);
        if let Some(index) = self.open_link {
            let link = &mut self.links[index];
            if link.text.len() < MAX_LINK_TEXT_CHARS * 4 {
                link.text.push_str(&decode_entities(text));
            }
        }
    }

    fn close_link(&mut self) {
        if let Some(index) = self.open_link.take() {
            let link = &mut self.links[index];
            link.text = tidy_link_text(&link.text);
        }
    }

    /// 处理一个标签，返回接着扫描的位置。
    fn tag(&mut self, lt: usize, tag: &Tag) -> usize {
        let input = self.input;
        let raw = &input[lt..tag.end];
        if tag.closing {
            if tag.name == "a" {
                self.close_link();
            }
            self.out.push_str(raw);
            return tag.end;
        }
        match tag.name.as_str() {
            // 脚本连同内容一起去掉（WebView 本来就禁用了 JavaScript）
            "script" => raw_text_end(input, tag.end, "script").1,
            // 自动跳转（refresh）、改基准地址：去掉
            "meta" | "base" => tag.end,
            "style" => {
                let (content_end, close_end) = raw_text_end(input, tag.end, "style");
                self.remote_images += count_css_remote(&input[tag.end..content_end]);
                self.out.push_str(&input[lt..close_end]);
                close_end
            }
            // 内容不按标签解析的元素：原样拷贝到结束标签
            name @ ("textarea" | "title" | "xmp" | "iframe" | "noembed" | "noframes") => {
                let (_, close_end) = raw_text_end(input, tag.end, name);
                self.out.push_str(&input[lt..close_end]);
                close_end
            }
            "plaintext" => {
                self.out.push_str(&input[lt..]);
                input.len()
            }
            "a" | "area" => {
                self.count_remote(tag);
                self.link_tag(raw, tag);
                tag.end
            }
            _ => {
                self.count_remote(tag);
                self.out.push_str(raw);
                tag.end
            }
        }
    }

    /// 标签上引用的远程图片：`<img>` / `<input type=image>` 的 `src`、`srcset`，任意元素的 `background`、`poster`，
    /// 以及 `style` 属性里的 CSS `url()`。
    fn count_remote(&mut self, tag: &Tag) {
        let mut remote = false;
        for attr in &tag.attrs {
            let Some(value) = attr.value.as_deref() else {
                continue;
            };
            match attr.name.as_str() {
                "src" if matches!(tag.name.as_str(), "img" | "input" | "image") => {
                    remote |= is_remote_url(value);
                }
                "srcset" => {
                    remote |= value
                        .split(',')
                        .any(|candidate| is_remote_url(candidate.trim()));
                }
                "background" | "poster" => remote |= is_remote_url(value),
                "style" => self.remote_images += count_css_remote(value),
                _ => {}
            }
        }
        if remote {
            self.remote_images += 1;
        }
    }

    /// `<a>` / `<area>`：地址换成 [`LINK_PREFIX`] + 序号，去掉 `target`、`ping`；页内锚点（`#...`）去掉地址，不当链接。
    fn link_tag(&mut self, raw: &str, tag: &Tag) {
        if tag.name == "a" {
            // `<a>` 不能嵌套：新的开始标签隐式结束上一个
            self.close_link();
        }
        let href = tag
            .attr("href")
            .or_else(|| tag.attr("xlink:href"))
            .map(str::trim)
            .filter(|h| !h.is_empty());
        let Some(href) = href else {
            self.out.push_str(raw);
            return;
        };
        self.out.push('<');
        self.out.push_str(&tag.name);
        for attr in &tag.attrs {
            if matches!(
                attr.name.as_str(),
                "href" | "xlink:href" | "target" | "ping"
            ) {
                continue;
            }
            self.out.push(' ');
            self.out.push_str(&self.input[attr.raw.clone()]);
        }
        if !href.starts_with('#') {
            let index = self.links.len();
            let text = if tag.name == "area" {
                tidy_link_text(tag.attr("alt").unwrap_or_default())
            } else {
                String::new()
            };
            self.links.push(LinkTarget {
                href: href.to_owned(),
                text,
            });
            self.out.push_str(" href=\"");
            self.out.push_str(LINK_PREFIX);
            self.out.push_str(&index.to_string());
            self.out.push('"');
            if tag.name == "a" {
                self.open_link = Some(index);
            }
        }
        self.out.push('>');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(cid: &str, mime: &str, data: &[u8]) -> InlineImage {
        InlineImage {
            content_id: cid.into(),
            mime_type: mime.into(),
            data: data.to_vec(),
        }
    }

    #[test]
    fn csp_blocks_remote_unless_allowed() {
        let blocked = content_security_policy(false);
        assert!(blocked.starts_with("default-src 'none';"));
        assert!(blocked.contains("img-src data: cid:;"));
        assert!(!blocked.contains("http"));
        assert!(blocked.contains("form-action 'none'"));
        assert!(blocked.contains("base-uri 'none'"));
        let allowed = content_security_policy(true);
        assert!(allowed.contains("img-src data: cid: http: https:;"));
        // 放行的只有图片：样式表、字体仍不能取远程
        assert!(allowed.contains("style-src 'unsafe-inline';"));
        assert!(allowed.contains("font-src data:;"));
    }

    #[test]
    fn csp_is_the_first_element_of_the_document() {
        let prepared = prepare(
            "<html><head><meta http-equiv=\"Content-Security-Policy\" content=\"img-src *\">\
             <link rel=stylesheet href=\"https://t.example/a.css\"></head><body>hi</body></html>",
            &[],
            false,
        );
        let csp_at = prepared.html.find("Content-Security-Policy").unwrap();
        assert!(csp_at < 80, "CSP 要在文档最前面：{}", &prepared.html[..120]);
        // 正文自带的 meta 被去掉，不能借它放宽（也不能 refresh 跳转）
        assert_eq!(
            prepared
                .html
                .matches("<meta http-equiv=\"Content-Security")
                .count(),
            1
        );
        assert!(!prepared.html.contains("img-src *"));
        assert!(prepared.html.contains("hi</body></html>"));
    }

    #[test]
    fn replaces_cid_with_data_uri() {
        let html = r#"<p><img src="cid:Logo@Example"><img src='cid:logo%40example'>
            <td background=cid:bg@x style="background:url(cid:bg@x)">x</td>
            <img src="cid:missing@x"> 纯文字 cid:logo@example 不在属性里也照样替换（无害）</p>"#;
        let inline = [
            image("<logo@example>", "image/png", b"\x89PNG\r\n\x1a\nAAAA"),
            image("bg@x", "application/octet-stream", b"GIF89a...."),
        ];
        let (out, omitted) = inline_cid_images(html, &inline, 1024, 4096);
        assert_eq!(omitted, 0);
        assert_eq!(out.matches("data:image/png;base64,").count(), 3);
        // 声明成通用二进制的按文件头认出 GIF
        assert_eq!(out.matches("data:image/gif;base64,").count(), 2);
        assert!(out.contains("cid:missing@x"), "找不到的 cid 保持原样");
        assert!(!out.contains("cid:Logo"));
    }

    #[test]
    fn cid_respects_size_limits_and_type() {
        let big = vec![0xFFu8, 0xD8, 0xFF, 0, 0, 0, 0, 0, 0, 0];
        let inline = [
            image("big@x", "image/jpeg", &big),
            image("small@x", "image/jpeg", &big[..4]),
            image("doc@x", "application/pdf", b"%PDF-1.7"),
        ];
        let html = r#"<img src="cid:big@x"><img src="cid:small@x"><img src="cid:small@x"><img src="cid:doc@x">"#;
        // 单张上限 8 字节：大图不内嵌；合计上限 6 字节：第二处小图超出合计
        let (out, omitted) = inline_cid_images(html, &inline, 8, 6);
        assert_eq!(omitted, 2);
        assert!(out.contains("src=\"cid:big@x\""));
        assert_eq!(out.matches("data:image/jpeg;base64,").count(), 1);
        // 非图片类型不内嵌（也不计入超限）
        assert!(out.contains("src=\"cid:doc@x\""));
    }

    #[test]
    fn mime_type_cannot_break_out_of_attribute() {
        let inline = [image(
            "x@y",
            "image/png\" onerror=\"alert(1)",
            b"\x89PNG\r\n\x1a\n",
        )];
        let (out, _) = inline_cid_images("<img src=cid:x@y>", &inline, 1024, 1024);
        // 声明的类型不合法，按文件头取 image/png
        assert!(out.starts_with("<img src=data:image/png;base64,"));
        assert!(!out.contains("onerror"));
    }

    #[test]
    fn rewrites_links_and_collects_text() {
        let html = concat!(
            r#"<a href="https://evil.example/login?a=1&amp;b=2" target="_blank" ping="https://t.example" class="btn">"#,
            r#"<b>www.</b>bank.com</a> "#,
            r##"<A HREF='mailto:a@b.com'>写信</A> <a href="#top">回到顶部</a> <a name="x">锚</a>"##,
            r#"<map><area href="https://map.example/" alt="地图"></map>"#,
            r#"<svg><a xlink:href="https://svg.example/">图</a></svg>"#,
        );
        let out = Rewriter::run(html);
        assert_eq!(
            out.links,
            vec![
                LinkTarget {
                    href: "https://evil.example/login?a=1&b=2".into(),
                    text: "www.bank.com".into(),
                },
                LinkTarget {
                    href: "mailto:a@b.com".into(),
                    text: "写信".into(),
                },
                LinkTarget {
                    href: "https://map.example/".into(),
                    text: "地图".into(),
                },
                LinkTarget {
                    href: "https://svg.example/".into(),
                    text: "图".into(),
                },
            ]
        );
        assert!(out.html.contains(&format!(
            "<a class=\"btn\" href=\"{LINK_PREFIX}0\"><b>www.</b>bank.com</a>"
        )));
        assert!(
            out.html
                .contains(&format!("<a href=\"{LINK_PREFIX}1\">写信</A>"))
        );
        // 页内锚点去掉地址；没有地址的 <a> 原样保留
        assert!(out.html.contains("<a>回到顶部</a>"));
        assert!(out.html.contains("<a name=\"x\">锚</a>"));
        assert!(!out.html.contains("evil.example"));
        assert!(!out.html.contains("target="));
        assert!(!out.html.contains("ping="));
    }

    #[test]
    fn unclosed_and_nested_links_get_their_own_text() {
        let out = Rewriter::run(
            r#"<a href="https://a.example/">a.example<a href="https://b.example/">b.example"#,
        );
        assert_eq!(out.links[0].text, "a.example");
        assert_eq!(out.links[1].text, "b.example");
    }

    #[test]
    fn drops_scripts_meta_and_base_but_keeps_styles() {
        let html = concat!(
            "<meta http-equiv=refresh content=\"0;url=https://evil.example\">",
            "<base href=\"https://evil.example/\">",
            "<script>var s = '<a href=\"https://x\">x</a>';</script>",
            "<style>a::after{content:'<a href=x>'} .h{background:url( 'https://t.example/bg.png' )}</style>",
            "<textarea><a href=\"https://not-a-link.example\"></textarea>",
            "<!-- <a href=\"https://comment.example\"> -->",
            "<p>正文</p>",
        );
        let out = Rewriter::run(html);
        assert!(!out.html.contains("<meta"));
        assert!(!out.html.contains("<base"));
        assert!(!out.html.contains("<script"));
        assert!(!out.html.contains("var s"));
        // style / textarea / 注释里的内容不是标签，原样保留、不当链接
        assert!(out.html.contains("content:'<a href=x>'"));
        assert!(
            out.html
                .contains("<textarea><a href=\"https://not-a-link.example\"></textarea>")
        );
        assert!(
            out.html
                .contains("<!-- <a href=\"https://comment.example\"> -->")
        );
        assert!(out.links.is_empty());
        assert_eq!(out.remote_images, 1, "style 块里的远程背景图");
        assert!(out.html.ends_with("<p>正文</p>"));
    }

    #[test]
    fn counts_remote_images() {
        let html = concat!(
            r#"<img src="https://t.example/pixel.gif" width=1 height=1>"#,
            r#"<img src="//cdn.example/a.png"><img src="data:image/png;base64,AAAA">"#,
            r#"<img src="cid:x"><img srcset="a.png 1x, https://cdn.example/b.png 2x">"#,
            r#"<table background="http://t.example/bg.jpg"><tr><td style="background-image:url(https://t.example/c.png)">"#,
            r#"<a href="https://example.com/">不是图片</a>"#,
        );
        let out = Rewriter::run(html);
        assert_eq!(out.remote_images, 5);
    }

    #[test]
    fn quotes_in_unquoted_values_do_not_derail_the_scanner() {
        // 分词规则里只有 `=` 后面的引号才是值的边界：title=it's 的值是 it's，`>` 结束标签
        let out = Rewriter::run(
            r#"<a href=https://a.example/ title=it's>A</a><p>'</p><a href="https://b.example/">B</a>"#,
        );
        assert_eq!(out.links.len(), 2);
        assert_eq!(out.links[0].href, "https://a.example/");
        assert_eq!(out.links[1].text, "B");
    }

    #[test]
    fn stray_angle_brackets_are_text() {
        let out = Rewriter::run("1 < 2 and <3 <a href=\"https://x.example/\">x <i>y</i></a>");
        assert_eq!(out.links[0].text, "x y");
        assert!(out.html.starts_with("1 < 2 and <3 <a href="));
        // 截断的标签：当文字处理，不会死循环
        let out = Rewriter::run("<a href=\"https://x.example/");
        assert!(out.links.is_empty());
        assert_eq!(out.html, "<a href=\"https://x.example/");
    }

    #[test]
    fn decodes_entities() {
        assert_eq!(
            decode_entities("a&amp;b&lt;c&#46;d&#x2E;e&nbsp;f"),
            "a&b<c.d.e\u{a0}f"
        );
        assert_eq!(decode_entities("&unknown; & &#;"), "&unknown; & &#;");
        assert_eq!(decode_entities("&#0;"), "\u{fffd}");
    }

    #[test]
    fn prepare_reports_everything() {
        let inline = [image("pic@x", "image/png", b"\x89PNG\r\n\x1a\nAAAA")];
        let prepared = prepare(
            r#"<img src="cid:pic@x"><img src="https://t.example/a.png"><a href="https://example.com/">example.com</a>"#,
            &inline,
            false,
        );
        assert_eq!(prepared.remote_images, 1);
        assert_eq!(prepared.inline_omitted, 0);
        assert_eq!(prepared.links.len(), 1);
        assert!(prepared.html.contains("data:image/png;base64,"));
        assert!(prepared.html.contains(&format!("href=\"{LINK_PREFIX}0\"")));
        assert!(prepared.html.contains("img-src data: cid:;"));
        let allowed = prepare("<p>x</p>", &[], true);
        assert!(allowed.html.contains("img-src data: cid: http: https:;"));
    }
}
