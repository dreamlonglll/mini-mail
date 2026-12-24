package com.minimail.app

import android.os.Build
import io.flutter.embedding.android.FlutterActivity
import io.flutter.embedding.engine.FlutterEngine
import io.flutter.plugin.common.MethodChannel

class MainActivity : FlutterActivity() {
    override fun configureFlutterEngine(flutterEngine: FlutterEngine) {
        // 先注册 pubspec 里的插件（其中有 webview_flutter_android），再注册 App 自己的
        super.configureFlutterEngine(flutterEngine)
        flutterEngine.plugins.add(WebViewMetricsPlugin())
        // 写信时选附件（系统文件选择器，不需要存储权限）
        flutterEngine.plugins.add(ComposeFilesPlugin())
        // 应用内更新：把下载好的安装包交给系统安装器
        flutterEngine.plugins.add(UpdateInstallerPlugin())
        // 设备型号：配对邮件服务器时作为设备名登记（lib/platform/plugin_services.dart 的 deviceName）。
        // 只在界面的引擎上注册，后台收信的引擎（WorkManager）用不到
        MethodChannel(flutterEngine.dartExecutor.binaryMessenger, DEVICE_CHANNEL)
            .setMethodCallHandler { call, result ->
                if (call.method == "model") {
                    result.success(deviceModel())
                } else {
                    result.notImplemented()
                }
            }
    }

    /** 「厂商 型号」；型号已经以厂商名开头时不重复。 */
    private fun deviceModel(): String {
        val manufacturer = Build.MANUFACTURER.orEmpty().trim()
        val model = Build.MODEL.orEmpty().trim()
        return when {
            model.isEmpty() -> manufacturer
            manufacturer.isEmpty() || model.startsWith(manufacturer, ignoreCase = true) -> model
            else -> "${manufacturer.replaceFirstChar { it.uppercase() }} $model"
        }
    }

    private companion object {
        const val DEVICE_CHANNEL = "com.minimail.app/device"
    }
}
