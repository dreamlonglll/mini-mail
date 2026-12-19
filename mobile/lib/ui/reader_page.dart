// 阅读页：打开时与桌面端一致——未读的标为已读，本地没有正文就请求下载，等 BodyReady / BodyFailed 事件。
// 正文先只显示纯文本（只有 HTML 的邮件由 Rust 侧转成纯文本）。
//
// TODO(HTML 正文)：用 WebView 显示 HTML（禁用 JS、默认拦截远程图片、外链打开前二次确认，与桌面端约束一致），
// 数据已经在 [BodyInfo.html] 里。

import 'dart:async';

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../data/repository.dart';
import '../state/app_state.dart';
import 'format.dart';

class ReaderPage extends StatefulWidget {
  const ReaderPage({super.key, required this.messageId});

  final int messageId;

  @override
  State<ReaderPage> createState() => _ReaderPageState();
}

class _ReaderPageState extends State<ReaderPage> {
  MessageDetail? _detail;
  BodyInfo? _body;
  bool _loading = true;
  bool _bodyLoading = false;
  String? _error;
  String? _bodyError;
  StreamSubscription<MailEvent>? _subscription;

  MailRepository get _repo => context.read<AppState>().repo;

  @override
  void initState() {
    super.initState();
    _subscription = context.read<AppState>().events.listen(_onEvent);
    _open();
  }

  @override
  void dispose() {
    _subscription?.cancel();
    super.dispose();
  }

  Future<void> _open() async {
    try {
      final opened = await _repo.openMessage(widget.messageId);
      if (!mounted) return;
      setState(() {
        _detail = opened.detail;
        // BodyReady 可能比这里先到（已经读到正文），不要用空值盖掉
        _body = opened.body ?? _body;
        _bodyLoading =
            _body == null && _bodyError == null && opened.bodyRequested;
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

  void _onEvent(MailEvent event) {
    if (event.messageId != widget.messageId) return;
    if (event.kind == MailEventKind.bodyReady) {
      _loadBody();
    } else if (event.kind == MailEventKind.bodyFailed) {
      setState(() {
        _bodyLoading = false;
        _bodyError = event.error ?? '未知错误';
      });
    }
  }

  Future<void> _loadBody() async {
    try {
      final body = await _repo.getBody(widget.messageId);
      if (!mounted) return;
      setState(() {
        _body = body;
        _bodyLoading = false;
        _bodyError = null;
      });
    } catch (e) {
      if (!mounted) return;
      setState(() {
        _bodyLoading = false;
        _bodyError = errorText(e);
      });
    }
  }

  Future<void> _retryBody() async {
    setState(() {
      _bodyError = null;
      _bodyLoading = true;
    });
    try {
      await _repo.fetchBody(widget.messageId);
    } catch (e) {
      if (!mounted) return;
      setState(() {
        _bodyLoading = false;
        _bodyError = errorText(e);
      });
    }
  }

  Future<void> _refreshDetail() async {
    final detail = await _repo.getMessage(widget.messageId);
    if (mounted && detail != null) setState(() => _detail = detail);
  }

  Future<void> _run(Future<void> Function() action, String failPrefix) async {
    final messenger = ScaffoldMessenger.of(context);
    try {
      await action();
    } catch (e) {
      messenger.showSnackBar(
        SnackBar(content: Text('$failPrefix：${errorText(e)}')),
      );
    }
  }

  Future<void> _toggleFlag() => _run(() async {
    await _repo.setFlagged(widget.messageId, !_detail!.item.flagged);
    await _refreshDetail();
  }, '修改星标失败');

  Future<void> _markUnread() => _run(() async {
    await _repo.setSeen(widget.messageId, false);
    if (mounted) Navigator.of(context).pop();
  }, '标为未读失败');

  Future<void> _delete() async {
    final detail = _detail!;
    if (detail.deleteIsPermanent) {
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
              onPressed: () => Navigator.pop(ctx, true),
              child: const Text('删除'),
            ),
          ],
        ),
      );
      if (ok != true || !mounted) return;
    }
    final navigator = Navigator.of(context);
    final messenger = ScaffoldMessenger.of(context);
    await _run(() async {
      final permanent = await _repo.deleteMessage(widget.messageId);
      messenger.showSnackBar(
        SnackBar(content: Text(permanent ? '已彻底删除' : '已移至「已删除」')),
      );
      navigator.pop();
    }, '删除失败');
  }

  Future<void> _move() async {
    final detail = _detail!;
    final navigator = Navigator.of(context);
    final messenger = ScaffoldMessenger.of(context);
    final folders = await _repo.listFolders(detail.item.accountId);
    if (!mounted) return;
    final targets = folders
        .where((f) => f.selectable && f.id != detail.item.folderId)
        .toList();
    final dest = await showModalBottomSheet<FolderInfo>(
      context: context,
      builder: (ctx) => SafeArea(
        child: ListView(
          shrinkWrap: true,
          children: [
            const ListTile(title: Text('移动到')),
            for (final f in targets)
              ListTile(title: Text(f.name), onTap: () => Navigator.pop(ctx, f)),
          ],
        ),
      ),
    );
    if (dest == null) return;
    await _run(() async {
      await _repo.moveMessage(widget.messageId, dest.id);
      messenger.showSnackBar(SnackBar(content: Text('已移动到「${dest.name}」')));
      navigator.pop();
    }, '移动失败');
  }

  @override
  Widget build(BuildContext context) {
    final detail = _detail;
    return Scaffold(
      appBar: AppBar(
        actions: detail == null
            ? null
            : [
                IconButton(
                  tooltip: detail.item.flagged ? '取消星标' : '加星标',
                  icon: Icon(
                    detail.item.flagged ? Icons.star : Icons.star_border,
                  ),
                  onPressed: _toggleFlag,
                ),
                IconButton(
                  tooltip: '删除',
                  icon: const Icon(Icons.delete_outline),
                  onPressed: _delete,
                ),
                PopupMenuButton<String>(
                  tooltip: '更多',
                  onSelected: (value) {
                    if (value == 'unread') _markUnread();
                    if (value == 'move') _move();
                  },
                  itemBuilder: (_) => const [
                    PopupMenuItem(value: 'unread', child: Text('标为未读')),
                    PopupMenuItem(value: 'move', child: Text('移动到…')),
                  ],
                ),
              ],
      ),
      body: _loading
          ? const Center(child: CircularProgressIndicator())
          : _error != null
          ? Center(child: Text(_error!))
          : _content(context, detail!),
    );
  }

  Widget _content(BuildContext context, MessageDetail detail) {
    final theme = Theme.of(context);
    final item = detail.item;
    return ListView(
      padding: const EdgeInsets.all(16),
      children: [
        SelectableText(
          subjectOrPlaceholder(item.subject),
          style: theme.textTheme.titleLarge,
        ),
        const SizedBox(height: 12),
        Text(item.from == null ? '（未知发件人）' : fullAddress(item.from!)),
        if (detail.to.isNotEmpty)
          Text(
            '收件人：${detail.to.map(fullAddress).join('，')}',
            style: theme.textTheme.bodySmall,
          ),
        if (detail.cc.isNotEmpty)
          Text(
            '抄送：${detail.cc.map(fullAddress).join('，')}',
            style: theme.textTheme.bodySmall,
          ),
        Text(fullTime(item.date), style: theme.textTheme.bodySmall),
        if (detail.senderAuthFailed) ...[
          const SizedBox(height: 8),
          Text(
            '注意：发件人身份验证未通过，可能是冒充的邮件。',
            style: TextStyle(color: theme.colorScheme.error),
          ),
        ],
        const Divider(height: 32),
        _bodyView(context),
      ],
    );
  }

  Widget _bodyView(BuildContext context) {
    final body = _body;
    if (body != null) {
      return Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          SelectableText(body.text.isEmpty ? '（没有正文）' : body.text),
          if (body.attachments.any((a) => !a.inline)) ...[
            const Divider(height: 32),
            Text('附件', style: Theme.of(context).textTheme.titleSmall),
            for (final att in body.attachments.where((a) => !a.inline))
              ListTile(
                dense: true,
                contentPadding: EdgeInsets.zero,
                leading: const Icon(Icons.attach_file),
                title: Text(att.filename),
                subtitle: Text('${att.mimeType} · ${_size(att.size)}'),
              ),
          ],
        ],
      );
    }
    if (_bodyError != null) {
      return Column(
        children: [
          Text(
            '正文下载失败：$_bodyError',
            style: TextStyle(color: Theme.of(context).colorScheme.error),
          ),
          const SizedBox(height: 8),
          OutlinedButton(onPressed: _retryBody, child: const Text('重试下载')),
        ],
      );
    }
    if (_bodyLoading) {
      return const Row(
        children: [
          SizedBox.square(
            dimension: 18,
            child: CircularProgressIndicator(strokeWidth: 2),
          ),
          SizedBox(width: 12),
          Text('正在从服务器下载正文…'),
        ],
      );
    }
    return OutlinedButton(onPressed: _retryBody, child: const Text('下载正文'));
  }
}

String _size(int bytes) {
  if (bytes < 1024) return '$bytes B';
  if (bytes < 1024 * 1024) return '${(bytes / 1024).toStringAsFixed(1)} KB';
  return '${(bytes / 1024 / 1024).toStringAsFixed(1)} MB';
}
