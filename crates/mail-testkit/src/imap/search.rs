//! SEARCH 条件求值：标记、日期、大小、序号 / UID 集合，以及解码后的信头与正文文本匹配。

use std::cell::OnceCell;

use chrono::NaiveDate;

use super::parser::SearchKey;
use crate::mime::{self, MimePart};
use crate::state::{StoredMessage, has_flag};

/// 一封待匹配的邮件；解析结果按需懒加载。
pub(crate) struct Candidate<'a> {
    pub seq: u32,
    pub msg: &'a StoredMessage,
    pub max_seq: u32,
    pub max_uid: u32,
    part: OnceCell<MimePart<'a>>,
    body_text: OnceCell<String>,
}

impl<'a> Candidate<'a> {
    pub fn new(seq: u32, msg: &'a StoredMessage, max_seq: u32, max_uid: u32) -> Candidate<'a> {
        Candidate {
            seq,
            msg,
            max_seq,
            max_uid,
            part: OnceCell::new(),
            body_text: OnceCell::new(),
        }
    }

    fn part(&self) -> &MimePart<'a> {
        self.part.get_or_init(|| MimePart::parse(&self.msg.raw))
    }

    fn body_text(&self) -> &str {
        self.body_text.get_or_init(|| {
            let mut text = String::new();
            self.part().collect_text(&mut text);
            text.to_lowercase()
        })
    }

    /// 某个信头字段（可能出现多次）解码后的全部值，统一小写。
    fn header_text(&self, name: &str) -> Vec<String> {
        self.part()
            .fields
            .iter()
            .filter(|f| f.name.eq_ignore_ascii_case(name))
            .map(|f| mime::decode_header_text(&f.value).to_lowercase())
            .collect()
    }

    fn header_contains(&self, name: &str, needle: &str) -> bool {
        let needle = needle.to_lowercase();
        self.header_text(name).iter().any(|v| v.contains(&needle))
    }

    fn sent_date(&self) -> Option<NaiveDate> {
        let value = self.part().field("date")?;
        let text = String::from_utf8_lossy(value);
        chrono::DateTime::parse_from_rfc2822(text.trim())
            .ok()
            .map(|dt| dt.date_naive())
    }

    pub fn matches(&self, key: &SearchKey) -> bool {
        let internal = self.msg.internal_date.date_naive();
        match key {
            SearchKey::All => true,
            SearchKey::Flag(flag, wanted) => has_flag(&self.msg.flags, flag) == *wanted,
            // 不实现 \Recent：没有「新邮件」，全部算旧邮件。
            SearchKey::New | SearchKey::Recent => false,
            SearchKey::Old => true,
            SearchKey::Header(name, value) => {
                if value.is_empty() {
                    self.part()
                        .fields
                        .iter()
                        .any(|f| f.name.eq_ignore_ascii_case(name))
                } else {
                    self.header_contains(name, value)
                }
            }
            SearchKey::Bcc(v) => self.header_contains("bcc", v),
            SearchKey::Cc(v) => self.header_contains("cc", v),
            SearchKey::From(v) => self.header_contains("from", v),
            SearchKey::To(v) => self.header_contains("to", v),
            SearchKey::Subject(v) => self.header_contains("subject", v),
            SearchKey::Body(v) => self.body_text().contains(&v.to_lowercase()),
            SearchKey::Text(v) => {
                let needle = v.to_lowercase();
                mime::decode_header_text(self.part().header)
                    .to_lowercase()
                    .contains(&needle)
                    || self.body_text().contains(&needle)
            }
            SearchKey::Before(d) => internal < *d,
            SearchKey::On(d) => internal == *d,
            SearchKey::Since(d) => internal >= *d,
            SearchKey::SentBefore(d) => self.sent_date().is_some_and(|s| s < *d),
            SearchKey::SentOn(d) => self.sent_date().is_some_and(|s| s == *d),
            SearchKey::SentSince(d) => self.sent_date().is_some_and(|s| s >= *d),
            SearchKey::Larger(n) => self.msg.size() > *n as usize,
            SearchKey::Smaller(n) => self.msg.size() < *n as usize,
            SearchKey::Uid(set) => set.contains(self.msg.uid, self.max_uid),
            SearchKey::Seq(set) => set.contains(self.seq, self.max_seq),
            SearchKey::Not(inner) => !self.matches(inner),
            SearchKey::Or(a, b) => self.matches(a) || self.matches(b),
            SearchKey::And(keys) => keys.iter().all(|k| self.matches(k)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::imap::parser::{Parser, parse_search};

    fn msg() -> StoredMessage {
        let raw = "From: =?UTF-8?B?5byg5Lyf?= <zhang.wei@corp.example.cn>\r\n\
To: alice@example.test\r\n\
Subject: =?UTF-8?B?5ZGo5Lya57qq6KaB?=\r\n\
Message-ID: <abc@fake>\r\n\
Date: Fri, 18 Dec 2026 09:00:00 +0800\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
5LiL5ZGo5LiA5byA5Lya\r\n";
        StoredMessage {
            uid: 4,
            flags: [r"\Flagged".to_owned()].into_iter().collect(),
            internal_date: chrono::DateTime::parse_from_rfc3339("2026-12-18T09:00:05+08:00")
                .unwrap(),
            raw: Arc::from(raw.as_bytes()),
        }
    }

    fn check(query: &str, literals: &[Vec<u8>]) -> bool {
        let mut p = Parser::new(query.as_bytes(), literals);
        let (_, key) = parse_search(&mut p).unwrap();
        let m = msg();
        Candidate::new(2, &m, 5, 9).matches(&key)
    }

    #[test]
    fn matches_decoded_headers_body_flags_and_dates() {
        let lits = vec!["张伟".as_bytes().to_vec(), "开会".as_bytes().to_vec()];
        assert!(check("CHARSET UTF-8 FROM \x000\x00 BODY \x001\x00", &lits));
        assert!(check("HEADER MESSAGE-ID \"abc@fake\"", &[]));
        assert!(!check("HEADER MESSAGE-ID \"other@fake\"", &[]));
        assert!(check(
            "UNSEEN FLAGGED SINCE 18-Dec-2026 BEFORE 19-Dec-2026",
            &[]
        ));
        assert!(check("UID 1:4 2", &[]));
        assert!(!check("UID 5:*", &[]));
        assert!(check("OR SEEN NOT DELETED", &[]));
        assert!(check("SENTON 18-Dec-2026 TEXT \"zhang.wei\"", &[]));
    }
}
