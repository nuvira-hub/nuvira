# 54 — Error reports

When a NuviraHub program crashes (a Rust panic of the app, the session window, the agent or the service) it writes a crash file on the computer: what went wrong, where in the program, the backtrace and the last lines of its log ([crash log](#the-crash-file)). Nothing leaves the computer unless **error reports** are on. Then the reports go, filtered, to the NuviraHub server the computer uses (for its administrator) and, only with a second consent, also to the NuviraHub developers.

Decisions of the owner (2026-12-03): reports always go to the device's own server when they are on; to the developers only with the separate "also send them to the NuviraHub developers"; a Pro administrator may turn both on or off for the computers; no extra question on Windows; the developers keep them 90 days.

## For the person at the computer

**Settings → Error reports** in the app:

- **Send error reports**: off until turned on. On: a crash's report goes to the NuviraHub server this computer uses. Never to NuviraHub's public server this way: with the public server nothing goes anywhere unless the second switch is on too.
- **Also send them to the NuviraHub developers**: the same reports to the project's collector (`errors.nuvirahub.dev`, GlitchTip, kept 90 days). Only together with the first switch.
- **Show what is sent**: opens the folder of the crash files (`crashes` in the app's data folder: `%APPDATA%\nuvira\crashes`, `~/Library/Application Support/nuvira/crashes`, `~/.config/nuvira/crashes`). A file is the report before filtering: what is sent is that, filtered as below.
- **Delete unsent reports**: deletes the crash files not sent anywhere yet. The line above the buttons says how many there are.
- **Set by your administrator**: a policy of the computer or a rule of the Pro server decides; the switches are locked.

On **macOS and Linux** the app asks once, at its first start (the pkg and the deb/rpm have no page of their own): both boxes unchecked, "Don't send" or "Save". On **Windows** the setup has two unchecked boxes on its settings page, and the app does not ask again (decision D4). The second box can be checked only while the first is (as in the app's settings: unchecking the first clears and disables it).

When the policies or the rules decide (since 0.99.17), the question shows their choice: a box set by the administrator is checked or unchecked as set and locked. Sending forced off (`ErrorReports` off alone, without `ErrorReportsProject`) also locks the developers' box, which needs sending, so nothing is left to choose and the app does not ask at all. Up to 0.99.16 it still asked with the first box enabled; only both policies set hid the question. Tried on a Mac mini M1 with macOS 26.7.4 (2026-12-16, profile key `ErrorReports`): off, no question; removed, the usual question; on, "Send" checked and locked.

The choice is a file, `error-reports.json` in the app's data folder (`send`, `project`, `asked`, and a random `installation` ID used only to group one installation's reports at the developers, made new each time sending is turned on again). Every program of the person reads it. The service keeps its own copy in its data folder (Windows: `%ProgramData%\nuvira`), written by the setup or the MSI and then by the app each time it connects to the service; the service's own crash files follow that copy. With no file of its own yet, the app starts from the service's copy (the setup's choice). A choice given by an installation (the setup's checked boxes, the MSI's properties) is marked `installer` in the service's copy: the app takes it also over a choice of its own made before, and the choice the app sends again at each connection does not undo it; the next change in the app's settings replaces it and the mark goes. **One installation ID per computer** (fixed 2026-12-04): the app and the service each made their own random ID, so a PC with the service showed up as two installations at the developers. Now there is one: the agent tells the app the ID of the copy it keeps (event `error_reports_choice`, field `installation`, empty while off; repeated to an app that connects before the agent's status, so the reports the app sends as soon as it is told "online" already have it), and while both send the app takes it; a change made in the app's settings brings the app's ID with it (command `error_reports_choice`, field `installation`, only 32 hex digits taken) and the service's copy keeps that one, so the first report after turning sending on again is not sent with a second ID. The choice the app sends again at each connection carries no ID: there the service's wins. Turning sending off and on still makes a new ID. The app's reports and the service's carry the same `installation` tag. A person's own installation without the service keeps its own (its agent shares the app's folder). With an older agent the app keeps its own. The ID is random, never the device's ID. The device's server gets no installation ID (its reports are filed under the device).

## What a report contains

Component (`app`, `viewer`, `agent`, `service`), version, system with version and CPU architecture, the panic's message, the place in the code, the backtrace, the time, how long the program had run, the thread's name and the last 50 lines of the program's log (the app's `nuvira-app.log`, the service's `service.log`, the service's agent's `agent.log`; the session window has no log file of its own).

Filtered before it leaves the computer (`client/reports/src/filter.rs`):

| Out | Becomes |
|---|---|
| The user's folder in a path (`C:\Users\<name>`, `/home/<name>`, `/Users/<name>`), also the release builder's in the backtrace | `<user>` |
| In the message and the log: every whole path (so file names too, also with spaces: the words after a path up to one with a separator or an extension go with it), quoted text | `<path>`, `"<…>"` |
| Values of log fields that may name someone or something (`name=`, `viewer_name=`, `account=`, `path=`, `file=`, `server=`, `token=`, `password=`, `key=`…); a value without quotes runs to the next field or the end of the line | `name=<…>` |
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

- Windows setup: two unchecked boxes on the settings page, the second usable only with the first; silently `/ERRORREPORTS=1 /ERRORREPORTSPROJECT=1`. Left unchecked, an update does not change a choice already made; checked, they replace it, also the one made in the app.
- MSI: `NUVIRA_ERROR_REPORTS=1` and `NUVIRA_ERROR_REPORTS_PROJECT=1` (`0` turns them off; empty keeps the choice in place). Both are written as the service's copy of the choice.
- `nuvira service install --error-reports 1 --error-reports-project 1` does the same by hand.
- pkg, deb, rpm: no page; the app asks at its first start, or the policies decide.

### On the server

The open server keeps the reports in its database (table `error_reports`, one row per device and report ID), at most 100 per device, 50 a day per device and 200 a day per public address, for `NUVIRA_ERROR_REPORTS_DAYS` days (default 90; `0` keeps none, deletes those kept and does not announce the feature, so the computers send nothing). All together they take at most `NUVIRA_ERROR_REPORTS_MAX_MB` MB (default 100): beyond it the oldest go. Old ones are removed every 6 hours. The open server has no page for them; **NuviraHub Pro** shows them on the console's **Errors** page (per computer, one report with its whole text, delete one or all of a computer's) and in the REST API (`GET /api/v1/errors`, `GET`/`DELETE /api/v1/errors/{device}/{id}`, `DELETE /api/v1/errors/{device}`, tokens of administrators).

NuviraHub's public server: the computers never send their reports to it as "their server".

## The crash file

`crashes/crash-<UTC time>-<component>-<pid>.txt` in the program's data folder (the service and its agents: the service's data folder), written by the panic hook (`client/crashlog`): component, version, system, time, uptime, process ID, thread, message, location, the stack as addresses with the images they fall in (below), backtrace and, since this version, the last 50 lines of the program's log. Tests: `NUVIRA_TEST_PANIC=<component>` makes that program panic as soon as the hook is in place.

## Symbols

The programs ship without debug symbols, so a backtrace written on the person's computer has no names: `<unknown>` on Linux (the packages strip the program), and on Windows names only where the `.pdb` lies next to the `.exe` (never in a setup). Every release's symbols are kept by the developers instead and the reports are resolved there (decision of the owner, 2026-12-04).

**On the computer.** Besides the text backtrace the panic hook writes the stack as instruction addresses (`client/crashlog/src/native.rs`, standard library and system calls only: `RtlCaptureStackBackTrace` on Windows, `_Unwind_Backtrace` on Linux and macOS) and, for each image a frame falls in, its load address, size and the identifiers that match it to its symbols: Windows the PDB's GUID and age (debug ID) and the link time and size (code ID), Linux the GNU build ID, macOS the Mach-O UUID. In the crash file:

```text
addresses (innermost first):
0x00007ff7ea5886a5 0 nuvira.exe+0x286a5
0x00007ffebbeedda7 1 KERNEL32.DLL+0x2dda7
images:
0 pe 0x00007ff7ea560000 0x106000 00c468ec-6d8f-447e-aea0-23e97f646fd8-2 6b12f640106000 own nuvira.pdb nuvira.exe
1 pe 0x00007ffebbec0000 0xcb000 32220f3e-2f25-2752-6588-ee4fa3488bb7-1 e1bf79d9cb000 other kernel32.pdb KERNEL32.DLL
```

Images are named by their file name only (no folder), and the names go through the filter. Addresses say nothing about the person; they are sent as they are, also to the device's server (in the report's text).

**At the developers.** The event for GlitchTip carries the frames of the program's own image as `instruction_addr` with the image's `debug_meta` (type, debug ID, code ID, load address), and `instruction_addr_adjustment: all` (every address is a return address). GlitchTip 7 resolves them with the release's symbols into function, file and line. Frames in system libraries go without an address, as `KERNEL32.DLL+0x2dda7`: GlitchTip resolves one stack trace with one symbol file, and would look them up in the program's. The text backtrace goes along in the event's `extra` (it has the system libraries' names on Windows). An older crash file without addresses is sent as before (frames from the text).

**The symbols of a release.** `[profile.release]` in `Cargo.toml` keeps line tables (`debug = "line-tables-only"`: functions, files, lines; no variables). What ships does not change:

| | Symbols | Kept aside by | The shipped program |
|---|---|---|---|
| Windows | `target/release/nuvira.pdb` (next to the exe, as before; with line tables now) | `tools/build-setup.sh`: copy in `dist/symbols/windows`, then upload | `nuvira.exe` unchanged in practice: 46 239 744 bytes against 46 248 448 for the same code without debug info (sections within 0.05 %); the `.pdb` grows from 19.5 MB to 155 MB |
| Linux | `nuvira.debug`, `nuvira-cups.debug` (`objcopy --only-keep-debug`) | `tools/package-linux.sh` → `dist/symbols/` | stripped as before (`strip`); `.cargo/config.toml` adds `--build-id` to the link |
| macOS | `nuvira.dSYM`, `nuvira-cups.dSYM` per architecture (`CARGO_PROFILE_RELEASE_SPLIT_DEBUGINFO=packed`) | `tools/package-macos.sh` → `dist/symbols/<target>/` | `strip -S` before `lipo` (what cargo did by itself without debug info) |

`tools/upload-symbols.sh <folder>...` sends them to GlitchTip (`https://errors.nuvirahub.dev`, organisation `nuvirahub`, project `nuvira-client`) with sentry-cli 3.8.2 (downloaded into `target/tools`, SHA-256 checked). It needs `SENTRY_AUTH_TOKEN`, a GlitchTip token with the scope `project:write`; without it nothing is sent and it says so. The workflows `client-linux` and `client-macos` run it as their last step on tags and on runs started by hand, with the secret `GLITCHTIP_SYMBOLS_TOKEN` (on a tag a missing secret fails the run; the packages are already saved). `dist/symbols` is never part of a workflow artifact (the repository is public). On Windows, upload the `.pdb` of the very `nuvira.exe` that is released: another build of the same code has another debug ID.

**Without GlitchTip** (an administrator holding a release's symbols, or a check by hand): the image line gives the image's load address, so `address - load address` is the offset in the file. Linux: `addr2line -f -C -i -e nuvira.debug 0x<offset - 1>` (a return address minus 1 gives the line of the call; tried). Windows: `llvm-symbolizer --obj=nuvira.exe --pdb=nuvira.pdb 0x<0x140000000 + offset - 1>` (the exe's preferred base; not tried: no llvm-symbolizer on the NUC). macOS: `atos -o nuvira.dSYM/Contents/Resources/DWARF/nuvira -arch arm64 -l 0x<load address> 0x<address>` (not tried).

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

### Tried on 2026-12-04 on test machines

**W11-NUVIRATEST** (Windows 11 26300, domain member, release build of the branch over the installed 0.99.6, open server of the branch on the VM at 127.0.0.1, developers' copy off with `NUVIRA_ERROR_REPORTS_DSN=off`; the VM was put back afterwards: 0.99.5 package registration, 0.99.6 program, data, ID 834 298 165, policies, GPO and central store):

- Setup `/S /SERVER=… /ERRORREPORTS=1 /ERRORREPORTSPROJECT=0`: the service's copy `send` on, project off; Run key for the tray.
- Service and agent crashes in `%ProgramData%\nuvira`: sent by the service's agent at its next start, marked.
- App and session window crashes in `%APPDATA%\nuvira`: turning "Send error reports" on in the app (driven over WebView2's DevTools port) handed them to the service's agent, which the server kept; marked.
- "Delete unsent reports" (button disabled with none), the count, "Show what is sent" (Explorer at `…\nuvira\crashes`); the developers' box disabled while sending is off.
- MSI over the installed setup (major upgrade of the 0.99.5 package), `NUVIRA_ERROR_REPORTS=1 NUVIRA_ERROR_REPORTS_PROJECT=1`, then reinstalls with `0 0` and `1 1`: the service's copy followed each time, and an app with no choice of its own took it.
- Group Policy (the domain's GPO "NuviraHub deployment", the new ADMX/ADML in the central store): `ErrorReports` off (switch locked off, "Set by your administrator", nothing sent), on (locked on, sent although the person said no), user (the person's choice; unlocked), removed (back to the person's choice; `service.log`: `no longer set by the policies: back to the local setting ErrorReports=the person's choice`); `ErrorReportsProject` DWORD 1: the developers' box locked on.

Found and fixed there: the app could not read the service's copy (the folder is administrators' only), now it comes through the agent (`ErrorReportsChoice`); the MSI's and setup's choice was written after the service had started its agent; the unsent count did not include a session window's crash until the next refresh.

**Fedora 44 VM** (GNOME, managed installation; rpm of the branch built on the VM, installed with `--nodeps`, see below; open server of the branch on the VM; put back afterwards: the released 0.99.8 rpm, settings, ID 462 631 005 on the public server):

- `policy.json` `"error_reports"`: off (nothing sent), on (sent although the person had no choice), user (the person's choice), key removed (back to the person's choice, then sent once the person said yes). The person's agent of the managed installation sends the person's folder (`~/.config/nuvira`); reports of a Linux computer had no user or computer name.
- The app's first-start question shown (screenshot through the capture), both boxes unchecked; clicked through a small viewer window connected to the VM's own agent: "Don't send" saved the choice off (asked), the box and "Save" saved it on.
- The Wayland sign-in screen's agent (GDM, after signing out): its crash file sent with `error_reports` on in `policy.json`. Found and fixed: its folder in `/run/nuvira-greeter-<uid>` was made again at every start, deleting the crash files before the next agent could send them; now `crashes` is kept.
- Updates without the tray icon's library: after making it a weak dependency (main, `fix/tray-lib-recommends`), `rpm -U` and `dnf reinstall --setopt=install_weak_deps=False` of the package over the released 0.99.8 succeeded on the stock Fedora without `libayatana-appindicator-gtk3`; the app starts with no icon. The deb's control file has it under `Recommends` (installed later on Mint and Ubuntu: see below).

Found and fixed there: a person's agent of a managed installation looked for crash files and the choice in the folder of its key (`/run/nuvira-session-<uid>`), not in its program's data folder.

**Licensed Pro server** (MSI-UBUNTU, a copy of the "pro-webhooks" test server's data with its licence in a folder of its own, webhooks and helpdesk turned off in the copy; agent on the NUC): rule `error_reports` on with the person's choice off: the report kept; REST `GET /errors`, `GET /errors/{device}/{id}` (no names or paths in the text), console page Errors and the report's dialog (headless Edge, English and Italian); rule off: nothing sent; `DELETE /errors/{device}`.

Findings not fixed (decisions for the owner):

- **Backtraces of release builds have no names**: the Linux packages strip the program (`<unknown>` frames); on Windows names come only with the `.pdb`, which is not shipped. With `strip --strip-debug` the Linux program keeps its function names (measured: 59.6 → 80.3 MB). Decided on 2026-12-04: the symbols are kept per release and the reports resolved by GlitchTip ([Symbols](#symbols)).
- The rpm required `libayatana-appindicator-gtk3` (tray icon), so `rpm -U` failed on a stock Fedora GNOME: fixed on main, now only recommended (see above).
- **Linux and macOS managed installations**: the sign-in screen's agent (folder `/run/nuvira-greeter-<uid>` on Wayland, `/var/lib/nuvira` on X11, `/Library/Application Support/NuviraHub`) follows only the policies: no app gives it a choice.

### Symbols, tried on 2026-12-04 (NUC)

- **Windows**: release build of the branch (`debug = "line-tables-only"`), `nuvira.exe` copied alone into a test folder (no `.pdb` beside it, as shipped), `NUVIRA_TEST_PANIC=app` with `NUVIRA_DATA_DIR` there: the crash file's text backtrace was all `<unknown>` (the problem), its addresses section had 13 frames in `nuvira.exe` plus `KERNEL32.DLL` and `ntdll.dll`, and the image's debug ID was the one `sentry-cli debug-files check` reads in `nuvira.pdb` (code ID too). `tools/upload-symbols.sh` uploaded the `.pdb` (155 MB, 25 s) with a token holding only `project:write`; the report, filtered and sent with the code of `client/reports` to a temporary GlitchTip project, came back resolved: `nuvira::main()` at `client/app/src/main.rs:937`, `nuvira_crashlog::install()` at `client/crashlog/src/lib.rs:90` (the test panic's line), std's frames with their files and lines, the system's frames as `KERNEL32.DLL+0x2dda7`. **The first event after an upload stayed unresolved**: GlitchTip builds its cache of a new symbol file on the first event that needs it and waits only 5 s for it; the next events were resolved. So the first report of a new release may show only `nuvira.exe+0x…` (offsets that can be resolved by hand, above).
- **Linux**: no Linux machine was free (the Ubuntu VM was in use by another agent), so on the NUC's WSL (Ubuntu 26.04, no compiler): a small test program with the panic hook, built here for `x86_64-unknown-linux-musl` (static, rust-lld, `--build-id`), split with `objcopy --only-keep-debug` and `strip` as `tools/package-linux.sh` does. Run stripped: backtrace `<unknown>`, addresses and the ELF image with its build ID; debug ID and code ID equal to `sentry-cli debug-files check`; `.debug` uploaded, the event resolved to the test's functions and lines (`main.rs:8` for the panic, `:14` for its caller). `addr2line` on the `.debug` gave the same by hand. The crashlog unit tests passed there too. Not tried there: a glibc build (dynamic, several images) and the real `nuvira` program on Linux (both done later on the Mint VM, below); the workflow itself.
- Unit tests: the identifiers (PE GUID/age, code ID, ELF build ID, Mach-O UUID), the sections written and read back, the hook's file with the test program's own image and debug ID (Windows and Linux), the report's text and filter (image names), the event's frames and `debug_meta` (and an older crash file without addresses).
- Temporary GlitchTip project and tokens deleted afterwards.

### The setup's boxes clicked, 2026-12-04 (W11-NUVIRATEST)

The NSIS wizard built from main as `tools/build-setup.sh` does (unsigned, `makensis -INPUTCHARSET UTF8` with the release `nuvira.exe`), run interactively in the person's session (as administrator, no UAC prompt) and clicked through VNC; the service already installed with policies (NAS server), the app open on its settings page. Results read in `%ProgramData%
uvira\error-reports.json` (the service's copy), `%APPDATA%
uvira\error-reports.json` (the app's) and the app's switches:

- No choice anywhere, **only the developers' box** checked: nothing written, the app off. The box was clickable although it means nothing alone (the app disables it) → **fixed**: now disabled and cleared while the first is unchecked (clicked: disabled at first, enabled by the first box, cleared and disabled again when the first is unchecked).
- **First box only**: the service's copy `send` on, project off; the app with no choice of its own took it ("the installation's choice taken"), its switch on, the developers' box off and enabled.
- **Both boxes**, over the app's earlier choice (on, off): the service's copy was written on/on, then the app's agent link sent its own choice again and the agent wrote it back over the setup's (`error reports chosen by the person at the PC send=true project=false`): **the developers' box checked in the setup was lost** → **fixed** (`installer` mark above). With the fix: both boxes → service's copy on/on with the mark, agent log `the installation's choice kept over the app's`, the app took on/on and showed both switches on; the developers' switch turned off in the app → both copies on/off, the mark gone, still so after restarting the service. App turned off, then the setup with the first box: the app took on/off.
- **No box** over an existing choice: both copies unchanged (same installation IDs), with and without the fix.
- Screenshots of the page in English (the VM's language) and Italian (a test build of the script with `$LANGUAGE` forced, since Windows picks the setup's language from the display language and the VM has only the English one): the texts fit at 100 %.

Not tried there: the French, German and Spanish pages (texts not seen in the wizard); the `installer` mark written by the MSI (same `service install` code, unit-tested only); the developers' copy actually sent from such an installation (the stand-in collector tests above cover the sending).

### One installation ID, 2026-12-04 (NUC, release build of the branch, servers on 127.0.0.1)

The branch's open server on 127.0.0.1, a stand-in for GlitchTip (`NUVIRA_ERROR_REPORTS_DSN`), an agent started by hand as the service's (`agent --ipc`, its own data folder, `NUVIRA_TEST_PIPE`; the installed service untouched) and the branch's app started `--hidden` on that channel with its own data folder; a crash file in each folder (`NUVIRA_TEST_PANIC`). The two choices as before the fix: both on, the app's ID `aaaa…`, the service's `bbbb…`.

- Before the snapshot order was fixed: the app took `bbbb…` 50 ms after connecting, but its report had already gone out with `aaaa…` (told "online" first, it sent at once) → **fixed** (the choice is repeated before the status).
- With the fix: the app took `bbbb…` on connecting ("the installation ID of the agent's choice taken"); the stand-in got the app's report and, 20 s after the agent's start, the agent's, both tagged `installation: bbbb…`; the device's server kept the app's report.
- Sending turned off and on again in the app (the settings' command through WebView2's DevTools port), a new crash file in each folder, the agent started again: both copies `8c0a18b0…`, the app's report and the agent's both tagged with it.
- The app started `--hidden` shows its tray icon for the test's few minutes; no window was opened.


### A person's own installation on Linux, 2026-12-04 (Mint VM)

Linux Mint 22.3 Cinnamon X11 VM, the demo user's own installation (not managed: the app and her unattended access as a systemd user service, both on `~/.config/nuvira`). The `.deb` of main built in an Ubuntu 22.04 container as the `client-linux` workflow does (`tools/package-linux.sh`); her installation pointed for the test at an open server of main on the VM, `NUVIRA_ERROR_REPORTS_DSN` at a stand-in for GlitchTip on 127.0.0.1. Put back afterwards: her 0.99.6 package (repacked from the VM before the test), her folder and server, the tray library's packages.

- **The question at the first start** of the new version over her existing settings (Italian; both boxes unchecked, the second disabled), clicked on the desktop with `xdotool`: "Non inviare" saved `send` and `project` off with `asked`; nothing reached the server or the stand-in; started again, the app did not ask. The question again (choice file deleted), both boxes and "Salva": both on with an installation ID; within a second the app's and the agent's crash files (`NUVIRA_TEST_PANIC=app`, `agent`) went to the developers' stand-in, sent by the app, and through her service's agent to the server (`error report kept`, components `app` and `agent`); all four markers written in `crashes/sent`.
- **The filter**, on log lines added for the test: the user and computer names, IPv4 and IPv6 addresses, the MAC, the e-mail, the host name, the ID, the key, the quoted name and `account=` were all replaced. **Found and fixed**: a file name with a space in a field written without quotes (`path=/home/anna/Documenti/Fattura Rossi.pdf`, as `%path.display()` logs it) lost only its first word, and `path=<…> Rossi.pdf` reached both the server and the stand-in. Now such a value runs to the next field or the end of the line, and a whole path in the text takes the words after it as described above (unit tests: Linux and Windows paths with spaces, a span's field, escaped quotes, a multi-line log). With the fixed build (app and agent), new crash files sent the same way: the line became `file received path=<…> viewer_name=<…>`, and none of the names, the file name, the addresses, the ID or the key was left in the server's copies or the stand-in's events.
- **The real program's crash file** (the packaged, stripped glibc build): 15 addresses in two images, `nuvira` with the GNU build ID of this build's `nuvira.debug` and `libc.so.6`; `addr2line -f -C -e nuvira.debug` on each address minus 1 gave `nuvira_crashlog::install` at `client/crashlog/src/lib.rs:60`, `nuvira::main` at `client/app/src/main.rs:937` and std's frames with their files and lines.

### Not tried

- On macOS: the notarised app of the CI (only that build is notarised; the same arm64 Mach-O path was tried with the packaged binary) and the settings payload installed by hand.
- The two workflows' symbol step (not run: no workflow is started without a release); `tools/package-linux.sh` as a whole.
- The deb on Debian itself (installed on Mint 22.3 and in clean Ubuntu 24.04 containers, [53](53-tray-icon.md)); a Linux report resolved by GlitchTip (the addresses were resolved by hand only).

Also tried on 2026-12-04: the app's admin Rules page (W11, the branch's app on its own data folder, the service pointed at the licensed Pro test copy): signed in as the server's administrator, "Error reports of the computers" set to "Always sent to this server" and the developers' copy to "Never sent", saved ("Rules applied"): the server's rules were on / off.

### Tried on macOS on 2026-12-05 (rented Mac mini M1, macOS 27.2.1, main of 2026-12-05)

- **Crash files** of the app, the session window and the agent in `~/Library/Application Support/nuvira/crashes` (component, `macOS 27.2.1 aarch64`, the image `macho` with the binary's UUID, the log's last lines; the managed LaunchAgent's agent with the tail of `~/Library/Logs/NuviraHub/agent.log`); 21 panics kept 20 files.
- **The managed daemon** (root, started by launchd, no home folder) wrote no crash file ("not written in ./nuvira/crashes: Read-only file system"): fixed, a root program without `NUVIRA_DATA_DIR` now writes in `/Library/Application Support/NuviraHub` (Linux: `/var/lib/nuvira`). Those files were then never sent (only root can read that folder and the daemon has no connection): fixed, the daemon copies them for the agent of the person in front at each hand-over of the ID, and that agent sends them with its own under the same rules (`error report kept ... component=service` on the Pro server). A daemon crash while the person stays signed in goes at the next hand-over.
- **The first start** asked once (both boxes unchecked, the second disabled), not again after a restart. Settings: the count of unsent reports, Show what is sent (Finder on the folder), Delete unsent reports, "Set by your administrator" with the policies.
- **To the server** (open and Pro server of main on the Mac): `error report kept` per report; the stored text had neither the user, nor the computer's names (`scutil`), nor the IP addresses, IDs or server names. **To a stand-in collector**: Sentry events with `contexts.device.arch` `arm64`, the image's debug ID, no user and an empty `server_name`.
- **Managed preferences** `ErrorReports` / `ErrorReportsProject`: off, on (sent although the person said no), user, removed (the person's choice back), each checked against the server and the collector.
- **Symbols**: `tools/package-macos.sh` copied the `.dSYM`s as links that pointed nowhere (fixed: copied as bundles, the script stops if one is missing); afterwards each dSYM's UUID equals its slice of the universal program, `strip -S` left no debug map, the packaged program's crash file names functions without lines and its image's debug ID is the dSYM's. `atos -o nuvira.dSYM/Contents/Resources/DWARF/nuvira -arch arm64 -l <load address> <address - 1>` gave the panic's file and line and its caller's. GlitchTip resolved the event to functions, files and lines once its symbol-cache size limit (memory of the web container) was raised above the arm64 dSYM's 202 MB; a cache that failed before is not tried again by GlitchTip and has to be deleted.
