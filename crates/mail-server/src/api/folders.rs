//! `POST /v1/folders/older`：回填更早的信头；不带 `before_uid` 时取最新的一页（首次同步用）。
//!
//! - 文件夹不存在返回 404；带了 `uidvalidity` 且与服务器当前值不一致返回 409 `uidvalidity_changed`；
//! - 先查服务器本地库（只取已与服务器对齐的真实邮件，按 UID 从大到小）；
//! - 本地不够一页、且服务器上可能还有更早的邮件时，让同步引擎从 IMAP 回填（`load_older`），
//!   最多等 20 秒（`ServiceOptions::older_wait`）收到 `OlderLoaded` 后重新查库；
//!   从没同步过的文件夹、以及取最新一页时本地一封都没有的文件夹（首次同步可能刚记下 UIDVALIDITY、
//!   还没写完信头）先同步一次（拉最新的一批信头）再回答；
//! - `has_more`：本地还有更早的，或服务器上可能还有（回填到头后服务器会记住，不再反复回源）。
//!   等 IMAP 超时时返回已有的部分，`has_more` 仍为真，客户端稍后再翻即可；
//! - 文件夹从没同步过、也没法同步（不可选中或引擎没运行）时 `uidvalidity` 为 0、列表为空。

use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::State;
use mail_core::model::{AccountId, Folder, FolderId, FolderRole, MessageSummary};
use mail_core::relay::proto::{MAX_OLDER_LIMIT, MessageSnapshot, OlderRequest, OlderResponse};
use tokio::sync::broadcast;

use super::{ApiError, ApiJson, ApiResult, AppState, Authed, ReadScope};
use crate::engine::EngineSignal;

/// 一次请求里最多向 IMAP 回填几轮。
const MAX_ROUNDS: usize = 5;

/// 本地查到的一页。
struct LocalPage {
    folder: Folder,
    uidvalidity: Option<u32>,
    /// 本地已缓存的最小远端 UID（没有时为 0）。
    min_uid: u32,
    /// 最多 `limit + 1` 封，多出的一封说明本地还有更早的。
    messages: Vec<MessageSummary>,
}

pub(super) async fn older(
    State(state): State<AppState>,
    auth: Authed<ReadScope>,
    ApiJson(request): ApiJson<OlderRequest>,
) -> ApiResult<Json<OlderResponse>> {
    auth.require_account(request.account)?;
    let limit = request.limit.clamp(1, MAX_OLDER_LIMIT) as usize;
    let account = request.account;
    let before_uid = request.before_uid;

    let Some(mut page) = load_local(&state, account, &request.folder, before_uid, limit).await?
    else {
        return Err(ApiError::not_found(format!(
            "文件夹「{}」不存在",
            request.folder
        )));
    };
    if let Some(expected) = request.uidvalidity
        && page.uidvalidity != Some(expected)
    {
        return Err(ApiError::uidvalidity_changed(format!(
            "文件夹「{}」的 UIDVALIDITY 已变化，请重新同步该文件夹",
            request.folder
        )));
    }

    let engine_ready = page.folder.selectable && state.hub.is_running();
    let mut timed_out = false;
    if engine_ready
        && (needs_first_sync(&page, before_uid) || remote_may_have_more(&state, &page, limit))
    {
        timed_out = fill_from_server(
            &state,
            account,
            &request.folder,
            before_uid,
            limit,
            &mut page,
        )
        .await?;
    } else if engine_ready && before_uid.is_none() && page.folder.role != FolderRole::Inbox {
        // 取最新一页时顺便让引擎在后台刷新一下这个文件夹，新变化随后经变更流下发。
        state.hub.request_folder_sync(account, page.folder.id);
    }

    let has_more = page.messages.len() > limit
        || (engine_ready && (timed_out || remote_may_have_more(&state, &page, limit)));
    let uidvalidity = page.uidvalidity.unwrap_or(0);
    let messages = page
        .messages
        .iter()
        .take(limit)
        .map(|summary| MessageSnapshot::from_summary(summary, &page.folder.path, uidvalidity))
        .collect();
    Ok(Json(OlderResponse {
        uidvalidity,
        messages,
        has_more,
    }))
}

/// 要先让同步引擎同步一次这个文件夹，才能回答：从没同步过（没有 UIDVALIDITY）；或者取最新一页时
/// 本地一封都没有——首次同步可能正进行到一半（引擎先记下 UIDVALIDITY、再写信头），不能把这个
/// 中间状态当成「文件夹是空的、没有更多」答给客户端，否则客户端把文件夹记成已同步的空文件夹，
/// 之后变更流里的信头全被当成新邮件。真正的空文件夹多同步一次就确认了。
fn needs_first_sync(page: &LocalPage, before_uid: Option<u32>) -> bool {
    page.uidvalidity.is_none() || (before_uid.is_none() && page.messages.is_empty())
}

/// 本地不够一页、服务器上可能还有更早的邮件。
fn remote_may_have_more(state: &AppState, page: &LocalPage, limit: usize) -> bool {
    page.messages.len() <= limit
        && page.min_uid > 1
        && !state
            .hub
            .is_older_exhausted(page.folder.id, page.uidvalidity, page.min_uid)
}

/// 让同步引擎从 IMAP 回填，直到本地够一页、服务器到头或超时。返回是否超时。
async fn fill_from_server(
    state: &AppState,
    account: AccountId,
    path: &str,
    before_uid: Option<u32>,
    limit: usize,
    page: &mut LocalPage,
) -> ApiResult<bool> {
    let deadline = Instant::now() + state.options.older_wait;
    let mut signals = state.hub.subscribe_signals();
    let folder = page.folder.id;

    if needs_first_sync(page, before_uid) {
        // 从没同步过（或首次同步可能还没写完信头）：先同步一次（拉最新的一批信头），再用一次回填
        // 当作「同步完成」的信号——同一账户的指令按顺序执行，回填完成时同步一定已经结束。
        state.hub.with_engine(|engine| {
            engine.sync_folder(account, folder);
            engine.load_older(account, folder, 1);
        });
        if wait_older(&mut signals, account, folder, deadline)
            .await
            .is_none()
        {
            return Ok(true);
        }
        *page = reload(state, account, path, before_uid, limit).await?;
    }

    for _ in 0..MAX_ROUNDS {
        if !remote_may_have_more(state, page, limit) || page.messages.len() >= limit {
            return Ok(false);
        }
        let want = limit + 1 - page.messages.len();
        state
            .hub
            .with_engine(|engine| engine.load_older(account, folder, want));
        let Some((added, has_more)) = wait_older(&mut signals, account, folder, deadline).await
        else {
            return Ok(true);
        };
        *page = reload(state, account, path, before_uid, limit).await?;
        if !has_more {
            state
                .hub
                .mark_older_exhausted(folder, page.uidvalidity, page.min_uid);
        }
        if added == 0 && !has_more {
            break;
        }
    }
    Ok(false)
}

/// 等这个文件夹的下一个 `OlderLoaded`；超时返回 `None`。
async fn wait_older(
    signals: &mut broadcast::Receiver<EngineSignal>,
    account: AccountId,
    folder: FolderId,
    deadline: Instant,
) -> Option<(usize, bool)> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining == Duration::ZERO {
            return None;
        }
        match tokio::time::timeout(remaining, signals.recv()).await {
            Ok(Ok(EngineSignal::OlderLoaded {
                account: a,
                folder: f,
                added,
                has_more,
            })) if a == account && f == folder => return Some((added, has_more)),
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => return None,
        }
    }
}

async fn reload(
    state: &AppState,
    account: AccountId,
    path: &str,
    before_uid: Option<u32>,
    limit: usize,
) -> ApiResult<LocalPage> {
    load_local(state, account, path, before_uid, limit)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("文件夹「{path}」已被删除")))
}

async fn load_local(
    state: &AppState,
    account: AccountId,
    path: &str,
    before_uid: Option<u32>,
    limit: usize,
) -> ApiResult<Option<LocalPage>> {
    let path = path.to_owned();
    state
        .with_mail(move |store| {
            let Some(folder) = store.folder_by_path(account, &path)? else {
                return Ok(None);
            };
            let sync_state = store.folder_sync_state(folder.id)?.unwrap_or_default();
            let messages = store.real_messages_before_uid(folder.id, before_uid, limit + 1)?;
            Ok(Some(LocalPage {
                folder,
                uidvalidity: sync_state.uidvalidity,
                min_uid: sync_state.min_uid,
                messages,
            }))
        })
        .await
}
