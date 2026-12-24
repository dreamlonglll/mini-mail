// 依赖原生平台的能力：显示 HTML 正文的 WebView、用系统浏览器打开链接、用其它应用打开附件、附件缓存目录、
// 设备型号（配对时登记到邮件服务器）、读剪贴板（粘贴配对链接）、写信时选附件、安装下载好的新版。
//
// 界面经 Provider 取 [DeviceServices]：真实实现是 plugin_services.dart（webview_flutter、url_launcher、share_plus、
// path_provider，选文件走 MainActivity 注册的 ComposeFilesPlugin），widget 测试换成 test/support 里的假实现，
// 不需要 WebView 与插件。

import 'package:material_ui/material_ui.dart';

import '../data/repository.dart';

/// 选中的一个文件：已复制到 App 缓存目录（[path]），存进草稿箱或不要了以后由写信页删掉
@immutable
class PickedFile {
  const PickedFile({
    required this.path,
    required this.name,
    required this.mimeType,
    required this.size,
  });

  final String path;

  /// 文件名（系统文件选择器报的显示名；发出前由 Rust 侧消毒）
  final String name;
  final String mimeType;
  final int size;
}

/// 一次选文件的结果。超过大小上限、读取失败的文件不复制，只报文件名
@immutable
class AttachmentPick {
  const AttachmentPick({
    this.files = const [],
    this.tooLarge = const [],
    this.failed = const [],
  });

  final List<PickedFile> files;
  final List<String> tooLarge;
  final List<String> failed;
}

abstract class DeviceServices {
  /// HTML 正文视图。WebView 拦下的每一个导航都交给 [onNavigate]（正文里的链接已改写成 [HtmlBody.linkPrefix] + 序号），
  /// 自己从不跳转。`body` 变了（例如放行远程图片）就原地重新加载
  Widget htmlBodyView(
    HtmlBody body, {
    Key? key,
    required ValueChanged<String> onNavigate,
  });

  /// 用系统浏览器打开（已经过二次确认的）链接；没有能打开它的应用时返回 false
  Future<bool> openExternalUrl(String url);

  /// 把文件交给手机上的其它应用打开（系统分享面板，用户选应用）；失败时返回提示文字
  Future<String?> openFile(String path);

  /// 附件写出目录：App 缓存目录下的 `attachments`（绝对路径，系统空间不足时可能被清理）
  Future<String> attachmentCacheDir();

  /// 设备型号（例如「Xiaomi 23127PN0CC」），配对时作为设备名登记到邮件服务器；取不到时返回通用名称
  Future<String> deviceName();

  /// 剪贴板里的文字；没有文字时为 `null`
  Future<String?> readClipboardText();

  /// 用系统文件选择器选附件（可多选）。选中的文件复制到 App 缓存目录，超过 [maxBytes] 的不复制；
  /// 用户取消时返回空结果
  Future<AttachmentPick> pickAttachments({required int maxBytes});

  /// 删掉 [pickAttachments] 复制出来的文件（已存进草稿箱，或附件被移除）；只删缓存目录里的
  Future<void> deletePickedFile(String path);

  /// 新版安装包目录：App 缓存目录下的 `updates`（绝对路径，系统空间不足时可能被清理）
  Future<String> updatesDir();

  /// 把 [updatesDir] 里下载好的安装包交给系统安装器，由用户在系统界面里确认；打不开时返回提示文字
  Future<String?> installUpdate(String path);
}
