//! 真实监听端口的端到端测试：
//! - 自签名证书 + 客户端真实链路：`mail-server pair` 生成的链接经 `PairLink::parse` 读回，
//!   `RelayTransport` 按指纹固定校验证书，完成配对并调用 `/v1/info`；
//! - 握手失败不影响服务、指纹不符被客户端拒绝、吊销后 401；
//! - 明文 HTTP 模式。

use std::path::Path;
use std::time::Duration;

use mail_core::relay::pair_link::PairLink;
use mail_core::relay::proto::{Info, PairRequest, PairResponse, Scope, Secret, endpoint};
use mail_core::relay::transport::{RelayError, RelayTransport};
use mail_core::tls::CertPin;
use mail_server::api::{AppConfig, AppState};
use mail_server::db::{PairingGrant, ServerDb};
use mail_server::paths::ServerPaths;
use mail_server::{now_unix, pairing, server, tls};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

const TIMEOUT: Duration = Duration::from_secs(10);

fn state(dir: &Path) -> AppState {
    AppState::new(
        AppConfig {
            paths: ServerPaths::new(dir),
            server_name: "端到端".into(),
            trust_forwarded: false,
        },
        ServerDb::open_in_memory().unwrap(),
    )
    .unwrap()
}

async fn http_get<S>(stream: &mut S, path: &str) -> String
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf).into_owned()
}

#[tokio::test]
async fn client_pairs_over_pinned_tls_using_generated_link() {
    let dir = tempfile::tempdir().unwrap();
    let paths = ServerPaths::new(dir.path());
    let names = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    let (pin, created) =
        tls::ensure_self_signed(&paths.self_signed_cert(), &paths.self_signed_key(), &names)
            .unwrap();
    assert!(created);
    let (chain, key) =
        tls::load_pem_files(&paths.self_signed_cert(), &paths.self_signed_key()).unwrap();
    let config = tls::server_config(chain, key).unwrap();

    let state = state(dir.path());
    let grant = PairingGrant {
        device_name: "我的手机".into(),
        scopes: vec![Scope::Read, Scope::Admin],
        allowed_accounts: None,
    };
    let issued =
        pairing::issue_code(&state.lock_db(), &grant, pairing::DEFAULT_TTL, now_unix()).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(server::run_on(
        listener,
        state.clone(),
        Some(config),
        async {
            let _ = stopped.await;
        },
    ));

    // 不走 TLS 直接发明文：握手失败，但不影响后续连接。
    let mut plain = TcpStream::connect(addr).await.unwrap();
    let garbage = http_get(&mut plain, "/v1/info").await;
    assert!(!garbage.contains("HTTP/1.1 200"));

    // 服务器生成的链接，客户端原样解析。
    let link_text =
        pairing::pairing_link(&format!("https://{addr}"), &issued.code, Some(pin)).unwrap();
    let link = PairLink::parse(&link_text).unwrap();
    assert_eq!(link.pin, Some(pin));

    // 指纹不符：客户端拒绝连接。
    let impostor = RelayTransport::new(&link.base_url, Some(CertPin::of_der(b"other")), None)
        .unwrap()
        .bypass_proxy(true);
    let err = impostor
        .get_json::<Info>(endpoint::INFO, &[], TIMEOUT)
        .await
        .unwrap_err();
    assert!(matches!(err, RelayError::CertPinMismatch { .. }), "{err:?}");

    // 按指纹固定校验，完成配对。
    let mut client = RelayTransport::new(&link.base_url, link.pin, None)
        .unwrap()
        .bypass_proxy(true);
    let paired: PairResponse = client
        .post_json(
            endpoint::PAIR,
            &PairRequest {
                code: Secret::new(link.code.clone()),
                device_name: "Pixel 9".into(),
                platform: "android".into(),
            },
            TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(paired.server_epoch, state.server_epoch);
    assert_eq!(paired.scopes, vec![Scope::Read, Scope::Admin]);

    client.set_token(Some(paired.token.expose().to_owned()));
    let info: Info = client.get_json(endpoint::INFO, &[], TIMEOUT).await.unwrap();
    assert_eq!(info.device_id, paired.device_id);
    assert_eq!(info.server_name, "端到端");

    // 配对码只能用一次。
    let again = RelayTransport::new(&link.base_url, link.pin, None)
        .unwrap()
        .bypass_proxy(true)
        .post_json::<_, PairResponse>(
            endpoint::PAIR,
            &PairRequest {
                code: Secret::new(link.code.clone()),
                device_name: String::new(),
                platform: String::new(),
            },
            TIMEOUT,
        )
        .await
        .unwrap_err();
    assert_eq!(again, RelayError::Unauthorized);

    // 吊销后立即 401。
    state
        .lock_db()
        .revoke_device(&paired.device_id, now_unix())
        .unwrap()
        .unwrap();
    let revoked = client
        .get_json::<Info>(endpoint::INFO, &[], TIMEOUT)
        .await
        .unwrap_err();
    assert_eq!(revoked, RelayError::Unauthorized);

    drop(client);
    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn plain_http_mode_serves_without_tls() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(server::run_on(listener, state(dir.path()), None, async {
        let _ = stopped.await;
    }));

    let mut stream = TcpStream::connect(addr).await.unwrap();
    let response = http_get(&mut stream, "/v1/nope").await;
    assert!(response.starts_with("HTTP/1.1 404"), "{response}");
    assert!(response.contains("\"not_found\""), "{response}");
    drop(stream);

    // 回环地址允许明文，客户端传输层也能直接用。
    let client = RelayTransport::new(&format!("http://{addr}"), None, None)
        .unwrap()
        .bypass_proxy(true);
    let err = client
        .get_json::<Info>(endpoint::INFO, &[], TIMEOUT)
        .await
        .unwrap_err();
    assert_eq!(err, RelayError::Unauthorized);

    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}
