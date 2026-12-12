//! 异步 IMAP4rev1 客户端（RFC 3501 / RFC 6154 SPECIAL-USE / RFC 2971 ID / RFC 2177 IDLE / RFC 6851 MOVE）。
//!
//! 直接构建在 `tokio` + `tokio-rustls` 之上，重点照顾国内邮箱（QQ / 163 / 126）与 Gmail / Outlook 的实际习惯：
//! - 正确流式读取 `{N}\r\n<N bytes>` literal，避免正文与附件破坏协议帧；
//! - 登录成功后若服务器声明 `ID` 能力自动发送 RFC 2971 `ID`（解决 163/126 `Unsafe Login` 拒绝 SELECT）；
//! - 完整实现 Modified UTF-7 文件夹名编解码（`&XfJT0ZAB-` ↔ `已发送`）；
//! - 始终用 `BODY.PEEK` 拉信头与正文，不意外把未读邮件标为已读。

use std::collections::HashSet;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use rustls::ClientConfig;
use rustls_pki_types::ServerName;
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf,
};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::mime::{self, ParsedHeaders};
use crate::model::{Flags, FolderRole, Security, ServerConfig};
use crate::oauth::xoauth2_sasl_b64;
use crate::probe::imap_quote;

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
        };

        // 读取服务器欢迎语。
        let greeting = client
            .read_response()
            .await
            .context("读取 IMAP 欢迎语失败")?;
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
                let login_res = client.command(&login_cmd).await.context("IMAP 登录失败")?;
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
                    if let Some(rest) = resp.line.strip_prefix(&prefix) {
                        if rest.starts_with("OK") {
                            client.absorb_capabilities(rest);
                            break;
                        }
                        return Err(anyhow!("IMAP XOAUTH2 认证失败：{rest}"));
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
                .command(r#"ID ("name" "mini-mail" "version" "0.1.0" "vendor" "mini-mail")"#)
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

        let mut info = SelectedFolder::default();
        for resp in &responses {
            let line = resp.line.trim();
            if let Some(rest) = line.strip_prefix("* ") {
                if let Some(n) = rest
                    .strip_suffix(" EXISTS")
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
        Ok(info)
    }

    /// 返回当前文件夹中全部邮件的升序 UID 列表。
    pub async fn uid_search_all(&mut self) -> Result<Vec<u32>> {
        let responses = self
            .command("UID SEARCH ALL")
            .await
            .context("查询 UID 列表失败")?;
        let mut uids = Vec::new();
        for resp in &responses {
            if let Some(rest) = resp.line.strip_prefix("* SEARCH") {
                for tok in rest.split_whitespace() {
                    if let Ok(uid) = tok.parse::<u32>() {
                        uids.push(uid);
                    }
                }
            }
        }
        uids.sort_unstable();
        uids.dedup();
        Ok(uids)
    }

    /// 批量拉取邮件信头、标记与大小（使用 `BODY.PEEK`，不改动 `\Seen` 状态）。
    pub async fn fetch_headers(&mut self, uid_set: &str) -> Result<Vec<FetchedHeader>> {
        let cmd = format!(
            "UID FETCH {uid_set} (UID FLAGS RFC822.SIZE INTERNALDATE BODY.PEEK[HEADER.FIELDS (MESSAGE-ID SUBJECT FROM TO CC DATE CONTENT-TYPE)])"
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
        let op = if add {
            "+FLAGS.SILENT"
        } else {
            "-FLAGS.SILENT"
        };
        let cmd = format!("UID STORE {uid} {op} ({flag})");
        self.command(&cmd)
            .await
            .with_context(|| format!("更新邮件标记 {flag} 失败"))?;
        Ok(())
    }

    /// 将当前文件夹的邮件移动到目标文件夹；不支持 `MOVE` 扩展时回落 `COPY + \Deleted + EXPUNGE`。
    pub async fn move_uid(&mut self, uid: u32, dest_path: &str) -> Result<()> {
        let encoded = encode_mutf7(dest_path);
        let dest = imap_quote(&encoded);
        if self.supports_move() {
            let cmd = format!("UID MOVE {uid} {dest}");
            self.command(&cmd)
                .await
                .with_context(|| format!("移动邮件到 {dest_path} 失败"))?;
            return Ok(());
        }
        let copy_cmd = format!("UID COPY {uid} {dest}");
        self.command(&copy_cmd)
            .await
            .with_context(|| format!("复制邮件到 {dest_path} 失败"))?;
        self.delete_uid(uid).await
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

    /// 进入 RFC 2177 `IDLE` 实时推送状态，等待服务器变化、`wake` 通知或超时重续。
    pub async fn idle(&mut self, max_wait: Duration, wake: &Notify) -> Result<IdleOutcome> {
        let tag = self.alloc_tag();
        let line = format!("{tag} IDLE\r\n");
        self.write_all_timeout(line.as_bytes()).await?;

        // 等待 `+ idling` 续行提示；若服务器直接返回带标签 NO/BAD 则报错。
        let prefix = format!("{tag} ");
        loop {
            let resp = self.read_response().await.context("等待 IDLE 响应失败")?;
            if resp.line.starts_with('+') {
                break;
            }
            if let Some(rest) = resp.line.strip_prefix(&prefix) {
                return Err(anyhow!("服务器拒绝 IDLE：{rest}"));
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
            Err(_) => Ok(IdleOutcome::Disconnected),
        }
    }

    async fn wait_idle_event(&mut self) -> IdleOutcome {
        loop {
            let mut raw = Vec::new();
            match self.reader.read_until(b'\n', &mut raw).await {
                Ok(0) | Err(_) => return IdleOutcome::Disconnected,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&raw).trim().to_owned();
                    let upper = line.to_ascii_uppercase();
                    if upper.starts_with("* BYE") {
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
    pub async fn append(&mut self, folder_path: &str, flags: &[&str], raw: &[u8]) -> Result<()> {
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
            if let Some(rest) = resp.line.strip_prefix(&prefix) {
                return Err(anyhow!("服务器拒绝 APPEND：{rest}"));
            }
        }

        self.write_all_timeout(raw).await?;
        self.write_all_timeout(b"\r\n").await?;
        let _ = self
            .read_until_tag(&tag)
            .await
            .with_context(|| format!("写入文件夹 {folder_path} 失败"))?;
        Ok(())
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

    async fn write_all_timeout(&mut self, bytes: &[u8]) -> Result<()> {
        let timeout = self.io_timeout;
        tokio::time::timeout(timeout, async {
            self.reader.get_mut().write_all(bytes).await?;
            self.reader.get_mut().flush().await
        })
        .await
        .map_err(|_| anyhow!("向 IMAP 服务器发送命令超时"))??;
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
        loop {
            let resp = self.read_response().await?;
            if let Some(rest) = resp.line.strip_prefix(&prefix) {
                let upper = rest.to_ascii_uppercase();
                if upper.starts_with("OK") {
                    responses.push(resp);
                    return Ok(responses);
                }
                let detail = rest
                    .strip_prefix("NO")
                    .or_else(|| rest.strip_prefix("BAD"))
                    .map(str::trim)
                    .unwrap_or(rest);
                return Err(anyhow!("IMAP 命令失败：{detail}"));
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

            if let Some((before_lit, lit_len)) = split_trailing_literal(&segment) {
                line.push_str(before_lit);
                let idx = literals.len();
                line.push_str(&format!("{{#{idx}}}"));
                let mut lit = vec![0u8; lit_len];
                tokio::time::timeout(timeout, self.reader.read_exact(&mut lit))
                    .await
                    .map_err(|_| anyhow!("读取 IMAP literal 超时"))??;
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

fn split_trailing_literal(segment: &str) -> Option<(&str, usize)> {
    let without_close = segment.strip_suffix('}')?;
    let open = without_close.rfind('{')?;
    let digits = &without_close[open + 1..];
    let digits = digits.strip_suffix('+').unwrap_or(digits);
    let len = digits.parse::<usize>().ok()?;
    // 防止恶意超长 literal 导致 OOM（上限 64 MB）。
    if len > 64 * 1024 * 1024 {
        return None;
    }
    Some((&segment[..open], len))
}

fn tls_connector() -> Result<TlsConnector> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow!("初始化 TLS 失败：{e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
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
            _ => {}
        }
    }
    // RFC 6154 SPECIAL-USE 缺失时，按常见中英文名称猜测。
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
}
