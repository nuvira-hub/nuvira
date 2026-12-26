// The technician's presses of the left button, as fingers on this phone
// (ControlService plays them): kept in order, so that a click made while the one
// before is still being played (a double click) waits for it instead of being lost.

package dev.nuvirahub.app

/** A finger held from the viewer (left button down), sent in pieces; `P`: a point. */
class Touch<P>(val downAt: Long, first: P) {
    /** Points not sent yet. */
    val points = mutableListOf(first)
    var upAt = 0L
    val released get() = upAt != 0L
}

/** Times in milliseconds of one clock (SystemClock.uptimeMillis). */
class TouchQueue<P> {
    companion object {
        /** Presses kept at most: a burst faster than the phone plays it is cut here. */
        const val MAX_TOUCHES = 10
        /** Android takes two taps for a double tap only this far apart (at least 40 ms). */
        const val GAP_MS = 50L
    }

    private val touches = ArrayDeque<Touch<P>>()
    private var liftedAt: Long? = null

    /** The one being played, or to play next. */
    val current: Touch<P>? get() = touches.firstOrNull()

    /** The one the viewer still holds: always the last. */
    private val held: Touch<P>? get() = touches.lastOrNull()?.takeIf { !it.released }

    fun press(now: Long, at: P) {
        if (held == null && touches.size < MAX_TOUCHES) touches.addLast(Touch(now, at))
    }

    /** False when no finger is held. */
    fun move(to: P): Boolean = held?.points?.add(to) ?: false

    /** False when no finger is held. */
    fun release(now: Long): Boolean {
        val touch = held ?: return false
        touch.upAt = now
        return true
    }

    /** `touch` was lifted on the screen: the next one's turn. */
    fun lifted(touch: Touch<P>, now: Long) {
        if (current !== touch) return
        touches.removeFirst()
        liftedAt = now
    }

    /** How long the next finger waits before going down. */
    fun pause(now: Long): Long = liftedAt?.let { (GAP_MS - (now - it)).coerceIn(0L, GAP_MS) } ?: 0L

    /** Only the one being played is left (its finger must still be lifted). */
    fun dropWaiting() {
        while (touches.size > 1) touches.removeLast()
    }

    fun clear() = touches.clear()
}
