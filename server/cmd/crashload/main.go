// Command crashload is a test tool (2026-12-02, not part of the server): it drives
// acknowledged writes into NuviraHub servers and, after an OS crash of the server's
// machine, tells which of them the database kept.
//
//	crashload load -run R -log ack.jsonl -target open=HOST:PORT [-target pro=HOST:PORT]
//	          [-workers 4] [-gap 0s] [-console http://HOST:PORT -admin USER -admin-pw-file F]
//	    writes one JSON line per write the server acknowledged (unix ms of the ack):
//	    reg (new device: INSERT), alias (SetAlias: UPDATE), upd (known device
//	    registered again with a new name: UPDATE), acct (Pro console: account renamed),
//	    entry (Pro console: address book entry added). Runs until killed.
//	crashload check -db nuvira.db -out dump.json      (on the server's machine, server stopped)
//	    PRAGMA integrity_check, foreign_key_check and the rows of devices, accounts, entries.
//	crashload compare -log ack.jsonl -dump TARGET=dump.json... -crash UNIXMS [-run R]
//	    which acknowledged writes are missing, and how long before the crash they were acknowledged.
package main

import (
	"bufio"
	"bytes"
	"context"
	"crypto/ed25519"
	"crypto/sha256"
	"crypto/tls"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/cookiejar"
	"os"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/quic-go/quic-go"
	"google.golang.org/protobuf/encoding/protodelim"
	_ "modernc.org/sqlite"

	"github.com/nuvira-hub/nuvira/server/internal/pb"
	"github.com/nuvira-hub/nuvira/server/internal/signal"
)

type multi []string

func (m *multi) String() string     { return strings.Join(*m, ",") }
func (m *multi) Set(v string) error { *m = append(*m, v); return nil }

func main() {
	if len(os.Args) < 2 {
		fmt.Fprintln(os.Stderr, "crashload load|check|compare ...")
		os.Exit(2)
	}
	var err error
	switch os.Args[1] {
	case "load":
		err = load(os.Args[2:])
	case "check":
		err = check(os.Args[2:])
	case "rereg":
		err = rereg(os.Args[2:])
	case "compare":
		err = compare(os.Args[2:])
	default:
		err = errors.New("unknown command " + os.Args[1])
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, "error:", err)
		os.Exit(1)
	}
}

// --- load ---

type rec struct {
	T     int64  `json:"t"`
	Run   string `json:"run"`
	Tg    string `json:"tg"`
	Op    string `json:"op"`
	Pub   string `json:"pub,omitempty"`
	ID    string `json:"id,omitempty"`
	Val   string `json:"val,omitempty"`
	RowID int64  `json:"row,omitempty"`
	Ms    int64  `json:"ms"` // time from the request to the ack
	W     int    `json:"w,omitempty"`
	Seq   int    `json:"seq,omitempty"`
}

type logger struct {
	mu sync.Mutex
	f  *os.File
}

func (l *logger) put(r rec) {
	b, _ := json.Marshal(r)
	l.mu.Lock()
	_, _ = l.f.Write(append(b, '\n'))
	l.mu.Unlock()
}

func key(run, tg string, w, seq int) ed25519.PrivateKey {
	s := sha256.Sum256([]byte(fmt.Sprintf("%s|%s|%d|%d", run, tg, w, seq)))
	return ed25519.NewKeyFromSeed(s[:])
}

type client struct {
	conn   *quic.Conn
	stream *quic.Stream
	r      *bufio.Reader
	id     string
}

func (c *client) send(m *pb.ClientMessage) error {
	_, err := protodelim.MarshalTo(c.stream, m)
	return err
}

func (c *client) until(want func(*pb.ServerMessage) bool) (*pb.ServerMessage, error) {
	for range 32 {
		m := &pb.ServerMessage{}
		if err := (protodelim.UnmarshalOptions{MaxSize: 64 * 1024}).UnmarshalFrom(c.r, m); err != nil {
			return nil, err
		}
		if e := m.GetError(); e != nil {
			return nil, fmt.Errorf("server error: %s", e.Message)
		}
		if want(m) {
			return m, nil
		}
	}
	return nil, errors.New("expected message not received")
}

func register(ctx context.Context, tr *quic.Transport, addr *net.UDPAddr, priv ed25519.PrivateKey, name string) (*client, error) {
	conn, err := tr.Dial(ctx, addr, &tls.Config{InsecureSkipVerify: true, NextProtos: []string{"nuvira-signal/1"}},
		&quic.Config{KeepAlivePeriod: 2 * time.Second, MaxIdleTimeout: 10 * time.Second, HandshakeIdleTimeout: 4 * time.Second})
	if err != nil {
		return nil, err
	}
	st, err := conn.OpenStreamSync(ctx)
	if err != nil {
		_ = conn.CloseWithError(0, "")
		return nil, err
	}
	c := &client{conn: conn, stream: st, r: bufio.NewReader(st)}
	fail := func(err error) (*client, error) { _ = conn.CloseWithError(0, ""); return nil, err }
	if err := c.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Register{Register: &pb.Register{
		PublicKey: priv.Public().(ed25519.PublicKey), DeviceName: name, Os: "crashload", AppVersion: "crashload",
		ProtocolVersion: signal.ProtocolVersion,
	}}}); err != nil {
		return fail(err)
	}
	m, err := c.until(func(m *pb.ServerMessage) bool { return m.GetChallenge() != nil })
	if err != nil {
		return fail(err)
	}
	sig := ed25519.Sign(priv, append([]byte("nuvira-register-v1"), m.GetChallenge().Nonce...))
	if err := c.send(&pb.ClientMessage{Msg: &pb.ClientMessage_Proof{Proof: &pb.Proof{Signature: sig}}}); err != nil {
		return fail(err)
	}
	m, err = c.until(func(m *pb.ServerMessage) bool { return m.GetRegistered() != nil })
	if err != nil {
		return fail(err)
	}
	c.id = m.GetRegistered().DeviceId
	return c, nil
}

func load(argv []string) error {
	fs := flag.NewFlagSet("load", flag.ExitOnError)
	run := fs.String("run", "", "run tag")
	logPath := fs.String("log", "", "ack log (appended)")
	var targets multi
	fs.Var(&targets, "target", "NAME=HOST:PORT (UDP signalling)")
	workers := fs.Int("workers", 4, "workers per target")
	gap := fs.Duration("gap", 0, "pause of a worker after each cycle")
	console := fs.String("console", "", "Pro console base URL (http://HOST:PORT), target name pro")
	admin := fs.String("admin", "admin", "console user")
	adminPw := fs.String("admin-pw-file", "", "file with the console password")
	consoleGap := fs.Duration("console-gap", 0, "pause after each console cycle")
	_ = fs.Parse(argv)
	if *run == "" || *logPath == "" || len(targets) == 0 {
		return errors.New("-run, -log and -target are needed")
	}
	f, err := os.OpenFile(*logPath, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o644)
	if err != nil {
		return err
	}
	lg := &logger{f: f}
	ctx := context.Background()
	var ok, errs atomic.Int64
	proIDs := make(chan string, 4096)
	for _, t := range targets {
		name, hp, _ := strings.Cut(t, "=")
		ua, err := net.ResolveUDPAddr("udp", hp)
		if err != nil {
			return err
		}
		udp, err := net.ListenUDP("udp", nil)
		if err != nil {
			return err
		}
		tr := &quic.Transport{Conn: udp}
		for w := range *workers {
			go func() {
				for seq := 1; ; seq++ {
					cycle := func() error {
						cctx, cancel := context.WithTimeout(ctx, 8*time.Second)
						defer cancel()
						priv := key(*run, name, w, seq)
						pub := hex.EncodeToString(priv.Public().(ed25519.PublicKey))
						t0 := time.Now()
						c, err := register(cctx, tr, ua, priv, fmt.Sprintf("d%d", seq))
						if err != nil {
							return fmt.Errorf("reg: %w", err)
						}
						defer c.conn.CloseWithError(0, "")
						lg.put(rec{T: time.Now().UnixMilli(), Run: *run, Tg: name, Op: "reg", Pub: pub, ID: c.id, Ms: time.Since(t0).Milliseconds(), W: w, Seq: seq})
						ok.Add(1)
						if name == "pro" {
							select {
							case proIDs <- c.id:
							default:
							}
						}
						alias := fmt.Sprintf("a%s-%s-%d-%d", strings.ToLower(*run), name, w, seq)
						t0 = time.Now()
						if err := c.send(&pb.ClientMessage{Msg: &pb.ClientMessage_SetAlias{SetAlias: &pb.SetAlias{Alias: alias}}}); err != nil {
							return fmt.Errorf("alias send: %w", err)
						}
						m, err := c.until(func(m *pb.ServerMessage) bool { return m.GetAliasState() != nil })
						if err != nil {
							return fmt.Errorf("alias: %w", err)
						}
						if m.GetAliasState().Alias != alias {
							return fmt.Errorf("alias refused: %q %q", m.GetAliasState().Alias, m.GetAliasState().Error)
						}
						lg.put(rec{T: time.Now().UnixMilli(), Run: *run, Tg: name, Op: "alias", Pub: pub, ID: c.id, Val: alias, Ms: time.Since(t0).Milliseconds()})
						ok.Add(1)
						if seq > 3 && seq%3 == 0 {
							// A known device registers again with a new name (UPDATE).
							old := key(*run, name, w, seq-3)
							nm := fmt.Sprintf("u%d", seq)
							t0 = time.Now()
							c2, err := register(cctx, tr, ua, old, nm)
							if err != nil {
								return fmt.Errorf("upd: %w", err)
							}
							_ = c2.conn.CloseWithError(0, "")
							lg.put(rec{T: time.Now().UnixMilli(), Run: *run, Tg: name, Op: "upd",
								Pub: hex.EncodeToString(old.Public().(ed25519.PublicKey)), ID: c2.id, Val: nm, Ms: time.Since(t0).Milliseconds()})
							ok.Add(1)
						}
						return nil
					}
					if err := cycle(); err != nil {
						errs.Add(1)
						lg.put(rec{T: time.Now().UnixMilli(), Run: *run, Tg: name, Op: "error", Val: err.Error()})
						time.Sleep(500 * time.Millisecond)
					}
					if *gap > 0 {
						time.Sleep(*gap)
					}
				}
			}()
		}
	}
	if *console != "" {
		pw, err := os.ReadFile(*adminPw)
		if err != nil {
			return err
		}
		go consoleLoop(lg, *run, strings.TrimRight(*console, "/"), *admin, strings.TrimSpace(string(pw)), proIDs, *consoleGap, &ok, &errs)
	}
	for {
		time.Sleep(5 * time.Second)
		fmt.Printf("%s acks=%d errors=%d\n", time.Now().Format("15:04:05"), ok.Load(), errs.Load())
	}
}

type consoleClient struct {
	base string
	hc   *http.Client
}

func (c *consoleClient) call(method, path string, in any, out any) error {
	var body io.Reader
	if in != nil {
		b, _ := json.Marshal(in)
		body = bytes.NewReader(b)
	}
	req, err := http.NewRequest(method, c.base+"/console/api/"+path, body)
	if err != nil {
		return err
	}
	req.Header.Set("X-Nuvira-Console", "1")
	req.Header.Set("Content-Type", "application/json")
	res, err := c.hc.Do(req)
	if err != nil {
		return err
	}
	defer res.Body.Close()
	b, _ := io.ReadAll(io.LimitReader(res.Body, 1<<16))
	if res.StatusCode != 200 {
		return fmt.Errorf("%s %s: %d %s", method, path, res.StatusCode, strings.TrimSpace(string(b)))
	}
	if out != nil {
		return json.Unmarshal(b, out)
	}
	return nil
}

func consoleLoop(lg *logger, run, base, user, pw string, ids <-chan string, gap time.Duration, ok, errs *atomic.Int64) {
	jar, _ := cookiejar.New(nil)
	c := &consoleClient{base: base, hc: &http.Client{Jar: jar, Timeout: 8 * time.Second}}
	var bookID, accID int64
	logged := false
	fail := func(err error) {
		errs.Add(1)
		lg.put(rec{T: time.Now().UnixMilli(), Run: run, Tg: "pro", Op: "error", Val: "console: " + err.Error()})
		logged = false
		time.Sleep(time.Second)
	}
	for seq := 1; ; seq++ {
		if !logged {
			if err := c.call("POST", "login", map[string]string{"username": user, "password": pw}, nil); err != nil {
				fail(err)
				continue
			}
			logged = true
		}
		if bookID == 0 {
			var b struct{ ID int64 }
			if err := c.call("PUT", "books", map[string]any{"name": "crash-" + run}, &b); err != nil {
				fail(err)
				continue
			}
			bookID = b.ID
			lg.put(rec{T: time.Now().UnixMilli(), Run: run, Tg: "pro", Op: "book", RowID: bookID})
		}
		if accID == 0 {
			var a struct{ ID int64 }
			if err := c.call("PUT", "accounts", map[string]any{"username": "c-" + strings.ToLower(run), "password": "Crash-" + run + "-pw-4711",
				"role": "technician"}, &a); err != nil {
				fail(err)
				continue
			}
			accID = a.ID
			lg.put(rec{T: time.Now().UnixMilli(), Run: run, Tg: "pro", Op: "acctnew", RowID: accID, Val: "c-" + strings.ToLower(run)})
		}
		name := fmt.Sprintf("c-%s-%d", strings.ToLower(run), seq)
		t0 := time.Now()
		if err := c.call("PUT", "accounts", map[string]any{"id": accID, "username": name, "role": "technician"}, nil); err != nil {
			fail(err)
			continue
		}
		lg.put(rec{T: time.Now().UnixMilli(), Run: run, Tg: "pro", Op: "acct", RowID: accID, Val: name, Ms: time.Since(t0).Milliseconds()})
		ok.Add(1)
		select {
		case id := <-ids:
			var e struct{ ID int64 }
			t0 = time.Now()
			en := fmt.Sprintf("e-%d", seq)
			if err := c.call("PUT", "entries", map[string]any{"book_id": bookID, "device_id": id, "name": en}, &e); err != nil {
				fail(err)
				continue
			}
			lg.put(rec{T: time.Now().UnixMilli(), Run: run, Tg: "pro", Op: "entry", RowID: e.ID, ID: id, Val: en, Ms: time.Since(t0).Milliseconds()})
			ok.Add(1)
		default:
		}
		if gap > 0 {
			time.Sleep(gap)
		}
	}
}

// --- check ---

type dump struct {
	Integrity   []string            `json:"integrity"`
	ForeignKeys int                 `json:"foreign_key_errors"`
	Devices     map[string][]string `json:"devices"` // hex public key -> id, name, alias
	Accounts    map[int64]string    `json:"accounts"`
	Entries     map[int64][]string  `json:"entries"` // row -> device id, name
	Took        string              `json:"open_and_check"`
}

func check(argv []string) error {
	fs := flag.NewFlagSet("check", flag.ExitOnError)
	path := fs.String("db", "", "database")
	out := fs.String("out", "", "dump JSON")
	_ = fs.Parse(argv)
	t0 := time.Now()
	db, err := sql.Open("sqlite", "file:"+*path+"?_pragma=busy_timeout(5000)")
	if err != nil {
		return err
	}
	defer db.Close()
	db.SetMaxOpenConns(1)
	d := dump{Devices: map[string][]string{}, Accounts: map[int64]string{}, Entries: map[int64][]string{}}
	rows, err := db.Query(`PRAGMA integrity_check`)
	if err != nil {
		return err
	}
	for rows.Next() {
		var s string
		_ = rows.Scan(&s)
		d.Integrity = append(d.Integrity, s)
	}
	rows.Close()
	if rows, err = db.Query(`PRAGMA foreign_key_check`); err == nil {
		for rows.Next() {
			d.ForeignKeys++
		}
		rows.Close()
	}
	if rows, err = db.Query(`SELECT id, hex(public_key), name, alias FROM devices`); err != nil {
		return err
	}
	for rows.Next() {
		var id, pk, name string
		var alias sql.NullString
		_ = rows.Scan(&id, &pk, &name, &alias)
		d.Devices[strings.ToLower(pk)] = []string{id, name, alias.String}
	}
	rows.Close()
	if rows, err = db.Query(`SELECT id, username FROM accounts`); err == nil {
		for rows.Next() {
			var id int64
			var u string
			_ = rows.Scan(&id, &u)
			d.Accounts[id] = u
		}
		rows.Close()
	}
	if rows, err = db.Query(`SELECT id, device_id, name FROM entries`); err == nil {
		for rows.Next() {
			var id int64
			var dev, n string
			_ = rows.Scan(&id, &dev, &n)
			d.Entries[id] = []string{dev, n}
		}
		rows.Close()
	}
	d.Took = time.Since(t0).String()
	b, _ := json.MarshalIndent(d, "", " ")
	fmt.Printf("integrity=%v fk_errors=%d devices=%d accounts=%d entries=%d (%s)\n", d.Integrity, d.ForeignKeys, len(d.Devices), len(d.Accounts), len(d.Entries), d.Took)
	return os.WriteFile(*out, b, 0o644)
}

// --- compare ---

func compare(argv []string) error {
	fs := flag.NewFlagSet("compare", flag.ExitOnError)
	logPath := fs.String("log", "", "ack log")
	run := fs.String("run", "", "only this run")
	var dumps multi
	fs.Var(&dumps, "dump", "TARGET=dump.json")
	crash := fs.Int64("crash", 0, "unix ms of the crash command (0: the last acknowledgement of the run, i.e. the server's last answer)")
	_ = fs.Parse(argv)
	ds := map[string]*dump{}
	for _, x := range dumps {
		tg, p, _ := strings.Cut(x, "=")
		b, err := os.ReadFile(p)
		if err != nil {
			return err
		}
		d := &dump{}
		if err := json.Unmarshal(b, d); err != nil {
			return err
		}
		ds[tg] = d
	}
	f, err := os.Open(*logPath)
	if err != nil {
		return err
	}
	defer f.Close()
	var recs []rec
	sc := bufio.NewScanner(f)
	sc.Buffer(make([]byte, 1<<20), 1<<20)
	for sc.Scan() {
		var r rec
		if json.Unmarshal(sc.Bytes(), &r) == nil && (*run == "" || r.Run == *run) && r.Op != "error" {
			recs = append(recs, r)
		}
	}
	var lastAck int64
	for _, r := range recs {
		lastAck = max(lastAck, r.T)
	}
	if *crash == 0 {
		*crash = lastAck
	}
	fmt.Printf("reference (crash) %d; last acknowledgement %d (%+d ms)\n", *crash, lastAck, lastAck-*crash)
	sort.SliceStable(recs, func(i, j int) bool { return recs[i].T < recs[j].T })
	// The latest acknowledged value of each field, and whether the database has it or an earlier one.
	type stat struct {
		acked, lost, older              int
		firstLostBefore, lastKeptBefore float64 // seconds before the crash
		lastAckBefore                   float64
		keptAfterLost                   int // kept writes acknowledged after the first lost one
	}
	st := map[string]*stat{}
	get := func(k string) *stat {
		if st[k] == nil {
			st[k] = &stat{firstLostBefore: -1, lastKeptBefore: -1}
		}
		return st[k]
	}
	firstLost := map[string]int64{}
	latestName := map[string]string{}  // tg|pub -> latest acked name (reg d<seq> or upd u<seq>)
	latestAlias := map[string]string{} // tg|pub -> alias
	latestAcct := map[string]string{}
	type ev struct {
		r    rec
		kept bool
	}
	var evs []ev
	for _, r := range recs {
		d := ds[r.Tg]
		if d == nil {
			continue
		}
		kept := false
		switch r.Op {
		case "reg":
			row, ok := d.Devices[r.Pub]
			kept = ok && row[0] == r.ID
		case "alias":
			row, ok := d.Devices[r.Pub]
			kept = ok && row[2] == r.Val
			latestAlias[r.Tg+"|"+r.Pub] = r.Val
		case "upd":
			row, ok := d.Devices[r.Pub]
			kept = ok && row[1] == r.Val
			latestName[r.Tg+"|"+r.Pub] = r.Val
		case "acct":
			kept = d.Accounts[r.RowID] == r.Val
			latestAcct[fmt.Sprint(r.RowID)] = r.Val
		case "entry":
			row, ok := d.Entries[r.RowID]
			kept = ok && row[0] == r.ID && row[1] == r.Val
		case "acctnew", "book":
			continue
		default:
			continue
		}
		evs = append(evs, ev{r, kept})
	}
	// An alias/name/account value that was overwritten by a later acked write is "kept"
	// when the database has the later one; only the latest value per row is judged.
	lastIdx := map[string]int{}
	for i, e := range evs {
		k := ""
		switch e.r.Op {
		case "alias", "upd":
			k = e.r.Op + "|" + e.r.Tg + "|" + e.r.Pub
		case "acct":
			k = "acct|" + fmt.Sprint(e.r.RowID)
		}
		if k != "" {
			lastIdx[k] = i
		}
	}
	for i, e := range evs {
		k := ""
		switch e.r.Op {
		case "alias", "upd":
			k = e.r.Op + "|" + e.r.Tg + "|" + e.r.Pub
		case "acct":
			k = "acct|" + fmt.Sprint(e.r.RowID)
		}
		if k != "" && lastIdx[k] != i {
			continue
		}
		s := get(e.r.Tg + "/" + e.r.Op)
		all := get(e.r.Tg + "/all")
		before := float64(*crash-e.r.T) / 1000
		for _, x := range []*stat{s, all} {
			x.acked++
			if x.lastAckBefore == 0 || before < x.lastAckBefore {
				x.lastAckBefore = before
			}
			if e.kept {
				if x.lastKeptBefore < 0 || before < x.lastKeptBefore {
					x.lastKeptBefore = before
				}
			} else {
				x.lost++
				if x.firstLostBefore < 0 || before > x.firstLostBefore {
					x.firstLostBefore = before
				}
			}
		}
		if !e.kept {
			if _, ok := firstLost[e.r.Tg]; !ok {
				firstLost[e.r.Tg] = e.r.T
			}
		}
	}
	for _, e := range evs {
		if fl, ok := firstLost[e.r.Tg]; ok && e.kept && e.r.T > fl {
			get(e.r.Tg+"/all").keptAfterLost++
		}
	}
	keys := make([]string, 0, len(st))
	for k := range st {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	out := map[string]any{}
	for _, k := range keys {
		s := st[k]
		fmt.Printf("%-12s acked %6d lost %5d  oldest lost ack %6.2f s before crash, newest kept ack %6.2f s before, newest ack %6.2f s before; kept after first lost %d\n",
			k, s.acked, s.lost, s.firstLostBefore, s.lastKeptBefore, s.lastAckBefore, s.keptAfterLost)
		out[k] = map[string]any{"acked": s.acked, "lost": s.lost, "oldest_lost_s_before_crash": s.firstLostBefore,
			"newest_kept_s_before_crash": s.lastKeptBefore, "newest_ack_s_before_crash": s.lastAckBefore, "kept_after_first_lost": s.keptAfterLost}
	}
	for tg, d := range ds {
		out[tg+"/integrity"] = d.Integrity
		out[tg+"/fk_errors"] = d.ForeignKeys
	}
	b, _ := json.MarshalIndent(out, "", " ")
	fmt.Println(string(b))
	return nil
}

// --- rereg ---

// rereg registers again, after the crash, the newest acknowledged new devices of a
// target (and some old ones): a device whose row was kept gets its ID back, one
// whose row was lost gets a new ID.
func rereg(argv []string) error {
	fs := flag.NewFlagSet("rereg", flag.ExitOnError)
	logPath := fs.String("log", "", "ack log")
	run := fs.String("run", "", "run tag")
	tg := fs.String("target", "", "NAME=HOST:PORT")
	n := fs.Int("n", 40, "newest acknowledged devices to register again (plus 10 of the oldest)")
	_ = fs.Parse(argv)
	name, hp, _ := strings.Cut(*tg, "=")
	f, err := os.Open(*logPath)
	if err != nil {
		return err
	}
	var regs []rec
	sc := bufio.NewScanner(f)
	sc.Buffer(make([]byte, 1<<20), 1<<20)
	for sc.Scan() {
		var r rec
		if json.Unmarshal(sc.Bytes(), &r) == nil && r.Run == *run && r.Tg == name && r.Op == "reg" && r.Seq > 0 {
			regs = append(regs, r)
		}
	}
	f.Close()
	sort.SliceStable(regs, func(i, j int) bool { return regs[i].T < regs[j].T })
	var pick []rec
	if len(regs) > *n+10 {
		pick = append(append(pick, regs[:10]...), regs[len(regs)-*n:]...)
	} else {
		pick = regs
	}
	ua, err := net.ResolveUDPAddr("udp", hp)
	if err != nil {
		return err
	}
	udp, err := net.ListenUDP("udp", nil)
	if err != nil {
		return err
	}
	tr := &quic.Transport{Conn: udp}
	same, other, failed := 0, 0, 0
	for _, r := range pick {
		ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
		c, err := register(ctx, tr, ua, key(*run, name, r.W, r.Seq), "rereg")
		cancel()
		if err != nil {
			failed++
			fmt.Printf("w%d seq%d acked %s: %v\n", r.W, r.Seq, r.ID, err)
			continue
		}
		_ = c.conn.CloseWithError(0, "")
		if c.id == r.ID {
			same++
		} else {
			other++
			fmt.Printf("w%d seq%d: acked ID %s, now %s (new ID: its row was lost)\n", r.W, r.Seq, r.ID, c.id)
		}
	}
	fmt.Printf("rereg %s: %d registered again, %d same ID, %d new ID, %d failed\n", name, len(pick), same, other, failed)
	return nil
}
