//! 正文引用的子资源：`cid:` 内嵌图片、`data:` URL、远程图片。
//!
//! Blitz 通过 [`NetProvider`] 取图片、样式表、字体。邮件客户端不能像浏览器那样
//! 放开取：远程资源会暴露“已读”和 IP，默认一律拦截，只记个数，界面据此提示
//! “显示远程图片”。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use blitz_traits::net::{Bytes, NetHandler, NetProvider, Request};

/// 远程资源的下载器，由调用方提供（例如跑在后台线程池里的 HTTP 客户端）。
///
/// 下载完成后调用 `done`：成功给字节，失败给原因。`done` 可以在任意线程调用。
pub trait RemoteFetcher: Send + Sync + 'static {
    fn fetch(&self, url: &str, done: Box<dyn FnOnce(Result<Vec<u8>, String>) + Send>);
}

/// 一封邮件正文可用的资源，以及远程资源的放行策略。
pub struct Resources {
    /// Content-ID（去掉尖括号、转小写）→ 内容。
    inline: HashMap<String, Bytes>,
    remote: Option<Arc<dyn RemoteFetcher>>,
    blocked: AtomicUsize,
}

impl Resources {
    /// 不放行任何远程资源。
    pub fn new() -> Resources {
        Resources {
            inline: HashMap::new(),
            remote: None,
            blocked: AtomicUsize::new(0),
        }
    }

    /// 加入一个内嵌资源。`content_id` 带不带尖括号都可以。
    pub fn with_inline(mut self, content_id: &str, bytes: impl Into<Bytes>) -> Resources {
        self.inline.insert(normalize_cid(content_id), bytes.into());
        self
    }

    /// 放行远程资源，用 `fetcher` 下载。
    pub fn allow_remote(mut self, fetcher: Arc<dyn RemoteFetcher>) -> Resources {
        self.remote = Some(fetcher);
        self
    }

    /// 被拦截的远程请求数。
    pub fn blocked_remote(&self) -> usize {
        self.blocked.load(Ordering::Relaxed)
    }
}

impl Default for Resources {
    fn default() -> Self {
        Resources::new()
    }
}

fn normalize_cid(cid: &str) -> String {
    let cid = cid.trim();
    let cid = cid.strip_prefix('<').unwrap_or(cid);
    let cid = cid.strip_suffix('>').unwrap_or(cid);
    cid.to_ascii_lowercase()
}

/// 把 [`Resources`] 接到 Blitz 上。
pub(crate) struct MailNetProvider {
    pub(crate) resources: Arc<Resources>,
}

impl NetProvider for MailNetProvider {
    fn fetch(&self, _doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        let url = request.url.to_string();
        match request.url.scheme() {
            "cid" => {
                // `cid:` 后面是百分号编码的 Content-ID（RFC 2392）。
                let raw = &url["cid:".len()..];
                let cid = percent_decode(raw);
                match self.resources.inline.get(&normalize_cid(&cid)) {
                    Some(bytes) => handler.bytes(url, bytes.clone()),
                    None => handler.error(url, format!("没有 Content-ID 为 {cid} 的内嵌资源")),
                }
            }
            "data" => match decode_data_url(&url) {
                Some(bytes) => handler.bytes(url, Bytes::from(bytes)),
                None => handler.error(url, "data: URL 无法解码".to_owned()),
            },
            "http" | "https" => match &self.resources.remote {
                Some(fetcher) => {
                    let resolved = url.clone();
                    fetcher.fetch(
                        &url,
                        Box::new(move |result| match result {
                            Ok(bytes) => handler.bytes(resolved, Bytes::from(bytes)),
                            Err(error) => handler.error(resolved, error),
                        }),
                    );
                }
                None => {
                    self.resources.blocked.fetch_add(1, Ordering::Relaxed);
                    handler.error(url, "远程资源已拦截".to_owned());
                }
            },
            // file:、about: 等：邮件正文无权访问本机文件。
            other => handler.error(url, format!("不支持的协议 {other}:")),
        }
    }
}

fn decode_data_url(url: &str) -> Option<Vec<u8>> {
    let parsed = data_url::DataUrl::process(url).ok()?;
    let (body, _fragment) = parsed.decode_to_vec().ok()?;
    Some(body)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(value) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cid_is_normalized() {
        assert_eq!(normalize_cid("<Logo@Mail>"), "logo@mail");
        assert_eq!(percent_decode("logo%40mail"), "logo@mail");
        assert_eq!(percent_decode("100%"), "100%");
    }

    #[test]
    fn data_url_decodes_base64() {
        assert_eq!(
            decode_data_url("data:text/plain;base64,5L2g5aW9").unwrap(),
            "你好".as_bytes()
        );
    }
}
