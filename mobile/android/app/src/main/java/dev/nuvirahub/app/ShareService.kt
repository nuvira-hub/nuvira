// This phone seen (and controlled) by a technician: the foreground service that holds
// the screen capture (MediaProjection), the H.264 encoder (MediaCodec fed by a virtual
// display) and the share in the Rust core (Native.share*, client/mobile/src/share.rs).
// The core's events change ShareState, which the Share tab shows; the technician's
// keyboard and mouse go to ControlService, the accessibility service.

package dev.nuvirahub.app

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.util.DisplayMetrics
import android.util.Log
import android.view.Display
import android.view.Surface
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import org.json.JSONObject
import kotlin.concurrent.thread
import kotlin.math.max
import kotlin.math.roundToInt

/** What the Share tab shows; changed on the main thread only. */
object ShareState {
    enum class Phase { IDLE, OFFLINE, WAITING, CONNECTED, LOCKED }

    var phase by mutableStateOf(Phase.IDLE)
    /** The technician watching (CONNECTED). */
    var viewer by mutableStateOf("")
    /** This phone's ID on the server, once known. */
    var id by mutableStateOf<String?>(null)
    /** Counts the changes of server in the settings: the ID is asked again at each. */
    var serverChanges by mutableIntStateOf(0)
    /** NuviraHub's accessibility service is on (Android's settings). */
    var service by mutableStateOf(false)
    /** A technician is connected: the screen is kept on (ShareService.keepAwake). */
    var awake = false

    /**
     * The person allows control in the app. Turning control off here only pauses it:
     * the accessibility service stays on, so turning it back on is one tap, without
     * Android's accessibility menus (as other remote-support apps do).
     */
    var allowed by mutableStateOf(Nuvira.prefs.getBoolean("controlAllowed", true))
        private set

    fun allow(on: Boolean) {
        allowed = on
        Nuvira.prefs.edit().putBoolean("controlAllowed", on).apply()
        if (!on) ControlService.instance?.reset()
        ShareService.running?.updateControl()
    }

    /** The technician may control the phone: the service is on and the person allows it. */
    val control: Boolean get() = service && allowed
    /** Why the server cannot be reached while sharing (OFFLINE): a text key such as "@net.offline". */
    var offlineReason by mutableStateOf("")
    /** Why the last share stopped by itself (the phone locked...), shown once. */
    var stopped by mutableStateOf<String?>(null)
    val chat = mutableStateListOf<ShareChatLine>()

    val sharing: Boolean get() = phase != Phase.IDLE && phase != Phase.LOCKED

    /**
     * The password to give the technician: for one share, as on the iPhone. The share
     * marks it as used, so there is a new one also after the system killed the app.
     */
    val password: String
        get() {
            val kept = Nuvira.prefs.getString("sharePassword", null)
            val used = Nuvira.prefs.getBoolean("sharePasswordUsed", false)
            return if (kept == null || (used && ShareService.running == null)) newPassword() else kept
        }

    fun newPassword(): String = Native.randomPassword().also {
        Nuvira.prefs.edit().putString("sharePassword", it).putBoolean("sharePasswordUsed", false).apply()
    }

    /** A share started with it (written at once: the app may be killed). */
    fun passwordUsed() {
        Nuvira.prefs.edit().putBoolean("sharePasswordUsed", true).commit()
    }
}

data class ShareChatLine(val text: String, val fromTechnician: Boolean)

/** Implemented by the service; the core calls it from its own threads. */
interface ShareListener {
    fun onEvent(json: String)
}

class ShareService : Service(), ShareListener {
    companion object {
        private const val TAG = "NuviraShare"
        private const val ACTION_START = "dev.nuvirahub.app.SHARE_START"
        private const val ACTION_STOP = "dev.nuvirahub.app.SHARE_STOP"
        private const val EXTRA_CODE = "code"
        private const val EXTRA_DATA = "data"
        private const val CHANNEL = "share"
        private const val NOTIFICATION = 1
        /** The longer side of the picture sent: phones' screens are taller than needed. */
        private const val MAX_LONG_SIDE = 1600

        /** The share in progress, if any (main thread). */
        var running: ShareService? = null
            private set

        /** Starts sharing with the consent the system's screen capture dialog gave. */
        fun start(context: Context, resultCode: Int, data: Intent) {
            val intent = Intent(context, ShareService::class.java).setAction(ACTION_START)
                .putExtra(EXTRA_CODE, resultCode).putExtra(EXTRA_DATA, data)
            context.startForegroundService(intent)
        }
    }

    private val main = Handler(Looper.getMainLooper())
    private var handle = 0L
    private var projection: MediaProjection? = null
    private var display: VirtualDisplay? = null
    private var encoder: Encoder? = null
    private var size = CaptureSize(0, 0, 0)
    private var stopping = false

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> stopShare(null)
            ACTION_START -> if (handle == 0L && !stopping) begin(intent)
        }
        return START_NOT_STICKY
    }

    private fun begin(intent: Intent) {
        // In the foreground before the capture starts (Android 14 wants it so).
        val notification = notification()
        if (Build.VERSION.SDK_INT >= 29) {
            startForeground(NOTIFICATION, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION)
        } else {
            startForeground(NOTIFICATION, notification)
        }
        val code = intent.getIntExtra(EXTRA_CODE, 0)
        val data: Intent? = if (Build.VERSION.SDK_INT >= 33) {
            intent.getParcelableExtra(EXTRA_DATA, Intent::class.java)
        } else {
            @Suppress("DEPRECATION") intent.getParcelableExtra(EXTRA_DATA)
        }
        val manager = getSystemService(MediaProjectionManager::class.java)
        val projection = data?.let { runCatching { manager.getMediaProjection(code, it) }.getOrNull() }
        if (projection == null) {
            stopShare(null)
            return
        }
        this.projection = projection
        projection.registerCallback(object : MediaProjection.Callback() {
            // The person stopped it from the status bar, or the phone locked (Android 15+).
            override fun onStop() {
                main.post { stopShare("mobile.share_stopped") }
            }
        }, main)
        size = captureSize()
        // One virtual display per consent (Android 14): made now, without a picture;
        // the encoder's surface goes in while a technician watches.
        display = projection.createVirtualDisplay(
            "NuviraHub", size.width, size.height, size.dpi,
            DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR, null, null, main,
        )
        getSystemService(DisplayManager::class.java).registerDisplayListener(displays, main)
        handle = Native.shareStart(Nuvira.server, Nuvira.deviceName, ShareState.password, this)
        if (handle == 0L) {
            stopShare(null)
            return
        }
        running = this
        ShareState.passwordUsed()
        ShareState.stopped = null
        ShareState.chat.clear()
        ShareState.phase = ShareState.Phase.OFFLINE
        updateControl()
        refreshNotification()
        Log.i(TAG, "sharing ${size.width}x${size.height}")
    }

    /** Tells the core whether the phone may be controlled (the accessibility service is on). */
    fun updateControl() {
        if (handle != 0L) Native.shareControl(handle, ShareState.control)
    }

    fun sendChat(text: String) {
        val message = text.trim()
        if (handle == 0L || message.isEmpty()) return
        Native.shareChat(handle, message)
        ShareState.chat.add(ShareChatLine(message, fromTechnician = false))
    }

    /** The person at the phone ends the session; sharing goes on. */
    fun endSession() {
        if (handle != 0L) Native.shareEndSession(handle)
    }

    /**
     * The screen kept on while a technician is connected, also in other apps: the screen
     * turning off locks the phone, and Android then stops the capture (the session was
     * lost as soon as the technician left NuviraHub, 2026-12-25). As TeamViewer and
     * AnyDesk do; only the screen's timeout, the person can still lock it. Through the
     * accessibility service's window (ControlService.keepScreenOn): a screen wake lock
     * made ColorOS kill the app in the background ("WakeLockCheck", o-kill, realme
     * 2026-12-25), the session with it. Without the service (view only) nothing keeps it.
     */
    private fun keepAwake(on: Boolean) {
        ShareState.awake = on
        ControlService.instance?.keepScreenOn(on)
    }

    /** Stops everything; `reason`: a text key to show (the share stopped by itself). */
    fun stopShare(reason: String?) {
        if (stopping) return
        stopping = true
        keepAwake(false)
        running = null
        getSystemService(DisplayManager::class.java).unregisterDisplayListener(displays)
        encoder?.release()
        encoder = null
        display?.release()
        display = null
        projection?.stop()
        projection = null
        val old = handle
        handle = 0L
        // Before the phase: the Share tab reads it when the share ends.
        if (old != 0L) ShareState.newPassword()
        ControlService.instance?.reset()
        if (ShareState.phase != ShareState.Phase.LOCKED) ShareState.phase = ShareState.Phase.IDLE
        if (reason != null) ShareState.stopped = L10n.t(reason)
        // The technician gets the close with its reason: up to a few seconds, off the main thread.
        if (old != 0L) thread(name = "nuvira-share-stop") { Native.shareStop(old) }
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    override fun onDestroy() {
        stopShare(null)
        super.onDestroy()
    }

    // The core's events, from its threads.
    override fun onEvent(json: String) {
        val event = try { JSONObject(json) } catch (e: Exception) { return }
        when (event.optString("type")) {
            // Input goes straight to the accessibility service, in order.
            "pointer", "button", "wheel", "key", "text" -> main.post { ControlService.instance?.input(event) }
            else -> main.post { handle(event) }
        }
    }

    private fun handle(event: JSONObject) {
        if (handle == 0L) return
        when (event.optString("type")) {
            "online" -> {
                ShareState.id = event.optString("id").ifEmpty { null }
                ShareState.offlineReason = ""
                // The server cannot change while sharing: the share's is the one set.
                if (ShareState.id != null) Nuvira.idServer = Nuvira.server
                if (ShareState.phase != ShareState.Phase.CONNECTED) ShareState.phase = ShareState.Phase.WAITING
            }
            "offline" -> if (ShareState.phase != ShareState.Phase.CONNECTED) {
                ShareState.phase = ShareState.Phase.OFFLINE
                ShareState.offlineReason = event.optString("reason")
            }
            "connected" -> {
                ShareState.viewer = event.optString("viewer")
                ShareState.chat.clear()
                ShareState.phase = ShareState.Phase.CONNECTED
                startEncoder()
                keepAwake(true)
            }
            "ended" -> {
                keepAwake(false)
                stopEncoder()
                ControlService.instance?.reset()
                ShareState.phase = ShareState.Phase.WAITING
            }
            "keyframe" -> encoder?.let { e ->
                e.keyframe()
                // A still screen gives the encoder no picture to make it from (and not
                // every encoder repeats the last one): the display draws again.
                display?.surface = null
                display?.surface = e.surface
            }
            "chat" -> ShareState.chat.add(ShareChatLine(event.optString("text"), fromTechnician = true))
            "locked" -> {
                // Too many wrong passwords: this share takes no one any more.
                ShareState.phase = ShareState.Phase.LOCKED
                stopShare(null)
                return
            }
        }
        refreshNotification()
    }

    private fun startEncoder() {
        if (encoder != null) return
        val made = try {
            Encoder(size.width, size.height, handle)
        } catch (e: Exception) {
            Log.w(TAG, "encoder: $e")
            endSession()
            return
        }
        encoder = made
        display?.surface = made.surface
        Log.i(TAG, "encoder ${made.name} ${size.width}x${size.height}")
    }

    private fun stopEncoder() {
        display?.surface = null
        encoder?.release()
        encoder = null
    }

    /** Turned: the display follows, and the encoder is made again at the new size. */
    private val displays = object : DisplayManager.DisplayListener {
        override fun onDisplayAdded(id: Int) {}
        override fun onDisplayRemoved(id: Int) {}
        override fun onDisplayChanged(id: Int) {
            if (id != Display.DEFAULT_DISPLAY || display == null) return
            val now = captureSize()
            if (now == size) return
            size = now
            Log.i(TAG, "screen now ${now.width}x${now.height}")
            val watching = encoder != null
            stopEncoder()
            display?.resize(now.width, now.height, now.dpi)
            if (watching) startEncoder()
        }
    }

    private fun captureSize(): CaptureSize {
        val metrics = DisplayMetrics()
        @Suppress("DEPRECATION")
        getSystemService(DisplayManager::class.java).getDisplay(Display.DEFAULT_DISPLAY).getRealMetrics(metrics)
        return CaptureSize.fit(metrics.widthPixels, metrics.heightPixels, metrics.densityDpi, MAX_LONG_SIDE)
    }

    private fun notification(): Notification {
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(
            NotificationChannel(CHANNEL, L10n.t("mobile.notification_channel"), NotificationManager.IMPORTANCE_LOW),
        )
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE,
        )
        val stop = PendingIntent.getService(
            this, 1, Intent(this, ShareService::class.java).setAction(ACTION_STOP), PendingIntent.FLAG_IMMUTABLE,
        )
        return Notification.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_share_notification)
            .setContentTitle("NuviraHub")
            .setContentText(statusText())
            .setContentIntent(open)
            .setOngoing(true)
            .addAction(Notification.Action.Builder(null, L10n.t("mobile.stop_sharing"), stop).build())
            .build()
    }

    private fun refreshNotification() {
        if (handle == 0L) return
        getSystemService(NotificationManager::class.java).notify(NOTIFICATION, notification())
    }
}

/** The status line of the Share tab and of the notification. */
fun statusText(): String = when (ShareState.phase) {
    ShareState.Phase.IDLE -> L10n.t("mobile.status_idle")
    // With what to check (no network, server not found...): only a mapped text, never the raw error.
    ShareState.Phase.OFFLINE -> L10n.t("mobile.status_offline") +
        ShareState.offlineReason.takeIf { it.startsWith("@") }?.let { "\n" + L10n.t(it) }.orEmpty()
    ShareState.Phase.WAITING -> L10n.t("mobile.status_waiting")
    ShareState.Phase.CONNECTED -> L10n.t(
        if (ShareState.control) "mobile.status_controlled" else "mobile.status_connected",
        "viewer" to ShareState.viewer,
    )
    ShareState.Phase.LOCKED -> L10n.t("mobile.locked")
}

/** The picture sent: the screen scaled to at most `maxLong` on its longer side, even sizes. */
data class CaptureSize(val width: Int, val height: Int, val dpi: Int) {
    companion object {
        fun fit(width: Int, height: Int, dpi: Int, maxLong: Int): CaptureSize {
            val scale = minOf(1.0, maxLong.toDouble() / max(width, height))
            fun even(v: Int) = max(2, (v * scale).roundToInt() / 2 * 2)
            return CaptureSize(even(width), even(height), max(1, (dpi * scale).roundToInt()))
        }
    }
}

/**
 * H.264 from a surface (the virtual display draws into it): frames to the core as
 * they come, in Annex B; SPS and PPS (the codec config) apart, put before keyframes
 * by the core. No B-frames; keyframes when the core asks (new viewer, frame lost).
 */
private class Encoder(private val width: Int, private val height: Int, private val handle: Long) {
    private val codec = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
    val name: String get() = codec.name
    val surface: Surface
    @Volatile private var running = true
    /** Held during the calls to the core: after [release] none is made with the handle, freed then. */
    private val core = Any()
    private val output: Thread

    init {
        val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height).apply {
            setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
            // About 0.1 bit per pixel at 30 fps: text stays sharp, 3-4 Mbit/s at most.
            setInteger(MediaFormat.KEY_BIT_RATE, (width * height * 3).coerceIn(1_000_000, 4_000_000))
            setInteger(MediaFormat.KEY_BITRATE_MODE, MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR)
            setInteger(MediaFormat.KEY_FRAME_RATE, 30)
            // Keyframes are asked for when needed; a long interval otherwise.
            setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 10)
            // A still screen gives no new pictures: repeat the last one, so that a
            // keyframe asked for comes anyway.
            setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 250_000L)
            setInteger(MediaFormat.KEY_PRIORITY, 0)
            if (Build.VERSION.SDK_INT >= 29) {
                setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
                setFloat(MediaFormat.KEY_MAX_FPS_TO_ENCODER, 30f)
            }
            if (Build.VERSION.SDK_INT >= 30) setInteger(MediaFormat.KEY_LATENCY, 1)
        }
        var input: Surface? = null
        try {
            codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            input = codec.createInputSurface()
            codec.start()
        } catch (e: Exception) {
            // No encoder made: nobody else would release it.
            codec.release()
            input?.release()
            throw e
        }
        surface = input
        output = thread(name = "nuvira-encoder") { drain() }
    }

    private fun drain() {
        val info = MediaCodec.BufferInfo()
        while (running) {
            val index = try {
                codec.dequeueOutputBuffer(info, 100_000)
            } catch (e: IllegalStateException) {
                break
            }
            if (index < 0) continue
            try {
                val buffer = codec.getOutputBuffer(index)
                if (buffer != null && info.size > 0) synchronized(core) {
                    if (!running) return
                    if (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0) {
                        val config = ByteArray(info.size)
                        buffer.position(info.offset)
                        buffer.get(config)
                        Native.shareConfig(handle, config)
                    } else {
                        // The picture's time is the display's (monotonic clock): how
                        // long ago it was taken, and from that the wall clock time.
                        val ago = (System.nanoTime() / 1000 - info.presentationTimeUs).coerceIn(0, 5_000_000)
                        Native.shareFrame(
                            handle, buffer, info.offset, info.size,
                            info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0,
                            width, height, System.currentTimeMillis() * 1000 - ago, ago.toInt(),
                        )
                    }
                }
                codec.releaseOutputBuffer(index, false)
            } catch (e: IllegalStateException) {
                break
            }
        }
    }

    fun keyframe() {
        try {
            codec.setParameters(Bundle().apply { putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0) })
        } catch (e: IllegalStateException) {
        }
    }

    fun release() {
        synchronized(core) { running = false }
        output.join(500)
        try { codec.stop() } catch (e: Exception) {}
        codec.release()
        surface.release()
    }
}
