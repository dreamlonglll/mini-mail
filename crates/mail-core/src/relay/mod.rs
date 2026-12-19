//! 邮件中转服务（mail-server）相关的共享定义与客户端。
//!
//! - [`proto`]：v1 接口的请求与响应结构、账户导入包格式，服务器与客户端共用；
//! - [`pair_link`]：配对链接 `minimail://pair?…` 的生成与解析；
//! - [`transport`]：客户端访问服务器的 HTTP 传输层；
//! - [`client`]：在传输层之上为每个 v1 接口封装一个方法的类型化客户端；
//! - [`error_text`]：把访问服务器的错误转成给用户看的文案（桌面端、手机端共用）；
//! - [`setup`]：配对、服务器与经服务器账户的管理（桌面端、手机端界面调用）；
//! - [`send`]：经服务器发信（界面调用）。
//!
//! 经服务器账户的收信、写操作回写、按需下载正文等都在同步引擎的 `server_worker` 里，见 [`crate::sync`]。

pub mod client;
pub mod error_text;
pub mod pair_link;
pub mod proto;
pub mod send;
pub mod setup;
pub mod transport;
