// 软件更新：检查结果、新版本的更新说明，下载（可取消）与安装。状态在 services/app_updater.dart，
// 离开这一页下载照常进行，回来接着看。
//
// 下载完成时如果还停在这一页、App 在前台，直接打开系统安装界面（装不装仍由用户在系统界面里决定）；
// 否则留在「可以安装」，由用户点「安装」。

import 'dart:async';

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../data/repository.dart';
import '../platform/device_services.dart';
import '../services/app_updater.dart';
import 'format.dart';
import 'motion.dart';

class UpdatePage extends StatefulWidget {
  const UpdatePage({super.key});

  @override
  State<UpdatePage> createState() => _UpdatePageState();
}

class _UpdatePageState extends State<UpdatePage> {
  @override
  void initState() {
    super.initState();
    // 还不知道有没有新版本：打开就查。等这一帧画完，不在构建过程中通知
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted) return;
      final updater = context.read<AppUpdater>();
      if (updater.available == null) unawaited(updater.check());
    });
  }

  Future<void> _download() async {
    final updater = context.read<AppUpdater>();
    final ready = await updater.download();
    if (!ready || !mounted) return;
    final lifecycle = WidgetsBinding.instance.lifecycleState;
    final visible =
        ModalRoute.of(context)?.isCurrent == true &&
        (lifecycle == null || lifecycle == AppLifecycleState.resumed);
    if (visible) await updater.install();
  }

  Future<void> _openReleases() async {
    final messenger = ScaffoldMessenger.of(context);
    final ok = await context.read<DeviceServices>().openExternalUrl(
      kReleasesUrl,
    );
    if (!ok) {
      messenger.showSnackBar(const SnackBar(content: Text('没有能打开网页的应用')));
    }
  }

  Future<void> _ignore(UpdateCheck update) async {
    final messenger = ScaffoldMessenger.of(context);
    final navigator = Navigator.of(context);
    await context.read<AppUpdater>().ignore();
    if (!mounted) return;
    navigator.pop();
    messenger.showSnackBar(
      SnackBar(content: Text('不再提醒 ${update.latestVersion}，有更新的版本时会再提醒')),
    );
  }

  @override
  Widget build(BuildContext context) {
    final updater = context.watch<AppUpdater>();
    final update = updater.available;
    return Scaffold(
      appBar: AppBar(
        title: const Text('软件更新'),
        actions: [
          IconButton(
            tooltip: '在浏览器中查看发布页',
            icon: const Icon(Icons.open_in_new),
            onPressed: _openReleases,
          ),
        ],
      ),
      body: SizedBox.expand(
        child: FadeSwitch(
          child: update != null
              ? _UpdateNotes(
                  key: ValueKey('update-${update.latestVersion}'),
                  update: update,
                )
              : _CheckStatus(
                  key: ValueKey(
                    updater.checking
                        ? 'checking'
                        : updater.checkError == null
                        ? 'latest'
                        : 'error',
                  ),
                  updater: updater,
                ),
        ),
      ),
      bottomNavigationBar: update == null
          ? null
          : _UpdateActions(
              updater: updater,
              update: update,
              onDownload: _download,
              onIgnore: () => _ignore(update),
              onOpenReleases: _openReleases,
            ),
    );
  }
}

/// 没有新版本可显示时：正在检查 / 已是最新 / 检查失败
class _CheckStatus extends StatelessWidget {
  const _CheckStatus({super.key, required this.updater});

  final AppUpdater updater;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final error = updater.checkError;
    final current = Text(
      '当前版本 ${updater.version}',
      style: theme.textTheme.bodyMedium?.copyWith(
        color: theme.colorScheme.onSurfaceVariant,
      ),
    );
    return Center(
      child: SingleChildScrollView(
        padding: const EdgeInsets.all(32),
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            if (updater.checking) ...[
              const CircularProgressIndicator(),
              const SizedBox(height: 24),
              Text('正在检查更新…', style: theme.textTheme.titleMedium),
              const SizedBox(height: 8),
              current,
            ] else ...[
              Icon(
                error == null ? Icons.check_circle_outline : Icons.cloud_off,
                size: 48,
                color: error == null
                    ? theme.colorScheme.primary
                    : theme.colorScheme.error,
              ),
              const SizedBox(height: 16),
              Text(
                error ?? '已是最新版本',
                textAlign: TextAlign.center,
                style: theme.textTheme.titleMedium,
              ),
              const SizedBox(height: 8),
              current,
              const SizedBox(height: 24),
              OutlinedButton(
                onPressed: updater.check,
                child: Text(error == null ? '再检查一次' : '重试'),
              ),
            ],
          ],
        ),
      ),
    );
  }
}

/// 新版本与更新说明
class _UpdateNotes extends StatelessWidget {
  const _UpdateNotes({super.key, required this.update});

  final UpdateCheck update;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return ListView(
      padding: const EdgeInsets.fromLTRB(16, 16, 16, 24),
      children: [
        Text(
          '发现新版本 ${update.latestVersion}',
          style: theme.textTheme.headlineSmall,
        ),
        const SizedBox(height: 4),
        Text(
          '发布于 ${update.publishedAt}，当前版本 ${update.currentVersion}',
          style: theme.textTheme.bodySmall,
        ),
        const SizedBox(height: 16),
        for (final line in update.notes.split('\n')) _noteLine(theme, line),
      ],
    );
  }

  /// 更新说明已由 Rust 侧整理成三种行：`## ` 小标题、`- ` 列表项、普通段落
  Widget _noteLine(ThemeData theme, String line) {
    if (line.startsWith('## ')) {
      return Padding(
        padding: const EdgeInsets.only(top: 12, bottom: 8),
        child: Text(
          line.substring(3),
          style: theme.textTheme.titleSmall?.copyWith(
            color: theme.colorScheme.primary,
          ),
        ),
      );
    }
    final item = line.startsWith('- ');
    return Padding(
      padding: const EdgeInsets.only(bottom: 8),
      child: item
          ? Row(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text('•  ', style: theme.textTheme.bodyMedium),
                Expanded(
                  child: Text(
                    line.substring(2),
                    style: theme.textTheme.bodyMedium,
                  ),
                ),
              ],
            )
          : Text(line, style: theme.textTheme.bodyMedium),
    );
  }
}

/// 底部操作区：进度或失败原因，加上当前能做的操作
class _UpdateActions extends StatelessWidget {
  const _UpdateActions({
    required this.updater,
    required this.update,
    required this.onDownload,
    required this.onIgnore,
    required this.onOpenReleases,
  });

  final AppUpdater updater;
  final UpdateCheck update;
  final VoidCallback onDownload;
  final VoidCallback onIgnore;
  final VoidCallback onOpenReleases;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Material(
      color: theme.colorScheme.surfaceContainer,
      child: SafeArea(
        top: false,
        child: Padding(
          padding: const EdgeInsets.fromLTRB(16, 12, 16, 12),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              Reveal(child: _status(theme)),
              OverflowBar(
                alignment: MainAxisAlignment.end,
                overflowAlignment: OverflowBarAlignment.end,
                spacing: 8,
                children: _buttons(),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget? _status(ThemeData theme) {
    final style = theme.textTheme.bodyMedium;
    switch (updater.phase) {
      case DownloadPhase.none:
        if (update.size != null) return null;
        return _padded(Text('这个版本没有适合这台手机的安装包，可以到发布页看看。', style: style));
      case DownloadPhase.downloading:
        final total = updater.total;
        final value = total > 0 ? updater.received / total : null;
        return _padded(
          Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(
                value == null
                    ? '正在下载…'
                    : '正在下载 ${(value * 100).floor()}%'
                          '（${sizeText(updater.received)} / ${sizeText(total)}）',
                // 数字等宽：百分比变化时后面的字不左右抖
                style: style?.copyWith(
                  fontFeatures: const [FontFeature.tabularFigures()],
                ),
              ),
              const SizedBox(height: 8),
              LinearProgressIndicator(value: value),
            ],
          ),
        );
      case DownloadPhase.verifying:
        return _padded(
          Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text('正在校验安装包…', style: style),
              const SizedBox(height: 8),
              const LinearProgressIndicator(),
            ],
          ),
        );
      case DownloadPhase.ready:
        return _padded(
          Text('安装包已下载并通过校验。第一次安装时，系统会要求允许 Mini Mail 安装应用。', style: style),
        );
      case DownloadPhase.failed:
        return _padded(
          Text(
            updater.downloadError ?? '下载失败',
            style: style?.copyWith(color: theme.colorScheme.error),
          ),
        );
    }
  }

  Widget _padded(Widget child) =>
      Padding(padding: const EdgeInsets.only(bottom: 12), child: child);

  List<Widget> _buttons() {
    if (updater.busy) {
      return [
        TextButton(
          onPressed: updater.phase == DownloadPhase.downloading
              ? updater.cancelDownload
              : null,
          child: const Text('取消下载'),
        ),
      ];
    }
    if (updater.phase == DownloadPhase.ready) {
      return [
        FilledButton(onPressed: updater.install, child: const Text('安装')),
      ];
    }
    final size = update.size;
    return [
      if (!updater.ignored)
        TextButton(onPressed: onIgnore, child: const Text('忽略此版本')),
      if (size == null)
        FilledButton(onPressed: onOpenReleases, child: const Text('打开发布页'))
      else
        FilledButton(
          onPressed: onDownload,
          child: Text(
            updater.phase == DownloadPhase.failed
                ? '重试'
                : update.downloaded
                ? '安装更新'
                : '下载更新（${sizeText(size)}）',
          ),
        ),
    ];
  }
}
