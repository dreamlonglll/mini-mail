// App 根组件：Material 3 主题（跟随系统深浅色）、中文本地化、注入 AppState、SyncCoordinator 与 DeviceServices（原生能力），首页。
// 首页：还没有账户时直接是「添加账户」（首次进入），有账户后是账户列表。
//
// 收信与通知（见 services/sync_coordinator.dart）：App 进入 / 离开前台告诉协调器（回到前台立即同步一次，在后台时
// 新邮件发系统通知）；登记主 isolate 的端口，后台收信任务在界面还在时把活交给界面（services/isolate_bridge.dart）；
// 点通知打开那封邮件，或那个账户的收件箱。
//
// 发信（见 services/outbox.dart）：写信页交来的邮件在发件箱里等撤销时间再发出，底部提示条由 ui/compose/outbox_snackbars.dart
// 经根 ScaffoldMessenger 显示（跟着当前页面）；App 退到后台时等着的立即发出。
//
// 列表里划掉的、阅读页里删除的邮件（见 services/pending_deletes.dart）等几秒撤销时间再删，App 退到后台时立即执行。
//
// 检查更新（见 services/app_updater.dart）：启动时静默查一次，有新版时账户页给出提示条。

import 'dart:async';

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import 'data/repository.dart';
import 'platform/device_services.dart';
import 'platform/plugin_services.dart';
import 'services/app_updater.dart';
import 'services/background_sync.dart';
import 'services/isolate_bridge.dart';
import 'services/new_mail_notifier.dart';
import 'services/notification_platform.dart';
import 'services/outbox.dart';
import 'services/pending_deletes.dart';
import 'services/sync_coordinator.dart';
import 'services/sync_settings.dart';
import 'state/app_state.dart';
import 'ui/accounts_page.dart';
import 'ui/add_account_page.dart';
import 'ui/compose/outbox_snackbars.dart';
import 'ui/message_list_page.dart';
import 'ui/motion.dart';
import 'ui/reader_page.dart';
import 'ui/theme.dart';
import 'ui/widgets.dart';

class MiniMailApp extends StatefulWidget {
  MiniMailApp({
    super.key,
    required this.repository,
    this.services = const PluginDeviceServices(),
    SettingsStore? settingsStore,
    this.notifications,
    this.background,
    this.attachIsolateBridge = false,
  }) : settingsStore = settingsStore ?? MemorySettingsStore();

  final MailRepository repository;

  /// WebView、系统浏览器、打开附件等原生能力（widget 测试换成假实现）
  final DeviceServices services;

  /// 后台收信开关与间隔（真机存 shared_preferences，测试用内存）
  final SettingsStore settingsStore;

  /// 系统通知；为空时不发通知（测试）
  final NotificationPlatform? notifications;

  /// 后台周期收信（WorkManager）；为空时不登记（测试）
  final BackgroundSyncScheduler? background;

  /// 登记主 isolate 的端口，接受后台收信任务转来的工作（只在真机上开）
  final bool attachIsolateBridge;

  @override
  State<MiniMailApp> createState() => _MiniMailAppState();
}

class _MiniMailAppState extends State<MiniMailApp> {
  late final AppState _state = AppState(widget.repository)..start();
  late final SyncCoordinator _sync = SyncCoordinator(
    state: _state,
    settingsStore: widget.settingsStore,
    notifications: widget.notifications,
    background: widget.background,
  );
  late final Outbox _outbox = Outbox(
    repo: widget.repository,
    settingsStore: widget.settingsStore,
  );
  late final AppUpdater _updater = AppUpdater(
    repo: widget.repository,
    services: widget.services,
    settingsStore: widget.settingsStore,
  );
  late final PendingDeletes _deletes = PendingDeletes(widget.repository);
  final _navigatorKey = GlobalKey<NavigatorState>();
  final _messengerKey = GlobalKey<ScaffoldMessengerState>();
  late final OutboxSnackBars _outboxSnackBars;
  late final AppLifecycleListener _lifecycle;
  MainIsolateBridge? _bridge;

  /// 已处理过的通知点击（同一次点击可能被报告两次）
  int? _lastTapId;
  DateTime? _lastTapAt;

  @override
  void initState() {
    super.initState();
    unawaited(_sync.start());
    unawaited(_outbox.start());
    unawaited(_updater.start());
    _outboxSnackBars = OutboxSnackBars(
      outbox: _outbox,
      messengerKey: _messengerKey,
      navigatorKey: _navigatorKey,
    );
    _lifecycle = AppLifecycleListener(
      onShow: () {
        _sync.setForeground(true);
        _updater.onForeground();
      },
      onHide: () {
        _sync.setForeground(false);
        // 离开 App 就没法再撤销了：等着的邮件立即发出
        _outbox.flush();
        _deletes.flush();
      },
    );
    if (widget.attachIsolateBridge) {
      _bridge = MainIsolateBridge(
        isForeground: () => _sync.foreground,
        onBackgroundSync: _sync.syncForBackgroundTask,
      )..attach();
    }
    unawaited(_initNotifications());
  }

  Future<void> _initNotifications() async {
    final platform = widget.notifications;
    if (platform == null) return;
    try {
      final launch = await platform.initialize(_onNotificationTap);
      if (launch != null) _onNotificationTap(launch);
    } catch (e) {
      debugPrint('[notify] 初始化通知失败：$e');
    }
  }

  void _onNotificationTap(NotificationTap tap) {
    final now = DateTime.now();
    final last = _lastTapAt;
    if (tap.id != null &&
        tap.id == _lastTapId &&
        last != null &&
        now.difference(last) < const Duration(seconds: 5)) {
      return;
    }
    _lastTapId = tap.id;
    _lastTapAt = now;
    final target = NotificationTarget.parse(tap.payload);
    if (target == null) return;
    unawaited(_openTarget(target));
  }

  Future<void> _openTarget(NotificationTarget target) async {
    // 冷启动时首页可能还没建好：等账户读出来再跳
    while (!_state.loaded || _navigatorKey.currentState == null) {
      await Future<void>.delayed(const Duration(milliseconds: 100));
      if (!mounted) return;
    }
    final navigator = _navigatorKey.currentState!;
    final messageId = target.messageId;
    if (messageId != null) {
      unawaited(
        navigator.push(
          MaterialPageRoute<void>(
            builder: (_) => ReaderPage(messageId: messageId),
          ),
        ),
      );
      return;
    }
    final accountId = target.accountId!;
    final folderId = target.folderId!;
    var title = '收件箱';
    try {
      final folders = await _state.repo.listFolders(accountId);
      for (final f in folders) {
        if (f.id == folderId) title = f.name;
      }
    } catch (_) {
      // 读不到文件夹名就用默认标题
    }
    if (!mounted) return;
    unawaited(
      navigator.push(
        MaterialPageRoute<void>(
          builder: (_) => MessageListPage(
            accountId: accountId,
            folderId: folderId,
            title: title,
          ),
        ),
      ),
    );
  }

  @override
  void dispose() {
    _bridge?.detach();
    _lifecycle.dispose();
    _outboxSnackBars.dispose();
    _outbox.dispose();
    _deletes.dispose();
    _updater.dispose();
    _sync.dispose();
    _state.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => MultiProvider(
    providers: [
      ChangeNotifierProvider<AppState>.value(value: _state),
      ChangeNotifierProvider<SyncCoordinator>.value(value: _sync),
      ChangeNotifierProvider<Outbox>.value(value: _outbox),
      ChangeNotifierProvider<PendingDeletes>.value(value: _deletes),
      ChangeNotifierProvider<AppUpdater>.value(value: _updater),
      Provider<DeviceServices>.value(value: widget.services),
    ],
    child: MaterialApp(
      navigatorKey: _navigatorKey,
      scaffoldMessengerKey: _messengerKey,
      title: 'Mini Mail',
      debugShowCheckedModeBanner: false,
      theme: buildTheme(Brightness.light),
      darkTheme: buildTheme(Brightness.dark),
      themeMode: ThemeMode.system,
      locale: const Locale('zh', 'CN'),
      supportedLocales: const [Locale('zh', 'CN'), Locale('en', 'US')],
      localizationsDelegates: GlobalMaterialLocalizations.delegates,
      home: const _Home(),
    ),
  );
}

/// 首页在「启动中」「首次添加账户」「账户列表」之间切换时淡入，不是一下子换掉整页。
/// 淡入的是整页，后面要垫一层不透明的底色：否则开头几帧透出的是窗口下面的黑色背景，冷启动时会闪一下黑
class _Home extends StatelessWidget {
  const _Home();

  @override
  Widget build(BuildContext context) {
    final state = context.watch<AppState>();
    final Widget page;
    if (!state.loaded) {
      page = const Scaffold(
        key: ValueKey('home-loading'),
        body: DelayedSpinner(),
      );
    } else if (state.accounts.isEmpty && state.loadError == null) {
      page = const AddAccountPage(
        key: ValueKey('home-first-run'),
        firstRun: true,
      );
    } else {
      page = const AccountsPage(key: ValueKey('home-accounts'));
    }
    return ColoredBox(
      color: Theme.of(context).colorScheme.surface,
      child: FadeSwitch(child: page),
    );
  }
}

/// 打开数据目录失败时的错误页
class StartupErrorApp extends StatelessWidget {
  const StartupErrorApp({super.key, required this.message});

  final String message;

  @override
  Widget build(BuildContext context) => MaterialApp(
    title: 'Mini Mail',
    debugShowCheckedModeBanner: false,
    theme: buildTheme(Brightness.light),
    darkTheme: buildTheme(Brightness.dark),
    locale: const Locale('zh', 'CN'),
    supportedLocales: const [Locale('zh', 'CN'), Locale('en', 'US')],
    localizationsDelegates: GlobalMaterialLocalizations.delegates,
    home: Scaffold(
      appBar: AppBar(title: const Text('Mini Mail')),
      body: Padding(
        padding: const EdgeInsets.all(24),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            const Text('启动失败', style: TextStyle(fontSize: 20)),
            const SizedBox(height: 12),
            SelectableText(message),
          ],
        ),
      ),
    ),
  );
}
