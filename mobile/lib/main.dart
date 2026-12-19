// 启动：Rust 初始化 → 数据目录（getApplicationSupportDirectory，App 私有目录）→ 打开邮件内核（本地库、凭据、
// 同步引擎）→ 界面；打开失败显示错误页。冒烟入口见 main_smoke.dart。

import 'package:material_ui/material_ui.dart';
import 'package:path_provider/path_provider.dart';

import 'app.dart';
import 'data/repository.dart';
import 'data/rust_repository.dart';
import 'src/rust/api/app.dart' as rust_app;
import 'src/rust/frb_generated.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  try {
    await RustLib.init();
    final dir = await getApplicationSupportDirectory();
    await rust_app.init(dataDir: dir.path);
  } catch (e) {
    runApp(StartupErrorApp(message: errorText(e)));
    return;
  }
  runApp(MiniMailApp(repository: RustMailRepository()));
}
