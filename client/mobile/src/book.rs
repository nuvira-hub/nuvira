//! The address book of a NuviraHub Pro server (feature "pro.address_book"), for the
//! phone as a viewer: sign-in with the account (two-factor code, single sign-on),
//! the books the account sees with their entries and who is online, and changes to
//! the entries, as the desktop app does (`client/app/src/address_book.rs`).
//!
//! Requests and answers are JSON ([`Request`], [`answer`]): one at a time from the
//! app, each blocking until the server answers. The connection opens at the first
//! request with its own key (`book.key`: the share in the extension and the viewer
//! stay registered with theirs) and reopens by itself when it dropped or the server
//! changed; the token the app keeps (in the Keychain) signs it in again then.

use anyhow::{Result, anyhow, bail};
use nuvira_proto::v1::{self as pb, api_request::Call, api_response::Result as ApiResult};
use nuvira_transport::api::ApiClient;
use nuvira_transport::identity::Identity;
use nuvira_transport::signal::{self, TransportMode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tracing::{info, warn};

/// This connection's device key: an ID of its own on the server.
pub const KEY_FILE: &str = "book.key";

/// Feature of servers with the address book module.
pub const PRO_ADDRESS_BOOK: &str = "pro.address_book";
/// Feature of servers with single sign-on: "pro.sso=<provider name>".
const PRO_SSO: &str = "pro.sso=";
/// Feature of servers whose browser page of a single sign-on names the ID of the
/// connection that began it and asks to confirm it.
const PRO_SSO_CONFIRM: &str = "pro.sso_confirm";

/// A request of the app. Every request names the server (empty: the public one),
/// this phone's name and the token of the sign-in when the app has one.
#[derive(Deserialize)]
pub struct Request {
    #[serde(default)]
    pub server: String,
    #[serde(default)]
    pub device_name: String,
    #[serde(default)]
    pub token: String,
    #[serde(flatten)]
    pub op: Op,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// What the server offers: `{"address_book", "sso", "sso_confirm"}`.
    Features,
    /// Sign-in: answered with the session (`{"token", "expires", "account"}`); the
    /// error "@server.otp_required" asks for the two-factor code.
    Login {
        username: String,
        password: String,
        #[serde(default)]
        otp: String,
    },
    /// The account of the token (it is checked again): the session as for Login.
    Account,
    /// Signs out (the token is no longer valid on the server).
    Logout,
    /// The books the account sees: `{"books": [...]}`.
    Books,
    /// Adds (id 0) or changes an entry: answered with the entry.
    PutEntry {
        entry: Box<EntryJson>,
    },
    DeleteEntry {
        id: i64,
    },
    /// Single sign-on, first step: `{"url", "verifier", "device_id"}`. The app opens
    /// `url` and sends SsoFinish with `verifier` every few seconds while the answer
    /// is the error "@server.sso_pending".
    SsoBegin,
    SsoFinish {
        verifier: String,
    },
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct EntryJson {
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
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// From the server, read only: connected now, or last seen (seconds since 1970).
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub last_seen: i64,
    /// Read only: the name the computer registered with ("" not known).
    #[serde(default)]
    pub computer_name: String,
}

impl From<pb::Entry> for EntryJson {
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

impl From<EntryJson> for pb::Entry {
    fn from(e: EntryJson) -> Self {
        Self {
            id: e.id,
            book_id: e.book_id,
            device_id: e.device_id.chars().filter(|c| !c.is_whitespace()).collect(),
            name: e.name.trim().to_string(),
            company: e.company.trim().to_string(),
            contact: e.contact.trim().to_string(),
            email: e.email.trim().to_string(),
            phone: e.phone.trim().to_string(),
            notes: e.notes,
            password: e.password,
            group: e.group.trim().to_string(),
            tags: e.tags.into_iter().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect(),
            ..Default::default()
        }
    }
}

#[derive(Serialize)]
struct BookJson {
    id: i64,
    name: String,
    personal: bool,
    /// "view", "edit", "manage", "owner", "admin" ("" from servers before roles:
    /// as "edit").
    access: String,
    entries: Vec<EntryJson>,
}

impl From<pb::Book> for BookJson {
    fn from(b: pb::Book) -> Self {
        Self {
            id: b.id,
            name: b.name,
            personal: b.personal,
            access: b.access,
            entries: b.entries.into_iter().map(Into::into).collect(),
        }
    }
}

fn session_json(s: pb::Session) -> Value {
    let account = s.account.unwrap_or_default();
    // Servers before roles only say admin.
    let role = match (account.role.as_str(), account.admin) {
        ("", true) => "admin".to_string(),
        ("", false) => "technician".to_string(),
        (role, _) => role.to_string(),
    };
    json!({
        "token": s.token,
        "expires": s.expires,
        "account": {
            "id": account.id,
            "username": account.username,
            "role": role,
            "two_factor": account.two_factor,
        },
    })
}

/// The open connection: its server, and the token it is signed in with.
struct Link {
    server: String,
    client: ApiClient,
    token: String,
}

static LINK: Mutex<Option<Link>> = Mutex::const_new(None);

/// Runs a request; the answer as JSON, or the error (a message key starting with
/// '@' or a text).
pub async fn answer(request: Request) -> Result<Value> {
    let server = signal::server_or_public(&request.server).to_string();
    let mut link = LINK.lock().await;
    if link.as_ref().is_some_and(|l| l.server != server || l.client.is_closed()) {
        *link = None;
    }
    if link.is_none() {
        *link = Some(Link {
            client: open(&server, &request.device_name).await?,
            server: server.clone(),
            token: String::new(),
        });
    }
    let current = link.as_mut().expect("link just opened");
    let result = run(current, &request).await;
    // Dropped meanwhile (the phone slept, another network): once more on a new one.
    match result {
        Err(e) if current.client.is_closed() => {
            warn!("address book connection dropped, opening it again: {e:#}");
            *link = None;
            let mut fresh =
                Link { client: open(&server, &request.device_name).await?, server, token: String::new() };
            let result = run(&mut fresh, &request).await;
            *link = Some(fresh);
            result
        }
        result => result,
    }
}

/// The connection to the server; when it fails, the reason as a message key
/// (`@net.*`): the server's own errors come later, from the requests.
async fn open(server_name: &str, device_name: &str) -> Result<ApiClient> {
    connect(server_name, device_name).await.map_err(|e| {
        warn!("address book: connecting to {server_name}: {e:#}");
        anyhow!(crate::server::reason(&e, crate::server::FAILED))
    })
}

async fn connect(server_name: &str, device_name: &str) -> Result<ApiClient> {
    let server = crate::share::resolve(server_name).await?;
    let path = nuvira_transport::identity::data_dir().join(KEY_FILE);
    let identity = tokio::task::spawn_blocking(move || Identity::load_or_create(&path)).await??;
    let ws_url = nuvira_transport::ws::default_url(server_name, server);
    let client =
        ApiClient::connect(server_name, server, &ws_url, TransportMode::Auto, &identity, device_name).await?;
    info!(id = client.device_id(), "address book connection open on {server_name}");
    Ok(client)
}

async fn call(link: &Link, call: Call) -> Result<Option<ApiResult>> {
    link.client.call(call).await.map_err(|e| {
        let text = format!("{e:#}");
        // A server older than the app does not know the request.
        if text.ends_with("unknown request") { anyhow!("@err.server_too_old") } else { anyhow!(text) }
    })
}

/// The connection signed in with `token` (the requests that need an account).
async fn signed_in(link: &mut Link, token: &str) -> Result<Option<pb::Session>> {
    if token.is_empty() {
        bail!("@err.login_required");
    }
    if link.token == token {
        return Ok(None);
    }
    match call(link, Call::LoginToken(pb::LoginToken { token: token.to_string() })).await? {
        Some(ApiResult::Session(session)) => {
            link.token = token.to_string();
            Ok(Some(session))
        }
        _ => bail!("@err.unexpected"),
    }
}

fn require_pro(link: &Link) -> Result<()> {
    if link.client.features().iter().any(|f| f == PRO_ADDRESS_BOOK) {
        Ok(())
    } else {
        bail!("@server.pro_required")
    }
}

async fn run(link: &mut Link, request: &Request) -> Result<Value> {
    let features = link.client.features().to_vec();
    let sso = features.iter().find_map(|f| f.strip_prefix(PRO_SSO)).map(str::to_string);
    match &request.op {
        Op::Features => Ok(json!({
            "address_book": features.iter().any(|f| f == PRO_ADDRESS_BOOK),
            "sso": sso,
            "sso_confirm": features.iter().any(|f| f == PRO_SSO_CONFIRM),
        })),
        Op::Login { username, password, otp } => {
            require_pro(link)?;
            let login = pb::Login {
                username: username.trim().to_string(),
                password: password.clone(),
                otp: otp.trim().to_string(),
            };
            match call(link, Call::Login(login)).await? {
                Some(ApiResult::Session(session)) => {
                    link.token = session.token.clone();
                    info!("address book sign-in");
                    Ok(session_json(session))
                }
                _ => bail!("@err.unexpected"),
            }
        }
        Op::Account => {
            require_pro(link)?;
            // Asked again even when already signed in: a role changed in the console,
            // a token revoked elsewhere ("@server.denied") show at once.
            link.token.clear();
            match signed_in(link, &request.token).await? {
                Some(session) => Ok(session_json(session)),
                None => bail!("@err.unexpected"),
            }
        }
        Op::Logout => {
            if !request.token.is_empty() && signed_in(link, &request.token).await.is_ok() {
                let _ = call(link, Call::Logout(pb::Logout {})).await;
            }
            link.token.clear();
            info!("address book sign-out");
            Ok(json!({}))
        }
        Op::Books => {
            signed_in(link, &request.token).await?;
            match call(link, Call::GetBooks(pb::GetBooks {})).await? {
                Some(ApiResult::Books(list)) => {
                    let books: Vec<BookJson> = list.books.into_iter().map(Into::into).collect();
                    Ok(json!({ "books": books }))
                }
                _ => bail!("@err.unexpected"),
            }
        }
        Op::PutEntry { entry } => {
            signed_in(link, &request.token).await?;
            if entry.device_id.trim().is_empty() {
                bail!("@mobile.id_required");
            }
            match call(link, Call::PutEntry((**entry).clone().into())).await? {
                Some(ApiResult::Entry(e)) => Ok(serde_json::to_value(EntryJson::from(e))?),
                // Older servers answer nothing.
                None => Ok(json!({})),
                _ => bail!("@err.unexpected"),
            }
        }
        Op::DeleteEntry { id } => {
            signed_in(link, &request.token).await?;
            call(link, Call::DeleteEntry(pb::DeleteEntry { id: *id })).await?;
            Ok(json!({}))
        }
        Op::SsoBegin => {
            if sso.is_none() {
                bail!("@server.pro_required");
            }
            let verifier = random_verifier()?;
            let challenge =
                base64url(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()).as_ref());
            match call(link, Call::SsoBegin(pb::SsoBegin { challenge })).await? {
                Some(ApiResult::SsoUrl(page)) => Ok(json!({
                    "url": page.url,
                    "verifier": verifier,
                    // The browser's confirmation page names the ID of this
                    // connection: the app shows it so the person can compare.
                    "device_id": features.iter().any(|f| f == PRO_SSO_CONFIRM).then(|| link.client.device_id().to_string()),
                })),
                _ => bail!("@err.unexpected"),
            }
        }
        Op::SsoFinish { verifier } => {
            match call(link, Call::SsoFinish(pb::SsoFinish { verifier: verifier.clone() })).await? {
                Some(ApiResult::Session(session)) => {
                    link.token = session.token.clone();
                    info!("address book sign-in through the browser");
                    Ok(session_json(session))
                }
                _ => bail!("@err.unexpected"),
            }
        }
    }
}

/// The secret of a single sign-on: 32 random bytes in base64url (43 characters).
fn random_verifier() -> Result<String> {
    use ring::rand::SecureRandom;
    let mut secret = [0u8; 32];
    ring::rand::SystemRandom::new().fill(&mut secret).map_err(|_| anyhow!("no random numbers"))?;
    Ok(base64url(&secret))
}

/// Base64url without padding (RFC 4648 section 5).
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

/// Parses a request of the app, runs it and gives the answer as JSON text, or the
/// error.
pub async fn handle(json_text: &str) -> Result<String> {
    // Without serde's error: it may quote the request (the password, the token).
    let request: Request = serde_json::from_str(json_text).map_err(|_| anyhow!("request not understood"))?;
    let value = answer(request).await?;
    Ok(value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_as_rfc_4648() {
        assert_eq!(base64url(b""), "");
        assert_eq!(base64url(b"f"), "Zg");
        assert_eq!(base64url(b"fo"), "Zm8");
        assert_eq!(base64url(b"foo"), "Zm9v");
        assert_eq!(base64url(b"foob"), "Zm9vYg");
        assert_eq!(base64url(&[0xfb, 0xff]), "-_8");
    }

    #[test]
    fn verifier_is_43_characters() {
        let v = random_verifier().unwrap();
        assert_eq!(v.len(), 43);
        assert_ne!(v, random_verifier().unwrap());
    }

    #[test]
    fn requests_parse() {
        let r: Request = serde_json::from_str(
            r#"{"server":"nas","device_name":"iPhone","token":"t","op":"login","username":"a","password":"b"}"#,
        )
        .unwrap();
        assert!(matches!(r.op, Op::Login { ref otp, .. } if otp.is_empty()));
        let r: Request =
            serde_json::from_str(r#"{"op":"put_entry","entry":{"book_id":3,"device_id":"123 456 789"}}"#)
                .unwrap();
        let Op::PutEntry { entry } = r.op else { panic!() };
        let pb: pb::Entry = (*entry).into();
        assert_eq!(pb.device_id, "123456789");
        assert!(serde_json::from_str::<Request>(r#"{"op":"nonsense"}"#).is_err());
    }

    #[tokio::test]
    async fn an_error_never_quotes_the_request() {
        let request = r#"{"token":"t","op":"login","username":"a","password":["hunter2"]}"#;
        let e = handle(request).await.unwrap_err();
        assert_eq!(format!("{e:#}"), "request not understood");
        let e = handle(r#"{"op":"hunter2"}"#).await.unwrap_err();
        assert!(!format!("{e:#}").contains("hunter2"));
    }

    #[test]
    fn roles_of_old_servers() {
        let s = |admin, role: &str| pb::Session {
            token: "t".into(),
            account: Some(pb::Account { admin, role: role.into(), ..Default::default() }),
            expires: 0,
        };
        assert_eq!(session_json(s(true, ""))["account"]["role"], "admin");
        assert_eq!(session_json(s(false, ""))["account"]["role"], "technician");
        assert_eq!(session_json(s(false, "readonly"))["account"]["role"], "readonly");
    }
}
