//! 经服务器收发的门面测试：本机回环上的最小假邮件服务器（mail-server v1 接口里配对、账户、发信、图片代理这几项；
//! 写法参照 `crates/mail-core/tests/relay_sync.rs`），配合真实的 `MailService`（含同步引擎）。
//!
//! 变更流与服务器信息一律回 503：同步引擎为经服务器的账户起的 server_worker 只会按退避重试，不会写本地库，
//! 不干扰这里要验证的配对、选路与图片代理。令牌被吊销（`revoked`）时所有带令牌的接口回 401。

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use mail_core::model::{
    Account, AccountSource, Address, AuthMethod, Flags, FolderRole, MessageBody, MessageSummary,
    Security, ServerConfig,
};
use mail_core::relay::proto::{
    API_VERSION, AccountInfo, AccountList, AccountSyncStatus, ErrorBody, PairRequest, PairResponse,
    Scope, Secret, SendRequest as WireSendRequest, SendResponse,
};
use mail_core::relay::setup::current_platform;
use mail_core::store::PendingOpKind;
use mail_core::vault::{Credential, Vault};

use crate::api::models::{
    AccountSourceKind, ComposeAttachment, ComposeDraft, MailEvent, MailEventKind, PairFailureKind,
    PairInput, RemoteAccountStateKind, ServerHealthKind,
};
use crate::background::RoundTiming;
use crate::compose::SendRoute;
use crate::service::{MailService, vault_path};

// ---------------------------------------------------------------------------
// 假服务器
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeState {
    name: String,
    codes: HashSet<String>,
    tokens: HashSet<String>,
    issued: u32,
    revoked: bool,
    accounts: Vec<AccountInfo>,
    /// 收到的配对请求：（设备名，平台）
    pairings: Vec<(String, String)>,
    /// 收到的请求：`方法 路径`
    requests: Vec<String>,
    /// 收到的发信：（幂等键，请求）
    sends: Vec<(String, WireSendRequest)>,
    /// 图片代理能取到的图片：原地址 → 数据
    images: HashMap<String, Vec<u8>>,
}

struct FakeRelay {
    state: Arc<Mutex<FakeState>>,
    port: u16,
}

impl FakeRelay {
    fn start(name: &str) -> FakeRelay {
        let state = Arc::new(Mutex::new(FakeState {
            name: name.to_owned(),
            ..FakeState::default()
        }));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = Arc::clone(&state);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let shared = Arc::clone(&shared);
                thread::spawn(move || handle(stream, &shared));
            }
        });
        FakeRelay { state, port }
    }

    fn lock(&self) -> MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// 生成一个一次性配对码，返回配对链接。
    fn link(&self, code: &str) -> String {
        self.lock().codes.insert(code.to_owned());
        format!(
            "minimail://pair?url=http%3A%2F%2F127.0.0.1%3A{}&code={code}",
            self.port
        )
    }

    fn add_account(&self, id: i64, email: &str) {
        let config = |host: &str| ServerConfig {
            host: host.into(),
            port: 993,
            security: Security::Tls,
        };
        self.lock().accounts.push(AccountInfo {
            id,
            email: email.into(),
            display_name: format!("用户{id}"),
            signature: String::new(),
            login: String::new(),
            imap: config("imap.gmail.com"),
            smtp: config("smtp.gmail.com"),
            auth: AuthMethod::Password,
            sync: AccountSyncStatus::Listening,
        });
    }

    fn count(&self, request: &str) -> usize {
        self.lock()
            .requests
            .iter()
            .filter(|r| r.as_str() == request)
            .count()
    }
}

struct Reply {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

/// JSON 应答（`body` 是已序列化的 JSON）。
fn json(status: u16, body: Vec<u8>) -> Reply {
    Reply {
        status,
        content_type: "application/json",
        body,
    }
}

fn error(status: u16, code: &str, message: &str) -> Reply {
    json(
        status,
        serde_json::to_vec(&ErrorBody::new(code, message)).unwrap(),
    )
}

/// 查询参数解码（`application/x-www-form-urlencoded`：`+` 是空格）。
fn decode_query(value: &str) -> String {
    crate::body_html::percent_decode(&value.replace('+', " "))
}

fn handle(mut stream: TcpStream, state: &Mutex<FakeState>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let Ok(clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(clone);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return;
    };
    let mut headers = HashMap::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 {
            return;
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
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query: HashMap<String, String> = query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (decode_query(k), decode_query(v)))
        .collect();
    let reply = route(state, method, path, &query, &headers, &body);
    let head = format!(
        "HTTP/1.1 {} X\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        reply.status,
        reply.content_type,
        reply.body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&reply.body);
    let _ = stream.flush();
}

fn route(
    state: &Mutex<FakeState>,
    method: &str,
    path: &str,
    query: &HashMap<String, String>,
    headers: &HashMap<String, String>,
    body: &[u8],
) -> Reply {
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    st.requests.push(format!("{method} {path}"));
    if (method, path) == ("POST", "/v1/pair") {
        let Ok(pair) = serde_json::from_slice::<PairRequest>(body) else {
            return error(400, "bad_request", "请求体无效");
        };
        if !st.codes.remove(pair.code.expose()) {
            return error(401, "invalid_pairing_code", "配对码无效");
        }
        let device_name = pair.device_name.clone();
        st.pairings.push((pair.device_name, pair.platform));
        st.issued += 1;
        let token = format!("token-{}", st.issued);
        st.tokens.insert(token.clone());
        st.revoked = false;
        return json(
            200,
            serde_json::to_vec(&PairResponse {
                device_id: "dev1".into(),
                device_name,
                token: Secret::new(token),
                server_epoch: "epoch-1".into(),
                server_name: st.name.clone(),
                scopes: Scope::ALL.to_vec(),
                allowed_accounts: None,
                api_version: API_VERSION,
            })
            .unwrap(),
        );
    }
    let token = headers
        .get("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default();
    if st.revoked || !st.tokens.contains(token) {
        return error(401, "unauthorized", "设备令牌无效或已被吊销");
    }
    match (method, path) {
        ("GET", "/v1/accounts") => json(
            200,
            serde_json::to_vec(&AccountList {
                accounts: st.accounts.clone(),
            })
            .unwrap(),
        ),
        ("POST", "/v1/send") => {
            let Some(key) = headers.get("idempotency-key").cloned() else {
                return error(400, "bad_request", "缺少 Idempotency-Key");
            };
            let Ok(send) = serde_json::from_slice::<WireSendRequest>(body) else {
                return error(400, "bad_request", "请求体无效");
            };
            st.sends.push((key, send));
            json(
                200,
                serde_json::to_vec(&SendResponse {
                    sent_at: 1_700_000_123,
                    duplicate: false,
                })
                .unwrap(),
            )
        }
        ("GET", "/v1/proxy/image") => {
            let url = query.get("url").cloned().unwrap_or_default();
            match st.images.get(&url) {
                Some(data) => Reply {
                    status: 200,
                    content_type: "image/png",
                    body: data.clone(),
                },
                None => error(404, "not_found", "图片不存在"),
            }
        }
        // 变更流与服务器信息：让 server_worker 按退避重试，不写本地库
        _ => error(503, "unavailable", "测试服务器不提供这个接口"),
    }
}

// ---------------------------------------------------------------------------
// 辅助
// ---------------------------------------------------------------------------

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nFAKE-IMAGE";

fn link_input(link: String) -> PairInput {
    PairInput {
        link: Some(link),
        base_url: String::new(),
        code: String::new(),
        pin: None,
    }
}

fn closed_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn direct_account(service: &MailService, email: &str) -> Account {
    let server = ServerConfig {
        host: "127.0.0.1".into(),
        port: closed_port(),
        security: Security::None,
    };
    service
        .save_account(
            &Account {
                id: 0,
                display_name: "直连".into(),
                email: email.into(),
                login: email.into(),
                imap: server.clone(),
                smtp: server,
                auth: AuthMethod::Password,
                signature: String::new(),
                note: String::new(),
                group_id: None,
                sort_order: 0,
                source: AccountSource::Direct,
            },
            Credential::Password { secret: "x".into() },
        )
        .unwrap()
}

/// 配对并添加服务器上的账户 `remote_id`，返回（服务器 id，本地账户 id）。
fn pair_and_add(service: &MailService, fake: &FakeRelay, remote_id: i64) -> (i64, i64) {
    let outcome = service.pair_server(&link_input(fake.link("ADD-CODE")), "测试手机");
    let server = outcome.server.expect("配对成功");
    let added = service
        .add_remote_accounts(server.id, &[remote_id])
        .unwrap();
    (server.id, added[0].id)
}

/// 在账户的收件箱放一封邮件，返回邮件 id。
fn seed_inbox(service: &MailService, account_id: i64, uid: u32, subject: &str) -> i64 {
    let mut store = service.store();
    let inbox = store
        .folders_of(account_id)
        .unwrap()
        .into_iter()
        .find(|f| f.role == FolderRole::Inbox)
        .expect("新账户自带收件箱")
        .id;
    store
        .upsert_message(
            &MessageSummary {
                id: 0,
                account_id,
                folder_id: inbox,
                uid,
                message_id: Some(format!("orig-{uid}@example.com")),
                subject: subject.into(),
                from: Some(Address::new("张三", "zhang@example.com")),
                reply_to: Vec::new(),
                to: Vec::new(),
                cc: Vec::new(),
                date: 1_700_000_000 + i64::from(uid),
                preview: String::new(),
                flags: Flags::default(),
                has_attachments: false,
                size: 100,
                in_reply_to: None,
                references: Some("<root@example.com>".into()),
                sender_auth_aligned: false,
                sender_auth_failed: false,
            },
            Some(7),
        )
        .unwrap()
}

/// 一封新邮件：收件人 `to`，密送 secret@example.com。
fn draft(service: &MailService, account_id: i64, to: &str) -> ComposeDraft {
    ComposeDraft {
        to: to.into(),
        bcc: "secret@example.com".into(),
        subject: "周报".into(),
        body: "本周进展".into(),
        ..service.new_draft(account_id).unwrap()
    }
}

/// 准备发送（存进草稿箱）并立即发出，返回发信结果；准备没通过时返回准备阶段的错误。
fn prepare_and_send(
    service: &MailService,
    draft: &ComposeDraft,
) -> crate::api::models::SendOutcome {
    let prepared = service.prepare_send(draft);
    match prepared.draft {
        Some(saved) => service.send_draft(saved.draft_id.unwrap()),
        None => crate::api::models::SendOutcome {
            sent: None,
            error: prepared.error,
            repair_server_id: prepared.repair_server_id,
        },
    }
}

fn pending_kinds(service: &MailService, account_id: i64) -> Vec<&'static str> {
    service
        .store()
        .list_pending_ops(account_id)
        .unwrap()
        .into_iter()
        .map(|op| match op.kind {
            PendingOpKind::SetSeen { .. } => "SetSeen",
            PendingOpKind::SetFlagged { .. } => "SetFlagged",
            PendingOpKind::SetAnswered { .. } => "SetAnswered",
            PendingOpKind::Move { .. } => "Move",
            PendingOpKind::Delete { .. } => "Delete",
            PendingOpKind::AppendSent { .. } => "AppendSent",
            PendingOpKind::MarkFolderAllSeen { .. } => "MarkFolderAllSeen",
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[test]
fn pair_list_add_rename_repair_and_remove_servers() {
    let dir = tempfile::tempdir().unwrap();
    let service = MailService::open(dir.path()).unwrap();
    let fake = FakeRelay::start("我的 VPS");
    fake.add_account(5, "me@gmail.com");
    fake.add_account(6, "me@qq.com");
    direct_account(&service, "me@qq.com");

    // 配对：设备名与平台报给服务器，服务器记进本地库
    let outcome = service.pair_server(&link_input(fake.link("CODE-1")), "  Pixel 8  ");
    assert_eq!(outcome.failure, None);
    let server = outcome.server.unwrap();
    assert_eq!(server.name, "我的 VPS");
    assert_eq!(server.base_url, fake.base_url());
    assert_eq!(server.tls_pin, None);
    assert_eq!(server.health, ServerHealthKind::NoAccounts);
    assert_eq!(
        fake.lock().pairings,
        vec![("Pixel 8".to_owned(), current_platform().to_owned())]
    );
    assert_eq!(service.list_servers().unwrap(), vec![server.clone()]);

    // 服务器上的账户：同邮箱已是直连账户的不能勾选
    let remote = service.list_remote_accounts(server.id).unwrap();
    assert_eq!(remote.len(), 2);
    assert_eq!(remote[0].state, RemoteAccountStateKind::NotAdded);
    assert!(remote[0].can_add);
    assert_eq!(remote[1].state, RemoteAccountStateKind::DirectExists);
    assert!(!remote[1].can_add);
    assert!(remote[1].note.as_deref().unwrap().contains("直连"));

    // 添加：来源是经这台服务器，imap / smtp 是展示值
    let added = service.add_remote_accounts(server.id, &[5]).unwrap();
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].source, AccountSourceKind::Relay);
    assert_eq!(added[0].server_id, Some(server.id));
    assert_eq!(added[0].imap_host, "imap.gmail.com");
    let remote = service.list_remote_accounts(server.id).unwrap();
    assert_eq!(remote[0].state, RemoteAccountStateKind::Added);
    assert_eq!(remote[0].local_account_id, Some(added[0].id));
    let listed = service.list_servers().unwrap();
    assert_eq!(listed[0].account_count, 1);
    assert_eq!(listed[0].account_emails, vec!["me@gmail.com".to_owned()]);
    // 冲突的整批不加；服务器上没有的 id 报错
    assert!(
        service
            .add_remote_accounts(server.id, &[6])
            .unwrap_err()
            .contains("直连")
    );
    assert!(
        service
            .add_remote_accounts(server.id, &[99])
            .unwrap_err()
            .contains("id=99")
    );
    assert!(service.add_remote_accounts(server.id, &[]).is_err());
    assert_eq!(service.list_accounts().unwrap().len(), 2);

    // 改名
    assert_eq!(
        service
            .rename_server(server.id, "  公司服务器 ")
            .unwrap()
            .name,
        "公司服务器"
    );
    assert!(service.rename_server(server.id, "   ").is_err());

    // 配对码无效：按类别给出提示
    let wrong = service.pair_server(
        &PairInput {
            link: None,
            base_url: fake.base_url(),
            code: "WRONG".into(),
            pin: None,
        },
        "Pixel 8",
    );
    let failure = wrong.failure.unwrap();
    assert_eq!(failure.kind, PairFailureKind::InvalidCode);
    assert_eq!(failure.title, "配对码无效");
    // 连不上
    let unreachable = service.pair_server(
        &PairInput {
            link: None,
            base_url: format!("http://127.0.0.1:{}", closed_port()),
            code: "CODE".into(),
            pin: None,
        },
        "Pixel 8",
    );
    assert_eq!(
        unreachable.failure.unwrap().kind,
        PairFailureKind::Unreachable
    );

    // 重新配对：地址必须是这台服务器；不填地址时沿用它的地址，令牌换成新的，名字与账户保留
    let other = FakeRelay::start("另一台");
    let mismatch = service.repair_server(server.id, &link_input(other.link("X")), "Pixel 8");
    let failure = mismatch.failure.unwrap();
    assert_eq!(failure.kind, PairFailureKind::Input);
    assert!(failure.message.contains("不一致"), "{}", failure.message);
    fake.lock().codes.insert("REPAIR".into());
    let repaired = service.repair_server(
        server.id,
        &PairInput {
            link: None,
            base_url: String::new(),
            code: "REPAIR".into(),
            pin: None,
        },
        "Pixel 8",
    );
    assert_eq!(repaired.failure, None);
    let repaired = repaired.server.unwrap();
    assert_eq!(repaired.id, server.id);
    assert_eq!(repaired.name, "公司服务器");
    assert_eq!(repaired.account_count, 1);
    let vault = Vault::open(vault_path(dir.path())).unwrap();
    assert_eq!(vault.server_token(server.id), Some("token-2"));

    // 移除：名下账户一并删除，令牌清掉，直连账户不受影响
    service.remove_server(server.id).unwrap();
    assert!(service.list_servers().unwrap().is_empty());
    let accounts = service.list_accounts().unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].email, "me@qq.com");
    let vault = Vault::open(vault_path(dir.path())).unwrap();
    assert_eq!(vault.server_token(server.id), None);
}

#[test]
fn send_goes_through_server_for_relay_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let service = MailService::open(dir.path()).unwrap();
    let fake = FakeRelay::start("VPS");
    fake.add_account(5, "me@gmail.com");
    let (server_id, account_id) = pair_and_add(&service, &fake, 5);
    let account = service.store().account(account_id).unwrap().unwrap();
    assert_eq!(SendRoute::of(&account), SendRoute::Relay { server_id });

    // 回复收件箱里的一封信，再带一个附件：带回复头，发出后原邮件标为已回复并回写
    let original = seed_inbox(&service, account_id, 40, "原邮件");
    let mut reply = service.reply_draft(original, false).unwrap();
    assert_eq!(reply.to, "zhang@example.com");
    reply.to = "boss@example.com".into();
    reply.bcc = "secret@example.com".into();
    reply.body = format!("本周进展{}", reply.body);
    let file = dir.path().join("picked-report");
    std::fs::write(&file, b"%PDF-1.4").unwrap();
    reply.attachments.push(ComposeAttachment {
        filename: "周报.pdf".into(),
        mime_type: "application/pdf".into(),
        size: 8,
        path: Some(file.display().to_string()),
        message_id: None,
        index: None,
    });
    let prepared = service.prepare_send(&reply);
    assert_eq!(prepared.error, None);
    let draft_id = prepared.draft.unwrap().draft_id.unwrap();
    assert!(fake.lock().sends.is_empty(), "准备阶段不联网、不发信");
    let outcome = service.send_draft(draft_id);
    assert_eq!(outcome.error, None);
    let sent = outcome.sent.unwrap();
    assert!(sent.local_message_id.is_some(), "照样写入本地「已发送」");
    assert!(service.load_draft(draft_id).is_err(), "发出后删掉草稿");

    let sends = &fake.lock().sends;
    assert_eq!(sends.len(), 1);
    let (key, wire) = &sends[0];
    assert!(key.starts_with("mm-"));
    assert_eq!(wire.account, 5, "用服务器上的账户 id");
    assert_eq!(wire.envelope_from, "me@gmail.com");
    assert_eq!(
        wire.recipients,
        vec![
            "boss@example.com".to_owned(),
            "secret@example.com".to_owned()
        ],
        "信封含密送"
    );
    let raw = String::from_utf8_lossy(&wire.raw);
    assert!(raw.contains("In-Reply-To: <orig-40@example.com>"), "{raw}");
    assert!(raw.contains("References: <root@example.com> <orig-40@example.com>"));
    assert!(!raw.contains("secret@example.com"), "密送不进邮件头");
    assert!(raw.contains("Content-Type: application/pdf"), "{raw}");
    assert!(raw.contains("Content-Disposition: attachment"), "{raw}");

    // 经服务器的不排 AppendSent；回复的原邮件排了已回复标记
    let kinds = pending_kinds(&service, account_id);
    assert!(!kinds.contains(&"AppendSent"), "{kinds:?}");
    assert_eq!(kinds, vec!["SetAnswered"]);
    assert!(
        service
            .message_detail(original)
            .unwrap()
            .unwrap()
            .item
            .answered
    );
    // 本地「已发送」记下了密送
    let detail = service
        .message_detail(sent.local_message_id.unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(detail.bcc[0].email, "secret@example.com");
}

#[test]
fn relay_send_failures_point_to_repair() {
    let dir = tempfile::tempdir().unwrap();
    let service = MailService::open(dir.path()).unwrap();
    let fake = FakeRelay::start("VPS");
    fake.add_account(5, "me@gmail.com");
    let (server_id, account_id) = pair_and_add(&service, &fake, 5);

    // 令牌被吊销：准备阶段不联网，照常存进草稿箱；发信时服务器拒绝，提示重新配对，草稿留着、不写本地「已发送」
    fake.lock().revoked = true;
    let prepared = service.prepare_send(&draft(&service, account_id, "a@example.com"));
    let draft_id = prepared.draft.unwrap().draft_id.unwrap();
    let outcome = service.send_draft(draft_id);
    assert!(outcome.sent.is_none());
    assert_eq!(outcome.repair_server_id, Some(server_id));
    assert!(outcome.error.unwrap().contains("重新配对"));
    assert!(fake.lock().sends.is_empty());
    assert!(service.load_draft(draft_id).is_ok(), "发送失败时草稿留着");

    // 本机没有令牌：准备阶段就拦下（不进撤销等待），什么也不存
    Vault::open(vault_path(dir.path()))
        .unwrap()
        .remove_server_token(server_id)
        .unwrap();
    let prepared = service.prepare_send(&draft(&service, account_id, "b@example.com"));
    assert!(prepared.draft.is_none());
    assert_eq!(prepared.repair_server_id, Some(server_id));
    assert!(prepared.error.unwrap().contains("重新配对"));
    // 草稿箱里重新发同样会被拦下
    let outcome = service.send_draft(draft_id);
    assert_eq!(outcome.repair_server_id, Some(server_id));
    let info = service.server_info(server_id).unwrap();
    assert_eq!(info.health, ServerHealthKind::NeedsRepair);
    assert_eq!(info.health_label, "需要重新配对");

    // 没有收件人：不是配对问题，发信前就拦下
    let mut empty = draft(&service, account_id, "");
    empty.bcc.clear();
    let outcome = prepare_and_send(&service, &empty);
    assert_eq!(outcome.repair_server_id, None);
    assert_eq!(outcome.error.as_deref(), Some("请至少填写一位收件人"));

    // 直连账户走 SMTP：连不上时报错，不碰服务器
    let direct = direct_account(&service, "me@qq.com");
    assert_eq!(SendRoute::of(&direct), SendRoute::Smtp);
    let outcome = prepare_and_send(&service, &draft(&service, direct.id, "a@example.com"));
    assert!(outcome.sent.is_none());
    assert_eq!(outcome.repair_server_id, None);
    assert!(pending_kinds(&service, direct.id).is_empty());
    assert!(fake.lock().sends.is_empty());
}

#[test]
fn relay_remote_images_load_through_server_proxy_only() {
    let dir = tempfile::tempdir().unwrap();
    let service = MailService::open(dir.path()).unwrap();
    let fake = FakeRelay::start("VPS");
    fake.add_account(5, "me@gmail.com");
    fake.lock()
        .images
        .insert("https://img.example/a.png?x=1&y=2".into(), PNG.to_vec());
    let (_, account_id) = pair_and_add(&service, &fake, 5);
    let html = r#"<p>你好</p><img src="https://img.example/a.png?x=1&amp;y=2"><img src="https://img.example/missing.png">"#;
    let id = seed_inbox(&service, account_id, 50, "带图片");
    service
        .store()
        .save_body(
            id,
            &MessageBody {
                text: None,
                html: Some(html.into()),
                attachments: Vec::new(),
            },
        )
        .unwrap();

    // 默认拦截
    let body = service.html_body(id, false, false).unwrap().unwrap();
    assert!(body.remote_via_server);
    assert!(!body.remote_allowed && !body.proxy_pending);
    assert_eq!(body.remote_images, 2);
    // 放行但还没经代理加载：先给出拦截着图片的正文
    let body = service.html_body(id, true, false).unwrap().unwrap();
    assert!(body.remote_allowed && body.proxy_pending);
    assert!(body.html.contains("img-src data: cid:;"));
    assert_eq!(fake.count("GET /v1/proxy/image"), 0);

    // 经代理加载：取到的内嵌成 data: URI，取不到的照样拦截，CSP 不放行远程地址
    let body = service.html_body(id, true, true).unwrap().unwrap();
    assert!(!body.proxy_pending);
    assert_eq!((body.remote_loaded, body.remote_failed), (1, 1));
    assert!(body.html.contains("img-src data: cid:;"));
    assert!(!body.html.contains("http: https:"));
    assert!(body.html.contains("src=\"data:image/png;base64,"));
    assert!(
        body.html
            .contains("src=\"https://img.example/missing.png\"")
    );
    assert_eq!(fake.count("GET /v1/proxy/image"), 2);
    // 再取一次：取到过的走缓存
    let body = service.html_body(id, true, true).unwrap().unwrap();
    assert_eq!(body.remote_loaded, 1);
    assert_eq!(fake.count("GET /v1/proxy/image"), 3);

    // 直连账户：放行后由 WebView 直接加载，不经服务器
    let direct = direct_account(&service, "me@qq.com");
    let direct_id = seed_inbox(&service, direct.id, 60, "直连");
    service
        .store()
        .save_body(
            direct_id,
            &MessageBody {
                text: None,
                html: Some(html.into()),
                attachments: Vec::new(),
            },
        )
        .unwrap();
    let body = service.html_body(direct_id, true, true).unwrap().unwrap();
    assert!(!body.remote_via_server && !body.proxy_pending);
    assert!(body.html.contains("img-src data: cid: http: https:;"));
    assert_eq!(fake.count("GET /v1/proxy/image"), 3);
}

fn new_mail_event(account_id: i64, folder_id: i64, ids: Vec<i64>) -> MailEvent {
    MailEvent {
        kind: MailEventKind::NewMail,
        account_id: Some(account_id),
        folder_id: Some(folder_id),
        message_id: None,
        message_ids: ids,
        status: None,
        error: None,
        added: 0,
        has_more: false,
    }
}

#[test]
fn sync_round_collects_new_mail_until_quiet() {
    let dir = tempfile::tempdir().unwrap();
    let service = Arc::new(MailService::open(dir.path()).unwrap());
    let account = direct_account(&service, "me@qq.com");
    let unread = seed_inbox(&service, account.id, 70, "新邮件");
    let read = seed_inbox(&service, account.id, 71, "已读的");
    service.store().queue_set_seen(read, true).unwrap();
    let inbox = service
        .message_detail(unread)
        .unwrap()
        .unwrap()
        .item
        .folder_id;

    let dispatcher = Arc::clone(&service);
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        dispatcher.hub().dispatch(new_mail_event(
            account.id,
            inbox,
            vec![unread, read, unread],
        ));
    });
    let started = Instant::now();
    let report = service.sync_round(
        RoundTiming {
            min_wait: Duration::from_millis(300),
            quiet: Duration::from_millis(300),
            timeout: Duration::from_secs(20),
        },
        true,
    );
    handle.join().unwrap();
    assert!(!report.timed_out, "账户连不上也算这一轮结束");
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(report.account_count, 1);
    assert_eq!(report.new_mail.len(), 1, "去重，已读的不通知");
    let notice = &report.new_mail[0];
    assert_eq!(notice.message_id, unread);
    assert_eq!(notice.subject, "新邮件");
    assert_eq!(notice.from_name.as_deref(), Some("张三"));
    assert_eq!(notice.from_email.as_deref(), Some("zhang@example.com"));
    assert_eq!(notice.account_label, "me");

    // 到时限：标记超时
    let report = service.sync_round(
        RoundTiming {
            min_wait: Duration::ZERO,
            quiet: Duration::from_secs(30),
            timeout: Duration::from_millis(300),
        },
        false,
    );
    assert!(report.timed_out);
}

#[test]
fn new_mail_notices_skip_other_folders() {
    let dir = tempfile::tempdir().unwrap();
    let service = MailService::open(dir.path()).unwrap();
    let account = direct_account(&service, "me@qq.com");
    let first = seed_inbox(&service, account.id, 80, "第一封");
    let second = seed_inbox(&service, account.id, 81, "第二封");
    let moved = seed_inbox(&service, account.id, 82, "移走的");
    let trash = service
        .store()
        .folders_of(account.id)
        .unwrap()
        .into_iter()
        .find(|f| f.role == FolderRole::Trash)
        .unwrap()
        .id;
    service.move_message(moved, trash).unwrap();
    let notices = service
        .new_mail_notices(&[first, moved, second, 999_999])
        .unwrap();
    // 按时间新的在前
    assert_eq!(
        notices.iter().map(|n| n.message_id).collect::<Vec<_>>(),
        vec![second, first]
    );
}

#[test]
fn engine_lock_rejects_a_second_engine_on_the_same_dir() {
    let dir = tempfile::tempdir().unwrap();
    let first = MailService::open(dir.path()).unwrap();
    let err = MailService::open(dir.path()).err().unwrap();
    assert!(err.contains("另一个同步引擎"), "{err}");
    drop(first);
    // 释放后可以再打开
    MailService::open(dir.path()).unwrap();
}
