// 文件夹的邮件列表：下拉刷新（立即同步账户）、滚到底加载更多（本地翻完后从服务器回填更早的邮件）。
// 点草稿（草稿箱里的）进写信页接着写，其它邮件进阅读页。

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../data/repository.dart';
import '../state/app_state.dart';
import '../state/message_list_controller.dart';
import 'compose/open_compose.dart';
import 'format.dart';
import 'reader_page.dart';

class MessageListPage extends StatelessWidget {
  const MessageListPage({
    super.key,
    required this.accountId,
    required this.folderId,
    required this.title,
  });

  final int accountId;
  final int folderId;
  final String title;

  @override
  Widget build(BuildContext context) =>
      ChangeNotifierProvider<MessageListController>(
        create: (context) {
          final state = context.read<AppState>();
          return MessageListController(
            repo: state.repo,
            accountId: accountId,
            folderId: folderId,
            events: state.events,
          )..start();
        },
        child: Scaffold(
          appBar: AppBar(title: Text(title)),
          body: const _MessageList(),
          floatingActionButton: FloatingActionButton(
            tooltip: '写邮件',
            onPressed: () => openNewMail(context, accountId: accountId),
            child: const Icon(Icons.edit_outlined),
          ),
        ),
      );
}

class _MessageList extends StatefulWidget {
  const _MessageList();

  @override
  State<_MessageList> createState() => _MessageListState();
}

class _MessageListState extends State<_MessageList> {
  final _scroll = ScrollController();

  @override
  void initState() {
    super.initState();
    _scroll.addListener(_onScroll);
  }

  @override
  void dispose() {
    _scroll.dispose();
    super.dispose();
  }

  void _onScroll() {
    final pos = _scroll.position;
    if (pos.pixels >= pos.maxScrollExtent - 200) {
      context.read<MessageListController>().loadMore();
    }
  }

  @override
  Widget build(BuildContext context) {
    final controller = context.watch<MessageListController>();
    final items = controller.items;
    return RefreshIndicator(
      onRefresh: controller.refresh,
      child: ListView.separated(
        controller: _scroll,
        physics: const AlwaysScrollableScrollPhysics(),
        itemCount: items.length + 1,
        separatorBuilder: (_, _) => const Divider(height: 1),
        itemBuilder: (context, index) {
          if (index == items.length) return _Footer(controller);
          return _MessageTile(items[index]);
        },
      ),
    );
  }
}

class _Footer extends StatelessWidget {
  const _Footer(this.controller);

  final MessageListController controller;

  @override
  Widget build(BuildContext context) {
    final Widget child;
    if (controller.error != null) {
      child = Text(
        controller.error!,
        style: TextStyle(color: Theme.of(context).colorScheme.error),
      );
    } else if (controller.loadingOlder || controller.loading) {
      child = const CircularProgressIndicator();
    } else if (controller.items.isEmpty) {
      child = const Text('这个文件夹还没有邮件，下拉可以立即同步');
    } else if (controller.canLoadMore) {
      child = TextButton(
        onPressed: controller.loadMore,
        child: const Text('加载更早的邮件'),
      );
    } else {
      child = const Text('没有更早的邮件了');
    }
    return Padding(
      padding: const EdgeInsets.symmetric(vertical: 24),
      child: Center(child: child),
    );
  }
}

class _MessageTile extends StatelessWidget {
  const _MessageTile(this.message);

  final MessageItem message;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final unread = !message.seen;
    final weight = unread ? FontWeight.bold : FontWeight.normal;
    return ListTile(
      leading: unread
          ? Icon(Icons.circle, size: 10, color: theme.colorScheme.primary)
          : const SizedBox(width: 10),
      minLeadingWidth: 10,
      title: Row(
        children: [
          Expanded(
            child: Text(
              shortName(message.from),
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
              style: TextStyle(fontWeight: weight),
            ),
          ),
          if (message.flagged)
            Icon(Icons.star, size: 16, color: theme.colorScheme.tertiary),
          if (message.hasAttachments) const Icon(Icons.attach_file, size: 16),
          const SizedBox(width: 4),
          Text(listTime(message.date), style: theme.textTheme.bodySmall),
        ],
      ),
      subtitle: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(
            subjectOrPlaceholder(message.subject),
            maxLines: 1,
            overflow: TextOverflow.ellipsis,
            style: TextStyle(fontWeight: weight),
          ),
          if (message.preview.isNotEmpty)
            Text(message.preview, maxLines: 1, overflow: TextOverflow.ellipsis),
        ],
      ),
      onTap: message.isDraft
          ? () => openDraft(context, message.id)
          : () => Navigator.of(context).push(
              MaterialPageRoute<void>(
                builder: (_) => ReaderPage(messageId: message.id),
              ),
            ),
    );
  }
}
