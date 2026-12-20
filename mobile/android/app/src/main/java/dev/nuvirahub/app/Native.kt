// The Rust core (client/mobile, libnuvira_mobile.so) through JNI: the functions of
// client/mobile/src/android.rs, each one a C function of nuvira_mobile.h.

package dev.nuvirahub.app

/** An error of the core: a message key starting with '@', or a text. */
class NuviraException(message: String) : Exception(message)

/** What a session tells, from the core's threads (never the main one). */
interface ViewListener {
    /** An event as JSON with a "type" (view.rs: connecting, pending, connected...). */
    fun onEvent(json: String)

    /** One H.264 frame in Annex B; SPS and PPS (no start codes) when it brings them. */
    fun onFrame(data: ByteArray, sps: ByteArray?, pps: ByteArray?, keyframe: Boolean)
}

object Native {
    init {
        System.loadLibrary("nuvira_mobile")
    }

    @JvmStatic external fun init(dataDir: String, logFile: String): Int

    /** The address book of a Pro server (book.rs); blocks: never on the main thread. */
    @JvmStatic @Throws(NuviraException::class) external fun bookRequest(request: String): String

    /** 0 when the session cannot start. */
    @JvmStatic external fun viewStart(
        server: String, deviceName: String, target: String, password: String, accountToken: String,
        listener: ViewListener,
    ): Long

    @JvmStatic external fun viewMouseMove(handle: Long, x: Float, y: Float)
    @JvmStatic external fun viewMouseButton(handle: Long, button: Int, down: Boolean)
    @JvmStatic external fun viewWheel(handle: Long, dx: Int, dy: Int)
    @JvmStatic external fun viewKey(handle: Long, code: String, down: Boolean)
    @JvmStatic external fun viewText(handle: Long, text: String)
    @JvmStatic external fun viewSecureAttention(handle: Long)
    @JvmStatic external fun viewChat(handle: Long, message: String)
    @JvmStatic external fun viewSelectDisplay(handle: Long, index: Int)
    @JvmStatic external fun viewRequestKeyframe(handle: Long)
    @JvmStatic external fun viewCode(handle: Long, code: String)

    /** Ends the session; no listener call comes after it returns (may wait a little). */
    @JvmStatic external fun viewStop(handle: Long)
}
