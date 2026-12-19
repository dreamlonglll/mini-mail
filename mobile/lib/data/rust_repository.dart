// [MailRepository] 的真实实现：一层薄转发到 flutter_rust_bridge 生成的函数（`lib/src/rust/api/*`）。
// 业务逻辑（同步、回写顺序、MIME、预设匹配）全在 Rust / mail-core 里，这里不加任何规则。

import '../src/rust/api/accounts.dart' as rust_accounts;
import '../src/rust/api/app.dart' as rust_app;
import '../src/rust/api/attachments.dart' as rust_attachments;
import '../src/rust/api/compose.dart' as rust_compose;
import '../src/rust/api/mailbox.dart' as rust_mailbox;
import '../src/rust/api/reader.dart' as rust_reader;
import 'repository.dart';

class RustMailRepository implements MailRepository {
  RustMailRepository();

  @override
  Stream<MailEvent> events() => rust_app.mailEvents();

  @override
  Future<List<AccountInfo>> listAccounts() => rust_accounts.listAccounts();

  @override
  Future<ProviderInfo?> detectProvider(String email) =>
      rust_accounts.detectProvider(email: email);

  @override
  Future<AddAccountOutcome> addDirectAccount({
    required String email,
    required String secret,
    String? displayName,
    bool skipProbe = false,
  }) => rust_accounts.addDirectAccount(
    email: email,
    secret: secret,
    displayName: displayName,
    skipProbe: skipProbe,
  );

  @override
  Future<AddAccountOutcome> addManualAccount(
    ManualAccountRequest request, {
    bool skipProbe = false,
  }) => rust_accounts.addManualAccount(request: request, skipProbe: skipProbe);

  @override
  Future<void> removeAccount(int accountId) =>
      rust_accounts.removeAccount(accountId: accountId);

  @override
  Future<List<FolderInfo>> listFolders(int accountId) =>
      rust_mailbox.listFolders(accountId: accountId);

  @override
  Future<MessagePage> listMessages(
    int folderId, {
    required int offset,
    required int limit,
  }) => rust_mailbox.listMessages(
    folderId: folderId,
    offset: offset,
    limit: limit,
  );

  @override
  Future<MessageDetail?> getMessage(int messageId) =>
      rust_mailbox.getMessage(messageId: messageId);

  @override
  Future<OpenedMessage> openMessage(int messageId) =>
      rust_mailbox.openMessage(messageId: messageId);

  @override
  Future<void> fetchBody(int messageId) =>
      rust_mailbox.fetchBody(messageId: messageId);

  @override
  Future<BodyInfo?> getBody(int messageId) =>
      rust_mailbox.getBody(messageId: messageId);

  @override
  Future<HtmlBody?> getHtmlBody(int messageId, {bool allowRemote = false}) =>
      rust_reader.getHtmlBody(messageId: messageId, allowRemote: allowRemote);

  @override
  Future<void> setSenderTrusted(String email, bool trusted) =>
      rust_reader.setSenderTrusted(email: email, trusted: trusted);

  @override
  Future<LinkCheck> inspectLink(String href, String? text) =>
      rust_reader.inspectLink(href: href, text: text);

  @override
  Future<ExportedAttachment> exportAttachment(
    int messageId,
    int index,
    String dir,
  ) => rust_attachments.exportAttachment(
    messageId: messageId,
    index: index,
    dir: dir,
  );

  @override
  Future<void> setSeen(int messageId, bool seen) =>
      rust_mailbox.setSeen(messageId: messageId, seen: seen);

  @override
  Future<void> setFlagged(int messageId, bool flagged) =>
      rust_mailbox.setFlagged(messageId: messageId, flagged: flagged);

  @override
  Future<bool> deleteMessage(int messageId) =>
      rust_mailbox.deleteMessage(messageId: messageId);

  @override
  Future<void> moveMessage(int messageId, int destFolderId) => rust_mailbox
      .moveMessage(messageId: messageId, destFolderId: destFolderId);

  @override
  Future<void> syncNow([int? accountId]) =>
      rust_mailbox.syncNow(accountId: accountId);

  @override
  Future<void> syncFolder(int folderId) =>
      rust_mailbox.syncFolder(folderId: folderId);

  @override
  Future<void> loadOlder(int folderId, {int limit = 100}) =>
      rust_mailbox.loadOlder(folderId: folderId, limit: limit);

  @override
  Future<SentInfo> sendMessage(SendRequest request) =>
      rust_compose.sendMessage(request: request);
}
