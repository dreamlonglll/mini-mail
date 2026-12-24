// 全 App 的外观：Material 3，跟随系统深浅色。各页面不再各自写圆角、描边、字重，统一从这里来。

import 'package:material_ui/material_ui.dart';

/// 品牌蓝，与桌面端、启动图标同色
const Color _seed = Color(0xFF2F6FED);

/// 星标的黄色，深浅色底上都看得清
const Color kStarColor = Color(0xFFE8A317);

/// 圆角：卡片与分组 16，输入框、提示条 12
const double kGroupRadius = 16;
const double kFieldRadius = 12;

/// 分组卡片到屏幕边缘的距离
const double kPageGutter = 12;

ThemeData buildTheme(Brightness brightness) {
  final dark = brightness == Brightness.dark;
  var scheme = ColorScheme.fromSeed(seedColor: _seed, brightness: brightness);
  // 默认算法把主色压得偏灰。浅色下直接用品牌蓝（白字对比度 4.6:1）；深色下保留算法给的浅蓝，深底上更易读。
  // 浅色的页面底色用纯白，不用算法给的淡蓝白：HTML 正文是白底，底色不一样就像页面中间贴了一条白带
  if (!dark) scheme = scheme.copyWith(primary: _seed, surface: Colors.white);
  final base = ThemeData(colorScheme: scheme);
  final text = _textTheme(base.textTheme);
  return base.copyWith(
    textTheme: text,
    // 不在这里设形状：会连 Card.outlined 的描边一起盖掉
    cardTheme: const CardThemeData(elevation: 0),
    dividerTheme: DividerThemeData(
      color: scheme.outlineVariant.withValues(alpha: 0.6),
      thickness: 1,
      space: 1,
    ),
    inputDecorationTheme: InputDecorationThemeData(
      border: OutlineInputBorder(
        borderRadius: BorderRadius.circular(kFieldRadius),
      ),
    ),
    // 悬浮在内容和底部操作栏之上，不把写邮件按钮顶来顶去
    snackBarTheme: SnackBarThemeData(
      behavior: SnackBarBehavior.floating,
      shape: RoundedRectangleBorder(
        borderRadius: BorderRadius.circular(kFieldRadius),
      ),
    ),
    floatingActionButtonTheme: FloatingActionButtonThemeData(
      backgroundColor: scheme.primary,
      foregroundColor: scheme.onPrimary,
    ),
  );
}

/// Material 默认给正文加了字距（为拉丁文小字号设计），中文会显得松散，邮箱地址也被拉长：一律去掉。
/// 标题加重一档，和正文拉开层次
TextTheme _textTheme(TextTheme t) {
  TextStyle? tight(TextStyle? s, [FontWeight? weight]) =>
      s?.copyWith(letterSpacing: 0, fontWeight: weight);
  return t.copyWith(
    headlineSmall: tight(t.headlineSmall, FontWeight.w600),
    titleLarge: tight(t.titleLarge, FontWeight.w600),
    titleMedium: tight(t.titleMedium, FontWeight.w600),
    titleSmall: tight(t.titleSmall, FontWeight.w600),
    bodyLarge: tight(t.bodyLarge),
    bodyMedium: tight(t.bodyMedium),
    bodySmall: tight(t.bodySmall),
    labelLarge: tight(t.labelLarge),
    labelMedium: tight(t.labelMedium),
    labelSmall: tight(t.labelSmall),
  );
}

/// 分组页面（账户、文件夹、设置、服务器）的底色与卡片色：卡片总比底色亮一档，深浅色都成立
extension GroupedColors on ColorScheme {
  Color get groupedBackground =>
      brightness == Brightness.dark ? surface : surfaceContainer;

  Color get groupedCard =>
      brightness == Brightness.dark ? surfaceContainer : surfaceContainerLowest;
}
