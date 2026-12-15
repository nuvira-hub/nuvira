# NuviraHub — Repository layout (monorepo)

[← Index](README.md)

```
NuviraHub/
├─ proto/nuvira/v1/        # shared Protobuf (session.proto, rendezvous.proto)
├─ server/                 # Go: nuvira-server
│  ├─ cmd/
│  │  ├─ nuvira-server/    # entry point, configuration from environment variables
│  │  └─ crashload/        # test tool: database writes kept across a crash of the server's machine
│  └─ internal/
│     ├─ signal/           # registration, presence, connection requests, app API
│     ├─ ext/              # extension points for the NuviraHub Pro modules
│     ├─ relay/            # UDP relay, WebSocket fallback, network simulation for tests
│     ├─ store/            # devices (SQLite)
│     ├─ tlsutil/          # server certificate
│     ├─ updates/          # program versions served to the devices
│     ├─ errreports/       # error reports sent by the devices (54)
│     ├─ limits/           # what the limits per address share (NUVIRA_RATE_LIMITS)
│     ├─ proxytrust/       # when a reverse proxy's forwarding headers are believed
│     ├─ statuspage/       # the page at http://host:21116/
│     └─ pb/               # Go code generated from proto/ (tools/gen-proto.sh)
├─ client/                 # Rust workspace (Cargo.toml at the root)
│  ├─ proto/               # protocol messages and framing (no OS dependencies)
│  ├─ transport/           # QUIC, device identity, signalling, P2P/relay, WebSocket, address book client
│  ├─ capture/             # screen capture: DXGI Desktop Duplication and GDI (Windows), ScreenCaptureKit (macOS), X11 and PipeWire (Linux); remote resolution, wallpaper
│  ├─ portal/              # xdg-desktop-portal and GNOME's own remote desktop API (Wayland): screen and input
│  ├─ pointer/             # the remote pointer apart from the picture: shared state, drawing, shapes
│  ├─ codec/               # H.264: Media Foundation, NVENC, VA-API and VideoToolbox (hardware), OpenH264 (software); hardware decoders
│  ├─ input/               # mouse and keyboard injection per platform
│  ├─ clipboard/           # shared clipboard (text, images, files)
│  ├─ audio/               # remote audio: capture, Opus, playback (38, 45)
│  ├─ camera/              # remote camera capture (51)
│  ├─ annotate/            # the technician's drawings on the controlled screen (50)
│  ├─ systools/            # processes, services and system logs (56)
│  ├─ diagnostics/         # disk health, pending updates, recent errors, installed software (22)
│  ├─ discovery/           # computers of the local network through DNS-SD (49)
│  ├─ secret/              # storing and checking the permanent password
│  ├─ update/              # automatic updates: signed manifests, download, checks (19)
│  ├─ cups/                # CUPS backend of the NuviraHub printer, Linux and macOS (nuvira-cups, 29)
│  ├─ msi/                 # builds the MSI package around nuvira.exe (nuvira-msi, 30)
│  ├─ crashlog/            # a panic written to a local crash file
│  ├─ reports/             # error reports: crash files sent when they are on (54)
│  ├─ i18n/                # interface strings in five languages
│  ├─ agent/               # controlled device: library + nuvira-agent command line
│  ├─ viewer/              # session window (wgpu or CPU) with toolbar, chat, file manager, Tools window
│  ├─ service/             # unattended access: Windows service, systemd and launchd user services, sign-in screen, installation
│  └─ app/                 # Tauri v2 app: the single program nuvira (also `nuvira agent`, `nuvira viewer`, `nuvira service`)
├─ bench/                  # benchmarks (own Cargo workspace)
├─ e2e/                    # end-to-end session tests on loopback (own Cargo workspace)
├─ fuzz/                   # fuzz targets (framing, protobuf messages, FEC, update manifest)
├─ deploy/                 # docker-compose, Unraid and TrueNAS templates, reverse proxy examples (Caddy, nginx, Traefik),
│                          # apt/dnf repository files, Windows setup (NSIS) and ADMX policies, macOS profile and postinstall
├─ tools/                  # build, packaging, signing and publishing scripts (setup, MSI, Linux, macOS, updates,
│                          # repositories, winget, AUR, Homebrew), protobuf generation, LAN test script
└─ docs/
```
