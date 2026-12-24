//! 暴露给 Dart 的接口（flutter_rust_bridge 扫描本模块）。改了这里要重新生成绑定：
//! 在 `mobile/` 下执行 `flutter_rust_bridge_codegen generate`，再在 `mobile/rust/` 下 `cargo fmt`
//! （生成的 `frb_generated.rs` 按 2021 风格排 import，本 crate 是 edition 2024）。
//!
//! - 函数都是阻塞的普通函数，由 flutter_rust_bridge 的线程池执行（普通 OS 线程，不在 tokio 运行时里，所以内部可以用
//!   mail-core 的 `*_blocking` / `block_on`；不要改成 `async fn`，那样会跑在 frb 的 tokio 运行时里），Dart 侧是 `Future`，
//!   不会卡住界面线程；
//! - 错误一律是面向用户的中文 `String`（来自 mail-core，与桌面端的提示一致），Dart 侧收到的是异常；
//! - 除 `app::init_app` 和 `update` 模块外，调用任何函数前都要先 `app::init(数据目录)`。

pub mod accounts;
pub mod app;
pub mod attachments;
pub mod compose;
pub mod diagnostics;
pub mod mailbox;
pub mod models;
pub mod reader;
pub mod servers;
pub mod update;
