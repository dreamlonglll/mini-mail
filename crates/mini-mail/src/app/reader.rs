use super::*;

impl MailApp {
    pub(super) fn reader(&mut self, ui: &mut Ui<'_>) {
        let reduced = self.reduced_motion;
        self.reader_background = ui.theme().background;
        let Some(message) = self.selected.and_then(|id| self.message_by_id(id)) else {
            let p = motion::enter_on_change(
                ui,
                "reader-empty",
                self.folder,
                0.0,
                motion::fast(),
                reduced,
            );
            let dy = motion::settle_offset(4.0, p, reduced);
            let t = ui.theme();
            ui.column()
                .fill()
                .center()
                .px(24)
                .gap(12)
                .opacity(p)
                .offset(0.0, dy)
                .children(|ui| {
                    ui.row()
                        .size(52, 52)
                        .center()
                        .rounded(14)
                        .bg(t
                            .background
                            .mix(t.accent, if t.is_dark() { 0.16 } else { 0.08 }))
                        .border(1, t.accent.alpha(if t.is_dark() { 0.28 } else { 0.18 }))
                        .children(|ui| {
                            ui.icon(IconName::Mail).size(24).text_color(t.accent);
                        });
                    ui.column().items_center().gap(4).children(|ui| {
                        ui.text("选择一封邮件阅读").text_size(15).font_semibold();
                        ui.text("在左侧列表中点选邮件，或使用快捷键快速浏览")
                            .text_sm()
                            .muted();
                    });
                    ui.flow().pt(4).gap(12).items_center().children(|ui| {
                        ui.row().gap(4).items_center().children(|ui| {
                            ui.kbd("Alt+↑/↓");
                            ui.text("切换邮件").text_size(11).muted();
                        });
                        ui.row().gap(4).items_center().children(|ui| {
                            ui.kbd("Ctrl+F");
                            ui.text("搜索邮件").text_size(11).muted();
                        });
                        ui.row().gap(4).items_center().children(|ui| {
                            ui.kbd("Ctrl+N");
                            ui.text("写邮件").text_size(11).muted();
                        });
                    });
                });
            return;
        };

        let mut action = None;
        let mut link = None;
        let move_targets: Vec<(FolderId, String, IconName)> = self
            .folders_of(message.account_id)
            .into_iter()
            .filter(|f| f.selectable && f.id != message.folder_id)
            .map(|f| (f.id, f.display_name().to_owned(), folder_icon(f)))
            .collect();

        let archive_target = self
            .archive_folder_for(message.account_id)
            .filter(|&fid| fid != message.folder_id);
        let is_in_trash = self
            .folder_by_id(message.folder_id)
            .is_some_and(|f| f.role == FolderRole::Trash);

        let is_draft = message.flags.draft
            || self
                .folder_by_id(message.folder_id)
                .is_some_and(|f| f.role == FolderRole::Drafts);
        let is_sent = !is_draft
            && self
                .folder_by_id(message.folder_id)
                .is_some_and(|f| f.role == FolderRole::Sent);

        // 阅读区窄时回复 / 转发也收成图标（用上一帧量到的视口宽度判断，首帧按宽版排）。
        let compact = self
            .reader_viewport
            .is_some_and(|r| r.w > 0.0 && r.w < READER_COMPACT_W);
        let flagged = message.flags.flagged;

        // 深色主题下正文被转成深色（或邮件自带深色样式）时，给一个切回原样的开关；判定不准时一键还原。
        let forced_original = self.original_colors_messages.contains(&message.id);
        let dark_rendered = self
            .body
            .as_ref()
            .filter(|b| b.message == message.id)
            .is_some_and(|b| matches!(b.scheme(), BodyScheme::Adapted | BodyScheme::Native));
        let show_color_toggle =
            ui.theme().is_dark() && !self.prefer_plain_text && (forced_original || dark_rendered);

        ui.column().fill().children(|ui| {
            ui.row()
                .w_fill()
                .h(PANE_HEADER_H)
                .px(12)
                .gap(2)
                .items_center()
                .children(|ui| {
                    // 主操作：宽时图标 + 文字，窄时只留图标（名称仍作为无障碍名称与提示）。
                    let primary = |ui: &mut Ui<'_>, text: &str, icon: IconName, tip: &str| {
                        let b = ui.button(text).icon(icon).ghost();
                        if compact {
                            b.icon_only().tooltip(tip).clicked()
                        } else {
                            b.tooltip(tip).clicked()
                        }
                    };
                    // 次要操作：一律图标按钮，悬停给出说明。
                    let tool = |ui: &mut Ui<'_>, text: &str, icon: IconName, tip: &str| {
                        ui.button(text)
                            .icon(icon)
                            .ghost()
                            .icon_only()
                            .tooltip(tip)
                            .clicked()
                    };
                    if is_draft {
                        if ui
                            .button("继续编辑草稿")
                            .icon(IconName::Edit)
                            .small()
                            .primary()
                            .clicked()
                        {
                            action = Some(ReaderAction::EditDraft);
                        }
                    } else {
                        if primary(ui, "回复", IconName::Rollback, "回复 (Ctrl+R)") {
                            action = Some(ReaderAction::Reply);
                        }
                        if primary(ui, "全部回复", IconName::Users, "全部回复 (Ctrl+Shift+R)")
                        {
                            action = Some(ReaderAction::ReplyAll);
                        }
                        if primary(ui, "转发", IconName::ArrowUpRight, "转发 (Ctrl+Shift+F)") {
                            action = Some(ReaderAction::Forward);
                        }
                    }
                    ui.spacer();

                    // 外层只保留高频整理动作：归档、移动、星标、删除；视图切换、已读切换、复制全文收进「⋯」。
                    if archive_target.is_some()
                        && tool(ui, "归档", IconName::Archive, "归档 (Ctrl+E)")
                    {
                        action = Some(ReaderAction::Archive);
                    }
                    if show_color_toggle {
                        let (label, icon, tip) = if forced_original {
                            ("深色显示", IconName::Moon, "深色显示")
                        } else {
                            ("原样显示", IconName::Sun, "原样显示")
                        };
                        if tool(ui, label, icon, tip) {
                            action = Some(ReaderAction::ToggleOriginalColors);
                        }
                    }
                    if !move_targets.is_empty() {
                        let trigger = ui
                            .button("移动")
                            .icon(IconName::FolderOpen)
                            .ghost()
                            .icon_only()
                            .tooltip("移动")
                            .response();
                        ui.dropdown_menu(&trigger).children(|ui| {
                            for (fid, name, icon) in &move_targets {
                                if ui.menu_item(name).icon(*icon).clicked() {
                                    action = Some(ReaderAction::MoveTo(*fid));
                                }
                            }
                        });
                    }
                    // 已加星标时星标按钮用琥珀色（局部主题只换前景色），一眼看出当前状态。
                    let star_theme = {
                        let mut th = ui.theme();
                        if flagged {
                            th.foreground = star_color(&th);
                        }
                        th
                    };
                    let (star, star_tip) = if flagged {
                        ("取消星标", "取消星标 (Ctrl+Shift+S)")
                    } else {
                        ("星标", "加星标 (Ctrl+Shift+S)")
                    };
                    if ui.with_theme(star_theme, |ui| tool(ui, star, IconName::Star, star_tip)) {
                        action = Some(ReaderAction::ToggleFlag);
                    }
                    let (del_name, del_tip) = if is_in_trash {
                        ("永久删除", "永久删除 (Delete)")
                    } else {
                        ("删除", "删除 (Delete)")
                    };
                    if tool(
                        ui,
                        "转为日程",
                        IconName::CalendarCheck,
                        "将这封邮件一键转为日程提醒",
                    ) {
                        action = Some(ReaderAction::CreateEvent);
                    }
                    if tool(ui, del_name, IconName::Trash, del_tip) {
                        action = Some(ReaderAction::Delete);
                    }
                    if motion::animated_action(
                        ui,
                        "reader-find-in-body-btn",
                        self.body_find_open,
                        reduced,
                        |ui| {
                            ui.button("正文内查找")
                                .icon(IconName::Search)
                                .ghost()
                                .icon_only()
                                .tooltip("查找 (Ctrl+Shift+H)")
                                .response()
                        },
                    )
                    .clicked()
                    {
                        action = Some(ReaderAction::ToggleFindInBody);
                    }
                    toolbar_divider(ui);
                    let more_trigger = ui
                        .button("更多操作")
                        .icon(IconName::More)
                        .ghost()
                        .icon_only()
                        .tooltip("更多操作")
                        .response();
                    ui.dropdown_menu(&more_trigger).children(|ui| {
                        // 右键菜单只能用指针打开，这里给键盘和读屏用户留同一个入口。
                        if is_sent {
                            if ui.menu_item("复制到写信").icon(IconName::Copy).clicked() {
                                action = Some(ReaderAction::CopyToCompose);
                            }
                            ui.menu_separator();
                        }
                        let seen_label = if message.flags.seen {
                            "标为未读"
                        } else {
                            "标为已读"
                        };
                        if ui
                            .menu_item(seen_label)
                            .icon(IconName::Mail)
                            .shortcut(Shortcut::command('u'))
                            .clicked()
                        {
                            action = Some(ReaderAction::ToggleSeen);
                        }
                        ui.menu_separator();
                        let (view_label, view_icon) = if self.prefer_plain_text {
                            ("切换为 HTML 富文本视图", IconName::Globe)
                        } else {
                            ("切换为纯文本安全视图", IconName::FileText)
                        };
                        if ui
                            .menu_item(view_label)
                            .icon(view_icon)
                            .shortcut(Shortcut::command('l'))
                            .clicked()
                        {
                            action = Some(ReaderAction::TogglePlainText);
                        }
                        if ui
                            .menu_item("复制正文纯文本")
                            .icon(IconName::Copy)
                            .clicked()
                        {
                            action = Some(ReaderAction::CopyBody);
                        }
                        ui.menu_separator();
                        if ui
                            .menu_item("放大正文")
                            .icon(IconName::ZoomIn)
                            .shortcut(Shortcut::command('='))
                            .disabled(self.body_zoom >= MAX_BODY_ZOOM - 0.001)
                            .clicked()
                        {
                            action = Some(ReaderAction::ZoomIn);
                        }
                        if ui
                            .menu_item("缩小正文")
                            .icon(IconName::ZoomOut)
                            .shortcut(Shortcut::command('-'))
                            .disabled(self.body_zoom <= MIN_BODY_ZOOM + 0.001)
                            .clicked()
                        {
                            action = Some(ReaderAction::ZoomOut);
                        }
                        if ui
                            .menu_item(format!(
                                "重置缩放（当前 {}%）",
                                (self.body_zoom * 100.0).round() as u32
                            ))
                            .shortcut(Shortcut::command('0'))
                            .disabled((self.body_zoom - 1.0).abs() <= 0.001)
                            .clicked()
                        {
                            action = Some(ReaderAction::ZoomReset);
                        }
                    });
                });
            ui.separator();
            self.reader_find_bar(ui);

            // 切换邮件时，整个阅读内容作为一个容器做 200ms 轻柔落位（起始透明度 0.15 避免快速连切闪白）。
            let enter = motion::enter_on_change(
                ui,
                "reader-message",
                message.id,
                0.15,
                motion::standard(),
                reduced,
            );
            let dy = motion::settle_offset(6.0, enter, reduced);

            // 滚动区自己不进命中列表，Response::rect() 恒为空；外面包一层可响应的容器，
            // 用它上一帧的矩形当作视口（正文按需渲染的可见范围、翻页的页高都靠它）。
            // 最外层使用 stack 叠放左下角链接悬停预览条（兼作防钓鱼域名提示）与划词复制浮动条。
            let hovered_snapshot = self.hovered_link.clone();
            let selected_text_snapshot = (!self.body_find_open)
                .then(|| {
                    self.body
                        .as_ref()
                        .filter(|b| b.has_selection())
                        .and_then(BodyView::selected_text)
                })
                .flatten();
            let mut copy_selection_clicked = false;
            let mut clear_selection_clicked = false;
            let (scroll, viewport) = ui.stack().fill().children(|ui| {
                let res = ui.column().fill().children_with_response(|ui| {
                    let (_, scroll) = ui.scroll().fill().children_with_response(|ui| {
                        ui.column()
                            .w_fill()
                            .opacity(enter)
                            .offset(0.0, dy)
                            .children(|ui| {
                                self.reader_thread_strip(ui, &message);
                                self.reader_header(ui, &message);
                                self.reader_calendar_invite_banner(ui, &message);
                                self.reader_otp_banner(ui, &message);
                                link = self.reader_body(ui, &message);
                            });
                    });
                    scroll
                });
                if let Some(sel_text) = &selected_text_snapshot
                    && hovered_snapshot.is_none()
                {
                    let sel_p = motion::enter_on_change(
                        ui,
                        "reader-selection-copy-bar",
                        true,
                        0.0,
                        motion::fast(),
                        reduced,
                    );
                    let sel_dy = motion::settle_offset(4.0, sel_p, reduced);
                    let char_count = sel_text.chars().count();
                    let t = ui.theme();
                    ui.row()
                        .self_end()
                        .justify_self_end()
                        .m(10)
                        .px(10)
                        .py(6)
                        .gap(6)
                        .items_center()
                        .rounded_md()
                        .bg(t.surface)
                        .border(1, t.accent.alpha(0.35))
                        .shadow(10, 2, Color::hex(0x000000).alpha(0.14))
                        .opacity(sel_p)
                        .offset(0.0, sel_dy)
                        .children(|ui| {
                            ui.text(format!("已选 {char_count} 字"))
                                .text_size(12)
                                .muted()
                                .tabular_nums(true);
                            if motion::animated_action(
                                ui,
                                "reader-copy-selection-btn",
                                false,
                                reduced,
                                |ui| {
                                    ui.button("复制选中")
                                        .icon(IconName::Copy)
                                        .small()
                                        .primary()
                                        .tooltip("复制 (Ctrl+C)")
                                        .response()
                                },
                            )
                            .clicked()
                            {
                                copy_selection_clicked = true;
                            }
                            if motion::animated_action(
                                ui,
                                "reader-clear-selection-btn",
                                false,
                                reduced,
                                |ui| {
                                    ui.button("取消选中")
                                        .icon(IconName::Close)
                                        .small()
                                        .ghost()
                                        .icon_only()
                                        .tooltip("清除选区")
                                        .response()
                                },
                            )
                            .clicked()
                            {
                                clear_selection_clicked = true;
                            }
                        });
                }
                if let Some(hovered) = &hovered_snapshot {
                    let max_bar_w = res
                        .1
                        .rect()
                        .w
                        .max(260.0)
                        .mul_add(0.85, 0.0)
                        .clamp(220.0, 620.0);
                    render_link_status_bar(ui, hovered, max_bar_w);
                }
                res
            });
            self.reader_viewport = Some(viewport.rect());

            // Ctrl+C 复制 HTML 正文中的划词选区（仅在无弹窗且非输入框聚焦时拦截）。
            let copy_shortcut = selected_text_snapshot.is_some()
                && !self.any_main_dialog_open(ui)
                && !self.search_filter_popover_open
                && ui.input().shortcuts.contains(&Shortcut::command('c'));
            if (copy_selection_clicked || copy_shortcut)
                && let Some(text) = selected_text_snapshot
            {
                ui.copy_text(&text);
                ui.toast("已复制选中文本").success();
            } else if clear_selection_clicked && let Some(body) = &mut self.body {
                body.clear_selection();
            }

            if self.reset_reader_scroll {
                self.reset_reader_scroll = false;
                ui.set_scroll_offset(&scroll, 0.0);
            } else if let Some(target_doc_y) = self.body_find_scroll_target.take() {
                let offset = ui.scroll_offset(&scroll);
                let header_offset = match (self.body_rect, self.reader_viewport) {
                    (Some(b), Some(v)) => (b.y - v.y + offset).max(0.0),
                    _ => 0.0,
                };
                let view_h = viewport.rect().h.max(120.0);
                let next_scroll = (header_offset + target_doc_y - view_h * 0.25).max(0.0);
                ui.set_scroll_offset(&scroll, next_scroll);
            }

            // PageDown / PageUp 翻阅正文（键盘操作零延迟，和浏览器一样每页留出八分之一的上一屏）。
            if !self.wizard.is_open() {
                let page = viewport.rect().h * 0.875;
                let offset = ui.scroll_offset(&scroll);
                if ui.action(Command::PageDown) {
                    ui.set_scroll_offset(&scroll, offset + page);
                }
                if ui.action(Command::PageUp) {
                    ui.set_scroll_offset(&scroll, (offset - page).max(0.0));
                }
            }
        });

        if let Some(hit) = link {
            self.follow_link(ui, &hit);
        }
        match action {
            Some(ReaderAction::EditDraft) => match self.store.load_draft(message.id) {
                Ok(Some(saved)) => {
                    self.open_compose(ui, ComposeState::from_saved_draft(saved));
                }
                Ok(None) => {
                    ui.toast("未找到该草稿内容").warning();
                }
                Err(err) => {
                    ui.toast(format!("读取草稿失败：{err}")).danger();
                }
            },
            Some(ReaderAction::Reply) => {
                self.open_reply(ui, &message, false);
            }
            Some(ReaderAction::ReplyAll) => {
                self.open_reply(ui, &message, true);
            }
            Some(ReaderAction::CopyToCompose) => self.copy_to_compose(ui, &message),
            Some(ReaderAction::Forward) => {
                self.open_forward(ui, &message);
            }
            Some(ReaderAction::ToggleFindInBody) => {
                if self.body_find_open {
                    self.close_body_find();
                } else {
                    self.body_find_open = true;
                    self.body_find_focus_requested = true;
                    self.body_find_applied_query.clear();
                }
            }
            Some(ReaderAction::TogglePlainText) => {
                self.prefer_plain_text = !self.prefer_plain_text;
                self.body_rect = None;
            }
            Some(ReaderAction::ToggleOriginalColors) => {
                // 正文按新的外观在下一帧重建（`reader_body` 比对外观）。
                if !self.original_colors_messages.remove(&message.id) {
                    self.original_colors_messages.insert(message.id);
                }
                self.body_rect = None;
            }
            Some(ReaderAction::CopyBody) => {
                let text = self
                    .body
                    .as_ref()
                    .map(BodyView::plain_text)
                    .unwrap_or_else(|| message.preview.clone());
                if text.trim().is_empty() {
                    ui.toast("当前邮件没有可复制的正文内容");
                } else {
                    ui.copy_text(&text);
                    ui.toast("已复制正文到剪贴板").success();
                }
            }
            Some(ReaderAction::ZoomIn) => self.step_body_zoom(BODY_ZOOM_STEP),
            Some(ReaderAction::ZoomOut) => self.step_body_zoom(-BODY_ZOOM_STEP),
            Some(ReaderAction::ZoomReset) => self.body_zoom = 1.0,
            Some(ReaderAction::Archive) => {
                if let Some(dest_id) = archive_target {
                    self.move_message_with_undo(ui, message.id, dest_id);
                }
            }
            Some(ReaderAction::MoveTo(dest_id)) => {
                self.move_message_with_undo(ui, message.id, dest_id);
            }
            Some(ReaderAction::ToggleFlag) => {
                self.toggle_flag_for(ui, message.id);
            }
            Some(ReaderAction::ToggleSeen) => {
                self.toggle_seen_for(ui, message.id);
            }
            Some(ReaderAction::Delete) => self.delete_with_feedback(ui, message.id),
            Some(ReaderAction::CreateEvent) => self.create_event_from_message(ui, &message),
            None => {}
        }
    }

    /// 当邮件包含 `.ics` / `text/calendar` 会议邀请时，在邮件头部下方渲染结构化日程卡片与 RSVP 按钮。
    pub(super) fn reader_calendar_invite_banner(
        &mut self,
        ui: &mut Ui<'_>,
        message: &MessageSummary,
    ) {
        self.ensure_opened_cache(message.id);
        let Some(snap) = self
            .opened_cache
            .as_ref()
            .filter(|c| c.message_id == message.id)
            .and_then(|c| c.calendar_invite.clone())
        else {
            return;
        };
        let invite_action = crate::calendar_ui::invite_card::render_invite_card(
            ui,
            &snap.invite,
            snap.saved_event_id,
            snap.saved_status,
            snap.rsvp_reopened,
            &snap.conflicts,
            self.reduced_motion,
        );
        match invite_action {
            crate::calendar_ui::invite_card::InviteCardAction::None => {}
            crate::calendar_ui::invite_card::InviteCardAction::Respond(status) => {
                self.respond_to_calendar_invite(ui, message, &snap.invite, Some(status));
            }
            crate::calendar_ui::invite_card::InviteCardAction::ChangeResponse => {
                self.set_invite_rsvp_reopened(true);
            }
            crate::calendar_ui::invite_card::InviteCardAction::SaveToCalendarOnly => {
                self.respond_to_calendar_invite(ui, message, &snap.invite, None);
            }
            crate::calendar_ui::invite_card::InviteCardAction::OpenInCalendar(eid) => {
                self.open_calendar_event(eid, Some(snap.invite.event.start_ts));
            }
            crate::calendar_ui::invite_card::InviteCardAction::OpenMeetingUrl(url) => {
                self.follow_link(
                    ui,
                    &LinkHit {
                        href: url,
                        text: String::new(),
                    },
                );
            }
        }
    }

    /// 确保阅读区的同会话邮件缓存与当前选中邮件、列表版本号同步。
    pub(super) fn ensure_thread_cache(&mut self, message_id: MessageId) {
        if self
            .cached_thread
            .as_ref()
            .is_some_and(|(id, rev, _)| *id == message_id && *rev == self.list_revision)
        {
            return;
        }
        let thread = self.store.thread_messages(message_id).unwrap_or_default();
        self.cached_thread = Some((message_id, self.list_revision, thread));
    }

    /// 当当前邮件属于多封往来的会话串时，在邮件头上方展示可折叠展开的上下文历史卡片。
    pub(super) fn reader_thread_strip(&mut self, ui: &mut Ui<'_>, current: &MessageSummary) {
        self.ensure_thread_cache(current.id);
        let thread = match &self.cached_thread {
            Some((id, _, list)) if *id == current.id && list.len() > 1 => list.clone(),
            _ => return,
        };
        let reduced = self.reduced_motion;
        let t = ui.theme();
        let card_bg = t
            .background
            .mix(t.muted, if t.is_dark() { 0.45 } else { 0.55 });
        let cur_bg = t
            .background
            .mix(t.accent, if t.is_dark() { 0.16 } else { 0.08 });
        let mut toggle_expand: Option<MessageId> = None;
        let mut switch_to: Option<MessageId> = None;
        let mut reply_item: Option<MessageSummary> = None;

        ui.column().w_fill().px(24).pt(14).gap(6).children(|ui| {
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                ui.icon(IconName::MessageSquare)
                    .size(13)
                    .text_color(t.accent);
                ui.text(format!("会话往来（共 {} 封）", thread.len()))
                    .text_size(12)
                    .font_semibold()
                    .text_color(t.accent);
            });
            for item in &thread {
                let is_current = item.id == current.id;
                let is_expanded = !is_current && self.expanded_thread_ids.contains(&item.id);
                let who = item.from.as_ref().map_or("（无发件人）", |a| a.short());
                let date_str = format::compact_date(item.date);
                let preview = if item.preview.trim().is_empty() {
                    "（无预览）"
                } else {
                    item.preview.trim()
                };
                let item_text = if is_expanded {
                    Some(self.plain_text_for(item))
                } else {
                    None
                };
                ui.key(("thread-item", item.id), |ui| {
                    ui.column()
                        .w_fill()
                        .px(10)
                        .py(6)
                        .gap(6)
                        .rounded_md()
                        .bg(if is_current { cur_bg } else { card_bg })
                        .border(
                            1,
                            if is_current {
                                t.accent.alpha(0.35)
                            } else {
                                t.border
                            },
                        )
                        .children(|ui| {
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                sender_avatar(
                                    ui,
                                    who,
                                    item.from.as_ref().map_or("", |a| a.email.as_str()),
                                    20.0,
                                );
                                ui.text(who).text_sm().font_semibold();
                                if is_current {
                                    ui.row()
                                        .px(5)
                                        .py(1)
                                        .rounded_sm()
                                        .bg(t.accent.alpha(0.16))
                                        .children(|ui| {
                                            ui.text("当前")
                                                .text_size(10)
                                                .font_semibold()
                                                .text_color(t.accent);
                                        });
                                    ui.spacer();
                                } else if is_expanded {
                                    ui.spacer();
                                } else {
                                    ui.text(preview).text_sm().muted().w_fill().truncate();
                                }
                                ui.text(&date_str).text_size(11).muted().tabular_nums(true);
                                if !is_current {
                                    if motion::animated_action(
                                        ui,
                                        ("thread-toggle", item.id),
                                        is_expanded,
                                        reduced,
                                        |ui| {
                                            ui.button(if is_expanded { "收起" } else { "展开" })
                                                .icon(if is_expanded {
                                                    IconName::ChevronUp
                                                } else {
                                                    IconName::ChevronDown
                                                })
                                                .small()
                                                .ghost()
                                                .response()
                                        },
                                    )
                                    .clicked()
                                    {
                                        toggle_expand = Some(item.id);
                                    }
                                    if motion::animated_action(
                                        ui,
                                        ("thread-open", item.id),
                                        false,
                                        reduced,
                                        |ui| ui.button("阅读").small().outline().response(),
                                    )
                                    .clicked()
                                    {
                                        switch_to = Some(item.id);
                                    }
                                }
                            });
                            if let Some(body_text) = item_text {
                                let exp_p = motion::enter_on_change(
                                    ui,
                                    ("thread-body", item.id),
                                    is_expanded,
                                    0.0,
                                    motion::fast(),
                                    reduced,
                                );
                                let exp_dy = motion::settle_offset(4.0, exp_p, reduced);
                                ui.column()
                                    .w_fill()
                                    .pt(4)
                                    .gap(6)
                                    .opacity(exp_p)
                                    .offset(0.0, exp_dy)
                                    .children(|ui| {
                                        ui.separator();
                                        let shown: String = body_text.chars().take(1200).collect();
                                        ui.text(shown).text_sm().selectable();
                                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                                            ui.spacer();
                                            if motion::animated_action(
                                                ui,
                                                ("thread-reply", item.id),
                                                false,
                                                reduced,
                                                |ui| {
                                                    ui.button("回复此封")
                                                        .icon(IconName::Rollback)
                                                        .small()
                                                        .outline()
                                                        .response()
                                                },
                                            )
                                            .clicked()
                                            {
                                                reply_item = Some(item.clone());
                                            }
                                        });
                                    });
                            }
                        });
                });
            }
        });

        if let Some(id) = toggle_expand
            && !self.expanded_thread_ids.remove(&id)
        {
            self.expanded_thread_ids.insert(id);
        }
        if let Some(id) = switch_to {
            self.select_message(id);
            self.pending_scroll_to_selected = true;
        } else if let Some(msg) = reply_item {
            self.open_reply(ui, &msg, false);
        }
    }

    pub(super) fn close_body_find(&mut self) {
        self.body_find_open = false;
        self.body_find_focus_requested = false;
        self.body_find_applied_query.clear();
        self.body_find_matches.clear();
        self.body_find_plain_count = 0;
        self.body_find_index = 0;
        self.body_find_scroll_target = None;
        if let Some(body) = &mut self.body {
            body.clear_selection();
        }
    }

    pub(super) fn refresh_body_find_matches(&mut self) {
        let q = self.body_find_query.trim().to_owned();
        self.body_find_applied_query = self.body_find_query.clone();
        self.body_find_matches.clear();
        self.body_find_plain_count = 0;
        self.body_find_index = 0;
        self.body_find_scroll_target = None;
        if q.is_empty() {
            if let Some(body) = &mut self.body {
                body.clear_selection();
            }
            return;
        }
        let Some(body) = &mut self.body else {
            return;
        };
        let use_fallback = self.prefer_plain_text || body.is_blitz_failed();
        if use_fallback {
            let text = body.plain_text();
            self.body_find_plain_count = match_ranges(&text, &[q.to_lowercase()]).len();
        } else {
            let matches = body.find_matches(&q);
            if let Some(first) = matches.first() {
                body.highlight_match(first);
                self.body_find_scroll_target = Some(first.y);
            } else {
                body.clear_selection();
            }
            self.body_find_matches = matches;
        }
    }

    pub(super) fn step_body_find(&mut self, delta: isize) {
        let total = self.body_find_matches.len();
        if total == 0 {
            return;
        }
        let next = ((self.body_find_index as isize + delta).rem_euclid(total as isize)) as usize;
        self.body_find_index = next;
        if let Some(matched) = self.body_find_matches.get(next)
            && let Some(body) = &mut self.body
        {
            body.highlight_match(matched);
            self.body_find_scroll_target = Some(matched.y);
        }
    }

    /// 阅读区顶部正文内查找条（支持 HTML 定位高亮与纯文本高亮，按钮均使用 `motion::animated_action`）。
    pub(super) fn reader_find_bar(&mut self, ui: &mut Ui<'_>) {
        if !self.body_find_open {
            return;
        }
        let reduced = self.reduced_motion;
        let p = motion::enter_on_change(
            ui,
            "reader-find-bar",
            self.body_find_open,
            0.0,
            motion::fast(),
            reduced,
        );
        let dy = motion::settle_offset(4.0, p, reduced);
        let use_fallback =
            self.prefer_plain_text || self.body.as_ref().is_some_and(BodyView::is_blitz_failed);
        let total = if use_fallback {
            self.body_find_plain_count
        } else {
            self.body_find_matches.len()
        };
        let count_text = if self.body_find_query.trim().is_empty() {
            String::new()
        } else if total == 0 {
            "0 处匹配".to_owned()
        } else if use_fallback {
            format!("共 {total} 处匹配")
        } else {
            format!("{} / {}", self.body_find_index + 1, total)
        };

        let mut step_delta: Option<isize> = None;
        let mut close_now = false;
        let mut changed = false;
        let t = ui.theme();
        let bar_bg = t
            .background
            .mix(t.muted, if t.is_dark() { 0.60 } else { 0.50 });

        ui.row()
            .w_fill()
            .px(16)
            .py(6)
            .gap(6)
            .items_center()
            .bg(bar_bg)
            .opacity(p)
            .offset(0.0, dy)
            .children(|ui| {
                let resp = ui
                    .text_input(&mut self.body_find_query)
                    .placeholder("在正文内查找…")
                    .aria_label("在正文内查找")
                    .icon(IconName::Search)
                    .clearable()
                    .w(240)
                    .response();
                if self.body_find_focus_requested {
                    self.body_find_focus_requested = false;
                    ui.focus(&resp);
                }
                if resp.changed() {
                    changed = true;
                }
                if resp.submitted() {
                    step_delta = Some(if ui.input().shift { -1 } else { 1 });
                }
                if resp.focused() && ui.key_pressed(Key::Escape) {
                    close_now = true;
                }
                if !count_text.is_empty() {
                    ui.text(&count_text)
                        .text_size(12)
                        .tabular_nums(true)
                        .text_color(if total == 0 {
                            t.warning
                        } else {
                            t.muted_foreground
                        });
                }
                ui.spacer();
                if !use_fallback {
                    if motion::animated_action(ui, "body-find-prev", false, reduced, |ui| {
                        ui.button("上一处")
                            .icon(IconName::ChevronUp)
                            .small()
                            .ghost()
                            .icon_only()
                            .disabled(total == 0)
                            .tooltip("上一处匹配 (Shift+Enter)")
                            .response()
                    })
                    .clicked()
                    {
                        step_delta = Some(-1);
                    }
                    if motion::animated_action(ui, "body-find-next", false, reduced, |ui| {
                        ui.button("下一处")
                            .icon(IconName::ChevronDown)
                            .small()
                            .ghost()
                            .icon_only()
                            .disabled(total == 0)
                            .tooltip("下一处匹配 (Enter)")
                            .response()
                    })
                    .clicked()
                    {
                        step_delta = Some(1);
                    }
                }
                if motion::animated_action(ui, "body-find-close", false, reduced, |ui| {
                    ui.button("关闭正文查找")
                        .icon(IconName::Close)
                        .small()
                        .ghost()
                        .icon_only()
                        .tooltip("关闭 (Esc)")
                        .response()
                })
                .clicked()
                {
                    close_now = true;
                }
            });
        ui.separator();

        if close_now {
            self.close_body_find();
        } else if changed {
            self.refresh_body_find_matches();
        } else if let Some(d) = step_delta {
            if self.body_find_applied_query != self.body_find_query {
                self.refresh_body_find_matches();
            } else {
                self.step_body_find(d);
            }
        }
    }

    pub(super) fn reader_header(&mut self, ui: &mut Ui<'_>, message: &MessageSummary) {
        self.ensure_opened_cache(message.id);
        let (attachments, thumbs): (Vec<Attachment>, HashMap<usize, Bitmap>) = self
            .opened_cache
            .as_ref()
            .filter(|c| c.message_id == message.id)
            .map(|c| (c.attachments.clone(), c.thumbs.clone()))
            .unwrap_or_default();
        let self_email = self
            .accounts
            .iter()
            .find(|a| a.id == message.account_id)
            .map(|a| a.email.clone())
            .unwrap_or_default();
        let mut open_one: Option<(usize, String, usize)> = None;
        let mut save_one: Option<(usize, String)> = None;
        let mut save_all = false;
        let mut toggle_details = false;
        let expanded = self.header_details_expanded;
        let t = ui.theme();

        ui.column()
            .w_fill()
            .px(24)
            .pt(20)
            .pb(16)
            .gap(14)
            .children(|ui| {
                let subject = if message.subject.is_empty() {
                    "（无主题）"
                } else {
                    &message.subject
                };
                ui.text(subject).text_size(20).font_semibold().selectable();
                let narrow_header = ui.available_width() < 520.0;
                let from = message.from.clone().unwrap_or_default();
                ui.row().w_fill().gap(12).items_center().children(|ui| {
                    sender_avatar(ui, from.short(), &from.email, 40.0);
                    ui.column().w_fill().gap(3).children(|ui| {
                        if narrow_header {
                            // 窄阅读区：首行发件人名 + 紧凑日期，完整邮箱独立第二行，避免地址被截断。
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.text(from.short())
                                    .font_semibold()
                                    .truncate()
                                    .layout_priority(1.0);
                                ui.spacer();
                                if message.flags.flagged {
                                    let star = star_color(&ui.theme());
                                    ui.icon(IconName::Star).text_color(star);
                                }
                                ui.text(format::compact_date(message.date))
                                    .muted()
                                    .text_sm()
                                    .tabular_nums(true)
                                    .tooltip(format::full_date(message.date));
                            });
                            if !from.email.is_empty() && from.email != from.short() {
                                ui.text(&from.email).muted().text_sm().truncate();
                            }
                        } else {
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.text(from.short())
                                    .font_semibold()
                                    .truncate()
                                    .layout_priority(1.0);
                                if !from.email.is_empty() && from.email != from.short() {
                                    ui.text(&from.email)
                                        .muted()
                                        .text_sm()
                                        .truncate()
                                        .layout_priority(0.5);
                                }
                                ui.spacer();
                                if message.flags.flagged {
                                    let star = star_color(&ui.theme());
                                    ui.icon(IconName::Star).text_color(star);
                                }
                                ui.text(format::full_date(message.date))
                                    .muted()
                                    .text_sm()
                                    .tabular_nums(true)
                                    .truncate()
                                    .layout_priority(1.0);
                            });
                        }

                        // 收件人摘要：当前账户简化为「我」，右侧提供可展开详情按钮查看完整地址并复制。
                        let to_short: Vec<String> = message
                            .to
                            .iter()
                            .map(|a| format_address_short(a, &self_email))
                            .collect();
                        let cc_short: Vec<String> = message
                            .cc
                            .iter()
                            .map(|a| format_address_short(a, &self_email))
                            .collect();
                        let summary_line = if cc_short.is_empty() {
                            format!("收件人：{}", to_short.join("，"))
                        } else {
                            format!(
                                "收件人：{} · 抄送：{}",
                                to_short.join("，"),
                                cc_short.join("，")
                            )
                        };
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.text(summary_line).muted().text_sm().truncate();
                            let mut tiny = ui.theme();
                            tiny.control_height_sm = 20.0;
                            if ui.with_theme(tiny, |ui| {
                                ui.button(if expanded { "收起" } else { "详情" })
                                    .icon(if expanded {
                                        IconName::ChevronUp
                                    } else {
                                        IconName::ChevronDown
                                    })
                                    .small()
                                    .ghost()
                                    .clicked()
                            }) {
                                toggle_details = true;
                            }
                        });
                    });
                });

                if expanded {
                    let detail_bg = t
                        .background
                        .mix(t.muted, if t.is_dark() { 0.55 } else { 0.65 });
                    ui.column()
                        .w_fill()
                        .px(12)
                        .py(10)
                        .gap(6)
                        .rounded(8)
                        .bg(detail_bg)
                        .border(1, t.border)
                        .children(|ui| {
                            header_detail_row(ui, "发件人", &from.to_string());
                            if !message.to.is_empty() {
                                let all_to: Vec<String> = message
                                    .to
                                    .iter()
                                    .map(|a| format_address_detail(a, &self_email))
                                    .collect();
                                header_detail_row(ui, "收件人", &all_to.join("\n"));
                            }
                            if !message.cc.is_empty() {
                                let all_cc: Vec<String> = message
                                    .cc
                                    .iter()
                                    .map(|a| format_address_detail(a, &self_email))
                                    .collect();
                                header_detail_row(ui, "抄送", &all_cc.join("\n"));
                            }
                            header_detail_row(ui, "时间", &format::full_date(message.date));
                        });
                }

                if !attachments.is_empty() {
                    let card_bg = t
                        .background
                        .mix(t.muted, if t.is_dark() { 0.50 } else { 0.55 });
                    let card_hover = t
                        .background
                        .mix(t.muted, if t.is_dark() { 0.78 } else { 0.88 });
                    ui.flow().w_fill().gap(8).items_center().children(|ui| {
                        for a in &attachments {
                            ui.key(a.index, |ui| {
                                let thumb = thumbs.get(&a.index);
                                ui.row()
                                    .pl(6)
                                    .pr(4)
                                    .py(6)
                                    .gap(6)
                                    .items_center()
                                    .bg(card_bg)
                                    .border(1, t.border)
                                    .rounded(10)
                                    .children(|ui| {
                                        let (_, open_resp) = ui
                                            .row()
                                            .gap(8)
                                            .pr(4)
                                            .items_center()
                                            .rounded(6)
                                            .hover(|s| s.bg(card_hover))
                                            .children_with_response(|ui| {
                                                if let Some(bmp) = thumb {
                                                    ui.row()
                                                        .size(40, 40)
                                                        .center()
                                                        .rounded(6)
                                                        .overflow_hidden()
                                                        .bg(t.background)
                                                        .border(1, t.border)
                                                        .children(|ui| {
                                                            ui.image(bmp).size(40, 40);
                                                        });
                                                } else {
                                                    ui.row()
                                                        .size(40, 40)
                                                        .center()
                                                        .rounded(6)
                                                        .bg(t.background)
                                                        .border(1, t.border)
                                                        .children(|ui| {
                                                            ui.icon(attachment_icon(&a.filename))
                                                                .size(20)
                                                                .text_color(t.muted_foreground);
                                                        });
                                                }
                                                ui.column().max_w(180).gap(2).children(|ui| {
                                                    ui.text(&a.filename)
                                                        .text_sm()
                                                        .font_medium()
                                                        .truncate();
                                                    ui.text(format::size(a.size))
                                                        .text_size(11)
                                                        .muted()
                                                        .tabular_nums(true);
                                                });
                                            });
                                        if open_resp.hovered() {
                                            ui.set_cursor(CursorIcon::Pointer);
                                        }
                                        ui.tooltip(&open_resp, &a.filename);
                                        if open_resp.clicked() {
                                            open_one = Some((a.index, a.filename.clone(), a.size));
                                        }
                                        if ui
                                            .button(format!("另存为 {}", a.filename))
                                            .icon(IconName::Download)
                                            .small()
                                            .ghost()
                                            .icon_only()
                                            .tooltip("另存为…")
                                            .clicked()
                                        {
                                            save_one = Some((a.index, a.filename.clone()));
                                        }
                                    });
                            });
                        }
                        if attachments.len() > 1
                            && ui
                                .button("全部保存")
                                .icon(IconName::Download)
                                .ghost()
                                .clicked()
                        {
                            save_all = true;
                        }
                    });
                }
            });
        ui.row()
            .w_fill()
            .px(24)
            .pb(14)
            .children(|ui| ui.separator());
        if toggle_details {
            self.header_details_expanded = !self.header_details_expanded;
        }
        if let Some((idx, filename, size)) = open_one {
            self.request_open_attachment(ui, message.id, idx, &filename, size);
        } else if let Some((idx, filename)) = save_one {
            let safe = sanitize_filename(&filename);
            if is_dangerous_attachment_ext(&safe) {
                self.pending_dangerous_attachment = Some(PendingDangerousSave::Single {
                    message_id: message.id,
                    index: idx,
                    safe_name: safe,
                });
                ui.open_dialog(DANGEROUS_ATTACHMENT_DIALOG);
            } else {
                self.pending_save_attachment = Some((message.id, idx, safe.clone()));
                let dialog = FileDialog::save_file().title("保存附件").file_name(safe);
                ui.show_file_dialog(SAVE_ATTACHMENT_DIALOG, dialog);
            }
        } else if save_all {
            let dangerous: Vec<String> = attachments
                .iter()
                .map(|a| sanitize_filename(&a.filename))
                .filter(|name| is_dangerous_attachment_ext(name))
                .collect();
            if !dangerous.is_empty() {
                self.pending_dangerous_attachment = Some(PendingDangerousSave::All {
                    message_id: message.id,
                    dangerous_names: dangerous,
                });
                ui.open_dialog(DANGEROUS_ATTACHMENT_DIALOG);
            } else {
                self.pending_save_all = Some(message.id);
                let dialog = FileDialog::open_folder().title("选择附件保存目录");
                ui.show_file_dialog(SAVE_ALL_ATTACHMENTS_DIALOG, dialog);
            }
        }
    }

    /// 邮件含验证码时，在阅读区邮件头下方展示醒目的一键复制横条。
    pub(super) fn reader_otp_banner(&mut self, ui: &mut Ui<'_>, message: &MessageSummary) {
        self.ensure_opened_cache(message.id);
        let Some(otp) = self
            .opened_cache
            .as_ref()
            .filter(|c| c.message_id == message.id)
            .and_then(|c| c.detected_otp.clone())
        else {
            return;
        };

        let now = Instant::now();
        let mut copied_recently = false;
        if let Some((msg_id, expires_at)) = self.otp_copied_feedback {
            if msg_id == message.id && now < expires_at {
                copied_recently = true;
                ui.request_repaint_after(expires_at.saturating_duration_since(now));
            } else if now >= expires_at {
                self.otp_copied_feedback = None;
            }
        }

        let reduced = self.reduced_motion;
        let t = ui.theme();
        let dark = t.is_dark();
        let banner_bg = if copied_recently {
            t.success.alpha(if dark { 0.14 } else { 0.08 })
        } else {
            t.accent.alpha(if dark { 0.14 } else { 0.07 })
        };
        let banner_border = if copied_recently {
            t.success.alpha(0.36)
        } else {
            t.accent.alpha(0.28)
        };
        let pill_bg = if copied_recently {
            t.success.alpha(if dark { 0.22 } else { 0.14 })
        } else {
            t.surface
        };
        let mut copy_clicked = false;

        ui.row().w_fill().px(24).pb(8).children(|ui| {
            ui.row()
                .w_fill()
                .px(12)
                .py(8)
                .gap(10)
                .items_center()
                .bg(banner_bg)
                .border(1, banner_border)
                .rounded_md()
                .children(|ui| {
                    ui.icon(IconName::Key)
                        .size(16)
                        .text_color(if copied_recently { t.success } else { t.accent });
                    ui.text("检测到验证码").text_sm().font_medium();
                    ui.row()
                        .px(10)
                        .py(3)
                        .rounded(6)
                        .bg(pill_bg)
                        .border(1, banner_border)
                        .children(|ui| {
                            ui.text(&otp.code)
                                .text_size(15)
                                .font_semibold()
                                .mono()
                                .tabular_nums(true)
                                .selectable();
                        });
                    ui.spacer();
                    if copied_recently {
                        let mut ok_theme = t;
                        ok_theme.foreground = t.success;
                        ok_theme.border_strong = t.success.alpha(0.5);
                        if ui.with_theme(ok_theme, |ui| {
                            ui.button("已复制")
                                .icon(IconName::Check)
                                .small()
                                .outline()
                                .clicked()
                        }) {
                            copy_clicked = true;
                        }
                    } else if motion::animated_action(
                        ui,
                        ("reader-copy-otp", message.id),
                        false,
                        reduced,
                        |ui| {
                            ui.button("复制验证码")
                                .icon(IconName::Copy)
                                .small()
                                .primary()
                                .response()
                        },
                    )
                    .clicked()
                    {
                        copy_clicked = true;
                    }
                });
        });

        if copy_clicked {
            ui.copy_text(&otp.code);
            self.otp_copied_feedback = Some((message.id, Instant::now() + Duration::from_secs(2)));
            ui.toast(format!("已复制验证码 {}", otp.code)).success();
            if self.settings.mark_read_on_copy_otp && !message.flags.seen {
                self.mark_message_seen_silent(message.id);
            }
        }
    }

    /// 正文。返回本帧被点击的链接（含显示文字与目标 href）；同时更新 `self.hovered_link`。
    pub(super) fn reader_body(
        &mut self,
        ui: &mut Ui<'_>,
        message: &MessageSummary,
    ) -> Option<LinkHit> {
        self.ensure_opened_cache(message.id);
        let has_cached_body = self
            .opened_cache
            .as_ref()
            .filter(|c| c.message_id == message.id)
            .is_some_and(|c| c.has_body);
        if !has_cached_body {
            let mut retry = false;
            ui.column()
                .w_fill()
                .px(24)
                .py(28)
                .gap(10)
                .items_center()
                .children(|ui| {
                    if self.loading_bodies.contains(&message.id) {
                        ui.row().gap(8).items_center().children(|ui| {
                            ui.spinner();
                            ui.text("正在从服务器下载正文…").muted();
                        });
                    } else if let Some(err) = self.body_errors.get(&message.id) {
                        ui.alert(format!("正文下载失败：{err}")).danger();
                        if ui
                            .button("重试下载")
                            .icon(IconName::Refresh)
                            .outline()
                            .clicked()
                        {
                            retry = true;
                        }
                    } else {
                        ui.text("该邮件正文尚未缓存到本地").muted();
                        if ui
                            .button("下载正文")
                            .icon(IconName::Refresh)
                            .outline()
                            .clicked()
                        {
                            retry = true;
                        }
                    }
                });
            if retry && let Some(engine) = &self.sync_engine {
                self.body_errors.remove(&message.id);
                self.loading_bodies.insert(message.id);
                engine.fetch_body(
                    message.account_id,
                    message.folder_id,
                    message.id,
                    message.uid,
                );
            }
            return None;
        }

        // 正文左右各留 BODY_GUTTER，加上 Blitz 自带的 16px 页边距，与标题区的 24px 左缘对齐。
        let width = (ui.available_width() - BODY_GUTTER * 2.0).max(200.0);
        let scale = ui.scale_factor();
        let sender_email = message
            .from
            .as_ref()
            .map(|a| a.email.trim().to_owned())
            .unwrap_or_default();
        let sender_in_trust_list = !sender_email.is_empty()
            && self
                .trusted_senders_cache
                .iter()
                .any(|s| s.eq_ignore_ascii_case(&sender_email));
        // 仅当发件人在信任列表且本封邮件通过 DMARC 或与 From 域名对齐的 DKIM 认证时自动放行远程图片，防 From 伪造。
        let sender_trusted = sender_in_trust_list && message.sender_auth_aligned;
        let auth_unverified_trusted = sender_in_trust_list && !message.sender_auth_aligned;
        let allow_remote = sender_trusted || self.allowed_remote_messages.contains(&message.id);
        // 深色主题下正文以阅读区底色为纸色转深色；用户选了“原样显示”的仍按浅色排。
        let theme = ui.theme();
        let appearance = if theme.is_dark() && !self.original_colors_messages.contains(&message.id)
        {
            BodyAppearance::Dark {
                canvas: rgb8(theme.background),
            }
        } else {
            BodyAppearance::Light
        };

        if self.body.as_ref().is_none_or(|b| {
            b.message != message.id
                || b.allow_remote() != allow_remote
                || b.appearance() != appearance
        }) {
            let body = self
                .store
                .body(message.id)
                .ok()
                .flatten()
                .unwrap_or_default();
            let inline = self.store.inline_resources(message.id).unwrap_or_default();
            let remote_loader = if allow_remote {
                self.remote_image_source(message.account_id)
            } else {
                None
            };
            let waker = self.waker.clone().or_else(|| Some(ui.waker()));
            self.body = Some(BodyView::new(
                message.id,
                &body,
                &inline,
                remote_loader,
                waker,
                width,
                scale,
                appearance,
            ));
            self.body_rect = None;
        }
        let body = self.body.as_mut().expect("刚建好");
        body.poll_remote();
        body.layout(width, scale, self.body_zoom);

        if self.body_find_open && self.body_find_applied_query != self.body_find_query {
            self.refresh_body_find_matches();
        }

        let body = self.body.as_mut().expect("刚建好");
        let use_fallback = self.prefer_plain_text || body.is_blitz_failed();
        if !use_fallback {
            // 上一帧的位置算出可见范围；第一帧还没有位置，先渲染一屏。
            let (top, bottom) = match (self.reader_viewport, self.body_rect) {
                (Some(viewport), Some(area)) => {
                    (viewport.y - area.y, viewport.y + viewport.h - area.y)
                }
                _ => (0.0, ui.window_size().1),
            };
            body.ensure_visible(top, bottom);
        }

        // 正文加载完成或 HTML/纯文本模式切换时平滑淡入落位（200ms，可随时打断）。
        let reveal = motion::enter_on_change(
            ui,
            "reader-body-ready",
            (message.id, use_fallback, allow_remote),
            0.2,
            motion::standard(),
            self.reduced_motion,
        );
        let dy = motion::settle_offset(4.0, reveal, self.reduced_motion);

        let blocked = body.blocked_remote();
        let has_remote_images = body.has_remote_images();
        let remote_status = body.remote_status();
        let blitz_failed = body.is_blitz_failed();
        let shrunk = !use_fallback && body.is_shrunk();
        let fit_pct = (body.fit_scale() * 100.0).round() as u32;
        let height = body.height();
        let revision = body.revision();
        let links = body.link_areas();
        let current_zoom = self.body_zoom;
        let user_zoomed = (current_zoom - 1.0).abs() > 0.01;
        let zoom_pct = (current_zoom * 100.0).round() as u32;

        let mut allow_once = false;
        let mut retry_remote = false;
        let mut trust_sender = false;
        let mut untrust_sender = false;
        let mut fallback_link: Option<LinkHit> = None;
        let mut hovered_link: Option<&LinkHit> = None;
        let mut clicked_link: Option<&LinkHit> = None;
        let mut zoom_delta: Option<f32> = None;
        let mut zoom_reset = false;
        let mut pinch_factor: Option<f32> = None;

        let area = ui
            .column()
            .w_fill()
            .opacity(reveal)
            .offset(0.0, dy)
            .children(|ui| {
                let theme = ui.theme();
                if message.sender_auth_failed {
                    ui.row().w_fill().px(24).pb(8).children(|ui| {
                        ui.row()
                            .w_fill()
                            .px(12)
                            .py(8)
                            .gap(8)
                            .items_start()
                            .bg(theme.danger.alpha(0.10))
                            .border(1, theme.danger.alpha(0.38))
                            .rounded_md()
                            .children(|ui| {
                                ui.icon(IconName::Shield).text_color(theme.danger);
                                ui.text("发件人未通过 DMARC/DKIM 安全认证，可能存在冒充风险，请谨慎核实链接与附件。")
                                    .text_sm()
                                    .text_color(theme.danger)
                                    .w_fill();
                            });
                    });
                }
                if !use_fallback && !allow_remote && blocked > 0 {
                    ui.row().w_fill().px(24).pb(8).children(|ui| {
                        ui.row()
                            .w_fill()
                            .px(12)
                            .py(8)
                            .gap(8)
                            .items_center()
                            .bg(theme.warning.alpha(0.10))
                            .border(1, theme.warning.alpha(0.32))
                            .rounded_md()
                            .children(|ui| {
                                ui.icon(IconName::Shield).text_color(theme.warning);
                                if auth_unverified_trusted {
                                    ui.text(format_args!(
                                        "已拦截 {blocked} 张远程图片（此邮件未通过发件人 DMARC/DKIM 身份认证，暂不自动放行）"
                                    ))
                                    .text_sm();
                                } else {
                                    ui.text(format_args!("已拦截 {blocked} 张远程图片，保护你的隐私"))
                                        .text_sm();
                                }
                                ui.spacer();
                                if ui
                                    .button("显示远程图片")
                                    .icon(IconName::Image)
                                    .small()
                                    .outline()
                                    .clicked()
                                {
                                    allow_once = true;
                                }
                                if !sender_email.is_empty()
                                    && !sender_in_trust_list
                                    && ui
                                        .button("始终信任此发件人")
                                        .icon(IconName::ShieldCheck)
                                        .small()
                                        .ghost()
                                        .clicked()
                                {
                                    trust_sender = true;
                                }
                            });
                    });
                } else if !use_fallback && sender_trusted && has_remote_images {
                    ui.row().w_fill().px(24).pb(6).children(|ui| {
                        ui.row()
                            .w_fill()
                            .px(10)
                            .py(5)
                            .gap(6)
                            .items_center()
                            .bg(theme.muted)
                            .rounded_sm()
                            .children(|ui| {
                                ui.icon(IconName::ShieldCheck).text_color(theme.success);
                                ui.text(format_args!(
                                    "已按信任列表自动显示来自 {sender_email} 的远程图片"
                                ))
                                .text_sm()
                                .muted()
                                .truncate();
                                ui.spacer();
                                if ui.button("取消信任").small().link().clicked() {
                                    untrust_sender = true;
                                }
                            });
                    });
                }

                if !use_fallback && allow_remote {
                    if remote_status.pending > 0 {
                        ui.row().w_fill().px(24).pb(6).children(|ui| {
                            ui.row()
                                .w_fill()
                                .px(10)
                                .py(5)
                                .gap(8)
                                .items_center()
                                .bg(theme.muted)
                                .rounded_sm()
                                .children(|ui| {
                                    ui.spinner();
                                    ui.text(format_args!(
                                        "正在加载远程图片（剩余 {} 项）…",
                                        remote_status.pending
                                    ))
                                    .text_sm()
                                    .muted();
                                });
                        });
                    } else if remote_status.failed > 0 {
                        let reason = remote_status
                            .last_error
                            .as_deref()
                            .unwrap_or("网络或服务器错误");
                        let all_failed = remote_status.loaded == 0;
                        ui.row().w_fill().px(24).pb(6).children(|ui| {
                            let bar = ui.column().w_fill().px(12).py(8).gap(4);
                            let bar = if all_failed {
                                bar.bg(theme.warning.alpha(0.10))
                                    .border(1, theme.warning.alpha(0.32))
                                    .rounded_md()
                            } else {
                                bar.bg(theme.muted).rounded_sm()
                            };
                            bar.children(|ui| {
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    ui.icon(IconName::Alert).text_color(theme.warning);
                                    if all_failed {
                                        ui.text(format_args!(
                                            "远程图片加载失败（共 {} 项）",
                                            remote_status.failed
                                        ))
                                        .text_sm()
                                        .font_medium();
                                    } else {
                                        ui.text(format_args!(
                                            "已加载 {} 项远程图片，另有 {} 项失败",
                                            remote_status.loaded, remote_status.failed
                                        ))
                                        .text_sm()
                                        .muted();
                                    }
                                    ui.spacer();
                                    if ui
                                        .button("重试")
                                        .icon(IconName::Refresh)
                                        .small()
                                        .outline()
                                        .clicked()
                                    {
                                        retry_remote = true;
                                    }
                                });
                                ui.text(reason)
                                    .text_sm()
                                    .muted()
                                    .w_fill()
                                    .selectable();
                            });
                        });
                    }
                }

                if user_zoomed {
                    ui.row().w_fill().px(24).pb(6).children(|ui| {
                        ui.row()
                            .w_fill()
                            .px(10)
                            .py(4)
                            .gap(6)
                            .items_center()
                            .bg(theme.muted)
                            .rounded_sm()
                            .children(|ui| {
                                ui.icon(if current_zoom >= 1.0 {
                                    IconName::ZoomIn
                                } else {
                                    IconName::ZoomOut
                                })
                                .text_color(theme.accent);
                                ui.text(format_args!("正文缩放 {zoom_pct}%"))
                                    .text_sm()
                                    .tabular_nums(true);
                                ui.spacer();
                                let mut tiny = ui.theme();
                                tiny.control_height_sm = 22.0;
                                ui.with_theme(tiny, |ui| {
                                    if ui
                                        .button("缩小正文")
                                        .icon(IconName::ZoomOut)
                                        .small()
                                        .ghost()
                                        .icon_only()
                                        .disabled(current_zoom <= MIN_BODY_ZOOM + 0.001)
                                        .tooltip("缩小 (Ctrl+-)")
                                        .clicked()
                                    {
                                        zoom_delta = Some(-BODY_ZOOM_STEP);
                                    }
                                    if ui
                                        .button("放大正文")
                                        .icon(IconName::ZoomIn)
                                        .small()
                                        .ghost()
                                        .icon_only()
                                        .disabled(current_zoom >= MAX_BODY_ZOOM - 0.001)
                                        .tooltip("放大 (Ctrl+=)")
                                        .clicked()
                                    {
                                        zoom_delta = Some(BODY_ZOOM_STEP);
                                    }
                                    if ui
                                        .button("重置 100%")
                                        .small()
                                        .ghost()
                                        .tooltip("重置缩放 (Ctrl+0)")
                                        .clicked()
                                    {
                                        zoom_reset = true;
                                    }
                                });
                            });
                    });
                }

                if shrunk {
                    ui.row()
                        .w_fill()
                        .px(24)
                        .pb(6)
                        .gap(6)
                        .items_center()
                        .children(|ui| {
                            ui.icon(IconName::ZoomOut)
                                .text_color(theme.muted_foreground);
                            ui.text(format_args!("已按 {fit_pct}% 自动缩放以适应当前阅读区宽度"))
                                .text_sm()
                                .muted();
                        });
                }

                if use_fallback {
                    if blitz_failed {
                        ui.row().w_fill().px(24).pb(6).children(|ui| {
                            ui.alert("HTML 引擎未能渲染此邮件，已自动切换为安全纯文本视图")
                                .warning();
                        });
                    }
                    let doc = self.body.as_ref().expect("刚建好").fallback_doc();
                    let find_needle = self
                        .body_find_open
                        .then_some(self.body_find_query.as_str());
                    let zoomed =
                        theme.with_font_size((theme.font_size * current_zoom).clamp(9.0, 36.0));
                    let (link, fallback_resp) = ui.column().w_fill().children_with_response(|ui| {
                        ui.with_theme(zoomed, |ui| render_fallback_body(ui, doc, find_needle))
                    });
                    fallback_link = link;
                    if let Some(pinch) = ui.pinch_on(&fallback_resp) {
                        pinch_factor = Some(pinch.factor);
                    }
                    None
                } else {
                    // 宽度用 FILL 跟随容器，而不是把量到的宽度写死：写死的宽度会反过来撑住滚动内容，
                    // 量出来的永远是首帧的窗口宽度（阅读区比它窄时右侧内容被裁掉，也再缩不回去）。
                    Some(ui.row().w_fill().px(BODY_GUTTER).children(|ui| {
                        ui.stack().w_fill().children(|ui| {
                            let area = ui
                                .custom_area(BODY_TAG, Sizing::FILL, height)
                                .revision(revision)
                                .aria_role(Role::Document)
                                .aria_label("邮件正文")
                                .response();
                            // 鼠标移动时，CPUI 只在指针换到另一个控件上才重绘，而整篇正文是一个控件。
                            // 给每个链接叠一块透明感应区，指针进出链接才会立即换形状、更新链接预览。
                            let rects = links
                                .iter()
                                .flat_map(|link| link.rects.iter().map(move |rect| (link, rect)));
                            for (i, (link, &[x, y, w, h])) in rects.enumerate() {
                                ui.key(("body-link", i), |ui| {
                                    let (_, resp) = ui
                                        .row()
                                        .size(w, h)
                                        .self_start()
                                        .justify_self_start()
                                        .offset(x, y)
                                        .children_with_response(|_| {});
                                    if resp.hovered() {
                                        hovered_link = Some(&link.hit);
                                    }
                                    if resp.clicked() {
                                        clicked_link = Some(&link.hit);
                                    }
                                });
                            }
                            area
                        })
                    }))
                }
            });

        if zoom_reset {
            self.body_zoom = 1.0;
        } else if let Some(delta) = zoom_delta {
            self.step_body_zoom(delta);
        }
        if let Some(factor) = pinch_factor {
            self.body_zoom = (self.body_zoom * factor).clamp(MIN_BODY_ZOOM, MAX_BODY_ZOOM);
        }

        if allow_once {
            self.allowed_remote_messages.insert(message.id);
            self.body = None;
            self.body_rect = None;
            ui.toast("正在加载远程图片…");
        } else if retry_remote {
            self.body = None;
            self.body_rect = None;
            ui.toast("正在重新加载远程图片…");
        } else if trust_sender && !sender_email.is_empty() {
            if let Err(err) = self.store.set_sender_trusted(&sender_email, true) {
                ui.toast(format!("保存信任发件人失败：{err}")).danger();
            } else {
                self.trusted_senders_cache = self.store.trusted_senders().unwrap_or_default();
                // 用户正看着本封邮件点击信任：立即放行本封，同时对未来未通过 DMARC/DKIM 认证的邮件仍保持保护。
                self.allowed_remote_messages.insert(message.id);
                self.body = None;
                self.body_rect = None;
                if message.sender_auth_aligned {
                    ui.toast(format!("已信任 {sender_email}，今后将自动显示其远程图片"))
                        .success();
                } else {
                    ui.toast(format!(
                        "已信任 {sender_email} 并加载本封图片（未通过身份认证的邮件仍需手动确认）"
                    ))
                    .success();
                }
            }
        } else if untrust_sender && !sender_email.is_empty() {
            if let Err(err) = self.store.set_sender_trusted(&sender_email, false) {
                ui.toast(format!("取消信任失败：{err}")).danger();
            } else {
                self.trusted_senders_cache = self.store.trusted_senders().unwrap_or_default();
                self.allowed_remote_messages.remove(&message.id);
                self.body = None;
                self.body_rect = None;
                ui.toast(format!("已取消信任 {sender_email}"));
            }
        }

        if let Some(hit) = fallback_link {
            self.hovered_link = None;
            return Some(hit);
        }

        if let Some(area) = area {
            let rect = area.rect();
            self.body_rect = Some(rect);
            if let Some(pinch) = ui.pinch_on(&area) {
                self.body_zoom =
                    (self.body_zoom * pinch.factor).clamp(MIN_BODY_ZOOM, MAX_BODY_ZOOM);
            }
            // 是否悬停在链接上只看感应区，不逐点命中正文：两者边界差几像素，混用时指针会停在旧形状上。
            let over_body = area.hovered() || hovered_link.is_some();
            if over_body {
                ui.set_cursor(if hovered_link.is_some() {
                    CursorIcon::Pointer
                } else {
                    CursorIcon::Text
                });
            }
            let inspected =
                hovered_link.and_then(|hit| inspect_link(&hit.href, Some(&hit.text)).ok());
            if self.hovered_link != inspected {
                self.hovered_link = inspected;
                // 链接预览条在正文之前声明，要再画一帧才会出现或消失。
                ui.request_repaint();
            }

            // HTML 正文鼠标拖拽划词选区：位移超过 4px 进入选区，避免干扰正常点击链接。
            let pointer = ui.input().pointer;
            if ui.input().pressed
                && over_body
                && let Some((px, py)) = pointer
            {
                let local_x = px - rect.x;
                let local_y = py - rect.y;
                self.body_select_origin = Some((local_x, local_y));
                self.body_selecting = false;
                if let Some(body) = &mut self.body {
                    body.start_selection(local_x, local_y);
                }
            } else if let Some((ox, oy)) = self.body_select_origin
                && (ui.input().down || ui.input().released)
                && let Some((px, py)) = pointer
            {
                let local_x = px - rect.x;
                let local_y = py - rect.y;
                if (local_x - ox).hypot(local_y - oy) >= 4.0 {
                    self.body_selecting = true;
                }
                if self.body_selecting
                    && let Some(body) = &mut self.body
                {
                    body.extend_selection(local_x, local_y);
                }
            }
            let was_selecting = self.body_selecting;
            if ui.input().released {
                if !was_selecting
                    && hovered_link.is_none()
                    && self.body_select_origin.is_some()
                    && !self.body_find_open
                    && let Some(body) = &mut self.body
                {
                    body.clear_selection();
                }
                self.body_select_origin = None;
                self.body_selecting = false;
            }

            if !was_selecting && let Some(hit) = clicked_link {
                return Some(hit.clone());
            }
            if !was_selecting
                && area.clicked()
                && let Some((x, y)) = pointer
                && let Some(body) = &self.body
            {
                return body.link_hit_at(x - rect.x, y - rect.y);
            }
        } else {
            self.body_rect = None;
            self.hovered_link = None;
        }
        None
    }

    /// 点击正文链接：先展示完整链接请用户确认，确认后才打开。
    pub(super) fn follow_link(&mut self, ui: &mut Ui<'_>, hit: &LinkHit) {
        match inspect_link(&hit.href, Some(&hit.text)) {
            Ok(link) => self.request_open(ui, OpenTarget::Link(link)),
            Err(err) => {
                ui.toast(err).danger();
            }
        }
    }

    pub(super) fn ensure_remote_loader(&mut self) -> Option<Arc<RemoteImageLoader>> {
        if self.remote_loader.is_none() {
            match RemoteImageLoader::new() {
                Ok(loader) => self.remote_loader = Some(loader),
                Err(err) => log::error!("初始化远程图片下载器失败：{err}"),
            }
        }
        self.remote_loader.clone()
    }

    /// 放行远程图片后从哪里取：直连账户直接下载；经服务器收发的账户走服务器的图片代理，
    /// 连不上服务器时如实报错，不改走直连。
    pub(super) fn remote_image_source(
        &mut self,
        account_id: AccountId,
    ) -> Option<RemoteImageSource> {
        let loader = self.ensure_remote_loader()?;
        let account = self.accounts.iter().find(|a| a.id == account_id);
        Some(match remote_image_server(account) {
            None => RemoteImageSource::Direct(loader),
            Some(server_id) => {
                match mail_core::relay::setup::relay_client_for(&self.store, &self.vault, server_id)
                {
                    Ok((_, client)) => RemoteImageSource::Relay { loader, client },
                    Err(err) => RemoteImageSource::Unavailable(format!("{err:#}")),
                }
            }
        })
    }
}

/// 远程图片要经哪台邮件服务器的图片代理取：经服务器收发的账户返回服务器 id，直连账户为 `None`。
pub(super) fn remote_image_server(account: Option<&Account>) -> Option<MailServerId> {
    account.and_then(|a| a.source.server_id())
}

/// 把 URL 拆成 `(协议前缀, 加粗域名/目标, 路径后缀)`，供防钓鱼链接状态栏与打开确认弹窗渲染。
/// `user@host` 里的用户名片段常被用来冒充域名，归入前缀，只突出真实主机。
pub(super) fn split_url_for_display(url: &str) -> (&str, &str, &str) {
    let trimmed = url.trim();
    if let Some(rest) = trimmed.strip_prefix("mailto:") {
        let end = rest.find('?').unwrap_or(rest.len());
        return ("mailto:", &rest[..end], &rest[end..]);
    }
    if let Some(scheme_pos) = trimmed.find("://") {
        let authority_start = scheme_pos + 3;
        let rest = &trimmed[authority_start..];
        let host_end = authority_start + rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let host_start = trimmed[authority_start..host_end]
            .rfind('@')
            .map_or(authority_start, |at| authority_start + at + 1);
        return (
            &trimmed[..host_start],
            &trimmed[host_start..host_end],
            &trimmed[host_end..],
        );
    }
    ("", trimmed, "")
}

/// 阅读区左下角链接悬停预览条：协议次色 + 真实域名加粗高对比 + 可疑链接警告提示。
pub(super) fn render_link_status_bar(ui: &mut Ui<'_>, hovered: &InspectedLink, max_w: f32) {
    let t = ui.theme();
    let (prefix, host, tail) = split_url_for_display(&hovered.normalized_url);
    let bg = t.surface.mix(t.background, 0.08);
    let warn = hovered.is_suspicious();
    let border = if warn { t.warning } else { t.border_strong };
    ui.row()
        .self_end()
        .justify_self_start()
        .m(10)
        .max_w(max_w)
        .px(10)
        .py(4)
        .gap(4)
        .items_center()
        .bg(bg)
        .border(1, border)
        .rounded_md()
        .shadow(
            10,
            2,
            Color::hex(0x000000).alpha(if t.is_dark() { 0.35 } else { 0.12 }),
        )
        .children(|ui| {
            ui.icon(IconName::ExternalLink).text_color(if warn {
                t.warning
            } else {
                t.muted_foreground
            });
            ui.row().gap(0).items_center().children(|ui| {
                if !prefix.is_empty() {
                    ui.text(prefix).text_size(12).muted();
                }
                if !host.is_empty() {
                    ui.text(host)
                        .text_size(12)
                        .font_semibold()
                        .text_color(if warn { t.warning } else { t.foreground })
                        .layout_priority(2.0);
                }
                if !tail.is_empty() {
                    ui.text(tail).text_size(12).muted().truncate();
                }
            });
        });
}

/// CPUI 颜色转 8 位 sRGB（忽略透明度）。
pub(super) fn rgb8(color: Color) -> [u8; 3] {
    let c = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    [c(color.r), c(color.g), c(color.b)]
}

/// 邮件头展开详情中的一条可复制字段行。
pub(super) fn header_detail_row(ui: &mut Ui<'_>, label: &str, value: &str) {
    ui.row().w_fill().gap(10).items_start().children(|ui| {
        ui.text(label).text_sm().muted().w(48);
        ui.text(value).text_sm().selectable();
    });
}

/// 邮件头摘要里的地址简称：本账户简化显示为“我”。
pub(super) fn format_address_short(addr: &Address, self_email: &str) -> String {
    if !self_email.is_empty() && addr.email.trim().eq_ignore_ascii_case(self_email.trim()) {
        "我".to_owned()
    } else {
        addr.short().to_owned()
    }
}

/// 邮件头展开详情里的完整地址，本账户附加“（我）”。
pub(super) fn format_address_detail(addr: &Address, self_email: &str) -> String {
    let full = addr.to_string();
    if !self_email.is_empty() && addr.email.trim().eq_ignore_ascii_case(self_email.trim()) {
        format!("{full}（我）")
    } else {
        full
    }
}
