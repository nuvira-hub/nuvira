package signal

import (
	"bufio"
	"crypto/ed25519"
	"crypto/rand"
	"errors"
	"net/http"
	"testing"
	"time"

	"github.com/quic-go/quic-go"
	"google.golang.org/protobuf/encoding/protodelim"

	"github.com/nuvira-hub/nuvira/server/internal/ext"
	"github.com/nuvira-hub/nuvira/server/internal/pb"
)

// failDesk accepts kind "fail" uploads into a sink whose writes fail after
// the first 64 KiB, like a file on a disk that has just filled up.
type failDesk struct{ finished chan bool }

func (d *failDesk) Features() []string                                          { return nil }
func (d *failDesk) Policy() (*pb.Policy, error)                                 { return nil, nil }
func (d *failDesk) Routes(*http.ServeMux)                                       {}
func (d *failDesk) Api(ext.Conn, *pb.ApiRequest, *pb.ApiResponse) (bool, error) { return false, nil }
func (d *failDesk) Upload(_ string, up *pb.Upload) (ext.UploadSink, error) {
	if up.Kind != "fail" {
		return nil, ext.ErrNotAvailable
	}
	return &failSink{desk: d}, nil
}

type failSink struct {
	desk    *failDesk
	written int
}

func (s *failSink) Offset() uint64 { return 0 }
func (s *failSink) Write(p []byte) (int, error) {
	if s.written >= 64<<10 {
		return 0, errors.New("no space left on device")
	}
	s.written += len(p)
	return len(p), nil
}
func (s *failSink) Finish(complete bool) error { s.desk.finished <- complete; return nil }

// TestUploadSinkErrorStopsTheDevice: when the sink fails in the middle of an
// upload the server stops reading and tells the device so (STOP_SENDING and
// UploadResult): a device still sending gets an error instead of waiting
// forever on the stream's flow control (found with a real full disk).
func TestUploadSinkErrorStopsTheDevice(t *testing.T) {
	desk := &failDesk{finished: make(chan bool, 1)}
	ts := startServer(t, desk)
	_, key, _ := ed25519.GenerateKey(rand.Reader)
	c := ts.dial(t)
	defer c.conn.CloseWithError(0, "")
	if err := c.register(key, "uploader", false); err != nil {
		t.Fatalf("register: %v", err)
	}
	st, err := c.conn.OpenStreamSync(t.Context())
	if err != nil {
		t.Fatal(err)
	}
	const size = 64 << 20
	if _, err := protodelim.MarshalTo(st, &pb.Upload{Kind: "fail", Name: "f", Size: size}); err != nil {
		t.Fatal(err)
	}
	r := bufio.NewReader(st)
	_ = st.SetReadDeadline(time.Now().Add(5 * time.Second))
	if err := (protodelim.UnmarshalOptions{MaxSize: maxMessage}).UnmarshalFrom(r, &pb.UploadReady{}); err != nil {
		t.Fatalf("UploadReady: %v", err)
	}
	wrote := make(chan error, 1)
	go func() {
		buf := make([]byte, 256<<10)
		for sent := 0; sent < size; sent += len(buf) {
			if _, err := st.Write(buf); err != nil {
				wrote <- err
				return
			}
		}
		wrote <- nil
	}()
	select {
	case complete := <-desk.finished:
		if complete {
			t.Fatal("finished as complete")
		}
	case <-time.After(10 * time.Second):
		t.Fatal("the sink was never finished")
	}
	select {
	case err := <-wrote:
		if err == nil {
			t.Fatal("all 64 MiB written although the server stopped reading")
		}
	case <-time.After(10 * time.Second):
		t.Fatal("the device is still blocked writing 10 s after the server stopped reading")
	}
	_ = st.SetReadDeadline(time.Now().Add(5 * time.Second))
	res := &pb.UploadResult{}
	if err := (protodelim.UnmarshalOptions{MaxSize: maxMessage}).UnmarshalFrom(r, res); err != nil {
		t.Fatalf("UploadResult: %v", err)
	}
	if res.Ok || res.Error != "@server.upload_failed" {
		t.Fatalf("result %v", res)
	}
}

// Unidirectional streams, which the server never reads, are not allowed: their
// data would stay in memory until the connection ends.
func TestNoUnidirectionalStreams(t *testing.T) {
	ts := startServer(t)
	dev := ts.device(t, "dev")
	var limit *quic.StreamLimitReachedError
	if _, err := dev.conn.OpenUniStream(); !errors.As(err, &limit) {
		t.Fatalf("unidirectional stream: %v", err)
	}
	st, err := dev.conn.OpenStream()
	if err != nil {
		t.Fatalf("bidirectional stream: %v", err)
	}
	_ = st.Close()
}
