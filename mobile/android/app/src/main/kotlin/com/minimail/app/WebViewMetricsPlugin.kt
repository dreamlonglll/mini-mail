package com.minimail.app

import io.flutter.embedding.engine.plugins.FlutterPlugin
import io.flutter.plugin.common.MethodCall
import io.flutter.plugin.common.MethodChannel
import io.flutter.plugins.webviewflutter.WebViewFlutterAndroidExternalApi

/**
 * 阅读页正文 WebView 的内容高度（lib/ui/html_body_view.dart）。
 *
 * 正文 WebView 禁用了 JavaScript，量不了 document 的高度，只能由原生侧读 WebView.getContentHeight()。
 * WebView 实例按 Dart 侧 AndroidWebViewController.webViewIdentifier 经 webview_flutter_android 的
 * 对外接口 WebViewFlutterAndroidExternalApi 取得（插件承诺这个接口按大版本保持兼容）。
 */
class WebViewMetricsPlugin : FlutterPlugin, MethodChannel.MethodCallHandler {
    private var channel: MethodChannel? = null
    private var binding: FlutterPlugin.FlutterPluginBinding? = null

    override fun onAttachedToEngine(binding: FlutterPlugin.FlutterPluginBinding) {
        this.binding = binding
        channel = MethodChannel(binding.binaryMessenger, CHANNEL).also {
            it.setMethodCallHandler(this)
        }
    }

    override fun onDetachedFromEngine(binding: FlutterPlugin.FlutterPluginBinding) {
        channel?.setMethodCallHandler(null)
        channel = null
        this.binding = null
    }

    override fun onMethodCall(call: MethodCall, result: MethodChannel.Result) {
        if (call.method != "contentHeight") {
            result.notImplemented()
            return
        }
        val id = call.argument<Number>("id")?.toLong()
        val binding = binding
        if (id == null || binding == null) {
            result.error("bad_args", "缺少 WebView 标识", null)
            return
        }
        val webView = WebViewFlutterAndroidExternalApi.getWebView(binding, id)
        if (webView == null) {
            result.success(null)
            return
        }
        // getContentHeight() 是 CSS 像素；乘以当前缩放比（页面缩放 × 屏幕密度，内容比视图宽时 WebView 会缩小
        // 以适应宽度）得到物理像素，再除以屏幕密度就是 Flutter 的逻辑像素
        @Suppress("DEPRECATION")
        val scale = webView.scale
        val density = webView.resources.displayMetrics.density
        result.success(webView.contentHeight.toDouble() * scale / density)
    }

    private companion object {
        const val CHANNEL = "com.minimail.app/webview_metrics"
    }
}
