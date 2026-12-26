// The technician's keyboard and mouse on this phone, through NuviraHub's accessibility
// service (turned on by the person in Android's settings, after the explanation in
// the Share tab). Input comes only from a share in progress (ShareService), already
// filtered by the core: nothing is read or done otherwise.
//
// Mouse: the finger goes down at the press and follows the moves as they come, in
// short continued strokes, until the release (a short click is a tap, a long one a
// long press, a drag a swipe, all seen while they happen). Right button: Back; middle button: Home. Wheel: a short swipe
// under the pointer. Keys: Escape = Back, Windows/Cmd alone = Home, Menu = recent
// apps; typing goes into the focused text field (characters from viewers that send
// them, else the keys read with a US layout).

package dev.nuvirahub.app

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.GestureDescription
import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Intent
import android.graphics.Path
import android.graphics.PixelFormat
import android.graphics.PointF
import android.hardware.display.DisplayManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.PersistableBundle
import android.os.SystemClock
import android.util.DisplayMetrics
import android.view.Display
import android.view.Gravity
import android.view.View
import android.view.WindowManager
import android.view.accessibility.AccessibilityEvent
import android.view.accessibility.AccessibilityNodeInfo
import org.json.JSONObject
import kotlin.math.abs

class ControlService : AccessibilityService() {
    companion object {
        /** The service while it is on (main thread). */
        var instance: ControlService? = null
            private set

        /** Points kept per piece of a touch: more are thinned out to these. */
        private const val MAX_POINTS = 50
        /** Longest piece of a touch (ms): the moves are played at about their own pace. */
        private const val PIECE_MS = 60L
        /** One wheel notch scrolls this share of the screen's height. */
        private const val NOTCH_SHARE = 0.12f
        private const val SCROLL_MS = 350L
        /** After a field's text or cursor changed: time for the app to show it. */
        private const val SETTLE_MS = 60L
    }

    // The pointer, 0 to 1 across the screen sent.
    private var x = 0.5f
    private var y = 0.5f
    /** The presses of the left button, played one after the other. */
    private val touches = TouchQueue<PointF>()
    /** How far the first of `touches` was sent to the screen. */
    private class Played(val touch: Touch<PointF>) {
        /** The last piece sent, its end and when it was sent; null before the first. */
        var stroke: GestureDescription.StrokeDescription? = null
        var at: PointF? = null
        var sentAt = 0L
        /** The piece that lifts the finger is sent. */
        var lifted = false
    }
    private var played: Played? = null
    private val queue = ArrayDeque<GestureDescription>()
    private var busy = false
    private var wheelX = 0
    private var wheelY = 0
    private val keys = HashSet<String>()
    /** The Windows/Cmd key went down and nothing else since: Home on its release. */
    private var metaAlone = false
    /** Keys and text, one after the other, each after the app showed the one before. */
    private val edits = ArrayDeque<() -> Unit>()
    private var editing = false
    private var settle = 0L
    private val main = Handler(Looper.getMainLooper())
    /** What the technician typed into the password field `secretField` (see `known`). */
    private var secret = ""
    private var secretField: AccessibilityNodeInfo? = null

    override fun onServiceConnected() {
        instance = this
        ShareState.service = true
        // Turned on during a session: the screen is kept on from now.
        if (ShareState.awake) keepScreenOn(true)
        ShareService.running?.updateControl()
    }

    override fun onUnbind(intent: Intent?): Boolean {
        off()
        return super.onUnbind(intent)
    }

    override fun onDestroy() {
        off()
        super.onDestroy()
    }

    private fun off() {
        keepScreenOn(false)
        if (instance === this) instance = null
        ShareState.service = false
        ShareService.running?.updateControl()
    }

    /** The window that keeps the screen on: one transparent pixel, no touches. */
    private var screenOn: View? = null

    /**
     * Keeps the screen on while a technician is connected (ShareService.keepAwake): a
     * window with FLAG_KEEP_SCREEN_ON, the way the system keeps a visible app's screen
     * on; the accessibility service's own window type needs no other permission.
     */
    fun keepScreenOn(on: Boolean) {
        val windows = getSystemService(WindowManager::class.java)
        if (on && screenOn == null) {
            val view = View(this)
            val params = WindowManager.LayoutParams(
                1, 1,
                WindowManager.LayoutParams.TYPE_ACCESSIBILITY_OVERLAY,
                WindowManager.LayoutParams.FLAG_NOT_FOCUSABLE or WindowManager.LayoutParams.FLAG_NOT_TOUCHABLE or
                    WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON,
                PixelFormat.TRANSPARENT,
            ).apply { gravity = Gravity.TOP or Gravity.START }
            try {
                windows.addView(view, params)
                screenOn = view
            } catch (e: RuntimeException) {
                // The service going away meanwhile: nothing kept on.
            }
        } else if (!on) {
            screenOn?.let { runCatching { windows.removeView(it) } }
            screenOn = null
        }
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) {}
    override fun onInterrupt() {}

    /** Forgets what is held (the session ended, control switched off). */
    fun reset() {
        // A finger still down is lifted where it is.
        if (played?.stroke != null) {
            touches.dropWaiting()
            touches.current?.points?.clear()
            touches.release(SystemClock.uptimeMillis())
        } else {
            dropTouches()
        }
        queue.clear()
        wheelX = 0
        wheelY = 0
        keys.clear()
        metaAlone = false
        edits.clear()
        secret = ""
        secretField = null
        if (!busy) next()
    }

    private fun queueEdit(edit: () -> Unit) {
        edits.addLast(edit)
        if (!editing) nextEdit()
    }

    private fun nextEdit() {
        val edit = edits.removeFirstOrNull()
        if (edit == null) {
            editing = false
            return
        }
        editing = true
        settle = 0L
        try {
            edit()
        } catch (e: RuntimeException) {
            // A field gone meanwhile (the app changed screen): the next one goes on.
        }
        if (settle > 0) main.postDelayed({ nextEdit() }, settle) else nextEdit()
    }

    /** One event of the core (ShareService), on the main thread. */
    fun input(event: JSONObject) {
        if (ShareService.running == null || !ShareState.control) return
        when (event.optString("type")) {
            "pointer" -> {
                x = event.optDouble("x", 0.5).toFloat()
                y = event.optDouble("y", 0.5).toFloat()
                if (touches.move(point()) && !busy) next()
            }
            "button" -> button(event.optInt("button"), event.optBoolean("down"))
            "wheel" -> {
                wheelX += event.optInt("dx")
                wheelY += event.optInt("dy")
                if (!busy) scroll()
            }
            "key" -> {
                val (code, down) = event.optString("code") to event.optBoolean("down")
                queueEdit { key(code, down) }
            }
            "text" -> {
                val typed = event.optString("text")
                queueEdit { type(typed) }
            }
        }
    }

    private fun screen(): DisplayMetrics {
        val metrics = DisplayMetrics()
        @Suppress("DEPRECATION")
        getSystemService(DisplayManager::class.java).getDisplay(Display.DEFAULT_DISPLAY).getRealMetrics(metrics)
        return metrics
    }

    private fun point(): PointF {
        val s = screen()
        return PointF(
            (x * s.widthPixels).coerceIn(0f, s.widthPixels - 1f),
            (y * s.heightPixels).coerceIn(0f, s.heightPixels - 1f),
        )
    }

    private fun button(button: Int, down: Boolean) {
        when (button) {
            1 -> if (down) {
                touches.press(SystemClock.uptimeMillis(), point())
                if (!busy) next()
            } else {
                if (touches.release(SystemClock.uptimeMillis()) && !busy) next()
            }
            2, 4 -> if (down) performGlobalAction(GLOBAL_ACTION_BACK)
            3 -> if (down) performGlobalAction(GLOBAL_ACTION_HOME)
        }
    }

    /** One gesture at a time: a new one would cut the one being played. */
    private fun gesture(gesture: GestureDescription) {
        queue.addLast(gesture)
        if (!busy) next()
    }

    private fun next() {
        busy = false
        touches.current?.let {
            // Nothing new: the finger stays down until the viewer moves or releases it.
            piece(played?.takeIf { p -> p.touch === it } ?: Played(it).also { p -> played = p })
            return
        }
        val gesture = queue.removeFirstOrNull()
        if (gesture == null) {
            scroll()
            return
        }
        play(gesture, null)
    }

    /** Every press forgotten: the one being played and those waiting. */
    private fun dropTouches() {
        touches.clear()
        played = null
    }

    private fun play(gesture: GestureDescription, held: Played?) {
        busy = true
        val done = object : GestureResultCallback() {
            override fun onCompleted(g: GestureDescription?) {
                if (held != null && held.lifted && played === held) {
                    touches.lifted(held.touch, SystemClock.uptimeMillis())
                    played = null
                }
                next()
            }

            override fun onCancelled(g: GestureDescription?) {
                // Cut by a real touch or the system: what is left of the drag is dropped,
                // and the clicks waiting behind it.
                if (held != null && played === held) dropTouches()
                next()
            }
        }
        if (!dispatchGesture(gesture, done, null)) {
            if (held != null && played === held) dropTouches()
            next()
        }
    }

    /** Sends the next piece of the finger held; false when there is nothing new. */
    private fun piece(held: Played): Boolean {
        val touch = held.touch
        val from = held.at
        if (held.lifted || (from != null && touch.points.isEmpty() && !touch.released)) return false
        val step = maxOf(1, (touch.points.size + MAX_POINTS - 1) / MAX_POINTS)
        val points = touch.points.filterIndexed { i, _ -> i % step == 0 || i == touch.points.lastIndex }
        touch.points.clear()
        val start = from ?: points.first()
        val path = Path().apply {
            moveTo(start.x, start.y)
            val rest = if (from == null) points.drop(1) else points
            if (rest.isEmpty()) lineTo(start.x, start.y) else for (p in rest) lineTo(p.x, p.y)
        }
        // A new finger, right after the one before: apart enough for a double tap.
        val pause = if (from == null) touches.pause(SystemClock.uptimeMillis()) else 0L
        val now = SystemClock.uptimeMillis() + pause
        val millis = when {
            // Pressed and released before anything was sent (behind a scroll or another
            // click): as long as it was held.
            from == null && touch.released -> touch.upAt - touch.downAt
            from == null -> 1L
            else -> (now - held.sentAt).coerceAtMost(PIECE_MS)
        }.coerceIn(1L, GestureDescription.getMaxGestureDuration())
        val more = !touch.released
        val stroke = held.stroke?.continueStroke(path, 0, millis, more)
            ?: GestureDescription.StrokeDescription(path, pause, millis, more)
        held.stroke = stroke
        held.at = (if (from == null) points.drop(1) else points).lastOrNull() ?: start
        held.sentAt = now
        held.lifted = !more
        play(GestureDescription.Builder().addStroke(stroke).build(), held)
        return true
    }

    /** The wheel turned meanwhile: one swipe under the pointer for all of it. */
    private fun scroll() {
        if (busy || touches.current != null || (wheelX == 0 && wheelY == 0)) return
        val s = screen()
        val (w, h) = s.widthPixels.toFloat() to s.heightPixels.toFloat()
        // Wheel up (positive) shows what is above: the finger moves down.
        val dy = (wheelY / 120f * NOTCH_SHARE * h).coerceIn(-0.6f * h, 0.6f * h)
        val dx = (wheelX / -120f * NOTCH_SHARE * w).coerceIn(-0.6f * w, 0.6f * w)
        wheelX = 0
        wheelY = 0
        val from = point()
        // Inside the screen, away from the edges (system gestures start there).
        fun fit(start: Float, delta: Float, size: Float): Pair<Float, Float> {
            val low = size * 0.08f
            val high = size * 0.92f
            var a = start.coerceIn(low, high)
            var b = a + delta
            if (b > high) { a -= b - high; b = high }
            if (b < low) { a += low - b; b = low }
            return a.coerceIn(low, high) to b
        }
        val (x0, x1) = fit(from.x, dx, w)
        val (y0, y1) = fit(from.y, dy, h)
        if (abs(x1 - x0) < 2 && abs(y1 - y0) < 2) return
        val path = Path().apply { moveTo(x0, y0); lineTo(x1, y1) }
        gesture(GestureDescription.Builder().addStroke(GestureDescription.StrokeDescription(path, 0, SCROLL_MS)).build())
    }

    private fun key(code: String, down: Boolean) {
        if (!down) {
            keys.remove(code)
            if (code.startsWith("Meta") && metaAlone) performGlobalAction(GLOBAL_ACTION_HOME)
            metaAlone = false
            return
        }
        keys.add(code)
        metaAlone = code.startsWith("Meta") && keys.size == 1
        val ctrl = keys.any { it.startsWith("Control") }
        val shortcut = ctrl || keys.any { it.startsWith("Meta") || it.startsWith("Alt") }
        when (code) {
            "Escape", "BrowserBack" -> performGlobalAction(GLOBAL_ACTION_BACK)
            "BrowserHome" -> performGlobalAction(GLOBAL_ACTION_HOME)
            "ContextMenu" -> performGlobalAction(GLOBAL_ACTION_RECENTS)
            "Backspace" -> edit { text, start, end ->
                if (start != end) Edit(text.removeRange(start, end), start)
                else if (start > 0) Edit(text.removeRange(start - 1, start), start - 1) else null
            }
            "Delete" -> edit { text, start, end ->
                if (start != end) Edit(text.removeRange(start, end), start)
                else if (start < text.length) Edit(text.removeRange(start, start + 1), start) else null
            }
            "Enter", "NumpadEnter" -> enter()
            "ArrowLeft" -> move { _, start, _ -> start - 1 }
            "ArrowRight" -> move { _, _, end -> end + 1 }
            "Home" -> move { _, _, _ -> 0 }
            "End" -> move { text, _, _ -> text.length }
            else -> if (ctrl) {
                when (code) {
                    "KeyA" -> move(all = true) { _, _, _ -> 0 }
                    "KeyC" -> focused()?.performAction(AccessibilityNodeInfo.ACTION_COPY)
                    "KeyX" -> focused()?.performAction(AccessibilityNodeInfo.ACTION_CUT)
                    "KeyV" -> focused()?.performAction(AccessibilityNodeInfo.ACTION_PASTE)
                }
            } else if (!shortcut) {
                val shift = keys.contains("ShiftLeft") || keys.contains("ShiftRight")
                usLayout(code, shift)?.let { type(it) }
            }
        }
    }

    /**
     * The text field with the input focus, if editable. Some Android versions report the
     * Compose host view (not editable) as the input focus while a Compose text field has
     * it: then the focused editable node is looked for under that view.
     */
    private fun focused(): AccessibilityNodeInfo? {
        val node = findFocus(AccessibilityNodeInfo.FOCUS_INPUT) ?: return null
        if (node.isEditable) return node
        return node.findFocus(AccessibilityNodeInfo.FOCUS_INPUT)?.takeIf { it.isEditable }
            ?: focusedEditable(node, 0)
    }

    private fun focusedEditable(node: AccessibilityNodeInfo, depth: Int): AccessibilityNodeInfo? {
        if (node.isEditable && node.isFocused) return node
        if (depth > 30) return null
        for (i in 0 until node.childCount) {
            val found = node.getChild(i)?.let { focusedEditable(it, depth + 1) }
            if (found != null) return found
        }
        return null
    }

    private fun content(node: AccessibilityNodeInfo): String =
        if (Build.VERSION.SDK_INT >= 26 && node.isShowingHintText) "" else node.text?.toString().orEmpty()

    /** The selection, inside the text (the cursor at the end when none is known). */
    private fun selection(node: AccessibilityNodeInfo, text: String): Pair<Int, Int> {
        var start = node.textSelectionStart
        var end = node.textSelectionEnd
        if (start < 0 || end < 0 || start > text.length || end > text.length) {
            start = text.length
            end = text.length
        }
        return minOf(start, end) to maxOf(start, end)
    }

    private data class Edit(val text: String, val cursor: Int)

    /**
     * The field's text. A password field shows only dots: its text is what the
     * technician typed into it here (kept in memory only, while the length matches),
     * empty when it is empty, else unknown (null).
     */
    private fun known(node: AccessibilityNodeInfo): String? {
        val shown = content(node)
        if (!node.isPassword) return shown
        if (shown.isEmpty()) return ""
        return secret.takeIf { secretField == node && it.length == shown.length }
    }

    /** Changes the focused field's text and puts the cursor where `change` says. */
    private fun edit(change: (String, Int, Int) -> Edit?) {
        val node = focused() ?: return
        val text = known(node) ?: return
        val (start, end) = selection(node, text)
        val result = change(text, start, end) ?: return
        setText(node, result.text, result.cursor)
    }

    private fun setText(node: AccessibilityNodeInfo, text: String, cursor: Int) {
        val args = Bundle().apply {
            putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, text)
        }
        node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, args)
        if (node.isPassword) {
            secret = text
            secretField = node
        }
        // The app shows the new text only at its next frame: what comes next waits
        // (a selection set at once went to the old text in Compose and undid the change).
        settle = SETTLE_MS
        // The cursor is at the end after SET_TEXT; elsewhere it moves afterwards.
        if (cursor != text.length) edits.addFirst { focused()?.let { select(it, cursor, cursor) } }
    }

    private fun select(node: AccessibilityNodeInfo, start: Int, end: Int) {
        val args = Bundle().apply {
            putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, start)
            putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, end)
        }
        node.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, args)
        settle = SETTLE_MS
    }

    /** Moves the cursor (`all`: selects the whole text). */
    private fun move(all: Boolean = false, to: (String, Int, Int) -> Int) {
        val node = focused() ?: return
        val text = content(node)
        if (all) {
            select(node, 0, text.length)
            return
        }
        val (start, end) = selection(node, text)
        val at = to(text, start, end).coerceIn(0, text.length)
        select(node, at, at)
    }

    /** Characters into the focused field, at the cursor (over the selection). */
    private fun type(typed: String) {
        if (typed.isEmpty()) return
        val node = focused() ?: return
        val text = known(node)
        if (text == null) {
            // A password field with characters not typed by the technician: pasted
            // (the clipboard is marked sensitive, so it is not shown).
            val clip = ClipData.newPlainText("", typed)
            if (Build.VERSION.SDK_INT >= 33) {
                clip.description.extras = PersistableBundle().apply {
                    putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true)
                }
            }
            getSystemService(ClipboardManager::class.java).setPrimaryClip(clip)
            node.performAction(AccessibilityNodeInfo.ACTION_PASTE)
            settle = SETTLE_MS
            return
        }
        val (start, end) = selection(node, text)
        setText(node, text.substring(0, start) + typed + text.substring(end), start + typed.length)
    }

    private fun enter() {
        val node = focused() ?: return
        if (node.isMultiLine) {
            type("\n")
        } else if (Build.VERSION.SDK_INT >= 30) {
            node.performAction(AccessibilityNodeInfo.AccessibilityAction.ACTION_IME_ENTER.id)
        }
    }

    /** A key's character on a US keyboard: for viewers that send keys and not characters. */
    private fun usLayout(code: String, shift: Boolean): String? {
        if (code.length == 4 && code.startsWith("Key")) {
            val c = code[3]
            return (if (shift) c.uppercaseChar() else c.lowercaseChar()).toString()
        }
        if (code.length == 6 && code.startsWith("Digit")) {
            val d = code[5]
            return if (shift) ")!@#$%^&*("[d - '0'].toString() else d.toString()
        }
        if (code.startsWith("Numpad") && code.length == 7 && code[6].isDigit()) return code[6].toString()
        val pair = when (code) {
            "Space" -> " " to " "
            "Minus" -> "-" to "_"
            "Equal" -> "=" to "+"
            "BracketLeft" -> "[" to "{"
            "BracketRight" -> "]" to "}"
            "Backslash" -> "\\" to "|"
            "Semicolon" -> ";" to ":"
            "Quote" -> "'" to "\""
            "Comma" -> "," to "<"
            "Period" -> "." to ">"
            "Slash" -> "/" to "?"
            "Backquote" -> "`" to "~"
            else -> return null
        }
        return if (shift) pair.second else pair.first
    }
}
