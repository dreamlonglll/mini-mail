//! 「发现新版本」弹窗与在线更新状态块（与设置 →「关于」页共享渲染）。
//!
//! 根据当前下载/校验阶段动态切换状态条与底部按钮（右上角常驻「前往 GitHub」链接）：
//! - `Idle`（匹配当前平台安装包）：忽略此版本 / 稍后 / 下载更新（含体积）；
//! - `Idle`（无匹配安装包）：忽略此版本 / 稍后 / 前往下载；
//! - `FetchingChecksum | Downloading | Verifying`：取消下载 / 后台下载；
//! - `Ready`：稍后 / 打开所在文件夹 / 重启并更新（或运行安装程序 / 打开安装包）；
//! - `Failed`：忽略此版本 / 稍后 / 重试下载。

use cpui::{IconName, Ui};
use mail_core::update::{ReleaseInfo, format_published_at, format_size, match_asset};

use crate::motion;
use crate::updater::{self, UpdateStage};

/// 「发现新版本」弹窗的 key。
pub const DIALOG_KEY: &str = "update-notes";

#[derive(Clone)]
struct UpdateClosingSnapshot {
    title: String,
    published: String,
    prerelease: bool,
    notes: String,
}

/// 弹窗本帧产出的操作，交由 `MailApp` 执行。
pub enum UpdateDialogAction {
    None,
    IgnoreVersion(String),
    OpenUrl(String),
    StartDownload(ReleaseInfo),
    CancelDownload,
    InstallReady(String),
    RevealDownloaded(String),
}

/// 渲染「发现新版本」弹窗。
pub fn show(
    ui: &mut Ui<'_>,
    release: Option<&ReleaseInfo>,
    stage: &UpdateStage,
    reduced_motion: bool,
) -> UpdateDialogAction {
    let Some(release) = release else {
        motion::render_closing_dialog::<UpdateClosingSnapshot>(
            ui,
            DIALOG_KEY,
            |s| s.title.clone(),
            |ui, snap| {
                ui.column().w_fill().gap(12).children(|ui| {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text(&snap.published).text_sm().muted();
                        if snap.prerelease {
                            ui.badge("预览版").warning();
                        }
                        ui.spacer();
                        let _ = ui
                            .button("前往 GitHub")
                            .icon(IconName::ExternalLink)
                            .small()
                            .ghost();
                    });
                    render_release_notes_box(ui, &snap.notes, 240.0);
                    ui.separator();
                    ui.row().w_fill().gap(8).justify_end().children(|ui| {
                        let _ = ui.button("稍后").outline();
                    });
                });
            },
        );
        return UpdateDialogAction::None;
    };
    let mut action = UpdateDialogAction::None;
    let mut close = false;
    let matched_asset = match_asset(release);
    let title = format!("发现新版本 {}", release.version);
    let published = format!("发布于 {}", format_published_at(&release.published_at));
    let notes = sanitize_release_notes(&release.body);
    let stage_token: u8 = match stage {
        UpdateStage::Idle => 0,
        UpdateStage::FetchingChecksum => 1,
        UpdateStage::Downloading { .. } => 2,
        UpdateStage::Verifying => 3,
        UpdateStage::Ready { .. } => 4,
        UpdateStage::Failed(_) => 5,
    };

    ui.key(DIALOG_KEY, |ui| {
        ui.dialog(DIALOG_KEY).title(&title).children(|ui| {
            ui.column().w_fill().gap(12).children(|ui| {
                // 发布日期 + 预览版徽标 + 右侧常驻「前往 GitHub」（避免底部操作栏挤满 4 个按钮溢出）
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text(&published).text_sm().muted();
                    if release.is_prerelease() {
                        ui.badge("预览版").warning();
                    }
                    ui.spacer();
                    if motion::animated_action(ui, "upd-github", false, reduced_motion, |ui| {
                        ui.button("前往 GitHub")
                            .icon(IconName::ExternalLink)
                            .small()
                            .ghost()
                            .response()
                    })
                    .clicked()
                    {
                        action = UpdateDialogAction::OpenUrl(release.url.clone());
                    }
                });

                // 可滚动发布说明（纯文本，绝不发外部请求）
                render_release_notes_box(ui, &notes, 240.0);

                // 在线更新下载/校验/就绪/失败状态条（阶段变化时柔和淡入落位）
                if stage_token != 0 {
                    let st_p = motion::enter_on_change(
                        ui,
                        "update-stage-reveal",
                        stage_token,
                        0.0,
                        motion::fast(),
                        reduced_motion,
                    );
                    let st_dy = motion::settle_offset(4.0, st_p, reduced_motion);
                    ui.column()
                        .w_fill()
                        .opacity(st_p)
                        .offset(0.0, st_dy)
                        .children(|ui| {
                            render_update_status(ui, stage);
                        });
                }

                // 底部提示语
                let hint = if matches!(stage, UpdateStage::Failed(_)) {
                    "下载遇阻时，可在「设置 → 关于」配置镜像源模板，或直接前往 GitHub 下载。"
                } else {
                    "「忽略此版本」仅跳过当前版本的侧栏提醒，后续发布更新版本仍会提醒。"
                };
                ui.text(hint).text_sm().muted();

                ui.separator();

                // 底部动态按钮行
                ui.row()
                    .w_fill()
                    .gap(8)
                    .items_center()
                    .children(|ui| match stage {
                        UpdateStage::Idle => {
                            if motion::animated_action(
                                ui,
                                "upd-ignore",
                                false,
                                reduced_motion,
                                |ui| ui.button("忽略此版本").ghost().response(),
                            )
                            .clicked()
                            {
                                action = UpdateDialogAction::IgnoreVersion(release.version.clone());
                                close = true;
                            }
                            if let Some(asset) = matched_asset.as_ref() {
                                ui.spacer();
                                if motion::animated_action(
                                    ui,
                                    "upd-later",
                                    false,
                                    reduced_motion,
                                    |ui| ui.button("稍后").outline().response(),
                                )
                                .clicked()
                                {
                                    close = true;
                                }
                                let label = format!("下载更新（{}）", format_size(asset.size));
                                if motion::animated_action(
                                    ui,
                                    "upd-download",
                                    false,
                                    reduced_motion,
                                    |ui| {
                                        ui.button(label)
                                            .icon(IconName::Download)
                                            .primary()
                                            .response()
                                    },
                                )
                                .clicked()
                                {
                                    action = UpdateDialogAction::StartDownload(release.clone());
                                }
                            } else {
                                ui.spacer();
                                if motion::animated_action(
                                    ui,
                                    "upd-later",
                                    false,
                                    reduced_motion,
                                    |ui| ui.button("稍后").outline().response(),
                                )
                                .clicked()
                                {
                                    close = true;
                                }
                                if motion::animated_action(
                                    ui,
                                    "upd-open-dl",
                                    false,
                                    reduced_motion,
                                    |ui| {
                                        ui.button("前往下载")
                                            .icon(IconName::ExternalLink)
                                            .primary()
                                            .response()
                                    },
                                )
                                .clicked()
                                {
                                    action = UpdateDialogAction::OpenUrl(release.url.clone());
                                    close = true;
                                }
                            }
                        }
                        UpdateStage::FetchingChecksum
                        | UpdateStage::Downloading { .. }
                        | UpdateStage::Verifying => {
                            if motion::animated_action(
                                ui,
                                "upd-cancel-dl",
                                false,
                                reduced_motion,
                                |ui| ui.button("取消下载").outline().response(),
                            )
                            .clicked()
                            {
                                action = UpdateDialogAction::CancelDownload;
                            }
                            ui.spacer();
                            if motion::animated_action(
                                ui,
                                "upd-bg-dl",
                                false,
                                reduced_motion,
                                |ui| ui.button("后台下载").primary().response(),
                            )
                            .clicked()
                            {
                                close = true;
                            }
                        }
                        UpdateStage::Ready { mode, .. } => {
                            if motion::animated_action(
                                ui,
                                "upd-later",
                                false,
                                reduced_motion,
                                |ui| ui.button("稍后").outline().response(),
                            )
                            .clicked()
                            {
                                close = true;
                            }
                            ui.spacer();
                            if motion::animated_action(
                                ui,
                                "upd-reveal",
                                false,
                                reduced_motion,
                                |ui| {
                                    ui.button("打开所在文件夹")
                                        .icon(IconName::FolderOpen)
                                        .outline()
                                        .response()
                                },
                            )
                            .clicked()
                            {
                                action =
                                    UpdateDialogAction::RevealDownloaded(release.version.clone());
                            }
                            if motion::animated_action(
                                ui,
                                "upd-install",
                                false,
                                reduced_motion,
                                |ui| {
                                    ui.button(updater::ready_action_label(*mode))
                                        .icon(IconName::Rocket)
                                        .primary()
                                        .response()
                                },
                            )
                            .clicked()
                            {
                                action = UpdateDialogAction::InstallReady(release.version.clone());
                                close = true;
                            }
                        }
                        UpdateStage::Failed(_) => {
                            if motion::animated_action(
                                ui,
                                "upd-ignore",
                                false,
                                reduced_motion,
                                |ui| ui.button("忽略此版本").ghost().response(),
                            )
                            .clicked()
                            {
                                action = UpdateDialogAction::IgnoreVersion(release.version.clone());
                                close = true;
                            }
                            ui.spacer();
                            if motion::animated_action(
                                ui,
                                "upd-later",
                                false,
                                reduced_motion,
                                |ui| ui.button("稍后").outline().response(),
                            )
                            .clicked()
                            {
                                close = true;
                            }
                            if motion::animated_action(
                                ui,
                                "upd-retry",
                                false,
                                reduced_motion,
                                |ui| {
                                    ui.button("重试下载")
                                        .icon(IconName::Refresh)
                                        .primary()
                                        .response()
                                },
                            )
                            .clicked()
                            {
                                action = UpdateDialogAction::StartDownload(release.clone());
                            }
                        }
                    });
            });
        });
    });

    motion::cache_dialog_snapshot(
        ui,
        DIALOG_KEY,
        &UpdateClosingSnapshot {
            title,
            published,
            prerelease: release.is_prerelease(),
            notes,
        },
    );

    if close {
        ui.close_dialog(DIALOG_KEY);
        ui.request_repaint();
    }
    action
}

/// 渲染发布说明滚动框（弹窗与「设置 → 关于」页共用）。
pub fn render_release_notes_box(ui: &mut Ui<'_>, notes: &str, max_h: f32) {
    let t = ui.theme();
    let bg = t
        .background
        .mix(t.muted, if t.is_dark() { 0.45 } else { 0.5 });
    ui.scroll()
        .w_fill()
        .max_h(max_h)
        .px(12)
        .py(10)
        .rounded_md()
        .bg(bg)
        .border(1, t.border)
        .gap(6)
        .children(|ui| {
            if notes.trim().is_empty() {
                ui.text("该版本未提供详细更新说明。")
                    .text_sm()
                    .muted()
                    .w_fill();
            } else {
                for line in notes.lines() {
                    let trimmed = line.trim_end();
                    if trimmed.is_empty() {
                        ui.row().h(4).children(|_| {});
                    } else if let Some(heading) = trimmed
                        .strip_prefix("### ")
                        .or_else(|| trimmed.strip_prefix("## "))
                        .or_else(|| trimmed.strip_prefix("# "))
                    {
                        ui.text(heading.trim())
                            .font_semibold()
                            .w_fill()
                            .selectable();
                    } else {
                        ui.text(trimmed).text_sm().w_fill().selectable();
                    }
                }
            }
        });
}

/// 渲染在线更新的状态条（进度 / 校验 / 就绪 / 失败）；`Idle` 时不占位。
pub fn render_update_status(ui: &mut Ui<'_>, stage: &UpdateStage) {
    let t = ui.theme();
    match stage {
        UpdateStage::Idle => {}
        UpdateStage::FetchingChecksum => {
            ui.column()
                .w_fill()
                .px(12)
                .py(10)
                .gap(6)
                .rounded_md()
                .bg(t.muted)
                .border(1, t.accent.alpha(0.45))
                .children(|ui| {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.spinner();
                        ui.text("正在获取官方 SHA256 校验值…").text_sm();
                    });
                    ui.progress(None).w_fill();
                });
        }
        UpdateStage::Downloading { received, total } => {
            let pct = stage.percent();
            let ratio = if *total > 0 {
                (*received as f64 / *total as f64).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let label = format!(
                "正在下载更新… {pct}%（{} / {}）",
                format_size(*received),
                format_size(*total)
            );
            ui.column()
                .w_fill()
                .px(12)
                .py(10)
                .gap(6)
                .rounded_md()
                .bg(t.muted)
                .border(1, t.accent.alpha(0.55))
                .children(|ui| {
                    ui.text(label).text_sm().tabular_nums(true);
                    ui.progress(ratio).w_fill();
                });
        }
        UpdateStage::Verifying => {
            ui.column()
                .w_fill()
                .px(12)
                .py(10)
                .gap(6)
                .rounded_md()
                .bg(t.muted)
                .border(1, t.accent.alpha(0.55))
                .children(|ui| {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.spinner();
                        ui.text("正在校验安装包 SHA256 完整性…").text_sm();
                    });
                    ui.progress(1.0).w_fill();
                });
        }
        UpdateStage::Ready { mode, .. } => {
            ui.row()
                .w_fill()
                .px(12)
                .py(10)
                .gap(8)
                .items_center()
                .rounded_md()
                .bg(t.success.alpha(0.12))
                .border(1, t.success.alpha(0.45))
                .children(|ui| {
                    ui.icon(IconName::Success).text_color(t.success);
                    ui.text(updater::ready_hint(*mode))
                        .text_sm()
                        .text_color(t.success);
                });
        }
        UpdateStage::Failed(error) => {
            ui.column()
                .w_fill()
                .px(12)
                .py(10)
                .gap(4)
                .rounded_md()
                .bg(t.danger.alpha(0.10))
                .border(1, t.danger.alpha(0.45))
                .children(|ui| {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.icon(IconName::Error).text_color(t.danger);
                        ui.text("下载更新失败")
                            .text_sm()
                            .font_medium()
                            .text_color(t.danger);
                    });
                    ui.text(error.describe())
                        .text_sm()
                        .text_color(t.danger)
                        .w_fill()
                        .selectable();
                });
        }
    }
}

/// 清洗来自网络的发布说明 Markdown，统一换行并移除 Markdown 图片标记（不触发外部请求）。
pub fn sanitize_release_notes(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    normalized
        .lines()
        .map(|line| {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("![")
                && let Some(alt_end) = rest.find("](")
            {
                let alt = &rest[..alt_end];
                return if alt.is_empty() {
                    String::new()
                } else {
                    format!("[图片：{alt}]")
                };
            }
            line.to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::{App, Context, Offscreen, Theme, accesskit::Role};
    use mail_core::update::{ReleaseAsset, UpdateError, current_target, expected_asset_name};
    use std::path::PathBuf;

    struct DialogHarness {
        release: ReleaseInfo,
        stage: UpdateStage,
        opened: bool,
    }

    impl App for DialogHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if !self.opened {
                self.opened = true;
                ui.open_dialog(DIALOG_KEY);
            }
            let _ = show(ui, Some(&self.release), &self.stage, true);
        }
    }

    fn release_with_current_asset(body: &str, size: u64, prerelease: bool) -> ReleaseInfo {
        let version = if prerelease {
            "v0.6.0-beta.1"
        } else {
            "v0.5.0"
        };
        let assets = current_target()
            .map(|target| {
                let name = expected_asset_name(version, target);
                vec![ReleaseAsset {
                    download_url: format!(
                        "https://github.com/dreamlonglll/mini-mail/releases/download/{version}/{name}"
                    ),
                    name,
                    size,
                    sha256: None,
                }]
            })
            .unwrap_or_default();
        ReleaseInfo {
            version: version.into(),
            body: body.into(),
            url: format!("https://github.com/dreamlonglll/mini-mail/releases/tag/{version}"),
            published_at: "2026-12-20T10:00:00Z".into(),
            prerelease,
            assets,
        }
    }

    fn render_dialog(
        release: ReleaseInfo,
        stage: UpdateStage,
        size: (f32, f32),
        theme: Theme,
    ) -> Context {
        let mut harness = DialogHarness {
            release,
            stage,
            opened: false,
        };
        let mut target = Offscreen::new(size.0, size.1, 1.0).expect("创建离屏目标失败");
        let mut ctx = Context::new(Theme {
            motion: 0.0,
            ..theme
        });
        for _ in 0..3 {
            ctx.frame(&mut target, &mut harness);
        }
        ctx
    }

    fn assert_dialog_controls_within_padding(label: &str, ctx: &Context) {
        let tree = ctx.accessibility();
        let dialog_bounds = tree
            .nodes
            .iter()
            .find_map(|(_, n)| (n.role() == Role::Dialog).then(|| n.bounds()).flatten())
            .expect("应存在发现新版本弹窗节点");

        let min_pad = 16.0;
        let mut buttons: Vec<(String, cpui::accesskit::Rect)> = Vec::new();
        for (_, node) in &tree.nodes {
            if node.role() == Role::Button
                && let Some(b) = node.bounds()
            {
                let name = node.label().unwrap_or("").to_owned();
                assert!(
                    b.x0 >= dialog_bounds.x0 + min_pad - 0.5,
                    "{label}: 按钮「{name}」超出弹窗左内边距：btn={b:?}, dialog={dialog_bounds:?}"
                );
                assert!(
                    b.x1 <= dialog_bounds.x1 - min_pad + 0.5,
                    "{label}: 按钮「{name}」溢出并顶格到弹窗右边界：btn={b:?}, dialog={dialog_bounds:?}"
                );
                buttons.push((name, b));
            }
        }
        assert!(!buttons.is_empty(), "{label}: 弹窗内应渲染操作按钮");

        // 同行按钮之间不得重叠
        for i in 0..buttons.len() {
            for j in (i + 1)..buttons.len() {
                let (ref na, ba) = buttons[i];
                let (ref nb, bb) = buttons[j];
                let same_row = (ba.y0 < bb.y1 - 2.0) && (bb.y0 < ba.y1 - 2.0);
                if same_row {
                    let overlap_x = (ba.x0 < bb.x1 - 0.5) && (bb.x0 < ba.x1 - 0.5);
                    assert!(
                        !overlap_x,
                        "{label}: 同行按钮「{na}」与「{nb}」重叠：{ba:?} vs {bb:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn sanitize_release_notes_strips_markdown_images_and_normalizes_crlf() {
        let input = "## 更新内容\r\n- 修复问题\r\n![截图](https://example.com/a.png)\r\n![](https://example.com/b.png)";
        let clean = sanitize_release_notes(input);
        assert!(!clean.contains('\r'));
        assert!(clean.contains("## 更新内容"));
        assert!(clean.contains("[图片：截图]"));
        assert!(!clean.contains("https://example.com/a.png"));
    }

    #[test]
    fn update_dialog_buttons_stay_within_dialog_padding_across_all_stages() {
        let rel = release_with_current_asset("## 新功能\n- 修复多项问题", 10_485_760, false);
        let rel_large = release_with_current_asset("## 新功能\n- 预览版说明", 128_974_848, true);
        let rel_no_asset = ReleaseInfo {
            assets: vec![],
            ..rel.clone()
        };

        let stages = [
            ("idle-10mb", rel.clone(), UpdateStage::Idle),
            ("idle-123mb-pre", rel_large.clone(), UpdateStage::Idle),
            ("idle-no-asset", rel_no_asset, UpdateStage::Idle),
            (
                "downloading",
                rel.clone(),
                UpdateStage::Downloading {
                    received: 5_242_880,
                    total: 10_485_760,
                },
            ),
            (
                "ready-silent",
                rel.clone(),
                UpdateStage::Ready {
                    path: PathBuf::from("Mini-Mail_0.5.0_x64-setup.exe"),
                    mode: updater::InstallMode::WindowsSilent,
                },
            ),
            (
                "ready-interactive",
                rel.clone(),
                UpdateStage::Ready {
                    path: PathBuf::from("Mini-Mail_0.5.0_x64-setup.exe"),
                    mode: updater::InstallMode::WindowsInteractive,
                },
            ),
            (
                "failed",
                rel.clone(),
                UpdateStage::Failed(UpdateError::Connect("connection reset".into())),
            ),
        ];

        let configs = [
            ("default-1x", (1240.0, 780.0), Theme::light()),
            (
                "textscale-1.25x",
                (1240.0, 780.0),
                Theme::light().with_text_scale(1.25),
            ),
            ("narrow-860", (860.0, 520.0), Theme::light()),
        ];

        for (cfg_name, win_size, theme) in configs {
            for (stage_name, release, stage) in &stages {
                let ctx = render_dialog(release.clone(), stage.clone(), win_size, theme);
                assert_dialog_controls_within_padding(&format!("{cfg_name}/{stage_name}"), &ctx);
            }
        }
    }

    #[test]
    fn release_notes_unbreakable_line_stays_within_dialog_padding() {
        let long_token = "superlongunbreakabletoken_".to_owned() + &"a".repeat(80);
        let rel = release_with_current_asset(&format!("## 说明\n{long_token}"), 10_485_760, false);
        let ctx = render_dialog(rel, UpdateStage::Idle, (1240.0, 780.0), Theme::light());
        let tree = ctx.accessibility();
        let dialog_bounds = tree
            .nodes
            .iter()
            .find_map(|(_, n)| (n.role() == Role::Dialog).then(|| n.bounds()).flatten())
            .expect("应存在发现新版本弹窗节点");
        let token_bounds = tree
            .nodes
            .iter()
            .find_map(|(_, n)| {
                let matches = n
                    .value()
                    .is_some_and(|v| v.contains("superlongunbreakabletoken_"))
                    || n.label()
                        .is_some_and(|v| v.contains("superlongunbreakabletoken_"));
                matches.then(|| n.bounds()).flatten()
            })
            .expect("应存在超长发布说明文本节点");
        assert!(
            token_bounds.x1 <= dialog_bounds.x1 - 28.0,
            "发布说明超长文本不应冲破内边距贴到右边框：text={token_bounds:?}, dialog={dialog_bounds:?}"
        );
    }
}
