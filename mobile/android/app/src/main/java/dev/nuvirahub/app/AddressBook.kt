// The Address book tab (NuviraHub Pro servers): sign-in with the account (two-factor
// code, single sign-on in a browser tab over the app), the books the account sees
// with who is online, a tap connects, and the entries can be added, changed and
// deleted where the account may. The requests go through the Rust core
// (client/mobile, book.rs); the sign-in's token stays encrypted on the phone
// (Secrets), never the password.

package dev.nuvirahub.app

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.text.format.DateUtils
import androidx.browser.customtabs.CustomTabsIntent
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Add
import androidx.compose.material.icons.filled.AccountCircle
import androidx.compose.material.icons.filled.AccountBox
import androidx.compose.material.icons.filled.Lock
import androidx.compose.material.icons.filled.Search
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.ViewModel
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.currentStateAsState
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONArray
import org.json.JSONObject

data class BookEntry(
    val id: Long = 0,
    val bookId: Long,
    val deviceId: String = "",
    val name: String = "",
    val company: String = "",
    val contact: String = "",
    val email: String = "",
    val phone: String = "",
    val notes: String = "",
    val password: String = "",
    val group: String = "",
    val tags: List<String> = emptyList(),
    val online: Boolean = false,
    val lastSeen: Long = 0,
    val computerName: String = "",
) {
    /** The entry's name, else the computer's, else its ID (as on the desktop). */
    val title: String
        get() = name.trim().ifEmpty { computerName.ifEmpty { Nuvira.grouped(deviceId) } }

    /** Row 2: the computer's own name when it says more than the title, and the ID. */
    val subtitle: String
        get() {
            val id = Nuvira.grouped(deviceId)
            return if (computerName.isEmpty() || computerName == title) id else "$computerName · $id"
        }

    fun matches(query: String): Boolean {
        val q = query.lowercase()
        val compact = q.filterNot { it.isWhitespace() }
        if (compact.isNotEmpty() && deviceId.contains(compact)) return true
        return listOf(name, company, contact, computerName, group, email, phone, notes).any { it.lowercase().contains(q) } ||
            tags.any { it.lowercase().contains(q) }
    }

    fun json(): JSONObject = JSONObject()
        .put("id", id).put("book_id", bookId).put("device_id", deviceId).put("name", name).put("company", company)
        .put("contact", contact).put("email", email).put("phone", phone).put("notes", notes).put("password", password)
        .put("group", group).put("tags", JSONArray(tags))

    companion object {
        fun from(o: JSONObject) = BookEntry(
            id = o.optLong("id"), bookId = o.optLong("book_id"), deviceId = o.optString("device_id"),
            name = o.optString("name"), company = o.optString("company"), contact = o.optString("contact"),
            email = o.optString("email"), phone = o.optString("phone"), notes = o.optString("notes"),
            password = o.optString("password"), group = o.optString("group"),
            tags = o.optJSONArray("tags")?.let { a -> (0 until a.length()).map { a.optString(it) } } ?: emptyList(),
            online = o.optBoolean("online"), lastSeen = o.optLong("last_seen"), computerName = o.optString("computer_name"),
        )
    }
}

data class AddressBook(
    val id: Long,
    val name: String,
    val personal: Boolean,
    /** "view", "edit", "manage", "owner", "admin" ("" from servers before roles). */
    val access: String,
    val entries: List<BookEntry>,
) {
    val editable get() = access != "view"
    val title get() = if (personal) L10n.t("address_book.personal_book") else name
}

/** "admin", "technician" or "readonly" (connects only). */
data class BookAccount(val id: Long, val username: String, val role: String, val twoFactor: Boolean)

/** A single sign-on waiting in the browser tab; the ID the server's page names, when it has one. */
data class SsoPage(val url: String, val deviceId: String?)

enum class BookState {
    /** Not asked yet, or the server could not be reached. */
    Unknown,
    /** The server has no address book (not NuviraHub Pro). */
    NoPro,
    SignedOut,
    SignedIn,
}

class BookModel : ViewModel() {
    var state by mutableStateOf(BookState.Unknown)
        private set
    var loading by mutableStateOf(false)
        private set
    /** The provider's name, when the server offers single sign-on. */
    var sso by mutableStateOf<String?>(null)
        private set
    var account by mutableStateOf<BookAccount?>(null)
        private set
    var books by mutableStateOf<List<AddressBook>>(emptyList())
        private set
    var error by mutableStateOf<String?>(null)
    /** The server asked for the two-factor code. */
    var otpNeeded by mutableStateOf(false)
        private set
    var ssoPage by mutableStateOf<SsoPage?>(null)
    var signingIn by mutableStateOf(false)
        private set
    private var server = Nuvira.server
    private var loadAgain = false
    private var quietAgain = true
    /** Back in front during a single sign-on: ask the server at once. */
    private val ssoWake = Channel<Unit>(Channel.CONFLATED)

    fun resumed() {
        if (ssoPage != null) ssoWake.trySend(Unit)
    }

    val editableBooks: List<AddressBook>
        get() = if (account?.role == "readonly") emptyList() else books.filter { it.editable }

    /** Runs `op` with the server, this phone's name and the sign-in's token. */
    private suspend fun call(op: String, fields: JSONObject = JSONObject(), token: String? = null): JSONObject {
        val request = fields.put("op", op).put("server", Nuvira.server).put("device_name", Nuvira.deviceName)
            .put("token", token ?: AccountToken.get(Nuvira.server) ?: "")
        val answer = withContext(Dispatchers.IO) { Native.bookRequest(request.toString()) }
        return JSONObject(answer)
    }

    private fun code(e: Exception) = (e as? NuviraException)?.message ?: ""

    private fun message(e: Exception) = L10n.reason((e as? NuviraException)?.message ?: e.toString())

    /** The server changed in the settings: what was shown belongs to the old one. */
    private fun followServer() {
        if (server == Nuvira.server) return
        server = Nuvira.server
        state = BookState.Unknown
        account = null
        books = emptyList()
        sso = null
        error = null
        otpNeeded = false
        ssoPage = null
    }

    /** Reads what the server offers, the account and its books. `quiet`: the periodic refresh. */
    fun load(quiet: Boolean = false) {
        viewModelScope.launch { loadNow(quiet) }
    }

    private suspend fun loadNow(quiet: Boolean) {
        followServer()
        // One at a time; asked meanwhile: once more right after, so the list shows the change.
        if (loading) {
            loadAgain = true
            quietAgain = quietAgain && quiet
            return
        }
        loading = true
        var q = quiet
        do {
            loadAgain = false
            read(q)
            q = quietAgain
            quietAgain = true
        } while (loadAgain)
        loading = false
    }

    private suspend fun read(quiet: Boolean) {
        try {
            if (state == BookState.Unknown || state == BookState.NoPro) {
                val features = call("features")
                sso = features.optString("sso").takeIf { features.has("sso") && !features.isNull("sso") && it.isNotEmpty() }
                if (!features.optBoolean("address_book")) {
                    state = BookState.NoPro
                    return
                }
                state = BookState.SignedOut
            }
            if (AccountToken.get(server) == null) {
                state = BookState.SignedOut
                return
            }
            // The account again: a role changed in the console shows now.
            account = accountOf(call("account"))
            val list = call("books").optJSONArray("books") ?: JSONArray()
            books = (0 until list.length()).map { i ->
                val b = list.getJSONObject(i)
                val entries = b.optJSONArray("entries") ?: JSONArray()
                AddressBook(
                    b.optLong("id"), b.optString("name"), b.optBoolean("personal"), b.optString("access"),
                    (0 until entries.length()).map { BookEntry.from(entries.getJSONObject(it)) },
                )
            }
            state = BookState.SignedIn
            error = null
        } catch (e: Exception) {
            failed(e, quiet)
        }
    }

    private fun accountOf(session: JSONObject): BookAccount {
        val a = session.getJSONObject("account")
        return BookAccount(a.optLong("id"), a.optString("username"), a.optString("role"), a.optBoolean("two_factor"))
    }

    private fun failed(e: Exception, quiet: Boolean) {
        if (code(e) == "@server.denied" && (state == BookState.SignedIn || AccountToken.get(server) != null)) {
            // The token is no longer valid (signed out elsewhere, new password, account
            // deleted): back to the sign-in.
            AccountToken.set(null, server)
            account = null
            books = emptyList()
            state = BookState.SignedOut
            error = L10n.t("err.session_expired")
        } else if (!quiet || state == BookState.Unknown) {
            error = message(e)
        }
    }

    fun login(username: String, password: String, otp: String, done: () -> Unit) {
        viewModelScope.launch {
            signingIn = true
            try {
                val fields = JSONObject().put("username", username).put("password", password).put("otp", otp)
                signedIn(call("login", fields, token = ""))
            } catch (e: Exception) {
                if (code(e) == "@server.otp_required") {
                    otpNeeded = true
                    error = null
                } else {
                    error = message(e)
                }
                signingIn = false
                return@launch
            }
            signingIn = false
            done()
            loadNow(false)
        }
    }

    private fun signedIn(session: JSONObject) {
        AccountToken.set(session.optString("token"), server)
        account = accountOf(session)
        otpNeeded = false
        error = null
        state = BookState.SignedIn
    }

    /**
     * Single sign-on: the provider's page in a browser tab over the app, while the
     * server is asked every 2 s (10 minutes at most) for the session; then the app
     * comes back in front.
     */
    fun ssoLogin(context: Context) {
        error = null
        viewModelScope.launch {
            val verifier: String
            val page: SsoPage
            try {
                val begin = call("sso_begin", token = "")
                verifier = begin.getString("verifier")
                page = SsoPage(begin.getString("url"), begin.optString("device_id").takeIf { begin.has("device_id") && !begin.isNull("device_id") })
            } catch (e: Exception) {
                error = message(e)
                return@launch
            }
            ssoPage = page
            open(context, page)
            val deadline = System.currentTimeMillis() + 600_000
            ssoWake.tryReceive()
            while (ssoPage === page) {
                withTimeoutOrNull(2000) { ssoWake.receive() }
                if (ssoPage !== page) return@launch
                try {
                    val session = call("sso_finish", JSONObject().put("verifier", verifier), token = "")
                    ssoPage = null
                    signedIn(session)
                    // Back in front of the browser tab.
                    context.startActivity(
                        Intent(context, MainActivity::class.java)
                            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP),
                    )
                    loadNow(false)
                    return@launch
                } catch (e: Exception) {
                    // Behind the browser Android may cut the app off the network (the
                    // connection drops): ask again until the server itself says no.
                    val answered = code(e).startsWith("@server.") && code(e) != "@server.sso_pending"
                    if (!answered && System.currentTimeMillis() < deadline) continue
                    if (ssoPage === page) {
                        ssoPage = null
                        error = if (code(e) == "@server.sso_pending") L10n.t("server.sso_expired") else message(e)
                    }
                    return@launch
                }
            }
        }
    }

    fun open(context: Context, page: SsoPage) {
        try {
            CustomTabsIntent.Builder().build().launchUrl(context, Uri.parse(page.url))
        } catch (e: Exception) {
            context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(page.url)).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        }
    }

    fun logout() {
        viewModelScope.launch {
            try {
                call("logout")
            } catch (_: Exception) {
            }
            AccountToken.set(null, server)
            account = null
            books = emptyList()
            state = BookState.SignedOut
        }
    }

    /** Saves an entry (new when its id is 0); `done` with null when it went well, else the error. */
    fun save(entry: BookEntry, done: (String?) -> Unit) {
        viewModelScope.launch {
            try {
                call("put_entry", JSONObject().put("entry", entry.json()))
            } catch (e: Exception) {
                done(message(e))
                return@launch
            }
            done(null)
            loadNow(true)
        }
    }

    fun delete(entry: BookEntry, done: (String?) -> Unit) {
        viewModelScope.launch {
            try {
                call("delete_entry", JSONObject().put("id", entry.id))
            } catch (e: Exception) {
                done(message(e))
                return@launch
            }
            done(null)
            loadNow(true)
        }
    }
}

/** The top bar's buttons on this tab: add an entry, the account's menu. */
@Composable
fun BookActions(book: BookModel) {
    var editing by remember { mutableStateOf<BookEntry?>(null) }
    var menu by remember { mutableStateOf(false) }
    if (book.state != BookState.SignedIn) return
    val first = book.editableBooks.firstOrNull()
    if (first != null) {
        IconButton(onClick = { editing = BookEntry(bookId = (book.editableBooks.firstOrNull { it.personal } ?: first).id) }) {
            Icon(Icons.Filled.Add, L10n.t("address_book.new"))
        }
    }
    book.account?.let { account ->
        Box {
            IconButton(onClick = { menu = true }) { Icon(Icons.Filled.AccountCircle, account.username) }
            DropdownMenu(expanded = menu, onDismissRequest = { menu = false }) {
                DropdownMenuItem(text = { Text(L10n.t("settings.signed_in", "name" to account.username)) }, onClick = {}, enabled = false)
                DropdownMenuItem(text = { Text(L10n.t("address_book.reload")) }, onClick = { menu = false; book.load() })
                DropdownMenuItem(
                    text = { Text(L10n.t("settings.logout"), color = MaterialTheme.colorScheme.error) },
                    onClick = { menu = false; book.logout() },
                )
            }
        }
    }
    editing?.let { EntryEditor(book, it) { editing = null } }
}

@Composable
fun AddressBookTab(book: BookModel) {
    val lifecycle by LocalLifecycleOwner.current.lifecycle.currentStateAsState()
    // Who is online changes: read again every 30 s while the tab is in front.
    LaunchedEffect(lifecycle.isAtLeast(Lifecycle.State.RESUMED)) {
        if (!lifecycle.isAtLeast(Lifecycle.State.RESUMED)) return@LaunchedEffect
        book.resumed()
        book.load(quiet = book.state != BookState.Unknown)
        while (true) {
            delay(30_000)
            book.load(quiet = true)
        }
    }
    when (book.state) {
        BookState.Unknown -> Column(
            Modifier.fillMaxSize().padding(24.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp, Alignment.CenterVertically),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            if (book.loading) {
                CircularProgressIndicator()
            } else {
                book.error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                OutlinedButton(onClick = { book.load() }) { Text(L10n.t("mobile.retry")) }
            }
        }
        BookState.NoPro -> Column(
            Modifier.fillMaxSize().padding(30.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp, Alignment.CenterVertically),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Icon(Icons.Filled.AccountBox, null, Modifier.size(48.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
            Text(L10n.t("mobile.book_needs_pro"))
            OutlinedButton(onClick = { book.load() }) { Text(L10n.t("mobile.retry")) }
        }
        BookState.SignedOut -> LoginForm(book)
        BookState.SignedIn -> BookList(book)
    }
}

@Composable
private fun LoginForm(book: BookModel) {
    val context = LocalContext.current
    val focus = LocalFocusManager.current
    var username by remember { mutableStateOf(Nuvira.prefs.getString("bookUsername", "") ?: "") }
    var password by remember { mutableStateOf("") }
    var otp by remember { mutableStateOf("") }
    val canSignIn = username.isNotBlank() && password.isNotEmpty() && !book.signingIn

    fun login() {
        val user = username.trim()
        if (user.isEmpty() || password.isEmpty()) return
        Nuvira.prefs.edit().putString("bookUsername", user).apply()
        focus.clearFocus()
        book.login(user, password, otp) {
            password = ""
            otp = ""
        }
    }

    Column(
        Modifier.fillMaxSize().verticalScroll(rememberScrollState()).imePadding().padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Text(Nuvira.server.ifEmpty { "connect.nuvirahub.dev" }, style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.primary)
        OutlinedTextField(
            value = username, onValueChange = { username = it }, label = { Text(L10n.t("address_book.username")) },
            singleLine = true, modifier = Modifier.fillMaxWidth(),
            keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.None, autoCorrectEnabled = false, imeAction = ImeAction.Next),
        )
        OutlinedTextField(
            value = password, onValueChange = { password = it }, label = { Text(L10n.t("address_book.password")) },
            singleLine = true, visualTransformation = PasswordVisualTransformation(), modifier = Modifier.fillMaxWidth(),
            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password, imeAction = if (book.otpNeeded) ImeAction.Next else ImeAction.Go),
            keyboardActions = KeyboardActions(onGo = { login() }),
        )
        if (book.otpNeeded) {
            OutlinedTextField(
                value = otp, onValueChange = { otp = it }, label = { Text(L10n.t("address_book.otp")) },
                singleLine = true, modifier = Modifier.fillMaxWidth(),
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number, imeAction = ImeAction.Go),
                keyboardActions = KeyboardActions(onGo = { login() }),
            )
        }
        Button(onClick = { login() }, enabled = canSignIn, modifier = Modifier.fillMaxWidth()) {
            Text(L10n.t("address_book.login"), fontWeight = FontWeight.SemiBold)
            if (book.signingIn) CircularProgressIndicator(Modifier.padding(start = 10.dp).size(18.dp), strokeWidth = 2.dp)
        }
        when {
            book.error != null -> Text(book.error!!, color = MaterialTheme.colorScheme.error)
            book.otpNeeded -> Text(L10n.t("server.otp_required"))
        }
        Text(L10n.t("address_book.login_hint"), style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        book.sso?.let { provider ->
            HorizontalDivider(Modifier.padding(vertical = 8.dp))
            val page = book.ssoPage
            if (page == null) {
                OutlinedButton(onClick = { book.ssoLogin(context) }, modifier = Modifier.fillMaxWidth()) {
                    Text(L10n.t("address_book.sso", "name" to provider))
                }
            } else {
                // Waiting for the browser tab, with the ID its confirmation page names.
                Surface(color = MaterialTheme.colorScheme.surfaceVariant, shape = MaterialTheme.shapes.medium) {
                    Column(Modifier.fillMaxWidth().padding(14.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                        Row(verticalAlignment = Alignment.CenterVertically) {
                            CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
                            Spacer(Modifier.width(10.dp))
                            Text(
                                page.deviceId?.let { L10n.t("address_book.sso_waiting_id", "id" to Nuvira.grouped(it)) }
                                    ?: L10n.t("address_book.sso_waiting"),
                            )
                        }
                        Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                            OutlinedButton(onClick = { book.open(context, page) }) { Text(L10n.t("address_book.sso", "name" to provider)) }
                            TextButton(onClick = { book.ssoPage = null }) { Text(L10n.t("mobile.cancel")) }
                        }
                    }
                }
            }
        }
    }
}

@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun BookList(book: BookModel) {
    val context = LocalContext.current
    var query by remember { mutableStateOf("") }
    var editing by remember { mutableStateOf<BookEntry?>(null) }
    var asking by remember { mutableStateOf<BookEntry?>(null) }
    var menuFor by remember { mutableStateOf<BookEntry?>(null) }

    /** With the entry's password, else the one remembered on this phone, else asked. */
    fun connect(entry: BookEntry) {
        val password = entry.password.ifEmpty { Passwords.get(entry.deviceId, Nuvira.server) ?: "" }
        if (password.isEmpty()) asking = entry else SessionActivity.start(context, entry.deviceId, password, false)
    }

    LazyColumn(Modifier.fillMaxSize(), contentPadding = PaddingValues(bottom = 24.dp)) {
        item {
            OutlinedTextField(
                value = query, onValueChange = { query = it }, singleLine = true,
                placeholder = { Text(L10n.t("address_book.search")) },
                leadingIcon = { Icon(Icons.Filled.Search, null) },
                modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp),
            )
            book.error?.let { Text(it, color = MaterialTheme.colorScheme.error, modifier = Modifier.padding(horizontal = 16.dp)) }
        }
        for (b in book.books) {
            val entries = b.entries.filter { query.isEmpty() || it.matches(query) }
            if (entries.isEmpty() && query.isNotEmpty()) continue
            val canEdit = book.account?.role != "readonly" && b.editable
            for (group in groups(entries)) {
                item(key = "h${b.id}|$group") {
                    Text(
                        if (group.isEmpty()) b.title else "${b.title} · $group",
                        style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.primary,
                        modifier = Modifier.padding(start = 16.dp, end = 16.dp, top = 18.dp, bottom = 4.dp),
                    )
                    if (entries.isEmpty()) {
                        Text(
                            L10n.t(if (b.editable) "address_book.empty_book" else "address_book.not_found"),
                            color = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.padding(horizontal = 16.dp),
                        )
                    }
                }
                items(entries.filter { it.group == group }, key = { "e${it.id}" }) { entry ->
                    Box {
                        EntryRow(entry, Modifier.combinedClickable(onClick = { connect(entry) }, onLongClick = { menuFor = entry }))
                        DropdownMenu(expanded = menuFor == entry, onDismissRequest = { menuFor = null }) {
                            DropdownMenuItem(text = { Text(L10n.t("address_book.connect")) }, onClick = { menuFor = null; connect(entry) })
                            if (canEdit) {
                                DropdownMenuItem(text = { Text(L10n.t("address_book.edit")) }, onClick = { menuFor = null; editing = entry })
                            }
                        }
                    }
                }
            }
        }
        if (query.isNotEmpty() && book.books.all { b -> b.entries.none { it.matches(query) } }) {
            item { Text(L10n.t("address_book.not_found"), Modifier.padding(16.dp), color = MaterialTheme.colorScheme.onSurfaceVariant) }
        }
    }

    editing?.let { EntryEditor(book, it) { editing = null } }
    asking?.let { entry ->
        var typed by remember { mutableStateOf("") }
        AlertDialog(
            onDismissRequest = { asking = null },
            title = { Text(L10n.t("mobile.password")) },
            text = {
                Column {
                    Text(L10n.t("mobile.book_password", "name" to entry.title))
                    OutlinedTextField(
                        value = typed, onValueChange = { typed = it }, singleLine = true,
                        visualTransformation = PasswordVisualTransformation(), modifier = Modifier.padding(top = 12.dp),
                        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
                    )
                }
            },
            confirmButton = {
                TextButton(onClick = {
                    asking = null
                    SessionActivity.start(context, entry.deviceId, typed, false)
                }) { Text(L10n.t("mobile.connect")) }
            },
            dismissButton = { TextButton(onClick = { asking = null }) { Text(L10n.t("mobile.cancel")) } },
        )
    }
}

/** The groups of a book's entries, those without one first ("" alone when empty). */
private fun groups(entries: List<BookEntry>): List<String> {
    val names = entries.map { it.group }.toSet()
    if (names.isEmpty()) return listOf("")
    return names.sortedWith(compareBy<String> { it.isNotEmpty() }.thenBy(String.CASE_INSENSITIVE_ORDER) { it })
}

@Composable
private fun EntryRow(entry: BookEntry, modifier: Modifier) {
    Row(modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp), verticalAlignment = Alignment.CenterVertically) {
        Box(
            Modifier.size(10.dp).background(
                if (entry.online) Color(0xFF34C759) else MaterialTheme.colorScheme.outlineVariant, CircleShape,
            ),
        )
        Column(Modifier.weight(1f).padding(start = 12.dp)) {
            Text(entry.title, fontWeight = FontWeight.SemiBold)
            // Row 2: the computer's own name and the ID (as on the desktop).
            Text(entry.subtitle, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            val who = listOf(entry.company, entry.contact).filter { it.isNotEmpty() }.joinToString(" · ")
            if (who.isNotEmpty()) Text(who, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            if (!entry.online) {
                Text(lastSeen(entry), style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.outline)
            }
        }
        if (entry.password.isNotEmpty()) {
            Icon(Icons.Filled.Lock, L10n.t("connect.saved_password"), Modifier.size(16.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

private fun lastSeen(entry: BookEntry): String {
    if (entry.lastSeen <= 0) return L10n.t("address_book.never_seen")
    val now = System.currentTimeMillis()
    val text = DateUtils.getRelativeTimeSpanString(entry.lastSeen * 1000, now, DateUtils.MINUTE_IN_MILLIS).toString()
    return L10n.t("address_book.last_seen", "when" to text)
}

/** Adds or changes an entry (the books the account may change), or deletes it. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun EntryEditor(book: BookModel, start: BookEntry, close: () -> Unit) {
    var entry by remember { mutableStateOf(start) }
    var tags by remember { mutableStateOf(start.tags.joinToString(", ")) }
    var error by remember { mutableStateOf<String?>(null) }
    var saving by remember { mutableStateOf(false) }
    var confirmDelete by remember { mutableStateOf(false) }
    var bookMenu by remember { mutableStateOf(false) }
    val scroll = rememberScrollState()
    val isNew = entry.id == 0L
    // The error shows under the ID (the usual cause): the form goes back up to it.
    LaunchedEffect(error) { if (error != null) scroll.animateScrollTo(0) }

    fun save() {
        val e = entry.copy(tags = tags.split(",").map { it.trim() }.filter { it.isNotEmpty() })
        saving = true
        book.save(e) { err ->
            saving = false
            error = err
            if (err == null) close()
        }
    }

    Dialog(onDismissRequest = close, properties = DialogProperties(usePlatformDefaultWidth = false)) {
        Scaffold(
            topBar = {
                TopAppBar(
                    title = { Text(L10n.t(if (isNew) "entry.new" else "entry.edit")) },
                    navigationIcon = { TextButton(onClick = close) { Text(L10n.t("entry.cancel")) } },
                    actions = {
                        TextButton(onClick = { save() }, enabled = entry.deviceId.isNotBlank() && !saving) { Text(L10n.t("entry.save")) }
                    },
                )
            },
        ) { padding ->
            Column(
                Modifier.padding(padding).fillMaxSize().verticalScroll(scroll).imePadding().padding(16.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (isNew && book.editableBooks.size > 1) {
                    Box {
                        OutlinedButton(onClick = { bookMenu = true }, modifier = Modifier.fillMaxWidth()) {
                            Text("${L10n.t("entry.book")}: ${book.editableBooks.firstOrNull { it.id == entry.bookId }?.title ?: ""}")
                        }
                        DropdownMenu(expanded = bookMenu, onDismissRequest = { bookMenu = false }) {
                            book.editableBooks.forEach { b ->
                                DropdownMenuItem(text = { Text(b.title) }, onClick = { entry = entry.copy(bookId = b.id); bookMenu = false })
                            }
                        }
                    }
                }
                // Letters too: the ID, or the computer's name (the server finds it).
                Field("entry.id", entry.deviceId, { entry = entry.copy(deviceId = it) }, KeyboardType.Ascii, mono = true)
                error?.let { Text(it, color = MaterialTheme.colorScheme.error) }
                Field("entry.name", entry.name, { entry = entry.copy(name = it) })
                OutlinedTextField(
                    value = entry.password, onValueChange = { entry = entry.copy(password = it) },
                    label = { Text(L10n.t("entry.password")) }, singleLine = true,
                    visualTransformation = PasswordVisualTransformation(), modifier = Modifier.fillMaxWidth(),
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
                )
                Field("entry.company", entry.company, { entry = entry.copy(company = it) })
                Field("entry.contact", entry.contact, { entry = entry.copy(contact = it) })
                Field("entry.phone", entry.phone, { entry = entry.copy(phone = it) }, KeyboardType.Phone)
                Field("entry.email", entry.email, { entry = entry.copy(email = it) }, KeyboardType.Email)
                Field("entry.group", entry.group, { entry = entry.copy(group = it) })
                OutlinedTextField(
                    value = tags, onValueChange = { tags = it }, label = { Text(L10n.t("entry.tags")) },
                    placeholder = { Text(L10n.t("entry.tags_placeholder")) }, singleLine = true, modifier = Modifier.fillMaxWidth(),
                )
                OutlinedTextField(
                    value = entry.notes, onValueChange = { entry = entry.copy(notes = it) }, label = { Text(L10n.t("entry.notes")) },
                    modifier = Modifier.fillMaxWidth().heightIn(min = 100.dp),
                )
                if (!isNew) {
                    TextButton(onClick = { confirmDelete = true }, modifier = Modifier.fillMaxWidth()) {
                        Text(L10n.t("entry.delete"), color = MaterialTheme.colorScheme.error)
                    }
                }
            }
        }
    }
    if (confirmDelete) {
        AlertDialog(
            onDismissRequest = { confirmDelete = false },
            title = { Text(L10n.t("entry.confirm_delete")) },
            text = { Text(L10n.t("mobile.delete_entry", "name" to entry.title)) },
            confirmButton = {
                TextButton(onClick = {
                    confirmDelete = false
                    saving = true
                    book.delete(entry) { err ->
                        saving = false
                        error = err
                        if (err == null) close()
                    }
                }) { Text(L10n.t("entry.delete"), color = MaterialTheme.colorScheme.error) }
            },
            dismissButton = { TextButton(onClick = { confirmDelete = false }) { Text(L10n.t("entry.cancel")) } },
        )
    }
}

/** A field with its name kept as a label when filled. */
@Composable
private fun Field(key: String, value: String, onChange: (String) -> Unit, type: KeyboardType = KeyboardType.Text, mono: Boolean = false) {
    OutlinedTextField(
        value = value, onValueChange = onChange, label = { Text(L10n.t(key)) }, singleLine = true,
        modifier = Modifier.fillMaxWidth(),
        textStyle = if (mono) MaterialTheme.typography.bodyLarge.copy(fontFamily = FontFamily.Monospace) else MaterialTheme.typography.bodyLarge,
        keyboardOptions = KeyboardOptions(
            keyboardType = type,
            capitalization = if (type == KeyboardType.Text) KeyboardCapitalization.Sentences else KeyboardCapitalization.None,
        ),
    )
}
