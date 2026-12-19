// 后台收信（Android WorkManager，workmanager 插件；照搬 mini-todo 手机版 lib/services/background_sync.dart 的做法）：
// 设置里「后台收信」开着时登记一个周期任务（需要联网，15 分钟 / 30 分钟 / 1 小时；何时真正执行由系统决定——省电模式、
// 待机分组、国产系统的后台限制都会推迟或不执行）。用途：App 不在前台时也能收到新邮件并发通知。
//
// 每次执行，插件在 App 进程里新建一个 FlutterEngine 跑 [backgroundSyncDispatcher]（另一个 isolate）：
//
// ```text
// 问界面（isolate_bridge.dart）
//   ├── 界面在前台 → 什么都不做（前台的同步引擎常驻：直连账户 IDLE、经服务器的账户长轮询）
//   ├── 界面在、不在前台 → 交给界面：它立即同步一轮（新邮件经它的事件流发通知），做完再结束
//   └── 界面不在（进程是被这个任务拉起的，或界面已经被划掉）→ 自己来：后台收信关了就取消任务 →
//         Rust run_background_sync：没打开内核就打开、等一轮同步（最多 60 秒）、拿到新邮件、再关闭 → 发通知
// ```
//
// 失败只记日志、任务照样算完成（下一个周期再试，不走 WorkManager 的退避重试）。

import 'dart:ui' show DartPluginRegistrant;

import 'package:flutter/foundation.dart';
import 'package:path_provider/path_provider.dart';
import 'package:workmanager/workmanager.dart';

import '../src/rust/api/app.dart' as rust_app;
import '../src/rust/frb_generated.dart';
import 'isolate_bridge.dart';
import 'new_mail_notifier.dart';
import 'notification_platform.dart';
import 'sync_settings.dart';

/// WorkManager 里的唯一任务名（同名再登记 = 更新间隔）
const String kSyncTaskUniqueName = 'mini_mail.fetch';

/// 交给 [backgroundSyncDispatcher] 的任务名
const String kSyncTaskName = 'mini_mail.fetch';

/// 后台一轮同步的时限
const Duration kBackgroundRoundTimeout = Duration(seconds: 60);

/// 后台周期收信的登记（Android 上是 WorkManager；测试里给假的）
abstract class BackgroundSyncScheduler {
  /// 开启后台周期收信，或按新的间隔更新
  Future<void> schedule(Duration frequency);

  /// 关闭后台周期收信
  Future<void> cancel();
}

/// [BackgroundSyncScheduler] 的 WorkManager 实现
class WorkmanagerBackgroundSync implements BackgroundSyncScheduler {
  WorkmanagerBackgroundSync();

  Future<void>? _ready;

  /// 登记后台入口（每次启动都要做：入口的句柄随构建变化）
  Future<void> _init() => _ready ??= Workmanager()
      .initialize(backgroundSyncDispatcher)
      .catchError((Object e) {
        _ready = null;
        throw e;
      });

  @override
  Future<void> schedule(Duration frequency) async {
    await _init();
    await Workmanager().registerPeriodicTask(
      kSyncTaskUniqueName,
      kSyncTaskName,
      frequency: frequency,
      constraints: Constraints(networkType: NetworkType.connected),
      // 已经登记过：只更新间隔，不重置计时
      existingWorkPolicy: ExistingPeriodicWorkPolicy.update,
    );
    debugPrint('[sync] 后台收信：约每 ${frequency.inMinutes} 分钟一次（由系统安排）');
  }

  @override
  Future<void> cancel() async {
    await _init();
    await Workmanager().cancelByUniqueName(kSyncTaskUniqueName);
  }
}

/// WorkManager 任务的入口（在新建的后台 isolate 里运行）
@pragma('vm:entry-point')
void backgroundSyncDispatcher() {
  Workmanager().executeTask((task, inputData) async {
    if (task == kSyncTaskName) await runBackgroundSync();
    return true;
  });
}

/// 执行一次后台收信（见文件头）
Future<void> runBackgroundSync() async {
  final watch = Stopwatch()..start();
  try {
    switch (await WorkerIsolateBridge().askMain()) {
      case BridgeReply.foreground:
        debugPrint('[sync] 后台收信：App 在前台，由前台的同步引擎负责');
        return;
      case BridgeReply.done:
        debugPrint('[sync] 后台收信：已交给 App 界面完成（${watch.elapsedMilliseconds} ms）');
        return;
      case BridgeReply.timeout:
        debugPrint('[sync] 后台收信：App 界面没有按时完成，本次结束');
        return;
      case BridgeReply.none:
        break;
    }
    await _runHeadless();
    debugPrint('[sync] 后台收信完成（${watch.elapsedMilliseconds} ms）');
  } catch (e, stack) {
    debugPrint('[sync] 后台收信出错：$e\n$stack');
  }
}

/// 界面不在：自己打开邮件内核、同步一轮、发通知
Future<void> _runHeadless() async {
  // 后台 isolate 里只注册了原生插件；path_provider、shared_preferences 等的 Dart 侧实现要显式注册
  DartPluginRegistrant.ensureInitialized();
  final settings = await PrefsSettingsStore().loadBackgroundSync();
  if (!settings.enabled) {
    debugPrint('[sync] 后台收信已关闭，取消周期任务');
    await Workmanager().cancelByUniqueName(kSyncTaskUniqueName);
    return;
  }
  await RustLib.init();
  final dir = await getApplicationSupportDirectory();
  // 同一进程里界面打开过时，Rust 侧直接复用同一个内核；没打开就由它打开、用完关闭
  final report = await rust_app.runBackgroundSync(
    dataDir: dir.path,
    timeoutSecs: kBackgroundRoundTimeout.inSeconds,
  );
  debugPrint(
    '[sync] 后台收信：${report.accountCount} 个账户，新邮件 ${report.newMail.length} 封'
    '${report.timedOut ? '（超时）' : ''}${report.openedEngine ? '，已关闭临时打开的内核' : ''}',
  );
  if (report.newMail.isEmpty) return;
  final platform = LocalNotificationsPlatform();
  await platform.initialize(null);
  await NewMailNotifier(platform).notify(report.newMail);
}
