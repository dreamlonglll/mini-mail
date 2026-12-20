// 写信：发件账户、收件人、抄送 / 密送（可展开）、主题、纯文本正文，发送。
// 发送按账户来源选路（Rust 侧）：直连账户阻塞到 SMTP 完成（不占界面线程），成功后写入本地「已发送」并排队保存到服务器的
// 「已发送」；经服务器的账户交给邮件服务器发出（服务器负责保存「已发送」）。经服务器发信因令牌失效、证书变化失败时，
// 错误下方给出「重新配对」。

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../data/repository.dart';
import '../state/app_state.dart';
import 'motion.dart';
import 'servers/server_pages.dart';

class ComposePage extends StatefulWidget {
  const ComposePage({super.key, this.initialAccountId, this.initialTo});

  final int? initialAccountId;

  /// 预填的收件人（正文里点了 `mailto:` 链接并确认）
  final String? initialTo;

  @override
  State<ComposePage> createState() => _ComposePageState();
}

class _ComposePageState extends State<ComposePage> {
  final _to = TextEditingController();
  final _cc = TextEditingController();
  final _bcc = TextEditingController();
  final _subject = TextEditingController();
  final _body = TextEditingController();
  int? _accountId;
  bool _showCc = false;
  bool _sending = false;
  String? _error;

  /// 发信失败且要重新配对的邮件服务器
  int? _repairServerId;

  @override
  void initState() {
    super.initState();
    final accounts = context.read<AppState>().accounts;
    _accountId =
        widget.initialAccountId ??
        (accounts.isEmpty ? null : accounts.first.id);
    _to.text = widget.initialTo ?? '';
  }

  @override
  void dispose() {
    _to.dispose();
    _cc.dispose();
    _bcc.dispose();
    _subject.dispose();
    _body.dispose();
    super.dispose();
  }

  Future<void> _send() async {
    final accountId = _accountId;
    if (accountId == null) {
      setState(() => _error = '请先添加邮箱账户');
      return;
    }
    final repo = context.read<AppState>().repo;
    final navigator = Navigator.of(context);
    final messenger = ScaffoldMessenger.of(context);
    setState(() {
      _sending = true;
      _error = null;
      _repairServerId = null;
    });
    try {
      await repo.sendMessage(
        SendRequest(
          accountId: accountId,
          to: _to.text,
          cc: _cc.text,
          bcc: _bcc.text,
          subject: _subject.text,
          body: _body.text,
        ),
      );
      messenger.showSnackBar(const SnackBar(content: Text('邮件已发送并保存到「已发送」')));
      navigator.pop();
    } on SendFailure catch (e) {
      if (mounted) {
        setState(() {
          _error = e.message;
          _repairServerId = e.repairServerId;
        });
      }
    } catch (e) {
      if (mounted) setState(() => _error = errorText(e));
    } finally {
      if (mounted) setState(() => _sending = false);
    }
  }

  @override
  Widget build(BuildContext context) {
    final accounts = context.watch<AppState>().accounts;
    return Scaffold(
      appBar: AppBar(
        title: const Text('写邮件'),
        actions: [
          IconButton(
            tooltip: '发送',
            onPressed: _sending ? null : _send,
            icon: _sending
                ? const SizedBox.square(
                    dimension: 20,
                    child: CircularProgressIndicator(strokeWidth: 2),
                  )
                : const Icon(Icons.send),
          ),
        ],
      ),
      body: ListView(
        padding: const EdgeInsets.all(16),
        children: [
          if (accounts.length > 1)
            DropdownButtonFormField<int>(
              initialValue: _accountId,
              decoration: const InputDecoration(labelText: '发件人'),
              items: [
                for (final a in accounts)
                  DropdownMenuItem(value: a.id, child: Text(a.email)),
              ],
              onChanged: _sending
                  ? null
                  : (value) => setState(() => _accountId = value),
            )
          else if (accounts.length == 1)
            ListTile(
              contentPadding: EdgeInsets.zero,
              title: const Text('发件人'),
              subtitle: Text(accounts.first.email),
            ),
          TextField(
            controller: _to,
            enabled: !_sending,
            keyboardType: TextInputType.emailAddress,
            decoration: InputDecoration(
              labelText: '收件人',
              hintText: '多个地址用逗号或分号分隔',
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
          ),
          Reveal(
            child: _showCc
                ? Column(
                    mainAxisSize: MainAxisSize.min,
                    crossAxisAlignment: CrossAxisAlignment.stretch,
                    children: [
                      TextField(
                        controller: _cc,
                        enabled: !_sending,
                        keyboardType: TextInputType.emailAddress,
                        decoration: const InputDecoration(labelText: '抄送'),
                      ),
                      TextField(
                        controller: _bcc,
                        enabled: !_sending,
                        keyboardType: TextInputType.emailAddress,
                        decoration: const InputDecoration(labelText: '密送'),
                      ),
                    ],
                  )
                : null,
          ),
          TextField(
            controller: _subject,
            enabled: !_sending,
            decoration: const InputDecoration(labelText: '主题'),
          ),
          const SizedBox(height: 12),
          TextField(
            controller: _body,
            enabled: !_sending,
            minLines: 10,
            maxLines: null,
            keyboardType: TextInputType.multiline,
            decoration: const InputDecoration(
              hintText: '正文',
              border: OutlineInputBorder(),
            ),
          ),
          Reveal(child: _error == null ? null : _errorBlock(context, _error!)),
        ],
      ),
    );
  }

  Widget _errorBlock(BuildContext context, String error) {
    final repairServerId = _repairServerId;
    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        const SizedBox(height: 12),
        Text(
          error,
          style: TextStyle(color: Theme.of(context).colorScheme.error),
        ),
        if (repairServerId != null)
          TextButton.icon(
            onPressed: () => openRepairServer(context, repairServerId),
            icon: const Icon(Icons.link),
            label: const Text('重新配对'),
          ),
      ],
    );
  }
}
