// 账户列表：按来源分组——「直连账户」一组，每台邮件服务器一组（组名是服务器名称，点组名进服务器详情）；
// 每个账户一张卡片：上面是名称、邮箱、同步状态，点进去是全部文件夹；下面一行直接进收件箱，显示未读数。
// 右下角写信（最常用），右上角设置，「添加账户」不常用，放在列表最后；菜单里改发件人名称与签名、看账户信息、删除账户。
//
// 经服务器的账户授权失效（设备令牌失效、证书变化）或本机没有服务器的令牌时，列表顶部给出「重新配对」提示条。
// 查到新版本时也在顶部提示（忽略的版本不提示）。
// 经服务器的账户的 IMAP / SMTP 只是服务器报的展示值，账户信息里只读显示。

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../data/repository.dart';
import '../services/app_updater.dart';
import '../state/app_state.dart';
import 'account_profile_page.dart';
import 'add_account_page.dart';
import 'folders_page.dart';
import 'message_list_page.dart';
import 'motion.dart';
import 'servers/server_pages.dart';
import 'settings_page.dart';
import 'theme.dart';
import 'update_page.dart';
import 'widgets.dart';

class AccountsPage extends StatelessWidget {
  const AccountsPage({super.key});

  @override
  Widget build(BuildContext context) {
    final state = context.watch<AppState>();
    final direct = [
      for (final a in state.accounts)
        if (a.source == AccountSourceKind.direct) a,
    ];
    // 服务器 id → 名下账户；按服务器列表的顺序分组，列表里还没有的（刚添加、服务器列表还没刷新）排在后面
    final byServer = <int, List<AccountInfo>>{};
    for (final a in state.accounts) {
      final serverId = a.serverId;
      if (a.source == AccountSourceKind.relay && serverId != null) {
        byServer.putIfAbsent(serverId, () => []).add(a);
      }
    }
    final serverIds = [
      for (final s in state.servers)
        if (byServer.containsKey(s.id)) s.id,
      for (final id in byServer.keys)
        if (state.serverById(id) == null) id,
    ];
    final grouped = serverIds.isNotEmpty;
    final repairIds = {for (final s in state.serversNeedingRepair) s.id};
    // 只关心「提示哪个版本、下载好了没有」：下载进度每变 1% 不用重建整个账户列表
    final (updateVersion, updateReady) = context
        .select<AppUpdater, (String?, bool)>(
          (u) => (u.announced?.latestVersion, u.phase == DownloadPhase.ready),
        );
    return GroupedPage(
      title: const Text('Mini Mail'),
      actions: [
        IconButton(
          tooltip: '设置',
          icon: const Icon(Icons.settings_outlined),
          onPressed: () => Navigator.of(
            context,
          ).push(MaterialPageRoute<void>(builder: (_) => const SettingsPage())),
        ),
      ],
      body: RefreshIndicator(
        onRefresh: () async {
          await state.repo.syncNow();
          await state.reloadAccounts();
        },
        child: ListView(
          physics: const AlwaysScrollableScrollPhysics(),
          padding: const EdgeInsets.only(top: 4, bottom: 88),
          children: [
            // 提示条是收信途中才发现授权失效时插进来的：展开出现、修好后收起，不把下面的账户一下顶开。
            // 每台服务器固定占一个位置（不需要时内容为 null），否则修好后整个位置被删掉，只能瞬间消失
            for (final server in state.servers)
              Reveal(
                key: ValueKey('repair-${server.id}'),
                appearOnMount: true,
                child: repairIds.contains(server.id)
                    ? _RepairBanner(server)
                    : null,
              ),
            Reveal(
              key: const ValueKey('update'),
              appearOnMount: true,
              child: updateVersion == null
                  ? null
                  : _UpdateBanner(version: updateVersion, ready: updateReady),
            ),
            if (state.loadError != null)
              ListTile(
                leading: const Icon(Icons.error_outline),
                title: Text('读取账户失败：${state.loadError}'),
              ),
            if (direct.isNotEmpty)
              TileGroup(
                title: grouped ? '直连账户' : null,
                children: _accountTiles(direct),
              ),
            for (final id in serverIds)
              _serverGroup(context, id, state.serverById(id), byServer[id]!),
            TileGroup(
              children: [
                ListTile(
                  leading: const SizedBox(width: 40, child: Icon(Icons.add)),
                  title: const Text('添加账户'),
                  onTap: () => Navigator.of(context).push(
                    MaterialPageRoute<void>(
                      builder: (_) => const AddAccountPage(),
                    ),
                  ),
                ),
              ],
            ),
          ],
        ),
      ),
      floatingActionButton: state.accounts.isEmpty
          ? null
          : ComposeButton(accountId: state.accounts.first.id),
    );
  }

  static List<Widget> _accountTiles(
    List<AccountInfo> accounts, {
    bool briefStatus = false,
  }) => [
    for (final (index, account) in accounts.indexed) ...[
      if (index > 0) const Divider(),
      _AccountTile(
        account,
        key: ValueKey(account.id),
        briefStatus: briefStatus,
      ),
    ],
  ];

  /// 服务器出问题时，名下的账户报的是同一个原因：两个以上账户原因都一样时返回它，在组里只写一次
  static String? _sharedFailure(List<AccountInfo> accounts) {
    if (accounts.length < 2) return null;
    final first = accounts.first.status;
    if (!_failed(first)) return null;
    return accounts.every((a) => a.status == first) ? first.detail : null;
  }

  /// 一台服务器名下的账户，点组名进服务器详情
  Widget _serverGroup(
    BuildContext context,
    int serverId,
    MailServerInfo? server,
    List<AccountInfo> accounts,
  ) {
    final theme = Theme.of(context);
    final scheme = theme.colorScheme;
    final failure = _sharedFailure(accounts);
    return TileGroup(
      title: server?.name ?? '服务器 $serverId',
      trailing: server == null
          ? null
          : Row(
              mainAxisSize: MainAxisSize.min,
              children: [
                Text(
                  server.healthLabel,
                  style: theme.textTheme.bodySmall?.copyWith(
                    color: serverHealthBad(server.health)
                        ? scheme.error
                        : scheme.onSurfaceVariant,
                  ),
                ),
                const SizedBox(width: 4),
                Icon(
                  Icons.chevron_right,
                  size: 18,
                  color: scheme.onSurfaceVariant,
                ),
              ],
            ),
      onTitleTap: server == null
          ? null
          : () => Navigator.of(context).push(
              MaterialPageRoute<void>(
                builder: (_) => ServerDetailPage(serverId: serverId),
              ),
            ),
      children: [
        // 连上、断开时出现或消失：展开收起，不把下面的账户一下顶开
        Reveal(
          child: failure == null
              ? null
              : Padding(
                  padding: const EdgeInsets.fromLTRB(16, 14, 16, 2),
                  child: Row(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      SizedBox(
                        width: 40,
                        child: Icon(
                          Icons.cloud_off,
                          size: 20,
                          color: scheme.error,
                        ),
                      ),
                      const SizedBox(width: 16),
                      Expanded(
                        child: Text(
                          failure,
                          style: theme.textTheme.bodyMedium?.copyWith(
                            color: scheme.error,
                          ),
                        ),
                      ),
                    ],
                  ),
                ),
        ),
        ..._accountTiles(accounts, briefStatus: failure != null),
      ],
    );
  }
}

bool _failed(AccountStatus status) =>
    status.kind == SyncStateKind.error ||
    status.kind == SyncStateKind.authFailed;

/// 某台服务器要重新配对的提示条
class _RepairBanner extends StatelessWidget {
  const _RepairBanner(this.server);

  final MailServerInfo server;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final scheme = theme.colorScheme;
    // 内核的文案已写明是哪台服务器、出了什么事，放在标题下面单独一段，不和标题拼成一句
    final detail = server.healthDetail;
    return Card(
      color: scheme.errorContainer,
      margin: const EdgeInsets.fromLTRB(kPageGutter, 0, kPageGutter, 12),
      shape: RoundedRectangleBorder(
        borderRadius: BorderRadius.circular(kGroupRadius),
      ),
      // 账户先报授权失效、提示条先出现，服务器的详情稍后才到：补上说明文字时平滑长高，不让下面的账户一下跳开
      child: AnimatedSize(
        duration: Motion.reduced(context) ? Duration.zero : Motion.enter,
        curve: Motion.curve,
        alignment: Alignment.topCenter,
        child: Padding(
          padding: const EdgeInsets.fromLTRB(12, 12, 8, 4),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Row(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Icon(Icons.link_off, color: scheme.onErrorContainer),
                  const SizedBox(width: 8),
                  Expanded(
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        Text(
                          '邮件服务器「${server.name}」需要重新配对',
                          style: TextStyle(color: scheme.onErrorContainer),
                        ),
                        if (detail != null && detail.isNotEmpty) ...[
                          const SizedBox(height: 4),
                          Text(
                            detail,
                            style: theme.textTheme.bodySmall?.copyWith(
                              color: scheme.onErrorContainer,
                            ),
                          ),
                        ],
                      ],
                    ),
                  ),
                ],
              ),
              Align(
                alignment: Alignment.centerRight,
                child: TextButton(
                  onPressed: () => openRepairServer(context, server.id),
                  child: const Text('重新配对'),
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }
}

/// 有新版本的提示条
class _UpdateBanner extends StatelessWidget {
  const _UpdateBanner({required this.version, required this.ready});

  final String version;

  /// 安装包已经下载好
  final bool ready;

  @override
  Widget build(BuildContext context) {
    final scheme = Theme.of(context).colorScheme;
    return Card(
      color: scheme.secondaryContainer,
      margin: const EdgeInsets.fromLTRB(kPageGutter, 0, kPageGutter, 12),
      shape: RoundedRectangleBorder(
        borderRadius: BorderRadius.circular(kGroupRadius),
      ),
      child: Padding(
        padding: const EdgeInsets.fromLTRB(16, 4, 8, 4),
        child: Row(
          children: [
            Icon(
              Icons.system_update_outlined,
              color: scheme.onSecondaryContainer,
            ),
            const SizedBox(width: 8),
            Expanded(
              child: Text(
                ready ? '新版本 $version 已下载好' : '发现新版本 $version',
                style: TextStyle(color: scheme.onSecondaryContainer),
              ),
            ),
            if (!ready)
              TextButton(
                onPressed: context.read<AppUpdater>().ignore,
                child: const Text('忽略'),
              ),
            TextButton(
              onPressed: () => Navigator.of(context).push(
                MaterialPageRoute<void>(builder: (_) => const UpdatePage()),
              ),
              child: Text(ready ? '去安装' : '查看'),
            ),
          ],
        ),
      ),
    );
  }
}

class _AccountTile extends StatelessWidget {
  const _AccountTile(this.account, {super.key, this.briefStatus = false});

  final AccountInfo account;

  /// 出错的原因已经写在这一组的顶部：这里只写短状态
  final bool briefStatus;

  bool get _relay => account.source == AccountSourceKind.relay;

  @override
  Widget build(BuildContext context) {
    final status = account.status;
    final failed = _failed(status);
    final scheme = Theme.of(context).colorScheme;
    final repair = _relay && status.kind == SyncStateKind.authFailed;
    final inbox = context.select<AppState, FolderInfo?>(
      (s) => s.inboxOf(account.id),
    );
    return Column(
      children: [
        _account(context, status, failed: failed, repair: repair),
        // 刚添加的账户要等文件夹同步下来才有收件箱：展开出现
        Reveal(child: inbox == null ? null : _inboxRow(context, scheme, inbox)),
      ],
    );
  }

  /// 直接进收件箱，不用先进文件夹列表
  Widget _inboxRow(
    BuildContext context,
    ColorScheme scheme,
    FolderInfo inbox,
  ) => ListTile(
    dense: true,
    leading: SizedBox(
      width: 40,
      child: Icon(
        Icons.inbox_outlined,
        color: inbox.unread > 0 ? scheme.primary : null,
      ),
    ),
    title: Text(
      inbox.name,
      style: Theme.of(context).textTheme.bodyLarge
          ?.copyWith(fontWeight: inbox.unread > 0 ? FontWeight.w600 : null),
    ),
    trailing: inbox.unread > 0 ? UnreadCount(inbox.unread) : null,
    onTap: () => Navigator.of(context).push(
      MaterialPageRoute<void>(
        builder: (_) => MessageListPage(
          accountId: account.id,
          folderId: inbox.id,
          title: inbox.name,
        ),
      ),
    ),
  );

  Widget _account(
    BuildContext context,
    AccountStatus status, {
    required bool failed,
    required bool repair,
  }) {
    final scheme = Theme.of(context).colorScheme;
    return ListTile(
      contentPadding: const EdgeInsetsDirectional.only(start: 16, end: 4),
      leading: _StatusAvatar(account),
      title: Text(account.label, maxLines: 1, overflow: TextOverflow.ellipsis),
      // 邮箱和状态各占各的行：邮箱再长也不会把状态挤掉；出错时只有那句标红，邮箱不跟着变红
      subtitle: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(account.email, maxLines: 1, overflow: TextOverflow.ellipsis),
          // 出错时的文案（如「连不上邮件服务器…稍后会自动重试」）要能看全，最多放宽到 4 行
          Text(
            briefStatus
                ? repair
                      ? '需要重新配对'
                      : '连不上服务器'
                : statusText(status, relay: _relay),
            maxLines: failed ? 4 : 1,
            overflow: TextOverflow.ellipsis,
            style: failed ? TextStyle(color: scheme.error) : null,
          ),
        ],
      ),
      isThreeLine: true,
      trailing: PopupMenuButton<String>(
        tooltip: '更多',
        onSelected: (value) {
          switch (value) {
            case 'profile':
              Navigator.of(context).push(
                MaterialPageRoute<void>(
                  builder: (_) => AccountProfilePage(accountId: account.id),
                ),
              );
            case 'info':
              _showInfo(context);
            case 'repair':
              openRepairServer(context, account.serverId!);
            case 'remove':
              _confirmRemove(context);
          }
        },
        itemBuilder: (_) => [
          if (repair) const PopupMenuItem(value: 'repair', child: Text('重新配对')),
          const PopupMenuItem(value: 'profile', child: Text('发件人与签名')),
          const PopupMenuItem(value: 'info', child: Text('账户信息')),
          const PopupMenuItem(value: 'remove', child: Text('删除账户')),
        ],
      ),
      onTap: () => Navigator.of(context).push(
        MaterialPageRoute<void>(
          builder: (_) => FoldersPage(accountId: account.id),
        ),
      ),
    );
  }

  /// 账户信息：经服务器的账户的收发信服务器由服务器管理，只读显示
  void _showInfo(BuildContext context) {
    final server = account.serverId == null
        ? null
        : context.read<AppState>().serverById(account.serverId!);
    showDialog<void>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: Text(account.email),
        content: Column(
          mainAxisSize: MainAxisSize.min,
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Text('发件人名称：${account.displayName}'),
            const SizedBox(height: 8),
            Text(
              _relay
                  ? '收发方式：经邮件服务器「${server?.name ?? account.serverId}」'
                  : '收发方式：直连',
            ),
            const SizedBox(height: 8),
            Text('收信（IMAP）：${account.imapHost}'),
            Text('发信（SMTP）：${account.smtpHost}'),
            if (_relay) ...[
              const SizedBox(height: 8),
              Text(
                '收发都由邮件服务器完成，以上服务器地址只是服务器报告的信息，不能在本机修改；'
                '本机也不保存这个邮箱的密码。',
                style: Theme.of(ctx).textTheme.bodySmall,
              ),
            ],
          ],
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(ctx),
            child: const Text('关闭'),
          ),
        ],
      ),
    );
  }

  Future<void> _confirmRemove(BuildContext context) async {
    final state = context.read<AppState>();
    final messenger = ScaffoldMessenger.of(context);
    final ok = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('删除账户'),
        content: Text('删除 ${account.email} 及其在本机缓存的邮件？服务器上的邮件不受影响。'),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(ctx, false),
            child: const Text('取消'),
          ),
          FilledButton(
            onPressed: () => Navigator.pop(ctx, true),
            child: const Text('删除'),
          ),
        ],
      ),
    );
    if (ok != true) return;
    try {
      await state.removeAccount(account.id);
      messenger.showSnackBar(const SnackBar(content: Text('已删除账户')));
    } catch (e) {
      messenger.showSnackBar(SnackBar(content: Text('删除失败：${errorText(e)}')));
    }
  }
}

/// 账户头像，右下角的圆点是同步状态：正常绿、同步中蓝、出错红、空闲灰（旁边有文字说明，不只靠颜色）
class _StatusAvatar extends StatelessWidget {
  const _StatusAvatar(this.account);

  final AccountInfo account;

  @override
  Widget build(BuildContext context) {
    final scheme = Theme.of(context).colorScheme;
    final color = switch (account.status.kind) {
      SyncStateKind.listening => const Color(0xFF2E9E5B),
      SyncStateKind.syncing => scheme.primary,
      SyncStateKind.error || SyncStateKind.authFailed => scheme.error,
      SyncStateKind.idle => scheme.outline,
    };
    return Stack(
      clipBehavior: Clip.none,
      children: [
        InitialAvatar(name: account.label, seed: account.email),
        Positioned(
          right: -1,
          bottom: -1,
          child: AnimatedContainer(
            duration: Motion.reduced(context) ? Duration.zero : Motion.feedback,
            width: 13,
            height: 13,
            decoration: BoxDecoration(
              color: color,
              shape: BoxShape.circle,
              border: Border.all(color: scheme.groupedCard, width: 2),
            ),
          ),
        ),
      ],
    );
  }
}
