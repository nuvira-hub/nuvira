// The Address book tab (NuviraHub Pro servers): sign-in with the account (two-factor
// code, single sign-on in an in-app browser page), the books the account sees with
// who is online, a tap connects, and the entries can be added, changed and deleted
// where the account may. The requests go through the Rust core (client/mobile,
// book.rs); the sign-in's token stays in the Keychain, never the password.

import NuviraMobile
import SafariServices
import Security
import SwiftUI

/// The address book sign-in of each server, in the Keychain (this device only).
enum AccountToken {
    private static func query(server: String) -> [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: "dev.nuvirahub.app.account",
            kSecAttrAccount as String: server,
        ]
    }

    static func get(server: String) -> String? {
        var q = query(server: server)
        q[kSecReturnData as String] = true
        q[kSecMatchLimit as String] = kSecMatchLimitOne
        var out: CFTypeRef?
        guard SecItemCopyMatching(q as CFDictionary, &out) == errSecSuccess, let data = out as? Data,
              let token = String(data: data, encoding: .utf8), !token.isEmpty else { return nil }
        return token
    }

    static func set(_ token: String?, server: String) {
        let q = query(server: server)
        SecItemDelete(q as CFDictionary)
        guard let token, !token.isEmpty else { return }
        var add = q
        add[kSecValueData as String] = Data(token.utf8)
        add[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        SecItemAdd(add as CFDictionary, nil)
    }
}

struct BookEntry: Codable, Identifiable, Equatable {
    var id: Int64 = 0
    var bookId: Int64
    var deviceId: String = ""
    var name: String = ""
    var company: String = ""
    var contact: String = ""
    var email: String = ""
    var phone: String = ""
    var notes: String = ""
    var password: String = ""
    var group: String = ""
    var tags: [String] = []
    var online: Bool = false
    var lastSeen: Int64 = 0
    var computerName: String = ""

    /// The entry's name, else the computer's, else its ID (as on the desktop).
    var title: String {
        let n = name.trimmingCharacters(in: .whitespaces)
        if !n.isEmpty { return n }
        return computerName.isEmpty ? BookEntry.grouped(deviceId) : computerName
    }

    /// Row 2: the computer's own name when it says more than the title, and the ID.
    var subtitle: String {
        let id = BookEntry.grouped(deviceId)
        return computerName.isEmpty || computerName == title ? id : "\(computerName) · \(id)"
    }

    static func grouped(_ id: String) -> String {
        guard id.count == 9, id.allSatisfy(\.isNumber) else { return id }
        let c = Array(id)
        return "\(String(c[0..<3])) \(String(c[3..<6])) \(String(c[6..<9]))"
    }

    func matches(_ query: String) -> Bool {
        let q = query.lowercased()
        let compact = q.filter { !$0.isWhitespace }
        if !compact.isEmpty && deviceId.contains(compact) { return true }
        return [name, company, contact, computerName, group, email, phone, notes].contains { $0.lowercased().contains(q) }
            || tags.contains { $0.lowercased().contains(q) }
    }
}

struct AddressBook: Codable, Identifiable, Equatable {
    var id: Int64
    var name: String
    var personal: Bool
    /// "view", "edit", "manage", "owner", "admin" ("" from servers before roles).
    var access: String
    var entries: [BookEntry]

    var editable: Bool { access != "view" }

    var title: String { personal ? L10n.t("address_book.personal_book") : name }
}

struct BookAccount: Codable, Equatable {
    var id: Int64
    var username: String
    /// "admin", "technician" or "readonly" (connects only).
    var role: String
    var twoFactor: Bool
}

/// A single sign-on waiting in the browser page.
struct SsoPage: Identifiable {
    let id = UUID()
    let url: URL
    /// The ID the server's confirmation page names, when it has one.
    let deviceID: String?
}

/// The requests to the Rust core, off the main thread.
enum BookAPI {
    private static let decoder: JSONDecoder = {
        let d = JSONDecoder()
        d.keyDecodingStrategy = .convertFromSnakeCase
        return d
    }()

    private static let encoder: JSONEncoder = {
        let e = JSONEncoder()
        e.keyEncodingStrategy = .convertToSnakeCase
        return e
    }()

    /// Runs `op` with the server, this phone's name and the sign-in's token; the
    /// answer's JSON, or an error with the core's message ('@' key or text).
    static func call(_ op: String, _ fields: [String: Any] = [:], token: String? = nil) async throws -> Data {
        var request = fields
        request["op"] = op
        request["server"] = Nuvira.server
        request["device_name"] = Nuvira.deviceName
        request["token"] = token ?? AccountToken.get(server: Nuvira.server) ?? ""
        let json = String(data: try JSONSerialization.data(withJSONObject: request), encoding: .utf8) ?? "{}"
        return try await Task.detached(priority: .userInitiated) {
            var error: UnsafeMutablePointer<CChar>?
            if let answer = Nuvira.take(nuvira_book_request(json, &error)) { return Data(answer.utf8) }
            throw NuviraError(message: Nuvira.take(error) ?? "@err.unexpected")
        }.value
    }

    static func decode<T: Decodable>(_ type: T.Type, _ data: Data) throws -> T {
        try decoder.decode(type, from: data)
    }

    static func object(_ data: Data) -> [String: Any] {
        (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] ?? [:]
    }

    static func entryJSON(_ entry: BookEntry) throws -> Any {
        try JSONSerialization.jsonObject(with: encoder.encode(entry))
    }
}

private struct Books: Decodable { var books: [AddressBook] }
private struct Session: Decodable { var token: String; var account: BookAccount }

@MainActor
final class BookModel: ObservableObject {
    enum State: Equatable {
        /// Not asked yet, or the server could not be reached.
        case unknown
        /// The server has no address book (not NuviraHub Pro).
        case noPro
        case signedOut
        case signedIn
    }

    @Published private(set) var state = State.unknown
    @Published private(set) var loading = false
    /// The provider's name, when the server offers single sign-on.
    @Published private(set) var sso: String?
    @Published private(set) var account: BookAccount?
    @Published private(set) var books: [AddressBook] = []
    @Published var error: String?
    /// The server asked for the two-factor code.
    @Published var otpNeeded = false
    @Published var ssoPage: SsoPage?
    private var server = Nuvira.server
    private var loadAgain = false
    /// A sign-in in progress (the button shows it).
    @Published private(set) var signingIn = false

    var editableBooks: [AddressBook] {
        account?.role == "readonly" ? [] : books.filter(\.editable)
    }

    /// The text of an error from the core.
    private func message(_ error: Error) -> String {
        let text = (error as? NuviraError)?.message ?? error.localizedDescription
        return L10n.reason(text)
    }

    private func code(_ error: Error) -> String { (error as? NuviraError)?.message ?? "" }

    /// The server changed in the settings: what was shown belongs to the old one.
    private func followServer() {
        guard server != Nuvira.server else { return }
        server = Nuvira.server
        state = .unknown
        account = nil
        books = []
        sso = nil
        error = nil
        otpNeeded = false
    }

    /// Reads what the server offers, the account and its books. `quiet`: the
    /// periodic refresh (no spinner, an error of the network is not shown).
    func load(quiet: Bool = false) async {
        followServer()
        // One at a time; asked meanwhile (a save during the periodic refresh): once
        // more right after, so the list shows the change.
        guard !loading else {
            loadAgain = true
            return
        }
        loading = true
        repeat {
            loadAgain = false
            await read(quiet: quiet)
        } while loadAgain
        loading = false
    }

    private func read(quiet: Bool) async {
        do {
            if state == .unknown || state == .noPro {
                let features = BookAPI.object(try await BookAPI.call("features"))
                sso = features["sso"] as? String
                guard features["address_book"] as? Bool == true else {
                    state = .noPro
                    return
                }
                state = .signedOut
            }
            guard AccountToken.get(server: server) != nil else {
                state = .signedOut
                return
            }
            // The account again: a role changed in the console shows now.
            account = try BookAPI.decode(Session.self, try await BookAPI.call("account")).account
            books = try BookAPI.decode(Books.self, try await BookAPI.call("books")).books
            state = .signedIn
            error = nil
        } catch {
            failed(error, quiet: quiet)
        }
    }

    private func failed(_ error: Error, quiet: Bool = false) {
        switch code(error) {
        // The token is no longer valid (signed out elsewhere, new password,
        // account deleted): back to the sign-in.
        case "@server.denied" where state == .signedIn || AccountToken.get(server: server) != nil:
            AccountToken.set(nil, server: server)
            account = nil
            books = []
            state = .signedOut
            self.error = L10n.t("err.session_expired")
        default:
            if !quiet || state == .unknown { self.error = message(error) }
        }
    }

    func login(username: String, password: String, otp: String) async {
        signingIn = true
        defer { signingIn = false }
        do {
            let data = try await BookAPI.call(
                "login", ["username": username, "password": password, "otp": otp], token: "")
            signedIn(try BookAPI.decode(Session.self, data))
        } catch {
            if code(error) == "@server.otp_required" {
                otpNeeded = true
                self.error = nil
            } else {
                self.error = message(error)
            }
            return
        }
        await load()
    }

    private func signedIn(_ session: Session) {
        AccountToken.set(session.token, server: server)
        account = session.account
        otpNeeded = false
        error = nil
        state = .signedIn
    }

    /// Single sign-on: the provider's page in the app, while the server is asked
    /// every 2 s (10 minutes at most) for the session.
    func ssoLogin() async {
        error = nil
        let verifier: String
        do {
            let begin = BookAPI.object(try await BookAPI.call("sso_begin", token: ""))
            guard let text = begin["url"] as? String, let url = URL(string: text),
                  let secret = begin["verifier"] as? String else { throw NuviraError(message: "@err.unexpected") }
            verifier = secret
            ssoPage = SsoPage(url: url, deviceID: begin["device_id"] as? String)
        } catch {
            self.error = message(error)
            return
        }
        guard let page = ssoPage else { return }
        let deadline = Date().addingTimeInterval(600)
        while ssoPage?.id == page.id {
            try? await Task.sleep(nanoseconds: 2_000_000_000)
            guard ssoPage?.id == page.id else { return }
            do {
                let data = try await BookAPI.call("sso_finish", ["verifier": verifier], token: "")
                ssoPage = nil
                signedIn(try BookAPI.decode(Session.self, data))
                await load()
                return
            } catch let pending where code(pending) == "@server.sso_pending" && Date() < deadline {
                continue
            } catch {
                if ssoPage?.id == page.id {
                    ssoPage = nil
                    self.error = code(error) == "@server.sso_pending" ? L10n.t("server.sso_expired") : message(error)
                }
                return
            }
        }
    }

    func logout() async {
        _ = try? await BookAPI.call("logout")
        AccountToken.set(nil, server: server)
        account = nil
        books = []
        state = .signedOut
    }

    /// Saves an entry (new when its id is 0); nil when it went well, else the error.
    func save(_ entry: BookEntry) async -> String? {
        do {
            _ = try await BookAPI.call("put_entry", ["entry": try BookAPI.entryJSON(entry)])
        } catch {
            return message(error)
        }
        await load(quiet: true)
        return nil
    }

    func delete(_ entry: BookEntry) async -> String? {
        do {
            _ = try await BookAPI.call("delete_entry", ["id": entry.id])
        } catch {
            return message(error)
        }
        await load(quiet: true)
        return nil
    }
}

struct AddressBookView: View {
    @ObservedObject var model: AppModel
    @ObservedObject var book: BookModel
    @Environment(\.scenePhase) private var phase
    @State private var query = ""
    @State private var session: ViewerSession?
    @State private var editing: BookEntry?
    @State private var asking: BookEntry?
    @State private var typed = ""
    @State private var showSettings = false

    var body: some View {
        NavigationStack {
            content
                .navigationTitle(L10n.t("address_book.title"))
                .toolbar {
                    ToolbarItemGroup(placement: .navigationBarTrailing) {
                        if book.state == .signedIn, let first = book.editableBooks.first {
                            Button {
                                let personal = book.editableBooks.first(where: \.personal) ?? first
                                editing = BookEntry(bookId: personal.id)
                            } label: { Image(systemName: "plus") }
                                .accessibilityLabel(L10n.t("address_book.new"))
                        }
                        if book.state == .signedIn, let account = book.account {
                            Menu {
                                Text(L10n.t("settings.signed_in", ["name": account.username]))
                                Button(L10n.t("address_book.reload")) { Task { await book.load() } }
                                Button(L10n.t("settings.logout"), role: .destructive) { Task { await book.logout() } }
                            } label: { Image(systemName: "person.crop.circle") }
                        }
                        Button { showSettings = true } label: { Image(systemName: "gearshape") }
                            .accessibilityIdentifier("settings")
                            .accessibilityLabel(L10n.t("mobile.settings"))
                    }
                }
                .sheet(isPresented: $showSettings, onDismiss: { Task { await book.load() } }) {
                    SettingsView(sharing: model.sharing) { model.serverChanged() }
                }
                .sheet(item: $editing) { entry in
                    EntryEditor(book: book, entry: entry)
                }
                .sheet(item: $book.ssoPage) { page in
                    SsoSheet(page: page) { book.ssoPage = nil }
                }
                .alert(L10n.t("mobile.password"), isPresented: Binding(
                    get: { asking != nil }, set: { if !$0 { asking = nil } })
                ) {
                    SecureField(L10n.t("mobile.password"), text: $typed)
                    Button(L10n.t("mobile.cancel"), role: .cancel) { asking = nil; typed = "" }
                    Button(L10n.t("mobile.connect")) {
                        if let entry = asking { start(entry, password: typed) }
                        asking = nil
                        typed = ""
                    }
                } message: {
                    Text(L10n.t("mobile.book_password", ["name": asking?.title ?? ""]))
                }
        }
        .sessionHost($session)
        .task { await book.load() }
        // Who is online changes: read again every 30 s while the tab is shown.
        .task {
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 30_000_000_000)
                if !Task.isCancelled && session == nil && phase == .active { await book.load(quiet: true) }
            }
        }
        .onChange(of: phase) { phase in
            if phase == .active { Task { await book.load(quiet: true) } }
        }
    }

    @ViewBuilder
    private var content: some View {
        switch book.state {
        case .unknown:
            VStack(spacing: 14) {
                if book.loading {
                    ProgressView()
                } else {
                    if let error = book.error {
                        Text(error).foregroundStyle(.red).multilineTextAlignment(.center)
                    }
                    Button(L10n.t("mobile.retry")) { Task { await book.load() } }
                }
            }
            .padding()
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        case .noPro:
            VStack(spacing: 14) {
                Image(systemName: "person.crop.rectangle.stack").font(.largeTitle).foregroundStyle(.secondary)
                Text(L10n.t("mobile.book_needs_pro")).multilineTextAlignment(.center)
                Button(L10n.t("mobile.retry")) { Task { await book.load() } }
            }
            .padding(30)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        case .signedOut:
            LoginForm(book: book)
        case .signedIn:
            list
        }
    }

    private var list: some View {
        List {
            if let error = book.error {
                Text(error).foregroundStyle(.red).font(.callout)
            }
            ForEach(book.books) { b in
                let entries = b.entries.filter { query.isEmpty || $0.matches(query) }
                if !entries.isEmpty || query.isEmpty {
                    ForEach(groups(entries), id: \.self) { group in
                        Section {
                            if entries.isEmpty {
                                Text(L10n.t(b.editable ? "address_book.empty_book" : "address_book.not_found"))
                                    .foregroundStyle(.secondary)
                            }
                            ForEach(entries.filter { $0.group == group }) { entry in
                                row(entry, in: b)
                            }
                        } header: {
                            Text(group.isEmpty ? b.title : "\(b.title) · \(group)")
                        }
                    }
                }
            }
            if !query.isEmpty && book.books.allSatisfy({ $0.entries.allSatisfy { !$0.matches(query) } }) {
                Text(L10n.t("address_book.not_found")).foregroundStyle(.secondary)
            }
        }
        .listStyle(.insetGrouped)
        // The search field has its own way to close the keyboard.
        .scrollDismissesKeyboard(.immediately)
        .searchable(text: $query, prompt: L10n.t("address_book.search"))
        .refreshable { await book.load() }
    }

    /// The groups of a book's entries, those without one first ("" alone when empty).
    private func groups(_ entries: [BookEntry]) -> [String] {
        let names = Set(entries.map(\.group))
        return names.isEmpty ? [""] : names.sorted { a, b in
            a.isEmpty != b.isEmpty ? a.isEmpty : a.localizedStandardCompare(b) == .orderedAscending
        }
    }

    private func row(_ entry: BookEntry, in b: AddressBook) -> some View {
        let canEdit = book.account?.role != "readonly" && b.editable
        return Button { connect(entry) } label: {
            HStack(spacing: 12) {
                Circle().fill(entry.online ? Color.green : Color(.systemGray4)).frame(width: 10, height: 10)
                    .accessibilityLabel(entry.online ? L10n.t("address_book.online") : "")
                VStack(alignment: .leading, spacing: 2) {
                    Text(entry.title).font(.body.weight(.semibold))
                    // Row 2: the computer's own name and the ID (as on the desktop).
                    Text(entry.subtitle).font(.caption).foregroundStyle(.secondary)
                    if !entry.company.isEmpty || !entry.contact.isEmpty {
                        Text([entry.company, entry.contact].filter { !$0.isEmpty }.joined(separator: " · "))
                            .font(.caption).foregroundStyle(.secondary)
                    }
                    if !entry.online {
                        Text(lastSeen(entry)).font(.caption2).foregroundStyle(.tertiary)
                    }
                }
                Spacer()
                if !entry.password.isEmpty {
                    Image(systemName: "key.fill").font(.caption).foregroundStyle(.secondary)
                        .accessibilityLabel(L10n.t("connect.saved_password"))
                }
            }
        }
        .foregroundStyle(.primary)
        .swipeActions {
            if canEdit {
                Button(L10n.t("address_book.edit")) { editing = entry }.tint(.blue)
            }
        }
        .contextMenu {
            Button { connect(entry) } label: { Label(L10n.t("address_book.connect"), systemImage: "desktopcomputer") }
            if canEdit {
                Button { editing = entry } label: { Label(L10n.t("address_book.edit"), systemImage: "pencil") }
            }
        }
    }

    private func lastSeen(_ entry: BookEntry) -> String {
        guard entry.lastSeen > 0 else { return L10n.t("address_book.never_seen") }
        let formatter = RelativeDateTimeFormatter()
        formatter.locale = Locale(identifier: L10n.language)
        let when = formatter.localizedString(for: Date(timeIntervalSince1970: TimeInterval(entry.lastSeen)),
                                             relativeTo: Date())
        return L10n.t("address_book.last_seen", ["when": when])
    }

    /// With the entry's password, else the one remembered on this phone, else asked.
    private func connect(_ entry: BookEntry) {
        let password = !entry.password.isEmpty ? entry.password
            : Passwords.get(id: entry.deviceId, server: Nuvira.server) ?? ""
        if password.isEmpty {
            typed = ""
            asking = entry
        } else {
            start(entry, password: password)
        }
    }

    private func start(_ entry: BookEntry, password: String) {
        let session = ViewerSession(target: entry.deviceId)
        session.start(password: password)
        self.session = session
    }
}

private struct LoginForm: View {
    @ObservedObject var book: BookModel
    @State private var username = UserDefaults.standard.string(forKey: "bookUsername") ?? ""
    @State private var password = ""
    @State private var otp = ""
    @FocusState private var focus: Field?

    private enum Field { case username, password, otp }

    var body: some View {
        Form {
            Section {
                TextField(L10n.t("address_book.username"), text: $username)
                    .textContentType(.username)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .focused($focus, equals: .username)
                    .onSubmit { focus = .password }
                SecureField(L10n.t("address_book.password"), text: $password)
                    .textContentType(.password)
                    .focused($focus, equals: .password)
                    .onSubmit(login)
                if book.otpNeeded {
                    TextField(L10n.t("address_book.otp"), text: $otp)
                        .textContentType(.oneTimeCode)
                        .keyboardType(.asciiCapable)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .focused($focus, equals: .otp)
                        .onSubmit(login)
                }
                Button(action: login) {
                    HStack {
                        Text(L10n.t("address_book.login")).font(.headline)
                        if book.signingIn { ProgressView().padding(.leading, 6) }
                    }
                    .frame(maxWidth: .infinity)
                }
                .disabled(username.trimmingCharacters(in: .whitespaces).isEmpty || password.isEmpty || book.signingIn)
            } header: {
                Text(Nuvira.server.isEmpty ? "connect.nuvirahub.dev" : Nuvira.server)
            } footer: {
                VStack(alignment: .leading, spacing: 6) {
                    if let error = book.error {
                        Text(error).foregroundStyle(.red)
                    } else if book.otpNeeded {
                        Text(L10n.t("server.otp_required"))
                    }
                    Text(L10n.t("address_book.login_hint"))
                }
            }
            if let sso = book.sso {
                Section {
                    Button {
                        Task { await book.ssoLogin() }
                    } label: {
                        Label(L10n.t("address_book.sso", ["name": sso]), systemImage: "globe")
                            .frame(maxWidth: .infinity)
                    }
                    .disabled(book.ssoPage != nil)
                }
            }
        }
        .keyboardDismissable()
        .onChange(of: book.otpNeeded) { needed in if needed { focus = .otp } }
    }

    private func login() {
        let user = username.trimmingCharacters(in: .whitespaces)
        guard !user.isEmpty, !password.isEmpty else { return }
        UserDefaults.standard.set(user, forKey: "bookUsername")
        focus = nil
        Task {
            await book.login(username: user, password: password, otp: otp)
            if book.state == .signedIn {
                password = ""
                otp = ""
            }
        }
    }
}

/// The provider's page inside the app (the app stays in front: the waiting goes on),
/// with the ID the server's confirmation page names, to compare. In a navigation
/// bar: the line alone went under the clock and the notch (build 28).
private struct SsoSheet: View {
    let page: SsoPage
    var cancel: () -> Void

    var body: some View {
        NavigationStack {
            VStack(spacing: 0) {
                Text(page.deviceID.map { L10n.t("address_book.sso_waiting_id", ["id": $0]) }
                     ?? L10n.t("address_book.sso_waiting"))
                    .font(.footnote).multilineTextAlignment(.center)
                    .padding(10)
                    .frame(maxWidth: .infinity)
                    .background(Color(.secondarySystemBackground))
                SafariPage(url: page.url)
            }
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(L10n.t("mobile.cancel"), action: cancel)
                }
            }
        }
    }
}

private struct SafariPage: UIViewControllerRepresentable {
    let url: URL

    func makeUIViewController(context: Context) -> SFSafariViewController {
        SFSafariViewController(url: url)
    }

    func updateUIViewController(_ controller: SFSafariViewController, context: Context) {}
}

/// Adds or changes an entry (the books the account may change), or deletes it.
private struct EntryEditor: View {
    @ObservedObject var book: BookModel
    @State var entry: BookEntry
    @State private var tags = ""
    @State private var error: String?
    @State private var saving = false
    @State private var confirmDelete = false
    @Environment(\.dismiss) private var dismiss

    init(book: BookModel, entry: BookEntry) {
        self.book = book
        _entry = State(initialValue: entry)
        _tags = State(initialValue: entry.tags.joined(separator: ", "))
    }

    private var isNew: Bool { entry.id == 0 }

    /// A field with its name on the left: the name stays when the field is filled
    /// (placeholders alone hid it, build 28).
    private func field(_ key: String, _ text: Binding<String>, prompt: String = "") -> some View {
        LabeledContent(L10n.t(key)) {
            TextField(L10n.t(key), text: text, prompt: Text(prompt))
                .multilineTextAlignment(.trailing)
        }
    }

    var body: some View {
        NavigationStack {
            ScrollViewReader { scroll in
                Form {
                    if isNew && book.editableBooks.count > 1 {
                        Picker(L10n.t("entry.book"), selection: $entry.bookId) {
                            ForEach(book.editableBooks) { b in Text(b.title).tag(b.id) }
                        }
                    }
                    Section {
                        field("entry.id", $entry.deviceId)
                            .keyboardType(.numbersAndPunctuation)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                            .font(.system(.body, design: .monospaced))
                            .id("top")
                        field("entry.name", $entry.name)
                        LabeledContent(L10n.t("entry.password")) {
                            SecureField(L10n.t("entry.password"), text: $entry.password, prompt: Text(""))
                                .textContentType(.password)
                                .multilineTextAlignment(.trailing)
                        }
                    } footer: {
                        // Here, next to the ID (the usual cause), not at the bottom of
                        // the page out of sight (build 28).
                        if let error {
                            Text(error).foregroundStyle(.red).font(.callout)
                        }
                    }
                    Section {
                        field("entry.company", $entry.company)
                        field("entry.contact", $entry.contact)
                        field("entry.phone", $entry.phone).keyboardType(.phonePad)
                        field("entry.email", $entry.email)
                            .keyboardType(.emailAddress).textInputAutocapitalization(.never).autocorrectionDisabled()
                        field("entry.group", $entry.group)
                        field("entry.tags", $tags, prompt: L10n.t("entry.tags_placeholder"))
                            .textInputAutocapitalization(.never)
                    }
                    Section(L10n.t("entry.notes")) {
                        TextEditor(text: $entry.notes).frame(minHeight: 80)
                    }
                    if !isNew {
                        Section {
                            Button(L10n.t("entry.delete"), role: .destructive) { confirmDelete = true }
                                .frame(maxWidth: .infinity)
                        }
                    }
                }
                .onChange(of: error) { error in
                    if error != nil { withAnimation { scroll.scrollTo("top", anchor: .top) } }
                }
            }
            .disabled(saving)
            .keyboardDismissable()
            .navigationTitle(L10n.t(isNew ? "entry.new" : "entry.edit"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(L10n.t("entry.cancel")) { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(L10n.t("entry.save"), action: save)
                        .disabled(entry.deviceId.filter { !$0.isWhitespace }.isEmpty || saving)
                }
            }
            .confirmationDialog(L10n.t("entry.confirm_delete"), isPresented: $confirmDelete, titleVisibility: .visible) {
                Button(L10n.t("entry.delete"), role: .destructive, action: delete)
                Button(L10n.t("entry.cancel"), role: .cancel) {}
            } message: {
                Text(L10n.t("mobile.delete_entry", ["name": entry.title]))
            }
        }
    }

    private func save() {
        var e = entry
        e.tags = tags.split(separator: ",").map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
        saving = true
        Task {
            error = await book.save(e)
            saving = false
            if error == nil { dismiss() }
        }
    }

    private func delete() {
        saving = true
        Task {
            error = await book.delete(entry)
            saving = false
            if error == nil { dismiss() }
        }
    }
}
