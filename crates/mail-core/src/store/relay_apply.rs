//! 经服务器（mail-server）收发的账户：把服务器下发的变更流与信头页写进本地库。
//!
//! 只有同步引擎的 `server_worker` 调用这里的写入函数，规则与直连模式保持一致：
//!
//! - 邮件按「文件夹 + UID」定位，写库复用 `upsert_message_tx`：本地已下载的正文、附件、密送随行保留；
//!   本地乐观操作产生的占位行（`uidvalidity IS NULL`）在服务器下发真实行时按 Message-ID
//!   （没有时按主题 + 发件人 + 日期）就地升级，不会出现重复行；
//! - 还有待回写 `pending_ops` 的邮件，服务器下发的旧标记不覆盖本地刚做的修改（同 `sync_flags_batch`）；
//!   待回写的移动、删除的源位置不会被旧快照「复活」；
//! - 文件夹分「已同步」（本地记下了 UIDVALIDITY，计数按本地邮件算）和「未同步」（计数取服务器快照，
//!   邮件等用户打开时再拉，相当于直连模式的 `STATUS`）。变更流只往已同步文件夹的本地窗口里补邮件：
//!   比本地最早一封还早的旧邮件不插入，否则「加载更早邮件」会从它开始往前翻，跳过中间一段；
//! - 一批变更在一个事务里写完，游标随同一事务更新。

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{Result, anyhow};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use super::{
    Store, alloc_local_placeholder_uid_tx, backfill_pending_flag_ops_tx, drop_outdated_messages_tx,
    drop_outdated_uid_row_tx, folder_has_mark_all_seen_pending_tx, pending_targets_in_folder_tx,
    recount_folder_tx, role_to_str, str_to_role, upsert_message_tx,
};
use crate::model::{
    AccountId, Address, Flags, FolderId, FolderRole, MailServerId, MessageId, MessageSummary,
};
use crate::relay::proto::{
    AccountSyncStatus, ChangeBatch, FolderChange, FolderSnapshot, MessageChange, MessageSnapshot,
    ServerEvent,
};

/// `pending_ops` 里经服务器账户的文件夹操作（新建、改名、删除）的 `op_kind`。
///
/// 直连模式不认识这种记录（`list_pending_ops` 会跳过），只有 `server_worker` 读写。
const RELAY_FOLDER_OP_KIND: &str = "relay_folder_op";
/// 标记类待回写操作：邮件被服务器删掉后这些操作已无意义，随邮件一起清掉。
const FLAG_OP_KINDS_SQL: &str = "('set_seen', 'set_flagged', 'set_answered')";

/// 经服务器账户的本地 id 与服务器上的账户 id 对照。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RelayAccountRef {
    /// 本地 `accounts.id`。
    pub local: AccountId,
    /// 服务器上的账户 id（`accounts.remote_account_id`）。
    pub remote: AccountId,
}

/// [`Store::apply_relay_changes`] 的选项。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RelayApplyOptions {
    /// 这一批带的是全部文件夹的完整快照（`reset`）：本地有、快照里没有的文件夹会被移除。
    pub full_snapshot: bool,
    /// 收件箱里新出现的未读邮件计入 [`RelayApplied::new_mail`]（初始同步和 `reset` 时不提醒）。
    pub notify_new: bool,
    /// 在同一事务里把游标和 epoch 更新为这一批的 `next` / `epoch`。
    pub save_cursor: bool,
}

/// 收件箱里新到的一封未读邮件，供同步引擎预取正文、发 `NewMail`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayNewMail {
    pub account_id: AccountId,
    pub folder_id: FolderId,
    pub message_id: MessageId,
    pub uid: u32,
    pub size: u32,
    pub subject: String,
    pub from: Option<Address>,
}

/// 服务器回写 IMAP 失败（变更流的 `operation_failed` 事件），已映射到本地 id。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayOpFailure {
    pub account_id: AccountId,
    pub folder_id: Option<FolderId>,
    /// 对应提交时的 `op_id`；服务器自己发起的操作没有。
    pub op_id: Option<String>,
    pub message: String,
}

/// 一批变更写库后的结果，同步引擎据此给界面发事件。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RelayApplied {
    /// 文件夹有增删改的账户（发 `FoldersUpdated`）。
    pub folders_changed: BTreeSet<AccountId>,
    /// 邮件有增删改的 `(账户, 文件夹)`（发 `MessagesUpdated`）。
    pub messages_changed: BTreeSet<(AccountId, FolderId)>,
    /// 收件箱新到的未读邮件。
    pub new_mail: Vec<RelayNewMail>,
    /// 服务器回写失败的事件。
    pub failures: Vec<RelayOpFailure>,
    /// 服务器上账户同步状态的变化。
    pub account_states: Vec<(AccountId, AccountSyncStatus)>,
}

/// 一页信头（`/v1/folders/older` 或 `/v1/search` 的结果）的种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayPageKind {
    /// 文件夹最新的一页（初始同步、同步单个文件夹）：顺带清掉本地有、服务器已经没有的邮件。
    Latest { has_more: bool },
    /// 更早的一页（加载更早邮件）。
    Older,
    /// 服务器端搜索命中的信头。
    Search,
}

/// [`Store::apply_relay_page`] 的结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RelayPageApplied {
    /// 写入（新增或更新）的本地邮件 id，顺序与输入一致。
    pub ids: Vec<MessageId>,
    /// 新插入的封数。
    pub inserted: usize,
    /// 清掉的本地邮件封数（服务器上已不存在）。
    pub removed: usize,
    /// 文件夹的 UIDVALIDITY 变了，旧邮件已清空。
    pub invalidated: bool,
    /// 收件箱新到的未读邮件（只在已同步过的收件箱刷新最新一页时产生）。
    pub new_mail: Vec<RelayNewMail>,
}

impl RelayPageApplied {
    /// 本地数据是否有变化。
    pub fn changed(&self) -> bool {
        !self.ids.is_empty() || self.removed > 0 || self.invalidated
    }
}

/// 经服务器账户的一封邮件在本地的位置，下载正文等按它向服务器定位。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayMessageTarget {
    pub account_id: AccountId,
    pub folder_id: FolderId,
    pub folder_path: String,
    pub uid: u32,
    /// 本地占位行（等待服务器确认新位置）为 `None`。
    pub uidvalidity: Option<u32>,
}

/// 经服务器账户的文件夹操作，持久化在 `pending_ops` 里，离线也不会丢。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RelayFolderOp {
    Create { path: String },
    Rename { old_path: String, new_path: String },
    Delete { path: String },
}

/// 排队中的一条文件夹操作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedRelayFolderOp {
    /// `pending_ops.id`。
    pub id: i64,
    pub version: i64,
    pub account_id: AccountId,
    pub op: RelayFolderOp,
}

impl Store {
    /// 把变更流的一批变更写进本地库（单个事务）。
    ///
    /// `accounts` 是这台服务器名下的本地账户，不在其中的服务器账户直接忽略。
    pub fn apply_relay_changes(
        &mut self,
        server_id: MailServerId,
        accounts: &[RelayAccountRef],
        batch: &ChangeBatch,
        options: RelayApplyOptions,
    ) -> Result<RelayApplied> {
        let by_remote: HashMap<AccountId, AccountId> =
            accounts.iter().map(|a| (a.remote, a.local)).collect();
        let tx = self.write_tx()?;
        let mut out = RelayApplied::default();

        // 1. 文件夹：先于邮件写，邮件按路径找文件夹。
        let mut snapshot: HashMap<AccountId, HashSet<String>> = HashMap::new();
        for change in &batch.folders {
            match change {
                FolderChange::Upsert(snap) => {
                    let Some(&account_id) = by_remote.get(&snap.account) else {
                        continue;
                    };
                    snapshot
                        .entry(account_id)
                        .or_default()
                        .insert(snap.path.clone());
                    if let Some(invalidated) = upsert_relay_folder_tx(&tx, account_id, snap)? {
                        out.messages_changed.insert((account_id, invalidated));
                    }
                    out.folders_changed.insert(account_id);
                }
                FolderChange::Delete(loc) => {
                    let Some(&account_id) = by_remote.get(&loc.account) else {
                        continue;
                    };
                    if let Some(folder) = folder_by_path_tx(&tx, account_id, &loc.path)?
                        && remove_local_folder_tx(&tx, account_id, folder.id, folder.role, None)?
                    {
                        out.folders_changed.insert(account_id);
                    }
                }
            }
        }
        if options.full_snapshot {
            // 快照里一个文件夹都没有的账户（服务器上已移除或无权访问）保持原样，不清空。
            for (&account_id, keep) in &snapshot {
                if prune_relay_folders_tx(&tx, account_id, keep)? > 0 {
                    out.folders_changed.insert(account_id);
                }
            }
        }

        // 2. 邮件。
        let mut folders: HashMap<(AccountId, String), Option<LocalFolder>> = HashMap::new();
        let mut guards: HashMap<FolderId, PendingGuard> = HashMap::new();
        // 有改动的文件夹 → (账户, 是否已同步)
        let mut touched: HashMap<FolderId, (AccountId, bool)> = HashMap::new();
        for change in &batch.messages {
            let (remote, path) = match change {
                MessageChange::Upsert(snap) => (snap.account, &snap.folder),
                MessageChange::Delete(loc) => (loc.account, &loc.folder),
            };
            let Some(&account_id) = by_remote.get(&remote) else {
                continue;
            };
            let key = (account_id, path.clone());
            if let Entry::Vacant(slot) = folders.entry(key.clone()) {
                slot.insert(folder_by_path_tx(&tx, account_id, path)?);
            }
            let Some(folder) = folders.get_mut(&key).and_then(Option::as_mut) else {
                log::debug!("变更流里的邮件所在文件夹「{path}」本地不存在，已跳过");
                continue;
            };
            match change {
                MessageChange::Upsert(snap) => {
                    // 快照总是服务器的当前值：已同步文件夹的 UIDVALIDITY 变了就清掉旧邮件，改用新值。
                    if let Some(local_uv) = folder.uidvalidity
                        && local_uv != snap.uidvalidity
                    {
                        invalidate_folder_tx(&tx, folder.id, snap.uidvalidity)?;
                        folder.uidvalidity = Some(snap.uidvalidity);
                        guards.remove(&folder.id);
                        out.messages_changed.insert((account_id, folder.id));
                    }
                    let policy = if folder.uidvalidity.is_some() {
                        InsertPolicy::Window
                    } else {
                        InsertPolicy::Never
                    };
                    let guard = match guards.entry(folder.id) {
                        Entry::Occupied(slot) => slot.into_mut(),
                        Entry::Vacant(slot) => slot.insert(PendingGuard::load(&tx, folder.id)?),
                    };
                    match upsert_snapshot_tx(&tx, account_id, folder, guard, snap, policy)? {
                        Upserted::Skipped => {}
                        Upserted::Updated(_) | Upserted::Dropped => {
                            touched.insert(folder.id, (account_id, folder.uidvalidity.is_some()));
                        }
                        Upserted::Inserted(id) => {
                            touched.insert(folder.id, (account_id, folder.uidvalidity.is_some()));
                            if options.notify_new && folder.role == FolderRole::Inbox && !snap.seen
                            {
                                out.new_mail
                                    .push(new_mail_of(account_id, folder.id, id, snap));
                            }
                        }
                    }
                }
                MessageChange::Delete(loc) => {
                    if delete_real_row_tx(&tx, folder.id, loc.uid, loc.uidvalidity)?.is_some() {
                        touched.insert(folder.id, (account_id, folder.uidvalidity.is_some()));
                    }
                }
            }
        }
        for (&folder_id, &(account_id, synced)) in &touched {
            // 未同步文件夹的计数来自服务器快照，不按本地零星几行重算。
            if synced {
                recount_folder_tx(&tx, folder_id)?;
            }
            out.messages_changed.insert((account_id, folder_id));
        }

        // 3. 事件。
        for event in &batch.events {
            match event {
                ServerEvent::OperationFailed {
                    account,
                    op_id,
                    folder,
                    message,
                } => {
                    let Some(&account_id) = by_remote.get(account) else {
                        continue;
                    };
                    let folder_id = match folder {
                        Some(path) => folder_by_path_tx(&tx, account_id, path)?.map(|f| f.id),
                        None => None,
                    };
                    out.failures.push(RelayOpFailure {
                        account_id,
                        folder_id,
                        op_id: op_id.clone(),
                        message: message.clone(),
                    });
                }
                ServerEvent::AccountState { account, state } => {
                    if let Some(&account_id) = by_remote.get(account) {
                        out.account_states.push((account_id, state.clone()));
                    }
                }
                ServerEvent::Unknown => {}
            }
        }

        // 4. 游标与 epoch 随同一事务提交。
        if options.save_cursor {
            let affected = tx.execute(
                "UPDATE mail_servers SET change_cursor = ?1, server_epoch = ?2 WHERE id = ?3",
                params![batch.next, batch.epoch.trim(), server_id],
            )?;
            if affected == 0 {
                return Err(anyhow!("未找到邮件服务器 id={server_id}"));
            }
        }
        tx.commit()?;
        Ok(out)
    }

    /// 把一页信头写进本地库（单个事务）。`folder_id` 是这一页所在的本地文件夹。
    ///
    /// - [`RelayPageKind::Latest`]：文件夹改用这一页的 UIDVALIDITY（变了就清掉旧邮件），并清掉本地有、
    ///   服务器已经没有的邮件：UID 落在这一页范围内却不在页里的；`has_more = false` 时比这一页还早的也清掉；
    /// - [`RelayPageKind::Older`]：同样对齐 UIDVALIDITY，只增补不清理；
    /// - [`RelayPageKind::Search`]：已同步文件夹只收 UIDVALIDITY 一致的命中，不改文件夹状态。
    ///
    /// `uidvalidity` 是这一页所在文件夹在服务器上的 UIDVALIDITY；`/v1/folders/older` 用 0 表示服务器
    /// 还不知道（还没能同步这个文件夹）。未知（`None` 或 0）时 Latest / Older 页什么都不写：既不能把 0
    /// 记成文件夹的 UIDVALIDITY，也不能据此清掉本地邮件。
    ///
    /// `notify_new` 为真且文件夹是已同步过的收件箱时，刷新最新一页新出现的未读邮件计入 `new_mail`。
    pub fn apply_relay_page(
        &mut self,
        folder_id: FolderId,
        kind: RelayPageKind,
        uidvalidity: Option<u32>,
        messages: &[MessageSnapshot],
        notify_new: bool,
    ) -> Result<RelayPageApplied> {
        let uidvalidity = uidvalidity.filter(|uv| *uv != 0);
        if matches!(kind, RelayPageKind::Latest { .. } | RelayPageKind::Older)
            && uidvalidity.is_none()
        {
            return Ok(RelayPageApplied::default());
        }
        let tx = self.write_tx()?;
        let Some((account_id, mut folder)) = folder_by_id_tx(&tx, folder_id)? else {
            return Err(anyhow!("本地未找到文件夹 id={folder_id}"));
        };
        let mut out = RelayPageApplied::default();
        let prev_uv = folder.uidvalidity;
        let prev_max = max_real_uid_tx(&tx, folder_id)?;

        if matches!(kind, RelayPageKind::Latest { .. } | RelayPageKind::Older)
            && let Some(uv) = uidvalidity
            && prev_uv != Some(uv)
        {
            drop_outdated_messages_tx(&tx, folder_id, prev_uv, uv)?;
            out.invalidated = prev_uv.is_some();
            tx.execute(
                "UPDATE folders SET uidvalidity = ?1 WHERE id = ?2",
                params![uv, folder_id],
            )?;
            folder.uidvalidity = Some(uv);
        }

        let guard = PendingGuard::load(&tx, folder_id)?;
        let notify_new = notify_new
            && matches!(kind, RelayPageKind::Latest { .. })
            && folder.role == FolderRole::Inbox
            && prev_uv.is_some()
            && !out.invalidated;
        let mut page_uids = HashSet::new();
        for snap in messages {
            if let Some(local_uv) = folder.uidvalidity
                && snap.uidvalidity != local_uv
            {
                continue;
            }
            page_uids.insert(snap.uid);
            match upsert_snapshot_tx(&tx, account_id, &folder, &guard, snap, InsertPolicy::Always)?
            {
                Upserted::Skipped => {}
                Upserted::Dropped => out.removed += 1,
                Upserted::Updated(id) => out.ids.push(id),
                Upserted::Inserted(id) => {
                    out.ids.push(id);
                    out.inserted += 1;
                    if notify_new && snap.uid > prev_max && !snap.seen {
                        out.new_mail
                            .push(new_mail_of(account_id, folder_id, id, snap));
                    }
                }
            }
        }

        if let RelayPageKind::Latest { has_more } = kind {
            let page_min = page_uids.iter().copied().min();
            out.removed += prune_missing_rows_tx(&tx, folder_id, &page_uids, page_min, has_more)?;
        }
        if out.changed() && folder.uidvalidity.is_some() {
            recount_folder_tx(&tx, folder_id)?;
        }
        tx.commit()?;
        Ok(out)
    }

    /// 经服务器账户的一封邮件在本地的位置（文件夹路径 + UID + UIDVALIDITY）。
    pub fn relay_message_target(
        &self,
        message_id: MessageId,
    ) -> Result<Option<RelayMessageTarget>> {
        let target = self
            .conn
            .query_row(
                "SELECT m.account_id, m.folder_id, f.path, m.uid, m.uidvalidity
                   FROM messages m
                   JOIN folders f ON f.id = m.folder_id
                  WHERE m.id = ?1",
                [message_id],
                |r| {
                    Ok(RelayMessageTarget {
                        account_id: r.get(0)?,
                        folder_id: r.get(1)?,
                        folder_path: r.get(2)?,
                        uid: r.get(3)?,
                        uidvalidity: r.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(target)
    }

    /// 初始同步或全量重同步完成后，记下这台服务器的 epoch 与变更流游标。
    pub fn set_relay_sync_point(
        &mut self,
        server_id: MailServerId,
        epoch: &str,
        cursor: i64,
    ) -> Result<()> {
        let affected = self.conn.execute(
            "UPDATE mail_servers SET server_epoch = ?1, change_cursor = ?2 WHERE id = ?3",
            params![epoch.trim(), cursor, server_id],
        )?;
        if affected == 0 {
            return Err(anyhow!("未找到邮件服务器 id={server_id}"));
        }
        Ok(())
    }

    /// 服务器受理了移动 / 删除，之后回写 IMAP 却失败（`operation_failed`）时，把本地占位行放回原位置。
    ///
    /// 占位行已经升级成真实行（说明移动其实成功了）时不动；原位置已经有服务器回滚后下发的真实行时，
    /// 把占位行上的待回写标记挪过去并删掉占位行。返回需要刷新的文件夹。
    pub fn restore_relay_relocation(
        &mut self,
        message_id: MessageId,
        origin_folder: FolderId,
        origin_uid: u32,
        origin_uidvalidity: Option<u32>,
    ) -> Result<Vec<FolderId>> {
        let tx = self.write_tx()?;
        let row: Option<(FolderId, Option<u32>)> = tx
            .query_row(
                "SELECT folder_id, uidvalidity FROM messages WHERE id = ?1",
                [message_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((current_folder, None)) = row else {
            return Ok(Vec::new());
        };
        let origin_exists: Option<FolderId> = tx
            .query_row(
                "SELECT id FROM folders WHERE id = ?1",
                [origin_folder],
                |r| r.get(0),
            )
            .optional()?;
        if origin_exists.is_none() {
            return Ok(Vec::new());
        }
        let real: Option<(MessageId, Option<u32>)> = tx
            .query_row(
                "SELECT id, uidvalidity FROM messages WHERE folder_id = ?1 AND uid = ?2 AND id != ?3",
                params![origin_folder, origin_uid, message_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match real {
            // 服务器重置过编号，这个 UID 已经是另一封邮件：标记不能挪给它，原邮件会以新编号下发。
            Some((_, real_uv)) if real_uv != origin_uidvalidity => {
                delete_message_row_tx(&tx, message_id)?;
            }
            Some((real_id, _)) => {
                tx.execute(
                    &format!(
                        "UPDATE pending_ops
                            SET message_id = ?1, folder_id = ?2, uid = ?3, uidvalidity = ?4
                          WHERE message_id = ?5 AND uidvalidity IS NULL
                            AND op_kind IN {FLAG_OP_KINDS_SQL}"
                    ),
                    params![
                        real_id,
                        origin_folder,
                        origin_uid,
                        origin_uidvalidity,
                        message_id
                    ],
                )?;
                tx.execute("DELETE FROM messages WHERE id = ?1", [message_id])?;
            }
            None => {
                tx.execute(
                    "UPDATE messages SET folder_id = ?1, uid = ?2, uidvalidity = ?3 WHERE id = ?4",
                    params![origin_folder, origin_uid, origin_uidvalidity, message_id],
                )?;
                if let Some(uv) = origin_uidvalidity {
                    backfill_pending_flag_ops_tx(&tx, message_id, origin_folder, origin_uid, uv)?;
                }
            }
        }
        recount_folder_tx(&tx, current_folder)?;
        recount_folder_tx(&tx, origin_folder)?;
        tx.commit()?;
        Ok(vec![current_folder, origin_folder])
    }

    /// 把经服务器账户的一条文件夹操作排进 `pending_ops`，返回记录 id。
    pub fn queue_relay_folder_op(
        &mut self,
        account_id: AccountId,
        op: &RelayFolderOp,
    ) -> Result<i64> {
        let json = serde_json::to_string(op)?;
        let now = chrono::Utc::now().timestamp();
        self.conn.execute(
            "INSERT INTO pending_ops
                (account_id, message_id, op_kind, folder_id, dest_folder_id, uid, uidvalidity,
                 flag_value, payload, snapshot_json, created_at)
             VALUES (?1, NULL, ?2, NULL, NULL, 0, NULL, 0, NULL, ?3, ?4)",
            params![account_id, RELAY_FOLDER_OP_KIND, json, now],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// 按入队顺序列出经服务器账户排队中的文件夹操作。
    pub fn list_relay_folder_ops(&self, account_id: AccountId) -> Result<Vec<QueuedRelayFolderOp>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, version, snapshot_json
               FROM pending_ops
              WHERE account_id = ?1 AND op_kind = ?2
              ORDER BY id ASC",
        )?;
        let rows = stmt
            .query_map(params![account_id, RELAY_FOLDER_OP_KIND], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut ops = Vec::with_capacity(rows.len());
        for (id, version, json) in rows {
            match json.as_deref().map(serde_json::from_str::<RelayFolderOp>) {
                Some(Ok(op)) => ops.push(QueuedRelayFolderOp {
                    id,
                    version,
                    account_id,
                    op,
                }),
                _ => log::warn!("无法解析排队中的文件夹操作 #{id}，已跳过"),
            }
        }
        Ok(ops)
    }
}

// ---------------------------------------------------------------------------
// 事务内的辅助函数
// ---------------------------------------------------------------------------

/// 本地文件夹的同步相关字段。
#[derive(Clone, Debug)]
struct LocalFolder {
    id: FolderId,
    role: FolderRole,
    /// `None` 表示还没同步过（只有服务器给的计数）。
    uidvalidity: Option<u32>,
}

fn map_local_folder(r: &rusqlite::Row<'_>) -> rusqlite::Result<LocalFolder> {
    Ok(LocalFolder {
        id: r.get(0)?,
        role: str_to_role(&r.get::<_, String>(1)?),
        uidvalidity: r.get(2)?,
    })
}

fn folder_by_path_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    path: &str,
) -> rusqlite::Result<Option<LocalFolder>> {
    tx.query_row(
        "SELECT id, role, uidvalidity FROM folders WHERE account_id = ?1 AND path = ?2",
        params![account_id, path],
        map_local_folder,
    )
    .optional()
}

fn folder_by_id_tx(
    tx: &Transaction<'_>,
    folder_id: FolderId,
) -> rusqlite::Result<Option<(AccountId, LocalFolder)>> {
    tx.query_row(
        "SELECT id, role, uidvalidity, account_id FROM folders WHERE id = ?1",
        [folder_id],
        |r| Ok((r.get(3)?, map_local_folder(r)?)),
    )
    .optional()
}

/// 插入或更新服务器下发的文件夹。已同步文件夹的 UIDVALIDITY 变了时清掉旧邮件，返回该文件夹 id。
fn upsert_relay_folder_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    snap: &FolderSnapshot,
) -> Result<Option<FolderId>> {
    let delimiter = snap.delimiter.map(|c| c.to_string());
    let existing = folder_by_path_tx(tx, account_id, &snap.path)?;
    let Some(folder) = existing else {
        tx.execute(
            "INSERT INTO folders (account_id, path, delimiter, role, selectable, unread, total)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                account_id,
                &snap.path,
                delimiter,
                role_to_str(snap.role),
                i64::from(snap.selectable),
                snap.unread,
                snap.total,
            ],
        )?;
        return Ok(None);
    };
    tx.execute(
        "UPDATE folders SET delimiter = ?1, role = ?2, selectable = ?3 WHERE id = ?4",
        params![
            delimiter,
            role_to_str(snap.role),
            i64::from(snap.selectable),
            folder.id
        ],
    )?;
    match (folder.uidvalidity, snap.uidvalidity) {
        (Some(old), Some(new)) if old != new => {
            invalidate_folder_tx(tx, folder.id, new)?;
            Ok(Some(folder.id))
        }
        (Some(_), _) => Ok(None),
        (None, _) => {
            // 未同步的文件夹：计数取服务器快照（相当于直连模式的 STATUS）。
            tx.execute(
                "UPDATE folders SET total = ?1, unread = ?2 WHERE id = ?3",
                params![snap.total, snap.unread, folder.id],
            )?;
            Ok(None)
        }
    }
}

/// 文件夹的 UIDVALIDITY 变了：清掉旧的真实邮件（本地草稿、占位行保留），改用新值。
fn invalidate_folder_tx(
    tx: &Transaction<'_>,
    folder_id: FolderId,
    uidvalidity: u32,
) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM messages WHERE folder_id = ?1 AND uidvalidity IS NOT NULL",
        [folder_id],
    )?;
    tx.execute(
        "UPDATE folders SET uidvalidity = ?1 WHERE id = ?2",
        params![uidvalidity, folder_id],
    )?;
    recount_folder_tx(tx, folder_id)
}

/// 全量快照里没有的本地文件夹一律移除；还在排队新建 / 改名的目标文件夹保留。
fn prune_relay_folders_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    keep: &HashSet<String>,
) -> Result<usize> {
    let mut queued_paths = HashSet::new();
    {
        let mut stmt = tx.prepare(
            "SELECT snapshot_json FROM pending_ops WHERE account_id = ?1 AND op_kind = ?2",
        )?;
        let rows = stmt.query_map(params![account_id, RELAY_FOLDER_OP_KIND], |r| {
            r.get::<_, Option<String>>(0)
        })?;
        for json in rows {
            match json?.as_deref().map(serde_json::from_str::<RelayFolderOp>) {
                Some(Ok(RelayFolderOp::Create { path })) => {
                    queued_paths.insert(path);
                }
                Some(Ok(RelayFolderOp::Rename { new_path, .. })) => {
                    queued_paths.insert(new_path);
                }
                _ => {}
            }
        }
    }
    let local: Vec<(FolderId, String, FolderRole)> = {
        let mut stmt = tx.prepare("SELECT id, path, role FROM folders WHERE account_id = ?1")?;
        stmt.query_map([account_id], |r| {
            Ok((r.get(0)?, r.get(1)?, str_to_role(&r.get::<_, String>(2)?)))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut removed = 0;
    for (id, path, role) in local {
        if keep.contains(&path) || queued_paths.contains(&path) {
            continue;
        }
        if remove_local_folder_tx(tx, account_id, id, role, Some(keep))? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// 删除一个本地文件夹（与 `reconcile_folders` 的规则一致）：其中仅本地的草稿与占位行
/// （`uidvalidity IS NULL`）先迁到同角色的保留文件夹，找不到再迁到草稿箱；都找不到时保留该文件夹，返回 `false`。
fn remove_local_folder_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    folder_id: FolderId,
    role: FolderRole,
    keep: Option<&HashSet<String>>,
) -> Result<bool> {
    let local_only: Vec<MessageId> = {
        let mut stmt =
            tx.prepare("SELECT id FROM messages WHERE folder_id = ?1 AND uidvalidity IS NULL")?;
        stmt.query_map([folder_id], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    if !local_only.is_empty() {
        let candidates: Vec<(FolderId, String, FolderRole, bool)> = {
            let mut stmt = tx.prepare(
                "SELECT id, path, role, selectable FROM folders
                  WHERE account_id = ?1 AND id != ?2
                  ORDER BY id ASC",
            )?;
            stmt.query_map(params![account_id, folder_id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    str_to_role(&r.get::<_, String>(2)?),
                    r.get::<_, i64>(3)? != 0,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let usable = |path: &String, selectable: bool| {
            selectable && keep.is_none_or(|keep| keep.contains(path))
        };
        let target = candidates
            .iter()
            .find(|(_, path, r, sel)| *r == role && usable(path, *sel))
            .or_else(|| {
                candidates
                    .iter()
                    .find(|(_, path, r, sel)| *r == FolderRole::Drafts && usable(path, *sel))
            })
            .map(|(id, ..)| *id);
        let Some(dest) = target else {
            log::warn!(
                "文件夹 id={folder_id} 中有 {} 封仅本地的邮件且找不到同角色的文件夹，暂时保留",
                local_only.len()
            );
            return Ok(false);
        };
        for id in local_only {
            let uid = alloc_local_placeholder_uid_tx(tx, dest)?;
            tx.execute(
                "UPDATE messages SET folder_id = ?1, uid = ?2 WHERE id = ?3",
                params![dest, uid, id],
            )?;
        }
        tx.execute(
            "UPDATE pending_ops SET dest_folder_id = ?1 WHERE dest_folder_id = ?2",
            params![dest, folder_id],
        )?;
        recount_folder_tx(tx, dest)?;
    }
    tx.execute(
        "DELETE FROM messages_fts WHERE rowid IN (SELECT id FROM messages WHERE folder_id = ?1)",
        [folder_id],
    )?;
    tx.execute("DELETE FROM folders WHERE id = ?1", [folder_id])?;
    Ok(true)
}

/// 文件夹里还有待回写操作的邮件：服务器下发的旧状态不能覆盖本地刚做的修改。
#[derive(Default)]
struct PendingGuard {
    uids: HashSet<u32>,
    message_ids: HashSet<MessageId>,
    mark_all_seen: bool,
}

impl PendingGuard {
    fn load(tx: &Transaction<'_>, folder_id: FolderId) -> rusqlite::Result<PendingGuard> {
        let (uids, message_ids) = pending_targets_in_folder_tx(tx, folder_id)?;
        Ok(PendingGuard {
            uids,
            message_ids,
            mark_all_seen: folder_has_mark_all_seen_pending_tx(tx, folder_id)?,
        })
    }

    /// 服务器快照的标记里，哪些要换成本地的值。
    fn keep_local_flags(&self, flags: &mut Flags, local: Flags, id: MessageId, uid: u32) {
        if self.message_ids.contains(&id) || self.uids.contains(&uid) {
            *flags = local;
        } else if self.mark_all_seen {
            flags.seen = local.seen;
        }
    }
}

/// 没有本地行时是否插入新行。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InsertPolicy {
    /// 不插入（未同步的文件夹）。
    Never,
    /// 只在本地窗口内插入：比本地最早的真实邮件还早的不插。
    Window,
    /// 总是插入（显式请求来的一页信头）。
    Always,
}

enum Upserted {
    Skipped,
    /// 没有写入，但删掉了占着这个 UID、编号已经作废的旧邮件。
    Dropped,
    Updated(MessageId),
    Inserted(MessageId),
}

fn upsert_snapshot_tx(
    tx: &Transaction<'_>,
    account_id: AccountId,
    folder: &LocalFolder,
    guard: &PendingGuard,
    snap: &MessageSnapshot,
    policy: InsertPolicy,
) -> Result<Upserted> {
    let mut summary = snap.to_summary(0, account_id, folder.id);
    // 先清掉编号作废的旧邮件，免得把它的标记当成这一封的本地修改。
    let dropped = drop_outdated_uid_row_tx(tx, folder.id, snap.uid, snap.uidvalidity)?;
    if let Some((id, local)) = row_flags_tx(tx, folder.id, snap.uid)? {
        guard.keep_local_flags(&mut summary.flags, local, id, snap.uid);
        let (id, _) = upsert_message_tx(tx, &summary, Some(snap.uidvalidity))?;
        return Ok(Upserted::Updated(id));
    }
    if let Some((placeholder, local)) = placeholder_match_tx(tx, &summary)? {
        // 本地乐观操作的占位行：交给 upsert_message_tx 就地升级为真实 UID。
        if guard.message_ids.contains(&placeholder) {
            summary.flags = local;
        }
        let (id, _) = upsert_message_tx(tx, &summary, Some(snap.uidvalidity))?;
        return Ok(Upserted::Updated(id));
    }
    let allowed = match policy {
        InsertPolicy::Never => false,
        // 待回写的移动 / 删除的源位置：邮件已经被本地挪走，旧快照不能把它「复活」。
        InsertPolicy::Always => !guard.uids.contains(&snap.uid),
        InsertPolicy::Window => {
            let min = min_real_uid_tx(tx, folder.id)?;
            !guard.uids.contains(&snap.uid) && (min == 0 || snap.uid >= min)
        }
    };
    if !allowed {
        return Ok(if dropped {
            Upserted::Dropped
        } else {
            Upserted::Skipped
        });
    }
    let (id, is_new) = upsert_message_tx(tx, &summary, Some(snap.uidvalidity))?;
    Ok(if is_new {
        Upserted::Inserted(id)
    } else {
        Upserted::Updated(id)
    })
}

fn row_flags_tx(
    tx: &Transaction<'_>,
    folder_id: FolderId,
    uid: u32,
) -> rusqlite::Result<Option<(MessageId, Flags)>> {
    tx.query_row(
        "SELECT id, seen, flagged, answered, draft FROM messages WHERE folder_id = ?1 AND uid = ?2",
        params![folder_id, uid],
        map_id_and_flags,
    )
    .optional()
}

/// 与 `upsert_message_tx` 相同的占位行匹配规则：同文件夹、`uidvalidity IS NULL`，按 Message-ID，
/// 没有 Message-ID 时按主题 + 发件人 + 日期。
fn placeholder_match_tx(
    tx: &Transaction<'_>,
    msg: &MessageSummary,
) -> rusqlite::Result<Option<(MessageId, Flags)>> {
    match msg.message_id.as_deref().filter(|s| !s.is_empty()) {
        Some(mid) => tx
            .query_row(
                "SELECT id, seen, flagged, answered, draft FROM messages
                  WHERE folder_id = ?1 AND uidvalidity IS NULL AND message_id = ?2
                  ORDER BY id ASC LIMIT 1",
                params![msg.folder_id, mid],
                map_id_and_flags,
            )
            .optional(),
        None => tx
            .query_row(
                "SELECT id, seen, flagged, answered, draft FROM messages
                  WHERE folder_id = ?1 AND uidvalidity IS NULL
                    AND subject = ?2 AND COALESCE(from_email, '') = COALESCE(?3, '') AND date = ?4
                  ORDER BY id ASC LIMIT 1",
                params![
                    msg.folder_id,
                    &msg.subject,
                    msg.from.as_ref().map(|a| a.email.as_str()),
                    msg.date
                ],
                map_id_and_flags,
            )
            .optional(),
    }
}

fn map_id_and_flags(r: &rusqlite::Row<'_>) -> rusqlite::Result<(MessageId, Flags)> {
    Ok((
        r.get(0)?,
        Flags {
            seen: r.get::<_, i64>(1)? != 0,
            flagged: r.get::<_, i64>(2)? != 0,
            answered: r.get::<_, i64>(3)? != 0,
            draft: r.get::<_, i64>(4)? != 0,
        },
    ))
}

fn min_real_uid_tx(tx: &Transaction<'_>, folder_id: FolderId) -> rusqlite::Result<u32> {
    tx.query_row(
        "SELECT COALESCE(MIN(uid), 0) FROM messages WHERE folder_id = ?1 AND uidvalidity IS NOT NULL",
        [folder_id],
        |r| r.get(0),
    )
}

fn max_real_uid_tx(tx: &Transaction<'_>, folder_id: FolderId) -> rusqlite::Result<u32> {
    tx.query_row(
        "SELECT COALESCE(MAX(uid), 0) FROM messages WHERE folder_id = ?1 AND uidvalidity IS NOT NULL",
        [folder_id],
        |r| r.get(0),
    )
}

/// 按服务器定位删掉一封真实邮件，连同它已无意义的标记类待回写操作。
fn delete_real_row_tx(
    tx: &Transaction<'_>,
    folder_id: FolderId,
    uid: u32,
    uidvalidity: u32,
) -> rusqlite::Result<Option<MessageId>> {
    let id: Option<MessageId> = tx
        .query_row(
            "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2 AND uidvalidity = ?3",
            params![folder_id, uid, uidvalidity],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = id {
        delete_message_row_tx(tx, id)?;
    }
    Ok(id)
}

fn delete_message_row_tx(tx: &Transaction<'_>, id: MessageId) -> rusqlite::Result<()> {
    tx.execute(
        &format!(
            "DELETE FROM pending_ops WHERE message_id = ?1 AND op_kind IN {FLAG_OP_KINDS_SQL}"
        ),
        [id],
    )?;
    tx.execute("DELETE FROM messages WHERE id = ?1", [id])?;
    Ok(())
}

/// 刷新最新一页后，清掉本地有、服务器已经没有的真实邮件：
/// UID 落在这一页范围内却不在页里的；`has_more = false` 时比这一页还早的（空页时即全部）。
fn prune_missing_rows_tx(
    tx: &Transaction<'_>,
    folder_id: FolderId,
    page_uids: &HashSet<u32>,
    page_min: Option<u32>,
    has_more: bool,
) -> rusqlite::Result<usize> {
    let rows: Vec<(MessageId, u32)> = {
        let mut stmt = tx.prepare(
            "SELECT id, uid FROM messages WHERE folder_id = ?1 AND uidvalidity IS NOT NULL",
        )?;
        stmt.query_map([folder_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut removed = 0;
    for (id, uid) in rows {
        let gone = match page_min {
            Some(min) if uid >= min => !page_uids.contains(&uid),
            _ => !has_more,
        };
        if gone {
            delete_message_row_tx(tx, id)?;
            removed += 1;
        }
    }
    Ok(removed)
}

fn new_mail_of(
    account_id: AccountId,
    folder_id: FolderId,
    message_id: MessageId,
    snap: &MessageSnapshot,
) -> RelayNewMail {
    RelayNewMail {
        account_id,
        folder_id,
        message_id,
        uid: snap.uid,
        size: snap.size,
        subject: snap.subject.clone(),
        from: snap.from.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Account, AccountSource, AuthMethod, MailServer, Security, ServerConfig};
    use crate::relay::proto::{FolderLocator, MessageLocator};

    const REMOTE: AccountId = 7;

    struct Fixture {
        store: Store,
        server: MailServerId,
        account: AccountId,
    }

    impl Fixture {
        fn new() -> Fixture {
            let mut store = Store::open_in_memory().unwrap();
            let server = store
                .add_mail_server(&MailServer {
                    id: 0,
                    name: "中转".into(),
                    base_url: "https://relay.example.com".into(),
                    tls_pin: None,
                    device_id: "dev".into(),
                    server_epoch: "e1".into(),
                    change_cursor: 0,
                    sort_order: 0,
                    created_at: 0,
                })
                .unwrap()
                .id;
            let cfg = ServerConfig {
                host: "imap.gmail.com".into(),
                port: 993,
                security: Security::Tls,
            };
            let account = store
                .add_account(&Account {
                    id: 0,
                    display_name: "我".into(),
                    email: "me@gmail.com".into(),
                    login: "me@gmail.com".into(),
                    imap: cfg.clone(),
                    smtp: cfg,
                    auth: AuthMethod::Password,
                    signature: String::new(),
                    note: String::new(),
                    group_id: None,
                    sort_order: 0,
                    source: AccountSource::Relay {
                        server_id: server,
                        remote_account_id: REMOTE,
                    },
                })
                .unwrap()
                .id;
            Fixture {
                store,
                server,
                account,
            }
        }

        fn links(&self) -> Vec<RelayAccountRef> {
            vec![RelayAccountRef {
                local: self.account,
                remote: REMOTE,
            }]
        }

        fn apply(&mut self, batch: &ChangeBatch, options: RelayApplyOptions) -> RelayApplied {
            let links = self.links();
            self.store
                .apply_relay_changes(self.server, &links, batch, options)
                .unwrap()
        }

        fn folder(&self, path: &str) -> crate::model::Folder {
            self.store
                .folder_by_path(self.account, path)
                .unwrap()
                .unwrap()
        }
    }

    fn folder_snap(path: &str, role: FolderRole, uv: Option<u32>) -> FolderSnapshot {
        FolderSnapshot {
            account: REMOTE,
            path: path.into(),
            delimiter: Some('/'),
            role,
            selectable: true,
            uidvalidity: uv,
            unread: 9,
            total: 40,
        }
    }

    fn msg_snap(folder: &str, uv: u32, uid: u32, mid: &str, seen: bool) -> MessageSnapshot {
        MessageSnapshot {
            account: REMOTE,
            folder: folder.into(),
            uidvalidity: uv,
            uid,
            message_id: Some(mid.into()),
            subject: format!("主题 {uid}"),
            from: Some(Address::new("张三", "zhang@example.com")),
            reply_to: Vec::new(),
            to: Vec::new(),
            cc: Vec::new(),
            date: 1_766_000_000 + i64::from(uid),
            preview: String::new(),
            seen,
            flagged: false,
            answered: false,
            draft: false,
            has_attachments: false,
            size: 1000,
            in_reply_to: None,
            references: None,
            sender_auth_aligned: false,
            sender_auth_failed: false,
        }
    }

    fn reset_batch(folders: Vec<FolderSnapshot>, next: i64) -> ChangeBatch {
        ChangeBatch {
            epoch: "e1".into(),
            next,
            reset: true,
            has_more: false,
            folders: folders.into_iter().map(FolderChange::Upsert).collect(),
            messages: Vec::new(),
            events: Vec::new(),
        }
    }

    fn incremental(messages: Vec<MessageChange>, next: i64) -> ChangeBatch {
        ChangeBatch {
            epoch: "e1".into(),
            next,
            reset: false,
            has_more: false,
            folders: Vec::new(),
            messages,
            events: Vec::new(),
        }
    }

    const NOTIFY: RelayApplyOptions = RelayApplyOptions {
        full_snapshot: false,
        notify_new: true,
        save_cursor: true,
    };

    /// 初始快照 + 收件箱最新一页：INBOX（uv 3，UID 10..=12）与「[Gmail]/已发送」。
    fn synced_fixture() -> Fixture {
        let mut fx = Fixture::new();
        fx.apply(
            &reset_batch(
                vec![
                    folder_snap("INBOX", FolderRole::Inbox, Some(3)),
                    folder_snap("[Gmail]/Sent Mail", FolderRole::Sent, Some(5)),
                    folder_snap("[Gmail]/Trash", FolderRole::Trash, Some(6)),
                ],
                0,
            ),
            RelayApplyOptions {
                full_snapshot: true,
                ..RelayApplyOptions::default()
            },
        );
        let inbox = fx.folder("INBOX");
        let page: Vec<MessageSnapshot> = (10..=12)
            .rev()
            .map(|uid| msg_snap("INBOX", 3, uid, &format!("m{uid}@x"), uid != 12))
            .collect();
        let applied = fx
            .store
            .apply_relay_page(
                inbox.id,
                RelayPageKind::Latest { has_more: true },
                Some(3),
                &page,
                true,
            )
            .unwrap();
        assert_eq!(applied.inserted, 3);
        assert!(applied.new_mail.is_empty(), "初始同步不提醒新邮件");
        fx
    }

    #[test]
    fn full_snapshot_replaces_default_folders_and_migrates_local_drafts() {
        let mut fx = Fixture::new();
        // 初始同步前存的本地草稿在默认的「Drafts」里。
        let drafts = fx.folder("Drafts");
        let draft_id = fx
            .store
            .save_draft(&crate::model::SavedDraft {
                account_id: fx.account,
                subject: "没发出的草稿".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            fx.store.message(draft_id).unwrap().unwrap().folder_id,
            drafts.id
        );

        let applied = fx.apply(
            &reset_batch(
                vec![
                    folder_snap("INBOX", FolderRole::Inbox, Some(3)),
                    folder_snap("[Gmail]/Drafts", FolderRole::Drafts, Some(4)),
                ],
                0,
            ),
            RelayApplyOptions {
                full_snapshot: true,
                ..RelayApplyOptions::default()
            },
        );
        assert!(applied.folders_changed.contains(&fx.account));
        let paths: Vec<String> = fx
            .store
            .folders_of(fx.account)
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(paths, vec!["INBOX".to_owned(), "[Gmail]/Drafts".to_owned()]);
        // 草稿迁到服务器的草稿箱；未同步的文件夹计数取服务器快照。
        let gmail_drafts = fx.folder("[Gmail]/Drafts");
        assert_eq!(
            fx.store.message(draft_id).unwrap().unwrap().folder_id,
            gmail_drafts.id
        );
        let inbox = fx.folder("INBOX");
        assert_eq!((inbox.unread, inbox.total), (9, 40));
        assert_eq!(
            fx.store
                .folder_sync_state(inbox.id)
                .unwrap()
                .unwrap()
                .uidvalidity,
            None,
            "文件夹快照不把文件夹标成已同步"
        );
    }

    #[test]
    fn latest_page_syncs_folder_and_prunes_missing() {
        let mut fx = synced_fixture();
        let inbox = fx.folder("INBOX");
        assert_eq!(
            fx.store
                .folder_sync_state(inbox.id)
                .unwrap()
                .unwrap()
                .uidvalidity,
            Some(3)
        );
        assert_eq!(
            (inbox.total, inbox.unread),
            (3, 1),
            "已同步文件夹按本地邮件计数"
        );

        // 服务器上 UID 11 已删除、来了 UID 13。
        let page = vec![
            msg_snap("INBOX", 3, 13, "m13@x", false),
            msg_snap("INBOX", 3, 12, "m12@x", false),
            msg_snap("INBOX", 3, 10, "m10@x", true),
        ];
        let applied = fx
            .store
            .apply_relay_page(
                inbox.id,
                RelayPageKind::Latest { has_more: true },
                Some(3),
                &page,
                true,
            )
            .unwrap();
        assert_eq!(applied.inserted, 1);
        assert_eq!(applied.removed, 1, "UID 11 落在这一页范围内却不在页里");
        assert_eq!(
            applied.new_mail.len(),
            1,
            "已同步的收件箱刷新时新到的未读要提醒"
        );
        assert_eq!(applied.new_mail[0].uid, 13);
        let uids = |fx: &Fixture| -> Vec<u32> {
            let mut uids: Vec<u32> = fx
                .store
                .list_messages(inbox.id, "")
                .unwrap()
                .into_iter()
                .map(|m| m.uid)
                .collect();
            uids.sort_unstable();
            uids
        };
        assert_eq!(uids(&fx), vec![10, 12, 13]);

        // 服务器上只剩 UID 13、且没有更早的邮件：比这一页还早的本地邮件也要清掉。
        let page = vec![msg_snap("INBOX", 3, 13, "m13@x", false)];
        let applied = fx
            .store
            .apply_relay_page(
                inbox.id,
                RelayPageKind::Latest { has_more: false },
                Some(3),
                &page,
                true,
            )
            .unwrap();
        assert_eq!(applied.removed, 2);
        assert!(applied.new_mail.is_empty());
        assert_eq!(uids(&fx), vec![13]);
    }

    /// 服务器还不知道文件夹的 UIDVALIDITY（`/v1/folders/older` 回 0）：这一页什么都不写，
    /// 已同步的文件夹不被清空、不记 0；没同步过的文件夹也不因此变成「已同步」。
    #[test]
    fn page_with_unknown_uidvalidity_changes_nothing() {
        let mut fx = synced_fixture();
        let inbox = fx.folder("INBOX");
        let sent = fx.folder("[Gmail]/Sent Mail");
        let state = |fx: &Fixture, folder: FolderId| {
            let rows: Vec<u32> = fx
                .store
                .list_messages(folder, "")
                .unwrap()
                .into_iter()
                .map(|m| m.uid)
                .collect();
            let uv = fx
                .store
                .folder_sync_state(folder)
                .unwrap()
                .unwrap()
                .uidvalidity;
            (uv, rows.len())
        };
        let before = (state(&fx, inbox.id), state(&fx, sent.id));
        assert_eq!(before, ((Some(3), 3), (None, 0)));

        let stray = vec![msg_snap("INBOX", 0, 99, "m99@x", false)];
        for (folder, kind) in [
            (inbox.id, RelayPageKind::Latest { has_more: false }),
            (inbox.id, RelayPageKind::Older),
            (sent.id, RelayPageKind::Latest { has_more: false }),
        ] {
            for uidvalidity in [Some(0), None] {
                let applied = fx
                    .store
                    .apply_relay_page(folder, kind, uidvalidity, &stray, true)
                    .unwrap();
                assert!(!applied.changed() && applied.new_mail.is_empty());
            }
        }
        assert_eq!((state(&fx, inbox.id), state(&fx, sent.id)), before);
    }

    #[test]
    fn incremental_changes_respect_window_pending_ops_and_notify() {
        let mut fx = synced_fixture();
        let inbox = fx.folder("INBOX");
        let m10 = fx
            .store
            .message_by_location(fx.account, "INBOX", 10)
            .unwrap()
            .unwrap();
        // 本地标了已读（待回写），服务器随后下发的旧快照（未读）不能覆盖。
        fx.store.queue_set_seen(m10.id, false).unwrap();

        let applied = fx.apply(
            &incremental(
                vec![
                    MessageChange::Upsert(msg_snap("INBOX", 3, 10, "m10@x", true)),
                    // 新邮件：未读，要提醒
                    MessageChange::Upsert(msg_snap("INBOX", 3, 20, "m20@x", false)),
                    // 比本地窗口还早的旧邮件：不插入
                    MessageChange::Upsert(msg_snap("INBOX", 3, 2, "m2@x", false)),
                    // 未同步文件夹里的邮件：不插入
                    MessageChange::Upsert(msg_snap("[Gmail]/Trash", 6, 99, "m99@x", false)),
                    MessageChange::Delete(MessageLocator {
                        account: REMOTE,
                        folder: "INBOX".into(),
                        uidvalidity: 3,
                        uid: 11,
                    }),
                ],
                42,
            ),
            NOTIFY,
        );
        assert_eq!(applied.new_mail.len(), 1);
        assert_eq!(applied.new_mail[0].uid, 20);
        assert!(applied.messages_changed.contains(&(fx.account, inbox.id)));
        assert!(
            !fx.store.message(m10.id).unwrap().unwrap().flags.seen,
            "待回写的标记保留本地值"
        );
        assert!(
            fx.store
                .message_by_location(fx.account, "INBOX", 2)
                .unwrap()
                .is_none()
        );
        assert!(
            fx.store
                .message_by_location(fx.account, "INBOX", 11)
                .unwrap()
                .is_none()
        );
        let trash = fx.folder("[Gmail]/Trash");
        assert!(fx.store.list_messages(trash.id, "").unwrap().is_empty());
        let server = fx.store.mail_server(fx.server).unwrap().unwrap();
        assert_eq!(server.change_cursor, 42, "游标随同一事务保存");
    }

    #[test]
    fn placeholder_from_optimistic_move_is_upgraded_in_place() {
        let mut fx = synced_fixture();
        let sent = fx.folder("[Gmail]/Sent Mail");
        let m12 = fx
            .store
            .message_by_location(fx.account, "INBOX", 12)
            .unwrap()
            .unwrap();
        fx.store
            .save_message_content(
                m12.id,
                &crate::model::MessageBody {
                    text: Some("正文".into()),
                    html: None,
                    attachments: Vec::new(),
                },
                &[],
                "正文",
                None,
            )
            .unwrap();
        assert!(fx.store.queue_move_message(m12.id, sent.id).unwrap());
        // 服务器执行移动后：旧位置删除、新位置（Sent，UID 700）出现；移动前的旧快照不复活旧位置。
        fx.apply(
            &incremental(
                vec![
                    MessageChange::Upsert(msg_snap("INBOX", 3, 12, "m12@x", false)),
                    MessageChange::Delete(MessageLocator {
                        account: REMOTE,
                        folder: "INBOX".into(),
                        uidvalidity: 3,
                        uid: 12,
                    }),
                ],
                1,
            ),
            NOTIFY,
        );
        // 已发送还没同步过（未同步），但占位行仍要就地升级。
        fx.apply(
            &incremental(
                vec![MessageChange::Upsert(msg_snap(
                    "[Gmail]/Sent Mail",
                    5,
                    700,
                    "m12@x",
                    false,
                ))],
                2,
            ),
            NOTIFY,
        );
        let moved = fx.store.message(m12.id).unwrap().unwrap();
        assert_eq!((moved.folder_id, moved.uid), (sent.id, 700));
        assert!(
            fx.store.has_body(m12.id).unwrap(),
            "就地升级保留已下载的正文"
        );
        assert_eq!(
            fx.store.list_messages(sent.id, "").unwrap().len(),
            1,
            "不出现重复行"
        );
        let inbox = fx.folder("INBOX");
        assert!(
            fx.store
                .list_messages(inbox.id, "")
                .unwrap()
                .iter()
                .all(|m| m.uid != 12)
        );
    }

    #[test]
    fn folder_uidvalidity_change_clears_old_messages() {
        let mut fx = synced_fixture();
        let inbox = fx.folder("INBOX");
        let applied = fx.apply(
            &ChangeBatch {
                folders: vec![FolderChange::Upsert(folder_snap(
                    "INBOX",
                    FolderRole::Inbox,
                    Some(4),
                ))],
                ..incremental(
                    vec![MessageChange::Upsert(msg_snap("INBOX", 4, 1, "n1@x", true))],
                    5,
                )
            },
            NOTIFY,
        );
        assert!(applied.messages_changed.contains(&(fx.account, inbox.id)));
        let msgs = fx.store.list_messages(inbox.id, "").unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].uid, 1);
        assert_eq!(
            fx.store
                .folder_sync_state(inbox.id)
                .unwrap()
                .unwrap()
                .uidvalidity,
            Some(4)
        );
    }

    /// 未同步文件夹里留着重置编号之前的邮件：新邮件恰好用同一个 UID 时，不能接着用旧的标记和正文。
    #[test]
    fn reset_uids_in_unsynced_folder_do_not_mix_two_mails() {
        let mut fx = synced_fixture();
        let sent = fx.folder("[Gmail]/Sent Mail");
        let stale = msg_snap("[Gmail]/Sent Mail", 4, 700, "old@x", false);
        let id = fx
            .store
            .upsert_message(&stale.to_summary(0, fx.account, sent.id), Some(4))
            .unwrap();
        let body = crate::model::MessageBody {
            text: Some("旧信正文".into()),
            ..Default::default()
        };
        fx.store.save_body(id, &body).unwrap();
        // 旧信上还有没回写的已读标记。
        assert!(fx.store.queue_set_seen(id, true).unwrap());

        let applied = fx
            .store
            .apply_relay_page(
                sent.id,
                RelayPageKind::Search,
                None,
                &[msg_snap("[Gmail]/Sent Mail", 5, 700, "new@x", false)],
                false,
            )
            .unwrap();
        assert!(applied.changed());
        for m in fx.store.list_messages(sent.id, "").unwrap() {
            assert_eq!(m.message_id.as_deref(), Some("new@x"));
            assert!(!m.flags.seen, "旧信的已读标记不能带过来");
            assert!(!fx.store.has_body(m.id).unwrap(), "旧信的正文不能带过来");
        }
        assert!(fx.store.message(id).unwrap().is_none());
    }

    #[test]
    fn restore_after_uid_reset_leaves_the_new_mail_alone() {
        let mut fx = synced_fixture();
        let inbox = fx.folder("INBOX");
        let m11 = fx
            .store
            .message_by_location(fx.account, "INBOX", 11)
            .unwrap()
            .unwrap();
        fx.store.queue_delete_message(m11.id).unwrap();
        // 还没回写，又在「已删除」里给它点了星标。
        assert!(fx.store.queue_toggle_flagged(m11.id).unwrap().unwrap().1);
        let pending = fx.store.list_pending_ops(fx.account).unwrap();
        assert_eq!(pending.len(), 2);
        fx.store
            .complete_pending_op(pending[0].id, pending[0].version)
            .unwrap();
        // 这时服务器重置了收件箱的编号，UID 11 成了另一封信。
        fx.apply(
            &incremental(
                vec![MessageChange::Upsert(msg_snap(
                    "INBOX", 4, 11, "n11@x", false,
                ))],
                1,
            ),
            NOTIFY,
        );
        fx.store
            .restore_relay_relocation(m11.id, inbox.id, 11, Some(3))
            .unwrap();
        assert!(fx.store.message(m11.id).unwrap().is_none());
        let msgs = fx.store.list_messages(inbox.id, "").unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].message_id.as_deref(), Some("n11@x"));
        assert!(!msgs[0].flags.flagged);
        assert!(
            fx.store.list_pending_ops(fx.account).unwrap().is_empty(),
            "星标不能挪到另一封信上"
        );
    }

    #[test]
    fn folder_delete_events_and_failures_map_to_local_ids() {
        let mut fx = synced_fixture();
        let inbox = fx.folder("INBOX");
        let applied = fx.apply(
            &ChangeBatch {
                folders: vec![FolderChange::Delete(FolderLocator {
                    account: REMOTE,
                    path: "[Gmail]/Trash".into(),
                })],
                events: vec![
                    ServerEvent::OperationFailed {
                        account: REMOTE,
                        op_id: Some("dev:9".into()),
                        folder: Some("INBOX".into()),
                        message: "IMAP 拒绝".into(),
                    },
                    ServerEvent::AccountState {
                        account: REMOTE,
                        state: AccountSyncStatus::Listening,
                    },
                    ServerEvent::AccountState {
                        account: 999,
                        state: AccountSyncStatus::Idle,
                    },
                ],
                ..incremental(Vec::new(), 6)
            },
            NOTIFY,
        );
        assert!(
            fx.store
                .folder_by_path(fx.account, "[Gmail]/Trash")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            applied.failures,
            vec![RelayOpFailure {
                account_id: fx.account,
                folder_id: Some(inbox.id),
                op_id: Some("dev:9".into()),
                message: "IMAP 拒绝".into(),
            }]
        );
        assert_eq!(
            applied.account_states,
            vec![(fx.account, AccountSyncStatus::Listening)]
        );
    }

    #[test]
    fn folder_ops_queue_roundtrip_and_survive_snapshot_prune() {
        let mut fx = synced_fixture();
        fx.store
            .create_folder(fx.account, "项目", Some('/'), FolderRole::Other)
            .unwrap();
        fx.store
            .queue_relay_folder_op(
                fx.account,
                &RelayFolderOp::Create {
                    path: "项目".into(),
                },
            )
            .unwrap();
        fx.store
            .queue_relay_folder_op(
                fx.account,
                &RelayFolderOp::Rename {
                    old_path: "a".into(),
                    new_path: "b".into(),
                },
            )
            .unwrap();
        let ops = fx.store.list_relay_folder_ops(fx.account).unwrap();
        assert_eq!(ops.len(), 2);
        assert_eq!(
            ops[0].op,
            RelayFolderOp::Create {
                path: "项目".into()
            }
        );
        // 直连模式的待办列表不认识这种记录。
        assert!(fx.store.list_pending_ops(fx.account).unwrap().is_empty());

        // 全量快照里还没有「项目」（新建还没提交），不能被当成服务器已删除而移除。
        fx.apply(
            &reset_batch(vec![folder_snap("INBOX", FolderRole::Inbox, Some(3))], 7),
            RelayApplyOptions {
                full_snapshot: true,
                ..RelayApplyOptions::default()
            },
        );
        assert!(
            fx.store
                .folder_by_path(fx.account, "项目")
                .unwrap()
                .is_some()
        );
        assert!(
            fx.store
                .folder_by_path(fx.account, "[Gmail]/Trash")
                .unwrap()
                .is_none()
        );

        assert!(
            fx.store
                .complete_pending_op(ops[0].id, ops[0].version)
                .unwrap()
        );
        assert_eq!(fx.store.list_relay_folder_ops(fx.account).unwrap().len(), 1);
    }

    #[test]
    fn restore_relocation_puts_placeholder_back() {
        let mut fx = synced_fixture();
        let inbox = fx.folder("INBOX");
        let trash = fx.folder("[Gmail]/Trash");
        let m11 = fx
            .store
            .message_by_location(fx.account, "INBOX", 11)
            .unwrap()
            .unwrap();
        fx.store.queue_delete_message(m11.id).unwrap();
        let pending = fx.store.list_pending_ops(fx.account).unwrap();
        assert_eq!(pending.len(), 1);
        // 服务器受理后本地删掉待办；之后服务器回写失败，占位行要回到原位置。
        fx.store
            .complete_pending_op(pending[0].id, pending[0].version)
            .unwrap();
        let touched = fx
            .store
            .restore_relay_relocation(m11.id, inbox.id, 11, Some(3))
            .unwrap();
        assert_eq!(touched, vec![trash.id, inbox.id]);
        let back = fx.store.message(m11.id).unwrap().unwrap();
        assert_eq!((back.folder_id, back.uid), (inbox.id, 11));
        let target = fx.store.relay_message_target(m11.id).unwrap().unwrap();
        assert_eq!(target.uidvalidity, Some(3));
        assert_eq!(target.folder_path, "INBOX");
        // 已经是真实行时不再动。
        assert!(
            fx.store
                .restore_relay_relocation(m11.id, trash.id, 1, Some(6))
                .unwrap()
                .is_empty()
        );
    }
}
