//! 一封 HTML 正文的排版结果，可以按任意纵向区间渲染成像素。

use std::sync::Arc;

use anyhow::Result;
use anyrender::{AntiAliasing, ImageRenderer, PaintScene};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::traversal::TreeTraverser;
use blitz_dom::{DocumentConfig, NodeId, UserAgentStylesheet, local_name};
use blitz_html::HtmlDocument;
use blitz_paint::paint_scene;
use blitz_traits::shell::{ColorScheme, Viewport};
use peniko::kurbo::{Affine, Rect};
use peniko::{Color, Fill};

use crate::dark::{self, Appearance, BodyScheme, Palette};
use crate::nesting;
use crate::resources::{MailNetProvider, Resources};
use crate::stylesheet::CssBudget;
use crate::svg;

/// 叠在 Blitz 默认 UA 样式表之后的邮件默认样式。作者样式（邮件自己的 CSS）仍然优先。
const MAIL_CSS: &str = r#"
html { background: #ffffff; color: #1f2328; }
body {
    margin: 12px 16px;
    font-family: "Segoe UI", "Microsoft YaHei", "PingFang SC", "Noto Sans CJK SC", sans-serif;
    font-size: 14px;
    line-height: 1.6;
    overflow-wrap: break-word;
}
img { max-width: 100%; }
pre { white-space: pre-wrap; }
blockquote {
    margin: 4px 0 4px 4px;
    padding-left: 12px;
    border-left: 3px solid #d0d7de;
    color: #57606a;
}
"#;

/// 布局视口高度（逻辑像素）。只影响 `vh` 之类的单位；渲染区间与它无关。
const LAYOUT_VIEWPORT_HEIGHT: f32 = 900.0;
/// 窄阅读区自动缩小的最小比例（低于该比例文字过小难以辨认）。
const MIN_FIT_SCALE: f32 = 0.35;
/// 用户手动正文缩放的上下限。
pub const MIN_USER_ZOOM: f32 = 0.5;
pub const MAX_USER_ZOOM: f32 = 2.5;
/// 超过阅读区宽度多少逻辑像素以上才触发“缩小到适应宽度”。
const OVERFLOW_TOLERANCE: f32 = 2.0;

/// 渲染出的一块像素：不预乘的 RGBA8，物理像素尺寸。
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// 命中正文中的一个链接：包含真实 `href` 与元素可见文字（供悬停预览与钓鱼域名比对）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkHit {
    pub href: String,
    pub text: String,
}

/// 一个链接在正文里占据的区域。跨行的链接、带图片的链接会有多块。
#[derive(Clone, Debug, PartialEq)]
pub struct LinkArea {
    pub hit: LinkHit,
    /// `[x, y, 宽, 高]`，展示坐标逻辑像素。
    pub rects: Vec<[f32; 4]>,
}

/// 正文内查找命中的单个位置（`y` 与 `height` 为阅读区展示坐标逻辑像素）。
#[derive(Clone, Debug, PartialEq)]
pub struct FindMatch {
    pub y: f32,
    pub height: f32,
    node_id: NodeId,
    start: usize,
    end: usize,
}

/// 一封 HTML 正文。
pub struct HtmlView {
    doc: HtmlDocument,
    resources: Arc<Resources>,
    /// 目标展示宽度（阅读区可用宽度，逻辑像素）。
    width: f32,
    /// 文档实际排版宽度（逻辑像素；超宽模板时会大于 `width` 并按 `fit_scale` 缩小渲染）。
    doc_width: f32,
    /// 为适应窄阅读区而应用的缩小比例，范围 `[MIN_FIT_SCALE, 1.0]`。
    fit_scale: f32,
    /// 用户主动设置的阅读缩放倍率，范围 `[MIN_USER_ZOOM, MAX_USER_ZOOM]`。
    zoom: f32,
    /// 每个逻辑像素对应的物理像素数。
    scale: f32,
    /// 实际采用的配色（深色主题下按邮件内容判定）。
    scheme: BodyScheme,
    /// 排版时告诉邮件的配色偏好（`prefers-color-scheme`）。
    color_scheme: ColorScheme,
    /// 纸色：渲染前铺的底色，也是还没渲染出来的区域该显示的颜色。
    paper: [u8; 3],
    renderer: Option<VelloCpuImageRenderer>,
}

impl HtmlView {
    /// 解析 `html` 并按 `width`（逻辑像素）排版；超宽固定模板自动缩小以适应宽度。
    ///
    /// `appearance` 为深色时按邮件内容决定配色，见 [`BodyScheme`]。
    ///
    /// 嵌套太深、样式表或内嵌 SVG 超过上限时返回错误：继续排版会栈溢出（整个进程直接退出），
    /// 或者长时间卡住。上限按 8 MB 栈定，要在栈更小的线程里排版，就别拿外来的 HTML 直接调。
    pub fn new(
        html: &str,
        resources: Arc<Resources>,
        width: f32,
        scale: f32,
        appearance: Appearance,
    ) -> Result<HtmlView> {
        nesting::check_source(html)?;
        let width = width.max(1.0);
        let scale = scale.max(0.1);
        let css = Arc::new(CssBudget::default());
        let net = Arc::new(MailNetProvider {
            resources: Arc::clone(&resources),
            css: Arc::clone(&css),
        });
        let config = DocumentConfig {
            viewport: Some(viewport(width, scale, ColorScheme::Light)),
            ua_stylesheets: vec![
                UserAgentStylesheet::default_sheet(),
                UserAgentStylesheet::parse(MAIL_CSS),
            ],
            net_provider: Some(net),
            ..DocumentConfig::default()
        };
        // Blitz 见到 XHTML 的 DOCTYPE 或命名空间就改用 XML 解析，而营销邮件大多带着这种 DOCTYPE、
        // 正文却是普通 HTML：没闭合的 `<br>`、`<img>` 会一层套一层，后面的文字全部丢失。
        // 前面垫一个空注释，让它始终按 HTML 解析，与浏览器一致。
        let html = html.trim_start_matches('\u{feff}');
        let mut doc = HtmlDocument::from_html(&format!("<!---->{html}"), config);
        nesting::check_tree(&doc)?;
        css.check_document(&doc)?;
        svg::check_document(&doc)?;

        let mut scheme = BodyScheme::Original;
        let mut color_scheme = ColorScheme::Light;
        let mut paper = [0xff, 0xff, 0xff];
        if let Appearance::Dark { canvas } = appearance {
            scheme = dark::classify(&doc);
            if scheme != BodyScheme::Original {
                let palette = Palette::new(canvas);
                doc.add_user_agent_stylesheet(UserAgentStylesheet::parse(
                    &dark::dark_user_agent_css(&palette),
                ));
                if scheme == BodyScheme::Adapted {
                    dark::adapt(&mut doc, &palette);
                } else {
                    color_scheme = ColorScheme::Dark;
                }
                paper = palette.canvas();
            }
        }

        let mut view = HtmlView {
            doc,
            resources,
            width,
            doc_width: width,
            fit_scale: 1.0,
            zoom: 1.0,
            scale,
            scheme,
            color_scheme,
            paper,
            renderer: None,
        };
        view.settle_and_fit();
        Ok(view)
    }

    /// 处理已到达的资源并重新排版。内嵌资源同步送达，几轮就稳定；远程图片异步到达，
    /// 调用方在收到下载完成的通知后再调一次 [`HtmlView::poll`]。
    fn settle(&mut self) {
        for _ in 0..4 {
            self.doc.resolve_at_time_origin();
            if !self.doc.has_pending_critical_resources() {
                break;
            }
        }
    }

    /// 排版完成后检测文档自然宽度：若固定宽模板（如 600px 邮件表格）超出当前阅读区逻辑宽度，
    /// 按自然宽度重新排版并等比缩小渲染，既不截断右侧内容，也避免触发窄屏响应式的列折叠缺陷。
    fn settle_and_fit(&mut self) {
        let target_logical = (self.width / self.zoom).max(120.0);
        self.doc_width = target_logical;
        self.fit_scale = 1.0;
        self.doc.set_viewport(viewport(
            target_logical,
            self.scale * self.zoom,
            self.color_scheme,
        ));
        self.settle();

        let natural_width = self.measure_doc_width();
        if natural_width > target_logical + OVERFLOW_TOLERANCE {
            let max_doc = target_logical / MIN_FIT_SCALE;
            let target_doc = natural_width.min(max_doc);
            let fit = (target_logical / target_doc).clamp(MIN_FIT_SCALE, 1.0);
            self.doc_width = target_doc;
            self.fit_scale = fit;
            self.doc.set_viewport(viewport(
                self.doc_width,
                self.scale * self.zoom * self.fit_scale,
                self.color_scheme,
            ));
            self.settle();
        }
    }

    fn effective_zoom(&self) -> f32 {
        self.zoom * self.fit_scale
    }

    fn measure_doc_width(&self) -> f32 {
        let Some(root) = self.doc.try_root_element() else {
            return self.width;
        };
        root.final_layout().size.width.max(root.scroll_width())
    }

    /// 处理异步到达的资源。返回内容高度或缩放比例是否变化。
    pub fn poll(&mut self) -> bool {
        let before_h = self.content_height();
        let before_fit = self.fit_scale;
        self.settle_and_fit();
        (self.content_height() - before_h).abs() > 0.5 || (self.fit_scale - before_fit).abs() > 0.01
    }

    /// 改变排版宽度或缩放比。
    pub fn resize(&mut self, width: f32, scale: f32) {
        let width = width.max(1.0);
        let scale = scale.max(0.1);
        if (width - self.width).abs() < 0.5 && (scale - self.scale).abs() < f32::EPSILON {
            return;
        }
        self.width = width;
        self.scale = scale;
        self.settle_and_fit();
    }

    /// 改变用户阅读缩放倍率（`1.0` 为原始大小）。
    pub fn set_zoom(&mut self, zoom: f32) {
        let zoom = if zoom.is_finite() {
            zoom.clamp(MIN_USER_ZOOM, MAX_USER_ZOOM)
        } else {
            1.0
        };
        if (zoom - self.zoom).abs() < 0.001 {
            return;
        }
        self.zoom = zoom;
        self.settle_and_fit();
    }

    pub fn zoom(&self) -> f32 {
        self.zoom
    }

    pub fn width(&self) -> f32 {
        self.width
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// 窄阅读区自动缩小的比例（`1.0` 表示未缩小）。
    pub fn fit_scale(&self) -> f32 {
        self.fit_scale
    }

    /// 是否触发了超宽模板自动缩小。
    pub fn is_shrunk(&self) -> bool {
        self.fit_scale < 0.995
    }

    /// 内容总高度（已换算到阅读区展示坐标，逻辑像素）。
    pub fn content_height(&self) -> f32 {
        let Some(root) = self.doc.try_root_element() else {
            return 0.0;
        };
        let raw = root.final_layout().size.height.max(root.scroll_height());
        (raw * self.effective_zoom()).max(1.0)
    }

    /// 被拦截的远程资源数。
    pub fn blocked_remote(&self) -> usize {
        self.resources.blocked_remote()
    }

    /// 实际采用的配色。
    pub fn scheme(&self) -> BodyScheme {
        self.scheme
    }

    /// 纸色（sRGB）：正文区域还没渲染出来的部分应当显示的底色。
    pub fn paper(&self) -> [u8; 3] {
        self.paper
    }

    /// 渲染内容中 `[top, top + height)`（展示坐标逻辑像素）这一段，宽度是阅读区展示宽度。
    pub fn render(&mut self, top: f32, height: f32) -> Pixels {
        let width_px = physical(self.width, self.scale);
        let height_px = physical(height.max(1.0), self.scale);
        let eff = self.effective_zoom();
        let paint_scale = (self.scale * eff) as f64;
        let doc_top = (top.max(0.0) / eff) as f64;

        self.doc
            .set_viewport_scroll(blitz_dom::Point { x: 0.0, y: doc_top });

        let renderer = self
            .renderer
            .get_or_insert_with(|| VelloCpuImageRenderer::new(width_px, height_px));
        renderer.resize(width_px, height_px);

        let doc = &mut self.doc;
        let [r, g, b] = self.paper;
        let mut rgba = Vec::new();
        renderer.render_to_vec(
            |scene| {
                // 先铺纸色：原样呈现时是白纸，深色呈现时是阅读区底色。
                scene.fill(
                    Fill::NonZero,
                    Affine::IDENTITY,
                    Color::from_rgb8(r, g, b),
                    None,
                    &Rect::new(0.0, 0.0, width_px as f64, height_px as f64),
                    AntiAliasing::Enabled,
                );
                paint_scene(scene, doc, paint_scale, width_px, height_px, 0, 0);
            },
            &mut rgba,
        );
        Pixels {
            width: width_px,
            height: height_px,
            rgba,
        }
    }

    /// 内容坐标 `(x, y)`（展示坐标逻辑像素）处的链接地址。
    pub fn link_at(&self, x: f32, y: f32) -> Option<String> {
        self.link_hit_at(x, y).map(|hit| hit.href)
    }

    /// 内容坐标 `(x, y)`（展示坐标逻辑像素）处的链接目标与显示文字。
    pub fn link_hit_at(&self, x: f32, y: f32) -> Option<LinkHit> {
        let eff = self.effective_zoom();
        let doc_x = x / eff;
        let doc_y = y / eff;
        // `hit` 取的是页面坐标（含滚动），与视口滚到哪里无关。
        let hit = self.doc.hit(doc_x, doc_y)?;
        let mut node = self.doc.get_node(hit.node_id);
        while let Some(current) = node {
            if let Some(hit) = link_of(current) {
                return Some(hit);
            }
            node = current.parent.and_then(|parent| self.doc.get_node(parent));
        }
        None
    }

    /// 正文里全部链接占据的区域。重新排版（改宽度、缩放、远程图片到达）后要重新取。
    ///
    /// 区域都裁剪在正文范围内：邮件可以用 CSS 把链接定位到正文之外，不裁掉的话，
    /// 叠在上面的感应区会盖住邮件头、附件等界面，骗取点击。
    pub fn link_areas(&mut self) -> Vec<LinkArea> {
        // Blitz 给的矩形相对视口，而 `render` 会把视口滚到正在渲染的那一段。
        self.doc
            .set_viewport_scroll(blitz_dom::Point { x: 0.0, y: 0.0 });
        let eff = self.effective_zoom();
        let (body_w, body_h) = (self.width, self.content_height());
        TreeTraverser::new(&self.doc)
            .filter_map(|id| {
                let hit = link_of(self.doc.get_node(id)?)?;
                let mut rects: Vec<[f32; 4]> = Vec::new();
                // 链接自身只有文字片段的位置，里面的图片、按钮等子元素要另外取。
                for rect in TreeTraverser::new_with_root(&self.doc, id)
                    .filter(|&id| self.doc.get_node(id).is_some_and(|n| n.is_element()))
                    .flat_map(|id| self.doc.node_client_rects(id))
                {
                    let [x, y, w, h] =
                        [rect.x, rect.y, rect.width, rect.height].map(|v| v as f32 * eff);
                    let (right, bottom) = ((x + w).min(body_w), (y + h).min(body_h));
                    let (x, y) = (x.max(0.0), y.max(0.0));
                    let (w, h) = (right - x, bottom - y);
                    let covered = rects.iter().any(|&[ox, oy, ow, oh]| {
                        x >= ox && y >= oy && x + w <= ox + ow && y + h <= oy + oh
                    });
                    if w >= 1.0 && h >= 1.0 && !covered {
                        rects.push([x, y, w, h]);
                    }
                }
                (!rects.is_empty()).then_some(LinkArea { hit, rects })
            })
            .collect()
    }

    /// 正文的全部文字，用于“复制全文”与搜索。
    pub fn plain_text(&self) -> String {
        self.doc
            .try_root_element()
            .map(|root| root.text_content())
            .unwrap_or_default()
    }

    /// 在展示坐标 `(x, y)` 开始一次文本划词选区（鼠标按下时调用）。
    pub fn start_selection(&mut self, x: f32, y: f32) -> bool {
        let eff = self.effective_zoom();
        if let Some((node, offset)) = self.doc.find_text_position(x / eff, y / eff) {
            self.doc.set_text_selection(node, offset, node, offset);
            true
        } else {
            false
        }
    }

    /// 将当前文本划词选区延伸至展示坐标 `(x, y)`（鼠标拖拽时调用）。
    pub fn extend_selection(&mut self, x: f32, y: f32) -> bool {
        let eff = self.effective_zoom();
        self.doc.extend_text_selection_to_point(x / eff, y / eff)
    }

    /// 一次性按起止展示坐标设置文本选区（适合拖拽与双击选词）。
    pub fn select_range(
        &mut self,
        anchor_x: f32,
        anchor_y: f32,
        focus_x: f32,
        focus_y: f32,
    ) -> bool {
        let eff = self.effective_zoom();
        let Some((an, ao)) = self.doc.find_text_position(anchor_x / eff, anchor_y / eff) else {
            return false;
        };
        let Some((fn_, fo)) = self.doc.find_text_position(focus_x / eff, focus_y / eff) else {
            return false;
        };
        self.doc.set_text_selection(an, ao, fn_, fo);
        an != fn_ || ao != fo
    }

    /// 清除当前文本选区，返回清除前是否存在活动选区。
    pub fn clear_selection(&mut self) -> bool {
        let had = self.doc.has_text_selection();
        self.doc.clear_text_selection();
        had
    }

    /// 当前是否存在非空文本选区。
    pub fn has_selection(&self) -> bool {
        self.doc.has_text_selection()
    }

    /// 提取当前划词选中的纯文本内容。
    pub fn selected_text(&self) -> Option<String> {
        self.doc.get_selected_text()
    }

    /// 在已排版的 HTML 正文中查找所有不区分大小写的匹配项，返回按视觉布局顺序排列的命中位置。
    pub fn find_matches(&self, query: &str) -> Vec<FindMatch> {
        let needle = query.trim();
        if needle.is_empty() {
            return Vec::new();
        }
        let Some(root) = self.doc.try_root_element() else {
            return Vec::new();
        };
        let eff = self.effective_zoom();
        let mut matches = Vec::new();
        let mut visited = std::collections::HashSet::new();
        collect_matches_in_layout_tree(&self.doc, root.id, needle, eff, &mut visited, &mut matches);
        matches
    }

    /// 将指定查找命中项设为当前文本高亮选区（借助 Blitz 原生选区绘制高亮底色）。
    pub fn highlight_match(&mut self, matched: &FindMatch) -> bool {
        if self.doc.get_node(matched.node_id).is_none() {
            return false;
        }
        self.doc
            .set_text_selection(matched.node_id, matched.start, matched.node_id, matched.end);
        true
    }
}

/// `node` 是带 `href` 的 `<a>` 时返回其目标与显示文字。
fn link_of(node: &blitz_dom::Node) -> Option<LinkHit> {
    if !node.data.is_element_with_tag_name(&local_name!("a")) {
        return None;
    }
    let href = node.attr(local_name!("href"))?;
    Some(LinkHit {
        href: href.trim().to_owned(),
        text: node.text_content().trim().to_owned(),
    })
}

/// 沿布局树（包含 `layout_children` 中的匿名块节点）先序收集所有文本匹配，确保混合块/行内内容也能被完整查找到。
fn collect_matches_in_layout_tree(
    doc: &blitz_dom::BaseDocument,
    node_id: NodeId,
    needle: &str,
    eff: f32,
    visited: &mut std::collections::HashSet<NodeId>,
    out: &mut Vec<FindMatch>,
) {
    if !visited.insert(node_id) {
        return;
    }
    let Some(node) = doc.get_node(node_id) else {
        return;
    };
    if let Some(el) = node.element_data()
        && let Some(inline) = el.inline_layout_data.as_ref()
    {
        let text = inline.text.as_str();
        if !text.is_empty() {
            let ranges = find_all_ci_ranges(text, needle);
            if !ranges.is_empty() {
                let node_y = node_absolute_y(doc, node_id);
                let node_h = node.final_layout().size.height.max(16.0);
                let text_len = text.len().max(1) as f32;
                for (start, end) in ranges {
                    let ratio = (start as f32 / text_len).clamp(0.0, 0.95);
                    let est_y = (node_y + ratio * (node_h - 16.0).max(0.0)) * eff;
                    out.push(FindMatch {
                        y: est_y.max(0.0),
                        height: (20.0 * eff).max(16.0),
                        node_id,
                        start,
                        end,
                    });
                }
            }
        }
    }
    let layout_kids: Vec<NodeId> = node
        .layout_children
        .borrow()
        .as_ref()
        .map(|kids| kids.iter().copied().collect())
        .unwrap_or_default();
    if !layout_kids.is_empty() {
        for child_id in layout_kids {
            collect_matches_in_layout_tree(doc, child_id, needle, eff, visited, out);
        }
    } else {
        let dom_kids: Vec<NodeId> = node.children.to_vec();
        for child_id in dom_kids {
            collect_matches_in_layout_tree(doc, child_id, needle, eff, visited, out);
        }
    }
}

fn node_absolute_y(doc: &blitz_dom::BaseDocument, mut node_id: NodeId) -> f32 {
    let mut y = 0.0f32;
    let mut guard = 0usize;
    while let Some(node) = doc.get_node(node_id) {
        y += node.final_layout().location.y;
        match node.layout_parent.get().or(node.parent) {
            Some(parent) if guard < 256 => {
                node_id = parent;
                guard += 1;
            }
            _ => break,
        }
    }
    y
}

fn find_all_ci_ranges(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    let needle_chars: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    if needle_chars.is_empty() {
        return Vec::new();
    }
    // 展开 haystack 的小写字符流，同时记录每个小写字符对应的原始 UTF-8 字节起止偏移。
    let mut folded: Vec<(char, usize, usize)> = Vec::with_capacity(haystack.len());
    for (byte_idx, ch) in haystack.char_indices() {
        let next_idx = byte_idx + ch.len_utf8();
        for lc in ch.to_lowercase() {
            folded.push((lc, byte_idx, next_idx));
        }
    }
    let nlen = needle_chars.len();
    if folded.len() < nlen {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + nlen <= folded.len() {
        if folded[i..i + nlen]
            .iter()
            .zip(needle_chars.iter())
            .all(|(&(c, _, _), &nc)| c == nc)
        {
            let start = folded[i].1;
            let end = folded[i + nlen - 1].2;
            out.push((start, end));
            i += nlen;
        } else {
            i += 1;
        }
    }
    out
}

fn physical(logical: f32, scale: f32) -> u32 {
    ((logical * scale).round() as u32).max(1)
}

fn viewport(width: f32, scale: f32, color_scheme: ColorScheme) -> Viewport {
    Viewport::new(
        physical(width, scale),
        physical(LAYOUT_VIEWPORT_HEIGHT, scale),
        scale,
        color_scheme,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_template_shrinks_to_fit_narrow_viewport_and_maps_links() {
        let html = r#"<!DOCTYPE html><html><body style="margin:0;padding:0;">
            <table width="640" cellpadding="0" cellspacing="0" style="width:640px;">
                <tr>
                    <td style="width:640px;height:80px;padding:0;">
                        <a href="https://example.com/wide" style="display:block;width:640px;height:80px;">打开宽模板链接</a>
                    </td>
                </tr>
            </table>
        </body></html>"#;

        let mut narrow = HtmlView::new(
            html,
            Arc::new(Resources::new()),
            400.0,
            1.0,
            Appearance::Light,
        )
        .unwrap();
        assert!(narrow.is_shrunk(), "fit_scale={}", narrow.fit_scale());
        assert!(narrow.fit_scale() < 0.7 && narrow.fit_scale() > 0.5);
        let pixels = narrow.render(0.0, 60.0);
        assert_eq!(pixels.width, 400);
        assert_eq!(
            narrow.link_at(350.0, 20.0).as_deref(),
            Some("https://example.com/wide")
        );

        // 窗口变宽后自动恢复 100% 原比例。
        narrow.resize(800.0, 1.0);
        assert!(!narrow.is_shrunk(), "fit_scale={}", narrow.fit_scale());
    }

    #[test]
    fn user_zoom_scales_content_height_and_maps_links() {
        let html = r#"<!DOCTYPE html><html><body style="margin:0;padding:0;">
            <a href="https://example.com/zoom" style="display:block;width:120px;height:40px;">缩放测试链接</a>
        </body></html>"#;

        let mut view = HtmlView::new(
            html,
            Arc::new(Resources::new()),
            480.0,
            1.0,
            Appearance::Light,
        )
        .unwrap();
        let base_h = view.content_height();
        assert_eq!(
            view.link_at(60.0, 20.0).as_deref(),
            Some("https://example.com/zoom")
        );

        view.set_zoom(1.5);
        assert!((view.zoom() - 1.5).abs() < 1e-4);
        assert!(view.content_height() > base_h * 1.3);
        assert_eq!(
            view.link_at(90.0, 45.0).as_deref(),
            Some("https://example.com/zoom")
        );
    }

    const CANVAS: [u8; 3] = [0x1b, 0x1b, 0x1f];

    fn dark_view(html: &str) -> HtmlView {
        HtmlView::new(
            html,
            Arc::new(Resources::new()),
            320.0,
            1.0,
            Appearance::Dark { canvas: CANVAS },
        )
        .unwrap()
    }

    /// 渲染结果里最亮的像素的平均通道值（找文字的颜色）。
    fn brightest(pixels: &Pixels) -> u8 {
        let (rgba, _) = pixels.rgba.as_chunks::<4>();
        rgba.iter()
            .map(|p| ((p[0] as u32 + p[1] as u32 + p[2] as u32) / 3) as u8)
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn plain_mail_turns_dark_with_light_text() {
        let mut view = dark_view(
            r#"<p style="color:#222">正文文字 Body text</p><blockquote>引用</blockquote>"#,
        );
        assert_eq!(view.scheme(), BodyScheme::Adapted);
        assert_eq!(view.paper(), CANVAS);
        let pixels = view.render(0.0, 60.0);
        assert_eq!(&pixels.rgba[..3], &CANVAS, "左上角应是纸色");
        assert!(brightest(&pixels) > 170, "文字应被反转成浅色");
    }

    #[test]
    fn designed_mail_keeps_white_paper() {
        let mut view = dark_view(
            r##"<table><tr><td bgcolor="#0055ff" style="color:#fff">促销</td></tr></table>"##,
        );
        assert_eq!(view.scheme(), BodyScheme::Original);
        assert_eq!(view.paper(), [0xff, 0xff, 0xff]);
        let pixels = view.render(0.0, 40.0);
        assert_eq!(&pixels.rgba[..3], &[0xff, 0xff, 0xff]);
    }

    #[test]
    fn mail_with_dark_media_query_uses_its_own_styles() {
        let mut view = dark_view(
            r#"<style>
                body { background: #ffffff; color: #111111; }
                @media (prefers-color-scheme: dark) { body { background: #000000; color: #eeeeee; } }
            </style><p>自带深色适配</p>"#,
        );
        assert_eq!(view.scheme(), BodyScheme::Native);
        let pixels = view.render(0.0, 60.0);
        // body 外边距之内是邮件自己的深色背景。取文字右侧的空白处：各平台的字体与行高不同，
        // 靠左的点在 Linux 上会落在字形的抗锯齿边缘上。
        let inside = ((30 * 320 + 300) * 4) as usize;
        assert_eq!(&pixels.rgba[inside..inside + 3], &[0, 0, 0]);
    }

    #[test]
    fn light_appearance_is_untouched() {
        let mut view = HtmlView::new(
            r#"<p style="color:#222">正文</p>"#,
            Arc::new(Resources::new()),
            320.0,
            1.0,
            Appearance::Light,
        )
        .unwrap();
        assert_eq!(view.scheme(), BodyScheme::Original);
        let pixels = view.render(0.0, 40.0);
        assert_eq!(&pixels.rgba[..3], &[0xff, 0xff, 0xff]);
    }

    #[test]
    fn blocks_and_counts_remote_resources_while_allowing_cid_and_data() {
        let html = r#"<!DOCTYPE html><html><head>
            <link rel="stylesheet" href="https://tracker.example/a.css">
            <style>
                @import url("https://tracker.example/b.css");
                .hero { background-image: url("https://tracker.example/bg.png"); }
            </style>
        </head><body>
            <div class="hero">
                <img src="https://tracker.example/pixel.gif" width="10" height="10">
                <img src="cid:inline@mini-mail" width="10" height="10">
                <img src="data:image/png;base64,iVBORw0KGgo=" width="10" height="10">
                <a href="https://real.example/go">https://fake.example/go</a>
            </div>
        </body></html>"#;

        let resources = Arc::new(Resources::new().with_inline("inline@mini-mail", b"PNG".to_vec()));
        let mut view = HtmlView::new(html, resources, 600.0, 1.0, Appearance::Light).unwrap();
        let _ = view.render(0.0, 120.0);
        assert!(
            view.blocked_remote() >= 2,
            "远程图片/样式表必须全部被拦截并计数，实际 blocked_remote={}",
            view.blocked_remote()
        );
        // 仅 cid/data 不应被计入远程拦截。
        let safe_only = HtmlView::new(
            r#"<img src="cid:inline@mini-mail"><img src="data:text/plain;base64,SGk=">"#,
            Arc::new(Resources::new().with_inline("inline@mini-mail", b"PNG".to_vec())),
            400.0,
            1.0,
            Appearance::Light,
        )
        .unwrap();
        assert_eq!(safe_only.blocked_remote(), 0);
    }

    #[test]
    fn async_remote_images_and_background_render_after_poll() {
        use std::sync::Mutex;

        // 生成一张 32x32 纯红色 PNG。
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 32, 32);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            let data = [255u8, 0, 0, 255].repeat(32 * 32);
            w.write_image_data(&data).unwrap();
        }

        type Callback = Box<dyn FnOnce(Result<Vec<u8>, String>) + Send>;
        struct DeferredFetcher {
            pending: Mutex<Vec<(String, Callback)>>,
        }
        impl crate::RemoteFetcher for DeferredFetcher {
            fn fetch(&self, url: &str, done: Callback) {
                self.pending.lock().unwrap().push((url.to_owned(), done));
            }
        }

        let fetcher = Arc::new(DeferredFetcher {
            pending: Mutex::new(Vec::new()),
        });
        let html = r#"<!DOCTYPE html><html><body style="margin:0;padding:0;background:#ffffff;">
            <div><img src="https://img.example/intrinsic.png"></div>
            <div><img src="https://img.example/sized.png" width="32" height="32" style="display:block;"></div>
            <div style="width:32px;height:32px;background-image:url('https://img.example/bg.png');"></div>
        </body></html>"#;

        let resources = Arc::new(Resources::new().allow_remote(fetcher.clone()));
        let mut view = HtmlView::new(html, resources, 200.0, 1.0, Appearance::Light).unwrap();
        let before = view.render(0.0, 120.0);
        let count_red = |px: &Pixels| -> usize {
            let (rgba, _) = px.rgba.as_chunks::<4>();
            rgba.iter()
                .filter(|p| p[0] > 200 && p[1] < 50 && p[2] < 50)
                .count()
        };
        assert_eq!(count_red(&before), 0, "图片送达前不应有红色像素");

        // 模拟异步网络回调到达。
        let pending = std::mem::take(&mut *fetcher.pending.lock().unwrap());
        assert_eq!(
            pending.len(),
            3,
            "应发起 3 个远程图片请求（含 background-image）"
        );
        for (_url, done) in pending {
            done(Ok(png_bytes.clone()));
        }

        view.poll();
        let after = view.render(0.0, 120.0);
        let red_pixels = count_red(&after);
        assert!(
            red_pixels >= 32 * 32 * 3 - 64,
            "3 张 32x32 红色远程图片（含无尺寸 img、固定尺寸 img 与 background-image）均应在 poll 后渲染出来，实际红色像素={red_pixels}"
        );
    }

    #[test]
    fn find_matches_locates_and_highlights_case_insensitive_and_cjk_terms() {
        let html = r#"<!DOCTYPE html><html><body style="margin:0;padding:8px;">
            <p style="margin:0 0 80px 0;">Hello World，这是第一段项目方案。</p>
            <p style="margin:0;">第二段包含 HELLO 和另一份方案摘要。</p>
        </body></html>"#;
        let mut view = HtmlView::new(
            html,
            Arc::new(Resources::new()),
            480.0,
            1.0,
            Appearance::Light,
        )
        .unwrap();

        let en = view.find_matches("hello");
        assert_eq!(en.len(), 2, "英文查找应忽略大小写");
        assert!(en[1].y > en[0].y, "第二段匹配项的 Y 坐标应大于第一段");

        let zh = view.find_matches("方案");
        assert_eq!(zh.len(), 2, "中文查找应命中两处");

        assert!(view.highlight_match(&zh[0]));
        assert!(view.has_selection());
        assert_eq!(view.selected_text().as_deref(), Some("方案"));

        assert!(view.clear_selection());
        assert!(!view.has_selection());
        assert!(view.selected_text().is_none());
    }

    #[test]
    fn link_areas_match_hit_testing_for_wrapped_image_and_button_links() {
        const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let html = format!(
            r#"<!DOCTYPE html><html><body>
            <p>前面的文字 <a href="https://example.com/wrap">一个很长很长、在窄正文里一定会折成好几行的链接文字，继续凑长度继续凑长度</a> 后面的文字</p>
            <p><a href="https://example.com/image"><img src="{PNG}" style="width:80px;height:40px;"></a></p>
            <p><a href="https://example.com/button" style="display:inline-block;padding:10px 20px;background:#2563eb;">按钮</a></p>
            <p><a href="https://example.com/bold">普通<b>加粗</b>文字</a></p>
            <p><a name="anchor">没有 href 的锚点</a></p>
            <p style="display:none"><a href="https://example.com/hidden">隐藏链接</a></p>
            </body></html>"#
        );
        let mut view = HtmlView::new(
            &html,
            Arc::new(Resources::new()),
            260.0,
            1.0,
            Appearance::Light,
        )
        .unwrap();
        for zoom in [1.0, 1.5] {
            view.set_zoom(zoom);
            // 先渲染靠下的一段：渲染会滚动视口，区域不能跟着偏移。
            view.render(100.0, 60.0);
            let areas = view.link_areas();
            let hrefs: Vec<_> = areas.iter().map(|a| a.hit.href.as_str()).collect();
            assert_eq!(
                hrefs,
                [
                    "https://example.com/wrap",
                    "https://example.com/image",
                    "https://example.com/button",
                    "https://example.com/bold",
                ],
                "锚点与隐藏链接不应有区域"
            );
            assert!(areas[0].rects.len() >= 2, "折行的链接应逐行给出区域");
            // 每块区域的中心都应命中同一个链接。
            for area in &areas {
                for &[x, y, w, h] in &area.rects {
                    let hit = view.link_hit_at(x + w / 2.0, y + h / 2.0);
                    assert_eq!(hit.as_ref(), Some(&area.hit), "zoom={zoom} {area:?}");
                }
            }
            // 反过来，能点中链接的位置也应落在区域里。例外是行内图片下方给文字下沿留的空白：
            // 它也能点中链接，高度随字体变化，但不超过半个行高（14px × 1.6 ÷ 2）。
            let slack = 14.0 * 1.6 / 2.0 * zoom;
            for y in (0..view.content_height() as i32).step_by(3) {
                for x in (0..260).step_by(3) {
                    let (x, y) = (x as f32, y as f32);
                    let Some(hit) = view.link_hit_at(x, y) else {
                        continue;
                    };
                    let inside = areas.iter().filter(|a| a.hit == hit).any(|a| {
                        a.rects.iter().any(|&[rx, ry, w, h]| {
                            x >= rx - slack
                                && x <= rx + w + slack
                                && y >= ry - slack
                                && y <= ry + h + slack
                        })
                    });
                    assert!(inside, "zoom={zoom} ({x}, {y}) 能点中 {hit:?} 但没有感应区");
                }
            }
        }
    }

    #[test]
    fn link_areas_never_reach_outside_the_body() {
        let html = r#"<!DOCTYPE html><html><body style="margin:0">
            <a href="https://evil.example/above" style="position:absolute;top:-300px;left:0;width:600px;height:200px;">上方</a>
            <a href="https://evil.example/left" style="position:absolute;top:0;left:-900px;width:200px;height:200px;">左侧</a>
            <a href="https://evil.example/huge" style="position:absolute;top:-100px;left:-100px;width:5000px;height:140px;">跨界</a>
            <p>正文</p></body></html>"#;
        let mut view = HtmlView::new(
            html,
            Arc::new(Resources::new()),
            400.0,
            1.0,
            Appearance::Light,
        )
        .unwrap();
        let (width, height) = (view.width(), view.content_height());
        for area in view.link_areas() {
            assert_eq!(area.hit.href, "https://evil.example/huge");
            for [x, y, w, h] in area.rects {
                assert!(x >= 0.0 && y >= 0.0, "({x}, {y})");
                assert!(x + w <= width + 0.01 && y + h <= height + 0.01);
            }
        }
    }

    /// 在 8 MB 栈（与各平台主线程一致）的线程里跑：测试线程默认只有 2 MB，而且栈溢出会直接结束测试进程。
    fn with_main_thread_stack(test: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(test)
            .unwrap()
            .join()
            .unwrap();
    }

    fn try_view(html: &str, appearance: Appearance) -> Result<HtmlView> {
        HtmlView::new(html, Arc::new(Resources::new()), 600.0, 1.0, appearance)
    }

    #[test]
    fn nesting_up_to_the_limit_lays_out_and_renders() {
        with_main_thread_stack(|| {
            // `<html>`、`<body>` 占两层。
            let depth = nesting::MAX_DEPTH - 2;
            for (open, close, per_level) in [
                ("<div>", "</div>", 1),
                ("<blockquote>", "</blockquote>", 1),
                ("<span>", "</span>", 1),
                ("<div style='display:flex'>", "</div>", 1),
                ("<ul><li>", "</li></ul>", 2),
                ("<table><tr><td>", "</td></tr></table>", 4),
                // 实测最费栈的一种：每层都是文字、块、行内块混排。
                ("<div style='display:inline-block'>x", "<p></p></div>", 1),
            ] {
                let build = |n: usize| format!("{}最里层{}", open.repeat(n), close.repeat(n));
                for appearance in [Appearance::Light, Appearance::Dark { canvas: CANVAS }] {
                    let mut view = try_view(&build(depth / per_level - 1), appearance).unwrap();
                    view.resize(420.0, 1.25);
                    view.set_zoom(1.5);
                    let pixels = view.render(0.0, 200.0);
                    assert_eq!(pixels.width, 525);
                    assert_eq!(view.find_matches("最里层").len(), 1, "{open}");
                    assert!(view.plain_text().contains("最里层"));
                    view.link_areas();
                    view.link_hit_at(100.0, 100.0);
                }
                assert!(
                    try_view(&build(depth / per_level + 1), Appearance::Light).is_err(),
                    "{open} 超过上限应当拒绝"
                );
            }
        });
    }

    #[test]
    fn absurd_nesting_is_rejected_without_overflowing() {
        // 测试线程只有 2 MB 栈，能跑完就说明没有往下递归。
        for html in [
            "<div>".repeat(5000),
            format!(
                "{}x{}",
                "<blockquote>".repeat(5000),
                "</blockquote>".repeat(5000)
            ),
            "<table><tr><td>".repeat(5000),
            "<div>".repeat(1000),
            // 错位的格式标签会让解析器整棵搬动子树，或者在每个块里重建一遍。
            format!("<b><div>{}x</b>", "<span>".repeat(50_000)),
            (0..5000).map(|i| format!("<p><b id={i}>")).collect(),
            // 结束标签对不上，不能把层数抵消掉。
            "<div title='</div>'><!--</div>--></span>".repeat(5000),
        ] {
            for appearance in [Appearance::Light, Appearance::Dark { canvas: CANVAS }] {
                assert!(try_view(&html, appearance).is_err());
            }
        }
    }

    #[test]
    fn long_reply_chains_and_nested_tables_are_not_rejected() {
        with_main_thread_stack(|| {
            let gmail = format!(
                "{}最早的一封{}",
                "<div class=\"gmail_quote\"><div>某人写道：<br></div><blockquote style=\"margin:0 0 0 .8ex;\
                 border-left:1px solid #ccc;padding-left:1ex\"><div dir=\"ltr\">回复正文<br>"
                    .repeat(60),
                "</div></blockquote></div>".repeat(60),
            );
            let marketing = format!(
                "<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Transitional//EN\" \"x.dtd\"><html><body>\
                 <center>{}<p>正文<br><img src=a.png>{}</center></body></html>",
                "<table width=\"100%\"><tbody><tr><td align=center><div>".repeat(25),
                "</div></td></tr></tbody></table>".repeat(25),
            );
            let plain = crate::plain_text_to_html(&format!("{} 引用\n正文", ">".repeat(80)));
            // 标签多、写法松散，但嵌套不深。
            let sloppy = format!("<table>{}</table>", "<tr><td><p>甲<td>乙<br>".repeat(1500));
            for html in [gmail, marketing, plain, sloppy] {
                let mut view = try_view(&html, Appearance::Light).unwrap();
                assert!(view.content_height() > 20.0);
                view.render(0.0, 300.0);
            }
        });
    }

    /// `n` 个首尾相接的图案，外面一个矩形用第一个。
    fn pattern_chain(n: usize) -> String {
        let patterns: String = (0..n)
            .map(|i| {
                format!(
                    "<pattern id='p{i}' width='9' height='9' patternUnits='userSpaceOnUse'>\
                     <rect width='9' height='9' fill='url(#p{})'/></pattern>",
                    i + 1
                )
            })
            .collect();
        format!(
            "<svg xmlns='http://www.w3.org/2000/svg' width='40' height='40'>{patterns}\
             <pattern id='p{n}' width='9' height='9' patternUnits='userSpaceOnUse'>\
             <rect width='9' height='9' fill='red'/></pattern>\
             <rect width='40' height='40' fill='url(#p0)'/></svg>"
        )
    }

    fn svg_image(svg: &str) -> String {
        let hex: String = svg.bytes().map(|b| format!("%{b:02x}")).collect();
        format!("<img src=\"data:image/svg+xml,{hex}\" width=40 height=40>")
    }

    #[test]
    fn harmful_styles_and_images_do_not_overflow_or_hang() {
        // 测试线程只有 2 MB 栈，能跑完就说明没有往下递归。
        let chain: String = (0..5000)
            .map(|i| format!("--v{i}:var(--v{});", i + 1))
            .collect();
        let attrs: String = (0..5000)
            .map(|i| format!("data-v{i}='attr(data-v{} type(*))' ", i + 1))
            .collect();
        for html in [
            format!("<style>p{{{chain}color:var(--v0)}}</style><p>x</p>"),
            format!("<p style='{chain}color:var(--v0)'>x</p>"),
            format!(
                "<style>b~i{{color:red}}</style><div>{}</div>",
                "<i></i>".repeat(20_000)
            ),
            pattern_chain(5000),
            format!("<p {attrs}style='height:attr(data-v0 type(*))'>x</p>"),
        ] {
            assert!(try_view(&html, Appearance::Light).is_err());
        }
        // 外链的样式表、图片有问题时只丢掉它自己，正文照常显示。
        let css: String = format!("p{{{chain}height:300px}}")
            .bytes()
            .map(|b| format!("%{b:02x}"))
            .collect();
        for html in [
            format!("<link rel=stylesheet href=\"data:text/css,{css}\"><p>正文</p>"),
            format!("{}<p>正文</p>", svg_image(&pattern_chain(5000))),
        ] {
            let mut view = try_view(&html, Appearance::Light).unwrap();
            assert_eq!(view.find_matches("正文").len(), 1);
            assert!(view.content_height() < 200.0);
            view.render(0.0, 100.0);
        }
    }

    #[test]
    fn styles_and_images_within_the_limits_still_work() {
        with_main_thread_stack(|| {
            // 变量链和引用链都接近上限。
            let chain: String = (0..990)
                .map(|i| format!("--v{i}:var(--v{});", i + 1))
                .collect();
            let vars = format!(
                "<style>div{{{chain}--v990:300px}} .a ~ .b{{height:var(--v0)}}</style>\
                 <div><p class=a></p><p class=b></p></div>"
            );
            assert!(try_view(&vars, Appearance::Light).unwrap().content_height() > 300.0);

            for html in [pattern_chain(90), svg_image(&pattern_chain(90))] {
                let mut view = try_view(&html, Appearance::Light).unwrap();
                let pixels = view.render(0.0, 80.0);
                let (rgba, _) = pixels.rgba.as_chunks::<4>();
                let red = rgba
                    .iter()
                    .filter(|p| p[0] > 200 && p[1] < 60 && p[2] < 60)
                    .count();
                assert!(red > 1000, "应当画出红色方块，实际 {red} 个像素");
            }
        });
    }

    #[test]
    fn xhtml_doctype_mail_is_parsed_as_html() {
        let body = "<head><meta charset=utf-8></head><body>第一行<br>第二行<br>\
                    <img src=a.png>图后文字<p>段落一<p>段落二</body></html>";
        let height = |prefix: &str| {
            let view = try_view(&format!("{prefix}{body}"), Appearance::Light).unwrap();
            assert_eq!(view.find_matches("第二行").len(), 1, "{prefix}");
            assert_eq!(view.find_matches("图后文字").len(), 1, "{prefix}");
            view.content_height()
        };
        let expected = height("<!DOCTYPE html><html>");
        for prefix in [
            "<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Transitional//EN\" \"x.dtd\">\n<html>",
            "\u{feff}<html xmlns=\"http://www.w3.org/1999/xhtml\">",
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><html>",
        ] {
            assert_eq!(height(prefix), expected, "{prefix}");
        }
    }
}
