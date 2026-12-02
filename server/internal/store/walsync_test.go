package store

import (
	"bytes"
	"fmt"
	"path/filepath"
	"sync"
	"testing"
	"time"
)

func waitFor(t *testing.T, what string, cond func() bool) {
	t.Helper()
	deadline := time.Now().Add(5 * time.Second)
	for !cond() {
		if time.Now().After(deadline) {
			t.Fatal("timed out waiting for " + what)
		}
		time.Sleep(5 * time.Millisecond)
	}
}

// The flusher runs while something is written, and stops flushing when nothing is.
func TestSyncWALFlushesOnlyAfterWrites(t *testing.T) {
	s, err := Open(filepath.Join(t.TempDir(), "nuvira.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	s.SyncWAL(20*time.Millisecond, nil)
	w := s.syncer
	if w == nil {
		t.Fatal("not started")
	}
	if _, err := s.Register(bytes.Repeat([]byte{1}, 32), "pc", "linux"); err != nil {
		t.Fatal(err)
	}
	waitFor(t, "a flush", func() bool { return w.syncs.Load() > 0 })

	// Quiet: after the slack for coarse file times, no more flushes.
	time.Sleep(changeSlack + 300*time.Millisecond)
	idle := w.syncs.Load()
	time.Sleep(300 * time.Millisecond) // ~15 ticks
	if n := w.syncs.Load(); n != idle {
		t.Fatalf("%d flushes with nothing written", n-idle)
	}

	// A write by another user of the same database (a Pro module) counts too.
	if _, err := s.DB().Exec(`INSERT INTO blocked (value, created_at) VALUES ('1.2.3.4', 0)`); err != nil {
		t.Fatal(err)
	}
	waitFor(t, "a flush after a write", func() bool { return w.syncs.Load() > idle })
}

// Close stops the goroutine (also while writers and flushes run together: go test -race).
func TestSyncWALStopsOnClose(t *testing.T) {
	s, err := Open(filepath.Join(t.TempDir(), "nuvira.db"))
	if err != nil {
		t.Fatal(err)
	}
	s.SyncWAL(time.Millisecond, nil)
	s.SyncWAL(time.Millisecond, nil) // a second call does not start another
	w := s.syncer
	var wg sync.WaitGroup
	for g := range 4 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for i := range 50 {
				if _, err := s.Register([]byte(fmt.Sprintf("%02d-%029d", g, i)), "pc", "linux"); err != nil {
					t.Error(err)
					return
				}
			}
		}()
	}
	wg.Wait()
	waitFor(t, "a flush", func() bool { return w.syncs.Load() > 0 })
	closed := make(chan error, 1)
	go func() { closed <- s.Close() }()
	select {
	case err := <-closed:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("Close hangs")
	}
	select {
	case <-w.done:
	default:
		t.Fatal("the flusher still runs after Close")
	}
	n := w.syncs.Load()
	time.Sleep(50 * time.Millisecond)
	if w.syncs.Load() != n {
		t.Fatal("flushes after Close")
	}
}

func TestSyncWALOff(t *testing.T) {
	s, err := Open(filepath.Join(t.TempDir(), "nuvira.db"))
	if err != nil {
		t.Fatal(err)
	}
	s.SyncWAL(0, nil)
	if s.syncer != nil {
		t.Fatal("0 must not start it")
	}
	// Wrap (maintenance commands) knows no file: never started.
	wrapped := Wrap(s.DB())
	wrapped.SyncWAL(time.Second, nil)
	if wrapped.syncer != nil {
		t.Fatal("started without a file")
	}
	if err := s.Close(); err != nil {
		t.Fatal(err)
	}
}

// A log that cannot be flushed (here: gone) is not an error for the writers,
// and nothing to flush is no flush.
func TestSyncWALNoFile(t *testing.T) {
	w := &walSyncer{path: filepath.Join(t.TempDir(), "missing.db-wal")}
	w.tick()
	if w.syncs.Load() != 0 || w.failing {
		t.Fatal("a missing log is nothing to do")
	}
}
