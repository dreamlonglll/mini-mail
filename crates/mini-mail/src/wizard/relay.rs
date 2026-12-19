//! 添加账户向导里的「连接邮件服务器」流程：配对（粘贴配对链接或分别填写）→ 选择服务器上的账户。
//!
//! 网络请求与写库都不在这里：向导只产出 [`RelayRequest`]，由主应用在后台线程执行，结果经
//! `relay_*` 方法交回向导显示。每个请求带全局递增的编号，向导关掉、重新打开或换了请求之后
//! 才到的旧结果会被忽略。
//!
//! 同一套页面还用于：重新配对某台服务器（预填地址）、从某台服务器添加账户（直接进入选择账户）。

use std::sync::atomic::{AtomicU64, Ordering};

use mail_core::model::{Account, AccountId, MailServer, MailServerId};
use mail_core::relay::pair_link::PairLink;
use mail_core::relay::setup::RemoteAccount;

use super::*;
use crate::relay_ui::{AccountPicker, PairFailure, PairForm, pin_tooltip, short_pin};

/// 向导要主应用在后台执行的请求。
#[derive(Debug)]
pub enum RelayRequest {
    /// 配对（地址已存在时即重新配对），成功后接着列出服务器上的账户。
    Pair { request: u64, link: PairLink },
    /// 列出某台服务器上的账户。
    ListAccounts {
        request: u64,
        server_id: MailServerId,
    },
    /// 把勾选的账户（服务器上的 id）添加到本机。
    AddAccounts {
        request: u64,
        server_id: MailServerId,
        remote_ids: Vec<AccountId>,
    },
}

/// 请求编号全局递增，向导重开后旧请求的结果也不会被认错。
static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

fn next_request() -> u64 {
    NEXT_REQUEST.fetch_add(1, Ordering::Relaxed)
}

/// 重新配对的目标服务器。
#[derive(Clone, Debug)]
pub(super) struct RepairTarget {
    pub(super) name: String,
    pub(super) base_url: String,
}

/// 「连接邮件服务器」流程的状态。
#[derive(Default)]
pub(super) struct RelayFlow {
    /// 0 = 配对，1 = 选择账户。
    pub(super) step: usize,
    pub(super) form: PairForm,
    pub(super) repair: Option<RepairTarget>,
    /// 直接进入选择账户（从设置页「添加账户」进入），没有配对这一步可回。
    pub(super) accounts_only: bool,
    /// 进行中的配对请求。
    pub(super) pairing: Option<u64>,
    pub(super) failure: Option<PairFailure>,
    pub(super) failure_seq: u64,
    /// 选择账户这一步对应的服务器。
    pub(super) server: Option<MailServer>,
    pub(super) picker: Option<AccountPicker>,
    pub(super) loading: Option<u64>,
    pub(super) list_error: Option<String>,
    pub(super) adding: Option<u64>,
    pub(super) add_error: Option<String>,
    /// 下一帧交给主应用的请求（打开向导时就要发出的列出账户）。
    pub(super) queued: Option<RelayRequest>,
}

impl RelayFlow {
    pub(super) fn heading(&self) -> &'static str {
        if self.repair.is_some() {
            "重新配对邮件服务器"
        } else if self.accounts_only {
            "从邮件服务器添加账户"
        } else {
            "连接邮件服务器"
        }
    }

    fn busy(&self) -> bool {
        self.pairing.is_some() || self.loading.is_some() || self.adding.is_some()
    }

    fn set_failure(&mut self, failure: PairFailure) {
        self.failure = Some(failure);
        self.failure_seq = self.failure_seq.wrapping_add(1);
    }

    fn request_accounts(&mut self, server_id: MailServerId) -> RelayRequest {
        let request = next_request();
        self.loading = Some(request);
        self.list_error = None;
        RelayRequest::ListAccounts { request, server_id }
    }
}

impl AccountWizard {
    /// 打开向导，直接进入「连接邮件服务器」的配对页。
    pub fn open_relay(&mut self, ui: &mut Ui<'_>) {
        self.open(ui);
        self.start_relay_flow();
    }

    /// 打开向导重新配对某台服务器：预填它的地址和已记下的证书指纹，改为分别填写。
    pub fn open_relay_repair(&mut self, ui: &mut Ui<'_>, server: &MailServer) {
        self.open(ui);
        self.start_relay_flow();
        self.relay.form = PairForm::for_server(server);
        self.relay.repair = Some(RepairTarget {
            name: server.name.clone(),
            base_url: server.base_url.clone(),
        });
    }

    /// 打开向导，直接列出某台已配对服务器上的账户供选择。
    pub fn open_relay_accounts(&mut self, ui: &mut Ui<'_>, server: MailServer) {
        self.open(ui);
        self.start_relay_flow();
        self.relay.step = 1;
        self.relay.accounts_only = true;
        let request = self.relay.request_accounts(server.id);
        self.relay.server = Some(server);
        self.relay.queued = Some(request);
    }

    /// 配对请求的结果：成功时进入选择账户（账户列表可能读取失败），失败时留在配对页显示原因。
    pub fn relay_paired(
        &mut self,
        request: u64,
        result: Result<(MailServer, Result<Vec<RemoteAccount>, String>), PairFailure>,
        servers: &[MailServer],
    ) {
        if self.relay.pairing != Some(request) {
            return;
        }
        self.relay.pairing = None;
        match result {
            Ok((server, accounts)) => {
                self.relay.failure = None;
                self.relay.form.clear_secrets();
                self.direction = 1;
                self.relay.step = 1;
                self.relay.server = Some(server);
                self.relay.picker = None;
                self.relay.add_error = None;
                match accounts {
                    Ok(list) => {
                        self.relay.list_error = None;
                        self.relay.picker = Some(AccountPicker::new(list, servers));
                    }
                    Err(err) => self.relay.list_error = Some(err),
                }
            }
            Err(failure) => self.relay.set_failure(failure),
        }
    }

    /// 列出账户请求的结果。
    pub fn relay_accounts_loaded(
        &mut self,
        request: u64,
        result: Result<Vec<RemoteAccount>, String>,
        servers: &[MailServer],
    ) {
        if self.relay.loading != Some(request) {
            return;
        }
        self.relay.loading = None;
        match result {
            Ok(list) => {
                self.relay.list_error = None;
                self.relay.picker = Some(AccountPicker::new(list, servers));
            }
            Err(err) => self.relay.list_error = Some(err),
        }
    }

    /// 添加账户请求的结果：成功时关闭向导并返回 `true`。
    pub fn relay_added(&mut self, request: u64, result: Result<Vec<Account>, String>) -> bool {
        if self.relay.adding != Some(request) {
            return false;
        }
        self.relay.adding = None;
        match result {
            Ok(_) => {
                self.reset();
                true
            }
            Err(err) => {
                self.relay.add_error = Some(err);
                false
            }
        }
    }

    /// 主应用没能发出请求（例如本地数据库不可用）：按请求种类把原因显示在对应位置。
    pub fn relay_request_failed(&mut self, request: u64, message: String) {
        if self.relay.pairing == Some(request) {
            self.relay.pairing = None;
            self.relay.set_failure(PairFailure {
                kind: crate::relay_ui::PairFailureKind::Other,
                message,
            });
        } else if self.relay.loading == Some(request) {
            self.relay.loading = None;
            self.relay.list_error = Some(message);
        } else if self.relay.adding == Some(request) {
            self.relay.adding = None;
            self.relay.add_error = Some(message);
        }
    }

    pub(super) fn start_relay_flow(&mut self) {
        self.cancel_oauth();
        self.probe = ProbeState::Idle;
        self.error = None;
        self.direction = 1;
        self.flow = WizardFlow::Relay;
        self.relay = RelayFlow::default();
    }

    fn leave_relay_flow(&mut self) {
        self.direction = -1;
        self.flow = WizardFlow::Direct;
        self.relay = RelayFlow::default();
        self.step = 0;
    }

    pub(super) fn relay_step(
        &mut self,
        ui: &mut Ui<'_>,
        action: &mut WizardAction,
        close: &mut bool,
        focus: &mut FocusRing,
        reduced_motion: bool,
    ) {
        if self.relay.step == 0 {
            self.relay_pair_page(ui, action, close, focus, reduced_motion);
        } else {
            self.relay_accounts_page(ui, action, close, focus, reduced_motion);
        }
    }

    /// 第一步「连接邮件服务器」入口卡片，返回是否被点击。
    pub(super) fn relay_entry_card(&mut self, ui: &mut Ui<'_>, reduced_motion: bool) -> bool {
        ui.add(RelayEntryCard { reduced_motion })
            .aria_role(Role::Button)
            .aria_label("连接邮件服务器")
            .aria_description("经自己部署的 mail-server 收发，配对后选择服务器上的账户")
            .response()
            .clicked()
    }

    fn relay_pair_page(
        &mut self,
        ui: &mut Ui<'_>,
        action: &mut WizardAction,
        close: &mut bool,
        focus: &mut FocusRing,
        reduced_motion: bool,
    ) {
        let pairing = self.relay.pairing.is_some();
        match &self.relay.repair {
            Some(target) => {
                ui.alert(format!(
                    "在服务器上执行 mail-server pair 生成新的配对码后填写在下面。重新配对后，「{}」名下的账户和本机已下载的邮件都会保留。",
                    target.name
                ))
                .title(format!("重新配对「{}」", target.name));
            }
            None => {
                ui.text("在服务器上执行 mail-server pair，把输出的配对链接粘贴到下面；也可以分别填写服务器地址和配对码。收发都由服务器完成，本机不保存邮箱密码。")
                    .text_sm()
                    .muted();
            }
        }

        let mut submit = false;
        ui.form().children(|ui| {
            let form = &mut self.relay.form;
            if form.manual {
                ui.field("服务器地址").children(|ui| {
                    let res = ui
                        .text_input(&mut form.server_url)
                        .placeholder("https://1.2.3.4:8443")
                        .aria_label("服务器地址")
                        .w_fill()
                        .response();
                    focus.track(res);
                    submit |= res.submitted();
                });
                ui.field("配对码").children(|ui| {
                    let res = ui
                        .text_input(&mut form.code)
                        .placeholder("XXXX-XXXX-XXXX")
                        .aria_label("配对码")
                        .w_fill()
                        .autofocus()
                        .response();
                    focus.track(res);
                    submit |= res.submitted();
                });
                ui.field("证书指纹（可选）").children(|ui| {
                    let res = ui
                        .text_input(&mut form.pin)
                        .placeholder("sha256:…，服务器用自签名证书时填写")
                        .aria_label("证书指纹")
                        .w_fill()
                        .response();
                    focus.track(res);
                    submit |= res.submitted();
                });
            } else {
                ui.field("配对链接").children(|ui| {
                    let res = ui
                        .text_input(&mut form.link)
                        .placeholder("minimail://pair?url=…&code=…")
                        .aria_label("配对链接")
                        .w_fill()
                        .autofocus()
                        .response();
                    focus.track(res);
                    submit |= res.submitted();
                });
            }
        });

        ui.row().w_fill().gap(8).items_center().children(|ui| {
            let (label, icon) = if self.relay.form.manual {
                ("改为粘贴配对链接", IconName::Link)
            } else {
                ("分别填写服务器地址和配对码", IconName::Edit)
            };
            let btn = ui.button(label).icon(icon).small().ghost().response();
            focus.track(btn);
            if btn.clicked() {
                self.relay.form.manual = !self.relay.form.manual;
                self.relay.failure = None;
            }
        });

        ui.row().w_fill().gap(6).items_center().children(|ui| {
            let t = ui.theme();
            ui.icon(IconName::Monitor).text_color(t.muted_foreground);
            ui.text(device_name_note(&platform::device_name()))
                .text_sm()
                .muted()
                .w_fill();
        });

        if let Some(failure) = &self.relay.failure {
            let rev = motion::enter_on_change(
                ui,
                "wizard-relay-failure",
                self.relay.failure_seq,
                0.0,
                motion::fast(),
                reduced_motion,
            );
            let dy = -motion::settle_offset(4.0, rev, reduced_motion);
            ui.column()
                .w_fill()
                .gap(6)
                .opacity(rev)
                .offset(0.0, dy)
                .children(|ui| {
                    ui.alert(&failure.message).danger().title(failure.title());
                    if let Some(hint) = failure.hint() {
                        ui.text(hint).text_sm().muted().w_fill();
                    }
                });
        }

        let mut back = false;
        ui.row().w_fill().gap(8).children(|ui| {
            if self.relay.repair.is_none() {
                let prev_btn = ui
                    .button("上一步")
                    .icon(IconName::ArrowLeft)
                    .outline()
                    .response();
                focus.track(prev_btn);
                back = prev_btn.clicked();
            }
            ui.spacer();
            let cancel_btn = ui.button("取消").ghost().response();
            focus.track(cancel_btn);
            if cancel_btn.clicked() {
                *close = true;
            }
            let label = match (pairing, self.relay.repair.is_some()) {
                (true, _) => "正在配对…",
                (false, true) => "重新配对",
                (false, false) => "开始配对",
            };
            let pair_btn = ui
                .button(label)
                .icon(IconName::Link)
                .primary()
                .loading(pairing)
                .response();
            if !pairing {
                focus.track(pair_btn);
            }
            submit |= pair_btn.clicked();
        });

        if back && !pairing {
            self.leave_relay_flow();
            return;
        }
        if submit && !pairing {
            self.submit_pairing(action);
        }
    }

    fn submit_pairing(&mut self, action: &mut WizardAction) {
        let link = match self.relay.form.build() {
            Ok(link) => link,
            Err(message) => {
                self.relay.set_failure(PairFailure::input(message));
                return;
            }
        };
        if let Some(target) = &self.relay.repair
            && !link
                .base_url
                .eq_ignore_ascii_case(target.base_url.trim_end_matches('/'))
        {
            self.relay.set_failure(PairFailure::input(format!(
                "配对链接里的服务器地址（{}）与要重新配对的「{}」（{}）不一致。要连接另一台服务器，请在「添加账户」里选择「连接邮件服务器」。",
                link.base_url, target.name, target.base_url
            )));
            return;
        }
        let request = next_request();
        self.relay.pairing = Some(request);
        self.relay.failure = None;
        *action = WizardAction::Relay(RelayRequest::Pair { request, link });
    }

    fn relay_accounts_page(
        &mut self,
        ui: &mut Ui<'_>,
        action: &mut WizardAction,
        close: &mut bool,
        focus: &mut FocusRing,
        reduced_motion: bool,
    ) {
        let t = ui.theme();
        let Some(server) = self.relay.server.clone() else {
            // 没有服务器（不应发生）：只给关闭。
            ui.alert("没有可用的邮件服务器，请重新配对").danger();
            if ui.button("关闭").outline().clicked() {
                *close = true;
            }
            return;
        };

        // 服务器摘要：名称、地址与证书指纹（长地址、长指纹都截断，悬停看全文）。
        ui.column()
            .w_fill()
            .p(12)
            .gap(4)
            .bg(t.muted)
            .rounded_md()
            .border(1, t.border)
            .children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.icon(IconName::Server).text_color(t.accent);
                    ui.text(&server.name).font_bold().truncate();
                    ui.spacer();
                    ui.badge("已配对").success();
                });
                ui.text(&server.base_url)
                    .text_sm()
                    .mono()
                    .muted()
                    .truncate()
                    .tooltip(&server.base_url);
                ui.text(format!("证书：{}", short_pin(server.tls_pin.as_deref())))
                    .text_sm()
                    .muted()
                    .truncate()
                    .tooltip(pin_tooltip(server.tls_pin.as_deref()));
            });

        let adding = self.relay.adding.is_some();
        let loading = self.relay.loading.is_some();
        let mut retry = false;
        if loading {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.spinner();
                ui.text("正在读取服务器上的账户…").text_sm();
            });
        } else if let Some(err) = &self.relay.list_error {
            ui.alert(err).danger().title("读取服务器上的账户失败");
            ui.row().w_fill().children(|ui| {
                let btn = ui
                    .button("重新读取账户列表")
                    .icon(IconName::Refresh)
                    .small()
                    .outline()
                    .response();
                focus.track(btn);
                retry = btn.clicked();
            });
        } else if let Some(picker) = &mut self.relay.picker {
            if picker.rows.is_empty() {
                ui.empty("服务器上还没有这台设备可以使用的账户")
                    .icon(IconName::Inbox)
                    .description("可以在服务器上用 mail-server accounts import 导入账户，或在「设置 → 账户与签名」里把本机的直连账户推送到服务器。");
            } else {
                let addable = picker.addable();
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text(if addable > 0 {
                        "勾选要经这台服务器收发的账户："
                    } else {
                        "服务器上的账户都已添加，或不能再添加："
                    })
                    .text_sm()
                    .muted()
                    .truncate();
                    ui.spacer();
                    if addable > 1 {
                        let all_on = picker
                            .rows
                            .iter()
                            .filter(|r| r.can_add())
                            .all(|r| picker.selected.contains(&r.account.info.id));
                        let btn = ui
                            .button(if all_on { "全不选" } else { "全选" })
                            .small()
                            .ghost()
                            .disabled(adding)
                            .response();
                        focus.track(btn);
                        if btn.clicked() {
                            let ids: Vec<AccountId> = picker
                                .rows
                                .iter()
                                .filter(|r| r.can_add())
                                .map(|r| r.account.info.id)
                                .collect();
                            if all_on {
                                picker.selected.clear();
                            } else {
                                picker.selected.extend(ids);
                            }
                        }
                    }
                });
                // 账户多或窗口矮时列表自己滚动，底部的「添加所选账户」始终看得见。
                let list_max = (ui.window_size().1 - 360.0).max(150.0);
                ui.scroll().w_fill().max_h(list_max).gap(10).children(|ui| {
                    for row in &picker.rows {
                        let id = row.account.info.id;
                        let can_add = row.can_add();
                        // 已添加的行显示为已勾选（锁定），其余不能添加的行不勾选。
                        let mut checked = if can_add {
                            picker.selected.contains(&id)
                        } else {
                            matches!(
                                row.account.state,
                                mail_core::relay::setup::RemoteAccountState::Added { .. }
                            )
                        };
                        ui.key(("relay-pick", id), |ui| {
                            picker_row(ui, row, &mut checked, adding, focus);
                        });
                        if can_add {
                            if checked {
                                picker.selected.insert(id);
                            } else {
                                picker.selected.remove(&id);
                            }
                        }
                    }
                });
            }
        }

        if let Some(err) = &self.relay.add_error {
            let rev = motion::enter_on_change(
                ui,
                "wizard-relay-add-error",
                err.clone(),
                0.0,
                motion::fast(),
                reduced_motion,
            );
            ui.column().w_fill().opacity(rev).children(|ui| {
                ui.alert(err).danger().title("添加账户失败");
            });
        }

        let chosen = self
            .relay
            .picker
            .as_ref()
            .map(AccountPicker::chosen_ids)
            .unwrap_or_default();
        let addable = self.relay.picker.as_ref().map_or(0, AccountPicker::addable);
        let mut add = false;
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            if !chosen.is_empty() {
                ui.text(format!("已选 {} 个", chosen.len()))
                    .text_sm()
                    .muted();
            }
            ui.spacer();
            let close_label = if addable == 0 && !loading {
                "完成"
            } else {
                "稍后再说"
            };
            let close_btn = ui.button(close_label).ghost().response();
            focus.track(close_btn);
            if close_btn.clicked() {
                *close = true;
            }
            let add_btn = ui
                .button(if adding {
                    "正在添加…"
                } else {
                    "添加所选账户"
                })
                .icon(IconName::Check)
                .primary()
                .loading(adding)
                .disabled(chosen.is_empty() || loading)
                .response();
            if !adding {
                focus.track(add_btn);
            }
            add = add_btn.clicked();
        });

        if retry && !self.relay.busy() {
            *action = WizardAction::Relay(self.relay.request_accounts(server.id));
        } else if add && !chosen.is_empty() && !self.relay.busy() {
            let request = next_request();
            self.relay.adding = Some(request);
            self.relay.add_error = None;
            *action = WizardAction::Relay(RelayRequest::AddAccounts {
                request,
                server_id: server.id,
                remote_ids: chosen,
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn relay_form_for_test(&mut self) -> &mut PairForm {
        &mut self.relay.form
    }

    #[cfg(test)]
    pub(crate) fn relay_failure_for_test(&self) -> Option<&PairFailure> {
        self.relay.failure.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn relay_step_for_test(&self) -> Option<usize> {
        (self.open && self.flow == WizardFlow::Relay).then_some(self.relay.step)
    }

    #[cfg(test)]
    pub(crate) fn relay_selected_for_test(&self) -> Vec<AccountId> {
        self.relay
            .picker
            .as_ref()
            .map(AccountPicker::chosen_ids)
            .unwrap_or_default()
    }

    /// 快照用：在配对页显示一条配对失败。
    #[cfg(test)]
    pub(crate) fn relay_show_failure_for_test(&mut self, failure: PairFailure) {
        self.relay.set_failure(failure);
    }

    /// 快照用：直接进入选择账户这一步，并勾选 `selected`（服务器上的账户 id）。
    #[cfg(test)]
    pub(crate) fn relay_show_accounts_for_test(
        &mut self,
        server: MailServer,
        accounts: Vec<RemoteAccount>,
        servers: &[MailServer],
        selected: &[AccountId],
    ) {
        let mut picker = AccountPicker::new(accounts, servers);
        picker.selected.extend(selected.iter().copied());
        self.relay.step = 1;
        self.relay.server = Some(server);
        self.relay.picker = Some(picker);
    }
}

/// 配对页对设备名的说明：服务器以 `mail-server pair --name` 指定的名字登记本机，
/// 本机自报的名字只在 `--name` 留空时才用。
pub(crate) fn device_name_note(own_name: &str) -> String {
    format!(
        "本机在服务器上的设备名，以生成配对码时 --name 指定的为准；留空时登记为「{own_name}」。"
    )
}

/// 选择账户列表里的一行：复选框（邮箱）、服务器上的显示名，以及不能勾选的原因或同步问题。
fn picker_row(
    ui: &mut Ui<'_>,
    row: &crate::relay_ui::PickerRow,
    checked: &mut bool,
    adding: bool,
    focus: &mut FocusRing,
) {
    let t = ui.theme();
    let can_add = row.can_add();
    ui.column()
        .w_fill()
        .px(10)
        .py(8)
        .gap(3)
        .rounded_md()
        .border(1, t.border)
        .children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                let res = ui
                    .checkbox(checked, row.email())
                    .aria_label(format!("选择账户 {}", row.email()))
                    .disabled(!can_add || adding)
                    .response();
                if can_add {
                    focus.track(res);
                }
                ui.spacer();
                let name = row.account.info.display_name.trim();
                if !name.is_empty() {
                    ui.text(name).text_sm().muted().truncate();
                }
            });
            if let Some(note) = &row.note {
                ui.text(note).text_sm().muted().w_fill();
            }
            if let Some(problem) = &row.remote_problem {
                ui.text(problem).text_sm().text_color(t.warning).w_fill();
            }
        });
}

/// 第一步里的「连接邮件服务器」卡片：与服务商卡片同一套视觉，右侧是箭头。
struct RelayEntryCard {
    reduced_motion: bool,
}

impl Widget for RelayEntryCard {
    fn show(self, ui: &mut Ui<'_>) -> Response {
        let t = ui.theme();
        let (was_hovered, was_pressed) = motion::read_interaction(ui, "relay-entry");
        let hov = motion::hover_fade(ui, "relay-entry-hov", was_hovered);
        let prs = ui.animate_with(
            "relay-entry-prs",
            if was_pressed { 1.0 } else { 0.0 },
            motion::press(),
        );
        let bg = t
            .surface
            .mix(t.muted, hov * 0.85)
            .mix(t.foreground, prs * 0.04);
        let border = t.border.mix(t.border_strong, hov);
        let dy = motion::press_offset(prs * 0.5, self.reduced_motion);
        let (_, response) = ui
            .row()
            .w_fill()
            .px(12)
            .py(10)
            .gap(10)
            .items_center()
            .bg(bg)
            .border(1, border)
            .rounded_md()
            .offset(0.0, dy)
            .children_with_response(|ui| {
                ui.icon(IconName::Server).text_color(t.accent);
                ui.column().w_fill().gap(2).children(|ui| {
                    ui.text("连接邮件服务器").font_bold();
                    ui.text("经自己部署的 mail-server 收发，适合网络受限时收 Gmail 等邮箱")
                        .text_sm()
                        .muted()
                        .truncate();
                });
                ui.icon(IconName::ChevronRight)
                    .text_color(t.muted_foreground);
            });
        motion::sync_interaction(ui, "relay-entry", &response);
        response
    }
}
