// 收件人 / 抄送 / 密送输入框：按正在输入的一段从往来联系人里补全（规则与桌面端一致，见 state/compose_models.dart）。
//
// 候选浮在输入框下方（下方空间不够时在上方）的一层里，不把下面的表单顶开；跟着打字即时出现、即时更新、选中即收起，
// 不加过渡动画——这是随键盘输入一个字一个字变化的东西，过渡只会拖慢、晃眼。

import 'package:material_ui/material_ui.dart';

import '../../data/repository.dart';
import '../../state/compose_models.dart';
import '../widgets.dart';

/// 写信页的发件人、收件人、主题是一行一行的表头，用下划线，不用主题默认的方框
const InputBorder kComposeFieldBorder = UnderlineInputBorder();

class RecipientField extends StatelessWidget {
  const RecipientField({
    super.key,
    required this.controller,
    required this.focusNode,
    required this.label,
    required this.contacts,
    this.hintText,
    this.suffixIcon,
  });

  final TextEditingController controller;
  final FocusNode focusNode;
  final String label;
  final String? hintText;
  final Widget? suffixIcon;

  /// 往来联系人（异步读出，读到之前为空）
  final List<AddressInfo> Function() contacts;

  @override
  Widget build(BuildContext context) => RawAutocomplete<AddressInfo>(
    textEditingController: controller,
    focusNode: focusNode,
    optionsViewOpenDirection: OptionsViewOpenDirection.mostSpace,
    optionsBuilder: (value) => matchContacts(value.text, contacts()),
    // 选中候选时 RawAutocomplete 把输入框整个换成这里返回的文字：只替换正在输入的一段，前面填好的地址保留
    displayStringForOption: (contact) =>
        completeRecipient(controller.text, contact),
    fieldViewBuilder: (context, controller, focusNode, _) => TextField(
      controller: controller,
      focusNode: focusNode,
      keyboardType: TextInputType.emailAddress,
      textInputAction: TextInputAction.next,
      minLines: 1,
      maxLines: 3,
      decoration: InputDecoration(
        labelText: label,
        hintText: hintText,
        suffixIcon: suffixIcon,
        border: kComposeFieldBorder,
      ),
    ),
    optionsViewBuilder: (context, onSelected, options) =>
        _Suggestions(options: options.toList(), onSelected: onSelected),
  );
}

class _Suggestions extends StatelessWidget {
  const _Suggestions({required this.options, required this.onSelected});

  final List<AddressInfo> options;
  final ValueChanged<AddressInfo> onSelected;

  @override
  Widget build(BuildContext context) {
    final scheme = Theme.of(context).colorScheme;
    return Material(
      elevation: 3,
      color: scheme.surfaceContainer,
      borderRadius: BorderRadius.circular(12),
      clipBehavior: Clip.antiAlias,
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxHeight: 280),
        child: ListView(
          shrinkWrap: true,
          padding: const EdgeInsets.symmetric(vertical: 4),
          children: [
            for (final contact in options)
              _SuggestionTile(
                contact: contact,
                onTap: () => onSelected(contact),
              ),
          ],
        ),
      ),
    );
  }
}

class _SuggestionTile extends StatelessWidget {
  const _SuggestionTile({required this.contact, required this.onTap});

  final AddressInfo contact;
  final VoidCallback onTap;

  @override
  Widget build(BuildContext context) {
    final name = contact.name?.trim();
    final hasName = name != null && name.isNotEmpty;
    return ListTile(
      dense: true,
      leading: InitialAvatar(
        name: hasName ? name : contact.email,
        seed: contact.email,
        radius: 16,
      ),
      title: Text(
        hasName ? name : contact.email,
        maxLines: 1,
        overflow: TextOverflow.ellipsis,
      ),
      subtitle: hasName
          ? Text(contact.email, maxLines: 1, overflow: TextOverflow.ellipsis)
          : null,
      onTap: onTap,
    );
  }
}
