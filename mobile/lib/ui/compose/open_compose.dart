// 打开写信页的入口：新邮件、回复 / 全部回复、转发、草稿箱里的草稿。
//
// 先在 Rust 侧准备好草稿（新邮件带签名，回复 / 转发带收件人、主题与引用，草稿从库里读出），拿到了再推入页面：
// 页面里不出现加载转圈，用框架自带的页面切换进入。准备的那一下连点两次只开一页。

import 'dart:async';

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../../data/repository.dart';
import '../../services/outbox.dart';
import '../../state/app_state.dart';
import '../../state/compose_models.dart';
import 'compose_page.dart';

bool _opening = false;

Future<void> _open(
  BuildContext context,
  ComposeMode mode,
  Future<ComposeDraft> Function(MailRepository repo) load, {
  bool owned = true,
  String? initialError,
  int? repairServerId,
}) async {
  if (_opening) return;
  _opening = true;
  final repo = context.read<AppState>().repo;
  final navigator = Navigator.of(context);
  final messenger = ScaffoldMessenger.of(context);
  try {
    final draft = await load(repo);
    unawaited(
      navigator.push(
        MaterialPageRoute<void>(
          builder: (_) => ComposePage(
            draft: draft,
            mode: mode,
            owned: owned,
            initialError: initialError,
            repairServerId: repairServerId,
          ),
        ),
      ),
    );
  } catch (e) {
    messenger.showSnackBar(SnackBar(content: Text(errorText(e))));
  } finally {
    _opening = false;
  }
}

/// 写新邮件（`to`：正文里点了 `mailto:` 链接时预填的收件人）
Future<void> openNewMail(
  BuildContext context, {
  required int accountId,
  String? to,
}) => _open(context, ComposeMode.newMail, (repo) async {
  final draft = await repo.newDraft(accountId);
  return to == null ? draft : draft.copyWith(to: to);
});

Future<void> openReply(
  BuildContext context,
  int messageId, {
  bool all = false,
}) => _open(
  context,
  all ? ComposeMode.replyAll : ComposeMode.reply,
  (repo) => repo.replyDraft(messageId, replyAll: all),
);

Future<void> openForward(BuildContext context, int messageId) =>
    _open(context, ComposeMode.forward, (repo) => repo.forwardDraft(messageId));

/// 接着写草稿箱里的草稿。正在等撤销或正在发送的那封不能打开（[initialError]：发送失败后「重新编辑」时显示的原因）
Future<void> openDraft(
  BuildContext context,
  int draftId, {
  String? initialError,
  int? repairServerId,
}) async {
  if (context.read<Outbox>().isBusy(draftId)) {
    ScaffoldMessenger.of(context)
        .showSnackBar(const SnackBar(content: Text('这封邮件正在发送')));
    return;
  }
  await _open(
    context,
    ComposeMode.draft,
    (repo) => repo.loadDraft(draftId),
    owned: false,
    initialError: initialError,
    repairServerId: repairServerId,
  );
}
