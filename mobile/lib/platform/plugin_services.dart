// [DeviceServices] 的真实实现：WebView 显示正文、url_launcher 打开链接、share_plus 把附件交给其它应用、
// path_provider 取缓存目录、MainActivity 的方法通道取设备型号、系统剪贴板、ComposeFilesPlugin 选附件、
// UpdateInstallerPlugin 安装新版。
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

  static const MethodChannel _device = MethodChannel('com.minimail.app/device');

  @override
  Future<String> deviceName() async {
    // MainActivity 里的 `com.minimail.app/device`：Build.MANUFACTURER + Build.MODEL
    try {
      final name = await _device.invokeMethod<String>('model');
      if (name != null && name.trim().isNotEmpty) return name.trim();
    } on PlatformException catch (e) {
      debugPrint('读取设备型号失败：$e');
    } on MissingPluginException {
      // 不是 Android（或冒烟入口没注册）：用通用名称
    }
    return 'Android 手机';
  }

  @override
  Future<String?> readClipboardText() async {
    final data = await Clipboard.getData(Clipboard.kTextPlain);
    final text = data?.text;
    return text == null || text.trim().isEmpty ? null : text;
  }

  @override
  Future<String> attachmentCacheDir() async {
    // Android 上是 Context.getCacheDir()：App 私有，其它应用只能经 FileProvider 临时授权读取单个文件
    final dir = await getTemporaryDirectory();
    return '${dir.path}${Platform.pathSeparator}attachments';
  }

  /// MainActivity 注册的 ComposeFilesPlugin：系统文件选择器（ACTION_OPEN_DOCUMENT，不需要存储权限），
  /// 选中的文件复制到缓存目录下的 `compose`
  static const MethodChannel _files = MethodChannel('com.minimail.app/files');

  @override
  Future<AttachmentPick> pickAttachments({required int maxBytes}) async {
    final result = await _files.invokeMapMethod<String, Object?>('pick', {
      'maxBytes': maxBytes,
    });
    if (result == null) return const AttachmentPick();
    List<String> names(Object? list) => [
      for (final item in (list as List<Object?>? ?? const [])) '$item',
    ];
    return AttachmentPick(
      files: [
        for (final item in (result['files'] as List<Object?>? ?? const []))
          if (item is Map)
            PickedFile(
              path: item['path'] as String,
              name: item['name'] as String,
              mimeType: item['mimeType'] as String,
              size: (item['size'] as num).toInt(),
            ),
      ],
      tooLarge: names(result['tooLarge']),
      failed: names(result['failed']),
    );
  }

  @override
  Future<void> deletePickedFile(String path) async {
    try {
      await _files.invokeMethod<bool>('delete', {'path': path});
    } on PlatformException catch (e) {
      debugPrint('删除附件副本失败：$e');
    }
  }

  /// MainActivity 注册的 UpdateInstallerPlugin：只接受缓存目录下 `updates` 里的安装包
  static const MethodChannel _update = MethodChannel('com.minimail.app/update');

  @override
  Future<String> updatesDir() async {
    final dir = await getTemporaryDirectory();
    return '${dir.path}${Platform.pathSeparator}updates';
  }

  @override
  Future<String?> installUpdate(String path) async {
    try {
      await _update.invokeMethod<void>('install', {'path': path});
      return null;
    } on PlatformException catch (e) {
      return '打不开安装程序：${e.message ?? e.code}';
    } on MissingPluginException {
      return '这台设备不支持在应用内安装';
    }
  }
}
