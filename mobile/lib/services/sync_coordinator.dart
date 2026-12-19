// 界面一侧的收信协调：
//
// - 前台：同步引擎常驻（直连账户 IDLE、经服务器的账户长轮询）；App 回到前台时立即同步一次
//   （距上次不到 [SyncCoordinator.resumeThrottle] 不再同步，来回切换 App 不反复请求）；
// - App 在后台、进程还在时，同步引擎收到的新邮件（事件流的 NewMail）转成系统通知；在前台不发通知（列表就地更新）；
// - 后台收信（WorkManager）的开关与间隔按设置登记 / 取消；后台任务把活交给界面时（isolate_bridge.dart）立即同步一轮；
// - 通知权限（Android 13+）：有账户且后台收信开着时自动请求一次，之后在设置页手动开启。

import 'dart:async';

import 'package:flutter/foundation.dart';

import '../data/repository.dart';
import '../state/app_state.dart';
import 'background_sync.dart';
import 'new_mail_notifier.dart';
import 'notification_platform.dart';
import 'sync_settings.dart';

class SyncCoordinator extends ChangeNotifier {
  SyncCoordinator({
    required this.state,
    required this.settingsStore,
    this.notifications,
    this.background,
    this.resumeThrottle = const Duration(seconds: 30),
    DateTime Function()? clock,
  }) : _clock = clock ?? DateTime.now;

  final AppState state;
  final SettingsStore settingsStore;

  /// 系统通知（测试里多半不给：不发任何通知）
  final NotificationPlatform? notifications;

  /// 后台周期收信（WorkManager；测试里给假的或不给）
  final BackgroundSyncScheduler? background;

  /// 回到前台时，距上次同步不到这么久就不再同步
  final Duration resumeThrottle;

  final DateTime Function() _clock;

  BackgroundSyncSettings _settings = const BackgroundSyncSettings();
  bool _foreground = true;
  bool _started = false;
  bool _disposed = false;
  DateTime? _lastResumeSync;
  StreamSubscription<MailEvent>? _subscription;

  /// 后台任务的开 / 关串行执行（连续改设置时按顺序生效）
  Future<void> _backgroundChain = Future<void>.value();

  BackgroundSyncSettings get settings => _settings;

  bool get foreground => _foreground;

  /// 启动：订阅新邮件、读设置并登记后台任务；有账户时请求一次通知权限
  Future<void> start() async {
    if (_started) return;
    _started = true;
    _subscription = state.events.listen(_onEvent);
    state.addListener(_onStateChanged);
    try {
      _settings = await settingsStore.loadBackgroundSync();
    } catch (e) {
      debugPrint('[sync] 读取后台收信设置失败，按默认设置：$e');
    }
    if (_disposed) return;
    notifyListeners();
    _applyBackground();
    await maybeAskNotificationPermission();
  }

  void _onStateChanged() {
    if (state.accounts.isNotEmpty) unawaited(maybeAskNotificationPermission());
  }

  void _onEvent(MailEvent event) {
    if (event.kind != MailEventKind.newMail || _foreground || _disposed) return;
    final platform = notifications;
    if (platform == null || event.messageIds.isEmpty) return;
    unawaited(() async {
      try {
        // flutter_rust_bridge 的 Int64List 元素是 BigInt
        final notices = await state.repo.newMailNotices([
          for (final id in event.messageIds) id.toInt(),
        ]);
        await NewMailNotifier(platform).notify(notices);
      } catch (e) {
        debugPrint('[notify] 读取新邮件失败：$e');
      }
    }());
  }

  /// App 进入 / 离开前台（`AppLifecycleListener.onShow` / `onHide`）
  void setForeground(bool foreground) {
    if (_disposed || foreground == _foreground) return;
    _foreground = foreground;
    if (!foreground) return;
    final now = _clock();
    final last = _lastResumeSync;
    if (last != null && now.difference(last) < resumeThrottle) return;
    _lastResumeSync = now;
    if (state.accounts.isEmpty) return;
    unawaited(
      state.repo.syncNow().catchError(
        (Object e) => debugPrint('[sync] 回到前台时同步失败：$e'),
      ),
    );
  }

  /// 后台任务转来的（界面不在前台）：立即同步一轮，等它结束（新邮件经事件流通知）
  Future<void> syncForBackgroundTask() async {
    if (state.accounts.isEmpty) return;
    final report = await state.repo.syncRound(timeout: kBackgroundRoundTimeout);
    debugPrint(
      '[sync] 替后台任务同步了一轮：新邮件 ${report.newMail.length} 封'
      '${report.timedOut ? '（超时）' : ''}',
    );
  }

  /// 设置页改了开关或间隔：保存并重新登记后台任务；打开时请求一次通知权限
  Future<void> updateSettings(BackgroundSyncSettings settings) async {
    if (settings == _settings) return;
    _settings = settings;
    notifyListeners();
    await settingsStore.saveBackgroundSync(settings);
    _applyBackground();
    await _backgroundChain;
    if (settings.enabled) await maybeAskNotificationPermission();
  }

  void _applyBackground() {
    final scheduler = background;
    if (scheduler == null) return;
    final settings = _settings;
    _backgroundChain = _backgroundChain.then((_) async {
      try {
        if (settings.enabled) {
          await scheduler.schedule(settings.frequency);
        } else {
          await scheduler.cancel();
        }
      } catch (e) {
        debugPrint('[sync] ${settings.enabled ? '开启' : '关闭'}后台收信失败：$e');
      }
    });
  }

  /// 有账户、后台收信开着、还没自动请求过：请求一次通知权限（Android 13+ 弹系统授权框）
  Future<void> maybeAskNotificationPermission() async {
    final platform = notifications;
    if (platform == null || !_settings.enabled || state.accounts.isEmpty) {
      return;
    }
    try {
      if (await settingsStore.notificationPermissionAsked()) return;
      await settingsStore.setNotificationPermissionAsked();
      await platform.requestNotificationsPermission();
    } catch (e) {
      debugPrint('[notify] 请求通知权限失败：$e');
    }
  }

  /// 系统设置里是否允许发通知；没有通知能力时为 `null`
  Future<bool?> notificationsEnabled() async {
    final platform = notifications;
    if (platform == null) return null;
    try {
      return await platform.notificationsEnabled();
    } catch (_) {
      return null;
    }
  }

  /// 设置页「去开启」：先请求，请求不到（被拒过、系统不再弹框）时打开本 App 的通知设置页
  Future<void> enableNotifications() async {
    final platform = notifications;
    if (platform == null) return;
    if (await platform.requestNotificationsPermission()) return;
    await platform.openNotificationSettings();
  }

  @override
  void dispose() {
    _disposed = true;
    _subscription?.cancel();
    state.removeListener(_onStateChanged);
    super.dispose();
  }
}
