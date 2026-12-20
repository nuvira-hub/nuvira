// Keys for the computer, by their W3C names (KeyboardEvent.code, as the desktop
// viewer and the web client send them): from a hardware keyboard (iPad, or a
// keyboard paired with the iPhone) by its HID usage, and from the characters of the
// on-screen keyboard when a modifier of the key bar is held (Ctrl+C).

import UIKit

enum KeyCodes {
    /// HID usage (UIKey.keyCode) -> W3C code.
    static func code(hid: Int) -> String? {
        switch hid {
        case 0x04...0x1D:
            return "Key" + String(UnicodeScalar(UInt8(65 + hid - 0x04)))
        case 0x1E...0x26:
            return "Digit\(hid - 0x1D)"
        case 0x27: return "Digit0"
        case 0x3A...0x45:
            return "F\(hid - 0x39)"
        case 0x59...0x61:
            return "Numpad\(hid - 0x58)"
        default:
            return named[hid]
        }
    }

    private static let named: [Int: String] = [
        0x28: "Enter", 0x29: "Escape", 0x2A: "Backspace", 0x2B: "Tab", 0x2C: "Space",
        0x2D: "Minus", 0x2E: "Equal", 0x2F: "BracketLeft", 0x30: "BracketRight", 0x31: "Backslash",
        0x32: "Backslash", 0x33: "Semicolon", 0x34: "Quote", 0x35: "Backquote", 0x36: "Comma",
        0x37: "Period", 0x38: "Slash", 0x39: "CapsLock",
        0x46: "PrintScreen", 0x47: "ScrollLock", 0x48: "Pause", 0x49: "Insert", 0x4A: "Home",
        0x4B: "PageUp", 0x4C: "Delete", 0x4D: "End", 0x4E: "PageDown",
        0x4F: "ArrowRight", 0x50: "ArrowLeft", 0x51: "ArrowDown", 0x52: "ArrowUp",
        0x53: "NumLock", 0x54: "NumpadDivide", 0x55: "NumpadMultiply", 0x56: "NumpadSubtract",
        0x57: "NumpadAdd", 0x58: "NumpadEnter", 0x62: "Numpad0", 0x63: "NumpadDecimal",
        0x64: "IntlBackslash", 0x65: "ContextMenu", 0x67: "NumpadEqual",
        0x68: "F13", 0x69: "F14", 0x6A: "F15", 0x6B: "F16", 0x6C: "F17", 0x6D: "F18", 0x6E: "F19",
        0x87: "IntlRo", 0x89: "IntlYen",
        0xE0: "ControlLeft", 0xE1: "ShiftLeft", 0xE2: "AltLeft", 0xE3: "MetaLeft",
        0xE4: "ControlRight", 0xE5: "ShiftRight", 0xE6: "AltRight", 0xE7: "MetaRight",
    ]

    /// A character of the on-screen keyboard as a key (US positions), for the
    /// shortcuts made with the key bar's modifiers; nil: sent as text.
    static func code(character: Character) -> String? {
        guard let ascii = character.lowercased().first?.asciiValue else { return nil }
        switch ascii {
        case 97...122: return "Key" + String(UnicodeScalar(ascii - 32))
        case 48: return "Digit0"
        case 49...57: return "Digit\(ascii - 48)"
        case 32: return "Space"
        case 10: return "Enter"
        case 9: return "Tab"
        case 45: return "Minus"
        case 61: return "Equal"
        case 44: return "Comma"
        case 46: return "Period"
        case 47: return "Slash"
        case 59: return "Semicolon"
        default: return nil
        }
    }

    static let modifiers: Set<String> = [
        "ControlLeft", "ControlRight", "ShiftLeft", "ShiftRight", "AltLeft", "AltRight", "MetaLeft", "MetaRight",
    ]
}
