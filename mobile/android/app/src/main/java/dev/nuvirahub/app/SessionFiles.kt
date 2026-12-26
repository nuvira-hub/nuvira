// Files of the session menu on the phone's side: the files picked to send are
// copied into the app's cache first (the core reads a path), the files received
// from the computer land in the cache and are then saved in the phone's Downloads,
// screenshots in Pictures/NuviraHub (Android 10 and later: through MediaStore,
// no permission; Android 8 and 9: the app's own folders, named in the message).

package dev.nuvirahub.app

import android.content.ContentValues
import android.content.Context
import android.graphics.Bitmap
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.os.Handler
import android.os.Looper
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.util.Log
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.concurrent.Executors
import kotlin.concurrent.thread

private const val TAG = "NuviraHub"

object SessionFiles {
    private fun dir(context: Context, name: String) = File(context.cacheDir, "session/$name").apply { mkdirs() }

    private var cache: File? = null

    /** The copies of earlier sessions, removed when a session starts. */
    fun clear(context: Context) {
        cache = File(context.cacheDir, "session")
        File(context.cacheDir, "session").deleteRecursively()
    }

    /** Where a file of the computer is received before it is saved. */
    fun downloadTarget(session: ViewerSession, name: String): String {
        val base = cache ?: File(System.getProperty("java.io.tmpdir") ?: "/tmp")
        val dir = File(base, "in/${System.nanoTime()}").apply { mkdirs() }
        return File(dir, safe(name)).path
    }

    /** The files picked: copied, then sent one by one to the computer's Downloads. */
    fun send(context: Context, session: ViewerSession, uris: List<Uri>) {
        if (uris.isEmpty()) return
        val main = Handler(Looper.getMainLooper())
        val resolver = context.contentResolver
        thread(name = "nuvira-pick") {
            for (uri in uris) {
                val name = name(context, uri)
                try {
                    val target = File(dir(context, "out/${System.nanoTime()}"), safe(name))
                    resolver.openInputStream(uri)!!.use { input -> target.outputStream().use { input.copyTo(it) } }
                    main.post { session.upload(target.path, name, target.length()) }
                } catch (e: Exception) {
                    Log.w(TAG, "file not read: $e")
                    main.post { session.notice = L10n.t("viewer.file_failed", "name" to name, "reason" to (e.message ?: "$e")) }
                }
            }
        }
    }

    /** One file at a time, off the main thread (a large one takes long to copy). */
    private val saver by lazy { Executors.newSingleThreadExecutor { Thread(it, "nuvira-save") } }

    /** A file received into the cache: saved in Downloads, then said to the person. */
    fun receive(context: Context, session: ViewerSession, file: File, name: String) = saver.execute {
        val message = saveDownload(context, file, name)
        Handler(Looper.getMainLooper()).post { session.notice = message }
    }

    /** A file received into the cache, saved in Downloads: the message for the person. */
    private fun saveDownload(context: Context, file: File, name: String): String = try {
        val where = save(context, file.inputStream(), safe(name), null, Environment.DIRECTORY_DOWNLOADS)
        file.delete()
        L10n.t("mobile.file_saved", "name" to name, "folder" to where)
    } catch (e: Exception) {
        Log.w(TAG, "download not saved: $e")
        L10n.t("viewer.file_failed", "name" to name, "reason" to (e.message ?: "$e"))
    }

    /** The picture of the computer's screen as PNG in Pictures/NuviraHub. */
    fun saveScreenshot(context: Context, bitmap: Bitmap, agent: String): String = try {
        val stamp = SimpleDateFormat("yyyy-MM-dd HH.mm.ss", Locale.ROOT).format(Date())
        val name = safe("${agent.ifEmpty { "NuviraHub" }} $stamp.png")
        val bytes = java.io.ByteArrayOutputStream().also { bitmap.compress(Bitmap.CompressFormat.PNG, 100, it) }.toByteArray()
        val where = save(context, bytes.inputStream(), name, "image/png", Environment.DIRECTORY_PICTURES + "/NuviraHub")
        Log.i(TAG, "screenshot ${bitmap.width}x${bitmap.height} saved: $where/$name")
        L10n.t("mobile.screenshot_saved", "folder" to where)
    } catch (e: Exception) {
        Log.w(TAG, "screenshot not saved: $e")
        L10n.t("mobile.screenshot_failed", "reason" to (e.message ?: "$e"))
    }

    /** Into the shared folder `folder` (Downloads, Pictures/...): the folder's name as shown. */
    private fun save(context: Context, input: java.io.InputStream, name: String, mime: String?, folder: String): String {
        input.use {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                val resolver = context.contentResolver
                val values = ContentValues().apply {
                    put(MediaStore.MediaColumns.DISPLAY_NAME, name)
                    if (mime != null) put(MediaStore.MediaColumns.MIME_TYPE, mime)
                    put(MediaStore.MediaColumns.RELATIVE_PATH, folder)
                    put(MediaStore.MediaColumns.IS_PENDING, 1)
                }
                val collection = if (mime?.startsWith("image/") == true) {
                    MediaStore.Images.Media.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY)
                } else {
                    MediaStore.Downloads.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY)
                }
                val uri = resolver.insert(collection, values) ?: error("no place in $folder")
                try {
                    resolver.openOutputStream(uri)!!.use { out -> it.copyTo(out) }
                    resolver.update(uri, ContentValues().apply { put(MediaStore.MediaColumns.IS_PENDING, 0) }, null, null)
                } catch (e: Exception) {
                    resolver.delete(uri, null, null)
                    throw e
                }
                return folder
            }
            // Android 8 and 9: the app's own folder (no storage permission asked).
            val dir = context.getExternalFilesDir(folder) ?: error("no storage")
            dir.mkdirs()
            File(dir, name).outputStream().use { out -> it.copyTo(out) }
            return dir.path
        }
    }

    private fun name(context: Context, uri: Uri): String =
        context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use {
            if (it.moveToFirst()) it.getString(0) else null
        } ?: uri.lastPathSegment?.substringAfterLast('/') ?: "file"

    /** A name of the computer as a file's name here: never a path out of its folder. */
    internal fun safe(name: String) =
        name.replace(Regex("[/\\\\:*?\"<>|\u0000]"), "_").takeUnless { it.isBlank() || it == "." || it == ".." } ?: "file"
}
