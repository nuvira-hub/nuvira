// The Share tab: this phone's ID and password for the technician, the button that
// starts the screen share (the system asks for consent, then ShareService runs), the
// status, the chat of the session and the control by the technician (the
// accessibility service, turned on in Android's settings after the explanation).

package dev.nuvirahub.app

import android.Manifest
import android.app.Activity
import android.content.Intent
import android.content.pm.PackageManager
import android.media.projection.MediaProjectionConfig
import android.media.projection.MediaProjectionManager
import android.net.Uri
import android.os.Build
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Refresh
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.LifecycleResumeEffect
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** Learning this phone's ID (first start, another server) while not sharing. */
class IdState {
    var registering by mutableStateOf(false)
    var error by mutableStateOf<String?>(null)
}

@Composable
fun ShareTab(ids: IdState) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var password by remember { mutableStateOf(ShareState.password) }
    var disclosure by remember { mutableStateOf(false) }

    fun register(force: Boolean = false) {
        if (ShareState.sharing || ids.registering || (!force && ShareState.id != null)) return
        ids.registering = true
        ids.error = null
        val server = Nuvira.server
        scope.launch {
            try {
                val id = withContext(Dispatchers.IO) { Native.register(server, Nuvira.deviceName) }
                // The answer of a server changed meanwhile in the settings is not this one's.
                if (server == Nuvira.server) {
                    ShareState.id = id
                    Nuvira.idServer = server
                }
            } catch (e: NuviraException) {
                if (server == Nuvira.server) ids.error = L10n.reason(e.message ?: "")
            } finally {
                ids.registering = false
                if (server != Nuvira.server && ShareState.id == null) register(force = true)
            }
        }
    }

    val capture = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        val data = result.data
        if (result.resultCode == Activity.RESULT_OK && data != null) {
            ShareService.start(context, result.resultCode, data)
        }
    }
    fun askCapture() {
        val manager = context.getSystemService(MediaProjectionManager::class.java)
        // The whole screen: one app only would hide the rest from the technician.
        val intent = if (Build.VERSION.SDK_INT >= 34) {
            manager.createScreenCaptureIntent(MediaProjectionConfig.createConfigForDefaultDisplay())
        } else {
            manager.createScreenCaptureIntent()
        }
        capture.launch(intent)
    }
    // The notification of the share (Android 13+): asked once, the share starts anyway.
    val notifications = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { askCapture() }
    fun share() {
        val asked = Nuvira.prefs.getBoolean("notificationsAsked", false)
        if (Build.VERSION.SDK_INT >= 33 && !asked &&
            ContextCompat.checkSelfPermission(context, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            Nuvira.prefs.edit().putBoolean("notificationsAsked", true).apply()
            notifications.launch(Manifest.permission.POST_NOTIFICATIONS)
        } else {
            askCapture()
        }
    }

    LaunchedEffect(Unit) {
        // Only the ID of this server (not the one before a change in the settings).
        if (ShareState.id == null && Nuvira.idServer == Nuvira.server) ShareState.id = Native.cachedId()
        // Back on this tab without an ID (another server meanwhile, or none known): try again.
        register()
    }
    // Another server (settings): its ID.
    LaunchedEffect(ShareState.id, ShareState.serverChanges) {
        if (ShareState.id == null) register(force = true)
    }
    LifecycleResumeEffect(Unit) {
        password = ShareState.password
        // Turned on or off in the settings meanwhile.
        ShareState.service = ControlService.instance != null
        register()
        onPauseOrDispose {}
    }
    LaunchedEffect(ShareState.sharing) {
        password = ShareState.password
        if (!ShareState.sharing) register()
    }
    // While sharing, the app on screen keeps the phone awake (locking it ends the share).
    val view = LocalView.current
    DisposableEffect(ShareState.sharing) {
        view.keepScreenOn = ShareState.sharing
        onDispose { view.keepScreenOn = false }
    }

    Column(
        Modifier.fillMaxSize().imePadding().verticalScroll(rememberScrollState()).padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        Column(Modifier.widthIn(max = 560.dp), verticalArrangement = Arrangement.spacedBy(16.dp)) {
            Card(L10n.t("mobile.your_id")) {
                val id = ShareState.id
                when {
                    id != null -> SelectionContainer {
                        Text(Nuvira.grouped(id), fontSize = 34.sp, fontWeight = FontWeight.SemiBold, fontFamily = FontFamily.Monospace)
                    }
                    ids.registering -> CircularProgressIndicator()
                    else -> {
                        Text(L10n.t("mobile.no_id"), color = MaterialTheme.colorScheme.onSurfaceVariant)
                        ids.error?.let {
                            Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall, textAlign = TextAlign.Center)
                        }
                        TextButton(onClick = { register(force = true) }) { Text(L10n.t("mobile.retry")) }
                    }
                }
            }
            Card(L10n.t("mobile.password")) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    SelectionContainer {
                        Text(password, fontSize = 28.sp, fontWeight = FontWeight.Medium, fontFamily = FontFamily.Monospace)
                    }
                    IconButton(onClick = { password = ShareState.newPassword() }, enabled = !ShareState.sharing) {
                        Icon(Icons.Filled.Refresh, L10n.t("mobile.new_password"))
                    }
                }
            }
            Button(
                onClick = { if (ShareState.sharing) ShareService.running?.stopShare(null) else share() },
                modifier = Modifier.fillMaxWidth().heightIn(min = 54.dp),
                shape = RoundedCornerShape(14.dp),
                colors = if (ShareState.sharing) ButtonDefaults.buttonColors(containerColor = MaterialTheme.colorScheme.error) else ButtonDefaults.buttonColors(),
            ) {
                Text(
                    L10n.t(if (ShareState.sharing) "mobile.stop_sharing" else "mobile.share_screen"),
                    fontWeight = FontWeight.SemiBold, fontSize = 17.sp,
                )
            }
            if (!ShareState.sharing) {
                Hint(L10n.t("mobile.share_hint"))
            }
            ShareState.stopped?.let { Hint(it) }
            Column(Modifier.fillMaxWidth(), horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(statusText(), style = MaterialTheme.typography.bodyLarge, textAlign = TextAlign.Center)
                if (ShareState.phase == ShareState.Phase.CONNECTED) {
                    OutlinedButton(onClick = { ShareService.running?.endSession() }) {
                        Text(L10n.t("mobile.end_session"), color = MaterialTheme.colorScheme.error)
                    }
                }
            }
            ControlCard(onEnable = {
                // The service already on: allowed again here, with no trip to Android's settings.
                if (ShareState.service) ShareState.allow(true) else disclosure = true
            })
            if (ShareState.phase == ShareState.Phase.CONNECTED) ChatBox()
            Hint(L10n.t("mobile.android_share_note"))
            Credits()
        }
    }

    if (disclosure) {
        // The prominent disclosure (Google Play): what the service does, before the
        // person turns it on; nothing happens without "Agree".
        AlertDialog(
            onDismissRequest = { disclosure = false },
            title = { Text(L10n.t("mobile.control_disclosure_title")) },
            text = { Text(L10n.t("mobile.control_disclosure")) },
            confirmButton = {
                TextButton(onClick = {
                    disclosure = false
                    ShareState.allow(true)
                    context.startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS))
                }) { Text(L10n.t("mobile.control_agree")) }
            },
            dismissButton = { TextButton(onClick = { disclosure = false }) { Text(L10n.t("mobile.cancel")) } },
        )
    }
}

@Composable
private fun ControlCard(onEnable: () -> Unit) {
    val context = LocalContext.current
    Column(
        Modifier.fillMaxWidth()
            .background(MaterialTheme.colorScheme.surfaceVariant, RoundedCornerShape(14.dp))
            .padding(16.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Text(L10n.t("mobile.control_title"), style = MaterialTheme.typography.titleMedium)
        Text(L10n.t(if (ShareState.control) "mobile.control_on" else "mobile.control_off"))
        if (ShareState.control) {
            OutlinedButton(onClick = { ShareState.allow(false) }) { Text(L10n.t("mobile.control_disable")) }
        } else if (ShareState.service) {
            Button(onClick = onEnable) { Text(L10n.t("mobile.control_enable")) }
        } else {
            Button(onClick = onEnable) { Text(L10n.t("mobile.control_enable")) }
            Text(L10n.t("mobile.control_restricted"), style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            TextButton(onClick = {
                context.startActivity(
                    Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.fromParts("package", context.packageName, null)),
                )
            }) { Text(L10n.t("mobile.app_info")) }
        }
    }
}

@Composable
private fun ChatBox() {
    var draft by remember { mutableStateOf("") }
    fun send() {
        ShareService.running?.sendChat(draft)
        draft = ""
    }
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Text(L10n.t("mobile.chat"), style = MaterialTheme.typography.titleMedium)
        for (line in ShareState.chat) {
            Row(Modifier.fillMaxWidth(), horizontalArrangement = if (line.fromTechnician) Arrangement.Start else Arrangement.End) {
                Text(
                    line.text,
                    Modifier.background(
                        if (line.fromTechnician) MaterialTheme.colorScheme.surfaceVariant else MaterialTheme.colorScheme.primary.copy(alpha = 0.18f),
                        RoundedCornerShape(10.dp),
                    ).padding(8.dp),
                )
            }
        }
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            OutlinedTextField(
                value = draft, onValueChange = { draft = it },
                placeholder = { Text(L10n.t("mobile.chat_placeholder")) },
                singleLine = true,
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
                keyboardActions = KeyboardActions(onSend = { send() }),
                modifier = Modifier.weight(1f),
            )
            TextButton(onClick = { send() }, enabled = draft.isNotBlank()) { Text(L10n.t("mobile.send")) }
        }
    }
}

@Composable
private fun Card(title: String, content: @Composable () -> Unit) {
    Column(
        Modifier.fillMaxWidth()
            .background(MaterialTheme.colorScheme.surfaceVariant, RoundedCornerShape(14.dp))
            .padding(16.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        Text(title, style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        content()
    }
}

@Composable
private fun Hint(text: String) {
    Text(
        text, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
        textAlign = TextAlign.Center, modifier = Modifier.fillMaxWidth(),
    )
}
