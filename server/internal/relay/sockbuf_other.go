//go:build !unix && !windows

package relay

import (
	"errors"
	"net"
)

// socketBufferSizesOf reads SO_SNDBUF and SO_RCVBUF of u as the kernel reports them.
func socketBufferSizesOf(*net.UDPConn) (int, int, error) {
	return 0, 0, errors.New("not supported on this system")
}
