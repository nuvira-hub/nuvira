# NuviraHub — Connection protocol

[← Index](README.md)

> **Status.** This page is the original draft of the flows. The implemented messages are in [`proto/nuvira/v1/rendezvous.proto`](../proto/nuvira/v1/rendezvous.proto) (device ↔ server, address book included) and [`proto/nuvira/v1/session.proto`](../proto/nuvira/v1/session.proto) (viewer ↔ agent); the implementation is described in [13-phase1-network.md](13-phase1-network.md). Main differences: TLS 1.3 between the devices' keys instead of Noise (D10), the session password checked by the agent (D13), no capability negotiation yet.

## 1. Identity

- **Device**: Ed25519 key pair generated at first start. `device_id` = 9-digit number assigned by the server, bound to the public key.
- **Technician user**: account on the server (password; TOTP/passkey planned). Sessions always start from a device; the account is for the address book, policies and audit.
- **Server**: its own key; it vouches for the `device_id ↔ public key` bindings.

## 2. Device registration

```
Client                                   Server
  │── Register{pubkey, os, version} ──────►│
  │◄──────── Challenge{nonce} ──────────────│
  │── Proof{signature(nonce)} ────────────►│
  │◄──── Registered{device_id} ─────────────│
```

The device then keeps a presence connection (QUIC, or WebSocket as a fallback) open, also used to receive connection requests.

The client must open the stream and send `Register`, then `Proof`, each within 10 s, or the server closes the connection; after `Registered` the stream may stay silent. Small-order Ed25519 public keys are refused as an invalid proof. A refused registration (invalid proof, old protocol, blocked, rate limited: too many registrations, new devices or connections from the address, see [deploy/README.md](../deploy/README.md#limits-per-address)) gets an `Error` with the reason, then the end of the stream; the server closes the connection when the client does, at most 1 s later. When the same device registers again, the older connection is closed the same way. The server gives up on a write to a device that does not read its stream for 30 s (the server's idle timeout) and closes that connection.

**Saved credentials (S6, NuviraHub Pro).** On this connection only (never an
API-only one, never through the relay or a session) the server can send an agent
that offers them a `ServerMessage.credential` (`Credential`: session, single-use
request ID, name, user name, password, with the user name, Enter, `expires` 60 s
later on the server's clock, the technician's account). The agent answers with
`ClientMessage.credential_result` (`CredentialResult`: the request ID, ok, or an
`@agent.credential_*` key) once its session has checked it and typed it, or at
once when no such session is in progress (`not_here`) or the request was seen
before (`used`). Neither side logs the user name or the password; the agent
wipes them after typing. See [52-saved-credentials.md](52-saved-credentials.md).

**Error reports.** A server that keeps them announces `error_reports` in
`Registered.features`. When error reports are on for the device, the agent sends
each crash report, filtered, as `ClientMessage.error_report` (`ErrorReport`: an ID
chosen by the device, the same at every attempt, component, version, system,
time, message, location and the whole text, at most 48 KB); the server keeps one
per device and ID and answers `ServerMessage.error_report_stored` with the ID,
also when it had it already or dropped it (too many from the device that day).
No answer: the device sends it again at its next registration. An older server
ignores the message; the device never sends it to the public server. The rules
`Policy.error_reports` and `error_reports_project` (`ErrorReportsRule`: the person
decides, on, off) tell the device what its administrator chose. See
[54-error-reports.md](54-error-reports.md).

## 3. Starting a session

```
Technician (A)           Server                      Remote (B)
  │── Connect{B} ─────────────►│
  │                          │── Incoming{A} ─────────────────────►│
  │                          │◄── Accept / Reject ─────────────────│
  │◄── Route{B's key, relay token} ──│── Route{A's key, relay token} ──►│
  │                                                                  │
  │═════════ parallel attempts: LAN → P2P UDP → relay ══════════════│
  │═════════ TLS 1.3 between the devices' keys ═════════════════════│
  │═════════ password (and confirmation by the person at B) ════════│
```

- **Candidates**: LAN addresses and the reflexive address seen by the relay.
- The first path that completes the handshake wins; the others are closed. The relay is opened right away in parallel so as not to lose time if P2P fails.
- The server only sees that A and B started a session, when and for how long: no content.

## 4. Channels inside the session (QUIC streams)

| Channel | Type | Content |
|---|---|---|
| `control` | reliable stream | hello, authentication, video format, screens, quality, feedback for the adaptive bitrate, clipboard (with the keys to paste it, `Clipboard.paste`, towards agents with `Hello.paste`, from 0.22.3), chat, file outcome, privacy mode, remote restart, the outcome of a saved credential (`CredentialState` from the agent: name, typed or the reason; never the user name or the password, which reach the agent from the server, not on this channel), close |
| `input` | reliable stream | mouse, keyboard (physical keys by W3C code), wheel, Ctrl+Alt+Del; text typed as characters (`Text`, only towards agents with `Hello.text`, from 0.22.2) |
| `video` | QUIC datagrams with forward error correction (`Hello.video_datagrams`), or a reliable stream with older devices | encoded frames, keyframe requests on the control channel |
| `file` | one stream per file | name and size, then data; from the agent also clipboard images, downloads and printed documents (see [29-remote-printing.md](29-remote-printing.md)) |
| `audio` | QUIC datagrams (`Hello.audio`, from 0.23.0) | Opus packets, `SetAudio` mutes (see [38-remote-audio.md](38-remote-audio.md)) |
| `tunnel` | one bidirectional stream per TCP connection (Pro) | raw bytes after `TunnelOpen`/`TunnelResult` (see [26-tcp-tunnel.md](26-tcp-tunnel.md)) |
| `terminal` | one bidirectional stream per terminal | shell in a pseudo-terminal (see [25-remote-terminal.md](25-remote-terminal.md)) |
| `system` | one bidirectional stream per Tools window (`Hello.system_tools`) | `SystemRequest`s from the viewer, a `SystemAnswer` with the same id for each, in order (processes, services, logs) |
| `camera` | one bidirectional stream per camera view (`Hello.camera`, both sides) | after `StreamOpen.camera` (`CameraOpen`): one `CameraAnswer` from the agent (after the person at the computer allowed it, or the refusal), then H.264 `VideoFrame`s from a keyframe; `CameraControl`s from the viewer (another camera: a new `CameraAnswer`, then its frames). All plain length-delimited messages: the viewer tells a frame (a `VideoFrame` with non-empty `data`) from an answer by decoding (see [51-remote-camera.md](51-remote-camera.md)) |

With the WebSocket fallback the same QUIC connection runs inside the WebSocket tunnel, so the channels are unchanged.

**Timeouts of the connection.** Both sides send a QUIC keep-alive every 2 s. The session connection (also switch sides and the web client) asks for a QUIC idle timeout of 30 s, the signalling connection to the server for 10 s; QUIC takes the smaller value of the two sides, so a session with a device of 0.28.0 or older keeps 10 s. The long value lets a session survive outages of a few seconds: afterwards the side that was sending the video can stay silent, waiting for its congestion window, for up to ~18 s after the other side's last packet. The agent ends a session by itself when nothing has arrived from the viewer for 10 s (a viewer killed or cut off frees the computer as before; review lot 9: NET-1). Since 2026-12-04 the desktop viewer does the same towards the agent (10 s, closed with the code `nuvira_transport::liveness::SILENT_PEER_CODE`), then reconnects by itself with its token for up to 2 minutes (section 6, `Hello.auto_reconnect`); before, it saw "connection lost: timed out" only after 30 s.

## 5. Capabilities and permissions

The first plan, kept for reference; what was built is in [32-session-permissions.md](32-session-permissions.md) (the server's `Policy`, the limits of the session, the switches of the person at the PC, the agent's `Permissions` message). The signed audit events were not made.

Capabilities that can be requested: `view`, `control`, `clipboard`, `file`, `audio`, `terminal`, `tunnel`, `system` (restart, services), `record`.

- The effective capabilities are the intersection of: the technician's request ∩ the server's policy ∩ the remote user's consent.
- The remote device applies the final decision: even a compromised server cannot grant more than the user/the local policy allows.
- Every capability change produces an audit event signed by both sides.

## 6. Versioning

- `Hello` and `Register` carry the protocol version; the highest common one is used.
- Protobuf fields are only added, never reused; unknown messages are ignored (also by the server since 0.21.1: older ones answered an `Error`).

From 1.0 a change that breaks these rules is a major version ([19-updates.md](19-updates.md#version-numbers)). The rules the protocol follows:

- **Features are announced before use.** Each side says in `Hello` what it can do (file manager, video datagrams, privacy mode, terminal, tunnel, restart, printing, recording), the server in `Registered.features`. A new feature gets a new flag and is used only when the other side set it.
- **The rules only take away.** `Policy` fields are `no_*` (or `confirm_always`, `record_always`): an older device that does not know a field allows what it allowed before. A new rule that must hold with older agents makes the server refuse the session to them, as `Incoming.limits` does with `Register.protocol_version` 2.
- **The handshake order is fixed.** On `control`: `Hello` from the viewer, `Hello` from the agent, then (when the agent asks for it) `Auth`, `ConfirmationPending` (viewers of protocol version 2 and later) and `AuthResult`. Older sides fail on anything else here: new steps go after `AuthResult`, or only between sides that both announced them. The agent waits at most 10 s for the viewer's `Hello` and for its first `Auth` (a viewer sends each as soon as it can), and takes messages of at most 64 KiB on `control` until `AuthResult`.
- **Messages of 2026-11-15** (`Hello` flags announce them, older sides ignore them): files through the clipboard (`ClipboardFiles`, `ClipboardFileRequest`, `FileChunk.clipboard_file`, `Hello.clipboard_files`; [16-clipboard-chat-files.md](16-clipboard-chat-files.md)), handing a session over (`Guests.ids`/`can_take_over`, `HandOver`, `HandedOver`, `Auth.handover`, `Hello.handover`; [39-shared-sessions.md](39-shared-sessions.md)), switch sides (`StreamOpen.reverse`, `SwitchSides`, `Hello.switch_sides`; [40-switch-sides.md](40-switch-sides.md)).
- **Reopening by itself (Phase 7 of the review, 2026-11-23).** `Hello.reopen` (viewer, field 32): the web page opens again by itself a session it lost while it was in the background. An agent that knows how that viewer's last session ended (in memory, 64 viewers, 24 h) refuses it right after the `Hello`, before asking for the password, with `"@agent.ended_at_computer"` when that session ended normally (the person at the PC ended it while the page was suspended or stopped and could not hear of it); after a lost connection, or with no record, the session opens as before. Older viewers never set it, older agents ignore it. Known limit: an agent restarted between the end and the reopen has no record and lets the session open. In the same change the agent answers `Reject "@agent.busy"` (instead of a guest join) to a request from the viewer of the session in progress when nothing has arrived on that session for 3 s: the viewer coming back before the loss was noticed (10 s), which then tries again.
- **The end by the person at the PC is said (Phase 7 of the review, 2026-11-24).** `Hello.end_reason` (viewer, field 33): the viewer shows `"@agent.ended_at_computer"` as the message of a normal end. When the person at the PC ends the session (`AgentCommand::EndSession`, the app's end button), an agent closes the connection with code 0 and that key as the reason to viewers that set the flag (the web page shows "the session was ended at the remote computer", translated, and never reopens it; the desktop viewer and the app say the same), and with `"end of session"` as before to every other viewer. Still a normal end (code 0, no error reported, the reopen record of `Hello.reopen` is "normal"). The viewer's own end and every other end are unchanged. Older viewers never set it (they see the end as before); older agents ignore it (the end comes as `"end of session"`, no message).
- **An agent stopped by its service says so (2026-12-01).** `Hello.signin_reconnect` (viewer, field 38): the viewer connects again by itself when an agent ends and another takes the same ID a moment later. On Linux and macOS the services stop their agents with SIGTERM: the sign-in screen's as soon as someone signs in (the agent of the person's desktop takes the ID), the agent of a person's session when it is started again (at a sign-in the desktop's autostart restarts the one the system service started a few seconds before; an update) or when the person signs out (the sign-in screen's takes the ID). Before exiting (at most 2 s, then it exits) the agent closes every session, also one still connecting, with code 0 and a key to viewers that set the flag, `"@agent.signin_left"` (sign-in screen) or `"@agent.agent_restarting"` (person's session), and with `"end of session"` to every other viewer. The desktop viewer then connects again to the same ID with the same password, as after a remote restart but sooner: after 2 s, then every 2 s, for up to 3 minutes after a sign-in or 1 minute after an agent's restart, with its own notice ("Signed in on …: the desktop is starting", "The NuviraHub agent on … is restarting"); a refusal (`AuthResult` not ok) stops it. The web page does the same. Older viewers never set it (with a new agent they see a normal end at once, instead of a picture frozen until their 30 s timeout); older agents ignore it (they end without closing, as before). On Windows the service's agent follows the lock screen and the desktop of a session without ending; since 0.99.17 the agent of a session with nobody signed in (the sign-in screen) ends with `"@agent.signin_left"` when someone signs in to that session, and the service starts it again at once for the person ([14](14-phase3-service.md)).
- **A newcomer waits while a dead session closes (2026-12-02).** `Hello.waits_while_closing` (viewer, field 39): while the session in progress has a first viewer from which nothing has arrived for 3 s (gone without closing; the agent ends that session at 10 s), an agent does not join a newcomer (any viewer) as a guest: right after its `Hello`, before the password, it closes the connection with `"@agent.previous_closing"` to viewers that set the flag (the desktop viewer and the web page then ask again every second for up to 20 s, and get a session of their own once the dead one has ended) and with `"@agent.busy"` to every other viewer. This replaces the `Reject "@agent.busy"` of the same viewer back too early (Phase 7, above), now an answer after the `Hello`. Older viewers never set it (they read busy, translated); older agents ignore it (they join the newcomer as a guest of the dead session, as before). See [39-shared-sessions.md](39-shared-sessions.md).
- **Reconnecting after a network loss (2026-12-04).** `Hello.auto_reconnect` (viewer, field 41), `ControlMessage.resume_token` (`ResumeToken { token, valid_s }`, field 50, agent → viewer) and `Auth.resume` (field 5). In a session through the server, after `AuthResult`, `VideoFormat` and the first `Permissions`, an agent sends a first viewer that set the flag a token: 32 random bytes in hexadecimal, never logged by either side, a new one at every session. When the session ends because the connection was lost (`reopen::Ended::Lost`: nothing received for 10 s, a reset, the viewer's own watch), the agent keeps it for 2 minutes from then (`client/agent/src/resume.rs`, one record: the computer has one first viewer); any other end, or a new session, makes it worthless. The viewer (after its own 10 s without packets) connects again every 2 s for 2 minutes with `Auth.resume` and its password. The agent takes the token once, only from the device it was given to (the viewer's ID and the key the server vouched for in the route, compared in constant time), only within the 2 minutes: the session starts with access `reconnect`, the access profile's switches and those the person at the PC had turned off as they were, no question at the PC, and the app is told (`AgentEvent::SessionStarted.reconnected`: "The technician reconnected" on the session strip). A token presented while that viewer's session is still running here (the agent has not seen the loss) gets `"@agent.previous_closing"` after the `Hello` (the viewer asks again). Without a valid token (expired, used, another device, an agent restarted since) the password is checked as usual, but a session that would need the person's confirmation is refused with `"@agent.reconnect_expired"` (the viewer stops and says why). Not in sessions on the local network without the server, nor for guests or terminal-only sessions. Older viewers never set it (the session ends at the loss as before); older agents ignore it (no token: the viewer closes at the loss as before, now after 10 s). See [55-reconnection.md](55-reconnection.md).
- **The computer name of an address book entry (2026-12-17).** `Entry.computer_name` (field 16) is filled by servers with the address book (Pro) when the books are read: the name the device registered with, which the apps and the web client show under the entry's name ([17-address-book.md](17-address-book.md#names-of-a-computer)). It is read only (`PutEntry` ignores it); older servers leave it empty and the apps then show only the entry's name, older apps ignore it.
- **Windows: a sign-out or a user switch hands the session to the next agent (2026-12-17, no new field).** The service's agent of a person's session sees the sign-out (`WM_ENDSESSION` with `ENDSESSION_LOGOFF` on a hidden window, about 0.4 s before Windows ends the process) and leaves as a Linux agent on SIGTERM: its sessions are closed with code 0 and `"@agent.agent_restarting"` (`"end of session"` to viewers without `Hello.signin_reconnect`). The service asks its agent to leave the same way before ending it when the session to show changes or the service stops (event `Global\nuvira-leave-<pid>`, created by the agent as SYSTEM: only SYSTEM can signal it; `"@agent.signin_left"` from the sign-in screen's agent); older agents have no such event and are ended at once. A first viewer's session closed that way keeps its `ResumeToken` as after a loss, and the agent writes the record (viewer ID and key, the token's SHA-256, access, switches, time of the loss) to `%ProgramData%\nuvira\resume-handover.json`, which the next service agent reads and deletes at its start: the same rules as after a network loss (once, same device, 2 minutes from the close). The viewer, after `"@agent.agent_restarting"` or `"@agent.signin_left"`, now connects again with `Auth.resume` and its password instead of the password alone. Compatibility: older viewers send the password alone (a session let in with the permanent password comes back; one let in with the temporary password and a confirmation does not, as before); older Windows agents end without closing (the viewer reconnects after its 10 s as after a loss, with the token the new agent does not know, then the password as before); Linux and macOS agents get no record from the agent before them: the token is unknown there, so the password is checked as before (a session that would need a new confirmation is refused with `"@agent.reconnect_expired"`, where the old temporary password was refused as wrong). The service's exit code 76 (`SIGNED_OUT_EXIT`) means "the person signed out": the agent is started again once the sign-in screen's session takes the console. See [14](14-phase3-service.md).
- **Windows: the next agent before the previous one leaves (2026-12-17, no new field).** When the console moves to a session that already exists (user switch, someone signed in at the sign-in screen) the service starts the next agent first and sets `Global\nuvira-successor-<pid>` of the previous one (created by the agent as SYSTEM): from then the previous agent does not register again when the server replaces its connection (`replaced by a new connection` is expected), and keeps its viewers. The next agent sets its own `Global\nuvira-ready-<pid>` once it is registered on the server; the service then asks the previous agent to leave (`nuvira-leave-<pid>`), at most 15 s after the start. The viewer, after `"@agent.agent_restarting"` or `"@agent.signin_left"`, keeps the last frame with a note in the toolbar and connects again after 300 ms (no centred notice, no "connection lost" unless 2 minutes of attempts fail). Compatibility: the service starts the agent from its own program, so both sides have the events (an agent started by an older service, should it happen, leaves by itself 30 s after a sign-in); viewers of any version see the same close reasons as before (0.99.17 shows its usual notice and reconnects, as measured).
- **Unidirectional streams are told apart by order.** The first one the viewer opens is `input`, the first one the agent opens is `video` (without datagrams); every later one starts with a `FileChunk`. A new kind of unidirectional stream is a `FileChunk` flag announced in `Hello` (as `clipboard_image` and `print` were): otherwise an older side saves it as a file. Bidirectional streams after `control` start with `StreamOpen`, which can have new kinds (an older agent closes a stream it does not know). Kinds: `terminal`, `tunnel`, `reverse` (switch sides: the stream then carries a QUIC connection the viewer serves, see [40-switch-sides.md](40-switch-sides.md)), `system` (the system tools, announced by `Hello.system_tools`), `camera` (the remote camera, announced by `Hello.camera` on both sides, see [51-remote-camera.md](51-remote-camera.md)).
- **Error texts are keys.** `"@key"` messages are translated on the side that shows them: keep the keys, change only the translations.
- **One codec today.** The viewer does not say what it decodes: H.264 for all. A second codec needs a new `Hello` field with the list (absent = H.264 only).
- **ALPN.** `nuvira/0` between devices, `nuvira-signal/1` towards the server. They are labels and stay as they are.
