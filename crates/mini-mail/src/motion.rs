//! 界面动效令牌与可中断过渡辅助。
//!
//! 设计原则（遵循克制、即时反馈、可中断与减弱动效）：
//! - 曲线来自标准自定义贝塞尔，不用内建弱曲线，也绝不在 UI 交互里用 `ease-in`。
//! - 常规 UI 动效均 ≤ 250ms；模态与空状态欢迎编排 ≤ 300ms。
//! - 所有过渡基于 CPUI `Ui::animate_with`：随时可从当前位置反向/重定位，且到达目标后自动停止重绘（空闲 0 CPU）。
//! - 键盘快捷键与高频列表逐行入场不做动画；减弱动效（Windows 关闭系统动画或 `MINI_MAIL_REDUCED_MOTION=1`）下
//!   去掉位移与编排延迟，只保留柔和的透明度/颜色过渡帮助理解状态变化。

use std::hash::Hash;

use cpui::{Easing, Motion, Response, Ui};

/// 强 ease-out：入场、状态显现、反馈（`cubic-bezier(0.23, 1, 0.32, 1)`）。
pub const EASE_OUT: Easing = Easing::CubicBezier(0.23, 1.0, 0.32, 1.0);
/// 强 ease-in-out：屏内移动与指示器滑移（`cubic-bezier(0.77, 0, 0.175, 1)`）。
pub const EASE_IN_OUT: Easing = Easing::CubicBezier(0.77, 0.0, 0.175, 1.0);
/// 抽屉 / 面板曲线（`cubic-bezier(0.32, 0.72, 0, 1)`）。
pub const EASE_DRAWER: Easing = Easing::CubicBezier(0.32, 0.72, 0.0, 1.0);

/// 按压微反馈（140ms）。
pub const PRESS_SEC: f32 = 0.14;
/// 列表行悬停/选中、未读点、星标、清除按钮（160ms）。
pub const FAST_SEC: f32 = 0.16;
/// 阅读区切换邮件、向导步骤切换（200ms）。
pub const STANDARD_SEC: f32 = 0.20;
/// 状态条、首次欢迎页总编排窗口（280ms）。
pub const WELCOME_TOTAL_MS: f32 = 280.0;

pub fn press() -> Motion {
    Motion::new(PRESS_SEC).easing(EASE_OUT)
}

pub fn fast() -> Motion {
    Motion::new(FAST_SEC).easing(EASE_OUT)
}

pub fn standard() -> Motion {
    Motion::new(STANDARD_SEC).easing(EASE_OUT)
}

pub fn slide() -> Motion {
    Motion::new(STANDARD_SEC).easing(EASE_DRAWER)
}

/// 屏内元素移动/变形（例如向导进度条滑移，240ms 强 ease-in-out）。
pub fn glide() -> Motion {
    Motion::new(0.24).easing(EASE_IN_OUT)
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
    let was_hovered = ui.local(("ab-hov-flag", key), || false);
    let was_pressed = ui.local(("ab-prs-flag", key), || false);
    let hov = ui.animate_with(("ab-hov", key), if was_hovered { 1.0 } else { 0.0 }, fast());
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
    ui.local_mut(
        ("ab-hov-flag", key),
        || false,
        |flag| {
            *flag = resp.hovered();
        },
    );
    ui.local_mut(
        ("ab-prs-flag", key),
        || false,
        |flag| {
            *flag = resp.pressed();
        },
    );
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
}
