//! 正文引用的子资源：`cid:` 内嵌图片、`data:` URL、远程图片。
//!
//! Blitz 通过 [`NetProvider`] 取图片、样式表、字体。邮件客户端不能像浏览器那样
//! 放开取：远程资源会暴露“已读”和 IP，默认一律拦截，只记个数，界面据此提示
//! “显示远程图片”。
//!
//! 字体不管从哪来一律不要，见 [`is_font`]；样式表和 SVG 先检查上限，超了也不要。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use blitz_traits::net::{Bytes, NetHandler, NetProvider, Request};

use crate::stylesheet::CssBudget;
use crate::svg;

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

/// 内容是不是字体。只看文件头，不信 MIME 与扩展名：Blitz 自己也是按文件头认的。
///
/// 邮件自带的字体不能用：SVG 图片里的文字会选到它，而字体里的 SVG 字形由 usvg 用默认解析器解析，
/// 会把里面的 `href` 当本地或网络共享路径去读，绕过远程图片拦截。
///
/// Blitz 只解压 WOFF / WOFF2，解压器只认各自的文件头；其余原样交给 fontique，它只认 OpenType、
/// TrueType（含苹果的 `true`）和字体集。`typ1` 目前没人认，一并拦掉。
fn is_font(bytes: &[u8]) -> bool {
    const MAGIC: [&[u8; 4]; 7] = [
        b"OTTO",
        &[0, 1, 0, 0],
        b"true",
        b"typ1",
        b"ttcf",
        b"wOFF",
        b"wOF2",
    ];
    MAGIC.iter().any(|magic| bytes.starts_with(*magic))
}

/// 对一次请求的答复。
struct Reply {
    handler: Box<dyn NetHandler>,
    url: String,
    /// 请求的是样式表时为正文的样式表总量，否则为 `None`。
    stylesheet: Option<Arc<CssBudget>>,
}

impl Reply {
    fn error(self, reason: String) {
        self.handler.error(self.url, reason);
    }

    /// 检查取到的内容，再交给 Blitz；不能用的按取不到处理。
    fn bytes(self, bytes: Bytes) {
        let checked = match &self.stylesheet {
            _ if is_font(&bytes) => Err(anyhow::anyhow!("不使用邮件自带的字体")),
            Some(budget) => {
                // Stylo 按 `@charset` 等决定编码。统一转成带 BOM 的 UTF-8（BOM 优先于其他声明），
                // 保证它解析的就是这里检查过的内容。
                let css = String::from_utf8_lossy(&bytes);
                budget
                    .admit(&css)
                    .map(|()| Bytes::from(format!("\u{feff}{css}")))
            }
            None => svg::check_image(&bytes).map(|()| bytes),
        };
        match checked {
            Ok(bytes) => self.handler.bytes(self.url, bytes),
            Err(reason) => {
                log::warn!("没有采用邮件引用的资源：{reason}");
                self.error(reason.to_string());
            }
        }
    }

    /// 在 8 MB 栈（与主线程一致）的线程里交付，等它处理完。
    ///
    /// 下载完成的回调跑在后台线程上，默认只有 2 MB 栈，而 usvg 解析 SVG 是递归的：
    /// 实测嵌套约 600 层就溢出，它自己却允许 1024 层，一张远程 SVG 就能让进程退出。
    fn bytes_from_worker(self, bytes: Bytes) {
        let spawned = std::thread::Builder::new()
            .name("mail-html-resource".to_owned())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || self.bytes(bytes));
        match spawned {
            // 解析时 panic 只损失这一个资源。
            Ok(thread) => drop(thread.join()),
            Err(error) => log::warn!("无法创建资源解析线程：{error}"),
        }
    }
}

/// 把 [`Resources`] 接到 Blitz 上。
pub(crate) struct MailNetProvider {
    pub(crate) resources: Arc<Resources>,
    pub(crate) css: Arc<CssBudget>,
}

impl NetProvider for MailNetProvider {
    fn fetch(&self, _doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        let url = request.url.to_string();
        // Blitz 只在请求样式表时这样声明。
        let wants_css = request
            .headers
            .get("accept")
            .is_some_and(|accept| accept.as_bytes().starts_with(b"text/css"));
        let reply = Reply {
            handler,
            url: url.clone(),
            stylesheet: wants_css.then(|| Arc::clone(&self.css)),
        };
        match request.url.scheme() {
            "cid" => {
                // `cid:` 后面是百分号编码的 Content-ID（RFC 2392）。
                let raw = &url["cid:".len()..];
                let cid = percent_decode(raw);
                match self.resources.inline.get(&normalize_cid(&cid)) {
                    Some(bytes) => reply.bytes(bytes.clone()),
                    None => reply.error(format!("没有 Content-ID 为 {cid} 的内嵌资源")),
                }
            }
            "data" => match decode_data_url(&url) {
                Some(bytes) => reply.bytes(Bytes::from(bytes)),
                None => reply.error("data: URL 无法解码".to_owned()),
            },
            "http" | "https" => match &self.resources.remote {
                Some(fetcher) => fetcher.fetch(
                    &url,
                    Box::new(move |result| match result {
                        Ok(bytes) => reply.bytes_from_worker(Bytes::from(bytes)),
                        Err(error) => reply.error(error),
                    }),
                ),
                None => {
                    self.resources.blocked.fetch_add(1, Ordering::Relaxed);
                    reply.error("远程资源已拦截".to_owned());
                }
            },
            // file:、about: 等：邮件正文无权访问本机文件。
            other => reply.error(format!("不支持的协议 {other}:")),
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
    use std::sync::Mutex;

    use blitz_traits::net::Url;

    use crate::{Appearance, HtmlView};

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\0";

    /// 各种字体的文件头加占位字节。
    fn fonts() -> Vec<Vec<u8>> {
        [
            b"OTTO",
            b"\0\x01\0\0",
            b"true",
            b"typ1",
            b"ttcf",
            b"wOFF",
            b"wOF2",
        ]
        .into_iter()
        .map(|magic| [magic.as_slice(), &[0; 60]].concat())
        .collect()
    }

    /// 立即把固定内容交回去的下载器。
    struct FixedFetcher(Vec<u8>);

    impl RemoteFetcher for FixedFetcher {
        fn fetch(&self, _url: &str, done: Box<dyn FnOnce(Result<Vec<u8>, String>) + Send>) {
            done(Ok(self.0.clone()));
        }
    }

    type Fetched = Result<Vec<u8>, String>;

    /// 记下 Blitz 那一侧收到的是内容还是失败。
    struct Recorder(Arc<Mutex<Vec<Fetched>>>);

    impl NetHandler for Recorder {
        fn bytes(self: Box<Self>, _url: String, bytes: Bytes) {
            self.0.lock().unwrap().push(Ok(bytes.to_vec()));
        }

        fn error(self: Box<Self>, _url: String, error: String) {
            self.0.lock().unwrap().push(Err(error));
        }
    }

    /// 取一个地址，返回交给 Blitz 的结果；必须恰好回应一次，否则 Blitz 会一直等。
    fn fetch(resources: Resources, url: &str) -> Fetched {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let provider = MailNetProvider {
            resources: Arc::new(resources),
            css: Arc::default(),
        };
        provider.fetch(
            0,
            Request::get(Url::parse(url).unwrap()),
            Box::new(Recorder(Arc::clone(&seen))),
        );
        let mut seen = std::mem::take(&mut *seen.lock().unwrap());
        assert_eq!(seen.len(), 1, "{url}");
        seen.remove(0)
    }

    fn data_url(mime: &str, bytes: &[u8]) -> String {
        let hex: String = bytes.iter().map(|b| format!("%{b:02x}")).collect();
        format!("data:{mime},{hex}")
    }

    #[test]
    fn inline_fonts_are_refused_and_images_pass() {
        let get = |bytes: &[u8]| {
            fetch(
                Resources::new().with_inline("x@mail", bytes.to_vec()),
                "cid:x@mail",
            )
        };
        for font in fonts() {
            assert!(get(&font).is_err(), "{:?}", &font[..4]);
        }
        assert_eq!(get(PNG).unwrap(), PNG);
        assert_eq!(get(b"p{color:red}").unwrap(), b"p{color:red}");
    }

    #[test]
    fn data_url_fonts_are_refused_and_images_pass() {
        // 谎报 MIME 也拦得住。
        for mime in ["font/woff2", "image/png", "text/plain"] {
            for font in fonts() {
                let result = fetch(Resources::new(), &data_url(mime, &font));
                assert!(result.is_err(), "{mime} {:?}", &font[..4]);
            }
        }
        let image = fetch(Resources::new(), &data_url("image/png", PNG));
        assert_eq!(image.unwrap(), PNG);
    }

    #[test]
    fn remote_fonts_are_refused_and_images_pass() {
        let get = |bytes: &[u8]| {
            let fetcher = Arc::new(FixedFetcher(bytes.to_vec()));
            fetch(
                Resources::new().allow_remote(fetcher),
                "https://img.example/logo.png",
            )
        };
        for font in fonts() {
            assert!(get(&font).is_err(), "{:?}", &font[..4]);
        }
        assert_eq!(get(PNG).unwrap(), PNG);
    }

    /// 收到内容时占用 3 MB 栈：留在下载线程上（测试线程同样是 2 MB）就会溢出。
    struct StackHungry;

    impl NetHandler for StackHungry {
        fn bytes(self: Box<Self>, _url: String, _bytes: Bytes) {
            // 按引用传：按值传在 debug 版里会再复制一份，占用就不止 3 MB 了。
            let buffer = [1_u8; 3 * 1024 * 1024];
            std::hint::black_box(&buffer);
        }
    }

    #[test]
    fn remote_content_is_parsed_on_a_large_stack() {
        let fetcher = Arc::new(FixedFetcher(PNG.to_vec()));
        MailNetProvider {
            resources: Arc::new(Resources::new().allow_remote(fetcher)),
            css: Arc::default(),
        }
        .fetch(
            0,
            Request::get(Url::parse("https://img.example/deep.svg").unwrap()),
            Box::new(StackHungry),
        );
    }

    /// 按 Blitz 请求样式表的方式取。
    fn stylesheet_request(url: &str) -> Request {
        let mut request = Request::get(Url::parse(url).unwrap());
        request
            .headers
            .insert("accept", "text/css,*/*;q=0.1".parse().unwrap());
        request
    }

    #[test]
    fn harmful_stylesheets_are_refused_wherever_they_come_from() {
        let chain: String = (0..5000)
            .map(|i| format!("--v{i}:var(--v{});", i + 1))
            .collect();
        let bad = format!("p{{{chain}}}").into_bytes();
        // 声明成别的编码，解析时也得按检查过的来。
        let good = "@charset \"gbk\";p{font-family:\"微软雅黑\"}";
        for (url, css) in [
            ("cid:x@mail", &bad[..]),
            ("https://a.example/x.css", &bad),
            ("cid:x@mail", good.as_bytes()),
            ("https://a.example/x.css", good.as_bytes()),
        ] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            MailNetProvider {
                resources: Arc::new(
                    Resources::new()
                        .with_inline("x@mail", css.to_vec())
                        .allow_remote(Arc::new(FixedFetcher(css.to_vec()))),
                ),
                css: Arc::default(),
            }
            .fetch(
                0,
                stylesheet_request(url),
                Box::new(Recorder(Arc::clone(&seen))),
            );
            let got = seen.lock().unwrap().pop().unwrap();
            if css == bad {
                assert!(got.is_err(), "{url}");
            } else {
                assert_eq!(
                    got.unwrap(),
                    format!("\u{feff}{good}").into_bytes(),
                    "{url}"
                );
            }
        }
    }

    #[test]
    fn mail_with_font_face_still_lays_out() {
        let font = &fonts()[0];
        let html = format!(
            r#"<html><head>
            <link rel="stylesheet" href="{}">
            <link rel="stylesheet" href="cid:font@mail">
            <style>
            @font-face {{ font-family: A; src: url("cid:font@mail"); }}
            @font-face {{ font-family: B; src: url("{}") format("opentype"); }}
            @font-face {{ font-family: C; src: url("https://f.example/c.woff2") format("woff2"); }}
            </style></head>
            <body style="font-family:A,B,C">正文 Body <b style="font-family:C">粗体</b></body></html>"#,
            data_url(
                "text/css",
                b"@font-face{font-family:D;src:url(cid:font@mail)} b{display:block;height:200px}"
            ),
            data_url("font/otf", font),
        );
        let resources = Resources::new()
            .with_inline("font@mail", font.clone())
            .allow_remote(Arc::new(FixedFetcher(fonts()[6].clone())));
        let mut view =
            HtmlView::new(&html, Arc::new(resources), 320.0, 1.0, Appearance::Light).unwrap();
        // 外链样式表里的高度生效，说明没有卡在等资源上。
        assert!(view.content_height() > 200.0);
        let pixels = view.render(0.0, 60.0);
        let (rgba, _) = pixels.rgba.as_chunks::<4>();
        assert!(rgba.iter().any(|p| p[0] < 80), "应当用系统字体画出文字");
    }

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
