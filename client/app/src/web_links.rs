//! Web addresses that come from a server, opened in the browser. The system opens
//! anything it is given, also a program or a file of the network: only web addresses
//! get there, the ones it was told to open and nothing else.

use nuvira_i18n::t;
use nuvira_transport::signal::{PUBLIC_SERVER, known_server, server_or_public};
use tauri::AppHandle;
use tauri_plugin_opener::OpenerExt;
use tracing::warn;

/// Opens an `https` address received from a server.
pub(crate) fn open(app: &AppHandle, address: &str) -> Result<(), String> {
    open_checked(app, address, false)
}

/// Opens the sign-in page received from `server`: also `http` when the server is the
/// person's own (a test, a company network without certificates), never NuviraHub's.
pub(crate) fn open_sign_in(app: &AppHandle, address: &str, server: &str) -> Result<(), String> {
    open_checked(app, address, own_server(server))
}

fn own_server(server: &str) -> bool {
    known_server::key(server_or_public(server)) != known_server::key(PUBLIC_SERVER)
}

fn open_checked(app: &AppHandle, address: &str, http: bool) -> Result<(), String> {
    let Some(address) = web_address(address, http) else {
        warn!(address = %address.chars().take(200).collect::<String>(), "address of the server not opened");
        return Err(t("err.address_refused"));
    };
    app.opener().open_url(address, None::<&str>).map_err(|e| e.to_string())
}

/// `address` as the browser gets it (parsed and written again), if it is a web one:
/// `https`, or also `http`.
fn web_address(address: &str, http: bool) -> Option<String> {
    let parsed = url::Url::parse(address).ok()?;
    let scheme = parsed.scheme() == "https" || http && parsed.scheme() == "http";
    (scheme && parsed.host_str().is_some_and(|h| !h.is_empty())).then(|| parsed.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_addresses_are_opened() {
        let page = "https://id.example.com/auth?client_id=nuvira&state=a%2Fb&redirect_uri=https%3A%2F%2Fs%2Fcb";
        assert_eq!(web_address(page, false).as_deref(), Some(page));
        assert_eq!(web_address("https://t.me/NuviraBot?start=abc", false).as_deref(), Some("https://t.me/NuviraBot?start=abc"));
        for refused in [
            "file:///C:/Windows/System32/calc.exe",
            "\\\\server\\share\\x.exe",
            "C:\\Windows\\System32\\calc.exe",
            "calc.exe",
            "ms-msdt:/id",
            "search-ms:query=x",
            "nuvirahub://connect/123456789",
            "javascript:alert(1)",
            "https://",
            "",
        ] {
            assert_eq!(web_address(refused, true), None, "{refused}");
        }
        assert_eq!(web_address("http://sso.lan:8080/realms/x", false), None);
        assert_eq!(web_address("http://sso.lan:8080/realms/x", true).as_deref(), Some("http://sso.lan:8080/realms/x"));
        // Nothing the system could take for the end of the address or an option.
        assert_eq!(web_address("https://a.example/x\" /y", false).as_deref(), Some("https://a.example/x%22%20/y"));
    }

    #[test]
    fn http_only_from_a_server_of_ones_own() {
        assert!(own_server("nas.lan") && own_server("192.168.1.5:21116"));
        assert!(!own_server("") && !own_server(PUBLIC_SERVER));
        assert!(!own_server(&format!("{}:21116", PUBLIC_SERVER.to_uppercase())));
    }
}
