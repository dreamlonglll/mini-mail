// 冒烟：首次进入添加账户、账户 → 文件夹 → 邮件列表 → 阅读、写信校验。全部用假仓库，不需要 Rust 动态库。

import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:mini_mail/data/repository.dart';

import 'support/fake_repository.dart';
import 'support/harness.dart';

FakeRepository _repoWithMail() {
  final repo = FakeRepository(
    accounts: [makeAccount(1, 'lilei@qq.com')],
    folders: {
      1: [
        makeFolder(10, 1, '收件箱', role: FolderRoleKind.inbox, unread: 2),
        makeFolder(11, 1, '已发送', role: FolderRoleKind.sent),
      ],
    },
    messages: {
      10: [
        makeMessage(100, 10, '周会纪要'),
        makeMessage(101, 10, '报销单', seen: true),
      ],
    },
  );
  repo.bodies[100] = const BodyInfo(text: '本周会议的纪要如下。', attachments: []);
  return repo;
}

void main() {
  testWidgets('没有账户时首页是添加账户，添加后进入账户列表', (tester) async {
    final repo = FakeRepository();
    await pumpApp(tester, repo);
    expect(find.text('添加邮箱账户'), findsOneWidget);
    expect(find.text('欢迎使用 Mini Mail'), findsOneWidget);

    await tester.enterText(find.widgetWithText(TextField, '邮箱地址'), 'me@qq.com');
    await tester.pump(const Duration(milliseconds: 300));
    await tester.pumpAndSettle();
    expect(find.text('已识别：QQ 邮箱'), findsOneWidget);
    // 识别出预设后，密码框的标签换成预设的「授权码」
    await tester.enterText(find.widgetWithText(TextField, '授权码'), 'abcd');
    await tester.tap(find.text('测试连接并添加'));
    await tester.pumpAndSettle();

    expect(
      repo.calls,
      contains('addDirectAccount(me@qq.com, skipProbe=false)'),
    );
    expect(find.text('Mini Mail'), findsOneWidget);
    expect(find.text('me@qq.com'), findsOneWidget, reason: '账户列表里的一行');
    expect(find.text('空闲'), findsOneWidget);
    expect(find.text('已添加 me@qq.com，正在同步…'), findsOneWidget);
  });

  testWidgets('连接测试没通过时显示详情，可以选择仍然保存', (tester) async {
    final repo = FakeRepository()
      ..failingProbe = const ProbeOutcome(
        imapOk: false,
        imapDetail: '登录失败：授权码错误',
        smtpOk: true,
        smtpDetail: '握手成功',
      );
    await pumpApp(tester, repo);
    await tester.enterText(find.widgetWithText(TextField, '邮箱地址'), 'me@qq.com');
    await tester.pump(const Duration(milliseconds: 300));
    await tester.pumpAndSettle();
    await tester.enterText(find.widgetWithText(TextField, '授权码'), 'wrong');
    await tester.tap(find.text('测试连接并添加'));
    await tester.pumpAndSettle();

    expect(find.text('登录失败：授权码错误'), findsOneWidget);
    await tester.ensureVisible(find.text('仍然保存'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('仍然保存'));
    await tester.pumpAndSettle();
    expect(repo.calls.last, 'addDirectAccount(me@qq.com, skipProbe=true)');
    expect(repo.accounts, hasLength(1));
  });

  testWidgets('账户 → 文件夹 → 邮件列表 → 阅读', (tester) async {
    final repo = _repoWithMail();
    await pumpApp(tester, repo);

    await tester.tap(find.text('lilei'));
    await tester.pumpAndSettle();
    expect(find.text('收件箱'), findsOneWidget);
    expect(find.text('2'), findsOneWidget, reason: '未读角标');

    await tester.tap(find.text('收件箱'));
    await tester.pumpAndSettle();
    expect(repo.calls, contains('syncFolder(10)'), reason: '进入文件夹时同步一次');
    expect(find.text('周会纪要'), findsOneWidget);
    expect(find.text('报销单'), findsOneWidget);

    await tester.tap(find.text('周会纪要'));
    await tester.pumpAndSettle();
    expect(repo.calls, contains('openMessage(100)'));
    expect(find.text('本周会议的纪要如下。'), findsOneWidget);
  });

  testWidgets('正文还没下载时显示进度，收到 BodyReady 后显示正文', (tester) async {
    final repo = _repoWithMail();
    await pumpApp(tester, repo);
    await tester.tap(find.text('lilei'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('收件箱'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('报销单'));
    await tester.pump();
    await tester.pump();
    expect(find.text('正在从服务器下载正文…'), findsOneWidget);

    repo.bodies[101] = const BodyInfo(text: '发票已附上。', attachments: []);
    repo.emit(makeEvent(MailEventKind.bodyReady, messageId: 101));
    await tester.pumpAndSettle();
    expect(find.text('发票已附上。'), findsOneWidget);
  });

  testWidgets('写信：没有收件人时显示 Rust 侧的提示，填好后交给发件箱发出', (tester) async {
    final repo = _repoWithMail();
    await pumpApp(tester, repo);
    await tester.tap(find.byTooltip('写邮件'));
    await tester.pumpAndSettle();
    await tester.enterText(find.widgetWithText(TextField, '主题'), '你好');
    await tester.tap(find.byTooltip('发送'));
    await tester.pumpAndSettle();
    expect(find.text('请至少填写一位收件人'), findsOneWidget);
    expect(find.text('写邮件'), findsOneWidget, reason: '没通过检查时留在写信页');

    await tester.enterText(
      find.widgetWithText(TextField, '收件人'),
      'hanmeimei@163.com',
    );
    await tester.tap(find.byTooltip('发送'));
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 500));
    expect(repo.calls, contains('prepareSend(hanmeimei@163.com, 你好)'));
    expect(find.text('写邮件'), findsNothing, reason: '通过检查后关闭写信页');
    expect(find.text('邮件即将发出'), findsOneWidget);
    expect(repo.calls, isNot(contains(startsWith('sendDraft'))));

    // 默认 5 秒撤销时间过后从草稿箱发出
    await tester.pump(const Duration(seconds: 5));
    await tester.pump(const Duration(milliseconds: 500));
    expect(repo.calls, contains('sendDraft(900)'));
    expect(find.text('邮件已发送'), findsOneWidget);
    expect(repo.drafts, isEmpty, reason: '发出后草稿删除');
    expect(repo.sentMail.single.subject, '你好');
    await tester.pump(const Duration(seconds: 5));
    await tester.pumpAndSettle();
    expect(find.text('邮件已发送'), findsNothing, reason: '几秒后收起');
  });
}
