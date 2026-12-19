// 测试用的内存假仓库：数据都在内存里，事件由测试经 [FakeRepository.emit] 手动发出；不需要 Rust 动态库。

import 'dart:async';

import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart'
    show Int64List;
import 'package:mini_mail/data/repository.dart';

AccountInfo makeAccount(int id, String email, {AccountStatus? status}) =>
    AccountInfo(
      id: id,
      email: email,
      displayName: email.split('@').first,
      label: email.split('@').first,
      source: AccountSourceKind.direct,
      imapHost: 'imap.example.com',
      smtpHost: 'smtp.example.com',
      status: status ?? const AccountStatus(kind: SyncStateKind.idle),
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
  hasAttachments: false,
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

class FakeRepository implements MailRepository {
  FakeRepository({
    List<AccountInfo>? accounts,
    Map<int, List<FolderInfo>>? folders,
    Map<int, List<MessageItem>>? messages,
  }) : accounts = accounts ?? [],
       folders = folders ?? {},
       messages = messages ?? {};

  final List<AccountInfo> accounts;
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
    deleteIsPermanent: false,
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
  }) async {
    calls.add('getHtmlBody($messageId, allowRemote=$allowRemote)');
    final html = htmlBodies[messageId];
    if (html == null) return null;
    final trusted =
        html.senderEmail != null &&
        trustedSenders.contains(html.senderEmail!.toLowerCase());
    return HtmlBody(
      html: html.html,
      linkPrefix: html.linkPrefix,
      links: html.links,
      remoteImages: html.remoteImages,
      remoteAllowed: allowRemote || trusted,
      senderEmail: html.senderEmail,
      senderTrusted: trusted,
      senderTrustedUnverified: false,
      inlineOmitted: html.inlineOmitted,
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

  @override
  Future<void> setSeen(int messageId, bool seen) async {
    calls.add('setSeen($messageId, $seen)');
  }

  @override
  Future<void> setFlagged(int messageId, bool flagged) async {
    calls.add('setFlagged($messageId, $flagged)');
  }

  @override
  Future<bool> deleteMessage(int messageId) async {
    calls.add('deleteMessage($messageId)');
    return false;
  }

  @override
  Future<void> moveMessage(int messageId, int destFolderId) async {
    calls.add('moveMessage($messageId, $destFolderId)');
  }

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
  Future<SentInfo> sendMessage(SendRequest request) async {
    calls.add('sendMessage(${request.to}, ${request.subject})');
    if (request.to.trim().isEmpty) throw '请至少填写一位收件人';
    return const SentInfo(messageIdHeader: 'test@example.com');
  }
}
