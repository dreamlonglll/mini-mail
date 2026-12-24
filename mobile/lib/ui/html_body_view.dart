// HTML 正文的 WebView（webview_flutter）。安全设置与桌面端约束一致：
// - 禁用 JavaScript（文档里还有 Rust 侧注入的 CSP `default-src 'none'`，脚本、框架、插件、表单提交一律不行）；
// - 导航全部拦下：主框架的每一次导航（点链接、新窗口、下载）都交给 [MailHtmlView.onNavigate]，WebView 自己从不跳转；
//   子框架的导航插件拦不住，但 CSP 不允许任何框架加载；
// - 关闭文件 / content:// 访问、地理位置，媒体要手势才能播放。
//
// 高度自适应：WebView 按内容高度整页展开，阅读页整体滚动（纵向手势归外层滚动视图，横向拖动交给 WebView 看超宽内容）。
// JavaScript 禁用后量不了 document 高度，改由原生侧读 WebView.getContentHeight()（见
// android/app/src/main/kotlin/com/minimail/app/WebViewMetricsPlugin.kt）。页面加载完成后分几次测量（图片解码、
// 排版稳定需要时间），只增不减；量不到（没有原生侧实现）时退回固定高度，WebView 自己纵向滚动。
// 展开后视图可能很高，用 Hybrid Composition 显示：纹理方式（TLHC）放不下超过 GPU 纹理上限的高度。

import 'dart:async';
import 'dart:math' as math;

import 'package:flutter/foundation.dart';
import 'package:flutter/gestures.dart';
import 'package:flutter/services.dart';
import 'package:material_ui/material_ui.dart';
import 'package:webview_flutter/webview_flutter.dart';
import 'package:webview_flutter_android/webview_flutter_android.dart';

class MailHtmlView extends StatefulWidget {
  const MailHtmlView({super.key, required this.html, required this.onNavigate});

  /// 完整的 HTML 文档（Rust 侧 `reader::get_html_body` 整理过）
  final String html;

  /// WebView 拦下的导航地址
  final ValueChanged<String> onNavigate;

  @override
  State<MailHtmlView> createState() => _MailHtmlViewState();
}

class _MailHtmlViewState extends State<MailHtmlView> {
  static const MethodChannel _metrics = MethodChannel(
    'com.minimail.app/webview_metrics',
  );

  /// 加载前的高度：比任何正文都矮（正文上下各有 12px 内边距），量到的内容高度不会被它撑大
  static const double _initialHeight = 24;

  /// 量不到内容高度时的固定高度（WebView 自己纵向滚动）
  static const double _fallbackHeight = 560;

  /// 高度上限：防止页面用 `100vh` 之类的写法让「展开 → 变高 → 再展开」无限循环
  static const double _maxHeight = 60000;

  /// 页面加载完成后的测量时刻（毫秒）
  static const List<int> _measureDelays = [0, 150, 400, 800, 1600, 3200, 6000];

  late final WebViewController _controller;
  final List<Timer> _timers = [];
  double _height = _initialHeight;
  bool _measured = false;
  bool _measureUnsupported = false;
  double? _width;

  /// 每次重新加载递增，丢弃上一次加载的测量结果
  int _generation = 0;

  @override
  void initState() {
    super.initState();
    _controller = WebViewController()
      ..setJavaScriptMode(JavaScriptMode.disabled)
      // 白底原样显示，深色模式下也不反色。TODO(深色适配)：桌面端的三态配色以后再做
      ..setBackgroundColor(Colors.white)
      ..enableZoom(false)
      ..setVerticalScrollBarEnabled(false)
      // 横向的也关：还没量到高度时，它会在加载瞬间闪一两帧灰条
      ..setHorizontalScrollBarEnabled(false)
      ..setNavigationDelegate(
        NavigationDelegate(
          onNavigationRequest: _onNavigationRequest,
          onPageFinished: (_) => _scheduleMeasure(),
        ),
      );
    final platform = _controller.platform;
    if (platform is AndroidWebViewController) {
      platform
        ..setAllowFileAccess(false)
        ..setAllowContentAccess(false)
        ..setGeolocationEnabled(false)
        ..setMediaPlaybackRequiresUserGesture(true)
        ..setOverScrollMode(WebViewOverScrollMode.never);
    }
    _load();
  }

  @override
  void didUpdateWidget(MailHtmlView oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.html != widget.html) {
      // 原地重新加载（例如放行了远程图片）：保留当前高度，避免整页跳动；新内容更高时再展开
      _generation++;
      _load();
    }
  }

  void _load() {
    _controller.loadHtmlString(widget.html);
    // 加载完成（onPageFinished）时会重新安排测量；万一没收到这个回调，这一轮测量也能把高度量出来
    _scheduleMeasure();
  }

  @override
  void dispose() {
    _cancelTimers();
    super.dispose();
  }

  NavigationDecision _onNavigationRequest(NavigationRequest request) {
    if (request.isMainFrame) widget.onNavigate(request.url);
    return NavigationDecision.prevent;
  }

  void _cancelTimers() {
    for (final timer in _timers) {
      timer.cancel();
    }
    _timers.clear();
  }

  void _scheduleMeasure() {
    _cancelTimers();
    final generation = _generation;
    for (final ms in _measureDelays) {
      final last = ms == _measureDelays.last;
      _timers.add(
        Timer(
          Duration(milliseconds: ms),
          () => _measure(generation, last: last),
        ),
      );
    }
  }

  /// 量不到内容高度：固定高度，WebView 自己纵向滚动
  void _useFallbackHeight() {
    _cancelTimers();
    setState(() {
      _measureUnsupported = true;
      _measured = true;
      _height = _fallbackHeight;
    });
  }

  /// `last`：这一轮的最后一次测量，到这时还没量到就退回固定高度
  Future<void> _measure(int generation, {bool last = false}) async {
    if (_measureUnsupported) return;
    final platform = _controller.platform;
    double? height;
    try {
      if (platform is! AndroidWebViewController) {
        throw MissingPluginException('只有 Android 上能量 WebView 内容高度');
      }
      height = await _metrics.invokeMethod<double>('contentHeight', {
        'id': platform.webViewIdentifier,
      });
    } on MissingPluginException {
      if (mounted) _useFallbackHeight();
      return;
    } on PlatformException catch (e) {
      debugPrint('测量正文高度失败：$e');
      height = null;
    }
    if (!mounted || generation != _generation) return;
    final next = math.min((height ?? 0).ceilToDouble(), _maxHeight);
    if (next <= _initialHeight) {
      if (last && !_measured) _useFallbackHeight();
      return;
    }
    if (!_measured || next > _height + 0.5) {
      setState(() {
        _height = next;
        _measured = true;
      });
    }
  }

  /// 宽度变了（旋转屏幕）：内容会重新排版、高度可能变矮，从初始高度重新量
  void _onWidth(double width) {
    final previous = _width;
    _width = width;
    if (previous == null ||
        (previous - width).abs() < 1 ||
        _measureUnsupported) {
      return;
    }
    _height = _initialHeight;
    _measured = false;
    _generation++;
    _scheduleMeasure();
  }

  PlatformWebViewWidgetCreationParams _widgetParams() {
    final recognizers = <Factory<OneSequenceGestureRecognizer>>{
      Factory<HorizontalDragGestureRecognizer>(
        HorizontalDragGestureRecognizer.new,
      ),
      if (_measureUnsupported)
        Factory<VerticalDragGestureRecognizer>(
          VerticalDragGestureRecognizer.new,
        ),
    };
    final platform = _controller.platform;
    if (platform is AndroidWebViewController) {
      return AndroidWebViewWidgetCreationParams(
        controller: platform,
        displayWithHybridComposition: true,
        gestureRecognizers: recognizers,
      );
    }
    return PlatformWebViewWidgetCreationParams(
      controller: platform,
      gestureRecognizers: recognizers,
    );
  }

  @override
  Widget build(BuildContext context) => LayoutBuilder(
    builder: (context, constraints) {
      if (constraints.maxWidth.isFinite) _onWidth(constraints.maxWidth);
      return Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          if (!_measured) const LinearProgressIndicator(minHeight: 2),
          SizedBox(
            height: _height,
            child: WebViewWidget.fromPlatformCreationParams(
              params: _widgetParams(),
            ),
          ),
        ],
      );
    },
  );
}
