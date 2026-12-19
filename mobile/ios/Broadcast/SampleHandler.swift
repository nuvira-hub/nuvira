// The broadcast upload extension: runs while the person shares the screen
// (started from the system picker), registers the phone on the server through the
// Rust core and sends the encoded screen to the technician who gave the password.

import NuviraMobile
import ReplayKit
import UIKit

final class SampleHandler: RPBroadcastSampleHandler {
    private var share: OpaquePointer?
    private let encoder = ScreenEncoder()
    private var observers: [SignalObserver] = []
    private var status = ShareStatus()

    override func broadcastStarted(withSetupInfo setupInfo: [String: NSObject]?) {
        Nuvira.start(logName: "broadcast.log")
        ChatStore.lines = []
        _ = ChatStore.takeOutbox()
        update { $0 = ShareStatus(state: .offline, id: Nuvira.cachedID) }
        let context = Unmanaged.passUnretained(self).toOpaque()
        share = nuvira_share_start(Nuvira.server, Nuvira.deviceName, Nuvira.password, { context, json in
            guard let context, let json else { return }
            let me = Unmanaged<SampleHandler>.fromOpaque(context).takeUnretainedValue()
            me.handle(String(cString: json))
        }, context)
        encoder.onFrame = { [weak self] frame in self?.send(frame) }
        // The app writes chat messages and may end the session.
        observers = [
            Signal.outbox.observe { [weak self] in
                guard let share = self?.share else { return }
                for text in ChatStore.takeOutbox() { nuvira_share_chat(share, text) }
            },
            Signal.endSession.observe { [weak self] in
                if let share = self?.share { nuvira_share_end_session(share) }
            },
            Signal.stopShare.observe { [weak self] in
                DispatchQueue.main.async { self?.finish(L10n.t("mobile.share_stopped"), state: .idle) }
            },
        ]
    }

    override func broadcastFinished() {
        stop()
        // A new password for the next share.
        Nuvira.password = Nuvira.newPassword()
        update { $0 = ShareStatus(state: .idle, id: $0.id) }
    }

    override func processSampleBuffer(_ sampleBuffer: CMSampleBuffer, with sampleBufferType: RPSampleBufferType) {
        guard sampleBufferType == .video, let share, nuvira_share_wants_frames(share),
              let pixels = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
        var orientation = CGImagePropertyOrientation.up
        if let raw = CMGetAttachment(sampleBuffer, key: RPVideoSampleOrientationKey as CFString, attachmentModeOut: nil)
            as? NSNumber, let value = CGImagePropertyOrientation(rawValue: raw.uint32Value) {
            orientation = value
        }
        encoder.encode(pixels, orientation: orientation)
    }

    /// Ends the broadcast from here (the system shows `message`), with a new password.
    private func finish(_ message: String, state: ShareStatus.State) {
        guard share != nil else { return }
        stop()
        Nuvira.password = Nuvira.newPassword()
        update { $0 = ShareStatus(state: state, id: $0.id) }
        let error = NSError(domain: "dev.nuvirahub.app", code: 1,
                            userInfo: [NSLocalizedDescriptionKey: message])
        finishBroadcastWithError(error)
    }

    private func stop() {
        observers = []
        encoder.onFrame = nil
        if let share {
            // No callback runs after this returns.
            nuvira_share_stop(share)
        }
        share = nil
        encoder.stop()
    }

    private func send(_ frame: EncodedFrame) {
        guard let share else { return }
        let empty = Data()
        let sps = frame.sps ?? empty
        let pps = frame.pps ?? empty
        frame.avcc.withUnsafeBytes { avcc in
            sps.withUnsafeBytes { sps in
                pps.withUnsafeBytes { pps in
                    nuvira_share_frame(
                        share,
                        avcc.bindMemory(to: UInt8.self).baseAddress, avcc.count, UInt32(frame.lengthSize),
                        sps.bindMemory(to: UInt8.self).baseAddress, sps.count,
                        pps.bindMemory(to: UInt8.self).baseAddress, pps.count,
                        frame.keyframe, UInt32(frame.width), UInt32(frame.height),
                        frame.captureMicros, frame.encodeMicros)
                }
            }
        }
    }

    private func update(_ change: (inout ShareStatus) -> Void) {
        change(&status)
        ShareStatus.current = status
    }

    /// An event of the core (its threads).
    private func handle(_ json: String) {
        guard let data = json.data(using: .utf8),
              let event = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let type = event["type"] as? String else { return }
        switch type {
        case "keyframe":
            encoder.requestKeyframe()
        case "online":
            DispatchQueue.main.async { self.update { $0 = ShareStatus(state: .waiting, id: event["id"] as? String) } }
        case "offline":
            DispatchQueue.main.async {
                self.update { $0.state = .offline; $0.reason = event["reason"] as? String }
            }
        case "connected":
            DispatchQueue.main.async {
                ChatStore.lines = []
                self.update { $0.state = .connected; $0.viewer = event["viewer"] as? String }
            }
        case "ended":
            DispatchQueue.main.async {
                self.update { $0.state = .waiting; $0.viewer = nil; $0.reason = event["reason"] as? String }
            }
        case "chat":
            if let text = event["text"] as? String {
                DispatchQueue.main.async {
                    ChatStore.lines.append(ChatLine(fromTechnician: true, text: text))
                    Signal.status.post()
                }
            }
        case "locked":
            DispatchQueue.main.async {
                // Not on the core's thread here: stopping is allowed.
                self.finish(L10n.t("mobile.locked"), state: .locked)
            }
        default:
            break
        }
    }
}
