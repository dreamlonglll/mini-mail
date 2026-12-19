//! `GET /v1/changes?since=N&wait=55&limit=500`：变更流（设计文档 6.1）。
//!
//! 待实现（后续任务）：
//! - 从服务器 `mail.db` 的变更日志读 `since` 之后的记录，同一对象合并为最新状态，
//!   转成 `FolderSnapshot` / `MessageSnapshot`（`from_folder` / `from_summary`）；
//!   只返回 `auth.device.can_access_account()` 为真的账户；
//! - 没有变更时挂住最多 `query.effective_wait()` 秒，有新变更立即返回；超时返回 `ChangeBatch::empty`；
//! - `since` 为 0、早于日志保留下限（游标过期），或客户端记录的 epoch 与服务器不一致时，
//!   照常返回 200 并置 `reset = true`（设计文档 6.1），`folders` 带全部文件夹的完整快照；
//!   不要用 410 表示游标过期；
//! - 超过 `query.effective_limit()` 条时置 `has_more`；
//! - `events` 带 `operation_failed`（回写失败）、`account_state`（账户同步状态变化）。

use axum::Json;
use axum::extract::State;
use mail_core::relay::proto::{ChangeBatch, ChangesQuery};

use super::{ApiError, ApiQuery, ApiResult, AppState, Authed, ReadScope};

pub(super) async fn changes(
    State(_state): State<AppState>,
    _auth: Authed<ReadScope>,
    ApiQuery(_query): ApiQuery<ChangesQuery>,
) -> ApiResult<Json<ChangeBatch>> {
    Err(ApiError::not_implemented("变更流"))
}
