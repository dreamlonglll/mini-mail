// 界面过渡动画的统一参数与小部件。时长和曲线取 Material 3 的动效令牌（Durations / Easing），不另起一套。
//
// 只给「偶尔发生、内容会突然出现或把下面的内容顶开」的地方加过渡：展开的表单段落、测试连接与配对的结果、
// 异步读到后插进来的内容、首页切换。邮件列表、文件夹列表这类一天看几十次的页面不加入场动画，
// 打开、返回页面沿用框架自带的页面切换。跟手的滑动（邮件列表的左右滑）用弹簧，不用这里的时长，见 swipe_actions.dart。
//
// 系统里关了动画（Android「移除动画」）时不播放过渡，直接到最终状态。这和系统以及 Flutter 自带组件一致：
// Flutter 在这种设置下会把默认动画时长乘 0.05，想「只保留淡入淡出」也只剩一帧，不如干脆直接到位。

import 'package:material_ui/material_ui.dart';

abstract final class Motion {
  /// 内容出现、展开
  static const Duration enter = Durations.short4;

  /// 内容消失、收起：比出现快一点
  static const Duration exit = Durations.short3;

  /// 图标切换这类即时反馈
  static const Duration feedback = Durations.short3;

  /// 首次进入时欢迎内容依次出现：每一段的时长，以及比前一段晚多久。只用在一辈子看一次的地方
  static const Duration welcome = Durations.medium4;
  static const Duration stagger = Durations.short1;

  /// 出现与消失都用强减速曲线：一开始就动，慢慢停稳
  static const Curve curve = Easing.emphasizedDecelerate;

  /// 反向播放（收起、淡出）时用的曲线：翻转后在时间上同样是先快后慢
  static final Curve reverseCurve = Easing.emphasizedDecelerate.flipped;

  /// 始终留在屏幕上的元素换位置、转方向（如展开箭头）
  static const Curve move = Easing.standard;

  /// 用户在系统里关了动画
  static bool reduced(BuildContext context) =>
      MediaQuery.maybeDisableAnimationsOf(context) ?? false;
}

/// 显示或隐藏一段内容：高度展开、收起，同时淡入淡出。[child] 为 null 时收起。
///
/// 收起的过程中继续显示最后一次的内容（不再接收点击，也不报给读屏），收完才移出。
/// 中途反向（刚收起又要显示）会从当前位置接着走，不会从头播放。系统关了动画时直接显示、直接移出。
///
/// 要让内容能「收起」，[Reveal] 本身得一直留在树里，用 [child] 为 null 表示隐藏；
/// 如果是整个 [Reveal] 被删掉，就只能瞬间消失。
class Reveal extends StatefulWidget {
  const Reveal({
    super.key,
    required this.child,
    this.appearOnMount = false,
    this.onHidden,
  });

  final Widget? child;

  /// 第一次构建时就有内容的话，也从收起状态展开（异步到来、插进列表里的提示条）。
  /// 放在 ListView 里时会保持存活：滚出屏幕被回收后再滚回来，不会重新播放一次展开
  final bool appearOnMount;

  /// 收起完成、内容移出之后调用（系统关了动画时在下一帧调用）。用来在收起动画播完后再把这一项从列表里删掉
  final VoidCallback? onHidden;

  @override
  State<Reveal> createState() => _RevealState();
}

class _RevealState extends State<Reveal>
    with SingleTickerProviderStateMixin, AutomaticKeepAliveClientMixin {
  late final AnimationController _controller = AnimationController(
    vsync: this,
    duration: Motion.enter,
    reverseDuration: Motion.exit,
    value: widget.child != null && !widget.appearOnMount ? 1 : 0,
  );
  late final Animation<double> _animation = CurvedAnimation(
    parent: _controller,
    curve: Motion.curve,
    reverseCurve: Motion.reverseCurve,
  );

  /// 正在显示（或正在收起）的内容
  Widget? _shown;

  /// 已处理过 [Reveal.appearOnMount]（要读系统是否关了动画，initState 里还读不到，放到 didChangeDependencies）
  bool _mountHandled = false;

  @override
  void initState() {
    super.initState();
    _shown = widget.child;
    _controller.addStatusListener(_onStatus);
  }

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    if (_mountHandled) return;
    _mountHandled = true;
    if (widget.child != null && widget.appearOnMount) _show();
  }

  @override
  void didUpdateWidget(Reveal oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.appearOnMount != widget.appearOnMount) updateKeepAlive();
    final child = widget.child;
    if (child != null) {
      _shown = child;
      _show();
    } else if (oldWidget.child != null) {
      _hide();
    }
  }

  void _show() {
    if (Motion.reduced(context)) {
      if (_controller.value != 1) _controller.value = 1;
    } else if (_controller.status != AnimationStatus.completed &&
        _controller.status != AnimationStatus.forward) {
      _controller.forward();
    }
  }

  void _hide() {
    if (Motion.reduced(context)) {
      // 直接移出：紧接着就会重建，状态监听里也就不必再 setState。
      // 现在处在构建过程中，不能让父组件当场 setState，收起完成的通知放到这一帧之后
      _shown = null;
      if (_controller.value != 0) _controller.value = 0;
      if (widget.onHidden != null) {
        WidgetsBinding.instance.addPostFrameCallback((_) {
          if (mounted && widget.child == null) widget.onHidden?.call();
        });
      }
    } else {
      _controller.reverse();
    }
  }

  void _onStatus(AnimationStatus status) {
    if (status == AnimationStatus.dismissed &&
        widget.child == null &&
        _shown != null) {
      setState(() => _shown = null);
      widget.onHidden?.call();
    }
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  @override
  bool get wantKeepAlive => widget.appearOnMount;

  @override
  Widget build(BuildContext context) {
    super.build(context);
    final shown = _shown;
    if (shown == null) return const SizedBox.shrink();
    final leaving = widget.child == null;
    final content = SizeTransition(
      sizeFactor: _animation,
      alignment: AlignmentDirectional.topStart,
      child: FadeTransition(opacity: _animation, child: shown),
    );
    return IgnorePointer(
      ignoring: leaving,
      child: ExcludeSemantics(excluding: leaving, child: content),
    );
  }
}

/// 换一块内容：旧内容立即撤下，新内容淡入（不和旧内容叠在一起交叉淡化，避免两份文字重影）。
///
/// 用 [child] 的 key 区分「换了一块内容」和「同一块内容更新」：key 不变时不播放。
/// [animateSize] 为 true 时高度也一起过渡，用于下面还有内容、前后高度差别大的地方。
class FadeSwitch extends StatelessWidget {
  const FadeSwitch({super.key, required this.child, this.animateSize = false});

  final Widget child;
  final bool animateSize;

  @override
  Widget build(BuildContext context) {
    final reduced = Motion.reduced(context);
    Widget switcher = AnimatedSwitcher(
      duration: reduced ? Duration.zero : Motion.enter,
      switchInCurve: Motion.curve,
      layoutBuilder: (current, previous) => current ?? const SizedBox.shrink(),
      child: child,
    );
    if (animateSize && !reduced) {
      switcher = AnimatedSize(
        duration: Motion.enter,
        curve: Motion.curve,
        alignment: Alignment.topCenter,
        child: switcher,
      );
    }
    return switcher;
  }
}

/// 图标在两种状态间切换（如星标）：交叉淡化，新图标从略小放大到原尺寸。
/// 用 [child] 的 key 区分状态。
class IconSwap extends StatelessWidget {
  const IconSwap({super.key, required this.child});

  final Widget child;

  @override
  Widget build(BuildContext context) {
    return AnimatedSwitcher(
      duration: Motion.reduced(context) ? Duration.zero : Motion.feedback,
      switchInCurve: Motion.curve,
      switchOutCurve: Motion.reverseCurve,
      transitionBuilder: (child, animation) => ScaleTransition(
        scale: Tween<double>(begin: 0.9, end: 1).animate(animation),
        child: FadeTransition(opacity: animation, child: child),
      ),
      child: child,
    );
  }
}

/// 首次进入 App 时的欢迎内容：各段依次淡入并上移到位。播放期间照常可以点、可以输入。
/// 系统关了动画时直接显示
class WelcomeEntrance extends StatefulWidget {
  const WelcomeEntrance({super.key, required this.children});

  final List<Widget> children;

  @override
  State<WelcomeEntrance> createState() => _WelcomeEntranceState();
}

class _WelcomeEntranceState extends State<WelcomeEntrance>
    with SingleTickerProviderStateMixin {
  late final AnimationController _controller = AnimationController(
    vsync: this,
    duration: Motion.welcome + Motion.stagger * (widget.children.length - 1),
  );
  late final List<Animation<double>> _segments = [
    for (var i = 0; i < widget.children.length; i++) _segment(i),
  ];
  bool _started = false;

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    if (_started) return;
    _started = true;
    if (Motion.reduced(context)) {
      _controller.value = 1;
    } else {
      _controller.forward();
    }
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  Animation<double> _segment(int index) {
    final total = _controller.duration!.inMilliseconds;
    final begin = Motion.stagger.inMilliseconds * index;
    return _controller.drive(
      CurveTween(
        curve: Interval(
          begin / total,
          (begin + Motion.welcome.inMilliseconds) / total,
          curve: Motion.curve,
        ),
      ),
    );
  }

  @override
  Widget build(BuildContext context) => Column(
    crossAxisAlignment: CrossAxisAlignment.stretch,
    children: [
      for (final (index, child) in widget.children.indexed)
        FadeTransition(
          opacity: _segments[index],
          child: AnimatedBuilder(
            animation: _controller,
            builder: (context, child) => Transform.translate(
              offset: Offset(0, 16 * (1 - _segments[index].value)),
              child: child,
            ),
            child: child,
          ),
        ),
    ],
  );
}
