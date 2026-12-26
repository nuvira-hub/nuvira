// The password field of the Connect tab: a remembered password stays in it only for
// the computer (and the server) it was remembered for.

package dev.nuvirahub.app

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue

class PasswordField(private val saved: (id: String, server: String) -> String? = Passwords::get) {
    var text by mutableStateOf("")
        private set
    /** The computer whose remembered password is in the field; null: typed, or empty. */
    private var filledFor: Pair<String, String>? = null

    fun type(value: String) {
        // The field may give back the same text (focus): not typed.
        if (value == text) return
        text = value
        filledFor = null
    }

    private fun fill(id: String, server: String): Boolean {
        text = saved(id, server) ?: return false
        filledFor = id to server
        return true
    }

    private fun clear() {
        text = ""
        filledFor = null
    }

    /** The ID in the field changed: its remembered password; one typed by hand stays. */
    fun computer(id: String, server: String) {
        if (!fill(id, server) && filledFor != null && filledFor != id to server) clear()
    }

    /**
     * Back from a session with `id`: a password typed by hand and remembered there is
     * that computer's from now on (it stayed in the field at a change of ID).
     */
    fun remembered(id: String, server: String) {
        if (text.isNotEmpty() && saved(id, server) == text) filledFor = id to server
    }

    /** A recent computer chosen; `typedFor`: the ID in the field until now. */
    fun recent(id: String, server: String, typedFor: String) {
        // Not saved: the password typed for this same ID is kept.
        if (!fill(id, server) && (typedFor != id || filledFor != null)) clear()
    }

    /**
     * Before connecting to `id`: false when the password was another computer's (the
     * server changed in the settings, a recent of another server) and there is none
     * for this one; the field is then empty, to be typed.
     */
    fun ready(id: String, server: String): Boolean {
        if (filledFor == null || filledFor == id to server) return true
        computer(id, server)
        return text.isNotEmpty()
    }
}
