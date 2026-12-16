//! 打开链接、附件前的二次确认：完整展示即将打开的地址，用户确认后才真正打开。
//!
//! 除程序内置的地址（本项目 GitHub 页面、OAuth 授权页、预设服务商授权码申请页）外，跳转外部浏览器的链接都要经过这里，
//! 不要在别处直接调用 `platform::open_url`。

use super::*;

/// 弹窗刚打开时忽略确认与遮罩点击的时长。双击链接或附件时，第二下点击会落到刚弹出的弹窗上，
/// 不忽略的话要么把弹窗直接关掉，要么误点确认、让二次确认失去意义。
const DOUBLE_CLICK_GUARD: Duration = Duration::from_millis(400);

/// 等待用户确认打开的目标。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum OpenTarget {
    Link(InspectedLink),
    Attachment {
        message_id: MessageId,
        index: usize,
        /// 清理过路径穿越、Bidi 控制字符后的完整文件名。
        safe_name: String,
        size: usize,
    },
}

impl OpenTarget {
    fn title(&self) -> &'static str {
        match self {
            OpenTarget::Link(link) if link.is_mailto => "给这个地址写邮件？",
            OpenTarget::Link(_) => "打开外部链接？",
            OpenTarget::Attachment { .. } => "打开附件？",
        }
    }

    fn hint(&self) -> String {
        match self {
            OpenTarget::Link(link) if link.is_mailto => "将新建一封邮件，完整链接：".to_owned(),
            OpenTarget::Link(_) => "将在系统浏览器中打开，完整链接：".to_owned(),
            OpenTarget::Attachment { size, .. } => {
                format!(
                    "将用系统默认程序打开（{}），完整文件名与路径：",
                    format::size(*size)
                )
            }
        }
    }

    fn confirm_label(&self) -> &'static str {
        match self {
            OpenTarget::Link(link) if link.is_mailto => "写邮件",
            OpenTarget::Link(_) => "打开链接",
            OpenTarget::Attachment { .. } => "打开附件",
        }
    }

    /// 需要醒目提示的风险说明；没有明显风险时为 `None`。
    fn warning(&self) -> Option<String> {
        match self {
            OpenTarget::Link(link) => link.warning_reason(),
            OpenTarget::Attachment { safe_name, .. } => is_dangerous_attachment_ext(safe_name)
                .then(|| {
                    "此类文件可能包含宏、脚本或可执行内容，请仅在确认发件人可信时打开。".to_owned()
                }),
        }
    }
}

/// 打开确认弹窗的状态。
#[derive(Clone, Debug)]
pub(super) struct PendingOpen {
    pub(super) target: OpenTarget,
    pub(super) opened_at: Instant,
    focus_requested: bool,
}

/// 确认弹窗一帧里用户触发的动作。
#[derive(Default)]
struct OpenConfirmClicks {
    confirm: bool,
    cancel: bool,
    copy: bool,
}

/// 是否为程序内置的地址：本项目 GitHub 仓库及其下的页面，或预设邮箱服务商的官方授权码 / 应用密码申请页。
///
/// 更新说明里的发布页地址来自网络接口，不能只凭来源就当成内置，要按规范化后的地址核对。
pub(super) fn is_builtin_url(normalized_url: &str) -> bool {
    let is_repo_page = normalized_url
        .strip_prefix(GITHUB_REPO_URL)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']));
    is_repo_page || mail_core::preset::is_builtin_secret_apply_url(normalized_url)
}

impl MailApp {
    /// 打开设置、更新弹窗等程序自身界面上的链接：内置地址直接打开，其余照样请用户确认。
    pub(super) fn open_app_url(&mut self, ui: &mut Ui<'_>, url: &str) {
        match inspect_link(url, None) {
            Ok(link) if is_builtin_url(&link.normalized_url) => {
                if let Err(err) = platform::open_url(&link.normalized_url) {
                    ui.toast(err).danger();
                }
            }
            Ok(link) => self.request_open(ui, OpenTarget::Link(link)),
            Err(err) => {
                ui.toast(err).danger();
            }
        }
    }

    /// 弹出打开确认，等用户确认后再由 [`MailApp::open_confirmed_target`] 真正打开。
    pub(super) fn request_open(&mut self, ui: &mut Ui<'_>, target: OpenTarget) {
        self.pending_open = Some(PendingOpen {
            target,
            opened_at: Instant::now(),
            focus_requested: false,
        });
        ui.open_dialog(CONFIRM_OPEN_DIALOG);
    }

    /// 绘制打开确认弹窗；用户在本帧确认时返回要打开的目标。
    pub(super) fn confirm_open_dialog(&mut self, ui: &mut Ui<'_>) -> Option<OpenTarget> {
        let reduced = self.reduced_motion;
        let Some(mut pending) = self.pending_open.take() else {
            motion::render_closing_dialog::<OpenTarget>(
                ui,
                CONFIRM_OPEN_DIALOG,
                |target| target.title().to_owned(),
                |ui, target| {
                    render_open_confirm(ui, target, &mut true, reduced);
                },
            );
            return None;
        };

        let mut clicks = OpenConfirmClicks::default();
        ui.key(CONFIRM_OPEN_DIALOG, |ui| {
            ui.dialog(CONFIRM_OPEN_DIALOG)
                .title(pending.target.title())
                .children(|ui| {
                    clicks = render_open_confirm(
                        ui,
                        &pending.target,
                        &mut pending.focus_requested,
                        reduced,
                    );
                });
        });
        motion::cache_dialog_snapshot(ui, CONFIRM_OPEN_DIALOG, &pending.target);

        if clicks.copy
            && let OpenTarget::Link(link) = &pending.target
        {
            ui.copy_text(&link.normalized_url);
            ui.toast("已复制完整链接").success();
        }

        let guarded = pending.opened_at.elapsed() < DOUBLE_CLICK_GUARD;
        if ui.dialog_dismissed(CONFIRM_OPEN_DIALOG) {
            ui.request_repaint();
            // 只有遮罩点击才带指针释放；按 Esc 随时可以关闭。
            if guarded && ui.input().released {
                ui.open_dialog(CONFIRM_OPEN_DIALOG);
                pending.focus_requested = false;
                self.pending_open = Some(pending);
            }
            return None;
        }
        if clicks.cancel {
            ui.close_dialog(CONFIRM_OPEN_DIALOG);
            ui.request_repaint();
            return None;
        }
        if clicks.confirm && !guarded {
            ui.close_dialog(CONFIRM_OPEN_DIALOG);
            ui.request_repaint();
            return Some(pending.target);
        }
        self.pending_open = Some(pending);
        None
    }

    /// 打开用户已经确认过的链接或附件。
    pub(super) fn open_confirmed_target(&mut self, ui: &mut Ui<'_>, target: OpenTarget) {
        match target {
            OpenTarget::Link(link) if link.is_mailto => {
                let address = link
                    .normalized_url
                    .strip_prefix("mailto:")
                    .unwrap_or_default();
                let to = address.split('?').next().unwrap_or_default().to_owned();
                let mut draft = self.new_draft();
                draft.to.set_raw(&to);
                self.open_compose(ui, draft);
            }
            OpenTarget::Link(link) => {
                if let Err(err) = platform::open_url(&link.normalized_url) {
                    ui.toast(err).danger();
                }
            }
            OpenTarget::Attachment {
                message_id,
                index,
                safe_name,
                ..
            } => self.open_attachment(ui, message_id, index, &safe_name),
        }
    }
}

fn render_open_confirm(
    ui: &mut Ui<'_>,
    target: &OpenTarget,
    focus_requested: &mut bool,
    reduced: bool,
) -> OpenConfirmClicks {
    let t = ui.theme();
    let warning = target.warning();
    let mut clicks = OpenConfirmClicks::default();
    ui.column().w_fill().gap(12).children(|ui| {
        if let Some(warning) = &warning {
            ui.alert(warning).warning();
        }
        ui.text(target.hint()).text_sm().muted();
        // 地址可能长达数千字符：限制高度并在框内滚动，按钮始终留在可视区内。
        ui.scroll()
            .w_fill()
            .max_h(180)
            .scrollbar(Scrollbar::Auto)
            .px(12)
            .py(10)
            .gap(6)
            .rounded_md()
            .bg(t
                .background
                .mix(t.muted, if t.is_dark() { 0.45 } else { 0.5 }))
            .border(
                1,
                if warning.is_some() {
                    t.warning
                } else {
                    t.border
                },
            )
            .children(|ui| match target {
                OpenTarget::Link(link) => {
                    let (prefix, host, tail) = split_url_for_display(&link.normalized_url);
                    ui.rich_text::<()>(|text| {
                        text.text(prefix).muted();
                        text.bold(host);
                        text.text(tail);
                    })
                    .selectable()
                    .w_fill();
                }
                OpenTarget::Attachment {
                    message_id,
                    index,
                    safe_name,
                    ..
                } => {
                    ui.text(safe_name).font_semibold().selectable().w_fill();
                    let path = attachment_open_path(*message_id, *index, safe_name);
                    ui.text(path.display())
                        .text_sm()
                        .muted()
                        .selectable()
                        .w_fill();
                }
            });
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            if matches!(target, OpenTarget::Link(_))
                && motion::animated_action(ui, "open-confirm-copy", false, reduced, |ui| {
                    ui.button("复制链接")
                        .icon(IconName::Copy)
                        .ghost()
                        .response()
                })
                .clicked()
            {
                clicks.copy = true;
            }
            ui.spacer();
            let cancel = motion::animated_action(ui, "open-confirm-cancel", false, reduced, |ui| {
                ui.button("取消").outline().response()
            });
            let confirm = motion::animated_action(ui, "open-confirm-ok", false, reduced, |ui| {
                let button = ui.button(target.confirm_label());
                if warning.is_some() {
                    button.danger().response()
                } else {
                    button.primary().response()
                }
            });
            // 有风险时默认聚焦「取消」，避免顺手按 Enter 就打开。
            if !*focus_requested {
                *focus_requested = true;
                ui.focus(if warning.is_some() { &cancel } else { &confirm });
            }
            clicks.cancel = cancel.clicked();
            clicks.confirm = confirm.clicked();
        });
    });
    clicks
}
