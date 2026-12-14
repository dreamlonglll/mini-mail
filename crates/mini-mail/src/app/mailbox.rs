use super::*;

impl MailApp {
    pub(super) fn push_main_toast(&mut self, text: impl Into<String>, ok: bool) {
        self.pending_main_toasts.push_back((text.into(), ok));
    }

    pub(super) fn mark_list_dirty(&mut self) {
        self.list_revision = self.list_revision.wrapping_add(1);
    }

    pub(super) fn mark_folders_dirty(&mut self) {
        self.folders_revision = self.folders_revision.wrapping_add(1);
    }

    /// `--background` 后台启动时延后到主窗口首次打开再加载当前文件夹邮件列表与信任发件人。
    pub(super) fn ensure_ui_hydrated(&mut self) {
        if self.ui_hydrated {
            return;
        }
        self.ui_hydrated = true;
        self.trusted_senders_cache = self.store.trusted_senders().unwrap_or_default();
        self.pick_default_folder();
        self.reload_list();
    }

    /// 仅刷新文件夹与未读计数（邮件增删、同步更新、草稿自动保存等高频路径使用）。
    pub(super) fn refresh_folders_and_unread(&mut self) {
        self.folders = self.store.list_folders().unwrap_or_else(|e| {
            log::error!("读取文件夹列表失败：{e}");
            Vec::new()
        });
        self.inbox_unread = self.store.inbox_unread().unwrap_or(0);
        self.mark_folders_dirty();
        self.refresh_tray();
    }

    /// 仅刷新账户、分组、文件夹与未读计数（不重查信任发件人或 200 条联系人补全缓存）。
    pub(super) fn refresh_accounts_and_folders(&mut self) {
        self.accounts = self.store.list_accounts().unwrap_or_else(|e| {
            log::error!("读取账户列表失败：{e}");
            Vec::new()
        });
        self.account_groups = self.store.list_account_groups().unwrap_or_else(|e| {
            log::error!("读取账户分组列表失败：{e}");
            Vec::new()
        });
        self.refresh_folders_and_unread();
    }

    /// 按需刷新写信窗口用的联系人补全缓存，仅在打开写信窗口时调用。
    pub(super) fn refresh_contacts_if_dirty(&mut self) {
        if !self.contacts_dirty {
            return;
        }
        self.known_contacts_cache = self.store.known_contacts(200).unwrap_or_default();
        self.contacts_dirty = false;
    }

    pub(super) fn refresh_snapshot(&mut self) {
        self.refresh_accounts_and_folders();
        self.trusted_senders_cache = self.store.trusted_senders().unwrap_or_default();
        self.contacts_dirty = true;
    }

    pub(super) fn clear_opened_body(&mut self) {
        self.body = None;
        self.body_rect = None;
        self.body_selecting = false;
        self.body_select_origin = None;
        self.body_find_applied_query.clear();
        self.body_find_matches.clear();
        self.body_find_plain_count = 0;
        self.body_find_index = 0;
        self.body_find_scroll_target = None;
        self.opened_cache = None;
        self.cached_thread = None;
        self.expanded_thread_ids.clear();
        self.hovered_link = None;
        self.header_details_expanded = false;
    }

    pub(super) fn step_body_zoom(&mut self, delta: f32) {
        let next = ((self.body_zoom + delta) * 20.0).round() / 20.0;
        self.body_zoom = next.clamp(MIN_BODY_ZOOM, MAX_BODY_ZOOM);
    }

    pub(super) fn reload_settings_from_store(&mut self) {
        self.settings = self.store.load_settings().unwrap_or_default();
        self.reduced_motion = effective_reduced_motion(self.settings.motion);
        self.prefer_plain_text = self.settings.default_plain_text;
        self.applied_theme = None;
    }

    pub(super) fn apply_appearance(&mut self, ui: &mut Ui<'_>) {
        if self.applied_theme != Some(self.settings.theme) {
            ui.set_appearance(theme_to_appearance(self.settings.theme));
            self.applied_theme = Some(self.settings.theme);
        }
    }

    pub(super) fn pick_default_folder(&mut self) {
        if self.accounts.len() > 1 {
            if self.unified_role.is_some() {
                self.folder = None;
                return;
            }
            if let Some(current) = self.folder
                && self.folders.iter().any(|f| f.id == current)
            {
                return;
            }
            self.unified_role = Some(FolderRole::Inbox);
            self.folder = None;
            return;
        }
        // 单账户（或无账户）时退出统一视图，避免与下方单账户目录重复。
        if let Some(role) = self.unified_role.take() {
            self.folder = self
                .folders
                .iter()
                .find(|f| f.role == role && f.selectable)
                .or_else(|| self.folders.iter().find(|f| f.role == FolderRole::Inbox))
                .or_else(|| self.folders.first())
                .map(|f| f.id);
            return;
        }
        if let Some(current) = self.folder
            && self.folders.iter().any(|f| f.id == current)
        {
            return;
        }
        self.folder = self
            .folders
            .iter()
            .find(|f| f.role == FolderRole::Inbox)
            .or_else(|| self.folders.first())
            .map(|f| f.id);
    }

    fn ensure_local_search_worker(&mut self) -> Option<&LocalSearchWorker> {
        if self.local_search_worker.is_none() {
            let waker = self.waker.clone()?;
            let (req_tx, req_rx) = mpsc::channel::<LocalSearchRequest>();
            let (res_tx, res_rx) = mpsc::channel::<LocalSearchResponse>();
            std::thread::Builder::new()
                .name("mini-mail-search".into())
                .spawn(move || {
                    let mut cached_store: Option<(PathBuf, Store)> = None;
                    while let Ok(mut req) = req_rx.recv() {
                        // 合并积压的连续输入请求，只执行最新代际的那一条查询。
                        while let Ok(newer) = req_rx.try_recv() {
                            req = newer;
                        }
                        let need_open =
                            cached_store.as_ref().is_none_or(|(p, _)| *p != req.db_path);
                        if need_open {
                            cached_store = Store::open(&req.db_path)
                                .ok()
                                .map(|s| (req.db_path.clone(), s));
                        }
                        let hits = match cached_store.as_ref() {
                            Some((_, store)) => store
                                .search_hits_in_scope(req.scope, &req.query)
                                .unwrap_or_else(|e| {
                                    log::error!("后台搜索邮件失败：{e}");
                                    Vec::new()
                                }),
                            None => Vec::new(),
                        };
                        let _ = res_tx.send(LocalSearchResponse {
                            generation: req.generation,
                            scope: req.scope,
                            query: req.query,
                            hits,
                        });
                        waker.wake();
                    }
                })
                .ok()?;
            self.local_search_worker = Some(LocalSearchWorker {
                tx: req_tx,
                rx: res_rx,
            });
        }
        self.local_search_worker.as_ref()
    }

    pub(super) fn apply_search_hits(
        &mut self,
        scope: SearchScope,
        query: &str,
        hits: Vec<SearchHit>,
    ) {
        self.search_snippets.clear();
        self.list_has_more_local = false;
        self.list = hits
            .into_iter()
            .map(|hit| {
                if let Some(snippet) = hit.snippet {
                    self.search_snippets.insert(hit.message.id, snippet);
                }
                hit.message
            })
            .collect();
        let trimmed = query.trim();
        if let SearchScope::Folder(folder) = scope
            && let Some((hit_folder, hit_query, hit_ids)) = &self.remote_search_hits
            && *hit_folder == folder
            && hit_query == trimmed
        {
            let parsed = parse_query(query);
            let mut seen_ids: HashSet<MessageId> = self.list.iter().map(|m| m.id).collect();
            let mut added = false;
            for &id in hit_ids {
                if seen_ids.insert(id)
                    && let Ok(Some(msg)) = self.store.message(id)
                    && msg.folder_id == folder
                    && parsed.matches_remote_summary(&msg)
                {
                    self.list.push(msg);
                    added = true;
                }
            }
            if added {
                self.list
                    .sort_by(|a, b| b.date.cmp(&a.date).then_with(|| b.id.cmp(&a.id)));
            }
        }
        self.mark_list_dirty();
    }

    pub(super) fn drain_local_search_results(&mut self) {
        let mut latest: Option<LocalSearchResponse> = None;
        if let Some(worker) = &self.local_search_worker {
            while let Ok(resp) = worker.rx.try_recv() {
                // 按代际号丢弃过时搜索结果，只接收最新一次查询。
                if resp.generation == self.search_generation {
                    latest = Some(resp);
                }
            }
        }
        if let Some(resp) = latest {
            self.searching_local = false;
            if !self.query.trim().is_empty() && resp.query == self.query {
                self.apply_search_hits(resp.scope, &resp.query, resp.hits);
                self.prune_selection_if_filtered_out();
            }
        }
    }

    pub(super) fn reload_list(&mut self) {
        let scope = if self.search_all_folders {
            Some(SearchScope::All)
        } else if let Some(role) = self.unified_role {
            Some(SearchScope::UnifiedRole(role))
        } else {
            self.folder.map(SearchScope::Folder)
        };
        if let Some(scope) = scope
            && !self.query.trim().is_empty()
        {
            self.search_generation = self.search_generation.wrapping_add(1);
            let generation = self.search_generation;
            let query = self.query.clone();
            // 磁盘模式且存在 UI waker 时走后台搜索线程，避免大邮箱搜索阻塞主渲染线程；
            // 演示模式（内存库）与无事件循环的同步单测走主线程同步执行。
            if !self.demo_mode && self.storage_error.is_none() && self.waker.is_some() {
                let db_path = self.data_dir.join("mail.db");
                if let Some(worker) = self.ensure_local_search_worker()
                    && worker
                        .tx
                        .send(LocalSearchRequest {
                            generation,
                            db_path,
                            scope,
                            query: query.clone(),
                        })
                        .is_ok()
                {
                    self.searching_local = true;
                    return;
                }
            }
            self.searching_local = false;
            let hits = self
                .store
                .search_hits_in_scope(scope, &query)
                .unwrap_or_else(|e| {
                    log::error!("搜索邮件失败：{e}");
                    Vec::new()
                });
            self.apply_search_hits(scope, &query, hits);
            return;
        }
        self.search_generation = self.search_generation.wrapping_add(1);
        self.searching_local = false;
        self.search_snippets.clear();
        let limit = self.list_page_limit.max(1);
        let mut rows = if let Some(role) = self.unified_role {
            self.store
                .list_messages_by_role_limited(role, Some(limit.saturating_add(1)))
                .unwrap_or_else(|e| {
                    log::error!("读取统一视图邮件列表失败：{e}");
                    Vec::new()
                })
        } else if let Some(folder) = self.folder {
            self.store
                .list_messages_limited(folder, Some(limit.saturating_add(1)))
                .unwrap_or_else(|e| {
                    log::error!("读取邮件列表失败：{e}");
                    Vec::new()
                })
        } else {
            self.list.clear();
            self.list_has_more_local = false;
            self.mark_list_dirty();
            return;
        };
        self.list_has_more_local = rows.len() > limit;
        if rows.len() > limit {
            rows.truncate(limit);
        }
        self.list = rows;
        self.mark_list_dirty();
    }

    pub(super) fn visible_message_ids(&self) -> Vec<MessageId> {
        self.list
            .iter()
            .filter(|m| self.list_filter.matches(m))
            .map(|m| m.id)
            .collect()
    }

    pub(super) fn step_selection(&mut self, delta: isize) {
        let visible = self.visible_message_ids();
        if visible.is_empty() {
            return;
        }
        let next_idx = match self
            .selected
            .and_then(|id| visible.iter().position(|&vid| vid == id))
        {
            Some(i) => (i as isize + delta).clamp(0, (visible.len() - 1) as isize) as usize,
            None => {
                if delta >= 0 {
                    0
                } else {
                    visible.len() - 1
                }
            }
        };
        let target_id = visible[next_idx];
        if self.selected != Some(target_id) {
            self.select_message(target_id);
        }
        self.pending_scroll_to_selected = true;
    }

    pub(super) fn select_edge(&mut self, first: bool) {
        let visible = self.visible_message_ids();
        let target = if first {
            visible.first().copied()
        } else {
            visible.last().copied()
        };
        if let Some(id) = target {
            if self.selected != Some(id) {
                self.select_message(id);
            }
            self.pending_scroll_to_selected = true;
        }
    }

    /// 刷新搜索或筛选结果，仅在当前阅读邮件已不在结果中时才清空阅读区。
    pub(super) fn reload_list_preserving_selection(&mut self) {
        self.reload_list();
        self.prune_selection_if_filtered_out();
    }

    pub(super) fn prune_selection_if_filtered_out(&mut self) {
        if let Some(id) = self.selected
            && !self
                .list
                .iter()
                .any(|m| m.id == id && self.list_filter.matches(m))
        {
            self.selected = None;
            self.clear_opened_body();
        }
    }

    pub(super) fn folders_of(&self, account_id: AccountId) -> Vec<&Folder> {
        let mut folders: Vec<&Folder> = self
            .folders
            .iter()
            .filter(|f| f.account_id == account_id)
            .collect();
        folders.sort_by(|a, b| (a.role.order(), &a.path).cmp(&(b.role.order(), &b.path)));
        folders
    }

    pub(super) fn folder_by_id(&self, id: FolderId) -> Option<&Folder> {
        self.folders.iter().find(|f| f.id == id)
    }

    pub(super) fn message_by_id(&self, id: MessageId) -> Option<MessageSummary> {
        self.list
            .iter()
            .find(|m| m.id == id)
            .cloned()
            .or_else(|| self.store.message(id).ok().flatten())
    }

    pub(super) fn ensure_sync_engine(&mut self) {
        if self.demo_mode || self.storage_error.is_some() || self.sync_engine.is_some() {
            return;
        }
        let Some(waker) = self.waker.clone() else {
            return;
        };
        let mut cfg = SyncConfig::new(&self.data_dir);
        cfg.poll_interval =
            Duration::from_secs(u64::from(self.settings.poll_interval_mins.max(1)) * 60);
        match SyncEngine::start_with_config(cfg, Arc::new(move || waker.wake())) {
            Ok(engine) => self.sync_engine = Some(engine),
            Err(error) => log::error!("启动 IMAP 后台同步引擎失败：{error:#}"),
        }
    }

    pub(super) fn drain_sync_events(&mut self) {
        let events = match &self.sync_engine {
            Some(engine) => engine.drain_events(),
            None => return,
        };
        if events.is_empty() {
            return;
        }
        let mut need_folders = false;
        let mut need_pick_folder = false;
        let mut need_list = false;
        let mut new_mail_ids = Vec::new();

        for event in events {
            match event {
                SyncEvent::AccountState { account_id, state } => {
                    self.account_states.insert(account_id, state);
                }
                SyncEvent::FoldersUpdated { .. } => {
                    need_folders = true;
                    need_pick_folder = true;
                    need_list = true;
                }
                SyncEvent::MessagesUpdated { folder_id, .. } => {
                    need_folders = true;
                    self.contacts_dirty = true;
                    let matches_unified = self
                        .unified_role
                        .is_some_and(|r| self.folder_by_id(folder_id).is_some_and(|f| f.role == r));
                    if self.folder == Some(folder_id) || matches_unified || self.search_all_folders
                    {
                        need_list = true;
                    }
                }
                SyncEvent::BodyReady { message_id } => {
                    self.loading_bodies.remove(&message_id);
                    self.body_errors.remove(&message_id);
                    if self
                        .opened_cache
                        .as_ref()
                        .is_some_and(|c| c.message_id == message_id)
                    {
                        self.opened_cache = None;
                    }
                    if self.selected == Some(message_id) {
                        self.body = None;
                        self.body_rect = None;
                    }
                }
                SyncEvent::BodyFailed { message_id, error } => {
                    self.loading_bodies.remove(&message_id);
                    self.body_errors.insert(message_id, error);
                }
                SyncEvent::NewMail { message_ids, .. } => {
                    need_folders = true;
                    self.contacts_dirty = true;
                    need_list = true;
                    new_mail_ids.extend(message_ids);
                }
                SyncEvent::OperationFailed { message, .. } => {
                    need_folders = true;
                    need_list = true;
                    self.push_main_toast(format!("服务器拒绝操作，已恢复：{message}"), false);
                }
                SyncEvent::OlderLoaded {
                    folder_id,
                    added,
                    has_more,
                    ..
                } => {
                    self.loading_older.remove(&folder_id);
                    self.folder_has_more.insert(folder_id, has_more);
                    need_folders = true;
                    self.contacts_dirty = true;
                    if self.folder == Some(folder_id) {
                        if added > 0 {
                            self.list_page_limit = self.list_page_limit.saturating_add(added);
                        }
                        need_list = true;
                    }
                    if added > 0 {
                        self.push_main_toast(format!("已加载 {added} 封更早邮件"), true);
                    } else if !has_more {
                        self.push_main_toast("没有更多更早的邮件了", false);
                    }
                }
                SyncEvent::RemoteSearchDone {
                    folder_id,
                    query,
                    matched,
                    matched_ids,
                    error,
                    ..
                } => {
                    self.searching_remote = false;
                    if error.is_none() {
                        self.remote_search_hits =
                            Some((folder_id, query.trim().to_owned(), matched_ids));
                    }
                    need_folders = true;
                    if self.folder == Some(folder_id) {
                        need_list = true;
                    }
                    if let Some(err) = error {
                        self.push_main_toast(format!("服务端搜索失败：{err}"), false);
                    } else {
                        self.push_main_toast(format!("服务端搜索完成，找到 {matched} 封"), true);
                    }
                }
            }
        }

        if need_folders {
            self.refresh_folders_and_unread();
            if need_pick_folder {
                self.pick_default_folder();
            }
        }
        if need_list && self.ui_hydrated {
            self.reload_list();
        }
        if !new_mail_ids.is_empty() {
            self.notify_batch(&new_mail_ids);
        }
    }

    /// 快捷打开指定账户的收件箱（若无收件箱则回退到首个可选文件夹），并自动展开该账户的文件夹树。
    pub(super) fn open_account_inbox(&mut self, account_id: AccountId) -> bool {
        self.sidebar_account = Some(account_id);
        self.collapsed_accounts.remove(&account_id);
        if let Some(gid) = self
            .accounts
            .iter()
            .find(|a| a.id == account_id)
            .and_then(|a| a.group_id)
            && self
                .account_groups
                .iter()
                .any(|g| g.id == gid && g.collapsed)
        {
            if let Err(err) = self.store.set_account_group_collapsed(gid, false) {
                log::warn!("展开账户所属分组失败：{err}");
            }
            if let Some(g) = self.account_groups.iter_mut().find(|g| g.id == gid) {
                g.collapsed = false;
            }
        }
        let acc_folders = self.folders_of(account_id);
        let target = acc_folders
            .iter()
            .find(|f| f.role == FolderRole::Inbox && f.selectable)
            .or_else(|| acc_folders.iter().find(|f| f.role == FolderRole::Inbox))
            .or_else(|| acc_folders.iter().find(|f| f.selectable))
            .or_else(|| acc_folders.first())
            .map(|f| f.id);
        let Some(fid) = target else {
            return false;
        };
        if self.unified_role.is_some() || self.folder != Some(fid) || self.search_all_folders {
            self.select_folder(fid);
        }
        true
    }

    pub(super) fn select_unified_role(&mut self, role: FolderRole) {
        self.unified_role = Some(role);
        self.folder = None;
        self.list_page_limit = DEFAULT_LIST_PAGE_LIMIT;
        self.list_has_more_local = false;
        self.search_dirty_at = None;
        self.search_all_folders = false;
        self.search_filter_form.clear();
        self.search_filter_error = None;
        self.list_filter = ListFilter::All;
        self.remote_search_hits = None;
        self.selection_mode = false;
        self.selected_ids.clear();
        self.selection_anchor = None;
        self.selected = None;
        self.clear_opened_body();
        self.reset_reader_scroll = true;
        self.reload_list();
        if !self.demo_mode
            && let Some(engine) = &self.sync_engine
        {
            let targets: Vec<(AccountId, FolderId)> = self
                .folders
                .iter()
                .filter(|f| f.role == role && f.selectable)
                .map(|f| (f.account_id, f.id))
                .collect();
            for (acc_id, fid) in targets {
                engine.sync_folder(acc_id, fid);
            }
        }
    }

    pub(super) fn select_folder(&mut self, folder: FolderId) {
        self.unified_role = None;
        self.folder = Some(folder);
        if let Some(acc_id) = self.folder_by_id(folder).map(|f| f.account_id) {
            self.sidebar_account = Some(acc_id);
        }
        self.list_page_limit = DEFAULT_LIST_PAGE_LIMIT;
        self.list_has_more_local = false;
        self.search_dirty_at = None;
        self.search_all_folders = false;
        self.search_filter_form.clear();
        self.search_filter_error = None;
        self.list_filter = ListFilter::All;
        self.remote_search_hits = None;
        self.selection_mode = false;
        self.selected_ids.clear();
        self.selection_anchor = None;
        self.selected = None;
        self.clear_opened_body();
        self.reset_reader_scroll = true;
        self.reload_list();
        if !self.demo_mode
            && let Some(f) = self.folder_by_id(folder)
            && f.selectable
            && let Some(engine) = &self.sync_engine
        {
            engine.sync_folder(f.account_id, f.id);
        }
    }

    /// 内存中原地更新邮件已读状态与文件夹/收件箱未读计数，避免切信时整库重查。
    pub(super) fn apply_seen_in_memory(
        &mut self,
        id: MessageId,
        folder_id: FolderId,
        next_seen: bool,
    ) {
        if let Some(m) = self.list.iter_mut().find(|m| m.id == id) {
            m.flags.seen = next_seen;
            self.mark_list_dirty();
        }
        let mut is_inbox = false;
        if let Some(f) = self.folders.iter_mut().find(|f| f.id == folder_id) {
            is_inbox = f.role == FolderRole::Inbox;
            if next_seen {
                f.unread = f.unread.saturating_sub(1);
            } else {
                f.unread = f.unread.saturating_add(1);
            }
        }
        if next_seen {
            self.notify_popup.mark_message_read(id);
        }
        if is_inbox {
            if next_seen {
                self.inbox_unread = self.inbox_unread.saturating_sub(1);
            } else {
                self.inbox_unread = self.inbox_unread.saturating_add(1);
            }
        }
        self.refresh_tray();
    }

    pub(super) fn select_message(&mut self, id: MessageId) {
        let info = self.message_by_id(id);
        let was_unseen = info.as_ref().is_some_and(|m| !m.flags.seen);
        if self.selected != Some(id) {
            self.selected = Some(id);
            self.clear_opened_body();
            self.reset_reader_scroll = true;
        }
        let seen_queued = if !was_unseen {
            false
        } else if self.demo_mode {
            if let Err(e) = self.store.set_seen(id, true) {
                log::warn!("标记已读失败：{e:#}");
            } else if let Some(msg) = &info {
                self.apply_seen_in_memory(id, msg.folder_id, true);
            }
            false
        } else {
            match self.store.queue_set_seen(id, true) {
                Ok(queued) => {
                    if let Some(msg) = &info {
                        self.apply_seen_in_memory(id, msg.folder_id, true);
                    }
                    queued
                }
                Err(e) => {
                    log::warn!("本地标记已读失败，已取消远端回写：{e:#}");
                    false
                }
            }
        };
        if !self.demo_mode
            && let Some(msg) = info
        {
            self.ensure_opened_cache(msg.id);
            let has_body = self
                .opened_cache
                .as_ref()
                .is_some_and(|c| c.message_id == msg.id && c.has_body);
            if let Some(engine) = &self.sync_engine {
                if seen_queued {
                    engine.flush_pending_ops(msg.account_id);
                }
                if !has_body && !self.loading_bodies.contains(&msg.id) {
                    self.body_errors.remove(&msg.id);
                    self.loading_bodies.insert(msg.id);
                    engine.fetch_body(msg.account_id, msg.folder_id, msg.id, msg.uid);
                }
            }
        }
    }

    pub(super) fn enter_demo_mode(&mut self) {
        match demo::store() {
            Ok(store) => {
                self.sync_engine = None;
                self.mcp_server = None;
                self.mcp_events_rx = None;
                self.mcp_status = McpServerStatus::Stopped;
                self.account_states.clear();
                self.loading_bodies.clear();
                self.body_errors.clear();
                self.allowed_remote_messages.clear();
                self.storage_error = None;
                self.vault_error = None;
                self.store = store;
                self.vault = Vault::in_memory();
                self.demo_mode = true;
                self.folder = None;
                self.unified_role = None;
                self.selected = None;
                self.pending_create_group = None;
                self.pending_rename_group = None;
                self.pending_delete_group = None;
                self.clear_opened_body();
                self.query.clear();
                self.refresh_snapshot();
                self.pick_default_folder();
                self.reload_list();
            }
            Err(error) => log::error!("启动演示邮箱失败：{error:#}"),
        }
    }

    pub(super) fn leave_demo_mode(&mut self) {
        let backend = open_real_backend(&self.data_dir);
        self.store = backend.store;
        self.vault = backend.vault;
        self.demo_mode = backend.demo_mode;
        self.storage_error = backend.storage_error;
        self.vault_error = backend.vault_error;
        self.account_states.clear();
        self.loading_bodies.clear();
        self.body_errors.clear();
        self.allowed_remote_messages.clear();
        self.folder = None;
        self.unified_role = None;
        self.selected = None;
        self.pending_create_group = None;
        self.pending_rename_group = None;
        self.pending_delete_group = None;
        self.clear_opened_body();
        self.query.clear();
        self.search_all_folders = false;
        self.reload_settings_from_store();
        self.refresh_snapshot();
        self.pick_default_folder();
        self.reload_list();
        self.ensure_sync_engine();
        self.sync_mcp_server();
        if let Some(engine) = &self.sync_engine {
            engine.reload_accounts();
        }
    }

    pub(super) fn backup_and_rebuild_storage(&mut self) -> anyhow::Result<()> {
        self.sync_engine = None;
        let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
        for filename in ["mail.db", "mail.db-wal", "mail.db-shm"] {
            let src = self.data_dir.join(filename);
            if src.exists() {
                let dst = self.data_dir.join(format!("{filename}.bak-{ts}"));
                let _ = std::fs::rename(&src, &dst);
            }
        }
        let backend = open_real_backend(&self.data_dir);
        if let Some(err) = backend.storage_error {
            anyhow::bail!("{}", err.error);
        }
        self.store = backend.store;
        self.vault = backend.vault;
        self.demo_mode = backend.demo_mode;
        self.storage_error = None;
        self.vault_error = backend.vault_error;
        self.pending_create_group = None;
        self.pending_rename_group = None;
        self.pending_delete_group = None;
        self.reload_settings_from_store();
        self.refresh_snapshot();
        self.pick_default_folder();
        self.reload_list();
        self.ensure_sync_engine();
        self.sync_mcp_server();
        if let Some(engine) = &self.sync_engine {
            engine.reload_accounts();
        }
        Ok(())
    }

    pub(super) fn backup_and_reset_vault(&mut self) -> anyhow::Result<()> {
        let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let vault_path = self.data_dir.join("vault.bin");
        if vault_path.exists() {
            let dst = self.data_dir.join(format!("vault.bin.bak-{ts}"));
            std::fs::rename(&vault_path, &dst)?;
        }
        self.vault = Vault::open(&vault_path)?;
        self.vault_error = None;
        Ok(())
    }

    pub(super) fn save_wizard_account(
        &mut self,
        submission: WizardSubmission,
    ) -> anyhow::Result<Account> {
        if self.demo_mode {
            let backend = open_real_backend(&self.data_dir);
            if let Some(err) = backend.storage_error {
                anyhow::bail!("无法打开本地数据库：{}", err.error);
            }
            if let Some(err) = backend.vault_error {
                anyhow::bail!("无法打开本地凭据文件：{err}");
            }
            self.store = backend.store;
            self.vault = backend.vault;
            self.demo_mode = false;
            self.storage_error = None;
            self.vault_error = None;
            self.reload_settings_from_store();
        }
        if self.vault_error.is_some() {
            anyhow::bail!("加密凭据文件已损坏，请先在侧栏备份并重置凭据文件");
        }
        let saved = self.store.add_account(&submission.account)?;
        if let Err(err) = self.vault.set(saved.id, submission.credential) {
            let _ = self.store.delete_account(saved.id);
            return Err(err);
        }
        self.query.clear();
        self.refresh_snapshot();
        self.unified_role = None;
        self.folder = self
            .folders_of(saved.id)
            .into_iter()
            .find(|f| f.role == FolderRole::Inbox)
            .map(|f| f.id);
        self.selected = None;
        self.clear_opened_body();
        self.reload_list();
        self.ensure_sync_engine();
        self.sync_mcp_server();
        if let Some(engine) = &self.sync_engine {
            engine.reload_accounts();
        }
        Ok(saved)
    }

    pub(super) fn remove_account(&mut self, id: AccountId) -> anyhow::Result<()> {
        self.store.delete_account(id)?;
        self.vault.remove(id)?;
        self.account_states.remove(&id);
        self.selected = None;
        self.clear_opened_body();
        self.refresh_snapshot();
        self.pick_default_folder();
        self.reload_list();
        if let Some(engine) = &self.sync_engine {
            engine.reload_accounts();
        }
        Ok(())
    }
}

pub(super) struct BackendInit {
    pub(super) store: Store,
    pub(super) vault: Vault,
    pub(super) demo_mode: bool,
    pub(super) storage_error: Option<StorageErrorInfo>,
    pub(super) vault_error: Option<String>,
}

/// 打开真实本地数据库与加密凭据文件：
/// - 数据库打不开时绝不静默进入演示模式，而是记录错误供界面展示恢复页；
/// - 凭据文件（vault.bin）损坏时照常打开邮件库供离线阅读，并单独标记凭据异常。
pub(super) fn open_real_backend(data_dir: &std::path::Path) -> BackendInit {
    let db_path = data_dir.join("mail.db");
    let vault_path = data_dir.join("vault.bin");
    let store = match Store::open(&db_path) {
        Ok(s) => s,
        Err(err) => {
            let detail = format!("{err:#}");
            log::error!("打开本地数据库失败（{}）：{detail}", db_path.display());
            let empty = Store::open_in_memory().expect("初始化占位内存库失败");
            return BackendInit {
                store: empty,
                vault: Vault::in_memory(),
                demo_mode: false,
                storage_error: Some(StorageErrorInfo {
                    data_dir: data_dir.to_path_buf(),
                    db_path,
                    error: detail,
                }),
                vault_error: None,
            };
        }
    };

    match Vault::open(&vault_path) {
        Ok(vault) => {
            log::info!("已打开本地数据目录：{}", data_dir.display());
            BackendInit {
                store,
                vault,
                demo_mode: false,
                storage_error: None,
                vault_error: None,
            }
        }
        Err(err) => {
            let detail = format!("{err:#}");
            log::error!(
                "打开加密凭据文件失败（{}），邮件库仍可离线阅读：{detail}",
                vault_path.display()
            );
            BackendInit {
                store,
                vault: Vault::in_memory(),
                demo_mode: false,
                storage_error: None,
                vault_error: Some(detail),
            }
        }
    }
}
