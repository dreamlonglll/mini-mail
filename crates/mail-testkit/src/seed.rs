//! 示例邮件：每个用户约 30 封，覆盖纯文本、HTML、带附件、cid 内嵌图片、远程图片、会议邀请、
//! 验证码、中文主题与 GBK 编码、未读 / 已读 / 星标 / 已回复 / 草稿，分布在 INBOX、Sent、Drafts、
//! Trash、Junk、Archive 与自定义文件夹「项目/2026」，日期分散在最近一个月。
//!
//! 另可在收件箱追加任意多封更早的历史邮件（`seed_count`），用来测试回填。

use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Duration, FixedOffset, Timelike, Utc};

use crate::config::UserSpec;
use crate::state::{ProviderState, flag_set};

/// 种子数据里的自定义文件夹。
pub(crate) const PROJECT_FOLDER: &str = "项目/2026";
/// Message-ID 的域名部分。
const MSGID_DOMAIN: &str = "fake-mail-provider.test";

/// 一个人（显示名 + 邮箱）。
#[derive(Clone, Debug)]
struct Person {
    name: String,
    email: String,
}

impl Person {
    fn new(name: &str, email: &str) -> Person {
        Person {
            name: name.to_owned(),
            email: email.to_owned(),
        }
    }

    fn header(&self) -> String {
        if self.name.is_empty() {
            return self.email.clone();
        }
        if self.name.is_ascii() {
            if self.name.chars().any(|c| "()<>[]:;@\\,.\"".contains(c)) {
                return format!("\"{}\" <{}>", self.name.replace('"', "\\\""), self.email);
            }
            return format!("{} <{}>", self.name, self.email);
        }
        format!("{} <{}>", encode_words(&self.name), self.email)
    }

    fn local_part(&self) -> &str {
        self.email.split('@').next().unwrap_or(&self.email)
    }
}

/// 正文传输编码。
#[derive(Clone, Copy)]
enum Cte {
    Base64,
    QuotedPrintable,
    EightBit,
}

/// MIME 部件。
enum Part {
    Text {
        subtype: &'static str,
        charset: &'static str,
        data: Vec<u8>,
        cte: Cte,
        /// 追加在 Content-Type 后的参数，如 `; method=REQUEST`。
        params: String,
    },
    File {
        mime: &'static str,
        filename: String,
        data: Vec<u8>,
        inline: bool,
        content_id: Option<String>,
    },
    Multi {
        subtype: &'static str,
        params: String,
        parts: Vec<Part>,
    },
}

fn plain(text: &str) -> Part {
    Part::Text {
        subtype: "plain",
        charset: "utf-8",
        data: text.as_bytes().to_vec(),
        cte: Cte::Base64,
        params: String::new(),
    }
}

fn plain_qp(text: &str) -> Part {
    Part::Text {
        subtype: "plain",
        charset: "utf-8",
        data: text.as_bytes().to_vec(),
        cte: Cte::QuotedPrintable,
        params: String::new(),
    }
}

/// 不编码直接放 UTF-8 的纯文本（8bit，老客户端常见）。
fn plain_8bit(text: &str) -> Part {
    Part::Text {
        subtype: "plain",
        charset: "utf-8",
        data: text.as_bytes().to_vec(),
        cte: Cte::EightBit,
        params: String::new(),
    }
}

fn html(text: &str) -> Part {
    Part::Text {
        subtype: "html",
        charset: "utf-8",
        data: text.as_bytes().to_vec(),
        cte: Cte::QuotedPrintable,
        params: String::new(),
    }
}

fn alternative(text: &str, html_text: &str) -> Part {
    Part::Multi {
        subtype: "alternative",
        params: String::new(),
        parts: vec![plain_qp(text), html(html_text)],
    }
}

fn mixed(parts: Vec<Part>) -> Part {
    Part::Multi {
        subtype: "mixed",
        params: String::new(),
        parts,
    }
}

fn attachment(mime: &'static str, filename: &str, data: Vec<u8>) -> Part {
    Part::File {
        mime,
        filename: filename.to_owned(),
        data,
        inline: false,
        content_id: None,
    }
}

/// 一封种子邮件。
struct Mail {
    folder: &'static str,
    age: Duration,
    flags: &'static [&'static str],
    from: Person,
    to: Vec<Person>,
    cc: Vec<Person>,
    /// 已编码好的 Subject 头值。
    subject: String,
    headers: Vec<(&'static str, String)>,
    body: Part,
}

/// 把非 ASCII 文本编码成 RFC 2047 B 编码词（按字符边界切成多个词，每个不超过 75 字节）。
fn encode_words(text: &str) -> String {
    if text.is_ascii() {
        return text.to_owned();
    }
    let mut words = Vec::new();
    let mut chunk = String::new();
    for ch in text.chars() {
        if chunk.len() + ch.len_utf8() > 42 {
            words.push(format!("=?UTF-8?B?{}?=", STANDARD.encode(chunk.as_bytes())));
            chunk.clear();
        }
        chunk.push(ch);
    }
    if !chunk.is_empty() {
        words.push(format!("=?UTF-8?B?{}?=", STANDARD.encode(chunk.as_bytes())));
    }
    words.join("\r\n ")
}

/// RFC 2047 Q 编码词。
fn encode_q(text: &str) -> String {
    let mut words = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        let mut piece = String::new();
        let mut buf = [0u8; 4];
        for &b in ch.encode_utf8(&mut buf).as_bytes() {
            match b {
                b' ' => piece.push('_'),
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'!' | b'*' | b'+' | b'-' | b'/' => {
                    piece.push(b as char);
                }
                _ => piece.push_str(&format!("={b:02X}")),
            }
        }
        if current.len() + piece.len() > 60 {
            words.push(format!("=?UTF-8?Q?{current}?="));
            current.clear();
        }
        current.push_str(&piece);
    }
    if !current.is_empty() {
        words.push(format!("=?UTF-8?Q?{current}?="));
    }
    words.join("\r\n ")
}

/// GBK 编码的 B 编码词（老式国内邮件系统的写法）。
fn encode_gbk(text: &str) -> String {
    let (bytes, _, _) = encoding_rs::GBK.encode(text);
    format!("=?GBK?B?{}?=", STANDARD.encode(&*bytes))
}

fn wrap_base64(data: &[u8]) -> String {
    let encoded = STANDARD.encode(data);
    let lines: Vec<&str> = encoded
        .as_bytes()
        .chunks(76)
        .map(|c| std::str::from_utf8(c).expect("base64 是 ASCII"))
        .collect();
    lines.join("\r\n")
}

/// Quoted-Printable 编码（行宽 76，软换行 `=`）。
fn quoted_printable(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data).replace("\r\n", "\n");
    let mut lines = Vec::new();
    for line in text.split('\n') {
        let mut out = String::new();
        let mut width = 0;
        let bytes = line.as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            let last = i + 1 == bytes.len();
            let token = match b {
                b'=' => "=3D".to_owned(),
                b' ' | b'\t' if last => format!("={b:02X}"),
                0x21..=0x7e | b' ' | b'\t' => (b as char).to_string(),
                _ => format!("={b:02X}"),
            };
            if width + token.len() > 75 {
                out.push_str("=\r\n");
                width = 0;
            }
            width += token.len();
            out.push_str(&token);
        }
        lines.push(out);
    }
    lines.join("\r\n")
}

/// RFC 2231 百分号编码的文件名。
fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn render_part(part: &Part, out: &mut String, seq: &mut u32) {
    match part {
        Part::Text {
            subtype,
            charset,
            data,
            cte,
            params,
        } => {
            out.push_str(&format!(
                "Content-Type: text/{subtype}; charset={charset}{params}\r\n"
            ));
            match cte {
                Cte::Base64 => {
                    out.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
                    out.push_str(&wrap_base64(data));
                }
                Cte::QuotedPrintable => {
                    out.push_str("Content-Transfer-Encoding: quoted-printable\r\n\r\n");
                    out.push_str(&quoted_printable(data));
                }
                Cte::EightBit => {
                    out.push_str("Content-Transfer-Encoding: 8bit\r\n\r\n");
                    let text = String::from_utf8_lossy(data).replace("\r\n", "\n");
                    out.push_str(&text.trim_end().replace('\n', "\r\n"));
                }
            }
        }
        Part::File {
            mime,
            filename,
            data,
            inline,
            content_id,
        } => {
            let encoded = encode_words(filename).replace("\r\n ", "");
            let disposition = if *inline { "inline" } else { "attachment" };
            out.push_str(&format!("Content-Type: {mime}; name=\"{encoded}\"\r\n"));
            if filename.is_ascii() {
                out.push_str(&format!(
                    "Content-Disposition: {disposition}; filename=\"{filename}\"\r\n"
                ));
            } else {
                out.push_str(&format!(
                    "Content-Disposition: {disposition}; filename=\"{encoded}\";\r\n filename*=UTF-8''{}\r\n",
                    percent_encode(filename)
                ));
            }
            if let Some(cid) = content_id {
                out.push_str(&format!("Content-ID: <{cid}>\r\n"));
            }
            out.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
            out.push_str(&wrap_base64(data));
        }
        Part::Multi {
            subtype,
            params,
            parts,
        } => {
            *seq += 1;
            let boundary = format!("=_fake_{subtype}_{seq:03}");
            out.push_str(&format!(
                "Content-Type: multipart/{subtype}; boundary=\"{boundary}\"{params}\r\n\r\n"
            ));
            out.push_str("This is a multi-part message in MIME format.\r\n");
            for child in parts {
                out.push_str(&format!("\r\n--{boundary}\r\n"));
                render_part(child, out, seq);
            }
            out.push_str(&format!("\r\n--{boundary}--"));
        }
    }
}

fn build(mail: &Mail, message_id: &str, date: DateTime<FixedOffset>) -> Vec<u8> {
    let mut out = String::new();
    // 发件人为空时由 `headers` 自带 From（如 GBK 编码的发件人名）。
    if !mail.from.email.is_empty() {
        out.push_str(&format!("From: {}\r\n", mail.from.header()));
    }
    let join = |list: &[Person]| {
        list.iter()
            .map(Person::header)
            .collect::<Vec<_>>()
            .join(",\r\n ")
    };
    if !mail.to.is_empty() {
        out.push_str(&format!("To: {}\r\n", join(&mail.to)));
    }
    if !mail.cc.is_empty() {
        out.push_str(&format!("Cc: {}\r\n", join(&mail.cc)));
    }
    out.push_str(&format!("Subject: {}\r\n", mail.subject));
    out.push_str(&format!("Date: {}\r\n", date.to_rfc2822()));
    out.push_str(&format!("Message-ID: <{message_id}>\r\n"));
    for (name, value) in &mail.headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str("MIME-Version: 1.0\r\n");
    let mut seq = 0;
    render_part(&mail.body, &mut out, &mut seq);
    out.push_str("\r\n");
    out.into_bytes()
}

/// 一张 64×64 的渐变圆形 PNG（cid 内嵌图片用；无压缩 deflate，不依赖任何库）。
pub(crate) fn logo_png() -> Vec<u8> {
    const SIZE: u32 = 64;
    let mut raw = Vec::with_capacity(((SIZE * 3 + 1) * SIZE) as usize);
    for y in 0..SIZE {
        raw.push(0);
        for x in 0..SIZE {
            let (dx, dy) = (x as i32 - 32, y as i32 - 32);
            if dx * dx + dy * dy <= 28 * 28 {
                raw.extend_from_slice(&[(30 + x * 3) as u8, (110 + y * 2) as u8, 220]);
            } else {
                raw.extend_from_slice(&[255, 255, 255]);
            }
        }
    }
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&SIZE.to_be_bytes());
    ihdr.extend_from_slice(&SIZE.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png_chunk(&mut png, b"IHDR", &ihdr);
    png_chunk(&mut png, b"IDAT", &zlib_stored(&raw));
    png_chunk(&mut png, b"IEND", &[]);
    png
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = data.chunks(65_535).collect();
    for (i, block) in blocks.iter().enumerate() {
        out.push(u8::from(i + 1 == blocks.len()));
        let len = block.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in data {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    out.extend_from_slice(&((b << 16) | a).to_be_bytes());
    out
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// 一页的最小合法 PDF，页面上写一行 ASCII 标题。
pub(crate) fn tiny_pdf(title: &str) -> Vec<u8> {
    let escaped = title
        .replace('\\', "\\\\")
        .replace('(', "\\(")
        .replace(')', "\\)");
    let content = format!("BT /F1 20 Tf 36 90 Td ({escaped}) Tj ET\n");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 420 200] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{content}endstream",
            content.len()
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
    ];
    let mut out = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (i, obj) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.push_str(&format!("{} 0 obj\n{obj}\nendobj\n", i + 1));
    }
    let xref = out.len();
    out.push_str(&format!(
        "xref\n0 {}\n0000000000 65535 f \n",
        objects.len() + 1
    ));
    for off in offsets {
        out.push_str(&format!("{off:010} 00000 n \n"));
    }
    out.push_str(&format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    ));
    out.into_bytes()
}

fn ics_time(dt: DateTime<Utc>) -> String {
    dt.format("%Y%m%dT%H%M%SZ").to_string()
}

fn invitation_ics(organizer: &Person, me: &Person, now: DateTime<FixedOffset>) -> String {
    let utc = now.with_timezone(&Utc);
    let day = utc + Duration::days(3);
    let start = day
        .with_hour(6)
        .and_then(|d| d.with_minute(0))
        .and_then(|d| d.with_second(0))
        .unwrap_or(day);
    let end = start + Duration::minutes(90);
    let lines = [
        "BEGIN:VCALENDAR".to_owned(),
        "PRODID:-//mini-mail//fake-mail-provider//CN".to_owned(),
        "VERSION:2.0".to_owned(),
        "CALSCALE:GREGORIAN".to_owned(),
        "METHOD:REQUEST".to_owned(),
        "BEGIN:VEVENT".to_owned(),
        format!("UID:review-2026-{}@{MSGID_DOMAIN}", me.local_part()),
        format!("DTSTAMP:{}", ics_time(utc)),
        format!("DTSTART:{}", ics_time(start)),
        format!("DTEND:{}", ics_time(end)),
        "SUMMARY:2026 年度项目评审".to_owned(),
        "LOCATION:3 号会议室".to_owned(),
        "DESCRIPTION:请提前准备 10 分钟的项目进展汇报。".to_owned(),
        format!("ORGANIZER;CN={}:mailto:{}", organizer.name, organizer.email),
        format!(
            "ATTENDEE;CN={};ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:{}",
            me.name, me.email
        ),
        "ATTENDEE;CN=张伟;ROLE=OPT-PARTICIPANT;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:zhang.wei@corp.example.cn".to_owned(),
        "SEQUENCE:0".to_owned(),
        "STATUS:CONFIRMED".to_owned(),
        "END:VEVENT".to_owned(),
        "END:VCALENDAR".to_owned(),
    ];
    lines.join("\r\n") + "\r\n"
}

fn auth_pass(domain: &str) -> (&'static str, String) {
    (
        "Authentication-Results",
        format!(
            "{MSGID_DOMAIN}; dkim=pass header.d={domain}; spf=pass smtp.mailfrom={domain}; dmarc=pass header.from={domain}"
        ),
    )
}

fn hours(h: i64) -> Duration {
    Duration::hours(h)
}

fn days(d: i64, h: i64) -> Duration {
    Duration::days(d) + Duration::hours(h)
}

/// 生成某个用户的全部种子邮件（尚未分配 Message-ID 与日期）。
fn seed_mails(
    me: &Person,
    peer1: &Person,
    peer2: &Person,
    now: DateTime<FixedOffset>,
) -> Vec<Mail> {
    let zhang = Person::new("张伟", "zhang.wei@corp.example.cn");
    let lina = Person::new("李娜", "li.na@partner.example.com");
    let wangfang = Person::new("王芳", "wang.fang@hr.example.cn");
    let shop = Person::new("云购商城", "news@shop.example.com");
    let github = Person::new("GitHub", "notifications@github.example.com");
    let security = Person::new("账号安全中心", "no-reply@account.example.com");
    let travel = Person::new("旅行助手", "trip@travel.example.com");
    let invoice = Person::new("电子发票平台", "invoice@fapiao.example.cn");
    let lucky = Person::new("幸运大抽奖", "lucky@spam.example.net");
    let pharmacy = Person::new("Best Pharmacy", "deals@cheap-meds.example.biz");
    let hospital = Person::new("瑞康体检中心", "report@health.example.cn");
    let landlord = Person::new("安居租房", "service@rent.example.cn");
    let gov = Person::new("出入境服务", "notice@immigration.example.gov.cn");
    let docs_bot = Person::new("文档机器人", "docs-bot@wiki.example.com");
    let local = me.local_part().to_owned();
    let mid = |n: usize| format!("<seed-{local}-{n:02}@{MSGID_DOMAIN}>");
    let logo_cid = format!("logo-2026-{local}@{MSGID_DOMAIN}");
    let (gbk_body, _, _) = encoding_rs::GBK.encode(
        "各位同事：\n\n2026 年度年终总结请于 12 月 28 日（周一）18:00 前提交至人力资源部。\n\
         模板见共享盘「人事/模板/年终总结.docx」。逾期未交将影响年度考核。\n\n人力资源部 王芳",
    );
    let csv_detail = "\u{feff}项目,数量,单价（元）,小计（元）\r\n服务器租赁,12,1800,21600\r\n\
                      技术支持,1,9600,9600\r\n培训,2,3000,6000\r\n合计,,,37200\r\n";
    let csv_milestone = "\u{feff}里程碑,负责人,截止日期,状态\r\n需求冻结,张伟,2026-01-15,进行中\r\n\
                         联调完成,李娜,2026-02-28,未开始\r\n灰度发布,王芳,2026-03-20,未开始\r\n";

    vec![
        // 0 · 收件箱：验证码（未读）
        Mail {
            folder: "INBOX",
            age: Duration::minutes(25),
            flags: &[],
            from: security.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: encode_words("您的登录验证码"),
            headers: vec![auth_pass("account.example.com")],
            body: alternative(
                "您正在登录 mini-mail 测试账号，验证码：384920，10 分钟内有效。\n如非本人操作，请忽略本邮件。",
                "<div style=\"font-family:sans-serif\"><p>您正在登录 mini-mail 测试账号，验证码：</p>\
                 <p style=\"font-size:28px;letter-spacing:6px\"><b>384920</b></p>\
                 <p style=\"color:#888\">10 分钟内有效。如非本人操作，请忽略本邮件。</p></div>",
            ),
        },
        // 1 · 收件箱：纯文本周会纪要（未读）
        Mail {
            folder: "INBOX",
            age: hours(2),
            flags: &[],
            from: zhang.clone(),
            to: vec![me.clone()],
            cc: vec![peer1.clone()],
            subject: encode_words("周会纪要（第 51 周）"),
            headers: vec![],
            body: plain_qp(
                "大家好，\n\n本周周会纪要如下：\n1. 同步引擎重构已合入主干，下周开始灰度。\n\
                 2. 移动端 HTML 正文渲染完成联调。\n3. 年终述职安排在 12 月 30 日下午。\n\n\
                 有问题随时找我。\n\n张伟",
            ),
        },
        // 2 · 收件箱：回复周会纪要（未读，同一会话）
        Mail {
            folder: "INBOX",
            age: Duration::minutes(70),
            flags: &[],
            from: peer1.clone(),
            to: vec![zhang.clone(), me.clone()],
            cc: vec![],
            subject: format!("Re: {}", encode_words("周会纪要（第 51 周）")),
            headers: vec![("In-Reply-To", mid(1)), ("References", mid(1))],
            body: plain(
                "收到，第 2 点我这边周三前补完测试用例。\n\n> 2. 移动端 HTML 正文渲染完成联调。\n",
            ),
        },
        // 3 · 收件箱：会议邀请（未读，带 text/calendar）
        Mail {
            folder: "INBOX",
            age: days(1, 2),
            flags: &[],
            from: peer1.clone(),
            to: vec![me.clone()],
            cc: vec![zhang.clone()],
            subject: encode_words("会议邀请：2026 年度项目评审"),
            headers: vec![],
            body: Part::Multi {
                subtype: "alternative",
                params: String::new(),
                parts: vec![
                    plain_qp("2026 年度项目评审\n时间：三天后 14:00（北京时间）\n地点：3 号会议室"),
                    html("<p><b>2026 年度项目评审</b></p><p>时间：三天后 14:00（北京时间）<br>地点：3 号会议室</p>"),
                    Part::Text {
                        subtype: "calendar",
                        charset: "utf-8",
                        data: invitation_ics(peer1, me, now).into_bytes(),
                        cte: Cte::Base64,
                        params: "; method=REQUEST".into(),
                    },
                ],
            },
        },
        // 4 · 收件箱：营销 HTML（已读，远程图片 + 跟踪像素，DMARC 通过）
        Mail {
            folder: "INBOX",
            age: days(1, 5),
            flags: &[r"\Seen"],
            from: shop.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: encode_words("本周精选：冬季新品 5 折起"),
            headers: vec![
                auth_pass("shop.example.com"),
                (
                    "List-Unsubscribe",
                    "<https://shop.example.com/unsubscribe?u=seed>".into(),
                ),
            ],
            body: alternative(
                "本周精选：冬季新品 5 折起。羽绒服、围巾、保温杯，满 199 包邮。查看详情：https://shop.example.com/winter",
                "<html><body style=\"margin:0\"><table width=\"100%\"><tr><td align=\"center\">\
                 <img src=\"https://img.shop.example.com/banner-winter-2026.jpg\" width=\"600\" alt=\"冬季新品\">\
                 <h2>冬季新品 5 折起</h2><p>羽绒服、围巾、保温杯，满 199 包邮。</p>\
                 <a href=\"https://shop.example.com/winter?utm_source=mail\">立即选购</a>\
                 <img src=\"https://track.shop.example.com/open.gif?id=seed\" width=\"1\" height=\"1\" alt=\"\">\
                 </td></tr></table></body></html>",
            ),
        },
        // 5 · 收件箱：带附件（未读 + 星标）
        Mail {
            folder: "INBOX",
            age: days(2, 3),
            flags: &[r"\Flagged"],
            from: lina.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: encode_words("合同草案与报价单，请审阅"),
            headers: vec![],
            body: mixed(vec![
                plain("您好，\n\n附件是合同草案与 2026 年第四季度报价单，请审阅后回复意见。\n\n李娜"),
                attachment("application/pdf", "报价单-2026Q4.pdf", tiny_pdf("Quotation 2026Q4")),
                attachment("text/csv", "明细.csv", csv_detail.as_bytes().to_vec()),
            ]),
        },
        // 6 · 收件箱：已读 + 已回复（「已发送」里有回复）
        Mail {
            folder: "INBOX",
            age: days(2, 20),
            flags: &[r"\Seen", r"\Answered"],
            from: peer1.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: encode_words("项目排期确认"),
            headers: vec![],
            body: plain("排期表我更新到共享盘了，联调定在 1 月 8 日开始，你看看是否可行？"),
        },
        // 7 · 收件箱：cid 内嵌图片（已读）
        Mail {
            folder: "INBOX",
            age: days(3, 1),
            flags: &[r"\Seen"],
            from: peer2.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: encode_words("新版 Logo 设计稿（内嵌图片）"),
            headers: vec![],
            body: Part::Multi {
                subtype: "alternative",
                params: String::new(),
                parts: vec![
                    plain_qp("新版 Logo 设计稿见下图（需要显示 HTML 才能看到）。"),
                    Part::Multi {
                        subtype: "related",
                        params: "; type=\"text/html\"".into(),
                        parts: vec![
                            html(&format!(
                                "<p>新版 Logo 设计稿如下：</p><p><img src=\"cid:{logo_cid}\" width=\"64\" height=\"64\" alt=\"Logo\"></p><p>欢迎提意见。</p>"
                            )),
                            Part::File {
                                mime: "image/png",
                                filename: "logo-2026.png".into(),
                                data: logo_png(),
                                inline: true,
                                content_id: Some(logo_cid.clone()),
                            },
                        ],
                    },
                ],
            },
        },
        // 8 · 收件箱：GBK 编码的主题、发件人与正文（未读）
        Mail {
            folder: "INBOX",
            age: days(4, 0),
            flags: &[],
            from: Person::new("", ""),
            to: vec![me.clone()],
            cc: vec![],
            subject: encode_gbk("【通知】年终总结提交截止时间"),
            headers: vec![("From", format!("{} <{}>", encode_gbk(&wangfang.name), wangfang.email))],
            body: Part::Text {
                subtype: "plain",
                charset: "gbk",
                data: gbk_body.into_owned(),
                cte: Cte::Base64,
                params: String::new(),
            },
        },
        // 9 · 收件箱：emoji 主题（Q 编码）+ 远程图片（未读）
        Mail {
            folder: "INBOX",
            age: days(6, 0),
            flags: &[],
            from: travel.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: encode_q("🎄 圣诞假期出行提醒"),
            headers: vec![],
            body: alternative(
                "圣诞假期出行高峰将至，建议提前 2 小时到达机场。",
                "<p><img src=\"https://cdn.travel.example.com/xmas-2026.png\" width=\"480\" alt=\"圣诞\"></p>\
                 <p>圣诞假期出行高峰将至，建议提前 <b>2 小时</b>到达机场。</p>",
            ),
        },
        // 10 · 收件箱：英文通知（已读）
        Mail {
            folder: "INBOX",
            age: days(5, 0),
            flags: &[r"\Seen"],
            from: github.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: "Re: [mini-mail] Add fake mail provider for e2e tests (PR #42)".into(),
            headers: vec![auth_pass("github.example.com")],
            body: alternative(
                "@reviewer approved these changes.\n\nView it on GitHub: https://github.example.com/mini-mail/pull/42",
                "<p><b>@reviewer</b> approved these changes.</p>\
                 <p><a href=\"https://github.example.com/mini-mail/pull/42\">View it on GitHub</a></p>",
            ),
        },
        // 11 · 收件箱：多收件人 + 抄送（已读）
        Mail {
            folder: "INBOX",
            age: days(8, 0),
            flags: &[r"\Seen"],
            from: zhang.clone(),
            to: vec![me.clone(), peer1.clone()],
            cc: vec![peer2.clone()],
            subject: encode_words("Q1 预算分配讨论"),
            headers: vec![],
            body: plain("Q1 预算初稿已出，研发 60%、市场 25%、行政 15%，周四前请反馈意见。"),
        },
        // 12 · 收件箱：长文本（已读）
        Mail {
            folder: "INBOX",
            age: days(12, 0),
            flags: &[r"\Seen"],
            from: zhang.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: encode_words("2026 年第四季度工作总结（长文）"),
            headers: vec![],
            body: plain_qp(&(1..=12)
                .map(|i| format!("第 {i} 部分：本季度我们完成了既定目标的第 {i} 项，过程中遇到的主要问题与解决方案如下，详细数据见附表。"))
                .collect::<Vec<_>>()
                .join("\n\n")),
        },
        // 13 · 收件箱：引用回复链（已读）
        Mail {
            folder: "INBOX",
            age: days(15, 0),
            flags: &[r"\Seen"],
            from: peer2.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: format!("Re: Re: {}", encode_words("服务器迁移方案")),
            headers: vec![],
            body: plain(
                "同意方案 B，周末窗口期执行。\n\n> 方案 B 风险更低，但需要多一台临时机器。\n>> 迁移方案有 A、B 两种，请评估。\n",
            ),
        },
        // 14 · 收件箱：电子发票（已读 + 星标，HTML + PDF）
        Mail {
            folder: "INBOX",
            age: days(20, 0),
            flags: &[r"\Seen", r"\Flagged"],
            from: invoice.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: encode_words("发票已开具（电子发票）"),
            headers: vec![auth_pass("fapiao.example.cn")],
            body: mixed(vec![
                html("<p>您的电子发票已开具，金额 <b>¥ 1,280.00</b>，详见附件。</p>"),
                attachment("application/pdf", "电子发票-20261130.pdf", tiny_pdf("E-Invoice 20261130")),
            ]),
        },
        // 15 · 已发送：回复排期（已读）
        Mail {
            folder: "Sent",
            age: days(2, 18),
            flags: &[r"\Seen"],
            from: me.clone(),
            to: vec![peer1.clone()],
            cc: vec![],
            subject: format!("Re: {}", encode_words("项目排期确认")),
            headers: vec![("In-Reply-To", mid(6)), ("References", mid(6))],
            body: plain("可以，1 月 8 日开始联调没问题。\n\n> 排期表我更新到共享盘了，联调定在 1 月 8 日开始，你看看是否可行？\n"),
        },
        // 16 · 已发送：带附件 + 抄送
        Mail {
            folder: "Sent",
            age: days(1, 20),
            flags: &[r"\Seen"],
            from: me.clone(),
            to: vec![lina.clone()],
            cc: vec![peer2.clone()],
            subject: encode_words("报价单已收到"),
            headers: vec![],
            body: mixed(vec![
                plain("李娜你好，报价单已收到，签字页见附件。"),
                attachment("application/pdf", "签字页.pdf", tiny_pdf("Signature Page")),
            ]),
        },
        // 17 · 已发送：纯文本
        Mail {
            folder: "Sent",
            age: days(9, 0),
            flags: &[r"\Seen"],
            from: me.clone(),
            to: vec![zhang.clone()],
            cc: vec![],
            subject: encode_words("下周出差安排"),
            headers: vec![],
            body: plain_8bit("下周二到周四去上海出差，期间邮件回复可能稍慢。"),
        },
        // 18 · 已发送：HTML 投票
        Mail {
            folder: "Sent",
            age: days(14, 0),
            flags: &[r"\Seen"],
            from: me.clone(),
            to: vec![peer1.clone(), peer2.clone()],
            cc: vec![],
            subject: encode_words("周末聚餐投票"),
            headers: vec![],
            body: alternative(
                "周末聚餐投票：火锅 / 烤肉 / 日料，回复数字即可。",
                "<p>周末聚餐投票：</p><ol><li>火锅</li><li>烤肉</li><li>日料</li></ol><p>回复数字即可。</p>",
            ),
        },
        // 19 · 草稿
        Mail {
            folder: "Drafts",
            age: hours(5),
            flags: &[r"\Draft", r"\Seen"],
            from: me.clone(),
            to: vec![peer1.clone()],
            cc: vec![],
            subject: encode_words("年终述职提纲（草稿）"),
            headers: vec![],
            body: plain("一、年度成果\n二、问题与反思\n三、明年计划\n（待补充）"),
        },
        // 20 · 草稿：没有收件人
        Mail {
            folder: "Drafts",
            age: days(7, 0),
            flags: &[r"\Draft", r"\Seen"],
            from: me.clone(),
            to: vec![],
            cc: vec![],
            subject: encode_words("未完成的回复"),
            headers: vec![],
            body: plain("好的，我想一下再回复你"),
        },
        // 21 · 已删除
        Mail {
            folder: "Trash",
            age: days(10, 0),
            flags: &[r"\Seen"],
            from: shop.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: encode_words("限时优惠最后一天"),
            headers: vec![auth_pass("shop.example.com")],
            body: html("<p>限时优惠最后一天，全场 8 折！<img src=\"https://img.shop.example.com/sale.jpg\" alt=\"sale\"></p>"),
        },
        // 22 · 已删除
        Mail {
            folder: "Trash",
            age: days(25, 0),
            flags: &[r"\Seen"],
            from: zhang.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: encode_words("旧的会议通知（已取消）"),
            headers: vec![],
            body: plain_8bit("原定周五的会议取消。"),
        },
        // 23 · 垃圾邮件：DMARC 失败 + 远程图片（未读）
        Mail {
            folder: "Junk",
            age: days(3, 0),
            flags: &[],
            from: lucky.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: encode_words("恭喜您中奖了！！！"),
            headers: vec![(
                "Authentication-Results",
                format!("{MSGID_DOMAIN}; dkim=fail; spf=softfail; dmarc=fail header.from=spam.example.net"),
            )],
            body: html(
                "<p><img src=\"http://lucky.spam.example.net/prize.gif\" alt=\"大奖\"></p>\
                 <p>恭喜您获得 iPhone 一部！<a href=\"http://lucky.spam.example.net/claim\">立即领取</a></p>",
            ),
        },
        // 24 · 垃圾邮件：英文
        Mail {
            folder: "Junk",
            age: days(11, 0),
            flags: &[],
            from: pharmacy.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: "Cheap meds online - 90% OFF".into(),
            headers: vec![],
            body: html("<p>Best prices! <a href=\"http://cheap-meds.example.biz/\">Order now</a></p>"),
        },
        // 25 · 归档：体检报告 PDF
        Mail {
            folder: "Archive",
            age: days(28, 0),
            flags: &[r"\Seen"],
            from: hospital.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: encode_words("2025 年度体检报告"),
            headers: vec![],
            body: mixed(vec![
                plain("您的 2025 年度体检报告已出，详见附件。"),
                attachment("application/pdf", "体检报告-2025.pdf", tiny_pdf("Health Report 2025")),
            ]),
        },
        // 26 · 归档
        Mail {
            folder: "Archive",
            age: days(27, 0),
            flags: &[r"\Seen"],
            from: landlord.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: encode_words("租房合同（已签）"),
            headers: vec![],
            body: plain("您的租房合同已完成签署，租期 2026-01-01 至 2026-12-31。"),
        },
        // 27 · 归档：星标
        Mail {
            folder: "Archive",
            age: days(26, 0),
            flags: &[r"\Seen", r"\Flagged"],
            from: gov.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: encode_words("护照办理进度通知"),
            headers: vec![],
            body: plain("您的护照已制证完成，请于 15 个工作日内到窗口领取。"),
        },
        // 28 · 项目/2026（未读）
        Mail {
            folder: PROJECT_FOLDER,
            age: days(2, 8),
            flags: &[],
            from: peer1.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: encode_words("【项目/2026】需求评审纪要"),
            headers: vec![],
            body: plain("需求评审结论：P0 需求 12 项全部通过，P1 需求 5 项延后到二期。"),
        },
        // 29 · 项目/2026：CSV 附件
        Mail {
            folder: PROJECT_FOLDER,
            age: days(6, 0),
            flags: &[r"\Seen"],
            from: zhang.clone(),
            to: vec![me.clone(), peer1.clone()],
            cc: vec![],
            subject: encode_words("【项目/2026】里程碑计划 v2"),
            headers: vec![],
            body: mixed(vec![
                plain("里程碑计划更新到 v2，见附件。"),
                attachment("text/csv", "里程碑计划-v2.csv", csv_milestone.as_bytes().to_vec()),
            ]),
        },
        // 30 · 项目/2026：HTML（已读 + 星标）
        Mail {
            folder: PROJECT_FOLDER,
            age: days(13, 0),
            flags: &[r"\Seen", r"\Flagged"],
            from: docs_bot.clone(),
            to: vec![me.clone()],
            cc: vec![],
            subject: encode_words("【项目/2026】接口文档更新"),
            headers: vec![],
            body: html(
                "<h3>接口文档已更新</h3><ul><li>新增 <code>GET /v1/messages</code> 分页参数</li>\
                 <li>废弃 <code>POST /v1/legacy/send</code></li></ul>\
                 <p><a href=\"https://wiki.example.com/project-2026/api\">查看文档</a></p>",
            ),
        },
    ]
}

/// 历史邮件（收件箱里比常规种子更早的信）。
fn history_mail(me: &Person, index: usize) -> Mail {
    const TOPICS: [&str; 6] = [
        "例行周报",
        "系统维护通知",
        "客户反馈汇总",
        "代码评审提醒",
        "部门活动报名",
        "月度账单",
    ];
    let senders = [
        Person::new("张伟", "zhang.wei@corp.example.cn"),
        Person::new("李娜", "li.na@partner.example.com"),
        Person::new("运维平台", "ops@corp.example.cn"),
        Person::new("Billing", "billing@cloud.example.com"),
    ];
    let topic = TOPICS[index % TOPICS.len()];
    Mail {
        folder: "INBOX",
        age: Duration::days(31) + Duration::hours(7 * index as i64),
        flags: if index % 4 == 3 { &[] } else { &[r"\Seen"] },
        from: senders[index % senders.len()].clone(),
        to: vec![me.clone()],
        cc: vec![],
        subject: encode_words(&format!("历史邮件 #{index}：{topic}")),
        headers: vec![],
        body: plain(&format!(
            "这是第 {index} 封历史邮件（{topic}），用于测试「加载更早邮件」。"
        )),
    }
}

/// 排好日期、已编码的一封邮件：（日期, 文件夹, 标记, 原文）。
type Prepared = (
    DateTime<FixedOffset>,
    &'static str,
    &'static [&'static str],
    Vec<u8>,
);

/// 给一个用户生成种子邮件：建好「项目/2026」，再按日期从旧到新追加，保证 UID 随日期递增。
/// `samples` 为假时只生成 `history` 封历史邮件。
pub(crate) fn seed_user(
    state: &mut ProviderState,
    user: &UserSpec,
    others: &[&UserSpec],
    samples: bool,
    history: usize,
    now: DateTime<FixedOffset>,
) -> Result<(), String> {
    let me = Person::new(&user.display_name(), &user.email);
    let fallback = [
        Person::new("Bob", "bob@example.test"),
        Person::new("Carol", "carol@example.test"),
    ];
    let peer = |i: usize| {
        others
            .get(i)
            .map(|u| Person::new(&u.display_name(), &u.email))
            .unwrap_or_else(|| fallback[i].clone())
    };
    let (peer1, peer2) = (peer(0), peer(1));
    if samples && state.mailbox(&user.email, PROJECT_FOLDER).is_none() {
        state
            .create_mailbox(&user.email, PROJECT_FOLDER, None)
            .map_err(|e| e.to_string())?;
    }

    let local = me.local_part().to_owned();
    let samples = if samples {
        seed_mails(&me, &peer1, &peer2, now)
    } else {
        Vec::new()
    };
    let mut prepared: Vec<Prepared> = Vec::new();
    for (idx, mail) in samples.into_iter().enumerate() {
        let date = now - mail.age;
        let message_id = format!("seed-{local}-{idx:02}@{MSGID_DOMAIN}");
        prepared.push((
            date,
            mail.folder,
            mail.flags,
            build(&mail, &message_id, date),
        ));
    }
    for idx in 0..history {
        let mail = history_mail(&me, idx);
        let date = now - mail.age;
        let message_id = format!("history-{local}-{idx:05}@{MSGID_DOMAIN}");
        prepared.push((
            date,
            mail.folder,
            mail.flags,
            build(&mail, &message_id, date),
        ));
    }
    prepared.sort_by_key(|(date, ..)| *date);
    for (date, folder, flags, raw) in prepared {
        state
            .append(&user.email, folder, Arc::from(raw), flag_set(flags), date)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 种子邮件的统一时区（北京时间）。
pub(crate) fn seed_now() -> DateTime<FixedOffset> {
    let offset = FixedOffset::east_opt(8 * 3600).expect("+08:00 合法");
    Utc::now().with_timezone(&offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mime::{self, MimePart};

    fn seeded() -> ProviderState {
        let mut state = ProviderState::new(1000);
        let alice = UserSpec::new("alice@example.test", "pw");
        let bob = UserSpec::new("bob@example.test", "pw");
        state.add_user(&alice.email, &alice.password).unwrap();
        seed_user(&mut state, &alice, &[&bob], true, 5, seed_now()).unwrap();
        state
    }

    #[test]
    fn seeds_about_thirty_mails_across_folders_in_date_order() {
        let state = seeded();
        let user = state.user("alice@example.test").unwrap();
        let total: usize = user.mailboxes.values().map(|m| m.messages.len()).sum();
        assert_eq!(total, 31 + 5);
        for name in [
            "INBOX",
            "Sent",
            "Drafts",
            "Trash",
            "Junk",
            "Archive",
            PROJECT_FOLDER,
        ] {
            let mb = &user.mailboxes[name];
            assert!(!mb.messages.is_empty(), "{name} 应有种子邮件");
            assert!(
                mb.messages
                    .windows(2)
                    .all(|w| w[0].uid < w[1].uid && w[0].internal_date <= w[1].internal_date),
                "{name} 的 UID 应随日期递增"
            );
        }
        let inbox = &user.mailboxes["INBOX"];
        assert!(inbox.unseen() >= 5);
        assert!(inbox.messages.iter().any(|m| m.flags.contains(r"\Flagged")));
    }

    #[test]
    fn seeded_mails_parse_with_expected_structure() {
        let state = seeded();
        let inbox = &state.user("alice@example.test").unwrap().mailboxes["INBOX"];
        let subjects: Vec<String> = inbox
            .messages
            .iter()
            .map(|m| {
                MimePart::parse(&m.raw)
                    .field("subject")
                    .map(mime::decode_header_text)
                    .unwrap_or_default()
            })
            .collect();
        assert!(subjects.iter().any(|s| s == "【通知】年终总结提交截止时间"));
        assert!(subjects.iter().any(|s| s == "🎄 圣诞假期出行提醒"));
        assert!(subjects.iter().any(|s| s == "历史邮件 #0：例行周报"));

        let logo = inbox
            .messages
            .iter()
            .find(|m| String::from_utf8_lossy(&m.raw).contains("cid:logo-2026-alice"))
            .unwrap();
        let part = MimePart::parse(&logo.raw);
        let image = part.resolve(&[2, 2]).unwrap();
        assert_eq!(image.ctype.mime_type, "image");
        assert!(image.decoded_body().starts_with(b"\x89PNG"));

        let pdf = tiny_pdf("Hello (PDF)");
        assert!(pdf.starts_with(b"%PDF-1.4") && pdf.ends_with(b"%%EOF\n"));
    }
}
