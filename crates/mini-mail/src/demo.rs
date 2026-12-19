//! 演示数据：两个账户、若干文件夹和邮件，正文含三封真实风格的 HTML 邮件。
//!
//! 直接灌入内存 SQLite [`Store`]，使演示模式与真实模式共用同一套存储与查询路径。

use anyhow::Result;
use chrono::{Days, Local, NaiveDateTime, NaiveTime};
use cpui::ClipboardImage;
use mail_core::calendar::ics::serialize_event_ics;
use mail_core::calendar::model::{
    Attendee, Calendar, CalendarEvent, CalendarKind, EventStatus, InviteMethod, ParticipationStatus,
};
use mail_core::calendar::tz::local_naive_to_utc_ts;
use mail_core::model::{
    Account, AccountSource, Address, Attachment, AttachmentData, AuthMethod, Flags, Folder,
    FolderId, FolderRole, MessageBody, MessageId, MessageSummary, OAuthProvider, Security,
    ServerConfig,
};
use mail_core::smtp::{OutgoingAttachment, OutgoingMessage};
use mail_core::store::Store;

use crate::icon;

const NEWSLETTER: &str = include_str!("../../mail-html/fixtures/newsletter.html");
const REPLY: &str = include_str!("../../mail-html/fixtures/reply.html");
const RECEIPT: &str = include_str!("../../mail-html/fixtures/receipt.html");

fn server(host: &str, port: u16, security: Security) -> ServerConfig {
    ServerConfig {
        host: host.to_owned(),
        port,
        security,
    }
}

/// 生成灌满演示数据的内存 [`Store`]。时间相对“现在”推算，列表能看到今天、昨天、本周和更早的邮件。
pub fn store() -> Result<Store> {
    let mut store = Store::open_in_memory()?;
    seed_store(&mut store)?;
    Ok(store)
}

/// 将演示账户、文件夹与邮件写入指定的 [`Store`]。
pub fn seed_store(store: &mut Store) -> Result<()> {
    let qq = store.add_account(&Account {
        id: 0,
        display_name: "李雷".into(),
        email: "lilei@qq.com".into(),
        login: "lilei@qq.com".into(),
        imap: server("imap.qq.com", 993, Security::Tls),
        smtp: server("smtp.qq.com", 465, Security::Tls),
        auth: AuthMethod::Password,
        signature: "-- \n李雷".into(),
        note: "工作邮箱".into(),
        group_id: None,
        sort_order: 0,
        source: AccountSource::Direct,
    })?;
    let gmail = store.add_account(&Account {
        id: 0,
        display_name: "Li Lei".into(),
        email: "lilei.dev@gmail.com".into(),
        login: "lilei.dev@gmail.com".into(),
        imap: server("imap.gmail.com", 993, Security::Tls),
        smtp: server("smtp.gmail.com", 465, Security::Tls),
        auth: AuthMethod::OAuth2(OAuthProvider::Google),
        signature: String::new(),
        note: String::new(),
        group_id: None,
        sort_order: 0,
        source: AccountSource::Direct,
    })?;

    let qq_folders = store.folders_of(qq.id)?;
    let qq_inbox = find_role(&qq_folders, FolderRole::Inbox);
    let qq_sent = find_role(&qq_folders, FolderRole::Sent);
    let qq_junk = find_role(&qq_folders, FolderRole::Junk);

    store.upsert_folder(
        &Folder {
            id: 0,
            account_id: qq.id,
            path: "Archive".into(),
            delimiter: Some('/'),
            role: FolderRole::Archive,
            selectable: true,
            unread: 0,
            total: 0,
        },
        None,
        None,
    )?;

    let (work_id, _) = store.upsert_folder(
        &Folder {
            id: 0,
            account_id: qq.id,
            path: "工作".into(),
            delimiter: Some('/'),
            role: FolderRole::Other,
            selectable: true,
            unread: 0,
            total: 0,
        },
        None,
        None,
    )?;
    let _ = work_id;
    let (proj_a, _) = store.upsert_folder(
        &Folder {
            id: 0,
            account_id: qq.id,
            path: "工作/项目A".into(),
            delimiter: Some('/'),
            role: FolderRole::Other,
            selectable: true,
            unread: 0,
            total: 0,
        },
        None,
        None,
    )?;

    let gmail_folders = store.folders_of(gmail.id)?;
    let gmail_inbox = find_role(&gmail_folders, FolderRole::Inbox);
    store.upsert_folder(
        &Folder {
            id: 0,
            account_id: gmail.id,
            path: "[Gmail]/Starred".into(),
            delimiter: Some('/'),
            role: FolderRole::Flagged,
            selectable: true,
            unread: 0,
            total: 0,
        },
        None,
        None,
    )?;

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

    push(
        store,
        qq.id,
        qq_inbox,
        &qq.email,
        Address::new("韩梅梅", "hanmeimei@example.com"),
        "Re: 邮箱客户端进度同步",
        "好的，周四下午三点可以。我把议程放在下面了，有补充直接回复这封邮件。",
        now - hour,
        Flags::default(),
        html(REPLY),
    )?;

    let mut receipt = html(RECEIPT);
    let receipt_pdf = demo_invoice_pdf();
    let receipt_preview_png = demo_logo_png();
    receipt.attachments.push(Attachment {
        index: 0,
        filename: "电子发票-202612120042.pdf".into(),
        mime_type: "application/pdf".into(),
        size: receipt_pdf.len(),
        content_id: None,
        inline: false,
    });
    receipt.attachments.push(Attachment {
        index: 1,
        filename: "订单商品截图.png".into(),
        mime_type: "image/png".into(),
        size: receipt_preview_png.len(),
        content_id: None,
        inline: false,
    });
    let receipt_id = push(
        store,
        qq.id,
        qq_inbox,
        &qq.email,
        Address::new("云购商城", "service@example.com"),
        "您的订单 202612120042 已付款成功",
        "尊敬的张三，您好！您的订单已于 2026-12-12 10:24 付款成功，我们将尽快为您发货。",
        now - 3 * hour,
        Flags::default(),
        receipt,
    )?;
    store.save_attachments(
        receipt_id,
        &[
            AttachmentData {
                index: 0,
                filename: "电子发票-202612120042.pdf".into(),
                mime_type: "application/pdf".into(),
                content_id: None,
                inline: false,
                data: receipt_pdf,
            },
            AttachmentData {
                index: 1,
                filename: "订单商品截图.png".into(),
                mime_type: "image/png".into(),
                content_id: None,
                inline: false,
                data: receipt_preview_png,
            },
        ],
    )?;

    let logo_png = demo_logo_png();
    let mut newsletter = html(NEWSLETTER);
    newsletter.attachments.push(Attachment {
        index: 0,
        filename: "logo.png".into(),
        mime_type: "image/png".into(),
        size: logo_png.len(),
        content_id: Some("logo@mini-mail".into()),
        inline: true,
    });
    let newsletter_id = push(
        store,
        qq.id,
        qq_inbox,
        &qq.email,
        Address::new("极客周刊", "weekly@example.com"),
        "极客周刊 · 第 128 期：用 CPU 渲染界面，内存只要 28 MB",
        "每周一封，精选 Rust、前端与系统编程的好文章。",
        now - 26 * hour,
        read,
        newsletter,
    )?;
    store.save_attachments(
        newsletter_id,
        &[AttachmentData {
            index: 0,
            filename: "logo.png".into(),
            mime_type: "image/png".into(),
            content_id: Some("logo@mini-mail".into()),
            inline: true,
            data: logo_png,
        }],
    )?;

    push(
        store,
        qq.id,
        qq_inbox,
        &qq.email,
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
    )?;

    push(
        store,
        qq.id,
        qq_inbox,
        &qq.email,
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
    )?;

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
    push(
        store,
        qq.id,
        qq_inbox,
        &qq.email,
        Address::new("测试机器人", "bot@example.com"),
        "长邮件测试：滚动与分块渲染",
        "这封邮件很长，用来检查阅读区按块渲染与滚动。",
        now - 90 * hour,
        read,
        text(&long),
    )?;

    for i in 0..18 {
        push(
            store,
            qq.id,
            qq_inbox,
            &qq.email,
            Address::new("系统通知", "noreply@example.com"),
            &format!("每日构建报告 #{}：全部通过", 1200 - i),
            "构建耗时 4 分 12 秒，测试 312 个全部通过，产物大小 15.4 MB。",
            now - (100 + i * 24) * hour,
            read,
            text(&format!(
                "每日构建报告 #{}\n\n构建耗时：4 分 12 秒\n测试：312 个，全部通过\n产物大小：15.4 MB",
                1200 - i
            )),
        )?;
    }

    push_with_to(
        store,
        qq.id,
        qq_sent,
        vec![Address::new("韩梅梅", "hanmeimei@example.com")],
        Address::new("李雷", "lilei@qq.com"),
        "邮箱客户端进度同步",
        "下周能约个时间过一下进度吗？",
        now - 30 * hour,
        read,
        text("梅梅，\n\n下周能约个时间过一下进度吗？\n\n李雷"),
    )?;

    // 和真实发信走同一条落库路径：多个收件人、抄送、密送和附件，供「复制到写信」演示。
    store.record_sent_message(
        qq.id,
        &OutgoingMessage {
            from: Address::new("李雷", "lilei@qq.com"),
            to: vec![
                Address::new("韩梅梅", "hanmeimei@example.com"),
                Address::new("张伟", "zhangwei@example.com"),
            ],
            cc: vec![Address::new("王芳", "wangfang@example.com")],
            bcc: vec![Address::new("项目归档", "archive@example.com")],
            subject: "第 50 周项目周报".into(),
            body_text:
                "各位好，\n\n本周进展：\n- 完成写信窗口的附件拖放\n- 修复日历提醒重复弹出\n\n\
                        下周计划：\n- 发布 v0.3.2\n\n详细数据见附件。\n\n-- \n李雷"
                    .into(),
            body_html: None,
            in_reply_to: None,
            references: None,
            attachments: vec![OutgoingAttachment {
                filename: "第50周项目周报.pdf".into(),
                mime_type: "application/pdf".into(),
                data: demo_invoice_pdf(),
                content_id: None,
            }],
            calendar_part: None,
        },
        "weekly-50@demo.mini-mail",
    )?;

    push(
        store,
        qq.id,
        qq_junk,
        &qq.email,
        Address::new("中奖通知", "lucky@spam.example"),
        "恭喜您获得 iPhone 一部！",
        "点击链接领取……",
        now - 5 * hour,
        Flags::default(),
        text("恭喜您！点击 http://spam.example/claim 领取奖品。"),
    )?;

    push(
        store,
        qq.id,
        proj_a,
        &qq.email,
        Address::new("产品经理", "pm@example.com"),
        "项目A 需求评审纪要",
        "评审结论：M1 范围不变，OAuth2 推迟到 M5。",
        now - 72 * hour,
        read,
        text("评审结论：\n\n- M1 范围不变\n- OAuth2 推迟到 M5\n- HTML 正文用 Blitz 渲染"),
    )?;

    push(
        store,
        gmail.id,
        gmail_inbox,
        &gmail.email,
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
    )?;

    push(
        store,
        gmail.id,
        gmail_inbox,
        &gmail.email,
        Address::new("Rust Weekly", "news@this-week-in-rust.example"),
        "This Week in Rust 640",
        "Hello and welcome to another issue of This Week in Rust!",
        now - 40 * hour,
        read,
        text(
            "Hello and welcome to another issue of This Week in Rust!\n\nUpdates from Rust Community: ...",
        ),
    )?;

    // 预置演示日历本与日程，并在 Gmail 收件箱放一封真实 `.ics` 会议邀请邮件（与本地已有日程产生时间冲突供演示）。
    seed_demo_calendar(store, gmail.id, gmail_inbox, &gmail.email, now)?;

    Ok(())
}

fn seed_demo_calendar(
    store: &mut Store,
    invite_account_id: i64,
    invite_folder_id: FolderId,
    invite_recipient: &str,
    now: i64,
) -> Result<()> {
    let default_cal_id = store.ensure_default_calendar()?;
    let team_cal = store.create_calendar(&Calendar {
        kind: CalendarKind::Local,
        name: "团队排期".into(),
        color: 0x059669,
        visible: true,
        read_only: false,
        ..Calendar::default()
    })?;

    let today = Local::now().date_naive();
    let tomorrow = today.checked_add_days(Days::new(1)).unwrap_or(today);
    let after_2 = today.checked_add_days(Days::new(2)).unwrap_or(today);
    let ts_at = |d: chrono::NaiveDate, h: u32, m: u32| -> i64 {
        let naive = NaiveDateTime::new(
            d,
            NaiveTime::from_hms_opt(h, m, 0).unwrap_or(NaiveTime::MIN),
        );
        local_naive_to_utc_ts(naive)
    };

    let demo_events = [
        CalendarEvent {
            id: 0,
            calendar_id: default_cal_id,
            uid: "demo-standup@mini-mail.local".into(),
            remote_href: None,
            remote_etag: None,
            title: "每日研发晨会".into(),
            description: "同步当日重点与阻塞项（每工作日重复）。".into(),
            location: "线上腾讯会议".into(),
            meeting_url: Some("https://meeting.tencent.com/dm/demo-standup".into()),
            start_ts: ts_at(today, 9, 30),
            end_ts: ts_at(today, 10, 0),
            all_day: false,
            tzid: Some("Asia/Shanghai".into()),
            rrule: Some("FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR".into()),
            exdates: Vec::new(),
            status: EventStatus::Confirmed,
            organizer: Some(Attendee::new(Some("李雷".into()), "lilei@qq.com")),
            attendees: vec![Attendee::new(
                Some("韩梅梅".into()),
                "hanmeimei@example.com",
            )],
            my_status: ParticipationStatus::Accepted,
            reminder_mins: Some(10),
            source_message_id: None,
            sequence: 0,
            raw_ics: None,
            updated_at: now,
        },
        CalendarEvent {
            id: 0,
            calendar_id: default_cal_id,
            uid: "demo-design-sync@mini-mail.local".into(),
            remote_href: None,
            remote_etag: None,
            title: "客户端动效与日历交互评审".into(),
            description: "核对月/周/日视图与会议邀请卡片交互细节。".into(),
            location: "3楼 梧桐会议室".into(),
            meeting_url: None,
            start_ts: ts_at(today, 15, 0),
            end_ts: ts_at(today, 16, 0),
            all_day: false,
            tzid: Some("Asia/Shanghai".into()),
            rrule: None,
            exdates: Vec::new(),
            status: EventStatus::Confirmed,
            organizer: None,
            attendees: Vec::new(),
            my_status: ParticipationStatus::Accepted,
            reminder_mins: Some(15),
            source_message_id: None,
            sequence: 0,
            raw_ics: None,
            updated_at: now,
        },
        CalendarEvent {
            id: 0,
            calendar_id: team_cal.id,
            uid: "demo-release-day@mini-mail.local".into(),
            remote_href: None,
            remote_etag: None,
            title: "v0.3.0 候选版本封板日".into(),
            description: "全平台构建与 SHA256 校验回归测试。".into(),
            location: String::new(),
            meeting_url: None,
            start_ts: ts_at(tomorrow, 0, 0),
            end_ts: ts_at(after_2, 0, 0),
            all_day: true,
            tzid: None,
            rrule: None,
            exdates: Vec::new(),
            status: EventStatus::Confirmed,
            organizer: None,
            attendees: Vec::new(),
            my_status: ParticipationStatus::Accepted,
            reminder_mins: Some(60),
            source_message_id: None,
            sequence: 0,
            raw_ics: None,
            updated_at: now,
        },
        CalendarEvent {
            id: 0,
            calendar_id: team_cal.id,
            uid: "demo-arch-review@mini-mail.local".into(),
            remote_href: None,
            remote_etag: None,
            title: "架构周会：同步引擎性能分析".into(),
            description: "对比 CalDAV / Google / Microsoft 增量游标开销。".into(),
            location: "线上飞书会议".into(),
            meeting_url: Some("https://vc.feishu.cn/j/123456789".into()),
            start_ts: ts_at(tomorrow, 14, 0),
            end_ts: ts_at(tomorrow, 15, 30),
            all_day: false,
            tzid: Some("Asia/Shanghai".into()),
            rrule: Some("FREQ=WEEKLY".into()),
            exdates: Vec::new(),
            status: EventStatus::Confirmed,
            organizer: Some(Attendee::new(Some("张伟".into()), "zhangwei@example.com")),
            attendees: Vec::new(),
            my_status: ParticipationStatus::Accepted,
            reminder_mins: Some(15),
            source_message_id: None,
            sequence: 0,
            raw_ics: None,
            updated_at: now,
        },
    ];
    for ev in &demo_events {
        store.upsert_calendar_event(ev, false)?;
    }

    // 生成一封带 `.ics` 会议邀请的邮件放进 Gmail 收件箱（时间与今天 15:00 日程重叠，打开即可看到冲突预警与 RSVP 按钮）。
    let invite_event = CalendarEvent {
        id: 0,
        calendar_id: default_cal_id,
        uid: "demo-invite-q4-review@example.com".into(),
        remote_href: None,
        remote_etag: None,
        title: "Q4 客户端路线图与发版评审".into(),
        description: "讨论下一阶段 CalDAV / OAuth2 日历同步体验与发版节奏。\n腾讯会议：https://meeting.tencent.com/dm/q4-review".into(),
        location: "线上腾讯会议 / B座 502".into(),
        meeting_url: Some("https://meeting.tencent.com/dm/q4-review".into()),
        start_ts: ts_at(today, 15, 30),
        end_ts: ts_at(today, 16, 30),
        all_day: false,
        tzid: Some("Asia/Shanghai".into()),
        rrule: Some("FREQ=WEEKLY;COUNT=4".into()),
        exdates: Vec::new(),
        status: EventStatus::Confirmed,
        organizer: Some(Attendee::new(Some("韩梅梅".into()), "hanmeimei@example.com")),
        attendees: vec![Attendee::new(Some("Li Lei".into()), invite_recipient)],
        my_status: ParticipationStatus::NeedsAction,
        reminder_mins: Some(15),
        source_message_id: None,
        sequence: 0,
        raw_ics: None,
        updated_at: now,
    };
    let invite_ics = serialize_event_ics(&invite_event, Some(InviteMethod::Request));
    let invite_bytes = invite_ics.into_bytes();
    let mut invite_body = MessageBody {
        text: Some(format!(
            "你好，\n\n邀请你参加今天（{}）下午 15:30 – 16:30 的「Q4 客户端路线图与发版评审」。\n\
             请在上方卡片中点击「接受 / 暂定 / 拒绝」，回复将自动同步给组织者。\n\n韩梅梅",
            today.format("%Y-%m-%d")
        )),
        html: None,
        attachments: vec![Attachment {
            index: 0,
            filename: "invite.ics".into(),
            mime_type: "text/calendar; method=REQUEST".into(),
            size: invite_bytes.len(),
            content_id: None,
            inline: false,
        }],
    };
    let invite_msg_id = push(
        store,
        invite_account_id,
        invite_folder_id,
        invite_recipient,
        Address::new("韩梅梅", "hanmeimei@example.com"),
        "邀请：Q4 客户端路线图与发版评审",
        "邀请你参加今天下午 15:30 的「Q4 客户端路线图与发版评审」，可直接接受/暂定/拒绝。",
        now - 10 * 3600,
        Flags {
            seen: true,
            ..Flags::default()
        },
        std::mem::take(&mut invite_body),
    )?;
    store.save_attachments(
        invite_msg_id,
        &[AttachmentData {
            index: 0,
            filename: "invite.ics".into(),
            mime_type: "text/calendar; method=REQUEST".into(),
            content_id: None,
            inline: false,
            data: invite_bytes,
        }],
    )?;
    Ok(())
}

/// 演示模式下模拟收到一封新邮件，写入内存数据库并返回新邮件 id。
pub fn simulate_incoming(store: &mut Store, serial: u32) -> Result<Option<MessageId>> {
    let accounts = store.list_accounts()?;
    let Some(first) = accounts.first() else {
        return Ok(None);
    };
    let folders = store.folders_of(first.id)?;
    let Some(inbox) = folders.iter().find(|f| f.role == FolderRole::Inbox) else {
        return Ok(None);
    };
    let samples = [
        (
            "Link",
            "notifications@link.com",
            "Your Link verification code: 041 305",
            "This code will expire in 10 minutes and can only be used once. Never share this code with anyone.",
            Some(
                "<div style=\"font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif; padding: 24px; background: #f8fafc;\">\
                 <div style=\"max-width: 420px; margin: 0 auto; background: #ffffff; border-radius: 16px; padding: 32px; text-align: center;\">\
                 <h2 style=\"margin: 0 0 12px; color: #111827;\">Verification code</h2>\
                 <p style=\"margin: 0 0 24px; color: #6b7280; line-height: 1.6;\">This code will expire in 10 minutes and can only be used once. Never share this code with anyone.</p>\
                 <div style=\"font-size: 36px; font-weight: 600; letter-spacing: 2px; color: #111827;\">041305</div>\
                 </div></div>",
            ),
        ),
        (
            "GitHub",
            "noreply@github.com",
            "Verify your sign-in",
            "Enter the security code below to complete sign-in: K7M9P2 (expires in 15 minutes).",
            None,
        ),
        (
            "王芳",
            "wangfang@example.com",
            "周报已更新，请查收",
            "本周完成了账户向导、加密凭据和 SQLite 本地缓存，下周开始 IMAP 同步。",
            None,
        ),
        (
            "阿里云安全",
            "security@notice.aliyun.example",
            "登录验证码",
            "【阿里云】您的登录验证码为 628491，5 分钟内有效，请勿泄露给他人。",
            None,
        ),
    ];
    let (name, email, subject, text, html_body) =
        samples[(serial.saturating_sub(1)) as usize % samples.len()];
    let id = push(
        store,
        first.id,
        inbox.id,
        &first.email,
        Address::new(name, email),
        subject,
        text,
        chrono::Utc::now().timestamp(),
        Flags::default(),
        MessageBody {
            text: Some(text.to_owned()),
            html: html_body.map(str::to_owned),
            ..MessageBody::default()
        },
    )?;
    Ok(Some(id))
}

fn find_role(folders: &[Folder], role: FolderRole) -> FolderId {
    folders.iter().find(|f| f.role == role).map_or(0, |f| f.id)
}

#[allow(clippy::too_many_arguments)]
fn push(
    store: &mut Store,
    account_id: i64,
    folder_id: FolderId,
    me_email: &str,
    from: Address,
    subject: &str,
    preview: &str,
    date: i64,
    flags: Flags,
    body: MessageBody,
) -> Result<MessageId> {
    push_with_to(
        store,
        account_id,
        folder_id,
        vec![Address::new("", me_email)],
        from,
        subject,
        preview,
        date,
        flags,
        body,
    )
}

#[allow(clippy::too_many_arguments)]
fn push_with_to(
    store: &mut Store,
    account_id: i64,
    folder_id: FolderId,
    to: Vec<Address>,
    from: Address,
    subject: &str,
    preview: &str,
    date: i64,
    flags: Flags,
    body: MessageBody,
) -> Result<MessageId> {
    let uid = store.next_local_uid(folder_id)?;
    let size = (body.html.as_ref().map_or(0, String::len)
        + body.text.as_ref().map_or(0, String::len)) as u32;
    let id = store.upsert_message(
        &MessageSummary {
            id: 0,
            account_id,
            folder_id,
            uid,
            message_id: Some(format!("{folder_id}-{uid}@demo.mini-mail")),
            subject: subject.to_owned(),
            from: Some(from),
            reply_to: Vec::new(),
            to,
            cc: Vec::new(),
            date,
            preview: preview.to_owned(),
            flags,
            has_attachments: body.attachments.iter().any(|a| !a.inline),
            size,
            in_reply_to: None,
            references: None,
            sender_auth_aligned: true,
            sender_auth_failed: false,
        },
        Some(1),
    )?;
    store.save_body(id, &body)?;
    Ok(id)
}

/// 生成演示用的 40×40 应用徽标 PNG，供 `newsletter.html` 的 `cid:logo@mini-mail` 内嵌显示。
fn demo_logo_png() -> Vec<u8> {
    ClipboardImage::from_bitmap(&icon::app_icon(40, false))
        .map(ClipboardImage::into_png)
        .unwrap_or_default()
}

/// 最小合法 PDF 文档（演示附件另存为用，可用任意 PDF 阅读器打开）。
fn demo_invoice_pdf() -> Vec<u8> {
    b"%PDF-1.4\n\
      1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
      2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n\
      3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 420 200] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >> endobj\n\
      4 0 obj << /Length 68 >> stream\nBT /F1 14 Tf 36 140 Td (mini-mail Demo Invoice #202612120042 - CNY 627.80) Tj ET\nendstream endobj\n\
      5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n\
      xref\n0 6\n0000000000 65535 f \n0000000009 00000 n \n0000000058 00000 n \n0000000115 00000 n \n0000000246 00000 n \n0000000365 00000 n \n\
      trailer << /Size 6 /Root 1 0 R >>\nstartxref\n435\n%%EOF\n"
        .to_vec()
}
