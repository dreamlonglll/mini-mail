//! 管理接口（admin 权限）：导入 / 移除账户，查看 / 吊销设备。

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use mail_core::model::AccountId;
use mail_core::relay::proto::{
    AccountBundle, AccountImportResponse, AccountInfo, DeviceList, ImportedAccount,
};

use super::{AdminScope, ApiError, ApiJson, ApiPath, ApiResult, AppState, Authed};
use crate::account_admin;
use crate::engine;

/// `POST /v1/admin/accounts`：导入账户（配置 + 凭据），格式与桌面端「账号导入导出」共用。
///
/// - 导入包格式或内容不对、账户没带凭据、包里同一邮箱出现多次：400，说明原因；
/// - 按邮箱（不区分大小写）查服务器 `mail.db`：已有则更新配置和凭据（`replaced = true`），
///   没有则新增；凭据写进服务器的 vault。只能访问部分账户的设备不能覆盖它看不到的账户（403）；
/// - 写完通知同步引擎重新加载账户，被更新的账户立即重连。
pub(super) async fn import_accounts(
    State(state): State<AppState>,
    auth: Authed<AdminScope>,
    ApiJson(bundle): ApiJson<AccountBundle>,
) -> ApiResult<Json<AccountImportResponse>> {
    account_admin::check_bundle(&bundle).map_err(ApiError::bad_request)?;

    if auth.device.allowed_accounts.is_some() {
        let emails: Vec<String> = bundle
            .accounts
            .iter()
            .map(|a| a.email.trim().to_owned())
            .collect();
        let existing = state
            .with_mail(move |store| {
                Ok(store
                    .list_accounts()?
                    .into_iter()
                    .filter(|a| {
                        emails
                            .iter()
                            .any(|e| e.eq_ignore_ascii_case(a.email.trim()))
                    })
                    .map(|a| a.id)
                    .collect::<Vec<AccountId>>())
            })
            .await?;
        for id in existing {
            auth.require_account(id)?;
        }
    }

    let vault = state.paths.vault();
    let imported = state
        .with_mail(move |store| account_admin::import_bundle(store, &vault, &bundle))
        .await?;

    for result in imported.iter().filter(|r| r.replaced) {
        state.imap.forget(result.account.id);
    }
    state.hub.with_engine(|engine| {
        engine.reload_accounts();
        for result in imported.iter().filter(|r| r.replaced) {
            engine.reconnect_account(result.account.id);
        }
    });
    state.hub.notify_changed();
    log::info!(
        "设备 {} 导入了 {} 个账户：{}",
        auth.device.id,
        imported.len(),
        imported
            .iter()
            .map(|r| r.account.email.as_str())
            .collect::<Vec<_>>()
            .join("、")
    );

    let imported = imported
        .into_iter()
        .map(|r| ImportedAccount {
            account: AccountInfo::from_account(&r.account, state.hub.status(r.account.id)),
            replaced: r.replaced,
        })
        .collect();
    Ok(Json(AccountImportResponse { imported }))
}

/// `DELETE /v1/admin/accounts/{id}`：移除账户，成功返回 204。
///
/// 删除 `mail.db` 里的账户及其文件夹、邮件、待回写操作，以及 vault 里的凭据和原始邮件缓存，
/// 再通知同步引擎重新加载账户；账户不存在返回 404。
pub(super) async fn remove_account(
    State(state): State<AppState>,
    auth: Authed<AdminScope>,
    ApiPath(id): ApiPath<AccountId>,
) -> ApiResult<StatusCode> {
    auth.require_account(id)?;
    let vault = state.paths.vault();
    let removed = state
        .with_mail(move |store| account_admin::remove_account(store, &vault, id))
        .await?;
    let Some(account) = removed else {
        return Err(ApiError::not_found(format!("账户 {id} 不存在")));
    };
    engine::forget_account(&state, id).await;
    state.hub.with_engine(|engine| engine.reload_accounts());
    state.hub.notify_changed();
    log::info!(
        "设备 {} 移除了账户 {}（{}）",
        auth.device.id,
        account.id,
        account.email
    );
    Ok(StatusCode::NO_CONTENT)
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
