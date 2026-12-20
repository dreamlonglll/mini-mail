//! 经服务器（mail-server）收发的账户：用一台最小的假服务器（本机回环 HTTP/1.1，自己解析请求，
//! 不依赖任何 HTTP 服务框架）跑真实的同步引擎与配对、添加账户、发信流程。
//!
//! 覆盖：配对写库并保存令牌、添加账户的同邮箱冲突、初始同步、长轮询新邮件与提醒、全量重同步、
//! 写操作提交与回滚、AppendSent 丢弃、下载正文、令牌失效后停止重试、两台服务器互不影响、发信幂等重试。

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use mail_core::model::{
    Account, AccountId, AccountSource, Address, AuthMethod, FolderId, FolderRole, MailServerId,
    MessageId, Security, ServerConfig,
};
use mail_core::relay::pair_link::PairLink;
use mail_core::relay::proto::{
    API_VERSION, AccountInfo, AccountList, AccountSyncStatus, ChangeBatch, ErrorBody, FolderChange,
    FolderLocator, FolderSnapshot, Info, MessageChange, MessageLocator, MessageSnapshot,
    OlderRequest, OlderResponse, Op, OpItem, OpResult, OpStatus, OpsRequest, OpsResponse,
    PairRequest, PairResponse, Scope, SearchRequest, SearchResponse, Secret, SendRequest,
    SendResponse, ServerEvent, make_op_id,
};
use mail_core::relay::send::{RelaySendTarget, idempotency_key_for, send_via_server_blocking};
use mail_core::relay::setup::{
    RemoteAccountState, add_relay_accounts_blocking, list_remote_accounts_blocking,
    pair_server_blocking, remove_server,
};
use mail_core::store::{PendingOpKind, Store};
use mail_core::sync::{AccountSyncState, SyncConfig, SyncEngine, SyncEvent};
use mail_core::vault::Vault;

// ---------------------------------------------------------------------------
// 假服务器
// ---------------------------------------------------------------------------

/// 变更日志里的一条。测试里条数很少，邮件快照不必装箱。
#[allow(clippy::large_enum_variant)]
#[derive(Clone)]
enum LogEntry {
    Folder(FolderChange),
    Message(MessageChange),
    Event(ServerEvent),
}

/// 假服务器的全部状态。
#[derive(Default)]
struct Fake {
    name: String,
    epoch: String,
    device_id: String,
    pairing_codes: HashSet<String>,
    tokens: HashSet<String>,
    issued: u32,
    /// 为真时所有带令牌的请求都返回 401（模拟令牌被吊销）。
    unauthorized: bool,
    accounts: Vec<AccountInfo>,
    folders: Vec<FolderSnapshot>,
    messages: Vec<MessageSnapshot>,
    raws: HashMap<(AccountId, String, u32), Vec<u8>>,
    uidnext: HashMap<(AccountId, String), u32>,
    log: Vec<(i64, LogEntry)>,
    seq: i64,
    /// 游标早于它时返回 reset（日志被裁剪或服务器重装）。
    floor: i64,
    /// 这些 `kind` 的写操作一律拒绝。
    reject_kinds: HashSet<&'static str>,
    /// 这些 `kind` 的写操作先受理，随后回写 IMAP 失败：下发原状态和 `operation_failed` 事件。
    fail_writeback_kinds: HashSet<&'static str>,
    ops: Vec<OpItem>,
    done_ops: HashMap<String, OpStatus>,
    send_attempts: Vec<(String, SendRequest)>,
    delivered: HashMap<String, i64>,
    /// 为真时第一次发信投递成功后不回应答就断开（模拟应答丢失）。
    drop_first_send_response: bool,
    /// 收到的全部请求：`方法 路径`。
    requests: Vec<String>,
    /// 这些文件夹的 `/v1/folders/older` 回 UIDVALIDITY 0（服务器还没能同步它们）。
    older_unknown: HashSet<(AccountId, String)>,
}

impl Fake {
    fn push(&mut self, entry: LogEntry) {
        self.seq += 1;
        self.log.push((self.seq, entry));
    }

    fn folder(&self, account: AccountId, path: &str) -> Option<&FolderSnapshot> {
        self.folders
            .iter()
            .find(|f| f.account == account && f.path == path)
    }

    fn alloc_uid(&mut self, account: AccountId, path: &str) -> u32 {
        let next = self.uidnext.entry((account, path.to_owned())).or_insert(1);
        let uid = *next;
        *next += 1;
        uid
    }

    fn add_folder(&mut self, account: AccountId, path: &str, role: FolderRole, uidvalidity: u32) {
        let snap = FolderSnapshot {
            account,
            path: path.to_owned(),
            delimiter: Some('/'),
            role,
            selectable: true,
            uidvalidity: Some(uidvalidity),
            unread: 0,
            total: 0,
        };
        self.folders.push(snap.clone());
        self.push(LogEntry::Folder(FolderChange::Upsert(snap)));
    }

    /// 悄悄删掉一个文件夹（不写日志，模拟服务器重装后数据不同）。
    fn drop_folder_silently(&mut self, account: AccountId, path: &str) {
        self.folders
            .retain(|f| !(f.account == account && f.path == path));
        self.messages
            .retain(|m| !(m.account == account && m.folder == path));
    }

    /// 往文件夹里放一封新邮件（写日志），返回快照。
    fn add_message(
        &mut self,
        account: AccountId,
        folder: &str,
        subject: &str,
        seen: bool,
        bcc: Option<&str>,
    ) -> MessageSnapshot {
        let uidvalidity = self
            .folder(account, folder)
            .and_then(|f| f.uidvalidity)
            .expect("文件夹存在");
        let uid = self.alloc_uid(account, folder);
        let serial = self.messages.len() + self.raws.len() + 1;
        let message_id = format!("m{serial}.{uid}@relay.test");
        let raw = raw_mail(&message_id, subject, bcc);
        let snap = MessageSnapshot {
            account,
            folder: folder.to_owned(),
            uidvalidity,
            uid,
            message_id: Some(message_id),
            subject: subject.to_owned(),
            from: Some(Address::new("发件人", "sender@relay.test")),
            reply_to: Vec::new(),
            to: vec![Address::new("", "alice@relay.test")],
            cc: Vec::new(),
            date: 1_700_000_000 + i64::from(uid),
            preview: String::new(),
            seen,
            flagged: false,
            answered: false,
            draft: false,
            has_attachments: false,
            size: raw.len() as u32,
            in_reply_to: None,
            references: None,
            sender_auth_aligned: false,
            sender_auth_failed: false,
        };
        self.raws.insert((account, folder.to_owned(), uid), raw);
        self.messages.push(snap.clone());
        self.push(LogEntry::Message(MessageChange::Upsert(snap.clone())));
        snap
    }

    fn find(&self, loc: &MessageLocator) -> Option<usize> {
        self.messages.iter().position(|m| {
            m.account == loc.account
                && m.folder == loc.folder
                && m.uidvalidity == loc.uidvalidity
                && m.uid == loc.uid
        })
    }

    fn update_message(
        &mut self,
        loc: &MessageLocator,
        f: impl FnOnce(&mut MessageSnapshot),
    ) -> Result<(), String> {
        let idx = self.find(loc).ok_or("邮件不存在")?;
        f(&mut self.messages[idx]);
        let snap = self.messages[idx].clone();
        self.push(LogEntry::Message(MessageChange::Upsert(snap)));
        Ok(())
    }

    fn move_message(&mut self, loc: &MessageLocator, to_folder: &str) -> Result<(), String> {
        let idx = self.find(loc).ok_or("邮件不存在")?;
        let dest_uv = self
            .folder(loc.account, to_folder)
            .and_then(|f| f.uidvalidity)
            .ok_or("目标文件夹不存在")?;
        let mut snap = self.messages.remove(idx);
        self.push(LogEntry::Message(MessageChange::Delete(loc.clone())));
        let raw = self
            .raws
            .remove(&(loc.account, loc.folder.clone(), loc.uid));
        snap.folder = to_folder.to_owned();
        snap.uidvalidity = dest_uv;
        snap.uid = self.alloc_uid(loc.account, to_folder);
        if let Some(raw) = raw {
            self.raws
                .insert((snap.account, snap.folder.clone(), snap.uid), raw);
        }
        self.messages.push(snap.clone());
        self.push(LogEntry::Message(MessageChange::Upsert(snap)));
        Ok(())
    }

    fn apply_op(&mut self, op: &Op) -> Result<(), String> {
        match op {
            Op::SetSeen { message, seen } => self.update_message(message, |m| m.seen = *seen),
            Op::SetFlagged { message, flagged } => {
                self.update_message(message, |m| m.flagged = *flagged)
            }
            Op::SetAnswered { message, answered } => {
                self.update_message(message, |m| m.answered = *answered)
            }
            Op::Move { message, to_folder } => self.move_message(message, to_folder),
            Op::Delete { message } => {
                let trash = self
                    .folders
                    .iter()
                    .find(|f| f.account == message.account && f.role == FolderRole::Trash)
                    .map(|f| f.path.clone())
                    .ok_or("没有「已删除」")?;
                if message.folder == trash {
                    let idx = self.find(message).ok_or("邮件不存在")?;
                    self.messages.remove(idx);
                    self.push(LogEntry::Message(MessageChange::Delete(message.clone())));
                    Ok(())
                } else {
                    self.move_message(message, &trash)
                }
            }
            Op::MarkFolderAllSeen { account, folder } => {
                let locs: Vec<MessageLocator> = self
                    .messages
                    .iter()
                    .filter(|m| m.account == *account && m.folder == *folder && !m.seen)
                    .map(MessageSnapshot::locator)
                    .collect();
                for loc in locs {
                    self.update_message(&loc, |m| m.seen = true)?;
                }
                Ok(())
            }
            Op::CreateFolder { account, path } => {
                if self.folder(*account, path).is_some() {
                    return Err("文件夹已存在".into());
                }
                let uidvalidity = 100 + self.folders.len() as u32;
                self.add_folder(*account, path, FolderRole::Other, uidvalidity);
                Ok(())
            }
            Op::RenameFolder { .. } => Err("测试服务器不支持重命名".into()),
            Op::DeleteFolder { account, path } => {
                if self.folder(*account, path).is_none() {
                    return Err("文件夹不存在".into());
                }
                self.drop_folder_silently(*account, path);
                self.push(LogEntry::Folder(FolderChange::Delete(FolderLocator {
                    account: *account,
                    path: path.clone(),
                })));
                Ok(())
            }
        }
    }

    /// `since` 之后的变更；没有变更返回 `None`（长轮询继续挂住）。
    fn changes(&self, since: i64) -> Option<ChangeBatch> {
        if since <= 0 || since < self.floor {
            return Some(ChangeBatch {
                epoch: self.epoch.clone(),
                next: self.seq,
                reset: true,
                has_more: false,
                folders: self
                    .folders
                    .iter()
                    .cloned()
                    .map(FolderChange::Upsert)
                    .collect(),
                messages: Vec::new(),
                events: Vec::new(),
            });
        }
        let mut batch = ChangeBatch::empty(self.epoch.clone(), self.seq.max(since));
        for (_, entry) in self.log.iter().filter(|(seq, _)| *seq > since) {
            match entry.clone() {
                LogEntry::Folder(change) => batch.folders.push(change),
                LogEntry::Message(change) => batch.messages.push(change),
                LogEntry::Event(event) => batch.events.push(event),
            }
        }
        (!batch.is_empty()).then_some(batch)
    }
}

struct Shared {
    state: Mutex<Fake>,
    changed: Condvar,
}

/// 一台跑在本机回环地址上的假邮件服务器。
struct FakeServer {
    shared: Arc<Shared>,
    port: u16,
}

impl FakeServer {
    fn start(name: &str, device_id: &str) -> FakeServer {
        let shared = Arc::new(Shared {
            state: Mutex::new(Fake {
                name: name.to_owned(),
                epoch: format!("{name}-epoch-1"),
                device_id: device_id.to_owned(),
                ..Fake::default()
            }),
            changed: Condvar::new(),
        });
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_shared = Arc::clone(&shared);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let shared = Arc::clone(&accept_shared);
                thread::spawn(move || handle_connection(stream, &shared));
            }
        });
        FakeServer { shared, port }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn lock(&self) -> MutexGuard<'_, Fake> {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 修改状态并唤醒挂住的长轮询。
    fn with<R>(&self, f: impl FnOnce(&mut Fake) -> R) -> R {
        let out = f(&mut self.lock());
        self.shared.changed.notify_all();
        out
    }

    fn pair_link(&self, code: &str) -> PairLink {
        self.with(|f| f.pairing_codes.insert(code.to_owned()));
        PairLink::new(&self.base_url(), code, None).unwrap()
    }

    fn request_count(&self) -> usize {
        self.lock().requests.len()
    }
}

/// 服务器的标准数据：一个账户，四个文件夹，收件箱三封信（第 3 封未读、带密送头）。
fn seed_account(fake: &FakeServer, remote: AccountId, email: &str) {
    fake.with(|f| {
        f.accounts.push(account_info(remote, email));
        f.add_folder(remote, "INBOX", FolderRole::Inbox, 7);
        f.add_folder(remote, "Sent", FolderRole::Sent, 8);
        f.add_folder(remote, "Trash", FolderRole::Trash, 9);
        f.add_folder(remote, "项目", FolderRole::Other, 10);
        f.add_message(remote, "INBOX", "Mail 1", true, None);
        f.add_message(remote, "INBOX", "Mail 2", true, None);
        f.add_message(remote, "INBOX", "Mail 3", false, Some("hidden@relay.test"));
    });
}

fn account_info(id: AccountId, email: &str) -> AccountInfo {
    let server = |host: &str| ServerConfig {
        host: host.into(),
        port: 993,
        security: Security::Tls,
    };
    AccountInfo {
        id,
        email: email.into(),
        display_name: "测试".into(),
        signature: String::new(),
        login: email.into(),
        imap: server("imap.relay.test"),
        smtp: server("smtp.relay.test"),
        auth: AuthMethod::Password,
        sync: AccountSyncStatus::Listening,
    }
}

fn raw_mail(message_id: &str, subject: &str, bcc: Option<&str>) -> Vec<u8> {
    let mut raw = String::from("From: Sender <sender@relay.test>\r\nTo: alice@relay.test\r\n");
    if let Some(bcc) = bcc {
        raw.push_str(&format!("Bcc: {bcc}\r\n"));
    }
    raw.push_str(&format!(
        "Subject: {subject}\r\nMessage-ID: <{message_id}>\r\n\
         Date: Tue, 14 Nov 2023 22:13:20 +0000\r\nMIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\r\nBody of {subject}\r\n"
    ));
    raw.into_bytes()
}

// ---------------------------------------------------------------------------
// 最小 HTTP/1.1 处理
// ---------------------------------------------------------------------------

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

enum Reply {
    Http {
        status: u16,
        content_type: &'static str,
        body: Vec<u8>,
    },
    /// 不回应答直接断开。
    Drop,
}

fn json<T: serde::Serialize>(status: u16, value: &T) -> Reply {
    Reply::Http {
        status,
        content_type: "application/json",
        body: serde_json::to_vec(value).unwrap(),
    }
}

fn error(status: u16, code: &str, message: &str) -> Reply {
    json(status, &ErrorBody::new(code, message))
}

fn read_request(stream: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let mut headers = HashMap::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).ok()? == 0 {
            return None;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((k, v)) = header.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).ok()?;
    let url = url::Url::parse(&format!("http://fake{target}")).ok()?;
    let query = url.query_pairs().into_owned().collect();
    Some(Request {
        method,
        path: url.path().to_owned(),
        query,
        headers,
        body,
    })
}

fn handle_connection(mut stream: TcpStream, shared: &Shared) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let Some(req) = read_request(&stream) else {
        return;
    };
    let reply = route(shared, &req);
    let Reply::Http {
        status,
        content_type,
        body,
    } = reply
    else {
        return;
    };
    let head = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();
}

fn route(shared: &Shared, req: &Request) -> Reply {
    let lock = || shared.state.lock().unwrap_or_else(|e| e.into_inner());
    lock().requests.push(format!("{} {}", req.method, req.path));

    if req.method == "POST" && req.path == "/v1/pair" {
        let Ok(pair) = serde_json::from_slice::<PairRequest>(&req.body) else {
            return error(400, "bad_request", "请求体无效");
        };
        let mut st = lock();
        if !st.pairing_codes.remove(pair.code.expose()) {
            return error(401, "invalid_pairing_code", "配对码无效");
        }
        st.issued += 1;
        let token = format!("{}-token-{}", st.name, st.issued);
        st.tokens.insert(token.clone());
        return json(
            200,
            &PairResponse {
                device_id: st.device_id.clone(),
                device_name: pair.device_name.clone(),
                token: Secret::new(token),
                server_epoch: st.epoch.clone(),
                server_name: st.name.clone(),
                scopes: Scope::ALL.to_vec(),
                allowed_accounts: None,
                api_version: API_VERSION,
            },
        );
    }

    let token = req
        .headers
        .get("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default()
        .to_owned();
    let authorized = |st: &Fake| !st.unauthorized && st.tokens.contains(&token);
    if !authorized(&lock()) {
        return error(401, "unauthorized", "设备令牌无效或已被吊销");
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/info") => {
            let st = lock();
            json(
                200,
                &Info {
                    server_name: st.name.clone(),
                    server_version: "test".into(),
                    server_epoch: st.epoch.clone(),
                    api_version: API_VERSION,
                    device_id: st.device_id.clone(),
                    scopes: Scope::ALL.to_vec(),
                    allowed_accounts: None,
                },
            )
        }
        ("GET", "/v1/accounts") => json(
            200,
            &AccountList {
                accounts: lock().accounts.clone(),
            },
        ),
        ("GET", "/v1/changes") => {
            let num = |key: &str| {
                req.query
                    .get(key)
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(0)
            };
            let since = num("since");
            let deadline = Instant::now() + Duration::from_secs(num("wait").clamp(0, 60) as u64);
            let mut st = lock();
            loop {
                if !authorized(&st) {
                    return error(401, "unauthorized", "设备令牌已被吊销");
                }
                if let Some(batch) = st.changes(since) {
                    return json(200, &batch);
                }
                let now = Instant::now();
                if now >= deadline {
                    return json(
                        200,
                        &ChangeBatch::empty(st.epoch.clone(), st.seq.max(since)),
                    );
                }
                st = shared
                    .changed
                    .wait_timeout(st, deadline - now)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }
        ("POST", "/v1/messages/raw") => {
            let Ok(loc) = serde_json::from_slice::<MessageLocator>(&req.body) else {
                return error(400, "bad_request", "请求体无效");
            };
            let st = lock();
            let Some(folder) = st.folder(loc.account, &loc.folder) else {
                return error(404, "not_found", "文件夹不存在");
            };
            if folder.uidvalidity != Some(loc.uidvalidity) {
                return error(409, "uidvalidity_changed", "UIDVALIDITY 已变");
            }
            match st.raws.get(&(loc.account, loc.folder.clone(), loc.uid)) {
                Some(raw) => Reply::Http {
                    status: 200,
                    content_type: "message/rfc822",
                    body: raw.clone(),
                },
                None => error(404, "not_found", "邮件不存在"),
            }
        }
        ("POST", "/v1/folders/older") => {
            let Ok(older) = serde_json::from_slice::<OlderRequest>(&req.body) else {
                return error(400, "bad_request", "请求体无效");
            };
            let st = lock();
            let Some(uidvalidity) = st
                .folder(older.account, &older.folder)
                .and_then(|f| f.uidvalidity)
            else {
                return error(404, "not_found", "文件夹不存在");
            };
            if st
                .older_unknown
                .contains(&(older.account, older.folder.clone()))
            {
                // 与 mail-server 一致：等同步超时时 UIDVALIDITY 未知回 0，列表为空，has_more 为真。
                return json(
                    200,
                    &OlderResponse {
                        uidvalidity: 0,
                        messages: Vec::new(),
                        has_more: true,
                    },
                );
            }
            if older.uidvalidity.is_some_and(|uv| uv != uidvalidity) {
                return error(409, "uidvalidity_changed", "UIDVALIDITY 已变");
            }
            let mut messages: Vec<MessageSnapshot> = st
                .messages
                .iter()
                .filter(|m| {
                    m.account == older.account
                        && m.folder == older.folder
                        && older.before_uid.is_none_or(|before| m.uid < before)
                })
                .cloned()
                .collect();
            messages.sort_by_key(|m| std::cmp::Reverse(m.uid));
            let limit = older.limit.max(1) as usize;
            let has_more = messages.len() > limit;
            messages.truncate(limit);
            json(
                200,
                &OlderResponse {
                    uidvalidity,
                    messages,
                    has_more,
                },
            )
        }
        ("POST", "/v1/search") => {
            let Ok(search) = serde_json::from_slice::<SearchRequest>(&req.body) else {
                return error(400, "bad_request", "请求体无效");
            };
            let st = lock();
            let needle = search.query.to_lowercase();
            let messages = st
                .messages
                .iter()
                .filter(|m| {
                    m.account == search.account
                        && m.folder == search.folder
                        && m.subject.to_lowercase().contains(&needle)
                })
                .cloned()
                .collect();
            json(
                200,
                &SearchResponse {
                    messages,
                    truncated: false,
                },
            )
        }
        ("POST", "/v1/ops") => {
            let Ok(ops) = serde_json::from_slice::<OpsRequest>(&req.body) else {
                return error(400, "bad_request", "请求体无效");
            };
            let mut st = lock();
            let mut results = Vec::new();
            for item in ops.ops {
                st.ops.push(item.clone());
                if let Some(status) = st.done_ops.get(&item.op_id).copied() {
                    let status = if status == OpStatus::Rejected {
                        status
                    } else {
                        OpStatus::Duplicate
                    };
                    results.push(OpResult {
                        op_id: item.op_id,
                        status,
                        error: None,
                    });
                    continue;
                }
                let outcome = if st.reject_kinds.contains(item.op.kind()) {
                    Err("服务器拒绝了这个操作（测试）".to_owned())
                } else if st.fail_writeback_kinds.contains(item.op.kind()) {
                    // 受理后回写 IMAP 失败：服务器回滚，带回原状态和失败事件。
                    if let Op::Move { message, .. } | Op::Delete { message } = &item.op
                        && let Some(idx) = st.find(message)
                    {
                        let original = st.messages[idx].clone();
                        st.push(LogEntry::Message(MessageChange::Upsert(original)));
                    }
                    let event = ServerEvent::OperationFailed {
                        account: item.op.account(),
                        op_id: Some(item.op_id.clone()),
                        folder: match &item.op {
                            Op::Move { message, .. } | Op::Delete { message } => {
                                Some(message.folder.clone())
                            }
                            _ => None,
                        },
                        message: "IMAP 回写失败（测试）".into(),
                    };
                    st.push(LogEntry::Event(event));
                    Ok(())
                } else {
                    st.apply_op(&item.op)
                };
                let (status, error) = match outcome {
                    Ok(()) => (OpStatus::Accepted, None),
                    Err(message) => (
                        OpStatus::Rejected,
                        Some(ErrorBody::new("conflict", message).error),
                    ),
                };
                st.done_ops.insert(item.op_id.clone(), status);
                results.push(OpResult {
                    op_id: item.op_id,
                    status,
                    error,
                });
            }
            drop(st);
            shared.changed.notify_all();
            json(200, &OpsResponse { results })
        }
        ("POST", "/v1/send") => {
            let Some(key) = req.headers.get("idempotency-key").cloned() else {
                return error(400, "bad_request", "缺少 Idempotency-Key");
            };
            let Ok(send) = serde_json::from_slice::<SendRequest>(&req.body) else {
                return error(400, "bad_request", "请求体无效");
            };
            let mut st = lock();
            st.send_attempts.push((key.clone(), send));
            if let Some(&sent_at) = st.delivered.get(&key) {
                return json(
                    200,
                    &SendResponse {
                        sent_at,
                        duplicate: true,
                    },
                );
            }
            let sent_at = 1_700_000_123;
            st.delivered.insert(key, sent_at);
            if std::mem::take(&mut st.drop_first_send_response) {
                return Reply::Drop;
            }
            json(
                200,
                &SendResponse {
                    sent_at,
                    duplicate: false,
                },
            )
        }
        _ => error(404, "not_found", "接口不存在"),
    }
}

// ---------------------------------------------------------------------------
// 客户端侧的辅助
// ---------------------------------------------------------------------------

fn test_config(dir: &std::path::Path) -> SyncConfig {
    let mut cfg = SyncConfig::new(dir);
    cfg.backoff_initial = Duration::from_millis(100);
    cfg.backoff_max = Duration::from_millis(500);
    cfg.backoff_reset_after = Duration::from_millis(100);
    cfg.initial_fetch_limit = 2;
    cfg.relay_poll_wait = Duration::from_secs(5);
    cfg
}

/// 配对并添加服务器上的账户，返回 (服务器 id, 本地账户)。
fn pair_and_add(
    dir: &std::path::Path,
    fake: &FakeServer,
    code: &str,
    remote_ids: &[AccountId],
) -> (MailServerId, Vec<Account>) {
    let mut store = Store::open(dir.join("mail.db")).unwrap();
    let mut vault = Vault::open(dir.join("vault.bin")).unwrap();
    let server = pair_server_blocking(
        &mut store,
        &mut vault,
        &fake.pair_link(code),
        "测试设备",
        "windows",
    )
    .unwrap();
    let accounts = add_relay_accounts_blocking(&mut store, &vault, server.id, remote_ids).unwrap();
    (server.id, accounts)
}

fn wait_events(
    engine: &SyncEngine,
    events: &mut Vec<SyncEvent>,
    timeout: Duration,
    mut done: impl FnMut(&[SyncEvent]) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        events.extend(engine.drain_events());
        if done(events) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_until(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn last_state(events: &[SyncEvent], account: AccountId) -> Option<AccountSyncState> {
    events.iter().rev().find_map(|ev| match ev {
        SyncEvent::AccountState { account_id, state } if *account_id == account => {
            Some(state.clone())
        }
        _ => None,
    })
}

fn is_listening(events: &[SyncEvent], account: AccountId) -> bool {
    last_state(events, account) == Some(AccountSyncState::Listening)
}

fn folder_paths(store: &Store, account: AccountId) -> Vec<String> {
    let mut paths: Vec<String> = store
        .folders_of(account)
        .unwrap()
        .into_iter()
        .map(|f| f.path)
        .collect();
    paths.sort();
    paths
}

fn folder_id(store: &Store, account: AccountId, path: &str) -> FolderId {
    store
        .folders_of(account)
        .unwrap()
        .into_iter()
        .find(|f| f.path == path)
        .unwrap_or_else(|| panic!("本地没有文件夹「{path}」"))
        .id
}

fn message_by_subject(store: &Store, folder: FolderId, subject: &str) -> Option<MessageId> {
    store
        .list_messages(folder, "")
        .unwrap()
        .into_iter()
        .find(|m| m.subject == subject)
        .map(|m| m.id)
}

fn new_mail_ids(events: &[SyncEvent]) -> Vec<MessageId> {
    events
        .iter()
        .filter_map(|ev| match ev {
            SyncEvent::NewMail { message_ids, .. } => Some(message_ids.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[test]
fn pairing_saves_server_and_token_and_adding_accounts_rejects_email_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeServer::start("家里的服务器", "deva");
    fake.with(|f| {
        f.accounts.push(account_info(1, "alice@relay.test"));
        f.accounts.push(account_info(2, "bob@relay.test"));
    });
    let mut store = Store::open(dir.path().join("mail.db")).unwrap();
    let mut vault = Vault::open(dir.path().join("vault.bin")).unwrap();

    // 配对码不对：给出中文原因，本地什么都不写。
    let bad = PairLink::new(&fake.base_url(), "WRONG-CODE", None).unwrap();
    let err = pair_server_blocking(&mut store, &mut vault, &bad, "测试设备", "windows")
        .unwrap_err()
        .to_string();
    assert!(err.contains("配对码无效"), "{err}");
    assert!(store.list_mail_servers().unwrap().is_empty());

    // 配对成功：写 mail_servers，令牌进 vault。
    let server = pair_server_blocking(
        &mut store,
        &mut vault,
        &fake.pair_link("CODE-0001"),
        "测试设备",
        "windows",
    )
    .unwrap();
    assert_eq!(server.base_url, fake.base_url());
    assert_eq!(server.name, "家里的服务器");
    assert_eq!(server.device_id, "deva");
    assert_eq!(server.server_epoch, "家里的服务器-epoch-1");
    assert_eq!(server.change_cursor, 0);
    let reopened = Vault::open(dir.path().join("vault.bin")).unwrap();
    assert_eq!(
        reopened.server_token(server.id),
        Some("家里的服务器-token-1")
    );

    // 同一地址再配对一次：更新令牌，不新增服务器。
    let again = pair_server_blocking(
        &mut store,
        &mut vault,
        &fake.pair_link("CODE-0002"),
        "测试设备",
        "windows",
    )
    .unwrap();
    assert_eq!(again.id, server.id);
    assert_eq!(store.list_mail_servers().unwrap().len(), 1);
    let reopened = Vault::open(dir.path().join("vault.bin")).unwrap();
    assert_eq!(
        reopened.server_token(server.id),
        Some("家里的服务器-token-2")
    );

    // 本机已有 bob 的直连账户：列表里标出来，整批添加报错且一个都不写。
    store
        .add_account(&Account {
            id: 0,
            display_name: "Bob".into(),
            email: "bob@relay.test".into(),
            login: "bob@relay.test".into(),
            imap: account_info(2, "bob@relay.test").imap,
            smtp: account_info(2, "bob@relay.test").smtp,
            auth: AuthMethod::Password,
            signature: String::new(),
            note: String::new(),
            group_id: None,
            sort_order: 0,
            source: AccountSource::Direct,
        })
        .unwrap();
    let remote = list_remote_accounts_blocking(&store, &vault, server.id).unwrap();
    assert_eq!(remote.len(), 2);
    assert_eq!(remote[0].state, RemoteAccountState::NotAdded);
    assert!(matches!(
        remote[1].state,
        RemoteAccountState::DirectExists { .. }
    ));
    let err = add_relay_accounts_blocking(&mut store, &vault, server.id, &[1, 2])
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("bob@relay.test") && err.contains("直连"),
        "{err}"
    );
    assert!(store.accounts_of_server(server.id).unwrap().is_empty());

    // 只加 alice：来源是经这台服务器，带服务器上的账户 id。
    let added = add_relay_accounts_blocking(&mut store, &vault, server.id, &[1]).unwrap();
    assert_eq!(added.len(), 1);
    assert_eq!(
        added[0].source,
        AccountSource::Relay {
            server_id: server.id,
            remote_account_id: 1
        }
    );
    let remote = list_remote_accounts_blocking(&store, &vault, server.id).unwrap();
    assert!(matches!(remote[0].state, RemoteAccountState::Added { .. }));

    // 移除服务器：级联删掉账户，清掉令牌。
    remove_server(&mut store, &mut vault, server.id).unwrap();
    assert!(store.list_mail_servers().unwrap().is_empty());
    assert!(store.accounts_of_server(server.id).unwrap().is_empty());
    let reopened = Vault::open(dir.path().join("vault.bin")).unwrap();
    assert_eq!(reopened.server_token(server.id), None);
}

#[test]
fn initial_sync_then_long_poll_new_mail_body_older_and_search() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeServer::start("srv", "deva");
    seed_account(&fake, 1, "alice@relay.test");
    let (server_id, accounts) = pair_and_add(dir.path(), &fake, "CODE-1", &[1]);
    let alice = accounts[0].id;

    let engine = SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();
    let mut events = Vec::new();
    assert!(
        wait_events(&engine, &mut events, Duration::from_secs(10), |ev| {
            is_listening(ev, alice)
        }),
        "应完成初始同步并进入监听：{events:?}"
    );
    assert!(new_mail_ids(&events).is_empty(), "初始同步不提醒新邮件");

    // 文件夹按服务器快照（默认建的「草稿」「垃圾邮件」被替换掉），收件箱只拉最新的 2 封。
    let store = Store::open(dir.path().join("mail.db")).unwrap();
    assert_eq!(
        folder_paths(&store, alice),
        vec!["INBOX", "Sent", "Trash", "项目"]
    );
    let inbox = folder_id(&store, alice, "INBOX");
    let subjects: HashSet<String> = store
        .list_messages(inbox, "")
        .unwrap()
        .into_iter()
        .map(|m| m.subject)
        .collect();
    assert_eq!(
        subjects,
        HashSet::from(["Mail 2".to_owned(), "Mail 3".to_owned()])
    );
    let server = store.mail_server(server_id).unwrap().unwrap();
    assert_eq!(server.change_cursor, fake.lock().seq);
    assert_eq!(server.server_epoch, "srv-epoch-1");

    // 加载更早的邮件：补上第 1 封，服务器上已没有更早的。
    engine.load_older(alice, inbox, 50);
    assert!(wait_events(
        &engine,
        &mut events,
        Duration::from_secs(10),
        |ev| {
            ev.iter().any(|e| matches!(
            e,
            SyncEvent::OlderLoaded { folder_id, added: 1, has_more: false, .. } if *folder_id == inbox
        ))
        }
    ));
    assert!(message_by_subject(&store, inbox, "Mail 1").is_some());

    // 服务器端搜索：命中写进本地并回报本地 id。
    engine.search_remote(alice, inbox, "mail 1".into());
    assert!(wait_events(
        &engine,
        &mut events,
        Duration::from_secs(10),
        |ev| ev
            .iter()
            .any(|e| matches!(e, SyncEvent::RemoteSearchDone { .. }))
    ));
    let (matched, error) = events
        .iter()
        .find_map(|e| match e {
            SyncEvent::RemoteSearchDone {
                matched_ids, error, ..
            } => Some((matched_ids.clone(), error.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(error, None);
    assert_eq!(
        matched,
        vec![message_by_subject(&store, inbox, "Mail 1").unwrap()]
    );

    // 下载正文：与直连同一套解析入库，原始邮件里的 Bcc 记下来。
    let mail3 = message_by_subject(&store, inbox, "Mail 3").unwrap();
    let uid3 = store.message(mail3).unwrap().unwrap().uid;
    engine.fetch_body(alice, inbox, mail3, uid3);
    assert!(wait_events(
        &engine,
        &mut events,
        Duration::from_secs(10),
        |ev| ev
            .iter()
            .any(|e| matches!(e, SyncEvent::BodyReady { message_id } if *message_id == mail3))
    ));
    let body = store.body(mail3).unwrap().unwrap();
    assert!(
        body.text.unwrap_or_default().contains("Body of Mail 3"),
        "正文应写入本地"
    );
    assert_eq!(
        store
            .message_bcc(mail3)
            .unwrap()
            .into_iter()
            .map(|a| a.email)
            .collect::<Vec<_>>(),
        vec!["hidden@relay.test"]
    );

    // 长轮询：服务器来了新邮件，立即下发；收件箱未读新邮件发 NewMail，并静默预取了正文。
    let started = Instant::now();
    fake.with(|f| {
        f.add_message(1, "INBOX", "Mail 4", false, None);
    });
    assert!(
        wait_events(&engine, &mut events, Duration::from_secs(10), |ev| {
            !new_mail_ids(ev).is_empty()
        }),
        "应收到新邮件提醒：{events:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "长轮询应在新邮件到达时立即返回（轮询等待是 5 秒）"
    );
    let mail4 = message_by_subject(&store, inbox, "Mail 4").unwrap();
    assert_eq!(new_mail_ids(&events), vec![mail4]);
    assert!(store.has_body(mail4).unwrap(), "新邮件正文应已静默预取");
    assert!(!store.message(mail4).unwrap().unwrap().flags.seen);
    assert!(wait_until(Duration::from_secs(5), || {
        store.mail_server(server_id).unwrap().unwrap().change_cursor == fake.lock().seq
    }));
}

#[test]
fn reset_batch_triggers_full_resync_with_new_epoch() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeServer::start("srv", "deva");
    seed_account(&fake, 1, "alice@relay.test");
    let (server_id, accounts) = pair_and_add(dir.path(), &fake, "CODE-1", &[1]);
    let alice = accounts[0].id;

    let engine = SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();
    let mut events = Vec::new();
    assert!(wait_events(
        &engine,
        &mut events,
        Duration::from_secs(10),
        |ev| is_listening(ev, alice)
    ));
    let store = Store::open(dir.path().join("mail.db")).unwrap();
    assert!(folder_paths(&store, alice).contains(&"项目".to_owned()));

    // 服务器重装：epoch 变了，旧游标作废，「项目」没了，收件箱多了一封。
    fake.with(|f| {
        f.epoch = "srv-epoch-2".into();
        f.drop_folder_silently(1, "项目");
        f.floor = f.seq + 1;
        f.add_message(1, "INBOX", "Mail 4", false, None);
    });
    assert!(
        wait_until(Duration::from_secs(10), || {
            let server = store.mail_server(server_id).unwrap().unwrap();
            server.server_epoch == "srv-epoch-2" && server.change_cursor == fake.lock().seq
        }),
        "应全量重同步并记下新的 epoch 与游标"
    );
    assert_eq!(folder_paths(&store, alice), vec!["INBOX", "Sent", "Trash"]);
    let inbox = folder_id(&store, alice, "INBOX");
    let mail4 = message_by_subject(&store, inbox, "Mail 4");
    assert!(mail4.is_some(), "重同步应拉回收件箱最新一页");
    assert!(wait_events(
        &engine,
        &mut events,
        Duration::from_secs(10),
        |ev| is_listening(ev, alice)
    ));
    events.extend(engine.drain_events());
    assert!(
        !new_mail_ids(&events).contains(&mail4.unwrap()),
        "全量重同步不提醒新邮件"
    );
}

/// 服务器重建（epoch 变了）时账户还没重新导入：显示「服务器上已没有这个账户」，本地数据不动；
/// 运维重新导入、服务器同步好之后，同一个会话里就恢复监听并补上期间的新邮件，不用重启同步引擎。
#[test]
fn account_missing_after_rebuild_recovers_once_reimported() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeServer::start("srv", "deva");
    seed_account(&fake, 1, "alice@relay.test");
    let (server_id, accounts) = pair_and_add(dir.path(), &fake, "CODE-1", &[1]);
    let alice = accounts[0].id;

    let engine = SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();
    let mut events = Vec::new();
    assert!(wait_events(
        &engine,
        &mut events,
        Duration::from_secs(10),
        |ev| is_listening(ev, alice)
    ));
    let store = Store::open(dir.path().join("mail.db")).unwrap();
    let inbox = folder_id(&store, alice, "INBOX");
    let local_before = store.list_messages(inbox, "").unwrap().len();

    // 服务器重建：epoch 变了，旧游标作废（新的变更日志从新的序号开始），账户还没重新导入。
    let (folders, messages) = fake.with(|f| {
        f.epoch = "srv-epoch-2".into();
        f.floor = f.seq + 1;
        f.seq = f.floor;
        f.accounts.clear();
        (
            std::mem::take(&mut f.folders),
            std::mem::take(&mut f.messages),
        )
    });
    assert!(
        wait_events(&engine, &mut events, Duration::from_secs(10), |ev| {
            matches!(
                last_state(ev, alice),
                Some(AccountSyncState::Error(message)) if message.contains("服务器上已没有这个账户")
            )
        }),
        "重建后的服务器上没有这个账户，应如实显示：{events:?}"
    );
    assert!(wait_until(Duration::from_secs(10), || {
        store.mail_server(server_id).unwrap().unwrap().server_epoch == "srv-epoch-2"
    }));
    assert_eq!(
        folder_paths(&store, alice),
        vec!["INBOX", "Sent", "Trash", "项目"],
        "服务器上暂时没有这个账户时本地数据不动"
    );
    assert_eq!(store.list_messages(inbox, "").unwrap().len(), local_before);

    // 运维重新导入账户，服务器同步好：文件夹和邮件随变更流下发，期间还到了一封新邮件。
    fake.with(|f| {
        f.accounts.push(account_info(1, "alice@relay.test"));
        for folder in folders {
            f.folders.push(folder.clone());
            f.push(LogEntry::Folder(FolderChange::Upsert(folder)));
        }
        for message in messages {
            f.messages.push(message.clone());
            f.push(LogEntry::Message(MessageChange::Upsert(message)));
        }
        f.add_message(1, "INBOX", "Mail 4", false, None);
    });
    assert!(
        wait_events(&engine, &mut events, Duration::from_secs(10), |ev| {
            is_listening(ev, alice)
        }),
        "重新导入后应恢复监听：{events:?}"
    );
    assert!(
        wait_until(Duration::from_secs(10), || {
            message_by_subject(&store, inbox, "Mail 4").is_some()
        }),
        "应补上找不到账户期间到的新邮件"
    );
}

/// 服务器还没能同步收件箱时 `/v1/folders/older` 回 UIDVALIDITY 0：客户端不能把 0 记成 UIDVALIDITY
/// （否则之后真正的信头到来时整个收件箱被当成「UIDVALIDITY 变了」清空重插、逐封提醒）；
/// 服务器同步好、下发文件夹的变化后再刷新，原有的邮件不算新邮件。
#[test]
fn unknown_uidvalidity_from_server_is_not_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeServer::start("srv", "deva");
    seed_account(&fake, 1, "alice@relay.test");
    fake.with(|f| f.older_unknown.insert((1, "INBOX".into())));
    let (_, accounts) = pair_and_add(dir.path(), &fake, "CODE-1", &[1]);
    let alice = accounts[0].id;

    let engine = SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();
    let mut events = Vec::new();
    assert!(wait_events(
        &engine,
        &mut events,
        Duration::from_secs(10),
        |ev| is_listening(ev, alice)
    ));
    let store = Store::open(dir.path().join("mail.db")).unwrap();
    let inbox = folder_id(&store, alice, "INBOX");
    let synced_uv = |store: &Store| store.folder_sync_state(inbox).unwrap().unwrap().uidvalidity;
    assert_eq!(
        synced_uv(&store),
        None,
        "UIDVALIDITY 未知时收件箱仍是未同步"
    );
    assert!(store.list_messages(inbox, "").unwrap().is_empty());

    // 服务器同步好了收件箱：文件夹的变化随变更流下发，客户端随即刷新。
    fake.with(|f| {
        f.older_unknown.clear();
        let snap = f.folder(1, "INBOX").unwrap().clone();
        f.push(LogEntry::Folder(FolderChange::Upsert(snap)));
    });
    assert!(wait_until(Duration::from_secs(10), || {
        synced_uv(&store) == Some(7) && store.list_messages(inbox, "").unwrap().len() == 2
    }));
    events.extend(engine.drain_events());
    assert!(
        new_mail_ids(&events).is_empty(),
        "收件箱里原有的邮件不是新邮件"
    );
}

#[test]
fn writes_are_submitted_as_ops_and_rejections_roll_back() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeServer::start("srv", "deva");
    seed_account(&fake, 1, "alice@relay.test");
    let (_, accounts) = pair_and_add(dir.path(), &fake, "CODE-1", &[1]);
    let alice = accounts[0].id;

    let engine = SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();
    let mut events = Vec::new();
    assert!(wait_events(
        &engine,
        &mut events,
        Duration::from_secs(10),
        |ev| is_listening(ev, alice)
    ));
    let mut store = Store::open(dir.path().join("mail.db")).unwrap();
    let inbox = folder_id(&store, alice, "INBOX");
    let trash = folder_id(&store, alice, "Trash");
    let mail2 = message_by_subject(&store, inbox, "Mail 2").unwrap();
    let mail3 = message_by_subject(&store, inbox, "Mail 3").unwrap();
    let uid3 = store.message(mail3).unwrap().unwrap().uid;

    // 1. 标为已读：映射成 set_seen，op_id = 设备 id + pending_ops 行 id；受理后删掉待办。
    assert!(store.queue_set_seen(mail3, true).unwrap());
    let pending = store.list_pending_ops(alice).unwrap();
    assert_eq!(pending.len(), 1);
    let op_id = make_op_id("deva", pending[0].id);
    engine.flush_pending_ops(alice);
    assert!(
        wait_until(Duration::from_secs(10), || {
            store.list_pending_ops(alice).unwrap().is_empty()
        }),
        "受理后应删掉待办"
    );
    let sent = fake
        .lock()
        .ops
        .iter()
        .find(|op| op.op_id == op_id)
        .cloned()
        .expect("服务器应收到 set_seen");
    assert_eq!(
        sent.op,
        Op::SetSeen {
            message: MessageLocator {
                account: 1,
                folder: "INBOX".into(),
                uidvalidity: 7,
                uid: uid3,
            },
            seen: true,
        }
    );
    assert!(store.message(mail3).unwrap().unwrap().flags.seen);

    // 2. 移到「已删除」：提交 move；服务器下发新位置后，本地占位行就地升级，没有重复行。
    assert!(store.queue_move_message(mail2, trash).unwrap());
    engine.flush_pending_ops(alice);
    assert!(
        wait_until(Duration::from_secs(10), || {
            store
                .relay_message_target(mail2)
                .unwrap()
                .is_some_and(|t| t.uidvalidity == Some(9))
        }),
        "占位行应升级为服务器下发的真实行"
    );
    assert!(fake.lock().ops.iter().any(|op| matches!(
        &op.op,
        Op::Move { message, to_folder } if message.folder == "INBOX" && to_folder == "Trash"
    )));
    let target = store.relay_message_target(mail2).unwrap().unwrap();
    assert_eq!(target.folder_id, trash);
    assert_eq!(target.uid, 1, "应换成服务器上「已删除」里的新 UID");
    let in_trash = store.list_messages(trash, "").unwrap();
    assert_eq!(in_trash.len(), 1, "不应出现重复行");
    assert_eq!(in_trash[0].id, mail2);
    assert!(message_by_subject(&store, inbox, "Mail 2").is_none());
    assert!(store.list_pending_ops(alice).unwrap().is_empty());

    // 2b. 服务器受理了移动、之后回写 IMAP 失败：提示失败，邮件回到原文件夹，占位行不残留。
    fake.with(|f| f.fail_writeback_kinds.insert("move"));
    let project = folder_id(&store, alice, "项目");
    assert!(store.queue_move_message(mail3, project).unwrap());
    engine.flush_pending_ops(alice);
    assert!(
        wait_events(&engine, &mut events, Duration::from_secs(10), |ev| {
            ev.iter().any(|e| {
                matches!(
                    e,
                    SyncEvent::OperationFailed { account_id, message, .. }
                        if *account_id == alice && message.contains("服务器回写邮箱失败")
                )
            })
        }),
        "应提示服务器回写失败：{events:?}"
    );
    assert!(wait_until(Duration::from_secs(5), || {
        store.list_messages(project, "").unwrap().is_empty()
    }));
    let restored: Vec<_> = store
        .list_messages(inbox, "")
        .unwrap()
        .into_iter()
        .filter(|m| m.subject == "Mail 3")
        .collect();
    assert_eq!(restored.len(), 1, "邮件应回到收件箱且只有一行");
    assert_eq!(restored[0].uid, uid3);
    let mail3 = restored[0].id;
    fake.with(|f| f.fail_writeback_kinds.clear());

    // 3. 服务器拒绝星标：本地回滚并发 OperationFailed。
    fake.with(|f| f.reject_kinds.insert("set_flagged"));
    let (flagged, queued) = store.queue_toggle_flagged(mail3).unwrap().unwrap();
    assert!(flagged && queued);
    engine.flush_pending_ops(alice);
    assert!(
        wait_events(&engine, &mut events, Duration::from_secs(10), |ev| {
            ev.iter().any(|e| {
                matches!(
                    e,
                    SyncEvent::OperationFailed { account_id, message, .. }
                        if *account_id == alice && message.contains("服务器拒绝了这个操作")
                )
            })
        }),
        "应提示操作失败：{events:?}"
    );
    assert!(
        !store.message(mail3).unwrap().unwrap().flags.flagged,
        "应回滚"
    );
    assert!(store.list_pending_ops(alice).unwrap().is_empty());

    // 4. AppendSent：经服务器的账户不提交（服务器发信时已追加到「已发送」），待办直接清掉。
    let ops_before = fake.lock().ops.len();
    let raw = raw_mail("sent-1@relay.test", "Sent mail", None);
    engine.append_sent(alice, raw.clone());
    store
        .queue_append_sent(alice, None, Some("sent-1@relay.test"), &raw)
        .unwrap();
    engine.flush_pending_ops(alice);
    assert!(
        wait_until(Duration::from_secs(10), || {
            store.list_pending_ops(alice).unwrap().is_empty()
        }),
        "AppendSent 待办应被丢弃"
    );
    assert_eq!(fake.lock().ops.len(), ops_before, "不应提交任何操作");
    assert!(
        !store
            .list_pending_ops(alice)
            .unwrap()
            .iter()
            .any(|op| matches!(op.kind, PendingOpKind::AppendSent { .. }))
    );

    // 5. 新建文件夹：经 ops 提交，服务器建好后随变更流回来。
    engine.create_folder(alice, "归档2".into());
    assert!(
        wait_until(Duration::from_secs(10), || {
            folder_paths(&store, alice).contains(&"归档2".to_owned())
                && store.list_relay_folder_ops(alice).unwrap().is_empty()
        }),
        "新建的文件夹应出现在本地"
    );
    assert!(fake.lock().folder(1, "归档2").is_some());
    assert!(new_mail_ids(&events).is_empty());
}

#[test]
fn unauthorized_marks_all_accounts_auth_failed_and_stops_retrying() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeServer::start("srv", "deva");
    seed_account(&fake, 1, "alice@relay.test");
    fake.with(|f| {
        f.accounts.push(account_info(2, "carol@relay.test"));
        f.add_folder(2, "INBOX", FolderRole::Inbox, 21);
    });
    let (_, accounts) = pair_and_add(dir.path(), &fake, "CODE-1", &[1, 2]);
    let (alice, carol) = (accounts[0].id, accounts[1].id);

    let engine = SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();
    let mut events = Vec::new();
    assert!(wait_events(
        &engine,
        &mut events,
        Duration::from_secs(10),
        |ev| is_listening(ev, alice) && is_listening(ev, carol)
    ));

    // 令牌被吊销：挂住的长轮询立即拿到 401，名下所有账户都标为授权失效。
    fake.with(|f| f.unauthorized = true);
    let auth_failed = AccountSyncState::AuthFailed(
        "邮件服务器「srv」的设备令牌已失效（可能已被吊销），请重新配对。".into(),
    );
    assert!(
        wait_events(&engine, &mut events, Duration::from_secs(10), |ev| {
            last_state(ev, alice) == Some(auth_failed.clone())
                && last_state(ev, carol) == Some(auth_failed.clone())
        }),
        "应标为授权失效：{events:?}"
    );

    // 停止重试：退避间隔过去好几轮，「立即同步」也不会再发请求。
    let requests = fake.request_count();
    engine.sync_now(Some(alice));
    engine.sync_now(None);
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(fake.request_count(), requests, "授权失效后不应自动重试");

    // 离线期间的写操作照样落进 pending_ops，不丢。
    let mut store = Store::open(dir.path().join("mail.db")).unwrap();
    let inbox = folder_id(&store, alice, "INBOX");
    let mail3 = message_by_subject(&store, inbox, "Mail 3").unwrap();
    assert!(store.queue_set_seen(mail3, true).unwrap());
    engine.flush_pending_ops(alice);
    thread::sleep(Duration::from_millis(300));
    assert_eq!(store.list_pending_ops(alice).unwrap().len(), 1);

    // 重新配对（这里直接恢复令牌）后 ReloadAccounts：恢复监听，并提交积压的写操作。
    fake.with(|f| f.unauthorized = false);
    engine.reload_accounts();
    assert!(
        wait_events(&engine, &mut events, Duration::from_secs(10), |ev| {
            is_listening(ev, alice) && is_listening(ev, carol)
        }),
        "ReloadAccounts 后应恢复：{events:?}"
    );
    assert!(wait_until(Duration::from_secs(10), || {
        store.list_pending_ops(alice).unwrap().is_empty()
    }));
    assert!(
        fake.lock()
            .ops
            .iter()
            .any(|op| matches!(op.op, Op::SetSeen { seen: true, .. }))
    );
}

#[test]
fn two_servers_sync_independently() {
    let dir = tempfile::tempdir().unwrap();
    let fake_a = FakeServer::start("srv-a", "deva");
    let fake_b = FakeServer::start("srv-b", "devb");
    seed_account(&fake_a, 1, "alice@relay.test");
    seed_account(&fake_b, 1, "dave@relay.test");
    let (_, a_accounts) = pair_and_add(dir.path(), &fake_a, "CODE-A", &[1]);
    let (_, b_accounts) = pair_and_add(dir.path(), &fake_b, "CODE-B", &[1]);
    let (alice, dave) = (a_accounts[0].id, b_accounts[0].id);

    let engine = SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();
    let mut events = Vec::new();
    assert!(
        wait_events(&engine, &mut events, Duration::from_secs(10), |ev| {
            is_listening(ev, alice) && is_listening(ev, dave)
        }),
        "两台服务器都应进入监听：{events:?}"
    );
    let store = Store::open(dir.path().join("mail.db")).unwrap();
    assert_eq!(folder_paths(&store, alice), folder_paths(&store, dave));

    // B 的令牌失效只影响 B 名下的账户。
    fake_b.with(|f| f.unauthorized = true);
    assert!(wait_events(
        &engine,
        &mut events,
        Duration::from_secs(10),
        |ev| matches!(last_state(ev, dave), Some(AccountSyncState::AuthFailed(_)))
    ));

    // A 照常收信。
    fake_a.with(|f| {
        f.add_message(1, "INBOX", "Mail 4", false, None);
    });
    assert!(
        wait_events(&engine, &mut events, Duration::from_secs(10), |ev| {
            ev.iter().any(|e| {
                matches!(
                    e,
                    SyncEvent::NewMail { account_id, .. } if *account_id == alice
                )
            })
        }),
        "A 应照常收到新邮件：{events:?}"
    );
    assert!(is_listening(&events, alice));
    let inbox_a = folder_id(&store, alice, "INBOX");
    let inbox_b = folder_id(&store, dave, "INBOX");
    assert!(message_by_subject(&store, inbox_a, "Mail 4").is_some());
    assert!(message_by_subject(&store, inbox_b, "Mail 4").is_none());
}

/// 「立即同步」打断长轮询后先报 Syncing、做完这一轮再回到 Listening，和直连账户一样。
/// 原先状态一直是 Listening、一个事件也不发，手机端下拉刷新要等满 15 秒超时（MuMu e2e 发现）。
#[test]
fn sync_now_reports_syncing_then_listening() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeServer::start("srv-a", "deva");
    seed_account(&fake, 1, "alice@relay.test");
    let (_, accounts) = pair_and_add(dir.path(), &fake, "CODE-A", &[1]);
    let alice = accounts[0].id;

    let engine = SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();
    let mut events = Vec::new();
    assert!(
        wait_events(&engine, &mut events, Duration::from_secs(10), |ev| {
            is_listening(ev, alice)
        }),
        "应进入长轮询：{events:?}"
    );

    // 单个账户的「立即同步」和全部账户的都要报；测试的长轮询要等 5 秒，4 秒内必须走完一轮。
    for target in [Some(alice), None] {
        thread::sleep(Duration::from_millis(300));
        events.clear();
        engine.sync_now(target);
        assert!(
            wait_events(&engine, &mut events, Duration::from_secs(4), |ev| {
                let syncing = ev.iter().any(|e| {
                    matches!(
                        e,
                        SyncEvent::AccountState { account_id, state: AccountSyncState::Syncing(_) }
                            if *account_id == alice
                    )
                });
                syncing && is_listening(ev, alice)
            }),
            "sync_now({target:?}) 后应先报 Syncing 再回到 Listening：{events:?}"
        );
    }
}

#[test]
fn send_via_server_retries_with_the_same_idempotency_key() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeServer::start("srv", "deva");
    fake.with(|f| f.accounts.push(account_info(5, "alice@relay.test")));
    let (_, accounts) = pair_and_add(dir.path(), &fake, "CODE-1", &[5]);
    let store = Store::open(dir.path().join("mail.db")).unwrap();
    let vault = Vault::open(dir.path().join("vault.bin")).unwrap();

    let target = RelaySendTarget::resolve(&store, &vault, &accounts[0]).unwrap();
    assert_eq!(target.remote_account_id, 5);
    let raw = raw_mail("out-1@relay.test", "Hello", Some("hidden@relay.test"));
    let key = idempotency_key_for(target.remote_account_id, &raw);
    assert_eq!(key, idempotency_key_for(5, &raw), "同一封信的幂等键稳定");

    // 第一次投递成功但应答丢了：客户端用同一个键重试，服务器认出是重复请求，只发一次。
    fake.with(|f| f.drop_first_send_response = true);
    let recipients = vec!["bob@relay.test".to_owned(), "hidden@relay.test".to_owned()];
    let response =
        send_via_server_blocking(&target, &raw, "alice@relay.test", &recipients, &key).unwrap();
    assert!(response.duplicate);
    let st = fake.lock();
    assert_eq!(st.send_attempts.len(), 2);
    assert!(st.send_attempts.iter().all(|(k, _)| *k == key));
    assert_eq!(st.delivered.len(), 1);
    let (_, request) = &st.send_attempts[0];
    assert_eq!(request.account, 5);
    assert_eq!(request.envelope_from, "alice@relay.test");
    assert_eq!(request.recipients, recipients);
    assert_eq!(request.raw, raw);
}

/// 服务器重建 `mail.db` 后按不同顺序重新导入账户，账户 id 错位（原来 alice=1、bob=2，重建后先导 bob）：
/// 客户端按邮箱核对，两个账户都标为「服务器上的账户已变化」，不把对方的邮件写进本地，
/// 也不经错位的账户发信；id 与邮箱重新对上后恢复同步。
#[test]
fn reassigned_account_ids_after_rebuild_never_mix_mailboxes() {
    let dir = tempfile::tempdir().unwrap();
    let fake = FakeServer::start("srv", "deva");
    seed_account(&fake, 1, "alice@relay.test");
    seed_account(&fake, 2, "bob@relay.test");
    let (server_id, accounts) = pair_and_add(dir.path(), &fake, "CODE-1", &[1, 2]);
    let (alice, bob) = (accounts[0].id, accounts[1].id);
    assert_eq!(accounts[0].email, "alice@relay.test");

    let engine = SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();
    let mut events = Vec::new();
    assert!(wait_events(
        &engine,
        &mut events,
        Duration::from_secs(10),
        |ev| is_listening(ev, alice) && is_listening(ev, bob)
    ));
    let store = Store::open(dir.path().join("mail.db")).unwrap();
    let vault = Vault::open(dir.path().join("vault.bin")).unwrap();
    let (alice_inbox, bob_inbox) = (
        folder_id(&store, alice, "INBOX"),
        folder_id(&store, bob, "INBOX"),
    );
    let count = |folder: FolderId| store.list_messages(folder, "").unwrap().len();
    let (alice_before, bob_before) = (count(alice_inbox), count(bob_inbox));

    // 服务器重建：epoch 变了，先导入 bob（得到 id 1），再导入 alice（id 2），各有一封新信。
    let mark = events.len();
    fake.with(|f| {
        f.epoch = "srv-epoch-2".into();
        f.floor = f.seq + 1;
        f.seq = f.floor;
        f.accounts.clear();
        f.folders.clear();
        f.messages.clear();
        f.raws.clear();
        f.uidnext.clear();
        f.ops.clear();
        f.accounts.push(account_info(1, "bob@relay.test"));
        f.add_folder(1, "INBOX", FolderRole::Inbox, 70);
        f.add_message(1, "INBOX", "给 bob 的私信", false, None);
        f.accounts.push(account_info(2, "alice@relay.test"));
        f.add_folder(2, "INBOX", FolderRole::Inbox, 80);
        f.add_message(2, "INBOX", "给 alice 的私信", false, None);
    });
    let changed = |state: Option<AccountSyncState>| matches!(state, Some(AccountSyncState::Error(message)) if message.contains("服务器上的账户已变化"));
    assert!(
        wait_events(&engine, &mut events, Duration::from_secs(10), |ev| {
            changed(last_state(ev, alice)) && changed(last_state(ev, bob))
        }),
        "id 错位的账户应标为「服务器上的账户已变化」：{events:?}"
    );
    assert!(wait_until(Duration::from_secs(10), || {
        store.mail_server(server_id).unwrap().unwrap().server_epoch == "srv-epoch-2"
    }));
    // 错位之后的写操作：绝不能提交到别人的邮箱，留在本地队列里。
    engine.set_seen(alice, alice_inbox, 3, true);
    // 再等一会儿（含一轮提交写操作），确认之后也没有写进去、没有提交。
    thread::sleep(Duration::from_millis(800));
    events.extend(engine.drain_events());
    for (folder, subject) in [
        (alice_inbox, "给 bob 的私信"),
        (alice_inbox, "给 alice 的私信"),
        (bob_inbox, "给 alice 的私信"),
        (bob_inbox, "给 bob 的私信"),
    ] {
        assert!(
            message_by_subject(&store, folder, subject).is_none(),
            "「{subject}」不应写进错位的账户"
        );
    }
    assert_eq!(count(alice_inbox), alice_before, "本地已有的邮件不动");
    assert_eq!(count(bob_inbox), bob_before);
    assert!(
        new_mail_ids(&events[mark..]).is_empty(),
        "不提醒别人的新邮件"
    );
    assert!(
        fake.lock().ops.is_empty(),
        "错位账户的写操作不能提交到别人的邮箱"
    );
    assert!(
        !store.list_pending_ops(alice).unwrap().is_empty(),
        "写操作留在本地队列里，不丢"
    );

    // 发信：服务器上 id 1 已是 bob，不能用它替 alice 发信。
    let target = RelaySendTarget::resolve(&store, &vault, &accounts[0]).unwrap();
    let raw = raw_mail("out-x@relay.test", "Hello", None);
    let key = idempotency_key_for(target.remote_account_id, &raw);
    let err = send_via_server_blocking(
        &target,
        &raw,
        "alice@relay.test",
        &["carol@relay.test".to_owned()],
        &key,
    )
    .unwrap_err();
    assert!(
        matches!(err, mail_core::relay::send::RelaySendError::AccountChanged),
        "{err:?}"
    );
    assert!(!err.needs_repair());
    assert!(fake.lock().send_attempts.is_empty(), "不能发出");

    // 运维按原来的顺序重新编号后，id 与邮箱对上：恢复同步，补上各自的新信。
    fake.with(|f| {
        for account in &mut f.accounts {
            account.id = if account.email.starts_with("alice") {
                1
            } else {
                2
            };
        }
        let swap = |id: AccountId| if id == 1 { 2 } else { 1 };
        for folder in &mut f.folders {
            folder.account = swap(folder.account);
        }
        for message in &mut f.messages {
            message.account = swap(message.account);
        }
        f.raws = std::mem::take(&mut f.raws)
            .into_iter()
            .map(|((id, path, uid), raw)| ((swap(id), path, uid), raw))
            .collect();
        f.epoch = "srv-epoch-3".into();
        f.floor = f.seq + 1;
        f.seq = f.floor;
    });
    assert!(
        wait_events(&engine, &mut events, Duration::from_secs(10), |ev| {
            is_listening(ev, alice) && is_listening(ev, bob)
        }),
        "id 与邮箱重新对上后恢复同步：{events:?}"
    );
    assert!(wait_until(Duration::from_secs(10), || {
        message_by_subject(&store, alice_inbox, "给 alice 的私信").is_some()
            && message_by_subject(&store, bob_inbox, "给 bob 的私信").is_some()
    }));
    assert!(message_by_subject(&store, alice_inbox, "给 bob 的私信").is_none());
    assert!(message_by_subject(&store, bob_inbox, "给 alice 的私信").is_none());
}
