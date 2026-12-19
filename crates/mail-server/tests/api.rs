//! 路由测试：用 tower 的 `oneshot` 直接调用路由，不开端口。
//!
//! 来源 IP 通过在请求里放 `ConnectInfo<PeerAddr>` 模拟。

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, RETRY_AFTER};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use mail_core::model::{AccountId, AuthMethod};
use mail_core::relay::proto::{
    API_VERSION, AccountList, DeviceList, Info, PairResponse, Scope, Secret,
};
use mail_core::store::Store;
use mail_server::api::{self, AppConfig, AppState, PeerAddr};
use mail_server::db::{PairingGrant, ServerDb};
use mail_server::paths::ServerPaths;
use mail_server::{now_unix, pairing};
use serde_json::{Value, json};
use tempfile::TempDir;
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
        Harness::build(false)
    }

    fn behind_proxy() -> Harness {
        Harness::build(true)
    }

    fn build(trust_forwarded: bool) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(
            AppConfig {
                paths: ServerPaths::new(dir.path()),
                server_name: "测试服务器".into(),
                trust_forwarded,
            },
            ServerDb::open_in_memory().unwrap(),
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

    // 被限流后，就算猜中正确令牌也先被拒绝。
    let guessed = h
        .send(Method::GET, "/v1/info", attacker(phone.token.expose()))
        .await;
    assert_eq!(guessed.status, StatusCode::TOO_MANY_REQUESTS);

    // 其他来源不受影响。
    assert_eq!(
        h.get("/v1/info", phone.token.expose()).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn pairing_failures_are_rate_limited_per_ip() {
    let h = Harness::new();
    let valid = h.issue(&[Scope::Read], None);
    for guess in [
        "AAAA-AAAA",
        "BBBB-BBBB",
        "CCCC-CCCC",
        "not a code",
        "DDDD-DDDD",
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
async fn unimplemented_routes_return_501_after_auth() {
    let h = Harness::new();
    let all = h
        .pair(
            &[Scope::Read, Scope::Write, Scope::Send, Scope::Admin],
            None,
        )
        .await;
    let token = all.token.expose();
    let locator = json!({"account": 1, "folder": "INBOX", "uidvalidity": 3, "uid": 5});
    let cases = [
        (Method::GET, "/v1/changes?since=0&wait=0", None),
        (Method::POST, "/v1/messages/raw", Some(locator)),
        (
            Method::POST,
            "/v1/folders/older",
            Some(json!({"account": 1, "folder": "INBOX"})),
        ),
        (
            Method::POST,
            "/v1/search",
            Some(json!({"account": 1, "folder": "INBOX", "query": "x"})),
        ),
        (
            Method::GET,
            "/v1/proxy/image?url=https%3A%2F%2Fexample.com%2Fa.png",
            None,
        ),
        (Method::POST, "/v1/ops", Some(json!({"ops": []}))),
        (
            Method::POST,
            "/v1/send",
            Some(
                json!({"account": 1, "envelope_from": "a@b.c", "recipients": ["d@e.f"], "raw": "SGk="}),
            ),
        ),
        (
            Method::POST,
            "/v1/admin/accounts",
            Some(json!({"format": "mini-mail.account/v1", "accounts": []})),
        ),
        (Method::DELETE, "/v1/admin/accounts/1", None),
    ];
    for (method, uri, body) in cases {
        let reply = h
            .send(
                method.clone(),
                uri,
                Call {
                    token: Some(token),
                    body,
                    ..Call::default()
                },
            )
            .await;
        assert_eq!(
            reply.status,
            StatusCode::NOT_IMPLEMENTED,
            "{method} {uri}：{}",
            reply.body
        );
        assert_eq!(reply.error_code(), "not_implemented");
    }

    // 未鉴权时先报 401，而不是 501。
    let anonymous = h
        .send(Method::GET, "/v1/changes?since=0", Call::default())
        .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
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
