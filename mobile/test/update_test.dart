// 检查更新：启动时静默检查与提示条、忽略版本、更新页的下载 / 取消 / 失败重试 / 安装，以及隔多久自动再查。
// 全部用假仓库与假原生能力，不联网、不装东西。

import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:mini_mail/data/repository.dart';
import 'package:mini_mail/services/app_updater.dart';
import 'package:mini_mail/services/sync_settings.dart';

import 'support/fake_repository.dart';
import 'support/fake_services.dart';
import 'support/harness.dart';

const int _mb = 1024 * 1024;

FakeRepository _repo({UpdateCheck? update}) {
  final repo = FakeRepository(accounts: [makeAccount(1, 'lilei@qq.com')]);
  if (update != null) repo.update = update;
  return repo;
}

/// 有进度条（不确定进度时一直在动）的页面不能 pumpAndSettle：固定推进一小段时间
Future<void> _settle(WidgetTester tester) async {
  await tester.pump();
  await tester.pump(const Duration(milliseconds: 400));
}

Future<void> _openUpdatePage(WidgetTester tester) async {
  await tester.tap(find.byTooltip('设置'));
  await tester.pumpAndSettle();
  await tester.scrollUntilVisible(find.text('检查更新'), 200);
  await tester.tap(find.text('检查更新'));
  await _settle(tester);
}

void main() {
  testWidgets('已是最新版：账户页没有提示，设置里显示当前版本，更新页打开时再查一次', (tester) async {
    final repo = _repo();
    await pumpApp(tester, repo);
    expect(repo.updateCalls, ['cleanup(/cache/updates)', 'check']);
    expect(find.textContaining('发现新版本'), findsNothing);

    await tester.tap(find.byTooltip('设置'));
    await tester.pumpAndSettle();
    await tester.scrollUntilVisible(find.text('检查更新'), 200);
    expect(find.text('当前版本 0.5.2'), findsOneWidget);
    await tester.tap(find.text('检查更新'));
    await tester.pumpAndSettle();
    expect(find.text('已是最新版本'), findsOneWidget);
    expect(repo.updateCalls.where((c) => c == 'check'), hasLength(2));
  });

  testWidgets('检查失败：启动时不打扰，更新页显示原因并可以重试', (tester) async {
    final repo = _repo()..updateError = '检查更新失败，请检查网络或代理后稍后重试';
    await pumpApp(tester, repo);
    expect(find.textContaining('检查更新失败'), findsNothing);

    await _openUpdatePage(tester);
    await tester.pumpAndSettle();
    expect(find.text('检查更新失败，请检查网络或代理后稍后重试'), findsOneWidget);

    repo
      ..updateError = null
      ..update = makeUpdate('0.6.0');
    await tester.tap(find.text('重试'));
    await tester.pumpAndSettle();
    expect(find.text('发现新版本 0.6.0'), findsOneWidget);
    expect(find.text('修复崩溃'), findsOneWidget);
    expect(find.text('下载更新（24.0 MB）'), findsOneWidget);
  });

  testWidgets('下载：显示进度，完成后停在更新页就直接打开系统安装界面，装完前可以再点安装', (tester) async {
    final repo = _repo(update: makeUpdate('0.6.0'));
    final services = await pumpApp(tester, repo);
    expect(find.text('发现新版本 0.6.0'), findsOneWidget);
    await tester.tap(find.text('查看'));
    await tester.pumpAndSettle();
    expect(
      repo.updateCalls.where((c) => c == 'check'),
      hasLength(1),
      reason: '已经知道有新版，不用再查',
    );

    await tester.tap(find.text('下载更新（24.0 MB）'));
    await _settle(tester);
    expect(repo.updateCalls.last, 'download(/cache/updates)');
    repo.updateDownload!.add(
      makeProgress(
        UpdateStageKind.downloading,
        received: 12 * _mb,
        total: 24 * _mb,
      ),
    );
    await _settle(tester);
    expect(find.text('正在下载 50%（12.0 MB / 24.0 MB）'), findsOneWidget);
    expect(find.text('忽略此版本'), findsNothing);

    repo.updateDownload!.add(makeProgress(UpdateStageKind.verifying));
    await _settle(tester);
    expect(find.text('正在校验安装包…'), findsOneWidget);

    repo.updateDownload!.add(
      makeProgress(UpdateStageKind.ready, path: '/cache/updates/a.apk'),
    );
    await tester.pumpAndSettle();
    expect(services.installedUpdates, ['/cache/updates/a.apk']);

    // 用户在系统界面里取消了：回来还能再装
    await tester.tap(find.text('安装'));
    await tester.pumpAndSettle();
    expect(services.installedUpdates, hasLength(2));
  });

  testWidgets('下载途中离开更新页：下载好后不弹安装界面，账户页提示去安装', (tester) async {
    final repo = _repo(update: makeUpdate('0.6.0'));
    final services = await pumpApp(tester, repo);
    await tester.tap(find.text('查看'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('下载更新（24.0 MB）'));
    await _settle(tester);
    await tester.binding.handlePopRoute();
    await _settle(tester);

    repo.updateDownload!.add(
      makeProgress(UpdateStageKind.ready, path: '/cache/updates/a.apk'),
    );
    await tester.pumpAndSettle();
    expect(services.installedUpdates, isEmpty);
    expect(find.text('新版本 0.6.0 已下载好'), findsOneWidget);
    await tester.tap(find.text('去安装'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('安装'));
    await tester.pumpAndSettle();
    expect(services.installedUpdates, ['/cache/updates/a.apk']);
  });

  testWidgets('取消下载回到原样；下载失败显示原因，可以重试', (tester) async {
    final repo = _repo(update: makeUpdate('0.6.0'));
    await pumpApp(tester, repo);
    await tester.tap(find.text('查看'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('下载更新（24.0 MB）'));
    await _settle(tester);
    await tester.tap(find.text('取消下载'));
    await tester.pumpAndSettle();
    expect(repo.updateCalls.last, 'cancel');
    expect(find.text('下载更新（24.0 MB）'), findsOneWidget);
    expect(find.textContaining('正在下载'), findsNothing);

    await tester.tap(find.text('下载更新（24.0 MB）'));
    await _settle(tester);
    repo.updateDownload!.add(
      makeProgress(UpdateStageKind.failed, error: '安装包 SHA256 完整性校验未通过，已丢弃文件'),
    );
    await tester.pumpAndSettle();
    expect(find.text('安装包 SHA256 完整性校验未通过，已丢弃文件'), findsOneWidget);
    await tester.tap(find.text('重试'));
    await _settle(tester);
    expect(
      repo.updateCalls.where((c) => c.startsWith('download')),
      hasLength(3),
    );
    // 流意外结束（没有结果）也算失败，不会一直转
    await repo.updateDownload!.close();
    await tester.pumpAndSettle();
    expect(find.text('下载意外中断，请重试'), findsOneWidget);
  });

  testWidgets('打不开安装程序：显示原因，可以重试', (tester) async {
    final repo = _repo(update: makeUpdate('0.6.0', downloaded: true));
    final services = FakeDeviceServices()
      ..installError = '打不开安装程序：安装包不存在，请重新下载';
    await pumpApp(tester, repo, services: services);
    await tester.tap(find.text('查看'));
    await tester.pumpAndSettle();
    // 以前下载过：直接是「安装更新」，先校验再安装
    await tester.tap(find.text('安装更新'));
    await _settle(tester);
    expect(find.text('正在校验安装包…'), findsOneWidget);
    repo.updateDownload!.add(
      makeProgress(UpdateStageKind.ready, path: '/cache/updates/a.apk'),
    );
    await tester.pumpAndSettle();
    expect(find.text('打不开安装程序：安装包不存在，请重新下载'), findsOneWidget);
    expect(find.text('重试'), findsOneWidget);
  });

  testWidgets('忽略此版本：提示条收起并记住，更新页仍能看到；出了更新的版本照常提示', (tester) async {
    final store = MemorySettingsStore();
    final repo = _repo(update: makeUpdate('0.6.0'));
    await pumpApp(tester, repo, settingsStore: store);
    await tester.tap(find.text('忽略'));
    await tester.pumpAndSettle();
    expect(find.text('发现新版本 0.6.0'), findsNothing);
    expect(store.ignoredUpdate, '0.6.0');

    await _openUpdatePage(tester);
    await tester.pumpAndSettle();
    expect(find.text('发现新版本 0.6.0'), findsOneWidget);
    expect(find.text('忽略此版本'), findsNothing, reason: '已经忽略了');

    // 重新启动：0.6.0 不提示，0.6.1 提示
    await tester.pumpWidget(const SizedBox());
    await pumpApp(
      tester,
      _repo(update: makeUpdate('0.6.0')),
      settingsStore: store,
    );
    expect(find.text('发现新版本 0.6.0'), findsNothing);
    await tester.pumpWidget(const SizedBox());
    await pumpApp(
      tester,
      _repo(update: makeUpdate('0.6.1')),
      settingsStore: store,
    );
    expect(find.text('发现新版本 0.6.1'), findsOneWidget);
  });

  testWidgets('新版本没有适合这台手机的安装包：引导去发布页', (tester) async {
    final repo = _repo(update: makeUpdate('0.6.0', size: null));
    final services = await pumpApp(tester, repo);
    await tester.tap(find.text('查看'));
    await tester.pumpAndSettle();
    expect(find.textContaining('没有适合这台手机的安装包'), findsOneWidget);
    await tester.tap(find.text('打开发布页'));
    await tester.pumpAndSettle();
    expect(services.openedUrls, [kReleasesUrl]);
  });

  test('回到前台：查成功的隔一天再查，没查成的隔一小时再查', () async {
    final repo = _repo();
    var now = DateTime(2026, 12, 24, 8);
    final updater = AppUpdater(
      repo: repo,
      services: FakeDeviceServices(),
      settingsStore: MemorySettingsStore(),
      now: () => now,
    );
    int checks() => repo.updateCalls.where((c) => c == 'check').length;
    await updater.start();
    expect(checks(), 1);

    now = now.add(const Duration(hours: 23));
    updater.onForeground();
    await updater.check();
    expect(checks(), 2, reason: '只有手动那一次');

    repo.updateError = '网络不通';
    now = now.add(const Duration(hours: 24));
    updater.onForeground();
    await pumpEventQueue();
    expect(checks(), 3);
    now = now.add(const Duration(minutes: 30));
    updater.onForeground();
    await pumpEventQueue();
    expect(checks(), 3, reason: '刚失败过，先不查');
    now = now.add(const Duration(minutes: 31));
    updater.onForeground();
    await pumpEventQueue();
    expect(checks(), 4);
    updater.dispose();
  });
}
