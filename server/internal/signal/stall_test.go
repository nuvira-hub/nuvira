package signal

// SRV-2: a client that stops reading its stream must not block the goroutines
// that send to it (the agent's goroutine, the expiry loop).

import (
	"context"
	"fmt"
	"net"
	"net/http/httptest"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/coder/websocket"
	"github.com/quic-go/quic-go"

	"github.com/nuvira-hub/nuvira/server/internal/pb"
)

const testSendTimeout = 2 * time.Second

func shortSendTimeout(s *Server) { s.sendTimeout = testSendTimeout }

// stalledViewer registers an apiOnly viewer with a tiny stream receive window,
// so that a few kilobytes of messages it never reads block the server's writes.
func stalledViewer(t *testing.T, ts *testServer) *testClient {
	t.Helper()
	c := ts.dialWith(t, &quic.Config{KeepAlivePeriod: 5 * time.Second, MaxIdleTimeout: 30 * time.Second,
		InitialStreamReceiveWindow: 1024, MaxStreamReceiveWindow: 1024})
	if err := c.register(nil, "stalled", true); err != nil {
		t.Fatal(err)
	}
	return c
}

// connectMany sends n Connect to the agent from v and reads the agent's Incoming
// for each one; it returns their session IDs.
func connectMany(t *testing.T, v, agent *testClient, n int) []string {
	t.Helper()
	for range n {
		if err := v.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Connect{Connect: &pb.Connect{DeviceId: agent.id}}}); err != nil {
			t.Fatal(err)
		}
	}
	ids := make([]string, 0, n)
	for range n {
		m, err := agent.readUntil(10*time.Second, func(m *pb.ServerMessage) bool { return m.GetIncoming() != nil })
		if err != nil {
			t.Fatalf("incoming %d: %v", len(ids)+1, err)
		}
		ids = append(ids, m.GetIncoming().SessionId)
	}
	return ids
}

func closedWithin(c *testClient, d time.Duration) bool {
	select {
	case <-c.conn.Context().Done():
		return true
	case <-time.After(d):
		return false
	}
}

// The agent rejects many requests of a viewer that does not read: the agent's
// goroutine writes the rejections to that viewer and used to block on it with
// no time limit, so the agent could not serve anybody else (reproduced in
// Phase 3/4). Now the write gives up after sendTimeout, the stalled viewer is
// disconnected, and an honest viewer gets its Route.
func TestStalledViewerDoesNotBlockAgent(t *testing.T) {
	ts := startServerWith(t, shortSendTimeout)
	agent := ts.device(t, "agent")
	ts.waitOnline(t, agent.id, true)
	bad := stalledViewer(t, ts)
	for _, id := range connectMany(t, bad, agent, 200) {
		_ = agent.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Reject{Reject: &pb.Reject{SessionId: id, Reason: "@agent.rejected"}}})
	}
	start := time.Now()
	good := ts.dial(t)
	if err := good.register(nil, "good", true); err != nil {
		t.Fatal(err)
	}
	_ = good.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Connect{Connect: &pb.Connect{DeviceId: agent.id}}})
	in, err := agent.readUntil(testSendTimeout+5*time.Second, func(m *pb.ServerMessage) bool {
		return m.GetIncoming() != nil && m.GetIncoming().ViewerId == good.id
	})
	if err != nil {
		t.Fatalf("incoming of the honest viewer: %v", err)
	}
	_ = agent.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Accept{Accept: &pb.Accept{SessionId: in.GetIncoming().SessionId}}})
	if _, err := good.readUntil(testSendTimeout+5*time.Second, func(m *pb.ServerMessage) bool { return m.GetRoute() != nil }); err != nil {
		t.Fatalf("honest viewer got no route: %v", err)
	}
	t.Logf("honest viewer routed %v after the stall started", time.Since(start).Round(time.Millisecond))
	if !closedWithin(bad, testSendTimeout+5*time.Second) {
		t.Fatal("the viewer that does not read is still connected")
	}
	if agent.conn.Context().Err() != nil {
		t.Fatal("the agent was disconnected")
	}
}

// The expiry loop sends "@agent.no_answer" (protocol 2 viewers) to every viewer whose request
// expired; a viewer that does not read used to stop it for good (no more
// expiries for anybody). Now it costs at most one sendTimeout.
func TestStalledViewerDoesNotBlockExpiry(t *testing.T) {
	ts := startServerWith(t, shortSendTimeout)
	agent := ts.device(t, "agent")
	ts.waitOnline(t, agent.id, true)
	bad := stalledViewer(t, ts)
	connectMany(t, bad, agent, 200)
	good := ts.dial(t)
	if err := good.register(nil, "good", true); err != nil {
		t.Fatal(err)
	}
	connectMany(t, good, agent, 1)

	done := make(chan struct{})
	go func() {
		ts.srv.expire(time.Now().Add(pendingTimeout + time.Second))
		close(done)
	}()
	select {
	case <-done:
	case <-time.After(testSendTimeout + 5*time.Second):
		t.Fatal("expire blocked by the viewer that does not read")
	}
	m, err := good.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetError() != nil })
	if err != nil || m.GetError().Message != "@agent.no_answer" {
		t.Fatalf("honest viewer: %v %v", m, err)
	}
	ts.srv.mu.Lock()
	left := len(ts.srv.sessions)
	ts.srv.mu.Unlock()
	if left != 0 {
		t.Fatalf("%d requests not expired", left)
	}
	if !closedWithin(bad, 5*time.Second) {
		t.Fatal("the viewer that does not read is still connected")
	}
}

// A request the agent never answers expires with "@agent.device_no_answer" for
// viewers that know the key (protocol 3), "@agent.no_answer" for older ones
// (they would show the raw new key).
func TestExpiryMessageFollowsViewerProtocol(t *testing.T) {
	ts := startServer(t)
	agent := ts.device(t, "agent")
	ts.waitOnline(t, agent.id, true)
	cases := []struct {
		protocol uint32
		want     string
	}{
		{1, "@agent.no_answer"},
		{2, "@agent.no_answer"},
		{3, "@agent.device_no_answer"},
		{4, "@agent.device_no_answer"},
	}
	viewers := make([]*testClient, len(cases))
	for i, c := range cases {
		v := ts.dial(t)
		if err := v.registerProtocol(nil, "viewer", true, c.protocol); err != nil {
			t.Fatal(err)
		}
		connectMany(t, v, agent, 1)
		viewers[i] = v
	}
	ts.srv.expire(time.Now().Add(pendingTimeout + time.Second))
	for i, c := range cases {
		m, err := viewers[i].readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetError() != nil })
		if err != nil || m.GetError().Message != c.want {
			t.Errorf("protocol %d: %v %v, want %s", c.protocol, m, err, c.want)
		}
	}
}

// honestSession connects a new viewer to agent through the server and returns
// how long it took until the viewer had its Route.
func honestSession(t *testing.T, ts *testServer, agent *testClient, within time.Duration) time.Duration {
	t.Helper()
	good := ts.dial(t)
	if err := good.register(nil, "good", true); err != nil {
		t.Fatal(err)
	}
	start := time.Now()
	_ = good.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Connect{Connect: &pb.Connect{DeviceId: agent.id}}})
	in, err := agent.readUntil(within, func(m *pb.ServerMessage) bool { return m.GetIncoming().GetViewerId() == good.id })
	if err != nil {
		t.Fatalf("incoming of the honest viewer: %v", err)
	}
	_ = agent.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Accept{Accept: &pb.Accept{SessionId: in.GetIncoming().SessionId}}})
	if _, err := good.readUntil(within, func(m *pb.ServerMessage) bool { return m.GetRoute() != nil }); err != nil {
		t.Fatalf("honest viewer got no route: %v", err)
	}
	return time.Since(start)
}

// Several viewers that do not read, against one agent: the time the agent is
// held must not add up over them (one sendTimeout each until 0.99.22), nor
// depend on it at all: nobody waits for another client's network.
func TestSeveralStalledViewersDoNotDelayAgent(t *testing.T) {
	ts := startServerWith(t, func(s *Server) { s.sendTimeout = 5 * time.Second })
	agent := ts.device(t, "agent")
	ts.waitOnline(t, agent.id, true)
	const viewers = 5
	var bad []*testClient
	var ids []string
	for range viewers {
		v := stalledViewer(t, ts)
		bad = append(bad, v)
		ids = append(ids, connectMany(t, v, agent, 100)...)
	}
	for _, id := range ids {
		_ = agent.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Reject{Reject: &pb.Reject{SessionId: id, Reason: "@agent.rejected"}}})
	}
	if took := honestSession(t, ts, agent, 4*time.Second); took > 3*time.Second {
		t.Fatalf("honest viewer routed only after %v", took)
	}
	for i, v := range bad {
		// The last message that fits is taken by QUIC even when it cannot leave: the
		// write that gives up may be the next one, after twice sendTimeout.
		if !closedWithin(v, 20*time.Second) {
			t.Fatalf("stalled viewer %d still connected", i+1)
		}
	}
	if agent.conn.Context().Err() != nil {
		t.Fatal("the agent was disconnected")
	}
}

// A client that does not read while others send to it is disconnected when its
// queue is full, without waiting for the write to give up; whoever sends hears
// it, and nothing more is kept for it.
func TestFullQueueDisconnects(t *testing.T) {
	ts := startServer(t) // sendTimeout 30 s
	bad := ts.dialWith(t, &quic.Config{KeepAlivePeriod: 5 * time.Second, MaxIdleTimeout: 30 * time.Second,
		InitialStreamReceiveWindow: 1024, MaxStreamReceiveWindow: 1024})
	if err := bad.register(nil, "stalled", false); err != nil {
		t.Fatal(err)
	}
	ts.waitOnline(t, bad.id, true)
	ts.srv.mu.Lock()
	c := ts.srv.online[bad.id]
	ts.srv.mu.Unlock()
	refused := -1
	for i := range 4 * maxQueued {
		if !ts.srv.SendWake(bad.id, []string{"00:11:22:33:44:55"}) {
			refused = i
			break
		}
	}
	if refused < maxQueued {
		t.Fatalf("refused after %d messages, at least %d are kept", refused, maxQueued)
	}
	if !closedWithin(bad, 5*time.Second) {
		t.Fatal("still connected")
	}
	ts.waitOnline(t, bad.id, false)
	c.out.mu.Lock()
	defer c.out.mu.Unlock()
	if len(c.out.queue) != 0 || c.out.bytes != 0 {
		t.Fatalf("%d messages still kept", len(c.out.queue))
	}
}

// Messages sent by many goroutines while the client reads slowly all arrive,
// each goroutine's in its order, and a refusal comes last, before the close.
func TestQueueKeepsOrderAndLastMessage(t *testing.T) {
	ts := startServer(t)
	dev := ts.dialWith(t, &quic.Config{KeepAlivePeriod: 5 * time.Second, MaxIdleTimeout: 30 * time.Second,
		InitialStreamReceiveWindow: 1024, MaxStreamReceiveWindow: 1024})
	if err := dev.register(nil, "slow", false); err != nil {
		t.Fatal(err)
	}
	ts.waitOnline(t, dev.id, true)
	ts.srv.mu.Lock()
	c := ts.srv.online[dev.id]
	ts.srv.mu.Unlock()
	const senders, each = 4, 100
	var wg sync.WaitGroup
	for g := range senders {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for i := range each {
				ts.srv.SendWake(dev.id, []string{fmt.Sprintf("%d", g), fmt.Sprintf("%d", i)})
			}
		}()
	}
	wg.Wait()
	go func() {
		c.refuse("@server.blocked")
		_ = c.conn.CloseWithError(0, "")
	}()
	next := map[string]int{}
	got := 0
	for {
		m, err := dev.read(5 * time.Second)
		if err != nil {
			t.Fatalf("closed after %d messages, before the refusal: %v", got, err)
		}
		if e := m.GetError(); e != nil {
			if e.Message != "@server.blocked" {
				t.Fatal(e)
			}
			break
		}
		macs := m.GetWake().GetMacs()
		if len(macs) != 2 || macs[1] != fmt.Sprintf("%d", next[macs[0]]) {
			t.Fatalf("message %v, expected number %d", macs, next[macs[0]])
		}
		next[macs[0]]++
		got++
	}
	if got != senders*each {
		t.Fatalf("%d messages before the refusal, want %d", got, senders*each)
	}
	if ts.srv.SendWake(dev.id, nil) {
		t.Fatal("a message taken after the refusal")
	}
}

// A client that asks without reading the answers waits for itself: it is not
// disconnected for a full queue, and once it reads it gets every answer.
func TestOwnRequestsWaitForRoom(t *testing.T) {
	ts := startServer(t)
	c := stalledViewer(t, ts)
	const n = 3 * maxQueued
	sent := make(chan error, 1)
	go func() {
		for i := range n {
			if err := c.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Api{Api: &pb.ApiRequest{Id: uint32(i + 1)}}}); err != nil {
				sent <- err
				return
			}
		}
		sent <- nil
	}()
	time.Sleep(500 * time.Millisecond)
	for i := range n {
		m, err := c.read(10 * time.Second)
		if err != nil || m.GetApi().GetId() != uint32(i+1) {
			t.Fatalf("answer %d: %v %v", i+1, m, err)
		}
	}
	if err := <-sent; err != nil {
		t.Fatal(err)
	}
}

// wsPacketConn is the client's end of the WebSocket fallback: one binary
// message per datagram. While paused it reads nothing from the TCP connection.
type wsPacketConn struct {
	ws     *websocket.Conn
	ctx    context.Context
	cancel context.CancelFunc
	remote net.Addr
	paused atomic.Bool
}

func (c *wsPacketConn) ReadFrom(p []byte) (int, net.Addr, error) {
	for c.paused.Load() {
		select {
		case <-c.ctx.Done():
			return 0, nil, net.ErrClosed
		case <-time.After(10 * time.Millisecond):
		}
	}
	_, data, err := c.ws.Read(c.ctx)
	if err != nil {
		return 0, nil, net.ErrClosed
	}
	return copy(p, data), c.remote, nil
}

func (c *wsPacketConn) WriteTo(p []byte, _ net.Addr) (int, error) {
	return len(p), c.ws.Write(c.ctx, websocket.MessageBinary, p)
}

func (c *wsPacketConn) Close() error        { c.cancel(); return c.ws.CloseNow() }
func (c *wsPacketConn) LocalAddr() net.Addr { return &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1), Port: 1} }

// quic.Transport sets a deadline only to end its reading.
func (c *wsPacketConn) SetReadDeadline(t time.Time) error {
	if !t.IsZero() {
		c.cancel()
	}
	return nil
}
func (c *wsPacketConn) SetWriteDeadline(time.Time) error { return nil }
func (c *wsPacketConn) SetDeadline(t time.Time) error    { return c.SetReadDeadline(t) }

// The same over the WebSocket fallback: viewers that do not read their stream,
// and viewers that do not even read the TCP connection.
func TestStalledWebSocketViewersDoNotDelayAgent(t *testing.T) {
	ts := startServerWith(t, func(s *Server) { s.sendTimeout = 5 * time.Second })
	web := httptest.NewServer(ts.ws)
	t.Cleanup(web.Close)
	agent := ts.device(t, "agent")
	ts.waitOnline(t, agent.id, true)
	var ids []string
	for i := range 4 {
		ctx, cancel := context.WithCancel(context.Background())
		ws, _, err := websocket.Dial(ctx, "ws"+strings.TrimPrefix(web.URL, "http"), nil)
		if err != nil {
			t.Fatal(err)
		}
		ws.SetReadLimit(1 << 16)
		pc := &wsPacketConn{ws: ws, ctx: ctx, cancel: cancel, remote: ts.udp}
		over := *ts
		over.client = &quic.Transport{Conn: pc}
		t.Cleanup(func() { _ = pc.Close(); _ = over.client.Close() })
		v := stalledViewer(t, &over)
		ids = append(ids, connectMany(t, v, agent, 100)...)
		pc.paused.Store(i%2 == 1)
	}
	for _, id := range ids {
		_ = agent.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Reject{Reject: &pb.Reject{SessionId: id, Reason: "@agent.rejected"}}})
	}
	if took := honestSession(t, ts, agent, 4*time.Second); took > 3*time.Second {
		t.Fatalf("honest viewer routed only after %v", took)
	}
	if agent.conn.Context().Err() != nil {
		t.Fatal("the agent was disconnected")
	}
}
