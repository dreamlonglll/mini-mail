// 邮件服务器管理（设置 → 邮件服务器）：已配对的服务器列表 → 详情（改名、重新配对、从此服务器添加账户、移除）。
// 服务器的汇总状态（已连接、同步中、需要重新配对…）由 Rust 侧按名下账户的同步状态算好，文案与桌面端设置页一致。

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../../data/repository.dart';
import '../../state/app_state.dart';
import '../add_account_page.dart';
import '../widgets.dart';
import 'pair_form.dart';
import 'remote_account_picker.dart';

/// 汇总状态的图标
Widget serverHealthIcon(BuildContext context, ServerHealthKind health) {
  final scheme = Theme.of(context).colorScheme;
  return switch (health) {
    ServerHealthKind.connected => Icon(Icons.cloud_done, color: scheme.primary),
    ServerHealthKind.syncing => Icon(Icons.sync, color: scheme.primary),
    ServerHealthKind.idle ||
    ServerHealthKind.noAccounts => const Icon(Icons.cloud_outlined),
    ServerHealthKind.needsRepair => Icon(Icons.link_off, color: scheme.error),
    ServerHealthKind.error => Icon(Icons.cloud_off, color: scheme.error),
  };
}

bool serverHealthBad(ServerHealthKind health) =>
    health == ServerHealthKind.needsRepair || health == ServerHealthKind.error;

class ServerListPage extends StatefulWidget {
  const ServerListPage({super.key});

  @override
  State<ServerListPage> createState() => _ServerListPageState();
}

class _ServerListPageState extends State<ServerListPage> {
  @override
  void initState() {
    super.initState();
    // 进来时刷新一次汇总状态
    context.read<AppState>().reloadServers();
  }

  void _pair() => Navigator.of(context).push(
    MaterialPageRoute<void>(
      builder: (_) => const AddAccountPage(startWithServer: true),
    ),
  );

  @override
  Widget build(BuildContext context) {
    final state = context.watch<AppState>();
    final servers = state.servers;
    return GroupedPage(
      title: const Text('邮件服务器'),
      actions: [
        IconButton(
          tooltip: '连接邮件服务器',
          icon: const Icon(Icons.add_link),
          onPressed: _pair,
        ),
      ],
      body: servers.isEmpty
          ? ListView(
              children: [
                EmptyState(
                  icon: Icons.dns_outlined,
                  title: '还没有配对的邮件服务器。',
                  detail: '经自己部署的 mail-server 收发，适合网络受限时收 Gmail 等邮箱。',
                  action: FilledButton.icon(
                    onPressed: _pair,
                    icon: const Icon(Icons.add_link),
                    label: const Text('连接邮件服务器'),
                  ),
                ),
              ],
            )
          : ListView(
              children: [
                TileGroup(
                  children: [
                    for (final s in servers)
                      ListTile(
                        leading: serverHealthIcon(context, s.health),
                        title: Text(s.name),
                        subtitle: Text(
                          '${s.baseUrl}\n${s.healthLabel} · ${s.accountCount} 个账户',
                          maxLines: 2,
                          overflow: TextOverflow.ellipsis,
                        ),
                        isThreeLine: true,
                        trailing: const Icon(Icons.chevron_right),
                        onTap: () => Navigator.of(context).push(
                          MaterialPageRoute<void>(
                            builder: (_) => ServerDetailPage(serverId: s.id),
                          ),
                        ),
                      ),
                  ],
                ),
              ],
            ),
    );
  }
}

class ServerDetailPage extends StatelessWidget {
  const ServerDetailPage({super.key, required this.serverId});

  final int serverId;

  @override
  Widget build(BuildContext context) {
    final state = context.watch<AppState>();
    final server = state.serverById(serverId);
    if (server == null) {
      return Scaffold(
        appBar: AppBar(title: const Text('邮件服务器')),
        body: const Padding(
          padding: EdgeInsets.all(24),
          child: Text('未找到这台邮件服务器，可能已被移除'),
        ),
      );
    }
    final scheme = Theme.of(context).colorScheme;
    final accounts = state.accounts.where((a) => a.serverId == serverId);
    final bad = serverHealthBad(server.health);
    final needsRepair = server.health == ServerHealthKind.needsRepair;
    return GroupedPage(
      title: Text(server.name),
      body: ListView(
        children: [
          TileGroup(
            children: [
              ListTile(
                leading: serverHealthIcon(context, server.health),
                title: Text(server.healthLabel),
                subtitle: server.healthDetail == null
                    ? null
                    : Text(
                        server.healthDetail!,
                        style: bad ? TextStyle(color: scheme.error) : null,
                      ),
              ),
            ],
          ),
          TileGroup(
            children: [
              ListTile(
                title: const Text('名称'),
                subtitle: Text(server.name),
                trailing: IconButton(
                  tooltip: '重命名',
                  icon: const Icon(Icons.edit_outlined),
                  onPressed: () => _rename(context, server),
                ),
              ),
              ListTile(
                title: const Text('服务器地址'),
                subtitle: SelectableText(server.baseUrl),
              ),
              ListTile(
                title: const Text('证书'),
                subtitle: SelectableText(server.tlsPin ?? '公共 CA 证书（未固定指纹）'),
              ),
            ],
          ),
          TileGroup(
            title: '经这台服务器收发的账户（${server.accountCount}）',
            children: [
              if (server.accountCount == 0)
                const ListTile(title: Text('还没有添加账户')),
              for (final a in accounts)
                ListTile(
                  leading: InitialAvatar(name: a.label, seed: a.email),
                  title: Text(a.email),
                  subtitle: Text(statusText(a.status, relay: true)),
                ),
            ],
          ),
          Padding(
            padding: const EdgeInsets.fromLTRB(16, 4, 16, 16),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.stretch,
              children: [
                if (needsRepair)
                  FilledButton.icon(
                    onPressed: () => openRepairServer(context, serverId),
                    icon: const Icon(Icons.link),
                    label: const Text('重新配对'),
                  )
                else
                  OutlinedButton.icon(
                    onPressed: () => openRepairServer(context, serverId),
                    icon: const Icon(Icons.link),
                    label: const Text('重新配对'),
                  ),
                const SizedBox(height: 8),
                OutlinedButton.icon(
                  onPressed: () => Navigator.of(context).push(
                    MaterialPageRoute<void>(
                      builder: (_) => RemoteAccountsPage(serverId: serverId),
                    ),
                  ),
                  icon: const Icon(Icons.person_add_alt),
                  label: const Text('从此服务器添加账户'),
                ),
                const SizedBox(height: 8),
                TextButton.icon(
                  style: TextButton.styleFrom(foregroundColor: scheme.error),
                  onPressed: () => _remove(context, server),
                  icon: const Icon(Icons.delete_outline),
                  label: const Text('移除服务器…'),
                ),
              ],
            ),
          ),
        ],
      ),
    );
  }

  Future<void> _rename(BuildContext context, MailServerInfo server) async {
    final state = context.read<AppState>();
    final messenger = ScaffoldMessenger.of(context);
    final name = await showDialog<String>(
      context: context,
      builder: (_) => _RenameDialog(initial: server.name),
    );
    if (name == null || name.trim() == server.name) return;
    try {
      await state.renameServer(server.id, name);
    } catch (e) {
      messenger.showSnackBar(SnackBar(content: Text('重命名失败：${errorText(e)}')));
    }
  }

  /// 移除前二次确认：说明名下账户的本地数据会一起删除
  Future<void> _remove(BuildContext context, MailServerInfo server) async {
    final state = context.read<AppState>();
    final navigator = Navigator.of(context);
    final messenger = ScaffoldMessenger.of(context);
    final error = Theme.of(context).colorScheme.error;
    final ok = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        icon: Icon(Icons.warning_amber, color: error),
        title: Text('移除「${server.name}」？'),
        content: Text(
          '会删除名下 ${server.accountCount} 个账户在本机的文件夹、邮件和还没同步的修改，'
          '并清除本机保存的设备令牌；服务器上的邮件不受影响。以后要再用，需要重新配对。',
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(ctx, false),
            child: const Text('取消'),
          ),
          FilledButton(
            style: FilledButton.styleFrom(backgroundColor: error),
            onPressed: () => Navigator.pop(ctx, true),
            child: const Text('确认移除'),
          ),
        ],
      ),
    );
    if (ok != true) return;
    try {
      await state.removeServer(server.id);
      navigator.pop();
      messenger.showSnackBar(
        SnackBar(content: Text('已移除邮件服务器「${server.name}」')),
      );
    } catch (e) {
      messenger.showSnackBar(
        SnackBar(content: Text('移除邮件服务器失败：${errorText(e)}')),
      );
    }
  }
}

class _RenameDialog extends StatefulWidget {
  const _RenameDialog({required this.initial});

  final String initial;

  @override
  State<_RenameDialog> createState() => _RenameDialogState();
}

class _RenameDialogState extends State<_RenameDialog> {
  late final _name = TextEditingController(text: widget.initial);

  @override
  void dispose() {
    _name.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => AlertDialog(
    title: const Text('重命名服务器'),
    content: TextField(
      controller: _name,
      autofocus: true,
      decoration: const InputDecoration(labelText: '服务器名称'),
      onSubmitted: (value) => Navigator.pop(context, value),
    ),
    actions: [
      TextButton(
        onPressed: () => Navigator.pop(context),
        child: const Text('取消'),
      ),
      FilledButton(
        onPressed: () => Navigator.pop(context, _name.text),
        child: const Text('保存'),
      ),
    ],
  );
}

/// 打开重新配对页（账户列表的提示条、发信失败、服务器详情共用）
Future<void> openRepairServer(BuildContext context, int serverId) =>
    Navigator.of(context).push(
      MaterialPageRoute<void>(
        builder: (_) => RepairServerPage(serverId: serverId),
      ),
    );

/// 重新配对：设备令牌失效、证书变化或本机没有令牌时，用服务器上新生成的配对码换一个新令牌；名下账户与本地邮件都保留
class RepairServerPage extends StatelessWidget {
  const RepairServerPage({super.key, required this.serverId});

  final int serverId;

  @override
  Widget build(BuildContext context) {
    final state = context.read<AppState>();
    final server = context.select<AppState, MailServerInfo?>(
      (s) => s.serverById(serverId),
    );
    return Scaffold(
      appBar: AppBar(title: const Text('重新配对邮件服务器')),
      body: server == null
          ? const Padding(
              padding: EdgeInsets.all(24),
              child: Text('未找到这台邮件服务器，可能已被移除'),
            )
          : SingleChildScrollView(
              padding: const EdgeInsets.all(16),
              child: PairForm(
                intro:
                    '在服务器上执行 mail-server pair 生成新的配对码后填写在下面。'
                    '重新配对后，「${server.name}」名下的账户和本机已下载的邮件都会保留。',
                submitLabel: '重新配对',
                initialBaseUrl: server.baseUrl,
                initialPin: server.tlsPin,
                onSubmit: (input, deviceName) =>
                    state.repairServer(serverId, input, deviceName: deviceName),
                onPaired: (paired) {
                  ScaffoldMessenger.of(context).showSnackBar(
                    SnackBar(content: Text('已重新配对邮件服务器「${paired.name}」')),
                  );
                  Navigator.of(context).pop();
                },
              ),
            ),
    );
  }
}

/// 从已配对的服务器添加账户
class RemoteAccountsPage extends StatelessWidget {
  const RemoteAccountsPage({super.key, required this.serverId});

  final int serverId;

  @override
  Widget build(BuildContext context) {
    final server = context.select<AppState, MailServerInfo?>(
      (s) => s.serverById(serverId),
    );
    return Scaffold(
      appBar: AppBar(title: const Text('从邮件服务器添加账户')),
      body: SingleChildScrollView(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            if (server != null) ...[
              Text(server.name, style: Theme.of(context).textTheme.titleMedium),
              Text(
                server.baseUrl,
                style: Theme.of(context).textTheme.bodySmall,
              ),
              const SizedBox(height: 12),
            ],
            RemoteAccountPicker(
              serverId: serverId,
              onAdded: (added) {
                ScaffoldMessenger.of(context).showSnackBar(
                  SnackBar(
                    content: Text(
                      '已添加经服务器收发的账户：${added.map((a) => a.email).join('、')}',
                    ),
                  ),
                );
                Navigator.of(context).pop();
              },
            ),
          ],
        ),
      ),
    );
  }
}
