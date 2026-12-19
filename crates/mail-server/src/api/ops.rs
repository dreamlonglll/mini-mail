//! `POST /v1/ops`：批量写操作（设计文档 6.3）。
//!
//! 待实现（后续任务）：
//! - 条数超过 `MAX_OPS_PER_REQUEST` 返回 400；
//! - 逐条处理，每条先检查 `auth.device.can_access_account(op.account())`，无权则该条 `rejected`；
//! - 用 `server.db` 的幂等记录按 (设备 id, `op_id`) 去重（`ServerDb::idempotency_begin` /
//!   `idempotency_finish`），重复的返回 `duplicate`；
//! - 改服务器本地库并排进服务器的 `pending_ops`，由同步引擎回写 IMAP，返回 `accepted`；
//!   回写失败时同步引擎回滚，经变更流下发正确状态和 `operation_failed` 事件。

use axum::Json;
use axum::extract::State;
use mail_core::relay::proto::{OpsRequest, OpsResponse};

use super::{ApiError, ApiJson, ApiResult, AppState, Authed, WriteScope};

pub(super) async fn ops(
    State(_state): State<AppState>,
    _auth: Authed<WriteScope>,
    ApiJson(_request): ApiJson<OpsRequest>,
) -> ApiResult<Json<OpsResponse>> {
    Err(ApiError::not_implemented("批量写操作"))
}
