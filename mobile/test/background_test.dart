// 后台收信与新邮件通知：通知内容（单封 / 合并）、App 在后台时把新邮件转成通知（前台不通知）、回到前台立即同步一次、
// 点通知打开邮件或收件箱、后台任务交给界面时同步一轮、设置页的后台收信开关与间隔、通知权限。
// 全部用假仓库、假通知与假后台任务登记，不需要 Rust 动态库与插件。

import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart'
    show Int64List;
import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:mini_mail/data/repository.dart';
import 'package:mini_mail/services/new_mail_notifier.dart';
import 'package:mini_mail/services/notification_platform.dart';
import 'package:mini_mail/services/sync_coordinator.dart';
import 'package:mini_mail/services/sync_settings.dart';
import 'package:mini_mail/state/app_state.dart';

import 'support/fake_background.dart';
import 'support/fake_repository.dart';
import 'support/harness.dart';

NewMailNotice _notice(
  int id, {
  int accountId = 1,
  String account = 'lilei',
  String? fromName = '张三',
  String subject = '周报',
  int date = 1765000000,
}) => NewMailNotice(
  messageId: id,
  accountId: accountId,
  accountLabel: account,
  folderId: accountId * 10,
  fromName: fromName,
  fromEmail: 'zhang@example.com',
  subject: subject,
  date: date,
);

MailEvent _newMail(List<int> ids) => MailEvent(
  kind: MailEventKind.newMail,
  accountId: 1,
  folderId: 10,
  messageIds: Int64List.fromList(ids),
  added: 0,
  hasMore: false,
);

FakeRepository _repo() {
  final repo = FakeRepository(
    accounts: [makeAccount(1, 'lilei@qq.com')],
    folders: {
      1: [makeFolder(10, 1, '收件箱', role: FolderRoleKind.inbox)],
    },
    messages: {
      10: [makeMessage(100, 10, '本周新闻')],
    },
  );
  repo.notices[100] = _notice(100, subject: '本周新闻');
  // 正文已缓存：阅读页不显示下载中的转圈（pumpAndSettle 才能停下来）
  repo.bodies[100] = const BodyInfo(text: '本周新闻正文', attachments: []);
  return repo;
}

/// 模拟 App 切到后台 / 回到前台（AppLifecycleListener 要按顺序经过 inactive）
Future<void> _hide(WidgetTester tester) async {
  tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
  tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.hidden);
  await tester.pump();
}

Future<void> _show(WidgetTester tester) async {
  tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
  tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
  await tester.pump();
}

void main() {
  group('通知内容', () {
    test('单封：标题是发件人、正文是主题，点开打开这封邮件', () {
      final list = buildNewMailNotifications([_notice(11)]);
      expect(list, hasLength(1));
      final n = list.single;
      expect((n.title, n.body, n.subText), ('张三', '周报', 'lilei'));
      expect(n.payload, 'message:11');
      expect(NotificationTarget.parse(n.payload)!.messageId, 11);
    });

    test('同一账户多封合并成「收到 N 封新邮件」，不同账户各一条；没有名字用邮箱，没有主题写（无主题）', () {
      final list = buildNewMailNotifications([
        _notice(11, date: 100),
        _notice(12, fromName: null, subject: ' ', date: 200),
        _notice(21, accountId: 2, account: 'work'),
      ]);
      expect(list, hasLength(2));
      final merged = list.first;
      expect(merged.title, '收到 2 封新邮件');
      expect(merged.lines, ['zhang@example.com：（无主题）', '张三：周报']);
      expect(merged.id, 12, reason: '取最新那封的 id');
      expect(merged.payload, 'inbox:1:10');
      final target = NotificationTarget.parse(merged.payload)!;
      expect((target.accountId, target.folderId), (1, 10));
      expect(list.last.payload, 'message:21');
      expect(NotificationTarget.parse('bogus'), isNull);
    });

    test('超过 5 封只列 5 封，最后一行说明还有几封', () {
      final list = buildNewMailNotifications([
        for (var i = 1; i <= 7; i++) _notice(i, date: i),
      ]);
      expect(list.single.lines, hasLength(6));
      expect(list.single.lines.last, '还有 2 封…');
    });
  });

  testWidgets('App 在后台时新邮件发通知，在前台不发；回到前台立即同步一次（短时间内不重复）', (tester) async {
    final repo = _repo();
    final notifications = FakeNotificationPlatform();
    await pumpApp(tester, repo, notifications: notifications);
    expect(notifications.permissionRequests, 1, reason: '有账户、后台收信开着：自动请求一次');

    repo.emit(_newMail([100]));
    await tester.pumpAndSettle();
    expect(notifications.shown, isEmpty, reason: '前台不发通知');

    await _hide(tester);
    repo.emit(_newMail([100]));
    await tester.pumpAndSettle();
    expect(repo.calls, contains('newMailNotices([100])'));
    expect(notifications.shown.single.title, '张三');
    expect(notifications.shown.single.body, '本周新闻');

    await _show(tester);
    expect(repo.calls.where((c) => c == 'syncNow(null)'), hasLength(1));
    await _hide(tester);
    await _show(tester);
    expect(
      repo.calls.where((c) => c == 'syncNow(null)'),
      hasLength(1),
      reason: '30 秒内回到前台不再同步',
    );
  });

  testWidgets('点通知打开那封邮件（同一次点击报告两次只打开一次），合并通知打开收件箱', (tester) async {
    final repo = _repo();
    final notifications = FakeNotificationPlatform();
    await pumpApp(tester, repo, notifications: notifications);

    const tap = NotificationTap(id: 100, payload: 'message:100');
    notifications.onTap!(tap);
    notifications.onTap!(tap);
    await tester.pumpAndSettle();
    expect(repo.calls.where((c) => c == 'openMessage(100)'), hasLength(1));

    tester.state<NavigatorState>(find.byType(Navigator).first).pop();
    await tester.pumpAndSettle();
    notifications.onTap!(const NotificationTap(id: 101, payload: 'inbox:1:10'));
    await tester.pumpAndSettle();
    expect(find.widgetWithText(AppBar, '收件箱'), findsOneWidget);
    expect(find.text('本周新闻'), findsOneWidget);
  });

  testWidgets('冷启动：点通知启动 App 后直接打开那封邮件', (tester) async {
    final repo = _repo();
    final notifications = FakeNotificationPlatform()
      ..launchTap = const NotificationTap(id: 100, payload: 'message:100');
    await pumpApp(tester, repo, notifications: notifications);
    await tester.pump(const Duration(milliseconds: 200));
    await tester.pumpAndSettle();
    expect(repo.calls, contains('openMessage(100)'));
  });

  test('后台任务交给界面：同步一轮；没有账户时什么都不做', () async {
    final repo = _repo();
    final state = AppState(repo);
    await state.start();
    final sync = SyncCoordinator(
      state: state,
      settingsStore: MemorySettingsStore(),
    );
    await sync.syncForBackgroundTask();
    expect(repo.calls, contains('syncRound'));

    final empty = FakeRepository();
    final emptyState = AppState(empty);
    await emptyState.start();
    await SyncCoordinator(
      state: emptyState,
      settingsStore: MemorySettingsStore(),
    ).syncForBackgroundTask();
    expect(empty.calls, isNot(contains('syncRound')));
  });

  testWidgets('设置：后台收信开关与间隔立即重新登记，通知没开时可以去开启', (tester) async {
    final repo = _repo();
    final store = MemorySettingsStore();
    final background = FakeBackgroundScheduler();
    final notifications = FakeNotificationPlatform()
      ..enabled = false
      ..grantOnRequest = false;
    await pumpApp(
      tester,
      repo,
      settingsStore: store,
      notifications: notifications,
      background: background,
    );
    expect(background.calls, ['schedule(15)'], reason: '默认开启，每 15 分钟');

    await tester.tap(find.byTooltip('设置'));
    await tester.pumpAndSettle();
    expect(find.text('后台收信'), findsOneWidget);
    expect(find.text('系统设置里没有允许 Mini Mail 发通知'), findsOneWidget);

    await tester.tap(find.text('30 分钟'));
    await tester.pumpAndSettle();
    expect(background.calls.last, 'schedule(30)');
    expect(store.settings.intervalMinutes, 30);

    await tester.tap(find.text('去开启'));
    await tester.pumpAndSettle();
    expect(notifications.settingsOpened, 1, reason: '请求不到权限时打开系统通知设置');

    await tester.tap(find.text('后台收信'));
    await tester.pumpAndSettle();
    expect(background.calls.last, 'cancel');
    expect(store.settings.enabled, isFalse);
    expect(find.text('30 分钟'), findsNothing, reason: '关闭后不显示间隔');
  });
}
