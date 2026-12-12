//! 账户连接测试：异步验证 IMAP（TCP + TLS/STARTTLS + LOGIN）与 SMTP（TCP + TLS/STARTTLS + EHLO）。
//!
//! M1 只验证连通性与凭据是否正确，M2 再复用同一套 tokio + rustls 通道做完整同步与 IDLE。

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use rustls::ClientConfig;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use zeroize::Zeroize;

use crate::model::{Security, ServerConfig};
use crate::oauth::xoauth2_sasl_b64;

/// 一次连接测试所需的参数。
#[derive(Clone, Debug)]
pub struct ProbeConfig {
    pub imap: ServerConfig,
    pub smtp: ServerConfig,
    pub login: String,
    pub secret: String,
    /// 为 `true` 时使用 `AUTHENTICATE XOAUTH2`（此时 `secret` 为 `access_token`）。
    pub use_xoauth2: bool,
    pub timeout: Duration,
}

impl Drop for ProbeConfig {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

/// 连接测试结果：分别汇报 IMAP 与 SMTP 检查情况。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeReport {
    pub imap_ok: bool,
    pub imap_detail: String,
    pub smtp_ok: bool,
    pub smtp_detail: String,
}

impl ProbeReport {
    pub fn all_ok(&self) -> bool {
        self.imap_ok && self.smtp_ok
    }
}

/// 在独立后台线程里可调用的阻塞包装：建一个轻量 current_thread runtime 执行连接测试。
pub fn probe_account_blocking(config: &ProbeConfig) -> ProbeReport {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    match runtime {
        Ok(rt) => rt.block_on(probe_account(config)),
        Err(err) => ProbeReport {
            imap_ok: false,
            imap_detail: format!("无法启动异步运行时：{err}"),
            smtp_ok: false,
            smtp_detail: "未执行".into(),
        },
    }
}

/// 异步并行测试 IMAP 登录与 SMTP 握手。
pub async fn probe_account(config: &ProbeConfig) -> ProbeReport {
    let timeout = config.timeout;
    let imap_fut = tokio::time::timeout(
        timeout,
        probe_imap(
            &config.imap,
            &config.login,
            &config.secret,
            config.use_xoauth2,
        ),
    );
    let smtp_fut = tokio::time::timeout(timeout, probe_smtp(&config.smtp));

    let (imap_res, smtp_res) = tokio::join!(imap_fut, smtp_fut);

    let (imap_ok, imap_detail) = match imap_res {
        Ok(Ok(msg)) => (true, msg),
        Ok(Err(err)) => (false, err.to_string()),
        Err(_) => (false, format!("连接超时（{} 秒）", timeout.as_secs())),
    };
    let (smtp_ok, smtp_detail) = match smtp_res {
        Ok(Ok(msg)) => (true, msg),
        Ok(Err(err)) => (false, err.to_string()),
        Err(_) => (false, format!("连接超时（{} 秒）", timeout.as_secs())),
    };

    ProbeReport {
        imap_ok,
        imap_detail,
        smtp_ok,
        smtp_detail,
    }
}

fn tls_connector() -> Result<TlsConnector> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow!("初始化 TLS 协议版本失败：{e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

fn server_name(host: &str) -> Result<ServerName<'static>> {
    ServerName::try_from(host.trim().to_owned()).map_err(|_| anyhow!("无效的服务器主机名：{host}"))
}

async fn probe_imap(
    server: &ServerConfig,
    login: &str,
    secret: &str,
    use_xoauth2: bool,
) -> Result<String> {
    let host = server.host.trim();
    if host.is_empty() || server.port == 0 {
        return Err(anyhow!("请填写有效的 IMAP 服务器与端口"));
    }
    if login.trim().is_empty() || secret.is_empty() {
        return Err(anyhow!("请填写登录用户名与凭据"));
    }
    if login.contains(['\r', '\n']) || secret.contains(['\r', '\n']) {
        return Err(anyhow!("用户名或凭据不能包含换行符"));
    }

    let tcp = TcpStream::connect((host, server.port))
        .await
        .with_context(|| format!("无法连接到 {host}:{}", server.port))?;

    match server.security {
        Security::Tls => {
            let connector = tls_connector()?;
            let tls = connector
                .connect(server_name(host)?, tcp)
                .await
                .context("IMAP TLS 握手失败")?;
            imap_login_on(BufReader::new(tls), login, secret, use_xoauth2).await
        }
        Security::StartTls => {
            let mut reader = BufReader::new(tcp);
            expect_imap_greeting(&mut reader).await?;
            reader
                .get_mut()
                .write_all(b"A001 STARTTLS\r\n")
                .await
                .context("发送 STARTTLS 失败")?;
            reader.get_mut().flush().await?;
            expect_imap_tagged_ok(&mut reader, "A001", "STARTTLS").await?;

            let tcp = reader.into_inner();
            let connector = tls_connector()?;
            let tls = connector
                .connect(server_name(host)?, tcp)
                .await
                .context("IMAP STARTTLS 升级失败")?;
            imap_login_after_greeting(BufReader::new(tls), login, secret, use_xoauth2).await
        }
        Security::None => imap_login_on(BufReader::new(tcp), login, secret, use_xoauth2).await,
    }
}

async fn imap_login_on<S>(
    mut reader: BufReader<S>,
    login: &str,
    secret: &str,
    use_xoauth2: bool,
) -> Result<String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    expect_imap_greeting(&mut reader).await?;
    imap_login_after_greeting(reader, login, secret, use_xoauth2).await
}

async fn imap_login_after_greeting<S>(
    mut reader: BufReader<S>,
    login: &str,
    secret: &str,
    use_xoauth2: bool,
) -> Result<String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if use_xoauth2 {
        let b64 = xoauth2_sasl_b64(login, secret);
        let cmd = format!("A002 AUTHENTICATE XOAUTH2 {b64}\r\n");
        reader
            .get_mut()
            .write_all(cmd.as_bytes())
            .await
            .context("发送 IMAP XOAUTH2 失败")?;
        reader.get_mut().flush().await?;
        let prefix = "A002 ";
        for _ in 0..32 {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await?;
            if n == 0 {
                return Err(anyhow!("IMAP XOAUTH2 期间服务器断开连接"));
            }
            let trimmed = line.trim();
            if trimmed.starts_with('+') {
                reader.get_mut().write_all(b"\r\n").await?;
                reader.get_mut().flush().await?;
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                if rest.starts_with("OK") {
                    break;
                }
                return Err(anyhow!("IMAP XOAUTH2 登录失败：{rest}"));
            }
        }
    } else {
        let cmd = format!(
            "A002 LOGIN {} {}\r\n",
            imap_quote(login),
            imap_quote(secret)
        );
        reader
            .get_mut()
            .write_all(cmd.as_bytes())
            .await
            .context("发送 IMAP LOGIN 失败")?;
        reader.get_mut().flush().await?;
        expect_imap_tagged_ok(&mut reader, "A002", "登录").await?;
    }

    let _ = reader.get_mut().write_all(b"A003 LOGOUT\r\n").await;
    let _ = reader.get_mut().flush().await;
    Ok(if use_xoauth2 {
        "IMAP XOAUTH2 连接与登录验证通过".into()
    } else {
        "IMAP 连接与登录验证通过".into()
    })
}

async fn expect_imap_greeting<S>(reader: &mut BufReader<S>) -> Result<()>
where
    S: AsyncRead + Unpin,
{
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .await
        .context("读取 IMAP 欢迎语失败")?;
    if n == 0 {
        return Err(anyhow!("IMAP 服务器提前断开连接"));
    }
    let trimmed = line.trim();
    if trimmed.starts_with("* OK") || trimmed.starts_with("* PREAUTH") {
        Ok(())
    } else {
        Err(anyhow!("IMAP 服务器拒绝连接：{trimmed}"))
    }
}

async fn expect_imap_tagged_ok<S>(reader: &mut BufReader<S>, tag: &str, stage: &str) -> Result<()>
where
    S: AsyncRead + Unpin,
{
    let prefix = format!("{tag} ");
    for _ in 0..64 {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .with_context(|| format!("读取 IMAP {stage}响应失败"))?;
        if n == 0 {
            return Err(anyhow!("IMAP {stage}期间服务器断开连接"));
        }
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(&prefix) {
            if rest.starts_with("OK") {
                return Ok(());
            }
            let detail = rest
                .strip_prefix("NO")
                .or_else(|| rest.strip_prefix("BAD"))
                .map(str::trim)
                .unwrap_or(rest);
            return Err(anyhow!("IMAP {stage}失败（请检查账号与授权码）：{detail}"));
        }
    }
    Err(anyhow!("IMAP {stage}响应异常（未收到带标签的结束行）"))
}

/// 将字符串编码为 RFC 3501 quoted string（转义 `\` 与 `"`）。
pub(crate) fn imap_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        if ch == '\\' || ch == '"' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

async fn probe_smtp(server: &ServerConfig) -> Result<String> {
    let host = server.host.trim();
    if host.is_empty() || server.port == 0 {
        return Err(anyhow!("请填写有效的 SMTP 服务器与端口"));
    }

    let tcp = TcpStream::connect((host, server.port))
        .await
        .with_context(|| format!("无法连接到 {host}:{}", server.port))?;

    match server.security {
        Security::Tls => {
            let connector = tls_connector()?;
            let tls = connector
                .connect(server_name(host)?, tcp)
                .await
                .context("SMTP TLS 握手失败")?;
            smtp_ehlo_on(BufReader::new(tls)).await
        }
        Security::StartTls => {
            let mut reader = BufReader::new(tcp);
            expect_smtp_code(&mut reader, 220, "欢迎语").await?;
            reader
                .get_mut()
                .write_all(b"EHLO mini-mail.local\r\n")
                .await
                .context("发送 EHLO 失败")?;
            reader.get_mut().flush().await?;
            expect_smtp_code(&mut reader, 250, "EHLO").await?;

            reader
                .get_mut()
                .write_all(b"STARTTLS\r\n")
                .await
                .context("发送 SMTP STARTTLS 失败")?;
            reader.get_mut().flush().await?;
            expect_smtp_code(&mut reader, 220, "STARTTLS").await?;

            let tcp = reader.into_inner();
            let connector = tls_connector()?;
            let tls = connector
                .connect(server_name(host)?, tcp)
                .await
                .context("SMTP STARTTLS 升级失败")?;
            smtp_ehlo_after_greeting(BufReader::new(tls)).await
        }
        Security::None => smtp_ehlo_on(BufReader::new(tcp)).await,
    }
}

async fn smtp_ehlo_on<S>(mut reader: BufReader<S>) -> Result<String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    expect_smtp_code(&mut reader, 220, "欢迎语").await?;
    smtp_ehlo_after_greeting(reader).await
}

async fn smtp_ehlo_after_greeting<S>(mut reader: BufReader<S>) -> Result<String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    reader
        .get_mut()
        .write_all(b"EHLO mini-mail.local\r\n")
        .await
        .context("发送 EHLO 失败")?;
    reader.get_mut().flush().await?;
    expect_smtp_code(&mut reader, 250, "EHLO").await?;
    let _ = reader.get_mut().write_all(b"QUIT\r\n").await;
    let _ = reader.get_mut().flush().await;
    Ok("SMTP 握手验证通过".into())
}

async fn expect_smtp_code<S>(reader: &mut BufReader<S>, expected: u16, stage: &str) -> Result<()>
where
    S: AsyncRead + Unpin,
{
    let code_str = format!("{expected:03}");
    for _ in 0..64 {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .with_context(|| format!("读取 SMTP {stage}失败"))?;
        if n == 0 {
            return Err(anyhow!("SMTP {stage}期间服务器断开连接"));
        }
        let trimmed = line.trim();
        if trimmed.len() < 3 {
            return Err(anyhow!("SMTP {stage}响应格式异常：{trimmed}"));
        }
        if !trimmed.starts_with(&code_str) {
            return Err(anyhow!("SMTP {stage}返回错误：{trimmed}"));
        }
        // RFC 5321 多行响应第 4 个字符是 '-'，最后一行是空格或行尾。
        if trimmed.as_bytes().get(3) != Some(&b'-') {
            return Ok(());
        }
    }
    Err(anyhow!("SMTP {stage}响应行数过多"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn imap_quote_escapes_backslash_and_quote() {
        assert_eq!(imap_quote("simple"), r#""simple""#);
        assert_eq!(imap_quote(r#"a"b\c"#), r#""a\"b\\c""#);
    }

    #[tokio::test]
    async fn probe_succeeds_against_local_mock_servers() {
        let imap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        let imap_task = tokio::spawn(async move {
            let (stream, _) = imap_listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            reader
                .get_mut()
                .write_all(b"* OK Mock IMAP ready\r\n")
                .await
                .unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("A002 LOGIN "));
            reader
                .get_mut()
                .write_all(b"A002 OK LOGIN completed\r\n")
                .await
                .unwrap();
            line.clear();
            let _ = reader.read_line(&mut line).await;
            let _ = reader.get_mut().write_all(b"* BYE\r\nA003 OK\r\n").await;
        });

        let smtp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let smtp_port = smtp_listener.local_addr().unwrap().port();
        let smtp_task = tokio::spawn(async move {
            let (stream, _) = smtp_listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            reader
                .get_mut()
                .write_all(b"220 mock.local ESMTP ready\r\n")
                .await
                .unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("EHLO "));
            reader
                .get_mut()
                .write_all(b"250-mock.local\r\n250 SIZE 10485760\r\n")
                .await
                .unwrap();
            line.clear();
            let _ = reader.read_line(&mut line).await;
            let _ = reader.get_mut().write_all(b"221 Bye\r\n").await;
        });

        let cfg = ProbeConfig {
            imap: ServerConfig {
                host: "127.0.0.1".into(),
                port: imap_port,
                security: Security::None,
            },
            smtp: ServerConfig {
                host: "127.0.0.1".into(),
                port: smtp_port,
                security: Security::None,
            },
            login: "alice@example.com".into(),
            secret: "auth-code-123".into(),
            use_xoauth2: false,
            timeout: Duration::from_secs(5),
        };
        let report = probe_account(&cfg).await;
        imap_task.await.unwrap();
        smtp_task.await.unwrap();
        assert!(report.all_ok(), "{report:?}");
    }

    #[tokio::test]
    async fn probe_reports_imap_auth_rejection() {
        let imap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = imap_listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            reader
                .get_mut()
                .write_all(b"* OK Mock IMAP ready\r\n")
                .await
                .unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            reader
                .get_mut()
                .write_all(b"A002 NO [AUTHENTICATIONFAILED] Invalid credentials\r\n")
                .await
                .unwrap();
        });

        let smtp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let smtp_port = smtp_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = smtp_listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            reader
                .get_mut()
                .write_all(b"220 mock.local ESMTP ready\r\n")
                .await
                .unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            reader
                .get_mut()
                .write_all(b"250 mock.local\r\n")
                .await
                .unwrap();
        });

        let cfg = ProbeConfig {
            imap: ServerConfig {
                host: "127.0.0.1".into(),
                port: imap_port,
                security: Security::None,
            },
            smtp: ServerConfig {
                host: "127.0.0.1".into(),
                port: smtp_port,
                security: Security::None,
            },
            login: "alice@example.com".into(),
            secret: "wrong".into(),
            use_xoauth2: false,
            timeout: Duration::from_secs(5),
        };
        let report = probe_account(&cfg).await;
        assert!(!report.imap_ok);
        assert!(report.imap_detail.contains("Invalid credentials"));
        assert!(report.smtp_ok);
    }

    #[tokio::test]
    async fn probe_supports_imap_xoauth2() {
        let imap_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        let imap_task = tokio::spawn(async move {
            let (stream, _) = imap_listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            reader
                .get_mut()
                .write_all(b"* OK Mock OAuth IMAP ready\r\n")
                .await
                .unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("A002 AUTHENTICATE XOAUTH2 "));
            reader
                .get_mut()
                .write_all(b"A002 OK XOAUTH2 completed\r\n")
                .await
                .unwrap();
            line.clear();
            let _ = reader.read_line(&mut line).await;
            let _ = reader.get_mut().write_all(b"* BYE\r\nA003 OK\r\n").await;
        });

        let smtp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let smtp_port = smtp_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (stream, _) = smtp_listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            reader
                .get_mut()
                .write_all(b"220 mock.local ESMTP ready\r\n")
                .await
                .unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            reader
                .get_mut()
                .write_all(b"250-mock.local\r\n250 AUTH XOAUTH2\r\n")
                .await
                .unwrap();
        });

        let cfg = ProbeConfig {
            imap: ServerConfig {
                host: "127.0.0.1".into(),
                port: imap_port,
                security: Security::None,
            },
            smtp: ServerConfig {
                host: "127.0.0.1".into(),
                port: smtp_port,
                security: Security::None,
            },
            login: "alice@gmail.com".into(),
            secret: "ya29.mock".into(),
            use_xoauth2: true,
            timeout: Duration::from_secs(5),
        };
        let report = probe_account(&cfg).await;
        imap_task.await.unwrap();
        assert!(report.all_ok(), "{report:?}");
        assert!(report.imap_detail.contains("XOAUTH2"));
    }
}
