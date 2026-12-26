package signal

import (
	"net"
	"net/netip"
	"testing"
	"time"

	"github.com/nuvira-hub/nuvira/server/internal/limits"
	"github.com/nuvira-hub/nuvira/server/internal/pb"
	"github.com/nuvira-hub/nuvira/server/internal/store"
)

func TestParseBlock(t *testing.T) {
	for in, want := range map[string]struct {
		kind  int
		value string
	}{
		"123 456 789":        {BlockDevice, "123456789"},
		"203.0.113.7":        {BlockNetwork, "203.0.113.7/32"},
		"::ffff:203.0.113.7": {BlockNetwork, "203.0.113.7/32"},
		"2001:db8::1":        {BlockNetwork, "2001:db8::1/128"},
		"203.0.113.77/24":    {BlockNetwork, "203.0.113.0/24"},
		"12345":              {BlockInvalid, ""},
		"example.com":        {BlockInvalid, ""},
	} {
		if kind, value := ParseBlock(in); kind != want.kind || value != want.value {
			t.Errorf("%q: %d %q, want %d %q", in, kind, value, want.kind, want.value)
		}
	}
}

func TestBlocklist(t *testing.T) {
	var b blocklist
	b.set([]store.Block{{Value: "123456789"}, {Value: "203.0.113.0/24"}, {Value: "2001:db8::/48"}})
	if !b.device("123456789") || b.device("987654321") {
		t.Fatal("device blocks")
	}
	for ip, want := range map[string]bool{"203.0.113.9": true, "203.0.114.9": false, "2001:db8:0:5::1": true, "2001:db9::1": false} {
		if b.address(netip.MustParseAddr(ip)) != want {
			t.Errorf("%s blocked = %v", ip, !want)
		}
	}
}

func TestLimiter(t *testing.T) {
	l := newLimiter(rate{perMinute: 6, burst: 3})
	key := netip.MustParseAddr("2001:db8:1:2:3:4:5:6")
	now := time.Now()
	for i := range 3 {
		if !l.allow(key, now) {
			t.Fatalf("request %d refused within the burst", i+1)
		}
	}
	if l.allow(key, now) || l.allow(netip.MustParseAddr("2001:db8:1:2::9"), now) {
		t.Fatal("request beyond the burst accepted (same address or same /64)")
	}
	if !l.allow(netip.MustParseAddr("198.51.100.1"), now) {
		t.Fatal("another address shares the limit")
	}
	for range 10 {
		if !l.allow(netip.MustParseAddr("192.168.1.5"), now) || !l.allow(netip.MustParseAddr("::1"), now) {
			t.Fatal("local addresses limited")
		}
	}
	var off *limiter
	if !off.allow(key, now) {
		t.Fatal("limits off")
	}
	// 6 per minute: one more every 10 seconds.
	if !l.allow(key, now.Add(10*time.Second)) || l.allow(key, now.Add(11*time.Second)) {
		t.Fatal("refill")
	}
	l.prune(now.Add(time.Hour))
	if len(l.buckets) != 0 {
		t.Fatal("full buckets not forgotten")
	}
}

// A block reaches every connection of the device, not only the one it is
// reached on, stops its new requests and cuts its sessions through the relay.
func TestBlockReachesViewersAndTheirSessions(t *testing.T) {
	ts := startServer(t)
	agent := ts.device(t, "agent")
	ts.waitOnline(t, agent.id, true)
	session := func(v *testClient) *net.UDPConn {
		t.Helper()
		id := connectMany(t, v, agent, 1)[0]
		_ = agent.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Accept{Accept: &pb.Accept{SessionId: id}}})
		rt, err := agent.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetRoute() != nil })
		if err != nil {
			t.Fatal(err)
		}
		var socks [2]*net.UDPConn
		for i := range socks {
			u, err := net.ListenUDP("udp", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)})
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = u.Close() })
			relayBind(t, ts, u, rt.GetRoute().RelayToken, byte(i+1))
			socks[i] = u
		}
		return socks[0]
	}
	viewer := func(name string) *testClient {
		t.Helper()
		v := ts.dial(t)
		if err := v.register(nil, name, true); err != nil {
			t.Fatal(err)
		}
		return v
	}
	bad, good := viewer("bad"), viewer("good")
	badSock := session(bad)
	goodSock := session(good)

	// Known to be blocked, not disconnected yet: no new session.
	ts.srv.blocked.set([]store.Block{{Value: bad.id}})
	_ = bad.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Connect{Connect: &pb.Connect{DeviceId: agent.id}}})
	m, err := bad.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetError() != nil })
	if err != nil || m.GetError().Message != "@server.blocked" {
		t.Fatalf("request of a blocked viewer: %v %v", m, err)
	}

	if err := ts.store.SetBlock(bad.id, ""); err != nil {
		t.Fatal(err)
	}
	ts.srv.reloadBlocks()
	m, err = bad.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetError() != nil })
	if err != nil || m.GetError().Message != "@server.blocked" {
		t.Fatalf("blocked viewer: %v %v", m, err)
	}
	if !closedWithin(bad, 5*time.Second) {
		t.Fatal("blocked viewer still connected")
	}
	if ts.relay.Destination(badSock.LocalAddr(), 0) != nil {
		t.Fatal("the session of the blocked viewer still goes through the relay")
	}
	if ts.relay.Destination(goodSock.LocalAddr(), 0) == nil || good.conn.Context().Err() != nil || agent.conn.Context().Err() != nil {
		t.Fatal("somebody else was cut")
	}

	// A blocked address: everything from it goes.
	if err := ts.store.SetBlock("127.0.0.0/8", ""); err != nil {
		t.Fatal(err)
	}
	ts.srv.reloadBlocks()
	if ts.relay.Destination(goodSock.LocalAddr(), 0) != nil {
		t.Fatal("a session from the blocked address still goes through the relay")
	}
	if !closedWithin(good, 5*time.Second) || !closedWithin(agent, 5*time.Second) {
		t.Fatal("a device at the blocked address still connected")
	}
}

// The messages of one connection are read at most at messageRate: later ones
// wait, none is refused or lost, and the connection stays.
func TestMessagesPaced(t *testing.T) {
	p := pacer{rate: rate{perMinute: 60, burst: 2}, tokens: 2, last: time.Now()}
	now := p.last
	for i, want := range []time.Duration{0, 0, time.Second} {
		if got := p.next(now); (got - want).Abs() > time.Millisecond {
			t.Fatalf("message %d waits %v, want %v", i+1, got, want)
		}
	}
	if got := p.next(now.Add(10 * time.Second)); got != 0 {
		t.Fatalf("after a pause: %v", got)
	}

	defer func(r rate) { messageRate = r }(messageRate)
	messageRate = rate{perMinute: 6000, burst: 10} // 100 a second
	flood := func(mode limits.Mode) time.Duration {
		t.Helper()
		ts := startServerWith(t, func(s *Server) { s.SetLimitMode(mode) })
		c := ts.device(t, "busy")
		start := time.Now()
		const n = 110
		for i := range n {
			if err := c.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Api{Api: &pb.ApiRequest{Id: uint32(i + 1)}}}); err != nil {
				t.Fatal(err)
			}
		}
		for i := range n {
			if m, err := c.read(5 * time.Second); err != nil || m.GetApi().GetId() != uint32(i+1) {
				t.Fatalf("answer %d: %v %v", i+1, m, err)
			}
		}
		return time.Since(start)
	}
	if took := flood(limits.All); took < 900*time.Millisecond {
		t.Fatalf("110 messages at 100 a second, burst 10: %v", took)
	}
	// The default: a local address has no limits.
	if took := flood(limits.Public); took > 900*time.Millisecond {
		t.Fatalf("local address paced: %v", took)
	}
}

// Names are looked up only within the limit of the connection requests, so the
// answer over the limit is the same for a name that exists and one that does not.
func TestNamesNotLookedUpOverTheLimit(t *testing.T) {
	ts := startServerWith(t, func(s *Server) {
		s.SetLimitMode(limits.All)
		s.connectLimit = newLimiterMode(rate{perMinute: 0.001, burst: 1}, limits.All)
	})
	agent := ts.device(t, "agent")
	if _, err := ts.store.SetAlias(agent.id, "reception"); err != nil {
		t.Fatal(err)
	}
	ts.waitOnline(t, agent.id, true)
	v := ts.dial(t)
	if err := v.register(nil, "viewer", true); err != nil {
		t.Fatal(err)
	}
	for i, want := range []string{"@server.unreachable", "@server.rate_limited", "@server.rate_limited"} {
		name := []string{"nobody", "nobody", "reception"}[i]
		_ = v.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Connect{Connect: &pb.Connect{DeviceId: name}}})
		m, err := v.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetError() != nil })
		if err != nil || m.GetError().Message != want {
			t.Fatalf("%s: %v %v, want %s", name, m, err, want)
		}
	}
}

// Changes of alias have a budget per address; over it the device keeps the
// alias it has, and hears why.
func TestAliasChangesLimited(t *testing.T) {
	ts := startServerWith(t, func(s *Server) {
		s.SetLimitMode(limits.All)
		s.aliasLimit = newLimiterMode(rate{perMinute: 0.001, burst: 1}, limits.All)
	})
	dev := ts.device(t, "dev")
	for i, want := range []string{"", "@server.rate_limited"} {
		_ = dev.send(&pb.ClientMessage{Msg: &pb.ClientMessage_SetAlias{SetAlias: &pb.SetAlias{Alias: []string{"first", "second"}[i]}}})
		m, err := dev.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetAliasState() != nil })
		if err != nil || m.GetAliasState().Alias != "first" || m.GetAliasState().Error != want {
			t.Fatalf("change %d: %v %v", i+1, m, err)
		}
	}
}
