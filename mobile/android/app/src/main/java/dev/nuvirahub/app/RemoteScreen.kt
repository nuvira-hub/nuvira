// The computer's screen on the phone: the picture (zoom with a pinch), touches
// turned into the mouse, the on-screen keyboard and a hardware keyboard.
//
// Touch mode: the finger is the pointer (tap = click where it is; one finger moves
// the zoomed picture; on a remote phone not zoomed in, one finger swipes there). Pointer mode (trackpad): one finger moves the pointer, a tap
// clicks where the pointer is; finer on a small screen.
// Both: touch and hold (0.5 s, felt) then lift without moving = right click;
// touch and hold then move = drag with the left button; two-finger tap = right
// click; two fingers together = the wheel; pinch = zoom. As in Splashtop,
// Microsoft Remote Desktop, Citrix, AnyDesk and TeamViewer (hold = right click) and
// RealVNC, Chrome Remote Desktop (two-finger tap), nuvira-pro docs/internal/63.
//
// Two-finger tap: the second finger touches down within 0.4 s of the first, before
// the first moved beyond the slop, and lifts within 0.3 s; it clicks where the FIRST
// finger is (touch mode), at the pointer (pointer mode). A second finger that is no
// tap (after 0.4 s, or held over 0.3 s) is ignored: the first finger's hold goes on
// (lift without moving = right click at the first finger), unless the two fingers
// pinch or scroll.

package dev.nuvirahub.app

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Matrix
import android.graphics.SurfaceTexture
import android.os.Build
import android.os.SystemClock
import android.os.VibrationEffect
import android.os.Vibrator
import android.os.VibratorManager
import android.text.InputType
import android.view.HapticFeedbackConstants
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.Surface
import android.view.TextureView
import android.view.ViewConfiguration
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import android.widget.FrameLayout
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.max
import kotlin.math.min

/** What the session page and the screen share. */
class ScreenControls {
    var keyboard by mutableStateOf(false)
    var pointerMode by mutableStateOf(Nuvira.prefs.getBoolean("pointerMode", false))
        private set
    /** Modifiers of the key bar held for the next key or click. */
    val held = mutableStateListOf<String>()

    fun setPointer(on: Boolean) {
        pointerMode = on
        Nuvira.prefs.edit().putBoolean("pointerMode", on).apply()
    }
}

@SuppressLint("ViewConstructor")
class RemoteScreenView(context: Context, private val session: ViewerSession, private val controls: ScreenControls) :
    FrameLayout(context), TextureView.SurfaceTextureListener {

    private val texture = TextureView(context)
    private val density = resources.displayMetrics.density
    private val slop = ViewConfiguration.get(context).scaledTouchSlop.toFloat()

    // The picture: fitted size at zoom 1, zoom, and its top left corner on the view.
    private var videoW = 0
    private var videoH = 0
    private var fitW = 1f
    private var fitH = 1f
    private var scale = 1f
    private var ox = 0f
    private var oy = 0f
    /** How much of the view the on-screen keyboard covers (the picture can go above it). */
    private var bottomInset = 0

    /** Pointer mode: where the pointer is (0 to 1 across the picture). */
    private var pointerX = 0.5f
    private var pointerY = 0.5f

    init {
        setBackgroundColor(android.graphics.Color.BLACK)
        texture.surfaceTextureListener = this
        addView(texture, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.MATCH_PARENT))
        isFocusable = true
        isFocusableInTouchMode = true
    }

    // surface

    override fun onSurfaceTextureAvailable(surface: SurfaceTexture, width: Int, height: Int) {
        session.decoder.setSurface(Surface(surface))
    }

    override fun onSurfaceTextureSizeChanged(surface: SurfaceTexture, width: Int, height: Int) {}

    override fun onSurfaceTextureDestroyed(surface: SurfaceTexture): Boolean {
        session.decoder.setSurface(null)
        return true
    }

    override fun onSurfaceTextureUpdated(surface: SurfaceTexture) {}

    // layout

    /** Changes from the page: the picture's size, the keyboard. */
    fun update(keyboardInset: Int) {
        if (session.width != videoW || session.height != videoH) {
            videoW = session.width
            videoH = session.height
            layoutPicture(force = true)
        }
        if (keyboardInset != bottomInset) {
            bottomInset = keyboardInset
            apply()
        }
        val imm = context.getSystemService(InputMethodManager::class.java)
        if (controls.keyboard != keyboardAsked) {
            keyboardAsked = controls.keyboard
            if (controls.keyboard) {
                requestFocus()
                imm.showSoftInput(this, 0)
            } else {
                imm.hideSoftInputFromWindow(windowToken, 0)
            }
        }
    }

    private var keyboardAsked = false

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        layoutPicture(force = true)
    }

    /** The picture fitted in the view at zoom 1, centred (another screen, the phone turned). */
    private fun layoutPicture(force: Boolean) {
        if (width == 0 || height == 0 || videoW == 0 || videoH == 0) return
        val fit = min(width.toFloat() / videoW, height.toFloat() / videoH)
        val w = videoW * fit
        val h = videoH * fit
        if (force || w != fitW || h != fitH) {
            fitW = w
            fitH = h
            scale = if (oneToOne) videoW / w else 1f
            ox = (width - w * scale) / 2
            oy = (height - h * scale) / 2
        }
        apply()
    }

    // view: fitted or original pixels (session menu)

    /** The picture in its original pixels (1:1), panned with a finger; a pinch leaves it. */
    var oneToOne = false
        private set
    /** Told when [oneToOne] changes (the menu's tick). */
    var onOneToOne: ((Boolean) -> Unit)? = null

    fun showOneToOne(on: Boolean) {
        if (videoW == 0 || fitW <= 0f) return
        // The point at the centre of the view stays there.
        val cx = normX(width / 2f)
        val cy = normY(height / 2f)
        oneToOne = on
        scale = if (on) videoW / fitW else 1f
        ox = width / 2f - cx * fitW * scale
        oy = height / 2f - cy * fitH * scale
        apply()
        onOneToOne?.invoke(on)
    }

    /** The picture as it is now, in the computer's pixels (null before the first frame). */
    fun snapshot(): android.graphics.Bitmap? =
        if (videoW == 0 || videoH == 0 || !texture.isAvailable) null else texture.getBitmap(videoW, videoH)

    /** Keeps the picture on the view (centred when smaller) and shows it so. */
    private fun apply() {
        if (width == 0 || height == 0) return
        val pw = fitW * scale
        val ph = fitH * scale
        val visibleH = (height - bottomInset).toFloat()
        if (oneToOne && kotlin.math.abs(scale - videoW / fitW) > 0.001f) {
            oneToOne = false
            onOneToOne?.invoke(false)
        }
        ox = if (pw <= width) (width - pw) / 2 else ox.coerceIn(width - pw, 0f)
        oy = if (ph <= visibleH) (visibleH - ph) / 2 else oy.coerceIn(visibleH - ph, 0f)
        // The texture fills the view: scaled down to the picture's place.
        val m = Matrix()
        m.setScale(pw / width, ph / height)
        m.postTranslate(ox, oy)
        texture.setTransform(m)
        texture.invalidate()
    }

    // pointer

    private fun normX(x: Float) = ((x - ox) / (fitW * scale)).coerceIn(0f, 1f)
    private fun normY(y: Float) = ((y - oy) / (fitH * scale)).coerceIn(0f, 1f)

    /** Where a gesture acts: the finger (touch mode) or the pointer (pointer mode). */
    private fun target(x: Float, y: Float): Pair<Float, Float> {
        if (!controls.pointerMode) {
            pointerX = normX(x)
            pointerY = normY(y)
        }
        return pointerX to pointerY
    }

    private fun withModifiers(action: () -> Unit) {
        val mods = controls.held.toList()
        mods.forEach { session.key(it, true) }
        action()
        mods.reversed().forEach { session.key(it, false) }
        controls.held.clear()
    }

    /** Pointer mode: how far the pointer goes for the finger's way across the picture. */
    private val pointerSpeed = 1.6f

    private enum class Mode { None, One, Pan, Held, Drag, Two, Pinch, Wheel, Done }

    private var mode = Mode.None
    private var downX = 0f
    private var downY = 0f
    private var lastX = 0f
    private var lastY = 0f
    private var downTime = 0L
    private var firstId = 0
    private var twoStart = 0L
    /** The second finger came soon enough for a two-finger tap. */
    private var twoTap = false
    private var dist0 = 0f
    private var cx0 = 0f
    private var cy0 = 0f
    private var lastCx = 0f
    private var lastCy = 0f
    private var scale0 = 1f
    private var ox0 = 0f
    private var oy0 = 0f
    private var wheelX = 0f
    private var wheelY = 0f
    private var dragFinger: Pair<Float, Float>? = null
    private var dragPointer = 0f to 0f
    /** The modifiers pressed for the drag: the bar may change [ScreenControls.held] meanwhile. */
    private var dragModifiers = emptyList<String>()

    /** The hold fired: right click if the finger lifts without moving, a drag if it moves. */
    private val longPress = Runnable {
        // Also with a second finger down that is not (or no longer) a two-finger tap: it
        // does not stop the first finger's hold (cancelled only by a pinch or the wheel).
        if (mode != Mode.One && mode != Mode.Two) return@Runnable
        mode = Mode.Held
        felt()
    }

    /**
     * The hold is felt, as on the iPhone (a heavy tap). performHapticFeedback(LONG_PRESS)
     * alone was not felt on the owner's realme (Android 16, touch vibration on,
     * 2026-12-22), nor the predefined heavy click: its motor has no effects, so that
     * became a ~40 ms pulse (seen in dumpsys vibrator_manager). The heavy click where the
     * The feel adapts to the phone's motor, best first: click primitive (high-end),
     * predefined heavy click, a short full-strength pulse where the strength can be set,
     * else a 150 ms pulse; the view's feedback with no vibrator service.
     */
    private fun felt() {
        val vibrator: Vibrator? = if (Build.VERSION.SDK_INT >= 31) {
            context.getSystemService(VibratorManager::class.java)?.defaultVibrator
        } else {
            @Suppress("DEPRECATION")
            context.getSystemService(Vibrator::class.java)
        }
        when {
            vibrator == null || !vibrator.hasVibrator() ->
                performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
            // High-end motors (Pixel, Galaxy S...): a strong, short click, as on the iPhone.
            Build.VERSION.SDK_INT >= 30 &&
                vibrator.areAllPrimitivesSupported(VibrationEffect.Composition.PRIMITIVE_CLICK) ->
                vibrator.vibrate(
                    VibrationEffect.startComposition()
                        .addPrimitive(VibrationEffect.Composition.PRIMITIVE_CLICK, 1f)
                        .compose(),
                )
            Build.VERSION.SDK_INT >= 30 &&
                vibrator.areAllEffectsSupported(VibrationEffect.EFFECT_HEAVY_CLICK) ==
                Vibrator.VIBRATION_EFFECT_SUPPORT_YES ->
                vibrator.vibrate(VibrationEffect.createPredefined(VibrationEffect.EFFECT_HEAVY_CLICK))
            // Mid-range: no effects, but the strength can be set: short at full strength.
            vibrator.hasAmplitudeControl() ->
                vibrator.vibrate(VibrationEffect.createOneShot(HOLD_STRONG_MS, 255))
            // A plain motor (the realme: no effects, no amplitude control): the heavy click
            // falls back to a ~40 ms pulse the owner did not feel; 150 ms chosen by the owner
            // (2026-12-22, after 120/250/500 ms played on the realme: 250 felt too long).
            else -> vibrator.vibrate(VibrationEffect.createOneShot(HOLD_BUZZ_MS, VibrationEffect.DEFAULT_AMPLITUDE))
        }
    }

    /**
     * One finger moving swipes on the remote screen, not the picture here: a remote
     * phone in touch mode, the picture not zoomed in (zoomed, one finger still moves it).
     */
    private fun swipes() = !controls.pointerMode && scale <= 1.01f &&
        session.remoteOS == "android" && session.allowed.input

    /** Touch and hold, then move: the left button goes down where the finger touched. */
    private fun startDrag() {
        mode = Mode.Drag
        val fx = normX(downX)
        val fy = normY(downY)
        if (controls.pointerMode) {
            dragFinger = fx to fy
            dragPointer = pointerX to pointerY
        } else {
            dragFinger = null
            pointerX = fx
            pointerY = fy
        }
        session.move(pointerX, pointerY)
        dragModifiers = controls.held.toList()
        dragModifiers.forEach { session.key(it, true) }
        session.button(1, true)
    }

    private companion object {
        /** Touch and hold: how long before it fires. */
        const val HOLD_MS = 500L

        /** The hold's buzz on a phone without predefined effects. */
        const val HOLD_BUZZ_MS = 150L

        /** The hold's buzz where the strength can be set (full strength). */
        const val HOLD_STRONG_MS = 60L

        /** Two-finger tap: the second finger within this of the first... */
        const val SECOND_FINGER_MS = 400L
        /** ...and lifted within this of touching down. */
        const val TWO_TAP_LIFT_MS = 300L
    }

    /** Two fingers down: where they are now, to tell a pinch from the wheel ([decideTwo]). */
    private fun twoBaseline(e: MotionEvent) {
        dist0 = spread(e)
        cx0 = (e.getX(0) + e.getX(1)) / 2
        cy0 = (e.getY(0) + e.getY(1)) / 2
        lastCx = cx0
        lastCy = cy0
    }

    private fun spread(e: MotionEvent) = hypot(e.getX(0) - e.getX(1), e.getY(0) - e.getY(1))

    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(e: MotionEvent): Boolean {
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                mode = Mode.One
                downX = e.x
                downY = e.y
                lastX = e.x
                lastY = e.y
                downTime = SystemClock.uptimeMillis()
                firstId = e.getPointerId(0)
                postDelayed(longPress, HOLD_MS)
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                if (e.pointerCount == 2 && (mode == Mode.One || mode == Mode.Pan)) {
                    // The hold keeps running (Mode.One): the second finger may be a tap, a
                    // pinch, the wheel, or nothing.
                    twoStart = SystemClock.uptimeMillis()
                    twoTap = mode == Mode.One && twoStart - downTime <= SECOND_FINGER_MS
                    mode = Mode.Two
                    twoBaseline(e)
                } else if (e.pointerCount == 2 && mode == Mode.Held) {
                    // After the hold: ignored, unless the two fingers then pinch or scroll.
                    twoBaseline(e)
                } else if (mode == Mode.Two || mode == Mode.Pinch || mode == Mode.Wheel) {
                    removeCallbacks(longPress)
                    mode = Mode.Done
                }
            }
            MotionEvent.ACTION_MOVE -> moved(e)
            MotionEvent.ACTION_POINTER_UP -> {
                val firstLifted = e.getPointerId(e.actionIndex) == firstId
                when {
                    mode == Mode.Two && twoTap && SystemClock.uptimeMillis() - twoStart <= TWO_TAP_LIFT_MS -> {
                        // Two fingers tapped: a right click where the first one touched.
                        removeCallbacks(longPress)
                        val (x, y) = target(downX, downY)
                        session.move(x, y)
                        withModifiers { session.click(2) }
                        mode = Mode.Done
                    }
                    // Too late or too long for a tap: the first finger goes on as if alone
                    // (its hold still counts).
                    mode == Mode.Two && !firstLifted -> mode = Mode.One
                    mode == Mode.Drag || mode == Mode.Held -> {}
                    else -> {
                        removeCallbacks(longPress)
                        mode = Mode.Done
                    }
                }
            }
            MotionEvent.ACTION_UP -> {
                removeCallbacks(longPress)
                when (mode) {
                    Mode.One -> {
                        val (x, y) = target(e.x, e.y)
                        session.move(x, y)
                        withModifiers { session.click(1) }
                    }
                    Mode.Held -> {
                        // Held and lifted without moving: a right click.
                        val (x, y) = target(downX, downY)
                        session.move(x, y)
                        withModifiers { session.click(2) }
                    }
                    Mode.Drag -> endDrag()
                    else -> {}
                }
                mode = Mode.None
            }
            MotionEvent.ACTION_CANCEL -> {
                removeCallbacks(longPress)
                if (mode == Mode.Drag) endDrag()
                mode = Mode.None
            }
        }
        return true
    }

    private fun endDrag() {
        session.button(1, false)
        dragModifiers.reversed().forEach { session.key(it, false) }
        dragModifiers = emptyList()
        controls.held.clear()
        dragFinger = null
    }

    private fun moved(e: MotionEvent) {
        when (mode) {
            Mode.One -> if (hypot(e.x - downX, e.y - downY) > slop) {
                removeCallbacks(longPress)
                if (swipes()) {
                    // A remote phone: the finger swipes there at once (pages, lists, the
                    // notification shade), as between phones in AnyDesk and TeamViewer.
                    startDrag()
                    moved(e)
                    return
                }
                mode = Mode.Pan
                lastX = e.x
                lastY = e.y
            }
            Mode.Pan -> {
                val dx = e.x - lastX
                val dy = e.y - lastY
                lastX = e.x
                lastY = e.y
                if (controls.pointerMode) {
                    pointerX = (pointerX + dx / (fitW * scale) * pointerSpeed).coerceIn(0f, 1f)
                    pointerY = (pointerY + dy / (fitH * scale) * pointerSpeed).coerceIn(0f, 1f)
                    session.move(pointerX, pointerY)
                    follow()
                } else {
                    ox += dx
                    oy += dy
                    apply()
                }
            }
            Mode.Held -> if (e.pointerCount >= 2) {
                // Two fingers after the hold: a pinch or the wheel (no right click then).
                decideTwo(e)
            } else {
                val i = e.findPointerIndex(firstId)
                if (i >= 0 && hypot(e.getX(i) - downX, e.getY(i) - downY) > slop) {
                    startDrag()
                    moved(e)
                }
            }
            Mode.Drag -> {
                // The first finger: a second one put down while holding does not move it.
                val i = e.findPointerIndex(firstId)
                if (i < 0) return
                val fx = normX(e.getX(i))
                val fy = normY(e.getY(i))
                val start = dragFinger
                if (start != null) {
                    pointerX = (dragPointer.first + (fx - start.first) * pointerSpeed).coerceIn(0f, 1f)
                    pointerY = (dragPointer.second + (fy - start.second) * pointerSpeed).coerceIn(0f, 1f)
                } else {
                    pointerX = fx
                    pointerY = fy
                }
                session.move(pointerX, pointerY)
            }
            Mode.Two -> if (e.pointerCount >= 2) decideTwo(e)
            Mode.Pinch -> if (e.pointerCount >= 2) {
                val cx = (e.getX(0) + e.getX(1)) / 2
                val cy = (e.getY(0) + e.getY(1)) / 2
                val s = (scale0 * spread(e) / max(1f, dist0)).coerceIn(1f, 6f)
                // The point of the picture under the fingers stays under them.
                ox = cx - (cx0 - ox0) / scale0 * s
                oy = cy - (cy0 - oy0) / scale0 * s
                scale = s
                apply()
            }
            Mode.Wheel -> if (e.pointerCount >= 2) {
                val cx = (e.getX(0) + e.getX(1)) / 2
                val cy = (e.getY(0) + e.getY(1)) / 2
                // Fingers down: the page goes up, as on the phone.
                wheelX += -(cx - lastCx) / density * 4
                wheelY += (cy - lastCy) / density * 4
                lastCx = cx
                lastCy = cy
                val dx = (wheelX / 40).toInt() * 40
                val dy = (wheelY / 40).toInt() * 40
                if (dx != 0 || dy != 0) {
                    wheelX -= dx
                    wheelY -= dy
                    session.wheel(dx, dy)
                }
            }
            else -> {}
        }
    }

    /**
     * Two fingers: the wheel when they move together, a pinch when they come closer or
     * apart (as on the iPhone: a pinch moves them too, so the spread is weighed
     * against how far they went together).
     */
    private fun decideTwo(e: MotionEvent) {
        val cx = (e.getX(0) + e.getX(1)) / 2
        val cy = (e.getY(0) + e.getY(1)) / 2
        val spread = abs(spread(e) - dist0) / density
        val together = hypot(cx - cx0, cy - cy0) / density
        if (spread > 8 && spread > together * 0.5f) {
            removeCallbacks(longPress)
            mode = Mode.Pinch
            scale0 = scale
            ox0 = ox
            oy0 = oy
            dist0 = spread(e)
            cx0 = cx
            cy0 = cy
        } else if (together > 20 && spread < together * 0.35f) {
            removeCallbacks(longPress)
            mode = Mode.Wheel
            wheelX = 0f
            wheelY = 0f
            lastCx = cx
            lastCy = cy
            if (!controls.pointerMode) session.move(normX(cx), normY(cy))
        }
    }

    /** Zoomed in pointer mode: the picture follows the pointer. */
    private fun follow() {
        if (scale <= 1f) return
        val px = ox + pointerX * fitW * scale
        val py = oy + pointerY * fitH * scale
        val margin = 40 * density
        if (px < margin) ox += margin - px
        if (px > width - margin) ox -= px - (width - margin)
        if (py < margin) oy += margin - py
        if (py > height - bottomInset - margin) oy -= py - (height - bottomInset - margin)
        apply()
    }

    // keys

    /** A key of the bar, with the modifiers held. */
    fun press(code: String) = withModifiers { session.press(code) }

    fun toggle(modifier: String) {
        if (!controls.held.remove(modifier)) controls.held.add(modifier)
    }

    fun typed(text: String) {
        if (controls.held.isEmpty()) {
            if (text == "\n") session.press("Enter") else session.type(text)
            return
        }
        for (c in text) KeyCodes.code(c)?.let { press(it) }
        controls.held.clear()
    }

    private val hardwareDown = mutableSetOf<String>()

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        val code = KeyCodes.code(keyCode) ?: return super.onKeyDown(keyCode, event)
        if (event.repeatCount == 0) hardwareDown += code
        session.key(code, true)
        return true
    }

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean {
        val code = KeyCodes.code(keyCode) ?: return super.onKeyUp(keyCode, event)
        if (hardwareDown.remove(code)) session.key(code, false)
        return true
    }

    override fun onCheckIsTextEditor() = true

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
        // Every character as typed: no suggestions, corrections or capitals.
        outAttrs.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD or
            InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_FLAG_NO_FULLSCREEN or
            EditorInfo.IME_ACTION_NONE
        return RemoteInput()
    }

    /**
     * What the on-screen keyboard types. Keyboards that still compose words send the
     * text again as it grows: only the difference goes to the computer.
     */
    private inner class RemoteInput : BaseInputConnection(this@RemoteScreenView, false) {
        private var composing = ""

        private fun change(to: String) {
            val common = composing.commonPrefixWith(to).length
            repeat(composing.length - common) { press("Backspace") }
            val added = to.substring(common)
            if (added.isNotEmpty()) typed(added)
            composing = to
        }

        override fun commitText(text: CharSequence, newCursorPosition: Int): Boolean {
            change(text.toString())
            composing = ""
            return true
        }

        override fun setComposingText(text: CharSequence, newCursorPosition: Int): Boolean {
            change(text.toString())
            return true
        }

        override fun finishComposingText(): Boolean {
            composing = ""
            return true
        }

        override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
            repeat(min(beforeLength, 64)) { press("Backspace") }
            repeat(min(afterLength, 64)) { press("Delete") }
            return true
        }

        override fun sendKeyEvent(event: KeyEvent): Boolean {
            val code = KeyCodes.code(event.keyCode) ?: return super.sendKeyEvent(event)
            if (event.action == KeyEvent.ACTION_DOWN) {
                if (code == "Enter") typed("\n") else press(code)
            }
            return true
        }

        override fun performEditorAction(actionCode: Int): Boolean {
            press("Enter")
            return true
        }
    }
}
