//! mini-mail e2e 测试用的「假邮件服务商」：内存里的 IMAP4rev1 服务器加 SMTP 服务器。
//!
//! - 作为库：[`FakeProvider::start`] 启动，返回 [`FakeProviderHandle`]，可取监听地址、
//!   注入新邮件（[`FakeProviderHandle::deliver`]）、读取文件夹状态做断言、停止服务；
//! - 作为程序：`fake-mail-provider`，启动后在 stdout 打印一行 JSON（监听地址与用户列表）。
//!
//! 只用明文协议（客户端配 `Security::None`），数据全在内存里，绝不连接任何真实邮箱。
//! IMAP 部分覆盖 mail-core 实际用到的全部命令（含 IDLE、MOVE、UIDPLUS、SPECIAL-USE、ID）。

mod config;
mod imap;
mod mime;
mod mutf7;
mod provider;
mod seed;
mod smtp;
mod state;

pub use config::{FakeProviderConfig, UserSpec, parse_listen_addr};
pub use mutf7::{decode as decode_mutf7, encode as encode_mutf7};
pub use provider::{FakeProvider, FakeProviderHandle, StartupInfo};
pub use state::{MailboxSnapshot, MessageSnapshot, SmtpRecord, SpecialUse};
