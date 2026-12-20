// Keys for the computer, by their W3C names (KeyboardEvent.code, as the desktop
// viewer and the web client send them): from a hardware keyboard (or the on-screen
// keyboard's own keys: Enter, Backspace, arrows) by Android's key code, and from
// the characters typed when a modifier of the key bar is held (Ctrl+C).

package dev.nuvirahub.app

import android.view.KeyEvent

object KeyCodes {
    /** Android key code -> W3C code. */
    fun code(keyCode: Int): String? = when (keyCode) {
        in KeyEvent.KEYCODE_A..KeyEvent.KEYCODE_Z -> "Key" + ('A' + (keyCode - KeyEvent.KEYCODE_A))
        in KeyEvent.KEYCODE_0..KeyEvent.KEYCODE_9 -> "Digit" + (keyCode - KeyEvent.KEYCODE_0)
        in KeyEvent.KEYCODE_F1..KeyEvent.KEYCODE_F12 -> "F" + (keyCode - KeyEvent.KEYCODE_F1 + 1)
        in KeyEvent.KEYCODE_NUMPAD_0..KeyEvent.KEYCODE_NUMPAD_9 -> "Numpad" + (keyCode - KeyEvent.KEYCODE_NUMPAD_0)
        else -> named[keyCode]
    }

    private val named = mapOf(
        KeyEvent.KEYCODE_ENTER to "Enter", KeyEvent.KEYCODE_ESCAPE to "Escape", KeyEvent.KEYCODE_DEL to "Backspace",
        KeyEvent.KEYCODE_FORWARD_DEL to "Delete", KeyEvent.KEYCODE_TAB to "Tab", KeyEvent.KEYCODE_SPACE to "Space",
        KeyEvent.KEYCODE_MINUS to "Minus", KeyEvent.KEYCODE_EQUALS to "Equal",
        KeyEvent.KEYCODE_LEFT_BRACKET to "BracketLeft", KeyEvent.KEYCODE_RIGHT_BRACKET to "BracketRight",
        KeyEvent.KEYCODE_BACKSLASH to "Backslash", KeyEvent.KEYCODE_SEMICOLON to "Semicolon",
        KeyEvent.KEYCODE_APOSTROPHE to "Quote", KeyEvent.KEYCODE_GRAVE to "Backquote", KeyEvent.KEYCODE_COMMA to "Comma",
        KeyEvent.KEYCODE_PERIOD to "Period", KeyEvent.KEYCODE_SLASH to "Slash", KeyEvent.KEYCODE_CAPS_LOCK to "CapsLock",
        KeyEvent.KEYCODE_SYSRQ to "PrintScreen", KeyEvent.KEYCODE_SCROLL_LOCK to "ScrollLock",
        KeyEvent.KEYCODE_BREAK to "Pause", KeyEvent.KEYCODE_INSERT to "Insert", KeyEvent.KEYCODE_MOVE_HOME to "Home",
        KeyEvent.KEYCODE_PAGE_UP to "PageUp", KeyEvent.KEYCODE_MOVE_END to "End", KeyEvent.KEYCODE_PAGE_DOWN to "PageDown",
        KeyEvent.KEYCODE_DPAD_RIGHT to "ArrowRight", KeyEvent.KEYCODE_DPAD_LEFT to "ArrowLeft",
        KeyEvent.KEYCODE_DPAD_DOWN to "ArrowDown", KeyEvent.KEYCODE_DPAD_UP to "ArrowUp",
        KeyEvent.KEYCODE_NUM_LOCK to "NumLock", KeyEvent.KEYCODE_NUMPAD_DIVIDE to "NumpadDivide",
        KeyEvent.KEYCODE_NUMPAD_MULTIPLY to "NumpadMultiply", KeyEvent.KEYCODE_NUMPAD_SUBTRACT to "NumpadSubtract",
        KeyEvent.KEYCODE_NUMPAD_ADD to "NumpadAdd", KeyEvent.KEYCODE_NUMPAD_ENTER to "NumpadEnter",
        KeyEvent.KEYCODE_NUMPAD_DOT to "NumpadDecimal", KeyEvent.KEYCODE_NUMPAD_EQUALS to "NumpadEqual",
        KeyEvent.KEYCODE_MENU to "ContextMenu",
        KeyEvent.KEYCODE_CTRL_LEFT to "ControlLeft", KeyEvent.KEYCODE_CTRL_RIGHT to "ControlRight",
        KeyEvent.KEYCODE_SHIFT_LEFT to "ShiftLeft", KeyEvent.KEYCODE_SHIFT_RIGHT to "ShiftRight",
        KeyEvent.KEYCODE_ALT_LEFT to "AltLeft", KeyEvent.KEYCODE_ALT_RIGHT to "AltRight",
        KeyEvent.KEYCODE_META_LEFT to "MetaLeft", KeyEvent.KEYCODE_META_RIGHT to "MetaRight",
    )

    /** A typed character as a key (US positions), for shortcuts with the key bar's modifiers. */
    fun code(c: Char): String? {
        val l = c.lowercaseChar()
        return when (l) {
            in 'a'..'z' -> "Key" + l.uppercaseChar()
            in '0'..'9' -> "Digit$l"
            ' ' -> "Space"
            '\n' -> "Enter"
            '\t' -> "Tab"
            '-' -> "Minus"
            '=' -> "Equal"
            ',' -> "Comma"
            '.' -> "Period"
            '/' -> "Slash"
            ';' -> "Semicolon"
            else -> null
        }
    }
}
