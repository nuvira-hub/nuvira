//! Who decides whether error reports are sent, and where.
//!
//! - The person, in the app's settings: [`Choice`] in `error-reports.json` of the
//!   data folder. Off by default (opt-in). The Windows setup and the MSI
//!   (`NUVIRA_ERROR_REPORTS=1`, `NUVIRA_ERROR_REPORTS_PROJECT=1`) write the
//!   service's copy; the app starts from it when the person has no file yet.
//! - The policies of the computer (Group Policy `ErrorReports` /
//!   `ErrorReportsProject`, Linux `policy.json`, macOS profile): `user`, `on`,
//!   `off`. Read through [`set_os_rules`] (the program that has the policies'
//!   reader gives it at start). Taken away, the person's choice holds again
//!   (`OnRemoval::Local`).
//! - The rules of a NuviraHub Pro server (`Policy.error_reports`,
//!   `Policy.error_reports_project`), below the computer's policies.
//!
//! Sending to the device's own server and sending to the NuviraHub developers
//! are two consents: the second only counts with the first, unless an
//! administrator turned it on by itself.

use std::path::Path;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

/// The person's choice, in the data folder.
pub const FILE: &str = "error-reports.json";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    /// Send error reports (to this device's server).
    #[serde(default)]
    pub send: bool,
    /// Also to the NuviraHub developers (the project's collector).
    #[serde(default)]
    pub project: bool,
    /// The question at the first start was answered (macOS, Linux).
    #[serde(default)]
    pub asked: bool,
    /// Random, to group the reports of one installation at the developers only;
    /// a new one each time sending is turned on again. One per computer: with a
    /// service, the app takes the service's ([`Choice::from_agent`]).
    #[serde(default)]
    pub installation: String,
    /// Written by the installation (the Windows setup's boxes, the MSI's
    /// properties) and not changed in the app since: the service's agent keeps it
    /// over the choice the app had before, and the app takes it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub installer: bool,
}

impl Choice {
    /// The choice in `dir`, if there is one.
    pub fn load(dir: &Path) -> Option<Choice> {
        let text = std::fs::read_to_string(dir.join(FILE)).ok()?;
        serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
    }

    /// Written aside and renamed, so that a crash halfway leaves the old file whole.
    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let part = dir.join(format!("{FILE}.part"));
        std::fs::write(&part, serde_json::to_string_pretty(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(&part, dir.join(FILE))
    }

    /// The choice changed to `send`/`project`: a new installation ID when sending
    /// is turned on again (or the first time), none while it is off.
    pub fn with(&self, send: bool, project: bool) -> Choice {
        let installation = match (send, self.send) {
            (false, _) => String::new(),
            (true, true) if !self.installation.is_empty() => self.installation.clone(),
            (true, _) => new_installation_id(),
        };
        Choice { send, project: project && send, asked: true, installation, installer: false }
    }

    /// The app's choice after the one kept by its agent (`agent`; for the
    /// service's agent the service's copy, which the person cannot read): taken
    /// when the app has none of its own or when it is the installation's
    /// (`installer`); and while both send, the agent's installation ID, so that
    /// the app and the service are one installation at the developers. `None`:
    /// nothing to change.
    pub fn from_agent(own: Option<&Choice>, agent: &Choice) -> Option<Choice> {
        let mut c = match own {
            Some(c) if !agent.installer => c.clone(),
            Some(c) if c.send == agent.send && c.project == (agent.project && agent.send) => c.clone(),
            Some(c) => Choice { asked: c.asked, ..c.with(agent.send, agent.project) },
            None => Choice { asked: false, ..Choice::default().with(agent.send, agent.project) },
        };
        if c.send && agent.send && !agent.installation.is_empty() {
            c.installation = agent.installation.clone();
        }
        (own != Some(&c)).then_some(c)
    }
}

/// An installation ID as [`new_installation_id`] makes them (32 hex digits).
pub fn is_installation_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 128 random bits in hex.
pub fn new_installation_id() -> String {
    let mut bytes = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).expect("random generator");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// An administrator's rule for one of the two consents.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Rule {
    /// The person decides.
    #[default]
    User,
    On,
    Off,
}

impl Rule {
    /// `on`/`off`/`user` as written in the policies (also `1`/`0`, `true`/`false`);
    /// anything else: not set.
    pub fn parse(text: &str) -> Option<Rule> {
        match text.trim().to_ascii_lowercase().as_str() {
            "on" | "1" | "true" | "yes" => Some(Rule::On),
            "off" | "0" | "false" | "no" => Some(Rule::Off),
            "user" | "" => Some(Rule::User),
            _ => None,
        }
    }

    /// The protocol's `ErrorReportsRule` (unknown values of a newer server: the person decides).
    pub fn from_proto(value: i32) -> Rule {
        match nuvira_proto::v1::ErrorReportsRule::try_from(value) {
            Ok(nuvira_proto::v1::ErrorReportsRule::ErrorReportsOn) => Rule::On,
            Ok(nuvira_proto::v1::ErrorReportsRule::ErrorReportsOff) => Rule::Off,
            _ => Rule::User,
        }
    }

    /// The protocol's `ErrorReportsRule` value.
    pub fn to_proto(self) -> i32 {
        match self {
            Rule::User => nuvira_proto::v1::ErrorReportsRule::ErrorReportsUser as i32,
            Rule::On => nuvira_proto::v1::ErrorReportsRule::ErrorReportsOn as i32,
            Rule::Off => nuvira_proto::v1::ErrorReportsRule::ErrorReportsOff as i32,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Rule::User => "user",
            Rule::On => "on",
            Rule::Off => "off",
        }
    }
}

/// The two rules of one source (the computer's policies, or the server's).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rules {
    pub send: Rule,
    pub project: Rule,
}

impl Rules {
    pub fn of_policy(policy: &nuvira_proto::v1::Policy) -> Rules {
        Rules {
            send: Rule::from_proto(policy.error_reports),
            project: Rule::from_proto(policy.error_reports_project),
        }
    }
}

/// What holds now, for the app's settings and for the senders.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Effective {
    /// Reports go to this device's server.
    pub send: bool,
    /// Reports also go to the NuviraHub developers.
    pub project: bool,
    /// Set by an administrator: the switch is shown locked.
    pub send_locked: bool,
    pub project_locked: bool,
}

/// The computer's policies win over the server's rules, which win over the person.
pub fn effective(choice: Option<&Choice>, os: Rules, server: Rules) -> Effective {
    let pick = |os: Rule, server: Rule| if os != Rule::User { os } else { server };
    let (send_rule, project_rule) = (pick(os.send, server.send), pick(os.project, server.project));
    let choice = choice.cloned().unwrap_or_default();
    let send = match send_rule {
        Rule::On => true,
        Rule::Off => false,
        Rule::User => choice.send,
    };
    let project = match project_rule {
        Rule::On => true,
        Rule::Off => false,
        Rule::User => choice.project && send,
    };
    let send_locked = send_rule != Rule::User;
    Effective {
        send,
        project,
        send_locked,
        // Sending forced off: the developers' copy cannot be chosen either.
        project_locked: project_rule != Rule::User || (send_locked && !send),
    }
}

static OS_RULES: OnceLock<fn() -> Rules> = OnceLock::new();

/// The reader of the computer's policies (the program that has it, at start).
pub fn set_os_rules(read: fn() -> Rules) {
    let _ = OS_RULES.set(read);
}

/// The computer's policies now (none without a reader).
pub fn os_rules() -> Rules {
    OS_RULES.get().map(|read| read()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn rules(send: Rule, project: Rule) -> Rules {
        Rules { send, project }
    }

    #[test]
    fn off_by_default() {
        let e = effective(None, Rules::default(), Rules::default());
        assert_eq!(e, Effective::default());
    }

    #[test]
    fn the_person_decides_without_rules() {
        let both = Choice { send: true, project: true, ..Default::default() };
        let e = effective(Some(&both), Rules::default(), Rules::default());
        assert!(e.send && e.project && !e.send_locked && !e.project_locked);
        // The developers' copy only with sending on.
        let project_only = Choice { send: false, project: true, ..Default::default() };
        let e = effective(Some(&project_only), Rules::default(), Rules::default());
        assert!(!e.send && !e.project);
    }

    #[test]
    fn administrators_decide_above_the_person() {
        use Rule::*;
        let none = Choice::default();
        let both = Choice { send: true, project: true, ..Default::default() };
        // The server's rule forces on, also for the developers.
        let e = effective(Some(&none), Rules::default(), rules(On, On));
        assert!(e.send && e.project && e.send_locked && e.project_locked);
        // Forced off: nothing, whatever the person said.
        let e = effective(Some(&both), Rules::default(), rules(Off, Off));
        assert!(!e.send && !e.project && e.send_locked && e.project_locked);
        // Sending forced on, the developers' copy left to the person.
        let e = effective(Some(&none), Rules::default(), rules(On, User));
        assert!(e.send && !e.project && e.send_locked && !e.project_locked);
        let e = effective(Some(&both), Rules::default(), rules(On, User));
        assert!(e.send && e.project);
        // Sending forced off: the person's yes to the developers does not count,
        // and there is nothing left for them to choose.
        let e = effective(Some(&both), Rules::default(), rules(Off, User));
        assert!(!e.send && !e.project && e.send_locked && e.project_locked);
        let e = effective(None, rules(Off, User), Rules::default());
        assert!(e.send_locked && e.project_locked);
        // The computer's policies win over the server's rules.
        let e = effective(Some(&none), rules(Off, Off), rules(On, On));
        assert!(!e.send && !e.project && e.send_locked);
        let e = effective(Some(&none), rules(On, User), rules(Off, Off));
        assert!(e.send && !e.project && e.project_locked);
        // A policy taken away (user again): the server's rule, then the person.
        let e = effective(Some(&both), rules(User, User), Rules::default());
        assert!(e.send && e.project && !e.send_locked);
    }

    #[test]
    fn rules_as_written() {
        assert_eq!(Rule::parse(" ON "), Some(Rule::On));
        assert_eq!(Rule::parse("1"), Some(Rule::On));
        assert_eq!(Rule::parse("off"), Some(Rule::Off));
        assert_eq!(Rule::parse("0"), Some(Rule::Off));
        assert_eq!(Rule::parse("user"), Some(Rule::User));
        assert_eq!(Rule::parse("maybe"), None);
        assert_eq!(Rule::from_proto(1), Rule::On);
        assert_eq!(Rule::from_proto(2), Rule::Off);
        assert_eq!(Rule::from_proto(0), Rule::User);
        assert_eq!(Rule::from_proto(77), Rule::User);
        let p = nuvira_proto::v1::Policy { error_reports: 1, error_reports_project: 2, ..Default::default() };
        assert_eq!(Rules::of_policy(&p), rules(Rule::On, Rule::Off));
    }

    #[test]
    fn the_installation_id() {
        let off = Choice::default();
        let on = off.with(true, false);
        assert!(on.send && !on.project && on.asked);
        assert_eq!(on.installation.len(), 32);
        // The same while it stays on.
        assert_eq!(on.with(true, true).installation, on.installation);
        // Off: none; on again: a new one.
        let off_again = on.with(false, true);
        assert!(!off_again.send && !off_again.project && off_again.installation.is_empty());
        let on_again = off_again.with(true, false);
        assert_ne!(on_again.installation, on.installation);
        assert_eq!(on_again.installation.len(), 32);
        assert!(is_installation_id(&on_again.installation));
        assert!(!is_installation_id("") && !is_installation_id("123456789"));
        assert!(!is_installation_id(&"g".repeat(32)));
    }

    /// One installation ID per computer: the app takes the service's.
    #[test]
    fn the_app_takes_the_services_installation_id() {
        let service = Choice::default().with(true, true);
        // No choice of its own yet: the service's, with its ID.
        let c = Choice::from_agent(None, &service).unwrap();
        assert!(c.send && c.project && !c.installer);
        assert_eq!(c.installation, service.installation);
        // Its own choice, sending, another ID: the choice stays, the ID is the service's.
        let own = Choice::default().with(true, false);
        let c = Choice::from_agent(Some(&own), &service).unwrap();
        assert!(c.send && !c.project);
        assert_eq!(c.installation, service.installation);
        // Already the same: nothing to change.
        assert_eq!(Choice::from_agent(Some(&c), &service), None);
        // Turned off and on in the app: the service makes a new ID, the app takes it.
        let off = c.with(false, false);
        let on = off.with(true, false);
        let service_on = service.with(false, false).with(true, false);
        assert_ne!(on.installation, service_on.installation);
        let c = Choice::from_agent(Some(&on), &service_on).unwrap();
        assert_eq!(c.installation, service_on.installation);
        assert_ne!(c.installation, service.installation);
        // The service not sending (or an older agent, no ID): the app keeps its own.
        assert_eq!(Choice::from_agent(Some(&on), &Choice::default()), None);
        let older = Choice { installation: String::new(), ..service_on.clone() };
        assert_eq!(Choice::from_agent(Some(&on), &older), None);
        // The app not sending: nothing to group, nothing taken.
        assert_eq!(Choice::from_agent(Some(&off), &service_on), None);
        // The installation's choice: taken over the app's, with its ID.
        let installed = Choice { installer: true, ..Choice::default().with(true, true) };
        let c = Choice::from_agent(Some(&off), &installed).unwrap();
        assert!(c.send && c.project && !c.installer && c.asked);
        assert_eq!(c.installation, installed.installation);
        let installed_off = Choice { installer: true, ..Choice::default() };
        let c = Choice::from_agent(Some(&on), &installed_off).unwrap();
        assert!(!c.send && c.installation.is_empty());
    }

    #[test]
    fn saved_and_read_back() {
        let dir = std::env::temp_dir().join(format!("nuvira-consent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(Choice::load(&dir), None);
        let c = Choice::default().with(true, true);
        c.save(&dir).unwrap();
        assert_eq!(Choice::load(&dir), Some(c));
        // Written by hand with a byte order mark, keys missing.
        std::fs::write(dir.join(FILE), "\u{feff}{\"send\": true}").unwrap();
        let read = Choice::load(&dir).unwrap();
        assert!(read.send && !read.project && !read.asked);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
