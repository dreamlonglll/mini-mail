use super::*;

impl MailApp {
    /// 演示模式提示卡（侧栏底部）：支持一键收起为紧凑单行条，避免在矮窗口占据过多侧栏空间。
    pub(super) fn demo_card(&mut self, ui: &mut Ui<'_>) {
        let p = motion::enter_on_change(
            ui,
            "demo-banner",
            self.demo_mode,
            0.0,
            motion::standard(),
            self.reduced_motion,
        );
        let dy = motion::settle_offset(6.0, p, self.reduced_motion);
        let t = ui.theme();
        let bg = t
            .background
            .mix(t.accent, if t.is_dark() { 0.14 } else { 0.07 });
        let mut add_real = false;
        let mut leave = false;
        let mut toggle_collapse = false;
        ui.row().w_fill().px(10).pb(6).children(|ui| {
            if self.demo_card_collapsed {
                ui.row()
                    .w_fill()
                    .px(8)
                    .py(4)
                    .gap(4)
                    .items_center()
                    .rounded(8)
                    .bg(bg)
                    .border(1, t.accent.alpha(0.22))
                    .opacity(p)
                    .children(|ui| {
                        ui.icon(IconName::Info).text_color(t.accent);
                        ui.text("演示模式").text_sm().font_semibold().truncate();
                        ui.spacer();
                        if ui
                            .button("展开演示提示")
                            .icon(IconName::ChevronUp)
                            .small()
                            .ghost()
                            .icon_only()
                            .tooltip("展开演示模式提示")
                            .clicked()
                        {
                            toggle_collapse = true;
                        }
                        if ui.button("退出").small().ghost().clicked() {
                            leave = true;
                        }
                    });
            } else {
                ui.column()
                    .w_fill()
                    .px(10)
                    .py(7)
                    .gap(5)
                    .rounded(10)
                    .bg(bg)
                    .border(1, t.accent.alpha(0.22))
                    .opacity(p)
                    .offset(0.0, dy)
                    .children(|ui| {
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.icon(IconName::Info).size(13).text_color(t.accent);
                            ui.text("演示模式").text_size(12).font_semibold();
                            ui.spacer();
                            if ui
                                .button("收起演示提示")
                                .icon(IconName::ChevronDown)
                                .small()
                                .ghost()
                                .icon_only()
                                .tooltip("收起演示模式提示")
                                .clicked()
                            {
                                toggle_collapse = true;
                            }
                        });
                        ui.text("仅内存演示，不影响真实邮箱数据。")
                            .text_size(11)
                            .muted();
                        // 侧栏被压到最窄时两个按钮自动折成两行，不把卡片撑出侧栏。
                        ui.flow()
                            .w_fill()
                            .gap(6)
                            .pt(1)
                            .items_center()
                            .children(|ui| {
                                add_real = ui
                                    .button("添加真实账户")
                                    .icon(IconName::Plus)
                                    .small()
                                    .primary()
                                    .clicked();
                                leave = ui.button("退出演示").small().ghost().clicked();
                            });
                    });
            }
        });
        if toggle_collapse {
            self.demo_card_collapsed = !self.demo_card_collapsed;
        }
        if add_real {
            self.wizard.open(ui);
        }
        if leave {
            self.leave_demo_mode();
        }
    }

    /// 切换侧栏展开 / 折叠为紧凑图标栏；`instant = true` 时（键盘快捷键）零动效立即落位。
    pub(super) fn toggle_sidebar_collapsed(&mut self, instant: bool) {
        self.set_sidebar_collapsed(!self.settings.sidebar_collapsed, instant);
    }

    pub(super) fn set_sidebar_collapsed(&mut self, collapsed: bool, instant: bool) {
        if self.settings.sidebar_collapsed == collapsed {
            return;
        }
        self.settings.sidebar_collapsed = collapsed;
        self.sidebar_snap_next = instant;
        let _ = self.store.save_settings(&self.settings);
    }

    /// 侧栏：支持在完整三段式导航与 56px 紧凑图标栏之间以 240ms 抽屉曲线平滑折叠/展开。
    ///
    /// - 顶部左上角折叠按钮固定锚定在 `56px` 窄轨水平中轴（`center_x = 28px`），切换时纹丝不动，随时可点击反向打断；
    /// - 过渡期间展开层固定按 `expanded_w` 排版并受外层 `overflow_hidden` 裁切，彻底消除逐帧文本挤压与换行抖动；
    /// - 侧栏铺一层很淡的底色和右侧两栏区分开；选中文件夹的高亮在局部主题里换成强调色淡底。
    pub(super) fn sidebar(
        &mut self,
        ui: &mut Ui<'_>,
        expanded_w: f32,
        expand_t: f32,
        reduced_fade: f32,
    ) {
        let mut actions = SidebarFrameActions {
            folder: self.folder.unwrap_or(0),
            ..SidebarFrameActions::default()
        };
        let has_accounts = !self.accounts.is_empty();
        let active_account_drag = ui.drag_payload::<DraggedAccount>().cloned();
        let active_group_drag = ui.drag_payload::<DraggedGroup>().cloned();
        if active_account_drag.is_some() || active_group_drag.is_some() {
            ui.set_cursor(CursorIcon::Grabbing);
        }

        let t = ui.theme();
        let pane_bg = sidebar_background(&t);
        let mut local = t;
        local.muted = pane_bg.mix(t.accent, if t.is_dark() { 0.24 } else { 0.12 });
        let mut subdued_badge_theme = local;
        subdued_badge_theme.muted_foreground = t.muted_foreground.alpha(0.45);
        let drop_ring_bg = pane_bg.mix(t.accent, if t.is_dark() { 0.22 } else { 0.11 });

        let collapsed = self.settings.sidebar_collapsed;
        let transitioning = expand_t > 0.001 && expand_t < 0.999;
        let (expanded_alpha, rail_alpha, expanded_dx, rail_dx) =
            motion::sidebar_morph_layers(expand_t);
        let show_expanded =
            !transitioning && expand_t >= 0.999 || (transitioning && expanded_alpha > 0.01);
        let show_rail = !transitioning && expand_t <= 0.001 || (transitioning && rail_alpha > 0.01);

        let toggle_size = t.control_height;
        let pad_x = ((SIDEBAR_COLLAPSED_W - toggle_size) * 0.5).max(8.0);
        let (toggle_icon, toggle_label, toggle_tip) = if collapsed {
            (IconName::SidebarCollapsed, "展开侧栏", "展开侧栏 (Ctrl+\\)")
        } else {
            (IconName::Sidebar, "收起侧栏", "收起侧栏 (Ctrl+\\)")
        };

        ui.column().fill().bg(pane_bg).children(|ui| {
            // 顶部等高标题栏：左侧折叠开关在展开/折叠两态下保持严格同像素坐标，不逃逸指针。
            ui.row()
                .w_fill()
                .h(PANE_HEADER_H)
                .pl(pad_x)
                .pr(12)
                .gap(8)
                .items_center()
                .overflow_hidden()
                .children(|ui| {
                    let toggle_resp = motion::animated_action(
                        ui,
                        "sidebar-collapse-toggle",
                        false,
                        self.reduced_motion,
                        |ui| {
                            ui.button(toggle_label)
                                .icon(toggle_icon)
                                .ghost()
                                .icon_only()
                                .tooltip(toggle_tip)
                                .response()
                        },
                    );
                    #[cfg(test)]
                    {
                        self.sidebar_toggle_rect = toggle_resp.rect();
                    }
                    if toggle_resp.clicked() {
                        actions.toggle_sidebar = true;
                    }
                    if show_expanded {
                        let compose_w = (expanded_w - pad_x - toggle_size - 8.0 - 12.0).max(60.0);
                        let hdr_opacity = if transitioning {
                            expanded_alpha
                        } else {
                            reduced_fade
                        };
                        let hdr_dx = if transitioning { expanded_dx } else { 0.0 };
                        ui.row()
                            .w(compose_w)
                            .opacity(hdr_opacity)
                            .offset(hdr_dx, 0.0)
                            .children(|ui| {
                                ui.button("写邮件")
                                    .icon(IconName::Edit)
                                    .primary()
                                    .w_fill()
                                    .action(Command::Compose)
                                    .disabled(!has_accounts)
                                    .tooltip("写一封新邮件 (Ctrl+N)");
                            });
                    }
                });

            // 主体与底栏层：同一 stack 节点内分别用固定 key 挂载展开层与窄图标层，
            // 过渡期间按目标层在上的顺序叠放；未渲染对侧时 CPUI 自动清理旧轨迹，防止下次切换跨屏飞入。
            ui.stack().fill().overflow_hidden().children(|ui| {
                if !transitioning {
                    if expand_t >= 0.999 {
                        ui.key("sidebar-expanded-layer", |ui| {
                            ui.column().fill().opacity(reduced_fade).children(|ui| {
                                self.sidebar_expanded_body_and_footer(
                                    ui,
                                    pane_bg,
                                    local,
                                    subdued_badge_theme,
                                    drop_ring_bg,
                                    &active_account_drag,
                                    &active_group_drag,
                                    &mut actions,
                                );
                            });
                        });
                    } else {
                        ui.key("sidebar-rail-layer", |ui| {
                            ui.column().fill().opacity(reduced_fade).children(|ui| {
                                self.sidebar_rail_body_and_footer(
                                    ui,
                                    pane_bg,
                                    has_accounts,
                                    &mut actions,
                                );
                            });
                        });
                    }
                } else if collapsed {
                    if show_expanded {
                        ui.key("sidebar-expanded-layer", |ui| {
                            ui.column()
                                .w(expanded_w)
                                .h_fill()
                                .opacity(expanded_alpha)
                                .offset(expanded_dx, 0.0)
                                .children(|ui| {
                                    self.sidebar_expanded_body_and_footer(
                                        ui,
                                        pane_bg,
                                        local,
                                        subdued_badge_theme,
                                        drop_ring_bg,
                                        &active_account_drag,
                                        &active_group_drag,
                                        &mut actions,
                                    );
                                });
                        });
                    }
                    if show_rail {
                        ui.key("sidebar-rail-layer", |ui| {
                            ui.column()
                                .w(SIDEBAR_COLLAPSED_W)
                                .h_fill()
                                .opacity(rail_alpha)
                                .offset(rail_dx, 0.0)
                                .children(|ui| {
                                    self.sidebar_rail_body_and_footer(
                                        ui,
                                        pane_bg,
                                        has_accounts,
                                        &mut actions,
                                    );
                                });
                        });
                    }
                } else {
                    if show_rail {
                        ui.key("sidebar-rail-layer", |ui| {
                            ui.column()
                                .w(SIDEBAR_COLLAPSED_W)
                                .h_fill()
                                .opacity(rail_alpha)
                                .offset(rail_dx, 0.0)
                                .children(|ui| {
                                    self.sidebar_rail_body_and_footer(
                                        ui,
                                        pane_bg,
                                        has_accounts,
                                        &mut actions,
                                    );
                                });
                        });
                    }
                    if show_expanded {
                        ui.key("sidebar-expanded-layer", |ui| {
                            ui.column()
                                .w(expanded_w)
                                .h_fill()
                                .opacity(expanded_alpha)
                                .offset(expanded_dx, 0.0)
                                .children(|ui| {
                                    self.sidebar_expanded_body_and_footer(
                                        ui,
                                        pane_bg,
                                        local,
                                        subdued_badge_theme,
                                        drop_ring_bg,
                                        &active_account_drag,
                                        &active_group_drag,
                                        &mut actions,
                                    );
                                });
                        });
                    }
                }
            });
        });

        self.finish_sidebar_frame(
            ui,
            active_account_drag.as_ref(),
            active_group_drag.as_ref(),
            actions,
        );
    }

    /// 展开态侧栏主体（Accounts + 连续文件夹树）与底栏（演示卡 + 添加账户/新建分组/设置）。
    #[allow(clippy::too_many_arguments)]
    fn sidebar_expanded_body_and_footer(
        &mut self,
        ui: &mut Ui<'_>,
        pane_bg: Color,
        local: cpui::Theme,
        subdued_badge_theme: cpui::Theme,
        drop_ring_bg: Color,
        active_account_drag: &Option<DraggedAccount>,
        active_group_drag: &Option<DraggedGroup>,
        actions: &mut SidebarFrameActions,
    ) {
        let t = ui.theme();
        let (grouped_indices, ungrouped_indices) =
            partition_accounts_by_group(&self.accounts, &self.account_groups);
        let group_ids: Vec<AccountGroupId> = self.account_groups.iter().map(|g| g.id).collect();
        let selected_account_id = self.selected_sidebar_account();

        ui.with_theme(local, |ui| {
            ui.scroll().fill().px(8).pt(2).pb(10).gap(0).children(|ui| {
                if let Some(vault_err) = &self.vault_error {
                    let t = ui.theme();
                    ui.column()
                        .w_fill()
                        .p(8)
                        .mb(8)
                        .gap(4)
                        .bg(t.warning.alpha(0.12))
                        .border(1, t.warning.alpha(0.35))
                        .rounded(8)
                        .children(|ui| {
                            ui.text("凭据文件无法解密，离线邮件仍可阅读")
                                .text_sm()
                                .font_semibold()
                                .text_color(t.warning);
                            ui.text(vault_err)
                                .text_sm()
                                .muted()
                                .truncate()
                                .tooltip(vault_err);
                            if motion::animated_action(
                                ui,
                                "sidebar-reset-vault",
                                false,
                                self.reduced_motion,
                                |ui| ui.button("备份并重置凭据文件").small().outline().response(),
                            )
                            .clicked()
                            {
                                actions.reset_vault = true;
                            }
                        });
                }

                // 顶部 Accounts 块：平铺展示各邮箱（无外层卡片包裹、不展示「全部」行）。
                // 单击切换下方「已删除」之后展示的自定义文件夹归属邮箱，双击或菜单可直达该邮箱收件箱。
                ui.row()
                    .w_fill()
                    .px(8)
                    .pt(2)
                    .pb(4)
                    .items_center()
                    .children(|ui| {
                        ui.text("Accounts").text_size(11).font_semibold().muted();
                    });

                let prev_acc_origin = ui.local("sb-acc-origin", Rect::default);
                let prev_acc_rects = ui.local("sb-acc-rects", Vec::<(AccountId, Rect)>::new);
                let acc_shuttle_target = (!self.reduced_motion && prev_acc_origin.w > 0.0)
                    .then(|| {
                        selected_account_id.and_then(|aid| {
                            prev_acc_rects
                                .iter()
                                .find(|(id, r)| *id == aid && r.w > 0.0 && r.h > 0.0)
                                .map(|(_, r)| {
                                    (
                                        aid,
                                        Rect::new(
                                            r.x - prev_acc_origin.x,
                                            r.y - prev_acc_origin.y,
                                            r.w,
                                            r.h,
                                        ),
                                    )
                                })
                        })
                    })
                    .flatten();
                let acc_rail_active = acc_shuttle_target.is_some();
                let mut measured_acc_rects: Vec<(AccountId, Rect)> =
                    Vec::with_capacity(self.accounts.len());

                let (_, acc_stack_resp) = ui.stack().w_fill().children_with_response(|ui| {
                    let acc_rail = ui.key("acc-shuttle", |ui| {
                        if let Some((aid, target_rect)) = acc_shuttle_target {
                            let bar_h = (target_rect.h - 14.0).clamp(14.0, 20.0);
                            let rail_x = target_rect.x + 4.0;
                            let top = target_rect.y + (target_rect.h - bar_h) * 0.5;
                            let bottom = top + bar_h;
                            Some(motion::glide_liquid_rail(
                                ui,
                                "sb-acc-rail",
                                aid,
                                rail_x,
                                top,
                                bottom,
                                self.reduced_motion,
                            ))
                        } else {
                            motion::reset_liquid_rail::<AccountId>(ui, "sb-acc-rail");
                            None
                        }
                    });
                    let acc_rail_dir = acc_rail.map_or(1.0, |(_, _, _, d)| d);
                    let acc_kick_p = match selected_account_id {
                        Some(aid) => motion::fade_on_change(
                            ui,
                            "sb-acc-kick",
                            aid,
                            0.0,
                            motion::popover_in(),
                            self.reduced_motion,
                        ),
                        None => 1.0,
                    };
                    let acc_kick_dy =
                        motion::settle_offset(-2.5 * acc_rail_dir, acc_kick_p, self.reduced_motion);

                    ui.key("acc-items", |ui| {
                        if self.account_groups.is_empty() {
                            ui.column().w_fill().gap(2).children(|ui| {
                                for account in &self.accounts {
                                    let is_cur = selected_account_id == Some(account.id);
                                    let row_rect = self.render_sidebar_account(
                                        ui,
                                        account,
                                        is_cur,
                                        acc_rail_active,
                                        if is_cur { acc_kick_dy } else { 0.0 },
                                        active_account_drag.as_ref(),
                                        pane_bg,
                                        actions,
                                    );
                                    if row_rect.w > 0.0 {
                                        measured_acc_rects.push((account.id, row_rect));
                                    }
                                }
                            });
                        } else {
                            let group_count = self.account_groups.len();
                            ui.column().w_fill().gap(4).children(|ui| {
                                for (g_idx, group) in self.account_groups.iter().enumerate() {
                                    let member_indices = &grouped_indices[g_idx];
                                    let group_unread: u32 = member_indices
                                        .iter()
                                        .map(|&i| self.account_unread_count(self.accounts[i].id))
                                        .sum();
                                    let group_has_active_folder =
                                        selected_account_id.is_some_and(|aid| {
                                            member_indices
                                                .iter()
                                                .any(|&i| self.accounts[i].id == aid)
                                        });
                                    let any_member_collapsed = member_indices.iter().any(|&i| {
                                        self.collapsed_accounts.contains(&self.accounts[i].id)
                                    });
                                    let any_member_expanded = member_indices.iter().any(|&i| {
                                        !self.collapsed_accounts.contains(&self.accounts[i].id)
                                    });

                                    let can_accept_account_drop = active_account_drag
                                        .as_ref()
                                        .is_some_and(|d| d.from_group != Some(group.id));

                                    ui.key(("account-group", group.id), |ui| {
                                        let was_drop_hovered = ui
                                            .local(("group-drop-hov", group.id), || false)
                                            && can_accept_account_drop;
                                        let drop_t = ui.animate_with(
                                            ("group-drop-t", group.id),
                                            if was_drop_hovered { 1.0 } else { 0.0 },
                                            motion::fast(),
                                        );
                                        let cand_t = ui.animate_with(
                                            ("group-drop-cand", group.id),
                                            if can_accept_account_drop { 1.0 } else { 0.0 },
                                            motion::fast(),
                                        );
                                        let is_group_being_dragged = active_group_drag
                                            .as_ref()
                                            .is_some_and(|d| d.group_id == group.id);
                                        let group_opacity = ui.animate_with(
                                            ("group-drag-dim", group.id),
                                            if is_group_being_dragged { 0.38 } else { 1.0 },
                                            motion::fast(),
                                        );
                                        let prev_reorder_edge =
                                            ui.local(("group-reorder-edge", group.id), || {
                                                None::<bool>
                                            })
                                            .filter(|_| active_group_drag.is_some());
                                        let has_border = drop_t > 0.01 || cand_t > 0.01;
                                        let border_color = t
                                            .accent
                                            .alpha((0.24 * cand_t + 0.76 * drop_t).clamp(0.0, 1.0));
                                        let group_bg = if drop_t > 0.01 {
                                            pane_bg.mix(drop_ring_bg, drop_t)
                                        } else {
                                            pane_bg.alpha(0.0)
                                        };

                                        if prev_reorder_edge == Some(true) {
                                            ui.row().w_fill().h(2).bg(t.accent).children(|_| {});
                                        }
                                        let (_, group_resp) =
                                            ui.column()
                                                .w_fill()
                                                .rounded(7)
                                                .bg(group_bg)
                                                .when(has_border, |c| c.border(1, border_color))
                                                .opacity(group_opacity)
                                                .children_with_response(|ui| {
                                                    let (ev, hdr_rect) = group_header(
                                                        ui,
                                                        group,
                                                        member_indices.len(),
                                                        group_unread,
                                                        group_has_active_folder,
                                                        drop_t,
                                                        g_idx > 0,
                                                        g_idx + 1 < group_count,
                                                        any_member_collapsed,
                                                        any_member_expanded,
                                                        pane_bg,
                                                        self.reduced_motion,
                                                    );
                                                    #[cfg(test)]
                                                    actions.group_rects.insert(group.id, hdr_rect);
                                                    #[cfg(not(test))]
                                                    let _ = hdr_rect;
                                                    if let Some(ev) = ev {
                                                        actions.group_action = Some(ev);
                                                    }

                                                    if !group.collapsed {
                                                        ui.column()
                                                    .w_fill()
                                                    .pl(GROUP_ACCOUNT_INDENT)
                                                    .gap(2)
                                                    .children(|ui| {
                                                        if member_indices.is_empty() {
                                                            ui.row().w_fill().px(8).py(6).children(
                                                                |ui| {
                                                                    let hint = if drop_t > 0.5 {
                                                                        "松手移入此分组"
                                                                    } else {
                                                                        "拖入邮箱或通过菜单移入"
                                                                    };
                                                                    ui.text(hint)
                                                                        .text_size(11)
                                                                        .text_color(
                                                                            t.muted_foreground.mix(
                                                                                t.accent, drop_t,
                                                                            ),
                                                                        )
                                                                        .truncate();
                                                                },
                                                            );
                                                        } else {
                                                            for &acc_idx in member_indices {
                                                                let acc = &self.accounts[acc_idx];
                                                                let is_cur = selected_account_id
                                                                    == Some(acc.id);
                                                                let row_rect = self
                                                                    .render_sidebar_account(
                                                                        ui,
                                                                        acc,
                                                                        is_cur,
                                                                        acc_rail_active,
                                                                        if is_cur {
                                                                            acc_kick_dy
                                                                        } else {
                                                                            0.0
                                                                        },
                                                                        active_account_drag
                                                                            .as_ref(),
                                                                        pane_bg,
                                                                        actions,
                                                                    );
                                                                if row_rect.w > 0.0 {
                                                                    measured_acc_rects
                                                                        .push((acc.id, row_rect));
                                                                }
                                                            }
                                                        }
                                                    });
                                                    }
                                                });
                                        if prev_reorder_edge == Some(false) {
                                            ui.row().w_fill().h(2).bg(t.accent).children(|_| {});
                                        }

                                        let mut target =
                                            ui.drop_target::<DraggedAccount>(&group_resp);
                                        let hovered_now =
                                            target.hovered() && can_accept_account_drop;
                                        if hovered_now {
                                            actions.hovered_account_target =
                                                Some(AccountDropTarget::Group(group.name.clone()));
                                        }
                                        if let Some(dragged) = target.drop()
                                            && dragged.from_group != Some(group.id)
                                        {
                                            actions.move_account_group =
                                                Some((dragged.account_id, Some(group.id)));
                                        }
                                        motion::sync_flag(
                                            ui,
                                            ("group-drop-hov", group.id),
                                            hovered_now,
                                        );

                                        let mut grp_target =
                                            ui.drop_target::<DraggedGroup>(&group_resp);
                                        let mut reorder_edge_now = None;
                                        if let Some(dragged) = grp_target.payload().cloned()
                                            && let Some((_, ry)) = grp_target.pointer_relative()
                                        {
                                            let before = ry < 0.5;
                                            if compute_reordered_group_ids(
                                                &group_ids,
                                                dragged.group_id,
                                                group.id,
                                                before,
                                            )
                                            .is_some()
                                            {
                                                reorder_edge_now = Some(before);
                                            }
                                        }
                                        if let Some(dragged) = grp_target.drop() {
                                            let before = prev_reorder_edge.unwrap_or(false);
                                            if let Some(next_ids) = compute_reordered_group_ids(
                                                &group_ids,
                                                dragged.group_id,
                                                group.id,
                                                before,
                                            ) {
                                                actions.reorder_groups = Some(next_ids);
                                            }
                                        }
                                        ui.local_mut(
                                            ("group-reorder-edge", group.id),
                                            || None::<bool>,
                                            |v| *v = reorder_edge_now,
                                        );
                                    });
                                }

                                if !ungrouped_indices.is_empty() {
                                    let can_accept_drop = active_account_drag
                                        .as_ref()
                                        .is_some_and(|d| d.from_group.is_some());
                                    let was_drop_hovered =
                                        ui.local("ungrouped-drop-hov", || false) && can_accept_drop;
                                    let drop_t = ui.animate_with(
                                        "ungrouped-drop-t",
                                        if was_drop_hovered { 1.0 } else { 0.0 },
                                        motion::fast(),
                                    );
                                    let cand_t = ui.animate_with(
                                        "ungrouped-drop-cand",
                                        if can_accept_drop { 1.0 } else { 0.0 },
                                        motion::fast(),
                                    );
                                    let has_border = drop_t > 0.01 || cand_t > 0.01;
                                    let border_color = t
                                        .accent
                                        .alpha((0.24 * cand_t + 0.76 * drop_t).clamp(0.0, 1.0));
                                    let zone_bg = if drop_t > 0.01 {
                                        pane_bg.mix(drop_ring_bg, drop_t)
                                    } else {
                                        pane_bg.alpha(0.0)
                                    };

                                    let (_, ungrouped_resp) = ui
                                        .column()
                                        .w_fill()
                                        .gap(2)
                                        .rounded(7)
                                        .bg(zone_bg)
                                        .when(has_border, |c| c.border(1, border_color))
                                        .children_with_response(|ui| {
                                            ui.row()
                                                .w_fill()
                                                .px(8)
                                                .pt(4)
                                                .pb(2)
                                                .gap(6)
                                                .items_center()
                                                .children(|ui| {
                                                    ui.text("未分组")
                                                        .text_size(11)
                                                        .font_semibold()
                                                        .text_color(
                                                            t.muted_foreground
                                                                .mix(t.accent, drop_t),
                                                        );
                                                    ui.row()
                                                        .w_fill()
                                                        .h(1)
                                                        .bg(t
                                                            .border
                                                            .alpha(0.55)
                                                            .mix(t.accent, drop_t * 0.5))
                                                        .children(|_| {});
                                                    if drop_t > 0.15 {
                                                        ui.text("松手移出")
                                                            .text_size(10)
                                                            .font_semibold()
                                                            .text_color(t.accent.alpha(drop_t));
                                                    }
                                                });
                                            for &acc_idx in &ungrouped_indices {
                                                let acc = &self.accounts[acc_idx];
                                                let is_cur = selected_account_id == Some(acc.id);
                                                let row_rect = self.render_sidebar_account(
                                                    ui,
                                                    acc,
                                                    is_cur,
                                                    acc_rail_active,
                                                    if is_cur { acc_kick_dy } else { 0.0 },
                                                    active_account_drag.as_ref(),
                                                    pane_bg,
                                                    actions,
                                                );
                                                if row_rect.w > 0.0 {
                                                    measured_acc_rects.push((acc.id, row_rect));
                                                }
                                            }
                                        });

                                    let mut target =
                                        ui.drop_target::<DraggedAccount>(&ungrouped_resp);
                                    let hovered_now = target.hovered() && can_accept_drop;
                                    if hovered_now {
                                        actions.hovered_account_target =
                                            Some(AccountDropTarget::Ungrouped);
                                    }
                                    if let Some(dragged) = target.drop()
                                        && dragged.from_group.is_some()
                                    {
                                        actions.move_account_group =
                                            Some((dragged.account_id, None));
                                    }
                                    motion::sync_flag(ui, "ungrouped-drop-hov", hovered_now);
                                }
                            });
                        }
                    });

                    // 液态弹性强调色竖条绘制在行底色之上（非交互节点，完全不拦截点击与拖拽）。
                    ui.key("acc-rail-overlay", |ui| {
                        if let Some((rx, ry, rh, _)) = acc_rail {
                            ui.row()
                                .absolute()
                                .left(rx)
                                .top(ry)
                                .w(3.5)
                                .h(rh)
                                .rounded(1.75)
                                .bg(t.accent)
                                .children(|_| {});
                        }
                    });
                });

                let acc_origin_now = acc_stack_resp.rect();
                let need_acc_shuttle_init = !self.reduced_motion
                    && !acc_rail_active
                    && acc_origin_now.w > 0.0
                    && selected_account_id.is_some_and(|aid| {
                        measured_acc_rects
                            .iter()
                            .any(|(id, r)| *id == aid && r.w > 0.0)
                    });
                ui.local_mut("sb-acc-origin", Rect::default, |v| *v = acc_origin_now);
                ui.local_mut("sb-acc-rects", Vec::<(AccountId, Rect)>::new, |v| {
                    *v = measured_acc_rects
                });
                if need_acc_shuttle_init {
                    ui.request_repaint();
                }

                // 拖拽分组辅助投放区（位于 Accounts 块下方）。
                if self.account_groups.is_empty() {
                    if active_account_drag.is_some() {
                        let was_drop_hovered = ui.local("new-group-drop-hov", || false);
                        let drop_t = ui.animate_with(
                            "new-group-drop-t",
                            if was_drop_hovered { 1.0 } else { 0.0 },
                            motion::fast(),
                        );
                        let reveal = motion::enter_on_change(
                            ui,
                            "new-group-drop-reveal",
                            true,
                            0.0,
                            motion::fast(),
                            self.reduced_motion,
                        );
                        let dy = motion::settle_offset(4.0, reveal, self.reduced_motion);
                        let idle_bg =
                            pane_bg.mix(t.foreground, if t.is_dark() { 0.05 } else { 0.03 });
                        let bg = idle_bg.mix(drop_ring_bg, drop_t);
                        let border = t.border.mix(t.accent, 0.35 + 0.65 * drop_t);
                        let (_, zone_resp) = ui
                            .row()
                            .w_fill()
                            .mt(6)
                            .px(10)
                            .py(8)
                            .gap(6)
                            .center()
                            .rounded(8)
                            .border(1, border)
                            .bg(bg)
                            .opacity(reveal)
                            .offset(0.0, dy)
                            .children_with_response(|ui| {
                                let color = t.muted_foreground.mix(t.accent, drop_t);
                                ui.icon(IconName::Layers).size(13).text_color(color);
                                ui.text(if drop_t > 0.5 {
                                    "松手新建分组并移入"
                                } else {
                                    "拖放到此处新建分组"
                                })
                                .text_size(11)
                                .font_medium()
                                .text_color(color);
                            });
                        let mut target = ui.drop_target::<DraggedAccount>(&zone_resp);
                        let hovered_now = target.hovered();
                        if hovered_now {
                            actions.hovered_account_target =
                                Some(AccountDropTarget::CreateNewGroup);
                        }
                        if let Some(dragged) = target.drop()
                            && let Some(acc) =
                                self.accounts.iter().find(|a| a.id == dragged.account_id)
                        {
                            actions.create_group_for = Some(Some((acc.id, acc.title_label())));
                        }
                        motion::sync_flag(ui, "new-group-drop-hov", hovered_now);
                    } else {
                        motion::sync_flag(ui, "new-group-drop-hov", false);
                    }
                } else if ungrouped_indices.is_empty()
                    && active_account_drag
                        .as_ref()
                        .is_some_and(|d| d.from_group.is_some())
                {
                    let was_drop_hovered = ui.local("ungrouped-drop-hov", || false);
                    let drop_t = ui.animate_with(
                        "ungrouped-drop-t",
                        if was_drop_hovered { 1.0 } else { 0.0 },
                        motion::fast(),
                    );
                    let reveal = motion::enter_on_change(
                        ui,
                        "ungrouped-zone-reveal",
                        true,
                        0.0,
                        motion::fast(),
                        self.reduced_motion,
                    );
                    let dy = motion::settle_offset(4.0, reveal, self.reduced_motion);
                    let idle_bg = pane_bg.mix(t.foreground, if t.is_dark() { 0.05 } else { 0.03 });
                    let (_, zone_resp) = ui
                        .row()
                        .w_fill()
                        .mt(6)
                        .px(10)
                        .py(8)
                        .gap(5)
                        .center()
                        .rounded(8)
                        .border(1, t.border.mix(t.accent, 0.35 + 0.65 * drop_t))
                        .bg(idle_bg.mix(drop_ring_bg, drop_t))
                        .opacity(reveal)
                        .offset(0.0, dy)
                        .children_with_response(|ui| {
                            let color = t.muted_foreground.mix(t.accent, drop_t);
                            ui.icon(IconName::Close).size(12).text_color(color);
                            ui.text(if drop_t > 0.5 {
                                "松手移出分组"
                            } else {
                                "拖放到此处移出分组"
                            })
                            .text_size(11)
                            .font_medium()
                            .text_color(color);
                        });
                    let mut target = ui.drop_target::<DraggedAccount>(&zone_resp);
                    let hovered_now = target.hovered();
                    if hovered_now {
                        actions.hovered_account_target = Some(AccountDropTarget::Ungrouped);
                    }
                    if let Some(dragged) = target.drop()
                        && dragged.from_group.is_some()
                    {
                        actions.move_account_group = Some((dragged.account_id, None));
                    }
                    motion::sync_flag(ui, "ungrouped-drop-hov", hovered_now);
                } else if ungrouped_indices.is_empty() {
                    motion::sync_flag(ui, "ungrouped-drop-hov", false);
                }

                // 连续文件夹列表：5 项统一标准目录（收件箱～已删除）+ 紧接其后的当前选中邮箱自定义文件夹（无卡片包裹）。
                ui.row().w_fill().px(4).pt(8).pb(6).children(|ui| {
                    ui.separator();
                });
                self.render_folders_continuous_list(
                    ui,
                    selected_account_id,
                    pane_bg,
                    subdued_badge_theme,
                    actions,
                );
            });
        });

        if self.demo_mode {
            self.demo_card(ui);
        }
        ui.separator();
        ui.row()
            .w_fill()
            .px(8)
            .py(6)
            .gap(4)
            .items_center()
            .children(|ui| {
                if ui
                    .button("添加账户")
                    .icon(IconName::Plus)
                    .ghost()
                    .tooltip("添加邮箱账户（支持 QQ / 163 / 126 / Gmail / Outlook / 自定义）")
                    .clicked()
                {
                    actions.open_wizard = true;
                }
                if ui
                    .button("新建分组")
                    .icon(IconName::Layers)
                    .ghost()
                    .icon_only()
                    .tooltip("新建账户分组")
                    .clicked()
                {
                    actions.create_group_for = Some(None);
                }
                ui.spacer();
                if let Some(rel) = self.update_badge_button(ui) {
                    actions.open_update = Some(rel);
                }
                ui.button("设置")
                    .icon(IconName::Settings)
                    .ghost()
                    .icon_only()
                    .action(Command::Settings)
                    .tooltip("设置 (Ctrl+,)");
            });
    }

    /// 折叠态 56px 紧凑图标栏：保留写邮件、账户头像、5 项标准文件夹（及自定义文件夹快捷展开）与设置入口。
    fn sidebar_rail_body_and_footer(
        &mut self,
        ui: &mut Ui<'_>,
        pane_bg: Color,
        has_accounts: bool,
        actions: &mut SidebarFrameActions,
    ) {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum RailFolderKey {
            Role(FolderRole),
            Custom,
        }

        let t = ui.theme();
        let (grouped_indices, ungrouped_indices) =
            partition_accounts_by_group(&self.accounts, &self.account_groups);
        let ordered_account_indices: Vec<usize> = grouped_indices
            .into_iter()
            .flatten()
            .chain(ungrouped_indices)
            .collect();
        let selected_account_id = self.selected_sidebar_account();
        let is_multi_account = self.accounts.len() > 1;

        // 顶部写邮件主按钮（32×32 居中，与顶部 32×32 折叠开关同轴对齐）。
        ui.row().w_fill().pt(2).pb(8).center().children(|ui| {
            motion::animated_action(ui, "rail-compose-btn", false, self.reduced_motion, |ui| {
                ui.button("写邮件")
                    .icon(IconName::Edit)
                    .primary()
                    .icon_only()
                    .action(Command::Compose)
                    .disabled(!has_accounts)
                    .tooltip("写一封新邮件 (Ctrl+N)")
                    .response()
            });
        });

        ui.row().w_fill().px(12).pb(4).children(|ui| {
            ui.separator();
        });

        // 中部可滚动区：账户头像 + 标准目录图标（沿用 Fluent 液态弹性竖条与 140ms 干脆底色淡切）。
        ui.scroll()
            .fill()
            .scrollbar(Scrollbar::Scroll)
            .px(6)
            .pt(4)
            .pb(6)
            .gap(6)
            .children(|ui| {
                // 账户头像区
                let prev_acc_origin = ui.local("sb-rail-acc-origin", Rect::default);
                let prev_acc_rects = ui.local("sb-rail-acc-rects", Vec::<(AccountId, Rect)>::new);
                let acc_shuttle_target = (!self.reduced_motion && prev_acc_origin.w > 0.0)
                    .then(|| {
                        selected_account_id.and_then(|aid| {
                            prev_acc_rects
                                .iter()
                                .find(|(id, r)| *id == aid && r.w > 0.0 && r.h > 0.0)
                                .map(|(_, r)| {
                                    (
                                        aid,
                                        Rect::new(
                                            r.x - prev_acc_origin.x,
                                            r.y - prev_acc_origin.y,
                                            r.w,
                                            r.h,
                                        ),
                                    )
                                })
                        })
                    })
                    .flatten();
                let acc_rail_active = acc_shuttle_target.is_some();
                let mut measured_acc_rects: Vec<(AccountId, Rect)> =
                    Vec::with_capacity(ordered_account_indices.len());

                let (_, acc_stack_resp) = ui.stack().w_fill().children_with_response(|ui| {
                    let acc_rail = ui.key("rail-acc-shuttle", |ui| {
                        if let Some((aid, target_rect)) = acc_shuttle_target {
                            let bar_h = (target_rect.h - 16.0).clamp(14.0, 18.0);
                            let rail_x = target_rect.x + 1.5;
                            let top = target_rect.y + (target_rect.h - bar_h) * 0.5;
                            let bottom = top + bar_h;
                            Some(motion::glide_liquid_rail(
                                ui,
                                "sb-rail-acc-rail",
                                aid,
                                rail_x,
                                top,
                                bottom,
                                self.reduced_motion,
                            ))
                        } else {
                            motion::reset_liquid_rail::<AccountId>(ui, "sb-rail-acc-rail");
                            None
                        }
                    });
                    let acc_rail_dir = acc_rail.map_or(1.0, |(_, _, _, d)| d);
                    let acc_kick_p = match selected_account_id {
                        Some(aid) => motion::fade_on_change(
                            ui,
                            "sb-rail-acc-kick",
                            aid,
                            0.0,
                            motion::popover_in(),
                            self.reduced_motion,
                        ),
                        None => 1.0,
                    };
                    let acc_kick_dy =
                        motion::settle_offset(-2.0 * acc_rail_dir, acc_kick_p, self.reduced_motion);

                    ui.key("rail-acc-items", |ui| {
                        ui.column().w_fill().gap(3).children(|ui| {
                            for &acc_idx in &ordered_account_indices {
                                let acc = &self.accounts[acc_idx];
                                let is_cur = selected_account_id == Some(acc.id);
                                let sync_state = self.account_states.get(&acc.id);
                                let acc_folders = self.folders_of(acc.id);
                                let unread: u32 = acc_folders
                                    .iter()
                                    .filter(|f| {
                                        !matches!(f.role, FolderRole::Junk | FolderRole::Trash)
                                    })
                                    .map(|f| f.unread)
                                    .sum();
                                let has_archive = acc_folders
                                    .iter()
                                    .any(|f| f.role == FolderRole::Archive && f.selectable);
                                let delimiter =
                                    acc_folders.iter().find_map(|f| f.delimiter).unwrap_or('/');
                                let status_color = (!self.demo_mode)
                                    .then_some(sync_state)
                                    .flatten()
                                    .and_then(|s| match s {
                                        AccountSyncState::AuthFailed(_) => Some(t.warning),
                                        AccountSyncState::Error(_) => Some(t.danger),
                                        AccountSyncState::Syncing(_) => Some(t.accent),
                                        _ => None,
                                    });
                                let mut acc_action = None;
                                let tip = if unread > 0 {
                                    format!(
                                        "{}（{unread} 封未读 · 点击打开收件箱）",
                                        acc.title_label()
                                    )
                                } else {
                                    format!("{}（点击打开收件箱）", acc.title_label())
                                };
                                ui.key(("rail-acc", acc.id), |ui| {
                                    let resp = ui
                                        .add(RailAccountButton {
                                            account: acc,
                                            unread,
                                            status_color,
                                            active: is_cur,
                                            rail_active: acc_rail_active,
                                            kick_dy: if is_cur { acc_kick_dy } else { 0.0 },
                                            pane_bg,
                                            reduced_motion: self.reduced_motion,
                                        })
                                        .aria_role(Role::Button)
                                        .aria_label(format!("打开 {} 收件箱", acc.title_label()))
                                        .response();
                                    if resp.rect().w > 0.0 {
                                        measured_acc_rects.push((acc.id, resp.rect()));
                                    }
                                    #[cfg(test)]
                                    actions.account_rects.insert(acc.id, resp.rect());
                                    if !ui.is_dragging() {
                                        ui.tooltip(&resp, tip);
                                    }
                                    if resp.clicked() {
                                        actions.open_inbox_account = Some(acc.id);
                                    }
                                    ui.context_menu(&resp).children(|ui| {
                                        account_menu_items(
                                            ui,
                                            acc,
                                            &self.account_groups,
                                            !has_archive,
                                            &mut acc_action,
                                        );
                                    });
                                });
                                match acc_action {
                                    Some(AccountMenu::SelectForFolders) => {
                                        actions.select_sidebar_account = Some(acc.id);
                                    }
                                    Some(AccountMenu::OpenInbox) => {
                                        actions.open_inbox_account = Some(acc.id);
                                    }
                                    Some(AccountMenu::Sync) => actions.sync_account = Some(acc.id),
                                    Some(AccountMenu::MoveToGroup(gid)) => {
                                        actions.move_account_group = Some((acc.id, gid));
                                    }
                                    Some(AccountMenu::CreateGroupAndAssign) => {
                                        actions.create_group_for =
                                            Some(Some((acc.id, acc.title_label())));
                                    }
                                    Some(AccountMenu::CreateFolder) => {
                                        actions.create_folder_for = Some((acc.id, None, delimiter));
                                    }
                                    Some(AccountMenu::CreateArchive) => {
                                        actions.create_archive_for = Some((acc.id, delimiter));
                                    }
                                    Some(AccountMenu::EditNote) => {
                                        actions.edit_note_account = Some(acc.clone());
                                    }
                                    Some(AccountMenu::Reauth) => {
                                        actions.reauth_account = Some(acc.clone());
                                    }
                                    Some(AccountMenu::Remove) => {
                                        actions.ask_delete = Some((acc.id, acc.title_label()));
                                    }
                                    None => {}
                                }
                            }
                        });
                    });

                    ui.key("rail-acc-overlay", |ui| {
                        if let Some((rx, ry, rh, _)) = acc_rail {
                            ui.row()
                                .absolute()
                                .left(rx)
                                .top(ry)
                                .w(3.0)
                                .h(rh)
                                .rounded(1.5)
                                .bg(t.accent)
                                .children(|_| {});
                        }
                    });
                });

                let acc_origin_now = acc_stack_resp.rect();
                let need_acc_init = !self.reduced_motion
                    && !acc_rail_active
                    && acc_origin_now.w > 0.0
                    && selected_account_id.is_some_and(|aid| {
                        measured_acc_rects
                            .iter()
                            .any(|(id, r)| *id == aid && r.w > 0.0)
                    });
                ui.local_mut("sb-rail-acc-origin", Rect::default, |v| *v = acc_origin_now);
                ui.local_mut("sb-rail-acc-rects", Vec::<(AccountId, Rect)>::new, |v| {
                    *v = measured_acc_rects
                });
                if need_acc_init {
                    ui.request_repaint();
                }

                ui.row().w_fill().px(6).children(|ui| {
                    ui.separator();
                });

                // 标准目录图标区（5 项标准目录 + 有自定义文件夹时的快捷展开图标）
                let extra_folders: Vec<&Folder> = selected_account_id
                    .map(|aid| self.split_account_folders(aid).1)
                    .unwrap_or_default();
                let has_extra_folders = !extra_folders.is_empty();
                let extra_unread: u32 = extra_folders.iter().map(|f| f.unread).sum();
                let active_is_extra = self
                    .folder
                    .is_some_and(|fid| extra_folders.iter().any(|f| f.id == fid));

                let active_folder_key = if is_multi_account {
                    if let Some(role) = self.unified_role {
                        STANDARD_ROLES
                            .contains(&role)
                            .then_some(RailFolderKey::Role(role))
                    } else if active_is_extra {
                        Some(RailFolderKey::Custom)
                    } else {
                        None
                    }
                } else if active_is_extra {
                    Some(RailFolderKey::Custom)
                } else {
                    self.folder
                        .and_then(|fid| self.folder_by_id(fid))
                        .and_then(|f| {
                            STANDARD_ROLES
                                .contains(&f.role)
                                .then_some(RailFolderKey::Role(f.role))
                        })
                };

                let prev_f_origin = ui.local("sb-rail-folder-origin", Rect::default);
                let prev_f_rects =
                    ui.local("sb-rail-folder-rects", Vec::<(RailFolderKey, Rect)>::new);
                let folder_shuttle_target = (!self.reduced_motion && prev_f_origin.w > 0.0)
                    .then(|| {
                        active_folder_key.and_then(|key| {
                            prev_f_rects
                                .iter()
                                .find(|(k, r)| *k == key && r.w > 0.0 && r.h > 0.0)
                                .map(|(_, r)| {
                                    (
                                        key,
                                        Rect::new(
                                            r.x - prev_f_origin.x,
                                            r.y - prev_f_origin.y,
                                            r.w,
                                            r.h,
                                        ),
                                    )
                                })
                        })
                    })
                    .flatten();
                let f_rail_active = folder_shuttle_target.is_some();
                let mut measured_f_rects: Vec<(RailFolderKey, Rect)> =
                    Vec::with_capacity(STANDARD_ROLES.len() + 1);

                let (_, f_stack_resp) = ui.stack().w_fill().children_with_response(|ui| {
                    let folder_rail = ui.key("rail-folder-shuttle", |ui| {
                        if let Some((key, target_rect)) = folder_shuttle_target {
                            let bar_h = (target_rect.h - 14.0).clamp(14.0, 18.0);
                            let rail_x = target_rect.x + 1.5;
                            let top = target_rect.y + (target_rect.h - bar_h) * 0.5;
                            let bottom = top + bar_h;
                            Some(motion::glide_liquid_rail(
                                ui,
                                "sb-rail-folder-rail",
                                key,
                                rail_x,
                                top,
                                bottom,
                                self.reduced_motion,
                            ))
                        } else {
                            motion::reset_liquid_rail::<RailFolderKey>(ui, "sb-rail-folder-rail");
                            None
                        }
                    });
                    let f_rail_dir = folder_rail.map_or(1.0, |(_, _, _, d)| d);
                    let f_kick_p = match active_folder_key {
                        Some(key) => motion::fade_on_change(
                            ui,
                            "sb-rail-folder-kick",
                            key,
                            0.0,
                            motion::popover_in(),
                            self.reduced_motion,
                        ),
                        None => 1.0,
                    };
                    let f_kick_dy =
                        motion::settle_offset(-2.0 * f_rail_dir, f_kick_p, self.reduced_motion);

                    ui.key("rail-folder-items", |ui| {
                        ui.column().w_fill().gap(2).children(|ui| {
                            for role in STANDARD_ROLES {
                                let label = role.label().unwrap_or("文件夹");
                                let single_folder = (!is_multi_account)
                                    .then(|| {
                                        selected_account_id.and_then(|aid| {
                                            self.folders
                                                .iter()
                                                .find(|f| f.account_id == aid && f.role == role)
                                        })
                                    })
                                    .flatten();
                                if !is_multi_account && single_folder.is_none() {
                                    continue;
                                }
                                let unread: u32 = if let Some(f) = single_folder {
                                    f.unread
                                } else {
                                    self.folders
                                        .iter()
                                        .filter(|f| f.role == role)
                                        .map(|f| f.unread)
                                        .sum()
                                };
                                let drafts_total: u32 = if role == FolderRole::Drafts {
                                    if let Some(f) = single_folder {
                                        f.total
                                    } else {
                                        self.folders
                                            .iter()
                                            .filter(|f| f.role == FolderRole::Drafts)
                                            .map(|f| f.total)
                                            .sum()
                                    }
                                } else {
                                    0
                                };
                                let badge = if role == FolderRole::Inbox && unread > 0 {
                                    RailBadge::AccentPill(unread)
                                } else if (role == FolderRole::Drafts && drafts_total > 0)
                                    || unread > 0
                                {
                                    RailBadge::MutedDot
                                } else {
                                    RailBadge::None
                                };
                                let tip = if role == FolderRole::Drafts && drafts_total > 0 {
                                    format!("{label}（{drafts_total} 封）")
                                } else if unread > 0 {
                                    format!("{label}（{unread} 封未读）")
                                } else {
                                    label.to_owned()
                                };
                                let key = RailFolderKey::Role(role);
                                let is_cur = active_folder_key == Some(key);
                                let can_accept_drop = single_folder.is_some_and(|f| {
                                    f.selectable
                                        && ui.drag_payload::<DraggedMessages>().is_some_and(|d| {
                                            d.account_id == f.account_id && d.from_folder != f.id
                                        })
                                });
                                let was_drop_hov = ui
                                    .local(("rail-folder-drop-hov", role), || false)
                                    && can_accept_drop;
                                let drop_t = ui.animate_with(
                                    ("rail-folder-drop-t", role),
                                    if was_drop_hov { 1.0 } else { 0.0 },
                                    motion::fast(),
                                );

                                ui.key(("rail-folder", role), |ui| {
                                    let resp = ui
                                        .add(RailFolderButton {
                                            id_seed: role as u64,
                                            icon: role_icon(role),
                                            badge,
                                            active: is_cur,
                                            rail_active: f_rail_active,
                                            kick_dy: if is_cur { f_kick_dy } else { 0.0 },
                                            drop_t,
                                            pane_bg,
                                            reduced_motion: self.reduced_motion,
                                        })
                                        .aria_role(Role::Link)
                                        .aria_label(label)
                                        .response();
                                    if resp.rect().w > 0.0 {
                                        measured_f_rects.push((key, resp.rect()));
                                    }
                                    #[cfg(test)]
                                    if is_multi_account {
                                        actions.unified_rects.insert(role, resp.rect());
                                    }
                                    if !ui.is_dragging() {
                                        ui.tooltip(&resp, tip);
                                    }
                                    if resp.clicked() {
                                        if let Some(f) = single_folder {
                                            actions.folder = f.id;
                                        } else {
                                            actions.select_unified = Some(role);
                                        }
                                    }
                                    let mut drop_hovered_now = false;
                                    if let Some(f) = single_folder
                                        && f.selectable
                                    {
                                        let mut target = ui.drop_target::<DraggedMessages>(&resp);
                                        drop_hovered_now = target.hovered();
                                        if let Some(dragged) = target.drop()
                                            && dragged.account_id == f.account_id
                                            && dragged.from_folder != f.id
                                        {
                                            actions.dropped_move = Some((dragged.ids, f.id));
                                        }
                                    }
                                    motion::sync_flag(
                                        ui,
                                        ("rail-folder-drop-hov", role),
                                        drop_hovered_now,
                                    );
                                    if unread > 0 {
                                        ui.context_menu(&resp).children(|ui| {
                                            if ui
                                                .menu_item("全部标为已读")
                                                .icon(IconName::Check)
                                                .clicked()
                                            {
                                                if let Some(f) = single_folder {
                                                    actions.folder_ctx_action = Some(
                                                        FolderContextAction::MarkAllSeen(f.id),
                                                    );
                                                } else {
                                                    actions.unified_mark_all_seen = Some(role);
                                                }
                                            }
                                        });
                                    }
                                });
                            }

                            if has_extra_folders {
                                let key = RailFolderKey::Custom;
                                let is_cur = active_folder_key == Some(key);
                                let badge = if extra_unread > 0 {
                                    RailBadge::MutedDot
                                } else {
                                    RailBadge::None
                                };
                                let tip = if extra_unread > 0 {
                                    format!(
                                        "自定义文件夹（{extra_unread} 封未读 · 点击展开侧栏查看）"
                                    )
                                } else {
                                    "自定义文件夹（点击展开侧栏查看）".to_owned()
                                };
                                ui.key("rail-folder-custom", |ui| {
                                    let resp = ui
                                        .add(RailFolderButton {
                                            id_seed: 100,
                                            icon: IconName::Folder,
                                            badge,
                                            active: is_cur,
                                            rail_active: f_rail_active,
                                            kick_dy: if is_cur { f_kick_dy } else { 0.0 },
                                            drop_t: 0.0,
                                            pane_bg,
                                            reduced_motion: self.reduced_motion,
                                        })
                                        .aria_role(Role::Button)
                                        .aria_label("展开侧栏查看自定义文件夹")
                                        .response();
                                    if resp.rect().w > 0.0 {
                                        measured_f_rects.push((key, resp.rect()));
                                    }
                                    if !ui.is_dragging() {
                                        ui.tooltip(&resp, tip);
                                    }
                                    if resp.clicked() {
                                        actions.expand_sidebar = true;
                                    }
                                });
                            }
                        });
                    });

                    ui.key("rail-folder-overlay", |ui| {
                        if let Some((rx, ry, rh, _)) = folder_rail {
                            ui.row()
                                .absolute()
                                .left(rx)
                                .top(ry)
                                .w(3.0)
                                .h(rh)
                                .rounded(1.5)
                                .bg(t.accent)
                                .children(|_| {});
                        }
                    });
                });

                let f_origin_now = f_stack_resp.rect();
                let need_f_init = !self.reduced_motion
                    && !f_rail_active
                    && f_origin_now.w > 0.0
                    && active_folder_key.is_some_and(|key| {
                        measured_f_rects.iter().any(|(k, r)| *k == key && r.w > 0.0)
                    });
                ui.local_mut("sb-rail-folder-origin", Rect::default, |v| {
                    *v = f_origin_now
                });
                ui.local_mut(
                    "sb-rail-folder-rects",
                    Vec::<(RailFolderKey, Rect)>::new,
                    |v| *v = measured_f_rects,
                );
                if need_f_init {
                    ui.request_repaint();
                }
            });

        // 底部快捷工具区（位于底部分隔线之上，保持底部分隔线与展开态严格等高对齐）。
        ui.column()
            .w_fill()
            .items_center()
            .pb(6)
            .gap(2)
            .children(|ui| {
                if self.vault_error.is_some() {
                    let mut warn_th = t;
                    warn_th.foreground = t.warning;
                    if ui.with_theme(warn_th, |ui| {
                        ui.button("凭据文件异常")
                            .icon(IconName::Shield)
                            .ghost()
                            .icon_only()
                            .tooltip("凭据文件无法解密（点击展开侧栏处理）")
                            .clicked()
                    }) {
                        actions.expand_sidebar = true;
                    }
                }
                if self.demo_mode {
                    let mut info_th = t;
                    info_th.foreground = t.accent;
                    if ui.with_theme(info_th, |ui| {
                        ui.button("演示模式")
                            .icon(IconName::Info)
                            .ghost()
                            .icon_only()
                            .tooltip("当前为演示模式（点击展开侧栏添加真实账户或退出）")
                            .clicked()
                    }) {
                        actions.expand_sidebar = true;
                    }
                }
                if let Some(rel) = self.update_badge_button(ui) {
                    actions.open_update = Some(rel);
                }
                if ui
                    .button("添加账户")
                    .icon(IconName::Plus)
                    .ghost()
                    .icon_only()
                    .tooltip("添加邮箱账户（支持 QQ / 163 / 126 / Gmail / Outlook / 自定义）")
                    .clicked()
                {
                    actions.open_wizard = true;
                }
            });

        ui.separator();
        ui.row().w_fill().py(6).center().children(|ui| {
            ui.button("设置")
                .icon(IconName::Settings)
                .ghost()
                .icon_only()
                .action(Command::Settings)
                .tooltip("设置 (Ctrl+,)");
        });
    }

    /// 侧栏收尾：绘制跟随鼠标的拖拽预览卡，并统一兑现本帧延迟收集的状态动作。
    fn finish_sidebar_frame(
        &mut self,
        ui: &mut Ui<'_>,
        active_account_drag: Option<&DraggedAccount>,
        active_group_drag: Option<&DraggedGroup>,
        mut actions: SidebarFrameActions,
    ) {
        // 跟随鼠标的拖拽预览卡片（CPUI 自动将浮层贴在指针旁并穿透事件到底层投放区）。
        if let Some(dragged) = &active_account_drag
            && let Some(acc) = self.accounts.iter().find(|a| a.id == dragged.account_id)
        {
            let enter = motion::enter_on_change(
                ui,
                ("drag-acc-preview", dragged.account_id),
                dragged.account_id,
                0.0,
                motion::fast(),
                self.reduced_motion,
            );
            let lift_dy = motion::settle_offset(4.0, enter, self.reduced_motion);
            let acc_avatar_name = acc.avatar_name().to_owned();
            let acc_email = acc.email.clone();
            let acc_note = acc.normalized_note().map(str::to_owned);
            let target_hint = actions.hovered_account_target.take();
            ui.drag_preview(|ui| {
                let t = ui.theme();
                ui.column()
                    .max_w(224)
                    .px(6)
                    .py(4)
                    .gap(5)
                    .opacity(0.65 + 0.35 * enter)
                    .offset(0.0, lift_dy)
                    .children(|ui| {
                        ui.row().gap(7).items_center().children(|ui| {
                            sender_avatar(ui, &acc_avatar_name, &acc_email, 22.0);
                            ui.column().gap(1).children(|ui| {
                                if let Some(note) = &acc_note {
                                    ui.text(note).text_sm().font_semibold().truncate();
                                    ui.text(&acc_email).text_size(11).muted().truncate();
                                } else {
                                    ui.text(&acc_email).text_sm().font_semibold().truncate();
                                }
                            });
                        });
                        if let Some(hint) = &target_hint {
                            let (icon, label) = match hint {
                                AccountDropTarget::Group(name) => {
                                    (IconName::Layers, format!("移入「{name}」"))
                                }
                                AccountDropTarget::Ungrouped => {
                                    (IconName::Close, "移出分组（未分组）".to_owned())
                                }
                                AccountDropTarget::CreateNewGroup => {
                                    (IconName::Plus, "新建分组并移入…".to_owned())
                                }
                                AccountDropTarget::Reorder {
                                    target_label,
                                    before,
                                } => (
                                    if *before {
                                        IconName::ChevronUp
                                    } else {
                                        IconName::ChevronDown
                                    },
                                    format!(
                                        "移至「{target_label}」{}",
                                        if *before { "上方" } else { "下方" }
                                    ),
                                ),
                            };
                            ui.row()
                                .px(6)
                                .py(2)
                                .gap(4)
                                .items_center()
                                .rounded(4)
                                .bg(t.accent.alpha(if t.is_dark() { 0.22 } else { 0.12 }))
                                .children(|ui| {
                                    ui.icon(icon).size(11).text_color(t.accent);
                                    ui.text(label)
                                        .text_size(11)
                                        .font_semibold()
                                        .text_color(t.accent)
                                        .truncate();
                                });
                        }
                    });
            });
        } else if let Some(dragged) = &active_group_drag
            && let Some(group) = self
                .account_groups
                .iter()
                .find(|g| g.id == dragged.group_id)
        {
            let enter = motion::enter_on_change(
                ui,
                ("drag-grp-preview", dragged.group_id),
                dragged.group_id,
                0.0,
                motion::fast(),
                self.reduced_motion,
            );
            let lift_dy = motion::settle_offset(4.0, enter, self.reduced_motion);
            let group_name = group.name.clone();
            let member_count = self
                .accounts
                .iter()
                .filter(|a| a.group_id == Some(group.id))
                .count();
            ui.drag_preview(|ui| {
                let t = ui.theme();
                ui.row()
                    .max_w(220)
                    .px(6)
                    .py(4)
                    .gap(6)
                    .items_center()
                    .opacity(0.65 + 0.35 * enter)
                    .offset(0.0, lift_dy)
                    .children(|ui| {
                        ui.icon(IconName::Layers).size(14).text_color(t.accent);
                        ui.text(&group_name).text_sm().font_semibold().truncate();
                        ui.text(format!("{member_count} 个邮箱"))
                            .text_size(11)
                            .muted();
                    });
            });
        }

        #[cfg(test)]
        {
            self.sidebar_account_rects = actions.account_rects;
            self.sidebar_group_rects = actions.group_rects;
            self.sidebar_unified_rects = actions.unified_rects;
        }

        if let Some(rel) = actions.open_update {
            self.open_update_dialog(ui, rel);
        }

        if let Some(role) = actions.unified_mark_all_seen {
            self.mark_unified_role_all_seen_with_feedback(ui, role);
        }
        if let Some(role) = actions.select_unified {
            if self.unified_role != Some(role) || self.search_all_folders {
                self.select_unified_role(role);
            }
        } else if let Some(id) = actions.open_inbox_account {
            self.open_account_inbox(id);
        } else if let Some(id) = actions.select_sidebar_account {
            self.sidebar_account = Some(id);
            self.collapsed_accounts.remove(&id);
        }
        if let Some(id) = actions.toggle_folder
            && !self.collapsed_folders.remove(&id)
        {
            self.collapsed_folders.insert(id);
        }
        if actions.select_unified.is_none()
            && actions.open_inbox_account.is_none()
            && Some(actions.folder) != self.folder
            && actions.folder != 0
        {
            self.select_folder(actions.folder);
        }
        if let Some((ids, dest_id)) = actions.dropped_move {
            self.batch_move_to(ui, &ids, dest_id);
        }
        if let Some((acc_id, target_group, ordered_ids)) = actions.reorder_account {
            self.reorder_and_move_account(ui, acc_id, target_group, &ordered_ids);
        } else if let Some((acc_id, target_group)) = actions.move_account_group {
            self.move_account_to_group(ui, acc_id, target_group);
        }
        if let Some(assign_account) = actions.create_group_for {
            self.open_create_group_dialog(ui, assign_account);
        }
        if let Some(group_ev) = actions.group_action {
            self.handle_group_action(ui, group_ev);
        }
        if let Some(ordered_ids) = actions.reorder_groups {
            if let Err(err) = self.store.reorder_account_groups(&ordered_ids) {
                ui.toast(format!("调整分组顺序失败：{err}")).danger();
            } else {
                self.refresh_accounts_and_folders();
            }
        }
        if let Some((acc_id, parent_path, delimiter)) = actions.create_folder_for {
            self.pending_create_folder = Some(CreateFolderState {
                account_id: acc_id,
                parent_path,
                delimiter,
                name: String::new(),
                focus_requested: false,
            });
            ui.open_dialog(CREATE_FOLDER_DIALOG);
        }
        if let Some((acc_id, delimiter)) = actions.create_archive_for
            && let Err(err) = self.create_folder_action(
                ui,
                acc_id,
                "Archive".into(),
                delimiter,
                FolderRole::Archive,
            )
        {
            ui.toast(format!("创建归档文件夹失败：{err}")).danger();
        }
        if let Some(ctx) = actions.folder_ctx_action {
            match ctx {
                FolderContextAction::MarkAllSeen(fid) => {
                    self.mark_folder_all_seen_with_feedback(ui, fid);
                }
                FolderContextAction::CreateSubfolder(parent) => {
                    self.pending_create_folder = Some(CreateFolderState {
                        account_id: parent.account_id,
                        parent_path: Some(parent.path.clone()),
                        delimiter: parent.delimiter.unwrap_or('/'),
                        name: String::new(),
                        focus_requested: false,
                    });
                    ui.open_dialog(CREATE_FOLDER_DIALOG);
                }
                FolderContextAction::Rename(f) => {
                    let delim = f.delimiter.unwrap_or('/');
                    let (prefix, leaf) = match f.path.rsplit_once(delim) {
                        Some((p, l)) => (Some(format!("{p}{delim}")), l.to_owned()),
                        None => (None, f.path.clone()),
                    };
                    self.pending_rename_folder = Some(RenameFolderState {
                        folder_id: f.id,
                        account_id: f.account_id,
                        old_path: f.path,
                        parent_prefix: prefix,
                        new_leaf_name: leaf,
                        focus_requested: false,
                    });
                    ui.open_dialog(RENAME_FOLDER_DIALOG);
                }
                FolderContextAction::Delete(f) => {
                    self.pending_delete_folder = Some(DeleteFolderState {
                        folder_id: f.id,
                        account_id: f.account_id,
                        display_name: f.display_name().to_owned(),
                        path: f.path,
                    });
                    ui.open_dialog(DELETE_FOLDER_DIALOG);
                }
            }
        }
        if let Some(id) = actions.sync_account {
            if self.demo_mode {
                if let Some(msg) = self.fetch_now() {
                    ui.toast(msg);
                }
            } else {
                self.ensure_sync_engine();
                if let Some(engine) = &self.sync_engine {
                    engine.sync_now(Some(id));
                }
            }
        }
        if actions.reset_vault {
            self.pending_reset_vault = true;
            ui.open_dialog(RESET_VAULT_DIALOG);
        }
        if let Some(acc) = actions.edit_note_account {
            self.open_edit_account_note(ui, &acc);
        }
        if let Some(acc) = actions.reauth_account {
            self.open_reauth_for_account(ui, acc);
        }
        if let Some(target) = actions.ask_delete {
            self.pending_delete_account = Some(target);
            ui.open_dialog(DELETE_ACCOUNT_DIALOG);
        }
        if actions.open_wizard {
            self.wizard.open(ui);
        }
        if actions.toggle_sidebar {
            self.toggle_sidebar_collapsed(false);
            ui.request_repaint();
        } else if actions.expand_sidebar {
            self.set_sidebar_collapsed(false, false);
            ui.request_repaint();
        }
    }

    /// 计算单个账户的非噪音未读数（排除垃圾邮件与已删除）。
    fn account_unread_count(&self, account_id: AccountId) -> u32 {
        self.folders
            .iter()
            .filter(|f| {
                f.account_id == account_id
                    && !matches!(f.role, FolderRole::Junk | FolderRole::Trash)
            })
            .map(|f| f.unread)
            .sum()
    }

    /// 顶部 `Accounts` 块当前选中的账户（控制紧接「已删除」下方展示哪个邮箱的自定义/扩展文件夹）。
    fn selected_sidebar_account(&self) -> Option<AccountId> {
        self.sidebar_account
            .filter(|id| self.accounts.iter().any(|a| a.id == *id))
            .or_else(|| {
                self.folder
                    .and_then(|fid| self.folder_by_id(fid))
                    .map(|f| f.account_id)
            })
            .or_else(|| self.accounts.first().map(|a| a.id))
    }

    /// 把单个账户的文件夹按固定 5 项标准目录与「其余扩展/自定义文件夹」拆开（保证零遗漏）。
    fn split_account_folders(&self, account_id: AccountId) -> (Vec<&Folder>, Vec<&Folder>) {
        let acc_folders = self.folders_of(account_id);
        let mut standard = Vec::with_capacity(STANDARD_ROLES.len());
        let mut standard_ids = HashSet::with_capacity(STANDARD_ROLES.len());
        for role in STANDARD_ROLES {
            if let Some(f) = acc_folders.iter().copied().find(|f| f.role == role) {
                standard.push(f);
                standard_ids.insert(f.id);
            }
        }
        let extra = acc_folders
            .into_iter()
            .filter(|f| !standard_ids.contains(&f.id))
            .collect();
        (standard, extra)
    }

    /// 渲染侧栏连续文件夹列表：
    /// 1. 顶部 5 项标准目录（多账户时固定为「全部邮箱」统一聚合，单账户时对应本账户 5 项）；
    /// 2. 直接续接在「已删除」后面渲染当前选中账户自己的扩展与自定义文件夹（无卡片包裹）。
    fn render_folders_continuous_list(
        &self,
        ui: &mut Ui<'_>,
        selected_account_id: Option<AccountId>,
        pane_bg: Color,
        subdued_badge_theme: cpui::Theme,
        actions: &mut SidebarFrameActions,
    ) {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum FolderShuttleKey {
            Unified(FolderRole),
            Folder(FolderId),
        }

        let is_multi_account = self.accounts.len() > 1;
        let mut active_slot = self.unified_role.unwrap_or(FolderRole::Other);
        let active_key = if is_multi_account {
            self.unified_role
                .map(FolderShuttleKey::Unified)
                .or_else(|| self.folder.map(FolderShuttleKey::Folder))
        } else {
            self.folder.map(FolderShuttleKey::Folder)
        };

        let t = ui.theme();
        let prev_origin = ui.local("sb-folder-origin", Rect::default);
        let prev_rects = ui.local("sb-folder-rects", Vec::<(FolderShuttleKey, Rect)>::new);
        let shuttle_target = (!self.reduced_motion && prev_origin.w > 0.0)
            .then(|| {
                active_key.and_then(|key| {
                    prev_rects
                        .iter()
                        .find(|(k, r)| *k == key && r.w > 0.0 && r.h > 0.0)
                        .map(|(_, r)| {
                            (
                                key,
                                Rect::new(r.x - prev_origin.x, r.y - prev_origin.y, r.w, r.h),
                            )
                        })
                })
            })
            .flatten();
        let rail_active = shuttle_target.is_some();
        let hover_tint = t.foreground.alpha(if t.is_dark() { 0.06 } else { 0.045 });
        let active_tint_alpha = if t.is_dark() { 0.22 } else { 0.11 };
        let accent_text_mix = if t.is_dark() { 0.85 } else { 0.92 };
        let mut measured_rects: Vec<(FolderShuttleKey, Rect)> = Vec::new();

        let (_, stack_resp) = ui.stack().w_fill().children_with_response(|ui| {
            let folder_rail = ui.key("folder-shuttle", |ui| {
                if let Some((key, target_rect)) = shuttle_target {
                    let bar_h = (target_rect.h - 12.0).clamp(14.0, 18.0);
                    let rail_x = target_rect.x + 1.5;
                    let top = target_rect.y + (target_rect.h - bar_h) * 0.5;
                    let bottom = top + bar_h;
                    Some(motion::glide_liquid_rail(
                        ui,
                        "sb-folder-rail",
                        key,
                        rail_x,
                        top,
                        bottom,
                        self.reduced_motion,
                    ))
                } else {
                    motion::reset_liquid_rail::<FolderShuttleKey>(ui, "sb-folder-rail");
                    None
                }
            });
            let rail_dir = folder_rail.map_or(1.0, |(_, _, _, d)| d);
            let folder_kick_p = match active_key {
                Some(key) => motion::fade_on_change(
                    ui,
                    "sb-folder-kick",
                    key,
                    0.0,
                    motion::popover_in(),
                    self.reduced_motion,
                ),
                None => 1.0,
            };
            let folder_kick_dy =
                motion::settle_offset(-2.5 * rail_dir, folder_kick_p, self.reduced_motion);

            ui.key("folder-items", |ui| {
                ui.column().w_fill().gap(1).children(|ui| {
                    if is_multi_account {
                        for role in STANDARD_ROLES {
                            let label = role.label().unwrap_or("文件夹");
                            let unread: u32 = self
                                .folders
                                .iter()
                                .filter(|f| f.role == role)
                                .map(|f| f.unread)
                                .sum();
                            let pill = role == FolderRole::Inbox && unread > 0;
                            let subdued = matches!(
                                role,
                                FolderRole::Junk | FolderRole::Trash | FolderRole::Drafts
                            );
                            let badge_text = if role == FolderRole::Drafts {
                                let total: u32 = self
                                    .folders
                                    .iter()
                                    .filter(|f| f.role == FolderRole::Drafts)
                                    .map(|f| f.total)
                                    .sum();
                                (total > 0).then(|| total.to_string())
                            } else if !pill {
                                (unread > 0).then(|| unread.to_string())
                            } else {
                                None
                            };
                            let is_cur = active_slot == role;
                            let sel = ui.animate_with(
                                ("sb-uni-sel", role),
                                if is_cur { 1.0 } else { 0.0 },
                                motion::press(),
                            );
                            let mut item_theme = if subdued { subdued_badge_theme } else { t };
                            item_theme.muted = t.background.alpha(0.0);
                            if sel > 0.01 {
                                item_theme.foreground =
                                    t.foreground.mix(t.accent, sel * accent_text_mix);
                            }
                            let row_bg = if sel > 0.01 {
                                pane_bg.mix(t.accent, active_tint_alpha * sel)
                            } else {
                                pane_bg.alpha(0.0)
                            };
                            let item_dy = if is_cur { folder_kick_dy } else { 0.0 };
                            let mut build_item = |ui: &mut Ui<'_>| {
                                if pill {
                                    let (resp, _) =
                                        ui.stack().w_fill().items_center().children_with_response(
                                            |ui| {
                                                let r = ui
                                                    .sidebar_item(&mut active_slot, role, label)
                                                    .icon(role_icon(role))
                                                    .response();
                                                ui.row()
                                                    .justify_self_end()
                                                    .pr(8)
                                                    .children(|ui| unread_pill(ui, unread));
                                                r
                                            },
                                        );
                                    resp
                                } else {
                                    let mut item = ui
                                        .sidebar_item(&mut active_slot, role, label)
                                        .icon(role_icon(role));
                                    if let Some(b) = &badge_text {
                                        item = item.badge(b);
                                    }
                                    item.response()
                                }
                            };
                            // 始终使用相同外层行结构，保持控件 ID 与测量矩形跨帧稳定；
                            // 140ms 干脆底色淡切 + 图标顺向微弹配合左侧液态弹性竖条。
                            let (resp, wrap_resp) =
                                ui.row()
                                    .w_fill()
                                    .rounded(t.radius_sm)
                                    .bg(row_bg)
                                    .when(!is_cur, |c| c.hover(|s| s.bg(hover_tint)))
                                    .children_with_response(|ui| {
                                        ui.row().w_fill().offset(0.0, item_dy).children(|ui| {
                                            ui.with_theme(item_theme, &mut build_item)
                                        })
                                    });
                            if wrap_resp.rect().w > 0.0 {
                                measured_rects
                                    .push((FolderShuttleKey::Unified(role), wrap_resp.rect()));
                            }
                            #[cfg(test)]
                            actions.unified_rects.insert(role, resp.rect());
                            if unread > 0 {
                                ui.context_menu(&resp).children(|ui| {
                                    if ui.menu_item("全部标为已读").icon(IconName::Check).clicked()
                                    {
                                        actions.unified_mark_all_seen = Some(role);
                                    }
                                });
                            }
                        }
                    } else if let Some(account_id) = selected_account_id {
                        let (standard, _) = self.split_account_folders(account_id);
                        for f in standard {
                            ui.key(("std-folder", f.id), |ui| {
                                let is_cur = actions.folder == f.id;
                                let ev = folder_item(
                                    ui,
                                    f,
                                    &mut actions.folder,
                                    None,
                                    subdued_badge_theme,
                                    pane_bg,
                                    if is_cur { folder_kick_dy } else { 0.0 },
                                );
                                if ev.rect.w > 0.0 {
                                    measured_rects.push((FolderShuttleKey::Folder(f.id), ev.rect));
                                }
                                if let Some((dragged, dest_id)) = ev.dropped {
                                    actions.dropped_move = Some((dragged.ids, dest_id));
                                }
                                if let Some(ctx) = ev.context {
                                    actions.folder_ctx_action = Some(ctx);
                                }
                            });
                        }
                    }

                    // 直接续接在「已删除」后面渲染当前选中邮箱自己的扩展与自定义文件夹（无外层卡片包裹）。
                    if let Some(account_id) = selected_account_id {
                        let (_, extra) = self.split_account_folders(account_id);
                        if !extra.is_empty() {
                            let tree_rows = visible_folder_tree(&extra, &self.collapsed_folders);
                            let mut tree_rects: Vec<(FolderId, Rect)> =
                                Vec::with_capacity(tree_rows.len());
                            self.render_folder_tree_rows(
                                ui,
                                &tree_rows,
                                subdued_badge_theme,
                                pane_bg,
                                folder_kick_dy,
                                &mut tree_rects,
                                actions,
                            );
                            for (fid, rect) in tree_rects {
                                measured_rects.push((FolderShuttleKey::Folder(fid), rect));
                            }
                        }
                    }
                });
            });

            // 液态弹性强调色竖条绘制在顶层（非交互节点，不拦截点击与拖拽）。
            ui.key("folder-rail-overlay", |ui| {
                if let Some((rx, ry, rh, _)) = folder_rail {
                    ui.row()
                        .absolute()
                        .left(rx)
                        .top(ry)
                        .w(3.5)
                        .h(rh)
                        .rounded(1.75)
                        .bg(t.accent)
                        .children(|_| {});
                }
            });
        });

        let origin_now = stack_resp.rect();
        let need_shuttle_init = !self.reduced_motion
            && !rail_active
            && origin_now.w > 0.0
            && active_key
                .is_some_and(|key| measured_rects.iter().any(|(k, r)| *k == key && r.w > 0.0));
        ui.local_mut("sb-folder-origin", Rect::default, |v| *v = origin_now);
        ui.local_mut(
            "sb-folder-rects",
            Vec::<(FolderShuttleKey, Rect)>::new,
            |v| *v = measured_rects,
        );
        if need_shuttle_init {
            ui.request_repaint();
        }

        if is_multi_account
            && active_slot != FolderRole::Other
            && Some(active_slot) != self.unified_role
        {
            actions.select_unified = Some(active_slot);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_folder_tree_rows(
        &self,
        ui: &mut Ui<'_>,
        tree_rows: &[FolderTreeRow<'_>],
        subdued_badge_theme: cpui::Theme,
        pane_bg: Color,
        active_kick_dy: f32,
        measured: &mut Vec<(FolderId, Rect)>,
        actions: &mut SidebarFrameActions,
    ) {
        ui.column().w_fill().children(|ui| {
            for node in tree_rows {
                let f = node.folder;
                let chevron = node
                    .has_children
                    .then(|| self.collapsed_folders.contains(&f.id));
                ui.key(f.id, |ui| {
                    let is_cur = actions.folder == f.id;
                    let ev = folder_tree_row(
                        ui,
                        node,
                        &mut actions.folder,
                        chevron,
                        subdued_badge_theme,
                        pane_bg,
                        if is_cur { active_kick_dy } else { 0.0 },
                    );
                    if ev.rect.w > 0.0 {
                        measured.push((f.id, ev.rect));
                    }
                    if ev.toggled {
                        actions.toggle_folder = Some(f.id);
                    }
                    if let Some((dragged, dest_id)) = ev.dropped {
                        actions.dropped_move = Some((dragged.ids, dest_id));
                    }
                    if let Some(ctx) = ev.context {
                        actions.folder_ctx_action = Some(ctx);
                    }
                });
            }
        });
    }

    /// 渲染顶部邮箱切换卡中的单个账户行（头像 + 名称/邮箱 + 未读数 + 状态点 + 菜单 + 内联同步警告）。
    #[allow(clippy::too_many_arguments)]
    fn render_sidebar_account(
        &self,
        ui: &mut Ui<'_>,
        account: &Account,
        is_active: bool,
        rail_active: bool,
        kick_dy: f32,
        active_account_drag: Option<&DraggedAccount>,
        card_bg: Color,
        actions: &mut SidebarFrameActions,
    ) -> Rect {
        let mut measured_row_rect = Rect::default();
        let sync_state = self.account_states.get(&account.id).cloned();
        let acc_folders = self.folders_of(account.id);
        let account_unread: u32 = acc_folders
            .iter()
            .filter(|f| !matches!(f.role, FolderRole::Junk | FolderRole::Trash))
            .map(|f| f.unread)
            .sum();
        let account_has_archive = acc_folders
            .iter()
            .any(|f| f.role == FolderRole::Archive && f.selectable);
        let account_delimiter = acc_folders.iter().find_map(|f| f.delimiter).unwrap_or('/');
        let is_being_dragged = active_account_drag.is_some_and(|d| d.account_id == account.id);
        let drag_opacity = ui.animate_with(
            ("acc-drag-dim", account.id),
            if is_being_dragged { 0.38 } else { 1.0 },
            motion::fast(),
        );
        ui.key(account.id, |ui| {
            let t = ui.theme();
            let prev_reorder_edge = ui
                .local(("acc-reorder-edge", account.id), || None::<bool>)
                .filter(|_| active_account_drag.is_some());
            if prev_reorder_edge == Some(true) {
                ui.row().w_fill().h(2).bg(t.accent).children(|_| {});
            }
            let (_, acc_block_resp) = ui
                .column()
                .w_fill()
                .opacity(drag_opacity)
                .children_with_response(|ui| {
                    let (action, hdr_rect, full_row_rect) = account_header(
                        ui,
                        account,
                        &self.account_groups,
                        (!self.demo_mode).then_some(sync_state.as_ref()).flatten(),
                        account_unread,
                        is_active,
                        rail_active,
                        kick_dy,
                        self.accounts.len() > 1,
                        !account_has_archive,
                        card_bg,
                        self.reduced_motion,
                    );
                    measured_row_rect = full_row_rect;
                    #[cfg(test)]
                    actions.account_rects.insert(account.id, hdr_rect);
                    #[cfg(not(test))]
                    let _ = hdr_rect;
                    match action {
                        Some(AccountMenu::SelectForFolders) => {
                            actions.select_sidebar_account = Some(account.id);
                        }
                        Some(AccountMenu::OpenInbox) => {
                            actions.open_inbox_account = Some(account.id);
                        }
                        Some(AccountMenu::Sync) => actions.sync_account = Some(account.id),
                        Some(AccountMenu::MoveToGroup(gid)) => {
                            actions.move_account_group = Some((account.id, gid));
                        }
                        Some(AccountMenu::CreateGroupAndAssign) => {
                            actions.create_group_for =
                                Some(Some((account.id, account.title_label())));
                        }
                        Some(AccountMenu::CreateFolder) => {
                            actions.create_folder_for = Some((account.id, None, account_delimiter));
                        }
                        Some(AccountMenu::CreateArchive) => {
                            actions.create_archive_for = Some((account.id, account_delimiter));
                        }
                        Some(AccountMenu::EditNote) => {
                            actions.edit_note_account = Some(account.clone());
                        }
                        Some(AccountMenu::Reauth) => actions.reauth_account = Some(account.clone()),
                        Some(AccountMenu::Remove) => {
                            actions.ask_delete = Some((account.id, account.title_label()));
                        }
                        None => {}
                    }
                    if !self.demo_mode {
                        match &sync_state {
                            Some(AccountSyncState::AuthFailed(msg)) => {
                                let t = ui.theme();
                                ui.row()
                                    .w_fill()
                                    .px(8)
                                    .py(4)
                                    .gap(6)
                                    .items_center()
                                    .bg(t.warning.alpha(0.14))
                                    .children(|ui| {
                                        ui.text(msg)
                                            .text_size(11)
                                            .text_color(t.warning)
                                            .truncate()
                                            .tooltip(msg);
                                        ui.spacer();
                                        if motion::animated_action(
                                            ui,
                                            ("sidebar-reauth", account.id),
                                            false,
                                            self.reduced_motion,
                                            |ui| {
                                                ui.button("重新授权")
                                                    .small()
                                                    .link()
                                                    .tooltip(msg)
                                                    .response()
                                            },
                                        )
                                        .clicked()
                                        {
                                            actions.reauth_account = Some(account.clone());
                                        }
                                    });
                            }
                            Some(AccountSyncState::Error(msg)) => {
                                let t = ui.theme();
                                ui.row()
                                    .w_fill()
                                    .px(8)
                                    .py(4)
                                    .gap(6)
                                    .items_center()
                                    .bg(t.danger.alpha(0.10))
                                    .children(|ui| {
                                        ui.text(msg)
                                            .text_size(11)
                                            .text_color(t.danger)
                                            .truncate()
                                            .tooltip(msg);
                                        ui.spacer();
                                        if motion::animated_action(
                                            ui,
                                            ("sidebar-retry", account.id),
                                            false,
                                            self.reduced_motion,
                                            |ui| {
                                                ui.button("重试")
                                                    .small()
                                                    .link()
                                                    .tooltip(msg)
                                                    .response()
                                            },
                                        )
                                        .clicked()
                                        {
                                            actions.sync_account = Some(account.id);
                                        }
                                    });
                            }
                            _ => {}
                        }
                    }
                });

            if prev_reorder_edge == Some(false) {
                ui.row().w_fill().h(2).bg(t.accent).children(|_| {});
            }

            // 接受拖拽其它邮箱到此邮箱上方或下方：支持组内排序、未分组排序与跨组精确插入。
            let mut acc_target = ui.drop_target::<DraggedAccount>(&acc_block_resp);
            let mut reorder_edge_now = None;
            let live_before = acc_target.pointer_relative().map(|(_, ry)| ry < 0.5);
            if let Some(dragged) = acc_target.payload().cloned()
                && let Some(before) = live_before
                && compute_reordered_account_ids(
                    &self.accounts,
                    dragged.account_id,
                    account.id,
                    account.group_id,
                    before,
                )
                .is_some()
            {
                reorder_edge_now = Some(before);
                if dragged.from_group == account.group_id {
                    actions.hovered_account_target = Some(AccountDropTarget::Reorder {
                        target_label: account.short_label().to_owned(),
                        before,
                    });
                }
            }
            if let Some(dragged) = acc_target.drop() {
                let before = live_before.or(prev_reorder_edge).unwrap_or(false);
                if let Some(next_ids) = compute_reordered_account_ids(
                    &self.accounts,
                    dragged.account_id,
                    account.id,
                    account.group_id,
                    before,
                ) {
                    actions.reorder_account =
                        Some((dragged.account_id, account.group_id, next_ids));
                }
            }
            ui.local_mut(
                ("acc-reorder-edge", account.id),
                || None::<bool>,
                |v| *v = reorder_edge_now,
            );
        });
        measured_row_rect
    }

    pub(crate) fn open_create_group_dialog(
        &mut self,
        ui: &mut Ui<'_>,
        assign_account: Option<(AccountId, String)>,
    ) {
        self.pending_create_group = Some(CreateGroupState {
            name: String::new(),
            assign_account,
            focus_requested: false,
        });
        ui.open_dialog(CREATE_GROUP_DIALOG);
    }

    pub(crate) fn open_rename_group_dialog(&mut self, ui: &mut Ui<'_>, group: &AccountGroup) {
        self.pending_rename_group = Some(RenameGroupState {
            group_id: group.id,
            name: group.name.clone(),
            focus_requested: false,
        });
        ui.open_dialog(RENAME_GROUP_DIALOG);
    }

    fn reorder_and_move_account(
        &mut self,
        ui: &mut Ui<'_>,
        account_id: AccountId,
        target_group: Option<AccountGroupId>,
        ordered_ids: &[AccountId],
    ) {
        let Some(acc) = self.accounts.iter().find(|a| a.id == account_id).cloned() else {
            return;
        };
        let group_changed = acc.group_id != target_group;
        let res = if group_changed {
            self.store
                .move_account_to_group_and_reorder(account_id, target_group, ordered_ids)
        } else {
            self.store.reorder_accounts(ordered_ids)
        };
        if let Err(err) = res {
            ui.toast(format!("调整邮箱顺序失败：{err}")).danger();
            return;
        }
        if group_changed
            && let Some(gid) = target_group
            && self
                .account_groups
                .iter()
                .any(|g| g.id == gid && g.collapsed)
        {
            let _ = self.store.set_account_group_collapsed(gid, false);
        }
        let target_name = target_group.and_then(|gid| {
            self.account_groups
                .iter()
                .find(|g| g.id == gid)
                .map(|g| g.name.clone())
        });
        self.refresh_accounts_and_folders();
        if group_changed {
            match target_name {
                Some(name) => {
                    ui.toast(format!("已将「{}」移入分组「{name}」", acc.short_label()))
                        .success();
                }
                None => {
                    ui.toast(format!("已将「{}」移出分组", acc.short_label()))
                        .success();
                }
            }
        }
    }

    fn move_account_to_group(
        &mut self,
        ui: &mut Ui<'_>,
        account_id: AccountId,
        target_group: Option<AccountGroupId>,
    ) {
        let Some(acc) = self.accounts.iter().find(|a| a.id == account_id).cloned() else {
            return;
        };
        if acc.group_id == target_group {
            return;
        }
        if let Err(err) = self.store.set_account_group(account_id, target_group) {
            ui.toast(format!("移动账户分组失败：{err}")).danger();
            return;
        }
        if let Some(gid) = target_group
            && self
                .account_groups
                .iter()
                .any(|g| g.id == gid && g.collapsed)
        {
            let _ = self.store.set_account_group_collapsed(gid, false);
        }
        let target_name = target_group.and_then(|gid| {
            self.account_groups
                .iter()
                .find(|g| g.id == gid)
                .map(|g| g.name.clone())
        });
        self.refresh_accounts_and_folders();
        match target_name {
            Some(name) => {
                ui.toast(format!("已将「{}」移入分组「{name}」", acc.short_label()))
                    .success();
            }
            None => {
                ui.toast(format!("已将「{}」移出分组", acc.short_label()))
                    .success();
            }
        }
    }

    fn handle_group_action(&mut self, ui: &mut Ui<'_>, action: GroupAction) {
        match action {
            GroupAction::ToggleCollapse(gid) => {
                if let Some(group) = self.account_groups.iter_mut().find(|g| g.id == gid) {
                    let next = !group.collapsed;
                    group.collapsed = next;
                    if let Err(err) = self.store.set_account_group_collapsed(gid, next) {
                        log::warn!("保存分组折叠状态失败：{err}");
                    }
                }
            }
            GroupAction::Rename(group) => {
                self.open_rename_group_dialog(ui, &group);
            }
            GroupAction::MoveUp(gid) => {
                self.shift_account_group(ui, gid, -1);
            }
            GroupAction::MoveDown(gid) => {
                self.shift_account_group(ui, gid, 1);
            }
            GroupAction::ExpandAllAccounts(gid) => {
                for acc in &self.accounts {
                    if acc.group_id == Some(gid) {
                        self.collapsed_accounts.remove(&acc.id);
                    }
                }
            }
            GroupAction::CollapseAllAccounts(gid) => {
                for acc in &self.accounts {
                    if acc.group_id == Some(gid) {
                        self.collapsed_accounts.insert(acc.id);
                    }
                }
            }
            GroupAction::Delete {
                group_id,
                name,
                account_count,
            } => {
                self.pending_delete_group = Some(DeleteGroupState {
                    group_id,
                    name,
                    account_count,
                });
                ui.open_dialog(DELETE_GROUP_DIALOG);
            }
        }
    }

    fn shift_account_group(&mut self, ui: &mut Ui<'_>, gid: AccountGroupId, delta: isize) {
        let mut ids: Vec<AccountGroupId> = self.account_groups.iter().map(|g| g.id).collect();
        let Some(pos) = ids.iter().position(|&id| id == gid) else {
            return;
        };
        let next = pos as isize + delta;
        if next < 0 || next as usize >= ids.len() {
            return;
        }
        ids.swap(pos, next as usize);
        if let Err(err) = self.store.reorder_account_groups(&ids) {
            ui.toast(format!("调整分组顺序失败：{err}")).danger();
        } else {
            self.refresh_accounts_and_folders();
        }
    }

    pub(super) fn open_reauth_for_account(&mut self, ui: &mut Ui<'_>, acc: Account) {
        let (cid, csec) = match self.vault.get(acc.id) {
            Some(Credential::OAuth2 {
                client_id,
                client_secret,
                ..
            }) => (Some(client_id.clone()), client_secret.clone()),
            _ => (None, None),
        };
        self.reauth_dialog.open(ui, acc, cid, csec);
    }

    pub(crate) fn open_edit_account_note(&mut self, ui: &mut Ui<'_>, account: &Account) {
        let current = account.normalized_note().unwrap_or("").to_owned();
        self.pending_edit_note = Some(EditAccountNoteState {
            account_id: account.id,
            email: account.email.clone(),
            had_note: !current.is_empty(),
            note: current,
            focus_requested: false,
        });
        ui.open_dialog(EDIT_ACCOUNT_NOTE_DIALOG);
    }

    pub(super) fn edit_account_note_dialog(&mut self, ui: &mut Ui<'_>) {
        let reduced = self.reduced_motion;
        let render_body = |ui: &mut Ui<'_>,
                           state: &mut EditAccountNoteState,
                           save: &mut bool,
                           clear_note: &mut bool,
                           close_now: &mut bool| {
            let t = ui.theme();
            ui.column().w(400).gap(12).children(|ui| {
                ui.row()
                    .w_fill()
                    .px(10)
                    .py(8)
                    .gap(8)
                    .items_center()
                    .bg(t.muted)
                    .rounded_md()
                    .children(|ui| {
                        ui.icon(IconName::Mail).text_color(t.accent);
                        ui.text(&state.email).font_semibold().truncate();
                    });
                ui.field("备注").children(|ui| {
                    let resp = ui
                        .text_input(&mut state.note)
                        .placeholder("例如：工作邮箱、个人主号（留空则清除备注）")
                        .w_fill()
                        .response();
                    if !state.focus_requested {
                        state.focus_requested = true;
                        ui.focus(&resp);
                    }
                    if resp.submitted() {
                        *save = true;
                    }
                });
                ui.text("备注仅在本地界面展示，不会影响发信时的发件人名称。")
                    .text_sm()
                    .muted();
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    if state.had_note
                        && motion::animated_action(ui, "edit-note-clear", false, reduced, |ui| {
                            ui.button("清除备注").ghost().response()
                        })
                        .clicked()
                    {
                        *clear_note = true;
                    }
                    ui.spacer();
                    if motion::animated_action(ui, "edit-note-cancel", false, reduced, |ui| {
                        ui.button("取消").ghost().response()
                    })
                    .clicked()
                    {
                        *close_now = true;
                    }
                    if motion::animated_action(ui, "edit-note-save", false, reduced, |ui| {
                        ui.button("保存").icon(IconName::Check).primary().response()
                    })
                    .clicked()
                    {
                        *save = true;
                    }
                });
            });
        };

        let Some(mut state) = self.pending_edit_note.take() else {
            motion::render_closing_dialog::<EditAccountNoteState>(
                ui,
                EDIT_ACCOUNT_NOTE_DIALOG,
                |_| "修改账户备注".to_owned(),
                |ui, snap| {
                    let mut dummy = snap.clone();
                    dummy.focus_requested = true;
                    let (mut s, mut c, mut cl) = (false, false, false);
                    render_body(ui, &mut dummy, &mut s, &mut c, &mut cl);
                },
            );
            return;
        };
        let mut save = false;
        let mut clear_note = false;
        let mut close_now = false;

        ui.key(EDIT_ACCOUNT_NOTE_DIALOG, |ui| {
            ui.dialog(EDIT_ACCOUNT_NOTE_DIALOG)
                .title("修改账户备注")
                .children(|ui| {
                    render_body(ui, &mut state, &mut save, &mut clear_note, &mut close_now);
                });
        });
        motion::cache_dialog_snapshot(ui, EDIT_ACCOUNT_NOTE_DIALOG, &state);

        if clear_note {
            state.note.clear();
            save = true;
        }
        if save {
            match self
                .store
                .update_account_note(state.account_id, &state.note)
            {
                Ok(cleaned) => {
                    self.refresh_accounts_and_folders();
                    if cleaned.is_empty() {
                        ui.toast("已清除账户备注").success();
                    } else {
                        ui.toast(format!("已更新账户备注为「{cleaned}」")).success();
                    }
                    ui.close_dialog(EDIT_ACCOUNT_NOTE_DIALOG);
                    ui.request_repaint();
                    return;
                }
                Err(err) => {
                    ui.toast(format!("保存账户备注失败：{err}")).danger();
                }
            }
        }
        if close_now {
            ui.close_dialog(EDIT_ACCOUNT_NOTE_DIALOG);
            ui.request_repaint();
        } else if ui.dialog_dismissed(EDIT_ACCOUNT_NOTE_DIALOG) {
            ui.request_repaint();
        } else {
            self.pending_edit_note = Some(state);
        }
    }

    pub(super) fn delete_account_dialog(&mut self, ui: &mut Ui<'_>) {
        let pending = self.pending_delete_account.clone();
        let spec = pending.as_ref().map(|(_, email)| motion::AlertDialogSpec {
            title: format!("移除账户 {email}？"),
            description: "这将清除该账户在本地缓存的文件夹、邮件以及加密保存的凭据，不会删除邮件服务器上的邮件。".to_owned(),
            confirm: "移除账户".to_owned(),
            cancel: "取消".to_owned(),
            danger: true,
        });
        match motion::retained_alert_dialog(ui, DELETE_ACCOUNT_DIALOG, spec) {
            motion::AlertOutcome::Confirmed => {
                if let Some((id, email)) = self.pending_delete_account.take() {
                    match self.remove_account(id) {
                        Ok(()) => {
                            ui.toast(format!("已移除账户 {email}"));
                        }
                        Err(error) => {
                            ui.toast(format!("移除账户失败：{error}")).danger();
                        }
                    }
                }
            }
            motion::AlertOutcome::Dismissed => {
                self.pending_delete_account = None;
            }
            motion::AlertOutcome::None => {}
        }
    }

    pub(super) fn permanent_delete_dialog(&mut self, ui: &mut Ui<'_>) {
        let spec = self.pending_permanent_delete.as_ref().map(|(_, subject)| {
            let shown_subject = if subject.trim().is_empty() {
                "（无主题）".to_owned()
            } else {
                subject.clone()
            };
            motion::AlertDialogSpec {
                title: "永久删除这封邮件？".to_owned(),
                description: format!("「{shown_subject}」将从本地与服务器彻底删除，无法撤销。"),
                confirm: "永久删除".to_owned(),
                cancel: "取消".to_owned(),
                danger: true,
            }
        });
        match motion::retained_alert_dialog(ui, PERMANENT_DELETE_DIALOG, spec) {
            motion::AlertOutcome::Confirmed => {
                if let Some((id, _)) = self.pending_permanent_delete.take() {
                    self.delete_permanently(ui, id);
                }
            }
            motion::AlertOutcome::Dismissed => {
                self.pending_permanent_delete = None;
            }
            motion::AlertOutcome::None => {}
        }
    }

    pub(super) fn confirm_reset_vault_dialog(&mut self, ui: &mut Ui<'_>) {
        let spec = self.pending_reset_vault.then(|| motion::AlertDialogSpec {
            title: "备份并重置凭据文件？".to_owned(),
            description: "原 vault.bin 会备份到数据目录并清空已保存的账户密码与 OAuth2 令牌，之后需要为各账户重新登录或授权。".to_owned(),
            confirm: "备份并重置".to_owned(),
            cancel: "取消".to_owned(),
            danger: true,
        });
        match motion::retained_alert_dialog(ui, RESET_VAULT_DIALOG, spec) {
            motion::AlertOutcome::Confirmed => {
                self.pending_reset_vault = false;
                match self.backup_and_reset_vault() {
                    Ok(()) => ui
                        .toast("已备份旧凭据并重置，请为账户重新输入密码或授权")
                        .success(),
                    Err(err) => ui.toast(format!("重置凭据文件失败：{err:#}")).danger(),
                };
            }
            motion::AlertOutcome::Dismissed => {
                self.pending_reset_vault = false;
            }
            motion::AlertOutcome::None => {}
        }
    }

    pub(super) fn confirm_rebuild_storage_dialog(&mut self, ui: &mut Ui<'_>) {
        let spec = self.pending_rebuild_storage.then(|| motion::AlertDialogSpec {
            title: "备份旧文件并重建本地数据库？".to_owned(),
            description: "当前受损数据库文件会被备份并新建空白本地缓存，本地未同步草稿不会自动迁移，之后需重新添加或同步账户。".to_owned(),
            confirm: "确认重建".to_owned(),
            cancel: "取消".to_owned(),
            danger: true,
        });
        match motion::retained_alert_dialog(ui, REBUILD_STORAGE_DIALOG, spec) {
            motion::AlertOutcome::Confirmed => {
                self.pending_rebuild_storage = false;
                match self.backup_and_rebuild_storage() {
                    Ok(()) => ui.toast("已备份旧数据库并新建本地库").success(),
                    Err(err) => ui.toast(format!("重建数据库失败：{err:#}")).danger(),
                };
            }
            motion::AlertOutcome::Dismissed => {
                self.pending_rebuild_storage = false;
            }
            motion::AlertOutcome::None => {}
        }
    }

    pub(super) fn confirm_discard_draft_dialog(&mut self, ui: &mut Ui<'_>) {
        let spec = self.pending_discard_draft.as_ref().map(|(_, subject)| {
            let shown = if subject.trim().is_empty() {
                "（无主题草稿）".to_owned()
            } else {
                subject.clone()
            };
            motion::AlertDialogSpec {
                title: "丢弃这封草稿？".to_owned(),
                description: format!("「{shown}」将被立即删除且无法撤销。"),
                confirm: "丢弃草稿".to_owned(),
                cancel: "取消".to_owned(),
                danger: true,
            }
        });
        match motion::retained_alert_dialog(ui, DISCARD_DRAFT_DIALOG, spec) {
            motion::AlertOutcome::Confirmed => {
                if let Some((id, _)) = self.pending_discard_draft.take() {
                    let next = self.next_after_removal(id);
                    if let Err(err) = self.store.delete_draft(id) {
                        ui.toast(format!("丢弃草稿失败：{err:#}")).danger();
                    } else {
                        if self.selected == Some(id) {
                            self.finish_removal(next);
                        } else {
                            self.refresh_folders_and_unread();
                            self.reload_list();
                        }
                        ui.toast("草稿已丢弃");
                    }
                }
            }
            motion::AlertOutcome::Dismissed => {
                self.pending_discard_draft = None;
            }
            motion::AlertOutcome::None => {}
        }
    }

    pub(super) fn batch_permanent_delete_dialog(&mut self, ui: &mut Ui<'_>) {
        let spec =
            self.pending_batch_permanent_delete
                .as_ref()
                .map(|ids| motion::AlertDialogSpec {
                    title: format!("永久删除选中的 {} 封邮件？", ids.len()),
                    description: "这些邮件将从本地与服务器彻底删除，无法撤销。".to_owned(),
                    confirm: "永久删除".to_owned(),
                    cancel: "取消".to_owned(),
                    danger: true,
                });
        match motion::retained_alert_dialog(ui, BATCH_PERMANENT_DELETE_DIALOG, spec) {
            motion::AlertOutcome::Confirmed => {
                if let Some(ids) = self.pending_batch_permanent_delete.take() {
                    self.batch_delete_now(ui, &ids, true);
                }
            }
            motion::AlertOutcome::Dismissed => {
                self.pending_batch_permanent_delete = None;
            }
            motion::AlertOutcome::None => {}
        }
    }

    pub(super) fn create_folder_dialog(&mut self, ui: &mut Ui<'_>) {
        let reduced = self.reduced_motion;
        let render_body = |ui: &mut Ui<'_>,
                           state: &mut CreateFolderState,
                           submit: &mut bool,
                           cancel: &mut bool| {
            let t = ui.theme();
            ui.column().w(380).gap(12).children(|ui| {
                if let Some(parent) = &state.parent_path {
                    ui.row()
                        .w_fill()
                        .px(10)
                        .py(6)
                        .gap(6)
                        .items_center()
                        .bg(t.muted)
                        .rounded_md()
                        .children(|ui| {
                            ui.icon(IconName::Folder).text_color(t.accent);
                            ui.text(format!("上级文件夹：{parent}"))
                                .text_sm()
                                .muted()
                                .truncate();
                        });
                }
                ui.field("文件夹名称").children(|ui| {
                    let resp = ui
                        .text_input(&mut state.name)
                        .placeholder("例如：项目通知、发票归档")
                        .w_fill()
                        .response();
                    if !state.focus_requested {
                        state.focus_requested = true;
                        ui.focus(&resp);
                    }
                    if resp.submitted() {
                        *submit = true;
                    }
                });
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.spacer();
                    if motion::animated_action(ui, "create-folder-cancel", false, reduced, |ui| {
                        ui.button("取消").ghost().response()
                    })
                    .clicked()
                    {
                        *cancel = true;
                    }
                    if motion::animated_action(ui, "create-folder-confirm", false, reduced, |ui| {
                        ui.button("创建")
                            .icon(IconName::FolderPlus)
                            .primary()
                            .disabled(state.name.trim().is_empty())
                            .response()
                    })
                    .clicked()
                    {
                        *submit = true;
                    }
                });
            });
        };

        let Some(mut state) = self.pending_create_folder.take() else {
            motion::render_closing_dialog::<CreateFolderState>(
                ui,
                CREATE_FOLDER_DIALOG,
                |s| {
                    if s.parent_path.is_some() {
                        "新建子文件夹".to_owned()
                    } else {
                        "新建文件夹".to_owned()
                    }
                },
                |ui, snap| {
                    let mut dummy = snap.clone();
                    dummy.focus_requested = true;
                    let (mut sub, mut can) = (false, false);
                    render_body(ui, &mut dummy, &mut sub, &mut can);
                },
            );
            return;
        };
        let mut submit = false;
        let mut cancel = false;
        let title = if state.parent_path.is_some() {
            "新建子文件夹"
        } else {
            "新建文件夹"
        };

        ui.key(CREATE_FOLDER_DIALOG, |ui| {
            ui.dialog(CREATE_FOLDER_DIALOG).title(title).children(|ui| {
                render_body(ui, &mut state, &mut submit, &mut cancel);
            });
        });
        motion::cache_dialog_snapshot(ui, CREATE_FOLDER_DIALOG, &state);

        if submit {
            let leaf = state.name.trim();
            if !leaf.is_empty() {
                let full_path = match &state.parent_path {
                    Some(parent) => format!("{parent}{}{leaf}", state.delimiter),
                    None => leaf.to_owned(),
                };
                match self.create_folder_action(
                    ui,
                    state.account_id,
                    full_path,
                    state.delimiter,
                    FolderRole::Other,
                ) {
                    Ok(()) => {
                        ui.close_dialog(CREATE_FOLDER_DIALOG);
                        ui.request_repaint();
                        return;
                    }
                    Err(err) => {
                        ui.toast(format!("创建文件夹失败：{err}")).danger();
                    }
                }
            }
        }
        if cancel {
            ui.close_dialog(CREATE_FOLDER_DIALOG);
            ui.request_repaint();
        } else if ui.dialog_dismissed(CREATE_FOLDER_DIALOG) {
            ui.request_repaint();
        } else {
            self.pending_create_folder = Some(state);
        }
    }

    pub(super) fn rename_folder_dialog(&mut self, ui: &mut Ui<'_>) {
        let reduced = self.reduced_motion;
        let render_body = |ui: &mut Ui<'_>,
                           state: &mut RenameFolderState,
                           submit: &mut bool,
                           cancel: &mut bool| {
            ui.column().w(380).gap(12).children(|ui| {
                ui.field("新名称").children(|ui| {
                    let resp = ui
                        .text_input(&mut state.new_leaf_name)
                        .placeholder("输入新的文件夹名称")
                        .w_fill()
                        .response();
                    if !state.focus_requested {
                        state.focus_requested = true;
                        ui.focus(&resp);
                    }
                    if resp.submitted() {
                        *submit = true;
                    }
                });
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.spacer();
                    if motion::animated_action(ui, "rename-folder-cancel", false, reduced, |ui| {
                        ui.button("取消").ghost().response()
                    })
                    .clicked()
                    {
                        *cancel = true;
                    }
                    if motion::animated_action(ui, "rename-folder-save", false, reduced, |ui| {
                        ui.button("保存")
                            .icon(IconName::Check)
                            .primary()
                            .disabled(state.new_leaf_name.trim().is_empty())
                            .response()
                    })
                    .clicked()
                    {
                        *submit = true;
                    }
                });
            });
        };

        let Some(mut state) = self.pending_rename_folder.take() else {
            motion::render_closing_dialog::<RenameFolderState>(
                ui,
                RENAME_FOLDER_DIALOG,
                |_| "重命名文件夹".to_owned(),
                |ui, snap| {
                    let mut dummy = snap.clone();
                    dummy.focus_requested = true;
                    let (mut sub, mut can) = (false, false);
                    render_body(ui, &mut dummy, &mut sub, &mut can);
                },
            );
            return;
        };
        let mut submit = false;
        let mut cancel = false;

        ui.key(RENAME_FOLDER_DIALOG, |ui| {
            ui.dialog(RENAME_FOLDER_DIALOG)
                .title("重命名文件夹")
                .children(|ui| {
                    render_body(ui, &mut state, &mut submit, &mut cancel);
                });
        });
        motion::cache_dialog_snapshot(ui, RENAME_FOLDER_DIALOG, &state);

        if submit {
            let leaf = state.new_leaf_name.trim();
            if !leaf.is_empty() {
                let next_path = match &state.parent_prefix {
                    Some(prefix) => format!("{prefix}{leaf}"),
                    None => leaf.to_owned(),
                };
                match self.rename_folder_action(
                    ui,
                    state.folder_id,
                    state.account_id,
                    &state.old_path,
                    &next_path,
                ) {
                    Ok(()) => {
                        ui.close_dialog(RENAME_FOLDER_DIALOG);
                        ui.request_repaint();
                        return;
                    }
                    Err(err) => {
                        ui.toast(format!("重命名文件夹失败：{err}")).danger();
                    }
                }
            }
        }
        if cancel {
            ui.close_dialog(RENAME_FOLDER_DIALOG);
            ui.request_repaint();
        } else if ui.dialog_dismissed(RENAME_FOLDER_DIALOG) {
            ui.request_repaint();
        } else {
            self.pending_rename_folder = Some(state);
        }
    }

    pub(super) fn delete_folder_dialog(&mut self, ui: &mut Ui<'_>) {
        let spec = self.pending_delete_folder.as_ref().map(|state| {
            motion::AlertDialogSpec {
                title: format!("删除文件夹「{}」？", state.display_name),
                description: format!(
                    "路径「{}」及其在本地缓存的邮件记录将被移除，并同步在邮件服务器上删除该文件夹，操作不可撤销。",
                    state.path
                ),
                confirm: "删除文件夹".to_owned(),
                cancel: "取消".to_owned(),
                danger: true,
            }
        });
        match motion::retained_alert_dialog(ui, DELETE_FOLDER_DIALOG, spec) {
            motion::AlertOutcome::Confirmed => {
                if let Some(state) = self.pending_delete_folder.take() {
                    self.delete_folder_action(ui, state.folder_id, state.account_id);
                }
            }
            motion::AlertOutcome::Dismissed => {
                self.pending_delete_folder = None;
            }
            motion::AlertOutcome::None => {}
        }
    }

    pub(super) fn create_group_dialog(&mut self, ui: &mut Ui<'_>) {
        let reduced = self.reduced_motion;
        let render_body = |ui: &mut Ui<'_>,
                           state: &mut CreateGroupState,
                           submit: &mut bool,
                           cancel: &mut bool| {
            let t = ui.theme();
            ui.column().w(380).gap(12).children(|ui| {
                if let Some((_, label)) = &state.assign_account {
                    ui.row()
                        .w_fill()
                        .px(10)
                        .py(6)
                        .gap(6)
                        .items_center()
                        .bg(t.muted)
                        .rounded_md()
                        .children(|ui| {
                            ui.icon(IconName::Mail).text_color(t.accent);
                            ui.text(format!("创建后将把「{label}」移入此分组"))
                                .text_sm()
                                .muted()
                                .truncate();
                        });
                }
                ui.field("分组名称").children(|ui| {
                    let resp = ui
                        .text_input(&mut state.name)
                        .placeholder("例如：工作、个人、客户项目")
                        .w_fill()
                        .response();
                    if !state.focus_requested {
                        state.focus_requested = true;
                        ui.focus(&resp);
                    }
                    if resp.submitted() {
                        *submit = true;
                    }
                });
                ui.text("分组仅用于整理左侧邮箱列表，不会影响邮件服务器。")
                    .text_sm()
                    .muted();
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.spacer();
                    if motion::animated_action(ui, "create-group-cancel", false, reduced, |ui| {
                        ui.button("取消").ghost().response()
                    })
                    .clicked()
                    {
                        *cancel = true;
                    }
                    if motion::animated_action(ui, "create-group-confirm", false, reduced, |ui| {
                        ui.button("创建")
                            .icon(IconName::Layers)
                            .primary()
                            .disabled(state.name.trim().is_empty())
                            .response()
                    })
                    .clicked()
                    {
                        *submit = true;
                    }
                });
            });
        };

        let Some(mut state) = self.pending_create_group.take() else {
            motion::render_closing_dialog::<CreateGroupState>(
                ui,
                CREATE_GROUP_DIALOG,
                |s| {
                    if s.assign_account.is_some() {
                        "新建分组并移入".to_owned()
                    } else {
                        "新建账户分组".to_owned()
                    }
                },
                |ui, snap| {
                    let mut dummy = snap.clone();
                    dummy.focus_requested = true;
                    let (mut sub, mut can) = (false, false);
                    render_body(ui, &mut dummy, &mut sub, &mut can);
                },
            );
            return;
        };
        let mut submit = false;
        let mut cancel = false;
        let title = if state.assign_account.is_some() {
            "新建分组并移入"
        } else {
            "新建账户分组"
        };

        ui.key(CREATE_GROUP_DIALOG, |ui| {
            ui.dialog(CREATE_GROUP_DIALOG).title(title).children(|ui| {
                render_body(ui, &mut state, &mut submit, &mut cancel);
            });
        });
        motion::cache_dialog_snapshot(ui, CREATE_GROUP_DIALOG, &state);

        if submit {
            let trimmed = state.name.trim();
            if !trimmed.is_empty() {
                match self.store.create_account_group(trimmed) {
                    Ok(group) => {
                        let mut assigned = false;
                        if let Some((acc_id, _)) = &state.assign_account {
                            match self.store.set_account_group(*acc_id, Some(group.id)) {
                                Ok(()) => assigned = true,
                                Err(err) => {
                                    ui.toast(format!("已创建分组，但移入账户失败：{err}"))
                                        .danger();
                                }
                            }
                        }
                        self.refresh_accounts_and_folders();
                        if assigned {
                            ui.toast(format!("已创建分组「{}」并移入账户", group.name))
                                .success();
                        } else if state.assign_account.is_none() {
                            ui.toast(format!("已创建分组「{}」", group.name)).success();
                        }
                        ui.close_dialog(CREATE_GROUP_DIALOG);
                        ui.request_repaint();
                        return;
                    }
                    Err(err) => {
                        ui.toast(format!("创建分组失败：{err}")).danger();
                    }
                }
            }
        }
        if cancel {
            ui.close_dialog(CREATE_GROUP_DIALOG);
            ui.request_repaint();
        } else if ui.dialog_dismissed(CREATE_GROUP_DIALOG) {
            ui.request_repaint();
        } else {
            self.pending_create_group = Some(state);
        }
    }

    pub(super) fn rename_group_dialog(&mut self, ui: &mut Ui<'_>) {
        let reduced = self.reduced_motion;
        let render_body = |ui: &mut Ui<'_>,
                           state: &mut RenameGroupState,
                           submit: &mut bool,
                           cancel: &mut bool| {
            ui.column().w(380).gap(12).children(|ui| {
                ui.field("分组名称").children(|ui| {
                    let resp = ui
                        .text_input(&mut state.name)
                        .placeholder("输入新的分组名称")
                        .w_fill()
                        .response();
                    if !state.focus_requested {
                        state.focus_requested = true;
                        ui.focus(&resp);
                    }
                    if resp.submitted() {
                        *submit = true;
                    }
                });
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.spacer();
                    if motion::animated_action(ui, "rename-group-cancel", false, reduced, |ui| {
                        ui.button("取消").ghost().response()
                    })
                    .clicked()
                    {
                        *cancel = true;
                    }
                    if motion::animated_action(ui, "rename-group-save", false, reduced, |ui| {
                        ui.button("保存")
                            .icon(IconName::Check)
                            .primary()
                            .disabled(state.name.trim().is_empty())
                            .response()
                    })
                    .clicked()
                    {
                        *submit = true;
                    }
                });
            });
        };

        let Some(mut state) = self.pending_rename_group.take() else {
            motion::render_closing_dialog::<RenameGroupState>(
                ui,
                RENAME_GROUP_DIALOG,
                |_| "重命名分组".to_owned(),
                |ui, snap| {
                    let mut dummy = snap.clone();
                    dummy.focus_requested = true;
                    let (mut sub, mut can) = (false, false);
                    render_body(ui, &mut dummy, &mut sub, &mut can);
                },
            );
            return;
        };
        let mut submit = false;
        let mut cancel = false;

        ui.key(RENAME_GROUP_DIALOG, |ui| {
            ui.dialog(RENAME_GROUP_DIALOG)
                .title("重命名分组")
                .children(|ui| {
                    render_body(ui, &mut state, &mut submit, &mut cancel);
                });
        });
        motion::cache_dialog_snapshot(ui, RENAME_GROUP_DIALOG, &state);

        if submit {
            let trimmed = state.name.trim();
            if !trimmed.is_empty() {
                match self.store.rename_account_group(state.group_id, trimmed) {
                    Ok(cleaned) => {
                        self.refresh_accounts_and_folders();
                        ui.toast(format!("已将分组重命名为「{cleaned}」")).success();
                        ui.close_dialog(RENAME_GROUP_DIALOG);
                        ui.request_repaint();
                        return;
                    }
                    Err(err) => {
                        ui.toast(format!("重命名分组失败：{err}")).danger();
                    }
                }
            }
        }
        if cancel {
            ui.close_dialog(RENAME_GROUP_DIALOG);
            ui.request_repaint();
        } else if ui.dialog_dismissed(RENAME_GROUP_DIALOG) {
            ui.request_repaint();
        } else {
            self.pending_rename_group = Some(state);
        }
    }

    pub(super) fn delete_group_dialog(&mut self, ui: &mut Ui<'_>) {
        let spec = self.pending_delete_group.as_ref().map(|state| {
            let description = if state.account_count > 0 {
                format!(
                    "该分组下有 {} 个邮箱账户，删除分组不会移除这些邮箱，它们将自动移回「未分组」。",
                    state.account_count
                )
            } else {
                "确认删除这个空分组？".to_owned()
            };
            motion::AlertDialogSpec {
                title: format!("删除分组「{}」？", state.name),
                description,
                confirm: "删除分组".to_owned(),
                cancel: "取消".to_owned(),
                danger: true,
            }
        });
        match motion::retained_alert_dialog(ui, DELETE_GROUP_DIALOG, spec) {
            motion::AlertOutcome::Confirmed => {
                if let Some(state) = self.pending_delete_group.take() {
                    match self.store.delete_account_group(state.group_id) {
                        Ok(()) => {
                            self.refresh_accounts_and_folders();
                            ui.toast(format!("已删除分组「{}」", state.name)).success();
                        }
                        Err(err) => {
                            ui.toast(format!("删除分组失败：{err}")).danger();
                        }
                    }
                }
            }
            motion::AlertOutcome::Dismissed => {
                self.pending_delete_group = None;
            }
            motion::AlertOutcome::None => {}
        }
    }

    pub(super) fn any_main_dialog_open(&self, ui: &Ui<'_>) -> bool {
        self.wizard.is_open()
            || ui.is_dialog_open(crate::settings::DIALOG_KEY)
            || ui.is_dialog_open(crate::reauth::DIALOG_KEY)
            || ui.is_dialog_open(EDIT_ACCOUNT_NOTE_DIALOG)
            || ui.is_dialog_open(DELETE_ACCOUNT_DIALOG)
            || ui.is_dialog_open(PERMANENT_DELETE_DIALOG)
            || ui.is_dialog_open(BATCH_PERMANENT_DELETE_DIALOG)
            || ui.is_dialog_open(CREATE_FOLDER_DIALOG)
            || ui.is_dialog_open(RENAME_FOLDER_DIALOG)
            || ui.is_dialog_open(DELETE_FOLDER_DIALOG)
            || ui.is_dialog_open(CREATE_GROUP_DIALOG)
            || ui.is_dialog_open(RENAME_GROUP_DIALOG)
            || ui.is_dialog_open(DELETE_GROUP_DIALOG)
            || ui.is_dialog_open(RESET_VAULT_DIALOG)
            || ui.is_dialog_open(REBUILD_STORAGE_DIALOG)
            || ui.is_dialog_open(DISCARD_DRAFT_DIALOG)
            || ui.is_dialog_open(DANGEROUS_ATTACHMENT_DIALOG)
            || ui.is_dialog_open(CONFIRM_LINK_DIALOG)
    }
}

/// 计算侧栏账户下可见的文件夹树节点，支持按分隔符折叠自定义子文件夹。
pub(super) fn visible_folder_tree<'a>(
    folders: &[&'a Folder],
    collapsed: &HashSet<FolderId>,
) -> Vec<FolderTreeRow<'a>> {
    let path_to_idx: HashMap<&str, usize> = folders
        .iter()
        .enumerate()
        .map(|(i, f)| (f.path.as_str(), i))
        .collect();
    // 父文件夹：沿路径逐级向上找最近一个存在的文件夹（中间层缺失时挂到更上一级）。
    // 父路径总比自己短，不会成环。
    let parent_of = |f: &Folder| -> Option<usize> {
        if f.role != FolderRole::Other {
            return None;
        }
        let delim = f.delimiter?;
        let mut path = f.path.as_str();
        while let Some((parent, _)) = path.rsplit_once(delim) {
            if let Some(&i) = path_to_idx.get(parent) {
                return Some(i);
            }
            path = parent;
        }
        None
    };

    // 按传入顺序（角色、路径）建树，再先序遍历：子文件夹紧跟在父文件夹之后。
    // 不能直接用排序后的平铺列表：「工作 备份」会排进「工作」与「工作/项目A」之间，
    // INBOX 的子文件夹也会被排到系统文件夹后面。
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); folders.len()];
    let mut roots = Vec::new();
    for (i, f) in folders.iter().enumerate() {
        match parent_of(f) {
            Some(p) if p != i => children[p].push(i),
            _ => roots.push(i),
        }
    }

    struct Walk<'w, 'a> {
        folders: &'w [&'a Folder],
        children: &'w [Vec<usize>],
        collapsed: &'w HashSet<FolderId>,
        /// 从顶层到当前父文件夹，每一级“下面还有后续兄弟”的标记。
        open: Vec<bool>,
        out: Vec<FolderTreeRow<'a>>,
    }
    impl<'a> Walk<'_, 'a> {
        fn visit(&mut self, idx: usize, last: bool) {
            let f = self.folders[idx];
            let children = self.children;
            let kids = &children[idx];
            self.out.push(FolderTreeRow {
                folder: f,
                depth: self.open.len(),
                has_children: !kids.is_empty(),
                last,
                // 顶层那一级没有连线列，从第 1 级开始。
                rails: self.open.iter().skip(1).copied().collect(),
            });
            if kids.is_empty() || self.collapsed.contains(&f.id) {
                return;
            }
            self.open.push(!last);
            for (n, &child) in kids.iter().enumerate() {
                self.visit(child, n + 1 == kids.len());
            }
            self.open.pop();
        }
    }

    let mut walk = Walk {
        folders,
        children: &children,
        collapsed,
        open: Vec::new(),
        out: Vec::with_capacity(folders.len()),
    };
    let count = roots.len();
    for (n, &root) in roots.iter().enumerate() {
        walk.visit(root, n + 1 == count);
    }
    walk.out
}

/// 文件夹右键菜单动作。
pub(super) enum FolderContextAction {
    MarkAllSeen(FolderId),
    CreateSubfolder(Folder),
    Rename(Folder),
    Delete(Folder),
}

/// 侧栏文件夹行一帧内的交互结果。
#[derive(Default)]
pub(super) struct FolderRowEvents {
    pub(super) toggled: bool,
    pub(super) dropped: Option<(DraggedMessages, FolderId)>,
    pub(super) context: Option<FolderContextAction>,
    pub(super) rect: Rect,
}

/// 侧栏文件夹树的一行：祖先竖线 + 接到父文件夹的拐角 + 文件夹项；展开的父文件夹从图标下方伸出竖线。
#[allow(clippy::too_many_arguments)]
pub(super) fn folder_tree_row(
    ui: &mut Ui<'_>,
    node: &FolderTreeRow<'_>,
    current: &mut FolderId,
    chevron: Option<bool>,
    subdued: cpui::Theme,
    pane_bg: Color,
    kick_dy: f32,
) -> FolderRowEvents {
    let t = ui.theme();
    let line = t.border;
    // 竖线落在文件夹图标正中的下方（取整到像素，避免半像素发虚）。
    let icon = t.font_size + 2.0;
    let line_x = (SIDEBAR_ITEM_PAD + icon / 2.0 - 0.5).round();
    let mut events = FolderRowEvents::default();
    ui.row().w_fill().children(|ui| {
        for &through in &node.rails {
            ui.row().w(TREE_INDENT).self_stretch().children(|ui| {
                if through {
                    ui.row().ml(line_x).w(1).h_fill().bg(line).children(|_| {});
                }
            });
        }
        if node.depth > 0 {
            // ├ / └：竖线从行顶往下（最后一个子项只到行中线），横线从竖线接到本行文件夹的左缘。
            ui.stack().w(TREE_INDENT).self_stretch().children(|ui| {
                ui.column().w_fill().h_fill().children(|ui| {
                    ui.row().ml(line_x).w(1).h_fill().bg(line).children(|_| {});
                    if node.last {
                        ui.row().h_fill().children(|_| {});
                    }
                });
                ui.row().w_fill().h_fill().items_center().children(|ui| {
                    ui.row().ml(line_x).w_fill().h(1).bg(line).children(|_| {});
                });
            });
        }
        ui.stack().w_fill().children(|ui| {
            ui.column().w_fill().pb(1).children(|ui| {
                events = folder_item(ui, node.folder, current, chevron, subdued, pane_bg, kick_dy);
            });
            if chevron == Some(false) {
                // 展开的父文件夹：从图标下方一路画到行底，接上第一个子项的连线。
                ui.column().w_fill().h_fill().children(|ui| {
                    ui.row().h_fill().children(|_| {});
                    ui.column().w_fill().h_fill().pt(icon / 2.0).children(|ui| {
                        ui.row().ml(line_x).w(1).h_fill().bg(line).children(|_| {});
                    });
                });
            }
        });
    });
    events
}

/// 文件夹项：图标 + 名称 + 未读数 + 拖拽投放目标 + 右键管理菜单。
#[allow(clippy::too_many_arguments)]
pub(super) fn folder_item(
    ui: &mut Ui<'_>,
    f: &Folder,
    current: &mut FolderId,
    chevron: Option<bool>,
    subdued: cpui::Theme,
    pane_bg: Color,
    kick_dy: f32,
) -> FolderRowEvents {
    let name = f.display_name();
    // 收件箱未读用高辨识度的强调色徽标；草稿箱展示草稿总数；垃圾邮件 / 已删除的未读弱化对比度。
    let pill = f.role == FolderRole::Inbox && f.unread > 0;
    let count_badge = if f.role == FolderRole::Drafts {
        (f.total > 0).then_some(f.total)
    } else if !pill && f.unread > 0 {
        Some(f.unread)
    } else {
        None
    };
    let dim = matches!(
        f.role,
        FolderRole::Junk | FolderRole::Trash | FolderRole::Drafts
    ) && count_badge.is_some();
    let base_t = ui.theme();
    let is_selected = *current == f.id;
    let sel = ui.animate_with(
        ("folder-item-sel", f.id),
        if is_selected { 1.0 } else { 0.0 },
        motion::press(),
    );
    let accent = base_t.accent;
    let accent_text_mix = if base_t.is_dark() { 0.85 } else { 0.92 };
    let mut theme = if dim { subdued } else { base_t };
    theme.muted = base_t.background.alpha(0.0);
    if sel > 0.01 {
        theme.foreground = base_t.foreground.mix(accent, sel * accent_text_mix);
    }
    let active_tint_alpha = if base_t.is_dark() { 0.22 } else { 0.11 };
    let sel_bg = if sel > 0.01 {
        pane_bg.mix(accent, active_tint_alpha * sel)
    } else {
        pane_bg.alpha(0.0)
    };
    let hover_tint = base_t
        .foreground
        .alpha(if base_t.is_dark() { 0.06 } else { 0.045 });
    let mut events = FolderRowEvents::default();
    let is_system = matches!(
        f.role,
        FolderRole::Inbox
            | FolderRole::Sent
            | FolderRole::Drafts
            | FolderRole::Trash
            | FolderRole::Junk
    );
    let can_accept_msg_drop = f.selectable
        && ui
            .drag_payload::<DraggedMessages>()
            .is_some_and(|d| d.account_id == f.account_id && d.from_folder != f.id);
    let was_drop_hovered = ui.local(("folder-drop-hov", f.id), || false) && can_accept_msg_drop;
    let drop_t = ui.animate_with(
        ("folder-drop-t", f.id),
        if was_drop_hovered { 1.0 } else { 0.0 },
        motion::fast(),
    );
    let drop_ring_bg = accent.alpha(if base_t.is_dark() { 0.20 } else { 0.12 });

    let (_, container_resp) = ui.with_theme(theme, |ui| {
        ui.column()
            .w_fill()
            .rounded(base_t.radius_sm)
            .bg(if drop_t > 0.01 {
                drop_ring_bg.alpha(drop_ring_bg.a * drop_t)
            } else {
                sel_bg
            })
            .when(!is_selected && drop_t <= 0.01, |c| {
                c.hover(|s| s.bg(hover_tint))
            })
            .when(drop_t > 0.01, |c| c.border(1, accent.alpha(drop_t)))
            .children_with_response(|ui| {
                ui.row().w_fill().offset(0.0, kick_dy).children(|ui| {
                    let Some(collapsed) = chevron else {
                        if pill {
                            ui.stack().w_fill().items_center().children(|ui| {
                                ui.sidebar_item(current, f.id, name).icon(folder_icon(f));
                                ui.row()
                                    .justify_self_end()
                                    .pr(8)
                                    .children(|ui| unread_pill(ui, f.unread));
                            });
                        } else {
                            let mut item =
                                ui.sidebar_item(current, f.id, name).icon(folder_icon(f));
                            if let Some(n) = count_badge {
                                item = item.badge(n);
                            }
                            let _ = item.response();
                        }
                        return;
                    };
                    // 有子文件夹：sidebar_item 只画图标与选中底色（无障碍名称照旧），名称、折叠箭头、
                    // 未读数叠在上层一行，箭头紧跟名称；名称过长时先截断名称，箭头始终可见。
                    let t = ui.theme();
                    let text_x = SIDEBAR_ITEM_PAD * 2.0 + t.font_size + 2.0;
                    ui.stack().w_fill().items_center().children(|ui| {
                        ui.sidebar_item(current, f.id, "")
                            .icon(folder_icon(f))
                            .aria_label(name);
                        ui.row()
                            .w_fill()
                            .pl(text_x)
                            .pr(8)
                            .gap(2)
                            .items_center()
                            .children(|ui| {
                                ui.text(name).text_color(t.foreground).truncate();
                                let (icon, tip) = if collapsed {
                                    (IconName::ChevronRight, "展开子文件夹")
                                } else {
                                    (IconName::ChevronDown, "收起子文件夹")
                                };
                                let mut tiny = t;
                                tiny.control_height_sm = TREE_CHEVRON_W;
                                events.toggled = ui.with_theme(tiny, |ui| {
                                    ui.button(format!("{tip} {name}"))
                                        .icon(icon)
                                        .small()
                                        .ghost()
                                        .icon_only()
                                        .tooltip(tip)
                                        .clicked()
                                });
                                ui.spacer();
                                if pill {
                                    unread_pill(ui, f.unread);
                                } else if f.unread > 0 {
                                    ui.text(f.unread).text_sm().muted();
                                }
                            });
                    });
                });
            })
    });

    events.rect = container_resp.rect();
    // 支持把列表中的单封/多封邮件拖放到该文件夹。
    let mut hovered_now = false;
    if f.selectable {
        let mut target = ui.drop_target::<DraggedMessages>(&container_resp);
        hovered_now = target.hovered();
        if let Some(dragged) = target.drop()
            && dragged.account_id == f.account_id
            && dragged.from_folder != f.id
        {
            events.dropped = Some((dragged, f.id));
        }
    }
    motion::sync_flag(ui, ("folder-drop-hov", f.id), hovered_now);

    ui.context_menu(&container_resp).children(|ui| {
        if f.unread > 0 && ui.menu_item("全部标为已读").icon(IconName::Check).clicked() {
            events.context = Some(FolderContextAction::MarkAllSeen(f.id));
        }
        if ui
            .menu_item("新建子文件夹…")
            .icon(IconName::FolderPlus)
            .clicked()
        {
            events.context = Some(FolderContextAction::CreateSubfolder(f.clone()));
        }
        if !is_system {
            ui.menu_separator();
            if ui.menu_item("重命名…").icon(IconName::Edit).clicked() {
                events.context = Some(FolderContextAction::Rename(f.clone()));
            }
            if ui
                .menu_item("删除文件夹…")
                .icon(IconName::Trash)
                .danger()
                .clicked()
            {
                events.context = Some(FolderContextAction::Delete(f.clone()));
            }
        }
    });

    events
}

/// 收件箱未读数的强调色圆角徽标。
pub(super) fn unread_pill(ui: &mut Ui<'_>, unread: u32) {
    let t = ui.theme();
    let accent = t.accent;
    ui.row()
        .px(6)
        .py(1)
        .rounded_full()
        .bg(accent.alpha(if t.is_dark() { 0.26 } else { 0.14 }))
        .children(|ui| {
            ui.text(unread)
                .text_size(11)
                .font_semibold()
                .tabular_nums(true)
                .text_color(accent);
        });
}

/// 侧栏账户标题右侧的同步状态指示点（绿 = IDLE 在线，蓝 = 同步中，红 = 同步异常）。
///
/// 仅在状态切换时做 160ms 平滑色值过渡，稳态 0% CPU（不做持续呼吸闪烁）。
pub(super) fn account_status_dot(ui: &mut Ui<'_>, account_id: AccountId, state: &AccountSyncState) {
    let (target_ok, target_sync, target_err, tip) = match state {
        AccountSyncState::Idle => (0.0, 0.0, 0.0, String::new()),
        AccountSyncState::Listening => (1.0, 0.0, 0.0, "实时推送已连接（IMAP IDLE）".to_owned()),
        AccountSyncState::Syncing(msg) => (0.0, 1.0, 0.0, msg.clone()),
        AccountSyncState::AuthFailed(msg) => (0.0, 0.0, 1.0, format!("需要重新授权：{msg}")),
        AccountSyncState::Error(msg) => (0.0, 0.0, 1.0, format!("同步异常：{msg}")),
    };
    let ok = ui.animate_with(("sync-dot-ok", account_id), target_ok, motion::fast());
    let sync = ui.animate_with(("sync-dot-sync", account_id), target_sync, motion::fast());
    let err = ui.animate_with(("sync-dot-err", account_id), target_err, motion::fast());
    let alpha = (ok + sync + err).clamp(0.0, 1.0);
    if alpha < 0.01 {
        return;
    }

    let t = ui.theme();
    // 按当前权重在 success / accent / danger 间平滑混色。
    let color = Color {
        r: (t.success.r * ok + t.accent.r * sync + t.danger.r * err) / alpha,
        g: (t.success.g * ok + t.accent.g * sync + t.danger.g * err) / alpha,
        b: (t.success.b * ok + t.accent.b * sync + t.danger.b * err) / alpha,
        a: alpha,
    };

    let dot = ui.canvas(10, 10).aria_label(&tip).paint(|p| {
        p.rounded(Rect::new(1.5, 1.5, 7.0, 7.0), 3.5, color);
    });
    if !tip.is_empty() {
        ui.tooltip_with(&dot, tip);
    }
}

/// 侧栏固定展示的 5 项标准目录。
const STANDARD_ROLES: [FolderRole; 5] = [
    FolderRole::Inbox,
    FolderRole::Drafts,
    FolderRole::Sent,
    FolderRole::Junk,
    FolderRole::Trash,
];

/// 单帧侧栏收集的延迟状态动作，避免在闭包借用 `&self` 期间修改状态。
#[derive(Default)]
struct SidebarFrameActions {
    folder: FolderId,
    select_unified: Option<FolderRole>,
    unified_mark_all_seen: Option<FolderRole>,
    select_sidebar_account: Option<AccountId>,
    open_inbox_account: Option<AccountId>,
    ask_delete: Option<(AccountId, String)>,
    edit_note_account: Option<Account>,
    sync_account: Option<AccountId>,
    toggle_folder: Option<FolderId>,
    reauth_account: Option<Account>,
    create_folder_for: Option<(AccountId, Option<String>, char)>,
    create_archive_for: Option<(AccountId, char)>,
    folder_ctx_action: Option<FolderContextAction>,
    dropped_move: Option<(Vec<MessageId>, FolderId)>,
    move_account_group: Option<(AccountId, Option<AccountGroupId>)>,
    reorder_account: Option<(AccountId, Option<AccountGroupId>, Vec<AccountId>)>,
    reorder_groups: Option<Vec<AccountGroupId>>,
    hovered_account_target: Option<AccountDropTarget>,
    create_group_for: Option<Option<(AccountId, String)>>,
    group_action: Option<GroupAction>,
    reset_vault: bool,
    open_wizard: bool,
    toggle_sidebar: bool,
    expand_sidebar: bool,
    open_update: Option<ReleaseInfo>,
    #[cfg(test)]
    account_rects: HashMap<AccountId, Rect>,
    #[cfg(test)]
    group_rects: HashMap<AccountGroupId, Rect>,
    #[cfg(test)]
    unified_rects: HashMap<FolderRole, Rect>,
}

/// 拖拽邮箱时当前悬停的投放目标提示（用于渲染跟随鼠标卡片的底部上下文徽章）。
enum AccountDropTarget {
    Group(String),
    Ungrouped,
    CreateNewGroup,
    Reorder { target_label: String, before: bool },
}

/// 计算将 `dragged_id` 拖放到 `target_id` 之前（`before = true`）或之后时的新全局账户顺序。
///
/// 仅当目标账户所属分组变化，或该分组内的可见排序确实改变时返回 `Some(next_global_order)`，
/// 避免在视觉上紧邻原位的位置误显示插入指示条。
pub(super) fn compute_reordered_account_ids(
    accounts: &[Account],
    dragged_id: AccountId,
    target_id: AccountId,
    target_group: Option<AccountGroupId>,
    before: bool,
) -> Option<Vec<AccountId>> {
    if dragged_id == target_id {
        return None;
    }
    let dragged_acc = accounts.iter().find(|a| a.id == dragged_id)?;
    if dragged_acc.group_id == target_group {
        let current_group_order: Vec<AccountId> = accounts
            .iter()
            .filter(|a| a.group_id == target_group)
            .map(|a| a.id)
            .collect();
        let mut next_group_order: Vec<AccountId> = current_group_order
            .iter()
            .copied()
            .filter(|&id| id != dragged_id)
            .collect();
        let pos = next_group_order.iter().position(|&id| id == target_id)?;
        next_group_order.insert(if before { pos } else { pos + 1 }, dragged_id);
        if next_group_order == current_group_order {
            return None;
        }
    }
    let mut next_global: Vec<AccountId> = accounts
        .iter()
        .map(|a| a.id)
        .filter(|&id| id != dragged_id)
        .collect();
    let global_pos = next_global.iter().position(|&id| id == target_id)?;
    next_global.insert(if before { global_pos } else { global_pos + 1 }, dragged_id);
    Some(next_global)
}

/// 计算将 `dragged_id` 拖放到 `target_id` 之前（`before = true`）或之后后的新分组顺序；
/// 若顺序未发生变化或目标无效则返回 `None`。
pub(super) fn compute_reordered_group_ids(
    current: &[AccountGroupId],
    dragged_id: AccountGroupId,
    target_id: AccountGroupId,
    before: bool,
) -> Option<Vec<AccountGroupId>> {
    if dragged_id == target_id {
        return None;
    }
    let mut next: Vec<AccountGroupId> = current
        .iter()
        .copied()
        .filter(|&id| id != dragged_id)
        .collect();
    if next.len() == current.len() {
        return None;
    }
    let pos = next.iter().position(|&id| id == target_id)?;
    let insert_at = if before { pos } else { pos + 1 };
    next.insert(insert_at, dragged_id);
    (next != current).then_some(next)
}

/// 将账户列表按分组拆分：返回 `(各分组对应账户下标列表, 未分组账户下标列表)`。
///
/// 若账户的 `group_id` 指向已不存在的分组，自动兜底归入未分组，保证绝不遗漏任何账户。
pub(super) fn partition_accounts_by_group(
    accounts: &[Account],
    groups: &[AccountGroup],
) -> (Vec<Vec<usize>>, Vec<usize>) {
    let group_index: HashMap<AccountGroupId, usize> =
        groups.iter().enumerate().map(|(i, g)| (g.id, i)).collect();
    let mut grouped = vec![Vec::new(); groups.len()];
    let mut ungrouped = Vec::new();
    for (idx, acc) in accounts.iter().enumerate() {
        if let Some(gid) = acc.group_id
            && let Some(&g_idx) = group_index.get(&gid)
        {
            grouped[g_idx].push(idx);
        } else {
            ungrouped.push(idx);
        }
    }
    (grouped, ungrouped)
}

/// 侧栏账户分组标题上的操作。
pub(super) enum GroupAction {
    ToggleCollapse(AccountGroupId),
    Rename(AccountGroup),
    MoveUp(AccountGroupId),
    MoveDown(AccountGroupId),
    ExpandAllAccounts(AccountGroupId),
    CollapseAllAccounts(AccountGroupId),
    Delete {
        group_id: AccountGroupId,
        name: String,
        account_count: usize,
    },
}

/// 可点击的侧栏分组标题按钮（含平滑悬停/按压反馈与无障碍按钮角色）。
struct GroupHeaderButton<'a> {
    group: &'a AccountGroup,
    account_count: usize,
    unread: u32,
    has_active_folder: bool,
    drop_t: f32,
    pane_bg: Color,
    reduced_motion: bool,
}

impl cpui::Widget for GroupHeaderButton<'_> {
    fn show(self, ui: &mut Ui<'_>) -> cpui::Response {
        let t = ui.theme();
        let key = self.group.id;
        let (was_hovered, was_pressed) = motion::read_interaction(ui, ("group-hdr", key));
        let hov = motion::hover_fade(ui, ("group-hdr-hov", key), was_hovered);
        let prs = ui.animate_with(
            ("group-hdr-prs", key),
            if was_pressed { 1.0 } else { 0.0 },
            motion::press(),
        );
        let active_collapsed = self.group.collapsed && self.has_active_folder;
        let active_bg = self
            .pane_bg
            .mix(t.accent, if t.is_dark() { 0.18 } else { 0.10 });
        let hover_bg = self
            .pane_bg
            .mix(t.foreground, if t.is_dark() { 0.08 } else { 0.05 });
        let base_bg = if active_collapsed {
            active_bg
        } else {
            self.pane_bg.alpha(0.0)
        };
        let bg = if hov > 0.01 || prs > 0.01 || active_collapsed {
            let mix_base = if active_collapsed {
                active_bg
            } else {
                self.pane_bg
            };
            mix_base.mix(hover_bg, hov).mix(t.foreground, prs * 0.04)
        } else {
            base_bg
        };
        let chev = if self.group.collapsed {
            IconName::ChevronRight
        } else {
            IconName::ChevronDown
        };
        let icon_color = if active_collapsed {
            t.accent
        } else {
            t.muted_foreground.mix(t.accent, self.drop_t)
        };
        let dy = motion::press_offset(prs * 0.5, self.reduced_motion);

        let (_, resp) = ui
            .row()
            .w_fill()
            .pl(6)
            .pr(4)
            .py(4)
            .gap(5)
            .items_center()
            .rounded(6)
            .bg(bg)
            .offset(0.0, dy)
            .children_with_response(|ui| {
                ui.icon(chev).size(12).text_color(t.muted_foreground);
                ui.icon(IconName::Layers).size(13).text_color(icon_color);
                ui.text(&self.group.name)
                    .text_size(12)
                    .font_semibold()
                    .text_color(t.foreground.alpha(0.84))
                    .truncate();
                if self.account_count > 0 {
                    ui.text(self.account_count)
                        .text_size(11)
                        .muted()
                        .tabular_nums(true);
                }
                ui.spacer();
                if self.drop_t > 0.15 {
                    ui.row()
                        .px(5)
                        .py(1)
                        .rounded_full()
                        .bg(t
                            .accent
                            .alpha((if t.is_dark() { 0.26 } else { 0.14 }) * self.drop_t))
                        .children(|ui| {
                            ui.text("松手移入")
                                .text_size(10)
                                .font_semibold()
                                .text_color(t.accent.alpha(self.drop_t));
                        });
                } else if self.unread > 0 {
                    if self.group.collapsed {
                        unread_pill(ui, self.unread);
                    } else {
                        ui.row()
                            .px(5)
                            .py(1)
                            .rounded_full()
                            .bg(t.foreground.alpha(if t.is_dark() { 0.10 } else { 0.07 }))
                            .children(|ui| {
                                ui.text(self.unread)
                                    .text_size(11)
                                    .font_medium()
                                    .tabular_nums(true)
                                    .muted();
                            });
                    }
                }
            });

        if resp.hovered() && !ui.is_dragging() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        motion::sync_interaction(ui, ("group-hdr", key), &resp);
        resp
    }
}

/// 分组右键菜单与「更多」按钮共用的菜单项。
#[allow(clippy::too_many_arguments)]
fn group_menu_items(
    ui: &mut Ui<'_>,
    group: &AccountGroup,
    account_count: usize,
    can_move_up: bool,
    can_move_down: bool,
    any_member_collapsed: bool,
    any_member_expanded: bool,
    action: &mut Option<GroupAction>,
) {
    if ui.menu_item("重命名分组…").icon(IconName::Edit).clicked() {
        *action = Some(GroupAction::Rename(group.clone()));
    }
    if can_move_up && ui.menu_item("上移分组").icon(IconName::ChevronUp).clicked() {
        *action = Some(GroupAction::MoveUp(group.id));
    }
    if can_move_down
        && ui
            .menu_item("下移分组")
            .icon(IconName::ChevronDown)
            .clicked()
    {
        *action = Some(GroupAction::MoveDown(group.id));
    }
    if account_count > 0 && (any_member_collapsed || any_member_expanded) {
        ui.menu_separator();
        if any_member_collapsed
            && ui
                .menu_item("展开组内账户")
                .icon(IconName::ChevronDown)
                .clicked()
        {
            *action = Some(GroupAction::ExpandAllAccounts(group.id));
        }
        if any_member_expanded
            && ui
                .menu_item("收起组内账户")
                .icon(IconName::ChevronRight)
                .clicked()
        {
            *action = Some(GroupAction::CollapseAllAccounts(group.id));
        }
    }
    ui.menu_separator();
    if ui
        .menu_item("删除分组…")
        .icon(IconName::Trash)
        .danger()
        .clicked()
    {
        *action = Some(GroupAction::Delete {
            group_id: group.id,
            name: group.name.clone(),
            account_count,
        });
    }
}

/// 侧栏账户分组标题行：可点击折叠/展开 + 图层图标 + 组名 + 账户数 + 组内未读汇总 + “更多”菜单。
#[allow(clippy::too_many_arguments)]
fn group_header(
    ui: &mut Ui<'_>,
    group: &AccountGroup,
    account_count: usize,
    unread: u32,
    has_active_folder: bool,
    drop_t: f32,
    can_move_up: bool,
    can_move_down: bool,
    any_member_collapsed: bool,
    any_member_expanded: bool,
    pane_bg: Color,
    reduced_motion: bool,
) -> (Option<GroupAction>, Rect) {
    let mut action = None;
    let mut header_rect = Rect::default();
    let toggle_verb = if group.collapsed { "展开" } else { "收起" };
    let tip = if unread > 0 {
        format!(
            "{}（{account_count} 个邮箱，{unread} 封未读 · 点击{toggle_verb}，拖拽可排序）",
            group.name
        )
    } else {
        format!(
            "{}（{account_count} 个邮箱 · 点击{toggle_verb}，拖拽可排序）",
            group.name
        )
    };

    ui.row()
        .w_fill()
        .items_center()
        .px(2)
        .py(1)
        .gap(2)
        .children(|ui| {
            let header_resp = ui
                .add(GroupHeaderButton {
                    group,
                    account_count,
                    unread,
                    has_active_folder,
                    drop_t,
                    pane_bg,
                    reduced_motion,
                })
                .aria_role(Role::Button)
                .aria_label(format!("{toggle_verb}分组 {}", group.name))
                .response();
            header_rect = header_resp.rect();
            if !ui.is_dragging() {
                ui.tooltip(&header_resp, tip);
            }
            if header_resp.clicked() {
                action = Some(GroupAction::ToggleCollapse(group.id));
            }
            let drag_gid = group.id;
            let _ = ui.drag_source(&header_resp, || DraggedGroup { group_id: drag_gid });
            ui.context_menu(&header_resp).children(|ui| {
                group_menu_items(
                    ui,
                    group,
                    account_count,
                    can_move_up,
                    can_move_down,
                    any_member_collapsed,
                    any_member_expanded,
                    &mut action,
                );
            });

            let trigger = ui
                .button(format!("分组操作 {}", group.name))
                .icon(IconName::More)
                .small()
                .ghost()
                .icon_only()
                .tooltip("分组操作")
                .response();
            ui.dropdown_menu(&trigger).children(|ui| {
                group_menu_items(
                    ui,
                    group,
                    account_count,
                    can_move_up,
                    can_move_down,
                    any_member_collapsed,
                    any_member_expanded,
                    &mut action,
                );
            });
        });

    (action, header_rect)
}

/// 侧栏账户标题上的操作。
pub(super) enum AccountMenu {
    /// 单击：选中该邮箱以切换「已删除」下方展示的自定义文件夹。
    SelectForFolders,
    /// 双击或菜单：直接打开该邮箱的收件箱。
    OpenInbox,
    Sync,
    MoveToGroup(Option<AccountGroupId>),
    CreateGroupAndAssign,
    CreateFolder,
    CreateArchive,
    EditNote,
    Reauth,
    Remove,
}

/// 侧栏 Accounts 块内的可点击账户区（左侧激活条 + 头像 + 备注/邮箱）：单击切换下方自定义文件夹，双击直达该邮箱收件箱，也支持拖拽排序或归组。
struct AccountHeaderButton<'a> {
    account: &'a Account,
    active: bool,
    rail_active: bool,
    kick_dy: f32,
    pane_bg: Color,
    reduced_motion: bool,
}

impl cpui::Widget for AccountHeaderButton<'_> {
    fn show(self, ui: &mut Ui<'_>) -> cpui::Response {
        let t = ui.theme();
        let key = self.account.id;
        let note = self.account.normalized_note();
        let (was_hovered, was_pressed) = motion::read_interaction(ui, ("acc-hdr", key));
        let hov = motion::hover_fade(ui, ("acc-hdr-hov", key), was_hovered);
        let prs = ui.animate_with(
            ("acc-hdr-prs", key),
            if was_pressed { 1.0 } else { 0.0 },
            motion::press(),
        );
        let sel = ui.animate_with(
            ("acc-hdr-sel", key),
            if self.active { 1.0 } else { 0.0 },
            motion::press(),
        );
        // 选中底色交由外层 `account_header` 按 140ms 干脆淡切，按钮内只叠加悬停与按压微透色，
        // 避免与左侧液态弹性竖条抢戏或盖住底色。
        let hover_alpha = hov * if t.is_dark() { 0.07 } else { 0.045 };
        let press_alpha = prs * 0.035;
        let total = (hover_alpha + press_alpha).min(0.14);
        let bg = if total > 0.002 {
            t.foreground.alpha(total)
        } else {
            self.pane_bg.alpha(0.0)
        };
        let dy = motion::press_offset(prs * 0.5, self.reduced_motion) + self.kick_dy;
        let accent = t.accent;
        let reduced = self.reduced_motion;
        let show_local_bar = !self.rail_active;

        let (_, resp) = ui
            .row()
            .w_fill()
            .pl(4)
            .pr(4)
            .py(5)
            .gap(8)
            .items_center()
            .rounded(7)
            .bg(bg)
            .offset(0.0, dy)
            .children_with_response(|ui| {
                ui.canvas(3, 22).paint(|p| {
                    if show_local_bar && sel > 0.01 {
                        let h = if reduced { 18.0 } else { 8.0 + 10.0 * sel };
                        let y = (22.0 - h) * 0.5;
                        p.rounded(Rect::new(0.0, y, 3.0, h), 1.5, accent.alpha(sel));
                    }
                });
                sender_avatar(ui, self.account.avatar_name(), &self.account.email, 24.0);
                ui.column().w_fill().gap(1).children(|ui| {
                    let title_color = t.foreground.mix(accent, sel);
                    if let Some(note) = note {
                        ui.text(note)
                            .text_sm()
                            .font_semibold()
                            .text_color(title_color)
                            .truncate();
                        ui.text(&self.account.email)
                            .text_size(11)
                            .muted()
                            .truncate();
                    } else {
                        ui.text(&self.account.email)
                            .text_sm()
                            .font_medium()
                            .text_color(title_color)
                            .truncate();
                    }
                });
            });

        if resp.hovered() && !ui.is_dragging() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        motion::sync_interaction(ui, ("acc-hdr", key), &resp);
        resp
    }
}

/// 账户右键菜单与「更多」按钮共用的菜单项。
fn account_menu_items(
    ui: &mut Ui<'_>,
    account: &Account,
    groups: &[AccountGroup],
    offer_create_archive: bool,
    action: &mut Option<AccountMenu>,
) {
    if ui.menu_item("打开收件箱").icon(IconName::Inbox).clicked() {
        *action = Some(AccountMenu::OpenInbox);
    }
    if ui.menu_item("立即收取").icon(IconName::Refresh).clicked() {
        *action = Some(AccountMenu::Sync);
    }
    ui.menu_separator();
    if groups.is_empty() {
        if ui.menu_item("移入新分组…").icon(IconName::Layers).clicked() {
            *action = Some(AccountMenu::CreateGroupAndAssign);
        }
    } else {
        ui.submenu("移动到分组")
            .icon(IconName::Layers)
            .children(|ui| {
                for g in groups {
                    let is_current = account.group_id == Some(g.id);
                    let icon = if is_current {
                        IconName::Check
                    } else {
                        IconName::Layers
                    };
                    if ui.menu_item(&g.name).icon(icon).clicked() && !is_current {
                        *action = Some(AccountMenu::MoveToGroup(Some(g.id)));
                    }
                }
                if account.group_id.is_some() {
                    ui.menu_separator();
                    if ui
                        .menu_item("移出分组（未分组）")
                        .icon(IconName::Close)
                        .clicked()
                    {
                        *action = Some(AccountMenu::MoveToGroup(None));
                    }
                }
                ui.menu_separator();
                if ui
                    .menu_item("新建分组并移入…")
                    .icon(IconName::Plus)
                    .clicked()
                {
                    *action = Some(AccountMenu::CreateGroupAndAssign);
                }
            });
    }
    ui.menu_separator();
    if ui
        .menu_item("新建文件夹…")
        .icon(IconName::FolderPlus)
        .clicked()
    {
        *action = Some(AccountMenu::CreateFolder);
    }
    if offer_create_archive
        && ui
            .menu_item("创建「归档」文件夹")
            .icon(IconName::Archive)
            .clicked()
    {
        *action = Some(AccountMenu::CreateArchive);
    }
    if ui.menu_item("修改备注…").icon(IconName::Edit).clicked() {
        *action = Some(AccountMenu::EditNote);
    }
    if ui
        .menu_item("更新密码 / 重新授权…")
        .icon(IconName::Shield)
        .clicked()
    {
        *action = Some(AccountMenu::Reauth);
    }
    ui.menu_separator();
    if ui
        .menu_item("移除账户…")
        .icon(IconName::Trash)
        .danger()
        .clicked()
    {
        *action = Some(AccountMenu::Remove);
    }
}

/// 侧栏 Accounts 块中的单个账户行：左侧激活条 + 头像 + 备注/邮箱 + 未读徽标 + 同步状态点 + “更多”菜单。
#[allow(clippy::too_many_arguments)]
pub(super) fn account_header(
    ui: &mut Ui<'_>,
    account: &Account,
    groups: &[AccountGroup],
    state: Option<&AccountSyncState>,
    unread: u32,
    is_active: bool,
    rail_active: bool,
    kick_dy: f32,
    multi_account: bool,
    offer_create_archive: bool,
    pane_bg: Color,
    reduced_motion: bool,
) -> (Option<AccountMenu>, Rect, Rect) {
    let mut action = None;
    let mut target_rect = Rect::default();
    let note = account.normalized_note();
    let t = ui.theme();
    let sel = ui.animate_with(
        ("acc-row-sel", account.id),
        if is_active { 1.0 } else { 0.0 },
        motion::press(),
    );
    let row_bg = if sel > 0.01 {
        pane_bg.mix(t.accent, (if t.is_dark() { 0.22 } else { 0.11 }) * sel)
    } else {
        pane_bg.alpha(0.0)
    };
    let (_, row_resp) = ui
        .row()
        .w_fill()
        .items_center()
        .pr(4)
        .gap(2)
        .rounded(7)
        .bg(row_bg)
        .children_with_response(|ui| {
            let target_resp = ui
                .add(AccountHeaderButton {
                    account,
                    active: is_active,
                    rail_active,
                    kick_dy,
                    pane_bg,
                    reduced_motion,
                })
                .aria_role(Role::Button)
                .aria_label(if multi_account {
                    format!("选择账户 {}", account.title_label())
                } else {
                    format!("打开 {} 收件箱", account.title_label())
                })
                .response();
            target_rect = target_resp.rect();
            let title_tip = if multi_account {
                match note {
                    Some(note) => format!(
                        "{note} · {}（单击切换自定义文件夹，双击打开该邮箱收件箱，拖拽可排序或归组）",
                        account.email
                    ),
                    None => format!(
                        "{}（单击切换自定义文件夹，双击打开该邮箱收件箱，拖拽可排序或归组）",
                        account.email
                    ),
                }
            } else {
                match note {
                    Some(note) => format!("{note} · {}（点击打开收件箱）", account.email),
                    None => format!("{}（点击打开收件箱）", account.email),
                }
            };
            if !ui.is_dragging() {
                ui.tooltip(&target_resp, title_tip);
            }
            let prev_click = ui.local(("acc-last-click", account.id), || None::<Instant>);
            if target_resp.clicked() {
                if multi_account {
                    let now = Instant::now();
                    let is_double = prev_click.is_some_and(|prev| {
                        now.saturating_duration_since(prev) <= Duration::from_millis(400)
                    });
                    if is_double {
                        ui.local_mut(("acc-last-click", account.id), || None::<Instant>, |v| {
                            *v = None;
                        });
                        action = Some(AccountMenu::OpenInbox);
                    } else {
                        ui.local_mut(("acc-last-click", account.id), || None::<Instant>, |v| {
                            *v = Some(now);
                        });
                        action = Some(AccountMenu::SelectForFolders);
                    }
                } else {
                    action = Some(AccountMenu::OpenInbox);
                }
            }
            let drag_acc = account.id;
            let drag_group = account.group_id;
            let _ = ui.drag_source(&target_resp, || DraggedAccount {
                account_id: drag_acc,
                from_group: drag_group,
            });
            ui.context_menu(&target_resp).children(|ui| {
                account_menu_items(ui, account, groups, offer_create_archive, &mut action);
            });

            if unread > 0 {
                unread_pill(ui, unread);
            }
            if let Some(state) = state {
                account_status_dot(ui, account.id, state);
            }
            let trigger = ui
                .button(format!("账户操作 {}", account.email))
                .icon(IconName::More)
                .small()
                .ghost()
                .icon_only()
                .tooltip("账户操作")
                .response();
            ui.dropdown_menu(&trigger).children(|ui| {
                account_menu_items(ui, account, groups, offer_create_archive, &mut action);
            });
        });
    (action, target_rect, row_resp.rect())
}

/// 紧凑图标栏中文件夹图标右上角的未读提示形态。
#[derive(Clone, Copy)]
enum RailBadge {
    None,
    /// 收件箱未读数：高辨识度微型强调色圆角胶囊（超 99 显示 `99+`）。
    AccentPill(u32),
    /// 其它目录未读/草稿数：克制的 6px 柔和圆点，不抢主视线。
    MutedDot,
}

/// 紧凑图标栏中的账户头像行（居中 24px 圆形头像 + 右上未读点 + 右下同步状态点 + 左侧激活微条）。
struct RailAccountButton<'a> {
    account: &'a Account,
    unread: u32,
    status_color: Option<Color>,
    active: bool,
    rail_active: bool,
    kick_dy: f32,
    pane_bg: Color,
    reduced_motion: bool,
}

impl cpui::Widget for RailAccountButton<'_> {
    fn show(self, ui: &mut Ui<'_>) -> cpui::Response {
        let t = ui.theme();
        let key = self.account.id;
        let (was_hovered, was_pressed) = motion::read_interaction(ui, ("rail-acc-btn", key));
        let hov = motion::hover_fade(ui, ("rail-acc-hov", key), was_hovered);
        let prs = ui.animate_with(
            ("rail-acc-prs", key),
            if was_pressed { 1.0 } else { 0.0 },
            motion::press(),
        );
        let sel = ui.animate_with(
            ("rail-acc-sel", key),
            if self.active { 1.0 } else { 0.0 },
            motion::press(),
        );
        let active_alpha = if t.is_dark() { 0.22 } else { 0.11 };
        let hover_alpha = hov * if t.is_dark() { 0.08 } else { 0.05 };
        let press_alpha = prs * 0.04;
        let bg = if sel > 0.01 {
            self.pane_bg
                .mix(t.accent, active_alpha * sel)
                .mix(t.foreground, (hover_alpha * 0.5 + press_alpha).min(0.10))
        } else if hover_alpha + press_alpha > 0.002 {
            t.foreground.alpha((hover_alpha + press_alpha).min(0.14))
        } else {
            self.pane_bg.alpha(0.0)
        };
        let dy = motion::press_offset(prs * 0.5, self.reduced_motion) + self.kick_dy;
        let accent = t.accent;
        let cutout_bg = if sel > 0.01 {
            self.pane_bg.mix(t.accent, active_alpha * sel)
        } else {
            self.pane_bg
        };
        let show_local_bar = !self.rail_active && sel > 0.01;
        let reduced = self.reduced_motion;

        let (_, resp) = ui
            .stack()
            .w_fill()
            .h(36)
            .center()
            .rounded(7)
            .bg(bg)
            .children_with_response(|ui| {
                if show_local_bar {
                    let h = if reduced { 18.0 } else { 8.0 + 10.0 * sel };
                    ui.row()
                        .absolute()
                        .left(1.5)
                        .top((36.0 - h) * 0.5)
                        .w(3.0)
                        .h(h)
                        .rounded(1.5)
                        .bg(accent.alpha(sel))
                        .children(|_| {});
                }
                ui.stack()
                    .size(28, 28)
                    .center()
                    .offset(0.0, dy)
                    .children(|ui| {
                        sender_avatar(ui, self.account.avatar_name(), &self.account.email, 24.0);
                        if self.unread > 0 {
                            ui.row().absolute().right(0).top(0).children(|ui| {
                                ui.canvas(9, 9).pointer_events_none().paint(move |p| {
                                    p.rounded(Rect::new(0.0, 0.0, 9.0, 9.0), 4.5, cutout_bg);
                                    p.rounded(Rect::new(1.5, 1.5, 6.0, 6.0), 3.0, accent);
                                });
                            });
                        }
                        if let Some(dot_color) = self.status_color {
                            ui.row().absolute().right(0).bottom(0).children(|ui| {
                                ui.canvas(9, 9).pointer_events_none().paint(move |p| {
                                    p.rounded(Rect::new(0.0, 0.0, 9.0, 9.0), 4.5, cutout_bg);
                                    p.rounded(Rect::new(1.5, 1.5, 6.0, 6.0), 3.0, dot_color);
                                });
                            });
                        }
                    });
            });

        if resp.hovered() && !ui.is_dragging() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        motion::sync_interaction(ui, ("rail-acc-btn", key), &resp);
        resp
    }
}

/// 紧凑图标栏中的标准文件夹/自定义文件夹按钮（居中图标 + 角落未读徽标 + 左侧激活微条 + 拖拽投放高亮）。
struct RailFolderButton {
    id_seed: u64,
    icon: IconName,
    badge: RailBadge,
    active: bool,
    rail_active: bool,
    kick_dy: f32,
    drop_t: f32,
    pane_bg: Color,
    reduced_motion: bool,
}

impl cpui::Widget for RailFolderButton {
    fn show(self, ui: &mut Ui<'_>) -> cpui::Response {
        let t = ui.theme();
        let key = self.id_seed;
        let (was_hovered, was_pressed) = motion::read_interaction(ui, ("rail-fld-btn", key));
        let hov = motion::hover_fade(ui, ("rail-fld-hov", key), was_hovered);
        let prs = ui.animate_with(
            ("rail-fld-prs", key),
            if was_pressed { 1.0 } else { 0.0 },
            motion::press(),
        );
        let sel = ui.animate_with(
            ("rail-fld-sel", key),
            if self.active { 1.0 } else { 0.0 },
            motion::press(),
        );
        let accent = t.accent;
        let accent_text_mix = if t.is_dark() { 0.85 } else { 0.92 };
        let active_alpha = if t.is_dark() { 0.22 } else { 0.11 };
        let hover_alpha = hov * if t.is_dark() { 0.08 } else { 0.05 };
        let press_alpha = prs * 0.04;
        let drop_ring_bg = accent.alpha(if t.is_dark() { 0.20 } else { 0.12 });
        let bg = if self.drop_t > 0.01 {
            drop_ring_bg.alpha(drop_ring_bg.a * self.drop_t)
        } else if sel > 0.01 {
            self.pane_bg
                .mix(accent, active_alpha * sel)
                .mix(t.foreground, (hover_alpha * 0.5 + press_alpha).min(0.10))
        } else if hover_alpha + press_alpha > 0.002 {
            t.foreground.alpha((hover_alpha + press_alpha).min(0.14))
        } else {
            self.pane_bg.alpha(0.0)
        };
        let icon_color = t.foreground.mix(accent, sel * accent_text_mix);
        let dy = motion::press_offset(prs * 0.5, self.reduced_motion) + self.kick_dy;
        let show_local_bar = !self.rail_active && sel > 0.01;
        let reduced = self.reduced_motion;
        let cutout_bg = if sel > 0.01 {
            self.pane_bg.mix(accent, active_alpha * sel)
        } else {
            self.pane_bg
        };
        let muted_dot = t.muted_foreground.alpha(0.65);

        let (_, resp) = ui
            .stack()
            .w_fill()
            .h(34)
            .center()
            .rounded(t.radius_sm)
            .bg(bg)
            .when(self.drop_t > 0.01, |c| {
                c.border(1, accent.alpha(self.drop_t))
            })
            .children_with_response(|ui| {
                if show_local_bar {
                    let h = if reduced { 16.0 } else { 8.0 + 8.0 * sel };
                    ui.row()
                        .absolute()
                        .left(1.5)
                        .top((34.0 - h) * 0.5)
                        .w(3.0)
                        .h(h)
                        .rounded(1.5)
                        .bg(accent.alpha(sel))
                        .children(|_| {});
                }
                ui.row().center().offset(0.0, dy).children(|ui| {
                    ui.icon(self.icon).size(16).text_color(icon_color);
                });
                match self.badge {
                    RailBadge::None => {}
                    RailBadge::AccentPill(count) => {
                        let label = if count > 99 {
                            "99+".to_owned()
                        } else {
                            count.to_string()
                        };
                        ui.row()
                            .absolute()
                            .right(3)
                            .top(2)
                            .px(4)
                            .py(0.5)
                            .rounded_full()
                            .bg(accent)
                            .border(1, cutout_bg)
                            .children(|ui| {
                                ui.text(label)
                                    .text_size(9.5)
                                    .font_semibold()
                                    .tabular_nums(true)
                                    .text_color(t.accent_foreground);
                            });
                    }
                    RailBadge::MutedDot => {
                        ui.row().absolute().right(7).top(6).children(|ui| {
                            ui.canvas(6, 6).pointer_events_none().paint(move |p| {
                                p.rounded(Rect::new(0.0, 0.0, 6.0, 6.0), 3.0, muted_dot);
                            });
                        });
                    }
                }
            });

        if resp.hovered() && !ui.is_dragging() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        motion::sync_interaction(ui, ("rail-fld-btn", key), &resp);
        resp
    }
}

/// 侧栏底色：在背景上叠一层很淡的 muted，与右侧邮件列表区分开。
pub(super) fn sidebar_background(t: &cpui::Theme) -> Color {
    t.background
        .mix(t.muted, if t.is_dark() { 0.45 } else { 0.62 })
}

pub(super) fn role_icon(role: FolderRole) -> IconName {
    match role {
        FolderRole::Inbox => IconName::Inbox,
        FolderRole::Sent => IconName::Send,
        FolderRole::Drafts => IconName::Edit,
        FolderRole::Trash => IconName::Trash,
        FolderRole::Junk => IconName::Ban,
        FolderRole::Archive => IconName::Archive,
        FolderRole::Flagged => IconName::Star,
        FolderRole::Other => IconName::Folder,
    }
}

pub(super) fn folder_icon(folder: &Folder) -> IconName {
    role_icon(folder.role)
}
