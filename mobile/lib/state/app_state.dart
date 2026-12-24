// 整个 App 共享的状态：账户列表（含同步状态）、已配对的邮件服务器，以及同步事件的分发。
//
// 状态管理用 provider（ChangeNotifier）：数据都在 Rust 的本地库里，Dart 侧只缓存当前页面要显示的一小部分，
// 不需要 riverpod 的依赖图与自动销毁；与 mini-todo 手机版同一套写法，两边可以互相参照。
//
// 事件：订阅一次 [MailRepository.events]，账户状态在这里合并进账户列表，其余事件原样转发到 [events]
// （广播流），由各页面按自己关心的账户 / 文件夹 / 邮件过滤。经服务器的账户状态变了，服务器列表（状态汇总）也重读一次。
//
// 每个账户的收件箱（账户页直接进收件箱、显示未读数）也缓存在这里，这个账户的文件夹或邮件有变化时重读。

import 'dart:async';

import 'package:flutter/foundation.dart';

import '../data/repository.dart';

/// 一次 [AppState.reloadAccounts] 进行期间收到的变化。读到的列表可能是变化之前的，读完要把这些补上，
/// 否则账户会一直停在旧状态（例如服务器早就连上了，账户还写着连不上）
class _MissedChanges {
  final Map<int, AccountStatus> statuses = {};
  final Set<int> inboxes = {};
}

class AppState extends ChangeNotifier {
  AppState(this.repo);

  final MailRepository repo;

  List<AccountInfo> _accounts = const [];
  List<MailServerInfo> _servers = const [];
  bool _loaded = false;
  String? _loadError;
  StreamSubscription<MailEvent>? _subscription;
  final StreamController<MailEvent> _events = StreamController.broadcast();
  bool _disposed = false;
  Timer? _serversReload;
  Map<int, FolderInfo> _inboxes = const {};
  final Set<int> _staleInboxes = {};
  Timer? _inboxReload;

  /// 正在进行的 [reloadAccounts] 各自记下期间的变化
  final List<_MissedChanges> _reloads = [];

  /// 账户列表（与本地库同序）
  List<AccountInfo> get accounts => _accounts;

  /// 已配对的邮件服务器（与本地库同序）
  List<MailServerInfo> get servers => _servers;

  /// 第一次加载完成（成功或失败）
  bool get loaded => _loaded;

  String? get loadError => _loadError;

  /// 同步事件（广播）。账户状态已经合并进 [accounts]，这里也照常转发
  Stream<MailEvent> get events => _events.stream;

  AccountInfo? accountById(int id) {
    for (final a in _accounts) {
      if (a.id == id) return a;
    }
    return null;
  }

  /// 账户的收件箱；还没同步出文件夹时为 null
  FolderInfo? inboxOf(int accountId) => _inboxes[accountId];

  MailServerInfo? serverById(int id) {
    for (final s in _servers) {
      if (s.id == id) return s;
    }
    return null;
  }

  /// 要重新配对的服务器：名下有账户授权失效（令牌失效、证书变化），或本机没有它的设备令牌
  List<MailServerInfo> get serversNeedingRepair {
    final ids = <int>{
      for (final a in _accounts)
        if (a.source == AccountSourceKind.relay &&
            a.serverId != null &&
            a.status.kind == SyncStateKind.authFailed)
          a.serverId!,
      for (final s in _servers)
        if (s.health == ServerHealthKind.needsRepair) s.id,
    };
    return [
      for (final s in _servers)
        if (ids.contains(s.id)) s,
    ];
  }

  /// 订阅同步事件并读出账户与服务器列表。App 启动时调用一次
  Future<void> start() async {
    _subscription ??= repo.events().listen(
      _onEvent,
      onError: (Object e) => debugPrint('同步事件流出错：$e'),
    );
    await reloadAccounts();
  }

  /// 重读账户与服务器列表
  Future<void> reloadAccounts() async {
    final missed = _MissedChanges();
    _reloads.add(missed);
    try {
      final list = await repo.listAccounts();
      final servers = await repo.listServers();
      // 和账户一起读好再通知：未读数晚一步到的话，账户卡片会先矮后高
      final inboxes = await _readInboxes([for (final a in list) a.id]);
      if (_disposed) return;
      _inboxes = inboxes;
      _accounts = List.unmodifiable([
        for (final a in list)
          if (missed.statuses[a.id] case final status?)
            _withStatus(a, status)
          else
            a,
      ]);
      _servers = List.unmodifiable(servers);
      _loadError = null;
    } catch (e) {
      if (_disposed) return;
      _loadError = errorText(e);
    } finally {
      _reloads.remove(missed);
    }
    _loaded = true;
    notifyListeners();
    if (missed.statuses.keys.any(_isRelay)) _scheduleServersReload();
    if (missed.inboxes.isNotEmpty) _scheduleInboxReload(missed.inboxes);
  }

  /// 读出这些账户的收件箱；某个账户读不到就没有它
  Future<Map<int, FolderInfo>> _readInboxes(List<int> accountIds) async {
    final result = <int, FolderInfo>{};
    await Future.wait([
      for (final id in accountIds)
        () async {
          try {
            for (final folder in await repo.listFolders(id)) {
              if (folder.role != FolderRoleKind.inbox) continue;
              result[id] = folder;
              break;
            }
          } catch (e) {
            debugPrint('读取账户 $id 的收件箱失败：$e');
          }
        }(),
    ]);
    return result;
  }

  Future<void> _reloadStaleInboxes() async {
    final ids = _staleInboxes.toList();
    _staleInboxes.clear();
    final fresh = await _readInboxes(ids);
    if (_disposed) return;
    final next = {..._inboxes}..addAll(fresh);
    if (mapEquals(next, _inboxes)) return;
    _inboxes = next;
    notifyListeners();
  }

  Future<void> reloadServers() async {
    try {
      final servers = await repo.listServers();
      if (_disposed) return;
      _servers = List.unmodifiable(servers);
      notifyListeners();
    } catch (e) {
      debugPrint('读取邮件服务器失败：$e');
    }
  }

  /// 添加直连账户；成功（`account` 非空）时刷新账户列表
  Future<AddAccountOutcome> addDirectAccount({
    required String email,
    required String secret,
    String? displayName,
    bool skipProbe = false,
  }) async {
    final outcome = await repo.addDirectAccount(
      email: email,
      secret: secret,
      displayName: displayName,
      skipProbe: skipProbe,
    );
    if (outcome.account != null) await reloadAccounts();
    return outcome;
  }

  /// 添加手动填写服务器的直连账户；成功（`account` 非空）时刷新账户列表
  Future<AddAccountOutcome> addManualAccount(
    ManualAccountRequest request, {
    bool skipProbe = false,
  }) async {
    final outcome = await repo.addManualAccount(request, skipProbe: skipProbe);
    if (outcome.account != null) await reloadAccounts();
    return outcome;
  }

  Future<void> removeAccount(int accountId) async {
    await repo.removeAccount(accountId);
    await reloadAccounts();
  }

  /// 改发件人名称与邮件签名；成功后刷新账户列表
  Future<AccountInfo> updateAccountProfile(
    int accountId, {
    required String displayName,
    required String signature,
  }) async {
    final account = await repo.updateAccountProfile(
      accountId,
      displayName: displayName,
      signature: signature,
    );
    await reloadAccounts();
    return account;
  }

  // ---- 邮件服务器 ----

  /// 配对；成功时刷新服务器列表
  Future<PairOutcome> pairServer(
    PairInput input, {
    required String deviceName,
  }) async {
    final outcome = await repo.pairServer(input, deviceName: deviceName);
    if (outcome.server != null) await reloadServers();
    return outcome;
  }

  /// 重新配对；成功时刷新账户与服务器（名下账户的授权失效状态随后由同步引擎更新）
  Future<PairOutcome> repairServer(
    int serverId,
    PairInput input, {
    required String deviceName,
  }) async {
    final outcome = await repo.repairServer(
      serverId,
      input,
      deviceName: deviceName,
    );
    if (outcome.server != null) await reloadAccounts();
    return outcome;
  }

  /// 添加服务器上勾选的账户；成功后刷新账户与服务器
  Future<List<AccountInfo>> addRemoteAccounts(
    int serverId,
    List<int> remoteIds,
  ) async {
    final added = await repo.addRemoteAccounts(serverId, remoteIds);
    await reloadAccounts();
    return added;
  }

  Future<MailServerInfo> renameServer(int serverId, String name) async {
    final server = await repo.renameServer(serverId, name);
    await reloadServers();
    return server;
  }

  Future<void> removeServer(int serverId) async {
    await repo.removeServer(serverId);
    await reloadAccounts();
  }

  bool _isRelay(int accountId) =>
      accountById(accountId)?.source == AccountSourceKind.relay;

  /// 服务器的状态汇总跟着账户状态变：合并短时间内的多次变化
  void _scheduleServersReload() {
    _serversReload?.cancel();
    _serversReload = Timer(const Duration(milliseconds: 500), reloadServers);
  }

  /// 同步时一连串事件合并成一次重读
  void _scheduleInboxReload(Iterable<int> accountIds) {
    _staleInboxes.addAll(accountIds);
    _inboxReload?.cancel();
    _inboxReload = Timer(
      const Duration(milliseconds: 200),
      _reloadStaleInboxes,
    );
  }

  void _onEvent(MailEvent event) {
    if (_disposed) return;
    if (event.kind == MailEventKind.accountState &&
        event.accountId != null &&
        event.status != null) {
      for (final reload in _reloads) {
        reload.statuses[event.accountId!] = event.status!;
      }
      final index = _accounts.indexWhere((a) => a.id == event.accountId);
      if (index >= 0) {
        final next = [..._accounts];
        next[index] = _withStatus(_accounts[index], event.status!);
        _accounts = List.unmodifiable(next);
        notifyListeners();
        if (_isRelay(event.accountId!)) _scheduleServersReload();
      }
    }
    if (event.accountId != null &&
        (event.kind == MailEventKind.foldersUpdated ||
            event.kind == MailEventKind.messagesUpdated)) {
      for (final reload in _reloads) {
        reload.inboxes.add(event.accountId!);
      }
      _scheduleInboxReload([event.accountId!]);
    }
    _events.add(event);
  }

  static AccountInfo _withStatus(AccountInfo a, AccountStatus status) =>
      AccountInfo(
        id: a.id,
        email: a.email,
        displayName: a.displayName,
        label: a.label,
        source: a.source,
        serverId: a.serverId,
        imapHost: a.imapHost,
        smtpHost: a.smtpHost,
        signature: a.signature,
        status: status,
      );

  @override
  void dispose() {
    _disposed = true;
    _serversReload?.cancel();
    _inboxReload?.cancel();
    _subscription?.cancel();
    _events.close();
    super.dispose();
  }
}

String _orDefault(String? text, String fallback) =>
    text == null || text.isEmpty ? fallback : text;

/// 账户状态的一行说明（账户列表的副标题）
String statusText(AccountStatus status, {bool relay = false}) {
  final detail = status.detail;
  switch (status.kind) {
    case SyncStateKind.idle:
      return '空闲';
    case SyncStateKind.syncing:
      return detail == null || detail.isEmpty ? '正在同步…' : detail;
    case SyncStateKind.listening:
      return '实时接收中';
    case SyncStateKind.authFailed:
      // 经服务器的账户：设备令牌失效或证书变化，要重新配对服务器。内核的文案已写明是哪台服务器、
      // 怎么处理，原样显示，不再加前缀
      if (relay) return _orDefault(detail, '需要重新配对邮件服务器');
      return '登录失败：${detail ?? '密码或授权码无效'}';
    case SyncStateKind.error:
      if (relay) return _orDefault(detail, '连不上邮件服务器，稍后会自动重试。');
      return '连接出错：${detail ?? '未知错误'}';
  }
}
