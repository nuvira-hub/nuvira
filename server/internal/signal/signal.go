// Package signal handles the devices' connections to the server: registration
// with proof of the key, presence, connection requests and delivery of the
// routes (relay) to the two sides of a session.
package signal

import (
	"bufio"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"slices"
	"sync"
	"time"
	"unicode/utf8"

	"github.com/quic-go/quic-go"
	"google.golang.org/protobuf/encoding/protodelim"

	"github.com/nuvira-hub/nuvira/server/internal/errreports"
	"github.com/nuvira-hub/nuvira/server/internal/ext"
	"github.com/nuvira-hub/nuvira/server/internal/limits"
	"github.com/nuvira-hub/nuvira/server/internal/pb"
	"github.com/nuvira-hub/nuvira/server/internal/relay"
	"github.com/nuvira-hub/nuvira/server/internal/store"
)

// ProtocolVersion is the version of the signalling protocol spoken by the server.
const ProtocolVersion = 1

// limitsProtocol is the first signalling protocol version whose agents apply
// Incoming.limits.
const limitsProtocol = 2

// deviceNoAnswerProtocol is the first signalling protocol version whose viewers
// know the message key "@agent.device_no_answer" (an older one would show the
// raw key): the expiry of a request the agent never answered says the device
// did not answer, not the person at it.
const deviceNoAnswerProtocol = 3

// Prefix signed together with the nonce: prevents reusing the signature elsewhere.
const registerContext = "nuvira-register-v1"

// The same for a proof bound to the connection (Proof.bound_signature): the
// signature covers 32 bytes exported from the connection's TLS, so another server
// that passes this server's nonce on to a device gets nothing it can use here.
const (
	registerBoundContext = "nuvira-register-v2"
	registerExporter     = "EXPORTER-nuvira-register"
)

// unboundGrace is how long a device that gave a bound proof may still register
// with the older one: programs of the version before still running after an
// update. Later the older proof is refused, or whoever got one through another
// server could go on using it.
const unboundGrace = 7 * 24 * time.Hour

// Time given to the agent to accept a request.
const pendingTimeout = 60 * time.Second

const maxMessage = 64 * 1024

// Longest reason of a refusal passed on to the viewer (keys and short texts).
const maxReason = 500

// IdleTimeout is the QUIC idle timeout of the signalling connections
// (cmd/nuvira-server). It is also the longest a write to one client may take
// (sendTimeout): a client that does not read for that long is disconnected.
const IdleTimeout = 30 * time.Second

// QUICConfig is the QUIC configuration of the signalling listener. Clients use
// bidirectional streams only (signalling and uploads): with no unidirectional
// ones allowed, no data of streams nobody reads is kept.
func QUICConfig() *quic.Config {
	return &quic.Config{KeepAlivePeriod: 10 * time.Second, MaxIdleTimeout: IdleTimeout, MaxIncomingUniStreams: -1}
}

// registerTimeout is how long a new connection may take to open its stream and
// to send each registration message (Register, then Proof). A real client does
// both at once (2 round trips, the key is in memory); without a deadline a
// connection that never registers stays open as long as the peer keeps it alive.
const registerTimeout = 10 * time.Second

type client struct {
	device *store.Device
	conn   *quic.Conn
	mu     sync.Mutex // protects session and lastPresence
	stream *quic.Stream
	out    outbox // messages to write on the stream (send)
	// Not reachable as a device (viewer, app using the address book): it is not
	// listed as online and does not disconnect other connections with the same key.
	apiOnly bool
	// Sign-in made on this connection (modules with accounts).
	session *pb.Session
	// Last GetPresence, to limit how often it is asked.
	lastPresence time.Time
	// Signalling protocol version of the device (Register): from 2 an agent
	// applies the limits of each session; from 3 a viewer knows
	// "@agent.device_no_answer".
	protocol uint32
	// Register.instance: random per process of the device (empty: older device).
	instance []byte
	// Longest wait for one write (Server.sendTimeout).
	sendTimeout time.Duration
	// How fast its messages are read (nil: no limit for its address).
	pacer *pacer
}

type pending struct {
	id      string
	viewer  *client
	agentID string
	created time.Time
	// The agent's connection the request went to, and what it said: a
	// connection replaced before it answered (the agent registered again after
	// a network cut, the old one dead) gets the request sent again on the new
	// one ([Server.resendPending]); one gone answers the viewer at once.
	agent    *client
	incoming *pb.Incoming
}

type Server struct {
	store   *store.Store
	modules []ext.Module
	relay   *relay.Relay
	log     *slog.Logger

	mu       sync.Mutex
	online   map[string]*client // by device ID
	conns    map[*client]bool   // every registered connection, the apiOnly ones too
	sessions map[string]*pending
	routed   map[string]*routed // accepted sessions, until the agent's report

	// Longest wait for one write to a client (IdleTimeout; shorter in tests).
	sendTimeout time.Duration
	// Longest wait for the stream and each registration message (registerTimeout).
	registerTimeout time.Duration

	// Protection of a public server (abuse.go).
	blocked        blocklist
	registerLimit  *limiter
	connectLimit   *limiter
	newDeviceLimit *limiter
	presenceLimit  *limiter        // device IDs asked by GetPresence
	aliasLimit     *limiter        // SetAlias
	reportLimit    *limiter        // error reports
	limitMode      limits.Mode     // for the messages of each connection (messageRate)
	connections    *limits.Counter // open connections per address

	// Error reports of the devices (nil or 0 days: none kept, not announced).
	reports *errreports.Store
}

func New(st *store.Store, r *relay.Relay, log *slog.Logger) *Server {
	s := &Server{
		store: st, relay: r, log: log, sendTimeout: IdleTimeout, registerTimeout: registerTimeout,
		online: map[string]*client{}, conns: map[*client]bool{}, sessions: map[string]*pending{}, routed: map[string]*routed{},
	}
	s.SetLimitMode(limits.Public)
	return s
}

// SetRateLimits turns the limits per address on (limits.Public, the default)
// or off, before Serve.
func (s *Server) SetRateLimits(on bool) {
	if on {
		s.SetLimitMode(limits.Public)
	} else {
		s.SetLimitMode(limits.Off)
	}
}

// SetLimitMode sets to which addresses the limits per address apply, before Serve.
func (s *Server) SetLimitMode(mode limits.Mode) {
	s.registerLimit, s.connectLimit = newLimiterMode(registerLimit, mode), newLimiterMode(connectLimit, mode)
	s.newDeviceLimit = newLimiterMode(newDeviceLimit, mode)
	s.presenceLimit = newLimiterMode(presenceLimit, mode)
	s.aliasLimit = newLimiterMode(aliasLimit, mode)
	s.reportLimit = newLimiterMode(reportLimit, mode)
	s.limitMode = mode
	s.connections = nil
	if mode != limits.Off {
		s.connections = limits.NewCounter(mode, maxConnsPerAddress)
	}
}

// SetModules sets the optional modules, before Serve.
func (s *Server) SetModules(modules []ext.Module) { s.modules = modules }

// SetErrorReports sets where the devices' error reports are kept, before Serve.
func (s *Server) SetErrorReports(r *errreports.Store) { s.reports = r }

// Serve accepts connections until the listener is closed.
func (s *Server) Serve(ctx context.Context, ln *quic.Listener) error {
	s.reloadBlocks()
	go s.expireLoop(ctx)
	go s.blocksLoop(ctx)
	go s.pruneLoop(ctx)
	defer s.touchConnected()
	for {
		conn, err := ln.Accept(ctx)
		if err != nil {
			return err
		}
		go func() {
			if err := s.handle(ctx, conn); err != nil && !isClosed(err) {
				s.log.Debug("connection ended", "from", conn.RemoteAddr(), "err", err)
			}
		}()
	}
}

func isClosed(err error) bool {
	var appErr *quic.ApplicationError
	var idle *quic.IdleTimeoutError
	return errors.Is(err, io.EOF) || errors.As(err, &appErr) || errors.As(err, &idle)
}

func errorMsg(text, session string) *pb.ServerMessage {
	return &pb.ServerMessage{Msg: &pb.ServerMessage_Error{Error: &pb.Error{Message: text, SessionId: session}}}
}

func (s *Server) handle(ctx context.Context, conn *quic.Conn) error {
	defer conn.CloseWithError(0, "")
	// Too many connections open from this address: refused at Register (the
	// client gets the Error), bounded meanwhile by the registration deadline.
	crowded := false
	if ip, ok := relay.HostOf(conn.RemoteAddr()); ok {
		release, ok := s.connections.Add(ip)
		if ok {
			defer release()
		}
		crowded = !ok
	}
	actx, cancel := context.WithTimeout(ctx, s.registerTimeout)
	stream, err := conn.AcceptStream(actx)
	cancel()
	if err != nil {
		return err
	}
	r := bufio.NewReader(stream)
	read := func() (*pb.ClientMessage, error) {
		msg := &pb.ClientMessage{}
		err := protodelim.UnmarshalOptions{MaxSize: maxMessage}.UnmarshalFrom(r, msg)
		return msg, err
	}

	c, err := s.register(conn, stream, read, crowded)
	if err != nil {
		return fmt.Errorf("registration: %w", err)
	}
	// Registered: from now on the connection may stay silent (keep-alives).
	_ = stream.SetReadDeadline(time.Time{})
	s.mu.Lock()
	s.conns[c] = true
	s.mu.Unlock()
	defer func() {
		s.mu.Lock()
		delete(s.conns, c)
		s.mu.Unlock()
	}()
	s.setOnline(c)
	defer s.setOffline(c)
	// Files sent to the server, each on a stream of its own.
	go s.streams(ctx, c)
	s.log.Info("device connected", "id", c.device.ID, "from", conn.RemoteAddr())

	if ip, ok := c.addr(); ok && s.limitMode.Applies(ip) {
		c.pacer = &pacer{rate: messageRate, tokens: messageRate.burst, last: time.Now()}
	}
	for {
		c.waitRoom()
		c.pace()
		msg, err := read()
		if err != nil {
			s.log.Info("device disconnected", "id", c.device.ID)
			return err
		}
		switch m := msg.Msg.(type) {
		case *pb.ClientMessage_Connect:
			s.connect(c, m.Connect.DeviceId, m.Connect.AccountToken)
		case *pb.ClientMessage_Accept:
			s.accept(c, m.Accept.SessionId)
		case *pb.ClientMessage_Reject:
			s.reject(c, m.Reject.SessionId, m.Reject.Reason)
		case *pb.ClientMessage_Api:
			s.api(c, m.Api)
		case *pb.ClientMessage_SessionReport:
			s.report(c, m.SessionReport)
		case *pb.ClientMessage_SupportRequest:
			s.supportRequest(c, m.SupportRequest)
		case *pb.ClientMessage_SetAlias:
			if !c.apiOnly {
				s.setAlias(c, m.SetAlias.Alias)
			}
		case *pb.ClientMessage_Inventory:
			// Only a device's own connection: an apiOnly one (a viewer or the
			// app's address book with the device's key) is not the device.
			if c.apiOnly {
				break
			}
			for _, mod := range s.modules {
				if d, ok := mod.(ext.InventoryDesk); ok {
					d.Inventory(c.device.ID, conn.RemoteAddr().String(), m.Inventory)
				}
			}
		case *pb.ClientMessage_Software:
			// As the inventory: only from the device itself.
			if c.apiOnly {
				break
			}
			for _, mod := range s.modules {
				if d, ok := mod.(ext.SoftwareDesk); ok {
					d.Software(c.device.ID, m.Software)
				}
			}
		case *pb.ClientMessage_NetworkScan:
			// As the inventory: only from the device itself.
			if c.apiOnly {
				break
			}
			for _, mod := range s.modules {
				if d, ok := mod.(ext.NetworkScanDesk); ok {
					d.NetworkScan(c.device.ID, m.NetworkScan)
				}
			}
		case *pb.ClientMessage_ErrorReport:
			s.errorReport(c, m.ErrorReport)
		case *pb.ClientMessage_CredentialResult:
			// Saved credentials (S6): only the device's own connection, which is
			// the one the credential was sent on; an apiOnly one with the same
			// key (a viewer, the app's address book) is not the agent.
			if c.apiOnly {
				break
			}
			for _, mod := range s.modules {
				if d, ok := mod.(ext.CredentialDesk); ok {
					d.CredentialResult(c.device.ID, m.CredentialResult)
				}
			}
		default:
			// A message of a newer app (or a Register sent again): ignored, so
			// that new kinds of messages need no new server.
			s.log.Debug("unknown message ignored", "id", c.device.ID)
		}
	}
}

// register checks that the device holds the private key of the public key it
// presents and assigns (or finds) its ID. crowded: its address already has too
// many connections open.
func (s *Server) register(conn *quic.Conn, stream *quic.Stream, read func() (*pb.ClientMessage, error), crowded bool) (*client, error) {
	_ = stream.SetReadDeadline(time.Now().Add(s.registerTimeout))
	msg, err := read()
	if err != nil {
		return nil, err
	}
	reg := msg.GetRegister()
	if reg == nil || len(reg.PublicKey) != ed25519.PublicKeySize {
		return nil, errors.New("missing Register or invalid key")
	}
	c := &client{conn: conn, stream: stream, apiOnly: reg.ApiOnly, protocol: reg.ProtocolVersion, sendTimeout: s.sendTimeout}
	c.out.room.L = &c.out.mu
	if len(reg.Instance) <= 32 {
		c.instance = reg.Instance
	}
	ip, hasIP := relay.HostOf(conn.RemoteAddr())
	if hasIP {
		if s.blocked.address(ip) {
			c.refuse("@server.blocked")
			return nil, errors.New("blocked address")
		}
		if crowded {
			c.refuse("@server.rate_limited")
			return nil, errors.New("too many connections from this address")
		}
		if !s.registerLimit.allow(ip, time.Now()) {
			c.refuse("@server.rate_limited")
			return nil, errors.New("too many registrations from this address")
		}
	}
	if reg.ProtocolVersion < ProtocolVersion {
		c.refuse("@server.old_version")
		return nil, fmt.Errorf("protocol %d", reg.ProtocolVersion)
	}

	nonce := make([]byte, 32)
	if _, err := rand.Read(nonce); err != nil {
		return nil, err
	}
	if err := c.send(&pb.ServerMessage{Msg: &pb.ServerMessage_Challenge{Challenge: &pb.Challenge{Nonce: nonce, Bound: true}}}); err != nil {
		return nil, err
	}
	_ = stream.SetReadDeadline(time.Now().Add(s.registerTimeout))
	msg, err = read()
	if err != nil {
		return nil, err
	}
	proof := msg.GetProof()
	bound := len(proof.GetBoundSignature()) > 0
	// A small-order key proves nothing (weakkey.go): refused like a bad signature.
	if proof == nil || weakKey(reg.PublicKey) || !validProof(conn, reg.PublicKey, nonce, proof) {
		c.refuse("invalid proof of the key")
		return nil, errors.New("invalid signature")
	}
	if !bound {
		since, err := s.store.BoundSince(reg.PublicKey)
		if err != nil {
			s.log.Error("device not registered", "err", err)
			return nil, err
		}
		if !since.IsZero() && time.Since(since) > unboundGrace {
			c.refuse("@server.old_version")
			return nil, errors.New("proof not bound to the connection from a device that gives bound ones")
		}
	}

	// A key never seen creates a row kept in the database: a budget of its own.
	allowNew := func() bool { return !hasIP || s.newDeviceLimit.allow(ip, time.Now()) }
	device, err := s.store.RegisterWith(reg.PublicKey, limit(reg.DeviceName, 64), limit(reg.Os, 32), allowNew)
	if errors.Is(err, store.ErrNewDeviceRefused) {
		c.refuse("@server.rate_limited")
		return nil, errors.New("too many new devices from this address")
	}
	if err != nil {
		// The database (a full disk): no device can sign in, the operator must see it.
		s.log.Error("device not registered", "err", err)
		return nil, err
	}
	if bound {
		if err := s.store.SetBound(reg.PublicKey, time.Now()); err != nil {
			s.log.Error("device not registered", "err", err)
			return nil, err
		}
	}
	c.device = device
	if s.blocked.device(device.ID) {
		c.refuse("@server.blocked")
		return nil, fmt.Errorf("blocked device %s", device.ID)
	}
	registered := &pb.Registered{DeviceId: device.ID}
	// The alias the agent keeps (older agents send none: the server's stays).
	if reg.Alias != nil && !reg.ApiOnly {
		alias, err := s.store.SetAlias(device.ID, *reg.Alias)
		registered.Alias, registered.AliasError = alias, aliasError(err)
	} else if d, err := s.store.ByID(device.ID); err == nil && d != nil {
		registered.Alias = d.Alias
	}
	if s.reports.Enabled() {
		registered.Features = append(registered.Features, errreports.Feature)
	}
	for _, m := range s.modules {
		registered.Features = append(registered.Features, m.Features()...)
		if registered.Policy == nil {
			if registered.Policy, err = m.Policy(); err != nil {
				return nil, err
			}
		}
	}
	if !reg.ApiOnly {
		registered.ConsoleAccess = s.consoleAccess(device.ID)
	}
	err = c.send(&pb.ServerMessage{Msg: &pb.ServerMessage_Registered{Registered: registered}})
	return c, err
}

// validProof checks the signature of a registration: the one bound to the
// connection if there is one, else the one of older devices.
func validProof(conn *quic.Conn, key ed25519.PublicKey, nonce []byte, proof *pb.Proof) bool {
	if len(proof.BoundSignature) == 0 {
		return ed25519.Verify(key, append([]byte(registerContext), nonce...), proof.Signature)
	}
	signed, err := boundMessage(conn, nonce)
	return err == nil && ed25519.Verify(key, signed, proof.BoundSignature)
}

// boundMessage is what a bound proof signs, the same on both sides of conn.
func boundMessage(conn *quic.Conn, nonce []byte) ([]byte, error) {
	state := conn.ConnectionState().TLS
	binding, err := state.ExportKeyingMaterial(registerExporter, nil, 32)
	if err != nil {
		return nil, err
	}
	return slices.Concat([]byte(registerBoundContext), binding, nonce), nil
}

// sessionAccess is the viewer's account (from its sign-in, "" without one) and
// whether every module with lists of who may connect (ext.SessionAccess) lets
// it connect to target.
func (s *Server) sessionAccess(viewerID, accountToken, target string) (account string, allowed bool) {
	var guards []ext.SessionAccess
	for _, m := range s.modules {
		if a, ok := m.(ext.SessionAccess); ok {
			guards = append(guards, a)
			if account == "" && accountToken != "" {
				account = a.ViewerAccount(accountToken)
			}
		}
	}
	for _, a := range guards {
		if !a.MayConnect(viewerID, account, target) {
			return account, false
		}
	}
	return account, true
}

// consoleAccess is what the device can check itself of the modules' lists of who
// may connect (the first module with one; nil: none).
func (s *Server) consoleAccess(deviceID string) *pb.ConsoleAccess {
	for _, m := range s.modules {
		if a, ok := m.(ext.SessionAccess); ok {
			if ca := a.ConsoleAccess(deviceID); ca != nil {
				return ca
			}
		}
	}
	return nil
}

// errorReport keeps a device's crash report and answers, also when it was kept
// already (the client sends it again until it hears) or dropped (too many today
// from the device or its address: sending it again would not help).
func (s *Server) errorReport(c *client, r *pb.ErrorReport) {
	if !s.reports.Enabled() {
		return
	}
	var added bool
	var err error
	// A budget per address too: devices are easily made, addresses are not.
	if ip, ok := c.addr(); ok && !s.reportLimit.allow(ip, time.Now()) {
		err = errreports.ErrLimit
	} else {
		added, err = s.reports.Add(c.device.ID, r, time.Now())
	}
	switch {
	case errors.Is(err, errreports.ErrInvalid):
		s.log.Debug("invalid error report", "id", c.device.ID)
		return
	case errors.Is(err, errreports.ErrLimit):
		s.log.Debug("error report dropped: too many from this device or address today", "id", c.device.ID)
	case err != nil:
		// Not kept: no answer, the client tries again later.
		s.log.Warn("error report not kept", "id", c.device.ID, "err", err)
		return
	case added:
		s.log.Info("error report kept", "id", c.device.ID, "component", limit(r.GetComponent(), 32), "version", limit(r.GetVersion(), 32),
			"report", r.GetId())
	}
	_ = c.send(&pb.ServerMessage{Msg: &pb.ServerMessage_ErrorReportStored{
		ErrorReportStored: &pb.ErrorReportStored{Id: r.GetId()},
	}})
}

// setAlias changes the device's alias and answers with the one it has now.
func (s *Server) setAlias(c *client, wanted string) {
	state := &pb.AliasState{}
	if ip, ok := c.addr(); ok && !s.aliasLimit.allow(ip, time.Now()) {
		state.Error = "@server.rate_limited"
		if d, err := s.store.ByID(c.device.ID); err == nil && d != nil {
			state.Alias = d.Alias
		}
	} else {
		alias, err := s.store.SetAlias(c.device.ID, wanted)
		s.log.Info("alias", "device", c.device.ID, "error", err)
		state.Alias, state.Error = alias, aliasError(err)
	}
	_ = c.send(&pb.ServerMessage{Msg: &pb.ServerMessage_AliasState{AliasState: state}})
}

// aliasError is the key the app shows for a refused alias.
func aliasError(err error) string {
	switch {
	case err == nil:
		return ""
	case errors.Is(err, store.ErrAliasTaken):
		return "@server.alias_taken"
	case errors.Is(err, store.ErrAliasInvalid):
		return "@server.alias_invalid"
	default:
		return "@server.alias_failed"
	}
}

// limit cuts s to at most n bytes on a character boundary: a cut inside a
// UTF-8 character makes the string invalid, and every message carrying it
// (the viewer's name in Incoming) would fail to marshal. Register has already
// been checked as valid UTF-8 by Unmarshal.
func limit(s string, n int) string {
	if len(s) <= n {
		return s
	}
	for n > 0 && !utf8.RuneStart(s[n]) {
		n--
	}
	return s[:n]
}

func (s *Server) setOnline(c *client) {
	if c.apiOnly {
		return
	}
	s.mu.Lock()
	if old := s.online[c.device.ID]; old != nil {
		// Same device reconnected: the old connection is no longer needed. It
		// may still have unsent data (its own Registered, if it was replaced
		// while registering): linger first, so that is not dropped by the close.
		go func() {
			old.linger()
			_ = old.conn.CloseWithError(0, "replaced by a new connection")
		}()
	}
	var moved []*pending
	if old := s.online[c.device.ID]; old != nil {
		moved = s.pendingOf(old, c)
	}
	s.online[c.device.ID] = c
	ended := s.agentBack(c, time.Now())
	s.mu.Unlock()
	s.resendPending(c, moved)
	for _, ev := range ended {
		s.log.Info("session ended without report: agent back as a new process", "session", ev.ID, "estimated_end", ev.End.Format(time.RFC3339))
		s.event(ev)
	}
	// A support request of an earlier connection is put aside: the agent asks
	// again with the same ticket if it still has it (the support queue gives it
	// back its place), otherwise (the app restarted) it goes after a while.
	for _, d := range s.supportDesks() {
		d.DeviceOffline(c.device.ID)
	}
}

func (s *Server) setOffline(c *client) {
	s.mu.Lock()
	gone := s.online[c.device.ID] == c
	var lost []*pending
	if gone {
		delete(s.online, c.device.ID)
		s.agentGone(c.device.ID, time.Now())
		lost = s.pendingOf(c, nil)
		for _, p := range lost {
			delete(s.sessions, p.id)
		}
	}
	s.mu.Unlock()
	// Requests it never answered: the viewer hears it now, not after pendingTimeout.
	for _, p := range lost {
		_ = p.viewer.send(errorMsg("@server.unreachable", p.id))
		s.event(ext.SessionEvent{ID: p.id, Kind: ext.SessionExpired, AgentID: p.agentID})
	}
	// Outside s.mu: the database write can wait behind other queries (one pool
	// connection), and every connect, take and presence call needs s.mu.
	_ = s.store.Touch(c.device.ID)
	if gone {
		for _, d := range s.supportDesks() {
			d.DeviceOffline(c.device.ID)
		}
	}
}

func (s *Server) supportDesks() []ext.SupportDesk {
	var desks []ext.SupportDesk
	for _, m := range s.modules {
		if d, ok := m.(ext.SupportDesk); ok {
			desks = append(desks, d)
		}
	}
	return desks
}

// supportRequest passes a device's support request to the support queue module;
// without it the server has no queue.
func (s *Server) supportRequest(c *client, req *pb.SupportRequest) {
	desks := s.supportDesks()
	if len(desks) == 0 {
		_ = c.send(errorMsg(ext.ErrNotAvailable.Error(), ""))
		return
	}
	for _, d := range desks {
		d.SupportRequest(c.device.ID, c.device.Name, req)
	}
}

// Online tells whether a device is connected now.
func (s *Server) Online(deviceID string) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.online[deviceID] != nil
}

// SendWake asks a connected device to send Wake-on-LAN packets.
func (s *Server) SendWake(deviceID string, macs []string) bool {
	s.mu.Lock()
	c := s.online[deviceID]
	s.mu.Unlock()
	if c == nil {
		return false
	}
	return c.send(&pb.ServerMessage{Msg: &pb.ServerMessage_Wake{Wake: &pb.Wake{Macs: macs}}}) == nil
}

// SendScanNetwork asks a connected device to scan its local networks.
func (s *Server) SendScanNetwork(deviceID string, req *pb.ScanNetwork) bool {
	s.mu.Lock()
	c := s.online[deviceID]
	s.mu.Unlock()
	if c == nil {
		return false
	}
	return c.send(&pb.ServerMessage{Msg: &pb.ServerMessage_ScanNetwork{ScanNetwork: req}}) == nil
}

// SendCredential sends a saved credential (S6) to the device's own signalling
// connection: s.online holds only those (setOnline skips apiOnly connections).
// The message carries a password: it is never logged.
func (s *Server) SendCredential(deviceID string, cred *pb.Credential) bool {
	s.mu.Lock()
	c := s.online[deviceID]
	s.mu.Unlock()
	if c == nil || c.apiOnly {
		return false
	}
	return c.send(&pb.ServerMessage{Msg: &pb.ServerMessage_Credential{Credential: cred}}) == nil
}

// SendSupportStatus tells a connected device the state of its support request.
func (s *Server) SendSupportStatus(deviceID string, status *pb.SupportStatus) bool {
	s.mu.Lock()
	c := s.online[deviceID]
	s.mu.Unlock()
	if c == nil {
		return false
	}
	return c.send(&pb.ServerMessage{Msg: &pb.ServerMessage_SupportStatus{SupportStatus: status}}) == nil
}

func randomHex(n int) string {
	b := make([]byte, n)
	_, _ = rand.Read(b)
	return hex.EncodeToString(b)
}

func (s *Server) connect(viewer *client, typed, accountToken string) {
	// Blocked while connected: reloadBlocks is about to disconnect it.
	if s.isBlocked(viewer) {
		_ = viewer.send(errorMsg("@server.blocked", ""))
		return
	}
	// First of all, before the name is looked up: guessing names costs as much
	// as guessing IDs.
	if ip, ok := relay.HostOf(viewer.conn.RemoteAddr()); ok && !s.connectLimit.allow(ip, time.Now()) {
		s.log.Info("connection request refused: too many", "from", viewer.device.ID, "address", ip)
		_ = viewer.send(errorMsg("@server.rate_limited", ""))
		return
	}
	// An ID, or a device's alias (at most 32 characters; spaces around allowed).
	target := ""
	if len(typed) <= 64 {
		target = s.store.ResolveTarget(typed)
	}
	if target == "" {
		_ = viewer.send(errorMsg("@server.unreachable", ""))
		return
	}
	if ip, ok := relay.HostOf(viewer.conn.RemoteAddr()); ok {
		for _, m := range s.modules {
			if g, ok := m.(ext.ConnectGuard); ok {
				if allowed, reason := g.AllowConnect(ip.String(), viewer.device.ID, target); !allowed {
					s.log.Info("connection request refused by a module", "from", viewer.device.ID, "to", target, "address", ip, "reason", reason)
					_ = viewer.send(errorMsg(reason, ""))
					return
				}
			}
		}
	}
	s.mu.Lock()
	agent := s.online[target]
	var p *pending
	if agent != nil && target != viewer.device.ID {
		p = &pending{id: randomHex(8), viewer: viewer, agentID: target, created: time.Now()}
		s.sessions[p.id] = p
	}
	s.mu.Unlock()

	if agent == nil {
		_ = viewer.send(errorMsg("@server.unreachable", ""))
		s.event(ext.SessionEvent{Kind: ext.SessionUnreachable, ViewerID: viewer.device.ID, ViewerName: viewer.device.Name, AgentID: target})
		return
	}
	if p == nil {
		_ = viewer.send(errorMsg("@server.self_connect", ""))
		return
	}
	// Who may connect to this computer by the modules' lists (A1): refused before
	// the agent hears of it, so before any password.
	account, allowed := s.sessionAccess(viewer.device.ID, accountToken, target)
	if !allowed {
		s.dropSession(p.id)
		s.log.Info("connection request refused: not among those allowed to connect", "from", viewer.device.ID, "to", target,
			"signed_in", account != "")
		_ = viewer.send(errorMsg(ext.NotAllowed, ""))
		s.event(ext.SessionEvent{ID: p.id, Kind: ext.SessionRequested, ViewerID: viewer.device.ID, ViewerName: viewer.device.Name,
			AgentID: agent.device.ID, AgentName: agent.device.Name, ViewerToken: accountToken})
		s.event(ext.SessionEvent{ID: p.id, Kind: ext.SessionRejected, ViewerID: viewer.device.ID, ViewerName: viewer.device.Name,
			AgentID: agent.device.ID, AgentName: agent.device.Name, Reason: ext.NotAllowed, ViewerToken: accountToken})
		return
	}
	// What this session may not do, from the modules (permissions of the account).
	var limits *pb.Policy
	for _, m := range s.modules {
		if l, ok := m.(ext.SessionLimiter); ok {
			limits = ext.MergeLimits(limits, l.SessionLimits(accountToken, target))
		}
	}
	if !ext.AnyLimit(limits) {
		limits = nil
	} else if agent.protocol < limitsProtocol {
		// It would not apply them: better no session than one with every permission.
		s.dropSession(p.id)
		s.log.Info("connection request refused: the agent is too old for the session limits", "from", viewer.device.ID, "to", target)
		_ = viewer.send(errorMsg("@server.agent_too_old", ""))
		s.event(ext.SessionEvent{ID: p.id, Kind: ext.SessionRequested, ViewerID: viewer.device.ID, ViewerName: viewer.device.Name,
			AgentID: agent.device.ID, AgentName: agent.device.Name, ViewerToken: accountToken})
		s.event(ext.SessionEvent{ID: p.id, Kind: ext.SessionRejected, ViewerID: viewer.device.ID, ViewerName: viewer.device.Name,
			AgentID: agent.device.ID, AgentName: agent.device.Name, Reason: "@server.agent_too_old", ViewerToken: accountToken})
		return
	}
	// Who connects to whom is not in the log unless asked for (NUVIRA_LOG=debug):
	// a server that has to keep it has the session log (NuviraHub Pro).
	s.log.Info("connection request", "session", p.id, "limited", limits != nil)
	s.log.Debug("connection request between", "session", p.id, "from", viewer.device.ID, "to", target)
	incoming := &pb.Incoming{
		SessionId:       p.id,
		ViewerId:        viewer.device.ID,
		ViewerName:      viewer.device.Name,
		ViewerPublicKey: viewer.device.PublicKey,
		Limits:          limits,
		ViewerAccount:   account,
	}
	// The modules hear of the request before the agent does: an agent that
	// accepts at once (local network, within a millisecond) would otherwise have
	// its acceptance handled while the request still was (the session log reads
	// the token's account first), and the session stayed "requested".
	s.event(ext.SessionEvent{ID: p.id, Kind: ext.SessionRequested, ViewerID: viewer.device.ID, ViewerName: viewer.device.Name,
		AgentID: agent.device.ID, AgentName: agent.device.Name, ViewerToken: accountToken})
	s.mu.Lock()
	p.agent, p.incoming = agent, incoming
	s.mu.Unlock()
	err := agent.send(&pb.ServerMessage{Msg: &pb.ServerMessage_Incoming{Incoming: incoming}})
	if err != nil {
		s.dropSession(p.id)
		_ = viewer.send(errorMsg("@server.unreachable", p.id))
		s.event(ext.SessionEvent{ID: p.id, Kind: ext.SessionRejected, ViewerID: viewer.device.ID, ViewerName: viewer.device.Name,
			AgentID: agent.device.ID, AgentName: agent.device.Name, Reason: "@server.unreachable", ViewerToken: accountToken})
		return
	}
}

// pendingOf returns the requests sent to the agent's connection old and not
// answered yet; with to set, they now belong to that connection. Called with s.mu.
func (s *Server) pendingOf(old, to *client) []*pending {
	var list []*pending
	for _, p := range s.sessions {
		if p.agent == old && p.incoming != nil {
			if to != nil {
				p.agent = to
			}
			list = append(list, p)
		}
	}
	return list
}

// resendPending sends the requests of the agent's replaced connection on its new
// one c: the old one died with the network before the agent saw them (a viewer
// reconnecting after the same cut, docs/55-reconnection.md), and nobody would
// answer them until pendingTimeout.
func (s *Server) resendPending(c *client, moved []*pending) {
	for _, p := range moved {
		s.log.Info("connection request sent again: the agent's connection was replaced", "session", p.id)
		if err := c.send(&pb.ServerMessage{Msg: &pb.ServerMessage_Incoming{Incoming: p.incoming}}); err != nil {
			s.dropSession(p.id)
			_ = p.viewer.send(errorMsg("@server.unreachable", p.id))
		}
	}
}

// take removes the session from the pending requests, if it belongs to this agent.
func (s *Server) take(agent *client, id string) *pending {
	s.mu.Lock()
	defer s.mu.Unlock()
	p := s.sessions[id]
	if p == nil || p.agentID != agent.device.ID {
		return nil
	}
	delete(s.sessions, id)
	return p
}

func (s *Server) dropSession(id string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	delete(s.sessions, id)
}

func (s *Server) accept(agent *client, id string) {
	p := s.take(agent, id)
	if p == nil {
		_ = agent.send(errorMsg("unknown or expired session", id))
		return
	}
	if s.isBlocked(p.viewer) {
		_ = agent.send(errorMsg("@server.peer_left", id))
		s.event(ext.SessionEvent{ID: id, Kind: ext.SessionExpired, AgentID: agent.device.ID})
		return
	}
	var token [16]byte
	_, _ = rand.Read(token[:])
	s.relay.Allow(token)

	route := func(role pb.Role, peer *store.Device) *pb.ServerMessage {
		return &pb.ServerMessage{Msg: &pb.ServerMessage_Route{Route: &pb.Route{
			SessionId:     id,
			Role:          role,
			PeerPublicKey: peer.PublicKey,
			PeerId:        peer.ID,
			RelayToken:    token[:],
		}}}
	}
	if err := agent.send(route(pb.Role_ROLE_AGENT, p.viewer.device)); err != nil {
		_ = p.viewer.send(errorMsg("@server.peer_left", id))
		return
	}
	if err := p.viewer.send(route(pb.Role_ROLE_VIEWER, agent.device)); err != nil {
		s.log.Debug("viewer not reachable", "session", id, "err", err)
	}
	s.log.Info("session accepted", "session", id)
	s.mu.Lock()
	s.routed[id] = &routed{agentID: agent.device.ID, viewerID: p.viewer.device.ID, accepted: time.Now(), relayToken: token, instance: agent.instance}
	s.mu.Unlock()
	s.event(ext.SessionEvent{ID: id, Kind: ext.SessionAccepted, AgentID: agent.device.ID})
}

func (s *Server) reject(agent *client, id, reason string) {
	p := s.take(agent, id)
	if p == nil {
		return
	}
	if reason == "" {
		reason = "@agent.rejected"
	}
	reason = limit(reason, maxReason)
	_ = p.viewer.send(errorMsg(reason, id))
	s.log.Info("session rejected", "session", id, "reason", reason)
	s.event(ext.SessionEvent{ID: id, Kind: ext.SessionRejected, AgentID: agent.device.ID, Reason: reason})
}

// noAnswerKey is the message for a viewer whose request the agent never
// answered (the agent asks the person and answers within its own 30 s, so the
// 60 s expiry means the device itself is not answering). Older viewers do not
// know "@agent.device_no_answer" and get the key they know.
func noAnswerKey(viewer *client) string {
	if viewer.protocol < deviceNoAnswerProtocol {
		return "@agent.no_answer"
	}
	return "@agent.device_no_answer"
}

func (s *Server) blocksLoop(ctx context.Context) {
	t := time.NewTicker(reloadEvery)
	defer t.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case now := <-t.C:
			s.reloadBlocks()
			s.registerLimit.prune(now)
			s.connectLimit.prune(now)
			s.newDeviceLimit.prune(now)
			s.presenceLimit.prune(now)
			s.aliasLimit.prune(now)
			s.reportLimit.prune(now)
		}
	}
}

func (s *Server) expireLoop(ctx context.Context) {
	t := time.NewTicker(10 * time.Second)
	defer t.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case now := <-t.C:
			s.expire(now)
		}
	}
}

// expire ends the requests the agent did not answer in time.
func (s *Server) expire(now time.Time) {
	var expired []*pending
	s.mu.Lock()
	for id, p := range s.sessions {
		if now.Sub(p.created) > pendingTimeout {
			expired = append(expired, p)
			delete(s.sessions, id)
		}
	}
	s.mu.Unlock()
	for _, p := range expired {
		_ = p.viewer.send(errorMsg(noAnswerKey(p.viewer), p.id))
		s.event(ext.SessionEvent{ID: p.id, Kind: ext.SessionExpired, AgentID: p.agentID})
	}
	s.forgetRouted(now)
}
