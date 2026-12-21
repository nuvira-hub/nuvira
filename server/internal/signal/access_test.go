package signal

import (
	"net/http"
	"sync"
	"testing"
	"time"

	"github.com/nuvira-hub/nuvira/server/internal/ext"
	"github.com/nuvira-hub/nuvira/server/internal/pb"
)

// accessModule is a module with accounts and lists of who may connect (A1): the
// token "tok-anna" is the account "anna"; only the viewers in allow (IDs or
// accounts) may connect to the devices in guarded.
type accessModule struct {
	mu      sync.Mutex
	guarded map[string]bool
	allow   map[string]bool
	asked   []string
	events  []ext.SessionEvent
}

func (m *accessModule) Features() []string          { return nil }
func (m *accessModule) Policy() (*pb.Policy, error) { return nil, nil }
func (m *accessModule) Routes(*http.ServeMux)       {}
func (m *accessModule) Api(ext.Conn, *pb.ApiRequest, *pb.ApiResponse) (bool, error) {
	return false, nil
}

func (m *accessModule) SessionEvent(ev ext.SessionEvent) {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.events = append(m.events, ev)
}

func (m *accessModule) ViewerAccount(token string) string {
	if token == "tok-anna" {
		return "anna"
	}
	return ""
}

func (m *accessModule) MayConnect(viewerID, account, agentID string) bool {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.asked = append(m.asked, viewerID+"/"+account+"/"+agentID)
	return !m.guarded[agentID] || m.allow[viewerID] || (account != "" && m.allow[account])
}

func (m *accessModule) ConsoleAccess(agentID string) *pb.ConsoleAccess {
	m.mu.Lock()
	defer m.mu.Unlock()
	if !m.guarded[agentID] {
		return nil
	}
	ca := &pb.ConsoleAccess{On: true}
	for v, ok := range m.allow {
		if ok && v != "anna" {
			ca.ViewerIds = append(ca.ViewerIds, v)
		}
	}
	return ca
}

func (m *accessModule) kinds() []string {
	m.mu.Lock()
	defer m.mu.Unlock()
	var kinds []string
	for _, ev := range m.events {
		kinds = append(kinds, ev.Kind+":"+ev.Reason)
	}
	return kinds
}

// A1: the console's lists refuse a viewer before the agent hears of it; an
// allowed one reaches the agent with its account; the device learns its list at
// registration and when it changes.
func TestSessionAccess(t *testing.T) {
	mod := &accessModule{guarded: map[string]bool{}, allow: map[string]bool{}}
	ts := startServer(t, mod)
	open := ts.device(t, "open agent")
	ts.waitOnline(t, open.id, true)
	if open.regAnswer.ConsoleAccess != nil {
		t.Fatalf("no list, but registered with %v", open.regAnswer.ConsoleAccess)
	}
	viewer := ts.device(t, "viewer")

	// The agent registered while the module guards it: its list comes with Registered.
	guardedAgent := ts.dial(t)
	if err := guardedAgent.register(nil, "guarded agent", false); err != nil {
		t.Fatal(err)
	}
	mod.mu.Lock()
	mod.guarded[guardedAgent.id] = true
	mod.allow[viewer.id] = false
	mod.mu.Unlock()
	ts.waitOnline(t, guardedAgent.id, true)
	// Registered was built before the ID was guarded: ask for it again by reconnecting.
	again := ts.dial(t)
	if err := again.register(guardedAgent.key, "guarded agent", false); err != nil {
		t.Fatal(err)
	}
	if ca := again.regAnswer.ConsoleAccess; ca == nil || !ca.On || len(ca.ViewerIds) != 0 {
		t.Fatalf("registered with %v", ca)
	}
	ts.waitOnline(t, again.id, true)

	// Not allowed: refused with the agent's key, the agent hears nothing.
	connect := func(token string) {
		_ = viewer.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Connect{Connect: &pb.Connect{DeviceId: again.id, AccountToken: token}}})
	}
	connect("")
	m, err := viewer.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetError() != nil })
	if err != nil || m.GetError().Message != ext.NotAllowed {
		t.Fatalf("viewer: %v %v", m, err)
	}
	if m, err := again.readUntil(300*time.Millisecond, func(m *pb.ServerMessage) bool { return m.GetIncoming() != nil }); err == nil {
		t.Fatalf("agent heard of a refused request: %v", m)
	}
	if got := mod.kinds(); len(got) != 2 || got[0] != "requested:" || got[1] != "rejected:"+ext.NotAllowed {
		t.Fatalf("events %v", got)
	}

	// The account on the list: allowed, and the agent gets the account's name.
	mod.mu.Lock()
	mod.allow["anna"] = true
	mod.mu.Unlock()
	connect("tok-anna")
	in, err := again.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetIncoming() != nil })
	if err != nil || in.GetIncoming().ViewerAccount != "anna" || in.GetIncoming().ViewerId != viewer.id {
		t.Fatalf("agent: %v %v", in, err)
	}
	_ = again.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Reject{Reject: &pb.Reject{SessionId: in.GetIncoming().SessionId}}})
	if _, err := viewer.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetError() != nil }); err != nil {
		t.Fatal(err)
	}
	// A token that is not valid: no account, refused again.
	connect("tok-other")
	m, err = viewer.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetError() != nil })
	if err != nil || m.GetError().Message != ext.NotAllowed {
		t.Fatalf("viewer with an invalid token: %v %v", m, err)
	}

	// A device without a list: everyone, with the account passed on.
	connect2 := &pb.Connect{DeviceId: open.id, AccountToken: "tok-anna"}
	_ = viewer.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Connect{Connect: connect2}})
	in, err = open.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetIncoming() != nil })
	if err != nil || in.GetIncoming().ViewerAccount != "anna" {
		t.Fatalf("open agent: %v %v", in, err)
	}

	// The list changed: sent to the device's own connection.
	mod.mu.Lock()
	mod.allow[viewer.id] = true
	mod.mu.Unlock()
	if !ts.srv.SendConsoleAccess(again.id, mod.ConsoleAccess(again.id)) {
		t.Fatal("not sent")
	}
	m, err = again.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetConsoleAccess() != nil })
	if err != nil || !m.GetConsoleAccess().On || len(m.GetConsoleAccess().ViewerIds) != 1 || m.GetConsoleAccess().ViewerIds[0] != viewer.id {
		t.Fatalf("change: %v %v", m, err)
	}
	// nil: no list any more (an empty message, "on" false).
	if !ts.srv.SendConsoleAccess(open.id, nil) {
		t.Fatal("not sent")
	}
	m, err = open.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetConsoleAccess() != nil })
	if err != nil || m.GetConsoleAccess().On {
		t.Fatalf("no list: %v %v", m, err)
	}
	if ts.srv.SendConsoleAccess("123456789", nil) {
		t.Fatal("sent to a device that is not connected")
	}
	var _ ext.ConsoleAccessSender = ts.srv
}
