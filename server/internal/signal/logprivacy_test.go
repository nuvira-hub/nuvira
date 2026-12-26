package signal

import (
	"log/slog"
	"strings"
	"testing"
	"time"

	"github.com/nuvira-hub/nuvira/server/internal/ext"
	"github.com/nuvira-hub/nuvira/server/internal/pb"
)

// The log at its default level does not tell who connected to whom, nor how
// and how long; at debug it does. A session on the local network, which the
// server hears of only from the agent's report, leaves nothing at all without a
// module that keeps a session log.
func TestLogDoesNotTellWhoConnectsToWhom(t *testing.T) {
	run := func(level slog.Level, modules ...ext.Module) (log string, agent, viewer string) {
		t.Helper()
		out := &syncBuffer{}
		ts := startServerWith(t, func(s *Server) {
			s.log = slog.New(slog.NewTextHandler(out, &slog.HandlerOptions{Level: level}))
		}, modules...)
		a := ts.device(t, "Marys-PC")
		ts.waitOnline(t, a.id, true)
		v := ts.dial(t)
		if err := v.register(nil, "Johns-PC", true); err != nil {
			t.Fatal(err)
		}
		id := connectMany(t, v, a, 1)[0]
		_ = a.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Accept{Accept: &pb.Accept{SessionId: id}}})
		if _, err := v.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetRoute() != nil }); err != nil {
			t.Fatal(err)
		}
		_ = a.send(&pb.ClientMessage{Msg: &pb.ClientMessage_SessionReport{SessionReport: &pb.SessionReport{
			SessionId: id, DurationS: 4321, Access: "permanent"}}})
		_ = a.send(&pb.ClientMessage{Msg: &pb.ClientMessage_SessionReport{SessionReport: &pb.SessionReport{
			SessionId: "lan-1", Local: true, ViewerId: "987654321", ViewerName: "Laptop", Started: 1796379330, DurationS: 4321, Access: "permanent"}}})
		// Answered after the reports were handled.
		_ = a.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Api{Api: &pb.ApiRequest{Id: 9}}})
		if _, err := a.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetApi().GetId() == 9 }); err != nil {
			t.Fatal(err)
		}
		return out.String(), a.id, v.id
	}
	log, agent, viewer := run(slog.LevelInfo)
	for _, line := range strings.Split(log, "\n") {
		if strings.Contains(line, agent) && strings.Contains(line, viewer) || strings.Contains(line, "session=") &&
			(strings.Contains(line, agent) || strings.Contains(line, viewer)) {
			t.Errorf("a line ties a session to its devices: %s", line)
		}
	}
	for _, s := range []string{"Marys-PC", "Johns-PC", "Laptop", "987654321", "4321", "permanent", "lan-1"} {
		if strings.Contains(log, s) {
			t.Errorf("%q in the log:\n%s", s, log)
		}
	}
	if !strings.Contains(log, "session ended") {
		t.Errorf("no line for the session:\n%s", log)
	}
	if log, agent, viewer = run(slog.LevelDebug); !strings.Contains(log, "from="+viewer+" to="+agent) || strings.Contains(log, "lan-1") {
		t.Errorf("debug log:\n%s", log)
	}
	o := &observer{}
	run(slog.LevelInfo, o)
	o.mu.Lock()
	defer o.mu.Unlock()
	if last := o.events[len(o.events)-1]; !last.Local || last.ViewerName != "Laptop" {
		t.Errorf("local session not passed to the session log: %+v", last)
	}
}
