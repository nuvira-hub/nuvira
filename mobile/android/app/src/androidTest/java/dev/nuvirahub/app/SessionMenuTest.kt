package dev.nuvirahub.app

import android.content.ClipboardManager
import android.content.ContentUris
import android.content.Intent
import android.graphics.BitmapFactory
import android.net.Uri
import android.os.Build
import android.provider.MediaStore
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.runner.lifecycle.ActivityLifecycleMonitorRegistry
import androidx.test.runner.lifecycle.Stage
import androidx.test.uiautomator.By
import androidx.test.uiautomator.BySelector
import androidx.test.uiautomator.Direction
import androidx.test.uiautomator.UiDevice
import androidx.test.uiautomator.UiObject2
import androidx.test.uiautomator.Until
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Before
import org.junit.FixMethodOrder
import org.junit.Test
import org.junit.runner.RunWith
import org.junit.runners.MethodSorters
import java.io.File
import java.security.MessageDigest

/**
 * The session menu against a real computer, on an emulator or a phone (a test build next to
 * the installed app: -PnuviraIdSuffix=.test). Each test opens its own session. What only the
 * computer can tell (the text pasted there, the file that arrived, the agent's log) is checked
 * by tools/mobile-session-tests.sh, which runs these tests one at a time.
 *
 * Arguments (am instrument -e): target, password, server; then per test: pcClip, clipText,
 * dlFolder, dlName, dlMd5, upName, upSize, rotate=true (turns the emulator: never on a phone
 * someone uses), restart=true.
 */
@RunWith(AndroidJUnit4::class)
@FixMethodOrder(MethodSorters.NAME_ASCENDING)
class SessionMenuTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val args = InstrumentationRegistry.getArguments()
    private val context = instrumentation.targetContext
    private val device = UiDevice.getInstance(instrumentation)
    private lateinit var activity: SessionActivity
    private val session get() = activity.session
    private val started = System.currentTimeMillis()

    private fun arg(name: String) = args.getString(name).orEmpty()

    @Before
    fun connect() {
        val target = arg("target")
        assumeTrue("no target given", target.isNotEmpty())
        // The test build's own settings (not the installed app's).
        Nuvira.prefs.edit()
            .putString("server", arg("server"))
            .putBoolean("gestures_hidden", true)
            .putBoolean("session_sound", true)
            .putString("session_quality", "balanced")
            .commit()
        L10n.refresh(context)
        context.startActivity(
            Intent(context, SessionActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                .putExtra("target", target).putExtra("password", arg("password")).putExtra("remember", false),
        )
        activity = waitFor(20_000, "session page") { resumed() }
        waitFor(60_000, "connected") {
            val phase = onMain { session.phase }
            if (phase is Phase.Ended) throw AssertionError("session ended: ${phase.reason}")
            (phase == Phase.Connected).takeIf { it }
        }
        // The first picture and the offers.
        waitFor(20_000, "first picture") { onMain { session.width > 16 }.takeIf { it } }
        Thread.sleep(1500)
    }

    @After
    fun disconnect() {
        if (!::activity.isInitialized) return
        onMain { session.stop() }
        waitFor(15_000, "session closed") { (activity.isFinishing || activity.isDestroyed).takeIf { it } }
        Thread.sleep(1000)
    }

    /** The menu has what the computer offers, and the gestures and chat of before. */
    @Test
    fun t01_menu() {
        val offers = onMain { session.offers }
        val expected = mutableListOf("mobile.view_fit", "mobile.view_actual", "mobile.clipboard_send", "mobile.screenshot", "mobile.picture")
        if (offers.files) expected += listOf("mobile.send_files", "mobile.get_files")
        if (offers.audio) expected += "mobile.sound"
        if (offers.restart) expected += "mobile.restart"
        if (offers.privacy) expected += "mobile.privacy"
        expected += listOf("mobile.chat", "mobile.gestures_title", "mobile.stats")
        openMenu()
        for (key in expected) assertNotNull("menu item $key", find(By.text(L10n.t(key))))
        if (!offers.privacy) assertTrue(device.findObjects(By.text(L10n.t("mobile.privacy"))).isEmpty())
        device.pressBack()
        log("menu: ${expected.size} items, offers $offers")
    }

    /** Text copied on the computer is on the phone's clipboard, and in the text dialog. */
    @Test
    fun t02_clipboardFromPc() {
        val text = arg("pcClip")
        assumeTrue("no pcClip", text.isNotEmpty())
        waitFor(60_000, "the computer's clipboard on the phone") { (phoneClipboard()?.trimEnd() == text).takeIf { it } }
        menuItem("mobile.clipboard_send")
        val field = waitFor(5_000, "text field") { device.findObject(By.clazz("android.widget.EditText")) }
        // The dialog starts with the phone's clipboard (the script copies it with and without a space at the end).
        assertEquals(text, field.text.trimEnd())
        device.findObject(By.text(L10n.t("mobile.cancel"))).click()
        assertKeyboardClosed()
    }

    /** Text sent and pasted on the computer (the script reads the computer's clipboard and window). */
    @Test
    fun t03_clipboardPaste() = sendText(arg("clipText"), "mobile.paste_on_pc")

    /** Text only copied on the computer. */
    @Test
    fun t04_clipboardCopyOnly() = sendText(arg("copyText"), "mobile.copy_on_pc")

    /** A picture of the computer's screen in Pictures/NuviraHub, as large as the computer's screen. */
    @Test
    fun t05_screenshot() {
        assumeTrue("MediaStore folders from Android 10", Build.VERSION.SDK_INT >= 29)
        val (w, h) = onMain { session.width to session.height }
        menuItem("mobile.screenshot")
        val uri = waitFor(10_000, "the screenshot") { newMedia(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, "Pictures/NuviraHub/", null) }
        val options = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        context.contentResolver.openInputStream(uri)!!.use { BitmapFactory.decodeStream(it, null, options) }
        log("screenshot ${options.outWidth}x${options.outHeight} (screen ${w}x$h)")
        assertEquals(w, options.outWidth)
        assertEquals(h, options.outHeight)
        assertNotNull(find(By.textStartsWith(prefix("mobile.screenshot_saved"))))
        context.contentResolver.delete(uri, null, null)
    }

    /** The three qualities (the script reads the agent's log). */
    @Test
    fun t06_quality() {
        for ((key, title) in listOf("sharp" to "tb.quality_sharp", "fast" to "tb.quality_fast", "balanced" to "tb.quality_balanced")) {
            pictureItem(title)
            waitFor(3_000, "quality $key") { onMain { session.quality == key }.takeIf { it } }
            log("quality $key")
            Thread.sleep(2500)
        }
    }

    /** The computer's resolution fitted to this phone, again when it turns (emulator), then its own. */
    @Test
    fun t07_resolution() {
        assumeTrue("resolution not offered", onMain { session.offers.resolution })
        val rotate = arg("rotate") == "true"
        val before = onMain { session.width to session.height }
        if (rotate) {
            device.setOrientationLandscape()
            Thread.sleep(4000)
        }
        pictureItem("mobile.resolution_phone")
        // Adapted, or the computer's own already the best for this screen (it says so; nothing changes).
        val answer = waitFor(15_000, "the computer's answer") { lastLog("resolution ") }
        log("resolution answer: $answer")
        if (rotate) {
            waitFor(15_000, "adapted, landscape") { onMain { session.adapted && session.width > session.height }.takeIf { it } }
            Thread.sleep(2000)
            log("adapted, landscape: ${onMain { session.width to session.height }}")
            // Turned: adapted again to the new shape.
            device.setOrientationPortrait()
            waitFor(15_000, "adapted again in portrait") { lastLog("resolution ")?.takeIf { it != answer } }
            Thread.sleep(3000)
            log("portrait: ${lastLog("resolution ")}")
            device.unfreezeRotation()
        }
        if (!onMain { session.adapted }) return
        pictureItem("mobile.resolution_pc")
        waitFor(15_000, "its own resolution") { onMain { !session.adapted && (session.width to session.height) == before }.takeIf { it } }
    }

    /** Original size (1:1) and back to the whole screen. */
    @Test
    fun t08_oneToOne() {
        val view = onMain { screenView() }
        menuItem("mobile.view_actual")
        waitFor(3_000, "1:1") { onMain { view.oneToOne }.takeIf { it } }
        // A drag moves the picture, it stays 1:1.
        device.swipe(device.displayWidth / 3, device.displayHeight / 2, device.displayWidth * 2 / 3, device.displayHeight / 2, 30)
        Thread.sleep(800)
        assertTrue(onMain { view.oneToOne })
        menuItem("mobile.view_fit")
        waitFor(3_000, "fit") { onMain { !view.oneToOne }.takeIf { it } }
    }

    /** A file of the computer in the phone's Downloads, the same bytes. */
    @Test
    fun t09_download() {
        val folder = arg("dlFolder")
        val name = arg("dlName")
        assumeTrue("no dlFolder/dlName", folder.isNotEmpty() && name.isNotEmpty())
        assumeTrue("MediaStore folders from Android 10", Build.VERSION.SDK_INT >= 29)
        menuItem("mobile.get_files")
        waitFor(10_000, "the places") { onMain { session.folder }?.takeIf { it.error.isEmpty() } }
        onMain { session.list(folder) }
        val row = waitFor(10_000, "$name in $folder") { device.findObject(By.textEndsWith(name)) }
        row.click()
        val uri = waitFor(60_000, "the download") { newMedia(MediaStore.Downloads.EXTERNAL_CONTENT_URI, "Download/", name) }
        // Seen in the sheet itself (it hid the notices at first).
        assertNotNull(find(By.textStartsWith(prefix("mobile.file_saved", "name" to name))))
        val md5 = context.contentResolver.openInputStream(uri)!!.use { md5(it.readBytes()) }
        log("download $name md5 $md5")
        assertEquals(arg("dlMd5"), md5)
        context.contentResolver.delete(uri, null, null)
        device.findObject(By.text(L10n.t("mobile.done"))).click()
    }

    /**
     * Files to the computer: the system's file picker keeps the session going; the file itself
     * goes through the same path as a picked one (the picker differs on each phone).
     */
    @Test
    fun t10_upload() {
        val name = arg("upName")
        assumeTrue("no upName", name.isNotEmpty())
        menuItem("mobile.send_files")
        waitFor(15_000, "the file picker") { device.currentPackageName.takeIf { "documentsui" in it } }
        Thread.sleep(1000)
        device.pressBack()
        waitFor(10_000, "back in the session") { resumed() }
        assertEquals(Phase.Connected, onMain { session.phase })

        val size = arg("upSize").toIntOrNull() ?: 2_500_000
        val file = File(context.cacheDir, name)
        file.writeBytes(pattern(size))
        val md5 = md5(file.readBytes())
        log("upload $name $size bytes md5 $md5")
        SessionFiles.send(context, session, listOf(Uri.fromFile(file)))
        waitFor(60_000, "arrived") { device.findObject(By.textStartsWith(prefix("viewer.file_arrived", "name" to name))) }
        file.delete()
    }

    /** The computer's sound (the script plays a tone there), then off and on again. */
    @Test
    fun t11_sound() {
        assumeTrue("sound not offered", onMain { session.offers.audio })
        Thread.sleep(11_000)
        val line = lastLog("sound of the computer: ") ?: ""
        log("sound: $line")
        val packets = Regex("(\\d+) packets").find(line)?.groupValues?.get(1)?.toInt() ?: 0
        val peak = Regex("peak (\\d+)").find(line)?.groupValues?.get(1)?.toInt() ?: 0
        assertTrue("packets: $line", packets > 100)
        assertTrue("peak: $line", peak > 1000)
        menuItem("mobile.sound")
        waitFor(3_000, "sound off") { onMain { !session.sound }.takeIf { it } }
        Thread.sleep(3000)
        menuItem("mobile.sound")
        waitFor(3_000, "sound on") { onMain { session.sound }.takeIf { it } }
    }

    /** Privacy mode on and off, where the computer offers it. */
    @Test
    fun t12_privacy() {
        assumeTrue("privacy mode not offered by this computer", onMain { session.offers.privacy && session.allowed.input })
        menuItem("mobile.privacy")
        waitFor(10_000, "privacy on") { onMain { session.privacy }.takeIf { it } }
        log("privacy on: ${onMain { session.notice }}")
        Thread.sleep(3000)
        menuItem("mobile.privacy")
        waitFor(10_000, "privacy off") { onMain { !session.privacy }.takeIf { it } }
    }

    /** Restart: the computer goes away and the session comes back by itself (restart=true only). */
    @Test
    fun t13_restart() {
        assumeTrue("restart=true not given", arg("restart") == "true")
        assumeTrue("restart not offered", onMain { session.offers.restart })
        menuItem("mobile.restart")
        waitFor(10_000, "confirmation") { device.findObject(By.text(L10n.t("mobile.restart_now"))) }.click()
        waitFor(90_000, "waiting for the computer") { onMain { session.phase == Phase.Restarting }.takeIf { it } }
        log("restart: waiting")
        waitFor(600_000, "back after the restart") { onMain { session.phase == Phase.Connected }.takeIf { it } }
        log("restart: connected again")
        waitFor(30_000, "first picture after the restart") { onMain { session.width > 16 }.takeIf { it } }
    }

    // ---- helpers

    private fun sendText(text: String, button: String) {
        assumeTrue("no text", text.isNotEmpty())
        menuItem("mobile.clipboard_send")
        val field = waitFor(5_000, "text field") { device.findObject(By.clazz("android.widget.EditText")) }
        field.text = text
        Thread.sleep(500)
        device.findObject(By.text(L10n.t(button))).click()
        assertKeyboardClosed()
        log("text sent ($button): $text")
        Thread.sleep(3000)
    }

    private fun assertKeyboardClosed() {
        Thread.sleep(1500)
        if (Build.VERSION.SDK_INT >= 30) {
            val open = onMain { activity.window.decorView.rootWindowInsets?.isVisible(WindowInsets.Type.ime()) == true }
            assertFalse("the keyboard stayed open", open)
        }
    }

    private fun openMenu() {
        waitFor(5_000, "menu button") { device.findObject(By.desc(L10n.t("mobile.more"))) }.click()
        Thread.sleep(600)
    }

    private fun menuItem(key: String) {
        openMenu()
        val item = find(By.text(L10n.t(key)))
        assertNotNull("menu item $key", item)
        item!!.click()
        Thread.sleep(800)
    }

    private fun pictureItem(key: String) {
        menuItem("mobile.picture")
        val item = find(By.text(L10n.t(key)))
        assertNotNull("menu item $key", item)
        item!!.click()
        Thread.sleep(800)
    }

    /** On screen, scrolling the open menu if needed. */
    private fun find(selector: BySelector): UiObject2? {
        device.wait(Until.findObject(selector), 2_000)?.let { return it }
        val list = device.findObject(By.scrollable(true)) ?: return null
        return list.scrollUntil(Direction.DOWN, Until.findObject(selector)) ?: device.findObject(selector)
    }

    /** The fixed start of a text with values (before the first one). */
    private fun prefix(key: String, vararg values: Pair<String, String>): String {
        val text = L10n.t(key, *values)
        val cut = text.indexOf('{')
        return if (cut < 0) text else text.substring(0, cut)
    }

    private fun resumed(): SessionActivity? {
        var found: SessionActivity? = null
        instrumentation.runOnMainSync {
            found = ActivityLifecycleMonitorRegistry.getInstance().getActivitiesInStage(Stage.RESUMED)
                .filterIsInstance<SessionActivity>().firstOrNull()
        }
        return found
    }

    private fun screenView(): RemoteScreenView {
        fun walk(v: View): RemoteScreenView? {
            if (v is RemoteScreenView) return v
            if (v is ViewGroup) for (i in 0 until v.childCount) walk(v.getChildAt(i))?.let { return it }
            return null
        }
        return walk(activity.window.decorView)!!
    }

    private fun phoneClipboard(): String? = onMain {
        val clip = context.getSystemService(ClipboardManager::class.java).primaryClip
        clip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.text?.toString()
    }

    /** A file added since the test started under `folder` (MediaStore relative path). */
    private fun newMedia(collection: Uri, folder: String, name: String?): Uri? {
        val since = started / 1000 - 2
        var selection = "${MediaStore.MediaColumns.RELATIVE_PATH} LIKE ? AND ${MediaStore.MediaColumns.DATE_ADDED} >= ?"
        val values = mutableListOf("$folder%", "$since")
        if (name != null) {
            // "name (1).ext" when the folder has one already.
            selection += " AND ${MediaStore.MediaColumns.DISPLAY_NAME} LIKE ?"
            values += name.substringBeforeLast('.') + "%" + (if ('.' in name) "." + name.substringAfterLast('.') else "")
        }
        context.contentResolver.query(
            collection, arrayOf(MediaStore.MediaColumns._ID, MediaStore.MediaColumns.IS_PENDING), selection, values.toTypedArray(),
            "${MediaStore.MediaColumns.DATE_ADDED} DESC",
        )?.use {
            if (it.moveToFirst() && it.getInt(1) == 0) return ContentUris.withAppendedId(collection, it.getLong(0))
        }
        return null
    }

    private fun lastLog(marker: String): String? {
        val process = Runtime.getRuntime().exec(arrayOf("logcat", "-d", "-v", "epoch", "-s", "NuviraHub:I"))
        val lines = process.inputStream.bufferedReader().readLines()
        return lines.filter { marker in it }.lastOrNull { line ->
            val time = line.trim().substringBefore(' ').toDoubleOrNull() ?: return@lastOrNull false
            time * 1000 >= started
        }
    }

    private fun log(text: String) = android.util.Log.i("NuviraTest", text)

    private fun <T> onMain(block: () -> T): T {
        var result: Result<T>? = null
        instrumentation.runOnMainSync { result = runCatching(block) }
        return result!!.getOrThrow()
    }

    private fun <T : Any> waitFor(millis: Long, what: String, check: () -> T?): T {
        val end = System.currentTimeMillis() + millis
        while (true) {
            check()?.let { return it }
            if (System.currentTimeMillis() > end) throw AssertionError("not seen in ${millis / 1000} s: $what")
            Thread.sleep(250)
        }
    }

    companion object {
        /** The bytes of a test file: the script makes the same to compare. */
        fun pattern(size: Int) = ByteArray(size) { ((it * 31 + it / 251) % 256).toByte() }

        fun md5(bytes: ByteArray) = MessageDigest.getInstance("MD5").digest(bytes).joinToString("") { "%02x".format(it) }
    }
}
