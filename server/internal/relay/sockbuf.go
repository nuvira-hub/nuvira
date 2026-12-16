package relay

import (
	"fmt"
	"net"
	"runtime"
)

// Socket buffer sizes tried for the server's UDP socket, largest first.
//
// 7 MiB is what quic-go asks for (it cannot set it itself: Conn hides the
// *net.UDPConn). The send buffer also matters on macOS, where a UDP datagram
// larger than the socket's send buffer is refused ("message too long"): its
// default there is net.inet.udp.maxdgram, 9216 bytes, so a relay running on a
// Mac at the default would drop every forwarded datagram above that (finding
// M1 of the final review). A system that refuses 7 MiB (macOS with a lower
// kern.ipc.maxsockbuf, some BSDs) gets the largest smaller size it accepts;
// 64 KiB is enough for any UDP datagram (65,507 bytes of payload).
var socketBufferSizes = []int{7 << 20, 4 << 20, 1 << 20, 256 << 10, 64 << 10}

// MinSendBuffer is the smallest send buffer that forwards every UDP datagram whole.
const MinSendBuffer = 64 << 10

// BufferSetter is the part of *net.UDPConn that SetSocketBuffers uses.
type BufferSetter interface {
	SetReadBuffer(int) error
	SetWriteBuffer(int) error
}

// SocketBuffers is the outcome of SetSocketBuffers: the sizes the system
// accepted (0 when none was) and the last refusal of each direction.
type SocketBuffers struct {
	Read, Write       int
	ReadErr, WriteErr error
}

// Short reports whether the send buffer is below MinSendBuffer.
func (b SocketBuffers) Short() bool { return b.Write < MinSendBuffer }

func (b SocketBuffers) String() string {
	return fmt.Sprintf("read %d, write %d", b.Read, b.Write)
}

// SetSocketBuffers raises the receive and send buffers of the server's UDP
// socket, falling back to smaller sizes when the system refuses one. It never
// fails: the caller logs what it returns. Linux caps the sizes silently at
// net.core.rmem_max / wmem_max instead of refusing (its datagrams are not
// limited by the send buffer), Windows accepts them. macOS refuses a receive
// buffer above kern.ipc.maxsockbuf but caps a send buffer there silently
// (macOS 26.7, 2026-12-16): so the sizes reported are the ones the system
// really gave the socket, read back where it can be, not the ones it accepted.
func SetSocketBuffers(c BufferSetter) SocketBuffers {
	var b SocketBuffers
	b.Read, b.ReadErr = firstAccepted(c.SetReadBuffer)
	b.Write, b.WriteErr = firstAccepted(c.SetWriteBuffer)
	if snd, rcv, ok := effectiveSizes(c); ok {
		b.Read, b.Write = rcv, snd
	}
	return b
}

// kernelSizer reports the buffer sizes the system really gave a socket (the
// tests' stand-in for a capping system).
type kernelSizer interface {
	kernelBufferSizes() (snd, rcv int, err error)
}

// effectiveSizes reads back the send and receive buffers of c, when it is a
// real socket whose options can be read.
func effectiveSizes(c BufferSetter) (snd, rcv int, ok bool) {
	var err error
	switch s := c.(type) {
	case kernelSizer:
		snd, rcv, err = s.kernelBufferSizes()
	case *net.UDPConn:
		snd, rcv, err = socketBufferSizesOf(s)
		// Linux reports twice the size it gives (its own bookkeeping).
		if runtime.GOOS == "linux" {
			snd, rcv = snd/2, rcv/2
		}
	default:
		return 0, 0, false
	}
	return snd, rcv, err == nil
}

func firstAccepted(set func(int) error) (int, error) {
	var last error
	for _, n := range socketBufferSizes {
		if err := set(n); err != nil {
			last = err
			continue
		}
		return n, last
	}
	return 0, last
}
