// 写信：发件账户、收件人（往来联系人补全）、抄送 / 密送（可展开）、主题、附件、纯文本正文、引用原文（回复 / 转发），发送。
//
// 打开前已在 Rust 侧准备好草稿（open_compose.dart），页面里没有加载状态。
//
// 草稿（只存本机）：停止输入 3 秒后自动存进草稿箱，App 退到后台时也存一次（与桌面端一致）。返回时：这次新写的邮件
// （新邮件、回复、转发）有内容就问「保存为草稿 / 丢弃」，没动过就直接关闭；草稿箱里点开的草稿直接保存修改后关闭。
// 菜单里可以随时「存草稿」「丢弃草稿」。保存一次接一次地排队执行：同一封邮件不会因为两次保存同时进行而存成两封。
//
// 附件：系统文件选择器，单个不超过 25 MB。选的文件先复制到缓存目录，存进草稿箱（数据进了本地库）后删掉副本；
// 转发带上的原邮件附件、草稿自己的附件只是引用，不经过 Dart。
//
// 发送：主题为空时先提醒一次；再检查收件人与发信路线并存进草稿箱（不联网），没通过时错误显示在页面顶部（经服务器发信
// 要重新配对时给出入口）；通过后关闭页面，交给发件箱等几秒撤销时间再发出（services/outbox.dart）。
//
// 动效（约定见 ui/motion.dart）：抄送 / 密送、引用原文的展开收起、附件的加入与移除、顶部的错误用 Reveal 展开收起，
// 展开箭头用 AnimatedRotation 转向；第一次保存草稿后底部状态淡入，之后只更新时间、不再播放（状态行固定占位，
// 出现时不挤动下面的内容）；添加附件、发送按钮在图标与转圈之间切换用 IconSwap。收件人补全候选、换发件账户时换签名
// 都跟着输入即时变化，不加动画；进出页面、对话框、底部提示条沿用框架自带的过渡。

import 'dart:async';

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../../data/repository.dart';
import '../../platform/device_services.dart';
import '../../services/outbox.dart';
import '../../state/app_state.dart';
import '../../state/compose_models.dart';
import '../format.dart';
import '../motion.dart';
import '../servers/server_pages.dart';
import '../widgets.dart';
import 'recipient_field.dart';

/// 停止输入多久后自动保存草稿（与桌面端一致）
const Duration kAutoSaveDelay = Duration(seconds: 3);

/// 写信页里的一个附件：[data] 起初是选文件时复制到缓存里的副本（有 `path`），或库里的引用（转发的原邮件、草稿自己的），
/// 存进草稿箱后换成草稿自己的引用
class _Attachment {
  _Attachment(this.data, {required this.animateIn});

  ComposeAttachment data;

  /// 刚选进来：从收起状态展开（打开页面时就有的附件直接显示）
  final bool animateIn;

  /// 已移除，正在收起
  bool removed = false;
}

enum _LeaveChoice { discard, save }

enum _MenuAction { save, discard }

class ComposePage extends StatefulWidget {
  const ComposePage({
    super.key,
    required this.draft,
    required this.mode,
    this.owned = true,
    this.initialError,
    this.repairServerId,
  });

  /// 打开时的内容（由 open_compose.dart 准备好）
  final ComposeDraft draft;
  final ComposeMode mode;

  /// 这封是这次新写的（新邮件、回复、转发，撤销发送后回来的也算）：返回时问「保存为草稿 / 丢弃」，丢弃会删掉自动保存的草稿。
  /// 草稿箱里点开的草稿为 false：返回时直接保存修改
  final bool owned;

  /// 打开时就显示在顶部的错误（发送失败后「重新编辑」）；经服务器发信要重新配对时 [repairServerId] 是那台服务器
  final String? initialError;
  final int? repairServerId;

  @override
  State<ComposePage> createState() => _ComposePageState();
}

class _ComposePageState extends State<ComposePage> {
  final _to = TextEditingController();
  final _cc = TextEditingController();
  final _bcc = TextEditingController();
  final _subject = TextEditingController();
  final _body = TextEditingController();
  final _toFocus = FocusNode();
  final _ccFocus = FocusNode();
  final _bccFocus = FocusNode();
  final _subjectFocus = FocusNode();
  final _bodyFocus = FocusNode();
  final _scroll = ScrollController();

  late final MailRepository _repo;
  late final DeviceServices _services;
  late final AppLifecycleListener _lifecycle;

  late int _accountId;
  int? _draftId;
  ComposeQuote? _quote;
  bool _quoteExpanded = false;
  final List<_Attachment> _attachments = [];

  /// 正文里自动加上的签名段（换发件账户时据此替换）；不知道在哪（草稿箱里的草稿、用户改过）时为空
  late String _signatureBlock;

  /// 打开时的正文：正文没改过就不算「有内容」（只有签名、引用的新邮件不提示保存）
  late String _initialBody;
  bool _showCc = false;
  List<AddressInfo> _contacts = const [];

  /// 内容的修改次数，与最近一次存进草稿箱时的次数比较，判断有没有没保存的修改
  int _revision = 0;
  int _savedRevision = 0;
  DateTime? _savedAt;
  Timer? _autosave;

  /// 保存草稿、准备发送、丢弃草稿排成一队依次执行
  Future<void> _queue = Future.value();

  bool _picking = false;
  bool _preparing = false;
  bool _handlingBack = false;

  /// 页面正在关闭（已交给发件箱、保存后关闭、丢弃）：不再自动保存
  bool _leaving = false;

  String? _error;
  int? _repairServerId;

  /// 顶部的错误来自保存草稿：下一次保存成功时收起
  bool _errorFromSave = false;

  @override
  void initState() {
    super.initState();
    _repo = context.read<AppState>().repo;
    _services = context.read<DeviceServices>();
    final draft = widget.draft;
    _accountId = draft.accountId;
    _draftId = draft.draftId;
    _quote = draft.quote;
    _signatureBlock = draft.signatureBlock;
    _initialBody = draft.body;
    _to.text = draft.to;
    _cc.text = draft.cc;
    _bcc.text = draft.bcc;
    _subject.text = draft.subject;
    _body.text = draft.body;
    _showCc = draft.cc.trim().isNotEmpty || draft.bcc.trim().isNotEmpty;
    for (final attachment in draft.attachments) {
      _attachments.add(_Attachment(attachment, animateIn: false));
    }
    _error = widget.initialError;
    _repairServerId = widget.repairServerId;
    for (final controller in [_to, _cc, _bcc, _subject, _body]) {
      _watch(controller);
    }
    _lifecycle = AppLifecycleListener(onHide: _saveWhenHidden);
    unawaited(_loadContacts());
    _focusFirstField();
    final skipped = draft.skippedAttachments;
    if (skipped > 0) {
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (!mounted) return;
        ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text('原邮件有 $skipped 个附件没有保存在本机，没能一起转发')),
        );
      });
    }
  }

  @override
  void dispose() {
    _lifecycle.dispose();
    _autosave?.cancel();
    // 还没存进库的文件副本（丢弃、没保存就离开）：等排着的保存做完再删
    final leftovers = [
      for (final a in _attachments)
        if (a.data.path != null) a.data.path!,
    ];
    if (leftovers.isNotEmpty) {
      final services = _services;
      unawaited(
        _queue.whenComplete(() async {
          for (final path in leftovers) {
            await services.deletePickedFile(path);
          }
        }),
      );
    }
    for (final controller in [_to, _cc, _bcc, _subject, _body]) {
      controller.dispose();
    }
    for (final node in [
      _toFocus,
      _ccFocus,
      _bccFocus,
      _subjectFocus,
      _bodyFocus,
    ]) {
      node.dispose();
    }
    _scroll.dispose();
    super.dispose();
  }

  /// 新邮件、转发先填收件人；回复光标停在正文最前面（签名、引用之前）；草稿不抢焦点
  void _focusFirstField() {
    switch (widget.mode) {
      case ComposeMode.newMail || ComposeMode.forward:
        if (_to.text.trim().isEmpty) _toFocus.requestFocus();
      case ComposeMode.reply || ComposeMode.replyAll:
        _body.selection = const TextSelection.collapsed(offset: 0);
        _bodyFocus.requestFocus();
      case ComposeMode.draft:
        break;
    }
  }

  Future<void> _loadContacts() async {
    try {
      _contacts = await _repo.knownContacts();
    } catch (e) {
      debugPrint('读取往来联系人失败：$e');
    }
  }

  // ---- 修改与自动保存 ----

  /// 文字真的变了才算修改（光标、选区移动也会通知）
  void _watch(TextEditingController controller) {
    var last = controller.text;
    controller.addListener(() {
      if (controller.text == last) return;
      last = controller.text;
      _changed();
    });
  }

  void _changed() {
    _revision++;
    _scheduleAutosave();
  }

  void _scheduleAutosave() {
    _autosave?.cancel();
    if (_leaving) return;
    _autosave = Timer(kAutoSaveDelay, () => unawaited(_save()));
  }

  Iterable<_Attachment> get _liveAttachments =>
      _attachments.where((a) => !a.removed);

  bool get _dirty => _revision != _savedRevision;

  /// 除了打开时就有的签名、引用之外，有没有值得保存的内容（与桌面端 `has_meaningful_content` 一致）
  bool get _hasContent {
    final body = _body.text.trim();
    return _to.text.trim().isNotEmpty ||
        _cc.text.trim().isNotEmpty ||
        _bcc.text.trim().isNotEmpty ||
        _subject.text.trim().isNotEmpty ||
        _liveAttachments.isNotEmpty ||
        (body.isNotEmpty && body != _initialBody.trim());
  }

  ComposeDraft _snapshot() {
    final draft = widget.draft;
    return ComposeDraft(
      draftId: _draftId,
      accountId: _accountId,
      to: _to.text,
      cc: _cc.text,
      bcc: _bcc.text,
      subject: _subject.text,
      body: _body.text,
      quote: _quote,
      replyToMessageId: draft.replyToMessageId,
      inReplyTo: draft.inReplyTo,
      references: draft.references,
      attachments: [for (final a in _liveAttachments) a.data],
      signatureBlock: _signatureBlock,
      skippedAttachments: 0,
    );
  }

  /// 排在前面的保存、丢弃都做完后再执行 [task]
  Future<T> _exclusive<T>(Future<T> Function() task) {
    final run = _queue.then((_) => task());
    _queue = run.then<void>((_) {}, onError: (Object _) {});
    return run;
  }

  /// 把当前内容交给 [store]（保存草稿 / 准备发送）；成功后记下草稿 id，附件换成草稿自己的引用，删掉已进库的文件副本
  Future<ComposeDraft> _store(
    Future<ComposeDraft> Function(ComposeDraft draft) store,
  ) async {
    final revision = _revision;
    final entries = _liveAttachments.toList();
    final before = [for (final a in entries) a.data];
    final saved = await store(_snapshot());
    _draftId = saved.draftId;
    for (var i = 0; i < entries.length && i < saved.attachments.length; i++) {
      if (identical(entries[i].data, before[i])) {
        entries[i].data = saved.attachments[i];
      }
      final path = before[i].path;
      if (path != null) unawaited(_services.deletePickedFile(path));
    }
    if (revision > _savedRevision) _savedRevision = revision;
    return saved;
  }

  /// 存进草稿箱，返回是否成功。没有改动或没有内容时不存（[always]：菜单里的「存草稿」照样存一次）；
  /// [reveal]：用户点的（不是自动保存），失败时滚到顶部让错误看得见
  Future<bool> _save({bool always = false, bool reveal = false}) {
    _autosave?.cancel();
    return _exclusive(() async {
      if (!always && (_leaving || !_dirty || !_hasContent)) return true;
      try {
        await _store(_repo.saveDraft);
        if (mounted) {
          setState(() {
            _savedAt = DateTime.now();
            if (_errorFromSave) _clearError();
          });
        }
        return true;
      } catch (e) {
        if (mounted) _showError(errorText(e), fromSave: true, reveal: reveal);
        return false;
      }
    });
  }

  /// App 退到后台（切走、锁屏、打开系统文件选择器）：有没保存的内容就立即存一次
  void _saveWhenHidden() {
    if (_leaving || _preparing) return;
    if (_dirty && _hasContent) unawaited(_save());
  }

  /// 删掉这次自动保存的草稿（返回时选「丢弃」、菜单「丢弃草稿」），返回失败原因
  Future<String?> _discardDraft() {
    _leaving = true;
    _autosave?.cancel();
    return _exclusive(() async {
      final id = _draftId;
      if (id == null) return null;
      try {
        await _repo.deleteDraft(id);
        _draftId = null;
        return null;
      } catch (e) {
        return '丢弃草稿失败：${errorText(e)}';
      }
    });
  }

  void _close({String? notice}) {
    _leaving = true;
    _autosave?.cancel();
    final messenger = ScaffoldMessenger.of(context);
    Navigator.of(context).pop();
    if (notice != null) {
      messenger.showSnackBar(SnackBar(content: Text(notice)));
    }
  }

  // ---- 错误 ----

  void _showError(
    String text, {
    int? repairServerId,
    bool fromSave = false,
    bool reveal = false,
  }) {
    setState(() {
      _error = text;
      _repairServerId = repairServerId;
      _errorFromSave = fromSave;
    });
    if (reveal) {
      WidgetsBinding.instance.addPostFrameCallback((_) => _scrollToTop());
    }
  }

  void _clearError() {
    _error = null;
    _repairServerId = null;
    _errorFromSave = false;
  }

  /// 错误显示在页面顶部：滚动到顶上让它看得见（在屏幕上移动的过渡用 Motion.move）
  void _scrollToTop() {
    if (!mounted || !_scroll.hasClients || _scroll.offset <= 0) return;
    if (Motion.reduced(context)) {
      _scroll.jumpTo(0);
    } else {
      _scroll.animateTo(0, duration: Motion.enter, curve: Motion.move);
    }
  }

  // ---- 返回 ----

  Future<void> _onBack() async {
    if (_leaving || _preparing || _handlingBack) return;
    _handlingBack = true;
    try {
      _autosave?.cancel();
      if (!widget.owned) {
        // 草稿箱里的草稿：直接保存修改
        if (_dirty && _hasContent) {
          if (await _save(reveal: true) && mounted) _close(notice: '草稿已保存');
        } else {
          _close();
        }
        return;
      }
      if (!_dirty && _draftId == null) {
        _close();
        return;
      }
      if (!_hasContent) {
        // 内容都删掉了：自动保存过的那封也一并删掉
        final failure = await _discardDraft();
        if (mounted) _close(notice: failure);
        return;
      }
      final choice = await showDialog<_LeaveChoice>(
        context: context,
        builder: (ctx) => AlertDialog(
          title: const Text('保存为草稿？'),
          content: const Text('这封邮件还没有发出。保存到「草稿箱」后可以接着写，丢弃后无法恢复。'),
          actions: [
            TextButton(
              onPressed: () => Navigator.pop(ctx, _LeaveChoice.discard),
              child: const Text('丢弃'),
            ),
            FilledButton(
              onPressed: () => Navigator.pop(ctx, _LeaveChoice.save),
              child: const Text('保存'),
            ),
          ],
        ),
      );
      if (!mounted) return;
      switch (choice) {
        case null:
          // 点了对话框外面：留在写信页，没保存的修改照常自动保存
          if (_dirty) _scheduleAutosave();
        case _LeaveChoice.discard:
          final failure = await _discardDraft();
          if (mounted) _close(notice: failure ?? '草稿已丢弃');
        case _LeaveChoice.save:
          if (await _save(reveal: true) && mounted) {
            _close(notice: '草稿已保存到「草稿箱」');
          }
      }
    } finally {
      _handlingBack = false;
    }
  }

  // ---- 菜单 ----

  Future<void> _onMenu(_MenuAction action) async {
    switch (action) {
      case _MenuAction.save:
        final messenger = ScaffoldMessenger.of(context);
        if (await _save(always: true, reveal: true)) {
          messenger.showSnackBar(const SnackBar(content: Text('草稿已保存到「草稿箱」')));
        }
      case _MenuAction.discard:
        if (_hasContent || _draftId != null) {
          final ok = await showDialog<bool>(
            context: context,
            builder: (ctx) => AlertDialog(
              title: const Text('丢弃这封草稿？'),
              content: const Text('草稿箱里的这封草稿会被删除，无法恢复。'),
              actions: [
                TextButton(
                  onPressed: () => Navigator.pop(ctx, false),
                  child: const Text('取消'),
                ),
                FilledButton(
                  onPressed: () => Navigator.pop(ctx, true),
                  child: const Text('丢弃'),
                ),
              ],
            ),
          );
          if (ok != true || !mounted) return;
        }
        final failure = await _discardDraft();
        if (mounted) _close(notice: failure ?? '草稿已丢弃');
    }
  }

  // ---- 发件账户 ----

  /// 换发件账户：正文里原账户的签名换成新账户的（找不到原签名时不动正文）；草稿随之搬到新账户的草稿箱
  void _changeAccount(int accountId) {
    if (accountId == _accountId) return;
    final account = context.read<AppState>().accountById(accountId);
    final next = signatureBlockOf(account?.signature ?? '');
    final body = _body.text;
    final untouched = body == _initialBody;
    String? swapped;
    if (_signatureBlock.isNotEmpty) {
      swapped = replaceSignatureBlock(body, _signatureBlock, next);
    } else if (untouched && widget.mode != ComposeMode.draft) {
      // 原账户没有签名、正文也没动过：新签名放在开头，与新建时一样
      swapped = '$next$body';
    }
    setState(() {
      _accountId = accountId;
      _signatureBlock = swapped == null ? '' : next;
    });
    if (swapped != null && swapped != body) {
      if (untouched) _initialBody = swapped;
      _body.text = swapped;
    }
    _changed();
  }

  // ---- 附件 ----

  Future<void> _pickAttachments() async {
    if (_picking || _preparing || _leaving) return;
    final messenger = ScaffoldMessenger.of(context);
    setState(() => _picking = true);
    final AttachmentPick pick;
    try {
      pick = await _services.pickAttachments(maxBytes: kMaxAttachmentBytes);
    } catch (e) {
      if (!mounted) return;
      setState(() => _picking = false);
      _showError('选择附件失败：${errorText(e)}', reveal: true);
      return;
    }
    if (!mounted || _leaving) {
      for (final file in pick.files) {
        unawaited(_services.deletePickedFile(file.path));
      }
      return;
    }
    setState(() {
      _picking = false;
      for (final file in pick.files) {
        _attachments.add(
          _Attachment(
            ComposeAttachment(
              filename: file.name,
              mimeType: file.mimeType,
              size: file.size,
              path: file.path,
            ),
            animateIn: true,
          ),
        );
      }
    });
    if (pick.files.isNotEmpty) _changed();
    final notes = [
      if (pick.tooLarge.isNotEmpty)
        '${_names(pick.tooLarge)}超过 25 MB，没有添加：邮件服务商通常不接收这么大的附件',
      if (pick.failed.isNotEmpty) '读取${_names(pick.failed)}失败，没有添加',
    ];
    if (notes.isNotEmpty) {
      messenger.showSnackBar(SnackBar(content: Text(notes.join('\n'))));
    }
  }

  static String _names(List<String> names) =>
      names.map((name) => '「$name」').join();

  void _removeAttachment(_Attachment attachment) {
    if (attachment.removed) return;
    setState(() => attachment.removed = true);
    _changed();
    final path = attachment.data.path;
    if (path != null) {
      // 进行中的保存可能还在读这个文件：排在它后面再删
      unawaited(_exclusive(() => _services.deletePickedFile(path)));
    }
  }

  // ---- 引用 ----

  /// 改为纯文本引用：引用空一行接在正文后面（与原邮件没有 HTML 时 Rust 侧预填的格式一样），发出时不再保留原排版
  void _inlineQuote() {
    final quote = _quote;
    if (quote == null) return;
    setState(() => _quote = null);
    _body.text = '${_body.text}\n\n${quote.plain}';
  }

  // ---- 发送 ----

  Future<bool> _confirmEmptySubject() async {
    final go = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('这封邮件没有主题'),
        content: const Text('主题为空可能会让收件人难以识别邮件内容，确定要继续发送吗？'),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(ctx, false),
            child: const Text('回去填写'),
          ),
          FilledButton(
            onPressed: () => Navigator.pop(ctx, true),
            child: const Text('仍然发送'),
          ),
        ],
      ),
    );
    return go ?? false;
  }

  Future<void> _send() async {
    if (_preparing || _picking || _leaving) return;
    if (_subject.text.trim().isEmpty) {
      final go = await _confirmEmptySubject();
      if (!mounted) return;
      if (!go) {
        _subjectFocus.requestFocus();
        return;
      }
    }
    FocusManager.instance.primaryFocus?.unfocus();
    final outbox = context.read<Outbox>();
    final navigator = Navigator.of(context);
    _autosave?.cancel();
    setState(() {
      _preparing = true;
      _clearError();
    });
    final (ready, failure) = await _exclusive<(ComposeDraft?, SendFailure?)>(
      () async {
        try {
          return (await _store(_repo.prepareSend), null);
        } on SendFailure catch (e) {
          return (null, e);
        } catch (e) {
          return (null, SendFailure(errorText(e)));
        }
      },
    );
    if (!mounted) return;
    if (ready == null) {
      setState(() => _preparing = false);
      _showError(
        failure?.message ?? '发送失败',
        repairServerId: failure?.repairServerId,
        reveal: true,
      );
      return;
    }
    // 已存进草稿箱：关闭写信页，交给发件箱（撤销后带着同样的签名段回来）
    _leaving = true;
    navigator.pop();
    outbox.submit(
      ready.copyWith(signatureBlock: _signatureBlock),
      mode: widget.mode,
      owned: widget.owned,
    );
  }

  // ---- 界面 ----

  @override
  Widget build(BuildContext context) {
    final state = context.watch<AppState>();
    final busy = _picking || _preparing;
    final theme = Theme.of(context);
    final quote = _quote;
    final savedAt = _savedAt;
    return PopScope(
      canPop: false,
      onPopInvokedWithResult: (didPop, _) {
        if (!didPop) unawaited(_onBack());
      },
      child: Scaffold(
        appBar: AppBar(
          title: Text(widget.mode.title),
          actions: [
            IconButton(
              tooltip: '添加附件',
              onPressed: busy ? null : _pickAttachments,
              icon: IconSwap(
                child: _picking
                    ? const _ButtonSpinner(key: ValueKey('picking'))
                    : const Icon(Icons.attach_file, key: ValueKey('attach')),
              ),
            ),
            // 这一页最主要的操作：填色按钮，和旁边的附件、更多区分开
            IconButton.filled(
              tooltip: '发送',
              // 标题栏会给里面的按钮统一换上自己的图标颜色，这里要写明
              style: IconButton.styleFrom(
                backgroundColor: theme.colorScheme.primary,
                foregroundColor: theme.colorScheme.onPrimary,
              ),
              onPressed: busy ? null : _send,
              icon: IconSwap(
                child: _preparing
                    ? const _ButtonSpinner(key: ValueKey('preparing'))
                    : const Icon(Icons.send, key: ValueKey('send')),
              ),
            ),
            PopupMenuButton<_MenuAction>(
              tooltip: '更多',
              enabled: !busy,
              onSelected: _onMenu,
              itemBuilder: (_) => const [
                PopupMenuItem(value: _MenuAction.save, child: Text('存草稿')),
                PopupMenuItem(value: _MenuAction.discard, child: Text('丢弃草稿')),
              ],
            ),
          ],
        ),
        body: ListView(
          controller: _scroll,
          padding: const EdgeInsets.fromLTRB(16, 4, 16, 32),
          children: [
            Reveal(
              child: _error == null ? null : _errorBlock(context, _error!),
            ),
            _sender(state),
            RecipientField(
              controller: _to,
              focusNode: _toFocus,
              label: '收件人',
              hintText: '多个地址用逗号或分号分隔',
              contacts: () => _contacts,
              suffixIcon: IconButton(
                tooltip: _showCc ? '收起抄送' : '抄送 / 密送',
                icon: AnimatedRotation(
                  turns: _showCc ? 0.5 : 0,
                  duration: Motion.reduced(context)
                      ? Duration.zero
                      : Motion.enter,
                  curve: Motion.move,
                  child: const Icon(Icons.expand_more),
                ),
                onPressed: () => setState(() => _showCc = !_showCc),
              ),
            ),
            Reveal(
              child: _showCc
                  ? Column(
                      mainAxisSize: MainAxisSize.min,
                      crossAxisAlignment: CrossAxisAlignment.stretch,
                      children: [
                        RecipientField(
                          controller: _cc,
                          focusNode: _ccFocus,
                          label: '抄送',
                          contacts: () => _contacts,
                        ),
                        RecipientField(
                          controller: _bcc,
                          focusNode: _bccFocus,
                          label: '密送',
                          contacts: () => _contacts,
                        ),
                      ],
                    )
                  : null,
            ),
            TextField(
              controller: _subject,
              focusNode: _subjectFocus,
              textInputAction: TextInputAction.next,
              decoration: const InputDecoration(
                labelText: '主题',
                border: kComposeFieldBorder,
              ),
            ),
            for (final attachment in _attachments)
              Reveal(
                key: ObjectKey(attachment),
                appearOnMount: attachment.animateIn,
                onHidden: () => setState(() => _attachments.remove(attachment)),
                child: attachment.removed
                    ? null
                    : _AttachmentRow(
                        attachment: attachment.data,
                        onRemove: _preparing
                            ? null
                            : () => _removeAttachment(attachment),
                      ),
              ),
            const SizedBox(height: 12),
            TextField(
              controller: _body,
              focusNode: _bodyFocus,
              minLines: 12,
              maxLines: null,
              keyboardType: TextInputType.multiline,
              // 正文不加框，直接写在页面上
              decoration: const InputDecoration(
                hintText: '正文',
                border: InputBorder.none,
              ),
            ),
            // 固定占位：第一次保存后状态淡入，不挤动下面的引用
            SizedBox(
              height: 32,
              child: Align(
                alignment: AlignmentDirectional.centerStart,
                child: FadeSwitch(
                  child: savedAt == null
                      ? const SizedBox.shrink(key: ValueKey('unsaved'))
                      : Text(
                          '草稿已保存 ${_clock(savedAt)}',
                          key: const ValueKey('saved'),
                          style: theme.textTheme.bodySmall?.copyWith(
                            color: theme.colorScheme.onSurfaceVariant,
                          ),
                        ),
                ),
              ),
            ),
            Reveal(
              child: quote == null
                  ? null
                  : _QuoteCard(
                      quote: quote,
                      expanded: _quoteExpanded,
                      onToggle: () =>
                          setState(() => _quoteExpanded = !_quoteExpanded),
                      onInline: _preparing ? null : _inlineQuote,
                    ),
            ),
          ],
        ),
      ),
    );
  }

  Widget _sender(AppState state) {
    final accounts = state.accounts;
    final current = state.accountById(_accountId);
    if (current != null && accounts.length == 1) {
      return ListTile(
        contentPadding: EdgeInsets.zero,
        title: const Text('发件人'),
        subtitle: Text(current.email),
      );
    }
    return DropdownButtonFormField<int>(
      initialValue: current?.id,
      isExpanded: true,
      decoration: const InputDecoration(
        labelText: '发件人',
        border: kComposeFieldBorder,
      ),
      hint: const Text('请选择发件账户'),
      items: [
        for (final a in accounts)
          DropdownMenuItem(
            value: a.id,
            child: Text(a.email, overflow: TextOverflow.ellipsis),
          ),
      ],
      onChanged: _preparing
          ? null
          : (value) {
              if (value != null) _changeAccount(value);
            },
    );
  }

  Widget _errorBlock(BuildContext context, String error) {
    final scheme = Theme.of(context).colorScheme;
    final repairServerId = _repairServerId;
    return Padding(
      padding: const EdgeInsets.only(top: 8, bottom: 4),
      child: Card(
        margin: EdgeInsets.zero,
        color: scheme.errorContainer,
        child: Padding(
          padding: const EdgeInsets.fromLTRB(12, 12, 12, 12),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Row(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Icon(Icons.error_outline, color: scheme.onErrorContainer),
                  const SizedBox(width: 8),
                  Expanded(
                    child: Text(
                      error,
                      style: TextStyle(color: scheme.onErrorContainer),
                    ),
                  ),
                ],
              ),
              if (repairServerId != null)
                Align(
                  alignment: AlignmentDirectional.centerEnd,
                  child: TextButton.icon(
                    onPressed: () => openRepairServer(context, repairServerId),
                    icon: const Icon(Icons.link),
                    label: const Text('重新配对'),
                  ),
                ),
            ],
          ),
        ),
      ),
    );
  }

  static String _clock(DateTime t) =>
      '${t.hour.toString().padLeft(2, '0')}:${t.minute.toString().padLeft(2, '0')}';
}

/// 按钮里代替图标的转圈（与图标同样大小，换的时候按钮不变形）
class _ButtonSpinner extends StatelessWidget {
  const _ButtonSpinner({super.key});

  @override
  Widget build(BuildContext context) => const SizedBox.square(
    dimension: 24,
    child: Padding(
      padding: EdgeInsets.all(2),
      child: CircularProgressIndicator(strokeWidth: 2),
    ),
  );
}

class _AttachmentRow extends StatelessWidget {
  const _AttachmentRow({required this.attachment, required this.onRemove});

  final ComposeAttachment attachment;
  final VoidCallback? onRemove;

  @override
  Widget build(BuildContext context) => ListTile(
    contentPadding: EdgeInsets.zero,
    leading: Icon(
      attachmentIcon(attachment.mimeType),
      color: Theme.of(context).colorScheme.primary,
    ),
    title: Text(
      attachment.filename,
      maxLines: 1,
      overflow: TextOverflow.ellipsis,
    ),
    subtitle: Text(sizeText(attachment.size)),
    trailing: IconButton(
      tooltip: '移除附件',
      icon: const Icon(Icons.close),
      onPressed: onRemove,
    ),
  );
}

/// 保留原排版的引用（原邮件有 HTML）：写信页里只显示抬头，展开看纯文本内容；可以改成纯文本引用并进正文
class _QuoteCard extends StatelessWidget {
  const _QuoteCard({
    required this.quote,
    required this.expanded,
    required this.onToggle,
    required this.onInline,
  });

  final ComposeQuote quote;
  final bool expanded;
  final VoidCallback onToggle;
  final VoidCallback? onInline;

  /// 展开后显示的原文：纯文本引用去掉开头的抬头（抬头已在上面），太长时截断
  String get _preview {
    var text = quote.plain;
    if (text.startsWith(quote.header)) {
      text = text.substring(quote.header.length).trimLeft();
    }
    const limit = 4000;
    return text.length > limit ? '${text.substring(0, limit)}…' : text;
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final muted = theme.textTheme.bodySmall?.copyWith(
      color: theme.colorScheme.onSurfaceVariant,
    );
    return Card.outlined(
      margin: EdgeInsets.zero,
      clipBehavior: Clip.antiAlias,
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Semantics(
            button: true,
            label: expanded ? '收起引用原文' : '查看引用原文',
            child: InkWell(
              onTap: onToggle,
              child: Padding(
                padding: const EdgeInsets.fromLTRB(12, 12, 8, 8),
                child: Row(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Icon(
                      Icons.format_quote,
                      color: theme.colorScheme.onSurfaceVariant,
                    ),
                    const SizedBox(width: 8),
                    Expanded(
                      child: Column(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          Text('引用原文', style: theme.textTheme.titleSmall),
                          const SizedBox(height: 2),
                          Text(
                            quote.header,
                            maxLines: 4,
                            overflow: TextOverflow.ellipsis,
                            style: muted,
                          ),
                        ],
                      ),
                    ),
                    AnimatedRotation(
                      turns: expanded ? 0.5 : 0,
                      duration: Motion.reduced(context)
                          ? Duration.zero
                          : Motion.enter,
                      curve: Motion.move,
                      child: const Icon(Icons.expand_more),
                    ),
                  ],
                ),
              ),
            ),
          ),
          Reveal(
            child: expanded
                ? Padding(
                    padding: const EdgeInsets.fromLTRB(44, 0, 12, 8),
                    child: Text(_preview, style: theme.textTheme.bodySmall),
                  )
                : null,
          ),
          Padding(
            padding: const EdgeInsetsDirectional.fromSTEB(44, 0, 4, 4),
            child: Row(
              children: [
                Expanded(child: Text('发出时保留原邮件的排版', style: muted)),
                TextButton(onPressed: onInline, child: const Text('改为纯文本引用')),
              ],
            ),
          ),
        ],
      ),
    );
  }
}
