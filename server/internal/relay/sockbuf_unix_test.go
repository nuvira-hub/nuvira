//go:build unix

package relay

import (
	"net"
	"syscall"
)

func socketBufferSizesOf(u *net.UDPConn) (snd, rcv int, err error) {
	raw, err := u.SyscallConn()
	if err != nil {
		return 0, 0, err
	}
	var gerr error
	err = raw.Control(func(fd uintptr) {
		if snd, gerr = syscall.GetsockoptInt(int(fd), syscall.SOL_SOCKET, syscall.SO_SNDBUF); gerr != nil {
			return
		}
		rcv, gerr = syscall.GetsockoptInt(int(fd), syscall.SOL_SOCKET, syscall.SO_RCVBUF)
	})
	if err == nil {
		err = gerr
	}
	return snd, rcv, err
}
