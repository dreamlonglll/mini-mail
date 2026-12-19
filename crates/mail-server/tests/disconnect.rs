//! 客户端中途断开连接的回归测试（安全审查中危 4），以及卡在服务器上的发信占用并发名额（低危 8）。
//!
//! axum 0.8 / hyper 1 下，客户端断开后 handler 的 future 会被丢弃。发信、写操作做到一半被丢弃，会留下
//! 「处理中」的幂等占位却没发信，或者邮件发出了却没记结果、没进「已发送」、没触发回写。
//! 这里让请求卡在服务器上（mock SMTP 卡住不应答、同一 `op_id` 的占位还在），然后丢弃客户端连接，
//! 再放行：服务器应把流程做完，同一个幂等键重试拿到正确结果，邮件只发一次。

mod support;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mail_core::model::{AccountId, Address};
use mail_core::relay::proto::{
    AccountImportResponse, AccountList, AccountSyncStatus, IDEMPOTENCY_KEY_HEADER, Info,
    MessageLocator, Op, OpItem, OpStatus, OpsRequest, OpsResponse, Scope, SendRequest,
    SendResponse, endpoint,
};
use mail_core::relay::transport::{RelayError, RelayTransport};
use mail_core::smtp::{OutgoingMessage, build_mime_message};
use mail_server::api::{AppConfig, AppState, ConcurrencyCaps};
use mail_server::db::{IdempotencyState, ServerDb};
use mail_server::paths::ServerPaths;
use mail_server::{now_unix, secret};
use support::{MockImap, Relay, TIMEOUT, test_options, wait_until};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

// ---------------------------------------------------------------------------
// 可以卡住的 mock SMTP
// ---------------------------------------------------------------------------

/// mock SMTP 卡在哪一步，等测试放行。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gate {
    /// 连上后先不发欢迎语（还没开始投递）。
    Greeting,
    /// 收完正文、正文结束标记之后先不回 250（邮件已经交给服务商）。
    AfterData,
    /// 不卡。
    Open,
}

struct GatedSmtp {
    gate: Mutex<Gate>,
    release: Notify,
    /// 已建立的连接数。
    connections: AtomicUsize,
    /// 收完正文的投递（正文原文）。
    deliveries: Mutex<Vec<String>>,
}

impl GatedSmtp {
    fn new() -> Arc<GatedSmtp> {
        Arc::new(GatedSmtp {
            gate: Mutex::new(Gate::Greeting),
            release: Notify::new(),
            connections: AtomicUsize::new(0),
            deliveries: Mutex::new(Vec::new()),
        })
    }

    fn deliveries(&self) -> usize {
        self.deliveries.lock().unwrap().len()
    }
}

async fn spawn_gated_smtp(state: Arc<GatedSmtp>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                let _ = handle_smtp(stream, state).await;
            });
        }
    });
    port
}

async fn handle_smtp(stream: TcpStream, state: Arc<GatedSmtp>) -> std::io::Result<()> {
    let gate = *state.gate.lock().unwrap();
    state.connections.fetch_add(1, Ordering::SeqCst);
    if gate == Gate::Greeting {
        state.release.notified().await;
    }
    let mut reader = BufReader::new(stream);
    reader.get_mut().write_all(b"220 gated ready\r\n").await?;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let upper = line.trim().to_ascii_uppercase();
        let reply: &[u8] = if upper.starts_with("EHLO") {
            b"250-gated\r\n250 AUTH PLAIN LOGIN\r\n"
        } else if upper.starts_with("AUTH") {
            b"235 2.7.0 Auth OK\r\n"
        } else if upper == "DATA" {
            reader
                .get_mut()
                .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                .await?;
            let mut data = String::new();
            loop {
                let mut data_line = String::new();
                if reader.read_line(&mut data_line).await? == 0 || data_line == ".\r\n" {
                    break;
                }
                data.push_str(&data_line);
            }
            state.deliveries.lock().unwrap().push(data);
            if gate == Gate::AfterData {
                state.release.notified().await;
            }
            b"250 2.0.0 Queued\r\n"
        } else if upper == "QUIT" {
            reader.get_mut().write_all(b"221 Bye\r\n").await?;
            return Ok(());
        } else {
            b"250 OK\r\n"
        };
        reader.get_mut().write_all(reply).await?;
    }
}

// ---------------------------------------------------------------------------
// 工具
// ---------------------------------------------------------------------------

/// 发出一个 HTTP 请求但不读响应，返回连接；丢弃它就是客户端中途断开。
async fn start_request(
    addr: SocketAddr,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> TcpStream {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut head = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    stream.flush().await.unwrap();
    stream
}

/// 只发请求头、不发请求体的发信请求（`Content-Length` 照常声明），返回响应的状态码。
/// 5 秒内没有响应算失败：服务器在等请求体。
async fn send_without_body(addr: SocketAddr, auth: &str, key: &str, content_length: usize) -> u16 {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST {} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Content-Length: {content_length}\r\nAuthorization: {auth}\r\n{IDEMPOTENCY_KEY_HEADER}: {key}\r\n\r\n",
        endpoint::SEND
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut status_line))
        .await
        .expect("服务器应不等请求体就回复")
        .unwrap();
    status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("响应状态行不对：{status_line:?}"))
}

/// 等到账户进入 IDLE 监听（首次同步完成）。
async fn wait_listening(client: &RelayTransport, account: AccountId) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let list: AccountList = client
            .get_json(endpoint::ACCOUNTS, &[], TIMEOUT)
            .await
            .unwrap();
        if list
            .accounts
            .iter()
            .any(|a| a.id == account && a.sync == AccountSyncStatus::Listening)
        {
            return;
        }
        assert!(Instant::now() < deadline, "账户 {account} 迟迟没有进入监听");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// 一封带 Message-ID 的邮件。
fn mail_request(account: AccountId, round: usize) -> SendRequest {
    let receipt = build_mime_message(&OutgoingMessage {
        from: Address::new("爱丽丝", "alice@mock.local"),
        to: vec![Address::new("", "bob@example.com")],
        subject: format!("断开连接测试 {round}"),
        body_text: "客户端发完请求就断开了。\n".into(),
        ..OutgoingMessage::default()
    })
    .unwrap();
    SendRequest {
        account,
        envelope_from: "alice@mock.local".into(),
        recipients: vec!["bob@example.com".into()],
        raw: receipt.raw_rfc5322,
    }
}

/// 用同一个幂等键重发，直到服务器给出结果（处理中返回 409 时稍后再试）。
async fn retry_send(client: &RelayTransport, key: &str, request: &SendRequest) -> SendResponse {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let result = client
            .request_json::<_, SendResponse>(
                "POST",
                endpoint::SEND,
                &[],
                &[(IDEMPOTENCY_KEY_HEADER, key)],
                Some(request),
                TIMEOUT,
            )
            .await;
        match result {
            Ok(response) => return response,
            Err(RelayError::Server { status: 409, .. }) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(err) => panic!("用同一个键重发应拿到上次的结果，实际：{err:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

/// 回归（中危 4）：发信请求在 SMTP 投递开始前、或正文已交给服务商还没拿到 250 时，客户端断开连接。
/// 服务器照样把投递、记结果、记「已发送」、回写做完；同一个键重试拿到当时的结果（duplicate），
/// 邮件只发一次，并追加到 IMAP「已发送」。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn send_survives_client_disconnect_and_retry_gets_stored_result() {
    let mut options = test_options();
    options.smtp_timeout = Duration::from_secs(20);
    let relay = Relay::start(MockImap::new(1), options).await;
    let smtp = GatedSmtp::new();
    let smtp_port = spawn_gated_smtp(Arc::clone(&smtp)).await;

    let admin = relay.client(&[Scope::Admin, Scope::Read], None).await;
    let mut bundle = relay.bundle("alice@mock.local");
    bundle.accounts[0].smtp.port = smtp_port;
    let imported: AccountImportResponse = admin
        .post_json(endpoint::ADMIN_ACCOUNTS, &bundle, TIMEOUT)
        .await
        .unwrap();
    let account = imported.imported[0].account.id;
    let sender = relay.client(&[Scope::Read, Scope::Send], None).await;
    wait_listening(&sender, account).await;
    let auth = format!("Bearer {}", sender.token().unwrap());

    for (round, gate) in [(1, Gate::Greeting), (2, Gate::AfterData)] {
        *smtp.gate.lock().unwrap() = gate;
        let connections = smtp.connections.load(Ordering::SeqCst);
        let deliveries = smtp.deliveries();
        let key = format!("disconnect-{round}");
        let request = mail_request(account, round);
        let body = serde_json::to_vec(&request).unwrap();
        let stream = start_request(
            relay.addr,
            endpoint::SEND,
            &[("Authorization", &auth), (IDEMPOTENCY_KEY_HEADER, &key)],
            &body,
        )
        .await;

        // 等服务器把请求推进到卡住的地方，再断开客户端连接。
        let probe = Arc::clone(&smtp);
        let stuck = wait_until(Duration::from_secs(15), move || match gate {
            Gate::Greeting => probe.connections.load(Ordering::SeqCst) > connections,
            Gate::AfterData | Gate::Open => probe.deliveries() > deliveries,
        })
        .await;
        assert!(stuck, "第 {round} 轮：请求没有走到 SMTP 卡住的地方");
        drop(stream);
        // 让服务器发现连接已断开（handler 被丢弃），再放行 SMTP。
        tokio::time::sleep(Duration::from_millis(500)).await;
        smtp.release.notify_one();

        let response = retry_send(&sender, &key, &request).await;
        assert!(
            response.duplicate,
            "第 {round} 轮：应拿到断开前那次请求的结果"
        );
        assert_eq!(smtp.deliveries(), round, "第 {round} 轮：邮件只能发一次");
    }

    // 两封都记进了「已发送」并追加到 IMAP。
    let imap = Arc::clone(&relay.imap);
    assert!(
        wait_until(Duration::from_secs(15), move || {
            MockImap::uids_of(&imap, "Sent Messages").len() == 2
        })
        .await,
        "断开连接的发信也应追加到 IMAP「已发送」"
    );
    relay.shutdown().await;
}

/// 回归（中危 4）：写操作请求在服务器上等同一 `op_id` 的另一个请求时，客户端断开连接。
/// 占位放开后服务器照样执行、记结果并通知回写，IMAP 收到改动；同一个 `op_id` 重试返回 duplicate。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ops_survive_client_disconnect_and_still_write_back() {
    let relay = Relay::start(MockImap::new(1), test_options()).await;
    let admin = relay.client(&[Scope::Admin, Scope::Read], None).await;
    let account = relay.import_account(&admin, "alice@mock.local").await;
    let writer = relay.client(&[Scope::Read, Scope::Write], None).await;
    wait_listening(&writer, account).await;
    let info: Info = writer.get_json(endpoint::INFO, &[], TIMEOUT).await.unwrap();

    let op = Op::SetSeen {
        message: MessageLocator {
            account,
            folder: "INBOX".into(),
            uidvalidity: 1001,
            uid: 1,
        },
        seen: true,
    };
    let op_id = "disconnect-op-1";
    let request = OpsRequest {
        ops: vec![OpItem {
            op_id: op_id.into(),
            op: op.clone(),
        }],
    };

    // 同一个 op_id 的另一个请求还在处理（占位），这次请求会在服务器上等它。
    let key = format!("op:{op_id}");
    let hash = secret::sha256(&serde_json::to_vec(&op).unwrap());
    assert_eq!(
        relay
            .state
            .lock_db()
            .idempotency_begin(&info.device_id, &key, &hash, now_unix())
            .unwrap(),
        IdempotencyState::New
    );
    let auth = format!("Bearer {}", writer.token().unwrap());
    let stream = start_request(
        relay.addr,
        endpoint::OPS,
        &[("Authorization", &auth)],
        &serde_json::to_vec(&request).unwrap(),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    drop(stream);
    tokio::time::sleep(Duration::from_millis(400)).await;
    // 另一个请求放弃了：撤掉它的占位。
    relay
        .state
        .lock_db()
        .idempotency_abort(&info.device_id, &key)
        .unwrap();

    // 断开的请求照样做完：执行、记结果、通知回写，IMAP 收到 \Seen。
    let imap = Arc::clone(&relay.imap);
    assert!(
        wait_until(Duration::from_secs(15), move || {
            MockImap::flags_of(&imap, "INBOX", 1)
                .is_some_and(|flags| flags.iter().any(|f| f == r"\Seen"))
        })
        .await,
        "客户端断开后写操作没有执行或没有回写"
    );
    let again: OpsResponse = writer
        .post_json(endpoint::OPS, &request, TIMEOUT)
        .await
        .unwrap();
    assert_eq!(again.results[0].status, OpStatus::Duplicate);
    relay.shutdown().await;
}

/// 服务退出前（`stop_engine`）等不随请求取消的任务做完；任务 panic 也不会让计数卡住。
#[tokio::test]
async fn stop_waits_for_detached_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let state = AppState::new(
        AppConfig {
            paths: ServerPaths::new(dir.path()),
            server_name: "测试".into(),
            trust_forwarded: false,
        },
        ServerDb::open_in_memory().unwrap(),
    )
    .unwrap();

    let (finish, finished) = tokio::sync::oneshot::channel::<()>();
    let task = state.spawn_detached(async move {
        let _ = finished.await;
        7
    });
    assert!(!state.wait_detached_tasks(Duration::from_millis(100)).await);
    finish.send(()).unwrap();
    assert!(state.wait_detached_tasks(Duration::from_secs(5)).await);
    assert_eq!(task.await.unwrap(), 7);

    let panicked = state.spawn_detached(async { panic!("测试：故意让后台任务 panic") });
    assert!(panicked.await.is_err());
    assert!(state.wait_detached_tasks(Duration::from_secs(5)).await);
    // 没有在跑的任务时，停服务不用等。
    tokio::time::timeout(Duration::from_secs(5), state.stop_engine())
        .await
        .unwrap();
}

/// 回归（低危 8）：发信名额在读请求体之前就判断，并跟着发信任务走。
/// - 客户端断开后，发信任务没做完之前这台设备再发信仍是 429；
/// - 名额占满时请求体还没传（这里一个字节也不传）就立即回 429，服务器不收这份请求体；
/// - 全服务器的名额被别的设备占满时同样 429；任务做完后名额归还，可以照常发信。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn send_cap_is_checked_before_body_and_held_until_task_finishes() {
    let mut options = test_options();
    options.smtp_timeout = Duration::from_secs(20);
    options.send_caps = ConcurrencyCaps {
        per_device: 1,
        total: 2,
    };
    let relay = Relay::start(MockImap::new(1), options).await;
    let smtp = GatedSmtp::new();
    let smtp_port = spawn_gated_smtp(Arc::clone(&smtp)).await;

    let admin = relay.client(&[Scope::Admin, Scope::Read], None).await;
    let mut bundle = relay.bundle("alice@mock.local");
    bundle.accounts[0].smtp.port = smtp_port;
    let imported: AccountImportResponse = admin
        .post_json(endpoint::ADMIN_ACCOUNTS, &bundle, TIMEOUT)
        .await
        .unwrap();
    let account = imported.imported[0].account.id;
    let phone = relay.client(&[Scope::Read, Scope::Send], None).await;
    let laptop = relay.client(&[Scope::Read, Scope::Send], None).await;
    let tablet = relay.client(&[Scope::Read, Scope::Send], None).await;
    wait_listening(&phone, account).await;
    let phone_id = phone
        .get_json::<Info>(endpoint::INFO, &[], TIMEOUT)
        .await
        .unwrap()
        .device_id;
    let bearer = |client: &RelayTransport| format!("Bearer {}", client.token().unwrap());
    let limit = &relay.state.limits.send;

    // 手机发一封，卡在 SMTP 欢迎语之前；客户端随即断开。
    let request = mail_request(account, 1);
    let stream = start_request(
        relay.addr,
        endpoint::SEND,
        &[
            ("Authorization", &bearer(&phone)),
            (IDEMPOTENCY_KEY_HEADER, "cap-1"),
        ],
        &serde_json::to_vec(&request).unwrap(),
    )
    .await;
    let probe = Arc::clone(&smtp);
    assert!(
        wait_until(Duration::from_secs(15), move || {
            probe.connections.load(Ordering::SeqCst) == 1
        })
        .await,
        "发信没有走到 SMTP"
    );
    drop(stream);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        limit.in_use_by(&phone_id),
        1,
        "客户端断开后，发信任务仍占着名额"
    );

    // 手机再发：声明 50 MB 的请求体但一个字节也不传，服务器不等请求体就回 429。
    assert_eq!(
        send_without_body(relay.addr, &bearer(&phone), "cap-2", 50 * 1024 * 1024).await,
        429
    );

    // 笔记本发一封：占用全服务器的第 2 个名额，同样卡在 SMTP。
    let laptop_request = mail_request(account, 2);
    let laptop_stream = start_request(
        relay.addr,
        endpoint::SEND,
        &[
            ("Authorization", &bearer(&laptop)),
            (IDEMPOTENCY_KEY_HEADER, "cap-3"),
        ],
        &serde_json::to_vec(&laptop_request).unwrap(),
    )
    .await;
    let probe = Arc::clone(&smtp);
    assert!(
        wait_until(Duration::from_secs(15), move || {
            probe.connections.load(Ordering::SeqCst) == 2
        })
        .await,
        "笔记本的发信没有走到 SMTP"
    );
    // 平板：自己一封都没发，但全服务器满了。
    assert_eq!(
        send_without_body(relay.addr, &bearer(&tablet), "cap-4", 1024).await,
        429
    );

    // 放行 SMTP（之后的连接不再卡住）：两封都发出，名额归还。
    *smtp.gate.lock().unwrap() = Gate::Open;
    let probe = Arc::clone(&smtp);
    assert!(
        wait_until(Duration::from_secs(15), move || {
            probe.release.notify_waiters();
            probe.deliveries() == 2
        })
        .await,
        "放行后两封都应发出"
    );
    let state = relay.state.clone();
    assert!(
        wait_until(Duration::from_secs(15), move || state.limits.send.in_use()
            == 0)
        .await,
        "发信做完后应归还名额"
    );
    drop(laptop_stream);

    // 断开的那封：同一个键重试拿到当时的结果；名额空出后可以照常发新邮件。
    let replay = retry_send(&phone, "cap-1", &request).await;
    assert!(replay.duplicate);
    let fresh = retry_send(&phone, "cap-5", &mail_request(account, 3)).await;
    assert!(!fresh.duplicate);
    assert_eq!(smtp.deliveries(), 3, "每封只发一次");
    relay.shutdown().await;
}
