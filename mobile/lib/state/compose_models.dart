// 写信用到的小工具：写信方式（新邮件 / 回复 / 转发 / 草稿）、ComposeDraft 的 copyWith、签名段、收件人输入框的切分与补全。
// 都是纯函数，写信页、发件箱与测试共用。规则与 Rust 侧（mobile/rust/src/compose.rs、mail-core `parse_recipient_input`）
// 及桌面端（crates/mini-mail/src/compose.rs）保持一致。

import '../data/repository.dart';

/// 单个附件的上限（字节）：与 Rust 侧 `MAX_ATTACHMENT_BYTES`、桌面端一致
const int kMaxAttachmentBytes = 25 * 1024 * 1024;

/// 收件人补全最多列出几个（与桌面端 `MAX_AUTOCOMPLETE_ITEMS` 一致）
const int kMaxContactSuggestions = 6;

/// 写信页是怎么打开的：决定标题，撤销发送、重新编辑时按原样再打开
enum ComposeMode {
  newMail('写邮件'),
  reply('回复'),
  replyAll('全部回复'),
  forward('转发'),
  draft('编辑草稿');

  const ComposeMode(this.title);

  final String title;
}

extension ComposeDraftCopy on ComposeDraft {
  ComposeDraft copyWith({
    int? draftId,
    int? accountId,
    String? to,
    String? cc,
    String? bcc,
    String? subject,
    String? body,
    List<ComposeAttachment>? attachments,
    String? signatureBlock,
    int? skippedAttachments,
  }) => ComposeDraft(
    draftId: draftId ?? this.draftId,
    accountId: accountId ?? this.accountId,
    to: to ?? this.to,
    cc: cc ?? this.cc,
    bcc: bcc ?? this.bcc,
    subject: subject ?? this.subject,
    body: body ?? this.body,
    quote: quote,
    replyToMessageId: replyToMessageId,
    inReplyTo: inReplyTo,
    references: references,
    attachments: attachments ?? this.attachments,
    signatureBlock: signatureBlock ?? this.signatureBlock,
    skippedAttachments: skippedAttachments ?? this.skippedAttachments,
  );
}

/// 账户签名 → 正文开头的签名段：空一行后是签名；没有签名时为空（与 Rust 侧 `signature_block` 一致）
String signatureBlockOf(String signature) {
  final trimmed = signature.trim();
  return trimmed.isEmpty ? '' : '\n\n$trimmed';
}

/// 换发件账户时把正文里原账户的签名段换成新账户的（新的可以为空，即去掉签名）。
/// 原签名段为空或在正文里找不到（用户改过）时返回 `null`，正文不动
String? replaceSignatureBlock(String body, String oldBlock, String newBlock) {
  if (oldBlock.isEmpty) return null;
  final at = body.indexOf(oldBlock);
  if (at < 0) return null;
  return body.replaceRange(at, at + oldBlock.length, newBlock);
}

bool _isDelimiter(String ch) =>
    ch == ',' || ch == ';' || ch == '，' || ch == '；' || ch == '\n';

/// 收件人输入框里正在输入的最后一段的起点：最后一个不在引号里的分隔符（中英文逗号、分号）之后
int currentTokenStart(String text) {
  var inQuotes = false;
  var start = 0;
  for (var i = 0; i < text.length; i++) {
    final ch = text[i];
    if (ch == '"') {
      inQuotes = !inQuotes;
    } else if (!inQuotes && _isDelimiter(ch)) {
      start = i + 1;
    }
  }
  return start;
}

/// 输入框里已经填了的地址（小写邮箱），补全时不再列出
Set<String> enteredEmails(String text) {
  final out = <String>{};
  var inQuotes = false;
  var start = 0;
  void take(String item) {
    final trimmed = item.trim();
    if (trimmed.isEmpty) return;
    final lt = trimmed.lastIndexOf('<');
    final gt = trimmed.lastIndexOf('>');
    final email = lt >= 0 && gt > lt
        ? trimmed.substring(lt + 1, gt)
        : trimmed.replaceAll('"', '');
    out.add(email.trim().toLowerCase());
  }

  for (var i = 0; i < text.length; i++) {
    final ch = text[i];
    if (ch == '"') {
      inQuotes = !inQuotes;
    } else if (!inQuotes && _isDelimiter(ch)) {
      take(text.substring(start, i));
      start = i + 1;
    }
  }
  take(text.substring(start));
  return out;
}

/// 按正在输入的一段从往来联系人里找补全候选：邮箱或名字包含它（不分大小写），已经填了的不列，最多 [kMaxContactSuggestions] 个
/// （与桌面端 `matching_contacts` 一致）
List<AddressInfo> matchContacts(String text, List<AddressInfo> contacts) {
  final needle = text.substring(currentTokenStart(text)).trim().toLowerCase();
  if (needle.isEmpty) return const [];
  // 正在输入的这一段不算「已经填了」：它可能正好是某个联系人的完整邮箱
  final entered = enteredEmails(text.substring(0, currentTokenStart(text)));
  final out = <AddressInfo>[];
  for (final c in contacts) {
    final email = c.email.trim().toLowerCase();
    if (entered.contains(email)) continue;
    final name = c.name?.toLowerCase() ?? '';
    if (email.contains(needle) || name.contains(needle)) {
      out.add(c);
      if (out.length == kMaxContactSuggestions) break;
    }
  }
  return out;
}

/// 填进输入框的地址：`张三 <a@b.com>`；名字里有分隔符或尖括号时加引号，没有名字时只填邮箱
String recipientText(AddressInfo contact) {
  final name = (contact.name ?? '').replaceAll('"', '').trim();
  if (name.isEmpty) return contact.email;
  final needsQuotes = RegExp(r'[,;，；<>]').hasMatch(name);
  return needsQuotes
      ? '"$name" <${contact.email}>'
      : '$name <${contact.email}>';
}

/// 选中补全候选后输入框里的文字：正在输入的一段换成选中的地址，后面接「, 」方便接着输入下一位
String completeRecipient(String text, AddressInfo contact) {
  final start = currentTokenStart(text);
  var prefix = text.substring(0, start);
  if (prefix.isNotEmpty && !prefix.endsWith(' ')) prefix = '$prefix ';
  return '$prefix${recipientText(contact)}, ';
}
