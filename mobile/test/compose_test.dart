// 写信：回复 / 转发的预填、自动保存与草稿箱、返回时保存或丢弃、附件、收件人补全、空主题提醒、撤销发送、发送失败后重新编辑、
// 账户签名。全部用假仓库与假原生能力，不需要 Rust 动态库。

import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:mini_mail/data/repository.dart';
import 'package:mini_mail/platform/device_services.dart';
import 'package:mini_mail/services/sync_settings.dart';

import 'support/fake_repository.dart';
import 'support/fake_services.dart';
import 'support/harness.dart';

const _html = HtmlBody(
  html: '<p>本周会议的纪要如下。</p>',
  linkPrefix: 'https://link.mini-mail.invalid/',
  links: [],
  remoteImages: 0,
  remoteAllowed: false,
  senderTrusted: false,
  senderTrustedUnverified: false,
  inlineOmitted: 0,
  remoteViaServer: false,
  proxyPending: false,
  remoteLoaded: 0,
  remoteFailed: 0,
);

AttachmentInfo _attachment(int index, String name) => AttachmentInfo(
  index: index,
  filename: name,
  safeName: name,
  mimeType: 'application/pdf',
  size: 4096,
  inline: false,
  dangerous: false,
  openBlocked: false,
);

FakeRepository _repo({String signature = '', bool html = false}) {
  final repo = FakeRepository(
    accounts: [makeAccount(1, 'lilei@qq.com', signature: signature)],
    folders: {
      1: [
        makeFolder(10, 1, '收件箱', role: FolderRoleKind.inbox),
        makeFolder(12, 1, '草稿箱', role: FolderRoleKind.drafts),
      ],
    },
    messages: {
      10: [makeMessage(100, 10, '周会纪要')],
      12: [],
    },
  );
  repo.bodies[100] = BodyInfo(
    text: '本周会议的纪要如下。',
    html: html ? _html.html : null,
    attachments: [_attachment(0, '纪要.pdf')],
  );
  if (html) repo.htmlBodies[100] = _html;
  return repo;
}

Finder _field(String label) => find.widgetWithText(TextField, label);

String _text(WidgetTester tester, String label) =>
    tester.widget<TextField>(_field(label)).controller!.text;

final _body = find.byWidgetPredicate(
  (w) => w is TextField && w.decoration?.hintText == '正文',
);

String _bodyText(WidgetTester tester) =>
    tester.widget<TextField>(_body).controller!.text;

Future<void> _openMail(WidgetTester tester) async {
  await tester.tap(find.text('lilei'));
  await tester.pumpAndSettle();
  await tester.tap(find.text('收件箱'));
  await tester.pumpAndSettle();
  await tester.tap(find.text('周会纪要'));
  await tester.pumpAndSettle();
}

Future<void> _newMail(WidgetTester tester) async {
  await tester.tap(find.byTooltip('写邮件'));
  await tester.pumpAndSettle();
}

/// 点发送（已填主题），等写信页关闭、底部提示条出来
Future<void> _send(WidgetTester tester) async {
  await tester.tap(find.byTooltip('发送'));
  await tester.pump();
  await tester.pump(const Duration(milliseconds: 500));
}

int _count(FakeRepository repo, String prefix) =>
    repo.calls.where((c) => c.startsWith(prefix)).length;

/// 系统返回键（material_ui 的返回按钮不是 flutter_test 的 pageBack 认得的类型）
Future<void> _back(WidgetTester tester) async {
  await tester.binding.handlePopRoute();
  await tester.pump();
}

void main() {
  testWidgets('回复：收件人、主题、签名与保留排版的引用；发送后可以撤销，回到写信页接着改，返回时丢弃', (tester) async {
    final repo = _repo(signature: '李雷', html: true);
    await pumpApp(tester, repo);
    await _openMail(tester);

    await tester.tap(find.byTooltip('回复'));
    await tester.pumpAndSettle();
    expect(repo.calls, contains('replyDraft(100, all=false)'));
    expect(find.text('回复'), findsOneWidget, reason: '写信页标题');
    expect(_text(tester, '收件人'), 'zhang@example.com');
    expect(_text(tester, '主题'), 'Re: 周会纪要');
    expect(_bodyText(tester), '\n\n李雷', reason: '正文开头是签名，引用不放进正文');
    expect(find.text('引用原文'), findsOneWidget);
    expect(find.text('发出时保留原邮件的排版'), findsOneWidget);

    // 引用原文可以展开看内容
    expect(find.text('> 本周会议的纪要如下。'), findsNothing);
    await tester.tap(find.text('引用原文'));
    await tester.pumpAndSettle();
    expect(find.text('> 本周会议的纪要如下。'), findsOneWidget);

    await tester.enterText(_body, '收到，谢谢。\n\n李雷');
    await _send(tester);
    expect(repo.calls, contains('prepareSend(zhang@example.com, Re: 周会纪要)'));
    expect(find.text('回复'), findsOneWidget, reason: '回到阅读页（正文末尾的回复按钮）');
    expect(find.text('邮件即将发出'), findsOneWidget);
    final saved = repo.drafts[900]!;
    expect(saved.replyToMessageId, 100);
    expect(saved.quote?.html, _html.html, reason: '保留排版的引用随草稿保存');

    await tester.tap(find.text('撤销'));
    await tester.pumpAndSettle();
    expect(find.text('邮件即将发出'), findsNothing);
    expect(_text(tester, '主题'), 'Re: 周会纪要', reason: '撤销后回到写信页');
    expect(_bodyText(tester), '收到，谢谢。\n\n李雷');
    expect(find.text('引用原文'), findsOneWidget);
    await tester.pump(const Duration(seconds: 10));
    expect(_count(repo, 'sendDraft'), 0, reason: '撤销后不再发出');

    // 这封是这次新写的：返回时问保存还是丢弃，丢弃删掉草稿箱里的那封
    await _back(tester);
    await tester.pumpAndSettle();
    expect(find.text('保存为草稿？'), findsOneWidget);
    await tester.tap(find.text('丢弃'));
    await tester.pumpAndSettle();
    expect(repo.calls, contains('deleteDraft(900)'));
    expect(repo.drafts, isEmpty);
    expect(find.text('草稿已丢弃'), findsOneWidget);
  });

  testWidgets('回复：原邮件没有 HTML 时纯文本引用接在签名后面；可以把保留排版的引用改为纯文本', (tester) async {
    final repo = _repo(signature: '李雷');
    await pumpApp(tester, repo);
    await _openMail(tester);
    await tester.tap(find.byTooltip('更多'));
    await tester.pumpAndSettle();
    await tester.tap(find.widgetWithText(PopupMenuItem<String>, '全部回复'));
    await tester.pumpAndSettle();
    expect(repo.calls, contains('replyDraft(100, all=true)'));
    expect(find.text('全部回复'), findsOneWidget);
    expect(
      _text(tester, '抄送'),
      'me@example.com',
      reason: '全部回复把其余收件人放进抄送，抄送栏自动展开',
    );
    expect(find.text('引用原文'), findsNothing);
    expect(_bodyText(tester), '\n\n李雷\n\n在 1765000000，张三 写道：\n> 本周会议的纪要如下。');
  });

  testWidgets('保留排版的引用改为纯文本：引用并进正文，引用卡片收起', (tester) async {
    final repo = _repo(html: true);
    await pumpApp(tester, repo);
    await _openMail(tester);
    await tester.tap(find.byTooltip('回复'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('改为纯文本引用'));
    await tester.pumpAndSettle();
    expect(find.text('引用原文'), findsNothing);
    expect(_bodyText(tester), '\n\n在 1765000000，张三 写道：\n> 本周会议的纪要如下。');

    await _send(tester);
    expect(repo.drafts[900]!.quote, isNull);
    await tester.pump(const Duration(seconds: 6));
  });

  testWidgets('转发：主题加 Fwd:，带上原邮件的附件；本机没有的附件提示没能带上', (tester) async {
    final repo = _repo()..forwardSkipped = 1;
    await pumpApp(tester, repo);
    await _openMail(tester);
    await tester.tap(find.byTooltip('更多'));
    await tester.pumpAndSettle();
    await tester.tap(find.widgetWithText(PopupMenuItem<String>, '转发'));
    await tester.pumpAndSettle();
    expect(find.text('转发'), findsOneWidget);
    expect(_text(tester, '主题'), 'Fwd: 周会纪要');
    expect(_text(tester, '收件人'), isEmpty);
    expect(find.text('纪要.pdf'), findsOneWidget);
    expect(find.text('4.0 KB'), findsOneWidget);
    expect(find.text('原邮件有 1 个附件没有保存在本机，没能一起转发'), findsOneWidget);

    await tester.enterText(_field('收件人'), 'hanmeimei@163.com');
    await _send(tester);
    final saved = repo.drafts[900]!;
    expect(saved.attachments.single.filename, '纪要.pdf');
    expect(saved.attachments.single.messageId, 900, reason: '存进草稿后附件是草稿自己的');
    await tester.pump(const Duration(seconds: 6));
    expect(repo.sentMail.single.subject, 'Fwd: 周会纪要');
  });

  testWidgets('自动保存：停止输入 3 秒后存进草稿箱；返回时保存为草稿，草稿箱里点开接着写，返回直接保存修改', (
    tester,
  ) async {
    final repo = _repo();
    await pumpApp(tester, repo);
    await _newMail(tester);
    expect(find.text('写邮件'), findsOneWidget);

    await tester.enterText(_field('收件人'), 'hanmeimei@163.com');
    await tester.enterText(_field('主题'), '周末聚餐');
    await tester.pump(const Duration(seconds: 2));
    expect(_count(repo, 'saveDraft'), 0, reason: '还在输入：不存');
    await tester.pump(const Duration(seconds: 2));
    await tester.pumpAndSettle();
    expect(_count(repo, 'saveDraft'), 1);
    expect(find.textContaining('草稿已保存'), findsOneWidget);

    await _back(tester);
    await tester.pumpAndSettle();
    expect(find.text('保存为草稿？'), findsOneWidget);
    await tester.tap(find.text('保存'));
    await tester.pumpAndSettle();
    expect(find.text('写邮件'), findsNothing);
    expect(find.text('草稿已保存到「草稿箱」'), findsOneWidget);
    expect(_count(repo, 'saveDraft'), 1, reason: '没有新的修改，不用再存');
    expect(repo.drafts[900]!.subject, '周末聚餐');

    await tester.tap(find.text('lilei'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('草稿箱'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('周末聚餐'));
    await tester.pumpAndSettle();
    expect(repo.calls, contains('loadDraft(900)'));
    expect(find.text('编辑草稿'), findsOneWidget);
    expect(_text(tester, '收件人'), 'hanmeimei@163.com');

    await tester.enterText(_body, '周六晚上六点见。');
    await _back(tester);
    await tester.pumpAndSettle();
    expect(find.text('保存为草稿？'), findsNothing, reason: '草稿箱里的草稿：直接保存修改');
    expect(find.text('编辑草稿'), findsNothing);
    // 前一条提示还在显示，这一条排在后面
    await tester.pump(const Duration(seconds: 5));
    await tester.pumpAndSettle();
    expect(find.text('草稿已保存'), findsOneWidget);
    expect(repo.drafts[900]!.body, '周六晚上六点见。');
  });

  testWidgets('没动过的新邮件直接关闭；内容删光了也不留草稿', (tester) async {
    final repo = _repo(signature: '李雷');
    await pumpApp(tester, repo);
    await _newMail(tester);
    expect(_bodyText(tester), '\n\n李雷');
    await _back(tester);
    await tester.pumpAndSettle();
    expect(find.text('保存为草稿？'), findsNothing);
    expect(find.text('写邮件'), findsNothing);

    await _newMail(tester);
    await tester.enterText(_field('主题'), '临时');
    await tester.pump(const Duration(seconds: 4));
    await tester.pumpAndSettle();
    expect(repo.drafts, hasLength(1));
    await tester.enterText(_field('主题'), '');
    await _back(tester);
    await tester.pumpAndSettle();
    expect(find.text('保存为草稿？'), findsNothing);
    expect(repo.drafts, isEmpty, reason: '自动保存过的那封一并删掉');
  });

  testWidgets('菜单：存草稿、丢弃草稿（先确认）', (tester) async {
    final repo = _repo();
    await pumpApp(tester, repo);
    await _newMail(tester);
    await tester.enterText(_field('主题'), '计划');
    await tester.tap(find.byTooltip('更多'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('存草稿'));
    await tester.pumpAndSettle();
    expect(repo.drafts[900]!.subject, '计划');
    expect(find.text('草稿已保存到「草稿箱」'), findsOneWidget);

    await tester.tap(find.byTooltip('更多'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('丢弃草稿'));
    await tester.pumpAndSettle();
    expect(find.text('丢弃这封草稿？'), findsOneWidget);
    await tester.tap(find.widgetWithText(FilledButton, '丢弃'));
    await tester.pumpAndSettle();
    expect(repo.drafts, isEmpty);
    expect(find.text('写邮件'), findsNothing);
  });

  testWidgets('空主题：先提醒，可以回去填写，也可以仍然发送', (tester) async {
    final repo = _repo();
    await pumpApp(tester, repo);
    await _newMail(tester);
    await tester.enterText(_field('收件人'), 'hanmeimei@163.com');
    await tester.tap(find.byTooltip('发送'));
    await tester.pumpAndSettle();
    expect(find.text('这封邮件没有主题'), findsOneWidget);
    expect(find.text('主题为空可能会让收件人难以识别邮件内容，确定要继续发送吗？'), findsOneWidget);
    await tester.tap(find.text('回去填写'));
    await tester.pumpAndSettle();
    expect(_count(repo, 'prepareSend'), 0);
    final subject = tester.widget<TextField>(_field('主题'));
    expect(subject.focusNode!.hasFocus, isTrue, reason: '回去填写主题');

    await tester.tap(find.byTooltip('发送'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('仍然发送'));
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 500));
    expect(repo.calls, contains('prepareSend(hanmeimei@163.com, )'));
    expect(find.text('邮件即将发出'), findsOneWidget);
    await tester.pump(const Duration(seconds: 6));
    expect(_count(repo, 'sendDraft'), 1);
  });

  testWidgets('附件：选文件后列出，超过 25 MB 的提示没有添加；移除后删掉副本，发出前副本读进库后删掉', (tester) async {
    final repo = _repo();
    final services = FakeDeviceServices()
      ..nextPick = const AttachmentPick(
        files: [
          PickedFile(
            path: '/cache/compose/a',
            name: '报价单.pdf',
            mimeType: 'application/pdf',
            size: 2048,
          ),
        ],
        tooLarge: ['录像.mp4'],
      );
    await pumpApp(tester, repo, services: services);
    await _newMail(tester);

    await tester.tap(find.byTooltip('添加附件'));
    await tester.pumpAndSettle();
    expect(services.pickLimits, [25 * 1024 * 1024]);
    expect(find.text('报价单.pdf'), findsOneWidget);
    expect(find.text('2.0 KB'), findsOneWidget);
    expect(find.text('「录像.mp4」超过 25 MB，没有添加：邮件服务商通常不接收这么大的附件'), findsOneWidget);

    await tester.tap(find.byTooltip('移除附件'));
    await tester.pumpAndSettle();
    expect(find.text('报价单.pdf'), findsNothing);
    expect(services.deletedFiles, ['/cache/compose/a']);

    services.nextPick = const AttachmentPick(
      files: [
        PickedFile(
          path: '/cache/compose/b',
          name: '合同.docx',
          mimeType: 'application/octet-stream',
          size: 10,
        ),
      ],
    );
    await tester.tap(find.byTooltip('添加附件'));
    await tester.pumpAndSettle();
    await tester.enterText(_field('收件人'), 'hanmeimei@163.com');
    await tester.enterText(_field('主题'), '合同');
    await _send(tester);
    expect(repo.drafts[900]!.attachments.single.filename, '合同.docx');
    expect(services.deletedFiles, contains('/cache/compose/b'));
    await tester.pump(const Duration(seconds: 6));
  });

  testWidgets('收件人补全：按名字或邮箱匹配往来联系人，选中后接着输入下一位', (tester) async {
    final repo = _repo()
      ..contacts = const [
        AddressInfo(name: '韩梅梅', email: 'hanmeimei@163.com'),
        AddressInfo(email: 'lily@qq.com'),
      ];
    await pumpApp(tester, repo);
    await _newMail(tester);

    await tester.enterText(_field('收件人'), '梅');
    await tester.pump();
    expect(find.text('韩梅梅'), findsOneWidget);
    expect(find.text('hanmeimei@163.com'), findsOneWidget);
    expect(find.text('lily@qq.com'), findsNothing);
    await tester.tap(find.text('韩梅梅'));
    await tester.pump();
    expect(_text(tester, '收件人'), '韩梅梅 <hanmeimei@163.com>, ');
    expect(find.text('hanmeimei@163.com'), findsNothing, reason: '选中后候选收起');

    await tester.enterText(_field('收件人'), '韩梅梅 <hanmeimei@163.com>, li');
    await tester.pump();
    expect(find.text('lily@qq.com'), findsOneWidget);
    await tester.tap(find.text('lily@qq.com'));
    await tester.pump();
    expect(_text(tester, '收件人'), '韩梅梅 <hanmeimei@163.com>, lily@qq.com, ');
  });

  testWidgets('发送失败：提示留在草稿箱，重新编辑时顶部显示原因', (tester) async {
    final repo = _repo()..sendFailure = const SendFailure('SMTP 认证失败：密码错误');
    await pumpApp(tester, repo);
    await _newMail(tester);
    await tester.enterText(_field('收件人'), 'hanmeimei@163.com');
    await tester.enterText(_field('主题'), '周报');
    await _send(tester);
    await tester.pump(const Duration(seconds: 5));
    await tester.pumpAndSettle();
    expect(_count(repo, 'sendDraft'), 1);
    expect(find.text('发送失败：SMTP 认证失败：密码错误\n邮件留在「草稿箱」里'), findsOneWidget);
    expect(repo.drafts, contains(900), reason: '失败的邮件留在草稿箱');

    await tester.tap(find.text('重新编辑'));
    await tester.pumpAndSettle();
    expect(find.text('编辑草稿'), findsOneWidget);
    expect(find.text('SMTP 认证失败：密码错误'), findsOneWidget);
    expect(_text(tester, '主题'), '周报');

    // 改好后再发：成功
    repo.sendFailure = null;
    await _send(tester);
    await tester.pump(const Duration(seconds: 6));
    expect(repo.sentMail.single.subject, '周报');
  });

  testWidgets('撤销发送设为关闭：点发送后立即发出', (tester) async {
    final repo = _repo();
    final settings = MemorySettingsStore();
    await pumpApp(tester, repo, settingsStore: settings);
    await tester.tap(find.byTooltip('设置'));
    await tester.pumpAndSettle();
    await tester.scrollUntilVisible(find.text('撤销发送'), 100);
    await tester.tap(find.text('关闭'));
    await tester.pumpAndSettle();
    expect(settings.undoSendSeconds, 0);
    await _back(tester);
    await tester.pumpAndSettle();

    await _newMail(tester);
    await tester.enterText(_field('收件人'), 'hanmeimei@163.com');
    await tester.enterText(_field('主题'), '马上发');
    await _send(tester);
    expect(find.text('邮件即将发出'), findsNothing);
    expect(_count(repo, 'sendDraft'), 1);
    expect(find.text('邮件已发送'), findsOneWidget);
    await tester.pump(const Duration(seconds: 5));
  });

  testWidgets('App 退到后台：写信页立即保存草稿，等撤销的邮件立即发出', (tester) async {
    final repo = _repo();
    await pumpApp(tester, repo);
    await _newMail(tester);
    await tester.enterText(_field('主题'), '后台');
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.hidden);
    await tester.pump();
    expect(_count(repo, 'saveDraft'), 1, reason: '不等 3 秒');
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    await tester.pump();

    await tester.enterText(_field('收件人'), 'hanmeimei@163.com');
    await _send(tester);
    expect(find.text('邮件即将发出'), findsOneWidget);
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.hidden);
    await tester.pump();
    expect(_count(repo, 'sendDraft'), 1, reason: '离开 App 就没法撤销了，立即发出');
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    await tester.pump(const Duration(seconds: 5));
  });

  testWidgets('账户签名：在「发件人与签名」里设置，写新邮件自动带上；换发件账户时换成新账户的签名', (tester) async {
    final repo = _repo()
      ..accounts.add(makeAccount(2, 'lilei@163.com'))
      ..folders[2] = [makeFolder(20, 2, '收件箱', role: FolderRoleKind.inbox)];
    await pumpApp(tester, repo);

    await tester.tap(find.byTooltip('更多').first);
    await tester.pumpAndSettle();
    await tester.tap(find.text('发件人与签名'));
    await tester.pumpAndSettle();
    expect(find.text('lilei@qq.com'), findsOneWidget);
    await tester.enterText(_field('发件人名称'), '李雷');
    await tester.enterText(_field('邮件签名'), 'Li Lei\nMini Mail');
    await tester.tap(find.text('保存'));
    await tester.pumpAndSettle();
    expect(
      repo.calls,
      contains('updateAccountProfile(1, 李雷, Li Lei\nMini Mail)'),
    );
    expect(find.text('已保存发件人名称与签名'), findsOneWidget);

    await _newMail(tester);
    expect(_bodyText(tester), '\n\nLi Lei\nMini Mail');

    // 换到没有签名的账户：签名去掉；再换回来：签名回来
    await tester.tap(find.byType(DropdownButtonFormField<int>));
    await tester.pumpAndSettle();
    await tester.tap(find.text('lilei@163.com').last);
    await tester.pumpAndSettle();
    expect(_bodyText(tester), '');
    await tester.tap(find.byType(DropdownButtonFormField<int>));
    await tester.pumpAndSettle();
    await tester.tap(find.text('lilei@qq.com').last);
    await tester.pumpAndSettle();
    expect(_bodyText(tester), '\n\nLi Lei\nMini Mail');
  });

  testWidgets('发件人与签名：有没保存的修改时返回先确认', (tester) async {
    final repo = _repo();
    await pumpApp(tester, repo);
    await tester.tap(find.byTooltip('更多'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('发件人与签名'));
    await tester.pumpAndSettle();
    await tester.enterText(_field('邮件签名'), '李雷');
    await tester.pump();
    await _back(tester);
    await tester.pumpAndSettle();
    expect(find.text('放弃修改？'), findsOneWidget);
    await tester.tap(find.text('继续编辑'));
    await tester.pumpAndSettle();
    expect(find.text('发件人与签名'), findsOneWidget);
    await _back(tester);
    await tester.pumpAndSettle();
    await tester.tap(find.text('放弃'));
    await tester.pumpAndSettle();
    expect(find.text('发件人与签名'), findsNothing);
    expect(_count(repo, 'updateAccountProfile'), 0);
  });
}
