//! 假服务商与 mail-core 的兼容性测试：用真实的 SyncEngine（直连账户，Security::None）连 FakeProvider，
//! 在临时数据目录里验证登录、文件夹同步、信头、正文下载、标记 / 移动 / 删除回写、SMTP 发信与 APPEND、
//! IDLE 推送与历史回填。

use std::sync::Arc;
use std::time::{Duration, Instant};

use mail_core::model::{
    Account, AccountSource, Address, AuthMethod, FolderRole, Security, ServerConfig,
};
use mail_core::smtp::{OutgoingAttachment, OutgoingMessage, send_mail};
use mail_core::store::Store;
use mail_core::sync::{AccountSyncState, SyncConfig, SyncEngine, SyncEvent};
use mail_core::vault::{Credential, Vault};
use mail_testkit::{FakeProvider, FakeProviderConfig, FakeProviderHandle};

const ALICE: &str = "alice@example.test";
const BOB: &str = "bob@example.test";
const PASSWORD: &str = "test-pass-123";

/// 假服务商跑在独立的多线程运行时上；字段顺序保证先停服务再关运行时。
struct Harness {
    provider: FakeProviderHandle,
    rt: tokio::runtime::Runtime,
}

impl Harness {
    fn start(config: FakeProviderConfig) -> Harness {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let provider = rt.block_on(FakeProvider::start(config)).unwrap();
        Harness { provider, rt }
    }
}

fn base_config() -> FakeProviderConfig {
    FakeProviderConfig::default()
        .with_user(ALICE, PASSWORD)
        .with_user(BOB, PASSWORD)
}

/// 在临时数据目录里加一个直连账户（明文 IMAP / SMTP 指向假服务商）。
fn add_account(dir: &std::path::Path, provider: &FakeProviderHandle, email: &str) -> Account {
    let mut store = Store::open(dir.join("mail.db")).unwrap();
    let account = store
        .add_account(&Account {
            id: 0,
            display_name: email.split('@').next().unwrap().to_owned(),
            email: email.into(),
            login: email.into(),
            imap: ServerConfig {
                host: "127.0.0.1".into(),
                port: provider.imap_addr().port(),
                security: Security::None,
            },
            smtp: ServerConfig {
                host: "127.0.0.1".into(),
                port: provider.smtp_addr().port(),
                security: Security::None,
            },
            auth: AuthMethod::Password,
            signature: String::new(),
            note: String::new(),
            group_id: None,
            sort_order: 0,
            source: AccountSource::Direct,
        })
        .unwrap();
    let mut vault = Vault::open(dir.join("vault.bin")).unwrap();
    vault
        .set(
            account.id,
            Credential::Password {
                secret: PASSWORD.into(),
            },
        )
        .unwrap();
    account
}

fn engine_config(dir: &std::path::Path) -> SyncConfig {
    let mut cfg = SyncConfig::new(dir);
    cfg.io_timeout = Duration::from_secs(10);
    cfg.poll_interval = Duration::from_secs(60);
    cfg.idle_renew = Duration::from_secs(60);
    cfg.backoff_initial = Duration::from_millis(200);
    cfg.backoff_max = Duration::from_secs(1);
    cfg.backoff_reset_after = Duration::from_millis(100);
    cfg
}

/// 收集引擎事件，直到 `pred` 命中或超时；返回命中的事件。
fn wait_event(
    engine: &SyncEngine,
    timeout: Duration,
    mut pred: impl FnMut(&SyncEvent) -> bool,
) -> Option<SyncEvent> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        for ev in engine.drain_events() {
            if let SyncEvent::AccountState {
                state: AccountSyncState::Error(msg) | AccountSyncState::AuthFailed(msg),
                ..
            } = &ev
            {
                panic!("同步引擎报错：{msg}");
            }
            if pred(&ev) {
                return Some(ev);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

fn wait_listening(engine: &SyncEngine) {
    let ev = wait_event(engine, Duration::from_secs(15), |ev| {
        matches!(
            ev,
            SyncEvent::AccountState {
                state: AccountSyncState::Listening,
                ..
            }
        )
    });
    assert!(ev.is_some(), "同步引擎应完成首次同步并进入 IDLE");
}

/// 轮询直到条件成立或超时。
fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    cond()
}

fn plain_mail(message_id: &str, subject: &str, body: &str) -> Vec<u8> {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD;
    format!(
        "From: =?UTF-8?B?{}?= <zhang.wei@corp.example.cn>\r\n\
         To: {ALICE}\r\n\
         Subject: =?UTF-8?B?{}?=\r\n\
         Date: Fri, 18 Dec 2026 09:30:00 +0800\r\n\
         Message-ID: <{message_id}>\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Transfer-Encoding: base64\r\n\
         \r\n\
         {}\r\n",
        b64.encode("张伟"),
        b64.encode(subject),
        b64.encode(body),
    )
    .into_bytes()
}

#[test]
fn login_folder_sync_and_inbox_headers() {
    let harness = Harness::start(base_config().with_seed(false));
    let provider = &harness.provider;
    provider
        .deliver(ALICE, plain_mail("m1@fake.test", "第一封测试邮件", "你好"))
        .unwrap();
    provider
        .deliver(ALICE, plain_mail("m2@fake.test", "第二封测试邮件", "再见"))
        .unwrap();
    provider.create_mailbox(ALICE, "项目/2026").unwrap();

    let dir = tempfile::tempdir().unwrap();
    let account = add_account(dir.path(), provider, ALICE);
    let engine = SyncEngine::start_with_config(engine_config(dir.path()), Arc::new(|| {})).unwrap();
    wait_listening(&engine);

    let store = Store::open(dir.path().join("mail.db")).unwrap();
    let folders = store.folders_of(account.id).unwrap();
    let role_of = |path: &str| folders.iter().find(|f| f.path == path).map(|f| f.role);
    assert_eq!(role_of("INBOX"), Some(FolderRole::Inbox));
    assert_eq!(role_of("Sent"), Some(FolderRole::Sent));
    assert_eq!(role_of("Drafts"), Some(FolderRole::Drafts));
    assert_eq!(role_of("Trash"), Some(FolderRole::Trash));
    assert_eq!(role_of("Junk"), Some(FolderRole::Junk));
    assert_eq!(role_of("Archive"), Some(FolderRole::Archive));
    let project = folders.iter().find(|f| f.path == "项目/2026").unwrap();
    assert!(project.selectable);
    let parent = folders.iter().find(|f| f.path == "项目").unwrap();
    assert!(!parent.selectable, "没建成文件夹的中间层级应是 \\Noselect");

    let inbox = folders
        .iter()
        .find(|f| f.role == FolderRole::Inbox)
        .unwrap();
    let mut msgs = store.list_messages(inbox.id, "").unwrap();
    msgs.sort_by_key(|m| m.uid);
    let subjects: Vec<&str> = msgs.iter().map(|m| m.subject.as_str()).collect();
    assert_eq!(subjects, ["第一封测试邮件", "第二封测试邮件"]);
    assert_eq!(
        msgs[0].from.as_ref().unwrap().email,
        "zhang.wei@corp.example.cn"
    );
    assert_eq!(msgs[0].from.as_ref().unwrap().name.as_deref(), Some("张伟"));
    assert_eq!(msgs[0].message_id.as_deref(), Some("m1@fake.test"));
    assert!(!msgs[0].flags.seen);
    assert_eq!(inbox.unread, 2);
}

#[test]
fn smtp_send_delivers_to_recipient_and_append_lands_in_sent() {
    let harness = Harness::start(base_config().with_seed(false));
    let provider = &harness.provider;
    let alice_dir = tempfile::tempdir().unwrap();
    let bob_dir = tempfile::tempdir().unwrap();
    let alice = add_account(alice_dir.path(), provider, ALICE);
    let _bob = add_account(bob_dir.path(), provider, BOB);
    // mail-core 对空收件箱的第一封新信按首次同步处理、不发 NewMail，所以先放一封。
    provider
        .deliver(BOB, plain_mail("welcome-bob@fake.test", "欢迎", "你好"))
        .unwrap();
    let alice_engine =
        SyncEngine::start_with_config(engine_config(alice_dir.path()), Arc::new(|| {})).unwrap();
    let bob_engine =
        SyncEngine::start_with_config(engine_config(bob_dir.path()), Arc::new(|| {})).unwrap();
    wait_listening(&alice_engine);
    wait_listening(&bob_engine);

    let msg = OutgoingMessage {
        from: Address::new("Alice", ALICE),
        to: vec![Address::new("Bob", BOB)],
        cc: vec![Address::new("", "partner@external.example")],
        subject: "周五评审材料".into(),
        body_text: "附件是评审材料，请查收。".into(),
        body_html: Some("<p>附件是<b>评审材料</b>，请查收。</p>".into()),
        attachments: vec![OutgoingAttachment {
            filename: "评审要点.txt".into(),
            mime_type: "text/plain".into(),
            data: "1. 进度\n2. 风险".as_bytes().to_vec(),
            content_id: None,
        }],
        ..Default::default()
    };
    let receipt = harness
        .rt
        .block_on(send_mail(
            &alice.smtp,
            ALICE,
            PASSWORD,
            &msg,
            Duration::from_secs(10),
        ))
        .unwrap();

    // 收件人收件箱：未读，正在 IDLE 的 bob 引擎收到 NewMail。
    let new_mail = wait_event(&bob_engine, Duration::from_secs(10), |ev| {
        matches!(ev, SyncEvent::NewMail { .. })
    });
    assert!(new_mail.is_some(), "SMTP 投递后 bob 的 IDLE 应推送新邮件");
    let bob_inbox = provider.mailbox(BOB, "INBOX").unwrap();
    let delivered = bob_inbox.by_message_id(&receipt.message_id).unwrap();
    assert!(!delivered.seen());
    assert_eq!(delivered.subject, "周五评审材料");

    // 外部收件人只记录不投递；SMTP 不碰发件人的「已发送」。
    let log = provider.smtp_log();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].auth_user.as_deref(), Some(ALICE));
    assert_eq!(log[0].local_recipients, [BOB]);
    assert_eq!(log[0].external_recipients, ["partner@external.example"]);
    assert!(provider.mailbox(ALICE, "Sent").unwrap().messages.is_empty());

    // 客户端 APPEND 到「已发送」。
    alice_engine.append_sent(alice.id, receipt.raw_rfc5322.clone());
    assert!(wait_until(Duration::from_secs(10), || {
        provider
            .mailbox(ALICE, "Sent")
            .unwrap()
            .by_message_id(&receipt.message_id)
            .is_some()
    }));
    let sent = provider.mailbox(ALICE, "Sent").unwrap();
    let appended = sent.by_message_id(&receipt.message_id).unwrap();
    assert!(appended.seen());
    assert_eq!(appended.raw, receipt.raw_rfc5322);

    // APPEND 后引擎同步「已发送」，本地库里能看到这封（UID 已绑定）。
    let store = Store::open(alice_dir.path().join("mail.db")).unwrap();
    let sent_folder = store
        .folders_of(alice.id)
        .unwrap()
        .into_iter()
        .find(|f| f.role == FolderRole::Sent)
        .unwrap();
    assert!(wait_until(Duration::from_secs(10), || {
        store
            .list_messages(sent_folder.id, "")
            .unwrap()
            .iter()
            .any(|m| m.message_id.as_deref() == Some(receipt.message_id.as_str()) && m.uid > 0)
    }));
}

#[test]
fn smtp_rejects_bad_password_and_unauthenticated_relay() {
    let harness = Harness::start(base_config().with_seed(false));
    let provider = &harness.provider;
    let server = ServerConfig {
        host: "127.0.0.1".into(),
        port: provider.smtp_addr().port(),
        security: Security::None,
    };
    let msg = OutgoingMessage {
        from: Address::new("", ALICE),
        to: vec![Address::new("", BOB)],
        subject: "hello".into(),
        body_text: "hi".into(),
        ..Default::default()
    };
    let err = harness
        .rt
        .block_on(send_mail(
            &server,
            ALICE,
            "wrong",
            &msg,
            Duration::from_secs(5),
        ))
        .unwrap_err();
    assert!(format!("{err:#}").contains("535"), "{err:#}");
    assert!(provider.mailbox(BOB, "INBOX").unwrap().messages.is_empty());

    // 不认证（空密码不发 AUTH）：本地收件人照收，外部收件人被拒。
    harness
        .rt
        .block_on(send_mail(&server, "", "", &msg, Duration::from_secs(5)))
        .unwrap();
    assert_eq!(provider.mailbox(BOB, "INBOX").unwrap().messages.len(), 1);
    let external = OutgoingMessage {
        to: vec![Address::new("", "someone@external.example")],
        ..msg
    };
    let err = harness
        .rt
        .block_on(send_mail(
            &server,
            "",
            "",
            &external,
            Duration::from_secs(5),
        ))
        .unwrap_err();
    assert!(format!("{err:#}").contains("554"), "{err:#}");
}

/// 同步完成后的本地账户：数据目录、账户、引擎与本地库。
struct Client {
    dir: tempfile::TempDir,
    account: Account,
    engine: SyncEngine,
}

impl Client {
    fn connect(
        provider: &FakeProviderHandle,
        email: &str,
        tune: impl FnOnce(&mut SyncConfig),
    ) -> Client {
        let dir = tempfile::tempdir().unwrap();
        let account = add_account(dir.path(), provider, email);
        let mut cfg = engine_config(dir.path());
        tune(&mut cfg);
        let engine = SyncEngine::start_with_config(cfg, Arc::new(|| {})).unwrap();
        wait_listening(&engine);
        Client {
            dir,
            account,
            engine,
        }
    }

    fn store(&self) -> Store {
        Store::open(self.dir.path().join("mail.db")).unwrap()
    }

    fn folder(&self, store: &Store, path: &str) -> mail_core::model::Folder {
        store
            .folders_of(self.account.id)
            .unwrap()
            .into_iter()
            .find(|f| f.path == path)
            .unwrap_or_else(|| panic!("本地应有文件夹 {path}"))
    }

    fn message(
        &self,
        store: &Store,
        path: &str,
        subject: &str,
    ) -> mail_core::model::MessageSummary {
        let folder = self.folder(store, path);
        store
            .list_messages(folder.id, "")
            .unwrap()
            .into_iter()
            .find(|m| m.subject == subject)
            .unwrap_or_else(|| panic!("{path} 里应有「{subject}」"))
    }

    /// 让引擎下载正文并等到 BodyReady。
    fn body(
        &self,
        store: &Store,
        msg: &mail_core::model::MessageSummary,
    ) -> mail_core::model::MessageBody {
        self.engine
            .fetch_body(self.account.id, msg.folder_id, msg.id, msg.uid);
        let ev = wait_event(&self.engine, Duration::from_secs(10), |ev| match ev {
            SyncEvent::BodyFailed { message_id, error } if *message_id == msg.id => {
                panic!("下载正文失败：{error}")
            }
            SyncEvent::BodyReady { message_id } => *message_id == msg.id,
            _ => false,
        });
        assert!(ev.is_some(), "「{}」的正文应下载完成", msg.subject);
        store.body(msg.id).unwrap().unwrap()
    }
}

#[test]
fn seeded_folders_headers_and_bodies() {
    let harness = Harness::start(base_config());
    let provider = &harness.provider;
    let client = Client::connect(provider, ALICE, |_| {});
    let store = client.store();

    let folders = store.folders_of(client.account.id).unwrap();
    for (path, role) in [
        ("INBOX", FolderRole::Inbox),
        ("Sent", FolderRole::Sent),
        ("Drafts", FolderRole::Drafts),
        ("Trash", FolderRole::Trash),
        ("Junk", FolderRole::Junk),
        ("Archive", FolderRole::Archive),
        ("项目/2026", FolderRole::Other),
    ] {
        let folder = folders.iter().find(|f| f.path == path).unwrap();
        assert_eq!(folder.role, role, "{path}");
        assert!(folder.selectable, "{path}");
    }

    // 收件箱信头与未读数和服务商一致。
    let inbox = client.folder(&store, "INBOX");
    let server_inbox = provider.mailbox(ALICE, "INBOX").unwrap();
    let local = store.list_messages(inbox.id, "").unwrap();
    assert_eq!(local.len(), server_inbox.messages.len());
    assert_eq!(inbox.unread as usize, server_inbox.unseen());
    for msg in &server_inbox.messages {
        assert!(
            local
                .iter()
                .any(|m| m.uid == msg.uid && m.subject == msg.subject),
            "本地应有 UID {} 「{}」",
            msg.uid,
            msg.subject
        );
    }

    // GBK 编码的主题与发件人。
    let gbk = client.message(&store, "INBOX", "【通知】年终总结提交截止时间");
    assert_eq!(gbk.from.as_ref().unwrap().name.as_deref(), Some("王芳"));
    assert!(!gbk.flags.seen);
    let gbk_body = client.body(&store, &gbk);
    assert!(gbk_body.text.unwrap().contains("年终总结请于 12 月 28 日"));

    // HTML + 远程图片。
    let promo = client.message(&store, "INBOX", "本周精选：冬季新品 5 折起");
    assert!(promo.flags.seen);
    let promo_body = client.body(&store, &promo);
    assert!(
        promo_body
            .html
            .unwrap()
            .contains("https://img.shop.example.com/banner-winter-2026.jpg")
    );

    // 附件（未读 + 星标）；下载正文用 BODY.PEEK，服务器上仍是未读。
    let contract = client.message(&store, "INBOX", "合同草案与报价单，请审阅");
    assert!(contract.has_attachments && contract.flags.flagged && !contract.flags.seen);
    let contract_body = client.body(&store, &contract);
    let names: Vec<&str> = contract_body
        .attachments
        .iter()
        .map(|a| a.filename.as_str())
        .collect();
    assert_eq!(names, ["报价单-2026Q4.pdf", "明细.csv"]);
    let pdf = store.attachment_data(contract.id, 0).unwrap().unwrap();
    assert!(pdf.data.starts_with(b"%PDF-1.4"));
    assert!(
        !provider
            .mailbox(ALICE, "INBOX")
            .unwrap()
            .by_subject("合同草案与报价单，请审阅")
            .unwrap()
            .seen()
    );

    // cid 内嵌图片。
    let logo = client.message(&store, "INBOX", "新版 Logo 设计稿（内嵌图片）");
    let logo_body = client.body(&store, &logo);
    let cid = "logo-2026-alice@fake-mail-provider.test";
    assert!(logo_body.html.unwrap().contains(&format!("cid:{cid}")));
    let image = logo_body
        .attachments
        .iter()
        .find(|a| a.content_id.as_deref() == Some(cid))
        .expect("应有 cid 内嵌图片");
    assert!(image.inline);
    assert_eq!(image.mime_type, "image/png");

    // 会议邀请带 text/calendar。
    let invite = client.message(&store, "INBOX", "会议邀请：2026 年度项目评审");
    let invite_raw = provider
        .mailbox(ALICE, "INBOX")
        .unwrap()
        .by_uid(invite.uid)
        .unwrap()
        .raw
        .clone();
    assert!(
        String::from_utf8_lossy(&invite_raw)
            .contains("text/calendar; charset=utf-8; method=REQUEST")
    );
}

#[test]
fn flags_move_delete_and_folder_ops_reach_provider() {
    let harness = Harness::start(base_config());
    let provider = &harness.provider;
    let client = Client::connect(provider, ALICE, |_| {});
    let mut store = client.store();
    let account_id = client.account.id;
    let server_msg = |folder: &str, subject: &str| {
        provider
            .mailbox(ALICE, folder)
            .unwrap()
            .by_subject(subject)
            .cloned()
    };

    // 标已读、加星。
    let otp = client.message(&store, "INBOX", "您的登录验证码");
    assert!(!otp.flags.seen);
    assert!(store.queue_set_seen(otp.id, true).unwrap());
    assert_eq!(
        store.queue_toggle_flagged(otp.id).unwrap().map(|r| r.1),
        Some(true)
    );
    client.engine.flush_pending_ops(account_id);
    assert!(wait_until(Duration::from_secs(10), || {
        server_msg("INBOX", "您的登录验证码").is_some_and(|m| m.seen() && m.flagged())
    }));

    // 移动到归档。
    let weekly = client.message(&store, "INBOX", "周会纪要（第 51 周）");
    let archive = client.folder(&store, "Archive");
    assert!(store.queue_move_message(weekly.id, archive.id).unwrap());
    client.engine.flush_pending_ops(account_id);
    assert!(wait_until(Duration::from_secs(10), || {
        server_msg("Archive", "周会纪要（第 51 周）").is_some()
            && server_msg("INBOX", "周会纪要（第 51 周）").is_none()
    }));

    // 删除：先进已删除，再从已删除里彻底删掉。
    let budget = client.message(&store, "INBOX", "Q1 预算分配讨论");
    assert!(store.queue_delete_message(budget.id).unwrap());
    client.engine.flush_pending_ops(account_id);
    assert!(wait_until(Duration::from_secs(10), || {
        server_msg("Trash", "Q1 预算分配讨论").is_some()
            && server_msg("INBOX", "Q1 预算分配讨论").is_none()
    }));
    let trash = client.folder(&store, "Trash");
    assert!(wait_until(Duration::from_secs(10), || {
        store
            .list_messages(trash.id, "")
            .unwrap()
            .iter()
            .any(|m| m.subject == "Q1 预算分配讨论" && m.uid > 0)
    }));
    let trashed = client.message(&store, "Trash", "Q1 预算分配讨论");
    assert!(store.queue_delete_message(trashed.id).unwrap());
    client.engine.flush_pending_ops(account_id);
    assert!(wait_until(Duration::from_secs(10), || {
        server_msg("Trash", "Q1 预算分配讨论").is_none()
    }));

    // 整个文件夹标为已读（UID SEARCH UNSEEN + UID STORE 集合）。
    let project = client.folder(&store, "项目/2026");
    assert!(provider.mailbox(ALICE, "项目/2026").unwrap().unseen() > 0);
    store.queue_mark_folder_all_seen(project.id).unwrap();
    client.engine.flush_pending_ops(account_id);
    assert!(wait_until(Duration::from_secs(10), || {
        provider.mailbox(ALICE, "项目/2026").unwrap().unseen() == 0
    }));

    // 新建、重命名、删除文件夹。
    let names = || provider.mailbox_names(ALICE);
    client.engine.create_folder(account_id, "客户/重点".into());
    assert!(wait_until(Duration::from_secs(10), || names()
        .contains(&"客户/重点".to_owned())));
    client
        .engine
        .rename_folder(account_id, "客户/重点".into(), "客户/VIP".into());
    assert!(wait_until(Duration::from_secs(10), || {
        let n = names();
        n.contains(&"客户/VIP".to_owned()) && !n.contains(&"客户/重点".to_owned())
    }));
    client.engine.delete_folder(account_id, "客户/VIP".into());
    assert!(wait_until(Duration::from_secs(10), || !names()
        .contains(&"客户/VIP".to_owned())));
}

#[test]
fn idle_pushes_delivered_mail_and_server_side_changes() {
    let harness = Harness::start(base_config());
    let provider = &harness.provider;
    let client = Client::connect(provider, ALICE, |_| {});
    let store = client.store();

    provider
        .deliver(
            ALICE,
            plain_mail("idle-1@fake.test", "IDLE 推送测试", "刚到的新邮件"),
        )
        .unwrap();
    let ev = wait_event(&client.engine, Duration::from_secs(10), |ev| {
        matches!(ev, SyncEvent::NewMail { .. })
    })
    .expect("deliver 之后引擎应发出 NewMail");
    let SyncEvent::NewMail { message_ids, .. } = ev else {
        unreachable!()
    };
    assert_eq!(message_ids.len(), 1);
    let pushed = store.message(message_ids[0]).unwrap().unwrap();
    assert_eq!(pushed.subject, "IDLE 推送测试");
    assert!(!pushed.flags.seen);

    // 服务商一侧改标记（像别的客户端标了已读），IDLE 推送 FETCH 后本地跟着变。
    provider
        .set_flags(ALICE, "INBOX", pushed.uid, &[r"\Seen", r"\Flagged"])
        .unwrap();
    assert!(wait_until(Duration::from_secs(10), || {
        let m = store.message(pushed.id).unwrap().unwrap();
        m.flags.seen && m.flags.flagged
    }));

    // 服务商一侧删掉（EXPUNGE 推送），本地也消失。
    provider.expunge(ALICE, "INBOX", pushed.uid).unwrap();
    let inbox = client.folder(&store, "INBOX");
    assert!(wait_until(Duration::from_secs(10), || {
        !store
            .list_messages(inbox.id, "")
            .unwrap()
            .iter()
            .any(|m| m.uid == pushed.uid)
    }));
}

#[test]
fn load_older_backfills_history_and_remote_search_finds_uncached() {
    let harness = Harness::start(base_config().with_seed_count(40));
    let provider = &harness.provider;
    let server_total = provider.mailbox(ALICE, "INBOX").unwrap().messages.len();
    assert_eq!(server_total, 15 + 40);

    // 首次只拉最近 20 封，之后分页回填，直到没有更早的邮件。
    let client = Client::connect(provider, ALICE, |cfg| cfg.initial_fetch_limit = 20);
    let store = client.store();
    let inbox = client.folder(&store, "INBOX");
    assert_eq!(store.list_messages(inbox.id, "").unwrap().len(), 20);
    let mut rounds = 0;
    loop {
        rounds += 1;
        assert!(rounds <= 6, "回填轮数过多");
        client.engine.load_older(client.account.id, inbox.id, 15);
        let ev = wait_event(&client.engine, Duration::from_secs(10), |ev| {
            matches!(ev, SyncEvent::OlderLoaded { .. })
        })
        .expect("应完成一次回填");
        let SyncEvent::OlderLoaded {
            added, has_more, ..
        } = ev
        else {
            unreachable!()
        };
        assert!(added > 0);
        if !has_more {
            break;
        }
    }
    assert_eq!(rounds, 3, "35 封更早的邮件每次 15 封，应分 3 次回填完");
    let local = store.list_messages(inbox.id, "").unwrap();
    assert_eq!(local.len(), server_total);
    assert!(
        local
            .iter()
            .any(|m| m.subject == "历史邮件 #39：代码评审提醒")
    );

    // 另一台设备（同一账户、新数据目录）用服务端搜索（UTF-8 literal）找还没缓存的旧信：
    // 「例行周报」是第 0、6、…、36 封历史邮件。
    let other = Client::connect(provider, ALICE, |cfg| cfg.initial_fetch_limit = 20);
    let other_store = other.store();
    let other_inbox = other.folder(&other_store, "INBOX");
    other
        .engine
        .search_remote(other.account.id, other_inbox.id, "例行周报".into());
    let ev = wait_event(&other.engine, Duration::from_secs(10), |ev| {
        matches!(ev, SyncEvent::RemoteSearchDone { .. })
    })
    .expect("应完成服务端搜索");
    let SyncEvent::RemoteSearchDone { matched, error, .. } = ev else {
        unreachable!()
    };
    assert_eq!(error, None);
    assert_eq!(matched, 7);
    assert!(
        other_store
            .list_messages(other_inbox.id, "")
            .unwrap()
            .iter()
            .any(|m| m.subject == "历史邮件 #36：例行周报")
    );
}
