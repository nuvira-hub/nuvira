package proxytrust

import (
	"net/http"
	"net/netip"
	"testing"
)

// FuzzForwarded gives any peer, forwarding headers and list of proxies: a peer
// that is not trusted never chooses its own address, nor says it uses HTTPS,
// and a proxy on another machine never makes a client local.
func FuzzForwarded(f *testing.F) {
	f.Add("172.18.0.0/16", "172.18.0.2:4000", "203.0.113.7, 198.51.100.2", "https")
	f.Add("", "127.0.0.1:1", "::1", "https")
	f.Add("::ffff:10.0.0.0/8,fe80::1", "[fe80::1%eth0]:1", "[2001:db8::1]:443", "HTTPS ")
	f.Add("::/0", "192.0.2.1", "127.0.0.1", "")
	f.Fuzz(func(t *testing.T, proxies, peer, forwarded, proto string) {
		list, err := Parse(proxies)
		if err != nil {
			list = nil
		}
		for _, p := range list {
			if !p.IsValid() || p != p.Masked() {
				t.Fatalf("%q gives %v", proxies, p)
			}
		}
		SetTrusted(list)
		defer SetTrusted(nil)
		h := http.Header{"X-Forwarded-For": {forwarded}, "X-Forwarded-Proto": {proto}}
		client := ClientIP(peer, h)
		if !Trusted(peer) {
			if client != ClientIP(peer, http.Header{}) {
				t.Fatalf("%q, not trusted, became %q with %q", peer, client, forwarded)
			}
			if ForwardedHTTPS(peer, h) {
				t.Fatalf("%q, not trusted, said it uses HTTPS", peer)
			}
			return
		}
		from, _ := parseHost(peer)
		if ip, err := netip.ParseAddr(client); err == nil && ip.IsLoopback() && !from.IsLoopback() {
			t.Fatalf("%q made its client local: %q", peer, client)
		}
	})
}
