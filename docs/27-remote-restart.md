# NuviraHub — Remote restart

[← Index](README.md)

During a session the technician can restart the controlled computer; the viewer window stays open, waits for the computer to come back and connects again by itself. Typical cases: an installation or an update that wants a restart, a computer that has become slow, a driver to load.

- **From the viewer.** The toolbar button with the power symbol, after a confirmation dialog: open programs on the remote computer are closed without asking, unsaved work there is lost. The button appears only when the agent offers the restart. `nuvira-viewer --restart` asks for it as soon as the session starts, without the dialog (automated tests).
- **Waiting.** The agent answers before restarting. The viewer shows "The remote computer is restarting", then, once the connection drops, a message in the middle of the window ("Waiting for … to restart") and the title "waiting for … to restart". The first attempt comes after 20 s (the computer takes a while to go down), the next ones every 2 s until a minute after the restart started, then every 6 s, for at most 10 minutes (before 2026-12-18 every 5 s: the window came 4-5 s after the computer was ready). A window that reached the computer on the local network without the server searches there for 5 s at every attempt and starts the next one at once during the first minute, then after 1 s; the server is asked at most every 6 s after the first minute (a server allows an address 10 connection requests a minute, 15 at once; `reconnection_pace_stays_within_the_server_allowance` simulates the 10 minutes). When the session starts again the viewer says so and everything goes on as at the start: video, toolbar, open terminal windows (with a new shell) and TCP tunnels (listening again on the same local ports).
- **When it cannot reconnect by itself.** Only the permanent password works after a restart without anyone at the computer. With a temporary password or a support ticket, or when the server's rules require confirmation also with the permanent password, the agent says so in its answer (`reconnect: false`): the computer restarts, the viewer closes with "… is restarting. Connect again once it is back, with the password shown on it then." Also the viewer gives up when the agent refuses the access (wrong password, not accepted) or after 10 minutes, with the reason.

## Where it is offered

Only with unattended access, which brings the agent back by itself after the boot (`--ipc`: the agent started by the service, `ServerOptions::unattended`); not in view-only mode, with a synthetic image or in a terminal-only session.

| System | How | Notes |
|---|---|---|
| Windows | `shutdown.exe /r /f /t 3 /d p:4:1` from the agent (SYSTEM) | The service starts the agent again at the boot, also before anyone signs in (lock screen). `/f` closes the programs without asking; 3 s let the answer reach the viewer |
| Linux | `systemctl reboot --no-ask-password` as the signed-in user (logind), with `-i` when the person's own session blocks it (see "Apps with unsaved work on Linux") | logind allows it to the user of the active local session. With another user signed in it goes by polkit's `org.freedesktop.login1.reboot-multiple-sessions`: systemd's own default (Fedora 44, systemd 259) and Ubuntu 26.04 both give `yes` to the active session, so the computer restarts and the other user's session is closed; only an inactive or remote session gets `auth_admin_keep` (refused, the viewer shows the reason). Hence the warning in the confirmation (`Hello.restart_users`). The computer comes back only with automatic login (see [20-linux.md](20-linux.md)) |
| macOS | Apple event "restart" (`kAERestart`) to loginwindow through `osascript`, 2 s after the answer | No administrator needed. The apps are asked to quit: one with unsaved work can stop the restart (the agent then accepts sessions again after 3 minutes, and the waiting viewer simply connects again). The Mac comes back only with automatic login, then the LaunchAgent starts the agent (see [33-macos.md](33-macos.md)) |

## Apps with unsaved work on Linux

GNOME's session manager (gnome-session 48 on Debian 13 and 50 on Ubuntu 26.04, both checked 2026-12-22) takes a logind **block** inhibitor on shutdown ("user session inhibited") as soon as an app has unsaved work (Text Editor with an unsaved document, any app calling `gtk_application_inhibit` for logout). logind then answers `CanReboot` = `challenge` and refuses a restart without the flag that skips inhibitors; with the flag (`systemctl reboot -i`) it asks polkit for `org.freedesktop.login1.reboot-ignore-inhibit`, which systemd gives only with an administrator's password (`auth_admin_keep`), also to the active session. The agent runs without a terminal, so the restart was refused with "Access denied" (Debian 13 GNOME, 0.99.19). KDE Plasma takes no such inhibitor, so there it always worked. gnome-session's development branch (main, December 2026) takes a `block-weak` inhibitor instead, which logind ignores for the same user (systemd 257+), but still asks polkit when the flag is given.

The restart is forced, as on Windows (`shutdown /f`) and KDE: the open apps are closed and their unsaved work is lost (the viewer's confirmation already says so).

- The agent reads logind's inhibitors (`ListInhibitors`). Block inhibitors of shutdown held by the system or by another user (an update being installed, PackageKit, another person's session) are never passed over: the restart is refused with `@agent.restart_blocked` ("a task of the system or of another user is keeping this computer from restarting…") and the log names who holds it and why. Only the person's own inhibitors are passed over, with `systemctl reboot -i`. The agent of the sign-in screen (root) does as before.
- The `.deb` and `.rpm` (and the AUR package, built from the `.deb`) install a polkit rule, `/usr/share/polkit-1/rules.d/50-io.github.nuvira-hub.nuvira-restart.rules` (`client/app/linux/nuvira-restart.rules`), that gives `reboot-ignore-inhibit` to the active local session. Without it the restart cannot skip the inhibitor without a password: no D-Bus call of gnome-session restarts without its dialog (`org.gnome.SessionManager.Reboot` shows "Restart Anyway" when an app inhibits; only the shell's dialog can confirm it). Installed without the packages, `nuvira service system` (the sign-in screen's part, with the administrator password) copies the rule into `/etc/polkit-1/rules.d/` and removes it with itself. The rule does not give `reboot-multiple-sessions` (Ubuntu and Fedora give it to the active session already).
- Without the rule (the tarball without the system part), when `-i` is refused ("Interactive authentication required") and gnome-session is there, the agent asks GNOME to restart (`org.gnome.SessionManager.Reboot`) and answers `@agent.restart_answer_on_screen` ("the remote computer shows its restart window, which lists the apps with unsaved work: it restarts by itself within a minute, or at once with Restart there (Cancel stops it)"). The session stays open, so the technician sees GNOME's dialog ("Restart — The system will restart automatically in 60 seconds — Some applications are busy or have unsaved work", Cancel / Restart); GNOME 48 restarts at the end of the countdown even with the apps listed. The agent, stopped by the restart, closes the session with `@agent.agent_restarting`, and the viewer connects again as after an agent's restart.
- GNOME's Text Editor keeps unsaved documents as drafts: after the forced restart it opened the text again as a "Draft" (Debian 13). Other apps lose it.

## Protocol

- `Hello.restart` (agent): it can restart the computer and comes back by itself.
- `Restart {}` (viewer → agent, control channel).
- `Hello.restart_users` (agent, Windows and Linux): it tells who else is signed in. Before the confirmation the viewer sends `RestartCheck {}` and the agent answers `RestartUsers { others }`, the user names of the other people signed in (Windows: WTS sessions, active or disconnected, other than this session's user; Linux: logind sessions of class `user` of other users). Nothing is restarted by it. When the list is not empty the confirmation adds that their sessions are closed too and their unsaved work is lost: Windows' `shutdown /f` closes them, and so does logind where its polkit allows it to the active user (Ubuntu). With an older agent the confirmation comes at once, as before. macOS does not announce it.
- `RestartState { ok, error, reconnect }` (agent → viewer): `error` is a reason ("@key" translated, or the system's message); `reconnect` true when the session was opened with the permanent password or an access profile and no confirmation (a session reopened with its token after a sign-in or a user switch counts as the one it reopened).
- Windows, since 2026-12-18: a restart or a shut-down started on the computer itself (Start menu, `shutdown /r`, an update) sends the same `RestartState { ok: true, reconnect }` without a `Restart` asked, 300 ms before the agent closes its sessions with `@agent.agent_restarting` (`client/agent/src/lib.rs` `leave`, `signout.rs`). Every viewer that has the restart (also 0.99.17 and older) then waits for the computer as after its own restart, up to 10 minutes; before, the close alone gave it the 2 minutes of an agent's restart, which a slow virtual machine outlasted (back after 2:06, the viewer gave up at 2:02). A shut-down cannot be told from a restart (`WM_ENDSESSION` says neither): the viewer waits the 10 minutes there too, with the restart's note, and then says the computer did not come back. The web page has no restart and ignores the message: it keeps the agent's 2 minutes.
- After a successful `Restart` the agent ends the session and refuses new ones with `@agent.restarting` until it ends: a viewer that reconnects too early is told so and keeps waiting instead of finding the computer still on its way down. The viewer keeps trying after a connection that fails or a refusal `@agent.restarting`, and stops at any other refusal (`AuthResult` not ok).

See `proto/nuvira/v1/session.proto`, `client/agent/src/restart.rs` and `App::wait_for_restart` in `client/viewer/src/lib.rs`.

## Safe mode with networking (Windows)

With the service, the restart dialog has a third choice, "Safe mode with
networking" (`Restart.safe_mode`, offered when `Hello.restart_safe_mode`): the
agent (SYSTEM) registers the service for safe mode (`HKLM\SYSTEM\CurrentControlSet\Control\SafeBoot\Network\nuvira`), sets
`bcdedit /set {current} safeboot network` and restarts as usual. In safe mode the
service starts, so the technician gets the computer back (the sign-in screen
first: Windows Hello's PIN does not work there, the account's password does).
It is for one boot: the service, started in safe mode, takes `safeboot` off at
once, so the next restart (from the session or the computer) is a normal one;
started normally, it takes its safe-mode registration off again.

Since 0.99.24 it is refused (`@agent.safe_mode_admin`) in a session that only the person at the computer let in
(temporary password, confirmation) when that person is not an administrator: [56](56-system-tools.md), "Whose rights".

`--restart --safe-mode` asks for it at once (tests).

Tried on PC-LABORATORIO on 2026-11-15 (installed service, viewer on the Mint
through alexbn.ddns.net): restart into safe mode, the viewer back after 36 s on
the sign-in screen at 1024x768 ("Fail-safe with network boot", `safeboot`
already taken off by the service); then a normal restart from the session:
back after 37 s, "Normal boot", the safe-mode registration taken off.

## Tests

2026-11-06, viewer on the NUC with `--restart` through the NAS server (`alexbn.ddns.net`), permanent password, agents started by the service:

| Controlled computer | Restart accepted | Computer booted | Viewer connected again | Total |
|---|---|---|---|---|
| PC-LABORATORIO, Windows 10 22H2 (service as SYSTEM) | 20:48:14 | 20:48:44 | 20:49:06 | 52 s |
| VM Mint 22.3, Cinnamon X11 (user service, automatic login) | 21:16:31 | 21:16:42 | 21:17:03 | 32 s |
| VM Fedora 44, GNOME Wayland (user service, automatic login) | 21:19:36 | 21:19:48 | 21:20:09 | 33 s |

In every case: one attempt after 20 s, then "device not reachable" every 5 s until the agent was back, then the session went on (video, decoder started again) until the end of the test. Windows logged event 1074 with the comment "NuviraHub: remote restart" by `NT AUTHORITY\SYSTEM`. On Fedora the GNOME screen permission was restored without a dialog (`restored=true`) and PipeWire capture started again.

Toolbar button, same day, PC-LABORATORIO, viewer in Italian: the button "Riavvia il computer remoto" (pressed through UI Automation), the confirmation dialog with the computer's name and the warning, "Sì": restart at 21:26:27, connected again at 21:27:09 (42 s), the button back in the toolbar.

Temporary password, same day, VM Fedora: a script on the agent's Unix socket in place of the app (reads the temporary password, accepts the request); viewer with that password and `--restart`: confirmation pending → connected → `RestartState { ok: true, reconnect: false }` at 21:29:57 → the viewer closed at once with "VM-Fedora-NuviraHub si sta riavviando. Ricollegati quando è di nuovo acceso, con la password che mostrerà allora." (`@closed` for the app); Fedora booted at 21:30:02 with the service active.

Another user signed in, 2026-11-09: Kubuntu 26.04 (managed installation, main `.deb`), a second user `nvtest` signed in over SSH (logind session 151), viewer on Mint with `--restart`: `restart ok=true`, the VM restarted (uptime from 23:49:01), the SSH session of the other user closed. `pkaction` there: `reboot-multiple-sessions` implicit active `yes`, so logind does not refuse on Ubuntu (nor on Fedora, see below).

Fedora 44, 2026-11-10 (managed installation, the 0.22.0 `.rpm`), a second user `nvtest` signed in over SSH, viewer on Mint (0.22.0): `--restart-check` answered `others=["nvtest"]`; `--restart`: `restart ok=true`, logind rebooted at once ("The system will reboot now!", no polkit query in the journal), the other user's session closed. Fedora's `org.freedesktop.login1.policy` has `allow_active` `yes` for `reboot-multiple-sessions`, as Ubuntu: the earlier idea that systemd's default refuses was wrong. So the agent does not refuse by itself either: the technician is told who else is signed in and decides.

The warning, 2026-11-10 (branch restart-users, the CI's `.deb`; the CI's macOS build passed too):
- Kubuntu (managed installation) with `nvtest` signed in over SSH, viewer on Mint with `--restart-check` (the confirmation as the toolbar button shows it): the agent answered `others=["nvtest"]`, the dialog said "Sul computer sono collegate anche altre persone: nvtest. Il riavvio chiude anche le loro sessioni e il loro lavoro non salvato va perso." after the usual text; closed without answering, nothing restarted. With `nvtest` signed out: `others=[]`, the usual text only.
- PC-LABORATORIO (Windows 10, service, only mrbla at the console): `others=[]`, its own user, the services' session and the SSH logons not counted.
- PC-LABORATORIO, 2026-11-10, a second local user `nvtest` signed in with Remote Desktop from the NUC (mrbla's console session disconnected first, so that Windows did not ask), viewer on Fedora with `--restart-check`:
  - the agent in nvtest's Remote Desktop session (1024×768): `others=["mrbla"]` (mrbla disconnected, still signed in);
  - nvtest disconnected too, the agent on the sign-in screen of the console: `others=["mrbla", "nvtest"]`.
  The first try found a service bug: after the session change the service could no longer start the agent (`AssignProcessToJobObject: access denied`, see [14-phase3-service.md](14-phase3-service.md)); fixed with one job per agent, then the service followed 3 → 2 → 1 without being restarted.

GNOME with unsaved work, 2026-12-22, VM Debian 13 GNOME 48 Wayland (user service, automatic login, `.deb` of this branch built in the jammy container as the CI), a headless test viewer on the NUC through the NAS server, permanent password:
- Before (0.99.19), with a logout inhibitor of the session (`gnome-session-inhibit --inhibit logout`): `RestartState { ok: false, error: "Call to Reboot failed: Access denied" }`, nothing restarted (the bug).
- Fixed, the same inhibitor: restart at once, back after 42 s. GNOME Text Editor with typed, unsaved text (gnome-session's inhibitor "There are unsaved documents"), twice: restarted at once, back after 34 s and 28 s; the agent logged the inhibitor it passed over. No inhibitor: back after 39 s (no `-i`).
- A root block inhibitor (`systemd-inhibit --what=shutdown --mode=block`, standing for an update): `@agent.restart_blocked`, the log names it, nothing restarted.
- The rule taken away, Text Editor unsaved: `systemctl reboot -i` refused ("Interactive authentication required"), `@agent.restart_answer_on_screen`, the session stayed and showed GNOME's restart dialog with Text Editor listed; nobody answered and GNOME restarted 60 s later.

Ubuntu 26.04 (gnome-session 50, systemd 259) takes the same `block` inhibitor (`CanReboot` = `challenge`, `reboot-ignore-inhibit` `auth_admin_keep`), checked without restarting.

The other distributions, 2026-12-22, the CI's `.deb` and `.rpm` of this branch (workflow run on the branch), the same headless viewer through the NAS server, permanent password; times from the agent's log ("restart asked"), the VM's boot time and the viewer's first frame again:

| Computer | No inhibitor | Text editor with unsaved text | Root `block` inhibitor |
|---|---|---|---|
| Fedora 44 GNOME 50 Wayland, systemd 259, polkit 127, SELinux enforcing (managed installation, `.rpm`) | booted after about 25 s, back after 62 s | gnome-session's "user session inhibited" passed over: booted after 9 s, back after 45 s | `@agent.restart_blocked`, the log names it |
| Ubuntu 26.04 GNOME 50 Wayland, systemd 259 (person's own installation, `.deb`) | back after 37 s | GNOME Text Editor: passed over, back after 39 s | `@agent.restart_blocked` |
| Kubuntu 26.04 Plasma Wayland, systemd 259 (managed installation, `.deb`) | back after 57 s | Kate holds no inhibitor (KDE takes none): plain reboot, back after 36 s | `@agent.restart_blocked` |
| Mint 22.3 Cinnamon X11, systemd 255, polkit 124 (person's own installation + `nuvira service system`, `.deb`) | back after 52 s | xed holds no inhibitor (cinnamon-session takes none): back after 31 s; a block inhibitor of the person's own (`systemd-inhibit` as that user) passed over, back after 22 s | `@agent.restart_blocked` |

On Kubuntu, after each boot the agent started before the desktop's variables were there ("$DISPLAY not set") and the first session attempt failed; the next one, a few seconds later, worked: the viewer came back by itself every time.

The rule's other paths:
- Fedora: the packaged rule is labelled `usr_t` by rpm; taken away by hand, `nuvira service deploy` wrote the copy in `/etc/polkit-1/rules.d/` (`etc_t`, no SELinux denial), the forced restart with Text Editor unsaved went through (back after 55 s), and `nuvira service deploy --remove` deleted it. With the packaged rule back, a copy left in `/etc` was deleted by the next `deploy`. Without any rule: `@agent.restart_answer_on_screen`, GNOME 50's dialog listed Text Editor with its 60 s countdown and restarted by itself 64 s later.
- Mint: the same with `nuvira service system` (how that VM is installed): the copy in `/etc`, the forced restart through it (back after 19 s), removed by `nuvira service system --remove`; with the packaged rule present the copy is not made (and an old one is deleted).
- Mint, with no rule at all and the person's own block inhibitor: `systemctl reboot -i` went through anyway. logind of systemd 255 (Mint 22.3, Ubuntu 24.04) does not count the caller's own inhibitors; the newer one (257 on Debian 13, 259 on Ubuntu 26.04 and Fedora 44, the one with `block-weak`) asks polkit for `reboot-ignore-inhibit` even for the inhibitor's owner, which is why those need the rule.
- Arch: the AUR package (`tools/aur-package.sh`, built with `makepkg` in an `archlinux` container from this branch's `.deb`) contains the rule in `/usr/share/polkit-1/rules.d/` and installs with `pacman -U` without warnings (that folder is `755 root root` in current Arch's polkit). Not tried on a real Arch desktop (no Arch VM).

Not tried: the real desktop viewer (headless client only), an Arch desktop.

Not tested yet: the refusal on a distribution with systemd's default policy, a refusal `@agent.restarting` (the computers went down before the first attempt).
