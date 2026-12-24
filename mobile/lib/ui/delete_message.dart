// 删除邮件：列表左滑与阅读页共用。
//
// 普通删除（移到「已删除」）先从列表收起，几秒内可以在底部提示条撤销，之后才真正删（services/pending_deletes.dart）。
// 已经在「已删除」里的邮件再删就是彻底删除：先弹确认，确认后立即删，不走撤销。

import 'package:material_ui/material_ui.dart';

import '../services/outbox.dart';
import '../services/pending_deletes.dart';

/// 安排删除并给出可以撤销的提示条。发起的页面随后可能就关了，要用到的由调用方先取好传进来
void deleteWithUndo(
  int messageId, {
  required PendingDeletes deletes,
  required Outbox outbox,
  required ScaffoldMessengerState messenger,
}) {
  deletes.schedule(
    messageId,
    onFailed: (error) => showDeleteFailed(messenger, error),
  );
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
          if (deletes.undo(messageId)) return;
          messenger.showSnackBar(
            const SnackBar(content: Text('已经删除，可以在「已删除」里找到')),
          );
        },
      ),
    ),
  );
}

void showDeleteFailed(ScaffoldMessengerState messenger, String error) =>
    messenger.showSnackBar(SnackBar(content: Text('删除失败：$error')));

/// 彻底删除前的确认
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
