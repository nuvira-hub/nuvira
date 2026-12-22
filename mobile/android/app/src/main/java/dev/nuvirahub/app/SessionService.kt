// A session kept open while the app is in the background: the person switched to
// another app for a moment (a code in a message, a password manager) and comes back
// to the computer's screen. As TeamViewer and AnyDesk do: a notification says the
// session is still open ("tap to return", "End"), and after 5 minutes away it ends by
// itself, the computer being told. Android may stop a background app at any time;
// this foreground service is what keeps the process and the connection alive.
//
// The session belongs to [SessionHolder], not to the page: when Android destroys the
// page in the background, the page made again takes the same session back.

package dev.nuvirahub.app

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.util.Log

/** The session in progress, whoever shows it (main thread only). */
object SessionHolder {
    var session: ViewerSession? = null
        private set
    /** The password typed and whether to remember it, for when the session ends. */
    var password = ""
        private set
    var remember = false
        private set
    /** The page is away (another app in front) and the service keeps the session. */
    var background = false

    /** The page's way to close itself when the session ended while it was away. */
    var onEndedAway: ((String) -> Unit)? = null

    fun hold(session: ViewerSession, password: String, remember: Boolean) {
        this.session?.takeIf { it !== session }?.stop()
        this.session = session
        this.password = password
        this.remember = remember
        background = false
    }

    /** The session that can be shown again (not ended). */
    fun alive(): ViewerSession? = session?.takeIf { it.phase !is Phase.Ended }

    fun release(session: ViewerSession) {
        if (this.session !== session) return
        this.session = null
        password = ""
        background = false
        onEndedAway = null
    }
}

class SessionService : Service() {
    companion object {
        private const val TAG = "NuviraHub"
        private const val ACTION_KEEP = "dev.nuvirahub.app.SESSION_KEEP"
        private const val ACTION_END = "dev.nuvirahub.app.SESSION_END"
        private const val CHANNEL = "session"
        private const val NOTIFICATION = 2
        /** Extra of the page's intent: back from the notification, the running session. */
        const val EXTRA_RESUME = "resume"

        /** How long a session stays open in the background. */
        const val BACKGROUND_LIMIT_MS = 5 * 60_000L

        /** The service in front (main thread). */
        private var instance: SessionService? = null

        /**
         * The page went away: the session is kept in the foreground service. False when
         * Android refused to start it (the session must end then, as before).
         */
        fun keep(context: Context): Boolean = try {
            context.startForegroundService(Intent(context, SessionService::class.java).setAction(ACTION_KEEP))
            true
        } catch (e: Exception) {
            // ForegroundServiceStartNotAllowedException (Android 12+) and the like.
            Log.w(TAG, "session not kept in the background: $e")
            false
        }

        /** The page is in front again (or closed): no more notification. */
        fun release() {
            instance?.done()
        }
    }

    private val main = Handler(Looper.getMainLooper())
    private var since = 0L

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        instance = this
        when (intent?.action) {
            ACTION_END -> {
                Log.i(TAG, "session ended from the notification")
                SessionHolder.session?.stop()
                watch.run()
            }
            else -> {
                // Called with startForegroundService: in the foreground at once, even when
                // the page came back meanwhile (then it goes right away).
                val session = SessionHolder.alive()
                since = System.currentTimeMillis()
                val notification = notification(session?.agent.orEmpty().ifEmpty { Nuvira.grouped(session?.target.orEmpty()) })
                if (Build.VERSION.SDK_INT >= 34) {
                    startForeground(NOTIFICATION, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
                } else {
                    startForeground(NOTIFICATION, notification)
                }
                if (session == null || !SessionHolder.background) {
                    done()
                } else {
                    Log.i(TAG, "session kept in the background (at most ${BACKGROUND_LIMIT_MS / 1000} s)")
                    main.removeCallbacks(timeout)
                    main.postDelayed(timeout, BACKGROUND_LIMIT_MS)
                    main.removeCallbacks(watch)
                    main.postDelayed(watch, 500)
                }
            }
        }
        return START_NOT_STICKY
    }

    /** Too long away: the session ends, the computer is told; the page says why on return. */
    private val timeout = Runnable {
        Log.i(TAG, "session ended: ${BACKGROUND_LIMIT_MS / 1000} s in the background")
        SessionHolder.session?.stop("@mobile.background_ended")
        watch.run()
    }

    /** The session ended while away (the computer, the network, the notification, the time). */
    private val watch: Runnable = object : Runnable {
        override fun run() {
            val session = SessionHolder.session
            val phase = session?.phase
            if (session == null || phase is Phase.Ended) {
                val reason = (phase as? Phase.Ended)?.reason.orEmpty()
                Log.i(TAG, "session over while in the background ($reason)")
                SessionHolder.onEndedAway?.invoke(reason)
                done()
                return
            }
            if (!SessionHolder.background) {
                done()
                return
            }
            main.postDelayed(this, 500)
        }
    }

    /** The app was swiped away from the recent apps: the session ends, the computer is told. */
    override fun onTaskRemoved(rootIntent: Intent?) {
        Log.i(TAG, "app removed from the recent apps: session ended")
        SessionHolder.session?.stop()
        done()
        super.onTaskRemoved(rootIntent)
    }

    private fun done() {
        main.removeCallbacks(timeout)
        main.removeCallbacks(watch)
        if (instance === this) instance = null
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    override fun onDestroy() {
        main.removeCallbacks(timeout)
        main.removeCallbacks(watch)
        if (instance === this) instance = null
        super.onDestroy()
    }

    private fun notification(agent: String): Notification {
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(
            NotificationChannel(CHANNEL, L10n.t("mobile.session_channel"), NotificationManager.IMPORTANCE_LOW),
        )
        val back = PendingIntent.getActivity(
            this, 10,
            Intent(this, SessionActivity::class.java).putExtra(EXTRA_RESUME, true)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val end = PendingIntent.getService(
            this, 11, Intent(this, SessionService::class.java).setAction(ACTION_END),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        return Notification.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_share_notification)
            .setContentTitle(L10n.t("mobile.session_background", "agent" to agent))
            .setContentText(L10n.t("mobile.session_background_hint"))
            .setStyle(Notification.BigTextStyle().bigText(L10n.t("mobile.session_background_hint")))
            .setContentIntent(back)
            .setOngoing(true)
            .setCategory(Notification.CATEGORY_SERVICE)
            // The time left, counting down.
            .setWhen(since + BACKGROUND_LIMIT_MS)
            .setShowWhen(true)
            .setUsesChronometer(true)
            .setChronometerCountDown(true)
            .addAction(Notification.Action.Builder(null, L10n.t("mobile.end_session"), end).build())
            .build()
    }
}
