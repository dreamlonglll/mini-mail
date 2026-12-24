// 界面与 Rust 绑定之间的一层接口：真实实现 [RustMailRepository] 调 `lib/src/rust/api/*`，测试用内存里的假实现，
// widget 测试因此不需要 Rust 动态库。数据类直接用生成的 DTO（纯 Dart 类，构造不需要 Rust）。
//
// 约定（与 Rust 侧一致）：
// - 错误是面向用户的中文 `String`，以异常抛出；调用方用 `errorText(e)` 取提示文字
// - id 都是本地库的主键；时间是 Unix 秒（UTC）
// - 读操作只读本地库；写操作先改本地库再由同步引擎回写服务器，结果经 [MailRepository.events] 通知
//
// 经服务器（mail-server）收发的账户：配对、服务器列表、服务器上的账户等转发到 `rust/src/api/servers.rs`。配对失败不抛异常，
// 结果里带类别、标题与处理建议（与桌面端一致）；发信失败抛 [SendFailure]，经服务器发信要重新配对时带上服务器 id。
//
// 写信（`rust/src/api/compose.rs`）：写信页编辑一份 [ComposeDraft]；点发送先 [MailRepository.prepareSend]（检查并存进草稿箱），
// 撤销时间过了再 [MailRepository.sendDraft]（从草稿箱发出，成功后删草稿）。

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

  /// 改发件人名称与邮件签名，返回更新后的账户
  Future<AccountInfo> updateAccountProfile(
    int accountId, {
    required String displayName,
    required String signature,
  });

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
  /// 经服务器收发的账户放行远程图片后，`loadProxied = false` 时先返回拦截着图片的正文（[HtmlBody.proxyPending]），
  /// 界面再带 `loadProxied: true` 取一次：经服务器的图片代理下载并内嵌（可能要几十秒）
  Future<HtmlBody?> getHtmlBody(
    int messageId, {
    bool allowRemote = false,
    bool loadProxied = false,
  });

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

  /// 删除，返回是否彻底删除。[allowPermanent] 只在用户确认过「彻底删除」后传 true：
  /// 为 false 而这次会是彻底删除时不删，抛出提示文字
  Future<bool> deleteMessage(int messageId, {required bool allowPermanent});

  Future<void> moveMessage(int messageId, int destFolderId);

  // ---- 同步 ----

  /// 立即同步指定账户（`null` = 全部）
  Future<void> syncNow([int? accountId]);

  Future<void> syncFolder(int folderId);

  /// 从服务器回填更早的邮件
  Future<void> loadOlder(int folderId, {int limit = 100});

  /// 立即同步全部账户并等这一轮结束（后台收信任务交给界面时用）；新邮件照常经 [events] 通知
  Future<SyncRoundReport> syncRound({
    Duration timeout = const Duration(seconds: 60),
  });

  /// 新邮件通知的内容（账户、发件人、主题）；只留还在收件箱里、仍未读的
  Future<List<NewMailNotice>> newMailNotices(List<int> messageIds);

  // ---- 写信 ----

  /// 新邮件：正文开头是发件账户的签名
  Future<ComposeDraft> newDraft(int accountId);

  /// 回复 / 全部回复（用原邮件所属的账户；原邮件有 HTML 时保留原排版引用）
  Future<ComposeDraft> replyDraft(int messageId, {required bool replyAll});

  /// 转发：带上原邮件的附件（本地没有数据的不带，个数见 [ComposeDraft.skippedAttachments]）
  Future<ComposeDraft> forwardDraft(int messageId);

  /// 草稿箱里的一封草稿（接着写）
  Future<ComposeDraft> loadDraft(int draftId);

  /// 存进草稿箱，返回保存后的草稿：有了 `draftId`，附件都换成草稿自己的（选的文件已读进库）
  Future<ComposeDraft> saveDraft(ComposeDraft draft);

  /// 删除草稿箱里的一封草稿（只删本机的）
  Future<void> deleteDraft(int draftId);

  /// 准备发送：检查收件人与发信路线（不联网），通过后存进草稿箱并返回保存后的草稿；没通过时抛 [SendFailure]
  Future<ComposeDraft> prepareSend(ComposeDraft draft);

  /// 发出草稿箱里的一封草稿（直连 SMTP / 经服务器），成功后草稿删除；失败时抛 [SendFailure]，草稿留在草稿箱
  Future<SentInfo> sendDraft(int draftId);

  /// 往来联系人（写信时补全收件人）
  Future<List<AddressInfo>> knownContacts({int limit = 200});

  // ---- 邮件服务器（mail-server） ----

  /// 解析配对链接（「从剪贴板读取」后回填表单），不联网；格式不对时抛出提示文字
  Future<PairLinkInfo> parsePairLink(String link);

  /// 配对：`deviceName` 是登记到服务器上的设备名（Android 设备型号）
  Future<PairOutcome> pairServer(PairInput input, {required String deviceName});

  /// 重新配对：配对信息里的地址必须就是这台服务器，地址留空时沿用它的地址
  Future<PairOutcome> repairServer(
    int serverId,
    PairInput input, {
    required String deviceName,
  });

  Future<List<MailServerInfo>> listServers();

  Future<MailServerInfo> getServer(int serverId);

  /// 服务器上本设备可见的账户，标注能否添加及原因（联网）
  Future<List<RemoteAccountItem>> listRemoteAccounts(int serverId);

  /// 添加服务器上勾选的账户（服务器上的账户 id），返回本机账户
  Future<List<AccountInfo>> addRemoteAccounts(
    int serverId,
    List<int> remoteIds,
  );

  Future<MailServerInfo> renameServer(int serverId, String name);

  /// 移除服务器：名下账户及其本地缓存一并删除
  Future<void> removeServer(int serverId);

  // ---- 检查更新 ----

  /// 正在运行的版本号，如 `0.5.2`
  Future<String> appVersion();

  /// 查 GitHub 上的最新版（联网）。`updatesDir` 是安装包目录（[DeviceServices.updatesDir]，不在这里取是为了不依赖插件）
  Future<UpdateCheck> checkUpdate(String updatesDir);

  /// 下载并校验最近一次 [checkUpdate] 查到的版本；最后一条是 `ready` / `cancelled` / `failed`。
  /// 已经下载过的直接校验
  Stream<UpdateProgress> downloadUpdate(String updatesDir);

  /// 取消正在进行的下载
  Future<void> cancelUpdateDownload();

  /// 清理不高于当前版本的安装包和没下完的临时文件
  Future<void> cleanupUpdates(String updatesDir);
}

/// 发信失败。经服务器发信因令牌失效、证书变化或本机没有令牌失败时，[repairServerId] 是要重新配对的服务器
class SendFailure implements Exception {
  const SendFailure(this.message, {this.repairServerId});

  final String message;
  final int? repairServerId;

  @override
  String toString() => message;
}

/// 异常 → 提示文字（Rust 侧的 `Err(String)` 在 Dart 里就是字符串本身）
String errorText(Object error) {
  final text = error.toString();
  const prefix = 'Exception: ';
  return text.startsWith(prefix) ? text.substring(prefix.length) : text;
}
