// 设置：邮件服务器管理入口、后台收信（开关与间隔）、新邮件通知权限、撤销发送的等待时间、检查更新。
//
// 后台收信由系统的 WorkManager 安排，间隔是「大约」：省电模式、待机分组和部分国产系统的后台限制都会推迟或不执行。
// 设置存在本机（shared_preferences），不进邮件库；改了立即重新登记后台任务。

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../services/app_updater.dart';
import '../services/outbox.dart';
import '../services/sync_coordinator.dart';
import '../services/sync_settings.dart';
import '../state/app_state.dart';
import 'motion.dart';
import 'servers/server_pages.dart';
import 'update_page.dart';
import 'widgets.dart';

class SettingsPage extends StatefulWidget {
  const SettingsPage({super.key});

  @override
  State<SettingsPage> createState() => _SettingsPageState();
}

class _SettingsPageState extends State<SettingsPage> {
  /// 系统设置里是否允许发通知；没有通知能力（测试）时为 null
  bool? _notificationsEnabled;

  @override
  void initState() {
    super.initState();
    _refreshNotifications();
  }

  Future<void> _refreshNotifications() async {
    final enabled = await context
        .read<SyncCoordinator>()
        .notificationsEnabled();
    if (mounted) setState(() => _notificationsEnabled = enabled);
  }

  Future<void> _enableNotifications() async {
    await context.read<SyncCoordinator>().enableNotifications();
    await _refreshNotifications();
  }

  /// 平分一行的选项：系统字体调大放不下时整体缩小，不折行
  static Widget _segmentLabel(String text) =>
      FittedBox(fit: BoxFit.scaleDown, child: Text(text, maxLines: 1));

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final sync = context.watch<SyncCoordinator>();
    final servers = context.select<AppState, int>((s) => s.servers.length);
    final settings = sync.settings;
    final notifications = _notificationsEnabled;
    final outbox = context.watch<Outbox>();
    final updater = context.watch<AppUpdater>();
    final update = updater.available;
    final muted = theme.textTheme.bodySmall?.copyWith(
      color: theme.colorScheme.onSurfaceVariant,
    );
    return GroupedPage(
      title: const Text('设置'),
      body: ListView(
        padding: const EdgeInsets.only(bottom: 16),
        children: [
          TileGroup(
            title: '账户',
            children: [
              ListTile(
                leading: const Icon(Icons.dns_outlined),
                title: const Text('邮件服务器'),
                subtitle: Text(
                  servers == 0 ? '经自己部署的 mail-server 收发' : '已配对 $servers 台',
                ),
                trailing: const Icon(Icons.chevron_right),
                onTap: () => Navigator.of(context).push(
                  MaterialPageRoute<void>(
                    builder: (_) => const ServerListPage(),
                  ),
                ),
              ),
            ],
          ),
          TileGroup(
            title: '收信',
            children: [
              SwitchListTile(
                secondary: const Icon(Icons.schedule),
                title: const Text('后台收信'),
                subtitle: const Text('App 不在前台时也定时检查新邮件，有新邮件时通知'),
                value: settings.enabled,
                onChanged: (value) =>
                    sync.updateSettings(settings.copyWith(enabled: value)),
              ),
              Reveal(
                child: settings.enabled
                    ? Padding(
                        padding: const EdgeInsets.fromLTRB(16, 4, 16, 12),
                        child: Column(
                          crossAxisAlignment: CrossAxisAlignment.start,
                          children: [
                            Text('检查间隔', style: theme.textTheme.bodyMedium),
                            const SizedBox(height: 8),
                            SegmentedButton<int>(
                              expandedInsets: EdgeInsets.zero,
                              showSelectedIcon: false,
                              segments: [
                                for (final minutes in kBackgroundIntervals)
                                  ButtonSegment(
                                    value: minutes,
                                    label: _segmentLabel(
                                      intervalLabel(minutes),
                                    ),
                                  ),
                              ],
                              selected: {settings.intervalMinutes},
                              onSelectionChanged: (value) =>
                                  sync.updateSettings(
                                    settings.copyWith(
                                      intervalMinutes: value.first,
                                    ),
                                  ),
                            ),
                            const SizedBox(height: 8),
                            Text(
                              '实际间隔由系统安排，可能更长。部分手机需要在系统设置里允许 Mini Mail 自启动、'
                              '后台运行或关闭电池优化，后台收信才能按时执行。',
                              style: muted,
                            ),
                          ],
                        ),
                      )
                    : null,
              ),
              if (notifications != null)
                ListTile(
                  leading: Icon(
                    notifications
                        ? Icons.notifications_active_outlined
                        : Icons.notifications_off_outlined,
                  ),
                  title: const Text('新邮件通知'),
                  subtitle: Text(
                    notifications ? '已允许' : '系统设置里没有允许 Mini Mail 发通知',
                  ),
                  trailing: notifications
                      ? null
                      : TextButton(
                          onPressed: _enableNotifications,
                          child: const Text('去开启'),
                        ),
                ),
            ],
          ),
          TileGroup(
            title: '写信',
            children: [
              Padding(
                padding: const EdgeInsets.all(16),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text('撤销发送', style: theme.textTheme.bodyLarge),
                    const SizedBox(height: 4),
                    Text(
                      '点「发送」后先等一会儿再发出，这段时间里可以在底部提示条点「撤销」，回到写信页接着改。',
                      style: muted,
                    ),
                    const SizedBox(height: 12),
                    SegmentedButton<int>(
                      expandedInsets: EdgeInsets.zero,
                      // 五个选项平分一行：两边留白收窄，「10 秒」不折行
                      style: SegmentedButton.styleFrom(
                        padding: const EdgeInsets.symmetric(horizontal: 4),
                      ),
                      showSelectedIcon: false,
                      segments: [
                        for (final seconds in kUndoSendOptions)
                          ButtonSegment(
                            value: seconds,
                            label: _segmentLabel(undoSendLabel(seconds)),
                          ),
                      ],
                      selected: {outbox.undoSeconds},
                      onSelectionChanged: (value) =>
                          outbox.setUndoSeconds(value.first),
                    ),
                  ],
                ),
              ),
            ],
          ),
          TileGroup(
            title: '关于',
            children: [
              ListTile(
                leading: const Icon(Icons.system_update_outlined),
                title: const Text('检查更新'),
                subtitle: Text(
                  update == null
                      ? '当前版本 ${updater.version}'
                      : '发现新版本 ${update.latestVersion}（当前 ${updater.version}）',
                ),
                trailing: const Icon(Icons.chevron_right),
                onTap: () => Navigator.of(context).push(
                  MaterialPageRoute<void>(builder: (_) => const UpdatePage()),
                ),
              ),
            ],
          ),
        ],
      ),
    );
  }
}
