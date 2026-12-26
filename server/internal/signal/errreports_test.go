package signal

import (
	"crypto/ed25519"
	"crypto/rand"
	"slices"
	"testing"
	"time"

	"github.com/nuvira-hub/nuvira/server/internal/errreports"
	"github.com/nuvira-hub/nuvira/server/internal/limits"
	"github.com/nuvira-hub/nuvira/server/internal/pb"
)

// registered runs the registration and returns the server's Registered.
func (c *testClient) registered(tb testing.TB) *pb.Registered {
	tb.Helper()
	_, key, _ := ed25519.GenerateKey(rand.Reader)
	c.key = key
	if err := c.send(registerMsg(key.Public().(ed25519.PublicKey), "pc", false)); err != nil {
		tb.Fatal(err)
	}
	msg, err := c.read(5 * time.Second)
	if err != nil || msg.GetChallenge() == nil {
		tb.Fatal(msg, err)
	}
	sig := ed25519.Sign(key, append([]byte(registerContext), msg.GetChallenge().Nonce...))
	if err := c.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Proof{Proof: &pb.Proof{Signature: sig}}}); err != nil {
		tb.Fatal(err)
	}
	msg, err = c.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetRegistered() != nil })
	if err != nil {
		tb.Fatal(err)
	}
	c.id = msg.GetRegistered().DeviceId
	return msg.GetRegistered()
}

func withReports(days int) func(*Server) {
	return func(s *Server) {
		r, err := errreports.Open(s.store.DB(), days)
		if err != nil {
			panic(err)
		}
		s.SetErrorReports(r)
	}
}

func errorReportMsg(id string) *pb.ClientMessage {
	return &pb.ClientMessage{Msg: &pb.ClientMessage_ErrorReport{ErrorReport: &pb.ErrorReport{
		Id: id, Component: "agent", Version: "0.99.9", Os: "Windows 10.0.26300 x86_64", Time: 1796379330,
		Message: "test panic", Location: "client/crashlog/src/lib.rs:80:9", Text: "NuviraHub crash report",
	}}}
}

// A report is kept under the device that sent it and answered, also when it
// comes again; the feature is announced only while reports are kept.
func TestErrorReportsKeptAndAnswered(t *testing.T) {
	ts := startServerWith(t, withReports(90))
	dev := ts.dial(t)
	if reg := dev.registered(t); !slices.Contains(reg.Features, errreports.Feature) {
		t.Fatalf("features %v", reg.Features)
	}
	for range 2 {
		if err := dev.send(errorReportMsg("r1")); err != nil {
			t.Fatal(err)
		}
		msg, err := dev.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetErrorReportStored() != nil })
		if err != nil || msg.GetErrorReportStored().Id != "r1" {
			t.Fatal(msg, err)
		}
	}
	list, err := ts.srv.reports.List(dev.id, 0)
	if err != nil || len(list) != 1 || list[0].Component != "agent" || list[0].DeviceID != dev.id {
		t.Fatalf("%+v %v", list, err)
	}
	// Not a report: no answer, nothing kept.
	if err := dev.send(errorReportMsg("")); err != nil {
		t.Fatal(err)
	}
	if _, err := dev.readUntil(500*time.Millisecond, func(m *pb.ServerMessage) bool { return m.GetErrorReportStored() != nil }); err == nil {
		t.Fatal("an invalid report was answered")
	}
	if list, _ := ts.srv.reports.List("", 0); len(list) != 1 {
		t.Fatal(list)
	}
}

func TestErrorReportsOff(t *testing.T) {
	for name, setup := range map[string]func(*Server){"no store": nil, "0 days": withReports(0)} {
		t.Run(name, func(t *testing.T) {
			ts := startServerWith(t, setup)
			dev := ts.dial(t)
			if reg := dev.registered(t); slices.Contains(reg.Features, errreports.Feature) {
				t.Fatalf("features %v", reg.Features)
			}
			if err := dev.send(errorReportMsg("r1")); err != nil {
				t.Fatal(err)
			}
			if _, err := dev.readUntil(500*time.Millisecond, func(m *pb.ServerMessage) bool { return m.GetErrorReportStored() != nil }); err == nil {
				t.Fatal("answered with reports off")
			}
			if ts.srv.reports != nil {
				if list, _ := ts.srv.reports.List("", 0); len(list) != 0 {
					t.Fatal(list)
				}
			}
		})
	}
}

// Reports have a budget per address, whatever the devices that send them; those
// over it are answered (sending them again would not help) and not kept.
func TestErrorReportsBudgetPerAddress(t *testing.T) {
	ts := startServerWith(t, func(s *Server) {
		withReports(90)(s)
		s.SetLimitMode(limits.All)
		s.reportLimit = newLimiterMode(rate{perMinute: 0.001, burst: 3}, limits.All)
	})
	for i := range 5 {
		dev := ts.dial(t)
		dev.registered(t)
		if err := dev.send(errorReportMsg("r1")); err != nil {
			t.Fatal(err)
		}
		if _, err := dev.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetErrorReportStored().GetId() == "r1" }); err != nil {
			t.Fatalf("report %d not answered: %v", i+1, err)
		}
	}
	if list, err := ts.srv.reports.List("", 0); err != nil || len(list) != 3 {
		t.Fatalf("%d reports kept, want 3 (%v)", len(list), err)
	}
}
