//! 异步 IMAP4rev1 客户端（RFC 3501 / RFC 6154 SPECIAL-USE / RFC 2971 ID / RFC 2177 IDLE / RFC 6851 MOVE）。
//!
//! 直接构建在 `tokio` + `tokio-rustls` 之上，重点照顾国内邮箱（QQ / 163 / 126）与 Gmail / Outlook 的实际习惯：
//! - 正确流式读取 `{N}\r\n<N bytes>` literal，避免正文与附件破坏协议帧；
//! - 登录成功后若服务器声明 `ID` 能力自动发送 RFC 2971 `ID`（解决 163/126 `Unsafe Login` 拒绝 SELECT）；
//! - 完整实现 Modified UTF-7 文件夹名编解码（`&XfJT0ZAB-` ↔ `已发送`）；
//! - 始终用 `BODY.PEEK` 拉信头与正文，不意外把未读邮件标为已读。

use std::collections::HashSet;
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use rustls_pki_types::ServerName;
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf,
};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio_rustls::client::TlsStream;

use crate::mime::{self, ParsedHeaders};
use crate::model::{Flags, FolderRole, Security, ServerConfig};
use crate::oauth::xoauth2_sasl_b64;
use crate::probe::imap_quote;
use crate::search::{
    DateBoundKind, SearchClauseKind, SearchQuery, StatusFilter, TextField, parse_query,
};
use crate::tls::{configure_tcp_keepalive, tls_connector};

/// 单次网络流式分块读写的块大小（32 KiB），用于无进展超时判定。
const IO_CHUNK_BYTES: usize = 32 * 1024;
/// 单条 IMAP literal 最大允许体积（64 MiB）。
const MAX_IMAP_LITERAL_BYTES: usize = 64 * 1024 * 1024;

/// 结构化 IMAP 协议错误，方便同步引擎区分「认证失败」「单条命令被拒（不拆连接）」与「断线/BYE」。
#[derive(Debug, thiserror::Error)]
pub enum ImapError {
    /// 服务器对单条命令返回带标签 `NO` 或 `BAD`（连接仍然健康同步，不必断开）。
    #[error("IMAP 命令失败（{status}）：{detail}")]
    CommandRejected { status: String, detail: String },
    /// 认证阶段被服务器拒绝（密码/授权码错误或 OAuth 令牌失效），不应死循环重试。
    #[error("IMAP 认证失败：{detail}")]
    AuthFailed { detail: String },
    /// 服务器主动发来 `* BYE` 断开连接。
    #[error("IMAP 服务器断开连接：{reason}")]
    Bye { reason: String },
}

/// 判断错误链中是否包含「单条命令被服务器拒绝（NO/BAD）」：此类错误不破坏协议帧，无需断开连接。
pub fn is_command_rejected(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<ImapError>(),
            Some(ImapError::CommandRejected { .. })
        )
    })
}

/// 判断错误链中是否包含明确的认证失败（需要用户重新授权或修改密码）。
pub fn is_auth_failed(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<ImapError>(),
            Some(ImapError::AuthFailed { .. })
        )
    })
}

/// IMAP 认证方式（传统密码/授权码或 OAuth2 `XOAUTH2` 令牌）。
#[derive(Clone, Copy, Debug)]
pub enum ImapAuth<'a> {
    Password(&'a str),
    XOAuth2(&'a str),
}

/// 服务器上列出的单个文件夹。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteFolder {
    /// 已从 Modified UTF-7 解码的文件夹路径，如 `INBOX`、`工作/项目A`。
    pub path: String,
    pub delimiter: Option<char>,
    pub role: FolderRole,
    pub selectable: bool,
}

/// `SELECT` 文件夹后返回的状态水位。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SelectedFolder {
    pub exists: u32,
    pub uidvalidity: Option<u32>,
    pub uidnext: Option<u32>,
}

/// `STATUS` 命令返回的文件夹摘要计数（不切换当前选中的文件夹）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct FolderStatus {
    pub messages: u32,
    pub unseen: u32,
    pub uidvalidity: Option<u32>,
    pub uidnext: Option<u32>,
}

/// `UID FETCH` 拉回的一封邮件摘要（不含正文）。
#[derive(Clone, Debug)]
pub struct FetchedHeader {
    pub uid: u32,
    pub flags: Flags,
    pub size: u32,
    pub internal_date: i64,
    pub headers: ParsedHeaders,
}

/// 一次 `IDLE` 监听结束的原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleOutcome {
    /// 服务器推送了邮箱变化（EXISTS / EXPUNGE / FETCH）。
    ServerEvent,
    /// 被外部指令（手动收取、操作队列、关闭）主动打断。
    Interrupted,
    /// 达到 RFC 2177 重续时间，需退出 IDLE 再重新进入。
    TimedOut,
    /// 连接已断开或服务器发了 `* BYE`。
    Disconnected,
}

/// 统一 TCP 明文与 Rustls TLS 的异步流。
enum ImapStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for ImapStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            ImapStream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            ImapStream::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ImapStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            ImapStream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            ImapStream::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            ImapStream::Plain(s) => Pin::new(s).poll_flush(cx),
            ImapStream::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            ImapStream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            ImapStream::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// 一条完整的 IMAP 响应（把 `{N}\r\n<N bytes>` literal 全部完整读入）。
#[derive(Debug)]
struct ImapResponse {
    /// 不含 literal 内容的各行段拼接，literal 位置用 `{#<idx>}` 占位方便解析。
    line: String,
    literals: Vec<Vec<u8>>,
}

/// 已登录的异步 IMAP 客户端会话。
pub struct ImapClient {
    reader: BufReader<ImapStream>,
    next_tag: u64,
    capabilities: HashSet<String>,
    selected: Option<String>,
    io_timeout: Duration,
    last_bye_reason: Option<String>,
}

impl ImapClient {
    /// 建立 TCP/TLS 连接并使用密码/授权码完成 LOGIN、CAPABILITY 与 RFC 2971 ID（若支持）。
    pub async fn connect(
        server: &ServerConfig,
        login: &str,
        secret: &str,
        timeout: Duration,
    ) -> Result<ImapClient> {
        Self::connect_with_auth(server, login, ImapAuth::Password(secret), timeout).await
    }

    /// 建立 TCP/TLS 连接并按指定认证方式（`LOGIN` 或 `AUTHENTICATE XOAUTH2`）完成登录。
    pub async fn connect_with_auth(
        server: &ServerConfig,
        login: &str,
        auth: ImapAuth<'_>,
        timeout: Duration,
    ) -> Result<ImapClient> {
        let host = server.host.trim();
        if host.is_empty() || server.port == 0 {
            return Err(anyhow!("IMAP 服务器地址或端口无效"));
        }
        let tcp = tokio::time::timeout(timeout, TcpStream::connect((host, server.port)))
            .await
            .map_err(|_| anyhow!("连接 IMAP 服务器 {host}:{} 超时", server.port))?
            .with_context(|| format!("无法连接 IMAP 服务器 {host}:{}", server.port))?;
        configure_tcp_keepalive(&tcp);

        let stream = match server.security {
            Security::Tls => {
                let connector = tls_connector()?;
                let sni = server_name(host)?;
                let tls = tokio::time::timeout(timeout, connector.connect(sni, tcp))
                    .await
                    .map_err(|_| anyhow!("IMAP TLS 握手超时"))?
                    .context("IMAP TLS 握手失败")?;
                ImapStream::Tls(Box::new(tls))
            }
            Security::StartTls | Security::None => ImapStream::Plain(tcp),
        };

        let mut client = ImapClient {
            reader: BufReader::new(stream),
            next_tag: 1,
            capabilities: HashSet::new(),
            selected: None,
            io_timeout: timeout,
            last_bye_reason: None,
        };

        // 读取服务器欢迎语。
        let greeting = client
            .read_response()
            .await
            .context("读取 IMAP 欢迎语失败")?;
        if greeting.line.to_ascii_uppercase().starts_with("* BYE") {
            let reason = extract_bye_reason(&greeting.line);
            return Err(ImapError::Bye { reason }.into());
        }
        if !(greeting.line.starts_with("* OK") || greeting.line.starts_with("* PREAUTH")) {
            return Err(anyhow!("IMAP 服务器拒绝连接：{}", greeting.line));
        }
        client.absorb_capabilities(&greeting.line);

        // STARTTLS 升级。
        if server.security == Security::StartTls {
            client
                .command("STARTTLS")
                .await
                .context("IMAP STARTTLS 失败")?;
            let plain = match client.reader.into_inner() {
                ImapStream::Plain(tcp) => tcp,
                ImapStream::Tls(_) => unreachable!(),
            };
            let connector = tls_connector()?;
            let sni = server_name(host)?;
            let tls = tokio::time::timeout(timeout, connector.connect(sni, plain))
                .await
                .map_err(|_| anyhow!("IMAP STARTTLS 握手超时"))?
                .context("IMAP STARTTLS 升级失败")?;
            client.reader = BufReader::new(ImapStream::Tls(Box::new(tls)));
            client.capabilities.clear();
        }

        // 登录（不打印密码或令牌）。
        match auth {
            ImapAuth::Password(secret) => {
                let login_cmd = format!("LOGIN {} {}", imap_quote(login), imap_quote(secret));
                let login_res = client.command(&login_cmd).await.map_err(|err| {
                    if let Some(ImapError::CommandRejected { detail, .. }) =
                        err.downcast_ref::<ImapError>()
                    {
                        anyhow::Error::new(ImapError::AuthFailed {
                            detail: detail.clone(),
                        })
                    } else {
                        err.context("IMAP 登录失败")
                    }
                })?;
                for resp in &login_res {
                    client.absorb_capabilities(&resp.line);
                }
            }
            ImapAuth::XOAuth2(access_token) => {
                let b64 = xoauth2_sasl_b64(login, access_token);
                let tag = client.alloc_tag();
                let line = format!("{tag} AUTHENTICATE XOAUTH2 {b64}\r\n");
                client.write_all_timeout(line.as_bytes()).await?;
                let prefix = format!("{tag} ");
                loop {
                    let resp = client
                        .read_response()
                        .await
                        .context("读取 XOAUTH2 响应失败")?;
                    if resp.line.starts_with('+') {
                        // RFC 7628 / XOAUTH2 规范：遇到错误续行挑战需回空行以取最终 NO 原因。
                        client.write_all_timeout(b"\r\n").await?;
                        continue;
                    }
                    if resp.line.to_ascii_uppercase().starts_with("* BYE") {
                        return Err(ImapError::Bye {
                            reason: extract_bye_reason(&resp.line),
                        }
                        .into());
                    }
                    if let Some(rest) = resp.line.strip_prefix(&prefix) {
                        if rest.to_ascii_uppercase().starts_with("OK") {
                            client.absorb_capabilities(rest);
                            break;
                        }
                        return Err(ImapError::AuthFailed {
                            detail: rest.trim().to_owned(),
                        }
                        .into());
                    }
                    client.absorb_capabilities(&resp.line);
                }
            }
        }

        // 登录后再查询一次 CAPABILITY（不少服务器仅在登录后声明 IDLE / MOVE / ID）。
        if let Ok(cap_res) = client.command("CAPABILITY").await {
            for resp in &cap_res {
                client.absorb_capabilities(&resp.line);
            }
        }

        // NetEase 163 / 126 等要求登录后发 RFC 2971 ID，否则 SELECT INBOX 会被拒绝。
        if client.has_cap("ID") {
            let _ = client
                .command(concat!(
                    r#"ID ("name" "mini-mail" "version" ""#,
                    env!("CARGO_PKG_VERSION"),
                    r#"" "vendor" "mini-mail")"#
                ))
                .await;
        }

        Ok(client)
    }

    pub fn has_cap(&self, cap: &str) -> bool {
        self.capabilities.contains(&cap.to_ascii_uppercase())
    }

    pub fn supports_idle(&self) -> bool {
        self.has_cap("IDLE")
    }

    pub fn supports_move(&self) -> bool {
        self.has_cap("MOVE")
    }

    pub fn supports_uidplus(&self) -> bool {
        self.has_cap("UIDPLUS")
    }

    /// 若最近一次断开伴随服务器 `* BYE` 消息，返回其原因文本。
    pub fn last_bye_reason(&self) -> Option<&str> {
        self.last_bye_reason.as_deref()
    }

    /// 查询文件夹摘要状态（MESSAGES / UNSEEN / UIDVALIDITY / UIDNEXT），不切换当前选中文件夹。
    pub async fn folder_status(&mut self, path: &str) -> Result<FolderStatus> {
        let encoded = encode_mutf7(path);
        let cmd = format!(
            "STATUS {} (MESSAGES UNSEEN UIDVALIDITY UIDNEXT)",
            imap_quote(&encoded)
        );
        let responses = self
            .command(&cmd)
            .await
            .with_context(|| format!("查询文件夹 {path} 状态失败"))?;
        for resp in &responses {
            if let Some(status) = parse_status_response(&resp.line) {
                return Ok(status);
            }
        }
        Ok(FolderStatus::default())
    }

    /// 列出全部文件夹并解析 SPECIAL-USE 角色与 Modified UTF-7 名称。
    pub async fn list_folders(&mut self) -> Result<Vec<RemoteFolder>> {
        let responses = self
            .command(r#"LIST "" "*""#)
            .await
            .context("拉取文件夹列表失败")?;
        let mut folders = Vec::new();
        for resp in &responses {
            if let Some(folder) = parse_list_response(&resp.line, &resp.literals) {
                folders.push(folder);
            }
        }
        Ok(folders)
    }

    /// 选中文件夹，返回 EXISTS / UIDVALIDITY / UIDNEXT。
    pub async fn select_folder(&mut self, path: &str) -> Result<SelectedFolder> {
        let encoded = encode_mutf7(path);
        let cmd = format!("SELECT {}", imap_quote(&encoded));
        let responses = self
            .command(&cmd)
            .await
            .with_context(|| format!("选择文件夹 {path} 失败"))?;
        self.selected = Some(path.to_owned());
        Ok(parse_select_responses(&responses))
    }

    /// 返回当前文件夹中全部邮件的升序 UID 列表。
    pub async fn uid_search_all(&mut self) -> Result<Vec<u32>> {
        let responses = self
            .command("UID SEARCH ALL")
            .await
            .context("查询 UID 列表失败")?;
        Ok(parse_search_uids(&responses))
    }

    /// 返回当前文件夹中所有未读邮件的升序 UID 列表。
    pub async fn uid_search_unseen(&mut self) -> Result<Vec<u32>> {
        let responses = self
            .command("UID SEARCH UNSEEN")
            .await
            .context("查询未读邮件 UID 列表失败")?;
        Ok(parse_search_uids(&responses))
    }

    /// 查询当前文件夹中小于 `before_uid` 的历史邮件 UID 列表（用于加载更早邮件）。
    pub async fn uid_search_older(&mut self, before_uid: u32) -> Result<Vec<u32>> {
        if before_uid <= 1 {
            return Ok(Vec::new());
        }
        let cmd = format!("UID SEARCH UID 1:{}", before_uid - 1);
        let responses = self.command(&cmd).await.context("查询历史邮件 UID 失败")?;
        Ok(parse_search_uids(&responses))
    }

    /// 按 `Message-ID` 头检索当前文件夹中是否已存在指定邮件（用于 `APPEND` 前防重复）。
    pub async fn uid_search_header_message_id(&mut self, message_id: &str) -> Result<Vec<u32>> {
        let cleaned = message_id
            .trim()
            .trim_start_matches('<')
            .trim_end_matches('>')
            .trim();
        if cleaned.is_empty() {
            return Ok(Vec::new());
        }
        let cmd = format!("UID SEARCH HEADER MESSAGE-ID {}", imap_quote(cleaned));
        let responses = self
            .command(&cmd)
            .await
            .context("按 Message-ID 检索邮件失败")?;
        Ok(parse_search_uids(&responses))
    }

    /// 在当前选中文件夹执行服务端关键字/结构化语法搜索。
    ///
    /// 自动把搜索语法（多词 AND、引号短语、`-` 排除、`from:`/`to:`/`cc:`/`subject:`/`body:`、
    /// `is:*` 与 `after:`/`before:` 日期）映射为 RFC 3501 `UID SEARCH` 条件；
    /// 含非 ASCII 文本时使用 `CHARSET UTF-8` + 同步 literal 逐段发送。
    pub async fn uid_search_text(&mut self, query: &str) -> Result<Vec<u32>> {
        let parsed = parse_query(query);
        self.uid_search_query(&parsed).await
    }

    /// 执行已解析 [`SearchQuery`] 对应的 IMAP 服务端搜索。
    pub async fn uid_search_query(&mut self, query: &SearchQuery) -> Result<Vec<u32>> {
        if query.is_empty() || query.has_warnings() {
            return Ok(Vec::new());
        }
        let Some(plan) = build_imap_search_plan(query) else {
            return Err(anyhow!(
                "服务端搜索不支持单独按「有附件」条件检索，请搭配关键词、发件人或日期条件"
            ));
        };
        if plan.literals.is_empty() {
            let responses = self
                .command(&plan.chunks[0])
                .await
                .context("服务端搜索失败")?;
            return Ok(parse_search_uids(&responses));
        }

        // 含非 ASCII literal 时按 RFC 3501 同步 literal 协议逐段等待 `+` 续行后发送。
        let tag = self.alloc_tag();
        let tag_prefix = format!("{tag} ");
        let first_line = format!("{tag} {}", plan.chunks[0]);
        self.write_all_timeout(first_line.as_bytes()).await?;

        let mut responses = Vec::new();
        let mut completed_early = false;
        for (idx, literal) in plan.literals.iter().enumerate() {
            loop {
                let resp = self
                    .read_response()
                    .await
                    .context("等待服务端 UTF-8 搜索续行失败")?;
                if resp.line.starts_with('+') {
                    self.write_all_timeout(literal).await?;
                    self.write_all_timeout(plan.chunks[idx + 1].as_bytes())
                        .await?;
                    break;
                }
                if let Some(rest) = resp.line.strip_prefix(&tag_prefix) {
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("OK") {
                        responses.push(resp);
                        completed_early = true;
                        break;
                    }
                    return Err(ImapError::CommandRejected {
                        status: status_word(rest),
                        detail: strip_status_word(rest).to_owned(),
                    }
                    .into());
                }
                responses.push(resp);
            }
            if completed_early {
                break;
            }
        }
        if !completed_early {
            let tail = self
                .read_until_tag(&tag)
                .await
                .context("服务端 UTF-8 搜索失败")?;
            responses.extend(tail);
        }
        Ok(parse_search_uids(&responses))
    }

    /// 按消息序列号范围（如 `49901:50000`）批量拉取最近信头，避免首次同步超大邮箱时全量 `UID SEARCH ALL`。
    pub async fn fetch_headers_by_seq(&mut self, seq_set: &str) -> Result<Vec<FetchedHeader>> {
        let cmd = format!(
            "FETCH {seq_set} (UID FLAGS RFC822.SIZE INTERNALDATE BODY.PEEK[HEADER.FIELDS (MESSAGE-ID SUBJECT FROM REPLY-TO TO CC DATE CONTENT-TYPE IN-REPLY-TO REFERENCES AUTHENTICATION-RESULTS)])"
        );
        let responses = self.command(&cmd).await.context("按序号拉取邮件信头失败")?;
        let mut out = Vec::new();
        for resp in &responses {
            if let Some(item) = parse_fetch_header(resp) {
                out.push(item);
            }
        }
        Ok(out)
    }

    /// 批量拉取邮件信头、标记与大小（使用 `BODY.PEEK`，不改动 `\Seen` 状态）。
    pub async fn fetch_headers(&mut self, uid_set: &str) -> Result<Vec<FetchedHeader>> {
        let cmd = format!(
            "UID FETCH {uid_set} (UID FLAGS RFC822.SIZE INTERNALDATE BODY.PEEK[HEADER.FIELDS (MESSAGE-ID SUBJECT FROM REPLY-TO TO CC DATE CONTENT-TYPE IN-REPLY-TO REFERENCES AUTHENTICATION-RESULTS)])"
        );
        let responses = self.command(&cmd).await.context("拉取邮件信头失败")?;
        let mut out = Vec::new();
        for resp in &responses {
            if let Some(item) = parse_fetch_header(resp) {
                out.push(item);
            }
        }
        Ok(out)
    }

    /// 轻量拉取指定范围的 UID 与 FLAGS（用于同步已读/星标/远端删除状态）。
    pub async fn fetch_flags(&mut self, uid_set: &str) -> Result<Vec<(u32, Flags)>> {
        let cmd = format!("UID FETCH {uid_set} (UID FLAGS)");
        let responses = self.command(&cmd).await.context("拉取邮件标记失败")?;
        let mut out = Vec::new();
        for resp in &responses {
            if resp.line.starts_with("* ")
                && resp.line.contains(" FETCH ")
                && let Some(uid) = extract_keyword_u32(&resp.line, "UID")
            {
                let flags = extract_flags(&resp.line);
                out.push((uid, flags));
            }
        }
        Ok(out)
    }

    /// 按需下载单封邮件的完整 RFC 822 原文（使用 `BODY.PEEK[]`）。
    pub async fn fetch_body(&mut self, uid: u32) -> Result<Option<(Vec<u8>, Flags)>> {
        let cmd = format!("UID FETCH {uid} (UID FLAGS BODY.PEEK[])");
        let responses = self
            .command(&cmd)
            .await
            .with_context(|| format!("下载邮件正文失败（UID={uid}）"))?;
        for resp in responses {
            if resp.line.starts_with("* ") && resp.line.contains(" FETCH ") {
                let flags = extract_flags(&resp.line);
                if let Some(raw) = resp.literals.into_iter().next() {
                    return Ok(Some((raw, flags)));
                }
            }
        }
        Ok(None)
    }

    /// 添加或移除某个系统标记（如 `\Seen`、`\Flagged`）。
    pub async fn store_flag(&mut self, uid: u32, flag: &str, add: bool) -> Result<()> {
        self.store_flag_set(&uid.to_string(), flag, add).await
    }

    /// 批量对给定 UID 集合（如 `1:5,8,10:12`）添加或移除系统标记。
    pub async fn store_flag_set(&mut self, uid_set: &str, flag: &str, add: bool) -> Result<()> {
        let op = if add {
            "+FLAGS.SILENT"
        } else {
            "-FLAGS.SILENT"
        };
        let cmd = format!("UID STORE {uid_set} {op} ({flag})");
        self.command(&cmd)
            .await
            .with_context(|| format!("更新邮件标记 {flag} 失败"))?;
        Ok(())
    }

    /// 将当前选中文件夹内的全部未读邮件标为已读，返回本次标记的邮件数。
    pub async fn mark_all_seen(&mut self) -> Result<usize> {
        let uids = self.uid_search_unseen().await?;
        if uids.is_empty() {
            return Ok(0);
        }
        for set in format_uid_sets(&uids, 100) {
            self.store_flag_set(&set, r"\Seen", true).await?;
        }
        Ok(uids.len())
    }

    /// 将当前文件夹的邮件移动到目标文件夹；不支持 `MOVE` 扩展时回落 `COPY + \Deleted + EXPUNGE`。
    /// 若服务器支持 UIDPLUS 并返回 `COPYUID`，返回 `Some((dest_uidvalidity, dest_uid))`。
    pub async fn move_uid(&mut self, uid: u32, dest_path: &str) -> Result<Option<(u32, u32)>> {
        let encoded = encode_mutf7(dest_path);
        let dest = imap_quote(&encoded);
        if self.supports_move() {
            let cmd = format!("UID MOVE {uid} {dest}");
            let responses = self
                .command(&cmd)
                .await
                .with_context(|| format!("移动邮件到 {dest_path} 失败"))?;
            return Ok(extract_copyuid_from_responses(&responses));
        }
        let copy_cmd = format!("UID COPY {uid} {dest}");
        let copy_res = self
            .command(&copy_cmd)
            .await
            .with_context(|| format!("复制邮件到 {dest_path} 失败"))?;
        let copyuid = extract_copyuid_from_responses(&copy_res);
        self.delete_uid(uid).await?;
        Ok(copyuid)
    }

    /// 彻底删除当前文件夹里的单封邮件（标记 `\Deleted` 并 EXPUNGE）。
    pub async fn delete_uid(&mut self, uid: u32) -> Result<()> {
        self.store_flag(uid, r"\Deleted", true).await?;
        if self.supports_uidplus() {
            let cmd = format!("UID EXPUNGE {uid}");
            self.command(&cmd).await.context("清理已删除邮件失败")?;
        } else {
            self.command("EXPUNGE")
                .await
                .context("清理已删除邮件失败")?;
        }
        Ok(())
    }

    /// 在服务器上创建新文件夹（RFC 3501 `CREATE`，自动进行 Modified UTF-7 编码）。
    pub async fn create_folder(&mut self, path: &str) -> Result<()> {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("文件夹名称不能为空"));
        }
        let encoded = encode_mutf7(trimmed);
        let cmd = format!("CREATE {}", imap_quote(&encoded));
        self.command(&cmd)
            .await
            .with_context(|| format!("创建文件夹「{trimmed}」失败"))?;
        Ok(())
    }

    /// 重命名服务器上的文件夹（RFC 3501 `RENAME`）。
    pub async fn rename_folder(&mut self, old_path: &str, new_path: &str) -> Result<()> {
        let old_trimmed = old_path.trim();
        let new_trimmed = new_path.trim();
        if old_trimmed.is_empty() || new_trimmed.is_empty() {
            return Err(anyhow!("文件夹名称不能为空"));
        }
        let old_enc = encode_mutf7(old_trimmed);
        let new_enc = encode_mutf7(new_trimmed);
        let cmd = format!("RENAME {} {}", imap_quote(&old_enc), imap_quote(&new_enc));
        self.command(&cmd)
            .await
            .with_context(|| format!("重命名文件夹「{old_trimmed}」为「{new_trimmed}」失败"))?;
        if self.selected.as_deref() == Some(old_trimmed) {
            self.selected = Some(new_trimmed.to_owned());
        }
        Ok(())
    }

    /// 删除服务器上的自定义文件夹（RFC 3501 `DELETE`；若当前正选中该文件夹会先发送 `CLOSE`）。
    pub async fn delete_folder(&mut self, path: &str) -> Result<()> {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("文件夹名称不能为空"));
        }
        if self.selected.as_deref() == Some(trimmed) {
            let _ = self.command("CLOSE").await;
            self.selected = None;
        }
        let encoded = encode_mutf7(trimmed);
        let cmd = format!("DELETE {}", imap_quote(&encoded));
        self.command(&cmd)
            .await
            .with_context(|| format!("删除文件夹「{trimmed}」失败"))?;
        Ok(())
    }

    /// 进入 RFC 2177 `IDLE` 实时推送状态，等待服务器变化、`wake` 通知或超时重续。
    pub async fn idle(&mut self, max_wait: Duration, wake: &Notify) -> Result<IdleOutcome> {
        let tag = self.alloc_tag();
        let line = format!("{tag} IDLE\r\n");
        self.write_all_timeout(line.as_bytes()).await?;

        // 等待 `+ idling` 续行提示；若服务器直接返回带标签 NO/BAD 或 * BYE 则报错。
        let prefix = format!("{tag} ");
        loop {
            let resp = self.read_response().await.context("等待 IDLE 响应失败")?;
            if resp.line.starts_with('+') {
                break;
            }
            if resp.line.to_ascii_uppercase().starts_with("* BYE") {
                let reason = extract_bye_reason(&resp.line);
                self.last_bye_reason = Some(reason.clone());
                return Err(ImapError::Bye { reason }.into());
            }
            if let Some(rest) = resp.line.strip_prefix(&prefix) {
                return Err(ImapError::CommandRejected {
                    status: status_word(rest),
                    detail: strip_status_word(rest).to_owned(),
                }
                .into());
            }
        }

        let outcome = tokio::select! {
            res = self.wait_idle_event() => res,
            () = wake.notified() => IdleOutcome::Interrupted,
            () = tokio::time::sleep(max_wait) => IdleOutcome::TimedOut,
        };

        if outcome == IdleOutcome::Disconnected {
            return Ok(IdleOutcome::Disconnected);
        }

        // 退出 IDLE，读完带标签结束行，确保连接保持同步状态可供下条命令复用。
        self.write_all_timeout(b"DONE\r\n").await?;
        let end = self.read_until_tag(&tag).await;
        match end {
            Ok(_) => Ok(outcome),
            Err(err) => {
                if let Some(ImapError::Bye { reason }) = err.downcast_ref::<ImapError>() {
                    self.last_bye_reason = Some(reason.clone());
                }
                Ok(IdleOutcome::Disconnected)
            }
        }
    }

    async fn wait_idle_event(&mut self) -> IdleOutcome {
        let mut last_wall = SystemTime::now();
        let mut last_mono = Instant::now();
        let mut raw = Vec::new();
        loop {
            raw.clear();
            let step = tokio::select! {
                res = self.reader.read_until(b'\n', &mut raw) => Some(res),
                () = tokio::time::sleep(Duration::from_secs(5)) => None,
            };
            // 检测系统休眠/唤醒：若墙上时间跳跃显著大于单调时钟增量，说明设备刚唤醒，连接可能已半开失效。
            let now_wall = SystemTime::now();
            let now_mono = Instant::now();
            if let Ok(wall_elapsed) = now_wall.duration_since(last_wall) {
                let mono_elapsed = now_mono.saturating_duration_since(last_mono);
                if wall_elapsed > mono_elapsed + Duration::from_secs(15) {
                    self.last_bye_reason = Some("检测到系统休眠唤醒，重新建立连接".into());
                    return IdleOutcome::Disconnected;
                }
            }
            last_wall = now_wall;
            last_mono = now_mono;

            let Some(read_res) = step else {
                continue;
            };
            match read_res {
                Ok(0) => return IdleOutcome::Disconnected,
                Err(err) => {
                    self.last_bye_reason = Some(format!("IDLE 读取中断：{err}"));
                    return IdleOutcome::Disconnected;
                }
                Ok(_) => {
                    let line = String::from_utf8_lossy(&raw).trim().to_owned();
                    let upper = line.to_ascii_uppercase();
                    if upper.starts_with("* BYE") {
                        self.last_bye_reason = Some(extract_bye_reason(&line));
                        return IdleOutcome::Disconnected;
                    }
                    if upper.starts_with("* ")
                        && (upper.ends_with(" EXISTS")
                            || upper.ends_with(" EXPUNGE")
                            || upper.contains(" FETCH "))
                    {
                        return IdleOutcome::ServerEvent;
                    }
                }
            }
        }
    }

    /// 将一封 RFC 5322 原文追加写入目标文件夹（如“已发送”或“草稿箱”，RFC 3501 APPEND）。
    /// 若服务器支持 UIDPLUS 并返回 `APPENDUID`，返回 `Some((dest_uidvalidity, dest_uid))`。
    pub async fn append(
        &mut self,
        folder_path: &str,
        flags: &[&str],
        raw: &[u8],
    ) -> Result<Option<(u32, u32)>> {
        let encoded = encode_mutf7(folder_path);
        let mailbox = imap_quote(&encoded);
        let flag_part = if flags.is_empty() {
            String::new()
        } else {
            format!(" ({})", flags.join(" "))
        };
        let tag = self.alloc_tag();
        let cmd = format!("{tag} APPEND {mailbox}{flag_part} {{{}}}\r\n", raw.len());
        self.write_all_timeout(cmd.as_bytes()).await?;

        let prefix = format!("{tag} ");
        loop {
            let resp = self
                .read_response()
                .await
                .context("等待 IMAP APPEND 续行响应失败")?;
            if resp.line.starts_with('+') {
                break;
            }
            if resp.line.to_ascii_uppercase().starts_with("* BYE") {
                let reason = extract_bye_reason(&resp.line);
                self.last_bye_reason = Some(reason.clone());
                return Err(ImapError::Bye { reason }.into());
            }
            if let Some(rest) = resp.line.strip_prefix(&prefix) {
                return Err(ImapError::CommandRejected {
                    status: status_word(rest),
                    detail: strip_status_word(rest).to_owned(),
                }
                .into());
            }
        }

        self.write_all_timeout(raw).await?;
        self.write_all_timeout(b"\r\n").await?;
        let responses = self
            .read_until_tag(&tag)
            .await
            .with_context(|| format!("写入文件夹 {folder_path} 失败"))?;
        Ok(extract_appenduid_from_responses(&responses))
    }

    pub async fn noop(&mut self) -> Result<()> {
        self.command("NOOP").await.context("IMAP NOOP 失败")?;
        Ok(())
    }

    pub async fn logout(mut self) -> Result<()> {
        let _ = self.command("LOGOUT").await;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 底层命令收发与 literal 解析
    // -----------------------------------------------------------------------

    fn alloc_tag(&mut self) -> String {
        let tag = format!("A{:04}", self.next_tag);
        self.next_tag += 1;
        tag
    }

    /// 分块写出并按「无进展超时」计时，避免大邮件 `APPEND` 在正常上传速度下被固定总时长误杀。
    async fn write_all_timeout(&mut self, bytes: &[u8]) -> Result<()> {
        let timeout = self.io_timeout;
        for chunk in bytes.chunks(IO_CHUNK_BYTES) {
            tokio::time::timeout(timeout, self.reader.get_mut().write_all(chunk))
                .await
                .map_err(|_| anyhow!("向 IMAP 服务器发送数据超时（无进展）"))??;
        }
        tokio::time::timeout(timeout, self.reader.get_mut().flush())
            .await
            .map_err(|_| anyhow!("刷新 IMAP 发送缓冲超时"))??;
        Ok(())
    }

    async fn read_exact_progress(&mut self, buf: &mut [u8]) -> Result<()> {
        let timeout = self.io_timeout;
        let mut offset = 0usize;
        while offset < buf.len() {
            let end = (offset + IO_CHUNK_BYTES).min(buf.len());
            let n = tokio::time::timeout(timeout, self.reader.read(&mut buf[offset..end]))
                .await
                .map_err(|_| anyhow!("读取 IMAP 邮件数据超时（无进展）"))??;
            if n == 0 {
                return Err(anyhow!("读取 IMAP literal 时服务器意外断开连接"));
            }
            offset += n;
        }
        Ok(())
    }

    async fn command(&mut self, body: &str) -> Result<Vec<ImapResponse>> {
        let tag = self.alloc_tag();
        let wire = format!("{tag} {body}\r\n");
        self.write_all_timeout(wire.as_bytes()).await?;
        self.read_until_tag(&tag).await
    }

    async fn read_until_tag(&mut self, tag: &str) -> Result<Vec<ImapResponse>> {
        let prefix = format!("{tag} ");
        let mut responses = Vec::new();
        let mut bye_reason: Option<String> = None;
        loop {
            let resp = match self.read_response().await {
                Ok(r) => r,
                Err(err) => {
                    if let Some(reason) = bye_reason {
                        self.last_bye_reason = Some(reason.clone());
                        return Err(ImapError::Bye { reason }.into());
                    }
                    return Err(err);
                }
            };
            if resp.line.to_ascii_uppercase().starts_with("* BYE") {
                let reason = extract_bye_reason(&resp.line);
                self.last_bye_reason = Some(reason.clone());
                bye_reason = Some(reason);
                responses.push(resp);
                continue;
            }
            if let Some(rest) = resp.line.strip_prefix(&prefix) {
                let upper = rest.to_ascii_uppercase();
                if upper.starts_with("OK") {
                    responses.push(resp);
                    return Ok(responses);
                }
                return Err(ImapError::CommandRejected {
                    status: status_word(rest),
                    detail: strip_status_word(rest).to_owned(),
                }
                .into());
            }
            responses.push(resp);
        }
    }

    async fn read_response(&mut self) -> Result<ImapResponse> {
        let timeout = self.io_timeout;
        let mut line = String::new();
        let mut literals = Vec::new();
        loop {
            let mut buf = Vec::new();
            let n = tokio::time::timeout(timeout, self.reader.read_until(b'\n', &mut buf))
                .await
                .map_err(|_| anyhow!("等待 IMAP 响应超时"))??;
            if n == 0 {
                return Err(anyhow!("IMAP 服务器意外断开连接"));
            }
            let trimmed = buf
                .strip_suffix(b"\r\n")
                .or_else(|| buf.strip_suffix(b"\n"))
                .unwrap_or(&buf);
            let segment = String::from_utf8_lossy(trimmed);

            if let Some((before_lit, lit_len)) = split_trailing_literal(&segment)? {
                line.push_str(before_lit);
                let idx = literals.len();
                line.push_str(&format!("{{#{idx}}}"));
                let mut lit = vec![0u8; lit_len];
                self.read_exact_progress(&mut lit).await?;
                literals.push(lit);
                continue;
            }

            line.push_str(&segment);
            return Ok(ImapResponse { line, literals });
        }
    }

    fn absorb_capabilities(&mut self, line: &str) {
        let upper = line.to_ascii_uppercase();
        if let Some(rest) = upper.strip_prefix("* CAPABILITY ") {
            for tok in rest.split_whitespace() {
                self.capabilities.insert(tok.to_owned());
            }
        }
        if let Some(start) = upper.find("[CAPABILITY ")
            && let Some(end) = upper[start..].find(']')
        {
            for tok in upper[start + 12..start + end].split_whitespace() {
                self.capabilities.insert(tok.to_owned());
            }
        }
    }
}

fn split_trailing_literal(segment: &str) -> Result<Option<(&str, usize)>> {
    let Some(without_close) = segment.strip_suffix('}') else {
        return Ok(None);
    };
    let Some(open) = without_close.rfind('{') else {
        return Ok(None);
    };
    let digits = &without_close[open + 1..];
    let digits = digits.strip_suffix('+').unwrap_or(digits);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    let len = digits
        .parse::<usize>()
        .map_err(|_| anyhow!("IMAP literal 长度溢出：{digits}"))?;
    // 超过 64 MiB 安全上限时显式报错断开，绝不假装普通行继续解析破坏协议帧。
    if len > MAX_IMAP_LITERAL_BYTES {
        return Err(anyhow!(
            "IMAP 响应数据块体积（{} 字节）超过 64 MiB 安全上限",
            len
        ));
    }
    Ok(Some((&segment[..open], len)))
}

fn status_word(rest: &str) -> String {
    rest.split_whitespace()
        .next()
        .unwrap_or("NO")
        .to_ascii_uppercase()
}

fn strip_status_word(rest: &str) -> &str {
    rest.split_once(' ').map_or(rest, |(_, tail)| tail.trim())
}

fn extract_bye_reason(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case("* BYE") {
        let detail = trimmed[5..].trim();
        if !detail.is_empty() {
            return detail.to_owned();
        }
    }
    "服务器关闭连接".to_owned()
}

fn parse_select_responses(responses: &[ImapResponse]) -> SelectedFolder {
    let mut info = SelectedFolder::default();
    for resp in responses {
        let line = resp.line.trim();
        if let Some(rest) = line.strip_prefix("* ") {
            if let Some(n) = rest
                .strip_suffix(" EXISTS")
                .or_else(|| rest.strip_suffix(" exists"))
                .and_then(|s| s.trim().parse().ok())
            {
                info.exists = n;
            }
            if let Some(uv) = extract_bracket_u32(rest, "UIDVALIDITY") {
                info.uidvalidity = Some(uv);
            }
            if let Some(un) = extract_bracket_u32(rest, "UIDNEXT") {
                info.uidnext = Some(un);
            }
        }
    }
    info
}

fn parse_search_uids(responses: &[ImapResponse]) -> Vec<u32> {
    let mut uids = Vec::new();
    for resp in responses {
        let line = resp.line.trim();
        if line.len() >= 8 && line[..8].eq_ignore_ascii_case("* SEARCH") {
            for tok in line[8..].split_whitespace() {
                if let Ok(uid) = tok.parse::<u32>() {
                    uids.push(uid);
                }
            }
        }
    }
    uids.sort_unstable();
    uids.dedup();
    uids
}

/// 将 UID 列表压缩为 RFC 3501 连续区间段（如 `1:5,8,10:12`），每批最多 `max_ranges_per_batch` 段。
fn format_uid_sets(uids: &[u32], max_ranges_per_batch: usize) -> Vec<String> {
    if uids.is_empty() {
        return Vec::new();
    }
    let mut sorted = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let max_ranges = max_ranges_per_batch.max(1);
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let mut start = sorted[0];
    let mut end = sorted[0];
    for &uid in &sorted[1..] {
        if uid == end.saturating_add(1) {
            end = uid;
        } else {
            current.push(if start == end {
                start.to_string()
            } else {
                format!("{start}:{end}")
            });
            if current.len() >= max_ranges {
                batches.push(current.join(","));
                current.clear();
            }
            start = uid;
            end = uid;
        }
    }
    current.push(if start == end {
        start.to_string()
    } else {
        format!("{start}:{end}")
    });
    if !current.is_empty() {
        batches.push(current.join(","));
    }
    batches
}

/// 分段发送的 IMAP `UID SEARCH` 命令计划。
///
/// - 当 `literals` 为空时，`chunks.len() == 1`，可直接作为普通单行命令发送；
/// - 当 `literals` 非空时，`chunks.len() == literals.len() + 1`，每段 `chunks[i]`
///   以 `{len}\r\n` 结尾，收到 `+` 后发送 `literals[i]` + `chunks[i + 1]`，最后一段以 `\r\n` 结束。
#[derive(Debug, PartialEq, Eq)]
struct ImapSearchPlan {
    chunks: Vec<String>,
    literals: Vec<Vec<u8>>,
}

impl ImapSearchPlan {
    fn new(use_utf8: bool) -> Self {
        let head = if use_utf8 {
            "UID SEARCH CHARSET UTF-8".to_owned()
        } else {
            "UID SEARCH".to_owned()
        };
        Self {
            chunks: vec![head],
            literals: Vec::new(),
        }
    }

    fn push_raw(&mut self, text: &str) {
        self.chunks.last_mut().unwrap().push_str(text);
    }

    fn push_string(&mut self, text: &str) {
        if needs_imap_literal(text) {
            let bytes = text.as_bytes().to_vec();
            self.push_raw(&format!("{{{}}}\r\n", bytes.len()));
            self.literals.push(bytes);
            self.chunks.push(String::new());
        } else {
            self.push_raw(&imap_quote(text));
        }
    }

    fn finish(mut self) -> Self {
        if !self.literals.is_empty() {
            self.push_raw("\r\n");
        }
        self
    }
}

fn needs_imap_literal(s: &str) -> bool {
    !s.is_ascii() || s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
}

fn format_imap_date(date: chrono::NaiveDate) -> String {
    use chrono::Datelike;
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mon = MONTHS[(date.month() - 1) as usize];
    format!("{:02}-{mon}-{:04}", date.day(), date.year())
}

fn build_imap_search_plan(query: &SearchQuery) -> Option<ImapSearchPlan> {
    let mut use_utf8 = false;
    let mut has_criterion = false;
    for clause in &query.clauses {
        match &clause.kind {
            SearchClauseKind::Text { display, .. } => {
                if !display.is_empty() {
                    has_criterion = true;
                    if needs_imap_literal(display) {
                        use_utf8 = true;
                    }
                }
            }
            SearchClauseKind::Status(StatusFilter::HasAttachment) => {}
            SearchClauseKind::Status(_) | SearchClauseKind::Date { .. } => {
                has_criterion = true;
            }
        }
    }
    if !has_criterion {
        return None;
    }

    let mut plan = ImapSearchPlan::new(use_utf8);
    for clause in &query.clauses {
        match &clause.kind {
            SearchClauseKind::Text { field, display, .. } => {
                if display.is_empty() {
                    continue;
                }
                match field {
                    TextField::To => {
                        if clause.negated {
                            plan.push_raw(" NOT (OR TO ");
                            plan.push_string(display);
                            plan.push_raw(" CC ");
                            plan.push_string(display);
                            plan.push_raw(")");
                        } else {
                            plan.push_raw(" OR TO ");
                            plan.push_string(display);
                            plan.push_raw(" CC ");
                            plan.push_string(display);
                        }
                    }
                    other => {
                        let key = match other {
                            TextField::Any | TextField::Filename => "TEXT",
                            TextField::From => "FROM",
                            TextField::Cc => "CC",
                            TextField::Subject => "SUBJECT",
                            TextField::Body => "BODY",
                            TextField::To => unreachable!(),
                        };
                        if clause.negated {
                            plan.push_raw(" NOT ");
                        } else {
                            plan.push_raw(" ");
                        }
                        plan.push_raw(key);
                        plan.push_raw(" ");
                        plan.push_string(display);
                    }
                }
            }
            SearchClauseKind::Status(status) => {
                let token = match (status, clause.negated) {
                    (StatusFilter::HasAttachment, _) => continue,
                    (StatusFilter::Unread, false) | (StatusFilter::Read, true) => "UNSEEN",
                    (StatusFilter::Read, false) | (StatusFilter::Unread, true) => "SEEN",
                    (StatusFilter::Flagged, false) => "FLAGGED",
                    (StatusFilter::Flagged, true) => "UNFLAGGED",
                    (StatusFilter::Draft, false) => "DRAFT",
                    (StatusFilter::Draft, true) => "UNDRAFT",
                    (StatusFilter::Answered, false) => "ANSWERED",
                    (StatusFilter::Answered, true) => "UNANSWERED",
                };
                plan.push_raw(" ");
                plan.push_raw(token);
            }
            SearchClauseKind::Date { kind, spec } => {
                let key = match (kind, clause.negated) {
                    (DateBoundKind::After, false) | (DateBoundKind::Before, true) => "SINCE",
                    (DateBoundKind::Before, false) | (DateBoundKind::After, true) => "BEFORE",
                };
                plan.push_raw(" ");
                plan.push_raw(key);
                plan.push_raw(" ");
                plan.push_raw(&format_imap_date(spec.date));
            }
        }
    }
    Some(plan.finish())
}

fn parse_status_response(line: &str) -> Option<FolderStatus> {
    let trimmed = line.trim();
    if trimmed.len() < 9 || !trimmed[..9].eq_ignore_ascii_case("* STATUS ") {
        return None;
    }
    let open = trimmed.rfind('(')?;
    let close = trimmed[open..].find(')')? + open;
    let inside = &trimmed[open + 1..close];
    let mut tokens = inside.split_whitespace();
    let mut status = FolderStatus::default();
    while let (Some(key), Some(val)) = (tokens.next(), tokens.next()) {
        if let Ok(num) = val.parse::<u32>() {
            match key.to_ascii_uppercase().as_str() {
                "MESSAGES" => status.messages = num,
                "UNSEEN" => status.unseen = num,
                "UIDVALIDITY" => status.uidvalidity = Some(num),
                "UIDNEXT" => status.uidnext = Some(num),
                _ => {}
            }
        }
    }
    Some(status)
}

/// 解析 RFC 4315 `[COPYUID <dest_uidvalidity> <src_uids> <dest_uids>]`，返回 `(dest_uidvalidity, first_dest_uid)`。
fn parse_copyuid(line: &str) -> Option<(u32, u32)> {
    let upper = line.to_ascii_uppercase();
    let needle = "[COPYUID ";
    let start = upper.find(needle)? + needle.len();
    let end = upper[start..].find(']')? + start;
    let mut parts = line[start..end].split_whitespace();
    let uv = parts.next()?.parse::<u32>().ok()?;
    let _src = parts.next()?;
    let dest_set = parts.next()?;
    let first_dest = dest_set.split([',', ':']).next()?.parse::<u32>().ok()?;
    Some((uv, first_dest))
}

fn extract_copyuid_from_responses(responses: &[ImapResponse]) -> Option<(u32, u32)> {
    responses.iter().find_map(|r| parse_copyuid(&r.line))
}

/// 解析 RFC 4315 `[APPENDUID <dest_uidvalidity> <dest_uid>]`。
fn parse_appenduid(line: &str) -> Option<(u32, u32)> {
    let upper = line.to_ascii_uppercase();
    let needle = "[APPENDUID ";
    let start = upper.find(needle)? + needle.len();
    let end = upper[start..].find(']')? + start;
    let mut parts = line[start..end].split_whitespace();
    let uv = parts.next()?.parse::<u32>().ok()?;
    let uid = parts.next()?.parse::<u32>().ok()?;
    Some((uv, uid))
}

fn extract_appenduid_from_responses(responses: &[ImapResponse]) -> Option<(u32, u32)> {
    responses.iter().find_map(|r| parse_appenduid(&r.line))
}

fn server_name(host: &str) -> Result<ServerName<'static>> {
    ServerName::try_from(host.trim().to_owned()).map_err(|_| anyhow!("无效的服务器主机名：{host}"))
}

// ---------------------------------------------------------------------------
// LIST / SELECT / FETCH 响应解析
// ---------------------------------------------------------------------------

fn parse_list_response(line: &str, literals: &[Vec<u8>]) -> Option<RemoteFolder> {
    let rest = line.strip_prefix("* LIST ")?;
    let open = rest.find('(')?;
    let close = rest[open..].find(')')? + open;
    let flags_str = &rest[open + 1..close];
    let after_flags = rest[close + 1..].trim_start();

    let (delimiter, after_delim) = if let Some(rem) = after_flags.strip_prefix("NIL") {
        (None, rem.trim_start())
    } else {
        let rem = after_flags.strip_prefix('"')?;
        let mut chars = rem.chars();
        let ch = match chars.next()? {
            '\\' => chars.next()?,
            c => c,
        };
        let rest_after_ch = chars.as_str();
        let rem = rest_after_ch.strip_prefix('"')?;
        (Some(ch), rem.trim_start())
    };

    let raw_name = parse_imap_astring(after_delim.trim(), literals)?;
    let path = decode_mutf7(&raw_name);
    if path.is_empty() {
        return None;
    }

    let flag_tokens: Vec<String> = flags_str
        .split_whitespace()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let selectable = !flag_tokens
        .iter()
        .any(|f| f == r"\noselect" || f == r"\nonexistent");
    let role = detect_folder_role(&flag_tokens, &path, delimiter);

    Some(RemoteFolder {
        path,
        delimiter,
        role,
        selectable,
    })
}

fn parse_imap_astring(s: &str, literals: &[Vec<u8>]) -> Option<String> {
    if let Some(rest) = s.strip_prefix("{#")
        && let Some(end) = rest.find('}')
        && let Ok(idx) = rest[..end].parse::<usize>()
    {
        return literals
            .get(idx)
            .map(|b| String::from_utf8_lossy(b).into_owned());
    }
    if let Some(inner) = s.strip_prefix('"') {
        let mut out = String::new();
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                break;
            } else {
                out.push(ch);
            }
        }
        return Some(out);
    }
    Some(s.to_owned())
}

fn detect_folder_role(flags: &[String], path: &str, delimiter: Option<char>) -> FolderRole {
    if path.eq_ignore_ascii_case("INBOX") {
        return FolderRole::Inbox;
    }
    for flag in flags {
        match flag.as_str() {
            r"\sent" => return FolderRole::Sent,
            r"\drafts" => return FolderRole::Drafts,
            r"\trash" => return FolderRole::Trash,
            r"\junk" | r"\spam" => return FolderRole::Junk,
            r"\archive" => return FolderRole::Archive,
            r"\flagged" | r"\starred" => return FolderRole::Flagged,
            r"\all" => return FolderRole::All,
            r"\important" => return FolderRole::Important,
            _ => {}
        }
    }
    // RFC 6154 SPECIAL-USE 缺失时，按常见中英文名称猜测。
    let full_lower = path.trim().to_ascii_lowercase();
    if matches!(
        full_lower.as_str(),
        "[gmail]/important" | "[google mail]/important"
    ) {
        return FolderRole::Important;
    }
    let leaf = match delimiter {
        Some(d) => path.rsplit(d).next().unwrap_or(path),
        None => path,
    };
    let lower = leaf.trim().to_ascii_lowercase();
    match lower.as_str() {
        "inbox" | "收件箱" => FolderRole::Inbox,
        "sent" | "sent items" | "sent messages" | "sent mail" | "已发送" => FolderRole::Sent,
        "draft" | "drafts" | "草稿箱" | "草稿" => FolderRole::Drafts,
        "trash" | "deleted" | "deleted items" | "deleted messages" | "已删除" | "废纸篓" => {
            FolderRole::Trash
        }
        "junk" | "junk e-mail" | "spam" | "垃圾邮件" => FolderRole::Junk,
        "archive" | "archives" | "归档" => FolderRole::Archive,
        "starred" | "flagged" | "星标邮件" => FolderRole::Flagged,
        "all mail" | "所有邮件" | "全部邮件" => FolderRole::All,
        _ => FolderRole::Other,
    }
}

fn parse_fetch_header(resp: &ImapResponse) -> Option<FetchedHeader> {
    if !resp.line.starts_with("* ") || !resp.line.contains(" FETCH ") {
        return None;
    }
    let uid = extract_keyword_u32(&resp.line, "UID")?;
    let flags = extract_flags(&resp.line);
    let size = extract_keyword_u32(&resp.line, "RFC822.SIZE").unwrap_or(0);
    let internal_date = extract_quoted_after(&resp.line, "INTERNALDATE")
        .and_then(|s| parse_internal_date(&s))
        .unwrap_or(0);
    let headers = resp
        .literals
        .first()
        .map(|raw| mime::parse_headers(raw))
        .unwrap_or_default();

    Some(FetchedHeader {
        uid,
        flags,
        size,
        internal_date,
        headers,
    })
}

fn extract_bracket_u32(line: &str, keyword: &str) -> Option<u32> {
    let upper = line.to_ascii_uppercase();
    let needle = format!("[{keyword} ");
    let start = upper.find(&needle)? + needle.len();
    let rest = &line[start..];
    let num: String = rest.chars().take_while(char::is_ascii_digit).collect();
    num.parse().ok()
}

fn extract_keyword_u32(line: &str, keyword: &str) -> Option<u32> {
    let upper = line.to_ascii_uppercase();
    let mut search_from = 0usize;
    while let Some(rel) = upper[search_from..].find(keyword) {
        let pos = search_from + rel;
        let before_ok = pos == 0 || matches!(upper.as_bytes()[pos - 1], b' ' | b'(' | b'[');
        let after = pos + keyword.len();
        if before_ok && upper.as_bytes().get(after) == Some(&b' ') {
            let rest = &line[after + 1..];
            let num: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if let Ok(v) = num.parse::<u32>() {
                return Some(v);
            }
        }
        search_from = after;
    }
    None
}

fn extract_quoted_after(line: &str, keyword: &str) -> Option<String> {
    let upper = line.to_ascii_uppercase();
    let pos = upper.find(keyword)?;
    let rest = line[pos + keyword.len()..].trim_start();
    let inner = rest.strip_prefix('"')?;
    let end = inner.find('"')?;
    Some(inner[..end].to_owned())
}

fn extract_flags(line: &str) -> Flags {
    let upper = line.to_ascii_uppercase();
    let Some(pos) = upper.find("FLAGS") else {
        return Flags::default();
    };
    let rest = &upper[pos + 5..];
    let Some(open) = rest.find('(') else {
        return Flags::default();
    };
    let Some(close) = rest[open..].find(')') else {
        return Flags::default();
    };
    let inside = &rest[open + 1..open + close];
    let mut flags = Flags::default();
    for tok in inside.split_whitespace() {
        match tok {
            r"\SEEN" => flags.seen = true,
            r"\FLAGGED" => flags.flagged = true,
            r"\ANSWERED" => flags.answered = true,
            r"\DRAFT" => flags.draft = true,
            _ => {}
        }
    }
    flags
}

fn parse_internal_date(text: &str) -> Option<i64> {
    // 格式如 `12-Dec-2026 10:24:00 +0800` 或 ` 5-Dec-2026 10:24:00 +0800`。
    let trimmed = text.trim();
    chrono::DateTime::parse_from_str(trimmed, "%d-%b-%Y %H:%M:%S %z")
        .or_else(|_| chrono::DateTime::parse_from_str(trimmed, "%e-%b-%Y %H:%M:%S %z"))
        .ok()
        .map(|dt| dt.timestamp())
}

// ---------------------------------------------------------------------------
// Modified UTF-7（RFC 3501 §5.1.3）文件夹名编解码
// ---------------------------------------------------------------------------

/// 解码 IMAP Modified UTF-7 文件夹名（如 `&XfJT0ZAB-` → `已发送`，`&-` → `&`）。
pub fn decode_mutf7(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'&' {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let start = i + 1;
        if bytes.get(start) == Some(&b'-') {
            out.push('&');
            i += 2;
            continue;
        }
        let Some(rel_end) = bytes[start..].iter().position(|&b| b == b'-') else {
            out.push('&');
            i += 1;
            continue;
        };
        let encoded = &bytes[start..start + rel_end];
        // Modified Base64 使用 ',' 代替 '/'。
        let standard: Vec<u8> = encoded
            .iter()
            .map(|&b| if b == b',' { b'/' } else { b })
            .collect();
        if let Ok(raw_utf16) = STANDARD_NO_PAD.decode(&standard) {
            let u16s: Vec<u16> = raw_utf16
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes(*c))
                .collect();
            out.push_str(&String::from_utf16_lossy(&u16s));
        } else {
            out.push_str(&input[i..=start + rel_end]);
        }
        i = start + rel_end + 1;
    }
    out
}

/// 将 UTF-8 文件夹名编码为 IMAP Modified UTF-7。
pub fn encode_mutf7(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut non_ascii: Vec<u16> = Vec::new();

    let flush = |out: &mut String, buf: &mut Vec<u16>| {
        if buf.is_empty() {
            return;
        }
        let mut bytes = Vec::with_capacity(buf.len() * 2);
        for code in buf.drain(..) {
            bytes.extend_from_slice(&code.to_be_bytes());
        }
        let b64 = STANDARD_NO_PAD.encode(&bytes).replace('/', ",");
        out.push('&');
        out.push_str(&b64);
        out.push('-');
    };

    for ch in input.chars() {
        let code = ch as u32;
        if (0x20..=0x7e).contains(&code) {
            flush(&mut out, &mut non_ascii);
            if ch == '&' {
                out.push_str("&-");
            } else {
                out.push(ch);
            }
        } else {
            let mut tmp = [0u16; 2];
            non_ascii.extend_from_slice(ch.encode_utf16(&mut tmp));
        }
    }
    flush(&mut out, &mut non_ascii);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutf7_roundtrip_chinese_and_ampersand() {
        assert_eq!(decode_mutf7("INBOX"), "INBOX");
        assert_eq!(encode_mutf7("R&D"), "R&-D");
        assert_eq!(decode_mutf7("R&-D"), "R&D");

        for name in ["已发送", "草稿箱", "工作/项目A", "Trash & Spam"] {
            let enc = encode_mutf7(name);
            assert!(enc.is_ascii(), "{enc}");
            assert_eq!(decode_mutf7(&enc), name);
        }
    }

    #[test]
    fn parses_list_with_special_use_and_chinese_name() {
        let enc = encode_mutf7("工作/项目A");
        let line = format!(r#"* LIST (\HasNoChildren) "/" "{enc}""#);
        let folder = parse_list_response(&line, &[]).unwrap();
        assert_eq!(folder.path, "工作/项目A");
        assert_eq!(folder.delimiter, Some('/'));
        assert_eq!(folder.role, FolderRole::Other);
        assert!(folder.selectable);

        let sent = parse_list_response(r#"* LIST (\HasNoChildren \Sent) "/" "Sent Messages""#, &[])
            .unwrap();
        assert_eq!(sent.role, FolderRole::Sent);

        let noselect =
            parse_list_response(r#"* LIST (\Noselect \HasChildren) "/" "[Gmail]""#, &[]).unwrap();
        assert!(!noselect.selectable);
    }

    #[test]
    fn split_trailing_literal_handles_normal_plus_and_rejects_oversize() {
        assert_eq!(
            split_trailing_literal("BODY[] {1234}").unwrap(),
            Some(("BODY[] ", 1234))
        );
        assert_eq!(
            split_trailing_literal("BODY[] {42+}").unwrap(),
            Some(("BODY[] ", 42))
        );
        assert_eq!(split_trailing_literal("* OK ready").unwrap(), None);
        // 超过 64 MiB 的 literal 必须显式报错，绝不静默返回 None 走错分支。
        let huge = format!("BODY[] {{{}}}", MAX_IMAP_LITERAL_BYTES + 1);
        assert!(split_trailing_literal(&huge).is_err());
    }

    #[test]
    fn parses_out_of_order_fetch_select_status_copyuid_and_appenduid() {
        // FETCH 字段乱序：BODY[HEADER.FIELDS] 在前，FLAGS/INTERNALDATE/RFC822.SIZE/UID 在后。
        let resp = ImapResponse {
            line: r#"* 7 FETCH (BODY[HEADER.FIELDS (SUBJECT FROM)] {#0} FLAGS (\Seen \Flagged) INTERNALDATE "12-Dec-2026 10:24:00 +0800" RFC822.SIZE 4096 UID 88)"#.into(),
            literals: vec![b"From: Alice <alice@example.com>\r\nSubject: Hello\r\n\r\n".to_vec()],
        };
        let hdr = parse_fetch_header(&resp).unwrap();
        assert_eq!(hdr.uid, 88);
        assert!(hdr.flags.seen && hdr.flags.flagged && !hdr.flags.answered);
        assert_eq!(hdr.size, 4096);
        assert!(hdr.internal_date > 1_700_000_000);
        assert_eq!(hdr.headers.subject, "Hello");

        // SELECT 响应解析（含大小写与顺序变化）。
        let sel = parse_select_responses(&[
            ImapResponse {
                line: "* OK [UIDNEXT 205] Predicted next UID".into(),
                literals: vec![],
            },
            ImapResponse {
                line: "* 42 EXISTS".into(),
                literals: vec![],
            },
            ImapResponse {
                line: "* OK [UIDVALIDITY 987654] UIDs valid".into(),
                literals: vec![],
            },
        ]);
        assert_eq!(sel.exists, 42);
        assert_eq!(sel.uidvalidity, Some(987654));
        assert_eq!(sel.uidnext, Some(205));

        // STATUS 解析。
        let st = parse_status_response(
            r#"* STATUS "Work/Alpha" (MESSAGES 120 UNSEEN 7 UIDVALIDITY 55 UIDNEXT 999)"#,
        )
        .unwrap();
        assert_eq!(st.messages, 120);
        assert_eq!(st.unseen, 7);
        assert_eq!(st.uidvalidity, Some(55));
        assert_eq!(st.uidnext, Some(999));

        // COPYUID 与 APPENDUID 解析。
        assert_eq!(
            parse_copyuid("A005 OK [COPYUID 38505 304 412] Moved"),
            Some((38505, 412))
        );
        assert_eq!(
            parse_copyuid("* OK [COPYUID 1003 1:2 10:11] Copied"),
            Some((1003, 10))
        );
        assert_eq!(
            parse_appenduid("A006 OK [APPENDUID 38505 3955] APPEND completed"),
            Some((38505, 3955))
        );
    }

    #[tokio::test]
    async fn read_response_stitches_multiple_literals_across_lines() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = sock
                .write_all(b"* 1 FETCH (UID 9 BODY[1] {5}\r\nHELLO BODY[2] {5}\r\nWORLD)\r\n")
                .await;
        });

        let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut client = ImapClient {
            reader: BufReader::new(ImapStream::Plain(tcp)),
            next_tag: 1,
            capabilities: HashSet::new(),
            selected: None,
            io_timeout: Duration::from_secs(3),
            last_bye_reason: None,
        };
        let resp = client.read_response().await.unwrap();
        assert_eq!(resp.line, "* 1 FETCH (UID 9 BODY[1] {#0} BODY[2] {#1})");
        assert_eq!(resp.literals, vec![b"HELLO".to_vec(), b"WORLD".to_vec()]);
    }

    #[test]
    fn build_imap_search_plan_maps_structured_ascii_and_utf8_queries() {
        use crate::search::parse_query_at;
        use chrono::NaiveDate;

        let today = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
        let ascii = parse_query_at(
            r#"from:alice@ex.com to:bob@ex.com subject:"Q4 Report" is:unread -promo after:2026-12-01 before:2026-12-13"#,
            today,
        );
        let plan = build_imap_search_plan(&ascii).unwrap();
        assert!(plan.literals.is_empty());
        assert_eq!(
            plan.chunks[0],
            r#"UID SEARCH FROM "alice@ex.com" OR TO "bob@ex.com" CC "bob@ex.com" SUBJECT "Q4 Report" UNSEEN NOT TEXT "promo" SINCE 01-Dec-2026 BEFORE 13-Dec-2026"#
        );

        let utf8 = parse_query_at("from:张伟 电子发票 has:attachment", today);
        let plan_u = build_imap_search_plan(&utf8).unwrap();
        assert_eq!(plan_u.literals.len(), 2);
        assert_eq!(plan_u.literals[0], "张伟".as_bytes());
        assert_eq!(plan_u.literals[1], "电子发票".as_bytes());
        assert_eq!(plan_u.chunks[0], "UID SEARCH CHARSET UTF-8 FROM {6}\r\n");
        assert_eq!(plan_u.chunks[1], " TEXT {12}\r\n");
        assert_eq!(plan_u.chunks[2], "\r\n");

        // 仅含 has:attachment 时无法映射为有效 RFC 3501 条件，返回 None。
        let only_att = parse_query_at("has:attachment", today);
        assert!(build_imap_search_plan(&only_att).is_none());
    }

    #[tokio::test]
    async fn uid_search_query_sends_multiple_utf8_literals_sequentially() {
        use crate::search::parse_query_at;
        use chrono::NaiveDate;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut sock);
            let mut line1 = String::new();
            reader.read_line(&mut line1).await.unwrap();
            assert_eq!(line1, "A0001 UID SEARCH CHARSET UTF-8 FROM {6}\r\n");
            reader.get_mut().write_all(b"+ go ahead\r\n").await.unwrap();

            let mut lit1 = [0u8; 6];
            reader.read_exact(&mut lit1).await.unwrap();
            assert_eq!(&lit1, "张伟".as_bytes());

            let mut line2 = String::new();
            reader.read_line(&mut line2).await.unwrap();
            assert_eq!(line2, " TEXT {12}\r\n");
            reader.get_mut().write_all(b"+ go ahead\r\n").await.unwrap();

            let mut lit2 = [0u8; 12];
            reader.read_exact(&mut lit2).await.unwrap();
            assert_eq!(&lit2, "电子发票".as_bytes());

            let mut tail = String::new();
            reader.read_line(&mut tail).await.unwrap();
            assert_eq!(tail, "\r\n");

            reader
                .get_mut()
                .write_all(b"* SEARCH 12 45\r\nA0001 OK SEARCH completed\r\n")
                .await
                .unwrap();
        });

        let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut client = ImapClient {
            reader: BufReader::new(ImapStream::Plain(tcp)),
            next_tag: 1,
            capabilities: HashSet::new(),
            selected: None,
            io_timeout: Duration::from_secs(3),
            last_bye_reason: None,
        };
        let q = parse_query_at(
            "from:张伟 电子发票",
            NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
        );
        let uids = client.uid_search_query(&q).await.unwrap();
        assert_eq!(uids, vec![12, 45]);
        server.await.unwrap();
    }

    #[test]
    fn detect_folder_role_recognizes_all_and_important_virtual_views() {
        assert_eq!(
            detect_folder_role(&[r"\all".into()], "[Gmail]/All Mail", Some('/')),
            FolderRole::All
        );
        assert_eq!(
            detect_folder_role(&[r"\important".into()], "[Gmail]/Important", Some('/')),
            FolderRole::Important
        );
        assert_eq!(
            detect_folder_role(&[], "[Gmail]/All Mail", Some('/')),
            FolderRole::All
        );
        assert_eq!(
            detect_folder_role(&[], "所有邮件", Some('/')),
            FolderRole::All
        );
        assert_eq!(
            detect_folder_role(&[], "[Gmail]/Important", Some('/')),
            FolderRole::Important
        );
        // 普通用户自建名为 Important 的自定义文件夹（无 \Important SPECIAL-USE）不应被误判为虚拟视图。
        assert_eq!(
            detect_folder_role(&[], "Important", Some('/')),
            FolderRole::Other
        );
        assert!(!FolderRole::All.counts_toward_account_unread());
        assert!(!FolderRole::Important.counts_toward_account_unread());
        assert!(!FolderRole::Archive.counts_toward_account_unread());
        assert!(!FolderRole::Flagged.counts_toward_account_unread());
        assert!(FolderRole::Inbox.counts_toward_account_unread());
        assert!(FolderRole::Other.counts_toward_account_unread());
    }

    #[test]
    fn format_uid_sets_compresses_ranges_and_splits_batches() {
        assert!(format_uid_sets(&[], 10).is_empty());
        assert_eq!(format_uid_sets(&[7], 10), vec!["7"]);
        assert_eq!(
            format_uid_sets(&[5, 1, 2, 3, 2, 8, 10, 11, 12], 10),
            vec!["1:3,5,8,10:12"]
        );
        assert_eq!(
            format_uid_sets(&[1, 3, 5, 7, 9], 2),
            vec!["1,3", "5,7", "9"]
        );
    }
}
