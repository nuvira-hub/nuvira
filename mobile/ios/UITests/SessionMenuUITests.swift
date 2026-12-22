// The session menu against a real computer, in the simulator (English texts).
// Each test opens its own session. What only the computer can tell (pasted text,
// the agent's log, files) is checked by tools/mobile-session-tests-ios.sh, which
// runs these tests one at a time with TEST_RUNNER_ variables:
//   TEST_RUNNER_TARGET, TEST_RUNNER_PASSWORD, TEST_RUNNER_SERVER; per test
//   TEST_RUNNER_CLIP_TEXT, TEST_RUNNER_DL_PATH (folders from the places, "/" apart),
//   TEST_RUNNER_DL_NAME, TEST_RUNNER_UP_NAME (a file in the app's Documents), TEST_RUNNER_RESTART.

import XCTest

final class SessionMenuUITests: XCTestCase {
    private var app: XCUIApplication!
    private let env = ProcessInfo.processInfo.environment

    private func arg(_ name: String) -> String { env[name] ?? "" }

    override func setUpWithError() throws {
        continueAfterFailure = false
        let target = arg("TARGET")
        try XCTSkipIf(target.isEmpty, "no TARGET")
        app = XCUIApplication()
        app.launchArguments = [
            "-uiTestServer", arg("SERVER"), "-tab", "1", "-gesturesHidden", "YES",
            "-sessionSound", "YES", "-sessionQuality", "balanced", "-AppleLanguages", "(en)", "-AppleLocale", "en_US",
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
        // The first picture.
        sleep(3)
    }

    override func tearDownWithError() throws {
        if let app, app.buttons["Disconnect"].exists { app.buttons["Disconnect"].tap() }
        sleep(1)
        app?.terminate()
    }

    func test01Menu() {
        menu()
        for item in ["Fit to screen", "Original size (1:1)", "Text to the PC", "Send files to the PC", "Files of the PC",
                     "Screenshot", "Quality and resolution", "Sound of the PC", "Restart the PC", "Chat", "Gestures",
                     "Statistics"]
        {
            XCTAssertTrue(element(item).waitForExistence(timeout: 3), "menu item \(item)")
        }
        XCTAssertFalse(element("Privacy mode (black screen)").exists, "privacy is not offered by the test computer")
        attach("menu")
    }

    /// Text copied on the computer (the script keeps copying it there) on the phone's
    /// clipboard; the script reads the simulator's clipboard afterwards.
    func test02ClipboardFromPc() {
        XCTAssertTrue(notice(startingWith: arg("CLIP_NOTICE")).waitForExistence(timeout: 40), "text from the computer")
        sleep(2)
    }

    func test03ClipboardPaste() { sendText(arg("CLIP_TEXT"), button: "Paste on the PC") }

    func test04ClipboardCopyOnly() { sendText(arg("CLIP_TEXT"), button: "Copy only") }

    func test05Screenshot() {
        menuItem("Screenshot")
        XCTAssertTrue(notice(startingWith: "Screenshot saved in NuviraHub (Files app)").waitForExistence(timeout: 15))
    }

    func test06Quality() {
        for quality in ["Sharp", "Smooth", "Balanced"] {
            menuItem("Quality and resolution")
            element(quality).tap()
            sleep(3)
        }
    }

    func test07Resolution() {
        menuItem("Quality and resolution")
        element("Fit to this device").tap()
        sleep(5)
        menuItem("Quality and resolution")
        element("Its own").tap()
        sleep(4)
    }

    func test08OneToOne() {
        let screen = app.otherElements["remoteScreen"]
        XCTAssertTrue(screen.waitForExistence(timeout: 5))
        let fitted = screen.frame.width
        menuItem("Original size (1:1)")
        sleep(1)
        let actual = screen.frame.width
        // One pixel of the computer on one of the screen.
        let expected = CGFloat(Double(arg("SCREEN_WIDTH")) ?? 1024) / UIScreen.main.scale
        XCTAssertEqual(actual, expected, accuracy: 2, "1:1 width (fitted \(fitted))")
        attach("one-to-one")
        // A drag moves the picture.
        let before = screen.frame.origin
        app.swipeRight()
        sleep(1)
        attach("one-to-one moved")
        menuItem("Fit to screen")
        sleep(1)
        XCTAssertEqual(screen.frame.width, fitted, accuracy: 2, "fitted again (1:1 moved from \(before))")
    }

    func test09Download() {
        menuItem("Files of the PC")
        XCTAssertTrue(app.staticTexts["Drives and folders"].waitForExistence(timeout: 15))
        for folder in arg("DL_PATH").split(separator: "/") {
            let row = scrolledTo(app.buttons.matching(NSPredicate(format: "label == %@", String(folder))).firstMatch)
            XCTAssertTrue(row.exists, "folder \(folder)")
            row.tap()
            sleep(1)
        }
        let name = arg("DL_NAME")
        let file = scrolledTo(app.buttons.matching(NSPredicate(format: "label BEGINSWITH %@", name + ",")).firstMatch)
        XCTAssertTrue(file.exists, "file \(name)")
        file.tap()
        XCTAssertTrue(notice(startingWith: "“\(name)” saved in").waitForExistence(timeout: 60), "seen in the sheet")
        attach("download")
        app.buttons["Done"].tap()
    }

    func test10Upload() {
        let name = arg("UP_NAME")
        menuItem("Send files to the PC")
        // The system's picker: the app's own folder (On My iPhone > NuviraHub).
        let browse = app.buttons["Browse"].firstMatch
        if browse.waitForExistence(timeout: 10) { press(browse) }
        attach("picker opened")
        let onMy = app.cells.matching(NSPredicate(format: "label BEGINSWITH 'On My'")).firstMatch
        if onMy.waitForExistence(timeout: 5) { press(onMy) }
        let folder = app.cells.matching(NSPredicate(format: "label BEGINSWITH 'NuviraHub,'")).firstMatch
        if folder.waitForExistence(timeout: 5) { press(folder) }
        let file = app.cells.matching(NSPredicate(format: "label BEGINSWITH %@", name)).firstMatch
        XCTAssertTrue(file.waitForExistence(timeout: 10), "\(name) in the picker")
        attach("picker")
        press(file)
        if app.buttons["Open"].firstMatch.waitForExistence(timeout: 3) { press(app.buttons["Open"].firstMatch) }
        XCTAssertTrue(notice(startingWith: "“\(name)” arrived").waitForExistence(timeout: 60), "arrived")
    }

    func test11Sound() {
        // The tone plays on the computer meanwhile; the script reads the app's log.
        sleep(11)
        menuItem("Sound of the PC")
        sleep(3)
        menuItem("Sound of the PC")
        sleep(2)
    }

    func test12Privacy() throws {
        menu()
        let toggle = element("Privacy mode (black screen)")
        try XCTSkipUnless(toggle.waitForExistence(timeout: 3), "privacy mode not offered by this computer")
        toggle.tap()
        XCTAssertTrue(notice(startingWith: arg("PRIVACY_ON")).waitForExistence(timeout: 15), "privacy on")
        sleep(3)
        menuItem("Privacy mode (black screen)")
        XCTAssertTrue(notice(startingWith: arg("PRIVACY_OFF")).waitForExistence(timeout: 15), "privacy off")
    }

    func test13Restart() throws {
        try XCTSkipIf(arg("RESTART") != "true", "RESTART not given")
        menuItem("Restart the PC")
        let confirm = app.alerts.buttons["Restart"]
        XCTAssertTrue(confirm.waitForExistence(timeout: 10))
        confirm.tap()
        XCTAssertTrue(
            app.staticTexts.containing(NSPredicate(format: "label CONTAINS 'is restarting'")).firstMatch
                .waitForExistence(timeout: 90), "waiting for the computer")
        XCTAssertTrue(app.buttons["More"].waitForExistence(timeout: 600), "back after the restart")
    }

    // MARK: helpers

    private func sendText(_ text: String, button: String) {
        XCTAssertFalse(text.isEmpty)
        menuItem("Text to the PC")
        let field = app.textViews["clipboardText"]
        XCTAssertTrue(field.waitForExistence(timeout: 5))
        field.tap()
        field.typeText(text)
        app.buttons[button].tap()
        sleep(1)
        XCTAssertFalse(app.keyboards.firstMatch.exists, "the keyboard stayed open")
        sleep(2)
    }

    /// A row of a list, scrolled to (the list loads its rows as they come on screen).
    private func scrolledTo(_ element: XCUIElement) -> XCUIElement {
        if element.waitForExistence(timeout: 10) && element.isHittable { return element }
        let list = app.collectionViews.firstMatch.exists ? app.collectionViews.firstMatch : app.tables.firstMatch
        for _ in 0..<15 where !(element.exists && element.isHittable) {
            list.swipeUp()
        }
        return element
    }

    /// A tap, also where XCUITest finds an element not hittable (the picker's cells).
    private func press(_ element: XCUIElement) {
        if element.isHittable { element.tap() } else { element.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).tap() }
        sleep(1)
    }

    private func menu() {
        app.buttons["More"].tap()
        sleep(1)
    }

    private func menuItem(_ title: String) {
        menu()
        let item = element(title)
        XCTAssertTrue(item.waitForExistence(timeout: 5), "menu item \(title)")
        item.tap()
        sleep(1)
    }

    /// A menu line: a button, or a switch for the toggles.
    private func element(_ title: String) -> XCUIElement {
        let button = app.buttons[title]
        if button.exists { return button }
        let toggle = app.switches[title]
        if toggle.exists { return toggle }
        return app.descendants(matching: .any)[title]
    }

    private func notice(startingWith text: String) -> XCUIElement {
        app.staticTexts.containing(NSPredicate(format: "label BEGINSWITH %@", text)).firstMatch
    }

    private func attach(_ name: String) {
        let shot = XCTAttachment(screenshot: app.screenshot())
        shot.name = name
        shot.lifetime = .keepAlways
        add(shot)
    }
}
