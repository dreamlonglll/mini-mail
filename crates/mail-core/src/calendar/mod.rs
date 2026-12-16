//! 日历内核模块（无界面依赖）：
//! - `model`：日历本、日程、重复实例、邮件邀请、待回写操作与提醒领域模型
//! - `tz`：Windows TZID / IANA 时区映射与夏令时偏移换算
//! - `rrule`：RFC 5545 `RRULE` 解析、中文摘要与区间展开引擎
//! - `ics`：RFC 5545 `.ics` 解析/序列化与 RFC 6047 iMIP 邀请/RSVP 回复构造
//! - `xml`：轻量零依赖 WebDAV / CalDAV XML 解析辅助
//! - `caldav`：CalDAV (RFC 4791 / RFC 6578) 发现与双向同步
//! - `ics_sub`：只读 ICS / `webcal://` 网络日历订阅
//! - `google`：Google Calendar REST API v3 双向同步
//! - `microsoft`：Microsoft Graph Calendar API v1.0 双向同步
//! - `store`：SQLite Schema v12 持久化、FTS5 检索与提醒状态管理
//! - `sync`：后台日历同步与准点日程提醒调度引擎

pub mod caldav;
pub mod google;
pub mod ics;
pub mod ics_sub;
pub mod microsoft;
pub mod model;
pub mod rrule;
pub mod store;
pub mod sync;
pub mod tz;
pub mod xml;
