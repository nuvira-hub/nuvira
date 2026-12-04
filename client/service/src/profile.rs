//! Customisation from a profile of a NuviraHub Pro server: the PCs installed with
//! the MSI package and `PROFILE=<code>` (Linux: `nuvira service deploy --profile`),
//! or given the "Customised installer profile" policy, ask their server for that profile's customisation (logo, colours,
//! contacts, language) and keep it next to the program, where the app reads it
//! (`branding::installed_path`), as for a customised program. The request goes on
//! the signalling connection, whose server certificate is checked as the agent's.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use nuvira_proto::v1::{GetBranding, api_request, api_response};
use tracing::{info, warn};

/// The server to ask, as the agent's settings name it.
#[derive(Debug, Clone)]
pub struct Target {
    pub server: String,
    pub server_key: Option<String>,
    pub server_ws: Option<String>,
    /// auto, udp or websocket.
    pub transport: String,
    /// The installation's profile (the policy's wins).
    pub profile: Option<String>,
    /// Where its own key is kept.
    pub data_dir: std::path::PathBuf,
}

#[cfg(windows)]
impl From<&crate::config::ServiceConfig> for Target {
    fn from(service: &crate::config::ServiceConfig) -> Self {
        Self {
            server: service.server.clone(),
            server_key: service.server_key.clone(),
            server_ws: service.server_ws.clone(),
            transport: service.transport.clone(),
            profile: service.profile.clone(),
            data_dir: crate::config::data_dir(),
        }
    }
}

/// A profile changed on the server reaches the PCs within a day.
const REFRESH: Duration = Duration::from_secs(24 * 3600);
const RETRY: Duration = Duration::from_secs(10 * 60);

/// The profile in force: the policy's, otherwise the installation's
/// ([`crate::policy::OnRemoval::Local`]).
pub fn current(installed: Option<&str>) -> Option<String> {
    crate::policy::in_force(&crate::policy::read().profile, &installed.map(str::to_string))
}

/// Keeps the customisation of the profile up to date, in a thread of the service.
pub fn spawn(stop: &'static AtomicBool, service: Target) {
    let _ = std::thread::Builder::new().name("profile".into()).spawn(move || {
        let mut next = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            if Instant::now() >= next {
                next = match current(service.profile.as_deref()) {
                    None => {
                        let installed = crate::branding::installed_path();
                        match no_profile(&installed) {
                            Ok(Some(profile)) => {
                                info!("no profile in force any more: customisation of profile {profile} taken away")
                            }
                            Ok(None) => {}
                            Err(e) => warn!("customisation of the last profile not taken away: {e:#}"),
                        }
                        Instant::now() + REFRESH
                    }
                    Some(profile) => match fetch(&service, &profile) {
                        Ok(()) => Instant::now() + REFRESH,
                        Err(e) => {
                            warn!("customisation of profile {profile} not received: {e:#}");
                            Instant::now() + RETRY
                        }
                    },
                };
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    });
}

fn fetch(service: &Target, profile: &str) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let doc = runtime.block_on(ask(service, profile))?;
    // The app checks every field again; here only that it is a customisation.
    let value: serde_json::Value = serde_json::from_str(&doc).context("the answer is not a customisation")?;
    if !value.is_object() {
        bail!("the answer is not a customisation");
    }
    let path = crate::branding::installed_path();
    if save(&path, profile, &doc).with_context(|| format!("writing {}", path.display()))? {
        info!("customisation of profile {profile} saved: the app shows it from its next start");
    }
    Ok(())
}

/// The customisation of `profile` in `installed`, with the profile's code next to
/// it; the installation's own one (customised installer) is first put aside, to
/// come back without a profile ([`no_profile`]). True if something was written.
fn save(installed: &Path, profile: &str, doc: &str) -> std::io::Result<bool> {
    use crate::branding::{local_copy, profile_marker};
    let marker = profile_marker(installed);
    let marked = std::fs::read_to_string(&marker).ok();
    let same = std::fs::read_to_string(installed).ok().as_deref() == Some(doc);
    if same && marked.as_deref() == Some(profile) {
        return Ok(false);
    }
    // Not the customisation of a profile (none was marked, and it is not this one's):
    // the installation's own.
    if marked.is_none() && !same && installed.exists() {
        std::fs::rename(installed, local_copy(installed))?;
    }
    if !same {
        write_readable(installed, doc)?;
    }
    write_readable(&marker, profile)?;
    Ok(!same)
}

/// No profile in force (its policy taken away, and none of the installation's):
/// the last profile's customisation goes, the installation's own comes back. The
/// profile taken away, if there was one.
fn no_profile(installed: &Path) -> std::io::Result<Option<String>> {
    use crate::branding::{local_copy, profile_marker};
    let marker = profile_marker(installed);
    let Ok(profile) = std::fs::read_to_string(&marker) else { return Ok(None) };
    let local = local_copy(installed);
    if local.exists() {
        std::fs::rename(&local, installed)?;
    } else {
        match std::fs::remove_file(installed) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    std::fs::remove_file(&marker)?;
    Ok(Some(profile))
}

/// Readable by every user (the app reads it), replaced in one step.
fn write_readable(path: &Path, doc: &str) -> std::io::Result<()> {
    let mut partial = path.as_os_str().to_owned();
    partial.push(".new");
    let partial = std::path::PathBuf::from(partial);
    std::fs::write(&partial, doc)?;
    #[cfg(unix)]
    std::fs::set_permissions(&partial, std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
    std::fs::rename(&partial, path)
}

async fn ask(service: &Target, profile: &str) -> Result<String> {
    use nuvira_transport::api::ApiClient;

    let server_name = nuvira_transport::signal::server_or_public(&service.server).to_string();
    let server = nuvira_transport::resolve_addr(&server_name, nuvira_transport::signal::DEFAULT_PORT)?;
    let ws_url =
        service.server_ws.clone().unwrap_or_else(|| nuvira_transport::ws::default_url(&server_name, server));
    let fingerprint = service.server_key.as_deref().map(nuvira_transport::parse_fingerprint).transpose()?;
    let mode = match service.transport.as_str() {
        "udp" => nuvira_transport::signal::TransportMode::Udp,
        "websocket" => nuvira_transport::signal::TransportMode::WebSocket,
        _ => nuvira_transport::signal::TransportMode::Auto,
    };
    // Its own identity: with the agent's the server would take it for the agent.
    let identity = nuvira_transport::identity::Identity::load_or_create(&service.data_dir.join("profile.key"))?;
    let name = nuvira_transport::device_name();
    let client = tokio::time::timeout(
        Duration::from_secs(30),
        ApiClient::connect_pinned(&server_name, server, &ws_url, mode, &identity, &name, fingerprint),
    )
    .await
    .context("the server does not answer")??;
    let call = api_request::Call::GetBranding(GetBranding { profile: profile.to_string() });
    match client.call(call).await? {
        Some(api_response::Result::Branding(branding)) => Ok(branding.doc),
        _ => bail!("unexpected answer"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::branding::{local_copy, profile_marker, save_installed};

    fn folder(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("nuvira-profile-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn read(path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    /// The profile's policy taken away brings back the customisation of the
    /// installation (customised installer).
    #[test]
    fn the_installations_own_customisation_comes_back() {
        let dir = folder("own");
        let installed = dir.join("branding.json");
        save_installed(&installed, b"own").unwrap();
        assert!(save(&installed, "p1", "profile 1").unwrap());
        assert_eq!(read(&installed).as_deref(), Some("profile 1"));
        assert_eq!(read(&local_copy(&installed)).as_deref(), Some("own"));
        assert_eq!(read(&profile_marker(&installed)).as_deref(), Some("p1"));
        // The same again: nothing written.
        assert!(!save(&installed, "p1", "profile 1").unwrap());
        // Another profile: the installation's own stays aside.
        assert!(save(&installed, "p2", "profile 2").unwrap());
        assert_eq!(read(&local_copy(&installed)).as_deref(), Some("own"));
        // An update of the customised program while a profile is in force: aside.
        save_installed(&installed, b"own, newer").unwrap();
        assert_eq!(read(&installed).as_deref(), Some("profile 2"));
        // No profile any more.
        assert_eq!(no_profile(&installed).unwrap().as_deref(), Some("p2"));
        assert_eq!(read(&installed).as_deref(), Some("own, newer"));
        assert!(!local_copy(&installed).exists() && !profile_marker(&installed).exists());
        // Nothing more to do; an update now goes in place.
        assert_eq!(no_profile(&installed).unwrap(), None);
        save_installed(&installed, b"own, 3").unwrap();
        assert_eq!(read(&installed).as_deref(), Some("own, 3"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Without a customisation of its own, the profile's goes away with it.
    #[test]
    fn without_one_of_its_own_the_customisation_goes() {
        let dir = folder("none");
        let installed = dir.join("branding.json");
        assert_eq!(no_profile(&installed).unwrap(), None);
        assert!(save(&installed, "p1", "profile 1").unwrap());
        assert!(!local_copy(&installed).exists());
        assert_eq!(no_profile(&installed).unwrap().as_deref(), Some("p1"));
        assert!(!installed.exists() && !profile_marker(&installed).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Saved by an earlier version (no code next to it) and the same as the
    /// profile's: it is the profile's, not the installation's own.
    #[test]
    fn a_profiles_customisation_of_an_earlier_version() {
        let dir = folder("earlier");
        let installed = dir.join("branding.json");
        std::fs::write(&installed, "profile 1").unwrap();
        assert!(!save(&installed, "p1", "profile 1").unwrap());
        assert!(!local_copy(&installed).exists());
        assert_eq!(read(&profile_marker(&installed)).as_deref(), Some("p1"));
        assert_eq!(no_profile(&installed).unwrap().as_deref(), Some("p1"));
        assert!(!installed.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
