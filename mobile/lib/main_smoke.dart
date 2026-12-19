// 冒烟入口（只供打通验证，不是正式界面）：
//   flutter run -d 127.0.0.1:16416 -t lib/main_smoke.dart
// 依次：RustLib.init → 数据目录 → init（打开本地库、凭据、启动同步引擎）→ 账户列表 → 预设匹配 → 事件流订阅
// → TLS 握手（验证 Android 上的 rustls + 内置根证书 + INTERNET 权限，只读服务器问候语，不登录）。
// 数据目录用 App 私有目录下的 `smoke/`，不碰正式数据；每一步结果显示在屏幕上，同时 debugPrint 一行 `SMOKE ...`
// （logcat 里 tag 是 flutter）；Rust 的日志 tag 是 mini-mail。

import 'dart:async';

import 'package:material_ui/material_ui.dart';
import 'package:path_provider/path_provider.dart';

import 'src/rust/api/accounts.dart';
import 'src/rust/api/app.dart';
import 'src/rust/api/diagnostics.dart';
import 'src/rust/api/models.dart';
import 'src/rust/frb_generated.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  await RustLib.init();
  runApp(const SmokeApp());
}

class SmokeApp extends StatelessWidget {
  const SmokeApp({super.key});

  @override
  Widget build(BuildContext context) =>
      const MaterialApp(title: 'Mini Mail 冒烟', home: SmokePage());
}

class SmokePage extends StatefulWidget {
  const SmokePage({super.key});

  @override
  State<SmokePage> createState() => _SmokePageState();
}

class _SmokePageState extends State<SmokePage> {
  final List<String> _lines = [];
  bool _done = false;
  StreamSubscription<MailEvent>? _events;

  @override
  void initState() {
    super.initState();
    _run();
  }

  @override
  void dispose() {
    _events?.cancel();
    super.dispose();
  }

  void _log(String line) {
    debugPrint('SMOKE $line');
    if (mounted) setState(() => _lines.add(line));
  }

  Future<bool> _step(String name, Future<String> Function() body) async {
    final watch = Stopwatch()..start();
    try {
      final result = await body();
      _log('OK   $name（${watch.elapsedMilliseconds}ms）：$result');
      return true;
    } catch (e) {
      _log('FAIL $name（${watch.elapsedMilliseconds}ms）：$e');
      return false;
    }
  }

  Future<void> _run() async {
    String? dataDir;
    await _step('数据目录', () async {
      dataDir = '${(await getApplicationSupportDirectory()).path}/smoke';
      return dataDir!;
    });
    if (dataDir == null) return _finish();
    final opened = await _step('init', () async {
      final info = await init(dataDir: dataDir!);
      return '${info.dataDir}，账户 ${info.accountCount} 个';
    });
    if (!opened) return _finish();
    await _step('mailEvents', () async {
      _events = mailEvents().listen(
        (e) => _log('事件 ${e.kind.name} account=${e.accountId}'),
      );
      return '已订阅';
    });
    await _step('listAccounts', () async {
      final accounts = await listAccounts();
      return '${accounts.length} 个';
    });
    await _step('detectProvider', () async {
      final p = await detectProvider(email: 'someone@qq.com');
      return p == null ? '没有匹配' : '${p.name}：${p.imapHost} / ${p.smtpHost}';
    });
    await _step(
      'TLS imap.qq.com:993',
      () => checkTls(host: 'imap.qq.com', port: 993),
    );
    await _step(
      'TLS smtp.163.com:465',
      () => checkTls(host: 'smtp.163.com', port: 465),
    );
    _finish();
  }

  void _finish() {
    _log('DONE');
    if (mounted) setState(() => _done = true);
  }

  @override
  Widget build(BuildContext context) => Scaffold(
    appBar: AppBar(title: Text(_done ? '冒烟：完成' : '冒烟：运行中…')),
    body: ListView(
      padding: const EdgeInsets.all(16),
      children: [
        for (final line in _lines)
          Padding(
            padding: const EdgeInsets.only(bottom: 12),
            child: SelectableText(line),
          ),
      ],
    ),
  );
}
