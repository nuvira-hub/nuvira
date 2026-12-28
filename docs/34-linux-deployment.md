# NuviraHub — Linux installation for the whole computer (Ansible, Puppet, Salt, scripts)

For organisations that install software on many Linux computers at once: the `.deb` or `.rpm` package plus one command as root, or a policy file put there before the package, and the computer can be reached with a permanent password from then on, with nobody signing in first. It is the Linux side of the Windows MSI package and policies ([30-msi-deployment.md](30-msi-deployment.md)).

## The command

```text
sudo nuvira service deploy [--server HOST[:PORT]] [--server-key FINGERPRINT] [--password-hash HASH | --password-file FILE] [--profile CODE]
sudo nuvira service deploy --remove
nuvira service password-hash
```

- **Options**, all optional, as the MSI properties. `--server`: the NuviraHub server; without it a first installation uses the public server and a later one keeps the server in place. `--server-key`: its certificate fingerprint (otherwise each person's agent remembers the first one it sees: pass it). `--password-hash`: the permanent password as a hash, from `nuvira service password-hash` (it asks for the password); `--password-file`: the password in clear text in a file, deleted after reading. Without either the password in place is kept, or one is generated and printed once. `--profile`: code of a customised installer profile of a NuviraHub Pro server.
- **How options are read** (since the review, APP-5): `--name value` and `--name=value` both work. A typo or an option the command does not take (`--sever`, `--pasword-file`), an option given twice, a missing value or another option where a value is due (`--server --server-key FP`) stop the command with an error and change nothing; up to 0.28.0 they were ignored, and `--server=HOST` silently installed the computer on the public server. `deploy --remove` takes no other option. The command prints the server it installed with (`server: connect.nuvirahub.dev (NuviraHub's public server)` when no `--server`, policy or earlier installation gave one), so a script's log shows it.
- **Password file** (APP-20): its text, without spaces at the ends, must have at least 8 characters, as in the app; otherwise the command stops (an empty file used to store a password that could never be used with `install`, or was silently replaced by a generated one with `deploy`). The file is deleted after reading either way.
- **Password hash** (APP-7): `--password-hash` and the policy's `password_hash` must be hashes `nuvira service password-hash` makes: `pbkdf2-sha256$<iterations>$<salt>$<hash>` with 100,000 to 10,000,000 iterations, at least 16 bytes of salt and 32 bytes of hash. Anything else (a hash cut short in a copy and paste, a password in clear text) is refused by `deploy`, ignored in a policy with a warning in the log, and matches no password.
- **Again** (or from the package's update) it keeps what it is not given: ID, password, server.
- **Over a person's own installation** (the app's "Install on this computer" with the administrator password, which copied that person's ID into `/var/lib/nuvira`): the computer keeps that ID, and that person's own installation gives way at their next sign-in.
- **Remove**: `deploy --remove`, or removing the package. The computer keeps its ID, password and server in `/var/lib/nuvira` for a later installation, as Windows keeps `%ProgramData%\nuvira`: delete the folder to forget them. The policy file stays. Removing the package also quits what still runs from it (`nuvira service end-running`): the app in every session (in the tray or open), its viewers and the agents of people's own unattended access; `deploy --remove` alone leaves the app running, since the package (and the app's start at sign-in) stays installed.

**One password per computer.** The agent runs as the person at the computer, with a copy of the computer's key and of the password's hash: whoever can sign in there can learn that computer's permanent password (a changed agent receives it when a technician connects). Give each computer its own password, or access profiles with two-factor codes and a list of who may connect; never the same password for computers of different people.

## What is installed

Unlike the person's own installation (a systemd user service, docs/20), the ID belongs to the computer:

| What | Where | For |
|---|---|---|
| Device key, password hash, settings | `/var/lib/nuvira` (root only) | the computer's ID |
| System service `nuvira-signin.service` | `/etc/systemd/system` | the sign-in screen, and handing the ID to the person at the computer |
| User unit `nuvira-agent.service` | `/etc/systemd/user` | the agent in each person's session, as that person |
| Autostart entry | `/etc/xdg/autostart/nuvira-agent.desktop` | at sign-in, gives the session's display and D-Bus to systemd |
| State for the app | `/etc/nuvira/managed.json` (readable by all, no password) | the app shows "Installed by your organisation", the server fixed |
| Pro customisation | `/etc/nuvira/branding.json` | name, logo, colours, contacts of the profile |
| GNOME extension, printer | as with the person's installation | lock and sign-in screens, remote printing |

**One agent at a time.** The system service follows who is at the computer (the active session of `seat0`, from logind):
- sign-in screen: its agent as root (X11), as GDM's user (Wayland) or as SDDM's user through KWin (Wayland), as before;
- a person's graphical session: a copy of the key, the server and the hash in `/run/nuvira-session-<uid>` (that person's only, in memory), then `nuvira service start` as that person, in their systemd: the agent runs as them, so it sees their screen, their files, and opens their terminal;
- another session becomes active (switch user, sign out): that agent stops and its copy is removed.

On GNOME the agent uses GNOME's own remote desktop API, which asks nothing: no click at the computer is needed, also after the first installation. On other Wayland desktops (KDE) the portal asks the person at the computer once. On GNOME the lock screen works at once (the extension is in the system's folder before the person signs in).

What a person signed in at the computer can read is their copy of the key and of the hash, while they are signed in (their agent runs as them), as with their own installation; the hash is the same as in the policy file, so use a long random password.

## Policies

The settings can come from a file instead, also for computers already installed: `/etc/nuvira/policy.json`, root's and writable by root only (otherwise ignored):

```json
{
  "server": "nuvira.example.com",
  "server_key": "ab12…",
  "password_hash": "$argon2id$…",
  "profile": "K7Q2M9X4P1RT",
  "no_tray": false,
  "error_reports": "user",
  "error_reports_project": "user"
}
```

`no_tray: true` hides the app's status icon except during a session ([53](53-tray-icon.md)); the app reads it every minute and the service is not started again for it.

`error_reports` and `error_reports_project`: `on`, `off` or `user` (also `true`/`false`): whether the crash reports of the computer's programs go to its NuviraHub server, and also to the NuviraHub developers, above the person's choice in the app (shown locked, "Set by your administrator"); `user` or absent, the person decides ([54](54-error-reports.md)). Read when a report is sent; the service is not started again for them. The packages have no page: without the policy the app asks the person once at its first start.

All keys optional. They win over the command's options and the settings in place. The system service reads them when it starts and checks them every minute: when they change it starts again (systemd, within 5 seconds) with the new settings, and the person's agent with it. Removing a key (or the file), as on Windows (decision of 2026-12-04):

- **`server` (with `server_key`, as a pair) and `password_hash` keep their last value on the computer**: removing the key keeps the last value, otherwise the computer would no longer be reachable by the technicians. They are saved in `/var/lib/nuvira/signin.json` (the hash in `/var/lib/nuvira/service.env`) and `/etc/nuvira/managed.json`; the service's journal (`journalctl -u nuvira-signin`) says so once, e.g. `no longer set by the policies: keeping server=nuvira.example.com`. To change them put the new value in `policy.json` (e.g. another `server` and `server_key`), or remove the keys and run `sudo nuvira service deploy --server HOST --server-key FINGERPRINT`; `sudo nuvira service deploy --remove` ends the managed install.
- **Every other key** (`profile`, `no_tray`, `error_reports`, `error_reports_project`, and those to come) works as a classic Group Policy: removing it brings back the local setting. The policy's value is never saved over the installation's own (`deploy --profile`, kept in `signin.json`); `managed.json` shows the one in force, and the journal says e.g. `no longer set by the policies: back to the local setting profile=(none)`. The Pro customisation goes back with it (the installation's own profile is fetched, or `/etc/nuvira/branding.json` goes). Installations of versions before this change saved the policy's `profile` over their own: there the last policy profile stays as the local one until `deploy --profile` sets another. The app reads the same file: the server field is fixed, with "set by your organisation's policies".

**With the package.** If `/etc/nuvira/policy.json` is there when the package is installed, the package's script runs `nuvira service deploy` by itself: with Ansible, copy the file, then install the package. Every update of the package runs it again (the installation follows the new program).

```yaml
- name: NuviraHub policy
  ansible.builtin.copy:
    dest: /etc/nuvira/policy.json
    content: '{"server": "nuvira.example.com", "server_key": "{{ nuvira_key }}", "password_hash": "{{ nuvira_hash }}"}'
    owner: root
    mode: "0644"
- name: NuviraHub
  ansible.builtin.apt:
    deb: https://nuvira.example.com/download/nuvira_amd64.deb
```

## The app on such a computer

Settings → Unattended access shows "Installed by your organisation for the whole computer…", with no Install or Remove; the server cannot be changed. The ID and the temporary password are the service's, as with the person's own installation.

## Reaching a person's systemd

The system service talks to each person's systemd as that person, with their runtime folder (`/run/user/<uid>`: `systemctl --user`, `systemd-run --user`). `systemctl --user --machine=<user>@.host`, which goes through systemd-machined, failed on Fedora 44 ("Transport endpoint is not connected"): the earlier stop of the person's agent at the sign-in screen used it and failed there without a word; it now goes the same way.

## Tests of 2026-11-08

Fedora 44 (GNOME, Wayland), alessandro's own installation in place (user service + system part, server alexbn.ddns.net, ID 341 019 207); the program of the branch in `/usr/bin/nuvira`, viewer on the NUC through the server:
- `sudo nuvira service deploy` with no options: server and ID kept, alessandro's agent stopped; the system service handed the copy to his session (`/run/nuvira-session-1000`, his, 0700) and started the unit from `/etc/systemd/user`; his own unit and autostart entry removed by `service start`. Registered again as 341 019 207.
- `/etc/nuvira/policy.json` with a new password hash: within the minute "the organisation's policies changed", the service started again, the agent with it; the viewer got in with the new password (GNOME's API, no dialog at the computer).
- Signed out: the copy removed and that agent stopped, the GDM agent took the same ID; GDM seen from the viewer. Signed in again (automatic login): the copy handed over, GDM's agent ended.
- Locked: the extension, enabled at sign-in from the system's folder, kept the session open; the lock screen seen and woken from the viewer.
- App: connected to the service's agent with the computer's ID; Settings showed "Installed by your organisation…", the server fixed, no Install or Remove.
- The packages' scripts run by hand (`preremove.sh 0`, `postinstall.sh 1`, no package built): removed everything but `/var/lib/nuvira` and the policy file; with the policy file there the script installed again by itself, same server and ID.

Not tried then: Ubuntu and Mint, a real `.deb`/`.rpm` built by the CI, two people switching user, KDE (portal dialog), a Pro profile. KDE was tried on 2026-11-09 (Kubuntu, see 20-linux.md).

## Tests of 2026-11-10 (Ubuntu and Mint, the CI's `.deb`)

The `.deb` of main (4c581d7, built by the CI) on Ubuntu 26.04 (GNOME on Wayland, GDM) and Linux Mint 22.3 (Cinnamon on X11, LightDM), both with automatic login. Before: Ubuntu with no package and the person's own installation of a test program on the public server (ID 905 783 888); Mint with the 0.21.1 package and the person's own installation plus the system part on alexbn.ddns.net (ID 780 221 705).
- `apt-get install` of the package, no policy file: printer and root's timer installed, no installation for the whole computer by itself.
- `sudo nuvira service deploy --server 192.168.178.12 --password-file …`: system service and the unit in `/etc/systemd/user` active, the person's own unit and autostart entry removed, the copy in `/run/nuvira-session-1000` (alessandro's, 0700), the agent running as alessandro with `--identity` there; `managed.json` with the server. Ubuntu registered as 300 633 898 (another server, so another ID), Mint kept 780 221 705.
- With the permanent password, 12 s from the other VM: direct path, 1280x800, first picture in about 2 s, median latency 8 ms; Ubuntu's desktop through GNOME's API with no dialog.
- Root's timer started by hand: "up to date (0.21.1, server 192.168.178.12)" on both.
- Signed out (`loginctl terminate-session`): the copy removed, the greeter's agent registered with the same ID within a second (GDM's user on Ubuntu, root on LightDM's X display on Mint); GDM's and LightDM's forms seen from another VM.
- Restarted: automatic login, the ID handed to the person's agent again about 10 s after the boot, same IDs.
- Afterwards `deploy --remove` and the earlier installations put back (Ubuntu without the package), same IDs as before.

Seen on the way, not about this: a viewer started on Kubuntu after a restart waited for the locked KWallet for its own key (`viewer.key`) for the whole test instead of falling back to the file as the app does (20-linux.md, "To do").

## Tests of 2026-11-13 (user switching, policy before the package)

- **Two people, Fedora 44** (GNOME, GDM; installed for the whole computer, public server, ID 462 631 005, a test password through `policy.json`): a second account `nvtest`; from alessandro's session GDM's greeter opened for another user (`CreateTransientDisplay`), its agent kept the ID and the viewer saw the user list; clicked `nvtest` and typed its password from the viewer (`--click-at`, `--type-keys`): the ID handed to nvtest's agent (`/run/nuvira-session-1001`, nvtest's, 0700; alessandro's copy removed), the viewer saw nvtest's first sign-in (GNOME's welcome) with no dialog. Back to alessandro (`loginctl activate`): within half a second "the person's session is no longer the active one: its agent ends uid=1001", the ID handed to uid 1000, alessandro's desktop seen. Afterwards nvtest removed and the policy file put back.
- **Policy first, then the package (the Ansible way), Ubuntu 26.04**: `/etc/nuvira/policy.json` with server, fingerprint and a password hash, then `apt-get install ./nuvira-linux-x64.deb` (the 0.24.0 release): the package's script installed for the whole computer by itself (`managed.json` with the policy's server and fingerprint, system service active, the agent as alessandro), and the policy's password worked. But the script also printed "permanent password: …", made up before the policy was applied, which did not work: fixed (the policies are read first, also on macOS); with the fix a deployment from nothing with the policy prints no password and the policy's one works. Afterwards `deploy --remove`, the folders removed and alessandro's own installation put back.

## See also

- Macs: the same through a `.pkg` and a `.mobileconfig` profile: [35-macos-deployment.md](35-macos-deployment.md).
- The device key in `/var/lib/nuvira` is protected with systemd-creds (TPM 2.0 when present, plus the host key); the copies handed to the sessions are plain files of that person only ([36](36-device-key.md)).

## Test of 2026-12-04 (removing a key of policy.json)

Ubuntu 26.04 VM, debug build of the branch, `deploy --server <NAS>:21116`, NAS Pro server with two profiles ("Local", "GPO"). `policy.json` with server, key, hash and profile: applied within a minute, the GPO profile's customisation fetched, `signin.json` without the policy's profile. `profile` removed with no local profile: `back to the local setting profile=(none)`, `branding.json` gone. `deploy --profile <local>`, then the policy's profile again: the policy's wins; removed: the local one and its customisation back. The file deleted: `keeping server / server_key / password_hash`, the values in `signin.json`, `service.env`, `managed.json` and in the agent's copy; the local profile back. Afterwards removed and the person's own installation put back.
