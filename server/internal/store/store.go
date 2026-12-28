// Package store keeps the registered devices in SQLite.
//
// The database (nuvira.db in the data folder) is in WAL mode with
// synchronous=NORMAL: a commit is appended to the write-ahead log without
// waiting for the disk, which is flushed at each checkpoint instead. A commit
// therefore never waits for an fsync, so a busy disk (a build, a package
// install, a backup on the same machine) does not hold registrations up for
// seconds. The price: on a power cut or a crash of the operating system the
// last commits before it (device registrations, last-seen times, aliases,
// blocks, and the Pro modules' rows, which share this database) can be lost.
// Left to itself, on Linux, that is up to about 30 s of them when few are
// written (the kernel's write-back delay) and about a second under heavy load
// (checkpoints sync the log); so the server also flushes the log every 2 s
// when it changed (SyncWAL, NUVIRA_DB_SYNC), from a goroutine of its own that
// writers never wait for: at most about 2 s are lost (measured with kernel
// crashes, deploy/README.md). The database is never corrupted, and a crash of
// the server process alone loses nothing. See the SQLite documentation of
// PRAGMA synchronous ("WAL mode is always consistent with synchronous=NORMAL").
package store

import (
	"crypto/rand"
	"database/sql"
	"errors"
	"fmt"
	"math/big"
	"strings"
	"time"

	_ "modernc.org/sqlite"
)

// Device is a registered device: 9-digit ID bound to its Ed25519 public key.
type Device struct {
	ID        string
	PublicKey []byte
	Name      string
	OS        string
	CreatedAt time.Time
	LastSeen  time.Time
	// Alias is the readable name it chose (SetAlias); "" none.
	Alias string
}

type Store struct {
	db *sql.DB
	// path of the database file ("" from Wrap) and the log flusher (SyncWAL).
	path   string
	syncer *walSyncer
}

const schema = `
CREATE TABLE IF NOT EXISTS devices (
	id          TEXT PRIMARY KEY,
	public_key  BLOB NOT NULL UNIQUE,
	name        TEXT NOT NULL DEFAULT '',
	os          TEXT NOT NULL DEFAULT '',
	created_at  INTEGER NOT NULL,
	last_seen   INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS blocked (
	value       TEXT PRIMARY KEY,
	note        TEXT NOT NULL DEFAULT '',
	created_at  INTEGER NOT NULL
);`

// pragmas are applied to every connection the driver opens (see the package
// doc for synchronous=NORMAL).
const pragmas = "?_pragma=journal_mode(WAL)&_pragma=synchronous(NORMAL)&_pragma=busy_timeout(5000)&_pragma=foreign_keys(1)"

// Open opens (or creates) the database in the given file.
func Open(path string) (*Store, error) {
	db, err := sql.Open("sqlite", "file:"+path+pragmas)
	if err != nil {
		return nil, err
	}
	db.SetMaxOpenConns(1)
	if _, err := db.Exec(schema); err != nil {
		db.Close()
		return nil, fmt.Errorf("schema: %w", err)
	}
	if err := migrateAlias(db); err != nil {
		db.Close()
		return nil, fmt.Errorf("schema: %w", err)
	}
	if err := migrateBound(db); err != nil {
		db.Close()
		return nil, fmt.Errorf("schema: %w", err)
	}
	return &Store{db: db, path: path}, nil
}

// migrateAlias adds the devices' alias to databases of earlier versions.
func migrateAlias(db *sql.DB) error {
	var n int
	if err := db.QueryRow(`SELECT COUNT(*) FROM pragma_table_info('devices') WHERE name = 'alias'`).Scan(&n); err != nil {
		return err
	}
	if n == 0 {
		if _, err := db.Exec(`ALTER TABLE devices ADD COLUMN alias TEXT NOT NULL DEFAULT ''`); err != nil {
			return err
		}
	}
	_, err := db.Exec(`CREATE UNIQUE INDEX IF NOT EXISTS devices_alias ON devices(alias) WHERE alias <> ''`)
	return err
}

// migrateBound adds when a device first gave a proof bound to its connection
// (BoundSince) to databases of earlier versions.
func migrateBound(db *sql.DB) error {
	var n int
	if err := db.QueryRow(`SELECT COUNT(*) FROM pragma_table_info('devices') WHERE name = 'bound_since'`).Scan(&n); err != nil {
		return err
	}
	if n > 0 {
		return nil
	}
	_, err := db.Exec(`ALTER TABLE devices ADD COLUMN bound_since INTEGER NOT NULL DEFAULT 0`)
	return err
}

// BoundSince is when the device with this key first registered with a proof
// bound to its connection; the zero time: never, or no such device.
func (s *Store) BoundSince(publicKey []byte) (time.Time, error) {
	var since int64
	err := s.db.QueryRow(`SELECT bound_since FROM devices WHERE public_key = ?`, publicKey).Scan(&since)
	if errors.Is(err, sql.ErrNoRows) || (err == nil && since == 0) {
		return time.Time{}, nil
	} else if err != nil {
		return time.Time{}, err
	}
	return time.Unix(since, 0), nil
}

// SetBound records the first proof bound to its connection of a device.
func (s *Store) SetBound(publicKey []byte, now time.Time) error {
	since, err := s.BoundSince(publicKey)
	if err != nil || !since.IsZero() {
		return err
	}
	_, err = s.db.Exec(`UPDATE devices SET bound_since = ? WHERE public_key = ? AND bound_since = 0`, now.Unix(), publicKey)
	return err
}

// ErrAliasTaken: another device has the alias.
var ErrAliasTaken = errors.New("alias taken")

// ErrAliasInvalid: not a valid alias (see ValidAlias).
var ErrAliasInvalid = errors.New("alias not valid")

// NormalizeAlias is the alias as it is kept: trimmed, lower case.
func NormalizeAlias(alias string) string {
	return strings.ToLower(strings.TrimSpace(alias))
}

// ValidAlias: 3 to 32 of a-z, 0-9 and "-", at least one letter (so that it is never
// taken for an ID), no "-" at the ends. Empty is valid: no alias.
func ValidAlias(alias string) bool {
	if alias == "" {
		return true
	}
	if len(alias) < 3 || len(alias) > 32 || alias[0] == '-' || alias[len(alias)-1] == '-' {
		return false
	}
	letter := false
	for _, r := range alias {
		switch {
		case r >= 'a' && r <= 'z':
			letter = true
		case r >= '0' && r <= '9', r == '-':
		default:
			return false
		}
	}
	return letter
}

// SetAlias gives device id the alias (normalized; "" removes it). The device
// keeps its earlier alias when the new one is taken or not valid.
func (s *Store) SetAlias(id, alias string) (string, error) {
	alias = NormalizeAlias(alias)
	if !ValidAlias(alias) {
		return s.aliasOf(id), ErrAliasInvalid
	}
	if alias != "" {
		var other string
		err := s.db.QueryRow(`SELECT id FROM devices WHERE alias = ?`, alias).Scan(&other)
		if err == nil && other != id {
			return s.aliasOf(id), ErrAliasTaken
		}
		if err != nil && !errors.Is(err, sql.ErrNoRows) {
			return s.aliasOf(id), err
		}
	}
	if _, err := s.db.Exec(`UPDATE devices SET alias = ? WHERE id = ?`, alias, id); err != nil {
		if strings.Contains(err.Error(), "UNIQUE") {
			return s.aliasOf(id), ErrAliasTaken
		}
		return s.aliasOf(id), err
	}
	return alias, nil
}

func (s *Store) aliasOf(id string) string {
	var alias string
	_ = s.db.QueryRow(`SELECT alias FROM devices WHERE id = ?`, id).Scan(&alias)
	return alias
}

// ResolveTarget turns what a viewer typed into a device ID: digits (spaces and
// dashes ignored) are an ID; anything else an alias, "" when no device has it.
func (s *Store) ResolveTarget(target string) string {
	digits := strings.Map(func(r rune) rune {
		switch {
		case r >= '0' && r <= '9':
			return r
		case r == ' ' || r == '-' || r == '.':
			return -1
		}
		return 'x'
	}, strings.TrimSpace(target))
	if digits != "" && !strings.ContainsRune(digits, 'x') {
		return digits
	}
	var id string
	if err := s.db.QueryRow(`SELECT id FROM devices WHERE alias = ?`, NormalizeAlias(target)).Scan(&id); err != nil {
		return ""
	}
	return id
}

// Close stops the log flusher (SyncWAL) and closes the database.
func (s *Store) Close() error {
	if s.syncer != nil {
		s.syncer.halt()
	}
	return s.db.Close()
}

// Wrap uses a database already open with Open (maintenance commands get its *sql.DB).
func Wrap(db *sql.DB) *Store { return &Store{db: db} }

// DB exposes the database to the other stores of the same file (accounts and address book).
func (s *Store) DB() *sql.DB { return s.db }

// ErrNewDeviceRefused is returned by RegisterWith when allowNew refuses a new row.
var ErrNewDeviceRefused = errors.New("new device refused")

// Register returns the device with this key, creating it with a new ID the first
// time; it updates name, system and last access.
func (s *Store) Register(publicKey []byte, name, os string) (*Device, error) {
	return s.RegisterWith(publicKey, name, os, nil)
}

// RegisterWith is Register; when the key is new, allowNew (if not nil) is asked
// first, and ErrNewDeviceRefused returned if it says no (a budget of new rows).
func (s *Store) RegisterWith(publicKey []byte, name, os string, allowNew func() bool) (*Device, error) {
	now := time.Now()
	d := &Device{PublicKey: publicKey, Name: name, OS: os, LastSeen: now}
	// known finds the device of this key and updates it; false if there is none.
	known := func() (bool, error) {
		var created int64
		err := s.db.QueryRow(`SELECT id, created_at FROM devices WHERE public_key = ?`, publicKey).Scan(&d.ID, &created)
		if errors.Is(err, sql.ErrNoRows) {
			return false, nil
		} else if err != nil {
			return false, err
		}
		d.CreatedAt = time.Unix(created, 0)
		res, err := s.db.Exec(`UPDATE devices SET name = ?, os = ?, last_seen = ? WHERE id = ?`,
			name, os, now.Unix(), d.ID)
		if err != nil {
			return false, err
		}
		// Removed in between by PruneUnused: registered again as a new device.
		n, err := res.RowsAffected()
		return n == 1, err
	}
	found, err := known()
	if err != nil {
		return nil, err
	} else if found {
		return d, nil
	}
	if allowNew != nil && !allowNew() {
		return nil, ErrNewDeviceRefused
	}

	d.CreatedAt = now
	for range 20 {
		d.ID, err = newID()
		if err != nil {
			return nil, err
		}
		_, err = s.db.Exec(`INSERT INTO devices (id, public_key, name, os, created_at, last_seen)
			VALUES (?, ?, ?, ?, ?, ?)`, d.ID, publicKey, name, os, now.Unix(), now.Unix())
		if err == nil {
			return d, nil
		}
		// The same key registered at the same moment by another connection
		// (the SELECT above and this INSERT are two statements): its row wins.
		if found, e := known(); e != nil {
			return nil, e
		} else if found {
			return d, nil
		}
		// ID collision (very rare): another one is tried.
	}
	return nil, fmt.Errorf("no free ID: %w", err)
}

// ByID returns the device with this ID, or nil if it does not exist.
func (s *Store) ByID(id string) (*Device, error) {
	d := &Device{ID: id}
	var created, seen int64
	err := s.db.QueryRow(`SELECT public_key, name, os, created_at, last_seen, alias FROM devices WHERE id = ?`, id).
		Scan(&d.PublicKey, &d.Name, &d.OS, &created, &seen, &d.Alias)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	d.CreatedAt, d.LastSeen = time.Unix(created, 0), time.Unix(seen, 0)
	return d, nil
}

// lastSeenChunk is the most IDs per query of LastSeen (SQLite's limit on
// parameters is far higher; this keeps each query short).
const lastSeenChunk = 500

// LastSeen returns the last access (Unix seconds) of the devices among ids that
// exist, with one query per lastSeenChunk IDs instead of one per ID.
func (s *Store) LastSeen(ids []string) (map[string]int64, error) {
	seen := make(map[string]int64, len(ids))
	for len(ids) > 0 {
		chunk := ids[:min(len(ids), lastSeenChunk)]
		ids = ids[len(chunk):]
		args := make([]any, len(chunk))
		for i, id := range chunk {
			args[i] = id
		}
		rows, err := s.db.Query(`SELECT id, last_seen FROM devices WHERE id IN (?`+strings.Repeat(`,?`, len(chunk)-1)+`)`, args...)
		if err != nil {
			return nil, err
		}
		for rows.Next() {
			var id string
			var t int64
			if err := rows.Scan(&id, &t); err != nil {
				rows.Close()
				return nil, err
			}
			seen[id] = t
		}
		rows.Close()
		if err := rows.Err(); err != nil {
			return nil, err
		}
	}
	return seen, nil
}

// Touch updates the last access.
func (s *Store) Touch(id string) error {
	_, err := s.db.Exec(`UPDATE devices SET last_seen = ? WHERE id = ?`, time.Now().Unix(), id)
	return err
}

// TouchAll updates the last access of many devices, lastSeenChunk per query (the
// database has one connection: others get their turn in between).
func (s *Store) TouchAll(ids []string, now time.Time) error {
	for len(ids) > 0 {
		chunk := ids[:min(len(ids), lastSeenChunk)]
		ids = ids[len(chunk):]
		args := []any{now.Unix()}
		for _, id := range chunk {
			args = append(args, id)
		}
		if _, err := s.db.Exec(`UPDATE devices SET last_seen = ? WHERE id IN (?`+strings.Repeat(`,?`, len(chunk)-1)+`)`, args...); err != nil {
			return err
		}
	}
	return nil
}

// Columns of other tables (the modules') that hold device IDs: a device they
// mention is never pruned.
var deviceColumns = map[string]bool{"device_id": true, "agent_id": true, "viewer_id": true}

// PruneUnused looks at up to limit devices with an ID after `after` (in ID
// order) and removes those registered and never seen again:
// created before `before`, whose last access is within life of the
// registration, with no alias, not kept by keep (connected now: last access is
// written at the disconnection) and not mentioned by any other table of the
// database in a column device_id, agent_id or viewer_id (address books,
// history, inventory of the modules). It returns how many it removed and the
// ID to continue after ("" when there are no more).
func (s *Store) PruneUnused(before time.Time, life time.Duration, keep func(id string) bool, after string, limit int) (removed int, next string, err error) {
	const unused = `created_at < ? AND last_seen - created_at <= ? AND alias = ''`
	rows, err := s.db.Query(`SELECT id FROM devices WHERE id > ? AND `+unused+` ORDER BY id LIMIT ?`,
		after, before.Unix(), int64(life/time.Second), limit)
	if err != nil {
		return 0, "", err
	}
	var ids []string
	seen := 0
	for rows.Next() {
		var id string
		if err := rows.Scan(&id); err != nil {
			rows.Close()
			return 0, "", err
		}
		seen++
		next = id
		if keep == nil || !keep(id) {
			ids = append(ids, id)
		}
	}
	rows.Close()
	if err := rows.Err(); err != nil {
		return 0, "", err
	}
	if seen < limit {
		next = ""
	}
	if len(ids) == 0 {
		return 0, next, nil
	}
	refs, err := s.referencingColumns()
	if err != nil {
		return 0, "", err
	}
	candidates := map[string]bool{}
	for _, id := range ids {
		candidates[id] = true
	}
	for _, ref := range refs {
		mentioned, err := s.mentioned(ref[0], ref[1], ids)
		if err != nil {
			return 0, "", err
		}
		for _, id := range mentioned {
			delete(candidates, id)
		}
	}
	tx, err := s.db.Begin()
	if err != nil {
		return 0, "", err
	}
	defer tx.Rollback()
	for id := range candidates {
		// The conditions again: the device may have registered meanwhile.
		res, err := tx.Exec(`DELETE FROM devices WHERE id = ? AND `+unused, id, before.Unix(), int64(life/time.Second))
		if err != nil {
			return 0, "", err
		}
		n, _ := res.RowsAffected()
		removed += int(n)
	}
	return removed, next, tx.Commit()
}

// referencingColumns lists the (table, column) pairs that hold device IDs.
func (s *Store) referencingColumns() ([][2]string, error) {
	rows, err := s.db.Query(`SELECT m.name, p.name FROM sqlite_master m, pragma_table_info(m.name) p
		WHERE m.type = 'table' AND m.name <> 'devices'`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var refs [][2]string
	for rows.Next() {
		var table, column string
		if err := rows.Scan(&table, &column); err != nil {
			return nil, err
		}
		if deviceColumns[strings.ToLower(column)] {
			refs = append(refs, [2]string{table, column})
		}
	}
	return refs, rows.Err()
}

// mentioned returns which of ids appear in table.column.
func (s *Store) mentioned(table, column string, ids []string) ([]string, error) {
	quote := func(name string) string { return `"` + strings.ReplaceAll(name, `"`, `""`) + `"` }
	args := make([]any, len(ids))
	for i, id := range ids {
		args[i] = id
	}
	q := `SELECT DISTINCT ` + quote(column) + ` FROM ` + quote(table) + ` WHERE ` + quote(column) +
		` IN (?` + strings.Repeat(`,?`, len(ids)-1) + `)`
	rows, err := s.db.Query(q, args...)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []string
	for rows.Next() {
		var id string
		if err := rows.Scan(&id); err != nil {
			return nil, err
		}
		out = append(out, id)
	}
	return out, rows.Err()
}

// Block is a blocked device ID, address or network (see the signal package).
type Block struct {
	Value     string
	Note      string
	CreatedAt time.Time
}

// SetBlock adds (or updates the note of) a block.
func (s *Store) SetBlock(value, note string) error {
	_, err := s.db.Exec(`INSERT INTO blocked (value, note, created_at) VALUES (?, ?, ?)
		ON CONFLICT(value) DO UPDATE SET note = excluded.note`, value, note, time.Now().Unix())
	return err
}

// RemoveBlock deletes a block; false if there was none.
func (s *Store) RemoveBlock(value string) (bool, error) {
	res, err := s.db.Exec(`DELETE FROM blocked WHERE value = ?`, value)
	if err != nil {
		return false, err
	}
	n, err := res.RowsAffected()
	return n > 0, err
}

// Blocks lists the blocks, oldest first.
func (s *Store) Blocks() ([]Block, error) {
	rows, err := s.db.Query(`SELECT value, note, created_at FROM blocked ORDER BY created_at, value`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var list []Block
	for rows.Next() {
		var b Block
		var created int64
		if err := rows.Scan(&b.Value, &b.Note, &created); err != nil {
			return nil, err
		}
		b.CreatedAt = time.Unix(created, 0)
		list = append(list, b)
	}
	return list, rows.Err()
}

// newID generates a 9-digit ID not starting with 0 (easier to dictate).
func newID() (string, error) {
	n, err := rand.Int(rand.Reader, big.NewInt(900_000_000))
	if err != nil {
		return "", err
	}
	return fmt.Sprintf("%09d", n.Int64()+100_000_000), nil
}
