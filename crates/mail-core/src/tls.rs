//! 共享 TLS 根证书加载（内置 webpki-roots + 系统根证书库）与 TCP keepalive 配置。
//!
//! - 在 Windows 上通过 CryptoAPI 读取系统 `"ROOT"` 证书存储，使企业代理、自建 CA 与私有邮箱证书开箱即用；
//! - 支持 `SSL_CERT_FILE` 环境变量追加 PEM 格式根证书；
//! - 统一为 IMAP / SMTP / OAuth2 / 远程图片下载提供一致的 TLS 配置与 TCP keepalive 参数。

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Result, anyhow};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::CertificateDer;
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
}
