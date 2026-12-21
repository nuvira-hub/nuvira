//! Address book kept on this computer, in `address-book.json` next to `app.json`.
//! It is the only one with the open server; with a server that has the address book
//! module (NuviraHub Pro) it is shown next to the server's books.
//!
//! The saved passwords are protected with DPAPI: only the same Windows user on the
//! same computer can read them back. Entries have negative IDs so that they never
//! collide with the server's.

use nuvira_i18n::t;
use nuvira_secret::{hex, unhex};
use serde::{Deserialize, Serialize};

use crate::address_book::{BookUi, EntryUi};

/// ID of the local book in the interface.
pub const BOOK_ID: i64 = -1;

#[derive(Debug, Default, Serialize, Deserialize)]
struct BookFile {
    #[serde(default)]
    entries: Vec<Stored>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Stored {
    id: i64,
    device_id: String,
    name: String,
    company: String,
    contact: String,
    email: String,
    phone: String,
    notes: String,
    /// "dpapi:<hex>", or empty.
    password: String,
    group: String,
    tags: Vec<String>,
    /// The computer's own name at the last connection ("" never connected
    /// since 2026-12-17); not part of the entry the person edits.
    computer: String,
}

fn path() -> std::path::PathBuf {
    nuvira_transport::identity::data_dir().join("address-book.json")
}

fn load() -> BookFile {
    std::fs::read_to_string(path())
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default()
}

fn save(book: &BookFile) -> Result<(), String> {
    let path = path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(book).map_err(|e| e.to_string())?;
    // Written aside and renamed: a crash halfway does not lose the book.
    let part = path.with_extension("json.part");
    std::fs::write(&part, text).map_err(|e| e.to_string())?;
    std::fs::rename(&part, &path).map_err(|e| e.to_string())
}

/// The local book as the interface shows it (passwords readable).
pub fn book() -> BookUi {
    let mut entries: Vec<EntryUi> = load()
        .entries
        .into_iter()
        .map(|s| EntryUi {
            id: s.id,
            book_id: BOOK_ID,
            device_id: s.device_id,
            name: s.name,
            company: s.company,
            contact: s.contact,
            email: s.email,
            phone: s.phone,
            notes: s.notes,
            password: unprotect(&s.password),
            group: s.group,
            tags: s.tags,
            online: false,
            last_seen: 0,
            computer_name: s.computer,
        })
        .collect();
    // Like the server: by group, then by name.
    entries.sort_by_key(|e| (e.group.to_lowercase(), e.name.to_lowercase(), e.device_id.clone()));
    BookUi {
        id: BOOK_ID,
        name: String::new(),
        personal: false,
        local: true,
        access: "owner".into(),
        member_ids: Vec::new(),
        members: Vec::new(),
        entries,
    }
}

/// Adds (id 0) or changes an entry.
pub fn put(entry: EntryUi) -> Result<(), String> {
    // An ID, or the computer's alias.
    let device_id = nuvira_transport::signal::target(&entry.device_id);
    if !nuvira_transport::signal::valid_target(&device_id) {
        return Err(t("err.id_digits"));
    }
    let mut book = load();
    if book.entries.iter().any(|e| e.device_id == device_id && e.id != entry.id) {
        return Err(t("err.already_in_book"));
    }
    // The computer name stays (the form does not have it), unless the ID changed.
    let computer = book
        .entries
        .iter()
        .find(|e| e.id == entry.id && e.device_id == device_id)
        .map(|e| e.computer.clone())
        .unwrap_or_else(|| entry.computer_name.trim().to_string());
    let id = if entry.id == 0 {
        book.entries.iter().map(|e| e.id).min().unwrap_or(0).min(0) - 1
    } else {
        entry.id
    };
    let stored = Stored {
        id,
        device_id,
        name: entry.name.trim().to_string(),
        company: entry.company.trim().to_string(),
        contact: entry.contact.trim().to_string(),
        email: entry.email.trim().to_string(),
        phone: entry.phone.trim().to_string(),
        notes: entry.notes.trim().to_string(),
        password: if entry.password.is_empty() { String::new() } else { protect(&entry.password)? },
        group: entry.group.trim().to_string(),
        tags: entry.tags.iter().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect(),
        computer,
    };
    match book.entries.iter_mut().find(|e| e.id == id) {
        Some(existing) => *existing = stored,
        None if entry.id == 0 => book.entries.push(stored),
        None => return Err(t("err.entry_not_found")),
    }
    save(&book)
}

pub fn delete(id: i64) -> Result<(), String> {
    let mut book = load();
    let before = book.entries.len();
    book.entries.retain(|e| e.id != id);
    if book.entries.len() == before {
        return Err(t("err.entry_not_found"));
    }
    save(&book)
}

/// Adds a device reached for the first time, if it is not in the book yet.
pub fn auto_add(device_id: &str, name: &str, password: &str) -> Result<bool, String> {
    if load().entries.iter().any(|e| e.device_id == device_id) {
        return Ok(false);
    }
    let entry = EntryUi {
        device_id: device_id.to_string(),
        name: name.to_string(),
        password: password.to_string(),
        computer_name: name.to_string(),
        ..Default::default()
    };
    put(entry).map(|()| true)
}

/// Keeps the computer's own name in the entry of that ID (true if it changed).
pub fn remember_computer(device_id: &str, name: &str) -> Result<bool, String> {
    let name = name.trim();
    if name.is_empty() {
        return Ok(false);
    }
    let mut book = load();
    let mut changed = false;
    for e in book.entries.iter_mut().filter(|e| e.device_id == device_id && e.computer != name) {
        e.computer = name.to_string();
        changed = true;
    }
    if changed {
        save(&book)?;
    }
    Ok(changed)
}

#[cfg(windows)]
pub(crate) fn protect(plain: &str) -> Result<String, String> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
    };
    use windows::core::PCWSTR;

    let input = CRYPT_INTEGER_BLOB { cbData: plain.len() as u32, pbData: plain.as_ptr() as *mut u8 };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: input points to `plain`, alive for the call; output is freed below.
    unsafe {
        CryptProtectData(&input, PCWSTR::null(), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output)
            .map_err(|e| e.to_string())?;
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize);
        let text = format!("dpapi:{}", hex(bytes));
        LocalFree(Some(HLOCAL(output.pbData.cast())));
        Ok(text)
    }
}

/// Empty if the password cannot be read (another user or computer).
#[cfg(windows)]
pub(crate) fn unprotect(stored: &str) -> String {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };

    let Some(bytes) = stored.strip_prefix("dpapi:").and_then(unhex) else {
        return String::new();
    };
    let input = CRYPT_INTEGER_BLOB { cbData: bytes.len() as u32, pbData: bytes.as_ptr() as *mut u8 };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: input points to `bytes`, alive for the call; output is freed below.
    unsafe {
        if CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output).is_err()
        {
            return String::new();
        }
        let plain =
            String::from_utf8_lossy(std::slice::from_raw_parts(output.pbData, output.cbData as usize))
                .into_owned();
        LocalFree(Some(HLOCAL(output.pbData.cast())));
        plain
    }
}

/// Without DPAPI: AES-256-GCM with a random key in `book.key`, next to the address
/// book, kept like the device key (`nuvira_transport::keystore`: the Keychain on
/// macOS, the Secret Service on Linux, otherwise the file's permissions). Before
/// 0.21.1 it was the 32 bytes alone, protected by the file's permissions: such a file
/// is protected at the first use. A copy of the address book alone does not reveal
/// the passwords.
#[cfg(not(windows))]
fn book_key() -> Result<ring::aead::LessSafeKey, String> {
    use ring::aead::{AES_256_GCM, LessSafeKey, UnboundKey};
    use std::sync::Mutex;

    static CACHE: Mutex<Option<[u8; 32]>> = Mutex::new(None);
    let mut cache = CACHE.lock().expect("book key");
    let bytes = match *cache {
        Some(bytes) => bytes,
        None => {
            let path = nuvira_transport::identity::data_dir().join("book.key");
            let bytes = load_book_key(&path)?;
            *cache = Some(bytes);
            bytes
        }
    };
    let key = UnboundKey::new(&AES_256_GCM, &bytes).map_err(|_| t("err.unexpected"))?;
    Ok(LessSafeKey::new(key))
}

#[cfg(not(windows))]
fn load_book_key(path: &std::path::Path) -> Result<[u8; 32], String> {
    use nuvira_transport::keystore::{self, Protection, ReadError};

    let write = |bytes: &[u8; 32]| {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        keystore::write(path, bytes).map_err(|e| format!("{e:#}"))
    };
    let new_key = || -> Result<[u8; 32], String> {
        let mut bytes = [0u8; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
            .map_err(|_| t("err.unexpected"))?;
        write(&bytes)?;
        Ok(bytes)
    };
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return new_key(),
        Err(e) => return Err(e.to_string()),
    };
    // The file of older versions: the key alone.
    if data.len() == 32 && !data.starts_with(b"NVK1") {
        let bytes: [u8; 32] = data.try_into().expect("32 bytes");
        match write(&bytes) {
            Ok(p) if p.by_the_system() => {
                tracing::info!("address book key: now protected by the system ({})", p.name())
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("address book key: left as it is: {e}"),
        }
        return Ok(bytes);
    }
    match keystore::read(path) {
        Ok(Some((bytes, protection))) => {
            let bytes: [u8; 32] = bytes.try_into().map_err(|_| t("err.unexpected"))?;
            // Asked only for these two (on Linux it asks the session bus).
            let preferred = match protection {
                Protection::SecretService | Protection::File => keystore::preferred(),
                other => other,
            };
            // The computer now signs in by itself: the keyring would stay locked.
            // Said as the device key's move (`nuvira_transport::identity`). The
            // keyring's item stays, as after that move: it is one wrapping key
            // for every key file of this account (the device keys, this one, in
            // any data folder), and one still using it would no longer open.
            if protection == Protection::SecretService && preferred == Protection::File {
                match write(&bytes) {
                    Ok(_) => tracing::info!(
                        "address book key {}: back to the file (automatic sign-in)",
                        path.display()
                    ),
                    Err(e) => {
                        tracing::warn!("address book key {}: left in the Secret Service: {e}", path.display())
                    }
                }
            }
            // And the other way, as the device key: written while the system could
            // not protect it (automatic sign-in, keyring locked at its creation),
            // protected once it can.
            if protection == Protection::File && preferred.by_the_system() {
                match write(&bytes) {
                    Ok(p) if p.by_the_system() => tracing::info!(
                        "address book key {}: now protected by the system ({})",
                        path.display(),
                        p.name()
                    ),
                    Ok(_) => {}
                    Err(e) => tracing::warn!("address book key {}: left as it is: {e}", path.display()),
                }
            }
            Ok(bytes)
        }
        Ok(None) => new_key(),
        // Keyring locked: the passwords cannot be read now, nothing is lost.
        Err(ReadError::Unavailable(e)) => Err(format!("{e:#}")),
        Err(ReadError::Io(e)) => Err(e.to_string()),
        // Another computer's or a lost wrapping key: the saved passwords are gone
        // (as with a copy of the address book); the file is kept aside.
        Err(ReadError::Unreadable(e)) => {
            let aside = path.with_extension("unreadable");
            tracing::error!("address book key {} {e:#}: kept as {}", path.display(), aside.display());
            std::fs::rename(path, &aside).map_err(|e| e.to_string())?;
            new_key()
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn protect(plain: &str) -> Result<String, String> {
    use ring::aead::{Aad, NONCE_LEN, Nonce};

    let key = book_key()?;
    let mut nonce = [0u8; NONCE_LEN];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut nonce)
        .map_err(|_| t("err.unexpected"))?;
    let mut data = plain.as_bytes().to_vec();
    key.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut data)
        .map_err(|_| t("err.unexpected"))?;
    Ok(format!("key:{}{}", hex(&nonce), hex(&data)))
}

/// Empty if the password cannot be read (another user or computer).
#[cfg(not(windows))]
pub(crate) fn unprotect(stored: &str) -> String {
    use ring::aead::{Aad, NONCE_LEN, Nonce};

    let Some(bytes) = stored.strip_prefix("key:").and_then(unhex) else {
        return String::new();
    };
    let (Ok(key), Some((nonce, data))) = (book_key(), bytes.split_at_checked(NONCE_LEN)) else {
        return String::new();
    };
    let Ok(nonce) = Nonce::try_assume_unique_for_key(nonce) else {
        return String::new();
    };
    let mut data = data.to_vec();
    match key.open_in_place(nonce, Aad::empty(), &mut data) {
        Ok(plain) => String::from_utf8_lossy(plain).into_owned(),
        Err(_) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trip() {
        let bytes = [0u8, 1, 0x7f, 0xff];
        assert_eq!(unhex(&hex(&bytes)).unwrap(), bytes);
        assert!(unhex("abc").is_none());
        assert!(unhex("zz").is_none());
    }

    #[cfg(not(windows))]
    #[test]
    fn key_round_trip() {
        let stored = protect("pàssword").unwrap();
        assert!(stored.starts_with("key:") && !stored.contains("pàssword"));
        assert_eq!(unprotect(&stored), "pàssword");
        assert_eq!(unprotect("key:00"), "");
        assert_eq!(unprotect(""), "");
    }

    #[cfg(not(windows))]
    #[test]
    fn old_book_key_is_protected() {
        let dir = std::env::temp_dir().join(format!("nuvira-book-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("book.key");
        let old = [7u8; 32];
        std::fs::write(&path, old).unwrap();
        assert_eq!(load_book_key(&path).unwrap(), old);
        assert!(std::fs::read(&path).unwrap().starts_with(b"NVK1"));
        assert_eq!(load_book_key(&path).unwrap(), old);
        // Missing: a new one.
        std::fs::remove_file(&path).unwrap();
        let new = load_book_key(&path).unwrap();
        assert_ne!(new, old);
        assert_eq!(load_book_key(&path).unwrap(), new);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_round_trip() {
        let stored = protect("pàssword").unwrap();
        assert!(stored.starts_with("dpapi:") && !stored.contains("pàssword"));
        assert_eq!(unprotect(&stored), "pàssword");
        assert_eq!(unprotect("dpapi:00"), "");
        assert_eq!(unprotect(""), "");
    }
}
