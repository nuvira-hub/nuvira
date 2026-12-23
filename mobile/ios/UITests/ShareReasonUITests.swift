// The Share tab while sharing and the server is not reached: under "Sharing: no
// connection to the server yet" the reason in words (a mapped @net.* text of the
// core, never a raw error), gone once the server answers. The simulator cannot run
// the broadcast extension: the DEBUG app runs the core's share itself (-uiTestShare,
// UITestShare.swift). TEST_RUNNER_ variables: SERVER (the server the share uses),
// LANG (en, it...), CASE (a name for the screenshots), REASON (the text expected,
// optional), CLEARS=1 (the server comes up during the test: the reason must go),
// SHOTS (a folder on the Mac for the screenshots; optional).

import XCTest

final class ShareReasonUITests: XCTestCase {
    private var app: XCUIApplication!
    private let env = ProcessInfo.processInfo.environment

    private func arg(_ name: String, _ fallback: String = "") -> String { env[name] ?? fallback }

    override func setUpWithError() throws {
        continueAfterFailure = false
        let server = arg("SERVER")
        try XCTSkipIf(server.isEmpty, "no SERVER")
        let lang = arg("LANG", "en")
        app = XCUIApplication()
        app.launchArguments = [
            "-uiTestServer", server, "-uiTestShare", "-tab", "0", "-AppleLanguages", "(\(lang))", "-AppleLocale", lang,
        ]
        app.launch()
    }

    override func tearDownWithError() throws {
        app?.terminate()
    }

    func testOfflineReason() {
        let name = arg("CASE", "offline")
        let reason = app.staticTexts["shareOfflineReason"]
        XCTAssertTrue(reason.waitForExistence(timeout: 90), "the reason under the status line")
        let text = reason.label
        let expected = arg("REASON")
        if !expected.isEmpty { XCTAssertEqual(text, expected) }
        for raw in ["os error", "failed to", "fingerprint", "lookup", "nodename", "quic", "device key"] {
            XCTAssertFalse(text.lowercased().contains(raw), "raw error on screen: \(text)")
        }
        XCTAssertTrue(app.staticTexts["shareStatus"].exists || app.otherElements["shareStatus"].exists, "the status line")
        shot("share-\(name)")
        guard arg("CLEARS") == "1" else { return }
        // The server comes up: the share registers, the reason goes.
        expectation(for: NSPredicate(format: "exists == false"), evaluatedWith: reason)
        waitForExpectations(timeout: 120)
        sleep(1)
        shot("share-\(name)-cleared")
    }

    private func shot(_ name: String) {
        let screenshot = app.screenshot()
        let attachment = XCTAttachment(screenshot: screenshot)
        attachment.name = name
        attachment.lifetime = .keepAlways
        add(attachment)
        let dir = arg("SHOTS")
        if !dir.isEmpty {
            try? screenshot.pngRepresentation.write(
                to: URL(fileURLWithPath: dir).appendingPathComponent("\(name)-\(arg("LANG", "en")).png"))
        }
    }
}
