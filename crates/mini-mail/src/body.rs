//! 阅读区的正文：Blitz 排版 + `mail_core::content` 纯文本/富文本后备视图。
//!
//! - HTML 正文由 Blitz 在 CPU 上排版并按 512px 分块按需渲染成像素，离开视野的块自动释放；
//! - 超宽固定模板（如 600px 营销邮件）在窄阅读区自动等比缩小以适应宽度；
//! - `cid:` 内嵌图片直接从本地缓存喂入 Blitz；远程图片仅在用户放行或发件人受信任时异步加载；
//! - 深色主题下按邮件内容选配色（见 [`mail_html::BodyScheme`]），普通邮件转成深底浅字；
//! - Blitz 若对异常 HTML 发生 panic，自动捕获并回落到 CPUI `rich_text` 后备视图；
//!   嵌套太深会栈溢出、捕获不了，由 [`HtmlView::new`] 提前拒绝，同样回落。

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cpui::{Color, Frame, IconName, Rect, Ui, Waker};
use mail_core::content::{Block, BlockKind, Document, Span};
use mail_core::model::{MessageBody, MessageId};
use mail_core::relay::client::RelayClient;
use mail_core::remote_fetch::RemoteImageLoader;
use mail_core::search::match_ranges;
use mail_html::{
    Appearance, BodyScheme, FindMatch, HtmlView, LinkArea, LinkHit, Pixels, RemoteFetcher,
    Resources, plain_text_to_html,
};

/// `custom_area` 的标签（阅读区正文与写信实时预览区区分）。
pub const BODY_TAG: u32 = 1;
pub const COMPOSE_PREVIEW_TAG: u32 = 3;

/// 每块的高度（逻辑像素）。取 512：常见缩放比（1、1.25、1.5、1.75、2）下都是整数物理像素，块与块之间没有缝。
const TILE: f32 = 512.0;
/// 可见范围之外，上下各多保留几块。
const MARGIN_TILES: u32 = 1;
/// 后备视图里列表最多缩进几级：再深就把文字挤出阅读区了。
const MAX_LIST_INDENT: u8 = 8;

/// 全局单调递增的 `custom_area` 版本号，确保重建 `BodyView` 后一定触发 CPUI 重绘。
static NEXT_BODY_REVISION: AtomicU64 = AtomicU64::new(1);

fn next_revision() -> u64 {
    NEXT_BODY_REVISION.fetch_add(1, Ordering::Relaxed)
}

/// 放行远程资源后的异步下载状态快照（供阅读区展示加载中/失败与重试反馈）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteLoadStatus {
    pub pending: usize,
    pub loaded: usize,
    pub failed: usize,
    pub last_error: Option<String>,
}

/// 远程图片从哪里取：直连下载，或经邮件服务器的图片代理（经服务器收发的账户；
/// 国内网络直连不了的图床由服务器代取）。
#[derive(Clone)]
pub enum RemoteImageSource {
    Direct(Arc<RemoteImageLoader>),
    Relay {
        loader: Arc<RemoteImageLoader>,
        client: RelayClient,
    },
    /// 经服务器收发的账户却连不上服务器（例如缺设备令牌）：每张图都以这个原因失败，不改走直连。
    Unavailable(String),
}

struct WakerRemoteFetcher {
    source: RemoteImageSource,
    dirty: Arc<AtomicBool>,
    stats: Arc<Mutex<RemoteLoadStatus>>,
    waker: Waker,
}

impl RemoteFetcher for WakerRemoteFetcher {
    fn fetch(&self, url: &str, done: Box<dyn FnOnce(Result<Vec<u8>, String>) + Send>) {
        if let Ok(mut stats) = self.stats.lock() {
            stats.pending += 1;
        }
        let dirty = Arc::clone(&self.dirty);
        let stats = Arc::clone(&self.stats);
        let waker = self.waker.clone();
        let url_owned = url.to_owned();
        let url_for_log = url_owned.clone();
        let finish: Box<dyn FnOnce(Result<Vec<u8>, String>) + Send> = Box::new(move |result| {
            match &result {
                Ok(_) => {
                    if let Ok(mut s) = stats.lock() {
                        s.pending = s.pending.saturating_sub(1);
                        s.loaded += 1;
                    }
                }
                Err(err) => {
                    log::warn!("加载邮件远程图片失败（{url_for_log}）：{err}");
                    if let Ok(mut s) = stats.lock() {
                        s.pending = s.pending.saturating_sub(1);
                        s.failed += 1;
                        s.last_error = Some(err.clone());
                    }
                }
            }
            done(result);
            dirty.store(true, Ordering::Release);
            waker.wake();
        });
        match &self.source {
            RemoteImageSource::Direct(loader) => loader.fetch(url_owned, finish),
            RemoteImageSource::Relay { loader, client } => {
                loader.fetch_via_relay(client.clone(), url_owned, finish);
            }
            RemoteImageSource::Unavailable(reason) => {
                // 不在 Blitz 的调用栈里同步回调，放到后台线程交回失败。
                let reason = reason.clone();
                std::thread::spawn(move || finish(Err(reason)));
            }
        }
    }
}

pub struct BodyView {
    pub message: MessageId,
    /// Blitz 视图；嵌套太深，或解析、渲染异常时为 `None`，自动回落到 `fallback`。
    view: Option<HtmlView>,
    tiles: HashMap<u32, Pixels>,
    /// 内容或像素变化时递增，作为 `custom_area` 的 revision。
    revision: u64,
    /// 当前排版下全部链接的区域，重新排版后清空、用到时再取。
    link_areas: Option<Arc<[LinkArea]>>,
    /// 是否放行了远程图片。
    allow_remote: bool,
    /// 排版时的外观；界面主题或“原样显示”切换后与之不符，就要重建。
    appearance: Appearance,
    /// 后台远程图片到达时由工作线程置位，下一帧触发 `poll_remote`。
    remote_dirty: Arc<AtomicBool>,
    /// 远程资源异步下载计数与最近一次失败原因。
    remote_stats: Arc<Mutex<RemoteLoadStatus>>,
    /// 后备结构化块文档（纯文本模式、Blitz 异常回落与“复制全文”共用）。
    fallback: Document,
}

impl BodyView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        message: MessageId,
        body: &MessageBody,
        inline_resources: &[(String, Vec<u8>)],
        remote_source: Option<RemoteImageSource>,
        waker: Option<Waker>,
        width: f32,
        scale: f32,
        appearance: Appearance,
    ) -> BodyView {
        let html = match (&body.html, &body.text) {
            (Some(html), _) if !html.trim().is_empty() => html.clone(),
            (_, Some(text)) if !text.trim().is_empty() => plain_text_to_html(text),
            _ => String::from("<p style=\"color:#888\">（没有正文）</p>"),
        };

        let remote_dirty = Arc::new(AtomicBool::new(false));
        let remote_stats = Arc::new(Mutex::new(RemoteLoadStatus::default()));
        let mut resources = Resources::new();
        for (cid, bytes) in inline_resources {
            resources = resources.with_inline(cid, bytes.clone());
        }
        let allow_remote = if let (Some(source), Some(waker)) = (remote_source, waker) {
            let fetcher = Arc::new(WakerRemoteFetcher {
                source,
                dirty: Arc::clone(&remote_dirty),
                stats: Arc::clone(&remote_stats),
                waker,
            });
            resources = resources.allow_remote(fetcher);
            true
        } else {
            false
        };

        let fallback = Document::from_body(body);
        let view = match std::panic::catch_unwind(AssertUnwindSafe(|| {
            HtmlView::new(&html, Arc::new(resources), width, scale, appearance)
        })) {
            Ok(Ok(view)) => Some(view),
            Ok(Err(reason)) => {
                log::warn!("邮件正文改用后备纯文本视图（message_id={message}）：{reason}");
                None
            }
            Err(_) => {
                log::error!("Blitz 解析邮件正文失败（message_id={message}），已切换后备纯文本视图");
                None
            }
        };

        BodyView {
            message,
            view,
            tiles: HashMap::new(),
            revision: next_revision(),
            link_areas: None,
            allow_remote,
            appearance,
            remote_dirty,
            remote_stats,
            fallback,
        }
    }

    pub fn allow_remote(&self) -> bool {
        self.allow_remote
    }

    pub fn remote_status(&self) -> RemoteLoadStatus {
        self.remote_stats
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    pub fn appearance(&self) -> Appearance {
        self.appearance
    }

    /// 实际采用的配色；Blitz 失败回落后备视图时按原样算。
    pub fn scheme(&self) -> BodyScheme {
        self.view
            .as_ref()
            .map_or(BodyScheme::Original, HtmlView::scheme)
    }

    pub fn is_blitz_failed(&self) -> bool {
        self.view.is_none()
    }

    pub fn fallback_doc(&self) -> &Document {
        &self.fallback
    }

    pub fn has_remote_images(&self) -> bool {
        self.blocked_remote() > 0 || self.fallback.remote_images > 0
    }

    /// 轮询已异步下载完成的远程图片；如有更新则清空旧像素块并递增版本号。
    pub fn poll_remote(&mut self) -> bool {
        if !self.remote_dirty.swap(false, Ordering::AcqRel) {
            return false;
        }
        if let Some(view) = &mut self.view {
            if std::panic::catch_unwind(AssertUnwindSafe(|| view.poll())).is_err() {
                log::error!("Blitz 轮询远程图片重排失败（message_id={}）", self.message);
            }
            self.tiles.clear();
            self.link_areas = None;
            self.revision = next_revision();
            return true;
        }
        false
    }

    /// 按新的宽度、DPI 缩放比或用户阅读缩放倍率重新排版；没变化时什么也不做。
    pub fn layout(&mut self, width: f32, scale: f32, zoom: f32) {
        let Some(view) = &mut self.view else {
            return;
        };
        let zoom = if zoom.is_finite() {
            zoom.clamp(0.5, 2.5)
        } else {
            1.0
        };
        if (view.width() - width).abs() < 0.5
            && (view.scale() - scale).abs() < f32::EPSILON
            && (view.zoom() - zoom).abs() < 0.001
        {
            return;
        }
        if std::panic::catch_unwind(AssertUnwindSafe(|| {
            view.resize(width, scale);
            view.set_zoom(zoom);
        }))
        .is_err()
        {
            log::error!(
                "Blitz 重排正文失败（message_id={}），切换后备视图",
                self.message
            );
            self.view = None;
            self.tiles.clear();
            return;
        }
        self.tiles.clear();
        self.link_areas = None;
        self.revision = next_revision();
    }

    pub fn height(&self) -> f32 {
        self.view
            .as_ref()
            .map_or(1.0, |v| v.content_height().ceil().max(1.0))
    }

    pub fn fit_scale(&self) -> f32 {
        self.view.as_ref().map_or(1.0, HtmlView::fit_scale)
    }

    pub fn is_shrunk(&self) -> bool {
        self.view.as_ref().is_some_and(HtmlView::is_shrunk)
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn blocked_remote(&self) -> usize {
        self.view.as_ref().map_or(0, HtmlView::blocked_remote)
    }

    /// 确保内容里 `[top, bottom)` 这一段（逻辑像素）的 tile 都已渲染，并丢掉离得远的。
    pub fn ensure_visible(&mut self, top: f32, bottom: f32) {
        if self.render_range(top, bottom) {
            self.revision = next_revision();
        }
    }

    /// 渲染 `[top, bottom)` 缺的 tile、丢掉离得远的；返回是否渲染了新的。
    fn render_range(&mut self, top: f32, bottom: f32) -> bool {
        if self.view.is_none() {
            return false;
        }
        let height = self.height();
        let last = ((height / TILE).ceil() as u32).saturating_sub(1);
        let first_needed = ((top.max(0.0) / TILE) as u32).saturating_sub(MARGIN_TILES);
        let last_needed = (((bottom.max(0.0) / TILE) as u32) + MARGIN_TILES).min(last);

        self.tiles
            .retain(|index, _| *index + 1 >= first_needed && *index <= last_needed + 1);

        let mut rendered = false;
        let mut panicked = false;
        if let Some(view) = &mut self.view {
            for index in first_needed..=last_needed {
                if self.tiles.contains_key(&index) {
                    continue;
                }
                let tile_top = index as f32 * TILE;
                let tile_height = TILE.min(height - tile_top);
                if tile_height <= 0.0 {
                    continue;
                }
                match std::panic::catch_unwind(AssertUnwindSafe(|| {
                    view.render(tile_top, tile_height)
                })) {
                    Ok(pixels) => {
                        self.tiles.insert(index, pixels);
                        rendered = true;
                    }
                    Err(_) => {
                        panicked = true;
                        break;
                    }
                }
            }
        }
        if panicked {
            log::error!(
                "Blitz 光栅化正文失败（message_id={}），切换后备视图",
                self.message
            );
            self.view = None;
            self.tiles.clear();
            return false;
        }
        rendered
    }

    /// 在 `rect`（正文区域在窗口里的位置）里贴出 tile，没渲染的地方画纸色。
    ///
    /// 界面阶段只知道上一帧的位置：一次滚动（翻页、滚轮）露出的新内容要到绘制时才知道。
    /// 有视口时在这里按这一帧的真实位置补齐缺的 tile，否则滚动后会先空一块，直到下一帧。
    pub fn paint(&mut self, frame: &mut Frame<'_>, rect: Rect, viewport: Option<Rect>) {
        if let Some(view) = viewport {
            self.render_range(view.y - rect.y, view.y + view.h - rect.y);
        }
        let [r, g, b] = self.view.as_ref().map_or([0xff; 3], HtmlView::paper);
        frame.rect(
            rect,
            Color::hex(((r as u32) << 16) | ((g as u32) << 8) | b as u32),
        );
        for (index, pixels) in &self.tiles {
            let y = rect.y + *index as f32 * TILE;
            frame.pixels((rect.x, y), pixels.width, pixels.height, &pixels.rgba, rect);
        }
    }

    /// 正文坐标处的链接（含真实 href 与显示文字）。
    pub fn link_hit_at(&self, x: f32, y: f32) -> Option<LinkHit> {
        self.view.as_ref()?.link_hit_at(x, y)
    }

    /// 全部链接在正文里的区域，供界面叠放悬停感应区。
    pub fn link_areas(&mut self) -> Arc<[LinkArea]> {
        let Some(view) = &mut self.view else {
            return Arc::default();
        };
        Arc::clone(self.link_areas.get_or_insert_with(|| {
            std::panic::catch_unwind(AssertUnwindSafe(|| view.link_areas()))
                .unwrap_or_else(|_| {
                    log::error!("计算正文链接区域失败（message_id={}）", self.message);
                    Vec::new()
                })
                .into()
        }))
    }

    /// 结构化纯文本（“复制全文”与转发引用用）。
    pub fn plain_text(&self) -> String {
        let text = self.fallback.plain_text();
        if !text.trim().is_empty() {
            return text;
        }
        self.view
            .as_ref()
            .map(HtmlView::plain_text)
            .unwrap_or_default()
    }

    /// 在正文展示坐标 `(x, y)` 处开始文本划词选区。
    pub fn start_selection(&mut self, x: f32, y: f32) -> bool {
        let Some(view) = &mut self.view else {
            return false;
        };
        let ok = std::panic::catch_unwind(AssertUnwindSafe(|| view.start_selection(x, y)))
            .unwrap_or(false);
        if ok {
            self.tiles.clear();
            self.revision = next_revision();
        }
        ok
    }

    /// 将当前文本划词选区延伸至展示坐标 `(x, y)`。
    pub fn extend_selection(&mut self, x: f32, y: f32) -> bool {
        let Some(view) = &mut self.view else {
            return false;
        };
        let ok = std::panic::catch_unwind(AssertUnwindSafe(|| view.extend_selection(x, y)))
            .unwrap_or(false);
        if ok {
            self.tiles.clear();
            self.revision = next_revision();
        }
        ok
    }

    /// 清除正文文本选区并刷新画面。
    pub fn clear_selection(&mut self) -> bool {
        let Some(view) = &mut self.view else {
            return false;
        };
        let had =
            std::panic::catch_unwind(AssertUnwindSafe(|| view.clear_selection())).unwrap_or(false);
        if had {
            self.tiles.clear();
            self.revision = next_revision();
        }
        had
    }

    /// 当前是否存在非空正文文本选区。
    pub fn has_selection(&self) -> bool {
        self.view.as_ref().is_some_and(HtmlView::has_selection)
    }

    /// 提取当前划词选中的文本内容。
    pub fn selected_text(&self) -> Option<String> {
        self.view.as_ref().and_then(HtmlView::selected_text)
    }

    /// 在 HTML 正文中查找匹配位置（按文档顺序返回）。
    pub fn find_matches(&self, query: &str) -> Vec<FindMatch> {
        self.view
            .as_ref()
            .map(|v| v.find_matches(query))
            .unwrap_or_default()
    }

    /// 高亮指定查找命中项并刷新像素块。
    pub fn highlight_match(&mut self, matched: &FindMatch) -> bool {
        let Some(view) = &mut self.view else {
            return false;
        };
        let ok = std::panic::catch_unwind(AssertUnwindSafe(|| view.highlight_match(matched)))
            .unwrap_or(false);
        if ok {
            self.tiles.clear();
            self.revision = next_revision();
        }
        ok
    }
}

/// 用 CPUI 原生 `rich_text` 渲染结构化后备正文（纯文本模式或 Blitz 异常回落）。
///
/// 返回本帧被点击的链接（含显示文字与目标 href）；`find_needle` 非空时高亮所有匹配片段。
pub fn render_fallback_body(
    ui: &mut Ui<'_>,
    doc: &Document,
    find_needle: Option<&str>,
) -> Option<LinkHit> {
    let terms: Vec<String> = find_needle
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| vec![s.to_lowercase()])
        .unwrap_or_default();
    let mut clicked_link: Option<LinkHit> = None;
    ui.column().w_fill().px(24).py(12).gap(10).children(|ui| {
        if doc.blocks.is_empty() {
            ui.text("（没有正文）").muted();
            return;
        }
        for (idx, block) in doc.blocks.iter().enumerate() {
            ui.key(idx, |ui| {
                if let Some(hit) = render_block(ui, block, &terms) {
                    clicked_link.get_or_insert(hit);
                }
            });
        }
    });
    clicked_link
}

fn render_block(ui: &mut Ui<'_>, block: &Block, terms: &[String]) -> Option<LinkHit> {
    if block.quote == 0 {
        return render_block_kind(ui, &block.kind, terms);
    }
    let theme = ui.theme();
    let mut clicked = None;
    let quote_levels = block.quote.min(4);
    ui.row()
        .w_fill()
        .pl((quote_levels as f32 - 1.0) * 10.0)
        .gap(10)
        .items_start()
        .children(|ui| {
            ui.column()
                .w(3)
                .h_fill()
                .bg(theme.border_strong)
                .rounded_sm()
                .children(|_| {});
            ui.column()
                .w_fill()
                .text_color(theme.muted_foreground)
                .children(|ui| {
                    clicked = render_block_kind(ui, &block.kind, terms);
                });
        });
    clicked
}

fn render_block_kind(ui: &mut Ui<'_>, kind: &BlockKind, terms: &[String]) -> Option<LinkHit> {
    let theme = ui.theme();
    match kind {
        BlockKind::Paragraph(spans) => render_spans(ui, spans, false, terms),
        BlockKind::Heading { level, spans } => {
            let mut clicked = None;
            let font_size = match level {
                1 => theme.font_size_title,
                2 => theme.font_size_heading,
                _ => theme.font_size + 1.0,
            };
            ui.column()
                .w_fill()
                .pt(4)
                .text_size(font_size)
                .children(|ui| {
                    clicked = render_spans(ui, spans, true, terms);
                });
            clicked
        }
        BlockKind::ListItem {
            marker,
            depth,
            spans,
        } => {
            let mut clicked = None;
            ui.row()
                .w_fill()
                .pl(f32::from((*depth).min(MAX_LIST_INDENT)) * 16.0)
                .gap(8)
                .items_start()
                .children(|ui| {
                    ui.text(marker).muted();
                    ui.column().w_fill().children(|ui| {
                        clicked = render_spans(ui, spans, false, terms);
                    });
                });
            clicked
        }
        BlockKind::Preformatted(code) => {
            ui.column()
                .w_fill()
                .p(12)
                .bg(theme.muted)
                .border(1, theme.border)
                .rounded_md()
                .children(|ui| {
                    ui.text(code).mono().text_sm().selectable();
                });
            None
        }
        BlockKind::Rule => {
            ui.separator();
            None
        }
        BlockKind::Image { src, alt } => {
            let label = if !alt.is_empty() {
                format!("图片：{alt}")
            } else {
                format!("图片：{src}")
            };
            ui.row()
                .w_fill()
                .px(10)
                .py(6)
                .gap(6)
                .items_center()
                .bg(theme.muted)
                .rounded_sm()
                .children(|ui| {
                    ui.icon(IconName::Image).text_color(theme.muted_foreground);
                    ui.text(label).text_sm().muted().truncate();
                });
            None
        }
        BlockKind::Table(rows) => {
            let mut clicked = None;
            ui.column()
                .w_fill()
                .border(1, theme.border)
                .rounded_md()
                .children(|ui| {
                    for (r_idx, row) in rows.iter().enumerate() {
                        ui.key(r_idx, |ui| {
                            if r_idx > 0 {
                                ui.separator();
                            }
                            let bg = if r_idx == 0 {
                                theme.muted
                            } else {
                                theme.background
                            };
                            ui.row()
                                .w_fill()
                                .px(10)
                                .py(6)
                                .gap(12)
                                .bg(bg)
                                .children(|ui| {
                                    for (c_idx, cell) in row.iter().enumerate() {
                                        ui.key(c_idx, |ui| {
                                            ui.column().w_fill().children(|ui| {
                                                if let Some(href) =
                                                    render_spans(ui, cell, r_idx == 0, terms)
                                                {
                                                    clicked.get_or_insert(href);
                                                }
                                            });
                                        });
                                    }
                                });
                        });
                    }
                });
            clicked
        }
    }
}

fn render_spans(
    ui: &mut Ui<'_>,
    spans: &[Span],
    force_bold: bool,
    terms: &[String],
) -> Option<LinkHit> {
    if spans.is_empty() {
        return None;
    }
    let theme = ui.theme();
    let mark = theme
        .warning
        .alpha(if theme.is_dark() { 0.42 } else { 0.30 });
    ui.rich_text::<LinkHit>(|t| {
        for span in spans {
            let ranges = if terms.is_empty() {
                Vec::new()
            } else {
                match_ranges(&span.text, terms)
            };
            if ranges.is_empty() {
                let mut run = if let Some(href) = &span.link {
                    t.link(
                        &span.text,
                        LinkHit {
                            href: href.clone(),
                            text: span.text.clone(),
                        },
                    )
                } else if span.code {
                    t.code(&span.text)
                } else {
                    t.text(&span.text)
                };
                if force_bold || span.bold {
                    run = run.font_bold();
                }
                if span.italic {
                    run = run.italic();
                }
                if span.underline {
                    run = run.underline();
                }
                if span.strike {
                    run = run.line_through();
                }
            } else {
                let mut at = 0usize;
                for range in ranges {
                    let parts = [(at..range.start, false), (range.start..range.end, true)];
                    for (sub, highlighted) in parts {
                        if sub.is_empty() {
                            continue;
                        }
                        let seg = &span.text[sub];
                        let mut run = if let Some(href) = &span.link {
                            t.link(
                                seg,
                                LinkHit {
                                    href: href.clone(),
                                    text: span.text.clone(),
                                },
                            )
                        } else if span.code {
                            t.code(seg)
                        } else {
                            t.text(seg)
                        };
                        if highlighted {
                            run = run.bg(mark);
                        }
                        if force_bold || span.bold {
                            run = run.font_bold();
                        }
                        if span.italic {
                            run = run.italic();
                        }
                        if span.underline {
                            run = run.underline();
                        }
                        if span.strike {
                            run = run.line_through();
                        }
                    }
                    at = range.end;
                }
                if at < span.text.len() {
                    let seg = &span.text[at..];
                    let mut run = if let Some(href) = &span.link {
                        t.link(
                            seg,
                            LinkHit {
                                href: href.clone(),
                                text: span.text.clone(),
                            },
                        )
                    } else if span.code {
                        t.code(seg)
                    } else {
                        t.text(seg)
                    };
                    if force_bold || span.bold {
                        run = run.font_bold();
                    }
                    if span.italic {
                        run = run.italic();
                    }
                    if span.underline {
                        run = run.underline();
                    }
                    if span.strike {
                        run = run.line_through();
                    }
                }
            }
        }
    })
    .selectable()
    .clicked_key()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body_view(html: String) -> BodyView {
        let body = MessageBody {
            html: Some(html),
            ..MessageBody::default()
        };
        BodyView::new(1, &body, &[], None, None, 400.0, 1.0, Appearance::Light)
    }

    /// 只画后备视图的界面。
    struct FallbackOnly(BodyView);

    impl cpui::App for FallbackOnly {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            render_fallback_body(ui, self.0.fallback_doc(), None);
        }
    }

    #[test]
    fn absurdly_nested_mail_falls_back_and_stays_readable() {
        // 真往下排版的话，5000 层会溢出测试线程的栈，整个测试进程直接退出。
        for (open, close) in [
            ("<div>", "</div>"),
            ("<blockquote>", "</blockquote>"),
            ("<ul><li>", "</li></ul>"),
            ("<table><tr><td>", "</td></tr></table>"),
        ] {
            let html = format!("{}最里层{}", open.repeat(5000), close.repeat(5000));
            let mut view = body_view(html);
            assert!(view.is_blitz_failed(), "{open}");
            assert!(view.plain_text().contains("最里层"), "{open}");
            view.layout(300.0, 1.25, 1.5);
            view.ensure_visible(0.0, 500.0);
            assert!(view.link_areas().is_empty());

            let mut target = cpui::Offscreen::new(400.0, 300.0, 1.0).expect("创建离屏画布失败");
            let mut ctx = cpui::Context::new(cpui::Theme::light());
            let mut app = FallbackOnly(view);
            for _ in 0..3 {
                ctx.frame(&mut target, &mut app);
            }
            let pixels = &target.snapshot().pixels;
            let inked = pixels.iter().filter(|&&p| p != pixels[0]).count();
            assert!(inked > 50, "{open} 的文字被挤出了画面，只有 {inked} 个像素");
        }
    }

    #[test]
    fn ordinary_reply_chain_keeps_html_view() {
        let html = format!(
            "{}最早的一封{}",
            "<div>回复<blockquote>".repeat(30),
            "</blockquote></div>".repeat(30)
        );
        assert!(!body_view(html).is_blitz_failed());
    }
}
