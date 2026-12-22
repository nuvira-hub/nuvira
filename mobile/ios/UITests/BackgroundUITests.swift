// A session with the app sent to the background and back, in the simulator, against a
// real computer (English texts). As SessionMenuUITests, with TEST_RUNNER_TARGET,
// TEST_RUNNER_PASSWORD, TEST_RUNNER_SERVER; TEST_RUNNER_LONG=1 for the test of more than
// 5 minutes away. What the computer saw (the session lost, reopened, ended) is checked in
// the agent's log by whoever runs them.

import XCTest

final class BackgroundUITests: XCTestCase {
    private var app: XCUIApplication!
    private let env = ProcessInfo.processInfo.environment

    private func arg(_ name: String) -> String { env["TEST_RUNNER_" + name] ?? env[name] ?? "" }

    override func setUpWithError() throws {
        continueAfterFailure = false
        let target = arg("TARGET")
        try XCTSkipIf(target.isEmpty, "no TARGET")
        app = XCUIApplication()
        app.launchArguments = [
            "-uiTestServer", arg("SERVER"), "-tab", "1", "-gesturesHidden", "YES",
            "-sessionSound", "NO", "-sessionQuality", "balanced", "-AppleLanguages", "(en)", "-AppleLocale", "en_US",
        ]
        app.launch()
        let id = app.textFields["computerID"]
        XCTAssertTrue(id.waitForExistence(timeout: 20))
        id.tap()
        id.typeText(target)
        let password = app.secureTextFields["password"]
        password.tap()
        password.typeText(arg("PASSWORD"))
        app.buttons["connect"].tap()
        XCTAssertTrue(app.buttons["More"].waitForExistence(timeout: 60), "connected")
        sleep(3)
    }

    override func tearDownWithError() throws {
        if let app, app.buttons["Disconnect"].exists { app.buttons["Disconnect"].tap() }
        sleep(1)
        app?.terminate()
    }

    /// Away for 10 s (within the time iOS lets the app run): the session simply goes on.
    func test01ShortAway() {
        XCUIDevice.shared.press(.home)
        sleep(10)
        app.activate()
        XCTAssertTrue(app.buttons["More"].waitForExistence(timeout: 5), "the session is still there")
        XCTAssertFalse(app.staticTexts["Session ended"].exists)
        attach("back after 10 s")
    }

    /// Away for 90 s: iOS suspends the app, the computer sees the connection lost; back in
    /// the app the session is reopened by itself (the computer's token), no tap needed.
    func test02SuspendedAway() {
        XCUIDevice.shared.press(.home)
        sleep(90)
        app.activate()
        let back = NSPredicate(format: "label BEGINSWITH 'Reconnected to'")
        let reconnected = app.staticTexts.matching(back).firstMatch
        XCTAssertTrue(reconnected.waitForExistence(timeout: 45), "reopened (Reconnected to …)")
        XCTAssertTrue(app.buttons["More"].waitForExistence(timeout: 10), "the session page again")
        attach("back after 90 s")
    }

    /// Away for more than 5 minutes: on return the session has ended, with the reason.
    func test03LongAway() throws {
        try XCTSkipIf(arg("LONG") != "1", "TEST_RUNNER_LONG=1 not given")
        XCUIDevice.shared.press(.home)
        sleep(5 * 60 + 20)
        app.activate()
        XCTAssertTrue(app.staticTexts["Session ended"].waitForExistence(timeout: 15), "the session ended alert")
        let reason = NSPredicate(format: "label CONTAINS 'stayed in the background too long'")
        XCTAssertTrue(app.staticTexts.matching(reason).firstMatch.exists, "the reason")
        attach("back after 5 min 20 s")
        XCTAssertFalse(app.buttons["More"].exists)
    }

    private func attach(_ name: String) {
        let shot = XCTAttachment(screenshot: app.screenshot())
        shot.name = name
        shot.lifetime = .keepAlways
        add(shot)
    }
}
