//! 共享 TLS 根证书加载（内置 webpki-roots + 系统根证书库）、证书指纹固定与 TCP keepalive 配置。
//!
//! - 在 Windows 上通过 CryptoAPI 读取系统 `"ROOT"` 证书存储，使企业代理、自建 CA 与私有邮箱证书开箱即用；
//! - 支持 `SSL_CERT_FILE` 环境变量追加 PEM 格式根证书；
//! - 统一为 IMAP / SMTP / OAuth2 / 远程图片下载提供一致的 TLS 配置与 TCP keepalive 参数；
//! - 只有 IP、使用自签名证书的邮件中转服务器，按配对链接里的证书指纹（[`CertPin`]）固定校验，
//!   见 [`pinned_tls_config`]。

use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, OtherError, RootCertStore,
    SignatureScheme,
};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use socket2::{SockRef, TcpKeepalive};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

/// 获取全局共享的 rustls `ClientConfig`（合并内置 Mozilla 根证书与系统信任根证书）。
pub fn shared_tls_config() -> Result<Arc<ClientConfig>> {
    static CACHE: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    if let Some(cfg) = CACHE.get() {
        return Ok(Arc::clone(cfg));
    }
    let cfg = Arc::new(build_tls_config()?);
    let _ = CACHE.set(Arc::clone(&cfg));
    Ok(cfg)
}

/// 获取基于系统与内置根证书的异步 [`TlsConnector`]。
pub fn tls_connector() -> Result<TlsConnector> {
    Ok(TlsConnector::from(shared_tls_config()?))
}

fn build_tls_config() -> Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    let added_native = load_system_root_certs(&mut roots);
    if added_native > 0 {
        log::debug!("已从系统证书库加载 {added_native} 张根证书");
    }

    if let Some(cert_file) = std::env::var_os("SSL_CERT_FILE").filter(|v| !v.is_empty()) {
        match std::fs::read_to_string(&cert_file) {
            Ok(pem) => {
                let n = load_pem_certs(&pem, &mut roots);
                log::debug!("已从 SSL_CERT_FILE 加载 {n} 张根证书");
            }
            Err(err) => {
                log::warn!("读取 SSL_CERT_FILE（{cert_file:?}）失败：{err}");
            }
        }
    }

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow!("初始化 TLS 协议版本失败：{e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth()
        .pipe_ok()
}

trait PipeOk: Sized {
    fn pipe_ok(self) -> Result<Self> {
        Ok(self)
    }
}
impl PipeOk for ClientConfig {}

/// 服务器证书指纹：终端证书 DER 编码的 SHA-256。
///
/// 只有 IP、使用自签名证书的邮件中转服务器，由配对链接带上指纹，客户端据此固定校验。
/// 文本形式统一为小写的 `sha256:<64 位十六进制>`；解析时兼容大写、`AB:CD:…` 冒号分隔，
/// 也接受省略 `sha256:` 前缀的 64 位十六进制。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct CertPin([u8; 32]);

impl CertPin {
    /// 文本形式的前缀。
    pub const PREFIX: &'static str = "sha256:";

    /// 由 SHA-256 摘要构造。
    pub const fn from_sha256(digest: [u8; 32]) -> Self {
        Self(digest)
    }

    /// 计算证书 DER 编码的指纹。
    pub fn of_der(der: &[u8]) -> Self {
        let digest = ring::digest::digest(&ring::digest::SHA256, der);
        let mut out = [0u8; 32];
        out.copy_from_slice(digest.as_ref());
        Self(out)
    }

    /// 解析 `sha256:<hex>` 文本，格式不对时返回中文错误。
    pub fn parse(text: &str) -> Result<Self> {
        let trimmed = text.trim();
        let hex = match trimmed.get(..Self::PREFIX.len()) {
            Some(prefix) if prefix.eq_ignore_ascii_case(Self::PREFIX) => {
                &trimmed[Self::PREFIX.len()..]
            }
            _ => trimmed,
        };
        let mut out = [0u8; 32];
        let mut nibbles = 0usize;
        for ch in hex.chars() {
            if ch == ':' {
                continue;
            }
            let Some(value) = ch.to_digit(16) else {
                bail!("证书指纹格式无效：应为 sha256: 后接 64 位十六进制（可用冒号分隔）");
            };
            if nibbles >= 64 {
                bail!("证书指纹长度不对：SHA-256 指纹应为 64 位十六进制");
            }
            let byte = &mut out[nibbles / 2];
            *byte = (*byte << 4) | value as u8;
            nibbles += 1;
        }
        if nibbles != 64 {
            bail!("证书指纹长度不对：SHA-256 指纹应为 64 位十六进制");
        }
        Ok(Self(out))
    }

    /// 原始摘要字节。
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// 证书 DER 编码的指纹是否与本指纹一致。
    pub fn matches_der(&self, der: &[u8]) -> bool {
        Self::of_der(der) == *self
    }
}

impl fmt::Display for CertPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(Self::PREFIX)?;
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for CertPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CertPin({self})")
    }
}

impl FromStr for CertPin {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

/// 服务器证书指纹与固定值不一致（握手阶段由指纹校验器返回）。
///
/// 说明服务器换了证书，或者连接被中间人劫持；界面据此提示「服务器证书已变化」，不能当普通网络错误重试。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("服务器证书已变化：当前指纹 {actual} 与记录的 {expected} 不一致")]
pub struct CertPinMismatch {
    /// 配对时记录的指纹。
    pub expected: CertPin,
    /// 服务器这次出示的证书指纹。
    pub actual: CertPin,
}

/// 按证书指纹生成客户端 TLS 配置：服务器终端证书 DER 的 SHA-256 等于 `pin` 才放行。
///
/// 不校验 CA 链、主机名和有效期（指纹本身就是信任锚），握手签名仍按 crypto provider 正常校验，
/// 证明对端确实持有该证书的私钥。指纹不符时握手失败，错误链里带 [`CertPinMismatch`]，
/// 可用 [`find_cert_pin_mismatch`] 识别。
pub fn pinned_tls_config(pin: &CertPin) -> Result<Arc<ClientConfig>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(PinnedCertVerifier {
        pin: *pin,
        provider: Arc::clone(&provider),
    });
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| anyhow!("初始化 TLS 协议版本失败：{e}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// 证书指纹校验器：只比对终端证书指纹，签名校验交给 crypto provider。
#[derive(Debug)]
struct PinnedCertVerifier {
    pin: CertPin,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let actual = CertPin::of_der(end_entity.as_ref());
        if actual == self.pin {
            return Ok(ServerCertVerified::assertion());
        }
        let mismatch = CertPinMismatch {
            expected: self.pin,
            actual,
        };
        log::warn!("{mismatch}");
        Err(rustls::Error::InvalidCertificate(CertificateError::Other(
            OtherError(Arc::new(mismatch)),
        )))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// 在错误链里查找 rustls 错误（包括被 tokio-rustls 包进 `std::io::Error` 的握手错误）。
pub fn find_tls_error(err: &anyhow::Error) -> Option<&rustls::Error> {
    err.chain().find_map(|e| {
        e.downcast_ref::<rustls::Error>().or_else(|| {
            e.downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::get_ref)
                .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        })
    })
}

/// 在错误链里查找证书指纹不匹配错误；找到说明服务器证书已变化，不是普通网络错误。
pub fn find_cert_pin_mismatch(err: &anyhow::Error) -> Option<&CertPinMismatch> {
    if let Some(found) = err
        .chain()
        .find_map(|e| e.downcast_ref::<CertPinMismatch>())
    {
        return Some(found);
    }
    match find_tls_error(err)? {
        rustls::Error::InvalidCertificate(CertificateError::Other(other)) => {
            other.0.downcast_ref::<CertPinMismatch>()
        }
        _ => None,
    }
}

/// 为 TCP 连接开启操作系统级 keepalive，加速检测半开连接、NAT 断开与休眠断网。
pub fn configure_tcp_keepalive(stream: &TcpStream) {
    let sock = SockRef::from(stream);
    let ka = TcpKeepalive::new()
        .with_time(Duration::from_secs(30))
        .with_interval(Duration::from_secs(10));
    if let Err(err) = sock.set_tcp_keepalive(&ka) {
        log::debug!("设置 TCP keepalive 失败：{err}");
    }
}

fn load_pem_certs(pem: &str, roots: &mut RootCertStore) -> usize {
    let mut added = 0usize;
    let mut in_block = false;
    let mut b64 = String::new();
    for line in pem.lines() {
        let trimmed = line.trim();
        if trimmed == "-----BEGIN CERTIFICATE-----" {
            in_block = true;
            b64.clear();
            continue;
        }
        if trimmed == "-----END CERTIFICATE-----" {
            in_block = false;
            if let Ok(der) = STANDARD.decode(b64.as_bytes())
                && roots.add(CertificateDer::from(der)).is_ok()
            {
                added += 1;
            }
            b64.clear();
            continue;
        }
        if in_block {
            b64.push_str(trimmed);
        }
    }
    added
}

#[cfg(windows)]
fn load_system_root_certs(roots: &mut RootCertStore) -> usize {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;

    use windows_sys::Win32::Security::Cryptography::{
        CERT_CONTEXT, CertCloseStore, CertEnumCertificatesInStore, CertOpenSystemStoreW,
    };

    let store_name: Vec<u16> = OsStr::new("ROOT").encode_wide().chain(Some(0)).collect();
    let store = unsafe { CertOpenSystemStoreW(0, store_name.as_ptr()) };
    if store.is_null() {
        log::debug!(
            "打开 Windows 系统 ROOT 证书库失败：{}",
            std::io::Error::last_os_error()
        );
        return 0;
    }

    let mut added = 0usize;
    let mut ctx: *const CERT_CONTEXT = null_mut();
    loop {
        ctx = unsafe { CertEnumCertificatesInStore(store, ctx) };
        if ctx.is_null() {
            break;
        }
        let cert = unsafe { &*ctx };
        if !cert.pbCertEncoded.is_null() && cert.cbCertEncoded > 0 {
            let der = unsafe {
                std::slice::from_raw_parts(cert.pbCertEncoded, cert.cbCertEncoded as usize)
            };
            if roots.add(CertificateDer::from(der.to_vec())).is_ok() {
                added += 1;
            }
        }
    }
    unsafe {
        CertCloseStore(store, 0);
    }
    added
}

#[cfg(not(windows))]
fn load_system_root_certs(roots: &mut RootCertStore) -> usize {
    let mut added = 0usize;
    for path in [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/cert.pem",
    ] {
        if let Ok(pem) = std::fs::read_to_string(path) {
            added += load_pem_certs(&pem, roots);
            if added > 0 {
                break;
            }
        }
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_config_initializes_with_roots() {
        let cfg = shared_tls_config().unwrap();
        assert!(Arc::strong_count(&cfg) >= 1);
    }

    /// SHA-256("abc")，FIPS 180-2 附录给出的标准值。
    const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn cert_pin_parses_compatible_forms_and_formats_canonically() {
        let canonical = format!("sha256:{ABC_SHA256}");
        let pin = CertPin::parse(&canonical).unwrap();
        assert_eq!(pin, CertPin::of_der(b"abc"));
        assert_eq!(pin.to_string(), canonical);
        assert_eq!(format!("{pin:?}"), format!("CertPin({canonical})"));

        // 大写前缀与大写 hex
        let upper = format!("SHA256:{}", ABC_SHA256.to_ascii_uppercase());
        assert_eq!(CertPin::parse(&upper).unwrap(), pin);
        // openssl 风格的冒号分隔，前后空白
        let colon = ABC_SHA256
            .as_bytes()
            .chunks(2)
            .map(|c| std::str::from_utf8(c).unwrap().to_ascii_uppercase())
            .collect::<Vec<_>>()
            .join(":");
        assert_eq!(CertPin::parse(&format!("  sha256:{colon}\n")).unwrap(), pin);
        // 省略前缀
        assert_eq!(ABC_SHA256.parse::<CertPin>().unwrap(), pin);
        assert!(pin.matches_der(b"abc"));
        assert!(!pin.matches_der(b"abd"));
    }

    #[test]
    fn cert_pin_rejects_malformed_input() {
        let cases = [
            String::new(),
            "sha256:".to_owned(),
            "sha256:abcd".to_owned(),
            format!("sha256:{ABC_SHA256}00"),
            format!("sha1:{ABC_SHA256}"),
            format!("sha256:{}zz", &ABC_SHA256[..62]),
            "sha256:中文".to_owned(),
        ];
        for bad in &cases {
            let err = CertPin::parse(bad).unwrap_err().to_string();
            assert!(err.starts_with("证书指纹"), "{bad:?} → {err}");
        }
    }

    #[test]
    fn finds_pin_mismatch_wrapped_like_tokio_rustls() {
        let mismatch = CertPinMismatch {
            expected: CertPin::from_sha256([1; 32]),
            actual: CertPin::from_sha256([2; 32]),
        };
        // tokio-rustls 把握手错误包成 io::Error(InvalidData)，http_client 再加上下文。
        let tls_err = rustls::Error::InvalidCertificate(CertificateError::Other(OtherError(
            Arc::new(mismatch.clone()),
        )));
        let io_err = std::io::Error::new(std::io::ErrorKind::InvalidData, tls_err);
        let err = anyhow::Error::new(io_err).context("TLS 握手失败");
        assert_eq!(find_cert_pin_mismatch(&err), Some(&mismatch));
        assert!(matches!(
            find_tls_error(&err),
            Some(rustls::Error::InvalidCertificate(_))
        ));

        let other = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer),
        ));
        assert_eq!(find_cert_pin_mismatch(&other), None);
        assert_eq!(find_cert_pin_mismatch(&anyhow!("连接被拒绝")), None);
    }

    #[test]
    fn pinned_config_builds() {
        let cfg = pinned_tls_config(&CertPin::of_der(b"abc")).unwrap();
        assert!(cfg.alpn_protocols.is_empty());
    }
}
