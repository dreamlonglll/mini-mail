//! mail-server 端到端测试的公共部分：
//! - 可编程的 mock IMAP 服务器（改编自 mail-core `tests/imap_sync.rs`，另外记录收到的命令、
//!   支持 CREATE / RENAME / DELETE、可让下一条 STORE / CREATE 被拒绝）；
//! - mock SMTP 服务器（记录信封与正文，可让 DATA 之后一直不回确认）；
//! - mock 图床（HTTP，返回图片或网页）；
//! - [`Relay`]：真实监听端口的 mail-server（明文 HTTP、回环地址），客户端用 mail-core 的
//!   `RelayTransport` 与 proto 结构访问；[`Mirror`] 按变更流在内存里维护一份客户端视角的数据。
//!
//! 全部只连本机回环地址，客户端绕过代理，不访问外网。

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use mail_core::imap::{decode_mutf7, encode_mutf7};
use mail_core::model::{AccountId, AuthMethod, Security, ServerConfig};
use mail_core::relay::proto::{
    AccountBundle, AccountImportResponse, BundledAccount, ChangeBatch, FolderChange,
    FolderSnapshot, MessageChange, MessageSnapshot, PairRequest, PairResponse, Scope, ServerEvent,
    endpoint,
};
use mail_core::relay::transport::RelayTransport;
use mail_core::vault::Credential;
use mail_server::api::{AppConfig, AppState, ServiceOptions};
use mail_server::db::{PairingGrant, ServerDb};
use mail_server::paths::ServerPaths;
use mail_server::{now_unix, pairing, server};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, oneshot};
use tokio::task::JoinHandle;

/// 单次请求的超时。
pub const TIMEOUT: Duration = Duration::from_secs(40);
/// mock 账户的 IMAP 密码。
pub const PASSWORD: &str = "secret-123";

// ---------------------------------------------------------------------------
// mock IMAP
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct MockMail {
    pub uid: u32,
    pub flags: Vec<String>,
    pub raw: Vec<u8>,
}

pub struct MockMailbox {
    pub uidvalidity: u32,
    pub next_uid: u32,
    pub flags: Vec<String>,
    pub mails: Vec<MockMail>,
}

pub struct MockImap {
    pub login_attempts: usize,
    /// 有值时下一条 STORE / MOVE / CREATE 回 `NO <原因>`（只生效一次）。
    pub reject_store_once: Option<String>,
    pub reject_move_once: Option<String>,
    pub reject_create_once: Option<String>,
    pub append_count: usize,
    pub mailboxes: HashMap<String, MockMailbox>,
    /// 收到的全部命令（不含标签），按收到的顺序。
    pub commands: Vec<String>,
    push_tx: broadcast::Sender<String>,
}

/// 一封纯文本邮件。
pub fn make_plain_mail(msg_id: &str, from: &str, subject: &str, body: &str) -> Vec<u8> {
    format!(
        "Message-ID: <{msg_id}>\r\n\
         From: {from}\r\n\
         To: alice@mock.local\r\n\
         Date: Sat, 12 Dec 2026 11:00:00 +0800\r\n\
         Subject: =?UTF-8?B?{}?=\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         \r\n\
         {body}\r\n",
        STANDARD.encode(subject),
    )
    .into_bytes()
}

impl MockImap {
    /// 收件箱里有 `inbox_mails` 封信（UID 1..=n，主题「第 n 封」），另有「已发送」「已删除」
    /// 和带两封信的「工作/项目A」。
    pub fn new(inbox_mails: u32) -> Arc<Mutex<MockImap>> {
        let (push_tx, _) = broadcast::channel(16);
        let mut mailboxes = HashMap::new();
        let inbox = (1..=inbox_mails)
            .map(|uid| MockMail {
                uid,
                flags: Vec::new(),
                raw: make_plain_mail(
                    &format!("in{uid}@mock.local"),
                    "Han <han@example.com>",
                    &format!("第 {uid} 封"),
                    &format!("收件箱正文 {uid} keyword{uid}"),
                ),
            })
            .collect();
        mailboxes.insert(
            "INBOX".to_owned(),
            MockMailbox {
                uidvalidity: 1001,
                next_uid: inbox_mails + 1,
                flags: vec![r"\HasNoChildren".into()],
                mails: inbox,
            },
        );
        mailboxes.insert(
            "Sent Messages".to_owned(),
            MockMailbox {
                uidvalidity: 1002,
                next_uid: 1,
                flags: vec![r"\HasNoChildren".into(), r"\Sent".into()],
                mails: Vec::new(),
            },
        );
        mailboxes.insert(
            "Deleted Messages".to_owned(),
            MockMailbox {
                uidvalidity: 1003,
                next_uid: 1,
                flags: vec![r"\HasNoChildren".into(), r"\Trash".into()],
                mails: Vec::new(),
            },
        );
        mailboxes.insert(
            "工作/项目A".to_owned(),
            MockMailbox {
                uidvalidity: 1004,
                next_uid: 3,
                flags: vec![r"\HasNoChildren".into()],
                mails: (1..=2)
                    .map(|uid| MockMail {
                        uid,
                        flags: vec![r"\Seen".into()],
                        raw: make_plain_mail(
                            &format!("pa{uid}@mock.local"),
                            "Li <li@example.com>",
                            &format!("项目A 第 {uid} 封"),
                            "项目周报",
                        ),
                    })
                    .collect(),
            },
        );
        Arc::new(Mutex::new(MockImap {
            login_attempts: 0,
            reject_store_once: None,
            reject_move_once: None,
            reject_create_once: None,
            append_count: 0,
            mailboxes,
            commands: Vec::new(),
            push_tx,
        }))
    }

    /// 往收件箱放一封新信，并通过 IDLE 推送 EXISTS。返回新 UID。
    pub fn inject_inbox_mail(state: &Arc<Mutex<MockImap>>, subject: &str, body: &str) -> u32 {
        let mut guard = state.lock().unwrap();
        let inbox = guard.mailboxes.get_mut("INBOX").unwrap();
        let uid = inbox.next_uid;
        inbox.next_uid += 1;
        inbox.mails.push(MockMail {
            uid,
            flags: Vec::new(),
            raw: make_plain_mail(
                &format!("push{uid}@mock.local"),
                "Push <push@example.com>",
                subject,
                body,
            ),
        });
        let count = inbox.mails.len();
        let _ = guard.push_tx.send(format!("* {count} EXISTS\r\n"));
        uid
    }

    /// 替换某封信的原文（例如换成一封大邮件）。
    pub fn set_raw(state: &Arc<Mutex<MockImap>>, folder: &str, uid: u32, raw: Vec<u8>) {
        let mut guard = state.lock().unwrap();
        let mail = guard
            .mailboxes
            .get_mut(folder)
            .unwrap()
            .mails
            .iter_mut()
            .find(|m| m.uid == uid)
            .unwrap();
        mail.raw = raw;
    }

    pub fn raw_of(state: &Arc<Mutex<MockImap>>, folder: &str, uid: u32) -> Vec<u8> {
        let guard = state.lock().unwrap();
        guard.mailboxes[folder]
            .mails
            .iter()
            .find(|m| m.uid == uid)
            .unwrap()
            .raw
            .clone()
    }

    pub fn flags_of(state: &Arc<Mutex<MockImap>>, folder: &str, uid: u32) -> Option<Vec<String>> {
        let guard = state.lock().unwrap();
        guard
            .mailboxes
            .get(folder)?
            .mails
            .iter()
            .find(|m| m.uid == uid)
            .map(|m| m.flags.clone())
    }

    pub fn uids_of(state: &Arc<Mutex<MockImap>>, folder: &str) -> Vec<u32> {
        let guard = state.lock().unwrap();
        guard
            .mailboxes
            .get(folder)
            .map(|mb| mb.mails.iter().map(|m| m.uid).collect())
            .unwrap_or_default()
    }

    /// 以 `prefix` 开头（不区分大小写）的命令条数。
    pub fn count_commands(state: &Arc<Mutex<MockImap>>, prefix: &str) -> usize {
        let prefix = prefix.to_ascii_uppercase();
        state
            .lock()
            .unwrap()
            .commands
            .iter()
            .filter(|c| c.to_ascii_uppercase().starts_with(&prefix))
            .count()
    }

    pub fn logins(state: &Arc<Mutex<MockImap>>) -> usize {
        state.lock().unwrap().login_attempts
    }
}

/// 在独立线程的运行时上启动 mock IMAP，返回端口。
pub fn spawn_mock_imap(state: Arc<Mutex<MockImap>>) -> u16 {
    spawn_on_own_runtime(move |listener| async move {
        while let Ok((stream, _)) = listener.accept().await {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                let _ = handle_imap_client(stream, state).await;
            });
        }
    })
}

/// 在一个独立线程的单线程运行时里绑定回环端口并运行 `serve`。
fn spawn_on_own_runtime<F, Fut>(serve: F) -> u16
where
    F: FnOnce(TcpListener) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    let (port_tx, port_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            port_tx.send(listener.local_addr().unwrap().port()).unwrap();
            serve(listener).await;
        });
    });
    port_rx.recv().unwrap()
}

async fn handle_imap_client(stream: TcpStream, state: Arc<Mutex<MockImap>>) -> anyhow::Result<()> {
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
        state.lock().unwrap().commands.push(rest.to_owned());

        if upper.starts_with("LOGIN ") {
            state.lock().unwrap().login_attempts += 1;
            write(&mut reader, &format!("{tag} OK LOGIN completed\r\n")).await?;
        } else if upper == "CAPABILITY" {
            write(
                &mut reader,
                &format!(
                    "* CAPABILITY IMAP4rev1 IDLE MOVE UIDPLUS ID SPECIAL-USE\r\n{tag} OK CAPABILITY completed\r\n"
                ),
            )
            .await?;
        } else if upper.starts_with("ID ") {
            write(
                &mut reader,
                &format!("* ID NIL\r\n{tag} OK ID completed\r\n"),
            )
            .await?;
        } else if upper.starts_with("LIST ") {
            let lines: Vec<String> = {
                let g = state.lock().unwrap();
                g.mailboxes
                    .iter()
                    .map(|(name, mb)| {
                        format!(
                            "* LIST ({}) \"/\" \"{}\"\r\n",
                            mb.flags.join(" "),
                            encode_mutf7(name)
                        )
                    })
                    .collect()
            };
            for l in lines {
                write(&mut reader, &l).await?;
            }
            write(&mut reader, &format!("{tag} OK LIST completed\r\n")).await?;
        } else if upper.starts_with("STATUS ") {
            let (mbox_raw, _) = split_imap_mailbox(rest[7..].trim());
            let path = decode_mutf7(&mbox_raw);
            let resp = {
                let g = state.lock().unwrap();
                match g.mailboxes.get(&path) {
                    Some(mb) => {
                        let unseen = mb.mails.iter().filter(|m| !is_seen(m)).count();
                        format!(
                            "* STATUS \"{mbox_raw}\" (MESSAGES {} UNSEEN {unseen} UIDVALIDITY {} UIDNEXT {})\r\n{tag} OK STATUS completed\r\n",
                            mb.mails.len(),
                            mb.uidvalidity,
                            mb.next_uid
                        )
                    }
                    None => format!("{tag} NO Mailbox not found\r\n"),
                }
            };
            write(&mut reader, &resp).await?;
        } else if upper.starts_with("SELECT ") || upper.starts_with("EXAMINE ") {
            let arg = rest
                .split_once(' ')
                .map_or("", |(_, a)| a)
                .trim()
                .trim_matches('"');
            let path = decode_mutf7(arg);
            let resp = {
                let g = state.lock().unwrap();
                match g.mailboxes.get(&path) {
                    Some(mb) => format!(
                        "* {} EXISTS\r\n* OK [UIDVALIDITY {}] ok\r\n* OK [UIDNEXT {}] ok\r\n{tag} OK SELECT completed\r\n",
                        mb.mails.len(),
                        mb.uidvalidity,
                        mb.next_uid
                    ),
                    None => format!("{tag} NO Mailbox not found\r\n"),
                }
            };
            if resp.contains(" OK SELECT") {
                selected = path;
            }
            write(&mut reader, &resp).await?;
        } else if upper.starts_with("UID SEARCH ") {
            let criteria = rest[11..].trim();
            let crit_upper = criteria.to_ascii_uppercase();
            let uids: Vec<String> = if crit_upper == "ALL" {
                select_uids(&state, &selected, |_| true)
            } else if crit_upper == "UNSEEN" {
                select_uids(&state, &selected, |m| !is_seen(m))
            } else if let Some(range) = crit_upper.strip_prefix("UID ") {
                let range = range.trim().to_owned();
                let all = {
                    let g = state.lock().unwrap();
                    g.mailboxes
                        .get(&selected)
                        .map(|mb| mb.mails.clone())
                        .unwrap_or_default()
                };
                all.iter()
                    .filter(|m| uid_matches(m.uid, &range, &all))
                    .map(|m| m.uid.to_string())
                    .collect()
            } else if crit_upper.starts_with("HEADER MESSAGE-ID ") {
                let needle = criteria[18..].trim().trim_matches('"').to_ascii_lowercase();
                select_uids(&state, &selected, |m| {
                    String::from_utf8_lossy(&m.raw)
                        .to_ascii_lowercase()
                        .contains(&needle)
                })
            } else if crit_upper.starts_with("TEXT ") {
                let needle = criteria[5..].trim().trim_matches('"').to_ascii_lowercase();
                select_uids(&state, &selected, |m| {
                    String::from_utf8_lossy(&m.raw)
                        .to_ascii_lowercase()
                        .contains(&needle)
                })
            } else if crit_upper.starts_with("CHARSET UTF-8 TEXT {") {
                let lit_len: usize = criteria
                    .rsplit_once('{')
                    .and_then(|(_, s)| s.strip_suffix('}'))
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                write(&mut reader, "+ ready\r\n").await?;
                let mut qbuf = vec![0u8; lit_len];
                reader.read_exact(&mut qbuf).await?;
                let mut tail = String::new();
                let _ = reader.read_line(&mut tail).await?;
                let needle = String::from_utf8_lossy(&qbuf).to_lowercase();
                select_uids(&state, &selected, |m| {
                    let (hdr, body, _) = mail_core::mime::parse_message(&m.raw);
                    hdr.subject.to_lowercase().contains(&needle)
                        || body
                            .text
                            .as_deref()
                            .unwrap_or("")
                            .to_lowercase()
                            .contains(&needle)
                })
            } else {
                Vec::new()
            };
            write(
                &mut reader,
                &format!(
                    "* SEARCH {}\r\n{tag} OK SEARCH completed\r\n",
                    uids.join(" ")
                ),
            )
            .await?;
        } else if upper.starts_with("FETCH ") {
            let body = &rest[6..];
            let (seq_spec, what) = body.split_once(' ').unwrap_or((body, ""));
            let matched: Vec<(usize, MockMail)> = {
                let g = state.lock().unwrap();
                g.mailboxes
                    .get(&selected)
                    .map(|mb| {
                        mb.mails
                            .iter()
                            .enumerate()
                            .filter(|(i, _)| seq_matches(i + 1, seq_spec, mb.mails.len()))
                            .map(|(i, m)| (i + 1, m.clone()))
                            .collect()
                    })
                    .unwrap_or_default()
            };
            write_fetch_matches(&mut reader, &matched, what).await?;
            write(&mut reader, &format!("{tag} OK FETCH completed\r\n")).await?;
        } else if upper.starts_with("UID FETCH ") {
            let body = &rest[10..];
            let (uid_spec, what) = body.split_once(' ').unwrap_or((body, ""));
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
            write_fetch_matches(&mut reader, &matched, what).await?;
            write(&mut reader, &format!("{tag} OK FETCH completed\r\n")).await?;
        } else if upper.starts_with("UID STORE ") {
            let reject = state.lock().unwrap().reject_store_once.take();
            if let Some(reason) = reject {
                write(&mut reader, &format!("{tag} NO {reason}\r\n")).await?;
                continue;
            }
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() >= 5 {
                let uid_spec = parts[2];
                let add = parts[3].starts_with('+');
                let flag = parts[4].trim_matches(&['(', ')'][..]).to_owned();
                let mut g = state.lock().unwrap();
                if let Some(mb) = g.mailboxes.get_mut(&selected) {
                    let snapshot = mb.mails.clone();
                    for m in &mut mb.mails {
                        if uid_matches(m.uid, uid_spec, &snapshot) {
                            if add {
                                if !m.flags.contains(&flag) {
                                    m.flags.push(flag.clone());
                                }
                            } else {
                                m.flags.retain(|f| f != &flag);
                            }
                        }
                    }
                }
            }
            write(&mut reader, &format!("{tag} OK STORE completed\r\n")).await?;
        } else if upper.starts_with("UID MOVE ") {
            let reject = state.lock().unwrap().reject_move_once.take();
            if let Some(reason) = reject {
                write(&mut reader, &format!("{tag} NO {reason}\r\n")).await?;
                continue;
            }
            let rem = rest[9..].trim();
            let mut copyuid = String::new();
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
                    let new_uid = target.next_uid;
                    mail.uid = new_uid;
                    target.next_uid += 1;
                    copyuid = format!("[COPYUID {} {uid} {new_uid}] ", target.uidvalidity);
                    target.mails.push(mail);
                }
            }
            write(
                &mut reader,
                &format!("{tag} OK {copyuid}MOVE completed\r\n"),
            )
            .await?;
        } else if upper.starts_with("UID EXPUNGE ") || upper == "EXPUNGE" {
            {
                let mut g = state.lock().unwrap();
                if let Some(mb) = g.mailboxes.get_mut(&selected) {
                    mb.mails
                        .retain(|m| !m.flags.iter().any(|f| f == r"\Deleted"));
                }
            }
            write(&mut reader, &format!("{tag} OK EXPUNGE completed\r\n")).await?;
        } else if upper.starts_with("APPEND ") {
            let (mbox_raw, tail) = split_imap_mailbox(rest[7..].trim());
            let path = decode_mutf7(&mbox_raw);
            let lit_len: usize = tail
                .rsplit_once('{')
                .and_then(|(_, s)| s.strip_suffix('}'))
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            write(&mut reader, "+ go ahead\r\n").await?;
            let mut raw = vec![0u8; lit_len];
            reader.read_exact(&mut raw).await?;
            let mut crlf = String::new();
            let _ = reader.read_line(&mut crlf).await?;
            let appenduid = {
                let mut g = state.lock().unwrap();
                g.append_count += 1;
                match g.mailboxes.get_mut(&path) {
                    Some(mb) => {
                        let uid = mb.next_uid;
                        mb.next_uid += 1;
                        mb.mails.push(MockMail {
                            uid,
                            flags: vec![r"\Seen".into()],
                            raw,
                        });
                        format!("[APPENDUID {} {uid}] ", mb.uidvalidity)
                    }
                    None => String::new(),
                }
            };
            write(
                &mut reader,
                &format!("{tag} OK {appenduid}APPEND completed\r\n"),
            )
            .await?;
        } else if upper.starts_with("CREATE ") {
            let path = decode_mutf7(rest[7..].trim().trim_matches('"'));
            let reject = state.lock().unwrap().reject_create_once.take();
            if let Some(reason) = reject {
                write(&mut reader, &format!("{tag} NO {reason}\r\n")).await?;
                continue;
            }
            {
                let mut g = state.lock().unwrap();
                let next_uv = 2000 + g.mailboxes.len() as u32;
                g.mailboxes.entry(path).or_insert(MockMailbox {
                    uidvalidity: next_uv,
                    next_uid: 1,
                    flags: vec![r"\HasNoChildren".into()],
                    mails: Vec::new(),
                });
            }
            write(&mut reader, &format!("{tag} OK CREATE completed\r\n")).await?;
        } else if upper.starts_with("DELETE ") {
            let path = decode_mutf7(rest[7..].trim().trim_matches('"'));
            state.lock().unwrap().mailboxes.remove(&path);
            write(&mut reader, &format!("{tag} OK DELETE completed\r\n")).await?;
        } else if upper.starts_with("RENAME ") {
            let (old_raw, tail) = split_imap_mailbox(rest[7..].trim());
            let (new_raw, _) = split_imap_mailbox(tail);
            let (old, new) = (decode_mutf7(&old_raw), decode_mutf7(&new_raw));
            {
                let mut g = state.lock().unwrap();
                if let Some(mb) = g.mailboxes.remove(&old) {
                    g.mailboxes.insert(new, mb);
                }
            }
            write(&mut reader, &format!("{tag} OK RENAME completed\r\n")).await?;
        } else if upper == "IDLE" {
            write(&mut reader, "+ idling\r\n").await?;
            let mut rx = state.lock().unwrap().push_tx.subscribe();
            let mut done_line = String::new();
            loop {
                tokio::select! {
                    push = rx.recv() => {
                        if let Ok(msg) = push {
                            write(&mut reader, &msg).await?;
                        }
                    }
                    read = reader.read_line(&mut done_line) => {
                        let _ = read;
                        break;
                    }
                }
            }
            write(&mut reader, &format!("{tag} OK IDLE terminated\r\n")).await?;
        } else if upper == "LOGOUT" {
            write(&mut reader, &format!("* BYE\r\n{tag} OK LOGOUT\r\n")).await?;
            break;
        } else {
            write(&mut reader, &format!("{tag} OK\r\n")).await?;
        }
    }
    Ok(())
}

async fn write(reader: &mut BufReader<TcpStream>, text: &str) -> std::io::Result<()> {
    reader.get_mut().write_all(text.as_bytes()).await
}

fn is_seen(mail: &MockMail) -> bool {
    mail.flags.iter().any(|f| f.eq_ignore_ascii_case(r"\Seen"))
}

fn select_uids(
    state: &Arc<Mutex<MockImap>>,
    folder: &str,
    keep: impl Fn(&MockMail) -> bool,
) -> Vec<String> {
    let g = state.lock().unwrap();
    g.mailboxes
        .get(folder)
        .map(|mb| {
            mb.mails
                .iter()
                .filter(|m| keep(m))
                .map(|m| m.uid.to_string())
                .collect()
        })
        .unwrap_or_default()
}

async fn write_fetch_matches(
    reader: &mut BufReader<TcpStream>,
    matched: &[(usize, MockMail)],
    what: &str,
) -> anyhow::Result<()> {
    let what_upper = what.to_ascii_uppercase();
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
                .map_or(m.raw.len(), |p| p + 4);
            let hdr = &m.raw[..hdr_end];
            let prefix = format!(
                "* {seq} FETCH (UID {} FLAGS ({flags}) RFC822.SIZE {} INTERNALDATE \"12-Dec-2026 10:00:00 +0800\" BODY[HEADER.FIELDS (MESSAGE-ID SUBJECT FROM REPLY-TO TO CC DATE CONTENT-TYPE IN-REPLY-TO REFERENCES AUTHENTICATION-RESULTS)] {{{}}}\r\n",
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
    Ok(())
}

fn split_imap_mailbox(s: &str) -> (String, &str) {
    if let Some(rest) = s.strip_prefix('"')
        && let Some(end) = rest.find('"')
    {
        return (rest[..end].to_owned(), rest[end + 1..].trim());
    }
    match s.split_once(' ') {
        Some((m, tail)) => (m.to_owned(), tail.trim()),
        None => (s.to_owned(), ""),
    }
}

fn seq_matches(seq: usize, spec: &str, total: usize) -> bool {
    spec.split(',').any(|part| match part.split_once(':') {
        Some((a, b)) => {
            let parse = |s: &str| {
                if s == "*" {
                    total
                } else {
                    s.parse().unwrap_or(0)
                }
            };
            let (start, end) = (parse(a), parse(b));
            (start.min(end)..=start.max(end)).contains(&seq)
        }
        None => part.parse::<usize>().ok() == Some(seq),
    })
}

fn uid_matches(uid: u32, spec: &str, all: &[MockMail]) -> bool {
    let max = all.iter().map(|m| m.uid).max().unwrap_or(0);
    spec.split(',').any(|part| match part.split_once(':') {
        Some((a, b)) => {
            let parse = |s: &str| {
                if s == "*" {
                    max
                } else {
                    s.parse().unwrap_or(0)
                }
            };
            let (start, end) = (parse(a), parse(b));
            (start.min(end)..=start.max(end)).contains(&uid)
        }
        None => part.parse::<u32>().ok() == Some(uid),
    })
}

// ---------------------------------------------------------------------------
// mock SMTP
// ---------------------------------------------------------------------------

/// 一次完整的 SMTP 投递。
#[derive(Clone, Debug, Default)]
pub struct SmtpDelivery {
    pub mail_from: String,
    pub rcpt_to: Vec<String>,
    pub data: String,
}

#[derive(Default)]
pub struct MockSmtp {
    pub deliveries: Vec<SmtpDelivery>,
    /// 为真时收完正文后不回确认（模拟「可能已发送」）。
    pub stall_after_data: bool,
    /// 为真时拒绝全部收件人。
    pub reject_rcpt: bool,
}

pub fn spawn_mock_smtp(state: Arc<Mutex<MockSmtp>>) -> u16 {
    spawn_on_own_runtime(move |listener| async move {
        while let Ok((stream, _)) = listener.accept().await {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                let _ = handle_smtp_client(stream, state).await;
            });
        }
    })
}

async fn handle_smtp_client(stream: TcpStream, state: Arc<Mutex<MockSmtp>>) -> anyhow::Result<()> {
    let mut reader = BufReader::new(stream);
    write(&mut reader, "220 mock-smtp ready\r\n").await?;
    let mut current = SmtpDelivery::default();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            break;
        }
        let trimmed = line.trim().to_owned();
        let upper = trimmed.to_ascii_uppercase();
        if upper.starts_with("EHLO") {
            write(&mut reader, "250-mock\r\n250 AUTH PLAIN LOGIN\r\n").await?;
        } else if upper.starts_with("AUTH PLAIN") {
            write(&mut reader, "235 2.7.0 Auth OK\r\n").await?;
        } else if upper.starts_with("MAIL FROM:") {
            current = SmtpDelivery {
                mail_from: trimmed[10..].trim().to_owned(),
                ..SmtpDelivery::default()
            };
            write(&mut reader, "250 OK\r\n").await?;
        } else if upper.starts_with("RCPT TO:") {
            if state.lock().unwrap().reject_rcpt {
                write(&mut reader, "550 No such user\r\n").await?;
            } else {
                current.rcpt_to.push(trimmed[8..].trim().to_owned());
                write(&mut reader, "250 OK\r\n").await?;
            }
        } else if upper == "DATA" {
            write(&mut reader, "354 End data with <CR><LF>.<CR><LF>\r\n").await?;
            loop {
                let mut data_line = String::new();
                if reader.read_line(&mut data_line).await? == 0 || data_line == ".\r\n" {
                    break;
                }
                current.data.push_str(&data_line);
            }
            let stall = {
                let mut guard = state.lock().unwrap();
                guard.deliveries.push(current.clone());
                guard.stall_after_data
            };
            if stall {
                tokio::time::sleep(Duration::from_secs(30)).await;
                break;
            }
            write(&mut reader, "250 2.0.0 Queued\r\n").await?;
        } else if upper == "QUIT" {
            write(&mut reader, "221 Bye\r\n").await?;
            break;
        } else {
            write(&mut reader, "250 OK\r\n").await?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// mock 图床
// ---------------------------------------------------------------------------

/// 假 PNG 图片内容。
pub const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nmock-image";

/// `/pic.png` 返回图片，`/page` 返回网页，其它 404。
pub fn spawn_mock_image_host() -> u16 {
    spawn_on_own_runtime(|listener| async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let (content_type, body): (&str, &[u8]) = if request.starts_with("GET /pic.png ") {
                    ("image/png", PNG_BYTES)
                } else if request.starts_with("GET /page ") {
                    ("text/html; charset=utf-8", b"<html>not an image</html>")
                } else {
                    let _ = stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    return;
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(body).await;
            });
        }
    })
}

// ---------------------------------------------------------------------------
// 原始 HTTP（需要看响应头时用）
// ---------------------------------------------------------------------------

/// 一次原始 HTTP 请求的响应。
pub struct RawResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RawResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// 发一个 HTTP/1.1 请求（`Connection: close`）并读完响应。只处理带 Content-Length 的响应。
pub async fn raw_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> RawResponse {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    request.push_str("\r\n");
    if let Some(body) = body {
        request.push_str(body);
    }
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    tokio::time::timeout(TIMEOUT, stream.read_to_end(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("响应缺少头部结束标记");
    let head = String::from_utf8_lossy(&buf[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect();
    RawResponse {
        status,
        headers,
        body: buf[split + 4..].to_vec(),
    }
}

// ---------------------------------------------------------------------------
// 服务端与客户端
// ---------------------------------------------------------------------------

/// 测试用的运行参数：超时短、核对账户频繁、不定期同步其它文件夹。
pub fn test_options() -> ServiceOptions {
    let mut options = ServiceOptions::default();
    options.sync.io_timeout = Duration::from_secs(5);
    options.sync.poll_interval = Duration::from_secs(30);
    options.sync.idle_renew = Duration::from_secs(30);
    options.sync.backoff_initial = Duration::from_millis(120);
    options.sync.backoff_max = Duration::from_millis(800);
    options.sync.backoff_reset_after = Duration::from_millis(100);
    options.sync.initial_fetch_limit = 100;
    options.older_wait = Duration::from_secs(15);
    options.search_wait = Duration::from_secs(15);
    options.account_scan_interval = Duration::from_millis(200);
    options.folder_sweep_interval = None;
    options.smtp_timeout = Duration::from_secs(5);
    options
}

/// 一台真实监听回环端口的 mail-server，连着 mock IMAP / SMTP。
pub struct Relay {
    pub dir: tempfile::TempDir,
    pub imap: Arc<Mutex<MockImap>>,
    pub imap_port: u16,
    pub smtp: Arc<Mutex<MockSmtp>>,
    pub smtp_port: u16,
    pub state: AppState,
    pub addr: SocketAddr,
    pub base_url: String,
    stop: Option<oneshot::Sender<()>>,
    server: Option<JoinHandle<anyhow::Result<()>>>,
}

impl Relay {
    /// 启动服务（含同步引擎）。还没有账户，用 [`Relay::import_account`] 导入。
    pub async fn start(imap: Arc<Mutex<MockImap>>, options: ServiceOptions) -> Relay {
        let dir = tempfile::tempdir().unwrap();
        let imap_port = spawn_mock_imap(Arc::clone(&imap));
        let smtp = Arc::new(Mutex::new(MockSmtp::default()));
        let smtp_port = spawn_mock_smtp(Arc::clone(&smtp));
        let paths = ServerPaths::new(dir.path());
        let db = ServerDb::open(&paths.server_db()).unwrap();
        let state = AppState::with_options(
            AppConfig {
                paths,
                server_name: "测试中转".into(),
                trust_forwarded: false,
            },
            db,
            options,
        )
        .unwrap();
        state.start_engine().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(server::run_on(listener, state.clone(), None, async move {
            let _ = stopped.await;
        }));
        Relay {
            dir,
            imap,
            imap_port,
            smtp,
            smtp_port,
            state,
            addr,
            base_url: format!("http://{addr}"),
            stop: Some(stop),
            server: Some(server),
        }
    }

    /// 配对一台设备，返回带令牌的客户端。
    pub async fn client(
        &self,
        scopes: &[Scope],
        accounts: Option<Vec<AccountId>>,
    ) -> RelayTransport {
        let grant = PairingGrant {
            device_name: "测试设备".into(),
            scopes: scopes.to_vec(),
            allowed_accounts: accounts,
        };
        let issued = pairing::issue_code(
            &self.state.lock_db(),
            &grant,
            pairing::DEFAULT_TTL,
            now_unix(),
        )
        .unwrap();
        let mut client = RelayTransport::new(&self.base_url, None, None)
            .unwrap()
            .bypass_proxy(true);
        let paired: PairResponse = client
            .post_json(
                endpoint::PAIR,
                &PairRequest {
                    code: issued.code,
                    device_name: "测试设备".into(),
                    platform: "test".into(),
                },
                TIMEOUT,
            )
            .await
            .unwrap();
        client.set_token(Some(paired.token.expose().to_owned()));
        client
    }

    /// 指向 mock IMAP / SMTP 的导入包。
    pub fn bundle(&self, email: &str) -> AccountBundle {
        AccountBundle::new(vec![self.bundled(email)])
    }

    pub fn bundled(&self, email: &str) -> BundledAccount {
        let server = |port| ServerConfig {
            host: "127.0.0.1".into(),
            port,
            security: Security::None,
        };
        BundledAccount {
            display_name: "爱丽丝".into(),
            email: email.into(),
            login: email.into(),
            imap: server(self.imap_port),
            smtp: server(self.smtp_port),
            auth: AuthMethod::Password,
            signature: "签名".into(),
            note: String::new(),
            credential: Some(Credential::Password {
                secret: PASSWORD.into(),
            }),
        }
    }

    /// 经管理接口导入一个账户，返回它的 id。
    pub async fn import_account(&self, admin: &RelayTransport, email: &str) -> AccountId {
        let response: AccountImportResponse = admin
            .post_json(endpoint::ADMIN_ACCOUNTS, &self.bundle(email), TIMEOUT)
            .await
            .unwrap();
        assert_eq!(response.imported.len(), 1);
        response.imported[0].account.id
    }

    /// 停止服务并等它退出。
    pub async fn shutdown(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(server) = self.server.take() {
            tokio::time::timeout(TIMEOUT, server)
                .await
                .expect("服务应在超时前退出")
                .unwrap()
                .unwrap();
        }
    }
}

/// 轮询直到条件成立或超时。
pub async fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut cond: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    cond()
}

/// 按变更流在内存里维护的客户端视角数据。
#[derive(Default)]
pub struct Mirror {
    pub cursor: i64,
    pub epoch: Option<String>,
    pub resets: usize,
    pub folders: BTreeMap<(AccountId, String), FolderSnapshot>,
    pub messages: BTreeMap<(AccountId, String, u32), MessageSnapshot>,
    pub events: Vec<ServerEvent>,
}

impl Mirror {
    /// 拉一批变更并应用；`wait` 是长轮询秒数。
    pub async fn poll(&mut self, client: &RelayTransport, wait: u32) -> ChangeBatch {
        let since = self.cursor.to_string();
        let wait = wait.to_string();
        let batch: ChangeBatch = client
            .get_json(
                endpoint::CHANGES,
                &[("since", since.as_str()), ("wait", wait.as_str())],
                TIMEOUT,
            )
            .await
            .unwrap();
        self.apply(batch.clone());
        batch
    }

    pub fn apply(&mut self, batch: ChangeBatch) {
        if batch.reset {
            self.resets += 1;
            self.folders.clear();
            self.messages.clear();
        }
        self.epoch = Some(batch.epoch);
        self.cursor = batch.next;
        for change in batch.folders {
            match change {
                FolderChange::Upsert(folder) => {
                    self.folders
                        .insert((folder.account, folder.path.clone()), folder);
                }
                FolderChange::Delete(locator) => {
                    self.folders
                        .remove(&(locator.account, locator.path.clone()));
                    self.messages
                        .retain(|(a, f, _), _| !(*a == locator.account && *f == locator.path));
                }
            }
        }
        for change in batch.messages {
            match change {
                MessageChange::Upsert(message) => {
                    self.messages.insert(
                        (message.account, message.folder.clone(), message.uid),
                        message,
                    );
                }
                MessageChange::Delete(locator) => {
                    self.messages
                        .remove(&(locator.account, locator.folder.clone(), locator.uid));
                }
            }
        }
        self.events.extend(batch.events);
    }

    /// 一直拉（每次最多挂 2 秒），直到条件成立或超时。
    pub async fn sync_until<F: Fn(&Mirror) -> bool>(
        &mut self,
        client: &RelayTransport,
        timeout: Duration,
        cond: F,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if cond(self) {
                return true;
            }
            self.poll(client, 2).await;
        }
        cond(self)
    }

    pub fn message(&self, account: AccountId, folder: &str, uid: u32) -> Option<&MessageSnapshot> {
        self.messages.get(&(account, folder.to_owned(), uid))
    }

    pub fn folder_uids(&self, account: AccountId, folder: &str) -> Vec<u32> {
        self.messages
            .keys()
            .filter(|(a, f, _)| *a == account && f == folder)
            .map(|(_, _, uid)| *uid)
            .collect()
    }
}
