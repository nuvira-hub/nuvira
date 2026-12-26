// Package relay forwards UDP datagrams between the two sides of a session,
// like a minimal TURN server: the content is QUIC, already end-to-end
// encrypted, and the relay cannot read it.
//
// Format of the control messages (the first byte 0x00 is never the start of a
// QUIC packet, which always has the 0x40 bit set):
//
//	bind:  00 'N' 'X' 'R' 01 | token (16 bytes) | role (1 byte)
//	       | n (1 byte) | n local addresses of the sender
//	bound: 00 'N' 'X' 'R' 02 | token (16 bytes) | ready (1 byte: 1 if the other side is bound too)
//	       [if ready: address of the other side as the relay sees it
//	        | n (1 byte) | n local addresses of the other side]
//
// Address: family (4 or 6) | IP (4 or 16 bytes) | port (2 bytes, big endian);
// family 0 (a single byte) if the other side is connected through WebSocket.
//
// Announce: a bind with the 0x80 bit set on the role, sent by a device to the
// server's address of the other IP family (IPv6 next to IPv4). It does not bind:
// the relay only notes the address it came from as one more candidate of that
// side, given to the other side after its local addresses, and does not answer.
// This way a device that talks IPv6 to the relay also gives its public IPv4
// address (through its NAT), and the other way round.
//
// The other side's addresses are used to attempt a direct connection: the one
// seen by the relay through NATs (hole punching) and the local ones, which work
// when the two devices are in the same network behind the same router (where
// the public address is often unreachable: hairpin).
package relay

import (
	"bytes"
	"log/slog"
	"net"
	"net/netip"
	"sync"
	"time"
)

var magic = []byte{0x00, 'N', 'X', 'R'}

const (
	typeBind  = 0x01
	typeBound = 0x02
	// On the role of a bind: announce only (see the package's notes).
	roleAnnounce = 0x80
	tokenLen     = 16
	// Local addresses accepted per side (they limit the size of the answers).
	maxLocals = 4

	// Session forgotten after this time without traffic.
	idleTimeout = 2 * time.Minute
	// Maximum time to bind both sides after creation.
	bindTimeout = 60 * time.Second
)

// Time a session still forwards after Forget, so the CONNECTION_CLOSE frames of
// its two sides still pass (a variable for the tests).
var forgetGrace = 5 * time.Second

type session struct {
	token  [tokenLen]byte
	peers  [2]net.Addr // [0] viewer, [1] agent (UDP or WebSocket)
	locals [2][]*net.UDPAddr
	// Address each side announced on the other IP family (nil: none).
	announced [2]*net.UDPAddr
	created   time.Time
	last      time.Time
	// Set by Forget: the session no longer binds nor refreshes `last`, and is
	// removed after forgetGrace.
	ended time.Time
	bytes uint64
}

func (s *session) ready() bool { return s.peers[0] != nil && s.peers[1] != nil }

// Relay keeps the sessions and the address → other side's address table.
type Relay struct {
	// Tests only: fakes the address seen by the relay (see reflexive).
	FakeReflexive bool

	mu       sync.Mutex
	sessions map[[tokenLen]byte]*session
	links    map[string]*link
	log      *slog.Logger
	// Traffic of the current hour, logged by expireLoop (bandwidth of a public server).
	hourBytes    uint64
	hourSessions int
	hourStart    time.Time
	// Totals forwarded since the start (Counters, NUVIRA_RELAY_STATS).
	fwdPackets uint64
	fwdBytes   uint64
}

type link struct {
	to      net.Addr
	session *session
}

func New(log *slog.Logger) *Relay {
	r := &Relay{sessions: map[[tokenLen]byte]*session{}, links: map[string]*link{}, log: log, hourStart: time.Now()}
	go r.expireLoop()
	return r
}

// Allow prepares a session: only whoever knows the token can bind to it.
func (r *Relay) Allow(token [tokenLen]byte) {
	r.mu.Lock()
	defer r.mu.Unlock()
	now := time.Now()
	r.sessions[token] = &session{token: token, created: now, last: now}
}

// Forget ends the session of token (its end reported by the agent): after
// forgetGrace it is removed with its address links, so a new socket that gets
// one of those addresses (a random ephemeral port reused within the idle
// timeout, or a CGNAT mapping) reaches the server again instead of the old peer
// (SRV-13, K39). Until then it still forwards, without refreshing its idle
// time, and no longer accepts binds. Unknown tokens are ignored.
func (r *Relay) Forget(token [tokenLen]byte) {
	r.mu.Lock()
	defer r.mu.Unlock()
	s := r.sessions[token]
	if s == nil || !s.ended.IsZero() {
		return
	}
	s.ended = time.Now()
	time.AfterFunc(forgetGrace, func() {
		r.mu.Lock()
		defer r.mu.Unlock()
		if r.sessions[token] == s {
			r.removeLocked(token, s, time.Now())
		}
	})
}

// Cut removes at once the sessions of tokens, and those with a side at an
// address that address is true for (an administrator's block): nothing more is
// forwarded. It returns how many there were.
func (r *Relay) Cut(tokens [][tokenLen]byte, address func(netip.Addr) bool) int {
	r.mu.Lock()
	defer r.mu.Unlock()
	now := time.Now()
	n := 0
	cut := func(token [tokenLen]byte, s *session) {
		r.removeLocked(token, s, now)
		n++
	}
	for _, token := range tokens {
		if s := r.sessions[token]; s != nil {
			cut(token, s)
		}
	}
	for token, s := range r.sessions {
		for _, p := range s.peers {
			if p == nil {
				continue
			}
			if ip, ok := HostOf(p); ok && address(ip) {
				cut(token, s)
				break
			}
		}
	}
	return n
}

// removeLocked drops a session and the address links that still point to it.
func (r *Relay) removeLocked(token [tokenLen]byte, s *session, now time.Time) {
	for _, p := range s.peers {
		if p == nil {
			continue
		}
		if l := r.links[p.String()]; l != nil && l.session == s {
			delete(r.links, p.String())
		}
	}
	delete(r.sessions, token)
	if s.ready() {
		r.hourSessions++
	}
	end := now
	if !s.ended.IsZero() {
		end = s.ended
	}
	r.log.Info("relay session closed", "bytes", s.bytes, "duration", end.Sub(s.created).Round(time.Second))
}

// IsControl tells whether the datagram is a relay control message.
func IsControl(p []byte) bool { return len(p) >= 5 && bytes.Equal(p[:4], magic) }

// HandleControl handles a bind and returns the answer to send (or nil).
func (r *Relay) HandleControl(p []byte, from net.Addr) []byte {
	if len(p) < 5+tokenLen+1 || p[4] != typeBind {
		return nil
	}
	var token [tokenLen]byte
	copy(token[:], p[5:5+tokenLen])
	role := int(p[5+tokenLen])
	announce := role&roleAnnounce != 0
	role &^= roleAnnounce
	if role != 1 && role != 2 {
		return nil
	}
	if announce {
		udp, ok := from.(*net.UDPAddr)
		if !ok {
			return nil
		}
		r.mu.Lock()
		defer r.mu.Unlock()
		if s := r.sessions[token]; s != nil {
			s.announced[role-1] = udp
		}
		return nil
	}
	locals, ok := parseAddrs(p[5+tokenLen+1:])
	if !ok {
		return nil
	}

	r.mu.Lock()
	defer r.mu.Unlock()
	s := r.sessions[token]
	if s == nil || !s.ended.IsZero() {
		return nil
	}
	i := role - 1
	if old := s.peers[i]; old == nil || old.String() != from.String() {
		// First bind or address change (NAT): the table is updated.
		if old != nil {
			delete(r.links, old.String())
		}
		s.peers[i] = from
		if s.ready() {
			r.links[s.peers[0].String()] = &link{to: s.peers[1], session: s}
			r.links[s.peers[1].String()] = &link{to: s.peers[0], session: s}
			r.log.Info("relay active")
			r.log.Debug("relay active between", "viewer", s.peers[0], "agent", s.peers[1])
		}
	}
	s.locals[i] = locals
	s.last = time.Now()

	reply := make([]byte, 0, 5+tokenLen+1)
	reply = append(reply, magic...)
	reply = append(reply, typeBound)
	reply = append(reply, token[:]...)
	if !s.ready() {
		return append(reply, 0)
	}
	reply = append(reply, 1)
	reply = appendAddr(reply, r.reflexive(s.peers[1-i]))
	others := s.locals[1-i]
	if a := s.announced[1-i]; a != nil && a.String() != s.peers[1-i].String() {
		others = append(append([]*net.UDPAddr(nil), others...), r.reflexive(a).(*net.UDPAddr))
	}
	reply = append(reply, byte(len(others)))
	for _, a := range others {
		reply = appendAddr(reply, a)
	}
	return reply
}

// reflexive is the other side's address as the relay sees it. With
// FakeReflexive (tests only) it is replaced by an unreachable one: this way the
// hairpin case, where only the local address works, is simulated in a LAN.
func (r *Relay) reflexive(a net.Addr) net.Addr {
	if _, udp := a.(*net.UDPAddr); r.FakeReflexive && udp {
		return &net.UDPAddr{IP: net.IPv4(203, 0, 113, 1), Port: a.(*net.UDPAddr).Port} // TEST-NET-3, never routed
	}
	return a
}

// parseAddrs reads "n | n addresses"; a missing list counts as empty.
func parseAddrs(b []byte) ([]*net.UDPAddr, bool) {
	if len(b) == 0 {
		return nil, true
	}
	n := int(b[0])
	if n > maxLocals {
		return nil, false
	}
	b = b[1:]
	addrs := make([]*net.UDPAddr, 0, n)
	for range n {
		var ipLen int
		switch {
		case len(b) > 0 && b[0] == 4:
			ipLen = 4
		case len(b) > 0 && b[0] == 6:
			ipLen = 16
		default:
			return nil, false
		}
		if len(b) < 1+ipLen+2 {
			return nil, false
		}
		ip := net.IP(append([]byte(nil), b[1:1+ipLen]...))
		port := int(b[1+ipLen])<<8 | int(b[2+ipLen])
		addrs = append(addrs, &net.UDPAddr{IP: ip, Port: port})
		b = b[3+ipLen:]
	}
	return addrs, len(b) == 0
}

func appendAddr(b []byte, addr net.Addr) []byte {
	a, ok := addr.(*net.UDPAddr)
	if !ok {
		// Side connected through WebSocket: it has no reachable UDP address.
		return append(b, 0)
	}
	if ip4 := a.IP.To4(); ip4 != nil {
		b = append(b, 4)
		b = append(b, ip4...)
	} else {
		b = append(b, 6)
		b = append(b, a.IP.To16()...)
	}
	return append(b, byte(a.Port>>8), byte(a.Port))
}

// Destination returns where to forward a datagram received from `from`,
// or nil if `from` belongs to no active session.
func (r *Relay) Destination(from net.Addr, n int) net.Addr {
	r.mu.Lock()
	defer r.mu.Unlock()
	l := r.links[from.String()]
	if l == nil {
		return nil
	}
	if l.session.ended.IsZero() {
		l.session.last = time.Now()
	}
	l.session.bytes += uint64(n)
	r.hourBytes += uint64(n)
	r.fwdPackets++
	r.fwdBytes += uint64(n)
	return l.to
}

func (r *Relay) expireLoop() {
	for range time.Tick(15 * time.Second) {
		r.mu.Lock()
		now := time.Now()
		for token, s := range r.sessions {
			idle := now.Sub(s.last) > idleTimeout
			unbound := !s.ready() && now.Sub(s.created) > bindTimeout
			if !idle && !unbound {
				continue
			}
			r.removeLocked(token, s, now)
		}
		if now.Sub(r.hourStart) >= time.Hour {
			r.log.Info("relay traffic in the last hour", "bytes", r.hourBytes,
				"mbit_avg", float64(r.hourBytes)*8/now.Sub(r.hourStart).Seconds()/1e6,
				"sessions_closed", r.hourSessions, "sessions_open", len(r.sessions))
			r.hourBytes, r.hourSessions, r.hourStart = 0, 0, now
		}
		r.mu.Unlock()
	}
}
