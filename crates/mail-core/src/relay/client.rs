//! 邮件中转服务（mail-server）的类型化客户端：在 [`RelayTransport`] 之上为 v1 的每个接口封装一个方法。
//!
//! - 请求与响应结构都来自 [`proto`]，路径来自 [`proto::endpoint`]；
//! - 各接口按用途设定超时：变更流是长轮询，按 `wait + 15` 秒；下载原文、发信按体积放宽；
//!   回填和搜索可能要服务器现场连 IMAP，也给得宽一些；
//! - 错误统一是 [`RelayError`]，调用方用 [`RelayError::is_retryable`] 区分「退避重试」与「停下等用户处理」，
//!   需要按服务器错误码分支时用 [`error_code_of`]。

use std::time::Duration;

use serde::de::IgnoredAny;

use crate::model::{AccountId, MailServer};
use crate::relay::proto::{
    AccountBundle, AccountImportResponse, AccountList, ChangeBatch, ChangesQuery, DeviceList,
    IDEMPOTENCY_KEY_HEADER, Info, MessageLocator, OlderRequest, OlderResponse, OpsRequest,
    OpsResponse, PairRequest, PairResponse, RawMessageRequest, SearchRequest, SearchResponse,
    SendRequest, SendResponse, endpoint,
};
use crate::relay::transport::{RelayError, RelayTransport};
use crate::tls::CertPin;

/// 普通 JSON 接口（服务器信息、账户列表、批量写操作、设备管理）的超时。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);
/// 配对的超时。
pub const PAIR_TIMEOUT: Duration = Duration::from_secs(30);
/// 回填、搜索的超时：服务器本地不够时要现场连 IMAP。
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(90);
/// 长轮询在 `wait` 之外多等的时间，留给反向代理和网络抖动。
pub const CHANGES_GRACE: Duration = Duration::from_secs(15);
/// 下载原始邮件的超时。
pub const RAW_TIMEOUT: Duration = Duration::from_secs(180);
/// 原始邮件的大小上限（Gmail 单封上限编码后约 35 MB，留足余量）。
pub const MAX_RAW_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
/// 图片代理的超时。
pub const IMAGE_TIMEOUT: Duration = Duration::from_secs(30);
/// 经图片代理下载的单张图片大小上限。
pub const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
/// 发信的基础超时；邮件越大追加得越多，见 [`send_timeout`]。
pub const SEND_BASE_TIMEOUT: Duration = Duration::from_secs(120);
/// 导入账户等管理接口的超时。
pub const ADMIN_TIMEOUT: Duration = Duration::from_secs(60);

/// 一台邮件服务器的类型化客户端。克隆开销很小，可以在任务间按需克隆。
#[derive(Clone, Debug)]
pub struct RelayClient {
    transport: RelayTransport,
}

impl RelayClient {
    /// 用现成的传输层创建客户端（测试里可以先设置 `bypass_proxy`）。
    pub fn new(transport: RelayTransport) -> RelayClient {
        RelayClient { transport }
    }

    /// 按本地记录的服务器（地址、证书指纹）和设备令牌创建客户端。
    pub fn for_server(
        server: &MailServer,
        token: impl Into<String>,
    ) -> Result<RelayClient, RelayError> {
        let pin = server_pin(server)?;
        let transport = RelayTransport::new(&server.base_url, pin, Some(token.into()))?;
        Ok(RelayClient::new(transport))
    }

    /// 底层传输层。
    pub fn transport(&self) -> &RelayTransport {
        &self.transport
    }

    /// `POST /v1/pair`：用一次性配对码换设备令牌。唯一不带令牌的接口，所以是静态方法。
    pub async fn pair(
        base_url: &str,
        pin: Option<CertPin>,
        request: &PairRequest,
    ) -> Result<PairResponse, RelayError> {
        RelayTransport::new(base_url, pin, None)?
            .post_json(endpoint::PAIR, request, PAIR_TIMEOUT)
            .await
    }

    /// `GET /v1/info`：服务器名称、版本、epoch 与本设备的权限。
    pub async fn info(&self) -> Result<Info, RelayError> {
        self.transport
            .get_json(endpoint::INFO, &[], DEFAULT_TIMEOUT)
            .await
    }

    /// `GET /v1/accounts`：本设备可见的账户。
    pub async fn accounts(&self) -> Result<AccountList, RelayError> {
        self.transport
            .get_json(endpoint::ACCOUNTS, &[], DEFAULT_TIMEOUT)
            .await
    }

    /// `GET /v1/changes`：变更流（长轮询）。超时按 `wait + 15` 秒。
    pub async fn changes(&self, query: ChangesQuery) -> Result<ChangeBatch, RelayError> {
        let wait = query.effective_wait();
        let since = query.since.to_string();
        let wait_text = wait.to_string();
        let limit = query.effective_limit().to_string();
        self.transport
            .get_json(
                endpoint::CHANGES,
                &[("since", &since), ("wait", &wait_text), ("limit", &limit)],
                changes_timeout(wait),
            )
            .await
    }

    /// `POST /v1/messages/raw`：下载原始 RFC822。
    pub async fn raw(&self, message: &MessageLocator) -> Result<Vec<u8>, RelayError> {
        let request = RawMessageRequest {
            message: message.clone(),
        };
        self.transport
            .post_json_for_bytes(
                endpoint::MESSAGES_RAW,
                &request,
                RAW_TIMEOUT,
                MAX_RAW_MESSAGE_BYTES,
            )
            .await
    }

    /// `POST /v1/folders/older`：回填更早的信头；不带 `before_uid` 时取最新一页。
    pub async fn older(&self, request: &OlderRequest) -> Result<OlderResponse, RelayError> {
        self.transport
            .post_json(endpoint::FOLDERS_OLDER, request, FETCH_TIMEOUT)
            .await
    }

    /// `POST /v1/search`：服务器端搜索。
    pub async fn search(&self, request: &SearchRequest) -> Result<SearchResponse, RelayError> {
        self.transport
            .post_json(endpoint::SEARCH, request, FETCH_TIMEOUT)
            .await
    }

    /// `POST /v1/ops`：批量写操作，每条带幂等的 `op_id`。
    pub async fn ops(&self, request: &OpsRequest) -> Result<OpsResponse, RelayError> {
        self.transport
            .post_json(endpoint::OPS, request, DEFAULT_TIMEOUT)
            .await
    }

    /// `POST /v1/send`：发信，带 `Idempotency-Key`；网络失败重试时必须带同一个键。
    pub async fn send(
        &self,
        request: &SendRequest,
        idempotency_key: &str,
    ) -> Result<SendResponse, RelayError> {
        self.transport
            .request_json(
                "POST",
                endpoint::SEND,
                &[],
                &[(IDEMPOTENCY_KEY_HEADER, idempotency_key)],
                Some(request),
                send_timeout(request.raw.len()),
            )
            .await
    }

    /// `GET /v1/proxy/image?url=…`：经服务器代理下载远程图片。
    pub async fn image(&self, url: &str) -> Result<Vec<u8>, RelayError> {
        self.transport
            .get_bytes(
                endpoint::PROXY_IMAGE,
                &[("url", url)],
                IMAGE_TIMEOUT,
                MAX_IMAGE_BYTES,
            )
            .await
    }

    /// `POST /v1/admin/accounts`：导入账户（配置 + 凭据），需要 admin 权限。
    pub async fn admin_import_accounts(
        &self,
        bundle: &AccountBundle,
    ) -> Result<AccountImportResponse, RelayError> {
        self.transport
            .post_json(endpoint::ADMIN_ACCOUNTS, bundle, ADMIN_TIMEOUT)
            .await
    }

    /// `DELETE /v1/admin/accounts/{id}`：移除服务器上的账户，需要 admin 权限。
    pub async fn admin_remove_account(
        &self,
        remote_account_id: AccountId,
    ) -> Result<(), RelayError> {
        self.transport
            .request_json::<(), IgnoredAny>(
                "DELETE",
                &endpoint::admin_account(remote_account_id),
                &[],
                &[],
                None,
                ADMIN_TIMEOUT,
            )
            .await
            .map(|_| ())
    }

    /// `GET /v1/admin/devices`：已配对的设备列表，需要 admin 权限。
    pub async fn admin_devices(&self) -> Result<DeviceList, RelayError> {
        self.transport
            .get_json(endpoint::ADMIN_DEVICES, &[], DEFAULT_TIMEOUT)
            .await
    }

    /// `DELETE /v1/admin/devices/{id}`：吊销一台设备，需要 admin 权限。
    pub async fn admin_revoke_device(&self, device_id: &str) -> Result<(), RelayError> {
        if device_id.is_empty() || !device_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(RelayError::Invalid(format!(
                "设备 id 格式无效：{device_id}"
            )));
        }
        self.transport
            .request_json::<(), IgnoredAny>(
                "DELETE",
                &endpoint::admin_device(device_id),
                &[],
                &[],
                None,
                DEFAULT_TIMEOUT,
            )
            .await
            .map(|_| ())
    }
}

/// 解析本地记录的服务器证书指纹；没有记录时按公共 CA 校验。
pub fn server_pin(server: &MailServer) -> Result<Option<CertPin>, RelayError> {
    match server.tls_pin.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(text) => CertPin::parse(text)
            .map(Some)
            .map_err(|e| RelayError::Invalid(format!("本地记录的服务器{e}，请重新配对"))),
    }
}

/// 长轮询的超时：服务器最多挂住 `wait` 秒，再加 [`CHANGES_GRACE`]。
pub fn changes_timeout(wait_secs: u32) -> Duration {
    Duration::from_secs(u64::from(wait_secs)) + CHANGES_GRACE
}

/// 发信的超时：[`SEND_BASE_TIMEOUT`] 加上按 32 KiB/s 估算的上传时间。
pub fn send_timeout(raw_len: usize) -> Duration {
    SEND_BASE_TIMEOUT + Duration::from_secs((raw_len / (32 * 1024)) as u64)
}

/// 服务器错误体里的错误码（见 [`proto::error_code`](crate::relay::proto::error_code)）；
/// 不是 [`RelayError::Server`] 时为 `None`。
pub fn error_code_of(err: &RelayError) -> Option<&str> {
    match err {
        RelayError::Server { code, .. } if !code.is_empty() => Some(code.as_str()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(pin: Option<&str>) -> MailServer {
        MailServer {
            id: 1,
            name: "测试".into(),
            base_url: "https://relay.example.com".into(),
            tls_pin: pin.map(str::to_owned),
            device_id: "d1".into(),
            server_epoch: "e".into(),
            change_cursor: 0,
            sort_order: 0,
            created_at: 0,
        }
    }

    #[test]
    fn timeouts_follow_wait_and_size() {
        assert_eq!(changes_timeout(55), Duration::from_secs(70));
        assert_eq!(changes_timeout(0), CHANGES_GRACE);
        assert_eq!(send_timeout(0), SEND_BASE_TIMEOUT);
        assert_eq!(
            send_timeout(10 * 1024 * 1024),
            SEND_BASE_TIMEOUT + Duration::from_secs(320)
        );
    }

    #[test]
    fn server_pin_parses_or_reports_invalid() {
        assert_eq!(server_pin(&server(None)).unwrap(), None);
        assert_eq!(server_pin(&server(Some("  "))).unwrap(), None);
        let hex = "ab".repeat(32);
        let pin = server_pin(&server(Some(&format!("sha256:{hex}")))).unwrap();
        assert_eq!(pin, Some(CertPin::from_sha256([0xAB; 32])));
        let err = server_pin(&server(Some("sha256:xyz"))).unwrap_err();
        assert!(
            matches!(err, RelayError::Invalid(ref m) if m.contains("重新配对")),
            "{err:?}"
        );
        assert!(RelayClient::for_server(&server(Some("bad")), "tok").is_err());
        assert!(RelayClient::for_server(&server(None), "tok").is_ok());
    }

    #[test]
    fn error_code_only_for_server_errors() {
        let err = RelayError::Server {
            status: 409,
            code: "uidvalidity_changed".into(),
            message: "x".into(),
        };
        assert_eq!(error_code_of(&err), Some("uidvalidity_changed"));
        assert_eq!(error_code_of(&RelayError::Unauthorized), None);
        let empty = RelayError::Server {
            status: 502,
            code: String::new(),
            message: "x".into(),
        };
        assert_eq!(error_code_of(&empty), None);
    }
}
