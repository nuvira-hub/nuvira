//! Address books: the one on this computer ([`crate::local_book`]) and, when the
//! server has the address book module (NuviraHub Pro, feature "pro.address_book"),
//! the server's: sign-in with the account, device entries, management of accounts
//! and shared address books (administrators). See docs/17-address-book.md.
//!
//! The connection with the server opens at first use and reopens by itself if it
//! drops; it also tells which devices of the local book are online. The sign-in is
//! remembered with the token saved in `app.json`, never the password.

use nuvira_i18n::{t, tf};
use nuvira_proto::v1::{self as pb, api_request::Call, api_response::Result as ApiResult};
use nuvira_transport::api::ApiClient;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};
use tracing::{info, warn};

use crate::{NuviraApp, book_csv, load_settings, local_book, save_settings};

/// Feature of servers with the address book module (accounts, shared books).
pub const PRO_ADDRESS_BOOK: &str = "pro.address_book";

#[derive(Debug, Clone, Serialize)]
pub struct AccountUi {
    pub id: i64,
    pub username: String,
    pub admin: bool,
    /// "admin", "technician" or "readonly".
    pub role: String,
    /// Two-factor authentication on (NuviraHub Pro).
    pub two_factor: bool,
    /// What the account's sessions may not do (NuviraHub Pro, "pro.limits").
    pub limits: PolicyUi,
}

impl From<pb::Account> for AccountUi {
    fn from(a: pb::Account) -> Self {
        // Servers before roles only say admin.
        let role = if !a.role.is_empty() {
            a.role
        } else if a.admin {
            "admin".into()
        } else {
            "technician".into()
        };
        let limits = a.limits.unwrap_or_default().into();
        Self { id: a.id, username: a.username, admin: a.admin, role, two_factor: a.two_factor, limits }
    }
}

/// Member of a shared book with its level ("view", "edit", "manage") and what its
/// sessions with the book's computers may not do (absent: unchanged when saving).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemberUi {
    pub account_id: i64,
    pub level: String,
    #[serde(default)]
    pub limits: Option<PolicyUi>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BookUi {
    pub id: i64,
    pub name: String,
    pub personal: bool,
    /// The book kept on this computer.
    pub local: bool,
    /// What the account may do: "view", "edit", "manage", "owner", "admin"
    /// ("" from servers before roles: as "edit").
    pub access: String,
    pub member_ids: Vec<i64>,
    pub members: Vec<MemberUi>,
    pub entries: Vec<EntryUi>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EntryUi {
    #[serde(default)]
    pub id: i64,
    pub book_id: i64,
    pub device_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub company: String,
    #[serde(default)]
    pub contact: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub phone: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub password: String,
    /// From the server, read only: connected now, or last seen (seconds since 1970).
    /// Folder inside the book and free labels.
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub last_seen: i64,
    /// Read only: the name the computer registered with (from a server with the
    /// address book, Entry.computer_name) or had at the last connection (local
    /// book); "" not known.
    #[serde(default)]
    pub computer_name: String,
}

impl From<pb::Entry> for EntryUi {
    fn from(e: pb::Entry) -> Self {
        Self {
            id: e.id,
            book_id: e.book_id,
            device_id: e.device_id,
            name: e.name,
            company: e.company,
            contact: e.contact,
            email: e.email,
            phone: e.phone,
            notes: e.notes,
            password: e.password,
            group: e.group,
            tags: e.tags,
            online: e.online,
            last_seen: e.last_seen,
            computer_name: e.computer_name,
        }
    }
}

impl From<EntryUi> for pb::Entry {
    fn from(e: EntryUi) -> Self {
        Self {
            id: e.id,
            book_id: e.book_id,
            device_id: e.device_id,
            name: e.name,
            company: e.company,
            contact: e.contact,
            email: e.email,
            phone: e.phone,
            notes: e.notes,
            password: e.password,
            group: e.group,
            tags: e.tags,
            ..Default::default()
        }
    }
}

/// Open (if any) and already authenticated connection.
#[derive(Default)]
pub struct Link {
    client: tokio::sync::Mutex<Option<ApiClient>>,
}

impl Link {
    /// Access without waiting (from synchronous commands): fails if it is in use.
    pub fn client_slot(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<ApiClient>>, tokio::sync::TryLockError> {
        self.client.try_lock()
    }
}

/// Authenticated client: reopened if the connection dropped, with the saved token.
async fn client(app: &AppHandle) -> Result<ApiClient, String> {
    let state = app.state::<NuviraApp>();
    let mut guard = state.address_book.client.lock().await;
    if let Some(client) = guard.as_ref().filter(|c| !c.is_closed()) {
        return Ok(client.clone());
    }
    let client = open(app).await?;
    let features = client.features().to_vec();
    let pro = features.iter().any(|f| f == PRO_ADDRESS_BOOK);
    state.update(app, |ui| ui.features = features);
    if pro && let Some(token) = load_settings().token {
        match client.call(Call::LoginToken(pb::LoginToken { token })).await {
            Ok(Some(ApiResult::Session(session))) => set_account(app, session.account),
            Ok(_) => return Err(t("err.unexpected")),
            Err(e) => {
                // Expired or revoked token: back to the sign-in panel.
                warn!("remembered sign-in not valid: {e:#}");
                forget(app);
                return Err(t("err.session_expired"));
            }
        }
    }
    *guard = Some(client.clone());
    Ok(client)
}

/// New connection with the server set in the app.
async fn open(app: &AppHandle) -> Result<ApiClient, String> {
    let server_name = app.state::<NuviraApp>().ui.lock().expect("state").server.clone();
    if server_name.is_empty() {
        return Err(t("err.set_server_first"));
    }
    let server = nuvira_transport::resolve_addr(&server_name, nuvira_transport::signal::DEFAULT_PORT)
        .map_err(|e| format!("{e:#}"))?;
    let identity_path = nuvira_transport::identity::data_dir().join("app.key");
    let identity =
        nuvira_transport::identity::Identity::load_or_create(&identity_path).map_err(|e| format!("{e:#}"))?;
    let ws_url = nuvira_transport::ws::default_url(&server_name, server);
    let name = nuvira_transport::device_name();
    ApiClient::connect(&server_name, server, &ws_url, Default::default(), &identity, &name)
        .await
        .map_err(|e| tf("err.server_connect", &[("e", &nuvira_i18n::message(&format!("{e:#}")))]))
}

/// Request with a new connection if the open one dropped in the meantime.
async fn call(app: &AppHandle, call: Call) -> Result<Option<ApiResult>, String> {
    let first = client(app).await?;
    let result = match first.call(call.clone()).await {
        Err(_) if first.is_closed() => client(app).await?.call(call).await,
        result => result,
    };
    result.map_err(|e| {
        let text = format!("{e:#}");
        // A server older than the app does not know the request.
        if text.ends_with("unknown request") { t("err.server_too_old") } else { text }
    })
}

fn set_account(app: &AppHandle, account: Option<pb::Account>) {
    let state = app.state::<NuviraApp>();
    state.update(app, |ui| ui.account = account.map(Into::into));
}

/// Forgets the sign-in (token, account, address books shown).
fn forget(app: &AppHandle) {
    let mut settings = load_settings();
    settings.token = None;
    let _ = save_settings(&settings);
    let state = app.state::<NuviraApp>();
    state.update(app, |ui| {
        ui.account = None;
        ui.books.clear();
    });
}

/// At start-up and when the server changes: loads the address books.
pub fn restore(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = refresh(&app).await {
            warn!("address book not loaded: {e}");
            app.state::<NuviraApp>().update(&app, |ui| ui.address_book_error = Some(e));
        }
    });
}

/// The service's agent moved the app to another server: the link opened with the old
/// one (at start, from the settings) is dropped, then the books are loaded from the new.
pub fn reopen(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        *app.state::<NuviraApp>().address_book.client.lock().await = None;
        if let Err(e) = refresh(&app).await {
            warn!("address book not loaded: {e}");
            app.state::<NuviraApp>().update(&app, |ui| ui.address_book_error = Some(e));
        }
    });
}

/// The books are read again every 30 s: who is online changes.
pub fn start_presence(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            if let Err(e) = refresh(&app).await {
                tracing::debug!("address book not refreshed: {e}");
            }
        }
    });
}

/// Reads the books again: the local one always, the server's when signed in.
pub async fn refresh(app: &AppHandle) -> Result<(), String> {
    let state = app.state::<NuviraApp>();
    let mut local = local_book::book();
    let server_set = !state.ui.lock().expect("state").server.is_empty();
    let mut books = Vec::new();
    let mut error = None;
    if server_set {
        // Opens the connection (and the remembered sign-in) if needed.
        match client(app).await {
            Ok(_) => {
                if state.ui.lock().expect("state").account.is_some() && !reread_account(app).await {
                    error = Some(t("err.session_expired"));
                }
                if state.ui.lock().expect("state").account.is_some() {
                    match call(app, Call::GetBooks(pb::GetBooks {})).await {
                        Ok(Some(ApiResult::Books(list))) => {
                            books = list.books.into_iter().map(book_ui).collect()
                        }
                        Ok(_) => error = Some(t("err.unexpected")),
                        Err(e) => error = Some(e),
                    }
                }
                if let Err(e) = presence(app, &mut local).await {
                    tracing::debug!("presence of the local book not read: {e}");
                }
            }
            // Without a sign-in the local book needs no server: no error shown.
            Err(e) if state.ui.lock().expect("state").account.is_none() => {
                tracing::debug!("server not reachable for the address book: {e}");
            }
            Err(e) => error = Some(e),
        }
    }
    books.push(local);
    state.update(app, |ui| {
        ui.books = books;
        ui.address_book_error = error.clone();
    });
    error.map_or(Ok(()), Err)
}

/// The signed-in account as the server has it now: a role changed in the
/// console (an administrator made technician) shows within one refresh, not at
/// the next start of the app. The server answers LoginToken from its database
/// without logging it. A token the server no longer accepts (signed out
/// elsewhere, new password, account deleted) is forgotten: back to the sign-in,
/// and false is returned.
async fn reread_account(app: &AppHandle) -> bool {
    let Some(token) = load_settings().token else { return true };
    match call(app, Call::LoginToken(pb::LoginToken { token })).await {
        Ok(Some(ApiResult::Session(session))) => set_account(app, session.account),
        Ok(_) => {}
        Err(e) if e.contains("@server.denied") => {
            warn!("remembered sign-in no longer valid: {e}");
            forget(app);
            return false;
        }
        // Network or server trouble: the account shown stays as it was.
        Err(e) => tracing::debug!("account not read again: {e}"),
    }
    true
}

fn book_ui(b: pb::Book) -> BookUi {
    BookUi {
        id: b.id,
        name: b.name,
        personal: b.personal,
        local: false,
        access: b.access,
        member_ids: b.member_ids,
        members: b
            .members
            .into_iter()
            .map(|m| MemberUi { account_id: m.account_id, level: m.level, limits: m.limits.map(Into::into) })
            .collect(),
        entries: b.entries.into_iter().map(Into::into).collect(),
    }
}

/// Online state of the local entries, from the server (no sign-in needed).
async fn presence(app: &AppHandle, book: &mut BookUi) -> Result<(), String> {
    if book.entries.is_empty() {
        return Ok(());
    }
    let device_ids = book.entries.iter().map(|e| e.device_id.clone()).collect();
    let Some(ApiResult::Presence(list)) =
        call(app, Call::GetPresence(pb::GetPresence { device_ids })).await?
    else {
        return Err(t("err.unexpected"));
    };
    for p in list.devices {
        for e in book.entries.iter_mut().filter(|e| e.device_id == p.device_id) {
            e.online = p.online;
            e.last_seen = p.last_seen;
        }
    }
    Ok(())
}

/// Whether any address book shown (the local one included) has this ID.
fn in_a_book(books: &[BookUi], device_id: &str) -> bool {
    books.iter().flat_map(|b| &b.entries).any(|e| e.device_id == device_id)
}

/// The address book name of a device ("" in no book): the first entry with a name
/// for that ID (or alias), in the order the books are shown.
pub fn book_name_of(books: &[BookUi], device_id: &str) -> String {
    books
        .iter()
        .flat_map(|b| &b.entries)
        .find(|e| e.device_id == device_id && !e.name.trim().is_empty())
        .map(|e| e.name.trim().to_string())
        .unwrap_or_default()
}

/// After a connection: the local book's entry of that ID keeps the computer's
/// name (shown under the entry's name). The server's books get it from the server.
pub fn remember_computer(app: &AppHandle, device_id: &str, name: &str) {
    match local_book::remember_computer(device_id, name) {
        Ok(true) => {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                let _ = refresh(&app).await;
            });
        }
        Ok(false) => {}
        Err(e) => warn!("computer name in the local address book: {e}"),
    }
}

/// At the first successful connection to an ID that is in no address book, adds it
/// to the personal one on the server when signed in, otherwise to the local one.
pub fn auto_add(app: &AppHandle, device_id: String, name: String, password: String) {
    let app = app.clone();
    // Already in a book, the one on this computer too: no second entry. Signed in, the
    // server's check sees only its own books, and an ID kept in the local book got a
    // personal entry named after the computer, which then hid the local entry's name
    // in the session note (seen on a Mac 2026-12-22).
    if in_a_book(&app.state::<NuviraApp>().ui.lock().expect("state").books, &device_id) {
        return;
    }
    if app.state::<NuviraApp>().ui.lock().expect("state").account.is_none() {
        match local_book::auto_add(&device_id, &name, &password) {
            Ok(true) => {
                info!("device {device_id} added to the local address book");
                tauri::async_runtime::spawn(async move {
                    let _ = refresh(&app).await;
                });
            }
            Ok(false) => {}
            Err(e) => warn!("automatic add to the local address book failed: {e}"),
        }
        return;
    }
    tauri::async_runtime::spawn(async move {
        let entry = pb::Entry { device_id, name, password, ..Default::default() };
        match call(&app, Call::AutoAdd(entry)).await {
            Ok(Some(ApiResult::Entry(e))) => {
                info!("device {} added to the personal address book", e.device_id);
                let _ = refresh(&app).await;
            }
            Ok(_) => {}
            Err(e) => warn!("automatic add to the address book failed: {e}"),
        }
    });
}

// --- interface commands ---

#[tauri::command]
pub async fn address_book_login(
    app: AppHandle,
    username: String,
    password: String,
    otp: Option<String>,
) -> Result<(), String> {
    let client = open(&app).await?;
    if !client.features().iter().any(|f| f == PRO_ADDRESS_BOOK) {
        return Err(t("server.pro_required"));
    }
    let Some(ApiResult::Session(session)) = client
        .call(Call::Login(pb::Login { username, password, otp: otp.unwrap_or_default() }))
        .await
        .map_err(|e| format!("{e:#}"))?
    else {
        return Err(t("err.unexpected"));
    };
    let mut settings = load_settings();
    settings.token = Some(session.token.clone());
    save_settings(&settings).map_err(|e| e.to_string())?;
    set_account(&app, session.account);
    *app.state::<NuviraApp>().address_book.client.lock().await = Some(client);
    refresh(&app).await
}

/// Feature of servers with single sign-on: "pro.sso=<provider name>".
pub fn sso_name(features: &[String]) -> Option<&str> {
    features.iter().find_map(|f| f.strip_prefix("pro.sso="))
}

/// Feature of servers whose browser page of an app's single sign-on names the ID
/// of the device that began it and asks to confirm it (NuviraHub Pro, PRO-1).
pub const PRO_SSO_CONFIRM: &str = "pro.sso_confirm";

fn sso_confirms(features: &[String]) -> bool {
    features.iter().any(|f| f == PRO_SSO_CONFIRM)
}

/// Single sign-on: opens the provider's page in the browser through the server,
/// then waits (at most 10 minutes) for the server to hand over the session to
/// whoever has the secret of this sign-in.
#[tauri::command]
pub async fn address_book_sso_login(app: AppHandle) -> Result<(), String> {
    use ring::rand::SecureRandom;

    let client = open(&app).await?;
    if sso_name(client.features()).is_none() {
        return Err(t("server.pro_required"));
    }
    // Numbered before the server is asked: a newer click's request replaces this
    // sign-in on the server, and from then on this one must know it is not the latest.
    let run = SSO_WAITING.begin();
    let mut secret = [0u8; 32];
    ring::rand::SystemRandom::new().fill(&mut secret).map_err(|_| t("err.unexpected"))?;
    let verifier = base64url(&secret);
    let challenge = base64url(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()).as_ref());
    let Some(ApiResult::SsoUrl(page)) =
        client.call(Call::SsoBegin(pb::SsoBegin { challenge })).await.map_err(|e| format!("{e:#}"))?
    else {
        return Err(t("err.unexpected"));
    };
    // The browser's confirmation page names the ID of this connection's identity
    // (`app.key`), not the ID shown as "your ID" (the service's or the app agent's
    // `device.key`): shown in the app while it waits, so that the person can check
    // the page against it (F-SSO-APP-ID, PRO-1). Only with servers that have that
    // page (0.28.0 sends the browser straight to the provider: nothing to compare).
    let id = sso_confirms(client.features()).then(|| client.device_id().to_string());
    app.state::<NuviraApp>().update(&app, |ui| ui.sso_device_id = id);
    let session = sso_wait(&app, &client, &page.url, &verifier).await;
    let latest = SSO_WAITING.end(run);
    if latest {
        app.state::<NuviraApp>().update(&app, |ui| ui.sso_device_id = None);
    }
    let Some(session) = sso_outcome(latest, session)? else { return Ok(()) };
    let mut settings = load_settings();
    settings.token = Some(session.token.clone());
    save_settings(&settings).map_err(|e| e.to_string())?;
    info!("address book sign-in through the browser");
    set_account(&app, session.account);
    *app.state::<NuviraApp>().address_book.client.lock().await = Some(client);
    refresh(&app).await
}

/// Sign-ins through the browser begun by this app: the ID shown while waiting is
/// the latest one's, so an earlier one that ends (replaced on the server by the
/// new one) does not hide it.
static SSO_WAITING: SsoRuns = SsoRuns::new();

struct SsoRuns(std::sync::atomic::AtomicU64);

impl SsoRuns {
    const fn new() -> Self {
        Self(std::sync::atomic::AtomicU64::new(0))
    }

    /// A new sign-in waits: its number.
    fn begin(&self) -> u64 {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
    }

    /// Sign-in `run` ended: true if it was the latest (its ID is to be hidden).
    fn end(&self, run: u64) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst) == run
    }
}

/// What a sign-in through the browser that ended gives: its session, its error,
/// or nothing when it failed after a newer click of the button began another one
/// (the server dropped this one for it: "the sign-in expired" is not to be shown
/// while the newer one waits). The provider may never send the browser back
/// ("Not you?" at Authentik's consent, Cancel at Dex, a closed tab): a new click
/// is the way out before the 10 minutes.
fn sso_outcome(latest: bool, result: Result<pb::Session, String>) -> Result<Option<pb::Session>, String> {
    match result {
        Ok(session) => Ok(Some(session)),
        Err(_) if !latest => Ok(None),
        Err(e) => Err(e),
    }
}

/// Opens the provider's page in the browser and waits (at most 10 minutes) for
/// the session the server hands over to whoever has `verifier`.
async fn sso_wait(
    app: &AppHandle,
    client: &ApiClient,
    url: &str,
    verifier: &str,
) -> Result<pb::Session, String> {
    let server = app.state::<NuviraApp>().ui.lock().expect("state").server.clone();
    crate::web_links::open_sign_in(app, url, &server)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        match client.call(Call::SsoFinish(pb::SsoFinish { verifier: verifier.to_string() })).await {
            Ok(Some(ApiResult::Session(session))) => return Ok(session),
            Ok(_) => return Err(t("err.unexpected")),
            Err(e) => {
                let text = format!("{e:#}");
                if text != "@server.sso_pending" || std::time::Instant::now() > deadline {
                    return Err(if text == "@server.sso_pending" {
                        "@server.sso_expired".into()
                    } else {
                        text
                    });
                }
            }
        }
    }
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len() * 4 / 3 + 2);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

#[tauri::command]
pub async fn address_book_logout(app: AppHandle) {
    let _ = call(&app, Call::Logout(pb::Logout {})).await;
    *app.state::<NuviraApp>().address_book.client.lock().await = None;
    forget(&app);
    let _ = refresh(&app).await;
}

#[tauri::command]
pub async fn address_book_refresh(app: AppHandle) -> Result<(), String> {
    refresh(&app).await
}

#[tauri::command]
pub async fn address_book_save_entry(app: AppHandle, entry: EntryUi) -> Result<(), String> {
    if entry.book_id == local_book::BOOK_ID {
        local_book::put(entry)?;
    } else {
        call(&app, Call::PutEntry(entry.into())).await?;
    }
    refresh(&app).await
}

/// What an import did: entries added and changed, rows skipped ("line 4: reason").
#[derive(Debug, Clone, Serialize)]
pub struct ImportUi {
    pub added: usize,
    pub updated: usize,
    pub skipped: Vec<String>,
}

fn book_entries(app: &AppHandle, book_id: i64) -> Result<Vec<EntryUi>, String> {
    let state = app.state::<NuviraApp>();
    let ui = state.ui.lock().expect("state");
    ui.books.iter().find(|b| b.id == book_id).map(|b| b.entries.clone()).ok_or_else(|| t("err.unexpected"))
}

/// Imports a CSV file into a book (docs/17-address-book.md, "CSV"): a device
/// already in the book is updated, the others added. An empty cell keeps what the
/// entry had (the password too). `None` when no file was picked.
#[tauri::command]
pub async fn address_book_import(app: AppHandle, book_id: i64) -> Result<Option<ImportUi>, String> {
    let picked = tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new().set_title(t("book_csv.import_title")).add_filter("CSV", &["csv", "txt"]).pick_file()
    })
    .await
    .map_err(|e| e.to_string())?;
    let Some(path) = picked else { return Ok(None) };
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    // UTF-8, or the ANSI code page of an older Excel (Latin-1 for its accents).
    let text = String::from_utf8(bytes).unwrap_or_else(|e| e.into_bytes().iter().map(|&b| b as char).collect());
    let (entries, skipped) = book_csv::parse(&text).map_err(t)?;
    let existing = book_entries(&app, book_id)?;
    let mut result = ImportUi {
        added: 0,
        updated: 0,
        skipped: skipped
            .iter()
            .map(|s| tf("book_csv.line", &[("line", &s.line.to_string()), ("reason", &t(s.reason))]))
            .collect(),
    };
    for (line, mut e) in entries {
        e.book_id = book_id;
        let old = existing.iter().find(|x| x.device_id == e.device_id);
        if let Some(old) = old {
            e.id = old.id;
            for (new, old) in [
                (&mut e.name, &old.name),
                (&mut e.company, &old.company),
                (&mut e.contact, &old.contact),
                (&mut e.email, &old.email),
                (&mut e.phone, &old.phone),
                (&mut e.notes, &old.notes),
                (&mut e.group, &old.group),
                (&mut e.password, &old.password),
            ] {
                if new.is_empty() {
                    new.clone_from(old);
                }
            }
            if e.tags.is_empty() {
                e.tags.clone_from(&old.tags);
            }
        }
        let saved = if book_id == local_book::BOOK_ID {
            local_book::put(e)
        } else {
            call(&app, Call::PutEntry(e.into())).await.map(|_| ())
        };
        match saved {
            Ok(()) if old.is_some() => result.updated += 1,
            Ok(()) => result.added += 1,
            // The server's reasons are message keys ("@err.alias_unknown"): in the person's
            // language, as the page translates only a whole message, not one inside a line.
            Err(reason) => result.skipped.push(tf(
                "book_csv.line",
                &[("line", &line.to_string()), ("reason", &nuvira_i18n::message(&reason))],
            )),
        }
    }
    info!(added = result.added, updated = result.updated, skipped = result.skipped.len(), "address book imported");
    refresh(&app).await?;
    Ok(Some(result))
}

/// Saves a book as a CSV file, without the device passwords. The number of
/// entries written, `None` when no file was chosen.
#[tauri::command]
pub async fn address_book_export(app: AppHandle, book_id: i64) -> Result<Option<usize>, String> {
    let entries = book_entries(&app, book_id)?;
    let picked = tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new()
            .set_title(t("book_csv.export_title"))
            .set_file_name("nuvirahub-address-book.csv")
            .add_filter("CSV", &["csv"])
            .save_file()
    })
    .await
    .map_err(|e| e.to_string())?;
    let Some(path) = picked else { return Ok(None) };
    std::fs::write(&path, book_csv::export(&entries)).map_err(|e| e.to_string())?;
    info!(entries = entries.len(), "address book exported to {}", path.display());
    Ok(Some(entries.len()))
}

#[tauri::command]
pub async fn address_book_delete_entry(app: AppHandle, id: i64) -> Result<(), String> {
    // Local entries have negative IDs.
    if id < 0 {
        local_book::delete(id)?;
    } else {
        call(&app, Call::DeleteEntry(pb::DeleteEntry { id })).await?;
    }
    refresh(&app).await
}

#[tauri::command]
pub async fn address_book_change_password(app: AppHandle, old: String, new: String) -> Result<(), String> {
    call(&app, Call::ChangePassword(pb::ChangePassword { old_password: old, new_password: new.clone() }))
        .await?;
    // The server closes the remembered sign-ins: signing in again with the new password.
    let username =
        app.state::<NuviraApp>().ui.lock().expect("state").account.as_ref().map(|a| a.username.clone());
    *app.state::<NuviraApp>().address_book.client.lock().await = None;
    match username {
        // The code of the authenticator app is not at hand here: with two-factor
        // authentication the app goes back to the sign-in panel.
        Some(username) => address_book_login(app, username, new, None).await,
        None => Ok(()),
    }
}

#[tauri::command]
pub async fn address_book_accounts(app: AppHandle) -> Result<Vec<AccountUi>, String> {
    match call(&app, Call::ListAccounts(pb::ListAccounts {})).await? {
        Some(ApiResult::Accounts(list)) => Ok(list.accounts.into_iter().map(Into::into).collect()),
        _ => Err(t("err.unexpected")),
    }
}

#[tauri::command]
pub async fn address_book_save_account(
    app: AppHandle,
    id: i64,
    username: String,
    password: String,
    role: String,
    limits: Option<PolicyUi>,
) -> Result<(), String> {
    let admin = role == "admin";
    let limits = limits.map(Into::into);
    call(&app, Call::PutAccount(pb::PutAccount { id, username, password, admin, role, limits })).await?;
    Ok(())
}

#[tauri::command]
pub async fn address_book_delete_account(app: AppHandle, id: i64) -> Result<(), String> {
    call(&app, Call::DeleteAccount(pb::DeleteAccount { id })).await?;
    refresh(&app).await
}

#[tauri::command]
pub async fn address_book_save_book(
    app: AppHandle,
    id: i64,
    name: String,
    members: Vec<MemberUi>,
) -> Result<(), String> {
    let member_ids = members.iter().map(|m| m.account_id).collect();
    let members = members
        .into_iter()
        .map(|m| pb::BookMember { account_id: m.account_id, level: m.level, limits: m.limits.map(Into::into) })
        .collect();
    call(&app, Call::PutBook(pb::PutBook { id, name, member_ids, members })).await?;
    refresh(&app).await
}

/// Rules of the server for all its devices, and limits of single sessions (of an
/// account, of a member of a book, without an account): same fields.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PolicyUi {
    pub confirm_always: bool,
    pub no_files: bool,
    pub no_clipboard: bool,
    pub no_privacy: bool,
    pub no_terminal: bool,
    pub no_tunnel: bool,
    pub no_print: bool,
    pub record_always: bool,
    pub no_input: bool,
    pub no_restart: bool,
    pub no_record: bool,
    pub no_resolution: bool,
    pub no_audio: bool,
    #[serde(default)]
    pub lock_on_end: bool,
    #[serde(default)]
    pub idle_minutes: u32,
    #[serde(default)]
    pub no_microphone: bool,
    #[serde(default)]
    pub no_lan_discovery: bool,
    #[serde(default)]
    pub no_lan_direct: bool,
    /// No system tools (processes, services, logs).
    #[serde(default)]
    pub no_system_tools: bool,
    /// No remote camera.
    #[serde(default)]
    pub no_camera: bool,
    /// No saved credentials typed in sessions (S6).
    #[serde(default)]
    pub no_credentials: bool,
    /// No "continue as administrator".
    #[serde(default)]
    pub no_elevate: bool,
    /// No tray icon of the app (a rule of the computer; shown during a session).
    #[serde(default)]
    pub no_tray: bool,
    /// Error reports of the computers: "user", "on", "off".
    #[serde(default)]
    pub error_reports: nuvira_reports::Rule,
    /// The same for the copy to the NuviraHub developers.
    #[serde(default)]
    pub error_reports_project: nuvira_reports::Rule,
}

impl From<pb::Policy> for PolicyUi {
    fn from(p: pb::Policy) -> Self {
        Self {
            confirm_always: p.confirm_always,
            no_files: p.no_files,
            no_clipboard: p.no_clipboard,
            no_privacy: p.no_privacy,
            no_terminal: p.no_terminal,
            no_tunnel: p.no_tunnel,
            no_print: p.no_print,
            record_always: p.record_always,
            no_input: p.no_input,
            no_restart: p.no_restart,
            no_record: p.no_record,
            no_resolution: p.no_resolution,
            no_audio: p.no_audio,
            lock_on_end: p.lock_on_end,
            idle_minutes: p.idle_minutes,
            no_microphone: p.no_microphone,
            no_lan_discovery: p.no_lan_discovery,
            no_lan_direct: p.no_lan_direct,
            no_system_tools: p.no_system_tools,
            no_camera: p.no_camera,
            no_credentials: p.no_credentials,
            no_elevate: p.no_elevate,
            no_tray: p.no_tray,
            error_reports: nuvira_reports::Rule::from_proto(p.error_reports),
            error_reports_project: nuvira_reports::Rule::from_proto(p.error_reports_project),
        }
    }
}

impl From<PolicyUi> for pb::Policy {
    fn from(p: PolicyUi) -> Self {
        Self {
            confirm_always: p.confirm_always,
            no_files: p.no_files,
            no_clipboard: p.no_clipboard,
            no_privacy: p.no_privacy,
            no_terminal: p.no_terminal,
            no_tunnel: p.no_tunnel,
            no_print: p.no_print,
            record_always: p.record_always,
            no_input: p.no_input,
            no_restart: p.no_restart,
            no_record: p.no_record,
            no_resolution: p.no_resolution,
            no_audio: p.no_audio,
            lock_on_end: p.lock_on_end,
            idle_minutes: p.idle_minutes,
            no_microphone: p.no_microphone,
            no_lan_discovery: p.no_lan_discovery,
            no_lan_direct: p.no_lan_direct,
            no_system_tools: p.no_system_tools,
            no_camera: p.no_camera,
            no_credentials: p.no_credentials,
            no_elevate: p.no_elevate,
            no_tray: p.no_tray,
            error_reports: p.error_reports.to_proto(),
            error_reports_project: p.error_reports_project.to_proto(),
        }
    }
}

#[tauri::command]
pub async fn address_book_policy(app: AppHandle) -> Result<PolicyUi, String> {
    match call(&app, Call::GetPolicy(pb::GetPolicy {})).await? {
        Some(ApiResult::Policy(policy)) => Ok(policy.into()),
        _ => Err(t("err.unexpected")),
    }
}

/// Administrators only; the server sends the new rules to every device connected.
#[tauri::command]
pub async fn address_book_save_policy(app: AppHandle, policy: PolicyUi) -> Result<PolicyUi, String> {
    match call(&app, Call::PutPolicy(policy.into())).await? {
        Some(ApiResult::Policy(policy)) => Ok(policy.into()),
        _ => Err(t("err.unexpected")),
    }
}

/// Limits of the sessions started without a signed-in account (NuviraHub Pro).
#[tauri::command]
pub async fn address_book_anonymous_limits(app: AppHandle) -> Result<PolicyUi, String> {
    match call(&app, Call::GetAnonymousLimits(pb::GetAnonymousLimits {})).await? {
        Some(ApiResult::Policy(policy)) => Ok(policy.into()),
        _ => Err(t("err.unexpected")),
    }
}

/// Administrators only.
#[tauri::command]
pub async fn address_book_save_anonymous_limits(app: AppHandle, limits: PolicyUi) -> Result<PolicyUi, String> {
    match call(&app, Call::PutAnonymousLimits(limits.into())).await? {
        Some(ApiResult::Policy(policy)) => Ok(policy.into()),
        _ => Err(t("err.unexpected")),
    }
}

/// New secret for two-factor authentication, not active until confirmed.
#[derive(Debug, Clone, Serialize)]
pub struct TwoFactorUi {
    pub secret: String,
    pub uri: String,
    /// QR code of the URI (PNG): the interface makes a data URL of it.
    pub qr_png: Vec<u8>,
}

#[tauri::command]
pub async fn address_book_two_factor_setup(app: AppHandle) -> Result<TwoFactorUi, String> {
    match call(&app, Call::TwoFactorSetup(pb::TwoFactorSetup {})).await? {
        Some(ApiResult::TwoFactorSecret(s)) => {
            Ok(TwoFactorUi { secret: s.secret, uri: s.uri, qr_png: s.qr_png })
        }
        _ => Err(t("err.unexpected")),
    }
}

/// Confirms the secret with a code; answers the recovery codes (shown once).
#[tauri::command]
pub async fn address_book_two_factor_enable(app: AppHandle, code: String) -> Result<Vec<String>, String> {
    let Some(ApiResult::RecoveryCodes(codes)) =
        call(&app, Call::TwoFactorEnable(pb::TwoFactorEnable { code })).await?
    else {
        return Err(t("err.unexpected"));
    };
    set_two_factor(&app, true);
    Ok(codes.codes)
}

#[tauri::command]
pub async fn address_book_two_factor_disable(
    app: AppHandle,
    password: String,
    code: String,
) -> Result<(), String> {
    call(&app, Call::TwoFactorDisable(pb::TwoFactorDisable { password, code })).await?;
    set_two_factor(&app, false);
    Ok(())
}

/// Administrators: removes the two-factor authentication of an account.
#[tauri::command]
pub async fn address_book_two_factor_reset(app: AppHandle, id: i64) -> Result<(), String> {
    call(&app, Call::TwoFactorReset(pb::TwoFactorReset { account_id: id })).await?;
    Ok(())
}

fn set_two_factor(app: &AppHandle, on: bool) {
    app.state::<NuviraApp>().update(app, |ui| {
        if let Some(account) = ui.account.as_mut() {
            account.two_factor = on;
        }
    });
}

#[tauri::command]
pub async fn address_book_delete_book(app: AppHandle, id: i64) -> Result<(), String> {
    call(&app, Call::DeleteBook(pb::DeleteBook { id })).await?;
    refresh(&app).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The automatic add skips an ID that a book already has, the local one too.
    #[test]
    fn in_a_book_sees_the_local_book() {
        let book = |local: bool, ids: &[&str]| BookUi {
            id: if local { local_book::BOOK_ID } else { 7 },
            name: String::new(),
            personal: !local,
            local,
            access: String::new(),
            member_ids: vec![],
            members: vec![],
            entries: ids
                .iter()
                .map(|id| EntryUi { device_id: id.to_string(), name: "Ufficio Mario".into(), ..Default::default() })
                .collect(),
        };
        let books = vec![book(false, &["111222333"]), book(true, &["511448898"])];
        assert!(in_a_book(&books, "511448898"), "kept in the local book");
        assert!(in_a_book(&books, "111222333"), "kept in a server book");
        assert!(!in_a_book(&books, "999888777"));
        assert_eq!(book_name_of(&books, "511448898"), "Ufficio Mario");
    }

    #[test]
    fn base64url_without_padding() {
        assert_eq!(base64url(b""), "");
        assert_eq!(base64url(b"f"), "Zg");
        assert_eq!(base64url(b"fo"), "Zm8");
        assert_eq!(base64url(b"foo"), "Zm9v");
        assert_eq!(base64url(&[0xfb, 0xff]), "-_8");
        // RFC 7636, appendix B.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let digest = ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes());
        assert_eq!(base64url(digest.as_ref()), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    /// F-SSO-APP-ID: the ID shown while a sign-in waits is hidden only by the end of
    /// the latest sign-in, not by an earlier one the server dropped when the new one began.
    #[test]
    fn sso_waiting_id_hidden_only_by_the_latest_sign_in() {
        let runs = SsoRuns::new();
        let first = runs.begin();
        assert!(runs.end(first), "a single sign-in hides its ID at its end");
        let older = runs.begin();
        let newer = runs.begin();
        assert!(!runs.end(older), "the replaced sign-in must not hide the newer one's ID");
        assert!(runs.end(newer));
    }

    /// A sign-in replaced by a newer click ends without its error; the latest one's
    /// error is shown, and a session is taken whichever sign-in it comes from.
    #[test]
    fn sso_replaced_sign_in_ends_without_its_error() {
        let expired = || Err::<pb::Session, String>("@server.sso_expired".into());
        assert_eq!(sso_outcome(false, expired()), Ok(None));
        assert_eq!(sso_outcome(true, expired()), Err("@server.sso_expired".into()));
        let session = pb::Session { token: "t".into(), ..Default::default() };
        assert_eq!(sso_outcome(false, Ok(session.clone())), Ok(Some(session.clone())));
        assert_eq!(sso_outcome(true, Ok(session.clone())), Ok(Some(session)));
    }

    /// Servers before the confirmation page (0.28.0) only name the provider: no ID shown.
    #[test]
    fn sso_waiting_id_only_with_a_confirming_server() {
        let old = vec!["pro.address_book".to_string(), "pro.sso=Contoso".to_string()];
        assert!(!sso_confirms(&old));
        assert_eq!(sso_name(&old), Some("Contoso"));
        let new = [old, vec![PRO_SSO_CONFIRM.to_string()]].concat();
        assert!(sso_confirms(&new));
        assert_eq!(sso_name(&new), Some("Contoso"), "the new feature is not taken for the provider's name");
    }
}

/// A request of the support queue, for the "Queue" section.
#[derive(Debug, Clone, Serialize)]
pub struct QueueItemUi {
    id: String,
    device_id: String,
    name: String,
    message: String,
    /// Seconds since 1970.
    since: i64,
    /// Empty while waiting.
    taken_by: String,
    /// The account it is for (an invitation); only it can take it.
    for_account: String,
}

impl QueueItemUi {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    /// Waiting, and plain or from this account's own invitation.
    pub(crate) fn takeable_by(&self, account: &str) -> bool {
        self.taken_by.is_empty() && (self.for_account.is_empty() || self.for_account == account)
    }
}

/// An invitation link (NuviraHub Pro, feature "pro.invite", docs/47-invitations.md).
#[derive(Debug, Clone, Serialize)]
pub struct InviteOut {
    /// As people read it: "abcde-fghjk".
    code: String,
    /// The page to send: the server's public address (NUVIRA_PUBLIC_URL), or made
    /// from the server's address.
    url: String,
    account: String,
    note: String,
    /// Seconds since 1970.
    created: i64,
    expires: i64,
    uses: u32,
    max_uses: u32,
}

fn invite_out(app: &AppHandle, inv: pb::Invite) -> InviteOut {
    let code = if inv.code.len() == 10 { format!("{}-{}", &inv.code[..5], &inv.code[5..]) } else { inv.code };
    let url = if inv.url.is_empty() {
        // The server's web address: the one its updates come from, without the path.
        let server = app.state::<NuviraApp>().ui.lock().expect("state").server.clone();
        let base = nuvira_update::base_url(
            nuvira_transport::signal::server_or_public(&server),
            None,
            nuvira_transport::signal::DEFAULT_PORT,
        );
        format!("{}/i/{code}", base.trim_end_matches("/nuvira/update"))
    } else {
        inv.url
    };
    InviteOut {
        code,
        url,
        account: inv.account,
        note: inv.note,
        created: inv.created,
        expires: inv.expires,
        uses: inv.uses,
        max_uses: inv.max_uses,
    }
}

/// Makes an invitation link for this technician, valid `hours` and `uses` times.
#[tauri::command]
pub async fn invite_create(app: AppHandle, hours: u32, uses: u32, note: String) -> Result<InviteOut, String> {
    let server = app.state::<NuviraApp>().ui.lock().expect("state").server.clone();
    let server = nuvira_transport::signal::server_or_public(&server).to_string();
    let Some(ApiResult::Invite(inv)) =
        call(&app, Call::CreateInvite(pb::CreateInvite { hours, uses, note, server })).await?
    else {
        return Err(t("err.server_too_old"));
    };
    info!("invitation created");
    Ok(invite_out(&app, inv))
}

/// This technician's invitations (all of them for an administrator), newest first.
#[tauri::command]
pub async fn invites_list(app: AppHandle) -> Result<Vec<InviteOut>, String> {
    let Some(ApiResult::Invites(list)) = call(&app, Call::ListInvites(pb::ListInvites {})).await? else {
        return Ok(Vec::new());
    };
    Ok(list.invites.into_iter().map(|i| invite_out(&app, i)).collect())
}

#[tauri::command]
pub async fn invite_delete(app: AppHandle, code: String) -> Result<(), String> {
    call(&app, Call::DeleteInvite(pb::DeleteInvite { code })).await.map(|_| ())
}

/// The support queue of the server (any signed-in account sees it).
#[tauri::command]
pub async fn support_queue(app: AppHandle) -> Result<Vec<QueueItemUi>, String> {
    let Some(ApiResult::Queue(queue)) = call(&app, Call::GetQueue(pb::GetQueue {})).await? else {
        return Ok(Vec::new());
    };
    Ok(queue
        .requests
        .into_iter()
        .map(|r| QueueItemUi {
            id: r.id,
            device_id: r.device_id,
            name: r.name,
            message: r.message,
            since: r.since,
            taken_by: r.taken_by,
            for_account: r.for_account,
        })
        .collect())
}

/// Takes a request of the queue (the first technician wins) and connects with its
/// ticket: the person at the PC is asked to accept.
#[tauri::command]
pub async fn support_take(app: AppHandle, id: String) -> Result<(), String> {
    let Some(ApiResult::Taken(taken)) = call(&app, Call::TakeRequest(pb::TakeRequest { id })).await? else {
        return Err(t("err.server_too_old"));
    };
    info!("support request of {} taken", taken.device_id);
    let password = format!("{}{}", nuvira_viewer::SUPPORT_TICKET, taken.ticket);
    crate::launch_viewer(&app, &app.state::<NuviraApp>(), taken.device_id, password, false)
}

/// Writes the note of the account's latest session with the device.
pub async fn session_note(app: &AppHandle, device_id: String, note: String) -> Result<(), String> {
    call(app, Call::SessionNote(pb::SessionNote { device_id, note })).await.map(|_| ())
}

/// Inventory of a computer the account sees (light RMM, NuviraHub Pro).
#[derive(Debug, Clone, Serialize)]
pub struct InventoryUi {
    online: bool,
    health: String,
    health_reasons: Vec<String>,
    /// Seconds since 1970 of the last inventory; 0: never.
    updated: i64,
    public_address: String,
    os: String,
    user: String,
    cpu: String,
    cores: u32,
    memory_total: u64,
    memory_available: u64,
    uptime_s: u64,
    app_version: String,
    disks: Vec<(String, u64, u64)>,
    interfaces: Vec<(String, String, Vec<String>)>,
}

#[tauri::command]
pub async fn device_inventory(app: AppHandle, device_id: String) -> Result<InventoryUi, String> {
    let Some(ApiResult::Inventory(d)) = call(&app, Call::GetInventory(pb::GetInventory { device_id })).await? else {
        return Err(t("err.server_too_old"));
    };
    let inv = d.inventory.unwrap_or_default();
    Ok(InventoryUi {
        online: d.online,
        health: d.health,
        health_reasons: d.health_reasons,
        updated: d.updated,
        public_address: d.public_address,
        os: format!("{} {}", inv.os, inv.os_version).trim().to_string(),
        user: inv.user,
        cpu: inv.cpu,
        cores: inv.cores,
        memory_total: inv.memory_total,
        memory_available: inv.memory_available,
        uptime_s: inv.uptime_s,
        app_version: inv.app_version,
        disks: inv.disks.into_iter().map(|d| (d.mount, d.total, d.available)).collect(),
        interfaces: inv.interfaces.into_iter().map(|n| (n.name, n.mac, n.addresses)).collect(),
    })
}

/// Wakes a computer up through another online computer of its network.
#[tauri::command]
pub async fn wake_device(app: AppHandle, device_id: String) -> Result<(), String> {
    call(&app, Call::WakeDevice(pb::WakeDevice { device_id })).await.map(|_| ())
}

/// The signed-in technician's notifications of new support requests (NuviraHub
/// Pro, feature "pro.notify"; nuvira-pro docs/internal/66).
#[derive(Debug, Clone, Serialize)]
pub struct NotifyUi {
    on_requests: bool,
    email: String,
    ntfy_url: String,
    /// The linked Telegram chat ("" none).
    telegram_chat: String,
    email_available: bool,
    telegram_available: bool,
    last_error: String,
    /// Seconds since 1970 (0: never).
    last_sent: i64,
}

impl From<pb::NotifySettings> for NotifyUi {
    fn from(s: pb::NotifySettings) -> Self {
        Self {
            on_requests: s.on_requests,
            email: s.email,
            ntfy_url: s.ntfy_url,
            telegram_chat: s.telegram_chat,
            email_available: s.email_available,
            telegram_available: s.telegram_available,
            last_error: s.last_error,
            last_sent: s.last_sent,
        }
    }
}

#[tauri::command]
pub async fn notify_get(app: AppHandle) -> Result<NotifyUi, String> {
    let Some(ApiResult::Notify(s)) = call(&app, Call::GetNotify(pb::GetNotify {})).await? else {
        return Err(t("err.server_too_old"));
    };
    Ok(s.into())
}

#[tauri::command]
pub async fn notify_save(
    app: AppHandle,
    on_requests: bool,
    email: String,
    ntfy_url: String,
    unlink_telegram: bool,
) -> Result<NotifyUi, String> {
    let settings = pb::NotifySettings { on_requests, email, ntfy_url, unlink_telegram, ..Default::default() };
    let Some(ApiResult::Notify(s)) = call(&app, Call::PutNotify(settings)).await? else {
        return Err(t("err.server_too_old"));
    };
    info!("notifications saved");
    Ok(s.into())
}

/// Opens the server's Telegram bot with a one-time code that links this chat.
#[tauri::command]
pub async fn notify_telegram_link(app: AppHandle) -> Result<(), String> {
    let Some(ApiResult::NotifyLink(link)) =
        call(&app, Call::NotifyTelegramLink(pb::NotifyTelegramLink {})).await?
    else {
        return Err(t("err.server_too_old"));
    };
    crate::web_links::open(&app, &link.url)
}

/// Sends a test on every channel set: the channels that took it and those that failed.
#[derive(Debug, Clone, Serialize)]
pub struct NotifyTestUi {
    sent: Vec<String>,
    failed: Vec<String>,
}

#[tauri::command]
pub async fn notify_test(app: AppHandle) -> Result<NotifyTestUi, String> {
    let Some(ApiResult::NotifyTest(r)) = call(&app, Call::TestNotify(pb::TestNotify {})).await? else {
        return Err(t("err.server_too_old"));
    };
    Ok(NotifyTestUi { sent: r.sent, failed: r.failed })
}
