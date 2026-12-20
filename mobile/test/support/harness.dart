// 测试公用：按手机屏幕尺寸启动 App（假仓库 + 假原生能力；后台收信设置在内存里，通知与后台任务可换成假的）。

import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:mini_mail/app.dart';
import 'package:mini_mail/services/background_sync.dart';
import 'package:mini_mail/services/notification_platform.dart';
import 'package:mini_mail/services/sync_settings.dart';

import 'fake_repository.dart';
import 'fake_services.dart';

/// 按手机屏幕（360×800 逻辑像素）测试
void usePhoneScreen(WidgetTester tester) {
  tester.view.physicalSize = const Size(1080, 2400);
  tester.view.devicePixelRatio = 3;
  addTearDown(tester.view.reset);
}

Future<FakeDeviceServices> pumpApp(
  WidgetTester tester,
  FakeRepository repo, {
  FakeDeviceServices? services,
  SettingsStore? settingsStore,
  NotificationPlatform? notifications,
  BackgroundSyncScheduler? background,
}) async {
  usePhoneScreen(tester);
  final fake = services ?? FakeDeviceServices();
  await tester.pumpWidget(
    MiniMailApp(
      repository: repo,
      services: fake,
      settingsStore: settingsStore,
      notifications: notifications,
      background: background,
    ),
  );
  await tester.pumpAndSettle();
  return fake;
}
