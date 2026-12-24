//! Mini Mail 手机版的 Rust 桥接层。
//!
//! 邮件内核全部在 `mail-core`（`crates/mail-core`，path 依赖）：同步引擎、本地库、凭据、IMAP / SMTP、MIME。
//! 这里只做这几件事：
//! - [`api`]：暴露给 Dart 的函数与类型（flutter_rust_bridge 扫描它生成 `mobile/lib/src/rust/`）
//! - `service`：门面实现，调用顺序照搬桌面端（`crates/mini-mail/src/app/*`），不依赖 flutter_rust_bridge，可单独测试
//! - `compose`：写信（新邮件、回复、转发、草稿、发送前检查与发出、往来联系人），同样是门面的一部分
//! - `servers`：邮件服务器（mail-server）的配对与管理；`background`：一轮同步与新邮件通知（后台收信）
//! - `state`：进程级门面单例
//! - `update`：检查更新、下载并校验安装包（mail-core `update`，与桌面端同一套），不依赖邮件内核
//! - `convert`：mail-core 模型与同步事件 → Dart 侧数据类型
//! - `body_html`：HTML 正文整理成交给 WebView 的文档（CSP、`cid:` 内嵌图片、链接改写）
//!
//! api 函数都是普通（阻塞）函数，由 flutter_rust_bridge 的线程池执行，Dart 侧拿到 `Future`，不会卡住界面线程；
//! 网络收发由 mail-core 的同步引擎在它自己的 tokio 运行时里完成，事件经 `StreamSink` 推给 Dart。

pub mod api;
mod background;
mod body_html;
mod compose;
mod convert;
mod frb_generated;
#[cfg(test)]
mod relay_tests;
mod servers;
mod service;
mod state;
mod update;
