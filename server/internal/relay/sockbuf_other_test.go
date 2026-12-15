//go:build !unix && !windows

package relay

import (
	"errors"
	"net"
)

func socketBufferSizesOf(*net.UDPConn) (int, int, error) {
	return 0, 0, errors.New("not supported on this system")
}
