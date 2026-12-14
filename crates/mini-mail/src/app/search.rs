use super::*;

impl MailApp {
    /// 搜索防抖到期后立即触发列表重查（保留当前阅读区选中态）；未到期则预约下一次重绘。
    pub(super) fn flush_search_debounce(&mut self, ui: &mut Ui<'_>) {
        if let Some(since) = self.search_dirty_at {
            let elapsed = since.elapsed();
            if elapsed >= SEARCH_DEBOUNCE {
                self.search_dirty_at = None;
                self.reload_list_preserving_selection();
            } else {
                ui.request_repaint_after(SEARCH_DEBOUNCE - elapsed);
            }
        }
    }

    /// 邮件列表顶部的搜索条：搜索框（内嵌清除按钮、200ms 防抖）+ 高级筛选面板入口 + “全库”范围开关。
    pub(super) fn search_bar(&mut self, ui: &mut Ui<'_>) {
        self.flush_search_debounce(ui);
        self.ensure_parsed_query_cache();
        let has_accounts = !self.accounts.is_empty();
        let structured_count = self.parsed_query_cache.parsed.chips().len();
        let has_structured = structured_count > 0;
        let t = ui.theme();
        let active_bg = t
            .background
            .mix(t.accent, if t.is_dark() { 0.28 } else { 0.14 });
        let mut applied_query: Option<String> = None;

        ui.row()
            .w_fill()
            .px(12)
            .pt(10)
            .pb(6)
            .gap(6)
            .items_center()
            .children(|ui| {
                let search = ui
                    .text_input(&mut self.query)
                    .placeholder("搜索邮件，支持 from: / is: 等条件")
                    .aria_label("搜索邮件")
                    .icon(IconName::Search)
                    .clearable()
                    .w_fill()
                    .disabled(!has_accounts)
                    .response();
                if search.changed() {
                    if self.query.trim().is_empty() {
                        self.search_dirty_at = None;
                        self.search_filter_form.clear();
                        self.search_filter_error = None;
                        self.remote_search_hits = None;
                        self.reload_list_preserving_selection();
                    } else {
                        self.search_dirty_at = Some(Instant::now());
                        ui.request_repaint_after(SEARCH_DEBOUNCE);
                    }
                }
                // 在搜索框按 Enter 立即刷新防抖中的查询，按 Enter 或 ↓ 把焦点交出方便用方向键浏览结果。
                if search.submitted() || (search.focused() && ui.input().keys.contains(&Key::Down))
                {
                    if self.search_dirty_at.take().is_some() {
                        self.reload_list_preserving_selection();
                    }
                    ui.clear_focus();
                    if self.selected.is_none() && !self.list.is_empty() {
                        self.select_edge(true);
                    }
                }
                if !self.wizard.is_open() && ui.action(Command::Find) && has_accounts {
                    ui.focus(&search);
                }

                let filter_tip = if has_structured {
                    format!("高级筛选（已启用 {structured_count} 项条件）")
                } else {
                    "高级筛选（发件人、收件人、主题、附件、时间等）".to_owned()
                };
                let filter_btn = if has_structured {
                    let mut active_th = t;
                    active_th.secondary = active_bg;
                    active_th.secondary_foreground = t.accent;
                    ui.with_theme(active_th, |ui| {
                        ui.button("高级筛选")
                            .icon(IconName::Filter)
                            .icon_only()
                            .disabled(!has_accounts)
                            .tooltip(&filter_tip)
                            .response()
                    })
                } else {
                    ui.button("高级筛选")
                        .icon(IconName::Filter)
                        .outline()
                        .icon_only()
                        .disabled(!has_accounts)
                        .tooltip(&filter_tip)
                        .response()
                };
                #[cfg(test)]
                {
                    self.search_filter_btn_rect = filter_btn.rect();
                }
                if filter_btn.clicked() {
                    self.search_filter_form = SearchFilterForm::from_query(&self.query);
                    self.search_filter_error = None;
                }

                let pop_open = ui
                    .popover(&filter_btn)
                    .align(Align::End)
                    .w(372)
                    .children(|ui| {
                        applied_query = self.search_filter_popover_body(ui);
                    })
                    .is_some();
                self.search_filter_popover_open = pop_open;

                let scope_tip = if self.search_all_folders {
                    "搜索范围：全部文件夹（点击切回当前文件夹）"
                } else {
                    "搜索范围：当前文件夹（点击切换为全部文件夹全文搜索）"
                };
                if ui
                    .toggle(&mut self.search_all_folders, "全库搜索")
                    .icon(IconName::Layers)
                    .outline()
                    .icon_only()
                    .disabled(!has_accounts)
                    .tooltip(scope_tip)
                    .changed()
                {
                    self.search_dirty_at = None;
                    self.reload_list_preserving_selection();
                }
            });

        if let Some(next_query) = applied_query {
            self.query = next_query;
            self.search_dirty_at = None;
            self.remote_search_hits = None;
            self.reload_list_preserving_selection();
        }
    }

    /// 高级筛选 Popover 表单内容；点「应用」或「清空」时返回新的搜索串并关闭浮层。
    pub(super) fn search_filter_popover_body(&mut self, ui: &mut Ui<'_>) -> Option<String> {
        let t = ui.theme();
        let active_bg = t
            .background
            .mix(t.accent, if t.is_dark() { 0.28 } else { 0.14 });
        let mut submit = false;
        let mut clear_and_apply = false;

        ui.column().w_fill().gap(10).children(|ui| {
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                ui.icon(IconName::Filter).size(14).text_color(t.accent);
                ui.text("高级筛选").font_semibold();
                ui.spacer();
                if ui
                    .button("重置")
                    .small()
                    .ghost()
                    .disabled(!self.search_filter_form.has_any())
                    .clicked()
                {
                    self.search_filter_form.clear();
                    self.search_filter_error = None;
                }
            });

            ui.separator();

            let mut field_row = |ui: &mut Ui<'_>, label: &str, val: &mut String, ph: &str| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.row().w(48).children(|ui| {
                        ui.text(label).text_sm().muted();
                    });
                    let r = ui
                        .text_input(val)
                        .placeholder(ph)
                        .aria_label(label)
                        .w_fill()
                        .response();
                    if r.submitted() {
                        submit = true;
                    }
                });
            };
            field_row(
                ui,
                "发件人",
                &mut self.search_filter_form.from,
                "姓名或邮箱",
            );
            field_row(
                ui,
                "收件人",
                &mut self.search_filter_form.to,
                "收件人或抄送",
            );
            field_row(
                ui,
                "主题",
                &mut self.search_filter_form.subject,
                "主题关键词",
            );
            field_row(
                ui,
                "附件名",
                &mut self.search_filter_form.filename,
                "如 pdf、电子发票",
            );
            field_row(
                ui,
                "不包含",
                &mut self.search_filter_form.exclude,
                "排除词，空格分隔",
            );

            // 时间范围快捷预设
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.row().w(48).children(|ui| {
                    ui.text("时间").text_sm().muted();
                });
                let presets = [
                    (DatePreset::Any, "不限"),
                    (DatePreset::Last7Days, "7 天"),
                    (DatePreset::Last30Days, "30 天"),
                    (DatePreset::Last90Days, "90 天"),
                    (DatePreset::Custom, "自定义"),
                ];
                let mut chip_th = t;
                chip_th.control_height_sm = 24.0;
                ui.with_theme(chip_th, |ui| {
                    ui.row().w_fill().gap(2).items_center().children(|ui| {
                        for (preset, label) in presets {
                            let active = self.search_filter_form.date_preset == preset;
                            let clicked = if active {
                                let mut act_th = ui.theme();
                                act_th.secondary = active_bg;
                                act_th.secondary_foreground = t.accent;
                                ui.with_theme(act_th, |ui| ui.button(label).small().clicked())
                            } else {
                                ui.button(label).small().ghost().clicked()
                            };
                            if clicked {
                                self.search_filter_form.date_preset = preset;
                                self.search_filter_error = None;
                            }
                        }
                    });
                });
            });

            if self.search_filter_form.date_preset == DatePreset::Custom {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.row().w(48).children(|ui| {
                        ui.text("区间").text_sm().muted();
                    });
                    let after_r = ui
                        .text_input(&mut self.search_filter_form.after_date)
                        .placeholder("起始 YYYY-MM-DD")
                        .aria_label("起始日期")
                        .w_fill()
                        .response();
                    ui.text("至").text_sm().muted();
                    let before_r = ui
                        .text_input(&mut self.search_filter_form.before_date)
                        .placeholder("早于 YYYY-MM-DD")
                        .aria_label("早于日期")
                        .w_fill()
                        .response();
                    if after_r.changed() || before_r.changed() {
                        self.search_filter_error = None;
                    }
                    if after_r.submitted() || before_r.submitted() {
                        submit = true;
                    }
                });
            }

            // 状态复选框
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.row().w(48).children(|ui| {
                    ui.text("状态").text_sm().muted();
                });
                ui.row().w_fill().gap(12).items_center().children(|ui| {
                    ui.checkbox(&mut self.search_filter_form.has_attachment, "有附件");
                    ui.checkbox(&mut self.search_filter_form.unread_only, "仅未读");
                    ui.checkbox(&mut self.search_filter_form.flagged_only, "已星标");
                });
            });

            if let Some(err) = &self.search_filter_error {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.icon(IconName::Warning).size(13).text_color(t.danger);
                    ui.text(err).text_size(12).text_color(t.danger);
                });
            }

            ui.separator();

            ui.row().w_fill().gap(6).items_center().children(|ui| {
                ui.text(r#"语法: "短语" -排除 after:7d"#)
                    .text_size(11)
                    .muted();
                ui.spacer();
                if ui.button("清空").small().ghost().clicked() {
                    clear_and_apply = true;
                }
                if ui.button("应用").small().primary().clicked() {
                    submit = true;
                }
            });
        });

        if clear_and_apply {
            self.search_filter_form.clear();
            self.search_filter_error = None;
            let next = self.search_filter_form.apply_to_query(&self.query);
            ui.close_popover();
            return Some(next);
        }
        if submit {
            if let Some(err) = self.search_filter_form.validate() {
                self.search_filter_error = Some(err);
                return None;
            }
            self.search_filter_error = None;
            let next = self.search_filter_form.apply_to_query(&self.query);
            ui.close_popover();
            return Some(next);
        }
        None
    }

    /// 搜索框下方的结构化条件胶囊条与语法警告提示；无结构化条件且无警告时不占用空间。
    pub(super) fn search_chips_bar(&mut self, ui: &mut Ui<'_>) {
        self.ensure_parsed_query_cache();
        let chips = self.parsed_query_cache.parsed.chips();
        let first_warn = self.parsed_query_cache.parsed.warnings.first().cloned();
        if chips.is_empty() && first_warn.is_none() {
            return;
        }
        let t = ui.theme();
        let chip_bg = t
            .background
            .mix(t.accent, if t.is_dark() { 0.22 } else { 0.11 });
        let chip_border = t.accent.alpha(if t.is_dark() { 0.36 } else { 0.26 });
        let mut remove_span: Option<Range<usize>> = None;

        if !chips.is_empty() {
            let mut close_th = t;
            close_th.control_height_sm = 16.0;
            close_th.foreground = t.accent.alpha(0.75);
            ui.flow().w_fill().px(12).pb(6).gap(4).children(|ui| {
                for chip in &chips {
                    ui.row()
                        .pl(7)
                        .pr(3)
                        .py(2)
                        .gap(2)
                        .items_center()
                        .rounded_sm()
                        .bg(chip_bg)
                        .border(1, chip_border)
                        .children(|ui| {
                            ui.text(&chip.label).text_size(11).text_color(t.accent);
                            ui.with_theme(close_th, |ui| {
                                let tip = format!("移除条件「{}」", chip.label);
                                let aria = format!("移除 {}", chip.label);
                                if ui
                                    .button(&aria)
                                    .icon(IconName::Close)
                                    .small()
                                    .ghost()
                                    .icon_only()
                                    .tooltip(&tip)
                                    .clicked()
                                {
                                    remove_span = Some(chip.span.clone());
                                }
                            });
                        });
                }
            });
        }

        if let Some(warn) = first_warn.as_deref() {
            ui.row()
                .w_fill()
                .px(12)
                .pb(6)
                .gap(5)
                .items_center()
                .children(|ui| {
                    ui.icon(IconName::Warning).size(13).text_color(t.warning);
                    ui.text(warn).text_size(11).text_color(t.warning).truncate();
                });
        }

        if let Some(span) = remove_span {
            self.query = remove_query_span(&self.query, span);
            self.search_dirty_at = None;
            self.remote_search_hits = None;
            self.reload_list_preserving_selection();
        }
    }
}

/// 搜索命中处的底色：琥珀色半透明，浅色、深色主题下都和选中行的强调色区分得开。
pub(super) fn search_mark_color(theme: &cpui::Theme) -> Color {
    theme
        .warning
        .alpha(if theme.is_dark() { 0.38 } else { 0.28 })
}

/// 单行截断显示的文字；`terms` 命中的部分加 `mark` 底色。
///
/// 没有命中时走普通 `ui.text`，外观与不搜索时完全一致。`secondary` 是小号次要文字（预览行/紧凑主题）。
pub(super) fn match_line(
    ui: &mut Ui<'_>,
    text: &str,
    terms: &[String],
    mark: Color,
    weight: Option<FontWeight>,
    secondary: bool,
) {
    let ranges: Vec<Range<usize>> = if terms.is_empty() {
        Vec::new()
    } else {
        match_ranges(text, terms)
    };
    if ranges.is_empty() {
        ui.text(text)
            .truncate()
            .when(secondary, |t| {
                t.text_sm().when(weight.is_none(), |t| t.muted())
            })
            .when(weight.is_some(), |t| t.font_semibold());
        return;
    }
    ui.rich_text::<()>(|t| {
        let mut at = 0;
        for range in &ranges {
            if range.start > at {
                let run = t.text(&text[at..range.start]);
                if let Some(w) = weight {
                    run.font_weight(w);
                }
            }
            let run = t.text(&text[range.clone()]).bg(mark);
            if let Some(w) = weight {
                run.font_weight(w);
            }
            at = range.end;
        }
        if at < text.len() {
            let run = t.text(&text[at..]);
            if let Some(w) = weight {
                run.font_weight(w);
            }
        }
    })
    .truncate()
    .when(secondary, |t| {
        t.text_sm().when(weight.is_none(), |t| t.muted())
    });
}
