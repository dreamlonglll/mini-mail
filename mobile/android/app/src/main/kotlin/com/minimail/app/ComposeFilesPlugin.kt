package com.minimail.app

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.provider.OpenableColumns
import io.flutter.embedding.engine.plugins.FlutterPlugin
import io.flutter.embedding.engine.plugins.activity.ActivityAware
import io.flutter.embedding.engine.plugins.activity.ActivityPluginBinding
import io.flutter.plugin.common.MethodCall
import io.flutter.plugin.common.MethodChannel
import io.flutter.plugin.common.PluginRegistry
import java.io.File
import java.io.IOException
import java.util.UUID
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors

/**
 * 写信时选附件（lib/platform/plugin_services.dart 的 pickAttachments / deletePickedFile）。
 *
 * 用系统文件选择器 ACTION_OPEN_DOCUMENT（可多选）：不需要任何存储权限，用户在系统界面里选，App 只拿到选中文件的
 * 临时读取授权。选中的文件在后台线程复制到 cacheDir/compose/<随机名>（Rust 侧按路径读取，存进草稿箱后由写信页删掉），
 * 超过大小上限的不复制、只报文件名。上次没删掉的副本（例如 App 被系统杀掉）在下次选文件时清理超过一天的。
 */
class ComposeFilesPlugin :
    FlutterPlugin,
    ActivityAware,
    MethodChannel.MethodCallHandler,
    PluginRegistry.ActivityResultListener {
    private var channel: MethodChannel? = null
    private var appContext: Context? = null
    private var activityBinding: ActivityPluginBinding? = null
    private var pending: MethodChannel.Result? = null
    private var pendingMaxBytes = Long.MAX_VALUE
    private val io: ExecutorService = Executors.newSingleThreadExecutor()
    private val main = Handler(Looper.getMainLooper())

    override fun onAttachedToEngine(binding: FlutterPlugin.FlutterPluginBinding) {
        appContext = binding.applicationContext
        channel = MethodChannel(binding.binaryMessenger, CHANNEL).also {
            it.setMethodCallHandler(this)
        }
    }

    override fun onDetachedFromEngine(binding: FlutterPlugin.FlutterPluginBinding) {
        channel?.setMethodCallHandler(null)
        channel = null
        appContext = null
        io.shutdown()
    }

    override fun onAttachedToActivity(binding: ActivityPluginBinding) = attach(binding)

    override fun onDetachedFromActivityForConfigChanges() = detach()

    override fun onReattachedToActivityForConfigChanges(binding: ActivityPluginBinding) =
        attach(binding)

    override fun onDetachedFromActivity() = detach()

    private fun attach(binding: ActivityPluginBinding) {
        activityBinding = binding
        binding.addActivityResultListener(this)
    }

    private fun detach() {
        activityBinding?.removeActivityResultListener(this)
        activityBinding = null
    }

    override fun onMethodCall(call: MethodCall, result: MethodChannel.Result) {
        when (call.method) {
            "pick" -> pick(call, result)
            "delete" -> delete(call, result)
            else -> result.notImplemented()
        }
    }

    private fun pick(call: MethodCall, result: MethodChannel.Result) {
        val activity = activityBinding?.activity
        if (activity == null) {
            result.error("no_activity", "界面还没准备好，请稍后再试", null)
            return
        }
        if (pending != null) {
            result.error("busy", "正在选择文件", null)
            return
        }
        val intent = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "*/*"
            putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
        }
        pending = result
        pendingMaxBytes = call.argument<Number>("maxBytes")?.toLong() ?: Long.MAX_VALUE
        try {
            activity.startActivityForResult(intent, REQUEST_CODE)
        } catch (e: ActivityNotFoundException) {
            pending = null
            result.error("no_picker", "手机上没有可以选择文件的应用", null)
        }
    }

    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?): Boolean {
        if (requestCode != REQUEST_CODE) return false
        val result = pending ?: return true
        pending = null
        val uris = if (resultCode == Activity.RESULT_OK && data != null) selectedUris(data) else emptyList()
        val context = appContext
        if (uris.isEmpty() || context == null) {
            result.success(outcome(emptyList(), emptyList(), emptyList()))
            return true
        }
        val maxBytes = pendingMaxBytes
        io.execute {
            val copied = copyAll(context, uris, maxBytes)
            main.post { result.success(copied) }
        }
        return true
    }

    private fun selectedUris(data: Intent): List<Uri> {
        val clip = data.clipData
        if (clip != null) return (0 until clip.itemCount).mapNotNull { clip.getItemAt(it).uri }
        return listOfNotNull(data.data)
    }

    private fun outcome(
        files: List<Map<String, Any>>,
        tooLarge: List<String>,
        failed: List<String>,
    ): Map<String, Any> = mapOf("files" to files, "tooLarge" to tooLarge, "failed" to failed)

    private fun copyAll(context: Context, uris: List<Uri>, maxBytes: Long): Map<String, Any> {
        val dir = composeDir(context)
        cleanStale(dir)
        val files = mutableListOf<Map<String, Any>>()
        val tooLarge = mutableListOf<String>()
        val failed = mutableListOf<String>()
        for (uri in uris) {
            val (name, declaredSize) = describe(context, uri)
            if (declaredSize != null && declaredSize > maxBytes) {
                tooLarge.add(name)
                continue
            }
            val target = File(dir, UUID.randomUUID().toString())
            try {
                val size = copy(context, uri, target, maxBytes)
                if (size == null) {
                    target.delete()
                    tooLarge.add(name)
                    continue
                }
                val mime = context.contentResolver.getType(uri) ?: "application/octet-stream"
                files.add(
                    mapOf(
                        "path" to target.absolutePath,
                        "name" to name,
                        "mimeType" to mime,
                        "size" to size,
                    ),
                )
            } catch (e: Exception) {
                target.delete()
                failed.add(name)
            }
        }
        return outcome(files, tooLarge, failed)
    }

    /** 显示名与大小（提供方不报大小时为 null）。 */
    private fun describe(context: Context, uri: Uri): Pair<String, Long?> {
        var name: String? = null
        var size: Long? = null
        try {
            context.contentResolver.query(
                uri,
                arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE),
                null,
                null,
                null,
            )?.use { cursor ->
                if (cursor.moveToFirst()) {
                    val nameIndex = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                    if (nameIndex >= 0 && !cursor.isNull(nameIndex)) name = cursor.getString(nameIndex)
                    val sizeIndex = cursor.getColumnIndex(OpenableColumns.SIZE)
                    if (sizeIndex >= 0 && !cursor.isNull(sizeIndex)) size = cursor.getLong(sizeIndex)
                }
            }
        } catch (e: Exception) {
            // 查不到就用路径最后一段作文件名，大小以实际复制的为准
        }
        val shown = name?.trim()?.takeIf { it.isNotEmpty() }
            ?: uri.lastPathSegment?.substringAfterLast('/')?.takeIf { it.isNotEmpty() }
            ?: "附件"
        return shown to size
    }

    /** 复制到 [target]，返回字节数；超过 [maxBytes] 时返回 null（提供方报的大小不一定准，以实际读到的为准）。 */
    private fun copy(context: Context, uri: Uri, target: File, maxBytes: Long): Long? {
        val input = context.contentResolver.openInputStream(uri) ?: throw IOException("打不开文件")
        input.use { source ->
            target.outputStream().use { sink ->
                val buffer = ByteArray(64 * 1024)
                var total = 0L
                while (true) {
                    val n = source.read(buffer)
                    if (n < 0) break
                    total += n
                    if (total > maxBytes) return null
                    sink.write(buffer, 0, n)
                }
                return total
            }
        }
    }

    /** 只删 cacheDir/compose 下由本插件复制出来的文件。 */
    private fun delete(call: MethodCall, result: MethodChannel.Result) {
        val context = appContext
        val path = call.argument<String>("path")
        if (context == null || path == null) {
            result.success(false)
            return
        }
        io.execute {
            val dir = composeDir(context).canonicalFile
            val file = File(path).canonicalFile
            val deleted = file.parentFile == dir && (!file.exists() || file.delete())
            main.post { result.success(deleted) }
        }
    }

    private fun composeDir(context: Context): File =
        File(context.cacheDir, "compose").also { it.mkdirs() }

    private fun cleanStale(dir: File) {
        val cutoff = System.currentTimeMillis() - STALE_MILLIS
        dir.listFiles()?.forEach { if (it.lastModified() < cutoff) it.delete() }
    }

    private companion object {
        const val CHANNEL = "com.minimail.app/files"
        const val REQUEST_CODE = 7301
        const val STALE_MILLIS = 24L * 60 * 60 * 1000
    }
}
