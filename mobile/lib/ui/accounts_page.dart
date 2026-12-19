// 账户列表：每个账户一行（名称、邮箱、同步状态），点进去是文件夹；右上角写信；菜单里删除账户。
// 以后加「经服务器」账户：同一个列表里按来源显示标记，服务器管理入口放在 AppBar 的菜单里。

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../data/repository.dart';
import '../state/app_state.dart';
import 'add_account_page.dart';
import 'compose_page.dart';
import 'folders_page.dart';

class AccountsPage extends StatelessWidget {
  const AccountsPage({super.key});

  @override
  Widget build(BuildContext context) {
    final state = context.watch<AppState>();
    return Scaffold(
      appBar: AppBar(
        title: const Text('Mini Mail'),
        actions: [
          IconButton(
            tooltip: '写邮件',
            icon: const Icon(Icons.edit_outlined),
            onPressed: state.accounts.isEmpty
                ? null
                : () => Navigator.of(context).push(
                    MaterialPageRoute<void>(
                      builder: (_) => ComposePage(
                        initialAccountId: state.accounts.first.id,
                      ),
                    ),
                  ),
          ),
        ],
      ),
      body: RefreshIndicator(
        onRefresh: () async {
          await state.repo.syncNow();
          await state.reloadAccounts();
        },
        child: ListView(
          physics: const AlwaysScrollableScrollPhysics(),
          children: [
            if (state.loadError != null)
              ListTile(
                leading: const Icon(Icons.error_outline),
                title: Text('读取账户失败：${state.loadError}'),
              ),
            for (final account in state.accounts) _AccountTile(account),
          ],
        ),
      ),
      floatingActionButton: FloatingActionButton.extended(
        onPressed: () => Navigator.of(
          context,
        ).push(MaterialPageRoute<void>(builder: (_) => const AddAccountPage())),
        icon: const Icon(Icons.add),
        label: const Text('添加账户'),
      ),
    );
  }
}

class _AccountTile extends StatelessWidget {
  const _AccountTile(this.account);

  final AccountInfo account;

  @override
  Widget build(BuildContext context) {
    final status = account.status;
    final failed =
        status.kind == SyncStateKind.error ||
        status.kind == SyncStateKind.authFailed;
    final scheme = Theme.of(context).colorScheme;
    return ListTile(
      leading: CircleAvatar(
        child: Text(
          account.label.isEmpty ? '?' : account.label.characters.first,
        ),
      ),
      title: Text(account.label),
      subtitle: Text(
        '${account.email}\n${statusText(status)}',
        maxLines: 2,
        overflow: TextOverflow.ellipsis,
        style: failed ? TextStyle(color: scheme.error) : null,
      ),
      isThreeLine: true,
      trailing: PopupMenuButton<String>(
        tooltip: '更多',
        onSelected: (value) {
          if (value == 'remove') _confirmRemove(context);
        },
        itemBuilder: (_) => const [
          PopupMenuItem(value: 'remove', child: Text('删除账户')),
        ],
      ),
      onTap: () => Navigator.of(context).push(
        MaterialPageRoute<void>(
          builder: (_) => FoldersPage(accountId: account.id),
        ),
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
