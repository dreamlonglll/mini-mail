//! 邮件中转服务（mail-server）相关的共享定义。
//!
//! - [`proto`]：v1 接口的请求与响应结构、账户导入包格式，服务器与客户端共用；
//! - [`pair_link`]：配对链接 `minimail://pair?…` 的生成与解析；
//! - [`transport`]：客户端访问服务器的 HTTP 传输层。

pub mod pair_link;
pub mod proto;
pub mod transport;
