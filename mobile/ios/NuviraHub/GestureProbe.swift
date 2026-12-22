// Debug builds only (the UI tests): real multi-finger touches with exact timings, made
// inside the app. XCTest's own event synthesis (XCPointerEventPath) plays a finger that
// touches down while another is already down as an instant tap plus a new touch, and the
// two touches then swap places (seen in the iOS 26.5 simulator 2026-12-22), so a second
// finger "after 0.4 s" or "held over 0.3 s" cannot be made from the test runner.
//
// The touches are built as KIF does (github.com/kif-framework/KIF: UITouch-KIFAdditions,
// IOHIDEvent+KIF): UITouch objects with private setters, a digitizer HID event per frame,
// sent with UIApplication.sendEvent, so UIKit's gesture recognizers and their arbitration
// see them as real fingers. Private API: never compiled into a Release (App Store) build.
//
// The UI test posts the Darwin notification `dev.nuvirahub.gestureprobe.<name>`; the
// session screen plays that script and then shows an element labelled
// "gesture-probe-done-<name>".

#if DEBUG
import UIKit

final class GestureProbe {
    /// A finger of a script: down at `down` s at `from`, still until `moveAt`, then moved in
    /// a line to `to` until `up` - 0.05 s, lifted at `up`. Points are fractions of the picture.
    struct Finger {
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
        func at(_ t: Double) -> CGPoint {
            guard t > moveAt else { return from }
            let end = max(moveAt + 0.02, up - 0.05)
            let r = min(1, (t - moveAt) / (end - moveAt))
            return CGPoint(x: from.x + (to.x - from.x) * r, y: from.y + (to.y - from.y) * r)
        }
    }

    /// A step of a script: fingers together, then a pause of `after` s.
    struct Step {
        var fingers: [Finger]
        var after: Double = 1.5
    }

    static let shared = GestureProbe()

    /// Set by the session screen: picture fraction -> point in its window, and the window.
    var place: ((CGPoint) -> CGPoint)?
    weak var window: UIWindow?
    private var scripts: [String: [Step]] = [:]
    private var observing = false

    /// The scripts the UI tests use (GesturesUITests). Touch mode.
    func start() {
        guard !observing, ProcessInfo.processInfo.environment["NUVIRA_GESTURE_PROBE"] == "1" else { return }
        observing = true
        let a = CGPoint(x: 0.25, y: 0.3), b = CGPoint(x: 0.75, y: 0.7), marker = CGPoint(x: 0.1, y: 0.9)
        let c = CGPoint(x: 0.5, y: 0.45), d = CGPoint(x: 0.5, y: 0.75)
        let mark = Step(fingers: [Finger(marker, down: 0, up: 0.07)])
        scripts["late"] = [
            mark,
            // 1 second finger after 0.45 s, first lifted at 0.9 s: right click at a (hold)
            Step(fingers: [Finger(a, down: 0, up: 0.9), Finger(b, down: 0.45, up: 0.53)]), mark,
            // 2 second finger at 0.1 s held 0.45 s, first lifted at 0.9 s: right click at a
            Step(fingers: [Finger(a, down: 0, up: 0.9), Finger(b, down: 0.1, up: 0.55)]), mark,
            // 3 second finger after 0.45 s, first lifted at 0.48 s (no hold yet): nothing
            Step(fingers: [Finger(a, down: 0, up: 0.48), Finger(b, down: 0.45, up: 0.53)]), mark,
            // 4 a two-finger tap (second at 0.1 s, lifted at 0.18 s): right click at a
            Step(fingers: [Finger(a, down: 0, up: 0.21), Finger(b, down: 0.1, up: 0.18)]), mark,
            // 5 hold, then a second finger at 0.8 s and both move up: the wheel, no click
            Step(fingers: [Finger(c, down: 0, up: 1.6, to: CGPoint(x: c.x, y: c.y - 0.25), moveAt: 1.0),
                           Finger(d, down: 0.8, up: 1.6, to: CGPoint(x: d.x, y: d.y - 0.25), moveAt: 1.0)]), mark,
            // 6 hold, then a second finger at 0.8 s and a pinch (apart): no click, no drag
            Step(fingers: [Finger(c, down: 0, up: 1.6, to: CGPoint(x: c.x, y: c.y - 0.12), moveAt: 1.0),
                           Finger(d, down: 0.8, up: 1.6, to: CGPoint(x: d.x, y: d.y + 0.12), moveAt: 1.0)]),
        ]
        for name in scripts.keys {
            let center = CFNotificationCenterGetDarwinNotifyCenter()
            CFNotificationCenterAddObserver(
                center, Unmanaged.passUnretained(self).toOpaque(),
                { _, _, cfName, _, _ in
                    guard let n = cfName?.rawValue as String?, let name = n.split(separator: ".").last else { return }
                    DispatchQueue.main.async { GestureProbe.shared.play(String(name)) }
                },
                "dev.nuvirahub.gestureprobe.\(name)" as CFString, nil, .deliverImmediately)
        }
    }

    private func play(_ name: String) {
        guard let steps = scripts[name], window != nil, place != nil else { return }
        NSLog("%@", "NuviraHub gesture probe: \(name), \(steps.count) steps")
        run(steps[...], name)
    }

    /// One step after the other. The frames of a step are sent by a timer at 240 Hz when their
    /// time has come, with the time they were due as their timestamp: all the frames of a
    /// script queued at once with asyncAfter came in bursts (GCD timer coalescing).
    private func run(_ steps: ArraySlice<Step>, _ name: String) {
        guard let step = steps.first else {
            guard let window else { return }
            let done = UILabel(frame: CGRect(x: 0, y: 0, width: 4, height: 4))
            done.text = "done"
            done.accessibilityIdentifier = "gesture-probe-done-\(name)"
            done.accessibilityLabel = "gesture-probe-done-\(name)"
            window.addSubview(done)
            NSLog("%@", "NuviraHub gesture probe: \(name) done")
            return
        }
        let fingers = step.fingers
        let end = fingers.map(\.up).max() ?? 0
        var times = Set<Double>()
        var t = 0.0
        while t < end {
            times.insert((t * 1000).rounded() / 1000)
            t += 1.0 / 60
        }
        for f in fingers { times.insert(f.down); times.insert(f.up) }
        var due = times.sorted()[...]
        let box = Touches()
        let start = ProcessInfo.processInfo.systemUptime
        let timer = Timer(timeInterval: 1.0 / 240, repeats: true) { [weak self] timer in
            guard let self else { return timer.invalidate() }
            let now = ProcessInfo.processInfo.systemUptime - start
            while let next = due.first, next <= now {
                due = due.dropFirst()
                self.frame(fingers, next, start + next, box)
            }
            if due.isEmpty {
                timer.invalidate()
                let pause = Timer(timeInterval: step.after, repeats: false) { [weak self] _ in
                    self?.run(steps.dropFirst(), name)
                }
                RunLoop.main.add(pause, forMode: .common)
            }
        }
        timer.tolerance = 0
        RunLoop.main.add(timer, forMode: .common)
    }

    /// The fingers' touches during one step, by finger.
    private final class Touches {
        var byFinger: [Int: UITouch] = [:]
    }

    /// The frame at `t` s of a step (`stamp`: its system uptime): every finger that is down.
    private func frame(_ fingers: [Finger], _ t: Double, _ stamp: TimeInterval, _ box: Touches) {
        guard let window, let place else { return }
        var now: [(Int, UITouch)] = []
        for (i, f) in fingers.enumerated() where f.down <= t && t <= f.up {
            let point = place(f.at(t))
            if let touch = box.byFinger[i] {
                let old = touch.location(in: window)
                Touch.locate(touch, point, reset: false)
                Touch.phase(touch, t >= f.up ? .ended : (old == point ? .stationary : .moved), stamp)
            } else {
                guard t < f.up else { continue }
                box.byFinger[i] = Touch.make(at: point, in: window, stamp)
            }
            now.append((i, box.byFinger[i]!))
        }
        guard !now.isEmpty else { return }
        Touch.send(now.map(\.1), in: window)
        for (i, touch) in now where touch.phase == .ended { box.byFinger[i] = nil }
    }
}

/// UITouch, UIEvent and IOHIDEvent private calls (KIF's, ported).
private enum Touch {
    private static let iokit = dlopen("/System/Library/Frameworks/IOKit.framework/IOKit", RTLD_NOW)
    private typealias HandFn = @convention(c) (
        CFAllocator?, UInt64, UInt32, UInt32, UInt32, UInt32, UInt32, CGFloat, CGFloat, CGFloat, CGFloat, CGFloat,
        UInt8, UInt8, UInt32) -> UnsafeMutableRawPointer?
    private typealias FingerFn = @convention(c) (
        CFAllocator?, UInt64, UInt32, UInt32, UInt32, CGFloat, CGFloat, CGFloat, CGFloat, CGFloat, CGFloat, CGFloat,
        CGFloat, CGFloat, CGFloat, UInt8, UInt8, UInt32) -> UnsafeMutableRawPointer?
    private typealias AppendFn = @convention(c) (UnsafeMutableRawPointer, UnsafeMutableRawPointer, UInt32) -> Void
    private typealias SetIntFn = @convention(c) (UnsafeMutableRawPointer, UInt32, Int) -> Void
    private static func fn<T>(_ name: String, _: T.Type) -> T {
        unsafeBitCast(dlsym(iokit, name)!, to: T.self)
    }
    private static let hand = fn("IOHIDEventCreateDigitizerEvent", HandFn.self)
    private static let finger = fn("IOHIDEventCreateDigitizerFingerEventWithQuality", FingerFn.self)
    private static let append = fn("IOHIDEventAppendEvent", AppendFn.self)
    private static let setInt = fn("IOHIDEventSetIntegerValue", SetIntFn.self)
    /// kIOHIDEventFieldDigitizerIsDisplayIntegrated: (kIOHIDEventTypeDigitizer 11 << 16) | 25.
    private static let displayIntegrated: UInt32 = (11 << 16) | 25

    private static func call(_ o: NSObject, _ name: String, _ arg: AnyObject?) {
        let sel = NSSelectorFromString(name)
        guard o.responds(to: sel) else { return }
        typealias F = @convention(c) (NSObject, Selector, AnyObject?) -> Void
        unsafeBitCast(o.method(for: sel), to: F.self)(o, sel, arg)
    }
    private static func call(_ o: NSObject, _ name: String, int: Int) {
        let sel = NSSelectorFromString(name)
        guard o.responds(to: sel) else { return }
        typealias F = @convention(c) (NSObject, Selector, Int) -> Void
        unsafeBitCast(o.method(for: sel), to: F.self)(o, sel, int)
    }
    private static func call(_ o: NSObject, _ name: String, bool: Bool) {
        let sel = NSSelectorFromString(name)
        guard o.responds(to: sel) else { return }
        typealias F = @convention(c) (NSObject, Selector, Bool) -> Void
        unsafeBitCast(o.method(for: sel), to: F.self)(o, sel, bool)
    }
    private static func call(_ o: NSObject, _ name: String, double: Double) {
        let sel = NSSelectorFromString(name)
        guard o.responds(to: sel) else { return }
        typealias F = @convention(c) (NSObject, Selector, Double) -> Void
        unsafeBitCast(o.method(for: sel), to: F.self)(o, sel, double)
    }
    private static func call(_ o: NSObject, _ name: String, pointer: UnsafeMutableRawPointer) {
        let sel = NSSelectorFromString(name)
        guard o.responds(to: sel) else { return }
        typealias F = @convention(c) (NSObject, Selector, UnsafeMutableRawPointer) -> Void
        unsafeBitCast(o.method(for: sel), to: F.self)(o, sel, pointer)
    }

    static func locate(_ touch: UITouch, _ point: CGPoint, reset: Bool) {
        let sel = NSSelectorFromString("_setLocationInWindow:resetPrevious:")
        guard touch.responds(to: sel) else { return }
        typealias F = @convention(c) (NSObject, Selector, CGPoint, Bool) -> Void
        unsafeBitCast(touch.method(for: sel), to: F.self)(touch, sel, point, reset)
    }

    static func phase(_ touch: UITouch, _ phase: UITouch.Phase, _ stamp: TimeInterval) {
        call(touch, "setPhase:", int: phase.rawValue)
        call(touch, "setTimestamp:", double: stamp)
    }

    static func make(at point: CGPoint, in window: UIWindow, _ stamp: TimeInterval) -> UITouch {
        let touch = UITouch()
        call(touch, "setWindow:", window)
        locate(touch, point, reset: true)
        let view = window.hitTest(point, with: nil)
        call(touch, "setView:", view)
        call(touch, "setPhase:", int: UITouch.Phase.began.rawValue)
        call(touch, "_setIsFirstTouchForView:", bool: true)
        call(touch, "setTapCount:", int: 1)
        call(touch, "setGestureView:", view)
        call(touch, "setTimestamp:", double: stamp)
        return touch
    }

    /// One HID hand event with a finger per touch, set on the touches and the event.
    static func send(_ touches: [UITouch], in window: UIWindow) {
        let time = mach_absolute_time()
        guard let event = hand(nil, time, 3, 0, 0, 1 << 1, 0, 0, 0, 0, 0, 0, 0, 0, 0) else { return }
        setInt(event, displayIntegrated, 1)
        for (i, t) in touches.enumerated() {
            let p = t.location(in: window)
            // Range | touch for a finger that comes or goes, position for one that moves.
            let mask: UInt32 = t.phase == .moved ? 1 << 2 : (1 << 0) | (1 << 1)
            let down: UInt8 = t.phase == .ended ? 0 : 1
            if let f = finger(nil, time, UInt32(i + 1), 2, mask, p.x, p.y, 0, 0, 0, 0, 0, 0, 0, 0, down, down, 0) {
                setInt(f, displayIntegrated, 1)
                append(event, f, 0)
                Unmanaged<AnyObject>.fromOpaque(f).release()
            }
        }
        for t in touches { call(t, "_setHidEvent:", pointer: event) }
        let app = UIApplication.shared
        let sel = NSSelectorFromString("_touchesEvent")
        guard let ui = app.perform(sel)?.takeUnretainedValue() as? UIEvent else { return }
        let clear = NSSelectorFromString("_clearTouches")
        if ui.responds(to: clear) { ui.perform(clear) }
        call(ui, "_setHIDEvent:", pointer: event)
        let add = NSSelectorFromString("_addTouch:forDelayedDelivery:")
        typealias F = @convention(c) (NSObject, Selector, UITouch, Bool) -> Void
        let addFn = unsafeBitCast(ui.method(for: add), to: F.self)
        for t in touches { addFn(ui, add, t, false) }
        app.sendEvent(ui)
        Unmanaged<AnyObject>.fromOpaque(event).release()
    }
}
#endif
