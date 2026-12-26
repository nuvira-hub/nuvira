// The touch gestures of the session screen (RemoteScreenView), with real MotionEvents
// and real timings, and the gestures panel. The mouse events are read from
// ViewerSession.inputProbe (no computer needed: the session is never started).
// On the emulator or a phone: ./gradlew connectedDebugAndroidTest
// (next to the store app: -PnuviraIdSuffix=.gesturetest).

package dev.nuvirahub.app

import android.os.SystemClock
import android.view.InputDevice
import android.view.MotionEvent
import androidx.activity.ComponentActivity
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.test.isDialog
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.viewinterop.AndroidView
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import java.util.concurrent.CopyOnWriteArrayList

@RunWith(AndroidJUnit4::class)
class GesturesTest {
    @get:Rule
    val compose = createAndroidComposeRule<ComponentActivity>()

    private val inst = InstrumentationRegistry.getInstrumentation()
    private val events = CopyOnWriteArrayList<String>()
    private lateinit var view: RemoteScreenView
    private lateinit var controls: ScreenControls
    private var showPanel by mutableStateOf(false)
    private var pointerBefore = false
    private var hiddenBefore = false

    @Before
    fun setUp() {
        pointerBefore = Nuvira.prefs.getBoolean("pointerMode", false)
        hiddenBefore = Nuvira.prefs.getBoolean(GESTURES_HIDDEN, false)
        Nuvira.prefs.edit().putBoolean("pointerMode", false).putBoolean(GESTURES_HIDDEN, false).commit()
        // A phone's screen stays on while the tests run (they need it unlocked).
        compose.activityRule.scenario.onActivity { it.window.addFlags(android.view.WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON) }
        val session = ViewerSession("test").also { it.inputProbe = { e -> events.add(e) } }
        controls = ScreenControls()
        compose.setContent {
            Box(Modifier.fillMaxSize()) {
                AndroidView(
                    factory = { RemoteScreenView(it, session, controls).also { v -> view = v } },
                    modifier = Modifier.fillMaxSize(),
                )
                if (showPanel) GesturesPanel(controls.pointerMode) { showPanel = false }
            }
        }
        compose.waitForIdle()
        // The picture's size, as the session page gives it (16:9 before the first frame).
        inst.runOnMainSync { view.update(0) }
        compose.waitForIdle()
    }

    @After
    fun tearDown() {
        Nuvira.prefs.edit().putBoolean("pointerMode", pointerBefore).putBoolean(GESTURES_HIDDEN, hiddenBefore).commit()
    }

    // touches, straight to the view (view coordinates), with real time between them

    private var downAt = 0L

    private fun send(action: Int, vararg at: Pair<Float, Float>) {
        val props = Array(at.size) { MotionEvent.PointerProperties().apply { id = it; toolType = MotionEvent.TOOL_TYPE_FINGER } }
        val coords = Array(at.size) {
            MotionEvent.PointerCoords().apply { x = at[it].first; y = at[it].second; pressure = 1f; size = 1f }
        }
        val e = MotionEvent.obtain(
            downAt, SystemClock.uptimeMillis(), action, at.size, props, coords, 0, 0, 1f, 1f, 0, 0,
            InputDevice.SOURCE_TOUCHSCREEN, 0,
        )
        inst.runOnMainSync { view.dispatchTouchEvent(e) }
        e.recycle()
    }

    private fun down(p: Pair<Float, Float>) {
        downAt = SystemClock.uptimeMillis()
        send(MotionEvent.ACTION_DOWN, p)
    }

    private fun up(p: Pair<Float, Float>) = send(MotionEvent.ACTION_UP, p)
    private fun second(action: Int, a: Pair<Float, Float>, b: Pair<Float, Float>) =
        send(action or (1 shl MotionEvent.ACTION_POINTER_INDEX_SHIFT), a, b)

    private fun slide(from: Pair<Float, Float>, to: Pair<Float, Float>) {
        for (i in 1..15) {
            Thread.sleep(20)
            send(MotionEvent.ACTION_MOVE, from.first + (to.first - from.first) * i / 15 to from.second + (to.second - from.second) * i / 15)
        }
    }

    private fun tap(p: Pair<Float, Float>) {
        down(p); Thread.sleep(60); up(p)
    }

    private fun hold(p: Pair<Float, Float>, ms: Long) {
        down(p); Thread.sleep(ms); up(p)
    }

    /** First finger at a; the second at b after `gap` ms, lifted after `lift` ms; then the first. */
    private fun twoFingers(a: Pair<Float, Float>, b: Pair<Float, Float>, gap: Long, lift: Long = 80) {
        down(a); Thread.sleep(gap)
        second(MotionEvent.ACTION_POINTER_DOWN, a, b); Thread.sleep(lift)
        second(MotionEvent.ACTION_POINTER_UP, a, b); Thread.sleep(30)
        up(a)
    }

    // what reached the "computer"

    private fun settle() {
        Thread.sleep(150)
        inst.waitForIdleSync()
    }

    private fun take(): List<String> {
        settle()
        return events.toList().also { events.clear() }
    }

    private fun buttons(e: List<String>) = e.filter { it.startsWith("button") }

    /** The pointer's place when the first button went down. */
    private fun placeAtButton(e: List<String>): String {
        val i = e.indexOfFirst { it.startsWith("button") }
        return e.subList(0, i).last { it.startsWith("move") }
    }

    private val leftClick = listOf("button 1 down", "button 1 up")
    private val rightClick = listOf("button 2 down", "button 2 up")

    // The picture is in the middle of the view (16:9 by default): points near the centre.
    private fun p(fx: Float, fy: Float): Pair<Float, Float> {
        val w = view.width.toFloat()
        val h = view.height.toFloat()
        val ph = minOf(h, w * 9 / 16)
        return w * fx to h / 2 + ph * (fy - 0.5f)
    }

    private val a get() = p(0.25f, 0.3f)
    private val b get() = p(0.75f, 0.7f)

    /** Where a tap at q puts the pointer (touch mode). */
    private fun placeOf(q: Pair<Float, Float>): String {
        tap(q)
        return placeAtButton(take())
    }

    @Test
    fun tapIsLeftClickAtTheFinger() {
        tap(a)
        val e = take()
        assertEquals(leftClick, buttons(e))
        assertEquals(placeOf(a), placeAtButton(e))
    }

    @Test
    fun holdAndLiftIsRightClickAtTheFinger() {
        val at = placeOf(a)
        hold(a, 800)
        val e = take()
        assertEquals(rightClick, buttons(e))
        assertEquals(at, placeAtButton(e))
    }

    @Test
    fun shortHoldIsStillAClick() {
        hold(a, 300)
        assertEquals(leftClick, buttons(take()))
    }

    @Test
    fun holdAndMoveDragsWithTheLeftButton() {
        val start = placeOf(a)
        val end = placeOf(b)
        down(a); Thread.sleep(800); slide(a, b); up(b)
        val e = take()
        assertEquals(leftClick, buttons(e))
        assertEquals(start, placeAtButton(e))
        val release = e.indexOf("button 1 up")
        assertEquals(end, e.subList(0, release).last { it.startsWith("move") })
    }

    @Test
    fun panWithoutHoldSendsNoButton() {
        down(a); slide(a, b); up(b)
        assertTrue(buttons(take()).isEmpty())
    }

    @Test
    fun twoFingerTapIsRightClickAtTheFirstFinger() {
        val first = placeOf(a)
        // The two fingers are at different places of the picture (not both clamped to an edge).
        assertNotEquals(first, placeOf(b))
        twoFingers(a, b, gap = 100)
        val e = take()
        assertEquals(rightClick, buttons(e))
        assertEquals(first, placeAtButton(e))
    }

    @Test
    fun secondFingerAfterTheHoldKeepsTheHoldRule() {
        val first = placeOf(a)
        twoFingers(a, b, gap = 600)
        val e = take()
        assertEquals(rightClick, buttons(e))
        assertEquals(first, placeAtButton(e))
    }

    @Test
    fun secondFingerTooLateIsIgnoredAndTheHoldStillCounts() {
        // After 0.4 s it is no two-finger tap; the first finger did not move, so lifting
        // after the 0.5 s hold is a right click at the first finger.
        val first = placeOf(a)
        twoFingers(a, b, gap = 450)
        val e = take()
        assertEquals(rightClick, buttons(e))
        assertEquals(first, placeAtButton(e))
    }

    @Test
    fun secondFingerHeldTooLongIsIgnoredAndTheHoldStillCounts() {
        // Held 0.4 s: too long for a tap, so the first finger's hold applies.
        val first = placeOf(a)
        twoFingers(a, b, gap = 100, lift = 400)
        val e = take()
        assertEquals(rightClick, buttons(e))
        assertEquals(first, placeAtButton(e))
    }

    @Test
    fun aPinchAfterTheHoldIsNoClick() {
        down(a); Thread.sleep(700)
        second(MotionEvent.ACTION_POINTER_DOWN, a, b)
        val far = b.first + 120f to b.second + 120f
        for (i in 1..10) {
            Thread.sleep(20)
            send(MotionEvent.ACTION_MOVE, a, b.first + (far.first - b.first) * i / 10 to b.second + (far.second - b.second) * i / 10)
        }
        second(MotionEvent.ACTION_POINTER_UP, a, far); Thread.sleep(30)
        up(a)
        assertTrue(buttons(take()).isEmpty())
    }

    @Test
    fun heldModifiersApplyToTheRightClick() {
        controls.held.add("ControlLeft")
        hold(a, 800)
        val e = take().filter { !it.startsWith("move") }
        assertEquals(listOf("key ControlLeft down", "button 2 down", "button 2 up", "key ControlLeft up"), e)
        assertTrue(controls.held.isEmpty())
    }

    @Test
    fun aModifierLetGoOnTheBarDuringADragIsReleased() {
        inst.runOnMainSync { controls.held.add("ShiftLeft") }
        down(a); Thread.sleep(800); slide(a, b)
        inst.runOnMainSync { view.toggle("ShiftLeft"); view.toggle("AltLeft") }
        up(b)
        val e = take().filter { !it.startsWith("move") }
        assertEquals(listOf("key ShiftLeft down", "button 1 down", "button 1 up", "key ShiftLeft up"), e)
        assertTrue(controls.held.isEmpty())
    }

    @Test
    fun pointerModeActsAtThePointer() {
        inst.runOnMainSync { controls.setPointer(true) }
        val pointer = "move 0.500 0.500"
        tap(b)
        var e = take()
        assertEquals(leftClick, buttons(e))
        assertEquals(pointer, placeAtButton(e))
        hold(b, 800)
        e = take()
        assertEquals(rightClick, buttons(e))
        assertEquals(pointer, placeAtButton(e))
        twoFingers(b, a, gap = 100)
        e = take()
        assertEquals(rightClick, buttons(e))
        assertEquals(pointer, placeAtButton(e))
        twoFingers(b, a, gap = 600)
        e = take()
        assertEquals(rightClick, buttons(e))
        assertEquals(pointer, placeAtButton(e))
        // Hold, then move: the button goes down at the pointer, which then moves with the finger.
        down(a); Thread.sleep(800); slide(a, b); up(b)
        e = take()
        assertEquals(leftClick, buttons(e))
        assertEquals(pointer, placeAtButton(e))
        assertFalse(e.toString(), e.subList(0, e.indexOf("button 1 up")).last { it.startsWith("move") } == pointer)
    }

    // the panel

    private fun text(key: String) = compose.onNodeWithText(L10n.t(key))

    @Test
    fun panelShowsTheLinesOfTheModeAndOkClosesItWithoutAClick() {
        showPanel = true
        compose.waitForIdle()
        text("mobile.gestures_title").assertExists()
        text("mobile.gesture_hold").assertExists()
        text("mobile.gesture_two_tap").assertExists()
        text("mobile.gesture_move_picture").assertExists()
        text("mobile.ok").performClick()
        compose.waitForIdle()
        assertFalse(showPanel)
        assertTrue(buttons(take()).isEmpty())
        assertFalse(Nuvira.prefs.getBoolean(GESTURES_HIDDEN, true))
    }

    @Test
    fun panelInPointerMode() {
        inst.runOnMainSync { controls.setPointer(true) }
        showPanel = true
        compose.waitForIdle()
        text("mobile.gesture_move_pointer").assertExists()
        text("mobile.gesture_click_pointer").assertExists()
    }

    @Test
    fun dontShowAgainIsSaved() {
        showPanel = true
        compose.waitForIdle()
        text("mobile.gestures_dont_show").performClick()
        text("mobile.ok").performClick()
        compose.waitForIdle()
        assertTrue(Nuvira.prefs.getBoolean(GESTURES_HIDDEN, false))
    }

    @Test
    fun aTapOutsideClosesThePanelAndReachesNothing() {
        showPanel = true
        compose.waitForIdle()
        compose.onNode(isDialog()).assertExists()
        events.clear()
        // Below the dialog, over the picture's view: a real touch through the system.
        val loc = IntArray(2)
        inst.runOnMainSync { view.getLocationOnScreen(loc) }
        val x = loc[0] + view.width / 2f
        val y = loc[1] + view.height * 0.95f
        val now = SystemClock.uptimeMillis()
        for ((action, t) in listOf(MotionEvent.ACTION_DOWN to now, MotionEvent.ACTION_UP to now + 60)) {
            val props = arrayOf(MotionEvent.PointerProperties().apply { id = 0; toolType = MotionEvent.TOOL_TYPE_FINGER })
            val coords = arrayOf(MotionEvent.PointerCoords().apply { this.x = x; this.y = y; pressure = 1f; size = 1f })
            val e = MotionEvent.obtain(now, t, action, 1, props, coords, 0, 0, 1f, 1f, 0, 0, InputDevice.SOURCE_TOUCHSCREEN, 0)
            inst.uiAutomation.injectInputEvent(e, true)
            e.recycle()
        }
        compose.waitForIdle()
        assertFalse("panel still open after a tap at $x,$y", showPanel)
        assertTrue(take().isEmpty())
    }
}
