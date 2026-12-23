// 阅读页里改动邮件、会关闭页面的操作（删除、移动、标为未读、星标）：执行期间不能重复触发，成功只退出阅读页这一页，
// 失败后可以再点；彻底删除一定先经用户确认。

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
  testWidgets('连点删除：只删一次，只退出一页', (tester) async {
    final repo = _repo();
    await _openReader(tester, repo);

    final gate = repo.writeGate = Completer();
    // 界面还没来得及变成禁用就又点了一下
    await tester.tap(_delete);
    await tester.tap(_delete);
    await tester.pumpAndSettle();
    const write = 'deleteMessage(100, allowPermanent=false)';
    await _expectBusy(tester, repo, write);

    gate.complete();
    await tester.pump();
    // 退场动画期间按钮保持禁用
    _expectActionsEnabled(tester, false);
    await tester.pumpAndSettle();
    expect(_writes(repo), [write]);
    expect(find.text('已移至「已删除」'), findsOneWidget);
    _expectBackToList();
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

  testWidgets('邮件刚被别处移进「已删除」：不会直接彻底删除，提示后再点先弹确认', (tester) async {
    final repo = _repo();
    await _openReader(tester, repo);
    repo.trashed.add(100);

    await tester.tap(_delete);
    await tester.pumpAndSettle();
    expect(find.text('删除失败：这次会彻底删除邮件，请再点一次「删除」并确认'), findsOneWidget);
    expect(find.byType(ReaderPage), findsOneWidget);

    await tester.tap(_delete);
    await tester.pumpAndSettle();
    expect(find.text('这封邮件将被彻底删除，无法恢复。'), findsOneWidget);
    await tester.tap(find.widgetWithText(FilledButton, '删除'));
    await tester.pumpAndSettle();
    expect(_writes(repo), [
      'deleteMessage(100, allowPermanent=false)',
      'deleteMessage(100, allowPermanent=true)',
    ]);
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
    final repo = _repo()..writeError = '数据库忙';
    await _openReader(tester, repo);

    final gate = repo.writeGate = Completer();
    await tester.tap(_delete);
    await tester.pumpAndSettle();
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
    await tester.tap(_delete);
    await tester.pumpAndSettle();
    expect(_writes(repo), [
      'deleteMessage(100, allowPermanent=false)',
      'setSeen(100, false)',
      'moveMessage(100, 11)',
      'deleteMessage(100, allowPermanent=false)',
    ]);
    _expectBackToList();
  });

  testWidgets('执行中按返回先退出了：完成后不再关掉上一页', (tester) async {
    final repo = _repo();
    await _openReader(tester, repo);

    final gate = repo.writeGate = Completer();
    await tester.tap(_delete);
    await tester.pump();
    await tester.binding.handlePopRoute();
    // 退场动画放到一半时删除完成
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
    await tester.tap(_delete);
    await tester.pump();
    await tester.tap(find.byTooltip('回复'));
    await tester.pumpAndSettle();
    gate.complete();
    await tester.pumpAndSettle();
    expect(find.byType(ComposePage), findsOneWidget);
    expect(find.byType(ReaderPage, skipOffstage: false), findsNothing);
    expect(find.byType(MessageListPage, skipOffstage: false), findsOneWidget);
  });
}
