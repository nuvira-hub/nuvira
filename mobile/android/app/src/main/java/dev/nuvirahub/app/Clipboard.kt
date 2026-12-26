// This phone's clipboard, for the texts of the computer (SessionActivity) and of the
// technician (ControlService).

package dev.nuvirahub.app

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.util.Log

/**
 * The longest text put on the clipboard: 256 KB, two bytes per character. Android hands
 * it over in one message of at most 1 MB, shared with everything else the app is
 * sending, and closes the app that goes past it.
 */
internal const val CLIPBOARD_MAX_CHARS = 128 * 1024

/** Puts `clip`, a text of `length` characters, on the clipboard: false when it is too large. */
internal fun setClipboard(context: Context, clip: ClipData, length: Int): Boolean {
    if (length > CLIPBOARD_MAX_CHARS) {
        Log.w("NuviraHub", "text of $length characters: too large for the clipboard")
        return false
    }
    return try {
        context.getSystemService(ClipboardManager::class.java).setPrimaryClip(clip)
        true
    } catch (e: RuntimeException) {
        Log.w("NuviraHub", "clipboard: $e")
        false
    }
}
