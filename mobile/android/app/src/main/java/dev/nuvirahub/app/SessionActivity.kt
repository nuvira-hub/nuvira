// The session page: the computer's screen with a small bar (keyboard, menu, close),
// and what comes before it (connecting, the person's consent, the two-factor code).
// A session runs only while this page is in front, as on the iPhone: going to
// another app ends it and the computer is told.

package dev.nuvirahub.app

import android.content.Context
import android.content.Intent
import android.os.Bundle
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

/** How the last session ended, for the page that started it. */
object SessionOutcome {
    /** A text to show ("session ended"), once. */
    var message: String? = null

    /** A session reached a computer: the lists may have changed. */
    var reached = false
}

class SessionActivity : ComponentActivity() {
    private lateinit var session: ViewerSession
    private var remember = false
    private var password = ""
    private var closed = false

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
        password = intent.getStringExtra("password").orEmpty()
        remember = intent.getBooleanExtra("remember", false)
        // Started again by the system after the app was gone: no session to show.
        if (savedInstanceState != null || target.isEmpty()) {
            finish()
            return
        }
        enableEdgeToEdge()
        session = ViewerSession(target)
        session.start(password)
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

    // In the background Android may stop the app at any time: the session ends now,
    // the computer is told (it would otherwise wait for it).
    override fun onStop() {
        super.onStop()
        if (::session.isInitialized && !isChangingConfigurations) {
            session.stop()
            close("")
        }
    }

    override fun onDestroy() {
        super.onDestroy()
        if (::session.isInitialized) session.stop()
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

    LaunchedEffect(phase) {
        if (phase is Phase.Ended) close(phase.reason)
        activity.immersive(phase == Phase.Connected)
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

    Box(Modifier.fillMaxSize().background(Color.Black)) {
        AndroidView(
            factory = { RemoteScreenView(it, session, controls).also { v -> screen[0] = v } },
            update = { view ->
                // Read here so the view follows them.
                session.width
                session.height
                controls.keyboard
                view.update(imeBottom)
            },
            modifier = Modifier.fillMaxSize(),
        )
        if (phase == Phase.Connected) {
            Toolbar(session, controls)
            if (controls.keyboard) {
                KeyBar(session, controls, { screen[0] }, Modifier.align(Alignment.BottomCenter).imePadding())
            }
        } else {
            Waiting(session)
        }
    }

    if (phase == Phase.Code) CodeDialog(session)
    if (session.chatOpen) ChatSheet(session)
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
            L10n.t(if (session.phase == Phase.Pending) "mobile.pending" else "mobile.connecting"),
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
private fun Toolbar(session: ViewerSession, controls: ScreenControls) {
    var menu by remember { mutableStateOf(false) }
    var screens by remember { mutableStateOf(false) }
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
                                if (session.displays.size > 1) {
                                    Item(L10n.t("mobile.screens")) { menu = false; screens = true }
                                }
                                if (session.secureAttention) {
                                    Item(L10n.t("mobile.ctrl_alt_del")) { menu = false; session.ctrlAltDel() }
                                }
                                Item(L10n.t("mobile.chat")) { menu = false; session.chatOpen = true }
                                Item(L10n.t("mobile.gestures_title")) { menu = false; showHelp = true }
                                Choice(L10n.t("mobile.stats"), showStats) { showStats = !showStats; menu = false }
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
    }
    if (showHelp) GesturesPanel(controls.pointerMode) { showHelp = false }
}

internal const val GESTURES_HIDDEN = "gestures_hidden"

/** Gesture and what it does on the computer, for the mode in use. */
private fun gestureLines(pointerMode: Boolean): List<Pair<String, String>> = buildList {
    if (pointerMode) add("mobile.gesture_move" to "mobile.gesture_move_pointer")
    add("mobile.gesture_tap" to if (pointerMode) "mobile.gesture_click_pointer" else "mobile.gesture_click")
    add("mobile.gesture_hold" to "mobile.gesture_right_click")
    add("mobile.gesture_two_tap" to "mobile.gesture_right_click")
    add("mobile.gesture_hold_move" to "mobile.gesture_drag")
    add("mobile.gesture_two_move" to "mobile.gesture_scroll")
    add("mobile.gesture_pinch" to "mobile.gesture_zoom")
    if (!pointerMode) add("mobile.gesture_move" to "mobile.gesture_move_picture")
}

/**
 * The gestures, short, as other remote control apps show them when a session opens. A dialog: a tap
 * outside closes it and reaches nothing on the computer. Same lines as the iPhone app.
 */
@Composable
internal fun GesturesPanel(pointerMode: Boolean, close: () -> Unit) {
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
                gestureLines(pointerMode).forEach { (gesture, action) ->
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
