package dev.nuvirahub.app

import android.content.Intent
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.runner.lifecycle.ActivityLifecycleMonitorRegistry
import androidx.test.runner.lifecycle.Stage
import androidx.test.uiautomator.By
import androidx.test.uiautomator.UiDevice
import androidx.test.uiautomator.UiObject2
import androidx.test.uiautomator.Until
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Before
import org.junit.FixMethodOrder
import org.junit.Test
import org.junit.runner.RunWith
import org.junit.runners.MethodSorters

/**
 * A session kept while another app is in front (SessionService), against a real computer, on an
 * emulator (some tests change device settings: rotation, airplane mode, "don't keep activities").
 * Run by tools/mobile-background-tests.sh, which checks the computer's side (the agent's log).
 *
 * Arguments (am instrument -e): target, password, server; long=true for the 6-minute test.
 */
@RunWith(AndroidJUnit4::class)
@FixMethodOrder(MethodSorters.NAME_ASCENDING)
class BackgroundSessionTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val args = InstrumentationRegistry.getArguments()
    private val context = instrumentation.targetContext
    private val device = UiDevice.getInstance(instrumentation)
    private lateinit var activity: SessionActivity
    private lateinit var session: ViewerSession

    private fun arg(name: String) = args.getString(name).orEmpty()

    @Before
    fun connect() {
        val target = arg("target")
        assumeTrue("no target given", target.isNotEmpty())
        shell("pm grant ${context.packageName} android.permission.POST_NOTIFICATIONS")
        Nuvira.prefs.edit()
            .putString("server", arg("server"))
            .putBoolean("gestures_hidden", true)
            .putBoolean("notificationsAsked", true)
            .putBoolean("session_sound", false)
            .putString("session_quality", "balanced")
            .commit()
        L10n.refresh(context)
        context.startActivity(
            Intent(context, SessionActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                .putExtra("target", target).putExtra("password", arg("password")).putExtra("remember", false),
        )
        activity = waitFor(20_000, "session page") { resumed() }
        session = onMain { activity.session }
        waitFor(60_000, "connected") {
            val phase = onMain { session.phase }
            if (phase is Phase.Ended) throw AssertionError("session ended: ${phase.reason}")
            (phase == Phase.Connected).takeIf { it }
        }
        waitFor(20_000, "first picture") { (session.decoder.shown > 0).takeIf { it } }
        Thread.sleep(1500)
    }

    @After
    fun disconnect() {
        if (!::session.isInitialized) return
        shell("settings put system font_scale 1.0")
        shell("cmd connectivity airplane-mode disable")
        device.unfreezeRotation()
        onMain { session.stop() }
        Thread.sleep(2000)
        device.pressHome()
    }

    /** Home for 10 s and back from the launcher: the same session, the picture moves again. */
    @Test
    fun b01_homeAndBack() {
        device.pressHome()
        Thread.sleep(3000)
        assertNotNull("the notification", notification())
        device.pressHome()
        Thread.sleep(7000)
        assertEquals(Phase.Connected, onMain { session.phase })
        val before = session.decoder.shown
        val launch = context.packageManager.getLaunchIntentForPackage(context.packageName)!!
        context.startActivity(launch.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        // The app's icon: its main page comes to the front and shows the session again.
        val back = waitFor(10_000, "the session page in front") { resumed() }
        assertSame(session, onMain { back.session })
        waitFor(10_000, "new pictures") { (session.decoder.shown > before + 3).takeIf { it } }
        assertEquals(Phase.Connected, onMain { session.phase })
        waitFor(5_000, "no notification in front") { (notification() == null).takeIf { it } }
        log("home and back: ${session.decoder.shown - before} pictures since")
    }

    /** Back by tapping the notification. */
    @Test
    fun b02_backFromNotification() {
        device.pressHome()
        Thread.sleep(4000)
        val n = notification()
        assertNotNull("the notification", n)
        n!!.click()
        device.waitForIdle()
        val back = waitFor(10_000, "the session page in front") { resumed() }
        assertSame(session, onMain { back.session })
        val before = session.decoder.shown
        waitFor(10_000, "new pictures") { (session.decoder.shown > before + 3).takeIf { it } }
    }

    /** End in the notification: the session ends, the computer is told, the notification goes. */
    @Test
    fun b03_endFromNotification() {
        device.pressHome()
        Thread.sleep(3000)
        val end = notificationAction()
        assertNotNull("End in the notification", end)
        end!!.click()
        waitFor(10_000, "ended") { (onMain { session.phase } is Phase.Ended).takeIf { it } }
        assertEquals("", (onMain { session.phase } as Phase.Ended).reason)
        waitFor(10_000, "page closed") { onMain { activity.isFinishing || activity.isDestroyed }.takeIf { it } }
        device.pressBack()
        device.pressHome()
        waitFor(10_000, "notification gone") { (notification() == null).takeIf { it } }
        assertNull(onMain { SessionHolder.session })
        log("ended from the notification")
    }

    /** Turned while away: back in the other orientation, the same session. */
    @Test
    fun b04_rotateWhileAway() {
        device.pressHome()
        Thread.sleep(2000)
        device.setOrientationLandscape()
        Thread.sleep(5000)
        assertEquals(Phase.Connected, onMain { session.phase })
        context.startActivity(context.packageManager.getLaunchIntentForPackage(context.packageName)!!.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        val back = waitFor(10_000, "the session page in front") { resumed() }
        assertSame(session, onMain { back.session })
        val before = session.decoder.shown
        waitFor(10_000, "new pictures") { (session.decoder.shown > before + 3).takeIf { it } }
        device.setOrientationPortrait()
        Thread.sleep(3000)
        assertEquals(Phase.Connected, onMain { session.phase })
    }

    /**
     * The page made again by the system while away (a setting it does not handle changed:
     * the font size): the new page takes the running session back, no new session.
     */
    @Test
    fun b05_pageRecreated() {
        device.pressHome()
        Thread.sleep(2000)
        shell("settings put system font_scale 1.3")
        Thread.sleep(3000)
        assertEquals(Phase.Connected, onMain { session.phase })
        val n = notification()
        assertNotNull("the notification", n)
        n!!.click()
        val back = waitFor(15_000, "a new session page in front") { resumed()?.takeIf { it !== activity } }
        assertSame(session, onMain { back.session })
        val before = session.decoder.shown
        waitFor(10_000, "new pictures") { (session.decoder.shown > before + 3).takeIf { it } }
        assertTrue("the first page was destroyed", onMain { activity.isDestroyed })
        activity = back
    }

    /** The network cut while away (as ColorOS does), 30 s: back again, the session reopened with the token. */
    @Test
    fun b06_networkLostWhileAway() {
        device.pressHome()
        Thread.sleep(2000)
        shell("cmd connectivity airplane-mode enable")
        waitFor(40_000, "the loss seen") { (onMain { session.phase } == Phase.Reconnecting).takeIf { it } }
        log("network cut: reconnecting")
        Thread.sleep(25_000)
        shell("cmd connectivity airplane-mode disable")
        waitFor(60_000, "reopened while away") { (onMain { session.phase } == Phase.Connected).takeIf { it } }
        log("reopened while away")
        context.startActivity(context.packageManager.getLaunchIntentForPackage(context.packageName)!!.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        val back = waitFor(10_000, "the session page in front") { resumed() }
        assertSame(session, onMain { back.session })
        val before = session.decoder.shown
        waitFor(15_000, "new pictures") { (session.decoder.shown > before + 3).takeIf { it } }
    }

    /** More than 5 minutes away: ended by itself, the computer told, the notification gone, the reason on return. */
    @Test
    fun b07_longAway() {
        assumeTrue("long=true not given", arg("long") == "true")
        device.pressHome()
        Thread.sleep(SessionService.BACKGROUND_LIMIT_MS - 30_000)
        assertEquals(Phase.Connected, onMain { session.phase })
        waitFor(60_000, "ended after 5 minutes") { (onMain { session.phase } as? Phase.Ended)?.takeIf { true } }
        assertEquals("@mobile.background_ended", (onMain { session.phase } as Phase.Ended).reason)
        waitFor(10_000, "notification gone") { (notification() == null).takeIf { it } }
        device.pressHome()
        waitFor(10_000, "page closed") { onMain { activity.isFinishing || activity.isDestroyed }.takeIf { it } }
        assertEquals(L10n.t("mobile.background_ended"), SessionOutcome.message)
        log("ended after ${SessionService.BACKGROUND_LIMIT_MS / 1000} s away")
    }

    /**
     * The system's file picker over the page (as "Send files" opens it, with `picking`): the
     * session goes on as before, without the background service (this computer offers no files
     * menu: the picker is opened the same way here).
     */
    @Test
    fun b08_filePicker() {
        onMain {
            activity.picking = true
            activity.startActivity(
                Intent(Intent.ACTION_OPEN_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE).setType("*/*"),
            )
        }
        waitFor(15_000, "the file picker") { device.currentPackageName.takeIf { "documentsui" in it } }
        Thread.sleep(2000)
        assertEquals(Phase.Connected, onMain { session.phase })
        assertEquals(false, onMain { SessionHolder.background })
        device.pressBack()
        val back = waitFor(10_000, "back in the session") { resumed() }
        onMain { back.picking = false }
        assertSame(session, onMain { back.session })
        assertEquals(Phase.Connected, onMain { session.phase })
        val before = session.decoder.shown
        waitFor(10_000, "new pictures") { (session.decoder.shown > before + 3).takeIf { it } }
    }

    /**
     * An ATTENDED session (temporary password, confirmed at the computer) whose network is cut
     * while away for `cut` seconds (default 150: past the agent's 2 minutes without a new
     * question): the reopen is refused with `@agent.reconnect_expired`, the session ends while
     * away, and the page says why on return (no frozen picture). With a short cut (< 2 minutes)
     * pass `expect=connected`: reopened without a new question.
     */
    @Test
    fun b09_attendedNetworkLostAway() {
        val cut = arg("cut").toLongOrNull() ?: 150L
        val expectConnected = arg("expect") == "connected"
        device.pressHome()
        Thread.sleep(2000)
        shell("cmd connectivity airplane-mode enable")
        waitFor(40_000, "the loss seen") { (onMain { session.phase } == Phase.Reconnecting).takeIf { it } }
        log("attended: network cut for $cut s")
        Thread.sleep(cut * 1000)
        shell("cmd connectivity airplane-mode disable")
        if (expectConnected) {
            waitFor(60_000, "reopened while away") { (onMain { session.phase } == Phase.Connected).takeIf { it } }
        } else {
            waitFor(90_000, "ended while away") { (onMain { session.phase } as? Phase.Ended)?.takeIf { true } }
            log("attended: ended while away: ${(onMain { session.phase } as Phase.Ended).reason}")
            waitFor(10_000, "notification gone") { (notification() == null).takeIf { it } }
        }
        context.startActivity(context.packageManager.getLaunchIntentForPackage(context.packageName)!!.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        if (expectConnected) {
            val back = waitFor(10_000, "the session page in front") { resumed() }
            assertSame(session, onMain { back.session })
            val before = session.decoder.shown
            waitFor(15_000, "new pictures") { (session.decoder.shown > before + 3).takeIf { it } }
        } else {
            assertEquals("@agent.reconnect_expired", (onMain { session.phase } as Phase.Ended).reason)
            val text = L10n.t("agent.reconnect_expired")
            assertNotNull("the reason on screen: $text", device.wait(Until.findObject(By.textContains(text.drop(5).take(25))), 10_000))
        }
        Thread.sleep(1000)
        device.takeScreenshot(java.io.File(context.getExternalFilesDir(null), "b09-return.png"))
    }

    /**
     * The session ended in the middle of a large download (`file`: its path on the computer, some
     * hundred MB): the app stays up and the half file is gone from its folder.
     */
    @Test
    fun b10_endDuringDownload() {
        val file = arg("file")
        assumeTrue("no file given", file.isNotEmpty())
        repeat(5) { round ->
            if (round > 0) connect()
            val to = java.io.File(context.cacheDir, "session/b10-$round").apply { parentFile!!.mkdirs() }
            onMain { session.download(RemoteEntry("big.bin", file, false, 0), to.path) }
            waitFor(20_000, "the download going") { (to.length() > 1_000_000).takeIf { it } }
            onMain { session.stop() }
            waitFor(10_000, "the half file removed") { (!to.exists()).takeIf { it } }
            Thread.sleep(1000)
            assertEquals("half file written again", false, to.exists())
        }
    }

    /**
     * A text of 2 MB copied on the computer while this test waits (30 s): refused with a notice,
     * the app stays up and the session goes on; the phone's own clipboard is not touched.
     */
    @Test
    fun b11_hugeClipboard() {
        assumeTrue("no huge text given", arg("huge") == "true")
        log("copy the huge text now")
        val notice = L10n.t("mobile.clipboard_too_large")
        waitFor(30_000, "the notice") { (onMain { session.notice } == notice).takeIf { it } }
        val before = session.decoder.shown
        waitFor(10_000, "new pictures") { (session.decoder.shown > before + 3).takeIf { it } }
        assertEquals(Phase.Connected, onMain { session.phase })
    }

    // ---- helpers

    private fun titlePrefix(): String {
        val text = L10n.t("mobile.session_background", "agent" to "\u0000")
        return text.substringBefore('\u0000')
    }

    /** The session's notification in the shade (closed again after). */
    private fun notification(): UiObject2? {
        device.openNotification()
        val found = device.wait(Until.findObject(By.textStartsWith(titlePrefix())), 4_000)
        if (found == null) device.pressBack()
        return found
    }

    private fun notificationAction(): UiObject2? {
        device.openNotification()
        val title = device.wait(Until.findObject(By.textStartsWith(titlePrefix())), 4_000) ?: return null
        val label = L10n.t("mobile.end_session")
        device.wait(Until.findObject(By.text(label)), 1_500)?.let { return it }
        device.wait(Until.findObject(By.text(label.uppercase())), 500)?.let { return it }
        // Folded (a silent notification): its own expand button shows the actions.
        var row: UiObject2? = title
        for (level in 0 until 6) {
            val button = row?.findObject(By.res("android:id/expand_button"))
            if (button != null) {
                button.click()
                break
            }
            row = row?.parent
        }
        return device.wait(Until.findObject(By.text(label)), 3_000)
            ?: device.wait(Until.findObject(By.text(label.uppercase())), 1_000)
            ?: run {
                device.dumpWindowHierarchy(java.io.File(context.cacheDir, "shade.xml"))
                null
            }
    }

    private fun shell(command: String): String {
        val out = instrumentation.uiAutomation.executeShellCommand(command)
        val text = android.os.ParcelFileDescriptor.AutoCloseInputStream(out).use { it.readBytes().toString(Charsets.UTF_8) }
        Thread.sleep(300)
        return text
    }

    private fun resumed(): SessionActivity? {
        var found: SessionActivity? = null
        instrumentation.runOnMainSync {
            found = ActivityLifecycleMonitorRegistry.getInstance().getActivitiesInStage(Stage.RESUMED)
                .filterIsInstance<SessionActivity>().firstOrNull()
        }
        return found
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
}
