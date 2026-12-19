//! `GET /v1/accounts`：该设备可见的账户（id、邮箱、显示名、签名、同步状态）。

use axum::Json;
use axum::extract::State;
use mail_core::model::Account;
use mail_core::relay::proto::{AccountInfo, AccountList, AccountSyncStatus};
use mail_core::store::Store;

use super::{ApiError, ApiResult, AppState, Authed, ReadScope};

pub(super) async fn list(
    State(state): State<AppState>,
    auth: Authed<ReadScope>,
) -> ApiResult<Json<AccountList>> {
    let mail_db = state.paths.mail_db();
    let accounts = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<Account>> {
        // 还没导入过账户时没有 mail.db，不为此新建。
        if !mail_db.exists() {
            return Ok(Vec::new());
        }
        Store::open(&mail_db)?.list_accounts()
    })
    .await
    .map_err(ApiError::internal)??;

    // TODO(后续任务)：同步引擎接入后，按 `SyncEvent::AccountState` 填真实的同步状态。
    let accounts = accounts
        .iter()
        .filter(|account| auth.device.can_access_account(account.id))
        .map(|account| AccountInfo::from_account(account, AccountSyncStatus::Idle))
        .collect();
    Ok(Json(AccountList { accounts }))
}
