// The server field of the settings: an address that is not one, a server that does
// not answer the check (saved anyway), and what the address book then says. No
// computer needed. TEST_RUNNER_ variables: SERVER (a server that answers, the one
// the app starts with), LANG (en, it...), SHOTS (a folder on the Mac for the
// screenshots; optional).

import XCTest

final class ServerSettingsUITests: XCTestCase {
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
            "-uiTestServer", server, "-tab", "2", "-AppleLanguages", "(\(lang))", "-AppleLocale", lang,
        ]
        app.launch()
    }

    override func tearDownWithError() throws {
        app?.terminate()
    }

    func test01NotAnAddress() {
        openSettings()
        type("server asdf")
        XCTAssertFalse(app.buttons["settingsDone"].isEnabled, "Done waits for a valid address")
        shot("server-invalid")
        type("server.example.com:70000")
        XCTAssertFalse(app.buttons["settingsDone"].isEnabled)
        for valid in ["192.168.178.12:21116", "[2001:db8::1]:21116", ""] {
            type(valid)
            XCTAssertTrue(app.buttons["settingsDone"].isEnabled, "\(valid): \(app.textFields["serverField"].value ?? "")")
        }
    }

    func test02NotFoundSavedAnyway() {
        openSettings()
        type("nuvira-nowhere.invalid")
        app.buttons["settingsDone"].tap()
        XCTAssertTrue(app.buttons["serverSaveAnyway"].waitForExistence(timeout: 15), "the warning")
        shot("server-not-found")
        // Back to the field, then saved anyway.
        app.buttons["serverEdit"].tap()
        XCTAssertFalse(app.buttons["serverSaveAnyway"].exists)
        app.buttons["settingsDone"].tap()
        XCTAssertTrue(app.buttons["serverSaveAnyway"].waitForExistence(timeout: 15))
        app.buttons["serverSaveAnyway"].tap()
        XCTAssertFalse(app.textFields["serverField"].waitForExistence(timeout: 3), "settings closed")
        // The address book on that server: the reason in words, not the system's error.
        sleep(8)
        shot("book-not-found")
        let raw = app.staticTexts.containing(NSPredicate(format: "label CONTAINS[c] 'lookup' OR label CONTAINS[c] 'nodename'"))
        XCTAssertEqual(raw.count, 0, "no raw error on screen")
        // The Share tab: no ID on that server, and why.
        app.tabBars.buttons.element(boundBy: 0).tap()
        sleep(8)
        shot("share-not-found")
        XCTAssertEqual(raw.count, 0, "no raw error on screen")
    }

    func test03Refused() {
        openSettings()
        // Nobody listens there on the Mac the simulator runs on.
        type("127.0.0.1:9")
        app.buttons["settingsDone"].tap()
        XCTAssertTrue(app.buttons["serverSaveAnyway"].waitForExistence(timeout: 15), "the warning")
        shot("server-refused")
        app.buttons["serverEdit"].tap()
        type(arg("SERVER"))
        app.buttons["settingsDone"].tap()
        // A server that answers: saved without a warning (Done closes the settings).
        waitClosed()
    }

    func test04Answers() {
        openSettings()
        type(arg("SERVER").uppercased())
        app.buttons["settingsDone"].tap()
        // It answers: saved at once, the settings close.
        waitClosed()
    }

    private func waitClosed() {
        expectation(for: NSPredicate(format: "exists == false"), evaluatedWith: app.textFields["serverField"])
        waitForExpectations(timeout: 15)
        XCTAssertFalse(app.buttons["serverSaveAnyway"].exists, "no warning")
    }

    private func openSettings() {
        let gear = app.buttons["settings"].firstMatch
        XCTAssertTrue(gear.waitForExistence(timeout: 20))
        gear.tap()
        XCTAssertTrue(app.textFields["serverField"].waitForExistence(timeout: 5))
    }

    /// The field emptied, then `text` typed.
    private func type(_ text: String) {
        let field = app.textFields["serverField"]
        // At the end of the text: the deletes take all of it.
        field.coordinate(withNormalizedOffset: CGVector(dx: 0.97, dy: 0.5)).tap()
        let current = (field.value as? String) ?? ""
        field.typeText(String(repeating: XCUIKeyboardKey.delete.rawValue, count: current.count + 2))
        if !text.isEmpty { field.typeText(text) }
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
