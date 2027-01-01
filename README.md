<h1 align="center">NuviraHub</h1>

<p align="center">
  <b>Open-source remote desktop you can host yourself.</b><br>
  Help someone at their PC, or reach your own computers, through a server that is yours, or the free public one.
</p>

<p align="center">
  <a href="https://github.com/nuvira-hub/nuvira/releases/latest"><b>Download</b></a> ·
  <a href="https://nuvirahub.dev">Website</a> ·
  <a href="deploy/README.md">Your own server</a> ·
  <a href="docs/README.md">Documentation</a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://nuvirahub.dev/img/app/en/connect-dark-900.webp">
    <img src="https://nuvirahub.dev/img/app/en/connect-light-900.webp" width="600" alt="NuviraHub: connecting to a computer by ID">
  </picture>
</p>

## Why NuviraHub

- **Your server, one container.** Signalling, relay and app updates in a single Docker image on one port (21116, UDP and TCP), for a NAS, a home server, a Raspberry Pi or a small VPS. Listed in Unraid Community Applications and in the TrueNAS apps catalog. Without a server of your own, the app uses the free public one.
- **End-to-end encrypted.** Sessions are QUIC/TLS between the two devices, authenticated with their Ed25519 keys, which the system protects where it can (DPAPI on Windows, the Keychain on macOS, Secret Service or systemd-creds on Linux). The server never sees the screen, the input, the clipboard or the files, not even when it relays the traffic.
- **Fast.** The two devices connect directly whenever the network allows it, over IPv4 or IPv6, and through the server's relay otherwise; on networks that block UDP, over WebSocket, on port 443 too, like a website. Capture and H.264 encoding stay on the graphics card. On a local network at 1920×1080: 16 ms median latency from capture to display with an NVIDIA RTX 4060 Ti, 27 ms with Intel Quick Sync ([how it was measured](https://nuvirahub.dev/en/features/)).
- **Windows, Linux and macOS.**
  - Attended support, with the person at the computer confirming.
  - Continue as administrator, on Windows, without installing: the person accepts and answers UAC, and the technician sees and controls permission prompts and administrators' windows until the session ends.
  - Unattended access on all three, also at the sign-in screen after a restart; on Windows including administrator prompts (UAC), the lock screen and Ctrl+Alt+Del, and sign-out, user switch and sign-in during the session (the window follows to the sign-in screen and into the next desktop); the locked screen on GNOME, and on macOS by typing the password.
  - Signed program (Certum on Windows, Developer ID and notarization on macOS) and signed automatic updates.
  - Installation on many computers: MSI and Group Policy or Intune on Windows, a package and an MDM profile on macOS, `.deb`/`.rpm` and one command on Linux.
- **On the local network too.** The app lists the NuviraHub computers of your network, to connect without typing the ID, and connects to them directly when the server cannot be reached, with the same ID and password checked on both sides (SPAKE2).
- **Everything a session needs.** Multiple screens, a window that opens at real size (1:1) when the remote screen fits, the remote resolution adapted to the window, clipboard with text, images and files, chat, a file manager with drag and drop and resumable transfers, files dragged from the remote desktop out of the window onto yours, drawing on the remote screen, remote audio and the technician's microphone, remote terminal, processes, services and system logs, the remote camera (view only, allowed by the person every time), printing on the technician's printer, session recording with its events (always announced to the person at the computer), privacy mode, remote restart, several technicians in one session, switch sides, and a local address book with names instead of IDs (every computer shown with its address book name and, under it, its computer name and ID).
- **Comes back by itself.** After a network loss the session reconnects for up to 2 minutes, also on the local network without the server, without asking the person at the computer again. With unattended access, after a restart the window waits for the computer and connects again, also when the restart was started at the computer itself (Windows).
- **An icon in the tray**, the Mac menu bar or the Linux panel: whether the computer can be reached, who is connected, and End session.
- **Error reports only if you want them**: off by default, sent to your own server and, with a second consent, to the developers, with paths, names and addresses filtered out.
- **The person at the computer stays in charge.** They can switch off keyboard and mouse, clipboard, files and the rest for the session; unattended access can be limited to allowed computers (or, with Pro, accounts), a two-factor code or access profiles; the computer can lock itself when the session ends, and sessions left without activity end.
- **Apps for Android and iPhone.** Control your computers from the phone, or share the phone's screen with a technician who helps you: on Android the technician can also touch and type, only if you allow it; on iPhone the technician can only watch and chat, because iOS does not allow remote control. On Android, touch and hold gives a right click and a session menu has the clipboard and files both ways, a screenshot, quality, sound and restart of the computer (iPhone: with its next version). Android: APK on the [download page](https://nuvirahub.dev/en/download/#android) now, Google Play later; iPhone: on the [App Store](https://apps.apple.com/app/id6849663799). Code in [mobile/](mobile/).
- **Five languages**: English, Italian, French, German, Spanish.
- **Free software** under the AGPL.

## Platforms

| | Controls other computers | Can be controlled | Unattended access |
|---|:-:|:-:|:-:|
| **Windows** 10 and 11 | ✅ | ✅ | ✅ |
| **Linux**, Wayland session (Ubuntu, Fedora) | ✅ | ✅ | ✅ |
| **Linux**, X11 session (Linux Mint, Xfce) | ✅ | ✅ | ✅ |
| **macOS** 13 or later | ✅ | ✅ | ✅ |
| **Android** 8.0 or later (64-bit) | ✅ | ✅ with consent, while the app is sharing | — |
| **iPhone**, iOS 16 or later | ✅ | view only (iOS does not allow control) | — |

Linux packages are `.deb`, `.rpm` and `.tar.gz`, for 64-bit Ubuntu 22.04, Linux Mint 21, Debian 12, Fedora 36 or later. On Wayland the system asks the person at the computer to allow remote control the first time; unattended access on GNOME uses GNOME's own remote desktop API and asks nothing. Tested with GNOME, KDE Plasma and Cinnamon.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://nuvirahub.dev/img/app/en/incoming-dark-900.webp">
    <img src="https://nuvirahub.dev/img/app/en/incoming-light-900.webp" width="420" alt="The person at the PC confirms the connection">
  </picture>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://nuvirahub.dev/img/app/en/address-book-dark-900.webp">
    <img src="https://nuvirahub.dev/img/app/en/address-book-light-900.webp" width="420" alt="Address book">
  </picture>
</p>

## Download

From the **[latest release](https://github.com/nuvira-hub/nuvira/releases/latest)**:

- **Windows**: `nuvira-setup.exe` (installer) or `nuvira.exe` (runs without installing); `nuvira.msi` for deployment with Group Policy or Intune ([docs/30-msi-deployment.md](docs/30-msi-deployment.md)). Signed with a Certum code signing certificate. Or from the terminal: `winget install NuviraHub.NuviraHub` (the installer, run silently).
- **macOS**: `nuvira-macos.dmg`, a universal app (Apple Silicon and Intel), signed and notarized by Apple. The first time, macOS asks to allow Screen Recording and Accessibility. `nuvira-macos.pkg` is for deployment with an MDM ([docs/35-macos-deployment.md](docs/35-macos-deployment.md)).
- **Linux**:
  - `nuvira-linux-x64.deb`: `sudo apt install ./nuvira-linux-x64.deb`.
  - `nuvira-linux-x64.rpm`: `sudo dnf install ./nuvira-linux-x64.rpm`.
  - `nuvira-linux-x64.tar.gz`: extract it and run `./install.sh`, which installs for your user only and needs no sudo.
- **Android**: the APK on the [download page](https://nuvirahub.dev/en/download/#android), signed by Google with the same key as the Google Play app (Google Play later). **iPhone**: on the [App Store](https://apps.apple.com/app/id6849663799).
- **Server**: `ghcr.io/nuvira-hub/nuvira-server` (linux/amd64, linux/arm64, also for a Raspberry Pi with a 64-bit system).

With no server set, the app uses the free NuviraHub public server `connect.nuvirahub.dev` ([terms](https://nuvirahub.dev/en/terms/), [privacy](https://nuvirahub.dev/en/privacy/)).

### Check what you downloaded

- **Windows**: right-click the file, Properties, Digital Signatures: the signer is **Open Source Developer Alessandro Blason**, certificate by Certum. In PowerShell: `Get-AuthenticodeSignature .\nuvira-setup.exe | Format-List Status, SignerCertificate` (Status must be `Valid`).
- **macOS**: `codesign -dv --verbose=2 /Applications/NuviraHub.app` shows `Developer ID Application: Alessandro Blason (2T2G3ULLTF)`; `spctl --assess --type execute -v /Applications/NuviraHub.app` answers `accepted`, `source=Notarized Developer ID`.
- **Linux packages, and the macOS files** (releases after 0.99.22): `gh attestation verify nuvira-linux-x64.deb --repo nuvira-hub/nuvira` ([GitHub CLI](https://cli.github.com)) says that this repository's workflow built the file, and from which commit.
- **apt and dnf repositories**: the key is "NuviraHub packages", fingerprint `DCC4 15B3 B0A1 7FF5 C60D  778E 6D61 4698 DDF9 000B`; see it with `gpg --show-keys --with-fingerprint /usr/share/keyrings/nuvirahub.gpg` ([docs/20-linux.md](docs/20-linux.md#package-repositories-apt-and-dnf)).
- **Automatic updates** are checked by the app itself, with a key built into it ([docs/19-updates.md](docs/19-updates.md)).

`SHA256SUMS.txt` in the release only tells whether a download is damaged, not who made it.

## Your own server

```yaml
services:
  nuvira-server:
    image: ghcr.io/nuvira-hub/nuvira-server:latest
    restart: unless-stopped
    ports:
      - "0.0.0.0:21116:21116/udp" # IPv4; for IPv6 see deploy/README.md
      - "0.0.0.0:21116:21116/tcp"
    volumes:
      - nuvira-data:/data

volumes:
  nuvira-data:
```

1. Run `docker compose up -d`.
2. Open port 21116, UDP and TCP, towards the server.
3. Enter the server's address in the app's settings. `http://<server>:21116/` in a browser shows the address to enter, the port to forward and the data to back up.

Back up the `nuvira-data` volume, with the server stopped: it holds the server's identity, which the apps pin. Backup, updating the server and going back, reverse proxies, Unraid templates and updates for your own devices are in [deploy/README.md](deploy/README.md).

## NuviraHub Pro

Some modules are part of NuviraHub Pro: a separate server image that needs a licence, while the app stays the same. The modules are:

- address books shared by a team, and who may connect to their computers (members, chosen accounts or computers);
- accounts and roles;
- central rules;
- web console, with the list of the devices (the technicians' apps too, if you want) and the removal of a device that is offline for good;
- two-factor authentication;
- single sign-on, for everybody or only for the members of a group;
- session log, with the recordings kept on the server and their events on the player's timeline;
- custom installers;
- allowed addresses, and alarms about failed attempts and accounts that turn on two-factor authentication;
- support queue, with notifications of new requests (the app's system notification; e-mail, ntfy, Telegram, Slack, Discord, Teams with a link that takes the request and connects), invitation links and support time reports;
- helpdesk: tickets in Zammad, Freshdesk or Zendesk with a note for each session, and signed webhooks;
- one language setting for everything the server writes (tickets and notes, alarm e-mails, invitation and single sign-on pages);
- saved credentials, typed by the agent into the Windows sign-in screen or a UAC prompt without the technician seeing them;
- inventory, health and diagnostics of the computers (disks, pending updates, recent errors, installed software), a scan of their local network, and Wake-on-LAN, sent by the server itself when it is on their network;
- the computers' error reports in the console;
- client updates published from the console, and import of address books from RustDesk and AnyDesk;
- web client (control computers from a browser);
- TCP tunnels to the remote computer's network;
- REST API.

See [nuvirahub.dev](https://nuvirahub.dev/en/pricing/): during the Founders Programme Pro is free until the launch.

## Building

- **Server**: `cd server && go test ./... && go build ./cmd/nuvira-server` (Go 1.27+), or the [Dockerfile](server/Dockerfile).
- **App, Windows**: `cargo build --release -p nuvira-app` (Rust stable); `tools/build-setup.sh` builds the installer, `tools/build-msi.sh` the MSI package.
- **App, Linux**: the same, with the WebKitGTK 4.1, GTK 3, PipeWire and libxkbcommon development packages and clang; `tools/package-linux.sh` builds the packages.
- **App, macOS**: on a Mac, `tools/package-macos.sh` builds the universal app (Rust targets `aarch64-apple-darwin` and `x86_64-apple-darwin`, nasm, librsvg) into the `.dmg` and the `.pkg`, signed when a Developer ID is in the keychain.
- **Protocol**: `proto/` (Protocol Buffers); `tools/gen-proto.sh` generates the code.

The [documentation](docs/README.md) describes the architecture, the protocol, security and every part of the app.

## Contributing and security

Bug reports and ideas are welcome in the [issues](https://github.com/nuvira-hub/nuvira/issues). Before opening a pull request, read [CONTRIBUTING.md](CONTRIBUTING.md): contributors accept the [Contributor Licence Agreement](CLA.md) once, with a comment. For security problems, please do not open a public issue: see [SECURITY.md](SECURITY.md).

## Licence

Copyright (C) 2026 Alessandro Blason.

NuviraHub is free software, released under the **[GNU Affero General Public License v3.0 or later](LICENSE)** (AGPL-3.0-or-later). Anyone who modifies it and makes it available to others, even only over a network, must publish the source of their version under the same licence.

As an additional term under section 7(b) of the licence, the author credits shown in the interfaces ("NuviraHub © 2026 Alessandro Blason · AGPL-3.0 · Source code") must remain visible and unaltered in every copy and modified version: see **[ADDITIONAL-TERMS.md](ADDITIONAL-TERMS.md)**.
