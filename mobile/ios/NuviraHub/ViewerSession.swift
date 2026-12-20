// The phone as a viewer: one session with a computer through the Rust core
// (client/mobile, view.rs). Events come as JSON, frames as H.264 in AVCC that
// VideoToolbox decodes in an AVSampleBufferDisplayLayer.

import AVFoundation
import CoreMedia
import Foundation
import NuviraMobile
import UIKit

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

@MainActor
final class ViewerSession: ObservableObject, Identifiable {
    enum Phase: Equatable {
        case connecting
        case pending
        case code
        case connected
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
        }
    }

    /// Ends the session (the computer is told) without holding up the screen.
    func stop() {
        guard let handle else { return }
        self.handle = nil
        let bridge = self.bridge
        self.bridge = nil
        if case .ended = phase {} else { phase = .ended("") }
        DispatchQueue.global(qos: .userInitiated).async {
            nuvira_view_stop(handle)
            bridge?.release()
        }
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
            reached = true
            phase = .connected
            NSLog("%@", "NuviraHub viewer: connected to \(agent) (\(remoteOS)), \(int("width"))x\(int("height")), \(direct ? "direct" : "relayed")")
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
    private(set) var shown = 0
    private var format: CMVideoFormatDescription?
    private var sets: (Data, Data)?
    private let queue = DispatchQueue(label: "dev.nuvirahub.video")

    func frame(data: UnsafePointer<UInt8>, len: Int, sps: Data?, pps: Data?, keyframe: Bool) {
        if let sps, let pps, !sps.isEmpty, !pps.isEmpty, sets.map({ $0.0 != sps || $0.1 != pps }) ?? true {
            format = Self.format(sps: sps, pps: pps)
            sets = (sps, pps)
        }
        // Nothing to decode with before the first keyframe's parameter sets.
        guard let format, let sample = Self.sample(data: data, len: len, format: format) else { return }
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
