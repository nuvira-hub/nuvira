// The phone as a viewer: one session with a computer through the Rust core
// (client/mobile, view.rs). Events come as JSON; frames as H.264 in Annex B that
// MediaCodec decodes straight onto the screen's surface; the computer's sound as
// 48 kHz stereo samples for an AudioTrack. The session menu's commands go to the
// core as JSON (view.rs Command).

package dev.nuvirahub.app

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioPlaybackConfiguration
import android.media.AudioTrack
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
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

/** A file or folder of the computer (FsEntry). */
data class RemoteEntry(val name: String, val path: String, val dir: Boolean, val size: Long)

/** A folder of the computer as listed; `error` when it could not be. */
data class RemoteFolder(val path: String, val entries: List<RemoteEntry>, val error: String)

/** A file going to or coming from the computer. */
class Transfer(val id: Int, val name: String, val upload: Boolean) {
    var done by mutableStateOf(0L)
    var total by mutableStateOf(0L)
}

/** What the session menu can offer, from the computer's introduction. */
data class Offers(
    val restart: Boolean = false,
    val privacy: Boolean = false,
    val audio: Boolean = false,
    val resolution: Boolean = false,
    val files: Boolean = false,
    val paste: Boolean = false,
)

/** What the person at the computer or the server's rules allow now. */
data class Allowed(
    val input: Boolean = true,
    val clipboard: Boolean = true,
    val files: Boolean = true,
    val resolution: Boolean = true,
    val audio: Boolean = true,
)

/** The computer streams all its screens at once (Displays.current). */
const val ALL_DISPLAYS = 65535

sealed interface Phase {
    data object Connecting : Phase
    data object Pending : Phase
    data object Code : Phase
    data object Connected : Phase

    /** The computer restarts: the session connects again by itself. */
    data object Restarting : Phase

    /** The connection was lost: the session is reopened with the computer's token. */
    data object Reconnecting : Phase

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
    var offers by mutableStateOf(Offers())
        private set
    var allowed by mutableStateOf(Allowed())
        private set
    var privacy by mutableStateOf(false)
        private set
    /** The computer's sound played here (kept for the next sessions). */
    var sound by mutableStateOf(Nuvira.prefs.getBoolean("session_sound", true))
        private set
    /** "sharp", "balanced" or "fast" (kept for the next sessions). */
    var quality by mutableStateOf(Nuvira.prefs.getString("session_quality", "balanced") ?: "balanced")
        private set
    /** The computer's resolution adapted to this phone. */
    var adapted by mutableStateOf(false)
        private set
    /** A short message over the screen (results of the menu), or null. */
    var notice by mutableStateOf<String?>(null)
    /** Asked to confirm a restart: the others signed in there (null: not asked). */
    var restartOthers by mutableStateOf<List<String>?>(null)
    /** Text copied on the computer, for the phone's clipboard (the page puts it there). */
    var remoteClipboard by mutableStateOf<String?>(null)
    /** The folder of the computer shown in the files sheet (null: none yet). */
    var folder by mutableStateOf<RemoteFolder?>(null)
        private set
    var filesOpen by mutableStateOf(false)
    val transfers = mutableStateListOf<Transfer>()
    /** Downloads done: the files here (in the app's cache), for the page to save. */
    val downloaded = mutableStateListOf<Pair<Transfer, String>>()
    /** Adapted to this phone when the connection was lost: asked again once back. */
    private var resolutionWanted = false
    /** The page's way to fit the computer's resolution to the screen again. */
    var adaptAgain: (() -> Unit)? = null
    private var nextId = 1
    private var listId = 0
    private val audio = SoundPlayer()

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

    /**
     * Ends the session (the computer is told) without holding up the screen; `reason`
     * ('@' key) when the phone ended it by itself (too long in the background).
     */
    fun stop(reason: String = "") {
        val h = handle
        if (h == 0L) return
        handle = 0L
        if (phase !is Phase.Ended) phase = Phase.Ended(reason)
        thread(name = "nuvira-stop") {
            Native.viewStop(h)
            decoder.stop()
            audio.stop()
        }
    }

    // session menu (view.rs Command)

    private fun command(json: JSONObject) = withHandle { Native.viewCommand(it, json.toString()) }

    /** Text to the computer's clipboard; `paste`: pasted where its cursor is. */
    fun sendClipboard(text: String, paste: Boolean) {
        if (text.isEmpty()) return
        command(JSONObject().put("cmd", "clipboard").put("text", text).put("paste", paste))
    }

    fun chooseQuality(q: String) {
        quality = q
        Nuvira.prefs.edit().putString("session_quality", q).apply()
        command(JSONObject().put("cmd", "quality").put("quality", q))
    }

    /** The computer's screen at this size (pixels); 0 x 0: its own. */
    fun setResolution(w: Int, h: Int) = command(JSONObject().put("cmd", "resolution").put("width", w).put("height", h))

    /**
     * The app went to the background (`true`) or came back: a lost connection is
     * reopened while away for at most [SessionService.BACKGROUND_LIMIT_MS] from
     * leaving (the service ends the session then), at once on return.
     */
    fun away(on: Boolean) = command(
        JSONObject().put("cmd", "away").put("on", on)
            .put("limit_s", if (on) SessionService.BACKGROUND_LIMIT_MS / 1000 else 0),
    )

    fun turnPrivacy(on: Boolean) = command(JSONObject().put("cmd", "privacy").put("on", on))

    fun turnSound(on: Boolean) {
        sound = on
        Nuvira.prefs.edit().putBoolean("session_sound", on).apply()
        audio.muted = !on
        command(JSONObject().put("cmd", "audio").put("on", on))
    }

    /** First who else is signed in there ([restartOthers]), then [restart]. */
    fun askRestart() = command(JSONObject().put("cmd", "restart_check"))

    fun restart() = command(JSONObject().put("cmd", "restart"))

    fun list(path: String) {
        listId = nextId++
        command(JSONObject().put("cmd", "list").put("id", listId).put("path", path))
    }

    /** A file of the computer into the file `to` here. */
    fun download(entry: RemoteEntry, to: String) {
        val t = Transfer(nextId++, entry.name, upload = false).also { it.total = entry.size }
        transfers.add(t)
        command(JSONObject().put("cmd", "download").put("id", t.id).put("path", entry.path).put("to", to))
    }

    /** The file `path` here to the computer's Downloads folder as `name`. */
    fun upload(path: String, name: String, size: Long) {
        val t = Transfer(nextId++, name, upload = true).also { it.total = size }
        transfers.add(t)
        command(JSONObject().put("cmd", "upload").put("id", t.id).put("path", path).put("name", name))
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

    override fun onAudio(samples: ShortArray) {
        audio.play(samples)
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
                offers = Offers(
                    restart = event.optBoolean("restart"), privacy = event.optBoolean("privacy"),
                    audio = event.optBoolean("audio"), resolution = event.optBoolean("resolution"),
                    files = event.optBoolean("files"), paste = event.optBoolean("paste"),
                )
                val back = phase == Phase.Restarting
                val reopened = phase == Phase.Reconnecting
                reached = true
                phase = Phase.Connected
                privacy = false
                adapted = false
                Log.i(TAG, "connected to $agent ($remoteOS), ${width}x$height, ${if (direct) "direct" else "relayed"}, $offers")
                // The choices kept from the last sessions.
                if (quality != "balanced") command(JSONObject().put("cmd", "quality").put("quality", quality))
                audio.muted = !sound
                if (offers.audio && !sound) command(JSONObject().put("cmd", "audio").put("on", false))
                if (back) notice = L10n.t("viewer.restart_back")
                if (reopened) {
                    notice = L10n.t("viewer.lost_back", "agent" to agent)
                    // Its settings as they were: the picture fitted to this phone again.
                    if (resolutionWanted) adaptAgain?.invoke()
                }
            }
            "permissions" -> allowed = Allowed(
                input = event.optBoolean("input"), clipboard = event.optBoolean("clipboard"),
                files = event.optBoolean("files"), resolution = event.optBoolean("resolution"),
                audio = event.optBoolean("audio"),
            )
            "clipboard" -> remoteClipboard = event.optString("text")
            "restart_users" -> {
                val list = event.optJSONArray("others")
                restartOthers = (0 until (list?.length() ?: 0)).map { list!!.getString(it) }
            }
            "restart" -> {
                val error = event.optString("error")
                when {
                    !event.optBoolean("ok") ->
                        notice = L10n.t("viewer.restart_failed", "reason" to L10n.reason(error))
                    !event.optBoolean("reconnect") -> notice = L10n.t("viewer.restarted", "agent" to agent)
                    else -> notice = L10n.t("viewer.restarting")
                }
            }
            "reconnecting" -> {
                Log.i(TAG, "connection lost: reconnecting")
                resolutionWanted = adapted
                phase = Phase.Reconnecting
            }
            "restarting" -> {
                Log.i(TAG, "restarting: waiting for the computer")
                phase = Phase.Restarting
                audio.stop()
            }
            "resolution" -> {
                adapted = event.optBoolean("adapted")
                val error = event.optString("error")
                Log.i(TAG, "resolution ${event.optInt("width")}x${event.optInt("height")} adapted=$adapted error=$error")
                if (error.isNotEmpty()) notice = L10n.reason(error)
            }
            "privacy" -> {
                privacy = event.optBoolean("on")
                val error = event.optString("error")
                val warning = event.optString("warning")
                Log.i(TAG, "privacy mode on=$privacy error=$error warning=$warning")
                notice = when {
                    error.isNotEmpty() -> L10n.t("viewer.privacy_failed", "reason" to L10n.reason(error))
                    privacy && warning.isNotEmpty() -> L10n.t("viewer.privacy_on_limited", "reason" to L10n.reason(warning))
                    privacy -> L10n.t("viewer.privacy_on")
                    else -> L10n.t("viewer.privacy_off")
                }
            }
            "folder" -> {
                if (event.optInt("id") != listId) return
                val list = event.optJSONArray("entries")
                val entries = (0 until (list?.length() ?: 0)).map {
                    val e = list!!.getJSONObject(it)
                    RemoteEntry(e.optString("name"), e.optString("path"), e.optBoolean("dir"), e.optLong("size"))
                }
                folder = RemoteFolder(event.optString("path"), entries, event.optString("error"))
            }
            "transfer" -> transfers.firstOrNull { it.id == event.optInt("id") }?.let {
                it.done = event.optLong("done")
                it.total = event.optLong("total")
            }
            "transfer_done" -> {
                val t = transfers.firstOrNull { it.id == event.optInt("id") } ?: return
                transfers.remove(t)
                val message = event.optString("message")
                Log.i(TAG, "transfer ${t.id} ${if (t.upload) "to" else "from"} the computer: ${t.name} ok=${event.optBoolean("ok")} $message")
                when {
                    !event.optBoolean("ok") ->
                        notice = L10n.t("viewer.file_failed", "name" to t.name, "reason" to L10n.reason(message))
                    t.upload -> notice = L10n.t(
                        "viewer.file_arrived", "name" to t.name,
                        "folder" to if (message.startsWith("@")) L10n.t(message) else message,
                    )
                    else -> downloaded.add(t to message)
                }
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
                // Over by itself: freed here, unless stop() already took it (the handle
                // is only read and taken on this thread, so it is stopped once).
                val h = handle
                handle = 0L
                thread(name = "nuvira-stop") {
                    if (h != 0L) Native.viewStop(h)
                    decoder.stop()
                    audio.stop()
                }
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
    /** The page is away (another app in front): frames are dropped, none decoded. */
    @Volatile private var hidden = false
    /** Back from [hidden], or frames thrown away: the next picture must be a keyframe. */
    @Volatile private var resync = false
    @Volatile private var width = 1920
    @Volatile private var height = 1080
    private var worker: Thread? = null
    private var codec: MediaCodec? = null
    private var sets: Pair<ByteArray, ByteArray>? = null
    /** A frame was lost: nothing is decoded until the next keyframe. */
    private var waitKeyframe = true
    /** When a keyframe was last asked for: the computer takes one request a second. */
    @Volatile private var askedAt = 0L
    /** Errors since a picture was last shown, and until when no decoder is made after them. */
    private var failures = 0
    private var retryAt = 0L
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

    private fun ask() {
        askedAt = SystemClock.elapsedRealtime()
        onBroken()
    }

    /** Still waiting for a keyframe: ask again, as the first request may have been dropped. */
    private fun askAgain() {
        if (surface != null && SystemClock.elapsedRealtime() - askedAt >= KEYFRAME_ASK_AGAIN_MS) ask()
    }

    fun setSurface(s: Surface?) {
        surface = s
        surfaceChanged = true
        if (s != null) ask()
    }

    /**
     * The page went away (`true`) or came back: away, nothing is decoded (the frames
     * still come from the computer); back, a keyframe is asked for at once.
     */
    fun hide(on: Boolean) {
        if (hidden == on) return
        hidden = on
        if (on) {
            queue.clear()
        } else {
            resync = true
            ask()
        }
    }

    fun frame(data: ByteArray, sps: ByteArray?, pps: ByteArray?, keyframe: Boolean) {
        if (!running || hidden) return
        // Far behind (the surface was away): start again from a keyframe.
        if (!queue.offer(Frame(data, sps, pps, keyframe))) {
            queue.clear()
            // The frames after refer to those thrown away.
            resync = true
            ask()
        }
    }

    private fun loop() {
        val info = MediaCodec.BufferInfo()
        while (running) {
            val frame = queue.poll(5, TimeUnit.MILLISECONDS)
            try {
                if (surfaceChanged) {
                    surfaceChanged = false
                    // Another surface may do where the last one failed.
                    failures = 0
                    retryAt = 0
                    release()
                }
                if (resync) {
                    resync = false
                    waitKeyframe = true
                }
                if (frame != null) decode(frame)
                drain(info)
            } catch (e: Exception) {
                Log.w(TAG, "decoder: $e")
                release()
                val pause = decoderPause(++failures)
                retryAt = SystemClock.elapsedRealtime() + pause
                if (pause == 0L) ask()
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
            if (SystemClock.elapsedRealtime() < retryAt) return
            if (!frame.keyframe) return askAgain()
            val (sps, pps) = sets ?: return
            val target = surface ?: return
            codec = create(sps, pps, target)
            waitKeyframe = false
        }
        if (waitKeyframe && !frame.keyframe) return askAgain()
        waitKeyframe = false
        val c = codec ?: return
        val index = c.dequeueInputBuffer(100_000)
        if (index < 0) {
            // The decoder holds on to everything: this frame is lost.
            waitKeyframe = true
            ask()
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
            failures = 0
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
        try {
            c.configure(format, target, null, 0)
            c.start()
        } catch (e: Exception) {
            // Not ours yet for [release]: the phone has only a few decoders.
            c.release()
            throw e
        }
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

private const val KEYFRAME_ASK_AGAIN_MS = 1500L

/** How long to wait before another decoder after `failures` errors in a row: the first two at once. */
internal fun decoderPause(failures: Int): Long =
    if (failures < 3) 0 else minOf(1000L shl minOf(failures - 3, 4), 10_000L)

/**
 * An alarm, a ringing phone or a call has the sound: the usages of what is playing on
 * the phone, and [AudioManager.getMode] (a phone call plays nothing an app can see).
 */
internal fun holdsSound(usages: List<Int>, mode: Int): Boolean =
    mode in listOf(
        AudioManager.MODE_RINGTONE, AudioManager.MODE_IN_CALL, AudioManager.MODE_IN_COMMUNICATION,
        AudioManager.MODE_CALL_SCREENING,
    ) || usages.any {
        it in listOf(
            AudioAttributes.USAGE_ALARM, AudioAttributes.USAGE_NOTIFICATION_RINGTONE,
            AudioAttributes.USAGE_VOICE_COMMUNICATION, AudioAttributes.USAGE_ASSISTANT,
        )
    }

/**
 * The computer's sound: 48 kHz stereo 16-bit samples, as they come, into an
 * AudioTrack (streaming, written without waiting: when it is full the samples are
 * dropped rather than letting a delay build up). Played with the phone's other sounds,
 * but silent during an alarm or a call ([holdsSound]), as on the iPhone. Not with the
 * audio focus: asking for it would stop or lower the phone's own music.
 */
class SoundPlayer {
    private var track: AudioTrack? = null
    @Volatile var muted = false
    private val lock = Any()

    private var packets = 0
    private var peak = 0
    private var since = System.nanoTime()

    private val manager = Nuvira.app.getSystemService(AudioManager::class.java)
    private val main = Handler(Looper.getMainLooper())
    /** What else is playing changed: an alarm begins or ends. */
    private val others = object : AudioManager.AudioPlaybackCallback() {
        override fun onPlaybackConfigChanged(configs: List<AudioPlaybackConfiguration>) = check(configs)
    }
    private var held = false
    private var checkedAt = 0L

    private fun check(configs: List<AudioPlaybackConfiguration>) {
        val now = holdsSound(configs.map { it.audioAttributes.usage }, manager.mode)
        synchronized(lock) {
            if (now == held) return
            held = now
            Log.i(TAG, "sound of the computer: ${if (now) "silent (an alarm or a call)" else "back"}")
            // What is still queued would be heard over the alarm, or late after it.
            if (now) track?.run { pause(); flush() } else track?.play()
        }
    }

    fun play(samples: ShortArray) {
        if (muted) return
        // A call changes the mode, not always what is playing: looked at once a second.
        val now = System.nanoTime()
        if (now - checkedAt > 1_000_000_000L) {
            checkedAt = now
            check(manager.activePlaybackConfigurations)
        }
        synchronized(lock) {
            if (held) return
            val t = track ?: create().also { track = it } ?: return
            t.write(samples, 0, samples.size, AudioTrack.WRITE_NON_BLOCKING)
            // For the log (and the tests): how much and how loud, every 5 s.
            packets++
            for (v in samples) peak = maxOf(peak, kotlin.math.abs(v.toInt()))
            if (System.nanoTime() - since > 5_000_000_000L) {
                Log.i(TAG, "sound of the computer: $packets packets, peak $peak")
                packets = 0
                peak = 0
                since = System.nanoTime()
            }
        }
    }

    fun stop() {
        manager.unregisterAudioPlaybackCallback(others)
        synchronized(lock) {
            track?.let {
                try {
                    it.stop()
                } catch (_: Exception) {
                }
                it.release()
            }
            track = null
        }
    }

    private fun create(): AudioTrack? = try {
        val format = AudioFormat.Builder().setSampleRate(48_000).setEncoding(AudioFormat.ENCODING_PCM_16BIT)
            .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO).build()
        val min = AudioTrack.getMinBufferSize(48_000, AudioFormat.CHANNEL_OUT_STEREO, AudioFormat.ENCODING_PCM_16BIT)
        // About 200 ms: room for the network's jitter, not more delay than that.
        val size = maxOf(min * 2, 48_000 * 2 * 2 / 5)
        AudioTrack.Builder()
            .setAudioAttributes(
                AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_MEDIA)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC).build(),
            )
            .setAudioFormat(format).setBufferSizeInBytes(size).setTransferMode(AudioTrack.MODE_STREAM).build()
            .also {
                it.play()
                manager.registerAudioPlaybackCallback(others, main)
                Log.i(TAG, "sound of the computer: AudioTrack of $size bytes")
            }
    } catch (e: Exception) {
        Log.w(TAG, "no AudioTrack: $e")
        null
    }
}
