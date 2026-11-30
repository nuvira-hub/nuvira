//! Windows Update Agent (COM): an offline search (`Online = false`) lists the
//! updates found by Windows' own last scan; nothing is searched online nor
//! downloaded. <https://learn.microsoft.com/windows/win32/wua_sdk/searching--downloading--and-installing-updates>

use nuvira_proto::v1::Updates;
use windows::Win32::Foundation::VARIANT_FALSE;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::System::Registry::{HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RegCloseKey, RegOpenKeyExW};
use windows::Win32::System::UpdateAgent::{
    AutomaticUpdates, IAutomaticUpdates2, ISystemInformation, IUpdate, IUpdateSearcher, IUpdateSession,
    SystemInformation, UpdateSession, orcSucceeded, orcSucceededWithErrors, uoInstallation,
};
use windows::Win32::System::Variant::{VARIANT, VT_DATE};
use windows::core::{BSTR, HSTRING};

use crate::timed::ole_date_to_unix;

/// Category "Security Updates".
const SECURITY_CATEGORY: &str = "0fa1201d-4330-4fa8-8ae9-b877473b6441";

pub(super) fn read() -> Updates {
    let _com = crate::timed::Com::init();
    let mut u = Updates { source: "wua".into(), ..Default::default() };
    let searcher = match searcher() {
        Ok(s) => s,
        Err(e) => {
            return Updates { error: format!("Windows Update Agent: {e}"), ..Default::default() };
        }
    };
    let started = std::time::Instant::now();
    let found = pending(&searcher);
    tracing::debug!("diagnostics: Windows Update offline search in {} ms", started.elapsed().as_millis());
    match found {
        Ok((security, important, sec_titles, other_titles, total)) => {
            u.pending = total;
            u.security = security;
            u.important = important;
            u.titles = super::titles(sec_titles, other_titles);
        }
        Err(e) => {
            return Updates { error: format!("Windows Update search: {e}"), ..Default::default() };
        }
    }
    let (last_check, last_install) = automatic_results();
    u.last_check = last_check;
    u.last_install = last_install.max(history_last_install(&searcher));
    u.reboot_required = reboot_required().into();
    u
}

fn searcher() -> windows::core::Result<IUpdateSearcher> {
    unsafe {
        let session: IUpdateSession = CoCreateInstance(&UpdateSession, None, CLSCTX_ALL)?;
        let _ = session.SetClientApplicationID(&BSTR::from("NuviraHub"));
        let searcher = session.CreateUpdateSearcher()?;
        searcher.SetOnline(VARIANT_FALSE)?;
        Ok(searcher)
    }
}

type Pending = (u32, u32, Vec<String>, Vec<String>, u32);

fn pending(searcher: &IUpdateSearcher) -> Result<Pending, String> {
    unsafe {
        let result =
            searcher.Search(&BSTR::from("IsInstalled=0 and IsHidden=0")).map_err(|e| e.to_string())?;
        let code = result.ResultCode().map_err(|e| e.to_string())?;
        if code != orcSucceeded && code != orcSucceededWithErrors {
            return Err(format!("result code {}", code.0));
        }
        let list = result.Updates().map_err(|e| e.to_string())?;
        let count = list.Count().map_err(|e| e.to_string())?;
        let (mut security, mut important) = (0u32, 0u32);
        let (mut sec_titles, mut other_titles) = (Vec::new(), Vec::new());
        for i in 0..count {
            let Ok(update) = list.get_Item(i) else { continue };
            let title = update.Title().map(|t| t.to_string()).unwrap_or_default();
            if is_security(&update) {
                security += 1;
                sec_titles.push(title);
            } else {
                other_titles.push(title);
            }
            if update.AutoSelectOnWebSites().is_ok_and(|b| b.as_bool()) {
                important += 1;
            }
        }
        Ok((security, important, sec_titles, other_titles, count.max(0) as u32))
    }
}

fn is_security(update: &IUpdate) -> bool {
    unsafe {
        let Ok(cats) = update.Categories() else { return false };
        let n = cats.Count().unwrap_or(0);
        (0..n).any(|i| {
            cats.get_Item(i)
                .and_then(|c| c.CategoryID())
                .is_ok_and(|id| id.to_string().eq_ignore_ascii_case(SECURITY_CATEGORY))
        })
    }
}

fn date(v: windows::core::Result<VARIANT>) -> i64 {
    match v {
        Ok(v) if v.vt() == VT_DATE => ole_date_to_unix(unsafe { v.Anonymous.Anonymous.Anonymous.date }),
        _ => 0,
    }
}

/// Last successful search and installation of Automatic Updates.
fn automatic_results() -> (i64, i64) {
    unsafe {
        let Ok(au) = CoCreateInstance::<_, IAutomaticUpdates2>(&AutomaticUpdates, None, CLSCTX_ALL) else {
            return (0, 0);
        };
        let Ok(results) = au.Results() else { return (0, 0) };
        (date(results.LastSearchSuccessDate()), date(results.LastInstallationSuccessDate()))
    }
}

/// The newest succeeded installation in the update history (the last 50).
fn history_last_install(searcher: &IUpdateSearcher) -> i64 {
    unsafe {
        let total = searcher.GetTotalHistoryCount().unwrap_or(0);
        if total <= 0 {
            return 0;
        }
        let Ok(entries) = searcher.QueryHistory(0, total.min(50)) else { return 0 };
        let n = entries.Count().unwrap_or(0);
        (0..n)
            .filter_map(|i| entries.get_Item(i).ok())
            .filter(|e| e.Operation().is_ok_and(|o| o == uoInstallation))
            .filter(|e| e.ResultCode().is_ok_and(|c| c == orcSucceeded || c == orcSucceededWithErrors))
            .filter_map(|e| e.Date().ok())
            .map(ole_date_to_unix)
            .max()
            .unwrap_or(0)
    }
}

/// "yes" / "no": ISystemInformation (denied to normal users) or the flags
/// Windows Update and servicing leave in the registry.
fn reboot_required() -> &'static str {
    let wua = unsafe {
        CoCreateInstance::<_, ISystemInformation>(&SystemInformation, None, CLSCTX_ALL)
            .and_then(|s| s.RebootRequired())
            .map(|b| b.as_bool())
    };
    if let Err(e) = &wua {
        tracing::debug!("diagnostics: ISystemInformation.RebootRequired: {e}");
    }
    let registry =
        key_exists(r"SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired")
            || key_exists(
                r"SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending",
            );
    if wua.unwrap_or(false) || registry { "yes" } else { "no" }
}

fn key_exists(path: &str) -> bool {
    let mut key = HKEY::default();
    let ok = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, &HSTRING::from(path), Some(0), KEY_READ, &mut key) }
        .is_ok();
    if ok {
        unsafe {
            let _ = RegCloseKey(key);
        }
    }
    ok
}

#[cfg(test)]
mod tests {
    /// The real Windows Update state of this computer: never fails for lack
    /// of data, only for nonsense.
    #[test]
    fn real_updates() {
        let u = crate::updates(None, 1_800_000_000);
        if u.error.is_empty() {
            assert_eq!(u.source, "wua");
            assert!(u.security <= u.pending && u.important <= u.pending);
            assert!(u.titles.len() <= super::super::MAX_TITLES);
            assert!(u.titles.len() as u32 <= u.pending);
            assert!(u.reboot_required == "yes" || u.reboot_required == "no");
            assert!(u.last_check >= 0 && u.last_check < 1_800_000_000);
            assert_eq!(u.security_since, if u.security > 0 { 1_800_000_000 } else { 0 });
        } else {
            assert!(u.source.is_empty());
        }
    }
}
