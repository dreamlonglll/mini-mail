//! `POST /v1/search`：服务器端搜索，返回命中的信头。
//!
//! 待实现（后续任务）：
//! - 先 `auth.require_account(request.account)`；
//! - 复用同步引擎的远端搜索（`SyncEngine::search_remote`）或本地检索，
//!   命中的信头转成 `MessageSnapshot`，超出上限时置 `truncated`。

use axum::Json;
use axum::extract::State;
use mail_core::relay::proto::{SearchRequest, SearchResponse};

use super::{ApiError, ApiJson, ApiResult, AppState, Authed, ReadScope};

pub(super) async fn search(
    State(_state): State<AppState>,
    _auth: Authed<ReadScope>,
    ApiJson(_request): ApiJson<SearchRequest>,
) -> ApiResult<Json<SearchResponse>> {
    Err(ApiError::not_implemented("服务器端搜索"))
}
