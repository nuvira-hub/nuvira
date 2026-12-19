// The texts, from the same files as the desktop app (client/i18n/locales, copied
// into the bundle as the "locales" folder): the phone's language among the five,
// English otherwise. Keys of messages from the other side start with '@'.

import Foundation

enum L10n {
    static let languages = ["en", "it", "fr", "de", "es"]

    static let language: String = {
        for preferred in Locale.preferredLanguages {
            let code = String(preferred.prefix(2)).lowercased()
            if languages.contains(code) { return code }
        }
        return "en"
    }()

    private static func table(_ lang: String) -> [String: String] {
        guard let url = Bundle.main.url(forResource: lang, withExtension: "json", subdirectory: "locales"),
              let data = try? Data(contentsOf: url),
              let table = try? JSONSerialization.jsonObject(with: data) as? [String: String] else { return [:] }
        return table
    }

    private static let local = table(language)
    private static let english = language == "en" ? local : table("en")

    /// The text of `key` with its `{name}` placeholders filled in.
    static func t(_ key: String, _ args: [String: String] = [:]) -> String {
        let key = key.hasPrefix("@") ? String(key.dropFirst()) : key
        var text = local[key] ?? english[key] ?? key
        for (name, value) in args {
            text = text.replacingOccurrences(of: "{\(name)}", with: value)
        }
        return text
    }

    /// A reason from the core: a message key ('@...') translated, other text as it is.
    static func reason(_ reason: String) -> String {
        reason.hasPrefix("@") ? t(reason) : reason
    }
}
