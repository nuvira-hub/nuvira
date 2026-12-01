package signal

import (
	"bytes"
	"crypto/ed25519"
	"crypto/rand"
	"log/slog"
	"net/http"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/nuvira-hub/nuvira/server/internal/ext"
	"github.com/nuvira-hub/nuvira/server/internal/pb"
)

// credentialModule records the credential results the server hands to modules.
type credentialModule struct {
	mu   sync.Mutex
	from []string
	got  chan struct{}
}

func (m *credentialModule) Features() []string          { return nil }
func (m *credentialModule) Policy() (*pb.Policy, error) { return nil, nil }
func (m *credentialModule) Routes(*http.ServeMux)       {}
func (m *credentialModule) Api(ext.Conn, *pb.ApiRequest, *pb.ApiResponse) (bool, error) {
	return false, nil
}
func (m *credentialModule) CredentialResult(deviceID string, res *pb.CredentialResult) {
	m.mu.Lock()
	m.from = append(m.from, deviceID+"/"+res.RequestId)
	m.mu.Unlock()
	m.got <- struct{}{}
}

// syncBuffer is a log destination safe for the server's goroutines.
type syncBuffer struct {
	mu sync.Mutex
	b  bytes.Buffer
}

func (b *syncBuffer) Write(p []byte) (int, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.b.Write(p)
}

func (b *syncBuffer) String() string {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.b.String()
}

// S6: a credential goes only to the device's own connection (never to an
// apiOnly one with the same key), its result is taken only from there, and
// nothing of it reaches the log.
func TestCredentialOnlyOnTheDevicesOwnConnection(t *testing.T) {
	m := &credentialModule{got: make(chan struct{}, 4)}
	logs := &syncBuffer{}
	ts := startServerWith(t, func(s *Server) {
		s.log = slog.New(slog.NewTextHandler(logs, &slog.HandlerOptions{Level: slog.LevelDebug}))
	}, m)
	_, key, _ := ed25519.GenerateKey(rand.Reader)

	// Only an apiOnly connection of the key: not sent.
	api := ts.dial(t)
	if err := api.register(key, "viewer", true); err != nil {
		t.Fatal(err)
	}
	const secret = "Sup3r-Secret-Passw0rd"
	cred := &pb.Credential{SessionId: "s1", RequestId: "r1", Name: "Domain admin", User: "CORP\\admin",
		Password: secret, Expires: time.Now().Add(time.Minute).Unix(), Account: "Alex"}
	if ts.srv.SendCredential(api.id, cred) {
		t.Fatal("sent on an apiOnly connection")
	}
	dev := ts.dial(t)
	if err := dev.register(key, "pc", false); err != nil {
		t.Fatal(err)
	}
	ts.waitOnline(t, dev.id, true)
	if !ts.srv.SendCredential(dev.id, cred) {
		t.Fatal("not sent to the device")
	}
	got, err := dev.readUntil(5*time.Second, func(m *pb.ServerMessage) bool { return m.GetCredential() != nil })
	if err != nil || got.GetCredential().Password != secret {
		t.Fatalf("device: %v %v", got, err)
	}
	if ts.srv.SendCredential("000000000", cred) {
		t.Fatal("sent to an unknown device")
	}

	// A result on the apiOnly connection is ignored; the device's own is taken.
	res := func(id string) *pb.ClientMessage {
		return &pb.ClientMessage{Msg: &pb.ClientMessage_CredentialResult{CredentialResult: &pb.CredentialResult{RequestId: id, Ok: true}}}
	}
	if err := api.send(res("from-api")); err != nil {
		t.Fatal(err)
	}
	if err := dev.send(res("from-dev")); err != nil {
		t.Fatal(err)
	}
	select {
	case <-m.got:
	case <-time.After(5 * time.Second):
		t.Fatal("the device's result never arrived")
	}
	time.Sleep(300 * time.Millisecond)
	m.mu.Lock()
	from := append([]string(nil), m.from...)
	m.mu.Unlock()
	if len(from) != 1 || from[0] != dev.id+"/from-dev" {
		t.Fatalf("results %v, want only %s/from-dev", from, dev.id)
	}
	if out := logs.String(); strings.Contains(out, secret) || strings.Contains(out, "CORP") {
		t.Fatalf("the credential reached the log:\n%s", out)
	}
}
