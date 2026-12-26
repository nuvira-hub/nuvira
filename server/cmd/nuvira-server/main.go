// nuvira-server: NuviraHub signalling and relay.
//
// Configuration from environment variables:
//
//	NUVIRA_LISTEN    UDP address (default ":21116")
//	NUVIRA_WS_LISTEN TCP address for the WebSocket fallback, path /nuvira
//	               (default ":21116"; "off" to disable it). Also to be published
//	               as wss:// on 443 behind a reverse proxy.
//	NUVIRA_DATA_DIR  folder for database and certificate (default "./data")
//	NUVIRA_LOG       debug | info (default) | warn (who connects to whom: only debug)
//	NUVIRA_DB_SYNC   how often the database's log is written to the disk when
//	               it changed, e.g. "2s" (default), "500ms", "10s"; "0" = only
//	               when SQLite does it (checkpoints) and the system's write-back.
//	               It bounds the changes a power cut or a crash of the system
//	               can lose (see package store); writers never wait for it
//	NUVIRA_RATE_LIMITS  limits per address (registrations, connection requests):
//	               unset or "on" = public addresses only (this machine and local
//	               networks have none); "all" = local addresses too (behind a
//	               userland UDP proxy, e.g. rootless Docker or Podman, every
//	               client looks local); "off" = none
//	NUVIRA_TRUSTED_PROXIES  reverse proxies whose X-Forwarded-For and
//	               X-Forwarded-Proto headers are believed, besides this machine
//	               (loopback, always trusted): IP addresses and networks separated
//	               by commas, e.g. "172.18.0.0/16" for a proxy in a Docker network
//	               or "192.168.1.20" for one on another host. From any other peer
//	               the headers are ignored (anybody can write them); from a local
//	               address a warning is logged (once per peer per hour). Unset:
//	               loopback only
//	NUVIRA_RELAY_FAKE_REFLEXIVE  tests only: announces unreachable public addresses
//	                   (simulates two devices behind the same router)
//	NUVIRA_RELAY_IMPAIR  tests only: simulates a worse network on the relay, e.g.
//	                   "delay=40ms,jitter=10ms,loss=1%,rate=3mbit,queue=150ms"
//	NUVIRA_RELAY_STATS  interval (e.g. "10s") of a "relay stats" log line: datagrams
//	                   and bytes forwarded, rate, datagrams dropped by a full queue,
//	                   sessions (numbers only, no addresses); unset: off
//
// Builds with modules (NuviraHub Pro) register them with package ext and read
// their own variables.
//
// `nuvira-server healthcheck` checks that the server answers (used by Docker);
// `block`, `unblock` and `blocked` manage the blocked devices and addresses
// (read by the running server within 30 seconds); modules can add maintenance
// commands (`nuvira-server help` lists them).
package main

import (
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"os"
	"os/signal"
	"path/filepath"
	"slices"
	"strings"
	"syscall"
	"time"

	"github.com/quic-go/quic-go"

	"github.com/nuvira-hub/nuvira/server/internal/errreports"
	"github.com/nuvira-hub/nuvira/server/internal/ext"
	"github.com/nuvira-hub/nuvira/server/internal/limits"
	"github.com/nuvira-hub/nuvira/server/internal/proxytrust"
	"github.com/nuvira-hub/nuvira/server/internal/relay"
	nuvirasignal "github.com/nuvira-hub/nuvira/server/internal/signal"
	"github.com/nuvira-hub/nuvira/server/internal/statuspage"
	"github.com/nuvira-hub/nuvira/server/internal/store"
	"github.com/nuvira-hub/nuvira/server/internal/tlsutil"
	"github.com/nuvira-hub/nuvira/server/internal/updates"
)

var version = "dev"

// "open", or set by builds with modules (NuviraHub Pro).
var edition = "open"

const copyright = "NuviraHub © 2026 Alessandro Blason · AGPL-3.0 · https://github.com/nuvira-hub/nuvira"

// Signalling ALPN (different from the one of sessions between devices).
const alpn = "nuvira-signal/1"

// dbSyncInterval reads NUVIRA_DB_SYNC: "" the default, "0" off, else a
// duration.
func dbSyncInterval(v string) (time.Duration, error) {
	switch strings.TrimSpace(v) {
	case "":
		return store.DefaultSyncInterval, nil
	case "0", "off":
		return 0, nil
	}
	d, err := time.ParseDuration(strings.TrimSpace(v))
	if err != nil || d < 0 {
		return 0, fmt.Errorf("NUVIRA_DB_SYNC %q: a duration like \"2s\", or \"0\" for off", v)
	}
	return d, nil
}

func env(key, def string) string {
	if v := os.Getenv(key); v != "" {
		return v
	}
	return def
}

func main() {
	// The UDP buffers are set by us on the socket shared with the relay.
	_ = os.Setenv("QUIC_GO_DISABLE_RECEIVE_BUFFER_WARNING", "true")
	if len(os.Args) > 1 && os.Args[1] == "healthcheck" {
		if err := healthcheck(); err != nil {
			fmt.Fprintln(os.Stderr, "not answering:", err)
			os.Exit(1)
		}
		return
	}
	if len(os.Args) > 1 {
		os.Exit(command(os.Args[1], os.Args[2:]))
	}
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, "error:", err)
		os.Exit(1)
	}
}

func run() error {
	level := slog.LevelInfo
	_ = level.UnmarshalText([]byte(env("NUVIRA_LOG", "info")))
	log := slog.New(slog.NewTextHandler(os.Stderr, &slog.HandlerOptions{Level: level}))
	fmt.Println(copyright)
	if err := proxytrust.Configure(os.Getenv(proxytrust.EnvVar), log); err != nil {
		return err
	}
	proxytrust.StartupHint(log, os.Getenv(proxytrust.EnvVar))

	dataDir := env("NUVIRA_DATA_DIR", "./data")
	if err := os.MkdirAll(dataDir, 0o700); err != nil {
		return err
	}
	st, err := store.Open(filepath.Join(dataDir, "nuvira.db"))
	if err != nil {
		return fmt.Errorf("database: %w", err)
	}
	defer st.Close()
	syncEvery, err := dbSyncInterval(os.Getenv("NUVIRA_DB_SYNC"))
	if err != nil {
		return err
	}
	st.SyncWAL(syncEvery, log)

	cert, err := tlsutil.LoadOrCreate(dataDir)
	if err != nil {
		return fmt.Errorf("certificate: %w", err)
	}
	if was, changed, err := tlsutil.RestrictKey(dataDir); err != nil {
		log.Warn("the server's private key is readable by other users and could not be restricted",
			"file", filepath.Join(dataDir, "key.pem"), "mode", fmt.Sprintf("%04o", was), "err", err)
	} else if changed {
		log.Info("the server's private key was readable by other users: restricted to its owner",
			"file", filepath.Join(dataDir, "key.pem"), "was", fmt.Sprintf("%04o", was))
	}

	addr, err := net.ResolveUDPAddr("udp", env("NUVIRA_LISTEN", ":21116"))
	if err != nil {
		return err
	}
	udp, err := net.ListenUDP("udp", addr)
	if err != nil {
		return err
	}
	// Large buffers: with many relayed sessions datagrams arrive in bursts, and on
	// macOS the send buffer is also the largest datagram the relay can forward.
	if b := relay.SetSocketBuffers(udp); b.Short() {
		log.Warn("the UDP send buffer stays below 64 KiB: on macOS the relay cannot forward datagrams larger than it (the system's default is net.inet.udp.maxdgram, 9216 bytes)",
			"buffers", b.String(), "err", b.WriteErr)
	} else if b.ReadErr != nil || b.WriteErr != nil {
		log.Warn("UDP socket buffers smaller than requested", "buffers", b.String(), "read_err", b.ReadErr, "write_err", b.WriteErr)
	} else {
		log.Info("UDP socket buffers", "buffers", b.String())
	}
	rl := relay.New(log)
	if os.Getenv("NUVIRA_RELAY_FAKE_REFLEXIVE") != "" {
		rl.FakeReflexive = true
		log.Warn("addresses seen by the relay faked: hairpin simulation (tests only)")
	}
	conn := relay.NewConn(udp, rl)
	impairment, err := relay.ParseImpairment(os.Getenv("NUVIRA_RELAY_IMPAIR"))
	if err != nil {
		return fmt.Errorf("NUVIRA_RELAY_IMPAIR: %w", err)
	}
	if impairment != nil {
		conn.Impair(impairment)
		log.Warn("network simulation active on the relay (tests only)", "conditions", impairment.String())
	}
	statsEvery, err := relay.ParseStatsInterval(os.Getenv("NUVIRA_RELAY_STATS"))
	if err != nil {
		return fmt.Errorf("NUVIRA_RELAY_STATS: %w", err)
	}
	if statsEvery > 0 {
		log.Info("relay statistics in the log", "every", statsEvery)
		go conn.LogStats(statsEvery, log)
	}
	tr := &quic.Transport{Conn: conn}

	srv := nuvirasignal.New(st, rl, log)
	reportDays, err := errreports.DaysFromEnv(os.Getenv(errreports.EnvVar))
	if err != nil {
		return err
	}
	reports, err := errreports.Open(st.DB(), reportDays)
	if err != nil {
		return err
	}
	reportMB, err := errreports.MaxMBFromEnv(os.Getenv(errreports.MaxMBEnvVar))
	if err != nil {
		return err
	}
	reports.SetMaxMB(reportMB)
	srv.SetErrorReports(reports)
	if reportDays > 0 {
		log.Info("error reports of the devices kept", "days", reportDays, "max_mb", reportMB)
	} else {
		log.Info("error reports of the devices not kept (" + errreports.EnvVar + "=0)")
	}
	limitMode := rateLimitMode(os.Getenv("NUVIRA_RATE_LIMITS"), log)
	srv.SetLimitMode(limitMode)
	modules, err := ext.Open(ext.Env{DB: st.DB(), DataDir: dataDir, Log: log, Host: srv})
	if err != nil {
		return fmt.Errorf("modules: %w", err)
	}
	srv.SetModules(modules)

	if wsListen := env("NUVIRA_WS_LISTEN", ":21116"); wsListen != "off" {
		conn.WebSockets().SetLogger(log)
		conn.WebSockets().SetLimitMode(limitMode)
		mux := http.NewServeMux()
		mux.Handle("/nuvira", conn.WebSockets())
		mux.Handle(updates.Prefix, updates.Handler(filepath.Join(dataDir, "updates")))
		mux.Handle(statuspage.Pattern, statuspage.Handler(version, udp.LocalAddr().(*net.UDPAddr).Port, consoleOpen(modules),
			statuspage.PublicHost(os.Getenv("NUVIRA_PUBLIC_URL"))))
		for _, m := range modules {
			m.Routes(mux)
		}
		wsServer := newHTTPServer(wsListen, mux, httpIdleTimeout)
		go func() {
			if err := wsServer.ListenAndServe(); err != nil && err != http.ErrServerClosed {
				log.Error("WebSocket fallback not available", "err", err)
			}
		}()
		defer wsServer.Close()
		log.Info("WebSocket fallback active", "tcp", wsListen, "path", "/nuvira")
		log.Info("updates served", "path", updates.Prefix, "dir", filepath.Join(dataDir, "updates"))
	}
	ln, err := tr.Listen(
		&tls.Config{Certificates: []tls.Certificate{cert}, NextProtos: []string{alpn}, MinVersion: tls.VersionTLS13},
		nuvirasignal.QUICConfig(),
	)
	if err != nil {
		return err
	}

	log.Info("nuvira-server started", "version", version, "edition", edition, "udp", udp.LocalAddr(), "fingerprint", tlsutil.Fingerprint(cert), "db_sync", syncEvery)

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	go func() {
		<-ctx.Done()
		ln.Close()
	}()
	if err := srv.Serve(ctx, ln); err != nil && ctx.Err() == nil {
		return err
	}
	log.Info("nuvira-server stopped")
	return nil
}

// httpIdleTimeout closes a keep-alive HTTP connection idle between requests
// (without it one stayed open until the client left).
const httpIdleTimeout = 2 * time.Minute

// newHTTPServer is the HTTP server of the WebSocket fallback, updates and
// modules. No ReadTimeout/WriteTimeout: their deadlines would stay on the
// hijacked WebSocket connections and cut the long-lived tunnels; IdleTimeout
// applies only between requests, never to a hijacked connection.
func newHTTPServer(addr string, handler http.Handler, idle time.Duration) *http.Server {
	return &http.Server{Addr: addr, Handler: handler, ReadHeaderTimeout: 10 * time.Second, IdleTimeout: idle}
}

// rateLimitMode reads NUVIRA_RATE_LIMITS and says in the log what it means.
func rateLimitMode(value string, log *slog.Logger) limits.Mode {
	mode, ok := limits.ParseMode(value)
	if !ok {
		log.Warn("NUVIRA_RATE_LIMITS not understood: limits on public addresses only", "value", value, "valid", "unset, on, all, off")
	}
	switch mode {
	case limits.Off:
		log.Info("limits per address off")
	case limits.All:
		log.Info("limits per address on every address, local ones too")
	default:
		// Behind a userland UDP proxy every client has a local address and
		// would escape every limit: say how to change it.
		log.Info("limits per address on public addresses; local addresses have none (NUVIRA_RATE_LIMITS=all limits them too, e.g. behind a UDP proxy)")
	}
	return mode
}

// Commands of the open server: blocks against abuse (see package signal).
// consoleOpen says whether a module announces the web console, which NuviraHub
// Pro's console does only with a valid licence: the status page asks at every
// request, so its button follows a licence added, renewed or expired.
func consoleOpen(modules []ext.Module) func() bool {
	return func() bool {
		for _, m := range modules {
			if slices.Contains(m.Features(), "pro.web_console") {
				return true
			}
		}
		return false
	}
}

var baseCommands = []ext.Command{
	{Name: "block", Usage: "ID|IP|NETWORK [note]   blocks a device, an address or a network (CIDR)", Run: blockCommand},
	{Name: "unblock", Usage: "ID|IP|NETWORK          removes a block", Run: unblockCommand},
	{Name: "blocked", Usage: "                       lists the blocks", Run: listBlocksCommand},
}

func blockCommand(env ext.Env, args []string, out io.Writer) error {
	if len(args) == 0 {
		return errors.New("usage: block ID|IP|NETWORK [note]")
	}
	kind, value := nuvirasignal.ParseBlock(args[0])
	if kind == nuvirasignal.BlockInvalid {
		return fmt.Errorf("%q is not a 9-digit ID, an IP address or a network", args[0])
	}
	if err := store.Wrap(env.DB).SetBlock(value, strings.Join(args[1:], " ")); err != nil {
		return err
	}
	fmt.Fprintln(out, "blocked:", value)
	return nil
}

func unblockCommand(env ext.Env, args []string, out io.Writer) error {
	if len(args) != 1 {
		return errors.New("usage: unblock ID|IP|NETWORK")
	}
	_, value := nuvirasignal.ParseBlock(args[0])
	found, err := store.Wrap(env.DB).RemoveBlock(value)
	if err != nil {
		return err
	}
	if !found {
		return fmt.Errorf("%q is not blocked", args[0])
	}
	fmt.Fprintln(out, "unblocked:", value)
	return nil
}

func listBlocksCommand(env ext.Env, _ []string, out io.Writer) error {
	blocks, err := store.Wrap(env.DB).Blocks()
	if err != nil {
		return err
	}
	for _, b := range blocks {
		fmt.Fprintf(out, "%-20s %s  %s\n", b.Value, b.CreatedAt.UTC().Format("2006-01-02 15:04"), b.Note)
	}
	if len(blocks) == 0 {
		fmt.Fprintln(out, "no blocks")
	}
	return nil
}

// command runs a maintenance command (of the open server or of a module), on the
// same data as the server.
func command(name string, args []string) int {
	for _, c := range append(baseCommands, ext.Commands()...) {
		if c.Name != name {
			continue
		}
		dataDir := env("NUVIRA_DATA_DIR", "./data")
		st, err := store.Open(filepath.Join(dataDir, "nuvira.db"))
		if err != nil {
			fmt.Fprintln(os.Stderr, "database:", err)
			return 1
		}
		defer st.Close()
		log := slog.New(slog.NewTextHandler(os.Stderr, &slog.HandlerOptions{Level: slog.LevelWarn}))
		if err := c.Run(ext.Env{DB: st.DB(), DataDir: dataDir, Log: log}, args, os.Stdout); err != nil {
			fmt.Fprintln(os.Stderr, "error:", err)
			return 1
		}
		return 0
	}
	fmt.Fprintln(os.Stderr, "nuvira-server", version, "("+edition+")")
	fmt.Fprintln(os.Stderr, "\nCommands:\n  healthcheck")
	for _, c := range append(baseCommands, ext.Commands()...) {
		fmt.Fprintln(os.Stderr, " ", c.Name, c.Usage)
	}
	if name == "help" || name == "-h" || name == "--help" {
		return 0
	}
	fmt.Fprintf(os.Stderr, "\nunknown command %q\n", name)
	return 2
}

// healthAddr is where the healthcheck finds a server that listens on listen: the
// same host, or 127.0.0.1 when it listens on every address.
func healthAddr(listen string) (string, error) {
	host, port, err := net.SplitHostPort(listen)
	if err != nil {
		return "", err
	}
	if ip := net.ParseIP(host); host == "" || ip != nil && ip.IsUnspecified() {
		host = "127.0.0.1"
	}
	return net.JoinHostPort(host, port), nil
}

// healthcheck completes a QUIC handshake with the local server and, unless
// NUVIRA_WS_LISTEN is "off", opens a TCP connection to the WebSocket fallback:
// the server keeps running when that port cannot be opened.
func healthcheck() error {
	addr, err := healthAddr(env("NUVIRA_LISTEN", ":21116"))
	if err != nil {
		return fmt.Errorf("NUVIRA_LISTEN: %w", err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	conn, err := quic.DialAddr(ctx, addr,
		&tls.Config{InsecureSkipVerify: true, NextProtos: []string{alpn}}, nil)
	if err != nil {
		return fmt.Errorf("UDP %s: %w", addr, err)
	}
	_ = conn.CloseWithError(0, "")

	wsListen := env("NUVIRA_WS_LISTEN", ":21116")
	if wsListen == "off" {
		return nil
	}
	if addr, err = healthAddr(wsListen); err != nil {
		return fmt.Errorf("NUVIRA_WS_LISTEN: %w", err)
	}
	tcp, err := (&net.Dialer{}).DialContext(ctx, "tcp", addr)
	if err != nil {
		return fmt.Errorf("TCP %s: %w", addr, err)
	}
	return tcp.Close()
}
