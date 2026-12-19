// 整个 App 共享的状态：账户列表（含同步状态），以及同步事件的分发。
//
// 状态管理用 provider（ChangeNotifier）：数据都在 Rust 的本地库里，Dart 侧只缓存当前页面要显示的一小部分，
// 不需要 riverpod 的依赖图与自动销毁；与 mini-todo 手机版同一套写法，两边可以互相参照。
//
// 事件：订阅一次 [MailRepository.events]，账户状态在这里合并进账户列表，其余事件原样转发到 [events]
// （广播流），由各页面按自己关心的账户 / 文件夹 / 邮件过滤。

import 'dart:async';

import 'package:flutter/foundation.dart';

import '../data/repository.dart';

class AppState extends ChangeNotifier {
  AppState(this.repo);

  final MailRepository repo;

  List<AccountInfo> _accounts = const [];
  bool _loaded = false;
  String? _loadError;
  StreamSubscription<MailEvent>? _subscription;
  final StreamController<MailEvent> _events = StreamController.broadcast();
  bool _disposed = false;

  /// 账户列表（与本地库同序）
  List<AccountInfo> get accounts => _accounts;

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

  /// 订阅同步事件并读出账户列表。App 启动时调用一次
  Future<void> start() async {
    _subscription ??= repo.events().listen(
      _onEvent,
      onError: (Object e) => debugPrint('同步事件流出错：$e'),
    );
    await reloadAccounts();
  }

  Future<void> reloadAccounts() async {
    try {
      final list = await repo.listAccounts();
      if (_disposed) return;
      _accounts = List.unmodifiable(list);
      _loadError = null;
    } catch (e) {
      if (_disposed) return;
      _loadError = errorText(e);
    }
    _loaded = true;
    notifyListeners();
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

  void _onEvent(MailEvent event) {
    if (_disposed) return;
    if (event.kind == MailEventKind.accountState &&
        event.accountId != null &&
        event.status != null) {
      final index = _accounts.indexWhere((a) => a.id == event.accountId);
      if (index >= 0) {
        final next = [..._accounts];
        next[index] = _withStatus(_accounts[index], event.status!);
        _accounts = List.unmodifiable(next);
        notifyListeners();
      }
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
        status: status,
      );

  @override
  void dispose() {
    _disposed = true;
    _subscription?.cancel();
    _events.close();
    super.dispose();
  }
}

/// 账户状态的一行说明（账户列表的副标题）
String statusText(AccountStatus status) {
  final detail = status.detail;
  switch (status.kind) {
    case SyncStateKind.idle:
      return '空闲';
    case SyncStateKind.syncing:
      return detail == null || detail.isEmpty ? '正在同步…' : detail;
    case SyncStateKind.listening:
      return '实时接收中';
    case SyncStateKind.authFailed:
      return '登录失败：${detail ?? '密码或授权码无效'}';
    case SyncStateKind.error:
      return '连接出错：${detail ?? '未知错误'}';
  }
}
