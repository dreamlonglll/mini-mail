// 系统通知能力的抽象：新邮件通知只经这一层用 flutter_local_notifications，测试换成假的实现。
//
// 渠道 `new_mail`「新邮件」（高重要性，悬浮通知）；小图标 `res/drawable/ic_notification.xml`（单色信封，
// release 里由 res/raw/keep.xml 保留）。后台收信的 isolate 里同样可用（先 DartPluginRegistrant.ensureInitialized）。

import 'dart:ui' show Color;

import 'package:flutter/foundation.dart';
import 'package:flutter_local_notifications/flutter_local_notifications.dart';

/// 点了一条通知
@immutable
class NotificationTap {
  const NotificationTap({this.id, this.payload});

  /// 通知 id。同一次点击可能被报告两次（mini-todo 在 MuMu 上实测：进程被杀后点通知，插件既回调一次、
  /// 「启动详情」里又有一次），按它去重
  final int? id;
  final String? payload;
}

/// 一条要发的通知
@immutable
class NotificationContent {
  const NotificationContent({
    required this.id,
    required this.title,
    required this.body,
    required this.payload,
    this.subText,
    this.lines = const [],
  });

  final int id;
  final String title;
  final String body;

  /// 点通知时交回来的内容（见 new_mail_notifier.dart 的 payload 格式）
  final String payload;

  /// 通知头部的小字（账户名）
  final String? subText;

  /// 多封合并时逐行列出（展开后显示）
  final List<String> lines;
}

abstract class NotificationPlatform {
  /// 初始化：通知渠道、点击回调。返回「点了哪条通知把 App 启动起来的」那一次（不是被通知拉起时为 null）。
  /// App 已在运行时点通知走 `onTap`。后台收信的 isolate 里传 `null`（不处理点击）
  Future<NotificationTap?> initialize(
    void Function(NotificationTap tap)? onTap,
  );

  /// 立即弹一条
  Future<void> show(NotificationContent content);

  /// 系统设置里是否允许本 App 发通知（Android 13+ 即 POST_NOTIFICATIONS 权限）
  Future<bool> notificationsEnabled();

  /// 请求通知权限（Android 13+ 弹系统授权框；被拒绝两次后系统不再弹框、直接返回 false）。返回是否允许
  Future<bool> requestNotificationsPermission();

  /// 打开本 App 的系统通知设置页
  Future<void> openNotificationSettings();
}

/// flutter_local_notifications 实现
class LocalNotificationsPlatform implements NotificationPlatform {
  LocalNotificationsPlatform();

  /// 通知渠道（用户可在系统设置里按渠道调整）
  static const AndroidNotificationChannel channel = AndroidNotificationChannel(
    'new_mail',
    '新邮件',
    description: '收到新邮件时的通知（前台不提醒，App 在后台或后台收信时提醒）',
    importance: Importance.high,
  );

  static const String _icon = 'ic_notification';

  /// 同一 App 的新邮件通知归成一组
  static const String _group = 'com.minimail.app.NEW_MAIL';

  final FlutterLocalNotificationsPlugin _plugin =
      FlutterLocalNotificationsPlugin();

  AndroidFlutterLocalNotificationsPlugin? get _android => _plugin
      .resolvePlatformSpecificImplementation<
        AndroidFlutterLocalNotificationsPlugin
      >();

  @override
  Future<NotificationTap?> initialize(
    void Function(NotificationTap tap)? onTap,
  ) async {
    await _plugin.initialize(
      settings: const InitializationSettings(
        android: AndroidInitializationSettings(_icon),
      ),
      onDidReceiveNotificationResponse: onTap == null
          ? null
          : (response) => onTap(
              NotificationTap(id: response.id, payload: response.payload),
            ),
    );
    await _android?.createNotificationChannel(channel);
    if (onTap == null) return null;
    final launch = await _plugin.getNotificationAppLaunchDetails();
    final response = launch?.notificationResponse;
    if (launch == null ||
        !launch.didNotificationLaunchApp ||
        response == null) {
      return null;
    }
    return NotificationTap(id: response.id, payload: response.payload);
  }

  @override
  Future<void> show(NotificationContent content) => _plugin.show(
    id: content.id,
    title: content.title,
    body: content.body,
    payload: content.payload,
    notificationDetails: NotificationDetails(
      android: AndroidNotificationDetails(
        channel.id,
        channel.name,
        channelDescription: channel.description,
        importance: Importance.high,
        priority: Priority.high,
        category: AndroidNotificationCategory.email,
        color: const Color(0xFF2F6FED),
        groupKey: _group,
        subText: content.subText,
        // 多封合并：展开后逐行列出发件人与主题；单封：展开后显示完整主题
        styleInformation: content.lines.isEmpty
            ? BigTextStyleInformation(content.body)
            : InboxStyleInformation(
                content.lines,
                contentTitle: content.title,
                summaryText: content.subText,
              ),
      ),
    ),
  );

  @override
  Future<bool> notificationsEnabled() async =>
      await _android?.areNotificationsEnabled() ?? true;

  @override
  Future<bool> requestNotificationsPermission() async =>
      await _android?.requestNotificationsPermission() ?? true;

  @override
  Future<void> openNotificationSettings() async {
    await _android?.openAppNotificationSettings();
  }
}
