// 服务器上的账户：勾选要经这台服务器收发的账户并添加（配对成功后、服务器详情里「从此服务器添加账户」共用）。
//
// 每一行的状态与说明由 Rust 侧标注（与桌面端一致）：已添加到本机、本机已有同一邮箱的直连账户、已经经别的服务器添加；
// 这些行锁定不能勾选。服务器上这个邮箱授权失效或同步出错时在说明里提示（仍可添加）。

import 'package:material_ui/material_ui.dart';
import 'package:provider/provider.dart';

import '../../data/repository.dart';
import '../../state/app_state.dart';
import '../motion.dart';

class RemoteAccountPicker extends StatefulWidget {
  const RemoteAccountPicker({
    super.key,
    required this.serverId,
    required this.onAdded,
  });

  final int serverId;

  /// 添加成功后的本机账户
  final ValueChanged<List<AccountInfo>> onAdded;

  @override
  State<RemoteAccountPicker> createState() => _RemoteAccountPickerState();
}

class _RemoteAccountPickerState extends State<RemoteAccountPicker> {
  List<RemoteAccountItem>? _items;
  String? _loadError;
  final Set<int> _selected = {};
  bool _busy = false;
  String? _error;

  @override
  void initState() {
    super.initState();
    _load();
  }

  Future<void> _load() async {
    setState(() {
      _items = null;
      _loadError = null;
      _error = null;
    });
    try {
      final items = await context.read<AppState>().repo.listRemoteAccounts(
        widget.serverId,
      );
      if (!mounted) return;
      setState(() {
        _items = items;
        // 默认勾上全部可以添加的
        _selected
          ..clear()
          ..addAll([
            for (final item in items)
              if (item.canAdd) item.remoteId,
          ]);
      });
    } catch (e) {
      if (!mounted) return;
      setState(() => _loadError = errorText(e));
    }
  }

  Future<void> _add() async {
    final state = context.read<AppState>();
    setState(() {
      _busy = true;
      _error = null;
    });
    try {
      final ids = [
        for (final item in _items ?? const <RemoteAccountItem>[])
          if (_selected.contains(item.remoteId)) item.remoteId,
      ];
      final added = await state.addRemoteAccounts(widget.serverId, ids);
      if (!mounted) return;
      widget.onAdded(added);
    } catch (e) {
      if (mounted) setState(() => _error = errorText(e));
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  /// 「正在读取」与读到的账户列表高度差别大，下面还有按钮：换内容时淡入并过渡高度
  @override
  Widget build(BuildContext context) =>
      FadeSwitch(animateSize: true, child: _content(context));

  Widget _content(BuildContext context) {
    final theme = Theme.of(context);
    final items = _items;
    if (_loadError != null) {
      return Column(
        key: const ValueKey('load-error'),
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(
            '读取服务器上的账户失败：$_loadError',
            style: TextStyle(color: theme.colorScheme.error),
          ),
          TextButton.icon(
            onPressed: _load,
            icon: const Icon(Icons.refresh),
            label: const Text('重新读取账户列表'),
          ),
        ],
      );
    }
    if (items == null) {
      return const Padding(
        key: ValueKey('loading'),
        padding: EdgeInsets.symmetric(vertical: 16),
        child: Row(
          children: [
            SizedBox.square(
              dimension: 18,
              child: CircularProgressIndicator(strokeWidth: 2),
            ),
            SizedBox(width: 12),
            Text('正在读取服务器上的账户…'),
          ],
        ),
      );
    }
    if (items.isEmpty) {
      return Column(
        key: const ValueKey('empty'),
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          const Text('服务器上还没有这台设备可以使用的账户'),
          const SizedBox(height: 4),
          Text(
            '可以在服务器上用 mail-server accounts import 导入账户，'
            '或在电脑版的「设置 → 账户与签名」里把直连账户推送到服务器。',
            style: theme.textTheme.bodySmall,
          ),
          TextButton.icon(
            onPressed: _load,
            icon: const Icon(Icons.refresh),
            label: const Text('重新读取账户列表'),
          ),
        ],
      );
    }
    final addable = items.where((i) => i.canAdd).toList();
    return Column(
      key: const ValueKey('list'),
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Text(addable.isEmpty ? '服务器上的账户都已添加，或不能再添加：' : '勾选要经这台服务器收发的账户：'),
        if (addable.length > 1)
          Row(
            children: [
              Text(
                '已选 ${_selected.length} 个',
                style: theme.textTheme.bodySmall,
              ),
              const Spacer(),
              TextButton(
                onPressed: _busy
                    ? null
                    : () => setState(
                        () => _selected.addAll(addable.map((i) => i.remoteId)),
                      ),
                child: const Text('全选'),
              ),
              TextButton(
                onPressed: _busy ? null : () => setState(_selected.clear),
                child: const Text('全不选'),
              ),
            ],
          ),
        for (final item in items) _tile(context, item),
        Reveal(
          child: _error == null
              ? null
              : Padding(
                  padding: const EdgeInsets.only(top: 8),
                  child: Text(
                    _error!,
                    style: TextStyle(color: theme.colorScheme.error),
                  ),
                ),
        ),
        const SizedBox(height: 12),
        if (addable.isNotEmpty)
          FilledButton.icon(
            onPressed: _busy || _selected.isEmpty ? null : _add,
            icon: _busy
                ? const SizedBox.square(
                    dimension: 18,
                    child: CircularProgressIndicator(strokeWidth: 2),
                  )
                : const Icon(Icons.check),
            label: Text(_busy ? '正在添加…' : '添加所选账户'),
          ),
      ],
    );
  }

  Widget _tile(BuildContext context, RemoteAccountItem item) {
    final scheme = Theme.of(context).colorScheme;
    final lines = [
      if (item.displayName.isNotEmpty && item.displayName != item.email)
        item.displayName,
      ?item.note,
    ];
    final problem = item.remoteProblem;
    return CheckboxListTile(
      contentPadding: EdgeInsets.zero,
      controlAffinity: ListTileControlAffinity.leading,
      value: item.canAdd
          ? _selected.contains(item.remoteId)
          : item.state == RemoteAccountStateKind.added,
      onChanged: item.canAdd && !_busy
          ? (checked) => setState(() {
              if (checked ?? false) {
                _selected.add(item.remoteId);
              } else {
                _selected.remove(item.remoteId);
              }
            })
          : null,
      title: Text(item.email),
      subtitle: lines.isEmpty && problem == null
          ? null
          : Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                if (lines.isNotEmpty) Text(lines.join('\n')),
                if (problem != null)
                  Text(problem, style: TextStyle(color: scheme.error)),
              ],
            ),
    );
  }
}
