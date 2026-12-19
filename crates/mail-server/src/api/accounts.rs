//! `GET /v1/accounts`：该设备可见的账户（id、邮箱、显示名、签名、同步状态）。
//!
//! 同步状态取自同步引擎最近一次报告的 `AccountState`；引擎还没报告过（或没在运行）时为 `idle`。

use axum::Json;
use axum::extract::State;
use mail_core::relay::proto::{AccountInfo, AccountList};

use super::{ApiError, ApiResult, AppState, Authed, ReadScope};

pub(super) async fn list(
    State(state): State<AppState>,
    auth: Authed<ReadScope>,
) -> ApiResult<Json<AccountList>> {
    // 还没导入过账户、也没启动过同步引擎时没有 mail.db，不为此新建。
    let accounts = state
        .with_mail_blocking_existing(|store| store.list_accounts())
        .await
        .map_err(ApiError::from)?
        .unwrap_or_default();
    let accounts = accounts
        .iter()
        .filter(|account| auth.device.can_access_account(account.id))
        .map(|account| AccountInfo::from_account(account, state.hub.status(account.id)))
        .collect();
    Ok(Json(AccountList { accounts }))
}
