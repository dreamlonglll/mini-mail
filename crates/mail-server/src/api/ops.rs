//! `POST /v1/ops`：批量写操作（设计文档 6.3）。
//!
//! 逐条处理，结果顺序与请求一致：
//! - 条数超过 `MAX_OPS_PER_REQUEST` 整个请求返回 400；
//! - 该设备无权访问操作的账户：该条 `rejected`（`forbidden`）；
//! - `op_id` 当作不透明字符串（不解析格式），按 (设备 id, `op_id`) 去重（`server.db` 的幂等记录，
//!   保留 7 天）：受理过的返回 `duplicate`；同一 `op_id` 配了不同内容返回 `rejected`（`conflict`）；
//! - 执行方式与桌面端完全一致：改服务器本地库并排进服务器的 `pending_ops`，处理完一批后
//!   让同步引擎回写 IMAP（`flush_pending_ops`），返回 `accepted`；文件夹的新建、改名、删除先改本地库，
//!   再交给同步引擎执行；
//! - 定位不到邮件或文件夹：`rejected`（`not_found`）；文件夹的 UIDVALIDITY 与操作里的不一致
//!   （服务器还没同步过的文件夹按邮件行自己的 UIDVALIDITY 核对）：`rejected`（`uidvalidity_changed`）；
//!   系统文件夹不能改名 / 删除、目标不能存放邮件等：`bad_request`；
//!   重名：`conflict`。被拒绝的操作不记幂等记录，重试时重新判断。
//!
//! 受理之后 IMAP 回写失败时，同步引擎回滚本地库，正确状态随变更流下发，并附一条
//! `operation_failed` 事件；`op_id` 由 [`OpsTracker`](crate::ops_tracker::OpsTracker) 尽力推断，
//! 推断不出时为空。
//!
//! 整批操作（逐条登记、执行、记结果，最后通知回写）在独立任务里执行（[`AppState::spawn_detached`]），
//! handler 只等它的结果：客户端中途断开、handler 被丢弃时这一批照样做完、照样通知同步引擎回写，
//! 不会留下「处理中」的占位却没执行，也不会执行了却没记结果、没触发回写。

use std::collections::BTreeSet;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use mail_core::model::{AccountId, FolderId, FolderRole, MessageId};
use mail_core::relay::proto::{
    DeviceInfo, ErrorDetail, MAX_OPS_PER_REQUEST, MessageLocator, Op, OpItem, OpResult, OpStatus,
    OpsRequest, OpsResponse, error_code,
};
use mail_core::store::Store;

use super::locate::{Located, locate};
use super::{ApiError, ApiJson, ApiResult, AppState, Authed, WriteScope};
use crate::db::IdempotencyState;
use crate::ops_tracker::FolderOp;
use crate::secret;

/// `op_id` 的长度上限。
const MAX_OP_ID_LEN: usize = 200;
/// 同一 `op_id` 正在被另一个请求处理时，最多等几次。
const BUSY_RETRIES: usize = 10;
const BUSY_RETRY_DELAY: Duration = Duration::from_millis(200);
/// 处理中占位超过这么久没有结果，认为是进程中途退出留下的，可以重新处理。
const STALE_IN_PROGRESS_SECS: i64 = 120;

/// 一条操作被拒绝的原因。
#[derive(Debug)]
struct Rejection {
    code: &'static str,
    message: String,
}

impl Rejection {
    fn new(code: &'static str, message: impl Into<String>) -> Rejection {
        Rejection {
            code,
            message: message.into(),
        }
    }

    fn not_found(message: impl Into<String>) -> Rejection {
        Rejection::new(error_code::NOT_FOUND, message)
    }

    fn bad_request(message: impl Into<String>) -> Rejection {
        Rejection::new(error_code::BAD_REQUEST, message)
    }

    fn conflict(message: impl Into<String>) -> Rejection {
        Rejection::new(error_code::CONFLICT, message)
    }

    fn internal() -> Rejection {
        Rejection::new(error_code::INTERNAL, "服务器内部错误")
    }
}

/// 受理一条操作后需要做的事。
struct Effect {
    account: AccountId,
    /// 排进了回写队列，处理完这批后通知同步引擎回写。
    flush: bool,
}

/// 幂等检查的结果。
enum Begin {
    New,
    Duplicate,
    Rejected(Rejection),
}

pub(super) async fn ops(
    State(state): State<AppState>,
    auth: Authed<WriteScope>,
    ApiJson(request): ApiJson<OpsRequest>,
) -> ApiResult<Json<OpsResponse>> {
    if request.ops.len() > MAX_OPS_PER_REQUEST {
        return Err(ApiError::bad_request(format!(
            "一次最多提交 {MAX_OPS_PER_REQUEST} 条操作"
        )));
    }
    let task = state.spawn_detached(process_batch(state.clone(), auth.device, request.ops));
    let results = task.await.map_err(ApiError::internal)?;
    Ok(Json(OpsResponse { results }))
}

/// 处理一整批操作并通知回写（在独立任务里执行，见模块说明）。
async fn process_batch(state: AppState, device: DeviceInfo, ops: Vec<OpItem>) -> Vec<OpResult> {
    let mut results = Vec::with_capacity(ops.len());
    let mut flush = BTreeSet::new();
    let mut changed = false;
    for item in ops {
        let (result, effect) = process(&state, &device, item).await;
        if let Some(effect) = effect {
            changed = true;
            if effect.flush {
                flush.insert(effect.account);
            }
        }
        results.push(result);
    }
    state.hub.with_engine(|engine| {
        for account in &flush {
            engine.flush_pending_ops(*account);
        }
    });
    if changed {
        state.hub.notify_changed();
    }
    results
}

async fn process(
    state: &AppState,
    device: &DeviceInfo,
    item: OpItem,
) -> (OpResult, Option<Effect>) {
    // op_id 是不透明字符串：原样用于去重和回显，不解析、不改写（客户端可能带 `.v{version}` 之类的后缀）。
    let op_id = item.op_id;
    let rejected = |op_id: String, rejection: Rejection| OpResult {
        op_id,
        status: OpStatus::Rejected,
        error: Some(ErrorDetail {
            code: rejection.code.to_owned(),
            message: rejection.message,
        }),
    };
    if op_id.trim().is_empty() || op_id.len() > MAX_OP_ID_LEN {
        return (
            rejected(
                op_id,
                Rejection::bad_request(format!(
                    "op_id 不能为空，且不能超过 {MAX_OP_ID_LEN} 个字节"
                )),
            ),
            None,
        );
    }
    let account = item.op.account();
    if !device.can_access_account(account) {
        return (
            rejected(
                op_id,
                Rejection::new(
                    error_code::FORBIDDEN,
                    format!("该设备无权访问账户 {account}"),
                ),
            ),
            None,
        );
    }

    let key = format!("op:{op_id}");
    let request_hash = match serde_json::to_vec(&item.op) {
        Ok(bytes) => secret::sha256(&bytes),
        Err(err) => {
            log::error!("序列化写操作失败：{err}");
            return (rejected(op_id, Rejection::internal()), None);
        }
    };
    match begin(state, &device.id, &key, request_hash).await {
        Begin::New => {}
        Begin::Duplicate => {
            return (
                OpResult {
                    op_id,
                    status: OpStatus::Duplicate,
                    error: None,
                },
                None,
            );
        }
        Begin::Rejected(rejection) => return (rejected(op_id, rejection), None),
    }

    let outcome = execute(state, account, &op_id, item.op).await;
    let device_id = device.id.clone();
    match outcome {
        Ok(effect) => {
            let accepted = OpResult {
                op_id: op_id.clone(),
                status: OpStatus::Accepted,
                error: None,
            };
            let response = serde_json::to_string(&accepted).unwrap_or_default();
            if let Err(err) = state
                .with_db(move |db| db.idempotency_finish(&device_id, &key, &response))
                .await
            {
                log::warn!("记录写操作 {op_id} 的幂等结果失败：{}", err.message());
            }
            (accepted, Some(effect))
        }
        Err(rejection) => {
            if let Err(err) = state
                .with_db(move |db| db.idempotency_abort(&device_id, &key))
                .await
            {
                log::warn!("撤销写操作 {op_id} 的幂等占位失败：{}", err.message());
            }
            (rejected(op_id, rejection), None)
        }
    }
}

/// 登记幂等键。另一个请求正在处理同一 `op_id` 时稍等片刻；占位太旧时视为残留，重新处理。
async fn begin(state: &AppState, device_id: &str, key: &str, request_hash: [u8; 32]) -> Begin {
    for _ in 0..BUSY_RETRIES {
        let now = crate::now_unix();
        let (device, k) = (device_id.to_owned(), key.to_owned());
        let begun = state
            .with_db(move |db| db.idempotency_begin(&device, &k, &request_hash, now))
            .await;
        match begun {
            Ok(IdempotencyState::New) => return Begin::New,
            Ok(IdempotencyState::Done(_)) => return Begin::Duplicate,
            Ok(IdempotencyState::Mismatch) => {
                return Begin::Rejected(Rejection::conflict(
                    "这个 op_id 已用于另一条内容不同的操作",
                ));
            }
            Ok(IdempotencyState::InProgress { since }) => {
                if now - since > STALE_IN_PROGRESS_SECS {
                    let (device, k) = (device_id.to_owned(), key.to_owned());
                    let reclaimed = state
                        .with_db(move |db| db.idempotency_reclaim_stale(&device, &k, since))
                        .await;
                    if reclaimed.is_err() {
                        return Begin::Rejected(Rejection::internal());
                    }
                    continue;
                }
                tokio::time::sleep(BUSY_RETRY_DELAY).await;
            }
            Err(_) => return Begin::Rejected(Rejection::internal()),
        }
    }
    Begin::Rejected(Rejection::conflict("同一操作正在处理中，请稍后重试"))
}

async fn execute(
    state: &AppState,
    account: AccountId,
    op_id: &str,
    op: Op,
) -> Result<Effect, Rejection> {
    match op {
        Op::CreateFolder { account, path } => create_folder(state, account, op_id, path).await,
        Op::RenameFolder {
            account,
            old_path,
            new_path,
        } => rename_folder(state, account, op_id, old_path, new_path).await,
        Op::DeleteFolder { account, path } => delete_folder(state, account, op_id, path).await,
        message_op => {
            let tracker = state.clone();
            let op_id = op_id.to_owned();
            let outcome = state
                .with_mail_blocking(move |store| {
                    let before = store.pending_op_briefs(account)?;
                    let outcome = apply_message_op(store, &message_op)?;
                    if matches!(outcome, Ok(true)) {
                        let after = store.pending_op_briefs(account)?;
                        tracker.ops.track_rows(account, &op_id, &before, &after);
                    }
                    Ok(outcome)
                })
                .await;
            match outcome {
                Ok(Ok(flush)) => Ok(Effect { account, flush }),
                Ok(Err(rejection)) => Err(rejection),
                Err(err) => {
                    log::error!("执行写操作失败：{err:#}");
                    Err(Rejection::internal())
                }
            }
        }
    }
}

/// 执行邮件类操作（会阻塞）。返回是否排进了回写队列。
fn apply_message_op(store: &mut Store, op: &Op) -> anyhow::Result<Result<bool, Rejection>> {
    let queued = match op {
        Op::SetSeen { message, seen } => {
            let (id, _) = match resolve(store, message)? {
                Ok(found) => found,
                Err(rejection) => return Ok(Err(rejection)),
            };
            store.queue_set_seen(id, *seen)?
        }
        Op::SetFlagged { message, flagged } => {
            let (id, _) = match resolve(store, message)? {
                Ok(found) => found,
                Err(rejection) => return Ok(Err(rejection)),
            };
            let current = store.message(id)?.map(|m| m.flags.flagged);
            if current == Some(*flagged) {
                false
            } else {
                store
                    .queue_toggle_flagged(id)?
                    .is_some_and(|(_, queued)| queued)
            }
        }
        Op::SetAnswered { message, answered } => {
            let (id, _) = match resolve(store, message)? {
                Ok(found) => found,
                Err(rejection) => return Ok(Err(rejection)),
            };
            let current = store.message(id)?.map(|m| m.flags.answered);
            if current == Some(*answered) {
                false
            } else {
                store.queue_set_answered(id, *answered)?
            }
        }
        Op::Move { message, to_folder } => {
            let (id, source) = match resolve(store, message)? {
                Ok(found) => found,
                Err(rejection) => return Ok(Err(rejection)),
            };
            let Some(dest) = store.folder_by_path(message.account, to_folder)? else {
                return Ok(Err(Rejection::not_found(format!(
                    "目标文件夹「{to_folder}」不存在"
                ))));
            };
            if !dest.selectable {
                return Ok(Err(Rejection::bad_request(format!(
                    "文件夹「{to_folder}」不能存放邮件"
                ))));
            }
            if dest.id == source {
                false
            } else {
                store.queue_move_message(id, dest.id)?
            }
        }
        Op::Delete { message } => {
            let (id, _) = match resolve(store, message)? {
                Ok(found) => found,
                Err(rejection) => return Ok(Err(rejection)),
            };
            store.queue_delete_message(id)?
        }
        Op::MarkFolderAllSeen { account, folder } => {
            let Some(found) = store.folder_by_path(*account, folder)? else {
                return Ok(Err(Rejection::not_found(format!(
                    "文件夹「{folder}」不存在"
                ))));
            };
            store.queue_mark_folder_all_seen(found.id)?.1
        }
        Op::CreateFolder { .. } | Op::RenameFolder { .. } | Op::DeleteFolder { .. } => {
            return Ok(Err(Rejection::bad_request("不是邮件类操作")));
        }
    };
    Ok(Ok(queued))
}

/// 按定位找到邮件：文件夹不存在、UIDVALIDITY 变了、邮件不存在时拒绝。返回 (邮件 id, 文件夹 id)。
///
/// 服务器还没完整同步过的文件夹（刚移进「归档」「已删除」的邮件所在）按邮件行自己的 UIDVALIDITY 核对，
/// 见 [`locate`](super::locate)。
fn resolve(
    store: &Store,
    locator: &MessageLocator,
) -> anyhow::Result<Result<(MessageId, FolderId), Rejection>> {
    Ok(match locate(store, locator)? {
        Located::Found { message, folder } => Ok((message.id, folder)),
        Located::NoFolder => Err(Rejection::not_found(format!(
            "文件夹「{}」不存在",
            locator.folder
        ))),
        Located::UidValidityChanged(_) => Err(Rejection::new(
            error_code::UIDVALIDITY_CHANGED,
            format!(
                "文件夹「{}」的 UIDVALIDITY 已变化，请重新同步该文件夹",
                locator.folder
            ),
        )),
        Located::NoMessage => Err(Rejection::not_found("邮件不存在（可能已被移动或删除）")),
    })
}

async fn create_folder(
    state: &AppState,
    account: AccountId,
    op_id: &str,
    path: String,
) -> Result<Effect, Rejection> {
    let path = path.trim().to_owned();
    if path.is_empty() {
        return Err(Rejection::bad_request("文件夹名称不能为空"));
    }
    let created = run_folder_op(state, move |store| {
        if store.account(account)?.is_none() {
            return Ok(Err(Rejection::not_found(format!("账户 {account} 不存在"))));
        }
        if store.folder_by_path(account, &path)?.is_some() {
            return Ok(Err(Rejection::conflict(format!("文件夹「{path}」已存在"))));
        }
        // 层级分隔符沿用该账户已有文件夹的（收件箱优先），没有时用 `/`。
        let folders = store.folders_of(account)?;
        let delimiter = folders
            .iter()
            .find(|f| f.role == FolderRole::Inbox)
            .and_then(|f| f.delimiter)
            .or_else(|| folders.iter().find_map(|f| f.delimiter))
            .unwrap_or('/');
        let created = store.create_folder(account, &path, Some(delimiter), FolderRole::Other)?;
        Ok(Ok(created.path))
    })
    .await?;
    state.ops.track_folder_op(
        account,
        op_id,
        FolderOp::Create {
            path: created.clone(),
        },
    );
    state
        .hub
        .with_engine(|engine| engine.create_folder(account, created));
    Ok(Effect {
        account,
        flush: false,
    })
}

async fn rename_folder(
    state: &AppState,
    account: AccountId,
    op_id: &str,
    old_path: String,
    new_path: String,
) -> Result<Effect, Rejection> {
    let new_path = new_path.trim().to_owned();
    if new_path.is_empty() {
        return Err(Rejection::bad_request("新文件夹名称不能为空"));
    }
    let old = old_path.clone();
    let renamed = run_folder_op(state, move |store| {
        let Some(folder) = store.folder_by_path(account, &old)? else {
            return Ok(Err(Rejection::not_found(format!("文件夹「{old}」不存在"))));
        };
        if folder.role.is_protected_system() {
            return Ok(Err(Rejection::bad_request("系统文件夹不能重命名")));
        }
        if folder.path == new_path {
            return Ok(Ok(None));
        }
        if store.folder_by_path(account, &new_path)?.is_some() {
            return Ok(Err(Rejection::conflict(format!(
                "目标文件夹名称「{new_path}」已存在"
            ))));
        }
        Ok(Ok(Some(store.rename_folder(folder.id, &new_path)?.path)))
    })
    .await?;
    if let Some(renamed) = renamed {
        state.ops.track_folder_op(
            account,
            op_id,
            FolderOp::Rename {
                old_path: old_path.clone(),
                new_path: renamed.clone(),
            },
        );
        state
            .hub
            .with_engine(|engine| engine.rename_folder(account, old_path, renamed));
    }
    Ok(Effect {
        account,
        flush: false,
    })
}

async fn delete_folder(
    state: &AppState,
    account: AccountId,
    op_id: &str,
    path: String,
) -> Result<Effect, Rejection> {
    let deleted = run_folder_op(state, move |store| {
        let Some(folder) = store.folder_by_path(account, &path)? else {
            return Ok(Err(Rejection::not_found(format!("文件夹「{path}」不存在"))));
        };
        if folder.role.is_protected_system() {
            return Ok(Err(Rejection::bad_request("系统文件夹不能删除")));
        }
        Ok(Ok(store.delete_folder(folder.id)?))
    })
    .await?;
    state.ops.track_folder_op(
        account,
        op_id,
        FolderOp::Delete {
            path: deleted.clone(),
        },
    );
    state
        .hub
        .with_engine(|engine| engine.delete_folder(account, deleted));
    Ok(Effect {
        account,
        flush: false,
    })
}

/// 在阻塞线程里执行文件夹操作的本地部分；库出错时按内部错误拒绝。
async fn run_folder_op<T, F>(state: &AppState, f: F) -> Result<T, Rejection>
where
    T: Send + 'static,
    F: FnOnce(&mut Store) -> anyhow::Result<Result<T, Rejection>> + Send + 'static,
{
    match state.with_mail_blocking(f).await {
        Ok(result) => result,
        Err(err) => {
            log::error!("执行文件夹操作失败：{err:#}");
            Err(Rejection::internal())
        }
    }
}
