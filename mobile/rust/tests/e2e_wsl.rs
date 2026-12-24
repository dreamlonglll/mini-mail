//! 手机端桥接层对接真实 mail-server 的端到端测试：WSL 里跑的假邮件服务商（fake-mail-provider）+ 两台 mail-server。
//! 全程只连本机 127.0.0.1，绝不连接任何真实邮箱、不访问外网（远程图片只验证「待经服务器代理加载」，不真的去取）。
//!
//! 只调 Flutter 会调的那层（`api::*`），步骤：
//! 初始化临时数据目录 → 配对服务器 A、B → 添加 alice、bob（A）与 carol（B）→ 等三个账户的收件箱同步到种子邮件、
//! 进入实时接收 → 列收件箱 → 打开一封已读的 HTML 邮件、取正文与交给 WebView 的文档 → 经服务器 A 用 bob 发信给 carol
//! → 在 carol 的收件箱（经服务器 B 同步到本机）等到这封信、下载正文核对 → bob 的「已发送」里服务器追加的副本与
//! 本地占位行合并成一封 → 添加直连账户 dave（假服务商，不加密）→ dave 把一封带附件的种子邮件连同本机选的文件
//! 转发给 carol（直连 SMTP）→ carol 收到转发、核对三个附件 → carol 回复（经服务器 B，引用原文），原邮件标为已回复
//! → dave 收到回复 → 删除 dave、移除两台服务器 → 关闭内核、删除临时目录。
//!
//! 运行（环境用 `scripts/e2e/wsl-up.sh` 拉起，它输出的 summary.json 里 `pair_a_mobile` / `pair_b_mobile` 是给手机端的
//! 一次性配对链接）：
//!
//! ```text
//! MINI_MAIL_E2E_SUMMARY=<summary.json 路径> cargo test --locked --test e2e_wsl -- --ignored --nocapture
//! ```
//!
//! 没设 `MINI_MAIL_E2E_SUMMARY` 时打印一行说明后直接通过。配对码用一次就失效，再跑要生成新链接，写进 summary 的副本：
//! `mail-server pair --data-dir ~/mini-mail-e2e/server-a --name "e2e 手机端 2" --scopes read,write,send,admin --ttl 2h`
//! （服务器 B 的目录是 `server-b`）。
//!
//! 为什么不链接库：本 crate 的 crate-type 只有 cdylib、staticlib，集成测试链接不到；而给 crate-type 加 `rlib` 会让 Cargo
//! 不再对 cdylib / staticlib 做 LTO（release 的 rustc 参数里 `-C lto=thin` 消失，Android 的 .so 变大）。所以这里用
//! `#[path]` 把 `src/` 的模块按 `src/lib.rs` 的同一棵模块树编进本测试（`src/lib.rs` 增删模块时这里要同步）。
//! 代价：各模块里的单元测试在这个测试二进制里也会编译并再跑一遍（不带 `--ignored` 时）。

#[path = "../src/api/mod.rs"]
pub mod api;
#[path = "../src/background.rs"]
mod background;
#[path = "../src/body_html.rs"]
mod body_html;
#[path = "../src/compose.rs"]
mod compose;
#[path = "../src/convert.rs"]
mod convert;
#[path = "../src/frb_generated.rs"]
mod frb_generated;
#[path = "../src/servers.rs"]
mod servers;
#[path = "../src/service.rs"]
mod service;
#[path = "../src/state.rs"]
mod state;
#[path = "../src/update.rs"]
mod update;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use api::models::{
    AccountInfo, AccountSourceKind, BodyInfo, ComposeAttachment, FolderInfo, FolderRoleKind,
    MailServerInfo, ManualAccountRequest, MessageItem, PairFailureKind, PairInput,
    RemoteAccountStateKind, ServerHealthKind, ServerSecurity, ServerSettings, SyncStateKind,
};

/// 指向 summary.json 的环境变量。
const SUMMARY_ENV: &str = "MINI_MAIL_E2E_SUMMARY";
/// 登记到服务器的设备名（服务器以配对码上的名字为准，这里是客户端自报的）。
const DEVICE_NAME: &str = "e2e 手机端（桥接层测试）";
/// 三个账户首轮同步到种子邮件的时限。
const SYNC_TIMEOUT: Duration = Duration::from_secs(90);
/// 进入实时接收（长轮询）的时限。
const LISTEN_TIMEOUT: Duration = Duration::from_secs(90);
/// 下载一封正文的时限。
const BODY_TIMEOUT: Duration = Duration::from_secs(60);
/// 发出的信出现在 carol 收件箱、bob「已发送」合并的时限。
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(120);
/// 轮询间隔。
const POLL: Duration = Duration::from_millis(500);
/// 等待期间每隔多久「立即同步」一次（打断长轮询）。
const KICK_EVERY: Duration = Duration::from_secs(5);
/// 列邮件时取的条数（种子 + 历史邮件 + 并行的桌面端 e2e 投的信，都在这个范围里）。
const PAGE: u32 = 400;

/// 每个用户收件箱里都有的种子邮件（未读）。
const SEED_SUBJECT: &str = "您的登录验证码";
/// 种子里的营销 HTML 邮件（已读，远程图片 + 跟踪像素，DMARC 通过）。
const HTML_SUBJECT: &str = "本周精选：冬季新品 5 折起";
const HTML_SENDER: &str = "news@shop.example.com";

/// 种子里带两个附件（PDF + CSV）的纯文本邮件。
const CONTRACT_SUBJECT: &str = "合同草案与报价单，请审阅";
/// 转发的抬头（mail-core `reply::forward`）。
const FORWARD_HEADER: &str = "---------- 转发的邮件 ----------";

const ALICE: &str = "alice@example.test";
const BOB: &str = "bob@example.test";
const CAROL: &str = "carol@example.test";
/// 直连账户：假服务商上的 dave（IMAP 1143 / SMTP 1025，不加密，密码是 wsl-up.sh 设的测试密码）。
const DAVE: &str = "dave@example.test";
const DAVE_SECRET: &str = "dave-e2e-pass";

#[test]
#[ignore = "需要 WSL 里的 e2e 环境（scripts/e2e/wsl-up.sh）：设置 MINI_MAIL_E2E_SUMMARY 后带 --ignored 运行"]
fn mobile_bridge_against_wsl_mail_servers() {
    let Some(summary_path) = std::env::var_os(SUMMARY_ENV).filter(|v| !v.is_empty()) else {
        println!(
            "跳过手机端桥接层 e2e：没有设置 {SUMMARY_ENV}（指向 scripts/e2e/wsl-up.sh 输出的 summary.json）"
        );
        return;
    };
    let summary = Summary::load(Path::new(&summary_path));
    let started = clock();
    let mut data = DataDir::create();

    // 1. 初始化（Flutter 的 RustLib.init() 先调 init_app，再由界面传数据目录调 init）
    api::app::init_app();
    let data_dir = data.path.join("mini-mail").display().to_string();
    let info = api::app::init(data_dir.clone()).expect("init 失败");
    assert_eq!(info.data_dir, data_dir);
    assert_eq!(info.account_count, 0, "全新的数据目录里没有账户");
    assert!(api::servers::list_servers().unwrap().is_empty());
    step(format!("init：{data_dir}"));

    // 2. 配对两台服务器
    let server_a = pair("服务器 A", &summary.pair_a);
    let server_b = pair("服务器 B", &summary.pair_b);
    assert_ne!(server_a.id, server_b.id);
    assert_eq!(api::servers::list_servers().unwrap().len(), 2);

    // 3. 添加服务器上的账户
    let added_a = add_accounts(&server_a, &[ALICE, BOB]);
    let added_b = add_accounts(&server_b, &[CAROL]);
    let (alice, bob, carol) = (&added_a[0], &added_a[1], &added_b[0]);
    let accounts = api::accounts::list_accounts().unwrap();
    assert_eq!(accounts.len(), 3);
    assert!(
        accounts
            .iter()
            .all(|a| a.source == AccountSourceKind::Relay && a.server_id.is_some())
    );
    let server_a_now = api::servers::get_server(server_a.id).unwrap();
    assert_eq!(server_a_now.account_count, 2);
    assert_eq!(server_a_now.account_emails.len(), 2);
    for email in [ALICE, BOB] {
        assert!(
            server_a_now
                .account_emails
                .iter()
                .any(|e| e.eq_ignore_ascii_case(email)),
            "服务器 A 名下应有 {email}：{:?}",
            server_a_now.account_emails
        );
    }

    // 4. 等首轮同步：三个账户的收件箱都出现种子邮件
    let inboxes = wait_for(
        "三个账户的收件箱同步到种子邮件",
        SYNC_TIMEOUT,
        || {
            let mut ready = Vec::new();
            let mut pending = Vec::new();
            for account in [alice, bob, carol] {
                match folder_of(account.id, FolderRoleKind::Inbox)
                    .filter(|inbox| find_subject(inbox.id, SEED_SUBJECT).is_some())
                {
                    Some(inbox) => ready.push(inbox),
                    None => pending.push(format!("{}：{}", account.email, status_of(account.id))),
                }
            }
            if pending.is_empty() {
                Ok(ready)
            } else {
                Err(pending.join("；"))
            }
        },
    );
    let (alice_inbox, bob_inbox, carol_inbox) = (&inboxes[0], &inboxes[1], &inboxes[2]);

    // 5. 列收件箱
    for (account, inbox) in [(alice, alice_inbox), (bob, bob_inbox), (carol, carol_inbox)] {
        let folders = api::mailbox::list_folders(account.id).unwrap();
        assert_eq!(
            folders.first().map(|f| f.role),
            Some(FolderRoleKind::Inbox),
            "收件箱排在最前：{folders:?}"
        );
        assert!(
            folders.iter().any(|f| f.role == FolderRoleKind::Sent),
            "{} 应同步到「已发送」：{folders:?}",
            account.email
        );
        let page = api::mailbox::list_messages(inbox.id, 0, PAGE).unwrap();
        assert!(
            page.items.len() >= 10,
            "{} 的收件箱只有 {} 封",
            account.email,
            page.items.len()
        );
        assert!(
            page.items.windows(2).all(|w| w[0].date >= w[1].date),
            "邮件按时间新的在前"
        );
        assert!(
            page.items
                .iter()
                .all(|m| m.folder_id == inbox.id && m.account_id == account.id)
        );
        let seed = find_subject(inbox.id, SEED_SUBJECT).unwrap();
        assert_eq!(
            seed.from.as_ref().map(|a| a.email.as_str()),
            Some("no-reply@account.example.com")
        );
        let folder = api::mailbox::list_folders(account.id)
            .unwrap()
            .into_iter()
            .find(|f| f.id == inbox.id)
            .unwrap();
        step(format!(
            "{} 收件箱：本地 {} 封（文件夹计数 {}，未读 {}），共 {} 个文件夹",
            account.email,
            page.items.len(),
            folder.total,
            folder.unread,
            folders.len()
        ));
    }

    // 等三个账户都进入实时接收（经服务器的账户 = 长轮询），两台服务器都显示「已连接」
    wait_for("三个账户进入实时接收", LISTEN_TIMEOUT, || {
        let accounts = api::accounts::list_accounts().map_err(|e| e.to_string())?;
        let servers = api::servers::list_servers().map_err(|e| e.to_string())?;
        let listening = accounts
            .iter()
            .all(|a| a.status.kind == SyncStateKind::Listening);
        let connected = servers
            .iter()
            .all(|s| s.health == ServerHealthKind::Connected);
        if listening && connected {
            Ok(())
        } else {
            Err(format!(
                "账户：{}；服务器：{}",
                accounts
                    .iter()
                    .map(|a| format!("{}={}", a.email, status_text(a)))
                    .collect::<Vec<_>>()
                    .join("，"),
                servers
                    .iter()
                    .map(|s| format!("{}={:?}", s.name, s.health))
                    .collect::<Vec<_>>()
                    .join("，")
            ))
        }
    });
    let round = api::mailbox::sync_round(60).unwrap();
    assert_eq!(round.account_count, 3);
    assert!(!round.opened_engine, "界面打开的内核不由这一轮关闭");
    step(format!(
        "sync_round：{} 个账户，新邮件 {} 封{}",
        round.account_count,
        round.new_mail.len(),
        if round.timed_out { "（超时）" } else { "" }
    ));

    // 6. 打开一封 HTML 邮件（选已读的，打开时不会回写已读标记，不影响并行的桌面端 e2e）
    let html_item = find_subject(bob_inbox.id, HTML_SUBJECT)
        .unwrap_or_else(|| panic!("bob 的收件箱里没有种子 HTML 邮件「{HTML_SUBJECT}」"));
    assert!(html_item.seen, "种子里这封营销邮件是已读的");
    let opened = api::mailbox::open_message(html_item.id).unwrap();
    assert_eq!(opened.detail.item.id, html_item.id);
    assert_eq!(
        opened.detail.item.from.as_ref().map(|a| a.email.as_str()),
        Some(HTML_SENDER)
    );
    assert!(!opened.detail.sender_auth_failed);
    assert_eq!(
        opened.body.is_none(),
        opened.body_requested,
        "本地没有正文时才请求下载"
    );
    let body = match opened.body {
        Some(body) => body,
        None => wait_body("下载 HTML 邮件的正文", html_item.id),
    };
    let html = body.html.as_deref().expect("HTML 邮件应有 HTML 正文");
    assert!(!html.trim().is_empty());
    assert!(
        html.to_ascii_lowercase().contains("<html"),
        "正文是 HTML：{html}"
    );
    assert!(html.contains("冬季新品 5 折起"), "{html}");
    assert!(body.text.contains("冬季新品"), "纯文本部分：{}", body.text);
    let detail = api::mailbox::get_message(html_item.id).unwrap().unwrap();
    assert!(detail.has_body);
    assert!(detail.item.seen, "打开已读邮件不改变已读状态");
    assert!(!detail.item.preview.is_empty(), "下载正文后有预览");

    // 交给 WebView 的文档：CSP 在前、远程图片拦截、链接改写
    let page = api::reader::get_html_body(html_item.id, false, false)
        .unwrap()
        .expect("有 HTML 正文时应返回交给 WebView 的文档");
    assert!(page.html.starts_with("<!DOCTYPE html>"), "{}", page.html);
    assert!(page.html.contains("Content-Security-Policy"));
    assert!(
        page.html.contains("img-src data: cid:;"),
        "远程图片默认拦截"
    );
    assert!(page.html.contains("冬季新品 5 折起"));
    assert!(page.remote_images >= 1, "种子邮件有远程横幅与跟踪像素");
    assert!(!page.remote_allowed);
    assert!(
        page.remote_via_server,
        "经服务器的账户远程图片只走服务器代理"
    );
    assert!(!page.proxy_pending);
    assert_eq!(page.sender_email.as_deref(), Some(HTML_SENDER));
    assert!(
        page.links
            .iter()
            .any(|l| l.href.contains("shop.example.com/winter")),
        "链接：{:?}",
        page.links
    );
    // 用户放行远程图片、但不让它经服务器代理加载（load_proxied = false，不联网）：仍然拦截，只标记待加载
    let allowed = api::reader::get_html_body(html_item.id, true, false)
        .unwrap()
        .unwrap();
    assert!(allowed.remote_allowed);
    assert!(
        allowed.proxy_pending,
        "经服务器的账户要再带 load_proxied 取一次"
    );
    assert_eq!(allowed.remote_loaded, 0);
    assert!(
        allowed.html.contains("img-src data: cid:;"),
        "经服务器的账户从不让 WebView 直连图床"
    );
    step(format!(
        "打开 HTML 邮件「{HTML_SUBJECT}」：HTML {} 字节，交给 WebView 的文档 {} 字节，远程图片 {} 张、链接 {} 个",
        html.len(),
        page.html.len(),
        page.remote_images,
        page.links.len()
    ));

    // 7. 经服务器 A 用 bob 发信给 carol
    let stamp = format!("{}-{}", unix_now(), std::process::id());
    let subject = format!("手机端 e2e {stamp}");
    let marker = format!("mobile-e2e-marker-{stamp}");
    let mut draft = api::compose::new_draft(bob.id).unwrap();
    draft.to = format!("Carol <{CAROL}>");
    draft.subject = subject.clone();
    draft.body = format!(
        "这封信由 mobile/rust/tests/e2e_wsl.rs 经服务器 A 发出（bob → carol）。\n标记：{marker}\n{}",
        draft.body
    );
    // 与界面一样：先存进草稿箱（检查收件人与发信路线），再从草稿箱发出
    let prepared = api::compose::prepare_send(draft).unwrap();
    assert_eq!(prepared.error, None, "准备发送失败");
    let draft_id = prepared.draft.expect("准备通过时有草稿").draft_id.unwrap();
    let outcome = api::compose::send_draft(draft_id).unwrap();
    assert_eq!(outcome.error, None, "发信失败");
    assert!(
        api::compose::load_draft(draft_id).is_err(),
        "发出后草稿应已删除"
    );
    assert_eq!(outcome.repair_server_id, None);
    let sent = outcome.sent.expect("发信成功时有 sent");
    assert!(!sent.message_id_header.is_empty());
    let local_sent_id = sent.local_message_id.expect("发出后应写进本地「已发送」");
    let bob_sent = folder_of(bob.id, FolderRoleKind::Sent).expect("bob 有「已发送」");
    let local_sent = api::mailbox::get_message(local_sent_id).unwrap().unwrap();
    assert_eq!(local_sent.item.folder_id, bob_sent.id);
    assert_eq!(local_sent.item.subject, subject);
    assert!(local_sent.item.seen);
    assert_eq!(
        local_sent.message_id_header.as_deref(),
        Some(sent.message_id_header.as_str())
    );
    assert!(local_sent.to.iter().any(|a| a.email == CAROL));
    let placeholder_size = local_sent.size;
    step(format!(
        "bob → carol 已发出：「{subject}」，Message-ID {}",
        sent.message_id_header
    ));

    // 8. carol 的收件箱（经服务器 B）收到这封信
    let mut kicked = Instant::now();
    let received = wait_for(
        "carol 的收件箱收到这封信",
        DELIVERY_TIMEOUT,
        || {
            if kicked.elapsed() >= KICK_EVERY {
                api::mailbox::sync_now(Some(carol.id)).unwrap();
                kicked = Instant::now();
            }
            find_subject(carol_inbox.id, &subject)
                .ok_or_else(|| format!("carol：{}", status_of(carol.id)))
        },
    );
    let detail = api::mailbox::get_message(received.id).unwrap().unwrap();
    assert_eq!(detail.item.account_id, carol.id);
    assert_eq!(
        detail.item.from.as_ref().map(|a| a.email.as_str()),
        Some(BOB)
    );
    assert!(
        detail.to.iter().any(|a| a.email == CAROL),
        "{:?}",
        detail.to
    );
    assert_eq!(
        detail.message_id_header.as_deref(),
        Some(sent.message_id_header.as_str()),
        "收到的就是发出的那一封"
    );
    assert!(!detail.item.seen, "新邮件未读");
    // 只下载正文（不标已读，不影响并行的桌面端 e2e 对 carol 的检查）
    if !detail.has_body {
        api::mailbox::fetch_body(received.id).unwrap();
    }
    let received_body = wait_body("下载 carol 收到的正文", received.id);
    assert!(
        received_body.text.contains(&marker),
        "正文：{}",
        received_body.text
    );
    assert!(
        !api::mailbox::get_message(received.id)
            .unwrap()
            .unwrap()
            .item
            .seen,
        "只下载正文不改已读状态"
    );
    step(format!(
        "carol 收到并核对了正文（本地邮件 id {}）",
        received.id
    ));

    // 9. bob 的「已发送」：服务器发信后追加到 IMAP「已发送」，同步回来时与本地占位行合并（同一个 id、只有一封）
    let mut kicked = Instant::now();
    let merged = wait_for(
        "bob「已发送」里服务器追加的副本与本地占位行合并",
        DELIVERY_TIMEOUT,
        || {
            if kicked.elapsed() >= KICK_EVERY {
                api::mailbox::sync_now(Some(bob.id)).unwrap();
                kicked = Instant::now();
            }
            let copies = with_subject(bob_sent.id, &subject);
            let row = api::mailbox::get_message(local_sent_id).map_err(|e| e.to_string())?;
            match row {
                Some(row) if copies.len() == 1 && row.size > placeholder_size => Ok(row),
                row => Err(format!(
                    "「已发送」里同主题 {} 封，本地行大小 {:?}（占位时 {placeholder_size}），bob：{}",
                    copies.len(),
                    row.map(|r| r.size),
                    status_of(bob.id)
                )),
            }
        },
    );
    assert_eq!(merged.item.id, local_sent_id);
    assert_eq!(
        merged.message_id_header.as_deref(),
        Some(sent.message_id_header.as_str())
    );
    step(format!(
        "bob「已发送」只有一封，占位行已升级为服务器副本（大小 {placeholder_size} → {} 字节）",
        merged.size
    ));

    // 10. 直连账户 dave 转发一封带附件的种子邮件给 carol：原邮件的两个附件 + 本机选的文件，经直连 SMTP 发出
    let dave = add_dave();
    let dave_inbox = wait_for(
        "dave 的收件箱同步到种子邮件",
        SYNC_TIMEOUT,
        || {
            folder_of(dave.id, FolderRoleKind::Inbox)
                .filter(|inbox| find_subject(inbox.id, CONTRACT_SUBJECT).is_some())
                .ok_or_else(|| format!("dave：{}", status_of(dave.id)))
        },
    );
    let contract = find_subject(dave_inbox.id, CONTRACT_SUBJECT).unwrap();
    // 与在阅读页看过一样先有正文（附件数据随正文存进本地库，转发才带得上）；只下载、不标已读
    if !api::mailbox::get_message(contract.id)
        .unwrap()
        .unwrap()
        .has_body
    {
        api::mailbox::fetch_body(contract.id).unwrap();
    }
    let contract_body = wait_body("下载带附件的种子邮件", contract.id);
    let mut expected_names = attachment_names(&contract_body);
    assert_eq!(expected_names.len(), 2, "{:?}", contract_body.attachments);

    // Flutter 侧选文件后复制到缓存目录，再把路径交给 Rust
    let picked = data.path.join("picked-attachment");
    let picked_text = "手机端 e2e：用系统文件选择器选的附件\n";
    std::fs::write(&picked, picked_text).unwrap();
    let fwd_marker = format!("mobile-e2e-forward-{stamp}");
    let fwd_subject = format!("Fwd: {CONTRACT_SUBJECT}");
    let mut forward = api::compose::forward_draft(contract.id).unwrap();
    assert_eq!(forward.subject, fwd_subject);
    assert_eq!(forward.account_id, dave.id, "用原邮件所属的账户转发");
    assert_eq!(forward.skipped_attachments, 0);
    assert_eq!(forward.attachments.len(), 2, "带上原邮件的两个附件");
    assert!(
        forward.body.contains(FORWARD_HEADER),
        "原邮件没有 HTML：转发的引用接在正文里：{}",
        forward.body
    );
    forward.to = CAROL.to_owned();
    forward.body = format!("转给你看看。\n标记：{fwd_marker}\n{}", forward.body);
    forward.attachments.push(ComposeAttachment {
        filename: "会议纪要.txt".to_owned(),
        mime_type: "text/plain".to_owned(),
        size: picked_text.len() as i64,
        path: Some(picked.display().to_string()),
        message_id: None,
        index: None,
    });
    expected_names.push("会议纪要.txt".to_owned());
    let prepared = api::compose::prepare_send(forward).unwrap();
    assert_eq!(prepared.error, None, "准备发送转发失败");
    let fwd_draft = prepared.draft.expect("准备通过时有草稿");
    let fwd_id = fwd_draft.draft_id.unwrap();
    assert!(
        fwd_draft.attachments.len() == 3
            && fwd_draft
                .attachments
                .iter()
                .all(|a| a.path.is_none() && a.message_id == Some(fwd_id)),
        "存进草稿箱后附件都是草稿自己的：{:?}",
        fwd_draft.attachments
    );
    let outcome = api::compose::send_draft(fwd_id).unwrap();
    assert_eq!(outcome.error, None, "直连 SMTP 发信失败");
    assert!(
        api::compose::load_draft(fwd_id).is_err(),
        "发出后草稿应已删除"
    );
    let fwd_sent = outcome.sent.expect("发信成功时有 sent");
    let dave_sent = folder_of(dave.id, FolderRoleKind::Sent).expect("dave 有「已发送」");
    let local_fwd = api::mailbox::get_message(
        fwd_sent
            .local_message_id
            .expect("发出后应写进本地「已发送」"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(local_fwd.item.folder_id, dave_sent.id);
    assert_eq!(local_fwd.item.subject, fwd_subject);
    step(format!(
        "dave → carol 转发已发出（直连 SMTP，3 个附件），Message-ID {}",
        fwd_sent.message_id_header
    ));

    // carol（经服务器 B）收到转发：原邮件的两个附件 + 选的文件
    let received_fwd = wait_delivery(
        "carol 收到 dave 的转发",
        carol.id,
        carol_inbox.id,
        &fwd_subject,
        &fwd_sent.message_id_header,
    );
    let fwd_body = wait_body("下载 carol 收到的转发", received_fwd.id);
    assert!(fwd_body.text.contains(&fwd_marker), "{}", fwd_body.text);
    assert!(fwd_body.text.contains(FORWARD_HEADER), "{}", fwd_body.text);
    let mut names = attachment_names(&fwd_body);
    names.sort();
    expected_names.sort();
    assert_eq!(names, expected_names, "转发带上原邮件的附件与选的文件");
    step(format!("carol 收到转发，附件：{}", names.join("、")));

    // 11. carol 回复（经服务器 B）：收件人是 dave、主题加 Re:、带 In-Reply-To，纯文本原邮件的引用接在正文里；
    //     发出后 carol 收到的那封标为已回复，dave（直连 IMAP）收到回复
    let reply_marker = format!("mobile-e2e-reply-{stamp}");
    let mut reply = api::compose::reply_draft(received_fwd.id, false).unwrap();
    assert!(reply.to.contains(DAVE), "回复给发件人：{}", reply.to);
    assert_eq!(reply.subject, format!("Re: {fwd_subject}"));
    assert_eq!(reply.reply_to_message_id, Some(received_fwd.id));
    assert!(
        reply
            .in_reply_to
            .as_deref()
            .is_some_and(|v| v.contains(&fwd_sent.message_id_header)),
        "In-Reply-To：{:?}",
        reply.in_reply_to
    );
    assert!(reply.quote.is_none(), "原邮件没有 HTML");
    assert!(reply.body.contains("写道："), "{}", reply.body);
    reply.body = format!("收到，谢谢。\n标记：{reply_marker}\n{}", reply.body);
    let prepared = api::compose::prepare_send(reply).unwrap();
    assert_eq!(prepared.error, None, "准备发送回复失败");
    let reply_id = prepared.draft.expect("准备通过时有草稿").draft_id.unwrap();
    let outcome = api::compose::send_draft(reply_id).unwrap();
    assert_eq!(outcome.error, None, "经服务器回复失败");
    let reply_sent = outcome.sent.expect("发信成功时有 sent");
    assert!(
        api::mailbox::get_message(received_fwd.id)
            .unwrap()
            .unwrap()
            .item
            .answered,
        "回复后原邮件标为已回复"
    );
    let reply_subject = format!("Re: {fwd_subject}");
    let got_reply = wait_delivery(
        "dave 收到 carol 的回复",
        dave.id,
        dave_inbox.id,
        &reply_subject,
        &reply_sent.message_id_header,
    );
    let reply_body = wait_body("下载 dave 收到的回复", got_reply.id);
    assert!(
        reply_body.text.contains(&reply_marker),
        "{}",
        reply_body.text
    );
    assert!(
        reply_body.text.contains(&fwd_marker),
        "回复里引用了原文：{}",
        reply_body.text
    );
    step("dave 收到 carol 的回复，正文里有引用的原文");
    api::accounts::remove_account(dave.id).unwrap();

    // 12. 移除两台服务器：名下账户与本机缓存一并删除（不通知服务器吊销本设备）
    api::servers::remove_server(server_a.id).unwrap();
    api::servers::remove_server(server_b.id).unwrap();
    assert!(api::servers::list_servers().unwrap().is_empty());
    assert!(api::accounts::list_accounts().unwrap().is_empty());
    assert!(api::mailbox::list_folders(bob.id).unwrap().is_empty());

    // 13. 关闭内核、删除临时目录
    data.cleanup().unwrap_or_else(|err| panic!("{err}"));
    assert!(!data.path.exists());
    step(format!(
        "全部通过，用时 {:.1} 秒",
        started.elapsed().as_secs_f32()
    ));
}

// ---------------------------------------------------------------------------
// 步骤
// ---------------------------------------------------------------------------

/// summary.json 里给手机端的两个一次性配对链接。
struct Summary {
    pair_a: String,
    pair_b: String,
}

impl Summary {
    fn load(path: &Path) -> Summary {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("读取 {} 失败：{e}", path.display()));
        let json: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
            .unwrap_or_else(|e| panic!("{} 不是有效的 JSON：{e}", path.display()));
        let field = |key: &str| {
            json.get(key)
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| panic!("{} 里缺少 {key}", path.display()))
                .trim()
                .to_owned()
        };
        Summary {
            pair_a: field("pair_a_mobile"),
            pair_b: field("pair_b_mobile"),
        }
    }
}

/// 解析配对链接（只允许本机地址）→ 配对，返回服务器。
fn pair(label: &str, link: &str) -> MailServerInfo {
    let parsed = api::servers::parse_pair_link(link.to_owned())
        .unwrap_or_else(|e| panic!("{label} 的配对链接无效：{e}"));
    assert!(
        parsed.base_url.starts_with("https://127.0.0.1:"),
        "e2e 只连本机，{label} 的地址却是 {}",
        parsed.base_url
    );
    assert!(parsed.pin.is_some(), "自签名证书的配对链接应带指纹");
    let outcome = api::servers::pair_server(
        PairInput {
            link: Some(link.to_owned()),
            base_url: String::new(),
            code: String::new(),
            pin: None,
        },
        DEVICE_NAME.to_owned(),
    )
    .unwrap();
    if let Some(failure) = outcome.failure {
        let hint = if failure.kind == PairFailureKind::InvalidCode {
            "\n配对码是一次性的：用 `mail-server pair` 生成新链接写进 summary 副本，再把 MINI_MAIL_E2E_SUMMARY 指过去"
        } else {
            ""
        };
        panic!(
            "配对{label}（{}）失败：{:?} {} — {}{}{hint}",
            parsed.base_url,
            failure.kind,
            failure.title,
            failure.message,
            failure.hint.map(|h| format!("（{h}）")).unwrap_or_default()
        );
    }
    let server = outcome.server.expect("配对成功时有 server");
    assert_eq!(server.base_url, parsed.base_url);
    assert_eq!(server.tls_pin, parsed.pin, "记下了证书指纹");
    assert_eq!(server.account_count, 0);
    assert_eq!(server.health, ServerHealthKind::NoAccounts);
    step(format!(
        "配对{label}：「{}」{}（本地 id {}）",
        server.name, server.base_url, server.id
    ));
    server
}

/// 列出服务器上的账户，按邮箱勾选添加，核对添加结果与添加后的标注。
fn add_accounts(server: &MailServerInfo, emails: &[&str]) -> Vec<AccountInfo> {
    let remote = api::servers::list_remote_accounts(server.id).unwrap();
    let remote_ids: Vec<i64> = emails
        .iter()
        .map(|email| {
            let item = remote
                .iter()
                .find(|r| r.email.eq_ignore_ascii_case(email))
                .unwrap_or_else(|| panic!("「{}」上没有 {email}：{remote:?}", server.name));
            assert_eq!(item.state, RemoteAccountStateKind::NotAdded, "{item:?}");
            assert!(item.can_add, "{item:?}");
            if let Some(problem) = &item.remote_problem {
                step(format!("注意：服务器报告 {email} 的同步问题：{problem}"));
            }
            item.remote_id
        })
        .collect();
    let added = api::servers::add_remote_accounts(server.id, remote_ids).unwrap();
    assert_eq!(added.len(), emails.len());
    for (account, email) in added.iter().zip(emails) {
        assert!(account.email.eq_ignore_ascii_case(email), "{account:?}");
        assert_eq!(account.source, AccountSourceKind::Relay);
        assert_eq!(account.server_id, Some(server.id));
    }
    let after = api::servers::list_remote_accounts(server.id).unwrap();
    for account in &added {
        let item = after
            .iter()
            .find(|r| r.email.eq_ignore_ascii_case(&account.email))
            .unwrap();
        assert_eq!(item.state, RemoteAccountStateKind::Added);
        assert!(!item.can_add);
        assert_eq!(item.local_account_id, Some(account.id));
    }
    step(format!(
        "「{}」添加账户：{}",
        server.name,
        added
            .iter()
            .map(|a| format!("{}（本地 id {}）", a.email, a.id))
            .collect::<Vec<_>>()
            .join("、")
    ));
    added
}

/// 添加直连账户 dave（手动填写假服务商的地址，不加密），先做连接测试。
fn add_dave() -> AccountInfo {
    let server = |port| ServerSettings {
        host: "127.0.0.1".to_owned(),
        port,
        security: ServerSecurity::None,
    };
    let outcome = api::accounts::add_manual_account(
        ManualAccountRequest {
            email: DAVE.to_owned(),
            login: None,
            secret: DAVE_SECRET.to_owned(),
            display_name: Some("Dave".to_owned()),
            imap: server(1143),
            smtp: server(1025),
        },
        false,
    )
    .unwrap();
    let account = outcome
        .account
        .unwrap_or_else(|| panic!("添加 dave 没通过连接测试：{:?}", outcome.probe));
    assert_eq!(account.source, AccountSourceKind::Direct);
    step(format!("添加直连账户 {DAVE}（本地 id {}）", account.id));
    account
}

/// 等一封按 Message-ID 认出的信同步到收件箱（期间定时「立即同步」打断长轮询），再请求下载正文（不标已读）。
fn wait_delivery(
    what: &str,
    account_id: i64,
    inbox_id: i64,
    subject: &str,
    message_id_header: &str,
) -> MessageItem {
    let mut kicked = Instant::now();
    let item = wait_for(what, DELIVERY_TIMEOUT, || {
        if kicked.elapsed() >= KICK_EVERY {
            api::mailbox::sync_now(Some(account_id)).map_err(|e| e.to_string())?;
            kicked = Instant::now();
        }
        with_subject(inbox_id, subject)
            .into_iter()
            .find(|m| {
                api::mailbox::get_message(m.id)
                    .ok()
                    .flatten()
                    .and_then(|d| d.message_id_header)
                    .is_some_and(|id| id == message_id_header)
            })
            .ok_or_else(|| status_of(account_id))
    });
    if !api::mailbox::get_message(item.id)
        .unwrap()
        .unwrap()
        .has_body
    {
        api::mailbox::fetch_body(item.id).unwrap();
    }
    item
}

/// 正文里的普通附件（不含 cid 内嵌资源）的文件名。
fn attachment_names(body: &BodyInfo) -> Vec<String> {
    body.attachments
        .iter()
        .filter(|a| !a.inline)
        .map(|a| a.safe_name.clone())
        .collect()
}

/// 等正文下载完（`open_message` / `fetch_body` 之后），超时失败。
fn wait_body(what: &str, message_id: i64) -> BodyInfo {
    let mut retried = false;
    let started = Instant::now();
    wait_for(what, BODY_TIMEOUT, || {
        match api::mailbox::get_body(message_id).map_err(|e| e.to_string())? {
            Some(body) => Ok(body),
            None => {
                // 下载失败只经事件流（BodyFailed）通知，这里拿不到事件：过半时限还没好就重新请求一次
                if !retried && started.elapsed() >= BODY_TIMEOUT / 2 {
                    retried = true;
                    api::mailbox::fetch_body(message_id).map_err(|e| e.to_string())?;
                }
                Err("正文还没下载完".to_owned())
            }
        }
    })
}

// ---------------------------------------------------------------------------
// 工具
// ---------------------------------------------------------------------------

fn folder_of(account_id: i64, role: FolderRoleKind) -> Option<FolderInfo> {
    api::mailbox::list_folders(account_id)
        .ok()?
        .into_iter()
        .find(|f| f.role == role)
}

fn with_subject(folder_id: i64, subject: &str) -> Vec<MessageItem> {
    api::mailbox::list_messages(folder_id, 0, PAGE)
        .map(|page| page.items)
        .unwrap_or_default()
        .into_iter()
        .filter(|m| m.subject == subject)
        .collect()
}

fn find_subject(folder_id: i64, subject: &str) -> Option<MessageItem> {
    with_subject(folder_id, subject).into_iter().next()
}

fn status_text(account: &AccountInfo) -> String {
    match &account.status.detail {
        Some(detail) => format!("{:?}（{detail}）", account.status.kind),
        None => format!("{:?}", account.status.kind),
    }
}

fn status_of(account_id: i64) -> String {
    match api::accounts::list_accounts() {
        Ok(accounts) => accounts
            .iter()
            .find(|a| a.id == account_id)
            .map_or_else(|| "账户不存在".to_owned(), status_text),
        Err(err) => err,
    }
}

/// 每隔 [`POLL`] 探一次，直到 `probe` 给出结果；`Err` 是「还没好」时的状态说明，超时时带上最后一次的说明失败。
fn wait_for<T>(what: &str, timeout: Duration, mut probe: impl FnMut() -> Result<T, String>) -> T {
    let started = Instant::now();
    loop {
        match probe() {
            Ok(value) => {
                step(format!(
                    "{what}：等了 {:.1} 秒",
                    started.elapsed().as_secs_f32()
                ));
                return value;
            }
            Err(state) if started.elapsed() >= timeout => {
                panic!(
                    "等待超时（{} 秒）：{what}。最后状态：{state}",
                    timeout.as_secs()
                )
            }
            Err(_) => thread::sleep(POLL),
        }
    }
}

/// 测试开始的时刻（进度输出里的相对时间）。
fn clock() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

fn step(message: impl AsRef<str>) {
    println!(
        "[e2e +{:>5.1}s] {}",
        clock().elapsed().as_secs_f32(),
        message.as_ref()
    );
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// 临时数据目录：结束时（断言失败时也一样）先关闭进程里的邮件内核，再删除目录。
struct DataDir {
    path: PathBuf,
    removed: bool,
}

impl DataDir {
    fn create() -> DataDir {
        let path = tempfile::Builder::new()
            .prefix("mini-mail-mobile-e2e-")
            .tempdir()
            .expect("创建临时目录失败")
            .keep();
        DataDir {
            path,
            removed: false,
        }
    }

    /// 关闭内核（停引擎、关本地库、放引擎锁），再删除目录；引擎线程可能还要一会儿才放开文件，删不掉时重试几秒。
    fn cleanup(&mut self) -> Result<(), String> {
        if self.removed {
            return Ok(());
        }
        state::close_for_tests();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match std::fs::remove_dir_all(&self.path) {
                Ok(()) => break,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(200)),
                Err(err) => {
                    return Err(format!(
                        "删除临时数据目录 {} 失败：{err}",
                        self.path.display()
                    ));
                }
            }
        }
        self.removed = true;
        Ok(())
    }
}

impl Drop for DataDir {
    fn drop(&mut self) {
        if let Err(err) = self.cleanup() {
            eprintln!("{err}");
        }
    }
}
