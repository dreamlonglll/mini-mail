// 发件人与签名：发信时显示的名字，以及新邮件、回复、转发时自动加在正文开头的纯文本签名（与桌面端账户设置一致）。
// 只保存在本机：经服务器收发的账户也一样，由本机发信时写进邮件。
//
// 动效：保存按钮在文字与转圈之间切换用 IconSwap（按钮占满一行，换内容时不变形）；保存失败的提示用 Reveal 展开；
// 有没保存的修改时返回先确认（框架自带的对话框过渡）。

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../data/repository.dart';
import '../state/app_state.dart';
import 'motion.dart';

class AccountProfilePage extends StatefulWidget {
  const AccountProfilePage({super.key, required this.accountId});

  final int accountId;

  @override
  State<AccountProfilePage> createState() => _AccountProfilePageState();
}

class _AccountProfilePageState extends State<AccountProfilePage> {
  final _name = TextEditingController();
  final _signature = TextEditingController();
  late final String _initialName;
  late final String _initialSignature;
  bool _saving = false;
  bool _leaving = false;
  String? _error;

  @override
  void initState() {
    super.initState();
    final account = context.read<AppState>().accountById(widget.accountId);
    _initialName = account?.displayName ?? '';
    _initialSignature = account?.signature ?? '';
    _name.text = _initialName;
    _signature.text = _initialSignature;
    // 有没有修改决定返回时要不要确认
    _name.addListener(_onEdit);
    _signature.addListener(_onEdit);
  }

  @override
  void dispose() {
    _name.dispose();
    _signature.dispose();
    super.dispose();
  }

  bool _wasChanged = false;

  bool get _changed =>
      _name.text != _initialName || _signature.text != _initialSignature;

  void _onEdit() {
    if (_changed != _wasChanged) setState(() => _wasChanged = _changed);
  }

  Future<void> _save() async {
    final state = context.read<AppState>();
    final messenger = ScaffoldMessenger.of(context);
    final navigator = Navigator.of(context);
    setState(() {
      _saving = true;
      _error = null;
    });
    try {
      await state.updateAccountProfile(
        widget.accountId,
        displayName: _name.text.trim(),
        signature: _signature.text.trim(),
      );
      if (!mounted) return;
      _leaving = true;
      navigator.pop();
      messenger.showSnackBar(const SnackBar(content: Text('已保存发件人名称与签名')));
    } catch (e) {
      if (!mounted) return;
      setState(() {
        _saving = false;
        _error = errorText(e);
      });
    }
  }

  Future<void> _confirmLeave() async {
    final navigator = Navigator.of(context);
    final leave = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('放弃修改？'),
        content: const Text('发件人名称与签名的修改还没有保存。'),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(ctx, false),
            child: const Text('继续编辑'),
          ),
          FilledButton(
            onPressed: () => Navigator.pop(ctx, true),
            child: const Text('放弃'),
          ),
        ],
      ),
    );
    if (leave == true && mounted) {
      _leaving = true;
      navigator.pop();
    }
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final account = context.select<AppState, AccountInfo?>(
      (s) => s.accountById(widget.accountId),
    );
    // 保存中不让返回：保存成功后由这里关闭页面
    return PopScope(
      canPop: !_saving && !_wasChanged,
      onPopInvokedWithResult: (didPop, _) {
        if (!didPop && !_saving && !_leaving) _confirmLeave();
      },
      child: Scaffold(
        appBar: AppBar(title: const Text('发件人与签名')),
        body: account == null
            ? const Center(child: Text('这个账户已不存在'))
            : ListView(
                padding: const EdgeInsets.all(16),
                children: [
                  Text(account.email, style: theme.textTheme.titleMedium),
                  const SizedBox(height: 16),
                  TextField(
                    controller: _name,
                    enabled: !_saving,
                    textInputAction: TextInputAction.next,
                    decoration: const InputDecoration(
                      labelText: '发件人名称',
                      hintText: '发信时显示的姓名',
                    ),
                  ),
                  const SizedBox(height: 16),
                  TextField(
                    controller: _signature,
                    enabled: !_saving,
                    minLines: 4,
                    maxLines: null,
                    keyboardType: TextInputType.multiline,
                    decoration: const InputDecoration(
                      labelText: '邮件签名',
                      hintText: '新建、回复或转发邮件时自动附带的纯文本签名',
                      alignLabelWithHint: true,
                      border: OutlineInputBorder(),
                    ),
                  ),
                  const SizedBox(height: 8),
                  Text(
                    '只保存在本机，不会同步到邮件服务器或其它设备。',
                    style: theme.textTheme.bodySmall?.copyWith(
                      color: theme.colorScheme.onSurfaceVariant,
                    ),
                  ),
                  Reveal(
                    child: _error == null
                        ? null
                        : Padding(
                            padding: const EdgeInsets.only(top: 12),
                            child: Text(
                              _error!,
                              style: TextStyle(color: theme.colorScheme.error),
                            ),
                          ),
                  ),
                  const SizedBox(height: 24),
                  SizedBox(
                    width: double.infinity,
                    child: FilledButton(
                      onPressed: _saving ? null : _save,
                      child: IconSwap(
                        child: _saving
                            ? const SizedBox.square(
                                key: ValueKey('saving'),
                                dimension: 20,
                                child: CircularProgressIndicator(
                                  strokeWidth: 2,
                                ),
                              )
                            : const Text('保存', key: ValueKey('save')),
                      ),
                    ),
                  ),
                ],
              ),
      ),
    );
  }
}
