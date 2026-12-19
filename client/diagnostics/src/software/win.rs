//! Windows: the Uninstall keys of the registry as "Apps & features" shows
//! them (64-bit and 32-bit views of HKLM, the loaded user hives of HKU; never
//! `Win32_Product`, never a hive loaded from NTUSER.DAT) and the Store/MSIX
//! packages (PackageManager, once a day: slow).

use nuvira_proto::v1::SoftwareItem;

/// What an Uninstall key says, as read (the filters are in [`item`]).
#[derive(Debug, Default, Clone)]
pub(crate) struct Entry {
    pub key: String,
    pub display_name: String,
    pub version: String,
    pub publisher: String,
    /// "YYYYMMDD" (other forms are ignored).
    pub install_date: String,
    pub system_component: u32,
    pub parent_key_name: bool,
    pub release_type: String,
    /// KB.
    pub estimated_size: u32,
    /// Unix seconds of the key's last write.
    pub last_write: i64,
    /// "machine" or "user".
    pub scope: &'static str,
}

/// The entry as "Apps & features" lists it, or None for what it hides:
/// nameless, system components, updates of another entry (ParentKeyName,
/// ReleaseType, KB keys).
pub(crate) fn item(e: Entry) -> Option<SoftwareItem> {
    let name = e.display_name.trim();
    if name.is_empty() || e.system_component == 1 || e.parent_key_name {
        return None;
    }
    if matches!(e.release_type.trim(), "Update" | "Hotfix" | "Security Update" | "Service Pack") {
        return None;
    }
    if is_kb(&e.key) {
        return None;
    }
    Some(SoftwareItem {
        name: name.to_string(),
        version: e.version.trim().to_string(),
        publisher: e.publisher.trim().to_string(),
        installed: install_date(&e.install_date).unwrap_or(e.last_write.max(0)),
        size: u64::from(e.estimated_size) * 1024,
        scope: e.scope.into(),
        source: "registry".into(),
        id: e.key,
        user_facing: true,
    })
}

/// "KB" and digits (an update's key).
fn is_kb(key: &str) -> bool {
    let k = key.as_bytes();
    k.len() > 2 && k[..2].eq_ignore_ascii_case(b"KB") && k[2..].iter().all(u8::is_ascii_digit)
}

/// "YYYYMMDD" to unix seconds.
fn install_date(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() != 8 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    super::date_unix(s[..4].parse().ok()?, s[4..6].parse().ok()?, s[6..].parse().ok()?)
}

/// Unix seconds of a FILETIME (100 ns since 1601), 0 before 1970.
#[cfg(windows)]
fn filetime_unix(t: i64) -> i64 {
    (t / 10_000_000 - 11_644_473_600).max(0)
}

#[cfg(windows)]
pub fn list() -> Vec<SoftwareItem> {
    let started = std::time::Instant::now();
    let mut entries = registry::entries();
    let registry = entries.len();
    entries.extend(msix::cached());
    tracing::debug!(
        registry,
        msix = entries.len() - registry,
        ms = started.elapsed().as_millis() as u64,
        "diagnostics: windows software read"
    );
    entries
}

#[cfg(windows)]
mod registry {
    use super::{Entry, filetime_unix, item};
    use nuvira_proto::v1::SoftwareItem;
    use windows::Win32::Foundation::{ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, FILETIME};
    use windows::Win32::System::Registry::*;
    use windows::core::{HSTRING, PWSTR};

    const UNINSTALL: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";
    const USER_UNINSTALL: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";

    struct Key(HKEY);

    impl Drop for Key {
        fn drop(&mut self) {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }

    fn open(parent: HKEY, path: &str, access: REG_SAM_FLAGS) -> Option<Key> {
        let mut key = HKEY::default();
        let r = unsafe { RegOpenKeyExW(parent, &HSTRING::from(path), None, access, &mut key) };
        (r == ERROR_SUCCESS).then_some(Key(key))
    }

    /// The subkeys' names and last write times (unix seconds).
    fn subkeys(key: &Key) -> Vec<(String, i64)> {
        let mut out = Vec::new();
        let mut name = [0u16; 512];
        for index in 0.. {
            let mut len = name.len() as u32;
            let mut time = FILETIME::default();
            let r = unsafe {
                RegEnumKeyExW(
                    key.0,
                    index,
                    Some(PWSTR(name.as_mut_ptr())),
                    &mut len,
                    None,
                    None,
                    None,
                    Some(&mut time),
                )
            };
            if r == ERROR_NO_MORE_ITEMS {
                break;
            }
            if r != ERROR_SUCCESS {
                // A name longer than 512 characters: not an uninstall entry.
                continue;
            }
            let t = (i64::from(time.dwHighDateTime) << 32) | i64::from(time.dwLowDateTime);
            out.push((String::from_utf16_lossy(&name[..len as usize]), filetime_unix(t)));
        }
        out
    }

    /// A value as raw bytes and type.
    fn value(key: &Key, name: &str) -> Option<(REG_VALUE_TYPE, Vec<u8>)> {
        let name = HSTRING::from(name);
        let (mut kind, mut len) = (REG_VALUE_TYPE::default(), 0u32);
        let r = unsafe { RegQueryValueExW(key.0, &name, None, Some(&mut kind), None, Some(&mut len)) };
        if r != ERROR_SUCCESS || len > 64 * 1024 {
            return None;
        }
        let mut data = vec![0u8; len as usize + 2];
        let mut len = data.len() as u32;
        let r = unsafe {
            RegQueryValueExW(key.0, &name, None, Some(&mut kind), Some(data.as_mut_ptr()), Some(&mut len))
        };
        if r != ERROR_SUCCESS {
            return None;
        }
        data.truncate(len as usize);
        Some((kind, data))
    }

    fn string(key: &Key, name: &str) -> String {
        match value(key, name) {
            Some((REG_SZ | REG_EXPAND_SZ, data)) => {
                let wide: Vec<u16> = data.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
                let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
                String::from_utf16_lossy(&wide[..end])
            }
            // Some installers write numbers (e.g. a version) as DWORD.
            Some((REG_DWORD, data)) if data.len() >= 4 => {
                u32::from_le_bytes([data[0], data[1], data[2], data[3]]).to_string()
            }
            _ => String::new(),
        }
    }

    fn dword(key: &Key, name: &str) -> u32 {
        match value(key, name) {
            Some((REG_DWORD, data)) if data.len() >= 4 => {
                u32::from_le_bytes([data[0], data[1], data[2], data[3]])
            }
            Some((REG_SZ, _)) => string(key, name).trim().parse().unwrap_or(0),
            _ => 0,
        }
    }

    fn read(parent: &Key, name: &str, last_write: i64, scope: &'static str) -> Option<Entry> {
        let key = open(parent.0, name, KEY_READ)?;
        Some(Entry {
            key: name.to_string(),
            display_name: string(&key, "DisplayName"),
            version: string(&key, "DisplayVersion"),
            publisher: string(&key, "Publisher"),
            install_date: string(&key, "InstallDate"),
            system_component: dword(&key, "SystemComponent"),
            parent_key_name: !string(&key, "ParentKeyName").trim().is_empty(),
            release_type: string(&key, "ReleaseType"),
            estimated_size: dword(&key, "EstimatedSize"),
            last_write,
            scope,
        })
    }

    fn from(root: HKEY, path: &str, access: REG_SAM_FLAGS, scope: &'static str, out: &mut Vec<SoftwareItem>) {
        let Some(key) = open(root, path, KEY_READ | access) else { return };
        for (name, last_write) in subkeys(&key) {
            if let Some(i) = read(&key, &name, last_write, scope).and_then(item) {
                out.push(i);
            }
        }
    }

    pub fn entries() -> Vec<SoftwareItem> {
        let mut out = Vec::new();
        from(HKEY_LOCAL_MACHINE, UNINSTALL, KEY_WOW64_64KEY, "machine", &mut out);
        from(HKEY_LOCAL_MACHINE, UNINSTALL, KEY_WOW64_32KEY, "machine", &mut out);
        // The hives loaded now (signed-in users, and the agent's own): a
        // profile of someone not signed in is not loaded, and not read.
        if let Some(users) = open(HKEY_USERS, "", KEY_READ) {
            for (sid, _) in subkeys(&users) {
                if sid.starts_with("S-1-5-21-") && !sid.ends_with("_Classes") {
                    from(users.0, &format!(r"{sid}\{USER_UNINSTALL}"), REG_SAM_FLAGS(0), "user", &mut out);
                }
            }
        }
        out
    }
}

#[cfg(windows)]
mod msix {
    use nuvira_proto::v1::SoftwareItem;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use windows::ApplicationModel::{Package, PackageSignatureKind};
    use windows::Management::Deployment::PackageManager;
    use windows::core::HSTRING;

    /// How long a list of packages is kept.
    const KEEP: Duration = Duration::from_secs(24 * 3600);

    static CACHE: Mutex<Option<(Instant, Vec<SoftwareItem>)>> = Mutex::new(None);

    /// The packages, read again once a day.
    pub fn cached() -> Vec<SoftwareItem> {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((when, list)) = cache.as_ref()
            && when.elapsed() < KEEP
        {
            return list.clone();
        }
        let started = Instant::now();
        match read() {
            Ok(list) => {
                tracing::debug!(
                    count = list.len(),
                    ms = started.elapsed().as_millis() as u64,
                    "diagnostics: packages read"
                );
                *cache = Some((Instant::now(), list.clone()));
                list
            }
            Err(e) => {
                // Tried again next time: an error is not kept for a day.
                tracing::debug!(error = %e, "diagnostics: packages not read");
                Vec::new()
            }
        }
    }

    fn read() -> windows::core::Result<Vec<SoftwareItem>> {
        // WinRT on this thread without COM initialised: the apartment must
        // outlive the read (see `keep_mta`).
        crate::timed::keep_mta();
        let manager = PackageManager::new()?;
        // Every user's (needs an administrator: the Windows service), else
        // the agent's own user's.
        let packages = match manager.FindPackages() {
            Ok(p) => p,
            Err(_) => manager.FindPackagesByUserSecurityId(&HSTRING::new())?,
        };
        let mut out = Vec::new();
        for p in packages {
            if let Some(i) = item(&p) {
                out.push(i);
            }
        }
        Ok(out)
    }

    /// An app of the Store or an MSIX: not a framework, resource, bundle nor
    /// a part of Windows.
    fn item(p: &Package) -> Option<SoftwareItem> {
        if p.IsFramework().unwrap_or(true)
            || p.IsResourcePackage().unwrap_or(true)
            || p.IsBundle().unwrap_or(true)
            || p.SignatureKind().map_or(true, |k| k == PackageSignatureKind::System)
        {
            return None;
        }
        let id = p.Id().ok()?;
        let mut name = p.DisplayName().map(|s| s.to_string()).unwrap_or_default();
        if name.trim().is_empty() || name.starts_with("ms-resource:") {
            name = id.Name().ok()?.to_string();
        }
        let version = id
            .Version()
            .map(|v| format!("{}.{}.{}.{}", v.Major, v.Minor, v.Build, v.Revision))
            .unwrap_or_default();
        let publisher = p.PublisherDisplayName().map(|s| s.to_string()).unwrap_or_default();
        let installed = p.InstalledDate().map_or(0, |d| super::filetime_unix(d.UniversalTime));
        let family = id.FamilyName().map(|s| s.to_string()).unwrap_or_default();
        Some(SoftwareItem {
            name,
            version,
            publisher: if publisher.starts_with("ms-resource:") { String::new() } else { publisher },
            installed,
            size: 0,
            scope: "user".into(),
            source: "msix".into(),
            id: family,
            user_facing: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(key: &str, name: &str) -> Entry {
        Entry {
            key: key.into(),
            display_name: name.into(),
            version: " 1.2.3 ".into(),
            publisher: "Pub".into(),
            install_date: "20240229".into(),
            estimated_size: 2048,
            last_write: 1_600_000_000,
            scope: "machine",
            ..Default::default()
        }
    }

    #[test]
    fn filters_as_apps_and_features() {
        let i = item(entry("{GUID}", "Program")).unwrap();
        assert_eq!((i.name.as_str(), i.version.as_str(), i.publisher.as_str()), ("Program", "1.2.3", "Pub"));
        assert_eq!((i.installed, i.size), (1_709_164_800, 2048 * 1024));
        assert_eq!((i.source.as_str(), i.id.as_str(), i.scope.as_str()), ("registry", "{GUID}", "machine"));
        assert!(i.user_facing);

        assert!(item(entry("x", "  ")).is_none());
        assert!(item(Entry { system_component: 1, ..entry("x", "Hidden") }).is_none());
        assert!(item(Entry { parent_key_name: true, ..entry("x", "Child") }).is_none());
        for kind in ["Update", "Hotfix", "Security Update"] {
            assert!(item(Entry { release_type: kind.into(), ..entry("x", "Patch") }).is_none());
        }
        assert!(item(entry("KB5034441", "Update for Windows")).is_none());
        assert!(item(entry("kb123", "Update")).is_none());
        assert!(item(entry("KBX", "Not a KB")).is_some());
        assert!(
            item(Entry { system_component: 0, release_type: "Application".into(), ..entry("x", "App") })
                .is_some()
        );

        // No date or another form: the key's last write.
        let i = item(Entry { install_date: "2024-02-29".into(), ..entry("x", "P") }).unwrap();
        assert_eq!(i.installed, 1_600_000_000);
        let i = item(Entry { install_date: String::new(), last_write: -5, ..entry("x", "P") }).unwrap();
        assert_eq!(i.installed, 0);
    }
}
