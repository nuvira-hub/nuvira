// The phone as a viewer: one session with a computer through the Rust core
// (client/mobile, view.rs). Events come as JSON, frames as H.264 in AVCC that
// VideoToolbox decodes in an AVSampleBufferDisplayLayer.

import AVFoundation
import CoreMedia
import Foundation
import NuviraMobile
import UIKit
import VideoToolbox

struct RemoteDisplay: Identifiable, Equatable {
    let index: UInt32
    let name: String
    let width: Int
    let height: Int
    let primary: Bool
    var id: UInt32 { index }
}

/// The computer streams all its screens at once (Displays.current).
let allDisplays: UInt32 = 65535

/// What the computer can do for the session menu (its Hello).
struct Offers: Equatable {
    var restart = false
    var privacy = false
    var audio = false
    var resolution = false
    var files = false
    var paste = false
}

/// What the person there allows in this session.
struct Allowed: Equatable {
    var input = true
    var clipboard = true
    var files = true
    var resolution = true
    var audio = true
}

struct RemoteEntry: Identifiable, Equatable {
    let name: String
    let path: String
    let dir: Bool
    let size: Int64
    var id: String { path }
}

struct RemoteFolder: Equatable {
    let path: String
    let entries: [RemoteEntry]
    let error: String
}

/// A file going to or coming from the computer.
@MainActor
final class Transfer: ObservableObject, Identifiable {
    let id: Int
    let name: String
    let upload: Bool
    @Published var done: Int64 = 0
    @Published var total: Int64 = 0

    init(id: Int, name: String, upload: Bool, total: Int64) {
        self.id = id
        self.name = name
        self.upload = upload
        self.total = total
    }
}

@MainActor
final class ViewerSession: ObservableObject, Identifiable {
    enum Phase: Equatable {
        case connecting
        case pending
        case code
        case connected
        /// The computer is restarting: the session comes back by itself.
        case restarting
        /// The connection was lost: the session is reopened with the computer's token.
        case reconnecting
        /// The reason ('@' message key or text); empty when the phone ended it.
        case ended(String)
    }

    let id = UUID()
    let target: String
    let renderer = VideoRenderer()
    @Published private(set) var phase: Phase = .connecting
    @Published private(set) var agent = ""
    @Published private(set) var remoteOS = ""
    @Published private(set) var direct = false
    @Published private(set) var takesText = true
    @Published private(set) var secureAttention = false
    /// The picture's size in pixels.
    @Published private(set) var size = CGSize(width: 16, height: 9)
    @Published private(set) var displays: [RemoteDisplay] = []
    @Published private(set) var currentDisplay: UInt32 = 0
    @Published private(set) var chat: [ChatLine] = []
    @Published var chatOpen = false
    /// The numbers, apart: they change every 2 s and would redraw the whole page
    /// (an open menu pulsed with them, build 21).
    let stats = StatsLine()
    /// The session reached the computer (for the recent list).
    @Published private(set) var reached = false
    @Published private(set) var offers = Offers()
    @Published private(set) var allowed = Allowed()
    @Published private(set) var privacy = false
    /// The computer's sound played here (kept for the next sessions).
    @Published private(set) var sound = UserDefaults.standard.object(forKey: "sessionSound") as? Bool ?? true
    /// "sharp", "balanced" or "fast" (kept for the next sessions).
    @Published private(set) var quality = UserDefaults.standard.string(forKey: "sessionQuality") ?? "balanced"
    /// The computer's resolution adapted to this phone.
    @Published private(set) var adapted = false
    /// A short message over the screen (results of the menu), or nil.
    @Published var notice: String?
    /// Asked to confirm a restart: the others signed in there (nil: not asked).
    @Published var restartOthers: [String]?
    /// The folder of the computer shown in the files sheet (nil: none yet).
    @Published private(set) var folder: RemoteFolder?
    @Published var filesOpen = false
    @Published private(set) var transfers: [Transfer] = []
    private var nextId = 1
    private var listId = 0
    /// Where each download is written (the app's Documents: the Files app shows them).
    private var downloads: [Int: URL] = [:]

    private var handle: OpaquePointer?
    private var bridge: Unmanaged<Bridge>?

    init(target: String) {
        self.target = target
    }

    var open: Bool { handle != nil }

    func start(password: String) {
        guard handle == nil else { return }
        // Closures made here run on the main queue (as SignalObserver's handlers).
        let deliver: (Data) -> Void = { [weak self] json in self?.handle(event: json) }
        let keyframe: () -> Void = { [weak self] in self?.requestKeyframe() }
        let bridge = Unmanaged.passRetained(Bridge(deliver: deliver, renderer: renderer))
        self.bridge = bridge
        renderer.onBroken = { DispatchQueue.main.async(execute: keyframe) }
        // A TestFlight build can be told to use the relay only, to try it where the
        // direct way would always win (the transport reads NUVIRA_FORCE_RELAY).
        if TestBuild.active && UserDefaults.standard.bool(forKey: TestBuild.forceRelayKey) {
            setenv("NUVIRA_FORCE_RELAY", "1", 1)
        } else {
            unsetenv("NUVIRA_FORCE_RELAY")
        }
        // Signed in to the address book (NuviraHub Pro): the server's rules and its
        // session log name the account, as with the desktop viewer.
        let token = AccountToken.get(server: Nuvira.server) ?? ""
        handle = nuvira_view_start(
            Nuvira.server, Nuvira.deviceName, target, password, token, viewEvent, viewFrame, bridge.toOpaque())
        if handle == nil {
            bridge.release()
            self.bridge = nil
            phase = .ended("@mobile.connect_failed")
            return
        }
        nuvira_view_set_audio(handle, viewAudio, bridge.toOpaque())
    }

    /// Ends the session (the computer is told) without holding up the screen;
    /// `reason` ('@' key) when the phone ended it by itself (too long away).
    func stop(reason: String = "") {
        guard let handle else { return }
        self.handle = nil
        let bridge = self.bridge
        self.bridge = nil
        endBackgroundTask()
        if case .ended = phase {} else { phase = .ended(reason) }
        DispatchQueue.global(qos: .userInitiated).async {
            nuvira_view_stop(handle)
            bridge?.takeUnretainedValue().sound.stop()
            bridge?.release()
        }
    }

    // MARK: in the background

    /// How long a session may stay away (another app in front) and still be shown
    /// again, as on Android (owner, 2026-12-22): past it, it ends on return.
    static let awayLimit: TimeInterval = 5 * 60
    /// When the app went to the background (nil: in front).
    private(set) var awaySince: Date?
    private var backgroundTask: UIBackgroundTaskIdentifier = .invalid
    /// Adapted to this phone when the connection was lost: asked again once back.
    private var resolutionWanted = false
    /// The page's way to fit the computer's resolution to the screen again.
    var adaptAgain: (() -> Void)?

    /// The app went to the background: the session goes on for as long as iOS lets
    /// the app run (about 30 s), the picture not decoded. Then iOS suspends the app
    /// with the connection open: the computer sees it lost after 10 s and keeps the
    /// session for the token (2 minutes), and on return the core reopens it
    /// (view.rs), or the password does where no confirmation is needed.
    func enterBackground() {
        guard handle != nil, awaySince == nil else { return }
        awaySince = Date()
        renderer.hidden = true
        // Not reopened by the core past the limit (it may run a moment on return).
        command(["cmd": "away", "on": true, "limit_s": Int(Self.awayLimit)])
        endBackgroundTask()
        backgroundTask = UIApplication.shared.beginBackgroundTask(withName: "NuviraHub session") { [weak self] in
            // The time is up: the app is suspended as it is (no end: that would
            // make the computer drop the session instead of keeping it).
            NSLog("%@", "NuviraHub viewer: background time over, the app is suspended")
            self?.endBackgroundTask()
        }
        NSLog("%@", "NuviraHub viewer: in the background, \(Int(min(UIApplication.shared.backgroundTimeRemaining, 9999))) s granted")
    }

    /// Back in front: the picture again at once, or the end when away too long.
    func enterForeground() {
        endBackgroundTask()
        guard let since = awaySince else { return }
        awaySince = nil
        renderer.hidden = false
        let away = Date().timeIntervalSince(since)
        NSLog("%@", "NuviraHub viewer: back in front after \(Int(away)) s")
        if away > Self.awayLimit {
            stop(reason: "@mobile.background_ended")
            return
        }
        command(["cmd": "away", "on": false])
        requestKeyframe()
    }

    private func endBackgroundTask() {
        guard backgroundTask != .invalid else { return }
        UIApplication.shared.endBackgroundTask(backgroundTask)
        backgroundTask = .invalid
    }

    // MARK: session menu (view.rs Command)

    private func command(_ fields: [String: Any]) {
        guard let handle, let data = try? JSONSerialization.data(withJSONObject: fields),
              let json = String(data: data, encoding: .utf8) else { return }
        nuvira_view_command(handle, json)
    }

    /// Text to the computer's clipboard; `paste`: pasted where its cursor is.
    func sendClipboard(_ text: String, paste: Bool) {
        guard !text.isEmpty else { return }
        command(["cmd": "clipboard", "text": text, "paste": paste])
    }

    func choose(quality: String) {
        self.quality = quality
        UserDefaults.standard.set(quality, forKey: "sessionQuality")
        command(["cmd": "quality", "quality": quality])
    }

    /// The computer's screen at this size (pixels); 0 x 0: its own.
    func setResolution(width: Int, height: Int) {
        command(["cmd": "resolution", "width": width, "height": height])
    }

    func turn(privacy on: Bool) { command(["cmd": "privacy", "on": on]) }

    func turn(sound on: Bool) {
        sound = on
        UserDefaults.standard.set(on, forKey: "sessionSound")
        bridge?.takeUnretainedValue().sound.muted = !on
        command(["cmd": "audio", "on": on])
    }

    /// First who else is signed in there (restartOthers), then restart().
    func askRestart() { command(["cmd": "restart_check"]) }

    func restart() { command(["cmd": "restart"]) }

    func list(_ path: String) {
        listId = nextId
        nextId += 1
        command(["cmd": "list", "id": listId, "path": path])
    }

    /// A file of the computer into `to` here.
    func download(_ entry: RemoteEntry, to: URL) {
        let t = Transfer(id: nextId, name: entry.name, upload: false, total: entry.size)
        nextId += 1
        transfers.append(t)
        downloads[t.id] = to
        command(["cmd": "download", "id": t.id, "path": entry.path, "to": to.path])
    }

    /// The file `path` here to the computer's Downloads folder as `name`.
    func upload(path: String, name: String, size: Int64) {
        let t = Transfer(id: nextId, name: name, upload: true, total: size)
        nextId += 1
        transfers.append(t)
        command(["cmd": "upload", "id": t.id, "path": path, "name": name])
    }

    /// The picture as it is now (the next keyframe, decoded on its own).
    func screenshot(_ done: @escaping (CGImage?) -> Void) {
        renderer.capture { image in DispatchQueue.main.async { done(image) } }
        requestKeyframe()
    }

    // MARK: input

    func move(_ point: CGPoint) {
        guard let handle else { return }
        nuvira_view_mouse_move(handle, Float(point.x), Float(point.y))
    }

    /// 1 left, 2 right, 3 middle.
    func button(_ button: Int32, down: Bool) {
        guard let handle else { return }
        nuvira_view_mouse_button(handle, button, down)
    }

    func click(_ button: Int32 = 1) {
        self.button(button, down: true)
        self.button(button, down: false)
    }

    func wheel(dx: Int32, dy: Int32) {
        guard let handle, dx != 0 || dy != 0 else { return }
        nuvira_view_wheel(handle, dx, dy)
    }

    func key(_ code: String, down: Bool) {
        guard let handle else { return }
        nuvira_view_key(handle, code, down)
    }

    func press(_ code: String) {
        key(code, down: true)
        key(code, down: false)
    }

    func type(_ text: String) {
        guard let handle, !text.isEmpty else { return }
        if takesText {
            nuvira_view_text(handle, text)
            return
        }
        // Older computers take only keys: what has one.
        for character in text {
            if let code = KeyCodes.code(character: character) {
                let shifted = character.isUppercase
                if shifted { key("ShiftLeft", down: true) }
                press(code)
                if shifted { key("ShiftLeft", down: false) }
            }
        }
    }

    func ctrlAltDel() {
        guard let handle else { return }
        nuvira_view_secure_attention(handle)
    }

    func select(display: UInt32) {
        guard let handle else { return }
        nuvira_view_select_display(handle, display)
    }

    func requestKeyframe() {
        guard let handle else { return }
        nuvira_view_request_keyframe(handle)
    }

    func give(code: String) {
        guard let handle else { return }
        nuvira_view_code(handle, code)
        phase = .connecting
    }

    func send(chat text: String) {
        let text = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let handle, !text.isEmpty else { return }
        nuvira_view_chat(handle, text)
        chat.append(ChatLine(fromTechnician: false, text: text))
    }

    // MARK: events

    private func handle(event json: Data) {
        guard let event = try? JSONSerialization.jsonObject(with: json) as? [String: Any],
              let type = event["type"] as? String else { return }
        let int = { (key: String) in (event[key] as? NSNumber)?.intValue ?? 0 }
        let flag = { (key: String) in event[key] as? Bool ?? false }
        switch type {
        case "connecting":
            if phase != .code { phase = .connecting }
        case "pending":
            phase = .pending
        case "code_required":
            phase = .code
        case "connected":
            agent = event["agent"] as? String ?? ""
            remoteOS = event["os"] as? String ?? ""
            direct = event["direct"] as? Bool ?? false
            takesText = event["text"] as? Bool ?? false
            secureAttention = event["secure_attention"] as? Bool ?? false
            size = CGSize(width: max(1, int("width")), height: max(1, int("height")))
            offers = Offers(
                restart: flag("restart"), privacy: flag("privacy"), audio: flag("audio"),
                resolution: flag("resolution"), files: flag("files"), paste: flag("paste"))
            let back = phase == .restarting
            let reopened = phase == .reconnecting
            reached = true
            phase = .connected
            privacy = false
            adapted = false
            NSLog("%@", "NuviraHub viewer: connected to \(agent) (\(remoteOS)), \(int("width"))x\(int("height")), \(direct ? "direct" : "relayed"), \(offers)")
            // The choices kept from the last sessions.
            if quality != "balanced" { command(["cmd": "quality", "quality": quality]) }
            bridge?.takeUnretainedValue().sound.muted = !sound
            if offers.audio && !sound { command(["cmd": "audio", "on": false]) }
            if back { notice = L10n.t("viewer.restart_back") }
            if reopened {
                notice = L10n.t("viewer.lost_back", ["agent": agent])
                // Its settings as they were: the picture fitted to this phone again.
                if resolutionWanted { adaptAgain?() }
            }
        case "permissions":
            allowed = Allowed(
                input: flag("input"), clipboard: flag("clipboard"), files: flag("files"),
                resolution: flag("resolution"), audio: flag("audio"))
        case "clipboard":
            // Text copied on the computer: on this phone's clipboard (the app is in front).
            UIPasteboard.general.string = event["text"] as? String ?? ""
            notice = L10n.t("mobile.clipboard_received")
        case "restart_users":
            restartOthers = event["others"] as? [String] ?? []
        case "restart":
            let error = event["error"] as? String ?? ""
            if !flag("ok") {
                notice = L10n.t("viewer.restart_failed", ["reason": L10n.reason(error)])
            } else if !flag("reconnect") {
                notice = L10n.t("viewer.restarted", ["agent": agent])
            } else {
                notice = L10n.t("viewer.restarting")
            }
        case "reconnecting":
            NSLog("%@", "NuviraHub viewer: connection lost, reconnecting")
            resolutionWanted = adapted
            phase = .reconnecting
        case "restarting":
            NSLog("%@", "NuviraHub viewer: restarting, waiting for the computer")
            phase = .restarting
            bridge?.takeUnretainedValue().sound.stop()
        case "resolution":
            adapted = flag("adapted")
            let error = event["error"] as? String ?? ""
            NSLog("%@", "NuviraHub viewer: resolution \(int("width"))x\(int("height")) adapted=\(adapted) error=\(error)")
            if !error.isEmpty { notice = L10n.reason(error) }
        case "privacy":
            privacy = flag("on")
            let error = event["error"] as? String ?? ""
            let warning = event["warning"] as? String ?? ""
            NSLog("%@", "NuviraHub viewer: privacy mode on=\(privacy) error=\(error) warning=\(warning)")
            if !error.isEmpty {
                notice = L10n.t("viewer.privacy_failed", ["reason": L10n.reason(error)])
            } else if privacy && !warning.isEmpty {
                notice = L10n.t("viewer.privacy_on_limited", ["reason": L10n.reason(warning)])
            } else {
                notice = L10n.t(privacy ? "viewer.privacy_on" : "viewer.privacy_off")
            }
        case "folder":
            guard int("id") == listId else { return }
            let list = event["entries"] as? [[String: Any]] ?? []
            folder = RemoteFolder(
                path: event["path"] as? String ?? "",
                entries: list.map { e in
                    RemoteEntry(
                        name: e["name"] as? String ?? "", path: e["path"] as? String ?? "",
                        dir: e["dir"] as? Bool ?? false, size: (e["size"] as? NSNumber)?.int64Value ?? 0)
                },
                error: event["error"] as? String ?? "")
        case "transfer":
            if let t = transfers.first(where: { $0.id == int("id") }) {
                t.done = (event["done"] as? NSNumber)?.int64Value ?? 0
                t.total = (event["total"] as? NSNumber)?.int64Value ?? 0
            }
        case "transfer_done":
            guard let t = transfers.first(where: { $0.id == int("id") }) else { return }
            transfers.removeAll { $0.id == t.id }
            let message = event["message"] as? String ?? ""
            let to = downloads.removeValue(forKey: t.id)
            NSLog("%@", "NuviraHub viewer: transfer \(t.id) \(t.upload ? "to" : "from") the computer: \(t.name) ok=\(flag("ok")) \(message)")
            if !flag("ok") {
                notice = L10n.t("viewer.file_failed", ["name": t.name, "reason": L10n.reason(message)])
            } else if t.upload {
                notice = L10n.t("viewer.file_arrived", [
                    "name": t.name, "folder": message.hasPrefix("@") ? L10n.t(message) : message,
                ])
            } else {
                notice = L10n.t("mobile.file_saved", [
                    "name": to?.lastPathComponent ?? t.name, "folder": L10n.t("mobile.files_app_folder"),
                ])
            }
        case "format":
            size = CGSize(width: max(1, int("width")), height: max(1, int("height")))
        case "displays":
            let list = event["displays"] as? [[String: Any]] ?? []
            displays = list.map { d in
                RemoteDisplay(
                    index: (d["index"] as? NSNumber)?.uint32Value ?? 0, name: d["name"] as? String ?? "",
                    width: (d["width"] as? NSNumber)?.intValue ?? 0, height: (d["height"] as? NSNumber)?.intValue ?? 0,
                    primary: d["primary"] as? Bool ?? false)
            }
            currentDisplay = (event["current"] as? NSNumber)?.uint32Value ?? 0
        case "chat":
            chat.append(ChatLine(fromTechnician: true, text: event["text"] as? String ?? ""))
            chatOpen = true
        case "stats":
            let fps = (event["fps"] as? NSNumber)?.doubleValue ?? 0
            stats.text = String(format: "%.0f fps · %d kbit/s · %d ms", fps, int("kbps"), int("rtt_ms"))
            NSLog("%@", "NuviraHub viewer stats: fps \(String(format: "%.1f", fps)) kbps \(int("kbps")) rtt \(int("rtt_ms")) latency \(int("latency_ms")) frames \(renderer.shown)")
        case "ended":
            let reason = event["reason"] as? String ?? ""
            NSLog("%@", "NuviraHub viewer: ended (\(reason))")
            if case .ended = phase {} else { phase = .ended(reason) }
        default:
            break
        }
    }
}

/// Switches meant for testing, shown only in TestFlight builds.
enum TestBuild {
    static let forceRelayKey = "forceRelay"
    static let active = Bundle.main.appStoreReceiptURL?.lastPathComponent == "sandboxReceipt"
}

/// The session's numbers, observed only by the line that shows them.
@MainActor
final class StatsLine: ObservableObject {
    @Published var text = ""
}

/// What the C callbacks reach, from the core's threads: the session's events (on
/// the main queue) and the renderer (on the spot: the buffers live only during the
/// call).
private final class Bridge {
    let deliver: (Data) -> Void
    let renderer: VideoRenderer
    let sound = SoundPlayer()

    init(deliver: @escaping (Data) -> Void, renderer: VideoRenderer) {
        self.deliver = deliver
        self.renderer = renderer
    }
}

private let viewEvent: nuvira_event_callback = { context, json in
    guard let context, let json else { return }
    let bridge = Unmanaged<Bridge>.fromOpaque(context).takeUnretainedValue()
    let data = Data(bytes: json, count: strlen(json))
    DispatchQueue.main.async { bridge.deliver(data) }
}

private let viewAudio: nuvira_audio_callback = { context, samples, count in
    guard let context, let samples, count > 0 else { return }
    Unmanaged<Bridge>.fromOpaque(context).takeUnretainedValue().sound.play(samples, count: count)
}

private let viewFrame: nuvira_frame_callback = { context, data, len, sps, spsLen, pps, ppsLen, keyframe in
    guard let context, let data, len > 0 else { return }
    let bridge = Unmanaged<Bridge>.fromOpaque(context).takeUnretainedValue()
    bridge.renderer.frame(
        data: data, len: len,
        sps: sps.map { Data(bytes: $0, count: spsLen) }, pps: pps.map { Data(bytes: $0, count: ppsLen) },
        keyframe: keyframe)
}

/// H.264 frames to the screen: VideoToolbox decodes them in the display layer, as
/// they come (no timing: the latest is shown at once).
final class VideoRenderer {
    let layer: AVSampleBufferDisplayLayer = {
        let layer = AVSampleBufferDisplayLayer()
        layer.videoGravity = .resize
        layer.backgroundColor = UIColor.black.cgColor
        return layer
    }()

    /// The decoder lost track: a keyframe is needed.
    var onBroken: (() -> Void)?
    /// The app is in the background: frames are dropped, none decoded (the display
    /// layer may fail there); back, the layer starts again from a keyframe.
    var hidden = false {
        didSet {
            if hidden || !oldValue { return }
            queue.async { [layer] in
                if #available(iOS 17.0, *) { layer.sampleBufferRenderer.flush() } else { layer.flush() }
            }
            waitKeyframe = true
            askedAt = Date()
        }
    }
    /// Back from `hidden`: nothing is shown before the next keyframe.
    private var waitKeyframe = false
    /// When a keyframe was last asked for while waiting: the computer takes one
    /// request a second, so a dropped one is asked again.
    private var askedAt = Date.distantPast
    private(set) var shown = 0
    private var format: CMVideoFormatDescription?
    private var sets: (Data, Data)?
    private let queue = DispatchQueue(label: "dev.nuvirahub.video")

    /// A screenshot asked for: the next keyframe decoded apart (the display layer
    /// gives no picture back).
    private var capturing: ((CGImage?) -> Void)?
    private let captureLock = NSLock()

    func capture(_ done: @escaping (CGImage?) -> Void) {
        captureLock.lock()
        capturing = done
        captureLock.unlock()
    }

    func frame(data: UnsafePointer<UInt8>, len: Int, sps: Data?, pps: Data?, keyframe: Bool) {
        if hidden { return }
        if waitKeyframe {
            if !keyframe {
                if Date().timeIntervalSince(askedAt) >= 1.5 {
                    askedAt = Date()
                    onBroken?()
                }
                return
            }
            waitKeyframe = false
        }
        if let sps, let pps, !sps.isEmpty, !pps.isEmpty, sets.map({ $0.0 != sps || $0.1 != pps }) ?? true {
            format = Self.format(sps: sps, pps: pps)
            sets = (sps, pps)
        }
        // Nothing to decode with before the first keyframe's parameter sets.
        guard let format, let sample = Self.sample(data: data, len: len, format: format) else { return }
        if keyframe {
            captureLock.lock()
            let done = capturing
            capturing = nil
            captureLock.unlock()
            if let done { done(Self.decode(sample, format: format)) }
        }
        shown += 1
        queue.async { [layer, weak self] in
            if #available(iOS 17.0, *) {
                let renderer = layer.sampleBufferRenderer
                if renderer.status == .failed {
                    renderer.flush()
                    self?.onBroken?()
                    if !keyframe { return }
                }
                renderer.enqueue(sample)
            } else {
                if layer.status == .failed {
                    layer.flush()
                    self?.onBroken?()
                    if !keyframe { return }
                }
                layer.enqueue(sample)
            }
        }
    }

    /// One keyframe to a picture, with a decoder of its own.
    private static func decode(_ sample: CMSampleBuffer, format: CMVideoFormatDescription) -> CGImage? {
        var session: VTDecompressionSession?
        let attributes = [kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA] as CFDictionary
        guard VTDecompressionSessionCreate(
            allocator: kCFAllocatorDefault, formatDescription: format, decoderSpecification: nil,
            imageBufferAttributes: attributes, outputCallback: nil, decompressionSessionOut: &session) == noErr,
            let session else { return nil }
        defer { VTDecompressionSessionInvalidate(session) }
        var image: CGImage?
        let status = VTDecompressionSessionDecodeFrame(session, sampleBuffer: sample, flags: [], infoFlagsOut: nil) {
            status, _, buffer, _, _ in
            guard status == noErr, let buffer else { return }
            VTCreateCGImageFromCVPixelBuffer(buffer, options: nil, imageOut: &image)
        }
        VTDecompressionSessionWaitForAsynchronousFrames(session)
        if status != noErr { NSLog("%@", "NuviraHub viewer: screenshot not decoded (\(status))") }
        return image
    }

    private static func format(sps: Data, pps: Data) -> CMVideoFormatDescription? {
        var format: CMFormatDescription?
        let status = sps.withUnsafeBytes { s in
            pps.withUnsafeBytes { p in
                let pointers = [s.bindMemory(to: UInt8.self).baseAddress!, p.bindMemory(to: UInt8.self).baseAddress!]
                let sizes = [sps.count, pps.count]
                return CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    allocator: kCFAllocatorDefault, parameterSetCount: 2, parameterSetPointers: pointers,
                    parameterSetSizes: sizes, nalUnitHeaderLength: 4, formatDescriptionOut: &format)
            }
        }
        if status != noErr { NSLog("%@", "NuviraHub viewer: parameter sets refused (\(status))") }
        return status == noErr ? format : nil
    }

    private static func sample(data: UnsafePointer<UInt8>, len: Int, format: CMVideoFormatDescription)
        -> CMSampleBuffer?
    {
        var block: CMBlockBuffer?
        guard CMBlockBufferCreateWithMemoryBlock(
            allocator: kCFAllocatorDefault, memoryBlock: nil, blockLength: len, blockAllocator: kCFAllocatorDefault,
            customBlockSource: nil, offsetToData: 0, dataLength: len, flags: kCMBlockBufferAssureMemoryNowFlag,
            blockBufferOut: &block) == noErr, let block,
            CMBlockBufferReplaceDataBytes(with: data, blockBuffer: block, offsetIntoDestination: 0, dataLength: len)
                == noErr else { return nil }
        var sample: CMSampleBuffer?
        var size = len
        guard CMSampleBufferCreateReady(
            allocator: kCFAllocatorDefault, dataBuffer: block, formatDescription: format, sampleCount: 1,
            sampleTimingEntryCount: 0, sampleTimingArray: nil, sampleSizeEntryCount: 1, sampleSizeArray: &size,
            sampleBufferOut: &sample) == noErr, let sample else { return nil }
        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: true),
           CFArrayGetCount(attachments) > 0
        {
            let dict = unsafeBitCast(CFArrayGetValueAtIndex(attachments, 0), to: CFMutableDictionary.self)
            CFDictionarySetValue(
                dict, Unmanaged.passUnretained(kCMSampleAttachmentKey_DisplayImmediately).toOpaque(),
                Unmanaged.passUnretained(kCFBooleanTrue).toOpaque())
        }
        return sample
    }
}

/// The computer's sound: 48 kHz stereo 16-bit samples, as they come, into an
/// AVAudioPlayerNode. At most about 200 ms waiting: more is dropped rather than
/// letting a delay build up.
final class SoundPlayer {
    var muted = false
    private let lock = NSLock()
    private var engine: AVAudioEngine?
    private var node: AVAudioPlayerNode?
    private let format = AVAudioFormat(commonFormat: .pcmFormatFloat32, sampleRate: 48_000, channels: 2, interleaved: false)!
    private var queued = 0
    private var packets = 0
    private var peak: Int16 = 0
    private var since = Date()
    /// No new engine before then: iOS refused the last one.
    private var retryAt = Date.distantPast
    /// A call, an alarm or Siri has the sound: no engine until it ends.
    private var interruption = false
    private var observers: [NSObjectProtocol] = []

    init() {
        let center = NotificationCenter.default
        observers.append(center.addObserver(
            forName: AVAudioSession.interruptionNotification, object: nil, queue: nil
        ) { [weak self] note in
            let type = (note.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt)
                .flatMap(AVAudioSession.InterruptionType.init(rawValue:))
            self?.interrupted(type == .began)
        })
        // iOS does not always tell the end: back in the app with nothing else playing,
        // it is over.
        observers.append(center.addObserver(
            forName: UIApplication.didBecomeActiveNotification, object: nil, queue: nil
        ) { [weak self] _ in
            guard let self, self.isInterrupted, !AVAudioSession.sharedInstance().isOtherAudioPlaying else { return }
            self.interrupted(false)
        })
    }

    deinit {
        observers.forEach(NotificationCenter.default.removeObserver)
    }

    private var isInterrupted: Bool {
        lock.lock()
        defer { lock.unlock() }
        return interruption
    }

    /// A call, an alarm, Siri: the engine goes, the first samples after the end make a new
    /// one. Not tried meanwhile: iOS may allow it (seen with a ringing timer), and the
    /// computer's sound would play over the alarm or the call.
    private func interrupted(_ on: Bool) {
        NSLog("%@", "NuviraHub viewer: sound interruption \(on ? "began" : "ended")")
        lock.lock()
        let old = on ? takeOut() : nil
        interruption = on
        retryAt = .distantPast
        lock.unlock()
        discard(old)
    }

    private static let retryAfter: TimeInterval = 3

    func play(_ samples: UnsafePointer<Int16>, count: Int) {
        if muted { return }
        lock.lock()
        defer { lock.unlock() }
        // Headphones put in or taken out (AVAudioEngineConfigurationChange), or an
        // interruption: the engine stopped by itself, a new one takes the new output.
        if let engine, !engine.isRunning { discard(takeOut()) }
        guard let node = node ?? start(), queued < 10 else { return }
        let frames = count / 2
        guard frames > 0, let buffer = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: AVAudioFrameCount(frames)),
              let channels = buffer.floatChannelData else { return }
        buffer.frameLength = AVAudioFrameCount(frames)
        for i in 0..<frames {
            channels[0][i] = Float(samples[2 * i]) / 32768
            channels[1][i] = Float(samples[2 * i + 1]) / 32768
            peak = max(peak, Self.magnitude(samples[2 * i]), Self.magnitude(samples[2 * i + 1]))
        }
        queued += 1
        node.scheduleBuffer(buffer) { [weak self, weak node] in
            guard let self else { return }
            self.lock.lock()
            // Not those of an engine already replaced: the count began again without them.
            if let node, node === self.node { self.queued -= 1 }
            self.lock.unlock()
        }
        // For the log (and the tests): how much and how loud, every 5 s.
        packets += 1
        if Date().timeIntervalSince(since) > 5 {
            NSLog("%@", "NuviraHub viewer: sound of the computer: \(packets) packets, peak \(peak)")
            packets = 0
            peak = 0
            since = Date()
        }
    }

    private static func magnitude(_ v: Int16) -> Int16 { v == Int16.min ? Int16.max : abs(v) }

    func stop() {
        lock.lock()
        let old = takeOut()
        lock.unlock()
        // Without the lock: node.stop() waits for the completion handlers, which take it.
        old?.node.stop()
        old?.engine.stop()
    }

    /// The engine no longer used, to be stopped without the lock. Called with the lock held.
    private func takeOut() -> (engine: AVAudioEngine, node: AVAudioPlayerNode)? {
        let old = (engine, node)
        engine = nil
        node = nil
        queued = 0
        guard let oldEngine = old.0, let oldNode = old.1 else { return nil }
        return (oldEngine, oldNode)
    }

    /// Stops an engine taken out on another queue: the caller may hold the lock, or be a
    /// notification of the audio system.
    private func discard(_ old: (engine: AVAudioEngine, node: AVAudioPlayerNode)?) {
        guard let old else { return }
        DispatchQueue.global(qos: .utility).async {
            old.node.stop()
            old.engine.stop()
        }
    }

    /// Called with the lock held.
    private func start() -> AVAudioPlayerNode? {
        guard !interruption, Date() >= retryAt else { return nil }
        do {
            // Played with the phone's other sounds, also in silent mode (as a video call).
            try AVAudioSession.sharedInstance().setCategory(.playback, options: [.mixWithOthers])
            try AVAudioSession.sharedInstance().setActive(true)
            let engine = AVAudioEngine()
            let node = AVAudioPlayerNode()
            engine.attach(node)
            engine.connect(node, to: engine.mainMixerNode, format: format)
            try engine.start()
            node.play()
            self.engine = engine
            self.node = node
            NSLog("%@", "NuviraHub viewer: sound of the computer: started")
            return node
        } catch {
            NSLog("%@", "NuviraHub viewer: no sound: \(error)")
            retryAt = Date().addingTimeInterval(Self.retryAfter)
            return nil
        }
    }
}
