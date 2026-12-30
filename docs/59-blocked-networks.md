# NuviraHub — Networks that block or cut the connection

[← Index](README.md)

Some networks do not let a device keep its connection with nuvira-server:

- **closed**: UDP, or every port but the web's, is blocked (companies, hotels);
- **cut**: the connection starts, a few packets go through, then nothing arrives any more in either direction. Seen on the public server in December 2026: the same computers registered again and again, each time for 10 to 50 s, over UDP and over the WebSocket alike, on four networks, while other devices on the same server stayed connected for days. To the program UDP "works", so before this change it took UDP again at every attempt, every 5 s, for ever.

## Ways to the server

With `--transport auto` (the default) the agent, the viewer, the app and the phones try, in this order:

| Way | Where | When it is left |
|---|---|---|
| UDP | the server's port (21116) | no handshake in 4 s, or handshake done and no answer to the registration in 20 s |
| WebSocket | `ws://server:21116/nuvira`, or `--server-ws` | does not open, or the same 20 s |
| WebSocket over TLS | `wss://server/nuvira`, **port 443** | last one |

- The third looks like any web site. It needs a reverse proxy with a valid certificate in front of the server under **the same name** the apps use ([deploy/README.md](../deploy/README.md), "Behind a reverse proxy"); nothing else to set. Servers without one lose nothing: the error shown stays that of the server's own port.
- It is tried only when the server is given by a name with a dot (`nuvira.example.com`): no certificate holds for an address or for a name of the local network. With a `wss://` URL in `--server-ws` that one is used and nothing is added.
- If the WebSocket on 21116 has not answered after 3 s, the handshake on 443 starts next to it and the first to answer is used: a firewall that drops packets would cost its whole timeout. Only the handshakes run side by side, the device registers on one way at a time.
- The certificate of the proxy is checked against the web's authorities; inside the tunnel the server's own certificate is checked by fingerprint as always, so the proxy (or whoever reads that TLS) sees only encrypted QUIC.
- Sessions use the way the signalling connection took.

## Networks that cut

Whoever keeps a connection with the server open (the agent, a phone sharing its screen) remembers how the last ones ended (`client/transport/src/ways.rs`):

- A connection is **cut short** when it was registered, or at least had its handshake, and then nothing was received any more, within 90 s. A server that restarts or closes the connection, or that cannot be reached at all, does not count.
- **Next way**: after 2 short connections in a row on one way, the next attempts leave it out. When port 443 is cut too, all of them again from UDP.
- **Longer waits**: 5 s before the next attempt, then 10, 20 and 30 s from the fourth cut in a row. A server or network that is down is still tried every 5 s.
- **Said to the person**: from the second cut in a row the app shows "Your network lets the connection to the server start and then cuts it…" (`net.blocked`, 5 languages) instead of a timeout. It stays through the next attempts: "ready" comes back only when a connection has lasted 30 s, or a technician connects (the computer is reachable meanwhile, it is only not said yet). After the first cut a phone says only that the server is not reached yet, without asking to check the address.
- **Back to UDP** (every 10 minutes, [13](13-phase1-network.md)): if UDP taken again is cut within 10 minutes, the WebSocket is taken back and UDP is looked for after 20 minutes, then 40, up to about 5 hours. Once it lasts, every 10 minutes again.

A network that cuts every way cannot be helped from here: another network, or a server of one's own that the network does not cut.

## Limits

- The viewer remembers nothing between attempts: on a network that cuts UDP after the handshake it goes on taking UDP first. It moves on by itself only where UDP or the port is closed.
