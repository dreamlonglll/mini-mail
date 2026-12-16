//! OAuth2 浏览器授权（RFC 8252 回环端口 + RFC 7636 PKCE S256）与令牌刷新，以及 IMAP/SMTP `XOAUTH2` SASL 编码。
//!
//! 直接复用 `tokio` + `tokio-rustls` + `ring` + `base64`（零新增外部依赖）：
//! - 支持 Google (Gmail) 与 Microsoft (Outlook / Office 365) 官方端点，也允许通过配置覆盖端点（供自建代理或本地集成测试使用）；
//! - 每次授权动态绑定 `127.0.0.1:0` 临时回环端口，严格校验 `state` 防 CSRF，并在浏览器里展示清晰的中文结果页；
//! - 支持取消通道随时中断等待中的浏览器授权。

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::pki_types::ServerName;
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::model::OAuthProvider;
use crate::proxy::{detect_http_proxy, establish_connect_tunnel};
use crate::tls::tls_connector;
use crate::vault::Credential;

/// 需要用户重新授权的 OAuth2 永久性错误（不应无限自动重试）。
#[derive(Debug, thiserror::Error)]
#[error("OAuth2 授权已失效，需要重新登录：{0}")]
pub struct OAuthReauthRequired(pub String);

/// 判断错误链是否属于「需要重新授权」类错误。
pub fn is_oauth_reauth_required(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.downcast_ref::<OAuthReauthRequired>().is_some())
}

const TOKEN_TIMEOUT: Duration = Duration::from_secs(20);
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_TOKEN_HEADER_BYTES: usize = 64 * 1024;
const MAX_TOKEN_BODY_BYTES: usize = 1024 * 1024;
const OAUTH_USER_AGENT: &str = concat!("mini-mail/", env!("CARGO_PKG_VERSION"));

/// OAuth2 流程所需的端点与客户端配置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthConfig {
    pub provider: OAuthProvider,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub auth_url: String,
    pub token_url: String,
    pub scope: String,
    pub extra_auth_params: Vec<(String, String)>,
}

impl OAuthConfig {
    /// 构建指定服务商的默认 OAuth2 配置；支持通过环境变量覆盖 Client ID/Secret 与端点（测试用）。
    pub fn for_provider(provider: OAuthProvider, client_id: impl Into<String>) -> OAuthConfig {
        let client_id = client_id.into();
        match provider {
            OAuthProvider::Google => OAuthConfig {
                provider,
                client_id,
                client_secret: env_non_empty("MINI_MAIL_GOOGLE_CLIENT_SECRET"),
                auth_url: env_non_empty("MINI_MAIL_GOOGLE_AUTH_URL")
                    .unwrap_or_else(|| "https://accounts.google.com/o/oauth2/v2/auth".into()),
                token_url: env_non_empty("MINI_MAIL_GOOGLE_TOKEN_URL")
                    .unwrap_or_else(|| "https://oauth2.googleapis.com/token".into()),
                scope: "https://mail.google.com/ https://www.googleapis.com/auth/calendar openid email".into(),
                extra_auth_params: vec![
                    ("access_type".into(), "offline".into()),
                    ("prompt".into(), "consent".into()),
                ],
            },
            OAuthProvider::Microsoft => OAuthConfig {
                provider,
                client_id,
                client_secret: env_non_empty("MINI_MAIL_MICROSOFT_CLIENT_SECRET"),
                auth_url: env_non_empty("MINI_MAIL_MICROSOFT_AUTH_URL").unwrap_or_else(|| {
                    "https://login.microsoftonline.com/common/oauth2/v2.0/authorize".into()
                }),
                token_url: env_non_empty("MINI_MAIL_MICROSOFT_TOKEN_URL").unwrap_or_else(|| {
                    "https://login.microsoftonline.com/common/oauth2/v2.0/token".into()
                }),
                scope: "https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send offline_access openid email".into(),
                extra_auth_params: vec![("prompt".into(), "select_account".into())],
            },
        }
    }

    /// 构建指定服务商的 OAuth2 配置，优先使用已保存在加密凭据里的 `client_secret`，为空时再回退读取环境变量。
    pub fn for_provider_with_secret(
        provider: OAuthProvider,
        client_id: impl Into<String>,
        saved_secret: Option<&str>,
    ) -> OAuthConfig {
        let mut cfg = Self::for_provider(provider, client_id);
        if let Some(sec) = saved_secret.map(str::trim).filter(|s| !s.is_empty()) {
            cfg.client_secret = Some(sec.to_owned());
        }
        cfg
    }

    /// 构建包含云端日历读写权限的 OAuth2 配置：
    /// - Google：包含 Gmail 与 Google Calendar scope；
    /// - Microsoft：包含 Microsoft Graph `Calendars.ReadWrite` 与 `offline_access`（授权后同一 `refresh_token` 可分别换取 IMAP 与 Graph 令牌）。
    pub fn for_provider_calendar(
        provider: OAuthProvider,
        client_id: impl Into<String>,
        saved_secret: Option<&str>,
    ) -> OAuthConfig {
        let mut cfg = Self::for_provider_with_secret(provider, client_id, saved_secret);
        if provider == OAuthProvider::Microsoft {
            cfg.scope =
                "https://graph.microsoft.com/Calendars.ReadWrite offline_access openid email"
                    .into();
        }
        cfg
    }

    /// 读取环境变量里预设的默认 Client ID（未配置返回空串）。
    pub fn env_client_id(provider: OAuthProvider) -> String {
        match provider {
            OAuthProvider::Google => {
                env_non_empty("MINI_MAIL_GOOGLE_CLIENT_ID").unwrap_or_default()
            }
            OAuthProvider::Microsoft => {
                env_non_empty("MINI_MAIL_MICROSOFT_CLIENT_ID").unwrap_or_default()
            }
        }
    }

    /// 读取环境变量里预设的默认 Client Secret（未配置返回空串）。
    pub fn env_client_secret(provider: OAuthProvider) -> String {
        match provider {
            OAuthProvider::Google => {
                env_non_empty("MINI_MAIL_GOOGLE_CLIENT_SECRET").unwrap_or_default()
            }
            OAuthProvider::Microsoft => {
                env_non_empty("MINI_MAIL_MICROSOFT_CLIENT_SECRET").unwrap_or_default()
            }
        }
    }
}

/// 一次 OAuth2 授权或刷新后得到的令牌结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthToken {
    pub provider: OAuthProvider,
    pub access_token: String,
    pub refresh_token: String,
    /// Unix 秒（UTC）。
    pub expires_at: i64,
}

impl OAuthToken {
    pub fn into_credential(self, client_id: impl Into<String>) -> Credential {
        let provider = self.provider;
        let default_secret = OAuthConfig::for_provider(provider, "").client_secret;
        self.into_credential_with_secret(client_id, default_secret)
    }

    pub fn into_credential_with_secret(
        self,
        client_id: impl Into<String>,
        client_secret: Option<String>,
    ) -> Credential {
        Credential::OAuth2 {
            provider: self.provider,
            client_id: client_id.into(),
            client_secret: client_secret
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            expires_at: Some(self.expires_at),
            graph_access_token: None,
            graph_expires_at: None,
        }
    }
}

/// 生成符合 RFC 7636 的 PKCE `(code_verifier, code_challenge_s256)`。
pub fn generate_pkce() -> (String, String) {
    let mut raw = [0u8; 32];
    let rng = SystemRandom::new();
    let _ = rng.fill(&mut raw);
    let verifier = URL_SAFE_NO_PAD.encode(raw);
    let hash = digest(&SHA256, verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(hash.as_ref());
    (verifier, challenge)
}

/// 编码 IMAP `AUTHENTICATE XOAUTH2` 与 SMTP `AUTH XOAUTH2` 通用的 Base64 SASL 负载。
pub fn xoauth2_sasl_b64(user: &str, access_token: &str) -> String {
    let payload = format!("user={user}\x01auth=Bearer {access_token}\x01\x01");
    STANDARD.encode(payload.as_bytes())
}

/// 供 UI 层随时中断等待中的浏览器 OAuth2 授权（避免界面 crate 直接依赖 `tokio`）。
pub struct OAuthCancel(oneshot::Sender<()>);

impl OAuthCancel {
    /// 通知后台授权线程立即取消等待。
    pub fn cancel(self) {
        let _ = self.0.send(());
    }
}

/// 传给 [`authorize_loopback_blocking`] 的取消接收端。
pub struct OAuthCancelRx(oneshot::Receiver<()>);

/// 创建一对用于中断浏览器 OAuth2 授权的取消句柄。
pub fn cancel_pair() -> (OAuthCancel, OAuthCancelRx) {
    let (tx, rx) = oneshot::channel();
    (OAuthCancel(tx), OAuthCancelRx(rx))
}

/// 执行完整的浏览器回环 OAuth2 + PKCE 授权流程（阻塞包装，适合在后台线程调用）。
///
/// `open_browser` 收到拼好的授权 URL 后负责调起系统浏览器；触发 `cancel` 可立即中止等待。
pub fn authorize_loopback_blocking(
    config: &OAuthConfig,
    login_hint: Option<&str>,
    open_browser: impl FnOnce(String) -> Result<(), String>,
    cancel: OAuthCancelRx,
) -> Result<OAuthToken> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建 OAuth2 异步运行时失败")?;
    runtime.block_on(authorize_loopback(
        config,
        login_hint,
        open_browser,
        cancel.0,
    ))
}

/// 用 `refresh_token` 刷新过期的 `access_token`（阻塞包装，适合后台发信线程调用）。
pub fn refresh_access_token_blocking(
    config: &OAuthConfig,
    refresh_token: &str,
) -> Result<OAuthToken> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建 OAuth2 刷新运行时失败")?;
    runtime.block_on(refresh_access_token(config, refresh_token))
}

/// 异步执行完整 OAuth2 浏览器回环授权 + PKCE 换取令牌。
pub async fn authorize_loopback(
    config: &OAuthConfig,
    login_hint: Option<&str>,
    open_browser: impl FnOnce(String) -> Result<(), String>,
    cancel: oneshot::Receiver<()>,
) -> Result<OAuthToken> {
    if config.client_id.trim().is_empty() {
        bail!("请先填写 OAuth2 Client ID（或在环境变量中预设）");
    }

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("绑定本地 OAuth2 回环端口失败")?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");

    let (verifier, challenge) = generate_pkce();
    let state = random_hex(16);
    let auth_url = build_authorize_url(config, &redirect_uri, &state, &challenge, login_hint);

    open_browser(auth_url).map_err(|e| anyhow!("无法打开浏览器完成授权：{e}"))?;

    let code = tokio::select! {
        res = wait_for_callback(listener, &state) => res?,
        _ = cancel => bail!("已取消浏览器授权"),
        _ = tokio::time::sleep(CALLBACK_TIMEOUT) => bail!("等待浏览器授权超时（3 分钟），请重试"),
    };

    exchange_authorization_code(config, &code, &redirect_uri, &verifier).await
}

/// 用 `refresh_token` 刷新过期的 `access_token`。
pub async fn refresh_access_token(config: &OAuthConfig, refresh_token: &str) -> Result<OAuthToken> {
    if refresh_token.trim().is_empty() {
        return Err(
            OAuthReauthRequired("缺少 refresh_token，请重新进行浏览器 OAuth2 授权".into()).into(),
        );
    }
    if config.client_id.trim().is_empty() {
        return Err(OAuthReauthRequired("刷新 OAuth2 令牌需要配置对应的 Client ID".into()).into());
    }
    let mut form = vec![
        ("grant_type", "refresh_token".to_owned()),
        ("client_id", config.client_id.trim().to_owned()),
        ("refresh_token", refresh_token.to_owned()),
    ];
    if config.provider == OAuthProvider::Microsoft {
        // 微软在省略 scope 时按最初授权的范围签发令牌；日历重新授权只申请了 Graph，
        // 必须显式指明邮件范围，否则会换回不能收发信的 Graph 令牌。
        form.push(("scope", config.scope.clone()));
    }
    if let Some(secret) = config.client_secret.as_deref().filter(|s| !s.is_empty()) {
        form.push(("client_secret", secret.to_owned()));
    }
    let body = encode_form(&form);
    let resp = post_form_json(&config.token_url, &body).await?;
    parse_token_response(config.provider, resp, Some(refresh_token))
}

/// 用已有的 Microsoft `refresh_token` 换取面向 Microsoft Graph 日历受众的专属 `access_token`。
///
/// Microsoft Identity Platform v2.0 规定单个 Access Token 只能绑定一个资源受众（Audience），
/// 因此同步 Outlook 日历时通过 `scope=https://graph.microsoft.com/Calendars.ReadWrite offline_access`
/// 独立刷新并缓存到 `Credential::OAuth2::graph_access_token`。
pub async fn refresh_microsoft_graph_token(
    config: &OAuthConfig,
    refresh_token: &str,
) -> Result<OAuthToken> {
    if refresh_token.trim().is_empty() {
        return Err(
            OAuthReauthRequired("缺少 refresh_token，请重新授权 Microsoft 账户".into()).into(),
        );
    }
    if config.client_id.trim().is_empty() {
        return Err(
            OAuthReauthRequired("刷新 Microsoft Graph 令牌需要配置 Client ID".into()).into(),
        );
    }
    let mut form = vec![
        ("grant_type", "refresh_token".to_owned()),
        ("client_id", config.client_id.trim().to_owned()),
        ("refresh_token", refresh_token.to_owned()),
        (
            "scope",
            "https://graph.microsoft.com/Calendars.ReadWrite offline_access".to_owned(),
        ),
    ];
    if let Some(secret) = config.client_secret.as_deref().filter(|s| !s.is_empty()) {
        form.push(("client_secret", secret.to_owned()));
    }
    let body = encode_form(&form);
    let resp = post_form_json(&config.token_url, &body).await?;
    parse_token_response(OAuthProvider::Microsoft, resp, Some(refresh_token))
}

/// 令牌是否已过期或将在 2 分钟内过期。
pub fn is_token_expiring(expires_at: i64) -> bool {
    expires_at <= chrono::Utc::now().timestamp() + 120
}

fn build_authorize_url(
    config: &OAuthConfig,
    redirect_uri: &str,
    state: &str,
    challenge: &str,
    login_hint: Option<&str>,
) -> String {
    let mut params = vec![
        ("response_type", "code".to_owned()),
        ("client_id", config.client_id.trim().to_owned()),
        ("redirect_uri", redirect_uri.to_owned()),
        ("scope", config.scope.clone()),
        ("state", state.to_owned()),
        ("code_challenge", challenge.to_owned()),
        ("code_challenge_method", "S256".to_owned()),
    ];
    if let Some(hint) = login_hint.map(str::trim).filter(|s| !s.is_empty()) {
        params.push(("login_hint", hint.to_owned()));
    }
    for (k, v) in &config.extra_auth_params {
        params.push((k.as_str(), v.clone()));
    }
    let sep = if config.auth_url.contains('?') {
        '&'
    } else {
        '?'
    };
    format!("{}{sep}{}", config.auth_url, encode_form(&params))
}

async fn wait_for_callback(listener: TcpListener, expected_state: &str) -> Result<String> {
    loop {
        let (mut stream, _) = listener
            .accept()
            .await
            .context("接收浏览器 OAuth2 回调连接失败")?;
        let mut buf = vec![0u8; 8192];
        let n = stream.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            continue;
        }
        let req = String::from_utf8_lossy(&buf[..n]);
        let Some(first_line) = req.lines().next() else {
            continue;
        };
        let path = first_line.split_whitespace().nth(1).unwrap_or("/");
        // 忽略浏览器顺手请求的 favicon.ico，继续等待真正的 /callback。
        if !path.starts_with("/callback") {
            let _ = write_html_response(&mut stream, 404, "未找到回调路径").await;
            continue;
        }
        let query = path.split_once('?').map_or("", |(_, q)| q);
        let params = parse_query(query);

        if let Some(err) = params.get("error") {
            let desc = params
                .get("error_description")
                .map(String::as_str)
                .unwrap_or(err.as_str());
            let _ = write_html_response(
                &mut stream,
                400,
                &format!("授权未完成：{desc}。请返回 mini-mail 重试。"),
            )
            .await;
            bail!("服务商拒绝授权：{desc}");
        }
        let Some(got_state) = params.get("state") else {
            let _ = write_html_response(&mut stream, 400, "回调缺少 state 参数").await;
            bail!("OAuth2 回调缺少 state 参数");
        };
        if got_state != expected_state {
            let _ = write_html_response(&mut stream, 400, "state 校验失败，请重新发起授权").await;
            bail!("OAuth2 state 校验不匹配，已中止授权");
        }
        let Some(code) = params.get("code").filter(|c| !c.is_empty()) else {
            let _ = write_html_response(&mut stream, 400, "回调缺少授权码 code").await;
            bail!("OAuth2 回调缺少授权码");
        };

        let _ = write_html_response(
            &mut stream,
            200,
            "授权成功！请返回 mini-mail 客户端，现在可以关闭此页面。",
        )
        .await;
        return Ok(code.clone());
    }
}

async fn write_html_response(stream: &mut TcpStream, status: u16, message: &str) -> Result<()> {
    let reason = if status == 200 { "OK" } else { "Bad Request" };
    let escaped = escape_html(message);
    let body = format!(
        "<!DOCTYPE html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\">\
         <title>mini-mail OAuth2</title>\
         <style>body{{font-family:-apple-system,'Segoe UI','Microsoft YaHei',sans-serif;\
         display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0;\
         background:#f8fafc;color:#0f172a;}}\
         .card{{background:#fff;border:1px solid #e2e8f0;border-radius:12px;padding:28px 36px;\
         max-width:440px;box-shadow:0 8px 24px rgba(15,23,42,.06);text-align:center;}}\
         h2{{margin:0 0 10px;font-size:18px;}}p{{margin:0;color:#475569;line-height:1.6;}}</style>\
         </head><body><div class=\"card\"><h2>mini-mail 邮箱授权</h2><p>{escaped}</p></div></body></html>"
    );
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

async fn exchange_authorization_code(
    config: &OAuthConfig,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
) -> Result<OAuthToken> {
    let mut form = vec![
        ("grant_type", "authorization_code".to_owned()),
        ("client_id", config.client_id.trim().to_owned()),
        ("code", code.to_owned()),
        ("redirect_uri", redirect_uri.to_owned()),
        ("code_verifier", verifier.to_owned()),
    ];
    if let Some(secret) = config.client_secret.as_deref().filter(|s| !s.is_empty()) {
        form.push(("client_secret", secret.to_owned()));
    }
    let body = encode_form(&form);
    let resp = post_form_json(&config.token_url, &body).await?;
    parse_token_response(config.provider, resp, None)
}

#[derive(Deserialize)]
struct TokenEndpointJson {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    error: Option<String>,
    error_description: Option<String>,
}

fn parse_token_response(
    provider: OAuthProvider,
    raw_json: Vec<u8>,
    fallback_refresh: Option<&str>,
) -> Result<OAuthToken> {
    let parsed: TokenEndpointJson = serde_json::from_slice(&raw_json).with_context(|| {
        format!(
            "解析 OAuth2 令牌响应失败：{}",
            String::from_utf8_lossy(&raw_json)
        )
    })?;
    if let Some(err) = parsed.error {
        let code = err.trim().to_ascii_lowercase();
        let detail = parsed.error_description.unwrap_or(err);
        if matches!(
            code.as_str(),
            "invalid_grant" | "unauthorized_client" | "invalid_client" | "access_denied"
        ) {
            return Err(OAuthReauthRequired(detail).into());
        }
        bail!("OAuth2 令牌服务报错：{detail}");
    }
    let access_token = parsed
        .access_token
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("OAuth2 响应缺少 access_token"))?;
    let refresh_token = parsed
        .refresh_token
        .filter(|s| !s.is_empty())
        .or_else(|| fallback_refresh.map(str::to_owned))
        .unwrap_or_default();
    let expires_in = parsed.expires_in.unwrap_or(3600).max(60);
    let expires_at = chrono::Utc::now().timestamp() + expires_in;
    Ok(OAuthToken {
        provider,
        access_token,
        refresh_token,
        expires_at,
    })
}

async fn post_form_json(url: &str, form_body: &str) -> Result<Vec<u8>> {
    tokio::time::timeout(TOKEN_TIMEOUT, post_form_once(url, form_body))
        .await
        .map_err(|_| anyhow!("请求 OAuth2 令牌端点超时"))?
}

async fn post_form_once(raw_url: &str, form_body: &str) -> Result<Vec<u8>> {
    let (https, rest) = if let Some(r) = raw_url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = raw_url.strip_prefix("http://") {
        (false, r)
    } else {
        bail!("OAuth2 令牌端点协议无效：{raw_url}");
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let default_port = if https { 443 } else { 80 };
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let Some((h, tail)) = inner.split_once(']') else {
            bail!("令牌端点 IPv6 主机格式无效：{authority}");
        };
        let p = if let Some(ps) = tail.strip_prefix(':') {
            ps.parse::<u16>().context("令牌端点端口无效")?
        } else {
            default_port
        };
        (h, p)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h, p.parse::<u16>().context("令牌端点端口无效")?)
    } else {
        (authority, default_port)
    };
    let host_for_header = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let host_header = if port == default_port {
        host_for_header
    } else {
        format!("{host_for_header}:{port}")
    };

    let proxy = detect_http_proxy(host, https);
    match (&proxy, https) {
        (Some(p), true) => {
            let mut tcp = TcpStream::connect((p.host.as_str(), p.port))
                .await
                .with_context(|| format!("无法连接 HTTP 代理 {}:{}", p.host, p.port))?;
            establish_connect_tunnel(&mut tcp, host, port, p, OAUTH_USER_AGENT)
                .await
                .context("通过 HTTP 代理连接 OAuth2 令牌端点失败")?;
            let sni = ServerName::try_from(host.to_owned())
                .map_err(|_| anyhow!("无效的令牌端点主机名：{host}"))?;
            let connector = tls_connector()?;
            let mut tls = connector
                .connect(sni, tcp)
                .await
                .context("OAuth2 令牌端点 TLS 握手失败")?;
            exchange_post(&mut tls, &host_header, path, None, form_body).await
        }
        (Some(p), false) => {
            let mut tcp = TcpStream::connect((p.host.as_str(), p.port))
                .await
                .with_context(|| format!("无法连接 HTTP 代理 {}:{}", p.host, p.port))?;
            exchange_post(
                &mut tcp,
                &host_header,
                raw_url,
                p.basic_auth.as_deref(),
                form_body,
            )
            .await
        }
        (None, true) => {
            let tcp = TcpStream::connect((host, port))
                .await
                .with_context(|| format!("无法连接 OAuth2 令牌端点 {host}:{port}"))?;
            let sni = ServerName::try_from(host.to_owned())
                .map_err(|_| anyhow!("无效的令牌端点主机名：{host}"))?;
            let connector = tls_connector()?;
            let mut tls = connector
                .connect(sni, tcp)
                .await
                .context("OAuth2 令牌端点 TLS 握手失败")?;
            exchange_post(&mut tls, &host_header, path, None, form_body).await
        }
        (None, false) => {
            let mut plain = TcpStream::connect((host, port))
                .await
                .with_context(|| format!("无法连接 OAuth2 令牌端点 {host}:{port}"))?;
            exchange_post(&mut plain, &host_header, path, None, form_body).await
        }
    }
}

async fn exchange_post<S>(
    stream: &mut S,
    host_header: &str,
    request_target: &str,
    proxy_auth: Option<&str>,
    form_body: &str,
) -> Result<Vec<u8>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // 使用 HTTP/1.1 默认长连接，按 Content-Length 或 Transfer-Encoding: chunked 精确读完正文即返回并由客户端关闭，
    // 避免服务端立即关连接时在某些 TLS 1.3 代理（如 XTLS-Vision）下混入外层 close_notify 触发 DecryptError，
    // 同时也避免不发 close_notify 的服务端导致 rustls 报 UnexpectedEof。
    let mut req = format!(
        "POST {request_target} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         User-Agent: {OAUTH_USER_AGENT}\r\n\
         Content-Type: application/x-www-form-urlencoded\r\n\
         Accept: application/json\r\n\
         Accept-Encoding: identity\r\n\
         Content-Length: {}\r\n",
        form_body.len()
    );
    if let Some(auth) = proxy_auth {
        req.push_str(&format!("Proxy-Authorization: Basic {auth}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(form_body);

    stream
        .write_all(req.as_bytes())
        .await
        .context("发送 OAuth2 令牌请求失败")?;
    stream.flush().await.context("刷新 OAuth2 令牌请求失败")?;

    let mut reader = BufReader::new(stream);
    let mut header_bytes = 0usize;
    let mut status_seen = false;
    let mut content_length: Option<usize> = None;
    let mut chunked = false;

    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .context("读取 OAuth2 令牌响应头失败")?;
        if n == 0 {
            bail!("OAuth2 令牌端点返回了不完整的 HTTP 响应");
        }
        header_bytes += n;
        if header_bytes > MAX_TOKEN_HEADER_BYTES {
            bail!("OAuth2 令牌响应头过大");
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if !status_seen {
            if !trimmed.starts_with("HTTP/") {
                bail!("OAuth2 令牌端点返回了无效的 HTTP 响应");
            }
            status_seen = true;
            continue;
        }
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse::<usize>().ok();
            } else if key.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    if chunked {
        let mut out = Vec::new();
        loop {
            let mut size_line = String::new();
            let n = reader
                .read_line(&mut size_line)
                .await
                .context("读取 OAuth2 chunk 长度失败")?;
            if n == 0 {
                bail!("OAuth2 chunked 响应截断");
            }
            let size_hex = size_line.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_hex, 16)
                .with_context(|| format!("OAuth2 chunk 长度无效：{size_hex}"))?;
            if size == 0 {
                // 跳过可能存在的 trailer 头直到空行即刻停止，绝不向底层多读连接关闭字节。
                loop {
                    let mut trailer = String::new();
                    let tn = reader
                        .read_line(&mut trailer)
                        .await
                        .context("读取 OAuth2 chunk 尾部失败")?;
                    if tn == 0 || trailer.trim_end_matches(['\r', '\n']).is_empty() {
                        break;
                    }
                }
                break;
            }
            if out.len().saturating_add(size) > MAX_TOKEN_BODY_BYTES {
                bail!("OAuth2 令牌响应过大");
            }
            let start = out.len();
            out.resize(start + size, 0);
            reader
                .read_exact(&mut out[start..])
                .await
                .context("读取 OAuth2 chunk 正文失败")?;
            let mut crlf = [0u8; 2];
            reader
                .read_exact(&mut crlf)
                .await
                .context("读取 OAuth2 chunk 结束符失败")?;
        }
        Ok(out)
    } else if let Some(len) = content_length {
        if len > MAX_TOKEN_BODY_BYTES {
            bail!("OAuth2 令牌响应过大");
        }
        let mut out = vec![0u8; len];
        reader
            .read_exact(&mut out)
            .await
            .context("读取 OAuth2 令牌响应体失败")?;
        Ok(out)
    } else {
        // 极少数未声明 Content-Length 也非 chunked 的端点，读至 EOF；若服务端未发 TLS close_notify，保留已收到的正文。
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if out.len().saturating_add(n) > MAX_TOKEN_BODY_BYTES {
                        bail!("OAuth2 令牌响应过大");
                    }
                    out.extend_from_slice(&buf[..n]);
                }
                Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof && !out.is_empty() => {
                    break;
                }
                Err(err) => return Err(err).context("读取 OAuth2 令牌响应体失败"),
            }
        }
        Ok(out)
    }
}

fn encode_form(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn parse_query(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(percent_decode(k), percent_decode(v));
        }
    }
    map
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    out.push(v);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn random_hex(bytes_len: usize) -> String {
    let mut bytes = vec![0u8; bytes_len];
    let rng = SystemRandom::new();
    let _ = rng.fill(&mut bytes);
    let mut out = String::with_capacity(bytes_len * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn pkce_and_xoauth2_encoding_follow_rfcs() {
        let (v, c) = generate_pkce();
        assert!(v.len() >= 43);
        let expected = URL_SAFE_NO_PAD.encode(digest(&SHA256, v.as_bytes()).as_ref());
        assert_eq!(c, expected);

        let sasl = xoauth2_sasl_b64("alice@gmail.com", "ya29.token");
        let decoded = STANDARD.decode(sasl).unwrap();
        assert_eq!(
            decoded,
            b"user=alice@gmail.com\x01auth=Bearer ya29.token\x01\x01"
        );
    }

    #[tokio::test]
    async fn full_loopback_pkce_authorize_and_refresh_flow() {
        // 模拟 OAuth2 令牌服务端（校验 PKCE code_verifier 与 refresh_token）。
        let token_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let token_port = token_listener.local_addr().unwrap().port();
        let seen_challenge = Arc::new(tokio::sync::Mutex::new(String::new()));
        let seen_challenge_srv = Arc::clone(&seen_challenge);

        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = token_listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = req.split_once("\r\n\r\n").map_or("", |(_, b)| b);
                let form = parse_query(body);
                let json = if form.get("grant_type").map(String::as_str)
                    == Some("authorization_code")
                {
                    let verifier = form.get("code_verifier").cloned().unwrap_or_default();
                    let computed =
                        URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()).as_ref());
                    let expected = seen_challenge_srv.lock().await.clone();
                    assert_eq!(computed, expected, "PKCE S256 校验失败");
                    r#"{"access_token":"tok-initial","refresh_token":"ref-1","expires_in":3600}"#
                } else {
                    assert_eq!(form.get("refresh_token").map(String::as_str), Some("ref-1"));
                    r#"{"access_token":"tok-refreshed","expires_in":3600}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let config = OAuthConfig {
            provider: OAuthProvider::Google,
            client_id: "demo-client-id".into(),
            client_secret: None,
            auth_url: "https://mock.oauth/authorize".into(),
            token_url: format!("http://127.0.0.1:{token_port}/token"),
            scope: "https://mail.google.com/".into(),
            extra_auth_params: vec![],
        };

        let seen_for_browser = Arc::clone(&seen_challenge);
        let (_cancel_tx, cancel_rx) = oneshot::channel();
        let token = authorize_loopback(
            &config,
            Some("alice@gmail.com"),
            move |url| {
                // 模拟用户在浏览器点同意后重定向回本地回环端口。
                let query = url.split_once('?').map_or("", |(_, q)| q);
                let params = parse_query(query);
                let redirect = params.get("redirect_uri").cloned().unwrap();
                let state = params.get("state").cloned().unwrap();
                let challenge = params.get("code_challenge").cloned().unwrap();
                tokio::spawn(async move {
                    *seen_for_browser.lock().await = challenge;
                    let host_port = redirect
                        .strip_prefix("http://")
                        .unwrap()
                        .split('/')
                        .next()
                        .unwrap()
                        .to_owned();
                    let mut s = TcpStream::connect(host_port).await.unwrap();
                    let req = format!(
                        "GET /callback?code=auth-code-99&state={state} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
                    );
                    s.write_all(req.as_bytes()).await.unwrap();
                    let mut resp = Vec::new();
                    let _ = s.read_to_end(&mut resp).await;
                    assert!(String::from_utf8_lossy(&resp).contains("200 OK"));
                });
                Ok(())
            },
            cancel_rx,
        )
        .await
        .unwrap();

        assert_eq!(token.access_token, "tok-initial");
        assert_eq!(token.refresh_token, "ref-1");

        let refreshed = refresh_access_token(&config, &token.refresh_token)
            .await
            .unwrap();
        assert_eq!(refreshed.access_token, "tok-refreshed");
        assert_eq!(refreshed.refresh_token, "ref-1");
    }

    #[tokio::test]
    async fn exchange_post_stops_at_chunked_end_without_waiting_or_reading_trailing_bytes() {
        // 模拟服务端使用 HTTP/1.1 keep-alive + Transfer-Encoding: chunked，
        // 并在 0\r\n\r\n 之后紧跟无关字节且不主动关闭连接：客户端必须在 0\r\n\r\n 处立即返回，
        // 不阻塞且不触碰后续字节（对应 Google token 端点与 XTLS-Vision 场景）。
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 1024];
            let n = sock.read(&mut req_buf).await.unwrap();
            let req = String::from_utf8_lossy(&req_buf[..n]);
            assert!(!req.to_ascii_lowercase().contains("connection: close"));
            let json = r#"{"access_token":"tok-chunk","refresh_token":"ref-c","expires_in":3600}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{json}\r\n0\r\n\r\n",
                json.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
            // 故意保持连接打开，验证不会等待 EOF。
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let mut tcp = TcpStream::connect(addr).await.unwrap();
        let body = tokio::time::timeout(
            Duration::from_secs(2),
            exchange_post(&mut tcp, "127.0.0.1", "/token", None, "grant_type=test"),
        )
        .await
        .expect("不应等待 keep-alive 连接关闭")
        .unwrap();
        let tok = parse_token_response(OAuthProvider::Google, body, None).unwrap();
        assert_eq!(tok.access_token, "tok-chunk");
        assert_eq!(tok.refresh_token, "ref-c");
        server.abort();
    }

    #[tokio::test]
    async fn exchange_post_stops_at_content_length_on_keep_alive() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await.unwrap();
            let json = r#"{"access_token":"tok-len","refresh_token":"ref-l","expires_in":3600}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{json}",
                json.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.flush().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let mut tcp = TcpStream::connect(addr).await.unwrap();
        let body = tokio::time::timeout(
            Duration::from_secs(2),
            exchange_post(&mut tcp, "127.0.0.1", "/token", None, "grant_type=test"),
        )
        .await
        .expect("Content-Length 读完后应立即返回")
        .unwrap();
        let tok = parse_token_response(OAuthProvider::Google, body, None).unwrap();
        assert_eq!(tok.access_token, "tok-len");
        assert_eq!(tok.refresh_token, "ref-l");
        server.abort();
    }

    /// 在日历里重新授权 Outlook 后，refresh_token 来自只申请了 Graph 的授权；邮件侧刷新必须显式带上
    /// IMAP / SMTP 范围，否则微软会按原授权返回 Graph 令牌，导致收发信失败。
    #[tokio::test]
    async fn microsoft_mail_refresh_requests_mail_scope_but_google_does_not() {
        for (provider, expects_scope) in [
            (OAuthProvider::Microsoft, true),
            (OAuthProvider::Google, false),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let json = r#"{"access_token":"tok-mail","expires_in":3600}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                parse_query(req.split_once("\r\n\r\n").map_or("", |(_, b)| b))
            });
            let mut cfg = OAuthConfig::for_provider(provider, "demo-client-id");
            cfg.token_url = format!("http://127.0.0.1:{port}/token");
            refresh_access_token(&cfg, "ref-1").await.unwrap();
            let form = server.await.unwrap();
            if expects_scope {
                let scope = form.get("scope").map(String::as_str).unwrap_or_default();
                assert!(scope.contains("IMAP.AccessAsUser.All"), "scope = {scope}");
                assert!(scope.contains("SMTP.Send"));
                assert!(scope.contains("offline_access"));
            } else {
                assert!(!form.contains_key("scope"));
            }
        }
    }
}
