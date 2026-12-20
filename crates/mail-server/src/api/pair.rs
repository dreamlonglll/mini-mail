//! `POST /v1/pair`：一次性配对码换设备令牌。唯一不需要令牌的接口。
//!
//! 防暴力猜测（配对码 12 位、60 bit，见 `secret`）：
//! - 查库之前先原子地「检查并预占」名额：先按来源 IP（每分钟 5 次，IPv6 按 /64），再按全局失败预算
//!   （[`PAIR_FAILURE_BUDGET`](super::PAIR_FAILURE_BUDGET)，每小时）。进行中的请求也占名额，同一来源
//!   并发发出再多请求，真正去比对的也不超过上限；被任一层拒绝返回 429，不算一次失败；
//! - 查库和结算名额放在同一个阻塞任务里：客户端中途断开、handler 被丢弃，结算照样完成；
//! - 全局失败预算用满时作废全部未使用的配对码并在日志里告警，之后暂停配对，直到最早的失败滑出窗口。

use std::net::IpAddr;

use axum::Json;
use axum::extract::State;
use mail_core::relay::proto::{API_VERSION, PairRequest, PairResponse};

use super::{
    ApiError, ApiJson, ApiResult, AppState, ClientIp, PAIR_FAILURE_BUDGET, PAIR_FAILURE_WINDOW,
};
use crate::db::{NewDevice, ServerDb};
use crate::secret;

/// 设备名、平台名的最大字符数。
const MAX_LABEL_CHARS: usize = 64;

pub(super) async fn pair(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    ApiJson(request): ApiJson<PairRequest>,
) -> ApiResult<Json<PairResponse>> {
    // 服务器自己出错（随机数不可用）不能算到客户端头上：先准备好，再占名额。
    let issued = secret::issue_device_token()?;
    let device_id = secret::new_device_id()?;
    let requested_name = clean_label(&request.device_name);
    let platform = clean_label(&request.platform);
    let code_hash = secret::hash_pairing_code(request.code.expose());

    let per_ip = state
        .pair_limiter
        .try_begin(ip)
        .map_err(ApiError::rate_limited)?;
    let global = match state.pair_budget.try_begin() {
        Ok(attempt) => attempt,
        Err(wait) => {
            per_ip.refund();
            log::debug!("配对失败次数已达全局上限，拒绝来自 {ip} 的配对请求");
            return Err(ApiError::rate_limited(wait));
        }
    };

    let token_hash = issued.hash;
    let now = crate::now_unix();
    let device = state
        .with_db(move |db| {
            let redeemed = match &code_hash {
                Some(code_hash) => db.redeem_pairing_code(
                    code_hash,
                    &NewDevice {
                        id: &device_id,
                        requested_name: &requested_name,
                        platform: &platform,
                        token_hash: &token_hash,
                    },
                    now,
                ),
                // 格式不对的配对码不用查库，但同样算一次失败。
                None => Ok(None),
            };
            match redeemed {
                Ok(Some(device)) => {
                    per_ip.refund();
                    global.refund();
                    Ok(Some(device))
                }
                Ok(None) => {
                    let _ = per_ip.fail();
                    log::info!("拒绝来自 {ip} 的无效配对码");
                    if global.fail() {
                        revoke_after_budget_exhausted(db, ip);
                    }
                    Ok(None)
                }
                // 库出错时没有比对出结果，退还名额。
                Err(err) => {
                    per_ip.refund();
                    global.refund();
                    Err(err)
                }
            }
        })
        .await?;
    let Some(device) = device else {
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
        device_name: device.name,
        token: issued.token,
        server_epoch: state.server_epoch.clone(),
        server_name: state.server_name.clone(),
        scopes: device.scopes,
        allowed_accounts: device.allowed_accounts,
        api_version: API_VERSION,
    }))
}

/// 全局配对失败预算刚用满：作废全部未使用的配对码，并在日志里告警（会阻塞）。
fn revoke_after_budget_exhausted(db: &ServerDb, last_ip: IpAddr) {
    let window_minutes = PAIR_FAILURE_WINDOW.as_secs() / 60;
    match db.revoke_unused_pairing_codes() {
        Ok(revoked) => log::warn!(
            "{window_minutes} 分钟内配对失败已达 {PAIR_FAILURE_BUDGET} 次（最近一次来自 {last_ip}），\
             疑似有人在暴力猜测配对码：已作废全部 {revoked} 个未使用的配对码，并暂停配对直到失败次数回落。\
             请检查日志里的来源 IP，确认安全后再用 mail-server pair 重新生成配对码"
        ),
        Err(err) => log::error!(
            "{window_minutes} 分钟内配对失败已达 {PAIR_FAILURE_BUDGET} 次（最近一次来自 {last_ip}），\
             疑似有人在暴力猜测配对码，但作废未使用的配对码失败：{err:#}"
        ),
    }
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
