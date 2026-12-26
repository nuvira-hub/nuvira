package signal

import (
	"net/netip"
	"strings"
	"testing"
)

// FuzzParseBlock: a block that is accepted is a device ID or a network that
// reads back the same.
func FuzzParseBlock(f *testing.F) {
	for _, s := range []string{"123 456 789", "192.0.2.1", "::ffff:1.2.3.4/120", "fe80::1%eth0", "10.1.2.3/8", " ", "2001:db8::/129"} {
		f.Add(s)
	}
	f.Fuzz(func(t *testing.T, s string) {
		switch kind, value := ParseBlock(s); kind {
		case BlockInvalid:
			if value != "" {
				t.Fatalf("%q refused with %q", s, value)
			}
		case BlockDevice:
			if len(value) != 9 || strings.Trim(value, "0123456789") != "" {
				t.Fatalf("%q gives the device %q", s, value)
			}
		case BlockNetwork:
			if p, err := netip.ParsePrefix(value); err != nil || !p.IsValid() {
				t.Fatalf("%q gives the network %q: %v", s, value, err)
			}
			if k, again := ParseBlock(value); k != kind || again != value {
				t.Fatalf("%q reads back as %q", value, again)
			}
		}
	})
}
