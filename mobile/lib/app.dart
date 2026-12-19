// App 根组件：Material 3 主题（跟随系统深浅色）、中文本地化、注入 AppState 与 DeviceServices（原生能力），首页。
// 首页：还没有账户时直接是「添加账户」（首次进入），有账户后是账户列表。

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import 'data/repository.dart';
import 'platform/device_services.dart';
import 'platform/plugin_services.dart';
import 'state/app_state.dart';
import 'ui/accounts_page.dart';
import 'ui/add_account_page.dart';

const Color _seed = Color(0xFF2F6FED);

ThemeData buildTheme(Brightness brightness) => ThemeData(
  useMaterial3: true,
  colorScheme: ColorScheme.fromSeed(seedColor: _seed, brightness: brightness),
);

class MiniMailApp extends StatefulWidget {
  const MiniMailApp({
    super.key,
    required this.repository,
    this.services = const PluginDeviceServices(),
  });

  final MailRepository repository;

  /// WebView、系统浏览器、打开附件等原生能力（widget 测试换成假实现）
  final DeviceServices services;

  @override
  State<MiniMailApp> createState() => _MiniMailAppState();
}

class _MiniMailAppState extends State<MiniMailApp> {
  late final AppState _state = AppState(widget.repository)..start();

  @override
  void dispose() {
    _state.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => MultiProvider(
    providers: [
      ChangeNotifierProvider<AppState>.value(value: _state),
      Provider<DeviceServices>.value(value: widget.services),
    ],
    child: MaterialApp(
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

class _Home extends StatelessWidget {
  const _Home();

  @override
  Widget build(BuildContext context) {
    final state = context.watch<AppState>();
    if (!state.loaded) {
      return const Scaffold(body: Center(child: CircularProgressIndicator()));
    }
    if (state.accounts.isEmpty && state.loadError == null) {
      return const AddAccountPage(firstRun: true);
    }
    return const AccountsPage();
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
