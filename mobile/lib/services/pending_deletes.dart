// 列表里划掉的邮件：先从列表里收起来，等几秒撤销时间再真正删除（移到「已删除」）。
//
// 放在 App 级而不是列表页里：划掉后马上返回上一页，撤销提示条还在屏幕上，仍然要能撤销、到时间仍然要删。
// 同一时间只有一封在等撤销，又划掉一封时前一封立即执行。App 退到后台时等着的也立即执行（离开了就没法再撤销）。
// 等撤销期间进程被杀掉时这封不会被删，下次打开还在原处。
//
// 彻底删除（已经在「已删除」里的邮件）不走撤销：由界面先弹确认，确认后用 [deleteNow]。

import 'dart:async';

import 'package:flutter/foundation.dart';

import '../data/repository.dart';

class PendingDeletes extends ChangeNotifier {
  PendingDeletes(this.repo);

  static const Duration undoWindow = Duration(seconds: 4);

  final MailRepository repo;

  /// 邮件 id → 到时间就执行的删除；正在执行时为 null
  final Map<int, _Waiting?> _entries = {};
  bool _disposed = false;

  /// 已经从列表里收起来的邮件（等撤销或正在删除）
  Set<int> get hidden => _entries.keys.toSet();

  /// 划掉一封：[undoWindow] 之后删除，期间可以 [undo]。[onFailed] 在删除失败、邮件回到列表时调用
  void schedule(int messageId, {required ValueChanged<String> onFailed}) {
    if (_entries.containsKey(messageId)) return;
    flush();
    _entries[messageId] = _Waiting(
      Timer(undoWindow, () => _execute(messageId, onFailed)),
      onFailed,
    );
    notifyListeners();
  }

  /// 用户已确认彻底删除：立即执行，返回是否删除成功
  Future<bool> deleteNow(
    int messageId, {
    required ValueChanged<String> onFailed,
  }) async {
    if (_entries.containsKey(messageId)) return false;
    _entries[messageId] = null;
    notifyListeners();
    return _execute(messageId, onFailed, allowPermanent: true);
  }

  /// 撤销：还没开始删除时才来得及，返回是否撤销成功
  bool undo(int messageId) {
    final waiting = _entries[messageId];
    if (waiting == null) return false;
    waiting.timer.cancel();
    _entries.remove(messageId);
    notifyListeners();
    return true;
  }

  /// 等撤销的立即执行
  void flush() {
    for (final MapEntry(key: id, value: waiting) in [..._entries.entries]) {
      if (waiting != null) unawaited(_execute(id, waiting.onFailed));
    }
  }

  Future<bool> _execute(
    int messageId,
    ValueChanged<String> onFailed, {
    bool allowPermanent = false,
  }) async {
    _entries[messageId]?.timer.cancel();
    _entries[messageId] = null;
    String? failure;
    try {
      await repo.deleteMessage(messageId, allowPermanent: allowPermanent);
    } catch (e) {
      failure = errorText(e);
    }
    _entries.remove(messageId);
    if (!_disposed) {
      notifyListeners();
      if (failure != null) onFailed(failure);
    }
    return failure == null;
  }

  @override
  void dispose() {
    _disposed = true;
    for (final waiting in _entries.values) {
      waiting?.timer.cancel();
    }
    super.dispose();
  }
}

class _Waiting {
  _Waiting(this.timer, this.onFailed);

  final Timer timer;
  final ValueChanged<String> onFailed;
}
