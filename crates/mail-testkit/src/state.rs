//! 假服务商的内存数据：用户、文件夹、邮件，以及给 IDLE 用的变更通知。
//!
//! 所有协议会话共享同一份 [`ProviderState`]（`std::sync::Mutex`，锁内绝不 `.await`）。
//! 每次写操作都会递增 `watch` 通道里的版本号，正在 IDLE 的连接据此重新比对自己看到的视图。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, FixedOffset};
use serde::Serialize;
use tokio::sync::watch;

use crate::{mime, mutf7};

/// 文件夹层级分隔符。
pub(crate) const DELIMITER: char = '/';
/// 收件箱的规范名字（大小写不敏感）。
pub(crate) const INBOX: &str = "INBOX";

/// 一封邮件的标记集合（系统标记用规范大小写，如 `\Seen`）。
pub(crate) type FlagSet = BTreeSet<String>;

const SYSTEM_FLAGS: [&str; 5] = [r"\Seen", r"\Answered", r"\Flagged", r"\Deleted", r"\Draft"];

/// 规整一个标记：系统标记统一大小写，`\Recent` 是会话级标记不保存，空串忽略。
pub(crate) fn normalize_flag(flag: &str) -> Option<String> {
    let flag = flag.trim();
    if flag.is_empty() || flag.eq_ignore_ascii_case(r"\Recent") {
        return None;
    }
    if flag.starts_with('\\')
        && let Some(sys) = SYSTEM_FLAGS.iter().find(|s| s.eq_ignore_ascii_case(flag))
    {
        return Some((*sys).to_owned());
    }
    Some(flag.to_owned())
}

/// 标记集合里是否有某个标记（大小写不敏感）。
pub(crate) fn has_flag(flags: &FlagSet, flag: &str) -> bool {
    flags.iter().any(|f| f.eq_ignore_ascii_case(flag))
}

/// 把客户端给的标记列表规整成集合。
pub(crate) fn flag_set<S: AsRef<str>>(flags: &[S]) -> FlagSet {
    flags
        .iter()
        .filter_map(|f| normalize_flag(f.as_ref()))
        .collect()
}

/// 规整文件夹名：`inbox` 统一成 `INBOX`，去掉首尾空白与末尾的分隔符。
pub(crate) fn canonical_mailbox(name: &str) -> String {
    let trimmed = name.trim().trim_end_matches(DELIMITER);
    if trimmed.eq_ignore_ascii_case(INBOX) {
        return INBOX.to_owned();
    }
    if trimmed.len() > INBOX.len()
        && trimmed.is_char_boundary(INBOX.len())
        && trimmed[..INBOX.len()].eq_ignore_ascii_case(INBOX)
        && trimmed[INBOX.len()..].starts_with(DELIMITER)
    {
        return format!("{INBOX}{}", &trimmed[INBOX.len()..]);
    }
    trimmed.to_owned()
}

/// 把邮件原文里单独的 `\n` 换成 `\r\n`，保证 RFC822.SIZE 与线上 literal 长度一致。
pub(crate) fn normalize_crlf(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + raw.len() / 32);
    let mut prev = 0u8;
    for &b in raw {
        if b == b'\n' && prev != b'\r' {
            out.push(b'\r');
        }
        out.push(b);
        prev = b;
    }
    out
}

/// RFC 6154 SPECIAL-USE 文件夹用途。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
pub enum SpecialUse {
    Sent,
    Drafts,
    Trash,
    Junk,
    Archive,
}

impl SpecialUse {
    /// LIST 响应里的属性，如 `\Sent`。
    pub fn attribute(self) -> &'static str {
        match self {
            SpecialUse::Sent => r"\Sent",
            SpecialUse::Drafts => r"\Drafts",
            SpecialUse::Trash => r"\Trash",
            SpecialUse::Junk => r"\Junk",
            SpecialUse::Archive => r"\Archive",
        }
    }
}

/// 服务器上保存的一封邮件。
#[derive(Clone, Debug)]
pub(crate) struct StoredMessage {
    pub uid: u32,
    pub flags: FlagSet,
    pub internal_date: DateTime<FixedOffset>,
    /// 原文（已规整成 CRLF）；复制、移动时共享同一份字节。
    pub raw: Arc<[u8]>,
}

impl StoredMessage {
    pub fn size(&self) -> usize {
        self.raw.len()
    }

    pub fn seen(&self) -> bool {
        has_flag(&self.flags, r"\Seen")
    }
}

/// 一个文件夹：固定的 UIDVALIDITY，单调递增的 UID。
#[derive(Clone, Debug)]
pub(crate) struct Mailbox {
    pub name: String,
    pub special_use: Option<SpecialUse>,
    pub uidvalidity: u32,
    pub uidnext: u32,
    /// 按 UID 升序排列，下标 + 1 就是新 SELECT 时的序号。
    pub messages: Vec<StoredMessage>,
    pub subscribed: bool,
}

impl Mailbox {
    fn new(name: String, special_use: Option<SpecialUse>, uidvalidity: u32) -> Mailbox {
        Mailbox {
            name,
            special_use,
            uidvalidity,
            uidnext: 1,
            messages: Vec::new(),
            subscribed: true,
        }
    }

    /// 追加一封邮件，返回分配到的 UID。
    pub fn append(
        &mut self,
        raw: Arc<[u8]>,
        flags: FlagSet,
        internal_date: DateTime<FixedOffset>,
    ) -> u32 {
        let uid = self.uidnext;
        self.uidnext += 1;
        self.messages.push(StoredMessage {
            uid,
            flags,
            internal_date,
            raw,
        });
        uid
    }

    pub fn find(&self, uid: u32) -> Option<&StoredMessage> {
        self.messages
            .binary_search_by_key(&uid, |m| m.uid)
            .ok()
            .map(|idx| &self.messages[idx])
    }

    pub fn find_mut(&mut self, uid: u32) -> Option<&mut StoredMessage> {
        self.messages
            .binary_search_by_key(&uid, |m| m.uid)
            .ok()
            .map(|idx| &mut self.messages[idx])
    }

    pub fn unseen(&self) -> usize {
        self.messages.iter().filter(|m| !m.seen()).count()
    }

    fn snapshot(&self) -> MailboxSnapshot {
        MailboxSnapshot {
            name: self.name.clone(),
            special_use: self.special_use,
            uidvalidity: self.uidvalidity,
            uidnext: self.uidnext,
            messages: self.messages.iter().map(message_snapshot).collect(),
        }
    }
}

fn message_snapshot(msg: &StoredMessage) -> MessageSnapshot {
    let part = mime::MimePart::parse(&msg.raw);
    let message_id = part.field("message-id").map(|v| {
        String::from_utf8_lossy(v)
            .trim()
            .trim_start_matches('<')
            .trim_end_matches('>')
            .to_owned()
    });
    let subject = part
        .field("subject")
        .map(mime::decode_header_text)
        .unwrap_or_default();
    MessageSnapshot {
        uid: msg.uid,
        flags: msg.flags.iter().cloned().collect(),
        internal_date: msg.internal_date.timestamp(),
        size: msg.size(),
        message_id,
        subject,
        raw: msg.raw.to_vec(),
    }
}

/// 一个用户（邮箱账户）。
#[derive(Clone, Debug)]
pub(crate) struct UserAccount {
    /// 配置里写的邮箱（保留原样大小写）。
    pub email: String,
    pub password: String,
    pub mailboxes: BTreeMap<String, Mailbox>,
}

/// 文件夹操作失败的原因，`imap_text` 给出带响应码的 IMAP 文本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StateError {
    NoUser(String),
    NoMailbox(String),
    Exists(String),
    HasChildren(String),
    NoMessage(u32),
    Forbidden(String),
}

impl StateError {
    pub fn imap_text(&self) -> String {
        match self {
            StateError::NoUser(user) => format!("No such user: {user}"),
            StateError::NoMailbox(name) => {
                format!(
                    "[NONEXISTENT] Mailbox doesn't exist: {}",
                    mutf7::encode(name)
                )
            }
            StateError::Exists(name) => {
                format!(
                    "[ALREADYEXISTS] Mailbox already exists: {}",
                    mutf7::encode(name)
                )
            }
            StateError::HasChildren(name) => format!(
                "[INUSE] Mailbox has children, delete them first: {}",
                mutf7::encode(name)
            ),
            StateError::NoMessage(uid) => format!("[NONEXISTENT] No such message: UID {uid}"),
            StateError::Forbidden(reason) => format!("[CANNOT] {reason}"),
        }
    }
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StateError::NoUser(user) => write!(f, "没有这个用户：{user}"),
            StateError::NoMailbox(name) => write!(f, "文件夹不存在：{name}"),
            StateError::Exists(name) => write!(f, "文件夹已存在：{name}"),
            StateError::HasChildren(name) => write!(f, "文件夹「{name}」下还有子文件夹"),
            StateError::NoMessage(uid) => write!(f, "邮件不存在：UID {uid}"),
            StateError::Forbidden(reason) => write!(f, "{reason}"),
        }
    }
}

impl std::error::Error for StateError {}

/// SMTP 收下的一封信（本地收件人已投递，外部收件人只记录）。
#[derive(Clone, Debug, Serialize)]
pub struct SmtpRecord {
    /// 认证用户；未认证投递（只发给本地用户）为 `None`。
    pub auth_user: Option<String>,
    /// 信封发件人（`MAIL FROM`）。
    pub mail_from: String,
    /// 已投递到收件箱的本地收件人。
    pub local_recipients: Vec<String>,
    /// 只记录、不投递的外部收件人。
    pub external_recipients: Vec<String>,
    /// 收信时间（Unix 秒）。
    pub received_at: i64,
    /// 客户端提交的原文（未加 `Received` 等追踪头）。
    #[serde(skip)]
    pub raw: Vec<u8>,
}

/// 整个假服务商的数据。
#[derive(Debug)]
pub(crate) struct ProviderState {
    pub users: BTreeMap<String, UserAccount>,
    next_uidvalidity: u32,
    pub smtp_log: Vec<SmtpRecord>,
}

impl ProviderState {
    pub fn new(uidvalidity_base: u32) -> ProviderState {
        ProviderState {
            users: BTreeMap::new(),
            next_uidvalidity: uidvalidity_base.max(1),
            smtp_log: Vec::new(),
        }
    }

    fn alloc_uidvalidity(&mut self) -> u32 {
        let uv = self.next_uidvalidity;
        self.next_uidvalidity = self.next_uidvalidity.checked_add(1).unwrap_or(1);
        uv
    }

    /// 新增用户，并建好收件箱与常用的特殊文件夹。
    pub fn add_user(&mut self, email: &str, password: &str) -> Result<(), String> {
        let key = email.trim().to_ascii_lowercase();
        if key.is_empty() || !key.contains('@') {
            return Err(format!("用户邮箱格式不对：{email}"));
        }
        if self.users.contains_key(&key) {
            return Err(format!("用户重复：{email}"));
        }
        let mut account = UserAccount {
            email: email.trim().to_owned(),
            password: password.to_owned(),
            mailboxes: BTreeMap::new(),
        };
        let defaults = [
            (INBOX, None),
            ("Sent", Some(SpecialUse::Sent)),
            ("Drafts", Some(SpecialUse::Drafts)),
            ("Trash", Some(SpecialUse::Trash)),
            ("Junk", Some(SpecialUse::Junk)),
            ("Archive", Some(SpecialUse::Archive)),
        ];
        for (name, special) in defaults {
            let uv = self.alloc_uidvalidity();
            account
                .mailboxes
                .insert(name.to_owned(), Mailbox::new(name.to_owned(), special, uv));
        }
        self.users.insert(key, account);
        Ok(())
    }

    /// 校验登录名与密码，成功时返回用户的键（小写邮箱）。
    pub fn authenticate(&self, login: &str, password: &str) -> Option<String> {
        let key = login.trim().to_ascii_lowercase();
        let user = self.users.get(&key)?;
        (user.password == password).then_some(key)
    }

    pub fn user(&self, user: &str) -> Option<&UserAccount> {
        self.users.get(&user.to_ascii_lowercase())
    }

    pub fn user_mut(&mut self, user: &str) -> Result<&mut UserAccount, StateError> {
        self.users
            .get_mut(&user.to_ascii_lowercase())
            .ok_or_else(|| StateError::NoUser(user.to_owned()))
    }

    pub fn mailbox(&self, user: &str, name: &str) -> Option<&Mailbox> {
        self.user(user)?.mailboxes.get(&canonical_mailbox(name))
    }

    pub fn mailbox_mut(&mut self, user: &str, name: &str) -> Result<&mut Mailbox, StateError> {
        let name = canonical_mailbox(name);
        self.user_mut(user)?
            .mailboxes
            .get_mut(&name)
            .ok_or(StateError::NoMailbox(name))
    }

    /// 新建文件夹（中间层级不自动建，LIST 里以 `\Noselect` 呈现）。
    pub fn create_mailbox(
        &mut self,
        user: &str,
        name: &str,
        special_use: Option<SpecialUse>,
    ) -> Result<(), StateError> {
        let name = canonical_mailbox(name);
        if name.is_empty() || name.split(DELIMITER).any(str::is_empty) {
            return Err(StateError::Forbidden(format!(
                "Invalid mailbox name: {}",
                mutf7::encode(&name)
            )));
        }
        let uv = self.alloc_uidvalidity();
        let account = self.user_mut(user)?;
        if account.mailboxes.contains_key(&name) {
            return Err(StateError::Exists(name));
        }
        account
            .mailboxes
            .insert(name.clone(), Mailbox::new(name, special_use, uv));
        Ok(())
    }

    /// 删除文件夹（收件箱不能删，有子文件夹时拒绝）。
    pub fn delete_mailbox(&mut self, user: &str, name: &str) -> Result<(), StateError> {
        let name = canonical_mailbox(name);
        if name == INBOX {
            return Err(StateError::Forbidden("INBOX can't be deleted".into()));
        }
        let account = self.user_mut(user)?;
        if !account.mailboxes.contains_key(&name) {
            return Err(StateError::NoMailbox(name));
        }
        let prefix = format!("{name}{DELIMITER}");
        if account.mailboxes.keys().any(|k| k.starts_with(&prefix)) {
            return Err(StateError::HasChildren(name));
        }
        account.mailboxes.remove(&name);
        Ok(())
    }

    /// 重命名文件夹及其全部子文件夹；重命名收件箱时把邮件搬到新文件夹、收件箱清空。
    pub fn rename_mailbox(&mut self, user: &str, old: &str, new: &str) -> Result<(), StateError> {
        let old = canonical_mailbox(old);
        let new = canonical_mailbox(new);
        if new.is_empty() || new.split(DELIMITER).any(str::is_empty) {
            return Err(StateError::Forbidden(format!(
                "Invalid mailbox name: {}",
                mutf7::encode(&new)
            )));
        }
        let uv = self.alloc_uidvalidity();
        let account = self.user_mut(user)?;
        if !account.mailboxes.contains_key(&old) {
            return Err(StateError::NoMailbox(old));
        }
        if account.mailboxes.contains_key(&new) {
            return Err(StateError::Exists(new));
        }
        if new.starts_with(&format!("{old}{DELIMITER}")) {
            return Err(StateError::Forbidden(
                "Can't rename mailbox under itself".into(),
            ));
        }
        if old == INBOX {
            let inbox = account.mailboxes.get_mut(INBOX).expect("收件箱一定存在");
            let mut moved = Mailbox::new(new.clone(), None, uv);
            for msg in inbox.messages.drain(..) {
                moved.append(msg.raw, msg.flags, msg.internal_date);
            }
            account.mailboxes.insert(new, moved);
            return Ok(());
        }
        let prefix = format!("{old}{DELIMITER}");
        let names: Vec<String> = account
            .mailboxes
            .keys()
            .filter(|k| **k == old || k.starts_with(&prefix))
            .cloned()
            .collect();
        for name in names {
            let mut mailbox = account.mailboxes.remove(&name).expect("刚列出的文件夹");
            let renamed = format!("{new}{}", &name[old.len()..]);
            mailbox.name = renamed.clone();
            account.mailboxes.insert(renamed, mailbox);
        }
        Ok(())
    }

    /// 往文件夹追加一封邮件，返回 `(UIDVALIDITY, UID)`。
    pub fn append(
        &mut self,
        user: &str,
        mailbox: &str,
        raw: Arc<[u8]>,
        flags: FlagSet,
        internal_date: DateTime<FixedOffset>,
    ) -> Result<(u32, u32), StateError> {
        let mailbox = self.mailbox_mut(user, mailbox)?;
        let uid = mailbox.append(raw, flags, internal_date);
        Ok((mailbox.uidvalidity, uid))
    }

    pub fn snapshot(&self, user: &str, mailbox: &str) -> Option<MailboxSnapshot> {
        self.mailbox(user, mailbox).map(Mailbox::snapshot)
    }
}

/// 多个协议会话共享的数据与变更通知。
pub(crate) struct Shared {
    state: Mutex<ProviderState>,
    changes: watch::Sender<u64>,
    pub hostname: String,
}

impl Shared {
    pub fn new(state: ProviderState, hostname: String) -> Shared {
        let (changes, _) = watch::channel(0);
        Shared {
            state: Mutex::new(state),
            changes,
            hostname,
        }
    }

    fn lock(&self) -> MutexGuard<'_, ProviderState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 只读访问。
    pub fn read<T>(&self, f: impl FnOnce(&ProviderState) -> T) -> T {
        f(&self.lock())
    }

    /// 写访问；结束后通知所有正在等待变化的会话（IDLE）。
    pub fn write<T>(&self, f: impl FnOnce(&mut ProviderState) -> T) -> T {
        let out = f(&mut self.lock());
        self.changes.send_modify(|v| *v = v.wrapping_add(1));
        out
    }

    /// 订阅数据变化（值本身没有意义，只用来唤醒）。
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }
}

/// 某个文件夹的状态快照（给测试断言用）。
#[derive(Clone, Debug, Serialize)]
pub struct MailboxSnapshot {
    pub name: String,
    pub special_use: Option<SpecialUse>,
    pub uidvalidity: u32,
    pub uidnext: u32,
    pub messages: Vec<MessageSnapshot>,
}

impl MailboxSnapshot {
    /// 按 Message-ID（带不带尖括号都行）找邮件。
    pub fn by_message_id(&self, message_id: &str) -> Option<&MessageSnapshot> {
        let wanted = message_id
            .trim()
            .trim_start_matches('<')
            .trim_end_matches('>');
        self.messages
            .iter()
            .find(|m| m.message_id.as_deref() == Some(wanted))
    }

    /// 按解码后的主题精确匹配找邮件。
    pub fn by_subject(&self, subject: &str) -> Option<&MessageSnapshot> {
        self.messages.iter().find(|m| m.subject == subject)
    }

    pub fn by_uid(&self, uid: u32) -> Option<&MessageSnapshot> {
        self.messages.iter().find(|m| m.uid == uid)
    }

    /// 未读邮件数。
    pub fn unseen(&self) -> usize {
        self.messages.iter().filter(|m| !m.seen()).count()
    }
}

/// 一封邮件的状态快照。
#[derive(Clone, Debug, Serialize)]
pub struct MessageSnapshot {
    pub uid: u32,
    /// 标记，系统标记为规范大小写（`\Seen`、`\Flagged` …）。
    pub flags: Vec<String>,
    /// INTERNALDATE（Unix 秒）。
    pub internal_date: i64,
    pub size: usize,
    /// 不含尖括号的 Message-ID。
    pub message_id: Option<String>,
    /// 解码后的主题。
    pub subject: String,
    #[serde(skip)]
    pub raw: Vec<u8>,
}

impl MessageSnapshot {
    pub fn has_flag(&self, flag: &str) -> bool {
        self.flags.iter().any(|f| f.eq_ignore_ascii_case(flag))
    }

    pub fn seen(&self) -> bool {
        self.has_flag(r"\Seen")
    }

    pub fn flagged(&self) -> bool {
        self.has_flag(r"\Flagged")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<FixedOffset> {
        chrono::Utc::now().fixed_offset()
    }

    #[test]
    fn canonical_names_and_flags() {
        assert_eq!(canonical_mailbox("inbox"), "INBOX");
        assert_eq!(canonical_mailbox("Inbox/Sub"), "INBOX/Sub");
        assert_eq!(canonical_mailbox("项目/2026/"), "项目/2026");
        assert_eq!(normalize_flag(r"\seen").as_deref(), Some(r"\Seen"));
        assert_eq!(normalize_flag(r"\Recent"), None);
        assert_eq!(normalize_flag("$Label1").as_deref(), Some("$Label1"));
        assert_eq!(normalize_crlf(b"a\nb\r\nc\n"), b"a\r\nb\r\nc\r\n");
    }

    #[test]
    fn uids_are_monotonic_and_rename_keeps_children() {
        let mut st = ProviderState::new(100);
        st.add_user("alice@example.test", "pw").unwrap();
        assert!(st.authenticate("ALICE@example.test", "pw").is_some());
        assert!(st.authenticate("alice@example.test", "bad").is_none());

        let raw: Arc<[u8]> = Arc::from(&b"Subject: a\r\n\r\nx"[..]);
        let (uv, u1) = st
            .append(
                "alice@example.test",
                "INBOX",
                raw.clone(),
                FlagSet::new(),
                now(),
            )
            .unwrap();
        let (_, u2) = st
            .append("alice@example.test", "inbox", raw, FlagSet::new(), now())
            .unwrap();
        assert_eq!((u1, u2), (1, 2));
        assert_eq!(
            st.mailbox("alice@example.test", "INBOX")
                .unwrap()
                .uidvalidity,
            uv
        );

        st.create_mailbox("alice@example.test", "项目/2026", None)
            .unwrap();
        assert_eq!(
            st.create_mailbox("alice@example.test", "项目/2026", None),
            Err(StateError::Exists("项目/2026".into()))
        );
        st.create_mailbox("alice@example.test", "项目", None)
            .unwrap();
        assert!(matches!(
            st.delete_mailbox("alice@example.test", "项目"),
            Err(StateError::HasChildren(_))
        ));
        st.rename_mailbox("alice@example.test", "项目", "工程")
            .unwrap();
        assert!(st.mailbox("alice@example.test", "工程/2026").is_some());
        assert!(st.mailbox("alice@example.test", "项目/2026").is_none());
    }
}
