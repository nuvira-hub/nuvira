//! A minimal WMI reader (COM `IWbemServices`): synchronous, forward-only
//! queries whose rows keep the selected properties as strings or numbers.
//! COM must be initialised on the calling thread ([`crate::timed::Com`]).

use std::collections::HashMap;

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoSetProxyBlanket, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_BSTR, VT_EMPTY, VT_NULL};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemLocator, IWbemServices, WBEM_FLAG_FORWARD_ONLY, WBEM_FLAG_RETURN_IMMEDIATELY,
    WBEM_INFINITE, WbemLocator,
};
use windows::core::{BSTR, HSTRING, PCWSTR};

/// RPC_C_AUTHN_WINNT / RPC_C_AUTHZ_NONE (Win32_System_Rpc, not worth a feature).
const AUTHN_WINNT: u32 = 10;
const AUTHZ_NONE: u32 = 0;

/// Impersonation on a proxy (each interface proxy has its own blanket):
/// without it WMI answers "access denied" to processes that did not call
/// CoInitializeSecurity. Used inside `unsafe`.
macro_rules! blanket {
    ($proxy:expr) => {
        CoSetProxyBlanket(
            $proxy,
            AUTHN_WINNT,
            AUTHZ_NONE,
            PCWSTR::null(),
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        )
        .map_err(|e| format!("WMI proxy security: {e}"))
    };
}

pub(crate) fn connect(namespace: &str) -> Result<IWbemServices, String> {
    unsafe {
        let locator: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| format!("WbemLocator: {e}"))?;
        let svc = locator
            .ConnectServer(
                &BSTR::from(namespace),
                &BSTR::new(),
                &BSTR::new(),
                &BSTR::new(),
                0,
                &BSTR::new(),
                None,
            )
            .map_err(|e| format!("WMI {namespace}: {e}"))?;
        blanket!(&svc)?;
        Ok(svc)
    }
}

/// One object of a query: the properties named in its SELECT.
pub(crate) struct Row(HashMap<String, Value>);

enum Value {
    Text(String),
    Number(u64),
}

impl Row {
    pub(crate) fn string(&self, name: &str) -> String {
        match self.0.get(name) {
            Some(Value::Text(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            None => String::new(),
        }
    }

    /// Numbers (WMI sends 64-bit integers as strings).
    pub(crate) fn u64(&self, name: &str) -> Option<u64> {
        match self.0.get(name)? {
            Value::Number(n) => Some(*n),
            Value::Text(s) => s.trim().parse().ok(),
        }
    }
}

pub(crate) fn query(svc: &IWbemServices, wql: &str) -> Result<Vec<Row>, String> {
    query_with(svc, wql, &selected(wql))
}

/// A query whose properties are not in a SELECT (ASSOCIATORS OF ...).
pub(crate) fn query_with(svc: &IWbemServices, wql: &str, names: &[String]) -> Result<Vec<Row>, String> {
    unsafe {
        let rows = svc
            .ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from(wql),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
            .map_err(|e| e.to_string())?;
        let _ = blanket!(&rows);
        let mut out = Vec::new();
        loop {
            let mut objs: [Option<IWbemClassObject>; 1] = [None];
            let mut got = 0u32;
            let hr = rows.Next(WBEM_INFINITE, &mut objs, &mut got);
            if hr.is_err() {
                return Err(windows::core::Error::from(hr).to_string());
            }
            let Some(obj) = objs[0].take().filter(|_| got == 1) else {
                break;
            };
            let mut row = HashMap::new();
            for name in names {
                let mut v = VARIANT::default();
                if obj.Get(&HSTRING::from(name.as_str()), 0, &mut v, None, None).is_ok()
                    && let Some(value) = value(&v)
                {
                    row.insert(name.clone(), value);
                }
            }
            out.push(Row(row));
        }
        Ok(out)
    }
}

fn value(v: &VARIANT) -> Option<Value> {
    let vt = v.vt();
    if vt == VT_EMPTY || vt == VT_NULL {
        return None;
    }
    if vt == VT_BSTR {
        let s = unsafe { &v.Anonymous.Anonymous.Anonymous.bstrVal };
        return Some(Value::Text(s.to_string()));
    }
    if vt == VT_BOOL {
        return bool::try_from(v).ok().map(|b| Value::Number(b as u64));
    }
    if let Ok(n) = u64::try_from(v) {
        return Some(Value::Number(n));
    }
    // Negative numbers (signed WMI types) are not used here.
    None
}

/// The property names of "SELECT a, b FROM c".
fn selected(wql: &str) -> Vec<String> {
    let upper = wql.to_ascii_uppercase();
    let (Some(s), Some(f)) = (upper.find("SELECT "), upper.find(" FROM ")) else {
        return Vec::new();
    };
    wql[s + 7..f].split(',').map(|n| n.trim().to_string()).filter(|n| !n.is_empty() && n != "*").collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_names() {
        assert_eq!(selected("SELECT DeviceId, Size FROM MSFT_PhysicalDisk"), vec!["DeviceId", "Size"]);
        assert_eq!(selected("SELECT A,\n B FROM C WHERE x=1"), vec!["A", "B"]);
        assert!(selected("bad").is_empty());
    }
}
