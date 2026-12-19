//! 统一错误与请求解析：所有错误都以 `ErrorBody`（`{"error": {"code", "message"}}`）返回。
//!
//! axum 自带的 `Json` / `Query` / `Path` 解析失败时返回纯文本；handler 里改用这里的
//! [`ApiJson`]、[`ApiQuery`]、[`ApiPath`]，解析失败也是统一的错误 JSON。

use std::fmt;
use std::time::Duration;

use axum::Json;
use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request};
use axum::http::header::RETRY_AFTER;
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use mail_core::relay::proto::{ErrorBody, error_code};
use serde::de::DeserializeOwned;

pub type ApiResult<T> = Result<T, ApiError>;

/// 接口错误：HTTP 状态码 + 错误码 + 中文说明。
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    retry_after: Option<u64>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> ApiError {
        ApiError {
            status,
            code,
            message: message.into(),
            retry_after: None,
        }
    }

    pub fn bad_request(message: impl Into<String>) -> ApiError {
        ApiError::new(StatusCode::BAD_REQUEST, error_code::BAD_REQUEST, message)
    }

    /// 401：令牌缺失、无效或已吊销。客户端据此提示重新配对。
    pub fn unauthorized(message: impl Into<String>) -> ApiError {
        ApiError::new(StatusCode::UNAUTHORIZED, error_code::UNAUTHORIZED, message)
    }

    pub fn invalid_pairing_code() -> ApiError {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            error_code::INVALID_PAIRING_CODE,
            "配对码无效、已使用或已过期，请在服务器上重新执行 mail-server pair",
        )
    }

    pub fn forbidden(message: impl Into<String>) -> ApiError {
        ApiError::new(StatusCode::FORBIDDEN, error_code::FORBIDDEN, message)
    }

    pub fn not_found(message: impl Into<String>) -> ApiError {
        ApiError::new(StatusCode::NOT_FOUND, error_code::NOT_FOUND, message)
    }

    pub fn conflict(message: impl Into<String>) -> ApiError {
        ApiError::new(StatusCode::CONFLICT, error_code::CONFLICT, message)
    }

    pub fn uidvalidity_changed(message: impl Into<String>) -> ApiError {
        ApiError::new(
            StatusCode::CONFLICT,
            error_code::UIDVALIDITY_CHANGED,
            message,
        )
    }

    /// 502：服务器连邮箱服务商失败。
    pub fn upstream(message: impl Into<String>) -> ApiError {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            error_code::UPSTREAM_FAILED,
            message,
        )
    }

    /// 501：接口还没实现。`what` 是接口的中文名，如「变更流」。
    pub fn not_implemented(what: &str) -> ApiError {
        ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            error_code::NOT_IMPLEMENTED,
            format!("{what}接口尚未实现"),
        )
    }

    /// 429：失败次数过多，带 `Retry-After`。
    pub fn rate_limited(retry_after: Duration) -> ApiError {
        let secs = retry_after.as_secs().max(1);
        ApiError {
            retry_after: Some(secs),
            ..ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                error_code::RATE_LIMITED,
                format!("失败次数过多，请 {secs} 秒后再试"),
            )
        }
    }

    /// 429：同时进行的请求太多（并发上限），带 `Retry-After`。错误码与失败限流相同，
    /// 客户端照样按 `Retry-After` 等一会儿再试。
    pub fn busy(message: impl Into<String>, retry_after: Duration) -> ApiError {
        let secs = retry_after.as_secs().max(1);
        ApiError {
            retry_after: Some(secs),
            ..ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                error_code::RATE_LIMITED,
                format!("{}，请 {secs} 秒后再试", message.into()),
            )
        }
    }

    /// 500：内部错误。详情只写日志，不回给客户端。
    pub fn internal(err: impl fmt::Display) -> ApiError {
        log::error!("内部错误：{err:#}");
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            error_code::INTERNAL,
            "服务器内部错误",
        )
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn code(&self) -> &'static str {
        self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    /// 请求解析失败（axum 的各类 rejection）。
    fn rejected(status: StatusCode, detail: String) -> ApiError {
        let code = if status == StatusCode::PAYLOAD_TOO_LARGE {
            error_code::PAYLOAD_TOO_LARGE
        } else {
            error_code::BAD_REQUEST
        };
        ApiError::new(status, code, format!("请求格式不对：{detail}"))
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> ApiError {
        ApiError::internal(err)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response =
            (self.status, Json(ErrorBody::new(self.code, self.message))).into_response();
        if let Some(secs) = self.retry_after {
            response
                .headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from(secs));
        }
        response
    }
}

/// JSON 请求体，解析失败返回统一错误。
pub struct ApiJson<T>(pub T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(ApiJson(value)),
            Err(rejection) => Err(ApiError::rejected(
                rejection.status(),
                rejection.body_text(),
            )),
        }
    }
}

/// 查询参数，解析失败返回统一错误。
pub struct ApiQuery<T>(pub T);

impl<S, T> FromRequestParts<S> for ApiQuery<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(value)) => Ok(ApiQuery(value)),
            Err(rejection) => Err(ApiError::rejected(
                rejection.status(),
                rejection.body_text(),
            )),
        }
    }
}

/// 路径参数，解析失败返回统一错误。
pub struct ApiPath<T>(pub T);

impl<S, T> FromRequestParts<S> for ApiPath<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Send,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match Path::<T>::from_request_parts(parts, state).await {
            Ok(Path(value)) => Ok(ApiPath(value)),
            Err(rejection) => Err(ApiError::rejected(
                rejection.status(),
                rejection.body_text(),
            )),
        }
    }
}
