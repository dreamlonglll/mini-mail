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

pub(super) fn avatar_hue(key: &str) -> Color {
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
pub(super) fn avatar_initial(name: &str) -> String {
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
