package signal

import (
	"testing"
	"time"

	"github.com/nuvira-hub/nuvira/server/internal/pb"
)

// A request sent to an agent's connection that died with the network (the agent
// registers again on a new one after the cut) is sent again on the new one, so
// the viewer reconnecting after that cut gets its route instead of waiting for
// pendingTimeout (docs/55-reconnection.md); a request to an agent that goes
// offline is answered at once.
func TestPendingRequestFollowsTheAgentsNewConnection(t *testing.T) {
	ts := startServer(t)
	agent := ts.device(t, "agent")
	viewer := ts.dial(t)
	if err := viewer.register(nil, "viewer", true); err != nil {
		t.Fatal(err)
	}
	ts.waitOnline(t, agent.id, true)
	_ = viewer.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Connect{Connect: &pb.Connect{DeviceId: agent.id}}})
	first, err := agent.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetIncoming() != nil })
	if err != nil {
		t.Fatal(err)
	}
	// The old connection never answers; the agent comes back on a new one.
	again := ts.dial(t)
	if err := again.register(agent.key, "agent", false); err != nil {
		t.Fatal(err)
	}
	m, err := again.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetIncoming() != nil })
	if err != nil {
		t.Fatalf("request not sent again: %v", err)
	}
	in := m.GetIncoming()
	if in.SessionId != first.GetIncoming().SessionId || in.ViewerId != viewer.id {
		t.Fatalf("another request: %v", in)
	}
	_ = again.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Accept{Accept: &pb.Accept{SessionId: in.SessionId}}})
	if _, err := viewer.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetRoute() != nil }); err != nil {
		t.Fatalf("no route for the viewer: %v", err)
	}

	// A request to an agent that goes away without answering: the viewer is told now.
	_ = viewer.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Connect{Connect: &pb.Connect{DeviceId: agent.id}}})
	if _, err := again.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetIncoming() != nil }); err != nil {
		t.Fatal(err)
	}
	_ = again.conn.CloseWithError(0, "")
	start := time.Now()
	m, err = viewer.readUntil(10*time.Second, func(m *pb.ServerMessage) bool { return m.GetError() != nil })
	if err != nil {
		t.Fatal(err)
	}
	if m.GetError().Message != "@server.unreachable" || time.Since(start) > 5*time.Second {
		t.Fatalf("answer %q after %v", m.GetError().Message, time.Since(start))
	}
	ts.srv.mu.Lock()
	left := len(ts.srv.sessions)
	ts.srv.mu.Unlock()
	if left != 0 {
		t.Fatalf("%d requests left", left)
	}
}
