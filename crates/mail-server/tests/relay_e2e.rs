//! mail-server 全链路测试：mock IMAP / SMTP + 真实监听端口的 mail-server（含同步引擎），
//! 客户端用 mail-core 的 `RelayTransport` 与 proto 结构访问：
//! 1. 变更流跟上同步结果，长轮询在新邮件到达时被唤醒，新邮件原文被预取；
//! 2. 游标规则（reset）与设备账户白名单过滤（含事件）；
//! 3. 原始邮件下载：缓存命中、每账户复用一条 IMAP 连接、gzip、409 / 404 / 403；
//! 4. 回填（本地不够时从 IMAP 拉）与搜索（合并服务器端搜索结果）；
//! 5. 写操作：IMAP 收到 STORE / MOVE，`op_id` 幂等，回写失败事件带 `op_id`，文件夹操作；
//! 6. 发信：mock SMTP 收到、密送只在信封、同一幂等键不重发、「可能已发送」不再自动重发、追加到「已发送」；
//! 7. 管理接口导入 / 覆盖 / 删除账户，命令行方式直接写库后运行中的服务自动加载；
//! 8. 图片代理拒绝内网地址，正常转发图片。

mod support;

use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

use mail_core::model::{AccountId, Address};
use mail_core::relay::proto::{
    AccountBundle, AccountImportResponse, AccountList, AccountSyncStatus, ChangeBatch,
    FolderChange, IDEMPOTENCY_KEY_HEADER, Info, MessageLocator, OlderRequest, OlderResponse, Op,
    OpItem, OpStatus, OpsRequest, OpsResponse, RawMessageRequest, Scope, SearchRequest,
    SearchResponse, SendRequest, SendResponse, ServerEvent, endpoint,
};
use mail_core::relay::transport::{RelayError, RelayTransport};
use mail_core::smtp::{OutgoingMessage, build_mime_message};
use mail_core::store::Store;
use mail_core::vault::Vault;
use mail_server::account_admin;
use mail_server::engine::record_event;
use support::{
    Mirror, MockImap, MockMail, MockMailbox, PNG_BYTES, Relay, TIMEOUT, make_plain_mail, raw_http,
    spawn_mock_image_host, test_options, wait_until,
};

const MAX_RAW: usize = 32 * 1024 * 1024;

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
        assert!(
            Instant::now() < deadline,
            "账户 {account} 迟迟没有进入监听：{:?}",
            list.accounts
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn older(
    client: &RelayTransport,
    account: AccountId,
    folder: &str,
    before_uid: Option<u32>,
    limit: u32,
) -> Result<OlderResponse, RelayError> {
    client
        .post_json(
            endpoint::FOLDERS_OLDER,
            &OlderRequest {
                account,
                folder: folder.into(),
                before_uid,
                uidvalidity: None,
                limit,
            },
            TIMEOUT,
        )
        .await
}

fn uids(page: &OlderResponse) -> Vec<u32> {
    page.messages.iter().map(|m| m.uid).collect()
}

fn server_code(err: &RelayError) -> (u16, String) {
    match err {
        RelayError::Server { status, code, .. } => (*status, code.clone()),
        other => panic!("应是带错误码的服务器错误，实际：{other:?}"),
    }
}

/// 事件所属的账户。
fn event_account(event: &ServerEvent) -> Option<AccountId> {
    match event {
        ServerEvent::OperationFailed { account, .. }
        | ServerEvent::AccountState { account, .. } => Some(*account),
        ServerEvent::Unknown => None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn change_stream_follows_sync_and_long_poll_wakes_on_new_mail() {
    let imap = MockImap::new(3);
    let relay = Relay::start(Arc::clone(&imap), test_options()).await;
    let admin = relay.client(&[Scope::Admin, Scope::Read], None).await;
    let reader = relay.client(&[Scope::Read], None).await;

    // 首次同步：since = 0 → reset；还没有账户，文件夹为空，游标从日志头继续。
    let mut mirror = Mirror::default();
    let first = mirror.poll(&reader, 0).await;
    assert!(first.reset);
    assert!(first.folders.is_empty());
    assert!(first.next >= 1, "日志头至少为 1，客户端不会反复 reset");
    let info: Info = reader.get_json(endpoint::INFO, &[], TIMEOUT).await.unwrap();
    assert_eq!(first.epoch, info.server_epoch);

    let account = relay.import_account(&admin, "alice@mock.local").await;
    assert!(
        mirror
            .sync_until(&reader, Duration::from_secs(30), |m| m
                .folder_uids(account, "INBOX")
                .len()
                == 3)
            .await,
        "变更流应带来收件箱的 3 封信头，实际：{:?}",
        mirror.messages.keys().collect::<Vec<_>>()
    );
    let inbox = &mirror.folders[&(account, "INBOX".to_owned())];
    assert_eq!(inbox.uidvalidity, Some(1001));
    let first_mail = mirror.message(account, "INBOX", 1).unwrap();
    assert_eq!(first_mail.subject, "第 1 封");
    assert_eq!(first_mail.uidvalidity, 1001);
    assert!(!first_mail.seen);
    assert_eq!(mirror.resets, 1);
    wait_listening(&reader, account).await;

    // 等变更流安静下来，再挂一个长轮询。
    for _ in 0..30 {
        if mirror.poll(&reader, 1).await.is_empty() {
            break;
        }
    }
    let cursor = mirror.cursor.to_string();
    let poller = {
        let reader = reader.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let batch: ChangeBatch = reader
                .get_json(
                    endpoint::CHANGES,
                    &[("since", cursor.as_str()), ("wait", "30")],
                    TIMEOUT,
                )
                .await
                .unwrap();
            (batch, started.elapsed())
        })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!poller.is_finished(), "没有变更时长轮询应挂住");
    let new_uid = MockImap::inject_inbox_mail(&imap, "实时推送的新邮件", "新邮件正文");
    let (batch, elapsed) = tokio::time::timeout(Duration::from_secs(20), poller)
        .await
        .expect("新邮件到达后长轮询应被唤醒")
        .unwrap();
    assert!(elapsed < Duration::from_secs(25), "长轮询等了 {elapsed:?}");
    mirror.apply(batch);
    assert!(
        mirror
            .sync_until(&reader, Duration::from_secs(15), |m| m
                .message(account, "INBOX", new_uid)
                .is_some())
            .await
    );
    assert_eq!(
        mirror.message(account, "INBOX", new_uid).unwrap().subject,
        "实时推送的新邮件"
    );

    // 新邮件到达后，服务器在后台预取了原文。
    let raw = relay.state.clone();
    assert!(
        wait_until(Duration::from_secs(15), move || raw.raw.total_bytes() > 0).await,
        "新邮件原文应被预取进缓存"
    );

    relay.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reset_rules_and_account_whitelist_filtering() {
    let imap = MockImap::new(2);
    let relay = Relay::start(imap, test_options()).await;
    let admin = relay.client(&[Scope::Admin, Scope::Read], None).await;
    // 新库里先后导入的两个账户 id 依次为 1、2；先配对、后导入账户是允许的。
    let everyone = relay.client(&[Scope::Read], None).await;
    let only_bob = relay.client(&[Scope::Read], Some(vec![2])).await;
    let mut all = Mirror::default();
    let mut bob_view = Mirror::default();
    let start = all.poll(&everyone, 0).await;
    bob_view.poll(&only_bob, 0).await;

    let alice = relay.import_account(&admin, "alice@mock.local").await;
    let bob = relay.import_account(&admin, "bob@mock.local").await;
    assert_eq!((alice, bob), (1, 2));

    assert!(
        all.sync_until(&everyone, Duration::from_secs(30), |m| {
            m.folder_uids(alice, "INBOX").len() == 2 && m.folder_uids(bob, "INBOX").len() == 2
        })
        .await
    );
    assert!(
        bob_view
            .sync_until(&only_bob, Duration::from_secs(30), |m| m
                .folder_uids(bob, "INBOX")
                .len()
                == 2)
            .await
    );
    // 受限设备只看得到自己的账户。
    bob_view.poll(&only_bob, 1).await;
    assert!(bob_view.folders.keys().all(|(account, _)| *account == bob));
    assert!(
        bob_view
            .messages
            .keys()
            .all(|(account, _, _)| *account == bob)
    );
    let accounts: AccountList = only_bob
        .get_json(endpoint::ACCOUNTS, &[], TIMEOUT)
        .await
        .unwrap();
    assert_eq!(
        accounts.accounts.iter().map(|a| a.id).collect::<Vec<_>>(),
        vec![bob]
    );

    // 事件同样按账户过滤，并且之后才轮询的设备也能收到（保留在日志里）。
    relay
        .state
        .with_mail_blocking(move |store| {
            record_event(
                store,
                alice,
                &ServerEvent::OperationFailed {
                    account: alice,
                    op_id: Some("alice:1".into()),
                    folder: Some("INBOX".into()),
                    message: "测试事件".into(),
                },
            )
        })
        .await
        .unwrap();
    relay.state.hub.notify_changed();
    assert!(
        all.sync_until(&everyone, Duration::from_secs(10), |m| m.events.iter().any(
            |e| matches!(
                e,
                ServerEvent::OperationFailed { op_id: Some(id), .. } if id == "alice:1"
            )
        ))
        .await
    );
    bob_view.poll(&only_bob, 1).await;
    assert!(
        bob_view
            .events
            .iter()
            .all(|e| event_account(e) == Some(bob)),
        "{:?}",
        bob_view.events
    );

    // reset 规则：since = 0、游标超过日志头、epoch 不一致都返回 reset，并带完整文件夹快照。
    let reset_for = |since: String, epoch: Option<&str>| {
        let client = only_bob.clone();
        let epoch = epoch.map(str::to_owned);
        async move {
            let mut query = vec![("since", since.clone()), ("wait", "0".to_owned())];
            if let Some(epoch) = epoch {
                query.push(("epoch", epoch));
            }
            let pairs: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
            client
                .get_json::<ChangeBatch>(endpoint::CHANGES, &pairs, TIMEOUT)
                .await
                .unwrap()
        }
    };
    let zero = reset_for("0".into(), None).await;
    assert!(zero.reset);
    assert!(!zero.folders.is_empty());
    assert!(zero.messages.is_empty() && zero.events.is_empty());
    assert!(zero.folders.iter().all(|f| match f {
        FolderChange::Upsert(s) => s.account == bob,
        FolderChange::Delete(_) => false,
    }));
    assert!(reset_for("999999999".into(), None).await.reset);
    let current = bob_view.cursor.to_string();
    assert!(
        reset_for(current.clone(), Some("另一台服务器的epoch"))
            .await
            .reset
    );
    let epoch = bob_view.epoch.clone().unwrap();
    assert!(!reset_for(current.clone(), Some(&epoch)).await.reset);

    // 游标早于日志保留下限（日志被裁剪）：reset；处在日志头的游标不受影响。
    relay
        .state
        .with_mail_blocking(|store| store.prune_change_log(i64::MAX, 0))
        .await
        .unwrap();
    assert!(reset_for(start.next.to_string(), None).await.reset);
    let head = reset_for("0".into(), None).await.next;
    assert!(!reset_for(head.to_string(), None).await.reset);

    relay.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn raw_download_caches_and_reuses_one_imap_connection() {
    let imap = MockImap::new(3);
    let big_body = "这是一封很长的邮件。".repeat(400);
    MockImap::set_raw(
        &imap,
        "INBOX",
        3,
        make_plain_mail(
            "big@mock.local",
            "Big <big@example.com>",
            "大邮件",
            &big_body,
        ),
    );
    let mut options = test_options();
    options.prefetch_max_bytes = 0;
    let relay = Relay::start(Arc::clone(&imap), options).await;
    let admin = relay.client(&[Scope::Admin, Scope::Read], None).await;
    let account = relay.import_account(&admin, "alice@mock.local").await;
    let reader = relay.client(&[Scope::Read], None).await;
    wait_listening(&reader, account).await;
    // 后台每 200ms 核对一次账户与凭据文件，发现这次导入改了凭据文件后会丢掉下载原文的连接。
    // 先手动核对一次，把导入算进基线，免得负载高时那次核对落在下面两次下载之间、让连接数对不上。
    mail_server::engine::scan_accounts(&relay.state).await;
    let page = older(&reader, account, "INBOX", None, 50).await.unwrap();
    assert_eq!(uids(&page), vec![3, 2, 1]);

    let locator = |uid: u32, uidvalidity: u32| RawMessageRequest {
        message: MessageLocator {
            account,
            folder: "INBOX".into(),
            uidvalidity,
            uid,
        },
    };
    let fetch = |uid: u32| {
        let client = reader.clone();
        let request = locator(uid, 1001);
        async move {
            client
                .post_json_for_bytes(endpoint::MESSAGES_RAW, &request, TIMEOUT, MAX_RAW)
                .await
        }
    };

    let logins = MockImap::logins(&imap);
    assert_eq!(fetch(1).await.unwrap(), MockImap::raw_of(&imap, "INBOX", 1));
    assert_eq!(
        MockImap::logins(&imap),
        logins + 1,
        "第一次下载新建一条连接"
    );
    assert_eq!(fetch(2).await.unwrap(), MockImap::raw_of(&imap, "INBOX", 2));
    assert_eq!(MockImap::logins(&imap), logins + 1, "同一账户复用这条连接");
    assert_eq!(relay.state.imap.open_connections().await, 1);

    // 再次下载：命中缓存，不再向 IMAP 拉取。
    let fetched_before = MockImap::count_commands(&imap, "UID FETCH 1 (UID FLAGS BODY.PEEK[])");
    assert_eq!(fetch(1).await.unwrap(), MockImap::raw_of(&imap, "INBOX", 1));
    assert_eq!(
        MockImap::count_commands(&imap, "UID FETCH 1 (UID FLAGS BODY.PEEK[])"),
        fetched_before
    );

    // 客户端声明 gzip 时压缩，内容不变。
    let body = serde_json::to_string(&locator(3, 1001)).unwrap();
    let auth = format!("Bearer {}", reader.token().unwrap());
    let response = raw_http(
        relay.addr,
        "POST",
        endpoint::MESSAGES_RAW,
        &[("Authorization", &auth), ("Accept-Encoding", "gzip")],
        Some(&body),
    )
    .await;
    assert_eq!(response.status, 200);
    assert_eq!(response.header("content-type"), Some("message/rfc822"));
    assert_eq!(response.header("content-encoding"), Some("gzip"));
    let mut decoded = Vec::new();
    flate2::read::GzDecoder::new(&response.body[..])
        .read_to_end(&mut decoded)
        .unwrap();
    let raw3 = MockImap::raw_of(&imap, "INBOX", 3);
    assert_eq!(decoded, raw3);
    assert!(response.body.len() < raw3.len());
    // 不声明 gzip（客户端传输层固定 identity）时原样返回。
    assert_eq!(fetch(3).await.unwrap(), raw3);

    // UIDVALIDITY 不对：409；邮件不存在：404；无权访问的账户：403。
    let stale = reader
        .post_json_for_bytes(endpoint::MESSAGES_RAW, &locator(1, 999), TIMEOUT, MAX_RAW)
        .await
        .unwrap_err();
    assert_eq!(server_code(&stale), (409, "uidvalidity_changed".into()));
    let missing = fetch(99).await.unwrap_err();
    assert_eq!(missing, RelayError::NotFound);
    let stranger = relay.client(&[Scope::Read], Some(vec![account + 1])).await;
    let forbidden = stranger
        .post_json_for_bytes(endpoint::MESSAGES_RAW, &locator(1, 1001), TIMEOUT, MAX_RAW)
        .await
        .unwrap_err();
    assert_eq!(forbidden, RelayError::Forbidden);

    relay.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn older_pages_fill_from_imap_and_search_merges_remote_hits() {
    let imap = MockImap::new(12);
    {
        let mut guard = imap.lock().unwrap();
        guard.mailboxes.insert(
            "归档".into(),
            MockMailbox {
                uidvalidity: 1005,
                next_uid: 4,
                flags: vec![r"\HasNoChildren".into()],
                mails: (1..=3)
                    .map(|uid| MockMail {
                        uid,
                        flags: vec![r"\Seen".into()],
                        raw: make_plain_mail(
                            &format!("ar{uid}@mock.local"),
                            "Bill <bill@example.com>",
                            &format!("归档 {uid}"),
                            &format!("invoice2026 第 {uid} 张"),
                        ),
                    })
                    .collect(),
            },
        );
    }
    let mut options = test_options();
    options.sync.initial_fetch_limit = 5;
    let relay = Relay::start(Arc::clone(&imap), options).await;
    let admin = relay.client(&[Scope::Admin, Scope::Read], None).await;
    let account = relay.import_account(&admin, "alice@mock.local").await;
    let reader = relay.client(&[Scope::Read], None).await;
    wait_listening(&reader, account).await;

    // 首次同步只拉了最新 5 封（8..=12）。第一页从本地返回。
    let first = older(&reader, account, "INBOX", None, 4).await.unwrap();
    assert_eq!(first.uidvalidity, 1001);
    assert_eq!(uids(&first), vec![12, 11, 10, 9]);
    assert!(first.has_more);
    // 本地只剩 8，其余从 IMAP 回填。
    let second = older(&reader, account, "INBOX", Some(9), 4).await.unwrap();
    assert_eq!(uids(&second), vec![8, 7, 6, 5]);
    assert!(second.has_more);
    let third = older(&reader, account, "INBOX", Some(5), 10).await.unwrap();
    assert_eq!(uids(&third), vec![4, 3, 2, 1]);
    assert!(!third.has_more);
    let end = older(&reader, account, "INBOX", Some(1), 10).await.unwrap();
    assert!(end.messages.is_empty() && !end.has_more);
    assert!(MockImap::count_commands(&imap, "UID SEARCH UID 1:") >= 1);

    // 首次同步进行到一半（引擎已记下 UIDVALIDITY、还没写进信头）时来取最新一页：
    // 不能答成「空文件夹、没有更多」，要等同步完再回答。
    relay
        .state
        .with_mail_blocking(move |s| {
            let folder = s
                .folder_by_path(account, "归档")?
                .expect("文件夹列表应已同步");
            s.update_folder_sync_state(folder.id, Some(1005), Some(4))?;
            Ok(())
        })
        .await
        .unwrap();
    let half = older(&reader, account, "归档", None, 10).await.unwrap();
    assert_eq!(half.uidvalidity, 1005);
    assert_eq!(uids(&half), vec![3, 2, 1]);
    assert!(!half.has_more);

    // 从没同步过的文件夹：先同步再返回。
    let project = older(&reader, account, "工作/项目A", None, 10)
        .await
        .unwrap();
    assert_eq!(project.uidvalidity, 1004);
    assert_eq!(uids(&project), vec![2, 1]);
    assert!(!project.has_more);

    // UIDVALIDITY 对不上：409；文件夹不存在：404。
    let stale = reader
        .post_json::<_, OlderResponse>(
            endpoint::FOLDERS_OLDER,
            &OlderRequest {
                account,
                folder: "INBOX".into(),
                before_uid: Some(5),
                uidvalidity: Some(999),
                limit: 10,
            },
            TIMEOUT,
        )
        .await
        .unwrap_err();
    assert_eq!(server_code(&stale), (409, "uidvalidity_changed".into()));
    assert_eq!(
        older(&reader, account, "不存在", None, 10)
            .await
            .unwrap_err(),
        RelayError::NotFound
    );

    // 搜索：本地没有正文，靠服务器端搜索命中；已在本地的命中也合并进来。
    let search = |folder: &str, query: &str| {
        let client = reader.clone();
        let request = SearchRequest {
            account,
            folder: folder.into(),
            query: query.into(),
            limit: None,
        };
        async move {
            client
                .post_json::<_, SearchResponse>(endpoint::SEARCH, &request, TIMEOUT)
                .await
        }
    };
    let archived = search("归档", "invoice2026").await.unwrap();
    assert_eq!(
        archived.messages.iter().map(|m| m.uid).collect::<Vec<_>>(),
        vec![3, 2, 1]
    );
    assert!(archived.messages.iter().all(|m| m.uidvalidity == 1005));
    assert!(!archived.truncated);
    let inbox_hit = search("INBOX", "keyword7").await.unwrap();
    assert_eq!(
        inbox_hit.messages.iter().map(|m| m.uid).collect::<Vec<_>>(),
        vec![7]
    );
    // 命中数超过上限时只返回最新的几封，并标记截断。
    let limited = reader
        .post_json::<_, SearchResponse>(
            endpoint::SEARCH,
            &SearchRequest {
                account,
                folder: "归档".into(),
                query: "invoice2026".into(),
                limit: Some(2),
            },
            TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(limited.messages.len(), 2);
    assert!(limited.truncated);
    let empty = search("INBOX", "  ").await.unwrap_err();
    assert_eq!(server_code(&empty).0, 400);

    relay.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ops_write_back_to_imap_idempotently_and_failures_carry_op_id() {
    let imap = MockImap::new(6);
    let relay = Relay::start(Arc::clone(&imap), test_options()).await;
    let admin = relay.client(&[Scope::Admin, Scope::Read], None).await;
    let writer = relay.client(&[Scope::Read, Scope::Write], None).await;
    let mut mirror = Mirror::default();
    mirror.poll(&writer, 0).await;
    let account = relay.import_account(&admin, "alice@mock.local").await;
    assert!(
        mirror
            .sync_until(&writer, Duration::from_secs(30), |m| {
                m.folder_uids(account, "INBOX").len() == 6
                    && m.folders
                        .contains_key(&(account, "Deleted Messages".to_owned()))
            })
            .await
    );
    wait_listening(&writer, account).await;

    let loc = |uid: u32| MessageLocator {
        account,
        folder: "INBOX".into(),
        uidvalidity: 1001,
        uid,
    };
    let item = |op_id: &str, op: Op| OpItem {
        op_id: op_id.into(),
        op,
    };
    let submit = |ops: Vec<OpItem>| {
        let client = writer.clone();
        async move {
            client
                .post_json::<_, OpsResponse>(endpoint::OPS, &OpsRequest { ops }, TIMEOUT)
                .await
                .unwrap()
        }
    };

    let response = submit(vec![
        item(
            "d:1",
            Op::SetSeen {
                message: loc(1),
                seen: true,
            },
        ),
        item(
            "d:2",
            Op::SetFlagged {
                message: loc(2),
                flagged: true,
            },
        ),
        item(
            "d:3",
            Op::Move {
                message: loc(3),
                to_folder: "工作/项目A".into(),
            },
        ),
        item("d:4", Op::Delete { message: loc(4) }),
        item(
            "d:5",
            Op::SetSeen {
                message: loc(99),
                seen: true,
            },
        ),
        item(
            "d:6",
            Op::SetSeen {
                message: MessageLocator {
                    uidvalidity: 7,
                    ..loc(5)
                },
                seen: true,
            },
        ),
        item(
            "d:7",
            Op::Move {
                message: loc(5),
                to_folder: "不存在".into(),
            },
        ),
    ])
    .await;
    let statuses: Vec<(OpStatus, Option<String>)> = response
        .results
        .iter()
        .map(|r| (r.status, r.error.as_ref().map(|e| e.code.clone())))
        .collect();
    assert_eq!(
        statuses,
        vec![
            (OpStatus::Accepted, None),
            (OpStatus::Accepted, None),
            (OpStatus::Accepted, None),
            (OpStatus::Accepted, None),
            (OpStatus::Rejected, Some("not_found".into())),
            (OpStatus::Rejected, Some("uidvalidity_changed".into())),
            (OpStatus::Rejected, Some("not_found".into())),
        ]
    );
    assert_eq!(response.results[0].op_id, "d:1");

    // 同步引擎把它们回写到 IMAP：STORE 改标记，MOVE 移动（删除 = 移进「已删除」）。
    let mock = Arc::clone(&imap);
    assert!(
        wait_until(Duration::from_secs(20), move || {
            let seen = MockImap::flags_of(&mock, "INBOX", 1)
                .is_some_and(|f| f.iter().any(|x| x == r"\Seen"));
            let flagged = MockImap::flags_of(&mock, "INBOX", 2)
                .is_some_and(|f| f.iter().any(|x| x == r"\Flagged"));
            let inbox = MockImap::uids_of(&mock, "INBOX");
            seen && flagged
                && !inbox.contains(&3)
                && !inbox.contains(&4)
                && MockImap::uids_of(&mock, "工作/项目A").len() == 3
                && MockImap::uids_of(&mock, "Deleted Messages").len() == 1
        })
        .await,
        "IMAP 应收到全部回写，命令：{:?}",
        imap.lock().unwrap().commands
    );
    assert!(MockImap::count_commands(&imap, "UID STORE") >= 2);
    assert!(MockImap::count_commands(&imap, "UID MOVE") >= 2);

    // 变更流带回正确状态；移进服务器还没同步过的文件夹的邮件也带着新位置下发
    // （COPYUID 给的 UID 与那个文件夹的 UIDVALIDITY），客户端靠它升级本地占位行。
    assert!(
        mirror
            .sync_until(&writer, Duration::from_secs(15), |m| {
                m.message(account, "INBOX", 1).is_some_and(|s| s.seen)
                    && m.message(account, "INBOX", 2).is_some_and(|s| s.flagged)
                    && m.message(account, "INBOX", 3).is_none()
                    && m.message(account, "INBOX", 4).is_none()
                    && m.message(account, "工作/项目A", 3).is_some_and(|s| {
                        s.uidvalidity == 1004 && s.message_id.as_deref() == Some("in3@mock.local")
                    })
                    && m.message(account, "Deleted Messages", 1).is_some_and(|s| {
                        s.uidvalidity == 1003 && s.message_id.as_deref() == Some("in4@mock.local")
                    })
            })
            .await,
        "变更流：{:?}",
        mirror.messages.keys().collect::<Vec<_>>()
    );
    // 服务器还没同步过「工作/项目A」，按邮件自己的位置照样能下载原文、再操作（不是 uidvalidity_changed）。
    let moved = MessageLocator {
        account,
        folder: "工作/项目A".into(),
        uidvalidity: 1004,
        uid: 3,
    };
    let raw = writer
        .post_json_for_bytes(
            endpoint::MESSAGES_RAW,
            &RawMessageRequest {
                message: moved.clone(),
            },
            TIMEOUT,
            MAX_RAW,
        )
        .await
        .unwrap();
    assert_eq!(raw, MockImap::raw_of(&imap, "工作/项目A", 3));
    let stale = writer
        .post_json_for_bytes(
            endpoint::MESSAGES_RAW,
            &RawMessageRequest {
                message: MessageLocator {
                    uidvalidity: 2,
                    ..moved.clone()
                },
            },
            TIMEOUT,
            MAX_RAW,
        )
        .await
        .unwrap_err();
    assert_eq!(server_code(&stale), (409, "uidvalidity_changed".into()));
    let flagged_moved = submit(vec![item(
        "d:moved-flag",
        Op::SetFlagged {
            message: moved.clone(),
            flagged: true,
        },
    )])
    .await;
    assert_eq!(
        flagged_moved.results[0].status,
        OpStatus::Accepted,
        "{:?}",
        flagged_moved.results[0].error
    );
    let purge = submit(vec![item(
        "d:purge",
        Op::Delete {
            message: MessageLocator {
                account,
                folder: "Deleted Messages".into(),
                uidvalidity: 1003,
                uid: 1,
            },
        },
    )])
    .await;
    assert_eq!(
        purge.results[0].status,
        OpStatus::Accepted,
        "{:?}",
        purge.results[0].error
    );
    let mock = Arc::clone(&imap);
    assert!(
        wait_until(Duration::from_secs(15), move || {
            MockImap::flags_of(&mock, "工作/项目A", 3)
                .is_some_and(|f| f.iter().any(|x| x == r"\Flagged"))
                && MockImap::uids_of(&mock, "Deleted Messages").is_empty()
        })
        .await,
        "命令：{:?}",
        imap.lock().unwrap().commands
    );
    assert!(
        mirror
            .sync_until(&writer, Duration::from_secs(15), |m| {
                m.message(account, "工作/项目A", 3)
                    .is_some_and(|s| s.flagged)
                    && m.message(account, "Deleted Messages", 1).is_none()
            })
            .await
    );

    // 幂等：同一 op_id 重发返回 duplicate；同一 op_id 换了内容拒绝。
    let stores_before = MockImap::count_commands(&imap, "UID STORE");
    let again = submit(vec![item(
        "d:1",
        Op::SetSeen {
            message: loc(1),
            seen: true,
        },
    )])
    .await;
    assert_eq!(again.results[0].status, OpStatus::Duplicate);
    let conflict = submit(vec![item(
        "d:1",
        Op::SetSeen {
            message: loc(1),
            seen: false,
        },
    )])
    .await;
    assert_eq!(conflict.results[0].status, OpStatus::Rejected);
    assert_eq!(conflict.results[0].error.as_ref().unwrap().code, "conflict");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(MockImap::count_commands(&imap, "UID STORE"), stores_before);

    // 无权访问的账户：拒绝。
    let stranger = relay
        .client(&[Scope::Read, Scope::Write], Some(vec![account + 1]))
        .await;
    let denied: OpsResponse = stranger
        .post_json(
            endpoint::OPS,
            &OpsRequest {
                ops: vec![item(
                    "s:1",
                    Op::SetSeen {
                        message: loc(5),
                        seen: true,
                    },
                )],
            },
            TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(denied.results[0].error.as_ref().unwrap().code, "forbidden");

    // IMAP 拒绝回写：服务器回滚，变更流带回原状态和带 op_id 的 operation_failed。
    imap.lock().unwrap().reject_store_once = Some("[CANNOT] 只读邮箱".into());
    let accepted = submit(vec![item(
        "d:fail",
        Op::SetFlagged {
            message: loc(6),
            flagged: true,
        },
    )])
    .await;
    assert_eq!(accepted.results[0].status, OpStatus::Accepted);
    assert!(
        mirror
            .sync_until(&writer, Duration::from_secs(20), |m| m.events.iter().any(
                |e| matches!(
                    e,
                    ServerEvent::OperationFailed { op_id: Some(id), folder: Some(folder), .. }
                        if id == "d:fail" && folder == "INBOX"
                )
            ))
            .await,
        "应收到带 op_id 的回写失败事件：{:?}",
        mirror.events
    );
    assert!(
        mirror
            .sync_until(&writer, Duration::from_secs(10), |m| m
                .message(account, "INBOX", 6)
                .is_some_and(|s| !s.flagged))
            .await
    );

    // IMAP 拒绝移动：邮件回到原文件夹，事件带原样的 op_id（不透明字符串，带 `.v2` 后缀也不改写）。
    imap.lock().unwrap().reject_move_once = Some("[CANNOT] 不允许移动".into());
    let moved = submit(vec![item(
        "d:mv.v2",
        Op::Move {
            message: loc(5),
            to_folder: "工作/项目A".into(),
        },
    )])
    .await;
    assert_eq!(moved.results[0].op_id, "d:mv.v2");
    assert_eq!(moved.results[0].status, OpStatus::Accepted);
    assert!(
        mirror
            .sync_until(&writer, Duration::from_secs(20), |m| m.events.iter().any(
                |e| matches!(
                    e,
                    ServerEvent::OperationFailed { op_id: Some(id), .. } if id == "d:mv.v2"
                )
            ))
            .await,
        "移动失败的事件应带 op_id：{:?}",
        mirror.events
    );
    assert!(
        mirror
            .sync_until(&writer, Duration::from_secs(10), |m| m
                .message(account, "INBOX", 5)
                .is_some())
            .await
    );
    assert!(MockImap::uids_of(&imap, "INBOX").contains(&5));

    // 同一批里先新建文件夹、再把邮件移进去（客户端提交文件夹操作时排在邮件操作前面）。
    let batch = submit(vec![
        item(
            "d:mk2",
            Op::CreateFolder {
                account,
                path: "收纳".into(),
            },
        ),
        item(
            "d:mv2",
            Op::Move {
                message: loc(2),
                to_folder: "收纳".into(),
            },
        ),
    ])
    .await;
    assert!(
        batch.results.iter().all(|r| r.status == OpStatus::Accepted),
        "{:?}",
        batch.results
    );
    let mock = Arc::clone(&imap);
    assert!(
        wait_until(Duration::from_secs(15), move || {
            MockImap::uids_of(&mock, "收纳").len() == 1
                && !MockImap::uids_of(&mock, "INBOX").contains(&2)
        })
        .await,
        "命令：{:?}",
        imap.lock().unwrap().commands
    );

    // 文件夹操作：新建成功；IMAP 拒绝新建时事件也带 op_id；系统文件夹不能改名。
    let folder_ops = submit(vec![
        item(
            "d:mk",
            Op::CreateFolder {
                account,
                path: "新文件夹".into(),
            },
        ),
        item(
            "d:inbox",
            Op::RenameFolder {
                account,
                old_path: "INBOX".into(),
                new_path: "收件".into(),
            },
        ),
    ])
    .await;
    assert_eq!(folder_ops.results[0].status, OpStatus::Accepted);
    assert_eq!(
        folder_ops.results[1].error.as_ref().unwrap().code,
        "bad_request"
    );
    let mock = Arc::clone(&imap);
    assert!(
        wait_until(Duration::from_secs(15), move || mock
            .lock()
            .unwrap()
            .mailboxes
            .contains_key("新文件夹"))
        .await
    );
    imap.lock().unwrap().reject_create_once = Some("[ALREADYEXISTS] 不允许".into());
    let bad = submit(vec![item(
        "d:bad",
        Op::CreateFolder {
            account,
            path: "坏文件夹".into(),
        },
    )])
    .await;
    assert_eq!(bad.results[0].status, OpStatus::Accepted);
    assert!(
        mirror
            .sync_until(&writer, Duration::from_secs(20), |m| m.events.iter().any(
                |e| matches!(
                    e,
                    ServerEvent::OperationFailed { op_id: Some(id), .. } if id == "d:bad"
                )
            ))
            .await,
        "{:?}",
        mirror.events
    );
    assert!(
        mirror
            .sync_until(&writer, Duration::from_secs(10), |m| {
                m.folders.contains_key(&(account, "新文件夹".to_owned()))
                    && !m.folders.contains_key(&(account, "坏文件夹".to_owned()))
            })
            .await
    );

    relay.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn send_delivers_once_per_key_and_appends_to_sent() {
    let imap = MockImap::new(1);
    let mut options = test_options();
    options.smtp_timeout = Duration::from_secs(2);
    let relay = Relay::start(Arc::clone(&imap), options).await;
    let admin = relay.client(&[Scope::Admin, Scope::Read], None).await;
    let account = relay.import_account(&admin, "alice@mock.local").await;
    let sender = relay.client(&[Scope::Read, Scope::Send], None).await;
    wait_listening(&sender, account).await;

    let outgoing = OutgoingMessage {
        from: Address::new("爱丽丝", "alice@mock.local"),
        to: vec![Address::new("", "bob@example.com")],
        bcc: vec![Address::new("", "secret@example.com")],
        subject: "中转发信测试".into(),
        body_text: "你好，这是经中转服务发出的邮件。\n".into(),
        ..OutgoingMessage::default()
    };
    let receipt = build_mime_message(&outgoing).unwrap();
    let request = SendRequest {
        account,
        envelope_from: "alice@mock.local".into(),
        recipients: vec!["bob@example.com".into(), "secret@example.com".into()],
        raw: receipt.raw_rfc5322.clone(),
    };
    let send = |key: Option<&str>, request: &SendRequest| {
        let client = sender.clone();
        let request = request.clone();
        let key = key.map(str::to_owned);
        async move {
            let headers: Vec<(&str, &str)> = key
                .as_deref()
                .map(|k| vec![(IDEMPOTENCY_KEY_HEADER, k)])
                .unwrap_or_default();
            client
                .request_json::<_, SendResponse>(
                    "POST",
                    endpoint::SEND,
                    &[],
                    &headers,
                    Some(&request),
                    TIMEOUT,
                )
                .await
        }
    };

    let first = send(Some("key-1"), &request).await.unwrap();
    assert!(!first.duplicate);
    {
        let smtp = relay.smtp.lock().unwrap();
        assert_eq!(smtp.deliveries.len(), 1);
        let delivery = &smtp.deliveries[0];
        assert_eq!(delivery.mail_from, "<alice@mock.local>");
        assert_eq!(
            delivery.rcpt_to,
            vec!["<bob@example.com>", "<secret@example.com>"]
        );
        assert!(
            !delivery.data.contains("secret@example.com"),
            "密送不能出现在正文里"
        );
        assert!(delivery.data.contains(&receipt.message_id));
    }

    // 同一个键：不重发，返回当时的结果。
    let again = send(Some("key-1"), &request).await.unwrap();
    assert!(again.duplicate);
    assert_eq!(again.sent_at, first.sent_at);
    assert_eq!(relay.smtp.lock().unwrap().deliveries.len(), 1);
    // 同一个键换了邮件：409；缺少键：400。
    let mut other = request.clone();
    other.recipients = vec!["carol@example.com".into()];
    let conflict = send(Some("key-1"), &other).await.unwrap_err();
    assert_eq!(server_code(&conflict), (409, "conflict".into()));
    let missing = send(None, &request).await.unwrap_err();
    assert_eq!(server_code(&missing).0, 400);

    // 服务器把发出的邮件追加到 IMAP「已发送」（127.0.0.1 不是会自动保存的服务商）。
    let mock = Arc::clone(&imap);
    assert!(
        wait_until(Duration::from_secs(15), move || {
            MockImap::uids_of(&mock, "Sent Messages").len() == 1
        })
        .await
    );
    assert_eq!(imap.lock().unwrap().append_count, 1);

    // 收件人被拒（没有投递）：502，可以用同一个键重试。
    relay.smtp.lock().unwrap().reject_rcpt = true;
    let rejected = send(Some("key-2"), &request).await.unwrap_err();
    assert_eq!(server_code(&rejected), (502, "upstream_failed".into()));
    relay.smtp.lock().unwrap().reject_rcpt = false;
    assert!(!send(Some("key-2"), &request).await.unwrap().duplicate);
    assert_eq!(relay.smtp.lock().unwrap().deliveries.len(), 2);

    // 正文已发出却等不到确认：502 并提示可能已发送；同一个键不再自动重发（409）。
    relay.smtp.lock().unwrap().stall_after_data = true;
    let uncertain = send(Some("key-3"), &request).await.unwrap_err();
    match &uncertain {
        RelayError::Server {
            status, message, ..
        } => {
            assert_eq!(*status, 502);
            assert!(message.contains("可能已发送"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    relay.smtp.lock().unwrap().stall_after_data = false;
    let retry = send(Some("key-3"), &request).await.unwrap_err();
    assert_eq!(server_code(&retry).0, 409);
    assert_eq!(relay.smtp.lock().unwrap().deliveries.len(), 3);

    relay.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admin_imports_replaces_removes_and_cli_changes_are_picked_up() {
    let imap = MockImap::new(2);
    let relay = Relay::start(Arc::clone(&imap), test_options()).await;
    let admin = relay.client(&[Scope::Admin, Scope::Read], None).await;
    let reader = relay.client(&[Scope::Read], None).await;
    let import = |bundle: AccountBundle| {
        let client = admin.clone();
        async move {
            client
                .post_json::<_, AccountImportResponse>(endpoint::ADMIN_ACCOUNTS, &bundle, TIMEOUT)
                .await
        }
    };

    // 导入包有问题：400，并说明原因。
    let mut no_credential = relay.bundle("alice@mock.local");
    no_credential.accounts[0].credential = None;
    let err = import(no_credential).await.unwrap_err();
    match &err {
        RelayError::Server {
            status, message, ..
        } => {
            assert_eq!(*status, 400);
            assert!(message.contains("没有带凭据"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    let duplicate = AccountBundle::new(vec![
        relay.bundled("alice@mock.local"),
        relay.bundled("ALICE@mock.local"),
    ]);
    let err = import(duplicate).await.unwrap_err();
    assert!(
        matches!(&err, RelayError::Server { status: 400, message, .. } if message.contains("不止一次"))
    );
    assert_eq!(
        server_code(&import(AccountBundle::new(Vec::new())).await.unwrap_err()).0,
        400
    );
    // 没有 admin 权限：403。
    let denied = reader
        .post_json::<_, AccountImportResponse>(
            endpoint::ADMIN_ACCOUNTS,
            &relay.bundle("alice@mock.local"),
            TIMEOUT,
        )
        .await
        .unwrap_err();
    assert_eq!(denied, RelayError::Forbidden);

    // 导入，同步引擎随即开始收信。
    let imported = import(relay.bundle("alice@mock.local")).await.unwrap();
    assert!(!imported.imported[0].replaced);
    let id = imported.imported[0].account.id;
    wait_listening(&reader, id).await;
    assert!(Vault::open(relay.state.paths.vault()).unwrap().has(id));

    // 同一邮箱再导入：更新配置与凭据，id 不变。
    let mut changed = relay.bundle("Alice@mock.local");
    changed.accounts[0].display_name = "新名字".into();
    let replaced = import(changed).await.unwrap();
    assert!(replaced.imported[0].replaced);
    assert_eq!(replaced.imported[0].account.id, id);
    let list: AccountList = reader
        .get_json(endpoint::ACCOUNTS, &[], TIMEOUT)
        .await
        .unwrap();
    assert_eq!(list.accounts.len(), 1);
    assert_eq!(list.accounts[0].display_name, "新名字");

    // 删除：账户、凭据都没了；再删 404。
    let path = endpoint::admin_account(id);
    admin
        .request_json::<(), ()>("DELETE", &path, &[], &[], None, TIMEOUT)
        .await
        .unwrap();
    let list: AccountList = reader
        .get_json(endpoint::ACCOUNTS, &[], TIMEOUT)
        .await
        .unwrap();
    assert!(list.accounts.is_empty());
    assert!(!Vault::open(relay.state.paths.vault()).unwrap().has(id));
    let again = admin
        .request_json::<(), ()>("DELETE", &path, &[], &[], None, TIMEOUT)
        .await
        .unwrap_err();
    assert_eq!(again, RelayError::NotFound);

    // 命令行方式：服务运行时直接写 mail.db 和 vault，服务自动发现并开始同步。
    let mail_db = relay.state.paths.mail_db();
    let vault = relay.state.paths.vault();
    let bundle = relay.bundle("carol@mock.local");
    let cli_imported = tokio::task::spawn_blocking(move || {
        let mut store = Store::open(&mail_db).unwrap();
        account_admin::import_bundle(&mut store, &vault, &bundle).unwrap()
    })
    .await
    .unwrap();
    let carol = cli_imported[0].account.id;
    wait_listening(&reader, carol).await;

    relay.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn image_proxy_blocks_internal_targets_and_forwards_images() {
    let host = spawn_mock_image_host();

    let relay = Relay::start(MockImap::new(0), test_options()).await;
    let reader = relay.client(&[Scope::Read], None).await;
    let proxy = |url: String| {
        let client = reader.clone();
        async move {
            client
                .get_bytes(
                    endpoint::PROXY_IMAGE,
                    &[("url", url.as_str())],
                    TIMEOUT,
                    MAX_RAW,
                )
                .await
        }
    };
    for blocked in [
        format!("http://127.0.0.1:{host}/pic.png"),
        "http://localhost/a.png".to_owned(),
        "http://169.254.169.254/latest/meta-data/".to_owned(),
        "http://10.0.0.1/a.png".to_owned(),
        "http://[::1]/a.png".to_owned(),
        "http://192.168.1.1:8080/a.png".to_owned(),
    ] {
        assert_eq!(
            proxy(blocked.clone()).await.unwrap_err(),
            RelayError::Forbidden,
            "{blocked} 应被拒绝"
        );
    }
    let invalid = proxy("ftp://example.com/a.png".into()).await.unwrap_err();
    assert_eq!(server_code(&invalid).0, 400);
    relay.shutdown().await;

    // 测试专用开关放行本机地址，验证正常转发：保留 Content-Type，只许客户端缓存。
    let mut options = test_options();
    options.image_proxy_allow_private_net = true;
    let relay = Relay::start(MockImap::new(0), options).await;
    let reader = relay.client(&[Scope::Read], None).await;
    let target: String =
        url::form_urlencoded::byte_serialize(format!("http://127.0.0.1:{host}/pic.png").as_bytes())
            .collect();
    let auth = format!("Bearer {}", reader.token().unwrap());
    let response = raw_http(
        relay.addr,
        "GET",
        &format!("{}?url={target}", endpoint::PROXY_IMAGE),
        &[("Authorization", &auth)],
        None,
    )
    .await;
    assert_eq!(response.status, 200);
    assert_eq!(response.header("content-type"), Some("image/png"));
    assert!(
        response
            .header("cache-control")
            .is_some_and(|v| v.starts_with("private"))
    );
    assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(response.body, PNG_BYTES);

    // 上游失败：502 只给笼统原因，不透出上游的状态码和 Content-Type（低危 6，防止拿代理当内网探针）。
    for (path, detail) in [("/page", "text/html"), ("/missing", "404")] {
        let failed = reader
            .get_bytes(
                endpoint::PROXY_IMAGE,
                &[("url", format!("http://127.0.0.1:{host}{path}").as_str())],
                TIMEOUT,
                MAX_RAW,
            )
            .await
            .unwrap_err();
        assert_eq!(server_code(&failed), (502, "upstream_failed".into()));
        let RelayError::Server { message, .. } = &failed else {
            unreachable!()
        };
        assert!(
            !message.contains(detail) && !message.contains("Content-Type"),
            "{path}：502 不应透出上游细节：{message}"
        );
    }
    relay.shutdown().await;
}
