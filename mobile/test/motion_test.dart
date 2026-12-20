// 过渡动画小部件（lib/ui/motion.dart）：展开收起的过程、中途反向、系统关了动画时的退化、换内容时旧内容立即撤下、
// 列表里的提示条滚出屏幕再滚回来不重新播放。

import 'package:flutter_test/flutter_test.dart';
import 'package:material_ui/material_ui.dart';
import 'package:mini_mail/ui/motion.dart';

/// 动画放在 Column 顶部
Widget _host(Widget child) => MaterialApp(
  home: Scaffold(
    body: Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [child, const Text('下方')],
    ),
  ),
);

/// [visible] 控制显示的 Reveal，内容是 100 高、顶部有个按钮的方块
Widget _toggleReveal(ValueNotifier<bool> visible, VoidCallback onTap) =>
    ValueListenableBuilder<bool>(
      valueListenable: visible,
      builder: (_, shown, _) => Reveal(
        child: shown
            ? SizedBox(
                height: 100,
                child: Align(
                  alignment: Alignment.topLeft,
                  child: TextButton(onPressed: onTap, child: const Text('内容')),
                ),
              )
            : null,
      ),
    );

/// 高度为 0 时列表把它当成不在屏幕上，查找时不跳过
double _revealHeight(WidgetTester tester) =>
    tester.getSize(find.byType(Reveal, skipOffstage: false)).height;

void main() {
  testWidgets('Reveal：展开到完整高度；收起途中保留内容但不接收点击，收完才移出', (tester) async {
    final visible = ValueNotifier(false);
    var taps = 0;
    await tester.pumpWidget(_host(_toggleReveal(visible, () => taps++)));
    expect(find.text('内容'), findsNothing);
    expect(_revealHeight(tester), 0);

    visible.value = true;
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 60));
    final mid = _revealHeight(tester);
    expect(mid, greaterThan(0));
    expect(mid, lessThan(100));
    await tester.pumpAndSettle();
    expect(_revealHeight(tester), 100);
    await tester.tap(find.text('内容'));
    expect(taps, 1);

    visible.value = false;
    await tester.pump();
    expect(find.text('内容'), findsOneWidget, reason: '收起途中继续显示最后一次的内容');
    await tester.tap(find.text('内容'), warnIfMissed: false);
    expect(taps, 1, reason: '正在收起的内容不接收点击');
    await tester.pump(const Duration(milliseconds: 50));
    expect(_revealHeight(tester), inExclusiveRange(0, 100));
    await tester.pumpAndSettle();
    expect(find.text('内容'), findsNothing);
    expect(_revealHeight(tester), 0);
  });

  testWidgets('Reveal：收起到一半又要显示，从当前高度接着展开，不从头播放', (tester) async {
    final visible = ValueNotifier(true);
    await tester.pumpWidget(_host(_toggleReveal(visible, () {})));
    expect(_revealHeight(tester), 100, reason: '一开始就有内容：直接显示，不播放');

    visible.value = false;
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 40));
    final interrupted = _revealHeight(tester);
    expect(interrupted, inExclusiveRange(0, 100));

    visible.value = true;
    await tester.pump();
    expect(_revealHeight(tester), greaterThanOrEqualTo(interrupted));
    await tester.pump(const Duration(milliseconds: 16));
    expect(_revealHeight(tester), greaterThan(interrupted));
    await tester.pumpAndSettle();
    expect(_revealHeight(tester), 100);
  });

  testWidgets('系统关了动画（Android「移除动画」）：Reveal、FadeSwitch 直接到最终状态', (
    tester,
  ) async {
    // 和真机一样经平台的辅助功能设置传进来：MediaQuery 与 Flutter 对动画时长的缩放都会受影响
    tester.platformDispatcher.accessibilityFeaturesTestValue =
        const FakeAccessibilityFeatures(disableAnimations: true);
    addTearDown(tester.platformDispatcher.clearAccessibilityFeaturesTestValue);
    final visible = ValueNotifier(false);
    final page = ValueNotifier('甲');
    await tester.pumpWidget(
      _host(
        Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            _toggleReveal(visible, () {}),
            ValueListenableBuilder<String>(
              valueListenable: page,
              builder: (_, name, _) =>
                  FadeSwitch(child: Text('内容$name', key: ValueKey(name))),
            ),
          ],
        ),
      ),
    );

    visible.value = true;
    await tester.pump();
    expect(_revealHeight(tester), 100, reason: '高度立即到位');
    final fade = tester.widget<FadeTransition>(
      find.descendant(
        of: find.byType(Reveal),
        matching: find.byType(FadeTransition),
      ),
    );
    expect(fade.opacity.value, 1, reason: '不淡入，直接显示');

    visible.value = false;
    await tester.pump();
    expect(find.text('内容'), findsNothing, reason: '直接移出');
    expect(_revealHeight(tester), 0);

    page.value = '乙';
    await tester.pump();
    final switched = tester.widget<FadeTransition>(
      find
          .ancestor(of: find.text('内容乙'), matching: find.byType(FadeTransition))
          .first,
    );
    expect(switched.opacity.value, 1);
    expect(tester.hasRunningAnimations, isFalse);
  });

  testWidgets('FadeSwitch：换内容时旧内容立即撤下，新内容淡入；key 不变时不播放', (tester) async {
    final page = ValueNotifier('甲');
    await tester.pumpWidget(
      _host(
        ValueListenableBuilder<String>(
          valueListenable: page,
          builder: (_, name, _) =>
              FadeSwitch(child: Text('内容$name', key: ValueKey(name))),
        ),
      ),
    );
    // 最近的一层 FadeTransition（外面还有页面切换自带的）
    FadeTransition fadeOf(String text) => tester.widget<FadeTransition>(
      find
          .ancestor(of: find.text(text), matching: find.byType(FadeTransition))
          .first,
    );
    expect(fadeOf('内容甲').opacity.value, 1, reason: '第一次构建不播放');

    page.value = '乙';
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 16));
    expect(find.text('内容甲'), findsNothing, reason: '旧内容不和新内容叠在一起');
    expect(fadeOf('内容乙').opacity.value, lessThan(1));
    await tester.pumpAndSettle();
    expect(fadeOf('内容乙').opacity.value, 1);
  });

  testWidgets('Reveal(appearOnMount)：插进列表时展开出现，滚出屏幕再滚回来不重新播放', (tester) async {
    final scroll = ScrollController();
    addTearDown(scroll.dispose);
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: ListView(
            controller: scroll,
            children: [
              const Reveal(
                key: ValueKey('banner'),
                appearOnMount: true,
                child: SizedBox(height: 80, child: Text('提示条')),
              ),
              for (var i = 0; i < 60; i++)
                SizedBox(height: 100, child: Text('行 $i')),
            ],
          ),
        ),
      ),
    );
    expect(_revealHeight(tester), lessThan(80), reason: '插入时从收起状态展开');
    await tester.pumpAndSettle();
    expect(_revealHeight(tester), 80);

    scroll.jumpTo(4000);
    await tester.pump();
    scroll.jumpTo(0);
    await tester.pump();
    expect(_revealHeight(tester), 80, reason: '保持存活，滚回来时已是完整高度');
  });
}
