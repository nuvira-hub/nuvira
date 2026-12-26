// NuviraHub for iPhone and iPad. Share: shows the ID and the password to give the
// technician, starts the screen share (the broadcast extension does the rest) and
// keeps the chat of the session. Connect: this phone controls a computer
// (ConnectView.swift). Address book: the computers of a NuviraHub Pro server's
// address book (AddressBookView.swift).

import ReplayKit
import SwiftUI

@main
struct NuviraHubApp: App {
    init() {
        #if DEBUG
        // The UI tests (NuviraHubUITests) bring their own server.
        let args = CommandLine.arguments
        if let i = args.firstIndex(of: "-uiTestServer"), i + 1 < args.count { Nuvira.server = args[i + 1] }
        #endif
        Nuvira.start(logName: "app.log")
        #if DEBUG
        UITestShare.startIfAsked()
        #endif
    }

    var body: some Scene {
        WindowGroup { RootView() }
    }
}

struct RootView: View {
    @StateObject private var model = AppModel()
    @StateObject private var book = BookModel()
    @AppStorage("tab") private var tab = 0
    /// Looks for the share's sign of life while the app is in front (AppModel.check).
    private let clock = Timer.publish(every: 5, on: .main, in: .common).autoconnect()

    var body: some View {
        TabView(selection: $tab) {
            ContentView(model: model)
                .tabItem { Label(L10n.t("mobile.tab_share"), systemImage: "rectangle.portrait.on.rectangle.portrait") }
                .tag(0)
            ConnectView(model: model)
                .tabItem { Label(L10n.t("mobile.tab_connect"), systemImage: "desktopcomputer") }
                .tag(1)
            AddressBookView(model: model, book: book)
                .tabItem { Label(L10n.t("address_book.title"), systemImage: "person.crop.rectangle.stack") }
                .tag(2)
        }
        .onReceive(clock) { _ in model.check() }
    }
}

@MainActor
final class AppModel: ObservableObject {
    @Published var id: String? = Nuvira.cachedID
    @Published var password = Nuvira.password
    @Published var status = ShareStatus.current
    @Published var chat = ChatStore.lines
    @Published var registering = false
    @Published var registerError: String?
    /// iOS says the screen is shared, but never started NuviraHub's extension.
    @Published var shareNotStarted = false
    private var pickerOpened = false
    private var waitingSince: Date?
    private var observer: SignalObserver?

    init() {
        observer = Signal.status.observe { [weak self] in self?.refresh() }
        refresh()
        // Restored from a backup, which leaves the device key out: the last share's ID
        // was the old phone's, this one gets its own.
        if Nuvira.cachedID == nil, !sharing, status.id != nil {
            id = nil
            ShareStatus.current = ShareStatus()
            status = ShareStatus()
        }
    }

    var sharing: Bool { status.sharing }

    /// While sharing: the extension may be gone without a word.
    func check() {
        if sharing { refresh() }
        checkStarted()
    }

    /// The system's picker is about to open to start a share. With the screen already
    /// captured (a recording, AirPlay) nothing can be told apart later.
    func willOpenPicker() {
        guard !shareNotStarted else { return }
        pickerOpened = !Self.captured
        waitingSince = nil
    }

    /// Now and then iOS shows the share as active without having started the extension
    /// ("Launch failed" in its log, seen on iOS 27.2 on 2026-12-26, right after an
    /// update of the app): the app would go on saying "not sharing" without a word. So:
    /// the picker was opened, the screen is captured, and there is no share after a while.
    private func checkStarted() {
        guard pickerOpened else { return }
        if status.state != .idle {
            pickerOpened = false
            waitingSince = nil
            shareNotStarted = false
        } else if !Self.captured {
            // Not confirmed yet, or stopped.
            if shareNotStarted { pickerOpened = false }
            waitingSince = nil
            shareNotStarted = false
        } else if let since = waitingSince {
            if Date().timeIntervalSince(since) > 4 { shareNotStarted = true }
        } else {
            waitingSince = Date()
        }
    }

    private static var captured: Bool {
        UIApplication.shared.connectedScenes.contains { scene in
            guard let scene = scene as? UIWindowScene else { return false }
            if #available(iOS 17.0, *) { return scene.traitCollection.sceneCaptureState == .active }
            return scene.screen.isCaptured
        }
    }

    func refresh() {
        let last = ShareStatus.current
        if last.sharing && ShareBeat.missing {
            // The extension was killed: the share is over, as when it is stopped, with
            // a new password (should it be alive after all, its next sign of life puts
            // both back).
            Nuvira.password = Nuvira.newPassword()
            ShareStatus.current = ShareStatus(state: .idle, id: last.id)
            pickerOpened = false
        }
        status = ShareStatus.current
        // Started (also when it ends before the next check).
        if status.state != .idle { checkStarted() }
        chat = ChatStore.lines
        password = Nuvira.password
        if let id = status.id { self.id = id }
    }

    /// Learns the ID (first start, other server), unless sharing: the extension is
    /// registered then.
    func register(force: Bool = false) {
        guard !sharing, !registering, force || id == nil else { return }
        registering = true
        registerError = nil
        Task {
            do {
                id = try await Nuvira.register()
            } catch {
                registerError = L10n.reason((error as? NuviraError)?.message ?? error.localizedDescription)
            }
            registering = false
        }
    }

    func newPassword() {
        guard !sharing else { return }
        Nuvira.password = Nuvira.newPassword()
        password = Nuvira.password
    }

    func endSession() { Signal.endSession.post() }

    /// Another server: the ID of the old one (also in the last share's status) no
    /// longer holds, the new server gives one.
    func serverChanged() {
        id = nil
        ShareStatus.current = ShareStatus()
        register(force: true)
    }

    /// Asks the extension to stop; if it does not answer (it is not running any
    /// more, the status is stale), the system's picker stops the broadcast.
    func stopSharing(fallback: @escaping () -> Void) {
        Signal.stopShare.post()
        DispatchQueue.main.asyncAfter(deadline: .now() + 2) { [weak self] in
            self?.refresh()
            if self?.sharing == true { fallback() }
        }
    }

    func send(_ text: String) {
        let text = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return }
        ChatStore.send(text)
        chat = ChatStore.lines
    }
}

/// The Share tab.
struct ContentView: View {
    @ObservedObject var model: AppModel
    @Environment(\.scenePhase) private var phase
    @State private var showSettings = false
    @State private var draft = ""
    @StateObject private var launcher = BroadcastLauncher()

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(spacing: 20) {
                    credentials
                    shareButton
                    statusLine
                    if model.status.state == .connected { chatBox }
                    Text(L10n.t("mobile.view_only_note"))
                        .font(.footnote).foregroundStyle(.secondary).multilineTextAlignment(.center)
                    // iOS locks the screen by itself after its Auto-Lock time, also while
                    // sharing from another app (no app may stop it there): that ends the share.
                    Text(L10n.t("mobile.ios_autolock"))
                        .font(.footnote).foregroundStyle(.secondary).multilineTextAlignment(.center)
                    credits
                }
                .padding()
                .frame(maxWidth: 560)
                .frame(maxWidth: .infinity)
            }
            .keyboardDismissable()
            .navigationTitle("NuviraHub")
            .toolbar {
                Button { showSettings = true } label: { Image(systemName: "gearshape") }
                    .accessibilityIdentifier("settings")
                    .accessibilityLabel(L10n.t("mobile.settings"))
            }
            .sheet(isPresented: $showSettings) {
                SettingsView(sharing: model.sharing) { model.serverChanged() }
            }
        }
        .onAppear { model.refresh(); model.register() }
        .onChange(of: phase) { phase in
            if phase == .active { model.refresh(); model.register() }
        }
        // Locking the phone ends the broadcast (iOS): while sharing, the app on
        // screen keeps it awake (only while it is in the foreground).
        .onChange(of: model.sharing) { sharing in
            UIApplication.shared.isIdleTimerDisabled = sharing
            // Back from a share: the ID of the server, if not known yet.
            if !sharing { model.register() }
        }
        .onAppear { UIApplication.shared.isIdleTimerDisabled = model.sharing }
    }

    private var credentials: some View {
        VStack(spacing: 12) {
            labelled(L10n.t("mobile.your_id")) {
                if let id = model.id {
                    Text(grouped(id)).font(.system(size: 34, weight: .semibold, design: .monospaced))
                        .textSelection(.enabled)
                } else if model.registering {
                    ProgressView()
                } else {
                    VStack(spacing: 6) {
                        Text(L10n.t("mobile.no_id")).foregroundStyle(.secondary)
                        if let error = model.registerError {
                            Text(error).font(.caption).foregroundStyle(.red).multilineTextAlignment(.center)
                        }
                        Button(L10n.t("mobile.retry")) { model.register(force: true) }
                    }
                }
            }
            labelled(L10n.t("mobile.password")) {
                HStack {
                    Text(model.password).font(.system(size: 28, weight: .medium, design: .monospaced))
                        .textSelection(.enabled)
                    Button { model.newPassword() } label: { Image(systemName: "arrow.clockwise") }
                        .disabled(model.sharing)
                        .accessibilityLabel(L10n.t("mobile.new_password"))
                }
            }
        }
    }

    private func labelled<Content: View>(_ title: String, @ViewBuilder _ content: () -> Content) -> some View {
        VStack(spacing: 4) {
            Text(title).font(.subheadline).foregroundStyle(.secondary)
            content()
        }
        .frame(maxWidth: .infinity)
        .padding()
        .background(RoundedRectangle(cornerRadius: 14).fill(Color(.secondarySystemBackground)))
    }

    private func grouped(_ id: String) -> String {
        guard id.count == 9, id.allSatisfy(\.isNumber) else { return id }
        let chars = Array(id)
        return "\(String(chars[0..<3])) \(String(chars[3..<6])) \(String(chars[6..<9]))"
    }

    private var shareButton: some View {
        VStack(spacing: 8) {
            Button {
                if model.sharing {
                    model.stopSharing(fallback: launcher.open)
                } else {
                    // After a start that failed the same window stops the share.
                    model.willOpenPicker()
                    launcher.open()
                }
            } label: {
                Text(model.sharing || model.shareNotStarted ? L10n.t("mobile.stop_sharing") : L10n.t("mobile.share_screen"))
                    .font(.headline).foregroundStyle(.white)
                    .frame(maxWidth: .infinity, minHeight: 54)
                    .background(RoundedRectangle(cornerRadius: 14).fill(Color(red: 0.075, green: 0.43, blue: 0.55)))
            }
            // The system's picker (only it may start a broadcast), in the page but
            // not seen: the button above presses its own button.
            BroadcastPicker(launcher: launcher).frame(width: 1, height: 1).opacity(0.01)
                .accessibilityHidden(true)
            if model.shareNotStarted {
                Label(L10n.t("mobile.ios_share_not_started"), systemImage: "exclamationmark.triangle.fill")
                    .font(.callout).foregroundStyle(.red)
                    .accessibilityIdentifier("shareNotStarted")
            } else if !model.sharing {
                Text(L10n.t("mobile.share_hint"))
                    .font(.footnote).foregroundStyle(.secondary).multilineTextAlignment(.center)
            }
        }
    }

    private var statusLine: some View {
        let status = model.status
        let text: String
        switch status.state {
        case .idle: text = L10n.t("mobile.status_idle")
        case .offline: text = L10n.t("mobile.status_offline")
        case .waiting: text = L10n.t("mobile.status_waiting")
        case .connected: text = L10n.t("mobile.status_connected", ["viewer": status.viewer ?? ""])
        case .locked: text = L10n.t("mobile.locked")
        }
        return VStack(spacing: 8) {
            Label(text, systemImage: status.state == .connected ? "eye.fill" : "dot.radiowaves.left.and.right")
                .font(.callout)
                .accessibilityIdentifier("shareStatus")
            // With what to check (no network, server not found, its identity changed...).
            if let reason = status.offlineReason {
                Text(reason)
                    .font(.footnote).foregroundStyle(.secondary).multilineTextAlignment(.center)
                    .accessibilityIdentifier("shareOfflineReason")
            }
            if status.state == .connected {
                Button(L10n.t("mobile.end_session"), role: .destructive) { model.endSession() }
                    .buttonStyle(.bordered)
            }
        }
    }

    private var chatBox: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(L10n.t("mobile.chat")).font(.headline)
            ForEach(model.chat) { line in
                Text(line.text)
                    .padding(8)
                    .background(RoundedRectangle(cornerRadius: 10)
                        .fill(line.fromTechnician ? Color(.secondarySystemBackground) : Color.accentColor.opacity(0.18)))
                    .frame(maxWidth: .infinity, alignment: line.fromTechnician ? .leading : .trailing)
            }
            HStack {
                TextField(L10n.t("mobile.chat_placeholder"), text: $draft)
                    .textFieldStyle(.roundedBorder)
                    .onSubmit(send)
                Button(L10n.t("mobile.send"), action: send).disabled(draft.isEmpty)
            }
        }
    }

    private func send() {
        model.send(draft)
        draft = ""
    }

    /// Required by the licence's additional terms (ADDITIONAL-TERMS.md).
    private var credits: some View {
        // "Source code" on a line of its own, as on Android (owner, 2026-12-22).
        // The link in the accent colour, as on Android (it was grey like the text).
        VStack(spacing: 2) {
            Text("NuviraHub © 2026 Alessandro Blason · AGPL-3.0").foregroundStyle(.secondary)
            Link("Source code", destination: Nuvira.sourceURL)
        }
        .font(.caption2).multilineTextAlignment(.center)
        .padding(.top, 12)
    }
}

/// Opens the system's broadcast picker (set to NuviraHub's extension) from our
/// own button: iOS lets only the picker's button start a broadcast, so it is
/// pressed from code. The first tap on the picker itself (44 points in a corner)
/// missed whenever the picker was stretched over a larger button (2026-12-19).
@MainActor
final class BroadcastLauncher: ObservableObject {
    let picker: RPSystemBroadcastPickerView = {
        let picker = RPSystemBroadcastPickerView(frame: CGRect(x: 0, y: 0, width: 44, height: 44))
        picker.preferredExtension = Nuvira.extensionID
        picker.showsMicrophoneButton = false
        return picker
    }()

    func open() {
        for case let button as UIButton in picker.subviews {
            button.sendActions(for: .touchUpInside)
            return
        }
    }
}

/// Puts the launcher's picker in the page (it must be in a window to open).
struct BroadcastPicker: UIViewRepresentable {
    let launcher: BroadcastLauncher

    func makeUIView(context: Context) -> UIView {
        let host = UIView(frame: .zero)
        host.addSubview(launcher.picker)
        return host
    }

    func updateUIView(_ host: UIView, context: Context) {}
}

struct SettingsView: View {
    /// While sharing the server cannot change: the share in progress is on the old one.
    var sharing: Bool
    var serverChanged: () -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var server = Nuvira.server
    @AppStorage(TestBuild.forceRelayKey) private var forceRelay = false
    /// The new server is being checked (Done waits for it).
    @State private var checking = false
    /// Why the new server did not answer the check (a message key), until changed.
    @State private var unanswered: String?

    /// The server's address checked as typed (as RustDesk does with its server fields);
    /// whether it answers only at Done, and saving anyway is the person's choice.
    private var invalid: Bool { !sharing && !Nuvira.serverValid(server) }
    private var changed: Bool { !sharing && server.trimmingCharacters(in: .whitespaces) != Nuvira.server }

    private func save() {
        Nuvira.server = server
        serverChanged()
        dismiss()
    }

    private func done() {
        guard changed else { return dismiss() }
        guard !invalid, !checking else { return }
        let typed = server.trimmingCharacters(in: .whitespaces)
        if typed.isEmpty { return save() }
        checking = true
        Task {
            let reason = await Nuvira.checkServer(typed)
            checking = false
            if let reason { unanswered = reason } else { save() }
        }
    }

    /// "0.1.1 (52)": CFBundleShortVersionString and CFBundleVersion.
    static var version: String {
        let info = Bundle.main.infoDictionary ?? [:]
        let name = info["CFBundleShortVersionString"] as? String ?? "?"
        let build = info["CFBundleVersion"] as? String ?? "?"
        return "\(name) (\(build))"
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    TextField("connect.nuvirahub.dev", text: $server)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .keyboardType(.URL)
                        .submitLabel(.done)
                        .onSubmit(done)
                        .onChange(of: server) { _ in unanswered = nil }
                        .disabled(sharing || checking)
                        .accessibilityIdentifier("serverField")
                    if invalid {
                        Text(L10n.t("mobile.server_invalid")).font(.footnote).foregroundStyle(.red)
                    }
                    if checking {
                        HStack(spacing: 10) {
                            ProgressView()
                            Text(L10n.t("mobile.server_checking")).foregroundStyle(.secondary)
                        }
                    }
                    if let unanswered {
                        VStack(alignment: .leading, spacing: 10) {
                            Text(L10n.reason(unanswered) + "\n" + L10n.t("mobile.server_check_failed"))
                                .font(.footnote).foregroundStyle(.red)
                            HStack {
                                Button(L10n.t("mobile.server_edit")) { self.unanswered = nil }
                                    .buttonStyle(.bordered)
                                    .accessibilityIdentifier("serverEdit")
                                Spacer()
                                Button(L10n.t("mobile.server_save_anyway")) { save() }
                                    .buttonStyle(.borderedProminent)
                                    .accessibilityIdentifier("serverSaveAnyway")
                            }
                        }
                    }
                } header: {
                    Text(L10n.t("mobile.server"))
                } footer: {
                    Text(L10n.t(sharing ? "mobile.server_locked" : "mobile.server_hint"))
                }
                if TestBuild.active {
                    Section {
                        Toggle(L10n.t("mobile.force_relay"), isOn: $forceRelay)
                    } footer: {
                        Text(L10n.t("mobile.force_relay_hint"))
                    }
                }
                // Version and build, as other remote-control apps show in their settings:
                // centred at the bottom, just above the credits (as on Android).
                Section {
                } footer: {
                    VStack(spacing: 4) {
                        Text(L10n.t("mobile.version", ["v": Self.version]))
                        Text("NuviraHub © 2026 Alessandro Blason · AGPL-3.0")
                        Link("Source code", destination: Nuvira.sourceURL).foregroundStyle(.tint)
                    }
                    .font(.caption2)
                    .multilineTextAlignment(.center)
                    .frame(maxWidth: .infinity)
                }
            }
            .navigationTitle(L10n.t("mobile.settings"))
            .toolbar {
                Button(L10n.t("mobile.done"), action: done)
                    .disabled(checking || (changed && invalid) || unanswered != nil)
                    .accessibilityIdentifier("settingsDone")
            }
            // Swiped down: closed without the server when it is not saved (the old one stays).
            .interactiveDismissDisabled(checking)
        }
    }
}

extension View {
    /// Ways to close the keyboard, which covers the list below the fields: scrolling, and
    /// a button above it (the number pad of the ID has no key for that).
    func keyboardDismissable() -> some View {
        scrollDismissesKeyboard(.immediately)
            .toolbar {
                ToolbarItemGroup(placement: .keyboard) {
                    Spacer()
                    Button(L10n.t("mobile.done")) {
                        UIApplication.shared.sendAction(
                            #selector(UIResponder.resignFirstResponder), to: nil, from: nil, for: nil)
                    }
                    .accessibilityIdentifier("keyboardDone")
                }
            }
    }
}
