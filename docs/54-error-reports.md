# 54 — Error reports

When a NuviraHub program crashes (a Rust panic of the app, the session window, the agent or the service) it writes a crash file on the computer: what went wrong, where in the program, the backtrace and the last lines of its log ([crash log](#the-crash-file)). Nothing leaves the computer unless **error reports** are on. Then the reports go, filtered, to the NuviraHub server the computer uses (for its administrator) and, only with a second consent, also to the NuviraHub developers.

Decisions of the owner (2026-12-03, nuvira-pro `docs/internal/55-error-reports.md`): reports always go to the device's own server when they are on; to the developers only with the separate "also send them to the NuviraHub developers"; a Pro administrator may turn both on or off for the computers; no extra question on Windows; the developers keep them 90 days.

## For the person at the computer

**Settings → Error reports** in the app:

- **Send error reports**: off until turned on. On: a crash's report goes to the NuviraHub server this computer uses. Never to NuviraHub's public server this way: with the public server nothing goes anywhere unless the second switch is on too.
- **Also send them to the NuviraHub developers**: the same reports to the project's collector (`errors.nuvirahub.dev`, GlitchTip, kept 90 days). Only together with the first switch.
- **Show what is sent**: opens the folder of the crash files (`crashes` in the app's data folder: `%APPDATA%\nuvira\crashes`, `~/Library/Application Support/nuvira/crashes`, `~/.config/nuvira/crashes`). A file is the report before filtering: what is sent is that, filtered as below.
- **Delete unsent reports**: deletes the crash files not sent anywhere yet. The line above the buttons says how many there are.
- **Set by your administrator**: a policy of the computer or a rule of the Pro server decides; the switches are locked.

On **macOS and Linux** the app asks once, at its first start (the pkg and the deb/rpm have no page of their own): both boxes unchecked, "Don't send" or "Save". On **Windows** the setup has two unchecked boxes on its settings page, and the app does not ask again (decision D4).

The choice is a file, `error-reports.json` in the app's data folder (`send`, `project`, `asked`, and a random `installation` ID used only to group one installation's reports at the developers, made new each time sending is turned on again). Every program of the person reads it. The service keeps its own copy in its data folder (Windows: `%ProgramData%\nuvira`), written by the setup or the MSI and then by the app each time it connects to the service; the service's own crash files follow that copy. With no file of its own yet, the app starts from the service's copy (the setup's choice).

## What a report contains

Component (`app`, `viewer`, `agent`, `service`), version, system with version and CPU architecture, the panic's message, the place in the code, the backtrace, the time, how long the program had run, the thread's name and the last 50 lines of the program's log (the app's `nuvira-app.log`, the service's `service.log`, the service's agent's `agent.log`; the session window has no log file of its own).

Filtered before it leaves the computer (`client/reports/src/filter.rs`):

| Out | Becomes |
|---|---|
| The user's folder in a path (`C:\Users\<name>`, `/home/<name>`, `/Users/<name>`), also the release builder's in the backtrace | `<user>` |
| In the message and the log: every whole path (so file names too), quoted text | `<path>`, `"<…>"` |
| Values of log fields that may name someone or something (`name=`, `viewer_name=`, `account=`, `path=`, `file=`, `server=`, `token=`, `password=`, `key=`…) | `name=<…>` |
| The user's and the computer's names anywhere | `<user>`, `<computer>` |
| Host names (three labels or more, or two with a common top-level domain), e-mail addresses | `<host>`, `<email>` |
| IPv4 and IPv6 addresses, MAC addresses | `<ip>`, `<mac>` |
| NuviraHub IDs (9 digits, also in groups of three) | `<id>` |
| Keys, fingerprints, tokens (32+ hex digits, 40+ base64 characters) | `<secret>` |

The process ID is not sent. A text a person typed that is not quoted nor a field (e.g. a name written in a sentence of the log) can stay: the program's log lines name people only in fields and quotes, which go. Times, levels, the module and the words of the message stay, so that the crash can be understood.

Native crashes (an access violation in a C library such as a video driver) are not Rust panics and leave no crash file: Windows `LocalDumps`, macOS `.ips` files and Linux `systemd-coredump` keep them; they are not sent.

## Where they go

**The device's server.** On the signalling connection (`ClientMessage.error_report`, field 14; the server answers `ServerMessage.error_report_stored`, field 13), only to a server that announces the feature `error_reports` in `Registered.features` and is not NuviraHub's public server. The service's agent sends its own folder's files when it registers; the app hands its files to its agent (its own, or the service's through the local channel, `AgentCommand::SendErrorReports`) at every registration and every 10 minutes; a file is marked sent when the server answered. One report is at most 48 KB of text (the backtrace's end and the log's oldest lines are cut first).

**The developers.** With the second consent, the app (its own folder) and the service's agent (the service's folder) post each report as one event to the project's GlitchTip (`https://errors.nuvirahub.dev`, project `nuvira-client`, Sentry `store` API with the DSN's public key, which is made to ship inside programs). No user, no server name; the installation's random ID as a tag. The event's ID comes from the report, so a report sent twice is one event. No proxy support (as the updates).

**Retries.** A report that could not go waits 1 minute, then 2, 4… up to a day before the next attempt (`crashes/sent/<file>.<server|project>.retry`); a sent one is marked `crashes/sent/<file>.server` or `.project`. A short-lived claim (`.lock`) keeps two programs sharing the folder (the app and a person's service agent on Linux) from sending the same file together. The last 20 crash files are kept, sent or not.

## For the administrator

### Policies of the computer (above the person)

| | Windows (`HKLM\SOFTWARE\Policies\nuvira`, ADMX "Error reports") | Linux (`/etc/nuvira/policy.json`) | macOS (profile, `io.github.nuvira-hub.nuvira`) |
|---|---|---|---|
| Send to the computer's server | `ErrorReports`: `on`, `off`, `user` (text; a DWORD 1/0 works too) | `"error_reports": "on"` (also `true`/`false`) | `ErrorReports` (string or boolean) |
| Also to the developers | `ErrorReportsProject` | `"error_reports_project"` | `ErrorReportsProject` |

`user`, or not set: the person decides. `on` for the developers' copy sends it even if the person did not agree: the organisation is the data controller of that choice, and the app says the switch is set by the administrator. The policies win over the rules of the Pro server, which win over the person. **Removing the policy** brings back the person's choice (`OnRemoval::Local`): it is never saved over it. The service is not started again when they change: every program reads them when it sends.

### Rules of a NuviraHub Pro server

Web console, Settings → Rules: **Error reports** and **Error reports to the NuviraHub developers**, each "The person decides", "Always sent" or "Never sent" (`Policy.error_reports` and `error_reports_project`, fields 23 and 24). The same in the app's Rules page for administrators. Changed rules reach the computers at once.

### Installation

- Windows setup: two unchecked boxes on the settings page; silently `/ERRORREPORTS=1 /ERRORREPORTSPROJECT=1`. Left unchecked, an update does not change a choice already made.
- MSI: `NUVIRA_ERROR_REPORTS=1` and `NUVIRA_ERROR_REPORTS_PROJECT=1` (`0` turns them off; empty keeps the choice in place). Both are written as the service's copy of the choice.
- `nuvira service install --error-reports 1 --error-reports-project 1` does the same by hand.
- pkg, deb, rpm: no page; the app asks at its first start, or the policies decide.

### On the server

The open server keeps the reports in its database (table `error_reports`, one row per device and report ID), at most 100 per device and 50 a day per device, for `NUVIRA_ERROR_REPORTS_DAYS` days (default 90; `0` keeps none, deletes those kept and does not announce the feature, so the computers send nothing). Old ones are removed every 6 hours. The open server has no page for them; **NuviraHub Pro** shows them on the console's **Errors** page (per computer, one report with its whole text, delete one or all of a computer's) and in the REST API (`GET /api/v1/errors`, `GET`/`DELETE /api/v1/errors/{device}/{id}`, `DELETE /api/v1/errors/{device}`, tokens of administrators).

NuviraHub's public server: the computers never send their reports to it as "their server".

## The crash file

`crashes/crash-<UTC time>-<component>-<pid>.txt` in the program's data folder (the service and its agents: the service's data folder), written by the panic hook (`client/crashlog`): component, version, system, time, uptime, process ID, thread, message, location, backtrace and, since this version, the last 50 lines of the program's log. Tests: `NUVIRA_TEST_PANIC=<component>` makes that program panic as soon as the hook is in place.

## Tests

### Tried on 2026-12-04 (NUC, Windows 11, release build of the branch, servers on 127.0.0.1)

- **Crash files of every program** with `NUVIRA_TEST_PANIC` (`app`, `viewer`, `agent`, `service`) in a test data folder whose logs had the user name, the computer's name, a file path under `C:\Users`, a quoted person's name, a 9-digit ID, IPv4 and IPv6 addresses, an e-mail, a host name, a MAC and `viewer_name=` / `account=` fields: four files, each with the last lines of its log.
- **To the open server**: an agent of that folder (`--signin-screen`, the unattended path) registered on an open server of the branch; the server announced the feature, the four reports were kept (`error report kept`), the agent marked them sent (`crashes/sent/*.server`). The table's text: none of the names, paths, addresses, IDs, e-mail or host; backtrace, times, levels and modules kept. Started again: nothing sent twice.
- **Developers' copy off**: with only "Send error reports" on, a local stand-in for GlitchTip (`NUVIRA_ERROR_REPORTS_DSN`) received nothing.
- **Developers' copy on**: the four reports reached the stand-in 20 s after the agent's start, as Sentry `store` events with the DSN's key, the installation tag, the release and 24 frames; no user, nothing of the list above; marked `*.project`.
- **Server keeping none** (`NUVIRA_ERROR_REPORTS_DAYS=0`): feature not announced, the agent sent nothing to it and marked nothing.
- **Collector unreachable**: `not sent … next try in 60 s`, `*.project.retry` with the attempt and the time.
- **GlitchTip for real**: one report sent by the agent to `errors.nuvirahub.dev`, project `nuvira-client`: one issue, tags component, os.name, arch, release, installation; nothing of the list above. GlitchTip keeps the sender's IP address shortened (`user.ip_address` with the last part zero; the project's "scrub IP addresses" is on), also when the event says `ip_address: null` or has no user: the privacy notice says so. The test issues and the API token used to read them were deleted afterwards.
- **Windows setup script** compiled with makensis (two boxes, `/ERRORREPORTS=1 /ERRORREPORTSPROJECT=1`); not run.

Unit tests: the filter (paths, names, addresses, IDs, e-mails, hosts, secrets; ordinary text kept), the crash file read back and cut to 48 KB, the consent and the rules (policies above server rules above the person, the developers' copy only with sending, removal back to the person), the queue (markers, retries, claims, delete unsent, last 20), the Sentry event and a POST to a local collector, the policy keys of every system (`ErrorReports`, `error_reports`, removal `Local`), the installer's choice (`--error-reports`), the MSI's properties and command line, the agent's outbox (old server, public server, server rules on/off/user, the app's own agent, the app's reports, the answer), the local channel's messages, the open server's store (once per device, limits, retention) and signalling (kept and answered, off), the Pro console page and REST API, the Pro rules.

### Not tried (to do on real machines)

- The app's switches, the "Set by your administrator" lock, "Show what is sent", "Delete unsent reports", the admin rules in the app's Rules page: Windows, macOS, Linux (no UI tests on the NUC).
- The first-start question: macOS (pkg) and Linux (deb, rpm).
- The app's own reports (app and viewer crashes) handed to its agent: the app's own agent and the service's agent through the local channel, on Windows, macOS and Linux.
- The service's and its agent's reports from the service's data folder with the service installed: Windows (`%ProgramData%`), macOS managed deploy, Linux (person's service and managed deploy).
- The Windows setup's boxes and options, run; the MSI with `NUVIRA_ERROR_REPORTS=1` / `NUVIRA_ERROR_REPORTS_PROJECT=1` and `0`, also over an installation with a choice made.
- Group Policy `ErrorReports` / `ErrorReportsProject` on, off, user and removed (needs an administrator: not on the NUC), `policy.json` on Linux, the profile on macOS.
- A licensed Pro server: the Errors page and REST with real devices, the rules on and off reaching the computers.
- macOS and Linux: crash files and sending at all (built and tested on Windows only).
