//! 嵌套深度的上限。
//!
//! Blitz 的样式、排版、绘制都沿 DOM 树递归，嵌套太深就栈溢出；栈溢出会直接结束进程，
//! `catch_unwind` 接不住，只能提前拒绝。分两步：
//!
//! - [`check_source`]：解析前按标签估一个上界。html5ever 处理错位的格式标签（`<b><div>…</b>`）时要
//!   整棵搬动子树，也是递归的；没闭合的标签多了，耗时还按平方涨。所以得先挡掉离谱的，上限放得很宽。
//! - [`check_tree`]：解析后用循环量出 DOM 的真实深度，这才是决定能不能排版的上限。

use anyhow::{Result, bail};
use blitz_dom::BaseDocument;

/// DOM 元素最多嵌套几层（`<html>` 算第 1 层）。
///
/// 发布版在 8 MB 栈（各平台主线程，Windows 由 mini-mail 的 `build.rs` 指定）上实测的崩溃层数：
/// 最费栈的是里面既有文字又有块的 `inline-block`，约 500 层；`<div>`、`<blockquote>` 约 1400 层；
/// 表格一层占 4 层元素，约 2800 层。这里按最差的留出一倍多，
/// 仍容得下约 65 轮 Gmail 式引用（每轮 3 层）或近 50 层嵌套表格。
pub(crate) const MAX_DEPTH: usize = 200;

/// 解析前估出的未闭合标签数上限。只防解析本身溢出或卡住，所以放得很宽：每层约占 200 字节栈
/// （debug 版 400），5000 层约 1 MB、0.15 秒。
const MAX_OPEN_TAGS: usize = 5000;

/// 没闭合的格式标签会在后面每个块里重建一遍（`<p><b><p><b>…` 的节点数按平方涨），
/// 重建次数的上限。每个节点约 700 字节。
const MAX_REOPENED: usize = 500_000;

/// 解析之前先挡掉离谱的嵌套。
pub(crate) fn check_source(html: &str) -> Result<()> {
    let OpenTags {
        deepest, reopened, ..
    } = estimate(html.as_bytes());
    if deepest > MAX_OPEN_TAGS {
        bail!("HTML 里约有 {deepest} 层没闭合的标签，超过上限 {MAX_OPEN_TAGS}");
    }
    if reopened > MAX_REOPENED {
        bail!("HTML 里没闭合的格式标签约要重建 {reopened} 次，超过上限 {MAX_REOPENED}");
    }
    Ok(())
}

/// 量出 DOM 的真实深度，超过 [`MAX_DEPTH`] 就拒绝。只能用循环：这里递归就自己先溢出了。
pub(crate) fn check_tree(doc: &BaseDocument) -> Result<()> {
    let mut pending = vec![(doc.root_node().id, 0)];
    while let Some((id, depth)) = pending.pop() {
        if depth > MAX_DEPTH {
            bail!("HTML 嵌套超过 {MAX_DEPTH} 层");
        }
        let Some(node) = doc.get_node(id) else {
            continue;
        };
        pending.extend(
            node.children
                .iter()
                .filter(|&&child| doc.get_node(child).is_some_and(|n| n.is_element()))
                .map(|&child| (child, depth + 1)),
        );
    }
    Ok(())
}

type Name<'a> = &'a [u8];

/// 估算 html5ever 的打开元素栈。
///
/// 只许高估，不许低估，否则攻击者能绕过去：结束标签只在正好对上最后一个没闭合的标签时才算数，
/// 对不上的一律当没看见。隐含的 `<tbody>` / `<tr>` 没算进来，所以真实深度最多是这里的 3 倍。
#[derive(Default)]
struct OpenTags<'a> {
    stack: Vec<Name<'a>>,
    /// `stack` 里有几个格式标签、几个 `<svg>`、几个 `<form>`。
    formatting: usize,
    svg: usize,
    form: usize,
    /// `stack` 到过的最大长度。
    deepest: usize,
    /// 格式标签可能被重建的次数。
    reopened: usize,
}

impl<'a> OpenTags<'a> {
    fn push(&mut self, name: Name<'a>) {
        self.reopened += self.formatting;
        self.formatting += usize::from(is_one_of(name, FORMATTING));
        self.svg += usize::from(is_one_of(name, &["svg"]));
        self.form += usize::from(is_one_of(name, &["form"]));
        self.stack.push(name);
        self.deepest = self.deepest.max(self.stack.len());
    }

    /// 最后一个没闭合的标签在 `names` 里时闭合它。
    fn close_if(&mut self, names: &[&str]) {
        if self.stack.last().is_some_and(|top| is_one_of(top, names)) {
            self.pop();
        }
    }

    fn pop(&mut self) {
        if let Some(name) = self.stack.pop() {
            self.formatting -= usize::from(is_one_of(name, FORMATTING));
            self.svg -= usize::from(is_one_of(name, &["svg"]));
            self.form -= usize::from(is_one_of(name, &["form"]));
        }
    }

    /// 从 `rest` 开始认不准哪些结束标签有效：之后的开始标签全部当作没闭合。
    fn ignore_closing_tags(mut self, rest: Name<'a>) -> Self {
        for (at, pair) in rest.windows(2).enumerate() {
            if pair[0] == b'<' && pair[1].is_ascii_alphabetic() {
                // 表里最长的名字 14 个字符，只看这么多：`<a<a<a…` 每次都找到结尾就成平方级了。
                let name = &rest[at + 1..rest.len().min(at + 17)];
                self.push(&name[..name_len(name).unwrap_or(name.len())]);
            }
        }
        self
    }
}

fn estimate(html: &[u8]) -> OpenTags<'_> {
    let mut open = OpenTags::default();
    let mut at = 0;
    while let Some(lt) = find(html, at, b"<") {
        let tag = &html[lt..];
        let closing = tag.get(1) == Some(&b'/');
        let name_at = lt + 1 + usize::from(closing);
        if !html.get(name_at).is_some_and(u8::is_ascii_alphabetic) {
            if open.svg > 0 && tag.starts_with(b"<![") {
                return open.ignore_closing_tags(tag);
            }
            let end = match tag.get(1) {
                _ if tag.starts_with(b"<!--") => comment_end(html, lt + 4),
                Some(b'!' | b'?' | b'/') => find(html, lt + 2, b">").map(|at| at + 1),
                _ => Some(lt + 1),
            };
            let Some(end) = end else { break };
            at = end;
            continue;
        }

        // 到结尾都没有 `>` 的标签会被整个丢弃，后面也没有内容了。
        let Some(len) = name_len(&html[name_at..]) else {
            break;
        };
        let name = &html[name_at..name_at + len];
        let Some((end, self_closing)) = tag_end(html, name_at + len) else {
            break;
        };
        at = end;

        if closing {
            if open
                .stack
                .last()
                .is_some_and(|top| top.eq_ignore_ascii_case(name))
            {
                open.pop();
            } else if open.svg > 0 || (open.form > 0 && is_one_of(name, &["form"])) {
                return open.ignore_closing_tags(tag);
            }
        } else if open.svg > 0 || is_one_of(name, &["svg", "math", "frameset"]) {
            // MathML、框架集，以及 SVG 里夹的 HTML、样式、标题，开合规则都和普通 HTML 不同。
            if !is_one_of(name, SVG_SHAPES) {
                return open.ignore_closing_tags(tag);
            }
            if !self_closing {
                open.push(name);
            }
        } else if is_one_of(name, RAW_TEXT) {
            // 内容是纯文本，直到对应的结束标签；`<plaintext>` 一直到文件末尾。
            let Some(close) = raw_text_end(html, end, name) else {
                break;
            };
            // 脚本里有注释时，`</script>` 不一定真的结束脚本。
            if is_one_of(name, &["script"]) && find(&html[end..close], 0, b"<!--").is_some() {
                return open.ignore_closing_tags(tag);
            }
            at = close;
        } else if open.form > 0 && is_one_of(name, &["form"]) {
            // 解析器只记着一个表单：套在里面的 `<form>` 会被忽略，之后的 `</form>` 对应哪一个说不准。
            return open.ignore_closing_tags(tag);
        } else if !is_one_of(name, NEVER_NESTED) {
            close_implied(&mut open, name);
            open.push(name);
        }
    }
    open
}

/// 开始标签会顺带闭合的前一个标签：`<li>` 接 `<li>`、`<p>` 后面跟块元素、省略 `</td>` 的表格。
fn close_implied(open: &mut OpenTags, name: Name) {
    if is_one_of(name, CLOSES_P) {
        open.close_if(&["p"]);
    }
    if is_one_of(name, &["li"]) {
        open.close_if(&["li"]);
    } else if is_one_of(name, &["dd", "dt"]) {
        open.close_if(&["dd", "dt"]);
    } else if is_one_of(name, &["td", "th"]) {
        open.close_if(&["td", "th"]);
    } else if is_one_of(name, &["tr"]) {
        open.close_if(&["td", "th"]);
        open.close_if(&["tr"]);
    }
}

/// 错位时会被解析器在别处重建的格式标签。
const FORMATTING: &[&str] = &[
    "a", "b", "big", "code", "em", "font", "i", "nobr", "s", "small", "strike", "strong", "tt", "u",
];

/// 不会有子元素，或者整个文档只有一份的标签。
const NEVER_NESTED: &[&str] = &[
    "area", "base", "basefont", "bgsound", "body", "br", "col", "embed", "frame", "head", "hr",
    "html", "image", "img", "input", "keygen", "link", "meta", "param", "source", "track", "wbr",
];

const RAW_TEXT: &[&str] = &[
    "iframe",
    "noembed",
    "noframes",
    "plaintext",
    "script",
    "style",
    "textarea",
    "title",
    "xmp",
];

/// 会闭合前面没闭合的 `<p>` 的块元素。
const CLOSES_P: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "center",
    "dd",
    "details",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "li",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "ul",
];

/// 只含图形的 SVG 元素：里面不会再出现 HTML 内容，开合规则简单。
const SVG_SHAPES: &[&str] = &[
    "circle",
    "clippath",
    "defs",
    "ellipse",
    "g",
    "line",
    "lineargradient",
    "mask",
    "path",
    "pattern",
    "polygon",
    "polyline",
    "radialgradient",
    "rect",
    "stop",
    "svg",
    "symbol",
    "text",
    "tspan",
    "use",
];

fn is_one_of(name: Name, names: &[&str]) -> bool {
    names
        .iter()
        .any(|n| n.as_bytes().eq_ignore_ascii_case(name))
}

/// 标签名的长度；到结尾都没有分隔符时返回 `None`。
fn name_len(rest: &[u8]) -> Option<usize> {
    rest.iter()
        .position(|&b| is_space(b) || matches!(b, b'/' | b'>'))
}

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

fn find(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    let at = bytes
        .get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)?;
    Some(from + at)
}

/// 注释的结尾。`from` 是 `<!--` 之后的位置；`<!-->` 与 `<!--->` 也是完整的注释。
fn comment_end(html: &[u8], from: usize) -> Option<usize> {
    let rest = html.get(from..)?;
    if rest.starts_with(b">") {
        return Some(from + 1);
    }
    if rest.starts_with(b"->") {
        return Some(from + 2);
    }
    let mut at = from;
    loop {
        at = find(html, at, b"--")? + 2;
        let rest = &html[at..];
        if rest.starts_with(b">") {
            return Some(at + 1);
        }
        if rest.starts_with(b"!>") {
            return Some(at + 2);
        }
        // `--->` 也算结尾，只往前挪一个字符。
        at -= 1;
    }
}

/// 按 HTML 规范的属性状态机找标签的结尾（引号里的 `>` 不算），返回结尾位置与是否写成 `<x/>`。
fn tag_end(html: &[u8], mut at: usize) -> Option<(usize, bool)> {
    loop {
        // 属性名之前。
        while is_space(*html.get(at)?) {
            at += 1;
        }
        match *html.get(at)? {
            b'>' => return Some((at + 1, false)),
            b'/' => {
                at += 1;
                if *html.get(at)? == b'>' {
                    return Some((at + 1, true));
                }
                continue;
            }
            // 属性名：开头的 `=` 也算名字的一部分。
            _ => at += 1,
        }
        while !matches!(*html.get(at)?, b'/' | b'>' | b'=') && !is_space(html[at]) {
            at += 1;
        }
        while is_space(*html.get(at)?) {
            at += 1;
        }
        if html[at] != b'=' {
            continue;
        }
        at += 1;
        while is_space(*html.get(at)?) {
            at += 1;
        }
        match html[at] {
            quote @ (b'"' | b'\'') => at = find(html, at + 1, &[quote])? + 1,
            b'>' => {}
            _ => {
                while *html.get(at)? != b'>' && !is_space(html[at]) {
                    at += 1;
                }
            }
        }
    }
}

/// 纯文本元素的结束标签（`</style` 后面跟空白、`/` 或 `>`）从哪里开始。
fn raw_text_end(html: &[u8], mut from: usize, name: Name) -> Option<usize> {
    if is_one_of(name, &["plaintext"]) {
        return None;
    }
    loop {
        let close = find(html, from, b"</")?;
        let after = close + 2 + name.len();
        let next = *html.get(after)?;
        if html[close + 2..after].eq_ignore_ascii_case(name)
            && (is_space(next) || matches!(next, b'/' | b'>'))
        {
            return Some(close);
        }
        from = close + 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blitz_dom::DocumentConfig;
    use blitz_html::HtmlDocument;

    fn open_tags(html: &str) -> usize {
        estimate(html.as_bytes()).deepest
    }

    fn dom_depth(html: &str) -> usize {
        let config = DocumentConfig {
            ua_stylesheets: Vec::new(),
            ..DocumentConfig::default()
        };
        let doc = HtmlDocument::from_html(html, config);
        let mut pending = vec![(doc.root_node().id, 0)];
        let mut max = 0;
        while let Some((id, depth)) = pending.pop() {
            max = max.max(depth);
            let node = doc.get_node(id).unwrap();
            pending.extend(node.children.iter().map(|&child| (child, depth + 1)));
        }
        max
    }

    #[test]
    fn sloppy_but_shallow_mail_is_not_overestimated() {
        for (html, limit) in [
            ("<p>段落".repeat(5000), 1),
            (format!("<ul>{}</ul>", "<li>条目".repeat(5000)), 2),
            (
                format!("<table>{}</table>", "<tr><td>甲<td>乙".repeat(3000)),
                3,
            ),
            ("文字<br><img src=a>".repeat(5000), 0),
            (
                "<!--[if mso]><table><tr><td><![endif]--><div>x</div><!--[if mso]></td></tr></table><![endif]-->"
                    .repeat(3000),
                1,
            ),
            (
                "<style><!-- a > b {} --></style><p title=\"</p>\">1 < 2</p>".repeat(3000),
                1,
            ),
            (
                "<svg width=9><g><path d='M0 0'/><path d='M1 1'/></g></svg>".repeat(3000),
                2,
            ),
        ] {
            let start: String = html.chars().take(40).collect();
            assert_eq!(open_tags(&html), limit, "{start}");
            assert!(check_source(&html).is_ok());
        }
    }

    #[test]
    fn hidden_closing_tags_do_not_lower_the_estimate() {
        for unit in [
            "<div></span>",
            "<div title=\"</div>\">",
            "<div title='</div>' >",
            "<div a=</div>",
            "<div><!-- </div> -->",
            "<div><!-- --> <!-- </div> --!>",
            "<div><style></div></style>",
            "<div><title></div></title>",
            "<div><script><!--<script></script></div>--></script>",
            "<div><object></div></object>",
            "<span><p></span>",
            "<svg><g><![CDATA[></g>]]>",
            "<svg><link>",
            "<svg><title></svg>",
            "<p><b></p><svg><foreignObject>x</foreignObject></svg>",
            "<svg></p><path/>",
            "<form><object><form></form></object></form>",
            "<form><object></form></object></form>",
        ] {
            let html = unit.repeat(500);
            assert!(
                open_tags(&html) >= 499,
                "{unit} 只估出 {}",
                open_tags(&html)
            );
        }
    }

    /// 拿随机拼出来的错乱标签和真正的解析结果比：估算值不能比真实深度小。
    ///
    /// 每次只从几种标签里挑，先拼成对的，再随机删、插几处：错位的写法都是这样来的。
    #[test]
    fn estimate_never_falls_below_the_parsed_depth() {
        const NAMES: &[&str] = &[
            "div",
            "p",
            "span",
            "b",
            "a",
            "nobr",
            "table",
            "tr",
            "td",
            "tbody",
            "caption",
            "ul",
            "li",
            "dd",
            "h1",
            "form",
            "button",
            "select",
            "option",
            "object",
            "template",
            "rt",
            "svg",
            "g",
            "foreignObject",
            "desc",
            "title",
            "path",
            "math",
            "mi",
            "style",
            "script",
            "textarea",
            "iframe",
            "noscript",
            "body",
            "frameset",
        ];
        const OTHERS: &[&str] = &[
            "文字",
            "<br>",
            "<input>",
            "<link>",
            "<!--",
            "-->",
            "<![CDATA[",
            "]]>",
            "<!--<script>",
            "</p>",
            "</br>",
            " x='",
            "'>",
            "<",
        ];
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 16) as usize % n
        };
        for _ in 0..3000 {
            let picked: Vec<_> = (0..2 + next(3)).map(|_| NAMES[next(NAMES.len())]).collect();
            let mut unit = |max: usize| {
                let (mut out, mut open) = (Vec::new(), Vec::new());
                for _ in 0..1 + next(max) {
                    if next(3) == 0 {
                        out.extend(open.pop());
                    } else {
                        let name = picked[next(picked.len())];
                        let slash = if next(8) == 0 { "/" } else { "" };
                        out.push(format!("<{name} id={}{slash}>", next(9)));
                        open.push(format!("</{name}>"));
                    }
                    if next(4) == 0 {
                        out.push(OTHERS[next(OTHERS.len())].to_owned());
                    }
                }
                out.extend(open.into_iter().rev());
                for _ in 0..next(3) {
                    let at = next(out.len() + 1);
                    if at < out.len() && next(2) == 0 {
                        out.remove(at);
                    } else {
                        out.insert(at, format!("</{}>", picked[next(picked.len())]));
                    }
                }
                out.concat()
            };
            // 重复同一段：真有漏算，差距会随重复次数放大。
            let (before, repeated) = (unit(3), unit(6));
            let html = format!("{before}{}", repeated.repeat(25));
            let (estimated, actual) = (open_tags(&html), dom_depth(&html));
            assert!(
                actual <= estimated * 3 + 4,
                "[{before}] {repeated}：估 {estimated}，实际 {actual}"
            );
        }
    }
}
