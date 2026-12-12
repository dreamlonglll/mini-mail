//! 界面动效令牌与可中断过渡辅助。
//!
//! 设计原则（遵循克制、即时反馈、可中断与减弱动效）：
//! - 曲线来自标准自定义贝塞尔，不用内建弱曲线，也绝不在 UI 交互里用 `ease-in`。
//! - 常规 UI 动效均 ≤ 250ms；模态与空状态欢迎编排 ≤ 300ms。
//! - 所有过渡基于 CPUI `Ui::animate_with`：随时可从当前位置反向/重定位，且到达目标后自动停止重绘（空闲 0 CPU）。
//! - 键盘快捷键与高频列表逐行入场不做动画；减弱动效（Windows 关闭系统动画或 `MINI_MAIL_REDUCED_MOTION=1`）下
//!   去掉位移与编排延迟，只保留柔和的透明度/颜色过渡帮助理解状态变化。

use std::hash::Hash;

use cpui::{Easing, Motion, Ui};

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
}
