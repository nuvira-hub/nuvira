# Reconnection after a network loss

[← Index](README.md)

When the network between the technician and the controlled computer goes away
for more than a few seconds (a Wi-Fi that drops, a router restarted, a mobile
connection between two cells), the session window does not close: it says
"Connection to … lost: reconnecting…" and gets the same session back as soon
as the network returns, for up to 2 minutes (owner's decision of 2026-12-04).

## How it looks

- **Technician.** The picture stays as it was, with the message in the middle
  and the title "NuviraHub — PC-B: reconnecting…". Back in time: "Reconnected to
  PC-B", and everything goes on as after a remote restart (video, toolbar,
  terminal windows with a new shell, tunnels listening again on the same ports,
  the recording in a new file). After 2 minutes the window closes with "The
  connection to PC-B could not be restored within 2 minutes. Connect again: if
  the person at the computer accepted the session, they will be asked to confirm
  it again."
- **Person at the computer.** The session ends when the agent sees the loss (10 s
  without news), as before; when the technician comes back the session strip of
  the app says "The technician reconnected" (it is not asked again), and the
  chat goes on.
- Short cuts (under about 10 s) never needed any of this: the session simply
  goes on.

## The rules

- **Unattended access** (permanent password, or an access profile's): the
  window comes back without asking anyone, with the same limits.
- **Confirmed by the person at the computer** (temporary password, support
  ticket, or the rule "confirm always"): back without a new confirmation only
  within the 2 minutes, only into the same session (the same technician's
  device, once). After that the person must accept again: the window does not
  try any more and says why.
- What the person at the computer had switched off during the session stays
  off; the access profile's limits stay. Privacy mode, the remote resolution,
  the hidden wallpaper and the lock at the end are asked again by the window as
  after a restart. Lock on end: the computer is locked at the loss (the session
  ended), so with that option on the technician finds the lock screen.
- **Recording required by the server's rules:** the session goes on recorded,
  in a new file; with NuviraHub Pro the second file goes to the server with the
  new session.
- **Report on the server (NuviraHub Pro):** the lost session ends with the error
  "connection lost", and the reconnection is a session of its own from the same
  technician with access "reconnect" ("reconnected after a network loss" in the
  console), as a session handed over is reported with access "handover".

## How it works

- At the start of a session through the server, the agent gives the window a
  token (`ResumeToken`: 32 random bytes, never written in a log) when the window
  says it reconnects by itself (`Hello.auto_reconnect`).
- Both sides end the session after 10 s without anything from the other
  (`nuvira_transport::liveness`; the window closes with the code the agent reads
  as a loss). The agent then keeps the token for 2 minutes (`client/agent/src/resume.rs`).
- The window connects again every 2 s with the token and its password
  (`Auth.resume`, `Rejoin::Lost` in `client/viewer/src/lib.rs`). The agent takes
  the token once, only from the same device (its ID and key as the server vouched
  for them) and only within the 2 minutes: then the session starts with access
  `reconnect`, the person's switches as they were, no question. An agent that
  has not seen the loss yet answers "the previous session is still closing" and
  the window asks again. Without a valid token the password is checked as usual,
  and a session that would need the person's confirmation is refused with
  "@agent.reconnect_expired" (nobody is asked).
- Not offered: sessions on the local network without the server (no server to
  vouch for the device: the window closes at the loss as before), terminal-only
  sessions, guests of a shared session, the web client (see
  [28-web-client.md](28-web-client.md)), agents and viewers older than this.

See [11-protocol.md](11-protocol.md) (section 6, 2026-12-04).

## Tests

See below (live tests of 2026-12-04).
