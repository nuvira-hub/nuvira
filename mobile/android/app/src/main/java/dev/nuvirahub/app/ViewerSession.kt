// The phone as a viewer: one session with a computer through the Rust core
// (client/mobile, view.rs). Events come as JSON; frames as H.264 in Annex B that
// MediaCodec decodes straight onto the screen's surface.

package dev.nuvirahub.app

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.system.Os
import android.util.Log
import android.view.Surface
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import org.json.JSONObject
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread

private const val TAG = "NuviraHub"

data class RemoteDisplay(val index: Int, val name: String, val width: Int, val height: Int, val primary: Boolean)

data class ChatLine(val fromTechnician: Boolean, val text: String)

/** The computer streams all its screens at once (Displays.current). */
const val ALL_DISPLAYS = 65535

sealed interface Phase {
    data object Connecting : Phase
    data object Pending : Phase
    data object Code : Phase
    data object Connected : Phase

    /** The reason ('@' message key or text); empty when the phone ended it. */
    data class Ended(val reason: String) : Phase
}

class ViewerSession(val target: String) : ViewListener {
    var phase by mutableStateOf<Phase>(Phase.Connecting)
        private set
    var agent by mutableStateOf("")
        private set
    var remoteOS by mutableStateOf("")
        private set
    var direct by mutableStateOf(false)
        private set
    var takesText by mutableStateOf(true)
        private set
    var secureAttention by mutableStateOf(false)
        private set
    /** The picture's size in pixels. */
    var width by mutableStateOf(16)
        private set
    var height by mutableStateOf(9)
        private set
    var displays by mutableStateOf<List<RemoteDisplay>>(emptyList())
        private set
    var currentDisplay by mutableStateOf(0)
        private set
    val chat = mutableStateListOf<ChatLine>()
    var chatOpen by mutableStateOf(false)
    var stats by mutableStateOf("")
        private set
    /** The session reached the computer (for the recent list). */
    var reached by mutableStateOf(false)
        private set

    val decoder = VideoDecoder { main.post { requestKeyframe() } }
    private val main = Handler(Looper.getMainLooper())
    @Volatile private var handle = 0L

    fun start(password: String) {
        if (handle != 0L) return
        if (Nuvira.forceRelay) Os.setenv("NUVIRA_FORCE_RELAY", "1", true) else Os.unsetenv("NUVIRA_FORCE_RELAY")
        // Signed in to the address book (NuviraHub Pro): the server's rules and its
        // session log name the account, as with the desktop viewer.
        val token = AccountToken.get(Nuvira.server) ?: ""
        decoder.start()
        handle = Native.viewStart(Nuvira.server, Nuvira.deviceName, target, password, token, this)
        if (handle == 0L) {
            decoder.stop()
            phase = Phase.Ended("@mobile.connect_failed")
        }
    }

    /** Ends the session (the computer is told) without holding up the screen. */
    fun stop() {
        val h = handle
        if (h == 0L) return
        handle = 0L
        if (phase !is Phase.Ended) phase = Phase.Ended("")
        thread(name = "nuvira-stop") {
            Native.viewStop(h)
            decoder.stop()
        }
    }

    // input

    /** Tests (androidTest GesturesTest): each mouse and key event as text, sent or not. */
    var inputProbe: ((String) -> Unit)? = null

    fun move(x: Float, y: Float) {
        inputProbe?.invoke("move %.3f %.3f".format(java.util.Locale.ROOT, x, y))
        withHandle { Native.viewMouseMove(it, x, y) }
    }

    /** 1 left, 2 right, 3 middle. */
    fun button(button: Int, down: Boolean) {
        inputProbe?.invoke("button $button ${if (down) "down" else "up"}")
        withHandle { Native.viewMouseButton(it, button, down) }
    }

    fun click(button: Int = 1) {
        button(button, true)
        button(button, false)
    }

    fun wheel(dx: Int, dy: Int) {
        if (dx != 0 || dy != 0) {
            inputProbe?.invoke("wheel $dx $dy")
            withHandle { Native.viewWheel(it, dx, dy) }
        }
    }

    fun key(code: String, down: Boolean) {
        inputProbe?.invoke("key $code ${if (down) "down" else "up"}")
        withHandle { Native.viewKey(it, code, down) }
    }

    fun press(code: String) {
        key(code, true)
        key(code, false)
    }

    fun type(text: String) {
        if (text.isEmpty()) return
        if (takesText) {
            withHandle { Native.viewText(it, text) }
            return
        }
        // Older computers take only keys: what has one.
        for (c in text) {
            val code = KeyCodes.code(c) ?: continue
            val shifted = c.isUpperCase()
            if (shifted) key("ShiftLeft", true)
            press(code)
            if (shifted) key("ShiftLeft", false)
        }
    }

    fun ctrlAltDel() = withHandle { Native.viewSecureAttention(it) }

    fun select(display: Int) = withHandle { Native.viewSelectDisplay(it, display) }

    fun requestKeyframe() = withHandle { Native.viewRequestKeyframe(it) }

    fun give(code: String) {
        withHandle { Native.viewCode(it, code) }
        phase = Phase.Connecting
    }

    fun send(chat: String) {
        val text = chat.trim()
        if (text.isEmpty()) return
        withHandle { Native.viewChat(it, text) }
        this.chat.add(ChatLine(false, text))
    }

    private inline fun withHandle(f: (Long) -> Unit) {
        val h = handle
        if (h != 0L) f(h)
    }

    // from the core

    override fun onEvent(json: String) {
        main.post { handle(json) }
    }

    override fun onFrame(data: ByteArray, sps: ByteArray?, pps: ByteArray?, keyframe: Boolean) {
        decoder.frame(data, sps, pps, keyframe)
    }

    private fun handle(json: String) {
        val event = try {
            JSONObject(json)
        } catch (e: Exception) {
            return
        }
        when (event.optString("type")) {
            "connecting" -> if (phase != Phase.Code) phase = Phase.Connecting
            "pending" -> phase = Phase.Pending
            "code_required" -> phase = Phase.Code
            "connected" -> {
                agent = event.optString("agent")
                remoteOS = event.optString("os")
                direct = event.optBoolean("direct")
                takesText = event.optBoolean("text")
                secureAttention = event.optBoolean("secure_attention")
                setSize(event.optInt("width"), event.optInt("height"))
                reached = true
                phase = Phase.Connected
                Log.i(TAG, "connected to $agent ($remoteOS), ${width}x$height, ${if (direct) "direct" else "relayed"}")
            }
            "format" -> setSize(event.optInt("width"), event.optInt("height"))
            "displays" -> {
                val list = event.optJSONArray("displays")
                displays = (0 until (list?.length() ?: 0)).map {
                    val d = list!!.getJSONObject(it)
                    RemoteDisplay(d.optInt("index"), d.optString("name"), d.optInt("width"), d.optInt("height"), d.optBoolean("primary"))
                }
                currentDisplay = event.optInt("current")
            }
            "chat" -> {
                chat.add(ChatLine(true, event.optString("text")))
                chatOpen = true
            }
            "stats" -> {
                val fps = event.optDouble("fps", 0.0)
                stats = "%.0f fps · %d kbit/s · %d ms".format(fps, event.optInt("kbps"), event.optInt("rtt_ms"))
                Log.i(TAG, "stats: fps %.1f kbps %d rtt %d latency %d shown %d decoder %s".format(
                    fps, event.optInt("kbps"), event.optInt("rtt_ms"), event.optInt("latency_ms"), decoder.shown, decoder.name))
            }
            "ended" -> {
                val reason = event.optString("reason")
                Log.i(TAG, "ended ($reason)")
                if (phase !is Phase.Ended) phase = Phase.Ended(reason)
                handle = 0L
                thread(name = "nuvira-decoder-stop") { decoder.stop() }
            }
        }
    }

    private fun setSize(w: Int, h: Int) {
        width = maxOf(1, w)
        height = maxOf(1, h)
        decoder.size(width, height)
    }
}

/**
 * H.264 to the screen with MediaCodec, as frames come (no timing: the latest is
 * shown at once), on a thread of its own. Made again when the parameter sets or
 * the surface change; a decoder error asks for a keyframe ([onBroken]).
 */
class VideoDecoder(private val onBroken: () -> Unit) {
    private class Frame(val data: ByteArray, val sps: ByteArray?, val pps: ByteArray?, val keyframe: Boolean)

    private val queue = LinkedBlockingQueue<Frame>(60)
    @Volatile private var running = false
    @Volatile private var surface: Surface? = null
    @Volatile private var surfaceChanged = false
    @Volatile private var width = 1920
    @Volatile private var height = 1080
    private var worker: Thread? = null
    private var codec: MediaCodec? = null
    private var sets: Pair<ByteArray, ByteArray>? = null
    /** A frame was lost: nothing is decoded until the next keyframe. */
    private var waitKeyframe = true
    @Volatile var shown = 0
        private set
    @Volatile var name = ""
        private set

    fun start() {
        if (running) return
        running = true
        worker = thread(name = "nuvira-video") { loop() }
    }

    fun stop() {
        running = false
        worker?.join(2000)
        worker = null
        queue.clear()
    }

    fun size(w: Int, h: Int) {
        width = w
        height = h
    }

    fun setSurface(s: Surface?) {
        surface = s
        surfaceChanged = true
        if (s != null) onBroken()
    }

    fun frame(data: ByteArray, sps: ByteArray?, pps: ByteArray?, keyframe: Boolean) {
        if (!running) return
        // Far behind (the surface was away): start again from a keyframe.
        if (!queue.offer(Frame(data, sps, pps, keyframe))) {
            queue.clear()
            onBroken()
        }
    }

    private fun loop() {
        val info = MediaCodec.BufferInfo()
        while (running) {
            val frame = queue.poll(5, TimeUnit.MILLISECONDS)
            try {
                if (surfaceChanged) {
                    surfaceChanged = false
                    release()
                }
                if (frame != null) decode(frame)
                drain(info)
            } catch (e: Exception) {
                Log.w(TAG, "decoder: $e")
                release()
                onBroken()
            }
        }
        release()
    }

    private fun decode(frame: Frame) {
        if (frame.sps != null && frame.pps != null) {
            val old = sets
            if (old == null || !old.first.contentEquals(frame.sps) || !old.second.contentEquals(frame.pps)) {
                sets = frame.sps to frame.pps
                release()
            }
        }
        if (codec == null) {
            if (!frame.keyframe) return
            val (sps, pps) = sets ?: return
            val target = surface ?: return
            codec = create(sps, pps, target)
            waitKeyframe = false
        }
        if (waitKeyframe && !frame.keyframe) return
        waitKeyframe = false
        val c = codec ?: return
        val index = c.dequeueInputBuffer(100_000)
        if (index < 0) {
            // The decoder holds on to everything: this frame is lost.
            waitKeyframe = true
            onBroken()
            return
        }
        val buffer = c.getInputBuffer(index) ?: return
        buffer.clear()
        buffer.put(frame.data)
        c.queueInputBuffer(index, 0, frame.data.size, System.nanoTime() / 1000, 0)
    }

    private fun drain(info: MediaCodec.BufferInfo) {
        val c = codec ?: return
        while (true) {
            val index = c.dequeueOutputBuffer(info, 0)
            if (index < 0) return
            c.releaseOutputBuffer(index, true)
            shown++
        }
    }

    private fun create(sps: ByteArray, pps: ByteArray, target: Surface): MediaCodec {
        val start = byteArrayOf(0, 0, 0, 1)
        val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height).apply {
            setByteBuffer("csd-0", java.nio.ByteBuffer.wrap(start + sps))
            setByteBuffer("csd-1", java.nio.ByteBuffer.wrap(start + pps))
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            setInteger(MediaFormat.KEY_PRIORITY, 0)
            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
        }
        val c = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
        c.configure(format, target, null, 0)
        c.start()
        name = c.name
        Log.i(TAG, "decoder ${c.name} ${width}x$height")
        return c
    }

    private fun release() {
        val c = codec ?: return
        codec = null
        try {
            c.stop()
        } catch (_: Exception) {
        }
        c.release()
        waitKeyframe = true
    }
}
