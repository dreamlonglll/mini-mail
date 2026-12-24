// 测试用的假原生能力：HTML 正文不建 WebView，改成列出正文里的链接（点一下就像 WebView 拦下了这次导航）；
// 打开链接 / 文件只记录下来。不需要 WebView 与插件。

import 'package:material_ui/material_ui.dart';
import 'package:mini_mail/data/repository.dart';
import 'package:mini_mail/platform/device_services.dart';

class FakeDeviceServices implements DeviceServices {
  /// openExternalUrl 收到的地址
  final List<String> openedUrls = [];

  /// openFile 收到的路径
  final List<String> openedFiles = [];

  /// 每次构建 HTML 正文视图时收到的正文（最后一个是当前显示的）
  final List<HtmlBody> shownBodies = [];

  @override
  Widget htmlBodyView(
    HtmlBody body, {
    Key? key,
    required ValueChanged<String> onNavigate,
  }) {
    shownBodies.add(body);
    return Column(
      key: key,
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Text(body.remoteAllowed ? 'HTML 正文（显示远程图片）' : 'HTML 正文'),
        for (var i = 0; i < body.links.length; i++)
          TextButton(
            onPressed: () => onNavigate('${body.linkPrefix}$i'),
            child: Text('链接：${body.links[i].text ?? body.links[i].href}'),
          ),
      ],
    );
  }

  @override
  Future<bool> openExternalUrl(String url) async {
    openedUrls.add(url);
    return true;
  }

  @override
  Future<String?> openFile(String path) async {
    openedFiles.add(path);
    return null;
  }

  @override
  Future<String> attachmentCacheDir() async => '/cache/attachments';

  /// 剪贴板里的文字（「从剪贴板读取」用）
  String? clipboard;

  @override
  Future<String> deviceName() async => 'Test Phone';

  @override
  Future<String?> readClipboardText() async => clipboard;

  /// 下一次选附件的结果（null = 用户取消）
  AttachmentPick? nextPick;

  /// pickAttachments 收到的大小上限
  final List<int> pickLimits = [];

  /// deletePickedFile 收到的路径
  final List<String> deletedFiles = [];

  @override
  Future<AttachmentPick> pickAttachments({required int maxBytes}) async {
    pickLimits.add(maxBytes);
    final pick = nextPick ?? const AttachmentPick();
    nextPick = null;
    return pick;
  }

  @override
  Future<void> deletePickedFile(String path) async {
    deletedFiles.add(path);
  }

  /// installUpdate 收到的安装包路径
  final List<String> installedUpdates = [];

  /// 打不开安装程序时的提示（null = 打开成功）
  String? installError;

  @override
  Future<String> updatesDir() async => '/cache/updates';

  @override
  Future<String?> installUpdate(String path) async {
    installedUpdates.add(path);
    return installError;
  }
}
