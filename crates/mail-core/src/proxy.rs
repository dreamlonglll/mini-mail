//! HTTP 代理探测（环境变量与 Windows 系统代理）及 HTTP `CONNECT` 隧道建立。
//!
//! 供在线更新（`update`）与 OAuth2 令牌请求（`oauth`）共用，避免在未开启 TUN 模式时无法经系统代理访问外网端点。

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const MAX_PROXY_HEADER_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HttpProxy {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) basic_auth: Option<String>,
}

/// 解析目标主机应当使用的 HTTP 代理（环境变量优先，Windows 上回退读取系统代理设置）。
pub(crate) fn detect_http_proxy(host: &str, https: bool) -> Option<HttpProxy> {
    if is_loopback_host(host) {
        return None;
    }
    let env_no_proxy = std::env::var("NO_PROXY")
        .or_else(|_| std::env::var("no_proxy"))
        .ok();
    if let Some(no_proxy) = env_no_proxy.as_deref()
        && host_matches_bypass_list(host, no_proxy)
    {
        return None;
    }
    let env_vars: &[&str] = if https {
        &["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
    } else {
        &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
    };
    for key in env_vars {
        if let Ok(raw) = std::env::var(key)
            && !raw.trim().is_empty()
        {
            return parse_proxy_spec(&raw);
        }
    }
    detect_windows_system_proxy(host, https)
}

/// 经 HTTP 代理建立到 `target_host:target_port` 的 `CONNECT` 隧道。
pub(crate) async fn establish_connect_tunnel(
    tcp: &mut TcpStream,
    target_host: &str,
    target_port: u16,
    proxy: &HttpProxy,
    user_agent: &str,
) -> Result<()> {
    let authority = format!(
        "{}:{}",
        if target_host.contains(':') {
            format!("[{target_host}]")
        } else {
            target_host.to_owned()
        },
        target_port
    );
    let mut req = format!(
        "CONNECT {authority} HTTP/1.1\r\n\
         Host: {authority}\r\n\
         User-Agent: {user_agent}\r\n\
         Proxy-Connection: Keep-Alive\r\n"
    );
    if let Some(auth) = proxy.basic_auth.as_deref() {
        req.push_str(&format!("Proxy-Authorization: Basic {auth}\r\n"));
    }
    req.push_str("\r\n");
    tcp.write_all(req.as_bytes())
        .await
        .context("发送代理 CONNECT 请求失败")?;
    tcp.flush().await.context("刷新代理 CONNECT 请求失败")?;

    // 逐字节读取代理响应头，避免预读到 TLS ServerHello 字节。
    let mut header = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        if header.len() >= MAX_PROXY_HEADER_BYTES {
            bail!("代理响应头过大");
        }
        let n = tcp.read(&mut byte).await.context("读取代理响应头失败")?;
        if n == 0 {
            bail!("代理服务器提前关闭连接");
        }
        header.push(byte[0]);
        if header.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&header);
    let status_line = text.lines().next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .with_context(|| format!("代理响应无效：{status_line}"))?;
    if !(200..300).contains(&status) {
        bail!("代理隧道建立失败（HTTP {status}）");
    }
    Ok(())
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

pub(crate) fn host_matches_bypass_list(host: &str, bypass: &str) -> bool {
    let host_lc = host.to_ascii_lowercase();
    for raw in bypass.split([',', ';']) {
        let pat = raw.trim().to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        if pat == "*" {
            return true;
        }
        if pat == "<local>" && !host_lc.contains('.') {
            return true;
        }
        let pat = pat.split(':').next().unwrap_or(&pat);
        if let Some(suffix) = pat.strip_prefix("*.") {
            if host_lc == suffix || host_lc.ends_with(&format!(".{suffix}")) {
                return true;
            }
        } else if let Some(suffix) = pat.strip_prefix('.') {
            if host_lc == suffix || host_lc.ends_with(pat) {
                return true;
            }
        } else if host_lc == pat {
            return true;
        }
    }
    false
}

pub(crate) fn parse_proxy_spec(raw: &str) -> Option<HttpProxy> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // 跳过 socks 代理（本轻量客户端仅支持 HTTP CONNECT 代理；socks 回退直连）。
    let rest = if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else if let Some(r) = trimmed.strip_prefix("https://") {
        r
    } else if trimmed.contains("://") {
        return None;
    } else {
        trimmed
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let (basic_auth, host_port) = match authority.rsplit_once('@') {
        Some((user_info, hp)) if !user_info.is_empty() => {
            let encoded = base64::engine::general_purpose::STANDARD.encode(user_info.as_bytes());
            (Some(encoded), hp)
        }
        _ => (None, authority),
    };
    let (host, port) = if let Some(inner) = host_port.strip_prefix('[') {
        let (h, tail) = inner.split_once(']')?;
        let p = tail.strip_prefix(':')?.parse::<u16>().ok()?;
        (h.to_owned(), p)
    } else {
        let (h, p) = host_port.rsplit_once(':')?;
        (h.to_owned(), p.parse::<u16>().ok()?)
    };
    if host.is_empty() {
        return None;
    }
    Some(HttpProxy {
        host,
        port,
        basic_auth,
    })
}

#[cfg(windows)]
fn detect_windows_system_proxy(host: &str, https: bool) -> Option<HttpProxy> {
    use std::ffi::{OsStr, OsString};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, REG_DWORD, REG_SZ, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
    let mut key: HKEY = null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }

    let read_dword = |name: &str| -> Option<u32> {
        let w = wide(name);
        let mut ty = 0u32;
        let mut val = 0u32;
        let mut len = std::mem::size_of::<u32>() as u32;
        let st = unsafe {
            RegQueryValueExW(
                key,
                w.as_ptr(),
                null(),
                &mut ty,
                (&mut val as *mut u32).cast(),
                &mut len,
            )
        };
        (st == ERROR_SUCCESS && ty == REG_DWORD).then_some(val)
    };

    let read_sz = |name: &str| -> Option<String> {
        let w = wide(name);
        let mut ty = 0u32;
        let mut bytes = 0u32;
        let q1 =
            unsafe { RegQueryValueExW(key, w.as_ptr(), null(), &mut ty, null_mut(), &mut bytes) };
        if q1 != ERROR_SUCCESS || ty != REG_SZ || bytes < 2 {
            return None;
        }
        let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
        let q2 = unsafe {
            RegQueryValueExW(
                key,
                w.as_ptr(),
                null(),
                &mut ty,
                buf.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if q2 != ERROR_SUCCESS {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(
            OsString::from_wide(&buf[..len])
                .to_string_lossy()
                .into_owned(),
        )
    };

    let enabled = read_dword("ProxyEnable").unwrap_or(0) != 0;
    let server = enabled.then(|| read_sz("ProxyServer")).flatten();
    let override_list = enabled.then(|| read_sz("ProxyOverride")).flatten();
    unsafe { RegCloseKey(key) };

    let server = server?;
    if let Some(bypass) = override_list.as_deref()
        && host_matches_bypass_list(host, bypass)
    {
        return None;
    }
    parse_windows_proxy_server(&server, https)
}

#[cfg(not(windows))]
fn detect_windows_system_proxy(_host: &str, _https: bool) -> Option<HttpProxy> {
    None
}

/// 解析 Windows `ProxyServer` 字符串（支持 `127.0.0.1:7890` 或 `http=127.0.0.1:7890;https=127.0.0.1:7890`）。
/// 只有 Windows 的系统代理读取与单元测试用到；其他平台不编译，免得 dead_code 警告在 CI 的 `-D warnings` 下报错。
#[cfg(any(windows, test))]
pub(crate) fn parse_windows_proxy_server(server: &str, https: bool) -> Option<HttpProxy> {
    let trimmed = server.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.contains('=') {
        return parse_proxy_spec(trimmed);
    }
    let want = if https { "https" } else { "http" };
    let mut fallback = None;
    for part in trimmed.split(';') {
        if let Some((proto, addr)) = part.trim().split_once('=') {
            let p = proto.trim().to_ascii_lowercase();
            if p == want {
                return parse_proxy_spec(addr);
            }
            if p == "http" && fallback.is_none() {
                fallback = parse_proxy_spec(addr);
            }
        }
    }
    fallback
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn proxy_spec_and_bypass_parsing() {
        assert_eq!(
            parse_windows_proxy_server("127.0.0.1:7890", true),
            Some(HttpProxy {
                host: "127.0.0.1".into(),
                port: 7890,
                basic_auth: None,
            })
        );
        assert_eq!(
            parse_windows_proxy_server("http=127.0.0.1:8080;https=127.0.0.1:8443", true),
            Some(HttpProxy {
                host: "127.0.0.1".into(),
                port: 8443,
                basic_auth: None,
            })
        );
        assert_eq!(
            parse_proxy_spec("http://alice:secret@127.0.0.1:7897"),
            Some(HttpProxy {
                host: "127.0.0.1".into(),
                port: 7897,
                basic_auth: Some(base64::engine::general_purpose::STANDARD.encode(b"alice:secret")),
            })
        );
        assert_eq!(parse_proxy_spec("socks5://127.0.0.1:1080"), None);
        assert!(host_matches_bypass_list(
            "api.github.com",
            "*.github.com;localhost"
        ));
        assert!(!host_matches_bypass_list(
            "example.com",
            "*.github.com;localhost"
        ));
        assert!(host_matches_bypass_list("intranet", "<local>"));
    }

    #[tokio::test]
    async fn establish_connect_tunnel_preserves_subsequent_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 512];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("CONNECT oauth2.googleapis.com:443 HTTP/1.1\r\n"));
            assert!(req.contains("Proxy-Authorization: Basic dXNlcjpwYXNz\r\n"));
            // 紧跟着 200 响应头吐出模拟的隧道首字节，验证逐字节读头不吞后续字节。
            sock.write_all(b"HTTP/1.1 200 Connection established\r\n\r\nHELLO")
                .await
                .unwrap();
        });

        let proxy = HttpProxy {
            host: "127.0.0.1".into(),
            port: addr.port(),
            basic_auth: Some(base64::engine::general_purpose::STANDARD.encode(b"user:pass")),
        };
        let mut tcp = TcpStream::connect(addr).await.unwrap();
        establish_connect_tunnel(
            &mut tcp,
            "oauth2.googleapis.com",
            443,
            &proxy,
            "mini-mail/0.1",
        )
        .await
        .unwrap();
        let mut tail = [0u8; 5];
        tcp.read_exact(&mut tail).await.unwrap();
        assert_eq!(&tail, b"HELLO");
    }
}
