// 列表与阅读页用到的显示格式（纯函数，便于测试）。

import '../data/repository.dart';

String _two(int v) => v.toString().padLeft(2, '0');

/// 列表里的时间：今天显示「HH:mm」，今年显示「M月d日」，更早显示「yyyy-MM-dd」
String listTime(int unixSeconds, {DateTime? now}) {
  final t = DateTime.fromMillisecondsSinceEpoch(unixSeconds * 1000);
  final n = now ?? DateTime.now();
  if (t.year == n.year && t.month == n.month && t.day == n.day) {
    return '${_two(t.hour)}:${_two(t.minute)}';
  }
  if (t.year == n.year) return '${t.month}月${t.day}日';
  return '${t.year}-${_two(t.month)}-${_two(t.day)}';
}

/// 邮件列表按日期分组的小标题：今天、昨天、本周（周一起），再往前按月「M月」，不是今年的「yyyy年M月」
String dateGroup(int unixSeconds, {DateTime? now}) {
  final t = DateTime.fromMillisecondsSinceEpoch(unixSeconds * 1000);
  final n = now ?? DateTime.now();
  // 按日历日比较。用 UTC 构造日期，夏令时切换那天也正好差 24 小时
  final day = DateTime.utc(t.year, t.month, t.day);
  final today = DateTime.utc(n.year, n.month, n.day);
  final days = today.difference(day).inDays;
  // 发件人的时钟偏快时会有「明天」的邮件，归到今天
  if (days <= 0) return '今天';
  if (days == 1) return '昨天';
  if (days < today.weekday) return '本周';
  return t.year == n.year ? '${t.month}月' : '${t.year}年${t.month}月';
}

/// 阅读页的完整时间「yyyy-MM-dd HH:mm」
String fullTime(int unixSeconds) {
  final t = DateTime.fromMillisecondsSinceEpoch(unixSeconds * 1000);
  return '${t.year}-${_two(t.month)}-${_two(t.day)} ${_two(t.hour)}:${_two(t.minute)}';
}

/// 发件人短名：有名字用名字，否则取邮箱 `@` 前的部分
String shortName(AddressInfo? addr) {
  if (addr == null) return '（未知发件人）';
  final name = addr.name?.trim();
  if (name != null && name.isNotEmpty) return name;
  final at = addr.email.indexOf('@');
  return at > 0 ? addr.email.substring(0, at) : addr.email;
}

/// 完整地址，如 `张三 <a@b.com>`
String fullAddress(AddressInfo addr) {
  final name = addr.name?.trim();
  return name == null || name.isEmpty ? addr.email : '$name <${addr.email}>';
}

String subjectOrPlaceholder(String subject) =>
    subject.trim().isEmpty ? '（无主题）' : subject;

/// 文件大小，如 `512 B`、`1.5 KB`、`2.3 MB`
String sizeText(int bytes) {
  if (bytes < 1024) return '$bytes B';
  if (bytes < 1024 * 1024) return '${(bytes / 1024).toStringAsFixed(1)} KB';
  return '${(bytes / 1024 / 1024).toStringAsFixed(1)} MB';
}
