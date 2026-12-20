// A newer version of the app, for the phones that installed it from nuvirahub.dev
// (the APK on the download page): the site's android/latest.json says the latest
// one. Google Play updates its own installs, so those are never asked.
// No install permission: the button opens the download page in the browser.

package dev.nuvirahub.app

import android.content.Context
import android.os.Build
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.json.JSONObject
import java.net.HttpURLConnection
import java.net.URL

object Updates {
    private const val LATEST = "https://nuvirahub.dev/android/latest.json"
    private const val EVERY_MS = 20L * 60 * 60 * 1000 // about once a day

    /** The newer version's name ("0.1.1"), or null. */
    var available by mutableStateOf<String?>(null)

    /** The download page in the app's language. */
    fun page() = "https://nuvirahub.dev/${L10n.language}/download/#android"

    // getInstallSourceInfo exists from Android 11; before it, the deprecated
    // getInstallerPackageName (calling the newer one there crashed the app at start).
    private fun fromPlay(context: Context) = try {
        val pm = context.packageManager
        val installer = if (Build.VERSION.SDK_INT >= 30) {
            pm.getInstallSourceInfo(context.packageName).installingPackageName
        } else {
            @Suppress("DEPRECATION")
            pm.getInstallerPackageName(context.packageName)
        }
        installer == "com.android.vending"
    } catch (_: Exception) {
        false
    }

    /** At the app's start: the last answer at once, a new one at most once a day. */
    suspend fun check(context: Context) {
        if (fromPlay(context)) return
        val prefs = Nuvira.prefs
        show(prefs.getInt("update_code", 0), prefs.getString("update_name", null))
        if (System.currentTimeMillis() - prefs.getLong("update_checked", 0) < EVERY_MS) return
        val latest = withContext(Dispatchers.IO) {
            try {
                val connection = URL(LATEST).openConnection() as HttpURLConnection
                connection.connectTimeout = 10_000
                connection.readTimeout = 10_000
                connection.useCaches = false
                try {
                    if (connection.responseCode != 200) null
                    else JSONObject(connection.inputStream.bufferedReader().readText())
                } finally {
                    connection.disconnect()
                }
            } catch (_: Exception) {
                null
            }
        } ?: return
        val code = latest.optInt("versionCode")
        val name = latest.optString("versionName")
        prefs.edit().putLong("update_checked", System.currentTimeMillis())
            .putInt("update_code", code).putString("update_name", name).apply()
        show(code, name)
    }

    private fun show(code: Int, name: String?) {
        available = if (code > BuildConfig.VERSION_CODE && !name.isNullOrEmpty()) name else null
    }
}
