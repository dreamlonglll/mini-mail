// [MailRepository] 的真实实现：一层薄转发到 flutter_rust_bridge 生成的函数（`lib/src/rust/api/*`）。
// 业务逻辑（同步、回写顺序、MIME、预设匹配）全在 Rust / mail-core 里，这里不加任何规则。

// flutter_rust_bridge 把 `Vec<i64>` 映射成 Int64List
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart'
    show Int64List;

import '../src/rust/api/accounts.dart' as rust_accounts;
import '../src/rust/api/app.dart' as rust_app;
import '../src/rust/api/attachments.dart' as rust_attachments;
import '../src/rust/api/compose.dart' as rust_compose;
import '../src/rust/api/mailbox.dart' as rust_mailbox;
import '../src/rust/api/reader.dart' as rust_reader;
import '../src/rust/api/servers.dart' as rust_servers;
import '../src/rust/api/update.dart' as rust_update;
import 'repository.dart';

/// 只给测试构建用：`--dart-define=MINI_MAIL_UPDATE_API=http://127.0.0.1:8099/releases` 把检查更新指到本机的假服务器。
/// 正式打包（scripts/build_release.py）不传，为空时用 GitHub 官方地址
const String _updateApi = String.fromEnvironment('MINI_MAIL_UPDATE_API');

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
  Future<AccountInfo> updateAccountProfile(
    int accountId, {
    required String displayName,
    required String signature,
  }) => rust_accounts.updateAccountProfile(
    accountId: accountId,
    displayName: displayName,
    signature: signature,
  );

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
  Future<HtmlBody?> getHtmlBody(
    int messageId, {
    bool allowRemote = false,
    bool loadProxied = false,
  }) => rust_reader.getHtmlBody(
    messageId: messageId,
    allowRemote: allowRemote,
    loadProxied: loadProxied,
  );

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
  Future<bool> deleteMessage(int messageId, {required bool allowPermanent}) =>
      rust_mailbox.deleteMessage(
        messageId: messageId,
        allowPermanent: allowPermanent,
      );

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
  Future<SyncRoundReport> syncRound({
    Duration timeout = const Duration(seconds: 60),
  }) => rust_mailbox.syncRound(timeoutSecs: timeout.inSeconds);

  @override
  Future<List<NewMailNotice>> newMailNotices(List<int> messageIds) =>
      rust_mailbox.newMailNotices(messageIds: Int64List.fromList(messageIds));

  @override
  Future<ComposeDraft> newDraft(int accountId) =>
      rust_compose.newDraft(accountId: accountId);

  @override
  Future<ComposeDraft> replyDraft(int messageId, {required bool replyAll}) =>
      rust_compose.replyDraft(messageId: messageId, replyAll: replyAll);

  @override
  Future<ComposeDraft> forwardDraft(int messageId) =>
      rust_compose.forwardDraft(messageId: messageId);

  @override
  Future<ComposeDraft> loadDraft(int draftId) =>
      rust_compose.loadDraft(draftId: draftId);

  @override
  Future<ComposeDraft> saveDraft(ComposeDraft draft) =>
      rust_compose.saveDraft(draft: draft);

  @override
  Future<void> deleteDraft(int draftId) =>
      rust_compose.deleteDraft(draftId: draftId);

  @override
  Future<ComposeDraft> prepareSend(ComposeDraft draft) async {
    final outcome = await rust_compose.prepareSend(draft: draft);
    final saved = outcome.draft;
    if (saved != null) return saved;
    throw SendFailure(
      outcome.error ?? '发送失败',
      repairServerId: outcome.repairServerId,
    );
  }

  @override
  Future<SentInfo> sendDraft(int draftId) async {
    final outcome = await rust_compose.sendDraft(draftId: draftId);
    final sent = outcome.sent;
    if (sent != null) return sent;
    throw SendFailure(
      outcome.error ?? '发送失败',
      repairServerId: outcome.repairServerId,
    );
  }

  @override
  Future<List<AddressInfo>> knownContacts({int limit = 200}) =>
      rust_compose.knownContacts(limit: limit);

  @override
  Future<PairLinkInfo> parsePairLink(String link) =>
      rust_servers.parsePairLink(link: link);

  @override
  Future<PairOutcome> pairServer(
    PairInput input, {
    required String deviceName,
  }) => rust_servers.pairServer(input: input, deviceName: deviceName);

  @override
  Future<PairOutcome> repairServer(
    int serverId,
    PairInput input, {
    required String deviceName,
  }) => rust_servers.repairServer(
    serverId: serverId,
    input: input,
    deviceName: deviceName,
  );

  @override
  Future<List<MailServerInfo>> listServers() => rust_servers.listServers();

  @override
  Future<MailServerInfo> getServer(int serverId) =>
      rust_servers.getServer(serverId: serverId);

  @override
  Future<List<RemoteAccountItem>> listRemoteAccounts(int serverId) =>
      rust_servers.listRemoteAccounts(serverId: serverId);

  @override
  Future<List<AccountInfo>> addRemoteAccounts(
    int serverId,
    List<int> remoteIds,
  ) => rust_servers.addRemoteAccounts(
    serverId: serverId,
    remoteIds: Int64List.fromList(remoteIds),
  );

  @override
  Future<MailServerInfo> renameServer(int serverId, String name) =>
      rust_servers.renameServer(serverId: serverId, name: name);

  @override
  Future<void> removeServer(int serverId) =>
      rust_servers.removeServer(serverId: serverId);

  @override
  Future<String> appVersion() => rust_update.appVersion();

  @override
  Future<UpdateCheck> checkUpdate(String updatesDir) => rust_update.checkUpdate(
    updatesDir: updatesDir,
    apiUrl: _updateApi.isEmpty ? null : _updateApi,
  );

  @override
  Stream<UpdateProgress> downloadUpdate(String updatesDir) =>
      rust_update.downloadUpdate(updatesDir: updatesDir);

  @override
  Future<void> cancelUpdateDownload() => rust_update.cancelUpdateDownload();

  @override
  Future<void> cleanupUpdates(String updatesDir) =>
      rust_update.cleanupUpdates(updatesDir: updatesDir);
}
