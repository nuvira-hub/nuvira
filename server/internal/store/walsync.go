package store

import (
	"errors"
	"io/fs"
	"log/slog"
	"os"
	"sync"
	"sync/atomic"
	"time"
)

// DefaultSyncInterval is how often SyncWAL writes the log to the disk when
// something changed (NUVIRA_DB_SYNC of the server).
const DefaultSyncInterval = 2 * time.Second

// walSyncer flushes the database's write-ahead log (nuvira.db-wal) to stable
// storage every interval, when it changed since the last flush.
//
// It fsyncs the file itself, through a descriptor of its own, instead of
// asking SQLite for a checkpoint (PRAGMA wal_checkpoint(PASSIVE) also syncs the
// log first, but: it runs on the store's only connection, so every write
// would wait for its fsync and page copying on a busy disk; and once it has
// copied everything back, the next commit starts the log over and syncs its
// header itself, again a wait for the disk on the writer's path). fsync works
// on the file, whichever descriptor it comes through, and takes none of
// SQLite's locks: writers go on appending meanwhile. It can never damage the
// database: a crash may leave any part of the log's pages written or not
// (that is what synchronous=NORMAL already accepts), and SQLite's recovery
// keeps only the frames whose checksums chain up to a commit; the flush only
// makes more of them reach the disk.
type walSyncer struct {
	path  string
	log   *slog.Logger
	stop  chan struct{}
	done  chan struct{}
	once  sync.Once
	syncs atomic.Int64 // fsyncs done (tests)

	// What the log looked like at the last flush: no change, no flush.
	lastSize int64
	lastMod  time.Time
	lastSync time.Time
	failing  bool
}

// SyncWAL starts flushing the write-ahead log to the disk every interval,
// when anything was written since the last flush (by this store or by the
// modules sharing its database), so that a crash of the operating system or
// a power cut loses at most about that interval of changes; 0 or less: never
// (the system writes the log back by itself, on Linux within about 30 s).
// Close stops it. Call it at most once, after Open.
func (s *Store) SyncWAL(every time.Duration, log *slog.Logger) {
	if every <= 0 || s.path == "" || s.syncer != nil {
		return
	}
	if log == nil {
		log = slog.New(slog.DiscardHandler)
	}
	w := &walSyncer{path: s.path + "-wal", log: log, stop: make(chan struct{}), done: make(chan struct{})}
	s.syncer = w
	go w.run(every)
}

func (w *walSyncer) run(every time.Duration) {
	defer close(w.done)
	t := time.NewTicker(every)
	defer t.Stop()
	for {
		select {
		case <-w.stop:
			return
		case <-t.C:
			w.tick()
		}
	}
}

// changeSlack covers file systems whose modification times are coarse (a
// write in the same second as the last flush, same size, still counts).
const changeSlack = time.Second

func (w *walSyncer) tick() {
	st, err := os.Stat(w.path)
	if errors.Is(err, fs.ErrNotExist) {
		return // nothing written yet
	}
	if err == nil && st.Size() == w.lastSize && st.ModTime().Equal(w.lastMod) &&
		st.ModTime().Before(w.lastSync.Add(-changeSlack)) {
		return // nothing written since the last flush
	}
	start := time.Now()
	if err == nil {
		err = fsyncFile(w.path)
	}
	if err != nil {
		if !w.failing {
			w.log.Warn("database: could not write the log to the disk; a crash of the system may lose more of the last changes",
				"file", w.path, "err", err)
			w.failing = true
		}
		return
	}
	if w.failing {
		w.log.Info("database: the log is written to the disk again", "file", w.path)
		w.failing = false
	}
	w.syncs.Add(1)
	// The stat before the flush: a write during it changes the time or size,
	// so the next tick flushes again.
	w.lastSize, w.lastMod, w.lastSync = st.Size(), st.ModTime(), start
	if d := time.Since(start); d > 5*time.Second {
		w.log.Info("database: writing the log to the disk was slow (busy disk); writes were not held up",
			"took", d.Round(time.Millisecond))
	}
}

// fsyncFile flushes a file that another descriptor writes. Read-write: on
// Windows FlushFileBuffers needs write access (nothing is written). Never
// creates it.
func fsyncFile(path string) error {
	f, err := os.OpenFile(path, os.O_RDWR, 0)
	if err != nil {
		return err
	}
	serr := f.Sync()
	cerr := f.Close()
	if serr != nil {
		return serr
	}
	return cerr
}

// halt stops the flushes and waits for one in progress.
func (w *walSyncer) halt() {
	w.once.Do(func() { close(w.stop) })
	<-w.done
}
