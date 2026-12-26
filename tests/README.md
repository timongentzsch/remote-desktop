# Testing

Run `cargo test --release` from [native/](../native/). For the checks below, work from `tests/` on
a disposable desktop. Some checks send input, access the clipboard, transfer files or change display settings.

Run `node playback-check.mjs` offline to check pacing at all frame rates, delayed frame bursts, slow sources,
drag timeouts, audio recovery and queue limits.
Run `node paired-check.mjs` with `rustc` on the path to test the host's packetizer against the
browser's reassembly code. This test runs offline without a desktop. It covers missing, duplicated
and reordered packets, transport resets, both WebTransport datagram APIs and the deadline
for requesting a fresh frame. It also checks that a delayed packet can close a reported gap.

### Comparing rate decisions

Use the same replay driver for both revisions. Each invocation compares two independent runs
byte for byte. The CSV records every 20 ms decision for 24 fixed UDP and TCP traces with
different round trips, bottlenecks, loss and delayed feedback.

```sh
git show HEAD^:native/src/rate.rs > /tmp/previous-rate.rs
sh rate-replay.sh /tmp/previous-rate.rs > /tmp/previous.csv
sh rate-replay.sh > /tmp/current.csv
diff -u /tmp/previous.csv /tmp/current.csv
```

Replay holds the observations fixed even when a different decision would change the next
frame. Use the live tests below to measure picture quality, latency and recovery. Repeat each
seed in both orders and report the spread. A fixed seed cannot control hardware or browser timing.

On a disposable Windows or macOS desktop, set `RD_TEST_CAPTURE=1` and run
`cargo test --release desktop_frame_echoes_input` from `native/`. This captures and encodes
a desktop frame in memory and checks its movement tag. It runs automatically on GitHub-hosted
Windows runners. It does not inject real input or save pixels.

## Browser checks

Use Node.js 24 and Chrome. Set `CHROME` to the browser executable outside the default macOS location.
Replace `https://HOST/` with the test host's address. Set `PASSWORD_FILE` to a file containing the
password if needed. The runner uses a temporary browser profile and ignores certificate errors.

For a [release comparison](../docs/release-candidate.md), run the base and candidate on separate
ports. Keep display, settings and workload fixed. Alternate builds and confirm the transport
in session statistics. Repeat across loss patterns and compare stalls as well as frame rate.

### Scrolling and dragging

Start the fixture in the host's graphical session. On X11 with Tk and a window manager, run
`python3 motion-window.py`. On Windows, start with the stop file absent and run

```powershell
.\motion-window.ps1 -StopFile "$env:TEMP\stop-motion-test"
```

On the client, compare the same gesture duration and bitrate across transports.

```sh
KBPS=5000 node interaction-check.mjs https://HOST/ 8
KBPS=5000 UDP=1 node interaction-check.mjs https://HOST/ 8
KBPS=5000 UDP=1 DRAG_DELAY_MS=400 node interaction-check.mjs https://HOST/ 8
```

The default is TCP at 2 Mbit/s. `UDP=1` allows WebTransport. Check `picture` for the actual transport
and resolution. The delayed run holds back WebSocket input to check that UDP moves cannot start a
drag before the button press. Set `IDLE_SECONDS` to observe resolution changes after motion stops.

Use `WHEEL_STEP=120` for an XTest bridge that emits one button event per wheel notch.
The default 11-unit input models fractional scrolling. On that bridge, 300 such inputs produce
only 27 ticks. Compare runs with the same wheel step.

Compare `updates` and the p95, p99 and worst gaps in milliseconds. The test samples visible position
changes on browser refreshes. Several draws can reach the same refresh. Click times run from button
press to a visible colour change. Repeat each run with the same viewport, host, display mode and link.
Close the fixture or create its stop file when done.

With the same fixture, run `node mobile-drag-check.mjs https://HOST/ 7` for a three-pass drag
at 3× zoom in mobile Chrome emulation. Set `TCP=1` to disable WebTransport. It uses the phone default size,
reduced colour and a local pointer. Arrays give the median, p95 and maximum. Compare visible updates
per second, gaps and horizontal cursor drift in CSS pixels. Drift includes refreshes
where the window stayed still while the pointer moved. At 750 ms and 3 s after release,
check the window against both the visible pointer and the intended target. They can be
aligned with each other while still short of the target.
Move-to-refresh time covers only moves matched to a sampled window update. Check the match count
and gaps together, since a freeze can hide slow moves.

### Display size and Windows scaling

Each step specifies `CSS_WIDTHxHEIGHT@pixel_ratio=DISPLAY_WIDTHxHEIGHT[:dpi]`. Use supported modes,
including a fallback for an unavailable size. The test reconnects after resizing to check restoration.
X11 uses CSS pixels for the requested size.

```sh
node client-size-check.mjs https://HOST/ 1024x768@1=1024x768 640x360@2=1280x720
```

For Windows DPI, run `.\dpi-window.ps1 -StopFile "$env:TEMP\stop-dpi-test"` on the primary display
with the stop file absent. Specify DPI on every step. This example checks 100% and 125% scaling at
the same resolution using the fixture's green bar. Create the stop file to exit.

```sh
node client-size-check.mjs https://HOST/ 1920x1080@1=1920x1080:96 1536x864@1.25=1920x1080:120
```

On a disposable passwordless host with two displays, run
`node screens-check.mjs https://HOST/ 1280x720` with the second display's resolution. It checks
selection before connecting and fallback when the requested name is missing.

On an idle, owner-accessible Tailscale host, `node mcp-check.mjs https://HOST/` temporarily enables
view-only MCP for this device. It verifies the generated commands, access checks, screenshot and
revocation. The test requests the last screen and keeps the image in memory. It sends no desktop input.
On a disposable desktop only, append `--control` to exercise pointer input, held keys, crops,
sequences, exclusive video, Esc and takeover by another viewer. The test also checks connection
reuse and denial after revocation.

For the [watch adapter](../docs/local-computer-use.md#local-watch-tool), use a disposable X11
desktop at 3456 × 2234 with the Tk fixture below. Use a host certificate trusted by Node and
have FFmpeg on PATH. Run `node live-mcp-check.mjs https://HOST/` on the test client. The script
checks the embedded download, ignores pointer-only motion, observes the delayed change and
interrupts a held chord. It opens a control grant and sends clicks, a drag and a scroll.

```python
import tkinter as tk

root = tk.Tk()
root.attributes("-fullscreen", True)
root.configure(bg="#263443")
root.bind("<Button-5>", lambda _: root.after(120, lambda: root.configure(bg="#eef7ff")))
root.mainloop()
```

On a disposable host with a still desktop, run `node pointer-check.mjs https://HOST/ auto host 1`.
Repeat with `no` (this device) and `yes` (the host). The script checks the mode and first click, and reports
pixel changes in the video. With input available, expect pointer pixels only when the host draws it.

Run `node fingers-check.mjs https://HOST/` for mobile Chrome emulation. It checks gestures and
models delayed, skipped and missing frames during a zoomed drag. It intercepts input in the browser.

Other browser checks cover [connection failures](startup-check.mjs), [decoder recovery and fallback](decoder-check.mjs),
[clipboard](clipboard-check.mjs), [files](files-check.mjs) and [pointer latency](delay-check.mjs).

## Linux containers

Run `./images.sh` to build the Docker images, then `./run.sh` to build the host and exercise the Linux
desktops. The suite needs `/dev/uinput`, KDE needs `/dev/dri`, and NVIDIA checks use the NVIDIA runtime.
Read the printed measurements and errors even when the script exits successfully.

With the images and `tests/remote-desktop` in place, run network tests one at a time. They reuse the
`rd-rate` network and replace containers named `rd-rate-host`, `rd-rate-client` and `rd-rate-relay`.

```sh
./loss-test.sh cubic 70 2 20 3
LOSS="gemodel 1% 30%" ./loss-test.sh cubic 70 0 20 3
./udp-test.sh 6 12
```

The first two runs simulate random and burst loss with a 70 ms round trip and 3 ms jitter per direction.
Compare refresh gaps as well as frame rate. Lateness is relative to the fastest frame in that run.
The last check blocks UDP temporarily. Look for UDP, then TCP, then UDP with the session still connected.
To vary both directions, run the same profiles on each build and alternate which runs first.

```sh
for seed in 811 933; do
  for link in lan edge jitter upstream cellular burst slow reorder long; do
    SEED=$seed ./loss-test.sh cubic "$link" 20
  done
done
```

[Profiles](loss-test.sh) cover a fast LAN, a 20 ms round trip at 35 Mbit/s, jitter, input-path loss,
a constrained link, clustered drops, a link below 1 Mbit/s,
packets that overtake each other and long delay. They are synthetic. Seeds differ by direction.
Use `TCP=1` for fallback, `DETAIL=1` for per-second samples. The numeric form still accepts
RTT, loss percentage, duration and jitter. `SET` and `TELL` run JavaScript before and after the test.

During continuous motion, `heldPct` counts the portion of each gap beyond 50 ms as a percentage
of the full run, including startup and final gaps within the measurement window. This diagnostic
is sensitive to pauses that average FPS can hide. Compare it with input delay and visible updates.

See [quality-test.sh](quality-test.sh) for still-image PSNR and [rate-test.sh](rate-test.sh) for changing bandwidth.
