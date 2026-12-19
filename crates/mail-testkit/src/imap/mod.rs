//! IMAP4rev1 服务器会话（明文）。
//!
//! 覆盖 mail-core 客户端实际用到的全部命令，并按真实服务器的方式维护每个连接看到的「视图」：
//! 选中文件夹后记下当时的 UID 序列，之后其他连接或 SMTP 投递带来的新信、删除、标记变化，
//! 在命令结束或 IDLE 期间以 `EXISTS` / `EXPUNGE` / `FETCH` 推送给客户端。
//!
//! 为兼容 mail-core（它会把命令期间收到的任何带 UID 的 FETCH 当成信头结果），
//! 别的连接造成的标记变化只在 NOOP / CHECK / IDLE 时推送。

mod parser;
mod render;
mod search;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf,
    WriteHalf,
};
use tokio::sync::watch;

use self::parser::{FetchAtt, PResult, Parser, SeqSet, format_uid_set};
use self::render::{flags_list, quote};
use self::search::Candidate;
use crate::mutf7;
use crate::state::{
    DELIMITER, FlagSet, INBOX, Shared, SpecialUse, StateError, StoredMessage, canonical_mailbox,
    flag_set, has_flag, normalize_crlf,
};

/// 登录前声明的能力。
const CAPS_PRE_AUTH: &str = "IMAP4rev1 SASL-IR LITERAL+ ID ENABLE IDLE AUTH=PLAIN";
/// 登录后声明的能力（mail-core 依赖 IDLE、MOVE、UIDPLUS、ID）。
const CAPS_AUTH: &str = "IMAP4rev1 SASL-IR LITERAL+ ID ENABLE IDLE NAMESPACE UNSELECT CHILDREN SPECIAL-USE UIDPLUS MOVE";
/// 单个 literal 上限。
const MAX_LITERAL: usize = 64 * 1024 * 1024;
/// IDLE 期间没有变化时，每隔这么久发一行 `* OK Still here` 保活。
const IDLE_KEEPALIVE: Duration = Duration::from_secs(120);
const SYSTEM_FLAGS: &str = r"(\Answered \Flagged \Deleted \Seen \Draft)";

/// 处理一个 IMAP 连接，直到客户端 LOGOUT 或断开。
pub(crate) async fn serve<S>(stream: S, peer: SocketAddr, shared: Arc<Shared>) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, write_half) = tokio::io::split(stream);
    let changes = shared.subscribe();
    let mut session = Session {
        reader: BufReader::new(read_half),
        writer: write_half,
        shared,
        changes,
        peer,
        user: None,
        selected: None,
        out: Vec::new(),
    };
    session.run().await
}

/// 选中的文件夹与这个连接对它的认知。
struct Selected {
    mailbox: String,
    uidvalidity: u32,
    read_only: bool,
    /// 客户端已知的 UID 序列，下标 + 1 即序号。
    view: Vec<u32>,
    /// 已告知客户端的各邮件标记，用来发现别的连接改过的标记。
    known_flags: HashMap<u32, FlagSet>,
    /// 已纳入视图的最大 UID（新信的 UID 一定比它大）。
    high_uid: u32,
}

/// 命令的带标签结果。
enum Reply {
    Ok(String),
    No(String),
    Bad(String),
    /// 已写好 `* BYE` 与带标签 OK，关闭连接。
    Bye,
}

/// 解析参数失败时直接回 `BAD`（用于返回 `Result<Reply>` 的异步命令）。
macro_rules! parse {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(err) => return Ok(Reply::Bad(err.to_string())),
        }
    };
}

/// 解析参数失败时直接回 `BAD`（用于直接返回 [`Reply`] 的命令）。
macro_rules! parse_reply {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(err) => return Reply::Bad(err.to_string()),
        }
    };
}

/// STORE 的修改方式。
#[derive(Clone, Copy)]
enum StoreMode {
    Replace,
    Add,
    Remove,
}

struct Session<S> {
    reader: BufReader<ReadHalf<S>>,
    writer: WriteHalf<S>,
    shared: Arc<Shared>,
    changes: watch::Receiver<u64>,
    peer: SocketAddr,
    /// 已登录用户的键（小写邮箱）。
    user: Option<String>,
    selected: Option<Selected>,
    /// 待发送的响应。
    out: Vec<u8>,
}

/// 行尾的 `{N}` / `{N+}`：返回（`{` 的位置, 长度, 是否非同步）。
fn trailing_literal(line: &[u8]) -> Option<(usize, usize, bool)> {
    let inner = line.strip_suffix(b"}")?;
    let open = inner.iter().rposition(|&b| b == b'{')?;
    let mut digits = &inner[open + 1..];
    let non_sync = digits.ends_with(b"+");
    if non_sync {
        digits = &digits[..digits.len() - 1];
    }
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let len = std::str::from_utf8(digits).ok()?.parse().ok()?;
    Some((open, len, non_sync))
}

fn mailbox_arg(p: &mut Parser<'_>) -> PResult<String> {
    let raw = p.string()?;
    Ok(canonical_mailbox(&mutf7::decode(&raw)))
}

/// LIST 通配符匹配：`*` 匹配任意字符，`%` 不跨层级。
fn list_match(pattern: &[char], name: &[char]) -> bool {
    match pattern.split_first() {
        None => name.is_empty(),
        Some(('*', rest)) => (0..=name.len()).any(|i| list_match(rest, &name[i..])),
        Some(('%', rest)) => (0..=name.len())
            .take_while(|&i| i == 0 || name[i - 1] != DELIMITER)
            .any(|i| list_match(rest, &name[i..])),
        Some((c, rest)) => name.first() == Some(c) && list_match(rest, &name[1..]),
    }
}

/// LIST 里的一项。
struct ListEntry {
    name: String,
    special_use: Option<SpecialUse>,
    subscribed: bool,
    /// 只是层级容器（中间层级没建成文件夹）。
    noselect: bool,
}

impl<S> Session<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    async fn run(&mut self) -> Result<()> {
        self.push(&format!(
            "* OK [CAPABILITY {CAPS_PRE_AUTH}] Fake mail provider IMAP4rev1 ready."
        ));
        self.flush().await?;
        while let Some((line, literals)) = self.read_command().await? {
            if !self.dispatch(&line, &literals).await? {
                break;
            }
        }
        Ok(())
    }

    fn push(&mut self, line: &str) {
        self.out.extend_from_slice(line.as_bytes());
        self.out.extend_from_slice(b"\r\n");
    }

    async fn flush(&mut self) -> Result<()> {
        if !self.out.is_empty() {
            self.writer.write_all(&self.out).await?;
            self.out.clear();
        }
        self.writer.flush().await?;
        Ok(())
    }

    /// 读一条完整命令；literal 正文换成 `\0<序号>\0` 占位。客户端断开时返回 `None`。
    async fn read_command(&mut self) -> Result<Option<(Vec<u8>, Vec<Vec<u8>>)>> {
        let mut line = Vec::new();
        let mut literals = Vec::new();
        loop {
            let mut chunk = Vec::new();
            if self.reader.read_until(b'\n', &mut chunk).await? == 0 {
                return Ok(None);
            }
            let trimmed = chunk.strip_suffix(b"\n").unwrap_or(&chunk);
            let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
            if let Some((open, len, non_sync)) = trailing_literal(trimmed) {
                if len > MAX_LITERAL {
                    self.push("* BYE Literal too large");
                    self.flush().await?;
                    bail!("客户端发来的 literal 超过 64 MiB 上限");
                }
                line.extend_from_slice(&trimmed[..open]);
                line.push(0);
                line.extend_from_slice(literals.len().to_string().as_bytes());
                line.push(0);
                if !non_sync {
                    self.push("+ Ready for literal data");
                    self.flush().await?;
                }
                let mut data = vec![0u8; len];
                self.reader.read_exact(&mut data).await?;
                literals.push(data);
                continue;
            }
            line.extend_from_slice(trimmed);
            return Ok(Some((line, literals)));
        }
    }

    /// 执行一条命令并写出带标签结果；返回 `false` 表示关闭连接。
    async fn dispatch(&mut self, line: &[u8], literals: &[Vec<u8>]) -> Result<bool> {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(true);
        }
        let mut p = Parser::new(line, literals);
        let Ok(tag) = p.tag() else {
            self.push("* BAD Invalid tag");
            self.flush().await?;
            return Ok(true);
        };
        let mut name = if p.sp().is_ok() {
            p.atom().unwrap_or_default().to_ascii_uppercase()
        } else {
            String::new()
        };
        let mut uid = false;
        if name == "UID" {
            name = if p.sp().is_ok() {
                p.atom().unwrap_or_default().to_ascii_uppercase()
            } else {
                String::new()
            };
            uid = true;
            if !matches!(
                name.as_str(),
                "FETCH" | "STORE" | "SEARCH" | "COPY" | "MOVE" | "EXPUNGE"
            ) {
                self.push(&format!("{tag} BAD Invalid UID command"));
                self.flush().await?;
                return Ok(true);
            }
        }
        if name.is_empty() {
            self.push(&format!("{tag} BAD Missing command"));
            self.flush().await?;
            return Ok(true);
        }
        log::debug!(
            "IMAP {} {} <- {tag} {}{name}",
            self.peer,
            self.user.as_deref().unwrap_or("-"),
            if uid { "UID " } else { "" }
        );

        // 非 UID 的 FETCH / STORE / SEARCH 期间不能发 EXPUNGE（RFC 3501 §7.4.1）。
        let allow_expunge = uid || !matches!(name.as_str(), "FETCH" | "STORE" | "SEARCH");
        let message_cmd = matches!(
            name.as_str(),
            "FETCH" | "STORE" | "SEARCH" | "COPY" | "MOVE" | "EXPUNGE"
        );
        if message_cmd {
            // 先把视图同步到最新，`*` 与序号才对得上。
            self.sync_view(allow_expunge, false);
        }
        let reply = self.execute(&name, uid, &mut p).await?;
        if !matches!(reply, Reply::Bye)
            && !matches!(
                name.as_str(),
                "SELECT" | "EXAMINE" | "CLOSE" | "UNSELECT" | "NOOP" | "CHECK" | "IDLE"
            )
        {
            self.sync_view(allow_expunge, false);
        }
        let close = match reply {
            Reply::Ok(text) => {
                self.push(&format!("{tag} OK {text}"));
                false
            }
            Reply::No(text) => {
                self.push(&format!("{tag} NO {text}"));
                false
            }
            Reply::Bad(text) => {
                self.push(&format!("{tag} BAD {text}"));
                false
            }
            Reply::Bye => {
                self.push(&format!("{tag} OK Logout completed."));
                true
            }
        };
        self.flush().await?;
        Ok(!close)
    }

    async fn execute(&mut self, name: &str, uid: bool, p: &mut Parser<'_>) -> Result<Reply> {
        match name {
            "CAPABILITY" => {
                let caps = if self.user.is_some() {
                    CAPS_AUTH
                } else {
                    CAPS_PRE_AUTH
                };
                self.push(&format!("* CAPABILITY {caps}"));
                return Ok(Reply::Ok("Capability completed.".into()));
            }
            "NOOP" => {
                self.sync_view(true, true);
                return Ok(Reply::Ok("NOOP completed.".into()));
            }
            "LOGOUT" => {
                self.push("* BYE Logging out");
                return Ok(Reply::Bye);
            }
            "ID" => {
                self.push(&format!(
                    "* ID (\"name\" \"fake-mail-provider\" \"vendor\" \"mini-mail\" \"version\" \"{}\")",
                    env!("CARGO_PKG_VERSION")
                ));
                return Ok(Reply::Ok("ID completed.".into()));
            }
            "STARTTLS" => {
                return Ok(Reply::No(
                    "STARTTLS is not available on this plaintext test server".into(),
                ));
            }
            "LOGIN" => return Ok(self.cmd_login(p)),
            "AUTHENTICATE" => return self.cmd_authenticate(p).await,
            _ => {}
        }

        const AUTH_CMDS: [&str; 14] = [
            "ENABLE",
            "NAMESPACE",
            "SELECT",
            "EXAMINE",
            "CREATE",
            "DELETE",
            "RENAME",
            "SUBSCRIBE",
            "UNSUBSCRIBE",
            "LIST",
            "LSUB",
            "STATUS",
            "APPEND",
            "IDLE",
        ];
        const SELECTED_CMDS: [&str; 9] = [
            "CHECK", "CLOSE", "UNSELECT", "EXPUNGE", "SEARCH", "FETCH", "STORE", "COPY", "MOVE",
        ];
        let is_auth_cmd = AUTH_CMDS.contains(&name);
        let is_selected_cmd = SELECTED_CMDS.contains(&name);
        if !is_auth_cmd && !is_selected_cmd {
            return Ok(Reply::Bad(format!("Unknown command: {name}")));
        }
        let Some(user) = self.user.clone() else {
            return Ok(Reply::Bad("Please log in first.".into()));
        };
        if is_selected_cmd && self.selected.is_none() {
            return Ok(Reply::Bad("No mailbox selected.".into()));
        }

        match name {
            "ENABLE" => {
                self.push("* ENABLED");
                Ok(Reply::Ok("Enabled.".into()))
            }
            "NAMESPACE" => {
                self.push(&format!("* NAMESPACE ((\"\" \"{DELIMITER}\")) NIL NIL"));
                Ok(Reply::Ok("Namespace completed.".into()))
            }
            "SELECT" => Ok(self.cmd_select(&user, p, false)),
            "EXAMINE" => Ok(self.cmd_select(&user, p, true)),
            "CREATE" | "DELETE" | "SUBSCRIBE" | "UNSUBSCRIBE" => {
                Ok(self.cmd_mailbox_admin(&user, name, p))
            }
            "RENAME" => Ok(self.cmd_rename(&user, p)),
            "LIST" => Ok(self.cmd_list(&user, p, false)),
            "LSUB" => Ok(self.cmd_list(&user, p, true)),
            "STATUS" => Ok(self.cmd_status(&user, p)),
            "APPEND" => Ok(self.cmd_append(&user, p)),
            "IDLE" => self.cmd_idle().await,
            "CHECK" => {
                self.sync_view(true, true);
                Ok(Reply::Ok("Check completed.".into()))
            }
            "CLOSE" | "UNSELECT" => Ok(self.cmd_close(&user, name == "CLOSE")),
            "EXPUNGE" => Ok(self.cmd_expunge(&user, uid, p)),
            "SEARCH" => Ok(self.cmd_search(&user, uid, p)),
            "FETCH" => Ok(self.cmd_fetch(&user, uid, p)),
            "STORE" => Ok(self.cmd_store(&user, uid, p)),
            "COPY" => Ok(self.cmd_copy(&user, uid, p, false)),
            "MOVE" => Ok(self.cmd_copy(&user, uid, p, true)),
            _ => Ok(Reply::Bad(format!("Unknown command: {name}"))),
        }
    }

    fn finish_login(&mut self, login: &str, password: &str) -> Reply {
        if self.user.is_some() {
            return Reply::Bad("Already logged in.".into());
        }
        match self.shared.read(|s| s.authenticate(login, password)) {
            Some(user) => {
                log::info!("IMAP 登录成功：{user}（{}）", self.peer);
                self.user = Some(user);
                Reply::Ok(format!("[CAPABILITY {CAPS_AUTH}] Logged in"))
            }
            None => {
                log::info!("IMAP 登录失败：{login}（{}）", self.peer);
                Reply::No("[AUTHENTICATIONFAILED] Authentication failed.".into())
            }
        }
    }

    fn cmd_login(&mut self, p: &mut Parser<'_>) -> Reply {
        let args = (|| -> PResult<(String, String)> {
            p.sp()?;
            let login = p.string()?;
            p.sp()?;
            let password = p.string()?;
            Ok((login, password))
        })();
        match args {
            Ok((login, password)) => self.finish_login(&login, &password),
            Err(err) => Reply::Bad(err.to_string()),
        }
    }

    async fn cmd_authenticate(&mut self, p: &mut Parser<'_>) -> Result<Reply> {
        if self.user.is_some() {
            return Ok(Reply::Bad("Already logged in.".into()));
        }
        parse!(p.sp());
        let mechanism = parse!(p.atom()).to_ascii_uppercase();
        if mechanism != "PLAIN" {
            return Ok(Reply::No(
                "[CANNOT] Unsupported authentication mechanism".into(),
            ));
        }
        let response = if p.rest_is_empty() {
            self.push("+ ");
            self.flush().await?;
            let mut line = Vec::new();
            if self.reader.read_until(b'\n', &mut line).await? == 0 {
                bail!("客户端在 AUTHENTICATE 中断开连接");
            }
            String::from_utf8_lossy(&line).trim().to_owned()
        } else {
            parse!(p.atom())
        };
        if response == "*" {
            return Ok(Reply::Bad("Authentication aborted.".into()));
        }
        let decoded = if response == "=" {
            Vec::new()
        } else {
            match STANDARD.decode(response.as_bytes()) {
                Ok(d) => d,
                Err(_) => return Ok(Reply::Bad("Invalid base64 data.".into())),
            }
        };
        let parts: Vec<&[u8]> = decoded.split(|&b| b == 0).collect();
        if parts.len() != 3 {
            return Ok(Reply::No(
                "[AUTHENTICATIONFAILED] Authentication failed.".into(),
            ));
        }
        let login = String::from_utf8_lossy(parts[1]).into_owned();
        let password = String::from_utf8_lossy(parts[2]).into_owned();
        Ok(self.finish_login(&login, &password))
    }

    fn cmd_select(&mut self, user: &str, p: &mut Parser<'_>, read_only: bool) -> Reply {
        parse_reply!(p.sp());
        let name = parse_reply!(mailbox_arg(p));
        // 选择失败也会取消之前的选中状态。
        self.selected = None;
        let info = self.shared.read(|s| {
            s.mailbox(user, &name).map(|mb| {
                (
                    mb.name.clone(),
                    mb.uidvalidity,
                    mb.uidnext,
                    mb.messages
                        .iter()
                        .map(|m| (m.uid, m.flags.clone()))
                        .collect::<Vec<_>>(),
                )
            })
        });
        let Some((mailbox, uidvalidity, uidnext, messages)) = info else {
            return Reply::No(StateError::NoMailbox(name).imap_text());
        };
        let permanent = if read_only {
            "()".to_owned()
        } else {
            format!("{} \\*)", SYSTEM_FLAGS.trim_end_matches(')'))
        };
        self.push(&format!("* FLAGS {SYSTEM_FLAGS}"));
        self.push(&format!(
            "* OK [PERMANENTFLAGS {permanent}] Flags permitted."
        ));
        self.push(&format!("* {} EXISTS", messages.len()));
        self.push("* 0 RECENT");
        if let Some(idx) = messages.iter().position(|(_, f)| !has_flag(f, r"\Seen")) {
            self.push(&format!("* OK [UNSEEN {}] First unseen.", idx + 1));
        }
        self.push(&format!("* OK [UIDVALIDITY {uidvalidity}] UIDs valid"));
        self.push(&format!("* OK [UIDNEXT {uidnext}] Predicted next UID"));
        self.selected = Some(Selected {
            mailbox,
            uidvalidity,
            read_only,
            view: messages.iter().map(|(uid, _)| *uid).collect(),
            known_flags: messages.into_iter().collect(),
            high_uid: uidnext.saturating_sub(1),
        });
        if read_only {
            Reply::Ok("[READ-ONLY] Examine completed.".into())
        } else {
            Reply::Ok("[READ-WRITE] Select completed.".into())
        }
    }

    fn cmd_mailbox_admin(&mut self, user: &str, cmd: &str, p: &mut Parser<'_>) -> Reply {
        parse_reply!(p.sp());
        let name = parse_reply!(mailbox_arg(p));
        let result = self.shared.write(|s| match cmd {
            "CREATE" => s.create_mailbox(user, &name, None),
            "DELETE" => s.delete_mailbox(user, &name),
            _ => {
                let subscribe = cmd == "SUBSCRIBE";
                if let Ok(mb) = s.mailbox_mut(user, &name) {
                    mb.subscribed = subscribe;
                }
                Ok(())
            }
        });
        match result {
            Ok(()) => {
                if cmd != "SUBSCRIBE" && cmd != "UNSUBSCRIBE" {
                    log::info!("IMAP {user} {cmd} {name}");
                }
                Reply::Ok(format!("{cmd} completed."))
            }
            Err(err) => Reply::No(err.imap_text()),
        }
    }

    fn cmd_rename(&mut self, user: &str, p: &mut Parser<'_>) -> Reply {
        parse_reply!(p.sp());
        let old = parse_reply!(mailbox_arg(p));
        parse_reply!(p.sp());
        let new = parse_reply!(mailbox_arg(p));
        match self.shared.write(|s| s.rename_mailbox(user, &old, &new)) {
            Ok(()) => {
                log::info!("IMAP {user} RENAME {old} -> {new}");
                // 自己选中的文件夹（或其子文件夹）被改名时跟着改，INBOX 改名后仍选中 INBOX。
                if old != INBOX
                    && let Some(sel) = self.selected.as_mut()
                {
                    if sel.mailbox == old {
                        sel.mailbox = new.clone();
                    } else if let Some(rest) =
                        sel.mailbox.strip_prefix(&format!("{old}{DELIMITER}"))
                    {
                        sel.mailbox = format!("{new}{DELIMITER}{rest}");
                    }
                }
                Reply::Ok("RENAME completed.".into())
            }
            Err(err) => Reply::No(err.imap_text()),
        }
    }

    fn list_entries(&self, user: &str) -> Vec<ListEntry> {
        let real: Vec<ListEntry> = self.shared.read(|s| {
            s.user(user)
                .map(|u| {
                    u.mailboxes
                        .values()
                        .map(|m| ListEntry {
                            name: m.name.clone(),
                            special_use: m.special_use,
                            subscribed: m.subscribed,
                            noselect: false,
                        })
                        .collect()
                })
                .unwrap_or_default()
        });
        let names: BTreeSet<String> = real.iter().map(|e| e.name.clone()).collect();
        let mut implied = BTreeSet::new();
        for name in &names {
            let mut prefix = String::new();
            let parts: Vec<&str> = name.split(DELIMITER).collect();
            for part in &parts[..parts.len().saturating_sub(1)] {
                if !prefix.is_empty() {
                    prefix.push(DELIMITER);
                }
                prefix.push_str(part);
                if !names.contains(&prefix) {
                    implied.insert(prefix.clone());
                }
            }
        }
        let mut entries = real;
        entries.extend(implied.into_iter().map(|name| ListEntry {
            name,
            special_use: None,
            subscribed: false,
            noselect: true,
        }));
        entries.sort_by(|a, b| (a.name != INBOX, &a.name).cmp(&(b.name != INBOX, &b.name)));
        entries
    }

    fn cmd_list(&mut self, user: &str, p: &mut Parser<'_>, lsub: bool) -> Reply {
        parse_reply!(p.sp());
        let mut special_only = false;
        let mut subscribed_only = lsub;
        if p.peek() == Some(b'(') {
            for opt in parse_reply!(p.paren_list()) {
                match opt.to_ascii_uppercase().as_str() {
                    "SPECIAL-USE" => special_only = true,
                    "SUBSCRIBED" => subscribed_only = true,
                    _ => {}
                }
            }
            parse_reply!(p.sp());
        }
        let reference = parse_reply!(p.string());
        parse_reply!(p.sp());
        let patterns = if p.peek() == Some(b'(') {
            parse_reply!(p.paren_list())
        } else {
            vec![parse_reply!(p.string())]
        };
        let word = if lsub { "LSUB" } else { "LIST" };
        let entries = self.list_entries(user);
        let mut lines = Vec::new();
        for pattern in patterns {
            if pattern.is_empty() {
                lines.push(format!("* {word} (\\Noselect) \"{DELIMITER}\" \"\""));
                continue;
            }
            let mut full = mutf7::decode(&format!("{reference}{pattern}"));
            if full.len() >= INBOX.len()
                && full.is_char_boundary(INBOX.len())
                && full[..INBOX.len()].eq_ignore_ascii_case(INBOX)
            {
                full.replace_range(..INBOX.len(), INBOX);
            }
            let pattern_chars: Vec<char> = full.chars().collect();
            for entry in &entries {
                let name_chars: Vec<char> = entry.name.chars().collect();
                if !list_match(&pattern_chars, &name_chars)
                    || (special_only && entry.special_use.is_none())
                    || (subscribed_only && !entry.subscribed)
                {
                    continue;
                }
                let prefix = format!("{}{DELIMITER}", entry.name);
                let has_children = entries.iter().any(|e| e.name.starts_with(&prefix));
                let mut attrs = Vec::new();
                if entry.noselect {
                    attrs.push(r"\Noselect");
                }
                attrs.push(if has_children {
                    r"\HasChildren"
                } else {
                    r"\HasNoChildren"
                });
                if let Some(special) = entry.special_use {
                    attrs.push(special.attribute());
                }
                lines.push(format!(
                    "* {word} ({}) \"{DELIMITER}\" {}",
                    attrs.join(" "),
                    quote(&mutf7::encode(&entry.name))
                ));
            }
        }
        for line in lines {
            self.push(&line);
        }
        Reply::Ok(format!("{word} completed."))
    }

    fn cmd_status(&mut self, user: &str, p: &mut Parser<'_>) -> Reply {
        parse_reply!(p.sp());
        let name = parse_reply!(mailbox_arg(p));
        parse_reply!(p.sp());
        let items = parse_reply!(p.paren_list());
        let counts = self.shared.read(|s| {
            s.mailbox(user, &name).map(|mb| {
                (
                    mb.messages.len(),
                    mb.unseen(),
                    mb.uidvalidity,
                    mb.uidnext,
                    mb.messages.iter().map(StoredMessage::size).sum::<usize>(),
                )
            })
        });
        let Some((messages, unseen, uidvalidity, uidnext, size)) = counts else {
            return Reply::No(StateError::NoMailbox(name).imap_text());
        };
        let mut parts = Vec::new();
        for item in items {
            let upper = item.to_ascii_uppercase();
            let value = match upper.as_str() {
                "MESSAGES" => messages.to_string(),
                "RECENT" => "0".to_owned(),
                "UNSEEN" => unseen.to_string(),
                "UIDVALIDITY" => uidvalidity.to_string(),
                "UIDNEXT" => uidnext.to_string(),
                "SIZE" => size.to_string(),
                other => return Reply::Bad(format!("Invalid status item: {other}")),
            };
            parts.push(format!("{upper} {value}"));
        }
        self.push(&format!(
            "* STATUS {} ({})",
            quote(&mutf7::encode(&name)),
            parts.join(" ")
        ));
        Reply::Ok("Status completed.".into())
    }

    fn cmd_append(&mut self, user: &str, p: &mut Parser<'_>) -> Reply {
        parse_reply!(p.sp());
        let name = parse_reply!(mailbox_arg(p));
        parse_reply!(p.sp());
        let flags = if p.peek() == Some(b'(') {
            let flags = parse_reply!(p.paren_list());
            parse_reply!(p.sp());
            flags
        } else {
            Vec::new()
        };
        let date = if p.peek() == Some(b'"') {
            let text = String::from_utf8_lossy(&parse_reply!(p.quoted())).into_owned();
            let Some(date) = parser::parse_date_time(&text) else {
                return Reply::Bad(format!("Invalid date-time: {text}"));
            };
            parse_reply!(p.sp());
            date
        } else {
            chrono::Local::now().fixed_offset()
        };
        if p.peek() != Some(0) {
            return Reply::Bad("Expected message literal.".into());
        }
        let data = parse_reply!(p.literal());
        let raw = normalize_crlf(&data);
        if raw.is_empty() {
            return Reply::No("Can't save an empty message.".into());
        }
        let flags = flag_set(&flags);
        match self
            .shared
            .write(|s| s.append(user, &name, Arc::from(raw), flags, date))
        {
            Ok((uidvalidity, uid)) => {
                log::info!("IMAP {user} APPEND {name} -> UID {uid}");
                Reply::Ok(format!("[APPENDUID {uidvalidity} {uid}] Append completed."))
            }
            Err(StateError::NoMailbox(n)) => Reply::No(format!(
                "[TRYCREATE] Mailbox doesn't exist: {}",
                mutf7::encode(&n)
            )),
            Err(err) => Reply::No(err.imap_text()),
        }
    }

    async fn cmd_idle(&mut self) -> Result<Reply> {
        self.push("+ idling");
        self.flush().await?;
        let mut buf = Vec::new();
        loop {
            // 先标记已读版本再比对视图，之后的任何变化都会唤醒下面的 changed()。
            self.changes.borrow_and_update();
            self.sync_view(true, true);
            if !self.out.is_empty() {
                self.flush().await?;
            }
            tokio::select! {
                read = self.reader.read_until(b'\n', &mut buf) => {
                    if read? == 0 {
                        bail!("客户端在 IDLE 中断开连接");
                    }
                    let line = String::from_utf8_lossy(&buf).trim().to_owned();
                    buf.clear();
                    return Ok(if line.eq_ignore_ascii_case("DONE") {
                        Reply::Ok("IDLE terminated.".into())
                    } else {
                        Reply::Bad("Expected DONE.".into())
                    });
                }
                changed = self.changes.changed() => {
                    if changed.is_err() {
                        bail!("服务正在停止");
                    }
                }
                () = tokio::time::sleep(IDLE_KEEPALIVE) => {
                    self.push("* OK Still here");
                }
            }
        }
    }

    fn cmd_close(&mut self, user: &str, expunge: bool) -> Reply {
        if let Some(sel) = self.selected.take()
            && expunge
            && !sel.read_only
        {
            self.shared.write(|s| {
                if let Ok(mb) = s.mailbox_mut(user, &sel.mailbox)
                    && mb.uidvalidity == sel.uidvalidity
                {
                    mb.messages.retain(|m| !has_flag(&m.flags, r"\Deleted"));
                }
            });
        }
        Reply::Ok(if expunge {
            "Close completed.".into()
        } else {
            "Unselect completed.".into()
        })
    }

    /// 选中文件夹里按序号集合或 UID 集合命中的邮件：`(序号, UID)`。
    fn targets(&self, set: &SeqSet, uid: bool) -> Vec<(usize, u32)> {
        let Some(sel) = self.selected.as_ref() else {
            return Vec::new();
        };
        let max_seq = sel.view.len() as u32;
        let max_uid = sel.view.last().copied().unwrap_or(0);
        sel.view
            .iter()
            .enumerate()
            .filter(|&(idx, &u)| {
                if uid {
                    set.contains(u, max_uid)
                } else {
                    set.contains(idx as u32 + 1, max_seq)
                }
            })
            .map(|(idx, &u)| (idx + 1, u))
            .collect()
    }

    fn selected_key(&self) -> (String, u32, bool) {
        let sel = self.selected.as_ref().expect("调用方已确认选中了文件夹");
        (sel.mailbox.clone(), sel.uidvalidity, sel.read_only)
    }

    fn cmd_expunge(&mut self, user: &str, uid: bool, p: &mut Parser<'_>) -> Reply {
        let set = if uid {
            parse_reply!(p.sp());
            Some(parse_reply!(SeqSet::parse(&parse_reply!(p.atom()))))
        } else {
            None
        };
        let (mailbox, uidvalidity, read_only) = self.selected_key();
        if read_only {
            return Reply::No("Mailbox is read-only.".into());
        }
        let max_uid = self
            .selected
            .as_ref()
            .and_then(|s| s.view.last().copied())
            .unwrap_or(0);
        let removed = self.shared.write(|s| {
            let Ok(mb) = s.mailbox_mut(user, &mailbox) else {
                return 0;
            };
            if mb.uidvalidity != uidvalidity {
                return 0;
            }
            let before = mb.messages.len();
            mb.messages.retain(|m| {
                let in_set = set.as_ref().is_none_or(|s| s.contains(m.uid, max_uid));
                !(in_set && has_flag(&m.flags, r"\Deleted"))
            });
            before - mb.messages.len()
        });
        if removed > 0 {
            log::info!("IMAP {user} EXPUNGE {mailbox}：删除 {removed} 封");
        }
        // 对应的 `* n EXPUNGE` 由命令结束时的视图同步发出。
        Reply::Ok("Expunge completed.".into())
    }

    fn cmd_search(&mut self, user: &str, uid: bool, p: &mut Parser<'_>) -> Reply {
        parse_reply!(p.sp());
        let (charset, key) = parse_reply!(parser::parse_search(p));
        if let Some(cs) = charset
            && !cs.eq_ignore_ascii_case("UTF-8")
            && !cs.eq_ignore_ascii_case("US-ASCII")
        {
            return Reply::No("[BADCHARSET (UTF-8 US-ASCII)] Unsupported charset.".into());
        }
        let Some(sel) = self.selected.as_ref() else {
            return Reply::Bad("No mailbox selected.".into());
        };
        let max_seq = sel.view.len() as u32;
        let max_uid = sel.view.last().copied().unwrap_or(0);
        let hits: Vec<u32> = self.shared.read(|s| {
            let Some(mb) = s
                .mailbox(user, &sel.mailbox)
                .filter(|mb| mb.uidvalidity == sel.uidvalidity)
            else {
                return Vec::new();
            };
            sel.view
                .iter()
                .enumerate()
                .filter_map(|(idx, &u)| {
                    let msg = mb.find(u)?;
                    let seq = idx as u32 + 1;
                    Candidate::new(seq, msg, max_seq, max_uid)
                        .matches(&key)
                        .then_some(if uid { u } else { seq })
                })
                .collect()
        });
        let mut line = String::from("* SEARCH");
        for hit in hits {
            line.push(' ');
            line.push_str(&hit.to_string());
        }
        self.push(&line);
        Reply::Ok("Search completed.".into())
    }

    fn cmd_fetch(&mut self, user: &str, uid: bool, p: &mut Parser<'_>) -> Reply {
        parse_reply!(p.sp());
        let set = parse_reply!(SeqSet::parse(&parse_reply!(p.atom())));
        parse_reply!(p.sp());
        let mut atts = parse_reply!(parser::parse_fetch_atts(p));
        if uid && !atts.contains(&FetchAtt::Uid) {
            atts.insert(0, FetchAtt::Uid);
        }
        let targets = self.targets(&set, uid);
        let (mailbox, uidvalidity, read_only) = self.selected_key();
        let set_seen = !read_only && atts.iter().any(FetchAtt::sets_seen);
        let fetched: Vec<(usize, StoredMessage, bool)> = if set_seen {
            self.shared.write(|s| {
                let Ok(mb) = s.mailbox_mut(user, &mailbox) else {
                    return Vec::new();
                };
                if mb.uidvalidity != uidvalidity {
                    return Vec::new();
                }
                targets
                    .iter()
                    .filter_map(|&(seq, u)| {
                        let msg = mb.find_mut(u)?;
                        let newly = msg.flags.insert(r"\Seen".to_owned());
                        Some((seq, msg.clone(), newly))
                    })
                    .collect()
            })
        } else {
            self.shared.read(|s| {
                let Some(mb) = s
                    .mailbox(user, &mailbox)
                    .filter(|mb| mb.uidvalidity == uidvalidity)
                else {
                    return Vec::new();
                };
                targets
                    .iter()
                    .filter_map(|&(seq, u)| Some((seq, mb.find(u)?.clone(), false)))
                    .collect()
            })
        };
        let reports_flags = atts.contains(&FetchAtt::Flags);
        for (seq, msg, newly) in &fetched {
            render::push_fetch(&mut self.out, *seq, msg, &atts, *newly);
            if (reports_flags || *newly)
                && let Some(sel) = self.selected.as_mut()
            {
                sel.known_flags.insert(msg.uid, msg.flags.clone());
            }
        }
        Reply::Ok("Fetch completed.".into())
    }

    fn cmd_store(&mut self, user: &str, uid: bool, p: &mut Parser<'_>) -> Reply {
        parse_reply!(p.sp());
        let set = parse_reply!(SeqSet::parse(&parse_reply!(p.atom())));
        parse_reply!(p.sp());
        let item = parse_reply!(p.atom()).to_ascii_uppercase();
        parse_reply!(p.sp());
        let flags = flag_set(&parse_reply!(p.flag_list()));
        let (base, silent) = match item.strip_suffix(".SILENT") {
            Some(base) => (base.to_owned(), true),
            None => (item.clone(), false),
        };
        let mode = match base.as_str() {
            "FLAGS" => StoreMode::Replace,
            "+FLAGS" => StoreMode::Add,
            "-FLAGS" => StoreMode::Remove,
            _ => return Reply::Bad(format!("Invalid store item: {item}")),
        };
        let (mailbox, uidvalidity, read_only) = self.selected_key();
        if read_only {
            return Reply::No("Mailbox is read-only.".into());
        }
        let targets = self.targets(&set, uid);
        let updated: Vec<(usize, u32, FlagSet)> = self.shared.write(|s| {
            let Ok(mb) = s.mailbox_mut(user, &mailbox) else {
                return Vec::new();
            };
            if mb.uidvalidity != uidvalidity {
                return Vec::new();
            }
            targets
                .iter()
                .filter_map(|&(seq, u)| {
                    let msg = mb.find_mut(u)?;
                    match mode {
                        StoreMode::Replace => msg.flags = flags.clone(),
                        StoreMode::Add => msg.flags.extend(flags.iter().cloned()),
                        StoreMode::Remove => msg.flags.retain(|f| !has_flag(&flags, f)),
                    }
                    Some((seq, u, msg.flags.clone()))
                })
                .collect()
        });
        for (seq, u, new_flags) in updated {
            if !silent {
                let uid_part = if uid {
                    format!("UID {u} ")
                } else {
                    String::new()
                };
                self.push(&format!(
                    "* {seq} FETCH ({uid_part}FLAGS {})",
                    flags_list(&new_flags)
                ));
            }
            if let Some(sel) = self.selected.as_mut() {
                sel.known_flags.insert(u, new_flags);
            }
        }
        Reply::Ok("Store completed.".into())
    }

    fn cmd_copy(&mut self, user: &str, uid: bool, p: &mut Parser<'_>, is_move: bool) -> Reply {
        parse_reply!(p.sp());
        let set = parse_reply!(SeqSet::parse(&parse_reply!(p.atom())));
        parse_reply!(p.sp());
        let dest = parse_reply!(mailbox_arg(p));
        let (mailbox, uidvalidity, read_only) = self.selected_key();
        if is_move && read_only {
            return Reply::No("Mailbox is read-only.".into());
        }
        if is_move && dest == mailbox {
            return Reply::No("[CANNOT] Can't move messages to the same mailbox.".into());
        }
        let uids: Vec<u32> = self
            .targets(&set, uid)
            .into_iter()
            .map(|(_, u)| u)
            .collect();
        let result = self
            .shared
            .write(|s| -> Result<(u32, Vec<u32>, Vec<u32>), StateError> {
                let source = s
                    .mailbox(user, &mailbox)
                    .filter(|mb| mb.uidvalidity == uidvalidity)
                    .ok_or_else(|| StateError::NoMailbox(mailbox.clone()))?;
                let picked: Vec<StoredMessage> = uids
                    .iter()
                    .filter_map(|&u| source.find(u).cloned())
                    .collect();
                let target = s.mailbox_mut(user, &dest)?;
                let mut src_uids = Vec::with_capacity(picked.len());
                let mut dst_uids = Vec::with_capacity(picked.len());
                for msg in picked {
                    dst_uids.push(target.append(msg.raw, msg.flags, msg.internal_date));
                    src_uids.push(msg.uid);
                }
                let dest_uidvalidity = target.uidvalidity;
                if is_move {
                    let source = s.mailbox_mut(user, &mailbox)?;
                    source.messages.retain(|m| !src_uids.contains(&m.uid));
                }
                Ok((dest_uidvalidity, src_uids, dst_uids))
            });
        let word = if is_move { "Move" } else { "Copy" };
        match result {
            Ok((_, src, _)) if src.is_empty() => {
                Reply::Ok(format!("{word} completed (no messages)."))
            }
            Ok((dest_uv, src, dst)) => {
                log::info!(
                    "IMAP {user} {} {mailbox} -> {dest}：{} 封",
                    word.to_ascii_uppercase(),
                    src.len()
                );
                let code = format!(
                    "[COPYUID {dest_uv} {} {}]",
                    format_uid_set(&src),
                    format_uid_set(&dst)
                );
                if is_move {
                    // RFC 6851：COPYUID 放在 EXPUNGE 之前的无标签 OK 里。
                    self.push(&format!("* OK {code} Moved UIDs."));
                    Reply::Ok("Move completed.".into())
                } else {
                    Reply::Ok(format!("{code} Copy completed."))
                }
            }
            Err(StateError::NoMailbox(n)) if n == dest => Reply::No(format!(
                "[TRYCREATE] Mailbox doesn't exist: {}",
                mutf7::encode(&n)
            )),
            Err(err) => Reply::No(err.imap_text()),
        }
    }

    /// 把选中文件夹的最新状态同步给客户端：
    /// 被删的邮件发 `EXPUNGE`（允许时），新邮件发 `EXISTS`，`report_flags` 时把别处改过的标记发 `FETCH`。
    fn sync_view(&mut self, allow_expunge: bool, report_flags: bool) {
        let Some(user) = self.user.as_deref() else {
            return;
        };
        let Some(sel) = self.selected.as_mut() else {
            return;
        };
        let current: Vec<(u32, FlagSet)> = self
            .shared
            .read(|s| {
                let mb = s.mailbox(user, &sel.mailbox)?;
                (mb.uidvalidity == sel.uidvalidity).then(|| {
                    mb.messages
                        .iter()
                        .map(|m| (m.uid, m.flags.clone()))
                        .collect()
                })
            })
            .unwrap_or_default();
        let mut lines = Vec::new();
        if allow_expunge {
            let alive: HashSet<u32> = current.iter().map(|(u, _)| *u).collect();
            // 从后往前发，前面的序号不受影响。
            for idx in (0..sel.view.len()).rev() {
                let u = sel.view[idx];
                if !alive.contains(&u) {
                    lines.push(format!("* {} EXPUNGE", idx + 1));
                    sel.view.remove(idx);
                    sel.known_flags.remove(&u);
                }
            }
        }
        let mut added = false;
        for (u, flags) in &current {
            if *u > sel.high_uid {
                sel.view.push(*u);
                sel.known_flags.insert(*u, flags.clone());
                sel.high_uid = *u;
                added = true;
            }
        }
        if added {
            lines.push(format!("* {} EXISTS", sel.view.len()));
        }
        if report_flags {
            let latest: HashMap<u32, &FlagSet> = current.iter().map(|(u, f)| (*u, f)).collect();
            for (idx, u) in sel.view.iter().enumerate() {
                if let Some(flags) = latest.get(u)
                    && sel.known_flags.get(u) != Some(*flags)
                {
                    lines.push(format!(
                        "* {} FETCH (UID {u} FLAGS {})",
                        idx + 1,
                        flags_list(flags)
                    ));
                    sel.known_flags.insert(*u, (*flags).clone());
                }
            }
        }
        for line in lines {
            self.push(&line);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_trailing_literals() {
        assert_eq!(
            trailing_literal(b"A1 APPEND \"Sent\" (\\Seen) {42}"),
            Some((25, 42, false))
        );
        assert_eq!(trailing_literal(b"A1 LOGIN a {3+}"), Some((11, 3, true)));
        assert_eq!(trailing_literal(b"A1 NOOP"), None);
        assert_eq!(trailing_literal(b"A1 X {abc}"), None);
    }

    #[test]
    fn list_wildcards() {
        let m = |p: &str, n: &str| {
            list_match(
                &p.chars().collect::<Vec<_>>(),
                &n.chars().collect::<Vec<_>>(),
            )
        };
        assert!(m("*", "项目/2026"));
        assert!(m("%", "项目"));
        assert!(!m("%", "项目/2026"));
        assert!(m("项目/%", "项目/2026"));
        assert!(m("INBOX", "INBOX"));
        assert!(!m("Sent", "Sent/Old"));
    }
}
