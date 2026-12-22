// The session screen's gestures and the gestures panel, driven in the simulator against
// a real computer: the test connects, makes each gesture with a pause after it, and the
// mouse buttons are read on the computer's side (xev on an X display). In touch mode a
// plain tap at a fixed place (the marker) separates the gestures in that list.
//
// Settings from the environment (xcodebuild passes TEST_RUNNER_<NAME> as <NAME>):
// NUVIRA_SERVER, NUVIRA_ID, NUVIRA_PASSWORD, NUVIRA_LANG (en, it...), NUVIRA_SHOTS (folder
// for screenshots), NUVIRA_LABELS (the app's texts as JSON: settings, done, ok...).
//
// Two fingers with set timings (the second 0.1 or 0.6 s after the first) use
// XCTest's own event synthesis (XCPointerEventPath, XCSynthesizedEventRecord: not public
// API, only in these tests). A second finger that touches down while the first is down
// is not played right by it: testLateSecondFinger has the app make those touches itself
// (GestureProbe.swift, Debug builds only).

import XCTest

@objc private protocol PointerPath: NSObjectProtocol {
    @objc(initForTouchAtPoint:offset:) func initForTouch(at point: CGPoint, offset: Double) -> AnyObject
    @objc(liftUpAtOffset:) func liftUp(atOffset offset: Double)
    @objc(moveToPoint:atOffset:) func move(to point: CGPoint, atOffset offset: Double)
}

@objc private protocol EventRecord: NSObjectProtocol {
    @objc(initWithName:interfaceOrientation:) func initWith(name: String, interfaceOrientation: Int) -> AnyObject
    @objc(addPointerEventPath:) func add(_ path: AnyObject)
    @objc(synthesizeWithError:) func synthesize() throws
}

final class GesturesUITests: XCTestCase {
    private let env = ProcessInfo.processInfo.environment
    private var app: XCUIApplication!
    private var labels: [String: String] = [:]

    private func label(_ key: String) -> String { labels[key] ?? key }

    override func setUpWithError() throws {
        continueAfterFailure = false
        if let json = env["NUVIRA_LABELS"], let data = json.data(using: .utf8) {
            labels = (try JSONSerialization.jsonObject(with: data) as? [String: String]) ?? [:]
        }
        app = XCUIApplication()
        let lang = env["NUVIRA_LANG"] ?? "en"
        app.launchArguments += ["-AppleLanguages", "(\(lang))", "-AppleLocale", lang]
        app.launch()
    }

    private func shot(_ name: String) {
        let png = XCUIScreen.main.screenshot().pngRepresentation
        let att = XCTAttachment(data: png, uniformTypeIdentifier: "public.png")
        att.name = name
        att.lifetime = .keepAlways
        add(att)
        if let dir = env["NUVIRA_SHOTS"] {
            try? png.write(to: URL(fileURLWithPath: dir).appendingPathComponent("\(name).png"))
        }
    }

    private func wait(_ e: XCUIElement, _ seconds: Double = 15) {
        XCTAssertTrue(e.waitForExistence(timeout: seconds), "missing: \(e)")
    }

    // MARK: connecting

    private func setServerAndConnect() {
        let gear = app.buttons[label("settings")].firstMatch
        wait(gear)
        gear.tap()
        let field = app.textFields.firstMatch
        wait(field)
        field.tap()
        if let old = field.value as? String, !old.isEmpty, old != field.placeholderValue {
            field.typeText(String(repeating: XCUIKeyboardKey.delete.rawValue, count: old.count))
        }
        field.typeText(env["NUVIRA_SERVER"] ?? "")
        app.buttons[label("done")].firstMatch.tap()
        // iPhone: a tab bar; iPad (iPadOS 18 and later): the floating tab bar at the top.
        let tab = app.tabBars.buttons[label("tab_connect")]
        (tab.exists ? tab : app.buttons[label("tab_connect")].firstMatch).tap()
        let id = app.textFields[label("remote_id")].firstMatch
        wait(id)
        id.tap()
        id.typeText(env["NUVIRA_ID"] ?? "")
        let pw = app.secureTextFields.firstMatch
        pw.tap()
        pw.typeText(env["NUVIRA_PASSWORD"] ?? "")
        // "Connect" is also the tab's name: the button in the page.
        let inPage = app.collectionViews.buttons[label("connect")].firstMatch
        (inPage.exists ? inPage : app.scrollViews.buttons[label("connect")].firstMatch).tap()
    }

    // MARK: places on the picture (1280x800, fitted in the window, centred)

    private var picture: CGRect {
        let w = app.windows.firstMatch.frame
        let aspect: CGFloat = 1280.0 / 800.0
        if w.width / w.height > aspect {
            let pw = w.height * aspect
            return CGRect(x: w.minX + (w.width - pw) / 2, y: w.minY, width: pw, height: w.height)
        }
        let ph = w.width / aspect
        return CGRect(x: w.minX, y: w.minY + (w.height - ph) / 2, width: w.width, height: ph)
    }

    /// A point of the picture (0...1) on the screen.
    private func at(_ fx: CGFloat, _ fy: CGFloat) -> CGPoint {
        let r = picture
        return CGPoint(x: r.minX + r.width * fx, y: r.minY + r.height * fy)
    }

    private func coordinate(_ p: CGPoint) -> XCUICoordinate {
        app.coordinate(withNormalizedOffset: .zero).withOffset(CGVector(dx: p.x, dy: p.y))
    }

    private var a: CGPoint { at(0.25, 0.3) }
    private var b: CGPoint { at(0.75, 0.7) }
    private var marker: CGPoint { at(0.1, 0.9) }

    private func pause() { Thread.sleep(forTimeInterval: 1.5) }

    private func mark() {
        coordinate(marker).tap()
        pause()
    }

    /// One finger for `fingers`: down at `from` at `down` s, still until `moveAt` s, then
    /// moved in a line to `to` until 0.05 s before `up`, lifted at `up`.
    private struct Finger {
        var from: CGPoint
        var to: CGPoint
        var down: Double
        var up: Double
        var moveAt: Double
        init(_ p: CGPoint, down: Double, up: Double, to: CGPoint? = nil, moveAt: Double? = nil) {
            from = p
            self.to = to ?? p
            self.down = down
            self.up = up
            self.moveAt = moveAt ?? up
        }
    }

    /// Several fingers with set timings, in one synthesized event.
    private func fingers(_ list: [Finger]) throws {
        guard let pathClass = NSClassFromString("XCPointerEventPath"),
              let recordClass = NSClassFromString("XCSynthesizedEventRecord")
        else { throw XCTSkip("XCTest event synthesis not available") }
        func alloc(_ cls: AnyClass) -> AnyObject {
            (cls as AnyObject).perform(NSSelectorFromString("alloc")).takeRetainedValue()
        }
        let record = unsafeBitCast(
            unsafeBitCast(alloc(recordClass), to: EventRecord.self).initWith(name: "fingers", interfaceOrientation: 1),
            to: EventRecord.self)
        // Every event of every finger on one grid of 1/50 s, computed the same way: two fingers
        // whose events fell at slightly different offsets were played as one finger missing at
        // each other's events (an instant lift and a new touch, seen 2026-12-22 with logs).
        func tick(_ s: Double) -> Int { Int((s * 50).rounded()) }
        func time(_ k: Int) -> Double { Double(k) / 50 }
        for f in list {
            let k0 = tick(f.down), k1 = tick(f.up), km = tick(f.moveAt)
            let kEnd = max(km, k1 - 2)
            // Each finger stays put until it moves or lifts: a path with only a touch and
            // a lift was played as an instant tap (the hold in between needs moves).
            let path = unsafeBitCast(
                unsafeBitCast(alloc(pathClass), to: PointerPath.self).initForTouch(at: f.from, offset: time(k0)),
                to: PointerPath.self)
            for k in (k0 + 1)..<max(k0 + 1, k1) {
                var at = f.from
                if k > km {
                    let r = min(1, Double(k - km) / Double(max(1, kEnd - km)))
                    at = CGPoint(x: f.from.x + (f.to.x - f.from.x) * r, y: f.from.y + (f.to.y - f.from.y) * r)
                }
                path.move(to: at, atOffset: time(k))
            }
            path.liftUp(atOffset: time(k1))
            record.add(path)
        }
        try record.synthesize()
    }

    /// First finger at p, the second at q after `gap` s, lifted after `lift` s; then the first
    /// (at `firstUp` s if given, else just after the second).
    private func twoFingers(_ p: CGPoint, _ q: CGPoint, gap: Double, lift: Double = 0.08, firstUp: Double? = nil) throws {
        try fingers([Finger(p, down: 0, up: firstUp ?? gap + lift + 0.03), Finger(q, down: gap, up: gap + lift)])
    }

    // MARK: the run

    func testGesturesAgainstTheComputer() throws {
        setServerAndConnect()
        // The panel at the start of the session.
        let title = app.staticTexts[label("gestures_title")]
        wait(title, 30)
        Thread.sleep(forTimeInterval: 1)
        shot("panel-touch")
        XCTAssertTrue(app.staticTexts[label("gesture_hold")].exists)
        // A tap outside the card closes it and reaches nothing (no event before the first marker).
        app.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.96)).tap()
        XCTAssertTrue(title.waitForNonExistence(timeout: 5))
        pause()
        mark()

        // Touch mode.
        coordinate(a).tap(); pause(); mark()                                               // 1 left at a
        coordinate(a).press(forDuration: 0.8); pause(); mark()                             // 2 right at a
        coordinate(a).press(forDuration: 0.25); pause(); mark()                            // 3 left at a
        coordinate(a).press(forDuration: 0.8, thenDragTo: coordinate(b)); pause(); mark()  // 4 drag a -> b
        try twoFingers(a, b, gap: 0.1); pause(); mark()                                    // 5 right at a
        try twoFingers(a, b, gap: 0.6); pause(); mark()                                    // 6 right at a
        // A second finger after 0.4 s or held over 0.3 s: testLateSecondFinger (XCTest's
        // synthesis plays a finger that comes while another is down as an instant tap plus
        // a new touch, seen 2026-12-22 with logs; that is also why 5 and 6 end with an extra
        // left click at b on the computer).
        coordinate(a).press(forDuration: 0.05, thenDragTo: coordinate(b)); pause(); mark() // 7 nothing (pan)

        // Pointer mode, from the menu.
        app.buttons[label("more")].firstMatch.tap()
        let pointerMode = app.buttons[label("pointer_mode")].firstMatch
        wait(pointerMode)
        pointerMode.tap()
        pause()
        coordinate(b).tap(); pause()                                                       // 8 left at the pointer
        coordinate(b).press(forDuration: 0.8); pause()                                     // 9 right at the pointer
        try twoFingers(b, a, gap: 0.1); pause()                                            // 10 right at the pointer
        try twoFingers(b, a, gap: 0.6); pause()                                            // 11 right at the pointer
        coordinate(a).press(forDuration: 0.8, thenDragTo: coordinate(b)); pause()          // 12 drag from the pointer

        // The panel again from the menu, pointer-mode lines; "Don't show again"; OK.
        app.buttons[label("more")].firstMatch.tap()
        let gestures = app.buttons[label("gestures_title")].firstMatch
        wait(gestures)
        gestures.tap()
        wait(app.staticTexts[label("gesture_move_pointer")])
        Thread.sleep(forTimeInterval: 1)
        shot("panel-pointer")
        app.buttons.matching(NSPredicate(format: "label BEGINSWITH %@", label("gestures_dont_show"))).firstMatch.tap()
        app.buttons[label("ok")].firstMatch.tap()
        XCTAssertTrue(app.staticTexts[label("gestures_title")].waitForNonExistence(timeout: 5))
        shot("session")
    }

    /// A second finger that is no two-finger tap (down after 0.4 s, or held over 0.3 s) is
    /// ignored: the first finger's hold goes on, and lifting it without moving after 0.5 s is a
    /// right click there; two fingers that scroll or pinch after the hold end it (no click).
    /// XCTest cannot make a finger that touches down while another is down (see
    /// GestureProbe.swift): the app plays the script "late" itself (Debug builds only), with
    /// real touches; the X events are read on the computer, as in the test above. Expected,
    /// between marker clicks: right at a; right at a; nothing; right at a (two-finger tap);
    /// the wheel only; nothing.
    func testLateSecondFinger() throws {
        app.terminate()
        app.launchEnvironment["NUVIRA_GESTURE_PROBE"] = "1"
        app.launch()
        setServerAndConnect()
        let title = app.staticTexts[label("gestures_title")]
        wait(title, 30)
        app.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.96)).tap()
        XCTAssertTrue(title.waitForNonExistence(timeout: 5))
        pause()
        CFNotificationCenterPostNotification(
            CFNotificationCenterGetDarwinNotifyCenter(), CFNotificationName("dev.nuvirahub.gestureprobe.late" as CFString),
            nil, nil, true)
        let done = app.descendants(matching: .any)["gesture-probe-done-late"]
        wait(done, 60)
        shot("late-finger-end")
    }
}
