//! 阅读区的正文：Blitz 排版，按需渲染成固定高度的像素块（tile），由 `App::paint` 贴图。
//!
//! 只渲染可见范围上下各留一块余量的 tile，离开视野的丢掉，长邮件的内存因此有上限。

use std::collections::HashMap;
use std::sync::Arc;

use cpui::{Color, Frame, Rect};
use mail_core::model::{MessageBody, MessageId};
use mail_html::{HtmlView, Pixels, Resources, plain_text_to_html};

/// `custom_area` 的标签。
pub const BODY_TAG: u32 = 1;

/// 每块的高度（逻辑像素）。取 512：常见缩放比（1、1.25、1.5、1.75、2）下都是整数物理像素，块与块之间没有缝。
const TILE: f32 = 512.0;
/// 可见范围之外，上下各多保留几块。
const MARGIN_TILES: u32 = 1;

pub struct BodyView {
    pub message: MessageId,
    view: HtmlView,
    tiles: HashMap<u32, Pixels>,
    /// 内容或像素变化时递增，作为 `custom_area` 的 revision。
    revision: u64,
}

impl BodyView {
    pub fn new(message: MessageId, body: &MessageBody, width: f32, scale: f32) -> BodyView {
        let html = match (&body.html, &body.text) {
            (Some(html), _) => html.clone(),
            (None, Some(text)) => plain_text_to_html(text),
            (None, None) => String::from("<p style=\"color:#888\">（没有正文）</p>"),
        };
        let view = HtmlView::new(&html, Arc::new(Resources::new()), width, scale);
        BodyView {
            message,
            view,
            tiles: HashMap::new(),
            revision: 1,
        }
    }

    /// 按新的宽度或缩放比重新排版；没变化时什么也不做。
    pub fn layout(&mut self, width: f32, scale: f32) {
        if (self.view.width() - width).abs() < 0.5
            && (self.view.scale() - scale).abs() < f32::EPSILON
        {
            return;
        }
        self.view.resize(width, scale);
        self.tiles.clear();
        self.revision += 1;
    }

    pub fn height(&self) -> f32 {
        self.view.content_height().ceil().max(1.0)
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn blocked_remote(&self) -> usize {
        self.view.blocked_remote()
    }

    /// 确保内容里 `[top, bottom)` 这一段（逻辑像素）的 tile 都已渲染，并丢掉离得远的。
    pub fn ensure_visible(&mut self, top: f32, bottom: f32) {
        if self.render_range(top, bottom) {
            self.revision += 1;
        }
    }

    /// 渲染 `[top, bottom)` 缺的 tile、丢掉离得远的；返回是否渲染了新的。
    fn render_range(&mut self, top: f32, bottom: f32) -> bool {
        let height = self.height();
        let last = ((height / TILE).ceil() as u32).saturating_sub(1);
        let first_needed = ((top.max(0.0) / TILE) as u32).saturating_sub(MARGIN_TILES);
        let last_needed = (((bottom.max(0.0) / TILE) as u32) + MARGIN_TILES).min(last);

        self.tiles
            .retain(|index, _| *index + 1 >= first_needed && *index <= last_needed + 1);

        let mut rendered = false;
        for index in first_needed..=last_needed {
            if self.tiles.contains_key(&index) {
                continue;
            }
            let tile_top = index as f32 * TILE;
            let tile_height = TILE.min(height - tile_top);
            if tile_height <= 0.0 {
                continue;
            }
            self.tiles
                .insert(index, self.view.render(tile_top, tile_height));
            rendered = true;
        }
        rendered
    }

    /// 在 `rect`（正文区域在窗口里的位置）里贴出 tile，没渲染的地方画白底。
    ///
    /// 界面阶段只知道上一帧的位置：一次滚动（翻页、滚轮）露出的新内容要到绘制时才知道。
    /// 有视口时在这里按这一帧的真实位置补齐缺的 tile，否则滚动后会先白一块，直到下一帧。
    pub fn paint(&mut self, frame: &mut Frame<'_>, rect: Rect, viewport: Option<Rect>) {
        if let Some(view) = viewport {
            self.render_range(view.y - rect.y, view.y + view.h - rect.y);
        }
        frame.rect(rect, Color::hex(0xffffff));
        for (index, pixels) in &self.tiles {
            let y = rect.y + *index as f32 * TILE;
            frame.pixels((rect.x, y), pixels.width, pixels.height, &pixels.rgba, rect);
        }
    }

    /// 正文坐标处的链接。
    pub fn link_at(&self, x: f32, y: f32) -> Option<String> {
        self.view.link_at(x, y)
    }

    pub fn plain_text(&self) -> String {
        self.view.plain_text()
    }
}
