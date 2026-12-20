use super::*;

impl MailApp {
    pub(super) fn ensure_parsed_query_cache(&mut self) {
        if self.parsed_query_cache.query != self.query {
            let parsed = parse_query(&self.query);
            let highlights = parsed.highlight_terms();
            self.parsed_query_cache = ParsedQueryCache {
                query: self.query.clone(),
                parsed,
                highlights,
            };
        }
    }

    pub(super) fn ensure_list_entries_cache(&mut self) {
        let today = Local::now().date_naive();
        let thread_view = self.settings.thread_view && self.query.trim().is_empty();
        if self.list_entries_cache.valid
            && self.list_entries_cache.list_revision == self.list_revision
            && self.list_entries_cache.filter == self.list_filter
            && self.list_entries_cache.thread_view == thread_view
            && self.list_entries_cache.today == today
        {
            return;
        }
        let (entries, thread_counts) = if thread_view {
            build_list_entries_threaded(&self.list, self.list_filter)
        } else {
            (
                build_list_entries(&self.list, self.list_filter),
                HashMap::new(),
            )
        };
        let visible_count = entries
            .iter()
            .filter(|e| matches!(e, ListRowItem::Message(_)))
            .count();
        let unread_count = self.list.iter().filter(|m| !m.flags.seen).count();
        let date_labels = self
            .list
            .iter()
            .map(|m| format::list_date(m.date))
            .collect();
        self.list_entries_cache = ListEntriesCache {
            valid: true,
            list_revision: self.list_revision,
            filter: self.list_filter,
            thread_view,
            today,
            entries,
            thread_counts,
            visible_count,
            unread_count,
            date_labels,
        };
    }

    pub(super) fn ensure_folder_lookup_cache(&mut self) {
        if self.folder_lookup_cache.valid
            && self.folder_lookup_cache.revision == self.folders_revision
        {
            return;
        }
        let roles: HashMap<FolderId, FolderRole> =
            self.folders.iter().map(|f| (f.id, f.role)).collect();
        let account_folders: HashMap<AccountId, Vec<(FolderId, String, IconName, FolderRole)>> =
            self.accounts
                .iter()
                .map(|acc| {
                    let items = self
                        .folders_of(acc.id)
                        .into_iter()
                        .filter(|f| f.selectable)
                        .map(|f| (f.id, f.display_name().to_owned(), folder_icon(f), f.role))
                        .collect();
                    (acc.id, items)
                })
                .collect();
        self.folder_lookup_cache = FolderLookupCache {
            valid: true,
            revision: self.folders_revision,
            roles,
            account_folders,
        };
    }

    pub(super) fn ensure_location_badge_cache(&mut self, show_location: bool) {
        if self.location_badge_cache.valid
            && self.location_badge_cache.list_revision == self.list_revision
            && self.location_badge_cache.folders_revision == self.folders_revision
            && self.location_badge_cache.show_location == show_location
        {
            return;
        }
        let badges = if show_location {
            self.list
                .iter()
                .map(|m| {
                    let hue = (self.accounts.len() > 1)
                        .then(|| {
                            self.accounts
                                .iter()
                                .find(|a| a.id == m.account_id)
                                .map(|a| avatar_hue(&a.email))
                        })
                        .flatten();
                    self.message_location_badge(m).map(|label| (label, hue))
                })
                .collect()
        } else {
            Vec::new()
        };
        self.location_badge_cache = LocationBadgeCache {
            valid: true,
            list_revision: self.list_revision,
            folders_revision: self.folders_revision,
            show_location,
            badges,
        };
    }

    pub(super) fn archive_folder_for(&self, account_id: AccountId) -> Option<FolderId> {
        self.folders
            .iter()
            .find(|f| f.account_id == account_id && f.role == FolderRole::Archive && f.selectable)
            .map(|f| f.id)
    }

    pub(super) fn trash_folder_for(&self, account_id: AccountId) -> Option<FolderId> {
        self.folders
            .iter()
            .find(|f| f.account_id == account_id && f.role == FolderRole::Trash && f.selectable)
            .map(|f| f.id)
    }

    pub(super) fn message_location_badge(&self, msg: &MessageSummary) -> Option<String> {
        let folder_name = self
            .folder_by_id(msg.folder_id)
            .map(|f| f.display_name().to_owned())?;
        if self.accounts.len() > 1
            && let Some(acc) = self.accounts.iter().find(|a| a.id == msg.account_id)
        {
            Some(format!("{} · {folder_name}", acc.short_label()))
        } else {
            Some(folder_name)
        }
    }

    /// 邮件列表快速筛选条（全部 / 未读 / 星标 / 有附件）与列表密度切换。
    ///
    /// 动效（遵循空间连续性与可中断原则）：
    /// - 标准动效：底层保留原生按钮的点击、悬停、键盘焦点环与无障碍语义，上层用圆角裁剪胶囊承载
    ///   强调色文案副本并按 `motion::glide()`（240ms 强 `ease-in-out`）滑移变形，背景与文字颜色
    ///   在胶囊边界处严格同步切换，随时点击可从当前位置平滑折返；
    /// - 减弱动效：关闭水平滑移，改为各选项 160ms `ease-out` 的柔和背景与文字色过渡。
    pub(super) fn filter_bar(&mut self, ui: &mut Ui<'_>) {
        let prev_filter = self.list_filter;
        let mut next_filter = prev_filter;
        let mut toggle_compact = false;
        let reduced = self.reduced_motion;
        let t = ui.theme();
        let active_bg = t
            .background
            .mix(t.accent, if t.is_dark() { 0.28 } else { 0.14 });
        let mut chip_theme = t;
        chip_theme.control_height_sm = FILTER_CHIP_H;

        ui.with_theme(chip_theme, |ui| {
            ui.row()
                .w_fill()
                .px(12)
                .pb(6)
                .gap(FILTER_CHIP_GAP)
                .items_center()
                .children(|ui| {
                    ui.stack().children(|ui| {
                        // 与下方 `local_mut("filter-bar-measured")` 处于同一 stack 作用域：
                        // 首次拿到全部按钮测量矩形之前，先由激活按钮自绘底色，避免首帧闪烁。
                        let slide_ready = !reduced && ui.local("filter-bar-measured", || false);
                        let mut chip_rects = [Rect::default(); LIST_FILTERS.len()];
                        let mut chip_hovered = [false; LIST_FILTERS.len()];
                        let mut chip_pressed = [false; LIST_FILTERS.len()];

                        ui.row().gap(FILTER_CHIP_GAP).items_center().children(|ui| {
                            for (i, filter) in LIST_FILTERS.into_iter().enumerate() {
                                let active = prev_filter == filter;
                                let resp = if reduced {
                                    // 减弱动效：不做位移，保留 160ms 柔和底色与文字色淡入淡出。
                                    let sel = ui.animate_with(
                                        ("filter-chip-sel", filter),
                                        if active { 1.0 } else { 0.0 },
                                        motion::fast(),
                                    );
                                    if sel > 0.01 {
                                        let mut fade_th = ui.theme();
                                        fade_th.secondary = t.background.mix(active_bg, sel);
                                        fade_th.secondary_foreground =
                                            t.foreground.mix(t.accent, sel);
                                        ui.with_theme(fade_th, |ui| {
                                            ui.button(filter.label()).small().response()
                                        })
                                    } else {
                                        ui.button(filter.label()).small().ghost().response()
                                    }
                                } else if slide_ready {
                                    // 滑动胶囊接管激活态视觉；当前选中项的底层悬停底色置透明，
                                    // 避免与上层圆角胶囊在抗锯齿圆角边缘叠出灰边。
                                    if active {
                                        let mut quiet_th = ui.theme();
                                        quiet_th.muted = t.background.alpha(0.0);
                                        ui.with_theme(quiet_th, |ui| {
                                            ui.button(filter.label()).small().ghost().response()
                                        })
                                    } else {
                                        ui.button(filter.label()).small().ghost().response()
                                    }
                                } else if active {
                                    let mut active_th = ui.theme();
                                    active_th.secondary = active_bg;
                                    active_th.secondary_foreground = t.accent;
                                    ui.with_theme(active_th, |ui| {
                                        ui.button(filter.label()).small().response()
                                    })
                                } else {
                                    ui.button(filter.label()).small().ghost().response()
                                };

                                chip_rects[i] = resp.rect();
                                chip_hovered[i] = resp.hovered();
                                chip_pressed[i] = resp.pressed();
                                if resp.clicked() {
                                    next_filter = filter;
                                }
                            }
                        });

                        let measured = chip_rects.iter().all(|r| r.w > 0.0 && r.h > 0.0);
                        ui.local_mut("filter-bar-measured", || false, |ready| *ready = measured);

                        if measured {
                            let origin_x = chip_rects[0].x;
                            let mut slots = [(0.0f32, 0.0f32); LIST_FILTERS.len()];
                            for i in 0..LIST_FILTERS.len() {
                                slots[i] = (chip_rects[i].x - origin_x, chip_rects[i].w);
                            }
                            let prev_slot = slots[prev_filter.index()];
                            let next_slot = slots[next_filter.index()];
                            let (pill_x, pill_w) = motion::glide_span(
                                ui,
                                "filter-pill",
                                (prev_filter, prev_slot.0, prev_slot.1),
                                next_filter,
                                next_slot.0,
                                next_slot.1,
                                motion::glide(),
                                reduced,
                            );

                            if !reduced {
                                let target_idx = next_filter.index();
                                let hov = motion::hover_fade(
                                    ui,
                                    "filter-pill-hov",
                                    chip_hovered[target_idx],
                                );
                                let prs = ui.animate_with(
                                    "filter-pill-prs",
                                    if chip_pressed[target_idx] { 1.0 } else { 0.0 },
                                    motion::press(),
                                );
                                let pill_bg = active_bg.mix(t.accent, hov * 0.05 + prs * 0.08);
                                let paint_data = FilterPillPaint {
                                    slots,
                                    pill: (pill_x, pill_w),
                                    font_size: chip_theme.font_size_sm,
                                    text_color: t.accent,
                                };
                                let rev = paint_data.revision();
                                self.filter_pill_paint = paint_data;

                                // 仅包裹移动中的圆角裁剪窗口，不拦截鼠标事件，不向无障碍树重复暴露文本。
                                ui.row()
                                    .w(pill_w)
                                    .h(FILTER_CHIP_H)
                                    .offset(pill_x, 0.0)
                                    .rounded(t.radius)
                                    .bg(pill_bg)
                                    .overflow_hidden()
                                    .children(|ui| {
                                        ui.custom_area(FILTER_PILL_TAG, pill_w, FILTER_CHIP_H)
                                            .pointer_events_none()
                                            .revision(rev);
                                    });
                            }
                        }
                    });
                    ui.spacer();
                    let compact_tip = if self.settings.compact_list {
                        "切换舒适列表"
                    } else {
                        "切换紧凑列表"
                    };
                    let mut compact = self.settings.compact_list;
                    if ui
                        .toggle(&mut compact, "紧凑列表")
                        .icon(IconName::List)
                        .small()
                        .icon_only()
                        .tooltip(compact_tip)
                        .changed()
                    {
                        toggle_compact = true;
                    }
                });
        });
        if next_filter != self.list_filter {
            self.list_filter = next_filter;
            self.prune_selection_if_filtered_out();
        }
        if toggle_compact {
            self.settings.compact_list = !self.settings.compact_list;
            let _ = self.store.save_settings(&self.settings);
        }
    }

    pub(super) fn message_list(&mut self, ui: &mut Ui<'_>) {
        // 先兑现已到期的搜索防抖，确保标题计数与列表条目在同一帧保持同步。
        self.flush_search_debounce(ui);
        self.ensure_parsed_query_cache();
        self.ensure_list_entries_cache();
        let is_searching = !self.query.trim().is_empty();
        let folder_name = self
            .folder
            .and_then(|id| self.folder_by_id(id))
            .map_or_else(String::new, |f| f.display_name().to_owned());
        let title = if self.search_all_folders && is_searching {
            "全库搜索".to_owned()
        } else if is_searching {
            format!("搜索 · {folder_name}")
        } else {
            folder_name
        };
        let mut clicked = None;
        let mut trigger_load_older: Option<(AccountId, FolderId)> = None;
        let mut trigger_load_more_local = false;
        let mut trigger_remote_search: Option<(AccountId, FolderId, String)> = None;
        let mut trigger_reauth_account: Option<Account> = None;
        let mut trigger_retry_account: Option<AccountId> = None;
        let current_folder_meta = self.folder.and_then(|id| self.folder_by_id(id)).cloned();
        let current_account = self
            .selected_sidebar_account()
            .and_then(|id| self.accounts.iter().find(|a| a.id == id))
            .cloned();
        let current_account_state = (!self.demo_mode)
            .then(|| {
                current_account
                    .as_ref()
                    .and_then(|a| self.account_states.get(&a.id))
                    .cloned()
            })
            .flatten();
        let can_load_older = !self.demo_mode
            && self.query.trim().is_empty()
            && !self.list.is_empty()
            && current_folder_meta
                .as_ref()
                .is_some_and(|f| f.selectable && *self.folder_has_more.get(&f.id).unwrap_or(&true));
        let can_remote_search = !self.demo_mode
            && !self.query.trim().is_empty()
            && !self.parsed_query_cache.parsed.has_warnings()
            && !self.search_all_folders
            && current_folder_meta.as_ref().is_some_and(|f| f.selectable);
        let reduced = self.reduced_motion;
        let has_accounts = !self.accounts.is_empty();
        let syncing = self.any_syncing();
        let visible_count = self.list_entries_cache.visible_count;
        let list_unread = self.list_entries_cache.unread_count;
        let folder_unread = if is_searching {
            0
        } else {
            current_folder_meta
                .as_ref()
                .map_or(0, |f| f.unread as usize)
        };
        let unread = list_unread.max(folder_unread);
        let count_subtitle = if is_searching {
            if self.searching_local {
                "正在搜索…".to_owned()
            } else {
                match visible_count {
                    0 => "没有匹配的邮件".to_owned(),
                    n => format!("匹配 {n} 封"),
                }
            }
        } else if self.list_filter != ListFilter::All {
            format!(
                "已筛选（{}）· {visible_count} / {} 封",
                self.list_filter.label(),
                self.list.len()
            )
        } else {
            match (self.list.len(), unread) {
                (0, 0) => "没有邮件".to_owned(),
                (0, u) => format!("{u} 封未读"),
                (n, 0) => format!("{n} 封"),
                (n, u) => format!("{n} 封 · {u} 封未读"),
            }
        };
        let subtitle = if !self.search_all_folders
            && self.accounts.len() > 1
            && let Some(acc) = &current_account
        {
            format!("{} · {count_subtitle}", acc.short_label())
        } else {
            count_subtitle
        };

        // 主窗口无弹窗且无输入控件占用方向键时，支持 ↑ / ↓ / Home / End / Enter 浏览列表。
        if !self.any_main_dialog_open(ui) && !self.search_filter_popover_open && visible_count > 0 {
            if ui.key_pressed(Key::Down) {
                self.step_selection(1);
            } else if ui.key_pressed(Key::Up) {
                self.step_selection(-1);
            } else if ui.key_pressed(Key::Home) {
                self.select_edge(true);
            } else if ui.key_pressed(Key::End) {
                self.select_edge(false);
            } else if ui.key_pressed(Key::Enter) {
                if let Some(id) = self.selected {
                    if let Some(msg) = self.message_by_id(id)
                        && (msg.flags.draft
                            || self
                                .folder_by_id(msg.folder_id)
                                .is_some_and(|f| f.role == FolderRole::Drafts))
                        && let Ok(Some(saved)) = self.store.load_draft(id)
                    {
                        self.open_compose(ui, ComposeState::from_saved_draft(saved));
                    }
                } else {
                    self.select_edge(true);
                }
            }
        }

        let mut list_resp = None;
        let mut pending_row_action: Option<(MessageId, RowAction)> = None;
        let mut clear_filter = false;
        let mut clear_search = false;
        let mut toggle_selection_mode = false;
        let mut toggle_thread_view = false;
        let mut trigger_mark_all_seen = false;
        let mut clicked_modifiers = (false, false);

        ui.column().fill().children(|ui| {
            ui.row()
                .w_fill()
                .h(PANE_HEADER_H)
                .pl(16)
                .pr(8)
                .gap(4)
                .items_center()
                .children(|ui| {
                    ui.column().w_fill().gap(1).children(|ui| {
                        ui.text(&title).text_size(16).font_semibold().truncate();
                        ui.text(&subtitle).text_sm().muted().truncate();
                    });
                    if has_accounts {
                        if !is_searching
                            && unread > 0
                            && motion::animated_action(
                                ui,
                                "list-hdr-mark-all-seen",
                                false,
                                reduced,
                                |ui| {
                                    ui.button("全部标为已读")
                                        .icon(IconName::Check)
                                        .small()
                                        .ghost()
                                        .icon_only()
                                        .tooltip("全部标为已读")
                                        .response()
                                },
                            )
                            .clicked()
                        {
                            trigger_mark_all_seen = true;
                        }
                        let multi_active = self.selection_mode || !self.selected_ids.is_empty();
                        if motion::animated_action(
                            ui,
                            "list-hdr-multi-select",
                            multi_active,
                            reduced,
                            |ui| {
                                ui.button("批量选择")
                                    .icon(IconName::SquareCheck)
                                    .small()
                                    .ghost()
                                    .icon_only()
                                    .tooltip(if multi_active {
                                        "退出多选"
                                    } else {
                                        "多选"
                                    })
                                    .response()
                            },
                        )
                        .clicked()
                        {
                            toggle_selection_mode = true;
                        }
                        let thread_active = self.settings.thread_view;
                        if motion::animated_action(
                            ui,
                            "list-hdr-thread-view",
                            thread_active,
                            reduced,
                            |ui| {
                                ui.button("会话视图")
                                    .icon(IconName::MessageSquare)
                                    .small()
                                    .ghost()
                                    .icon_only()
                                    .tooltip(if thread_active {
                                        "切换平铺列表"
                                    } else {
                                        "切换会话视图"
                                    })
                                    .response()
                            },
                        )
                        .clicked()
                        {
                            toggle_thread_view = true;
                        }
                    }
                    ui.button(if syncing { "同步中…" } else { "收取" })
                        .icon(IconName::Refresh)
                        .small()
                        .ghost()
                        .icon_only()
                        .loading(syncing)
                        .action(Command::Fetch)
                        .disabled(!has_accounts)
                        .tooltip(if syncing {
                            "正在同步…"
                        } else {
                            "收取 (F5)"
                        });
                });
            ui.separator();
            self.search_bar(ui);
            self.search_chips_bar(ui);
            self.filter_bar(ui);
            self.batch_action_bar(ui);
            // 仅在筛选条件变更时对非空列表整体做 160ms 柔和淡入（起始 0.50、零位移），
            // 在空列表判断之前驱动，确保“空结果 → 切回有结果”也能衔接。
            let filter_fade = motion::fade_on_change(
                ui,
                "list-filter-content",
                self.list_filter,
                0.50,
                motion::fast(),
                reduced,
            );
            // 若 search_bar / search_chips_bar / filter_bar 本帧改过列表或筛选，缓存会自动更新，
            // 未改动时为 O(1) 命中，不重复遍历与分配。
            self.ensure_parsed_query_cache();
            self.ensure_list_entries_cache();
            let show_location = self.search_all_folders && !self.query.trim().is_empty();
            self.ensure_folder_lookup_cache();
            self.ensure_location_badge_cache(show_location);
            let compact_list = self.settings.compact_list;
            if self.list_entries_cache.entries.is_empty() {
                let p = motion::enter_on_change(
                    ui,
                    "list-empty",
                    (
                        self.folder,
                        self.query.trim().is_empty(),
                        self.list_filter,
                        self.searching_local,
                    ),
                    0.0,
                    motion::fast(),
                    reduced,
                );
                let dy = motion::settle_offset(4.0, p, reduced);
                ui.column()
                    .fill()
                    .center()
                    .gap(8)
                    .opacity(p)
                    .offset(0.0, dy)
                    .children(|ui| {
                        let current_syncing = match &current_account_state {
                            Some(AccountSyncState::Syncing(stage)) => Some(stage.clone()),
                            _ => None,
                        };
                        if self.searching_local && !self.query.trim().is_empty() {
                            ui.spinner();
                            ui.text("正在搜索本地邮件…").text_sm().muted();
                        } else if let Some(stage) = current_syncing
                            && self.query.trim().is_empty()
                            && self.list_filter == ListFilter::All
                        {
                            ui.spinner();
                            ui.text(stage).text_sm().muted();
                        } else if self.list_filter != ListFilter::All && !self.list.is_empty() {
                            ui.empty(format!("没有「{}」邮件", self.list_filter.label()))
                                .icon(IconName::Filter)
                                .children(|ui| {
                                    if motion::animated_action(
                                        ui,
                                        "list-empty-clear-filter",
                                        false,
                                        reduced,
                                        |ui| ui.button("显示全部").small().outline().response(),
                                    )
                                    .clicked()
                                    {
                                        clear_filter = true;
                                    }
                                });
                        } else if self.query.trim().is_empty()
                            && let Some(AccountSyncState::AuthFailed(msg)) = &current_account_state
                        {
                            let relay = current_account
                                .as_ref()
                                .is_some_and(|a| !a.source.is_direct());
                            ui.empty(if relay {
                                "需要重新配对邮件服务器"
                            } else {
                                "登录凭据已失效"
                            })
                            .icon(IconName::Warning)
                            .description(msg)
                            .children(|ui| {
                                if let Some(acc) = &current_account
                                    && motion::animated_action(
                                        ui,
                                        ("list-empty-reauth", acc.id),
                                        false,
                                        reduced,
                                        |ui| {
                                            ui.button(crate::relay_ui::reauth_label(
                                                !acc.source.is_direct(),
                                            ))
                                            .icon(IconName::Key)
                                            .small()
                                            .primary()
                                            .response()
                                        },
                                    )
                                    .clicked()
                                {
                                    trigger_reauth_account = Some(acc.clone());
                                }
                            });
                        } else if self.query.trim().is_empty()
                            && let Some(AccountSyncState::Error(msg)) = &current_account_state
                        {
                            ui.empty("暂时无法连接服务器")
                                .icon(IconName::Warning)
                                .description(msg)
                                .children(|ui| {
                                    if let Some(acc) = &current_account
                                        && motion::animated_action(
                                            ui,
                                            ("list-empty-retry", acc.id),
                                            false,
                                            reduced,
                                            |ui| {
                                                ui.button("重试连接")
                                                    .icon(IconName::Refresh)
                                                    .small()
                                                    .outline()
                                                    .response()
                                            },
                                        )
                                        .clicked()
                                    {
                                        trigger_retry_account = Some(acc.id);
                                    }
                                });
                        } else if self.query.trim().is_empty() {
                            ui.empty("这个文件夹是空的").icon(IconName::Inbox);
                        } else if let Some(warn) = self.parsed_query_cache.parsed.warnings.first() {
                            ui.empty("搜索条件格式有误")
                                .icon(IconName::Warning)
                                .description(warn)
                                .children(|ui| {
                                    if motion::animated_action(
                                        ui,
                                        "list-empty-clear-warn",
                                        false,
                                        reduced,
                                        |ui| ui.button("清除搜索").small().outline().response(),
                                    )
                                    .clicked()
                                    {
                                        clear_search = true;
                                    }
                                });
                        } else {
                            let hint = if self.search_all_folders {
                                "换个关键词或放宽筛选条件试试"
                            } else {
                                "换个关键词、调整筛选条件，或切换到全库搜索"
                            };
                            ui.empty("没有匹配的邮件")
                                .icon(IconName::Search)
                                .description(hint)
                                .children(|ui| {
                                    ui.row().gap(8).items_center().children(|ui| {
                                        if self.parsed_query_cache.parsed.has_structured_filters()
                                            && ui.button("清除搜索条件").small().outline().clicked()
                                        {
                                            clear_search = true;
                                        }
                                        if can_remote_search
                                            && let Some(f) = &current_folder_meta
                                            && ui
                                                .button(if self.searching_remote {
                                                    "正在服务端搜索…"
                                                } else {
                                                    "在服务器搜索"
                                                })
                                                .icon(IconName::Search)
                                                .small()
                                                .outline()
                                                .loading(self.searching_remote)
                                                .disabled(self.searching_remote)
                                                .clicked()
                                        {
                                            trigger_remote_search = Some((
                                                f.account_id,
                                                f.id,
                                                self.query.trim().to_owned(),
                                            ));
                                        }
                                    });
                                });
                        }
                    });
                return;
            }
            // 列表非空但当前账户同步失败 / 认证失效时，在列表顶部展示醒目但不遮挡内容的提示条。
            if let Some(state) = &current_account_state
                && matches!(
                    state,
                    AccountSyncState::AuthFailed(_) | AccountSyncState::Error(_)
                )
            {
                let (is_auth, msg) = match state {
                    AccountSyncState::AuthFailed(m) => (true, m.as_str()),
                    AccountSyncState::Error(m) => (false, m.as_str()),
                    _ => unreachable!(),
                };
                let banner_p = motion::enter_on_change(
                    ui,
                    "list-sync-alert-banner",
                    (current_account.as_ref().map(|a| a.id), is_auth),
                    0.0,
                    motion::fast(),
                    reduced,
                );
                let banner_dy = motion::settle_offset(4.0, banner_p, reduced);
                let t = ui.theme();
                let (tone, bg, border) = if is_auth {
                    (t.warning, t.warning.alpha(0.12), t.warning.alpha(0.32))
                } else {
                    (t.danger, t.danger.alpha(0.10), t.danger.alpha(0.28))
                };
                let relay = current_account
                    .as_ref()
                    .is_some_and(|a| !a.source.is_direct());
                let title = match (is_auth, relay) {
                    (true, true) => "需要重新配对邮件服务器",
                    (true, false) => "登录凭据已失效",
                    (false, _) => "同步失败",
                };
                ui.row()
                    .w_fill()
                    .px(12)
                    .pb(6)
                    .opacity(banner_p)
                    .offset(0.0, banner_dy)
                    .children(|ui| {
                        ui.column()
                            .w_fill()
                            .px(10)
                            .py(7)
                            .gap(4)
                            .rounded_md()
                            .bg(bg)
                            .border(1, border)
                            .children(|ui| {
                                ui.row().w_fill().gap(6).items_center().children(|ui| {
                                    ui.icon(IconName::Warning).size(14).text_color(tone);
                                    ui.text(title).text_size(12).font_medium().text_color(tone);
                                    ui.spacer();
                                    if is_auth {
                                        if let Some(acc) = &current_account
                                            && motion::animated_action(
                                                ui,
                                                ("list-banner-reauth", acc.id),
                                                false,
                                                reduced,
                                                |ui| {
                                                    ui.button(crate::relay_ui::reauth_label(relay))
                                                        .small()
                                                        .outline()
                                                        .response()
                                                },
                                            )
                                            .clicked()
                                        {
                                            trigger_reauth_account = Some(acc.clone());
                                        }
                                    } else if let Some(acc) = &current_account
                                        && motion::animated_action(
                                            ui,
                                            ("list-banner-retry", acc.id),
                                            false,
                                            reduced,
                                            |ui| {
                                                ui.button("重试")
                                                    .icon(IconName::Refresh)
                                                    .small()
                                                    .outline()
                                                    .response()
                                            },
                                        )
                                        .clicked()
                                    {
                                        trigger_retry_account = Some(acc.id);
                                    }
                                });
                                ui.text(msg)
                                    .text_size(12)
                                    .text_color(tone)
                                    .w_fill()
                                    .selectable();
                                if relay && crate::relay_ui::is_remote_mailbox_auth_error(msg) {
                                    ui.text(crate::relay_ui::REMOTE_AUTH_HINT)
                                        .text_size(12)
                                        .muted()
                                        .w_fill();
                                }
                            });
                    });
            }
            let list = &self.list;
            let entries = &self.list_entries_cache.entries;
            let thread_counts = &self.list_entries_cache.thread_counts;
            let date_labels = &self.list_entries_cache.date_labels;
            let highlights = &self.parsed_query_cache.highlights;
            let snippets = &self.search_snippets;
            let selected = self.selected;
            let multi_mode = self.selection_mode || !self.selected_ids.is_empty();
            let selected_ids = &self.selected_ids;
            let row_h = if compact_list {
                MESSAGE_ROW_COMPACT_H
            } else {
                MESSAGE_ROW_H
            };
            let folder_roles = &self.folder_lookup_cache.roles;
            let account_folders = &self.folder_lookup_cache.account_folders;
            let locations = &self.location_badge_cache.badges;
            let list_theme = ui.theme();
            let is_dragging = ui.is_dragging();
            let prev_origin = ui.local("msg-list-origin", Rect::default);
            let prev_hov = ui.local("msg-list-hov", || None::<(MessageId, Rect)>);
            let prev_visible_rects =
                ui.local("msg-list-visible-rects", Vec::<(MessageId, Rect)>::new);

            let hover_shuttle_ready = !reduced && !is_dragging && prev_origin.w > 0.0;
            let sel_shuttle_target = (!reduced && !multi_mode && prev_origin.w > 0.0)
                .then(|| {
                    selected.and_then(|sid| {
                        prev_visible_rects
                            .iter()
                            .find(|(id, r)| *id == sid && r.w > 0.0 && r.h > 0.0)
                            .map(|(_, r)| (sid, *r))
                    })
                })
                .flatten();
            let sel_shuttle_active = sel_shuttle_target.is_some();

            let mut hovered_now: Option<(MessageId, Rect)> = None;
            let mut visible_rects_now: Vec<(MessageId, Rect)> = Vec::new();
            #[cfg(test)]
            let mut test_hover_t_now: HashMap<MessageId, f32> = HashMap::new();
            #[cfg(test)]
            let mut test_shuttle_now: Option<(Rect, f32)> = None;

            // 高频邮件列表绝不做逐行 stagger 入场；行内状态切换 + 悬停/选中竖向穿梭走 110~170ms 可中断过渡。
            let (resp, stack_resp) = ui
                .stack()
                .fill()
                .overflow_hidden()
                .opacity(filter_fade)
                .children_with_response(|ui| {
                    // 底层 0：收件箱鼠标悬停竖向穿梭卡片（扫过相邻 A→B→C→D 时丝滑跟随，移出列表后原地柔和淡出）。
                    ui.key("list-hov-shuttle", |ui| {
                        if hover_shuttle_ready {
                            let hov_alpha =
                                motion::hover_fade(ui, "msg-list-hov-a", prev_hov.is_some());
                            let last_hov = ui.local_mut(
                                "msg-list-hov-last",
                                || None::<(MessageId, Rect)>,
                                |slot| {
                                    if let Some(cur) = prev_hov {
                                        *slot = Some(cur);
                                    } else if hov_alpha <= 0.01 {
                                        *slot = None;
                                    } else if let Some((lid, _)) = *slot
                                        && let Some((_, fresh)) =
                                            prev_visible_rects.iter().find(|(id, _)| *id == lid)
                                    {
                                        *slot = Some((lid, *fresh));
                                    }
                                    *slot
                                },
                            );
                            if hov_alpha > 0.01
                                && let Some((hid, raw_rect)) = last_hov
                                && raw_rect.w > 12.0
                                && raw_rect.h > 4.0
                            {
                                let card = Rect::new(
                                    raw_rect.x - prev_origin.x + 6.0,
                                    raw_rect.y - prev_origin.y + 2.0,
                                    (raw_rect.w - 12.0).max(0.0),
                                    (raw_rect.h - 4.0).max(0.0),
                                );
                                let pill = motion::glide_rect(
                                    ui,
                                    "msg-list-hov-track",
                                    hid,
                                    card,
                                    motion::hover_glide(),
                                    reduced,
                                );
                                #[cfg(test)]
                                {
                                    test_shuttle_now = Some((pill, hov_alpha));
                                }
                                let border_alpha =
                                    (if list_theme.is_dark() { 0.50 } else { 0.65 }) * hov_alpha;
                                ui.row()
                                    .absolute()
                                    .left(pill.x)
                                    .top(pill.y)
                                    .w(pill.w)
                                    .h(pill.h)
                                    .rounded(8)
                                    .bg(list_theme.muted.alpha(hov_alpha))
                                    .border(1, list_theme.border.alpha(border_alpha))
                                    .children(|_| {});
                            } else if prev_hov.is_none() {
                                motion::reset_rect_track::<MessageId>(ui, "msg-list-hov-track");
                            }
                        } else {
                            ui.local_mut(
                                "msg-list-hov-last",
                                || None::<(MessageId, Rect)>,
                                |s| *s = None,
                            );
                            motion::reset_rect_track::<MessageId>(ui, "msg-list-hov-track");
                        }
                    });

                    // 底层 1：单选状态竖向穿梭卡片 + 左侧 3px 强调竖条（非多选模式下切邮件平滑穿梭）。
                    ui.key("list-sel-shuttle", |ui| {
                        if let Some((sid, raw_rect)) = sel_shuttle_target {
                            let card = Rect::new(
                                raw_rect.x - prev_origin.x + 6.0,
                                raw_rect.y - prev_origin.y + 2.0,
                                (raw_rect.w - 12.0).max(0.0),
                                (raw_rect.h - 4.0).max(0.0),
                            );
                            let sel_pill = motion::glide_rect(
                                ui,
                                "msg-list-sel-track",
                                sid,
                                card,
                                motion::hover_glide(),
                                reduced,
                            );
                            let is_sel_hov = prev_hov.is_some_and(|(hid, _)| hid == sid);
                            let sel_hov = motion::hover_fade(ui, "msg-list-sel-hov", is_sel_hov);
                            let accent_mix = (if list_theme.is_dark() { 0.20 } else { 0.10 })
                                + sel_hov * if list_theme.is_dark() { 0.06 } else { 0.04 };
                            let sel_bg = list_theme.background.mix(list_theme.accent, accent_mix);
                            let sel_border = list_theme.accent.alpha(
                                (if list_theme.is_dark() { 0.28 } else { 0.18 }) + sel_hov * 0.12,
                            );
                            let bar_h = if compact_list { 28.0 } else { 44.0 };
                            ui.row()
                                .absolute()
                                .left(sel_pill.x)
                                .top(sel_pill.y)
                                .w(sel_pill.w)
                                .h(sel_pill.h)
                                .pl(4)
                                .items_center()
                                .rounded(8)
                                .bg(sel_bg)
                                .border(1, sel_border)
                                .children(|ui| {
                                    ui.row()
                                        .w(3)
                                        .h(bar_h)
                                        .rounded(1.5)
                                        .bg(list_theme.accent)
                                        .children(|_| {});
                                });
                        } else {
                            motion::reset_rect_track::<MessageId>(ui, "msg-list-sel-track");
                        }
                    });

                    ui.key("list-rows", |ui| {
                        let mut list_widget =
                            ui.list(entries.len()).estimated_row_height(row_h).fill();
                        if !reduced {
                            list_widget = list_widget.scroll_smooth();
                        }
                        list_widget
                            .row_key(|i| match entries[i] {
                                ListRowItem::Group(label) => (0u8, label, 0i64),
                                ListRowItem::Message(idx) => (1u8, "", list[idx].id),
                            })
                            .show(|ui, i| match entries[i] {
                                ListRowItem::Group(label) => {
                                    let line = ui.theme().border.alpha(0.45);
                                    ui.row()
                                        .w_fill()
                                        .h(LIST_GROUP_HEADER_H)
                                        .px(14)
                                        .pt(6)
                                        .pb(2)
                                        .gap(8)
                                        .items_center()
                                        .children(|ui| {
                                            ui.text(label).text_size(11).font_semibold().muted();
                                            ui.row().w_fill().h(1).bg(line).children(|_| {});
                                        });
                                }
                                ListRowItem::Message(idx) => {
                                    let m = &list[idx];
                                    let role = folder_roles.get(&m.folder_id).copied();
                                    let loc = locations
                                        .get(idx)
                                        .and_then(Option::as_ref)
                                        .map(|(s, c)| (s.as_str(), *c));
                                    let date_label = date_labels
                                        .get(idx)
                                        .map(String::as_str)
                                        .unwrap_or_default();
                                    let thread_count =
                                        thread_counts.get(&m.id).copied().unwrap_or(1);
                                    let checked = selected_ids.contains(&m.id);
                                    let mut quick_action = None;
                                    #[cfg(test)]
                                    let mut row_hov_val = 0.0f32;
                                    let row = MessageRow {
                                        message: m,
                                        date_label,
                                        folder_role: role,
                                        location_badge: loc,
                                        selected: selected == Some(m.id),
                                        multi_mode,
                                        checked,
                                        thread_count,
                                        compact: compact_list,
                                        reduced_motion: reduced,
                                        hover_shuttle_active: hover_shuttle_ready,
                                        sel_shuttle_active,
                                        quick_action: &mut quick_action,
                                        #[cfg(test)]
                                        out_hover_t: &mut row_hov_val,
                                        highlights,
                                        snippet: snippets.get(&m.id).map(String::as_str),
                                    };
                                    let row = ui
                                        .add(row)
                                        .aria_role(Role::ListBoxOption)
                                        .aria_label(row_label(m, role, date_label))
                                        .response();
                                    let r = row.rect();
                                    if r.w > 0.0 && r.h > 0.0 {
                                        visible_rects_now.push((m.id, r));
                                        if row.hovered() && !is_dragging {
                                            hovered_now = Some((m.id, r));
                                        }
                                    }
                                    #[cfg(test)]
                                    {
                                        test_hover_t_now.insert(m.id, row_hov_val);
                                    }
                                    let drag_acc = m.account_id;
                                    let drag_folder = m.folder_id;
                                    let drag_id = m.id;
                                    let _ = ui.drag_source(&row, || {
                                        let ids = if selected_ids.contains(&drag_id) {
                                            list.iter()
                                                .filter(|item| {
                                                    item.account_id == drag_acc
                                                        && selected_ids.contains(&item.id)
                                                })
                                                .map(|item| item.id)
                                                .collect()
                                        } else {
                                            vec![drag_id]
                                        };
                                        DraggedMessages {
                                            account_id: drag_acc,
                                            from_folder: drag_folder,
                                            ids,
                                        }
                                    });
                                    let is_draft =
                                        m.flags.draft || role == Some(FolderRole::Drafts);
                                    let is_trash = role == Some(FolderRole::Trash);
                                    let targets = account_folders.get(&m.account_id);
                                    let has_archive = targets.is_some_and(|fs| {
                                        fs.iter().any(|(fid, _, _, r)| {
                                            *r == FolderRole::Archive && *fid != m.folder_id
                                        })
                                    });
                                    ui.context_menu(&row).children(|ui| {
                                        if is_draft {
                                            if ui
                                                .menu_item("继续编辑草稿")
                                                .icon(IconName::Edit)
                                                .clicked()
                                            {
                                                pending_row_action =
                                                    Some((m.id, RowAction::EditDraft));
                                            }
                                            if ui
                                                .menu_item("丢弃草稿")
                                                .icon(IconName::Trash)
                                                .danger()
                                                .clicked()
                                            {
                                                pending_row_action =
                                                    Some((m.id, RowAction::DiscardDraft));
                                            }
                                        } else {
                                            if ui
                                                .menu_item("回复")
                                                .icon(IconName::Rollback)
                                                .clicked()
                                            {
                                                pending_row_action = Some((m.id, RowAction::Reply));
                                            }
                                            if ui
                                                .menu_item("全部回复")
                                                .icon(IconName::Users)
                                                .clicked()
                                            {
                                                pending_row_action =
                                                    Some((m.id, RowAction::ReplyAll));
                                            }
                                            if ui
                                                .menu_item("转发")
                                                .icon(IconName::ArrowUpRight)
                                                .clicked()
                                            {
                                                pending_row_action =
                                                    Some((m.id, RowAction::Forward));
                                            }
                                            if role == Some(FolderRole::Sent)
                                                && ui
                                                    .menu_item("复制到写信")
                                                    .icon(IconName::Copy)
                                                    .clicked()
                                            {
                                                pending_row_action =
                                                    Some((m.id, RowAction::CopyToCompose));
                                            }
                                        }
                                        ui.menu_separator();
                                        let seen_label = if m.flags.seen {
                                            "标为未读"
                                        } else {
                                            "标为已读"
                                        };
                                        if ui.menu_item(seen_label).icon(IconName::Mail).clicked() {
                                            pending_row_action =
                                                Some((m.id, RowAction::ToggleSeen));
                                        }
                                        let star_label = if m.flags.flagged {
                                            "取消星标"
                                        } else {
                                            "加星标"
                                        };
                                        if ui.menu_item(star_label).icon(IconName::Star).clicked() {
                                            pending_row_action =
                                                Some((m.id, RowAction::ToggleFlag));
                                        }
                                        if has_archive
                                            && ui
                                                .menu_item("归档")
                                                .icon(IconName::Archive)
                                                .clicked()
                                        {
                                            pending_row_action = Some((m.id, RowAction::Archive));
                                        }
                                        if let Some(fs) = targets {
                                            let move_list: Vec<_> = fs
                                                .iter()
                                                .filter(|(fid, _, _, _)| *fid != m.folder_id)
                                                .collect();
                                            if !move_list.is_empty() {
                                                ui.submenu("移动到")
                                                    .icon(IconName::FolderOpen)
                                                    .children(|ui| {
                                                        for (fid, name, icon, _) in move_list {
                                                            if ui
                                                                .menu_item(name)
                                                                .icon(*icon)
                                                                .clicked()
                                                            {
                                                                pending_row_action = Some((
                                                                    m.id,
                                                                    RowAction::MoveTo(*fid),
                                                                ));
                                                            }
                                                        }
                                                    });
                                            }
                                        }
                                        ui.menu_separator();
                                        let del_label = if is_trash {
                                            "永久删除…"
                                        } else {
                                            "删除"
                                        };
                                        if ui
                                            .menu_item(del_label)
                                            .icon(IconName::Trash)
                                            .danger()
                                            .clicked()
                                        {
                                            pending_row_action = Some((m.id, RowAction::Delete));
                                        }
                                    });
                                    if let Some(act) = quick_action {
                                        pending_row_action = Some((m.id, act));
                                    } else if row.clicked() {
                                        clicked = Some(m.id);
                                        clicked_modifiers = (ui.input().command, ui.input().shift);
                                    }
                                }
                            })
                    })
                });

            let origin_now = stack_resp.rect();
            let hov_changed = hovered_now.map(|(id, _)| id) != prev_hov.map(|(id, _)| id);
            let need_sel_init = !reduced
                && !multi_mode
                && !sel_shuttle_active
                && origin_now.w > 0.0
                && selected.is_some_and(|sid| {
                    visible_rects_now
                        .iter()
                        .any(|(id, r)| *id == sid && r.w > 0.0)
                });
            let first_origin = prev_origin.w <= 0.0 && origin_now.w > 0.0 && hovered_now.is_some();
            ui.local_mut("msg-list-origin", Rect::default, |v| *v = origin_now);
            ui.local_mut(
                "msg-list-hov",
                || None::<(MessageId, Rect)>,
                |v| *v = hovered_now,
            );
            #[cfg(test)]
            {
                self.list_row_rects = visible_rects_now.iter().copied().collect();
                self.list_hover_t = test_hover_t_now;
                self.list_hover_shuttle_rect = test_shuttle_now;
            }
            ui.local_mut(
                "msg-list-visible-rects",
                Vec::<(MessageId, Rect)>::new,
                |v| *v = visible_rects_now,
            );
            if hov_changed || need_sel_init || first_origin {
                ui.request_repaint();
            }
            list_resp = Some(resp);
            if can_remote_search && let Some(f) = &current_folder_meta {
                ui.separator();
                ui.row().w_fill().px(12).py(6).center().children(|ui| {
                    if ui
                        .button(if self.searching_remote {
                            "正在服务器搜索…"
                        } else {
                            "在服务器搜索更多匹配邮件"
                        })
                        .icon(IconName::Search)
                        .small()
                        .ghost()
                        .loading(self.searching_remote)
                        .disabled(self.searching_remote)
                        .clicked()
                    {
                        trigger_remote_search =
                            Some((f.account_id, f.id, self.query.trim().to_owned()));
                    }
                });
            } else if self.list_has_more_local && self.query.trim().is_empty() {
                ui.separator();
                let more_label = format!("显示更多本地邮件（已显示 {} 封）", self.list.len());
                ui.row().w_fill().px(12).py(6).center().children(|ui| {
                    if motion::animated_action(ui, "list-load-more-local", false, reduced, |ui| {
                        ui.button(&more_label)
                            .icon(IconName::ChevronDown)
                            .small()
                            .ghost()
                            .response()
                    })
                    .clicked()
                    {
                        trigger_load_more_local = true;
                    }
                });
            } else if can_load_older && let Some(f) = &current_folder_meta {
                let loading = self.loading_older.contains(&f.id);
                ui.separator();
                ui.row().w_fill().px(12).py(6).center().children(|ui| {
                    if ui
                        .button(if loading {
                            "正在加载更早邮件…"
                        } else {
                            "加载更早邮件"
                        })
                        .icon(IconName::Download)
                        .small()
                        .ghost()
                        .loading(loading)
                        .disabled(loading)
                        .clicked()
                    {
                        trigger_load_older = Some((f.account_id, f.id));
                    }
                });
            }
        });
        if let Some(dragged) = ui.drag_payload::<DraggedMessages>().cloned() {
            ui.set_cursor(CursorIcon::Grabbing);
            let count = dragged.ids.len();
            let first_msg = dragged
                .ids
                .first()
                .and_then(|id| self.list.iter().find(|m| m.id == *id));
            let subject = first_msg
                .map(|m| {
                    if m.subject.trim().is_empty() {
                        "（无主题）".to_owned()
                    } else {
                        m.subject.clone()
                    }
                })
                .unwrap_or_else(|| format!("{count} 封邮件"));
            let sender = first_msg
                .and_then(|m| m.from.as_ref())
                .map(|a| a.short().to_owned());
            let key = dragged.ids.first().copied().unwrap_or(0);
            let enter = motion::enter_on_change(
                ui,
                ("drag-msg-preview", key, count),
                (key, count),
                0.0,
                motion::fast(),
                self.reduced_motion,
            );
            let lift_dy = motion::settle_offset(4.0, enter, self.reduced_motion);
            ui.drag_preview(|ui| {
                let t = ui.theme();
                ui.row()
                    .max_w(260)
                    .px(8)
                    .py(6)
                    .gap(8)
                    .items_center()
                    .opacity(0.65 + 0.35 * enter)
                    .offset(0.0, lift_dy)
                    .children(|ui| {
                        ui.icon(IconName::Mail).size(15).text_color(t.accent);
                        if count > 1 {
                            ui.text(format!("移动 {count} 封邮件"))
                                .text_sm()
                                .font_semibold();
                            ui.row()
                                .px(6)
                                .py(1)
                                .rounded_full()
                                .bg(t.accent.alpha(if t.is_dark() { 0.24 } else { 0.14 }))
                                .children(|ui| {
                                    ui.text(count)
                                        .text_size(11)
                                        .font_semibold()
                                        .tabular_nums(true)
                                        .text_color(t.accent);
                                });
                        } else {
                            ui.column().gap(1).children(|ui| {
                                ui.text(&subject).text_sm().font_semibold().truncate();
                                if let Some(who) = &sender {
                                    ui.text(who).text_size(11).muted().truncate();
                                }
                            });
                        }
                    });
            });
        }
        if trigger_mark_all_seen && let Some(fid) = self.folder {
            self.mark_folder_all_seen_with_feedback(ui, fid);
        }
        if toggle_selection_mode {
            if self.selection_mode || !self.selected_ids.is_empty() {
                self.clear_multi_selection();
            } else {
                self.selection_mode = true;
            }
        }
        if toggle_thread_view {
            self.settings.thread_view = !self.settings.thread_view;
            let _ = self.store.save_settings(&self.settings);
            ui.toast(if self.settings.thread_view {
                "已开启会话聚合视图"
            } else {
                "已切换为平铺邮件列表"
            });
        }
        if clear_filter {
            self.list_filter = ListFilter::All;
        }
        if let Some(acc) = trigger_reauth_account {
            self.open_reauth_for_account(ui, acc);
        }
        if let Some(acc_id) = trigger_retry_account {
            self.ensure_sync_engine();
            if let Some(engine) = &self.sync_engine {
                engine.sync_now(Some(acc_id));
            }
        }
        if trigger_load_more_local {
            self.list_page_limit = self.list_page_limit.saturating_add(DEFAULT_LIST_PAGE_LIMIT);
            self.reload_list();
        }
        if clear_search {
            self.query.clear();
            self.search_dirty_at = None;
            self.search_all_folders = false;
            self.search_filter_form.clear();
            self.search_filter_error = None;
            self.remote_search_hits = None;
            self.reload_list_preserving_selection();
        }
        if let Some((id, act)) = pending_row_action {
            self.apply_row_action(ui, id, act);
        } else if let Some(id) = clicked {
            ui.clear_focus();
            let (cmd_held, shift_held) = clicked_modifiers;
            if shift_held {
                self.select_range_to(id);
            } else if cmd_held || self.selection_mode {
                self.toggle_message_in_selection(id);
            } else {
                self.selection_anchor = Some(id);
                self.select_message(id);
            }
        }
        if self.pending_scroll_to_selected {
            self.pending_scroll_to_selected = false;
            if let (Some(resp), Some(sel_id)) = (list_resp, self.selected)
                && let Some(row_idx) = self.list_entries_cache.entries.iter().position(
                    |e| matches!(*e, ListRowItem::Message(idx) if self.list[idx].id == sel_id),
                )
            {
                ui.scroll_to_row(&resp, row_idx);
            }
        }
        if let Some((acc_id, fid)) = trigger_load_older {
            self.loading_older.insert(fid);
            self.ensure_sync_engine();
            if let Some(engine) = &self.sync_engine {
                engine.load_older(acc_id, fid, 100);
            }
        }
        if let Some((acc_id, fid, q)) = trigger_remote_search {
            self.searching_remote = true;
            self.ensure_sync_engine();
            if let Some(engine) = &self.sync_engine {
                engine.search_remote(acc_id, fid, q);
            }
        }
    }

    /// 多选模式批量操作条：柔和入场，所有操作按钮均使用 `motion::animated_action`。
    pub(super) fn batch_action_bar(&mut self, ui: &mut Ui<'_>) {
        let active = self.selection_mode || !self.selected_ids.is_empty();
        if !active {
            return;
        }
        let reduced = self.reduced_motion;
        let p = motion::enter_on_change(ui, "list-batch-bar", active, 0.0, motion::fast(), reduced);
        let dy = motion::settle_offset(4.0, p, reduced);
        let count = self.selected_ids.len();
        let visible = self.visible_message_ids();
        let all_selected =
            !visible.is_empty() && visible.iter().all(|id| self.selected_ids.contains(id));

        // 判断选中邮件所属的单一账户（便于展示「移动到…」下拉目标文件夹与归档按钮）。
        let mut common_account: Option<AccountId> = None;
        let mut same_account = true;
        let mut any_unseen = false;
        let mut any_unflagged = false;
        for &id in &self.selected_ids {
            if let Some(m) = self.message_by_id(id) {
                if !m.flags.seen {
                    any_unseen = true;
                }
                if !m.flags.flagged {
                    any_unflagged = true;
                }
                match common_account {
                    None => common_account = Some(m.account_id),
                    Some(a) if a != m.account_id => same_account = false,
                    _ => {}
                }
            }
        }
        let move_targets: Vec<(FolderId, String, IconName)> = if same_account {
            common_account
                .map(|acc_id| {
                    self.folders_of(acc_id)
                        .into_iter()
                        .filter(|f| f.selectable && Some(f.id) != self.folder)
                        .map(|f| (f.id, f.display_name().to_owned(), folder_icon(f)))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let has_archive = common_account
            .and_then(|acc_id| self.archive_folder_for(acc_id))
            .is_some_and(|fid| Some(fid) != self.folder);

        let mut do_select_all = false;
        let mut do_exit = false;
        let mut do_seen: Option<bool> = None;
        let mut do_flag: Option<bool> = None;
        let mut do_archive = false;
        let mut do_move: Option<FolderId> = None;
        let mut do_delete = false;

        let t = ui.theme();
        let bar_bg = t
            .background
            .mix(t.accent, if t.is_dark() { 0.16 } else { 0.08 });
        let mut compact_th = t;
        compact_th.control_height_sm = 24.0;

        ui.with_theme(compact_th, |ui| {
            ui.row()
                .w_fill()
                .px(12)
                .pb(6)
                .opacity(p)
                .offset(0.0, dy)
                .children(|ui| {
                    ui.column()
                        .w_fill()
                        .px(8)
                        .py(6)
                        .gap(6)
                        .rounded_md()
                        .bg(bar_bg)
                        .border(1, t.accent.alpha(0.28))
                        .children(|ui| {
                            ui.row().w_fill().gap(4).items_center().children(|ui| {
                                ui.icon(IconName::SquareCheck).size(13).text_color(t.accent);
                                let title = if count == 0 {
                                    "点击邮件行勾选".to_owned()
                                } else {
                                    format!("已选 {count} 封")
                                };
                                ui.text(title)
                                    .text_size(12)
                                    .font_semibold()
                                    .text_color(t.accent);
                                ui.spacer();
                                if motion::animated_action(
                                    ui,
                                    "batch-select-all",
                                    all_selected,
                                    reduced,
                                    |ui| {
                                        ui.button(if all_selected {
                                            "取消全选"
                                        } else {
                                            "全选"
                                        })
                                        .small()
                                        .ghost()
                                        .disabled(visible.is_empty())
                                        .response()
                                    },
                                )
                                .clicked()
                                {
                                    do_select_all = true;
                                }
                                if motion::animated_action(ui, "batch-exit", false, reduced, |ui| {
                                    ui.button("完成").small().ghost().response()
                                })
                                .clicked()
                                {
                                    do_exit = true;
                                }
                            });
                            if count > 0 {
                                ui.flow().w_fill().gap(4).items_center().children(|ui| {
                                    if motion::animated_action(
                                        ui,
                                        "batch-seen",
                                        false,
                                        reduced,
                                        |ui| {
                                            ui.button(if any_unseen { "已读" } else { "未读" })
                                                .icon(if any_unseen {
                                                    IconName::Check
                                                } else {
                                                    IconName::Mail
                                                })
                                                .small()
                                                .outline()
                                                .response()
                                        },
                                    )
                                    .clicked()
                                    {
                                        do_seen = Some(any_unseen);
                                    }
                                    if motion::animated_action(
                                        ui,
                                        "batch-flag",
                                        false,
                                        reduced,
                                        |ui| {
                                            ui.button(if any_unflagged {
                                                "加星标"
                                            } else {
                                                "取消星标"
                                            })
                                            .icon(IconName::Star)
                                            .small()
                                            .outline()
                                            .response()
                                        },
                                    )
                                    .clicked()
                                    {
                                        do_flag = Some(any_unflagged);
                                    }
                                    if has_archive
                                        && motion::animated_action(
                                            ui,
                                            "batch-archive",
                                            false,
                                            reduced,
                                            |ui| {
                                                ui.button("归档")
                                                    .icon(IconName::Archive)
                                                    .small()
                                                    .outline()
                                                    .response()
                                            },
                                        )
                                        .clicked()
                                    {
                                        do_archive = true;
                                    }
                                    if !move_targets.is_empty() {
                                        let move_btn = motion::animated_action(
                                            ui,
                                            "batch-move",
                                            false,
                                            reduced,
                                            |ui| {
                                                ui.button("移动到")
                                                    .icon(IconName::FolderOpen)
                                                    .small()
                                                    .outline()
                                                    .response()
                                            },
                                        );
                                        ui.dropdown_menu(&move_btn).children(|ui| {
                                            for (fid, name, icon) in &move_targets {
                                                if ui.menu_item(name).icon(*icon).clicked() {
                                                    do_move = Some(*fid);
                                                }
                                            }
                                        });
                                    }
                                    if motion::animated_action(
                                        ui,
                                        "batch-delete",
                                        false,
                                        reduced,
                                        |ui| {
                                            ui.button("删除")
                                                .icon(IconName::Trash)
                                                .small()
                                                .danger()
                                                .response()
                                        },
                                    )
                                    .clicked()
                                    {
                                        do_delete = true;
                                    }
                                });
                            }
                        });
                });
        });

        if do_select_all {
            self.toggle_select_all_visible();
        }
        if do_exit {
            self.clear_multi_selection();
        }
        if let Some(seen) = do_seen {
            self.batch_set_seen(ui, seen);
        }
        if let Some(flag) = do_flag {
            self.batch_set_flagged(ui, flag);
        }
        if do_archive {
            self.batch_archive(ui);
        }
        if let Some(dest) = do_move {
            let ids: Vec<MessageId> = self.selected_ids.iter().copied().collect();
            self.batch_move_to(ui, &ids, dest);
        }
        if do_delete {
            self.batch_delete(ui);
        }
    }
}

/// 邮件列表的一行。
///
/// 做成 [`Widget`](cpui::Widget) 是为了给整行无障碍角色与名称：读屏能读出整封邮件的摘要，
/// 辅助技术（以及隐藏桌面里的 UI Automation 测试）也能直接“点”它。
/// 动效：选中/悬停/按压平滑混色、左侧 3px 选中竖条展开、未读圆点与星标柔和过渡（均 ≤ 160ms，可随时中断）。
pub(super) struct MessageRow<'m> {
    message: &'m MessageSummary,
    date_label: &'m str,
    folder_role: Option<FolderRole>,
    location_badge: Option<(&'m str, Option<Color>)>,
    selected: bool,
    multi_mode: bool,
    checked: bool,
    thread_count: usize,
    compact: bool,
    reduced_motion: bool,
    hover_shuttle_active: bool,
    sel_shuttle_active: bool,
    quick_action: &'m mut Option<RowAction>,
    #[cfg(test)]
    out_hover_t: &'m mut f32,
    /// 搜索高亮关键词（按列表栏位拆分、已转小写、不含排除词）。
    highlights: &'m HighlightTerms,
    /// 关键词只出现在正文、附件名或收件人里时的上下文片段，代替预览显示。
    snippet: Option<&'m str>,
}

impl cpui::Widget for MessageRow<'_> {
    fn show(self, ui: &mut Ui<'_>) -> cpui::Response {
        let t = ui.theme();
        let id = self.message.id;

        let sel = ui.animate_with(
            ("row-sel", id),
            if self.selected || self.checked {
                1.0
            } else {
                0.0
            },
            motion::fast(),
        );
        let (was_hovered, was_pressed) = motion::read_interaction(ui, ("msg-row", id));
        let hov = motion::hover_fade(ui, ("row-hov", id), was_hovered);
        let prs = ui.animate_with(
            ("row-prs", id),
            if was_pressed { 1.0 } else { 0.0 },
            motion::press(),
        );
        #[cfg(test)]
        {
            *self.out_hover_t = hov;
        }

        // 单选穿梭与悬停穿梭开启时，由列表底层的连续滑移卡片绘制底色，行内保持透明并仅叠加按压微压暗；
        // 减弱动效或多选模式下回退到逐行柔和混色，选中态悬停时会轻微提亮而非被覆盖。
        let use_local_sel = !self.sel_shuttle_active || self.multi_mode;
        let selected_bg = t.background.mix(
            t.accent,
            (if t.is_dark() { 0.20 } else { 0.10 }) + hov * if t.is_dark() { 0.06 } else { 0.04 },
        );
        let (bg, local_border) = if self.hover_shuttle_active {
            if use_local_sel && sel > 0.01 {
                let fill = selected_bg.alpha(sel).mix(t.foreground, prs * 0.035);
                let border = Some(
                    t.accent
                        .alpha(((if t.is_dark() { 0.28 } else { 0.18 }) + hov * 0.10) * sel),
                );
                (fill, border)
            } else if prs > 0.01 {
                (t.foreground.alpha(prs * 0.04), None)
            } else {
                (t.background.alpha(0.0), None)
            }
        } else {
            let fill = t
                .background
                .mix(t.muted, hov)
                .mix(selected_bg, sel)
                .mix(t.foreground, prs * 0.035);
            let border = if sel > 0.01 {
                Some(
                    t.accent
                        .alpha(((if t.is_dark() { 0.28 } else { 0.18 }) + hov * 0.10) * sel),
                )
            } else if hov > 0.01 {
                Some(
                    t.border
                        .alpha((if t.is_dark() { 0.50 } else { 0.65 }) * hov),
                )
            } else {
                None
            };
            (fill, border)
        };

        let quick_action = self.quick_action;
        let row_h = if self.compact {
            MESSAGE_ROW_COMPACT_H
        } else {
            MESSAGE_ROW_H
        };
        let bar_slot_h = if self.compact { 38.0 } else { 64.0 };
        let bar_max_h = if self.compact { 28.0 } else { 44.0 };
        let is_dragged = ui
            .drag_payload::<DraggedMessages>()
            .is_some_and(|d| d.ids.contains(&id));
        let drag_opacity = ui.animate_with(
            ("row-drag-dim", id),
            if is_dragged { 0.42 } else { 1.0 },
            motion::fast(),
        );
        let dy = motion::press_offset(prs * 0.45, self.reduced_motion);
        // 外层整行（含行间留白）都可点击；内层是带圆角的卡片，四周留 6px / 2px 让选中态浮起来。
        let (_, response) = ui
            .row()
            .w_fill()
            .h(row_h)
            .px(6)
            .py(2)
            .opacity(drag_opacity)
            .children_with_response(|ui| {
                ui.row()
                    .w_fill()
                    .h_fill()
                    .pl(4)
                    .pr(12)
                    .py(if self.compact { 6 } else { 8 })
                    .gap(6)
                    .items_start()
                    .rounded(8)
                    .bg(bg)
                    .when(local_border.is_some(), |c| {
                        c.border(1, local_border.unwrap_or(t.background.alpha(0.0)))
                    })
                    .offset(0.0, dy)
                    .children(|ui| {
                        // 左侧 3px 圆角选中指示条：单选穿梭开启时由底层穿梭卡片统一绘制，此处仅保留等宽占位防抖动。
                        let accent = t.accent;
                        let reduced = self.reduced_motion;
                        ui.canvas(3, bar_slot_h).paint(|p| {
                            if use_local_sel && sel > 0.01 {
                                let bar_h = if reduced {
                                    bar_max_h
                                } else {
                                    10.0 + (bar_max_h - 10.0) * sel
                                };
                                let y = (bar_slot_h - bar_h) * 0.5;
                                p.rounded(Rect::new(0.0, y, 3.0, bar_h), 1.5, accent.alpha(sel));
                            }
                        });
                        message_row(
                            ui,
                            self.message,
                            self.date_label,
                            self.folder_role,
                            self.location_badge,
                            hov,
                            self.multi_mode,
                            self.checked,
                            self.thread_count,
                            self.compact,
                            reduced,
                            quick_action,
                            self.highlights,
                            self.snippet,
                        );
                    });
            });

        motion::sync_interaction(ui, ("msg-row", id), &response);
        response
    }
}

/// 列表行对应的联系人显示文案、头像名与配色键。
///
/// 在「已发送」与「草稿箱」中显示收件人（带「致：」前缀），其他文件夹显示发件人。
pub(super) fn row_correspondent(
    m: &MessageSummary,
    role: Option<FolderRole>,
) -> (String, String, String) {
    if matches!(role, Some(FolderRole::Sent | FolderRole::Drafts)) {
        if let Some(first) = m.to.first() {
            let short = first.short().to_owned();
            let display = if m.to.len() > 1 {
                format!("致：{short} 等 {} 人", m.to.len())
            } else {
                format!("致：{short}")
            };
            return (display, short, first.email.clone());
        }
        return ("致：（无收件人）".to_owned(), "?".to_owned(), String::new());
    }
    match &m.from {
        Some(a) => {
            let short = a.short().to_owned();
            (short.clone(), short, a.email.clone())
        }
        None => ("（无发件人）".to_owned(), "?".to_owned(), String::new()),
    }
}

/// 邮件行给辅助技术的名称：“未读，发件人/致：收件人，主题，时间”。
pub(super) fn row_label(m: &MessageSummary, role: Option<FolderRole>, date_label: &str) -> String {
    let (who, _, _) = row_correspondent(m, role);
    let subject = if m.subject.is_empty() {
        "（无主题）"
    } else {
        &m.subject
    };
    let unread = if m.flags.seen { "" } else { "未读，" };
    format!("{unread}{who}，{subject}，{date_label}")
}

/// 邮件行的内容：未读圆点 | 头像 | 联系人、时间/悬停快捷操作 / 主题 / 预览（紧凑模式下隐藏预览）。
///
/// 搜索时按栏位精准高亮命中文字；关键词只出现在正文、附件或收件人里时，预览行换成命中片段。
#[allow(clippy::too_many_arguments)]
pub(super) fn message_row(
    ui: &mut Ui<'_>,
    m: &MessageSummary,
    date_label: &str,
    folder_role: Option<FolderRole>,
    location_badge: Option<(&str, Option<Color>)>,
    hover_t: f32,
    multi_mode: bool,
    checked: bool,
    thread_count: usize,
    compact: bool,
    reduced_motion: bool,
    quick_action: &mut Option<RowAction>,
    highlights: &HighlightTerms,
    snippet: Option<&str>,
) {
    let unread = !m.flags.seen;
    let theme = ui.theme();
    let accent = theme.accent;
    let mark = search_mark_color(&theme);
    let weight = unread.then_some(FontWeight::SEMIBOLD);
    let unread_t = ui.animate_with(
        ("row-unread", m.id),
        if unread { 1.0 } else { 0.0 },
        motion::fast(),
    );
    let star_t = ui.animate_with(
        ("row-star", m.id),
        if m.flags.flagged { 1.0 } else { 0.0 },
        motion::fast(),
    );

    if multi_mode {
        let box_bg = if checked { accent } else { theme.background };
        let box_border = if checked { accent } else { theme.border_strong };
        ui.column().pt(if compact { 5 } else { 8 }).children(|ui| {
            ui.row()
                .size(16, 16)
                .center()
                .rounded(4)
                .bg(box_bg)
                .border(1, box_border)
                .children(|ui| {
                    if checked {
                        ui.icon(IconName::Check)
                            .size(11)
                            .text_color(theme.accent_foreground);
                    }
                });
        });
    } else {
        ui.column()
            .w(8)
            .pt(if compact { 5 } else { 7 })
            .children(|ui| {
                if unread_t > 0.01 {
                    ui.canvas(8, 8).paint(|p| {
                        let r = if reduced_motion { 4.0 } else { 4.0 * unread_t };
                        let d = r * 2.0;
                        let o = 4.0 - r;
                        p.rounded(Rect::new(o, o, d, d), r, accent.alpha(unread_t));
                    });
                }
            });
    }
    let (who_display, avatar_name, avatar_key) = row_correspondent(m, folder_role);
    ui.column().pt(2).children(|ui| {
        sender_avatar(
            ui,
            &avatar_name,
            &avatar_key,
            if compact { 26.0 } else { 32.0 },
        );
    });
    ui.column().w_fill().gap(2).pl(4).children(|ui| {
        ui.row()
            .w_fill()
            .h(22)
            .gap(6)
            .items_center()
            .children(|ui| {
                let who_terms =
                    if matches!(folder_role, Some(FolderRole::Sent | FolderRole::Drafts)) {
                        &highlights.to
                    } else {
                        &highlights.from
                    };
                match_line(ui, &who_display, who_terms, mark, weight, false);
                if thread_count > 1 {
                    ui.row()
                        .px(5)
                        .py(1)
                        .rounded_full()
                        .bg(theme.muted)
                        .border(1, theme.border)
                        .children(|ui| {
                            ui.text(thread_count)
                                .text_size(10)
                                .font_semibold()
                                .tabular_nums(true)
                                .muted();
                        });
                }
                ui.spacer();
                // 悬停时让时间信息与快捷操作按钮在同位交叉淡入淡出，避免硬切闪烁。
                let meta_alpha = (1.0 - hover_t).clamp(0.0, 1.0);
                let meta_dx = if reduced_motion {
                    0.0
                } else {
                    -3.0 * hover_t.clamp(0.0, 1.0)
                };
                let actions_dx = motion::settle_offset(4.0, hover_t, reduced_motion);
                ui.stack().h(22).items_center().children(|ui| {
                    if meta_alpha > 0.03 {
                        ui.row()
                            .justify_self_end()
                            .gap(6)
                            .items_center()
                            .opacity(meta_alpha)
                            .offset(meta_dx, 0.0)
                            .children(|ui| {
                                if m.has_attachments {
                                    ui.icon(IconName::Paperclip)
                                        .text_color(theme.muted_foreground);
                                }
                                if star_t > 0.01 {
                                    ui.icon(IconName::Star)
                                        .text_color(star_color(&theme).alpha(star_t));
                                }
                                // 未读邮件的时间用强调色，与左侧未读圆点呼应。
                                let time_color = theme.muted_foreground.mix(accent, unread_t);
                                ui.text(date_label)
                                    .text_sm()
                                    .tabular_nums(true)
                                    .text_color(time_color);
                            });
                    }
                    if hover_t > 0.04 {
                        let mut compact_theme = theme;
                        compact_theme.control_height_sm = 22.0;
                        let star_color_now = if m.flags.flagged {
                            star_color(&theme)
                        } else {
                            theme.muted_foreground
                        };
                        let inactive = hover_t < 0.25;
                        ui.with_theme(compact_theme, |ui| {
                            ui.row()
                                .justify_self_end()
                                .gap(2)
                                .items_center()
                                .opacity(hover_t.clamp(0.0, 1.0))
                                .offset(actions_dx, 0.0)
                                .children(|ui| {
                                    let mut star_th = ui.theme();
                                    star_th.foreground = star_color_now;
                                    let star_tip = if m.flags.flagged {
                                        "取消星标"
                                    } else {
                                        "加星标"
                                    };
                                    if ui.with_theme(star_th, |ui| {
                                        ui.button(star_tip)
                                            .icon(IconName::Star)
                                            .small()
                                            .ghost()
                                            .icon_only()
                                            .disabled(inactive)
                                            .tooltip(star_tip)
                                            .clicked()
                                    }) {
                                        *quick_action = Some(RowAction::ToggleFlag);
                                    }
                                    let seen_tip = if m.flags.seen {
                                        "标为未读"
                                    } else {
                                        "标为已读"
                                    };
                                    let seen_icon = if m.flags.seen {
                                        IconName::Mail
                                    } else {
                                        IconName::Check
                                    };
                                    if ui
                                        .button(seen_tip)
                                        .icon(seen_icon)
                                        .small()
                                        .ghost()
                                        .icon_only()
                                        .disabled(inactive)
                                        .tooltip(seen_tip)
                                        .clicked()
                                    {
                                        *quick_action = Some(RowAction::ToggleSeen);
                                    }
                                    let del_tip = if folder_role == Some(FolderRole::Trash) {
                                        "永久删除"
                                    } else {
                                        "删除"
                                    };
                                    if ui
                                        .button(del_tip)
                                        .icon(IconName::Trash)
                                        .small()
                                        .ghost()
                                        .icon_only()
                                        .disabled(inactive)
                                        .tooltip(del_tip)
                                        .clicked()
                                    {
                                        *quick_action = Some(RowAction::Delete);
                                    }
                                });
                        });
                    }
                });
            });
        let subject = if m.subject.is_empty() {
            "（无主题）"
        } else {
            &m.subject
        };
        let preview_text = snippet.unwrap_or(&m.preview);
        if compact {
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                match_line(ui, subject, &highlights.subject, mark, weight, true);
                if let Some((loc, hue)) = location_badge {
                    ui.spacer();
                    render_location_badge(ui, loc, hue);
                }
            });
        } else {
            match_line(ui, subject, &highlights.subject, mark, weight, false);
            if let Some((loc, hue)) = location_badge {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    render_location_badge(ui, loc, hue);
                    match_line(ui, preview_text, &highlights.preview, mark, None, true);
                });
            } else {
                match_line(ui, preview_text, &highlights.preview, mark, None, true);
            }
        }
    });
}

fn render_location_badge(ui: &mut Ui<'_>, loc: &str, hue: Option<Color>) {
    let t = ui.theme();
    let (bg, border, fg) = if let Some(hue) = hue {
        if t.is_dark() {
            (
                t.background.mix(hue, 0.24),
                hue.alpha(0.36),
                hue.mix(Color::hex(0xffffff), 0.55),
            )
        } else {
            (
                t.background.mix(hue, 0.11),
                hue.alpha(0.24),
                hue.mix(Color::hex(0x000000), 0.18),
            )
        }
    } else {
        (t.muted, t.border, t.muted_foreground)
    };
    ui.row()
        .px(5)
        .py(1)
        .rounded(4)
        .bg(bg)
        .border(1, border)
        .layout_priority(1.0)
        .children(|ui| {
            ui.text(loc)
                .text_size(10)
                .font_medium()
                .text_color(fg)
                .truncate();
        });
}

/// 按筛选条件过滤邮件并插入时间分组标题（今天 / 昨天 / 本周 / 更早）。
pub(super) fn build_list_entries(list: &[MessageSummary], filter: ListFilter) -> Vec<ListRowItem> {
    let mut entries = Vec::new();
    let mut current_group: Option<&'static str> = None;
    for (idx, msg) in list.iter().enumerate() {
        if !filter.matches(msg) {
            continue;
        }
        let group = format::date_group(msg.date);
        if current_group != Some(group) {
            current_group = Some(group);
            entries.push(ListRowItem::Group(group));
        }
        entries.push(ListRowItem::Message(idx));
    }
    entries
}

/// 剥离主题中的回复/转发前缀（中英文大小写不敏感）用于会话分组键。
pub(super) fn normalize_thread_subject(subject: &str) -> String {
    let mut cur = subject.trim();
    loop {
        let lower = cur.to_ascii_lowercase();
        let next = if lower.starts_with("re:") {
            Some(cur[3..].trim_start())
        } else if lower.starts_with("fwd:") {
            Some(cur[4..].trim_start())
        } else if lower.starts_with("fw:") {
            Some(cur[3..].trim_start())
        } else if let Some(rest) = cur.strip_prefix("回复：") {
            Some(rest.trim_start())
        } else if let Some(rest) = cur.strip_prefix("回复:") {
            Some(rest.trim_start())
        } else if let Some(rest) = cur.strip_prefix("转发：") {
            Some(rest.trim_start())
        } else {
            cur.strip_prefix("转发:").map(str::trim_start)
        };
        match next {
            Some(n) if n.len() < cur.len() => cur = n,
            _ => break,
        }
    }
    cur.to_lowercase()
}

/// 按会话视图折叠同会话邮件：每组保留最新的一封代表邮件并记录组内条数（>1 时在列表行展示徽标）。
pub(super) fn build_list_entries_threaded(
    list: &[MessageSummary],
    filter: ListFilter,
) -> (Vec<ListRowItem>, HashMap<MessageId, usize>) {
    // 为每封满足筛选的邮件提取可供关联的会话键（References 根 ID / In-Reply-To / Message-ID / 规范化主题）。
    let mut key_to_rep: HashMap<String, MessageId> = HashMap::new();
    let mut rep_counts: HashMap<MessageId, usize> = HashMap::new();
    let mut kept_indices: Vec<usize> = Vec::new();

    for (idx, msg) in list.iter().enumerate() {
        if !filter.matches(msg) {
            continue;
        }
        let mut keys = Vec::new();
        if let Some(refs) = msg.references.as_deref() {
            for token in refs.split_whitespace() {
                let k = token.trim_matches(|c| c == '<' || c == '>').trim();
                if !k.is_empty() {
                    keys.push(format!("id:{}:{}", msg.account_id, k.to_ascii_lowercase()));
                }
            }
        }
        if let Some(irt) = msg.in_reply_to.as_deref() {
            let k = irt.trim().trim_matches(|c| c == '<' || c == '>');
            if !k.is_empty() {
                keys.push(format!("id:{}:{}", msg.account_id, k.to_ascii_lowercase()));
            }
        }
        if let Some(mid) = msg.message_id.as_deref() {
            let k = mid.trim().trim_matches(|c| c == '<' || c == '>');
            if !k.is_empty() {
                keys.push(format!("id:{}:{}", msg.account_id, k.to_ascii_lowercase()));
            }
        }
        let norm_subj = normalize_thread_subject(&msg.subject);
        if !norm_subj.is_empty() {
            keys.push(format!("subj:{}:{norm_subj}", msg.account_id));
        }

        let existing_rep = keys.iter().find_map(|k| key_to_rep.get(k).copied());
        let rep = match existing_rep {
            Some(rep_id) => {
                *rep_counts.entry(rep_id).or_insert(1) += 1;
                rep_id
            }
            None => {
                kept_indices.push(idx);
                rep_counts.insert(msg.id, 1);
                msg.id
            }
        };
        for k in keys {
            key_to_rep.entry(k).or_insert(rep);
        }
    }

    let mut entries = Vec::with_capacity(kept_indices.len() + 4);
    let mut current_group: Option<&'static str> = None;
    for idx in kept_indices {
        let group = format::date_group(list[idx].date);
        if current_group != Some(group) {
            current_group = Some(group);
            entries.push(ListRowItem::Group(group));
        }
        entries.push(ListRowItem::Message(idx));
    }
    rep_counts.retain(|_, &mut c| c > 1);
    (entries, rep_counts)
}

/// 绘制快速筛选条滑动胶囊内的强调色文案副本，与底层按钮的基线与水平居中保持像素级一致。
///
/// 外层容器已设置 `.rounded(t.radius).overflow_hidden()`，因此任何跨出胶囊边缘的字形都会被
/// 精确裁切在圆角边界内，实现底色与文字颜色的严格同步切换。
pub(super) fn paint_filter_pill(frame: &mut Frame<'_>, rect: Rect, data: &FilterPillPaint) {
    if rect.w <= 0.0 || rect.h <= 0.0 || data.pill.1 <= 0.0 {
        return;
    }
    let font = Font::ui(data.font_size);
    let m = frame.metrics(font);
    let line = (m.ascent + m.descent).ceil();
    let baseline_in = if m.cap_height > 0.0 {
        (line + m.cap_height) * 0.5
    } else {
        (line - m.ascent - m.descent) * 0.5 + m.ascent
    };
    let top = rect.y + (rect.h - line) * 0.5;
    let scale = frame.scale();
    let scaled = (top + baseline_in) * scale;
    let floor = scaled.floor();
    let baseline = (if scaled - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }) / scale;
    let strip_x = rect.x - data.pill.0;
    let pill_left = data.pill.0;
    let pill_right = data.pill.0 + data.pill.1;

    for (i, filter) in LIST_FILTERS.into_iter().enumerate() {
        let (slot_x, slot_w) = data.slots[i];
        if slot_w <= 0.0 || slot_x + slot_w <= pill_left || slot_x >= pill_right {
            continue;
        }
        let label = filter.label();
        let text_w = frame.measure(font, label).ceil();
        let x = strip_x + slot_x + (slot_w - text_w).max(0.0) * 0.5;
        frame.text(font, (x, baseline), label, data.text_color, rect);
    }
}
