//! SVG 的上限：挡掉会让 usvg 栈溢出或长时间卡住的引用关系。
//!
//! 图案、蒙版、裁剪、滤镜、`<use>` 引用别的元素时，usvg 会递归转换被引用的内容，绘制时也照样递归。
//! 它只限制单个文档的嵌套层数，不限制引用链的长度：8 MB 栈上最费栈的图案约 1000 个首尾相接就溢出，
//! 整个进程直接退出。每层引用两次下一层，耗时还会逐层翻倍。
//!
//! 所以在交给 usvg 之前，沿引用关系算出最深几层、总共要展开多少个元素。只许高估，不许低估。

use std::collections::HashMap;

use anyhow::{Result, bail};
use blitz_dom::BaseDocument;
use roxmltree::{Document, Node, ParsingOptions};
use simplecss::{AttributeOperator, PseudoClass, StyleSheet};

/// 沿引用关系最多几层元素。每层最多占 8 KB 栈，正常的图不超过几十层。
const MAX_LEVELS: usize = 200;

/// 展开全部引用后最多多少个元素。
const MAX_ELEMENTS: usize = 200_000;

/// `data:` 里的 SVG 最多再套几层 SVG。
const MAX_NESTED_IMAGES: usize = 2;

/// 继承来的引用最多允许几处绕回自己，见 [`Graph::follow`]。
const MAX_INHERITED_CYCLES: usize = 3;

/// 检查正文里直接写的 `<svg>`。
pub(crate) fn check_document(doc: &BaseDocument) -> Result<()> {
    let mut pending = vec![doc.root_node().id];
    while let Some(node) = pending.pop().and_then(|id| doc.get_node(id)) {
        if node
            .element_data()
            .is_some_and(|el| &*el.name.local == "svg")
        {
            // Blitz 把最外层的 `<svg>` 连同里面的内容整个交给 usvg。
            check(&node.svg_source())?;
        } else {
            pending.extend(node.children.iter().copied());
        }
    }
    Ok(())
}

/// 检查一张图片。不是 SVG 的一律放行。
pub(crate) fn check_image(bytes: &[u8]) -> Result<()> {
    measure_image(bytes, 0).map(drop)
}

fn check(source: &str) -> Result<()> {
    measure(source, 0).map(drop)
}

fn measure_image(bytes: &[u8], nested: usize) -> Result<Size> {
    // 压缩过的 SVG：邮件里见不到，而 usvg 解压时不限制大小。
    if bytes.starts_with(&[0x1f, 0x8b]) {
        bail!("不支持压缩的 SVG");
    }
    match std::str::from_utf8(bytes) {
        Ok(source) => measure(source, nested),
        Err(_) => Ok(Size::default()),
    }
}

/// 转换一个元素连同它引用的全部内容，要多少层、多少个元素。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Size {
    levels: usize,
    elements: usize,
}

fn measure(source: &str, nested: usize) -> Result<Size> {
    let options = ParsingOptions {
        // 与 usvg 一致。
        allow_dtd: true,
        ..ParsingOptions::default()
    };
    // 解析不了的 usvg 同样解析不了，不会往下走。
    let Ok(doc) = Document::parse_with_options(source, options) else {
        return Ok(Size::default());
    };
    // 与 usvg 一致：一个 `<style>` 里的几段文字（中间可以夹注释）先拼起来再解析。
    let styles: Vec<String> = doc
        .descendants()
        .filter(|node| node.tag_name().name() == "style")
        .map(|node| {
            node.children()
                .filter(Node::is_text)
                .filter_map(|text| text.text())
                .collect()
        })
        .collect();
    let mut graph = Graph::new(&doc, &styles, nested)?;
    graph.follow(doc.root_element(), false)
}

#[derive(Clone, Copy)]
struct Reference<'a> {
    id: &'a str,
    /// 子元素会不会继承：填充、描边、标记会，蒙版、裁剪、滤镜不会。
    inherited: bool,
}

impl<'a> Reference<'a> {
    fn all_in(property: &str, value: &'a str) -> impl Iterator<Item = Reference<'a>> + use<'a> {
        let inherited = !matches!(property, "mask" | "clip-path" | "filter");
        referenced_ids(value).map(move |id| Reference { id, inherited })
    }
}

struct Graph<'a, 'input> {
    /// 同一个 id 重复出现时，usvg 有的地方认第一个，有的地方认最后一个。
    ids: HashMap<&'a str, [Node<'a, 'input>; 2]>,
    /// 元素自己的填充、描边、蒙版、裁剪、滤镜、标记引用了哪些 id，不论写在属性还是样式表里。
    painted: HashMap<Node<'a, 'input>, Vec<Reference<'a>>>,
    /// `data:` 图片所在的元素 → 图片的大小。
    images: HashMap<Node<'a, 'input>, Size>,
    /// 算过的元素；`None` 表示正在算。
    known: HashMap<Node<'a, 'input>, Option<Size>>,
    /// 正在算的有几个，也就是 [`Graph::follow`] 递归了几层。
    active: usize,
    inherited_cycles: usize,
    visited: usize,
}

impl<'a, 'input> Graph<'a, 'input> {
    fn new(
        doc: &'a Document<'input>,
        styles: &'a [String],
        nested: usize,
    ) -> Result<Graph<'a, 'input>> {
        let css: Vec<_> = styles
            .iter()
            .flat_map(|text| StyleSheet::parse(text).rules)
            .map(|rule| {
                let ids: Vec<_> = rule
                    .declarations
                    .iter()
                    .flat_map(|d| Reference::all_in(d.name, d.value))
                    .collect();
                (rule.selector, ids)
            })
            .filter(|(_, ids)| !ids.is_empty())
            .collect();
        let mut graph = Graph {
            ids: HashMap::new(),
            painted: HashMap::new(),
            images: HashMap::new(),
            known: HashMap::new(),
            active: 0,
            inherited_cycles: 0,
            visited: 0,
        };
        for node in doc.descendants().filter(Node::is_element) {
            if let Some(id) = node.attribute("id") {
                graph.ids.entry(id).or_insert([node, node])[1] = node;
            }
            let mut painted: Vec<_> = node
                .attributes()
                .filter(|a| a.name() != "href" && a.name() != "id")
                .flat_map(|a| Reference::all_in(a.name(), a.value()))
                .collect();
            for (selector, ids) in &css {
                if selector.matches(&Styled(node)) {
                    painted.extend(ids);
                }
            }
            if !painted.is_empty() {
                graph.painted.insert(node, painted);
            }
            for href in node.attributes().filter(|a| a.name() == "href") {
                if let Some(bytes) = embedded_svg(href.value()) {
                    if nested >= MAX_NESTED_IMAGES {
                        bail!("SVG 里嵌套的图片超过 {MAX_NESTED_IMAGES} 层");
                    }
                    graph
                        .images
                        .insert(node, measure_image(&bytes, nested + 1)?);
                }
            }
        }
        Ok(graph)
    }

    /// 算出转换 `target` 要多少层、多少个元素。递归深度不超过 [`MAX_LEVELS`]。
    ///
    /// 引用绕回自己时 usvg 会断开其中一处，断哪一处与它的遍历顺序有关，这里没法预知，
    /// 所以有环就拒绝。例外是从上级元素继承来的引用（`inherited`）：
    /// `<g fill="url(#p)">` 里面定义 `p` 是正常写法，允许少量。
    fn follow(&mut self, target: Node<'a, 'input>, inherited: bool) -> Result<Size> {
        match self.known.get(&target) {
            Some(Some(size)) => return Ok(*size),
            Some(None) if inherited && self.inherited_cycles < MAX_INHERITED_CYCLES => {
                self.inherited_cycles += 1;
                return Ok(Size::default());
            }
            Some(None) => bail!("SVG 里的引用绕成了环"),
            None => {}
        }
        // 每跟一次引用至少深一层。先查再往下走，免得这里自己先溢出。
        if self.active >= MAX_LEVELS {
            bail!("SVG 的引用超过 {MAX_LEVELS} 层");
        }
        self.active += 1;
        self.known.insert(target, None);

        let mut size = Size::default();
        // `<use>` 展开的内容还会继承外面的填充，所以两类引用的层数相加，而不是取较大的。
        let (mut used, mut painted) = (0, 0);
        for ancestor in target.ancestors().skip(1) {
            self.visit()?;
            for next in self.painted_by(ancestor, true) {
                painted = painted.max(self.follow(next, true)?.levels);
            }
        }
        let mut pending = vec![(target, 1)];
        while let Some((node, level)) = pending.pop() {
            self.visit()?;
            size.levels = size.levels.max(level);
            size.elements += 1;
            if let Some(image) = self.images.get(&node) {
                used = used.max(image.levels);
                size.elements += image.elements;
            }
            for id in used_ids(node) {
                for next in self.targets(id) {
                    let next = self.follow(next, false)?;
                    used = used.max(next.levels);
                    size.elements += next.elements;
                }
            }
            for next in self.painted_by(node, false) {
                let next = self.follow(next, false)?;
                painted = painted.max(next.levels);
                size.elements += next.elements;
            }
            if size.elements > MAX_ELEMENTS {
                bail!("SVG 展开后超过 {MAX_ELEMENTS} 个元素");
            }
            if size.levels + used + painted > MAX_LEVELS {
                bail!("SVG 的嵌套与引用超过 {MAX_LEVELS} 层");
            }
            pending.extend(
                node.children()
                    .filter(Node::is_element)
                    .map(|child| (child, level + 1)),
            );
        }
        size.levels += used + painted;
        self.active -= 1;
        self.known.insert(target, Some(size));
        Ok(size)
    }

    fn targets(&self, id: &str) -> impl Iterator<Item = Node<'a, 'input>> + use<'a, 'input> {
        let [first, last] = self.ids.get(id).map_or([None; 2], |nodes| nodes.map(Some));
        first.into_iter().chain(last.filter(|_| first != last))
    }

    fn painted_by(&self, node: Node<'a, 'input>, inherited_only: bool) -> Vec<Node<'a, 'input>> {
        let references = self.painted.get(&node).map_or(&[][..], Vec::as_slice);
        references
            .iter()
            .filter(|reference| reference.inherited || !inherited_only)
            .flat_map(|reference| self.targets(reference.id))
            .collect()
    }

    /// 检查本身也要有上限：互相嵌套的元素会被反复走到。
    fn visit(&mut self) -> Result<()> {
        self.visited += 1;
        if self.visited > MAX_ELEMENTS {
            bail!("SVG 的引用关系太复杂");
        }
        Ok(())
    }
}

/// 元素用 `href` 引用了哪些 id。链接和动画的 `href` 不会被展开。
fn used_ids<'a>(node: Node<'a, '_>) -> impl Iterator<Item = &'a str> + use<'a> {
    let followed = !matches!(
        node.tag_name().name(),
        "a" | "animate" | "animateMotion" | "animateTransform" | "set" | "mpath"
    );
    let hrefs: Vec<_> = node
        .attributes()
        .filter(|a| followed && a.name() == "href" && !a.value().contains(':'))
        .map(|a| a.value())
        .collect();
    hrefs.into_iter().flat_map(referenced_ids)
}

/// `#a`、`url(#a)`、`url('#a')` 里的 `a`。
///
/// `href` 只以空白结尾，`url()` 还以引号、右括号结尾；分不清时两种都算。
fn referenced_ids(value: &str) -> impl Iterator<Item = &str> {
    value.match_indices('#').flat_map(|(at, _)| {
        let rest = &value[at + 1..];
        let long = rest.split(char::is_whitespace).next().unwrap_or_default();
        let short = long.split(['\'', '"', ')', ';']).next().unwrap_or_default();
        std::iter::once(short).chain((long != short).then_some(long))
    })
}

/// `data:` 地址里的内容，usvg 会当成 SVG 解析时才返回。
fn embedded_svg(href: &str) -> Option<Vec<u8>> {
    let url = data_url::DataUrl::process(href).ok()?;
    let mime = url.mime_type();
    let is_svg = mime.type_ == "image" && mime.subtype == "svg+xml";
    let is_text = mime.type_ == "text" && mime.subtype == "plain";
    (is_svg || is_text)
        .then(|| url.decode_to_vec().ok())
        .flatten()
        .map(|(bytes, _)| bytes)
}

/// 按 usvg 的规则匹配 `<style>` 里的选择器。
struct Styled<'a, 'input>(Node<'a, 'input>);

impl simplecss::Element for Styled<'_, '_> {
    fn parent_element(&self) -> Option<Self> {
        self.0.parent_element().map(Styled)
    }

    fn prev_sibling_element(&self) -> Option<Self> {
        self.0.prev_sibling_element().map(Styled)
    }

    fn has_local_name(&self, name: &str) -> bool {
        self.0.tag_name().name() == name
    }

    fn attribute_matches(&self, name: &str, operator: AttributeOperator) -> bool {
        self.0
            .attribute(name)
            .is_some_and(|value| operator.matches(value))
    }

    fn pseudo_class_matches(&self, class: PseudoClass) -> bool {
        matches!(class, PseudoClass::FirstChild) && self.prev_sibling_element().is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn svg(inner: &str) -> String {
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink'>{inner}</svg>"
        )
    }

    fn levels(inner: &str) -> usize {
        measure(&svg(inner), 0).unwrap().levels
    }

    fn data_url(source: &str) -> String {
        let hex: String = source.bytes().map(|b| format!("%{b:02x}")).collect();
        format!("data:image/svg+xml,{hex}")
    }

    /// `n` 个首尾相接的引用。`item(i, 下一个的 id)` 返回第 `i` 个。
    fn chain(n: usize, item: impl Fn(usize, String) -> String) -> String {
        (0..n).map(|i| item(i, format!("x{}", i + 1))).collect()
    }

    #[test]
    fn long_reference_chains_are_refused_however_they_are_written() {
        let forms: [fn(usize, String) -> String; 12] = [
            |i, next| format!("<pattern id='x{i}'><rect fill='url(#{next})'/></pattern>"),
            |i, next| {
                format!("<pattern id='x{i}'><rect style='fill: url( \"#{next}\" )'/></pattern>")
            },
            |i, next| format!("<mask id='x{i}' mask='url(#{next})'/>"),
            |i, next| format!("<clipPath id='x{i}'><path clip-path='url(#{next})'/></clipPath>"),
            |i, next| format!("<g id='x{i}'><use xlink:href='#{next}'/></g>"),
            |i, next| format!("<filter id='x{i}'><feImage href=' #{next}'/></filter>"),
            |i, next| format!("<marker id='x{i}'><path marker-end='url(#{next})'/></marker>"),
            // 引用写在样式表里，中间夹着注释。
            |i, next| {
                format!(
                    "<style>.c{i}{{ma<!-- -->sk:url(#{next})}}</style><mask id='x{i}'><g class='c{i}'/></mask>"
                )
            },
            |i, next| {
                format!(
                    "<style>#x{i} > rect{{fill:url('#{next}')}}</style><pattern id='x{i}'><rect/></pattern>"
                )
            },
            // 填充从外层元素继承进来。
            |i, next| format!("<g fill='url(#{next})'><pattern id='x{i}'><rect/></pattern></g>"),
            // id 重复。
            |i, next| {
                format!(
                    "<g id='x{i}'/><pattern id='x{i}'><rect fill='url(#{next})'/></pattern><g id='x{i}'/>\
                         <pattern id='x{i}'><rect fill='url(#{next})'/></pattern>"
                )
            },
            |i, next| format!("<g id='x{i})'><use href='#{next})'/></g>"),
        ];
        for (at, form) in forms.into_iter().enumerate() {
            let start =
                "<rect fill='url(#x0)' mask='url(#x0)'/><use href='#x0'/><use href='#x0)'/>";
            assert!(
                check(&svg(&format!("{start}{}", chain(20, form)))).is_ok(),
                "第 {at} 种写法"
            );
            let long = svg(&format!("{start}{}", chain(5000, form)));
            assert!(check(&long).is_err(), "第 {at} 种写法");
        }
    }

    #[test]
    fn levels_add_up_along_references() {
        assert_eq!(levels("<g><rect/></g>"), 3);
        // 根、图案、图案里的矩形共 3 层，再加上引用图案的 2 层。
        assert_eq!(
            levels("<pattern id='p'><rect/></pattern><rect fill='url(#p)'/>"),
            5
        );
        // `<use>` 里的内容再继承外面的填充：两边的层数都要算。
        let deep = format!("<g id='d'>{}{}</g>", "<g>".repeat(50), "</g>".repeat(50));
        let used = "<g fill='url(#p)'><use href='#d'/></g>";
        assert!(levels(&format!("{deep}<pattern id='p'><rect/></pattern>{used}")) >= 54);
    }

    #[test]
    fn deep_content_inside_each_link_counts() {
        // 链不长，但每一环里都套了很多层。
        let deep = format!("{}{}", "<g>".repeat(60), "</g>".repeat(60));
        let link = |i: usize, next: String| {
            format!("<pattern id='x{i}'>{deep}<rect fill='url(#{next})'/></pattern>")
        };
        assert!(check(&svg(&format!("<rect fill='url(#x0)'/>{}", chain(5, link)))).is_err());
        assert!(
            check(&svg(&"<g>".repeat(50_000))).is_ok(),
            "没闭合，usvg 也解析不了"
        );
        let nested = format!("{}{}", "<g>".repeat(5000), "</g>".repeat(5000));
        assert!(check(&svg(&nested)).is_err());
    }

    #[test]
    fn references_that_multiply_are_refused() {
        let doubling = |i: usize, next: String| {
            format!("<mask id='x{i}'><g mask='url(#{next})'/><g mask='url(#{next})'/></mask>")
        };
        assert!(check(&svg(&format!("<g mask='url(#x0)'/>{}", chain(8, doubling)))).is_ok());
        assert!(
            check(&svg(&format!(
                "<g mask='url(#x0)'/>{}",
                chain(40, doubling)
            )))
            .is_err()
        );
    }

    #[test]
    fn cycles_are_refused_except_harmless_inherited_ones() {
        assert!(check(&svg("<mask id='a'><g mask='url(#a)'/></mask>")).is_err());
        assert!(
            check(&svg(
                "<g id='a'><use href='#b'/></g><g id='b'><use href='#a'/></g>"
            ))
            .is_err()
        );
        // 在用到它的分组里面定义，是常见写法。
        let inside = "<g fill='url(#a)' clip-path='url(#c)'><defs><linearGradient id='a'/>\
                      <clipPath id='c'><path/></clipPath></defs><path/></g>";
        assert!(check(&svg(inside)).is_ok());
        // 链接、动画指回自己，不会被展开。
        assert!(check(&svg("<g id='a'><a href='#a'><animate href='#a'/></a></g>")).is_ok());
    }

    #[test]
    fn nested_svg_images_count_too() {
        let wrap = |inner: &str| svg(&format!("<image href='{}'/>", data_url(inner)));
        let once = wrap(&svg("<rect/>"));
        assert!(check(&once).is_ok());
        assert_eq!(measure(&once, 0).unwrap().levels, 4);
        assert!(check(&wrap(&wrap(&svg("")))).is_ok());
        assert!(check(&wrap(&wrap(&wrap(&svg(""))))).is_err());
        // 藏在里层的长链。
        let long = svg(&format!(
            "<rect fill='url(#x0)'/>{}",
            chain(5000, |i, next| format!(
                "<pattern id='x{i}'><rect fill='url(#{next})'/></pattern>"
            ))
        ));
        assert!(check(&wrap(&long)).is_err());
        assert!(check(&svg("<image href='data:image/png;base64,iVBORw0KGgo='/>")).is_ok());
    }

    #[test]
    fn ordinary_images_pass() {
        // 设计软件导出的常见样子：几百个裁剪、渐变、复用的符号。
        let parts: String = (0..500)
            .map(|i| {
                format!(
                    "<style>.s{i}{{fill:url(#g{i});clip-path:url(#c{i})}}</style>\
                     <linearGradient id='g{i}' xlink:href='#base'/><clipPath id='c{i}'><use href='#shape'/></clipPath>\
                     <g class='s{i}' mask='url(#m)' filter='url(#f)'><path d='M0 0h9v9z'/><use href='#shape'/></g>"
                )
            })
            .collect();
        let drawing = svg(&format!(
            "<defs><path id='shape' d='M0 0h1v1z'/><linearGradient id='base'><stop/></linearGradient>\
             <mask id='m'><rect fill='#fff'/></mask><filter id='f'><feGaussianBlur/></filter></defs>{parts}"
        ));
        let size = measure(&drawing, 0).unwrap();
        assert!(size.levels < 12, "{size:?}");
        for bytes in [
            drawing.as_bytes(),
            b"\x89PNG\r\n\x1a\n",
            b"GIF89a",
            b"not an image",
            b"",
        ] {
            assert!(check_image(bytes).is_ok());
        }
        assert!(check_image(&[0x1f, 0x8b, 8, 0]).is_err(), "压缩过的不解");
    }
}
