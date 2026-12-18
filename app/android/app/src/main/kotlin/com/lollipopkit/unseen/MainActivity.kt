package com.lollipopkit.unseen

import android.app.Activity
import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.ComponentName
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.ColorSpace
import android.graphics.ImageDecoder
import android.graphics.Matrix
import android.media.ExifInterface
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Environment
import android.os.ext.SdkExtensions
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.util.Log
import android.webkit.MimeTypeMap
import androidx.core.content.FileProvider
import com.radzivon.bartoshyk.avif.coder.Coder
import com.radzivon.bartoshyk.avif.coder.PreferredColorConfig
import io.flutter.embedding.android.FlutterActivity
import io.flutter.embedding.engine.FlutterEngine
import io.flutter.plugin.common.MethodChannel
import java.io.File
import java.util.UUID
import java.util.concurrent.Executors

class MainActivity : FlutterActivity() {
    /** Chosen launcher icon, applied in [onStop]. */
    private var pendingIcon: String? = null
    private val ioExecutor = Executors.newSingleThreadExecutor()
    private var platformChannel: MethodChannel? = null
    @Volatile
    private var dartReady = false
    private val pendingIncoming = mutableListOf<String>()
    private var pendingPickResult: MethodChannel.Result? = null
    private val launchId = UUID.randomUUID().toString()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        cleanupStaleIncomingDirs()
        val fromHistory = (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY) != 0
        if (savedInstanceState == null && !fromHistory) {
            handleShareIntent(intent)
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleShareIntent(intent)
    }

    @Suppress("DEPRECATION")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        if (requestCode == REQ_PICK_MEDIA) {
            val callback = pendingPickResult
            pendingPickResult = null
            if (callback == null) return
            if (resultCode != Activity.RESULT_OK || data == null || ioExecutor.isShutdown) {
                callback.success(emptyList<String>())
                return
            }
            val uris = buildList {
                data.clipData?.let { clip ->
                    for (i in 0 until clip.itemCount) {
                        clip.getItemAt(i).uri?.let(::add)
                    }
                }
                if (isEmpty()) {
                    data.data?.let(::add)
                }
            }
            if (uris.isEmpty()) {
                callback.success(emptyList<String>())
                return
            }
            ioExecutor.execute {
                var lastError: String? = null
                val copied = try {
                    uris.mapNotNull { uri ->
                        val (path, err) = copyUriToIncomingCacheWithError(uri)
                        if (err != null) lastError = err
                        path
                    }
                } catch (e: Throwable) {
                    lastError = errorSummary(e)
                    Log.w(TAG, "Failed to copy picked media", e)
                    emptyList()
                }
                runOnUiThread {
                    if (copied.isEmpty() && lastError != null) {
                        callback.error("decode_failed", lastError, null)
                    } else {
                        callback.success(copied)
                    }
                }
            }
            return
        }
        super.onActivityResult(requestCode, resultCode, data)
    }

    private fun cleanupStaleIncomingDirs() {
        if (ioExecutor.isShutdown) return
        val keep = launchId
        ioExecutor.execute {
            runCatching {
                val root = File(cacheDir, "incoming")
                root.listFiles()?.forEach { entry ->
                    if (entry.name != keep) {
                        entry.deleteRecursively()
                    }
                }
            }
        }
    }

    override fun configureFlutterEngine(flutterEngine: FlutterEngine) {
        super.configureFlutterEngine(flutterEngine)
        val messenger = flutterEngine.dartExecutor.binaryMessenger
        MethodChannel(messenger, "com.lollipopkit.unseen/app_icon")
            .setMethodCallHandler { call, result ->
                when (call.method) {
                    "get" -> result.success(
                        pendingIcon ?: launcherIcons().firstNotNullOfOrNull { (name, on) -> name.takeIf { on } },
                    )
                    "set" -> {
                        val name = call.arguments as? String
                        if (name == null || name !in launcherIcons()) {
                            result.error("app_icon", "No launcher icon named $name", null)
                        } else {
                            pendingIcon = name
                            result.success(null)
                        }
                    }
                    else -> result.notImplemented()
                }
            }
        MethodChannel(messenger, "com.lollipopkit.unseen/bundled_model")
            .setMethodCallHandler { call, result ->
                if (call.method != "extract") {
                    result.notImplemented()
                    return@setMethodCallHandler
                }
                val dirPath = call.argument<String>("dir")
                if (dirPath.isNullOrEmpty()) {
                    result.error("bundled_model", "Missing dir", null)
                    return@setMethodCallHandler
                }
                if (ioExecutor.isShutdown) {
                    result.error("bundled_model", "Activity is shutting down", null)
                    return@setMethodCallHandler
                }
                ioExecutor.execute {
                    try {
                        val path = extractBundledModel(File(dirPath))
                        runOnUiThread { result.success(path) }
                    } catch (e: Throwable) {
                        runOnUiThread { result.error("bundled_model", e.message ?: e.toString(), null) }
                    }
                }
            }
        val channel = MethodChannel(messenger, "com.lollipopkit.unseen/platform")
        platformChannel = channel
        channel.setMethodCallHandler { call, result ->
            when (call.method) {
                "pickMedia" -> {
                    val multiple = call.argument<Boolean>("multiple") ?: true
                    val allowVideo = call.argument<Boolean>("allowVideo") ?: true
                    launchSystemMediaPicker(multiple, allowVideo, result)
                }
                "copyImage" -> {
                    val path = call.argument<String>("path")
                    if (path.isNullOrEmpty() || ioExecutor.isShutdown) {
                        result.success(false)
                        return@setMethodCallHandler
                    }
                    ioExecutor.execute {
                        val staged = try {
                            stageClipboardFile(File(path))
                        } catch (_: Throwable) {
                            null
                        }
                        runOnUiThread {
                            val ok = staged != null && setClipboardImage(staged)
                            result.success(ok)
                        }
                    }
                }
                "readClipboardImage" -> {
                    if (ioExecutor.isShutdown) {
                        result.success(emptyList<String>())
                        return@setMethodCallHandler
                    }
                    val snapshot = readClipboardCandidateUris()
                    if (snapshot.first.isEmpty()) {
                        result.success(emptyList<String>())
                        return@setMethodCallHandler
                    }
                    val (uris, clipHasImageMime) = snapshot
                    ioExecutor.execute {
                        val imageUris = uris.filter { isClipboardImageUri(it, clipHasImageMime) }
                        if (imageUris.isEmpty()) {
                            runOnUiThread { result.success(emptyList<String>()) }
                            return@execute
                        }
                        var lastError: String? = null
                        val copied = try {
                            imageUris.mapNotNull { uri ->
                                val (path, err) = copyUriToIncomingCacheWithError(uri)
                                if (err != null) lastError = err
                                path
                            }
                        } catch (e: Throwable) {
                            lastError = errorSummary(e)
                            Log.w(TAG, "Failed to copy clipboard image", e)
                            emptyList()
                        }
                        runOnUiThread {
                            if (copied.isEmpty() && lastError != null) {
                                result.error("decode_failed", lastError, null)
                            } else {
                                result.success(copied)
                            }
                        }
                    }
                }
                "saveImage" -> {
                    val path = call.argument<String>("path")
                    if (path.isNullOrEmpty() || ioExecutor.isShutdown) {
                        result.success(false)
                        return@setMethodCallHandler
                    }
                    ioExecutor.execute {
                        val ok = try {
                            saveImageToMediaStore(File(path))
                        } catch (_: Throwable) {
                            false
                        }
                        runOnUiThread { result.success(ok) }
                    }
                }
                "prepareImage" -> {
                    val path = call.argument<String>("path")
                    if (path.isNullOrEmpty() || ioExecutor.isShutdown) {
                        result.success(null)
                        return@setMethodCallHandler
                    }
                    ioExecutor.execute {
                        val prepared = try {
                            prepareLocalImage(File(path))
                        } catch (_: Throwable) {
                            null
                        }
                        runOnUiThread { result.success(prepared) }
                    }
                }
                "getIncomingFiles" -> {
                    dartReady = true
                    val items = synchronized(pendingIncoming) {
                        val copy = pendingIncoming.toList()
                        pendingIncoming.clear()
                        copy
                    }
                    result.success(items)
                }
                else -> result.notImplemented()
            }
        }
    }

    private fun openDocumentIntent(multiple: Boolean, allowVideo: Boolean): Intent {
        return Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = if (allowVideo) "*/*" else "image/*"
            if (allowVideo) {
                putExtra(Intent.EXTRA_MIME_TYPES, arrayOf("image/*", "video/*"))
            }
            putExtra(Intent.EXTRA_ALLOW_MULTIPLE, multiple)
        }
    }

    @Suppress("DEPRECATION")
    private fun launchSystemMediaPicker(
        multiple: Boolean,
        allowVideo: Boolean,
        result: MethodChannel.Result,
    ) {
        if (pendingPickResult != null) {
            result.success(emptyList<String>())
            return
        }
        val hasPhotoPicker = Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU ||
            (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R &&
                SdkExtensions.getExtensionVersion(Build.VERSION_CODES.R) >= 2)
        val candidates = buildList {
            if (hasPhotoPicker) {
                add(
                    Intent(MediaStore.ACTION_PICK_IMAGES).apply {
                        if (!allowVideo) type = "image/*"
                        if (multiple) {
                            putExtra(MediaStore.EXTRA_PICK_IMAGES_MAX, MediaStore.getPickImagesMaxLimit())
                        }
                    },
                )
            }
            add(openDocumentIntent(multiple, allowVideo))
        }
        pendingPickResult = result
        for (candidate in candidates) {
            try {
                startActivityForResult(candidate, REQ_PICK_MEDIA)
                return
            } catch (_: Throwable) {
                // Fall back to ACTION_OPEN_DOCUMENT if ACTION_PICK_IMAGES is unavailable.
            }
        }
        pendingPickResult = null
        result.success(emptyList<String>())
    }

    private fun handleShareIntent(intent: Intent?) {
        if (intent == null || ioExecutor.isShutdown) return
        val uris = extractShareUris(intent)
        if (uris.isEmpty()) return
        // Mark consumed so configuration changes or relaunches do not replay it.
        intent.action = Intent.ACTION_MAIN
        intent.removeExtra(Intent.EXTRA_STREAM)
        intent.clipData = null
        ioExecutor.execute {
            val copied = try {
                uris.mapNotNull(::copyUriToIncomingCache)
            } catch (_: Throwable) {
                emptyList()
            }
            if (copied.isEmpty()) return@execute
            runOnUiThread {
                val ch = platformChannel
                if (dartReady && ch != null) {
                    ch.invokeMethod("onIncomingFiles", copied)
                } else {
                    synchronized(pendingIncoming) { pendingIncoming.addAll(copied) }
                }
            }
        }
    }

    private fun extractShareUris(intent: Intent): List<Uri> {
        val fromExtra = when (intent.action) {
            Intent.ACTION_SEND -> {
                val u = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
                } else {
                    @Suppress("DEPRECATION")
                    intent.getParcelableExtra(Intent.EXTRA_STREAM)
                }
                listOfNotNull(u)
            }
            Intent.ACTION_SEND_MULTIPLE -> {
                val list = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java)
                } else {
                    @Suppress("DEPRECATION")
                    intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM)
                }
                list.orEmpty()
            }
            else -> return emptyList()
        }
        if (fromExtra.isNotEmpty()) return fromExtra
        val clip = intent.clipData ?: return emptyList()
        return buildList {
            for (i in 0 until clip.itemCount) {
                clip.getItemAt(i).uri?.let(::add)
            }
        }
    }

    private fun copyUriToIncomingCache(uri: Uri): String? =
        copyUriToIncomingCacheWithError(uri).first

    private fun copyUriToIncomingCacheWithError(uri: Uri): Pair<String?, String?> {
        val dir = File(File(cacheDir, "incoming"), launchId).apply { mkdirs() }
        var dst: File? = null
        var rawTmp: File? = null
        return try {
            val mime = contentResolver.getType(uri)?.lowercase().orEmpty()
            val (displayName, sizeBytes) = queryMeta(uri)
            val ext = guessExtension(displayName, mime)
            val isVideo = mime.startsWith("video/") || ext in VIDEO_EXTS
            if (!isVideo && sizeBytes != null && sizeBytes > MAX_INCOMING_BYTES) {
                return null to "Image exceeds 256 MB limit"
            }
            val stem = sanitizeStem(displayName?.substringBeforeLast('.'))
            val isNativeImage = mime in NATIVE_IMAGE_MIMES ||
                (mime.isEmpty() && ext in NATIVE_IMAGE_EXTS)
            if (isVideo || isNativeImage) {
                val safeExt = if (isVideo) {
                    ext.ifEmpty { "mp4" }
                } else {
                    ext.ifEmpty {
                        when (mime) {
                            "image/png" -> "png"
                            "image/webp" -> "webp"
                            else -> "jpg"
                        }
                    }
                }
                val target = File(dir, uniqueFileName(stem, safeExt))
                dst = target
                val ok = contentResolver.openInputStream(uri)?.use { input ->
                    target.outputStream().use { output ->
                        val limit = if (isVideo) Long.MAX_VALUE else MAX_INCOMING_BYTES
                        copyBounded(input, output, limit)
                    }
                } ?: false
                if (!ok || target.length() == 0L) {
                    target.delete()
                    return null to "Failed to read selected file"
                }
                return target.absolutePath to null
            }

            // 1. Ask provider for a transcoded JPEG stream first (avoids OS HEVC codec bugs
            //    on iOS 18+ HDR HEIC when cloud/MediaProvider can serve compatible JPEG).
            tryCopyProviderTypedImage(uri, dir, stem)?.let { return it to null }

            // 2. Stage raw bytes once to a local file so ExifInterface / ImageDecoder /
            //    BitmapFactory operate on a seekable local file instead of a remote FUSE FD.
            val staged = File(dir, uniqueFileName("raw-$stem", ext.ifEmpty { "bin" }))
            rawTmp = staged
            val stagedOk = contentResolver.openInputStream(uri)?.use { input ->
                staged.outputStream().use { output ->
                    copyBounded(input, output, MAX_INCOMING_BYTES)
                }
            } ?: false
            if (!stagedOk || staged.length() == 0L) {
                return null to "Failed to read image data"
            }

            // If the payload is already JPEG/PNG/WebP despite a non-native MIME/extension, keep it directly.
            sniffNativeImageExt(staged)?.let { nativeExt ->
                val target = File(dir, uniqueFileName(stem, nativeExt))
                dst = target
                moveAtomically(staged, target)
                rawTmp = null
                return target.absolutePath to null
            }

            val (cameraMake, cameraModel, orientation) = runCatching {
                val exif = ExifInterface(staged)
                val (make, model) = readCameraExif(exif)
                val orient = exif.getAttributeInt(
                    ExifInterface.TAG_ORIENTATION,
                    ExifInterface.ORIENTATION_NORMAL,
                )
                Triple(make, model, orient)
            }.getOrNull() ?: Triple(null, null, ExifInterface.ORIENTATION_NORMAL)

            val (bitmap, decodeErr) = decodeBitmapWithFallbacks(staged, uri, orientation)
            if (bitmap == null) {
                Log.w(TAG, "All decoders failed for $uri (mime=$mime, ext=$ext): $decodeErr")
                return null to (decodeErr ?: "Unsupported image format ($mime)")
            }
            val target = File(dir, uniqueFileName(stem, "jpg"))
            dst = target
            writeUprightJpeg(bitmap, target, cameraMake, cameraModel)
                ?: return null to "Failed to encode JPEG"
            target.absolutePath to null
        } catch (e: Throwable) {
            Log.w(TAG, "copyUriToIncomingCache failed for $uri", e)
            dst?.delete()
            null to errorSummary(e)
        } finally {
            rawTmp?.delete()
        }
    }

    private fun errorSummary(e: Throwable): String =
        e.message?.takeIf { it.isNotBlank() } ?: e.javaClass.simpleName

    private fun readHeader(input: java.io.InputStream, maxLen: Int): Pair<ByteArray, Int> {
        val head = ByteArray(maxLen)
        var read = 0
        while (read < maxLen) {
            val n = input.read(head, read, maxLen - read)
            if (n < 0) break
            if (n == 0) continue
            read += n
        }
        return head to read
    }

    private fun tryCopyProviderTypedImage(uri: Uri, dir: File, stem: String): String? {
        var target: File? = null
        return try {
            contentResolver.openTypedAssetFileDescriptor(uri, "image/jpeg", null)?.use { afd ->
                afd.createInputStream().use { input ->
                    val (head, read) = readHeader(input, 12)
                    val nativeExt = sniffNativeImageExt(head, read) ?: return@use null
                    val dst = File(dir, uniqueFileName(stem, nativeExt))
                    target = dst
                    val ok = dst.outputStream().use { output ->
                        output.write(head, 0, read)
                        copyBounded(input, output, MAX_INCOMING_BYTES - read)
                    }
                    if (!ok || dst.length() == 0L) {
                        dst.delete()
                        null
                    } else {
                        target = null
                        dst.absolutePath
                    }
                }
            }
        } catch (e: Throwable) {
            Log.w(TAG, "openTypedAssetFileDescriptor(image/jpeg) failed for $uri: ${errorSummary(e)}")
            target?.delete()
            null
        }
    }

    private fun sniffNativeImageExt(file: File): String? {
        val (head, n) = runCatching {
            file.inputStream().use { readHeader(it, 12) }
        }.getOrNull() ?: return null
        return sniffNativeImageExt(head, n)
    }

    private fun sniffNativeImageExt(head: ByteArray, len: Int): String? {
        if (len >= 3 &&
            (head[0].toInt() and 0xFF) == 0xFF &&
            (head[1].toInt() and 0xFF) == 0xD8 &&
            (head[2].toInt() and 0xFF) == 0xFF
        ) {
            return "jpg"
        }
        if (len >= 8 &&
            (head[0].toInt() and 0xFF) == 0x89 &&
            head[1] == 0x50.toByte() &&
            head[2] == 0x4E.toByte() &&
            head[3] == 0x47.toByte() &&
            head[4] == 0x0D.toByte() &&
            head[5] == 0x0A.toByte() &&
            head[6] == 0x1A.toByte() &&
            head[7] == 0x0A.toByte()
        ) {
            return "png"
        }
        if (len >= 12 &&
            head[0] == 'R'.code.toByte() &&
            head[1] == 'I'.code.toByte() &&
            head[2] == 'F'.code.toByte() &&
            head[3] == 'F'.code.toByte() &&
            head[8] == 'W'.code.toByte() &&
            head[9] == 'E'.code.toByte() &&
            head[10] == 'B'.code.toByte() &&
            head[11] == 'P'.code.toByte()
        ) {
            return "webp"
        }
        return null
    }

    private fun decodeBitmapWithFallbacks(
        stagedFile: File,
        uri: Uri?,
        exifOrientation: Int,
    ): Pair<Bitmap?, String?> {
        var lastError: String? = null
        var partialFallback: Bitmap? = null

        fun keepOrRecyclePartial(candidate: Bitmap) {
            if (partialFallback == null) {
                partialFallback = candidate
            } else {
                candidate.recycle()
            }
        }

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            // Attempt 1: ImageDecoder on local staged file, software allocator + sRGB.
            try {
                var partial = false
                val src = ImageDecoder.createSource(stagedFile)
                val bmp = ImageDecoder.decodeBitmap(src) { decoder, _, _ ->
                    decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
                    decoder.setTargetColorSpace(ColorSpace.get(ColorSpace.Named.SRGB))
                    decoder.setOnPartialImageListener {
                        partial = true
                        true
                    }
                }
                if (!partial) {
                    partialFallback?.recycle()
                    return bmp to null
                }
                Log.w(TAG, "ImageDecoder(file, SW) returned partial image; trying full fallback decoders")
                keepOrRecyclePartial(bmp)
            } catch (e: Throwable) {
                lastError = errorSummary(e)
                Log.w(TAG, "ImageDecoder(file, SW) failed: $lastError")
            }

            // Attempt 2: ImageDecoder on local staged file with default/hardware allocator,
            // then copy to software ARGB_8888 (some 10-bit HEVC decoders require hardware output).
            try {
                var partial = false
                val src = ImageDecoder.createSource(stagedFile)
                val hw = ImageDecoder.decodeBitmap(src) { decoder, _, _ ->
                    decoder.allocator = ImageDecoder.ALLOCATOR_DEFAULT
                    decoder.setTargetColorSpace(ColorSpace.get(ColorSpace.Named.SRGB))
                    decoder.setOnPartialImageListener {
                        partial = true
                        true
                    }
                }
                val sw = ensureSoftwareArgb8888(hw)
                if (sw != null) {
                    if (!partial) {
                        partialFallback?.recycle()
                        return sw to null
                    }
                    Log.w(TAG, "ImageDecoder(file, HW) returned partial image; trying further fallbacks")
                    keepOrRecyclePartial(sw)
                } else {
                    lastError = "Failed to copy hardware bitmap to ARGB_8888"
                    Log.w(TAG, "ImageDecoder(file, HW): $lastError")
                }
            } catch (e: Throwable) {
                lastError = errorSummary(e)
                Log.w(TAG, "ImageDecoder(file, HW) failed: $lastError")
            }
        }

        // Attempt 3: BitmapFactory on local staged file + manual EXIF rotation.
        try {
            val opts = BitmapFactory.Options().apply {
                inPreferredConfig = Bitmap.Config.ARGB_8888
            }
            val raw = BitmapFactory.decodeFile(stagedFile.absolutePath, opts)
            if (raw != null) {
                partialFallback?.recycle()
                return applyExifOrientation(raw, exifOrientation) to null
            }
            lastError = lastError ?: "BitmapFactory returned null"
            Log.w(TAG, "BitmapFactory(file) returned null")
        } catch (e: Throwable) {
            lastError = errorSummary(e)
            Log.w(TAG, "BitmapFactory(file) failed: $lastError")
        }

        // Attempt 4: ImageDecoder directly on the content URI (in case provider handles metadata).
        if (uri != null && Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            try {
                var partial = false
                val src = ImageDecoder.createSource(contentResolver, uri)
                val hw = ImageDecoder.decodeBitmap(src) { decoder, _, _ ->
                    decoder.allocator = ImageDecoder.ALLOCATOR_DEFAULT
                    decoder.setTargetColorSpace(ColorSpace.get(ColorSpace.Named.SRGB))
                    decoder.setOnPartialImageListener {
                        partial = true
                        true
                    }
                }
                val sw = ensureSoftwareArgb8888(hw)
                if (sw != null) {
                    if (!partial) {
                        partialFallback?.recycle()
                        return sw to null
                    }
                    Log.w(TAG, "ImageDecoder(uri, HW) returned partial image")
                    keepOrRecyclePartial(sw)
                } else {
                    lastError = "Failed to copy hardware bitmap to ARGB_8888"
                    Log.w(TAG, "ImageDecoder(uri, HW): $lastError")
                }
            } catch (e: Throwable) {
                lastError = errorSummary(e)
                Log.w(TAG, "ImageDecoder(uri, HW) failed: $lastError")
            }
        }

        // Attempt 5: Software HEIF/AVIF decoder (libheif/libde265/dav1d via avif-coder)
        // for iOS 18+ HDR HEIC screenshots & AVIF images rejected by Android's MediaCodec.
        if (stagedFile.length() in 1..MAX_SW_HEIF_BYTES) {
            try {
                val bytes = stagedFile.readBytes()
                val coder = Coder()
                if (coder.isSupportedImage(bytes)) {
                    val decoded = coder.decode(bytes, PreferredColorConfig.RGBA_8888)
                    val sw = ensureSoftwareArgb8888(decoded)
                    if (sw != null) {
                        partialFallback?.recycle()
                        return sw to null
                    }
                    lastError = "avif-coder returned non-copyable bitmap"
                    Log.w(TAG, "avif-coder: $lastError")
                }
            } catch (e: Throwable) {
                lastError = errorSummary(e)
                Log.w(TAG, "avif-coder failed: $lastError")
            }
        }

        partialFallback?.let { rescued ->
            Log.w(TAG, "All full decoders failed; falling back to partial ImageDecoder bitmap")
            return rescued to null
        }
        return null to lastError
    }

    private fun ensureSoftwareArgb8888(bmp: Bitmap): Bitmap? {
        if (bmp.config == Bitmap.Config.ARGB_8888) return bmp
        return try {
            bmp.copy(Bitmap.Config.ARGB_8888, false)
        } finally {
            bmp.recycle()
        }
    }

    private fun applyExifOrientation(bmp: Bitmap, orientation: Int): Bitmap {
        val m = Matrix()
        when (orientation) {
            ExifInterface.ORIENTATION_FLIP_HORIZONTAL -> m.setScale(-1f, 1f)
            ExifInterface.ORIENTATION_ROTATE_180 -> m.setRotate(180f)
            ExifInterface.ORIENTATION_FLIP_VERTICAL -> {
                m.setRotate(180f)
                m.postScale(-1f, 1f)
            }
            ExifInterface.ORIENTATION_TRANSPOSE -> {
                m.setRotate(90f)
                m.postScale(-1f, 1f)
            }
            ExifInterface.ORIENTATION_ROTATE_90 -> m.setRotate(90f)
            ExifInterface.ORIENTATION_TRANSVERSE -> {
                m.setRotate(-90f)
                m.postScale(-1f, 1f)
            }
            ExifInterface.ORIENTATION_ROTATE_270 -> m.setRotate(-90f)
            else -> return bmp
        }
        return try {
            val rotated = Bitmap.createBitmap(bmp, 0, 0, bmp.width, bmp.height, m, true)
            if (rotated !== bmp) bmp.recycle()
            rotated
        } catch (_: Throwable) {
            bmp
        }
    }

    private fun queryMeta(uri: Uri): Pair<String?, Long?> {
        var name: String? = null
        var size: Long? = null
        runCatching {
            contentResolver.query(
                uri,
                arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE),
                null,
                null,
                null,
            )?.use { c ->
                if (c.moveToFirst()) {
                    if (!c.isNull(0)) name = c.getString(0)
                    if (!c.isNull(1)) size = c.getLong(1)
                }
            }
        }
        return name to size
    }

    private fun readCameraExif(exif: ExifInterface): Pair<String?, String?> {
        val make = exif.getAttribute(ExifInterface.TAG_MAKE)?.trim()?.takeIf { it.isNotEmpty() }
        val model = exif.getAttribute(ExifInterface.TAG_MODEL)?.trim()?.takeIf { it.isNotEmpty() }
        return make to model
    }

    private fun writeUprightJpeg(
        bitmap: Bitmap,
        target: File,
        cameraMake: String? = null,
        cameraModel: String? = null,
    ): File? {
        var toCompress = bitmap
        var flat: Bitmap? = null
        try {
            val needsSoftware = Build.VERSION.SDK_INT >= Build.VERSION_CODES.O &&
                (bitmap.config == Bitmap.Config.HARDWARE ||
                    bitmap.config == Bitmap.Config.RGBA_F16 ||
                    (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
                        bitmap.config == Bitmap.Config.RGBA_1010102))
            if (bitmap.hasAlpha() || needsSoftware) {
                val src = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O &&
                    bitmap.config == Bitmap.Config.HARDWARE
                ) {
                    bitmap.copy(Bitmap.Config.ARGB_8888, false) ?: return null
                } else {
                    bitmap
                }
                try {
                    val opaque = Bitmap.createBitmap(src.width, src.height, Bitmap.Config.ARGB_8888)
                    flat = opaque
                    Canvas(opaque).apply {
                        drawColor(Color.WHITE)
                        drawBitmap(src, 0f, 0f, null)
                    }
                    toCompress = opaque
                } finally {
                    if (src !== bitmap) src.recycle()
                }
            }
            target.outputStream().use { output ->
                if (!toCompress.compress(Bitmap.CompressFormat.JPEG, 95, output)) {
                    target.delete()
                    return null
                }
            }
            if (cameraMake != null || cameraModel != null) {
                // Preserve only non-identifying camera Make/Model (never GPS/personal EXIF)
                // so downstream `is_camera_photo` identifies transcoded HEIC camera photos.
                runCatching {
                    val exif = ExifInterface(target)
                    cameraMake?.let { exif.setAttribute(ExifInterface.TAG_MAKE, it) }
                    cameraModel?.let { exif.setAttribute(ExifInterface.TAG_MODEL, it) }
                    exif.saveAttributes()
                }
            }
            return target
        } finally {
            flat?.recycle()
            bitmap.recycle()
        }
    }

    private fun guessExtension(displayName: String?, mime: String): String {
        val fromMime = if (mime.isNotEmpty()) {
            MimeTypeMap.getSingleton().getExtensionFromMimeType(mime)
        } else null
        val cleanedMime = sanitizeExtension(fromMime)
        if (cleanedMime.isNotEmpty()) {
            return if (cleanedMime == "jpeg") "jpg" else cleanedMime
        }
        if (displayName != null) {
            val dot = displayName.lastIndexOf('.')
            if (dot > 0 && dot < displayName.length - 1) {
                val cleaned = sanitizeExtension(displayName.substring(dot + 1))
                if (cleaned.isNotEmpty()) return cleaned
            }
        }
        return ""
    }

    private fun sanitizeExtension(raw: String?): String {
        if (raw.isNullOrEmpty()) return ""
        return raw.lowercase().filter { it in 'a'..'z' || it in '0'..'9' }.take(8)
    }

    private fun sanitizeStem(raw: String?): String {
        val cleaned = raw.orEmpty()
            .filter { it in 'a'..'z' || it in 'A'..'Z' || it in '0'..'9' || it == '-' || it == '_' }
            .take(40)
        return cleaned.ifEmpty { "image" }
    }

    private fun uniqueFileName(stem: String, ext: String): String {
        val suffix = UUID.randomUUID().toString().take(8)
        return "$stem-$suffix.$ext"
    }

    private fun stageClipboardFile(src: File): File? {
        if (!src.isFile) return null
        return try {
            val dir = File(cacheDir, "shared").apply { mkdirs() }
            dir.listFiles()?.forEach { f ->
                if (f.isFile && f.name.startsWith("clipboard-")) f.delete()
            }
            val ext = sanitizeExtension(src.extension).ifEmpty { "png" }
            val dst = File(dir, "clipboard-${UUID.randomUUID()}.$ext")
            src.copyTo(dst, overwrite = true)
            dst
        } catch (_: Throwable) {
            null
        }
    }

    private fun copyBounded(
        input: java.io.InputStream,
        output: java.io.OutputStream,
        maxBytes: Long,
    ): Boolean {
        val buf = ByteArray(65536)
        var total = 0L
        while (true) {
            val n = input.read(buf)
            if (n < 0) return true
            if (n == 0) continue
            total += n
            if (total > maxBytes) return false
            output.write(buf, 0, n)
        }
    }

    /**
     * Reads candidate URIs from [ClipboardManager] on the main thread without
     * doing any ContentProvider IPC. Checks [ClipboardManager.getPrimaryClipDescription]
     * first so Android 12+ does not show a paste toast on plain-text clipboards.
     */
    private fun readClipboardCandidateUris(): Pair<List<Uri>, Boolean> {
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
            ?: return emptyList<Uri>() to false
        val desc = runCatching { cm.primaryClipDescription }.getOrNull()
            ?: return emptyList<Uri>() to false
        var clipHasImageMime = false
        var maybeHasUri = false
        for (i in 0 until desc.mimeTypeCount) {
            val mt = desc.getMimeType(i)?.lowercase().orEmpty()
            if (mt.startsWith("image/")) {
                clipHasImageMime = true
                maybeHasUri = true
            } else if (
                mt == ClipDescription.MIMETYPE_TEXT_URILIST ||
                mt == "*/*" ||
                mt == "application/octet-stream"
            ) {
                maybeHasUri = true
            }
        }
        if (!maybeHasUri) return emptyList<Uri>() to false
        val clip = runCatching { cm.primaryClip }.getOrNull()
            ?: return emptyList<Uri>() to false
        val uris = buildList {
            for (i in 0 until clip.itemCount) {
                clip.getItemAt(i)?.uri?.let(::add)
            }
        }
        return uris to clipHasImageMime
    }

    private fun isClipboardImageUri(uri: Uri, clipHasImageMime: Boolean): Boolean {
        val mime = runCatching { contentResolver.getType(uri)?.lowercase().orEmpty() }.getOrDefault("")
        if (mime.startsWith("image/")) return true
        if (mime.isNotEmpty() && mime != "application/octet-stream") return false
        val (displayName, _) = queryMeta(uri)
        val ext = guessExtension(displayName, "")
        if (ext in CLIPBOARD_IMAGE_EXTS) return true
        return clipHasImageMime && ext.isEmpty()
    }

    private fun setClipboardImage(file: File): Boolean {
        return try {
            val uri = FileProvider.getUriForFile(this, "$packageName.fileprovider", file)
            val cm = getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return false
            cm.setPrimaryClip(ClipData.newUri(contentResolver, "Redacted image", uri))
            true
        } catch (_: Throwable) {
            false
        }
    }

    private fun saveImageToMediaStore(src: File): Boolean {
        if (!src.isFile) return false
        var insertedUri: Uri? = null
        return try {
            val ext = sanitizeExtension(src.extension).ifEmpty { "png" }
            val mime = when (ext) {
                "jpg", "jpeg" -> "image/jpeg"
                "webp" -> "image/webp"
                else -> "image/png"
            }
            val values = ContentValues().apply {
                put(MediaStore.Images.Media.DISPLAY_NAME, src.name)
                put(MediaStore.Images.Media.MIME_TYPE, mime)
                put(MediaStore.Images.Media.RELATIVE_PATH, "${Environment.DIRECTORY_PICTURES}/MosaicIt")
                put(MediaStore.Images.Media.IS_PENDING, 1)
            }
            val uri = contentResolver.insert(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, values)
                ?: return false
            insertedUri = uri
            contentResolver.openOutputStream(uri)?.use { output ->
                src.inputStream().use { input -> input.copyTo(output, 65536) }
            } ?: throw IllegalStateException("Could not open MediaStore stream")
            val done = ContentValues().apply {
                put(MediaStore.Images.Media.IS_PENDING, 0)
            }
            contentResolver.update(uri, done, null, null)
            true
        } catch (_: Throwable) {
            insertedUri?.let { uri -> runCatching { contentResolver.delete(uri, null, null) } }
            false
        }
    }

    private fun prepareLocalImage(src: File): String? {
        if (!src.isFile || src.length() > MAX_INCOMING_BYTES) return null
        val ext = sanitizeExtension(src.extension)
        if (ext in NATIVE_IMAGE_EXTS) return src.absolutePath
        val dir = File(File(cacheDir, "incoming"), launchId).apply { mkdirs() }
        var dst: File? = null
        return try {
            val (cameraMake, cameraModel, orientation) = runCatching {
                val exif = ExifInterface(src)
                val (make, model) = readCameraExif(exif)
                val orient = exif.getAttributeInt(
                    ExifInterface.TAG_ORIENTATION,
                    ExifInterface.ORIENTATION_NORMAL,
                )
                Triple(make, model, orient)
            }.getOrNull() ?: Triple(null, null, ExifInterface.ORIENTATION_NORMAL)
            val (bitmap, _) = decodeBitmapWithFallbacks(src, null, orientation)
            if (bitmap == null) return null
            val target = File(dir, uniqueFileName(sanitizeStem(src.nameWithoutExtension), "jpg"))
            dst = target
            writeUprightJpeg(bitmap, target, cameraMake, cameraModel) ?: return null
            target.absolutePath
        } catch (e: Throwable) {
            Log.w(TAG, "prepareLocalImage failed for $src", e)
            dst?.delete()
            null
        }
    }

    /** Copies the bundled `.tflite`, `.json` sidecar, and `bundled.stamp` from APK assets into [destDir] when missing or updated. */
    private fun extractBundledModel(destDir: File): String? {
        val assetFiles = assets.list("models")?.toSet().orEmpty()
        val modelName = assetFiles.firstOrNull { it.endsWith(".tflite") } ?: return null
        val sidecarName = "$modelName.json"
        if (sidecarName !in assetFiles) return null
        destDir.mkdirs()

        val dstModel = File(destDir, modelName)
        val dstSidecar = File(destDir, sidecarName)
        val dstStamp = File(destDir, "bundled.stamp")
        val bundledStampBytes = if ("bundled.stamp" in assetFiles) {
            assets.open("models/bundled.stamp").use { it.readBytes() }
        } else {
            assets.open("models/$sidecarName").use { it.readBytes() }
        }

        val upToDate = dstModel.isFile &&
            dstSidecar.isFile &&
            dstStamp.isFile &&
            dstStamp.readBytes().contentEquals(bundledStampBytes)
        if (!upToDate) {
            val bundledSidecarBytes = assets.open("models/$sidecarName").use { it.readBytes() }
            val tmpModel = File(destDir, "$modelName.tmp")
            val tmpSidecar = File(destDir, "$sidecarName.tmp")
            val tmpStamp = File(destDir, "bundled.stamp.tmp")
            try {
                // Remove stale models from earlier releases before extracting.
                destDir.listFiles()?.forEach { f ->
                    if (f.isFile && f.name != tmpModel.name && f.name != tmpSidecar.name && f.name != tmpStamp.name) {
                        f.delete()
                    }
                }
                assets.open("models/$modelName").use { input ->
                    tmpModel.outputStream().use { output -> input.copyTo(output, 65536) }
                }
                tmpSidecar.writeBytes(bundledSidecarBytes)
                tmpStamp.writeBytes(bundledStampBytes)

                moveAtomically(tmpModel, dstModel)
                moveAtomically(tmpSidecar, dstSidecar)
                // Write stamp last so an interrupted extraction is detected on next launch.
                moveAtomically(tmpStamp, dstStamp)
            } finally {
                tmpModel.delete()
                tmpSidecar.delete()
                tmpStamp.delete()
            }
        }
        return dstModel.absolutePath
    }

    private fun moveAtomically(src: File, dst: File) {
        if (!src.renameTo(dst)) {
            src.copyTo(dst, overwrite = true)
            src.delete()
        }
    }

    override fun onDestroy() {
        pendingPickResult?.success(emptyList<String>())
        pendingPickResult = null
        ioExecutor.shutdown()
        super.onDestroy()
    }

    // Disabling the alias a visible task was started from closes that task on
    // many launchers, so the switch waits until the app is in the background.
    override fun onStop() {
        pendingIcon?.let { name ->
            // Enable first: the launcher must never see no entry.
            for (icon in launcherIcons().keys.sortedByDescending { it == name }) {
                packageManager.setComponentEnabledSetting(
                    ComponentName(this, ICON_PREFIX + icon),
                    if (icon == name) PackageManager.COMPONENT_ENABLED_STATE_ENABLED
                    else PackageManager.COMPONENT_ENABLED_STATE_DISABLED,
                    PackageManager.DONT_KILL_APP,
                )
            }
            pendingIcon = null
        }
        super.onStop()
    }

    /** The manifest's launcher aliases by icon name, and whether each is enabled. */
    private fun launcherIcons(): Map<String, Boolean> {
        val flags = PackageManager.GET_ACTIVITIES or PackageManager.MATCH_DISABLED_COMPONENTS
        return packageManager.getPackageInfo(packageName, flags).activities.orEmpty()
            .filter { it.name.startsWith(ICON_PREFIX) }
            .associate { info ->
                val state = packageManager.getComponentEnabledSetting(ComponentName(this, info.name))
                info.name.removePrefix(ICON_PREFIX) to when (state) {
                    PackageManager.COMPONENT_ENABLED_STATE_DEFAULT -> info.enabled
                    else -> state == PackageManager.COMPONENT_ENABLED_STATE_ENABLED
                }
            }
    }

    private companion object {
        const val TAG = "MosaicIt"
        const val REQ_PICK_MEDIA = 4107
        const val MAX_INCOMING_BYTES = 256L * 1024 * 1024
        const val MAX_SW_HEIF_BYTES = 64L * 1024 * 1024
        val ICON_PREFIX = MainActivity::class.java.name.substringBeforeLast('.') + ".icon."
        val NATIVE_IMAGE_MIMES = setOf("image/png", "image/jpeg", "image/jpg", "image/webp")
        val NATIVE_IMAGE_EXTS = setOf("png", "jpg", "jpeg", "webp")
        val CLIPBOARD_IMAGE_EXTS = setOf(
            "png", "jpg", "jpeg", "webp", "heic", "heif", "bmp", "tif", "tiff", "gif",
        )
        val VIDEO_EXTS = setOf(
            "mp4", "mov", "m4v", "mkv", "webm", "avi",
            "3gp", "3g2", "mpg", "mpeg", "ts",
        )
    }
}
