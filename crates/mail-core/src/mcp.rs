//! 本地 MCP（Model Context Protocol）服务：零重依赖、本机回环、按账户粒度授权。
//!
//! 安全红线：
//! - 默认关闭（`AppSettings.mcp.enabled == false`），未启用时不监听端口且 stdio 入口拒绝业务调用；
//! - Streamable HTTP 仅绑定 `127.0.0.1`，强校验 `Host` / `Origin` 与恒定时间 `Bearer` Token；
//! - 所有查询与起草操作严格校验 `allowed_account_ids`，未授权账户对 AI 完全不可见；
//! - 绝不读取 `vault.bin` 凭据，绝不暴露发信工具（只支持只读检索/阅读、可选标已读/星标、创建本地草稿）。

use std::collections::HashSet;
use std::io::{BufRead, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::calendar::model::{CalendarEvent, CalendarId, EventStatus, ParticipationStatus};
use crate::content::Document;
use crate::model::{
    AccountId, ComposeFormat, FolderRole, McpSettings, MessageId, MessageSummary, SavedDraft,
};
use crate::store::{SearchScope, Store};

const PROTOCOL_VERSION: &str = "2025-03-26";
const MAX_HTTP_BODY_BYTES: usize = 1024 * 1024;
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_LIST_LIMIT: usize = 20;
const MAX_LIST_LIMIT: usize = 100;
const DEFAULT_READ_MAX_CHARS: usize = 12_000;
const MAX_READ_MAX_CHARS: usize = 64_000;

/// MCP 服务向主界面发出的轻量事件（用于立即刷新草稿箱 / 列表与触发 IMAP 回写）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpEvent {
    DraftCreated {
        message_id: MessageId,
        account_id: AccountId,
        subject: String,
    },
    FlagsUpdated {
        account_id: AccountId,
    },
    CalendarUpdated {
        calendar_id: CalendarId,
    },
}

/// 内嵌本机 HTTP MCP 服务的运行状态（供设置页展示）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum McpServerStatus {
    #[default]
    Stopped,
    Running {
        port: u16,
    },
    Error(String),
}

/// 使用 CSPRNG 生成 64 位十六进制本地 Bearer Token。
pub fn generate_mcp_token() -> String {
    let mut bytes = [0u8; 32];
    if SystemRandom::new().fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = ((nanos >> ((i % 16) * 8)) as u8).wrapping_add(i as u8 * 37);
        }
    }
    let mut out = String::with_capacity(64);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// 协议无关的 MCP JSON-RPC 2.0 分发器，供 Streamable HTTP 与 `--mcp` stdio 共同复用。
pub struct McpService {
    db_path: PathBuf,
    on_event: Option<Arc<dyn Fn(McpEvent) + Send + Sync>>,
}

impl McpService {
    pub fn new(
        db_path: impl Into<PathBuf>,
        on_event: Option<Arc<dyn Fn(McpEvent) + Send + Sync>>,
    ) -> Self {
        Self {
            db_path: db_path.into(),
            on_event,
        }
    }

    fn open_store(&self) -> Result<Store> {
        Store::open(&self.db_path)
            .with_context(|| format!("MCP 打开本地邮件数据库失败：{}", self.db_path.display()))
    }

    fn emit(&self, ev: McpEvent) {
        if let Some(cb) = &self.on_event {
            cb(ev);
        }
    }

    /// 处理一条 JSON-RPC 2.0 报文；若为无需回复的 Notification 返回 `Ok(None)`。
    pub fn handle_json_str(&self, raw: &str) -> Option<Value> {
        let req: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(err) => {
                return Some(jsonrpc_error(
                    Value::Null,
                    -32700,
                    &format!("JSON 解析失败：{err}"),
                ));
            }
        };
        self.handle_value(req)
    }

    /// 处理单个 JSON-RPC 请求对象。
    pub fn handle_value(&self, req: Value) -> Option<Value> {
        let id = req.get("id").cloned();
        let Some(method) = req.get("method").and_then(Value::as_str) else {
            return id.map(|req_id| jsonrpc_error(req_id, -32600, "缺少 method 字段"));
        };
        let params = req.get("params").cloned().unwrap_or(Value::Null);

        // JSON-RPC Notification（无 id）：按协议静默处理，不返回响应体。
        if id.is_none() || method.starts_with("notifications/") {
            return None;
        }
        let req_id = id.unwrap_or(Value::Null);

        match method {
            "initialize" => Some(jsonrpc_ok(
                req_id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": {
                            "listChanged": false
                        }
                    },
                    "serverInfo": {
                        "name": "mini-mail",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": "Mini-Mail 本地只读与安全起草 MCP 服务：仅能访问用户在设置中授权的邮箱账户，绝不直接发送邮件；create_draft 仅保存到本地草稿箱供用户人工核对后发送。"
                }),
            )),
            "ping" => Some(jsonrpc_ok(req_id, json!({}))),
            "tools/list" => match self.open_store().and_then(|s| s.load_settings()) {
                Ok(settings) => {
                    if !settings.mcp.enabled {
                        return Some(jsonrpc_error(
                            req_id,
                            -32001,
                            "mini-mail 本地 MCP 服务当前未启用，请在应用「设置 → MCP 服务」中开启。",
                        ));
                    }
                    Some(jsonrpc_ok(
                        req_id,
                        json!({ "tools": tool_definitions(settings.mcp.allow_modify_flags) }),
                    ))
                }
                Err(err) => Some(jsonrpc_error(req_id, -32000, &format!("{err:#}"))),
            },
            "tools/call" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                match self.dispatch_tool(name, &args) {
                    Ok(payload) => Some(jsonrpc_ok(
                        req_id,
                        json!({
                            "content": [
                                {
                                    "type": "text",
                                    "text": serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
                                }
                            ],
                            "isError": false
                        }),
                    )),
                    Err(err) => Some(jsonrpc_ok(
                        req_id,
                        json!({
                            "content": [
                                {
                                    "type": "text",
                                    "text": format!("错误：{err:#}")
                                }
                            ],
                            "isError": true
                        }),
                    )),
                }
            }
            _ => Some(jsonrpc_error(
                req_id,
                -32601,
                &format!("不支持的方法：{method}"),
            )),
        }
    }

    fn dispatch_tool(&self, name: &str, args: &Value) -> Result<Value> {
        let mut store = self.open_store()?;
        let settings = store.load_settings()?;
        if !settings.mcp.enabled {
            anyhow::bail!("mini-mail 本地 MCP 服务未启用，请在应用「设置 → MCP 服务」中开启。");
        }
        let allowed: HashSet<AccountId> =
            settings.mcp.allowed_account_ids.iter().copied().collect();

        match name {
            "list_accounts" => {
                let accounts: Vec<Value> = store
                    .list_accounts()?
                    .into_iter()
                    .filter(|a| allowed.contains(&a.id))
                    .map(|a| {
                        json!({
                            "id": a.id,
                            "email": a.email,
                            "display_name": a.display_name,
                            "note": a.note,
                        })
                    })
                    .collect();
                Ok(json!({
                    "authorized_count": accounts.len(),
                    "accounts": accounts
                }))
            }
            "list_folders" => {
                let req_acc = args.get("account_id").and_then(Value::as_i64);
                if let Some(acc_id) = req_acc {
                    ensure_account_allowed(&allowed, acc_id)?;
                }
                let folders: Vec<Value> = store
                    .list_folders()?
                    .into_iter()
                    .filter(|f| allowed.contains(&f.account_id))
                    .filter(|f| req_acc.is_none_or(|a| f.account_id == a))
                    .map(|f| {
                        json!({
                            "id": f.id,
                            "account_id": f.account_id,
                            "name": f.display_name(),
                            "path": f.path,
                            "role": format!("{:?}", f.role).to_ascii_lowercase(),
                            "selectable": f.selectable,
                            "unread": f.unread,
                            "total": f.total,
                        })
                    })
                    .collect();
                Ok(json!({ "folders": folders }))
            }
            "list_messages" => {
                let limit = parse_limit(args.get("limit"));
                let folder_id = args.get("folder_id").and_then(Value::as_i64);
                let account_id = args.get("account_id").and_then(Value::as_i64);
                let role_opt = args
                    .get("role")
                    .and_then(Value::as_str)
                    .map(parse_role)
                    .transpose()?;

                if let Some(acc_id) = account_id {
                    ensure_account_allowed(&allowed, acc_id)?;
                }

                let messages: Vec<MessageSummary> = if let Some(fid) = folder_id {
                    let Some(folder) = store.folder(fid)? else {
                        anyhow::bail!("文件夹不存在（id={fid}）");
                    };
                    ensure_account_allowed(&allowed, folder.account_id)?;
                    store.list_messages_limited(fid, Some(limit))?
                } else {
                    let role = role_opt.unwrap_or(FolderRole::Inbox);
                    // 多账户下过滤未授权账户后再截断。
                    let fetch_cap = limit.saturating_mul(4).max(limit);
                    store
                        .list_messages_by_role_limited(role, Some(fetch_cap))?
                        .into_iter()
                        .filter(|m| allowed.contains(&m.account_id))
                        .filter(|m| account_id.is_none_or(|a| m.account_id == a))
                        .take(limit)
                        .collect()
                };

                let items: Vec<Value> = messages.iter().map(summary_to_json).collect();
                Ok(json!({
                    "count": items.len(),
                    "messages": items
                }))
            }
            "search_emails" => {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("缺少必填参数 query"))?;
                let limit = parse_limit(args.get("limit"));
                let account_id = args.get("account_id").and_then(Value::as_i64);
                let folder_id = args.get("folder_id").and_then(Value::as_i64);
                let role_opt = args
                    .get("role")
                    .and_then(Value::as_str)
                    .map(parse_role)
                    .transpose()?;

                if let Some(acc_id) = account_id {
                    ensure_account_allowed(&allowed, acc_id)?;
                }
                let scope = if let Some(fid) = folder_id {
                    let Some(folder) = store.folder(fid)? else {
                        anyhow::bail!("文件夹不存在（id={fid}）");
                    };
                    ensure_account_allowed(&allowed, folder.account_id)?;
                    SearchScope::Folder(fid)
                } else if let Some(role) = role_opt {
                    SearchScope::UnifiedRole(role)
                } else {
                    SearchScope::All
                };

                let hits = store.search_hits_in_scope(scope, query)?;
                let filtered: Vec<Value> = hits
                    .into_iter()
                    .filter(|h| allowed.contains(&h.message.account_id))
                    .filter(|h| account_id.is_none_or(|a| h.message.account_id == a))
                    .take(limit)
                    .map(|h| {
                        let mut obj = summary_to_json(&h.message);
                        if let Some(snip) = h.snippet
                            && let Some(map) = obj.as_object_mut()
                        {
                            map.insert("snippet".into(), Value::String(snip));
                        }
                        obj
                    })
                    .collect();
                Ok(json!({
                    "query": query,
                    "count": filtered.len(),
                    "hits": filtered
                }))
            }
            "read_message" => {
                let message_id = args
                    .get("message_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("缺少必填参数 message_id"))?;
                let max_chars = args
                    .get("max_chars")
                    .and_then(Value::as_u64)
                    .map(|n| (n as usize).clamp(500, MAX_READ_MAX_CHARS))
                    .unwrap_or(DEFAULT_READ_MAX_CHARS);
                let Some(msg) = store.message(message_id)? else {
                    anyhow::bail!("邮件不存在（id={message_id}）");
                };
                ensure_account_allowed(&allowed, msg.account_id)?;

                let body = store.body(message_id)?;
                let (full_text, attachments) = match body {
                    Some(b) => {
                        let text = Document::from_body(&b).plain_text();
                        let atts: Vec<Value> = b
                            .attachments
                            .iter()
                            .map(|a| {
                                json!({
                                    "index": a.index,
                                    "filename": a.filename,
                                    "mime_type": a.mime_type,
                                    "size": a.size,
                                    "inline": a.inline,
                                })
                            })
                            .collect();
                        (text, atts)
                    }
                    None => (msg.preview.clone(), Vec::new()),
                };
                let (body_text, truncated, total_chars) = truncate_chars(&full_text, max_chars);
                let mut out = summary_to_json(&msg);
                if let Some(map) = out.as_object_mut() {
                    map.insert("body_text".into(), Value::String(body_text));
                    map.insert("truncated".into(), Value::Bool(truncated));
                    map.insert("total_chars".into(), json!(total_chars));
                    map.insert("attachments".into(), Value::Array(attachments));
                }
                Ok(out)
            }
            "list_thread" => {
                let message_id = args
                    .get("message_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("缺少必填参数 message_id"))?;
                let Some(msg) = store.message(message_id)? else {
                    anyhow::bail!("邮件不存在（id={message_id}）");
                };
                ensure_account_allowed(&allowed, msg.account_id)?;
                let thread: Vec<Value> = store
                    .thread_messages(message_id)?
                    .into_iter()
                    .filter(|m| allowed.contains(&m.account_id))
                    .map(|m| summary_to_json(&m))
                    .collect();
                Ok(json!({
                    "count": thread.len(),
                    "messages": thread
                }))
            }
            "create_draft" => {
                let account_id = args
                    .get("account_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("缺少必填参数 account_id"))?;
                ensure_account_allowed(&allowed, account_id)?;
                let to = read_recipients_arg(args.get("to"));
                let cc = read_recipients_arg(args.get("cc"));
                let bcc = read_recipients_arg(args.get("bcc"));
                let subject = args
                    .get("subject")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let body = args
                    .get("body")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let compose_format = match args
                    .get("format")
                    .and_then(Value::as_str)
                    .map(str::to_ascii_lowercase)
                    .as_deref()
                {
                    Some("plain") => ComposeFormat::Plain,
                    _ => ComposeFormat::Markdown,
                };
                let in_reply_to = args
                    .get("in_reply_to")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let references = args
                    .get("references")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let reply_to_message = args.get("reply_to_message").and_then(Value::as_i64);

                let draft = SavedDraft {
                    message_id: None,
                    account_id,
                    to,
                    cc,
                    bcc,
                    subject: subject.clone(),
                    body,
                    body_html: None,
                    compose_format,
                    in_reply_to,
                    references,
                    reply_to_message,
                    attachments: Vec::new(),
                };
                let draft_id = store.save_draft(&draft)?;
                self.emit(McpEvent::DraftCreated {
                    message_id: draft_id,
                    account_id,
                    subject: subject.clone(),
                });
                Ok(json!({
                    "draft_id": draft_id,
                    "account_id": account_id,
                    "subject": subject,
                    "status": "saved_to_drafts",
                    "note": "草稿已保存到本地「草稿箱」，未发送。请提醒用户在 Mini-Mail 中核对后手动点击发送。"
                }))
            }
            "mark_read" => {
                if !settings.mcp.allow_modify_flags {
                    anyhow::bail!("当前未开启「允许 AI 标记已读/星标」权限，请在设置中开启。");
                }
                let message_id = args
                    .get("message_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("缺少必填参数 message_id"))?;
                let seen = args
                    .get("seen")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| anyhow!("缺少布尔参数 seen"))?;
                let Some(msg) = store.message(message_id)? else {
                    anyhow::bail!("邮件不存在（id={message_id}）");
                };
                ensure_account_allowed(&allowed, msg.account_id)?;
                let _ = store.queue_set_seen(message_id, seen)?;
                self.emit(McpEvent::FlagsUpdated {
                    account_id: msg.account_id,
                });
                Ok(json!({
                    "message_id": message_id,
                    "seen": seen,
                    "ok": true
                }))
            }
            "toggle_flag" => {
                if !settings.mcp.allow_modify_flags {
                    anyhow::bail!("当前未开启「允许 AI 标记已读/星标」权限，请在设置中开启。");
                }
                let message_id = args
                    .get("message_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("缺少必填参数 message_id"))?;
                let Some(msg) = store.message(message_id)? else {
                    anyhow::bail!("邮件不存在（id={message_id}）");
                };
                ensure_account_allowed(&allowed, msg.account_id)?;
                let flagged = store
                    .queue_toggle_flagged(message_id)?
                    .map(|(f, _)| f)
                    .unwrap_or(!msg.flags.flagged);
                self.emit(McpEvent::FlagsUpdated {
                    account_id: msg.account_id,
                });
                Ok(json!({
                    "message_id": message_id,
                    "flagged": flagged,
                    "ok": true
                }))
            }
            "list_calendars" => {
                let cals: Vec<Value> = store
                    .list_calendars_for_accounts(&allowed)?
                    .into_iter()
                    .map(|c| {
                        json!({
                            "id": c.id,
                            "account_id": c.account_id,
                            "name": c.name,
                            "kind": c.kind.as_db_str(),
                            "color": format!("#{:06x}", c.color & 0x00ff_ffff),
                            "visible": c.visible,
                            "read_only": c.read_only,
                        })
                    })
                    .collect();
                Ok(json!({ "calendars": cals }))
            }
            "list_calendar_events" => {
                let now = chrono::Utc::now().timestamp();
                let start_ts = args
                    .get("start_ts")
                    .and_then(Value::as_i64)
                    .unwrap_or(now - 86_400);
                let end_ts = args
                    .get("end_ts")
                    .and_then(Value::as_i64)
                    .unwrap_or(start_ts + 30 * 86_400);
                let allowed_cals = store.list_calendars_for_accounts(&allowed)?;
                let allowed_cal_ids: Vec<CalendarId> =
                    if let Some(cid) = args.get("calendar_id").and_then(Value::as_i64) {
                        if !allowed_cals.iter().any(|c| c.id == cid) {
                            anyhow::bail!("日历（id={cid}）不存在或所属账户未授权给 MCP");
                        }
                        vec![cid]
                    } else {
                        allowed_cals.iter().map(|c| c.id).collect()
                    };
                let occs = store.query_calendar_occurrences(
                    start_ts,
                    end_ts.max(start_ts + 60),
                    false,
                    Some(&allowed_cal_ids),
                )?;
                let limit = parse_limit(args.get("limit"));
                let items: Vec<Value> = occs
                    .into_iter()
                    .take(limit)
                    .map(|o| {
                        json!({
                            "event_id": o.event_id,
                            "calendar_id": o.calendar_id,
                            "calendar_name": o.calendar_name,
                            "uid": o.uid,
                            "title": o.title,
                            "location": o.location,
                            "meeting_url": o.meeting_url,
                            "start_ts": o.start_ts,
                            "end_ts": o.end_ts,
                            "all_day": o.all_day,
                            "is_recurring": o.is_recurring,
                            "status": o.status.as_str(),
                            "my_status": o.my_status.as_ical(),
                            "reminder_mins": o.reminder_mins,
                            "source_message_id": o.source_message_id,
                        })
                    })
                    .collect();
                Ok(json!({ "count": items.len(), "events": items }))
            }
            "search_calendar_events" => {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("缺少检索关键字 query"))?;
                let limit = parse_limit(args.get("limit"));
                let allowed_cals: Vec<CalendarId> = store
                    .list_calendars_for_accounts(&allowed)?
                    .into_iter()
                    .map(|c| c.id)
                    .collect();
                let hits = store.search_calendar_events(query, limit, Some(&allowed_cals))?;
                let items: Vec<Value> = hits
                    .into_iter()
                    .map(|e| {
                        json!({
                            "event_id": e.id,
                            "calendar_id": e.calendar_id,
                            "title": e.title,
                            "location": e.location,
                            "meeting_url": e.meeting_url,
                            "start_ts": e.start_ts,
                            "end_ts": e.end_ts,
                            "all_day": e.all_day,
                            "rrule": e.rrule,
                            "reminder_mins": e.reminder_mins,
                        })
                    })
                    .collect();
                Ok(json!({ "count": items.len(), "events": items }))
            }
            "create_calendar_event" => {
                let title = args
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow!("缺少必填参数 title"))?;
                let start_ts = args
                    .get("start_ts")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| anyhow!("缺少必填时间戳参数 start_ts（Unix 秒）"))?;
                let all_day = args
                    .get("all_day")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let end_ts = args
                    .get("end_ts")
                    .and_then(Value::as_i64)
                    .unwrap_or_else(|| start_ts + if all_day { 86_400 } else { 3600 });
                let allowed_cals = store.list_calendars_for_accounts(&allowed)?;
                let target_cal_id =
                    if let Some(cid) = args.get("calendar_id").and_then(Value::as_i64) {
                        let Some(cal) = allowed_cals.iter().find(|c| c.id == cid) else {
                            anyhow::bail!("目标日历（id={cid}）不存在或未授权给 MCP");
                        };
                        if cal.read_only {
                            anyhow::bail!("目标日历为只读日历，不能写入日程");
                        }
                        cid
                    } else {
                        allowed_cals
                            .iter()
                            .find(|c| !c.read_only)
                            .map(|c| c.id)
                            .ok_or_else(|| anyhow!("未找到可写日历"))?
                    };
                let ev = CalendarEvent {
                    id: 0,
                    calendar_id: target_cal_id,
                    uid: CalendarEvent::generate_uid(),
                    remote_href: None,
                    remote_etag: None,
                    title: title.to_owned(),
                    description: args
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    location: args
                        .get("location")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    meeting_url: args
                        .get("meeting_url")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    start_ts,
                    end_ts: end_ts.max(start_ts),
                    all_day,
                    tzid: None,
                    rrule: args
                        .get("rrule")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    exdates: Vec::new(),
                    status: EventStatus::Confirmed,
                    organizer: None,
                    attendees: Vec::new(),
                    my_status: ParticipationStatus::Accepted,
                    reminder_mins: args
                        .get("reminder_mins")
                        .and_then(Value::as_u64)
                        .map(|m| m as u32),
                    source_message_id: args.get("source_message_id").and_then(Value::as_i64),
                    sequence: 0,
                    raw_ics: None,
                    updated_at: chrono::Utc::now().timestamp(),
                };
                let saved = store.upsert_calendar_event(&ev, true)?;
                self.emit(McpEvent::CalendarUpdated {
                    calendar_id: target_cal_id,
                });
                Ok(json!({
                    "event_id": saved.id,
                    "calendar_id": saved.calendar_id,
                    "uid": saved.uid,
                    "title": saved.title,
                    "start_ts": saved.start_ts,
                    "end_ts": saved.end_ts,
                    "ok": true
                }))
            }
            _ => anyhow::bail!("未知工具：{name}"),
        }
    }
}

/// 运行 `--mcp` stdio 服务器（从 stdin 逐行读取 JSON-RPC 2.0 请求，向 stdout 写入响应）。
pub fn run_stdio_server(db_path: impl AsRef<Path>) -> Result<()> {
    let service = McpService::new(db_path.as_ref().to_path_buf(), None);
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    for line_res in stdin.lock().lines() {
        let line = line_res.context("读取 MCP stdio 输入失败")?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(resp) = service.handle_json_str(trimmed) {
            serde_json::to_writer(&mut out, &resp)?;
            out.write_all(b"\n")?;
            out.flush()?;
        }
    }
    Ok(())
}

/// 内嵌于主进程的本机 Streamable HTTP MCP 服务器句柄；Drop 时自动优雅停服。
pub struct McpHttpHandle {
    port: u16,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl McpHttpHandle {
    /// 启动仅监听 `127.0.0.1:<port>` 的本地 MCP Streamable HTTP 服务。
    pub fn start(
        db_path: PathBuf,
        port: u16,
        on_event: Arc<dyn Fn(McpEvent) + Send + Sync>,
    ) -> Result<Self> {
        if port == 0 {
            anyhow::bail!("MCP 端口必须为 1 到 65535 之间的整数");
        }
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        // 先在当前线程同步尝试 bind，确保端口冲突立即反馈到设置页状态。
        let std_listener = std::net::TcpListener::bind(addr)
            .with_context(|| format!("无法监听 127.0.0.1:{port}（可能已被其他程序占用）"))?;
        std_listener.set_nonblocking(true)?;

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let service = Arc::new(McpService::new(db_path, Some(on_event)));

        let join = std::thread::Builder::new()
            .name(format!("mini-mail-mcp-{port}"))
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        log::error!("启动 MCP tokio 运行时失败：{err}");
                        return;
                    }
                };
                rt.block_on(async move {
                    let listener = match TcpListener::from_std(std_listener) {
                        Ok(l) => l,
                        Err(err) => {
                            log::error!("接管 MCP 监听套接字失败：{err}");
                            return;
                        }
                    };
                    log::info!("mini-mail 本地 MCP HTTP 服务已监听 http://127.0.0.1:{port}/mcp");
                    loop {
                        tokio::select! {
                            _ = &mut shutdown_rx => {
                                log::info!("mini-mail 本地 MCP HTTP 服务已停止（port={port}）");
                                break;
                            }
                            accepted = listener.accept() => {
                                match accepted {
                                    Ok((stream, _peer)) => {
                                        let svc = Arc::clone(&service);
                                        tokio::spawn(async move {
                                            if let Err(err) = handle_http_connection(stream, svc, port).await {
                                                log::debug!("MCP HTTP 连接结束：{err}");
                                            }
                                        });
                                    }
                                    Err(err) => {
                                        log::warn!("MCP 接收连接失败：{err}");
                                        tokio::time::sleep(Duration::from_millis(50)).await;
                                    }
                                }
                            }
                        }
                    }
                });
            })
            .context("创建 MCP HTTP 服务线程失败")?;

        Ok(Self {
            port,
            shutdown_tx: Some(shutdown_tx),
            join: Some(join),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for McpHttpHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

async fn handle_http_connection(
    stream: TcpStream,
    service: Arc<McpService>,
    port: u16,
) -> Result<()> {
    let mut reader = BufReader::new(stream);
    let mut req_line = String::new();
    let n = tokio::time::timeout(HTTP_IO_TIMEOUT, reader.read_line(&mut req_line)).await??;
    if n == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        write_http_response(
            reader.get_mut(),
            400,
            "Bad Request",
            r#"{"error":"bad request"}"#,
        )
        .await?;
        return Ok(());
    }
    let method = parts[0];
    let path = parts[1].split('?').next().unwrap_or(parts[1]);

    let mut headers = Vec::new();
    let mut total_hdr = req_line.len();
    loop {
        let mut line = String::new();
        let read = tokio::time::timeout(HTTP_IO_TIMEOUT, reader.read_line(&mut line)).await??;
        if read == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        total_hdr += read;
        if total_hdr > MAX_HTTP_HEADER_BYTES {
            write_http_response(
                reader.get_mut(),
                431,
                "Request Header Fields Too Large",
                r#"{"error":"headers too large"}"#,
            )
            .await?;
            return Ok(());
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
        }
    }

    let get_hdr = |name: &str| -> Option<&str> {
        headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };

    // 1. Host 校验：防止 DNS Rebinding。
    if let Some(host) = get_hdr("host")
        && !is_allowed_local_host(host, port)
    {
        write_http_response(
            reader.get_mut(),
            403,
            "Forbidden",
            r#"{"error":"invalid host"}"#,
        )
        .await?;
        return Ok(());
    }

    // 2. Origin 校验：拦截网页跨站脚本请求。
    if let Some(origin) = get_hdr("origin")
        && !is_allowed_local_origin(origin)
    {
        write_http_response(
            reader.get_mut(),
            403,
            "Forbidden",
            r#"{"error":"forbidden origin"}"#,
        )
        .await?;
        return Ok(());
    }

    if path != "/mcp" {
        write_http_response(
            reader.get_mut(),
            404,
            "Not Found",
            r#"{"error":"not found, use POST /mcp"}"#,
        )
        .await?;
        return Ok(());
    }

    if method != "POST" {
        write_http_response(
            reader.get_mut(),
            405,
            "Method Not Allowed",
            r#"{"error":"method not allowed, use POST /mcp"}"#,
        )
        .await?;
        return Ok(());
    }

    // 3. Bearer Token 恒定时间鉴权 + 启用开关实时复核。
    let settings = match service.open_store().and_then(|s| s.load_settings()) {
        Ok(s) => s.mcp,
        Err(err) => {
            write_http_response(
                reader.get_mut(),
                500,
                "Internal Server Error",
                &json!({ "error": format!("{err:#}") }).to_string(),
            )
            .await?;
            return Ok(());
        }
    };
    if !settings.enabled {
        write_http_response(
            reader.get_mut(),
            503,
            "Service Unavailable",
            r#"{"error":"mcp disabled"}"#,
        )
        .await?;
        return Ok(());
    }
    if !verify_bearer_auth(get_hdr("authorization"), &settings) {
        write_http_response(
            reader.get_mut(),
            401,
            "Unauthorized",
            r#"{"error":"invalid bearer token"}"#,
        )
        .await?;
        return Ok(());
    }

    let content_len: usize = get_hdr("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if content_len == 0 || content_len > MAX_HTTP_BODY_BYTES {
        write_http_response(
            reader.get_mut(),
            400,
            "Bad Request",
            r#"{"error":"invalid content-length"}"#,
        )
        .await?;
        return Ok(());
    }

    let mut body_bytes = vec![0u8; content_len];
    tokio::time::timeout(HTTP_IO_TIMEOUT, reader.read_exact(&mut body_bytes)).await??;
    let body_str = String::from_utf8_lossy(&body_bytes).into_owned();

    let svc = Arc::clone(&service);
    let reply = tokio::task::spawn_blocking(move || svc.handle_json_str(&body_str))
        .await
        .unwrap_or_else(|e| {
            Some(jsonrpc_error(
                Value::Null,
                -32603,
                &format!("内部错误：{e}"),
            ))
        });

    match reply {
        Some(val) => {
            let text = serde_json::to_string(&val)?;
            write_http_response(reader.get_mut(), 200, "OK", &text).await?;
        }
        None => {
            write_http_response(reader.get_mut(), 202, "Accepted", "").await?;
        }
    }
    Ok(())
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &str,
) -> Result<()> {
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body.as_bytes()).await?;
    }
    stream.flush().await?;
    Ok(())
}

fn is_allowed_local_host(host: &str, port: u16) -> bool {
    let lower = host.trim().to_ascii_lowercase();
    lower == format!("127.0.0.1:{port}")
        || lower == format!("localhost:{port}")
        || lower == format!("[::1]:{port}")
        || lower == "127.0.0.1"
        || lower == "localhost"
}

fn is_allowed_local_origin(origin: &str) -> bool {
    let lower = origin.trim().to_ascii_lowercase();
    lower.starts_with("http://127.0.0.1")
        || lower.starts_with("http://localhost")
        || lower.starts_with("https://127.0.0.1")
        || lower.starts_with("https://localhost")
}

fn verify_bearer_auth(auth_header: Option<&str>, settings: &McpSettings) -> bool {
    let expected = settings.auth_token.trim();
    if expected.is_empty() {
        return false;
    }
    let Some(raw) = auth_header else {
        return false;
    };
    let Some(token) = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))
        .map(str::trim)
    else {
        return false;
    };
    constant_time_eq(token.as_bytes(), expected.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn ensure_account_allowed(allowed: &HashSet<AccountId>, account_id: AccountId) -> Result<()> {
    if allowed.contains(&account_id) {
        Ok(())
    } else {
        anyhow::bail!(
            "账户（id={account_id}）未授权给 MCP 访问，请在 Mini-Mail「设置 → MCP 服务」中勾选授权。"
        )
    }
}

fn parse_limit(val: Option<&Value>) -> usize {
    val.and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, MAX_LIST_LIMIT))
        .unwrap_or(DEFAULT_LIST_LIMIT)
}

fn parse_role(raw: &str) -> Result<FolderRole> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "inbox" => Ok(FolderRole::Inbox),
        "drafts" | "draft" => Ok(FolderRole::Drafts),
        "sent" => Ok(FolderRole::Sent),
        "junk" | "spam" => Ok(FolderRole::Junk),
        "trash" | "deleted" => Ok(FolderRole::Trash),
        "archive" => Ok(FolderRole::Archive),
        other => anyhow::bail!("不支持的文件夹角色：{other}"),
    }
}

fn read_recipients_arg(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", "),
        _ => String::new(),
    }
}

fn summary_to_json(m: &MessageSummary) -> Value {
    json!({
        "id": m.id,
        "account_id": m.account_id,
        "folder_id": m.folder_id,
        "message_id": m.message_id,
        "subject": m.subject,
        "from": m.from.as_ref().map(ToString::to_string),
        "to": m.to.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "cc": m.cc.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "date": m.date,
        "preview": m.preview,
        "seen": m.flags.seen,
        "flagged": m.flags.flagged,
        "answered": m.flags.answered,
        "draft": m.flags.draft,
        "has_attachments": m.has_attachments,
        "sender_auth_failed": m.sender_auth_failed,
    })
}

fn truncate_chars(text: &str, max_chars: usize) -> (String, bool, usize) {
    let total = text.chars().count();
    if total <= max_chars {
        return (text.to_owned(), false, total);
    }
    let clipped: String = text.chars().take(max_chars).collect();
    (clipped, true, total)
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn tool_definitions(allow_modify_flags: bool) -> Vec<Value> {
    let mut tools = vec![
        json!({
            "name": "list_accounts",
            "description": "列出已在 Mini-Mail 中授权给 MCP 访问的邮箱账户（不含任何密码或 OAuth 令牌）。",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "list_folders",
            "description": "列出已授权账户的文件夹列表、角色与未读数量。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "integer", "description": "可选：只查询指定已授权账户的文件夹" }
                }
            }
        }),
        json!({
            "name": "list_messages",
            "description": "分页列出已授权账户下某个文件夹或标准角色（inbox/drafts/sent/junk/trash/archive）的最新邮件摘要。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "account_id": { "type": "integer", "description": "可选：限定单个已授权账户" },
                    "folder_id": { "type": "integer", "description": "可选：指定具体文件夹 ID" },
                    "role": { "type": "string", "description": "可选：标准文件夹角色，默认 inbox" },
                    "limit": { "type": "integer", "description": "返回条数上限（1..100，默认 20）" }
                }
            }
        }),
        json!({
            "name": "search_emails",
            "description": "在已授权账户内使用结构化与 FTS5 全文语法检索邮件（支持 from:/to:/subject:/has:attachment/is:unread/after:/before: 等）。",
            "inputSchema": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": { "type": "string", "description": "检索表达式或关键字" },
                    "account_id": { "type": "integer" },
                    "folder_id": { "type": "integer" },
                    "role": { "type": "string" },
                    "limit": { "type": "integer", "description": "返回条数上限（1..100，默认 20）" }
                }
            }
        }),
        json!({
            "name": "read_message",
            "description": "读取单封已授权邮件的元数据、安全纯文本正文与附件列表（不会加载远程图片）。",
            "inputSchema": {
                "type": "object",
                "required": ["message_id"],
                "properties": {
                    "message_id": { "type": "integer" },
                    "max_chars": { "type": "integer", "description": "正文最大字符数（500..64000，默认 12000）" }
                }
            }
        }),
        json!({
            "name": "list_thread",
            "description": "读取指定邮件所属会话串的全部往来邮件摘要（按时间升序）。",
            "inputSchema": {
                "type": "object",
                "required": ["message_id"],
                "properties": {
                    "message_id": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "create_draft",
            "description": "在指定已授权账户的本地「草稿箱」中创建草稿（支持 Markdown 或纯文本）。绝不发送邮件，需由用户在客户端核对后手动发送。",
            "inputSchema": {
                "type": "object",
                "required": ["account_id", "to", "subject", "body"],
                "properties": {
                    "account_id": { "type": "integer" },
                    "to": { "description": "收件人（字符串或字符串数组）" },
                    "cc": { "description": "可选抄送（字符串或字符串数组）" },
                    "bcc": { "description": "可选密送（字符串或字符串数组）" },
                    "subject": { "type": "string" },
                    "body": { "type": "string" },
                    "format": { "type": "string", "enum": ["markdown", "plain"], "description": "正文格式，默认 markdown" },
                    "in_reply_to": { "type": "string" },
                    "references": { "type": "string" },
                    "reply_to_message": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "list_calendars",
            "description": "列出本地日历及已授权账户关联的同步/订阅日历本。",
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "list_calendar_events",
            "description": "按时间区间查询日历日程（自动展开重复日程实例）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "calendar_id": { "type": "integer", "description": "可选：限定某本日历" },
                    "start_ts": { "type": "integer", "description": "区间起点（Unix 秒，默认昨天）" },
                    "end_ts": { "type": "integer", "description": "区间终点（Unix 秒，默认起点后 30 天）" },
                    "limit": { "type": "integer", "description": "返回条数上限（1..100，默认 20）" }
                }
            }
        }),
        json!({
            "name": "search_calendar_events",
            "description": "按标题、地点、备注或参会人检索日程。",
            "inputSchema": {
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        }),
        json!({
            "name": "create_calendar_event",
            "description": "在本地日历或已授权可写日历中创建一条日程（不会自动对外发送邀请邮件）。",
            "inputSchema": {
                "type": "object",
                "required": ["title", "start_ts"],
                "properties": {
                    "calendar_id": { "type": "integer", "description": "可选：目标可写日历 ID" },
                    "title": { "type": "string" },
                    "start_ts": { "type": "integer", "description": "开始时间（Unix 秒）" },
                    "end_ts": { "type": "integer", "description": "结束时间（Unix 秒，默认开始后 1 小时）" },
                    "all_day": { "type": "boolean" },
                    "location": { "type": "string" },
                    "meeting_url": { "type": "string" },
                    "description": { "type": "string" },
                    "rrule": { "type": "string", "description": "可选 RFC 5545 RRULE（如 FREQ=WEEKLY;BYDAY=MO,WE）" },
                    "reminder_mins": { "type": "integer", "description": "可选提前提醒分钟数（如 15）" },
                    "source_message_id": { "type": "integer", "description": "可选关联邮件 ID" }
                }
            }
        }),
    ];
    if allow_modify_flags {
        tools.push(json!({
            "name": "mark_read",
            "description": "将已授权账户中的指定邮件标记为已读或未读，并入队回写 IMAP。",
            "inputSchema": {
                "type": "object",
                "required": ["message_id", "seen"],
                "properties": {
                    "message_id": { "type": "integer" },
                    "seen": { "type": "boolean" }
                }
            }
        }));
        tools.push(json!({
            "name": "toggle_flag",
            "description": "切换已授权账户中指定邮件的星标状态，并入队回写 IMAP。",
            "inputSchema": {
                "type": "object",
                "required": ["message_id"],
                "properties": {
                    "message_id": { "type": "integer" }
                }
            }
        }));
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        Account, AccountSource, Address, AppSettings, AuthMethod, Flags, MessageBody, Security,
        ServerConfig,
    };

    fn setup_db() -> (
        tempfile::TempDir,
        PathBuf,
        AccountId,
        AccountId,
        MessageId,
        MessageId,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("mail.db");
        let mut store = Store::open(&db_path).unwrap();
        let srv = ServerConfig {
            host: "mail.example.com".into(),
            port: 993,
            security: Security::Tls,
        };
        let mk_acc = |email: &str| Account {
            id: 0,
            display_name: email.into(),
            email: email.into(),
            login: email.into(),
            imap: srv.clone(),
            smtp: srv.clone(),
            auth: AuthMethod::Password,
            signature: String::new(),
            note: String::new(),
            group_id: None,
            sort_order: 0,
            source: AccountSource::Direct,
        };
        let a1 = store.add_account(&mk_acc("allowed@ex.com")).unwrap();
        let a2 = store.add_account(&mk_acc("secret@ex.com")).unwrap();
        let f1 = store
            .folders_of(a1.id)
            .unwrap()
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;
        let f2 = store
            .folders_of(a2.id)
            .unwrap()
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .unwrap()
            .id;
        let mk_msg = |account_id, folder_id, uid, subj: &str| MessageSummary {
            id: 0,
            account_id,
            folder_id,
            uid,
            message_id: Some(format!("m-{uid}@ex.com")),
            subject: subj.into(),
            from: Some(Address::new("Alice", "alice@ex.com")),
            reply_to: Vec::new(),
            to: vec![Address::new("", "me@ex.com")],
            cc: Vec::new(),
            date: 1_700_000_000 + i64::from(uid),
            preview: subj.into(),
            flags: Flags::default(),
            has_attachments: false,
            size: 128,
            in_reply_to: None,
            references: None,
            sender_auth_aligned: false,
            sender_auth_failed: false,
        };
        let m1 = store
            .upsert_message(&mk_msg(a1.id, f1, 1, "项目计划 Alpha"), None)
            .unwrap();
        store
            .save_body(
                m1,
                &MessageBody {
                    text: Some("这是授权账户的正文内容".into()),
                    html: None,
                    attachments: Vec::new(),
                },
            )
            .unwrap();
        let m2 = store
            .upsert_message(&mk_msg(a2.id, f2, 2, "项目计划 机密"), None)
            .unwrap();
        (dir, db_path, a1.id, a2.id, m1, m2)
    }

    #[test]
    fn mcp_enforces_enabled_flag_account_isolation_and_draft_only_safety() {
        let (_dir, db_path, a1, a2, m1, m2) = setup_db();
        let svc = McpService::new(&db_path, None);

        // 1. 默认关闭时 tools/list 与 tools/call 均被拒绝。
        let disabled_resp = svc
            .handle_value(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .unwrap();
        assert!(disabled_resp.get("error").is_some());

        // 2. 启用并只授权 a1。
        let mut store = Store::open(&db_path).unwrap();
        let mut settings = AppSettings::default();
        settings.mcp.enabled = true;
        settings.mcp.auth_token = generate_mcp_token();
        settings.mcp.allowed_account_ids = vec![a1];
        settings.mcp.allow_modify_flags = false;
        store.save_settings(&settings).unwrap();

        let list_tools = svc
            .handle_value(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
            .unwrap();
        let tools = list_tools["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().all(|t| t["name"] != "send_mail"));
        assert!(tools.iter().all(|t| t["name"] != "mark_read"));

        // 3. 搜索与读信必须硬隔离未授权账户 a2。
        let search_resp = svc
            .handle_value(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "search_emails", "arguments": { "query": "项目计划" } }
            }))
            .unwrap();
        assert_eq!(search_resp["result"]["isError"], false);
        let text = search_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(text.contains("Alpha"));
        assert!(
            !text.contains("机密"),
            "未授权账户邮件绝不能出现在搜索结果中"
        );

        let denied_read = svc
            .handle_value(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "read_message", "arguments": { "message_id": m2 } }
            }))
            .unwrap();
        assert_eq!(denied_read["result"]["isError"], true);

        let allowed_read = svc
            .handle_value(json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": { "name": "read_message", "arguments": { "message_id": m1 } }
            }))
            .unwrap();
        assert_eq!(allowed_read["result"]["isError"], false);
        assert!(
            allowed_read["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("这是授权账户的正文内容")
        );

        // 4. 在授权账户下可创建 Markdown 草稿，未授权账户被拒。
        let draft_denied = svc
            .handle_value(json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "create_draft",
                    "arguments": {
                        "account_id": a2,
                        "to": "bob@ex.com",
                        "subject": "未授权",
                        "body": "hi"
                    }
                }
            }))
            .unwrap();
        assert_eq!(draft_denied["result"]["isError"], true);

        let draft_ok = svc
            .handle_value(json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "create_draft",
                    "arguments": {
                        "account_id": a1,
                        "to": ["bob@ex.com"],
                        "subject": "AI 起草周报",
                        "body": "## 本周完成\n- MCP 集成"
                    }
                }
            }))
            .unwrap();
        assert_eq!(draft_ok["result"]["isError"], false);
        let parsed: Value =
            serde_json::from_str(draft_ok["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let draft_id = parsed["draft_id"].as_i64().unwrap();
        let saved = store.load_draft(draft_id).unwrap().unwrap();
        assert_eq!(saved.subject, "AI 起草周报");
        assert_eq!(saved.compose_format, ComposeFormat::Markdown);
    }

    #[test]
    fn http_server_requires_bearer_token_and_serves_jsonrpc() {
        let (_dir, db_path, a1, _a2, _m1, _m2) = setup_db();
        let token = generate_mcp_token();
        {
            let mut store = Store::open(&db_path).unwrap();
            let mut settings = AppSettings::default();
            settings.mcp.enabled = true;
            settings.mcp.auth_token = token.clone();
            settings.mcp.allowed_account_ids = vec![a1];
            store.save_settings(&settings).unwrap();
        }
        // 找一个临时可用端口。
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let handle = McpHttpHandle::start(db_path, port, Arc::new(|_| {})).unwrap();
        std::thread::sleep(Duration::from_millis(60));

        let send_raw = |auth: Option<&str>, body: &str| -> String {
            use std::io::Read;
            let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            let auth_line = auth
                .map(|t| format!("Authorization: Bearer {t}\r\n"))
                .unwrap_or_default();
            let req = format!(
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth_line}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            s.write_all(req.as_bytes()).unwrap();
            let mut resp = String::new();
            s.read_to_string(&mut resp).unwrap();
            resp
        };

        let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
        let unauth = send_raw(None, body);
        assert!(
            unauth.starts_with("HTTP/1.1 401"),
            "无令牌必须 401：{unauth}"
        );

        let ok = send_raw(Some(&token), body);
        assert!(ok.starts_with("HTTP/1.1 200"), "合法令牌应 200：{ok}");
        assert!(ok.contains("mini-mail"));

        drop(handle);
    }

    #[test]
    fn mcp_calendar_tools_list_create_search_and_respect_account_scope() {
        let (_dir, db_path, a1, a2, _m1, _m2) = setup_db();
        {
            let mut store = Store::open(&db_path).unwrap();
            let mut settings = AppSettings::default();
            settings.mcp.enabled = true;
            settings.mcp.allowed_account_ids = vec![a1];
            store.save_settings(&settings).unwrap();
            // 挂一本属于未授权账户 a2 的日历，MCP 绝不能看到它。
            store
                .create_calendar(&crate::calendar::model::Calendar {
                    account_id: Some(a2),
                    kind: crate::calendar::model::CalendarKind::Google,
                    name: "机密私人日历".into(),
                    ..Default::default()
                })
                .unwrap();
        }

        let svc = McpService::new(&db_path, None);
        let cals_resp = svc
            .handle_value(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "list_calendars", "arguments": {} }
            }))
            .unwrap();
        let cals_text = cals_resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(cals_text.contains("我的日程"));
        assert!(!cals_text.contains("机密私人日历"));

        let now = chrono::Utc::now().timestamp();
        let create_resp = svc
            .handle_value(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "create_calendar_event",
                    "arguments": {
                        "title": "MCP 创建的产品对齐会",
                        "start_ts": now + 3600,
                        "end_ts": now + 7200,
                        "location": "线上会议室",
                        "reminder_mins": 15
                    }
                }
            }))
            .unwrap();
        assert_eq!(create_resp["result"]["isError"], false);

        let list_resp = svc
            .handle_value(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "list_calendar_events",
                    "arguments": { "start_ts": now, "end_ts": now + 86_400 }
                }
            }))
            .unwrap();
        let list_text = list_resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(list_text.contains("MCP 创建的产品对齐会"));

        let search_resp = svc
            .handle_value(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "search_calendar_events",
                    "arguments": { "query": "对齐会" }
                }
            }))
            .unwrap();
        let search_text = search_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(search_text.contains("MCP 创建的产品对齐会"));
    }
}
