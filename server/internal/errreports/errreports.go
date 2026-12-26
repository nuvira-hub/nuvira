// Package errreports keeps the error reports (crash reports) the devices send
// when error reports are on for them (nuvira-pro docs/internal/55-error-reports.md):
// one row per device and report in the table error_reports of the server's
// database, for its administrator. The client filters them before sending (no
// user or computer names, paths of the user's folders, addresses or IDs); the
// server keeps them for a number of days (NUVIRA_ERROR_REPORTS_DAYS, 90 by
// default; 0 keeps none and the feature is not announced). The open server has
// no page for them: NuviraHub Pro's console and REST API show them.
package errreports

import (
	"database/sql"
	"errors"
	"fmt"
	"strconv"
	"strings"
	"sync"
	"time"
	"unicode/utf8"

	"github.com/nuvira-hub/nuvira/server/internal/pb"
)

// Feature is announced in Registered.features while reports are kept.
const Feature = "error_reports"

// DefaultDays is how long a report is kept without NUVIRA_ERROR_REPORTS_DAYS.
const DefaultDays = 90

// EnvVar sets the days (0: none kept).
const EnvVar = "NUVIRA_ERROR_REPORTS_DAYS"

// Limits per device: a crashing loop must not fill the database.
const (
	// MaxPerDevice reports are kept per device (the oldest go first).
	MaxPerDevice = 100
	// MaxPerDay new reports are accepted per device in 24 hours.
	MaxPerDay = 50
	// MaxText is the longest text kept (the client sends at most 48 KB).
	MaxText = 64 << 10
)

// DefaultMaxMB is how much all the reports together may take without
// NUVIRA_ERROR_REPORTS_MAX_MB: thousands of reports, and never a full disk.
const DefaultMaxMB = 100

// MaxMBEnvVar sets how many MB (2^20 bytes) of reports are kept.
const MaxMBEnvVar = "NUVIRA_ERROR_REPORTS_MAX_MB"

// ErrLimit: the device sent too many reports today; the report is dropped.
var ErrLimit = errors.New("too many error reports from this device today")

// ErrInvalid: not a report (no id, or an id that is not short text).
var ErrInvalid = errors.New("invalid error report")

const schema = `
CREATE TABLE IF NOT EXISTS error_reports (
	device_id  TEXT NOT NULL,
	report_id  TEXT NOT NULL,
	received   INTEGER NOT NULL,
	time       INTEGER NOT NULL DEFAULT 0,
	component  TEXT NOT NULL DEFAULT '',
	version    TEXT NOT NULL DEFAULT '',
	os         TEXT NOT NULL DEFAULT '',
	message    TEXT NOT NULL DEFAULT '',
	location   TEXT NOT NULL DEFAULT '',
	text       TEXT NOT NULL DEFAULT '',
	PRIMARY KEY (device_id, report_id)
);
CREATE INDEX IF NOT EXISTS error_reports_received ON error_reports(received);`

// Report is one kept report (times in Unix seconds, as the REST API's).
type Report struct {
	DeviceID  string `json:"device_id"`
	ID        string `json:"id"`
	Received  int64  `json:"received"`
	Time      int64  `json:"time"`
	Component string `json:"component"`
	Version   string `json:"version"`
	OS        string `json:"os"`
	Message   string `json:"message"`
	Location  string `json:"location"`
	// Text is the whole report (backtrace, log lines); empty in lists.
	Text string `json:"text,omitempty"`
}

// Store reads and writes the table.
type Store struct {
	db   *sql.DB
	days int
	// Most bytes kept, all reports together.
	maxBytes int64

	mu sync.Mutex
	// Bytes kept, at most (others delete reports from the same table): -1 not
	// measured yet. Measured again before anything is removed for it.
	total int64
}

// rowSize is about what a report takes in the database.
const rowSize = `octet_length(text) + octet_length(message) + octet_length(location) + 300`

// Open creates the table if needed. days: how long reports are kept (0: none).
func Open(db *sql.DB, days int) (*Store, error) {
	if _, err := db.Exec(schema); err != nil {
		return nil, fmt.Errorf("error reports: %w", err)
	}
	return &Store{db: db, days: days, maxBytes: DefaultMaxMB << 20, total: -1}, nil
}

// Days is how long reports are kept (0: none).
func (s *Store) Days() int { return s.days }

// SetMaxMB sets the most all the reports together may take, before use.
func (s *Store) SetMaxMB(mb int) { s.maxBytes = int64(mb) << 20 }

// Enabled says whether reports are kept (and the feature announced).
func (s *Store) Enabled() bool { return s != nil && s.days > 0 }

// DaysFromEnv reads NUVIRA_ERROR_REPORTS_DAYS: "" the default, else a whole
// number of days from 0 (none kept) to 3650.
func DaysFromEnv(value string) (int, error) {
	v := strings.TrimSpace(value)
	if v == "" {
		return DefaultDays, nil
	}
	n, err := strconv.Atoi(v)
	if err != nil || n < 0 || n > 3650 {
		return 0, fmt.Errorf("%s %q: a number of days from 0 (none kept) to 3650", EnvVar, value)
	}
	return n, nil
}

// MaxMBFromEnv reads NUVIRA_ERROR_REPORTS_MAX_MB: "" the default, else a whole
// number of MB from 1 to 100000.
func MaxMBFromEnv(value string) (int, error) {
	v := strings.TrimSpace(value)
	if v == "" {
		return DefaultMaxMB, nil
	}
	n, err := strconv.Atoi(v)
	if err != nil || n < 1 || n > 100000 {
		return 0, fmt.Errorf("%s %q: a number of MB from 1 to 100000", MaxMBEnvVar, value)
	}
	return n, nil
}

func clip(s string, max int) string {
	if len(s) <= max {
		return s
	}
	s = s[:max]
	for !utf8.ValidString(s) && len(s) > 0 {
		s = s[:len(s)-1]
	}
	return s
}

func validID(id string) bool {
	if id == "" || len(id) > 64 {
		return false
	}
	for _, c := range id {
		if !(c >= '0' && c <= '9' || c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c == '-' || c == '_') {
			return false
		}
	}
	return true
}

// Add keeps a device's report; added is false when it was already there (sent
// again: the client did not get the answer). ErrLimit past MaxPerDay a day.
// Past the most kept in all, the oldest of every device go.
func (s *Store) Add(deviceID string, r *pb.ErrorReport, now time.Time) (added bool, err error) {
	if !s.Enabled() {
		return false, nil
	}
	if r == nil || !validID(r.GetId()) {
		return false, ErrInvalid
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	var exists int
	if err := s.db.QueryRow(`SELECT COUNT(*) FROM error_reports WHERE device_id = ? AND report_id = ?`,
		deviceID, r.GetId()).Scan(&exists); err != nil {
		return false, err
	}
	if exists > 0 {
		return false, nil
	}
	var today int
	if err := s.db.QueryRow(`SELECT COUNT(*) FROM error_reports WHERE device_id = ? AND received > ?`,
		deviceID, now.Add(-24*time.Hour).Unix()).Scan(&today); err != nil {
		return false, err
	}
	if today >= MaxPerDay {
		return false, ErrLimit
	}
	tx, err := s.db.Begin()
	if err != nil {
		return false, err
	}
	defer tx.Rollback()
	if _, err := tx.Exec(`INSERT OR IGNORE INTO error_reports (device_id, report_id, received, time, component, version, os, message, location, text)
		VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
		deviceID, r.GetId(), now.Unix(), r.GetTime(), clip(r.GetComponent(), 32), clip(r.GetVersion(), 32),
		clip(r.GetOs(), 200), clip(r.GetMessage(), 2000), clip(r.GetLocation(), 500), clip(r.GetText(), MaxText)); err != nil {
		return false, err
	}
	// The oldest beyond MaxPerDevice go.
	if _, err := tx.Exec(`DELETE FROM error_reports WHERE device_id = ? AND report_id NOT IN
		(SELECT report_id FROM error_reports WHERE device_id = ? ORDER BY received DESC, report_id LIMIT ?)`,
		deviceID, deviceID, MaxPerDevice); err != nil {
		return false, err
	}
	if s.total >= 0 {
		s.total += int64(min(len(r.GetText()), MaxText) + min(len(r.GetMessage()), 2000) + min(len(r.GetLocation()), 500) + 300)
	}
	if err := s.makeRoom(tx); err != nil {
		return false, err
	}
	if err := tx.Commit(); err != nil {
		s.total = -1
		return false, err
	}
	return true, nil
}

// makeRoom removes the oldest reports when all together take more than
// maxBytes, down to nine tenths of it: so that it is not done for every report
// (s.mu held).
func (s *Store) makeRoom(tx *sql.Tx) error {
	if s.total >= 0 && s.total <= s.maxBytes {
		return nil
	}
	s.total = -1 // measured again next time if anything fails
	var total int64
	if err := tx.QueryRow(`SELECT COALESCE(SUM(` + rowSize + `), 0) FROM error_reports`).Scan(&total); err != nil {
		return err
	}
	if total > s.maxBytes {
		// The last of the oldest to go.
		var received, row int64
		rows, err := tx.Query(`SELECT received, rowid, ` + rowSize + ` FROM error_reports ORDER BY received, rowid`)
		if err != nil {
			return err
		}
		for total > s.maxBytes/10*9 && rows.Next() {
			var size int64
			if err := rows.Scan(&received, &row, &size); err != nil {
				rows.Close()
				return err
			}
			total -= size
		}
		rows.Close()
		if err := rows.Err(); err != nil {
			return err
		}
		if _, err := tx.Exec(`DELETE FROM error_reports WHERE received < ? OR (received = ? AND rowid <= ?)`,
			received, received, row); err != nil {
			return err
		}
	}
	s.total = total
	return nil
}

// Prune removes the reports received more than the days ago; returns how many.
func (s *Store) Prune(now time.Time) (int, error) {
	if s == nil {
		return 0, nil
	}
	if s.days <= 0 {
		// None kept: none left over from an earlier setting either.
		res, err := s.db.Exec(`DELETE FROM error_reports`)
		if err != nil {
			return 0, err
		}
		n, _ := res.RowsAffected()
		return int(n), nil
	}
	res, err := s.db.Exec(`DELETE FROM error_reports WHERE received < ?`, now.AddDate(0, 0, -s.days).Unix())
	if err != nil {
		return 0, err
	}
	n, _ := res.RowsAffected()
	return int(n), nil
}

const columns = `device_id, report_id, received, time, component, version, os, message, location`

func scan(rows interface{ Scan(...any) error }, withText bool) (Report, error) {
	var r Report
	dest := []any{&r.DeviceID, &r.ID, &r.Received, &r.Time, &r.Component, &r.Version, &r.OS, &r.Message, &r.Location}
	if withText {
		dest = append(dest, &r.Text)
	}
	err := rows.Scan(dest...)
	return r, err
}

// List returns the reports, newest first, without their text: of one device,
// or of all ("" deviceID). At most limit (0: 500).
func (s *Store) List(deviceID string, limit int) ([]Report, error) {
	if limit <= 0 || limit > 500 {
		limit = 500
	}
	q := `SELECT ` + columns + ` FROM error_reports`
	args := []any{}
	if deviceID != "" {
		q += ` WHERE device_id = ?`
		args = append(args, deviceID)
	}
	q += ` ORDER BY received DESC, report_id LIMIT ?`
	args = append(args, limit)
	rows, err := s.db.Query(q, args...)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := []Report{}
	for rows.Next() {
		r, err := scan(rows, false)
		if err != nil {
			return nil, err
		}
		out = append(out, r)
	}
	return out, rows.Err()
}

// Get returns one report with its text; nil if there is none.
func (s *Store) Get(deviceID, id string) (*Report, error) {
	row := s.db.QueryRow(`SELECT `+columns+`, text FROM error_reports WHERE device_id = ? AND report_id = ?`, deviceID, id)
	r, err := scan(row, true)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	return &r, nil
}

// Delete removes one report (id) or all of a device's ("" id); how many went.
func (s *Store) Delete(deviceID, id string) (int, error) {
	q, args := `DELETE FROM error_reports WHERE device_id = ?`, []any{deviceID}
	if id != "" {
		q += ` AND report_id = ?`
		args = append(args, id)
	}
	res, err := s.db.Exec(q, args...)
	if err != nil {
		return 0, err
	}
	n, _ := res.RowsAffected()
	return int(n), nil
}

// Device is a device with reports.
type Device struct {
	DeviceID string `json:"device_id"`
	Count    int    `json:"count"`
	// Last is the newest report received (Unix seconds).
	Last int64 `json:"last"`
}

// Devices lists the devices with reports, the most recent first.
func (s *Store) Devices() ([]Device, error) {
	rows, err := s.db.Query(`SELECT device_id, COUNT(*), MAX(received) FROM error_reports GROUP BY device_id ORDER BY MAX(received) DESC`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := []Device{}
	for rows.Next() {
		var d Device
		if err := rows.Scan(&d.DeviceID, &d.Count, &d.Last); err != nil {
			return nil, err
		}
		out = append(out, d)
	}
	return out, rows.Err()
}
