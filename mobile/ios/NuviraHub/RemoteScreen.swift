// The computer's screen on the phone: the picture (zoom with a pinch), touches
// turned into the mouse, the on-screen keyboard with a bar of special keys, and on
// iPad a hardware keyboard, mouse or trackpad.
//
// Touch mode: the finger is the pointer (tap = click where it is). Pointer mode
// (trackpad): one finger moves the pointer, a tap clicks where the pointer is;
// finer on a small screen.
// Both: touch and hold (0.5 s, felt) then lift without moving = right click;
// touch and hold then move = drag with the left button; two-finger tap = right
// click; two fingers together = the wheel; pinch = zoom. A second finger that is
// no tap (after 0.4 s, or held over 0.3 s) is ignored: the first finger's hold goes
// on (lift without moving = right click there), unless the two fingers pinch or
// scroll, which ends it (no click, no drag; the wheel still scrolls). As in Splashtop,
// Microsoft Remote Desktop, Citrix, AnyDesk and TeamViewer (hold = right click) and
// RealVNC, Chrome Remote Desktop (two-finger tap), nuvira-pro docs/internal/63.
// Same numbers as the Android app (RemoteScreen.kt).

import SwiftUI
import UIKit
import UIKit.UIGestureRecognizerSubclass

/// What the SwiftUI page asks of the screen.
@MainActor
final class ScreenControls: ObservableObject {
    @Published var keyboard = false
    /// How far the keyboard (or only its key bar) reaches into the screen: the session
    /// bar is kept above it.
    @Published var keyboardInset: CGFloat = 0
    @Published var pointerMode = UserDefaults.standard.bool(forKey: "pointerMode") {
        didSet { UserDefaults.standard.set(pointerMode, forKey: "pointerMode") }
    }
    /// The picture at its own pixels (1:1), moved with a finger; off: the whole
    /// screen fitted. A pinch turns it off.
    @Published var oneToOne = false
    /// The screen's area in pixels, for a resolution adapted to it.
    @Published var areaPixels: CGSize = .zero
}

struct RemoteScreen: UIViewControllerRepresentable {
    @ObservedObject var session: ViewerSession
    @ObservedObject var controls: ScreenControls

    func makeUIViewController(context: Context) -> RemoteScreenController {
        RemoteScreenController(session: session, controls: controls)
    }

    func updateUIViewController(_ controller: RemoteScreenController, context: Context) {
        controller.update()
    }
}

final class RemoteScreenController: UIViewController, UIScrollViewDelegate, UIGestureRecognizerDelegate,
    UIPointerInteractionDelegate
{
    private let session: ViewerSession
    private let controls: ScreenControls
    private let scroll = UIScrollView()
    private let picture = PictureView()
    private lazy var keyInput = KeyInputView(controller: self)
    /// Pointer mode: where the pointer is (0 to 1 across the picture).
    private var pointer = CGPoint(x: 0.5, y: 0.5)
    private var lastSize = CGSize.zero
    private var fittedSize = CGSize.zero
    /// Modifiers of the key bar held for the next key or click.
    private(set) var held: [String] = []
    private var wheelRest = CGPoint.zero
    private var dragStart: (finger: CGPoint, pointer: CGPoint)?
    /// Touch and hold: where the finger was when the hold fired, and whether it
    /// has moved since (a drag) or not yet (a right click when it lifts).
    private var holdAt = CGPoint.zero
    private var dragging = false
    /// The modifiers pressed for the drag: the bar may change `held` meanwhile.
    private var dragModifiers: [String] = []
    /// The hold was made with an iPad's mouse or trackpad: a drag at once, as before.
    private var holdByMouse = false
    private weak var holdGesture: UILongPressGestureRecognizer?
    private weak var wheelGesture: UIPanGestureRecognizer?

    /// Two fingers pinch or scroll: the first finger's hold is over, no right click.
    private func cancelHold() {
        guard !dragging, let hold = holdGesture, hold.state == .began || hold.state == .changed
            || hold.state == .possible else { return }
        hold.isEnabled = false
        hold.isEnabled = true
    }
    private var hardwareDown: Set<String> = []
    /// The tap felt when a drag starts: kept and prepared (one made on the spot
    /// was not felt, build 17).
    private let haptic = UIImpactFeedbackGenerator(style: .heavy)

    init(session: ViewerSession, controls: ScreenControls) {
        self.session = session
        self.controls = controls
        super.init(nibName: nil, bundle: nil)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .black
        scroll.delegate = self
        scroll.minimumZoomScale = 1
        scroll.maximumZoomScale = 6
        scroll.bouncesZoom = true
        scroll.showsHorizontalScrollIndicator = false
        scroll.showsVerticalScrollIndicator = false
        scroll.contentInsetAdjustmentBehavior = .never
        scroll.backgroundColor = .black
        // One finger pans the zoomed picture (touch mode); two fingers are the wheel.
        scroll.panGestureRecognizer.maximumNumberOfTouches = 1
        scroll.panGestureRecognizer.allowedTouchTypes = [NSNumber(value: UITouch.TouchType.direct.rawValue)]
        view.addSubview(scroll)
        picture.layer.addSublayer(session.renderer.layer)
        // Its size on screen tells the UI tests the zoom (1:1 or fitted).
        #if DEBUG
        picture.isAccessibilityElement = true
        picture.accessibilityIdentifier = "remoteScreen"
        #endif
        scroll.addSubview(picture)
        view.addSubview(keyInput)

        let tap = UITapGestureRecognizer(target: self, action: #selector(tapped(_:)))
        let twoFingerTap = TwoFingerTap(target: self, action: #selector(twoFingerTapped(_:)))
        twoFingerTap.allowedTouchTypes = [NSNumber(value: UITouch.TouchType.direct.rawValue)]
        let secondaryClick = UITapGestureRecognizer(target: self, action: #selector(twoFingerTapped(_:)))
        secondaryClick.buttonMaskRequired = .secondary
        // Only a mouse or trackpad: for a finger iOS ignores the button mask, and
        // every tap was a right click too (build 17, 2026-12-20).
        secondaryClick.allowedTouchTypes = [NSNumber(value: UITouch.TouchType.indirectPointer.rawValue)]
        let hold = UILongPressGestureRecognizer(target: self, action: #selector(held(_:)))
        hold.minimumPressDuration = 0.5
        hold.allowableMovement = 12
        let wheel = UIPanGestureRecognizer(target: self, action: #selector(wheeled(_:)))
        wheel.minimumNumberOfTouches = 2
        wheel.maximumNumberOfTouches = 2
        // iPad: a mouse's wheel and a trackpad's two-finger scroll.
        wheel.allowedScrollTypesMask = .all
        let move = UIPanGestureRecognizer(target: self, action: #selector(moved(_:)))
        move.maximumNumberOfTouches = 1
        // iPad: a mouse dragged with its button down.
        // A remote phone in touch mode, not zoomed in: one finger swipes there (swiped).
        let swipe = UIPanGestureRecognizer(target: self, action: #selector(swiped(_:)))
        swipe.maximumNumberOfTouches = 1
        swipe.allowedTouchTypes = [NSNumber(value: UITouch.TouchType.direct.rawValue)]
        swipe.isEnabled = false
        let mouseDrag = UIPanGestureRecognizer(target: self, action: #selector(mouseDragged(_:)))
        mouseDrag.allowedTouchTypes = [NSNumber(value: UITouch.TouchType.indirectPointer.rawValue)]
        let hover = UIHoverGestureRecognizer(target: self, action: #selector(hovered(_:)))
        for g in [tap, twoFingerTap, secondaryClick, hold, wheel, move, swipe, mouseDrag, hover] as [UIGestureRecognizer] {
            g.delegate = self
            picture.addGestureRecognizer(g)
        }
        move.require(toFail: hold)
        swipe.require(toFail: hold)
        tap.require(toFail: twoFingerTap)
        // A two-finger tap is no hold: the hold waits for it to fail (at most 0.4 s
        // with one finger, 0.3 s after a second one; TwoFingerTap fails by itself).
        hold.require(toFail: twoFingerTap)
        self.moveGesture = move
        self.swipeGesture = swipe
        self.holdGesture = hold
        self.wheelGesture = wheel
        picture.addInteraction(UIPointerInteraction(delegate: self))
        NotificationCenter.default.addObserver(
            self, selector: #selector(keyboardHidden), name: UIResponder.keyboardDidHideNotification, object: nil)
        NotificationCenter.default.addObserver(
            self, selector: #selector(keyboardFrame(_:)), name: UIResponder.keyboardWillChangeFrameNotification,
            object: nil)
    }

    private var moveGesture: UIPanGestureRecognizer?
    private var swipeGesture: UIPanGestureRecognizer?

    /// One finger swipes on the remote screen, not the picture here: a remote phone
    /// (Android) in touch mode, the picture not zoomed in (zoomed, one finger still
    /// moves it), as between phones in AnyDesk and TeamViewer.
    private var swipes: Bool {
        !controls.pointerMode && scroll.zoomScale <= 1.01 && session.remoteOS == "android" && session.allowed.input
    }

    /// Which one-finger gesture is on: the picture's pan or the swipe on the phone.
    private func oneFinger() {
        let swipe = swipes
        swipeGesture?.isEnabled = swipe
        scroll.panGestureRecognizer.isEnabled = !controls.pointerMode && !swipe
    }

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        // The hardware keyboard's keys come here when the on-screen one is closed.
        becomeFirstResponder()
        haptic.prepare()
        #if DEBUG
        // UI tests only: real multi-finger touches with set timings (GestureProbe.swift).
        GestureProbe.shared.window = view.window
        GestureProbe.shared.place = { [weak self] f in
            guard let self else { return .zero }
            let p = CGPoint(x: f.x * self.picture.bounds.width, y: f.y * self.picture.bounds.height)
            return self.picture.convert(p, to: nil)
        }
        GestureProbe.shared.start()
        #endif
    }

    override var canBecomeFirstResponder: Bool { true }

    override func viewDidLayoutSubviews() {
        super.viewDidLayoutSubviews()
        scroll.frame = view.bounds.inset(by: view.safeAreaInsets)
        layoutPicture(force: false)
    }

    /// The picture fitted in the screen at zoom 1, centred; zoom 1 again when the
    /// picture or the screen changes size (another screen, the phone turned).
    private func layoutPicture(force: Bool) {
        let bounds = scroll.bounds.size
        guard bounds.width > 0, bounds.height > 0 else { return }
        let fit = fitted(session.size, in: bounds)
        if force || session.size != lastSize || fit != fittedSize {
            lastSize = session.size
            fittedSize = fit
            scroll.minimumZoomScale = 1
            scroll.zoomScale = 1
            picture.frame = CGRect(origin: .zero, size: fit)
            scroll.contentSize = fit
            shownOneToOne = false
        }
        let pixels = CGSize(width: bounds.width * pixelScale, height: bounds.height * pixelScale)
        if controls.areaPixels != pixels { DispatchQueue.main.async { [controls] in controls.areaPixels = pixels } }
        if controls.oneToOne != shownOneToOne { showOneToOne(controls.oneToOne) }
        center()
    }

    /// Pixels per point of this screen (a plain view's contentScaleFactor is 1).
    private var pixelScale: CGFloat {
        let scale = traitCollection.displayScale
        return scale > 0 ? scale : UIScreen.main.scale
    }

    /// Whether the picture is shown 1:1 now (controls.oneToOne is what the menu asked).
    private var shownOneToOne = false

    /// 1:1: one pixel of the computer on one pixel of this screen, around the middle
    /// of what is shown; off: fitted again.
    private func showOneToOne(_ on: Bool) {
        shownOneToOne = on
        guard fittedSize.width > 0 else { return }
        if !on {
            scroll.minimumZoomScale = 1
            scroll.setZoomScale(1, animated: false)
            center()
            return
        }
        let scale = session.size.width / (fittedSize.width * pixelScale)
        let bounds = scroll.bounds.size
        // The point in the middle of the screen stays there.
        let middle = CGPoint(
            x: (scroll.contentOffset.x + bounds.width / 2) / scroll.zoomScale,
            y: (scroll.contentOffset.y + bounds.height / 2) / scroll.zoomScale)
        scroll.minimumZoomScale = min(1, scale)
        scroll.maximumZoomScale = max(6, scale)
        settingOneToOne = true
        scroll.setZoomScale(scale, animated: false)
        settingOneToOne = false
        center()
        let content = scroll.contentSize
        scroll.contentOffset = CGPoint(
            x: min(max(middle.x * scale - bounds.width / 2, -scroll.contentInset.left), max(content.width - bounds.width, 0)),
            y: min(max(middle.y * scale - bounds.height / 2, -scroll.contentInset.top), max(content.height - bounds.height, 0)))
    }

    private var settingOneToOne = false

    /// A pinch: no longer 1:1.
    func scrollViewWillBeginZooming(_ scrollView: UIScrollView, with view: UIView?) {
        // A pinch: the first finger's hold is over (no right click, no drag).
        cancelHold()
        if !settingOneToOne && controls.oneToOne {
            shownOneToOne = false
            controls.oneToOne = false
            scroll.minimumZoomScale = 1
        }
    }

    private func fitted(_ size: CGSize, in bounds: CGSize) -> CGSize {
        let scale = min(bounds.width / size.width, bounds.height / size.height)
        return CGSize(width: floor(size.width * scale), height: floor(size.height * scale))
    }

    private func center() {
        let bounds = scroll.bounds.size
        let content = picture.frame.size
        scroll.contentInset = UIEdgeInsets(
            top: max(0, (bounds.height - content.height) / 2), left: max(0, (bounds.width - content.width) / 2),
            bottom: keyboardInset, right: 0)
    }

    /// How much of the screen the keyboard covers: the picture can be scrolled
    /// above it.
    private var keyboardInset: CGFloat = 0

    @objc private func keyboardFrame(_ note: Notification) {
        guard let frame = note.userInfo?[UIResponder.keyboardFrameEndUserInfoKey] as? CGRect else { return }
        keyboardInset = max(0, scroll.frame.maxY - view.convert(frame, from: nil).minY)
        if controls.keyboardInset != keyboardInset { controls.keyboardInset = keyboardInset }
        center()
    }

    func viewForZooming(in scrollView: UIScrollView) -> UIView? { picture }

    func scrollViewDidZoom(_ scrollView: UIScrollView) {
        center()
        oneFinger()
    }

    /// A pinch: the first finger's hold is over (no right click, no drag).
    /// Changes from the SwiftUI page.
    func update() {
        if session.size != lastSize { layoutPicture(force: true) }
        if controls.oneToOne != shownOneToOne { showOneToOne(controls.oneToOne) }
        moveGesture?.isEnabled = controls.pointerMode
        oneFinger()
        keyInput.update(os: session.remoteOS, secureAttention: session.secureAttention)
        // Only when the page asks for a change: the keyboard closed by iOS's own key
        // stays closed (it came back at every refresh of the page, build 17).
        if controls.keyboard != keyboardAsked {
            keyboardAsked = controls.keyboard
            if controls.keyboard {
                keyInput.becomeFirstResponder()
            } else if keyInput.isFirstResponder {
                keyInput.resignFirstResponder()
                becomeFirstResponder()
            }
        }
    }

    private var keyboardAsked = false

    /// Closed by iOS (its key, or another app in front): the page's button off.
    @objc private func keyboardHidden() {
        guard controls.keyboard else { return }
        keyboardAsked = false
        controls.keyboard = false
        if keyInput.isFirstResponder {
            keyInput.resignFirstResponder()
            becomeFirstResponder()
        }
    }

    // MARK: pointer

    /// A point of the picture view as 0 to 1.
    private func normalized(_ location: CGPoint) -> CGPoint {
        let size = picture.bounds.size
        guard size.width > 0, size.height > 0 else { return CGPoint(x: 0.5, y: 0.5) }
        return CGPoint(x: min(max(location.x / size.width, 0), 1), y: min(max(location.y / size.height, 0), 1))
    }

    /// Where a gesture acts: the finger (touch mode, a mouse) or the pointer (pointer mode).
    private func target(_ gesture: UIGestureRecognizer) -> CGPoint {
        if controls.pointerMode && !isMouse(gesture) { return pointer }
        let point = normalized(gesture.location(in: picture))
        pointer = point
        return point
    }

    private func isMouse(_ gesture: UIGestureRecognizer) -> Bool {
        gesture.numberOfTouches == 0 || gesture is UIHoverGestureRecognizer
            || (gesture.buttonMask != [] && gesture.buttonMask != .primary)
    }

    private func withModifiers(_ action: () -> Void) {
        let mods = held
        for m in mods { session.key(m, down: true) }
        action()
        for m in mods.reversed() { session.key(m, down: false) }
        releaseHeld()
    }

    @objc private func tapped(_ g: UITapGestureRecognizer) {
        let point = target(g)
        session.move(point)
        withModifiers { session.click(1) }
    }

    @objc private func twoFingerTapped(_ g: UIGestureRecognizer) {
        let point: CGPoint
        if let two = g as? TwoFingerTap {
            // Where the first finger touched (touch mode), the pointer (pointer mode).
            point = controls.pointerMode ? pointer : normalized(two.firstPoint)
            pointer = point
        } else {
            // A mouse's or trackpad's secondary click.
            point = normalized(g.location(in: picture))
        }
        session.move(point)
        withModifiers { session.click(2) }
    }

    /// Touch and hold (0.5 s), then lift without moving: a right click. Touch and
    /// hold, then move: a drag with the left button, from where the finger was.
    @objc private func held(_ g: UILongPressGestureRecognizer) {
        let finger = normalized(g.location(in: picture))
        switch g.state {
        case .began:
            // Two fingers already scrolling (the wheel runs with the hold, see
            // shouldRecognizeSimultaneouslyWith): no hold.
            if let wheel = wheelGesture, !holdByMouse, wheel.state == .began || wheel.state == .changed {
                cancelHold()
                return
            }
            // The finger drags on the computer, not the picture (it moved both,
            // build 19): the scroll view's pan is cancelled until the end.
            scroll.panGestureRecognizer.isEnabled = false
            holdAt = g.location(in: picture)
            dragging = false
            if holdByMouse {
                startDrag(at: finger)
            } else {
                haptic.impactOccurred()
                haptic.prepare()
            }
        case .changed:
            if !dragging {
                // Two fingers down: a pinch or the wheel may come, not a drag.
                if (wheelGesture?.numberOfTouches ?? 0) >= 2 { return }
                let now = g.location(in: picture)
                // The same slop as before the hold fired (allowableMovement).
                guard hypot(now.x - holdAt.x, now.y - holdAt.y) > g.allowableMovement else { return }
                startDrag(at: normalized(holdAt))
            }
            if let start = dragStart {
                pointer = clamp(CGPoint(
                    x: start.pointer.x + (finger.x - start.finger.x) * pointerSpeed,
                    y: start.pointer.y + (finger.y - start.finger.y) * pointerSpeed))
            } else {
                pointer = finger
            }
            session.move(pointer)
        default:
            if dragging {
                endDrag()
            } else if g.state == .ended {
                // Held and lifted without moving: a right click where the finger
                // touched (touch mode), at the pointer (pointer mode).
                if !controls.pointerMode { pointer = normalized(holdAt) }
                session.move(pointer)
                withModifiers { session.click(2) }
            }
            dragging = false
            dragStart = nil
            oneFinger()
        }
    }

    /// The hold moved: the left button goes down at `finger` (touch mode) or at the
    /// pointer (pointer mode), which then follows the finger.
    private func startDrag(at finger: CGPoint) {
        dragging = true
        if controls.pointerMode {
            dragStart = (finger, pointer)
        } else {
            pointer = finger
        }
        session.move(pointer)
        dragModifiers = held
        for m in dragModifiers { session.key(m, down: true) }
        session.button(1, down: true)
    }

    private func endDrag() {
        session.button(1, down: false)
        for m in dragModifiers.reversed() { session.key(m, down: false) }
        dragModifiers = []
        releaseHeld()
    }

    /// Pointer mode: how far the pointer goes for the finger's way across the
    /// picture (zoomed in, the same way is a shorter one on the computer: finer).
    private let pointerSpeed: CGFloat = 1.6

    private func clamp(_ p: CGPoint) -> CGPoint {
        CGPoint(x: min(max(p.x, 0), 1), y: min(max(p.y, 0), 1))
    }

    /// A remote phone: the finger goes down where it touched and swipes there.
    @objc private func swiped(_ g: UIPanGestureRecognizer) {
        let finger = normalized(g.location(in: picture))
        switch g.state {
        case .began:
            // Where the finger first touched, before the pan's own slop.
            let t = g.translation(in: picture)
            let at = g.location(in: picture)
            startDrag(at: normalized(CGPoint(x: at.x - t.x, y: at.y - t.y)))
            pointer = finger
            session.move(pointer)
        case .changed:
            pointer = finger
            session.move(pointer)
        default:
            guard dragging else { return }
            endDrag()
            dragging = false
        }
    }

    /// Pointer mode: one finger moves the pointer by how much it moves.
    @objc private func moved(_ g: UIPanGestureRecognizer) {
        guard g.state == .changed else { return }
        let delta = g.translation(in: picture)
        g.setTranslation(.zero, in: picture)
        let size = picture.bounds.size
        guard size.width > 0 else { return }
        pointer = clamp(CGPoint(
            x: pointer.x + delta.x / size.width * pointerSpeed, y: pointer.y + delta.y / size.height * pointerSpeed))
        session.move(pointer)
        follow()
    }

    /// Zoomed in pointer mode: the picture follows the pointer.
    private func follow() {
        guard scroll.zoomScale > 1 else { return }
        let size = picture.bounds.size
        let at = CGPoint(x: pointer.x * size.width, y: pointer.y * size.height)
        let point = picture.convert(at, to: scroll)
        scroll.scrollRectToVisible(CGRect(x: point.x - 40, y: point.y - 40, width: 80, height: 80), animated: false)
    }

    /// Two fingers (or a mouse wheel, a trackpad): the wheel, 120 per notch.
    @objc private func wheeled(_ g: UIPanGestureRecognizer) {
        switch g.state {
        case .began:
            wheelRest = .zero
            // A mouse wheel or a trackpad: always the wheel. Two fingers: decided
            // by their first movement ([decideTwoFingers]).
            wheelMode = isMouse(g) ? true : nil
            fingersApart = g.numberOfTouches == 2 ? distance(g) : 0
            if isMouse(g) || !controls.pointerMode { session.move(normalized(g.location(in: picture))) }
        case .changed:
            if wheelMode == nil {
                wheelMode = decideTwoFingers(g)
                if wheelMode != nil && !isMouse(g) { cancelHold() }
            }
            guard wheelMode == true else { return }
            let delta = g.translation(in: view)
            g.setTranslation(.zero, in: view)
            // Fingers down: the page goes up, as on the phone.
            wheelRest.x += -delta.x * 4
            wheelRest.y += delta.y * 4
            let dx = Int32(wheelRest.x / 40) * 40
            let dy = Int32(wheelRest.y / 40) * 40
            if dx != 0 || dy != 0 {
                wheelRest.x -= CGFloat(dx)
                wheelRest.y -= CGFloat(dy)
                session.wheel(dx: dx, dy: dy)
            }
        default:
            wheelMode = nil
        }
    }

    /// Two fingers: the wheel (`true`), a pinch (`false`), or not known yet (`nil`).
    /// With two fingers iOS's pinch starts at once and moves the picture, so the
    /// wheel never came (build 17): fingers moving together are the wheel, and the
    /// pinch is cancelled for this gesture; fingers coming closer or apart zoom.
    private var wheelMode: Bool?
    private var fingersApart: CGFloat = 0

    private func decideTwoFingers(_ g: UIPanGestureRecognizer) -> Bool? {
        guard g.numberOfTouches == 2, fingersApart > 0 else { return nil }
        // How much the fingers came closer or apart, against how far they went
        // together: a pinch moves them too (build 19 took pinches for the wheel
        // with a 12 % threshold against 14 points of movement).
        let spread = abs(distance(g) - fingersApart)
        let moved = g.translation(in: view)
        let together = hypot(moved.x, moved.y)
        if spread > 8 && spread > together * 0.5 { return false }
        guard together > 20 && spread < together * 0.35 else { return nil }
        if let pinch = scroll.pinchGestureRecognizer {
            pinch.isEnabled = false
            pinch.isEnabled = true
        }
        g.setTranslation(.zero, in: view)
        return true
    }

    private func distance(_ g: UIGestureRecognizer) -> CGFloat {
        let a = g.location(ofTouch: 0, in: view)
        let b = g.location(ofTouch: 1, in: view)
        return hypot(a.x - b.x, a.y - b.y)
    }

    /// iPad: a mouse moved with its button down.
    @objc private func mouseDragged(_ g: UIPanGestureRecognizer) {
        let point = normalized(g.location(in: picture))
        pointer = point
        session.move(point)
        switch g.state {
        case .began: session.button(1, down: true)
        case .ended, .cancelled, .failed: session.button(1, down: false)
        default: break
        }
    }

    /// iPad: the mouse or trackpad pointer over the picture.
    @objc private func hovered(_ g: UIHoverGestureRecognizer) {
        guard g.state == .began || g.state == .changed else { return }
        let point = normalized(g.location(in: picture))
        pointer = point
        session.move(point)
    }

    /// The computer draws its own pointer in the picture: the iPad's is hidden there.
    func pointerInteraction(_ interaction: UIPointerInteraction, styleFor region: UIPointerRegion) -> UIPointerStyle? {
        .hidden()
    }

    func gestureRecognizer(_ g: UIGestureRecognizer, shouldReceive touch: UITouch) -> Bool {
        if g is UILongPressGestureRecognizer {
            // Only the first finger: a second one does not stop the hold (it is
            // ignored, unless the two fingers pinch or scroll: wheeled).
            if g.numberOfTouches > 0 { return false }
            holdByMouse = touch.type == .indirectPointer
        }
        return true
    }

    func gestureRecognizer(_ g: UIGestureRecognizer, shouldRecognizeSimultaneouslyWith other: UIGestureRecognizer)
        -> Bool
    {
        // The wheel and the pinch both use two fingers; the zoom wins (wheeled).
        if other == scroll.pinchGestureRecognizer || other == scroll.panGestureRecognizer { return true }
        // The hold and the wheel: a second finger after the hold may still scroll or
        // pinch, which ends the hold. Without this the hold's start failed the wheel,
        // and two fingers scrolling or pinching after it dragged with the left button
        // (seen in the simulator 2026-12-22 with GestureProbe).
        let pair: Set<ObjectIdentifier> = [ObjectIdentifier(g), ObjectIdentifier(other)]
        if let hold = holdGesture, let wheel = wheelGesture,
           pair == [ObjectIdentifier(hold), ObjectIdentifier(wheel)] { return true }
        return false
    }

    // MARK: keys

    /// A modifier of the key bar: held until the next key or click.
    func toggle(modifier: String) {
        if let i = held.firstIndex(of: modifier) { held.remove(at: i) } else { held.append(modifier) }
        keyInput.refreshBar(held: held)
    }

    private func releaseHeld() {
        guard !held.isEmpty else { return }
        held = []
        keyInput.refreshBar(held: held)
    }

    /// A key of the bar (or a character with a modifier held), with the modifiers held.
    func press(_ code: String) {
        withModifiers { session.press(code) }
    }

    func typed(_ text: String) {
        if held.isEmpty {
            if text == "\n" { session.press("Enter"); return }
            session.type(text)
            return
        }
        for character in text {
            if let code = KeyCodes.code(character: character) { press(code) }
        }
        releaseHeld()
    }

    func ctrlAltDel() { session.ctrlAltDel() }

    /// A hardware keyboard: every key as it is pressed and released.
    override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if !handleHardware(presses, down: true) { super.pressesBegan(presses, with: event) }
    }

    override func pressesEnded(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if !handleHardware(presses, down: false) { super.pressesEnded(presses, with: event) }
    }

    override func pressesCancelled(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if !handleHardware(presses, down: false) { super.pressesCancelled(presses, with: event) }
    }

    /// Whether the presses were keys sent to the computer.
    func handleHardware(_ presses: Set<UIPress>, down: Bool) -> Bool {
        var handled = false
        for press in presses {
            guard let key = press.key, let code = KeyCodes.code(hid: key.keyCode.rawValue) else { continue }
            handled = true
            if down {
                let repeated = !hardwareDown.insert(code).inserted
                // The bar's modifiers go with the next key of the hardware keyboard too, as
                // with the on-screen one (they were left out, B49): pressed before it, let go
                // after it. Not those the hardware keyboard holds itself (pressed twice), and
                // a hardware modifier alone keeps them for the key that follows.
                if !repeated && !held.isEmpty && !KeyCodes.modifiers.contains(code) {
                    let mods = held.filter { !hardwareHolds($0) }
                    for m in mods { session.key(m, down: true) }
                    stickyUntilUp[code] = mods
                    releaseHeld()
                }
            } else if hardwareDown.remove(code) == nil {
                continue
            }
            session.key(code, down: down)
            if !down, let mods = stickyUntilUp.removeValue(forKey: code) {
                for m in mods.reversed() { session.key(m, down: false) }
            }
        }
        return handled
    }

    /// Hardware keys pressed with the bar's modifiers: the modifiers to let go with them.
    private var stickyUntilUp: [String: [String]] = [:]

    /// Whether the hardware keyboard holds this modifier, on either side.
    private func hardwareHolds(_ modifier: String) -> Bool {
        let side = modifier.hasSuffix("Left") ? "Left" : "Right"
        let base = String(modifier.dropLast(side.count))
        return hardwareDown.contains(base + "Left") || hardwareDown.contains(base + "Right")
    }
}

/// The view the picture layer fills.
final class PictureView: UIView {
    override func layoutSubviews() {
        super.layoutSubviews()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        for layer in layer.sublayers ?? [] { layer.frame = bounds }
        CATransaction.commit()
    }
}

/// The on-screen keyboard: what is typed goes to the computer; above it the bar of
/// special keys.
final class KeyInputView: UIView, UIKeyInput {
    private weak var controller: RemoteScreenController?
    private let bar = KeyBar()
    private var os = ""

    init(controller: RemoteScreenController) {
        self.controller = controller
        super.init(frame: CGRect(x: 0, y: 0, width: 1, height: 1))
        bar.controller = controller
        alpha = 0.01
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    func update(os: String, secureAttention: Bool) {
        guard os != self.os || bar.secureAttention != secureAttention else { return }
        self.os = os
        bar.build(os: os, secureAttention: secureAttention)
    }

    func refreshBar(held: [String]) { bar.refresh(held: held) }

    override var canBecomeFirstResponder: Bool { true }
    override var inputAccessoryView: UIView? { bar }

    var hasText: Bool { true }
    func insertText(_ text: String) { controller?.typed(text) }
    func deleteBackward() { controller?.press("Backspace") }

    // Every character as typed: no corrections, capitals or smart quotes.
    var autocorrectionType: UITextAutocorrectionType = .no
    var autocapitalizationType: UITextAutocapitalizationType = .none
    var spellCheckingType: UITextSpellCheckingType = .no
    var smartQuotesType: UITextSmartQuotesType = .no
    var smartDashesType: UITextSmartDashesType = .no
    var smartInsertDeleteType: UITextSmartInsertDeleteType = .no
    var keyboardType: UIKeyboardType = .asciiCapable
    var keyboardAppearance: UIKeyboardAppearance = .dark

    override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if controller?.handleHardware(presses, down: true) != true { super.pressesBegan(presses, with: event) }
    }

    override func pressesEnded(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if controller?.handleHardware(presses, down: false) != true { super.pressesEnded(presses, with: event) }
    }
}

/// The special keys over the on-screen keyboard: modifiers (held for the next key),
/// Esc, Tab, arrows, page keys, F1-F12, Ctrl+Alt+Del.
final class KeyBar: UIInputView {
    weak var controller: RemoteScreenController?
    private(set) var secureAttention = false
    private let stack = UIStackView()
    private var modifierButtons: [String: UIButton] = [:]

    init() {
        super.init(frame: CGRect(x: 0, y: 0, width: 320, height: 46), inputViewStyle: .keyboard)
        let scroll = UIScrollView()
        scroll.showsHorizontalScrollIndicator = false
        scroll.translatesAutoresizingMaskIntoConstraints = false
        addSubview(scroll)
        stack.axis = .horizontal
        stack.spacing = 6
        stack.translatesAutoresizingMaskIntoConstraints = false
        scroll.addSubview(stack)
        NSLayoutConstraint.activate([
            scroll.leadingAnchor.constraint(equalTo: leadingAnchor),
            scroll.trailingAnchor.constraint(equalTo: trailingAnchor),
            scroll.topAnchor.constraint(equalTo: topAnchor),
            scroll.bottomAnchor.constraint(equalTo: bottomAnchor),
            stack.leadingAnchor.constraint(equalTo: scroll.contentLayoutGuide.leadingAnchor, constant: 6),
            stack.trailingAnchor.constraint(equalTo: scroll.contentLayoutGuide.trailingAnchor, constant: -6),
            stack.centerYAnchor.constraint(equalTo: scroll.centerYAnchor),
            stack.heightAnchor.constraint(equalToConstant: 34),
        ])
        build(os: "", secureAttention: false)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    func build(os: String, secureAttention: Bool) {
        self.secureAttention = secureAttention
        stack.arrangedSubviews.forEach { $0.removeFromSuperview() }
        modifierButtons = [:]
        let meta = os == "macos" ? "⌘" : os == "windows" || os.isEmpty ? "Win" : "Super"
        let ctrl = L10n.language == "de" ? "Strg" : "Ctrl"
        for (title, code) in [(ctrl, "ControlLeft"), ("Alt", "AltLeft"), ("⇧", "ShiftLeft"), (meta, "MetaLeft")] {
            let b = button(title) { [weak self] in self?.controller?.toggle(modifier: code) }
            modifierButtons[code] = b
            stack.addArrangedSubview(b)
        }
        let keys: [(String, String)] = [
            ("Esc", "Escape"), ("Tab", "Tab"), ("←", "ArrowLeft"), ("↑", "ArrowUp"), ("↓", "ArrowDown"),
            ("→", "ArrowRight"), ("Home", "Home"), ("End", "End"), ("PgUp", "PageUp"), ("PgDn", "PageDown"),
            ("Del", "Delete"), ("Ins", "Insert"),
        ] + (1...12).map { ("F\($0)", "F\($0)") }
        for (title, code) in keys {
            stack.addArrangedSubview(button(title) { [weak self] in self?.controller?.press(code) })
        }
        if secureAttention {
            stack.addArrangedSubview(button(L10n.t("mobile.ctrl_alt_del")) { [weak self] in
                self?.controller?.ctrlAltDel()
            })
        }
        refresh(held: controller?.held ?? [])
    }

    func refresh(held: [String]) {
        for (code, b) in modifierButtons {
            b.backgroundColor = held.contains(code) ? .systemBlue : .secondarySystemBackground
            b.setTitleColor(held.contains(code) ? .white : .label, for: .normal)
        }
    }

    /// A key: its width from its text (the system's filled buttons were 140
    /// points wide on iOS 27 in landscape, build 17).
    private func button(_ title: String, action: @escaping () -> Void) -> UIButton {
        let font = UIFont.systemFont(ofSize: 15, weight: .medium)
        let b = UIButton(type: .custom, primaryAction: UIAction { _ in
            UIDevice.current.playInputClick()
            action()
        })
        b.setTitle(title, for: .normal)
        b.titleLabel?.font = font
        b.setTitleColor(.label, for: .normal)
        b.setTitleColor(.secondaryLabel, for: .highlighted)
        b.backgroundColor = .secondarySystemBackground
        b.layer.cornerRadius = 7
        let width = ceil((title as NSString).size(withAttributes: [.font: font]).width) + 22
        b.widthAnchor.constraint(equalToConstant: max(40, width)).isActive = true
        return b
    }
}

extension KeyBar: UIInputViewAudioFeedback {
    var enableInputClicksWhenVisible: Bool { true }
}

/// Two fingers tapped (a right click), with the same numbers as the Android app:
/// the second finger touches down within 0.4 s of the first, before either moved
/// beyond the slop, and lifts within 0.3 s of touching down. `firstPoint` is where
/// the first finger touched: the click goes there in touch mode, not between the
/// two fingers. Recognized when the first of the two lifts. UIKit's tap with two
/// touches has neither the timings nor the first finger. It fails by itself as soon
/// as it can no longer be a tap (no second finger within 0.4 s, or the second one
/// held over 0.3 s), so the hold, which waits for it, is not delayed further.
final class TwoFingerTap: UIGestureRecognizer {
    static let secondWithin: TimeInterval = 0.4
    static let liftWithin: TimeInterval = 0.3
    static let slop: CGFloat = 10

    /// Where the first finger touched down, in the view.
    private(set) var firstPoint = CGPoint.zero
    private var starts: [ObjectIdentifier: CGPoint] = [:]
    private var firstTime: TimeInterval = 0
    private var secondTime: TimeInterval?
    private var generation = 0

    /// Fails after `delay` unless recognized, failed or reset before.
    private func failAfter(_ delay: TimeInterval) {
        generation += 1
        let mine = generation
        DispatchQueue.main.asyncAfter(deadline: .now() + delay) { [weak self] in
            guard let self, self.generation == mine, self.state == .possible else { return }
            self.state = .failed
        }
    }

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent) {
        for t in touches.sorted(by: { $0.timestamp < $1.timestamp }) {
            let at = t.location(in: view)
            if starts.isEmpty {
                starts[ObjectIdentifier(t)] = at
                firstPoint = at
                firstTime = t.timestamp
                failAfter(Self.secondWithin)
            } else if starts.count == 1 && t.timestamp - firstTime <= Self.secondWithin {
                starts[ObjectIdentifier(t)] = at
                secondTime = t.timestamp
                failAfter(Self.liftWithin)
            } else {
                state = .failed
                return
            }
        }
    }

    override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent) {
        for t in touches {
            guard let at = starts[ObjectIdentifier(t)] else { continue }
            let now = t.location(in: view)
            if hypot(now.x - at.x, now.y - at.y) > Self.slop {
                state = .failed
                return
            }
        }
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent) {
        guard let second = secondTime else {
            state = .failed
            return
        }
        let lifted = touches.map(\.timestamp).min() ?? second
        state = lifted - second <= Self.liftWithin ? .ended : .failed
    }

    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent) {
        state = .failed
    }

    override func reset() {
        super.reset()
        starts = [:]
        secondTime = nil
        generation += 1
    }
}
