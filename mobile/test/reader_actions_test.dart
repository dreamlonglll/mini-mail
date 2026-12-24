// 阅读页里改动邮件、会关闭页面的操作（删除、移动、标为未读、星标）：执行期间不能重复触发，成功只退出阅读页这一页，
// 失败后可以再点；普通删除可以撤销，彻底删除一定先经用户确认。

import 'dart:async';

import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:mini_mail/data/repository.dart';
import 'package:mini_mail/ui/compose/compose_page.dart';
import 'package:mini_mail/ui/message_list_page.dart';
import 'package:mini_mail/ui/reader_page.dart';

import 'support/fake_repository.dart';
import 'support/harness.dart';

FakeRepository _repo() {
  final repo = FakeRepository(
    accounts: [makeAccount(1, 'lilei@qq.com')],
    folders: {
      1: [
        makeFolder(10, 1, '收件箱', role: FolderRoleKind.inbox),
        makeFolder(11, 1, '工作'),
      ],
    },
    messages: {
      10: [makeMessage(100, 10, '本周新闻')],
    },
  );
  repo.bodies[100] = const BodyInfo(text: '正文', attachments: []);
  return repo;
}

/// 账户 → 文件夹 → 邮件列表 → 阅读页（多退一页就会回到文件夹页）
Future<void> _openReader(WidgetTester tester, FakeRepository repo) async {
  await pumpApp(tester, repo);
  await tester.tap(find.text('lilei'));
  await tester.pumpAndSettle();
  await tester.tap(find.text('收件箱'));
  await tester.pumpAndSettle();
  await tester.tap(find.text('本周新闻'));
  await tester.pumpAndSettle();
  expect(find.byType(ReaderPage), findsOneWidget);
}

final _delete = find.byTooltip('删除');
final _star = find.byTooltip('加星标');
final _more = find.byTooltip('更多');

Future<void> _tapMenu(WidgetTester tester, String item) async {
  await tester.tap(_more);
  await tester.pumpAndSettle();
  await tester.tap(find.text(item));
  await tester.pumpAndSettle();
}

/// 移动到「工作」文件夹：菜单 → 选文件夹
Future<void> _moveToWork(WidgetTester tester) async {
  await _tapMenu(tester, '移动到…');
  await tester.tap(find.text('工作'));
  await tester.pumpAndSettle();
}

List<String> _writes(FakeRepository repo) => repo.calls
    .where(
      (c) =>
          RegExp('^(deleteMessage|moveMessage|setSeen|setFlagged)').hasMatch(c),
    )
    .toList();

/// 删除、星标和「更多」菜单的按钮现在是否可点
void _expectActionsEnabled(WidgetTester tester, bool enabled) {
  bool canTap(Finder button) =>
      tester
          .widget<IconButton>(
            find.ancestor(of: button, matching: find.byType(IconButton)).first,
          )
          .onPressed !=
      null;
  expect(canTap(find.byIcon(Icons.delete_outline)), enabled, reason: '删除');
  expect(canTap(find.byIcon(Icons.star_border)), enabled, reason: '星标');
  expect(canTap(find.byIcon(Icons.adaptive.more)), enabled, reason: '更多');
}

/// 操作进行中：再点一遍删除、星标、更多都没有反应，[write] 只执行了一次；按钮是禁用状态
Future<void> _expectBusy(
  WidgetTester tester,
  FakeRepository repo,
  String write,
) async {
  for (final button in [_delete, _star, _more]) {
    await tester.tap(button, warnIfMissed: false);
    await tester.pumpAndSettle();
  }
  expect(_writes(repo), [write]);
  expect(find.text('标为未读'), findsNothing, reason: '菜单打不开');
  _expectActionsEnabled(tester, false);
}

void _expectBackToList() {
  expect(find.byType(ReaderPage), findsNothing);
  expect(find.byType(MessageListPage), findsOneWidget, reason: '只退出阅读页');
}

void main() {
  testWidgets('连点删除：只退出一页，撤销时间过后才删，只删一次', (tester) async {
    final repo = _repo();
    await _openReader(tester, repo);

    // 界面还没来得及变成禁用就又点了一下
    await tester.tap(_delete);
    await tester.tap(_delete);
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 50));
    // 退场动画期间按钮保持禁用
    _expectActionsEnabled(tester, false);
    await tester.pumpAndSettle();
    _expectBackToList();
    expect(find.text('已移至「已删除」'), findsOneWidget);
    expect(find.text('本周新闻'), findsNothing, reason: '已经从列表收起');
    expect(_writes(repo), isEmpty, reason: '还在等撤销');

    await tester.pump(const Duration(seconds: 4));
    await tester.pumpAndSettle();
    expect(_writes(repo), ['deleteMessage(100, allowPermanent=false)']);
    expect(find.text('撤销'), findsNothing);
  });

  testWidgets('删除后撤销：邮件在列表里展开出现，不会真的删', (tester) async {
    final repo = _repo();
    await _openReader(tester, repo);
    await tester.tap(_delete);
    await tester.pumpAndSettle();

    await tester.tap(find.text('撤销'));
    final heights = <double>[];
    for (var i = 0; i < 20; i++) {
      await tester.pump(const Duration(milliseconds: 16));
      final row = find.ancestor(
        of: find.text('本周新闻', skipOffstage: false),
        matching: find.byType(SizeTransition),
      );
      if (row.evaluate().isNotEmpty) {
        heights.add(tester.getSize(row.last).height);
      }
    }
    await tester.pumpAndSettle();
    expect(find.text('本周新闻'), findsOneWidget);
    expect(heights.first, lessThan(heights.last), reason: '展开，不是突然出现');

    await tester.pump(const Duration(seconds: 5));
    await tester.pumpAndSettle();
    expect(_writes(repo), isEmpty);
  });

  testWidgets('到时间删除失败：提示原因，邮件回到列表', (tester) async {
    final repo = _repo()..writeError = '数据库忙';
    await _openReader(tester, repo);
    await tester.tap(_delete);
    await tester.pumpAndSettle();
    await tester.pump(const Duration(seconds: 4));
    await tester.pumpAndSettle();
    expect(find.text('删除失败：数据库忙'), findsOneWidget);
    expect(find.text('本周新闻'), findsOneWidget);
  });

  testWidgets('彻底删除：用户确认后才允许，取消就不删', (tester) async {
    final repo = _repo()..trashed.add(100);
    await _openReader(tester, repo);

    await tester.tap(_delete);
    await tester.pumpAndSettle();
    expect(find.text('这封邮件将被彻底删除，无法恢复。'), findsOneWidget);
    _expectActionsEnabled(tester, true);
    await tester.tap(find.text('取消'));
    await tester.pumpAndSettle();
    expect(_writes(repo), isEmpty);
    expect(find.byType(ReaderPage), findsOneWidget);

    final gate = repo.writeGate = Completer();
    await tester.tap(_delete);
    await tester.pumpAndSettle();
    await tester.tap(find.widgetWithText(FilledButton, '删除'));
    await tester.pumpAndSettle();
    await _expectBusy(tester, repo, 'deleteMessage(100, allowPermanent=true)');
    gate.complete();
    await tester.pumpAndSettle();
    expect(find.text('已彻底删除'), findsOneWidget);
    _expectBackToList();
  });

  testWidgets('邮件刚被别处移进「已删除」：不会直接彻底删除，先弹确认', (tester) async {
    final repo = _repo();
    await _openReader(tester, repo);
    repo.trashed.add(100);

    await tester.tap(_delete);
    await tester.pumpAndSettle();
    expect(find.text('这封邮件将被彻底删除，无法恢复。'), findsOneWidget);
    expect(_writes(repo), isEmpty);
    await tester.tap(find.widgetWithText(FilledButton, '删除'));
    await tester.pumpAndSettle();
    expect(_writes(repo), ['deleteMessage(100, allowPermanent=true)']);
    _expectBackToList();
  });

  testWidgets('标为未读：进行中不能再点，只退出一页', (tester) async {
    final repo = _repo();
    await _openReader(tester, repo);

    final gate = repo.writeGate = Completer();
    await _tapMenu(tester, '标为未读');
    await _expectBusy(tester, repo, 'setSeen(100, false)');
    gate.complete();
    await tester.pumpAndSettle();
    _expectBackToList();
  });

  testWidgets('移动：进行中不能再点，只退出一页', (tester) async {
    final repo = _repo();
    await _openReader(tester, repo);

    final gate = repo.writeGate = Completer();
    await _moveToWork(tester);
    await _expectBusy(tester, repo, 'moveMessage(100, 11)');
    gate.complete();
    await tester.pumpAndSettle();
    expect(find.text('已移动到「工作」'), findsOneWidget);
    _expectBackToList();
  });

  testWidgets('星标：进行中不重复触发，按钮不变灰', (tester) async {
    final repo = _repo();
    await _openReader(tester, repo);

    final gate = repo.writeGate = Completer();
    await tester.tap(_star);
    await tester.tap(_star);
    await tester.tap(_delete);
    await tester.pumpAndSettle();
    expect(_writes(repo), ['setFlagged(100, true)']);
    _expectActionsEnabled(tester, true);
    gate.complete();
    await tester.pumpAndSettle();
    expect(find.byType(ReaderPage), findsOneWidget);
    _expectActionsEnabled(tester, true);
  });

  testWidgets('失败后留在阅读页，按钮恢复可点', (tester) async {
    final repo = _repo()
      ..trashed.add(100)
      ..writeError = '数据库忙';
    await _openReader(tester, repo);

    Future<void> confirmDelete() async {
      await tester.tap(_delete);
      await tester.pumpAndSettle();
      await tester.tap(find.widgetWithText(FilledButton, '删除'));
      await tester.pumpAndSettle();
    }

    final gate = repo.writeGate = Completer();
    await confirmDelete();
    _expectActionsEnabled(tester, false);
    gate.complete();
    await tester.pumpAndSettle();
    expect(find.text('删除失败：数据库忙'), findsOneWidget);
    expect(find.byType(ReaderPage), findsOneWidget);
    _expectActionsEnabled(tester, true);

    await _tapMenu(tester, '标为未读');
    _expectActionsEnabled(tester, true);
    await _moveToWork(tester);
    _expectActionsEnabled(tester, true);
    expect(find.byType(ReaderPage), findsOneWidget);

    repo.writeError = null;
    await confirmDelete();
    expect(_writes(repo), [
      'deleteMessage(100, allowPermanent=true)',
      'setSeen(100, false)',
      'moveMessage(100, 11)',
      'deleteMessage(100, allowPermanent=true)',
    ]);
    _expectBackToList();
  });

  testWidgets('执行中按返回先退出了：完成后不再关掉上一页', (tester) async {
    final repo = _repo();
    await _openReader(tester, repo);

    final gate = repo.writeGate = Completer();
    await _tapMenu(tester, '标为未读');
    await tester.binding.handlePopRoute();
    // 退场动画放到一半时写库完成
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 50));
    gate.complete();
    await tester.pumpAndSettle();
    _expectBackToList();
  });

  testWidgets('执行中打开了回复：完成后关掉的是阅读页，不是写信页', (tester) async {
    final repo = _repo();
    await _openReader(tester, repo);

    final gate = repo.writeGate = Completer();
    await _tapMenu(tester, '标为未读');
    await tester.tap(find.text('回复'));
    await tester.pumpAndSettle();
    gate.complete();
    await tester.pumpAndSettle();
    expect(find.byType(ComposePage), findsOneWidget);
    expect(find.byType(ReaderPage, skipOffstage: false), findsNothing);
    expect(find.byType(MessageListPage, skipOffstage: false), findsOneWidget);
  });
}
