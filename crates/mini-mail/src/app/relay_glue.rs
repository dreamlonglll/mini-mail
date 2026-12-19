//! 经邮件中转服务器（mail-server）收发的胶水代码：配对、列出与添加服务器上的账户、推送直连账户、
//! 检查服务器信息，以及服务器改名、移除和重新配对的入口。
//!
//! 需要联网的操作都在后台 std 线程里执行：线程自己打开数据目录下的 `mail.db` 与 `vault.bin`，
//! 调用 `mail_core::relay::setup` 的 `*_blocking` 函数（内部自建运行时，不能放进 tokio 运行时），
//! 结果经通道交回界面线程。服务器或经服务器的账户有变化后，界面线程重新读取凭据与账户快照，
//! 并调用 `SyncEngine::reload_accounts`，同步引擎才会启停或重连对应的 server_worker。

use anyhow::Context as _;
use mail_core::model::{MailServer, MailServerId, sanitize_account_note};
use mail_core::relay::error_text::{RelayErrorText, RetryHint, relay_error_text};
use mail_core::relay::pair_link::PairLink;
use mail_core::relay::proto::{AccountImportResponse, Info, Scope};
use mail_core::relay::setup::{
    RemoteAccount, add_relay_accounts_blocking, block_on, current_platform,
    list_remote_accounts_blocking, pair_server_blocking, push_accounts_to_server_blocking,
    relay_client_for, remove_server,
};

use super::*;
use crate::relay_ui::{PairFailure, ServerInfoState, ServerView, summarize_server_health};
use crate::wizard::RelayRequest;

/// 交给后台线程执行的请求。
#[derive(Debug)]
pub(super) enum RelayJob {
    Pair {
        request: u64,
        link: PairLink,
        device_name: String,
    },
    ListAccounts {
        request: u64,
        server_id: MailServerId,
    },
    AddAccounts {
        request: u64,
        server_id: MailServerId,
        remote_ids: Vec<AccountId>,
    },
    Push {
        request: u64,
        server_id: MailServerId,
        account_ids: Vec<AccountId>,
    },
    Info {
        server_id: MailServerId,
    },
}

/// 配对成功：服务器记录，以及随后读取的账户列表（读取失败时是错误文字）。
pub(super) struct PairedServer {
    pub(super) server: MailServer,
    pub(super) accounts: Result<Vec<RemoteAccount>, String>,
}

/// 后台线程交回的结果。
pub(super) enum RelayJobResult {
    Paired {
        request: u64,
        result: Result<PairedServer, PairFailure>,
    },
    Accounts {
        request: u64,
        result: Result<Vec<RemoteAccount>, String>,
    },
    Added {
        request: u64,
        result: Result<Vec<Account>, String>,
    },
    Pushed {
        request: u64,
        server_id: MailServerId,
        result: Result<AccountImportResponse, String>,
    },
    Info {
        server_id: MailServerId,
        /// 失败时是给用户看的文案（连不上服务器等按 `relay_error_text` 生成，底层原因在 `detail` 里）。
        result: Result<Info, RelayErrorText>,
    },
}

/// 后台请求的通道与执行开关。
pub(super) struct RelayJobs {
    tx: mpsc::Sender<RelayJobResult>,
    rx: mpsc::Receiver<RelayJobResult>,
    /// 为假时不起后台线程、不碰磁盘，只记下请求：离屏测试用它注入结果，不发真实网络请求。
    spawn: bool,
    /// `spawn` 为假时记下的请求。
    pub(super) requested: Vec<RelayJob>,
}

impl RelayJobs {
    pub(super) fn new() -> RelayJobs {
        let (tx, rx) = mpsc::channel();
        RelayJobs {
            tx,
            rx,
            spawn: !cfg!(test),
            requested: Vec::new(),
        }
    }

    /// 测试注入后台任务的结果，下一帧由界面线程处理。
    #[cfg(test)]
    pub(super) fn inject(&self, result: RelayJobResult) {
        let _ = self.tx.send(result);
    }
}

/// 在后台线程执行一个请求：自己打开本地库与凭据文件，调用内核的阻塞函数。
fn run_relay_job(data_dir: &Path, job: RelayJob) -> RelayJobResult {
    let open = || -> anyhow::Result<(Store, Vault)> {
        let store = Store::open(data_dir.join("mail.db")).context("打开本地数据库失败")?;
        let vault = Vault::open(data_dir.join("vault.bin")).context("打开本地凭据文件失败")?;
        Ok((store, vault))
    };
    match job {
        RelayJob::Pair {
            request,
            link,
            device_name,
        } => {
            let result = open().map_err(|e| PairFailure::from_error(&e)).and_then(
                |(mut store, mut vault)| {
                    let server = pair_server_blocking(
                        &mut store,
                        &mut vault,
                        &link,
                        &device_name,
                        current_platform(),
                    )
                    .map_err(|e| PairFailure::from_error(&e))?;
                    let accounts = list_remote_accounts_blocking(&store, &vault, server.id)
                        .map_err(|e| format!("{e:#}"));
                    Ok(PairedServer { server, accounts })
                },
            );
            RelayJobResult::Paired { request, result }
        }
        RelayJob::ListAccounts { request, server_id } => {
            let result = open()
                .and_then(|(store, vault)| list_remote_accounts_blocking(&store, &vault, server_id))
                .map_err(|e| format!("{e:#}"));
            RelayJobResult::Accounts { request, result }
        }
        RelayJob::AddAccounts {
            request,
            server_id,
            remote_ids,
        } => {
            let result = open()
                .and_then(|(mut store, vault)| {
                    add_relay_accounts_blocking(&mut store, &vault, server_id, &remote_ids)
                })
                .map_err(|e| format!("{e:#}"));
            RelayJobResult::Added { request, result }
        }
        RelayJob::Push {
            request,
            server_id,
            account_ids,
        } => {
            let result = open()
                .and_then(|(store, vault)| {
                    push_accounts_to_server_blocking(&store, &vault, server_id, &account_ids)
                })
                .map_err(|e| format!("{e:#}"));
            RelayJobResult::Pushed {
                request,
                server_id,
                result,
            }
        }
        RelayJob::Info { server_id } => {
            let plain = |err: anyhow::Error| RelayErrorText {
                message: format!("{err:#}"),
                detail: None,
            };
            let result = open()
                .and_then(|(store, vault)| relay_client_for(&store, &vault, server_id))
                .map_err(plain)
                .and_then(|(server, client)| match block_on(client.info()) {
                    Ok(Ok(info)) => Ok(info),
                    Ok(Err(err)) => {
                        log::warn!("检查邮件服务器「{}」的信息失败：{err}", server.name);
                        Err(relay_error_text(&err, &server.name, RetryHint::Manual))
                    }
                    Err(err) => Err(plain(err)),
                });
            RelayJobResult::Info { server_id, result }
        }
    }
}

/// 推送结果的一句话说明。
fn push_summary(server_name: &str, resp: &AccountImportResponse) -> String {
    let emails: Vec<&str> = resp
        .imported
        .iter()
        .map(|a| a.account.email.as_str())
        .collect();
    let replaced = resp.imported.iter().filter(|a| a.replaced).count();
    let mut text = format!(
        "已推送到「{server_name}」：{}。服务器开始代收代发这些邮箱，本机的账户仍是直连",
        emails.join("、")
    );
    if replaced > 0 {
        text.push_str(&format!(
            "（其中 {replaced} 个更新了服务器上已有的配置和凭据）"
        ));
    }
    text.push('。');
    text
}

impl MailApp {
    /// 重新读取已配对的邮件服务器列表。
    pub(super) fn refresh_mail_servers(&mut self) {
        self.mail_servers = self.store.list_mail_servers().unwrap_or_else(|e| {
            log::error!("读取邮件服务器列表失败：{e}");
            Vec::new()
        });
    }

    pub(super) fn mail_server_by_id(&self, id: MailServerId) -> Option<&MailServer> {
        self.mail_servers.iter().find(|s| s.id == id)
    }

    /// 经服务器收发的账户所属服务器的名称；直连账户为 `None`。
    pub(super) fn relay_server_name(&self, account: &Account) -> Option<String> {
        let server_id = account.source.server_id()?;
        Some(
            self.mail_server_by_id(server_id)
                .map_or_else(|| format!("服务器 {server_id}"), |s| s.name.clone()),
        )
    }

    /// 执行添加账户向导发出的请求。
    pub(super) fn handle_wizard_relay_request(&mut self, request: RelayRequest) {
        let (job, id) = match request {
            RelayRequest::Pair { request, link } => (
                RelayJob::Pair {
                    request,
                    link,
                    device_name: platform::device_name(),
                },
                request,
            ),
            RelayRequest::ListAccounts { request, server_id } => {
                (RelayJob::ListAccounts { request, server_id }, request)
            }
            RelayRequest::AddAccounts {
                request,
                server_id,
                remote_ids,
            } => (
                RelayJob::AddAccounts {
                    request,
                    server_id,
                    remote_ids,
                },
                request,
            ),
        };
        if let Err(err) = self.start_relay_job(job) {
            self.wizard.relay_request_failed(id, err);
        }
    }

    /// 发出一个后台请求；演示模式下先切到真实数据目录（与向导保存直连账户一致）。
    pub(super) fn start_relay_job(&mut self, job: RelayJob) -> Result<(), String> {
        if self.storage_error.is_some() {
            return Err("本地数据库不可用，无法连接邮件服务器".into());
        }
        if self.vault_error.is_some() {
            return Err("加密凭据文件已损坏，请先在侧栏备份并重置凭据文件".into());
        }
        if !self.relay_jobs.spawn {
            self.relay_jobs.requested.push(job);
            return Ok(());
        }
        if self.demo_mode && !matches!(job, RelayJob::Info { .. } | RelayJob::Push { .. }) {
            self.leave_demo_for_setup()?;
        }
        let data_dir = self.data_dir.clone();
        let tx = self.relay_jobs.tx.clone();
        let waker = self.waker.clone();
        std::thread::Builder::new()
            .name("mini-mail-relay".into())
            .spawn(move || {
                let result = run_relay_job(&data_dir, job);
                let _ = tx.send(result);
                if let Some(waker) = waker {
                    waker.wake();
                }
            })
            .map(|_| ())
            .map_err(|e| format!("无法启动后台任务：{e}"))
    }

    /// 处理后台线程交回的结果。
    pub(super) fn drain_relay_results(&mut self) {
        let results: Vec<RelayJobResult> = self.relay_jobs.rx.try_iter().collect();
        for result in results {
            self.apply_relay_result(result);
        }
    }

    fn apply_relay_result(&mut self, result: RelayJobResult) {
        match result {
            RelayJobResult::Paired { request, result } => {
                let result = result.map(|paired| {
                    let existed = self.mail_server_by_id(paired.server.id).is_some();
                    self.after_relay_change(Some(paired.server.id));
                    self.push_main_toast(
                        if existed {
                            format!("已重新配对邮件服务器「{}」", paired.server.name)
                        } else {
                            format!("已配对邮件服务器「{}」", paired.server.name)
                        },
                        true,
                    );
                    (paired.server, paired.accounts)
                });
                let servers = self.mail_servers.clone();
                self.wizard.relay_paired(request, result, &servers);
            }
            RelayJobResult::Accounts { request, result } => {
                let servers = self.mail_servers.clone();
                self.wizard.relay_accounts_loaded(request, result, &servers);
            }
            RelayJobResult::Added { request, result } => {
                if let Ok(added) = &result {
                    self.after_relay_change(None);
                    if let Some(first) = added.first() {
                        self.query.clear();
                        self.sidebar_account = Some(first.id);
                        self.folder = self.default_folder_of(first.id);
                        self.selected = None;
                        self.clear_opened_body();
                        self.reload_list();
                    }
                    let emails: Vec<&str> = added.iter().map(|a| a.email.as_str()).collect();
                    self.push_main_toast(
                        format!("已添加经服务器收发的账户：{}", emails.join("、")),
                        true,
                    );
                }
                self.wizard.relay_added(request, result);
            }
            RelayJobResult::Pushed {
                request,
                server_id,
                result,
            } => {
                let name = self
                    .mail_server_by_id(server_id)
                    .map_or_else(|| "邮件服务器".to_owned(), |s| s.name.clone());
                let summary = result.map(|resp| push_summary(&name, &resp));
                match &summary {
                    Ok(text) => self.push_main_toast(text.clone(), true),
                    Err(err) => self.push_main_toast(format!("推送账户失败：{err}"), false),
                }
                self.settings_dialog
                    .relay_push_finished(request, server_id, summary);
            }
            RelayJobResult::Info { server_id, result } => {
                let state = match result {
                    Ok(info) => ServerInfoState::Ready {
                        // 只能访问部分账户的 admin 设备也不能用管理接口（服务器回 403）。
                        admin: info.scopes.contains(&Scope::Admin)
                            && info.allowed_accounts.is_none(),
                        version: info.server_version,
                    },
                    Err(err) => ServerInfoState::Failed(err),
                };
                self.relay_server_info.insert(server_id, state);
            }
        }
    }

    /// 服务器或经服务器的账户有变化后：重新读取凭据与账户快照，让同步引擎启停或重连 server_worker。
    fn after_relay_change(&mut self, repaired: Option<MailServerId>) {
        if let Err(err) = self.vault.reload() {
            log::warn!("重新读取本地凭据失败：{err:#}");
        }
        self.refresh_accounts_and_folders();
        if let Some(server_id) = repaired {
            // 重新配对后旧的「令牌失效」状态作废，等同步引擎报告新状态。
            let ids: Vec<AccountId> = self
                .accounts
                .iter()
                .filter(|a| a.source.server_id() == Some(server_id))
                .map(|a| a.id)
                .collect();
            for id in ids {
                self.account_states.remove(&id);
            }
            self.relay_server_info.remove(&server_id);
        }
        self.pick_default_folder();
        self.ensure_sync_engine();
        if let Some(engine) = &self.sync_engine {
            engine.reload_accounts();
        }
    }

    /// 打开向导重新配对某台服务器（侧栏账户菜单、令牌失效提示、设置页与发信失败提示共用）。
    pub(super) fn open_repair_wizard(&mut self, ui: &mut Ui<'_>, server_id: MailServerId) {
        let Some(server) = self.mail_server_by_id(server_id).cloned() else {
            ui.toast("未找到这台邮件服务器，可能已被移除").danger();
            return;
        };
        self.set_workspace_mode(WorkspaceMode::Mail, true);
        self.wizard.open_relay_repair(ui, &server);
    }

    /// 打开向导，列出某台服务器上的账户供添加。
    pub(super) fn open_add_from_server_wizard(&mut self, ui: &mut Ui<'_>, server_id: MailServerId) {
        let Some(server) = self.mail_server_by_id(server_id).cloned() else {
            ui.toast("未找到这台邮件服务器，可能已被移除").danger();
            return;
        };
        self.set_workspace_mode(WorkspaceMode::Mail, true);
        self.wizard.open_relay_accounts(ui, server);
    }

    /// 服务器改名，返回规整后的新名称。
    pub(super) fn rename_mail_server(
        &mut self,
        server_id: MailServerId,
        name: &str,
    ) -> Result<String, String> {
        let name = sanitize_account_note(name);
        if name.is_empty() {
            return Err("服务器名称不能为空".into());
        }
        let mut server = self
            .store
            .mail_server(server_id)
            .map_err(|e| format!("{e:#}"))?
            .ok_or_else(|| "未找到这台邮件服务器".to_owned())?;
        server.name = name.clone();
        self.store
            .update_mail_server(&server)
            .map_err(|e| format!("{e:#}"))?;
        self.refresh_mail_servers();
        Ok(name)
    }

    /// 移除服务器：级联删除名下账户的本地缓存并清除设备令牌，返回服务器名称。
    pub(super) fn remove_mail_server(&mut self, server_id: MailServerId) -> Result<String, String> {
        let name = self
            .mail_server_by_id(server_id)
            .map_or_else(|| format!("服务器 {server_id}"), |s| s.name.clone());
        let removed: Vec<AccountId> = self
            .accounts
            .iter()
            .filter(|a| a.source.server_id() == Some(server_id))
            .map(|a| a.id)
            .collect();
        remove_server(&mut self.store, &mut self.vault, server_id).map_err(|e| format!("{e:#}"))?;
        for id in &removed {
            self.account_states.remove(id);
        }
        if self.sidebar_account.is_some_and(|id| removed.contains(&id)) {
            self.sidebar_account = None;
        }
        self.relay_server_info.remove(&server_id);
        self.selected = None;
        self.clear_opened_body();
        self.refresh_snapshot();
        self.pick_default_folder();
        self.reload_list();
        if let Some(engine) = &self.sync_engine {
            engine.reload_accounts();
        }
        Ok(name)
    }

    /// 设置页服务器列表的数据：名下账户、汇总后的同步状态与服务器信息检查结果。
    pub(super) fn relay_server_views(&self) -> Vec<ServerView> {
        self.mail_servers
            .iter()
            .map(|server| {
                let accounts: Vec<&Account> = self
                    .accounts
                    .iter()
                    .filter(|a| a.source.server_id() == Some(server.id))
                    .collect();
                let health = summarize_server_health(accounts.iter().map(|a| {
                    (!self.demo_mode)
                        .then(|| self.account_states.get(&a.id))
                        .flatten()
                }));
                ServerView {
                    server: server.clone(),
                    accounts: accounts.iter().map(|a| a.email.clone()).collect(),
                    health,
                    info: self.relay_server_info.get(&server.id).cloned(),
                }
            })
            .collect()
    }

    /// 测试与快照：在内存库里加一台已配对的服务器（带设备令牌）和经它收发的账户，
    /// 就像配对、添加账户的后台任务已经写完库一样。服务器上的账户 id 从 101 起编号。
    #[cfg(test)]
    pub(crate) fn add_relay_server_for_test(
        &mut self,
        name: &str,
        base_url: &str,
        tls_pin: Option<&str>,
        emails: &[&str],
    ) -> (MailServer, Vec<Account>) {
        let server = self
            .store
            .add_mail_server(&MailServer {
                id: 0,
                name: name.into(),
                base_url: base_url.into(),
                tls_pin: tls_pin.map(str::to_owned),
                device_id: "device-test".into(),
                server_epoch: "epoch-test".into(),
                change_cursor: 0,
                sort_order: 0,
                created_at: 0,
            })
            .expect("添加测试用邮件服务器失败");
        self.vault
            .set_server_token(server.id, "test-device-token".into())
            .expect("保存测试用设备令牌失败");
        let infos: Vec<_> = emails
            .iter()
            .enumerate()
            .map(|(i, email)| crate::relay_ui::remote_info_for_test(101 + i as AccountId, email))
            .collect();
        let accounts =
            mail_core::relay::setup::add_relay_accounts(&mut self.store, server.id, &infos)
                .expect("添加测试用经服务器账户失败");
        self.refresh_accounts_and_folders();
        (server, accounts)
    }

    /// 设置页「账户与签名」打开期间，检查各服务器的信息（判断本设备有没有 admin 权限）。
    pub(super) fn request_server_info(&mut self) {
        let ids: Vec<MailServerId> = self
            .mail_servers
            .iter()
            .map(|s| s.id)
            .filter(|id| !self.relay_server_info.contains_key(id))
            .collect();
        for server_id in ids {
            self.relay_server_info
                .insert(server_id, ServerInfoState::Checking);
            if let Err(message) = self.start_relay_job(RelayJob::Info { server_id }) {
                self.relay_server_info.insert(
                    server_id,
                    ServerInfoState::Failed(RelayErrorText {
                        message,
                        detail: None,
                    }),
                );
            }
        }
    }
}
