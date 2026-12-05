// Package proxytrust decides when the forwarding headers of a reverse proxy
// (X-Forwarded-For, X-Forwarded-Proto) are believed. Anybody can write them, so
// they count only on a request whose direct peer is the server's own machine
// (loopback) or an address of NUVIRA_TRUSTED_PROXIES; from any other peer they
// are ignored and the peer's address is the client's. One rule for the open
// server (WebSocket relay) and the modules (sign-in allow-list, failure counts,
// HTTPS checks).
package proxytrust

import (
	"fmt"
	"log/slog"
	"net"
	"net/http"
	"net/netip"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

// EnvVar is the setting with the trusted proxies.
const EnvVar = "NUVIRA_TRUSTED_PROXIES"

// Warnings about a forwarding header from a peer that is not trusted: at most
// one per peer per warnEvery, for at most warnPeers peers at once.
const (
	warnEvery = time.Hour
	warnPeers = 256
)

var (
	trusted atomic.Pointer[[]netip.Prefix]

	logMu  sync.Mutex
	logger *slog.Logger
	peers  = map[netip.Addr]*peerState{}
	now    = time.Now
)

// peerState is what is remembered of a local peer whose forwarding headers
// were ignored: when it was last warned about and last seen.
type peerState struct{ warned, seen time.Time }

// Parse reads a list of IP addresses and networks (CIDR) separated by commas,
// e.g. "172.18.0.0/16, 192.168.1.20". Empty: no proxy besides loopback.
func Parse(value string) ([]netip.Prefix, error) {
	var list []netip.Prefix
	for _, item := range strings.Split(value, ",") {
		item = strings.TrimSpace(item)
		if item == "" {
			continue
		}
		if strings.Contains(item, "/") {
			p, err := netip.ParsePrefix(item)
			if err != nil {
				return nil, fmt.Errorf("%q is not an IP address or a network (CIDR such as 172.18.0.0/16)", item)
			}
			if p.Addr().Is4In6() {
				p = netip.PrefixFrom(p.Addr().Unmap(), max(p.Bits()-96, 0))
			}
			list = append(list, p.Masked())
			continue
		}
		ip, err := netip.ParseAddr(item)
		if err != nil || ip.Zone() != "" {
			return nil, fmt.Errorf("%q is not an IP address or a network (CIDR such as 172.18.0.0/16)", item)
		}
		ip = ip.Unmap()
		list = append(list, netip.PrefixFrom(ip, ip.BitLen()))
	}
	return list, nil
}

// Configure sets the trusted proxies from the value of NUVIRA_TRUSTED_PROXIES
// and the logger of the warnings (nil: slog's default).
func Configure(value string, log *slog.Logger) error {
	list, err := Parse(value)
	if err != nil {
		return fmt.Errorf("%s: %w", EnvVar, err)
	}
	SetTrusted(list)
	logMu.Lock()
	logger = log
	peers = map[netip.Addr]*peerState{}
	logMu.Unlock()
	return nil
}

// SetTrusted replaces the trusted proxies (loopback is always trusted).
func SetTrusted(list []netip.Prefix) {
	list = append([]netip.Prefix(nil), list...)
	trusted.Store(&list)
}

// Trusted tells whether the peer (an IP address, with or without port or
// brackets) is a proxy whose forwarding headers are believed: loopback, or in
// NUVIRA_TRUSTED_PROXIES.
func Trusted(peer string) bool {
	ip, ok := parseHost(peer)
	return ok && trustedAddr(ip)
}

func trustedAddr(ip netip.Addr) bool {
	if ip.IsLoopback() {
		return true
	}
	if l := trusted.Load(); l != nil {
		ip = ip.WithZone("")
		for _, p := range *l {
			if p.Contains(ip) {
				return true
			}
		}
	}
	return false
}

// ClientIP is the address of the client of a request that comes from peer
// (r.RemoteAddr: an IP address, with or without port). From a trusted proxy it
// is the last entry of the last X-Forwarded-For header, the one the proxy added:
// a proxy that appends (nginx's $proxy_add_x_forwarded_for) keeps whatever the
// client wrote in front, so no earlier entry can be believed. A forwarded
// loopback address is believed only from a proxy on loopback (from a proxy on
// another machine it is not the server's own machine). Otherwise, or when the
// entry is not an address, it is the peer. An address that cannot be read is
// returned as it is.
func ClientIP(peer string, h http.Header) string {
	host := hostOf(peer)
	ip, ok := parseHost(peer)
	if !ok {
		return host
	}
	fwd := h.Values("X-Forwarded-For")
	if len(fwd) == 0 {
		return ip.String()
	}
	if !trustedAddr(ip) {
		warn(ip, "X-Forwarded-For")
		return ip.String()
	}
	list := strings.Split(fwd[len(fwd)-1], ",")
	last, ok := parseHost(strings.TrimSpace(list[len(list)-1]))
	if !ok || (last.IsLoopback() && !ip.IsLoopback()) {
		return ip.String()
	}
	return last.String()
}

// Client is ClientIP of an HTTP request.
func Client(r *http.Request) string { return ClientIP(r.RemoteAddr, r.Header) }

// ForwardedHTTPS tells whether a trusted proxy says that the client reached it
// over HTTPS (X-Forwarded-Proto: https; only the first header line counts).
func ForwardedHTTPS(peer string, h http.Header) bool {
	proto := h.Get("X-Forwarded-Proto")
	if proto == "" {
		return false
	}
	ip, ok := parseHost(peer)
	if !ok {
		return false
	}
	if !trustedAddr(ip) {
		warn(ip, "X-Forwarded-Proto")
		return false
	}
	return strings.EqualFold(strings.TrimSpace(proto), "https")
}

// UntrustedProxy tells whether a request from peer carries forwarding headers
// (X-Forwarded-For, X-Forwarded-Proto) that are ignored because peer, an address
// of the local network, is not a trusted proxy: most likely a reverse proxy on
// another host or in another container that NUVIRA_TRUSTED_PROXIES does not
// list yet. It only explains a refusal (the headers count for nothing either
// way) and logs nothing.
func UntrustedProxy(peer string, h http.Header) bool {
	if len(h.Values("X-Forwarded-For")) == 0 && len(h.Values("X-Forwarded-Proto")) == 0 {
		return false
	}
	ip, ok := parseHost(peer)
	return ok && !trustedAddr(ip) && local(ip)
}

// Recent lists the local peers whose forwarding headers were ignored in the
// last hour, the most recent first: the addresses to consider for
// NUVIRA_TRUSTED_PROXIES. Internal addresses: only for administrators on the
// local network.
func Recent() []string {
	logMu.Lock()
	t := now()
	type entry struct {
		ip   netip.Addr
		seen time.Time
	}
	var list []entry
	for ip, p := range peers {
		if t.Sub(p.seen) < warnEvery {
			list = append(list, entry{ip, p.seen})
		}
	}
	logMu.Unlock()
	slices.SortFunc(list, func(a, b entry) int {
		if c := b.seen.Compare(a.seen); c != 0 {
			return c
		}
		return a.ip.Compare(b.ip)
	})
	out := make([]string, len(list))
	for i, e := range list {
		out[i] = e.ip.String()
	}
	return out
}

// warn logs that a peer sent a forwarding header that is ignored, at most once
// per peer per hour: a reverse proxy on another host or in a container must be
// listed in NUVIRA_TRUSTED_PROXIES. A public peer is logged at debug level only.
func warn(peer netip.Addr, header string) {
	if !local(peer) {
		// From the Internet it is mostly a scanner or a client trying its
		// luck: advising to trust it would be wrong (and it must not use up
		// the memory of the warnings). A proxy on another host or in a
		// container has a local address.
		logMu.Lock()
		log := logger
		logMu.Unlock()
		if log == nil {
			log = slog.Default()
		}
		log.Debug("forwarding header from a public peer: ignored", "header", header, "peer", peer.String())
		return
	}
	logMu.Lock()
	t := now()
	p := peers[peer]
	if p == nil {
		if len(peers) >= warnPeers {
			for a, old := range peers {
				if t.Sub(old.seen) >= warnEvery {
					delete(peers, a)
				}
			}
			if len(peers) >= warnPeers {
				logMu.Unlock()
				return
			}
		}
		p = &peerState{}
		peers[peer] = p
	}
	p.seen = t
	if !p.warned.IsZero() && t.Sub(p.warned) < warnEvery {
		logMu.Unlock()
		return
	}
	p.warned = t
	log := logger
	logMu.Unlock()
	if log == nil {
		log = slog.Default()
	}
	log.Warn("forwarding header from a peer that is not a trusted proxy: ignored, the peer's address is used; "+
		"if this peer is your reverse proxy, set "+EnvVar+" to its address or network "+
		"(until then the server takes the proxy for the client, and NuviraHub Pro refuses sign-in from the Internet through it)",
		"header", header, "peer", peer.String(), "example", EnvVar+"="+peer.String())
}

// StartupHint is the line logged at start-up about NUVIRA_TRUSTED_PROXIES
// (its value as read from the environment).
func StartupHint(log *slog.Logger, value string) {
	if strings.TrimSpace(value) == "" {
		log.Info(EnvVar + " not set: reverse-proxy headers (X-Forwarded-For, X-Forwarded-Proto) are believed only from this machine; " +
			"behind a reverse proxy on another host or in another container, set it to the proxy's address or network " +
			"(a warning with the value to set is logged at the first request through such a proxy)")
		return
	}
	log.Info("trusted reverse proxies", "proxies", value)
}

// cgnat is the shared address space of RFC 6598 (carrier-grade NAT, Tailscale).
var cgnat = netip.MustParsePrefix("100.64.0.0/10")

// local tells whether a peer could be a proxy of the server's own network:
// private, link-local or shared (CGNAT) address.
func local(ip netip.Addr) bool {
	return ip.IsPrivate() || ip.IsLinkLocalUnicast() || cgnat.Contains(ip)
}

// hostOf is addr without port and brackets.
func hostOf(addr string) string {
	if h, _, err := net.SplitHostPort(addr); err == nil {
		return h
	}
	return strings.Trim(addr, "[]")
}

// parseHost reads an IP address with or without port and brackets; IPv4 mapped
// into IPv6 becomes IPv4 (one address, one spelling, for limits and lists).
func parseHost(addr string) (netip.Addr, bool) {
	ip, err := netip.ParseAddr(hostOf(addr))
	if err != nil {
		return netip.Addr{}, false
	}
	return ip.Unmap(), true
}
