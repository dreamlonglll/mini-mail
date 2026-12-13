//! 一封 HTML 正文的排版结果，可以按任意纵向区间渲染成像素。

use std::sync::Arc;

use anyrender::{AntiAliasing, ImageRenderer, PaintScene};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::{DocumentConfig, UserAgentStylesheet, local_name};
use blitz_html::HtmlDocument;
use blitz_paint::paint_scene;
use blitz_traits::shell::{ColorScheme, Viewport};
use peniko::kurbo::{Affine, Rect};
use peniko::{Color, Fill};

use crate::resources::{MailNetProvider, Resources};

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
    /// 每个逻辑像素对应的物理像素数。
    scale: f32,
    renderer: Option<VelloCpuImageRenderer>,
}

impl HtmlView {
    /// 解析 `html` 并按 `width`（逻辑像素）排版；超宽固定模板自动缩小以适应宽度。
    pub fn new(html: &str, resources: Arc<Resources>, width: f32, scale: f32) -> HtmlView {
        let width = width.max(1.0);
        let scale = scale.max(0.1);
        let net = Arc::new(MailNetProvider {
            resources: Arc::clone(&resources),
        });
        let config = DocumentConfig {
            viewport: Some(viewport(width, scale)),
            ua_stylesheets: vec![
                UserAgentStylesheet::default_sheet(),
                UserAgentStylesheet::parse(MAIL_CSS),
            ],
            net_provider: Some(net),
            ..DocumentConfig::default()
        };
        let doc = HtmlDocument::from_html(html, config);
        let mut view = HtmlView {
            doc,
            resources,
            width,
            doc_width: width,
            fit_scale: 1.0,
            scale,
            renderer: None,
        };
        view.settle_and_fit();
        view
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

    /// 排版完成后检测文档自然宽度：若固定宽模板（如 600px 邮件表格）超出当前阅读区宽度，
    /// 按自然宽度重新排版并等比缩小渲染，既不截断右侧内容，也避免触发窄屏响应式的列折叠缺陷。
    fn settle_and_fit(&mut self) {
        self.doc_width = self.width;
        self.fit_scale = 1.0;
        self.doc.set_viewport(viewport(self.width, self.scale));
        self.settle();

        let natural_width = self.measure_doc_width();
        if natural_width > self.width + OVERFLOW_TOLERANCE {
            let max_doc = self.width / MIN_FIT_SCALE;
            let target_doc = natural_width.min(max_doc);
            let fit = (self.width / target_doc).clamp(MIN_FIT_SCALE, 1.0);
            self.doc_width = target_doc;
            self.fit_scale = fit;
            self.doc
                .set_viewport(viewport(self.doc_width, self.scale * self.fit_scale));
            self.settle();
        }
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
        (raw * self.fit_scale).max(1.0)
    }

    /// 被拦截的远程资源数。
    pub fn blocked_remote(&self) -> usize {
        self.resources.blocked_remote()
    }

    /// 渲染内容中 `[top, top + height)`（展示坐标逻辑像素）这一段，宽度是阅读区展示宽度。
    pub fn render(&mut self, top: f32, height: f32) -> Pixels {
        let width_px = physical(self.width, self.scale);
        let height_px = physical(height.max(1.0), self.scale);
        let paint_scale = (self.scale * self.fit_scale) as f64;
        let doc_top = (top.max(0.0) / self.fit_scale) as f64;

        self.doc
            .set_viewport_scroll(blitz_dom::Point { x: 0.0, y: doc_top });

        let renderer = self
            .renderer
            .get_or_insert_with(|| VelloCpuImageRenderer::new(width_px, height_px));
        renderer.resize(width_px, height_px);

        let doc = &mut self.doc;
        let mut rgba = Vec::new();
        renderer.render_to_vec(
            |scene| {
                // 白底：邮件按浅色背景设计，深色主题下也当作一张白纸显示。
                scene.fill(
                    Fill::NonZero,
                    Affine::IDENTITY,
                    Color::WHITE,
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
        let doc_x = x / self.fit_scale;
        let doc_y = y / self.fit_scale;
        // `hit` 取的是页面坐标（含滚动），与视口滚到哪里无关。
        let hit = self.doc.hit(doc_x, doc_y)?;
        let mut node = self.doc.get_node(hit.node_id);
        while let Some(current) = node {
            if current.data.is_element_with_tag_name(&local_name!("a"))
                && let Some(href) = current.attr(local_name!("href"))
            {
                return Some(LinkHit {
                    href: href.trim().to_owned(),
                    text: current.text_content().trim().to_owned(),
                });
            }
            node = current.parent.and_then(|parent| self.doc.get_node(parent));
        }
        None
    }

    /// 正文的全部文字，用于“复制全文”与搜索。
    pub fn plain_text(&self) -> String {
        self.doc
            .try_root_element()
            .map(|root| root.text_content())
            .unwrap_or_default()
    }
}

fn physical(logical: f32, scale: f32) -> u32 {
    ((logical * scale).round() as u32).max(1)
}

fn viewport(width: f32, scale: f32) -> Viewport {
    Viewport::new(
        physical(width, scale),
        physical(LAYOUT_VIEWPORT_HEIGHT, scale),
        scale,
        ColorScheme::Light,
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

        let mut narrow = HtmlView::new(html, Arc::new(Resources::new()), 400.0, 1.0);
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
        let mut view = HtmlView::new(html, resources, 600.0, 1.0);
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
        );
        assert_eq!(safe_only.blocked_remote(), 0);
    }
}
