package relay

import (
	"bytes"
	"errors"
	"runtime"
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

// cappingBuffers accepts every size and caps it silently, as macOS 26 does
// for a send buffer above kern.ipc.maxsockbuf: SetSocketBuffers must report
// what the system gave, not what it accepted.
type cappingBuffers struct{ limit, read, write int }

func (c *cappingBuffers) SetReadBuffer(n int) error  { c.read = min(n, c.limit); return nil }
func (c *cappingBuffers) SetWriteBuffer(n int) error { c.write = min(n, c.limit); return nil }
func (c *cappingBuffers) kernelBufferSizes() (int, int, error) {
	return c.write, c.read, nil
}

func TestSetSocketBuffersReportsTheCappedSize(t *testing.T) {
	for _, tc := range []struct {
		limit     int
		wantShort bool
	}{
		{2 << 20, false}, // kern.ipc.maxsockbuf=2097152: 2 MiB, every datagram fits
		{48 << 10, true}, // 48 KiB: datagrams above it would be dropped
		{1 << 30, false}, // no cap
	} {
		b := SetSocketBuffers(&cappingBuffers{limit: tc.limit})
		want := min(tc.limit, 7<<20)
		if b.Read != want || b.Write != want || b.ReadErr != nil || b.WriteErr != nil {
			t.Fatalf("limit %d: got %v (%v / %v), want read and write %d", tc.limit, b, b.ReadErr, b.WriteErr, want)
		}
		if b.Short() != tc.wantShort {
			t.Fatalf("limit %d: Short() = %v", tc.limit, b.Short())
		}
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
	// SetSocketBuffers reports the same sizes (Linux: half of them).
	b := SetSocketBuffers(u)
	if runtime.GOOS == "linux" {
		snd, rcv = snd/2, rcv/2
	}
	if b.Write != snd || b.Read != rcv {
		t.Fatalf("SetSocketBuffers says %v, the kernel %d / %d", b, snd, rcv)
	}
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
