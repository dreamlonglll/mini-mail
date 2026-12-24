package com.minimail.app

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.Intent
import androidx.core.content.FileProvider
import io.flutter.embedding.engine.plugins.FlutterPlugin
import io.flutter.embedding.engine.plugins.activity.ActivityAware
import io.flutter.embedding.engine.plugins.activity.ActivityPluginBinding
import io.flutter.plugin.common.MethodCall
import io.flutter.plugin.common.MethodChannel
import java.io.File

/**
 * 把下载好的新版安装包交给系统安装器（lib/platform/plugin_services.dart 的 installUpdate）。
 *
 * 只接受 cacheDir/updates 下的 .apk：那里的文件都由 Rust 侧校验过 SHA256。是否安装由用户在系统界面里决定；
 * 还没允许 Mini Mail 安装应用时，系统安装器会自己提示并带用户去设置里打开，这里不用处理。
 * 签名与已安装的版本不同的包，系统会拒绝。
 */
class UpdateInstallerPlugin :
    FlutterPlugin,
    ActivityAware,
    MethodChannel.MethodCallHandler {
    private var channel: MethodChannel? = null
    private var activity: Activity? = null

    override fun onAttachedToEngine(binding: FlutterPlugin.FlutterPluginBinding) {
        channel = MethodChannel(binding.binaryMessenger, CHANNEL).also {
            it.setMethodCallHandler(this)
        }
    }

    override fun onDetachedFromEngine(binding: FlutterPlugin.FlutterPluginBinding) {
        channel?.setMethodCallHandler(null)
        channel = null
    }

    override fun onAttachedToActivity(binding: ActivityPluginBinding) {
        activity = binding.activity
    }

    override fun onDetachedFromActivityForConfigChanges() {
        activity = null
    }

    override fun onReattachedToActivityForConfigChanges(binding: ActivityPluginBinding) {
        activity = binding.activity
    }

    override fun onDetachedFromActivity() {
        activity = null
    }

    override fun onMethodCall(call: MethodCall, result: MethodChannel.Result) {
        if (call.method == "install") install(call, result) else result.notImplemented()
    }

    private fun install(call: MethodCall, result: MethodChannel.Result) {
        val activity = activity
        val path = call.argument<String>("path")
        if (activity == null || path == null) {
            result.error("no_activity", "界面还没准备好，请稍后再试", null)
            return
        }
        try {
            val dir = File(activity.cacheDir, "updates").canonicalFile
            val apk = File(path).canonicalFile
            if (!apk.startsWith(dir) || apk.extension != "apk" || !apk.isFile) {
                result.error("bad_file", "安装包不存在，请重新下载", null)
                return
            }
            val uri = FileProvider.getUriForFile(activity, "${activity.packageName}.updates", apk)
            // 新任务：安装器不留在 Mini Mail 的任务里，升级时 Mini Mail 被系统结束不会连带关掉安装界面
            activity.startActivity(
                Intent(Intent.ACTION_VIEW)
                    .setDataAndType(uri, "application/vnd.android.package-archive")
                    .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK),
            )
            result.success(null)
        } catch (e: ActivityNotFoundException) {
            result.error("no_installer", "手机上没有可用的安装程序", null)
        } catch (e: Exception) {
            result.error("failed", e.message ?: e.javaClass.simpleName, null)
        }
    }

    private companion object {
        const val CHANNEL = "com.minimail.app/update"
    }
}

/** 只开放 cacheDir/updates（res/xml/update_file_paths.xml）。单独一个类：同名的 provider 在清单合并时会冲突。 */
class UpdateFileProvider : FileProvider()
