//! 搜索语法解析、字段匹配、高亮词拆分、命中片段与可视化筛选表单同步。
//!
//! 存储层（判定命中、SQL 下推、截取命中片段）、IMAP 服务端搜索映射与界面层
//! （条件胶囊、列表高亮、筛选面板）全部共用这里的规则，保证各处语义完全一致。
//!
//! 支持的搜索语法（前缀与关键词均不区分大小写，冒号兼容英文 `:` 与中文 `：`）：
//! - 自由词与精确短语：`构建 报告`、`"邮箱客户端 进度"`
//! - 排除词与排除条件：`-广告`、`-"退订 链接"`、`-from:noreply`、`-has:attachment`
//! - 字段限定：`from:`、`to:`（匹配收件人或抄送）、`cc:`、`subject:`、`body:`、
//!   `filename:`（别名 `file:` / `attachment:`）
//! - 状态条件：`has:attachment`（别名 `has:attachments` / `has:file` / `has:附件`）、
//!   `is:unread` / `is:read` / `is:flagged`（`is:starred`）/ `is:draft` / `is:answered`（均支持中文别名）
//! - 日期条件：`after:` / `since:` / `newer_than:`、`before:` / `until:` / `older_than:`，
//!   支持 `YYYY-MM-DD`、`YYYY/MM/DD` 以及 `today` / `yesterday` / `7d` / `2w` / `3m` / `1y`

use std::ops::Range;

use chrono::{Duration, Local, NaiveDate, TimeZone};

use crate::model::{Address, FolderRole, MessageSummary};

/// 一条搜索结果。
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub message: MessageSummary,
    /// 关键词只出现在正文、附件名或未在首行显示的收件人里时的上下文片段（单行）；
    /// 关键词都能在列表可见文字（发件人、主题、预览）里看到时为 `None`。
    pub snippet: Option<String>,
}

/// 布尔/状态筛选类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StatusFilter {
    HasAttachment,
    Unread,
    Read,
    Flagged,
    Draft,
    Answered,
}

impl StatusFilter {
    fn label(self, negated: bool) -> &'static str {
        match (self, negated) {
            (StatusFilter::HasAttachment, false) => "有附件",
            (StatusFilter::HasAttachment, true) => "无附件",
            (StatusFilter::Unread, false) => "未读",
            (StatusFilter::Unread, true) => "已读",
            (StatusFilter::Read, false) => "已读",
            (StatusFilter::Read, true) => "未读",
            (StatusFilter::Flagged, false) => "已星标",
            (StatusFilter::Flagged, true) => "未星标",
            (StatusFilter::Draft, false) => "草稿",
            (StatusFilter::Draft, true) => "非草稿",
            (StatusFilter::Answered, false) => "已回复",
            (StatusFilter::Answered, true) => "未回复",
        }
    }
}

/// 文本匹配目标字段。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextField {
    /// 全字段（发件人、收件人/抄送、主题、预览、正文、非内嵌附件名）。
    Any,
    From,
    /// 收件人 To 或抄送 Cc。
    To,
    Cc,
    Subject,
    Body,
    /// 非内嵌附件文件名。
    Filename,
}

/// 日期边界方向。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DateBoundKind {
    /// 邮件时间 >= 指定本地日期 00:00:00。
    After,
    /// 邮件时间 < 指定本地日期 00:00:00。
    Before,
}

/// 已解析的日期规格。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DateSpec {
    pub date: NaiveDate,
    /// 原始写法（如 `"7d"`、`"2026-12-01"`），用于胶囊展示与回写。
    pub raw: String,
    /// 若为相对时间写法（如 `7d` / `30d` / `90d`），记录对应天数。
    pub relative_days: Option<u32>,
}

/// 单条解析后的搜索条件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchClauseKind {
    Text {
        field: TextField,
        /// 小写化后的匹配文本。
        value: String,
        /// 原始大小写文本（用于胶囊展示）。
        display: String,
    },
    Status(StatusFilter),
    Date {
        kind: DateBoundKind,
        spec: DateSpec,
    },
}

/// 单条条件及它在原查询串中的字节位置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchClause {
    pub kind: SearchClauseKind,
    pub negated: bool,
    pub span: Range<usize>,
}

impl SearchClause {
    /// 是否属于结构化高级条件（除正向全字段自由词外均视为结构化条件）。
    pub fn is_structured(&self) -> bool {
        !matches!(
            (&self.kind, self.negated),
            (
                SearchClauseKind::Text {
                    field: TextField::Any,
                    ..
                },
                false
            )
        )
    }

    /// 供条件胶囊展示的简明中文标签。
    pub fn chip_label(&self) -> String {
        match &self.kind {
            SearchClauseKind::Text { field, display, .. } => {
                let prefix = match field {
                    TextField::Any => "",
                    TextField::From => "发件人: ",
                    TextField::To => "收件人: ",
                    TextField::Cc => "抄送: ",
                    TextField::Subject => "主题: ",
                    TextField::Body => "正文: ",
                    TextField::Filename => "附件: ",
                };
                if self.negated {
                    format!("排除 {prefix}{display}")
                } else {
                    format!("{prefix}{display}")
                }
            }
            SearchClauseKind::Status(status) => status.label(self.negated).to_owned(),
            SearchClauseKind::Date { kind, spec } => {
                let effective_kind = if self.negated {
                    match kind {
                        DateBoundKind::After => DateBoundKind::Before,
                        DateBoundKind::Before => DateBoundKind::After,
                    }
                } else {
                    *kind
                };
                match (effective_kind, spec.relative_days) {
                    (DateBoundKind::After, Some(0)) => "今天".to_owned(),
                    (DateBoundKind::After, Some(1)) => "昨天起".to_owned(),
                    (DateBoundKind::After, Some(d)) => format!("近 {d} 天"),
                    (DateBoundKind::Before, Some(d)) if d > 0 => format!("{d} 天前"),
                    (DateBoundKind::After, _) => format!("晚于 {}", spec.date.format("%Y-%m-%d")),
                    (DateBoundKind::Before, _) => format!("早于 {}", spec.date.format("%Y-%m-%d")),
                }
            }
        }
    }
}

/// 界面展示的一枚结构化条件胶囊。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchChip {
    pub label: String,
    pub span: Range<usize>,
}

/// 列表各栏分别使用的高亮关键词（均已转小写去重，不含排除词）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HighlightTerms {
    /// 发件人栏高亮词（自由词 + `from:`）。
    pub from: Vec<String>,
    /// 收件人栏高亮词（自由词 + `to:` + `cc:`，已发送/草稿箱首行使用）。
    pub to: Vec<String>,
    /// 主题栏高亮词（自由词 + `subject:`）。
    pub subject: Vec<String>,
    /// 预览与命中片段栏高亮词（自由词 + `body:` + `filename:` + `to:` + `cc:`）。
    pub preview: Vec<String>,
}

impl HighlightTerms {
    pub fn is_empty(&self) -> bool {
        self.from.is_empty()
            && self.to.is_empty()
            && self.subject.is_empty()
            && self.preview.is_empty()
    }
}

/// 解析后的完整结构化搜索查询。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchQuery {
    pub clauses: Vec<SearchClause>,
    /// 语法格式有误（如无法识别的日期值）时生成的温和中文提示；存在时本次搜索不匹配任何邮件。
    pub warnings: Vec<String>,
}

impl SearchQuery {
    /// 没有任何条件且没有语法警告时为空查询。
    pub fn is_empty(&self) -> bool {
        self.clauses.is_empty() && self.warnings.is_empty()
    }

    /// 是否包含结构化筛选条件（用于高亮筛选按钮、展示条件胶囊）。
    pub fn has_structured_filters(&self) -> bool {
        self.clauses.iter().any(SearchClause::is_structured)
    }

    /// 供界面展示的结构化条件胶囊列表。
    pub fn chips(&self) -> Vec<SearchChip> {
        self.clauses
            .iter()
            .filter(|c| c.is_structured())
            .map(|c| SearchChip {
                label: c.chip_label(),
                span: c.span.clone(),
            })
            .collect()
    }

    /// 是否有语法警告（例如无效日期）。
    pub fn has_warnings(&self) -> bool {
        !self.warnings.is_empty()
    }

    /// 按列表区域拆分的正向高亮词。
    pub fn highlight_terms(&self) -> HighlightTerms {
        let mut out = HighlightTerms::default();
        for clause in &self.clauses {
            if clause.negated {
                continue;
            }
            if let SearchClauseKind::Text { field, value, .. } = &clause.kind {
                if value.is_empty() {
                    continue;
                }
                match field {
                    TextField::Any => {
                        push_unique(&mut out.from, value);
                        push_unique(&mut out.to, value);
                        push_unique(&mut out.subject, value);
                        push_unique(&mut out.preview, value);
                    }
                    TextField::From => push_unique(&mut out.from, value),
                    TextField::To | TextField::Cc => {
                        push_unique(&mut out.to, value);
                        push_unique(&mut out.preview, value);
                    }
                    TextField::Subject => push_unique(&mut out.subject, value),
                    TextField::Body | TextField::Filename => push_unique(&mut out.preview, value),
                }
            }
        }
        out
    }

    /// 提取可下推到 SQL 的简单约束（布尔标记与时间戳范围）。
    pub fn sql_constraints(&self) -> SqlConstraints {
        let mut c = SqlConstraints::default();
        if !self.warnings.is_empty() {
            c.impossible = true;
            return c;
        }
        for clause in &self.clauses {
            match &clause.kind {
                SearchClauseKind::Status(status) => {
                    let want = !clause.negated;
                    match status {
                        StatusFilter::HasAttachment => {
                            combine_bool(&mut c.has_attachments, want, &mut c.impossible);
                        }
                        StatusFilter::Unread => {
                            combine_bool(&mut c.seen, !want, &mut c.impossible);
                        }
                        StatusFilter::Read => {
                            combine_bool(&mut c.seen, want, &mut c.impossible);
                        }
                        StatusFilter::Flagged => {
                            combine_bool(&mut c.flagged, want, &mut c.impossible);
                        }
                        StatusFilter::Draft => {
                            combine_bool(&mut c.draft, want, &mut c.impossible);
                        }
                        StatusFilter::Answered => {
                            combine_bool(&mut c.answered, want, &mut c.impossible);
                        }
                    }
                }
                SearchClauseKind::Date { kind, spec } => {
                    let ts = local_day_start_timestamp(spec.date);
                    let effective = if clause.negated {
                        match kind {
                            DateBoundKind::After => DateBoundKind::Before,
                            DateBoundKind::Before => DateBoundKind::After,
                        }
                    } else {
                        *kind
                    };
                    match effective {
                        DateBoundKind::After => {
                            c.date_gte = Some(c.date_gte.map_or(ts, |prev| prev.max(ts)));
                        }
                        DateBoundKind::Before => {
                            c.date_lt = Some(c.date_lt.map_or(ts, |prev| prev.min(ts)));
                        }
                    }
                }
                SearchClauseKind::Text { .. } => {}
            }
        }
        if let (Some(gte), Some(lt)) = (c.date_gte, c.date_lt)
            && gte >= lt
        {
            c.impossible = true;
        }
        c
    }

    /// 是否只包含正向全字段纯 ASCII 字母数字词（可走 FTS5 倒排索引快速召回）。
    pub fn simple_fts_terms(&self) -> Option<Vec<&str>> {
        if self.clauses.is_empty() || !self.warnings.is_empty() {
            return None;
        }
        let mut terms = Vec::with_capacity(self.clauses.len());
        for clause in &self.clauses {
            if clause.negated {
                return None;
            }
            match &clause.kind {
                SearchClauseKind::Text {
                    field: TextField::Any,
                    value,
                    ..
                } if !value.is_empty() && value.chars().all(|c| c.is_ascii_alphanumeric()) => {
                    terms.push(value.as_str());
                }
                _ => return None,
            }
        }
        Some(terms)
    }

    /// 精确判定单封邮件是否满足全部查询条件。
    ///
    /// `attachments` 为该邮件非内嵌附件的文件名切片（如从 `messages_fts.attachments` 按行拆分）。
    pub fn matches(&self, message: &MessageSummary, body_text: &str, attachments: &[&str]) -> bool {
        if !self.warnings.is_empty() {
            return false;
        }
        if self.clauses.is_empty() {
            return true;
        }
        let from_str = message
            .from
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        let to_str = format_addresses(&message.to);
        let cc_str = format_addresses(&message.cc);
        let all_recipients = if cc_str.is_empty() {
            to_str.clone()
        } else if to_str.is_empty() {
            cc_str.clone()
        } else {
            format!("{to_str} {cc_str}")
        };

        for clause in &self.clauses {
            let matched = match &clause.kind {
                SearchClauseKind::Text { field, value, .. } => match field {
                    TextField::Any => {
                        contains_ignore_case(&message.subject, value)
                            || contains_ignore_case(&from_str, value)
                            || contains_ignore_case(&all_recipients, value)
                            || contains_ignore_case(&message.preview, value)
                            || contains_ignore_case(body_text, value)
                            || attachments
                                .iter()
                                .any(|name| contains_ignore_case(name, value))
                    }
                    TextField::From => contains_ignore_case(&from_str, value),
                    TextField::To => contains_ignore_case(&all_recipients, value),
                    TextField::Cc => contains_ignore_case(&cc_str, value),
                    TextField::Subject => contains_ignore_case(&message.subject, value),
                    TextField::Body => {
                        contains_ignore_case(body_text, value)
                            || contains_ignore_case(&message.preview, value)
                    }
                    TextField::Filename => attachments
                        .iter()
                        .any(|name| contains_ignore_case(name, value)),
                },
                SearchClauseKind::Status(status) => match status {
                    StatusFilter::HasAttachment => message.has_attachments,
                    StatusFilter::Unread => !message.flags.seen,
                    StatusFilter::Read => message.flags.seen,
                    StatusFilter::Flagged => message.flags.flagged,
                    StatusFilter::Draft => message.flags.draft,
                    StatusFilter::Answered => message.flags.answered,
                },
                SearchClauseKind::Date { kind, spec } => {
                    let ts = local_day_start_timestamp(spec.date);
                    match kind {
                        DateBoundKind::After => message.date >= ts,
                        DateBoundKind::Before => message.date < ts,
                    }
                }
            };
            if matched == clause.negated {
                return false;
            }
        }
        true
    }

    /// 仅校验服务端搜索拉回的邮件摘要是否与本地状态/日期/信头条件冲突（正文未下载时不否定正文/附件条件）。
    pub fn matches_remote_summary(&self, message: &MessageSummary) -> bool {
        if !self.warnings.is_empty() {
            return false;
        }
        let from_str = message
            .from
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        let to_str = format_addresses(&message.to);
        let cc_str = format_addresses(&message.cc);
        let all_recipients = if cc_str.is_empty() {
            to_str.clone()
        } else if to_str.is_empty() {
            cc_str.clone()
        } else {
            format!("{to_str} {cc_str}")
        };

        for clause in &self.clauses {
            let check = match &clause.kind {
                SearchClauseKind::Status(status) => Some(match status {
                    StatusFilter::HasAttachment => message.has_attachments,
                    StatusFilter::Unread => !message.flags.seen,
                    StatusFilter::Read => message.flags.seen,
                    StatusFilter::Flagged => message.flags.flagged,
                    StatusFilter::Draft => message.flags.draft,
                    StatusFilter::Answered => message.flags.answered,
                }),
                SearchClauseKind::Date { kind, spec } => {
                    let ts = local_day_start_timestamp(spec.date);
                    Some(match kind {
                        DateBoundKind::After => message.date >= ts,
                        DateBoundKind::Before => message.date < ts,
                    })
                }
                SearchClauseKind::Text { field, value, .. } => match field {
                    TextField::From => Some(contains_ignore_case(&from_str, value)),
                    TextField::To => Some(contains_ignore_case(&all_recipients, value)),
                    TextField::Cc => Some(contains_ignore_case(&cc_str, value)),
                    TextField::Subject => Some(contains_ignore_case(&message.subject, value)),
                    // 正文与附件名在远程信头拉回时尚未下载，信任服务端 TEXT 命中结果。
                    TextField::Any | TextField::Body | TextField::Filename => None,
                },
            };
            if let Some(matched) = check
                && matched == clause.negated
            {
                return false;
            }
        }
        true
    }
}

/// 可直接下推到 SQLite `WHERE` 的结构化约束。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SqlConstraints {
    pub impossible: bool,
    pub seen: Option<bool>,
    pub flagged: Option<bool>,
    pub draft: Option<bool>,
    pub answered: Option<bool>,
    pub has_attachments: Option<bool>,
    pub date_gte: Option<i64>,
    pub date_lt: Option<i64>,
}

/// 可视化筛选面板的时间快捷预设。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DatePreset {
    #[default]
    Any,
    Last7Days,
    Last30Days,
    Last90Days,
    Custom,
}

impl DatePreset {
    pub fn label(self) -> &'static str {
        match self {
            DatePreset::Any => "不限",
            DatePreset::Last7Days => "近 7 天",
            DatePreset::Last30Days => "近 30 天",
            DatePreset::Last90Days => "近 90 天",
            DatePreset::Custom => "自定义",
        }
    }
}

/// 轻量可视化高级筛选表单状态（与搜索框语法双向同步）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchFilterForm {
    pub from: String,
    pub to: String,
    pub subject: String,
    pub filename: String,
    pub exclude: String,
    pub date_preset: DatePreset,
    /// 自定义起始日期（`YYYY-MM-DD`，含当天）。
    pub after_date: String,
    /// 自定义早于日期（`YYYY-MM-DD`，不含当天）。
    pub before_date: String,
    pub has_attachment: bool,
    pub unread_only: bool,
    pub flagged_only: bool,
}

impl SearchFilterForm {
    /// 从当前搜索框文本解析出可视化表单的初始值。
    pub fn from_query(query: &str) -> Self {
        Self::from_query_at(query, Local::now().date_naive())
    }

    pub fn from_query_at(query: &str, today: NaiveDate) -> Self {
        let parsed = parse_query_at(query, today);
        let mut form = Self::default();
        let mut froms = Vec::new();
        let mut tos = Vec::new();
        let mut subjects = Vec::new();
        let mut filenames = Vec::new();
        let mut excludes = Vec::new();
        let mut after_spec: Option<&DateSpec> = None;
        let mut before_spec: Option<&DateSpec> = None;

        for clause in &parsed.clauses {
            match (&clause.kind, clause.negated) {
                (
                    SearchClauseKind::Text {
                        field: TextField::From,
                        display,
                        ..
                    },
                    false,
                ) => froms.push(display.as_str()),
                (
                    SearchClauseKind::Text {
                        field: TextField::To,
                        display,
                        ..
                    },
                    false,
                ) => tos.push(display.as_str()),
                (
                    SearchClauseKind::Text {
                        field: TextField::Subject,
                        display,
                        ..
                    },
                    false,
                ) => subjects.push(display.as_str()),
                (
                    SearchClauseKind::Text {
                        field: TextField::Filename,
                        display,
                        ..
                    },
                    false,
                ) => filenames.push(display.as_str()),
                (
                    SearchClauseKind::Text {
                        field: TextField::Any,
                        display,
                        ..
                    },
                    true,
                ) => excludes.push(display.as_str()),
                (SearchClauseKind::Status(StatusFilter::HasAttachment), false) => {
                    form.has_attachment = true;
                }
                (SearchClauseKind::Status(StatusFilter::Unread), false) => {
                    form.unread_only = true;
                }
                (SearchClauseKind::Status(StatusFilter::Flagged), false) => {
                    form.flagged_only = true;
                }
                (
                    SearchClauseKind::Date {
                        kind: DateBoundKind::After,
                        spec,
                    },
                    false,
                ) => after_spec = Some(spec),
                (
                    SearchClauseKind::Date {
                        kind: DateBoundKind::Before,
                        spec,
                    },
                    false,
                ) => before_spec = Some(spec),
                _ => {}
            }
        }

        form.from = join_form_values(&froms);
        form.to = join_form_values(&tos);
        form.subject = join_form_values(&subjects);
        form.filename = join_form_values(&filenames);
        form.exclude = excludes
            .into_iter()
            .map(quote_if_needed)
            .collect::<Vec<_>>()
            .join(" ");

        match (after_spec, before_spec) {
            (Some(spec), None) if spec.relative_days == Some(7) => {
                form.date_preset = DatePreset::Last7Days;
            }
            (Some(spec), None) if spec.relative_days == Some(30) => {
                form.date_preset = DatePreset::Last30Days;
            }
            (Some(spec), None) if spec.relative_days == Some(90) => {
                form.date_preset = DatePreset::Last90Days;
            }
            (Some(_), _) | (None, Some(_)) => {
                form.date_preset = DatePreset::Custom;
                if let Some(a) = after_spec {
                    form.after_date = a.date.format("%Y-%m-%d").to_string();
                }
                if let Some(b) = before_spec {
                    form.before_date = b.date.format("%Y-%m-%d").to_string();
                }
            }
            (None, None) => {
                form.date_preset = DatePreset::Any;
            }
        }
        form
    }

    /// 表单中是否有任何已填写的筛选条件。
    pub fn has_any(&self) -> bool {
        !self.from.trim().is_empty()
            || !self.to.trim().is_empty()
            || !self.subject.trim().is_empty()
            || !self.filename.trim().is_empty()
            || !self.exclude.trim().is_empty()
            || self.date_preset != DatePreset::Any
            || self.has_attachment
            || self.unread_only
            || self.flagged_only
    }

    /// 清空所有表单条件。
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// 校验自定义日期格式与区间合法性，返回可读错误提示。
    pub fn validate(&self) -> Option<String> {
        if self.date_preset != DatePreset::Custom {
            return None;
        }
        let today = Local::now().date_naive();
        let after = if self.after_date.trim().is_empty() {
            None
        } else {
            match parse_date_spec(self.after_date.trim(), today) {
                Some(spec) => Some(spec.date),
                None => return Some("起始日期请按 YYYY-MM-DD 格式填写（如 2026-12-01）".into()),
            }
        };
        let before = if self.before_date.trim().is_empty() {
            None
        } else {
            match parse_date_spec(self.before_date.trim(), today) {
                Some(spec) => Some(spec.date),
                None => return Some("早于日期请按 YYYY-MM-DD 格式填写（如 2026-12-31）".into()),
            }
        };
        if let (Some(a), Some(b)) = (after, before)
            && a >= b
        {
            return Some("「早于日期」必须晚于「起始日期」".into());
        }
        None
    }

    /// 将表单条件合成为规范搜索语法，并保留 `current_query` 中由用户手写的自由关键词及表单未托管的条件。
    pub fn apply_to_query(&self, current_query: &str) -> String {
        self.apply_to_query_at(current_query, Local::now().date_naive())
    }

    pub fn apply_to_query_at(&self, current_query: &str, today: NaiveDate) -> String {
        let parsed = parse_query_at(current_query, today);
        let mut parts: Vec<String> = Vec::new();

        // 保留原搜索串里的自由关键词以及表单未直接托管的条件（如 cc: / body: / -from: / is:read 等）。
        for clause in &parsed.clauses {
            if !is_form_managed_clause(clause)
                && let Some(raw) = current_query.get(clause.span.clone())
            {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_owned());
                }
            }
        }

        for v in split_form_values(&self.from) {
            parts.push(format!("from:{}", quote_if_needed(v)));
        }
        for v in split_form_values(&self.to) {
            parts.push(format!("to:{}", quote_if_needed(v)));
        }
        for v in split_form_values(&self.subject) {
            parts.push(format!("subject:{}", quote_if_needed(v)));
        }
        for v in split_form_values(&self.filename) {
            parts.push(format!("filename:{}", quote_if_needed(v)));
        }
        if self.has_attachment {
            parts.push("has:attachment".to_owned());
        }
        if self.unread_only {
            parts.push("is:unread".to_owned());
        }
        if self.flagged_only {
            parts.push("is:flagged".to_owned());
        }
        match self.date_preset {
            DatePreset::Any => {}
            DatePreset::Last7Days => parts.push("after:7d".to_owned()),
            DatePreset::Last30Days => parts.push("after:30d".to_owned()),
            DatePreset::Last90Days => parts.push("after:90d".to_owned()),
            DatePreset::Custom => {
                if let Some(v) = non_empty_trimmed(&self.after_date) {
                    let normalized = parse_date_spec(v, today)
                        .map_or_else(|| v.to_owned(), |s| s.date.format("%Y-%m-%d").to_string());
                    parts.push(format!("after:{normalized}"));
                }
                if let Some(v) = non_empty_trimmed(&self.before_date) {
                    let normalized = parse_date_spec(v, today)
                        .map_or_else(|| v.to_owned(), |s| s.date.format("%Y-%m-%d").to_string());
                    parts.push(format!("before:{normalized}"));
                }
            }
        }
        for tok in split_respecting_quotes(&self.exclude) {
            let clean = tok.trim_start_matches('-').trim();
            if !clean.is_empty() {
                parts.push(format!("-{}", quote_if_needed(clean)));
            }
        }

        parts.join(" ")
    }
}

fn is_form_managed_clause(clause: &SearchClause) -> bool {
    matches!(
        (&clause.kind, clause.negated),
        (
            SearchClauseKind::Text {
                field: TextField::From | TextField::To | TextField::Subject | TextField::Filename,
                ..
            },
            false
        ) | (
            SearchClauseKind::Text {
                field: TextField::Any,
                ..
            },
            true
        ) | (
            SearchClauseKind::Status(
                StatusFilter::HasAttachment | StatusFilter::Unread | StatusFilter::Flagged
            ),
            false
        ) | (SearchClauseKind::Date { .. }, false)
    )
}

/// 片段在命中处之前保留的字符数。
const SNIPPET_LEAD_CHARS: usize = 12;
/// 片段最多保留的字符数（列表里只显示一行，够填满即可）。
const SNIPPET_MAX_CHARS: usize = 90;
/// 列表单行预览能稳妥看到的开头字符数；关键词仅出现在此之后时易被 `truncate()` 截断，
/// 仍需居中截取片段让用户直接看到命中高亮。
const PREVIEW_VISIBLE_LEAD_CHARS: usize = 18;

/// 解析搜索框字符串为结构化 [`SearchQuery`]（以当前本地日期为基准）。
pub fn parse_query(query: &str) -> SearchQuery {
    parse_query_at(query, Local::now().date_naive())
}

/// 以指定本地日期 `today` 为基准解析搜索查询（便于测试相对日期）。
pub fn parse_query_at(query: &str, today: NaiveDate) -> SearchQuery {
    let mut out = SearchQuery::default();
    let tokens = tokenize_query(query);
    for tok in tokens {
        parse_token(&tok, today, &mut out);
    }
    out
}

/// 从原始搜索串中精准移除某个条件的字节范围并规整多余空格。
pub fn remove_query_span(query: &str, span: Range<usize>) -> String {
    if span.start > span.end
        || span.end > query.len()
        || !query.is_char_boundary(span.start)
        || !query.is_char_boundary(span.end)
    {
        return query.to_owned();
    }
    let left = query[..span.start].trim_end();
    let right = query[span.end..].trim_start();
    match (left.is_empty(), right.is_empty()) {
        (true, true) => String::new(),
        (true, false) => right.to_owned(),
        (false, true) => left.to_owned(),
        (false, false) => format!("{left} {right}"),
    }
}

/// 把搜索框里的内容拆成正向自由高亮词（保留向后兼容；列表推荐改用 [`SearchQuery::highlight_terms`]）。
pub fn query_terms(query: &str) -> Vec<String> {
    let parsed = parse_query(query);
    let mut terms = Vec::new();
    for clause in &parsed.clauses {
        if clause.negated {
            continue;
        }
        if let SearchClauseKind::Text { value, .. } = &clause.kind
            && !value.is_empty()
        {
            push_unique(&mut terms, value);
        }
    }
    terms
}

/// 不区分大小写地判定 `haystack` 是否包含 `needle`（`needle` 须已转小写）。
pub fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    find_ignore_case(haystack, needle, 0).is_some()
}

/// 不区分大小写地在 `haystack` 里从字节偏移 `from` 起查找 `needle`（`needle` 须已转小写）。
///
/// 返回的是 `haystack` 原文中的字节范围，可直接用来切片。
pub fn find_ignore_case(haystack: &str, needle: &str, from: usize) -> Option<Range<usize>> {
    if needle.is_empty() || from > haystack.len() {
        return None;
    }
    let first = needle.chars().next()?;
    for (offset, c) in haystack[from..].char_indices() {
        let start = from + offset;
        // 快速排除：首字符转小写后对不上就跳过。
        if !c.to_lowercase().next().is_some_and(|lc| lc == first) {
            continue;
        }
        if let Some(end) = match_at(haystack, start, needle) {
            return Some(start..end);
        }
    }
    None
}

/// `haystack[start..]` 是否以 `needle` 开头（逐字符转小写比较）；是则返回匹配结束的字节偏移。
fn match_at(haystack: &str, start: usize, needle: &str) -> Option<usize> {
    let mut want = needle.chars();
    let mut pending = want.next();
    for (offset, c) in haystack[start..].char_indices() {
        for lc in c.to_lowercase() {
            match pending {
                Some(w) if w == lc => pending = want.next(),
                Some(_) => return None,
                // 需要的字符已经比完，但这个大写字符转小写后还多出字符：不算完整匹配。
                None => return None,
            }
        }
        if pending.is_none() {
            return Some(start + offset + c.len_utf8());
        }
    }
    None
}

/// `text` 中所有关键词出现的位置，按起点排序并合并重叠部分。
pub fn match_ranges(text: &str, terms: &[String]) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    for term in terms {
        let mut from = 0;
        while let Some(found) = find_ignore_case(text, term, from) {
            from = found.end;
            ranges.push(found);
        }
    }
    ranges.sort_by_key(|r| r.start);
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

/// 若有关键词在列表可见的文字（发件人、主题、预览）里都找不到、只在正文里，
/// 返回正文中第一个这类关键词附近的一行片段；否则返回 `None`。
pub fn body_snippet(message: &MessageSummary, body_text: &str, terms: &[String]) -> Option<String> {
    let from = message
        .from
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    let visible = [
        from.as_str(),
        message.subject.as_str(),
        message.preview.as_str(),
    ];
    let hidden = terms.iter().find(|term| {
        visible
            .iter()
            .all(|text| find_ignore_case(text, term, 0).is_none())
    })?;
    let body = collapse_whitespace(body_text);
    let found = find_ignore_case(&body, hidden, 0)?;
    Some(snippet_around(&body, found.start))
}

/// 根据结构化查询计算命中片段：优先解释“为何这封邮件会命中”（附件名、正文深处或收件人/抄送）。
pub fn hit_snippet(
    message: &MessageSummary,
    body_text: &str,
    attachments: &[&str],
    query: &SearchQuery,
    folder_role: Option<FolderRole>,
) -> Option<String> {
    // 1. 显式 `filename:` 命中：直接标出命中的附件文件名。
    for clause in &query.clauses {
        if !clause.negated
            && let SearchClauseKind::Text {
                field: TextField::Filename,
                value,
                ..
            } = &clause.kind
            && let Some(name) = attachments
                .iter()
                .find(|name| contains_ignore_case(name, value))
        {
            return Some(format!("附件：{name}"));
        }
    }

    // 2. 显式 `body:` 命中，且预览开头看不到该关键词时截取正文片段。
    for clause in &query.clauses {
        if !clause.negated
            && let SearchClauseKind::Text {
                field: TextField::Body,
                value,
                ..
            } = &clause.kind
            && !is_visible_near_start(&message.preview, value)
        {
            let body = collapse_whitespace(body_text);
            if let Some(found) = find_ignore_case(&body, value, 0) {
                return Some(snippet_around(&body, found.start));
            }
            let preview = collapse_whitespace(&message.preview);
            if let Some(found) = find_ignore_case(&preview, value, 0) {
                return Some(snippet_around(&preview, found.start));
            }
        }
    }

    // 3. 自由关键词不在列表可见开头文字中时，依次在正文、预览后段、附件名、收件人/抄送里定位片段。
    let shows_recipients_in_header =
        matches!(folder_role, Some(FolderRole::Sent | FolderRole::Drafts));
    let header_who = if shows_recipients_in_header {
        message
            .to
            .first()
            .map(ToString::to_string)
            .unwrap_or_default()
    } else {
        message
            .from
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default()
    };

    let free_terms: Vec<&str> = query
        .clauses
        .iter()
        .filter(|c| !c.negated)
        .filter_map(|c| match &c.kind {
            SearchClauseKind::Text {
                field: TextField::Any,
                value,
                ..
            } => Some(value.as_str()),
            _ => None,
        })
        .collect();

    for term in free_terms {
        if contains_ignore_case(&header_who, term)
            || contains_ignore_case(&message.subject, term)
            || is_visible_near_start(&message.preview, term)
        {
            continue;
        }
        let body = collapse_whitespace(body_text);
        if let Some(found) = find_ignore_case(&body, term, 0) {
            return Some(snippet_around(&body, found.start));
        }
        let preview = collapse_whitespace(&message.preview);
        if let Some(found) = find_ignore_case(&preview, term, 0) {
            return Some(snippet_around(&preview, found.start));
        }
        if let Some(name) = attachments
            .iter()
            .find(|name| contains_ignore_case(name, term))
        {
            return Some(format!("附件：{name}"));
        }
        if let Some(addr) = find_matching_address(&message.to, term) {
            return Some(format!("收件人：{addr}"));
        }
        if let Some(addr) = find_matching_address(&message.cc, term) {
            return Some(format!("抄送：{addr}"));
        }
    }

    // 4. 显式 `to:` / `cc:` 命中且不在首行可见联系人中时，展示对应的收件人或抄送。
    for clause in &query.clauses {
        if clause.negated {
            continue;
        }
        match &clause.kind {
            SearchClauseKind::Text {
                field: TextField::To,
                value,
                ..
            } => {
                if shows_recipients_in_header && contains_ignore_case(&header_who, value) {
                    continue;
                }
                if let Some(addr) = find_matching_address(&message.to, value) {
                    return Some(format!("收件人：{addr}"));
                }
                if let Some(addr) = find_matching_address(&message.cc, value) {
                    return Some(format!("抄送：{addr}"));
                }
            }
            SearchClauseKind::Text {
                field: TextField::Cc,
                value,
                ..
            } => {
                if let Some(addr) = find_matching_address(&message.cc, value) {
                    return Some(format!("抄送：{addr}"));
                }
            }
            _ => {}
        }
    }

    None
}

/// 将收件人/抄送列表格式化成可检索文本（姓名与邮箱并用空格连接）。
pub fn format_addresses(addrs: &[Address]) -> String {
    let mut out = String::new();
    for addr in addrs {
        if let Some(name) = &addr.name
            && !name.trim().is_empty()
        {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(name.trim());
        }
        if !addr.email.trim().is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(addr.email.trim());
        }
    }
    out
}

/// 解析 `YYYY-MM-DD`、`YYYY/MM/DD` 或相对日期（`today`、`yesterday`、`7d`、`2w`、`3m`、`1y`）。
pub fn parse_date_spec(raw: &str, today: NaiveDate) -> Option<DateSpec> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "today" | "今天" => {
            return Some(DateSpec {
                date: today,
                raw: trimmed.to_owned(),
                relative_days: Some(0),
            });
        }
        "yesterday" | "昨天" => {
            return Some(DateSpec {
                date: today - Duration::days(1),
                raw: trimmed.to_owned(),
                relative_days: Some(1),
            });
        }
        _ => {}
    }

    // 相对时长：`7d` / `2w` / `3m` / `1y`（严格按字符边界切分，避免非 ASCII/中文结尾 panic）。
    if let Some(unit) = lower.chars().next_back()
        && unit.is_ascii()
    {
        let split_at = lower.len() - unit.len_utf8();
        let num_part = &lower[..split_at];
        if !num_part.is_empty()
            && num_part.bytes().all(|b| b.is_ascii_digit())
            && let Ok(n) = num_part.parse::<u32>()
            && n > 0
            && n <= 36500
        {
            let days = match unit {
                'd' => Some(n),
                'w' => n.checked_mul(7),
                'm' => n.checked_mul(30),
                'y' => n.checked_mul(365),
                _ => None,
            };
            if let Some(days) = days {
                let date = today - Duration::days(i64::from(days));
                return Some(DateSpec {
                    date,
                    raw: lower,
                    relative_days: Some(days),
                });
            }
        }
    }

    // 绝对日期：`YYYY-MM-DD` 或 `YYYY/MM/DD`（允许单数字月/日，如 `2026-1-5`）。
    let sep = if trimmed.contains('-') {
        '-'
    } else if trimmed.contains('/') {
        '/'
    } else {
        return None;
    };
    let mut parts = trimmed.split(sep);
    let y: i32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1970..=2100).contains(&y) {
        return None;
    }
    let date = NaiveDate::from_ymd_opt(y, m, d)?;
    Some(DateSpec {
        date,
        raw: date.format("%Y-%m-%d").to_string(),
        relative_days: None,
    })
}

/// 将本地日历日期转换为当天 `00:00:00` 对应的 Unix 时间戳（秒）。
pub fn local_day_start_timestamp(date: NaiveDate) -> i64 {
    let naive = date
        .and_hms_opt(0, 0, 0)
        .expect("00:00:00 始终是合法本地时刻");
    match Local.from_local_datetime(&naive) {
        chrono::LocalResult::Single(dt) => dt.timestamp(),
        chrono::LocalResult::Ambiguous(a, _) => a.timestamp(),
        chrono::LocalResult::None => naive.and_utc().timestamp(),
    }
}

// ---------------------------------------------------------------------------
// 词法扫描与内部辅助
// ---------------------------------------------------------------------------

struct RawToken {
    text: String,
    span: Range<usize>,
    /// 该 token 是否直接由外层引号包裹（如 `"from:abc"` 应强制视为字面短语而非字段修饰符）。
    quoted_whole: bool,
    /// 该 token 是否以 `-"...` 形式直接包裹排除短语（如 `-"from:abc"`），区别于 `-from:"张 伟"`。
    quoted_after_neg: bool,
}

fn tokenize_query(input: &str) -> Vec<RawToken> {
    let mut tokens = Vec::new();
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // 跳过空白（兼容全角空格等 Unicode 空白）。
        while i < len {
            let ch = input[i..].chars().next().unwrap();
            if ch.is_whitespace() {
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        if i >= len {
            break;
        }
        let start = i;
        let first_ch = input[i..].chars().next().unwrap();
        let mut quoted_whole = false;
        let quoted_after_neg = first_ch == '-' && input[i + 1..].starts_with('"');
        let mut buf = String::new();

        if first_ch == '"' {
            quoted_whole = true;
            i += 1;
            consume_quoted(input, &mut i, &mut buf);
        } else {
            let mut in_quote = false;
            while i < len {
                let ch = input[i..].chars().next().unwrap();
                if in_quote {
                    if ch == '\\' && i + 1 < len && input[i + 1..].starts_with('"') {
                        buf.push('"');
                        i += 2;
                        continue;
                    }
                    if ch == '"' {
                        in_quote = false;
                        i += 1;
                        continue;
                    }
                    buf.push(ch);
                    i += ch.len_utf8();
                } else {
                    if ch.is_whitespace() {
                        break;
                    }
                    if ch == '"' {
                        in_quote = true;
                        i += 1;
                        continue;
                    }
                    buf.push(ch);
                    i += ch.len_utf8();
                }
            }
        }

        if !buf.is_empty() {
            tokens.push(RawToken {
                text: buf,
                span: start..i,
                quoted_whole,
                quoted_after_neg,
            });
        }
    }
    tokens
}

fn consume_quoted(input: &str, i: &mut usize, buf: &mut String) {
    let len = input.len();
    while *i < len {
        let ch = input[*i..].chars().next().unwrap();
        if ch == '\\' && *i + 1 < len && input[*i + 1..].starts_with('"') {
            buf.push('"');
            *i += 2;
            continue;
        }
        if ch == '"' {
            *i += 1;
            break;
        }
        buf.push(ch);
        *i += ch.len_utf8();
    }
}

fn parse_token(tok: &RawToken, today: NaiveDate, out: &mut SearchQuery) {
    if tok.quoted_whole {
        let trimmed = tok.text.trim();
        if !trimmed.is_empty() {
            out.clauses.push(SearchClause {
                kind: SearchClauseKind::Text {
                    field: TextField::Any,
                    value: trimmed.to_lowercase(),
                    display: trimmed.to_owned(),
                },
                negated: false,
                span: tok.span.clone(),
            });
        }
        return;
    }

    let (negated, body) = if let Some(rest) = tok.text.strip_prefix('-')
        && !rest.is_empty()
    {
        (true, rest)
    } else {
        (false, tok.text.as_str())
    };

    // 检查 `key:value` 或中文全角 `key：value`；仅当原串以 `-"...` 开头时按排除自由短语处理，
    // `-from:"张 伟"` 等带引号字段值仍按修饰符解析。
    if !tok.quoted_after_neg
        && let Some((key, val)) = split_modifier(body)
    {
        let key_lower = key.to_ascii_lowercase();
        let val_trimmed = val.trim();

        match key_lower.as_str() {
            "from" | "sender" | "发件人" => {
                if !val_trimmed.is_empty() {
                    out.clauses.push(SearchClause {
                        kind: SearchClauseKind::Text {
                            field: TextField::From,
                            value: val_trimmed.to_lowercase(),
                            display: val_trimmed.to_owned(),
                        },
                        negated,
                        span: tok.span.clone(),
                    });
                }
                return;
            }
            "to" | "收件人" => {
                if !val_trimmed.is_empty() {
                    out.clauses.push(SearchClause {
                        kind: SearchClauseKind::Text {
                            field: TextField::To,
                            value: val_trimmed.to_lowercase(),
                            display: val_trimmed.to_owned(),
                        },
                        negated,
                        span: tok.span.clone(),
                    });
                }
                return;
            }
            "cc" | "抄送" => {
                if !val_trimmed.is_empty() {
                    out.clauses.push(SearchClause {
                        kind: SearchClauseKind::Text {
                            field: TextField::Cc,
                            value: val_trimmed.to_lowercase(),
                            display: val_trimmed.to_owned(),
                        },
                        negated,
                        span: tok.span.clone(),
                    });
                }
                return;
            }
            "subject" | "主题" => {
                if !val_trimmed.is_empty() {
                    out.clauses.push(SearchClause {
                        kind: SearchClauseKind::Text {
                            field: TextField::Subject,
                            value: val_trimmed.to_lowercase(),
                            display: val_trimmed.to_owned(),
                        },
                        negated,
                        span: tok.span.clone(),
                    });
                }
                return;
            }
            "body" | "正文" => {
                if !val_trimmed.is_empty() {
                    out.clauses.push(SearchClause {
                        kind: SearchClauseKind::Text {
                            field: TextField::Body,
                            value: val_trimmed.to_lowercase(),
                            display: val_trimmed.to_owned(),
                        },
                        negated,
                        span: tok.span.clone(),
                    });
                }
                return;
            }
            "filename" | "file" | "attachment" | "附件" => {
                if !val_trimmed.is_empty() {
                    out.clauses.push(SearchClause {
                        kind: SearchClauseKind::Text {
                            field: TextField::Filename,
                            value: val_trimmed.to_lowercase(),
                            display: val_trimmed.to_owned(),
                        },
                        negated,
                        span: tok.span.clone(),
                    });
                }
                return;
            }
            "has" => {
                if val_trimmed.is_empty() {
                    return;
                }
                if matches!(
                    val_trimmed.to_ascii_lowercase().as_str(),
                    "attachment" | "attachments" | "file" | "files"
                ) || val_trimmed == "附件"
                {
                    out.clauses.push(SearchClause {
                        kind: SearchClauseKind::Status(StatusFilter::HasAttachment),
                        negated,
                        span: tok.span.clone(),
                    });
                    return;
                }
            }
            "is" => {
                if val_trimmed.is_empty() {
                    return;
                }
                let status = match val_trimmed.to_ascii_lowercase().as_str() {
                    "unread" | "unseen" => Some(StatusFilter::Unread),
                    "read" | "seen" => Some(StatusFilter::Read),
                    "flagged" | "starred" | "star" => Some(StatusFilter::Flagged),
                    "draft" | "drafts" => Some(StatusFilter::Draft),
                    "answered" | "replied" => Some(StatusFilter::Answered),
                    _ => match val_trimmed {
                        "未读" => Some(StatusFilter::Unread),
                        "已读" => Some(StatusFilter::Read),
                        "星标" | "已星标" => Some(StatusFilter::Flagged),
                        "草稿" => Some(StatusFilter::Draft),
                        "已回复" => Some(StatusFilter::Answered),
                        _ => None,
                    },
                };
                if let Some(status) = status {
                    out.clauses.push(SearchClause {
                        kind: SearchClauseKind::Status(status),
                        negated,
                        span: tok.span.clone(),
                    });
                    return;
                }
            }
            "after" | "since" | "newer_than" => {
                if val_trimmed.is_empty() {
                    return;
                }
                match parse_date_spec(val_trimmed, today) {
                    Some(spec) => out.clauses.push(SearchClause {
                        kind: SearchClauseKind::Date {
                            kind: DateBoundKind::After,
                            spec,
                        },
                        negated,
                        span: tok.span.clone(),
                    }),
                    None => out.warnings.push(format!(
                        "无法识别日期「{val_trimmed}」，可使用 YYYY-MM-DD 或 7d / 30d"
                    )),
                }
                return;
            }
            "before" | "until" | "older_than" => {
                if val_trimmed.is_empty() {
                    return;
                }
                match parse_date_spec(val_trimmed, today) {
                    Some(spec) => out.clauses.push(SearchClause {
                        kind: SearchClauseKind::Date {
                            kind: DateBoundKind::Before,
                            spec,
                        },
                        negated,
                        span: tok.span.clone(),
                    }),
                    None => out.warnings.push(format!(
                        "无法识别日期「{val_trimmed}」，可使用 YYYY-MM-DD 或 7d / 30d"
                    )),
                }
                return;
            }
            _ => {}
        }
    }

    // 退化为全字段自由关键词（或排除词）。
    let trimmed = body.trim();
    if !trimmed.is_empty() {
        out.clauses.push(SearchClause {
            kind: SearchClauseKind::Text {
                field: TextField::Any,
                value: trimmed.to_lowercase(),
                display: trimmed.to_owned(),
            },
            negated,
            span: tok.span.clone(),
        });
    }
}

fn split_modifier(s: &str) -> Option<(&str, &str)> {
    let idx = s.find([':', '：'])?;
    let key = &s[..idx];
    let sep_len = s[idx..].chars().next()?.len_utf8();
    let val = &s[idx + sep_len..];
    if key.is_empty() {
        return None;
    }
    Some((key, val))
}

fn push_unique(list: &mut Vec<String>, value: &str) {
    if !list.iter().any(|existing| existing == value) {
        list.push(value.to_owned());
    }
}

fn combine_bool(slot: &mut Option<bool>, want: bool, impossible: &mut bool) {
    if let Some(prev) = *slot {
        if prev != want {
            *impossible = true;
        }
    } else {
        *slot = Some(want);
    }
}

fn non_empty_trimmed(s: &str) -> Option<&str> {
    let t = s.trim();
    (!t.is_empty()).then_some(t)
}

fn quote_if_needed(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.contains(char::is_whitespace) || trimmed.contains('"') {
        let escaped = trimmed.replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        trimmed.to_owned()
    }
}

fn split_respecting_quotes(input: &str) -> Vec<String> {
    tokenize_query(input).into_iter().map(|t| t.text).collect()
}

fn join_form_values(values: &[&str]) -> String {
    values.join(", ")
}

fn split_form_values(input: &str) -> Vec<&str> {
    input
        .split([',', '，'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}

fn is_visible_near_start(preview: &str, needle: &str) -> bool {
    let Some(found) = find_ignore_case(preview, needle, 0) else {
        return false;
    };
    preview[..found.start].chars().count() <= PREVIEW_VISIBLE_LEAD_CHARS
}

fn find_matching_address(addrs: &[Address], needle: &str) -> Option<String> {
    addrs
        .iter()
        .map(ToString::to_string)
        .find(|s| contains_ignore_case(s, needle))
}

/// 把连续空白（含换行）压成一个空格，并去掉首尾空白；两侧都是中日韩文字时直接相连，不插空格。
fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(64 * 1024));
    for word in text.split_whitespace() {
        let joins_cjk =
            out.chars().next_back().is_some_and(is_cjk) && word.chars().next().is_some_and(is_cjk);
        if !out.is_empty() && !joins_cjk {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// 中日韩文字与全角标点：换行处不需要用空格隔开。
fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{2E80}'..='\u{9FFF}'      // 部首、标点、假名、注音、统一汉字等
        | '\u{AC00}'..='\u{D7AF}'    // 韩文音节
        | '\u{F900}'..='\u{FAFF}'    // 兼容汉字
        | '\u{FF00}'..='\u{FFEF}'    // 全角字符
    )
}

/// 以字节偏移 `at` 处的命中为中心截一段：前面留 [`SNIPPET_LEAD_CHARS`] 个字符，总长不超过 [`SNIPPET_MAX_CHARS`]。
fn snippet_around(text: &str, at: usize) -> String {
    let lead_start = text[..at]
        .char_indices()
        .rev()
        .nth(SNIPPET_LEAD_CHARS - 1)
        .map_or(0, |(i, _)| i);
    let tail = &text[lead_start..];
    let end = tail
        .char_indices()
        .nth(SNIPPET_MAX_CHARS)
        .map_or(tail.len(), |(i, _)| i);
    let mut snippet = String::with_capacity(end + 6);
    if lead_start > 0 {
        snippet.push('…');
    }
    snippet.push_str(tail[..end].trim());
    if end < tail.len() {
        snippet.push('…');
    }
    snippet
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Address, Flags};

    fn summary(subject: &str, preview: &str) -> MessageSummary {
        MessageSummary {
            id: 1,
            account_id: 1,
            folder_id: 1,
            uid: 1,
            message_id: None,
            subject: subject.to_owned(),
            from: Some(Address::new("张伟", "zhang@example.com")),
            reply_to: Vec::new(),
            to: vec![Address::new("李雷", "lilei@qq.com")],
            cc: vec![Address::new("韩梅梅", "han@example.com")],
            date: local_day_start_timestamp(NaiveDate::from_ymd_opt(2026, 12, 10).unwrap()) + 3600,
            preview: preview.to_owned(),
            flags: Flags::default(),
            has_attachments: false,
            size: 0,
            in_reply_to: None,
            references: None,
            sender_auth_aligned: false,
            sender_auth_failed: false,
        }
    }

    #[test]
    fn terms_split_and_lowercase() {
        assert_eq!(query_terms("  Rust  构建 "), vec!["rust", "构建"]);
        assert!(query_terms("   ").is_empty());
    }

    #[test]
    fn find_ignore_case_returns_original_byte_range() {
        let text = "每日 Build 报告";
        let range = find_ignore_case(text, "build", 0).unwrap();
        assert_eq!(&text[range], "Build");
        assert!(find_ignore_case(text, "build", 8).is_none());
        assert_eq!(&text[find_ignore_case(text, "报告", 0).unwrap()], "报告");
    }

    #[test]
    fn match_ranges_merges_overlaps() {
        let text = "Rust rustacean RUST";
        let ranges = match_ranges(text, &["rust".to_owned(), "rustacean".to_owned()]);
        assert_eq!(ranges, vec![0..4, 5..14, 15..19]);
    }

    #[test]
    fn snippet_only_when_term_hidden_in_body() {
        let msg = summary("每日构建报告", "构建耗时 4 分钟");
        let body = "第一行\n\n第二行写着：测试 312 个全部通过，产物已上传。";
        assert!(body_snippet(&msg, body, &["构建".to_owned()]).is_none());
        let snippet = body_snippet(&msg, body, &["产物".to_owned()]).unwrap();
        assert!(snippet.contains("产物已上传"), "{snippet}");
        assert!(!snippet.contains('\n'));
        // 中文换行处直接相连，英文单词之间仍保留空格。
        assert_eq!(
            collapse_whitespace("有空。\n  另外\n附上 the\n\nfile"),
            "有空。另外附上 the file"
        );
    }

    #[test]
    fn snippet_marks_cut_with_ellipsis() {
        let text = "甲".repeat(40) + "命中" + &"乙".repeat(200);
        let snippet = snippet_around(&text, "甲".len() * 40);
        assert!(snippet.starts_with('…') && snippet.ends_with('…'));
        assert!(snippet.contains("命中"));
        assert!(snippet.chars().count() <= SNIPPET_MAX_CHARS + 2);
    }

    #[test]
    fn parse_structured_syntax_quotes_negation_and_dates() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
        let q = parse_query_at(
            r#"from:"张 伟" to：han@example.com subject:"周报 汇总" filename:pdf has:attachment is:unread -广告 -"退订 链接" after:7d before:2026-12-13 进度"#,
            today,
        );
        assert!(q.warnings.is_empty(), "{:?}", q.warnings);
        assert!(q.has_structured_filters());
        assert_eq!(q.clauses.len(), 11);

        let chips = q.chips();
        assert_eq!(chips.len(), 10, "正向自由词『进度』不应生成条件胶囊");
        assert_eq!(chips[0].label, "发件人: 张 伟");
        assert_eq!(chips[1].label, "收件人: han@example.com");
        assert_eq!(chips[2].label, "主题: 周报 汇总");
        assert_eq!(chips[3].label, "附件: pdf");
        assert_eq!(chips[4].label, "有附件");
        assert_eq!(chips[5].label, "未读");
        assert_eq!(chips[6].label, "排除 广告");
        assert_eq!(chips[7].label, "排除 退订 链接");
        assert_eq!(chips[8].label, "近 7 天");
        assert_eq!(chips[9].label, "早于 2026-12-13");

        let hl = q.highlight_terms();
        assert_eq!(hl.from, vec!["张 伟", "进度"]);
        assert_eq!(hl.to, vec!["han@example.com", "进度"]);
        assert_eq!(hl.subject, vec!["周报 汇总", "进度"]);
        assert!(!hl.preview.iter().any(|t| t.contains("广告")));
        assert!(hl.preview.iter().any(|t| t == "pdf"));
    }

    #[test]
    fn unknown_colon_prefixes_fallback_to_free_terms() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
        let q = parse_query_at("Re:进度 https://example.com 10:30 mini-mail", today);
        assert!(q.warnings.is_empty());
        assert!(!q.has_structured_filters());
        assert_eq!(q.clauses.len(), 4);
    }

    #[test]
    fn invalid_date_emits_warning_and_matches_nothing() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
        let q = parse_query_at("after:2026-13-40", today);
        assert_eq!(q.warnings.len(), 1);
        assert!(q.sql_constraints().impossible);
        let msg = summary("测试", "预览");
        assert!(!q.matches(&msg, "", &[]));
    }

    #[test]
    fn matches_fields_negation_recipients_and_attachments() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
        let mut msg = summary("项目进度报告", "本周完成核心模块");
        msg.has_attachments = true;
        msg.flags.flagged = true;
        let atts = ["电子发票-2026.pdf", "设计稿.png"];

        assert!(parse_query_at("电子发票", today).matches(&msg, "", &atts));
        assert!(parse_query_at("filename:pdf has:attachment", today).matches(&msg, "", &atts));
        assert!(parse_query_at("to:han@example.com", today).matches(&msg, "", &atts));
        assert!(parse_query_at("cc:韩梅梅", today).matches(&msg, "", &atts));
        assert!(!parse_query_at("cc:李雷", today).matches(&msg, "", &atts));
        assert!(parse_query_at("is:unread is:flagged", today).matches(&msg, "", &atts));
        assert!(!parse_query_at("is:read", today).matches(&msg, "", &atts));
        assert!(!parse_query_at("-核心模块", today).matches(&msg, "", &atts));
        assert!(parse_query_at("-广告", today).matches(&msg, "", &atts));
        assert!(
            parse_query_at("after:2026-12-10 before:2026-12-11", today).matches(&msg, "", &atts)
        );
        assert!(!parse_query_at("before:2026-12-10", today).matches(&msg, "", &atts));
        assert!(parse_query_at("after:7d", today).matches(&msg, "", &atts));
        assert!(!parse_query_at("before:7d", today).matches(&msg, "", &atts));
    }

    #[test]
    fn hit_snippet_explains_attachment_and_recipient_matches() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
        let msg = summary("订单通知", "感谢购买");
        let atts = ["电子发票-42.pdf"];

        let q_att = parse_query_at("filename:发票", today);
        assert_eq!(
            hit_snippet(&msg, "", &atts, &q_att, Some(FolderRole::Inbox)).as_deref(),
            Some("附件：电子发票-42.pdf")
        );

        let q_free_att = parse_query_at("电子发票", today);
        assert_eq!(
            hit_snippet(&msg, "", &atts, &q_free_att, Some(FolderRole::Inbox)).as_deref(),
            Some("附件：电子发票-42.pdf")
        );

        let q_cc = parse_query_at("韩梅梅", today);
        assert_eq!(
            hit_snippet(&msg, "", &atts, &q_cc, Some(FolderRole::Inbox)).as_deref(),
            Some("抄送：韩梅梅 <han@example.com>")
        );

        // 关键词落在预览后半段（会被列表单行截断隐藏）时，也应居中截取片段带到前面展示。
        let long_msg = summary(
            "第 50 周研发进度周报",
            "本周完成 mini-mail M5 OAuth2 与 M6 全文检索。跨目录检索唯一标记词：银河系跨目录归档凭证。",
        );
        let q_tail = parse_query_at("银河系跨目录归档凭证", today);
        let tail_snippet = hit_snippet(
            &long_msg,
            &long_msg.preview,
            &[],
            &q_tail,
            Some(FolderRole::Other),
        )
        .expect("靠后的预览命中应生成居中片段");
        assert!(tail_snippet.starts_with('…') && tail_snippet.contains("银河系跨目录归档凭证"));
    }

    #[test]
    fn remove_query_span_cleans_whitespace() {
        let raw = r#"进度 from:"张 伟" has:attachment"#;
        let q = parse_query_at(raw, NaiveDate::from_ymd_opt(2026, 12, 13).unwrap());
        let chips = q.chips();
        assert_eq!(
            remove_query_span(raw, chips[0].span.clone()),
            "进度 has:attachment"
        );
        assert_eq!(
            remove_query_span(raw, chips[1].span.clone()),
            r#"进度 from:"张 伟""#
        );
    }

    #[test]
    fn filter_form_roundtrip_preserves_free_terms_and_unmanaged_clauses() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
        let original = r#"项目进度 cc:boss@ex.com from:"张 伟" is:unread after:7d -广告"#;
        let mut form = SearchFilterForm::from_query_at(original, today);
        assert_eq!(form.from, "张 伟");
        assert!(form.unread_only);
        assert_eq!(form.date_preset, DatePreset::Last7Days);
        assert_eq!(form.exclude, "广告");

        form.has_attachment = true;
        form.filename = "pdf".into();
        let rebuilt = form.apply_to_query_at(original, today);
        assert_eq!(
            rebuilt,
            r#"项目进度 cc:boss@ex.com from:"张 伟" filename:pdf has:attachment is:unread after:7d -广告"#
        );

        // 再次解析应保持一致
        let parsed = parse_query_at(&rebuilt, today);
        assert!(parsed.warnings.is_empty());
        assert_eq!(parsed.clauses.len(), 8);
    }

    #[test]
    fn parse_date_spec_never_panics_on_cjk_fullwidth_or_multibyte_input() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
        for bad in [
            "7天",
            "上周",
            "上个月",
            "７ｄ",
            "３０天",
            "天",
            "📅",
            "2026年12月",
            "7d天",
            "-7d",
            "+7d",
            "9999999999d",
            "0d",
        ] {
            assert!(
                parse_date_spec(bad, today).is_none(),
                "非法日期 {bad:?} 不应解析成功"
            );
            let q = parse_query_at(&format!("after:{bad} before:{bad}"), today);
            assert_eq!(q.warnings.len(), 2, "输入 {bad:?} 应产生两条警告而非崩溃");
        }
        // 中文“今天”与“昨天”依然有效。
        assert_eq!(parse_date_spec("今天", today).unwrap().date, today);
        assert_eq!(
            parse_date_spec("昨天", today).unwrap().date,
            today - Duration::days(1)
        );
    }

    #[test]
    fn negated_quoted_field_modifier_and_multi_value_filter_form_roundtrip() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
        let mut msg = summary("季度汇报", "进度正常");
        msg.from = Some(Address::new("张 伟", "zhang@example.com"));

        // `-from:"张 伟"` 必须作为排除发件人条件生效。
        let q = parse_query_at(r#"-from:"张 伟""#, today);
        assert!(q.warnings.is_empty());
        assert_eq!(q.clauses.len(), 1);
        assert!(q.clauses[0].negated);
        assert!(matches!(
            &q.clauses[0].kind,
            SearchClauseKind::Text {
                field: TextField::From,
                value,
                ..
            } if value == "张 伟"
        ));
        assert!(!q.matches(&msg, "", &[]));

        // `-"from:张 伟"` 依然是排除自由短语，不当作字段修饰符。
        let q_phrase = parse_query_at(r#"-"from:张 伟""#, today);
        assert!(matches!(
            &q_phrase.clauses[0].kind,
            SearchClauseKind::Text {
                field: TextField::Any,
                ..
            }
        ));

        // 筛选面板来回同步同一字段多值时，保持多条独立子句而不是拼成单个短语。
        let multi = r#"from:alice@ex.com from:"张 伟" subject:周报 subject:预算"#;
        let form = SearchFilterForm::from_query_at(multi, today);
        assert_eq!(form.from, "alice@ex.com, 张 伟");
        assert_eq!(form.subject, "周报, 预算");
        let rebuilt = form.apply_to_query_at(multi, today);
        assert_eq!(
            rebuilt,
            r#"from:alice@ex.com from:"张 伟" subject:周报 subject:预算"#
        );
    }

    #[test]
    fn fuzz_parse_query_never_panics_on_arbitrary_utf8_inputs() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
        let alphabet = [
            "a", "7", "d", "w", "m", "y", "-", ":", "：", "\"", "\\", " ", "\t", "天", "周", "上",
            "７", "ｄ", "from:", "after:", "before:", "is:", "has:", "🔥", "\u{200b}", ",", "，",
        ];
        let mut seed: u64 = 0x5EED_CAFE_1214;
        for _ in 0..400 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let count = ((seed >> 32) as usize % 12) + 1;
            let mut input = String::new();
            for _ in 0..count {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let idx = (seed >> 32) as usize % alphabet.len();
                input.push_str(alphabet[idx]);
            }
            let parsed = parse_query_at(&input, today);
            let _ = parsed.highlight_terms();
            let _ = parsed.sql_constraints();
            for chip in parsed.chips() {
                let _ = remove_query_span(&input, chip.span);
            }
            let form = SearchFilterForm::from_query_at(&input, today);
            let _ = form.validate();
            let _ = form.apply_to_query_at(&input, today);
        }
    }
}
