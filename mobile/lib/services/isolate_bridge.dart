// App 进程里两个 Dart isolate 的协调（照搬 mini-todo 手机版 lib/services/isolate_bridge.dart）：界面（main.dart 起的
// 主 isolate）与 WorkManager 的后台收信任务（插件为每次任务新建一个 FlutterEngine = 同一个进程里的另一个 isolate）。
// 两边共用 Rust 侧同一个邮件内核（进程级单例，见 mobile/rust/src/state.rs），不会有两个同步引擎；但事件流只能有一个订阅方
// （界面），新邮件通知也只该由一方发，所以要协调：
//
// - 主 isolate 登记 [kMainPortName]。后台任务开始时问它：在前台 → 回 `foreground`（后台任务什么都不做，前台的同步引擎常驻）；
//   不在前台 → 回 `ack`，立即同步一轮（新邮件照常经界面的事件流发通知）后回 `done`
// - 没有登记、或登记是死的（那个 isolate 已经没了：从最近任务划掉后 Activity 销毁、进程还在）：发过去没有回音，
//   等 ack 超时就当作不在，后台任务自己来（Rust 侧已打开的内核直接复用，没打开就由它打开、用完关闭）
// - 后台任务自己来的时候界面恰好启动：界面的 `init` 复用同一个内核并接管，后台任务就不再关闭它；两边各自只用自己的
//   通道（界面订阅事件流，后台任务只拿这一轮的结果），不会重复发通知（界面在前台时不发）。所以界面启动时不用等后台任务
// - 只有登记者自己删除自己的登记（重新登记前先删掉同名的旧登记）
//
// IsolateNameServer 是整个进程共享的端口登记表；请求 = 发一个 SendPort 过去，对方用它回话。

import 'dart:async';
import 'dart:isolate';
import 'dart:ui' show IsolateNameServer;

import 'package:flutter/foundation.dart';

const String kMainPortName = 'mini_mail.main';

const String _replyForeground = 'foreground';
const String _replyAck = 'ack';
const String _replyDone = 'done';

/// 问另一个 isolate 的结果
enum BridgeReply {
  /// 没有登记，或者登记是死的（没有回音）
  none,

  /// 对方（主 isolate）在前台
  foreground,

  /// 对方做完了
  done,

  /// 对方回了 ack，但在时限内没做完
  timeout,
}

ReceivePort _register(String name) {
  final port = ReceivePort();
  IsolateNameServer.removePortNameMapping(name);
  IsolateNameServer.registerPortWithName(port.sendPort, name);
  return port;
}

void _unregister(String name, ReceivePort port) {
  if (IsolateNameServer.lookupPortByName(name) == port.sendPort) {
    IsolateNameServer.removePortNameMapping(name);
  }
  port.close();
}

Future<bool> _next(StreamIterator<Object?> events, Duration timeout) =>
    events.moveNext().timeout(timeout, onTimeout: () => false);

/// 向 [name] 登记的端口发请求：先等 ack / foreground（[ackTimeout]），是 ack 再等 done（[timeout]）
Future<BridgeReply> _ask(
  String name, {
  required Duration ackTimeout,
  required Duration timeout,
}) async {
  final target = IsolateNameServer.lookupPortByName(name);
  if (target == null) return BridgeReply.none;
  final reply = ReceivePort();
  final events = StreamIterator<Object?>(reply);
  try {
    target.send(reply.sendPort);
    if (!await _next(events, ackTimeout)) return BridgeReply.none;
    switch (events.current) {
      case _replyForeground:
        return BridgeReply.foreground;
      case _replyAck:
        break;
      default:
        return BridgeReply.none;
    }
    return await _next(events, timeout) && events.current == _replyDone
        ? BridgeReply.done
        : BridgeReply.timeout;
  } finally {
    await events.cancel();
    reply.close();
  }
}

/// 主 isolate 一侧
class MainIsolateBridge {
  MainIsolateBridge({
    required this.isForeground,
    required this.onBackgroundSync,
    this.portName = kMainPortName,
  });

  /// 界面当前是否在前台
  final bool Function() isForeground;

  /// 后台任务转来的工作：立即同步一轮（出错自己处理）
  final Future<void> Function() onBackgroundSync;

  final String portName;

  ReceivePort? _port;

  /// 登记，开始接受后台任务的请求
  void attach() {
    if (_port != null) return;
    final port = _port = _register(portName);
    port.listen((message) {
      if (message is! SendPort) return;
      if (isForeground()) {
        message.send(_replyForeground);
        return;
      }
      message.send(_replyAck);
      unawaited(() async {
        try {
          await onBackgroundSync();
        } catch (e) {
          debugPrint('[sync] 后台任务转来的同步出错：$e');
        }
        message.send(_replyDone);
      }());
    });
  }

  void detach() {
    final port = _port;
    if (port == null) return;
    _port = null;
    _unregister(portName, port);
  }
}

/// 后台任务一侧：问主 isolate 在不在
class WorkerIsolateBridge {
  WorkerIsolateBridge({this.mainPortName = kMainPortName});

  final String mainPortName;

  /// 问主 isolate：在前台 → [BridgeReply.foreground]；在后台 → 交给它做，做完 [BridgeReply.done]；不在 → [BridgeReply.none]
  Future<BridgeReply> askMain({
    Duration ackTimeout = const Duration(seconds: 2),
    Duration timeout = const Duration(seconds: 90),
  }) => _ask(mainPortName, ackTimeout: ackTimeout, timeout: timeout);
}
