# NuviraHub — Features — complete list

[← Index](README.md)

Priority legend: **M** = MVP, **1** = version 1.0, **2** = later versions. Status: ✅ done (Pro: in NuviraHub Pro), with the document that describes it.

### 4.1 Connection and access
| Feature | Priority | Status (0.99.17) |
|---|---|---|
| Numeric ID + one-time password generated at every start | M | ✅ |
| Confirmation by the remote user, showing who is connecting | M | ✅ |
| Unattended access with a permanent password / device key | M | ✅ [14](14-phase3-service.md), [36](36-device-key.md) |
| P2P connection with hole punching + fallback relay | M | ✅ [13](13-phase1-network.md) |
| NuviraHub computers of the local network listed in the app (DNS-SD discovery, [49](49-lan-discovery.md)); direct LAN connection without a server (SPAKE2) | 1 | ✅ |
| Technician account with 2FA (TOTP), passkey/FIDO2 | 1 | TOTP ✅ (Pro, [17](17-address-book.md)); passkey/FIDO2 not yet |
| OIDC SSO (Google, Microsoft Entra, Authentik, Keycloak) | 2 | ✅ Pro ([17](17-address-book.md)) |
| Several technicians on the same session | 1 | ✅ [39](39-shared-sessions.md) |
| Wake-on-LAN from the server when it is on the same LAN, or through another device on the same LAN | 1 | ✅ Pro ([22](22-rmm.md)) |
| Automatic reconnection after the remote PC restarts | M | ✅ [27](27-remote-restart.md) |
| Automatic reconnection after a network loss (2 minutes, no new confirmation at the PC) | 1 | ✅ [55](55-reconnection.md) |

### 4.2 Remote control
| Feature | Priority | Status (0.99.17) |
|---|---|---|
| Viewing and mouse/keyboard control | M | ✅ |
| Multiple monitors (single, all, separate tabs) | M | single and all ✅ ([15](15-toolbar.md)); separate tabs not yet |
| Keyboard mapping and special combinations (Ctrl+Alt+Del, Win, Cmd) | M | ✅ |
| Continue as administrator without installing (Windows): UAC and administrators' windows for one session | 1 | ✅ [58](58-continue-as-administrator.md) |
| Secure desktop / UAC / sign-in screen (Windows), macOS login | 1 | ✅ [14](14-phase3-service.md), [33](33-macos.md) |
| Scaling, fit to window, full screen, remote resolution | M | ✅ [15](15-toolbar.md), [37](37-remote-resolution.md) |
| Adjustable quality/codec/fps, live statistics | M | ✅ quality presets, fps and latency in the bar, statistics log ([48](48-statistics-log.md)) |
| View only | M | ✅ |
| Privacy mode (remote screen blanked, local input blocked) (Windows, macOS, Linux, see [24](24-privacy-mode.md)) | 1 | ✅ |
| Remote restart with reconnection, restart in safe mode | 1 | ✅ [27](27-remote-restart.md) (safe mode: Windows) |
| Remote audio | 1 | ✅ [38](38-remote-audio.md) |
| Technician's microphone towards the remote PC (voice call) | 2 | ✅ [45](45-microphone.md) |

### 4.3 Data
| Feature | Priority | Status (0.99.17) |
|---|---|---|
| Synchronised clipboard (text, images) | M | ✅ [16](16-clipboard-chat-files.md) |
| Copy/paste of files through the clipboard | 1 | ✅ [16](16-clipboard-chat-files.md) |
| Two-pane file manager, drag and drop, resumable transfers | M | ✅ [16](16-clipboard-chat-files.md) |
| Remote printing (a document of the remote PC on the technician's printer) | 2 | ✅ [29](29-remote-printing.md) |
| Port forwarding / TCP tunnel (e.g. RDP, SSH, a router's web interface) | 1 | ✅ Pro ([26](26-tcp-tunnel.md)) |

### 4.4 Tools without video
| Feature | Priority | Status (0.99.17) |
|---|---|---|
| Remote terminal (PowerShell/cmd, bash/zsh) ([25](25-remote-terminal.md)) | 1 | ✅ |
| Process and service management | 2 | ✅ [56](56-system-tools.md) |
| System information and hardware/software inventory | 1 | ✅ Pro ([22](22-rmm.md)) |
| Network scan: the devices of a computer's local network, with makers and open ports (Pro, [22](22-rmm.md)) | 1 | ✅ |
| Event log / journal viewer | 2 | ✅ [56](56-system-tools.md) |

### 4.5 Management (server console)
| Feature | Priority | Status (0.99.17) |
|---|---|---|
| Personal and shared address book, groups, tags, search | M | ✅ [17](17-address-book.md) |
| Users, roles, permissions per device group | 1 | ✅ Pro: roles and member levels per shared book ([17](17-address-book.md)) |
| Central policies (e.g. "confirmation always required", "no file transfer") | 1 | ✅ Pro ([32](32-session-permissions.md)) |
| Session reports (who, what, when, duration) exportable as CSV for billing | 1 | ✅ Pro ([21](21-support-queue.md)) |
| Session recording (client side or enforced by policy) | 1 | ✅ [31](31-session-recording.md) |
| Generator of customised installers (server, key, logo, default group) | 1 | ✅ Pro ([18](18-installer.md)) |
| Mass deployment (MSI/GPO, pkg, deb/rpm) | 1 | ✅ [30](30-msi-deployment.md), [34](34-linux-deployment.md), [35](35-macos-deployment.md) |
| Online/offline state and last access of the devices | M | ✅ |
| Webhooks and API for ticketing/automation (Node-RED, Home Assistant) | 2 | ✅ Pro ([23](23-rest-api.md)) |

### 4.6 Communication
| Feature | Priority | Status (0.99.17) |
|---|---|---|
| Chat during the session | M | ✅ |
| Credits "NuviraHub © 2026 Alessandro Blason · AGPL-3.0 · Source code" in the client and the console (licence requirement) | M | ✅ |
| Interface in English, Italian, French, German and Spanish (D15) | M | ✅ |
| Whiteboard/annotations on the remote screen ([50](50-drawing.md)) | 2 | ✅ |
