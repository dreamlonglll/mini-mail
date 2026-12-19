//! 管理接口（admin 权限）：导入 / 移除账户，查看 / 吊销设备。

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use mail_core::model::AccountId;
use mail_core::relay::proto::{AccountBundle, AccountImportResponse, DeviceList};

use super::{AdminScope, ApiError, ApiJson, ApiPath, ApiResult, AppState, Authed};

/// `POST /v1/admin/accounts`：导入账户（配置 + 凭据），格式与桌面端「账号导入导出」共用。
///
/// 待实现（后续任务）：
/// - `bundle.validate()` 不通过返回 400；每个账户都必须带凭据；
/// - 按邮箱查服务器 `mail.db`：已有则更新配置和凭据（`replaced = true`），没有则新增；
///   凭据写进服务器的 vault（`state.paths.vault()`）；
/// - 通知同步引擎重新加载账户（`SyncEngine::reload_accounts`）。
pub(super) async fn import_accounts(
    State(_state): State<AppState>,
    _auth: Authed<AdminScope>,
    ApiJson(_bundle): ApiJson<AccountBundle>,
) -> ApiResult<Json<AccountImportResponse>> {
    Err(ApiError::not_implemented("导入账户"))
}

/// `DELETE /v1/admin/accounts/{id}`：移除账户，成功返回 204。
///
/// 待实现（后续任务）：删除 `mail.db` 里的账户及其邮件、vault 里的凭据，通知同步引擎重新加载账户；
/// 账户不存在返回 404。
pub(super) async fn remove_account(
    State(_state): State<AppState>,
    _auth: Authed<AdminScope>,
    ApiPath(_id): ApiPath<AccountId>,
) -> ApiResult<StatusCode> {
    Err(ApiError::not_implemented("移除账户"))
}

/// `GET /v1/admin/devices`：全部设备（含已吊销的）。
pub(super) async fn list_devices(
    State(state): State<AppState>,
    _auth: Authed<AdminScope>,
) -> ApiResult<Json<DeviceList>> {
    let devices = state.with_db(|db| db.list_devices()).await?;
    Ok(Json(DeviceList { devices }))
}

/// `DELETE /v1/admin/devices/{id}`：吊销设备，令牌立即失效；成功返回 204。
pub(super) async fn revoke_device(
    State(state): State<AppState>,
    auth: Authed<AdminScope>,
    ApiPath(id): ApiPath<String>,
) -> ApiResult<StatusCode> {
    let now = crate::now_unix();
    let target = id.clone();
    match state
        .with_db(move |db| db.revoke_device(&target, now))
        .await?
    {
        Some(device) => {
            log::info!(
                "设备 {} 吊销了设备 {}（{}）",
                auth.device.id,
                device.id,
                device.name
            );
            Ok(StatusCode::NO_CONTENT)
        }
        None => Err(ApiError::not_found(format!("设备 {id} 不存在"))),
    }
}
