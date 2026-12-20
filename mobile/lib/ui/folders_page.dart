// 一个账户的文件夹：按侧栏顺序（收件箱在前），显示未读数；下拉刷新立即同步账户；
// 收到这个账户的 FoldersUpdated / MessagesUpdated 就重读（未读数会变）。

import 'dart:async';

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../data/repository.dart';
import '../state/app_state.dart';
import 'compose_page.dart';
import 'message_list_page.dart';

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
    return Scaffold(
      appBar: AppBar(
        title: Text(account?.label ?? '文件夹'),
        actions: [
          IconButton(
            tooltip: '写邮件',
            icon: const Icon(Icons.edit_outlined),
            onPressed: () => Navigator.of(context).push(
              MaterialPageRoute<void>(
                builder: (_) => ComposePage(initialAccountId: widget.accountId),
              ),
            ),
          ),
        ],
      ),
      body: RefreshIndicator(
        onRefresh: () async {
          await state.repo.syncNow(widget.accountId);
          await _reload();
        },
        child: _loading
            ? ListView(children: const [LinearProgressIndicator()])
            : ListView(
                physics: const AlwaysScrollableScrollPhysics(),
                children: [
                  if (account != null)
                    ListTile(
                      dense: true,
                      title: Text(account.email),
                      subtitle: Text(
                        statusText(
                          account.status,
                          relay: account.source == AccountSourceKind.relay,
                        ),
                      ),
                    ),
                  if (_error != null)
                    ListTile(
                      leading: const Icon(Icons.error_outline),
                      title: Text(_error!),
                    ),
                  for (final folder in _folders) _FolderTile(folder),
                ],
              ),
      ),
    );
  }
}

IconData _folderIcon(FolderRoleKind role) => switch (role) {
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
    leading: Icon(_folderIcon(folder.role)),
    title: Text(folder.name),
    trailing: folder.unread > 0 ? Badge(label: Text('${folder.unread}')) : null,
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
