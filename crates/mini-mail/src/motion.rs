//! 界面动效令牌与可中断过渡辅助。
//!
//! 设计原则（遵循克制、即时反馈、可中断与减弱动效）：
//! - 曲线来自标准自定义贝塞尔，不用内建弱曲线，也绝不在 UI 交互里用 `ease-in`。
//! - 常规 UI 动效均 ≤ 250ms；模态与空状态欢迎编排 ≤ 300ms。
//! - 所有过渡基于 CPUI `Ui::animate_with`：随时可从当前位置反向/重定位，且到达目标后自动停止重绘（空闲 0 CPU）。
//! - 键盘快捷键与高频列表逐行入场不做动画；减弱动效（Windows 关闭系统动画或 `MINI_MAIL_REDUCED_MOTION=1`）下
//!   去掉位移与编排延迟，只保留柔和的透明度/颜色过渡帮助理解状态变化。

use std::hash::Hash;

use cpui::{Easing, Motion, Rect, Response, Ui};

/// 强 ease-out：入场、状态显现、反馈（`cubic-bezier(0.23, 1, 0.32, 1)`）。
pub const EASE_OUT: Easing = Easing::CubicBezier(0.23, 1.0, 0.32, 1.0);
/// 强 ease-in-out：屏内移动与指示器滑移（`cubic-bezier(0.77, 0, 0.175, 1)`）。
pub const EASE_IN_OUT: Easing = Easing::CubicBezier(0.77, 0.0, 0.175, 1.0);
/// 抽屉 / 面板曲线（`cubic-bezier(0.32, 0.72, 0, 1)`）。
pub const EASE_DRAWER: Easing = Easing::CubicBezier(0.32, 0.72, 0.0, 1.0);

/// 悬停进入（110ms：指针触达即响应，轻盈无粘滞）。
pub const HOVER_IN_SEC: f32 = 0.11;
/// 悬停退出（170ms：柔和淡出，避免突兀闪烁）。
pub const HOVER_OUT_SEC: f32 = 0.17;
/// 高频列表悬停/选中穿梭（150ms：快速扫过相邻行也能紧跟指针）。
pub const HOVER_GLIDE_SEC: f32 = 0.15;
/// 按压微反馈（140ms）。
pub const PRESS_SEC: f32 = 0.14;
/// 列表行悬停/选中、未读点、星标、清除按钮（160ms）。
pub const FAST_SEC: f32 = 0.16;
/// 浮层/弹出面板入场（180ms）。
pub const POPOVER_IN_SEC: f32 = 0.18;
/// 阅读区切换邮件、向导步骤切换（200ms）。
pub const STANDARD_SEC: f32 = 0.20;
/// 抽屉 / 侧栏展开与折叠（240ms 抽屉曲线：首帧立即启动、收尾丝滑减速，保持 ≤ 300ms 桌面 UI 上限）。
pub const DRAWER_SEC: f32 = 0.24;
/// 状态条、首次欢迎页总编排窗口（280ms）。
pub const WELCOME_TOTAL_MS: f32 = 280.0;

pub fn hover_in() -> Motion {
    Motion::new(HOVER_IN_SEC).easing(EASE_OUT)
}

pub fn hover_out() -> Motion {
    Motion::new(HOVER_OUT_SEC).easing(EASE_OUT)
}

pub fn hover_glide() -> Motion {
    Motion::new(HOVER_GLIDE_SEC).easing(EASE_OUT)
}

pub fn press() -> Motion {
    Motion::new(PRESS_SEC).easing(EASE_OUT)
}

pub fn fast() -> Motion {
    Motion::new(FAST_SEC).easing(EASE_OUT)
}

pub fn popover_in() -> Motion {
    Motion::new(POPOVER_IN_SEC).easing(EASE_OUT)
}

pub fn standard() -> Motion {
    Motion::new(STANDARD_SEC).easing(EASE_OUT)
}

pub fn slide() -> Motion {
    Motion::new(STANDARD_SEC).easing(EASE_DRAWER)
}

/// 侧栏折叠/展开与大型抽屉面板过渡（240ms `EASE_DRAWER`）。
pub fn drawer() -> Motion {
    Motion::new(DRAWER_SEC).easing(EASE_DRAWER)
}

/// 计算侧栏在展开态（`expand_t = 1.0`）与窄图标栏（`expand_t = 0.0`）之间切换时的双层透明度与微位移：
/// 返回 `(expanded_alpha, rail_alpha, expanded_dx, rail_dx)`。
///
/// - 展开层在 `expand_t ∈ [0.25, 1.0]` 线性显隐，并伴随最多 `-14px` 的左收/左出微位移，
///   在外层 `overflow_hidden` 裁切下内容始终保持固定宽度，绝不发生逐帧文本重排与挤压抖动；
/// - 图标栏在 `expand_t ∈ [0.0, 0.45]` 反向显现，并在末尾伴随最多 `-6px` 的轻盈落位，
///   使两套排版在狭窄过渡带干净交接，无重影碰撞。
pub fn sidebar_morph_layers(expand_t: f32) -> (f32, f32, f32, f32) {
    let t = expand_t.clamp(0.0, 1.0);
    let expanded_alpha = ((t - 0.25) / 0.75).clamp(0.0, 1.0);
    let rail_alpha = ((0.45 - t) / 0.45).clamp(0.0, 1.0);
    let expanded_dx = -(1.0 - t) * 14.0;
    let rail_dx = -t * 6.0;
    (expanded_alpha, rail_alpha, expanded_dx, rail_dx)
}

/// 屏内元素移动/变形（菜单穿梭胶囊、向导进度条滑移，240ms 强 ease-in-out）。
pub fn glide() -> Motion {
    Motion::new(0.24).easing(EASE_IN_OUT)
}

/// 非对称悬停过渡：移入 110ms 快速点亮，移出 170ms 柔和消退。
pub fn hover_fade(ui: &mut Ui<'_>, key: impl Hash, hovered: bool) -> f32 {
    let m = if hovered { hover_in() } else { hover_out() };
    ui.animate_with(key, if hovered { 1.0 } else { 0.0 }, m)
}

/// 读取上一帧记录的交互态 `(hovered, pressed)`。
///
/// 渲染完组件拿到本帧 `Response` 后必须调用 [`sync_interaction`] 写回并在变化时请求重绘，
/// 避免 CPUI 在空闲态切换相邻项时少跑一帧导致悬停态“隔行生效”。
pub fn read_interaction(ui: &mut Ui<'_>, key: impl Hash) -> (bool, bool) {
    ui.local(("motion-inter", key), || (false, false))
}

/// 将本帧 `Response` 的 `hovered` / `pressed` 写回局部状态；只要发生翻转就立即请求下一帧重绘。
pub fn sync_interaction(ui: &mut Ui<'_>, key: impl Hash, resp: &Response) {
    let hovered = resp.hovered();
    let pressed = resp.pressed();
    let changed = ui.local_mut(
        ("motion-inter", key),
        || (false, false),
        |state| {
            if state.0 != hovered || state.1 != pressed {
                *state = (hovered, pressed);
                true
            } else {
                false
            }
        },
    );
    if changed {
        ui.request_repaint();
    }
}

/// 写回单个布尔交互标记（如拖拽悬停目标）；状态变化时主动请求重绘。
pub fn sync_flag(ui: &mut Ui<'_>, key: impl Hash, now: bool) {
    let changed = ui.local_mut(
        key,
        || false,
        |flag| {
            if *flag != now {
                *flag = now;
                true
            } else {
                false
            }
        },
    );
    if changed {
        ui.request_repaint();
    }
}

/// 减弱动效下把位移动画折成 0，保留空间稳定；正常模式按 `(1 - progress) * distance` 收敛到 0。
pub fn settle_offset(distance_px: f32, progress: f32, reduced: bool) -> f32 {
    if reduced {
        0.0
    } else {
        distance_px * (1.0 - progress.clamp(0.0, 1.0))
    }
}

/// 按钮按压微沉降偏移（遵循 `animate` / `emil-design-eng` 140ms 强 `ease-out` 即时反馈）：
/// 标准模式下随按压进度沉降最多 `1.2px`，减弱动效下折叠为 `0.0`（保留色彩反馈）。
pub fn press_offset(press_progress: f32, reduced: bool) -> f32 {
    if reduced {
        0.0
    } else {
        1.2 * press_progress.clamp(0.0, 1.0)
    }
}

/// 为新增操作按钮包裹符合 `animate` / `emil-design-eng` 规范的可中断动效：
/// - 悬停（160ms 强 `EASE_OUT`）：平滑推进悬停/强调态底色；
/// - 按压（140ms 强 `EASE_OUT`）：即刻按压色彩压深 + 标准模式 `1.2px` 微沉降（减弱动效零位移）；
/// - 激活态（`active`，160ms 强 `EASE_OUT`）：切换类操作按钮在常规/激活配色间平滑过渡；
/// - 底层始终渲染 CPUI 原生按钮，完整保留键盘焦点环、AccessKit 角色与 tooltip。
pub fn animated_action(
    ui: &mut Ui<'_>,
    key: impl Hash + Copy,
    active: bool,
    reduced: bool,
    build: impl FnOnce(&mut Ui<'_>) -> Response,
) -> Response {
    let (was_hovered, was_pressed) = read_interaction(ui, ("ab", key));
    let hov = hover_fade(ui, ("ab-hov", key), was_hovered);
    let prs = ui.animate_with(
        ("ab-prs", key),
        if was_pressed { 1.0 } else { 0.0 },
        press(),
    );
    let act = ui.animate_with(("ab-act", key), if active { 1.0 } else { 0.0 }, fast());

    let base = ui.theme();
    let mut th = base;
    let active_bg = base
        .background
        .mix(base.accent, if base.is_dark() { 0.28 } else { 0.14 });
    if act > 0.01 {
        th.secondary = base.secondary.mix(active_bg, act);
        th.secondary_foreground = base.secondary_foreground.mix(base.accent, act);
        th.muted = base.muted.mix(active_bg, act * 0.85);
        th.foreground = base.foreground.mix(base.accent, act);
        th.border_strong = base.border_strong.mix(base.accent, act * 0.65);
    }
    if hov > 0.01 {
        th.surface = th.surface.mix(th.muted, hov * 0.35);
    }
    if prs > 0.01 {
        let press_tint = base.foreground;
        th.accent = th.accent.mix(th.accent_active, prs);
        th.danger = th.danger.mix(th.danger_active, prs);
        th.secondary = th.secondary.mix(press_tint, prs * 0.08);
        th.muted = th.muted.mix(press_tint, prs * 0.07);
        th.surface = th.surface.mix(press_tint, prs * 0.06);
    }

    let dy = press_offset(prs, reduced);
    let resp = ui.with_theme(th, |ui| {
        ui.row().offset(0.0, dy).items_center().children(build)
    });
    sync_interaction(ui, ("ab", key), &resp);
    resp
}

/// 推动一个“当 `token` 改变就重新播放”的可中断入场过渡，返回 `progress ∈ [from, 1.0]`。
///
/// - 首次看到某个 `token` 时从 `from` 平滑过渡到 `1.0`；
/// - 中途再次改变 `token` 时立刻重定位，从 `from` 重新收敛，绝不阻塞点击；
/// - 减弱动效时使用更短的纯淡入时长（150ms），不带位移。
pub fn enter_on_change<T: PartialEq + Clone + 'static>(
    ui: &mut Ui<'_>,
    key: impl Hash + Copy,
    token: T,
    from: f32,
    motion: Motion,
    reduced: bool,
) -> f32 {
    let mut changed = false;
    ui.local_mut(
        ("enter-token", key),
        || None::<T>,
        |last| {
            if last.as_ref() != Some(&token) {
                *last = Some(token);
                changed = true;
            }
        },
    );
    let from = from.clamp(0.0, 0.99);
    if changed {
        // 先归位到起点，再在同一帧立刻以真实 motion 启动向 1.0 的过渡。
        let _ = ui.animate_with(("enter-val", key), from, Motion::new(0.0));
    }
    let effective = if reduced {
        Motion::new(0.15).easing(EASE_OUT)
    } else {
        motion
    };
    ui.animate_with(("enter-val", key), 1.0, effective)
}

/// 推动一个“仅在首次之后 `token` 改变时才重新播放”的淡入过渡，返回 `progress ∈ [from, 1.0]`。
///
/// 与 [`enter_on_change`] 的区别：首次出现时直接停在 `1.0`（避免应用冷启动时列表等高频区域闪一下），
/// 之后每次 `token` 改变都从 `from` 平滑过渡到 `1.0`，可随时中断。
pub fn fade_on_change<T: PartialEq + Clone + 'static>(
    ui: &mut Ui<'_>,
    key: impl Hash + Copy,
    token: T,
    from: f32,
    motion: Motion,
    reduced: bool,
) -> f32 {
    let mut changed = false;
    let initial = token.clone();
    ui.local_mut(
        ("fade-token", key),
        move || initial,
        |last| {
            if *last != token {
                *last = token;
                changed = true;
            }
        },
    );
    let from = from.clamp(0.0, 0.99);
    if changed {
        let _ = ui.animate_with(("fade-val", key), from, Motion::new(0.0));
    }
    let effective = if reduced {
        Motion::new(0.15).easing(EASE_OUT)
    } else {
        motion
    };
    ui.animate_with(("fade-val", key), 1.0, effective)
}

/// 屏内指示条/胶囊的一维区间滑移状态（位置 `x` 与宽度 `w` 同步过渡）。
///
/// CPUI 的 `Ui::animate_with` 会按 `|to - from| * seconds` 缩放时长（为 `[0, 1]` 设计），
/// 直接传像素坐标会把时长放大几十倍。这里用单一 `[0, 1]` 进度驱动起点到终点的区间插值：
/// - 切换目标项时从当前视觉 `(shown_x, shown_w)` 立刻启程，随时可打断且绝不跳变；
/// - 目标项未变而布局微调（窗口缩放 / 字号变化）时直接贴合目标，不滞后漂移；
/// - 减弱动效时直接落位，不做水平滑移。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpanTrack<T> {
    target: T,
    from_x: f32,
    from_w: f32,
    to_x: f32,
    to_w: f32,
    shown_x: f32,
    shown_w: f32,
}

impl<T: PartialEq + Copy> SpanTrack<T> {
    pub fn new(target: T, x: f32, w: f32) -> Self {
        Self {
            target,
            from_x: x,
            from_w: w,
            to_x: x,
            to_w: w,
            shown_x: x,
            shown_w: w,
        }
    }

    /// 同步最新目标与测量到的 `(target_x, target_w)`；返回是否需要重启 `[0, 1]` 进度通道。
    pub fn sync(&mut self, target: T, target_x: f32, target_w: f32, reduced: bool) -> bool {
        if reduced {
            self.target = target;
            self.from_x = target_x;
            self.from_w = target_w;
            self.to_x = target_x;
            self.to_w = target_w;
            self.shown_x = target_x;
            self.shown_w = target_w;
            return false;
        }
        if self.target != target {
            self.target = target;
            self.from_x = self.shown_x;
            self.from_w = self.shown_w;
            self.to_x = target_x;
            self.to_w = target_w;
            return true;
        }
        if (self.to_x - target_x).abs() > 0.01 || (self.to_w - target_w).abs() > 0.01 {
            let settled = (self.shown_x - self.to_x).abs() <= 0.01
                && (self.shown_w - self.to_w).abs() <= 0.01;
            self.to_x = target_x;
            self.to_w = target_w;
            if settled {
                self.from_x = target_x;
                self.from_w = target_w;
                self.shown_x = target_x;
                self.shown_w = target_w;
            }
        }
        false
    }

    /// 按归一化进度 `progress ∈ [0, 1]` 计算当前帧视觉 `(x, w)` 并记作下次打断的起点。
    pub fn sample(&mut self, progress: f32) -> (f32, f32) {
        let p = progress.clamp(0.0, 1.0);
        self.shown_x = self.from_x + (self.to_x - self.from_x) * p;
        self.shown_w = self.from_w + (self.to_w - self.from_w) * p;
        (self.shown_x, self.shown_w)
    }
}

/// 驱动屏内指示胶囊从上次位置平滑滑移到目标 `(target_x, target_w)`，返回本帧视觉 `(x, w)`。
///
/// `initial` 用于首次拿到测量矩形且同一帧恰好发生切换的场景：从切换前选项的矩形启程，
/// 即使首帧无悬停直接点击也能平滑滑出；平时则直接静止在初始位置，不会从 `0` 飞入。
#[allow(clippy::too_many_arguments)]
pub fn glide_span<T: PartialEq + Copy + 'static>(
    ui: &mut Ui<'_>,
    key: impl Hash + Copy,
    initial: (T, f32, f32),
    target: T,
    target_x: f32,
    target_w: f32,
    motion: Motion,
    reduced: bool,
) -> (f32, f32) {
    let retarget = ui.local_mut(
        ("span-track", key),
        || SpanTrack::new(initial.0, initial.1, initial.2),
        |track| track.sync(target, target_x, target_w, reduced),
    );
    if reduced {
        // 保持进度通道静止在 1.0，避免减弱动效切换回标准模式时残留半途进度。
        let _ = ui.animate_with(("span-p", key), 1.0, Motion::new(0.0));
        return (target_x, target_w);
    }
    if retarget {
        let _ = ui.animate_with(("span-p", key), 0.0, Motion::new(0.0));
    }
    let p = ui.animate_with(("span-p", key), 1.0, motion);
    ui.local_mut(
        ("span-track", key),
        || SpanTrack::new(target, target_x, target_w),
        |track| track.sample(p),
    )
}

/// 屏内指示胶囊/背景卡片的二维矩形穿梭状态（`x, y, w, h` 同步可中断插值）。
///
/// 适用于竖向菜单（侧栏账户/文件夹列表、邮件列表悬停/选中高亮）以及同时包含树缩进偏移的菜单项：
/// - 目标键变化时从当前视觉 `shown` 平滑启程，半途打断绝不跳回；
/// - 目标键未变而外部布局变化（滚动、侧栏拖拽调宽、窗口缩放）时：若已落定则立即贴合新矩形，
///   若仍在飞行途中则按布局位移量同步平移起点与终点，做到滚动零漂移；
/// - 减弱动效时直接落位，不做空间位移。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RectTrack<T> {
    target: T,
    from: Rect,
    to: Rect,
    shown: Rect,
}

impl<T: PartialEq + Copy> RectTrack<T> {
    pub fn new(target: T, rect: Rect) -> Self {
        Self {
            target,
            from: rect,
            to: rect,
            shown: rect,
        }
    }

    /// 同步最新目标与测量矩形；返回是否需要重启 `[0, 1]` 进度通道。
    pub fn sync(&mut self, target: T, target_rect: Rect, reduced: bool) -> bool {
        if reduced {
            self.target = target;
            self.from = target_rect;
            self.to = target_rect;
            self.shown = target_rect;
            return false;
        }
        if self.target != target {
            self.target = target;
            self.from = self.shown;
            self.to = target_rect;
            return true;
        }
        let dx = target_rect.x - self.to.x;
        let dy = target_rect.y - self.to.y;
        let dw = target_rect.w - self.to.w;
        let dh = target_rect.h - self.to.h;
        if dx.abs() > 0.01 || dy.abs() > 0.01 || dw.abs() > 0.01 || dh.abs() > 0.01 {
            let settled = (self.shown.x - self.to.x).abs() <= 0.01
                && (self.shown.y - self.to.y).abs() <= 0.01
                && (self.shown.w - self.to.w).abs() <= 0.01
                && (self.shown.h - self.to.h).abs() <= 0.01;
            self.to = target_rect;
            if settled {
                self.from = target_rect;
                self.shown = target_rect;
            } else {
                // 飞行中遇到列表滚动或容器平移：同步平移起点，保持相对轨迹连续不漂移。
                self.from.x += dx;
                self.from.y += dy;
                self.shown.x += dx;
                self.shown.y += dy;
            }
        }
        false
    }

    pub fn sample(&mut self, progress: f32) -> Rect {
        let p = progress.clamp(0.0, 1.0);
        self.shown = Rect::new(
            self.from.x + (self.to.x - self.from.x) * p,
            self.from.y + (self.to.y - self.from.y) * p,
            self.from.w + (self.to.w - self.from.w) * p,
            self.from.h + (self.to.h - self.from.h) * p,
        );
        self.shown
    }
}

/// 驱动二维矩形穿梭指示器平滑移动到 `target_rect`，返回当前帧视觉矩形。
///
/// 首次调用或调用 [`reset_rect_track`] 后立即贴合目标，不会从 `(0, 0)` 飞入。
pub fn glide_rect<T: PartialEq + Copy + 'static>(
    ui: &mut Ui<'_>,
    key: impl Hash + Copy,
    target: T,
    target_rect: Rect,
    motion: Motion,
    reduced: bool,
) -> Rect {
    let retarget = ui.local_mut(
        ("rect-track", key),
        || None::<RectTrack<T>>,
        |slot| match slot {
            Some(track) => track.sync(target, target_rect, reduced),
            None => {
                *slot = Some(RectTrack::new(target, target_rect));
                false
            }
        },
    );
    if reduced {
        let _ = ui.animate_with(("rect-p", key), 1.0, Motion::new(0.0));
        return target_rect;
    }
    if retarget {
        let _ = ui.animate_with(("rect-p", key), 0.0, Motion::new(0.0));
    }
    let p = ui.animate_with(("rect-p", key), 1.0, motion);
    ui.local_mut(
        ("rect-track", key),
        || Some(RectTrack::new(target, target_rect)),
        |slot| {
            slot.get_or_insert_with(|| RectTrack::new(target, target_rect))
                .sample(p)
        },
    )
}

/// 清空某个二维穿梭轨迹（例如鼠标离开列表、选中项滚出视口或分组折叠），
/// 避免下次重新出现时从过期的旧坐标飞越屏幕。
pub fn reset_rect_track<T: PartialEq + Copy + 'static>(ui: &mut Ui<'_>, key: impl Hash + Copy) {
    ui.local_mut(
        ("rect-track", key),
        || None::<RectTrack<T>>,
        |slot| {
            *slot = None;
        },
    );
    let _ = ui.animate_with(("rect-p", key), 1.0, Motion::new(0.0));
}

/// 液态弹性竖条指示器状态（Windows 11 Fluent 风格）：
/// 适用于矮行竖向菜单（如 30px 侧栏文件夹与账户列表）：
/// - 向下切换时下边缘（头端）按 135ms 强 `EASE_OUT` 先行抵达目标，上边缘（尾端）按 240ms 强 `EASE_IN_OUT`
///   拉长追赶并回弹收拢；向上切换时反向对称；
/// - 即使相邻两行仅隔 30px，中段也会拉长至静止高度的 2 倍以上，上下流动方向感清晰利落；
/// - 支持半途打断（从当前实际视觉 `[top, bottom]` 连续折返）与滚动/缩进变化同步贴合。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LiquidRailTrack<T> {
    target: T,
    from_x: f32,
    from_top: f32,
    from_bottom: f32,
    to_x: f32,
    to_top: f32,
    to_bottom: f32,
    shown_x: f32,
    shown_top: f32,
    shown_bottom: f32,
    moving_down: bool,
}

impl<T: PartialEq + Copy> LiquidRailTrack<T> {
    pub fn new(target: T, x: f32, top: f32, bottom: f32) -> Self {
        let bottom = bottom.max(top + 4.0);
        Self {
            target,
            from_x: x,
            from_top: top,
            from_bottom: bottom,
            to_x: x,
            to_top: top,
            to_bottom: bottom,
            shown_x: x,
            shown_top: top,
            shown_bottom: bottom,
            moving_down: true,
        }
    }

    /// 同步最新目标区间 `(x, top, bottom)`；返回 `(是否重启双通道动画, 方向 +1 向下 / -1 向上)`。
    pub fn sync(&mut self, target: T, x: f32, top: f32, bottom: f32, reduced: bool) -> (bool, f32) {
        let bottom = bottom.max(top + 4.0);
        if reduced {
            self.target = target;
            self.from_x = x;
            self.from_top = top;
            self.from_bottom = bottom;
            self.to_x = x;
            self.to_top = top;
            self.to_bottom = bottom;
            self.shown_x = x;
            self.shown_top = top;
            self.shown_bottom = bottom;
            return (false, 1.0);
        }
        if self.target != target {
            let cur_mid = (self.shown_top + self.shown_bottom) * 0.5;
            let next_mid = (top + bottom) * 0.5;
            self.moving_down = next_mid >= cur_mid;
            self.target = target;
            self.from_x = self.shown_x;
            self.from_top = self.shown_top;
            self.from_bottom = self.shown_bottom;
            self.to_x = x;
            self.to_top = top;
            self.to_bottom = bottom;
            return (true, if self.moving_down { 1.0 } else { -1.0 });
        }
        let dx = x - self.to_x;
        let dtop = top - self.to_top;
        let dbot = bottom - self.to_bottom;
        if dx.abs() > 0.01 || dtop.abs() > 0.01 || dbot.abs() > 0.01 {
            let settled = (self.shown_x - self.to_x).abs() <= 0.01
                && (self.shown_top - self.to_top).abs() <= 0.01
                && (self.shown_bottom - self.to_bottom).abs() <= 0.01;
            self.to_x = x;
            self.to_top = top;
            self.to_bottom = bottom;
            if settled {
                self.from_x = x;
                self.from_top = top;
                self.from_bottom = bottom;
                self.shown_x = x;
                self.shown_top = top;
                self.shown_bottom = bottom;
            } else {
                // 滚动平移时保持轨迹连续不漂移。
                let dy = (dtop + dbot) * 0.5;
                self.from_x += dx;
                self.from_top += dy;
                self.from_bottom += dy;
                self.shown_x += dx;
                self.shown_top += dy;
                self.shown_bottom += dy;
            }
        }
        (false, if self.moving_down { 1.0 } else { -1.0 })
    }

    /// 按头端进度 `lead_p` 与尾端进度 `trail_p` 计算当前帧 `(x, top, height)`。
    pub fn sample(&mut self, lead_p: f32, trail_p: f32) -> (f32, f32, f32) {
        let lp = lead_p.clamp(0.0, 1.0);
        let tp = trail_p.clamp(0.0, 1.0);
        let (top_p, bot_p) = if self.moving_down { (tp, lp) } else { (lp, tp) };
        let x = self.from_x + (self.to_x - self.from_x) * tp;
        let top = self.from_top + (self.to_top - self.from_top) * top_p;
        let bottom =
            (self.from_bottom + (self.to_bottom - self.from_bottom) * bot_p).max(top + 4.0);
        self.shown_x = x;
        self.shown_top = top;
        self.shown_bottom = bottom;
        (x, top, bottom - top)
    }

    pub fn direction(&self) -> f32 {
        if self.moving_down { 1.0 } else { -1.0 }
    }
}

/// 驱动液态弹性竖条指示器，返回 `(x, y, height, direction)`（`direction`: +1 向下 / -1 向上）。
#[allow(clippy::too_many_arguments)]
pub fn glide_liquid_rail<T: PartialEq + Copy + 'static>(
    ui: &mut Ui<'_>,
    key: impl Hash + Copy,
    target: T,
    target_x: f32,
    target_top: f32,
    target_bottom: f32,
    reduced: bool,
) -> (f32, f32, f32, f32) {
    let (retarget, dir) = ui.local_mut(
        ("liquid-rail-track", key),
        || None::<LiquidRailTrack<T>>,
        |slot| match slot {
            Some(track) => track.sync(target, target_x, target_top, target_bottom, reduced),
            None => {
                *slot = Some(LiquidRailTrack::new(
                    target,
                    target_x,
                    target_top,
                    target_bottom,
                ));
                (false, 1.0)
            }
        },
    );
    if reduced {
        let _ = ui.animate_with(("liquid-rail-lead", key), 1.0, Motion::new(0.0));
        let _ = ui.animate_with(("liquid-rail-trail", key), 1.0, Motion::new(0.0));
        return (
            target_x,
            target_top,
            (target_bottom - target_top).max(4.0),
            dir,
        );
    }
    if retarget {
        let _ = ui.animate_with(("liquid-rail-lead", key), 0.0, Motion::new(0.0));
        let _ = ui.animate_with(("liquid-rail-trail", key), 0.0, Motion::new(0.0));
    }
    // 头端 135ms 强 ease-out 瞬达目标，尾端 240ms 强 ease-in-out 弹性收拢。
    let lead_p = ui.animate_with(
        ("liquid-rail-lead", key),
        1.0,
        Motion::new(0.135).easing(EASE_OUT),
    );
    let trail_p = ui.animate_with(("liquid-rail-trail", key), 1.0, glide());
    let (x, y, h, d) = ui.local_mut(
        ("liquid-rail-track", key),
        || {
            Some(LiquidRailTrack::new(
                target,
                target_x,
                target_top,
                target_bottom,
            ))
        },
        |slot| {
            let track = slot.get_or_insert_with(|| {
                LiquidRailTrack::new(target, target_x, target_top, target_bottom)
            });
            let (x, y, h) = track.sample(lead_p, trail_p);
            (x, y, h, track.direction())
        },
    );
    (x, y, h, d)
}

/// 清空液态弹性竖条轨迹。
pub fn reset_liquid_rail<T: PartialEq + Copy + 'static>(ui: &mut Ui<'_>, key: impl Hash + Copy) {
    ui.local_mut(
        ("liquid-rail-track", key),
        || None::<LiquidRailTrack<T>>,
        |slot| {
            *slot = None;
        },
    );
    let _ = ui.animate_with(("liquid-rail-lead", key), 1.0, Motion::new(0.0));
    let _ = ui.animate_with(("liquid-rail-trail", key), 1.0, Motion::new(0.0));
}

/// 通用确认弹窗渲染规格，用于配合 [`retained_alert_dialog`] 在关闭后保留退场动画。
#[derive(Clone, Debug)]
pub struct AlertDialogSpec {
    pub title: String,
    pub description: String,
    pub confirm: String,
    pub cancel: String,
    pub danger: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlertOutcome {
    None,
    Confirmed,
    Dismissed,
}

/// 渲染 CPUI `alert_dialog`，并在业务状态清空（`spec == None`）后的退场窗口内继续声明该弹窗，
/// 让 CPUI 的蒙层淡出与 8px 沉降退场动画完整播完（期间弹窗自动 inert，不阻挡底层点击）。
pub fn retained_alert_dialog(
    ui: &mut Ui<'_>,
    key: &'static str,
    spec: Option<AlertDialogSpec>,
) -> AlertOutcome {
    ui.key(("retained-alert", key), |ui| {
        if let Some(s) = spec {
            ui.local_mut(
                ("alert-ret-spec", key),
                || None::<AlertDialogSpec>,
                |slot| *slot = Some(s.clone()),
            );
            let _ = ui.animate_with(("alert-ret-keep", key), 1.0, Motion::new(0.0));
            let mut dlg = ui
                .alert_dialog(key, &s.title)
                .description(&s.description)
                .confirm(&s.confirm)
                .cancel(&s.cancel);
            if s.danger {
                dlg = dlg.danger();
            }
            if dlg.confirmed() {
                ui.request_repaint();
                return AlertOutcome::Confirmed;
            }
            if ui.dialog_dismissed(key) {
                ui.request_repaint();
                return AlertOutcome::Dismissed;
            }
            return AlertOutcome::None;
        }

        let cached = ui.local(("alert-ret-spec", key), || None::<AlertDialogSpec>);
        if let Some(s) = cached {
            // CPUI 的 dialog_shown 退场时长为 theme.motion * REVEAL (默认 0.20s)，保留 0.24s 足够播完；
            // theme.motion == 0.0（即时动效测试）时 animate_with 首帧即落到 0.0 并立即清理。
            let keep = ui.animate_with(("alert-ret-keep", key), 0.0, Motion::new(0.24).linear());
            let mut dlg = ui
                .alert_dialog(key, &s.title)
                .description(&s.description)
                .confirm(&s.confirm)
                .cancel(&s.cancel);
            if s.danger {
                dlg = dlg.danger();
            }
            let _ = dlg.confirmed();
            if keep <= 0.0 {
                ui.local_mut(
                    ("alert-ret-spec", key),
                    || None::<AlertDialogSpec>,
                    |slot| *slot = None,
                );
            }
        }
        AlertOutcome::None
    })
}

/// 缓存自定义 `ui.dialog` 的展示快照，供关闭后 [`render_closing_dialog`] 播放退场淡出。
pub fn cache_dialog_snapshot<T: Clone + 'static>(ui: &mut Ui<'_>, key: &'static str, snapshot: &T) {
    ui.local_mut(
        ("dlg-ret-snap", key),
        || None::<T>,
        |slot| *slot = Some(snapshot.clone()),
    );
}

/// 在业务状态已清空（弹窗关闭）后继续调用 `ui.dialog(key)` 绘制只读退场快照，
/// 直到 CPUI 内部 `shown` 归零不再调用闭包时自动释放缓存。
pub fn render_closing_dialog<T: Clone + 'static>(
    ui: &mut Ui<'_>,
    key: &'static str,
    title: impl FnOnce(&T) -> String,
    body: impl FnOnce(&mut Ui<'_>, &T),
) {
    let cached = ui.local(("dlg-ret-snap", key), || None::<T>);
    let Some(snap) = cached else {
        return;
    };
    let mut painted = false;
    // 用独立 key 隔离退场浮层的顺序 ID，避免影响后续同时打开的兄弟弹窗的焦点分配。
    ui.key(("closing-dlg", key), |ui| {
        let _ = ui.dialog(key).title(title(&snap)).children(|ui| {
            painted = true;
            body(ui, &snap);
        });
    });
    if !painted {
        ui.local_mut(("dlg-ret-snap", key), || None::<T>, |slot| *slot = None);
    }
}

/// 推动一次性的线性时间线（0..`total_ms`），用于欢迎页等低频场景的编排；到达终点后自动停止重绘。
pub fn timeline_ms<T: PartialEq + Clone + 'static>(
    ui: &mut Ui<'_>,
    key: impl Hash + Copy,
    token: T,
    total_ms: f32,
) -> f32 {
    let mut changed = false;
    ui.local_mut(
        ("timeline-token", key),
        || None::<T>,
        |last| {
            if last.as_ref() != Some(&token) {
                *last = Some(token);
                changed = true;
            }
        },
    );
    if changed {
        let _ = ui.animate_with(("timeline-val", key), 0.0, Motion::new(0.0));
    }
    let t = ui.animate_with(
        ("timeline-val", key),
        1.0,
        Motion::new((total_ms / 1000.0).max(0.001)).linear(),
    );
    t * total_ms
}

/// 按时间线位置计算单个编排角色的进度（0..1）。
/// 减弱动效下折叠所有延迟，整组在 160ms 内同步淡入。
pub fn phase(
    elapsed_ms: f32,
    start_ms: f32,
    duration_ms: f32,
    easing: Easing,
    reduced: bool,
) -> f32 {
    if reduced {
        return EASE_OUT.at((elapsed_ms / 160.0).clamp(0.0, 1.0));
    }
    if duration_ms <= 0.0 {
        return if elapsed_ms >= start_ms { 1.0 } else { 0.0 };
    }
    let local = ((elapsed_ms - start_ms) / duration_ms).clamp(0.0, 1.0);
    easing.at(local)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settle_offset_collapses_when_reduced() {
        assert_eq!(settle_offset(12.0, 0.0, true), 0.0);
        assert_eq!(settle_offset(12.0, 0.5, true), 0.0);
        assert!((settle_offset(12.0, 0.0, false) - 12.0).abs() < 1e-6);
        assert!((settle_offset(12.0, 1.0, false)).abs() < 1e-6);
    }

    #[test]
    fn phase_staggers_normally_and_collapses_when_reduced() {
        // 正常模式下：Lead(0ms) 已开始，Support(50ms) 尚未开始。
        assert!(phase(30.0, 0.0, 220.0, EASE_OUT, false) > 0.0);
        assert_eq!(phase(30.0, 50.0, 200.0, EASE_OUT, false), 0.0);
        assert_eq!(phase(280.0, 90.0, 190.0, EASE_OUT, false), 1.0);

        // 减弱动效下：忽略 start_ms，两者同步推进。
        let a = phase(80.0, 0.0, 220.0, EASE_OUT, true);
        let b = phase(80.0, 90.0, 190.0, EASE_OUT, true);
        assert_eq!(a, b);
        assert!(a > 0.5);
    }

    #[test]
    fn easing_endpoints_are_exact() {
        for curve in [EASE_OUT, EASE_IN_OUT, EASE_DRAWER] {
            assert_eq!(curve.at(0.0), 0.0);
            assert_eq!(curve.at(1.0), 1.0);
        }
        // ease-out 在中点应超过 0.5（起步快、收尾缓）。
        assert!(EASE_OUT.at(0.5) > 0.75);
    }

    #[test]
    fn span_track_interrupts_from_current_visual_position() {
        let mut track = SpanTrack::new(0usize, 0.0, 44.0);
        // 切到第 4 项（x=152, w=56）。
        assert!(track.sync(3, 152.0, 56.0, false));
        let (mid_x, mid_w) = track.sample(0.5);
        assert!((mid_x - 76.0).abs() < 1e-5);
        assert!((mid_w - 50.0).abs() < 1e-5);

        // 半途打断切往第 2 项（x=48, w=44）：必须从 (76, 50) 出发，而非从 152 折返。
        assert!(track.sync(1, 48.0, 44.0, false));
        let (start_x, start_w) = track.sample(0.0);
        assert!((start_x - mid_x).abs() < 1e-5);
        assert!((start_w - mid_w).abs() < 1e-5);

        let (end_x, end_w) = track.sample(1.0);
        assert!((end_x - 48.0).abs() < 1e-5);
        assert!((end_w - 44.0).abs() < 1e-5);
    }

    #[test]
    fn span_track_snaps_on_layout_resize_and_reduced_motion() {
        let mut track = SpanTrack::new(1usize, 48.0, 44.0);
        // 静止时布局尺寸微调不应重新触发动画，直接贴合新坐标。
        assert!(!track.sync(1, 52.0, 46.0, false));
        let (x, w) = track.sample(1.0);
        assert_eq!((x, w), (52.0, 46.0));

        // 减弱动效下切换目标直接落位，不要求重启滑移进度。
        assert!(!track.sync(3, 160.0, 58.0, true));
        let (rx, rw) = track.sample(0.0);
        assert_eq!((rx, rw), (160.0, 58.0));
    }

    #[test]
    fn press_offset_respects_reduced_motion_and_clamps() {
        assert_eq!(press_offset(0.0, false), 0.0);
        assert!((press_offset(1.0, false) - 1.2).abs() < 1e-6);
        assert!((press_offset(2.0, false) - 1.2).abs() < 1e-6);
        assert_eq!(press_offset(1.0, true), 0.0);
        assert_eq!(press_offset(0.5, true), 0.0);
    }

    #[test]
    fn rect_track_glides_vertically_interrupts_and_tracks_scroll() {
        let mut track = RectTrack::new(1i64, Rect::new(0.0, 0.0, 200.0, 32.0));
        // 向下切换到第 4 项并带树缩进偏移 (x=16, y=102, w=184, h=32)。
        assert!(track.sync(4, Rect::new(16.0, 102.0, 184.0, 32.0), false));
        let mid = track.sample(0.5);
        assert!((mid.x - 8.0).abs() < 1e-5);
        assert!((mid.y - 51.0).abs() < 1e-5);
        assert!((mid.w - 192.0).abs() < 1e-5);

        // 飞行中遇到列表滚动 dy=-20：应同步平移起点与终点，不跳变不漂移。
        assert!(!track.sync(4, Rect::new(16.0, 82.0, 184.0, 32.0), false));
        let scrolled = track.sample(0.5);
        assert!((scrolled.y - 31.0).abs() < 1e-5);

        // 半途打断切往第 2 项：必须从当前视觉位置启程。
        assert!(track.sync(2, Rect::new(0.0, 34.0, 200.0, 32.0), false));
        let start = track.sample(0.0);
        assert!((start.x - scrolled.x).abs() < 1e-5);
        assert!((start.y - scrolled.y).abs() < 1e-5);

        let end = track.sample(1.0);
        assert_eq!(end, Rect::new(0.0, 34.0, 200.0, 32.0));

        // 减弱动效下直接落位，不重启进度。
        assert!(!track.sync(5, Rect::new(0.0, 136.0, 200.0, 32.0), true));
        assert_eq!(track.sample(0.0), Rect::new(0.0, 136.0, 200.0, 32.0));
    }

    #[test]
    fn liquid_rail_stretches_on_adjacent_switch_and_interrupts_smoothly() {
        // 相邻 31px 矮行切换：静止态高度 16px，中段（lead=0.92, trail=0.22）应拉长至 35px+。
        let mut rail = LiquidRailTrack::new(0usize, 2.0, 7.0, 23.0);
        let (retarget, dir) = rail.sync(1, 2.0, 38.0, 54.0, false);
        assert!(retarget);
        assert_eq!(dir, 1.0);
        let (_, mid_top, mid_h) = rail.sample(0.92, 0.22);
        assert!(
            mid_h > 35.0,
            "相邻矮行向下切换中段应产生明显的液态拉伸，实际高度={mid_h}"
        );
        assert!(mid_top > 7.0 && mid_top < 38.0);

        // 半途向上打断回到第 0 行：应从当前拉伸区间连续折返而不跳变。
        let (rev_retarget, rev_dir) = rail.sync(0, 2.0, 7.0, 23.0, false);
        assert!(rev_retarget);
        assert_eq!(rev_dir, -1.0);
        let (_, start_top, start_h) = rail.sample(0.0, 0.0);
        assert!((start_top - mid_top).abs() < 1e-4);
        assert!((start_h - mid_h).abs() < 1e-4);

        let (_, end_top, end_h) = rail.sample(1.0, 1.0);
        assert!((end_top - 7.0).abs() < 1e-4);
        assert!((end_h - 16.0).abs() < 1e-4);

        // 减弱动效下直接落位不拉伸。
        let (red_retarget, _) = rail.sync(3, 18.0, 100.0, 116.0, true);
        assert!(!red_retarget);
        let (rx, ry, rh) = rail.sample(0.0, 0.0);
        assert_eq!((rx, ry, rh), (18.0, 100.0, 16.0));
    }

    #[test]
    fn sidebar_morph_layers_boundaries_and_crossfade_window() {
        // 展开稳态：仅展开层完全可见且零位移。
        let (ea, ra, edx, rdx) = sidebar_morph_layers(1.0);
        assert_eq!((ea, ra, edx), (1.0, 0.0, 0.0));
        assert!((rdx + 6.0).abs() < 1e-5);

        // 折叠稳态：仅窄图标栏完全可见且零位移。
        let (ea, ra, edx, rdx) = sidebar_morph_layers(0.0);
        assert_eq!((ea, ra, rdx), (0.0, 1.0, 0.0));
        assert!((edx + 14.0).abs() < 1e-5);

        // 交接中段（0.35）：双层在窄窗口内柔和交接，不突然跳切。
        let (ea_mid, ra_mid, edx_mid, rdx_mid) = sidebar_morph_layers(0.35);
        assert!(ea_mid > 0.0 && ea_mid < 0.3);
        assert!(ra_mid > 0.0 && ra_mid < 0.4);
        assert!(edx_mid < 0.0 && edx_mid > -14.0);
        assert!(rdx_mid < 0.0 && rdx_mid > -6.0);

        // 越界输入应被严格钳制在 [0, 1]。
        assert_eq!(sidebar_morph_layers(-0.5), sidebar_morph_layers(0.0));
        assert_eq!(sidebar_morph_layers(1.8), sidebar_morph_layers(1.0));
    }
}
