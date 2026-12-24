// 经邮件服务器的账户：配对（粘贴链接、从剪贴板读取、失败提示）、勾选服务器上的账户添加、服务器管理（重命名、
// 从此服务器添加账户、移除前二次确认）、账户列表按来源分组、要重新配对时的提示条与发信失败的入口。
// 全部用假仓库，不需要 Rust 动态库。

import 'package:flutter/rendering.dart' show RenderParagraph;
import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:mini_mail/data/repository.dart';

import 'support/fake_repository.dart';
import 'support/fake_services.dart';
import 'support/harness.dart';

const _link =
    'minimail://pair?url=https://mail.home.example:8443&code=ABCD-1234';

TextEditingController _field(WidgetTester tester, String label) =>
    tester.widget<TextField>(find.widgetWithText(TextField, label)).controller!;

Future<void> _tapVisible(WidgetTester tester, Finder finder) async {
  await tester.ensureVisible(finder);
  await tester.pumpAndSettle();
  await tester.tap(finder);
  await tester.pumpAndSettle();
}

/// 一个直连账户 + 「家里的服务器」上的一个账户（可指定同步状态）
FakeRepository _repoWithServer({AccountStatus? relayStatus}) => FakeRepository(
  accounts: [
    makeAccount(1, 'lilei@qq.com'),
    makeAccount(2, 'me@gmail.com', serverId: 1, status: relayStatus),
  ],
  servers: [
    makeServer(1, '家里的服务器', baseUrl: 'https://home.example', tlsPin: _homePin),
  ],
);

/// 「家里的服务器」用自签名证书，配对时记下的指纹
final _homePin = 'sha256:${'ab' * 32}';

void main() {
  testWidgets('首次进入：从剪贴板读取配对链接，配对失败显示原因，成功后勾选服务器上的账户添加', (tester) async {
    final repo = FakeRepository();
    final services = FakeDeviceServices()..clipboard = '  $_link\n';
    await pumpApp(tester, repo, services: services);

    await tester.tap(find.text('邮件服务器'));
    await tester.pumpAndSettle();
    expect(
      find.text('本机在服务器上的设备名，以生成配对码时 --name 指定的为准；留空时登记为「Test Phone」。'),
      findsOneWidget,
    );

    await _tapVisible(tester, find.text('从剪贴板读取'));
    expect(_field(tester, '配对链接').text, _link);

    // 第一次：配对码无效
    repo.pairFailure = const PairFailure(
      kind: PairFailureKind.invalidCode,
      title: '配对码无效',
      message: '配对码无效或已过期',
      hint: '配对码只能用一次，10 分钟内有效。请在服务器上重新执行 mail-server pair 生成新的配对码。',
    );
    await _tapVisible(tester, find.text('开始配对'));
    expect(find.text('配对码无效'), findsOneWidget);
    expect(find.textContaining('重新执行 mail-server pair'), findsOneWidget);

    // 第二次：成功，列出服务器上的账户；同一邮箱已有直连账户的那一行锁定
    repo.pairFailure = null;
    repo.nextRemoteAccounts = [
      makeRemote(1, 'me@gmail.com'),
      makeRemote(
        2,
        'boss@qq.com',
        state: RemoteAccountStateKind.directExists,
        note: '本机已有同一邮箱的直连账户，同一邮箱只能有一个来源',
      ),
    ];
    await _tapVisible(tester, find.text('开始配对'));
    final (input, deviceName) = repo.pairRequests.last;
    expect(input.link, _link);
    expect(deviceName, 'Test Phone');
    expect(find.text('已配对邮件服务器「mail.home.example」'), findsOneWidget);
    expect(find.text('勾选要经这台服务器收发的账户：'), findsOneWidget);
    expect(find.textContaining('本机已有同一邮箱的直连账户，同一邮箱只能有一个来源'), findsOneWidget);
    final locked = tester.widget<CheckboxListTile>(
      find.widgetWithText(CheckboxListTile, 'boss@qq.com'),
    );
    expect(locked.onChanged, isNull, reason: '不能添加的行锁定');
    expect(locked.value, isFalse);
    final addable = tester.widget<CheckboxListTile>(
      find.widgetWithText(CheckboxListTile, 'me@gmail.com'),
    );
    expect(addable.value, isTrue, reason: '默认勾上可以添加的账户');

    await _tapVisible(tester, find.text('添加所选账户'));
    expect(repo.calls, contains('addRemoteAccounts(1, [1])'));
    // 有账户了：首页切到账户列表，账户归在服务器名下
    expect(find.text('添加账户'), findsOneWidget, reason: '账户列表的添加按钮');
    expect(find.text('mail.home.example'), findsOneWidget);
    expect(find.text('me'), findsOneWidget);
  });

  testWidgets('分别填写服务器地址、配对码与证书指纹', (tester) async {
    final repo = FakeRepository(accounts: [makeAccount(1, 'lilei@qq.com')]);
    await pumpApp(tester, repo);
    await tester.tap(find.text('添加账户'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('邮件服务器'));
    await tester.pumpAndSettle();

    await _tapVisible(tester, find.text('分别填写服务器地址和配对码'));
    await tester.enterText(
      find.widgetWithText(TextField, '服务器地址'),
      'https://office.example',
    );
    await tester.enterText(find.widgetWithText(TextField, '配对码'), 'XYZ');
    await tester.enterText(
      find.widgetWithText(TextField, '证书指纹（可选）'),
      'sha256:ab',
    );
    await _tapVisible(tester, find.text('开始配对'));

    final (input, _) = repo.pairRequests.single;
    expect(input.link, isNull);
    expect(
      (input.baseUrl, input.code, input.pin),
      ('https://office.example', 'XYZ', 'sha256:ab'),
    );
    expect(find.text('已配对邮件服务器「office.example」'), findsOneWidget);
    expect(find.text('服务器上还没有这台设备可以使用的账户'), findsOneWidget);
  });

  testWidgets('账户列表按来源分组；经服务器的账户授权失效时提示重新配对', (tester) async {
    final repo = _repoWithServer(
      relayStatus: const AccountStatus(
        kind: SyncStateKind.authFailed,
        detail: '邮件服务器「家里的服务器」的设备令牌已失效（可能已被吊销），请重新配对。',
      ),
    );
    repo.accounts.add(makeAccount(3, 'work@outlook.com', serverId: 2));
    repo.servers.add(makeServer(2, '办公室服务器'));
    await pumpApp(tester, repo);

    // 分组：直连在前，再按服务器列表的顺序
    final direct = tester.getTopLeft(find.text('直连账户')).dy;
    final home = tester.getTopLeft(find.text('家里的服务器')).dy;
    final office = tester.getTopLeft(find.text('办公室服务器')).dy;
    expect(direct < tester.getTopLeft(find.text('lilei')).dy, isTrue);
    expect(tester.getTopLeft(find.text('lilei')).dy < home, isTrue);
    expect(home < tester.getTopLeft(find.text('me')).dy, isTrue);
    expect(tester.getTopLeft(find.text('me')).dy < office, isTrue);
    expect(office < tester.getTopLeft(find.text('work')).dy, isTrue);

    expect(find.text('邮件服务器「家里的服务器」需要重新配对'), findsOneWidget);
    // 内核的文案已写明是哪台服务器、怎么处理，原样显示，不再加「需要重新配对：」前缀
    expect(find.text('邮件服务器「家里的服务器」的设备令牌已失效（可能已被吊销），请重新配对。'), findsOneWidget);

    await tester.tap(find.widgetWithText(TextButton, '重新配对'));
    await tester.pumpAndSettle();
    expect(find.text('重新配对邮件服务器'), findsOneWidget);
    expect(find.textContaining('「家里的服务器」名下的账户和本机已下载的邮件都会保留'), findsOneWidget);

    // 重新配对默认就是「分别填写」：预填的地址和指纹直接可见，只要填新配对码
    expect(find.text('改为粘贴配对链接'), findsOneWidget);
    expect(find.text('分别填写服务器地址和配对码'), findsNothing);
    expect(_field(tester, '服务器地址').text, 'https://home.example');
    // 预填已记下的证书指纹：自签名证书的服务器只填新配对码就能重新配对
    expect(_field(tester, '证书指纹（可选）').text, _homePin);
    await tester.enterText(find.widgetWithText(TextField, '配对码'), 'NEW-CODE');
    await _tapVisible(tester, find.text('重新配对'));

    expect(repo.calls, contains('repairServer(1)'));
    expect(repo.pairRequests.single.$1.code, 'NEW-CODE');
    expect(repo.pairRequests.single.$1.pin, _homePin);
    expect(find.text('已重新配对邮件服务器「家里的服务器」'), findsOneWidget);
    expect(find.text('重新配对邮件服务器'), findsNothing, reason: '成功后回到账户列表');
    expect(find.text('邮件服务器「家里的服务器」需要重新配对'), findsNothing);
  });

  testWidgets('经服务器的账户连不上服务器：显示写明服务器的文案，直连账户的错误文案不变', (tester) async {
    const relayError = '连不上邮件服务器「家里的服务器」：服务器可能已停止，或网络不通。稍后会自动重试。';
    final repo = _repoWithServer(
      relayStatus: const AccountStatus(
        kind: SyncStateKind.error,
        detail: relayError,
      ),
    );
    repo.accounts[0] = makeAccount(
      1,
      'lilei@qq.com',
      status: const AccountStatus(
        kind: SyncStateKind.error,
        detail: '无法连接 imap.qq.com:993',
      ),
    );
    await pumpApp(tester, repo);

    expect(find.text(relayError), findsOneWidget);
    expect(find.textContaining('连接出错：连不上'), findsNothing);
    expect(find.text('连接出错：无法连接 imap.qq.com:993'), findsOneWidget);
    // 连不上不是令牌问题，不提示重新配对
    expect(find.text('邮件服务器「家里的服务器」需要重新配对'), findsNothing);
  });

  testWidgets('服务器连不上：名下几个账户原因相同时只在组里写一次；恢复后收起', (tester) async {
    const relayError = '连不上邮件服务器「家里的服务器」：服务器可能已停止，或网络不通。稍后会自动重试。';
    const failed = AccountStatus(kind: SyncStateKind.error, detail: relayError);
    final repo = _repoWithServer(relayStatus: failed);
    repo.accounts.add(
      makeAccount(3, 'work@outlook.com', serverId: 1, status: failed),
    );
    await pumpApp(tester, repo);
    expect(find.text(relayError), findsOneWidget);
    expect(find.text('连不上服务器'), findsNWidgets(2));

    // 只有一个恢复：原因不再相同，写回还没连上的那个账户下面
    repo.emit(
      makeEvent(
        MailEventKind.accountState,
        accountId: 3,
        status: const AccountStatus(kind: SyncStateKind.listening),
      ),
    );
    await tester.pumpAndSettle();
    expect(find.text('连不上服务器'), findsNothing);
    expect(find.text(relayError), findsOneWidget);
    expect(find.text('实时接收中'), findsOneWidget);
    await tester.pump(const Duration(seconds: 1));
  });

  testWidgets('手机宽度下，账户的错误文案折行显示完整，不截成一行', (tester) async {
    tester.view.physicalSize = const Size(360, 800);
    tester.view.devicePixelRatio = 1.0;
    addTearDown(tester.view.reset);
    const relayError = '连不上邮件服务器「家里的服务器」：服务器可能已停止，或网络不通。稍后会自动重试。';
    await pumpApp(
      tester,
      _repoWithServer(
        relayStatus: const AccountStatus(
          kind: SyncStateKind.error,
          detail: relayError,
        ),
      ),
    );

    final failed = find.text(relayError);
    expect(
      tester.renderObject<RenderParagraph>(failed).didExceedMaxLines,
      isFalse,
      reason: '「稍后会自动重试」也要看得到',
    );
    // 正常状态只占一行
    expect(tester.widget<Text>(find.text('空闲')).maxLines, 1);
  });

  testWidgets('经服务器的账户：账户信息里的收发信服务器只读', (tester) async {
    await pumpApp(tester, _repoWithServer());
    await tester.tap(find.byTooltip('更多').last);
    await tester.pumpAndSettle();
    await tester.tap(find.text('账户信息'));
    await tester.pumpAndSettle();
    expect(find.text('收发方式：经邮件服务器「家里的服务器」'), findsOneWidget);
    expect(find.text('收信（IMAP）：imap.gmail.com'), findsOneWidget);
    expect(find.textContaining('不能在本机修改'), findsOneWidget);
    expect(find.byType(TextField), findsNothing);
  });

  testWidgets('设置 → 邮件服务器：重命名、从此服务器添加账户、移除前二次确认', (tester) async {
    final repo = _repoWithServer();
    repo.remoteAccounts[1] = [
      makeRemote(
        1,
        'me@gmail.com',
        state: RemoteAccountStateKind.added,
        note: '已添加到本机',
        localAccountId: 2,
      ),
      makeRemote(2, 'new@gmail.com'),
    ];
    await pumpApp(tester, repo);

    await tester.tap(find.byTooltip('设置'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('邮件服务器'));
    await tester.pumpAndSettle();
    expect(find.textContaining('https://home.example'), findsOneWidget);
    expect(find.textContaining('1 个账户'), findsOneWidget);
    await tester.tap(find.text('家里的服务器'));
    await tester.pumpAndSettle();

    // 重命名
    await tester.tap(find.byTooltip('重命名'));
    await tester.pumpAndSettle();
    await tester.enterText(find.widgetWithText(TextField, '服务器名称'), '书房服务器');
    await tester.tap(find.text('保存'));
    await tester.pumpAndSettle();
    expect(repo.calls, contains('renameServer(1, 书房服务器)'));
    expect(find.widgetWithText(AppBar, '书房服务器'), findsOneWidget);

    // 从此服务器添加账户：已添加的那一行勾着但锁定
    await _tapVisible(tester, find.text('从此服务器添加账户'));
    final added = tester.widget<CheckboxListTile>(
      find.widgetWithText(CheckboxListTile, 'me@gmail.com'),
    );
    expect((added.value, added.onChanged), (true, null));
    expect(find.textContaining('已添加到本机'), findsOneWidget);
    await _tapVisible(tester, find.text('添加所选账户'));
    expect(repo.calls, contains('addRemoteAccounts(1, [2])'));
    expect(find.text('已添加经服务器收发的账户：new@gmail.com'), findsOneWidget);
    expect(find.text('经这台服务器收发的账户（2）'), findsOneWidget);

    // 等上一条提示消失（SnackBar 排队显示）
    await tester.pump(const Duration(seconds: 5));
    await tester.pumpAndSettle();

    // 移除：先取消，再确认
    await _tapVisible(tester, find.text('移除服务器…'));
    expect(find.text('移除「书房服务器」？'), findsOneWidget);
    expect(find.textContaining('会删除名下 2 个账户在本机的文件夹、邮件'), findsOneWidget);
    await tester.tap(find.text('取消'));
    await tester.pumpAndSettle();
    expect(repo.calls, isNot(contains('removeServer(1)')));

    await _tapVisible(tester, find.text('移除服务器…'));
    await tester.tap(find.text('确认移除'));
    await tester.pumpAndSettle();
    expect(repo.calls, contains('removeServer(1)'));
    expect(find.text('已移除邮件服务器「书房服务器」'), findsOneWidget);
    expect(find.text('还没有配对的邮件服务器。'), findsOneWidget);
    expect(repo.accounts.map((a) => a.email), ['lilei@qq.com']);
  });

  testWidgets('写信：经服务器发信要重新配对时，错误下方给出入口', (tester) async {
    final repo = _repoWithServer();
    repo.prepareFailure = const SendFailure(
      '服务器令牌已失效，请重新配对',
      repairServerId: 1,
    );
    await pumpApp(tester, repo);
    await tester.tap(find.byTooltip('写邮件'));
    await tester.pumpAndSettle();
    await tester.enterText(find.widgetWithText(TextField, '收件人'), 'a@b.com');
    await tester.enterText(find.widgetWithText(TextField, '主题'), '周报');
    await tester.tap(find.byTooltip('发送'));
    await tester.pumpAndSettle();

    expect(find.text('服务器令牌已失效，请重新配对'), findsOneWidget);
    await _tapVisible(tester, find.text('重新配对'));
    expect(find.text('重新配对邮件服务器'), findsOneWidget);
  });
}
