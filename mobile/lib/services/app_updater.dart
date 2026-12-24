// 应用内更新：检查 GitHub 上的新版本、下载安装包、交给系统安装器。版本比较、下载与 SHA256 校验在 Rust 侧
// （mail-core `update`，与桌面端同一套），这里只管什么时候检查、当前到哪一步，以及「忽略此版本」。
//
// - 每次启动静默检查一次；App 一直没退出时，回到前台且距上次超过一天再查（上次没查成的隔一小时再试）。
//   静默检查失败不打扰用户；查到新版时账户页顶部给出提示条（忽略的版本不提示）；
// - 下载在后台线程进行，离开更新页也继续；App 被系统冻结或结束会中断，重新下载即可；
// - 安装由系统安装器完成：下载好之后每次安装都要用户在系统界面里确认。

import 'dart:async';

import 'package:flutter/foundation.dart';

import '../data/repository.dart';
import '../platform/device_services.dart';
import 'sync_settings.dart';

/// 发布页（程序内置的地址，打开前不需要二次确认）
const String kReleasesUrl =
    'https://github.com/dreamlonglll/mini-mail/releases';

enum DownloadPhase {
  /// 还没下载（或已取消）
  none,
  downloading,

  /// 正在校验 SHA256
  verifying,

  /// 校验通过，可以安装
  ready,
  failed,
}

class AppUpdater extends ChangeNotifier {
  AppUpdater({
    required this.repo,
    required this.services,
    required this.settingsStore,
    DateTime Function()? now,
  }) : _now = now ?? DateTime.now;

  static const Duration _recheckAfter = Duration(days: 1);
  static const Duration _retryAfter = Duration(hours: 1);

  final MailRepository repo;
  final DeviceServices services;
  final SettingsStore settingsStore;
  final DateTime Function() _now;

  String _version = '';
  String? _ignored;
  UpdateCheck? _check;
  String? _checkError;
  Future<void>? _checking;
  DateTime? _lastCheckAt;
  DownloadPhase _phase = DownloadPhase.none;
  int _received = 0;
  int _total = 0;
  String? _downloadError;
  String? _path;
  bool _disposed = false;

  /// 正在运行的版本号；还没读到时为空
  String get version => _version;

  bool get checking => _checking != null;

  /// 上一次检查失败的原因；之后检查成功就清掉
  String? get checkError => _checkError;

  /// 上一次成功检查的结果
  UpdateCheck? get lastCheck => _check;

  /// 查到的新版本；没有新版本时为 null
  UpdateCheck? get available {
    final check = _check;
    return check != null && check.newer ? check : null;
  }

  /// 这个版本用户选过「忽略此版本」
  bool get ignored => available != null && available!.latestVersion == _ignored;

  /// 要在账户页提示的新版本：没被忽略的，或者正在下载、已经下载好的
  UpdateCheck? get announced =>
      ignored && !busy && _phase != DownloadPhase.ready ? null : available;

  DownloadPhase get phase => _phase;

  /// 正在下载或校验
  bool get busy =>
      _phase == DownloadPhase.downloading || _phase == DownloadPhase.verifying;

  int get received => _received;
  int get total => _total;
  String? get downloadError => _downloadError;

  /// App 启动时调用一次：读版本号、清理旧安装包、静默检查
  Future<void> start() async {
    try {
      _version = await repo.appVersion();
      _ignored = await settingsStore.loadIgnoredUpdate();
      _notify();
      await repo.cleanupUpdates(await services.updatesDir());
    } catch (e) {
      debugPrint('[update] 初始化失败：$e');
    }
    if (!_disposed) await check();
  }

  /// 回到前台：距上次检查够久了再静默查一次
  void onForeground() {
    final last = _lastCheckAt;
    if (last == null || busy) return;
    final wait = _checkError == null ? _recheckAfter : _retryAfter;
    if (_now().difference(last) >= wait) check();
  }

  /// 检查更新。正在检查时等那一次的结果；正在下载时不查
  Future<void> check() {
    if (busy) return Future.value();
    final running = _checking;
    if (running != null) return running;
    final future = _runCheck().whenComplete(() {
      _checking = null;
      _notify();
    });
    _checking = future;
    _notify();
    return future;
  }

  Future<void> _runCheck() async {
    try {
      final result = await repo.checkUpdate(await services.updatesDir());
      // 又出了更新的版本：之前下载好的旧安装包不再用
      if (result.latestVersion != _check?.latestVersion && !busy) {
        _phase = DownloadPhase.none;
        _path = null;
        _downloadError = null;
      }
      _check = result;
      _checkError = null;
    } catch (e) {
      _checkError = errorText(e);
      debugPrint('[update] 检查更新失败：$_checkError');
    }
    _lastCheckAt = _now();
  }

  /// 下载并校验查到的新版本，返回是否可以安装了。已经下载过的只校验
  Future<bool> download() async {
    final target = available;
    if (target == null || busy) return false;
    if (_phase == DownloadPhase.ready) return true;
    // 已经下载过的不显示进度条，直接是「正在校验」
    _phase = target.downloaded
        ? DownloadPhase.verifying
        : DownloadPhase.downloading;
    _received = 0;
    _total = target.size ?? 0;
    _downloadError = null;
    _path = null;
    _notify();
    try {
      final updates = repo.downloadUpdate(await services.updatesDir());
      // 收到最终状态就往下走，不等取消订阅完成（所以不用 `await for`）
      final finished = Completer<void>();
      final subscription = updates.listen(
        (event) {
          _apply(event);
          _notify();
          if (!busy && !finished.isCompleted) finished.complete();
        },
        onError: (Object e) {
          _fail(errorText(e));
          if (!finished.isCompleted) finished.complete();
        },
        onDone: () {
          if (!finished.isCompleted) finished.complete();
        },
      );
      await finished.future;
      unawaited(subscription.cancel());
      if (busy) _fail('下载意外中断，请重试');
    } catch (e) {
      _fail(errorText(e));
    }
    _notify();
    return _phase == DownloadPhase.ready;
  }

  void _apply(UpdateProgress event) {
    switch (event.kind) {
      case UpdateStageKind.preparing:
        break;
      case UpdateStageKind.downloading:
        _phase = DownloadPhase.downloading;
        _received = event.received;
        _total = event.total;
      case UpdateStageKind.verifying:
        _phase = DownloadPhase.verifying;
      case UpdateStageKind.ready:
        _phase = DownloadPhase.ready;
        _path = event.path;
      case UpdateStageKind.cancelled:
        _phase = DownloadPhase.none;
      case UpdateStageKind.failed:
        _fail(event.error ?? '下载失败');
    }
  }

  void _fail(String error) {
    _phase = DownloadPhase.failed;
    _downloadError = error;
  }

  /// 取消下载；状态在 Rust 侧真正停下后才变
  Future<void> cancelDownload() => repo.cancelUpdateDownload();

  /// 把下载好的安装包交给系统安装器。打不开时转成失败状态，重试会重新校验或下载
  Future<void> install() async {
    final path = _path;
    if (_phase != DownloadPhase.ready || path == null) return;
    final error = await services.installUpdate(path);
    if (error == null) return;
    _fail(error);
    _path = null;
    _notify();
  }

  /// 忽略查到的版本：账户页不再提示它，出了更新的版本仍会提示
  Future<void> ignore() async {
    final target = available;
    if (target == null) return;
    _ignored = target.latestVersion;
    _notify();
    await settingsStore.saveIgnoredUpdate(target.latestVersion);
  }

  void _notify() {
    if (!_disposed) notifyListeners();
  }

  @override
  void dispose() {
    _disposed = true;
    super.dispose();
  }
}
