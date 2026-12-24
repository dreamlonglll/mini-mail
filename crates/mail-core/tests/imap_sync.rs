//! 端到端 IMAP 协议与同步引擎集成测试：
//! 用可编程的本地异步 mock IMAP 服务器验证：
//! 1. 完整文件夹同步、Modified UTF-7、UID+UIDVALIDITY 增量拉信头、按需取正文、标记/移动与 IDLE 实时推送；
//! 2. 乐观删除/移动后再同步目标/已删除文件夹：占位行不污染 max_uid、无 UID 撞号、COPYUID 正确回填；
//! 3. 离线持久化 `pending_ops` 重连后重放、服务器返回 `NO` 时单条回滚且不拆断连接（含彻底删除恢复快照）；
//! 4. `UIDVALIDITY` 变化清空重拉，并拒绝指向旧 `UIDVALIDITY` 的陈旧待办操作；
//! 5. 认证失败停止死循环重试（进入 `AuthFailed`），以及 `* BYE` 断开原因透出；
//! 6. IDLE 超时重续、非收件箱 `STATUS` 检测、`load_older` 历史回填、`search_remote` 服务端搜索与 `APPEND` 去重。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use mail_core::imap::{decode_mutf7, encode_mutf7};
use mail_core::model::{
    Account, AccountSource, AuthMethod, FolderRole, MessageBody, Security, ServerConfig,
};
use mail_core::store::Store;
use mail_core::sync::{AccountSyncState, SyncConfig, SyncEngine, SyncEvent};
use mail_core::vault::{Credential, Vault};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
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
    login_attempts: usize,
    reject_login: Option<String>,
    reject_store_once: Option<String>,
    reject_expunge_once: Option<String>,
    emit_copyuid: bool,
    append_count: usize,
    mailboxes: HashMap<String, MockMailbox>,
    push_tx: broadcast::Sender<String>,
}

fn make_plain_mail(msg_id: &str, from: &str, subject: &str, body: &str) -> Vec<u8> {
    format!(
        "Message-ID: <{msg_id}>\r\n\
         From: {from}\r\n\
         To: alice@mock.local\r\n\
         Date: Sat, 12 Dec 2026 11:00:00 +0800\r\n\
         Subject: =?UTF-8?B?{}?=\r\n\
         Authentication-Results: mx.mock.local; dmarc=pass header.from=example.com\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         \r\n\
         {body}\r\n",
        STANDARD.encode(subject),
    )
    .into_bytes()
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
            login_attempts: 0,
            reject_login: None,
            reject_store_once: None,
            reject_expunge_once: None,
            emit_copyuid: true,
            append_count: 0,
            mailboxes,
            push_tx,
        }))
    }

    fn inject_inbox_mail(state: &Arc<Mutex<MockState>>, subject: &str, body_text: &str) -> u32 {
        let mut guard = state.lock().unwrap();
        let inbox = guard.mailboxes.get_mut("INBOX").unwrap();
        let uid = inbox.next_uid;
        inbox.next_uid += 1;
        let raw = make_plain_mail(
            &format!("m{uid}@mock.local"),
            &format!(
                "=?UTF-8?B?{}?= <push@example.com>",
                STANDARD.encode("实时推送发件人")
            ),
            subject,
            body_text,
        );
        inbox.mails.push(MockMail {
            uid,
            flags: vec![],
            raw,
        });
        let count = inbox.mails.len();
        let _ = guard.push_tx.send(format!("* {count} EXISTS\r\n"));
        uid
    }
}

fn spawn_mock_server(state: Arc<Mutex<MockState>>) -> u16 {
    let server_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let port = server_rt.block_on(start_mock_imap(state));
    std::thread::spawn(move || {
        server_rt.block_on(std::future::pending::<()>());
    });
    port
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
            let reject = {
                let mut g = state.lock().unwrap();
                g.login_attempts += 1;
                g.reject_login.clone()
            };
            if let Some(reason) = reject {
                reader
                    .get_mut()
                    .write_all(format!("{tag} NO {reason}\r\n").as_bytes())
                    .await?;
            } else {
                reader
                    .get_mut()
                    .write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes())
                    .await?;
            }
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
        } else if upper.starts_with("STATUS ") {
            let after = rest[7..].trim();
            let (mbox_raw, _) = split_imap_mailbox(after);
            let path = decode_mutf7(&mbox_raw);
            let resp = {
                let g = state.lock().unwrap();
                if let Some(mb) = g.mailboxes.get(&path) {
                    let unseen = mb
                        .mails
                        .iter()
                        .filter(|m| !m.flags.iter().any(|f| f.eq_ignore_ascii_case(r"\Seen")))
                        .count();
                    format!(
                        "* STATUS \"{mbox_raw}\" (MESSAGES {} UNSEEN {} UIDVALIDITY {} UIDNEXT {})\r\n{tag} OK STATUS completed\r\n",
                        mb.mails.len(),
                        unseen,
                        mb.uidvalidity,
                        mb.next_uid
                    )
                } else {
                    format!("{tag} NO Mailbox not found\r\n")
                }
            };
            reader.get_mut().write_all(resp.as_bytes()).await?;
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
        } else if upper.starts_with("UID SEARCH ") {
            let criteria = rest[11..].trim();
            let crit_upper = criteria.to_ascii_uppercase();
            let uids: Vec<String> = if crit_upper == "ALL" {
                let g = state.lock().unwrap();
                g.mailboxes
                    .get(&selected)
                    .map(|mb| mb.mails.iter().map(|m| m.uid.to_string()).collect())
                    .unwrap_or_default()
            } else if crit_upper == "UNSEEN" {
                let g = state.lock().unwrap();
                g.mailboxes
                    .get(&selected)
                    .map(|mb| {
                        mb.mails
                            .iter()
                            .filter(|m| !m.flags.iter().any(|f| f.eq_ignore_ascii_case(r"\Seen")))
                            .map(|m| m.uid.to_string())
                            .collect()
                    })
                    .unwrap_or_default()
            } else if let Some(range) = crit_upper.strip_prefix("UID ") {
                let g = state.lock().unwrap();
                g.mailboxes
                    .get(&selected)
                    .map(|mb| {
                        mb.mails
                            .iter()
                            .filter(|m| uid_matches(m.uid, range.trim(), &mb.mails))
                            .map(|m| m.uid.to_string())
                            .collect()
                    })
                    .unwrap_or_default()
            } else if crit_upper.starts_with("HEADER MESSAGE-ID ") {
                let needle = criteria[18..].trim().trim_matches('"').to_ascii_lowercase();
                let g = state.lock().unwrap();
                g.mailboxes
                    .get(&selected)
                    .map(|mb| {
                        mb.mails
                            .iter()
                            .filter(|m| {
                                String::from_utf8_lossy(&m.raw)
                                    .to_ascii_lowercase()
                                    .contains(&needle)
                            })
                            .map(|m| m.uid.to_string())
                            .collect()
                    })
                    .unwrap_or_default()
            } else if crit_upper.starts_with("TEXT ") {
                let needle = criteria[5..].trim().trim_matches('"').to_ascii_lowercase();
                let g = state.lock().unwrap();
                g.mailboxes
                    .get(&selected)
                    .map(|mb| {
                        mb.mails
                            .iter()
                            .filter(|m| {
                                String::from_utf8_lossy(&m.raw)
                                    .to_ascii_lowercase()
                                    .contains(&needle)
                            })
                            .map(|m| m.uid.to_string())
                            .collect()
                    })
                    .unwrap_or_default()
            } else if crit_upper.starts_with("CHARSET UTF-8 TEXT {") {
                let lit_len: usize = criteria
                    .rsplit_once('{')
                    .and_then(|(_, s)| s.strip_suffix('}'))
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                reader.get_mut().write_all(b"+ ready\r\n").await?;
                let mut qbuf = vec![0u8; lit_len];
                reader.read_exact(&mut qbuf).await?;
                let mut tail = String::new();
                let _ = reader.read_line(&mut tail).await?;
                let needle = String::from_utf8_lossy(&qbuf).to_lowercase();
                let g = state.lock().unwrap();
                g.mailboxes
                    .get(&selected)
                    .map(|mb| {
                        mb.mails
                            .iter()
                            .filter(|m| {
                                let (hdr, body, _) = mail_core::mime::parse_message(&m.raw);
                                hdr.subject.to_lowercase().contains(&needle)
                                    || body
                                        .text
                                        .as_deref()
                                        .unwrap_or("")
                                        .to_lowercase()
                                        .contains(&needle)
                            })
                            .map(|m| m.uid.to_string())
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let out = format!(
                "* SEARCH {}\r\n{tag} OK SEARCH completed\r\n",
                uids.join(" ")
            );
            reader.get_mut().write_all(out.as_bytes()).await?;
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
            reader
                .get_mut()
                .write_all(format!("{tag} OK FETCH completed\r\n").as_bytes())
                .await?;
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
            reader
                .get_mut()
                .write_all(format!("{tag} OK FETCH completed\r\n").as_bytes())
                .await?;
        } else if upper.starts_with("UID STORE ") {
            let reject = state.lock().unwrap().reject_store_once.take();
            if let Some(reason) = reject {
                reader
                    .get_mut()
                    .write_all(format!("{tag} NO {reason}\r\n").as_bytes())
                    .await?;
                continue;
            }
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() >= 5 {
                let uid_spec = parts[2];
                let add = parts[3].starts_with('+');
                let flag = parts[4].trim_matches(&['(', ')'][..]).to_owned();
                let mut g = state.lock().unwrap();
                if let Some(mb) = g.mailboxes.get_mut(&selected) {
                    let snapshot: Vec<MockMail> = mb.mails.clone();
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
            reader
                .get_mut()
                .write_all(format!("{tag} OK STORE completed\r\n").as_bytes())
                .await?;
        } else if upper.starts_with("UID MOVE ") {
            let rem = rest[9..].trim();
            let mut copyuid_tag = String::new();
            if let Some((uid_s, dest_raw)) = rem.split_once(' ') {
                let uid: u32 = uid_s.parse().unwrap_or(0);
                let dest = decode_mutf7(dest_raw.trim().trim_matches('"'));
                let mut g = state.lock().unwrap();
                let emit_copyuid = g.emit_copyuid;
                let taken = g.mailboxes.get_mut(&selected).and_then(|mb| {
                    mb.mails
                        .iter()
                        .position(|m| m.uid == uid)
                        .map(|i| mb.mails.remove(i))
                });
                if let (Some(mut mail), Some(target)) = (taken, g.mailboxes.get_mut(&dest)) {
                    let new_uid = target.next_uid;
                    let dest_uv = target.uidvalidity;
                    mail.uid = new_uid;
                    target.next_uid += 1;
                    target.mails.push(mail);
                    if emit_copyuid {
                        copyuid_tag = format!("[COPYUID {dest_uv} {uid} {new_uid}] ");
                    }
                }
            }
            reader
                .get_mut()
                .write_all(format!("{tag} OK {copyuid_tag}MOVE completed\r\n").as_bytes())
                .await?;
        } else if upper.starts_with("UID EXPUNGE ") || upper == "EXPUNGE" {
            let reject = state.lock().unwrap().reject_expunge_once.take();
            if let Some(reason) = reject {
                reader
                    .get_mut()
                    .write_all(format!("{tag} NO {reason}\r\n").as_bytes())
                    .await?;
                continue;
            }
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
        } else if upper.starts_with("APPEND ") {
            let after = rest[7..].trim();
            let (mbox_raw, tail) = split_imap_mailbox(after);
            let path = decode_mutf7(&mbox_raw);
            let lit_len: usize = tail
                .rsplit_once('{')
                .and_then(|(_, s)| s.strip_suffix('}'))
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            reader.get_mut().write_all(b"+ go ahead\r\n").await?;
            let mut raw = vec![0u8; lit_len];
            reader.read_exact(&mut raw).await?;
            let mut crlf = String::new();
            let _ = reader.read_line(&mut crlf).await?;
            let appenduid = {
                let mut g = state.lock().unwrap();
                g.append_count += 1;
                if let Some(mb) = g.mailboxes.get_mut(&path) {
                    let uid = mb.next_uid;
                    mb.next_uid += 1;
                    mb.mails.push(MockMail {
                        uid,
                        flags: vec![r"\Seen".into()],
                        raw,
                    });
                    format!("[APPENDUID {} {}] ", mb.uidvalidity, uid)
                } else {
                    String::new()
                }
            };
            reader
                .get_mut()
                .write_all(format!("{tag} OK {appenduid}APPEND completed\r\n").as_bytes())
                .await?;
        } else if upper == "IDLE" {
            reader.get_mut().write_all(b"+ idling\r\n").await?;
            let mut rx = state.lock().unwrap().push_tx.subscribe();
            let mut done_line = String::new();
            let mut sent_bye = false;
            loop {
                tokio::select! {
                    push = rx.recv() => {
                        if let Ok(msg) = push {
                            reader.get_mut().write_all(msg.as_bytes()).await?;
                            if msg.to_ascii_uppercase().starts_with("* BYE") {
                                sent_bye = true;
                                break;
                            }
                        }
                    }
                    read_res = reader.read_line(&mut done_line) => {
                        let _ = read_res;
                        break;
                    }
                }
            }
            if sent_bye {
                break;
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

async fn write_fetch_matches(
    reader: &mut BufReader<tokio::net::TcpStream>,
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
                .map(|p| p + 4)
                .unwrap_or(m.raw.len());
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
    for part in spec.split(',') {
        if let Some((a, b)) = part.split_once(':') {
            let start = if a == "*" {
                total
            } else {
                a.parse().unwrap_or(0)
            };
            let end = if b == "*" {
                total
            } else {
                b.parse().unwrap_or(0)
            };
            let (lo, hi) = if start <= end {
                (start, end)
            } else {
                (end, start)
            };
            if seq >= lo && seq <= hi {
                return true;
            }
        } else if part.parse::<usize>().ok() == Some(seq) {
            return true;
        }
    }
    false
}

fn uid_matches(uid: u32, spec: &str, all: &[MockMail]) -> bool {
    let max = all.iter().map(|m| m.uid).max().unwrap_or(0);
    for part in spec.split(',') {
        if let Some((a, b)) = part.split_once(':') {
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
            if uid >= lo && uid <= hi {
                return true;
            }
        } else if part.parse::<u32>().ok() == Some(uid) {
            return true;
        }
    }
    false
}

fn setup_account(dir: &std::path::Path, port: u16) -> Account {
    let mut store = Store::open(dir.join("mail.db")).unwrap();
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
            note: String::new(),
            group_id: None,
            sort_order: 0,
            source: AccountSource::Direct,
        })
        .unwrap();
    let mut vault = Vault::open(dir.join("vault.bin")).unwrap();
    vault
        .set(
            acc.id,
            Credential::Password {
                secret: "secret-123".into(),
            },
        )
        .unwrap();
    acc
}

fn test_config(dir: &std::path::Path) -> SyncConfig {
    let mut cfg = SyncConfig::new(dir);
    cfg.io_timeout = Duration::from_secs(5);
    cfg.poll_interval = Duration::from_secs(30);
    cfg.idle_renew = Duration::from_secs(30);
    cfg.backoff_initial = Duration::from_millis(120);
    cfg.backoff_max = Duration::from_millis(800);
    cfg.backoff_reset_after = Duration::from_millis(100);
    cfg
}

fn wait_for_listening(engine: &SyncEngine, timeout: Duration) -> (bool, bool) {
    let mut saw_listening = false;
    let mut saw_new_mail = false;
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline && !saw_listening {
        for ev in engine.drain_events() {
            match ev {
                SyncEvent::AccountState {
                    state: AccountSyncState::Listening,
                    ..
                } => saw_listening = true,
                SyncEvent::NewMail { .. } => saw_new_mail = true,
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    (saw_listening, saw_new_mail)
}

#[test]
fn full_imap_sync_body_flags_move_and_idle_push() {
    let dir = tempfile::tempdir().unwrap();
    let state = MockState::new();
    let port = spawn_mock_server(Arc::clone(&state));
    let acc = setup_account(dir.path(), port);
    let engine = SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();

    // 1. 等待首次同步完成并进入 IDLE Listening，且首次同步不触发 NewMail 提醒！
    let (saw_listening, saw_initial_new_mail) = wait_for_listening(&engine, Duration::from_secs(8));
    assert!(saw_listening, "同步引擎应进入 IDLE Listening 状态");
    assert!(!saw_initial_new_mail, "首次全量同步不应触发新邮件提醒");
    assert!(
        state.lock().unwrap().id_received,
        "支持 ID 能力时应自动发送 RFC 2971 ID"
    );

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
    assert!(!store.has_body(msgs[0].id).unwrap());
    let first_msg = msgs[0].clone();

    // 2. 按需拉取正文。
    engine.fetch_body(acc.id, inbox.id, first_msg.id, first_msg.uid);
    let mut body_ready = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !body_ready {
        for ev in engine.drain_events() {
            if matches!(ev, SyncEvent::BodyReady { message_id } if message_id == first_msg.id) {
                body_ready = true;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(body_ready);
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
        std::thread::sleep(Duration::from_millis(25));
    }
    {
        let g = state.lock().unwrap();
        let m = &g.mailboxes["INBOX"].mails[0];
        assert!(m.flags.iter().any(|f| f == r"\Seen"));
        assert!(m.flags.iter().any(|f| f == r"\Flagged"));
    }

    // 4. 在 IDLE 监听状态下向服务器注入新邮件，验证实时推送触发 NewMail。
    let (back_listening, _) = wait_for_listening(&engine, Duration::from_secs(5));
    assert!(back_listening);

    MockState::inject_inbox_mail(&state, "IDLE 实时推送邮件", "刚到达的新邮件正文");
    let mut notified_ids = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && notified_ids.is_empty() {
        for ev in engine.drain_events() {
            if let SyncEvent::NewMail { message_ids, .. } = ev {
                notified_ids = message_ids;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(notified_ids.len(), 1);
    let pushed = store.message(notified_ids[0]).unwrap().unwrap();
    assert_eq!(pushed.subject, "IDLE 实时推送邮件");
    assert!(pushed.sender_auth_aligned, "DMARC pass 邮件应标记认证对齐");

    // 5. 移动邮件到「工作/项目A」。
    engine.move_message(acc.id, inbox.id, work.id, first_msg.uid);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !state.lock().unwrap().mailboxes["工作/项目A"]
            .mails
            .is_empty()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(state.lock().unwrap().mailboxes["工作/项目A"].mails.len(), 1);
}

#[test]
fn optimistic_local_delete_then_sync_trash_has_no_uid_collision() {
    let dir = tempfile::tempdir().unwrap();
    let state = MockState::new();
    // 预先在服务器“已删除”里放两封真实邮件 UID 1 和 UID 2（本地尚未同步过已删除文件夹）。
    {
        let mut g = state.lock().unwrap();
        let trash = g.mailboxes.get_mut("Deleted Messages").unwrap();
        trash.mails.push(MockMail {
            uid: 1,
            flags: vec![r"\Seen".into()],
            raw: make_plain_mail(
                "old-trash-1@mock.local",
                "a@example.com",
                "已删除旧信1",
                "内容1",
            ),
        });
        trash.mails.push(MockMail {
            uid: 2,
            flags: vec![r"\Seen".into()],
            raw: make_plain_mail(
                "old-trash-2@mock.local",
                "b@example.com",
                "已删除旧信2",
                "内容2",
            ),
        });
        trash.next_uid = 3;
    }

    let port = spawn_mock_server(Arc::clone(&state));
    let acc = setup_account(dir.path(), port);
    let engine = SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();
    assert!(wait_for_listening(&engine, Duration::from_secs(6)).0);

    let mut store = Store::open(dir.path().join("mail.db")).unwrap();
    let folders = store.folders_of(acc.id).unwrap();
    let inbox = folders
        .iter()
        .find(|f| f.role == FolderRole::Inbox)
        .unwrap();
    let trash = folders
        .iter()
        .find(|f| f.role == FolderRole::Trash)
        .unwrap();
    let inbox_msg = store.list_messages(inbox.id, "").unwrap().remove(0);

    // 模拟用户界面乐观删除：走 store.queue_delete_message + engine.flush_pending_ops，接着同步已删除文件夹！
    assert!(store.queue_delete_message(inbox_msg.id).unwrap());
    engine.flush_pending_ops(acc.id);
    engine.sync_folder(acc.id, trash.id);

    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        let list = store.list_messages(trash.id, "").unwrap();
        let pending = store.list_pending_ops(acc.id).unwrap();
        if list.len() == 3 && pending.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }

    let trash_list = store.list_messages(trash.id, "").unwrap();
    assert_eq!(
        trash_list.len(),
        3,
        "旧信1、旧信2、刚删的信应全部完整，无漏拉无重复"
    );
    let uids: Vec<u32> = {
        let mut u: Vec<u32> = trash_list.iter().map(|m| m.uid).collect();
        u.sort_unstable();
        u
    };
    assert_eq!(uids, vec![1, 2, 3], "三封信都应拿到真实远端 UID 1, 2, 3");
    assert!(store.list_messages(inbox.id, "").unwrap().is_empty());
}

/// 「已删除」从没同步过，服务器重置了它的编号，下一封被删的邮件又分到用过的 UID：
/// 两封信不能混成一封（新标题配旧正文）。
#[test]
fn delete_after_trash_uid_reset_keeps_each_mail_with_its_own_body() {
    let dir = tempfile::tempdir().unwrap();
    let state = MockState::new();
    let port = spawn_mock_server(Arc::clone(&state));
    let acc = setup_account(dir.path(), port);
    {
        let mut g = state.lock().unwrap();
        let inbox = g.mailboxes.get_mut("INBOX").unwrap();
        inbox.mails = (1..=2)
            .map(|uid| MockMail {
                uid,
                flags: vec![],
                raw: make_plain_mail(
                    &format!("mail-{uid}@mock.local"),
                    "a@example.com",
                    &format!("第{uid}封"),
                    &format!("正文{uid}"),
                ),
            })
            .collect();
        inbox.next_uid = 3;
    }
    let engine = SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();
    assert!(wait_for_listening(&engine, Duration::from_secs(6)).0);

    let mut store = Store::open(dir.path().join("mail.db")).unwrap();
    let folders = store.folders_of(acc.id).unwrap();
    let folder_of = |role| folders.iter().find(|f| f.role == role).unwrap().id;
    let (inbox, trash) = (folder_of(FolderRole::Inbox), folder_of(FolderRole::Trash));
    let mut delete = |uid: u32| {
        let msg = store
            .list_messages(inbox, "")
            .unwrap()
            .into_iter()
            .find(|m| m.uid == uid)
            .unwrap();
        let body = MessageBody {
            text: Some(format!("正文{uid}")),
            ..MessageBody::default()
        };
        store.save_body(msg.id, &body).unwrap();
        assert!(store.queue_delete_message(msg.id).unwrap());
        engine.flush_pending_ops(acc.id);
        let deadline = Instant::now() + Duration::from_secs(6);
        while !store.list_pending_ops(acc.id).unwrap().is_empty() {
            assert!(Instant::now() < deadline, "删除没有回写");
            std::thread::sleep(Duration::from_millis(25));
        }
        let list = store.list_messages(trash, "").unwrap();
        assert_eq!(list.len(), 1, "第 {uid} 封删除后");
        assert_eq!(list[0].uid, 1);
        assert_eq!(list[0].subject, format!("第{uid}封"));
        let text = store.body(list[0].id).unwrap().unwrap().text;
        assert_eq!(text, Some(format!("正文{uid}")));
    };
    delete(1);
    {
        let mut g = state.lock().unwrap();
        let mb = g.mailboxes.get_mut("Deleted Messages").unwrap();
        mb.uidvalidity += 1000;
        mb.mails.clear();
        mb.next_uid = 1;
    }
    delete(2);
}

#[test]
fn offline_pending_ops_replay_after_reconnect_and_server_no_rolls_back_without_drop() {
    let dir = tempfile::tempdir().unwrap();
    let state = MockState::new();
    let port = spawn_mock_server(Arc::clone(&state));
    let acc = setup_account(dir.path(), port);

    // 先同步一次把邮件落库，随后停掉引擎模拟离线。
    {
        let engine =
            SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();
        assert!(wait_for_listening(&engine, Duration::from_secs(6)).0);
    }

    // 离线期间执行已读 + 星标写入 pending_ops。
    let mut store = Store::open(dir.path().join("mail.db")).unwrap();
    let folders = store.folders_of(acc.id).unwrap();
    let inbox = folders
        .iter()
        .find(|f| f.role == FolderRole::Inbox)
        .unwrap();
    let msg = store.list_messages(inbox.id, "").unwrap().remove(0);
    assert!(store.queue_set_seen(msg.id, true).unwrap());
    assert!(store.queue_toggle_flagged(msg.id).unwrap().unwrap().1);
    assert_eq!(store.list_pending_ops(acc.id).unwrap().len(), 2);

    // 模拟“重新上线”：重启 SyncEngine，离线操作应自动重放到服务器！
    let engine = SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        if store.list_pending_ops(acc.id).unwrap().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        store.list_pending_ops(acc.id).unwrap().is_empty(),
        "重连后离线 pending_ops 必须全部重放完成"
    );
    {
        let g = state.lock().unwrap();
        let m = &g.mailboxes["INBOX"].mails[0];
        assert!(m.flags.iter().any(|f| f == r"\Seen"));
        assert!(m.flags.iter().any(|f| f == r"\Flagged"));
    }

    // 接下来让服务器对下一次 STORE 返回 NO：验证不拆断连接、本地自动回滚并发出 OperationFailed！
    state.lock().unwrap().reject_store_once = Some("Read-only mailbox".into());
    assert!(store.queue_set_seen(msg.id, false).unwrap());
    assert!(!store.message(msg.id).unwrap().unwrap().flags.seen);
    engine.flush_pending_ops(acc.id);

    let mut saw_op_failed = false;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && !saw_op_failed {
        for ev in engine.drain_events() {
            if let SyncEvent::OperationFailed { message, .. } = ev {
                assert!(
                    message.contains("Read-only mailbox"),
                    "应透出 NO 原因：{message}"
                );
                saw_op_failed = true;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(saw_op_failed, "服务器拒绝操作时应通知界面 OperationFailed");
    assert!(
        store.message(msg.id).unwrap().unwrap().flags.seen,
        "被服务器拒绝的标未读操作应自动回滚回已读"
    );
    assert_eq!(
        state.lock().unwrap().login_attempts,
        2,
        "收到单条 NO 不应拆断重连（仅首次连接和重上线共 2 次登录）"
    );
}

#[test]
fn uidvalidity_change_invalidates_and_resyncs_and_rejects_stale_pending_op() {
    let dir = tempfile::tempdir().unwrap();
    let state = MockState::new();
    let port = spawn_mock_server(Arc::clone(&state));
    let acc = setup_account(dir.path(), port);

    // 首次同步：UIDVALIDITY = 1001，邮件 UID 1。
    {
        let engine =
            SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();
        assert!(wait_for_listening(&engine, Duration::from_secs(6)).0);
    }

    // 离线期间用户对旧 UIDVALIDITY=1001 的邮件标已读入队；同时服务器重建收件箱，UIDVALIDITY 变成 2099！
    let mut store = Store::open(dir.path().join("mail.db")).unwrap();
    let inbox = store
        .folders_of(acc.id)
        .unwrap()
        .into_iter()
        .find(|f| f.role == FolderRole::Inbox)
        .unwrap();
    let old_msg = store.list_messages(inbox.id, "").unwrap().remove(0);
    assert!(store.queue_set_seen(old_msg.id, true).unwrap());

    {
        let mut g = state.lock().unwrap();
        let mb = g.mailboxes.get_mut("INBOX").unwrap();
        mb.uidvalidity = 2099;
        mb.next_uid = 2;
        mb.mails = vec![MockMail {
            uid: 1,
            flags: vec![],
            raw: make_plain_mail(
                "brand-new@mock.local",
                "new@example.com",
                "重建后的新邮件",
                "全新内容",
            ),
        }];
    }

    let engine = SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();
    let mut saw_rejected = false;
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        for ev in engine.drain_events() {
            if let SyncEvent::OperationFailed { message, .. } = ev
                && message.contains("UIDVALIDITY")
            {
                saw_rejected = true;
            }
        }
        let msgs = store.list_messages(inbox.id, "").unwrap();
        if saw_rejected && msgs.len() == 1 && msgs[0].subject == "重建后的新邮件" {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(saw_rejected, "指向旧 UIDVALIDITY 的待办操作应被拒绝取消");
    let msgs = store.list_messages(inbox.id, "").unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].subject, "重建后的新邮件");
    // 服务器上重建后的 UID 1 绝不应被旧的 SetSeen 操作误标为已读！
    assert!(
        state.lock().unwrap().mailboxes["INBOX"].mails[0]
            .flags
            .is_empty(),
        "陈旧待办不得误修改新 UIDVALIDITY 下的同名 UID 邮件"
    );
}

#[test]
fn auth_failure_stops_auto_retry_and_bye_reason_propagates() {
    // 1. 认证失败进入 AuthFailed 并停止死循环重连。
    let dir = tempfile::tempdir().unwrap();
    let state = MockState::new();
    state.lock().unwrap().reject_login = Some("Invalid password".into());
    let port = spawn_mock_server(Arc::clone(&state));
    let _acc = setup_account(dir.path(), port);
    let engine = SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();

    let mut saw_auth_failed = false;
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline && !saw_auth_failed {
        for ev in engine.drain_events() {
            if let SyncEvent::AccountState {
                state: AccountSyncState::AuthFailed(msg),
                ..
            } = ev
            {
                assert!(
                    msg.contains("Invalid password"),
                    "应包含认证失败详情：{msg}"
                );
                saw_auth_failed = true;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(saw_auth_failed, "LOGIN 被拒应上报 AuthFailed");
    // 等待远超 backoff_initial 的时长，验证没有继续自动重连。
    std::thread::sleep(Duration::from_millis(450));
    assert_eq!(
        state.lock().unwrap().login_attempts,
        1,
        "认证失败后必须停止自动重试，不应反复登录导致锁号"
    );
    drop(engine);

    // 2. IDLE 期间收到 `* BYE` 时完整透出服务器原因。
    let dir2 = tempfile::tempdir().unwrap();
    let state2 = MockState::new();
    let port2 = spawn_mock_server(Arc::clone(&state2));
    let _acc2 = setup_account(dir2.path(), port2);
    let engine2 = SyncEngine::start_with_config(test_config(dir2.path()), Arc::new(|| {})).unwrap();
    assert!(wait_for_listening(&engine2, Duration::from_secs(5)).0);

    let _ = state2
        .lock()
        .unwrap()
        .push_tx
        .send("* BYE Too many simultaneous connections\r\n".into());
    let mut saw_bye = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !saw_bye {
        for ev in engine2.drain_events() {
            if let SyncEvent::AccountState {
                state: AccountSyncState::Error(msg),
                ..
            } = ev
                && msg.contains("Too many simultaneous connections")
            {
                saw_bye = true;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(saw_bye, "BYE 原因必须完整透出到账户错误状态");
}

#[test]
fn load_older_remote_search_status_and_append_dedup_work_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let state = MockState::new();
    {
        let mut g = state.lock().unwrap();
        let inbox = g.mailboxes.get_mut("INBOX").unwrap();
        inbox.mails.clear();
        for uid in 1u32..=6 {
            inbox.mails.push(MockMail {
                uid,
                flags: vec![],
                raw: make_plain_mail(
                    &format!("seq-{uid}@mock.local"),
                    "news@example.com",
                    &format!("历史邮件 #{uid}"),
                    &format!("正文关键字 KEYWORD_{uid}"),
                ),
            });
        }
        inbox.next_uid = 7;

        // 非收件箱文件夹里预放一封未读邮件，测试 STATUS 探测。
        let work = g.mailboxes.get_mut("工作/项目A").unwrap();
        work.mails.push(MockMail {
            uid: 1,
            flags: vec![],
            raw: make_plain_mail(
                "work-1@mock.local",
                "boss@example.com",
                "项目提醒",
                "请查收",
            ),
        });
        work.next_uid = 2;

        // “已发送”里预先放入一封同 Message-ID 的邮件，测试 APPEND 去重不重复写入。
        let sent = g.mailboxes.get_mut("Sent Messages").unwrap();
        sent.mails.push(MockMail {
            uid: 1,
            flags: vec![r"\Seen".into()],
            raw: make_plain_mail(
                "already-sent@mock.local",
                "alice@mock.local",
                "已自动保存",
                "正文",
            ),
        });
        sent.next_uid = 2;
    }

    let port = spawn_mock_server(Arc::clone(&state));
    let acc = setup_account(dir.path(), port);
    let mut cfg = test_config(dir.path());
    cfg.initial_fetch_limit = 2; // 首次只拉最近 2 封（UID 5、6）。
    cfg.idle_renew = Duration::from_millis(200);
    let engine = SyncEngine::start_with_config(cfg, Arc::new(|| {})).unwrap();
    assert!(wait_for_listening(&engine, Duration::from_secs(6)).0);

    let store = Store::open(dir.path().join("mail.db")).unwrap();
    let folders = store.folders_of(acc.id).unwrap();
    let inbox = folders
        .iter()
        .find(|f| f.role == FolderRole::Inbox)
        .unwrap();
    let work = folders.iter().find(|f| f.path == "工作/项目A").unwrap();
    assert_eq!(store.list_messages(inbox.id, "").unwrap().len(), 2);
    assert_eq!(work.unread, 1, "非收件箱文件夹应通过 STATUS 探测到未读数 1");

    // 1. 分页加载更早 2 封邮件（UID 3、4）。
    engine.load_older(acc.id, inbox.id, 2);
    let mut older_done = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !older_done {
        for ev in engine.drain_events() {
            if let SyncEvent::OlderLoaded {
                added, has_more, ..
            } = ev
            {
                assert_eq!(added, 2);
                assert!(has_more);
                older_done = true;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(older_done);
    assert_eq!(store.list_messages(inbox.id, "").unwrap().len(), 4);

    // 2. 服务端搜索尚未缓存的 UID 1（含 KEYWORD_1）。
    engine.search_remote(acc.id, inbox.id, "KEYWORD_1".into());
    let mut search_done = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !search_done {
        for ev in engine.drain_events() {
            if let SyncEvent::RemoteSearchDone { matched, error, .. } = ev {
                assert!(error.is_none());
                assert_eq!(matched, 1);
                search_done = true;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(search_done);
    assert!(
        store
            .list_messages(inbox.id, "")
            .unwrap()
            .iter()
            .any(|m| m.uid == 1)
    );

    // 3. APPEND 已存在同 Message-ID 的邮件 -> 跳过 APPEND 不重复！
    let dup_raw = make_plain_mail(
        "already-sent@mock.local",
        "alice@mock.local",
        "已自动保存",
        "正文",
    );
    engine.append_sent(acc.id, dup_raw);
    let fresh_raw = make_plain_mail(
        "brand-new-sent@mock.local",
        "alice@mock.local",
        "新发出",
        "正文2",
    );
    engine.append_sent(acc.id, fresh_raw);

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if state.lock().unwrap().mailboxes["Sent Messages"].mails.len() == 2
            && store.list_pending_ops(acc.id).unwrap().is_empty()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let g = state.lock().unwrap();
    assert_eq!(
        g.append_count, 1,
        "已存在同 Message-ID 的邮件应跳过 APPEND，只 APPEND 真正缺失的那封"
    );
    assert_eq!(g.mailboxes["Sent Messages"].mails.len(), 2);
}

#[test]
fn idle_new_mail_prefetches_body_without_marking_seen_for_otp_detection() {
    let dir = tempfile::tempdir().unwrap();
    let state = MockState::new();
    let port = spawn_mock_server(Arc::clone(&state));
    let _acc = setup_account(dir.path(), port);

    let engine = SyncEngine::start_with_config(test_config(dir.path()), Arc::new(|| {})).unwrap();
    assert!(wait_for_listening(&engine, Duration::from_secs(6)).0);

    // 注入一封主题不含验证码、验证码仅在正文里的英文安全验证邮件。
    let pushed_uid = MockState::inject_inbox_mail(
        &state,
        "Verify your sign-in",
        "Verification code\r\n\r\nThis code will expire in 10 minutes.\r\n\r\nK7M9P2\r\n",
    );

    let mut received_ids = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && received_ids.is_empty() {
        for ev in engine.drain_events() {
            if let SyncEvent::NewMail { message_ids, .. } = ev {
                received_ids.extend(message_ids);
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(received_ids.len(), 1, "IDLE 推送后应产出 1 条 NewMail");

    let store = Store::open(dir.path().join("mail.db")).unwrap();
    let msg = store.message(received_ids[0]).unwrap().unwrap();
    assert_eq!(msg.uid, pushed_uid);
    assert!(
        !msg.flags.seen,
        "静默预取必须使用 BODY.PEEK[]，不得把邮件标为已读"
    );
    let body = store
        .body(msg.id)
        .unwrap()
        .expect("收到新验证码邮件时应已静默预取正文");
    let detected = mail_core::otp::extract_from_message(
        &msg.subject,
        body.text.as_deref(),
        body.html.as_deref(),
    );
    assert_eq!(
        detected.as_ref().map(|d| d.code.as_str()),
        Some("K7M9P2"),
        "应直接从静默预取的正文中识别出英文混合验证码"
    );
}

#[test]
fn other_folder_unread_clearing_and_remote_mark_all_seen() {
    let dir = tempfile::tempdir().unwrap();
    let state = MockState::new();
    {
        let mut g = state.lock().unwrap();
        let work = g.mailboxes.get_mut("工作/项目A").unwrap();
        for uid in 1u32..=3 {
            work.mails.push(MockMail {
                uid,
                flags: vec![],
                raw: make_plain_mail(
                    &format!("work-{uid}@mock.local"),
                    "boss@example.com",
                    &format!("项目未读 #{uid}"),
                    "请查收",
                ),
            });
        }
        work.next_uid = 4;

        // 再添加一个自定义文件夹用于验证空文件夹同步不卡死。
        g.mailboxes.insert(
            "临时提醒".into(),
            MockMailbox {
                flags: vec![],
                uidvalidity: 77,
                next_uid: 2,
                mails: vec![MockMail {
                    uid: 1,
                    flags: vec![],
                    raw: make_plain_mail("tmp-1@mock.local", "bot@example.com", "提醒", "正文"),
                }],
            },
        );
    }

    let port = spawn_mock_server(Arc::clone(&state));
    let acc = setup_account(dir.path(), port);
    let mut cfg = test_config(dir.path());
    cfg.idle_renew = Duration::from_millis(200);
    let engine = SyncEngine::start_with_config(cfg, Arc::new(|| {})).unwrap();
    assert!(wait_for_listening(&engine, Duration::from_secs(6)).0);

    let mut store = Store::open(dir.path().join("mail.db")).unwrap();
    let folders = store.folders_of(acc.id).unwrap();
    let inbox_id = folders
        .iter()
        .find(|f| f.role == FolderRole::Inbox)
        .unwrap()
        .id;
    let work_id = folders.iter().find(|f| f.path == "工作/项目A").unwrap().id;
    let tmp_id = folders.iter().find(|f| f.path == "临时提醒").unwrap().id;

    // 1. 从未点开过的文件夹通过 STATUS 拿到 unread = 3，对其执行「全部标为已读」应清零本地与远端。
    assert_eq!(store.folder(work_id).unwrap().unwrap().unread, 3);
    assert_eq!(store.folder(tmp_id).unwrap().unwrap().unread, 1);

    let (marked, queued) = store.queue_mark_folder_all_seen(work_id).unwrap();
    assert_eq!(marked, 3);
    assert!(queued);
    assert_eq!(store.folder(work_id).unwrap().unwrap().unread, 0);
    engine.flush_pending_ops(acc.id);

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let all_seen = state.lock().unwrap().mailboxes["工作/项目A"]
            .mails
            .iter()
            .all(|m| m.flags.iter().any(|f| f.eq_ignore_ascii_case(r"\Seen")));
        if all_seen && store.list_pending_ops(acc.id).unwrap().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        state.lock().unwrap().mailboxes["工作/项目A"]
            .mails
            .iter()
            .all(|m| m.flags.iter().any(|f| f.eq_ignore_ascii_case(r"\Seen"))),
        "未同步文件夹全部标为已读后，远端所有未读邮件都应打上 \\Seen"
    );
    // 等待一轮 IDLE timeout，确认不会反弹回旧未读数。
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(store.folder(work_id).unwrap().unwrap().unread, 0);

    // 2. 已同步的非收件箱文件夹收到新未读并点开同步后，在远端被标已读（UIDNEXT 不变）应自动清理角标。
    {
        let mut g = state.lock().unwrap();
        let work = g.mailboxes.get_mut("工作/项目A").unwrap();
        work.mails.push(MockMail {
            uid: 4,
            flags: vec![],
            raw: make_plain_mail("work-4@mock.local", "boss@example.com", "新任务", "正文"),
        });
        work.next_uid = 5;
    }
    engine.sync_folder(acc.id, work_id);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if store.folder(work_id).unwrap().unwrap().unread == 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(store.folder(work_id).unwrap().unwrap().unread, 1);

    // 切回 Inbox 使工作/项目A 退居后台，然后在远端将 UID 4 标为已读（不改变 next_uid）。
    engine.sync_folder(acc.id, inbox_id);
    std::thread::sleep(Duration::from_millis(120));
    {
        let mut g = state.lock().unwrap();
        let work = g.mailboxes.get_mut("工作/项目A").unwrap();
        let m4 = work.mails.iter_mut().find(|m| m.uid == 4).unwrap();
        m4.flags.push(r"\Seen".into());
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if store.folder(work_id).unwrap().unwrap().unread == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(
        store.folder(work_id).unwrap().unwrap().unread,
        0,
        "已同步的后台文件夹在远端读完后（即便 UIDNEXT 未变）应自动清零未读数"
    );
    let local_m4 = store
        .list_messages(work_id, "")
        .unwrap()
        .into_iter()
        .find(|m| m.uid == 4)
        .unwrap();
    assert!(local_m4.flags.seen, "后台同步后本地邮件标志也应同步为已读");

    // 3. 先通过 STATUS 写了 unread = 1 的未同步文件夹在远端清空后，点开同步应清零而不卡死。
    {
        let mut g = state.lock().unwrap();
        g.mailboxes.get_mut("临时提醒").unwrap().mails.clear();
    }
    engine.sync_folder(acc.id, tmp_id);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let f = store.folder(tmp_id).unwrap().unwrap();
        if f.unread == 0 && f.total == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let tmp_after = store.folder(tmp_id).unwrap().unwrap();
    assert_eq!(
        tmp_after.unread, 0,
        "远端已清空的文件夹同步后未读数必须归零"
    );
    assert_eq!(tmp_after.total, 0);
}
