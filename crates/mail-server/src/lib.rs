//! mini-mail 邮件中转服务（mail-server）。
//!
//! 部署在能直连邮箱服务商的机器上 7×24 收信，经 HTTPS 给桌面端和手机端提供接口，
//! 设计见 `docs/mail-server-design.md` 第 5～8 节。
//!
//! - [`api`]：axum 路由、鉴权提取器、统一错误、共享状态与各接口的实现；
//! - [`engine`]：接入 mail-core 的同步引擎（直连模式跑服务器上的全部账户），消费它的事件；
//! - [`maildb`]：邮件数据 `mail.db`（mail-core 的 `Store`）连接池，启用变更日志；
//! - [`raw_cache`]：原始邮件磁盘缓存；[`imap_pool`]：按需下载原文用的 IMAP 连接；
//! - [`ops_tracker`]：把回写失败对应回客户端的 `op_id`；
//! - [`account_admin`]：导入 / 移除账户（管理接口与命令行共用）；
//! - [`db`]：服务器自己的 `server.db`（设备、配对码、幂等记录、元数据），与邮件数据 `mail.db` 分开；
//! - [`secret`]：设备令牌、配对码、设备 id 的生成与哈希；
//! - [`pairing`]：签发配对码、拼配对链接、终端二维码；
//! - [`rate_limit`]：按来源 IP 的失败限流；
//! - [`tls`]：自签名证书、指纹、TLS 监听；
//! - [`server`]：`serve` 命令，组装以上各部分并监听；
//! - [`cli`]：命令行。
//!
//! 接口的请求与响应结构在 `mail_core::relay::proto`，客户端共用。

pub mod account_admin;
pub mod api;
pub mod cli;
pub mod db;
pub mod engine;
pub mod imap_pool;
pub mod maildb;
pub mod ops_tracker;
pub mod pairing;
pub mod paths;
pub mod rate_limit;
pub mod raw_cache;
pub mod secret;
pub mod server;
pub mod tls;

/// 当前 Unix 时间（秒，UTC）。
pub fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}
