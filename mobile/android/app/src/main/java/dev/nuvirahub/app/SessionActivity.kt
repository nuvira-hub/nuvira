// The session page: the computer's screen with a small bar (keyboard, menu, close),
// and what comes before it (connecting, the person's consent, the two-factor code).
// Going to another app keeps the session for up to 5 minutes (SessionService, with
// its notification: tap to return, End), as TeamViewer and AnyDesk do; a connection
// lost meanwhile (some phones cut the network of background apps) is reopened with
// the computer's token (view.rs). The menu (⋮): modes, view (fit or 1:1), screens, Ctrl+Alt+Del, text to
// the computer's clipboard, files both ways, screenshot, picture quality and
// resolution, privacy mode, the computer's sound, restart, chat, statistics.

package dev.nuvirahub.app

import android.content.Context
import android.content.Intent
import android.os.Bundle
import android.util.Log
import android.view.WindowManager
import androidx.activity.ComponentActivity
import kotlin.math.roundToInt
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Check
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import kotlinx.coroutines.delay

/** How the last session ended, for the page that started it. */
object SessionOutcome {
    /** A text to show ("session ended"), once. */
    var message: String? = null

    /** A session reached a computer: the lists may have changed. */
    var reached = false
}

class SessionActivity : ComponentActivity() {
    /** Internal for the automatic tests (src/androidTest), which look at it and send files through it. */
    internal lateinit var session: ViewerSession
    private var remember = false
    private var password = ""
    private var closed = false
    /** The file picker of the menu is open: this page is behind it, the session goes on. */
    var picking = false

    companion object {
        fun start(context: Context, target: String, password: String, remember: Boolean) {
            context.startActivity(
                Intent(context, SessionActivity::class.java)
                    .putExtra("target", target).putExtra("password", password).putExtra("remember", remember),
            )
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        L10n.refresh(applicationContext)
        val target = intent.getStringExtra("target").orEmpty()
        val running = SessionHolder.alive()
        val resume = savedInstanceState != null || intent.getBooleanExtra(SessionService.EXTRA_RESUME, false)
        if (running != null && resume) {
            // Made again by the system while the app was in the background, or opened
            // from the notification: the session that goes on.
            session = running
            password = SessionHolder.password
            remember = SessionHolder.remember
        } else if (resume || target.isEmpty()) {
            // Started again by the system after the app was gone: no session to show.
            finish()
            return
        } else {
            password = intent.getStringExtra("password").orEmpty()
            remember = intent.getBooleanExtra("remember", false)
            session = ViewerSession(target)
            SessionHolder.hold(session, password, remember)
            // Copies of the files sent or received by the last sessions.
            SessionFiles.clear(this)
            session.start(password)
        }
        SessionHolder.onEndedAway = { reason -> close(reason) }
        enableEdgeToEdge()
        setContent {
            MaterialTheme(colorScheme = darkColorScheme()) {
                SessionPage(session) { reason -> close(reason) }
            }
        }
    }

    /** The session is over: why ('@' key or text, empty when the phone ended it). */
    private fun close(reason: String) {
        if (closed) return
        closed = true
        SessionHolder.release(session)
        SessionService.release()
        if (session.reached) {
            Recents.add(session.target, session.agent)
            if (remember) Passwords.set(password, session.target, Nuvira.server)
            SessionOutcome.reached = true
        }
        if (reason.isNotEmpty()) {
            val text = L10n.reason(reason)
            SessionOutcome.message = if (session.reached || reason == "@mobile.connect_failed") text else L10n.t("mobile.connect_failed_reason", "reason" to text)
        }
        finish()
    }

    fun immersive(on: Boolean) {
        val controller = WindowCompat.getInsetsController(window, window.decorView)
        if (on) {
            controller.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            controller.hide(WindowInsetsCompat.Type.systemBars())
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        } else {
            controller.show(WindowInsetsCompat.Type.systemBars())
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        }
    }

    /** Opened again from the notification while this page still exists. */
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
    }

    override fun onStart() {
        super.onStart()
        if (!::session.isInitialized || closed) return
        val wasAway = SessionHolder.background
        SessionHolder.background = false
        SessionService.release()
        // Ended while away (the computer, the 5 minutes, End in the notification): why.
        val phase = session.phase
        if (phase is Phase.Ended) {
            close(phase.reason)
            return
        }
        if (wasAway) {
            Log.i("NuviraHub", "back in front: the session goes on")
            session.away(false)
            session.decoder.hide(false)
        }
    }

    // In the background Android may stop the app at any time: the session is kept by a
    // foreground service with its notification, for at most 5 minutes; the picture is
    // not decoded meanwhile. The file picker of the menu keeps it as before.
    override fun onStop() {
        super.onStop()
        if (!::session.isInitialized || isChangingConfigurations || picking || closed) return
        if (session.phase is Phase.Ended) return
        SessionHolder.background = true
        if (SessionService.keep(this)) {
            Log.i("NuviraHub", "in the background: the session is kept")
            session.away(true)
            session.decoder.hide(true)
        } else {
            // Android refused the service: the session ends now, the computer is told.
            SessionHolder.background = false
            session.stop()
            close("")
        }
    }

    override fun onDestroy() {
        super.onDestroy()
        if (!::session.isInitialized) return
        // Destroyed by the system while the service keeps the session: the page made
        // again takes it back. Otherwise the session ends with its page.
        if (!closed && !isChangingConfigurations && SessionHolder.background && SessionHolder.session === session) return
        if (!isChangingConfigurations) {
            session.stop()
            SessionHolder.release(session)
        }
    }
}

@Composable
private fun SessionPage(session: ViewerSession, close: (String) -> Unit) {
    val controls = remember { ScreenControls() }
    // The screen view: the key bar's keys go through it, with the modifiers held.
    val screen = remember { arrayOfNulls<RemoteScreenView>(1) }
    val activity = androidx.activity.compose.LocalActivity.current as SessionActivity
    var confirmClose by remember { mutableStateOf(false) }
    val phase = session.phase

    var oneToOne by remember { mutableStateOf(false) }
    LaunchedEffect(phase) {
        if (phase is Phase.Ended) close(phase.reason)
        activity.immersive(phase == Phase.Connected)
    }
    val context = androidx.compose.ui.platform.LocalContext.current
    // The notification of a session kept in the background (Android 13+): asked once,
    // when a session first reaches a computer (as for the share).
    val notifications = androidx.activity.compose.rememberLauncherForActivityResult(
        androidx.activity.result.contract.ActivityResultContracts.RequestPermission(),
    ) {}
    LaunchedEffect(phase == Phase.Connected) {
        if (phase != Phase.Connected || android.os.Build.VERSION.SDK_INT < 33) return@LaunchedEffect
        if (Nuvira.prefs.getBoolean("notificationsAsked", false)) return@LaunchedEffect
        if (androidx.core.content.ContextCompat.checkSelfPermission(context, android.Manifest.permission.POST_NOTIFICATIONS) ==
            android.content.pm.PackageManager.PERMISSION_GRANTED
        ) return@LaunchedEffect
        Nuvira.prefs.edit().putBoolean("notificationsAsked", true).apply()
        notifications.launch(android.Manifest.permission.POST_NOTIFICATIONS)
    }
    // Text copied on the computer: on this phone's clipboard (the app is in front).
    LaunchedEffect(session.remoteClipboard) {
        val text = session.remoteClipboard ?: return@LaunchedEffect
        session.remoteClipboard = null
        val clip = android.content.ClipData.newPlainText("NuviraHub", text)
        if (!setClipboard(context, clip, text.length)) {
            session.notice = L10n.t("mobile.clipboard_too_large")
        } else if (android.os.Build.VERSION.SDK_INT < 33) {
            // Android 13 and later say it themselves.
            session.notice = L10n.t("mobile.clipboard_received")
        }
    }
    // Downloads finished: into the phone's Downloads.
    LaunchedEffect(session.downloaded.size) {
        while (session.downloaded.isNotEmpty()) {
            val (transfer, file) = session.downloaded.removeAt(0)
            SessionFiles.receive(context.applicationContext, session, java.io.File(file), transfer.name)
        }
    }
    val pick = androidx.activity.compose.rememberLauncherForActivityResult(
        androidx.activity.result.contract.ActivityResultContracts.OpenMultipleDocuments(),
    ) { uris ->
        activity.picking = false
        SessionFiles.send(context, session, uris)
    }
    BackHandler {
        if (phase == Phase.Connected) confirmClose = true else session.stop()
    }

    val imeBottom = WindowInsets.ime.getBottom(LocalDensity.current)
    // Closed by the system (its own key, back): the bar's button off.
    var imeSeen by remember { mutableStateOf(false) }
    LaunchedEffect(imeBottom) {
        if (imeBottom > 0) imeSeen = true else if (imeSeen) {
            imeSeen = false
            controls.keyboard = false
        }
    }

    // Adapted to this phone: again when the screen turns (the view's size changes).
    val configuration = androidx.compose.ui.platform.LocalConfiguration.current
    LaunchedEffect(configuration.screenWidthDp, configuration.screenHeightDp) {
        if (!session.adapted) return@LaunchedEffect
        delay(600)
        val v = screen[0] ?: return@LaunchedEffect
        if (session.adapted && v.width > 0 && v.height > 0) session.setResolution(v.width, v.height)
    }

    Box(Modifier.fillMaxSize().background(Color.Black)) {
        AndroidView(
            factory = {
                RemoteScreenView(it, session, controls).also { v ->
                    screen[0] = v
                    // Reopened after a loss: fitted to this phone again if it was.
                    session.adaptAgain = { if (v.width > 0 && v.height > 0) session.setResolution(v.width, v.height) }
                    v.onOneToOne = { on -> oneToOne = on }
                }
            },
            update = { view ->
                // Read here so the view follows them.
                session.width
                session.height
                controls.keyboard
                view.update(imeBottom)
            },
            modifier = Modifier.fillMaxSize(),
        )
        if (phase == Phase.Connected && session.remoteOS in REMOTE_PHONES) {
            // A phone on a phone looks like this one: a thin frame says it is the other.
            Box(Modifier.fillMaxSize().border(REMOTE_FRAME_WIDTH, RemoteFrame))
        }
        if (phase == Phase.Connected) {
            val actions = MenuActions(
                oneToOne = oneToOne,
                showOneToOne = { screen[0]?.showOneToOne(it) },
                sendFiles = {
                    activity.picking = true
                    pick.launch(arrayOf("*/*"))
                },
                screenshot = {
                    val bitmap = screen[0]?.snapshot()
                    session.notice = if (bitmap == null) L10n.t("mobile.screenshot_failed", "reason" to "-")
                    else SessionFiles.saveScreenshot(context, bitmap, session.agent)
                },
                adapt = { on ->
                    val v = screen[0]
                    if (on && v != null) session.setResolution(v.width, v.height) else session.setResolution(0, 0)
                },
            )
            Toolbar(session, controls, actions)
            Notices(session, Modifier.align(Alignment.BottomCenter).imePadding())
            if (controls.keyboard) {
                KeyBar(session, controls, { screen[0] }, Modifier.align(Alignment.BottomCenter).imePadding())
            }
        } else {
            Waiting(session)
        }
    }

    if (phase == Phase.Code) CodeDialog(session)
    if (session.chatOpen) ChatSheet(session)
    if (session.filesOpen) FilesSheet(session)
    session.restartOthers?.let { others -> RestartDialog(session, others) }
    if (confirmClose) {
        AlertDialog(
            onDismissRequest = { confirmClose = false },
            title = { Text(L10n.t("mobile.disconnect")) },
            text = { Text(session.agent.ifEmpty { Nuvira.grouped(session.target) }) },
            confirmButton = {
                TextButton(onClick = { confirmClose = false; session.stop() }) { Text(L10n.t("mobile.disconnect")) }
            },
            dismissButton = { TextButton(onClick = { confirmClose = false }) { Text(L10n.t("mobile.cancel")) } },
        )
    }
}

@Composable
private fun Waiting(session: ViewerSession) {
    Column(
        Modifier.fillMaxSize().safeDrawingPadding().padding(24.dp),
        verticalArrangement = Arrangement.spacedBy(18.dp, Alignment.CenterVertically),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        CircularProgressIndicator(color = Color.White)
        Text(
            when (session.phase) {
                Phase.Pending -> L10n.t("mobile.pending")
                Phase.Restarting -> L10n.t("mobile.restart_waiting", "agent" to session.agent)
                Phase.Reconnecting -> L10n.t("viewer.waiting_lost", "agent" to session.agent.ifEmpty { Nuvira.grouped(session.target) })
                else -> L10n.t("mobile.connecting")
            },
            color = Color.White, textAlign = TextAlign.Center,
        )
        Text(Nuvira.grouped(session.target), color = Color.Gray, fontFamily = FontFamily.Monospace)
        OutlinedButton(onClick = { session.stop() }) { Text(L10n.t("mobile.cancel"), color = Color.White) }
    }
}

/**
 * The session's buttons where the person left them (at first top centre, where title bars are usually empty):
 * dragged anywhere, also by the buttons, or folded into one button. It sat over the remote screen in landscape
 * (2026-12-20); place and folding are kept for the next sessions.
 */
@Composable
private fun Toolbar(session: ViewerSession, controls: ScreenControls, actions: MenuActions) {
    var menu by remember { mutableStateOf(false) }
    var screens by remember { mutableStateOf(false) }
    var picture by remember { mutableStateOf(false) }
    var textDialog by remember { mutableStateOf(false) }
    var showStats by remember { mutableStateOf(false) }
    val prefs = Nuvira.prefs
    // The gestures, at the start of each session until "Don't show again"; the menu opens them again.
    var showHelp by remember { mutableStateOf(!prefs.getBoolean(GESTURES_HIDDEN, false)) }
    // 0..1 of the room left around the bar.
    var barX by remember { mutableFloatStateOf(prefs.getFloat("session_bar_x", 0.5f)) }
    var barY by remember { mutableFloatStateOf(prefs.getFloat("session_bar_y", 0f)) }
    var folded by remember { mutableStateOf(prefs.getBoolean("session_bar_folded", false)) }
    var dragX by remember { mutableFloatStateOf(0f) }
    var dragY by remember { mutableFloatStateOf(0f) }
    var barSize by remember { mutableStateOf(IntSize.Zero) }
    BoxWithConstraints(Modifier.fillMaxSize().safeDrawingPadding().padding(4.dp)) {
        val roomX = (constraints.maxWidth - barSize.width).coerceAtLeast(0).toFloat()
        val roomY = (constraints.maxHeight - barSize.height).coerceAtLeast(0).toFloat()
        Column(
            Modifier
                .offset {
                    IntOffset(
                        (barX * roomX + dragX).coerceIn(0f, roomX).roundToInt(),
                        (barY * roomY + dragY).coerceIn(0f, roomY).roundToInt(),
                    )
                }
                .onSizeChanged { barSize = it }
                .pointerInput(roomX, roomY) {
                    detectDragGestures(
                        onDragEnd = {
                            if (roomX > 0f) barX = ((barX * roomX + dragX) / roomX).coerceIn(0f, 1f)
                            if (roomY > 0f) barY = ((barY * roomY + dragY) / roomY).coerceIn(0f, 1f)
                            dragX = 0f
                            dragY = 0f
                            prefs.edit().putFloat("session_bar_x", barX).putFloat("session_bar_y", barY).apply()
                        },
                        onDragCancel = { dragX = 0f; dragY = 0f },
                    ) { change, amount ->
                        change.consume()
                        dragX += amount.x
                        dragY += amount.y
                    }
                },
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            if (folded) {
                Surface(shape = RoundedCornerShape(50), color = Color.Black.copy(alpha = 0.55f), contentColor = Color.White) {
                    IconButton(onClick = { folded = false; prefs.edit().putBoolean("session_bar_folded", false).apply() }) {
                        Icon(AppIcons.Unfold, L10n.t("mobile.unfold_bar"))
                    }
                }
            } else {
                Surface(shape = RoundedCornerShape(50), color = Color.Black.copy(alpha = 0.55f), contentColor = Color.White) {
                    Row(Modifier.padding(horizontal = 6.dp)) {
                        IconButton(onClick = { controls.keyboard = !controls.keyboard }) {
                            Icon(AppIcons.Keyboard, L10n.t("mobile.keyboard"))
                        }
                        Box {
                            IconButton(onClick = { menu = true }) { Icon(Icons.Filled.MoreVert, L10n.t("mobile.more")) }
                            DropdownMenu(expanded = menu, onDismissRequest = { menu = false }) {
                                Choice(L10n.t("mobile.touch_mode"), !controls.pointerMode) { controls.setPointer(false); menu = false }
                                Choice(L10n.t("mobile.pointer_mode"), controls.pointerMode) { controls.setPointer(true); menu = false }
                                HorizontalDivider()
                                Choice(L10n.t("mobile.view_fit"), !actions.oneToOne) { menu = false; actions.showOneToOne(false) }
                                Choice(L10n.t("mobile.view_actual"), actions.oneToOne) { menu = false; actions.showOneToOne(true) }
                                HorizontalDivider()
                                if (session.displays.size > 1) {
                                    Item(L10n.t("mobile.screens")) { menu = false; screens = true }
                                }
                                if (session.secureAttention) {
                                    Item(L10n.t("mobile.ctrl_alt_del")) { menu = false; session.ctrlAltDel() }
                                }
                                if (session.allowed.clipboard) {
                                    Item(L10n.t("mobile.clipboard_send")) { menu = false; textDialog = true }
                                }
                                if (session.offers.files && session.allowed.files) {
                                    Item(L10n.t("mobile.send_files")) { menu = false; actions.sendFiles() }
                                    Item(L10n.t("mobile.get_files")) {
                                        menu = false
                                        if (session.folder == null) session.list("")
                                        session.filesOpen = true
                                    }
                                }
                                Item(L10n.t("mobile.screenshot")) { menu = false; actions.screenshot() }
                                Item(L10n.t("mobile.picture")) { menu = false; picture = true }
                                if (session.offers.privacy && session.allowed.input) {
                                    Choice(L10n.t("mobile.privacy"), session.privacy) { menu = false; session.turnPrivacy(!session.privacy) }
                                }
                                if (session.offers.audio && session.allowed.audio) {
                                    Choice(L10n.t("mobile.sound"), session.sound) { menu = false; session.turnSound(!session.sound) }
                                }
                                if (session.offers.restart && session.allowed.input) {
                                    Item(L10n.t("mobile.restart")) { menu = false; session.askRestart() }
                                }
                                HorizontalDivider()
                                Item(L10n.t("mobile.chat")) { menu = false; session.chatOpen = true }
                                Item(L10n.t("mobile.gestures_title")) { menu = false; showHelp = true }
                                Choice(L10n.t("mobile.stats"), showStats) { showStats = !showStats; menu = false }
                            }
                            DropdownMenu(expanded = picture, onDismissRequest = { picture = false }) {
                                Header(L10n.t("mobile.quality"))
                                for ((key, title) in listOf("sharp" to "tb.quality_sharp", "balanced" to "tb.quality_balanced", "fast" to "tb.quality_fast")) {
                                    Choice(L10n.t(title), session.quality == key) { picture = false; session.chooseQuality(key) }
                                }
                                if (session.offers.resolution && session.allowed.resolution) {
                                    HorizontalDivider()
                                    Header(L10n.t("mobile.resolution"))
                                    Choice(L10n.t("mobile.resolution_pc"), !session.adapted) { picture = false; actions.adapt(false) }
                                    Choice(L10n.t("mobile.resolution_phone"), session.adapted) { picture = false; actions.adapt(true) }
                                }
                            }
                            DropdownMenu(expanded = screens, onDismissRequest = { screens = false }) {
                                session.displays.forEachIndexed { n, display ->
                                    Choice(L10n.t("mobile.screen_n", "n" to "${n + 1}"), display.index == session.currentDisplay) {
                                        screens = false
                                        session.select(display.index)
                                    }
                                }
                                Choice(L10n.t("mobile.all_screens"), session.currentDisplay == ALL_DISPLAYS) {
                                    screens = false
                                    session.select(ALL_DISPLAYS)
                                }
                            }
                        }
                        IconButton(onClick = { session.stop() }) { Icon(Icons.Filled.Close, L10n.t("mobile.disconnect")) }
                        IconButton(onClick = { folded = true; prefs.edit().putBoolean("session_bar_folded", true).apply() }) {
                            Icon(AppIcons.Fold, L10n.t("mobile.fold_bar"))
                        }
                    }
                }
                // A remote Android phone: its Back, Home and recent apps, in a second bar under
                // the first (all in one did not fit a phone's width). Swiping up from the edge
                // goes home on this phone (gesture navigation, the iPhone), and Android does not
                // always take a system gesture made by an app: buttons, as AnyDesk and TeamViewer
                // show them. The phone's ControlService reads these keys.
                if (session.remoteOS == "android" && session.allowed.input) {
                    Surface(
                        Modifier.padding(top = 6.dp),
                        shape = RoundedCornerShape(50), color = Color.Black.copy(alpha = 0.55f), contentColor = Color.White,
                    ) {
                        Row(Modifier.padding(horizontal = 6.dp)) {
                            IconButton(onClick = { session.press("BrowserBack") }) { Icon(AppIcons.NavBack, L10n.t("mobile.nav_back")) }
                            IconButton(onClick = { session.press("BrowserHome") }) { Icon(AppIcons.NavHome, L10n.t("mobile.nav_home")) }
                            IconButton(onClick = { session.press("ContextMenu") }) { Icon(AppIcons.NavRecents, L10n.t("mobile.nav_recents")) }
                        }
                    }
                }
                if (showStats) {
                    val way = L10n.t(if (session.direct) "mobile.direct" else "mobile.relayed")
                    Text(
                        "${session.agent} · $way · ${session.stats}",
                        color = Color.White, fontSize = 11.sp,
                        modifier = Modifier.padding(top = 6.dp)
                            .background(Color.Black.copy(alpha = 0.55f), RoundedCornerShape(50))
                            .padding(horizontal = 8.dp, vertical = 3.dp),
                    )
                }
            }
        }
        if (textDialog) ClipboardDialog(session) { textDialog = false }
    }
    if (showHelp) GesturesPanel(controls.pointerMode, session.remoteOS == "android") { showHelp = false }
}

internal const val GESTURES_HIDDEN = "gestures_hidden"

/** The remote systems that are phones or tablets: their screen gets a frame here. */
private val REMOTE_PHONES = setOf("android", "ios")
/** The frame around a remote phone's screen: orange, unlike NuviraHub's blue and Android's colours. */
private val RemoteFrame = Color(0xFFFF8A00)
private val REMOTE_FRAME_WIDTH = 3.dp

/** Gesture and what it does on the computer, for the mode in use. */
private fun gestureLines(pointerMode: Boolean, phone: Boolean = false): List<Pair<String, String>> = buildList {
    if (pointerMode) add("mobile.gesture_move" to "mobile.gesture_move_pointer")
    add("mobile.gesture_tap" to if (pointerMode) "mobile.gesture_click_pointer" else "mobile.gesture_click")
    add("mobile.gesture_hold" to "mobile.gesture_right_click")
    add("mobile.gesture_two_tap" to "mobile.gesture_right_click")
    add("mobile.gesture_hold_move" to "mobile.gesture_drag")
    add("mobile.gesture_two_move" to "mobile.gesture_scroll")
    add("mobile.gesture_pinch" to "mobile.gesture_zoom")
    if (!pointerMode) add("mobile.gesture_move" to if (phone) "mobile.gesture_swipe_phone" else "mobile.gesture_move_picture")
}

/**
 * The gestures, short, as other remote control apps show them when a session opens. A dialog: a tap
 * outside closes it and reaches nothing on the computer. Same lines as the iPhone app.
 */
@Composable
internal fun GesturesPanel(pointerMode: Boolean, phone: Boolean = false, close: () -> Unit) {
    var hide by remember { mutableStateOf(Nuvira.prefs.getBoolean(GESTURES_HIDDEN, false)) }
    val done = {
        Nuvira.prefs.edit().putBoolean(GESTURES_HIDDEN, hide).apply()
        close()
    }
    AlertDialog(
        onDismissRequest = done,
        title = { Text(L10n.t("mobile.gestures_title")) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                gestureLines(pointerMode, phone).forEach { (gesture, action) ->
                    Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                        Text(L10n.t(gesture), fontWeight = FontWeight.SemiBold, modifier = Modifier.weight(1.2f))
                        Text(L10n.t(action), modifier = Modifier.weight(1f))
                    }
                }
                Text(L10n.t("mobile.gesture_bar"), fontSize = 13.sp, color = MaterialTheme.colorScheme.onSurfaceVariant)
                Row(
                    Modifier.fillMaxWidth().clickable { hide = !hide },
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Checkbox(checked = hide, onCheckedChange = { hide = it })
                    Column {
                        Text(L10n.t("mobile.gestures_dont_show"))
                        Text(L10n.t("mobile.gestures_reopen"), fontSize = 12.sp, color = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                }
            }
        },
        confirmButton = { TextButton(onClick = done) { Text(L10n.t("mobile.ok")) } },
    )
}

/** What the menu does through the page (the screen view, the file picker). */
private class MenuActions(
    val oneToOne: Boolean,
    val showOneToOne: (Boolean) -> Unit,
    val sendFiles: () -> Unit,
    val screenshot: () -> Unit,
    /** The computer's resolution adapted to this phone's screen, or its own again. */
    val adapt: (Boolean) -> Unit,
)

/** A title line in a menu. */
@Composable
private fun Header(text: String) {
    Text(
        text, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.primary,
        modifier = Modifier.padding(horizontal = 16.dp, vertical = 8.dp),
    )
}

/** The results of the menu and the transfers going on, at the bottom, apart from each other. */
@Composable
private fun Notices(session: ViewerSession, modifier: Modifier) {
    val notice = session.notice
    LaunchedEffect(notice) {
        if (notice != null) {
            delay(5000)
            if (session.notice == notice) session.notice = null
        }
    }
    // Under the files sheet they could not be seen: shown in it then.
    if (session.filesOpen) return
    NoticeList(session, modifier.safeDrawingPadding().padding(bottom = 16.dp, start = 24.dp, end = 24.dp))
}

@Composable
private fun NoticeList(session: ViewerSession, modifier: Modifier) {
    val notice = session.notice
    Column(
        modifier,
        verticalArrangement = Arrangement.spacedBy(8.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        for (t in session.transfers) {
            val percent = if (t.total > 0) (t.done * 100 / t.total).toString() else "0"
            NoticeLine(
                if (t.upload) L10n.t("viewer.file_sending", "name" to t.name, "percent" to percent)
                else L10n.t("mobile.file_receiving", "name" to t.name, "percent" to percent),
            ) {}
        }
        if (notice != null) NoticeLine(notice) { session.notice = null }
    }
}

@Composable
private fun NoticeLine(text: String, onClick: () -> Unit) {
    Text(
        text, color = Color.White, fontSize = 13.sp, textAlign = TextAlign.Center,
        modifier = Modifier.background(Color.Black.copy(alpha = 0.75f), RoundedCornerShape(10.dp))
            .clickable(onClick = onClick).padding(horizontal = 12.dp, vertical = 8.dp),
    )
}

/** Text for the computer: the phone's clipboard to start with, sent and pasted there (or only copied). */
@Composable
private fun ClipboardDialog(session: ViewerSession, dismiss: () -> Unit) {
    val context = androidx.compose.ui.platform.LocalContext.current
    var text by remember {
        // What another app copied may not be readable (too large, its file gone): empty then.
        val copied = runCatching {
            val clip = context.getSystemService(android.content.ClipboardManager::class.java).primaryClip
            clip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(context)?.toString()
        }
        mutableStateOf(copied.getOrNull().orEmpty())
    }
    // The keyboard opened for the text field goes with the dialog.
    val activity = androidx.activity.compose.LocalActivity.current
    val close = {
        val window = activity?.window
        if (window != null) androidx.core.view.WindowCompat.getInsetsController(window, window.decorView)
            .hide(androidx.core.view.WindowInsetsCompat.Type.ime())
        dismiss()
    }
    AlertDialog(
        onDismissRequest = close,
        title = { Text(L10n.t("mobile.clipboard_send")) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text(L10n.t("mobile.clipboard_hint"))
                // A box for several lines from the start, as on the iPhone (owner, 2026-12-22).
                OutlinedTextField(
                    value = text, onValueChange = { text = it }, minLines = 5, maxLines = 10,
                    modifier = Modifier.fillMaxWidth(),
                )
            }
        },
        confirmButton = {
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                TextButton(onClick = { session.sendClipboard(text, paste = false); close() }, enabled = text.isNotEmpty()) {
                    Text(L10n.t("mobile.copy_on_pc"))
                }
                TextButton(onClick = { session.sendClipboard(text, paste = true); close() }, enabled = text.isNotEmpty()) {
                    Text(L10n.t("mobile.paste_on_pc"))
                }
            }
        },
        dismissButton = { TextButton(onClick = close) { Text(L10n.t("mobile.cancel")) } },
    )
}

@Composable
private fun RestartDialog(session: ViewerSession, others: List<String>) {
    var text = L10n.t("viewer.restart_confirm", "agent" to session.agent)
    if (others.isNotEmpty()) text += "\n\n" + L10n.t("viewer.restart_others", "users" to others.joinToString(", "))
    AlertDialog(
        onDismissRequest = { session.restartOthers = null },
        title = { Text(L10n.t("viewer.restart_title")) },
        text = { Text(text) },
        confirmButton = {
            TextButton(onClick = { session.restartOthers = null; session.restart() }) { Text(L10n.t("mobile.restart_now")) }
        },
        dismissButton = { TextButton(onClick = { session.restartOthers = null }) { Text(L10n.t("mobile.cancel")) } },
    )
}

/** The computer's files: folders to open, files to save on this phone (Downloads). */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun FilesSheet(session: ViewerSession) {
    val state = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    val folder = session.folder
    ModalBottomSheet(onDismissRequest = { session.filesOpen = false }, sheetState = state) {
        Column(Modifier.fillMaxWidth().padding(horizontal = 16.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text(
                    L10n.t("mobile.files_title", "agent" to session.agent),
                    style = MaterialTheme.typography.titleMedium, modifier = Modifier.weight(1f),
                )
                TextButton(onClick = { session.filesOpen = false }) { Text(L10n.t("mobile.done")) }
            }
            Text(
                folder?.path?.ifEmpty { L10n.t("mobile.files_places") } ?: L10n.t("mobile.connecting"),
                color = Color.Gray, fontSize = 12.sp, fontFamily = FontFamily.Monospace,
                modifier = Modifier.padding(vertical = 6.dp),
            )
            if (folder != null && folder.error.isNotEmpty()) {
                Text(L10n.reason(folder.error), color = MaterialTheme.colorScheme.error, modifier = Modifier.padding(vertical = 6.dp))
            }
            LazyColumn(Modifier.fillMaxWidth().heightIn(min = 120.dp, max = 520.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                if (folder != null && folder.path.isNotEmpty()) {
                    item {
                        FileRow("⬆  " + L10n.t("mobile.files_up"), "") { session.list(parentOf(folder.path)) }
                    }
                }
                items(folder?.entries.orEmpty()) { e ->
                    if (e.dir) {
                        FileRow("📁  " + e.name, "") { session.list(e.path) }
                    } else {
                        FileRow("📄  " + e.name, size(e.size)) {
                            session.download(e, SessionFiles.downloadTarget(session, e.name))
                        }
                    }
                }
                if (folder != null && folder.error.isEmpty() && folder.entries.isEmpty()) {
                    item { Text(L10n.t("mobile.files_empty"), color = Color.Gray, modifier = Modifier.padding(8.dp)) }
                }
            }
            Text(
                L10n.t("mobile.files_hint"), color = Color.Gray, fontSize = 12.sp,
                modifier = Modifier.padding(top = 10.dp, bottom = 8.dp),
            )
            NoticeList(session, Modifier.fillMaxWidth().padding(bottom = 16.dp))
        }
    }
}

@Composable
private fun FileRow(title: String, detail: String, onClick: () -> Unit) {
    Row(
        Modifier.fillMaxWidth().background(MaterialTheme.colorScheme.surfaceVariant, RoundedCornerShape(8.dp))
            .clickable(onClick = onClick).padding(horizontal = 12.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(title, modifier = Modifier.weight(1f), maxLines = 1)
        if (detail.isNotEmpty()) Text(detail, color = Color.Gray, fontSize = 12.sp, modifier = Modifier.padding(start = 8.dp))
    }
}

/** The folder above `path` ("" above a drive or the root: the places). */
private fun parentOf(path: String): String {
    val trimmed = path.trimEnd('/', '\\')
    val cut = trimmed.lastIndexOfAny(charArrayOf('/', '\\'))
    return when {
        trimmed.isEmpty() || cut < 0 -> ""
        cut == 0 -> "/"
        // C:\ and the like: the drive itself.
        trimmed.length == 2 && trimmed[1] == ':' -> ""
        else -> trimmed.substring(0, cut).let { if (it.length == 2 && it[1] == ':') "$it\\" else it }
    }.let { if (it == path) "" else it }
}

private fun size(bytes: Long): String = when {
    bytes >= 1L shl 30 -> "%.1f GB".format(bytes / (1L shl 30).toDouble())
    bytes >= 1L shl 20 -> "%.1f MB".format(bytes / (1L shl 20).toDouble())
    bytes >= 1L shl 10 -> "%.0f KB".format(bytes / (1L shl 10).toDouble())
    else -> "$bytes B"
}

/** A menu line, in line with those that can have a tick. */
@Composable
private fun Item(text: String, onClick: () -> Unit) = Choice(text, false, onClick)

/** A menu line with a tick when chosen. */
@Composable
private fun Choice(text: String, chosen: Boolean, onClick: () -> Unit) {
    DropdownMenuItem(
        text = { Text(text) },
        leadingIcon = { if (chosen) Icon(Icons.Filled.Check, null) else Spacer(Modifier.size(24.dp)) },
        onClick = onClick,
    )
}

/**
 * The special keys over the on-screen keyboard: modifiers (held for the next key or
 * click), Esc, Tab, arrows, page keys, F1-F12, Ctrl+Alt+Del.
 */
@Composable
private fun KeyBar(session: ViewerSession, controls: ScreenControls, screen: () -> RemoteScreenView?, modifier: Modifier) {
    val os = session.remoteOS
    val meta = when (os) {
        "macos" -> "⌘"
        "windows", "" -> "Win"
        else -> "Super"
    }
    val ctrl = if (L10n.language == "de") "Strg" else "Ctrl"
    val keys = listOf("Esc" to "Escape", "Tab" to "Tab", "←" to "ArrowLeft", "↑" to "ArrowUp", "↓" to "ArrowDown",
        "→" to "ArrowRight", "Home" to "Home", "End" to "End", "PgUp" to "PageUp", "PgDn" to "PageDown",
        "Del" to "Delete", "Ins" to "Insert") + (1..12).map { "F$it" to "F$it" }
    Row(
        modifier.fillMaxWidth().background(Color(0xFF202124)).horizontalScroll(rememberScrollState())
            .padding(horizontal = 6.dp, vertical = 5.dp),
        horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        for ((title, code) in listOf(ctrl to "ControlLeft", "Alt" to "AltLeft", "⇧" to "ShiftLeft", meta to "MetaLeft")) {
            Key(title, held = code in controls.held) { screen()?.toggle(code) }
        }
        for ((title, code) in keys) Key(title) { screen()?.press(code) }
        if (session.secureAttention) Key(L10n.t("mobile.ctrl_alt_del")) { session.ctrlAltDel() }
    }
}

@Composable
private fun Key(title: String, held: Boolean = false, onClick: () -> Unit) {
    val view = androidx.compose.ui.platform.LocalView.current
    Box(
        Modifier.height(38.dp).widthIn(min = 42.dp)
            .background(if (held) Color(0xFF1A73E8) else Color(0xFF3C4043), RoundedCornerShape(7.dp))
            .clickable {
                view.playSoundEffect(android.view.SoundEffectConstants.CLICK)
                onClick()
            }
            .padding(horizontal = 11.dp),
        contentAlignment = Alignment.Center,
    ) {
        Text(title, color = Color.White, fontSize = 15.sp)
    }
}

@Composable
private fun CodeDialog(session: ViewerSession) {
    var code by remember { mutableStateOf("") }
    AlertDialog(
        onDismissRequest = {},
        title = { Text(L10n.t("mobile.code_title")) },
        text = {
            Column {
                Text(L10n.t("mobile.code_message"))
                OutlinedTextField(
                    value = code, onValueChange = { code = it }, singleLine = true, placeholder = { Text("123456") },
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
                    modifier = Modifier.padding(top = 12.dp),
                )
            }
        },
        confirmButton = { TextButton(onClick = { session.give(code.trim()) }) { Text(L10n.t("mobile.ok")) } },
        dismissButton = { TextButton(onClick = { session.give("") }) { Text(L10n.t("mobile.cancel")) } },
    )
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun ChatSheet(session: ViewerSession) {
    var draft by remember { mutableStateOf("") }
    val state = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    val list = rememberLazyListState()
    LaunchedEffect(session.chat.size) { if (session.chat.isNotEmpty()) list.animateScrollToItem(session.chat.size - 1) }
    ModalBottomSheet(onDismissRequest = { session.chatOpen = false }, sheetState = state) {
        Column(Modifier.fillMaxWidth().imePadding().padding(horizontal = 16.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text(
                    session.agent.ifEmpty { L10n.t("mobile.chat") },
                    style = MaterialTheme.typography.titleMedium, modifier = Modifier.weight(1f),
                )
                TextButton(onClick = { session.chatOpen = false }) { Text(L10n.t("mobile.done")) }
            }
            LazyColumn(Modifier.fillMaxWidth().weight(1f, fill = false).heightIn(min = 60.dp), state = list, verticalArrangement = Arrangement.spacedBy(8.dp)) {
                items(session.chat) { line ->
                    Box(Modifier.fillMaxWidth(), contentAlignment = if (line.fromTechnician) Alignment.CenterStart else Alignment.CenterEnd) {
                        Text(
                            line.text,
                            modifier = Modifier.background(
                                if (line.fromTechnician) MaterialTheme.colorScheme.surfaceVariant
                                else MaterialTheme.colorScheme.primary.copy(alpha = 0.25f),
                                RoundedCornerShape(10.dp),
                            ).padding(8.dp),
                        )
                    }
                }
            }
            Row(Modifier.padding(vertical = 12.dp), verticalAlignment = Alignment.CenterVertically) {
                OutlinedTextField(
                    value = draft, onValueChange = { draft = it }, modifier = Modifier.weight(1f),
                    placeholder = { Text(L10n.t("mobile.chat_placeholder")) },
                )
                Button(
                    onClick = { session.send(draft); draft = "" }, enabled = draft.isNotBlank(),
                    modifier = Modifier.padding(start = 8.dp),
                ) { Text(L10n.t("mobile.send")) }
            }
        }
    }
}
