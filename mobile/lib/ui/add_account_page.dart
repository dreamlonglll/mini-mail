// 添加账户：直连邮箱（邮箱 + 授权码，按邮箱后缀自动匹配 QQ、163、126、Gmail、Outlook 的服务器配置），
// 先做连接测试（IMAP 登录 + SMTP 握手），通过后保存；没通过时显示详情，用户可以选择「仍然保存」（与桌面端向导一致）。
//
// 手动设置服务器：邮箱没有匹配到预设时自动展开，匹配到预设时也可以主动选「手动设置服务器」（预填预设的服务器）。
// 填写登录用户名（可选）、IMAP / SMTP 的主机、端口、加密方式（SSL/TLS、STARTTLS、不加密），参数由 Rust 侧校验，
// 之后同样先测试连接再保存。
//
// 「邮件服务器」（经自己部署的 mail-server 收发）：粘贴配对链接或分别填写地址与配对码，配对成功后列出服务器上
// 本设备可见的账户，勾选后添加（与桌面端向导一致）。扫码配对见 servers/pair_form.dart 里的 TODO。

import 'dart:async';

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../data/repository.dart';
import '../state/app_state.dart';
import 'motion.dart';
import 'servers/pair_form.dart';
import 'servers/remote_account_picker.dart';

enum _Source { direct, server }

/// 加密方式改变时，端口还是旧加密方式的默认端口就换成新的默认端口
int _defaultImapPort(ServerSecurity security) =>
    security == ServerSecurity.tls ? 993 : 143;

int _defaultSmtpPort(ServerSecurity security) => switch (security) {
  ServerSecurity.tls => 465,
  ServerSecurity.startTls => 587,
  ServerSecurity.none => 25,
};

class AddAccountPage extends StatefulWidget {
  const AddAccountPage({
    super.key,
    this.firstRun = false,
    this.startWithServer = false,
  });

  /// 首次进入（还没有任何账户）：没有返回按钮，保存后首页自动切到账户列表
  final bool firstRun;

  /// 一进来就选中「邮件服务器」（从服务器管理页「连接邮件服务器」进入）
  final bool startWithServer;

  @override
  State<AddAccountPage> createState() => _AddAccountPageState();
}

class _AddAccountPageState extends State<AddAccountPage> {
  final _email = TextEditingController();
  final _secret = TextEditingController();
  final _displayName = TextEditingController();
  final _login = TextEditingController();
  final _imapHost = TextEditingController();
  final _imapPort = TextEditingController(text: '993');
  final _smtpHost = TextEditingController();
  final _smtpPort = TextEditingController(text: '465');
  ServerSecurity _imapSecurity = ServerSecurity.tls;
  ServerSecurity _smtpSecurity = ServerSecurity.tls;
  late _Source _source = widget.startWithServer
      ? _Source.server
      : _Source.direct;
  ProviderInfo? _provider;

  /// 刚配对成功的邮件服务器（接着勾选它上面的账户）
  MailServerInfo? _paired;

  /// 预设匹配结果对应的邮箱（防抖期间输入框里的内容可能已经变了）
  String? _detectedEmail;

  /// 用户主动选了「手动设置服务器」
  bool _manualChosen = false;
  Timer? _detectDebounce;
  bool _busy = false;
  bool _obscure = true;
  String? _error;
  ProbeOutcome? _failedProbe;

  @override
  void dispose() {
    _detectDebounce?.cancel();
    for (final c in [
      _email,
      _secret,
      _displayName,
      _login,
      _imapHost,
      _imapPort,
      _smtpHost,
      _smtpPort,
    ]) {
      c.dispose();
    }
    super.dispose();
  }

  /// 邮箱已经输完整（有 @ 和带点的域名）、匹配过预设但没有匹配上
  bool get _noPreset {
    final email = _email.text.trim();
    final at = email.indexOf('@');
    return _provider == null &&
        _detectedEmail == email &&
        at > 0 &&
        email.substring(at + 1).contains('.');
  }

  bool get _manual => _manualChosen || _noPreset;

  void _onEmailChanged(String value) {
    _detectDebounce?.cancel();
    _detectDebounce = Timer(const Duration(milliseconds: 250), () async {
      final repo = context.read<AppState>().repo;
      final email = value.trim();
      final provider = await repo.detectProvider(email);
      if (!mounted) return;
      setState(() {
        _provider = provider;
        _detectedEmail = email;
        _failedProbe = null;
      });
    });
  }

  void _invalidateProbe() {
    if (_failedProbe != null) setState(() => _failedProbe = null);
  }

  /// 「手动设置服务器」：匹配到预设时预填预设的服务器，之后由用户修改
  void _chooseManual() {
    final provider = _provider;
    setState(() {
      _manualChosen = true;
      _failedProbe = null;
      if (provider != null && _imapHost.text.trim().isEmpty) {
        _imapHost.text = provider.imapHost;
        _imapPort.text = '${provider.imapPort}';
        _imapSecurity = provider.imapSecurity;
        _smtpHost.text = provider.smtpHost;
        _smtpPort.text = '${provider.smtpPort}';
        _smtpSecurity = provider.smtpSecurity;
      }
    });
  }

  void _setImapSecurity(ServerSecurity security) {
    setState(() {
      if (_imapPort.text.trim() == '${_defaultImapPort(_imapSecurity)}') {
        _imapPort.text = '${_defaultImapPort(security)}';
      }
      _imapSecurity = security;
      _failedProbe = null;
    });
  }

  void _setSmtpSecurity(ServerSecurity security) {
    setState(() {
      if (_smtpPort.text.trim() == '${_defaultSmtpPort(_smtpSecurity)}') {
        _smtpPort.text = '${_defaultSmtpPort(security)}';
      }
      _smtpSecurity = security;
      _failedProbe = null;
    });
  }

  /// 端口原样交给 Rust 校验；不是整数（或明显越界）时传 0，由 Rust 给出「端口需为 1–65535 之间的整数」
  static int _port(TextEditingController c) {
    final port = int.tryParse(c.text.trim());
    return port == null || port < 0 || port > 0xFFFFFF ? 0 : port;
  }

  ManualAccountRequest _manualRequest() {
    final name = _displayName.text.trim();
    final login = _login.text.trim();
    return ManualAccountRequest(
      email: _email.text,
      login: login.isEmpty ? null : login,
      secret: _secret.text,
      displayName: name.isEmpty ? null : name,
      imap: ServerSettings(
        host: _imapHost.text,
        port: _port(_imapPort),
        security: _imapSecurity,
      ),
      smtp: ServerSettings(
        host: _smtpHost.text,
        port: _port(_smtpPort),
        security: _smtpSecurity,
      ),
    );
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
      final outcome = _manual
          ? await state.addManualAccount(_manualRequest(), skipProbe: skipProbe)
          : await state.addDirectAccount(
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
      // 表单不长，整页一起滚动（不用 ListView：滚出屏幕的输入框不会被回收）
      body: SingleChildScrollView(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            if (widget.firstRun) const _Welcome(),
            SegmentedButton<_Source>(
              expandedInsets: EdgeInsets.zero,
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
            FadeSwitch(
              child: _source == _Source.direct
                  ? Column(
                      key: const ValueKey(_Source.direct),
                      mainAxisSize: MainAxisSize.min,
                      crossAxisAlignment: CrossAxisAlignment.stretch,
                      children: _directForm(context),
                    )
                  : KeyedSubtree(
                      key: const ValueKey(_Source.server),
                      child: _serverForm(context),
                    ),
            ),
          ],
        ),
      ),
    );
  }

  List<Widget> _directForm(BuildContext context) {
    final provider = _provider;
    final manual = _manual;
    final secretLabel = manual
        ? '密码 / 授权码'
        : provider?.secretLabel ?? '密码 / 授权码';
    return [
      TextField(
        controller: _email,
        enabled: !_busy,
        keyboardType: TextInputType.emailAddress,
        autocorrect: false,
        decoration: const InputDecoration(
          labelText: '邮箱地址',
          hintText: 'name@qq.com',
        ),
        onChanged: _onEmailChanged,
      ),
      const SizedBox(height: 12),
      // 识别结果在输入邮箱后异步出现、手动设置段落随选择展开：都展开出现，不把下面的输入框一下顶开
      Reveal(
        child: provider != null && !_manualChosen
            ? Card(
                margin: const EdgeInsets.only(bottom: 12),
                child: Padding(
                  padding: const EdgeInsets.fromLTRB(12, 12, 12, 4),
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
                      Align(
                        alignment: Alignment.centerRight,
                        child: TextButton(
                          onPressed: _busy ? null : _chooseManual,
                          child: const Text('手动设置服务器'),
                        ),
                      ),
                    ],
                  ),
                ),
              )
            : null,
      ),
      Reveal(
        child: manual
            ? Column(
                mainAxisSize: MainAxisSize.min,
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  ..._manualFields(context),
                  const SizedBox(height: 12),
                ],
              )
            : null,
      ),
      TextField(
        controller: _secret,
        enabled: !_busy,
        obscureText: _obscure,
        autocorrect: false,
        enableSuggestions: false,
        decoration: InputDecoration(
          labelText: secretLabel,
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
        decoration: const InputDecoration(labelText: '发件人名称（可选）'),
      ),
      const SizedBox(height: 16),
      Reveal(
        child: _error == null
            ? null
            : Padding(
                padding: const EdgeInsets.only(bottom: 12),
                child: Text(
                  _error!,
                  style: TextStyle(color: Theme.of(context).colorScheme.error),
                ),
              ),
      ),
      Reveal(
        child: _failedProbe == null
            ? null
            : Padding(
                padding: const EdgeInsets.only(bottom: 12),
                child: _ProbeResultCard(_failedProbe!),
              ),
      ),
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
      Reveal(
        child: _failedProbe != null && !_busy
            ? Padding(
                padding: const EdgeInsets.only(top: 8),
                child: OutlinedButton(
                  onPressed: () => _submit(skipProbe: true),
                  child: const Text('仍然保存'),
                ),
              )
            : null,
      ),
    ];
  }

  List<Widget> _manualFields(BuildContext context) {
    final theme = Theme.of(context);
    final email = _email.text.trim();
    final at = email.indexOf('@');
    final domain = at > 0 ? email.substring(at + 1) : 'example.com';
    return [
      Row(
        children: [
          Expanded(
            child: Text(
              _manualChosen ? '手动设置服务器' : '没有「$domain」的预设配置，请手动填写服务器',
              style: theme.textTheme.titleSmall,
            ),
          ),
          if (_manualChosen && _provider != null)
            TextButton(
              onPressed: _busy
                  ? null
                  : () => setState(() {
                      _manualChosen = false;
                      _failedProbe = null;
                    }),
              child: const Text('使用预设配置'),
            ),
        ],
      ),
      const SizedBox(height: 4),
      Text('服务器地址、端口与加密方式可以在邮箱服务商的帮助页面找到。', style: theme.textTheme.bodySmall),
      const SizedBox(height: 12),
      TextField(
        controller: _login,
        enabled: !_busy,
        autocorrect: false,
        decoration: const InputDecoration(
          labelText: '登录用户名（可选）',
          hintText: '通常与邮箱地址相同',
        ),
        onChanged: (_) => _invalidateProbe(),
      ),
      const SizedBox(height: 12),
      _ServerFields(
        label: 'IMAP',
        description: '收信服务器',
        host: _imapHost,
        hostHint: 'imap.$domain',
        port: _imapPort,
        security: _imapSecurity,
        enabled: !_busy,
        onSecurityChanged: _setImapSecurity,
        onEdited: _invalidateProbe,
      ),
      const SizedBox(height: 12),
      _ServerFields(
        label: 'SMTP',
        description: '发信服务器',
        host: _smtpHost,
        hostHint: 'smtp.$domain',
        port: _smtpPort,
        security: _smtpSecurity,
        enabled: !_busy,
        onSecurityChanged: _setSmtpSecurity,
        onEdited: _invalidateProbe,
      ),
      Reveal(
        child:
            _imapSecurity == ServerSecurity.none ||
                _smtpSecurity == ServerSecurity.none
            ? Padding(
                padding: const EdgeInsets.only(top: 8),
                child: Text(
                  '不加密时密码与邮件会以明文在网络上传输，只建议用于本机测试服务器。',
                  style: TextStyle(color: theme.colorScheme.error),
                ),
              )
            : null,
      ),
    ];
  }

  /// 「邮件服务器」：先配对，成功后勾选服务器上的账户添加
  Widget _serverForm(BuildContext context) {
    final state = context.read<AppState>();
    final paired = _paired;
    // 配对成功后换成「已配对 + 勾选账户」，淡入
    return FadeSwitch(
      child: paired == null
          ? PairForm(
              key: const ValueKey('pair-form'),
              intro:
                  '在服务器上执行 mail-server pair，把输出的配对链接粘贴到下面；'
                  '也可以分别填写服务器地址和配对码。收发都由服务器完成，本机不保存邮箱密码。',
              submitLabel: '开始配对',
              onSubmit: (input, deviceName) =>
                  state.pairServer(input, deviceName: deviceName),
              onPaired: (server) => setState(() => _paired = server),
            )
          : _pairedView(context, paired),
    );
  }

  Widget _pairedView(BuildContext context, MailServerInfo paired) {
    final navigator = Navigator.of(context);
    return Column(
      key: ValueKey('paired-${paired.id}'),
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Card(
          margin: EdgeInsets.zero,
          child: ListTile(
            leading: Icon(
              Icons.check_circle,
              color: Theme.of(context).colorScheme.primary,
            ),
            title: Text('已配对邮件服务器「${paired.name}」'),
            subtitle: Text(paired.baseUrl),
          ),
        ),
        const SizedBox(height: 16),
        RemoteAccountPicker(
          serverId: paired.id,
          onAdded: (added) {
            ScaffoldMessenger.of(context).showSnackBar(
              SnackBar(
                content: Text(
                  '已添加经服务器收发的账户：${added.map((a) => a.email).join('、')}',
                ),
              ),
            );
            if (!widget.firstRun && navigator.canPop()) navigator.pop();
          },
        ),
        if (!widget.firstRun) ...[
          const SizedBox(height: 8),
          TextButton(
            onPressed: () => navigator.maybePop(),
            child: const Text('稍后再说'),
          ),
        ],
      ],
    );
  }
}

/// 首次进入时表单上方的欢迎：图标、标题、说明依次出现（一辈子看一次）。下面的表单不参与，一打开就能填
class _Welcome extends StatelessWidget {
  const _Welcome();

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final scheme = theme.colorScheme;
    return Padding(
      padding: const EdgeInsets.only(top: 8, bottom: 24),
      child: WelcomeEntrance(
        children: [
          Center(
            child: Container(
              width: 72,
              height: 72,
              margin: const EdgeInsets.only(bottom: 16),
              decoration: BoxDecoration(
                color: scheme.primary,
                borderRadius: BorderRadius.circular(20),
              ),
              child: Icon(
                Icons.mail_outline_rounded,
                size: 40,
                color: scheme.onPrimary,
              ),
            ),
          ),
          Text(
            '欢迎使用 Mini Mail',
            textAlign: TextAlign.center,
            style: theme.textTheme.headlineSmall,
          ),
          Padding(
            padding: const EdgeInsets.only(top: 4),
            child: Text(
              '先添加一个邮箱账户。',
              textAlign: TextAlign.center,
              style: theme.textTheme.bodyMedium?.copyWith(
                color: scheme.onSurfaceVariant,
              ),
            ),
          ),
        ],
      ),
    );
  }
}

/// 一台服务器的主机、端口与加密方式
class _ServerFields extends StatelessWidget {
  const _ServerFields({
    required this.label,
    required this.description,
    required this.host,
    required this.hostHint,
    required this.port,
    required this.security,
    required this.enabled,
    required this.onSecurityChanged,
    required this.onEdited,
  });

  /// 「IMAP」「SMTP」
  final String label;
  final String description;
  final TextEditingController host;
  final String hostHint;
  final TextEditingController port;
  final ServerSecurity security;
  final bool enabled;
  final ValueChanged<ServerSecurity> onSecurityChanged;
  final VoidCallback onEdited;

  @override
  Widget build(BuildContext context) => Column(
    crossAxisAlignment: CrossAxisAlignment.start,
    children: [
      Row(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Expanded(
            child: TextField(
              controller: host,
              enabled: enabled,
              autocorrect: false,
              keyboardType: TextInputType.url,
              decoration: InputDecoration(
                labelText: '$label 服务器',
                hintText: hostHint,
                helperText: description,
              ),
              onChanged: (_) => onEdited(),
            ),
          ),
          const SizedBox(width: 8),
          SizedBox(
            width: 100,
            child: TextField(
              controller: port,
              enabled: enabled,
              keyboardType: TextInputType.number,
              decoration: InputDecoration(labelText: '$label 端口'),
              onChanged: (_) => onEdited(),
            ),
          ),
        ],
      ),
      const SizedBox(height: 8),
      SegmentedButton<ServerSecurity>(
        showSelectedIcon: false,
        segments: const [
          ButtonSegment(value: ServerSecurity.tls, label: Text('SSL/TLS')),
          ButtonSegment(
            value: ServerSecurity.startTls,
            label: Text('STARTTLS'),
          ),
          ButtonSegment(value: ServerSecurity.none, label: Text('无加密')),
        ],
        selected: {security},
        onSelectionChanged: enabled
            ? (value) => onSecurityChanged(value.first)
            : null,
      ),
    ],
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
