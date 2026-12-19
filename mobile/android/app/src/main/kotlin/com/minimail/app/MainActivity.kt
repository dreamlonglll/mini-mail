package com.minimail.app

import io.flutter.embedding.android.FlutterActivity
import io.flutter.embedding.engine.FlutterEngine

class MainActivity : FlutterActivity() {
    override fun configureFlutterEngine(flutterEngine: FlutterEngine) {
        // 先注册 pubspec 里的插件（其中有 webview_flutter_android），再注册 App 自己的
        super.configureFlutterEngine(flutterEngine)
        flutterEngine.plugins.add(WebViewMetricsPlugin())
    }
}
