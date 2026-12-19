//! `POST /v1/messages/raw`：下载原始邮件（RFC822）。
//!
//! - 先核对定位：文件夹不存在、服务器上已没有这封邮件返回 404；UIDVALIDITY 与服务器当前值
//!   不一致返回 409 `uidvalidity_changed`；
//! - `Store` 不存原文，所以服务器有自己的磁盘缓存（见 `raw_cache`）：命中直接返回，
//!   未命中经每账户一条的 IMAP 连接（见 `imap_pool`）`BODY.PEEK[]` 拉取后写入缓存；
//! - 响应体是原始邮件，`Content-Type: message/rfc822`；客户端声明 `Accept-Encoding: gzip`
//!   且邮件不太小时 gzip 压缩（`Content-Encoding: gzip`）。

use axum::body::Body;
use axum::extract::State;
use axum::http::header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_TYPE, VARY};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use mail_core::model::Account;
use mail_core::relay::proto::{RFC822_CONTENT_TYPE, RawMessageRequest};

use super::{ApiError, ApiJson, ApiResult, AppState, Authed, ReadScope};
use crate::imap_pool::FetchError;
use crate::raw_cache::RawKey;

/// 小于这个大小的邮件不压缩。
const GZIP_MIN_BYTES: usize = 1024;

enum Lookup {
    Found(Box<Account>),
    NoAccount,
    NoFolder,
    UidValidity(Option<u32>),
    NoMessage,
}

pub(super) async fn raw(
    State(state): State<AppState>,
    auth: Authed<ReadScope>,
    headers: HeaderMap,
    ApiJson(request): ApiJson<RawMessageRequest>,
) -> ApiResult<Response> {
    let locator = request.message;
    auth.require_account(locator.account)?;

    let wanted = locator.clone();
    let lookup = state
        .with_mail(move |store| {
            let Some(account) = store.account(wanted.account)? else {
                return Ok(Lookup::NoAccount);
            };
            let Some(folder) = store.folder_by_path(wanted.account, &wanted.folder)? else {
                return Ok(Lookup::NoFolder);
            };
            let current = store
                .folder_sync_state(folder.id)?
                .and_then(|s| s.uidvalidity);
            if current != Some(wanted.uidvalidity) {
                return Ok(Lookup::UidValidity(current));
            }
            if store
                .message_by_location(wanted.account, &wanted.folder, wanted.uid)?
                .is_none()
            {
                return Ok(Lookup::NoMessage);
            }
            Ok(Lookup::Found(Box::new(account)))
        })
        .await?;
    let account = match lookup {
        Lookup::Found(account) => account,
        Lookup::NoAccount => {
            return Err(ApiError::not_found(format!(
                "账户 {} 不存在",
                locator.account
            )));
        }
        Lookup::NoFolder => {
            return Err(ApiError::not_found(format!(
                "文件夹「{}」不存在",
                locator.folder
            )));
        }
        Lookup::UidValidity(current) => {
            return Err(uidvalidity_changed(&locator.folder, current));
        }
        Lookup::NoMessage => {
            return Err(ApiError::not_found(
                "服务器上已找不到这封邮件（可能已被删除或移走）",
            ));
        }
    };

    let key = RawKey {
        account: locator.account,
        folder: locator.folder.clone(),
        uidvalidity: locator.uidvalidity,
        uid: locator.uid,
    };
    let raw = match state.raw_cache_get(&key).await {
        Some(raw) => raw,
        None => {
            let raw = state
                .imap
                .fetch_raw(&account, &locator.folder, locator.uidvalidity, locator.uid)
                .await
                .map_err(|err| fetch_error(&locator.folder, err))?;
            state.raw_cache_put(key, raw.clone()).await;
            raw
        }
    };
    rfc822_response(raw, accepts_gzip(&headers)).await
}

fn uidvalidity_changed(folder: &str, current: Option<u32>) -> ApiError {
    match current {
        Some(current) => ApiError::uidvalidity_changed(format!(
            "文件夹「{folder}」的 UIDVALIDITY 已变为 {current}，请重新同步该文件夹"
        )),
        None => ApiError::uidvalidity_changed(format!(
            "服务器还没有同步过文件夹「{folder}」，请重新同步该文件夹"
        )),
    }
}

fn fetch_error(folder: &str, err: FetchError) -> ApiError {
    match err {
        FetchError::UidValidityChanged { current } => uidvalidity_changed(folder, current),
        FetchError::NotFound => ApiError::not_found(err.to_string()),
        FetchError::Credential(message) => ApiError::upstream(format!("账户凭据不可用：{message}")),
        FetchError::Upstream(message) => ApiError::upstream(message),
    }
}

/// 客户端是否接受 gzip（`Accept-Encoding` 里有 gzip 且 q 不为 0）。
pub(super) fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers
        .get_all(ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|item| {
            let mut parts = item.split(';').map(str::trim);
            let coding = parts.next().unwrap_or_default();
            if !coding.eq_ignore_ascii_case("gzip") {
                return false;
            }
            parts
                .filter_map(|param| param.strip_prefix("q="))
                .all(|q| q.parse::<f32>().map_or(true, |q| q > 0.0))
        })
}

async fn rfc822_response(raw: Vec<u8>, gzip: bool) -> ApiResult<Response> {
    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, RFC822_CONTENT_TYPE)
        .header(VARY, "Accept-Encoding");
    let response = if gzip && raw.len() >= GZIP_MIN_BYTES {
        let compressed = tokio::task::spawn_blocking(move || gzip_bytes(&raw))
            .await
            .map_err(ApiError::internal)?
            .map_err(ApiError::internal)?;
        builder
            .header(CONTENT_ENCODING, "gzip")
            .body(Body::from(compressed))
    } else {
        builder.body(Body::from(raw))
    };
    response.map_err(ApiError::internal)
}

fn gzip_bytes(raw: &[u8]) -> std::io::Result<Vec<u8>> {
    use std::io::Write;

    let mut encoder = flate2::write::GzEncoder::new(
        Vec::with_capacity(raw.len() / 2),
        flate2::Compression::fast(),
    );
    encoder.write_all(raw)?;
    encoder.finish()
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    #[test]
    fn gzip_negotiation() {
        let mut headers = HeaderMap::new();
        assert!(!accepts_gzip(&headers));
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        assert!(!accepts_gzip(&headers));
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("br, GZip;q=0.5"));
        assert!(accepts_gzip(&headers));
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("gzip;q=0"));
        assert!(!accepts_gzip(&headers));
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("deflate, gzip"));
        assert!(accepts_gzip(&headers));
    }

    #[test]
    fn gzip_roundtrip() {
        use std::io::Read;

        let raw = b"Subject: test\r\n\r\n".repeat(200);
        let compressed = gzip_bytes(&raw).unwrap();
        assert!(compressed.len() < raw.len());
        let mut decoded = Vec::new();
        flate2::read::GzDecoder::new(&compressed[..])
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, raw);
    }
}
