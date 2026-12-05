package proxytrust

import (
	"bytes"
	"log/slog"
	"net/http"
	"strconv"
	"strings"
	"testing"
	"time"
)

// configure sets the trusted proxies for one test and logs into the returned
// buffer; the setting goes back to loopback only at the end.
func configure(t *testing.T, value string) *bytes.Buffer {
	t.Helper()
	var buf bytes.Buffer
	if err := Configure(value, slog.New(slog.NewTextHandler(&buf, nil))); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = Configure("", nil) })
	return &buf
}

func TestParse(t *testing.T) {
	list, err := Parse(" 172.18.0.0/16, 192.168.1.20 ,,fd00::/8, ::ffff:10.0.0.0/104, 2001:db8::1, 10.1.2.3/8")
	if err != nil {
		t.Fatal(err)
	}
	var got []string
	for _, p := range list {
		got = append(got, p.String())
	}
	want := "172.18.0.0/16 192.168.1.20/32 fd00::/8 10.0.0.0/8 2001:db8::1/128 10.0.0.0/8"
	if strings.Join(got, " ") != want {
		t.Fatalf("%v, want %s", got, want)
	}
	if list, err := Parse(""); err != nil || len(list) != 0 {
		t.Fatalf("empty: %v %v", list, err)
	}
}

// A malformed setting stops the server at startup with a message that names
// the variable and the wrong item.
func TestMalformedSettingIsAnError(t *testing.T) {
	for _, v := range []string{"proxy.lan", "172.18.0.0/33", "10.0.0.0/", "192.168.1.300", "fe80::1%eth0", "10.0.0.1:80", "*"} {
		err := Configure(v, nil)
		if err == nil {
			t.Errorf("%q accepted", v)
			continue
		}
		if !strings.Contains(err.Error(), EnvVar) || !strings.Contains(err.Error(), v) {
			t.Errorf("%q: unclear error %q", v, err)
		}
	}
	_ = Configure("", nil)
}

func TestTrusted(t *testing.T) {
	configure(t, "172.18.0.0/16, 192.168.1.20, fd00:1::/64")
	for peer, want := range map[string]bool{
		"127.0.0.1:1":           true, // loopback: always
		"127.9.9.9":             true,
		"[::1]:1":               true,
		"[::ffff:127.0.0.1]:1":  true,
		"172.18.0.5:443":        true, // listed network
		"[::ffff:172.18.0.5]:1": true,
		"192.168.1.20:1":        true, // listed address
		"[fd00:1::9]:1":         true,
		"192.168.1.21:1":        false, // LAN, not listed
		"10.0.0.2:1":            false,
		"[fe80::1%eth0]:1":      false,
		"203.0.113.5:1":         false,
		"garbage":               false,
		"":                      false,
	} {
		if got := Trusted(peer); got != want {
			t.Errorf("%q: %v, want %v", peer, got, want)
		}
	}
}

// Loopback trusted, a listed network trusted, a LAN peer not trusted (header
// ignored), the Internet not trusted.
func TestClientIP(t *testing.T) {
	configure(t, "172.18.0.0/16")
	for _, c := range []struct {
		remote string
		fwd    []string
		want   string
	}{
		{"203.0.113.7:4000", nil, "203.0.113.7"},
		{"203.0.113.7:4000", []string{"10.9.9.9"}, "203.0.113.7"},              // Internet: ignored
		{"127.0.0.1:4000", []string{"1.2.3.4, 198.51.100.4"}, "198.51.100.4"},  // loopback proxy: the last entry
		{"172.18.0.3:4000", []string{"1.2.3.4, 198.51.100.4"}, "198.51.100.4"}, // listed proxy
		{"192.168.1.50:4000", []string{"198.51.100.4"}, "192.168.1.50"},        // LAN peer, not listed: ignored
		{"10.0.0.2:1", []string{"127.0.0.1"}, "10.0.0.2"},
		{"[fe80::1]:1", []string{"6.6.6.6"}, "fe80::1"},
		{"127.0.0.1:1", []string{"1.1.1.1", "2.2.2.2, 3.3.3.3"}, "3.3.3.3"}, // last line
		{"127.0.0.1:1", []string{"1.1.1.1", "garbage"}, "127.0.0.1"},        // last entry unreadable: the peer
		{"127.0.0.1:1", []string{""}, "127.0.0.1"},
		{"127.0.0.1:1", []string{"::ffff:8.8.8.8"}, "8.8.8.8"},                            // one spelling per address
		{"[::1]:1", []string{"[2001:db8::5]:443"}, "2001:db8::5"},                         // brackets and port stripped
		{"172.18.0.3:1", []string{"8.8.8.8, 192.168.1.10, 192.168.1.10"}, "192.168.1.10"}, // no right-to-left walk
		// A loopback client only through a proxy on loopback.
		{"172.18.0.3:1", []string{"127.0.0.1"}, "172.18.0.3"},
		{"172.18.0.3:1", []string{"::1"}, "172.18.0.3"},
		{"127.0.0.1:1", []string{"127.0.0.1"}, "127.0.0.1"},
		{"[::1]:1", []string{"::1"}, "::1"},
		{"not-an-address", []string{"9.9.9.9"}, "not-an-address"},
		{"[::ffff:203.0.113.7]:1", nil, "203.0.113.7"},
	} {
		r := &http.Request{RemoteAddr: c.remote, Header: http.Header{"X-Forwarded-For": c.fwd}}
		if c.fwd == nil {
			r.Header = http.Header{}
		}
		if got := Client(r); got != c.want {
			t.Errorf("%s + %q: %q, want %q", c.remote, c.fwd, got, c.want)
		}
	}
}

// Without NUVIRA_TRUSTED_PROXIES only loopback is a proxy: a LAN peer (the old
// rule trusted every private address) cannot choose its address any more.
func TestDefaultIsLoopbackOnly(t *testing.T) {
	configure(t, "")
	for remote, want := range map[string]string{
		"127.0.0.1:1":       "203.0.113.9",
		"[::1]:1":           "203.0.113.9",
		"192.168.178.185:1": "192.168.178.185",
		"172.17.0.1:1":      "172.17.0.1",
		"10.0.0.2:1":        "10.0.0.2",
	} {
		r := &http.Request{RemoteAddr: remote, Header: http.Header{"X-Forwarded-For": {"203.0.113.9"}}}
		if got := Client(r); got != want {
			t.Errorf("%s: %q, want %q", remote, got, want)
		}
	}
}

func TestForwardedHTTPS(t *testing.T) {
	configure(t, "172.18.0.0/16")
	for _, c := range []struct {
		remote, proto string
		want          bool
	}{
		{"127.0.0.1:1", "https", true},
		{"127.0.0.1:1", " HTTPS ", true},
		{"127.0.0.1:1", "http", false},
		{"127.0.0.1:1", "", false},
		{"172.18.0.3:1", "https", true},
		{"192.168.1.50:1", "https", false}, // LAN peer, not listed
		{"203.0.113.5:1", "https", false},
		{"garbage", "https", false},
	} {
		h := http.Header{}
		if c.proto != "" {
			h.Set("X-Forwarded-Proto", c.proto)
		}
		if got := ForwardedHTTPS(c.remote, h); got != c.want {
			t.Errorf("%s %q: %v, want %v", c.remote, c.proto, got, c.want)
		}
	}
}

// A forwarding header from an untrusted peer logs what to set, once per peer
// per hour; trusted peers and requests without the header log nothing.
func TestWarningOncePerPeerPerHour(t *testing.T) {
	buf := configure(t, "172.18.0.0/16")
	clock := time.Date(2026, 12, 1, 10, 0, 0, 0, time.UTC)
	now = func() time.Time { return clock }
	t.Cleanup(func() { now = time.Now })
	req := func(remote string, fwd bool) *http.Request {
		r := &http.Request{RemoteAddr: remote, Header: http.Header{}}
		if fwd {
			r.Header.Set("X-Forwarded-For", "203.0.113.9")
		}
		return r
	}
	Client(req("127.0.0.1:1", true))
	Client(req("172.18.0.3:1", true))
	Client(req("192.168.1.50:1", false))
	Client(req("203.0.113.5:1", true)) // public: a scanner, not advice to trust it
	if buf.Len() != 0 {
		t.Fatalf("logged without reason: %s", buf)
	}
	Client(req("192.168.1.50:1", true))
	Client(req("192.168.1.50:2", true))
	ForwardedHTTPS("192.168.1.50:3", http.Header{"X-Forwarded-Proto": {"https"}})
	if n := strings.Count(buf.String(), "level=WARN"); n != 1 {
		t.Fatalf("%d warnings, want 1: %s", n, buf)
	}
	if !strings.Contains(buf.String(), "NUVIRA_TRUSTED_PROXIES=192.168.1.50") {
		t.Fatalf("the warning does not say what to set: %s", buf)
	}
	Client(req("192.168.1.51:1", true)) // another peer
	clock = clock.Add(59 * time.Minute)
	Client(req("192.168.1.50:1", true))
	if n := strings.Count(buf.String(), "level=WARN"); n != 2 {
		t.Fatalf("%d warnings, want 2", n)
	}
	clock = clock.Add(2 * time.Minute)
	Client(req("192.168.1.50:1", true))
	if n := strings.Count(buf.String(), "level=WARN"); n != 3 {
		t.Fatalf("%d warnings after an hour, want 3", n)
	}
}

// Many peers cannot grow the memory of the warnings without limit.
func TestWarningMemoryBounded(t *testing.T) {
	configure(t, "")
	for i := range 2000 {
		ClientIP("10.1."+strconv.Itoa(i/256)+"."+strconv.Itoa(i%256)+":1", http.Header{"X-Forwarded-For": {"1.1.1.1"}})
	}
	logMu.Lock()
	n := len(peers)
	logMu.Unlock()
	if n > warnPeers {
		t.Fatalf("%d peers remembered", n)
	}
}

// UntrustedProxy explains a refusal only for a local peer, not trusted, that
// sent a forwarding header; Recent lists those seen in the last hour.
func TestUntrustedProxyAndRecent(t *testing.T) {
	configure(t, "172.18.0.0/16")
	clock := time.Date(2026, 12, 1, 10, 0, 0, 0, time.UTC)
	now = func() time.Time { return clock }
	t.Cleanup(func() { now = time.Now })
	proto := http.Header{"X-Forwarded-Proto": {"https"}}
	fwd := http.Header{"X-Forwarded-For": {"203.0.113.9"}}
	cases := []struct {
		peer string
		h    http.Header
		want bool
	}{
		{"192.168.1.7:443", proto, true},
		{"192.168.1.7:443", fwd, true},
		{"[fd00::7]:443", proto, true},
		{"100.64.1.2:1", proto, true},
		{"192.168.1.7:443", http.Header{}, false}, // no header: a LAN client
		{"172.18.0.3:1", proto, false},            // trusted
		{"127.0.0.1:1", proto, false},             // loopback, always trusted
		{"203.0.113.5:1", proto, false},           // public: not a proxy to advise on
		{"not-an-ip", proto, false},
	}
	for _, c := range cases {
		if got := UntrustedProxy(c.peer, c.h); got != c.want {
			t.Errorf("UntrustedProxy(%s, %v) = %v, want %v", c.peer, c.h, got, c.want)
		}
	}
	if got := Recent(); len(got) != 0 {
		t.Fatalf("UntrustedProxy alone must not remember peers: %v", got)
	}
	ForwardedHTTPS("192.168.1.7:443", proto)
	clock = clock.Add(time.Minute)
	ClientIP("10.0.0.9:1", fwd)
	ForwardedHTTPS("203.0.113.5:1", proto)
	ClientIP("172.18.0.3:1", fwd)
	if got := strings.Join(Recent(), ","); got != "10.0.0.9,192.168.1.7" {
		t.Fatalf("Recent = %s", got)
	}
	// Seen again after its warning: still listed, the newest first.
	clock = clock.Add(30 * time.Minute)
	ClientIP("192.168.1.7:443", fwd)
	if got := strings.Join(Recent(), ","); got != "192.168.1.7,10.0.0.9" {
		t.Fatalf("Recent = %s", got)
	}
	clock = clock.Add(45 * time.Minute)
	if got := strings.Join(Recent(), ","); got != "192.168.1.7" {
		t.Fatalf("Recent after an hour = %s", got)
	}
}

// The start-up line says what to do when the setting is empty, and the value
// when it is set.
func TestStartupHint(t *testing.T) {
	var buf strings.Builder
	log := slog.New(slog.NewTextHandler(&buf, nil))
	StartupHint(log, " ")
	if !strings.Contains(buf.String(), "NUVIRA_TRUSTED_PROXIES not set") || !strings.Contains(buf.String(), "level=INFO") {
		t.Fatalf("empty: %s", buf.String())
	}
	buf.Reset()
	StartupHint(log, "192.168.1.7")
	if !strings.Contains(buf.String(), "proxies=192.168.1.7") {
		t.Fatalf("set: %s", buf.String())
	}
}
