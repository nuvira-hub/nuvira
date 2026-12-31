# Deploying nuvira-server

The server is published as a Docker image by GitHub Actions on every push to `main`:

```
ghcr.io/nuvira-hub/nuvira-server:latest     # also :sha-<commit> and :<version> for tags
```

Images for `linux/amd64` and `linux/arm64`, built `FROM scratch` (only the static binary).

**Raspberry Pi.** The arm64 image runs on a Raspberry Pi with a 64-bit system (Raspberry Pi OS 64-bit or another arm64 Linux; Pi 3, 4 or 5) with the same compose file; a 32-bit system (`armv7`) is not supported. Tried on 2026-12-06 on a Raspberry Pi 3 Model B (905 MB of memory, Debian 13 arm64, Docker 26 from Debian): the published `nuvira-server` and `nuvira-server-pro` images pulled in 12 s (17 and 24 MB), started in about 2 s and reported healthy; during a 30 s session at 1920×1080 and 30 fps relayed by the Pi over WebSocket the server used 32-36 MB of memory and 5-7% of one core.

## Container settings

| Kind | Name | Value | Notes |
|---|---|---|---|
| Port | UDP 21116 | 21116/udp | signalling (QUIC) and relay; **required** |
| Port | TCP 21116 | 21116/tcp | WebSocket fallback for networks that block UDP; status page at `http://server:21116/` (address to enter in the apps, port to forward, what to back up) |
| Volume | `/data` | e.g. `/mnt/user/appdata/nuvira-server` | `nuvira.db`, `cert.pem`/`key.pem` (server identity) |
| Variable | `NUVIRA_LOG` | `info` | `debug`, `info`, `warn`; who connects to whom, for how long and with which kind of access is written only at `debug` |
| Variable | `NUVIRA_LISTEN` | `:21116` | UDP address of signalling and relay; leave it in the container (change the published port instead) |
| Variable | `NUVIRA_DATA_DIR` | `/data` in the image | folder of the database and the certificate (outside the container the default is `./data`) |
| Variable | `NUVIRA_WS_LISTEN` | `:21116` | `off` disables the WebSocket fallback |
| Variable | `NUVIRA_DB_SYNC` | `2s` | how often the database's log is written to the disk when it changed, i.e. about the most changes a power cut or a system crash can lose (see below); `0` leaves it to SQLite and the system (on Linux up to about half a minute) |
| Variable | `NUVIRA_ERROR_REPORTS_DAYS` | `90` | days the crash reports the devices send are kept (error reports on in their app or by the rules, [docs/54](../docs/54-error-reports.md)); at most 100 per device; `0` keeps none, deletes those kept and the devices send none |
| Variable | `NUVIRA_ERROR_REPORTS_MAX_MB` | `100` | the most all the crash reports together may take in the database, in MB (1 to 100000); beyond it the oldest go |
| Variable | `NUVIRA_RATE_LIMITS` | unset (= `on`) | limits per address on public addresses only; `all` also on local addresses; `off` none (see [Limits per address](#limits-per-address)) |
| Variable | `NUVIRA_TRUSTED_PROXIES` | unset (= this machine only) | reverse proxies whose `X-Forwarded-For` / `X-Forwarded-Proto` are believed, as IP addresses (or networks) separated by commas, e.g. `172.30.0.2` or `192.168.1.20`: the proxy's own address, never Docker's gateway; needed when the proxy is not on the server's own machine (another host, another container): see [Behind a reverse proxy](#behind-a-reverse-proxy-https) |
| Variable | `NUVIRA_PUBLIC_URL` | unset | the server's address from outside, as `https://name` (the web console's address with NuviraHub Pro): the status page shows its name as the address to use from outside; Pro also uses it for the invitation links and single sign-on |

The image runs as user 65532. With a bind mount owned by another user, run the container with that user (`--user UID:GID`) or give the folder to 65532.

**Back up the whole `/data` folder.** Losing `cert.pem`/`key.pem` makes every client refuse the server (they pin its certificate at the first connection). If only one of the two files is missing, the server does not start and names it: put it back from the backup (removing both makes a new certificate, which every client then has to trust again).

`nuvira.db` (SQLite, WAL mode with `synchronous=NORMAL`) writes a change to its log without waiting for the disk, so a busy disk on the same machine does not slow the registrations down; the server writes the log to the disk every 2 s when it changed (`NUVIRA_DB_SYNC`), from a task of its own that the registrations do not wait for. On a power cut or a crash of the operating system the changes of about the last 2 s before it can be lost (a device registered just then registers again by itself, with a new ID if it was new; a last-seen time or an alias set just then may be the earlier one); the database is never left damaged, and a crash or restart of the server alone loses nothing. How to copy it: [Backup](#backup). Measured 2026-12-02 on a VM (3 cores, virtio disk, ext4) with three programs writing 200 MiB with fsync in a loop: a device's registration took 1.7 s in the median and up to 19 s with the earlier `synchronous=FULL`, 0.3 ms in the median (p99 0.2-0.4 s) with `NORMAL`, and 0.3-0.4 ms in the median with the 2 s flush as without it (occasional stalls of 1-12 s with and without it, from SQLite's own checkpoints on that disk). Crashes of the same VM's kernel (`sysrq` crash or reset in the middle of acknowledged writes: registrations, aliases and, on a Pro server, console account and address book changes): with `NORMAL` alone (8 times) the writes of the last 4-23 s were lost at about 3 writes/s (Linux writes a changed file back within 30 s) and of the last 0.1-1 s at about 270 writes/s, with `FULL` nothing at a tenth of the write rate; with `NORMAL` and the 2 s flush (6 times) at most those of the last 1.1 s at 3 writes/s and of the last 0.5 s at 270 writes/s, at the same write rate as without it (never one older than one kept). Every time `PRAGMA integrity_check` answered ok, the server started, and the devices registered again by themselves (a lost new device with a new ID).

This is the open server: signalling, relay and updates; each app keeps its own address book. Server address books, accounts and central rules are NuviraHub Pro modules, with their own image.

### Backup

Stop, copy, start. A copy taken while the server writes can hold a database that does not open.

```sh
docker compose stop nuvira-server
docker run --rm --volumes-from nuvira-server:ro -v "$PWD":/backup alpine tar -czf /backup/nuvira-data-$(date +%F).tar.gz -C /data .
docker compose start nuvira-server
```

`--volumes-from` takes the `/data` of the container named `nuvira-server`, volume or folder. With a folder of the host as `/data` copy that folder, between the same stop and start. Keep a copy on another machine: it holds the server's private key, so nobody else should read it. Look at the size of the copy, and list it once in a while (`tar -tzf FILE`): `nuvira.db`, `cert.pem` and `key.pem` must be there.

To restore: stop the server, put the files back into an empty `/data` with the same owner, start it.

### Updating the server, and going back

1. Write down the version that runs (the `nuvira-server started` line of the log: `version=0.99.25`) and make a backup as above.
2. `docker compose pull && docker compose up -d` (on Unraid and TrueNAS: the Update button).
3. Check the log and that a device comes back online: the fingerprint in the `nuvira-server started` line must be the one of before.

`latest` follows the main branch. To choose when and what you update, write a version in the compose file instead, `ghcr.io/nuvira-hub/nuvira-server:0.99.25` (the versions are the releases on GitHub), and change it at each update.

To go back: stop the server, restore the backup made before the update, write the old version as the image's tag, start it. Restore the data too: a newer server may have changed the database in a way the older one does not know. What changed after the backup is lost; devices registered in the meantime register again by themselves.

No public address has to be configured: clients reach the relay at the same address and port they use for the server.

## Limits per address

A server open to anybody protects itself per client address (an IPv4 address, or an IPv6 /64 network). The numbers are fixed:

| What | Limit | Over the limit |
|---|---|---|
| Registration of a connection | within 10 s of the connection (stream, `Register`, then the proof of the key) | closed |
| Connections open at once (registered or not) | 256 | `@server.rate_limited` at its registration |
| Registrations | 30 a minute, burst 100 | `@server.rate_limited` |
| Registrations of keys never seen (each creates a device) | 10 a minute, burst 100, per IPv6 /48 | `@server.rate_limited` |
| Connection requests | 10 a minute, burst 15 | `@server.rate_limited` |
| Presence of devices (`GetPresence`, no sign-in) | 2,048 device IDs a minute, burst 4,096, besides one request of at most 256 IDs every 2 s per connection | "too many requests" |
| Changes of a device's alias while connected | 10 a minute, burst 100 | `@server.rate_limited`, the alias stays as it was |
| Error reports kept | 200 a day, per IPv6 /48 (besides 50 a day per device) | dropped |
| Messages of one connection, all kinds | 50 a second, burst 1,000 | read later (none refused or lost) |
| WebSocket connections at once | 64 | HTTP 429 |
| Datagrams of one WebSocket connection | 10,000 a second | dropped (QUIC sends them again) |

The bursts let an office behind one address restart or install all its PCs at once (each app keeps a few connections: agent, address book, viewer during a session).

`NUVIRA_RATE_LIMITS` says to which addresses they apply:

- unset or `on` (default): public addresses only. Addresses of the server's machine and of local networks (loopback, 10/8, 172.16/12, 192.168/16, IPv6 `fc00::/7`) have no limits, so a company server on its LAN is never limited.
- `all`: local addresses too. Use it when the server sees every client with a local address: behind a userland UDP proxy (rootless Docker or Podman port forwarding, Docker's userland proxy, a UDP load balancer). Docker's default port publishing keeps the real addresses over IPv4 only (over IPv6 see [IPv6](#ipv6)); the host network keeps both: there the default is right. The start-up log says which mode is active.
- `off`: no limits at all.

WebSocket clients behind a trusted reverse proxy (on the server's machine or listed in `NUVIRA_TRUSTED_PROXIES`) are counted by the address the proxy adds last to `X-Forwarded-For`; from any other peer the header is ignored.

Other protections, always active: a client that does not read its messages is **disconnected**, when one waits for 30 s or more than 512 (or 1 MB) are waiting, and never holds up the others. Devices **registered and never seen again** are removed from the database after 30 days (a device whose only connection lasted at most 10 minutes, with no alias, not connected in any way, and not in an address book, history, inventory or support queue of the Pro modules); such a device coming back gets a new ID. The first removal is an hour after the server starts, and the last access of the connected devices is written every hour. Idle keep-alive HTTP connections are closed after 2 minutes (WebSocket tunnels are not affected). Blocks of devices, addresses and networks: `nuvira-server block ID|IP|NETWORK`, `unblock`, `blocked` (read by the running server within 30 seconds). A block disconnects the device or everything at the address, also as a viewer, and ends its sessions through the relay; a session on a direct path between two computers does not pass through the server, which cannot end it.

## docker compose

See [docker-compose.yml](docker-compose.yml). It publishes the port on IPv4 only (`0.0.0.0:21116`), on purpose: see [IPv6](#ipv6) before adding IPv6.

## Behind a reverse proxy (HTTPS)

A reverse proxy in front of TCP 21116 gives the server a name with HTTPS on port 443: the status page, the WebSocket tunnel `/nuvira` for networks that block UDP (as `wss://name/nuvira`, which passes corporate proxies and firewalls; the apps try it by themselves when UDP and TCP 21116 do not work, if the proxy answers under the name they use for the server, see [docs/59](../docs/59-blocked-networks.md)), the update files and, with NuviraHub Pro, the web console (`/console/`, sign-in from the Internet only over HTTPS), the web client (`/web/`), the invitation links (`/i/`) and the REST API (`/api/v1`). Everything goes to the same port, so one rule for the whole host is enough.

**UDP 21116 does not go through the proxy** (QUIC is not HTTP): forward it from the router to the server as always. The apps keep using UDP first and the tunnel only when UDP is blocked.

Ready configurations, with the name `nuvira.example.com` to replace:

- [proxy/Caddyfile](proxy/Caddyfile): Caddy, certificate from Let's Encrypt by itself;
- [proxy/nginx.conf](proxy/nginx.conf): nginx with certbot's certificate; the WebSocket headers and the 1-hour timeouts are needed (the default 60 s cuts a quiet session);
- [proxy/traefik-dynamic.yml](proxy/traefik-dynamic.yml): Traefik v3, file provider, with your certificate resolver;
- Nginx Proxy Manager: a Proxy Host to `nuvira-server` port 21116, scheme http, **Websockets Support** on, SSL certificate from Let's Encrypt with Force SSL.

The names in the files (`nuvira-server:21116`) work with the proxy on the same Docker network as the server; with the proxy on the host use `127.0.0.1:21116` and the server on the host network (below). The proxy has to send `X-Forwarded-For` (all four do): the server takes the client's address from its last entry, for the limits per address and the Pro console's allowed addresses and sign-in lock, and reads `X-Forwarded-Proto` to know that the browser used HTTPS. With NuviraHub Pro set `NUVIRA_PUBLIC_URL=https://nuvira.example.com`.

**Tell the server which proxy to believe: `NUVIRA_TRUSTED_PROXIES`.** Anybody can write those headers, so the server believes them only from its own machine (loopback) and from the addresses in `NUVIRA_TRUSTED_PROXIES` (IP addresses or networks, separated by commas; a malformed value stops the server at start-up with a message). From any other peer it ignores them and uses the peer's address; a peer of the local network that sends them anyway gets a warning in the log (once per peer per hour) that names the address to set. Until 0.99.8 every local address was believed, so a PC of the LAN could write any address it liked and dodge the per-address limits and the Pro sign-in lock and allowed addresses. What to set:

- **Proxy on the server's machine, not in a container**: run the server on the host network too (`network_mode: host`, no `ports:`) or without Docker. The proxy reaches it at `127.0.0.1:21116`, and there is nothing to set. If only the proxy should reach TCP, set `NUVIRA_WS_LISTEN=127.0.0.1:21116` (see "Closing TCP 21116" below).
- **Proxy and server in containers** (the files above): a network of their own, with a fixed address for the proxy, and that address alone:

  ```yaml
  services:
    nuvira-server:
      environment:
        NUVIRA_TRUSTED_PROXIES: 172.30.0.2
      ports:
        - "0.0.0.0:21116:21116/udp"
        # TCP: not published, the proxy reaches it on the network below.
      networks: [proxy]
    caddy:
      ports: ["80:80", "443:443"]
      networks:
        proxy:
          ipv4_address: 172.30.0.2
  networks:
    proxy:
      ipam:
        config:
          - subnet: 172.30.0.0/24
            # Addresses given to the other containers: never the proxy's.
            ip_range: 172.30.0.128/25
  ```

- **Proxy on another host or with its own LAN address** (Nginx Proxy Manager on a NAS, a container with a macvlan address): that address, e.g. `NUVIRA_TRUSTED_PROXIES=192.168.1.7`.

**Never trust Docker's gateway** (`172.17.0.1`, `172.30.0.1`...) or a whole network that contains it. Connections that pass through `docker-proxy` (over IPv6, from the host itself, sometimes from the LAN) reach the container from the gateway's address: with the gateway trusted, any of those clients could write the address it likes in `X-Forwarded-For`, and so escape the limits, the Pro sign-in lock and the allowed addresses.

**Closing TCP 21116.** Behind a proxy the port need not be open to everybody: do not publish it, or publish it on this machine only (`"127.0.0.1:21116:21116/tcp"`). But the apps ask for updates and use the WebSocket fallback at `http://name:21116` unless they were told the proxy's address (`--server-ws`, below). If some devices were not, leave TCP published: with only the proxy's fixed address trusted, that is safe.

If unsure, start the server, open the page through the proxy and read the warning in the log: it names the address the request came from. Set it only if it is your proxy's own address. If it is a Docker network's gateway (usually ends in `.1`), do not: change the set-up as above. Only the last proxy before the server is read: with two in a row (e.g. a CDN in front of Caddy), the address seen is the first proxy's.

**Troubleshooting: sign-in refused although the page is on HTTPS.** With NuviraHub Pro, a console, REST API or web client that says *the server is reached through a reverse proxy it does not trust yet* means exactly this: the proxy's address is missing from `NUVIRA_TRUSTED_PROXIES`, so the server ignores its `X-Forwarded-Proto: https` and refuses passwords and tokens that seem to come in clear from the Internet. The browser is not told the proxy's address (it may be internal); the server log is: search it for `NUVIRA_TRUSTED_PROXIES`. At start-up one line says whether it is set (`NUVIRA_TRUSTED_PROXIES not set: ...` or `trusted reverse proxies proxies=...`), and the first request through an untrusted proxy of the local network logs a warning (`forwarding header from a peer that is not a trusted proxy`, again at most once an hour) whose `example=NUVIRA_TRUSTED_PROXIES=192.168.1.7` is the value to set, if that is the proxy (not Docker's gateway, see above); then restart the server. An administrator signed in to the Pro console from the local network also finds that value under Settings → Security for an hour after such a request.

The apps use the tunnel through the proxy when told its address: unattended access `nuvira service install --server nuvira.example.com --server-ws wss://nuvira.example.com/nuvira`; for a single viewer or agent `--server-ws` on the command line. Without it the apps fall back to `ws://name:21116/nuvira`, the TCP port forwarded directly. Over `wss://` the apps accept only a certificate of a public authority (the web roots built in), as Let's Encrypt's: a self-signed certificate or a private CA is refused (`invalid peer certificate`).

Tried 2026-11-27 on the Ubuntu VM with podman, server 0.99.3 behind Caddy 2, nginx (stable) and Traefik v3, each on its own port, over HTTP and HTTPS (Caddy's internal CA, a self-signed certificate): status page 200 and WebSocket upgrade 101 through all six; a session of the 0.99.3 agent (synthetic image) and viewer, both forced onto the tunnel, through each proxy: 15 s at 30 fps, median latency 13–14 ms, no freezes, through the relay; the address of a client container reached the server through each proxy's `X-Forwarded-For`; over `wss://` with the self-signed certificate the app refused the connection, as it must. The configurations above, with the test certificates in certbot's paths: `nginx -t` and `caddy validate` pass, Traefik loads the router and answers. Nginx Proxy Manager with Let's Encrypt in front of the Pro server on the NAS (console, web client, WebSocket): docs/28-web-client.md. Not tried: these files with a real Let's Encrypt certificate (a name reachable from the Internet is needed).

## IPv6

The server and its relay work over IPv4 and IPv6 alike, and the devices use both: with a name that has both an A and an AAAA record, each device also announces itself to the relay on its second family (server 0.21 or later), so the other side learns its public addresses of both and tries them all. Over IPv6 there is no NAT, and the direct path succeeds much more often (mobile networks and CGNAT, which over IPv4 end up on the relay).

The server has to see the devices' real addresses. A Docker bridge network without IPv6 does not give them: `docker-proxy` accepts the IPv6 packets and hands them to the container from the bridge's own address. Then the relay gives the other side a useless address and, worse, every IPv6 client looks like a local one: with the default `NUVIRA_RATE_LIMITS` **no limit applies to it**. That is why the compose file publishes the port on IPv4 only (`0.0.0.0:21116:21116`; `21116:21116` alone would open it on IPv6 too). On Unraid the bridge publishes on IPv6 as well when the server has an IPv6 address: use Network Type "Host" there, or do not open the port for IPv6 in the router. Two ways to have IPv6 properly:

- **Host network** (simplest, what the public server uses): `network_mode: host` in compose and no `ports:` (on Unraid: Network Type "Host"). The server listens on port 21116 of the host, IPv4 and IPv6; open it in the host's firewall for both families.
- **IPv6 in Docker**: in `/etc/docker/daemon.json` `{"ipv6": true, "ip6tables": true}` (Docker 27 and later have `ip6tables` on by default), restart Docker, and give the container a network with IPv6 (`enable_ipv6: true` on the compose network). Then publish the port without the IPv4 address (`"21116:21116/udp"`, `"21116:21116/tcp"`). Docker forwards IPv6 with the source address kept, as it does for IPv4; check it in the log at `NUVIRA_LOG=debug`, with a device connected over IPv6. On Unraid: Settings → Docker → "IPv4 + IPv6" for the network type, with the Docker service stopped.

Add the AAAA record only once the server answers over IPv6 (`nc -u -6 HOST 21116` from a network with IPv6, or a device with `--server [IPv6 address]`): a device that resolves the AAAA record first may otherwise reach nothing there. Devices on an IPv4-only network keep using IPv4.

The router forwards ports only for IPv4 (NAT); over IPv6 the server's address is public, but the router's firewall must let UDP and TCP 21116 in towards it (often "Allow incoming IPv6", "Exposed host" or a "Port sharing" rule for the server's IPv6 address).

## Unraid

1. Copy [unraid/nuvira-server.xml](unraid/nuvira-server.xml) to the flash drive as `/boot/config/plugins/dockerMan/templates-user/my-nuvira-server.xml`.
2. Docker → Add Container → Template: `nuvira-server`. Check the appdata path, Apply.
3. The template adds `--user 99:100` (Extra Parameters) so the container can write to appdata, which belongs to `nobody:users`.
4. Check the log: `nuvira-server started` with the certificate fingerprint.

## TrueNAS SCALE

TrueNAS SCALE 24.10 and later run apps on Docker, so the server installs from a compose file:

1. Create a dataset for the data, e.g. `POOL/apps/nuvira-server`, and give it to the `apps` user (568): Datasets → the dataset → Permissions → Edit, User and Group `apps`, apply recursively.
2. Apps: the first time, choose the pool for the apps (Apps → Configuration → Choose Pool). Then Apps → Discover Apps → ⋮ → **Install via YAML**, name `nuvira-server`, paste [truenas/nuvira-server.yaml](truenas/nuvira-server.yaml) with your pool's name in the volume path.
3. Check the app's log: `nuvira-server started` with the certificate fingerprint. Forward UDP and TCP 21116 on the router to the NAS.

Port 21116 must be free on the NAS (another remote desktop server, RustDesk's, uses 21115–21119). For NuviraHub Pro change the image to `ghcr.io/nuvira-hub/nuvira-server-pro:latest` and add its variables. Back up the dataset (`cert.pem`/`key.pem` above all).

Tried 2026-11-27 on TrueNAS 25.10.8 (VM with 8 GB, TrueNAS's minimum): pool and dataset as above, `apps` owner, Apps on the pool, this YAML installed as it is (pool name filled in): the app running, `cert.pem`, `key.pem` and the database in the dataset owned by 568, the status page answering; a session of the 0.99.3 agent and viewer through it over UDP (direct, 30 fps) and forced onto the WebSocket (through the relay, 30 fps); after stopping and starting the app the same `key.pem` (the server keeps its identity).

## Proxmox VE

The server is a container image: on Proxmox run it in a Debian LXC with Docker, or in any VM with Docker.

1. Create an unprivileged Debian 12 or 13 container with **nesting** on (Options → Features → Nesting; Docker needs it), 1 core, 512 MB of memory and 4 GB of disk are plenty; give it a fixed address.
2. In the container: `apt install docker.io docker-compose` (or Docker's own repository), then [docker-compose.yml](docker-compose.yml) with `docker compose up -d`.
3. Forward UDP and TCP 21116 on the router to the container's address.

The data stays in the Docker volume inside the container: Proxmox's backup of the container (vzdump) includes it.

Tried 2026-11-27 on Proxmox VE 9.3 (VM): Debian 13 container from the standard template, unprivileged with nesting, 1 core, 512 MB, 4 GB of disk; `apt install docker.io docker-compose` (Docker 26.1, Compose 2.26) and the compose file above: server running, status page answering; a session of the 0.99.3 agent and viewer through it over UDP (direct, 30 fps) and forced onto the WebSocket (through the relay, 30 fps); a snapshot backup of the container (vzdump, 490 MB) holds `cert.pem`, `key.pem` and `nuvira.db` of the Docker volume.

## Router

Forward **UDP 21116** and **TCP 21116** from the WAN to the server. Clients use the public name or address (`--server nuvira.example.com`, or the app settings).

Devices on the same LAN as the server that use the public name need NAT reflection (hairpin) on the router, or a local DNS record that resolves the name to the server's LAN address. Direct connections between devices are not affected: they also try local addresses (see [docs/13-phase1-network.md](../docs/13-phase1-network.md)).

## UDP buffers

At start the server asks the system for 7 MiB receive and send buffers on its UDP socket (what QUIC wants for bursts of relayed sessions). Since 0.99.17, when the system refuses a size it tries 4 MiB, 1 MiB, 256 KiB and 64 KiB, never fails to start for it, and logs the sizes the socket really got (read back from the system, which may lower a size without refusing it):

- `UDP socket buffers` (info, with `buffers` = the read and write sizes in bytes): no size was refused. On Linux this is the usual line: the system silently caps the sizes at `net.core.rmem_max` and `net.core.wmem_max` (often 208 KiB). That works; for many relayed sessions at once you can raise both on the host, e.g. `sysctl -w net.core.rmem_max=7340032 net.core.wmem_max=7340032` (persist it in `/etc/sysctl.d/`), then restart the server. These limits belong to the host's kernel: set them on the host, not in the container.
- `UDP socket buffers smaller than requested` (warning): a size was refused and a smaller one taken. Harmless as long as the line below does not appear; raise the system's limit (Linux above, macOS below) to get the full size.
- `the UDP send buffer stays below 64 KiB` (warning): the relay may lose large packets. On macOS a UDP packet larger than the socket's send buffer cannot be sent, so relayed sessions would freeze or lose picture. Raise the limit (on macOS `sudo sysctl -w kern.ipc.maxsockbuf=8388608`; it caps the send buffer without an error) and restart the server.

Linux and Windows are not limited by the send buffer for the size of a packet; the case matters for a server run directly on a Mac (seen on macOS 26.7 with `kern.ipc.maxsockbuf` lowered to 48 KiB: the largest relayed packets were all lost before this release).

## Updates

The server also hands the signed app updates to its devices, from `/data/updates` over the TCP port (`http://server:21116/nuvira/update/windows-x64.json`). Devices with unattended access install a new version within 6 hours, never during a session; copies that are not installed offer it.

To publish a version: download `nuvira-update-VERSION.zip` from the [GitHub release](https://github.com/nuvira-hub/nuvira/releases/latest) and unpack it into `/data/updates` (on Unraid `/mnt/user/appdata/nuvira-server/updates`). Do not copy the zip itself there: the server only hands out the unpacked files. Its folders and `.json` files go straight into `updates`, replacing the `.json` files already there. The folder then holds one manifest and one folder per channel:

```
updates/windows-x64.json      updates/windows-x64/nuvira-VERSION.exe
updates/linux-x64.json        updates/linux-x64/nuvira-VERSION
updates/linux-x64-deb.json    updates/linux-x64-deb/nuvira-VERSION.deb
updates/linux-x64-rpm.json    updates/linux-x64-rpm/nuvira-VERSION.rpm
updates/macos.json            updates/macos/nuvira-VERSION.zip
```

`macos/nuvira-VERSION.zip` stays zipped: it is the macOS app, unpacked by the Mac when it updates. The programs of older versions can be deleted. No restart is needed: the manifest is read at every request. The files must be readable by the container's user (65532, or the one given with `--user`). Every update is signed with the NuviraHub release key and the app checks the signature before installing it, so a tampered file is refused.

With NuviraHub Pro the web console does this for you: Settings → Updates (the "Client updates" page) shows the latest release, downloads it from GitHub, checks every file against the release key and publishes it in `/data/updates`; the server also checks for a new release once a day.
