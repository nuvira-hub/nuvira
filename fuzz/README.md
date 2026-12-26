# Fuzz targets

What NuviraHub reads from the network, from the other computer or from files, fed
random and mutated input with [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz)
(libFuzzer, AddressSanitizer, overflow checks). This crate is a workspace of its own:
it is not built with the client.

| Target | Code |
|---|---|
| `framing_decoder`, `proto_messages` | length-prefixed messages, every protobuf message |
| `fec_receiver`, `fec_receiver_bounded`, `fec_round_trip` | video datagrams with parity |
| `h264_headers` | our own H.264 parser (parameter sets, slices, reference buffer) |
| `openh264_decode` | the software decoder and our copy of its pictures |
| `recorder` | session recordings: MP4, frame numbers and times, sound |
| `opus_packets` | sound datagrams and the Opus decoder |
| `clipboard_inputs` | images, file names and paths of the other side |
| `annotations` | the technician's drawings |
| `network_answers` | relay, mDNS, NetBIOS answers, certificate key, announcement, password exchange |
| `annexb` | H.264 conversions of the mobile apps |
| `update_manifest`, `update_http` | update channel |
| `imported_files` | CSV address books, policies, branding, links, crash files |
| `text_inputs` | IDs, fingerprints, codes, password hashes |

Private functions of crates too heavy to build here (app, viewer, agent) are copied
out of their source by `build.rs`: when one is renamed, its name there changes too.

On Linux, with a nightly toolchain, `cargo install cargo-fuzz` and clang:

    ./run-all.sh 600                      # every target, 10 minutes each, two at a time
    ./run-all.sh 300 recorder annexb      # only these
    cargo +nightly fuzz run -O -a recorder artifacts/recorder/crash-...

`corpus/`, `artifacts/` and `logs/` are not committed: a crash becomes a test of the
crate it is in, next to the fix.

The Go server has its own targets (`FuzzXxx` in `server/internal/*/`): without
`-fuzz` their seeds run with the other tests.

    go test -run '^$' -fuzz '^FuzzHandleControl$' -fuzztime 5m ./internal/relay/
