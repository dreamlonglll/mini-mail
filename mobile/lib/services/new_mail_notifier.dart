// 新邮件 → 系统通知。界面进程（App 在后台、同步引擎还在收信）和后台收信的 isolate 共用这里的规则：
//
// - 按账户分组：一个账户这一批只有一封时，标题是发件人、正文是主题，点开打开这封邮件；
//   有多封时合并成「收到 N 封新邮件」，展开后逐行列出「发件人：主题」，点开打开这个账户的收件箱；
// - 通知 id 取这一批里最新那封邮件的本地 id（每封邮件只会通知一次，不会互相覆盖），系统把多条自动归成一组；
// - payload：`message:<邮件 id>` 或 `inbox:<账户 id>:<文件夹 id>`，点通知时由 [NotificationTarget.parse] 解析。

import 'package:flutter/foundation.dart';

import '../data/repository.dart';
import 'notification_platform.dart';

/// 合并通知里最多列出几封
const int kMaxNotificationLines = 5;

/// 点通知要打开的地方
@immutable
class NotificationTarget {
  const NotificationTarget.message(int this.messageId)
    : accountId = null,
      folderId = null;

  const NotificationTarget.inbox(int this.accountId, int this.folderId)
    : messageId = null;

  final int? messageId;
  final int? accountId;
  final int? folderId;

  bool get isMessage => messageId != null;

  String get payload =>
      isMessage ? 'message:$messageId' : 'inbox:$accountId:$folderId';

  /// 解析 payload；不认识时为 `null`
  static NotificationTarget? parse(String? payload) {
    final parts = (payload ?? '').split(':');
    int? at(int i) => i < parts.length ? int.tryParse(parts[i]) : null;
    switch (parts.first) {
      case 'message':
        final id = at(1);
        return id == null ? null : NotificationTarget.message(id);
      case 'inbox':
        final account = at(1);
        final folder = at(2);
        return account == null || folder == null
            ? null
            : NotificationTarget.inbox(account, folder);
    }
    return null;
  }

  @override
  bool operator ==(Object other) =>
      other is NotificationTarget &&
      other.messageId == messageId &&
      other.accountId == accountId &&
      other.folderId == folderId;

  @override
  int get hashCode => Object.hash(messageId, accountId, folderId);
}

String _sender(NewMailNotice n) {
  final name = n.fromName?.trim() ?? '';
  if (name.isNotEmpty) return name;
  final email = n.fromEmail?.trim() ?? '';
  return email.isNotEmpty ? email : '未知发件人';
}

String _subject(NewMailNotice n) =>
    n.subject.trim().isEmpty ? '（无主题）' : n.subject.trim();

/// 一批新邮件 → 要发的通知（每个账户一条，见文件头）
List<NotificationContent> buildNewMailNotifications(
  List<NewMailNotice> notices,
) {
  final byAccount = <int, List<NewMailNotice>>{};
  for (final n in notices) {
    byAccount.putIfAbsent(n.accountId, () => []).add(n);
  }
  final out = <NotificationContent>[];
  for (final group in byAccount.values) {
    // 新的在前（Rust 侧已排好，这里再保证一次）
    group.sort((a, b) {
      final byDate = b.date.compareTo(a.date);
      return byDate != 0 ? byDate : b.messageId.compareTo(a.messageId);
    });
    final newest = group.first;
    final id = newest.messageId & 0x7fffffff;
    if (group.length == 1) {
      out.add(
        NotificationContent(
          id: id,
          title: _sender(newest),
          body: _subject(newest),
          subText: newest.accountLabel,
          payload: NotificationTarget.message(newest.messageId).payload,
        ),
      );
      continue;
    }
    final lines = [
      for (final n in group.take(kMaxNotificationLines))
        '${_sender(n)}：${_subject(n)}',
      if (group.length > kMaxNotificationLines)
        '还有 ${group.length - kMaxNotificationLines} 封…',
    ];
    out.add(
      NotificationContent(
        id: id,
        title: '收到 ${group.length} 封新邮件',
        body: lines.first,
        subText: newest.accountLabel,
        lines: lines,
        payload: NotificationTarget.inbox(
          newest.accountId,
          newest.folderId,
        ).payload,
      ),
    );
  }
  return out;
}

/// 发新邮件通知（权限被拒时系统直接丢弃，这里不另外判断）
class NewMailNotifier {
  NewMailNotifier(this.platform);

  final NotificationPlatform platform;

  Future<void> notify(List<NewMailNotice> notices) async {
    for (final content in buildNewMailNotifications(notices)) {
      try {
        await platform.show(content);
      } catch (e) {
        debugPrint('[notify] 发新邮件通知失败：$e');
      }
    }
  }
}
