//! `POST /v1/send`：经服务器发信（设计文档 6.4）。请求体上限见 `MAX_SEND_BODY_BYTES`。
//!
//! - 必须带 `Idempotency-Key` 请求头（可见 ASCII，不超过 200 个字符），缺少时返回 400；
//! - 按 (设备 id, 幂等键) 去重，请求哈希取「账户 + 信封 + 原文」的 SHA-256：
//!   之前已发出的直接返回当时的结果并置 `duplicate = true`，不会重发；
//!   同一个键还在处理中、或上次结果不明（见下）返回 409；同一个键配了不同的邮件返回 409；
//! - 用账户凭据（OAuth2 令牌快过期时先刷新）走 SMTP：`MAIL FROM` 用 `envelope_from`，
//!   `RCPT TO` 用 `recipients`（含密送）；原文里若有顶层 `Bcc` 头，投递前删掉，密送只出现在信封里；
//! - 投递前失败（连接、认证、收件人被拒等）：撤掉幂等占位，返回 502，客户端可以用同一个键重试；
//! - 正文结束标记已发出却没拿到确认：邮件**可能已经发出**，保留占位（同一个键再发返回 409），
//!   返回 502 并提示先去「已发送」确认，避免重复发送；
//! - 发出后与桌面端一致：在服务器本地「已发送」里记一份（含密送），排一条 `AppendSent`
//!   回写任务，由同步引擎按服务商规则（`provider_auto_saves_sent`）决定是否追加到 IMAP「已发送」；
//! - 「登记幂等键 → 投递 → 记结果 → 记已发送 → 回写」整个流程在独立任务里执行
//!   （[`AppState::spawn_detached`]），handler 只等它的结果：客户端中途断开、handler 被丢弃时
//!   流程照样做完，不会留下「处理中」的占位却没发信，也不会发出了却没记结果、没进「已发送」；
//! - 每台设备、全服务器同时进行的发信有上限（`limits`）：读请求体之前先占名额，占不到返回
//!   429 + `Retry-After`；名额跟着上面的独立任务走，发信流程做完才归还。

use std::borrow::Cow;
use std::collections::HashSet;

use axum::Json;
use axum::extract::{FromRequest, Request, State};
use axum::http::HeaderMap;
use mail_core::account_auth::{load_fresh_credential, smtp_auth};
use mail_core::mime;
use mail_core::model::Address;
use mail_core::relay::proto::{IDEMPOTENCY_KEY_HEADER, SendRequest, SendResponse};
use mail_core::smtp::{self, OutgoingAttachment, OutgoingMessage};
use mail_core::store::Store;
use ring::digest;

use super::{ApiError, ApiJson, ApiResult, AppState, Authed, SendScope};
use crate::db::IdempotencyState;

/// 幂等键的长度上限。
const MAX_KEY_LEN: usize = 200;
/// 一封邮件最多多少个收件人（含抄送、密送）。
const MAX_RECIPIENTS: usize = 500;

pub(super) async fn send(
    State(state): State<AppState>,
    auth: Authed<SendScope>,
    http_request: Request,
) -> ApiResult<Json<SendResponse>> {
    let key = idempotency_key(http_request.headers())?;
    // 先占发信名额再读请求体：请求体最大 64 MiB，同时读进内存的份数要有上限（见 `limits`）。
    let permit = state.limits.send.try_acquire(&auth.device.id)?;
    let ApiJson(request) = ApiJson::<SendRequest>::from_request(http_request, &state).await?;
    auth.require_account(request.account)?;
    if request.envelope_from.trim().is_empty() {
        return Err(ApiError::bad_request("缺少发件人地址（envelope_from）"));
    }
    if request.recipients.iter().all(|r| r.trim().is_empty()) {
        return Err(ApiError::bad_request("请至少填写一位收件人"));
    }
    if request.recipients.len() > MAX_RECIPIENTS {
        return Err(ApiError::bad_request(format!(
            "收件人不能超过 {MAX_RECIPIENTS} 位"
        )));
    }
    if request.raw.is_empty() {
        return Err(ApiError::bad_request("邮件内容为空"));
    }

    let work = send_task(state.clone(), auth.device.id, key, request);
    let task = state.spawn_detached(async move {
        // 名额跟着任务走：客户端中途断开，也要等发信流程做完才归还。
        let _permit = permit;
        work.await
    });
    task.await.map_err(ApiError::internal)?
}

/// 发信的完整流程（在独立任务里执行，见模块说明）。
async fn send_task(
    state: AppState,
    device_id: String,
    key: String,
    request: SendRequest,
) -> ApiResult<Json<SendResponse>> {
    let record_key = format!("send:{key}");
    let request_hash = request_hash(&request);
    let (device, k) = (device_id.clone(), record_key.clone());
    let begun = state
        .with_db(move |db| db.idempotency_begin(&device, &k, &request_hash, crate::now_unix()))
        .await?;
    match begun {
        IdempotencyState::New => {}
        IdempotencyState::Done(stored) => {
            let mut response: SendResponse =
                serde_json::from_str(&stored).map_err(ApiError::internal)?;
            response.duplicate = true;
            return Ok(Json(response));
        }
        IdempotencyState::InProgress { .. } => {
            return Err(ApiError::conflict(
                "这封邮件正在发送，或者上次发送结果不明（可能已经发出）。\
                 请稍后到「已发送」里确认，确实没有发出再重新发送",
            ));
        }
        IdempotencyState::Mismatch => {
            return Err(ApiError::conflict(
                "这个 Idempotency-Key 已用于另一封邮件，请换一个新的",
            ));
        }
    }

    match deliver(&state, &request).await {
        Ok(()) => {}
        Err(Delivery::Uncertain(message)) => {
            // 不撤占位：同一个键再发会得到 409，避免重复投递。
            log::warn!("账户 {} 发信结果不明：{message}", request.account);
            return Err(ApiError::upstream(message));
        }
        Err(Delivery::Failed(error)) => {
            let (device, k) = (device_id.clone(), record_key.clone());
            if let Err(err) = state
                .with_db(move |db| db.idempotency_abort(&device, &k))
                .await
            {
                log::warn!("撤销发信占位失败：{}", err.message());
            }
            return Err(error);
        }
    }

    let response = SendResponse {
        sent_at: crate::now_unix(),
        duplicate: false,
    };
    let stored = serde_json::to_string(&response).map_err(ApiError::internal)?;
    let (device, k) = (device_id, record_key);
    if let Err(err) = state
        .with_db(move |db| db.idempotency_finish(&device, &k, &stored))
        .await
    {
        // 邮件已经发出：记录失败只影响去重，不能让客户端以为没发出去。
        log::error!("记录发信结果失败：{}", err.message());
    }

    let account = request.account;
    let recorded = state
        .with_mail_blocking(move |store| record_sent(store, &request))
        .await;
    match recorded {
        Ok(()) => {
            state
                .hub
                .with_engine(|engine| engine.flush_pending_ops(account));
            state.hub.notify_changed();
        }
        Err(err) => log::error!("邮件已发出，但写入服务器「已发送」失败：{err:#}"),
    }
    Ok(Json(response))
}

enum Delivery {
    /// 没有投递出去，可以安全重试。
    Failed(ApiError),
    /// 可能已经投递，不要自动重发。
    Uncertain(String),
}

async fn deliver(state: &AppState, request: &SendRequest) -> Result<(), Delivery> {
    let id = request.account;
    let account = state
        .with_mail_blocking(move |store| store.account(id))
        .await
        .map_err(|err| Delivery::Failed(ApiError::from(err)))?
        .ok_or_else(|| Delivery::Failed(ApiError::not_found(format!("账户 {id} 不存在"))))?;
    let credential = load_fresh_credential(&state.paths.vault(), &account)
        .await
        .map_err(|err| {
            Delivery::Failed(ApiError::upstream(format!(
                "账户凭据不可用：{}",
                err.message()
            )))
        })?;
    let message = strip_bcc_header(&request.raw);
    let sent = smtp::send_raw_mail_with_auth(
        &account.smtp,
        &account.login,
        smtp_auth(&credential),
        &request.envelope_from,
        &request.recipients,
        &message,
        state.options.smtp_timeout,
    )
    .await;
    match sent {
        Ok(()) => {
            log::info!(
                "账户 {} 经服务器发信成功（{} 位收件人）",
                account.email,
                request.recipients.len()
            );
            Ok(())
        }
        Err(err) if smtp::is_delivery_uncertain(&err) => {
            Err(Delivery::Uncertain(format!("{err:#}")))
        }
        Err(err) => Err(Delivery::Failed(ApiError::upstream(format!(
            "发信失败：{err:#}"
        )))),
    }
}

/// 读出并检查 `Idempotency-Key`。
fn idempotency_key(headers: &HeaderMap) -> ApiResult<String> {
    let Some(value) = headers.get(IDEMPOTENCY_KEY_HEADER) else {
        return Err(ApiError::bad_request(format!(
            "缺少 {IDEMPOTENCY_KEY_HEADER} 请求头"
        )));
    };
    let key = value
        .to_str()
        .map_err(|_| {
            ApiError::bad_request(format!("{IDEMPOTENCY_KEY_HEADER} 只能是可见 ASCII 字符"))
        })?
        .trim();
    if key.is_empty() || key.len() > MAX_KEY_LEN || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(ApiError::bad_request(format!(
            "{IDEMPOTENCY_KEY_HEADER} 必须是 1～{MAX_KEY_LEN} 个可见 ASCII 字符"
        )));
    }
    Ok(key.to_owned())
}

/// 请求内容的哈希：账户、信封、原文，任何一处不同都算另一封邮件。
///
/// 逐段喂给 SHA-256，不再把最大 64 MiB 的原文复制一份拼起来再算；喂进去的字节序列与原先拼接的
/// 完全相同，升级前记下的幂等记录照样对得上。
fn request_hash(request: &SendRequest) -> [u8; 32] {
    let mut hasher = digest::Context::new(&digest::SHA256);
    hasher.update(request.account.to_string().as_bytes());
    hasher.update(&[0]);
    hasher.update(request.envelope_from.trim().as_bytes());
    hasher.update(&[0]);
    for recipient in &request.recipients {
        hasher.update(recipient.trim().as_bytes());
        hasher.update(&[0]);
    }
    hasher.update(&[0]);
    hasher.update(&request.raw);
    let mut out = [0u8; 32];
    out.copy_from_slice(hasher.finish().as_ref());
    out
}

/// 删掉原文头部的顶层 `Bcc` 字段（含折行）；没有时原样返回。
fn strip_bcc_header(raw: &[u8]) -> Cow<'_, [u8]> {
    let header_end = header_end(raw);
    let (header, body) = raw.split_at(header_end);
    let mut out = Vec::with_capacity(raw.len());
    let mut skipping = false;
    let mut removed = false;
    for line in header.split_inclusive(|&b| b == b'\n') {
        let folded = line.first().is_some_and(|b| *b == b' ' || *b == b'\t');
        if !folded {
            skipping = is_field(line, b"bcc");
            removed |= skipping;
        }
        if !skipping {
            out.extend_from_slice(line);
        }
    }
    if !removed {
        return Cow::Borrowed(raw);
    }
    out.extend_from_slice(body);
    Cow::Owned(out)
}

/// 头部结束的位置（空行之前，含最后一个头字段的换行）；没有空行时整封都是头部。
fn header_end(raw: &[u8]) -> usize {
    let crlf = raw.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 2);
    let lf = raw.windows(2).position(|w| w == b"\n\n").map(|p| p + 1);
    match (crlf, lf) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => raw.len(),
    }
}

/// 这一行是不是名为 `name` 的头字段（不区分大小写，允许冒号前有空白）。
fn is_field(line: &[u8], name: &[u8]) -> bool {
    line.len() > name.len()
        && line[..name.len()].eq_ignore_ascii_case(name)
        && line[name.len()..]
            .iter()
            .find(|b| !matches!(b, b' ' | b'\t'))
            == Some(&b':')
}

/// 发出后：在服务器本地「已发送」里记一份（与桌面端 `finish_sent_mail` 一致），
/// 再排一条 `AppendSent` 回写任务（会阻塞）。
fn record_sent(store: &mut Store, request: &SendRequest) -> anyhow::Result<()> {
    let account = request.account;
    let smtp_copy = strip_bcc_header(&request.raw);
    let (headers, body, attachments, _preview) = mime::parse_message_full(&request.raw);
    let message_id = headers.message_id.clone();
    let outgoing = outgoing_from_parsed(request, headers, body, attachments);
    // 没有 Message-ID 的原文无法与之后同步回来的服务器副本对上，只排回写，不记本地占位。
    let local_id = match message_id.as_deref() {
        Some(message_id) => match store.record_sent_message(account, &outgoing, message_id) {
            Ok(id) => Some(id),
            Err(err) => {
                log::warn!("写入服务器本地「已发送」失败：{err:#}");
                None
            }
        },
        None => None,
    };
    store.queue_append_sent(account, local_id, message_id.as_deref(), &smtp_copy)?;
    Ok(())
}

/// 由解析出的原文还原写信内容；密送 = 信封收件人里不在 To / Cc 中的，加上原文 `Bcc` 头里的。
fn outgoing_from_parsed(
    request: &SendRequest,
    headers: mime::ParsedHeaders,
    body: mail_core::model::MessageBody,
    attachments: Vec<mail_core::model::AttachmentData>,
) -> OutgoingMessage {
    let visible: HashSet<String> = headers
        .to
        .iter()
        .chain(&headers.cc)
        .map(|a| a.email.trim().to_ascii_lowercase())
        .collect();
    let mut seen = HashSet::new();
    let bcc: Vec<Address> = headers
        .bcc
        .iter()
        .map(|a| a.email.trim().to_owned())
        .chain(request.recipients.iter().map(|r| r.trim().to_owned()))
        .filter(|email| !email.is_empty())
        .filter(|email| !visible.contains(&email.to_ascii_lowercase()))
        .filter(|email| seen.insert(email.to_ascii_lowercase()))
        .map(|email| Address::new("", &email))
        .collect();
    OutgoingMessage {
        from: headers
            .from
            .unwrap_or_else(|| Address::new("", request.envelope_from.trim())),
        to: headers.to,
        cc: headers.cc,
        bcc,
        subject: headers.subject,
        body_text: body.text.unwrap_or_default(),
        body_html: body.html,
        in_reply_to: headers.in_reply_to,
        references: headers.references,
        attachments: attachments
            .into_iter()
            .map(|a| OutgoingAttachment {
                content_id: a.content_id.filter(|_| a.inline),
                filename: a.filename,
                mime_type: a.mime_type,
                data: a.data,
            })
            .collect(),
        calendar_part: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_top_level_bcc_with_folding_only() {
        let raw = b"From: a@x.com\r\nBcc: s1@x.com,\r\n  s2@x.com\r\nTo: b@x.com\r\nSubject: hi\r\n\r\nBcc: not a header\r\n";
        let stripped = strip_bcc_header(raw);
        let text = String::from_utf8_lossy(&stripped);
        assert_eq!(
            text,
            "From: a@x.com\r\nTo: b@x.com\r\nSubject: hi\r\n\r\nBcc: not a header\r\n"
        );

        let plain = b"From: a@x.com\r\nSubject: hi\r\n\r\nbody";
        assert!(matches!(strip_bcc_header(plain), Cow::Borrowed(_)));
        assert!(is_field(b"BCC : x\r\n", b"bcc"));
        assert!(!is_field(b"Bcc-Note: x\r\n", b"bcc"));
    }

    /// 回归（低危 8）：请求哈希改为逐段计算后，结果与原先「拼成一整块再算」完全一致，
    /// 升级前记下的幂等记录照样对得上；任何一处不同都得到不同的哈希。
    #[test]
    fn streamed_request_hash_matches_concatenated_layout() {
        fn concatenated(request: &SendRequest) -> [u8; 32] {
            let mut data = Vec::new();
            data.extend_from_slice(request.account.to_string().as_bytes());
            data.push(0);
            data.extend_from_slice(request.envelope_from.trim().as_bytes());
            data.push(0);
            for recipient in &request.recipients {
                data.extend_from_slice(recipient.trim().as_bytes());
                data.push(0);
            }
            data.push(0);
            data.extend_from_slice(&request.raw);
            crate::secret::sha256(&data)
        }

        let request = SendRequest {
            account: 42,
            envelope_from: " me@x.com ".into(),
            recipients: vec!["a@x.com".into(), " b@x.com".into()],
            raw: b"Subject: hi\r\n\r\nbody\r\n".repeat(1000),
        };
        assert_eq!(request_hash(&request), concatenated(&request));

        let mut other = request.clone();
        other.recipients.push("c@x.com".into());
        assert_ne!(request_hash(&other), request_hash(&request));
        let mut other = request.clone();
        other.raw.push(b'!');
        assert_ne!(request_hash(&other), request_hash(&request));
        let mut other = request;
        other.account = 43;
        assert_eq!(request_hash(&other), concatenated(&other));
    }

    #[test]
    fn idempotency_key_must_be_visible_ascii() {
        let mut headers = HeaderMap::new();
        assert!(idempotency_key(&headers).is_err());
        headers.insert(IDEMPOTENCY_KEY_HEADER, "  key-1 ".parse().unwrap());
        assert_eq!(idempotency_key(&headers).unwrap(), "key-1");
        headers.insert(IDEMPOTENCY_KEY_HEADER, "a b".parse().unwrap());
        assert!(idempotency_key(&headers).is_err());
        headers.insert(IDEMPOTENCY_KEY_HEADER, "x".repeat(201).parse().unwrap());
        assert!(idempotency_key(&headers).is_err());
    }

    #[test]
    fn outgoing_keeps_bcc_only_from_envelope_extras() {
        let raw = b"From: Me <me@x.com>\r\nTo: a@x.com\r\nCc: B <b@x.com>\r\nSubject: =?UTF-8?B?5L2g5aW9?=\r\nMessage-ID: <m1@x.com>\r\n\r\nhello\r\n";
        let request = SendRequest {
            account: 1,
            envelope_from: "me@x.com".into(),
            recipients: vec![
                "a@x.com".into(),
                "B@x.com".into(),
                "secret@x.com".into(),
                "secret@x.com".into(),
            ],
            raw: raw.to_vec(),
        };
        let (headers, body, attachments, _) = mime::parse_message_full(raw);
        assert_eq!(headers.message_id.as_deref(), Some("m1@x.com"));
        let outgoing = outgoing_from_parsed(&request, headers, body, attachments);
        assert_eq!(outgoing.subject, "你好");
        assert_eq!(outgoing.from.email, "me@x.com");
        assert_eq!(outgoing.bcc.len(), 1);
        assert_eq!(outgoing.bcc[0].email, "secret@x.com");
        assert!(outgoing.body_text.contains("hello"));
    }
}
