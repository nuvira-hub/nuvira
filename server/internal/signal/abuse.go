package signal

import (
	"context"
	"maps"
	"net/netip"
	"slices"
	"strings"
	"sync"
	"time"

	"github.com/nuvira-hub/nuvira/server/internal/limits"
	"github.com/nuvira-hub/nuvira/server/internal/store"
)

// Protection of a server open to anybody (like NuviraHub's public one): blocked
// device IDs and addresses, limits per address on registrations and connection
// requests. The blocks are in the database (`nuvira-server block`, also run
// from another process) and read again every reloadEvery.

const reloadEvery = 30 * time.Second

// Limits per IP address (per /64 for IPv6, which a single home usually holds).
// Addresses of this machine and of local networks have none, unless the server
// runs with NUVIRA_RATE_LIMITS=all (limits.Mode).
var (
	// Registrations: an app opens a few connections (agent, viewer, address book),
	// reconnects after network changes; an office behind one address reconnects
	// all its PCs together after a restart of the server.
	registerLimit = rate{perMinute: 30, burst: 100}
	// Connection requests: guessing IDs, or bothering a PC with requests.
	connectLimit = rate{perMinute: 10, burst: 15}
	// Registrations of a key never seen (each creates a device row, kept): the
	// burst lets an office install all its PCs at once. Per IPv6 /48, since a
	// site holding many /64s must not multiply it.
	newDeviceLimit = rate{perMinute: 10, burst: 100, v6bits: 48}
	// Device IDs asked by GetPresence (no sign-in needed): the apps' address
	// books ask for their entries every few seconds, at most 256 per request;
	// enumerating the 900 million IDs must take years, not hours.
	presenceLimit = rate{perMinute: 2048, burst: 4096}
	// Changes of alias asked by a connected device (a person renaming a
	// computer, or a whole office at once): each writes to the database, and
	// its answer tells whether the name is taken.
	aliasLimit = rate{perMinute: 10, burst: 100}
	// Error reports: 200 a day. A device has its own limit
	// (errreports.MaxPerDay); this one holds whoever makes many devices.
	reportLimit = rate{perMinute: 200.0 / (24 * 60), burst: 200, v6bits: 48}
)

// messageRate is how fast the messages of one connection are read, all kinds
// together. Beyond it they are not refused but read later, so nothing an honest
// app sends is lost: an agent sends a few a minute (its list of programs 10 a
// second, for some seconds), an app that imports an address book one per entry.
var messageRate = rate{perMinute: 3000, burst: 1000}

// pacer spaces the messages of one connection by messageRate.
type pacer struct {
	rate   rate
	tokens float64
	last   time.Time
}

// next is how long to wait before reading the next message.
func (p *pacer) next(now time.Time) time.Duration {
	p.tokens = min(p.rate.burst, p.tokens+now.Sub(p.last).Minutes()*p.rate.perMinute) - 1
	p.last = now
	if p.tokens >= 0 {
		return 0
	}
	return time.Duration(-p.tokens / p.rate.perMinute * float64(time.Minute))
}

// pace waits until the client's next message may be read, or its connection ends.
func (c *client) pace() {
	if c.pacer == nil {
		return
	}
	wait := c.pacer.next(time.Now())
	if wait <= 0 {
		return
	}
	t := time.NewTimer(wait)
	defer t.Stop()
	select {
	case <-c.conn.Context().Done():
	case <-t.C:
	}
}

// Connections open at once from one address, registered or not. Each app
// keeps a few (agent, address book, viewer while in a session): an office of
// about 80 PCs behind one address stays below it.
const maxConnsPerAddress = 256

// rate is a token bucket: tokens per minute, burst, and the IPv6 prefix of
// its key (64 when 0).
type rate struct {
	perMinute, burst float64
	v6bits           int
}

// limiter is a token bucket per address.
type limiter struct {
	rate    rate
	mode    limits.Mode
	mu      sync.Mutex
	buckets map[netip.Prefix]*bucket
}

type bucket struct {
	tokens float64
	last   time.Time
}

// newLimiter limits the public addresses (limits.Public).
func newLimiter(r rate) *limiter { return newLimiterMode(r, limits.Public) }

// newLimiterMode limits the addresses the mode applies to; nil for limits.Off.
func newLimiterMode(r rate, mode limits.Mode) *limiter {
	if mode == limits.Off {
		return nil
	}
	return &limiter{rate: r, mode: mode, buckets: map[netip.Prefix]*bucket{}}
}

// allow takes a request of ip; a nil limiter (limits off) allows everything.
func (l *limiter) allow(ip netip.Addr, now time.Time) bool { return l.allowN(ip, now, 1) }

// allowN takes n tokens for ip at once, or none.
func (l *limiter) allowN(ip netip.Addr, now time.Time, n int) bool {
	if l == nil || !l.mode.Applies(ip) {
		return true
	}
	bits := l.rate.v6bits
	if bits == 0 {
		bits = 64
	}
	key := limits.KeyBits(ip, bits)
	l.mu.Lock()
	defer l.mu.Unlock()
	b := l.buckets[key]
	if b == nil {
		b = &bucket{tokens: l.rate.burst, last: now}
		l.buckets[key] = b
	}
	b.tokens = min(l.rate.burst, b.tokens+now.Sub(b.last).Minutes()*l.rate.perMinute)
	b.last = now
	if b.tokens < float64(n) {
		return false
	}
	b.tokens -= float64(n)
	return true
}

// prune forgets the buckets already full again.
func (l *limiter) prune(now time.Time) {
	if l == nil {
		return
	}
	l.mu.Lock()
	defer l.mu.Unlock()
	for k, b := range l.buckets {
		if b.tokens+now.Sub(b.last).Minutes()*l.rate.perMinute >= l.rate.burst {
			delete(l.buckets, k)
		}
	}
}

// Devices registered and never seen again (a key used once, as in a flood of
// Register from fresh keys) are removed after pruneAge: the row of a device
// whose whole life was within pruneLife of its registration, with no alias and
// not mentioned by a module's table (store.PruneUnused). Such a device coming
// back gets a new ID.
const (
	pruneAge   = 30 * 24 * time.Hour
	pruneLife  = 10 * time.Minute
	pruneEvery = 6 * time.Hour
	pruneBatch = 500
	// The first pass after a start leaves the devices the time to come back.
	pruneFirst = time.Hour
	// How often the last access of the connected devices is written: without it,
	// it stays the time of the registration until the disconnection, which a
	// server that stops does not see.
	touchEvery = time.Hour
)

// Pause between two batches of pruneDevices (a variable: shorter in tests).
var pruneYield = 100 * time.Millisecond

// pruneLoop writes the last access of the connected devices every touchEvery,
// removes the unused ones (pruneDevices) pruneFirst after the start, then every
// pruneEvery, and the old error reports a minute after the start, then as often.
func (s *Server) pruneLoop(ctx context.Context) {
	touch := time.NewTicker(touchEvery)
	defer touch.Stop()
	devices, reports := time.NewTimer(pruneFirst), time.NewTimer(time.Minute)
	defer devices.Stop()
	defer reports.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-touch.C:
			s.touchConnected()
		case now := <-devices.C:
			s.pruneDevices(ctx, now)
			devices.Reset(pruneEvery)
		case now := <-reports.C:
			if s.reports != nil {
				if n, err := s.reports.Prune(now); err != nil {
					s.log.Warn("old error reports not removed", "err", err)
				} else if n > 0 {
					s.log.Info("old error reports removed", "count", n)
				}
			}
			reports.Reset(pruneEvery)
		}
	}
}

// connectedIDs is the devices with a connection of any kind: also an apiOnly
// one (the app's address book, a viewer), whose device is not listed as online.
func (s *Server) connectedIDs() map[string]bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	ids := make(map[string]bool, len(s.conns))
	for c := range s.conns {
		ids[c.device.ID] = true
	}
	return ids
}

// touchConnected writes the last access of every connected device.
func (s *Server) touchConnected() {
	ids := slices.Collect(maps.Keys(s.connectedIDs()))
	if err := s.store.TouchAll(ids, time.Now()); err != nil {
		s.log.Warn("last access of the connected devices not written", "err", err)
	}
}

// pruneDevices removes the devices never seen again, in batches (the database
// has one connection: others get their turn between batches).
func (s *Server) pruneDevices(ctx context.Context, now time.Time) int {
	total, after := 0, ""
	for ctx.Err() == nil {
		connected := s.connectedIDs()
		keep := func(id string) bool { return connected[id] }
		n, next, err := s.store.PruneUnused(now.Add(-pruneAge), pruneLife, keep, after, pruneBatch)
		if err != nil {
			s.log.Warn("devices never seen again not removed", "err", err)
			break
		}
		total += n
		if next == "" {
			break
		}
		after = next
		time.Sleep(pruneYield)
	}
	if total > 0 {
		s.log.Info("devices registered and never seen again removed", "count", total, "older than", pruneAge)
	}
	return total
}

// blocklist is the in-memory copy of the blocks.
type blocklist struct {
	mu       sync.RWMutex
	ids      map[string]bool
	networks []netip.Prefix
}

func (b *blocklist) set(blocks []store.Block) {
	ids := map[string]bool{}
	var networks []netip.Prefix
	for _, bl := range blocks {
		if kind, value := ParseBlock(bl.Value); kind == BlockDevice {
			ids[value] = true
		} else if kind == BlockNetwork {
			networks = append(networks, netip.MustParsePrefix(value))
		}
	}
	b.mu.Lock()
	b.ids, b.networks = ids, networks
	b.mu.Unlock()
}

func (b *blocklist) device(id string) bool {
	b.mu.RLock()
	defer b.mu.RUnlock()
	return b.ids[id]
}

func (b *blocklist) address(ip netip.Addr) bool {
	b.mu.RLock()
	defer b.mu.RUnlock()
	for _, n := range b.networks {
		if n.Contains(ip) {
			return true
		}
	}
	return false
}

// Kinds of block.
const (
	BlockInvalid = iota
	BlockDevice
	BlockNetwork
)

// ParseBlock reads a block: a 9-digit device ID (spaces allowed), an IP address
// or a network (CIDR). It returns the kind and the normalised value.
func ParseBlock(s string) (int, string) {
	s = strings.TrimSpace(s)
	if id := strings.ReplaceAll(s, " ", ""); len(id) == 9 && strings.Trim(id, "0123456789") == "" {
		return BlockDevice, id
	}
	if ip, err := netip.ParseAddr(s); err == nil {
		ip = ip.Unmap()
		return BlockNetwork, netip.PrefixFrom(ip, ip.BitLen()).String()
	}
	if p, err := netip.ParsePrefix(s); err == nil {
		return BlockNetwork, p.Masked().String()
	}
	return BlockInvalid, ""
}

// reloadBlocks reads the blocks again, disconnects the devices now blocked,
// viewers and address books included, and cuts their sessions through the relay.
// A session on a direct path between the two computers does not pass through
// the server, which cannot cut it.
func (s *Server) reloadBlocks() {
	blocks, err := s.store.Blocks()
	if err != nil {
		s.log.Warn("blocks not read", "err", err)
		return
	}
	s.blocked.set(blocks)
	if len(blocks) == 0 {
		return
	}
	var drop []*client
	var tokens [][16]byte
	s.mu.Lock()
	for c := range s.conns {
		if s.isBlocked(c) {
			drop = append(drop, c)
		}
	}
	for _, rt := range s.routed {
		if s.blocked.device(rt.agentID) || s.blocked.device(rt.viewerID) {
			tokens = append(tokens, rt.relayToken)
		}
	}
	s.mu.Unlock()
	for _, c := range drop {
		s.log.Info("blocked device disconnected", "id", c.device.ID, "from", c.conn.RemoteAddr())
		go func() {
			c.refuse("@server.blocked")
			_ = c.conn.CloseWithError(0, "blocked")
		}()
	}
	if s.relay != nil {
		if n := s.relay.Cut(tokens, s.blocked.address); n > 0 {
			s.log.Info("relay sessions of blocked devices or addresses cut", "count", n)
		}
	}
}

func (s *Server) isBlocked(c *client) bool {
	if ip, ok := c.addr(); ok && s.blocked.address(ip) {
		return true
	}
	return c.device != nil && s.blocked.device(c.device.ID)
}
