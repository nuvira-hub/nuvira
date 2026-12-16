//go:build windows

package relay

import (
	"net"
	"syscall"
	"unsafe"
)

// socketBufferSizesOf reads SO_SNDBUF and SO_RCVBUF of u as the kernel reports them.
func socketBufferSizesOf(u *net.UDPConn) (snd, rcv int, err error) {
	raw, err := u.SyscallConn()
	if err != nil {
		return 0, 0, err
	}
	get := func(h syscall.Handle, opt int32) (int, error) {
		var v int32
		n := int32(unsafe.Sizeof(v))
		err := syscall.Getsockopt(h, syscall.SOL_SOCKET, opt, (*byte)(unsafe.Pointer(&v)), &n)
		return int(v), err
	}
	var gerr error
	err = raw.Control(func(fd uintptr) {
		if snd, gerr = get(syscall.Handle(fd), syscall.SO_SNDBUF); gerr != nil {
			return
		}
		rcv, gerr = get(syscall.Handle(fd), syscall.SO_RCVBUF)
	})
	if err == nil {
		err = gerr
	}
	return snd, rcv, err
}
