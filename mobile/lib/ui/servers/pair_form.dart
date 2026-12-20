// 配对表单（添加账户页的「邮件服务器」、重新配对页共用）：粘贴 `minimail://pair?...` 配对链接，或分别填写服务器地址、
// 配对码与可选的证书指纹；「从剪贴板读取」先在 Rust 侧解析一遍，格式不对当场提示。
//
// 配对在 Rust 侧完成（联网拿设备令牌，令牌写进本机凭据文件），失败不抛异常，结果里带类别、标题与处理建议，
// 这里原样显示成错误卡片（文案与桌面端 `relay_ui` 一致）。配对时报上 Android 设备型号作为设备名，
// 但服务器以 `mail-server pair --name` 指定的名字为准，只有 --name 留空时才用它。
//
// TODO(扫码)：扫描服务器上显示的配对二维码（要相机权限与扫码插件），扫出来的就是同一条配对链接，交给 [PairForm] 即可。

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../../data/repository.dart';
import '../../platform/device_services.dart';
import '../../state/app_state.dart';
import '../motion.dart';

class PairForm extends StatefulWidget {
  const PairForm({
    super.key,
    required this.intro,
    required this.submitLabel,
    required this.onSubmit,
    required this.onPaired,
    this.initialBaseUrl,
    this.initialPin,
  });

  /// 表单上方的说明
  final String intro;

  /// 「开始配对」「重新配对」
  final String submitLabel;

  /// 配对或重新配对；`deviceName` 是登记到服务器上的设备名
  final Future<PairOutcome> Function(PairInput input, String deviceName)
  onSubmit;

  final ValueChanged<MailServerInfo> onPaired;

  /// 分别填写时预填的服务器地址（重新配对时是这台服务器的地址）
  final String? initialBaseUrl;

  /// 分别填写时预填的证书指纹（重新配对时是这台服务器已记下的指纹）。不预填的话，自签名证书的服务器
  /// 只填新配对码会被判为「服务器证书不受信任」；服务器换了证书时用户可以改掉它
  final String? initialPin;

  @override
  State<PairForm> createState() => _PairFormState();
}

class _PairFormState extends State<PairForm> {
  final _link = TextEditingController();
  late final _baseUrl = TextEditingController(text: widget.initialBaseUrl);
  final _code = TextEditingController();
  late final _pin = TextEditingController(text: widget.initialPin);

  /// 分别填写服务器地址和配对码（否则粘贴配对链接）。重新配对时预填了地址和指纹，默认就用分别填写，
  /// 用户只要填新配对码；在粘贴模式下这些预填的值是看不到的
  late bool _manual = widget.initialBaseUrl != null;
  bool _busy = false;
  PairFailure? _failure;
  String _deviceName = '';

  @override
  void initState() {
    super.initState();
    context.read<DeviceServices>().deviceName().then((name) {
      if (mounted) setState(() => _deviceName = name);
    });
  }

  @override
  void dispose() {
    for (final c in [_link, _baseUrl, _code, _pin]) {
      c.dispose();
    }
    super.dispose();
  }

  void _clearFailure() {
    if (_failure != null) setState(() => _failure = null);
  }

  /// 「从剪贴板读取」：放进配对链接框，解析出的地址、配对码与指纹也回填到「分别填写」的输入框
  Future<void> _paste() async {
    final services = context.read<DeviceServices>();
    final repo = context.read<AppState>().repo;
    final messenger = ScaffoldMessenger.of(context);
    final text = (await services.readClipboardText())?.trim() ?? '';
    if (!mounted) return;
    if (text.isEmpty) {
      messenger.showSnackBar(const SnackBar(content: Text('剪贴板里没有文字')));
      return;
    }
    setState(() {
      _manual = false;
      _link.text = text;
      _failure = null;
    });
    try {
      final info = await repo.parsePairLink(text);
      if (!mounted) return;
      setState(() {
        _baseUrl.text = info.baseUrl;
        _code.text = info.code;
        _pin.text = info.pin ?? '';
      });
    } catch (e) {
      if (!mounted) return;
      setState(
        () => _failure = PairFailure(
          kind: PairFailureKind.input,
          title: '请检查填写的内容',
          message: errorText(e),
        ),
      );
    }
  }

  PairInput _input() {
    if (!_manual) {
      return PairInput(link: _link.text, baseUrl: '', code: '');
    }
    final pin = _pin.text.trim();
    return PairInput(
      baseUrl: _baseUrl.text,
      code: _code.text,
      pin: pin.isEmpty ? null : pin,
    );
  }

  Future<void> _submit() async {
    setState(() {
      _busy = true;
      _failure = null;
    });
    try {
      final deviceName = _deviceName.isEmpty
          ? await context.read<DeviceServices>().deviceName()
          : _deviceName;
      final outcome = await widget.onSubmit(_input(), deviceName);
      if (!mounted) return;
      final server = outcome.server;
      if (server != null) {
        widget.onPaired(server);
      } else {
        setState(() => _failure = outcome.failure);
      }
    } catch (e) {
      if (!mounted) return;
      setState(
        () => _failure = PairFailure(
          kind: PairFailureKind.other,
          title: '配对失败',
          message: errorText(e),
        ),
      );
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Text(widget.intro),
        const SizedBox(height: 12),
        // 两种填法高度不同，下面还有按钮：淡入并过渡高度
        FadeSwitch(
          animateSize: true,
          child: Column(
            key: ValueKey(_manual),
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: _manual ? _manualFields() : _linkFields(),
          ),
        ),
        const SizedBox(height: 8),
        // 服务器以 `mail-server pair --name` 指定的名字登记本机，本机自报的名字只在 --name 留空时才用
        if (_deviceName.isNotEmpty)
          Text(
            '本机在服务器上的设备名，以生成配对码时 --name 指定的为准；留空时登记为「$_deviceName」。',
            style: theme.textTheme.bodySmall,
          ),
        const SizedBox(height: 12),
        Reveal(
          child: _failure == null
              ? null
              : Padding(
                  padding: const EdgeInsets.only(bottom: 12),
                  child: PairFailureCard(_failure!),
                ),
        ),
        FilledButton.icon(
          onPressed: _busy ? null : _submit,
          icon: _busy
              ? const SizedBox.square(
                  dimension: 18,
                  child: CircularProgressIndicator(strokeWidth: 2),
                )
              : const Icon(Icons.link),
          label: Text(_busy ? '正在配对…' : widget.submitLabel),
        ),
      ],
    );
  }

  List<Widget> _linkFields() => [
    TextField(
      controller: _link,
      enabled: !_busy,
      autocorrect: false,
      enableSuggestions: false,
      keyboardType: TextInputType.url,
      minLines: 2,
      maxLines: 4,
      decoration: const InputDecoration(
        labelText: '配对链接',
        hintText: 'minimail://pair?url=…&code=…',
        border: OutlineInputBorder(),
      ),
      onChanged: (_) => _clearFailure(),
    ),
    const SizedBox(height: 8),
    Wrap(
      spacing: 8,
      runSpacing: 4,
      children: [
        OutlinedButton.icon(
          onPressed: _busy ? null : _paste,
          icon: const Icon(Icons.content_paste),
          label: const Text('从剪贴板读取'),
        ),
        TextButton(
          onPressed: _busy
              ? null
              : () => setState(() {
                  _manual = true;
                  _failure = null;
                }),
          child: const Text('分别填写服务器地址和配对码'),
        ),
      ],
    ),
  ];

  List<Widget> _manualFields() => [
    TextField(
      controller: _baseUrl,
      enabled: !_busy,
      autocorrect: false,
      keyboardType: TextInputType.url,
      decoration: const InputDecoration(
        labelText: '服务器地址',
        hintText: 'https://mail.example.com:8443',
        border: OutlineInputBorder(),
      ),
      onChanged: (_) => _clearFailure(),
    ),
    const SizedBox(height: 12),
    TextField(
      controller: _code,
      enabled: !_busy,
      autocorrect: false,
      enableSuggestions: false,
      decoration: const InputDecoration(
        labelText: '配对码',
        border: OutlineInputBorder(),
      ),
      onChanged: (_) => _clearFailure(),
    ),
    const SizedBox(height: 12),
    TextField(
      controller: _pin,
      enabled: !_busy,
      autocorrect: false,
      enableSuggestions: false,
      decoration: const InputDecoration(
        labelText: '证书指纹（可选）',
        helperText: 'sha256:…，服务器用自签名证书时填写',
        border: OutlineInputBorder(),
      ),
      onChanged: (_) => _clearFailure(),
    ),
    Align(
      alignment: Alignment.centerLeft,
      child: TextButton(
        onPressed: _busy
            ? null
            : () => setState(() {
                _manual = false;
                _failure = null;
              }),
        child: const Text('改为粘贴配对链接'),
      ),
    ),
  ];
}

/// 配对失败的错误卡片：标题、内核返回的错误、处理建议
class PairFailureCard extends StatelessWidget {
  const PairFailureCard(this.failure, {super.key});

  final PairFailure failure;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final scheme = theme.colorScheme;
    return Card(
      color: scheme.errorContainer,
      margin: EdgeInsets.zero,
      child: Padding(
        padding: const EdgeInsets.all(12),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                Icon(Icons.error_outline, color: scheme.onErrorContainer),
                const SizedBox(width: 8),
                Expanded(
                  child: Text(
                    failure.title,
                    style: theme.textTheme.titleSmall?.copyWith(
                      color: scheme.onErrorContainer,
                    ),
                  ),
                ),
              ],
            ),
            const SizedBox(height: 6),
            Text(
              failure.message,
              style: TextStyle(color: scheme.onErrorContainer),
            ),
            if (failure.hint != null) ...[
              const SizedBox(height: 6),
              Text(
                failure.hint!,
                style: theme.textTheme.bodySmall?.copyWith(
                  color: scheme.onErrorContainer,
                ),
              ),
            ],
          ],
        ),
      ),
    );
  }
}
