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
  The agent counts an attempt with a password before it answers whether the
  password is right, and takes it back once the window has proven it
  (`agent_exchange_counted`, `Guesses::attempt`): an exchange that stops
  halfway counts too.
  *Limits*: the lost session's limits (the technician's account) are kept with
  its token. On the local network, where no server gives them again, the session
  gets them back; a window that asks for the lost session there gets them also
  when it proves the password.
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
  days; anything different runs the test again, and so does a test in which a
  hardware encoder failed (its result is not kept). Windows only (elsewhere there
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
  more than it saves (NVENC from scratch 0.12-0.19 s). (Changed the same
  evening for one 0.3 s into the warm-up or later, see below.) Cold case (no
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
- **After the real-machine runs of 2026-12-18 evening** (LAB W10, Lenovo W11,
  domain VMs, PC-RTX; build a62ae12, before cbf151e):
  (W) *Images from RAM take the warm-up's MFT too.* At 2 of 4 PIN sign-ins on
  the Lenovo the session's capture gave images in RAM while the warm-up (GPU
  input) had left an MFT only activated; the session refused it and opened its
  own (0.5-2.3 s, frozen picture up to 4.9 s). An MFT only activated has no
  device manager and no types, so it fits both inputs: the session gives it
  its own types (RAM, its own size) as to one it activates itself
  (`mf::fits`); a warm-up's running session (RAM input) still fits only RAM.
  NUC (Quick Sync, `mf::tests::a_session_from_ram_takes_the_gpu_warm_up`,
  `--ignored`, 3 runs): first picture from RAM on the warm-up's MFT 152-230 ms
  against 434-598 ms on its own, at 1366x768, 1920x1080 and 1280x1024, decoded at the
  session's size and reconfigured to another. *A session during the warm-up's
  start:* the sign-in screen's agent on the Lenovo started its session's
  encoder 0.7 s before the warm-up was ready (283347a waits only after the
  warm-up's first picture) and opened a second one next to it. `mf::Parking`
  now covers the warm-up from its start; a session's encoder waits for it once
  the warm-up has run 0.3 s (`mf::worth_waiting`; sooner it opens its own,
  which then costs about as much as the rest), at most 1.2 s. NUC
  (`mf::tests::a_session_during_the_warm_up_takes_it`, `--ignored`, 3 runs):
  30 ms into the warm-up the session opens its own (first picture 443-547 ms);
  330 ms in, it waits for it and takes it (425-505 ms RAM, 459-473 ms GPU):
  about even on the NUC, whose warm-up is short (0.37-0.57 s); the gain is
  where the warm-up is slow (Lenovo 1.1-1.9 s, from scratch 1.1-1.7 s). On PC-RTX (NVENC from
  scratch 0.12 s) a session 0.3-0.4 s into a warm-up may now wait up to
  ~0.1-0.2 s more than before, once. *The take-over itself* still took
  0.7-2.2 s at the Lenovo's LAN sign-ins (13-119 ms on LAB): the steps of
  `Session::new` (activation, device manager, types, converter) are now logged
  at info for every take-over and any session slower than 0.4 s ("hardware
  encoder session opened ... warm=true"), and the wait for the warm-up with
  `handing_over`; the next run says which step it is (on the NUC a GPU
  take-over is device manager 76 ms + types 17 ms + converter 8 ms).
  (OBS-1) *5.06 s before the agent's first line* at the first switch back of
  each loop (LAB, twice, and 5.07 s the round before): no fixed 5 s wait in
  the code between `CreateProcessAsUserW` and the agent's first line was found
  (the service logs "agent started" right after the call; the agent's start
  before its first line is the command line, logging, DPI awareness, COM
  security, the runtime, then screens recovered, the server's address and the
  device key). The service's agent now logs "agent running" with `ms` since
  Windows created the process ("slow start of the process" from 1 s), and the
  first steps when they take 1 s or more ("slow start: screens recovered,
  server resolved, device key read"): the next run tells whether the 5 s pass
  before the program runs (Windows, the session being reconnected) or in it.
  (A) *An expired token and a password changed* (domain VMs, LAN): the window
  dialed 10 times in 3 s, 5 counted as wrong passwords, and closed with its
  2-minute text. Since cbf151e the password is tried once, then the token
  alone, which the agent refuses with `@agent.reconnect_expired` without
  counting; but that answer was "not connected yet" and was dialed every
  250 ms until the end of the wait. Now, when the computer of the session lost
  has refused the window's password already, its `@agent.reconnect_expired`
  ends the reconnection at once with the agent's reason (no more dialing, the
  server not asked: it would count the password again). The viewer's own
  "nothing to prove here" (an agent of 0.99.17, which takes tokens only
  through the server) has a key of its own now (`@viewer.lan_no_token_here`,
  was the agent's key) and ends nothing. Test:
  `connect::tests::an_expired_token_and_a_changed_password_end_it_at_once`
  (one wrong password, one token refusal, ended in under 2 s, also at the
  next attempt). Residual: the server path, if it answers first, still counts
  the password once more.
  (Text) A refusal while waiting after a loss closes with "{agent} refused to
  restore the connection ... ({reason})" (`viewer.lost_refused`, 5 languages),
  not "could not be restored within 2 minutes", which stays for a wait that
  ran out (LAB: an access-list refusal 21 s after the loss).
  (Pace) A session on the local network that waits after a loss: an attempt
  that searched and dialed there its whole 5 s is followed at once in the
  first 20 s, 1 s later after them (the server asked at most every 6 s, as
  before); before, the 6 s pause after 20 s left 11 s between dials there and
  the window came back 6.6 s after the network (LAB). A refused or short
  attempt keeps the old pauses.
  (0.99.17 viewers) A window of 0.99.17 on the local network gets no token
  (cbf151e: only to viewers that say `LanHello.takes_tokens`), so it closes at
  the loss as before this branch: its rejoin asks only the server, and through
  an unreachable server it waits 2 minutes and closes (LAB and Lenovo T5, by
  design of the old viewer). Through the server it reconnects with its token
  as before. Its own session still closing there: the agent answers it
  `@agent.busy` as before (it does not wait and ask again on the local
  network), `@agent.previous_closing` only to viewers that take tokens there.
  (Printer) At agents started by a PIN sign-in the printer's pipe was still the
  leaving agent's ("remote printing not available: Access denied (os error
  5)", Lenovo): the session now takes it once free (every 0.5 s for 20 s, then
  every 5 s, info lines), printing works in that session; other failures warn
  as before.
- **After the real-machine runs of 2026-12-18 night** (LAB W10, Lenovo W11,
  PC-RTX; build 61a943e):
  (T) *The take-over at a sign-in.* On the Lenovo every PIN sign-in took the
  warm-up's MFT, but giving it the capture's device (the device manager step)
  took 0.50-1.22 s (0-10 ms on LAB, 0.1 s at the Lenovo's sign-in screen),
  once 1.19 s more to start streaming; frozen picture 2.1-5.1 s. With GPU
  input the warm-up now encodes on the device the first capture then takes
  (`nuvira_capture::warm_device`, made on the primary screen's adapter, taken
  once by the first DXGI capture there, let go with the warm-up after 30 s), so
  its whole session is kept, device manager set (`mf::Kept::Session` with its
  device): the session only reconfigures it (size, bitrate). A session on
  another device (the capture made its own, another adapter) lets that
  session go and opens its own; images from RAM then open their own too (an
  MFT only activated is no longer left with a shared device). NUC:
  `mf::tests::a_session_on_the_warm_up_device_takes_its_whole_session`
  (`--ignored`). (F1) *Always wait for a warm-up under way.* A session's
  encoder starting in the warm-up's first 0.3 s opened its own next to it: on
  PC-RTX its ActivateObject failed once (0x8000FFFF) and twice two NVENC
  sessions ran, the warm-up needing 115-150 ms more. It now waits for any
  warm-up under way (at most 1.2 s), and the wait line says since when
  (`since_ms`).
  (L) *Leaving refusals on the local network.* A viewer that dialed the
  agent that is leaving was refused before the handshake (QUIC
  CONNECTION_REFUSED, `nuvira_transport::lan::Refused`) and its next attempt
  came 1.4 s later. After such a refusal (or "@agent.restarting") the place is
  dialed every 150 ms for 2 s (at most 16, the oldest unanswered attempt
  replaced) instead of waiting for QUIC's repetition of a packet sent while
  nobody listened there. Attempts the agent answered "not now" (busy, closing,
  leaving) no longer use up the 10 silent dials (at most 20 such): a window
  refused "previous session closing" dialed its 10 in 2.5 s, then nothing.
  (S) *The server not reached.* Reconnecting on the local network first, the
  window waited for an unreachable server's whole timeout (UDP 3 s, a new
  socket 1 s, then the WebSocket) before its next attempt: tries there came
  every 5-6 s (PC-RTX). Once the local network gave up, a server not reached
  yet gets 2 s more, then the window tries again (1 s later, the local network
  first); one reached is waited for. A window that never reached the computer
  on the local network but was refused there "not now" keeps that place, so
  its next attempt dials it at once next to the server.
  (H) *2.8 s between the password and the Hello* (Lenovo LAN, once): the viewer
  opened its sound output before sending its Hello (2.6 s that time on the
  Linux viewer). The player now opens on a thread of its own during the
  handshake; the Hello asks for the sound (`Hello.audio`) and, if no output
  opened, the viewer sends `SetAudio { on: false }`. Logged when slow: the
  viewer's "slow from the connection to the Hello" (printer and microphone
  checks apart), the agent's "slow from the direct connection to the viewer's
  control channel" (checks, exchange, channel).
  (J) *Joined a session already ended.* A request accepted to join the
  session in progress whose session ended before its viewer connected was
  refused "previous session closing" (LAB, one more refusal and 2 s): it now
  becomes a session of its own (`signalling::joins_nothing`).
  (R) *Restart of the computer.* PC-RTX came back after a restart through the
  permanent password, not the token: as decided (`SHUTTING_DOWN`, above): no
  record is handed over across a restart, and a session let in by a temporary
  password or a confirmation is told `reconnect: false` and closes.
  Not tried on real machines yet.
- **After PC-RTX round 4 (2026-12-19, build 551a534)**:
  (D) *The device made beforehand.* The warm-up made the capture's device
  (`nuvira_capture::warm_device`, ~285 ms there) before a session's encoder
  waited for it: a viewer back on the local network 210-280 ms after the agent
  started had its capture make a device of its own, and its encoder waited
  ~73 ms for the warm-up, then let its session go (on another device) and
  opened its own NVENC (5 of 9 LAN restarts). Now the device is made within the
  warm-up (`nuvira_codec::warm_up_encoder` takes a function that makes it, after
  `mf::Parking::start`), and a capture that starts while it is being made waits
  for it (at most 1.2 s, as the encoder; `windows::Handoff`, logged "waited for
  the device being made for the capture"). Tests: `windows::tests` (the wait,
  its limit, a failure, another adapter; the real device on the primary
  screen's adapter) and, on a hardware MFT,
  `mf::tests::the_warm_up_device_is_made_while_sessions_wait_for_it`.
  (Pace) With the network down the window's attempts on the local network come
  every 5 s: that is `LAN_FIRST_WAIT`, by design (above, "Pace"), not the
  unreachable server's timeout (it fails at about the same moment); within an
  attempt the place is dialed again and searched, and every reconnection came
  0.5-1.2 s after the network was back, mid-attempt. Shorter attempts would only
  ask the server more often: left as it is.
  (Refused) The 150 ms redial after a refusal by the leaving agent was not seen:
  the leaving agent lets its port go ~90 ms after its sessions' closes went out
  (the viewer's own one first), before the viewer's dial 300 ms later, which then
  waits for the next agent there. It is reached when the port is still held (another
  session still closing, a dial within those ~90 ms): covered by
  `lan::tests::the_port_is_let_go_as_soon_as_the_sessions_are_gone` (the real
  `accept` refuses, the dial says `lan::Refused`) and the viewer's
  `a_leaving_agent_is_dialed_again_at_once`.
- **After the speed1 round (LAB, Lenovo, Linux viewer; 2026-12-19, build 551a534)**:
  (Stall) A session's encoder that waited for a warm-up still in progress and
  took its session over got MF_E_NOTACCEPTING (0xC00D36B5) at once, then at the
  next burst of pictures (the desktop changing at a sign-in) every picture was
  refused: frozen 10.9 and 10.1 s on LAB, 4.4 s on the Lenovo. The warm-up was
  kept right after its picture came out; the MFT's next request came ~1.4 ms
  later (NUC Quick Sync), after the session had stopped the stream to
  reconfigure it and emptied the events, and was counted as a request of the
  new stream. A refused picture returned before the MFT's outputs were read, so
  the MFT asked for nothing more. A warm-up finished earlier had that request in
  the channel already, emptied with the rest (take-overs in 2-13 ms, never
  affected). Now the warm-up's session is kept only once the MFT's next request
  is counted (`mf::park_warm`, at most 200 ms), and a picture refused with
  MF_E_NOTACCEPTING clears the count, reads the events (outputs included) until
  the MFT's next request and is given again (3 times at most, then a new
  session). Test on a hardware MFT:
  `mf::tests::a_session_that_waited_for_the_warm_up_encodes_bursts` (NUC: 103-121
  of 123 frames refused in 6 of 6 rounds before, none after).
  (RAM) At the agent's restarts the capture gave images in RAM while the warm-up
  ran on the GPU's device: the session's encoder waited 0.3-1.1 s for it, could
  not use its session, let it go ("on another device") and opened its own MFT.
  A session's encoder from RAM now says so while it waits, and the warm-up then
  keeps an MFT only activated, which it takes (NUC: first picture 0.32-0.46 s
  after it started waiting, its own MFT took 0.48-1.0 s after the wait); the log
  says "images from RAM" when that is why a warm-up's session is let go.
  (Sound) The Linux viewer's session started only once its audio output was
  open, 1 s after the agent's answer ("connected" 00:38:03.563, "audio
  playback started" 04.552, the window's "connected again" 04.553). The
  session now starts at once and plays the sound from when the player is open;
  without one the computer is asked not to send it, and the window hides the
  sound button (`NetEvent::NoSound`).
  (Port) On the Lenovo the next agent took the usual port 0.3-2.3 s after the
  leaving agent let it go, only with a session on the local network (0.02-0.07 s
  through the server; LAB 0.04-0.10 s). Not the retry (every 100 ms): a quinn
  0.11 connection keeps its own reference to the endpoint's socket until its
  last handle is dropped, so the port stays bound until the leaving agent's
  session has finished closing (checked with a test: bound while the agent's
  `Connection` is held after `wait_idle` and the endpoint's drop, free once it is
  dropped). Not changed: the session would have to drop its connection before
  the rest of its end, or the listener use a socket that can be closed under
  its connections.
  (Pace) The viewer's attempts on the local network with the server unreachable
  stay every 5 s (`LAN_FIRST_WAIT`, by design, above).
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
