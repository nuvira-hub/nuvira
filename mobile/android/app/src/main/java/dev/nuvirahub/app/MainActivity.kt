// NuviraHub for Android. Share: this phone seen and controlled by a technician
// (ShareTab.kt, ShareService, ControlService). Connect: this phone controls a
// computer: its ID and password, the recent connections. Address book: the computers
// of a NuviraHub Pro server's address book (AddressBook.kt). The session runs in
// SessionActivity.

package dev.nuvirahub.app

import android.content.Intent
import android.net.Uri
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.AccountBox
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material.icons.filled.Share
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Switch
import androidx.compose.material3.rememberSwipeToDismissBoxState
import androidx.compose.material3.SwipeToDismissBox
import androidx.compose.material3.Surface
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.material.icons.filled.Close
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.LinkAnnotation
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextLinkStyles
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.withLink
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.LifecycleResumeEffect
import androidx.lifecycle.viewmodel.compose.viewModel
import kotlinx.coroutines.withContext
import kotlinx.coroutines.launch
import kotlinx.coroutines.Dispatchers
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.foundation.layout.size
import androidx.compose.material3.CircularProgressIndicator

private val Teal = Color(0xFF136E8C)

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        L10n.refresh(applicationContext)
        enableEdgeToEdge()
        setContent {
            val dark = isSystemInDarkTheme()
            MaterialTheme(colorScheme = if (dark) darkColorScheme(primary = Color(0xFF5BB8D6)) else lightColorScheme(primary = Teal)) {
                Root()
            }
        }
    }

    /**
     * A session kept in the background (SessionService): the app opened from its icon
     * shows it again (the launcher brings this page to the front and Android closes
     * the session page above it; the session itself goes on).
     */
    override fun onResume() {
        super.onResume()
        if (SessionHolder.alive() != null && SessionHolder.background) {
            startActivity(Intent(this, SessionActivity::class.java).putExtra(SessionService.EXTRA_RESUME, true))
        }
    }

    /** Back from the single sign-on page (the browser tab over the app). */
    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
    }
}

/** What the tabs share: a refresh when a session ended, the alert that tells why. */
class AppState {
    var ended by mutableStateOf<String?>(null)
    var recents by mutableStateOf(Recents.all)
    var showSettings by mutableStateOf(false)

    fun afterSession() {
        SessionOutcome.message?.let { ended = it }
        SessionOutcome.message = null
        SessionOutcome.reached = false
        recents = Recents.all
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun Root() {
    val app = remember { AppState() }
    val book: BookModel = viewModel()
    val ids = remember { IdState() }
    // 0 share, 1 connect, 2 address book (as on iOS).
    var tab by remember { mutableIntStateOf(Nuvira.prefs.getInt("page", 0)) }
    fun select(page: Int) {
        tab = page
        Nuvira.prefs.edit().putInt("page", page).apply()
    }
    LifecycleResumeEffect(Unit) {
        app.afterSession()
        onPauseOrDispose {}
    }
    val context = LocalContext.current
    // Closed for this run of the app, also when the phone turns (the screen is recreated).
    var updateClosed by rememberSaveable { mutableStateOf(false) }
    LaunchedEffect(Unit) { Updates.check(context) }
    Scaffold(
        topBar = {
            TopAppBar(
                title = {
                    Text(
                        when (tab) {
                            0 -> "NuviraHub"
                            1 -> L10n.t("mobile.tab_connect")
                            else -> L10n.t("address_book.title")
                        },
                    )
                },
                actions = {
                    if (tab == 2) BookActions(book)
                    IconButton(onClick = { app.showSettings = true }) {
                        Icon(Icons.Filled.Settings, L10n.t("mobile.settings"))
                    }
                },
            )
        },
        bottomBar = {
            NavigationBar {
                NavigationBarItem(
                    selected = tab == 0, onClick = { select(0) },
                    icon = { Icon(Icons.Filled.Share, null) }, label = { Text(L10n.t("mobile.tab_share")) },
                )
                NavigationBarItem(
                    selected = tab == 1, onClick = { select(1) },
                    icon = { Icon(AppIcons.Computer, null) }, label = { Text(L10n.t("mobile.tab_connect")) },
                )
                NavigationBarItem(
                    selected = tab == 2, onClick = { select(2) },
                    icon = { Icon(Icons.Filled.AccountBox, null) }, label = { Text(L10n.t("address_book.title")) },
                )
            }
        },
    ) { padding ->
        Column(Modifier.padding(padding).fillMaxSize()) {
            val newer = Updates.available
            if (newer != null && !updateClosed) {
                UpdateBanner(newer, onClose = { updateClosed = true })
            }
            Box(Modifier.weight(1f).fillMaxWidth()) {
                when (tab) {
                    0 -> ShareTab(ids)
                    1 -> ConnectTab(app)
                    else -> AddressBookTab(book)
                }
            }
        }
    }
    if (app.showSettings) {
        SettingsDialog(onDone = {
            app.showSettings = false
            app.recents = Recents.all
            book.load()
        })
    }
    app.ended?.let { text ->
        AlertDialog(
            onDismissRequest = { app.ended = null },
            title = { Text(L10n.t("mobile.session_ended")) },
            text = { Text(text) },
            confirmButton = { TextButton(onClick = { app.ended = null }) { Text(L10n.t("mobile.ok")) } },
        )
    }
}

/** A newer version on nuvirahub.dev (installs from the site only, see Updates). */
@Composable
private fun UpdateBanner(version: String, onClose: () -> Unit) {
    val context = LocalContext.current
    Surface(color = MaterialTheme.colorScheme.secondaryContainer, modifier = Modifier.fillMaxWidth()) {
        Row(Modifier.padding(start = 16.dp, end = 4.dp, top = 4.dp, bottom = 4.dp), verticalAlignment = Alignment.CenterVertically) {
            Text(L10n.t("mobile.update_available", "v" to version), Modifier.weight(1f))
            TextButton(onClick = {
                context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(Updates.page())))
            }) { Text(L10n.t("mobile.update_get")) }
            IconButton(onClick = onClose) { Icon(Icons.Filled.Close, L10n.t("mobile.update_close")) }
        }
    }
}

@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun ConnectTab(app: AppState) {
    val context = LocalContext.current
    val focus = LocalFocusManager.current
    var computerID by remember { mutableStateOf("") }
    val password = remember { PasswordField() }
    val passwordFocus = remember { FocusRequester() }
    var remember by remember { mutableStateOf(Nuvira.prefs.getBoolean("rememberPassword", false)) }
    var forgetting by remember { mutableStateOf<RecentComputer?>(null) }
    val cleanID = computerID.filterNot { it.isWhitespace() }

    // Back from a session, which saves the password when it ends.
    LifecycleResumeEffect(Unit) {
        password.remembered(computerID.filterNot { it.isWhitespace() }, Nuvira.server)
        onPauseOrDispose {}
    }

    // The fields as they are now (a recent fills them in and connects at once).
    fun connect() {
        val id = computerID.filterNot { it.isWhitespace() }
        if (id.isEmpty()) return
        // The password in the field was another computer's: asked for this one.
        if (!password.ready(id, Nuvira.server)) {
            passwordFocus.requestFocus()
            return
        }
        focus.clearFocus()
        SessionActivity.start(context, id, password.text, remember)
    }

    LazyColumn(Modifier.fillMaxSize(), contentPadding = androidx.compose.foundation.layout.PaddingValues(16.dp)) {
        item {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                OutlinedTextField(
                    value = computerID,
                    onValueChange = { value ->
                        computerID = value
                        password.computer(value.filterNot { it.isWhitespace() }, Nuvira.server)
                    },
                    label = { Text(L10n.t("mobile.remote_id")) },
                    singleLine = true,
                    textStyle = MaterialTheme.typography.titleLarge.copy(fontFamily = FontFamily.Monospace),
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number, imeAction = ImeAction.Next),
                    modifier = Modifier.fillMaxWidth(),
                )
                OutlinedTextField(
                    value = password.text, onValueChange = { password.type(it) },
                    label = { Text(L10n.t("mobile.password")) },
                    singleLine = true,
                    visualTransformation = PasswordVisualTransformation(),
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password, imeAction = ImeAction.Go),
                    keyboardActions = KeyboardActions(onGo = { connect() }),
                    modifier = Modifier.fillMaxWidth().focusRequester(passwordFocus),
                )
                // The whole line switches (the switch alone is a small target).
                Row(
                    Modifier.toggleable(value = remember, role = Role.Switch) {
                        remember = it
                        Nuvira.prefs.edit().putBoolean("rememberPassword", it).apply()
                    },
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(L10n.t("mobile.remember_password"), Modifier.weight(1f))
                    Switch(checked = remember, onCheckedChange = null)
                }
                Button(onClick = { connect() }, enabled = cleanID.isNotEmpty(), modifier = Modifier.fillMaxWidth()) {
                    Text(L10n.t("mobile.connect"), fontWeight = FontWeight.SemiBold)
                }
                Text(L10n.t("mobile.connect_hint"), style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                Text(
                    L10n.t("mobile.recent"), style = MaterialTheme.typography.titleSmall,
                    color = MaterialTheme.colorScheme.primary, modifier = Modifier.padding(top = 14.dp),
                )
                if (app.recents.isEmpty()) {
                    Text(L10n.t("mobile.no_recent"), color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
        }
        items(app.recents, key = { "${it.server}|${it.id}" }) { computer ->
            // Swipe left to forget (as on the iPhone), or the long press menu below.
            val swipe = rememberSwipeToDismissBoxState()
            SwipeToDismissBox(
                swipe,
                enableDismissFromStartToEnd = false,
                onDismiss = {
                    Recents.remove(computer)
                    app.recents = Recents.all
                },
                backgroundContent = {
                    Box(
                        Modifier.fillMaxSize().background(MaterialTheme.colorScheme.errorContainer).padding(horizontal = 16.dp),
                        contentAlignment = Alignment.CenterEnd,
                    ) { Text(L10n.t("mobile.forget"), color = MaterialTheme.colorScheme.onErrorContainer) }
                },
            ) {
            Box(Modifier.background(MaterialTheme.colorScheme.background)) {
                Column(
                    Modifier.fillMaxWidth()
                        .combinedClickable(
                            onClick = {
                                password.recent(computer.id, computer.server, typedFor = cleanID)
                                computerID = computer.id
                                if (password.text.isNotEmpty() && computer.server == Nuvira.server) connect()
                            },
                            onLongClick = { forgetting = computer },
                        )
                        .padding(vertical = 10.dp),
                ) {
                    Text(computer.name.ifEmpty { computer.id }, fontWeight = FontWeight.SemiBold)
                    val id = Nuvira.grouped(computer.id)
                    Text(
                        if (computer.server.isEmpty()) id else "$id · ${computer.server}",
                        style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
                DropdownMenu(expanded = forgetting == computer, onDismissRequest = { forgetting = null }) {
                    DropdownMenuItem(text = { Text(L10n.t("mobile.forget")) }, onClick = {
                        Recents.remove(computer)
                        app.recents = Recents.all
                        forgetting = null
                    })
                }
            }
            }
        }
        item { Credits() }
    }
}

/**
 * Required by the licence's additional terms (ADDITIONAL-TERMS.md). "Source code" on a line of its
 * own: on phones the one line wrapped in the middle of the link (owner, 2026-12-22).
 */
@Composable
fun Credits(version: String? = null) {
    val link = MaterialTheme.colorScheme.primary
    val text = buildAnnotatedString {
        // Settings only: the app's version and build, centred just above the credits.
        if (version != null) append(L10n.t("mobile.version", "v" to version) + "\n")
        append("NuviraHub © 2026 Alessandro Blason · AGPL-3.0\n")
        withLink(LinkAnnotation.Url(Nuvira.SOURCE_URL, TextLinkStyles(SpanStyle(color = link)))) { append("Source code") }
    }
    Text(
        text, fontSize = 11.sp, color = MaterialTheme.colorScheme.onSurfaceVariant, textAlign = TextAlign.Center,
        modifier = Modifier.fillMaxWidth().padding(top = 24.dp),
    )
}

@Composable
private fun SettingsDialog(onDone: () -> Unit) {
    var server by remember { mutableStateOf(Nuvira.server) }
    var relay by remember { mutableStateOf(Nuvira.forceRelay) }
    // While sharing the server cannot change: the share in progress is on the old one.
    val sharing = ShareState.sharing
    val scope = rememberCoroutineScope()
    // The server's address checked as typed (as RustDesk does with its server fields);
    // whether it answers only at Done, and saving anyway is the person's choice.
    val invalid = !sharing && !Native.serverValid(server)
    var checking by remember { mutableStateOf(false) }
    // Why the new server did not answer the check (a message key), until changed.
    var unanswered by remember { mutableStateOf<String?>(null) }
    val save = {
        Nuvira.server = server
        // This phone's ID is the new server's.
        ShareState.id = null
        ShareState.serverChanges++
    }
    val finish = {
        Nuvira.forceRelay = relay
        onDone()
    }
    val done: () -> Unit = done@{
        val changed = !sharing && server.trim() != Nuvira.server
        if (!changed || checking) {
            if (!checking) finish()
            return@done
        }
        if (invalid) return@done
        if (server.isBlank()) {
            save()
            finish()
            return@done
        }
        checking = true
        scope.launch {
            val reason = withContext(Dispatchers.IO) { Native.checkServer(server.trim()) }
            checking = false
            if (reason == null) {
                save()
                finish()
            } else {
                unanswered = reason
            }
        }
    }
    // Outside the dialog: closed without the server when it is not a valid one
    // (the old one stays), as Done otherwise.
    val dismiss = {
        when {
            checking -> {}
            invalid || unanswered != null -> finish()
            else -> done()
        }
    }
    AlertDialog(
        onDismissRequest = dismiss,
        title = { Text(L10n.t("mobile.settings")) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                OutlinedTextField(
                    value = server, onValueChange = { server = it; unanswered = null },
                    label = { Text(L10n.t("mobile.server")) },
                    placeholder = { Text("connect.nuvirahub.dev") },
                    singleLine = true,
                    isError = invalid,
                    supportingText = if (invalid) { { Text(L10n.t("mobile.server_invalid")) } } else null,
                    keyboardOptions = KeyboardOptions(
                        keyboardType = KeyboardType.Uri, autoCorrectEnabled = false, imeAction = ImeAction.Done,
                    ),
                    keyboardActions = KeyboardActions(onDone = { done() }),
                    enabled = !sharing && !checking,
                    modifier = Modifier.fillMaxWidth(),
                )
                Text(L10n.t(if (sharing) "mobile.server_locked" else "mobile.server_hint"), style = MaterialTheme.typography.bodySmall)
                if (checking) {
                    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                        CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
                        Text(L10n.t("mobile.server_checking"), style = MaterialTheme.typography.bodyMedium)
                    }
                }
                unanswered?.let {
                    Text(
                        L10n.reason(it) + "\n" + L10n.t("mobile.server_check_failed"),
                        color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodyMedium,
                    )
                }
                if (BuildConfig.DEBUG) {
                    Row(
                        Modifier.toggleable(value = relay, role = Role.Switch) { relay = it },
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(L10n.t("mobile.force_relay"), Modifier.weight(1f))
                        Switch(checked = relay, onCheckedChange = null)
                    }
                    Text(L10n.t("mobile.force_relay_hint"), style = MaterialTheme.typography.bodySmall)
                }
                // Version and build, as other remote-control apps show in their settings.
                Credits(version = "${BuildConfig.VERSION_NAME} (${BuildConfig.VERSION_CODE})")
            }
        },
        confirmButton = {
            if (unanswered != null) {
                TextButton(onClick = { save(); finish() }) { Text(L10n.t("mobile.server_save_anyway")) }
            } else {
                TextButton(onClick = done, enabled = !checking) { Text(L10n.t("mobile.done")) }
            }
        },
        dismissButton = if (unanswered != null) {
            { TextButton(onClick = { unanswered = null }) { Text(L10n.t("mobile.server_edit")) } }
        } else null,
    )
}
