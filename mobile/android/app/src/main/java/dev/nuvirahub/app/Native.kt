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

    /** The computer's sound: 48 kHz interleaved stereo samples (sound.rs). */
    fun onAudio(samples: ShortArray)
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

    /** A command of the session menu as JSON (view.rs Command); answers come as events. */
    @JvmStatic external fun viewCommand(handle: Long, json: String)

    /** Ends the session; no listener call comes after it returns (may wait a little). */
    @JvmStatic external fun viewStop(handle: Long)

    // This phone shared (ShareService): its ID and password, then the share.

    @JvmStatic external fun randomPassword(): String

    /** The ID of the last registration, or null. */
    @JvmStatic external fun cachedId(): String?

    /** Registers only to learn the ID; blocks up to about 40 s: never on the main thread. */
    @JvmStatic @Throws(NuviraException::class) external fun register(server: String, deviceName: String): String

    /** Whether the text is written as a server address (empty: the public server). */
    @JvmStatic external fun serverValid(server: String): Boolean

    /** Whether the server answers: null, or why not (a message key); up to about 7 s, never on the main thread. */
    @JvmStatic external fun checkServer(server: String): String?

    /** 0 when the share cannot start. */
    @JvmStatic external fun shareStart(server: String, deviceName: String, password: String, listener: ShareListener): Long

    /** The encoder's SPS and PPS (codec config, Annex B). */
    @JvmStatic external fun shareConfig(handle: Long, data: ByteArray)

    /** One encoded frame (Annex B) in a direct buffer (MediaCodec's output). */
    @JvmStatic external fun shareFrame(
        handle: Long, buffer: java.nio.ByteBuffer, offset: Int, size: Int, keyframe: Boolean,
        width: Int, height: Int, captureUs: Long, encodeUs: Int,
    )

    @JvmStatic external fun shareWantsFrames(handle: Long): Boolean
    @JvmStatic external fun shareControl(handle: Long, on: Boolean)
    @JvmStatic external fun shareChat(handle: Long, message: String)
    @JvmStatic external fun shareEndSession(handle: Long)

    /** Stops sharing; no listener call comes after it returns (waits up to a few seconds). */
    @JvmStatic external fun shareStop(handle: Long)
}
