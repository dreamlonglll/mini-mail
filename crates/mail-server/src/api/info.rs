//! `GET /v1/info`：服务器名称、版本、epoch、接口版本，以及发起请求的设备的权限。

use axum::Json;
use axum::extract::State;
use mail_core::relay::proto::{API_VERSION, Info};

use super::{AppState, Authed, ReadScope};

pub(super) async fn info(State(state): State<AppState>, auth: Authed<ReadScope>) -> Json<Info> {
    let device = auth.device;
    Json(Info {
        server_name: state.server_name.clone(),
        server_version: env!("CARGO_PKG_VERSION").to_owned(),
        server_epoch: state.server_epoch.clone(),
        api_version: API_VERSION,
        device_id: device.id,
        scopes: device.scopes,
        allowed_accounts: device.allowed_accounts,
    })
}
