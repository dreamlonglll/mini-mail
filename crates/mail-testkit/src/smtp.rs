//! 明文 SMTP 服务器：EHLO / HELO、AUTH PLAIN / LOGIN、MAIL、RCPT、DATA、RSET、NOOP、QUIT。
//!
//! - 收件人是本地用户的，投递到他的收件箱（未读），正在 IDLE 的连接会收到 EXISTS；
//! - 外部收件人只记录在 SMTP 日志里，绝不往外转发；
//! - 未认证时只接受发给本地用户的信（像 MX 一样），认证后才允许外部收件人；
//! - 不碰发件人自己的「已发送」：那由客户端 APPEND。

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::state::{INBOX, Shared, SmtpRecord, normalize_crlf};

/// 单封邮件大小上限（EHLO 里声明为 SIZE）。
const MAX_MESSAGE_BYTES: usize = 50 * 1024 * 1024;
/// 单个命令行长度上限（AUTH 的 base64 也够用）。
const MAX_LINE_BYTES: usize = 16 * 1024;
/// 单封邮件最多收件人数。
const MAX_RECIPIENTS: usize = 200;

/// 一次邮件事务（MAIL FROM 到 DATA 结束）。
#[derive(Default)]
struct Transaction {
    mail_from: Option<String>,
    recipients: Vec<String>,
}

struct Session<S> {
    stream: BufReader<S>,
    shared: Arc<Shared>,
    peer: SocketAddr,
    helo: Option<String>,
    auth_user: Option<String>,
    tx: Transaction,
}

/// 处理一个 SMTP 连接，直到 QUIT 或断开。
pub(crate) async fn serve<S>(stream: S, peer: SocketAddr, shared: Arc<Shared>) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut session = Session {
        stream: BufReader::new(stream),
        shared,
        peer,
        helo: None,
        auth_user: None,
        tx: Transaction::default(),
    };
    session.run().await
}

/// 取出 `FROM:<addr> 参数` / `TO:<addr>` 里的地址。
fn parse_path(arg: &str, keyword: &str) -> Option<(String, String)> {
    let rest = arg.trim_start();
    if rest.len() < keyword.len() || !rest[..keyword.len()].eq_ignore_ascii_case(keyword) {
        return None;
    }
    let rest = rest[keyword.len()..].trim_start();
    let rest = rest.strip_prefix('<')?;
    let end = rest.find('>')?;
    let addr = rest[..end].trim();
    // 去掉源路由 `@a,@b:user@host`。
    let addr = addr.rsplit_once(':').map_or(addr, |(_, a)| a);
    Some((addr.to_owned(), rest[end + 1..].trim().to_owned()))
}

fn valid_address(addr: &str) -> bool {
    addr.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty() && !domain.is_empty() && !addr.contains(char::is_whitespace)
    })
}

impl<S> Session<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    async fn reply(&mut self, text: &str) -> Result<()> {
        let stream = self.stream.get_mut();
        stream.write_all(text.as_bytes()).await?;
        stream.write_all(b"\r\n").await?;
        stream.flush().await?;
        Ok(())
    }

    /// 读一行（去掉行尾），断开时返回 `None`。
    async fn read_line(&mut self) -> Result<Option<String>> {
        let mut buf = Vec::new();
        if self.stream.read_until(b'\n', &mut buf).await? == 0 {
            return Ok(None);
        }
        if buf.len() > MAX_LINE_BYTES {
            self.reply("500 5.5.6 Line too long").await?;
            bail!("SMTP 命令行过长");
        }
        let line = String::from_utf8_lossy(&buf);
        Ok(Some(line.trim_end_matches(['\r', '\n']).to_owned()))
    }

    async fn run(&mut self) -> Result<()> {
        let greeting = format!(
            "220 {} ESMTP fake mail provider ready",
            self.shared.hostname
        );
        self.reply(&greeting).await?;
        while let Some(line) = self.read_line().await? {
            let (verb, arg) = match line.split_once(' ') {
                Some((v, a)) => (v.to_ascii_uppercase(), a.to_owned()),
                None => (line.to_ascii_uppercase(), String::new()),
            };
            log::debug!("SMTP {} <- {verb}", self.peer);
            match verb.as_str() {
                "EHLO" | "HELO" => self.cmd_helo(&verb, &arg).await?,
                "AUTH" => self.cmd_auth(&arg).await?,
                "MAIL" => self.cmd_mail(&arg).await?,
                "RCPT" => self.cmd_rcpt(&arg).await?,
                "DATA" => self.cmd_data().await?,
                "RSET" => {
                    self.tx = Transaction::default();
                    self.reply("250 2.0.0 Ok").await?;
                }
                "NOOP" => self.reply("250 2.0.0 Ok").await?,
                "VRFY" => {
                    self.reply("252 2.5.2 Cannot VRFY user, but will accept message")
                        .await?;
                }
                "HELP" => {
                    self.reply("214 2.0.0 EHLO HELO AUTH MAIL RCPT DATA RSET NOOP QUIT")
                        .await?;
                }
                "STARTTLS" => {
                    self.reply("454 4.7.0 TLS not available on this plaintext test server")
                        .await?;
                }
                "QUIT" => {
                    self.reply("221 2.0.0 Bye").await?;
                    return Ok(());
                }
                "" => self.reply("500 5.5.2 Empty command").await?,
                _ => {
                    self.reply("500 5.5.2 Syntax error, command unrecognized")
                        .await?;
                }
            }
        }
        Ok(())
    }

    async fn cmd_helo(&mut self, verb: &str, arg: &str) -> Result<()> {
        let domain = arg.trim();
        if domain.is_empty() {
            return self.reply("501 5.5.4 Syntax: EHLO hostname").await;
        }
        self.helo = Some(domain.to_owned());
        self.tx = Transaction::default();
        let host = self.shared.hostname.clone();
        if verb == "HELO" {
            return self.reply(&format!("250 {host}")).await;
        }
        let lines = [
            format!("250-{host} Hello {domain}"),
            format!("250-SIZE {MAX_MESSAGE_BYTES}"),
            "250-8BITMIME".to_owned(),
            "250-ENHANCEDSTATUSCODES".to_owned(),
            "250-SMTPUTF8".to_owned(),
            "250 AUTH PLAIN LOGIN".to_owned(),
        ];
        self.reply(&lines.join("\r\n")).await
    }

    async fn cmd_auth(&mut self, arg: &str) -> Result<()> {
        if self.helo.is_none() {
            return self.reply("503 5.5.1 Send EHLO first").await;
        }
        if self.auth_user.is_some() {
            return self.reply("503 5.5.1 Already authenticated").await;
        }
        if self.tx.mail_from.is_some() {
            return self
                .reply("503 5.5.1 AUTH not allowed during a mail transaction")
                .await;
        }
        let mut parts = arg.split_whitespace();
        let mechanism = parts.next().unwrap_or_default().to_ascii_uppercase();
        let initial = parts.next().map(str::to_owned);
        let credentials = match mechanism.as_str() {
            "PLAIN" => {
                let Some(response) = self.sasl_response(initial, "").await? else {
                    return Ok(());
                };
                let parts: Vec<&[u8]> = response.split(|&b| b == 0).collect();
                (parts.len() == 3).then(|| {
                    (
                        String::from_utf8_lossy(parts[1]).into_owned(),
                        String::from_utf8_lossy(parts[2]).into_owned(),
                    )
                })
            }
            "LOGIN" => {
                // 334 后的挑战文本是 base64 的 "Username:" / "Password:"。
                let Some(user) = self.sasl_response(initial, "VXNlcm5hbWU6").await? else {
                    return Ok(());
                };
                let Some(pass) = self.sasl_response(None, "UGFzc3dvcmQ6").await? else {
                    return Ok(());
                };
                Some((
                    String::from_utf8_lossy(&user).into_owned(),
                    String::from_utf8_lossy(&pass).into_owned(),
                ))
            }
            _ => {
                return self
                    .reply("504 5.5.4 Unrecognized authentication type")
                    .await;
            }
        };
        let user = credentials
            .and_then(|(login, password)| self.shared.read(|s| s.authenticate(&login, &password)));
        match user {
            Some(user) => {
                log::info!("SMTP 登录成功：{user}（{}）", self.peer);
                self.auth_user = Some(user);
                self.reply("235 2.7.0 Authentication successful").await
            }
            None => {
                log::info!("SMTP 登录失败（{}）", self.peer);
                self.reply("535 5.7.8 Authentication credentials invalid")
                    .await
            }
        }
    }

    /// 取一段 SASL 响应：有初始响应直接用，否则发 `334 <challenge>` 再读一行。
    /// 客户端取消（`*`）或 base64 不合法时已回复错误，返回 `None`。
    async fn sasl_response(
        &mut self,
        initial: Option<String>,
        challenge: &str,
    ) -> Result<Option<Vec<u8>>> {
        let response = match initial {
            Some(r) => r,
            None => {
                self.reply(&format!("334 {challenge}")).await?;
                match self.read_line().await? {
                    Some(line) => line.trim().to_owned(),
                    None => bail!("客户端在 AUTH 中断开连接"),
                }
            }
        };
        if response == "*" {
            self.reply("501 5.0.0 Authentication cancelled").await?;
            return Ok(None);
        }
        if response == "=" {
            return Ok(Some(Vec::new()));
        }
        match STANDARD.decode(response.as_bytes()) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(_) => {
                self.reply("501 5.5.2 Invalid base64 data").await?;
                Ok(None)
            }
        }
    }

    async fn cmd_mail(&mut self, arg: &str) -> Result<()> {
        if self.helo.is_none() {
            return self.reply("503 5.5.1 Send EHLO first").await;
        }
        if self.tx.mail_from.is_some() {
            return self.reply("503 5.5.1 Nested MAIL command").await;
        }
        let Some((addr, params)) = parse_path(arg, "FROM:") else {
            return self.reply("501 5.5.4 Syntax: MAIL FROM:<address>").await;
        };
        if !addr.is_empty() && !valid_address(&addr) {
            return self.reply("553 5.1.7 Invalid sender address").await;
        }
        for param in params.split_whitespace() {
            if let Some(size) = param
                .split_once('=')
                .filter(|(k, _)| k.eq_ignore_ascii_case("SIZE"))
                .and_then(|(_, v)| v.parse::<usize>().ok())
                && size > MAX_MESSAGE_BYTES
            {
                return self
                    .reply("552 5.3.4 Message size exceeds fixed limit")
                    .await;
            }
        }
        self.tx.mail_from = Some(addr);
        self.reply("250 2.1.0 Ok").await
    }

    async fn cmd_rcpt(&mut self, arg: &str) -> Result<()> {
        if self.tx.mail_from.is_none() {
            return self.reply("503 5.5.1 Need MAIL command first").await;
        }
        let Some((addr, _)) = parse_path(arg, "TO:") else {
            return self.reply("501 5.5.4 Syntax: RCPT TO:<address>").await;
        };
        if !valid_address(&addr) {
            return self.reply("553 5.1.3 Invalid recipient address").await;
        }
        if self.tx.recipients.len() >= MAX_RECIPIENTS {
            return self.reply("452 4.5.3 Too many recipients").await;
        }
        let local = self.shared.read(|s| s.user(&addr).is_some());
        if !local && self.auth_user.is_none() {
            return self.reply("554 5.7.1 Relay access denied").await;
        }
        if !self
            .tx
            .recipients
            .iter()
            .any(|r| r.eq_ignore_ascii_case(&addr))
        {
            self.tx.recipients.push(addr);
        }
        self.reply("250 2.1.5 Ok").await
    }

    async fn cmd_data(&mut self) -> Result<()> {
        if self.tx.mail_from.is_none() {
            return self.reply("503 5.5.1 Need MAIL command first").await;
        }
        if self.tx.recipients.is_empty() {
            return self.reply("554 5.5.1 No valid recipients").await;
        }
        self.reply("354 End data with <CR><LF>.<CR><LF>").await?;
        let mut data = Vec::new();
        let mut too_big = false;
        loop {
            let mut line = Vec::new();
            if self.stream.read_until(b'\n', &mut line).await? == 0 {
                bail!("客户端在 DATA 中断开连接");
            }
            let content = line
                .strip_suffix(b"\n")
                .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
                .unwrap_or(&line);
            if content == b"." {
                break;
            }
            if too_big {
                continue;
            }
            // 去掉点填充：行首的 `..` 还原成 `.`。
            let unstuffed = line.strip_prefix(b".").unwrap_or(&line);
            data.extend_from_slice(unstuffed);
            if data.len() > MAX_MESSAGE_BYTES {
                too_big = true;
                data.clear();
            }
        }
        let tx = std::mem::take(&mut self.tx);
        if too_big {
            return self
                .reply("552 5.3.4 Message size exceeds fixed limit")
                .await;
        }
        let queue_id = self.deliver(tx, normalize_crlf(&data));
        self.reply(&format!("250 2.0.0 Ok: queued as {queue_id}"))
            .await
    }

    /// 投递给本地收件人（加 Return-Path / Received 追踪头），外部收件人只记录。返回队列号。
    fn deliver(&self, tx: Transaction, raw: Vec<u8>) -> String {
        let now = chrono::Local::now().fixed_offset();
        let queue_id = format!("{:X}", now.timestamp_nanos_opt().unwrap_or_default());
        let mail_from = tx.mail_from.unwrap_or_default();
        let helo = self.helo.clone().unwrap_or_default();
        let auth_user = self.auth_user.clone();
        let hostname = self.shared.hostname.clone();
        let peer = self.peer;
        let record = self.shared.write(|s| {
            let mut local = Vec::new();
            let mut external = Vec::new();
            for rcpt in &tx.recipients {
                if s.user(rcpt).is_none() {
                    external.push(rcpt.clone());
                    continue;
                }
                let trace = format!(
                    "Return-Path: <{mail_from}>\r\n\
                     Delivered-To: {rcpt}\r\n\
                     Received: from {helo} ({peer})\r\n\tby {hostname} with {} id {queue_id}\r\n\tfor <{rcpt}>; {}\r\n",
                    if auth_user.is_some() { "ESMTPA" } else { "ESMTP" },
                    now.to_rfc2822(),
                );
                let mut copy = trace.into_bytes();
                copy.extend_from_slice(&raw);
                match s.append(rcpt, INBOX, Arc::from(copy), Default::default(), now) {
                    Ok(_) => local.push(rcpt.clone()),
                    Err(err) => log::warn!("投递给 {rcpt} 失败：{err}"),
                }
            }
            let record = SmtpRecord {
                auth_user: auth_user.clone(),
                mail_from: mail_from.clone(),
                local_recipients: local,
                external_recipients: external,
                received_at: now.timestamp(),
                raw: raw.clone(),
            };
            s.smtp_log.push(record.clone());
            record
        });
        log::info!(
            "SMTP 收信 {queue_id}：发件人 {}，投递 {:?}，外部只记录 {:?}",
            record.mail_from,
            record.local_recipients,
            record.external_recipients
        );
        queue_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_envelope_paths() {
        assert_eq!(
            parse_path("FROM:<alice@example.test> SIZE=100", "FROM:"),
            Some(("alice@example.test".into(), "SIZE=100".into()))
        );
        assert_eq!(
            parse_path("to: <@relay.example:bob@example.test>", "TO:"),
            Some(("bob@example.test".into(), String::new()))
        );
        assert_eq!(
            parse_path("FROM:<>", "FROM:"),
            Some((String::new(), String::new()))
        );
        assert!(parse_path("FROM alice@example.test", "FROM:").is_none());
        assert!(valid_address("a@b.c"));
        assert!(!valid_address("a b@c"));
    }
}
