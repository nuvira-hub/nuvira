# NuviraHub — Tray icon

[← Index](README.md)

The app has an icon in the **notification area** of the Windows taskbar, in the
**menu bar** on macOS and in the **top bar or panel** on Linux (a
StatusNotifierItem). It shows at a glance whether this computer can be reached and
whether a technician is connected now, and its menu does the common things
without the main window. The service's agent (unattended access) has no desktop
and no icon: the icon is the app's, in the person's session.

## The icon and its menu

| State | Icon | Second line of the menu |
|---|---|---|
| Registered on the server | the NuviraHub icon | Ready |
| A technician is connected | with a green dot (on macOS a dot in the shape) | Session with *name* since *HH:MM* |
| Not registered, service stopped, link with the service lost | grey and faded | Not reachable |

With a customised program (NuviraHub Pro installer, [18](18-installer.md)) the
icon is the customisation's logo and the menu uses its name. On macOS the
standard icon is a monochrome *template* image, which follows the light or dark
menu bar (a customised logo keeps its colours).

The menu: a header with the name and the ID (not clickable), the state, then
**Copy ID**, **Open NuviraHub**; during a session **End session** and **Chat**
(opens the chat of the window); **Ask for support** with a NuviraHub Pro server
that has the support queue, while the computer is reachable and no session is in
progress (opens the window on the request form); **Quit NuviraHub**. With the
service installed it reads "Quit NuviraHub (unattended access stays on)":
quitting closes the app only, the service's agent keeps running and the computer
stays reachable. Without the service the app's own agent ends with the app.

Windows: a left click opens the window, a right click the menu. The icon of a new
program sits in the overflow area (the `^`) until the person drags it next to the
clock. macOS: a click opens the menu. Linux: the menu only (the desktops give the
program no click of its own).

The icon follows the app's state: it changes within a second of a session
starting or ending, and within a few seconds of the service stopping or the
server going away.

## Closing the window

While the icon is shown, the window's close button hides the window and the app
keeps running (as AnyDesk and TeamViewer do). The first time, the window says so
("NuviraHub keeps running after you close the window: its icon is in the
notification area…") and hides after OK; this is remembered in the app's data
folder (`tray-notice-shown`). Where no icon can be seen (the policy below, Linux
without a StatusNotifierItem host) closing quits the app as before.

On macOS (since 0.99.17) a click on the Dock icon, opening NuviraHub from Finder,
Spotlight or Launchpad, or `open -a NuviraHub` also brings a hidden window back,
as the menu's Open does (Tauri's `RunEvent::Reopen`). Before, they did nothing,
and with the icon hidden by the organisation (below) the window of an app started
at login could not be opened at all. Tried on a Mac mini M1 with macOS 26.7.4
(2026-12-16): Dock click and `open -a` showed the window, at login and after
closing it to the menu bar.

After an automatic update the app with its window hidden restarts by itself on
the new program (since 0.99.17; a window minimised in the taskbar or the Dock is
not taken away: the update bar offers Restart): [19-updates.md](19-updates.md#the-open-app).

## Start at sign-in

On computers with unattended access installed the app starts hidden at every
sign-in (`nuvira --hidden`: only the icon), so that the icon is always there.
Started with `--hidden` on a computer **without** the service, the app closes at
once (the portable use and a run-once program are never started at sign-in), and
an app already open is left as it is.

- **Windows**: `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Run`, value
  `NuviraHub` = `"C:\Program Files\nuvira\nuvira.exe" --hidden`, for every user.
  Written by `nuvira service install` (the MSI, the setup, the app's Install, and
  every automatic update, so installations made before this version get it at
  their next update) and removed by `service uninstall`.
- **macOS**: the system LaunchAgent `io.github.nuvira-hub.nuvira.app-at-login`
  (`/Library/LaunchAgents`, `RunAtLoad`, not kept alive: Quit lasts until the next
  login), written by `nuvira service deploy` (the `.pkg`) from the next login on
  and removed by `service deploy --remove`, which also quits the app in every
  session.
- **Linux**: `/etc/xdg/autostart/io.github.nuvira-hub.nuvira.desktop`
  (`Exec=/usr/bin/nuvira --hidden`) in the `.deb` and `.rpm` packages, removed
  with them. The `tar.gz` installs no autostart entry.

## Hiding the icon (organisations)

The icon can be turned off for managed computers; **while a session is in
progress it is shown anyway**, so that the person at the computer sees that
somebody is connected and can end the session.

- Local policy, read by the app every minute (a change does not restart the
  service):
  - Windows: Group Policy / Intune "Hide the icon in the notification area"
    (`deploy/windows/policy`), DWORD `NoTray` = 1 under
    `HKLM\SOFTWARE\Policies\nuvira` ([30](30-msi-deployment.md#policies-group-policy-intune));
  - Linux: `"no_tray": true` in `/etc/nuvira/policy.json` ([34](34-linux-deployment.md#policies));
  - macOS: key `NoTray` (boolean) in the managed preferences of
    `io.github.nuvira-hub.nuvira` ([35](35-macos-deployment.md)).

  Removing the policy brings back the local setting (the icon is shown again):
  the app reads the value live and never saves it, as for every policy other
  than the server and the permanent password.
- NuviraHub Pro rule "No NuviraHub icon in the notification area" (`Policy.no_tray`,
  field 22), a rule of the computers like `no_lan_discovery`: web console and the
  app's administration, sent by the server with the other rules
  (`AgentEvent::Rules.no_tray` to the app). The app knows it only through the
  agent, so it remembers the last value received, with the server it came from,
  in `tray-rule.json` in its data folder (only while the rule is on): read before
  the icon is made, it keeps the icon hidden from the first instant of a start and
  while the agent cannot be reached (service stopped, link lost), until the agent
  sends the rules again. Another server does not use it (a server change shows the
  icon until that server's rules arrive); the rule off removes the file.

## Linux: desktops without a host

The icon needs a StatusNotifierItem host on the desktop (D-Bus
`org.kde.StatusNotifierWatcher`): KDE Plasma, Cinnamon, XFCE, MATE, Budgie and
Ubuntu's GNOME (its AppIndicator extension) have one. **Fedora and other stock
GNOME desktops have none** unless the person installs the extension
"AppIndicator and KStatusNotifierItem Support" (Fedora:
`gnome-shell-extension-appindicator`, enabled from the next login; Debian: the same
package, extension `ubuntu-appindicators@ubuntu.com`). Without a host
there is no icon and nothing replaces it: the app works as before (requests and
the session strip still open the window), closing the window quits it, and its log
says once `no StatusNotifierItem host on this desktop (stock GNOME without the
AppIndicator extension?)`. The app checks again every 10 seconds.

The icon is drawn by `libayatana-appindicator3` (loaded at run time): the `.deb`
recommends `libayatana-appindicator3-1`, the `.rpm` `libayatana-appindicator-gtk3`
(weak dependencies: apt and dnf install them by default, `dpkg -i` and `rpm -U` do
not, and an update never fails for them). Without it (also the `tar.gz`) the app
starts with no icon, the log says `no status icon: libayatana-appindicator3 is
not installed` (and, where the desktop has a host, `StatusNotifierItem host found,
but no status icon`), and closing the window quits the app.

## Code

- `client/app/src/tray.rs`: the icon (Tauri `tray-icon`), its images (made at
  start from `icons/128x128.png` or the customisation's logo), the menu, the
  close-to-icon, `--hidden`, the policy and the Pro rule, the Linux host check.
  `NuviraApp::update` hands it every new state; a 2 s timer looks at the language,
  the policy (every minute) and the Linux host.
- `client/app/ui/tray.js` and the `tray-notice` dialog in `index.html`: Chat, Ask
  for support and the first close notice.
- `client/service/src/policy.rs` (`no_tray`, `same_for_service`),
  `install.rs` (Run key), `managed_mac.rs` (LaunchAgent),
  `client/app/linux/nuvira-autostart.desktop` and `nfpm.yaml`.

## Tried

2026-12-04, branch `feature/tray-icon` over 0.99.8, sessions opened from the NUC
with `nuvira viewer <ID> --view-only --duration N`. Every machine was put back to
the official 0.99.8 afterwards.

- **Windows 10, PC-LABORATORIO** (the branch's `service install` over its 0.99.8
  service, NAS server; Italian): the icon in the overflow area; menu "NuviraHub —
  ID 260 905 122 / Pronto / Copia ID / Apri NuviraHub / Chiedi assistenza (Pro
  server with the queue) / Esci da NuviraHub (l'accesso non presidiato resta
  attivo)". Session: state "Sessione con PC-STUDIO-NUC dalle 12:30" and the green
  dot within a second of the viewer connecting, Termina sessione and Chat in the
  menu, Chiedi assistenza gone; **End session** closed the viewer ("closed by the
  remote computer" 35 s into a 180 s session); **Chat** opened the chat with the
  field focused; **Ask for support** opened the form with the name field focused;
  **Copy ID** put `260905122` on the clipboard; a left click opened the window;
  **Quit** closed the app with `service run` and the agent still running. Service
  stopped: grey icon and "Non raggiungibile" at once, Ready again 2 s after it
  started. Close button: the notice once (text checked through WebView2's DevTools),
  OK hid the window (process still running), Open from the menu brought it back, a
  second close hid it without the notice. `--hidden`: window hidden, icon there; a
  second `--hidden` start left it hidden and closed. Run key written by
  `service install` and removed by `service uninstall`; `--hidden` without the
  service: closed at once ("started hidden without the service installed").
  Policy `NoTray` = 1: icon hidden within the minute, shown during a session and
  hidden again at its end, closing the window quit the app; setting and removing it
  did not restart the service. Customisation (a `branding.json` with an orange logo
  and name "Rossi IT"): the logo as the icon, "Rossi IT — Pronto" as the tooltip,
  "Apri Rossi IT", "Esci da Rossi IT…".
- **Windows 11, PC-LENOVO-ALE** (the branch's `service install` over its 0.99.8
  service, NAS server; Italian; 1366x768 at 100 % and 125 %, the panel's maximum):
  the app started with `--hidden` (no window) and its icon in the overflow area;
  pinned next to the clock as well. Light and dark taskbar at 100 % and 125 %:
  normal, green-dot and grey icons all legible (screenshots); the menu follows the
  apps' light or dark mode. Menu "NuviraHub — ID 741 252 830 / Pronto / Copia ID /
  Apri NuviraHub / Chiedi assistenza / Esci da NuviraHub (l'accesso non presidiato
  resta attivo)"; tooltip "NuviraHub — Pronto". Session from the NUC: "Sessione con
  PC-STUDIO-NUC dalle 13:44" and the green dot within 2 s of accepting, Termina
  sessione and Chat in the menu; **Chat** opened the chat with the field focused;
  **End session** closed the viewer ("closed by the remote computer"); the icon
  back to Ready within a second of the session ending (from the menu or from the
  viewer). Service stopped: grey and "Non raggiungibile" within a few seconds,
  Ready again 2 s after the start. **Copy ID** put `741252830` on the clipboard; a
  left click and **Open** showed the window; **Ask for support** opened the form
  with the name field focused. Close button: the notice once, OK hid the window, a
  second close hid it without the notice. **Quit** closed the app with the
  service's agent running. `NoTray` = 1: icon gone in about a minute (also from the
  overflow area), shown with the green dot during a session and hidden again after
  it, closing the window quit the app, the service's process unchanged; removing
  the policy brought the icon back within a minute. As with other programs'
  icons (WireGuard checked), Windows 11 may draw the icon's tooltip over its open
  menu while the pointer stays on the icon.
- **Fedora 44 GNOME (stock), VM .49** (the branch's `.rpm`, managed installation on
  the public server): the package pulled `libayatana-appindicator-gtk3`; no icon
  and the log line `no StatusNotifierItem host on this desktop…`, the app connected
  to the service as usual. With `gnome-shell-extension-appindicator` installed and
  enabled and a restart (automatic login): the app started by the autostart entry
  (`/usr/bin/nuvira --hidden`), "status icon shown", the item registered with the
  watcher; menu read over D-Bus (dbusmenu) in every state; a session from the NUC
  showed "Sessione con PC-STUDIO-NUC dalle 12:49" with End session and Chat; End
  session clicked through dbusmenu closed the viewer; Quit left the agent running.
  Extension and libraries removed again, official 0.99.8 back (`rpm -qa` identical).
  The `tar.gz` program without libayatana: no icon, the log line, no crash.
- **Kubuntu 26.04 KDE Plasma Wayland, VM .187** (the branch's `.deb`, managed on the
  NAS server): after a restart the icon in the panel (screenshot), window hidden,
  menu with "Chiedi assistenza". `policy.json` with `no_tray`: icon gone from the
  panel (item Passive), back with the green dot during a session, hidden again
  after End session from the menu; removing `no_tray` alone brought it back without
  restarting the service. Quit left the agent running.

Also tried on 2026-12-04: **Ubuntu 26.04 GNOME Wayland** (the AppIndicator extension Ubuntu ships): icon in the top bar, menu, session state, close notice, `--hidden` started by the autostart entry after a reboot with automatic login, `no_tray` in `/etc/nuvira/policy.json` (hidden in 45 s without restarting the agent, shown during a session, back 34 s after the file was removed), also with the managed installation; the **Pro rule `no_tray` end to end** with a Pro server built from main: hidden within a second, shown during a session, back when the rule is off, no agent restart. GNOME Shell logs "unable to update icon: GdkPixbuf.PixbufError" at each icon change (Ubuntu's extension; the right icon is shown).

Also tried on 2026-12-04, later: **the Pro rule remembered by the app** (Ubuntu 26.04 GNOME, the app of main with this change, its agent in service mode on a Pro server of main): rule on, `tray-rule.json` written; agent stopped: the icon stayed hidden (item `Passive`, the app showing Unreachable); the app started again with the agent stopped: the item registered already `Passive` and was never `Active` (D-Bus trace and polling from the start); agent back: still hidden; rule off: shown within the same second and the file removed; the app started again with the rule off and the agent stopped: shown, grey.

Also tried on 2026-12-04: **a real sign-out and sign-in on Windows 11** (W11-NUVIRATEST, Windows 11 Enterprise 26300, domain member, local account; release build of main installed with `nuvira service install` over its 0.99.8 service, NAS server): the install wrote the Run key `NuviraHub` = `"C:\Program Files
uvira
uvira.exe" --hidden`; signed out (`logoff`), the sign-in screen did not sign in by itself, the password typed on it (VNC): about a minute after the sign-in `nuvira.exe --hidden` was running as the person in the new session, the desktop had no NuviraHub window, the icon was in the overflow area with the tooltip "NuviraHub — Ready" (screenshots), the app log `started hidden (start at login)`, `tray icon created`, state Ready. `nuvira service uninstall` removed the Run key (the service gone, program and data left); `--hidden` started then in the person's session (scheduled task, interactive) closed before the first 100 ms sample, exit code 0, log `started hidden without the service installed: not opening`. The VM was put back afterwards.

Also tried on 2026-12-04: **Linux Mint 22.3 Cinnamon X11** (VM, a person's own installation with her unattended access as a user service; the `.deb` of main built in an Ubuntu 22.04 container as the workflow does). On Mint the network applet depends on `libayatana-appindicator3-1`, so it was removed with `dpkg -r --force-depends` for the test: `dpkg -i` of the package over 0.99.6 succeeded without it; the app started with no icon in the panel, the log said `no status icon: libayatana-appindicator3 is not installed`, and closing the window quit the app. **Found and fixed**: the next log line said `status icon shown (StatusNotifierItem host found)`; now `StatusNotifierItem host found, but no status icon: closing the window quits the app`. With the library back, `apt install ./nuvira.deb` as an update from 0.99.6: the icon in Cinnamon's panel (its StatusNotifier host), the menu with a left and with a right click (name and ID, Ready, Copy ID, Open NuviraHub, "Quit NuviraHub (unattended access stays on)"), Quit closed the app and left her service's agent running. In clean Ubuntu 24.04 containers: `apt install ./nuvira.deb` installed `libayatana-appindicator3-1` (and its two libraries) with the package; with only the package's dependencies installed, `dpkg -i` succeeded and the library stayed absent.

Also tried on 2026-12-21: **Debian 13.8 GNOME 48** (VM from the netinst image, Wayland and Xorg; the released 0.99.18 `.deb` and one of main, NAS server). On stock Debian GNOME `apt install ./nuvira.deb` installed only the recommended `libayatana-appindicator3-1` (with `libayatana-indicator3-7` and `libayatana-ido3-0.4-0`): every dependency was already there under Debian's names. No StatusNotifier host: the log line `no StatusNotifierItem host on this desktop…`, closing the window quit the app; started by the autostart entry with unattended access installed, the app ran with no window and no icon, and opening NuviraHub again showed its window. Debian's `gnome-shell-extension-appindicator` has the UUID `ubuntu-appindicators@ubuntu.com`; once it was enabled the extension was active at once on Wayland (no new login), and the running app showed its icon within its 10 s check. Icon in the top bar, menu (name and ID, Ready, Copy ID: the ID on the clipboard, Open, Ask for support, Quit with the agent left running), session from a viewer (green dot, "Session with … since HH:MM", End session closed the viewer, Chat opened the chat), grey "Not reachable" with the service stopped, the close notice once, `--hidden` after a restart with automatic login, and `no_tray` in `/etc/nuvira/policy.json` (hidden within the minute, shown during a session, back within a minute of removing it, the agent not restarted). Also on GNOME on Xorg (icon, menu, session, Copy ID). The libayatana packages removed (on Debian nothing else needs them): `dpkg -i` succeeded, the log said `no status icon: libayatana-appindicator3 is not installed`, closing the window quit the app. Ubuntu's GdkPixbuf error was not seen.

Not tried: 150 % scale (the Lenovo's panel stops at 125 %); Debian with desktops other than GNOME; a customised logo and the Pro rule `no_tray` on Debian.

### Tried on macOS on 2026-12-05 (rented Mac mini M1, macOS 27.2.1, main of 2026-12-05)

Template icon in a light and a dark menu bar; the menu with the ID, the state ("Ready", "Session with PC-… since HH:MM" within seconds of a technician connecting), Copy ID (the clipboard had the ID), Open, Ask for support (Pro server), End session (the technician's window closed: "closed by the remote computer"), Chat, and Quit (the app ended, the LaunchAgent's agent went on). Closing the window: the notice the first time, not the second. The package wrote the LaunchAgent `io.github.nuvira-hub.nuvira.app-at-login` (`--hidden`, RunAtLoad, no KeepAlive) and removed the person's own installation; after a restart with automatic login the app ran hidden ("started hidden (start at login)") with its icon. `NoTray` in the managed preferences hid the icon in 27 s, showed it during a session and hid it again at its end; deleting the key brought it back within a minute. A Pro profile with a logo (`Profile` key): the logo as the icon and "Rossi IT" in the menu and the window after the app's next start. `nuvira service deploy --remove` removed the LaunchAgent.

Not tried on macOS: a display with a notch (the rented Mac has a virtual display) and the settings payload installed by hand in System Settings (needs the approval clicks).
