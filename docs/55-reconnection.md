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
  (`Auth.resume`, `Rejoin::Lost` in `client/viewer/src/lib.rs`). A request the
  server hands to the agent's old connection (dead with the cut, not yet
  replaced) gets no answer: the window asks again after 10 s, and the server
  (from this version) sends such a request again on the agent's new connection
  and answers at once when the agent's connection goes away. The agent takes
  the token once, only from the same device (its ID and key as the server vouched
  for them) and only within the 2 minutes: then the session starts with access
  `reconnect`, the person's switches as they were, no question. An agent that
  has not seen the loss yet answers "the previous session is still closing" and
  the window asks again. Without a valid token the password is checked as usual,
  and a session that would need the person's confirmation is refused with
  "@agent.reconnect_expired" (nobody is asked).
- Not offered: terminal-only sessions, guests of a shared session, agents and
  viewers older than this. Sessions on the local network without the server
  get tokens too since 2026-12-18 (owner's decision; see *On the local network*
  below): before, the window closed at the loss.
- **On the local network** (2026-12-18). The token is given as through the
  server, after `AuthResult`, and bound to the same two things: the viewer's ID
  (on the local network only its claim) and its device key, which there is the
  key the connection's TLS handshake proved (the viewer's client certificate),
  not a server's word. Coming back, the window says it holds a token
  (`LanHello.resume`); an agent that keeps a lost session of that key offers,
  after its passwords, one more SPAKE2 secret derived from the token
  (`LanSecret.resume`: HMAC-SHA256 keyed with the token itself over
  "nuvira lan resume v2", computed by the agent when it issues the token and
  kept apart from the token's SHA-256), and the window proves it from its
  token. That is what lets a session confirmed
  with the temporary password come back after a Windows sign-out or sign-in on
  the local network: the next agent has another temporary password, so the
  password alone could not be proven there any more, and the next agent reads
  the secret from the handover file (field `lan_secret`, added after 0.99.17:
  an agent before ignores it, and a record without it offers nothing on the
  local network). Proving the secret opens the
  exchange only: the session then presents the token itself (`Auth.resume`) and
  the agent takes it with the same rules as through the server.
  *Why it is sound:* (1) the token is 256 random bits and the SPAKE2 secret is
  derived from it, so an attacker on the network learns nothing from the
  exchange and cannot guess it online either (one attempt per connection,
  counted with the wrong passwords of that key); (2) the secret is offered only
  to the device key the token was issued to, only while that session can be
  reopened (lost, under 2 minutes) and never once taken, so another device is
  not even told a lost session exists; (3) the TLS key is proven by the
  handshake (the viewer signs with its private key), so presenting someone
  else's token needs their private key as well; (4) SPAKE2 is bound to the TLS
  exporter as for passwords, so a relay in the middle gets nowhere; (5) the
  token's hash and the SPAKE2 secret are derived from the token apart, so
  neither gives the other: the hash checks the token (`Gate::resume`) and
  proves nothing on the local network, the secret (also in the handover file,
  readable only by SYSTEM and administrators) opens the exchange only, and
  pretending to be the computer with it needs the computer's device key too
  (the window proves the secret only to the key of the session it lost, see
  (8)); (6) the token is used once and the next session
  gets a new one; (7) access lists hold as for any viewer there whose ID nobody
  vouched for: such a viewer is not on a list, so with one its token is refused
  (`@agent.not_allowed`); (8) the window proves the token's secret only to the
  device key of the agent of the session it lost (the server's word for a
  session through it, the key proven on the local network otherwise), and a
  window without a password (a session let in with a support ticket or a
  handover token) dials only that key and never uses an empty password as a
  SPAKE2 input: before (review of 2026-12-18, finding 1) it fed "" into every
  plain secret offered, so a device announcing the computer's ID with its own
  key and offering "" got the whole session (keys, clipboard, files). Without a
  password only a secret marked `resume` can match, and an offer without one
  is left before the proof. Without a valid token the password is checked as
  usual and nothing that would need a new confirmation is let in.
  *Wrong passwords while reconnecting* (finding 2): every failed exchange
  with a password counts at the agent (`lan:<key>`: 5 lock the key, 20 in 10
  minutes leave the computer to known viewers only), and a window reconnects
  for 2 minutes. So: a window without a password says so (`LanHello.no_password`,
  field 6) and the agent offers the token's secret alone, or refuses at once
  with `@agent.reconnect_expired` when it keeps no lost session of that key;
  neither counts, since no password was at stake, and saying so gives no
  password to guess at. An agent of 0.99.17 ignores the flag: the window
  leaves its exchange before the proof (not counted either). A window with a
  password tries it on the local network once per reconnection: after "nothing
  matched" it goes on with the token alone, in that attempt and the next ones,
  until a connection opens (`LanResume::password_refused`). An agent still
  counts every failed exchange where a password was offered, also when the
  viewer says it holds a token, so the flag cannot be used for free guesses.
  *Who gets a token there* (finding 4): only a viewer that says it takes
  tokens on the local network (`LanHello.takes_tokens`, field 5): a 0.99.17
  window would reconnect after a reset without `Hello.reopen`, so a session the
  person at the PC ended could come back with a permanent password. A 0.99.17
  window on the local network gets no token, as with a 0.99.17 agent. A token given
  on the local network is taken through the server from the same device (same
  ID and key) and the other way round; for another key, by either path,
  never. Older viewers never ask for the secret: 0.99.17 reconnects after a
  loss on the local network with its token and its password, which works with
  the same agent (same temporary password) but not after a sign-out (another
  temporary password, as before). Unit tests: `gate_characterisation::reconnection_tokens_on_the_local_network`
  and `..._follow_the_access_list`, `resume::tests::the_lan_secret_only_for_its_key_while_valid`,
  `lan::direct_tests::the_token_of_a_lost_session_opens_the_exchange_for_its_device_only`,
  `nuvira_transport::lan::tests::the_token_of_a_lost_session_proves_both_sides`,
  viewer `connect::tests::a_reconnection_proves_its_token_where_the_password_changed`;
  for the review of 2026-12-18 `nuvira_transport::lan::tests::an_impostor_offering_the_empty_password_gets_nowhere`,
  `resume::tests::the_handover_file_keeps_the_hash_and_the_lan_secret_apart`,
  `lan::direct_tests::a_token_alone_is_no_wrong_password`,
  `..::saying_it_holds_a_token_gives_no_free_guesses`, viewer
  `connect::tests::the_token_alone_only_to_the_key_of_the_session_lost`,
  `..::an_impostor_offering_the_empty_password_is_not_used`,
  `..::a_refused_password_is_tried_once_while_reconnecting`.
  *Second review (of cbf151e):* (a) only a refusal by the device key of the
  session lost makes the window give up its password on the local network;
  a device announcing the computer's ID with another key that refuses is left
  for that attempt and the password is kept (before, any such device could
  make LAN reconnection fail for 2 minutes when the real agent kept no lost
  session for this key); (b) after the switch to the token alone, the places
  found by the searches are taken with the credentials in use (no attempts
  every 250 ms at other keys with nothing to prove); (c) the agent takes the
  LAN secret of the handover file only at exactly 32 bytes (else the record
  offers nothing on the local network, the session still reopens through the
  server); (d) *the known key first*: a window that has reached the computer
  (its key from the server's route, or proven on the local network) dials only
  places with that key while one is announced or remembered; other keys only
  when none is (the computer may have a new key), then with the rule of one
  decisive refusal; and the password goes into one plain secret only (the
  first: the computer offers one, its temporary password), so a device
  announcing itself with its own key gets one guess at a plain password per
  exchange instead of up to 8. The index of the matching secret in
  `LanFinish` stays: the agent (also 0.99.17) checks the confirmation with
  that secret's key, and a match shows anyway (the exchange goes on). Tests:
  viewer `connect::tests::the_known_key_is_preferred`,
  `..::the_known_key_wins_over_an_impostor_announced_too`,
  `..::a_refusal_by_another_key_keeps_the_password`,
  `..::after_the_switch_to_the_token_other_keys_are_not_added`,
  `nuvira_transport::lan::tests::only_the_first_plain_secret_gets_the_password`,
  `resume::tests::a_lan_secret_of_another_length_is_ignored`.
  Residual: a window with a password the agent no longer takes still costs one
  wrong password per reconnection (5 in 10 minutes lock its key there); an
  agent's device key and the handover file together let one pretend to be that
  computer to the window of the lost session for 2 minutes. A window that has
  not reached the computer yet (a fresh one, the server not answering) knows
  no key: a device announcing the computer's ID with its own key is dialed
  like the computer and, if it knows the password (one shared with the
  computer), can win the race and get the session with the password in
  `Auth`; each dial still lets it test one plain guess and one per derived
  secret it offers (up to 7, PBKDF2 at 100 000 iterations or more). The same
  when the computer is not announced while the device is (the key may be the
  computer's new one). Not tried yet on two PCs.
- **Windows sign-out and user switch** (2026-12-17): the agent of the session
  that ends closes its sessions with `@agent.agent_restarting` (not as a loss)
  and keeps the tokens of its first viewers as after a loss; it writes them to
  `%ProgramData%\nuvira\resume-handover.json` (the token's SHA-256 and, since
  the local network takes tokens, the secret proven there, never the token), and the next service agent reads and deletes that file at its
  start. The window, told the agent restarts, connects again with `Auth.resume`
  and its password, so a session confirmed by the person (temporary password)
  comes back on the sign-in screen and again on the desktop after the next
  sign-in, within the 2 minutes, without a new confirmation. Linux and macOS
  agents do not hand tokens over (their sign-out restarts the agent in another
  way): there the password is checked as before.
- **Planned handovers without "connection lost"** (2026-12-17): after
  `@agent.agent_restarting` or `@agent.signin_left` the window keeps the last
  frame, shows a short note in the toolbar ("One moment: {agent} is changing
  session…", "Opening the desktop of {agent}…") and connects again in the
  background, first after 300 ms, then every second; the error appears only if
  that fails for 2 minutes (3 after a sign-in). On Windows the service starts the
  next agent before the previous one leaves (switch user, sign-in at the sign-in
  screen), so the picture stops for under a second through the server. The
  sign-in screen's agent, ended by Windows about 0.7 s after a switch back,
  writes the handover at the start of its leave, and the next agent also takes a
  handover written after its own start (at the first `Auth.resume`). On the
  local network without the server there was no token until 2026-12-18: the
  permanent password came back by itself, a temporary password needed a new
  confirmation (now the token works there too, see above). A
  restart of the computer (2026-12-18) closes the sessions the same way, but
  first tells the viewers as after a restart they asked for (`RestartState`,
  understood by every viewer with the restart, 0.99.17 included): the window
  waits as for a restart (up to 10 minutes, attempts every 5 s (since 2026-12-18 evening: every 2 s for the first minute, then every 6 s, see [27](27-remote-restart.md)), the restart's
  note instead of the smooth one; the 2 minutes of an agent's restart were
  outlasted by a slow VM, back after 2:06) and is let in again by its password
  once the computer is back (about 45-56 s on the test PC, 67 s on the domain
  VM); nothing is handed over across the restart, and a session that needed a
  confirmation (`reconnect: false`) closes saying the computer restarts, as at
  a restart asked from the viewer ([27](27-remote-restart.md)). The sign-in
  screen's agent no longer waits for its service when its session leaves the
  console (a switch back to a session already open): on
  `WTS_CONSOLE_DISCONNECT` it closes its sessions with `@agent.signin_left`
  itself and exits with code 77, and every close of an agent that leaves is
  given 150 ms to go out before the session is taken down; before, Windows
  ended that agent before the close went out in 2 of 6 switches back on a
  domain PC (2026-12-18), and the viewer froze until its 10 s timeout.
  See [14](14-phase3-service.md). A window whose
  session went on the local network without the server (2026-12-18) tries the
  local network first in these reconnections, together with the server: where
  it reached the computer last (the next agent listens on the same port since
  the second change of 2026-12-18), and searches one after the other for its
  announcement; a busy or restarting answer there (the agent that is leaving)
  is tried again, only a wrong password counts; a session there that ends with
  a QUIC reset is waited for as the agent's restart and reopened with
  `Hello.reopen` ([49](49-lan-discovery.md#without-the-server), "Reconnecting").
- **Agent start-up without the encoder test in front** (2026-12-18): the
  service's agent tried the encoders (a 1080p test, about 3 s, 5.6 s at boot)
  before it registered, at every start: every sign-in, sign-out, user switch,
  restart of the service and boot waited for it. It now registers and listens at
  once and runs the test on a thread of its own (`client/agent/src/encoder_plan.rs`);
  a session that gets there first waits for the result after the viewer's Hello
  ("the encoder test is still running: the session waits for it"). The result
  is kept next to the device key (`encoder-test.txt`) with the program (version,
  size and time of the executable), the settings, the first graphics card and
  its driver version: the next agent with the same ones takes it at once
  ("encoder as tested before on this graphics card and driver"), for at most 7
  days; anything different runs the test again. Windows only (elsewhere there
  is no card key: the test runs, in the background, every time). The app's own
  agent and switch sides still test before they start, as before. A slow answer
  to the viewer's Hello (over 1 s up to its password) is now logged with its
  slow steps ("slow from the viewer's Hello to its password"), for the 7.7 s
  seen once through the WebSocket after a Win+L (cause not known).
- **After the Windows 11 run of 2026-12-18** (Lenovo, `fix/handover-domain`):
  (1) *Ready means ready.* Without the encoder test in front, the person's
  agent said "ready" at once and the sign-in screen's agent left 0.2-0.4 s
  after the PIN; the new agent then took 3-5 s in Windows' welcome phase to
  start its first session (the Media Foundation encoder alone 2-3.2 s), so the
  picture stood still 5-7 s (1.4-3.2 s before). A service's agent now
  registers at once as before but sets `nuvira-ready-<pid>` only once it has
  the encoder plan and has started that encoder once on a 1080p picture
  (`nuvira_codec::warm_up_encoder`, kept 30 s so that what it loaded stays
  loaded), at most 6 s after registering (the service waits up to 15 s);
  logged as "encoder started once: ready for the viewers" with `took_ms`. A
  restart of the service and a boot keep their gain (nobody waits for the
  event there). Capture is not warmed (the person's desktop is not there yet
  in the welcome phase). *Changed after the second round (2026-12-18):* the
  warm encoder only kept alive did not spare the session its own: the first
  session still opened a Media Foundation session at 1366x768 in 2.4 s and the
  picture stood still 3-4.7 s at the PIN. Right after "ready" the warm-up now
  leaves its work for the first encoder of a session (`WarmEncoder::hand_over`,
  `mf::park_warm`): with images from RAM its session itself, which the
  session's encoder takes over and sets to its size and bitrate as a running
  one's (`Session::reconfigure`); with textures from the GPU (the usual plan on
  Intel) a second MFT activated and not given a device yet, because Quick Sync
  refuses a second device manager on one MFT (E_FAIL, tried) and the session's
  device is the capture's. The session's encoder then skips the activation
  ("hardware encoder started from what the warm-up left", with `ms`). Measured
  on the NUC (Quick Sync, `mf::tests::the_first_session_takes_over_the_warm_up`,
  `--ignored`, 4 runs): first picture at 1366x768 85-92 ms instead of 330-360
  (RAM) and 189-209 ms instead of 341-398 (GPU); keeping the second MFT costs
  0.19 s after "ready". What is not taken within 30 s is let go. The gain at a
  real Windows 11 sign-in, where the same steps took 2.4 s, is not measured
  yet (Lenovo: the time of that log line and the frozen picture at the PIN).
  *Race fixed after PC-RTX (2026-12-18, NVENC through Media Foundation):*
  "ready" is said before the warm-up's encoder is handed over (with GPU input
  that closes its session and activates another MFT, 0.1-0.2 s), and a
  session's encoder that started 32 ms after "ready" found nothing yet and
  opened its own NVENC (121 ms instead of 30). Now, from the end of the
  warm-up's first picture until `hand_over` is done (`mf::Parking`), a
  session's encoder waits for it, at most 0.3 s, and then takes it over.
  "ready" itself is not moved after the hand-over: that would delay the
  previous agent's leave by the 0.1-0.2 s every time. A session that arrives
  while the warm-up's encoder is still being created (before "ready", 4 of 6
  LAN runs there) still opens its own: waiting for the creation could cost
  more than it saves (NVENC from scratch 0.12-0.19 s). Cold case (no
  `encoder-test.txt`): a session that had to wait for the encoder test starts
  its own encoder the moment the test ends, so the warm-up is left out
  (`encoder_plan::a_session_waited`) instead of starting a second encoder that
  is never used. Tests: `mf::tests::a_session_waits_for_the_warm_up_being_handed_over`,
  `mf::tests::a_session_in_the_hand_over_gap_takes_the_warm_up` (`--ignored`,
  needs a hardware MFT), `encoder_plan::tests::a_session_waits_for_the_test`.
  Not measured on PC-RTX again yet. (2) *Quick attempts after an agent that left for the
  next one*: a request reached the server 0.13 s before the next agent
  registered and the next one came 3.5 s later. `Rejoin::SignIn`/`Agent` now
  try every 0.4 s for the first 3 s, every 1 s up to 12 s, then every 6 s (a
  server's allowance per address: 10 a minute, 15 at once; the test simulates
  3 minutes of attempts that fail at once). (3) *The local network never holds
  the server back while the window waits*: for 12 s after it started waiting,
  an attempt the server refused uses the local network only if it answers
  within 0.3 s (a search takes 2.5 s); after that, as before, but the places
  found get 2.5 s instead of 5. (4) The slow-answer log now runs from the
  viewer's Hello to the start of the session (video format sent) or the
  refusal, with the steps "access decided", "answer sent", "capture and
  encoder started" ("slow from the viewer's Hello to the start of its
  session"; not when the person at the PC was asked); the password exchange on
  the local network is logged when it takes 300 ms or more. The 1.6 s seen
  after the password on the local network at a sign-in is not explained yet:
  the next run's log will say which step.
- **The web client** (NuviraHub Pro) does the same since 2026-12-04: token kept
  in its WebAssembly, its own 10 s watch, attempts every 2 s for 2 minutes, the
  notice in the page ([28-web-client.md](28-web-client.md)).

See [11-protocol.md](11-protocol.md) (section 6, 2026-12-04).

## Tests (2026-12-04)

Unit tests: `resume::tests` (256-bit token, a new one per session, only after
the loss, once, expiry at 2 minutes, another ID or key or none refused and the
token kept for the right one, a normal end or a newer session leaves nothing),
`gate_characterisation::reconnection_tokens` (attended session back without a
question with the profile's and the person's switches; used, late, another
viewer, another key: refused with `@agent.reconnect_expired` and nobody asked;
a guest's request busy; the permanent password without a valid token as usual),
`ipc::tests::a_reconnection_is_told_once`, the viewer's `what_a_lost_connection_is`,
`a_lost_connection_is_waited_for_two_minutes`, `the_token_goes_with_the_password`,
and on the server `TestPendingRequestFollowsTheAgentsNewConnection` (fails
without the fix).

Live, branch `fix/auto-reconnect`, viewer on the NUC (Windows 11, `--duration`,
view only) through the NAS server (the released server, without the server fix:
the viewer's 10 s route wait is what got it through):

- **Agent on the Ubuntu 26.04 VM (GNOME Wayland)**, the branch's agent with
  `--ipc` and a permanent password, its own ID; the network cut with an
  nftables rule on the VM dropping UDP to and from the server and the NUC (SSH
  untouched), removed after the cut:
  - unattended: 5 s, the session simply went on; 15 s, the window said
    "riconnessione in corso…" 9.3 s after the cut and was back 11 s after the
    network returned (one 10 s wait for a route the old connection swallowed),
    access `reconnect` (was `permanent`), the app told `reconnected: true`;
    60 s with the window resized by hand before the cut, back 4 s after the
    network returned, the window kept the size given by hand (984x661);
    130 s: the agent refused the token (`Expired`) and the window's last attempt,
    still within its own 2 minutes, got in with the permanent password (no
    question needed for unattended access).
  - confirmed at the computer (temporary password; first a stand-in for the app
    on the agent's socket answering the question, "files" switched off during
    the session): 15 s and 60 s back with no new question, "files" still off
    after the 15 s one; 130 s: `@agent.reconnect_expired`, nobody asked, the
    window closed with "Non è stato possibile ripristinare la connessione con
    VM-Ubuntu-NuviraHub entro 2 minuti. Ricollegati: se la sessione era stata
    accettata da chi è al computer, servirà una nuova conferma. (accesso
    negato: è passato troppo tempo dalla perdita della connessione: …)".
  - the branch's own app on the VM's desktop in place of the stand-in: "Accetta"
    clicked in its question, 15 s cut, back 10 s after the network returned
    without a question, and the session strip said "Il tecnico si è
    ricollegato" with "Modifiche (1)".
  - another device: viewer A's token kept with `NUVIRA_TEST_RESUME_TOKEN`, A
    killed (its session lost); viewer B (another key, another ID) presenting it
    with the right temporary password was refused (`WrongViewer`, then
    `@agent.reconnect_expired`, nobody asked); A presenting it got the session
    back without a question; A presenting it again was refused (used).
  - recording on (`--record`): one file before the loss and one after.
  - the token never appeared in the agent's, the viewer's or the app's logs.
- **Agent on PC-LABORATORIO (Windows 10)**, the branch's CLI agent in mrbla's
  session (permanent password): Windows' firewall applies a new rule only to
  new flows, so a rule (by program or by address) did not cut the session in
  progress; the loss was made by freezing the viewer process on the NUC
  (NtSuspendProcess) for the time of the cut, which the agent sees exactly as
  a network loss (its signalling to the server stays up, so this does not test
  the agent's own reconnection to the server): 15 s, 60 s back 2 s after the
  viewer woke with the token; 130 s, token `Expired`, in with the permanent
  password.

- **Web client** (2026-12-04, headless Chromium on the NUC, the page served by
  a Pro server of the branch on the Ubuntu VM; an agent of nuvira main on the
  same VM with a data folder, ID and local socket of its own and the synthetic
  source, reaching the server on 127.0.0.1; the cut an nftables table dropping
  UDP and TCP of the server's port on the loopback interface only, so the
  page's WebSocket went on; a stand-in for the app on the agent's socket
  accepting the question): unattended 15 s, 60 s, 130 s and confirmed 15 s,
  60 s: "Connessione con … persa: riconnessione in corso…" 10.3 to 10.9 s
  after the cut, frames again 2.7 to 5.1 s after the network returned, access
  with the token (`was="permanent"` / `"confirmed"`), the app told
  `reconnected: true`, no new question at the PC; unattended 130 s still in with
  the token on the page's last attempts; confirmed 130 s: the token `Expired`,
  "@agent.reconnect_expired", nobody asked, the page home with "Non è stato
  possibile ripristinare la connessione … entro 2 minuti …". The token never
  appeared in the agent's log or the page's console.
  On the NUC alone (Pro `tests/web-e2e/outage.mjs`, a Windows agent through a
  UDP proxy dropping everything, two outages per run): 8 s, 15 s and 60 s
  outages all recovered (frames again 0.05 to 8 s after); an agent killed: the
  page tries for 2 minutes and goes home after 131 s with "could not be restored
  within 2 minutes … (the device is not reachable)".

- **Web client, the page in the background** (Pro `fix/web-reconnect-confirmed`,
  2026-12-05). Found on a rented Mac on 2026-12-04: Safari through a local
  proxy that stopped forwarding (the loss on the page's side), confirmed
  sessions only: the agent saw the loss and kept the token, but the page never
  said "reconnecting", kept its last picture and frozen toolbar line, and never
  asked again. The likely cause (the evidence fits, not yet seen on the Mac):
  after the person at the PC accepted in the NuviraHub app, Safari's window was
  behind the app's, so the page was hidden, and a page lost
  while hidden waited to be in front before reopening (the unattended runs had
  Safari in front). Reproduced in headless Chromium on the NUC (Pro
  `tests/web-e2e/reconnect-live.mjs --cut-side page --hidden`: the page's own
  forwarder stops forwarding, `document.hidden` from the cut to 30 s after it,
  server and agent of main on the Ubuntu VM): the page's watch saw the loss at
  10 s and the page then did nothing until made visible. Fixed: the page reopens
  at once, hidden or not; only when the 2 minutes run out with the page still
  hidden does it wait to be in front and reopen with the password. After the
  fix, hidden: confirmed 15 s and 60 s back with the token 2.3 s and 5.5 s after
  the network returned (still hidden), no question; confirmed 130 s home with
  "@agent.reconnect_expired", nobody asked; unattended 15 s, 60 s, 130 s back
  with the token 2.2 to 5.5 s after the network returned. Not hidden:
  confirmed and unattended 15 s, 60 s, 130 s back 2.2 to 5.4 s after
  the network returned (unattended 130 s with the permanent password, the
  token's time over), each confirmed run with its first question only.
  Not tried again: Safari on a Mac (to be re-run there).

- **Web client on real phones, the phone's own network cut** (2026-12-04
  evening; a Pro server of main and an agent of nuvira main with the synthetic
  source on the MSI (Ubuntu 26.10), the page over the home Wi-Fi through a TLS
  forwarder with a self-signed certificate for 192.168.178.51 (phones need
  https for WebCodecs); a stand-in for the app accepting the question):
  - **Android 16 (Realme RMX5131), Chrome 158**, driven over adb DevTools; the
    cut `svc wifi disable` + `svc data disable` (the phone has a SIM), both
    switched on again after the cut: unattended 15 s and 60 s, confirmed 15 s
    and 60 s: "Connessione con … persa: riconnessione in corso…" 0.3 to 0.7 s
    after the cut (the phone's browser closes the page's WebSocket at once, so
    the page does not wait for its 10 s watch), frames again 5.5 to 6.5 s after
    Wi-Fi was switched on (Android's own reconnection to the access point takes
    most of it), access with the token (`was="permanent"` / `"confirmed"`), the
    app told `reconnected: true`, no new question. 130 s, unattended and
    confirmed: the page home 2 minutes after the loss, nobody asked. Unlike the
    desktop runs, unattended 130 s does not get in with the password: the page's
    2 minutes start at the cut (seen at once), and the network is still away
    when they end. The start page said "… (WebSocket connection to
    wss://…/nuvira refused)": English and wrong (nothing refused; the phone had no
    network, and Chrome's `navigator.onLine` stayed true). Fixed (Pro
    `fix/web-lost-offline-reason`): a WebSocket that does not open is now "il
    server non è raggiungibile (questo dispositivo è senza rete o il server è
    spento)", tried again on the phone.
  - **iPhone 12 (iOS 26.7.1), Safari**: the owner switched Wi-Fi off and on
    from Control Center (no SIM); the page observed through the Web Inspector
    protocol (pymobiledevice3), the session started through it. Unattended 15 s:
    the notice, back 1 s after Wi-Fi returned with the token; confirmed 60 s:
    the same 0.5 s after, `was="confirmed"`, no question; confirmed 130 s (the
    session reopened after the 60 s one): the start page at 2 minutes with "Non è
    stato possibile ripristinare la connessione … entro 2 minuti. Ricollegati: …
    (il server non è raggiungibile (questo dispositivo è senza rete o il server è
    spento))", nobody asked, nothing tried after Wi-Fi returned. Safari to the
    home screen for about 30 s (Wi-Fi on): iOS suspends the page, the agent saw
    the loss 12 s later and kept the token; back in Safari the page showed the
    notice and got the session back with the token (`was="permanent"`) by itself.
  - The token never appeared in either phone's console or storage (only
    `nuvira-web-key`).
  - Test notes: Safari's Remote Automation (WebDriver) locks the whole iPhone
    (no Control Center), so the cuts need the page opened by hand and the Web
    Inspector without automation; iOS refuses a self-signed certificate without
    the "server authentication" extended key usage even after "Visit Website"
    (the page stays blank). Firefox 161 for Android still has no WebCodecs
    (the page says so; only terminal-only sessions, which do not reconnect).

- **Agent and app on PC-LABORATORIO (Windows 10), confirmed sessions and the
  agent's own network cut** (main of 2026-12-04, release build; 2026-12-04
  evening): main's agent (`nuvira.exe agent --ipc`, permanent password, its own
  ID and data folder) and main's app in mrbla's session next to the installed
  0.99.8 service and app, which stayed untouched: `NUVIRA_TEST_PIPE` gives the
  two their own local channel (an app under test could not be paired with its
  agent on a PC with NuviraHub installed before). "Accetta" clicked in the app's
  question and the switches clicked on its session strip (WebView2 DevTools
  port). The loss: LAB's Ethernet adapter switched off and on by a SYSTEM task
  (a second task every minute switched it on again if a cut outlived its plan:
  never needed), so the agent also lost the server and registered again.
  Viewer on the NUC (view only, `--duration`):
  - confirmed, "File" switched off at the PC, 15 s off: the window said
    "riconnessione in corso…" 12 s after the cut, the agent kept the token
    (`valid_s=120`), registered again 4 s after the adapter came back, the
    window was back 9 s after it ("access with the token … was=confirmed"), no
    question in the app, "File" still off in the app and in the viewer's
    permissions; the app's log "the technician reconnected after a network loss".
  - confirmed, "File" off, 60 s off: the same, back 12 s after the adapter came
    back (the agent's server attempts run every ~18 s while the network is
    away); the app's strip showed "Il tecnico si è ricollegato" ("Modifiche (1)"),
    no question at any moment (the app read every 2-3 s).
  - confirmed, 130 s off: the agent was on the server again only 125 s after
    the loss, past the window's 2 minutes: the window closed at 2 minutes with
    "Non è stato possibile ripristinare la connessione con PC-LABORATORIO entro
    2 minuti. … (il dispositivo non è raggiungibile)", nobody asked.
  - confirmed, 135 s with the agent reachable (the viewer frozen, as the
    earlier runs): the token `Expired`, "reconnection after the loss refused: it
    would need a new confirmation", the window closed with the same message and
    "(accesso negato: è passato troppo tempo dalla perdita della connessione: …)",
    no question in the app.
  - unattended (permanent password), 60 s off: back 13 s after the adapter came
    back, without asking, access `reconnect` (was `permanent`).

Not tried then: macOS (tried on 2026-12-05, below), the server fix live (needs the NAS server
updated). With the agent's own network away, the agent's attempts to reach the
server (every ~18 s) eat into the 2 minutes: a cut of the agent's network
longer than about 100-110 s can end with "not reachable", as above.

## Tried on macOS on 2026-12-05 (rented Mac mini M1, macOS 27.2.1, main of 2026-12-05)

Cuts made with a pf rule on the Mac (both ways, the other side's address) of 15 s, 60 s and 130 s:

- **Mac agent** (the person's unattended installation, a LaunchAgent) with a Windows window: back with the token after 15 s and 60 s (ScreenCaptureKit started again), after 130 s "token not taken: Expired" then the permanent password. Confirmed by the person (temporary password): back without a new question, a switch turned off at the Mac stayed off, the app's strip said the technician reconnected; after 130 s refused, nobody asked, the window said a new confirmation is needed.
- **Mac window** towards a Windows agent: the title "…: reconnecting…", back after 15 s and 60 s. After 130 s through the server's public address it first failed: the window asked every 2 s, and the server, which allows an address 10 connection requests a minute (15 at once), refused the late attempts as "too many requests", the one with the permanent password included. Fixed: every 2 s for the first 20 s, then every 6 s, 7 s after such a refusal (also the web page); afterwards the same cut came back (28 requests, none refused).
- **The web page in Safari** (the loss on Safari's side through a local proxy that stops forwarding): unattended 15, 60 and 130 s, also with Safari hidden, back by itself. **Open**: in a session confirmed by the person, the page did not notice the loss (it kept its last picture) although the agent did; under investigation.

Not tried on macOS: a Mac window in a confirmed session (the question at the other computer needs a click there).
