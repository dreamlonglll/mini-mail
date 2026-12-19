// 添加账户：直连邮箱（邮箱 + 授权码，按邮箱后缀自动匹配 QQ、163、126、Gmail、Outlook 的服务器配置），
// 先做连接测试（IMAP 登录 + SMTP 握手），通过后保存；没通过时显示详情，用户可以选择「仍然保存」（与桌面端向导一致）。
//
// 「连接邮件服务器」（经 mail-server 收发，配对码 / 二维码）是后续任务的入口，这里先占位。

import 'dart:async';

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../data/repository.dart';
import '../state/app_state.dart';

enum _Source { direct, server }

class AddAccountPage extends StatefulWidget {
  const AddAccountPage({super.key, this.firstRun = false});

  /// 首次进入（还没有任何账户）：没有返回按钮，保存后首页自动切到账户列表
  final bool firstRun;

  @override
  State<AddAccountPage> createState() => _AddAccountPageState();
}

class _AddAccountPageState extends State<AddAccountPage> {
  final _email = TextEditingController();
  final _secret = TextEditingController();
  final _displayName = TextEditingController();
  _Source _source = _Source.direct;
  ProviderInfo? _provider;
  Timer? _detectDebounce;
  bool _busy = false;
  bool _obscure = true;
  String? _error;
  ProbeOutcome? _failedProbe;

  @override
  void dispose() {
    _detectDebounce?.cancel();
    _email.dispose();
    _secret.dispose();
    _displayName.dispose();
    super.dispose();
  }

  void _onEmailChanged(String value) {
    _detectDebounce?.cancel();
    _detectDebounce = Timer(const Duration(milliseconds: 250), () async {
      final repo = context.read<AppState>().repo;
      final provider = await repo.detectProvider(value.trim());
      if (!mounted) return;
      setState(() {
        _provider = provider;
        _failedProbe = null;
      });
    });
  }

  Future<void> _submit({bool skipProbe = false}) async {
    final state = context.read<AppState>();
    final navigator = Navigator.of(context);
    final messenger = ScaffoldMessenger.of(context);
    setState(() {
      _busy = true;
      _error = null;
      if (!skipProbe) _failedProbe = null;
    });
    try {
      final name = _displayName.text.trim();
      final outcome = await state.addDirectAccount(
        email: _email.text,
        secret: _secret.text,
        displayName: name.isEmpty ? null : name,
        skipProbe: skipProbe,
      );
      if (!mounted) return;
      final account = outcome.account;
      if (account == null) {
        setState(() => _failedProbe = outcome.probe);
        return;
      }
      messenger.showSnackBar(
        SnackBar(content: Text('已添加 ${account.email}，正在同步…')),
      );
      if (!widget.firstRun && navigator.canPop()) navigator.pop();
    } catch (e) {
      if (mounted) setState(() => _error = errorText(e));
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      appBar: AppBar(
        title: const Text('添加邮箱账户'),
        automaticallyImplyLeading: !widget.firstRun,
      ),
      body: ListView(
        padding: const EdgeInsets.all(16),
        children: [
          if (widget.firstRun) ...[
            Text(
              '欢迎使用 Mini Mail',
              style: Theme.of(context).textTheme.titleLarge,
            ),
            const SizedBox(height: 4),
            const Text('先添加一个邮箱账户。'),
            const SizedBox(height: 16),
          ],
          SegmentedButton<_Source>(
            segments: const [
              ButtonSegment(
                value: _Source.direct,
                label: Text('直连邮箱'),
                icon: Icon(Icons.alternate_email),
              ),
              ButtonSegment(
                value: _Source.server,
                label: Text('邮件服务器'),
                icon: Icon(Icons.dns_outlined),
              ),
            ],
            selected: {_source},
            onSelectionChanged: _busy
                ? null
                : (value) => setState(() => _source = value.first),
          ),
          const SizedBox(height: 16),
          if (_source == _Source.direct)
            ..._directForm(context)
          else
            _serverPlaceholder(context),
        ],
      ),
    );
  }

  List<Widget> _directForm(BuildContext context) {
    final provider = _provider;
    final secretLabel = provider?.secretLabel ?? '密码 / 授权码';
    return [
      TextField(
        controller: _email,
        enabled: !_busy,
        keyboardType: TextInputType.emailAddress,
        autocorrect: false,
        decoration: const InputDecoration(
          labelText: '邮箱地址',
          hintText: 'name@qq.com',
          border: OutlineInputBorder(),
        ),
        onChanged: _onEmailChanged,
      ),
      const SizedBox(height: 12),
      if (provider != null)
        Card(
          child: Padding(
            padding: const EdgeInsets.all(12),
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(
                  '已识别：${provider.name}',
                  style: Theme.of(context).textTheme.titleSmall,
                ),
                const SizedBox(height: 4),
                Text('收信 ${provider.imapHost} · 发信 ${provider.smtpHost}'),
                const SizedBox(height: 4),
                Text(provider.secretHint),
                if (provider.guideUrl != null) ...[
                  const SizedBox(height: 4),
                  SelectableText('申请地址：${provider.guideUrl}'),
                ],
              ],
            ),
          ),
        )
      else if (_email.text.contains('@'))
        const Text('暂只支持自动配置 QQ、163、126、Gmail、Outlook 邮箱。'),
      const SizedBox(height: 12),
      TextField(
        controller: _secret,
        enabled: !_busy,
        obscureText: _obscure,
        autocorrect: false,
        enableSuggestions: false,
        decoration: InputDecoration(
          labelText: secretLabel,
          border: const OutlineInputBorder(),
          suffixIcon: IconButton(
            tooltip: _obscure ? '显示' : '隐藏',
            icon: Icon(_obscure ? Icons.visibility : Icons.visibility_off),
            onPressed: () => setState(() => _obscure = !_obscure),
          ),
        ),
      ),
      const SizedBox(height: 12),
      TextField(
        controller: _displayName,
        enabled: !_busy,
        decoration: const InputDecoration(
          labelText: '发件人名称（可选）',
          border: OutlineInputBorder(),
        ),
      ),
      const SizedBox(height: 16),
      if (_error != null) ...[
        Text(
          _error!,
          style: TextStyle(color: Theme.of(context).colorScheme.error),
        ),
        const SizedBox(height: 12),
      ],
      if (_failedProbe != null) ...[
        _ProbeResultCard(_failedProbe!),
        const SizedBox(height: 12),
      ],
      FilledButton.icon(
        onPressed: _busy ? null : () => _submit(),
        icon: _busy
            ? const SizedBox.square(
                dimension: 18,
                child: CircularProgressIndicator(strokeWidth: 2),
              )
            : const Icon(Icons.check),
        label: Text(_busy ? '正在测试连接…' : '测试连接并添加'),
      ),
      if (_failedProbe != null && !_busy) ...[
        const SizedBox(height: 8),
        OutlinedButton(
          onPressed: () => _submit(skipProbe: true),
          child: const Text('仍然保存'),
        ),
      ],
    ];
  }

  Widget _serverPlaceholder(BuildContext context) => const Card(
    child: Padding(
      padding: EdgeInsets.all(16),
      child: Text(
        '经 mail-server 收发（例如在国内也能收 Gmail）的账户即将支持：'
        '届时在这里扫描服务器上显示的配对二维码，或粘贴配对链接。',
      ),
    ),
  );
}

class _ProbeResultCard extends StatelessWidget {
  const _ProbeResultCard(this.probe);

  final ProbeOutcome probe;

  @override
  Widget build(BuildContext context) {
    final scheme = Theme.of(context).colorScheme;
    Widget line(String name, bool ok, String detail) => ListTile(
      dense: true,
      contentPadding: EdgeInsets.zero,
      leading: Icon(
        ok ? Icons.check_circle : Icons.error,
        color: ok ? scheme.primary : scheme.error,
      ),
      title: Text('$name：${ok ? '通过' : '未通过'}'),
      subtitle: Text(detail),
    );
    return Card(
      child: Padding(
        padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 4),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            line('收信（IMAP）', probe.imapOk, probe.imapDetail),
            line('发信（SMTP）', probe.smtpOk, probe.smtpDetail),
          ],
        ),
      ),
    );
  }
}
