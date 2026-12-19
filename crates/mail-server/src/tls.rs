//! TLS：自签名证书的生成与指纹、PEM 证书加载、rustls 服务端配置，以及给 `axum::serve` 用的 TLS 监听器。
//!
//! 没有域名时，mail-server 首次启动生成自签名证书（ECDSA P-256），客户端固定证书指纹
//! （证书 DER 的 SHA-256，`sha256:<hex>`）；有域名时用户自带公共 CA 证书，或放在 Caddy / Nginx 后面。
//!
//! 只用 rustls 的 ring 后端，与 mail-core 的 TLS 客户端一致，不引入 aws-lc-rs。

use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use mail_core::relay::proto::format_tls_pin;
use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, KeyPair};
use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use zeroize::Zeroizing;

use crate::paths::create_private_dir;
use crate::secret;

/// 自签名证书的通用名。
const SELF_SIGNED_COMMON_NAME: &str = "mini-mail mail-server";
/// 单个 TLS 握手最长时间，防止慢速连接占着资源。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// 同时进行中的握手上限，超出的新连接直接关闭。
const MAX_CONCURRENT_HANDSHAKES: usize = 256;
/// 握手完成、等 axum 取走的连接队列长度。
const ACCEPTED_QUEUE: usize = 64;

/// 证书 DER 的 SHA-256 指纹。
pub fn cert_fingerprint(cert_der: &[u8]) -> [u8; 32] {
    secret::sha256(cert_der)
}

/// 证书指纹的展示格式：`sha256:<小写十六进制>`，与配对链接里的 `pin` 一致。
pub fn cert_pin(cert_der: &[u8]) -> String {
    format_tls_pin(&cert_fingerprint(cert_der))
}

/// 新生成的自签名证书。
pub struct SelfSignedCert {
    pub cert_pem: String,
    pub key_pem: Zeroizing<String>,
    pub cert_der: Vec<u8>,
}

/// 生成自签名证书。`names` 里能解析成 IP 的作为 IP 地址，其余作为域名写进 SAN。
pub fn generate_self_signed(names: &[String]) -> Result<SelfSignedCert> {
    let mut params = CertificateParams::new(names.to_vec()).context("证书名称无效")?;
    params
        .distinguished_name
        .push(DnType::CommonName, SELF_SIGNED_COMMON_NAME);
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let key = KeyPair::generate().context("生成证书私钥失败")?;
    let cert = params.self_signed(&key).context("签发自签名证书失败")?;
    Ok(SelfSignedCert {
        cert_pem: cert.pem(),
        key_pem: Zeroizing::new(key.serialize_pem()),
        cert_der: cert.der().to_vec(),
    })
}

/// 确保自签名证书存在：已有则原样沿用（指纹不变，已配对的客户端不受影响），没有则生成。
/// 返回证书指纹，以及这次是否新生成。
pub fn ensure_self_signed(
    cert_path: &Path,
    key_path: &Path,
    names: &[String],
) -> Result<(String, bool)> {
    match (cert_path.exists(), key_path.exists()) {
        (true, true) => {
            let (chain, _) = load_pem_files(cert_path, key_path)?;
            let leaf = chain.first().context("证书文件里没有证书")?;
            return Ok((cert_pin(leaf), false));
        }
        (false, false) => {}
        _ => bail!(
            "自签名证书文件不完整：{} 与 {} 只存在一个。请删掉剩下的那个后重启（会生成新证书，客户端需要重新配对）",
            cert_path.display(),
            key_path.display()
        ),
    }
    if let Some(dir) = cert_path.parent() {
        create_private_dir(dir)?;
    }
    let generated = generate_self_signed(names)?;
    write_private_file(key_path, generated.key_pem.as_bytes())?;
    fs::write(cert_path, generated.cert_pem.as_bytes())
        .with_context(|| format!("写入证书失败：{}", cert_path.display()))?;
    Ok((cert_pin(&generated.cert_der), true))
}

/// 读 PEM 格式的证书链与私钥。
pub fn load_pem_files(
    cert_path: &Path,
    key_path: &Path,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let cert_pem =
        fs::read(cert_path).with_context(|| format!("读取证书失败：{}", cert_path.display()))?;
    let key_pem = Zeroizing::new(
        fs::read(key_path).with_context(|| format!("读取私钥失败：{}", key_path.display()))?,
    );
    let chain = CertificateDer::pem_slice_iter(&cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| anyhow!("解析证书失败（{}）：{e}", cert_path.display()))?;
    if chain.is_empty() {
        bail!("证书文件里没有证书：{}", cert_path.display());
    }
    let key = PrivateKeyDer::from_pem_slice(&key_pem)
        .map_err(|e| anyhow!("解析私钥失败（{}）：{e}", key_path.display()))?;
    Ok((chain, key))
}

/// rustls 服务端配置：TLS 1.2 / 1.3，ALPN 只报 HTTP/1.1。
pub fn server_config(
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<Arc<ServerConfig>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("初始化 TLS 协议版本失败")?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .context("证书与私钥不匹配或格式不受支持")?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// 写只有属主可读写的文件（Unix 下 `0600`），用于私钥。
fn write_private_file(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;

    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("创建私钥文件失败：{}", path.display()))?;
    file.write_all(data)
        .and_then(|_| file.sync_all())
        .with_context(|| format!("写入私钥失败：{}", path.display()))
}

/// 给 `axum::serve` 用的 TLS 监听器。
///
/// 后台任务接受 TCP 连接，每个连接在独立任务里握手（带超时与并发上限），握手成功的连接再交给 axum，
/// 慢速或恶意的握手不会挡住其他连接。
pub struct TlsListener {
    local_addr: SocketAddr,
    accepted: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    accept_task: tokio::task::JoinHandle<()>,
}

impl TlsListener {
    /// 必须在 tokio 运行时里调用。
    pub fn new(tcp: TcpListener, config: Arc<ServerConfig>) -> io::Result<TlsListener> {
        let local_addr = tcp.local_addr()?;
        let (tx, accepted) = mpsc::channel(ACCEPTED_QUEUE);
        let accept_task = tokio::spawn(accept_loop(tcp, TlsAcceptor::from(config), tx));
        Ok(TlsListener {
            local_addr,
            accepted,
            accept_task,
        })
    }
}

impl Drop for TlsListener {
    fn drop(&mut self) {
        self.accept_task.abort();
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.accepted.recv().await {
            Some(conn) => conn,
            // 后台任务只会随监听器一起结束，走不到这里；保险起见永远挂起而不是崩溃。
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.local_addr)
    }
}

async fn accept_loop(
    tcp: TcpListener,
    acceptor: TlsAcceptor,
    tx: mpsc::Sender<(TlsStream<TcpStream>, SocketAddr)>,
) {
    let handshakes = Arc::new(Semaphore::new(MAX_CONCURRENT_HANDSHAKES));
    loop {
        let (stream, peer) = match tcp.accept().await {
            Ok(conn) => conn,
            Err(err) if is_connection_error(&err) => continue,
            Err(err) => {
                // 多半是文件描述符耗尽，稍等再试，免得空转。
                log::warn!("接受 TCP 连接失败：{err}");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let Ok(permit) = Arc::clone(&handshakes).try_acquire_owned() else {
            log::debug!("进行中的 TLS 握手过多，关闭来自 {peer} 的连接");
            continue;
        };
        let _ = stream.set_nodelay(true);
        let acceptor = acceptor.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            let _permit = permit;
            match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                Ok(Ok(tls)) => {
                    let _ = tx.send((tls, peer)).await;
                }
                Ok(Err(err)) => log::debug!("来自 {peer} 的 TLS 握手失败：{err}"),
                Err(_) => log::debug!("来自 {peer} 的 TLS 握手超时"),
            }
        });
    }
}

fn is_connection_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
mod tests {
    use mail_core::relay::proto::parse_tls_pin;

    use super::*;

    #[test]
    fn self_signed_cert_has_stable_fingerprint() {
        let generated =
            generate_self_signed(&["localhost".into(), "127.0.0.1".into(), "::1".into()]).unwrap();
        let pin = cert_pin(&generated.cert_der);
        assert!(pin.starts_with("sha256:"));
        assert_eq!(pin.len(), "sha256:".len() + 64);
        assert_eq!(
            parse_tls_pin(&pin),
            Some(cert_fingerprint(&generated.cert_der))
        );
        assert_eq!(
            cert_fingerprint(&generated.cert_der),
            secret::sha256(&generated.cert_der)
        );

        // PEM 读回来的 DER 与生成时一致，指纹相同。
        let chain = CertificateDer::pem_slice_iter(generated.cert_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(cert_pin(&chain[0]), pin);
        let key = PrivateKeyDer::from_pem_slice(generated.key_pem.as_bytes()).unwrap();
        server_config(chain, key).unwrap();
    }

    #[test]
    fn ensure_self_signed_generates_once_and_reuses() {
        let dir = tempfile::tempdir().unwrap();
        let cert = dir.path().join("tls").join("cert.pem");
        let key = dir.path().join("tls").join("key.pem");
        let names = vec!["localhost".to_string()];

        let (pin, created) = ensure_self_signed(&cert, &key, &names).unwrap();
        assert!(created);
        let (again, created) = ensure_self_signed(&cert, &key, &names).unwrap();
        assert!(!created);
        assert_eq!(again, pin);

        let (chain, key_der) = load_pem_files(&cert, &key).unwrap();
        assert_eq!(cert_pin(&chain[0]), pin);
        server_config(chain, key_der).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&key).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // 只剩一个文件时拒绝启动，免得悄悄换证书。
        fs::remove_file(&key).unwrap();
        assert!(ensure_self_signed(&cert, &key, &names).is_err());
    }

    #[test]
    fn load_pem_rejects_garbage() {
        let dir = tempfile::tempdir().unwrap();
        let cert = dir.path().join("cert.pem");
        let key = dir.path().join("key.pem");
        fs::write(&cert, "not a pem").unwrap();
        fs::write(&key, "not a pem").unwrap();
        assert!(load_pem_files(&cert, &key).is_err());
    }
}
