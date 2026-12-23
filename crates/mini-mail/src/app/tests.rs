use super::*;

#[test]
fn keymap_has_valid_unique_bindings() {
    use cpui::Action;
    use std::collections::HashSet;

    let map = keymap();
    let mut seen = HashSet::new();
    for &cmd in Command::all() {
        let keys: Vec<_> = map.keys(cmd).collect();
        assert!(
            !keys.is_empty(),
            "command `{}` should have at least one valid shortcut",
            cmd.name()
        );
        for k in keys {
            assert!(
                seen.insert(k),
                "shortcut {:?} is bound to more than one Command (conflict on `{}`)",
                k,
                cmd.name()
            );
        }
    }
    assert_eq!(
        map.keys(Command::Reply).next(),
        Some(cpui::Shortcut::command('r')),
        "Ctrl+R 应绑定为回复而非收取"
    );
    for &cmd in ComposeCommand::all() {
        assert!(
            map.keys(cmd).next().is_some(),
            "compose command `{}` should have at least one valid shortcut",
            cmd.name()
        );
    }
}

#[test]
fn split_url_highlights_domain_for_phishing_check() {
    assert_eq!(
        split_url_for_display("https://example.com:8443/team?a=1"),
        ("https://", "example.com:8443", "/team?a=1")
    );
    assert_eq!(
        split_url_for_display("https://paypal.com@evil.example/login?to=a@b.c"),
        ("https://paypal.com@", "evil.example", "/login?to=a@b.c"),
        "冒充域名的用户名片段不能被突出显示"
    );
    assert_eq!(
        split_url_for_display("mailto:han@example.com?subject=hi"),
        ("mailto:", "han@example.com", "?subject=hi")
    );
    assert_eq!(
        split_url_for_display("javascript:alert(1)"),
        ("", "javascript:alert(1)", "")
    );
}

#[test]
fn row_correspondent_shows_recipient_for_sent_and_drafts() {
    use mail_core::model::{Address, Flags};
    let msg = MessageSummary {
        id: 1,
        account_id: 1,
        folder_id: 1,
        uid: 1,
        message_id: None,
        subject: "测试".into(),
        from: Some(Address::new("李雷", "lilei@qq.com")),
        reply_to: vec![],
        to: vec![
            Address::new("韩梅梅", "han@example.com"),
            Address::new("张伟", "zw@example.com"),
        ],
        cc: vec![],
        date: 0,
        preview: String::new(),
        flags: Flags::default(),
        has_attachments: false,
        size: 0,
        in_reply_to: None,
        references: None,
        sender_auth_aligned: true,
        sender_auth_failed: false,
    };
    assert_eq!(row_correspondent(&msg, Some(FolderRole::Inbox)).0, "李雷");
    assert_eq!(
        row_correspondent(&msg, Some(FolderRole::Sent)).0,
        "致：韩梅梅 等 2 人"
    );
    assert_eq!(
        row_correspondent(&msg, Some(FolderRole::Drafts)).1,
        "韩梅梅"
    );
}

#[test]
fn fit_panes_shrinks_list_then_sidebar() {
    // 宽窗口：保持用户设定的宽度。
    assert_eq!(fit_panes(1240.0, 228.0, 380.0), (228.0, 380.0));
    // 稍窄：只压邮件列表。
    assert_eq!(fit_panes(940.0, 228.0, 380.0), (228.0, 352.0));
    // 更窄：列表到底后再压侧栏。
    assert_eq!(fit_panes(870.0, 228.0, 380.0), (210.0, LIST_MIN_W));
    // 再窄也不低于两栏的最小宽度。
    assert_eq!(fit_panes(600.0, 228.0, 380.0), (SIDEBAR_MIN_W, LIST_MIN_W));
}

#[test]
fn avatar_initial_and_hue_are_stable() {
    assert_eq!(avatar_initial("韩梅梅"), "韩");
    assert_eq!(avatar_initial("\"li lei\" "), "L");
    assert_eq!(avatar_initial("  "), "?");
    assert_eq!(avatar_hue("A@Example.com"), avatar_hue("a@example.com "));
}

#[test]
fn sanitize_filename_strips_traversal_and_invalid_chars() {
    assert_eq!(sanitize_filename("../../evil:file?.pdf"), "evil_file_.pdf");
    assert_eq!(sanitize_filename(".."), "attachment");
    assert_eq!(sanitize_filename("电子发票-2026.pdf"), "电子发票-2026.pdf");
    assert_eq!(
        sanitize_filename("invoice\u{202E}fdp.exe"),
        "invoicefdp.exe"
    );
    assert_eq!(sanitize_filename("CON.txt"), "_CON.txt");
    assert_eq!(sanitize_filename("doc.pdf. ."), "doc.pdf");
}

#[test]
fn reply_draft_honors_reply_to_and_preserves_references_chain() {
    use mail_core::model::{Address, Flags};
    let msg = MessageSummary {
        id: 42,
        account_id: 1,
        folder_id: 2,
        uid: 10,
        message_id: Some("leaf@example.com".into()),
        subject: "周报".into(),
        from: Some(Address::new("通知", "noreply@example.com")),
        reply_to: vec![Address::new("客服", "support@example.com")],
        to: vec![
            Address::new("我", "me@example.com"),
            Address::new("同事", "peer@example.com"),
        ],
        cc: vec![Address::new("抄送", "cc@example.com")],
        date: 1_700_000_000,
        preview: String::new(),
        flags: Flags::default(),
        has_attachments: false,
        size: 128,
        in_reply_to: Some("mid@example.com".into()),
        references: Some("<root@example.com> <mid@example.com>".into()),
        sender_auth_aligned: true,
        sender_auth_failed: false,
    };
    let draft = reply_draft(&msg, "正文", None, "me@example.com", "", true, vec![]);
    assert_eq!(draft.to.to_raw(), "support@example.com");
    assert_eq!(draft.cc.to_raw(), "peer@example.com, cc@example.com");
    assert_eq!(draft.in_reply_to.as_deref(), Some("leaf@example.com"));
    assert_eq!(
        draft.references.as_deref(),
        Some("<root@example.com> <mid@example.com> <leaf@example.com>")
    );
}

#[test]
fn unique_path_avoids_overwriting_existing_files() {
    let dir = std::env::temp_dir().join(format!("mini-mail-save-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let first = unique_path_in_dir(&dir, "report.pdf");
    assert_eq!(first, dir.join("report.pdf"));
    std::fs::write(&first, b"1").unwrap();
    let second = unique_path_in_dir(&dir, "report.pdf");
    assert_eq!(second, dir.join("report (1).pdf"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn list_entries_filter_and_group_by_date() {
    use mail_core::model::Flags;
    let now = chrono::Utc::now().timestamp();
    let make = |id: i64, date: i64, seen: bool, flagged: bool, has_att: bool| MessageSummary {
        id,
        account_id: 1,
        folder_id: 1,
        uid: id as u32,
        message_id: None,
        subject: format!("m{id}"),
        from: None,
        reply_to: vec![],
        to: vec![],
        cc: vec![],
        date,
        preview: String::new(),
        flags: Flags {
            seen,
            flagged,
            ..Flags::default()
        },
        has_attachments: has_att,
        size: 0,
        in_reply_to: None,
        references: None,
        sender_auth_aligned: true,
        sender_auth_failed: false,
    };
    let list = vec![
        make(1, now - 60, false, false, true),
        make(2, now - 36 * 3600, true, true, false),
        make(3, now - 20 * 86400, false, false, false),
    ];
    let all = build_list_entries(&list, ListFilter::All);
    assert!(all.contains(&ListRowItem::Group("今天")));
    assert!(all.contains(&ListRowItem::Group("更早")));
    assert_eq!(
        all.iter()
            .filter(|e| matches!(e, ListRowItem::Message(_)))
            .count(),
        3
    );
    let unread = build_list_entries(&list, ListFilter::Unread);
    assert_eq!(
        unread
            .iter()
            .filter(|e| matches!(e, ListRowItem::Message(_)))
            .count(),
        2
    );
    let flagged = build_list_entries(&list, ListFilter::Flagged);
    assert_eq!(
        flagged
            .iter()
            .filter(|e| matches!(e, ListRowItem::Message(_)))
            .count(),
        1
    );
    let att = build_list_entries(&list, ListFilter::HasAttachments);
    assert_eq!(
        att.iter()
            .filter(|e| matches!(e, ListRowItem::Message(_)))
            .count(),
        1
    );
}

#[test]
fn visible_folder_tree_collapses_subfolders() {
    let f1 = Folder {
        id: 1,
        account_id: 1,
        path: "INBOX".into(),
        delimiter: Some('/'),
        role: FolderRole::Inbox,
        selectable: true,
        unread: 2,
        total: 5,
    };
    let f2 = Folder {
        id: 2,
        account_id: 1,
        path: "工作".into(),
        delimiter: Some('/'),
        role: FolderRole::Other,
        selectable: true,
        unread: 0,
        total: 1,
    };
    let f3 = Folder {
        id: 3,
        account_id: 1,
        path: "工作/项目A".into(),
        delimiter: Some('/'),
        role: FolderRole::Other,
        selectable: true,
        unread: 1,
        total: 2,
    };
    let list = [&f1, &f2, &f3];
    let expanded = visible_folder_tree(&list, &HashSet::new());
    assert_eq!(expanded.len(), 3);
    assert!(expanded[1].has_children);
    assert_eq!(expanded[2].depth, 1);
    assert!(expanded[2].last);
    assert!(expanded[2].rails.is_empty());

    let mut collapsed = HashSet::new();
    collapsed.insert(2);
    let hidden = visible_folder_tree(&list, &collapsed);
    assert_eq!(hidden.len(), 2);
    assert_eq!(hidden[0].folder.id, 1);
    assert_eq!(hidden[1].folder.id, 2);
}

#[test]
fn visible_folder_tree_is_preorder_with_connectors() {
    let folder = |id: FolderId, path: &str, role: FolderRole| Folder {
        id,
        account_id: 1,
        path: path.into(),
        delimiter: Some('/'),
        role,
        selectable: true,
        unread: 0,
        total: 0,
    };
    // 按（角色, 路径）排好的输入：「工作 备份」排在「工作」与「工作/…」之间，
    // INBOX 的子文件夹排在系统文件夹之后；输出要把子文件夹挪回父文件夹正下方。
    let inbox = folder(1, "INBOX", FolderRole::Inbox);
    let sent = folder(2, "Sent", FolderRole::Sent);
    let receipts = folder(3, "INBOX/票据", FolderRole::Other);
    let work = folder(4, "工作", FolderRole::Other);
    let backup = folder(5, "工作 备份", FolderRole::Other);
    let a = folder(6, "工作/项目A", FolderRole::Other);
    let a_2026 = folder(7, "工作/项目A/2026", FolderRole::Other);
    let b = folder(8, "工作/项目B", FolderRole::Other);
    let list = [&inbox, &sent, &receipts, &work, &backup, &a, &a_2026, &b];

    let rows = visible_folder_tree(&list, &HashSet::new());
    let ids: Vec<FolderId> = rows.iter().map(|r| r.folder.id).collect();
    assert_eq!(ids, [1, 3, 2, 4, 6, 7, 8, 5]);
    let depths: Vec<usize> = rows.iter().map(|r| r.depth).collect();
    assert_eq!(depths, [0, 1, 0, 0, 1, 2, 1, 0]);
    // 项目A 后面还有项目B：画 ├，它的子项 2026 那一行要有第 1 级的竖线穿过。
    assert!(!rows[4].last);
    assert_eq!(rows[5].rails, [true]);
    assert!(rows[5].last);
    // 项目B 是最后一个子项：画 └。
    assert!(rows[6].last);
    assert!(rows[6].rails.is_empty());

    // 折叠「工作」后，它的整棵子树都不显示。
    let collapsed = HashSet::from([4]);
    let ids: Vec<FolderId> = visible_folder_tree(&list, &collapsed)
        .iter()
        .map(|r| r.folder.id)
        .collect();
    assert_eq!(ids, [1, 3, 2, 4, 5]);
}

#[test]
fn address_formatting_replaces_self_with_me() {
    let me = Address::new("李雷", "lilei@qq.com");
    let other = Address::new("韩梅梅", "han@example.com");
    assert_eq!(format_address_short(&me, "LILEI@QQ.COM"), "我");
    assert_eq!(format_address_short(&other, "lilei@qq.com"), "韩梅梅");
    assert!(format_address_detail(&me, "lilei@qq.com").ends_with("（我）"));
    assert!(!format_address_detail(&other, "lilei@qq.com").ends_with("（我）"));
    assert!(is_previewable_image(
        "photo.PNG",
        "application/octet-stream"
    ));
    assert!(is_previewable_image("pic.bin", "image/webp"));
    assert!(!is_previewable_image("invoice.pdf", "application/pdf"));
}

#[test]
fn select_message_updates_unread_and_opened_cache_in_memory() {
    let mut app = MailApp::new(None, false, true);
    let initial_unread = app.inbox_unread;
    let unseen_id = app
        .list
        .iter()
        .find(|m| !m.flags.seen)
        .expect("演示收件箱应有未读邮件")
        .id;

    app.select_message(unseen_id);
    assert_eq!(app.inbox_unread, initial_unread.saturating_sub(1));
    assert!(
        app.list
            .iter()
            .find(|m| m.id == unseen_id)
            .unwrap()
            .flags
            .seen
    );

    // 再次选中同一封已读邮件不会二次扣减未读数。
    app.select_message(unseen_id);
    assert_eq!(app.inbox_unread, initial_unread.saturating_sub(1));

    // 切到带图片附件的订单邮件，ensure_opened_cache 应解码出缩略图。
    let order_id = app
        .list
        .iter()
        .find(|m| m.has_attachments && m.subject.contains("订单"))
        .expect("演示收件箱应有带附件的订单邮件")
        .id;
    app.select_message(order_id);
    app.ensure_opened_cache(order_id);
    let cache = app.opened_cache.as_ref().expect("已建立打开邮件缓存");
    assert!(cache.has_body);
    assert!(cache.attachments.len() >= 2);
    assert!(
        !cache.thumbs.is_empty(),
        "PNG 附件应解码出图片缩略图 Bitmap"
    );
}

#[test]
fn search_debounce_shrinking_list_does_not_panic() {
    let mut app = MailApp::new(None, false, true);
    let initial_len = app.list.len();
    assert!(initial_len > 1, "演示收件箱应包含多封邮件");
    let kept_id = app.list[0].id;
    app.select_message(kept_id);

    // 模拟防抖到期：此时 self.list 仍为完整列表，首帧渲染期间到期搜索会缩短 self.list。
    app.query = "进度同步".into();
    app.search_dirty_at = Some(Instant::now() - SEARCH_DEBOUNCE - Duration::from_millis(50));

    let mut target = cpui::Offscreen::new(1280.0, 820.0, 1.0).expect("创建离屏画布失败");
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    ctx.frame(&mut target, &mut app);

    assert!(app.search_dirty_at.is_none());
    assert!(app.list.len() < initial_len, "搜索应缩小结果集");
    assert_eq!(app.selected, Some(kept_id), "搜索不应清空当前阅读区选中态");
}

#[test]
fn clicking_show_remote_images_enables_remote_loading() {
    let mut app = MailApp::new(None, false, true);
    let newsletter_id = app
        .list
        .iter()
        .find(|m| m.from.as_ref().is_some_and(|a| a.short() == "极客周刊"))
        .expect("演示收件箱应有极客周刊")
        .id;
    app.select_message(newsletter_id);

    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).expect("创建离屏画布失败");
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    for _ in 0..5 {
        ctx.frame(&mut target, &mut app);
    }
    let before_rev = app.body.as_ref().map(BodyView::revision);
    assert!(
        app.body
            .as_ref()
            .is_some_and(|b| !b.allow_remote() && b.blocked_remote() > 0),
        "默认应拦截极客周刊里的远程图片"
    );

    // 点击「显示远程图片」按钮位置（1240x780 下见 13-newsletter-dark.png 约 x=1005, y=264）。
    let mut clicked = false;
    for y in (200..340).step_by(8) {
        for x in (880..1080).step_by(16) {
            ctx.input.pointer = Some((x as f32, y as f32));
            ctx.input.pressed = true;
            ctx.frame(&mut target, &mut app);
            ctx.input.released = true;
            ctx.frame(&mut target, &mut app);
            if app.allowed_remote_messages.contains(&newsletter_id) {
                clicked = true;
                break;
            }
        }
        if clicked {
            break;
        }
    }
    assert!(clicked, "点击「显示远程图片」按钮应放行本封邮件远程图片");
    let body = app.body.as_ref().expect("放行后应已重建正文视图");
    assert!(
        body.allow_remote(),
        "放行后正文视图应切换为 allow_remote=true"
    );
    assert_ne!(
        Some(body.revision()),
        before_rev,
        "重建正文视图后 revision 应单调递增以触发重绘"
    );
    let st = body.remote_status();
    assert!(
        st.pending + st.loaded + st.failed >= 3,
        "放行后应为极客周刊的 3 张远程图片发起异步下载，实际：{st:?}"
    );
}

#[test]
fn edit_account_note_dialog_updates_and_clears_note() {
    let app = MailApp::new(None, false, true);
    let target_acc = app.accounts[1].clone();
    assert!(target_acc.note.is_empty(), "第二个演示账户默认无备注");

    struct OpenNoteOnce {
        app: MailApp,
        account: Option<Account>,
    }
    impl App for OpenNoteOnce {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(acc) = self.account.take() {
                self.app.open_edit_account_note(ui, &acc);
            }
            self.app.main_window(ui);
        }
        fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
            self.app.paint(tag, frame, rect);
        }
    }

    let mut harness = OpenNoteOnce {
        app,
        account: Some(target_acc.clone()),
    };
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).expect("创建离屏画布失败");
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());

    // 首帧打开弹窗并自动聚焦备注输入框。
    ctx.frame(&mut target, &mut harness);
    ctx.frame(&mut target, &mut harness);
    assert!(
        harness.app.pending_edit_note.is_some(),
        "打开修改备注弹窗后应持有编辑状态"
    );

    // 输入备注并按 Enter 提交保存。
    ctx.input.text = "  海外主力  ".into();
    ctx.frame(&mut target, &mut harness);
    ctx.input.keys.push(Key::Enter);
    ctx.frame(&mut target, &mut harness);

    assert!(
        harness.app.pending_edit_note.is_none(),
        "提交保存后应关闭修改备注弹窗"
    );
    let updated = harness
        .app
        .accounts
        .iter()
        .find(|a| a.id == target_acc.id)
        .expect("账户应仍存在");
    assert_eq!(updated.note, "海外主力");
    assert_eq!(
        harness
            .app
            .store
            .account(target_acc.id)
            .unwrap()
            .unwrap()
            .note,
        "海外主力"
    );
    // 多账户位置徽章应立即展示新备注。
    let gmail_folder = harness
        .app
        .folders
        .iter()
        .find(|f| f.account_id == target_acc.id && f.role == FolderRole::Inbox)
        .expect("应有收件箱")
        .id;
    let fake_msg = MessageSummary {
        id: 9999,
        account_id: target_acc.id,
        folder_id: gmail_folder,
        uid: 1,
        message_id: None,
        subject: String::new(),
        from: None,
        reply_to: vec![],
        to: vec![],
        cc: vec![],
        date: 0,
        preview: String::new(),
        flags: mail_core::model::Flags::default(),
        has_attachments: false,
        size: 0,
        in_reply_to: None,
        references: None,
        sender_auth_aligned: false,
        sender_auth_failed: false,
    };
    assert_eq!(
        harness.app.message_location_badge(&fake_msg).as_deref(),
        Some("海外主力 · 收件箱")
    );

    // 再次打开弹窗并将草稿清空后按 Enter，应清除备注并回退为邮箱前缀。
    harness.account = Some(updated.clone());
    ctx.frame(&mut target, &mut harness);
    if let Some(state) = harness.app.pending_edit_note.as_mut() {
        assert!(state.had_note);
        state.note.clear();
    }
    ctx.frame(&mut target, &mut harness);
    ctx.input.keys.push(Key::Enter);
    ctx.frame(&mut target, &mut harness);

    assert!(harness.app.pending_edit_note.is_none());
    let cleared = harness
        .app
        .accounts
        .iter()
        .find(|a| a.id == target_acc.id)
        .unwrap();
    assert_eq!(cleared.note, "");
    assert_eq!(
        harness.app.message_location_badge(&fake_msg).as_deref(),
        Some("lilei.dev · 收件箱")
    );
}

fn find_button_center(ctx: &cpui::Context, label: &str) -> (f32, f32) {
    let tree = ctx.accessibility();
    let node = tree
        .nodes
        .iter()
        .map(|(_, n)| n)
        .find(|n| n.role() == Role::Button && n.label() == Some(label))
        .unwrap_or_else(|| panic!("未在无障碍树中找到按钮「{label}」"));
    let b = node.bounds().expect("按钮应有边界矩形");
    (((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32)
}

fn step_frame(
    ctx: &mut cpui::Context,
    target: &mut cpui::Offscreen,
    app: &mut MailApp,
    now: &mut Instant,
    dt_ms: u64,
) -> cpui::FrameOutput {
    *now += Duration::from_millis(dt_ms);
    ctx.input.time = Some(*now);
    ctx.frame(target, app)
}

fn click_filter_button(
    ctx: &mut cpui::Context,
    target: &mut cpui::Offscreen,
    app: &mut MailApp,
    now: &mut Instant,
    label: &str,
) {
    let pos = find_button_center(ctx, label);
    ctx.input.pointer = Some(pos);
    ctx.input.pressed = true;
    step_frame(ctx, target, app, now, 16);
    ctx.input.released = true;
    step_frame(ctx, target, app, now, 16);
}

#[test]
fn filter_bar_pill_glides_and_interrupts_smoothly() {
    let mut app = MailApp::new(None, false, true);
    app.reduced_motion = false;
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).expect("创建离屏画布失败");
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    let mut now = Instant::now();

    // 预热到所有初始入场动效落定，验证空闲态不再请求重绘。
    for _ in 0..40 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    let idle = step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    assert!(!idle.repaint, "筛选条静止后空闲帧不应继续请求重绘");

    let slots = app.filter_pill_paint.slots;
    assert!(
        slots[0].1 > 0.0 && slots[3].1 > slots[0].1,
        "「有附件」应比「全部」宽"
    );
    assert!(
        slots[0].0 < slots[1].0 && slots[1].0 < slots[2].0 && slots[2].0 < slots[3].0,
        "四个筛选项应自左向右排列：{slots:?}"
    );
    assert!((app.filter_pill_paint.pill.0 - slots[0].0).abs() < 1e-3);
    assert!((app.filter_pill_paint.pill.1 - slots[0].1).abs() < 1e-3);

    // 1. 点击「有附件」：状态当帧生效，胶囊平滑滑移且宽度同步形变。
    click_filter_button(&mut ctx, &mut target, &mut app, &mut now, "有附件");
    ctx.input.pointer = None;
    assert_eq!(app.list_filter, ListFilter::HasAttachments);

    // 推进约 80ms（240ms 的 ~33%）：应处于起点与终点之间，未瞬移。
    for _ in 0..5 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    let (mid_x, mid_w) = app.filter_pill_paint.pill;
    assert!(
        mid_x > slots[0].0 + 5.0 && mid_x < slots[3].0 - 5.0,
        "胶囊滑移中应处于中间位置，实际 x={mid_x}, slots={slots:?}"
    );
    assert!(
        mid_w > slots[0].1 && mid_w < slots[3].1,
        "胶囊宽度应随滑移平滑形变，实际 w={mid_w}, slots={slots:?}"
    );
    // 滑移途中「有附件」槽位尚未被胶囊覆盖，不应出现“第二个激活蓝底胶囊”。
    {
        let snap = target.snapshot();
        let tree = ctx.accessibility();
        let att_b = tree
            .nodes
            .iter()
            .map(|(_, n)| n)
            .find(|n| n.role() == Role::Button && n.label() == Some("有附件"))
            .and_then(|n| n.bounds())
            .expect("应找到「有附件」按钮");
        // 取按钮左上角内缩 3px 处的背景像素（避开文字与圆角）。
        let px = (att_b.x0 + 3.0) as u32;
        let py = (att_b.y0 + 3.0) as u32;
        let rgb = snap.pixels[(py * snap.width + px) as usize];
        let (r, g, b) = ((rgb >> 16) & 0xff, (rgb >> 8) & 0xff, rgb & 0xff);
        assert!(
            r >= 245 && g >= 245 && b >= 245,
            "胶囊滑移途中目标槽位不应提前画蓝底（双胶囊缺陷），实际 RGB=({r},{g},{b})"
        );
    }

    // 2. 半途打断切往「未读」：必须从当前视觉位置平滑折返，不能先跳到「有附件」或回零。
    click_filter_button(&mut ctx, &mut target, &mut app, &mut now, "未读");
    assert_eq!(app.list_filter, ListFilter::Unread);
    let (after_interrupt_x, _) = app.filter_pill_paint.pill;
    assert!(
        (after_interrupt_x - mid_x).abs() < 35.0,
        "半途打断时胶囊不应跳变：mid_x={mid_x}, after={after_interrupt_x}"
    );

    // 推进 320ms 直到落定。
    for _ in 0..20 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    let (settled_x, settled_w) = app.filter_pill_paint.pill;
    assert!(
        (settled_x - slots[1].0).abs() < 1e-3 && (settled_w - slots[1].1).abs() < 1e-3,
        "打断后应准确落定在「未读」，实际=({settled_x}, {settled_w}), 目标={:?}",
        slots[1]
    );
    // 移走鼠标避免悬停态干扰，再等悬停淡出后确认回到 0 CPU 空闲。
    ctx.input.pointer = None;
    for _ in 0..15 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    let settled_idle = step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    assert!(!settled_idle.repaint, "动画结束后应停止重绘");

    // 3. 快速连续切换 5 次，最终应落在最后一次点击的选项上且无状态错乱。
    for label in ["星标", "全部", "有附件", "未读", "星标"] {
        click_filter_button(&mut ctx, &mut target, &mut app, &mut now, label);
    }
    assert_eq!(app.list_filter, ListFilter::Flagged);
    for _ in 0..25 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    let (final_x, final_w) = app.filter_pill_paint.pill;
    assert!(
        (final_x - slots[2].0).abs() < 1e-3 && (final_w - slots[2].1).abs() < 1e-3,
        "快速连点 5 次后应准确落定在「星标」，实际=({final_x}, {final_w}), 目标={:?}",
        slots[2]
    );
}

#[test]
fn filter_bar_reduced_motion_and_accessibility_clean() {
    let mut app = MailApp::new(None, false, true);
    app.reduced_motion = false;
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).expect("创建离屏画布失败");
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    let mut now = Instant::now();

    for _ in 0..5 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }

    // 上层裁剪文本走 custom_area，不能向无障碍树泄露重复的筛选项文本节点。
    let tree = ctx.accessibility();
    for filter in LIST_FILTERS {
        let matches: Vec<_> = tree
            .nodes
            .iter()
            .map(|(_, n)| n)
            .filter(|n| n.label() == Some(filter.label()) || n.value() == Some(filter.label()))
            .collect();
        assert_eq!(
            matches.len(),
            1,
            "筛选项「{}」在无障碍树中只能出现 1 次（按钮本身），实际：{}",
            filter.label(),
            matches.len()
        );
        assert_eq!(matches[0].role(), Role::Button);
    }

    // 切换到减弱动效：点击「有附件」应立即切换状态，保留柔和色彩过渡但不再驱动滑动胶囊。
    app.reduced_motion = true;
    for _ in 0..20 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    let prev_paint = app.filter_pill_paint;
    click_filter_button(&mut ctx, &mut target, &mut app, &mut now, "有附件");
    assert_eq!(app.list_filter, ListFilter::HasAttachments);
    let during_fade = step_frame(&mut ctx, &mut target, &mut app, &mut now, 32);
    assert!(
        during_fade.repaint,
        "减弱动效下应保留 160ms 柔和色彩/淡入过渡"
    );
    assert_eq!(
        app.filter_pill_paint.pill, prev_paint.pill,
        "减弱动效下不应绘制水平滑动胶囊"
    );
    ctx.input.pointer = None;
    for _ in 0..20 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    let done = step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    assert!(!done.repaint, "减弱动效色彩过渡结束后应停止重绘");
}

#[test]
fn structured_search_chips_popover_and_removal_work_end_to_end() {
    let mut app = MailApp::new(None, false, true);
    app.query = "from:云购商城 filename:pdf has:attachment is:unread".into();
    app.reload_list();
    assert_eq!(app.list.len(), 1, "组合条件应精准命中云购商城订单邮件");
    let order_id = app.list[0].id;
    assert_eq!(
        app.search_snippets.get(&order_id).map(String::as_str),
        Some("附件：电子发票-202612120042.pdf")
    );

    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).expect("创建离屏画布失败");
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    let mut now = Instant::now();
    for _ in 0..5 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }

    // 点击高级筛选按钮：打开 Popover 并自动把当前 query 同步到表单。
    assert!(app.search_filter_btn_rect.w > 0.0);
    click_filter_button(&mut ctx, &mut target, &mut app, &mut now, "高级筛选");
    for _ in 0..5 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    assert!(app.search_filter_popover_open, "点击后应展开高级筛选浮层");
    assert_eq!(app.search_filter_form.from, "云购商城");
    assert_eq!(app.search_filter_form.filename, "pdf");
    assert!(app.search_filter_form.has_attachment);
    assert!(app.search_filter_form.unread_only);

    // 在表单里取消「仅未读」并添加排除词，点击「应用」写回搜索框。
    app.search_filter_form.unread_only = false;
    app.search_filter_form.exclude = "促销".into();
    click_filter_button(&mut ctx, &mut target, &mut app, &mut now, "应用");
    for _ in 0..10 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    assert!(app.query.contains("from:云购商城"));
    assert!(app.query.contains("filename:pdf"));
    assert!(app.query.contains("has:attachment"));
    assert!(app.query.contains("-促销"));
    assert!(!app.query.contains("is:unread"));
    assert_eq!(app.list.len(), 1);

    // 点击「移除 有附件」胶囊按钮，应精准删除 has:attachment 并保留其余条件。
    click_filter_button(&mut ctx, &mut target, &mut app, &mut now, "移除 有附件");
    step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    assert!(!app.query.contains("has:attachment"));
    assert!(app.query.contains("from:云购商城"));
    assert!(app.query.contains("filename:pdf"));
    assert_eq!(app.list.len(), 1);
}

#[test]
fn downscale_thumbnail_shrinks_large_image_preserving_aspect_ratio() {
    let big = Bitmap::from_rgba(512, 256, vec![200u8; 512 * 256 * 4]).unwrap();
    let scaled = downscale_thumbnail(big, MAX_THUMB_SIDE);
    assert_eq!(scaled.size(), (128, 64));
    assert_eq!(scaled.rgba().len(), 128 * 64 * 4);

    let small = Bitmap::from_rgba(64, 48, vec![120u8; 64 * 48 * 4]).unwrap();
    let kept = downscale_thumbnail(small, MAX_THUMB_SIDE);
    assert_eq!(kept.size(), (64, 48));
}

#[test]
fn list_view_cache_invalidates_only_on_revision_or_filter_change() {
    let mut app = MailApp::new(None, false, true);
    app.ensure_list_entries_cache();
    let rev1 = app.list_entries_cache.list_revision;
    let total_visible = app.list_entries_cache.visible_count;
    assert_eq!(total_visible, app.list.len());
    assert_eq!(app.list_entries_cache.date_labels.len(), app.list.len());

    // 切换未读筛选后缓存自动更新。
    app.list_filter = ListFilter::Unread;
    app.ensure_list_entries_cache();
    assert_eq!(app.list_entries_cache.filter, ListFilter::Unread);
    assert!(app.list_entries_cache.visible_count < total_visible);

    // 标已读内存原地更新会递增 list_revision 并触发缓存失效。
    let unseen = app.list.iter().find(|m| !m.flags.seen).unwrap().clone();
    let prev_unread = app.list_entries_cache.unread_count;
    app.apply_seen_in_memory(unseen.id, unseen.folder_id, true);
    assert_ne!(app.list_revision, rev1);
    app.ensure_list_entries_cache();
    assert_eq!(app.list_entries_cache.unread_count, prev_unread - 1);
}

#[test]
fn local_pagination_and_toast_queue_preserve_all_items() {
    let mut app = MailApp::new(None, false, true);
    let full_count = app.list.len();
    assert!(full_count >= 4, "演示收件箱应至少包含 4 封邮件");

    app.list_page_limit = 2;
    app.reload_list();
    assert_eq!(app.list.len(), 2);
    assert!(app.list_has_more_local, "还有更多本地邮件时应显示展开入口");

    app.list_page_limit = 100;
    app.reload_list();
    assert_eq!(app.list.len(), full_count);
    assert!(!app.list_has_more_local);

    app.push_main_toast("同步失败 A", false);
    app.push_main_toast("同步成功 B", true);
    assert_eq!(app.pending_main_toasts.len(), 2);
    assert_eq!(
        app.pending_main_toasts.pop_front(),
        Some(("同步失败 A".into(), false))
    );
    assert_eq!(
        app.pending_main_toasts.pop_front(),
        Some(("同步成功 B".into(), true))
    );
}

#[test]
fn stale_local_search_generation_response_is_discarded() {
    let mut app = MailApp::new(None, false, true);
    let (req_tx, _req_rx) = mpsc::channel::<LocalSearchRequest>();
    let (res_tx, res_rx) = mpsc::channel::<LocalSearchResponse>();
    app.local_search_worker = Some(LocalSearchWorker {
        tx: req_tx,
        rx: res_rx,
    });
    app.query = "进度同步".into();
    app.search_generation = 5;
    app.searching_local = true;
    let orig_len = app.list.len();

    // 发送旧代际（gen=4）空结果，必须被丢弃，不能清掉当前列表，也不能提前关闭 searching_local。
    let test_scope = app.folder.map_or(SearchScope::All, SearchScope::Folder);
    res_tx
        .send(LocalSearchResponse {
            generation: 4,
            scope: test_scope,
            query: "旧查询".into(),
            hits: Vec::new(),
        })
        .unwrap();
    app.drain_local_search_results();
    assert!(app.searching_local);
    assert_eq!(app.list.len(), orig_len);

    // 发送最新代际（gen=5）结果，正确应用。
    let first = app.list[0].clone();
    res_tx
        .send(LocalSearchResponse {
            generation: 5,
            scope: test_scope,
            query: "进度同步".into(),
            hits: vec![SearchHit {
                message: first.clone(),
                snippet: None,
            }],
        })
        .unwrap();
    app.drain_local_search_results();
    assert!(!app.searching_local);
    assert_eq!(app.list.len(), 1);
    assert_eq!(app.list[0].id, first.id);
}

#[test]
fn sync_error_and_auth_failed_states_render_actionable_banners_and_empty_states() {
    let mut app = MailApp::new(None, false, true);
    app.demo_mode = false;
    let acc_id = app.accounts[0].id;
    assert!(app.open_account_inbox(acc_id));
    assert!(app.folder.is_some());

    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).expect("创建离屏画布失败");
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());

    // 1. 列表非空 + 同步错误：顶部出现错误提示条。
    app.account_states.insert(
        acc_id,
        AccountSyncState::Error("无法连接 imap.example.com:993：网络不可达".into()),
    );
    ctx.frame(&mut target, &mut app);

    // 2. 列表非空 + 认证失败：顶部出现重新授权提示条。
    app.account_states.insert(
        acc_id,
        AccountSyncState::AuthFailed("授权码已失效，请重新登录".into()),
    );
    ctx.frame(&mut target, &mut app);

    // 3. 列表为空 + 认证失败 / 离线错误：展示对应可操作空态而非「这个文件夹是空的」。
    app.list.clear();
    app.mark_list_dirty();
    ctx.frame(&mut target, &mut app);
    app.account_states.insert(
        acc_id,
        AccountSyncState::Error("离线：服务器连接超时".into()),
    );
    ctx.frame(&mut target, &mut app);
}

#[test]
fn threaded_list_entries_group_by_subject_and_references_and_show_counts() {
    use mail_core::model::Flags;
    assert_eq!(
        normalize_thread_subject("Re: 回复：Fwd: 方案评审"),
        "方案评审"
    );

    let now = chrono::Utc::now().timestamp();
    let make = |id: i64, subj: &str, mid: &str, irt: Option<&str>, date: i64| MessageSummary {
        id,
        account_id: 1,
        folder_id: 1,
        uid: id as u32,
        message_id: Some(mid.into()),
        subject: subj.into(),
        from: None,
        reply_to: vec![],
        to: vec![],
        cc: vec![],
        date,
        preview: String::new(),
        flags: Flags::default(),
        has_attachments: false,
        size: 0,
        in_reply_to: irt.map(str::to_owned),
        references: None,
        sender_auth_aligned: true,
        sender_auth_failed: false,
    };
    let list = vec![
        make(3, "回复：方案评审", "m3@ex", Some("m2@ex"), now - 60),
        make(2, "Re: 方案评审", "m2@ex", Some("m1@ex"), now - 300),
        make(4, "独立通知", "m4@ex", None, now - 500),
        make(1, "方案评审", "m1@ex", None, now - 900),
    ];
    let (entries, counts) = build_list_entries_threaded(&list, ListFilter::All);
    let msg_indices: Vec<usize> = entries
        .iter()
        .filter_map(|e| match *e {
            ListRowItem::Message(i) => Some(i),
            ListRowItem::Group(_) => None,
        })
        .collect();
    assert_eq!(msg_indices, vec![0, 2], "同会话 3 封应折叠为最新代表 m3");
    assert_eq!(counts.get(&3), Some(&3));
    assert!(!counts.contains_key(&4));
}

#[test]
fn multi_selection_batch_actions_and_thread_view_render_cleanly() {
    let mut app = MailApp::new(None, false, true);
    let ids = app.visible_message_ids();
    assert!(ids.len() >= 3);

    // 1. 多选与 Shift 范围连选。
    app.selection_anchor = Some(ids[0]);
    app.select_range_to(ids[2]);
    assert!(app.selection_mode);
    assert_eq!(app.selected_ids.len(), 3);

    // 2. 开启会话视图与多选批量条后离屏渲染无异常。
    app.settings.thread_view = true;
    app.select_message(ids[0]);
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).expect("创建离屏画布失败");
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    ctx.frame(&mut target, &mut app);

    // 3. 退出多选后状态清空。
    app.clear_multi_selection();
    assert!(!app.selection_mode);
    assert!(app.selected_ids.is_empty());

    // 4. 自定义文件夹创建 / 重命名 / 删除在本地库同步刷新。
    let acc_id = app.accounts[0].id;
    let created = app
        .store
        .create_folder(acc_id, "自定义测试夹", Some('/'), FolderRole::Other)
        .unwrap();
    app.refresh_folders_and_unread();
    assert!(app.folders.iter().any(|f| f.id == created.id));
    app.store.rename_folder(created.id, "自定义改名夹").unwrap();
    app.refresh_folders_and_unread();
    assert_eq!(app.folder_by_id(created.id).unwrap().path, "自定义改名夹");
    app.store.delete_folder(created.id).unwrap();
    app.refresh_folders_and_unread();
    assert!(app.folder_by_id(created.id).is_none());
}

#[test]
fn reply_and_forward_preserve_sanitized_html_and_allow_plain_fallback() {
    use mail_core::model::{Address, Flags};
    let msg = MessageSummary {
        id: 88,
        account_id: 1,
        folder_id: 1,
        uid: 88,
        message_id: Some("orig88@ex.com".into()),
        subject: "季度汇报".into(),
        from: Some(Address::new("王芳", "wang@ex.com")),
        reply_to: vec![],
        to: vec![Address::new("我", "me@ex.com")],
        cc: vec![],
        date: 1_765_700_000,
        preview: "表格正文".into(),
        flags: Flags::default(),
        has_attachments: false,
        size: 256,
        in_reply_to: None,
        references: None,
        sender_auth_aligned: true,
        sender_auth_failed: false,
    };
    let raw_html = r#"<div><table><tr><td>Q4 营收</td></tr></table><script>evil()</script></div>"#;
    let mut reply = reply_draft(
        &msg,
        "Q4 营收",
        Some(raw_html),
        "me@ex.com",
        "-- 我",
        false,
        vec![],
    );
    assert!(reply.preserve_html_quote);
    assert!(
        reply
            .quoted_html
            .as_deref()
            .is_some_and(|h| h.contains("<table>") && !h.contains("<script"))
    );
    let saved = reply.to_saved_draft(1);
    assert!(saved.body_html.is_some());
    let restored = ComposeState::from_saved_draft(saved.clone());
    assert!(restored.preserve_html_quote);
    assert_eq!(restored.quoted_html, reply.quoted_html);
    assert!(
        restored.quote_header.contains("王芳"),
        "草稿重新打开后引用抬头还在"
    );
    assert_eq!(restored.quote_header, reply.quote_header);
    assert_eq!(restored.quoted_plain, reply.quoted_plain);

    // 旧版本存的草稿只有引用 HTML：照旧恢复引用，抬头与纯文本引用为空
    let legacy = ComposeState::from_saved_draft(mail_core::model::SavedDraft {
        body_html: reply.quoted_html.clone(),
        ..saved
    });
    assert!(legacy.preserve_html_quote);
    assert_eq!(legacy.quoted_html, reply.quoted_html);
    assert!(legacy.quote_header.is_empty() && legacy.quoted_plain.is_empty());

    reply.preserve_html_quote = false;
    assert!(reply.to_saved_draft(1).body_html.is_none());

    let fwd = forward_draft(&msg, "Q4 营收", Some(raw_html), "", vec![], vec![]);
    assert!(fwd.preserve_html_quote);
    assert!(fwd.quote_header.contains("转发的邮件"));
}

/// 回复 / 转发保留原排版时，引用用到的原邮件内嵌图片放进附件（与粘贴的截图一样是内嵌图片）；
/// 本地没有数据的图片从引用里去掉；预填完草稿仍是「未改动」。
#[test]
fn reply_and_forward_bring_quoted_inline_images_along() {
    use mail_core::model::{Address, Flags};
    let msg = MessageSummary {
        id: 89,
        account_id: 1,
        folder_id: 1,
        uid: 89,
        message_id: Some("orig89@ex.com".into()),
        subject: "新版 Logo".into(),
        from: Some(Address::new("王芳", "wang@ex.com")),
        reply_to: vec![],
        to: vec![Address::new("我", "me@ex.com")],
        cc: vec![],
        date: 1_765_700_000,
        preview: String::new(),
        flags: Flags::default(),
        has_attachments: true,
        size: 256,
        in_reply_to: None,
        references: None,
        sender_auth_aligned: true,
        sender_auth_failed: false,
    };
    let html = r#"<p>新版 Logo：<img src="cid:logo@ex.com" alt="Logo"></p><p><img src="cid:gone@ex.com"></p>"#;
    let inline = || {
        vec![
            OutgoingAttachment {
                filename: "logo.png".into(),
                mime_type: "image/png".into(),
                data: vec![1, 2, 3],
                content_id: Some("<logo@ex.com>".into()),
            },
            OutgoingAttachment {
                filename: "unused.png".into(),
                mime_type: "image/png".into(),
                data: vec![4],
                content_id: Some("unused@ex.com".into()),
            },
        ]
    };

    let reply = reply_draft(
        &msg,
        "新版 Logo",
        Some(html),
        "me@ex.com",
        "",
        false,
        inline(),
    );
    let quoted = reply.quoted_html.as_deref().unwrap();
    assert!(quoted.contains("cid:logo@ex.com"));
    assert!(
        !quoted.contains("cid:gone@ex.com"),
        "本地没有数据的图片不留在引用里"
    );
    assert_eq!(reply.attachments.len(), 1, "只带引用用到的那张");
    assert_eq!(reply.attachments[0].filename, "logo.png");
    assert_eq!(
        reply.attachments[0].content_id.as_deref(),
        Some("<logo@ex.com>")
    );
    assert!(!reply.is_dirty(), "预填的内嵌图片不算用户改动");

    // 转发：普通附件在前，引用的内嵌图片接在后面
    let pdf = OutgoingAttachment {
        filename: "报价单.pdf".into(),
        mime_type: "application/pdf".into(),
        data: vec![9],
        content_id: None,
    };
    let fwd = forward_draft(&msg, "新版 Logo", Some(html), "", vec![pdf], inline());
    let names: Vec<&str> = fwd
        .attachments
        .iter()
        .map(|a| a.filename.as_str())
        .collect();
    assert_eq!(names, ["报价单.pdf", "logo.png"]);
    assert!(!fwd.is_dirty());

    // 没有 HTML（纯文本引用）时不带任何内嵌图片
    let plain = reply_draft(&msg, "新版 Logo", None, "me@ex.com", "", false, inline());
    assert!(plain.attachments.is_empty());
}

#[test]
fn reader_find_in_body_highlights_steps_and_clears_selection() {
    let mut app = MailApp::new(None, false, true);
    let msg_id = app.list[0].id;
    app.select_message(msg_id);

    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).expect("创建离屏画布失败");
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    for _ in 0..3 {
        ctx.frame(&mut target, &mut app);
    }
    let sample_text = app.body.as_ref().expect("正文应已加载").plain_text();
    let needle: String = sample_text
        .split_whitespace()
        .find(|w| w.chars().count() >= 2)
        .unwrap_or("的")
        .chars()
        .take(2)
        .collect();

    app.body_find_open = true;
    app.body_find_query = needle.clone();
    app.refresh_body_find_matches();
    assert!(
        !app.body_find_matches.is_empty(),
        "正文内查找应至少命中 1 处（needle={needle}）"
    );
    assert!(app.body.as_ref().unwrap().has_selection());
    assert!(app.body_find_scroll_target.is_some());
    ctx.frame(&mut target, &mut app);

    if app.body_find_matches.len() > 1 {
        app.step_body_find(1);
        assert_eq!(app.body_find_index, 1);
        app.step_body_find(-1);
        assert_eq!(app.body_find_index, 0);
    }

    // 切到纯文本视图同样可渲染查找高亮。
    app.prefer_plain_text = true;
    app.refresh_body_find_matches();
    assert!(app.body_find_plain_count >= 1);
    ctx.frame(&mut target, &mut app);

    app.close_body_find();
    assert!(!app.body_find_open);
    assert!(!app.body.as_ref().unwrap().has_selection());
}

#[test]
fn reader_html_drag_selects_text_on_geek_weekly() {
    let mut app = MailApp::new(None, false, true);
    let newsletter_id = app
        .list
        .iter()
        .find(|m| m.subject.contains("极客周刊"))
        .expect("演示数据应含极客周刊")
        .id;
    app.select_message(newsletter_id);

    let mut target = cpui::Offscreen::new(1384.0, 861.0, 1.0).expect("创建离屏画布失败");
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    for _ in 0..3 {
        ctx.frame(&mut target, &mut app);
    }
    let body_rect = app.body_rect.expect("正文区域矩形应已就绪");
    // 先查到正文「CPUI」匹配项的相对 Y 坐标，确保拖拽落在真实文本行上。
    let matches = app.body.as_ref().unwrap().find_matches("CPUI");
    assert!(!matches.is_empty(), "极客周刊应包含 CPUI 字样");
    let target_y = body_rect.y + matches[0].y + 8.0;
    let start_x = body_rect.x + 120.0;
    let end_x = body_rect.x + 480.0;

    // 1. 悬停并按下鼠标左键
    ctx.input.pointer = Some((start_x, target_y));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);

    // 2. 拖动至终点
    ctx.input.pressed = false;
    ctx.input.pointer = Some((end_x, target_y + 12.0));
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);

    // 3. 松开鼠标左键
    ctx.input.down = false;
    ctx.input.released = true;
    ctx.frame(&mut target, &mut app);

    let selected = app
        .body
        .as_ref()
        .and_then(BodyView::selected_text)
        .unwrap_or_default();
    assert!(
        app.body.as_ref().unwrap().has_selection() && !selected.trim().is_empty(),
        "鼠标拖拽极客周刊 HTML 正文后应选中非空文字（body_rect={body_rect:?}, match={:?}, selected={selected:?}）",
        matches[0]
    );

    // 验证快速划词：按下后在松手同一帧才到达终点（down=false, released=true）也应选中文字而不被误清空。
    app.body.as_mut().unwrap().clear_selection();
    ctx.input.released = false;
    ctx.input.pointer = Some((start_x, target_y));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);

    ctx.input.pressed = false;
    ctx.input.down = false;
    ctx.input.released = true;
    ctx.input.pointer = Some((end_x, target_y));
    ctx.frame(&mut target, &mut app);
    assert!(
        app.body.as_ref().unwrap().has_selection(),
        "快速划词在松手同帧完成位移时也应保留文本选区"
    );
}

#[test]
fn demo_seed_emails_have_zero_otp_false_positives() {
    let app = MailApp::new(None, false, true);
    for folder in &app.folders {
        let messages = app.store.list_messages(folder.id, "").unwrap();
        for msg in &messages {
            let detected = app.detect_otp_for_message(msg);
            assert_eq!(
                detected, None,
                "演示邮箱中的普通邮件不应被误判为验证码：subject={:?}",
                msg.subject
            );
        }
    }
}

#[test]
fn custom_notification_popup_receives_otp_and_normal_incoming_and_respects_toggle() {
    let mut app = MailApp::new(None, false, true);
    assert!(app.settings.custom_notifications);

    // 1. 第 1 封模拟来信：英文带空格数字验证码（Link 041 305 -> 041305）
    assert!(app.fetch_now().is_some());
    assert_eq!(app.notify_popup.cards().len(), 1);
    assert_eq!(
        app.notify_popup.cards()[0]
            .otp
            .as_ref()
            .map(|o| o.code.as_str()),
        Some("041305")
    );
    let link_id = app.notify_popup.cards()[0].message_id.unwrap();

    // 2. 第 2 封模拟来信：英文仅正文混合验证码（GitHub K7M9P2）
    assert!(app.fetch_now().is_some());
    assert_eq!(app.notify_popup.cards().len(), 2);
    assert_eq!(
        app.notify_popup.cards()[1]
            .otp
            .as_ref()
            .map(|o| o.code.as_str()),
        Some("K7M9P2")
    );

    // 3. 第 3 封模拟来信：普通邮件（无验证码）
    assert!(app.fetch_now().is_some());
    assert_eq!(app.notify_popup.cards().len(), 3);
    assert_eq!(app.notify_popup.cards()[2].otp, None);

    // 4. 在阅读区打开验证码邮件，应缓存出验证码并能无报错渲染阅读区横条。
    app.select_message(link_id);
    app.ensure_opened_cache(link_id);
    assert_eq!(
        app.opened_cache
            .as_ref()
            .and_then(|c| c.detected_otp.as_ref())
            .map(|o| o.code.as_str()),
        Some("041305")
    );
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    for _ in 0..3 {
        ctx.frame(&mut target, &mut app);
    }

    // 5. 关闭自定义系统通知后，新邮件不应再推入自定义弹窗。
    app.notify_popup.clear();
    app.settings.custom_notifications = false;
    assert!(app.fetch_now().is_some());
    assert!(app.notify_popup.is_empty());

    // 6. 静默标为已读应同步更新数据库、内存列表与未读计数。
    app.settings.custom_notifications = true;
    assert!(app.fetch_now().is_some());
    let new_id = app.notify_popup.cards()[0].message_id.unwrap();
    assert!(!app.message_by_id(new_id).unwrap().flags.seen);
    app.mark_message_seen_silent(new_id);
    assert!(app.message_by_id(new_id).unwrap().flags.seen);
    assert!(!app.notify_popup.cards()[0].unread);
}

#[test]
fn incoming_mail_is_not_notified_while_another_app_is_fullscreen() {
    let mut app = MailApp::new(None, false, true);
    assert!(app.settings.custom_notifications);
    let unread_before = app.inbox_unread;

    // 前台有应用全屏：新邮件照常入库、计入未读，但不推入自定义弹窗。
    app.fullscreen_probe = || true;
    assert!(app.fetch_now().is_some());
    assert!(app.notify_popup.is_empty());
    assert_eq!(app.inbox_unread, unread_before + 1);

    // 退出全屏后，下一封新邮件恢复提醒。
    app.fullscreen_probe = || false;
    assert!(app.fetch_now().is_some());
    assert_eq!(app.notify_popup.cards().len(), 1);
}

#[test]
fn add_account_wizard_ignores_mask_click_and_blocks_main_shortcuts() {
    struct OpenWizardOnce {
        app: MailApp,
        open_once: bool,
        settings_open: bool,
    }
    impl App for OpenWizardOnce {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if self.open_once {
                self.open_once = false;
                self.app.wizard.open(ui);
            }
            self.app.main_window(ui);
            self.settings_open = ui.is_dialog_open(crate::settings::DIALOG_KEY);
        }
        fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
            self.app.paint(tag, frame, rect);
        }
    }

    let mut app = MailApp::new(None, false, true);
    let initial_selected = app.list.first().map(|m| m.id);
    if let Some(id) = initial_selected {
        app.select_message(id);
    }

    let mut harness = OpenWizardOnce {
        app,
        open_once: true,
        settings_open: false,
    };
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());

    ctx.frame(&mut target, &mut harness);
    ctx.frame(&mut target, &mut harness);
    assert!(harness.app.wizard.is_open(), "添加邮箱向导应处于打开状态");

    // 点击窗口左上角遮罩：向导必须保持打开。
    ctx.input.pointer = Some((20.0, 20.0));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut harness);
    ctx.input.pressed = false;
    ctx.input.down = false;
    ctx.input.released = true;
    ctx.frame(&mut target, &mut harness);
    ctx.input.released = false;
    ctx.frame(&mut target, &mut harness);
    assert!(
        harness.app.wizard.is_open(),
        "点击添加邮箱弹窗的遮罩（mask）不应关闭弹窗"
    );

    // 打开期间按下主窗口快捷键（如 Ctrl+, 打开设置、↓ 切换列表选中）不得触发底层操作。
    ctx.input.shortcuts.push(cpui::Shortcut::command(','));
    ctx.input.keys.push(Key::Down);
    ctx.frame(&mut target, &mut harness);
    assert!(
        !harness.settings_open,
        "向导弹窗打开期间按下设置快捷键不应打开设置弹窗"
    );
    assert_eq!(
        harness.app.selected, initial_selected,
        "向导弹窗打开期间按方向键不应切换底层邮件列表选中项"
    );

    // 按 Esc 关闭向导。
    ctx.input.keys.push(Key::Escape);
    ctx.frame(&mut target, &mut harness);
    assert!(!harness.app.wizard.is_open(), "按 Esc 应正常关闭向导弹窗");
}

#[test]
fn partition_accounts_by_group_handles_grouped_ungrouped_and_orphans() {
    use mail_core::model::{AccountGroup, AccountSource, AuthMethod, Security, ServerConfig};

    let make_acc = |id: AccountId, group_id: Option<AccountGroupId>| Account {
        id,
        display_name: format!("用户{id}"),
        email: format!("u{id}@example.com"),
        login: format!("u{id}@example.com"),
        imap: ServerConfig {
            host: "imap.example.com".into(),
            port: 993,
            security: Security::Tls,
        },
        smtp: ServerConfig {
            host: "smtp.example.com".into(),
            port: 465,
            security: Security::Tls,
        },
        auth: AuthMethod::Password,
        signature: String::new(),
        note: String::new(),
        group_id,
        sort_order: 0,
        source: AccountSource::Direct,
    };

    let groups = vec![
        AccountGroup {
            id: 10,
            name: "工作".into(),
            sort_order: 0,
            collapsed: false,
        },
        AccountGroup {
            id: 20,
            name: "个人".into(),
            sort_order: 1,
            collapsed: true,
        },
    ];
    let accounts = vec![
        make_acc(1, Some(20)),
        make_acc(2, None),
        make_acc(3, Some(10)),
        make_acc(4, Some(999)), // 指向不存在的分组 → 兜底归入未分组
        make_acc(5, Some(10)),
    ];

    let (grouped, ungrouped) = partition_accounts_by_group(&accounts, &groups);
    assert_eq!(grouped.len(), 2);
    assert_eq!(grouped[0], vec![2, 4]);
    assert_eq!(grouped[1], vec![0]);
    assert_eq!(ungrouped, vec![1, 3]);
}

#[test]
fn clicking_account_header_opens_inbox_and_expands_collapsed_account() {
    struct MainHarness {
        app: MailApp,
    }
    impl App for MainHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.app.main_window(ui);
        }
        fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
            self.app.paint(tag, frame, rect);
        }
    }

    let mut app = MailApp::new(None, false, true);
    let qq_id = app.accounts[0].id;
    let gmail_id = app.accounts[1].id;
    let gmail_inbox = app
        .folders_of(gmail_id)
        .into_iter()
        .find(|f| f.role == FolderRole::Inbox)
        .expect("Gmail 应有收件箱")
        .id;

    // 从 QQ 的自定义文件夹出发，并把 Gmail 账户折叠。
    let qq_custom = app
        .folders_of(qq_id)
        .into_iter()
        .find(|f| f.role == FolderRole::Other && f.selectable)
        .expect("QQ 应有自定义文件夹")
        .id;
    app.select_folder(qq_custom);
    app.collapsed_accounts.insert(gmail_id);

    let mut harness = MainHarness { app };
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());

    // 首帧渲染拿到 Gmail 账户标题按钮的实际屏幕矩形。
    ctx.frame(&mut target, &mut harness);
    let gmail_rect = *harness
        .app
        .sidebar_account_rects
        .get(&gmail_id)
        .expect("应记录 Gmail 账户标题区矩形");
    assert!(
        gmail_rect.w > 20.0 && gmail_rect.h > 10.0,
        "账户标题区矩形应有效：{gmail_rect:?}"
    );

    // 模拟鼠标左键单击 Gmail 账户行：侧栏与邮件列表一起切到 Gmail。
    let center = (
        gmail_rect.x + gmail_rect.w * 0.5,
        gmail_rect.y + gmail_rect.h * 0.5,
    );
    let click_once =
        |ctx: &mut cpui::Context, target: &mut cpui::Offscreen, harness: &mut MainHarness| {
            ctx.input.pointer = Some(center);
            ctx.input.pressed = true;
            ctx.input.down = true;
            ctx.frame(target, harness);
            ctx.input.pressed = false;
            ctx.input.down = false;
            ctx.input.released = true;
            ctx.frame(target, harness);
            ctx.input.released = false;
            ctx.frame(target, harness);
        };
    click_once(&mut ctx, &mut target, &mut harness);

    assert_eq!(
        harness.app.sidebar_account,
        Some(gmail_id),
        "单击 Accounts 中的账户应切换当前邮箱"
    );
    assert_eq!(
        harness.app.folder,
        Some(gmail_inbox),
        "从自定义文件夹切换账户时应打开新账户的收件箱"
    );
    assert!(
        harness.app.list.iter().all(|m| m.account_id == gmail_id),
        "切换账户后列表不应残留其他账户的邮件"
    );
    assert!(
        !harness.app.collapsed_accounts.contains(&gmail_id),
        "单击账户后应自动展开该账户的文件夹列表"
    );

    // 在 Gmail「已发送」里双击账户行：首击已是当前账户不动，第二击直达收件箱。
    let gmail_sent = harness
        .app
        .folders_of(gmail_id)
        .into_iter()
        .find(|f| f.role == FolderRole::Sent)
        .expect("Gmail 应有已发送")
        .id;
    harness.app.select_folder(gmail_sent);
    click_once(&mut ctx, &mut target, &mut harness);
    assert_eq!(
        harness.app.folder,
        Some(gmail_inbox),
        "双击账户标题行应立即打开对应邮箱的收件箱"
    );
}

#[test]
fn account_group_dialogs_and_header_collapse_toggle_work_end_to_end() {
    struct GroupHarness {
        app: MailApp,
        open_create_for: Option<Option<(AccountId, String)>>,
        open_rename: Option<mail_core::model::AccountGroup>,
    }
    impl App for GroupHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(assign) = self.open_create_for.take() {
                self.app.open_create_group_dialog(ui, assign);
            }
            if let Some(group) = self.open_rename.take() {
                self.app.open_rename_group_dialog(ui, &group);
            }
            self.app.main_window(ui);
        }
        fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
            self.app.paint(tag, frame, rect);
        }
    }

    let app = MailApp::new(None, false, true);
    let qq = app.accounts[0].clone();
    let gmail = app.accounts[1].clone();

    let mut harness = GroupHarness {
        app,
        open_create_for: Some(Some((qq.id, qq.title_label()))),
        open_rename: None,
    };
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());

    // 1. 打开「新建分组并移入」弹窗，输入「常用工作」并回车提交。
    ctx.frame(&mut target, &mut harness);
    ctx.frame(&mut target, &mut harness);
    assert!(harness.app.pending_create_group.is_some());
    ctx.input.text = "  常用工作  ".into();
    ctx.frame(&mut target, &mut harness);
    ctx.input.keys.push(Key::Enter);
    ctx.frame(&mut target, &mut harness);

    assert!(harness.app.pending_create_group.is_none());
    assert_eq!(harness.app.account_groups.len(), 1);
    let group = harness.app.account_groups[0].clone();
    assert_eq!(group.name, "常用工作");
    assert_eq!(
        harness
            .app
            .accounts
            .iter()
            .find(|a| a.id == qq.id)
            .unwrap()
            .group_id,
        Some(group.id),
        "QQ 账户应自动归入新创建的分组"
    );
    assert_eq!(
        harness
            .app
            .accounts
            .iter()
            .find(|a| a.id == gmail.id)
            .unwrap()
            .group_id,
        None,
        "未指定的 Gmail 账户应留在未分组"
    );

    // 2. 点击侧栏分组标题行，应折叠分组并持久化到 SQLite；再点一次展开。
    ctx.frame(&mut target, &mut harness);
    let group_rect = *harness
        .app
        .sidebar_group_rects
        .get(&group.id)
        .expect("应记录分组标题按钮矩形");
    assert!(group_rect.w > 20.0 && group_rect.h > 10.0);
    let click_group =
        |ctx: &mut cpui::Context, target: &mut cpui::Offscreen, harness: &mut GroupHarness| {
            let center = (
                group_rect.x + group_rect.w * 0.5,
                group_rect.y + group_rect.h * 0.5,
            );
            ctx.input.pointer = Some(center);
            ctx.input.pressed = true;
            ctx.input.down = true;
            ctx.frame(target, harness);
            ctx.input.pressed = false;
            ctx.input.down = false;
            ctx.input.released = true;
            ctx.frame(target, harness);
            ctx.input.released = false;
            ctx.frame(target, harness);
        };
    click_group(&mut ctx, &mut target, &mut harness);
    assert!(
        harness.app.account_groups[0].collapsed,
        "点击分组标题应折叠"
    );
    assert!(
        harness.app.store.list_account_groups().unwrap()[0].collapsed,
        "折叠状态应持久化到数据库"
    );

    click_group(&mut ctx, &mut target, &mut harness);
    assert!(
        !harness.app.account_groups[0].collapsed,
        "再次点击分组标题应展开"
    );

    // 3. 重命名分组并确认同步落库。
    harness.open_rename = Some(harness.app.account_groups[0].clone());
    ctx.frame(&mut target, &mut harness);
    ctx.frame(&mut target, &mut harness);
    assert!(harness.app.pending_rename_group.is_some());
    if let Some(state) = &mut harness.app.pending_rename_group {
        state.name = "核心工作".into();
    }
    ctx.input.keys.push(Key::Enter);
    ctx.frame(&mut target, &mut harness);
    assert!(harness.app.pending_rename_group.is_none());
    assert_eq!(harness.app.account_groups[0].name, "核心工作");
    assert_eq!(
        harness.app.store.list_account_groups().unwrap()[0].name,
        "核心工作"
    );
}

#[test]
fn compute_reordered_group_ids_handles_before_after_and_noops() {
    let ids = vec![1, 2, 3];
    assert_eq!(
        compute_reordered_group_ids(&ids, 3, 1, true),
        Some(vec![3, 1, 2])
    );
    assert_eq!(
        compute_reordered_group_ids(&ids, 1, 2, false),
        Some(vec![2, 1, 3])
    );
    assert_eq!(
        compute_reordered_group_ids(&ids, 1, 3, false),
        Some(vec![2, 3, 1])
    );
    // 放回紧邻原位或自身属于无变化，返回 None。
    assert_eq!(compute_reordered_group_ids(&ids, 1, 2, true), None);
    assert_eq!(compute_reordered_group_ids(&ids, 2, 1, false), None);
    assert_eq!(compute_reordered_group_ids(&ids, 2, 2, true), None);
    assert_eq!(compute_reordered_group_ids(&ids, 99, 1, true), None);
}

#[test]
fn dragging_account_to_group_shows_preview_and_moves_account() {
    struct DragHarness {
        app: MailApp,
        saw_active_drag: bool,
    }
    impl App for DragHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.app.main_window(ui);
            if ui.drag_payload::<DraggedAccount>().is_some() {
                self.saw_active_drag = true;
            }
        }
        fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
            self.app.paint(tag, frame, rect);
        }
    }

    let mut app = MailApp::new(None, false, true);
    let work_group = app.store.create_account_group("工作").unwrap();
    let qq_id = app.accounts[0].id;
    let gmail_id = app.accounts[1].id;
    app.store
        .set_account_group(qq_id, Some(work_group.id))
        .unwrap();
    app.refresh_snapshot();

    let mut harness = DragHarness {
        app,
        saw_active_drag: false,
    };
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());

    // 首帧渲染取得未分组 Gmail 账户与「工作」分组标题的实际屏幕坐标。
    ctx.frame(&mut target, &mut harness);
    let gmail_rect = *harness
        .app
        .sidebar_account_rects
        .get(&gmail_id)
        .expect("应记录 Gmail 账户标题矩形");
    let group_rect = *harness
        .app
        .sidebar_group_rects
        .get(&work_group.id)
        .expect("应记录「工作」分组标题矩形");

    let start = (
        gmail_rect.x + gmail_rect.w * 0.5,
        gmail_rect.y + gmail_rect.h * 0.5,
    );
    let mid = (start.0, start.1 - 24.0);
    let dest = (
        group_rect.x + group_rect.w * 0.5,
        group_rect.y + group_rect.h * 0.5,
    );

    // 按下 Gmail 账户并拖动超过阈值，再移动到「工作」分组上悬停并松手。
    ctx.input.pointer = Some(start);
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut harness);

    ctx.input.pressed = false;
    ctx.input.pointer = Some(mid);
    ctx.frame(&mut target, &mut harness);

    ctx.input.pointer = Some(dest);
    ctx.frame(&mut target, &mut harness);
    ctx.frame(&mut target, &mut harness);
    assert!(
        harness.saw_active_drag,
        "拖动账户标题行超过阈值后应激活 DraggedAccount 拖拽态与跟随预览"
    );

    ctx.input.down = false;
    ctx.input.released = true;
    ctx.frame(&mut target, &mut harness);
    ctx.input.released = false;
    ctx.frame(&mut target, &mut harness);

    assert_eq!(
        harness
            .app
            .accounts
            .iter()
            .find(|a| a.id == gmail_id)
            .unwrap()
            .group_id,
        Some(work_group.id),
        "拖拽松手到「工作」分组后，Gmail 账户应归入该分组"
    );
    assert_eq!(
        harness
            .app
            .store
            .account(gmail_id)
            .unwrap()
            .unwrap()
            .group_id,
        Some(work_group.id),
        "拖拽归组结果应持久化到 SQLite"
    );
}

#[test]
fn compute_reordered_account_ids_handles_same_group_cross_group_and_noops() {
    use mail_core::model::{AccountSource, AuthMethod, Security, ServerConfig};

    let make = |id: AccountId, group_id: Option<AccountGroupId>| Account {
        id,
        display_name: format!("u{id}"),
        email: format!("u{id}@example.com"),
        login: format!("u{id}@example.com"),
        imap: ServerConfig {
            host: "imap.example.com".into(),
            port: 993,
            security: Security::Tls,
        },
        smtp: ServerConfig {
            host: "smtp.example.com".into(),
            port: 465,
            security: Security::Tls,
        },
        auth: AuthMethod::Password,
        signature: String::new(),
        note: String::new(),
        group_id,
        sort_order: id,
        source: AccountSource::Direct,
    };

    // 全局顺序 [1(g2), 2(g1), 3(g2), 4(g1), 5(g1)]：g1 组内可见顺序为 [2, 4, 5]。
    let accounts = vec![
        make(1, Some(2)),
        make(2, Some(1)),
        make(3, Some(2)),
        make(4, Some(1)),
        make(5, Some(1)),
    ];

    // 同组内拖动 5 到 2 上方 → 2 之前插入 5。
    assert_eq!(
        compute_reordered_account_ids(&accounts, 5, 2, Some(1), true),
        Some(vec![1, 5, 2, 3, 4])
    );
    // 2 和 4 在组 1 内本就紧邻（即使全局中间隔了组 2 的 3），拖 2 到 4 上方应视作无变化。
    assert_eq!(
        compute_reordered_account_ids(&accounts, 2, 4, Some(1), true),
        None
    );
    assert_eq!(
        compute_reordered_account_ids(&accounts, 4, 2, Some(1), false),
        None
    );
    // 跨组：把组 2 的 1 拖到组 1 的 4 下方，应返回精确插入后的全局顺序。
    assert_eq!(
        compute_reordered_account_ids(&accounts, 1, 4, Some(1), false),
        Some(vec![2, 3, 4, 1, 5])
    );
}

#[test]
fn dragging_account_within_group_reorders_and_persists() {
    struct ReorderHarness {
        app: MailApp,
    }
    impl App for ReorderHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.app.main_window(ui);
        }
        fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
            self.app.paint(tag, frame, rect);
        }
    }

    let mut app = MailApp::new(None, false, true);
    let work_group = app.store.create_account_group("工作").unwrap();
    let qq_id = app.accounts[0].id;
    let gmail_id = app.accounts[1].id;
    app.store
        .set_account_group(qq_id, Some(work_group.id))
        .unwrap();
    app.store
        .set_account_group(gmail_id, Some(work_group.id))
        .unwrap();
    app.refresh_snapshot();
    // 收起两个账户的文件夹树，便于精确拖放到目标账户上半区。
    app.collapsed_accounts.insert(qq_id);
    app.collapsed_accounts.insert(gmail_id);

    let initial_ids: Vec<AccountId> = app.accounts.iter().map(|a| a.id).collect();
    assert_eq!(initial_ids, vec![qq_id, gmail_id]);

    let mut harness = ReorderHarness { app };
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());

    ctx.frame(&mut target, &mut harness);
    let qq_rect = harness.app.sidebar_account_rects[&qq_id];
    let gmail_rect = harness.app.sidebar_account_rects[&gmail_id];

    let start = (
        gmail_rect.x + gmail_rect.w * 0.5,
        gmail_rect.y + gmail_rect.h * 0.5,
    );
    // 落点选在 QQ 账户上半区（before = true）。
    let dest_top = (qq_rect.x + qq_rect.w * 0.5, qq_rect.y + qq_rect.h * 0.2);

    ctx.input.pointer = Some(start);
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut harness);
    ctx.input.pressed = false;

    ctx.input.pointer = Some((start.0, start.1 - 18.0));
    ctx.frame(&mut target, &mut harness);

    ctx.input.pointer = Some(dest_top);
    ctx.frame(&mut target, &mut harness);
    ctx.frame(&mut target, &mut harness);

    ctx.input.down = false;
    ctx.input.released = true;
    ctx.frame(&mut target, &mut harness);
    ctx.input.released = false;
    ctx.frame(&mut target, &mut harness);

    let reordered: Vec<AccountId> = harness.app.accounts.iter().map(|a| a.id).collect();
    assert_eq!(
        reordered,
        vec![gmail_id, qq_id],
        "在分组内把 Gmail 拖到 QQ 上方后应即时交换显示顺序"
    );
    let persisted: Vec<AccountId> = harness
        .app
        .store
        .list_accounts()
        .unwrap()
        .into_iter()
        .map(|a| a.id)
        .collect();
    assert_eq!(
        persisted,
        vec![gmail_id, qq_id],
        "账户排序应持久化到 SQLite"
    );
}

#[test]
fn reopened_main_window_clears_stale_taskbar_badge_after_unread_reaches_zero() {
    struct MultiWindowHarness {
        app: MailApp,
        render_popup: bool,
    }
    impl App for MultiWindowHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if self.render_popup {
                self.app.render_notify_popup(ui);
            } else {
                self.app.main_window(ui);
            }
        }
        fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
            self.app.paint(tag, frame, rect);
        }
    }

    let mut harness = MultiWindowHarness {
        app: MailApp::new(None, false, true),
        render_popup: false,
    };
    let initial_unread = harness.app.inbox_unread;
    assert!(initial_unread > 0, "演示收件箱初始应有未读邮件");

    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx1 = cpui::Context::new(cpui::Theme::light());
    ctx1.set_keymap(keymap());

    // 1. 主窗打开时下发初始未读角标。
    let out1 = ctx1.frame(&mut target, &mut harness);
    assert_eq!(out1.badge, Some(Some(initial_unread.to_string())));

    // 2. 模拟主窗关闭到托盘（原 Context 随窗口销毁），期间后台将全部收件箱未读清零。
    assert!(harness.app.close_requested(Window::MAIN));
    drop(ctx1);
    let inbox_ids: Vec<FolderId> = harness
        .app
        .folders
        .iter()
        .filter(|f| f.role == FolderRole::Inbox)
        .map(|f| f.id)
        .collect();
    for fid in &inbox_ids {
        harness.app.store.mark_folder_all_seen(*fid).unwrap();
    }
    harness.app.refresh_folders_and_unread();
    assert_eq!(harness.app.inbox_unread, 0);

    // 3. 重新打开主窗（全新 Context，其内部 Shown 初始为 None）：
    //    必须向 Runner 发出 `Some(None)` 以清除跨窗口残留的旧角标。
    let mut ctx2 = cpui::Context::new(cpui::Theme::light());
    ctx2.set_keymap(keymap());
    let out2 = ctx2.frame(&mut target, &mut harness);
    assert_eq!(
        out2.badge,
        Some(None),
        "关闭到托盘后未读归零再重开主窗，首帧必须下发清除角标事件，不能被新 Context 的默认 None 吞掉"
    );
    // 稳态后续帧不应重复触发系统角标更新。
    let out3 = ctx2.frame(&mut target, &mut harness);
    assert_eq!(out3.badge, None);

    // 4. 模拟主窗最小化期间，通知弹窗先把未读归零，随后新邮件又让未读涨回旧数值：
    //    主窗恢复渲染时即使本地 Shown 仍记着同名旧值，也必须重新把角标推给 Runner。
    let msg_id = harness.app.list.first().expect("收件箱应有邮件").id;
    harness.app.store.set_seen(msg_id, false).unwrap();
    harness.app.refresh_folders_and_unread();
    assert_eq!(harness.app.inbox_unread, 1);
    let out4 = ctx2.frame(&mut target, &mut harness);
    assert_eq!(out4.badge, Some(Some("1".to_owned())));

    harness.app.store.set_seen(msg_id, true).unwrap();
    harness.app.refresh_folders_and_unread();
    assert_eq!(harness.app.inbox_unread, 0);
    let mut popup_target = cpui::Offscreen::new(360.0, 200.0, 1.0).unwrap();
    let mut popup_ctx = cpui::Context::new(cpui::Theme::light());
    harness.render_popup = true;
    let popup_out = popup_ctx.frame(&mut popup_target, &mut harness);
    harness.render_popup = false;
    assert_eq!(
        popup_out.badge,
        Some(None),
        "通知弹窗帧也应同步清掉任务栏角标"
    );

    harness.app.store.set_seen(msg_id, false).unwrap();
    harness.app.refresh_folders_and_unread();
    assert_eq!(harness.app.inbox_unread, 1);
    let out5 = ctx2.frame(&mut target, &mut harness);
    assert_eq!(
        out5.badge,
        Some(Some("1".to_owned())),
        "主窗从最小化恢复且未读涨回旧值时，必须再次向 Runner 下发角标"
    );
}

#[test]
fn main_window_updates_title_and_badge_on_same_frame_as_toggle_seen() {
    let mut app = MailApp::new(None, false, true);
    // 只保留当前选中邮件一封未读，便于单次快捷键切到 0 封未读。
    let inbox_ids: Vec<FolderId> = app
        .folders
        .iter()
        .filter(|f| f.role == FolderRole::Inbox)
        .map(|f| f.id)
        .collect();
    for fid in &inbox_ids {
        app.store.mark_folder_all_seen(*fid).unwrap();
    }
    let target_id = app.list.first().expect("收件箱应有邮件").id;
    app.select_message(target_id);
    app.store.set_seen(target_id, false).unwrap();
    app.refresh_folders_and_unread();
    app.reload_list();
    assert_eq!(app.inbox_unread, 1);

    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());

    let out1 = ctx.frame(&mut target, &mut app);
    assert_eq!(out1.title.as_deref(), Some("mini-mail（演示 · 1 封未读）"));
    assert_eq!(out1.badge, Some(Some("1".to_owned())));

    // 同一帧内按下 Ctrl/Cmd+U 标记已读：标题与任务栏角标必须在当帧同步清零，不能滞后一帧。
    ctx.input.shortcuts.push(cpui::Shortcut::command('u'));
    let out2 = ctx.frame(&mut target, &mut app);
    assert_eq!(app.inbox_unread, 0);
    assert_eq!(out2.title.as_deref(), Some("mini-mail（演示）"));
    assert_eq!(out2.badge, Some(None));

    // 边界文案：0 不显示角标，超过 99 显示 "99+"。
    assert_eq!(MailApp::badge_text_for_unread(0), None);
    assert_eq!(MailApp::badge_text_for_unread(1).as_deref(), Some("1"));
    assert_eq!(MailApp::badge_text_for_unread(99).as_deref(), Some("99"));
    assert_eq!(MailApp::badge_text_for_unread(100).as_deref(), Some("99+"));
}

#[test]
fn tray_state_refreshes_immediately_on_ui_read_and_folder_actions() {
    let mut app = MailApp::new(None, false, true);
    let initial_unread = app.inbox_unread;
    assert!(initial_unread >= 2, "演示收件箱初始应至少有 2 封未读");
    app.refresh_tray();
    assert_eq!(app.test_last_tray_state.map(|s| s.0), Some(initial_unread));

    // 1. 主界面点选未读邮件标为已读后，无需等 App::update 唤醒，托盘状态必须立刻更新。
    let unseen_id = app
        .list
        .iter()
        .find(|m| !m.flags.seen)
        .expect("应存在未读邮件")
        .id;
    app.select_message(unseen_id);
    assert_eq!(
        app.test_last_tray_state.map(|s| s.0),
        Some(initial_unread - 1),
        "select_message 标为已读后应立即刷新托盘未读数"
    );

    // 2. 文件夹全部标为已读并刷新未读后，托盘状态应立即归零。
    let inbox_ids: Vec<FolderId> = app
        .folders
        .iter()
        .filter(|f| f.role == FolderRole::Inbox)
        .map(|f| f.id)
        .collect();
    for fid in &inbox_ids {
        app.store.mark_folder_all_seen(*fid).unwrap();
    }
    app.refresh_folders_and_unread();
    assert_eq!(app.inbox_unread, 0);
    assert_eq!(
        app.test_last_tray_state.map(|s| s.0),
        Some(0),
        "refresh_folders_and_unread 后应立即刷新托盘未读数"
    );
}

#[test]
fn motion_preference_applies_unless_env_forces_it() {
    let forced = platform::reduced_motion_override();
    for (pref, reduced) in [
        (MotionPreference::default(), false),
        (MotionPreference::Standard, false),
        (MotionPreference::Reduced, true),
    ] {
        assert_eq!(
            effective_reduced_motion(pref),
            forced.unwrap_or(reduced),
            "{pref:?}"
        );
    }
}

/// 断言侧栏高亮、当前文件夹与邮件列表都属于同一个账户。
fn assert_view_belongs_to(app: &MailApp, account_id: AccountId, role: FolderRole) {
    assert_eq!(app.selected_sidebar_account(), Some(account_id));
    let folder = app
        .folder
        .and_then(|id| app.folder_by_id(id))
        .expect("应有当前文件夹");
    assert_eq!((folder.account_id, folder.role), (account_id, role));
    assert!(
        app.list.iter().all(|m| m.folder_id == folder.id),
        "列表只应包含当前账户该文件夹的邮件"
    );
}

#[test]
fn standard_folders_follow_selected_account() {
    let mut app = MailApp::new(None, false, true);
    let first = app.accounts[0].id;
    let second = app.accounts[1].id;
    let inbox_len = |app: &MailApp, acc: AccountId| {
        let inbox = app
            .folders_of(acc)
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .expect("账户应有收件箱")
            .id;
        app.store.list_messages_limited(inbox, None).unwrap().len()
    };

    // 启动默认落入首个账户的收件箱，而不是跨账户聚合。
    assert_view_belongs_to(&app, first, FolderRole::Inbox);
    assert_eq!(app.list.len(), inbox_len(&app, first));
    assert!(
        inbox_len(&app, second) > 0,
        "演示数据的第二个账户也应有收件箱邮件，否则本用例测不出混入"
    );

    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    for account in [first, second] {
        app.switch_account(account);
        assert_view_belongs_to(&app, account, FolderRole::Inbox);
        assert_eq!(app.list.len(), inbox_len(&app, account));
        ctx.frame(&mut target, &mut app);
        for role in STANDARD_ROLES {
            let rect = app
                .sidebar_role_rects
                .get(&role)
                .unwrap_or_else(|| panic!("侧栏应渲染标准目录 {role:?}"));
            assert!(rect.w > 20.0 && rect.h > 10.0, "标准目录矩形无效：{rect:?}");
        }
    }

    // 停在「已发送」时切换账户，应停在新账户的「已发送」。
    let second_sent = app
        .folders_of(second)
        .into_iter()
        .find(|f| f.role == FolderRole::Sent)
        .expect("应有已发送")
        .id;
    app.select_folder(second_sent);
    app.switch_account(first);
    assert_view_belongs_to(&app, first, FolderRole::Sent);

    // 再次点击当前账户不应打断浏览；直达收件箱走 open_account_inbox。
    app.selected = app.list.first().map(|m| m.id);
    let reading = app.selected;
    app.switch_account(first);
    assert_view_belongs_to(&app, first, FolderRole::Sent);
    assert_eq!(app.selected, reading, "点击当前账户不应清空阅读区");

    // 移除当前账户后回落到剩余账户的收件箱。
    app.switch_account(second);
    app.remove_account(second).unwrap();
    assert_view_belongs_to(&app, first, FolderRole::Inbox);
}

#[test]
fn mark_all_seen_only_touches_selected_account() {
    struct MarkHarness {
        app: MailApp,
        folder: Option<FolderId>,
    }
    impl App for MarkHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(folder) = self.folder.take() {
                self.app.mark_folder_all_seen_with_feedback(ui, folder);
            }
            self.app.main_window(ui);
        }
    }

    let app = MailApp::new(None, false, true);
    let first = app.accounts[0].id;
    let second = app.accounts[1].id;
    let unread = |app: &MailApp, acc: AccountId| {
        app.folders_of(acc)
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .map_or(0, |f| f.unread)
    };
    let second_before = unread(&app, second);
    assert!(unread(&app, first) > 0 && second_before > 0);

    let mut harness = MarkHarness {
        folder: app.folder,
        app,
    };
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    ctx.frame(&mut target, &mut harness);

    assert_eq!(unread(&harness.app, first), 0);
    assert_eq!(
        unread(&harness.app, second),
        second_before,
        "全部标为已读不应影响其他账户"
    );
    assert_eq!(
        harness.app.inbox_unread, second_before,
        "托盘与角标的未读数仍汇总全部账户"
    );
}

#[test]
fn undo_send_queues_restores_dispatches_and_protects_on_quit() {
    let mut app = MailApp::new(None, false, true);
    let acc_id = app.accounts[0].id;
    let from = Address::new("李雷", &app.accounts[0].email);
    let outgoing = OutgoingMessage {
        from,
        to: vec![Address::new("韩梅梅", "hanmeimei@example.com")],
        subject: "延迟发送测试主题".into(),
        body_text: "正文内容保留完整".into(),
        ..OutgoingMessage::default()
    };
    let mut snap = ComposeState::default();
    snap.account_id = Some(acc_id);
    snap.to.set_raw("hanmeimei@example.com");
    snap.subject = "延迟发送测试主题".into();
    snap.body = "正文内容保留完整".into();

    // 1. 入队后可渲染倒计时栏，并可撤销恢复写信内容。
    app.enqueue_pending_send(
        acc_id,
        outgoing.clone(),
        snap.clone_for_restore(),
        Duration::from_secs(10),
    );
    assert_eq!(app.pending_sends.len(), 1);
    let pending_id = app.pending_sends[0].id;

    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    ctx.frame(&mut target, &mut app);
    assert_eq!(app.pending_sends.len(), 1, "未到期前不应提前投递");

    struct CancelHarness {
        app: MailApp,
        pending_id: u64,
        cancelled: bool,
    }
    impl cpui::App for CancelHarness {
        fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
            self.app.main_window(ui);
            if !self.cancelled {
                self.cancelled = self
                    .app
                    .cancel_pending_send_and_restore(ui, self.pending_id);
            }
        }
    }
    let mut cancel_h = CancelHarness {
        app,
        pending_id,
        cancelled: false,
    };
    ctx.frame(&mut target, &mut cancel_h);
    assert!(cancel_h.cancelled);
    assert!(cancel_h.app.pending_sends.is_empty());
    assert!(cancel_h.app.compose_open);
    assert_eq!(cancel_h.app.compose.subject, "延迟发送测试主题");
    assert_eq!(cancel_h.app.compose.body, "正文内容保留完整");

    // 2. 到期自动投递进入已发送。
    let mut app = cancel_h.app;
    let sent_before = app
        .store
        .list_messages_by_role_limited(FolderRole::Sent, None)
        .unwrap()
        .len();
    app.enqueue_pending_send(
        acc_id,
        outgoing.clone(),
        snap.clone_for_restore(),
        Duration::from_millis(0),
    );
    app.poll_pending_and_inflight_sends(None);
    assert!(app.pending_sends.is_empty());
    let sent_after = app
        .store
        .list_messages_by_role_limited(FolderRole::Sent, None)
        .unwrap()
        .len();
    assert_eq!(sent_after, sent_before + 1, "倒计时到期后应写入已发送");

    // 3. 退出前仍有未到期缓冲发信时，应自动转存草稿防止丢信。
    let drafts_before = app
        .store
        .list_messages_by_role_limited(FolderRole::Drafts, None)
        .unwrap()
        .len();
    app.enqueue_pending_send(acc_id, outgoing, snap, Duration::from_secs(30));
    app.flush_pending_sends_to_drafts_on_quit();
    assert!(app.pending_sends.is_empty());
    let drafts_after = app
        .store
        .list_messages_by_role_limited(FolderRole::Drafts, None)
        .unwrap()
        .len();
    assert_eq!(
        drafts_after,
        drafts_before + 1,
        "退出保护应将待发邮件转为草稿"
    );
}

/// 在真实的一帧里调用需要 `Ui` 的操作。
fn run_in_frame<R: 'static>(
    app: MailApp,
    action: impl FnOnce(&mut MailApp, &mut Ui<'_>) -> R + 'static,
) -> (MailApp, R) {
    struct Harness<F, R> {
        app: MailApp,
        action: Option<F>,
        result: Option<R>,
    }
    impl<F, R> cpui::App for Harness<F, R>
    where
        F: FnOnce(&mut MailApp, &mut Ui<'_>) -> R + 'static,
        R: 'static,
    {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.app.main_window(ui);
            if let Some(action) = self.action.take() {
                self.result = Some(action(&mut self.app, ui));
            }
        }
    }
    let mut harness = Harness {
        app,
        action: Some(action),
        result: None,
    };
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).expect("创建离屏画布失败");
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    ctx.frame(&mut target, &mut harness);
    (harness.app, harness.result.expect("这一帧没有执行操作"))
}

fn draft_with_subject(app: &MailApp, subject: &str) -> Option<SavedDraft> {
    app.store
        .list_messages_by_role_limited(FolderRole::Drafts, None)
        .unwrap()
        .into_iter()
        .find(|m| m.subject == subject)
        .and_then(|m| app.store.load_draft(m.id).unwrap())
}

fn letter(account_id: AccountId, subject: &str) -> ComposeState {
    let mut state = ComposeState::default();
    state.account_id = Some(account_id);
    state.to.set_raw("hanmeimei@example.com");
    state.subject = subject.into();
    state.body = format!("{subject}的正文");
    state
}

fn enqueue_letter(app: &mut MailApp, snapshot: &ComposeState) -> u64 {
    let account_id = snapshot.account_id.unwrap();
    app.enqueue_pending_send(
        account_id,
        OutgoingMessage {
            subject: snapshot.subject.clone(),
            ..OutgoingMessage::default()
        },
        snapshot.clone_for_restore(),
        Duration::from_secs(60),
    );
    app.pending_sends.last().unwrap().id
}

#[test]
fn undo_send_keeps_the_letter_being_written_in_drafts() {
    let mut app = MailApp::new(None, false, true);
    let acc_id = app.accounts[0].id;
    let first = enqueue_letter(&mut app, &letter(acc_id, "第一封"));
    let second = enqueue_letter(&mut app, &letter(acc_id, "第二封"));
    app.compose = letter(acc_id, "正在写的信");
    app.compose_open = true;

    let (app, undone) = run_in_frame(app, move |app, ui| {
        app.cancel_pending_send_and_restore(ui, second)
    });
    assert!(undone);
    assert_eq!(app.compose.subject, "第二封");
    let parked = draft_with_subject(&app, "正在写的信").expect("正在写的信应存进草稿箱");
    assert_eq!(parked.body, "正在写的信的正文");
    assert_eq!(parked.to, "hanmeimei@example.com");

    // 刚恢复、一个字没改的信也只存在于写信窗口里，再撤销一封时同样要保住。
    assert!(app.compose.should_confirm_close());
    let (app, undone) = run_in_frame(app, move |app, ui| {
        app.cancel_pending_send_and_restore(ui, first)
    });
    assert!(undone);
    assert_eq!(app.compose.subject, "第一封");
    assert!(draft_with_subject(&app, "第二封").is_some());
    assert!(app.pending_sends.is_empty());
}

#[test]
fn undo_send_does_not_overwrite_newer_edits_of_the_same_draft() {
    // 新改动可能还没保存，也可能已经被自动保存进这份草稿。
    for auto_saved in [false, true] {
        undo_send_after_editing_the_same_draft(auto_saved);
    }
}

fn undo_send_after_editing_the_same_draft(auto_saved: bool) {
    let mut app = MailApp::new(None, false, true);
    let acc_id = app.accounts[0].id;
    let mut sent = letter(acc_id, "发出的版本");
    let draft_id = app.store.save_draft(&sent.to_saved_draft(acc_id)).unwrap();
    sent.mark_saved(draft_id);
    let pending = enqueue_letter(&mut app, &sent);
    // 撤销之前又从草稿箱打开同一份草稿改了内容。
    app.compose = letter(acc_id, "后来改的版本");
    app.compose.draft_id = Some(draft_id);
    app.compose_open = true;
    if auto_saved {
        app.save_compose_draft_silently().unwrap();
    }

    let (mut app, undone) = run_in_frame(app, move |app, ui| {
        app.cancel_pending_send_and_restore(ui, pending)
    });
    assert!(undone);
    assert_eq!(app.compose.subject, "发出的版本");
    app.save_compose_draft_silently().unwrap();
    assert!(draft_with_subject(&app, "后来改的版本").is_some());
    assert!(draft_with_subject(&app, "发出的版本").is_some());
}

#[test]
fn undo_send_while_another_letter_is_sending_moves_the_recalled_one_to_drafts() {
    let mut app = MailApp::new(None, false, true);
    let acc_id = app.accounts[0].id;
    let pending = enqueue_letter(&mut app, &letter(acc_id, "撤回的信"));
    app.compose = letter(acc_id, "正在发送的信");
    app.compose_open = true;
    let _sending = app.compose.simulate_sending();

    let (app, undone) = run_in_frame(app, move |app, ui| {
        app.cancel_pending_send_and_restore(ui, pending)
    });
    assert!(undone);
    assert!(app.pending_sends.is_empty(), "撤回后不能再到点发出");
    assert_eq!(app.compose.subject, "正在发送的信");
    assert!(app.compose.is_sending());
    let recalled = draft_with_subject(&app, "撤回的信").expect("撤回的信应存进草稿箱");
    assert_eq!(recalled.body, "撤回的信的正文");
}

#[test]
fn reopening_a_failed_send_protects_the_current_letter() {
    let mut app = MailApp::new(None, false, true);
    let acc_id = app.accounts[0].id;
    app.failed_send = Some(FailedSend {
        subject: "失败的信".into(),
        error: "550".into(),
        compose_snapshot: Box::new(letter(acc_id, "失败的信")),
        repair_server: None,
    });
    app.compose = letter(acc_id, "正在写的信");
    app.compose_open = true;
    let sending = app.compose.simulate_sending();

    let (mut app, ()) = run_in_frame(app, move |app, ui| app.reopen_failed_send(ui));
    assert_eq!(app.compose.subject, "正在写的信");
    assert!(app.failed_send.is_some(), "腾不出写信窗口时失败条要留着");

    // 发信线程中止后窗口恢复可编辑，这时再点就能换过来。
    drop(sending);
    assert!(app.compose.poll_send().is_none());
    let (app, ()) = run_in_frame(app, move |app, ui| app.reopen_failed_send(ui));
    assert_eq!(app.compose.subject, "失败的信");
    assert!(app.failed_send.is_none());
    assert!(draft_with_subject(&app, "正在写的信").is_some());
}

#[test]
fn inbox_hover_activates_every_adjacent_row_across_idle_boundaries() {
    for reduced in [false, true] {
        let mut app = MailApp::new(None, false, true);
        app.reduced_motion = reduced;
        let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).expect("创建离屏画布失败");
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        ctx.set_keymap(keymap());
        let mut now = Instant::now();

        for _ in 0..40 {
            step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
        }
        let idle = step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
        assert!(!idle.repaint, "reduced={reduced}: 预热静止后不应持续重绘");

        let mut visible: Vec<(MessageId, Rect)> =
            app.list_row_rects.iter().map(|(&id, &r)| (id, r)).collect();
        visible.sort_by(|a, b| a.1.y.total_cmp(&b.1.y));
        assert!(
            visible.len() >= 4,
            "演示收件箱至少应有 4 条可见相邻邮件（A/B/C/D），实际={}",
            visible.len()
        );
        let rows = &visible[..4];

        let mut prev: Option<(MessageId, Rect)> = None;
        for (idx, &(id, rect)) in rows.iter().enumerate() {
            // 移入行中偏左位置（避开右侧快捷按钮区），模拟真实扫过 A → B → C → D。
            ctx.input.pointer = Some((rect.x + rect.w * 0.35, rect.y + rect.h * 0.5));
            let first = step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
            assert!(
                first.repaint,
                "reduced={reduced}: 从空闲态移入第 {idx} 封邮件（id={id}）时必须触发重绘，不能隔行丢悬停"
            );

            if !reduced && let Some((_, prev_rect)) = prev {
                // 穿梭中段（约 32ms）：悬停穿梭卡片应处于前一行与当前行之间平滑移动。
                step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
                step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
                let (mid_pill, mid_alpha) = app
                    .list_hover_shuttle_rect
                    .expect("标准动效下应渲染收件箱悬停穿梭卡片");
                assert!(mid_alpha > 0.5, "连续在相邻行间移动时穿梭卡片不应闪烁消失");
                let moved_y = mid_pill.y;
                assert!(
                    moved_y > 0.0 && (prev_rect.y - rect.y).abs() > 10.0,
                    "应从相邻上一行平滑过渡到当前行"
                );
            }

            // 推进至动效完全落定，验证本行悬停充分点亮、上一行彻底消退，且再次回到空闲态。
            for _ in 0..25 {
                step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
            }
            let cur_hov = app.list_hover_t.get(&id).copied().unwrap_or(0.0);
            assert!(
                cur_hov > 0.98,
                "reduced={reduced}: 第 {idx} 封邮件（id={id}）悬停进度应落定到 1.0，实际={cur_hov}"
            );
            if let Some((prev_id, _)) = prev {
                let prev_hov = app.list_hover_t.get(&prev_id).copied().unwrap_or(0.0);
                assert!(
                    prev_hov < 0.02,
                    "reduced={reduced}: 上一行（id={prev_id}）在移入第 {idx} 行后应彻底淡出，实际={prev_hov}"
                );
            }
            if !reduced {
                let (_, alpha) = app
                    .list_hover_shuttle_rect
                    .expect("落定后应显示悬停穿梭卡片");
                assert!(alpha > 0.98);
            } else {
                assert!(
                    app.list_hover_shuttle_rect.is_none(),
                    "减弱动效下不应绘制位移穿梭卡片"
                );
            }

            let settled = step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
            assert!(
                !settled.repaint,
                "reduced={reduced}: 第 {idx} 行悬停落定后应回到空闲 0 重绘"
            );
            prev = Some((id, rect));
        }

        // 指针离开列表后应平滑淡出并回到空闲。
        ctx.input.pointer = None;
        let leave = step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
        assert!(leave.repaint, "reduced={reduced}: 离开列表时应触发淡出重绘");
        for _ in 0..25 {
            step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
        }
        assert!(
            app.list_hover_shuttle_rect.is_none(),
            "离开列表并淡出后应释放悬停穿梭卡片"
        );
        let final_idle = step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
        assert!(!final_idle.repaint, "离开列表淡出完毕后应回到空闲态");
    }
}

#[test]
fn vertical_sidebar_folder_and_account_shuttles_glide_and_settle_cleanly() {
    let mut app = MailApp::new(None, false, true);
    app.reduced_motion = false;
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).expect("创建离屏画布失败");
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    let mut now = Instant::now();

    for _ in 0..40 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    assert!(
        !step_frame(&mut ctx, &mut target, &mut app, &mut now, 16).repaint,
        "初始空闲态不应重绘"
    );

    // 1. 竖向切换侧栏标准文件夹（收件箱 → 已删除）：应触发 240ms 穿梭动效并在结束后归于静止。
    let trash_rect = app.sidebar_role_rects[&FolderRole::Trash];
    ctx.input.pointer = Some((
        trash_rect.x + trash_rect.w * 0.5,
        trash_rect.y + trash_rect.h * 0.5,
    ));
    ctx.input.pressed = true;
    step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    ctx.input.pressed = false;
    ctx.input.released = true;
    step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    ctx.input.released = false;
    ctx.input.pointer = None;
    let first_acc_id = app.accounts[0].id;
    assert_view_belongs_to(&app, first_acc_id, FolderRole::Trash);

    // 80ms 处仍在 240ms 穿梭途中。
    for _ in 0..4 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    let mid_folder = step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    assert!(mid_folder.repaint, "侧栏文件夹竖向切换中应处于穿梭重绘态");

    for _ in 0..25 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    assert!(
        !step_frame(&mut ctx, &mut target, &mut app, &mut now, 16).repaint,
        "侧栏文件夹穿梭结束后应停止重绘"
    );

    // 2. 竖向切换侧栏 Accounts 列表（账户 1 → 账户 2）：同样触发穿梭并归于静止。
    let second_acc_id = app.accounts[1].id;
    let acc_rect = app.sidebar_account_rects[&second_acc_id];
    ctx.input.pointer = Some((acc_rect.x + acc_rect.w * 0.5, acc_rect.y + acc_rect.h * 0.5));
    ctx.input.pressed = true;
    step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    ctx.input.pressed = false;
    ctx.input.released = true;
    step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    ctx.input.released = false;
    ctx.input.pointer = None;
    assert_view_belongs_to(&app, second_acc_id, FolderRole::Trash);

    for _ in 0..4 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    assert!(
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16).repaint,
        "侧栏账户竖向切换中应处于穿梭重绘态"
    );
    for _ in 0..25 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    assert!(
        !step_frame(&mut ctx, &mut target, &mut app, &mut now, 16).repaint,
        "侧栏账户穿梭结束后应停止重绘"
    );
}

#[test]
fn dialog_exit_animation_retains_fade_without_blocking_background_clicks() {
    struct DialogExitHarness {
        app: MailApp,
        open_note: Option<Account>,
    }
    impl App for DialogExitHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(acc) = self.open_note.take() {
                self.app.open_edit_account_note(ui, &acc);
            }
            self.app.main_window(ui);
        }
        fn paint(&mut self, tag: u32, frame: &mut Frame<'_>, rect: Rect) {
            self.app.paint(tag, frame, rect);
        }
    }

    let mut app = MailApp::new(None, false, true);
    app.reduced_motion = false;
    let acc = app.accounts[0].clone();
    let mut harness = DialogExitHarness {
        app,
        open_note: Some(acc),
    };
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).expect("创建离屏画布失败");
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    let mut now = Instant::now();

    let mut step = |ctx: &mut cpui::Context,
                    target: &mut cpui::Offscreen,
                    h: &mut DialogExitHarness,
                    dt_ms: u64| {
        now += Duration::from_millis(dt_ms);
        ctx.input.time = Some(now);
        ctx.frame(target, h)
    };

    // 打开弹窗并等入场淡入落定。
    for _ in 0..30 {
        step(&mut ctx, &mut target, &mut harness, 16);
    }
    assert!(harness.app.pending_edit_note.is_some());

    // 按 Esc 关闭弹窗：业务状态当帧清零，同时保留 CPUI 退场动画（后续帧继续重绘而非瞬消）。
    ctx.input.keys.push(Key::Escape);
    let close_out = step(&mut ctx, &mut target, &mut harness, 16);
    assert!(
        harness.app.pending_edit_note.is_none(),
        "关闭弹窗当帧应立即释放业务状态"
    );
    assert!(close_out.repaint, "关闭弹窗当帧应启动退场淡出重绘");

    // 退场中段（32ms）仍处于平滑淡出，且底层按钮立即可点（不吞点击）。
    let mid_exit = step(&mut ctx, &mut target, &mut harness, 16);
    assert!(mid_exit.repaint, "弹窗退场 32ms 时应仍在播放淡出动画");
    let unread_pos = find_button_center(&ctx, "未读");
    ctx.input.pointer = Some(unread_pos);
    ctx.input.pressed = true;
    step(&mut ctx, &mut target, &mut harness, 16);
    ctx.input.pressed = false;
    ctx.input.released = true;
    step(&mut ctx, &mut target, &mut harness, 16);
    ctx.input.released = false;
    ctx.input.pointer = None;
    assert_eq!(
        harness.app.list_filter,
        ListFilter::Unread,
        "弹窗退场淡出期间应已 inert，不能阻挡底层筛选按钮点击"
    );

    // 推过 320ms 后退场与筛选胶囊均应完全落定，回归空闲 0 重绘。
    for _ in 0..25 {
        step(&mut ctx, &mut target, &mut harness, 16);
    }
    assert!(
        !step(&mut ctx, &mut target, &mut harness, 16).repaint,
        "弹窗退场结束后应释放快照缓存并停止重绘"
    );
}

#[cfg(windows)]
#[test]
fn save_attachment_succeeds_when_renamed_shorter_triggers_cpui_windows_buffer_tail() {
    use mail_core::model::AttachmentData;
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    let mut app = MailApp::new(None, false, true);
    let msg_id = app
        .list
        .iter()
        .find(|m| m.has_attachments)
        .expect("演示模式应包含带附件的邮件")
        .id;

    let dir = std::env::temp_dir().join(format!("mm-att-rename-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let renamed_target = dir.join("1.pdf");
    let renamed_len = renamed_target.as_os_str().encode_wide().count();
    let long_orig_name = format!(
        "{}_电子普通发票_终版.pdf",
        "2026".repeat((renamed_len / 4) + 2)
    );
    let payload = b"%PDF-1.4\nrenamed-attachment-payload\n";
    app.store
        .save_attachments(
            msg_id,
            &[AttachmentData {
                index: 99,
                filename: long_orig_name.clone(),
                mime_type: "application/pdf".into(),
                content_id: None,
                inline: false,
                data: payload.to_vec(),
            }],
        )
        .unwrap();

    // 精确复现 cpui 0.3.0 在 Windows GetSaveFileNameW 后调用 selected(&buffer) 返回的畸形路径。
    let safe_name = sanitize_filename(&long_orig_name);
    let mut buffer = vec![0u16; 32 * 1024];
    let init: Vec<u16> = safe_name.encode_utf16().collect();
    buffer[..init.len()].copy_from_slice(&init);
    let out: Vec<u16> = renamed_target.as_os_str().encode_wide().collect();
    buffer[..out.len()].copy_from_slice(&out);
    buffer[out.len()] = 0;

    let parts: Vec<PathBuf> = buffer
        .split(|&c| c == 0)
        .take_while(|p| !p.is_empty())
        .map(|p| PathBuf::from(OsString::from_wide(p)))
        .collect();
    assert_eq!(parts.len(), 2, "复现前提：缓冲区应残留原文件名尾巴");
    let cpui_corrupted_path = parts[0].join(&parts[1]);

    // 通过 MailApp 的真实 FileDialog 回调路径驱动 poll_attachment_dialogs。
    struct SaveDialogHarness {
        app: MailApp,
        trigger: Option<(MessageId, usize, String)>,
    }
    impl App for SaveDialogHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some((mid, idx, safe)) = self.trigger.take() {
                self.app.pending_save_attachment = Some((mid, idx, safe.clone()));
                let dialog = FileDialog::save_file().title("保存附件").file_name(safe);
                ui.show_file_dialog(SAVE_ATTACHMENT_DIALOG, dialog);
            }
            self.app.poll_attachment_dialogs(ui);
        }
    }

    let mut harness = SaveDialogHarness {
        app,
        trigger: Some((msg_id, 99, safe_name.clone())),
    };
    let mut target = cpui::Offscreen::new(800.0, 600.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());

    let out1 = ctx.frame(&mut target, &mut harness);
    let (dialog_id, _) = out1.file_dialog.expect("应发出 SAVE_ATTACHMENT_DIALOG");

    ctx.input.file_dialog = Some((dialog_id, vec![cpui_corrupted_path.clone()]));
    ctx.frame(&mut target, &mut harness);

    assert!(
        renamed_target.is_file(),
        "重命名后的附件应实际写入到 {}",
        renamed_target.display()
    );
    assert_eq!(std::fs::read(&renamed_target).unwrap(), payload);
    assert!(harness.app.pending_save_attachment.is_none());

    // 覆盖已有文件时也应返回重命名后的实际文件名并成功覆写。
    let saved_name = save_attachment_to_path(
        &harness.app.store,
        msg_id,
        99,
        &safe_name,
        &cpui_corrupted_path,
    )
    .ok()
    .expect("覆写已存在的重命名文件也应成功");
    assert_eq!(saved_name, "1.pdf");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fit_list_for_sidebar_reclaims_space_on_narrow_window() {
    // 展开态窄窗（860px）：列表被压缩到 300px。
    assert_eq!(fit_panes(860.0, 244.0, 380.0), (200.0, LIST_MIN_W));
    // 侧栏折叠到 56px 后，860px 窄窗下列表自动恢复到完整的 380px，阅读区仍保有 424px (> 360px)。
    assert_eq!(
        fit_list_for_sidebar(860.0, SIDEBAR_COLLAPSED_W, 380.0),
        380.0
    );
    // 展开态稳态下与 fit_panes 严格一致。
    for &(win, sb, list) in &[
        (1240.0, 244.0, 380.0),
        (940.0, 228.0, 380.0),
        (870.0, 228.0, 380.0),
        (600.0, 228.0, 380.0),
    ] {
        let (fit_sb, fit_list) = fit_panes(win, sb, list);
        assert_eq!(fit_list_for_sidebar(win, fit_sb, list), fit_list);
    }
    // 侧栏动画宽度插值边界精确。
    assert_eq!(sidebar_shown_width(244.0, 0.0), SIDEBAR_COLLAPSED_W);
    assert_eq!(sidebar_shown_width(244.0, 1.0), 244.0);
    assert!((sidebar_shown_width(244.0, 0.5) - 150.0).abs() < 1e-4);
}

#[test]
fn sidebar_collapse_pointer_animates_interrupts_and_keeps_toggle_anchored() {
    let mut app = MailApp::new(None, false, true);
    app.reduced_motion = false;
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).expect("创建离屏画布失败");
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    let mut now = Instant::now();

    let step = |ctx: &mut cpui::Context,
                target: &mut cpui::Offscreen,
                app: &mut MailApp,
                now: &mut Instant,
                dt_ms: u64| {
        *now += Duration::from_millis(dt_ms);
        ctx.input.time = Some(*now);
        ctx.frame(target, app)
    };
    let click_rect = |ctx: &mut cpui::Context,
                      target: &mut cpui::Offscreen,
                      app: &mut MailApp,
                      now: &mut Instant,
                      rect: Rect| {
        ctx.input.pointer = Some((rect.x + rect.w * 0.5, rect.y + rect.h * 0.5));
        ctx.input.pressed = true;
        step(ctx, target, app, now, 16);
        ctx.input.pressed = false;
        ctx.input.released = true;
        step(ctx, target, app, now, 16);
        ctx.input.released = false;
        ctx.input.pointer = None;
    };

    for _ in 0..25 {
        step(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    assert!(!app.settings.sidebar_collapsed);
    let expanded_pane_w = app.sidebar_pane_rect.w;
    assert!(
        (expanded_pane_w - 244.0).abs() < 1.0,
        "初始展开态侧栏宽度应为 244px，实际={expanded_pane_w}"
    );
    let initial_toggle = app.sidebar_toggle_rect;
    assert!(initial_toggle.w > 20.0 && initial_toggle.h > 20.0);

    // 1. 点击折叠按钮：应在 240ms 内平滑收窄，且折叠按钮像素坐标保持纹丝不动。
    click_rect(&mut ctx, &mut target, &mut app, &mut now, initial_toggle);
    assert!(app.settings.sidebar_collapsed);

    for _ in 0..3 {
        step(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    let mid_out = step(&mut ctx, &mut target, &mut app, &mut now, 16);
    let mid_w = app.sidebar_pane_rect.w;
    assert!(mid_out.repaint, "折叠 80ms 处应仍在 240ms 抽屉动画重绘中");
    assert!(
        mid_w > SIDEBAR_COLLAPSED_W + 5.0 && mid_w < expanded_pane_w - 5.0,
        "折叠中段侧栏宽度应平滑过渡，实际={mid_w}"
    );
    assert!(
        (app.sidebar_toggle_rect.x - initial_toggle.x).abs() < 0.5
            && (app.sidebar_toggle_rect.y - initial_toggle.y).abs() < 0.5,
        "折叠过渡期间顶部切换按钮不得发生位移：before={initial_toggle:?}, mid={:?}",
        app.sidebar_toggle_rect
    );

    // 2. 半途反向打断：直接原位再次点击切换按钮，应立刻从当前 mid_w 反向展开而非跳回 56px。
    click_rect(&mut ctx, &mut target, &mut app, &mut now, initial_toggle);
    assert!(!app.settings.sidebar_collapsed);
    step(&mut ctx, &mut target, &mut app, &mut now, 16);
    let rev_w = app.sidebar_pane_rect.w;
    assert!(
        rev_w >= mid_w - 15.0,
        "半途反向展开应从当前视觉宽度连续折返，不得跳到折叠底宽：mid={mid_w}, rev={rev_w}"
    );
    for _ in 0..25 {
        step(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    assert!(
        (app.sidebar_pane_rect.w - expanded_pane_w).abs() < 1.0,
        "反向展开落定后应完整回到原宽度，实际={}",
        app.sidebar_pane_rect.w
    );

    // 3. 再次完整折叠到 56px 紧凑图标栏：落定后空闲 0 重绘，按钮仍在原位，且窄轨内可直接切目录。
    click_rect(&mut ctx, &mut target, &mut app, &mut now, initial_toggle);
    for _ in 0..30 {
        step(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    assert!(
        !step(&mut ctx, &mut target, &mut app, &mut now, 16).repaint,
        "折叠落定后应停止重绘（空闲 0 CPU）"
    );
    assert!(
        (app.sidebar_pane_rect.w - SIDEBAR_COLLAPSED_W).abs() < 1.0,
        "折叠落定后侧栏宽度应为 {SIDEBAR_COLLAPSED_W}px，实际={}",
        app.sidebar_pane_rect.w
    );
    assert!(
        (app.sidebar_toggle_rect.x - initial_toggle.x).abs() < 0.5
            && (app.sidebar_toggle_rect.y - initial_toggle.y).abs() < 0.5,
        "折叠落定后顶部切换按钮仍应精准停在原像素位置"
    );

    let sent_rect = app.sidebar_role_rects[&FolderRole::Sent];
    assert!(sent_rect.w > 20.0 && sent_rect.h > 20.0);
    click_rect(&mut ctx, &mut target, &mut app, &mut now, sent_rect);
    // 紧凑图标栏内点击已发送图标应直接切换文件夹。
    let first_acc_id = app.accounts[0].id;
    assert_view_belongs_to(&app, first_acc_id, FolderRole::Sent);
}

#[test]
fn sidebar_collapse_shortcut_snaps_instantly_and_reduced_motion_skips_sweep() {
    let mut app = MailApp::new(None, false, true);
    app.reduced_motion = false;
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).expect("创建离屏画布失败");
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    let mut now = Instant::now();

    let step = |ctx: &mut cpui::Context,
                target: &mut cpui::Offscreen,
                app: &mut MailApp,
                now: &mut Instant,
                dt_ms: u64| {
        *now += Duration::from_millis(dt_ms);
        ctx.input.time = Some(*now);
        ctx.frame(target, app)
    };

    for _ in 0..25 {
        step(&mut ctx, &mut target, &mut app, &mut now, 16);
    }

    // 1. 键盘快捷键 Ctrl+\：遵循动效规范，当帧立即落位到 56px，不做宽度过渡动画。
    ctx.input.shortcuts.push(cpui::Shortcut::command('\\'));
    step(&mut ctx, &mut target, &mut app, &mut now, 16);
    assert!(app.settings.sidebar_collapsed);
    assert!(
        (app.sidebar_pane_rect.w - SIDEBAR_COLLAPSED_W).abs() < 1.0,
        "快捷键折叠应立即落位，实际宽度={}",
        app.sidebar_pane_rect.w
    );

    // 2. 减弱动效下用指针点击展开：不做横向扫动，宽度当帧直接落位到 244px，只做柔和淡入。
    app.reduced_motion = true;
    for _ in 0..10 {
        step(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    let toggle = app.sidebar_toggle_rect;
    ctx.input.pointer = Some((toggle.x + toggle.w * 0.5, toggle.y + toggle.h * 0.5));
    ctx.input.pressed = true;
    step(&mut ctx, &mut target, &mut app, &mut now, 16);
    ctx.input.pressed = false;
    ctx.input.released = true;
    step(&mut ctx, &mut target, &mut app, &mut now, 16);
    ctx.input.released = false;
    ctx.input.pointer = None;
    assert!(!app.settings.sidebar_collapsed);
    step(&mut ctx, &mut target, &mut app, &mut now, 16);
    assert!(
        (app.sidebar_pane_rect.w - 244.0).abs() < 1.0,
        "减弱动效下指针展开应跳过横向扫动直接落位到 244px，实际={}",
        app.sidebar_pane_rect.w
    );
}

/// 在指定位置完成一次完整的按下 + 松开。
fn click_at(
    ctx: &mut cpui::Context,
    target: &mut cpui::Offscreen,
    app: &mut impl App,
    pos: (f32, f32),
) {
    ctx.input.pointer = Some(pos);
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(target, app);
    ctx.input.pressed = false;
    ctx.input.down = false;
    ctx.input.released = true;
    ctx.frame(target, app);
    ctx.input.released = false;
    ctx.frame(target, app);
}

#[test]
fn clicking_plain_body_link_asks_before_opening() {
    const URL: &str = "https://example.com/read?id=128";
    let mut app = MailApp::new(None, false, true);
    let id = app
        .list
        .iter()
        .find(|m| m.from.as_ref().is_some_and(|a| a.short() == "极客周刊"))
        .expect("演示收件箱应有极客周刊")
        .id;
    app.select_message(id);
    let mut target = cpui::Offscreen::new(1240.0, 1400.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    for _ in 0..5 {
        ctx.frame(&mut target, &mut app);
    }

    let rect = app.body_rect.expect("应已排版 HTML 正文");
    let body = app.body.as_ref().unwrap();
    let pos = (0..rect.h as i32)
        .step_by(4)
        .flat_map(|y| {
            (0..rect.w as i32)
                .step_by(8)
                .map(move |x| (x as f32, y as f32))
        })
        .find(|&(x, y)| body.link_hit_at(x, y).is_some_and(|hit| hit.href == URL))
        .map(|(x, y)| (rect.x + x, rect.y + y))
        .expect("正文里应有「阅读全文」链接");
    click_at(&mut ctx, &mut target, &mut app, pos);

    let pending = app.pending_open.as_ref().expect("普通链接也必须先弹出确认");
    let OpenTarget::Link(link) = &pending.target else {
        panic!("应是链接目标：{:?}", pending.target);
    };
    assert_eq!(link.normalized_url, URL);
}

#[test]
fn clicking_attachment_card_asks_before_opening() {
    let mut app = MailApp::new(None, false, true);
    let id = app
        .list
        .iter()
        .find(|m| m.has_attachments && m.subject.contains("订单"))
        .expect("演示收件箱应有带附件的订单邮件")
        .id;
    app.select_message(id);
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    for _ in 0..5 {
        ctx.frame(&mut target, &mut app);
    }

    // 附件卡片在邮件头下方、阅读区左侧，逐行向下找到第一张。
    for y in (100..320).step_by(12) {
        click_at(&mut ctx, &mut target, &mut app, (700.0, y as f32));
        if app.pending_open.is_some() {
            break;
        }
    }
    let pending = app.pending_open.as_ref().expect("点击附件必须先弹出确认");
    let OpenTarget::Attachment {
        message_id,
        index,
        safe_name,
        ..
    } = &pending.target
    else {
        panic!("应是附件目标：{:?}", pending.target);
    };
    assert_eq!((*message_id, *index), (id, 0));
    assert_eq!(safe_name, "电子发票-202612120042.pdf");
}

#[test]
fn open_confirm_requires_explicit_confirmation() {
    /// 只跑确认弹窗本身，记录确认结果而不真正打开，测试不会拉起浏览器。
    struct ConfirmHarness {
        app: MailApp,
        request: Option<OpenTarget>,
        confirmed: Vec<OpenTarget>,
    }
    impl App for ConfirmHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(target) = self.request.take() {
                self.app.request_open(ui, target);
            }
            self.confirmed.extend(self.app.confirm_open_dialog(ui));
        }
    }
    let press = |ctx: &mut cpui::Context, target: &mut _, h: &mut ConfirmHarness, key: Key| {
        ctx.input.keys.push(key);
        ctx.frame(target, h);
        ctx.input.keys.clear();
        ctx.frame(target, h);
    };
    let link = |href: &str, text: &str| OpenTarget::Link(inspect_link(href, Some(text)).unwrap());
    let safe = link("https://example.com/a", "查看");
    let risky = link("https://evil.example/login", "https://paypal.com/verify");
    let corner = (10.0, 10.0);

    let mut target = cpui::Offscreen::new(900.0, 600.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    let mut h = ConfirmHarness {
        app: MailApp::new(None, false, true),
        request: None,
        confirmed: Vec::new(),
    };
    let open = |ctx: &mut cpui::Context, target: &mut _, h: &mut ConfirmHarness, t: &OpenTarget| {
        h.request = Some(t.clone());
        for _ in 0..3 {
            ctx.frame(target, h);
        }
        assert!(h.app.pending_open.is_some());
    };
    let expire_guard = |h: &mut ConfirmHarness| {
        h.app.pending_open.as_mut().unwrap().opened_at -= Duration::from_secs(1);
    };

    // 刚弹出时（双击的第二下）：遮罩点击不关闭，确认也不生效。
    open(&mut ctx, &mut target, &mut h, &safe);
    click_at(&mut ctx, &mut target, &mut h, corner);
    assert!(
        h.app.pending_open.is_some(),
        "双击的第二下不应把确认弹窗关掉"
    );
    press(&mut ctx, &mut target, &mut h, Key::Enter);
    assert!(h.confirmed.is_empty(), "刚弹出时不应立即确认");
    assert!(h.app.pending_open.is_some());

    // 防误触时间过后：普通链接默认聚焦确认按钮，Enter 打开。
    expire_guard(&mut h);
    press(&mut ctx, &mut target, &mut h, Key::Enter);
    assert_eq!(h.confirmed, vec![safe.clone()]);
    assert!(h.app.pending_open.is_none());
    h.confirmed.clear();

    // 可疑链接默认聚焦取消按钮，Enter 不会打开。
    open(&mut ctx, &mut target, &mut h, &risky);
    expire_guard(&mut h);
    press(&mut ctx, &mut target, &mut h, Key::Enter);
    assert!(h.app.pending_open.is_none());
    assert!(h.confirmed.is_empty(), "可疑链接按 Enter 应取消而不是打开");

    // Esc 与遮罩点击都等同取消。
    open(&mut ctx, &mut target, &mut h, &safe);
    press(&mut ctx, &mut target, &mut h, Key::Escape);
    assert!(h.app.pending_open.is_none());
    open(&mut ctx, &mut target, &mut h, &safe);
    expire_guard(&mut h);
    click_at(&mut ctx, &mut target, &mut h, corner);
    assert!(h.app.pending_open.is_none());
    assert!(h.confirmed.is_empty());
}

#[test]
fn executable_attachment_is_refused_without_asking() {
    struct RequestHarness(MailApp);
    impl App for RequestHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.0
                .request_open_attachment(ui, 1, 0, "invoice.pdf.exe", 10);
        }
    }
    let mut h = RequestHarness(MailApp::new(None, false, true));
    let mut target = cpui::Offscreen::new(400.0, 300.0, 1.0).unwrap();
    cpui::Context::new(cpui::Theme::light()).frame(&mut target, &mut h);
    assert!(h.0.pending_open.is_none());
}

#[test]
fn moving_pointer_onto_link_changes_cursor_without_other_input() {
    // 「极客周刊」的正文超过一个渲染块（512px），链接分布在不同的块里。
    for (sender, plain_text) in [("韩梅梅", false), ("极客周刊", false), ("韩梅梅", true)]
    {
        let mut app = MailApp::new(None, false, true);
        app.prefer_plain_text = plain_text;
        let id = app
            .list
            .iter()
            .find(|m| m.from.as_ref().is_some_and(|a| a.short() == sender))
            .expect("演示收件箱应有这封邮件")
            .id;
        app.select_message(id);
        let mut target = cpui::Offscreen::new(1240.0, 1000.0, 1.0).unwrap();
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        ctx.set_keymap(keymap());
        for _ in 0..5 {
            ctx.frame(&mut target, &mut app);
        }

        // 与 CPUI 真实窗口一致：鼠标移动只有 `hover_changed` 时才出帧，否则沿用上一帧的指针形状。
        let mut cursor = CursorIcon::Default;
        let (mut on_link, mut frames, mut moves) = (0, 0, 0);
        let (mut sensed, mut in_body) = (HashSet::new(), HashSet::new());
        for y in (100..960).step_by(3) {
            for x in (650..1230).step_by(7) {
                ctx.input.pointer = Some((x as f32, y as f32));
                moves += 1;
                if ctx.hover_changed() {
                    cursor = ctx.frame(&mut target, &mut app).cursor;
                    frames += 1;
                }
                if plain_text {
                    on_link += usize::from(cursor == CursorIcon::Pointer);
                    continue;
                }
                let rect = app.body_rect.expect("应已排版 HTML 正文");
                let (bx, by) = (x as f32 - rect.x, y as f32 - rect.y);
                let body = app.body.as_mut().unwrap();
                // 指针不能停在旧形状上：离边缘 1px 以内不判断。
                let inside = |pad: f32, areas: &[mail_html::LinkArea]| {
                    areas.iter().flat_map(|a| &a.rects).any(|&[l, t, w, h]| {
                        bx > l - pad && bx < l + w + pad && by > t - pad && by < t + h + pad
                    })
                };
                let areas = body.link_areas();
                if inside(-1.0, &areas) {
                    assert_eq!(cursor, CursorIcon::Pointer, "{sender} ({x}, {y}) 在链接上");
                } else if !inside(1.0, &areas) {
                    assert!(app.hovered_link.is_none(), "{sender} ({x}, {y}) 已离开链接");
                }
                // 感应区的位置用正文逐点命中独立核对：两边必须是同一个链接。
                let near: Vec<String> = [
                    (0.0, 0.0),
                    (-3.0, -3.0),
                    (3.0, -3.0),
                    (-3.0, 3.0),
                    (3.0, 3.0),
                ]
                .iter()
                .filter_map(|(dx, dy)| body.link_hit_at(bx + dx, by + dy))
                .map(|hit| inspect_link(&hit.href, None).unwrap().normalized_url)
                .collect();
                in_body.extend(near.iter().cloned());
                if let Some(hovered) = &app.hovered_link {
                    on_link += 1;
                    assert!(
                        near.contains(&hovered.normalized_url),
                        "{sender} ({x}, {y}) 悬停在 {}，正文该处是 {near:?}",
                        hovered.normalized_url
                    );
                    sensed.insert(hovered.normalized_url.clone());
                }
            }
        }
        assert_eq!(sensed, in_body, "{sender}：每个链接都应能悬停");
        assert!(on_link > 20, "应扫到链接：{sender} plain_text={plain_text}");
        assert!(frames * 4 < moves, "只在进出链接时重绘：{frames}/{moves}");
    }
}

#[test]
fn only_project_pages_open_without_confirmation() {
    for url in [
        GITHUB_REPO_URL,
        "https://github.com/dreamlonglll/mini-mail/releases/tag/v0.2.3",
        "https://myaccount.google.com/apppasswords",
        "https://mail.qq.com/",
        "https://mail.163.com/",
        "https://mail.126.com/",
        "https://account.microsoft.com/security",
    ] {
        assert!(is_builtin_url(url), "{url}");
    }
    for url in [
        "https://github.com/dreamlonglll/mini-mail-evil",
        "https://github.com/dreamlonglll/mini-mail/../../evil/repo",
        "https://github.com/",
        "https://mirror.example/dreamlonglll/mini-mail",
        "https://myaccount.google.com/apppasswords?next=https://evil.example",
        "https://myaccount.google.com/apppasswords/extra",
        "https://mail.qq.com/cgi-bin/loginpage",
    ] {
        let link = inspect_link(url, None).unwrap();
        assert!(!is_builtin_url(&link.normalized_url), "{url}");
    }

    // 邮件正文中的同一官方地址依然必须走二次确认，不能借内置白名单绕过。
    let mut app = MailApp::new(None, false, true);
    let mut target = cpui::Offscreen::new(400.0, 300.0, 1.0).unwrap();
    struct MailBodyLinkHarness(MailApp);
    impl App for MailBodyLinkHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let hit = mail_html::LinkHit {
                href: "https://myaccount.google.com/apppasswords".into(),
                text: "申请应用密码".into(),
            };
            self.0.follow_link(ui, &hit);
        }
    }
    let mut body_h = MailBodyLinkHarness(app);
    cpui::Context::new(cpui::Theme::light()).frame(&mut target, &mut body_h);
    assert!(
        body_h.0.pending_open.is_some(),
        "邮件正文里的外链即便与内置官方申请页同址也必须二次确认"
    );
    app = body_h.0;
    app.pending_open = None;

    // 更新弹窗里的地址来自网络，不在本项目页面下时也要确认。
    struct AppUrlHarness(MailApp);
    impl App for AppUrlHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.0.handle_update_dialog_action(
                ui,
                UpdateDialogAction::OpenUrl("https://mirror.example/release".into()),
            );
        }
    }
    let mut h = AppUrlHarness(app);
    cpui::Context::new(cpui::Theme::light()).frame(&mut target, &mut h);
    assert!(h.0.pending_open.is_some());
}

#[test]
fn dragging_from_link_selects_text_instead_of_opening() {
    let mut app = MailApp::new(None, false, true);
    let id = app
        .list
        .iter()
        .find(|m| m.from.as_ref().is_some_and(|a| a.short() == "韩梅梅"))
        .expect("演示收件箱应有韩梅梅的邮件")
        .id;
    app.select_message(id);
    let mut target = cpui::Offscreen::new(1240.0, 1000.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    for _ in 0..5 {
        ctx.frame(&mut target, &mut app);
    }
    let body = app.body_rect.expect("应已排版 HTML 正文");
    let areas = app.body.as_mut().unwrap().link_areas();
    let [x, y, w, h] = areas
        .iter()
        .find(|a| a.hit.href.contains("figma"))
        .expect("应有设计稿链接")
        .rects[0];
    let (left, mid) = (body.x + x + 4.0, body.y + y + h / 2.0);

    ctx.input.pointer = Some((left, mid));
    ctx.input.pressed = true;
    ctx.input.down = true;
    ctx.frame(&mut target, &mut app);
    ctx.input.pressed = false;
    ctx.input.pointer = Some((left + w - 8.0, mid));
    ctx.frame(&mut target, &mut app);
    ctx.input.down = false;
    ctx.input.released = true;
    ctx.frame(&mut target, &mut app);

    let selected = app.body.as_ref().and_then(BodyView::selected_text);
    assert!(
        selected.as_deref().is_some_and(|t| t.contains("figma")),
        "从链接上开始拖拽应能选中文字：{selected:?}"
    );
    assert!(app.pending_open.is_none(), "拖选链接文字不应弹出打开确认");
}

#[test]
fn long_error_banners_across_main_window_render_cleanly_at_standard_and_narrow_widths() {
    let mut app = MailApp::new(None, false, true);
    app.demo_mode = false;
    let acc_id = app.accounts[0].id;
    assert!(app.open_account_inbox(acc_id));
    app.vault_error = Some(
        "无法使用 Windows DPAPI 解密本地凭据主密钥（错误码 0x8009000B：Key not valid for use in specified state），请备份并重置后重新登录".into(),
    );
    app.account_states.insert(
        acc_id,
        AccountSyncState::Error(
            "IMAP 登录失败（请检查账号与授权码）：Login fail. Account is abnormal, please visit https://service.exmail.qq.com/cgi-bin/help?subtype=1&id=28&no=1000585".into(),
        ),
    );
    if let Some(second) = app.accounts.get(1) {
        app.account_states.insert(
            second.id,
            AccountSyncState::AuthFailed(
                "OAuth2 刷新令牌已过期（invalid_grant: Token has been expired or revoked），请重新在浏览器中授权".into(),
            ),
        );
    }
    app.failed_send = Some(FailedSend {
        subject: "季度项目复盘与下月排期同步（含最终附件版本）".into(),
        error: "SMTP 投递被服务器拒收：550 Mail content denied. https://service.mail.qq.com/cgi-bin/help?subtype=1&id=20022&no=1000726".into(),
        compose_snapshot: Box::new(ComposeState::default()),
        repair_server: None,
    });
    app.query = "after:2026-99-99-invalid-date-format-example".into();
    app.reload_list();

    for (w, h) in [(1240.0, 780.0), (860.0, 580.0)] {
        let mut target = cpui::Offscreen::new(w, h, 1.0).expect("创建离屏画布失败");
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        ctx.set_keymap(keymap());
        for _ in 0..4 {
            ctx.frame(&mut target, &mut app);
        }
    }
}

#[test]
fn sidebar_accounts_header_buttons_open_wizard_and_create_group_dialog() {
    let mut app = MailApp::new(None, false, true);
    app.reduced_motion = true;
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).expect("创建离屏画布失败");
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    let mut now = Instant::now();

    let step = |ctx: &mut cpui::Context,
                target: &mut cpui::Offscreen,
                app: &mut MailApp,
                now: &mut Instant| {
        *now += Duration::from_millis(16);
        ctx.input.time = Some(*now);
        ctx.frame(target, app);
    };
    let click_rect = |ctx: &mut cpui::Context,
                      target: &mut cpui::Offscreen,
                      app: &mut MailApp,
                      now: &mut Instant,
                      rect: cpui::Rect| {
        ctx.input.pointer = Some((rect.x + rect.w * 0.5, rect.y + rect.h * 0.5));
        ctx.input.pressed = true;
        ctx.input.down = true;
        step(ctx, target, app, now);
        ctx.input.pressed = false;
        ctx.input.down = false;
        ctx.input.released = true;
        step(ctx, target, app, now);
        ctx.input.released = false;
        step(ctx, target, app, now);
    };

    for _ in 0..4 {
        step(&mut ctx, &mut target, &mut app, &mut now);
    }

    let add_rect = app.sidebar_add_account_rect;
    let group_rect = app.sidebar_create_group_rect;
    let first_acc_rect = app
        .sidebar_account_rects
        .values()
        .min_by(|a, b| a.y.total_cmp(&b.y))
        .copied()
        .expect("应渲染侧栏账户行");

    assert!(
        add_rect.w > 16.0 && add_rect.h > 16.0 && group_rect.w > 16.0 && group_rect.h > 16.0,
        "Accounts 标题行应渲染添加账户与新建分组按钮：add={add_rect:?}, group={group_rect:?}"
    );
    assert!(
        add_rect.bottom() <= first_acc_rect.y + 1.0
            && group_rect.bottom() <= first_acc_rect.y + 1.0,
        "两个按钮应位于 Accounts 标题行（账户列表上方）：add={add_rect:?}, group={group_rect:?}, first_acc={first_acc_rect:?}"
    );
    assert!(
        add_rect.right() <= group_rect.x + 0.5
            && group_rect.right() <= app.sidebar_pane_rect.right() + 0.5,
        "按钮应左右排开且不超出侧栏右边界：add={add_rect:?}, group={group_rect:?}, pane={:?}",
        app.sidebar_pane_rect
    );

    // 点击「新建分组」按钮应打开新建分组弹窗。
    click_rect(&mut ctx, &mut target, &mut app, &mut now, group_rect);
    assert!(
        app.pending_create_group.is_some(),
        "点击 Accounts 行的新建分组按钮应打开新建分组弹窗"
    );
    ctx.input.keys.push(cpui::Key::Escape);
    step(&mut ctx, &mut target, &mut app, &mut now);
    step(&mut ctx, &mut target, &mut app, &mut now);

    // 点击「添加账户」按钮应打开添加账户向导。
    click_rect(&mut ctx, &mut target, &mut app, &mut now, add_rect);
    assert!(
        app.wizard.is_open(),
        "点击 Accounts 行的添加账户按钮应打开添加邮箱向导"
    );
}

#[test]
fn calendar_workspace_views_render_cleanly_and_settle_to_zero_idle_repaints() {
    use crate::calendar_ui::CalendarViewMode;
    let mut app = MailApp::new(None, false, true);
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());

    // 切换到日历模式并依次遍历月 / 周 / 日 / 日程列表 4 大视图。
    app.set_workspace_mode(WorkspaceMode::Calendar, true);
    assert_eq!(app.workspace_mode, WorkspaceMode::Calendar);
    assert!(
        app.calendar_ui.calendars.len() >= 2,
        "演示模式应预置多本日历"
    );

    let mut now = Instant::now();
    for mode in CalendarViewMode::ALL {
        app.calendar_ui.set_view(mode, true);
        for _ in 0..30 {
            let _ = step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
        }
        let out = step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
        assert!(
            !out.repaint,
            "日历 {mode:?} 视图静止后空闲帧不应继续请求重绘"
        );
    }

    // 演示数据应能展开出今天的日程，并可打开详情抽屉。
    app.calendar_ui.set_view(CalendarViewMode::Agenda, true);
    app.calendar_ui.ensure_occurrences_loaded(&app.store);
    assert!(
        !app.calendar_ui.occurrences.is_empty(),
        "日历视图应加载出演示日程实例"
    );
    let first_eid = app.calendar_ui.occurrences[0].event_id;
    app.open_calendar_event(first_eid, None);
    for _ in 0..25 {
        let _ = step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    assert!(app.calendar_ui.selected_event_detail.is_some());
    let detail_idle = step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    assert!(
        !detail_idle.repaint,
        "日程详情抽屉展开落定后空闲帧不应继续请求重绘"
    );

    // 键盘快捷键 Ctrl+1 / Ctrl+2 应瞬切工作区且零动效延迟。
    ctx.input.shortcuts.push(cpui::Shortcut::command('1'));
    let _ = step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    assert_eq!(app.workspace_mode, WorkspaceMode::Mail);
    ctx.input.shortcuts.push(cpui::Shortcut::command('2'));
    let _ = step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    assert_eq!(app.workspace_mode, WorkspaceMode::Calendar);
}

#[test]
fn demo_ics_invite_detects_conflict_and_rsvp_persists_to_calendar() {
    use mail_core::calendar::model::ParticipationStatus;
    let mut app = MailApp::new(None, false, true);
    // 切换到第二个演示账户（Gmail）收件箱找到会议邀请邮件。
    let gmail_id = app.accounts[1].id;
    let gmail_inbox = app
        .folders_of(gmail_id)
        .into_iter()
        .find(|f| f.role == FolderRole::Inbox)
        .unwrap()
        .id;
    app.select_folder(gmail_inbox);
    let invite_msg = app
        .list
        .iter()
        .find(|m| m.subject.contains("Q4 客户端路线图"))
        .expect("演示 Gmail 收件箱应包含会议邀请邮件")
        .clone();
    app.select_message(invite_msg.id);
    app.ensure_opened_cache(invite_msg.id);

    let snap = app
        .opened_cache
        .as_ref()
        .and_then(|c| c.calendar_invite.clone())
        .expect("打开带 .ics 附件的邮件应解析出会议邀请快照");
    assert_eq!(snap.invite.event.title, "Q4 客户端路线图与发版评审");
    assert!(
        !snap.conflicts.is_empty(),
        "15:30 邀请应自动检测出与今天 15:00 本地日程的时间冲突"
    );

    // 渲染阅读区并模拟点击接受（直接调用业务处理验证落库与刷新）。
    struct InviteRsvpHarness {
        app: MailApp,
        msg: MessageSummary,
        invite: mail_core::calendar::model::CalendarInvite,
        done: bool,
    }
    impl App for InviteRsvpHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.app.main_window(ui);
            if !self.done {
                self.done = true;
                self.app.respond_to_calendar_invite(
                    ui,
                    &self.msg,
                    &self.invite,
                    Some(ParticipationStatus::Accepted),
                );
            }
        }
    }
    let mut h = InviteRsvpHarness {
        app,
        msg: invite_msg,
        invite: snap.invite,
        done: false,
    };
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    ctx.frame(&mut target, &mut h);

    let saved = h
        .app
        .store
        .find_calendar_event_by_uid("demo-invite-q4-review@example.com")
        .unwrap()
        .expect("接受邀请后日程应已写入本地日历");
    assert_eq!(saved.my_status, ParticipationStatus::Accepted);
    assert_eq!(saved.source_message_id, Some(h.msg.id));
}

#[test]
fn calendar_reminder_popup_renders_and_supports_snooze() {
    use mail_core::calendar::model::DueReminder;
    let mut app = MailApp::new(None, false, true);
    let now = chrono::Utc::now().timestamp();
    let rem = DueReminder {
        event_id: 1,
        calendar_id: 1,
        occurrence_start: now + 900,
        occurrence_end: now + 4500,
        fire_at: now,
        title: "产品路线图评审".into(),
        location: "3楼会议室".into(),
        meeting_url: Some("https://meeting.tencent.com/dm/demo".into()),
        calendar_name: "我的日程".into(),
        color: 0x2563EB,
        all_day: false,
        reminder_mins: 15,
    };
    app.notify_calendar_reminder(&rem);
    assert!(!app.notify_popup.is_empty(), "日程提醒应推入自定义通知弹窗");

    struct PopupRenderHarness(MailApp);
    impl App for PopupRenderHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.0.render_notify_popup(ui);
        }
    }
    let mut h = PopupRenderHarness(app);
    let mut target = cpui::Offscreen::new(400.0, 220.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    for _ in 0..3 {
        ctx.frame(&mut target, &mut h);
    }

    // 「入会」是动作栏最右侧的按钮：从右向左、从下向上找到它，途中不会先碰到其他按钮。
    'find: for x in (100..390).rev().step_by(12) {
        for y in (90..150).rev().step_by(8) {
            click_at(&mut ctx, &mut target, &mut h, (x as f32, y as f32));
            if h.0.pending_external_link.is_some() || h.0.pending_open_main {
                break 'find;
            }
        }
    }
    assert_eq!(
        h.0.pending_external_link.as_deref(),
        Some("https://meeting.tencent.com/dm/demo"),
        "点击「入会」应交给主窗口确认，而不是直接打开浏览器"
    );
    assert!(h.0.pending_open_main, "应唤起主窗口展示确认弹窗");

    let mut app = h.0;
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    ctx.frame(&mut target, &mut app);
    assert!(app.pending_external_link.is_none());
    let pending = app.pending_open.as_ref().expect("会议链接必须先弹出确认");
    let OpenTarget::Link(link) = &pending.target else {
        panic!("应是链接目标：{:?}", pending.target);
    };
    assert_eq!(link.normalized_url, "https://meeting.tencent.com/dm/demo");
}

/// 当前帧无障碍树里是否有这个名字的按钮。
fn has_button(ctx: &cpui::Context, label: &str) -> bool {
    ctx.accessibility()
        .nodes
        .iter()
        .any(|(_, n)| n.role() == Role::Button && n.label() == Some(label))
}

/// 打开演示 Gmail 收件箱里的会议邀请邮件，返回渲染到静止的应用。
fn open_demo_invite(
    ctx: &mut cpui::Context,
    target: &mut cpui::Offscreen,
    now: &mut Instant,
) -> MailApp {
    let mut app = MailApp::new(None, false, true);
    let gmail_id = app.accounts[1].id;
    let gmail_inbox = app
        .folders_of(gmail_id)
        .into_iter()
        .find(|f| f.role == FolderRole::Inbox)
        .unwrap()
        .id;
    app.select_folder(gmail_inbox);
    let msg_id = app
        .list
        .iter()
        .find(|m| m.subject.contains("Q4 客户端路线图"))
        .expect("演示 Gmail 收件箱应包含会议邀请邮件")
        .id;
    app.select_message(msg_id);
    for _ in 0..40 {
        let _ = step_frame(ctx, target, &mut app, now, 16);
    }
    app
}

fn click_button_at(
    ctx: &mut cpui::Context,
    target: &mut cpui::Offscreen,
    app: &mut MailApp,
    now: &mut Instant,
    pos: (f32, f32),
) {
    click_at(ctx, target, app, pos);
    for _ in 0..40 {
        let _ = step_frame(ctx, target, app, now, 16);
    }
}

fn click_button(
    ctx: &mut cpui::Context,
    target: &mut cpui::Offscreen,
    app: &mut MailApp,
    now: &mut Instant,
    label: &str,
) {
    let pos = find_button_center(ctx, label);
    click_button_at(ctx, target, app, now, pos);
}

#[test]
fn invite_card_collapses_rsvp_buttons_after_responding() {
    use mail_core::calendar::model::ParticipationStatus;
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    let mut now = Instant::now();
    let mut app = open_demo_invite(&mut ctx, &mut target, &mut now);
    let status = |app: &MailApp| {
        app.opened_cache
            .as_ref()
            .and_then(|c| c.calendar_invite.as_ref())
            .and_then(|s| s.saved_status)
    };

    for label in ["接受", "暂定", "拒绝"] {
        assert!(has_button(&ctx, label), "未应答时应展示「{label}」按钮");
    }
    assert!(!has_button(&ctx, "更改回复"));

    // 双击「接受」：第二下不能落到任何会再次发信或重新展开的按钮上。
    let accept = find_button_center(&ctx, "接受");
    click_at(&mut ctx, &mut target, &mut app, accept);
    click_button_at(&mut ctx, &mut target, &mut app, &mut now, accept);
    assert_eq!(status(&app), Some(ParticipationStatus::Accepted));
    for label in ["接受", "暂定", "拒绝"] {
        assert!(!has_button(&ctx, label), "应答后不应再展示「{label}」按钮");
    }

    // 主动点「更改回复」才重新展开，选完再次收起。
    click_button(&mut ctx, &mut target, &mut app, &mut now, "更改回复");
    assert!(has_button(&ctx, "接受") && has_button(&ctx, "拒绝"));
    click_button(&mut ctx, &mut target, &mut app, &mut now, "拒绝");
    assert_eq!(status(&app), Some(ParticipationStatus::Declined));
    assert!(!has_button(&ctx, "接受") && has_button(&ctx, "更改回复"));
}

#[test]
fn saving_invite_without_reply_keeps_rsvp_buttons() {
    use mail_core::calendar::model::ParticipationStatus;
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    let mut now = Instant::now();
    let mut app = open_demo_invite(&mut ctx, &mut target, &mut now);

    click_button(&mut ctx, &mut target, &mut app, &mut now, "仅加入日历");
    let saved = app
        .store
        .find_calendar_event_by_uid("demo-invite-q4-review@example.com")
        .unwrap()
        .expect("仅加入日历也应写入本地日历");
    assert_eq!(
        saved.my_status,
        ParticipationStatus::NeedsAction,
        "没有回复组织者，不能记成已接受"
    );
    assert!(
        has_button(&ctx, "接受") && has_button(&ctx, "拒绝"),
        "没有回复组织者时仍应能应答"
    );
}

#[test]
fn event_detail_drawer_wraps_long_unbroken_text() {
    let mut app = MailApp::new(None, false, true);
    app.set_workspace_mode(WorkspaceMode::Calendar, true);
    app.calendar_ui.ensure_occurrences_loaded(&app.store);
    let eid = app.calendar_ui.occurrences[0].event_id;

    // Teams / Zoom 邀请正文的典型形态：整行下划线分隔符和超长链接，中间没有可断行的位置。
    let long_url = format!("https://example.com/{}", "a1B2c3".repeat(40));
    let description = format!(
        "Hi All，本周升级例会照常进行，请各位提前准备好各自模块的进度与风险说明。\n{}\n{long_url}",
        "_".repeat(80)
    );
    let mut event = app.store.calendar_event(eid).unwrap().unwrap();
    event.title = "T".repeat(80);
    event.location = long_url.clone();
    event.description = description.clone();
    app.store.upsert_calendar_event(&event, false).unwrap();
    app.open_calendar_event(eid, None);

    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    let mut now = Instant::now();
    for _ in 0..40 {
        let _ = step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }

    let tree = ctx.accessibility();
    for text in [&"T".repeat(80), &long_url, &description] {
        let head: String = text.chars().take(24).collect();
        let b = tree
            .nodes
            .iter()
            .map(|(_, n)| n)
            .find(|n| n.role() == Role::Label && n.value() == Some(text.as_str()))
            .and_then(|n| n.bounds())
            .unwrap_or_else(|| panic!("详情抽屉里应渲染「{head}…」"));
        assert!(
            b.x1 <= 1240.0 - 14.0 + 0.5,
            "「{head}…」应在抽屉内折行，而不是伸出右边界：{b:?}"
        );
    }
}

fn sent_message(subject: &str, to: Vec<Address>, cc: Vec<Address>) -> MessageSummary {
    MessageSummary {
        id: 7,
        account_id: 3,
        folder_id: 9,
        uid: 1,
        message_id: Some("sent-7@ex.com".into()),
        subject: subject.into(),
        from: Some(Address::new("李雷", "lilei@qq.com")),
        reply_to: vec![],
        to,
        cc,
        date: 1_765_700_000,
        preview: String::new(),
        flags: mail_core::model::Flags::default(),
        has_attachments: true,
        size: 1024,
        in_reply_to: Some("parent@ex.com".into()),
        references: Some("<root@ex.com> <parent@ex.com>".into()),
        sender_auth_aligned: true,
        sender_auth_failed: false,
    }
}

#[test]
fn copy_draft_copies_recipients_subject_body_and_attachments_as_new_mail() {
    let msg = sent_message(
        "Re: 第 50 周项目周报",
        vec![
            Address::new("韩梅梅", "hanmeimei@example.com"),
            Address::new("Li, Lei", "li@example.com"),
        ],
        vec![Address::new("", "cc@example.com")],
    );
    let body = mail_core::model::MessageBody {
        text: Some("各位好，\r\n\r\n- 第一项\r\n- 第二项\r\n\r\n".into()),
        html: Some("<p>各位好</p><ul><li>第一项</li></ul>".into()),
        attachments: vec![],
    };
    let bcc = vec![Address::new("项目归档", "archive@example.com")];
    let att = OutgoingAttachment {
        filename: "周报.pdf".into(),
        mime_type: "application/pdf".into(),
        data: b"%PDF-1.4".to_vec(),
        content_id: None,
    };
    let draft = copy_draft(&msg, &body, &bcc, vec![att.clone()]);

    assert_eq!(draft.account_id, Some(3));
    let to = mail_core::smtp::parse_recipient_input(&draft.to.to_raw()).unwrap();
    assert_eq!(
        to,
        vec![
            Address::new("韩梅梅", "hanmeimei@example.com"),
            Address::new("Li, Lei", "li@example.com"),
        ],
        "名字带逗号的地址不能被拆成两个"
    );
    let cc = mail_core::smtp::parse_recipient_input(&draft.cc.to_raw()).unwrap();
    assert_eq!(cc, vec![Address::new("", "cc@example.com")]);
    let bcc_back = mail_core::smtp::parse_recipient_input(&draft.bcc.to_raw()).unwrap();
    assert_eq!(bcc_back, bcc);
    assert!(draft.show_cc_bcc, "有抄送或密送时要展开抄送/密送行");
    assert_eq!(
        draft.subject, "Re: 第 50 周项目周报",
        "主题原样照搬，不加前缀"
    );
    assert_eq!(
        draft.body, "各位好，\n\n- 第一项\n- 第二项",
        "优先用 text/plain 部分，统一换行并去掉末尾空白"
    );
    assert_eq!(draft.format, mail_core::model::ComposeFormat::Plain);
    assert_eq!(draft.attachments, vec![att]);
    assert!(draft.quoted_html.is_none() && !draft.preserve_html_quote);
    assert!(
        draft.in_reply_to.is_none() && draft.references.is_none(),
        "复制出来的是新邮件，不能挂到原会话上"
    );
    assert!(draft.reply_to_message.is_none());
    assert!(draft.draft_id.is_none());
    assert!(!draft.is_dirty(), "刚复制出来的内容不算未保存改动");

    // 没有 text/plain 时从 HTML 提取文字。
    let html_only = mail_core::model::MessageBody {
        text: None,
        html: Some("<p>只有 HTML 的正文</p>".into()),
        attachments: vec![],
    };
    let draft = copy_draft(&msg, &html_only, &[], vec![]);
    assert_eq!(draft.body, "只有 HTML 的正文");
    assert!(draft.bcc.is_empty());
    assert!(draft.show_cc_bcc, "仍有抄送");

    // 只有收件人时不展开抄送/密送行，焦点落在正文。
    let only_to = sent_message("周报", vec![Address::new("", "a@example.com")], vec![]);
    let draft = copy_draft(&only_to, &html_only, &[], vec![]);
    assert!(!draft.show_cc_bcc);
    assert_eq!(draft.initial_focus, ComposeFocus::Body);
}

fn menu_item_center(ctx: &cpui::Context, label: &str) -> Option<(f32, f32)> {
    let tree = ctx.accessibility();
    let node = tree
        .nodes
        .iter()
        .map(|(_, n)| n)
        .find(|n| n.role() == Role::MenuItem && n.label() == Some(label))?;
    let b = node.bounds()?;
    Some((((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32))
}

fn has_menu_item(ctx: &cpui::Context, label: &str) -> bool {
    let tree = ctx.accessibility();
    tree.nodes
        .iter()
        .any(|(_, n)| n.role() == Role::MenuItem && n.label() == Some(label))
}

/// 在邮件行上右键：移入、按下右键、松开，再等菜单淡入。
fn right_click_row(
    ctx: &mut cpui::Context,
    target: &mut cpui::Offscreen,
    app: &mut MailApp,
    now: &mut Instant,
    id: MessageId,
) {
    let rect = *app
        .list_row_rects
        .get(&id)
        .unwrap_or_else(|| panic!("邮件 {id} 应可见"));
    ctx.input.pointer = Some((rect.x + rect.w * 0.35, rect.y + rect.h * 0.5));
    step_frame(ctx, target, app, now, 16);
    ctx.input.secondary = true;
    step_frame(ctx, target, app, now, 16);
    for _ in 0..15 {
        step_frame(ctx, target, app, now, 16);
    }
}

fn qq_folder(app: &MailApp, role: FolderRole) -> FolderId {
    let qq = app
        .accounts
        .iter()
        .find(|a| a.email == "lilei@qq.com")
        .expect("演示应有 QQ 账户")
        .id;
    app.folders_of(qq)
        .into_iter()
        .find(|f| f.role == role)
        .unwrap_or_else(|| panic!("QQ 账户应有 {role:?}"))
        .id
}

#[test]
fn sent_row_context_menu_copies_message_into_compose() {
    let mut app = MailApp::new(None, false, true);
    app.reduced_motion = true;
    app.select_folder(qq_folder(&app, FolderRole::Sent));
    let weekly = app
        .list
        .iter()
        .find(|m| m.subject == "第 50 周项目周报")
        .expect("演示已发送里应有周报")
        .clone();

    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    let mut now = Instant::now();
    for _ in 0..20 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }

    right_click_row(&mut ctx, &mut target, &mut app, &mut now, weekly.id);
    let pos = menu_item_center(&ctx, "复制到写信").expect("已发送邮件的右键菜单应有「复制到写信」");
    ctx.input.pointer = Some(pos);
    step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    ctx.input.pressed = true;
    ctx.input.down = true;
    step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    ctx.input.down = false;
    ctx.input.released = true;
    step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    for _ in 0..5 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }

    assert!(app.compose_open, "点「复制到写信」后应打开写信窗口");
    let c = &app.compose;
    assert_eq!(c.account_id, Some(weekly.account_id));
    assert_eq!(
        mail_core::smtp::parse_recipient_input(&c.to.to_raw()).unwrap(),
        vec![
            Address::new("韩梅梅", "hanmeimei@example.com"),
            Address::new("张伟", "zhangwei@example.com"),
        ]
    );
    assert_eq!(
        mail_core::smtp::parse_recipient_input(&c.cc.to_raw()).unwrap(),
        vec![Address::new("王芳", "wangfang@example.com")]
    );
    assert_eq!(
        mail_core::smtp::parse_recipient_input(&c.bcc.to_raw()).unwrap(),
        vec![Address::new("项目归档", "archive@example.com")],
        "本机发出时记下的密送应带上"
    );
    assert_eq!(c.subject, "第 50 周项目周报");
    assert!(c.body.starts_with("各位好，\n\n本周进展："));
    assert!(c.body.ends_with("-- \n李雷"));
    assert_eq!(c.format, mail_core::model::ComposeFormat::Plain);
    assert_eq!(c.attachments.len(), 1);
    assert_eq!(c.attachments[0].filename, "第50周项目周报.pdf");
    assert!(c.attachments[0].data.starts_with(b"%PDF"));
    assert!(c.in_reply_to.is_none() && c.reply_to_message.is_none());
}

#[test]
fn copy_to_compose_only_offered_for_sent_messages() {
    let mut app = MailApp::new(None, false, true);
    app.reduced_motion = true;
    app.select_folder(qq_folder(&app, FolderRole::Inbox));
    let inbox_msg = app
        .list
        .iter()
        .find(|m| !m.flags.draft)
        .expect("收件箱应有邮件")
        .id;

    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    let mut now = Instant::now();
    for _ in 0..20 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    right_click_row(&mut ctx, &mut target, &mut app, &mut now, inbox_msg);
    assert!(has_menu_item(&ctx, "转发"), "右键菜单应已打开");
    assert!(
        !has_menu_item(&ctx, "复制到写信"),
        "收件箱邮件不应出现「复制到写信」"
    );
}

#[test]
fn pending_copy_to_compose_opens_after_body_arrives_or_reports_failure() {
    let mut app = MailApp::new(None, false, true);
    app.select_folder(qq_folder(&app, FolderRole::Sent));
    let weekly = app
        .list
        .iter()
        .find(|m| m.subject == "第 50 周项目周报")
        .unwrap()
        .id;
    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());

    // 正文还在下载：继续等，不打开写信窗口。
    app.pending_copy_to_compose = Some(weekly);
    app.loading_bodies.insert(weekly);
    ctx.frame(&mut target, &mut app);
    assert_eq!(app.pending_copy_to_compose, Some(weekly));
    assert!(!app.compose_open);

    // 下载失败：放弃并提示。
    app.loading_bodies.remove(&weekly);
    app.body_errors.insert(weekly, "连接超时".into());
    ctx.frame(&mut target, &mut app);
    assert!(app.pending_copy_to_compose.is_none());
    assert!(!app.compose_open);

    // 正文到了：打开写信窗口并带上全部内容。
    app.body_errors.clear();
    app.pending_copy_to_compose = Some(weekly);
    ctx.frame(&mut target, &mut app);
    assert!(app.pending_copy_to_compose.is_none());
    assert!(app.compose_open);
    assert_eq!(app.compose.subject, "第 50 周项目周报");
    assert!(!app.compose.bcc.is_empty());
    assert_eq!(app.compose.attachments.len(), 1);
}

#[test]
fn reader_more_menu_offers_copy_to_compose_for_sent_only() {
    for (role, expected) in [(FolderRole::Sent, true), (FolderRole::Inbox, false)] {
        let mut app = MailApp::new(None, false, true);
        app.reduced_motion = true;
        app.select_folder(qq_folder(&app, role));
        let id = app.list.iter().find(|m| !m.flags.draft).unwrap().id;
        app.select_message(id);

        let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        ctx.set_keymap(keymap());
        let mut now = Instant::now();
        for _ in 0..10 {
            step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
        }
        click_filter_button(&mut ctx, &mut target, &mut app, &mut now, "更多操作");
        for _ in 0..10 {
            step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
        }
        assert!(
            has_menu_item(&ctx, "复制正文纯文本"),
            "{role:?}: 更多菜单应已打开"
        );
        assert_eq!(
            has_menu_item(&ctx, "复制到写信"),
            expected,
            "{role:?}: 只有已发送邮件提供「复制到写信」"
        );
        if expected {
            let pos = menu_item_center(&ctx, "复制到写信").unwrap();
            ctx.input.pointer = Some(pos);
            step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
            ctx.input.pressed = true;
            ctx.input.down = true;
            step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
            ctx.input.down = false;
            ctx.input.released = true;
            step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
            assert!(app.compose_open);
            assert_eq!(app.compose.subject, app.message_by_id(id).unwrap().subject);
        }
    }
}

#[test]
fn account_unread_badge_only_counts_inbox_and_custom_folders() {
    let mut app = MailApp::new(None, false, true);
    let acc_id = app.accounts[0].id;
    let folders = app
        .folders_of(acc_id)
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    let inbox_id = folders
        .iter()
        .find(|f| f.role == FolderRole::Inbox)
        .unwrap()
        .id;
    let custom_id = folders
        .iter()
        .find(|f| f.role == FolderRole::Other)
        .unwrap()
        .id;
    let archive_id = folders
        .iter()
        .find(|f| f.role == FolderRole::Archive)
        .unwrap()
        .id;
    let sent_id = folders
        .iter()
        .find(|f| f.role == FolderRole::Sent)
        .unwrap()
        .id;
    let all_id = app
        .store
        .create_folder(acc_id, "[Gmail]/All Mail", Some('/'), FolderRole::All)
        .unwrap()
        .id;
    let imp_id = app
        .store
        .create_folder(
            acc_id,
            "[Gmail]/Important",
            Some('/'),
            FolderRole::Important,
        )
        .unwrap()
        .id;
    let flagged_id = app
        .store
        .create_folder(acc_id, "[Gmail]/Starred", Some('/'), FolderRole::Flagged)
        .unwrap()
        .id;

    // 给非待办/虚拟视图目录注入未读数，验证它们不会计入左侧账户角标。
    app.store
        .update_folder_remote_counts(archive_id, 10, 4)
        .unwrap();
    app.store
        .update_folder_remote_counts(sent_id, 10, 3)
        .unwrap();
    app.store
        .update_folder_remote_counts(all_id, 100, 99)
        .unwrap();
    app.store
        .update_folder_remote_counts(imp_id, 20, 12)
        .unwrap();
    app.store
        .update_folder_remote_counts(flagged_id, 5, 5)
        .unwrap();
    app.store
        .update_folder_remote_counts(custom_id, 8, 2)
        .unwrap();
    app.refresh_folders_and_unread();

    let inbox_unread = app.folder_by_id(inbox_id).unwrap().unread;
    let custom_unread = app.folder_by_id(custom_id).unwrap().unread;
    assert_eq!(custom_unread, 2);
    assert_eq!(
        app.account_unread_count(acc_id),
        inbox_unread + custom_unread,
        "账户角标应仅统计收件箱与自定义文件夹，排除归档/已发送/所有邮件/重要/星标等目录"
    );

    // 将一封收件箱未读邮件移入归档后，账户角标应同步扣减 1。
    let unseen_id = app
        .store
        .list_messages(inbox_id, "")
        .unwrap()
        .into_iter()
        .find(|m| !m.flags.seen)
        .unwrap()
        .id;
    let before = app.account_unread_count(acc_id);
    app.store.move_message(unseen_id, archive_id).unwrap();
    app.refresh_folders_and_unread();
    assert_eq!(
        app.account_unread_count(acc_id),
        before - 1,
        "未读邮件移入归档后，左侧账户角标应立即减少"
    );
}

#[test]
fn list_header_mark_all_seen_visible_for_paginated_and_unsynced_unread() {
    let mut app = MailApp::new(None, false, true);
    app.reduced_motion = true;
    let acc_id = app.accounts[0].id;
    let custom_id = app
        .store
        .create_folder(acc_id, "远端未同步目录", Some('/'), FolderRole::Other)
        .unwrap()
        .id;
    // 本地 0 封邮件，但通过 STATUS 获知远端有 4 封未读。
    app.store
        .update_folder_remote_counts(custom_id, 4, 4)
        .unwrap();
    app.refresh_folders_and_unread();
    app.select_folder(custom_id);
    assert!(app.list.is_empty());

    let mut target = cpui::Offscreen::new(1240.0, 780.0, 1.0).unwrap();
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    ctx.set_keymap(keymap());
    let mut now = Instant::now();
    for _ in 0..5 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    assert!(
        has_button(&ctx, "全部标为已读"),
        "即使本地列表为空，只要文件夹存在远端未读数，列表头也应显示「全部标为已读」"
    );
    click_button(&mut ctx, &mut target, &mut app, &mut now, "全部标为已读");
    for _ in 0..5 {
        step_frame(&mut ctx, &mut target, &mut app, &mut now, 16);
    }
    assert_eq!(
        app.folder_by_id(custom_id).unwrap().unread,
        0,
        "点击「全部标为已读」应清零未同步文件夹的未读数"
    );
    assert!(
        !has_button(&ctx, "全部标为已读"),
        "未读清零后列表头「全部标为已读」按钮应隐藏"
    );
}

// ---------------------------------------------------------------------------
// 经邮件服务器收发：向导配对与选择账户、设置页服务器管理、侧栏重新配对、发信与图片走向
// ---------------------------------------------------------------------------

/// 用无障碍动作驱动离屏界面，与 e2e 的 UIA 一样只点按钮 / 菜单项 / 复选框、填文本框，不靠坐标。
struct AxDriver {
    ctx: cpui::Context,
    target: cpui::Offscreen,
    now: Instant,
}

impl AxDriver {
    fn new(width: f32, height: f32) -> AxDriver {
        let target = cpui::Offscreen::new(width, height, 1.0).expect("创建离屏画布失败");
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        ctx.set_keymap(keymap());
        AxDriver {
            ctx,
            target,
            now: Instant::now(),
        }
    }

    fn frames(&mut self, app: &mut impl App, n: usize) {
        for _ in 0..n {
            self.now += Duration::from_millis(16);
            self.ctx.input.time = Some(self.now);
            self.ctx.frame(&mut self.target, app);
        }
    }

    fn node(
        &self,
        role: Role,
        label: &str,
    ) -> Option<(cpui::accesskit::NodeId, cpui::accesskit::Node)> {
        self.ctx
            .accessibility()
            .nodes
            .into_iter()
            .find(|(_, n)| n.role() == role && n.label() == Some(label))
    }

    fn has(&self, role: Role, label: &str) -> bool {
        self.node(role, label).is_some()
    }

    fn expect_node(&self, role: Role, label: &str) -> cpui::accesskit::Node {
        self.node(role, label)
            .unwrap_or_else(|| panic!("无障碍树里没有 {role:?}「{label}」"))
            .1
    }

    fn is_disabled(&self, role: Role, label: &str) -> bool {
        self.expect_node(role, label).is_disabled()
    }

    fn is_checked(&self, label: &str) -> bool {
        self.expect_node(Role::CheckBox, label).toggled() == Some(cpui::accesskit::Toggled::True)
    }

    fn value(&self, role: Role, label: &str) -> String {
        self.expect_node(role, label)
            .value()
            .unwrap_or_default()
            .to_owned()
    }

    /// 任一节点的名称、值或描述里含有这段文字。
    fn has_text(&self, needle: &str) -> bool {
        self.ctx.accessibility().nodes.iter().any(|(_, n)| {
            [n.label(), n.value(), n.description()]
                .into_iter()
                .flatten()
                .any(|s| s.contains(needle))
        })
    }

    /// 发一个无障碍动作，返回控件是否接受（禁用的控件不接受）。
    fn try_act(
        &mut self,
        role: Role,
        label: &str,
        action: cpui::accesskit::Action,
        value: Option<&str>,
    ) -> bool {
        let (id, _) = self
            .node(role, label)
            .unwrap_or_else(|| panic!("无障碍树里没有 {role:?}「{label}」"));
        self.ctx
            .accessibility_action(cpui::accesskit::ActionRequest {
                action,
                target_tree: cpui::accesskit::TreeId::ROOT,
                target_node: id,
                data: value.map(|v| cpui::accesskit::ActionData::Value(v.into())),
            })
    }

    fn click(&mut self, app: &mut impl App, role: Role, label: &str) {
        assert!(
            self.try_act(role, label, cpui::accesskit::Action::Click, None),
            "{role:?}「{label}」不接受点击（可能已禁用）"
        );
        self.frames(app, 20);
    }

    fn button(&mut self, app: &mut impl App, label: &str) {
        self.click(app, Role::Button, label);
    }

    fn set_text(&mut self, app: &mut impl App, label: &str, value: &str) {
        assert!(
            self.try_act(
                Role::TextInput,
                label,
                cpui::accesskit::Action::SetValue,
                Some(value)
            ),
            "文本框「{label}」不接受填写"
        );
        self.frames(app, 3);
    }
}

/// 模拟后台配对线程已把服务器写进库、令牌存进凭据文件。
fn store_paired_server(app: &mut MailApp, name: &str, base_url: &str) -> MailServer {
    let server = app
        .store
        .add_mail_server(&MailServer {
            id: 0,
            name: name.into(),
            base_url: base_url.into(),
            tls_pin: Some(format!("sha256:{}", "ab".repeat(32))),
            device_id: "device-test".into(),
            server_epoch: "epoch-test".into(),
            change_cursor: 0,
            sort_order: 0,
            created_at: 0,
        })
        .unwrap();
    app.vault
        .set_server_token(server.id, "test-device-token".into())
        .unwrap();
    server
}

fn open_relay_wizard(ax: &mut AxDriver, app: &mut MailApp) {
    ax.frames(app, 3);
    ax.button(app, "添加账户");
    assert!(app.wizard.is_open(), "点击侧栏「添加账户」应打开向导");
    ax.button(app, "连接邮件服务器");
    assert_eq!(
        app.wizard.relay_step_for_test(),
        Some(0),
        "点击「连接邮件服务器」应进入配对页"
    );
}

#[test]
fn relay_wizard_pairs_lists_accounts_and_adds_checked_ones() {
    use super::relay_glue::{PairedServer, RelayJob, RelayJobResult};
    use crate::relay_ui::remote_info_for_test;
    use mail_core::relay::setup::{add_relay_accounts, annotate_remote_accounts};

    let mut app = MailApp::new(None, false, true);
    app.reduced_motion = true;
    let direct_email = app.accounts[0].email.clone();
    let mut ax = AxDriver::new(1240.0, 780.0);
    open_relay_wizard(&mut ax, &mut app);
    assert!(ax.has(Role::TextInput, "配对链接"));
    // 设备名以服务器上 `pair --name` 指定的为准，本机名字只在留空时才用：不能再说「会以本机名称登记」。
    let own_name = crate::platform::device_name();
    assert!(ax.has_text(&format!(
        "本机在服务器上的设备名，以生成配对码时 --name 指定的为准；留空时登记为「{own_name}」。"
    )));
    assert!(!ax.has_text("的名称登记到服务器"));

    ax.set_text(
        &mut app,
        "配对链接",
        "minimail://pair?url=https://relay.example.test:8443&code=ABCD-1234",
    );
    ax.button(&mut app, "开始配对");
    let request = match app.relay_jobs.requested.as_slice() {
        [
            RelayJob::Pair {
                request,
                link,
                device_name,
            },
        ] => {
            assert_eq!(link.base_url, "https://relay.example.test:8443");
            assert_eq!(link.code, "ABCD-1234");
            assert_eq!(*device_name, crate::platform::device_name());
            *request
        }
        other => panic!("应发出一个配对请求：{other:?}"),
    };
    assert!(
        ax.has(Role::Button, "正在配对…"),
        "配对进行中按钮应显示进度"
    );

    // 后台线程完成配对，接着读回服务器上的账户：两个可添加，一个与本机直连账户同邮箱。
    let server = store_paired_server(&mut app, "家里的服务器", "https://relay.example.test:8443");
    let remote = annotate_remote_accounts(
        &app.store,
        server.id,
        vec![
            remote_info_for_test(101, "alice@example.test"),
            remote_info_for_test(102, "bob@example.test"),
            remote_info_for_test(103, &direct_email),
        ],
    )
    .unwrap();
    app.relay_jobs.inject(RelayJobResult::Paired {
        request,
        result: Ok(PairedServer {
            server: server.clone(),
            accounts: Ok(remote),
        }),
    });
    ax.frames(&mut app, 20);

    assert_eq!(
        app.wizard.relay_step_for_test(),
        Some(1),
        "配对成功应进入选择账户"
    );
    assert!(
        app.mail_servers.iter().any(|s| s.id == server.id),
        "配对成功后应刷新服务器列表"
    );
    assert!(ax.has_text("家里的服务器"));
    assert!(ax.has(Role::CheckBox, "选择账户 alice@example.test"));
    assert!(!ax.is_checked("选择账户 alice@example.test"), "默认不勾选");
    let locked = format!("选择账户 {direct_email}");
    assert!(
        ax.is_disabled(Role::CheckBox, &locked),
        "同邮箱已作为直连账户的行不能勾选"
    );
    assert!(ax.has_text("本机已有同一邮箱的直连账户"));
    assert!(ax.has(Role::Button, "全选"));
    assert!(
        ax.is_disabled(Role::Button, "添加所选账户"),
        "没有勾选时不能添加"
    );
    assert!(
        !ax.try_act(
            Role::CheckBox,
            &locked,
            cpui::accesskit::Action::Click,
            None
        ),
        "锁定的行不接受勾选"
    );

    ax.click(&mut app, Role::CheckBox, "选择账户 alice@example.test");
    assert!(ax.is_checked("选择账户 alice@example.test"));
    assert_eq!(app.wizard.relay_selected_for_test(), vec![101]);
    assert!(ax.has_text("已选 1 个"));

    ax.button(&mut app, "添加所选账户");
    let request = match app.relay_jobs.requested.last() {
        Some(RelayJob::AddAccounts {
            request,
            server_id,
            remote_ids,
        }) => {
            assert_eq!(*server_id, server.id);
            assert_eq!(remote_ids, &vec![101]);
            *request
        }
        other => panic!("应发出添加账户请求：{other:?}"),
    };
    assert!(ax.has(Role::Button, "正在添加…"));

    let added = add_relay_accounts(
        &mut app.store,
        server.id,
        &[remote_info_for_test(101, "alice@example.test")],
    )
    .unwrap();
    app.relay_jobs.inject(RelayJobResult::Added {
        request,
        result: Ok(added),
    });
    ax.frames(&mut app, 30);

    assert!(!app.wizard.is_open(), "添加成功后应关闭向导");
    let alice = app
        .accounts
        .iter()
        .find(|a| a.email == "alice@example.test")
        .expect("添加后账户列表里应有 alice");
    assert_eq!(alice.source.server_id(), Some(server.id));
    assert_eq!(app.sidebar_account, Some(alice.id), "应切到新添加的账户");
    assert!(
        ax.has_text("经服务器 家里的服务器 收发"),
        "侧栏应标出账户经哪台服务器收发"
    );
}

#[test]
fn relay_wizard_explains_pairing_failures_and_list_errors() {
    use super::relay_glue::{PairedServer, RelayJob, RelayJobResult};
    use crate::relay_ui::{PairFailure, PairFailureKind};
    use mail_core::relay::setup::{PairingError, PairingErrorKind};
    use mail_core::relay::transport::RelayError;

    let mut app = MailApp::new(None, false, true);
    app.reduced_motion = true;
    let mut ax = AxDriver::new(1240.0, 780.0);
    open_relay_wizard(&mut ax, &mut app);

    // 没填就点：不发请求，直接说明。
    ax.button(&mut app, "开始配对");
    assert!(app.relay_jobs.requested.is_empty());
    assert!(ax.has(Role::Alert, "请检查填写的内容"));
    assert!(ax.has_text("配对链接为空"));

    let rejected = |kind, message: &str| {
        PairFailure::from_error(&anyhow::Error::new(PairingError {
            kind,
            message: message.into(),
        }))
    };
    let cases = [
        (
            rejected(PairingErrorKind::InvalidCode, "配对码无效、已使用或已过期"),
            PairFailureKind::InvalidCode,
            "配对码无效",
            "只能用一次",
        ),
        (
            rejected(
                PairingErrorKind::CertPinMismatch,
                "服务器证书与配对链接里的指纹不一致",
            ),
            PairFailureKind::PinMismatch,
            "证书指纹不符",
            "确认无误前不要继续",
        ),
        (
            PairFailure::from_error(
                &anyhow::Error::new(RelayError::network(
                    mail_core::relay::transport::NetworkErrorKind::Refused,
                    "连接被拒绝",
                ))
                .context("配对失败"),
            ),
            PairFailureKind::Unreachable,
            "连不上服务器",
            "防火墙已放行",
        ),
    ];
    for (failure, kind, title, hint) in cases {
        assert_eq!(failure.kind, kind);
        ax.set_text(
            &mut app,
            "配对链接",
            "minimail://pair?url=https://relay.example.test&code=ABCD-1234",
        );
        ax.button(&mut app, "开始配对");
        let Some(RelayJob::Pair { request, .. }) = app.relay_jobs.requested.pop() else {
            panic!("应发出配对请求");
        };
        app.relay_jobs.inject(RelayJobResult::Paired {
            request,
            result: Err(failure),
        });
        ax.frames(&mut app, 20);
        assert_eq!(
            app.wizard.relay_failure_for_test().map(|f| f.kind),
            Some(kind)
        );
        assert!(ax.has(Role::Alert, title), "应显示「{title}」");
        assert!(ax.has_text(hint), "「{title}」应附处理建议");
        assert_eq!(
            app.wizard.relay_step_for_test(),
            Some(0),
            "失败应留在配对页"
        );
        assert!(ax.has(Role::Button, "开始配对"), "失败后可以重试");
    }

    // 向导没有在等的结果（过期请求）一律忽略。
    app.relay_jobs.inject(RelayJobResult::Paired {
        request: u64::MAX,
        result: Err(PairFailure::input("这是过期的结果")),
    });
    ax.frames(&mut app, 5);
    assert!(!ax.has_text("这是过期的结果"));

    // 改为分别填写：指纹格式不对时不发请求。
    ax.button(&mut app, "分别填写服务器地址和配对码");
    for label in ["服务器地址", "配对码", "证书指纹"] {
        assert!(ax.has(Role::TextInput, label), "应有文本框「{label}」");
    }
    ax.set_text(&mut app, "服务器地址", "https://relay.example.test:8443/");
    ax.set_text(&mut app, "配对码", "WXYZ-5678");
    ax.set_text(&mut app, "证书指纹", "sha256:zz");
    ax.button(&mut app, "开始配对");
    assert!(
        app.relay_jobs.requested.is_empty(),
        "指纹无效时不应发出请求"
    );
    assert_eq!(
        app.wizard.relay_failure_for_test().map(|f| f.kind),
        Some(PairFailureKind::Input)
    );
    ax.set_text(&mut app, "证书指纹", "");
    ax.button(&mut app, "开始配对");
    let request = match app.relay_jobs.requested.pop() {
        Some(RelayJob::Pair { request, link, .. }) => {
            assert_eq!(link.base_url, "https://relay.example.test:8443");
            assert_eq!(link.code, "WXYZ-5678");
            assert!(link.pin.is_none());
            request
        }
        other => panic!("应发出配对请求：{other:?}"),
    };

    // 配对成功但读取账户失败：进入选择账户页显示原因，可以重新读取。
    let server = store_paired_server(&mut app, "实验室", "https://relay.example.test:8443");
    app.relay_jobs.inject(RelayJobResult::Paired {
        request,
        result: Ok(PairedServer {
            server: server.clone(),
            accounts: Err("读取服务器上的账户失败：连接邮件服务器超时".into()),
        }),
    });
    ax.frames(&mut app, 20);
    assert_eq!(app.wizard.relay_step_for_test(), Some(1));
    assert!(ax.has(Role::Alert, "读取服务器上的账户失败"));
    ax.button(&mut app, "重新读取账户列表");
    match app.relay_jobs.requested.pop() {
        Some(RelayJob::ListAccounts { server_id, .. }) => assert_eq!(server_id, server.id),
        other => panic!("应重新发出读取账户请求：{other:?}"),
    }
    assert!(ax.has_text("正在读取服务器上的账户…"));
}

#[test]
fn relay_settings_manage_server_rename_push_and_remove_with_confirm() {
    use super::relay_glue::{RelayJob, RelayJobResult};
    use crate::relay_ui::remote_info_for_test;
    use mail_core::relay::proto::{AccountImportResponse, ImportedAccount, Info, Scope};

    let mut app = MailApp::new(None, false, true);
    app.reduced_motion = true;
    let direct_email = app.accounts[0].email.clone();
    let pin = format!("sha256:{}", "ab".repeat(32));
    let (server, _) = app.add_relay_server_for_test(
        "家里的服务器",
        "https://relay.example.test:8443",
        Some(&pin),
        &["alice@example.test", "bob@example.test"],
    );
    let info = |scopes: Vec<Scope>| Info {
        server_name: "家里的服务器".into(),
        server_version: "0.3.1".into(),
        server_epoch: "epoch-test".into(),
        api_version: 1,
        device_id: "device-test".into(),
        scopes,
        allowed_accounts: None,
    };

    let mut ax = AxDriver::new(1240.0, 780.0);
    ax.frames(&mut app, 3);
    ax.button(&mut app, "设置");
    ax.button(&mut app, "账户与签名");
    assert!(ax.has_text("地址：https://relay.example.test:8443"));
    assert!(ax.has_text("证书：sha256:abababab…abababab"));
    assert!(ax.has_text("名下账户：2 个"));
    for label in [
        "改名 家里的服务器",
        "重新配对 家里的服务器",
        "从 家里的服务器 添加账户",
        "移除服务器 家里的服务器",
    ] {
        assert!(ax.has(Role::Button, label), "应有按钮「{label}」");
    }

    // 打开「账户与签名」就检查本设备在服务器上的权限，检查完之前不能推送。
    assert!(
        app.relay_jobs
            .requested
            .iter()
            .any(|j| matches!(j, RelayJob::Info { server_id } if *server_id == server.id)),
        "应检查服务器信息"
    );
    let push = "推送直连账户到 家里的服务器";
    assert!(ax.is_disabled(Role::Button, push));
    assert!(ax.has_text("正在检查这台设备在服务器上的权限"));

    // 连不上服务器：提示写明是哪台服务器、出了什么事，os error 只在悬停提示里。
    {
        use mail_core::relay::error_text::{RetryHint, relay_error_text};
        use mail_core::relay::transport::{NetworkErrorKind, RelayError};
        let raw = "TLS 握手失败: 远程主机强迫关闭了一个现有的连接。 (os error 10054)";
        app.relay_jobs.inject(RelayJobResult::Info {
            server_id: server.id,
            result: Err(relay_error_text(
                &RelayError::network(NetworkErrorKind::Reset, raw),
                "家里的服务器",
                RetryHint::Manual,
            )),
        });
        ax.frames(&mut app, 5);
        assert!(ax.has_text(
            "无法确认这台设备的权限，暂时不能推送账户：连不上邮件服务器「家里的服务器」：服务器可能已停止，或网络不通。请稍后再试。"
        ));
        let hints: Vec<String> = ax
            .ctx
            .accessibility()
            .nodes
            .iter()
            .flat_map(|(_, n)| {
                [n.label(), n.value(), n.description()]
                    .into_iter()
                    .flatten()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
            })
            .filter(|text| text.contains("无法确认这台设备的权限"))
            .collect();
        assert!(!hints.is_empty());
        assert!(
            hints.iter().all(|label| !label.contains("os error")),
            "底层原因不进主文案：{hints:?}"
        );
        assert!(ax.has_text("原因：TLS 握手失败"), "底层原因在悬停提示里");
        assert!(ax.is_disabled(Role::Button, push));
        assert!(ax.has(Role::Button, "重新检查权限 家里的服务器"));
    }

    // 有 admin 权限但只能访问部分账户：服务器不让它用管理接口，也不能推送。
    let mut scoped_admin = info(Scope::ALL.to_vec());
    scoped_admin.allowed_accounts = Some(vec![101]);
    app.relay_jobs.inject(RelayJobResult::Info {
        server_id: server.id,
        result: Ok(scoped_admin),
    });
    ax.frames(&mut app, 5);
    assert!(
        ax.is_disabled(Role::Button, push),
        "只能访问部分账户的设备不能推送"
    );
    assert!(ax.has_text("或只能访问部分账户"));

    app.relay_jobs.inject(RelayJobResult::Info {
        server_id: server.id,
        result: Ok(info(vec![Scope::Read, Scope::Write, Scope::Send])),
    });
    ax.frames(&mut app, 5);
    assert!(
        ax.is_disabled(Role::Button, push),
        "没有 admin 权限不能推送"
    );
    assert!(ax.has_text("这台设备没有管理权限（admin）"));

    app.relay_jobs.inject(RelayJobResult::Info {
        server_id: server.id,
        result: Ok(info(Scope::ALL.to_vec())),
    });
    ax.frames(&mut app, 5);
    assert!(!ax.is_disabled(Role::Button, push), "有 admin 权限可以推送");
    ax.button(&mut app, push);
    let push_box = format!("推送 {direct_email}");
    assert!(ax.has(Role::CheckBox, &push_box));
    assert!(
        !ax.has(Role::CheckBox, "推送 alice@example.test"),
        "经服务器的账户不在推送列表里"
    );
    assert!(ax.is_disabled(Role::Button, "推送到服务器"));
    ax.click(&mut app, Role::CheckBox, &push_box);
    ax.button(&mut app, "推送到服务器");
    let request = match app.relay_jobs.requested.last() {
        Some(RelayJob::Push {
            request,
            server_id,
            account_ids,
        }) => {
            assert_eq!(*server_id, server.id);
            assert_eq!(account_ids, &vec![app.accounts[0].id]);
            *request
        }
        other => panic!("应发出推送请求：{other:?}"),
    };
    assert!(ax.has_text("正在推送账户到服务器…"));
    app.relay_jobs.inject(RelayJobResult::Pushed {
        request,
        server_id: server.id,
        result: Ok(AccountImportResponse {
            imported: vec![ImportedAccount {
                account: remote_info_for_test(201, &direct_email),
                replaced: false,
            }],
        }),
    });
    ax.frames(&mut app, 10);
    assert!(ax.has_text("已推送到「家里的服务器」"));
    assert!(
        !ax.has(Role::Button, "推送到服务器"),
        "推送成功后收起推送面板"
    );

    // 改名。
    ax.button(&mut app, "改名 家里的服务器");
    ax.set_text(&mut app, "服务器名称", "办公室服务器");
    ax.button(&mut app, "保存名称");
    assert_eq!(
        app.store.mail_server(server.id).unwrap().unwrap().name,
        "办公室服务器"
    );
    assert!(ax.has(Role::Button, "移除服务器 办公室服务器"));

    // 移除要二次确认：先取消一次。
    ax.button(&mut app, "移除服务器 办公室服务器");
    assert!(ax.has_text("移除「办公室服务器」？"));
    assert!(ax.has_text("会删除名下 2 个账户在本机的文件夹"));
    ax.button(&mut app, "取消移除");
    assert!(!ax.has(Role::Button, "确认移除 办公室服务器"));
    assert!(app.store.mail_server(server.id).unwrap().is_some());

    ax.button(&mut app, "移除服务器 办公室服务器");
    ax.button(&mut app, "确认移除 办公室服务器");
    assert!(app.store.mail_server(server.id).unwrap().is_none());
    assert!(
        app.accounts.iter().all(|a| a.source.is_direct()),
        "名下账户应一并移除"
    );
    assert!(
        app.vault.server_token(server.id).is_none(),
        "设备令牌应清除"
    );
    assert!(ax.has_text("还没有连接邮件服务器"));
}

#[test]
fn relay_account_settings_are_read_only_and_menu_reopens_pairing() {
    use super::relay_glue::RelayJob;
    use crate::relay_ui::PairFailureKind;

    let mut app = MailApp::new(None, false, true);
    app.reduced_motion = true;
    let (server, _) = app.add_relay_server_for_test(
        "家里的服务器",
        "https://relay.example.test:8443",
        None,
        &["alice@example.test"],
    );
    let mut ax = AxDriver::new(1240.0, 780.0);
    ax.frames(&mut app, 3);

    // 设置里选中经服务器的账户：IMAP / SMTP 只读，并注明经哪台服务器收发。
    ax.button(&mut app, "设置");
    ax.button(&mut app, "账户与签名");
    ax.click(&mut app, Role::ComboBox, "选择要编辑的账户");
    ax.click(&mut app, Role::ListBoxOption, "alice@example.test");
    assert!(ax.has_text("经服务器 家里的服务器 收发"));
    for label in [
        "登录用户名（只读）",
        "IMAP 收信服务器（只读）",
        "SMTP 发信服务器（只读）",
    ] {
        assert!(
            ax.expect_node(Role::TextInput, label).is_read_only(),
            "「{label}」应只读"
        );
    }
    assert_eq!(
        ax.value(Role::TextInput, "IMAP 收信服务器（只读）"),
        "imap.example.test:993（SSL/TLS）"
    );
    assert!(
        !ax.has(Role::Button, "服务器设置"),
        "经服务器的账户没有可编辑的服务器设置"
    );
    ax.button(&mut app, "完成");
    assert!(!ax.has(Role::Button, "账户与签名"), "设置应已关闭");
    // 「账户与签名」打开期间检查过服务器权限，这里只关心之后的配对请求。
    app.relay_jobs.requested.clear();

    // 侧栏账户菜单：「重新配对服务器…」打开预填地址的配对页。
    ax.button(&mut app, "账户操作 alice@example.test");
    ax.click(&mut app, Role::MenuItem, "重新配对服务器…");
    assert_eq!(app.wizard.relay_step_for_test(), Some(0));
    assert_eq!(
        ax.value(Role::TextInput, "服务器地址"),
        "https://relay.example.test:8443"
    );
    assert!(app.wizard.relay_form_for_test().manual);
    assert!(ax.has_text("重新配对「家里的服务器」"));
    assert!(!ax.has(Role::Button, "上一步"), "重新配对没有上一步");

    // 换成另一台服务器的地址：拒绝并说明。
    ax.set_text(&mut app, "服务器地址", "https://other.example.test");
    ax.set_text(&mut app, "配对码", "NEW-CODE");
    ax.button(&mut app, "重新配对");
    assert!(app.relay_jobs.requested.is_empty());
    assert_eq!(
        app.wizard.relay_failure_for_test().map(|f| f.kind),
        Some(PairFailureKind::Input)
    );
    assert!(ax.has_text("不一致"));

    ax.set_text(&mut app, "服务器地址", "https://relay.example.test:8443");
    ax.button(&mut app, "重新配对");
    match app.relay_jobs.requested.pop() {
        Some(RelayJob::Pair { link, .. }) => {
            assert_eq!(link.base_url, server.base_url);
            assert_eq!(link.code, "NEW-CODE");
        }
        other => panic!("应发出重新配对请求：{other:?}"),
    }
}

#[test]
fn relay_token_failure_banner_offers_repair() {
    let mut app = MailApp::new(None, false, true);
    app.reduced_motion = true;
    let (_, accounts) = app.add_relay_server_for_test(
        "家里的服务器",
        "https://relay.example.test:8443",
        None,
        &["alice@example.test"],
    );
    app.demo_mode = false;
    app.account_states.insert(
        accounts[0].id,
        AccountSyncState::AuthFailed("服务器令牌已失效，请重新配对".into()),
    );
    let mut ax = AxDriver::new(1240.0, 780.0);
    ax.frames(&mut app, 5);
    assert!(
        !ax.has(Role::Button, "重新授权"),
        "经服务器的账户不提示重新授权"
    );
    ax.button(&mut app, "重新配对");
    assert_eq!(app.wizard.relay_step_for_test(), Some(0));
    assert_eq!(
        ax.value(Role::TextInput, "服务器地址"),
        "https://relay.example.test:8443"
    );
}

#[test]
fn relay_send_skips_local_append_sent_and_images_use_server_proxy() {
    use mail_core::store::PendingOpKind;

    let mut app = MailApp::new(None, false, true);
    let direct = app.accounts[0].clone();
    let (server, accounts) = app.add_relay_server_for_test(
        "家里的服务器",
        "https://relay.example.test:8443",
        None,
        &["alice@example.test"],
    );
    let relay = accounts[0].clone();

    // 发信成功后：经服务器发出的不排 AppendSent（服务器负责追加到已发送），直连的照旧排。
    let outcome = |via_server: bool, subject: &str| SendOutcome {
        account_id: direct.id,
        outgoing: OutgoingMessage {
            from: Address::new("李雷", &direct.email),
            to: vec![Address::new("韩梅梅", "hanmeimei@example.com")],
            subject: subject.into(),
            body_text: "正文".into(),
            ..OutgoingMessage::default()
        },
        message_id_hdr: format!("<{subject}@mini-mail>"),
        raw_rfc5322: b"Subject: test\r\n\r\nbody".to_vec(),
        draft_id: None,
        reply_to_message: None,
        via_server,
    };
    let append_ops = |app: &MailApp| {
        app.store
            .list_pending_ops(direct.id)
            .unwrap()
            .into_iter()
            .filter(|op| matches!(op.kind, PendingOpKind::AppendSent { .. }))
            .count()
    };
    let before = append_ops(&app);
    app.finish_sent_mail(outcome(true, "relay-sent"), false, false);
    assert_eq!(
        append_ops(&app),
        before,
        "经服务器发出的邮件不应排 AppendSent"
    );
    app.finish_sent_mail(outcome(false, "direct-sent"), false, false);
    assert_eq!(
        append_ops(&app),
        before + 1,
        "直连发出的邮件仍要排 AppendSent"
    );

    // 远程图片：经服务器的账户走服务器的图片代理，直连账户直接下载；令牌没了如实报错。
    assert_eq!(reader::remote_image_server(Some(&relay)), Some(server.id));
    assert_eq!(reader::remote_image_server(Some(&direct)), None);
    assert!(matches!(
        app.remote_image_source(relay.id),
        Some(RemoteImageSource::Relay { .. })
    ));
    assert!(matches!(
        app.remote_image_source(direct.id),
        Some(RemoteImageSource::Direct(_))
    ));
    app.vault.remove_server_token(server.id).unwrap();
    assert!(matches!(
        app.remote_image_source(relay.id),
        Some(RemoteImageSource::Unavailable(_))
    ));
}
