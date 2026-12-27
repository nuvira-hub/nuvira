package signal

import (
	"crypto/ed25519"
	"crypto/rand"
	"strings"
	"testing"
	"time"

	"github.com/nuvira-hub/nuvira/server/internal/pb"
)

// challenge sends Register for pub and returns the nonce.
func (c *testClient) challenge(t *testing.T, pub ed25519.PublicKey) []byte {
	t.Helper()
	if err := c.send(registerMsg(pub, "pc", false)); err != nil {
		t.Fatal(err)
	}
	msg, err := c.read(5 * time.Second)
	if err != nil || msg.GetChallenge() == nil {
		t.Fatalf("no challenge: %v %v", msg, err)
	}
	if !msg.GetChallenge().Bound {
		t.Fatal("the server does not ask for a bound proof")
	}
	return msg.GetChallenge().Nonce
}

// prove sends the proof and returns the device ID, or why it was refused.
func (c *testClient) prove(t *testing.T, p *pb.Proof) (id, refused string) {
	t.Helper()
	if err := c.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Proof{Proof: p}}); err != nil {
		t.Fatal(err)
	}
	msg, err := c.read(5 * time.Second)
	if err != nil {
		t.Fatal(err)
	}
	return msg.GetRegistered().GetDeviceId(), msg.GetError().GetMessage()
}

func boundProof(t *testing.T, c *testClient, key ed25519.PrivateKey, nonce []byte) *pb.Proof {
	t.Helper()
	signed, err := boundMessage(c.conn, nonce)
	if err != nil {
		t.Fatal(err)
	}
	return &pb.Proof{BoundSignature: ed25519.Sign(key, signed)}
}

func oldProof(key ed25519.PrivateKey, nonce []byte) *pb.Proof {
	return &pb.Proof{Signature: ed25519.Sign(key, append([]byte(registerContext), nonce...))}
}

// A server the device also registers with passes this server's nonce on to it:
// what the device signs there is worth nothing here.
func TestProofMadeOnAnotherConnection(t *testing.T) {
	ts, other := startServer(t), startServer(t)
	_, key, _ := ed25519.GenerateKey(rand.Reader)
	pub := key.Public().(ed25519.PublicKey)

	victim := ts.dial(t)
	id, refused := victim.prove(t, boundProof(t, victim, key, victim.challenge(t, pub)))
	if id == "" {
		t.Fatal(refused)
	}
	ts.waitOnline(t, id, true)

	attacker, atOther := ts.dial(t), other.dial(t)
	nonce := attacker.challenge(t, pub)
	if got, why := attacker.prove(t, boundProof(t, atOther, key, nonce)); got != "" || why != "invalid proof of the key" {
		t.Fatalf("registered as %q, %q", got, why)
	}
	// Nor does the signature bound elsewhere pass as the older one.
	attacker = ts.dial(t)
	p := boundProof(t, atOther, key, attacker.challenge(t, pub))
	if got, _ := attacker.prove(t, &pb.Proof{Signature: p.BoundSignature}); got != "" {
		t.Fatal("registered as", got)
	}
}

// The older proof: taken from a device that never gave a bound one, and for
// unboundGrace from one that did; then only the bound one.
func TestOlderProofAfterBoundOne(t *testing.T) {
	ts := startServer(t)
	_, key, _ := ed25519.GenerateKey(rand.Reader)
	pub := key.Public().(ed25519.PublicKey)
	register := func(proof func(c *testClient, nonce []byte) *pb.Proof) (string, string) {
		c := ts.dial(t)
		return c.prove(t, proof(c, c.challenge(t, pub)))
	}
	old := func(_ *testClient, nonce []byte) *pb.Proof { return oldProof(key, nonce) }
	bound := func(c *testClient, nonce []byte) *pb.Proof { return boundProof(t, c, key, nonce) }

	id, why := register(old)
	if id == "" {
		t.Fatal("older device refused:", why)
	}
	if since, err := ts.store.BoundSince(pub); err != nil || !since.IsZero() {
		t.Fatal(since, err)
	}
	for _, proof := range []func(*testClient, []byte) *pb.Proof{bound, old, bound} {
		if again, why := register(proof); again != id {
			t.Fatal(again, why)
		}
	}
	since, err := ts.store.BoundSince(pub)
	if err != nil || time.Since(since) > time.Minute {
		t.Fatal(since, err)
	}
	if _, err := ts.store.DB().Exec(`UPDATE devices SET bound_since = ?`, time.Now().Add(-unboundGrace-time.Minute).Unix()); err != nil {
		t.Fatal(err)
	}
	if got, why := register(old); got != "" || !strings.Contains(why, "server.old_version") {
		t.Fatalf("registered as %q, %q", got, why)
	}
	if again, why := register(bound); again != id {
		t.Fatal(again, why)
	}
}
