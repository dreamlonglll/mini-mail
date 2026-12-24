// 阅读页：打开时与桌面端一致——未读的标为已读，本地没有正文就请求下载，等 BodyReady / BodyFailed 事件。
//
// 正文：有 HTML 时用 WebView 显示 Rust 侧整理好的文档（CSP 禁止脚本、框架、表单，远程图片默认拦截，`cid:` 内嵌图片，
// 链接改写成序号），WebView 禁用 JavaScript、拦下全部导航。点链接：先经 Rust 的反钓鱼检查（mail-core `inspect_link`），
// 再弹二次确认显示真实地址，确认后才用系统浏览器打开（`mailto:` 打开写信页）。纯文本邮件（或选了「显示纯文本」）照旧显示文字。
//
// 远程图片：默认拦截并提示「已拦截 N 个远程图片」，可以只对本封显示，或「始终信任该发件人」（写入与桌面端共用的信任列表；
// 与桌面端一样，只有通过 DMARC / DKIM 对齐认证的邮件才按信任列表自动显示）。经服务器收发的账户放行后，图片由 Rust 经
// 邮件服务器的图片代理下载并内嵌（WebView 仍不直连图床）：先显示正文，再换成带图片的版本。
//
// 附件：点击后二次确认（危险类型醒目警告，安装包直接拒绝），确认后由 Rust 把附件写到缓存目录（文件名已消毒），
// 再经系统分享面板交给用户选择的应用打开。
//
// 发件人一行默认只显示名字、地址和时间，点一下展开收件人、抄送等完整信息。
//
// 删除后立即退回列表，几秒内可以在底部提示条撤销（ui/delete_message.dart，与列表左滑共用）。
//
// 回复、全部回复、转发固定在屏幕底部：读到哪里都够得着；放在正文后面的话，正文量出高度时会把它们一下顶下去。

import 'dart:async';

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../data/repository.dart';
import '../platform/device_services.dart';
import '../services/outbox.dart';
import '../services/pending_deletes.dart';
import '../state/app_state.dart';
import 'compose/open_compose.dart';
import 'delete_message.dart';
import 'folders_page.dart';
import 'format.dart';
import 'motion.dart';
import 'open_confirm.dart';
import 'theme.dart';
import 'widgets.dart';

class ReaderPage extends StatefulWidget {
  const ReaderPage({super.key, required this.messageId});

  final int messageId;

  @override
  State<ReaderPage> createState() => _ReaderPageState();
}

class _ReaderPageState extends State<ReaderPage> {
  MessageDetail? _detail;
  BodyInfo? _body;
  HtmlBody? _html;
  bool _loading = true;
  bool _bodyLoading = false;
  String? _error;
  String? _bodyError;
  String? _htmlError;

  /// 经邮件服务器加载远程图片失败的原因（正文照常显示）
  String? _proxyError;

  /// 用户对这封邮件选了「显示远程图片」（只对本封、本次阅读有效）
  bool _allowRemote = false;

  /// 用户选了「显示纯文本」
  bool _preferPlain = false;

  /// 展开了收件人、抄送等完整信息
  bool _showDetails = false;

  /// 正在写到缓存目录、交给别的应用的附件（按附件序号）
  int? _openingAttachment;

  /// 正在处理一次链接点击（检查 + 确认框）：期间到来的其它导航忽略
  bool _handlingLink = false;

  /// 正在处理删除、移动、标为未读或星标（从点下到结束，含确认框与选文件夹），或页面正在退出：期间再点不重复触发
  bool _acting = false;

  /// 删除、移动或标为未读已经开始执行：相关按钮禁用。等用户确认时不禁用，免得取消后按钮颜色闪一下
  bool _busy = false;
  int _htmlRequest = 0;
  StreamSubscription<MailEvent>? _subscription;

  MailRepository get _repo => context.read<AppState>().repo;

  DeviceServices get _services => context.read<DeviceServices>();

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

  static bool _hasHtml(BodyInfo? body) =>
      body?.html?.trim().isNotEmpty ?? false;

  bool get _showHtml => _hasHtml(_body) && !_preferPlain;

  Future<void> _open() async {
    try {
      final opened = await _repo.openMessage(widget.messageId);
      if (!mounted) return;
      final hadBody = _body != null;
      setState(() {
        _detail = opened.detail;
        // BodyReady 可能比这里先到（已经读到正文），不要用空值盖掉
        _body = opened.body ?? _body;
        _bodyLoading =
            _body == null && _bodyError == null && opened.bodyRequested;
        _loading = false;
      });
      if (!hadBody && _showHtml) _loadHtml();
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
      if (_showHtml) _loadHtml();
    } catch (e) {
      if (!mounted) return;
      setState(() {
        _bodyLoading = false;
        _bodyError = errorText(e);
      });
    }
  }

  /// 读取（或按新的远程图片选择重新读取）HTML 正文。
  /// 经服务器收发的账户放行了远程图片时分两步：先显示拦截着图片的正文，再经服务器的图片代理取已内嵌图片的版本
  Future<void> _loadHtml() async {
    final request = ++_htmlRequest;
    _proxyError = null;
    HtmlBody? html;
    try {
      html = await _repo.getHtmlBody(
        widget.messageId,
        allowRemote: _allowRemote,
      );
      if (!mounted || request != _htmlRequest) return;
      setState(() {
        _html = html;
        _htmlError = null;
      });
    } catch (e) {
      if (!mounted || request != _htmlRequest) return;
      setState(() => _htmlError = errorText(e));
      return;
    }
    if (html == null || !html.proxyPending) return;
    try {
      final proxied = await _repo.getHtmlBody(
        widget.messageId,
        allowRemote: _allowRemote,
        loadProxied: true,
      );
      if (!mounted || request != _htmlRequest) return;
      setState(() => _html = proxied ?? html);
    } catch (e) {
      // 第二步失败：保留已显示的正文，只说明图片没加载出来
      if (!mounted || request != _htmlRequest) return;
      setState(() => _proxyError = errorText(e));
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

  void _snack(String text) =>
      ScaffoldMessenger.of(context).showSnackBar(SnackBar(content: Text(text)));

  /// 执行 [action]，失败时提示原因。返回是否成功
  Future<bool> _run(Future<void> Function() action, String failPrefix) async {
    final messenger = ScaffoldMessenger.of(context);
    try {
      await action();
      return true;
    } catch (e) {
      messenger.showSnackBar(
        SnackBar(content: Text('$failPrefix：${errorText(e)}')),
      );
      return false;
    }
  }

  /// 改动邮件或会关闭页面的操作都经这里，同一时间只做一个：连点两次删除，第二次就成了彻底删除
  Future<void> _exclusive(Future<void> Function() flow) async {
    if (_acting) return;
    _acting = true;
    try {
      await flow();
    } finally {
      // 页面正在退出时不恢复，按钮在退场动画里保持禁用
      if (_activeRoute != null) {
        setState(() {
          _acting = false;
          _busy = false;
        });
      }
    }
  }

  /// [_exclusive] 里真正开始执行的一步：禁用按钮，再执行 [action]
  Future<bool> _apply(Future<void> Function() action, String failPrefix) {
    setState(() => _busy = true);
    return _run(action, failPrefix);
  }

  /// 阅读页所在的路由；页面已经退出（包括正在播退场动画）时为 null
  ModalRoute<Object?>? get _activeRoute {
    final route = mounted ? ModalRoute.of(context) : null;
    return route != null && route.isActive ? route : null;
  }

  /// 操作成功后关掉阅读页本身。执行期间用户可能已经按返回退出，或在上面打开了回复，直接 pop 会关掉别的页面
  void _close() {
    final route = _activeRoute;
    if (route == null) return;
    final navigator = Navigator.of(context);
    route.isCurrent ? navigator.pop() : navigator.removeRoute(route);
  }

  // ---- 远程图片 ----

  void _showRemoteOnce() {
    setState(() => _allowRemote = true);
    _loadHtml();
  }

  /// 「始终信任该发件人」：写入信任列表，并立即显示本封（与桌面端一致）
  Future<void> _trustSender(String email) => _run(() async {
    await _repo.setSenderTrusted(email, true);
    if (!mounted) return;
    setState(() => _allowRemote = true);
    await _loadHtml();
    if (!mounted) return;
    _snack(
      _html?.senderTrustedUnverified ?? false
          ? '已信任 $email 并显示本封图片（没有通过身份认证的邮件仍需手动确认）'
          : '已信任 $email，今后将自动显示其远程图片',
    );
  }, '保存信任发件人失败');

  Future<void> _untrustSender(String email) => _run(() async {
    await _repo.setSenderTrusted(email, false);
    if (!mounted) return;
    setState(() => _allowRemote = false);
    await _loadHtml();
    if (mounted) _snack('已取消信任 $email');
  }, '取消信任失败');

  // ---- 链接 ----

  /// WebView 拦下的导航：正文里的链接是 `linkPrefix` + 序号，按序号取真实地址与链接文字
  Future<void> _onNavigate(String url) async {
    if (_handlingLink) return;
    final html = _html;
    var href = url;
    String? text;
    if (html != null && url.startsWith(html.linkPrefix)) {
      final index = int.tryParse(url.substring(html.linkPrefix.length));
      if (index == null || index < 0 || index >= html.links.length) return;
      href = html.links[index].href;
      text = html.links[index].text;
    } else if (url.startsWith('about:') || url.startsWith('data:')) {
      return;
    }
    _handlingLink = true;
    try {
      final LinkCheck link;
      try {
        link = await _repo.inspectLink(href, text);
      } catch (e) {
        if (mounted) _snack(errorText(e));
        return;
      }
      if (!mounted) return;
      final confirmed = await confirmOpenLink(context, link);
      if (!confirmed || !mounted) return;
      if (link.isMailto) {
        await openNewMail(
          context,
          accountId: _detail!.item.accountId,
          to: link.mailtoAddress,
        );
      } else if (!await _services.openExternalUrl(link.url) && mounted) {
        _snack('没有可以打开这个链接的应用');
      }
    } finally {
      _handlingLink = false;
    }
  }

  // ---- 附件 ----

  Future<void> _openAttachment(AttachmentInfo attachment) async {
    if (attachment.openBlocked) {
      _snack('出于安全考虑，不允许直接打开安装包「${attachment.safeName}」');
      return;
    }
    final services = _services;
    if (_openingAttachment != null) return;
    final confirmed = await confirmOpenAttachment(context, attachment);
    if (!confirmed || !mounted) return;
    setState(() => _openingAttachment = attachment.index);
    await _run(() async {
      final dir = await services.attachmentCacheDir();
      final exported = await _repo.exportAttachment(
        widget.messageId,
        attachment.index,
        dir,
      );
      final error = await services.openFile(exported.path);
      if (error != null && mounted) _snack(error);
    }, '打开附件失败');
    if (mounted) setState(() => _openingAttachment = null);
  }

  // ---- 标记、删除、移动 ----

  // 只防重复触发，不禁用按钮：本机写库很快就完成，变灰只会让图标闪一下
  Future<void> _toggleFlag() => _exclusive(
    () => _run(() async {
      await _repo.setFlagged(widget.messageId, !_detail!.item.flagged);
      await _refreshDetail();
    }, '修改星标失败'),
  );

  Future<void> _markUnread() => _exclusive(
    () => _apply(() async {
      await _repo.setSeen(widget.messageId, false);
      _close();
    }, '标为未读失败'),
  );

  Future<void> _delete() => _exclusive(() async {
    final deletes = context.read<PendingDeletes>();
    final outbox = context.read<Outbox>();
    final messenger = ScaffoldMessenger.of(context);
    // 打开之后邮件可能刚被别处移进「已删除」：按现在的位置判断，会彻底删除的先确认
    if (!await _run(_refreshDetail, '删除失败')) return;
    if (!_detail!.deleteIsPermanent) {
      // 退场动画期间按钮保持禁用
      if (mounted) setState(() => _busy = true);
      deleteWithUndo(
        widget.messageId,
        deletes: deletes,
        outbox: outbox,
        messenger: messenger,
      );
      _close();
      return;
    }
    if (!mounted || !await confirmPermanentDelete(context) || !mounted) return;
    await _apply(() async {
      await _repo.deleteMessage(widget.messageId, allowPermanent: true);
      messenger.showSnackBar(const SnackBar(content: Text('已彻底删除')));
      _close();
    }, '删除失败');
  });

  Future<void> _move() => _exclusive(() async {
    final detail = _detail!;
    final messenger = ScaffoldMessenger.of(context);
    final folders = await _repo.listFolders(detail.item.accountId);
    if (!mounted) return;
    final targets = folders
        .where((f) => f.selectable && f.id != detail.item.folderId)
        .toList();
    final dest = await showModalBottomSheet<FolderInfo>(
      context: context,
      showDragHandle: true,
      builder: (ctx) => SafeArea(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            Padding(
              padding: const EdgeInsets.fromLTRB(24, 0, 24, 8),
              child: Text('移动到', style: Theme.of(ctx).textTheme.titleLarge),
            ),
            Flexible(
              child: ListView(
                shrinkWrap: true,
                children: [
                  for (final f in targets)
                    ListTile(
                      contentPadding: EdgeInsetsDirectional.only(
                        start: 24.0 + 16.0 * f.depth,
                        end: 24,
                      ),
                      leading: Icon(folderIcon(f.role)),
                      title: Text(f.name),
                      onTap: () => Navigator.pop(ctx, f),
                    ),
                ],
              ),
            ),
          ],
        ),
      ),
    );
    if (dest == null || !mounted) return;
    await _apply(() async {
      await _repo.moveMessage(widget.messageId, dest.id);
      messenger.showSnackBar(SnackBar(content: Text('已移动到「${dest.name}」')));
      _close();
    }, '移动失败');
  });

  void _togglePlain() {
    setState(() => _preferPlain = !_preferPlain);
    if (_showHtml && _html == null) _loadHtml();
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
                  icon: IconSwap(
                    child: Icon(
                      detail.item.flagged ? Icons.star : Icons.star_border,
                      key: ValueKey(detail.item.flagged),
                      color: detail.item.flagged ? kStarColor : null,
                    ),
                  ),
                  onPressed: _busy ? null : _toggleFlag,
                ),
                IconButton(
                  tooltip: '删除',
                  icon: const Icon(Icons.delete_outline),
                  onPressed: _busy ? null : _delete,
                ),
                PopupMenuButton<String>(
                  tooltip: '更多',
                  enabled: !_busy,
                  onSelected: (value) {
                    switch (value) {
                      case 'unread':
                        _markUnread();
                      case 'move':
                        _move();
                      case 'plain':
                        _togglePlain();
                    }
                  },
                  itemBuilder: (_) => [
                    const PopupMenuItem(value: 'unread', child: Text('标为未读')),
                    const PopupMenuItem(value: 'move', child: Text('移动到…')),
                    if (_hasHtml(_body))
                      PopupMenuItem(
                        value: 'plain',
                        child: Text(_preferPlain ? '显示原始排版' : '显示纯文本'),
                      ),
                  ],
                ),
              ],
      ),
      body: _loading
          ? const DelayedSpinner()
          : _error != null
          ? Center(
              child: EmptyState(
                icon: Icons.error_outline,
                title: '打不开这封邮件',
                detail: _error,
              ),
            )
          : _content(context, detail!),
      bottomNavigationBar: detail == null ? null : _replyBar(context),
    );
  }

  Widget _content(BuildContext context, MessageDetail detail) {
    final theme = Theme.of(context);
    final item = detail.item;
    // 不用 ListView：WebView 滚出屏幕时不能被回收重建（那样会重新加载、重新量高度）
    return SingleChildScrollView(
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Padding(
            padding: const EdgeInsets.fromLTRB(16, 4, 16, 0),
            child: SelectableText(
              subjectOrPlaceholder(item.subject),
              style: theme.textTheme.titleLarge,
            ),
          ),
          const SizedBox(height: 4),
          _sender(context, detail),
          if (detail.senderAuthFailed) _authWarning(context),
          const SizedBox(height: 12),
          _bodyView(context),
          _attachments(context),
          const SizedBox(height: 24),
        ],
      ),
    );
  }

  /// 发件人：头像、名字、地址、时间，点一下展开收件人等完整信息。
  /// 地址一直显示，不收进展开的部分：名字可以随便写，核对是不是冒充的要看地址
  Widget _sender(BuildContext context, MessageDetail detail) {
    final theme = Theme.of(context);
    final item = detail.item;
    final from = item.from;
    final muted = theme.textTheme.bodySmall?.copyWith(
      color: theme.colorScheme.onSurfaceVariant,
    );
    final name = shortName(from);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Semantics(
          button: true,
          expanded: _showDetails,
          child: InkWell(
            onTap: () => setState(() => _showDetails = !_showDetails),
            child: Padding(
              padding: const EdgeInsets.fromLTRB(16, 8, 12, 8),
              child: Row(
                children: [
                  InitialAvatar(name: name, seed: from?.email ?? ''),
                  const SizedBox(width: 12),
                  Expanded(
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        Text(
                          name,
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          style: theme.textTheme.titleMedium,
                        ),
                        if (from != null)
                          Text(
                            from.email,
                            maxLines: 1,
                            overflow: TextOverflow.ellipsis,
                            style: muted,
                          ),
                      ],
                    ),
                  ),
                  const SizedBox(width: 8),
                  Text(listTime(item.date), style: muted),
                  const SizedBox(width: 4),
                  AnimatedRotation(
                    turns: _showDetails ? 0.5 : 0,
                    duration: Motion.reduced(context)
                        ? Duration.zero
                        : Motion.enter,
                    curve: Motion.move,
                    child: Icon(
                      Icons.expand_more,
                      size: 20,
                      color: theme.colorScheme.onSurfaceVariant,
                    ),
                  ),
                ],
              ),
            ),
          ),
        ),
        Reveal(child: _showDetails ? _details(context, detail) : null),
      ],
    );
  }

  /// 展开的完整信息，文字可以选中复制
  Widget _details(BuildContext context, MessageDetail detail) {
    final theme = Theme.of(context);
    final style = theme.textTheme.bodySmall;
    final from = detail.item.from;
    Widget line(String label, String value) => Padding(
      padding: const EdgeInsets.symmetric(vertical: 3),
      child: Row(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          SizedBox(
            width: 52,
            child: Text(
              label,
              style: style?.copyWith(color: theme.colorScheme.onSurfaceVariant),
            ),
          ),
          Expanded(child: SelectableText(value, style: style)),
        ],
      ),
    );
    String list(List<AddressInfo> people) => people.map(fullAddress).join('\n');
    return Container(
      margin: const EdgeInsets.fromLTRB(16, 4, 16, 0),
      padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
      decoration: BoxDecoration(
        color: theme.colorScheme.surfaceContainer,
        borderRadius: BorderRadius.circular(kFieldRadius),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          if (from != null) line('发件人', fullAddress(from)),
          if (detail.to.isNotEmpty) line('收件人', list(detail.to)),
          if (detail.cc.isNotEmpty) line('抄送', list(detail.cc)),
          line('时间', fullTime(detail.item.date)),
        ],
      ),
    );
  }

  Widget _authWarning(BuildContext context) {
    final scheme = Theme.of(context).colorScheme;
    return Card(
      margin: const EdgeInsets.fromLTRB(16, 8, 16, 0),
      color: scheme.errorContainer,
      child: Padding(
        padding: const EdgeInsets.all(12),
        child: Row(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Icon(Icons.gpp_maybe_outlined, color: scheme.onErrorContainer),
            const SizedBox(width: 8),
            Expanded(
              child: Text(
                '注意：发件人身份验证未通过，可能是冒充的邮件，请谨慎核实链接与附件。',
                style: TextStyle(color: scheme.onErrorContainer),
              ),
            ),
          ],
        ),
      ),
    );
  }

  /// 固定在底部的回复、全部回复、转发
  Widget _replyBar(BuildContext context) {
    final scheme = Theme.of(context).colorScheme;
    Widget action(IconData icon, String label, VoidCallback onPressed) =>
        Expanded(
          child: TextButton.icon(
            style: TextButton.styleFrom(
              foregroundColor: scheme.onSurface,
              iconColor: scheme.primary,
              minimumSize: const Size(0, 48),
              padding: const EdgeInsets.symmetric(horizontal: 8),
            ),
            onPressed: onPressed,
            icon: Icon(icon, size: 20),
            label: Text(label, maxLines: 1, overflow: TextOverflow.ellipsis),
          ),
        );
    return Material(
      color: scheme.surfaceContainer,
      child: SafeArea(
        top: false,
        child: Padding(
          padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 4),
          child: Row(
            children: [
              action(
                Icons.reply,
                '回复',
                () => openReply(context, widget.messageId),
              ),
              action(
                Icons.reply_all,
                '全部回复',
                () => openReply(context, widget.messageId, all: true),
              ),
              action(
                Icons.forward,
                '转发',
                () => openForward(context, widget.messageId),
              ),
            ],
          ),
        ),
      ),
    );
  }

  Widget _padded(Widget child) => Padding(
    padding: const EdgeInsets.symmetric(horizontal: 16),
    child: child,
  );

  Widget _bodyView(BuildContext context) {
    final body = _body;
    if (body != null) {
      if (_showHtml) return _htmlView(context, body);
      return _padded(SelectableText(body.text.isEmpty ? '（没有正文）' : body.text));
    }
    if (_bodyError != null) {
      return _padded(
        Column(
          children: [
            Text(
              '正文下载失败：$_bodyError',
              style: TextStyle(color: Theme.of(context).colorScheme.error),
            ),
            const SizedBox(height: 8),
            OutlinedButton(onPressed: _retryBody, child: const Text('重试下载')),
          ],
        ),
      );
    }
    if (_bodyLoading) {
      return _padded(
        const Row(
          children: [
            SizedBox.square(
              dimension: 18,
              child: CircularProgressIndicator(strokeWidth: 2),
            ),
            SizedBox(width: 12),
            Text('正在从服务器下载正文…'),
          ],
        ),
      );
    }
    return _padded(
      Align(
        alignment: Alignment.centerLeft,
        child: OutlinedButton(onPressed: _retryBody, child: const Text('下载正文')),
      ),
    );
  }

  Widget _htmlView(BuildContext context, BodyInfo body) {
    final html = _html;
    if (html == null) {
      if (_htmlError != null) {
        // 整理 HTML 失败：退回纯文本，并说明原因
        return _padded(
          Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(
                '无法显示原始排版（$_htmlError），以下是纯文本：',
                style: TextStyle(color: Theme.of(context).colorScheme.error),
              ),
              const SizedBox(height: 8),
              SelectableText(body.text.isEmpty ? '（没有正文）' : body.text),
            ],
          ),
        );
      }
      return const Padding(
        padding: EdgeInsets.all(16),
        child: DelayedSpinner(),
      );
    }
    final notice = _remoteNotice(context, html);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        // 选了「显示远程图片」后提示收起，正文跟着上移，不是一下跳上去。
        // 经服务器收发的账户不是收起，而是大卡片换成一行加载状态，高度差很多，也要过渡
        Reveal(
          child: notice.isEmpty
              ? null
              : FadeSwitch(
                  animateSize: true,
                  child: Column(
                    key: ValueKey((
                      html.remoteAllowed,
                      html.senderTrusted,
                      html.proxyPending,
                      _proxyError != null,
                    )),
                    crossAxisAlignment: CrossAxisAlignment.stretch,
                    children: notice,
                  ),
                ),
        ),
        if (html.inlineOmitted > 0)
          _padded(
            Padding(
              padding: const EdgeInsets.only(bottom: 8),
              child: Text(
                '有 ${html.inlineOmitted} 张内嵌图片太大，没有显示',
                style: Theme.of(context).textTheme.bodySmall,
              ),
            ),
          ),
        // 正文保持白底原样显示（深色模式下也不反色）。TODO(深色适配)：桌面端的三态配色以后再做
        ColoredBox(
          color: Colors.white,
          child: _services.htmlBodyView(
            html,
            key: ValueKey('html-body-${widget.messageId}'),
            onNavigate: _onNavigate,
          ),
        ),
      ],
    );
  }

  List<Widget> _remoteNotice(BuildContext context, HtmlBody html) {
    final theme = Theme.of(context);
    final scheme = theme.colorScheme;
    final count = html.remoteImages;
    final sender = html.senderEmail;
    if (count == 0) return const [];
    if (!html.remoteAllowed) {
      // 浅蓝底上用品牌蓝的字对比度不够（约 3.5:1），按钮和说明文字用同一个深色
      final buttonStyle = TextButton.styleFrom(
        foregroundColor: scheme.onSecondaryContainer,
      );
      return [
        _padded(
          Card(
            margin: const EdgeInsets.only(bottom: 12),
            color: scheme.secondaryContainer,
            child: Padding(
              padding: const EdgeInsets.fromLTRB(12, 12, 12, 4),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Row(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Icon(
                        Icons.shield_outlined,
                        color: scheme.onSecondaryContainer,
                      ),
                      const SizedBox(width: 8),
                      Expanded(
                        child: Text(
                          html.senderTrustedUnverified
                              ? '已拦截 $count 个远程图片（这封邮件没有通过发件人身份认证，暂不自动显示）'
                              : '已拦截 $count 个远程图片，保护你的隐私',
                          style: TextStyle(color: scheme.onSecondaryContainer),
                        ),
                      ),
                    ],
                  ),
                  Wrap(
                    spacing: 8,
                    children: [
                      TextButton.icon(
                        style: buttonStyle,
                        icon: const Icon(Icons.image_outlined),
                        label: const Text('显示远程图片'),
                        onPressed: _showRemoteOnce,
                      ),
                      if (sender != null && !html.senderTrusted)
                        TextButton.icon(
                          style: buttonStyle,
                          icon: const Icon(Icons.verified_user_outlined),
                          label: const Text('始终信任该发件人'),
                          onPressed: () => _trustSender(sender),
                        ),
                    ],
                  ),
                ],
              ),
            ),
          ),
        ),
      ];
    }
    final relay = html.remoteViaServer
        ? _relayImagesNotice(context, html)
        : null;
    if (sender != null && html.senderTrusted && !html.senderTrustedUnverified) {
      return [
        ?relay,
        _padded(
          Padding(
            padding: const EdgeInsets.only(bottom: 8),
            child: Row(
              children: [
                Icon(Icons.verified_user, size: 18, color: scheme.primary),
                const SizedBox(width: 8),
                Expanded(
                  child: Text(
                    '已按信任列表自动显示来自 $sender 的远程图片',
                    style: theme.textTheme.bodySmall,
                  ),
                ),
                TextButton(
                  onPressed: () => _untrustSender(sender),
                  child: const Text('取消信任'),
                ),
              ],
            ),
          ),
        ),
      ];
    }
    return [?relay];
  }

  /// 经服务器收发的账户放行远程图片后：正在经邮件服务器的图片代理加载，或加载失败的图片数
  Widget? _relayImagesNotice(BuildContext context, HtmlBody html) {
    final theme = Theme.of(context);
    final String text;
    Widget leading;
    if (_proxyError != null) {
      text = '经邮件服务器加载远程图片失败：$_proxyError';
      leading = Icon(
        Icons.error_outline,
        size: 18,
        color: theme.colorScheme.error,
      );
    } else if (html.proxyPending) {
      text = '正在经邮件服务器加载远程图片…';
      // 和其他状态的图标占一样大的地方，状态变化时这一行不变高、正文不跟着动
      leading = const SizedBox.square(
        dimension: 18,
        child: Padding(
          padding: EdgeInsets.all(1),
          child: CircularProgressIndicator(strokeWidth: 2),
        ),
      );
    } else if (html.remoteFailed > 0) {
      text = '有 ${html.remoteFailed} 个远程图片没能经邮件服务器加载出来';
      leading = Icon(Icons.image_not_supported_outlined, size: 18);
    } else {
      return null;
    }
    return _padded(
      Padding(
        padding: const EdgeInsets.only(bottom: 8),
        child: Row(
          children: [
            leading,
            const SizedBox(width: 8),
            Expanded(child: Text(text, style: theme.textTheme.bodySmall)),
          ],
        ),
      ),
    );
  }

  Widget _attachments(BuildContext context) {
    final body = _body;
    final list = body?.attachments.where((a) => !a.inline).toList() ?? const [];
    if (list.isEmpty) return const SizedBox.shrink();
    final theme = Theme.of(context);
    return _padded(
      Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          const SizedBox(height: 20),
          Text('附件（${list.length}）', style: theme.textTheme.titleSmall),
          for (final att in list)
            Card.outlined(
              margin: const EdgeInsets.only(top: 8),
              clipBehavior: Clip.antiAlias,
              child: ListTile(
                leading: Icon(
                  att.dangerous || att.openBlocked
                      ? Icons.warning_amber_rounded
                      : attachmentIcon(att.mimeType),
                  color: att.dangerous || att.openBlocked
                      ? theme.colorScheme.error
                      : theme.colorScheme.primary,
                ),
                title: Text(
                  att.safeName,
                  maxLines: 2,
                  overflow: TextOverflow.ellipsis,
                ),
                // 大附件写到缓存要一会儿：点了之后看得到正在处理。占位固定，出现时文件名不重新折行
                trailing: SizedBox.square(
                  dimension: 20,
                  child: IconSwap(
                    child: _openingAttachment == att.index
                        ? const CircularProgressIndicator(
                            key: ValueKey('opening'),
                            strokeWidth: 2,
                          )
                        : const SizedBox.shrink(key: ValueKey('idle')),
                  ),
                ),
                subtitle: Text(
                  [
                    sizeText(att.size),
                    if (att.openBlocked)
                      '安装包，不能直接打开'
                    else if (att.dangerous)
                      '高风险类型',
                  ].join(' · '),
                ),
                onTap: () => _openAttachment(att),
              ),
            ),
        ],
      ),
    );
  }
}
