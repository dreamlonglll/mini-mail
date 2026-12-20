//! `POST /v1/search`：服务器端搜索，返回命中的信头（按日期从新到旧）。
//!
//! - 先查服务器本地库（全文索引，语法与桌面端搜索框相同，见 mail-core `search.rs`）；
//! - 本地命中不足 `limit` 封时，再让同步引擎在 IMAP 服务器上搜索该文件夹（`search_remote`，
//!   会把本地没有的命中信头拉回来），最多等 30 秒（`ServiceOptions::search_wait`），合并两边结果；
//!   远端搜索失败或超时时只返回本地结果；
//! - 只返回已与服务器对齐的真实邮件（本地占位行、草稿没有可用的定位）；
//! - `limit` 不带时为 100，最多 500；命中更多时置 `truncated`。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::State;
use mail_core::model::{AccountId, FolderId, MessageId, MessageSummary};
use mail_core::relay::proto::{MessageSnapshot, SearchRequest, SearchResponse};
use tokio::sync::broadcast;

use super::{ApiError, ApiJson, ApiResult, AppState, Authed, ReadScope};
use crate::engine::EngineSignal;

/// 不带 `limit` 时最多返回的封数。
const DEFAULT_SEARCH_LIMIT: u32 = 100;
/// `limit` 的上限。
const MAX_SEARCH_LIMIT: u32 = 500;
/// 搜索词长度上限（字符）。
const MAX_QUERY_CHARS: usize = 500;

/// 一个文件夹里的命中：信头 + 它的 UIDVALIDITY。
struct Hits {
    folder_path: String,
    folder_id: FolderId,
    selectable: bool,
    messages: Vec<(MessageSummary, u32)>,
}

pub(super) async fn search(
    State(state): State<AppState>,
    auth: Authed<ReadScope>,
    ApiJson(request): ApiJson<SearchRequest>,
) -> ApiResult<Json<SearchResponse>> {
    auth.require_account(request.account)?;
    let query = request.query.trim().to_owned();
    if query.is_empty() {
        return Err(ApiError::bad_request("搜索内容不能为空"));
    }
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(ApiError::bad_request(format!(
            "搜索内容不能超过 {MAX_QUERY_CHARS} 个字"
        )));
    }
    let limit = request
        .limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT) as usize;
    let account = request.account;

    let Some(mut hits) = local_hits(&state, account, &request.folder, &query, Vec::new()).await?
    else {
        return Err(ApiError::not_found(format!(
            "文件夹「{}」不存在",
            request.folder
        )));
    };

    if hits.messages.len() < limit && hits.selectable && state.hub.is_running() {
        let deadline = Instant::now() + state.options.search_wait;
        let mut signals = state.hub.subscribe_signals();
        let folder = hits.folder_id;
        let remote_query = query.clone();
        state
            .hub
            .with_engine(|engine| engine.search_remote(account, folder, remote_query));
        if let Some(matched) = wait_search(&mut signals, account, folder, &query, deadline).await
            && let Some(merged) =
                local_hits(&state, account, &request.folder, &query, matched).await?
        {
            hits = merged;
        }
    }

    let mut messages = hits.messages;
    messages.sort_by(|(a, _), (b, _)| b.date.cmp(&a.date).then(b.uid.cmp(&a.uid)));
    let truncated = messages.len() > limit;
    let messages = messages
        .iter()
        .take(limit)
        .map(|(summary, uidvalidity)| {
            MessageSnapshot::from_summary(summary, &hits.folder_path, *uidvalidity)
        })
        .collect();
    Ok(Json(SearchResponse {
        messages,
        truncated,
    }))
}

/// 等这次远端搜索完成，返回命中的本地邮件 id；超时或失败返回 `None`。
async fn wait_search(
    signals: &mut broadcast::Receiver<EngineSignal>,
    account: AccountId,
    folder: FolderId,
    query: &str,
    deadline: Instant,
) -> Option<Vec<MessageId>> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining == Duration::ZERO {
            return None;
        }
        match tokio::time::timeout(remaining, signals.recv()).await {
            Ok(Ok(EngineSignal::SearchDone {
                account: a,
                folder: f,
                query: q,
                matched_ids,
                error,
            })) if a == account && f == folder && q == query => {
                if let Some(error) = error {
                    log::info!("服务器端搜索失败，只返回本地结果：{error}");
                    return None;
                }
                return Some(matched_ids);
            }
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => return None,
        }
    }
}

/// 本地搜索，并把远端搜索拉回来的 `extra` 一起并进结果。文件夹不存在时返回 `None`。
async fn local_hits(
    state: &AppState,
    account: AccountId,
    path: &str,
    query: &str,
    extra: Vec<MessageId>,
) -> ApiResult<Option<Hits>> {
    let path = path.to_owned();
    let query = query.to_owned();
    state
        .with_mail(move |store| {
            let Some(folder) = store.folder_by_path(account, &path)? else {
                return Ok(None);
            };
            let mut found: HashMap<MessageId, MessageSummary> = store
                .search_messages(Some(folder.id), &query)?
                .into_iter()
                .filter(|m| m.folder_id == folder.id)
                .map(|m| (m.id, m))
                .collect();
            for id in extra {
                if found.contains_key(&id) {
                    continue;
                }
                if let Some(message) = store.message(id)?
                    && message.folder_id == folder.id
                {
                    found.insert(id, message);
                }
            }
            let ids: Vec<MessageId> = found.keys().copied().collect();
            let uidvalidities = store.real_message_uidvalidities(&ids)?;
            let messages = found
                .into_values()
                .filter_map(|m| {
                    let uidvalidity = uidvalidities.get(&m.id).copied()?;
                    Some((m, uidvalidity))
                })
                .collect();
            Ok(Some(Hits {
                folder_path: folder.path,
                folder_id: folder.id,
                selectable: folder.selectable,
                messages,
            }))
        })
        .await
}
