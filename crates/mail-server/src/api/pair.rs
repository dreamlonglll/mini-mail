//! `POST /v1/pair`：一次性配对码换设备令牌。唯一不需要令牌的接口。

use axum::Json;
use axum::extract::State;
use mail_core::relay::proto::{API_VERSION, PairRequest, PairResponse};

use super::{ApiError, ApiJson, ApiResult, AppState, ClientIp};
use crate::db::NewDevice;
use crate::secret;

/// 设备名、平台名的最大字符数。
const MAX_LABEL_CHARS: usize = 64;

pub(super) async fn pair(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    ApiJson(request): ApiJson<PairRequest>,
) -> ApiResult<Json<PairResponse>> {
    if let Some(wait) = state.pair_limiter.check(ip) {
        return Err(ApiError::rate_limited(wait));
    }
    let Some(code_hash) = secret::hash_pairing_code(request.code.expose()) else {
        state.pair_limiter.record_failure(ip);
        return Err(ApiError::invalid_pairing_code());
    };

    let issued = secret::issue_device_token()?;
    let device_id = secret::new_device_id()?;
    let requested_name = clean_label(&request.device_name);
    let platform = clean_label(&request.platform);
    let token_hash = issued.hash;
    let now = crate::now_unix();
    let device = state
        .with_db(move |db| {
            db.redeem_pairing_code(
                &code_hash,
                &NewDevice {
                    id: &device_id,
                    requested_name: &requested_name,
                    platform: &platform,
                    token_hash: &token_hash,
                },
                now,
            )
        })
        .await?;
    let Some(device) = device else {
        state.pair_limiter.record_failure(ip);
        log::info!("拒绝来自 {ip} 的无效配对码");
        return Err(ApiError::invalid_pairing_code());
    };

    log::info!(
        "设备已配对：{}（{}，{}），来源 {ip}",
        device.id,
        device.name,
        device.platform
    );
    Ok(Json(PairResponse {
        device_id: device.id,
        token: issued.token,
        server_epoch: state.server_epoch.clone(),
        server_name: state.server_name.clone(),
        scopes: device.scopes,
        allowed_accounts: device.allowed_accounts,
        api_version: API_VERSION,
    }))
}

/// 规整客户端自报的名字：去掉控制字符、收拢空白、截断长度。
fn clean_label(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_LABEL_CHARS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_cleaned_and_truncated() {
        assert_eq!(clean_label("  我的\t手机\r\n "), "我的 手机");
        assert_eq!(
            clean_label(&"长".repeat(100)).chars().count(),
            MAX_LABEL_CHARS
        );
    }
}
