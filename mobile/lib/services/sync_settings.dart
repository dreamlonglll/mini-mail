// 本机设置：后台收信的开关与间隔（15 分钟 / 30 分钟 / 1 小时）、「是否请求过通知权限」、撤销发送的等待时间。
// 设备本地的界面偏好，存 shared_preferences，不进邮件库。后台收信的 isolate 也读它。

import 'package:flutter/foundation.dart';
import 'package:shared_preferences/shared_preferences.dart';

/// 间隔选项（分钟）。WorkManager 的周期任务最短 15 分钟
const List<int> kBackgroundIntervals = [15, 30, 60];

String intervalLabel(int minutes) =>
    minutes % 60 == 0 ? '${minutes ~/ 60} 小时' : '$minutes 分钟';

/// 撤销发送的等待时间选项（秒），0 = 关闭；默认 5 秒。与桌面端设置一致
const List<int> kUndoSendOptions = [0, 5, 10, 15, 30];
const int kDefaultUndoSendSeconds = 5;

String undoSendLabel(int seconds) => seconds == 0 ? '关闭' : '$seconds 秒';

@immutable
class BackgroundSyncSettings {
  const BackgroundSyncSettings({
    this.enabled = true,
    this.intervalMinutes = 15,
  });

  /// 后台收信（默认打开）
  final bool enabled;

  /// 间隔，取 [kBackgroundIntervals] 之一
  final int intervalMinutes;

  Duration get frequency => Duration(minutes: intervalMinutes);

  BackgroundSyncSettings copyWith({bool? enabled, int? intervalMinutes}) =>
      BackgroundSyncSettings(
        enabled: enabled ?? this.enabled,
        intervalMinutes: intervalMinutes ?? this.intervalMinutes,
      );

  @override
  bool operator ==(Object other) =>
      other is BackgroundSyncSettings &&
      other.enabled == enabled &&
      other.intervalMinutes == intervalMinutes;

  @override
  int get hashCode => Object.hash(enabled, intervalMinutes);
}

abstract class SettingsStore {
  Future<BackgroundSyncSettings> loadBackgroundSync();

  Future<void> saveBackgroundSync(BackgroundSyncSettings settings);

  /// 是否已经自动请求过一次通知权限（只自动请求一次，之后在设置页手动开启）
  Future<bool> notificationPermissionAsked();

  Future<void> setNotificationPermissionAsked();

  /// 撤销发送的等待时间（秒），取 [kUndoSendOptions] 之一
  Future<int> loadUndoSendSeconds();

  Future<void> saveUndoSendSeconds(int seconds);
}

/// shared_preferences 实现
class PrefsSettingsStore implements SettingsStore {
  PrefsSettingsStore();

  static const String _enabledKey = 'mini_mail.background_sync.enabled';
  static const String _intervalKey = 'mini_mail.background_sync.interval';
  static const String _askedKey = 'mini_mail.notifications.asked';
  static const String _undoSendKey = 'mini_mail.compose.undo_send_secs';

  final SharedPreferencesAsync _prefs = SharedPreferencesAsync();

  @override
  Future<BackgroundSyncSettings> loadBackgroundSync() async {
    final enabled = await _prefs.getBool(_enabledKey);
    final interval = await _prefs.getInt(_intervalKey);
    return BackgroundSyncSettings(
      enabled: enabled ?? true,
      intervalMinutes: kBackgroundIntervals.contains(interval)
          ? interval!
          : kBackgroundIntervals.first,
    );
  }

  @override
  Future<void> saveBackgroundSync(BackgroundSyncSettings settings) async {
    await _prefs.setBool(_enabledKey, settings.enabled);
    await _prefs.setInt(_intervalKey, settings.intervalMinutes);
  }

  @override
  Future<bool> notificationPermissionAsked() async =>
      await _prefs.getBool(_askedKey) ?? false;

  @override
  Future<void> setNotificationPermissionAsked() =>
      _prefs.setBool(_askedKey, true);

  @override
  Future<int> loadUndoSendSeconds() async {
    final seconds = await _prefs.getInt(_undoSendKey);
    return kUndoSendOptions.contains(seconds)
        ? seconds!
        : kDefaultUndoSendSeconds;
  }

  @override
  Future<void> saveUndoSendSeconds(int seconds) =>
      _prefs.setInt(_undoSendKey, seconds);
}

/// 内存实现（widget 测试、没有插件时）
class MemorySettingsStore implements SettingsStore {
  MemorySettingsStore([this.settings = const BackgroundSyncSettings()]);

  BackgroundSyncSettings settings;
  bool asked = false;
  int undoSendSeconds = kDefaultUndoSendSeconds;

  @override
  Future<BackgroundSyncSettings> loadBackgroundSync() async => settings;

  @override
  Future<void> saveBackgroundSync(BackgroundSyncSettings settings) async {
    this.settings = settings;
  }

  @override
  Future<bool> notificationPermissionAsked() async => asked;

  @override
  Future<void> setNotificationPermissionAsked() async {
    asked = true;
  }

  @override
  Future<int> loadUndoSendSeconds() async => undoSendSeconds;

  @override
  Future<void> saveUndoSendSeconds(int seconds) async {
    undoSendSeconds = seconds;
  }
}
