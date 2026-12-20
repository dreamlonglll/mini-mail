//! 诊断：冒烟入口（`lib/main_smoke.dart`）用来验证 Android 上的网络权限、rustls 与内置根证书。
//! 只做 TCP + TLS 握手并读一行 IMAP 问候语，不登录、不碰任何账户。

use std::time::{Duration, Instant};

use rustls_pki_types::ServerName;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

const STEP_TIMEOUT: Duration = Duration::from_secs(10);

/// 连到 `host:port`（直接 TLS，例如 IMAPS 993），用 mail-core 的 TLS 配置握手，返回协议版本与服务器问候语。
pub fn check_tls(host: String, port: u16) -> Result<String, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("创建异步运行时失败：{e}"))?;
    runtime.block_on(check_tls_async(host, port))
}

async fn check_tls_async(host: String, port: u16) -> Result<String, String> {
    let started = Instant::now();
    let tcp = tokio::time::timeout(STEP_TIMEOUT, TcpStream::connect((host.as_str(), port)))
        .await
        .map_err(|_| format!("连接 {host}:{port} 超时"))?
        .map_err(|e| format!("无法连接 {host}:{port}：{e}"))?;
    let connector = mail_core::tls::tls_connector().map_err(|e| format!("{e:#}"))?;
    let name = ServerName::try_from(host.clone()).map_err(|e| format!("主机名无效：{e}"))?;
    let mut tls = tokio::time::timeout(STEP_TIMEOUT, connector.connect(name, tcp))
        .await
        .map_err(|_| "TLS 握手超时".to_owned())?
        .map_err(|e| format!("TLS 握手失败：{e}"))?;
    let version = tls
        .get_ref()
        .1
        .protocol_version()
        .map_or_else(|| "未知版本".to_owned(), |v| format!("{v:?}"));
    let mut buf = [0u8; 512];
    let n = tokio::time::timeout(STEP_TIMEOUT, tls.read(&mut buf))
        .await
        .map_err(|_| "读取服务器问候语超时".to_owned())?
        .map_err(|e| format!("读取服务器问候语失败：{e}"))?;
    let greeting = String::from_utf8_lossy(&buf[..n]);
    Ok(format!(
        "{version}，{}ms，问候语：{}",
        started.elapsed().as_millis(),
        greeting.lines().next().unwrap_or("").trim()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_refused_connection() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let err = check_tls("127.0.0.1".into(), port).unwrap_err();
        assert!(err.contains("无法连接"), "{err}");
    }
}
