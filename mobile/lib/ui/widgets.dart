// 各页面共用的小部件：分组页面与分组卡片、头像、未读数、空状态、延迟出现的转圈、写邮件按钮。

import 'dart:async';

import 'package:material_ui/material_ui.dart';

import 'compose/open_compose.dart';
import 'motion.dart';
import 'theme.dart';

/// 分组页面的骨架：底色与标题栏同色，内容放在 [TileGroup] 卡片里
class GroupedPage extends StatelessWidget {
  const GroupedPage({
    super.key,
    required this.title,
    required this.body,
    this.actions,
    this.floatingActionButton,
  });

  final Widget title;
  final List<Widget>? actions;
  final Widget body;
  final Widget? floatingActionButton;

  @override
  Widget build(BuildContext context) {
    final scheme = Theme.of(context).colorScheme;
    return Scaffold(
      backgroundColor: scheme.groupedBackground,
      appBar: AppBar(
        title: title,
        actions: actions,
        backgroundColor: scheme.groupedBackground,
      ),
      body: body,
      floatingActionButton: floatingActionButton,
    );
  }
}

/// 一组设置项 / 账户 / 文件夹：可选的组名，下面是一张圆角卡片
class TileGroup extends StatelessWidget {
  const TileGroup({
    super.key,
    this.title,
    this.trailing,
    this.onTitleTap,
    required this.children,
  });

  final String? title;
  final Widget? trailing;
  final VoidCallback? onTitleTap;
  final List<Widget> children;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final scheme = theme.colorScheme;
    final title = this.title;
    return Padding(
      padding: const EdgeInsets.fromLTRB(kPageGutter, 0, kPageGutter, 12),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          if (title != null)
            InkWell(
              onTap: onTitleTap,
              borderRadius: BorderRadius.circular(kFieldRadius),
              child: Padding(
                padding: const EdgeInsets.fromLTRB(16, 10, 8, 8),
                child: Row(
                  children: [
                    Expanded(
                      child: Text(
                        title,
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: theme.textTheme.titleSmall?.copyWith(
                          color: scheme.onSurfaceVariant,
                        ),
                      ),
                    ),
                    ?trailing,
                  ],
                ),
              ),
            ),
          Material(
            color: scheme.groupedCard,
            borderRadius: BorderRadius.circular(kGroupRadius),
            clipBehavior: Clip.antiAlias,
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: children,
            ),
          ),
        ],
      ),
    );
  }
}

/// 首字母头像：颜色由 [seed]（邮箱地址）决定，同一个人在哪里都是同一个颜色，扫一眼列表就能认出来
class InitialAvatar extends StatelessWidget {
  const InitialAvatar({
    super.key,
    required this.name,
    required this.seed,
    this.radius = 20,
  });

  final String name;
  final String seed;
  final double radius;

  /// 不用 `String.hashCode`：它不保证每次启动都一样，颜色会跟着变
  static double _hue(String seed) {
    var hash = 0;
    for (final unit in seed.trim().toLowerCase().codeUnits) {
      hash = (hash * 31 + unit) & 0x3fffffff;
    }
    return (hash % 360).toDouble();
  }

  @override
  Widget build(BuildContext context) {
    final dark = Theme.of(context).brightness == Brightness.dark;
    final hue = _hue(seed);
    final trimmed = name.trim();
    return CircleAvatar(
      radius: radius,
      backgroundColor: HSLColor.fromAHSL(
        1,
        hue,
        dark ? 0.30 : 0.60,
        dark ? 0.28 : 0.89,
      ).toColor(),
      foregroundColor: HSLColor.fromAHSL(
        1,
        hue,
        dark ? 0.60 : 0.55,
        dark ? 0.86 : 0.30,
      ).toColor(),
      child: Text(
        trimmed.isEmpty ? '?' : trimmed.characters.first.toUpperCase(),
        style: TextStyle(fontSize: radius * 0.85, fontWeight: FontWeight.w600),
      ),
    );
  }
}

/// 附件类型的图标
IconData attachmentIcon(String mimeType) {
  final type = mimeType.toLowerCase();
  if (type.startsWith('image/')) return Icons.image_outlined;
  if (type.startsWith('video/')) return Icons.movie_outlined;
  if (type.startsWith('audio/')) return Icons.audio_file_outlined;
  if (type.contains('pdf')) return Icons.picture_as_pdf_outlined;
  if (type.contains('zip') || type.contains('compressed')) {
    return Icons.folder_zip_outlined;
  }
  if (type.startsWith('text/') || type.contains('word')) {
    return Icons.description_outlined;
  }
  return Icons.attach_file;
}

/// 未读数。用主色的浅底，不用红色：未读不是出错
class UnreadCount extends StatelessWidget {
  const UnreadCount(this.count, {super.key});

  final int count;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final scheme = theme.colorScheme;
    return Container(
      constraints: const BoxConstraints(minWidth: 24),
      padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 2),
      decoration: ShapeDecoration(
        color: scheme.primaryContainer,
        shape: const StadiumBorder(),
      ),
      child: Text(
        count > 999 ? '999+' : '$count',
        semanticsLabel: '$count 封未读',
        textAlign: TextAlign.center,
        style: theme.textTheme.labelMedium?.copyWith(
          color: scheme.onPrimaryContainer,
          fontWeight: FontWeight.w600,
          fontFeatures: const [FontFeature.tabularFigures()],
        ),
      ),
    );
  }
}

/// 没有内容时的说明：图标、一句话、下一步怎么做
class EmptyState extends StatelessWidget {
  const EmptyState({
    super.key,
    required this.icon,
    required this.title,
    this.detail,
    this.action,
  });

  final IconData icon;
  final String title;
  final String? detail;
  final Widget? action;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final scheme = theme.colorScheme;
    return Padding(
      padding: const EdgeInsets.symmetric(horizontal: 32, vertical: 48),
      child: Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          CircleAvatar(
            radius: 36,
            backgroundColor: scheme.surfaceContainerHigh,
            child: Icon(icon, size: 32, color: scheme.onSurfaceVariant),
          ),
          const SizedBox(height: 16),
          Text(
            title,
            textAlign: TextAlign.center,
            style: theme.textTheme.titleMedium,
          ),
          if (detail != null) ...[
            const SizedBox(height: 4),
            Text(
              detail!,
              textAlign: TextAlign.center,
              style: theme.textTheme.bodyMedium?.copyWith(
                color: scheme.onSurfaceVariant,
              ),
            ),
          ],
          if (action != null) ...[const SizedBox(height: 20), action!],
        ],
      ),
    );
  }
}

/// 等一会儿还没好才淡入的转圈。本地库通常几毫秒就读完，立即显示转圈只会每次打开都闪一下
class DelayedSpinner extends StatefulWidget {
  const DelayedSpinner({super.key});

  @override
  State<DelayedSpinner> createState() => _DelayedSpinnerState();
}

class _DelayedSpinnerState extends State<DelayedSpinner> {
  late final Timer _timer;
  bool _visible = false;

  @override
  void initState() {
    super.initState();
    _timer = Timer(
      const Duration(milliseconds: 300),
      () => setState(() => _visible = true),
    );
  }

  @override
  void dispose() {
    _timer.cancel();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => Center(
    child: FadeSwitch(
      child: _visible
          ? const CircularProgressIndicator(key: ValueKey('spinner'))
          : const SizedBox.shrink(key: ValueKey('waiting')),
    ),
  );
}

/// 写邮件按钮。账户、文件夹、邮件列表三级页面都在同一个位置，进出页面时（同一个 Hero 标签）停在原处不动
class ComposeButton extends StatelessWidget {
  const ComposeButton({super.key, required this.accountId});

  final int accountId;

  @override
  Widget build(BuildContext context) => FloatingActionButton(
    tooltip: '写邮件',
    onPressed: () => openNewMail(context, accountId: accountId),
    child: const Icon(Icons.edit_outlined),
  );
}
