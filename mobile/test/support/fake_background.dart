// 测试用的假通知与假后台任务登记：只记录调用，不需要 flutter_local_notifications 与 WorkManager。

import 'package:mini_mail/services/background_sync.dart';
import 'package:mini_mail/services/notification_platform.dart';

class FakeNotificationPlatform implements NotificationPlatform {
  /// 弹过的通知
  final List<NotificationContent> shown = [];

  /// 点通知的回调（模拟用户点了一条）
  void Function(NotificationTap tap)? onTap;

  /// 冷启动时「点了哪条通知把 App 启动起来的」
  NotificationTap? launchTap;

  bool enabled = true;
  int permissionRequests = 0;
  int settingsOpened = 0;

  /// 请求权限时用户的选择
  bool grantOnRequest = true;

  @override
  Future<NotificationTap?> initialize(
    void Function(NotificationTap tap)? onTap,
  ) async {
    this.onTap = onTap;
    return launchTap;
  }

  @override
  Future<void> show(NotificationContent content) async => shown.add(content);

  @override
  Future<bool> notificationsEnabled() async => enabled;

  @override
  Future<bool> requestNotificationsPermission() async {
    permissionRequests++;
    if (grantOnRequest) enabled = true;
    return grantOnRequest;
  }

  @override
  Future<void> openNotificationSettings() async => settingsOpened++;
}

class FakeBackgroundScheduler implements BackgroundSyncScheduler {
  /// 调用记录：`schedule(15)`（分钟）、`cancel`
  final List<String> calls = [];

  @override
  Future<void> schedule(Duration frequency) async =>
      calls.add('schedule(${frequency.inMinutes})');

  @override
  Future<void> cancel() async => calls.add('cancel');
}
