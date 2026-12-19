// 界面与 Rust 绑定之间的一层接口：真实实现 [RustMailRepository] 调 `lib/src/rust/api/*`，测试用内存里的假实现，
// widget 测试因此不需要 Rust 动态库。数据类直接用生成的 DTO（纯 Dart 类，构造不需要 Rust）。
//
// 约定（与 Rust 侧一致）：
// - 错误是面向用户的中文 `String`，以异常抛出；调用方用 `errorText(e)` 取提示文字
// - id 都是本地库的主键；时间是 Unix 秒（UTC）
// - 读操作只读本地库；写操作先改本地库再由同步引擎回写服务器，结果经 [MailRepository.events] 通知
//
// 以后加「经服务器」账户：在这里加配对、服务器列表等方法，[RustMailRepository] 转发到 `rust/src/api/` 新增的模块，
// 界面的入口在 `ui/add_account_page.dart`（「连接邮件服务器」）。

import '../src/rust/api/models.dart';

export '../src/rust/api/models.dart';

abstract class MailRepository {
  /// 同步事件流（账户状态、文件夹 / 邮件更新、新邮件、正文就绪或失败、操作失败、回填完成）。只订阅一次
  Stream<MailEvent> events();

  // ---- 账户 ----

  Future<List<AccountInfo>> listAccounts();

  /// 按邮箱后缀匹配服务商预设；不认识的域名返回 `null`
  Future<ProviderInfo?> detectProvider(String email);

  /// 添加直连账户。`skipProbe = false` 时先做连接测试，没通过返回测试详情且不保存
  Future<AddAccountOutcome> addDirectAccount({
    required String email,
    required String secret,
    String? displayName,
    bool skipProbe = false,
  });

  /// 添加手动填写服务器的直连账户。参数由 Rust 侧校验（不合法时抛出提示文字），之后与 [addDirectAccount] 相同
  Future<AddAccountOutcome> addManualAccount(
    ManualAccountRequest request, {
    bool skipProbe = false,
  });

  Future<void> removeAccount(int accountId);

  // ---- 文件夹与邮件 ----

  Future<List<FolderInfo>> listFolders(int accountId);

  /// 本地库里的一页邮件（新的在前）
  Future<MessagePage> listMessages(
    int folderId, {
    required int offset,
    required int limit,
  });

  Future<MessageDetail?> getMessage(int messageId);

  /// 打开邮件：未读的标为已读，没有正文就请求下载
  Future<OpenedMessage> openMessage(int messageId);

  /// 请求下载正文（重试用）
  Future<void> fetchBody(int messageId);

  Future<BodyInfo?> getBody(int messageId);

  // ---- 阅读页：HTML 正文、远程图片、链接、附件 ----

  /// 交给 WebView 的 HTML 正文（已注入 CSP、内嵌 `cid:` 图片、改写链接）；正文没下载或没有 HTML 时为 `null`。
  /// `allowRemote`：用户对这封邮件选了「显示远程图片」
  Future<HtmlBody?> getHtmlBody(int messageId, {bool allowRemote = false});

  /// 把发件人加入 / 移出远程图片信任列表（与桌面端共用）
  Future<void> setSenderTrusted(String email, bool trusted);

  /// 打开链接前的检查：真实地址、钓鱼警告；不支持的协议抛出提示文字
  Future<LinkCheck> inspectLink(String href, String? text);

  /// 把附件写到 `dir`（App 缓存目录下的绝对路径）里，文件名由 Rust 侧消毒
  Future<ExportedAttachment> exportAttachment(
    int messageId,
    int index,
    String dir,
  );

  Future<void> setSeen(int messageId, bool seen);

  Future<void> setFlagged(int messageId, bool flagged);

  /// 删除，返回是否彻底删除
  Future<bool> deleteMessage(int messageId);

  Future<void> moveMessage(int messageId, int destFolderId);

  // ---- 同步 ----

  /// 立即同步指定账户（`null` = 全部）
  Future<void> syncNow([int? accountId]);

  Future<void> syncFolder(int folderId);

  /// 从服务器回填更早的邮件
  Future<void> loadOlder(int folderId, {int limit = 100});

  // ---- 发信 ----

  Future<SentInfo> sendMessage(SendRequest request);
}

/// 异常 → 提示文字（Rust 侧的 `Err(String)` 在 Dart 里就是字符串本身）
String errorText(Object error) {
  final text = error.toString();
  const prefix = 'Exception: ';
  return text.startsWith(prefix) ? text.substring(prefix.length) : text;
}
