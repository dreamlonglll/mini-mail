use super::*;

/// 按窗口宽度算出侧栏与邮件列表这一帧实际用的宽度：放不下时先压邮件列表（到 LIST_MIN_W），
/// 再压侧栏（到 SIDEBAR_MIN_W），让阅读区尽量保有 READER_MIN_W。
pub(super) fn fit_panes(window_w: f32, sidebar: f32, list: f32) -> (f32, f32) {
    let overflow = sidebar + list + READER_MIN_W - window_w;
    if overflow <= 0.0 {
        return (sidebar, list);
    }
    let from_list = overflow.min((list - LIST_MIN_W).max(0.0));
    let from_sidebar = (overflow - from_list).min((sidebar - SIDEBAR_MIN_W).max(0.0));
    (sidebar - from_sidebar, list - from_list)
}

/// 按当前帧实际展示的侧栏宽度（展开、折叠或动效过渡中）计算邮件列表适配宽度：
/// 侧栏收窄释放空间后，在窄窗下邮件列表自动平滑舒展回用户设定的宽度，同时保障阅读区至少保留 `READER_MIN_W`。
pub(super) fn fit_list_for_sidebar(window_w: f32, shown_sidebar: f32, list: f32) -> f32 {
    let overflow = shown_sidebar + list + READER_MIN_W - window_w;
    if overflow <= 0.0 {
        return list;
    }
    let from_list = overflow.min((list - LIST_MIN_W).max(0.0));
    list - from_list
}

/// 按归一化展开进度 `expand_t ∈ [0, 1]` 在折叠窄轨宽度与展开目标宽度之间插值。
pub(super) fn sidebar_shown_width(expanded_w: f32, expand_t: f32) -> f32 {
    let t = expand_t.clamp(0.0, 1.0);
    SIDEBAR_COLLAPSED_W + (expanded_w.max(SIDEBAR_COLLAPSED_W) - SIDEBAR_COLLAPSED_W) * t
}

/// 侧栏与右侧主内容区之间的 5px 分隔条（与 `cpui::Resizable` 视觉及交互保持一致）：
/// - 展开稳态（`can_resize == true`）：悬停/聚焦高亮、横向拖拽调宽与键盘左右/Home/End 微调；
/// - 折叠态或动效过渡中（`can_resize == false`）：保持同等 5px 占位与 1px 细线，杜绝宽跳变与误导光标。
pub(super) fn sidebar_split_divider(
    ui: &mut Ui<'_>,
    can_resize: bool,
    split_origin_x: f32,
    window_w: f32,
    sidebar_width: &mut f32,
) {
    let t = ui.theme();
    if !can_resize {
        motion::sync_flag(ui, "sb-split-active", false);
        ui.row()
            .h_fill()
            .w(SIDEBAR_SPLITTER_W)
            .px(2)
            .children(|ui| {
                ui.row()
                    .fill()
                    .rounded(t.radius_sm)
                    .bg(t.border)
                    .children(|_| {});
            });
        return;
    }

    let max_w = SIDEBAR_MAX_W
        .min(window_w - SIDEBAR_SPLITTER_W - (LIST_MIN_W + READER_MIN_W))
        .max(SIDEBAR_MIN_W);
    let was_active = ui.local("sb-split-active", || false);
    let glow = ui.animate_with(
        "sb-split-glow",
        if was_active { 1.0 } else { 0.0 },
        motion::fast(),
    );
    let line_color = t.border.mix(t.accent, glow);
    let radius = t.radius_sm;
    let shown = (*sidebar_width).clamp(SIDEBAR_MIN_W, max_w);
    let resp = ui
        .canvas(SIDEBAR_SPLITTER_W, Sizing::FILL)
        .focusable()
        .keys(&[Key::Left, Key::Right, Key::Home, Key::End])
        .aria_role(Role::Splitter)
        .aria_label("调整侧栏宽度")
        .aria_range(f64::from(shown), f64::from(SIDEBAR_MIN_W), f64::from(max_w))
        .paint(move |p| {
            let h = p.size().1;
            p.rounded(Rect::new(2.0, 0.0, 1.0, h), radius, line_color);
        });
    if resp.hovered() || resp.pressed() {
        ui.set_cursor(CursorIcon::ResizeHorizontal);
    }
    let was_pressed = ui.local("sb-split-pressed", || false);
    if resp.pressed()
        && !was_pressed
        && let Some((px, _)) = ui.input().pointer
    {
        let grab = px - resp.rect().x;
        ui.local_mut("sb-split-grab", || SIDEBAR_SPLITTER_W * 0.5, |g| *g = grab);
    }
    ui.local_mut("sb-split-pressed", || false, |p| *p = resp.pressed());
    if resp.pressed()
        && let Some((px, _)) = ui.input().pointer
    {
        let grab = ui.local("sb-split-grab", || SIDEBAR_SPLITTER_W * 0.5);
        let next = ((px - split_origin_x) - grab).clamp(SIDEBAR_MIN_W, max_w);
        if (next - *sidebar_width).abs() > 0.25 {
            *sidebar_width = next;
        }
    }
    if resp.focused() {
        const STEP: f32 = 16.0;
        let cur = (*sidebar_width).clamp(SIDEBAR_MIN_W, max_w);
        let next = if ui.key_pressed_on(&resp, Key::Left) {
            Some((cur - STEP).clamp(SIDEBAR_MIN_W, max_w))
        } else if ui.key_pressed_on(&resp, Key::Right) {
            Some((cur + STEP).clamp(SIDEBAR_MIN_W, max_w))
        } else if ui.key_pressed_on(&resp, Key::Home) {
            Some(SIDEBAR_MIN_W)
        } else if ui.key_pressed_on(&resp, Key::End) {
            Some(max_w)
        } else {
            None
        };
        if let Some(w) = next {
            *sidebar_width = w;
        }
    }
    let active_now = resp.hovered() || resp.pressed() || resp.focus_ring() > 0.0;
    motion::sync_flag(ui, "sb-split-active", active_now);
}

/// 星标的琥珀色（深色主题稍亮一点）。
pub(super) fn star_color(t: &cpui::Theme) -> Color {
    if t.is_dark() {
        Color::hex(0xfbbf24)
    } else {
        Color::hex(0xf59e0b)
    }
}

/// 工具栏里分隔两组图标按钮的竖线。
pub(super) fn toolbar_divider(ui: &mut Ui<'_>) {
    let border = ui.theme().border;
    ui.row().w(1).h(18).mx(6).bg(border).children(|_| {});
}

/// 头像配色：同一个地址永远是同一种颜色，便于在列表里按颜色认人。
const AVATAR_HUES: [u32; 8] = [
    0x2563eb, 0x7c3aed, 0xdb2777, 0xea580c, 0x059669, 0x0891b2, 0x4f46e5, 0xca8a04,
];

pub(crate) fn avatar_hue(key: &str) -> Color {
    // FNV-1a：稳定、跨平台一致，不受 HashMap 随机种子影响。
    let hash = key
        .trim()
        .to_lowercase()
        .bytes()
        .fold(0x811c_9dc5_u32, |h, b| {
            (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
        });
    Color::hex(AVATAR_HUES[hash as usize % AVATAR_HUES.len()])
}

/// 头像上的字：名字里第一个字母或汉字（英文转大写）；没有就用 `?`。
pub(crate) fn avatar_initial(name: &str) -> String {
    name.chars()
        .find(|c| c.is_alphanumeric())
        .map_or_else(|| "?".to_owned(), |c| c.to_uppercase().collect())
}

/// 彩色首字母圆形头像（发件人 / 账户）。颜色由邮箱地址决定，文字取名字首字。
pub(super) fn sender_avatar(ui: &mut Ui<'_>, name: &str, key: &str, size: f32) {
    let t = ui.theme();
    let hue = avatar_hue(if key.is_empty() { name } else { key });
    let (bg, fg) = if t.is_dark() {
        (
            t.background.mix(hue, 0.34),
            hue.mix(Color::hex(0xffffff), 0.55),
        )
    } else {
        (
            t.background.mix(hue, 0.15),
            hue.mix(Color::hex(0x000000), 0.1),
        )
    };
    ui.row()
        .size(size, size)
        .center()
        .rounded(size / 2.0)
        .bg(bg)
        .children(|ui| {
            ui.text(avatar_initial(name))
                .text_size((size * 0.44).round().max(11.0))
                .font_semibold()
                .text_color(fg);
        });
}
