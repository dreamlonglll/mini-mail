//! 路由测试：用 tower 的 `oneshot` 直接调用路由，不开端口。
//!
//! 来源 IP 通过在请求里放 `ConnectInfo<PeerAddr>` 模拟。

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, RETRY_AFTER};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use mail_core::model::{AccountId, AuthMethod, Folder, FolderRole};
use mail_core::relay::proto::{
    API_VERSION, AccountList, ChangeBatch, DeviceList, IDEMPOTENCY_KEY_HEADER, Info,
    MAX_OPS_PER_REQUEST, OpStatus, OpsResponse, PairResponse, Scope, Secret,
};
use mail_core::store::Store;
use mail_server::api::{self, AppConfig, AppState, ConcurrencyCaps, PeerAddr, ServiceOptions};
use mail_server::db::{NewDevice, PairingGrant, ServerDb};
use mail_server::paths::ServerPaths;
use mail_server::{now_unix, pairing};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::task::JoinSet;
use tower::ServiceExt;

const PHONE_IP: &str = "198.51.100.10";
const ATTACKER_IP: &str = "203.0.113.66";
const PROXY_IP: &str = "127.0.0.1";

struct Harness {
    app: Router,
    state: AppState,
    dir: TempDir,
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

impl Reply {
    fn error_code(&self) -> &str {
        self.body["error"]["code"].as_str().unwrap_or_default()
    }
}

/// 一次请求的内容。
#[derive(Default)]
struct Call<'a> {
    ip: Option<&'a str>,
    token: Option<&'a str>,
    body: Option<Value>,
    headers: Vec<(&'a str, &'a str)>,
}

impl Harness {
    fn new() -> Harness {
        Harness::build(false, ServiceOptions::default())
    }

    fn behind_proxy() -> Harness {
        Harness::build(true, ServiceOptions::default())
    }

    fn with_options(options: ServiceOptions) -> Harness {
        Harness::build(false, options)
    }

    fn build(trust_forwarded: bool, options: ServiceOptions) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::with_options(
            AppConfig {
                paths: ServerPaths::new(dir.path()),
                server_name: "测试服务器".into(),
                trust_forwarded,
            },
            ServerDb::open_in_memory().unwrap(),
            options,
        )
        .unwrap();
        Harness {
            app: api::router(state.clone()),
            state,
            dir,
        }
    }

    fn issue_at(
        &self,
        scopes: &[Scope],
        accounts: Option<Vec<AccountId>>,
        issued_at: i64,
    ) -> Secret {
        let grant = PairingGrant {
            device_name: "测试手机".into(),
            scopes: scopes.to_vec(),
            allowed_accounts: accounts,
        };
        pairing::issue_code(
            &self.state.lock_db(),
            &grant,
            pairing::DEFAULT_TTL,
            issued_at,
        )
        .unwrap()
        .code
    }

    fn issue(&self, scopes: &[Scope], accounts: Option<Vec<AccountId>>) -> Secret {
        self.issue_at(scopes, accounts, now_unix())
    }

    async fn send(&self, method: Method, uri: &str, call: Call<'_>) -> Reply {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = call.token {
            builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        for (name, value) in &call.headers {
            builder = builder.header(*name, *value);
        }
        let body = match call.body {
            Some(value) => {
                builder = builder.header(CONTENT_TYPE, "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        let mut request = builder.body(body).unwrap();
        let ip: IpAddr = call.ip.unwrap_or(PHONE_IP).parse().unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(PeerAddr(SocketAddr::new(ip, 50_000))));

        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| panic!("响应不是 JSON：{}", String::from_utf8_lossy(&bytes)))
        };
        Reply {
            status,
            headers,
            body,
        }
    }

    async fn redeem(&self, code: &Secret, ip: &str) -> Reply {
        self.send(
            Method::POST,
            "/v1/pair",
            Call {
                ip: Some(ip),
                body: Some(json!({
                    "code": code.expose(),
                    "device_name": "Pixel 9",
                    "platform": "android"
                })),
                ..Call::default()
            },
        )
        .await
    }

    async fn pair(&self, scopes: &[Scope], accounts: Option<Vec<AccountId>>) -> PairResponse {
        let code = self.issue(scopes, accounts);
        let reply = self.redeem(&code, PHONE_IP).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        serde_json::from_value(reply.body).unwrap()
    }

    async fn get(&self, uri: &str, token: &str) -> Reply {
        self.send(
            Method::GET,
            uri,
            Call {
                token: Some(token),
                ..Call::default()
            },
        )
        .await
    }

    async fn post(&self, uri: &str, token: &str, body: Value) -> Reply {
        self.send(
            Method::POST,
            uri,
            Call {
                token: Some(token),
                body: Some(body),
                ..Call::default()
            },
        )
        .await
    }

    async fn delete(&self, uri: &str, token: &str) -> Reply {
        self.send(
            Method::DELETE,
            uri,
            Call {
                token: Some(token),
                ..Call::default()
            },
        )
        .await
    }
}

#[tokio::test]
async fn pairing_returns_token_that_unlocks_info() {
    let h = Harness::new();
    let paired = h.pair(&[Scope::Send, Scope::Read], Some(vec![1])).await;
    assert_eq!(paired.server_name, "测试服务器");
    assert_eq!(paired.server_epoch, h.state.server_epoch);
    assert_eq!(paired.scopes, vec![Scope::Read, Scope::Send]);
    assert_eq!(paired.allowed_accounts, Some(vec![1]));
    assert_eq!(paired.api_version, API_VERSION);
    assert_eq!(paired.token.expose().len(), 43);
    // 带回服务器实际登记的设备名：生成配对码时指定的名字优先于客户端自报的「Pixel 9」。
    assert_eq!(paired.device_name, "测试手机");

    let reply = h.get("/v1/info", paired.token.expose()).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        reply.headers.get(CACHE_CONTROL).unwrap(),
        "no-store",
        "响应不应被缓存"
    );
    let info: Info = serde_json::from_value(reply.body).unwrap();
    assert_eq!(info.device_id, paired.device_id);
    assert_eq!(info.server_epoch, h.state.server_epoch);
    assert_eq!(info.api_version, API_VERSION);
    assert_eq!(info.server_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(info.scopes, vec![Scope::Read, Scope::Send]);

    // 服务器只存令牌哈希，并记下设备名与平台、最近使用时间。
    let devices = h.state.lock_db().list_devices().unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].name, "测试手机");
    assert_eq!(devices[0].platform, "android");
    assert!(devices[0].last_seen_at.is_some());
}

#[tokio::test]
async fn pairing_code_accepts_lowercase_without_dash() {
    let h = Harness::new();
    let code = h.issue(&[Scope::Read], None);
    let sloppy = Secret::new(code.expose().replace('-', "").to_lowercase());
    let reply = h.redeem(&sloppy, PHONE_IP).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
}

#[tokio::test]
async fn pairing_code_cannot_be_reused() {
    let h = Harness::new();
    let code = h.issue(&[Scope::Read], None);
    assert_eq!(h.redeem(&code, PHONE_IP).await.status, StatusCode::OK);

    let again = h.redeem(&code, PHONE_IP).await;
    assert_eq!(again.status, StatusCode::UNAUTHORIZED);
    assert_eq!(again.error_code(), "invalid_pairing_code");
    assert_eq!(h.state.lock_db().list_devices().unwrap().len(), 1);
}

#[tokio::test]
async fn expired_pairing_code_is_rejected() {
    let h = Harness::new();
    // 一小时前签发、10 分钟有效。
    let code = h.issue_at(&[Scope::Read], None, now_unix() - 3600);
    let reply = h.redeem(&code, PHONE_IP).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.error_code(), "invalid_pairing_code");
    assert!(h.state.lock_db().list_devices().unwrap().is_empty());
}

#[tokio::test]
async fn missing_or_wrong_token_returns_401() {
    let h = Harness::new();
    h.pair(&[Scope::Read], None).await;

    let missing = h.send(Method::GET, "/v1/info", Call::default()).await;
    assert_eq!(missing.status, StatusCode::UNAUTHORIZED);
    assert_eq!(missing.error_code(), "unauthorized");

    let wrong = mail_server::secret::issue_device_token().unwrap();
    let reply = h.get("/v1/info", wrong.token.expose()).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.error_code(), "unauthorized");
    assert!(
        reply.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("重新配对")
    );

    let malformed = h.get("/v1/info", "not-a-token").await;
    assert_eq!(malformed.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn revoked_device_is_rejected_immediately() {
    let h = Harness::new();
    let admin = h.pair(&[Scope::Read, Scope::Admin], None).await;
    let phone = h.pair(&[Scope::Read], None).await;
    assert_eq!(
        h.get("/v1/info", phone.token.expose()).await.status,
        StatusCode::OK
    );

    // 管理命令（另一个进程）直接改库吊销。
    h.state
        .lock_db()
        .revoke_device(&phone.device_id, now_unix())
        .unwrap()
        .unwrap();
    let reply = h.get("/v1/info", phone.token.expose()).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.error_code(), "unauthorized");

    // 经管理接口吊销自己，同样立即失效。
    let uri = format!("/v1/admin/devices/{}", admin.device_id);
    let revoked = h.delete(&uri, admin.token.expose()).await;
    assert_eq!(revoked.status, StatusCode::NO_CONTENT);
    assert_eq!(
        h.get("/v1/info", admin.token.expose()).await.status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn missing_scope_returns_403() {
    let h = Harness::new();
    let reader = h.pair(&[Scope::Read], None).await;
    let token = reader.token.expose();

    let ops = h
        .send(
            Method::POST,
            "/v1/ops",
            Call {
                token: Some(token),
                body: Some(json!({"ops": []})),
                ..Call::default()
            },
        )
        .await;
    assert_eq!(ops.status, StatusCode::FORBIDDEN);
    assert_eq!(ops.error_code(), "forbidden");

    let admin = h.get("/v1/admin/devices", token).await;
    assert_eq!(admin.status, StatusCode::FORBIDDEN);

    // 只有 send 权限的设备连 info（read）也不能看。
    let sender = h.pair(&[Scope::Send], None).await;
    assert_eq!(
        h.get("/v1/info", sender.token.expose()).await.status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn auth_failures_are_rate_limited_per_ip() {
    let h = Harness::new();
    let phone = h.pair(&[Scope::Read], None).await;
    let wrong = mail_server::secret::issue_device_token().unwrap();
    fn attacker(token: &str) -> Call<'_> {
        Call {
            ip: Some(ATTACKER_IP),
            token: Some(token),
            ..Call::default()
        }
    }

    for _ in 0..5 {
        let reply = h
            .send(Method::GET, "/v1/info", attacker(wrong.token.expose()))
            .await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    }
    let limited = h
        .send(Method::GET, "/v1/info", attacker(wrong.token.expose()))
        .await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(limited.error_code(), "rate_limited");
    assert!(limited.headers.contains_key(RETRY_AFTER));
    // 格式不对的令牌同样算失败，同样被限流。
    let malformed = h
        .send(Method::GET, "/v1/info", attacker("not-a-token"))
        .await;
    assert_eq!(malformed.status, StatusCode::TOO_MANY_REQUESTS);

    // 其他来源不受影响。
    assert_eq!(
        h.get("/v1/info", phone.token.expose()).await.status,
        StatusCode::OK
    );
}

/// 回归（低危 7）：限流只针对令牌错误的请求。同一个出口 IP（CGNAT、公司网络）后面有人反复拿错
/// 令牌、把这个 IP 限流了，持有效令牌的设备照常访问；错误令牌继续收到 429，没带令牌的仍是 401。
#[tokio::test]
async fn valid_tokens_pass_while_shared_ip_is_rate_limited() {
    let h = Harness::new();
    let phone = h.pair(&[Scope::Read], None).await;
    let phone_token = phone.token.expose();
    let wrong = mail_server::secret::issue_device_token().unwrap();
    let wrong_token = wrong.token.expose();
    fn from_shared_ip(token: Option<&str>) -> Call<'_> {
        Call {
            ip: Some(ATTACKER_IP),
            token,
            ..Call::default()
        }
    }

    for _ in 0..8 {
        h.send(Method::GET, "/v1/info", from_shared_ip(Some(wrong_token)))
            .await;
    }
    let limited = h
        .send(Method::GET, "/v1/info", from_shared_ip(Some(wrong_token)))
        .await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);

    // 同一个 IP 上持有效令牌的设备：不受影响，连续请求也不会被拦。
    for _ in 0..3 {
        let reply = h
            .send(Method::GET, "/v1/info", from_shared_ip(Some(phone_token)))
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        let reply = h
            .send(
                Method::GET,
                "/v1/accounts",
                from_shared_ip(Some(phone_token)),
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    }
    // 没带令牌：不是猜测，照常提示缺少令牌。
    assert_eq!(
        h.send(Method::GET, "/v1/info", from_shared_ip(None))
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    // 错误令牌仍被限流，有效请求没有替它解除限流。
    assert_eq!(
        h.send(Method::GET, "/v1/info", from_shared_ip(Some(wrong_token)))
            .await
            .status,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn pairing_failures_are_rate_limited_per_ip() {
    let h = Harness::new();
    let valid = h.issue(&[Scope::Read], None);
    for guess in [
        "AAAA-AAAA-AAAA",
        "BBBB-BBBB-BBBB",
        "CCCC-CCCC-CCCC",
        "not a code",
        "DDDD-DDDD-DDDD",
    ] {
        let reply = h.redeem(&Secret::new(guess), ATTACKER_IP).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{guess}");
    }
    let limited = h.redeem(&valid, ATTACKER_IP).await;
    assert_eq!(limited.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(limited.headers.contains_key(RETRY_AFTER));

    // 被限流的请求没有消耗配对码，正常来源还能用。
    assert_eq!(h.redeem(&valid, PHONE_IP).await.status, StatusCode::OK);
}

#[tokio::test]
async fn forwarded_for_is_trusted_only_behind_proxy() {
    let wrong = mail_server::secret::issue_device_token().unwrap();
    let wrong_token = wrong.token.expose();
    let via_proxy = move |client: &'static str| Call {
        ip: Some(PROXY_IP),
        token: Some(wrong_token),
        headers: vec![("x-forwarded-for", client)],
        ..Call::default()
    };

    // 反向代理后面：按 X-Forwarded-For 区分来源，一个客户端被限流不连累其他客户端。
    let h = Harness::behind_proxy();
    for _ in 0..5 {
        h.send(Method::GET, "/v1/info", via_proxy(ATTACKER_IP))
            .await;
    }
    assert_eq!(
        h.send(Method::GET, "/v1/info", via_proxy(ATTACKER_IP))
            .await
            .status,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        h.send(Method::GET, "/v1/info", via_proxy(PHONE_IP))
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );

    // 直接对外：忽略客户端自己填的 X-Forwarded-For，按连接地址计数。
    let h = Harness::new();
    for _ in 0..5 {
        h.send(Method::GET, "/v1/info", via_proxy(ATTACKER_IP))
            .await;
    }
    assert_eq!(
        h.send(Method::GET, "/v1/info", via_proxy(PHONE_IP))
            .await
            .status,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn change_stream_resets_on_new_cursor_and_epoch_mismatch() {
    let h = Harness::new();
    let reader = h.pair(&[Scope::Read], None).await;
    let token = reader.token.expose();

    // since = 0：reset，空库没有文件夹，游标从日志头（至少为 1）继续。
    let first = h.get("/v1/changes?since=0&wait=0", token).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let first: ChangeBatch = serde_json::from_value(first.body).unwrap();
    assert!(first.reset);
    assert!(first.next >= 1);
    assert!(first.folders.is_empty() && first.messages.is_empty());
    assert_eq!(first.epoch, h.state.server_epoch);

    // 游标在日志头、没有新变更：wait = 0 立即返回空批次，游标不变。
    let uri = format!("/v1/changes?since={}&wait=0", first.next);
    let idle: ChangeBatch = serde_json::from_value(h.get(&uri, token).await.body).unwrap();
    assert!(!idle.reset && idle.is_empty() && !idle.has_more);
    assert_eq!(idle.next, first.next);

    // 游标超过日志头（来自别的库）、epoch 对不上：都 reset。
    let ahead: ChangeBatch =
        serde_json::from_value(h.get("/v1/changes?since=999999&wait=0", token).await.body).unwrap();
    assert!(ahead.reset);
    let uri = format!("/v1/changes?since={}&wait=0&epoch=other-server", first.next);
    let mismatch: ChangeBatch = serde_json::from_value(h.get(&uri, token).await.body).unwrap();
    assert!(mismatch.reset);
    let uri = format!(
        "/v1/changes?since={}&wait=0&epoch={}",
        first.next, h.state.server_epoch
    );
    let same: ChangeBatch = serde_json::from_value(h.get(&uri, token).await.body).unwrap();
    assert!(!same.reset);

    // 未鉴权：401。
    let anonymous = h
        .send(Method::GET, "/v1/changes?since=0", Call::default())
        .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn data_routes_validate_requests_before_touching_imap() {
    let h = Harness::new();
    let all = h
        .pair(
            &[Scope::Read, Scope::Write, Scope::Send, Scope::Admin],
            None,
        )
        .await;
    let token = all.token.expose();
    let locator = json!({"account": 1, "folder": "INBOX", "uidvalidity": 3, "uid": 5});

    // 账户 / 文件夹不存在：404。
    for (uri, body) in [
        ("/v1/messages/raw", locator.clone()),
        (
            "/v1/folders/older",
            json!({"account": 1, "folder": "INBOX"}),
        ),
        (
            "/v1/search",
            json!({"account": 1, "folder": "INBOX", "query": "x"}),
        ),
    ] {
        let reply = h.post(uri, token, body).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}：{}", reply.body);
        assert_eq!(reply.error_code(), "not_found");
    }
    // 搜索词为空：400。
    let blank = h
        .post(
            "/v1/search",
            token,
            json!({"account": 1, "folder": "INBOX", "query": "  "}),
        )
        .await;
    assert_eq!(blank.status, StatusCode::BAD_REQUEST);

    // 图片代理：内网与云元数据地址 403，非 http(s) 400，都不发出任何请求。
    for target in [
        "http%3A%2F%2F127.0.0.1%2Fa.png",
        "http%3A%2F%2F169.254.169.254%2Flatest%2Fmeta-data%2F",
        "http%3A%2F%2F%5B%3A%3A1%5D%2Fa.png",
    ] {
        let reply = h.get(&format!("/v1/proxy/image?url={target}"), token).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{target}");
        assert_eq!(reply.error_code(), "forbidden");
    }
    let ftp = h
        .get("/v1/proxy/image?url=ftp%3A%2F%2Fexample.com%2Fa.png", token)
        .await;
    assert_eq!(ftp.status, StatusCode::BAD_REQUEST);

    // 写操作：空列表照常返回；超过上限整个请求 400；逐条校验。
    let empty = h.post("/v1/ops", token, json!({"ops": []})).await;
    assert_eq!(empty.status, StatusCode::OK);
    assert_eq!(empty.body, json!({"results": []}));
    let set_seen = |op_id: String| json!({"op_id": op_id, "kind": "set_seen", "message": locator.clone(), "seen": true});
    let too_many: Vec<Value> = (0..=MAX_OPS_PER_REQUEST)
        .map(|i| set_seen(format!("d:{i}")))
        .collect();
    let oversize = h.post("/v1/ops", token, json!({"ops": too_many})).await;
    assert_eq!(oversize.status, StatusCode::BAD_REQUEST);
    let mixed = h
        .post(
            "/v1/ops",
            token,
            json!({"ops": [
                set_seen("d:1".into()),
                set_seen("  ".into()),
                {"op_id": "d:2", "kind": "create_folder", "account": 1, "path": "新建"},
            ]}),
        )
        .await;
    assert_eq!(mixed.status, StatusCode::OK, "{}", mixed.body);
    let mixed: OpsResponse = serde_json::from_value(mixed.body).unwrap();
    let codes: Vec<(OpStatus, String)> = mixed
        .results
        .iter()
        .map(|r| (r.status, r.error.as_ref().unwrap().code.clone()))
        .collect();
    assert_eq!(
        codes,
        vec![
            (OpStatus::Rejected, "not_found".to_owned()),
            (OpStatus::Rejected, "bad_request".to_owned()),
            (OpStatus::Rejected, "not_found".to_owned()),
        ]
    );
    // 被拒绝的操作不占用 op_id：条件满足后用同一个 op_id 重试会重新执行。
    let again: OpsResponse = serde_json::from_value(
        h.post("/v1/ops", token, json!({"ops": [set_seen("d:1".into())]}))
            .await
            .body,
    )
    .unwrap();
    assert_eq!(again.results[0].status, OpStatus::Rejected);
    // 限定账户的设备操作别的账户：逐条 forbidden。
    let limited = h.pair(&[Scope::Write], Some(vec![2])).await;
    let denied: OpsResponse = serde_json::from_value(
        h.post(
            "/v1/ops",
            limited.token.expose(),
            json!({"ops": [set_seen("d:9".into())]}),
        )
        .await
        .body,
    )
    .unwrap();
    assert_eq!(denied.results[0].error.as_ref().unwrap().code, "forbidden");

    // 发信：缺幂等键 400；账户不存在 404。
    let mail =
        json!({"account": 1, "envelope_from": "a@b.c", "recipients": ["d@e.f"], "raw": "SGk="});
    let no_key = h.post("/v1/send", token, mail.clone()).await;
    assert_eq!(no_key.status, StatusCode::BAD_REQUEST);
    let no_account = h
        .send(
            Method::POST,
            "/v1/send",
            Call {
                token: Some(token),
                body: Some(mail),
                headers: vec![("Idempotency-Key", "key-1")],
                ..Call::default()
            },
        )
        .await;
    assert_eq!(
        no_account.status,
        StatusCode::NOT_FOUND,
        "{}",
        no_account.body
    );

    // 管理：空导入包 400；删除不存在的账户 404。
    let bundle = h
        .post(
            "/v1/admin/accounts",
            token,
            json!({"format": "mini-mail.account/v1", "accounts": []}),
        )
        .await;
    assert_eq!(bundle.status, StatusCode::BAD_REQUEST);
    assert_eq!(bundle.error_code(), "bad_request");
    let missing = h.delete("/v1/admin/accounts/1", token).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn errors_are_json_for_unknown_routes_and_bad_requests() {
    let h = Harness::new();
    let missing = h.send(Method::GET, "/v1/nope", Call::default()).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.error_code(), "not_found");

    let wrong_method = h.send(Method::GET, "/v1/pair", Call::default()).await;
    assert_eq!(wrong_method.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(wrong_method.error_code(), "method_not_allowed");

    let bad_json = h
        .send(
            Method::POST,
            "/v1/pair",
            Call {
                body: Some(json!({"device_name": "缺少配对码"})),
                ..Call::default()
            },
        )
        .await;
    assert_eq!(bad_json.error_code(), "bad_request");
    assert!(bad_json.status.is_client_error());

    let reader = h.pair(&[Scope::Read], None).await;
    let bad_query = h.get("/v1/changes?since=abc", reader.token.expose()).await;
    assert_eq!(bad_query.status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_query.error_code(), "bad_request");
}

#[tokio::test]
async fn accounts_are_filtered_by_device_whitelist() {
    let h = Harness::new();
    // 尚无 mail.db：返回空列表，且不新建 mail.db。
    let nobody = h.pair(&[Scope::Read], None).await;
    let empty = h.get("/v1/accounts", nobody.token.expose()).await;
    assert_eq!(empty.status, StatusCode::OK, "{}", empty.body);
    assert_eq!(empty.body, json!({"accounts": []}));
    let paths = ServerPaths::new(h.dir.path());
    assert!(!paths.mail_db().exists());

    let mut store = Store::open(paths.mail_db()).unwrap();
    let mut ids = Vec::new();
    for (email, auth) in [
        ("me@gmail.com", json!({"OAuth2": "Google"})),
        ("me@qq.com", json!("Password")),
    ] {
        let account = serde_json::from_value(json!({
            "id": 0,
            "display_name": "我",
            "email": email,
            "login": email,
            "imap": {"host": "imap.example.com", "port": 993, "security": "Tls"},
            "smtp": {"host": "smtp.example.com", "port": 465, "security": "Tls"},
            "auth": auth,
            "signature": "签名"
        }))
        .unwrap();
        ids.push(store.add_account(&account).unwrap().id);
    }
    drop(store);

    let all: AccountList =
        serde_json::from_value(h.get("/v1/accounts", nobody.token.expose()).await.body).unwrap();
    assert_eq!(all.accounts.len(), 2);
    assert_eq!(all.accounts[0].email, "me@gmail.com");
    assert!(matches!(all.accounts[0].auth, AuthMethod::OAuth2(_)));
    assert_eq!(all.accounts[0].signature, "签名");

    let limited = h.pair(&[Scope::Read], Some(vec![ids[1]])).await;
    let only_qq: AccountList =
        serde_json::from_value(h.get("/v1/accounts", limited.token.expose()).await.body).unwrap();
    assert_eq!(only_qq.accounts.len(), 1);
    assert_eq!(only_qq.accounts[0].id, ids[1]);
    assert_eq!(only_qq.accounts[0].email, "me@qq.com");
}

/// 只授权了部分账户的 admin 设备不能用全局管理接口：列出 / 吊销设备、导入 / 移除账户都是 403，
/// 错误码说明原因；被拒绝的请求不改动任何东西，不限账户的 admin 设备照常可用。
#[tokio::test]
async fn account_scoped_admin_cannot_use_global_admin_routes() {
    let h = Harness::new();
    let scoped = h.pair(&[Scope::Read, Scope::Admin], Some(vec![1])).await;
    let admin = h.pair(&[Scope::Admin], None).await;
    let token = scoped.token.expose();
    let denied = |reply: Reply, what: &str| {
        assert_eq!(
            reply.status,
            StatusCode::FORBIDDEN,
            "{what}：{}",
            reply.body
        );
        assert_eq!(reply.error_code(), "admin_requires_all_accounts", "{what}");
        assert!(
            reply.body["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("--accounts"),
            "{what}：{}",
            reply.body
        );
    };
    denied(h.get("/v1/admin/devices", token).await, "列出设备");
    let other = format!("/v1/admin/devices/{}", admin.device_id);
    denied(h.delete(&other, token).await, "吊销别的设备");
    let own = format!("/v1/admin/devices/{}", scoped.device_id);
    denied(h.delete(&own, token).await, "吊销自己");
    denied(
        h.post(
            "/v1/admin/accounts",
            token,
            json!({"format": "mini-mail.account/v1", "accounts": []}),
        )
        .await,
        "导入账户",
    );
    denied(h.delete("/v1/admin/accounts/1", token).await, "移除账户");

    // 什么都没改：两台设备都没被吊销；受限设备在自己的范围内照常可用。
    let list = h.get("/v1/admin/devices", admin.token.expose()).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    let list: DeviceList = serde_json::from_value(list.body).unwrap();
    assert_eq!(list.devices.len(), 2);
    assert!(list.devices.iter().all(|d| d.revoked_at.is_none()));
    assert_eq!(h.get("/v1/info", token).await.status, StatusCode::OK);
}

#[tokio::test]
async fn admin_can_list_and_revoke_devices() {
    let h = Harness::new();
    let admin = h.pair(&[Scope::Admin], None).await;
    let phone = h.pair(&[Scope::Read], Some(vec![2])).await;

    let list = h.get("/v1/admin/devices", admin.token.expose()).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    let list: DeviceList = serde_json::from_value(list.body).unwrap();
    assert_eq!(list.devices.len(), 2);
    let listed = list
        .devices
        .iter()
        .find(|d| d.id == phone.device_id)
        .unwrap();
    assert_eq!(listed.allowed_accounts, Some(vec![2]));
    assert_eq!(listed.revoked_at, None);

    let token = admin.token.expose();
    let uri = format!("/v1/admin/devices/{}", phone.device_id);
    assert_eq!(h.delete(&uri, token).await.status, StatusCode::NO_CONTENT);
    let missing = h.delete("/v1/admin/devices/missing", token).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(missing.error_code(), "not_found");

    let list: DeviceList =
        serde_json::from_value(h.get("/v1/admin/devices", admin.token.expose()).await.body)
            .unwrap();
    let revoked = list
        .devices
        .iter()
        .find(|d| d.id == phone.device_id)
        .unwrap();
    assert!(revoked.revoked_at.is_some());
}

// ---------------------------------------------------------------------------
// 安全审查回归
// ---------------------------------------------------------------------------

/// 格式正确（12 位 Crockford Base32）但不存在的配对码，每个 `seed` 不同。
fn wrong_code(seed: usize) -> String {
    let digits = format!("{seed:012}");
    format!("{}-{}-{}", &digits[..4], &digits[4..8], &digits[8..])
}

/// 新设备的占位信息（直接改库时用）。
fn new_device<'a>(id: &'a str, token_hash: &'a [u8; 32]) -> NewDevice<'a> {
    NewDevice {
        id,
        requested_name: "",
        platform: "",
        token_hash,
    }
}

/// 同一来源同时发出 `count` 个错误的配对码，返回各请求的状态码。
async fn concurrent_wrong_codes(h: &Harness, ip: &str, count: usize) -> Vec<StatusCode> {
    let ip: IpAddr = ip.parse().unwrap();
    let mut tasks = JoinSet::new();
    for seed in 0..count {
        let app = h.app.clone();
        let body = json!({
            "code": wrong_code(seed),
            "device_name": "猜码",
            "platform": "test"
        })
        .to_string();
        tasks.spawn(async move {
            let mut request = Request::builder()
                .method(Method::POST)
                .uri("/v1/pair")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(PeerAddr(SocketAddr::new(ip, 50_000))));
            app.oneshot(request).await.unwrap().status()
        });
    }
    let mut statuses = Vec::with_capacity(count);
    while let Some(status) = tasks.join_next().await {
        statuses.push(status.unwrap());
    }
    statuses
}

/// 回归（中危 2）：同一来源并发发出大量格式正确的错误配对码，名额先预占再查库，
/// 真正去比对的正好是每分钟 5 次，其余直接 429；被拒绝的请求不消耗配对码。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_pairing_guesses_cannot_bypass_rate_limit() {
    let h = Harness::new();
    let valid = h.issue(&[Scope::Read], None);

    let statuses = concurrent_wrong_codes(&h, ATTACKER_IP, 300).await;
    let compared = statuses
        .iter()
        .filter(|s| **s == StatusCode::UNAUTHORIZED)
        .count();
    let limited = statuses
        .iter()
        .filter(|s| **s == StatusCode::TOO_MANY_REQUESTS)
        .count();
    assert_eq!(compared + limited, 300, "{statuses:?}");
    assert_eq!(
        compared, 5,
        "并发请求绕过了限流：{compared} 个进了数据库比对"
    );

    // 这个来源已被限流，拿着正确的配对码也先被拒绝；配对码没有被消耗，其他来源照常配对。
    assert_eq!(
        h.redeem(&valid, ATTACKER_IP).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(h.redeem(&valid, PHONE_IP).await.status, StatusCode::OK);
}

/// 回归（中危 2）：不分来源的配对失败预算用满后，作废全部未使用的配对码并暂停配对，
/// 换着 IP 猜也绕不过；暂停期间的请求不消耗新签发的配对码。
#[tokio::test]
async fn pairing_failure_budget_revokes_unused_codes_and_pauses_pairing() {
    let h = Harness::new();
    let early = h.issue(&[Scope::Read], None);

    // 每个来源都只错 5 次（不触发按来源的限流），多换几个来源凑满全局预算。
    let mut failures = 0;
    'sources: for source in 0.. {
        let ip = format!("203.0.113.{}", 100 + source);
        for _ in 0..mail_server::rate_limit::DEFAULT_MAX_FAILURES {
            if failures == api::PAIR_FAILURE_BUDGET {
                break 'sources;
            }
            let reply = h.redeem(&Secret::new(wrong_code(failures)), &ip).await;
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "第 {failures} 次");
            failures += 1;
        }
    }

    // 暂停配对：新来源、新签发的正确配对码也被拒绝，Retry-After 指向最早的失败滑出窗口。
    let fresh = h.issue(&[Scope::Read], None);
    let paused = h.redeem(&fresh, PHONE_IP).await;
    assert_eq!(paused.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(paused.error_code(), "rate_limited");
    let retry_after: u64 = paused.headers[RETRY_AFTER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(retry_after > 3000, "Retry-After = {retry_after}");

    let mut db = h.state.lock_db();
    let early_hash = mail_server::secret::hash_pairing_code(early.expose()).unwrap();
    assert!(
        db.redeem_pairing_code(&early_hash, &new_device("d1", &[1u8; 32]), now_unix())
            .unwrap()
            .is_none(),
        "预算用满时应作废早先签发、还没用掉的配对码"
    );
    let fresh_hash = mail_server::secret::hash_pairing_code(fresh.expose()).unwrap();
    assert!(
        db.redeem_pairing_code(&fresh_hash, &new_device("d2", &[2u8; 32]), now_unix())
            .unwrap()
            .is_some(),
        "暂停期间被拒绝的请求不应消耗新签发的配对码"
    );
}

/// 回归（低危 6）：图片代理按服务器端严格模式拦截：Fake-IP 网段、IPv4 兼容地址、内嵌内网地址的
/// NAT64 / 6to4 都在连接前 403；403 只给笼统原因，不透出主机或地址。
#[tokio::test]
async fn image_proxy_uses_strict_policy_with_generic_errors() {
    let h = Harness::new();
    let reader = h.pair(&[Scope::Read], None).await;
    let token = reader.token.expose();
    for target in [
        "http://198.18.0.1/a.png",
        "http://[::a9fe:a9fe]/latest/meta-data/",
        "http://[64:ff9b::a9fe:a9fe]/latest/meta-data/",
        "http://[64:ff9b::a00:1]/a.png",
        "http://[2002:a00:1::1]/a.png",
        "http://10.0.0.1/a.png",
    ] {
        let encoded: String = url::form_urlencoded::byte_serialize(target.as_bytes()).collect();
        let reply = h
            .get(&format!("/v1/proxy/image?url={encoded}"), token)
            .await;
        assert_eq!(
            reply.status,
            StatusCode::FORBIDDEN,
            "{target}：{}",
            reply.body
        );
        assert_eq!(reply.error_code(), "forbidden");
        let message = reply.body["error"]["message"].as_str().unwrap();
        for detail in ["198.18", "a9fe", "a00", "10.0.0.1", "64:ff9b", "2002:"] {
            assert!(
                !message.contains(detail),
                "{target}：403 透出了细节：{message}"
            );
        }
    }
}

/// 发出一个最多挂 30 秒的长轮询，不等它返回；中止返回的任务就相当于客户端断开。
fn spawn_long_poll(h: &Harness, token: &str, since: i64) -> tokio::task::JoinHandle<StatusCode> {
    let app = h.app.clone();
    let mut request = Request::builder()
        .method(Method::GET)
        .uri(format!("/v1/changes?since={since}&wait=30"))
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let ip: IpAddr = PHONE_IP.parse().unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(PeerAddr(SocketAddr::new(ip, 50_000))));
    tokio::spawn(async move { app.oneshot(request).await.unwrap().status() })
}

/// 等到 `check` 成立，最多等 5 秒；返回最后是否成立。
async fn eventually(mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !check() {
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    true
}

/// 回归（低危 8）：同一台设备、全服务器同时挂着的长轮询都有上限。超出时立即回 429 + Retry-After，
/// 不排队；客户端断开（长轮询被丢弃）后名额归还。
#[tokio::test]
async fn long_polls_are_capped_per_device_and_server_wide() {
    let h = Harness::with_options(ServiceOptions {
        long_poll_caps: ConcurrencyCaps {
            per_device: 2,
            total: 3,
        },
        ..ServiceOptions::default()
    });
    let phone = h.pair(&[Scope::Read], None).await;
    let laptop = h.pair(&[Scope::Read], None).await;
    let tablet = h.pair(&[Scope::Read], None).await;
    let first = h
        .get("/v1/changes?since=0&wait=0", phone.token.expose())
        .await;
    let head = serde_json::from_value::<ChangeBatch>(first.body)
        .unwrap()
        .next;
    let limit = &h.state.limits.long_poll;

    let phone_first = spawn_long_poll(&h, phone.token.expose(), head);
    let phone_second = spawn_long_poll(&h, phone.token.expose(), head);
    assert!(
        eventually(|| limit.in_use_by(&phone.device_id) == 2).await,
        "两个长轮询应挂在服务器上"
    );

    // 同一台设备的第 3 个：立即 429，带 Retry-After。
    let waiting = format!("/v1/changes?since={head}&wait=30");
    let third = tokio::time::timeout(
        Duration::from_secs(5),
        h.get(&waiting, phone.token.expose()),
    )
    .await
    .expect("超过上限应立即回复，不排队");
    assert_eq!(
        third.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        third.body
    );
    assert_eq!(third.error_code(), "rate_limited");
    assert!(third.headers.contains_key(RETRY_AFTER));

    // 别的设备不受这台设备的上限影响，但全服务器最多 3 个。
    let laptop_poll = spawn_long_poll(&h, laptop.token.expose(), head);
    assert!(eventually(|| limit.in_use() == 3).await);
    let quick = format!("/v1/changes?since={head}&wait=0");
    let full = h.get(&quick, tablet.token.expose()).await;
    assert_eq!(full.status, StatusCode::TOO_MANY_REQUESTS, "{}", full.body);
    assert!(full.headers.contains_key(RETRY_AFTER));

    // 客户端断开：长轮询被丢弃，名额归还，其它设备和这台设备都能继续。
    phone_first.abort();
    assert!(
        eventually(|| limit.in_use() == 2).await,
        "断开的长轮询应归还名额"
    );
    assert_eq!(
        h.get(&quick, tablet.token.expose()).await.status,
        StatusCode::OK
    );
    assert_eq!(
        h.get(&quick, phone.token.expose()).await.status,
        StatusCode::OK
    );

    phone_second.abort();
    laptop_poll.abort();
    assert!(eventually(|| limit.in_use() == 0).await);
}

/// 回归（低危 8）：下载原文、发信同样有每台设备与全服务器的上限，超出回 429 + Retry-After。
/// 发信在读请求体之前就判断：名额占满时连请求体都不解析。
#[tokio::test]
async fn raw_downloads_and_sends_are_capped() {
    let one_per_device = ConcurrencyCaps {
        per_device: 1,
        total: 2,
    };
    let h = Harness::with_options(ServiceOptions {
        raw_download_caps: one_per_device,
        send_caps: one_per_device,
        ..ServiceOptions::default()
    });
    let phone = h.pair(&[Scope::Read, Scope::Send], None).await;
    let laptop = h.pair(&[Scope::Read, Scope::Send], None).await;
    let (phone_token, laptop_token) = (phone.token.expose(), laptop.token.expose());
    let locator = json!({"account": 1, "folder": "INBOX", "uidvalidity": 3, "uid": 5});
    let raw = |token| h.post("/v1/messages/raw", token, locator.clone());

    // 名额空着：照常处理（这里没有这个账户，404）。
    assert_eq!(raw(phone_token).await.status, StatusCode::NOT_FOUND);
    // 这台设备已有一个下载在进行：429；另一台设备不受影响。
    let phone_download = h
        .state
        .limits
        .raw_download
        .try_acquire(&phone.device_id)
        .unwrap();
    let busy = raw(phone_token).await;
    assert_eq!(busy.status, StatusCode::TOO_MANY_REQUESTS, "{}", busy.body);
    assert!(busy.headers.contains_key(RETRY_AFTER));
    assert_eq!(raw(laptop_token).await.status, StatusCode::NOT_FOUND);
    // 全服务器满了：另一台设备也 429。
    let other_download = h
        .state
        .limits
        .raw_download
        .try_acquire("another-device")
        .unwrap();
    assert_eq!(
        raw(laptop_token).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    drop((phone_download, other_download));
    assert_eq!(raw(phone_token).await.status, StatusCode::NOT_FOUND);

    // 发信：请求体故意缺字段。名额空着时解析请求体、回 422；名额占满时不读请求体，直接 429。
    let send = |token| {
        h.send(
            Method::POST,
            "/v1/send",
            Call {
                token: Some(token),
                body: Some(json!({"account": 1})),
                headers: vec![(IDEMPOTENCY_KEY_HEADER, "cap-test")],
                ..Call::default()
            },
        )
    };
    assert_eq!(
        send(phone_token).await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let phone_send = h.state.limits.send.try_acquire(&phone.device_id).unwrap();
    let busy = send(phone_token).await;
    assert_eq!(busy.status, StatusCode::TOO_MANY_REQUESTS, "{}", busy.body);
    assert!(busy.headers.contains_key(RETRY_AFTER));
    assert_eq!(
        send(laptop_token).await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    drop(phone_send);
    assert_eq!(
        send(phone_token).await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

/// 当前变更日志头（长轮询从这里开始等）。
async fn change_log_head(h: &Harness, token: &str) -> i64 {
    let first = h.get("/v1/changes?since=0&wait=0", token).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    serde_json::from_value::<ChangeBatch>(first.body)
        .unwrap()
        .next
}

/// 回归（低危 9）：经接口吊销设备后，这台设备挂着的长轮询立即结束并返回 401，不用等到超时；
/// 别的设备的长轮询不受影响，继续挂着。
#[tokio::test]
async fn revoking_a_device_ends_its_waiting_long_poll_at_once() {
    let h = Harness::new();
    let admin = h.pair(&[Scope::Admin], None).await;
    let phone = h.pair(&[Scope::Read], None).await;
    let laptop = h.pair(&[Scope::Read], None).await;
    let head = change_log_head(&h, phone.token.expose()).await;
    let limit = &h.state.limits.long_poll;

    let phone_poll = spawn_long_poll(&h, phone.token.expose(), head);
    let laptop_poll = spawn_long_poll(&h, laptop.token.expose(), head);
    assert!(
        eventually(|| limit.in_use() == 2).await,
        "两个长轮询应挂在服务器上"
    );
    // 让两个长轮询都进入等待（第一次查库已经做完）。
    tokio::time::sleep(Duration::from_millis(200)).await;

    let revoked = h
        .delete(
            &format!("/v1/admin/devices/{}", phone.device_id),
            admin.token.expose(),
        )
        .await;
    assert_eq!(revoked.status, StatusCode::NO_CONTENT, "{}", revoked.body);

    // 长轮询每 5 秒才自查一次：3 秒内结束说明是吊销叫醒的。
    let status = tokio::time::timeout(Duration::from_secs(3), phone_poll)
        .await
        .expect("吊销后挂着的长轮询应立即结束")
        .unwrap();
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!laptop_poll.is_finished(), "别的设备的长轮询应继续挂着");
    laptop_poll.abort();
}

/// 回归（低危 9）：设备在另一个进程里被吊销（命令行直接改库，本进程收不到吊销通知）后，
/// 挂着的长轮询被新数据叫醒时也不能把数据发给它，而是返回 401。
#[tokio::test]
async fn revoked_device_gets_no_data_from_a_waiting_long_poll() {
    let h = Harness::new();
    let phone = h.pair(&[Scope::Read], None).await;
    let head = change_log_head(&h, phone.token.expose()).await;
    let phone_poll = spawn_long_poll(&h, phone.token.expose(), head);
    assert!(eventually(|| h.state.limits.long_poll.in_use() == 1).await);
    tokio::time::sleep(Duration::from_millis(200)).await;

    // 命令行吊销：直接改库，不经接口。
    h.state
        .lock_db()
        .revoke_device(&phone.device_id, now_unix())
        .unwrap();
    // 同步引擎随后写入这台设备本来能看到的新文件夹，并通知长轮询。
    h.state
        .with_mail_blocking(|store| {
            let account = serde_json::from_value(json!({
                "id": 0,
                "display_name": "我",
                "email": "me@example.com",
                "login": "me@example.com",
                "imap": {"host": "imap.example.com", "port": 993, "security": "Tls"},
                "smtp": {"host": "smtp.example.com", "port": 465, "security": "Tls"},
                "auth": "Password",
                "signature": ""
            }))?;
            let account = store.add_account(&account)?;
            let inbox = Folder {
                id: 0,
                account_id: account.id,
                path: "INBOX".into(),
                delimiter: Some('/'),
                role: FolderRole::Inbox,
                selectable: true,
                unread: 0,
                total: 0,
            };
            store.upsert_folder(&inbox, Some(1), Some(1))?;
            Ok(())
        })
        .await
        .unwrap();
    h.state.hub.notify_changed();

    let status = tokio::time::timeout(Duration::from_secs(3), phone_poll)
        .await
        .expect("长轮询被新数据叫醒后应立即返回")
        .unwrap();
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "已吊销的设备不能拿到吊销之后的新数据"
    );
}
