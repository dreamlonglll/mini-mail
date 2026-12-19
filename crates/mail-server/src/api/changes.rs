//! `GET /v1/changes?since=N&wait=55&limit=500`：变更流（设计文档 6.1）。
//!
//! - 读服务器 `mail.db` 变更日志里 `since` 之后的记录（同一对象已合并为最新状态），转成
//!   文件夹 / 信头快照；删除只带定位。只下发该设备可访问账户的内容。
//! - 没有可下发的内容时挂住最多 `wait` 秒（上限 60），同步引擎写库后立即唤醒；另外每 5 秒自查一次，
//!   兜住命令行等其它进程写库时没有通知的情况。每台设备、全服务器同时挂着的长轮询有上限
//!   （`limits`），超出返回 429 + `Retry-After`。
//! - 挂着期间设备可能被吊销：挂过之后，下发任何内容（含超时的空批次）之前都重新核对设备，
//!   已吊销返回 401。经接口吊销时会立即叫醒长轮询（`AppState::notify_revoked`）；命令行在另一个
//!   进程里吊销时，最迟在下一次 5 秒自查时发现。
//! - 以下情况照常返回 200 并置 `reset = true`（不用 410）：`since` 为 0、早于日志保留下限
//!   （游标过期）、大于服务器当前日志头（游标来自别的库）、或请求带的 `epoch` 与服务器不一致。
//!   reset 批次的 `folders` 是全部可见文件夹的完整快照，`messages`、`events` 为空，
//!   `next` 是当前日志头；客户端随后用 `/v1/folders/older` 拉各文件夹最近的信头。
//! - 一批装不下（超过 `limit`）时置 `has_more`，客户端应立即用 `next` 再拉。
//! - `events` 带回写失败（`operation_failed`）与账户同步状态变化（`account_state`），
//!   它们与变更共用同一条序号，保留期限与变更日志相同。
//!
//! 扩展参数 `epoch`（proto 的 `ChangesQuery` 里没有）：客户端可以带上自己记录的 `server_epoch`，
//! 不一致时服务器直接返回 reset；不带也行，客户端自己比较响应里的 `epoch`。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::State;
use mail_core::model::{AccountId, Folder};
use mail_core::relay::proto::{
    ChangeBatch, ChangesQuery, DEFAULT_CHANGES_LIMIT, DeviceInfo, FolderChange, FolderLocator,
    FolderSnapshot, MessageChange, MessageLocator, MessageSnapshot, ServerEvent,
};
use mail_core::store::{ChangeOp, ChangePage, ChangeTarget, Store};
use serde::Deserialize;

use super::{ApiQuery, ApiResult, AppState, Authed, ReadScope, auth};

/// 没有通知时也每隔这么久自查一次。
const SAFETY_RECHECK: Duration = Duration::from_secs(5);
/// 一次请求里最多连续翻几页全被过滤掉的变更（其它账户的、已经不存在的对象）。
const MAX_PAGES_PER_REQUEST: usize = 20;

/// 查询参数：proto 的 [`ChangesQuery`] 加上可选的 `epoch`。
#[derive(Debug, Deserialize)]
pub(super) struct ChangesParams {
    #[serde(default)]
    since: i64,
    #[serde(default)]
    wait: u32,
    #[serde(default = "default_limit")]
    limit: u32,
    #[serde(default)]
    epoch: Option<String>,
}

fn default_limit() -> u32 {
    DEFAULT_CHANGES_LIMIT
}

/// 一次读库的结果。
enum Outcome {
    /// 有内容（或 reset、或还有下一页）的一批，立即返回。
    Batch(ChangeBatch),
    /// 没有可下发的内容；游标已推进到 `next`。
    Empty { next: i64 },
}

pub(super) async fn changes(
    State(state): State<AppState>,
    auth: Authed<ReadScope>,
    ApiQuery(params): ApiQuery<ChangesParams>,
) -> ApiResult<Json<ChangeBatch>> {
    // 每台设备、全服务器同时挂着的长轮询都有上限（见 `limits`），名额到返回时归还。
    let _permit = state.limits.long_poll.try_acquire(&auth.device.id)?;
    let query = ChangesQuery {
        since: params.since,
        wait: params.wait,
        limit: params.limit,
    };
    let limit = query.effective_limit() as usize;
    let deadline = Instant::now() + Duration::from_secs(query.effective_wait().into());
    let epoch_mismatch = params
        .epoch
        .as_deref()
        .map(str::trim)
        .is_some_and(|epoch| !epoch.is_empty() && epoch != state.server_epoch);
    let device = auth.device;
    let mut notifications = state.hub.subscribe_changes();
    let mut revocations = state.subscribe_revocations();
    let mut cursor = query.since;
    // 鉴权刚做过，第一次查库后不必再核对；挂过之后，下发任何内容之前都要确认设备没被吊销。
    let mut waited = false;

    loop {
        // 先标记「已看过」再查库：查库之后才写入的变更、才发生的吊销一定会再触发一次通知。
        notifications.borrow_and_update();
        revocations.borrow_and_update();
        let epoch = state.server_epoch.clone();
        let reader = device.clone();
        let since = cursor;
        let outcome = state
            .with_mail(move |store| read(store, &epoch, &reader, since, limit, epoch_mismatch))
            .await?;
        if waited {
            auth::ensure_not_revoked(&state, &device.id).await?;
        }
        match outcome {
            Outcome::Batch(batch) => return Ok(Json(batch)),
            Outcome::Empty { next } => cursor = next,
        }
        let now = Instant::now();
        if now >= deadline || state.hub.is_shutting_down() {
            break;
        }
        let nap = (deadline - now).min(SAFETY_RECHECK);
        tokio::select! {
            changed = notifications.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            changed = revocations.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            () = tokio::time::sleep(nap) => {}
        }
        waited = true;
    }
    if waited {
        auth::ensure_not_revoked(&state, &device.id).await?;
    }
    Ok(Json(ChangeBatch::empty(state.server_epoch.clone(), cursor)))
}

/// 读一批变更（会阻塞）。
fn read(
    store: &mut Store,
    epoch: &str,
    device: &DeviceInfo,
    since: i64,
    limit: usize,
    force_reset: bool,
) -> anyhow::Result<Outcome> {
    let (min_seq, head) = store.change_log_bounds()?;
    if force_reset || since <= 0 || since > head || since < min_seq - 1 {
        return Ok(Outcome::Batch(reset_batch(store, epoch, device, head)?));
    }
    let mut cursor = since;
    for _ in 0..MAX_PAGES_PER_REQUEST {
        let page = store.changes_since(cursor, limit)?;
        // 读的同时可能刚好裁剪了日志：游标落到保留下限之前就按过期处理。
        let (min_after, head_after) = store.change_log_bounds()?;
        if cursor < min_after - 1 {
            return Ok(Outcome::Batch(reset_batch(
                store, epoch, device, head_after,
            )?));
        }
        let batch = build_batch(store, epoch, device, cursor, &page, head_after)?;
        if !batch.is_empty() {
            return Ok(Outcome::Batch(batch));
        }
        cursor = batch.next;
        if !batch.has_more {
            return Ok(Outcome::Empty { next: cursor });
        }
    }
    // 连续多页都被过滤掉了：返回一个空批次但 has_more = true，客户端立即接着拉。
    let (_, head) = store.change_log_bounds()?;
    let mut batch = ChangeBatch::empty(epoch, cursor);
    batch.has_more = cursor < head;
    Ok(Outcome::Batch(batch))
}

/// 全量重同步：全部可见文件夹的快照，游标从当前日志头继续。
fn reset_batch(
    store: &Store,
    epoch: &str,
    device: &DeviceInfo,
    head: i64,
) -> anyhow::Result<ChangeBatch> {
    let folders = store
        .folders_with_uidvalidity()?
        .into_iter()
        .filter(|(folder, _)| device.can_access_account(folder.account_id))
        .map(|(folder, uidvalidity)| {
            FolderChange::Upsert(FolderSnapshot::from_folder(&folder, uidvalidity))
        })
        .collect();
    Ok(ChangeBatch {
        epoch: epoch.to_owned(),
        next: head,
        reset: true,
        has_more: false,
        folders,
        messages: Vec::new(),
        events: Vec::new(),
    })
}

/// 一个文件夹及其当前 UIDVALIDITY。
type FolderWithUidvalidity = (Folder, Option<u32>);

/// 按「账户 + 路径」查文件夹及其当前 UIDVALIDITY，一批之内缓存结果（不存在的也缓存）。
struct FolderLookup<'a> {
    store: &'a Store,
    cache: HashMap<(AccountId, String), Option<FolderWithUidvalidity>>,
}

impl FolderLookup<'_> {
    fn get(
        &mut self,
        account: AccountId,
        path: &str,
    ) -> anyhow::Result<Option<FolderWithUidvalidity>> {
        let key = (account, path.to_owned());
        if let Some(found) = self.cache.get(&key) {
            return Ok(found.clone());
        }
        let found = match self.store.folder_by_path(account, path)? {
            Some(folder) => {
                let uidvalidity = self
                    .store
                    .folder_sync_state(folder.id)?
                    .and_then(|state| state.uidvalidity);
                Some((folder, uidvalidity))
            }
            None => None,
        };
        self.cache.insert(key, found.clone());
        Ok(found)
    }
}

/// 把一页变更记录转成快照。对象已经不存在（之后被删、被移走）的跳过：删除记录随后就到。
fn build_batch(
    store: &Store,
    epoch: &str,
    device: &DeviceInfo,
    since: i64,
    page: &ChangePage,
    head: i64,
) -> anyhow::Result<ChangeBatch> {
    let mut folders = Vec::new();
    let mut messages = Vec::new();
    let mut lookup = FolderLookup {
        store,
        cache: HashMap::new(),
    };

    for entry in &page.entries {
        let account = entry.account_id;
        if !device.can_access_account(account) {
            continue;
        }
        match (&entry.op, &entry.target) {
            (ChangeOp::Upsert, ChangeTarget::Folder { path }) => {
                if let Some((folder, uidvalidity)) = lookup.get(account, path)? {
                    folders.push(FolderChange::Upsert(FolderSnapshot::from_folder(
                        &folder,
                        uidvalidity,
                    )));
                }
            }
            (ChangeOp::Delete, ChangeTarget::Folder { path }) => {
                folders.push(FolderChange::Delete(FolderLocator {
                    account,
                    path: path.clone(),
                }));
            }
            (
                ChangeOp::Upsert,
                ChangeTarget::Message {
                    folder_path,
                    uidvalidity,
                    uid,
                },
            ) => {
                let Some((_, folder_uv)) = lookup.get(account, folder_path)? else {
                    continue;
                };
                // 文件夹的 UIDVALIDITY 已经换了：这条记录指向旧编号，不能拿新编号下同 UID 的邮件顶替。
                if folder_uv.is_some_and(|uv| uv != *uidvalidity) {
                    continue;
                }
                // 以邮件行自己记下的 UIDVALIDITY 为准：邮件移进、追加进服务器还没完整同步过的文件夹
                // （文件夹的 UIDVALIDITY 还不知道）后，COPYUID / APPENDUID 已经给了它真实位置，
                // 照样下发，客户端据此把乐观操作留下的占位行升级成真实行。
                if let Some((summary, row_uv)) =
                    store.real_message_at(account, folder_path, *uid)?
                    && row_uv == *uidvalidity
                {
                    messages.push(MessageChange::Upsert(MessageSnapshot::from_summary(
                        &summary,
                        folder_path,
                        *uidvalidity,
                    )));
                }
            }
            (
                ChangeOp::Delete,
                ChangeTarget::Message {
                    folder_path,
                    uidvalidity,
                    uid,
                },
            ) => {
                messages.push(MessageChange::Delete(MessageLocator {
                    account,
                    folder: folder_path.clone(),
                    uidvalidity: *uidvalidity,
                    uid: *uid,
                }));
            }
        }
    }

    let events = store
        .server_events_between(since, page.next)?
        .into_iter()
        .filter(|record| device.can_access_account(record.account_id))
        .filter_map(|record| serde_json::from_str::<ServerEvent>(&record.payload).ok())
        .filter(|event| !matches!(event, ServerEvent::Unknown))
        .collect();

    Ok(ChangeBatch {
        epoch: epoch.to_owned(),
        next: page.next,
        reset: false,
        has_more: page.next < head,
        folders,
        messages,
        events,
    })
}
