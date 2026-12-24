// 列表行的左右滑动操作（邮件列表：右滑标为已读 / 未读，左滑删除）。
//
// 没用框架的 Dismissible：它要等整行滑出屏幕才回调，「标为已读」这种做完就回来的操作会先飞出去再飞回来，
// 而且弹回是匀速的。这里手指按住时一比一跟手，松手后用弹簧接着手指的速度走，随时可以再按住接着拖。
//
// - 拖过行宽的 [_threshold]（或同方向快速一甩）才触发。越过这条线时图标放大、底色变成操作的颜色并轻震一下，
//   松手前就知道会不会触发，拖回来就取消；
// - 做完就回来的操作：越过触发线后阻力变大（拖得再远也没有更多内容），松手弹回；
// - 删除：滑出屏幕，再收起这一行的高度，下面的邮件跟着补上来。
//
// 系统关了动画时，松手后直接到最终位置；跟手的部分照常。读屏用户经自定义操作触发同样的功能。

import 'dart:async';
import 'dart:math' as math;

import 'package:flutter/physics.dart';
import 'package:flutter/semantics.dart';
import 'package:flutter/services.dart';
import 'package:material_ui/material_ui.dart';

import 'motion.dart';

/// 一个方向上的操作
class SwipeAction {
  const SwipeAction({
    required this.icon,
    required this.label,
    required this.background,
    required this.foreground,
    required this.onTriggered,
    this.removes = false,
    this.confirm,
  });

  final IconData icon;
  final String label;

  /// 会触发时的底色与图标颜色
  final Color background;
  final Color foreground;

  /// 执行操作。[removes] 为 true 时在这一行收起之后调用，调用方要把它从列表里删掉
  final VoidCallback onTriggered;

  /// 触发后这一行从列表里消失
  final bool removes;

  /// [removes] 时，收起之前再确认一次（如彻底删除）；返回 false 就弹回原处
  final Future<bool> Function()? confirm;
}

class SwipeActions extends StatefulWidget {
  const SwipeActions({
    super.key,
    required this.child,
    required this.startAction,
    required this.endAction,
  });

  final Widget child;

  /// 往右滑（露出左边）
  final SwipeAction startAction;

  /// 往左滑（露出右边）
  final SwipeAction endAction;

  @override
  State<SwipeActions> createState() => _SwipeActionsState();
}

class _SwipeActionsState extends State<SwipeActions>
    with TickerProviderStateMixin, AutomaticKeepAliveClientMixin {
  /// 触发需要拖过的比例（占行宽）
  static const double _threshold = 0.3;

  /// 甩动触发的最低速度（逻辑像素 / 秒），以及至少要拖开的距离：轻轻碰一下不算
  static const double _flingVelocity = 800;
  static const double _flingMinDistance = 32;

  /// 越过触发线后，做完就回来的操作只跟手这么多
  static const double _resistance = 0.25;

  /// 横向位移（逻辑像素），右为正
  late final AnimationController _offset = AnimationController.unbounded(
    vsync: this,
    value: 0,
  )..addListener(_onOffset);

  /// 这一行的高度比例：删除时从 1 收到 0
  late final AnimationController _height = AnimationController(
    vsync: this,
    duration: Motion.enter,
    value: 1,
  );

  /// 手指拖过的距离（没算阻力）
  double _drag = 0;
  double _width = 1;

  /// 现在松手会不会触发
  bool _armed = false;

  /// 正在确认、滑出或收起：不再接收拖动
  bool _leaving = false;

  /// 刚触发、正在弹回的操作：弹回途中底色和图标保持触发时的样子。操作执行后调用方会换成相反的操作
  /// （标为已读 → 标为未读），不留着的话弹到一半图标就变了
  SwipeAction? _triggered;

  /// 已经定下要删、还没执行的操作
  SwipeAction? _committed;

  @override
  bool get wantKeepAlive => _leaving || _offset.value != 0;

  SwipeAction? _actionAt(double offset) => offset == 0
      ? null
      : offset > 0
      ? widget.startAction
      : widget.endAction;

  void _onOffset() {
    updateKeepAlive();
    if (_offset.value == 0) _triggered = null;
    final armed = _offset.value.abs() >= _width * _threshold;
    if (armed != _armed) setState(() => _armed = armed);
  }

  void _onDragStart(DragStartDetails details) {
    if (_leaving) return;
    // 弹回途中再按住：从现在的位置接着拖
    _offset.stop();
    _drag = _offset.value;
    if (_triggered != null) setState(() => _triggered = null);
  }

  void _onDragUpdate(DragUpdateDetails details) {
    if (_leaving) return;
    _drag += details.primaryDelta!;
    final line = _width * _threshold;
    var offset = _drag;
    if (!(_actionAt(_drag)?.removes ?? false) && _drag.abs() > line) {
      offset = _drag.sign * (line + (_drag.abs() - line) * _resistance);
    }
    final wasArmed = _armed;
    _offset.value = offset;
    if (_armed != wasArmed) unawaited(HapticFeedback.selectionClick());
  }

  void _onDragEnd(DragEndDetails details) {
    if (_leaving) return;
    final velocity = details.primaryVelocity ?? 0;
    final offset = _offset.value;
    final action = _actionAt(offset);
    // 往回甩：不管拖了多远都算取消
    final back =
        velocity.abs() > _flingVelocity && velocity.sign != offset.sign;
    final flung =
        velocity.abs() > _flingVelocity &&
        velocity.sign == offset.sign &&
        offset.abs() > _flingMinDistance;
    if (action == null || back || !(_armed || flung)) {
      _settle(0, velocity);
      return;
    }
    if (action.removes) {
      unawaited(_remove(action, velocity));
    } else {
      setState(() => _triggered = action);
      action.onTriggered();
      _settle(0, velocity);
    }
  }

  void _onDragCancel() {
    // 点按、上下滚动时也会走到这里，那时没有位移
    if (!_leaving && _offset.value != 0) _settle(0, 0);
  }

  /// 弹到 [target]，接着手指松开时的速度走。临界阻尼，速度也限制在不会冲过终点的范围内：
  /// 冲过原点会闪一下另一侧的底色
  Future<void> _settle(double target, double velocity) async {
    if (Motion.reduced(context)) {
      _offset.value = target;
      return;
    }
    final spring = SpringDescription.withDurationAndBounce(
      duration: Durations.medium2,
    );
    final distance = _offset.value - target;
    final limit = math.sqrt(spring.stiffness / spring.mass) * distance.abs();
    final speed = distance > 0
        ? math.max(velocity, -limit)
        : math.min(velocity, limit);
    await _offset.animateWith(
      SpringSimulation(spring, _offset.value, target, speed, snapToEnd: true),
    );
  }

  Future<void> _remove(SwipeAction action, double velocity) async {
    setState(() => _leaving = true);
    final confirm = action.confirm;
    // 要确认的先不滑走：确认框弹出时这一行还露着，看得见要删的是哪封
    if (confirm != null && !await confirm()) {
      if (!mounted) return;
      setState(() => _leaving = false);
      await _settle(0, 0);
      return;
    }
    _committed = action;
    if (!mounted) {
      _commit();
      return;
    }
    final reduced = Motion.reduced(context);
    // 滑出的弹簧快到头时会走得很慢，盖住底色后就可以开始收高度，不必等它完全停下
    unawaited(_settle(_offset.value.sign * _width, velocity));
    if (!reduced) {
      await Future<void>.delayed(Motion.exit);
      // 看到的是下面的邮件往上补位：它们一直在屏幕上，用移动的曲线
      if (mounted) await _height.animateTo(0, curve: Motion.move);
    }
    _commit();
  }

  /// 执行删除，只执行一次
  void _commit() {
    final action = _committed;
    _committed = null;
    action?.onTriggered();
  }

  @override
  void dispose() {
    // 收起途中页面关掉了，动画不会再播完：已经定下的删除照样执行（等这次拆除结束再通知别的部件）
    if (_committed != null) scheduleMicrotask(_commit);
    _offset.dispose();
    _height.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    super.build(context);
    final start = widget.startAction;
    final end = widget.endAction;
    return Semantics(
      customSemanticsActions: {
        CustomSemanticsAction(label: start.label): () => _semantic(start),
        CustomSemanticsAction(label: end.label): () => _semantic(end),
      },
      child: SizeTransition(
        sizeFactor: _height,
        alignment: Alignment.topCenter,
        child: LayoutBuilder(
          builder: (context, constraints) {
            _width = constraints.maxWidth;
            return GestureDetector(
              onHorizontalDragStart: _onDragStart,
              onHorizontalDragUpdate: _onDragUpdate,
              onHorizontalDragEnd: _onDragEnd,
              onHorizontalDragCancel: _onDragCancel,
              child: AnimatedBuilder(
                animation: _offset,
                builder: (context, child) {
                  final offset = _offset.value;
                  final action = offset == 0
                      ? null
                      : _triggered ?? _actionAt(offset);
                  return Stack(
                    children: [
                      if (action != null)
                        // 只画露出来的那一截：垫在整行下面的话，行高不是整像素时底边会漏出一条细线
                        Positioned(
                          top: 0,
                          bottom: 0,
                          left: offset > 0 ? 0 : null,
                          right: offset > 0 ? null : 0,
                          width: math.min(offset.abs(), _width),
                          child: ClipRect(
                            child: OverflowBox(
                              minWidth: _width,
                              maxWidth: _width,
                              alignment: offset > 0
                                  ? Alignment.centerLeft
                                  : Alignment.centerRight,
                              child: _Backdrop(
                                action: action,
                                atStart: offset > 0,
                                armed: _armed || _leaving || _triggered != null,
                              ),
                            ),
                          ),
                        ),
                      Transform.translate(
                        offset: Offset(offset, 0),
                        child: child,
                      ),
                    ],
                  );
                },
                child: widget.child,
              ),
            );
          },
        ),
      ),
    );
  }

  Future<void> _semantic(SwipeAction action) async {
    if (action.removes && !(await action.confirm?.call() ?? true)) return;
    action.onTriggered();
  }
}

/// 行下面露出来的底色与图标
class _Backdrop extends StatelessWidget {
  const _Backdrop({
    required this.action,
    required this.atStart,
    required this.armed,
  });

  final SwipeAction action;
  final bool atStart;
  final bool armed;

  @override
  Widget build(BuildContext context) {
    final scheme = Theme.of(context).colorScheme;
    final duration = Motion.reduced(context) ? Duration.zero : Motion.feedback;
    final color = armed ? action.foreground : scheme.onSurfaceVariant;
    return ExcludeSemantics(
      child: AnimatedContainer(
        duration: duration,
        color: armed ? action.background : scheme.surfaceContainerHighest,
        padding: const EdgeInsets.symmetric(horizontal: 24),
        alignment: atStart ? Alignment.centerLeft : Alignment.centerRight,
        child: AnimatedScale(
          scale: armed ? 1 : 0.9,
          duration: duration,
          curve: Motion.curve,
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              Icon(action.icon, color: color),
              const SizedBox(height: 4),
              Text(
                action.label,
                style: Theme.of(context).textTheme.labelSmall
                    ?.copyWith(color: color),
              ),
            ],
          ),
        ),
      ),
    );
  }
}
