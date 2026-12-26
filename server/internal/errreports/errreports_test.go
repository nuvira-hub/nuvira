package errreports

import (
	"database/sql"
	"errors"
	"fmt"
	"path/filepath"
	"strings"
	"testing"
	"time"

	_ "modernc.org/sqlite"

	"github.com/nuvira-hub/nuvira/server/internal/pb"
)

func open(t testing.TB, days int) *Store {
	t.Helper()
	db, err := sql.Open("sqlite", "file:"+filepath.Join(t.TempDir(), "t.db"))
	if err != nil {
		t.Fatal(err)
	}
	db.SetMaxOpenConns(1)
	t.Cleanup(func() { db.Close() })
	s, err := Open(db, days)
	if err != nil {
		t.Fatal(err)
	}
	return s
}

func report(id string) *pb.ErrorReport {
	return &pb.ErrorReport{Id: id, Component: "viewer", Version: "0.99.9", Os: "Windows 10.0.26300 x86_64",
		Time: 1796379330, Message: "index out of bounds", Location: "client/viewer/src/cpu.rs:173:30",
		Text: "NuviraHub crash report\nbacktrace:\n  0: main"}
}

func TestDays(t *testing.T) {
	for v, want := range map[string]int{"": 90, " 30 ": 30, "0": 0, "3650": 3650} {
		if got, err := DaysFromEnv(v); err != nil || got != want {
			t.Errorf("%q: %d %v", v, got, err)
		}
	}
	for _, v := range []string{"-1", "x", "3651", "1.5"} {
		if _, err := DaysFromEnv(v); err == nil {
			t.Errorf("%q accepted", v)
		}
	}
}

func TestKeptOncePerDeviceAndListed(t *testing.T) {
	s := open(t, 90)
	now := time.Unix(1796379400, 0)
	if added, err := s.Add("111222333", report("a1"), now); err != nil || !added {
		t.Fatal(added, err)
	}
	// Sent again (the answer was lost): kept once.
	if added, err := s.Add("111222333", report("a1"), now); err != nil || added {
		t.Fatal(added, err)
	}
	// The same id from another device is another report.
	if added, err := s.Add("444555666", report("a1"), now.Add(time.Second)); err != nil || !added {
		t.Fatal(added, err)
	}
	if _, err := s.Add("111222333", &pb.ErrorReport{}, now); !errors.Is(err, ErrInvalid) {
		t.Fatal(err)
	}
	if _, err := s.Add("111222333", report("a b"), now); !errors.Is(err, ErrInvalid) {
		t.Fatal(err)
	}
	all, err := s.List("", 0)
	if err != nil || len(all) != 2 || all[0].DeviceID != "444555666" || all[0].Text != "" {
		t.Fatalf("%+v %v", all, err)
	}
	one, err := s.List("111222333", 0)
	if err != nil || len(one) != 1 || one[0].Component != "viewer" || one[0].Time != 1796379330 || one[0].Received != now.Unix() {
		t.Fatalf("%+v %v", one, err)
	}
	r, err := s.Get("111222333", "a1")
	if err != nil || r == nil || !strings.Contains(r.Text, "backtrace") || r.Location != "client/viewer/src/cpu.rs:173:30" {
		t.Fatalf("%+v %v", r, err)
	}
	if r, err := s.Get("111222333", "zz"); err != nil || r != nil {
		t.Fatal(r, err)
	}
	devices, err := s.Devices()
	if err != nil || len(devices) != 2 || devices[0].DeviceID != "444555666" || devices[1].Count != 1 {
		t.Fatalf("%+v %v", devices, err)
	}
	if n, err := s.Delete("111222333", "a1"); err != nil || n != 1 {
		t.Fatal(n, err)
	}
	if n, err := s.Delete("444555666", ""); err != nil || n != 1 {
		t.Fatal(n, err)
	}
	if all, _ := s.List("", 0); len(all) != 0 {
		t.Fatal(all)
	}
}

func TestLimitsPerDevice(t *testing.T) {
	s := open(t, 90)
	start := time.Unix(1796379400, 0)
	// One day: MaxPerDay, then refused.
	for i := range MaxPerDay {
		if _, err := s.Add("111222333", report(fmt.Sprintf("d%d", i)), start.Add(time.Duration(i)*time.Second)); err != nil {
			t.Fatal(i, err)
		}
	}
	if _, err := s.Add("111222333", report("over"), start.Add(time.Hour)); !errors.Is(err, ErrLimit) {
		t.Fatal(err)
	}
	// Other days: kept, but never more than MaxPerDevice in all.
	for i := range MaxPerDevice {
		at := start.Add(time.Duration(i+1) * 25 * time.Hour)
		if _, err := s.Add("111222333", report(fmt.Sprintf("e%d", i)), at); err != nil {
			t.Fatal(i, err)
		}
	}
	all, _ := s.List("111222333", 0)
	if len(all) != MaxPerDevice || all[len(all)-1].ID != "e0" {
		t.Fatalf("%d, oldest %s", len(all), all[len(all)-1].ID)
	}
	// The text is clipped.
	big := report("big")
	big.Text = strings.Repeat("é", MaxText)
	if _, err := s.Add("777888999", big, start); err != nil {
		t.Fatal(err)
	}
	r, _ := s.Get("777888999", "big")
	if len(r.Text) > MaxText || !strings.HasPrefix(r.Text, "éé") {
		t.Fatal(len(r.Text))
	}
}

func TestRetention(t *testing.T) {
	s := open(t, 90)
	now := time.Unix(1796379400, 0)
	_, _ = s.Add("111222333", report("old"), now.AddDate(0, 0, -91))
	_, _ = s.Add("111222333", report("new"), now.AddDate(0, 0, -89))
	if n, err := s.Prune(now); err != nil || n != 1 {
		t.Fatal(n, err)
	}
	if all, _ := s.List("", 0); len(all) != 1 || all[0].ID != "new" {
		t.Fatal(all)
	}
	// None kept: nothing added, and what an earlier setting kept goes.
	off := &Store{db: s.db, days: 0}
	if off.Enabled() {
		t.Fatal("enabled with 0 days")
	}
	if added, err := off.Add("111222333", report("x"), now); added || err != nil {
		t.Fatal(added, err)
	}
	if n, err := off.Prune(now); err != nil || n != 1 {
		t.Fatal(n, err)
	}
	var nilStore *Store
	if nilStore.Enabled() {
		t.Fatal("nil enabled")
	}
	if n, err := nilStore.Prune(now); n != 0 || err != nil {
		t.Fatal(n, err)
	}
}

func TestMaxMB(t *testing.T) {
	for v, want := range map[string]int{"": DefaultMaxMB, " 5 ": 5, "100000": 100000} {
		if got, err := MaxMBFromEnv(v); err != nil || got != want {
			t.Errorf("%q: %d %v", v, got, err)
		}
	}
	for _, v := range []string{"0", "-1", "x", "100001"} {
		if _, err := MaxMBFromEnv(v); err == nil {
			t.Errorf("%q accepted", v)
		}
	}
}

// All the reports together stay below the most kept, whoever sends them; the
// oldest go, a new one is always kept.
func TestTotalSize(t *testing.T) {
	s := open(t, 90)
	s.SetMaxMB(1)
	now := time.Unix(1796379400, 0)
	stored := func() (n, bytes int64) {
		t.Helper()
		if err := s.db.QueryRow(`SELECT COUNT(*), SUM(length(CAST(text AS BLOB))) FROM error_reports`).Scan(&n, &bytes); err != nil {
			t.Fatal(err)
		}
		return
	}
	for i := range 60 { // 3.75 MB from as many devices
		r := report(fmt.Sprintf("r%d", i))
		r.Text = strings.Repeat("x", MaxText)
		if added, err := s.Add(fmt.Sprintf("%09d", 100000000+i), r, now.Add(time.Duration(i)*time.Second)); err != nil || !added {
			t.Fatal(i, added, err)
		}
		if _, bytes := stored(); bytes > 1<<20 {
			t.Fatalf("%d bytes kept after report %d", bytes, i+1)
		}
	}
	n, _ := stored()
	if n < 13 || n > 16 {
		t.Fatalf("%d reports kept", n)
	}
	list, err := s.List("", 0)
	if err != nil || list[0].ID != "r59" || list[len(list)-1].ID != fmt.Sprintf("r%d", 60-n) {
		t.Fatalf("kept %v ... %v %v", list[0], list[len(list)-1], err)
	}
	// Reports deleted by others (Pro's console) make room.
	if _, err := s.db.Exec(`DELETE FROM error_reports WHERE report_id <> 'r59'`); err != nil {
		t.Fatal(err)
	}
	for i := range 10 {
		r := report(fmt.Sprintf("s%d", i))
		r.Text = strings.Repeat("x", MaxText)
		if _, err := s.Add("222222222", r, now.Add(time.Hour)); err != nil {
			t.Fatal(err)
		}
	}
	if n, _ := stored(); n != 11 {
		t.Fatalf("%d reports kept, want 11: removed although there was room", n)
	}
}
