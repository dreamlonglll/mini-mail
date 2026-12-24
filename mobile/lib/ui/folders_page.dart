// 一个账户的文件夹：标准文件夹（收件箱在前）一组，自己建的一组，都按侧栏顺序，显示未读数；下拉刷新立即同步账户；
// 收到这个账户的 FoldersUpdated / MessagesUpdated 就重读（未读数会变）。

import 'dart:async';

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../data/repository.dart';
import '../state/app_state.dart';
import 'message_list_page.dart';
import 'widgets.dart';

class FoldersPage extends StatefulWidget {
  const FoldersPage({super.key, required this.accountId});

  final int accountId;

  @override
  State<FoldersPage> createState() => _FoldersPageState();
}

class _FoldersPageState extends State<FoldersPage> {
  List<FolderInfo> _folders = const [];
  bool _loading = true;
  String? _error;
  StreamSubscription<MailEvent>? _subscription;

  @override
  void initState() {
    super.initState();
    final state = context.read<AppState>();
    _subscription = state.events.listen((event) {
      if (event.accountId != widget.accountId) return;
      if (event.kind == MailEventKind.foldersUpdated ||
          event.kind == MailEventKind.messagesUpdated) {
        _reload();
      }
    });
    _reload();
  }

  @override
  void dispose() {
    _subscription?.cancel();
    super.dispose();
  }

  Future<void> _reload() async {
    final repo = context.read<AppState>().repo;
    try {
      final folders = await repo.listFolders(widget.accountId);
      if (!mounted) return;
      setState(() {
        _folders = folders;
        _error = null;
        _loading = false;
      });
    } catch (e) {
      if (!mounted) return;
      setState(() {
        _error = errorText(e);
        _loading = false;
      });
    }
  }

  @override
  Widget build(BuildContext context) {
    final state = context.watch<AppState>();
    final account = state.accountById(widget.accountId);
    // 侧栏顺序里标准文件夹都在前面；从第一个自建文件夹起归到另一组（它下面的层级也跟着）
    final split = _folders.indexWhere((f) => f.role == FolderRoleKind.other);
    final standard = split < 0 ? _folders : _folders.sublist(0, split);
    final custom = split < 0 ? const <FolderInfo>[] : _folders.sublist(split);
    return GroupedPage(
      title: Text(account?.label ?? '文件夹'),
      floatingActionButton: ComposeButton(accountId: widget.accountId),
      body: RefreshIndicator(
        onRefresh: () async {
          await state.repo.syncNow(widget.accountId);
          await _reload();
        },
        child: _loading
            ? const DelayedSpinner()
            : ListView(
                physics: const AlwaysScrollableScrollPhysics(),
                padding: const EdgeInsets.only(bottom: 88),
                children: [
                  if (account != null) _accountStatus(context, account),
                  if (_error != null)
                    ListTile(
                      leading: const Icon(Icons.error_outline),
                      title: Text(_error!),
                    ),
                  if (_folders.isEmpty && _error == null)
                    const EmptyState(
                      icon: Icons.folder_outlined,
                      title: '还没有文件夹',
                      detail: '第一次同步完成后会出现在这里，下拉可以立即同步',
                    ),
                  if (standard.isNotEmpty)
                    TileGroup(
                      children: [for (final f in standard) _FolderTile(f)],
                    ),
                  if (custom.isNotEmpty)
                    TileGroup(
                      title: '其他文件夹',
                      children: [for (final f in custom) _FolderTile(f)],
                    ),
                ],
              ),
      ),
    );
  }

  Widget _accountStatus(BuildContext context, AccountInfo account) {
    final theme = Theme.of(context);
    final scheme = theme.colorScheme;
    final failed =
        account.status.kind == SyncStateKind.error ||
        account.status.kind == SyncStateKind.authFailed;
    return Padding(
      padding: const EdgeInsets.fromLTRB(28, 0, 28, 12),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(account.email, style: theme.textTheme.bodyMedium),
          const SizedBox(height: 2),
          Text(
            statusText(
              account.status,
              relay: account.source == AccountSourceKind.relay,
            ),
            style: theme.textTheme.bodySmall?.copyWith(
              color: failed ? scheme.error : scheme.onSurfaceVariant,
            ),
          ),
        ],
      ),
    );
  }
}

IconData folderIcon(FolderRoleKind role) => switch (role) {
  FolderRoleKind.inbox => Icons.inbox_outlined,
  FolderRoleKind.sent => Icons.send_outlined,
  FolderRoleKind.drafts => Icons.drafts_outlined,
  FolderRoleKind.trash => Icons.delete_outline,
  FolderRoleKind.junk => Icons.report_outlined,
  FolderRoleKind.archive => Icons.archive_outlined,
  FolderRoleKind.flagged => Icons.star_outline,
  FolderRoleKind.all => Icons.all_inbox_outlined,
  FolderRoleKind.important => Icons.label_important_outline,
  FolderRoleKind.other => Icons.folder_outlined,
};

class _FolderTile extends StatelessWidget {
  const _FolderTile(this.folder);

  final FolderInfo folder;

  @override
  Widget build(BuildContext context) => ListTile(
    contentPadding: EdgeInsetsDirectional.only(
      start: 16.0 + 16.0 * folder.depth,
      end: 16,
    ),
    enabled: folder.selectable,
    leading: Icon(folderIcon(folder.role)),
    title: Text(
      folder.name,
      style: folder.unread > 0
          ? const TextStyle(fontWeight: FontWeight.w600)
          : null,
    ),
    trailing: folder.unread > 0 ? UnreadCount(folder.unread) : null,
    onTap: () => Navigator.of(context).push(
      MaterialPageRoute<void>(
        builder: (_) => MessageListPage(
          accountId: folder.accountId,
          folderId: folder.id,
          title: folder.name,
        ),
      ),
    ),
  );
}
