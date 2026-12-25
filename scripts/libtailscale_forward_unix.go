//go:build !windows

package main

// Added to the pinned libtailscale for Hivemind: forward an overlay port to a local address, so a
// userspace session can host a service without an OS network interface. Matches the Windows patch.

//#include "errno.h"
import "C"

import (
	"io"
	"net"
)

//export TsnetListenForward
func TsnetListenForward(sd C.int, network, tailnetAddr, localAddr *C.char) C.int {
	s := getServer(sd)
	if s == nil {
		return C.EBADF
	}
	// The server closes its listeners when it closes, which ends the accept loop.
	ln, err := s.s.Listen(C.GoString(network), C.GoString(tailnetAddr))
	if err != nil {
		return s.recErr(err)
	}
	s.started = true
	local := C.GoString(localAddr)
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go forwardConn(conn, local)
		}
	}()
	return 0
}

func forwardConn(conn net.Conn, local string) {
	defer conn.Close()
	backend, err := net.Dial("tcp", local)
	if err != nil {
		return
	}
	defer backend.Close()
	done := make(chan struct{}, 2)
	go func() { _, _ = io.Copy(backend, conn); done <- struct{}{} }()
	go func() { _, _ = io.Copy(conn, backend); done <- struct{}{} }()
	<-done
}
