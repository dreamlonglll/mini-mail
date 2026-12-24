// 测试用的内存假仓库：数据都在内存里，事件由测试经 [FakeRepository.emit] 手动发出；不需要 Rust 动态库。

import 'dart:async';

import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart'
    show Int64List;
import 'package:mini_mail/data/repository.dart';
import 'package:mini_mail/state/compose_models.dart';

AccountInfo makeAccount(
  int id,
  String email, {
  AccountStatus? status,
  int? serverId,
  String? displayName,
  String signature = '',
}) => AccountInfo(
  id: id,
  email: email,
  displayName: displayName ?? email.split('@').first,
  label: email.split('@').first,
  source: serverId == null ? AccountSourceKind.direct : AccountSourceKind.relay,
  serverId: serverId,
  imapHost: serverId == null ? 'imap.example.com' : 'imap.gmail.com',
  smtpHost: serverId == null ? 'smtp.example.com' : 'smtp.gmail.com',
  signature: signature,
  status: status ?? const AccountStatus(kind: SyncStateKind.idle),
);

String _healthLabel(ServerHealthKind health) => switch (health) {
  ServerHealthKind.noAccounts => '没有账户',
  ServerHealthKind.connected => '已连接',
  ServerHealthKind.syncing => '同步中',
  ServerHealthKind.idle => '空闲',
  ServerHealthKind.needsRepair => '需要重新配对',
  ServerHealthKind.error => '出错',
};

MailServerInfo makeServer(
  int id,
  String name, {
  String? baseUrl,
  String? tlsPin,
  ServerHealthKind health = ServerHealthKind.noAccounts,
  List<String> accountEmails = const [],
}) => MailServerInfo(
  id: id,
  name: name,
  baseUrl: baseUrl ?? 'https://$name',
  tlsPin: tlsPin,
  accountCount: accountEmails.length,
  accountEmails: accountEmails,
  health: health,
  healthLabel: _healthLabel(health),
  createdAt: 1765000000,
);

RemoteAccountItem makeRemote(
  int remoteId,
  String email, {
  RemoteAccountStateKind state = RemoteAccountStateKind.notAdded,
  String? note,
  int? localAccountId,
}) => RemoteAccountItem(
  remoteId: remoteId,
  email: email,
  displayName: email.split('@').first,
  state: state,
  canAdd: state == RemoteAccountStateKind.notAdded,
  note: note,
  localAccountId: localAccountId,
);

FolderInfo makeFolder(
  int id,
  int accountId,
  String name, {
  FolderRoleKind role = FolderRoleKind.other,
  int unread = 0,
}) => FolderInfo(
  id: id,
  accountId: accountId,
  path: name,
  name: name,
  role: role,
  depth: 0,
  selectable: true,
  unread: unread,
  total: 0,
);

MessageItem makeMessage(
  int id,
  int folderId,
  String subject, {
  int accountId = 1,
  bool seen = false,
  int date = 1765000000,
  bool isDraft = false,
  bool hasAttachments = false,
}) => MessageItem(
  id: id,
  accountId: accountId,
  folderId: folderId,
  subject: subject,
  from: const AddressInfo(name: '张三', email: 'zhang@example.com'),
  date: date,
  preview: '$subject 的预览',
  seen: seen,
  flagged: false,
  answered: false,
  hasAttachments: hasAttachments,
  isDraft: isDraft,
);

MailEvent makeEvent(
  MailEventKind kind, {
  int? accountId,
  int? folderId,
  int? messageId,
  AccountStatus? status,
  String? error,
  int added = 0,
  bool hasMore = false,
}) => MailEvent(
  kind: kind,
  accountId: accountId,
  folderId: folderId,
  messageId: messageId,
  messageIds: Int64List(0),
  status: status,
  error: error,
  added: added,
  hasMore: hasMore,
);

UpdateCheck makeUpdate(
  String version, {
  bool newer = true,
  int? size = 24 * 1024 * 1024,
  bool downloaded = false,
}) => UpdateCheck(
  currentVersion: '0.5.2',
  latestVersion: version,
  newer: newer,
  publishedAt: '2026/12/24',
  notes: '这一版修复问题。\n## 问题修复\n- 修复崩溃',
  size: size,
  downloaded: downloaded,
);

UpdateProgress makeProgress(
  UpdateStageKind kind, {
  int received = 0,
  int total = 0,
  String? path,
  String? error,
}) => UpdateProgress(
  kind: kind,
  received: received,
  total: total,
  path: path,
  error: error,
);

class FakeRepository implements MailRepository {
  FakeRepository({
    List<AccountInfo>? accounts,
    Map<int, List<FolderInfo>>? folders,
    Map<int, List<MessageItem>>? messages,
    List<MailServerInfo>? servers,
  }) : accounts = accounts ?? [],
       folders = folders ?? {},
       messages = messages ?? {},
       servers = servers ?? [];

  final List<AccountInfo> accounts;

  /// 已配对的服务器（账户数与状态汇总在 [listServers] 里按 [accounts] 重算）
  final List<MailServerInfo> servers;

  /// 服务器 id → 服务器上本设备可见的账户
  final Map<int, List<RemoteAccountItem>> remoteAccounts = {};

  /// 下一次配对时服务器上的账户（配对成功后归到新服务器名下）
  List<RemoteAccountItem> nextRemoteAccounts = [];

  /// 下一次配对 / 重新配对失败的原因（null = 成功）
  PairFailure? pairFailure;

  /// 收到的配对参数与设备名
  final List<(PairInput, String)> pairRequests = [];

  /// 准备发送时的失败（null = 通过；没有收件人时总是失败）
  SendFailure? prepareFailure;

  /// 发信失败（null = 成功）
  SendFailure? sendFailure;

  /// 发信要花的时间（模拟连 SMTP）
  Duration sendDelay = Duration.zero;

  /// 草稿箱：草稿 id → 草稿（不含签名段，与 Rust 侧读出的一致）
  final Map<int, ComposeDraft> drafts = {};
  int _nextDraftId = 900;

  /// 发出去的邮件
  final List<ComposeDraft> sentMail = [];

  /// 检查更新的结果：异常时抛出；默认已是最新版
  UpdateCheck update = makeUpdate('0.5.2', newer: false);
  Object? updateError;

  /// 检查更新、下载相关的调用
  final List<String> updateCalls = [];

  /// 当前这次下载的进度流，由测试往里放事件
  StreamController<UpdateProgress>? updateDownload;

  /// 往来联系人（写信补全）
  List<AddressInfo> contacts = [];

  /// 读不出来的附件文件（保存草稿时报错）
  final Set<String> unreadableFiles = {};

  /// 在「已删除」里的邮件：再删就是彻底删除（删除成功的邮件也会加进来）
  final Set<int> trashed = {};

  /// 不为空时，删除、移动、标已读、星标等它完成才返回（测试操作进行中的界面）
  Completer<void>? writeGate;

  /// 删除、移动、标已读、星标的失败原因（null = 成功）
  String? writeError;

  /// 经服务器图片代理加载后的正文（`loadProxied: true` 时返回）
  final Map<int, HtmlBody> proxiedBodies = {};

  /// 经服务器图片代理加载要花的时间（模拟下载）
  Duration proxyDelay = const Duration(milliseconds: 300);

  /// 邮件 id → 新邮件通知内容
  final Map<int, NewMailNotice> notices = {};
  final Map<int, List<FolderInfo>> folders;

  /// 文件夹 id → 邮件（新的在前）
  final Map<int, List<MessageItem>> messages;
  final Map<int, BodyInfo> bodies = {};
  final StreamController<MailEvent> _events = StreamController.broadcast();

  /// 记录调用，测试断言用
  final List<String> calls = [];

  /// 下一次 addDirectAccount / addManualAccount 的连接测试结果（null = 通过）
  ProbeOutcome? failingProbe;

  /// addManualAccount 收到的请求
  final List<ManualAccountRequest> manualRequests = [];

  /// 邮件 id → HTML 正文（`remoteAllowed` 按调用参数与信任列表改写）
  final Map<int, HtmlBody> htmlBodies = {};

  /// 远程图片信任列表（小写）
  final Set<String> trustedSenders = {};

  void emit(MailEvent event) => _events.add(event);

  @override
  Stream<MailEvent> events() => _events.stream;

  @override
  Future<List<AccountInfo>> listAccounts() async => List.of(accounts);

  @override
  Future<ProviderInfo?> detectProvider(String email) async =>
      email.endsWith('@qq.com')
      ? const ProviderInfo(
          name: 'QQ 邮箱',
          secretLabel: '授权码',
          secretHint: '在 QQ 邮箱网页端开启 IMAP/SMTP 服务',
          imapHost: 'imap.qq.com',
          imapPort: 993,
          imapSecurity: ServerSecurity.tls,
          smtpHost: 'smtp.qq.com',
          smtpPort: 465,
          smtpSecurity: ServerSecurity.tls,
        )
      : null;

  @override
  Future<AddAccountOutcome> addDirectAccount({
    required String email,
    required String secret,
    String? displayName,
    bool skipProbe = false,
  }) async {
    calls.add('addDirectAccount($email, skipProbe=$skipProbe)');
    if (!skipProbe && failingProbe != null) {
      return AddAccountOutcome(probe: failingProbe);
    }
    final account = makeAccount(accounts.length + 1, email);
    accounts.add(account);
    folders[account.id] = [
      makeFolder(
        account.id * 100,
        account.id,
        '收件箱',
        role: FolderRoleKind.inbox,
      ),
    ];
    return AddAccountOutcome(account: account);
  }

  @override
  Future<AddAccountOutcome> addManualAccount(
    ManualAccountRequest request, {
    bool skipProbe = false,
  }) async {
    calls.add('addManualAccount(${request.email}, skipProbe=$skipProbe)');
    manualRequests.add(request);
    // 只模拟 Rust 侧的两条校验，其余见 mobile/rust 的测试
    if (request.imap.host.trim().isEmpty) throw '请填写 IMAP 服务器主机名';
    if (request.smtp.port <= 0 || request.smtp.port > 65535) {
      throw 'SMTP 端口需为 1–65535 之间的整数';
    }
    if (!skipProbe && failingProbe != null) {
      return AddAccountOutcome(probe: failingProbe);
    }
    final account = makeAccount(accounts.length + 1, request.email.trim());
    accounts.add(account);
    return AddAccountOutcome(account: account);
  }

  @override
  Future<void> removeAccount(int accountId) async {
    accounts.removeWhere((a) => a.id == accountId);
  }

  @override
  Future<AccountInfo> updateAccountProfile(
    int accountId, {
    required String displayName,
    required String signature,
  }) async {
    calls.add('updateAccountProfile($accountId, $displayName, $signature)');
    final index = accounts.indexWhere((a) => a.id == accountId);
    if (index < 0) throw '账户已不存在';
    final old = accounts[index];
    final updated = makeAccount(
      old.id,
      old.email,
      serverId: old.serverId,
      status: old.status,
      displayName: displayName.trim(),
      signature: signature.trim(),
    );
    accounts[index] = updated;
    return updated;
  }

  @override
  Future<List<FolderInfo>> listFolders(int accountId) async =>
      folders[accountId] ?? const [];

  @override
  Future<MessagePage> listMessages(
    int folderId, {
    required int offset,
    required int limit,
  }) async {
    final all = messages[folderId] ?? const [];
    final items = all.skip(offset).take(limit).toList();
    return MessagePage(items: items, hasMoreLocal: all.length > offset + limit);
  }

  MessageItem? _find(int id) {
    for (final list in messages.values) {
      for (final m in list) {
        if (m.id == id) return m;
      }
    }
    return null;
  }

  MessageDetail _detail(MessageItem m) => MessageDetail(
    item: m,
    to: const [AddressInfo(email: 'me@example.com')],
    cc: const [],
    bcc: const [],
    replyTo: const [],
    size: 1024,
    hasBody: bodies.containsKey(m.id),
    deleteIsPermanent: trashed.contains(m.id),
    senderAuthFailed: false,
  );

  @override
  Future<MessageDetail?> getMessage(int messageId) async {
    final m = _find(messageId);
    return m == null ? null : _detail(m);
  }

  @override
  Future<OpenedMessage> openMessage(int messageId) async {
    calls.add('openMessage($messageId)');
    final m = _find(messageId)!;
    final body = bodies[messageId];
    return OpenedMessage(
      detail: _detail(m),
      body: body,
      bodyRequested: body == null,
    );
  }

  @override
  Future<void> fetchBody(int messageId) async {
    calls.add('fetchBody($messageId)');
  }

  @override
  Future<BodyInfo?> getBody(int messageId) async => bodies[messageId];

  @override
  Future<HtmlBody?> getHtmlBody(
    int messageId, {
    bool allowRemote = false,
    bool loadProxied = false,
  }) async {
    calls.add(
      'getHtmlBody($messageId, allowRemote=$allowRemote'
      '${loadProxied ? ', loadProxied=true' : ''})',
    );
    final html = htmlBodies[messageId];
    if (html == null) return null;
    final trusted =
        html.senderEmail != null &&
        trustedSenders.contains(html.senderEmail!.toLowerCase());
    final allowed = allowRemote || trusted;
    // 经服务器的账户：放行后先返回拦截着图片的正文，带 loadProxied 再取经图片代理内嵌后的版本
    final relay = html.remoteViaServer;
    if (relay && allowed && loadProxied) await Future<void>.delayed(proxyDelay);
    final proxied = relay && allowed && loadProxied
        ? proxiedBodies[messageId]
        : null;
    return HtmlBody(
      html: proxied?.html ?? html.html,
      linkPrefix: html.linkPrefix,
      links: html.links,
      remoteImages: html.remoteImages,
      remoteAllowed: allowed,
      senderEmail: html.senderEmail,
      senderTrusted: trusted,
      senderTrustedUnverified: false,
      inlineOmitted: html.inlineOmitted,
      remoteViaServer: relay,
      proxyPending: relay && allowed && !loadProxied && html.remoteImages > 0,
      remoteLoaded: proxied?.remoteLoaded ?? 0,
      remoteFailed: proxied?.remoteFailed ?? 0,
    );
  }

  @override
  Future<void> setSenderTrusted(String email, bool trusted) async {
    calls.add('setSenderTrusted($email, $trusted)');
    if (trusted) {
      trustedSenders.add(email.toLowerCase());
    } else {
      trustedSenders.remove(email.toLowerCase());
    }
  }

  /// 简化版的 mail-core `inspect_link`：只放行 http / https / mailto，链接文字像域名但与真实主机不符时警告
  @override
  Future<LinkCheck> inspectLink(String href, String? text) async {
    calls.add('inspectLink($href, $text)');
    final uri = Uri.parse(href);
    if (uri.scheme == 'mailto') {
      return LinkCheck(url: href, isMailto: true, mailtoAddress: uri.path);
    }
    if (uri.scheme != 'http' && uri.scheme != 'https') {
      throw '不支持打开 ${uri.scheme}: 协议链接';
    }
    final shown = text?.trim();
    final deceptive =
        shown != null &&
        RegExp(r'^[\w.-]+\.[a-z]{2,}$').hasMatch(shown) &&
        shown.replaceFirst('www.', '') != uri.host.replaceFirst('www.', '');
    return LinkCheck(
      url: href,
      host: uri.host,
      isMailto: false,
      warning: deceptive
          ? '链接文字显示为「$shown」，但实际将打开域名「${uri.host}」，可能存在钓鱼风险。'
          : null,
    );
  }

  @override
  Future<ExportedAttachment> exportAttachment(
    int messageId,
    int index,
    String dir,
  ) async {
    calls.add('exportAttachment($messageId, $index, $dir)');
    final att = bodies[messageId]!.attachments.firstWhere(
      (a) => a.index == index,
    );
    return ExportedAttachment(
      path: '$dir/msg-$messageId-$index/${att.safeName}',
      safeName: att.safeName,
      mimeType: att.mimeType,
      size: att.size,
      dangerous: att.dangerous,
    );
  }

  Future<void> _write(String call) async {
    calls.add(call);
    await writeGate?.future;
    final error = writeError;
    if (error != null) throw error;
  }

  @override
  Future<void> setSeen(int messageId, bool seen) =>
      _write('setSeen($messageId, $seen)');

  @override
  Future<void> setFlagged(int messageId, bool flagged) =>
      _write('setFlagged($messageId, $flagged)');

  @override
  Future<bool> deleteMessage(
    int messageId, {
    required bool allowPermanent,
  }) async {
    await _write('deleteMessage($messageId, allowPermanent=$allowPermanent)');
    // 与 Rust 侧一样按当前位置判断，没确认过就不彻底删除
    if (trashed.add(messageId)) return false;
    if (!allowPermanent) throw '这次会彻底删除邮件，请再点一次「删除」并确认';
    return true;
  }

  @override
  Future<void> moveMessage(int messageId, int destFolderId) =>
      _write('moveMessage($messageId, $destFolderId)');

  @override
  Future<void> syncNow([int? accountId]) async {
    calls.add('syncNow($accountId)');
  }

  @override
  Future<void> syncFolder(int folderId) async {
    calls.add('syncFolder($folderId)');
  }

  @override
  Future<void> loadOlder(int folderId, {int limit = 100}) async {
    calls.add('loadOlder($folderId)');
  }

  @override
  Future<SyncRoundReport> syncRound({
    Duration timeout = const Duration(seconds: 60),
  }) async {
    calls.add('syncRound');
    return SyncRoundReport(
      newMail: const [],
      timedOut: false,
      accountCount: accounts.length,
      openedEngine: false,
    );
  }

  @override
  Future<List<NewMailNotice>> newMailNotices(List<int> messageIds) async {
    calls.add('newMailNotices($messageIds)');
    return [
      for (final id in messageIds)
        if (notices[id] != null) notices[id]!,
    ];
  }

  // ---- 写信（简化版的 mobile/rust/src/compose.rs） ----

  AccountInfo _account(int id) =>
      accounts.firstWhere((a) => a.id == id, orElse: () => throw '请先选择有效的发件账户');

  ComposeDraft _emptyDraft(AccountInfo account) {
    final block = signatureBlockOf(account.signature);
    return ComposeDraft(
      accountId: account.id,
      to: '',
      cc: '',
      bcc: '',
      subject: '',
      body: block,
      attachments: const [],
      signatureBlock: block,
      skippedAttachments: 0,
    );
  }

  /// 引用：有 HTML 正文时保留排版（放进 quote），否则把纯文本引用接在签名后面
  ComposeDraft _quoted(
    MessageItem m, {
    required String to,
    required String cc,
    required String subject,
    required String header,
    int? replyTo,
  }) {
    final account = _account(m.accountId);
    final block = signatureBlockOf(account.signature);
    final text = bodies[m.id]?.text ?? m.preview;
    final plain = '$header\n${text.split('\n').map((l) => '> $l').join('\n')}';
    final html = htmlBodies[m.id]?.html;
    return ComposeDraft(
      accountId: account.id,
      to: to,
      cc: cc,
      bcc: '',
      subject: subject,
      body: html == null ? '$block\n\n$plain' : block,
      quote: html == null
          ? null
          : ComposeQuote(header: header, plain: plain, html: html),
      replyToMessageId: replyTo,
      inReplyTo: replyTo == null ? null : 'msg-${m.id}@example.com',
      attachments: const [],
      signatureBlock: block,
      skippedAttachments: 0,
    );
  }

  @override
  Future<ComposeDraft> newDraft(int accountId) async {
    calls.add('newDraft($accountId)');
    return _emptyDraft(_account(accountId));
  }

  @override
  Future<ComposeDraft> replyDraft(
    int messageId, {
    required bool replyAll,
  }) async {
    calls.add('replyDraft($messageId, all=$replyAll)');
    final m = _find(messageId)!;
    final self = _account(m.accountId).email;
    return _quoted(
      m,
      to: m.from!.email,
      cc: replyAll
          ? _detail(m).to.map((a) => a.email).where((e) => e != self).join(', ')
          : '',
      subject: 'Re: ${m.subject}',
      header: '在 ${m.date}，${m.from!.name} 写道：',
      replyTo: m.id,
    );
  }

  /// 转发时本机没有数据的附件个数
  int forwardSkipped = 0;

  @override
  Future<ComposeDraft> forwardDraft(int messageId) async {
    calls.add('forwardDraft($messageId)');
    final m = _find(messageId)!;
    final draft = _quoted(
      m,
      to: '',
      cc: '',
      subject: 'Fwd: ${m.subject}',
      header: '---------- 转发的邮件 ----------',
    );
    return ComposeDraft(
      accountId: draft.accountId,
      to: draft.to,
      cc: draft.cc,
      bcc: draft.bcc,
      subject: draft.subject,
      body: draft.body,
      quote: draft.quote,
      attachments: [
        for (final a
            in bodies[messageId]?.attachments ?? const <AttachmentInfo>[])
          if (!a.inline)
            ComposeAttachment(
              filename: a.safeName,
              mimeType: a.mimeType,
              size: a.size,
              messageId: messageId,
              index: a.index,
            ),
      ],
      signatureBlock: draft.signatureBlock,
      skippedAttachments: forwardSkipped,
    );
  }

  @override
  Future<ComposeDraft> loadDraft(int draftId) async {
    calls.add('loadDraft($draftId)');
    final draft = drafts[draftId];
    if (draft == null) throw '这封草稿已不存在（可能已经发出或删除）';
    return draft;
  }

  FolderInfo? _draftsFolder(int accountId) {
    for (final f in folders[accountId] ?? const <FolderInfo>[]) {
      if (f.role == FolderRoleKind.drafts) return f;
    }
    return null;
  }

  /// 草稿箱的邮件列表里加上 / 去掉这封草稿，并像 Rust 侧一样发 MessagesUpdated
  void _syncDraftList(int draftId, ComposeDraft? draft) {
    for (final entry in messages.entries) {
      final before = entry.value.length;
      entry.value.removeWhere((m) => m.id == draftId);
      if (entry.value.length != before) {
        emit(makeEvent(MailEventKind.messagesUpdated, folderId: entry.key));
      }
    }
    if (draft == null) return;
    final folder = _draftsFolder(draft.accountId);
    if (folder == null) return;
    (messages[folder.id] ??= []).insert(
      0,
      makeMessage(
        draftId,
        folder.id,
        draft.subject,
        accountId: draft.accountId,
        seen: true,
        isDraft: true,
        hasAttachments: draft.attachments.isNotEmpty,
      ),
    );
    emit(
      makeEvent(
        MailEventKind.messagesUpdated,
        accountId: draft.accountId,
        folderId: folder.id,
      ),
    );
  }

  @override
  Future<ComposeDraft> saveDraft(ComposeDraft draft) async {
    calls.add('saveDraft(${draft.to}, ${draft.subject})');
    _account(draft.accountId);
    for (final a in draft.attachments) {
      if (a.path != null && unreadableFiles.contains(a.path)) {
        throw '读取附件「${a.filename}」失败，请移除后重新添加';
      }
    }
    final id = draft.draftId ?? _nextDraftId++;
    final saved = ComposeDraft(
      draftId: id,
      accountId: draft.accountId,
      to: draft.to,
      cc: draft.cc,
      bcc: draft.bcc,
      subject: draft.subject,
      body: draft.body,
      quote: draft.quote,
      replyToMessageId: draft.replyToMessageId,
      inReplyTo: draft.inReplyTo,
      references: draft.references,
      attachments: [
        for (var i = 0; i < draft.attachments.length; i++)
          ComposeAttachment(
            filename: draft.attachments[i].filename,
            mimeType: draft.attachments[i].mimeType,
            size: draft.attachments[i].size,
            messageId: id,
            index: i,
          ),
      ],
      signatureBlock: '',
      skippedAttachments: 0,
    );
    drafts[id] = saved;
    _syncDraftList(id, saved);
    return saved.copyWith(signatureBlock: draft.signatureBlock);
  }

  @override
  Future<void> deleteDraft(int draftId) async {
    calls.add('deleteDraft($draftId)');
    drafts.remove(draftId);
    _syncDraftList(draftId, null);
  }

  @override
  Future<ComposeDraft> prepareSend(ComposeDraft draft) async {
    calls.add('prepareSend(${draft.to}, ${draft.subject})');
    if ('${draft.to}${draft.cc}${draft.bcc}'.trim().isEmpty) {
      throw const SendFailure('请至少填写一位收件人');
    }
    final failure = prepareFailure;
    if (failure != null) throw failure;
    return saveDraft(draft);
  }

  @override
  Future<SentInfo> sendDraft(int draftId) async {
    calls.add('sendDraft($draftId)');
    if (sendDelay > Duration.zero) await Future<void>.delayed(sendDelay);
    final draft = drafts[draftId];
    if (draft == null) throw const SendFailure('这封邮件已不在草稿箱里（可能已经发出或删除）');
    final failure = sendFailure;
    if (failure != null) throw failure;
    drafts.remove(draftId);
    _syncDraftList(draftId, null);
    sentMail.add(draft);
    return const SentInfo(messageIdHeader: 'test@example.com');
  }

  @override
  Future<List<AddressInfo>> knownContacts({int limit = 200}) async =>
      contacts.take(limit).toList();

  // ---- 邮件服务器 ----

  /// 简化版的 `parse_pair_link`：只认 `minimail://pair?url=…&code=…[&pin=…]`
  @override
  Future<PairLinkInfo> parsePairLink(String link) async {
    calls.add('parsePairLink($link)');
    final uri = Uri.tryParse(link.trim());
    final url = uri?.queryParameters['url'];
    final code = uri?.queryParameters['code'];
    if (uri == null ||
        uri.scheme != 'minimail' ||
        uri.host != 'pair' ||
        url == null ||
        code == null) {
      throw '这不是 Mini Mail 的配对链接（应以 minimail://pair? 开头）';
    }
    return PairLinkInfo(
      baseUrl: url,
      code: code,
      pin: uri.queryParameters['pin'],
    );
  }

  @override
  Future<PairOutcome> pairServer(
    PairInput input, {
    required String deviceName,
  }) async {
    calls.add('pairServer');
    pairRequests.add((input, deviceName));
    final failure = pairFailure;
    if (failure != null) return PairOutcome(failure: failure);
    final link = input.link;
    final baseUrl = link != null && link.trim().isNotEmpty
        ? (await parsePairLink(link)).baseUrl
        : input.baseUrl;
    final host = Uri.parse(baseUrl).host;
    final server = makeServer(
      servers.isEmpty ? 1 : servers.last.id + 1,
      host,
      baseUrl: baseUrl,
    );
    servers.add(server);
    remoteAccounts[server.id] = nextRemoteAccounts;
    return PairOutcome(server: server);
  }

  @override
  Future<PairOutcome> repairServer(
    int serverId,
    PairInput input, {
    required String deviceName,
  }) async {
    calls.add('repairServer($serverId)');
    pairRequests.add((input, deviceName));
    final failure = pairFailure;
    if (failure != null) return PairOutcome(failure: failure);
    final index = servers.indexWhere((s) => s.id == serverId);
    final old = servers[index];
    // 真实实现里同步引擎重连后报告新状态；这里直接把名下账户恢复为空闲
    for (var i = 0; i < accounts.length; i++) {
      final a = accounts[i];
      if (a.serverId == serverId) {
        accounts[i] = makeAccount(a.id, a.email, serverId: serverId);
      }
    }
    servers[index] = makeServer(
      old.id,
      old.name,
      baseUrl: old.baseUrl,
      health: ServerHealthKind.idle,
    );
    return PairOutcome(server: await getServer(serverId));
  }

  MailServerInfo _summarize(MailServerInfo s) {
    final owned = accounts.where((a) => a.serverId == s.id).toList();
    final kinds = owned.map((a) => a.status.kind).toSet();
    final health = s.health == ServerHealthKind.needsRepair
        ? ServerHealthKind.needsRepair
        : owned.isEmpty
        ? ServerHealthKind.noAccounts
        : kinds.contains(SyncStateKind.authFailed)
        ? ServerHealthKind.needsRepair
        : kinds.contains(SyncStateKind.error)
        ? ServerHealthKind.error
        : kinds.contains(SyncStateKind.listening)
        ? ServerHealthKind.connected
        : ServerHealthKind.idle;
    return MailServerInfo(
      id: s.id,
      name: s.name,
      baseUrl: s.baseUrl,
      tlsPin: s.tlsPin,
      accountCount: owned.length,
      accountEmails: [for (final a in owned) a.email],
      health: health,
      healthLabel: _healthLabel(health),
      healthDetail: s.healthDetail,
      createdAt: s.createdAt,
    );
  }

  @override
  Future<List<MailServerInfo>> listServers() async => [
    for (final s in servers) _summarize(s),
  ];

  @override
  Future<MailServerInfo> getServer(int serverId) async {
    for (final s in servers) {
      if (s.id == serverId) return _summarize(s);
    }
    throw '找不到这台邮件服务器（id=$serverId）';
  }

  @override
  Future<List<RemoteAccountItem>> listRemoteAccounts(int serverId) async {
    calls.add('listRemoteAccounts($serverId)');
    return List.of(remoteAccounts[serverId] ?? const []);
  }

  @override
  Future<List<AccountInfo>> addRemoteAccounts(
    int serverId,
    List<int> remoteIds,
  ) async {
    calls.add('addRemoteAccounts($serverId, $remoteIds)');
    if (remoteIds.isEmpty) throw '请先勾选要添加的账户';
    final list = remoteAccounts[serverId] ?? [];
    final added = <AccountInfo>[];
    for (final id in remoteIds) {
      final index = list.indexWhere((r) => r.remoteId == id);
      final remote = list[index];
      final account = makeAccount(
        accounts.isEmpty ? 1 : accounts.last.id + 1,
        remote.email,
        serverId: serverId,
      );
      accounts.add(account);
      added.add(account);
      list[index] = makeRemote(
        remote.remoteId,
        remote.email,
        state: RemoteAccountStateKind.added,
        note: '已添加到本机',
        localAccountId: account.id,
      );
    }
    return added;
  }

  @override
  Future<MailServerInfo> renameServer(int serverId, String name) async {
    calls.add('renameServer($serverId, $name)');
    if (name.trim().isEmpty) throw '服务器名称不能为空';
    final index = servers.indexWhere((s) => s.id == serverId);
    final old = servers[index];
    servers[index] = makeServer(
      old.id,
      name.trim(),
      baseUrl: old.baseUrl,
      health: old.health,
    );
    return getServer(serverId);
  }

  @override
  Future<void> removeServer(int serverId) async {
    calls.add('removeServer($serverId)');
    servers.removeWhere((s) => s.id == serverId);
    accounts.removeWhere((a) => a.serverId == serverId);
    remoteAccounts.remove(serverId);
  }

  @override
  Future<String> appVersion() async => '0.5.2';

  @override
  Future<UpdateCheck> checkUpdate(String updatesDir) async {
    updateCalls.add('check');
    final error = updateError;
    if (error != null) throw error;
    return update;
  }

  @override
  Stream<UpdateProgress> downloadUpdate(String updatesDir) {
    updateCalls.add('download($updatesDir)');
    return (updateDownload = StreamController<UpdateProgress>()).stream;
  }

  @override
  Future<void> cancelUpdateDownload() async {
    updateCalls.add('cancel');
    updateDownload?.add(makeProgress(UpdateStageKind.cancelled));
  }

  @override
  Future<void> cleanupUpdates(String updatesDir) async {
    updateCalls.add('cleanup($updatesDir)');
  }
}
