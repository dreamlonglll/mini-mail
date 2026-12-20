//! 配对与服务器管理：桌面端和手机端的界面调用。
//!
//! 网络请求与写本地库分开提供，界面可以不拿着数据库锁去等网络：
//! - [`request_pairing`]（异步，只发 `/v1/pair`）+ [`save_paired_server`]（只写库和 vault）
//!   = [`pair_server`] / [`pair_server_blocking`]；
//! - [`relay_client_for`]（读本地记录）+ [`fetch_remote_accounts`]（异步）+ [`annotate_remote_accounts`]（读库标注）
//!   = [`list_remote_accounts_blocking`]；
//! - [`add_relay_accounts`]（只写库）/ [`add_relay_accounts_blocking`]（先取一次账户列表再写库）；
//! - [`build_account_bundle`] + [`push_bundle`]（异步）= [`push_accounts_to_server_blocking`]；
//! - [`remove_server`]：删除服务器（级联删除名下账户）并清除令牌。
//!
//! `_blocking` 版本内部起一个单线程运行时，只能在界面的后台线程里调用，不能在 tokio 运行时里调用。
//! 增删经服务器的账户或服务器、重新配对之后，界面要调用 `SyncEngine::reload_accounts`，
//! 同步引擎才会启停或重连对应的 server_worker。

use std::collections::HashSet;
use std::future::Future;

use anyhow::{Context, Result, anyhow, bail};

use crate::model::{Account, AccountId, AccountSource, MailServer, MailServerId};
use crate::relay::client::RelayClient;
use crate::relay::pair_link::{PairLink, normalize_base_url};
use crate::relay::proto::{
    API_VERSION, AccountBundle, AccountImportResponse, AccountInfo, BundledAccount, PairRequest,
    PairResponse, Secret,
};
use crate::relay::transport::RelayError;
use crate::store::Store;
use crate::vault::Vault;

/// 本机平台名，配对时报给服务器：`windows`、`macos`、`linux`、`android` 等。
pub fn current_platform() -> &'static str {
    std::env::consts::OS
}

// ---------------------------------------------------------------------------
// 配对
// ---------------------------------------------------------------------------

/// 调用 `POST /v1/pair`，用配对链接里的一次性配对码换设备令牌（只发请求，不写本地）。
pub async fn request_pairing(
    link: &PairLink,
    device_name: &str,
    platform: &str,
) -> Result<PairResponse> {
    let request = PairRequest {
        code: Secret::new(link.code.clone()),
        device_name: device_name.trim().to_owned(),
        platform: platform.trim().to_owned(),
    };
    RelayClient::pair(&link.base_url, link.pin, &request)
        .await
        .map_err(pairing_error)
}

/// 把配对结果写进本地：`mail_servers` 表和 vault 里的设备令牌。
///
/// 地址规范化后已存在同一台服务器时视为重新配对：更新令牌、设备 id、epoch 与证书指纹，保留名称与排序；
/// epoch 变了（服务器重装过）时把变更流游标归零，同步引擎会对它全量重同步。
pub fn save_paired_server(
    store: &mut Store,
    vault: &mut Vault,
    link: &PairLink,
    paired: &PairResponse,
) -> Result<MailServer> {
    if paired.api_version != API_VERSION {
        bail!(
            "服务器的接口版本（v{}）与本程序（v{API_VERSION}）不兼容，请升级后再配对",
            paired.api_version
        );
    }
    let device_id = paired.device_id.trim();
    let epoch = paired.server_epoch.trim();
    if paired.token.is_empty() || device_id.is_empty() || epoch.is_empty() {
        bail!("服务器返回的配对结果不完整，请重试");
    }
    let base_url = normalize_base_url(&link.base_url)?;
    let tls_pin = link.pin.map(|pin| pin.to_string());
    let token = paired.token.expose().to_owned();

    let existing = store
        .list_mail_servers()?
        .into_iter()
        .find(|s| same_base_url(&s.base_url, &base_url));
    if let Some(mut server) = existing {
        let epoch_changed = server.server_epoch != epoch;
        vault
            .set_server_token(server.id, token)
            .context("保存设备令牌失败")?;
        server.device_id = device_id.to_owned();
        server.server_epoch = epoch.to_owned();
        server.tls_pin = tls_pin;
        store.update_mail_server(&server)?;
        if epoch_changed {
            store.set_server_change_cursor(server.id, 0)?;
        }
        return store
            .mail_server(server.id)?
            .ok_or_else(|| anyhow!("重新配对后读取服务器失败"));
    }

    let server = store.add_mail_server(&MailServer {
        id: 0,
        name: server_display_name(&paired.server_name, &base_url),
        base_url,
        tls_pin,
        device_id: device_id.to_owned(),
        server_epoch: epoch.to_owned(),
        change_cursor: 0,
        sort_order: 0,
        created_at: 0,
    })?;
    if let Err(err) = vault.set_server_token(server.id, token) {
        // 令牌存不进去，这条服务器记录也就用不了，撤回。
        let _ = store.delete_mail_server(server.id);
        return Err(err.context("保存设备令牌失败"));
    }
    Ok(server)
}

/// 配对一台服务器：调用 `/v1/pair`，再把服务器写进本地库、令牌写进 vault。
pub async fn pair_server(
    store: &mut Store,
    vault: &mut Vault,
    link: &PairLink,
    device_name: &str,
    platform: &str,
) -> Result<MailServer> {
    let paired = request_pairing(link, device_name, platform).await?;
    save_paired_server(store, vault, link, &paired)
}

/// [`pair_server`] 的阻塞版本，供界面的后台线程调用。
pub fn pair_server_blocking(
    store: &mut Store,
    vault: &mut Vault,
    link: &PairLink,
    device_name: &str,
    platform: &str,
) -> Result<MailServer> {
    let paired = block_on(request_pairing(link, device_name, platform))??;
    save_paired_server(store, vault, link, &paired)
}

/// 配对被服务器拒绝的原因，界面据此给出不同的提示（错误文字本身已是中文）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairingErrorKind {
    /// 配对码无效、已使用或已过期。
    InvalidCode,
    /// 配对尝试过于频繁。
    RateLimited,
    /// 服务器拒绝了这次配对。
    Forbidden,
    /// 服务器证书与配对链接里的指纹不一致。
    CertPinMismatch,
}

/// 配对被服务器拒绝。显示文字与原先的纯文本错误相同，另外带上类别供界面区分。
///
/// 网络不通、超时、证书不受信任等其余错误仍是 `RelayError`（外层带「配对失败」上下文），
/// 可以用 `anyhow::Error::downcast_ref::<RelayError>()` 取出。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct PairingError {
    pub kind: PairingErrorKind,
    pub message: String,
}

fn pairing_error(err: RelayError) -> anyhow::Error {
    let (kind, message) = match &err {
        RelayError::Unauthorized => (
            PairingErrorKind::InvalidCode,
            "配对码无效、已使用或已过期，请在服务器上重新生成配对码",
        ),
        RelayError::RateLimited { .. } => (
            PairingErrorKind::RateLimited,
            "配对尝试次数过多，请稍后再试",
        ),
        RelayError::Forbidden => (PairingErrorKind::Forbidden, "服务器拒绝了这次配对"),
        RelayError::CertPinMismatch { .. } => (
            PairingErrorKind::CertPinMismatch,
            "服务器证书与配对链接里的指纹不一致，请确认链接确实来自这台服务器",
        ),
        other => return anyhow::Error::new(other.clone()).context("配对失败"),
    };
    anyhow::Error::new(PairingError {
        kind,
        message: message.to_owned(),
    })
}

fn same_base_url(a: &str, b: &str) -> bool {
    a.trim()
        .trim_end_matches('/')
        .eq_ignore_ascii_case(b.trim().trim_end_matches('/'))
}

/// 服务器没报名字时用地址里的主机名。
fn server_display_name(reported: &str, base_url: &str) -> String {
    let name = crate::model::sanitize_account_note(reported);
    if !name.is_empty() {
        return name;
    }
    url::Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| base_url.to_owned())
}

// ---------------------------------------------------------------------------
// 服务器上的账户
// ---------------------------------------------------------------------------

/// 服务器上的一个账户在本机的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteAccountState {
    /// 已经经这台服务器添加到本机。
    Added { account_id: AccountId },
    /// 还没添加，可以添加。
    NotAdded,
    /// 本机已有同一邮箱的直连账户（同一邮箱只能有一个来源）。
    DirectExists { account_id: AccountId },
    /// 本机已有同一邮箱、经另一台服务器收发的账户。
    OtherServer {
        account_id: AccountId,
        server_id: MailServerId,
    },
}

impl RemoteAccountState {
    /// 能否添加（勾选）。
    pub fn can_add(self) -> bool {
        matches!(self, RemoteAccountState::NotAdded)
    }
}

/// 服务器上的一个账户，带本机状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteAccount {
    pub info: AccountInfo,
    pub state: RemoteAccountState,
}

/// 按本地记录（地址、指纹、vault 里的设备令牌）创建访问某台服务器的客户端。
pub fn relay_client_for(
    store: &Store,
    vault: &Vault,
    server_id: MailServerId,
) -> Result<(MailServer, RelayClient)> {
    let server = store
        .mail_server(server_id)?
        .ok_or_else(|| anyhow!("未找到邮件服务器 id={server_id}"))?;
    let token = vault
        .server_token(server_id)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| anyhow!("没有服务器「{}」的设备令牌，请重新配对", server.name))?;
    let client = RelayClient::for_server(&server, token)
        .map_err(|e| anyhow::Error::new(e).context(format!("无法访问服务器「{}」", server.name)))?;
    Ok((server, client))
}

/// 取服务器上本设备可见的账户（`GET /v1/accounts`）。
pub async fn fetch_remote_accounts(client: &RelayClient) -> Result<Vec<AccountInfo>> {
    client
        .accounts()
        .await
        .map(|list| list.accounts)
        .map_err(|e| anyhow::Error::new(e).context("读取服务器上的账户失败"))
}

/// 给服务器上的账户标注本机状态：已添加、未添加、同邮箱已作为直连账户或经别的服务器存在。
pub fn annotate_remote_accounts(
    store: &Store,
    server_id: MailServerId,
    accounts: Vec<AccountInfo>,
) -> Result<Vec<RemoteAccount>> {
    let local = store.list_accounts()?;
    Ok(accounts
        .into_iter()
        .map(|info| {
            let state = remote_state(&local, server_id, &info);
            RemoteAccount { info, state }
        })
        .collect())
}

fn remote_state(
    local: &[Account],
    server_id: MailServerId,
    info: &AccountInfo,
) -> RemoteAccountState {
    let linked = local.iter().find(|a| {
        a.source
            == AccountSource::Relay {
                server_id,
                remote_account_id: info.id,
            }
    });
    if let Some(account) = linked {
        return RemoteAccountState::Added {
            account_id: account.id,
        };
    }
    let Some(same_email) = local
        .iter()
        .find(|a| a.email.trim().eq_ignore_ascii_case(info.email.trim()))
    else {
        return RemoteAccountState::NotAdded;
    };
    match same_email.source {
        AccountSource::Direct => RemoteAccountState::DirectExists {
            account_id: same_email.id,
        },
        AccountSource::Relay { server_id: sid, .. } if sid == server_id => {
            RemoteAccountState::Added {
                account_id: same_email.id,
            }
        }
        AccountSource::Relay { server_id: sid, .. } => RemoteAccountState::OtherServer {
            account_id: same_email.id,
            server_id: sid,
        },
    }
}

/// 列出服务器上的账户并标注本机状态（阻塞版本，供界面的后台线程调用）。
pub fn list_remote_accounts_blocking(
    store: &Store,
    vault: &Vault,
    server_id: MailServerId,
) -> Result<Vec<RemoteAccount>> {
    let (_, client) = relay_client_for(store, vault, server_id)?;
    let accounts = block_on(fetch_remote_accounts(&client))??;
    annotate_remote_accounts(store, server_id, accounts)
}

/// 按服务器返回的账户信息新建本地账户，来源设为经这台服务器；`imap` / `smtp` 只是展示值。
///
/// 返回与输入顺序一致的本地账户。已经经这台服务器添加过的账户原样返回（服务器上的账户 id 变了时
/// 更新对照）；同一邮箱已作为直连账户或经别的服务器存在时报错，并且整批都不写入。
pub fn add_relay_accounts(
    store: &mut Store,
    server_id: MailServerId,
    accounts: &[AccountInfo],
) -> Result<Vec<Account>> {
    let server = store
        .mail_server(server_id)?
        .ok_or_else(|| anyhow!("未找到邮件服务器 id={server_id}"))?;
    let local = store.list_accounts()?;

    enum Plan {
        Keep(Account),
        Relink(Account, AccountId),
        Add(Account),
    }
    let mut plans = Vec::with_capacity(accounts.len());
    let mut problems = Vec::new();
    let mut emails = HashSet::new();
    for info in accounts {
        let email = info.email.trim();
        if email.is_empty() || !email.contains('@') {
            problems.push(format!("服务器返回的账户邮箱无效：「{email}」"));
            continue;
        }
        if !emails.insert(email.to_ascii_lowercase()) {
            problems.push(format!("{email} 重复选择了两次"));
            continue;
        }
        let existing = local
            .iter()
            .find(|a| a.email.trim().eq_ignore_ascii_case(email));
        match existing.map(|a| (a, a.source)) {
            None => plans.push(Plan::Add(account_from_info(info, server_id))),
            Some((account, AccountSource::Relay {
                server_id: sid,
                remote_account_id,
            })) if sid == server_id => {
                if remote_account_id == info.id {
                    plans.push(Plan::Keep(account.clone()));
                } else {
                    plans.push(Plan::Relink(account.clone(), info.id));
                }
            }
            Some((_, AccountSource::Direct)) => problems.push(format!(
                "{email} 已作为直连账户添加在本机，同一邮箱只能有一个来源；要改为经服务器收发，请先删除本机的这个账户"
            )),
            Some((_, AccountSource::Relay { server_id: sid, .. })) => {
                let other = store
                    .mail_server(sid)?
                    .map(|s| s.name)
                    .unwrap_or_else(|| format!("id={sid}"));
                problems.push(format!(
                    "{email} 已经经邮件服务器「{other}」添加在本机，同一邮箱只能有一个来源"
                ));
            }
        }
    }
    if !problems.is_empty() {
        bail!("无法添加账户：{}", problems.join("；"));
    }

    let mut added: Vec<AccountId> = Vec::new();
    let mut out = Vec::with_capacity(plans.len());
    for plan in plans {
        let result = match plan {
            Plan::Keep(account) => Ok(account),
            Plan::Relink(mut account, remote_account_id) => {
                account.source = AccountSource::Relay {
                    server_id,
                    remote_account_id,
                };
                store.update_account(&account).map(|()| account)
            }
            Plan::Add(account) => store
                .add_account(&account)
                .inspect(|saved| added.push(saved.id)),
        };
        match result {
            Ok(account) => out.push(account),
            Err(err) => {
                // 整批要么都加上、要么都不加：撤回这次已经加上的账户。
                for id in added {
                    let _ = store.delete_account(id);
                }
                return Err(err.context(format!("经服务器「{}」添加账户失败", server.name)));
            }
        }
    }
    Ok(out)
}

/// 先取一次服务器上的账户，再把 `remote_ids` 选中的账户加到本机（阻塞版本）。
pub fn add_relay_accounts_blocking(
    store: &mut Store,
    vault: &Vault,
    server_id: MailServerId,
    remote_ids: &[AccountId],
) -> Result<Vec<Account>> {
    let (_, client) = relay_client_for(store, vault, server_id)?;
    let remote = block_on(fetch_remote_accounts(&client))??;
    let mut chosen = Vec::with_capacity(remote_ids.len());
    for id in remote_ids {
        let info = remote
            .iter()
            .find(|a| a.id == *id)
            .ok_or_else(|| anyhow!("服务器上没有 id={id} 的账户，或这台设备无权访问它"))?;
        chosen.push(info.clone());
    }
    add_relay_accounts(store, server_id, &chosen)
}

fn account_from_info(info: &AccountInfo, server_id: MailServerId) -> Account {
    let email = info.email.trim().to_owned();
    let login = if info.login.trim().is_empty() {
        email.clone()
    } else {
        info.login.trim().to_owned()
    };
    Account {
        id: 0,
        display_name: info.display_name.trim().to_owned(),
        email,
        login,
        imap: info.imap.clone(),
        smtp: info.smtp.clone(),
        auth: info.auth,
        signature: info.signature.clone(),
        note: String::new(),
        group_id: None,
        sort_order: 0,
        source: AccountSource::Relay {
            server_id,
            remote_account_id: info.id,
        },
    }
}

/// 删除一台服务器：级联删除名下账户及其文件夹、邮件、待办操作，并清除 vault 里的设备令牌。
///
/// 不会通知服务器吊销本设备（那需要 admin 权限）；需要时可先用 `RelayClient::admin_revoke_device`。
pub fn remove_server(store: &mut Store, vault: &mut Vault, server_id: MailServerId) -> Result<()> {
    let accounts = store.accounts_of_server(server_id)?;
    store.delete_mail_server(server_id)?;
    vault
        .remove_server_token(server_id)
        .context("清除设备令牌失败")?;
    for account in accounts {
        // 经服务器的账户在本机本来没有邮箱凭据，保险起见一并清掉。
        if vault.has(account.id) {
            vault.remove(account.id).context("清除账户凭据失败")?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 把直连账户推送到服务器（需要 admin 权限）
// ---------------------------------------------------------------------------

/// 把本机的直连账户连同 vault 里的凭据打成账户导入包。
pub fn build_account_bundle(
    store: &Store,
    vault: &Vault,
    account_ids: &[AccountId],
) -> Result<AccountBundle> {
    if account_ids.is_empty() {
        bail!("没有选择要推送的账户");
    }
    let mut accounts = Vec::with_capacity(account_ids.len());
    for &id in account_ids {
        let account = store
            .account(id)?
            .ok_or_else(|| anyhow!("未找到账户 id={id}"))?;
        if !account.source.is_direct() {
            bail!("{} 已经经邮件服务器收发，不能再推送", account.email);
        }
        let credential = vault.get(id).cloned().ok_or_else(|| {
            anyhow!(
                "{} 在本机没有保存凭据，请先重新输入密码或授权",
                account.email
            )
        })?;
        accounts.push(BundledAccount::from_account(&account, Some(credential)));
    }
    let mut bundle = AccountBundle::new(accounts);
    bundle.exported_at = Some(chrono::Utc::now().timestamp());
    bundle.generator = Some(concat!("mini-mail ", env!("CARGO_PKG_VERSION")).to_owned());
    bundle.validate().map_err(|e| anyhow!("{e}"))?;
    Ok(bundle)
}

/// 用 admin 接口把导入包推送到服务器（`POST /v1/admin/accounts`）。
pub async fn push_bundle(
    client: &RelayClient,
    bundle: &AccountBundle,
) -> Result<AccountImportResponse> {
    client
        .admin_import_accounts(bundle)
        .await
        .map_err(|err| match err {
            RelayError::Forbidden => anyhow!(
                "这台设备没有管理权限（admin），或只能访问部分账户，无法推送账户；请在服务器上用 --scopes 加上 admin、不带 --accounts 生成配对码后重新配对"
            ),
            other => anyhow::Error::new(other).context("推送账户到服务器失败"),
        })
}

/// 把本机直连账户连同凭据推送到服务器（阻塞版本）。
///
/// 推送只是让服务器开始收发这些邮箱，本机的账户仍是直连；返回结果里带服务器上的账户 id，
/// 界面可据此提示用户改为经服务器收发。
pub fn push_accounts_to_server_blocking(
    store: &Store,
    vault: &Vault,
    server_id: MailServerId,
    account_ids: &[AccountId],
) -> Result<AccountImportResponse> {
    let bundle = build_account_bundle(store, vault, account_ids)?;
    let (_, client) = relay_client_for(store, vault, server_id)?;
    block_on(push_bundle(&client, &bundle))?
}

/// 在当前线程上起一个单线程运行时跑完一个异步任务。不能在 tokio 运行时里调用。
///
/// 供界面的后台线程直接调用 [`RelayClient`] 的单个接口（例如 `info`）时使用。
pub fn block_on<F: Future>(future: F) -> Result<F::Output> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建网络请求运行时失败")?;
    Ok(runtime.block_on(future))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AuthMethod, Security, ServerConfig};
    use crate::relay::proto::AccountSyncStatus;

    fn cfg(host: &str) -> ServerConfig {
        ServerConfig {
            host: host.into(),
            port: 993,
            security: Security::Tls,
        }
    }

    fn info(id: AccountId, email: &str) -> AccountInfo {
        AccountInfo {
            id,
            email: email.into(),
            display_name: format!("用户{id}"),
            signature: String::new(),
            login: String::new(),
            imap: cfg("imap.gmail.com"),
            smtp: cfg("smtp.gmail.com"),
            auth: AuthMethod::Password,
            sync: AccountSyncStatus::Idle,
        }
    }

    fn server(store: &mut Store, url: &str) -> MailServer {
        store
            .add_mail_server(&MailServer {
                id: 0,
                name: url.into(),
                base_url: url.into(),
                tls_pin: None,
                device_id: "d".into(),
                server_epoch: "e".into(),
                change_cursor: 0,
                sort_order: 0,
                created_at: 0,
            })
            .unwrap()
    }

    fn direct(email: &str) -> Account {
        Account {
            id: 0,
            display_name: String::new(),
            email: email.into(),
            login: email.into(),
            imap: cfg("imap.qq.com"),
            smtp: cfg("smtp.qq.com"),
            auth: AuthMethod::Password,
            signature: String::new(),
            note: String::new(),
            group_id: None,
            sort_order: 0,
            source: AccountSource::Direct,
        }
    }

    #[test]
    fn add_relay_accounts_annotates_and_rejects_conflicts_atomically() {
        let mut store = Store::open_in_memory().unwrap();
        let a = server(&mut store, "https://a.example.com");
        let b = server(&mut store, "https://b.example.com");
        let qq = store.add_account(&direct("me@qq.com")).unwrap();
        let on_b = add_relay_accounts(&mut store, b.id, &[info(5, "boss@corp.com")]).unwrap();

        let remote = vec![
            info(1, "me@gmail.com"),
            info(2, "ME@qq.com"),
            info(3, "boss@corp.com"),
        ];
        let annotated = annotate_remote_accounts(&store, a.id, remote.clone()).unwrap();
        assert_eq!(annotated[0].state, RemoteAccountState::NotAdded);
        assert!(annotated[0].state.can_add());
        assert_eq!(
            annotated[1].state,
            RemoteAccountState::DirectExists { account_id: qq.id }
        );
        assert_eq!(
            annotated[2].state,
            RemoteAccountState::OtherServer {
                account_id: on_b[0].id,
                server_id: b.id
            }
        );

        // 有冲突时整批不写入，错误写清楚是哪个邮箱。
        let before = store.list_accounts().unwrap().len();
        let err = add_relay_accounts(&mut store, a.id, &remote)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("me@qq.com") || err.contains("ME@qq.com"),
            "{err}"
        );
        assert!(err.contains("直连"), "{err}");
        assert!(err.contains("boss@corp.com"), "{err}");
        assert_eq!(store.list_accounts().unwrap().len(), before);

        // 只加不冲突的那个：来源是经服务器，imap/smtp 填展示值，登录名缺省用邮箱。
        let added = add_relay_accounts(&mut store, a.id, &remote[..1]).unwrap();
        assert_eq!(added.len(), 1);
        assert_eq!(
            added[0].source,
            AccountSource::Relay {
                server_id: a.id,
                remote_account_id: 1
            }
        );
        assert_eq!(added[0].login, "me@gmail.com");
        assert_eq!(added[0].imap.host, "imap.gmail.com");
        let again = annotate_remote_accounts(&store, a.id, remote[..1].to_vec()).unwrap();
        assert_eq!(
            again[0].state,
            RemoteAccountState::Added {
                account_id: added[0].id
            }
        );
        // 重复添加原样返回；服务器上的 id 变了就更新对照。
        let relinked = add_relay_accounts(&mut store, a.id, &[info(9, "me@gmail.com")]).unwrap();
        assert_eq!(relinked[0].id, added[0].id);
        assert_eq!(
            store.account(added[0].id).unwrap().unwrap().source,
            AccountSource::Relay {
                server_id: a.id,
                remote_account_id: 9
            }
        );
    }

    #[test]
    fn remove_server_cascades_accounts_and_clears_token() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path().join("mail.db")).unwrap();
        let mut vault = Vault::open(dir.path().join("vault.bin")).unwrap();
        let a = server(&mut store, "https://a.example.com");
        vault.set_server_token(a.id, "tok".into()).unwrap();
        let added = add_relay_accounts(&mut store, a.id, &[info(1, "x@gmail.com")]).unwrap();
        remove_server(&mut store, &mut vault, a.id).unwrap();
        assert!(store.mail_server(a.id).unwrap().is_none());
        assert!(store.account(added[0].id).unwrap().is_none());
        assert_eq!(
            Vault::open(dir.path().join("vault.bin"))
                .unwrap()
                .server_token(a.id),
            None
        );
    }

    #[test]
    fn bundle_includes_direct_accounts_with_credentials_only() {
        let mut store = Store::open_in_memory().unwrap();
        let mut vault = Vault::in_memory();
        let a = server(&mut store, "https://a.example.com");
        let qq = store.add_account(&direct("me@qq.com")).unwrap();
        let relay = add_relay_accounts(&mut store, a.id, &[info(1, "x@gmail.com")]).unwrap();
        assert!(
            build_account_bundle(&store, &vault, &[qq.id])
                .unwrap_err()
                .to_string()
                .contains("没有保存凭据")
        );
        vault
            .set(
                qq.id,
                crate::vault::Credential::Password {
                    secret: "授权码".into(),
                },
            )
            .unwrap();
        let bundle = build_account_bundle(&store, &vault, &[qq.id]).unwrap();
        assert_eq!(bundle.accounts.len(), 1);
        assert_eq!(bundle.accounts[0].email, "me@qq.com");
        assert!(bundle.accounts[0].credential.is_some());
        assert!(
            build_account_bundle(&store, &vault, &[relay[0].id])
                .unwrap_err()
                .to_string()
                .contains("不能再推送")
        );
    }

    #[test]
    fn pairing_errors_keep_text_and_expose_kind() {
        let err = pairing_error(RelayError::Unauthorized);
        assert_eq!(
            err.downcast_ref::<PairingError>().map(|e| e.kind),
            Some(PairingErrorKind::InvalidCode)
        );
        assert_eq!(
            format!("{err:#}"),
            "配对码无效、已使用或已过期，请在服务器上重新生成配对码"
        );
        let pin = pairing_error(RelayError::CertPinMismatch {
            expected: crate::tls::CertPin::from_sha256([1; 32]),
            actual: crate::tls::CertPin::from_sha256([2; 32]),
        });
        assert_eq!(
            pin.downcast_ref::<PairingError>().map(|e| e.kind),
            Some(PairingErrorKind::CertPinMismatch)
        );
        // 其余错误仍是带「配对失败」上下文的 RelayError。
        let net = pairing_error(RelayError::Timeout);
        assert!(net.downcast_ref::<PairingError>().is_none());
        assert!(matches!(
            net.downcast_ref::<RelayError>(),
            Some(RelayError::Timeout)
        ));
        assert!(format!("{net:#}").starts_with("配对失败"));
    }

    #[test]
    fn display_name_falls_back_to_host() {
        assert_eq!(
            server_display_name("  我的 VPS ", "https://1.2.3.4:8443"),
            "我的 VPS"
        );
        assert_eq!(server_display_name("", "https://1.2.3.4:8443"), "1.2.3.4");
        assert!(same_base_url(
            "https://A.example.com/",
            "https://a.example.com"
        ));
    }
}
