//! IMAP 命令参数解析：atom / quoted / literal / 括号列表、序号集合、FETCH 数据项与 SEARCH 条件。
//!
//! 命令行里的 literal 在读取阶段已被替换成 `\0<序号>\0` 占位符，正文放在单独的数组里，
//! 这样解析器只需处理一行字节。

use std::fmt;

use chrono::NaiveDate;

/// 参数解析失败，对客户端回 `BAD`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParseError(pub String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub(crate) type PResult<T> = Result<T, ParseError>;

fn err<T>(msg: impl Into<String>) -> PResult<T> {
    Err(ParseError(msg.into()))
}

/// 单行命令的游标解析器。
pub(crate) struct Parser<'a> {
    buf: &'a [u8],
    pos: usize,
    literals: &'a [Vec<u8>],
}

impl<'a> Parser<'a> {
    pub fn new(buf: &'a [u8], literals: &'a [Vec<u8>]) -> Parser<'a> {
        Parser {
            buf,
            pos: 0,
            literals,
        }
    }

    pub fn peek(&self) -> Option<u8> {
        self.buf.get(self.pos).copied()
    }

    pub fn is_end(&self) -> bool {
        self.pos >= self.buf.len()
    }

    pub fn skip_spaces(&mut self) {
        while self.peek() == Some(b' ') {
            self.pos += 1;
        }
    }

    /// 要求至少一个空格（多个也接受）。
    pub fn sp(&mut self) -> PResult<()> {
        if self.peek() != Some(b' ') {
            return err("Missing space");
        }
        self.skip_spaces();
        Ok(())
    }

    pub fn eat(&mut self, ch: u8) -> bool {
        if self.peek() == Some(ch) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    pub fn expect(&mut self, ch: u8) -> PResult<()> {
        if self.eat(ch) {
            Ok(())
        } else {
            err(format!("Expected '{}'", ch as char))
        }
    }

    /// 后面只剩空白。
    pub fn rest_is_empty(&mut self) -> bool {
        self.skip_spaces();
        self.is_end()
    }

    /// 命令标签：到第一个空格为止，不能含特殊字符。
    pub fn tag(&mut self) -> PResult<String> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b == b' '
                || b == 0
                || b == b'('
                || b == b')'
                || b == b'"'
                || b == b'{'
                || b == b'*'
                || b == b'%'
                || b == b'+'
                || b < 0x20
            {
                break;
            }
            self.pos += 1;
        }
        if self.pos == start {
            return err("Invalid tag");
        }
        Ok(String::from_utf8_lossy(&self.buf[start..self.pos]).into_owned())
    }

    /// atom：到空格、括号、引号或 literal 占位符为止（允许 `%`、`*`、`]`、`\`）。
    pub fn atom(&mut self) -> PResult<String> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'(' | b')' | b'"' | 0) {
                break;
            }
            self.pos += 1;
        }
        if self.pos == start {
            return err("Expected atom");
        }
        Ok(String::from_utf8_lossy(&self.buf[start..self.pos]).into_owned())
    }

    /// 双引号字符串（支持 `\"` 与 `\\` 转义）。
    pub fn quoted(&mut self) -> PResult<Vec<u8>> {
        self.expect(b'"')?;
        let mut out = Vec::new();
        loop {
            let Some(b) = self.peek() else {
                return err("Unterminated quoted string");
            };
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let Some(next) = self.peek() else {
                        return err("Unterminated quoted string");
                    };
                    self.pos += 1;
                    out.push(next);
                }
                _ => out.push(b),
            }
        }
    }

    /// literal 占位符 `\0<序号>\0`。
    pub fn literal(&mut self) -> PResult<Vec<u8>> {
        self.expect(0)?;
        let start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        let idx: usize = std::str::from_utf8(&self.buf[start..self.pos])
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| ParseError("Invalid literal".into()))?;
        self.expect(0)?;
        self.literals
            .get(idx)
            .cloned()
            .ok_or_else(|| ParseError("Invalid literal".into()))
    }

    /// astring：quoted、literal 或 atom。
    pub fn astring(&mut self) -> PResult<Vec<u8>> {
        match self.peek() {
            Some(b'"') => self.quoted(),
            Some(0) => self.literal(),
            Some(_) => self.atom().map(String::into_bytes),
            None => err("Missing argument"),
        }
    }

    /// astring 按 UTF-8（宽松）转成字符串。
    pub fn string(&mut self) -> PResult<String> {
        self.astring()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    }

    pub fn number(&mut self) -> PResult<u32> {
        let start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        std::str::from_utf8(&self.buf[start..self.pos])
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| ParseError("Expected number".into()))
    }

    /// 括号列表里的 atom / 字符串（如 STATUS 项、标记列表、LIST 选项）。
    pub fn paren_list(&mut self) -> PResult<Vec<String>> {
        self.expect(b'(')?;
        let mut items = Vec::new();
        loop {
            self.skip_spaces();
            if self.eat(b')') {
                return Ok(items);
            }
            if self.is_end() {
                return err("Unterminated list");
            }
            items.push(self.string()?);
        }
    }

    /// 标记列表：`(\Seen \Flagged)`，也接受不带括号、空格分隔直到行尾的写法。
    pub fn flag_list(&mut self) -> PResult<Vec<String>> {
        if self.peek() == Some(b'(') {
            return self.paren_list();
        }
        let mut items = Vec::new();
        while !self.rest_is_empty() {
            items.push(self.atom()?);
        }
        Ok(items)
    }
}

/// 序号集合里的一个端点。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SeqNum {
    Num(u32),
    /// `*`：当前最大的序号或 UID。
    Star,
}

impl SeqNum {
    fn resolve(self, star: u32) -> u32 {
        match self {
            SeqNum::Num(n) => n,
            SeqNum::Star => star,
        }
    }
}

/// RFC 3501 sequence-set，如 `1:5,8,10:*`（区间可以倒着写）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SeqSet(Vec<(SeqNum, SeqNum)>);

impl SeqSet {
    pub fn parse(text: &str) -> PResult<SeqSet> {
        let mut ranges = Vec::new();
        for piece in text.split(',') {
            let (a, b) = match piece.split_once(':') {
                Some((a, b)) => (parse_seq_num(a)?, parse_seq_num(b)?),
                None => {
                    let n = parse_seq_num(piece)?;
                    (n, n)
                }
            };
            ranges.push((a, b));
        }
        Ok(SeqSet(ranges))
    }

    /// `n` 是否在集合内；`star` 是 `*` 代表的值。
    pub fn contains(&self, n: u32, star: u32) -> bool {
        self.0.iter().any(|&(a, b)| {
            let (a, b) = (a.resolve(star), b.resolve(star));
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            (lo..=hi).contains(&n)
        })
    }
}

fn parse_seq_num(text: &str) -> PResult<SeqNum> {
    if text == "*" {
        return Ok(SeqNum::Star);
    }
    match text.parse::<u32>() {
        Ok(n) if n > 0 => Ok(SeqNum::Num(n)),
        _ => err(format!("Invalid sequence set: {text}")),
    }
}

/// 把升序 UID 列表压成 `1:3,5,8:9`（COPYUID / APPENDUID 用）。
pub(crate) fn format_uid_set(uids: &[u32]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < uids.len() {
        let start = uids[i];
        let mut end = start;
        while i + 1 < uids.len() && uids[i + 1] == end.wrapping_add(1) {
            i += 1;
            end = uids[i];
        }
        if !out.is_empty() {
            out.push(',');
        }
        if start == end {
            out.push_str(&start.to_string());
        } else {
            out.push_str(&format!("{start}:{end}"));
        }
        i += 1;
    }
    out
}

/// `BODY[...]` 里的部件说明。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SectionKind {
    /// 整个部件（无部件号时为整封邮件）。
    Full,
    Header,
    HeaderFields {
        not: bool,
        fields: Vec<String>,
    },
    Text,
    Mime,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Section {
    pub path: Vec<u32>,
    pub kind: SectionKind,
}

impl Section {
    /// 回显在响应里的写法，如 `1.2.HEADER.FIELDS (SUBJECT FROM)`。
    pub fn spec(&self) -> String {
        let mut out: Vec<String> = self.path.iter().map(u32::to_string).collect();
        match &self.kind {
            SectionKind::Full => {}
            SectionKind::Header => out.push("HEADER".into()),
            SectionKind::Text => out.push("TEXT".into()),
            SectionKind::Mime => out.push("MIME".into()),
            SectionKind::HeaderFields { not, fields } => {
                let name = if *not {
                    "HEADER.FIELDS.NOT"
                } else {
                    "HEADER.FIELDS"
                };
                out.push(format!("{name} ({})", fields.join(" ")));
            }
        }
        out.join(".")
    }
}

/// 一个 FETCH 数据项。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FetchAtt {
    Uid,
    Flags,
    InternalDate,
    Rfc822Size,
    Envelope,
    BodyStructure,
    /// 不带扩展字段的 `BODY`。
    Body,
    Rfc822,
    Rfc822Header,
    Rfc822Text,
    Section {
        peek: bool,
        section: Section,
        partial: Option<(u32, u32)>,
    },
}

impl FetchAtt {
    /// 读取后会隐式设置 `\Seen` 的数据项。
    pub fn sets_seen(&self) -> bool {
        matches!(
            self,
            FetchAtt::Rfc822 | FetchAtt::Rfc822Text | FetchAtt::Section { peek: false, .. }
        )
    }
}

/// 解析 FETCH 的数据项：单项、宏（ALL / FAST / FULL）或括号列表。
pub(crate) fn parse_fetch_atts(p: &mut Parser<'_>) -> PResult<Vec<FetchAtt>> {
    let mut atts = Vec::new();
    if p.eat(b'(') {
        loop {
            p.skip_spaces();
            if p.eat(b')') {
                break;
            }
            if p.is_end() {
                return err("Unterminated fetch list");
            }
            parse_fetch_att(p, &mut atts)?;
        }
    } else {
        parse_fetch_att(p, &mut atts)?;
    }
    if atts.is_empty() {
        return err("Empty fetch list");
    }
    Ok(atts)
}

fn parse_fetch_att(p: &mut Parser<'_>, atts: &mut Vec<FetchAtt>) -> PResult<()> {
    let start = p.pos;
    while let Some(b) = p.peek() {
        if matches!(b, b' ' | b'(' | b')' | b'[' | b'<' | 0) {
            break;
        }
        p.pos += 1;
    }
    let name = String::from_utf8_lossy(&p.buf[start..p.pos]).to_ascii_uppercase();
    match name.as_str() {
        "ALL" => atts.extend([
            FetchAtt::Flags,
            FetchAtt::InternalDate,
            FetchAtt::Rfc822Size,
            FetchAtt::Envelope,
        ]),
        "FAST" => atts.extend([
            FetchAtt::Flags,
            FetchAtt::InternalDate,
            FetchAtt::Rfc822Size,
        ]),
        "FULL" => atts.extend([
            FetchAtt::Flags,
            FetchAtt::InternalDate,
            FetchAtt::Rfc822Size,
            FetchAtt::Envelope,
            FetchAtt::Body,
        ]),
        "UID" => atts.push(FetchAtt::Uid),
        "FLAGS" => atts.push(FetchAtt::Flags),
        "INTERNALDATE" => atts.push(FetchAtt::InternalDate),
        "RFC822.SIZE" => atts.push(FetchAtt::Rfc822Size),
        "ENVELOPE" => atts.push(FetchAtt::Envelope),
        "BODYSTRUCTURE" => atts.push(FetchAtt::BodyStructure),
        "RFC822" => atts.push(FetchAtt::Rfc822),
        "RFC822.HEADER" => atts.push(FetchAtt::Rfc822Header),
        "RFC822.TEXT" => atts.push(FetchAtt::Rfc822Text),
        "BODY" | "BODY.PEEK" => {
            if p.peek() != Some(b'[') {
                if name == "BODY" {
                    atts.push(FetchAtt::Body);
                    return Ok(());
                }
                return err("BODY.PEEK requires a section");
            }
            let section = parse_section(p)?;
            let partial = if p.eat(b'<') {
                let start = p.number()?;
                p.expect(b'.')?;
                let count = p.number()?;
                p.expect(b'>')?;
                Some((start, count))
            } else {
                None
            };
            atts.push(FetchAtt::Section {
                peek: name == "BODY.PEEK",
                section,
                partial,
            });
        }
        "" => return err("Missing fetch attribute"),
        other => return err(format!("Unsupported fetch attribute: {other}")),
    }
    Ok(())
}

fn parse_section(p: &mut Parser<'_>) -> PResult<Section> {
    p.expect(b'[')?;
    let mut path = Vec::new();
    while p.peek().is_some_and(|b| b.is_ascii_digit()) {
        let n = p.number()?;
        if n == 0 {
            return err("Invalid section part number");
        }
        path.push(n);
        if !p.eat(b'.') {
            break;
        }
    }
    let start = p.pos;
    while p
        .peek()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'.')
    {
        p.pos += 1;
    }
    let text = String::from_utf8_lossy(&p.buf[start..p.pos]).to_ascii_uppercase();
    let kind = match text.as_str() {
        "" => SectionKind::Full,
        "HEADER" => SectionKind::Header,
        "TEXT" => SectionKind::Text,
        "MIME" if !path.is_empty() => SectionKind::Mime,
        "HEADER.FIELDS" | "HEADER.FIELDS.NOT" => {
            p.sp()?;
            let fields = p
                .paren_list()?
                .into_iter()
                .map(|f| f.to_ascii_uppercase())
                .collect();
            SectionKind::HeaderFields {
                not: text.ends_with(".NOT"),
                fields,
            }
        }
        other => return err(format!("Invalid section: {other}")),
    };
    p.expect(b']')?;
    Ok(Section { path, kind })
}

/// 一个 SEARCH 条件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SearchKey {
    All,
    /// 有（`true`）或没有（`false`）某个标记。
    Flag(String, bool),
    New,
    Old,
    Recent,
    Header(String, String),
    Bcc(String),
    Body(String),
    Cc(String),
    From(String),
    Subject(String),
    Text(String),
    To(String),
    Before(NaiveDate),
    On(NaiveDate),
    Since(NaiveDate),
    SentBefore(NaiveDate),
    SentOn(NaiveDate),
    SentSince(NaiveDate),
    Larger(u32),
    Smaller(u32),
    Uid(SeqSet),
    Seq(SeqSet),
    Not(Box<SearchKey>),
    Or(Box<SearchKey>, Box<SearchKey>),
    And(Vec<SearchKey>),
}

/// 解析 SEARCH 参数：可选的 `CHARSET x`，后面是若干条件（相互之间为「与」）。
pub(crate) fn parse_search(p: &mut Parser<'_>) -> PResult<(Option<String>, SearchKey)> {
    p.skip_spaces();
    let mut charset = None;
    let save = p.pos;
    if p.peek() != Some(0)
        && let Ok(word) = p.atom()
    {
        if word.eq_ignore_ascii_case("CHARSET") {
            p.sp()?;
            charset = Some(p.string()?);
        } else {
            p.pos = save;
        }
    } else {
        p.pos = save;
    }
    let mut keys = Vec::new();
    while !p.rest_is_empty() {
        keys.push(parse_search_key(p)?);
    }
    match keys.len() {
        0 => err("Missing search criteria"),
        1 => Ok((charset, keys.pop().expect("刚判断过长度"))),
        _ => Ok((charset, SearchKey::And(keys))),
    }
}

fn parse_search_key(p: &mut Parser<'_>) -> PResult<SearchKey> {
    p.skip_spaces();
    if p.eat(b'(') {
        let mut keys = Vec::new();
        loop {
            p.skip_spaces();
            if p.eat(b')') {
                break;
            }
            if p.is_end() {
                return err("Unterminated search list");
            }
            keys.push(parse_search_key(p)?);
        }
        return Ok(SearchKey::And(keys));
    }
    let word = p.atom()?;
    let upper = word.to_ascii_uppercase();
    let flag = |name: &str, has: bool| Ok(SearchKey::Flag(name.to_owned(), has));
    match upper.as_str() {
        "ALL" => Ok(SearchKey::All),
        "ANSWERED" => flag(r"\Answered", true),
        "UNANSWERED" => flag(r"\Answered", false),
        "DELETED" => flag(r"\Deleted", true),
        "UNDELETED" => flag(r"\Deleted", false),
        "DRAFT" => flag(r"\Draft", true),
        "UNDRAFT" => flag(r"\Draft", false),
        "FLAGGED" => flag(r"\Flagged", true),
        "UNFLAGGED" => flag(r"\Flagged", false),
        "SEEN" => flag(r"\Seen", true),
        "UNSEEN" => flag(r"\Seen", false),
        "NEW" => Ok(SearchKey::New),
        "OLD" => Ok(SearchKey::Old),
        "RECENT" => Ok(SearchKey::Recent),
        "KEYWORD" | "UNKEYWORD" => {
            p.sp()?;
            let kw = p.atom()?;
            Ok(SearchKey::Flag(kw, upper == "KEYWORD"))
        }
        "NOT" => {
            p.sp()?;
            Ok(SearchKey::Not(Box::new(parse_search_key(p)?)))
        }
        "OR" => {
            p.sp()?;
            let a = parse_search_key(p)?;
            p.sp()?;
            let b = parse_search_key(p)?;
            Ok(SearchKey::Or(Box::new(a), Box::new(b)))
        }
        "HEADER" => {
            p.sp()?;
            let name = p.string()?;
            p.sp()?;
            let value = p.string()?;
            Ok(SearchKey::Header(name, value))
        }
        "BCC" | "BODY" | "CC" | "FROM" | "SUBJECT" | "TEXT" | "TO" => {
            p.sp()?;
            let value = p.string()?;
            Ok(match upper.as_str() {
                "BCC" => SearchKey::Bcc(value),
                "BODY" => SearchKey::Body(value),
                "CC" => SearchKey::Cc(value),
                "FROM" => SearchKey::From(value),
                "SUBJECT" => SearchKey::Subject(value),
                "TEXT" => SearchKey::Text(value),
                _ => SearchKey::To(value),
            })
        }
        "BEFORE" | "ON" | "SINCE" | "SENTBEFORE" | "SENTON" | "SENTSINCE" => {
            p.sp()?;
            let date = parse_date(&p.string()?)?;
            Ok(match upper.as_str() {
                "BEFORE" => SearchKey::Before(date),
                "ON" => SearchKey::On(date),
                "SINCE" => SearchKey::Since(date),
                "SENTBEFORE" => SearchKey::SentBefore(date),
                "SENTON" => SearchKey::SentOn(date),
                _ => SearchKey::SentSince(date),
            })
        }
        "LARGER" | "SMALLER" => {
            p.sp()?;
            let n = p.number()?;
            Ok(if upper == "LARGER" {
                SearchKey::Larger(n)
            } else {
                SearchKey::Smaller(n)
            })
        }
        "UID" => {
            p.sp()?;
            Ok(SearchKey::Uid(SeqSet::parse(&p.atom()?)?))
        }
        _ if word.starts_with(|c: char| c.is_ascii_digit() || c == '*') => {
            Ok(SearchKey::Seq(SeqSet::parse(&word)?))
        }
        other => err(format!("Unknown search key: {other}")),
    }
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

/// 解析 IMAP 日期 `1-Feb-1994` / `01-Feb-1994`。
pub(crate) fn parse_date(text: &str) -> PResult<NaiveDate> {
    let mut parts = text.trim().split('-');
    let (Some(d), Some(m), Some(y), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return err(format!("Invalid date: {text}"));
    };
    let month = MONTHS
        .iter()
        .position(|name| name.eq_ignore_ascii_case(m))
        .map(|i| i as u32 + 1);
    match (d.trim().parse::<u32>(), month, y.parse::<i32>()) {
        (Ok(day), Some(month), Ok(year)) => NaiveDate::from_ymd_opt(year, month, day)
            .ok_or_else(|| ParseError(format!("Invalid date: {text}"))),
        _ => err(format!("Invalid date: {text}")),
    }
}

/// 解析 INTERNALDATE `17-Dec-2026 10:24:00 +0800`（APPEND 的可选日期参数）。
pub(crate) fn parse_date_time(text: &str) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    let trimmed = text.trim();
    chrono::DateTime::parse_from_str(trimmed, "%d-%b-%Y %H:%M:%S %z")
        .or_else(|_| chrono::DateTime::parse_from_str(trimmed, "%e-%b-%Y %H:%M:%S %z"))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parser<'a>(line: &'a [u8], literals: &'a [Vec<u8>]) -> Parser<'a> {
        Parser::new(line, literals)
    }

    #[test]
    fn parses_strings_literals_and_lists() {
        let lits = vec![b"secret pass".to_vec()];
        let mut p = parser(b"\"al\\\"ice\" \x000\x00 (\\Seen $Work)", &lits);
        assert_eq!(p.astring().unwrap(), b"al\"ice");
        p.sp().unwrap();
        assert_eq!(p.astring().unwrap(), b"secret pass");
        p.sp().unwrap();
        assert_eq!(p.flag_list().unwrap(), vec![r"\Seen", "$Work"]);
        assert!(p.rest_is_empty());
    }

    #[test]
    fn sequence_sets_follow_rfc_semantics() {
        let set = SeqSet::parse("1:3,7,10:*").unwrap();
        assert!(set.contains(2, 20) && set.contains(7, 20) && set.contains(15, 20));
        assert!(!set.contains(5, 20));
        // `N:*` 在 N 大于最大值时仍包含最大值（RFC 3501）。
        assert!(SeqSet::parse("9:*").unwrap().contains(6, 6));
        assert!(SeqSet::parse("0").is_err());
        assert_eq!(format_uid_set(&[1, 2, 3, 5, 8, 9]), "1:3,5,8:9");
    }

    #[test]
    fn parses_client_fetch_items() {
        let line = b"(UID FLAGS RFC822.SIZE INTERNALDATE BODY.PEEK[HEADER.FIELDS (MESSAGE-ID SUBJECT)] BODY[1.MIME] BODY.PEEK[]<0.100>)";
        let mut p = parser(line, &[]);
        let atts = parse_fetch_atts(&mut p).unwrap();
        assert_eq!(atts.len(), 7);
        let FetchAtt::Section { peek, section, .. } = &atts[4] else {
            panic!("应解析出 BODY.PEEK[HEADER.FIELDS]");
        };
        assert!(*peek);
        assert_eq!(section.spec(), "HEADER.FIELDS (MESSAGE-ID SUBJECT)");
        assert_eq!(
            atts[6],
            FetchAtt::Section {
                peek: true,
                section: Section {
                    path: vec![],
                    kind: SectionKind::Full
                },
                partial: Some((0, 100))
            }
        );
        assert!(atts[5].sets_seen());
    }

    #[test]
    fn parses_search_with_charset_literals_and_or() {
        let lits = vec!["张伟".as_bytes().to_vec()];
        let mut p = parser(
            b"CHARSET UTF-8 FROM \x000\x00 OR SEEN NOT FLAGGED SINCE 1-Dec-2026 UID 5:*",
            &lits,
        );
        let (charset, key) = parse_search(&mut p).unwrap();
        assert_eq!(charset.as_deref(), Some("UTF-8"));
        let SearchKey::And(keys) = key else {
            panic!("多个条件应组合成 And");
        };
        assert_eq!(keys[0], SearchKey::From("张伟".into()));
        assert!(matches!(keys[1], SearchKey::Or(..)));
        assert_eq!(
            keys[2],
            SearchKey::Since(NaiveDate::from_ymd_opt(2026, 12, 1).unwrap())
        );
        assert!(matches!(keys[3], SearchKey::Uid(_)));
    }
}
