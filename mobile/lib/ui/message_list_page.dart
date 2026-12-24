// 文件夹的邮件列表：按日期分组，下拉刷新（立即同步账户）、滚到底加载更多（本地翻完后从服务器回填更早的邮件）。
// 点草稿（草稿箱里的）进写信页接着写，其它邮件进阅读页。
//
// 右滑标为已读 / 未读，左滑删除（ui/swipe_actions.dart）。删除先从列表收起，几秒内可以在底部提示条撤销，之后才真正删
// （services/pending_deletes.dart）；已经在「已删除」里的邮件再删就是彻底删除，先弹确认，不走撤销。草稿不能滑动：
// 草稿的删除在写信页里（「丢弃草稿」）。
//
// 动效：列表本身没有入场动画（一天看几十次）；滑动跟手，撤销后那封邮件展开回到原处，未读圆点淡入淡出。

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../data/repository.dart';
import '../services/outbox.dart';
import '../services/pending_deletes.dart';
import '../state/app_state.dart';
import '../state/message_list_controller.dart';
import 'compose/open_compose.dart';
import 'format.dart';
import 'motion.dart';
import 'reader_page.dart';
import 'swipe_actions.dart';
import 'theme.dart';
import 'widgets.dart';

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
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final email = context.select<AppState, String?>(
      (s) => s.accountById(accountId)?.email,
    );
    return ChangeNotifierProvider<MessageListController>(
      create: (context) {
        final state = context.read<AppState>();
        return MessageListController(
          repo: state.repo,
          accountId: accountId,
          folderId: folderId,
          events: state.events,
          pendingDeletes: context.read<PendingDeletes>(),
        )..start();
      },
      child: Scaffold(
        appBar: AppBar(
          // 从账户页可以直接进收件箱：标题下写明是哪个账户的
          title: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              // 两行标题比单行的小一号，系统字体调大时也放得进标题栏
              Text(
                title,
                style: theme.textTheme.titleLarge?.copyWith(
                  fontSize: 18,
                  height: 1.2,
                ),
              ),
              if (email != null)
                Text(
                  email,
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: theme.textTheme.bodySmall?.copyWith(
                    color: theme.colorScheme.onSurfaceVariant,
                  ),
                ),
            ],
          ),
        ),
        body: const _MessageList(),
        floatingActionButton: ComposeButton(accountId: accountId),
      ),
    );
  }
}

class _MessageList extends StatefulWidget {
  const _MessageList();

  @override
  State<_MessageList> createState() => _MessageListState();
}

class _MessageListState extends State<_MessageList> {
  final _scroll = ScrollController();

  /// 刚撤销删除的邮件：回到列表时展开出现
  int? _restoredId;

  /// 用户已确认要彻底删除、还在收起的邮件
  final Set<int> _permanent = {};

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
    // 提前一屏左右开始加载，正常滑动时看不到底部的转圈
    if (pos.pixels >= pos.maxScrollExtent - 600) {
      context.read<MessageListController>().loadMore();
    }
  }

  // ---- 滑动操作 ----

  Future<void> _toggleSeen(MessageItem message) async {
    final messenger = ScaffoldMessenger.of(context);
    try {
      await context.read<AppState>().repo.setSeen(message.id, !message.seen);
    } catch (e) {
      messenger.showSnackBar(
        SnackBar(
          content: Text('${message.seen ? '标为未读' : '标为已读'}失败：${errorText(e)}'),
        ),
      );
    }
  }

  /// 收起这一行之前：会彻底删除的先确认。读不到详情（邮件刚被别处删掉）时照常往下走，由删除那一步报告
  Future<bool> _confirmDelete(MessageItem message) async {
    final detail = await context.read<AppState>().repo.getMessage(message.id);
    if (detail == null || !detail.deleteIsPermanent) return true;
    if (!mounted) return false;
    final ok = await confirmPermanentDelete(context);
    if (ok) _permanent.add(message.id);
    return ok;
  }

  SwipeActions _swipeable(
    BuildContext context,
    MessageItem message,
    Widget child,
  ) {
    final scheme = Theme.of(context).colorScheme;
    // 收起动画播完时页面可能已经关了，要用到的都先取好
    final deletes = context.read<PendingDeletes>();
    final outbox = context.read<Outbox>();
    final messenger = ScaffoldMessenger.of(context);
    void onFailed(String error) =>
        messenger.showSnackBar(SnackBar(content: Text('删除失败：$error')));

    Future<void> delete() async {
      if (_permanent.remove(message.id)) {
        if (await deletes.deleteNow(message.id, onFailed: onFailed)) {
          messenger.showSnackBar(const SnackBar(content: Text('已彻底删除')));
        }
        return;
      }
      deletes.schedule(message.id, onFailed: onFailed);
      // 马上显示，不排在别的提示后面，撤销只有几秒；正在等撤销发送的那条除外，不能把它挤掉
      if (!outbox.waiting) messenger.clearSnackBars();
      messenger.showSnackBar(
        SnackBar(
          content: const Text('已移至「已删除」'),
          duration: PendingDeletes.undoWindow,
          persist: false,
          action: SnackBarAction(
            label: '撤销',
            onPressed: () {
              if (!deletes.undo(message.id)) {
                messenger.showSnackBar(
                  const SnackBar(content: Text('已经删除，可以在「已删除」里找到')),
                );
              } else if (mounted) {
                setState(() => _restoredId = message.id);
              }
            },
          ),
        ),
      );
    }

    return SwipeActions(
      startAction: SwipeAction(
        icon: message.seen
            ? Icons.mark_email_unread_outlined
            : Icons.mark_email_read_outlined,
        label: message.seen ? '标为未读' : '标为已读',
        background: scheme.primary,
        foreground: scheme.onPrimary,
        onTriggered: () => _toggleSeen(message),
      ),
      endAction: SwipeAction(
        icon: Icons.delete_outline,
        label: '删除',
        background: scheme.error,
        foreground: scheme.onError,
        removes: true,
        confirm: () => _confirmDelete(message),
        onTriggered: delete,
      ),
      child: child,
    );
  }

  // ---- 界面 ----

  @override
  Widget build(BuildContext context) {
    final controller = context.watch<MessageListController>();
    final now = DateTime.now();
    // 日期分组的小标题和邮件排成一列
    final rows = <Object>[];
    for (final message in controller.items) {
      final group = dateGroup(message.date, now: now);
      if (rows.isEmpty ||
          group != dateGroup((rows.last as MessageItem).date, now: now)) {
        rows.add(group);
      }
      rows.add(message);
    }
    return RefreshIndicator(
      onRefresh: controller.refresh,
      child: ListView.builder(
        controller: _scroll,
        physics: const AlwaysScrollableScrollPhysics(),
        // 给写邮件按钮留出位置，最后一封不会被挡住
        padding: const EdgeInsets.only(bottom: 88),
        itemCount: rows.length + 1,
        // 新邮件插到前面时，按 id 找回原来的行：正在滑动的那一行不会跳回去
        findChildIndexCallback: (key) {
          final id = (key as ValueKey<int>).value;
          final index = rows.indexWhere((r) => r is MessageItem && r.id == id);
          return index < 0 ? null : index;
        },
        itemBuilder: (context, index) {
          if (index == rows.length) return _Footer(controller);
          final row = rows[index];
          if (row is! MessageItem) {
            return _DateHeader(row as String);
          }
          Widget tile = _MessageTile(row);
          if (!row.isDraft) tile = _swipeable(context, row, tile);
          return KeyedSubtree(
            key: ValueKey(row.id),
            child: Reveal(appearOnMount: row.id == _restoredId, child: tile),
          );
        },
      ),
    );
  }
}

/// 彻底删除前的确认（列表与阅读页共用）
Future<bool> confirmPermanentDelete(BuildContext context) async {
  final scheme = Theme.of(context).colorScheme;
  final ok = await showDialog<bool>(
    context: context,
    builder: (ctx) => AlertDialog(
      title: const Text('彻底删除'),
      content: const Text('这封邮件将被彻底删除，无法恢复。'),
      actions: [
        TextButton(
          onPressed: () => Navigator.pop(ctx, false),
          child: const Text('取消'),
        ),
        FilledButton(
          style: FilledButton.styleFrom(
            backgroundColor: scheme.error,
            foregroundColor: scheme.onError,
          ),
          onPressed: () => Navigator.pop(ctx, true),
          child: const Text('删除'),
        ),
      ],
    ),
  );
  return ok ?? false;
}

class _DateHeader extends StatelessWidget {
  const _DateHeader(this.text);

  final String text;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Padding(
      padding: const EdgeInsets.fromLTRB(20, 16, 16, 6),
      child: Text(
        text,
        style: theme.textTheme.titleSmall?.copyWith(
          color: theme.colorScheme.onSurfaceVariant,
        ),
      ),
    );
  }
}

class _Footer extends StatelessWidget {
  const _Footer(this.controller);

  final MessageListController controller;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    // 第一页还没读出来：通常几毫秒的事，不急着显示转圈
    if (!controller.loaded) {
      return const Padding(
        padding: EdgeInsets.only(top: 96),
        child: DelayedSpinner(),
      );
    }
    final Widget child;
    if (controller.error != null) {
      child = Text(
        controller.error!,
        textAlign: TextAlign.center,
        style: TextStyle(color: theme.colorScheme.error),
      );
    } else if (controller.loadingOlder) {
      child = const SizedBox.square(
        dimension: 24,
        child: CircularProgressIndicator(strokeWidth: 2.5),
      );
    } else if (controller.items.isEmpty) {
      return const EmptyState(
        icon: Icons.inbox_outlined,
        title: '这个文件夹还没有邮件',
        detail: '下拉可以立即同步',
      );
    } else if (controller.canLoadMore) {
      child = TextButton(
        onPressed: controller.loadMore,
        child: const Text('加载更早的邮件'),
      );
    } else {
      child = Text(
        '没有更早的邮件了',
        style: theme.textTheme.bodySmall?.copyWith(
          color: theme.colorScheme.onSurfaceVariant,
        ),
      );
    }
    return Padding(
      padding: const EdgeInsets.symmetric(horizontal: 24, vertical: 24),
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
    final scheme = theme.colorScheme;
    final unread = !message.seen;
    final weight = unread ? FontWeight.w600 : FontWeight.normal;
    final muted = scheme.onSurfaceVariant;
    final name = shortName(message.from);
    // 不透明的底色：滑动时盖住下面露出来的操作
    return Material(
      color: scheme.surface,
      child: InkWell(
        onTap: message.isDraft
            ? () => openDraft(context, message.id)
            : () => Navigator.of(context).push(
                MaterialPageRoute<void>(
                  builder: (_) => ReaderPage(messageId: message.id),
                ),
              ),
        child: Padding(
          padding: const EdgeInsets.fromLTRB(0, 10, 16, 10),
          child: Row(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              // 未读圆点在头像左边的空隙里，已读时位置照样留着
              SizedBox(
                width: 20,
                height: 40,
                child: Center(
                  child: AnimatedOpacity(
                    opacity: unread ? 1 : 0,
                    duration: Motion.reduced(context)
                        ? Duration.zero
                        : Motion.feedback,
                    child: CircleAvatar(
                      radius: 4,
                      backgroundColor: scheme.primary,
                    ),
                  ),
                ),
              ),
              InitialAvatar(name: name, seed: message.from?.email ?? ''),
              const SizedBox(width: 12),
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Row(
                      children: [
                        Expanded(
                          child: Text(
                            name,
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                            style: theme.textTheme.bodyLarge?.copyWith(
                              fontWeight: weight,
                            ),
                          ),
                        ),
                        const SizedBox(width: 8),
                        Text(
                          listTime(message.date),
                          style: theme.textTheme.bodySmall?.copyWith(
                            color: unread ? scheme.primary : muted,
                            fontWeight: weight,
                          ),
                        ),
                      ],
                    ),
                    const SizedBox(height: 1),
                    Row(
                      children: [
                        Expanded(
                          child: Text(
                            subjectOrPlaceholder(message.subject),
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                            style: theme.textTheme.bodyMedium?.copyWith(
                              fontWeight: weight,
                            ),
                          ),
                        ),
                        if (message.hasAttachments) ...[
                          const SizedBox(width: 4),
                          Icon(Icons.attach_file, size: 16, color: muted),
                        ],
                        if (message.flagged) ...[
                          const SizedBox(width: 4),
                          const Icon(
                            Icons.star_rounded,
                            size: 18,
                            color: kStarColor,
                          ),
                        ],
                      ],
                    ),
                    if (message.preview.isNotEmpty)
                      Text(
                        message.preview,
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: theme.textTheme.bodyMedium?.copyWith(
                          color: muted,
                        ),
                      ),
                  ],
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }
}
