// 打开链接、附件前的二次确认（桌面端 `crates/mini-mail/src/app/open_confirm.rs`）：完整展示即将打开的真实地址 /
// 文件名，有风险时醒目警告、确认按钮标红；用户确认后才真正打开。
//
// 弹出后 400ms 内忽略确认：双击链接或附件时，第二下会落到刚弹出的确认框上，不忽略就成了误点确认。

import 'dart:async';

import 'package:flutter/services.dart';
import 'package:material_ui/material_ui.dart';

import '../data/repository.dart';
import 'format.dart';

const Duration _doubleTapGuard = Duration(milliseconds: 400);

/// 打开链接前的确认。返回是否确认打开
Future<bool> confirmOpenLink(BuildContext context, LinkCheck link) async {
  final ok = await showDialog<bool>(
    context: context,
    builder: (_) => _OpenConfirmDialog(
      title: link.isMailto ? '给这个地址写邮件？' : '打开外部链接？',
      hint: link.isMailto ? '将新建一封邮件，完整链接：' : '将在系统浏览器中打开，完整链接：',
      warning: link.warning,
      confirmLabel: link.isMailto ? '写邮件' : '打开链接',
      copyText: link.url,
      content: _UrlText(url: link.url, host: link.host),
    ),
  );
  return ok ?? false;
}

/// 打开附件前的确认（危险类型醒目警告）。返回是否确认打开
Future<bool> confirmOpenAttachment(
  BuildContext context,
  AttachmentInfo attachment,
) async {
  final theme = Theme.of(context);
  final ok = await showDialog<bool>(
    context: context,
    builder: (_) => _OpenConfirmDialog(
      title: '打开附件？',
      hint: '将交给你选择的应用打开（${sizeText(attachment.size)}），完整文件名：',
      warning: attachment.dangerous
          ? '此类文件可能包含宏、脚本或可执行内容，请仅在确认发件人可信时打开。'
          : null,
      confirmLabel: '打开附件',
      content: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          SelectableText(
            attachment.safeName,
            style: const TextStyle(fontWeight: FontWeight.w600),
          ),
          const SizedBox(height: 4),
          Text(attachment.mimeType, style: theme.textTheme.bodySmall),
        ],
      ),
    ),
  );
  return ok ?? false;
}

class _OpenConfirmDialog extends StatefulWidget {
  const _OpenConfirmDialog({
    required this.title,
    required this.hint,
    required this.warning,
    required this.confirmLabel,
    required this.content,
    this.copyText,
  });

  final String title;
  final String hint;
  final String? warning;
  final String confirmLabel;
  final Widget content;

  /// 不为空时显示「复制链接」
  final String? copyText;

  @override
  State<_OpenConfirmDialog> createState() => _OpenConfirmDialogState();
}

class _OpenConfirmDialogState extends State<_OpenConfirmDialog> {
  bool _armed = false;
  bool _copied = false;
  Timer? _guard;

  @override
  void initState() {
    super.initState();
    _guard = Timer(_doubleTapGuard, () => _armed = true);
  }

  @override
  void dispose() {
    _guard?.cancel();
    super.dispose();
  }

  Future<void> _copy() async {
    await Clipboard.setData(ClipboardData(text: widget.copyText!));
    if (mounted) setState(() => _copied = true);
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final scheme = theme.colorScheme;
    final warning = widget.warning;
    final risky = warning != null;
    return AlertDialog(
      title: Text(widget.title),
      content: SingleChildScrollView(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            if (risky) ...[
              Container(
                padding: const EdgeInsets.all(12),
                decoration: BoxDecoration(
                  color: scheme.errorContainer,
                  borderRadius: BorderRadius.circular(8),
                ),
                child: Row(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Icon(
                      Icons.warning_amber_rounded,
                      color: scheme.onErrorContainer,
                    ),
                    const SizedBox(width: 8),
                    Expanded(
                      child: Text(
                        warning,
                        style: TextStyle(color: scheme.onErrorContainer),
                      ),
                    ),
                  ],
                ),
              ),
              const SizedBox(height: 12),
            ],
            Text(widget.hint, style: theme.textTheme.bodySmall),
            const SizedBox(height: 8),
            // 地址可能很长：限制高度、在框内滚动，按钮始终留在可视区内
            Container(
              constraints: const BoxConstraints(maxHeight: 180),
              padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 10),
              decoration: BoxDecoration(
                color: scheme.surfaceContainerHighest,
                borderRadius: BorderRadius.circular(8),
                border: Border.all(
                  color: risky ? scheme.error : scheme.outlineVariant,
                ),
              ),
              child: SingleChildScrollView(child: widget.content),
            ),
          ],
        ),
      ),
      actions: [
        if (widget.copyText != null)
          TextButton(onPressed: _copy, child: Text(_copied ? '已复制' : '复制链接')),
        TextButton(
          // 有风险时默认聚焦「取消」，避免顺手按回车就打开
          autofocus: risky,
          onPressed: () => Navigator.pop(context, false),
          child: const Text('取消'),
        ),
        FilledButton(
          autofocus: !risky,
          style: risky
              ? FilledButton.styleFrom(
                  backgroundColor: scheme.error,
                  foregroundColor: scheme.onError,
                )
              : null,
          onPressed: () {
            if (_armed) Navigator.pop(context, true);
          },
          child: Text(widget.confirmLabel),
        ),
      ],
    );
  }
}

/// 地址分三段显示：协议等前缀淡色、真实主机名加粗（钓鱼链接最要紧的就是看清它）、其余照常
class _UrlText extends StatelessWidget {
  const _UrlText({required this.url, required this.host});

  final String url;
  final String? host;

  @override
  Widget build(BuildContext context) {
    final muted = Theme.of(context).colorScheme.onSurfaceVariant;
    final host = this.host;
    final schemeEnd = url.indexOf('://');
    final at = host == null || schemeEnd < 0
        ? -1
        : url.indexOf(host, schemeEnd + 3);
    if (at < 0) return SelectableText(url);
    return SelectableText.rich(
      TextSpan(
        children: [
          TextSpan(
            text: url.substring(0, at),
            style: TextStyle(color: muted),
          ),
          TextSpan(
            text: host,
            style: const TextStyle(fontWeight: FontWeight.bold),
          ),
          TextSpan(text: url.substring(at + host!.length)),
        ],
      ),
    );
  }
}
