# NuviraHub — Rules of unattended access

[← Index](README.md)

Three rules protect the permanent passwords of a computer, set in the app
(Settings, "Unattended access", "Who can connect, and how") and saved together:

- **Computers and accounts allowed**: only the NuviraHub IDs in the list, and
  whoever is signed in to the app with an account of the list (NuviraHub Pro:
  accounts of the server the computer is registered with), can connect with a
  permanent password; others are refused before anything else ("This computer
  does not accept connections from yours"). Empty, every computer can. With "Also
  with the temporary password" the list holds for attended sessions too (the
  temporary password, the support queue's ticket, a session handed over). The
  same field takes an ID (digits, spaces and dashes) or an account's name (case
  ignored); the account is the one the server checked from the viewer's sign-in
  (`Incoming.viewer_account`), so it counts only through the server: on the
  local network without the server only IDs count.
- **Two-factor code**: besides the permanent password, the 6-digit code of an
  authenticator app (TOTP, RFC 6238: 30 seconds, HMAC-SHA1, as Google
  Authenticator, Microsoft Authenticator, Aegis expect). Turned on by scanning
  the QR code shown in the app and typing a code to confirm it. Each code works
  once; after 5 wrong codes in 10 minutes the permanent passwords are refused
  until the 10 minutes have passed.
- **Access profiles**: further permanent passwords, each with what it does not
  allow (keyboard and mouse, clipboard, files, terminal, tunnels, printing,
  resolution, sound, system tools, camera, saved credentials; the app lists
  the last three from the version with saved credentials). Those are off for the whole session and the person at the
  computer cannot switch them back on; without keyboard and mouse there is no
  privacy mode and no restart either. The main permanent password stays as it is.

## The server's lists (NuviraHub Pro)

The administrator of a Pro server can also say, per shared address book, who may
connect to the computers in it (web console, Address books, the book's Sharing
form; REST API `GET/PUT /api/v1/books/{id}/access`): accounts, every member of the
book, and computers by ID. With the list on, the server refuses everyone else
before the computer hears of the request (so before any password, also the
temporary one, and with every version of the app) with the same message; the
session log notes it as denied, "not allowed to connect". A computer in more than
one book with a list must be allowed by each. These lists only narrow: the
computer's own list and passwords are still checked after.

Direct connections on the local network do not pass through the server. The
computer gets what it can check itself of the lists, the IDs that every list
holding it allows (`ConsoleAccess`, at the registration and when a list
changes), keeps it next to the server's rules (`console-access-<server>.bin`)
for when the server cannot be reached, and refuses there every other viewer, and
every viewer whose ID the server never vouched for, before the password. A list
of accounts only lets nobody in directly (an account cannot be checked without
the server). A file that cannot be read lets nobody in directly; a server
without lists (or an open server) removes it at the next registration.

## Where they are

`access.json` in the folder of the agent's device key, read at every session (a
change counts at the next one):

| Installation | Folder | Who writes it |
|---|---|---|
| Windows service | `%ProgramData%\nuvira` (administrators and SYSTEM only) | `nuvira access save`, run by the app as administrator (UAC) |
| Linux, macOS, a person's unattended access | the person's data folder (`~/.config/nuvira`, `~/Library/Application Support/nuvira`) | the app |
| Linux, macOS, sign-in screen | `/var/lib/nuvira` (root's), copied with the device key and the password's hash | the system's part, after the administrator's password the app asks for when the rules change |
| Windows without the service | `%APPDATA%\nuvira` | the app |

On Windows the app cannot read the service's file: the agent sends it a view
without hashes or secret (`AgentEvent::Access`, also when the app connects and
after a save, `AgentCommand::GetAccess`), and a save sends a change
(`access::Edit`) that keeps from the file what the app does not know (the
hashes of profiles not changed, the current secret). A file that cannot be read
refuses every permanent password rather than ignoring rules someone wrote; the
app says so and saving the rules again replaces it. The temporary password keeps
working from any computer while the file cannot be read, also if the broken file
had "Also with the temporary password" (it cannot be parsed, so the agent cannot
know): the temporary password is shown only on the PC and changes, the person at
the PC still accepts each session when confirmation is on, and refusing it too
would leave nobody able to help remotely to fix the file. This is a decision, not
an oversight (review AGT-5, accepted as is).

From the command line, as administrator: `nuvira access show` prints the rules
(no hashes, no secret); `nuvira access save --file CHANGE.json` applies a change
and deletes the file. `--dir` picks another folder.

Installations for the whole computer (MSI with policies, `nuvira service deploy`,
the macOS package) do not show the section: rules from the organisation's
policies are to come.

## Protocol

- `Incoming.viewer_account` (field 6): the account of the viewer's sign-in
  (`Connect.account_token`) as the Pro server checked it; empty otherwise.
- `Registered.console_access` (field 6) and `ServerMessage.console_access`
  (field 14): `ConsoleAccess { on, viewer_ids }`, the server's lists as far as the
  computer can check them on the local network. Older agents ignore both; the
  server's own refusal does not need them.
- `access.json`: an entry is `{"id": "", "account": "name"}` for an account; `id`
  is always written (empty), so that an agent of 0.99.18 or older reads it as an
  ID that matches nobody (stricter) instead of a file it cannot read.

- `Auth.code` (field 4): the two-factor code.
- `Hello.two_factor` (viewer, field 27): it asks for the code when the agent
  sends `CodeRequired`.
- `CodeRequired` (agent → viewer, instead of `AuthResult`): the password was
  right and the code is missing. The viewer asks for it and sends `Auth` again
  with the password and the code; the agent waits 3 minutes. Older viewers are
  refused with "@server.old_version" ("protocol version not supported: update
  NuviraHub"), a key they translate.
- The session window asks for the code in the box in the middle of the window
  (`notice.html`); `NUVIRA_CODE` gives it for tests. The web client closes the
  attempt, asks for the code in a box of the page and opens the session again
  with password and code. (A `window.prompt()` was tried first: it blocks the
  page, whose connection with the server then times out after ~10 s.)

## Tests of 2026-11-15

Agent: a test agent on PC-LABORATORIO and on the Mint VM, the installed service
of PC-LABORATORIO (this build, through alexbn.ddns.net). Viewers: Mint (Linux),
PC-LABORATORIO (Windows), and a viewer of 0.27.0.

- Allowed computers: a list without the Mint viewer refuses its permanent
  password and accepts the temporary one; with "Also with the temporary password"
  both are refused; with the Mint's ID both work. A broken `access.json`: the
  permanent password refused with its message, the agent's log says why.
- Profile "View only" (keyboard and mouse, files off): the session gets
  `input: false, files: false`, nothing listed as switched off by the person.
- Two-factor code: right code accepted; the same code again refused; the box in
  the window on Windows (typed through UI Automation) and on Linux (typed after a
  click into the field); 0.27.0's viewer told to update; after the wrong codes
  the permanent passwords are refused for a while.
- Windows service: rules saved with `nuvira access save` (the file gets the
  folder's rights: administrators and SYSTEM), then allowed list + profile + code
  together from the Mint. The app showed the rules (from the agent), a profile
  removed and "Save the rules" pressed through UI Automation, the UAC prompt
  answered from the Mint's viewer (the service's agent shows the secure desktop):
  saved, the rest kept. The code turned on again from the app (QR code and key
  shown, code confirmed): the old secret's codes refused, the new one's accepted.

- Linux sign-in screen (Mint, LightDM): the app started inside the session,
  "Save the rules" → polkit's password prompt (answered) → `/var/lib/nuvira`
  got `access.json` (root's, 0600) next to the password's hash; switched to the
  greeter (`dm-tool switch-to-greeter`), the greeter's agent asked PC-LABORATORIO's
  viewer for the code and then let it in. Rules removed at the person's side: the
  next system copy removed root's `access.json` too. (The system part of 0.27.0
  does not know the file and leaves it there; its agent ignores it.)
- Web client (Pro test server, Firefox on the Mint through `localhost`): the code
  asked in the page's box, typed 30 s later: the session opened.

On the Mac mini M1 (Scaleway, macOS 27.2.1, 2026-11-16; app built there from the branch, signed with a fixed test identity) (unattended access installed from the app, the LaunchAgent; the
app window made bigger to reach the rules):
- computers allowed: "111 222 333" alone saved → PC-LABORATORIO refused ("This
  computer does not accept connections from yours"); LAB added → allowed;
- profile "Solo vista" without keyboard and mouse → its password gave a session
  with `input: false`;
- two-factor code: set up with the QR code's key, confirmed, saved; a wrong code
  refused ("Wrong verification code"), the right one let in;
- found and fixed: an entry added while an earlier save waited for the
  administrator's prompt (the sign-in screen's copy) was lost when that save
  ended.

GDM and SDDM sign-in screens, 2026-11-16 (the branch's packages installed: the
.rpm on Fedora 44, managed installation, public server; the .deb on Kubuntu 26.04,
managed installation, the NAS's server). The rules were written in root's folder
(`/var/lib/nuvira`) with `nuvira access save --dir` as root, as the app's polkit
copy does (its prompt cannot be answered from here on GNOME/KDE Wayland; the copy
itself was tried on Mint): a profile "Vista" without keyboard and mouse and a
two-factor code. Automatic login suspended for the test, the display manager
restarted: the greeter's agent registered, and from PC-LABORATORIO:

| | Wrong code | Right code |
|---|---|---|
| SDDM (Kubuntu, KDE Wayland) | "Wrong verification code" | session, `input: false`; screenshot: SDDM's sign-in screen |
| GDM (Fedora, GNOME Wayland) | "Wrong verification code" | session, `input: false`; screenshot: GDM's user list |

Rules removed and automatic login put back afterwards on both.

Web client on 2026-11-16 (the Pro test server running on the Mac mini (Scaleway); Safari 27 on that Mac (`http://localhost:21216/web/`), Chrome 157 on PC-LABORATORIO (a test profile with the test server treated as a secure origin, driven through its DevTools protocol)): a test agent with the code: the page's box,
a wrong code refused ("Wrong two-factor code"), the right one let in; the same in
Chrome.

The sign-in screen's copy on macOS, 2026-11-16 (the test app with the keyboard
driver's package inside, as the signed one): the app's settings, profile "Vista"
without keyboard and mouse added, "Save the rules" → macOS 27's "Allow
administrator access for a script started by NuviraHub?" → password → "Rules
saved", root's copy in `/Library/Application Support/NuviraHub/access.json`; the
first time macOS also asked to allow the Karabiner driver extension (System
Settings, Login Items & Extensions; enabled). The person signed out
(`launchctl bootout gui/501`): at the login window the sign-in agent (root) let
PC-LABORATORIO in with the profile's password ("access with the permanent password
of a profile profile=Vista off=[input]", `input: false`, the screenshot shows the
login window) and refused a wrong one. macOS 27 asked once, at the login window,
to let `nuvira` bypass the private window picker (Allow).

Not tried yet: the polkit prompt itself on GNOME and KDE.

## Tests of 2026-12-21 (accounts and the server's lists)

NUC, headless (local Pro server, synthetic agent, headless viewer): every case of
the server's refusal (with and without an account, permanent and temporary
password: the agent never heard of them), a listed account, member and ID let
in, the list sent live and taken away live, kept in its file and read back at a
start without the server, the computer's own entry "Lucia". Web console in
headless Chromium and Firefox in the 5 languages.

Linux, Ubuntu 26.04 VM: the branch's app in two sessions of their own on virtual
X displays (own home, D-Bus and runtime folder; a stand-in for `systemctl
--user` ran the unit's agent inside that session, so the person's systemd was
not touched), clicked with xdotool; Pro server built for Linux on the VM:

- the app's field: "Lucia" added as an account entry, shown "Lucia-tech —
  account Lucia", saved to `access.json`; removed with Remove and saved again;
- mario signed in to the app: refused by the computer ("This computer does not
  accept connections from yours"); lucia let in (case ignored); mario with the
  temporary password and the confirmation let in; with "Also with the temporary
  password" refused at once, no question at the computer;
- the console's list (mario only): mario let in, lucia refused by the server;
  the list's IDs arrived live on the computer; server stopped: the viewer's ID
  listed is let in on the local network, not listed refused there with the same
  text;
- web client (headless Chromium and Firefox through an SSH tunnel, so on
  localhost): not signed in, refused with the same text ("Questo computer non
  accetta connessioni dal tuo" in Italian); signed in as mario, session;
- Kubuntu 26.04 VM: `nuvira access save --dir` with an account entry and `nuvira
  access show`, the branch's agent (synthetic picture) on the same server:
  lucia from the Ubuntu VM refused, mario let in;
- session log: refusals by the lists and by the computer's own list are
  "denied, not allowed".

Found and fixed: the viewer went on to the local network after the server's
refusal and showed the local network's vague text; the app's own agent left its
listener and announcement on the local network running after unattended access
was installed (direct connections reached it with the old agent's passwords, and
the service agent's announcement collided with it); the field's placeholder was
cut off.

Windows, the same day (PC-LENOVO-ALE, Windows 11; the installed 0.99.17 service
replaced by the branch's build for the test and put back afterwards; the
branch's app started as a test instance next to it; test server on VM .41):
`nuvira access save` on the service (an account and an ID) is applied: the
listed ID and the listed account get in, an unlisted ID and another account
are refused ("not allowed"). The app's field adds "Lucia-tech — account Lucia";
"Save the rules" from the app (started as administrator, so with no UAC
question) writes the service's rules, and the service then admits lucia and
refuses mario. The app shows "Your ID as technician" (954 227 702) under "Your
ID" with its copy button; an agent whose list holds that ID lets the app in and
logs that same ID. Refused by the console's list, the Windows viewer says "This
computer does not accept connections from yours" and does not try the local
network. On Linux (VM .41) the shown technician ID is the one the agent logs,
both when kept from earlier sessions and when learnt on a new data folder; an
ID-only list admits the shown ID and refuses another. On Windows 11 (2026-12-21,
the app run as administrator from Program Files, so no UAC question): before the
install the app's own agent was reached directly on the LAN; "Install on this
computer" started the service's agent, and 0.3 s after it announced itself the
app's agent stopped with its local-network part (its port closed, its ID gone
from mDNS, nothing to connect to with its old password), while a direct LAN
session to the service's agent worked. The person's real app on this build shows
"Your ID as technician" under "Your ID" (matching its `viewer.lan-id`) and the
"Allowed to connect" field. Not tried: the UAC prompt itself (secure desktop),
and the app's agent on the LAN when the program runs outside Program Files
(no firewall rule for that path).

## Known limits

- The ID a viewer is known by is its viewer key's (`viewer.key`), not the "Your
  ID" of the app's own computer (the device key's). Since 2026-12-21 the app
  shows it under "Your ID" as "Your ID as technician", with its own copy button
  (also when the app can only control others), and the help texts of the
  computer's list and of the console's list say to enter that one. The app keeps
  it per server (`viewer.lan-id`, written at every session); when there is none
  for the server it is on, the viewer key registers once to learn it, as a
  session would. The mobile apps and the web client do not show theirs: for the
  web client, list the account it is signed in with.
- An account in the computer's own list is matched by name: renaming the account
  on the server leaves the old name in the list (the console's lists keep the
  account itself).

- On Linux the box for the code does not take the keyboard by itself: a click
  into it first (Windows: it does).
- A terminal-only session (`--terminal`) has no window to ask the code in: give
  it with `NUVIRA_CODE`.
