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

/// 渲染出的一块像素：不预乘的 RGBA8，物理像素尺寸。
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// 一封 HTML 正文。
pub struct HtmlView {
    doc: HtmlDocument,
    resources: Arc<Resources>,
    /// 排版宽度，逻辑像素。
    width: f32,
    /// 每个逻辑像素对应的物理像素数。
    scale: f32,
    renderer: Option<VelloCpuImageRenderer>,
}

impl HtmlView {
    /// 解析 `html` 并按 `width`（逻辑像素）排版。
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
            scale,
            renderer: None,
        };
        view.settle();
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

    /// 处理异步到达的资源。返回内容高度是否变化。
    pub fn poll(&mut self) -> bool {
        let before = self.content_height();
        self.settle();
        (self.content_height() - before).abs() > 0.5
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
        self.doc.set_viewport(viewport(width, scale));
        self.settle();
    }

    pub fn width(&self) -> f32 {
        self.width
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// 内容总高度，逻辑像素。
    pub fn content_height(&self) -> f32 {
        let Some(root) = self.doc.try_root_element() else {
            return 0.0;
        };
        root.final_layout().size.height.max(root.scroll_height())
    }

    /// 被拦截的远程资源数。
    pub fn blocked_remote(&self) -> usize {
        self.resources.blocked_remote()
    }

    /// 渲染内容中 `[top, top + height)`（逻辑像素）这一段，宽度是整个排版宽度。
    pub fn render(&mut self, top: f32, height: f32) -> Pixels {
        let width_px = physical(self.width, self.scale);
        let height_px = physical(height.max(1.0), self.scale);
        let scale = self.scale as f64;

        self.doc.set_viewport_scroll(blitz_dom::Point {
            x: 0.0,
            y: top.max(0.0) as f64,
        });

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
                paint_scene(scene, doc, scale, width_px, height_px, 0, 0);
            },
            &mut rgba,
        );
        Pixels {
            width: width_px,
            height: height_px,
            rgba,
        }
    }

    /// 内容坐标 `(x, y)`（逻辑像素）处的链接地址。
    pub fn link_at(&self, x: f32, y: f32) -> Option<String> {
        // `hit` 取的是页面坐标（含滚动），与视口滚到哪里无关。
        let hit = self.doc.hit(x, y)?;
        let mut node = self.doc.get_node(hit.node_id);
        while let Some(current) = node {
            if current.data.is_element_with_tag_name(&local_name!("a"))
                && let Some(href) = current.attr(local_name!("href"))
            {
                return Some(href.trim().to_owned());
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
