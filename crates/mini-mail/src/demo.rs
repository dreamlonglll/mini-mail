//! M0 演示数据：两个账户、若干文件夹和邮件，正文含三封真实风格的 HTML 邮件。
//! M1/M2 接上 SQLite 缓存与 IMAP 同步后，由 `mail-core` 的存储取代。

use std::collections::HashMap;

use mail_core::model::{
    Account, AccountId, Address, Attachment, AuthMethod, Flags, Folder, FolderId, FolderRole,
    MessageBody, MessageId, MessageSummary, Security, ServerConfig,
};

const NEWSLETTER: &str = include_str!("../../mail-html/fixtures/newsletter.html");
const REPLY: &str = include_str!("../../mail-html/fixtures/reply.html");
const RECEIPT: &str = include_str!("../../mail-html/fixtures/receipt.html");

/// 内存里的邮箱：账户、文件夹、邮件与正文。
pub struct Mailbox {
    pub accounts: Vec<Account>,
    pub folders: Vec<Folder>,
    pub messages: Vec<MessageSummary>,
    bodies: HashMap<MessageId, MessageBody>,
    next_id: MessageId,
}

impl Mailbox {
    pub fn folders_of(&self, account: AccountId) -> Vec<&Folder> {
        let mut folders: Vec<&Folder> = self
            .folders
            .iter()
            .filter(|f| f.account_id == account)
            .collect();
        folders.sort_by(|a, b| (a.role.order(), &a.path).cmp(&(b.role.order(), &b.path)));
        folders
    }

    pub fn folder(&self, id: FolderId) -> Option<&Folder> {
        self.folders.iter().find(|f| f.id == id)
    }

    pub fn message(&self, id: MessageId) -> Option<&MessageSummary> {
        self.messages.iter().find(|m| m.id == id)
    }

    /// 文件夹里的邮件 id，新的在前；`query` 非空时只留主题、发件人或预览里含它的。
    pub fn list(&self, folder: FolderId, query: &str) -> Vec<MessageId> {
        let query = query.trim().to_lowercase();
        let mut list: Vec<&MessageSummary> = (self.messages.iter())
            .filter(|m| m.folder_id == folder)
            .filter(|m| query.is_empty() || matches(m, &query))
            .collect();
        list.sort_by_key(|m| std::cmp::Reverse(m.date));
        list.into_iter().map(|m| m.id).collect()
    }

    pub fn body(&self, id: MessageId) -> Option<&MessageBody> {
        self.bodies.get(&id)
    }

    pub fn set_seen(&mut self, id: MessageId, seen: bool) {
        if let Some(m) = self.messages.iter_mut().find(|m| m.id == id) {
            m.flags.seen = seen;
        }
        self.recount();
    }

    pub fn toggle_flagged(&mut self, id: MessageId) {
        if let Some(m) = self.messages.iter_mut().find(|m| m.id == id) {
            m.flags.flagged = !m.flags.flagged;
        }
    }

    /// 删除：不在“已删除”里的移过去，已在里面的彻底删掉。
    pub fn delete(&mut self, id: MessageId) {
        let Some(index) = self.messages.iter().position(|m| m.id == id) else {
            return;
        };
        let account = self.messages[index].account_id;
        let trash = (self.folders.iter())
            .find(|f| f.account_id == account && f.role == FolderRole::Trash)
            .map(|f| f.id);
        match trash {
            Some(trash) if self.messages[index].folder_id != trash => {
                self.messages[index].folder_id = trash;
            }
            _ => {
                self.messages.remove(index);
                self.bodies.remove(&id);
            }
        }
        self.recount();
    }

    /// 全部账户收件箱里的未读数。
    pub fn inbox_unread(&self) -> u32 {
        (self.folders.iter())
            .filter(|f| f.role == FolderRole::Inbox)
            .map(|f| f.unread)
            .sum()
    }

    fn recount(&mut self) {
        for folder in &mut self.folders {
            let messages = self.messages.iter().filter(|m| m.folder_id == folder.id);
            let (mut total, mut unread) = (0, 0);
            for m in messages {
                total += 1;
                if !m.flags.seen {
                    unread += 1;
                }
            }
            folder.total = total;
            folder.unread = unread;
        }
    }

    /// 模拟收到一封新邮件（托盘“立即收取”用），返回它的 id。
    pub fn simulate_incoming(&mut self, serial: u32) -> MessageId {
        let samples = [
            (
                "王芳",
                "wangfang@example.com",
                "周报已更新，请查收",
                "本周完成了账户向导和加密凭据，下周开始 IMAP 同步。",
            ),
            (
                "GitHub",
                "noreply@github.com",
                "[mini-mail] 新的 Issue：托盘图标在高 DPI 下模糊",
                "dreamlonglll opened an issue: 托盘图标在 150% 缩放下有锯齿……",
            ),
            (
                "12306",
                "12306@rails.com.cn",
                "购票成功通知",
                "您已成功购买 12 月 20 日 G1 次列车车票，请按时乘车。",
            ),
        ];
        let (name, email, subject, text) = samples[serial as usize % samples.len()];
        let inbox = (self.folders.iter())
            .find(|f| f.account_id == 1 && f.role == FolderRole::Inbox)
            .map(|f| f.id)
            .unwrap_or(1);
        let id = self.push(
            1,
            inbox,
            Address::new(name, email),
            subject,
            text,
            chrono::Utc::now().timestamp(),
            Flags::default(),
            MessageBody {
                text: Some(format!(
                    "{text}\n\n—— 这是一封由“立即收取”模拟的新邮件（第 {serial} 封）。"
                )),
                ..MessageBody::default()
            },
        );
        self.recount();
        id
    }

    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        account: AccountId,
        folder: FolderId,
        from: Address,
        subject: &str,
        preview: &str,
        date: i64,
        flags: Flags,
        body: MessageBody,
    ) -> MessageId {
        let id = self.next_id;
        self.next_id += 1;
        let me = self
            .accounts
            .iter()
            .find(|a| a.id == account)
            .map(|a| a.email.clone());
        self.messages.push(MessageSummary {
            id,
            account_id: account,
            folder_id: folder,
            uid: id as u32,
            message_id: Some(format!("{id}@demo.mini-mail")),
            subject: subject.to_owned(),
            from: Some(from),
            to: me
                .into_iter()
                .map(|email| Address::new("", email))
                .collect(),
            cc: Vec::new(),
            date,
            preview: preview.to_owned(),
            flags,
            has_attachments: !body.attachments.is_empty(),
            size: (body.html.as_ref().map_or(0, String::len)
                + body.text.as_ref().map_or(0, String::len)) as u32,
        });
        self.bodies.insert(id, body);
        id
    }
}

fn matches(m: &MessageSummary, query: &str) -> bool {
    let from = m
        .from
        .as_ref()
        .map(|a| a.to_string().to_lowercase())
        .unwrap_or_default();
    m.subject.to_lowercase().contains(query)
        || from.contains(query)
        || m.preview.to_lowercase().contains(query)
}

fn server(host: &str, port: u16, security: Security) -> ServerConfig {
    ServerConfig {
        host: host.to_owned(),
        port,
        security,
    }
}

fn folder(id: FolderId, account: AccountId, path: &str, role: FolderRole) -> Folder {
    Folder {
        id,
        account_id: account,
        path: path.to_owned(),
        delimiter: Some('/'),
        role,
        selectable: true,
        unread: 0,
        total: 0,
    }
}

/// 生成演示邮箱。时间相对“现在”推算，列表里能看到今天、昨天、本周和更早的邮件。
pub fn mailbox() -> Mailbox {
    let accounts = vec![
        Account {
            id: 1,
            display_name: "李雷".into(),
            email: "lilei@qq.com".into(),
            login: "lilei@qq.com".into(),
            imap: server("imap.qq.com", 993, Security::Tls),
            smtp: server("smtp.qq.com", 465, Security::Tls),
            auth: AuthMethod::Password,
            signature: "-- \n李雷".into(),
        },
        Account {
            id: 2,
            display_name: "Li Lei".into(),
            email: "lilei.dev@gmail.com".into(),
            login: "lilei.dev@gmail.com".into(),
            imap: server("imap.gmail.com", 993, Security::Tls),
            smtp: server("smtp.gmail.com", 465, Security::Tls),
            auth: AuthMethod::OAuth2(mail_core::model::OAuthProvider::Google),
            signature: String::new(),
        },
    ];
    let folders = vec![
        folder(1, 1, "INBOX", FolderRole::Inbox),
        folder(2, 1, "Drafts", FolderRole::Drafts),
        folder(3, 1, "Sent Messages", FolderRole::Sent),
        folder(4, 1, "Junk", FolderRole::Junk),
        folder(5, 1, "Deleted Messages", FolderRole::Trash),
        folder(6, 1, "工作", FolderRole::Other),
        folder(7, 1, "工作/项目A", FolderRole::Other),
        folder(11, 2, "INBOX", FolderRole::Inbox),
        folder(12, 2, "[Gmail]/Starred", FolderRole::Flagged),
        folder(13, 2, "[Gmail]/Sent Mail", FolderRole::Sent),
        folder(14, 2, "[Gmail]/Trash", FolderRole::Trash),
    ];
    let mut mailbox = Mailbox {
        accounts,
        folders,
        messages: Vec::new(),
        bodies: HashMap::new(),
        next_id: 1,
    };

    let now = chrono::Utc::now().timestamp();
    let hour = 3600;
    let read = Flags {
        seen: true,
        ..Flags::default()
    };
    let html = |html: &str| MessageBody {
        html: Some(html.to_owned()),
        ..MessageBody::default()
    };
    let text = |text: &str| MessageBody {
        text: Some(text.to_owned()),
        ..MessageBody::default()
    };

    mailbox.push(
        1,
        1,
        Address::new("韩梅梅", "hanmeimei@example.com"),
        "Re: 邮箱客户端进度同步",
        "好的，周四下午三点可以。我把议程放在下面了，有补充直接回复这封邮件。",
        now - hour,
        Flags::default(),
        html(REPLY),
    );
    let mut receipt = html(RECEIPT);
    receipt.attachments.push(Attachment {
        index: 0,
        filename: "电子发票-202612120042.pdf".into(),
        mime_type: "application/pdf".into(),
        size: 86_213,
        content_id: None,
        inline: false,
    });
    mailbox.push(
        1,
        1,
        Address::new("云购商城", "service@example.com"),
        "您的订单 202612120042 已付款成功",
        "尊敬的张三，您好！您的订单已于 2026-12-12 10:24 付款成功，我们将尽快为您发货。",
        now - 3 * hour,
        Flags::default(),
        receipt,
    );
    mailbox.push(
        1,
        1,
        Address::new("极客周刊", "weekly@example.com"),
        "极客周刊 · 第 128 期：用 CPU 渲染界面，内存只要 28 MB",
        "每周一封，精选 Rust、前端与系统编程的好文章。",
        now - 26 * hour,
        read,
        html(NEWSLETTER),
    );
    mailbox.push(
        1,
        1,
        Address::new("张伟", "zhangwei@example.com"),
        "下周团建地点投票",
        "大家好，下周五团建有三个备选地点，请在周三前回复投票……",
        now - 50 * hour,
        Flags {
            seen: true,
            flagged: true,
            ..Flags::default()
        },
        text(
            "大家好，\n\n下周五团建有三个备选地点，请在周三前回复投票：\n\n\
             1. 香山徒步 + 农家乐\n2. 密室逃脱 + 火锅\n3. 室内攀岩\n\n\
             详细介绍见 https://example.com/team-building 。\n\n张伟",
        ),
    );
    mailbox.push(
        1,
        1,
        Address::new("李雷", "lilei@qq.com"),
        "Re: Re: 服务器迁移时间",
        "那就定在周六凌晨两点，我提前一天发公告。",
        now - 80 * hour,
        read,
        text(
            "那就定在周六凌晨两点，我提前一天发公告。\n\n\
             > 周六凌晨用户最少，可以考虑两点到四点。\n>\n\
             >> 迁移大概需要两个小时，什么时候做比较合适？\n>> -- \n>> 李雷",
        ),
    );
    let mut long = String::from("这封邮件很长，用来检查阅读区按块渲染与滚动。\n\n");
    for i in 1..=300 {
        long.push_str(&format!(
            "第 {i} 行：CPUI 负责界面，Blitz 负责正文排版，vello_cpu 在 CPU 上把正文画成 512 像素高的块。\n"
        ));
        if i % 50 == 0 {
            long.push_str(&format!("\n—— 第 {} 段结束 ——\n\n", i / 50));
        }
    }
    long.push_str("\n（全文完）");
    mailbox.push(
        1,
        1,
        Address::new("测试机器人", "bot@example.com"),
        "长邮件测试：滚动与分块渲染",
        "这封邮件很长，用来检查阅读区按块渲染与滚动。",
        now - 90 * hour,
        read,
        text(&long),
    );
    for i in 0..18 {
        mailbox.push(
            1,
            1,
            Address::new("系统通知", "noreply@example.com"),
            &format!("每日构建报告 #{}：全部通过", 1200 - i),
            "构建耗时 4 分 12 秒，测试 312 个全部通过，产物大小 15.4 MB。",
            now - (100 + i as i64 * 24) * hour,
            read,
            text(&format!(
                "每日构建报告 #{}\n\n构建耗时：4 分 12 秒\n测试：312 个，全部通过\n产物大小：15.4 MB",
                1200 - i
            )),
        );
    }
    mailbox.push(
        1,
        3,
        Address::new("李雷", "lilei@qq.com"),
        "邮箱客户端进度同步",
        "下周能约个时间过一下进度吗？",
        now - 30 * hour,
        read,
        text("梅梅，\n\n下周能约个时间过一下进度吗？\n\n李雷"),
    );
    mailbox.push(
        1,
        4,
        Address::new("中奖通知", "lucky@spam.example"),
        "恭喜您获得 iPhone 一部！",
        "点击链接领取……",
        now - 5 * hour,
        Flags::default(),
        text("恭喜您！点击 http://spam.example/claim 领取奖品。"),
    );
    mailbox.push(
        1,
        7,
        Address::new("产品经理", "pm@example.com"),
        "项目A 需求评审纪要",
        "评审结论：M1 范围不变，OAuth2 推迟到 M5。",
        now - 72 * hour,
        read,
        text("评审结论：\n\n- M1 范围不变\n- OAuth2 推迟到 M5\n- HTML 正文用 Blitz 渲染"),
    );
    mailbox.push(
        2,
        11,
        Address::new("Google", "no-reply@accounts.google.com"),
        "Security alert: new sign-in on Windows",
        "Your Google Account was just signed in to from a new Windows device.",
        now - 2 * hour,
        Flags::default(),
        text(
            "Your Google Account was just signed in to from a new Windows device.\n\n\
             If this was you, you don't need to do anything. If not, review your account at \
             https://myaccount.google.com/notifications",
        ),
    );
    mailbox.push(
        2,
        11,
        Address::new("Rust Weekly", "news@this-week-in-rust.example"),
        "This Week in Rust 640",
        "Hello and welcome to another issue of This Week in Rust!",
        now - 40 * hour,
        read,
        text("Hello and welcome to another issue of This Week in Rust!\n\nUpdates from Rust Community: ..."),
    );
    mailbox.recount();
    mailbox
}
