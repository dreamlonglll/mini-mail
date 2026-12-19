//! 真实监听端口的端到端测试：自签名证书 TLS 握手与指纹、握手失败不影响服务、明文 HTTP 模式。

use std::path::Path;
use std::sync::Arc;

use mail_server::api::{AppConfig, AppState};
use mail_server::db::ServerDb;
use mail_server::paths::ServerPaths;
use mail_server::{server, tls};
use rustls::RootCertStore;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_rustls::TlsConnector;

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
async fn self_signed_tls_serves_api_with_matching_pin() {
    let dir = tempfile::tempdir().unwrap();
    let paths = ServerPaths::new(dir.path());
    let names = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    let (pin, created) =
        tls::ensure_self_signed(&paths.self_signed_cert(), &paths.self_signed_key(), &names)
            .unwrap();
    assert!(created);
    let (chain, key) =
        tls::load_pem_files(&paths.self_signed_cert(), &paths.self_signed_key()).unwrap();
    let leaf = chain[0].clone();
    let config = tls::server_config(chain, key).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(server::run_on(
        listener,
        state(dir.path()),
        Some(config),
        async {
            let _ = stopped.await;
        },
    ));

    // 不走 TLS 直接发明文：握手失败，但不影响后续连接。
    let mut plain = TcpStream::connect(addr).await.unwrap();
    let garbage = http_get(&mut plain, "/v1/info").await;
    assert!(!garbage.contains("HTTP/1.1 200"));

    // 客户端只信任这张自签名证书。
    let mut roots = RootCertStore::empty();
    roots.add(leaf).unwrap();
    let client_config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(client_config));
    let tcp = TcpStream::connect(addr).await.unwrap();
    let mut stream = connector
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .unwrap();

    // 握手拿到的证书与配对链接里的指纹一致。
    let presented = stream.get_ref().1.peer_certificates().unwrap()[0].clone();
    assert_eq!(tls::cert_pin(&presented), pin);

    let response = http_get(&mut stream, "/v1/info").await;
    assert!(response.starts_with("HTTP/1.1 401"), "{response}");
    assert!(response.contains("\"unauthorized\""), "{response}");
    drop(stream);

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

    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
}
