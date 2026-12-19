// [DeviceServices] 的真实实现：WebView 显示正文、url_launcher 打开链接、share_plus 把附件交给其它应用、
// path_provider 取缓存目录。
//
// 附件用 share_plus（系统分享面板，ACTION_SEND）而不是 open_filex（ACTION_VIEW「打开方式」）：
// - open_filex 把 compileSdk 写死成 34，本机 Android SDK 只装了 30 / 31 / 35 / 36（SDK 在 Program Files 下，装新平台要管理员权限），
//   构建直接失败；share_plus 跟随 Flutter 的 compileSdk，并已适配 AGP 9；
// - open_filex 的清单带存储 / 媒体读取权限，FileProvider 开放整个文件系统（root-path）；share_plus 不要任何权限，
//   FileProvider 只开放它自己的缓存子目录，按次临时授权给用户选中的应用。
// 代价是用户看到的是分享面板（查看类应用、网盘、聊天应用都在里面），不是「打开方式」列表。

import 'dart:io';

import 'package:flutter/services.dart';
import 'package:material_ui/material_ui.dart';
import 'package:path_provider/path_provider.dart';
import 'package:share_plus/share_plus.dart';
import 'package:url_launcher/url_launcher.dart';

import '../data/repository.dart';
import '../ui/html_body_view.dart';
import 'device_services.dart';

class PluginDeviceServices implements DeviceServices {
  const PluginDeviceServices();

  @override
  Widget htmlBodyView(
    HtmlBody body, {
    Key? key,
    required ValueChanged<String> onNavigate,
  }) => MailHtmlView(key: key, html: body.html, onNavigate: onNavigate);

  @override
  Future<bool> openExternalUrl(String url) async {
    final uri = Uri.tryParse(url);
    if (uri == null) return false;
    try {
      // 外部浏览器：不在 App 里开 WebView / Custom Tab，与桌面端交给系统默认浏览器一致
      return await launchUrl(uri, mode: LaunchMode.externalApplication);
    } on PlatformException {
      return false;
    }
  }

  @override
  Future<String?> openFile(String path) async {
    // 不传邮件里声明的 MIME 类型，由插件按（已消毒的）扩展名推断：声明的类型不可信，例如把 .pdf 声明成安装包类型，
    // 就可能绕过按扩展名做的安装包拦截
    try {
      await SharePlus.instance.share(ShareParams(files: [XFile(path)]));
      return null;
    } on PlatformException catch (e) {
      return '打开附件失败：${e.message ?? e.code}';
    }
  }

  @override
  Future<String> attachmentCacheDir() async {
    // Android 上是 Context.getCacheDir()：App 私有，其它应用只能经 FileProvider 临时授权读取单个文件
    final dir = await getTemporaryDirectory();
    return '${dir.path}${Platform.pathSeparator}attachments';
  }
}
