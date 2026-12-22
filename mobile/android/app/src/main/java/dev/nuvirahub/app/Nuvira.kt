// What the whole app shares: the core's start, the settings, the texts in five
// languages (the desktop's, client/i18n), the recent computers and the secrets
// kept on this phone (passwords chosen to remember, the address book sign-in).

package dev.nuvirahub.app

import android.app.Application
import android.content.Context
import android.content.SharedPreferences
import android.os.Build
import android.provider.Settings
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import org.json.JSONArray
import org.json.JSONObject
import java.security.KeyStore
import java.util.Locale
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

class NuviraApp : Application() {
    override fun onCreate() {
        super.onCreate()
        Nuvira.start(this)
    }
}

object Nuvira {
    const val SOURCE_URL = "https://github.com/nuvira-hub/nuvira"

    lateinit var app: Context
        private set
    val prefs: SharedPreferences by lazy { app.getSharedPreferences("nuvira", Context.MODE_PRIVATE) }

    /** The core's data (device key, server fingerprints) and log in the app's own files. */
    fun start(context: Context) {
        app = context.applicationContext
        val data = app.filesDir.resolve("nuvira")
        Native.init(data.path, app.filesDir.resolve("app.log").path)
        L10n.load(app)
    }

    /** The server (empty: NuviraHub's public server). */
    var server: String
        get() = prefs.getString("server", "") ?: ""
        set(value) = prefs.edit().putString("server", value.trim()).apply()

    /** The server this phone's last ID came from (the core keeps only the ID). */
    var idServer: String?
        get() = prefs.getString("idServer", null)
        set(value) = prefs.edit().putString("idServer", value).apply()

    /** The phone's name as the person set it, else its model. */
    val deviceName: String
        get() = Settings.Global.getString(app.contentResolver, Settings.Global.DEVICE_NAME)
            ?.takeIf { it.isNotBlank() }
            ?: "${Build.MANUFACTURER.replaceFirstChar { it.uppercase() }} ${Build.MODEL}"

    /** Debug builds may use the relay only, to try it where the direct way would always win. */
    var forceRelay: Boolean
        get() = BuildConfig.DEBUG && prefs.getBoolean("forceRelay", false)
        set(value) = prefs.edit().putBoolean("forceRelay", value).apply()

    fun grouped(id: String): String =
        if (id.length == 9 && id.all { it.isDigit() }) "${id.substring(0, 3)} ${id.substring(3, 6)} ${id.substring(6)}" else id
}

/** The texts of client/i18n/locales (assets/locales), as the desktop app shows them. */
object L10n {
    private val languages = listOf("en", "it", "fr", "de", "es")
    var language = "en"
        private set
    private var local: Map<String, String> = emptyMap()
    private var english: Map<String, String> = emptyMap()

    fun load(context: Context) {
        val code = Locale.getDefault().language.lowercase()
        language = if (code in languages) code else "en"
        english = table(context, "en")
        local = if (language == "en") english else table(context, language)
    }

    /** At each screen's start: the phone's language may have changed while the app was running
     *  (Android recreates the screens, not the process), so the texts are read again then. */
    fun refresh(context: Context) {
        val code = Locale.getDefault().language.lowercase().let { if (it in languages) it else "en" }
        if (code != language || english.isEmpty()) load(context)
    }

    private fun table(context: Context, lang: String): Map<String, String> = try {
        val json = JSONObject(context.assets.open("locales/$lang.json").bufferedReader().readText())
        json.keys().asSequence().associateWith { json.optString(it) }
    } catch (e: Exception) {
        emptyMap()
    }

    /** The text of `key` with its `{name}` placeholders filled in. */
    fun t(key: String, vararg args: Pair<String, String>): String {
        val k = key.removePrefix("@")
        var text = local[k] ?: english[k] ?: k
        for ((name, value) in args) text = text.replace("{$name}", value)
        return text
    }

    /** A reason from the core: a message key ('@...') translated, other text as it is. */
    fun reason(reason: String): String = if (reason.startsWith("@")) t(reason) else reason
}

/**
 * Small secrets on this phone, encrypted with a key of the Android Keystore that never
 * leaves it (AES-GCM): the passwords chosen to remember and the address book's token.
 */
object Secrets {
    private const val ALIAS = "nuvira-secrets"
    private val prefs: SharedPreferences by lazy { Nuvira.app.getSharedPreferences("secrets", Context.MODE_PRIVATE) }

    private fun key(): SecretKey {
        val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        (store.getKey(ALIAS, null) as? SecretKey)?.let { return it }
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        generator.init(
            KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build(),
        )
        return generator.generateKey()
    }

    fun get(name: String): String? {
        val stored = prefs.getString(name, null) ?: return null
        return try {
            val bytes = Base64.decode(stored, Base64.NO_WRAP)
            val cipher = Cipher.getInstance("AES/GCM/NoPadding")
            cipher.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(128, bytes, 0, 12))
            String(cipher.doFinal(bytes, 12, bytes.size - 12), Charsets.UTF_8).ifEmpty { null }
        } catch (e: Exception) {
            null
        }
    }

    fun set(name: String, value: String?) {
        if (value.isNullOrEmpty()) {
            prefs.edit().remove(name).apply()
            return
        }
        try {
            val cipher = Cipher.getInstance("AES/GCM/NoPadding")
            cipher.init(Cipher.ENCRYPT_MODE, key())
            val sealed = cipher.iv + cipher.doFinal(value.toByteArray(Charsets.UTF_8))
            prefs.edit().putString(name, Base64.encodeToString(sealed, Base64.NO_WRAP)).apply()
        } catch (e: Exception) {
            prefs.edit().remove(name).apply()
        }
    }
}

/** Passwords the person chose to remember, per server and computer. */
object Passwords {
    fun get(id: String, server: String): String? = Secrets.get("computer|$server|$id")
    fun set(password: String?, id: String, server: String) = Secrets.set("computer|$server|$id", password)
}

/** The address book sign-in of each server (NuviraHub Pro). */
object AccountToken {
    fun get(server: String): String? = Secrets.get("account|$server")
    fun set(token: String?, server: String) = Secrets.set("account|$server", token)
}

/** A computer connected to lately. */
data class RecentComputer(val id: String, val name: String, val server: String, val last: Long)

object Recents {
    private const val KEY = "recentComputers"

    var all: List<RecentComputer>
        get() = try {
            val array = JSONArray(Nuvira.prefs.getString(KEY, "[]"))
            (0 until array.length()).map {
                val o = array.getJSONObject(it)
                RecentComputer(o.optString("id"), o.optString("name"), o.optString("server"), o.optLong("last"))
            }
        } catch (e: Exception) {
            emptyList()
        }
        set(list) {
            val array = JSONArray()
            list.take(30).forEach {
                array.put(JSONObject().put("id", it.id).put("name", it.name).put("server", it.server).put("last", it.last))
            }
            Nuvira.prefs.edit().putString(KEY, array.toString()).apply()
        }

    fun add(id: String, name: String) {
        val server = Nuvira.server
        all = listOf(RecentComputer(id, name, server, System.currentTimeMillis())) +
            all.filterNot { it.id == id && it.server == server }
    }

    fun remove(computer: RecentComputer) {
        all = all.filterNot { it == computer }
        Passwords.set(null, computer.id, computer.server)
    }
}
