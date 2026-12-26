// The broadcast upload extension: runs while the person shares the screen
// (started from the system picker), registers the phone on the server through the
// Rust core and sends the encoded screen to the technician who gave the password.

import NuviraMobile
import ReplayKit
import UIKit

final class SampleHandler: RPBroadcastSampleHandler {
    /// The core's share, only through `withShare` and `takeShare` (ReplayKit, the encoder
    /// and the main queue all use it): the core frees it when it is stopped.
    private var share: OpaquePointer?
    private let shareLock = NSLock()
    private let encoder = ScreenEncoder()
    private var observers: [SignalObserver] = []
    /// What the app shows; changed only by `update`, never again after the last one
    /// (`closed`), whatever was still on its way to the main queue.
    private var status = ShareStatus()
    private var closed = false
    private let statusLock = NSLock()
    private var password = ""
    private var beat: DispatchSourceTimer?

    override func broadcastStarted(withSetupInfo setupInfo: [String: NSObject]?) {
        Nuvira.start(logName: "broadcast.log")
        ChatStore.lines = []
        _ = ChatStore.takeOutbox()
        password = Nuvira.password
        // Before the status: the app takes a share without a sign of life for over.
        ShareBeat.post()
        update { $0 = ShareStatus(state: .offline, id: Nuvira.cachedID) }
        beat = ShareBeat.start { [weak self] in self?.alive() }
        // Set once, before any frame, and never changed: other threads read it.
        encoder.onFrame = { [weak self] frame in self?.send(frame) }
        let context = Unmanaged.passUnretained(self).toOpaque()
        let started = nuvira_share_start(Nuvira.server, Nuvira.deviceName, password, { context, json in
            guard let context, let json else { return }
            let me = Unmanaged<SampleHandler>.fromOpaque(context).takeUnretainedValue()
            me.handle(String(cString: json))
        }, context)
        shareLock.lock()
        share = started
        shareLock.unlock()
        // The app writes chat messages and may end the session.
        observers = [
            Signal.outbox.observe { [weak self] in
                self?.withShare { share in
                    for text in ChatStore.takeOutbox() { nuvira_share_chat(share, text) }
                }
            },
            Signal.endSession.observe { [weak self] in
                self?.withShare { nuvira_share_end_session($0) }
            },
            Signal.stopShare.observe { [weak self] in
                DispatchQueue.main.async { self?.finish(L10n.t("mobile.share_stopped"), state: .idle) }
            },
        ]
    }

    override func broadcastFinished() {
        stop()
        end(.idle)
    }

    override func processSampleBuffer(_ sampleBuffer: CMSampleBuffer, with sampleBufferType: RPSampleBufferType) {
        guard sampleBufferType == .video, withShare({ nuvira_share_wants_frames($0) }) == true,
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
        guard stop() else { return }
        end(state)
        let error = NSError(domain: "dev.nuvirahub.app", code: 1,
                            userInfo: [NSLocalizedDescriptionKey: message])
        finishBroadcastWithError(error)
    }

    /// The last status of this share, once, with a new password for the next one.
    private func end(_ state: ShareStatus.State) {
        update(last: true) {
            Nuvira.password = Nuvira.newPassword()
            $0 = ShareStatus(state: state, id: $0.id)
        }
    }

    /// Runs `body` with the share, unless it was taken to be stopped. The share cannot
    /// be stopped meanwhile. `body` must not wait for the main queue nor call `stop`; the
    /// core may call `handle` from inside it, which takes no lock on that thread.
    @discardableResult
    private func withShare<T>(_ body: (OpaquePointer) -> T) -> T? {
        shareLock.lock()
        defer { shareLock.unlock() }
        guard let share else { return nil }
        return body(share)
    }

    /// The share, for whoever stops it: once, and no `withShare` runs with it any more.
    private func takeShare() -> OpaquePointer? {
        shareLock.lock()
        defer { shareLock.unlock() }
        let taken = share
        share = nil
        return taken
    }

    /// False when it was stopped already (or never started).
    @discardableResult
    private func stop() -> Bool {
        guard let share = takeShare() else { return false }
        observers = []
        // Out of the lock: it waits for the callback in progress, up to a few seconds.
        // No callback runs after this returns; frames still in the encoder find no share.
        nuvira_share_stop(share)
        encoder.stop()
        return true
    }

    private func send(_ frame: EncodedFrame) {
        withShare { share in send(frame, to: share) }
    }

    private func send(_ frame: EncodedFrame, to share: OpaquePointer) {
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

    /// Changes what the app shows; `last`: the share is over, nothing changes it after.
    private func update(last: Bool = false, _ change: (inout ShareStatus) -> Void) {
        statusLock.lock()
        defer { statusLock.unlock() }
        guard !closed else { return }
        if last {
            closed = true
            beat?.cancel()
            beat = nil
        }
        change(&status)
        ShareStatus.current = status
    }

    /// The sign of life for the app (ShareBeat), from the timer's queue.
    private func alive() {
        statusLock.lock()
        defer { statusLock.unlock() }
        guard !closed else { return }
        ShareBeat.post()
        // The app took this share for over (this process was held up for long): it goes
        // on, with the password it started with.
        if ShareStatus.current.state == .idle {
            Nuvira.password = password
            ShareStatus.current = status
        }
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
                self.update {
                    ChatStore.lines = []
                    $0.state = .connected
                    $0.viewer = event["viewer"] as? String
                }
            }
        case "ended":
            DispatchQueue.main.async {
                self.update { $0.state = .waiting; $0.viewer = nil; $0.reason = event["reason"] as? String }
            }
        case "chat":
            if let text = event["text"] as? String {
                DispatchQueue.main.async {
                    self.update { _ in ChatStore.lines.append(ChatLine(fromTechnician: true, text: text)) }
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
