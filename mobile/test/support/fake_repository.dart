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

  /// 下一次 addDirectAccount 的连接测试结果（null = 通过）
  ProbeOutcome? failingProbe;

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
          smtpHost: 'smtp.qq.com',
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
