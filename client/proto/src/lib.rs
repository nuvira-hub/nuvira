//! NuviraHub protocol messages (generated from `proto/`) and framing.
//!
//! This crate depends on neither the operating system nor the network: it must
//! also build for `wasm32-unknown-unknown` (decision D9).

// Generated code: message sizes are the protocol's, not something to box by hand.
#[allow(clippy::large_enum_variant)]
pub mod v1 {
    include!(concat!(env!("OUT_DIR"), "/nuvira.v1.rs"));
}

pub mod framing;

/// Session protocol version spoken by this build.
pub const PROTOCOL_VERSION: u32 = v1::ProtocolVersion::ConfirmationPending as u32;

/// Oldest version still accepted: newer messages are sent only to whoever knows them.
pub const MIN_PROTOCOL_VERSION: u32 = v1::ProtocolVersion::ProtocolVersion0 as u32;

/// System clock in microseconds since 1970, used for message timestamps.
#[cfg(not(target_arch = "wasm32"))]
pub fn now_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// A saved credential (S6) is never printed whole, whoever formats it (a log
/// line, a panic, the Debug of a `ServerMessage`): the user name and the
/// password are left out.
impl core::fmt::Debug for v1::Credential {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Credential")
            .field("session_id", &self.session_id)
            .field("request_id", &self.request_id)
            .field("name", &self.name)
            .field("user", &"<redacted>")
            .field("password", &"<redacted>")
            .field("with_user", &self.with_user)
            .field("enter", &self.enter)
            .field("expires", &self.expires)
            .field("account", &self.account)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::v1;

    /// Neither the user name nor the password of a saved credential appear in
    /// its Debug, nor in that of the message that carries it.
    #[test]
    fn credential_debug_hides_the_secrets() {
        let credential = v1::Credential {
            session_id: "s1".into(),
            request_id: "r1".into(),
            name: "Studio – local admin".into(),
            user: "secret-user-name".into(),
            password: "Secret-Pa55word".into(),
            with_user: true,
            enter: true,
            expires: 1_800_000_000,
            account: "Tech".into(),
        };
        let message =
            v1::ServerMessage { msg: Some(v1::server_message::Msg::Credential(credential.clone())) };
        for text in [format!("{credential:?}"), format!("{credential:#?}"), format!("{message:?}")] {
            assert!(!text.contains("secret-user-name") && !text.contains("Secret-Pa55word"), "{text}");
            assert!(text.contains("r1") && text.contains("Studio") && text.contains("<redacted>"), "{text}");
        }
    }
}
