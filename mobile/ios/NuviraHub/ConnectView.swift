// The Connect tab: the computer's ID and password, the recent connections, and the
// session page (the computer's screen with its menu).

import Security
import SwiftUI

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

struct ConnectView: View {
    @ObservedObject var model: AppModel
    @State private var computerID = ""
    @State private var password = ""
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
                        .keyboardType(.numberPad)
                        .font(.system(.title3, design: .monospaced))
                        .focused($focus, equals: .id)
                        .onChange(of: computerID) { _ in
                            if let saved = Passwords.get(id: cleanID, server: Nuvira.server) { password = saved }
                        }
                    SecureField(L10n.t("mobile.password"), text: $password)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .focused($focus, equals: .password)
                        .onSubmit(connect)
                    Toggle(L10n.t("mobile.remember_password"), isOn: $remember)
                        .onChange(of: remember) { on in UserDefaults.standard.set(on, forKey: "rememberPassword") }
                    Button(action: connect) {
                        Text(L10n.t("mobile.connect")).font(.headline).frame(maxWidth: .infinity)
                    }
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
                            // Not saved: the password typed for this same ID is kept.
                            let typedFor = cleanID
                            computerID = computer.id
                            password = Passwords.get(id: computer.id, server: computer.server)
                                ?? (typedFor == computer.id ? password : "")
                            if password.isEmpty { focus = .password } else { connect() }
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
            .navigationTitle(L10n.t("mobile.tab_connect"))
            .toolbar {
                Button { showSettings = true } label: { Image(systemName: "gearshape") }
                    .accessibilityLabel(L10n.t("mobile.settings"))
            }
            .sheet(isPresented: $showSettings) {
                SettingsView(sharing: model.sharing) { model.serverChanged() }
            }
        }
        .sessionHost($session, onDismiss: { recents = Recents.all }) { session in
            if remember { Passwords.set(password, id: session.target, server: Nuvira.server) }
        }
    }

    private var cleanID: String { computerID.filter { !$0.isWhitespace } }

    private func connect() {
        guard !cleanID.isEmpty else { return }
        focus = nil
        let session = ViewerSession(target: cleanID)
        session.start(password: password)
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

    var body: some View {
        ZStack(alignment: .top) {
            Color.black.ignoresSafeArea()
            RemoteScreen(session: session, controls: controls)
                .ignoresSafeArea(.keyboard)
                .opacity(session.phase == .connected ? 1 : 0)
            if session.phase == .connected {
                // Kept above the keyboard and its key bar (the page itself ignores them).
                GeometryReader { geo in movable(in: geo.size) }
                    .padding(.bottom, controls.keyboardInset)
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
            // Ended before the page was up (it could not start).
            if case .ended(let reason) = session.phase { close(reason) }
        }
        .onDisappear {
            UIApplication.shared.isIdleTimerDisabled = false
            session.stop()
        }
        // In the background iOS stops the app: the session ends now, the computer
        // is told (it would otherwise wait for it).
        .onChange(of: scenePhase) { phase in
            if phase == .background { session.stop() }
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
    }

    private var waiting: some View {
        VStack(spacing: 18) {
            Spacer()
            ProgressView().tint(.white).scaleEffect(1.4)
            Text(session.phase == .pending ? L10n.t("mobile.pending") : L10n.t("mobile.connecting"))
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
                GesturesPanel(pointerMode: controls.pointerMode, hidden: $gesturesHidden) { showHelp = false }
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
        if !pointerMode { all.append(("mobile.gesture_move", "mobile.gesture_move_picture")) }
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
