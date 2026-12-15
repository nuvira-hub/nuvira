package relay

import (
	"bytes"
	"errors"
	"testing"
	"time"
)

// fakeBuffers refuses sizes above a limit, as macOS does above
// kern.ipc.maxsockbuf, and records what was accepted.
type fakeBuffers struct {
	readLimit, writeLimit int
	read, write           int
}

var errNoBufs = errors.New("no buffer space available")

func (f *fakeBuffers) SetReadBuffer(n int) error {
	if n > f.readLimit {
		return errNoBufs
	}
	f.read = n
	return nil
}

func (f *fakeBuffers) SetWriteBuffer(n int) error {
	if n > f.writeLimit {
		return errNoBufs
	}
	f.write = n
	return nil
}

func TestSetSocketBuffersFallsBack(t *testing.T) {
	for _, tc := range []struct {
		name                  string
		readLimit, writeLimit int
		wantRead, wantWrite   int
		wantShort, wantErrors bool
	}{
		{"everything accepted", 1 << 30, 1 << 30, 7 << 20, 7 << 20, false, false},
		{"7 MiB refused", 5 << 20, 2 << 20, 4 << 20, 1 << 20, false, true},
		{"only 64 KiB", 100 << 10, 64 << 10, 64 << 10, 64 << 10, false, true},
		{"nothing accepted", 9216, 9216, 0, 0, true, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			f := &fakeBuffers{readLimit: tc.readLimit, writeLimit: tc.writeLimit}
			b := SetSocketBuffers(f)
			if b.Read != tc.wantRead || b.Write != tc.wantWrite || f.read != tc.wantRead || f.write != tc.wantWrite {
				t.Fatalf("got %v (socket read %d write %d), want read %d write %d", b, f.read, f.write, tc.wantRead, tc.wantWrite)
			}
			if b.Short() != tc.wantShort {
				t.Fatalf("Short() = %v", b.Short())
			}
			if gotErr := b.ReadErr != nil || b.WriteErr != nil; gotErr != tc.wantErrors {
				t.Fatalf("errors %v / %v", b.ReadErr, b.WriteErr)
			}
		})
	}
}

// On a real socket the send buffer the kernel reports is at least 64 KiB
// (Linux doubles and caps the value, Windows keeps it, macOS keeps it or
// refuses it).
func TestSetSocketBuffersRealSocket(t *testing.T) {
	u := listenLoopback(t) // calls SetSocketBuffers
	snd, rcv, err := socketBufferSizesOf(u)
	if err != nil {
		t.Skip("cannot read the socket options here:", err)
	}
	t.Logf("kernel reports SO_SNDBUF %d, SO_RCVBUF %d", snd, rcv)
	if snd < MinSendBuffer {
		t.Fatalf("SO_SNDBUF %d < %d", snd, MinSendBuffer)
	}
	if rcv < MinSendBuffer {
		t.Fatalf("SO_RCVBUF %d < %d", rcv, MinSendBuffer)
	}
}

// A socket set up by SetSocketBuffers sends a 16 KiB datagram (above macOS's
// 9216-byte default) and the largest one whole.
func TestSetSocketBuffersSendsLargeDatagram(t *testing.T) {
	from, to := listenLoopback(t), listenLoopback(t)
	for _, size := range []int{16 << 10, maxIPv4Payload} {
		data := bytes.Repeat([]byte{0x5a}, size)
		if _, err := from.WriteTo(data, to.LocalAddr()); err != nil {
			t.Fatalf("%d bytes: %v", size, err)
		}
		if got := readOne(to, 3*time.Second); !bytes.Equal(got, data) {
			t.Fatalf("%d-byte datagram received as %d bytes", size, len(got))
		}
	}
}
