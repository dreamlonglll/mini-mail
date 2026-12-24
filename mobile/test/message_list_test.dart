// 邮件列表页：按日期分组、账户页直接进收件箱；左右滑动（跟手、触发线、弹回、中途再按住）、划掉后撤销、到时间才删、
// 返回上一页与退到后台时照样执行、彻底删除先确认、系统关了动画时的退化。

import 'package:flutter/semantics.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:mini_mail/data/repository.dart';
import 'package:mini_mail/ui/format.dart';
import 'package:mini_mail/ui/message_list_page.dart';
import 'package:mini_mail/ui/swipe_actions.dart';

import 'support/fake_repository.dart';
import 'support/harness.dart';

FakeRepository _repo() => FakeRepository(
  accounts: [makeAccount(1, 'lilei@qq.com')],
  folders: {
    1: [
      makeFolder(10, 1, '收件箱', role: FolderRoleKind.inbox, unread: 2),
      makeFolder(11, 1, '工作'),
    ],
  },
  messages: {
    10: [
      makeMessage(100, 10, '周会纪要'),
      makeMessage(101, 10, '报销单', seen: true),
      makeMessage(102, 10, '没写完的信', isDraft: true),
    ],
  },
);

/// 从账户页的「收件箱」一行直接进列表
Future<void> _openInbox(WidgetTester tester, FakeRepository repo) async {
  await pumpApp(tester, repo);
  await tester.tap(find.text('收件箱'));
  await tester.pumpAndSettle();
  expect(find.byType(MessageListPage), findsOneWidget);
}

Finder _row(String subject) =>
    find.ancestor(of: find.text(subject), matching: find.byType(SwipeActions));

List<String> _writes(FakeRepository repo) => repo.calls
    .where((c) => c.startsWith('deleteMessage') || c.startsWith('setSeen'))
    .toList();

/// 慢慢拖过触发线再松手（不是甩）
Future<void> _swipe(WidgetTester tester, String subject, double dx) =>
    tester.timedDrag(
      find.text(subject),
      Offset(dx, 0),
      const Duration(milliseconds: 600),
    );

double _left(WidgetTester tester, String subject) =>
    tester.getTopLeft(find.text(subject)).dx;

void main() {
  test('日期分组：今天、昨天、本周、按月', () {
    // 2026-12-24 是周四
    final now = DateTime(2026, 12, 24, 9);
    String group(DateTime t) =>
        dateGroup(t.millisecondsSinceEpoch ~/ 1000, now: now);
    expect(group(DateTime(2026, 12, 24, 0, 1)), '今天');
    expect(group(DateTime(2026, 12, 25, 8)), '今天', reason: '发件人的时钟偏快');
    expect(group(DateTime(2026, 12, 23, 23, 59)), '昨天');
    expect(group(DateTime(2026, 12, 21, 8)), '本周', reason: '周一');
    expect(group(DateTime(2026, 12, 20, 8)), '12月', reason: '上周日');
    expect(group(DateTime(2026, 3, 1)), '3月');
    expect(group(DateTime(2025, 12, 31)), '2025年12月');
  });

  testWidgets('账户页：收件箱的未读数随同步更新，点一下直接进收件箱', (tester) async {
    final repo = _repo();
    await pumpApp(tester, repo);
    expect(find.text('2'), findsOneWidget);

    repo.folders[1]![0] = makeFolder(
      10,
      1,
      '收件箱',
      role: FolderRoleKind.inbox,
      unread: 7,
    );
    repo.emit(makeEvent(MailEventKind.foldersUpdated, accountId: 1));
    await tester.pump(const Duration(milliseconds: 300));
    await tester.pumpAndSettle();
    expect(find.text('7'), findsOneWidget);

    await tester.tap(find.text('收件箱'));
    await tester.pumpAndSettle();
    expect(repo.calls, contains('syncFolder(10)'));
    expect(find.widgetWithText(AppBar, 'lilei@qq.com'), findsOneWidget);
  });

  testWidgets('邮箱地址很长时，同步状态仍然看得到', (tester) async {
    const long = 'a.very.long.mailbox.name.that.never.ends@mail.example.com';
    final repo = FakeRepository(accounts: [makeAccount(1, long)]);
    await pumpApp(tester, repo);
    expect(find.text('空闲').hitTestable(), findsOneWidget);
    expect(
      tester.getTopLeft(find.text('空闲')).dy,
      greaterThanOrEqualTo(tester.getBottomLeft(find.text(long)).dy),
    );
  });

  testWidgets('右滑过触发线：标为已读，这一行弹回原处', (tester) async {
    final repo = _repo();
    await _openInbox(tester, repo);
    final rest = _left(tester, '周会纪要');

    await _swipe(tester, '周会纪要', 200);
    await tester.pumpAndSettle();
    expect(_writes(repo), ['setSeen(100, true)']);
    expect(_left(tester, '周会纪要'), rest);

    await _swipe(tester, '报销单', 200);
    await tester.pumpAndSettle();
    expect(_writes(repo).last, 'setSeen(101, false)', reason: '已读的改为未读');
  });

  testWidgets('标为已读后弹回途中：底色与文字保持触发时的样子，不变成「标为未读」', (tester) async {
    final repo = _repo();
    await _openInbox(tester, repo);
    await _swipe(tester, '周会纪要', 200);
    // 写库很快，弹回还没播完列表就已经刷新成已读
    repo.messages[10]![0] = makeMessage(100, 10, '周会纪要', seen: true);
    repo.emit(
      makeEvent(MailEventKind.messagesUpdated, accountId: 1, folderId: 10),
    );
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 60));
    expect(tester.hasRunningAnimations, isTrue, reason: '还在弹回');
    expect(find.text('标为已读'), findsOneWidget);
    expect(find.text('标为未读'), findsNothing);
    await tester.pumpAndSettle();
    expect(find.text('标为已读'), findsNothing);
  });

  testWidgets('拖过触发线变色的每一帧，图标在底色上都看得清', (tester) async {
    await _openInbox(tester, _repo());
    double contrast() {
      final icon = find.byIcon(Icons.delete_outline);
      final box = find.ancestor(of: icon, matching: find.byType(ColoredBox));
      final fg = tester.widget<Icon>(icon).color!.computeLuminance();
      final bg = tester.widget<ColoredBox>(box.first).color.computeLuminance();
      final (hi, lo) = fg > bg ? (fg, bg) : (bg, fg);
      return (hi + 0.05) / (lo + 0.05);
    }

    final gesture = await tester.startGesture(
      tester.getCenter(find.text('周会纪要')),
    );
    await gesture.moveBy(const Offset(-30, 0));
    await gesture.moveBy(const Offset(-60, 0));
    await tester.pump();
    final seen = [contrast()];
    await gesture.moveBy(const Offset(-120, 0));
    for (var i = 0; i < 12; i++) {
      await tester.pump(const Duration(milliseconds: 16));
      seen.add(contrast());
    }
    expect(seen, everyElement(greaterThan(3)), reason: '$seen');
    await gesture.up();
    await tester.pumpAndSettle();
  });

  testWidgets('没拖过触发线、拖过又拖回来、往回甩：都不触发', (tester) async {
    final repo = _repo();
    await _openInbox(tester, repo);
    final rest = _left(tester, '周会纪要');

    await _swipe(tester, '周会纪要', -60);
    await tester.pumpAndSettle();

    final gesture = await tester.startGesture(
      tester.getCenter(find.text('周会纪要')),
    );
    for (final dx in [-30.0, -100.0, -100.0, 100.0, 90.0]) {
      await gesture.moveBy(Offset(dx, 0));
      await tester.pump(const Duration(milliseconds: 100));
    }
    await gesture.up();
    await tester.pumpAndSettle();

    final flick = await tester.startGesture(
      tester.getCenter(find.text('周会纪要')),
    );
    await flick.moveBy(const Offset(-30, 0));
    await flick.moveBy(const Offset(-180, 0));
    await tester.pump(const Duration(milliseconds: 100));
    for (var i = 1; i <= 4; i++) {
      await flick.moveBy(
        const Offset(20, 0),
        timeStamp: Duration(milliseconds: 1000 + i * 8),
      );
    }
    await flick.up(timeStamp: const Duration(milliseconds: 1034));
    await tester.pumpAndSettle();

    expect(_writes(repo), isEmpty);
    expect(_left(tester, '周会纪要'), rest);
    expect(find.text('撤销'), findsNothing);
  });

  testWidgets('弹回途中再按住：从当前位置接着拖，不跳', (tester) async {
    final repo = _repo();
    await _openInbox(tester, repo);
    final rest = _left(tester, '周会纪要');

    final first = await tester.startGesture(
      tester.getCenter(find.text('周会纪要')),
    );
    await first.moveBy(const Offset(-30, 0));
    await first.moveBy(const Offset(-60, 0));
    await tester.pump(const Duration(milliseconds: 100));
    await first.up();
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 60));
    final midway = _left(tester, '周会纪要');
    expect(midway, inExclusiveRange(rest - 90, rest), reason: '还在弹回');

    final second = await tester.startGesture(
      tester.getCenter(find.text('周会纪要')),
    );
    await second.moveBy(const Offset(-20, 0));
    await tester.pump();
    // 识别出横向拖动前的一小段位移不算在内，所以只会比按住时更靠左一点，不会跳回原点
    expect(_left(tester, '周会纪要'), closeTo(midway, 21));
    await second.up();
    await tester.pumpAndSettle();
    expect(_left(tester, '周会纪要'), rest);
    expect(_writes(repo), isEmpty);
  });

  testWidgets('左滑删除：先从列表收起，撤销后回来，不会真的删', (tester) async {
    final repo = _repo();
    await _openInbox(tester, repo);

    await _swipe(tester, '周会纪要', -200);
    await tester.pumpAndSettle();
    expect(find.text('周会纪要'), findsNothing);
    expect(find.text('报销单'), findsOneWidget);
    expect(find.text('已移至「已删除」'), findsOneWidget);
    expect(_writes(repo), isEmpty, reason: '还在等撤销');

    await tester.tap(find.text('撤销'));
    await tester.pumpAndSettle();
    expect(find.text('周会纪要'), findsOneWidget);
    await tester.pump(const Duration(seconds: 5));
    await tester.pumpAndSettle();
    expect(_writes(repo), isEmpty);
  });

  testWidgets('撤销时间过后才删；又划掉一封时前一封立即删', (tester) async {
    final repo = _repo();
    await _openInbox(tester, repo);

    await _swipe(tester, '周会纪要', -200);
    await tester.pumpAndSettle();
    await _swipe(tester, '报销单', -200);
    await tester.pumpAndSettle();
    expect(_writes(repo), ['deleteMessage(100, allowPermanent=false)']);
    expect(find.text('已移至「已删除」'), findsOneWidget, reason: '只留最新的一条提示');

    repo.messages[10]!.removeWhere((m) => m.id != 102);
    await tester.pump(const Duration(seconds: 5));
    await tester.pumpAndSettle();
    expect(_writes(repo), [
      'deleteMessage(100, allowPermanent=false)',
      'deleteMessage(101, allowPermanent=false)',
    ]);
    expect(find.text('撤销'), findsNothing);
    expect(find.text('报销单'), findsNothing);
  });

  testWidgets('划掉后返回上一页：仍然可以撤销；退到后台时立即删', (tester) async {
    final repo = _repo();
    await _openInbox(tester, repo);
    await _swipe(tester, '周会纪要', -200);
    await tester.pumpAndSettle();
    await tester.binding.handlePopRoute();
    await tester.pumpAndSettle();
    expect(find.byType(MessageListPage), findsNothing);
    await tester.tap(find.text('撤销'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('收件箱'));
    await tester.pumpAndSettle();
    expect(find.text('周会纪要'), findsOneWidget);

    await _swipe(tester, '周会纪要', -200);
    await tester.pumpAndSettle();
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.hidden);
    await tester.pump();
    expect(_writes(repo), ['deleteMessage(100, allowPermanent=false)']);
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    await tester.pumpAndSettle();
  });

  testWidgets('删除失败：提示原因，邮件回到列表', (tester) async {
    final repo = _repo()..writeError = '数据库忙';
    await _openInbox(tester, repo);
    await _swipe(tester, '周会纪要', -200);
    await tester.pumpAndSettle();
    await tester.pump(const Duration(seconds: 4));
    await tester.pumpAndSettle();
    expect(find.text('删除失败：数据库忙'), findsOneWidget);
    expect(find.text('周会纪要'), findsOneWidget);
  });

  testWidgets('会彻底删除的邮件：先确认，取消就弹回，确认后立即删', (tester) async {
    final repo = _repo()..trashed.add(100);
    await _openInbox(tester, repo);
    final rest = _left(tester, '周会纪要');

    await _swipe(tester, '周会纪要', -200);
    await tester.pumpAndSettle();
    expect(find.text('这封邮件将被彻底删除，无法恢复。'), findsOneWidget);
    await tester.tap(find.text('取消'));
    await tester.pumpAndSettle();
    expect(_left(tester, '周会纪要'), rest);
    expect(_writes(repo), isEmpty);

    await _swipe(tester, '周会纪要', -200);
    await tester.pumpAndSettle();
    await tester.tap(find.widgetWithText(FilledButton, '删除'));
    await tester.pumpAndSettle();
    expect(_writes(repo), ['deleteMessage(100, allowPermanent=true)']);
    expect(find.text('已彻底删除'), findsOneWidget);
    expect(find.text('撤销'), findsNothing);
  });

  testWidgets('草稿不能滑动', (tester) async {
    await _openInbox(tester, _repo());
    expect(_row('没写完的信'), findsNothing);
    expect(_row('周会纪要'), findsOneWidget);
  });

  testWidgets('系统关了动画：松手后直接到位，删除照常', (tester) async {
    tester.platformDispatcher.accessibilityFeaturesTestValue =
        const FakeAccessibilityFeatures(disableAnimations: true);
    addTearDown(tester.platformDispatcher.clearAccessibilityFeaturesTestValue);
    final repo = _repo();
    await _openInbox(tester, repo);
    final rest = _left(tester, '周会纪要');

    await _swipe(tester, '周会纪要', 200);
    await tester.pump();
    expect(_left(tester, '周会纪要'), rest);
    expect(_writes(repo), ['setSeen(100, true)']);

    await _swipe(tester, '周会纪要', -200);
    await tester.pump();
    await tester.pump();
    expect(find.text('周会纪要'), findsNothing);
    await tester.pump(const Duration(seconds: 5));
    await tester.pumpAndSettle();
    expect(_writes(repo).last, 'deleteMessage(100, allowPermanent=false)');
  });

  testWidgets('读屏：滑动操作作为自定义操作提供', (tester) async {
    final handle = tester.ensureSemantics();
    final repo = _repo();
    await _openInbox(tester, repo);
    final node = tester.getSemantics(find.text('周会纪要'));
    expect(
      node,
      isSemantics(
        customActions: const [
          CustomSemanticsAction(label: '标为已读'),
          CustomSemanticsAction(label: '删除'),
        ],
      ),
    );
    handle.dispose();
  });
}
