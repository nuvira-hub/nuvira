# NuviraHub — Project documentation

| # | Document | Content |
|---|---|---|
| 02 | [Goals and constraints](02-goals.md) | What NuviraHub must guarantee |
| 03 | [Architecture](03-architecture.md) | Docker server, desktop client, transport, video |
| 04 | [Features](04-features.md) | Complete list with priorities (MVP / 1.0 / later) |
| 06 | [Security](06-security.md) | Keys, end-to-end encryption, PAKE, audit |
| 07 | [Repository layout](07-repository-layout.md) | Organisation of the monorepo |
| 11 | [Protocol](11-protocol.md) | Registration and connection flows |
| 12 | [Phase 0: prototype](12-phase0-prototype.md) | How to try it, status and latency measurements |
| 13 | [Phase 1: server and network](13-phase1-network.md) | Server, registration, relay, connecting by ID |
| 14 | [Phase 3: system service](14-phase3-service.md) | Unattended access, UAC, lock and sign-in screen |
| 15 | [Toolbar](15-toolbar.md) | Session commands, screen and quality changes |
| 16 | [Clipboard, chat and files](16-clipboard-chat-files.md) | Phase 2: shared clipboard (text, images), chat, file manager with resume |
| 17 | [Address book](17-address-book.md) | Accounts, personal and shared address books on the server |
| 18 | [Installation on Windows](18-installer.md) | One program, server in the file name, install from the app, NSIS setup |
| 19 | [Automatic updates](19-updates.md) | Signed versions from the own server, service and portable copies |
| 20 | [Linux](20-linux.md) | The app controls other computers; on Wayland it can be controlled too (portal, PipeWire); .deb, .rpm and archive |
| 21 | [Support queue and reports](21-support-queue.md) | NuviraHub Pro: the customer asks for help, the first free technician takes it; reports of the support time for billing |
| 22 | [Inventory, health and Wake-on-LAN](22-rmm.md) | NuviraHub Pro: what each computer is, its health, waking it from the server or through another computer of the same network, and the devices of its network (network scan) |
| 23 | [REST API of the Pro server](23-rest-api.md) | NuviraHub Pro: devices and their software, address books, sessions and recordings, reports, the support queue, error reports, webhooks, saved credentials, helpdesk and server settings, for ticketing and management software |
| 24 | [Privacy mode](24-privacy-mode.md) | Black screen and blocked mouse and keyboard at the controlled PC while the technician works (Windows, macOS, Linux) |
| 25 | [Remote terminal](25-remote-terminal.md) | A command prompt of the remote computer, with or without its desktop; as the user signed in |
| 26 | [TCP tunnels](26-tcp-tunnel.md) | NuviraHub Pro: a local port that leads to an address of the remote computer's network (web panel, Remote Desktop) |
| 27 | [Remote restart](27-remote-restart.md) | Restarting the controlled computer from the session; the viewer waits and connects again by itself |
| 28 | [Web client](28-web-client.md) | NuviraHub Pro: controlling computers from a browser, with the same end-to-end encryption (QUIC and TLS in WebAssembly through the server's WebSocket) |
| 29 | [Remote printing](29-remote-printing.md) | Documents printed on the controlled computer's NuviraHub printer come out of the technician's printer |
| 30 | [MSI package and policies](30-msi-deployment.md) | Silent installation for Intune, Group Policy and RMM tools; ADMX template for server and permanent password |
| 31 | [Session recording](31-session-recording.md) | MP4 video of the session on the technician's computer, with a notice at the controlled one, which can refuse it |
| 32 | [Session permissions](32-session-permissions.md) | What a session may do: settings of the computer, limits per technician (Pro), switches of the person at the computer during the session |
| 33 | [macOS](33-macos.md) | Package, controlled Mac (ScreenCaptureKit, Quartz, permissions), keyboard, unattended access with a LaunchAgent |
| 34 | [Linux: installation for the whole computer](34-linux-deployment.md) | `nuvira service deploy` and /etc/nuvira/policy.json: the computer's own ID, for Ansible, Puppet and scripts |
| 35 | [macOS: installation for the whole Mac](35-macos-deployment.md) | `nuvira-macos.pkg` and a configuration profile (MDM): the Mac's own ID, settings from managed preferences |
| 36 | [Device key protected by the system](36-device-key.md) | DPAPI, Keychain, Secret Service, systemd-creds; migration of plain keys, hand-over to other accounts |
| 37 | [Remote resolution adapted to the window](37-remote-resolution.md) | The remote screen takes the window's size (Windows, macOS, Linux X11 and GNOME on Wayland), put back at the end; switch at the PC, Pro rule |
| 38 | [Remote audio](38-remote-audio.md) | What the controlled computer plays comes out of the technician's speakers (Opus over QUIC datagrams); mute button; sent from Windows, macOS and Linux |
| 39 | [Shared sessions](39-shared-sessions.md) | More technicians on the computer of a session in progress: the same picture and input, the rest stays with the first one, who can hand the session over |
| 40 | [Switch sides](40-switch-sides.md) | The technician shows their own screen to the person at the controlled computer, inside the same session (a QUIC connection within a stream) |
| 41 | [Lock the computer when the session ends](41-lock-on-end.md) | Setting at the computer, Pro rule or the technician's choice for one session; how Windows, Linux and macOS lock |
| 42 | [Rules of unattended access](42-access-rules.md) | Computers allowed, two-factor code (TOTP) and access profiles; where they are kept and how the app saves them |
| 43 | [End sessions without activity](43-idle-limit.md) | Minutes without keyboard, mouse or files after which a session ends; setting at the computer, Pro rule, warning one minute before |
| 44 | [Wallpaper hidden during the session](44-hidden-wallpaper.md) | A plain background while the technician works, put back at the end or at the next start of a killed agent |
| 45 | [The technician's microphone](45-microphone.md) | The viewer's microphone out of the controlled computer's speakers (Opus over QUIC datagrams); muted by the person there; Pro rule |
| 46 | [Aliases](46-aliases.md) | A readable name for a computer on its server, typed instead of the ID (app, viewer, address books, web client) |
| 47 | [Invitation links](47-invitations.md) | NuviraHub Pro: a link that opens or downloads NuviraHub and asks one technician for support (nuvirahub:// links) |
| 48 | [Statistics log](48-statistics-log.md) | Optional JSON Lines file of a session (`NUVIRA_STATS`): frames, latency, bitrate, losses, QUIC, CPU and memory per interval, agent and viewer; relay counters in the server log (`NUVIRA_RELAY_STATS`) |
| 49 | [Computers on this network](49-lan-discovery.md) | The NuviraHub computers of the same local network listed in the app (DNS-SD of each system), to connect without typing the ID, and reached directly when the server cannot be (SPAKE2 with the password); setting and Pro rules |
| 50 | [Drawing on the remote screen](50-drawing.md) | The technician's pen: pen, highlighter, arrow, shapes, text, eraser, shown on the controlled screen on top of everything (Windows, macOS, X11, Wayland), fading unless kept |
| 51 | [Remote camera](51-remote-camera.md) | The technician sees the controlled computer's camera (view only), after the person there allows it every time; capture per OS, switch, setting, Pro rule |
| 52 | [Saved credentials](52-saved-credentials.md) | NuviraHub Pro: a password kept by the server typed by the agent into the sign-in screen, the lock screen or a UAC prompt without the technician seeing it; Windows only, the checks before typing (UI Automation), switch, Pro rule |
| 53 | [Tray icon](53-tray-icon.md) | The app's icon in the notification area, menu bar or top bar: state, session, menu (End session, Chat, Quit), close to the icon, start hidden at sign-in, restart on the updated program, policy and Pro rule `no_tray`, Linux without a StatusNotifierItem host |
| 54 | [Error reports](54-error-reports.md) | Crash reports sent only when on: to the device's server (open server's table, Pro console Errors page and REST) and, with a separate consent, to the developers' GlitchTip; filter, consent file, policies `ErrorReports` / `ErrorReportsProject`, Pro rules, setup and MSI options; each release's debug symbols kept aside for readable backtraces |
| 55 | [Reconnection after a network loss](55-reconnection.md) | The session window (and the Pro web client) reconnects by itself for 2 minutes after the network goes away; unattended access without asking, a confirmed session without a new confirmation only within those 2 minutes and into the same session |
| 56 | [System tools](56-system-tools.md) | Processes, services and system logs of the controlled computer in the viewer's Tools window, with or without the screen; what each system offers, permissions (setting, switch, Pro rule), notices at the computer |
| 57 | [When the picture is lost](57-picture-recovery.md) | What a session does by itself when a monitor, a graphics card or a driver goes away at one of the two computers |
| 58 | [Continue as administrator](58-continue-as-administrator.md) | Windows, NuviraHub not installed: the technician asks, the person accepts and answers UAC, and the same session goes on with administrators' windows, UAC prompts and the secure desktop, until it ends; how it leaves nothing behind, threat model |
| 59 | [Networks that block or cut the connection](59-blocked-networks.md) | The ways to the server (UDP, WebSocket, WebSocket over TLS on port 443), what happens on a network that lets the connection start and then cuts it, what the person is told |
