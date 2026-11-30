//! Windows: processes (end, may end), services (SCM), logs (Event Log).

pub mod logs;
pub mod process;
pub mod services;

use crate::{Error, common};

/// The "@system.*" error of a Windows API error.
pub fn error(e: &windows::core::Error) -> Error {
    use windows::Win32::Foundation::*;
    let code = e.code();
    if code == ERROR_ACCESS_DENIED.to_hresult() || code == E_ACCESSDENIED {
        common::denied()
    } else if code == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult()
        || code == ERROR_INVALID_PARAMETER.to_hresult()
        || code == ERROR_EVT_CHANNEL_NOT_FOUND.to_hresult()
    {
        common::not_found()
    } else {
        common::failed(e.message().trim_end())
    }
}

/// A NUL-terminated wide string as a String.
///
/// # Safety
/// `p` is null or points to a NUL-terminated UTF-16 string.
pub unsafe fn wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { windows::core::PCWSTR(p).to_string() }.unwrap_or_default()
}
