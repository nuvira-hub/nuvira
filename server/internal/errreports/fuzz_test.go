package errreports

import (
	"testing"
	"time"
	"unicode/utf8"

	"google.golang.org/protobuf/proto"

	"github.com/nuvira-hub/nuvira/server/internal/pb"
)

// FuzzAdd stores error reports as a device can send them: what is kept is
// within the limits and readable, under the ID of the report.
func FuzzAdd(f *testing.F) {
	for _, r := range []*pb.ErrorReport{
		{Id: "0011aabb", Component: "agent", Version: "1.0", Os: "Linux", Time: 1, Message: "x", Location: "a.rs:1", Text: "t"},
		{Id: "../x", Text: "é"},
		{Id: "a-b_C", Time: -1 << 63, Component: "àèìòùàèìòùàèìòùàèìòù"},
	} {
		b, _ := proto.Marshal(r)
		f.Add(b)
	}
	s := open(f, 90)
	now := time.Unix(1_800_000_000, 0)
	f.Fuzz(func(t *testing.T, data []byte) {
		r := &pb.ErrorReport{}
		if proto.Unmarshal(data, r) != nil {
			return
		}
		now = now.Add(time.Hour) // below the most in a day
		added, err := s.Add("123456789", r, now)
		if err == ErrInvalid || err == ErrLimit {
			return
		}
		if err != nil {
			t.Fatal(err)
		}
		got, err := s.Get("123456789", r.GetId())
		if err != nil || got == nil {
			t.Fatalf("%q (added %v) not read back: %v", r.GetId(), added, err)
		}
		if len(got.Text) > MaxText || len(got.Message) > 2000 || !utf8.ValidString(got.Text+got.Message+got.Component) {
			t.Fatalf("kept %d and %d bytes", len(got.Text), len(got.Message))
		}
		if _, err := s.Delete("123456789", r.GetId()); err != nil {
			t.Fatal(err)
		}
	})
}
