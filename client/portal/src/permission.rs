//! The saved remote desktop permission, kept safe across a start that does not
//! finish. On every desktop: it is xdg-desktop-portal itself that takes it out.
//!
//! xdg-desktop-portal keeps each restore token as an entry of the table
//! `remote-desktop` of the permission store (`org.freedesktop.impl.portal.PermissionStore`,
//! id = the token, permissions = `{app id: ["yes"]}` (`""` for programs that are
//! not sandboxed), data = the backend's restore data, `(suv)`, kept
//! here as it is; KDE's is `("KDE", 1, <ay>)`, the bytes a QDataStream of
//! `{clipboardEnabled, devices, screenShareEnabled}`).
//! When a session asks to be restored with a token, the portal reads the entry
//! and deletes it at once (`SelectDevices`), and writes it again only when
//! `Start` answers. A start that does not finish (the agent stopped or killed
//! halfway, a timeout, a failed `Start`) therefore loses the permission for good:
//! from then on the portal passes no restore data and the desktop shows its dialog.
//! On KDE Plasma xdg-desktop-portal-kde finds no "always allow" for the program either
//! (`MegaAuth: Failed to lookup permissions: "No entry for remote-desktop"`, its table `kde-authorized`) and
//! shows its dialog, which nobody answers at an unattended computer: before this,
//! "screen unavailable" at every session (seen on Kubuntu 26.04, Plasma 6.6, on
//! 2026-12-02).
//!
//! So before a start with the token the entry is read and a copy kept, in memory
//! and in a file next to the token ([`pending_file`]) for the time of the start.
//! If the start fails, or the agent was stopped during it (the file is still
//! there at the next start), the entry is written back exactly as it was. An entry
//! that is missing with no such file was not lost by this program: it was revoked (`flatpak permission-remove remote-desktop TOKEN`
//! deletes exactly that entry) or it went otherwise. It is never made up again:
//! the token is dropped and the person asked again (see `lib.rs`).
//!
//! Plasma's "Application Permissions" page does not revoke it (Plasma 6.8.1): its
//! "Remote control" switch only writes the program's "always allow" in the table
//! `kde-authorized` (`{app id: ["yes"|"no"]}`), and a session restored with the
//! token does not look there. This agent is not sandboxed and runs as
//! `nuvira-agent.service`, so the portal gives it the app id `""`, not the page's
//! `io.github.nuvira-hub.nuvira`; with that app id the token still survived "no".

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use ashpd::zbus::zvariant::{self, OwnedValue, serialized::Context as Ctxt};
use ashpd::zbus::{self, Connection};

const SERVICE: &str = "org.freedesktop.impl.portal.PermissionStore";
const PATH: &str = "/org/freedesktop/impl/portal/PermissionStore";
const TABLE: &str = "remote-desktop";
const NOT_FOUND: &str = "org.freedesktop.portal.Error.NotFound";

/// A stored entry as the permission store writes it: token, permissions, data.
type RawEntry = (String, HashMap<String, Vec<String>>, OwnedValue);

/// Whether this is a KDE Plasma session (its portal backend handles the remote
/// desktop).
pub fn is_kde() -> bool {
    is_kde_desktop(&std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default())
}

fn is_kde_desktop(desktop: &str) -> bool {
    desktop.split(':').any(|d| d.eq_ignore_ascii_case("KDE"))
}

/// An entry of the permission store, as the portal wrote it.
#[derive(Debug, PartialEq)]
pub struct Entry {
    pub permissions: HashMap<String, Vec<String>>,
    pub data: OwnedValue,
}

impl Entry {
    fn try_clone(&self) -> Result<Self> {
        Ok(Self { permissions: self.permissions.clone(), data: self.data.try_clone()? })
    }
}

/// The entry of `token`; `None` if the store has none.
pub async fn lookup(bus: &Connection, token: &str) -> Result<Option<Entry>> {
    let reply = bus.call_method(Some(SERVICE), PATH, Some(SERVICE), "Lookup", &(TABLE, token)).await;
    match reply {
        Ok(reply) => {
            let (permissions, data): (HashMap<String, Vec<String>>, OwnedValue) =
                reply.body().deserialize().context("permission store entry")?;
            Ok(Some(Entry { permissions, data }))
        }
        Err(zbus::Error::MethodError(name, ..)) if name.as_str() == NOT_FOUND => Ok(None),
        Err(e) => Err(anyhow::Error::new(e).context("permission store")),
    }
}

/// Writes `entry` as the entry of `token` (made if missing).
pub async fn put_back(bus: &Connection, token: &str, entry: &Entry) -> Result<()> {
    bus.call_method(
        Some(SERVICE),
        PATH,
        Some(SERVICE),
        "Set",
        &(TABLE, true, token, &entry.permissions, &entry.data),
    )
    .await
    .context("permission store")?;
    Ok(())
}

/// The copy of the entry kept during a start: `remote-desktop-token.pending`.
pub fn pending_file(token_file: &Path) -> PathBuf {
    let mut name = token_file.file_name().unwrap_or_default().to_os_string();
    name.push(".pending");
    token_file.with_file_name(name)
}

fn ctxt() -> Ctxt {
    Ctxt::new_dbus(zvariant::LE, 0)
}

fn encode(token: &str, entry: &Entry) -> Result<Vec<u8>> {
    let data = zvariant::to_bytes(ctxt(), &(token, &entry.permissions, &entry.data))?;
    Ok(data.bytes().to_vec())
}

fn decode(bytes: &[u8]) -> Result<(String, Entry)> {
    let data = zvariant::serialized::Data::new(bytes, ctxt());
    let ((token, permissions, data), _): (RawEntry, _) = data.deserialize()?;
    Ok((token, Entry { permissions, data }))
}

/// Keeps a copy of `token`'s entry until [`forget_pending`].
pub fn keep_pending(token_file: &Path, token: &str, entry: &Entry) -> Result<()> {
    crate::write_private_bytes(&pending_file(token_file), &encode(token, entry)?)?;
    Ok(())
}

/// The copy kept by a start that did not finish, if it is `token`'s.
pub fn pending(token_file: &Path, token: &str) -> Option<Entry> {
    let bytes = std::fs::read(pending_file(token_file)).ok()?;
    match decode(&bytes) {
        Ok((kept, entry)) if kept == token => Some(entry),
        _ => None,
    }
}

pub fn forget_pending(token_file: &Path) {
    let _ = std::fs::remove_file(pending_file(token_file));
}

/// What to do before a start with the saved token.
#[derive(Debug, PartialEq)]
pub enum Before {
    /// The entry is there: start with the token, keeping this copy.
    Restore(Entry),
    /// Missing, but this program's own interrupted start took it out: write it
    /// back from the copy, then start with the token.
    Repair(Entry),
    /// Missing and not lost here (revoked by the person, or otherwise): drop the
    /// token, ask again.
    Lost,
}

/// Decides from the store's entry (`None`: missing) and the copy of an
/// interrupted start.
pub fn before(found: Option<Entry>, pending: Option<Entry>) -> Before {
    match (found, pending) {
        (Some(entry), _) => Before::Restore(entry),
        (None, Some(entry)) => Before::Repair(entry),
        (None, None) => Before::Lost,
    }
}

/// After a start with the token failed: the portal took the entry out when it
/// received the token; written back if it is missing. True if it was missing and
/// is there again (the start was cut short: worth trying again).
pub async fn after_failure(bus: &Connection, token: &str, entry: &Entry) -> Result<bool> {
    if lookup(bus, token).await?.is_some() {
        return Ok(false);
    }
    put_back(bus, token, &entry.try_clone()?).await?;
    Ok(lookup(bus, token).await?.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zvariant::{Structure, StructureBuilder, Value};

    /// As xdg-desktop-portal-kde 6.6 writes it (read from Kubuntu 26.04's store).
    fn kde_entry() -> Entry {
        let payload: Vec<u8> = [
            0, 0, 0, 3, 0, 0, 0, 32, 0, 99, 0, 108, 0, 105, 0, 112, 0, 98, 0, 111, 0, 97, 0, 114, 0, 100, 0,
            69, 0, 110, 0, 97, 0, 98, 0, 108, 0, 101, 0, 100, 0, 0, 0, 1, 0, 0, 0, 0, 0, 14, 0, 100, 0, 101,
            0, 118, 0, 105, 0, 99, 0, 101, 0, 115, 0, 0, 0, 3, 0, 0, 0, 0, 3, 0, 0, 0, 36, 0, 115, 0, 99, 0,
            114, 0, 101, 0, 101, 0, 110, 0, 83, 0, 104, 0, 97, 0, 114, 0, 101, 0, 69, 0, 110, 0, 97, 0, 98,
            0, 108, 0, 101, 0, 100, 0, 0, 0, 1, 0, 1,
        ]
        .to_vec();
        assert_eq!(payload.len(), 119);
        let data: Structure = StructureBuilder::new()
            .add_field("KDE".to_string())
            .add_field(1u32)
            .append_field(Value::Value(Box::new(Value::from(payload))))
            .build()
            .unwrap();
        Entry {
            permissions: HashMap::from([(String::new(), vec!["yes".to_string()])]),
            data: OwnedValue::try_from(Value::Structure(data)).unwrap(),
        }
    }

    #[test]
    fn kde_desktops() {
        assert!(is_kde_desktop("KDE"));
        assert!(is_kde_desktop("ubuntu:KDE"));
        assert!(!is_kde_desktop("ubuntu:GNOME"));
        assert!(!is_kde_desktop(""));
        assert!(!is_kde_desktop("X-Cinnamon"));
    }

    #[test]
    fn pending_copy_round_trip() {
        let entry = kde_entry();
        let bytes = encode("ec5f5585-78de-4f57-b5b8-8ab82b4eac3d", &entry).unwrap();
        let (token, back) = decode(&bytes).unwrap();
        assert_eq!(token, "ec5f5585-78de-4f57-b5b8-8ab82b4eac3d");
        assert_eq!(back, entry);
        assert_eq!(back.data.value_signature(), "(suv)");
    }

    #[test]
    fn pending_copy_only_for_its_token() {
        let dir = std::env::temp_dir().join(format!("nuvira-portal-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let token_file = dir.join("remote-desktop-token");
        assert_eq!(pending_file(&token_file), dir.join("remote-desktop-token.pending"));
        keep_pending(&token_file, "a", &kde_entry()).unwrap();
        assert_eq!(pending(&token_file, "a"), Some(kde_entry()));
        assert_eq!(pending(&token_file, "b"), None);
        forget_pending(&token_file);
        assert_eq!(pending(&token_file, "a"), None);
        std::fs::write(pending_file(&token_file), b"garbage").unwrap();
        assert_eq!(pending(&token_file, "a"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decisions() {
        assert_eq!(before(Some(kde_entry()), None), Before::Restore(kde_entry()));
        assert_eq!(before(Some(kde_entry()), Some(kde_entry())), Before::Restore(kde_entry()));
        assert_eq!(before(None, Some(kde_entry())), Before::Repair(kde_entry()));
        // Never made up: revoked by the person, or lost by an earlier version.
        assert_eq!(before(None, None), Before::Lost);
    }
}
