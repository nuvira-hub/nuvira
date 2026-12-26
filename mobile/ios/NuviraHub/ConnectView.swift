// The Connect tab: the computer's ID and password, the recent connections, and the
// session page (the computer's screen with its menu).

import Security
import SwiftUI
import UIKit
import UniformTypeIdentifiers

/// A computer connected to lately (on this server).
struct RecentComputer: Codable, Identifiable, Equatable {
    var id: String
    var name: String
    var server: String
    var last: Date
}

enum Recents {
    private static let key = "recentComputers"

    static var all: [RecentComputer] {
        get {
            guard let data = UserDefaults.standard.data(forKey: key),
                  let list = try? JSONDecoder().decode([RecentComputer].self, from: data) else { return [] }
            return list
        }
        set { UserDefaults.standard.set(try? JSONEncoder().encode(Array(newValue.prefix(30))), forKey: key) }
    }

    static func add(id: String, name: String) {
        let server = Nuvira.server
        var list = all.filter { !($0.id == id && $0.server == server) }
        list.insert(RecentComputer(id: id, name: name, server: server, last: Date()), at: 0)
        all = list
    }

    static func remove(_ computer: RecentComputer) {
        all = all.filter { $0 != computer }
        Passwords.set(nil, id: computer.id, server: computer.server)
    }
}

/// Passwords the person chose to remember, in the Keychain (this device only).
enum Passwords {
    private static func query(id: String, server: String) -> [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: "dev.nuvirahub.app.computer",
            kSecAttrAccount as String: "\(server)|\(id)",
        ]
    }

    static func get(id: String, server: String) -> String? {
        var q = query(id: id, server: server)
        q[kSecReturnData as String] = true
        q[kSecMatchLimit as String] = kSecMatchLimitOne
        var out: CFTypeRef?
        guard SecItemCopyMatching(q as CFDictionary, &out) == errSecSuccess, let data = out as? Data else { return nil }
        return String(data: data, encoding: .utf8)
    }

    static func set(_ password: String?, id: String, server: String) {
        let q = query(id: id, server: server)
        SecItemDelete(q as CFDictionary)
        guard let password, !password.isEmpty else { return }
        var add = q
        add[kSecValueData as String] = Data(password.utf8)
        add[kSecAttrAccessible as String] = kSecAttrAccessibleWhenUnlockedThisDeviceOnly
        SecItemAdd(add as CFDictionary, nil)
    }
}

/// The password field of the Connect tab: a remembered password stays in it only for
/// the computer (and the server) it was remembered for. As PasswordField.kt on Android,
/// where its tests are.
struct PasswordField {
    private(set) var text = ""
    /// The computer whose remembered password is in the field; nil: typed, or empty.
    private var filledFor: Computer?

    private struct Computer: Equatable {
        var id: String
        var server: String
    }

    mutating func type(_ value: String) {
        // The field may give back the same text (focus): not typed.
        guard value != text else { return }
        text = value
        filledFor = nil
    }

    private mutating func fill(_ computer: Computer) -> Bool {
        guard let saved = Passwords.get(id: computer.id, server: computer.server) else { return false }
        text = saved
        filledFor = computer
        return true
    }

    private mutating func clear() {
        text = ""
        filledFor = nil
    }

    /// The ID in the field changed: its remembered password; one typed by hand stays.
    mutating func computer(id: String, server: String) {
        let computer = Computer(id: id, server: server)
        if !fill(computer), filledFor != nil, filledFor != computer { clear() }
    }

    /// Back from a session with `id`: a password typed by hand and remembered there is
    /// that computer's from now on (it stayed in the field at a change of ID).
    mutating func remembered(id: String, server: String) {
        if !text.isEmpty, Passwords.get(id: id, server: server) == text {
            filledFor = Computer(id: id, server: server)
        }
    }

    /// A recent computer chosen; `typedFor`: the ID in the field until now.
    mutating func recent(id: String, server: String, typedFor: String) {
        // Not saved: the password typed for this same ID is kept.
        if !fill(Computer(id: id, server: server)), typedFor != id || filledFor != nil { clear() }
    }

    /// Before connecting to `id`: false when the password was another computer's (the
    /// server changed in the settings, a recent of another server) and there is none
    /// for this one; the field is then empty, to be typed.
    mutating func ready(id: String, server: String) -> Bool {
        guard filledFor != nil, filledFor != Computer(id: id, server: server) else { return true }
        computer(id: id, server: server)
        return !text.isEmpty
    }
}

struct ConnectView: View {
    @ObservedObject var model: AppModel
    @State private var computerID = ""
    @State private var password = PasswordField()
    @State private var remember = UserDefaults.standard.bool(forKey: "rememberPassword")
    @State private var recents = Recents.all
    @State private var session: ViewerSession?
    @State private var showSettings = false
    @FocusState private var focus: Field?

    private enum Field { case id, password }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextField(L10n.t("mobile.remote_id"), text: $computerID)
                        .accessibilityIdentifier("computerID")
                        .keyboardType(.numberPad)
                        .font(.system(.title3, design: .monospaced))
                        .focused($focus, equals: .id)
                        .onChange(of: computerID) { _ in
                            password.computer(id: cleanID, server: Nuvira.server)
                        }
                    SecureField(L10n.t("mobile.password"), text: Binding(
                        get: { password.text }, set: { password.type($0) }))
                        .accessibilityIdentifier("password")
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .focused($focus, equals: .password)
                        .onSubmit(connect)
                    Toggle(L10n.t("mobile.remember_password"), isOn: $remember)
                        .onChange(of: remember) { on in UserDefaults.standard.set(on, forKey: "rememberPassword") }
                    Button(action: connect) {
                        Text(L10n.t("mobile.connect")).font(.headline).frame(maxWidth: .infinity)
                    }
                    .accessibilityIdentifier("connect")
                    .disabled(cleanID.isEmpty)
                } footer: {
                    Text(L10n.t("mobile.connect_hint"))
                }
                Section(L10n.t("mobile.recent")) {
                    if recents.isEmpty {
                        Text(L10n.t("mobile.no_recent")).foregroundStyle(.secondary)
                    }
                    ForEach(recents) { computer in
                        Button {
                            password.recent(id: computer.id, server: computer.server, typedFor: cleanID)
                            computerID = computer.id
                            if password.text.isEmpty { focus = .password } else { connect() }
                        } label: {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(computer.name.isEmpty ? computer.id : computer.name).font(.body.weight(.semibold))
                                Text(computer.server.isEmpty ? grouped(computer.id) : "\(grouped(computer.id)) · \(computer.server)")
                                    .font(.caption).foregroundStyle(.secondary)
                            }
                        }
                        .foregroundStyle(.primary)
                        .swipeActions {
                            Button(L10n.t("mobile.forget"), role: .destructive) {
                                Recents.remove(computer)
                                recents = Recents.all
                            }
                        }
                        // A long press too, as on Android (people try it before swiping).
                        .contextMenu {
                            Button(role: .destructive) {
                                Recents.remove(computer)
                                recents = Recents.all
                            } label: { Label(L10n.t("mobile.forget"), systemImage: "trash") }
                        }
                    }
                }
            }
            .keyboardDismissable()
            .navigationTitle(L10n.t("mobile.tab_connect"))
            .toolbar {
                Button { showSettings = true } label: { Image(systemName: "gearshape") }
                    .accessibilityIdentifier("settings")
                    .accessibilityLabel(L10n.t("mobile.settings"))
            }
            .sheet(isPresented: $showSettings) {
                SettingsView(sharing: model.sharing) { model.serverChanged() }
            }
        }
        .sessionHost($session, onDismiss: { recents = Recents.all }) { session in
            guard remember else { return }
            Passwords.set(password.text, id: session.target, server: Nuvira.server)
            password.remembered(id: session.target, server: Nuvira.server)
        }
    }

    private var cleanID: String { computerID.filter { !$0.isWhitespace } }

    private func connect() {
        guard !cleanID.isEmpty else { return }
        // The password in the field was another computer's: asked for this one.
        guard password.ready(id: cleanID, server: Nuvira.server) else {
            focus = .password
            return
        }
        focus = nil
        let session = ViewerSession(target: cleanID)
        session.start(password: password.text)
        self.session = session
    }

    private func grouped(_ id: String) -> String {
        guard id.count == 9, id.allSatisfy(\.isNumber) else { return id }
        let c = Array(id)
        return "\(String(c[0..<3])) \(String(c[3..<6])) \(String(c[6..<9]))"
    }
}

extension View {
    /// Shows `session` over the page while it is open; when it ended with a reason,
    /// tells why. A session that reached the computer goes to the recent list
    /// (and `reached` runs).
    func sessionHost(_ session: Binding<ViewerSession?>, onDismiss: (() -> Void)? = nil,
                     reached: @escaping (ViewerSession) -> Void = { _ in }) -> some View {
        modifier(SessionHost(session: session, onDismiss: onDismiss, reached: reached))
    }
}

struct SessionHost: ViewModifier {
    @Binding var session: ViewerSession?
    var onDismiss: (() -> Void)?
    var reached: (ViewerSession) -> Void
    @State private var ended: String?
    /// Why the session ended, shown once the session page is gone: an alert asked for
    /// while the full-screen page is still going away is dropped by SwiftUI (a failed
    /// connection closed the page with no message, 2026-12-20).
    @State private var pending: String?

    func body(content: Content) -> some View {
        content
            .alert(L10n.t("mobile.session_ended"), isPresented: Binding(
                get: { ended != nil }, set: { if !$0 { ended = nil } })
            ) {
                Button(L10n.t("mobile.ok")) { ended = nil }
            } message: {
                Text(ended ?? "")
            }
            .fullScreenCover(item: $session, onDismiss: {
                onDismiss?()
                if let pending {
                    self.pending = nil
                    ended = pending
                }
            }) { session in
                SessionView(session: session) { reason in
                    if session.reached {
                        Recents.add(id: session.target, name: session.agent)
                        reached(session)
                    }
                    self.session = nil
                    if !reason.isEmpty {
                        let text = L10n.reason(reason)
                        pending = session.reached || reason == "@mobile.connect_failed" ? text : L10n.t("mobile.connect_failed_reason", ["reason": text])
                    }
                }
            }
    }
}

/// The computer's screen, its menu, and what comes before it (connecting, the
/// person's consent, the two-factor code).
struct SessionView: View {
    @ObservedObject var session: ViewerSession
    /// The session is over: why ('@' key or text, empty when the phone ended it).
    var close: (String) -> Void
    @StateObject private var controls = ScreenControls()
    @State private var code = ""
    @State private var showStats = false
    /// The gestures, at the start of each session until "Don't show again"; the
    /// menu opens them again.
    @AppStorage("gesturesHidden") private var gesturesHidden = false
    @State private var showHelp = !UserDefaults.standard.bool(forKey: "gesturesHidden")
    @Environment(\.scenePhase) private var scenePhase
    // Where the bar is (0...1 of the room left around it) and whether it is folded
    // into one button: the person moves it off what they need to see (it sat over
    // the remote screen in landscape, 2026-12-20). Kept for the next sessions.
    @AppStorage("sessionBarX") private var barX = 0.5
    @AppStorage("sessionBarY") private var barY = 0.0
    @AppStorage("sessionBarFolded") private var folded = false
    @State private var dragged: CGSize = .zero
    /// When a drag of the bar ended: the button under the finger must not fire
    /// on release (it closed the session from the X, build 40).
    @State private var dragEnded = Date.distantPast
    @State private var dragging = false
    @State private var barSize: CGSize = .zero
    @State private var textDialog = false
    @State private var picking = false

    var body: some View {
        ZStack(alignment: .top) {
            Color.black.ignoresSafeArea()
            RemoteScreen(session: session, controls: controls)
                .ignoresSafeArea(.keyboard)
                .opacity(session.phase == .connected ? 1 : 0)
                // A remote phone: a swipe from this iPhone's edges goes to it first (iOS
                // then wants a second swipe to leave the app), as full-screen games do;
                // the bar's Home button is the sure way.
                .defersSystemGestures(on: ["android", "ios"].contains(session.remoteOS) ? .all : [])
            if session.phase == .connected && ["android", "ios"].contains(session.remoteOS) {
                // A phone on a phone looks like this one: a thin orange frame says it is the
                // other (as SessionActivity.kt).
                Rectangle()
                    .strokeBorder(Color(red: 1, green: 0.54, blue: 0), lineWidth: 3)
                    .ignoresSafeArea()
                    .allowsHitTesting(false)
            }
            if session.phase == .connected {
                // Kept above the keyboard and its key bar (the page itself ignores them).
                GeometryReader { geo in movable(in: geo.size) }
                    .padding(.bottom, controls.keyboardInset)
                if !session.filesOpen {
                    VStack {
                        Spacer()
                        SessionNotices(session: session)
                    }
                    .padding(.bottom, controls.keyboardInset + 16)
                    .padding(.horizontal, 24)
                }
                help
            } else {
                waiting
            }
        }
        // The page is not shrunk above the keyboard: on iPad with a hardware keyboard,
        // after the key bar (the keyboard's only part on screen) closed, SwiftUI kept
        // shrinking it by the bar's height, and the session sat above an empty white
        // strip (B48, iPadOS 26). The picture and the bar follow the keyboard themselves
        // (RemoteScreenController.keyboardFrame).
        .ignoresSafeArea(.keyboard)
        .statusBarHidden(session.phase == .connected)
        .persistentSystemOverlays(.hidden)
        .onChange(of: session.phase) { phase in
            if case .ended(let reason) = phase { close(reason) }
            if phase == .connected { UIApplication.shared.isIdleTimerDisabled = true }
        }
        .onAppear {
            // Reopened after a loss: fitted to this phone again if it was.
            session.adaptAgain = { [weak session = session, controls] in
                let area = controls.areaPixels
                if area.width > 0 { session?.setResolution(width: Int(area.width), height: Int(area.height)) }
            }
            // Ended before the page was up (it could not start).
            if case .ended(let reason) = session.phase { close(reason) }
        }
        .onDisappear {
            UIApplication.shared.isIdleTimerDisabled = false
            session.stop()
        }
        // In the background iOS suspends the app after about 30 s: the session is
        // kept meanwhile, and reopened on return within 5 minutes (as on Android);
        // past them it ends on return, with the reason.
        .onChange(of: scenePhase) { phase in
            switch phase {
            case .background: session.enterBackground()
            case .active:
                // Ended while away: the page closes with the reason (phase's onChange).
                session.enterForeground()
            default: break
            }
        }
        .alert(L10n.t("mobile.code_title"), isPresented: Binding(
            get: { session.phase == .code }, set: { _ in })
        ) {
            TextField("123456", text: $code).keyboardType(.numberPad)
            Button(L10n.t("mobile.cancel"), role: .cancel) { session.give(code: "") }
            Button(L10n.t("mobile.ok")) { session.give(code: code); code = "" }
        } message: {
            Text(L10n.t("mobile.code_message"))
        }
        .sheet(isPresented: $session.chatOpen) {
            ViewerChat(session: session)
                .presentationDetents([.medium, .large])
        }
        .sheet(isPresented: $session.filesOpen) {
            FilesSheet(session: session)
        }
        .sheet(isPresented: $textDialog) {
            ClipboardSheet(session: session) { textDialog = false }
                .presentationDetents([.medium, .large])
        }
        .fileImporter(isPresented: $picking, allowedContentTypes: [.item], allowsMultipleSelection: true) { result in
            if case .success(let urls) = result { SessionFiles.send(urls, session: session) }
        }
        .alert(L10n.t("viewer.restart_title"), isPresented: Binding(
            get: { session.restartOthers != nil }, set: { if !$0 { session.restartOthers = nil } })
        ) {
            Button(L10n.t("mobile.cancel"), role: .cancel) { session.restartOthers = nil }
            Button(L10n.t("mobile.restart_now"), role: .destructive) {
                session.restartOthers = nil
                session.restart()
            }
        } message: {
            Text(restartText)
        }
        // Adapted to this phone: again when the screen turns.
        .onChange(of: controls.areaPixels) { area in
            if session.adapted && area.width > 0 {
                session.setResolution(width: Int(area.width), height: Int(area.height))
            }
        }
    }

    private var restartText: String {
        var text = L10n.t("viewer.restart_confirm", ["agent": session.agent])
        if let others = session.restartOthers, !others.isEmpty {
            text += "\n\n" + L10n.t("viewer.restart_others", ["users": others.joined(separator: ", ")])
        }
        return text
    }

    private func screenshot() {
        session.screenshot { image in
            session.notice = SessionFiles.saveScreenshot(image, agent: session.agent)
        }
    }

    private func adapt(_ on: Bool) {
        let area = controls.areaPixels
        if on && area.width > 0 {
            session.setResolution(width: Int(area.width), height: Int(area.height))
        } else {
            session.setResolution(width: 0, height: 0)
        }
    }

    private var waiting: some View {
        VStack(spacing: 18) {
            Spacer()
            ProgressView().tint(.white).scaleEffect(1.4)
            Text(session.phase == .restarting ? L10n.t("mobile.restart_waiting", ["agent": session.agent])
                : session.phase == .reconnecting
                ? L10n.t("viewer.waiting_lost", ["agent": session.agent.isEmpty ? session.target : session.agent])
                : session.phase == .pending ? L10n.t("mobile.pending") : L10n.t("mobile.connecting"))
                .foregroundStyle(.white).multilineTextAlignment(.center)
            Text(session.target).font(.system(.body, design: .monospaced)).foregroundStyle(.gray)
            Button(L10n.t("mobile.cancel")) { session.stop() }
                .buttonStyle(.bordered).tint(.white)
            Spacer()
        }
        .padding()
    }

    /// A button of the bar: 52 x 44 points to tap (the icons alone were too small
    /// to hit, build 17).
    /// A button's action, unless the bar is being dragged or just was.
    private func tap(_ action: @escaping () -> Void) -> () -> Void {
        { if !dragging && Date().timeIntervalSince(dragEnded) > 0.4 { action() } }
    }

    private func icon(_ name: String) -> some View {
        Image(systemName: name).frame(width: 52, height: 44).contentShape(Rectangle())
    }

    /// The bar where the person left it (at first top centre, where title bars are
    /// usually empty); dragged anywhere, also by its buttons.
    private func movable(in area: CGSize) -> some View {
        BarPlacement(x: barX, y: barY, drag: dragged) {
            bar
                .background(GeometryReader { g in Color.clear.preference(key: BarSize.self, value: g.size) })
                .onPreferenceChange(BarSize.self) { barSize = $0 }
                .highPriorityGesture(
                    // Measured on the screen: in the bar's own space the finger moved with the bar,
                    // and the bar shook while dragged (build 39).
                    DragGesture(minimumDistance: 8, coordinateSpace: .global)
                        .onChanged { dragging = true; dragged = $0.translation }
                        .onEnded { drag in
                            dragging = false
                            dragEnded = Date()
                            let roomX = max(area.width - barSize.width, 0)
                            let roomY = max(area.height - barSize.height, 0)
                            if roomX > 0 { barX = min(max((barX * roomX + drag.translation.width) / roomX, 0), 1) }
                            if roomY > 0 { barY = min(max((barY * roomY + drag.translation.height) / roomY, 0), 1) }
                            dragged = .zero
                        }
                )
        }
    }

    /// The buttons, or folded into one that opens them again.
    @ViewBuilder private var bar: some View {
        if folded {
            Button(action: tap { folded = false }) { icon("arrow.up.left.and.arrow.down.right") }
                .accessibilityLabel(L10n.t("mobile.unfold_bar"))
                .buttonStyle(.borderless)
                .font(.system(size: 19, weight: .semibold))
                .foregroundStyle(.white)
                .background(Capsule().fill(.black.opacity(0.55)))
                .padding(4)
        } else {
            VStack(spacing: 6) {
                HStack(spacing: 6) {
                    Button(action: tap { controls.keyboard.toggle() }) { icon("keyboard") }
                        .accessibilityLabel(L10n.t("mobile.keyboard"))
                    Menu {
                        Picker(selection: $controls.pointerMode) {
                            Label(L10n.t("mobile.touch_mode"), systemImage: "hand.point.up.left").tag(false)
                            Label(L10n.t("mobile.pointer_mode"), systemImage: "cursorarrow.motionlines").tag(true)
                        } label: { EmptyView() }
                        Picker(selection: $controls.oneToOne) {
                            Label(L10n.t("mobile.view_fit"), systemImage: "arrow.down.right.and.arrow.up.left").tag(false)
                            Label(L10n.t("mobile.view_actual"), systemImage: "1.magnifyingglass").tag(true)
                        } label: { EmptyView() }
                        if session.displays.count > 1 {
                            Menu(L10n.t("mobile.screens")) {
                                ForEach(Array(session.displays.enumerated()), id: \.element.id) { n, display in
                                    Button {
                                        session.select(display: display.index)
                                    } label: {
                                        if display.index == session.currentDisplay {
                                            Label(L10n.t("mobile.screen_n", ["n": "\(n + 1)"]), systemImage: "checkmark")
                                        } else {
                                            Text(L10n.t("mobile.screen_n", ["n": "\(n + 1)"]))
                                        }
                                    }
                                }
                                Button(L10n.t("mobile.all_screens")) { session.select(display: allDisplays) }
                            }
                        }
                        if session.secureAttention {
                            Button(L10n.t("mobile.ctrl_alt_del")) { session.ctrlAltDel() }
                        }
                        Section {
                            if session.allowed.clipboard {
                                Button { textDialog = true } label: {
                                    Label(L10n.t("mobile.clipboard_send"), systemImage: "doc.on.clipboard")
                                }
                            }
                            if session.offers.files && session.allowed.files {
                                Button { picking = true } label: {
                                    Label(L10n.t("mobile.send_files"), systemImage: "square.and.arrow.up")
                                }
                                Button {
                                    if session.folder == nil { session.list("") }
                                    session.filesOpen = true
                                } label: {
                                    Label(L10n.t("mobile.get_files"), systemImage: "folder")
                                }
                            }
                            Button(action: screenshot) { Label(L10n.t("mobile.screenshot"), systemImage: "camera") }
                            Menu {
                                Picker(selection: Binding(get: { session.quality }, set: { session.choose(quality: $0) })) {
                                    Text(L10n.t("tb.quality_sharp")).tag("sharp")
                                    Text(L10n.t("tb.quality_balanced")).tag("balanced")
                                    Text(L10n.t("tb.quality_fast")).tag("fast")
                                } label: { Text(L10n.t("mobile.quality")) }
                                    .pickerStyle(.inline)
                                if session.offers.resolution && session.allowed.resolution {
                                    Picker(selection: Binding(get: { session.adapted }, set: { adapt($0) })) {
                                        Text(L10n.t("mobile.resolution_pc")).tag(false)
                                        Text(L10n.t("mobile.resolution_phone")).tag(true)
                                    } label: { Text(L10n.t("mobile.resolution")) }
                                        .pickerStyle(.inline)
                                }
                            } label: {
                                Label(L10n.t("mobile.picture"), systemImage: "slider.horizontal.3")
                            }
                            if session.offers.privacy && session.allowed.input {
                                Toggle(isOn: Binding(get: { session.privacy }, set: { session.turn(privacy: $0) })) {
                                    Label(L10n.t("mobile.privacy"), systemImage: "eye.slash")
                                }
                            }
                            if session.offers.audio && session.allowed.audio {
                                Toggle(isOn: Binding(get: { session.sound }, set: { session.turn(sound: $0) })) {
                                    Label(L10n.t("mobile.sound"), systemImage: "speaker.wave.2")
                                }
                            }
                            if session.offers.restart && session.allowed.input {
                                Button { session.askRestart() } label: {
                                    Label(L10n.t("mobile.restart"), systemImage: "arrow.clockwise")
                                }
                            }
                        }
                        Button { session.chatOpen = true } label: { Label(L10n.t("mobile.chat"), systemImage: "bubble.left") }
                        Button { showHelp = true } label: { Label(L10n.t("mobile.gestures_title"), systemImage: "hand.tap") }
                        Toggle(L10n.t("mobile.stats"), isOn: $showStats)
                    } label: {
                        icon("ellipsis.circle")
                    }
                    .accessibilityLabel(L10n.t("mobile.more"))
                    Button(role: .destructive, action: tap { session.stop() }) { icon("xmark") }
                        .accessibilityLabel(L10n.t("mobile.disconnect"))
                    Button(action: tap { folded = true }) { icon("arrow.down.right.and.arrow.up.left") }
                        .accessibilityLabel(L10n.t("mobile.fold_bar"))
                }
                .buttonStyle(.borderless)
                .font(.system(size: 21, weight: .semibold))
                .foregroundStyle(.white)
                .padding(.horizontal, 8).padding(.vertical, 2)
                .background(Capsule().fill(.black.opacity(0.55)))
                // A remote Android phone: its Back, Home and recent apps, in a second bar
                // under the first (all in one did not fit an iPhone's width). Swiping up
                // from the bottom edge goes home on this iPhone, and Android does not
                // always take a system gesture made by an app: buttons, as AnyDesk and
                // TeamViewer show them (as SessionActivity.kt). The phone's
                // ControlService reads these keys.
                if session.remoteOS == "android" && session.allowed.input {
                    HStack(spacing: 6) {
                        Button(action: tap { session.press("BrowserBack") }) { icon("arrowtriangle.left") }
                            .accessibilityLabel(L10n.t("mobile.nav_back"))
                        Button(action: tap { session.press("BrowserHome") }) { icon("circle") }
                            .accessibilityLabel(L10n.t("mobile.nav_home"))
                        Button(action: tap { session.press("ContextMenu") }) { icon("square") }
                            .accessibilityLabel(L10n.t("mobile.nav_recents"))
                    }
                    .buttonStyle(.borderless)
                    .font(.system(size: 19, weight: .semibold))
                    .foregroundStyle(.white)
                    .padding(.horizontal, 8).padding(.vertical, 2)
                    .background(Capsule().fill(.black.opacity(0.55)))
                }
                if showStats {
                    StatsView(prefix: "\(session.agent) · \(L10n.t(session.direct ? "mobile.direct" : "mobile.relayed"))",
                              stats: session.stats)
                }
            }
            .padding(4)
        }
    }

    /// The gestures over the picture. A tap outside the card closes it and goes
    /// no further (the dimmed layer takes it, not the computer's screen).
    @ViewBuilder private var help: some View {
        if showHelp {
            ZStack {
                Color.black.opacity(0.45).ignoresSafeArea()
                    .contentShape(Rectangle())
                    .onTapGesture { showHelp = false }
                GesturesPanel(pointerMode: controls.pointerMode, phone: session.remoteOS == "android", hidden: $gesturesHidden) { showHelp = false }
                    .padding(24)
            }
        }
    }
}

/// The gestures, short, as other remote control apps show them when a session
/// opens: one line each for the mode in use. Same lines as the Android app
/// (SessionActivity.kt, gestureLines).
struct GesturesPanel: View {
    let pointerMode: Bool
    /// A remote phone: one finger swipes there (RemoteScreen.swiped).
    var phone = false
    @Binding var hidden: Bool
    let close: () -> Void

    private var lines: [(gesture: String, action: String)] {
        var all: [(gesture: String, action: String)] = []
        if pointerMode { all.append(("mobile.gesture_move", "mobile.gesture_move_pointer")) }
        all.append(("mobile.gesture_tap", pointerMode ? "mobile.gesture_click_pointer" : "mobile.gesture_click"))
        all.append(("mobile.gesture_hold", "mobile.gesture_right_click"))
        all.append(("mobile.gesture_two_tap", "mobile.gesture_right_click"))
        all.append(("mobile.gesture_hold_move", "mobile.gesture_drag"))
        all.append(("mobile.gesture_two_move", "mobile.gesture_scroll"))
        all.append(("mobile.gesture_pinch", "mobile.gesture_zoom"))
        if !pointerMode {
            all.append(("mobile.gesture_move", phone ? "mobile.gesture_swipe_phone" : "mobile.gesture_move_picture"))
        }
        return all
    }

    private var list: some View {
        VStack(alignment: .leading, spacing: 10) {
            ForEach(lines.indices, id: \.self) { i in
                let line = lines[i]
                HStack(alignment: .top, spacing: 12) {
                    Text(L10n.t(line.gesture)).fontWeight(.semibold)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    Text(L10n.t(line.action))
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
            }
            Text(L10n.t("mobile.gesture_bar")).font(.footnote).foregroundStyle(.secondary)
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text(L10n.t("mobile.gestures_title")).font(.headline)
            // Landscape on a phone: the lines scroll when they do not fit.
            ViewThatFits(in: .vertical) {
                list
                ScrollView { list }
            }
            Button { hidden.toggle() } label: {
                HStack(alignment: .top, spacing: 10) {
                    Image(systemName: hidden ? "checkmark.square.fill" : "square").font(.title3)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(L10n.t("mobile.gestures_dont_show"))
                        Text(L10n.t("mobile.gestures_reopen")).font(.caption).foregroundStyle(.secondary)
                    }
                }
            }
            .buttonStyle(.plain)
            HStack {
                Spacer()
                Button(L10n.t("mobile.ok"), action: close).buttonStyle(.borderedProminent)
            }
        }
        .padding(20)
        .frame(maxWidth: 460)
        .background(RoundedRectangle(cornerRadius: 16).fill(Color(.systemBackground)))
    }
}

/// Places the bar at x, y (0...1 of the room left around it) plus the drag, with
/// its size of now: measured afterwards, an opened bar used the folded button's
/// size and went off the right edge (build 41).
private struct BarPlacement: Layout {
    var x: Double
    var y: Double
    var drag: CGSize

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        proposal.replacingUnspecifiedDimensions()
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        guard let bar = subviews.first else { return }
        let size = bar.sizeThatFits(.unspecified)
        let roomX = max(bounds.width - size.width, 0), roomY = max(bounds.height - size.height, 0)
        let px = min(max(x * roomX + drag.width, 0), roomX)
        let py = min(max(y * roomY + drag.height, 0), roomY)
        bar.place(at: CGPoint(x: bounds.minX + px, y: bounds.minY + py), proposal: ProposedViewSize(size))
    }
}

/// The bar's size, measured, to work out where a drag left it.
private struct BarSize: PreferenceKey {
    static var defaultValue: CGSize = .zero
    static func reduce(value: inout CGSize, nextValue: () -> CGSize) { value = nextValue() }
}

/// The numbers line: only this view follows the numbers.
private struct StatsView: View {
    let prefix: String
    @ObservedObject var stats: StatsLine

    var body: some View {
        Text("\(prefix) · \(stats.text)")
            .font(.caption2.monospacedDigit()).foregroundStyle(.white)
            .padding(.horizontal, 8).padding(.vertical, 3)
            .background(Capsule().fill(.black.opacity(0.55)))
    }
}

struct ViewerChat: View {
    @ObservedObject var session: ViewerSession
    @State private var draft = ""

    var body: some View {
        NavigationStack {
            VStack(spacing: 0) {
                ScrollView {
                    VStack(alignment: .leading, spacing: 8) {
                        ForEach(session.chat) { line in
                            Text(line.text)
                                .padding(8)
                                .background(RoundedRectangle(cornerRadius: 10).fill(
                                    line.fromTechnician ? Color(.secondarySystemBackground) : Color.accentColor.opacity(0.18)))
                                .frame(maxWidth: .infinity, alignment: line.fromTechnician ? .leading : .trailing)
                        }
                    }
                    .padding()
                }
                .scrollDismissesKeyboard(.immediately)
                HStack {
                    TextField(L10n.t("mobile.chat_placeholder"), text: $draft)
                        .textFieldStyle(.roundedBorder)
                        .onSubmit(send)
                    Button(L10n.t("mobile.send"), action: send).disabled(draft.isEmpty)
                }
                .padding()
            }
            .navigationTitle(session.agent.isEmpty ? L10n.t("mobile.chat") : session.agent)
            .navigationBarTitleDisplayMode(.inline)
            // Closing by dragging the sheet down was not found (build 17).
            .toolbar {
                Button(L10n.t("mobile.done")) { session.chatOpen = false }
            }
        }
    }

    private func send() {
        session.send(chat: draft)
        draft = ""
    }
}

/// The results of the menu and the transfers going on, apart from each other.
struct SessionNotices: View {
    @ObservedObject var session: ViewerSession

    var body: some View {
        VStack(spacing: 8) {
            ForEach(session.transfers) { t in TransferLine(transfer: t) }
            if let notice = session.notice {
                NoticeLine(text: notice) { session.notice = nil }
                    .task(id: notice) {
                        try? await Task.sleep(nanoseconds: 5_000_000_000)
                        if session.notice == notice { session.notice = nil }
                    }
            }
        }
        .frame(maxWidth: .infinity)
    }
}

private struct TransferLine: View {
    @ObservedObject var transfer: Transfer

    var body: some View {
        let percent = transfer.total > 0 ? "\(transfer.done * 100 / transfer.total)" : "0"
        NoticeLine(text: transfer.upload
            ? L10n.t("viewer.file_sending", ["name": transfer.name, "percent": percent])
            : L10n.t("mobile.file_receiving", ["name": transfer.name, "percent": percent])) {}
    }
}

private struct NoticeLine: View {
    let text: String
    let tap: () -> Void

    var body: some View {
        Text(text)
            .font(.footnote).foregroundStyle(.white).multilineTextAlignment(.center)
            .padding(.horizontal, 12).padding(.vertical, 8)
            .background(RoundedRectangle(cornerRadius: 10).fill(.black.opacity(0.75)))
            .onTapGesture(perform: tap)
            .accessibilityIdentifier("notice")
    }
}

/// Text for the computer, sent and pasted there (or only copied). The phone's
/// clipboard comes in with the paste button (no question from iOS that way).
private struct ClipboardSheet: View {
    @ObservedObject var session: ViewerSession
    let close: () -> Void
    @State private var text = ""
    @FocusState private var focused: Bool

    var body: some View {
        NavigationStack {
            VStack(alignment: .leading, spacing: 12) {
                Text(L10n.t("mobile.clipboard_hint")).font(.callout).foregroundStyle(.secondary)
                TextEditor(text: $text)
                    .focused($focused)
                    .frame(minHeight: 100)
                    .overlay(RoundedRectangle(cornerRadius: 8).stroke(Color(.separator)))
                    .accessibilityIdentifier("clipboardText")
                PasteButton(payloadType: String.self) { strings in
                    if let first = strings.first { DispatchQueue.main.async { text = first } }
                }
                .labelStyle(.titleAndIcon)
                HStack(spacing: 12) {
                    Button(L10n.t("mobile.copy_on_pc")) { send(paste: false) }
                        .buttonStyle(.bordered)
                    Button(L10n.t("mobile.paste_on_pc")) { send(paste: true) }
                        .buttonStyle(.borderedProminent)
                }
                .disabled(text.isEmpty)
                .frame(maxWidth: .infinity, alignment: .trailing)
                Spacer(minLength: 0)
            }
            .padding()
            .navigationTitle(L10n.t("mobile.clipboard_send"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(L10n.t("mobile.cancel")) { focused = false; close() }
                }
            }
        }
    }

    private func send(paste: Bool) {
        focused = false
        session.sendClipboard(text, paste: paste)
        close()
    }
}

/// The computer's files: folders to open, files to save on this phone (the
/// NuviraHub folder of the Files app).
private struct FilesSheet: View {
    @ObservedObject var session: ViewerSession

    var body: some View {
        NavigationStack {
            VStack(alignment: .leading, spacing: 0) {
                Text(session.folder.map { $0.path.isEmpty ? L10n.t("mobile.files_places") : $0.path } ?? L10n.t("mobile.connecting"))
                    .font(.caption.monospaced()).foregroundStyle(.secondary)
                    .padding(.horizontal).padding(.vertical, 6)
                if let folder = session.folder, !folder.error.isEmpty {
                    Text(L10n.reason(folder.error)).foregroundStyle(.red).padding(.horizontal)
                }
                List {
                    if let folder = session.folder, !folder.path.isEmpty {
                        Button { session.list(SessionFiles.parent(of: folder.path)) } label: {
                            Label(L10n.t("mobile.files_up"), systemImage: "arrow.up")
                        }
                    }
                    ForEach(session.folder?.entries ?? []) { e in
                        Button {
                            if e.dir {
                                session.list(e.path)
                            } else {
                                session.download(e, to: SessionFiles.downloadTarget(e.name))
                            }
                        } label: {
                            HStack {
                                Label(e.name, systemImage: e.dir ? "folder" : "doc").lineLimit(1)
                                Spacer()
                                if !e.dir {
                                    Text(ByteCountFormatter.string(fromByteCount: e.size, countStyle: .file))
                                        .font(.caption).foregroundStyle(.secondary)
                                }
                            }
                        }
                    }
                    if let folder = session.folder, folder.error.isEmpty, folder.entries.isEmpty {
                        Text(L10n.t("mobile.files_empty")).foregroundStyle(.secondary)
                    }
                }
                .listStyle(.plain)
                Text(L10n.t("mobile.files_hint")).font(.caption).foregroundStyle(.secondary)
                    .padding(.horizontal).padding(.top, 8)
                // Under the sheet they could not be seen: shown in it.
                SessionNotices(session: session).padding()
            }
            .navigationTitle(L10n.t("mobile.files_title", ["agent": session.agent]))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                Button(L10n.t("mobile.done")) { session.filesOpen = false }
            }
        }
    }
}

/// Files of the session on this phone: what was received (the app's Documents,
/// shown by the Files app), and the copies of the files sent.
@MainActor
enum SessionFiles {
    static var documents: URL { FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0] }

    /// A free name in Documents for a file received.
    static func downloadTarget(_ name: String) -> URL {
        free(safe(name), in: documents)
    }

    /// Picked files copied here first (the picker's access ends), then sent.
    static func send(_ urls: [URL], session: ViewerSession) {
        let outbox = FileManager.default.temporaryDirectory.appendingPathComponent("out", isDirectory: true)
        for url in urls {
            let name = url.lastPathComponent
            let scoped = url.startAccessingSecurityScopedResource()
            defer { if scoped { url.stopAccessingSecurityScopedResource() } }
            do {
                let dir = outbox.appendingPathComponent(UUID().uuidString, isDirectory: true)
                try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
                let copy = dir.appendingPathComponent(safe(name))
                try FileManager.default.copyItem(at: url, to: copy)
                let size = (try? FileManager.default.attributesOfItem(atPath: copy.path)[.size] as? NSNumber)?.int64Value ?? 0
                session.upload(path: copy.path, name: name, size: size)
            } catch {
                NSLog("%@", "NuviraHub viewer: file not read: \(error)")
                session.notice = L10n.t("viewer.file_failed", ["name": name, "reason": error.localizedDescription])
            }
        }
    }

    /// A screenshot as PNG in Documents: the message for the person.
    static func saveScreenshot(_ image: CGImage?, agent: String) -> String {
        guard let image, let data = UIImage(cgImage: image).pngData() else {
            return L10n.t("mobile.screenshot_failed", ["reason": "-"])
        }
        let formatter = DateFormatter()
        formatter.dateFormat = "yyyy-MM-dd HH.mm.ss"
        let name = safe("nuvira-\(agent.isEmpty ? "screen" : agent) \(formatter.string(from: Date())).png")
        do {
            let url = free(name, in: documents)
            try data.write(to: url)
            NSLog("%@", "NuviraHub viewer: screenshot \(image.width)x\(image.height) saved as \(url.lastPathComponent)")
            return L10n.t("mobile.screenshot_saved", ["folder": L10n.t("mobile.files_app_folder")])
        } catch {
            return L10n.t("mobile.screenshot_failed", ["reason": error.localizedDescription])
        }
    }

    /// The folder above `path` ("" above a drive or the root: the places).
    static func parent(of path: String) -> String {
        var trimmed = path
        while let last = trimmed.last, last == "/" || last == "\\" { trimmed.removeLast() }
        guard let cut = trimmed.lastIndex(where: { $0 == "/" || $0 == "\\" }) else { return "" }
        if cut == trimmed.startIndex { return path == "/" ? "" : "/" }
        if trimmed.count == 2 && trimmed.hasSuffix(":") { return "" }
        var up = String(trimmed[..<cut])
        if up.count == 2 && up.hasSuffix(":") { up += "\\" }
        return up == path ? "" : up
    }

    private static func free(_ name: String, in dir: URL) -> URL {
        var url = dir.appendingPathComponent(name)
        let base = (name as NSString).deletingPathExtension
        let ext = (name as NSString).pathExtension
        var n = 2
        while FileManager.default.fileExists(atPath: url.path) {
            url = dir.appendingPathComponent(ext.isEmpty ? "\(base) (\(n))" : "\(base) (\(n)).\(ext)")
            n += 1
        }
        return url
    }

    private static func safe(_ name: String) -> String {
        let cleaned = name.components(separatedBy: CharacterSet(charactersIn: "/\\:*?\"<>|\u{0}")).joined(separator: "_")
        return cleaned.trimmingCharacters(in: .whitespaces).isEmpty ? "file" : cleaned
    }
}
