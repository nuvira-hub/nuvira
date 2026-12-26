// UI tests only (DEBUG builds, launch argument -uiTestShare): the simulator cannot
// run the broadcast extension (ReplayKit), so the app itself starts the core's share,
// without frames, and writes the share's status as the extension does
// (Broadcast/SampleHandler.swift: "online" starts a new status, "offline" keeps the
// reason). The Share tab then shows what a real share shows while the server is
// not reached, and that it clears once the server answers.

#if DEBUG
import Foundation
import NuviraMobile

enum UITestShare {
    private static var share: OpaquePointer?
    private static var beat: DispatchSourceTimer?

    static func startIfAsked() {
        guard CommandLine.arguments.contains("-uiTestShare"), share == nil else { return }
        ShareBeat.post()
        beat = ShareBeat.start { ShareBeat.post() }
        ShareStatus.current = ShareStatus(state: .offline, id: Nuvira.cachedID)
        share = nuvira_share_start(Nuvira.server, Nuvira.deviceName, Nuvira.password, { _, json in
            guard let json else { return }
            UITestShare.handle(String(cString: json))
        }, nil)
    }

    private static func handle(_ json: String) {
        guard let data = json.data(using: .utf8),
              let event = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let type = event["type"] as? String else { return }
        // The type only: an event may hold the chat.
        NSLog("uiTestShare event %@", type)
        DispatchQueue.main.async {
            switch type {
            case "online":
                ShareStatus.current = ShareStatus(state: .waiting, id: event["id"] as? String)
            case "offline":
                var status = ShareStatus.current
                status.state = .offline
                status.reason = event["reason"] as? String
                ShareStatus.current = status
            default:
                break
            }
        }
    }
}
#endif
