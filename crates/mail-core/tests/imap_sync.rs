//! M2 端到端协议测试：用本地异步 mock IMAP 服务器验证文件夹同步、Modified UTF-7、
//! UID + UIDVALIDITY 增量拉信头、按需取正文（含 GBK + HTML + 附件）、标记/移动/删除回写，
//! 以及 RFC 2177 IDLE 实时推送与新邮件提醒事件。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use mail_core::imap::{decode_mutf7, encode_mutf7};
use mail_core::model::{Account, AuthMethod, FolderRole, Security, ServerConfig};
use mail_core::store::Store;
use mail_core::sync::{AccountSyncState, SyncConfig, SyncEngine, SyncEvent};
use mail_core::vault::{Credential, Vault};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::broadcast;

#[derive(Clone)]
struct MockMail {
    uid: u32,
    flags: Vec<String>,
    raw: Vec<u8>,
}

struct MockMailbox {
    uidvalidity: u32,
    next_uid: u32,
    flags: Vec<String>,
    mails: Vec<MockMail>,
}

struct MockState {
    id_received: bool,
    mailboxes: HashMap<String, MockMailbox>,
    push_tx: broadcast::Sender<String>,
}

impl MockState {
    fn new() -> Arc<Mutex<MockState>> {
        let (push_tx, _) = broadcast::channel(16);
        let mut mailboxes = HashMap::new();

        let (gbk_body, _, _) = encoding_rs::GBK.encode("周四下午三点评审 M2 进度。");
        let mail1_raw = format!(
            "Message-ID: <m1@mock.local>\r\n\
             From: =?UTF-8?B?{}?= <han@example.com>\r\n\
             To: alice@mock.local\r\n\
             Date: Sat, 12 Dec 2026 09:00:00 +0800\r\n\
             Subject: =?UTF-8?B?{}?=\r\n\
             Content-Type: multipart/mixed; boundary=\"b1\"\r\n\
             \r\n\
             --b1\r\n\
             Content-Type: text/plain; charset=gbk\r\n\
             Content-Transfer-Encoding: base64\r\n\
             \r\n\
             {}\r\n\
             --b1\r\n\
             Content-Type: text/html; charset=utf-8\r\n\
             \r\n\
             <p><b>M2</b> 同步测试正文</p>\r\n\
             --b1\r\n\
             Content-Type: application/pdf\r\n\
             Content-Disposition: attachment; filename=\"plan.pdf\"\r\n\
             Content-Transfer-Encoding: base64\r\n\
             \r\n\
             JVBERi0xLjQK\r\n\
             --b1--\r\n",
            STANDARD.encode("韩梅梅"),
            STANDARD.encode("首封测试邮件"),
            STANDARD.encode(&*gbk_body),
        );

        mailboxes.insert(
            "INBOX".into(),
            MockMailbox {
                uidvalidity: 1001,
                next_uid: 2,
                flags: vec![r"\HasNoChildren".into()],
                mails: vec![MockMail {
                    uid: 1,
                    flags: vec![],
                    raw: mail1_raw.into_bytes(),
                }],
            },
        );
        mailboxes.insert(
            "Sent Messages".into(),
            MockMailbox {
                uidvalidity: 1002,
                next_uid: 1,
                flags: vec![r"\HasNoChildren".into(), r"\Sent".into()],
                mails: vec![],
            },
        );
        mailboxes.insert(
            "Deleted Messages".into(),
            MockMailbox {
                uidvalidity: 1003,
                next_uid: 1,
                flags: vec![r"\HasNoChildren".into(), r"\Trash".into()],
                mails: vec![],
            },
        );
        mailboxes.insert(
            "工作/项目A".into(),
            MockMailbox {
                uidvalidity: 1004,
                next_uid: 1,
                flags: vec![r"\HasNoChildren".into()],
                mails: vec![],
            },
        );

        Arc::new(Mutex::new(MockState {
            id_received: false,
            mailboxes,
            push_tx,
        }))
    }

    fn inject_inbox_mail(state: &Arc<Mutex<MockState>>, subject: &str, body_text: &str) -> u32 {
        let mut guard = state.lock().unwrap();
        let inbox = guard.mailboxes.get_mut("INBOX").unwrap();
        let uid = inbox.next_uid;
        inbox.next_uid += 1;
        let raw = format!(
            "Message-ID: <m{uid}@mock.local>\r\n\
             From: =?UTF-8?B?{}?= <push@example.com>\r\n\
             To: alice@mock.local\r\n\
             Date: Sat, 12 Dec 2026 11:00:00 +0800\r\n\
             Subject: =?UTF-8?B?{}?=\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\
             \r\n\
             {body_text}\r\n",
            STANDARD.encode("实时推送发件人"),
            STANDARD.encode(subject),
        );
        inbox.mails.push(MockMail {
            uid,
            flags: vec![],
            raw: raw.into_bytes(),
        });
        let count = inbox.mails.len();
        let _ = guard.push_tx.send(format!("* {count} EXISTS\r\n"));
        uid
    }
}

async fn start_mock_imap(state: Arc<Mutex<MockState>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let st = Arc::clone(&state);
            tokio::spawn(async move {
                let _ = handle_client(stream, st).await;
            });
        }
    });
    port
}

async fn handle_client(
    stream: tokio::net::TcpStream,
    state: Arc<Mutex<MockState>>,
) -> anyhow::Result<()> {
    let mut reader = BufReader::new(stream);
    reader
        .get_mut()
        .write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE MOVE UIDPLUS ID SPECIAL-USE] Mock ready\r\n")
        .await?;

    let mut selected = String::from("INBOX");
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        let Some((tag, rest)) = trimmed.split_once(' ') else {
            continue;
        };
        let upper = rest.to_ascii_uppercase();

        if upper.starts_with("LOGIN ") {
            reader
                .get_mut()
                .write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes())
                .await?;
        } else if upper == "CAPABILITY" {
            reader
                .get_mut()
                .write_all(
                    format!(
                        "* CAPABILITY IMAP4rev1 IDLE MOVE UIDPLUS ID SPECIAL-USE\r\n{tag} OK CAPABILITY completed\r\n"
                    )
                    .as_bytes(),
                )
                .await?;
        } else if upper.starts_with("ID ") {
            state.lock().unwrap().id_received = true;
            reader
                .get_mut()
                .write_all(format!("* ID NIL\r\n{tag} OK ID completed\r\n").as_bytes())
                .await?;
        } else if upper.starts_with("LIST ") {
            let lines: Vec<String> = {
                let g = state.lock().unwrap();
                g.mailboxes
                    .iter()
                    .map(|(name, mb)| {
                        let enc = encode_mutf7(name);
                        format!("* LIST ({}) \"/\" \"{enc}\"\r\n", mb.flags.join(" "))
                    })
                    .collect()
            };
            for l in lines {
                reader.get_mut().write_all(l.as_bytes()).await?;
            }
            reader
                .get_mut()
                .write_all(format!("{tag} OK LIST completed\r\n").as_bytes())
                .await?;
        } else if upper.starts_with("SELECT ") {
            let arg = rest[7..].trim().trim_matches('"');
            let path = decode_mutf7(arg);
            selected = path.clone();
            let resp = {
                let g = state.lock().unwrap();
                if let Some(mb) = g.mailboxes.get(&path) {
                    format!(
                        "* {} EXISTS\r\n* OK [UIDVALIDITY {}] ok\r\n* OK [UIDNEXT {}] ok\r\n{tag} OK SELECT completed\r\n",
                        mb.mails.len(),
                        mb.uidvalidity,
                        mb.next_uid
                    )
                } else {
                    format!("{tag} NO Mailbox not found\r\n")
                }
            };
            reader.get_mut().write_all(resp.as_bytes()).await?;
        } else if upper == "UID SEARCH ALL" {
            let uids: Vec<String> = {
                let g = state.lock().unwrap();
                g.mailboxes
                    .get(&selected)
                    .map(|mb| mb.mails.iter().map(|m| m.uid.to_string()).collect())
                    .unwrap_or_default()
            };
            let out = format!(
                "* SEARCH {}\r\n{tag} OK SEARCH completed\r\n",
                uids.join(" ")
            );
            reader.get_mut().write_all(out.as_bytes()).await?;
        } else if upper.starts_with("UID FETCH ") {
            let body = &rest[10..];
            let (uid_spec, what) = body.split_once(' ').unwrap_or((body, ""));
            let what_upper = what.to_ascii_uppercase();
            let matched: Vec<(usize, MockMail)> = {
                let g = state.lock().unwrap();
                g.mailboxes
                    .get(&selected)
                    .map(|mb| {
                        let list = &mb.mails;
                        list.iter()
                            .enumerate()
                            .filter(|(_, m)| uid_matches(m.uid, uid_spec, list))
                            .map(|(i, m)| (i + 1, m.clone()))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            for (seq, m) in matched {
                let flags = m.flags.join(" ");
                if what_upper.contains("BODY.PEEK[]") {
                    let prefix = format!(
                        "* {seq} FETCH (UID {} FLAGS ({flags}) BODY[] {{{}}}\r\n",
                        m.uid,
                        m.raw.len()
                    );
                    reader.get_mut().write_all(prefix.as_bytes()).await?;
                    reader.get_mut().write_all(&m.raw).await?;
                    reader.get_mut().write_all(b")\r\n").await?;
                } else if what_upper.contains("HEADER.FIELDS") {
                    let hdr_end = m
                        .raw
                        .windows(4)
                        .position(|w| w == b"\r\n\r\n")
                        .map(|p| p + 4)
                        .unwrap_or(m.raw.len());
                    let hdr = &m.raw[..hdr_end];
                    let prefix = format!(
                        "* {seq} FETCH (UID {} FLAGS ({flags}) RFC822.SIZE {} INTERNALDATE \"12-Dec-2026 10:00:00 +0800\" BODY[HEADER.FIELDS (MESSAGE-ID SUBJECT FROM TO CC DATE CONTENT-TYPE)] {{{}}}\r\n",
                        m.uid,
                        m.raw.len(),
                        hdr.len()
                    );
                    reader.get_mut().write_all(prefix.as_bytes()).await?;
                    reader.get_mut().write_all(hdr).await?;
                    reader.get_mut().write_all(b")\r\n").await?;
                } else {
                    let out = format!("* {seq} FETCH (UID {} FLAGS ({flags}))\r\n", m.uid);
                    reader.get_mut().write_all(out.as_bytes()).await?;
                }
            }
            reader
                .get_mut()
                .write_all(format!("{tag} OK FETCH completed\r\n").as_bytes())
                .await?;
        } else if upper.starts_with("UID STORE ") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() >= 5 {
                let uid: u32 = parts[2].parse().unwrap_or(0);
                let add = parts[3].starts_with('+');
                let flag = parts[4].trim_matches(&['(', ')'][..]).to_owned();
                let mut g = state.lock().unwrap();
                if let Some(mb) = g.mailboxes.get_mut(&selected)
                    && let Some(m) = mb.mails.iter_mut().find(|m| m.uid == uid)
                {
                    if add {
                        if !m.flags.contains(&flag) {
                            m.flags.push(flag);
                        }
                    } else {
                        m.flags.retain(|f| f != &flag);
                    }
                }
            }
            reader
                .get_mut()
                .write_all(format!("{tag} OK STORE completed\r\n").as_bytes())
                .await?;
        } else if upper.starts_with("UID MOVE ") {
            let rem = rest[9..].trim();
            if let Some((uid_s, dest_raw)) = rem.split_once(' ') {
                let uid: u32 = uid_s.parse().unwrap_or(0);
                let dest = decode_mutf7(dest_raw.trim().trim_matches('"'));
                let mut g = state.lock().unwrap();
                let taken = g.mailboxes.get_mut(&selected).and_then(|mb| {
                    mb.mails
                        .iter()
                        .position(|m| m.uid == uid)
                        .map(|i| mb.mails.remove(i))
                });
                if let (Some(mut mail), Some(target)) = (taken, g.mailboxes.get_mut(&dest)) {
                    mail.uid = target.next_uid;
                    target.next_uid += 1;
                    target.mails.push(mail);
                }
            }
            reader
                .get_mut()
                .write_all(format!("{tag} OK MOVE completed\r\n").as_bytes())
                .await?;
        } else if upper.starts_with("UID EXPUNGE ") || upper == "EXPUNGE" {
            {
                let mut g = state.lock().unwrap();
                if let Some(mb) = g.mailboxes.get_mut(&selected) {
                    mb.mails
                        .retain(|m| !m.flags.iter().any(|f| f == r"\Deleted"));
                }
            }
            reader
                .get_mut()
                .write_all(format!("{tag} OK EXPUNGE completed\r\n").as_bytes())
                .await?;
        } else if upper == "IDLE" {
            reader.get_mut().write_all(b"+ idling\r\n").await?;
            let mut rx = state.lock().unwrap().push_tx.subscribe();
            let mut done_line = String::new();
            loop {
                tokio::select! {
                    push = rx.recv() => {
                        if let Ok(msg) = push {
                            reader.get_mut().write_all(msg.as_bytes()).await?;
                        }
                    }
                    read_res = reader.read_line(&mut done_line) => {
                        let _ = read_res;
                        break;
                    }
                }
            }
            reader
                .get_mut()
                .write_all(format!("{tag} OK IDLE terminated\r\n").as_bytes())
                .await?;
        } else if upper == "NOOP" {
            reader
                .get_mut()
                .write_all(format!("{tag} OK NOOP\r\n").as_bytes())
                .await?;
        } else if upper == "LOGOUT" {
            reader
                .get_mut()
                .write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes())
                .await?;
            break;
        } else {
            reader
                .get_mut()
                .write_all(format!("{tag} OK\r\n").as_bytes())
                .await?;
        }
    }
    Ok(())
}

fn uid_matches(uid: u32, spec: &str, all: &[MockMail]) -> bool {
    let max = all.iter().map(|m| m.uid).max().unwrap_or(0);
    if let Some((a, b)) = spec.split_once(':') {
        let start = if a == "*" {
            max
        } else {
            a.parse().unwrap_or(0)
        };
        let end = if b == "*" {
            max
        } else {
            b.parse().unwrap_or(0)
        };
        let (lo, hi) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        uid >= lo && uid <= hi
    } else {
        spec.parse::<u32>().ok() == Some(uid)
    }
}

#[test]
fn full_imap_sync_body_flags_move_and_idle_push() {
    let dir = tempfile::tempdir().unwrap();
    let state = MockState::new();

    // 在独立 tokio 运行时中托管 mock IMAP 服务器。
    let server_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let port = server_rt.block_on(start_mock_imap(Arc::clone(&state)));
    // 保持 mock 服务器运行在后台线程。
    let _server_thread = std::thread::spawn(move || {
        server_rt.block_on(std::future::pending::<()>());
    });

    // 写入账户与加密凭据。
    let mut store = Store::open(dir.path().join("mail.db")).unwrap();
    let acc = store
        .add_account(&Account {
            id: 0,
            display_name: "爱丽丝".into(),
            email: "alice@mock.local".into(),
            login: "alice@mock.local".into(),
            imap: ServerConfig {
                host: "127.0.0.1".into(),
                port,
                security: Security::None,
            },
            smtp: ServerConfig {
                host: "127.0.0.1".into(),
                port,
                security: Security::None,
            },
            auth: AuthMethod::Password,
            signature: String::new(),
        })
        .unwrap();
    let mut vault = Vault::open(dir.path().join("vault.bin")).unwrap();
    vault
        .set(
            acc.id,
            Credential::Password {
                secret: "secret-123".into(),
            },
        )
        .unwrap();
    drop(store);

    let mut cfg = SyncConfig::new(dir.path());
    cfg.io_timeout = Duration::from_secs(5);
    cfg.poll_interval = Duration::from_secs(30);
    cfg.idle_renew = Duration::from_secs(30);
    cfg.backoff_initial = Duration::from_millis(200);

    let engine = SyncEngine::start_with_config(cfg, Arc::new(|| {})).unwrap();

    // 1. 等待首次同步完成并进入 IDLE Listening，且首次同步不触发 NewMail 提醒！
    let mut saw_listening = false;
    let mut saw_initial_new_mail = false;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && !saw_listening {
        for ev in engine.drain_events() {
            match ev {
                SyncEvent::AccountState {
                    state: AccountSyncState::Listening,
                    ..
                } => saw_listening = true,
                SyncEvent::NewMail { .. } => saw_initial_new_mail = true,
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(saw_listening, "同步引擎应进入 IDLE Listening 状态");
    assert!(!saw_initial_new_mail, "首次全量同步不应触发新邮件提醒");
    assert!(
        state.lock().unwrap().id_received,
        "支持 ID 能力时应自动发送 RFC 2971 ID"
    );

    // 验证文件夹（含 Modified UTF-7 中文子文件夹）与首封信头已落入 SQLite。
    let store = Store::open(dir.path().join("mail.db")).unwrap();
    let folders = store.folders_of(acc.id).unwrap();
    assert!(folders.iter().any(|f| f.path == "工作/项目A"));
    let inbox = folders
        .iter()
        .find(|f| f.role == FolderRole::Inbox)
        .unwrap();
    let work = folders.iter().find(|f| f.path == "工作/项目A").unwrap();
    let msgs = store.list_messages(inbox.id, "").unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].subject, "首封测试邮件");
    assert!(
        !store.has_body(msgs[0].id).unwrap(),
        "首次仅拉信头，正文应按需下载"
    );
    let first_msg = msgs[0].clone();

    // 2. 按需拉取正文（验证 GBK + HTML + PDF 附件解析与预览回填）。
    engine.fetch_body(acc.id, inbox.id, first_msg.id, first_msg.uid);
    let mut body_ready = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !body_ready {
        for ev in engine.drain_events() {
            if matches!(ev, SyncEvent::BodyReady { message_id } if message_id == first_msg.id) {
                body_ready = true;
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(body_ready, "按需正文下载应成功完成");
    let body = store.body(first_msg.id).unwrap().unwrap();
    assert!(body.text.as_deref().unwrap().contains("评审 M2 进度"));
    assert!(body.html.as_deref().unwrap().contains("同步测试正文"));
    assert_eq!(body.attachments.len(), 1);
    assert_eq!(body.attachments[0].filename, "plan.pdf");

    // 3. 回写已读与星标标记到远端服务器。
    engine.set_seen(acc.id, inbox.id, first_msg.uid, true);
    engine.set_flagged(acc.id, inbox.id, first_msg.uid, true);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let g = state.lock().unwrap();
        let m = &g.mailboxes["INBOX"].mails[0];
        if m.flags.iter().any(|f| f == r"\Seen") && m.flags.iter().any(|f| f == r"\Flagged") {
            break;
        }
        drop(g);
        std::thread::sleep(Duration::from_millis(30));
    }
    {
        let g = state.lock().unwrap();
        let m = &g.mailboxes["INBOX"].mails[0];
        assert!(m.flags.iter().any(|f| f == r"\Seen"));
        assert!(m.flags.iter().any(|f| f == r"\Flagged"));
    }

    // 4. 在 IDLE 监听状态下向服务器注入一封新邮件，验证实时推送触发增量拉取与 NewMail 事件！
    // 等引擎回到 IDLE Listening。
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let mut ready = false;
        for ev in engine.drain_events() {
            if matches!(
                ev,
                SyncEvent::AccountState {
                    state: AccountSyncState::Listening,
                    ..
                }
            ) {
                ready = true;
            }
        }
        if ready {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    MockState::inject_inbox_mail(&state, "IDLE 实时推送邮件", "刚到达的新邮件正文");
    let mut notified_ids = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && notified_ids.is_empty() {
        for ev in engine.drain_events() {
            if let SyncEvent::NewMail { message_ids, .. } = ev {
                notified_ids = message_ids;
            }
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(
        notified_ids.len(),
        1,
        "IDLE 推送的新未读邮件应触发 NewMail 事件"
    );
    let pushed = store.message(notified_ids[0]).unwrap().unwrap();
    assert_eq!(pushed.subject, "IDLE 实时推送邮件");

    // 5. 移动邮件到「工作/项目A」并验证远端服务器同步移动。
    engine.move_message(acc.id, inbox.id, work.id, first_msg.uid);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !state.lock().unwrap().mailboxes["工作/项目A"]
            .mails
            .is_empty()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(state.lock().unwrap().mailboxes["工作/项目A"].mails.len(), 1);
}
