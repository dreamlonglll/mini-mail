// 依赖原生平台的能力：显示 HTML 正文的 WebView、用系统浏览器打开链接、用其它应用打开附件、附件缓存目录、
// 设备型号（配对时登记到邮件服务器）、读剪贴板（粘贴配对链接）。
//
// 界面经 Provider 取 [DeviceServices]：真实实现是 plugin_services.dart（webview_flutter、url_launcher、share_plus、
// path_provider），widget 测试换成 test/support 里的假实现，不需要 WebView 与插件。

import 'package:material_ui/material_ui.dart';

import '../data/repository.dart';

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
}
