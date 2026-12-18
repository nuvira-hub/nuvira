# NuviraHub — Phase 0: Windows prototype in a LAN

[← Index](README.md)

Goal of the phase: capture, encoding with the graphics card and display in a LAN, with latency measured.

## Status

| Part | Module | Status |
|---|---|---|
| Protobuf protocol + framing | `client/proto` | ✅ |
| DXGI Desktop Duplication screen capture | `client/capture` | ✅ tested on the real screen |
| Synthetic source for tests | `client/capture` | ✅ |
| BGRA → I420/NV12 conversion (integer, multi-core) | `client/codec` | ✅ ~3–4 ms at 1080p |
| Media Foundation hardware encoder (Intel Quick Sync) | `client/codec` | ✅ |
| OpenH264 software encoder (fallback) | `client/codec` | ✅ |
| QUIC transport with certificate fingerprint | `client/transport` | ✅ |
| Mouse and keyboard (SendInput, W3C keys) | `client/input` | ✅ |
| wgpu viewer (Direct3D 12, YUV → RGB in the shader) | `client/viewer` | ✅ |
| Viewer drawing on the CPU for OpenGL-only cards | `client/viewer` | ✅ 6 ms at 1080p on an HD 2500 |
| Capture and encoding on two threads | `client/agent` | ✅ |
| Image always on the GPU: capture → Video Processor (NV12) → Quick Sync | `client/capture`, `client/codec` | ✅ conversion ~1 ms |
| Automatic encoder choice (test at start-up; the service's agent: in the background and kept between agents, see [55](55-reconnection.md)) | `client/codec` | ✅ |
| Automated tests between two PCs | `tools/lan-test.sh` | ✅ |
| Hardware decoding in the viewer | — | to do |

## How to try it

Build requirements: stable Rust, Visual Studio Build Tools (C++) and, recommended, **NASM** in the `PATH` during the build (OpenH264 goes from 19 to 9 ms per frame). The NASM installer puts it in `%LOCALAPPDATA%\bin\NASM` without adding it to the `PATH`.

```powershell
cargo build --release
```

On the PC to control:

```powershell
target\release\nuvira-agent.exe                # primary screen, automatic encoder
target\release\nuvira-agent.exe --list-displays
target\release\nuvira-agent.exe --display 1 --encoder software
target\release\nuvira-agent.exe --synthetic 1920x1080@60   # generated image, no screen
```

The agent prints its certificate fingerprint. On the controlling PC:

```powershell
target\release\nuvira-viewer.exe 192.168.1.20 --fingerprint <fingerprint>
```

Without `--fingerprint` the viewer accepts any certificate (whoever answers on that address gets the password) and logs a warning with the fingerprint it saw (since the review's lot 19, NET-17): compare it with the one the agent printed and pass it with `--fingerprint` from then on.

The window title shows fps, capture→display latency, RTT, bandwidth and encoding and decoding times. The default port is **UDP 21500** (it must be opened in the agent's Windows firewall).

> This direct LAN mode has no authentication besides the fingerprint and one session at a time: trusted networks only. With a server see [13-phase1-network.md](13-phase1-network.md).

## Automated test between two PCs

`tools/lan-test.sh [seconds] [agent options]` starts the agent on this PC and the viewer on another PC over SSH (in the user's Windows session, through a scheduled task), then collects logs and JSON results in `target/lan-test/`. Example:

```bash
tools/lan-test.sh 15 --synthetic 1920x1080@60 --encoder software
NUVIRA_VIEWER_LOG="info,nuvira_viewer::render=trace" tools/lan-test.sh 10
```

Options used by the script: viewer `--duration`, `--stats-file`; agent `--once`, `--fingerprint-file`. Prerequisites: OpenSSH server on the remote PC with the key `~/.ssh/nuvira_test`, a firewall rule for `dist/nuvira-agent.exe` (UDP 21500, LAN only).

## LAN measurements with the real screen (2026-10-26, evening)

Agent on PC A (Intel Core i7-10710U, Intel UHD), viewer on PC B (drawing on the CPU), PC A's 1920x1080 screen with a full-screen animation (`NUVIRA_ANIMATE=1`), other remote control software closed.

| Encoder | fps | Latency p50 | p95 | Encoding | Bandwidth |
|---|---|---|---|---|---|
| Hardware, image always on the GPU | 32 | **38 ms** | 46 ms | 16 ms | 3.3 Mbit/s |
| Software (OpenH264 + NASM) | 40 | 55 ms | 70 ms | 25 ms | 1.2 Mbit/s |

Problems found and fixed in this series:
- **Lock of the shared device**: `AcquireNextFrame` held the D3D11 device lock for the whole wait (up to 100 ms), blocking conversion and encoding (up to 360 ms per frame). In GPU mode capture polls without waiting, every millisecond.
- **Fps limiter**: the 16.7 ms pause started from the end of encoding instead of its start.
- **Image ageing while waiting for the encoder**: now the agent waits for Quick Sync to be ready and only then takes the most recent image (latency from 53 to 38 ms).

Former hardware limit: Quick Sync took a new frame only ~31 ms after the previous one, hence ~32 fps. Cause (2026-10-31, example `hwpace`): the driver waits for ticks of the Windows timer, 15.6 ms by default, once before accepting a frame and once before returning it, whatever the resolution (same times from 640x360 to 2560x1440). With the timer at 1 ms (`timeBeginPeriod`, only while an encoder session is open, and the process exempt from Windows 11's timer throttling) the encoder alone goes from 32.8 to 93 fps and from 15.6 to 8.9 ms per frame, still with no frame held back. Without low-latency mode it also reached 65 fps, but returning every frame one call late: rejected. Between the two PCs (synthetic 1080p source): 24.5 → 47 fps shown, latency p50 48 → 45 ms, p95 83 → 69 ms. With a browser open on PC A (30% of the 3D engine) times get worse.

## NVIDIA (NVENC) measurements (2026-11-01)

PC C: AMD Ryzen 7 5700X, NVIDIA RTX 4060 Ti (driver 32.0.16.1088), 1920x1080 screen. Encoder alone (`hwpace 1920x1080 300`): 521 fps, 1.9 ms per frame, no frame held back, no wait for the encoder: NVENC does not show Quick Sync's timer wait. The agent's start-up test picks HardwareGpu (software 22.1 ms, hardware from RAM 5.8 ms, from GPU 2.3 ms).

Real screen with the full-screen animation on PC C, viewer on PC A (NUC, Intel UHD, OpenH264), registered through the NAS server, direct path, 30 s:

| Viewer window | fps shown | Latency p50 | p95 | Encoding | Decoding |
|---|---|---|---|---|---|
| Real size, encoded 1920x1080 | 57.6 | **16 ms** | 25 ms | 2.3 ms | 5.4 ms |
| Fitted, encoded 1280x720 | 55.1 | 14 ms | 24 ms | 1.6 ms | 4.9 ms |

The agent captures ~75 fps and sends 59: the 60 fps cap is the limit, not the encoder. The animation compresses very well (0.15-0.5 Mbit/s), so these numbers say little about bandwidth. Note for tests: in server mode `--once` does not end the agent after the session (only direct mode honours it): stop it by PID.

## LAN measurements, synthetic source (2026-10-26)

Agent on PC A (i7-10710U, Intel UHD), viewer on PC B (Intel HD Graphics 2500, OpenGL because it has no Direct3D 12), wired network, synthetic source 1920x1080@60, 15 s.

| Encoder | fps | Latency p50 | p95 | Encoding | Decoding | Drawing | Bandwidth |
|---|---|---|---|---|---|---|---|
| Hardware (Quick Sync) | 21 | 51 ms | 62 ms | 18 ms | 13 ms | 24 ms | 2.4 Mbit/s |
| Software (OpenH264 + NASM) | 27 | **39 ms** | 51 ms | 11 ms | 5 ms | 24 ms | 0.3 Mbit/s |

Problems that showed up only between two PCs, and were fixed:
- **Growing latency** (up to 2.5 s): the viewer showed all queued frames even when it was slower than the agent. Now it always shows the last decoded frame and drops the overtaken ones.
- **Slow drawing on OpenGL** (47 ms per frame): with `Fifo` it waited for vsync before and after every frame. Without `Mailbox`, `Immediate` is used (24 ms, some tearing possible).
- Cards without compute shaders: the viewer requests only the minimum limits (WebGL2).

## Local measurements (2026-10-26)

Test PC: Intel Core i7-10710U, Intel UHD Graphics, Windows 11. Agent and viewer **on the same PC** (localhost), therefore competing for CPU and GPU.

### Real screen

Primary 1920x1080 screen with the viewer window visible (so always changing), OpenH264 built with NASM.

| Encoder | fps | Capture→display latency | Encoding | Decoding |
|---|---|---|---|---|
| Hardware (Quick Sync) | 18–22 | **32–40 ms** | 18–22 ms | 7–10 ms |
| Software (OpenH264 + NASM) | 20–27 | **22–33 ms** | 11–19 ms | 4–5 ms |

### Synthetic source

1920x1080 image at 60 fps with a moving bar, OpenH264 without NASM.

| Encoder | fps | Capture→display latency | Encoding | Decoding (OpenH264) | Bandwidth |
|---|---|---|---|---|---|
| Hardware (Quick Sync through Media Foundation) | 20–23 | **36–54 ms** | ~20 ms (4 conversion + 7–20 encoder) | 14–25 ms | ~2.9 Mbit/s |
| Software (OpenH264) | 16–19 | 46–157 ms | 25–39 ms | 4–5 ms | ~0.2 Mbit/s |

Encoder benchmark (`cargo run --release -p nuvira-codec --example bench`), desktop-like 1080p image:

| Encoder | ms/frame |
|---|---|
| Quick Sync, steady state | ~15 (4 conversion + 11 encoding) |
| OpenH264, "camera" mode | 19 |
| OpenH264, "screen content" mode | 98 (discarded) |

Notes:
- On Windows wgpu uses **Direct3D 12**: the Intel Vulkan driver of this PC crashes at start-up, so Vulkan is excluded by default (`WGPU_BACKEND` still allows forcing it).
- With the screen locked capture is refused (`E_ACCESSDENIED`): it is the secure desktop, which only the system service can capture (phase 3, done: see [14-phase3-service.md](14-phase3-service.md)).
- OpenH264 without NASM: 19 ms per frame in the benchmark; with NASM: 9 ms.
- **QUIC and GSO on Windows**: sending several datagrams with a single call (segmentation offload) lost packets on loopback and the connection stopped receiving (about 4 sessions out of 10 without video). Tried again between two PCs (2026-11-01): 20 sessions out of 20 fine over Wi-Fi and cable, but no gain at our bitrates (8 sessions each to the laptop, median 42.9 fps and 34.9 ms without GSO, 40.6 fps and 36.8 ms with it). GSO stays disabled in `client/transport`.
- **Keyframes**: with Quick Sync in constant bitrate and low-latency mode a keyframe is about twice a normal frame (1080p synthetic source: 16–32 kB against ~14 kB), so there is no spike worth gradual intra refresh, which Media Foundation does not expose for Quick Sync anyway. Most unrequested keyframes come from encoder restarts when the adaptive bitrate changes (`RUST_LOG=nuvira_agent::pipeline=debug` logs each one).

## Next steps

Done: separate threads, zero-copy path, measurements between two PCs with the real screen, adaptive bitrate (phase 1).

1. ~~Quick Sync pacing~~: done (1 ms timer, above).
2. **Hardware decoding in the viewer**: Windows' H.264 decoder with DXVA works (`mfdec`, identical images, no frame late) but reading the image back costs more than OpenH264 (1080p: 9.7 against 4.5 ms on Intel UHD, 7.3 against 4.2 ms on HD 2500, 6 ms of it copy and map). Opt-in with `NUVIRA_DECODER=hardware`; useful only when the renderer draws the decoder's texture (D3D11 → shared texture → wgpu on D3D12). That path exists since 2026-11-14 (`MfDecoder::native`, used when the viewer draws with Direct3D 12 on the decoder's adapter): on the NUC (Intel UHD, 1080p 60 fps, 20 s) 6.4-7.6 s of viewer CPU against 7.9-8.5 for OpenH264, decoding 2.8-3.2 against 3.8-4.1 ms, same latency and frame rate, same colours. With the CPU renderer it falls back to the readback (22 s of CPU, 6.2 ms). On a fast processor it loses: PC-RTX (Ryzen 7 5700X, RTX 4060 Ti, same test, 3 rounds each) 5.5-6.4 s of CPU against 3.6-5.4 for OpenH264, decoding 3.7-5.2 against 1.3-2.7 ms, latency 32-46 against 27-31 ms; same colours there too. So it stays opt-in.
3. ~~Encoding of changed areas only~~: H.264 encoders take whole frames, and unchanged areas already cost almost nothing (skipped macroblocks); a still screen is not encoded at all after the refinement passes. What saves pixels instead is **encoding at the size the viewer draws** (2026-10-31): the viewer sends `ViewSize` (its window in pixels, 0x0 in real-size view), and the agent reduces the image to fit, on the GPU in the same video-processor pass as the colour conversion, on the CPU by averaging pixels (`convert::scale_bgra`); a new size applies after 300 ms without changes. 4K synthetic source into a 1280x720 window (NUC → laptop): 23.4 → 40.1 fps, latency p50 85 → 39 ms, p95 172 → 54 ms, viewer decoding 28 → 5.6 ms. Example `gpuscale` checks the GPU reduction against the CPU one. Since 0.99.12 a window at least 2/3 of the screen asks the whole screen (0x0) and the viewer reduces it: the GPU video processors (Intel's D3D11 one seen on 2026-12-07) drop and smear the strokes of small text in such slight reductions, while the viewer's renderer averages several samples per pixel; the cost is at most ~2.25 times the window's pixels.
   **Each encoder's own size limit** (2026-11-19, review lot 12): the picture is also reduced to what the encoder in use takes (`VideoEncoder::max_size`). Hardware encoders: 4096 on a side and H.264 level 5.1's area (4096x2304), as before; since 2026-12-03 also counted in 16x16 macroblocks (at most 36,864, level 5.1/5.2's frame size): OpenH264, every viewer's default decoder, refuses a larger picture whatever level the encoder writes, and a 4K screen above a 1080p one ("all screens", 3840x3240) became 3344x2822, within the area in pixels but 36,993 macroblocks, with no picture at the viewer (measured with the `level` example on Media Foundation, Intel UHD: 3360x2808 refused, 3344x2816 decoded); it is now 3328x2808. OpenH264 also refuses a level 6.0 or 6.1 SPS by itself (a stream with level_idc rewritten). Media Foundation: Intel Quick Sync writes level 5.2 at most, also at 4096x2304 and 60 fps, but NVIDIA's MFT chooses the level itself and wrote level 6.0 for 3840x2400 at 60 fps, which OpenH264 does not decode (no picture at the viewer); since 0.99.16 its limit follows level 5.2's macroblock rate at the session's frame rate (`SizeLimit::at_fps`: 34,560 macroblocks at 60 fps, that is 4096x2160; unchanged at 30 fps); VA-API writes the level computed here (5.1 up to 36,864 macroblocks, whatever the frame rate); VideoToolbox and NVENC choose it from the size and the frame rate, and 4096x2304 at 60 fps is beyond level 5.2's 2,073,600 macroblocks a second, so level 6.0 (seen with VideoToolbox): both take at most 4096x2160 (NVENC itself not measured). OpenH264 (the Software plan, and NVENC/VA-API after they fell back to it): 3840 on the long side and 2160 on the short one; before, a 4096-wide screen, a 5120x1440 ultrawide or two QHD screens in "all screens" got no picture at all with it (every frame refused), now they are encoded at 3840x2024, 3840x1080 and 3840x1080. Media Foundation: when the hardware MFT refuses a size (PC-LABORATORIO's HD 2500 Quick Sync refuses 2560x1440), the limit steps down (3840x2160, 2560x1600, 1920x1200, 1920x1080, 1600x900, 1280x720) and the next frames come smaller; before, it re-opened the encoder (about a second) at every frame without a picture. NVIDIA's MFT refuses more than 4096 on a side with `MF_E_UNSUPPORTED_D3D_TYPE` (0xC00D6D76) instead of `MF_E_INVALIDMEDIATYPE` (0xC00D36B4); since 0.99.16 both step the size down. Tried 2026-12-14/15 on PC-RTX (RTX 4060 Ti): 4112x2160 became 3840x2016, 4608x2160 3840x1800, 5120x1440 2560x720, all decoded by OpenH264; Intel Quick Sync on the NUC refuses the same sizes with 0xC00D36B4 and steps down the same way. Since 0.99.17 a refusal first brings the long side below the refused one (4096, 3840, 2560, 1920, 1600, 1280, keeping the proportions) and only a second refusal steps the area down: on the NUC's Quick Sync 5120x1440 now becomes 4096x1152 (before 2560x720) and 6144x1080 4096x720 (before 2560x450), each after one refusal; 16:9 pictures step as before. After 3 failed openings in a row for any other reason it goes over to OpenH264 for the rest of the stream, as NVENC and VA-API do (with GPU capture the textures are read back into RAM for it). While encoding fails the frame pace is kept and the log has the first error and then one line every 5 s.
