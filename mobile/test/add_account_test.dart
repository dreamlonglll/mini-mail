// 添加账户：手动填写服务器（没有预设时自动展开、有预设时主动选择）、参数校验提示、连接测试失败后仍然保存。
// 全部用假仓库，不需要 Rust 动态库。

import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:mini_mail/data/repository.dart';

import 'support/fake_repository.dart';
import 'support/harness.dart';

Future<void> _enterEmail(WidgetTester tester, String email) async {
  await tester.enterText(find.widgetWithText(TextField, '邮箱地址'), email);
  await tester.pump(const Duration(milliseconds: 300));
  await tester.pumpAndSettle();
}

TextEditingController _field(WidgetTester tester, String label) =>
    tester.widget<TextField>(find.widgetWithText(TextField, label)).controller!;

Future<void> _tapVisible(WidgetTester tester, Finder finder) async {
  await tester.ensureVisible(finder);
  await tester.pumpAndSettle();
  await tester.tap(finder);
  await tester.pumpAndSettle();
}

void main() {
  testWidgets('没有预设的邮箱自动展开手动设置，填写服务器后测试连接并添加', (tester) async {
    final repo = FakeRepository();
    await pumpApp(tester, repo);
    expect(find.text('IMAP 服务器'), findsNothing);

    await _enterEmail(tester, 'me@corp.example');
    expect(find.text('没有「corp.example」的预设配置，请手动填写服务器'), findsOneWidget);
    expect(_field(tester, 'IMAP 端口').text, '993');
    expect(_field(tester, 'SMTP 端口').text, '465');

    await tester.enterText(
      find.widgetWithText(TextField, 'IMAP 服务器'),
      'mail.corp.example',
    );
    await tester.enterText(
      find.widgetWithText(TextField, 'SMTP 服务器'),
      'smtp.corp.example',
    );
    // SMTP 改成 STARTTLS：端口还是默认值，跟着换成 587
    await _tapVisible(tester, find.text('STARTTLS').last);
    expect(_field(tester, 'SMTP 端口').text, '587');
    expect(_field(tester, 'IMAP 端口').text, '993');

    await tester.enterText(find.widgetWithText(TextField, '登录用户名（可选）'), 'me');
    await tester.enterText(find.widgetWithText(TextField, '密码 / 授权码'), 'pw');
    await _tapVisible(tester, find.text('测试连接并添加'));

    expect(repo.calls, ['addManualAccount(me@corp.example, skipProbe=false)']);
    final req = repo.manualRequests.single;
    expect(req.login, 'me');
    expect(req.secret, 'pw');
    expect(
      (req.imap.host, req.imap.port, req.imap.security),
      ('mail.corp.example', 993, ServerSecurity.tls),
    );
    expect(
      (req.smtp.host, req.smtp.port, req.smtp.security),
      ('smtp.corp.example', 587, ServerSecurity.startTls),
    );
    expect(find.text('已添加 me@corp.example，正在同步…'), findsOneWidget);
  });

  testWidgets('有预设时可以选择手动设置服务器，预填预设的服务器', (tester) async {
    final repo = FakeRepository();
    await pumpApp(tester, repo);
    await _enterEmail(tester, 'me@qq.com');
    expect(find.text('已识别：QQ 邮箱'), findsOneWidget);

    await _tapVisible(tester, find.text('手动设置服务器'));
    expect(find.text('已识别：QQ 邮箱'), findsNothing);
    expect(_field(tester, 'IMAP 服务器').text, 'imap.qq.com');
    expect(_field(tester, 'SMTP 服务器').text, 'smtp.qq.com');
    expect(find.text('使用预设配置'), findsOneWidget);

    await tester.enterText(find.widgetWithText(TextField, '密码 / 授权码'), 'code');
    await _tapVisible(tester, find.text('测试连接并添加'));
    expect(repo.manualRequests.single.imap.host, 'imap.qq.com');
  });

  testWidgets('参数校验提示显示在表单里；连接测试没通过可以仍然保存', (tester) async {
    final repo = FakeRepository()
      ..failingProbe = const ProbeOutcome(
        imapOk: false,
        imapDetail: '无法连接 mail.corp.example:993',
        smtpOk: true,
        smtpDetail: '握手成功',
      );
    await pumpApp(tester, repo);
    await _enterEmail(tester, 'me@corp.example');
    await tester.enterText(find.widgetWithText(TextField, '密码 / 授权码'), 'pw');

    // 没填 IMAP 服务器：Rust 侧的提示原样显示
    await _tapVisible(tester, find.text('测试连接并添加'));
    expect(find.text('请填写 IMAP 服务器主机名'), findsOneWidget);
    expect(repo.accounts, isEmpty);

    await tester.enterText(
      find.widgetWithText(TextField, 'IMAP 服务器'),
      'mail.corp.example',
    );
    await tester.enterText(
      find.widgetWithText(TextField, 'SMTP 服务器'),
      'smtp.corp.example',
    );
    await _tapVisible(tester, find.text('测试连接并添加'));
    expect(find.text('无法连接 mail.corp.example:993'), findsOneWidget);
    expect(repo.accounts, isEmpty);

    await _tapVisible(tester, find.text('仍然保存'));
    expect(
      repo.calls.last,
      'addManualAccount(me@corp.example, skipProbe=true)',
    );
    expect(repo.accounts, hasLength(1));
  });
}
