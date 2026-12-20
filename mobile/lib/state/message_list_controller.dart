// 一个文件夹的邮件列表：本地分页、下拉刷新、滚到底加载更多（本地翻完再从服务器回填），
// 收到这个文件夹的变更事件就按当前已加载的条数重读。
//
// 与桌面端列表一致：进入文件夹时同步一次该文件夹（`syncFolder`）；下拉刷新是立即同步整个账户（`syncNow`）；
// 本地翻完后「加载更早的邮件」调 `loadOlder`，完成时引擎发 `OlderLoaded`（带 `hasMore`）。

import 'dart:async';

import 'package:flutter/foundation.dart';

import '../data/repository.dart';

class MessageListController extends ChangeNotifier {
  MessageListController({
    required this.repo,
    required this.accountId,
    required this.folderId,
    required Stream<MailEvent> events,
    this.pageSize = 50,
    this.refreshTimeout = const Duration(seconds: 15),
  }) {
    _subscription = events.listen(_onEvent);
  }

  final MailRepository repo;
  final int accountId;
  final int folderId;
  final int pageSize;

  /// 下拉刷新最多转多久（等不到同步结果也收起转圈，列表照样会随事件更新）
  final Duration refreshTimeout;

  late final StreamSubscription<MailEvent> _subscription;
  List<MessageItem> _items = const [];
  bool _hasMoreLocal = false;
  bool _serverHasMore = true;
  bool _loading = false;
  bool _loadingOlder = false;
  String? _error;
  bool _disposed = false;
  Completer<void>? _refreshWaiter;

  List<MessageItem> get items => _items;
  bool get loading => _loading;
  bool get loadingOlder => _loadingOlder;
  String? get error => _error;

  /// 往下还能加载（本地还有，或服务器上可能还有更早的）
  bool get canLoadMore => _hasMoreLocal || _serverHasMore;

  /// 第一次进入：读本地第一页，并让引擎同步这个文件夹
  Future<void> start() async {
    await _reload(pageSize);
    try {
      await repo.syncFolder(folderId);
    } catch (e) {
      _setError(errorText(e));
    }
  }

  /// 下拉刷新：立即同步账户，等到这个文件夹有更新（或账户同步结束 / 超时）再结束
  Future<void> refresh() async {
    final waiter = Completer<void>();
    _refreshWaiter = waiter;
    try {
      await repo.syncNow(accountId);
      await waiter.future.timeout(refreshTimeout, onTimeout: () {});
    } catch (e) {
      _setError(errorText(e));
    } finally {
      if (identical(_refreshWaiter, waiter)) _refreshWaiter = null;
    }
    await _reload(_items.length < pageSize ? pageSize : _items.length);
  }

  /// 滚到底：本地还有就多读一页，本地翻完了就从服务器回填更早的邮件
  Future<void> loadMore() async {
    if (_loading || _loadingOlder) return;
    if (_hasMoreLocal) {
      await _reload(_items.length + pageSize);
      return;
    }
    if (!_serverHasMore) return;
    _loadingOlder = true;
    notifyListeners();
    try {
      await repo.loadOlder(folderId);
    } catch (e) {
      _loadingOlder = false;
      _setError(errorText(e));
    }
  }

  Future<void> _reload(int count) async {
    _loading = true;
    try {
      final page = await repo.listMessages(folderId, offset: 0, limit: count);
      if (_disposed) return;
      _items = List.unmodifiable(page.items);
      _hasMoreLocal = page.hasMoreLocal;
      _error = null;
    } catch (e) {
      if (_disposed) return;
      _error = errorText(e);
    } finally {
      _loading = false;
    }
    if (!_disposed) notifyListeners();
  }

  void _onEvent(MailEvent event) {
    if (_disposed) return;
    switch (event.kind) {
      case MailEventKind.messagesUpdated:
        if (event.folderId == folderId) {
          _refreshWaiter?.complete();
          _refreshWaiter = null;
          _reload(_items.length < pageSize ? pageSize : _items.length);
        }
      case MailEventKind.olderLoaded:
        if (event.folderId == folderId) {
          _loadingOlder = false;
          _serverHasMore = event.hasMore;
          _reload(_items.length + event.added);
        }
      case MailEventKind.accountState:
        // 账户同步告一段落（进入实时监听、出错、认证失败）时收起下拉刷新
        final kind = event.status?.kind;
        if (event.accountId == accountId &&
            kind != null &&
            kind != SyncStateKind.syncing) {
          _refreshWaiter?.complete();
          _refreshWaiter = null;
          if (kind == SyncStateKind.error || kind == SyncStateKind.authFailed) {
            _loadingOlder = false;
            notifyListeners();
          }
        }
      default:
        break;
    }
  }

  void _setError(String text) {
    if (_disposed) return;
    _error = text;
    notifyListeners();
  }

  @override
  void dispose() {
    _disposed = true;
    _subscription.cancel();
    _refreshWaiter?.complete();
    super.dispose();
  }
}
