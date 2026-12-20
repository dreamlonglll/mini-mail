// 发件箱的底部提示条。交来一封邮件就显示一条，同一条随阶段原地换内容：
// - 等撤销：「邮件即将发出」+「撤销」，底边一根倒计时细条匀速缩短；点「撤销」回到写信页接着编辑；
// - 发送中：「正在发送…」；
// - 成功：「邮件已发送」，几秒后收起；
// - 失败：收起这条，换一条不会自动消失的提示，可以「重新编辑」（邮件留在草稿箱里）。
//
// 动效：提示条进出沿用框架自带的过渡；同一条里换阶段用 FadeSwitch（旧内容立即撤下，新内容淡入），各阶段同样高，
// 换内容时提示条不变形；倒计时细条表示剩余时间，匀速（linear）缩短，只做横向缩放。系统关了动画时不显示倒计时细条，
// 文字与「撤销」照常。

import 'dart:async';

import 'package:material_ui/material_ui.dart';

import '../../services/outbox.dart';
import '../motion.dart';
import 'compose_page.dart';
import 'open_compose.dart';

/// 发送成功的提示停留多久
const Duration _sentNoticeDuration = Duration(seconds: 4);

/// 提示条里一行的高度（与单行 SnackBar 一样高）
const double _lineHeight = 48;

class OutboxSnackBars {
  OutboxSnackBars({
    required this.outbox,
    required this.messengerKey,
    required this.navigatorKey,
  }) {
    _subscription = outbox.submitted.listen(_show);
  }

  final Outbox outbox;
  final GlobalKey<ScaffoldMessengerState> messengerKey;
  final GlobalKey<NavigatorState> navigatorKey;
  late final StreamSubscription<OutboxItem> _subscription;
  _Notice? _current;

  void dispose() {
    _subscription.cancel();
    _current?.cancelTimer();
  }

  void _show(OutboxItem item) {
    final messenger = messengerKey.currentState;
    if (messenger == null) return;
    // 撤销只有几秒：先收起正在显示、排着队的提示，让这一条马上出来
    messenger.clearSnackBars();
    _current?.cancelTimer();
    final notice = _Notice(item);
    _current = notice;
    notice.controller = messenger.showSnackBar(
      SnackBar(
        padding: EdgeInsets.zero,
        persist: true,
        onVisible: notice.onVisible,
        content: _OutboxContent(item: item, onUndo: () => outbox.undo(item)),
      ),
    );
    notice.controller.closed.whenComplete(() => notice.closed = true);
    item.addListener(() => _onStage(notice));
  }

  void _onStage(_Notice notice) {
    final item = notice.item;
    switch (item.stage) {
      case OutboxStage.waiting || OutboxStage.sending:
        break;
      case OutboxStage.sent:
        notice.close(after: _sentNoticeDuration);
      case OutboxStage.failed:
        notice.close();
        _showFailure(item);
      case OutboxStage.undone:
        notice.close();
        _reopen(item);
    }
  }

  void _showFailure(OutboxItem item) {
    messengerKey.currentState?.showSnackBar(
      SnackBar(
        content: Text('发送失败：${item.error ?? '未知错误'}\n邮件留在「草稿箱」里'),
        persist: true,
        showCloseIcon: true,
        action: SnackBarAction(label: '重新编辑', onPressed: () => _reedit(item)),
      ),
    );
  }

  /// 撤销：带着原来的内容回到写信页
  void _reopen(OutboxItem item) {
    navigatorKey.currentState?.push(
      MaterialPageRoute<void>(
        builder: (_) =>
            ComposePage(draft: item.draft, mode: item.mode, owned: item.owned),
      ),
    );
  }

  /// 发送失败后重新编辑：从草稿箱读出来，顶部显示失败原因
  void _reedit(OutboxItem item) {
    final context = navigatorKey.currentContext;
    if (context == null) return;
    unawaited(
      openDraft(
        context,
        item.draftId,
        initialError: item.error,
        repairServerId: item.repairServerId,
      ),
    );
  }
}

/// 显示中的一条提示。收起时它必须正在显示（ScaffoldMessenger 只能收起当前那条）：还排在别的提示后面时，等轮到它再收
class _Notice {
  _Notice(this.item);

  final OutboxItem item;
  late final ScaffoldFeatureController<SnackBar, SnackBarClosedReason>
  controller;
  bool closed = false;
  bool _visible = false;
  Duration? _pendingClose;
  Timer? _timer;

  void onVisible() {
    _visible = true;
    final after = _pendingClose;
    if (after != null) _arm(after);
  }

  void close({Duration after = Duration.zero}) {
    if (closed) return;
    if (_visible) {
      _arm(after);
    } else {
      _pendingClose = after;
    }
  }

  void cancelTimer() => _timer?.cancel();

  void _arm(Duration after) {
    _timer?.cancel();
    if (after == Duration.zero) {
      _closeNow();
    } else {
      _timer = Timer(after, _closeNow);
    }
  }

  void _closeNow() {
    if (closed) return;
    closed = true;
    controller.close();
  }
}

class _OutboxContent extends StatelessWidget {
  const _OutboxContent({required this.item, required this.onUndo});

  final OutboxItem item;
  final VoidCallback onUndo;

  @override
  Widget build(BuildContext context) => ListenableBuilder(
    listenable: item,
    builder: (context, _) {
      final color = Theme.of(context).colorScheme.onInverseSurface;
      return FadeSwitch(
        child: switch (item.stage) {
          OutboxStage.waiting => _Waiting(
            key: const ValueKey('waiting'),
            item: item,
            onUndo: onUndo,
          ),
          OutboxStage.sent => _Line(
            key: const ValueKey('sent'),
            leading: Icon(Icons.check_circle_outline, size: 20, color: color),
            text: '邮件已发送',
          ),
          // 撤销、失败时这条马上收起（失败另有一条提示），收起的那一下显示对应的状态
          OutboxStage.undone => _Line(
            key: const ValueKey('undone'),
            leading: Icon(Icons.undo, size: 20, color: color),
            text: '已撤销',
          ),
          OutboxStage.failed => _Line(
            key: const ValueKey('failed'),
            leading: Icon(Icons.error_outline, size: 20, color: color),
            text: '发送失败',
          ),
          OutboxStage.sending => _Line(
            key: const ValueKey('sending'),
            leading: SizedBox.square(
              dimension: 20,
              child: Padding(
                padding: const EdgeInsets.all(2),
                child: CircularProgressIndicator(strokeWidth: 2, color: color),
              ),
            ),
            text: '正在发送…',
          ),
        },
      );
    },
  );
}

class _Line extends StatelessWidget {
  const _Line({super.key, required this.leading, required this.text});

  final Widget leading;
  final String text;

  @override
  Widget build(BuildContext context) => SizedBox(
    height: _lineHeight,
    child: Padding(
      padding: const EdgeInsetsDirectional.symmetric(horizontal: 24),
      child: Row(
        children: [
          leading,
          const SizedBox(width: 12),
          Expanded(child: Text(text)),
        ],
      ),
    ),
  );
}

class _Waiting extends StatelessWidget {
  const _Waiting({super.key, required this.item, required this.onUndo});

  final OutboxItem item;
  final VoidCallback onUndo;

  @override
  Widget build(BuildContext context) {
    final scheme = Theme.of(context).colorScheme;
    return SizedBox(
      height: _lineHeight,
      child: Stack(
        children: [
          Padding(
            padding: const EdgeInsetsDirectional.only(start: 24, end: 8),
            child: Row(
              children: [
                const Expanded(child: Text('邮件即将发出')),
                TextButton(
                  style: TextButton.styleFrom(
                    foregroundColor: scheme.inversePrimary,
                  ),
                  onPressed: onUndo,
                  child: const Text('撤销'),
                ),
              ],
            ),
          ),
          if (!Motion.reduced(context))
            PositionedDirectional(
              start: 0,
              end: 0,
              bottom: 0,
              child: _CountdownBar(item: item, color: scheme.inversePrimary),
            ),
        ],
      ),
    );
  }
}

/// 撤销时间的倒计时：从剩余比例匀速缩短到零（进度不加缓动）
class _CountdownBar extends StatefulWidget {
  const _CountdownBar({required this.item, required this.color});

  final OutboxItem item;
  final Color color;

  @override
  State<_CountdownBar> createState() => _CountdownBarState();
}

class _CountdownBarState extends State<_CountdownBar>
    with SingleTickerProviderStateMixin {
  late final AnimationController _controller;

  @override
  void initState() {
    super.initState();
    final total = widget.item.undoWindow;
    final left = widget.item.deadline.difference(DateTime.now());
    final fraction = total.inMilliseconds == 0
        ? 0.0
        : (left.inMilliseconds / total.inMilliseconds).clamp(0.0, 1.0);
    // preserve：系统动画缩放不影响倒计时的真实时长；reverse 从当前比例走到零，用时 = 比例 × 总时长
    _controller = AnimationController(
      vsync: this,
      duration: total,
      value: fraction,
      animationBehavior: AnimationBehavior.preserve,
    )..reverse();
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => AnimatedBuilder(
    animation: _controller,
    builder: (context, child) => Transform.scale(
      scaleX: _controller.value,
      alignment: AlignmentDirectional.centerStart.resolve(
        Directionality.of(context),
      ),
      child: child,
    ),
    child: SizedBox(
      height: 3,
      width: double.infinity,
      child: ColoredBox(color: widget.color),
    ),
  );
}
