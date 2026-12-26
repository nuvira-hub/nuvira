// What the app and the broadcast extension share: the Rust core, the App Group
// (settings, the share's state, the chat) and the notifications between the two
// processes.

import Foundation
import NuviraMobile
import UIKit

enum Nuvira {
    static let appGroup = "group.dev.nuvirahub.app"
    static let extensionID = "dev.nuvirahub.app.broadcast"
    static let sourceURL = URL(string: "https://github.com/nuvira-hub/nuvira")!

    static var defaults: UserDefaults { UserDefaults(suiteName: appGroup) ?? .standard }

    static var container: URL {
        FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: appGroup)
            ?? FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
    }

    /// Starts the Rust core once per process: data in the App Group (the device key,
    /// shared by the app and the extension), log in `logName`.
    static func start(logName: String) {
        var data = container.appendingPathComponent("nuvira", isDirectory: true)
        let log = container.appendingPathComponent(logName)
        _ = nuvira_mobile_init(data.path, log.path)
        // The device key stays on this phone, never in a backup (iCloud, Finder), as
        // on Android: a restored phone gets an ID of its own. Set at every start: the
        // mark belongs to the folder (made by the line above), with all it holds.
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try? data.setResourceValues(values)
    }

    /// A string the core returned, freed.
    static func take(_ pointer: UnsafeMutablePointer<CChar>?) -> String? {
        guard let pointer else { return nil }
        defer { nuvira_string_free(pointer) }
        return String(cString: pointer)
    }

    static func newPassword() -> String { take(nuvira_mobile_random_password()) ?? "" }

    static var cachedID: String? { take(nuvira_mobile_cached_id()) }

    static var deviceName: String { UIDevice.current.name }

    /// The server (empty: NuviraHub's public server).
    static var server: String {
        get { defaults.string(forKey: "server") ?? "" }
        set { defaults.set(newValue.trimmingCharacters(in: .whitespaces), forKey: "server") }
    }

    /// The password the technician must give; a new one after every share.
    static var password: String {
        get {
            if let saved = defaults.string(forKey: "password"), !saved.isEmpty { return saved }
            let fresh = newPassword()
            defaults.set(fresh, forKey: "password")
            return fresh
        }
        set { defaults.set(newValue, forKey: "password") }
    }

    /// Registers to learn the ID, off the main thread.
    static func register() async throws -> String {
        let server = self.server
        let name = deviceName
        return try await Task.detached(priority: .userInitiated) {
            var error: UnsafeMutablePointer<CChar>?
            if let id = take(nuvira_mobile_register(server, name, &error)) { return id }
            throw NuviraError(message: take(error) ?? "registration failed")
        }.value
    }
}

extension Nuvira {
    /// Whether the text is written as a server address (empty: the public server).
    static func serverValid(_ server: String) -> Bool { nuvira_mobile_server_valid(server) }

    /// Whether the server answers, off the main thread: nil, or why not (a message key).
    static func checkServer(_ server: String) async -> String? {
        await Task.detached(priority: .userInitiated) { take(nuvira_mobile_check_server(server)) }.value
    }
}

struct NuviraError: LocalizedError {
    let message: String
    var errorDescription: String? { message }
}

/// The share as the extension last saw it, for the app's screen.
struct ShareStatus: Codable, Equatable {
    enum State: String, Codable { case idle, offline, waiting, connected, locked }
    var state: State = .idle
    var id: String?
    var viewer: String?
    var reason: String?

    var sharing: Bool { state != .idle && state != .locked }

    /// Why the server is not reached while sharing (`.offline`), in words: only a
    /// mapped message key of the core ("@net.offline", "@net.tls"...), never a raw
    /// error. Gone once the server answers ("online" starts a new status).
    var offlineReason: String? {
        guard state == .offline, let reason, reason.hasPrefix("@") else { return nil }
        return L10n.t(reason)
    }

    static var current: ShareStatus {
        get {
            guard let data = Nuvira.defaults.data(forKey: "status"),
                  let status = try? JSONDecoder().decode(ShareStatus.self, from: data) else { return ShareStatus() }
            return status
        }
        set {
            Nuvira.defaults.set(try? JSONEncoder().encode(newValue), forKey: "status")
            Signal.status.post()
        }
    }
}

/// The sign of life of the share: the extension can be killed at any moment (memory,
/// the system) without a word, and its last status would stay "sharing" for ever. It
/// writes the time here every few seconds; the app, on its own, takes a share without
/// a recent one for over.
enum ShareBeat {
    static let every: TimeInterval = 3
    /// Well over a late write (a busy phone, the up to 4 s that stopping takes).
    static let limit: TimeInterval = 15
    private static let key = "shareBeat"

    static func post() { Nuvira.defaults.set(Date().timeIntervalSince1970, forKey: key) }

    /// Never written (a version without it), too old, or in the future (the clock was
    /// set back: the next beat, if there is one, puts it right).
    static var missing: Bool {
        let last = Nuvira.defaults.double(forKey: key)
        return abs(Date().timeIntervalSince1970 - last) > limit
    }

    /// Calls `beat` now and then every few seconds, on a queue of its own, until the
    /// timer returned is cancelled.
    static func start(_ beat: @escaping () -> Void) -> DispatchSourceTimer {
        let timer = DispatchSource.makeTimerSource(queue: DispatchQueue(label: "dev.nuvirahub.beat"))
        timer.schedule(deadline: .now() + every, repeating: every)
        timer.setEventHandler(handler: beat)
        timer.resume()
        return timer
    }
}

struct ChatLine: Codable, Equatable, Identifiable {
    var id = UUID()
    var fromTechnician: Bool
    var text: String
}

/// The chat of the session in progress, and the messages the app wrote that the
/// extension has not sent yet.
enum ChatStore {
    static var lines: [ChatLine] {
        get {
            guard let data = Nuvira.defaults.data(forKey: "chat"),
                  let lines = try? JSONDecoder().decode([ChatLine].self, from: data) else { return [] }
            return lines
        }
        set { Nuvira.defaults.set(try? JSONEncoder().encode(Array(newValue.suffix(200))), forKey: "chat") }
    }

    static func takeOutbox() -> [String] {
        let out = Nuvira.defaults.stringArray(forKey: "outbox") ?? []
        Nuvira.defaults.removeObject(forKey: "outbox")
        return out
    }

    static func send(_ text: String) {
        Nuvira.defaults.set((Nuvira.defaults.stringArray(forKey: "outbox") ?? []) + [text], forKey: "outbox")
        lines.append(ChatLine(fromTechnician: false, text: text))
        Signal.outbox.post()
        Signal.status.post()
    }
}

/// Darwin notifications between the app and the extension (no payload: the data
/// is in the App Group).
enum Signal: String {
    /// Extension -> app: status or chat changed.
    case status = "dev.nuvirahub.app.status"
    /// App -> extension: messages to send.
    case outbox = "dev.nuvirahub.app.outbox"
    /// App -> extension: end the session in progress.
    case endSession = "dev.nuvirahub.app.end-session"
    /// App -> extension: stop sharing (one tap, without the system's picker).
    case stopShare = "dev.nuvirahub.app.stop-share"

    func post() {
        CFNotificationCenterPostNotification(
            CFNotificationCenterGetDarwinNotifyCenter(), CFNotificationName(rawValue as CFString), nil, nil, true)
    }

    /// Calls `handler` on the main queue at every post, as long as the returned
    /// token is kept.
    func observe(_ handler: @escaping () -> Void) -> SignalObserver {
        SignalObserver(name: rawValue, handler: handler)
    }
}

final class SignalObserver {
    private let name: String
    private let handler: () -> Void

    init(name: String, handler: @escaping () -> Void) {
        self.name = name
        self.handler = handler
        let observer = Unmanaged.passUnretained(self).toOpaque()
        CFNotificationCenterAddObserver(
            CFNotificationCenterGetDarwinNotifyCenter(), observer,
            { _, observer, _, _, _ in
                guard let observer else { return }
                let me = Unmanaged<SignalObserver>.fromOpaque(observer).takeUnretainedValue()
                DispatchQueue.main.async { me.handler() }
            },
            name as CFString, nil, .deliverImmediately)
    }

    deinit {
        CFNotificationCenterRemoveObserver(
            CFNotificationCenterGetDarwinNotifyCenter(), Unmanaged.passUnretained(self).toOpaque(),
            CFNotificationName(name as CFString), nil)
    }
}
