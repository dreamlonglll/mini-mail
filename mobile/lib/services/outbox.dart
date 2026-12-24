// 发件箱：写信页点「发送」后，邮件先经 [MailRepository.prepareSend] 检查并存进草稿箱，再交到这里等一小段撤销时间，
// 时间到了才从草稿箱发出（[MailRepository.sendDraft]，成功后草稿删除）。与桌面端的撤回发送一样：撤销时间在设置里选
// （关闭 / 5 / 10 / 15 / 30 秒，默认 5 秒），存在本机。
//
// 同一时间只有一封在等撤销：又发一封时，前一封立即发出。App 退到后台时，等着的也立即发出——离开了就没法再撤销，
// 早点发出也少一些被系统冻结的机会。发送失败的邮件留在草稿箱里，可以重新编辑。
//
// 这里只管状态；底部提示条（撤销、正在发送、已发送、失败）见 ui/compose/outbox_snackbars.dart。

import 'dart:async';

import 'package:flutter/foundation.dart';

import '../data/repository.dart';
import '../state/compose_models.dart';
import 'sync_settings.dart';

/// 一封交给发件箱的邮件所处的阶段
enum OutboxStage {
  /// 等撤销时间过去
  waiting,
  sending,
  sent,
  failed,

  /// 用户点了「撤销」：没有发出，草稿在草稿箱里，界面回到写信页
  undone,
}

class OutboxItem extends ChangeNotifier {
  OutboxItem._({
    required this.draft,
    required this.mode,
    required this.owned,
    required this.undoWindow,
  }) : submittedAt = DateTime.now();

  /// 存进草稿箱后的草稿（有 `draftId`）；撤销后按它回到写信页
  final ComposeDraft draft;

  /// 写信页原来的打开方式与是否由它新建了草稿（撤销后原样回到写信页）
  final ComposeMode mode;
  final bool owned;

  /// 撤销时间；为零时直接发出
  final Duration undoWindow;
  final DateTime submittedAt;

  OutboxStage _stage = OutboxStage.waiting;
  Timer? _timer;

  OutboxStage get stage => _stage;

  int get draftId => draft.draftId!;

  /// 撤销时间截止的时刻
  DateTime get deadline => submittedAt.add(undoWindow);

  /// 失败原因；经服务器发信要重新配对时 [repairServerId] 是那台服务器
  String? error;
  int? repairServerId;

  void _moveTo(OutboxStage stage) {
    _stage = stage;
    notifyListeners();
  }
}

class Outbox extends ChangeNotifier {
  Outbox({required this.repo, required this.settingsStore});

  final MailRepository repo;
  final SettingsStore settingsStore;

  int _undoSeconds = kDefaultUndoSendSeconds;
  final List<OutboxItem> _active = [];
  final StreamController<OutboxItem> _submitted = StreamController.broadcast();
  bool _disposed = false;

  /// 撤销时间（秒），0 = 关闭
  int get undoSeconds => _undoSeconds;

  /// 每交来一封邮件发出一次（界面据此显示底部提示条）
  Stream<OutboxItem> get submitted => _submitted.stream;

  /// 读出本机保存的撤销时间。App 启动时调用一次
  Future<void> start() async {
    try {
      final seconds = await settingsStore.loadUndoSendSeconds();
      if (_disposed) return;
      _undoSeconds = seconds;
      notifyListeners();
    } catch (e) {
      debugPrint('读取撤销发送设置失败：$e');
    }
  }

  Future<void> setUndoSeconds(int seconds) async {
    if (!kUndoSendOptions.contains(seconds) || seconds == _undoSeconds) return;
    _undoSeconds = seconds;
    notifyListeners();
    await settingsStore.saveUndoSendSeconds(seconds);
  }

  /// 有邮件正在等撤销
  bool get waiting => _active.any((i) => i.stage == OutboxStage.waiting);

  /// 这封草稿正在等撤销或正在发送（此时不能再打开它编辑）
  bool isBusy(int draftId) => _active.any((item) => item.draftId == draftId);

  /// 交来一封已存进草稿箱的邮件：等撤销时间过去后发出（撤销时间为零时立即发出）
  OutboxItem submit(
    ComposeDraft saved, {
    required ComposeMode mode,
    required bool owned,
  }) {
    assert(saved.draftId != null, '先经 prepareSend 存进草稿箱');
    // 同一时间只留一封等撤销：前一封立即发出
    flush();
    final item = OutboxItem._(
      draft: saved,
      mode: mode,
      owned: owned,
      undoWindow: Duration(seconds: _undoSeconds),
    );
    _active.add(item);
    _submitted.add(item);
    if (item.undoWindow == Duration.zero) {
      unawaited(_dispatch(item));
    } else {
      item._timer = Timer(item.undoWindow, () => _dispatch(item));
    }
    notifyListeners();
    return item;
  }

  /// 撤销：还在等撤销时间时才来得及，返回是否撤销成功
  bool undo(OutboxItem item) {
    if (item.stage != OutboxStage.waiting) return false;
    item._timer?.cancel();
    _active.remove(item);
    item._moveTo(OutboxStage.undone);
    notifyListeners();
    return true;
  }

  /// 等撤销的邮件立即发出（又发了一封、App 退到后台）
  void flush() {
    for (final item in [..._active]) {
      if (item.stage == OutboxStage.waiting) unawaited(_dispatch(item));
    }
  }

  Future<void> _dispatch(OutboxItem item) async {
    if (item.stage != OutboxStage.waiting) return;
    item._timer?.cancel();
    item._moveTo(OutboxStage.sending);
    try {
      await repo.sendDraft(item.draftId);
      item._moveTo(OutboxStage.sent);
    } on SendFailure catch (e) {
      item
        ..error = e.message
        ..repairServerId = e.repairServerId
        .._moveTo(OutboxStage.failed);
    } catch (e) {
      item
        ..error = errorText(e)
        .._moveTo(OutboxStage.failed);
    }
    _active.remove(item);
    if (!_disposed) notifyListeners();
  }

  @override
  void dispose() {
    _disposed = true;
    for (final item in _active) {
      item._timer?.cancel();
    }
    _submitted.close();
    super.dispose();
  }
}
