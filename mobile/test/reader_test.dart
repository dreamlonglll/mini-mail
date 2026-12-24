// 阅读页：HTML 正文的远程图片拦截提示、信任发件人、链接二次确认（反钓鱼警告）、附件打开确认。
// 全部用假仓库与假原生能力（HTML 正文不建 WebView），不需要 Rust 动态库。

import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:mini_mail/data/repository.dart';

import 'support/fake_repository.dart';
import 'support/harness.dart';

const _linkPrefix = 'https://link.mini-mail.invalid/';

AttachmentInfo _attachment(
  int index,
  String name, {
  bool inline = false,
  bool dangerous = false,
  bool openBlocked = false,
}) => AttachmentInfo(
  index: index,
  filename: name,
  safeName: name,
  mimeType: 'application/octet-stream',
  size: 2048,
  inline: inline,
  dangerous: dangerous,
  openBlocked: openBlocked,
);

/// `relay`：账户经邮件服务器收发（远程图片只经服务器的图片代理加载）
FakeRepository _repoWithHtml({bool relay = false}) {
  final repo = FakeRepository(
    accounts: [makeAccount(1, 'lilei@qq.com', serverId: relay ? 1 : null)],
    servers: [if (relay) makeServer(1, 'mail.home.example')],
    folders: {
      1: [makeFolder(10, 1, '收件箱', role: FolderRoleKind.inbox)],
    },
    messages: {
      10: [makeMessage(100, 10, '本周新闻')],
    },
  );
  repo.bodies[100] = BodyInfo(
    text: '本周新闻（纯文本）',
    html: '<p>本周新闻</p>',
    attachments: [
      _attachment(0, 'logo.png', inline: true),
      _attachment(1, '报价单.docm', dangerous: true),
      _attachment(2, '更新.apk', dangerous: true, openBlocked: true),
    ],
  );
  repo.htmlBodies[100] = HtmlBody(
    html: '<p>本周新闻</p>',
    linkPrefix: _linkPrefix,
    links: const [
      BodyLink(href: 'https://evil.example/login', text: 'www.bank.com'),
      BodyLink(href: 'mailto:hr@example.com', text: '写信给我们'),
      BodyLink(href: 'javascript:alert(1)', text: '点我'),
    ],
    remoteImages: 3,
    remoteAllowed: false,
    senderEmail: 'news@example.com',
    senderTrusted: false,
    senderTrustedUnverified: false,
    inlineOmitted: 0,
    remoteViaServer: relay,
    proxyPending: false,
    remoteLoaded: 0,
    remoteFailed: 0,
  );
  return repo;
}

Future<void> _openNews(WidgetTester tester) async {
  await tester.tap(find.text('lilei'));
  await tester.pumpAndSettle();
  await tester.tap(find.text('收件箱'));
  await tester.pumpAndSettle();
  await tester.tap(find.text('本周新闻'));
  await tester.pumpAndSettle();
}

/// 点正文里的链接，等确认框弹出并过了防双击的 400ms
Future<void> _tapLink(WidgetTester tester, String text) async {
  await tester.tap(find.text('链接：$text'));
  await tester.pumpAndSettle();
  await tester.pump(const Duration(milliseconds: 500));
}

void main() {
  testWidgets('HTML 正文：远程图片默认拦截，可以只对本封显示', (tester) async {
    final repo = _repoWithHtml();
    await pumpApp(tester, repo);
    await _openNews(tester);

    expect(repo.calls, contains('getHtmlBody(100, allowRemote=false)'));
    expect(find.text('HTML 正文'), findsOneWidget);
    expect(find.text('本周新闻（纯文本）'), findsNothing, reason: '有 HTML 时不显示纯文本');
    expect(find.text('已拦截 3 个远程图片，保护你的隐私'), findsOneWidget);

    await tester.tap(find.text('显示远程图片'));
    await tester.pumpAndSettle();
    expect(repo.calls.last, 'getHtmlBody(100, allowRemote=true)');
    expect(find.text('HTML 正文（显示远程图片）'), findsOneWidget);
    expect(find.textContaining('已拦截'), findsNothing);
    expect(repo.trustedSenders, isEmpty, reason: '只对本封生效，不写信任列表');
  });

  testWidgets('经服务器的账户：放行后先显示正文，再经服务器的图片代理加载图片', (tester) async {
    final repo = _repoWithHtml(relay: true);
    repo.proxiedBodies[100] = const HtmlBody(
      html: '<p>本周新闻<img src="data:image/png;base64,AA=="></p>',
      linkPrefix: _linkPrefix,
      links: [],
      remoteImages: 3,
      remoteAllowed: true,
      senderTrusted: false,
      senderTrustedUnverified: false,
      inlineOmitted: 0,
      remoteViaServer: true,
      proxyPending: false,
      remoteLoaded: 2,
      remoteFailed: 1,
    );
    final services = await pumpApp(tester, repo);
    await _openNews(tester);
    expect(find.text('已拦截 3 个远程图片，保护你的隐私'), findsOneWidget);

    await tester.tap(find.text('显示远程图片'));
    await tester.pump();
    await tester.pump();
    // 第一步：正文先显示（图片还拦着），提示正在经服务器加载
    expect(find.text('正在经邮件服务器加载远程图片…'), findsOneWidget);
    expect(services.shownBodies.last.proxyPending, isTrue);
    expect(services.shownBodies.last.html, isNot(contains('data:image/png')));

    await tester.pumpAndSettle();
    expect(repo.calls.reversed.take(2).toList().reversed, [
      'getHtmlBody(100, allowRemote=true)',
      'getHtmlBody(100, allowRemote=true, loadProxied=true)',
    ], reason: '先取拦截着图片的正文，再经服务器代理取内嵌图片的版本');
    expect(services.shownBodies.last.proxyPending, isFalse);
    expect(services.shownBodies.last.html, contains('data:image/png'));
    expect(find.text('正在经邮件服务器加载远程图片…'), findsNothing);
    expect(find.text('有 1 个远程图片没能经邮件服务器加载出来'), findsOneWidget);
  });

  testWidgets('经服务器的账户：放行后提示卡片换成一行加载状态，正文平滑上移，不是一下跳上去', (tester) async {
    final repo = _repoWithHtml(relay: true);
    // 有图片没加载出来：状态行一直留着，不会接着收起
    repo.proxiedBodies[100] = const HtmlBody(
      html: '<p>本周新闻</p>',
      linkPrefix: _linkPrefix,
      links: [],
      remoteImages: 3,
      remoteAllowed: true,
      senderTrusted: false,
      senderTrustedUnverified: false,
      inlineOmitted: 0,
      remoteViaServer: true,
      proxyPending: false,
      remoteLoaded: 0,
      remoteFailed: 3,
    );
    await pumpApp(tester, repo);
    await _openNews(tester);
    double bodyTop() => tester.getTopLeft(find.textContaining('HTML 正文')).dy;
    final before = bodyTop();

    await tester.tap(find.text('显示远程图片'));
    final tops = <double>[];
    for (var i = 0; i < 30; i++) {
      await tester.pump(const Duration(milliseconds: 16));
      tops.add(bodyTop());
    }
    await tester.pumpAndSettle();
    final after = bodyTop();
    expect(before - after, greaterThan(40), reason: '卡片比一行状态高得多');
    expect(
      tops.where((y) => y < before - 1 && y > after + 1).length,
      greaterThan(3),
      reason: '中间要有过渡的帧',
    );
    for (var i = 1; i < tops.length; i++) {
      expect(tops[i], lessThanOrEqualTo(tops[i - 1] + 0.01), reason: '只上移，不回跳');
    }
  });

  testWidgets('始终信任该发件人：写入信任列表并显示本封，可以取消信任', (tester) async {
    final repo = _repoWithHtml();
    await pumpApp(tester, repo);
    await _openNews(tester);

    await tester.tap(find.text('始终信任该发件人'));
    await tester.pumpAndSettle();
    expect(repo.calls, contains('setSenderTrusted(news@example.com, true)'));
    expect(find.text('已信任 news@example.com，今后将自动显示其远程图片'), findsOneWidget);
    expect(find.text('已按信任列表自动显示来自 news@example.com 的远程图片'), findsOneWidget);

    await tester.tap(find.text('取消信任'));
    await tester.pumpAndSettle();
    expect(repo.calls, contains('setSenderTrusted(news@example.com, false)'));
    expect(find.text('已拦截 3 个远程图片，保护你的隐私'), findsOneWidget);
  });

  testWidgets('点正文链接：先弹确认框显示真实地址与钓鱼警告，确认后才打开', (tester) async {
    final repo = _repoWithHtml();
    final services = await pumpApp(tester, repo);
    await _openNews(tester);

    await tester.tap(find.text('链接：www.bank.com'));
    await tester.pump();
    await tester.pump();
    expect(
      repo.calls,
      contains('inspectLink(https://evil.example/login, www.bank.com)'),
    );
    expect(find.text('打开外部链接？'), findsOneWidget);
    expect(find.text('https://evil.example/login'), findsOneWidget);
    expect(find.textContaining('可能存在钓鱼风险'), findsOneWidget);
    // 弹出后 400ms 内的确认被忽略（防双击误点）
    await tester.tap(find.text('打开链接'));
    await tester.pump();
    expect(find.text('打开外部链接？'), findsOneWidget);
    await tester.pump(const Duration(milliseconds: 500));
    await tester.tap(find.text('取消'));
    await tester.pumpAndSettle();
    expect(find.text('打开外部链接？'), findsNothing);
    expect(services.openedUrls, isEmpty);

    await _tapLink(tester, 'www.bank.com');
    await tester.tap(find.text('打开链接'));
    await tester.pumpAndSettle();
    expect(services.openedUrls, ['https://evil.example/login']);
  });

  testWidgets('mailto 链接确认后打开写信页并带上收件人；不支持的协议直接提示', (tester) async {
    final repo = _repoWithHtml();
    final services = await pumpApp(tester, repo);
    await _openNews(tester);

    await _tapLink(tester, '点我');
    expect(find.text('不支持打开 javascript: 协议链接'), findsOneWidget);
    expect(find.text('打开外部链接？'), findsNothing);

    await _tapLink(tester, '写信给我们');
    expect(find.text('给这个地址写邮件？'), findsOneWidget);
    await tester.tap(find.text('写邮件'));
    await tester.pumpAndSettle();
    final to = tester.widget<TextField>(find.widgetWithText(TextField, '收件人'));
    expect(to.controller!.text, 'hr@example.com');
    expect(services.openedUrls, isEmpty);
  });

  testWidgets('附件：危险类型打开前警告，确认后写到缓存目录再用系统方式打开', (tester) async {
    final repo = _repoWithHtml();
    final services = await pumpApp(tester, repo);
    await _openNews(tester);

    expect(find.text('logo.png'), findsNothing, reason: 'cid 内嵌图片不列为附件');
    await tester.ensureVisible(find.text('报价单.docm'));
    await tester.tap(find.text('报价单.docm'));
    await tester.pumpAndSettle();
    expect(find.text('打开附件？'), findsOneWidget);
    expect(find.text('此类文件可能包含宏、脚本或可执行内容，请仅在确认发件人可信时打开。'), findsOneWidget);
    await tester.pump(const Duration(milliseconds: 500));
    await tester.tap(find.text('打开附件'));
    await tester.pumpAndSettle();
    expect(
      repo.calls,
      contains('exportAttachment(100, 1, /cache/attachments)'),
    );
    expect(services.openedFiles, ['/cache/attachments/msg-100-1/报价单.docm']);

    // 安装包：不弹确认，直接拒绝
    await tester.ensureVisible(find.text('更新.apk'));
    await tester.tap(find.text('更新.apk'));
    await tester.pumpAndSettle();
    expect(find.text('打开附件？'), findsNothing);
    expect(find.text('出于安全考虑，不允许直接打开安装包「更新.apk」'), findsOneWidget);
    expect(services.openedFiles, hasLength(1));
  });

  testWidgets('可以切换成纯文本显示', (tester) async {
    final repo = _repoWithHtml();
    await pumpApp(tester, repo);
    await _openNews(tester);

    await tester.tap(find.byTooltip('更多'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('显示纯文本'));
    await tester.pumpAndSettle();
    expect(find.text('本周新闻（纯文本）'), findsOneWidget);
    expect(find.text('HTML 正文'), findsNothing);
  });
}
