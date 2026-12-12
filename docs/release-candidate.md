# v0.16.1 streaming checks

## RC3

On a sharp slowdown, the UDP sender can receive almost no acknowledgements while the
queue drains. It now limits a follow-up cut to half the current rate during that interval.
The browser asks for a missing initial configuration when later frames arrive. A late
configuration can still start playback. Stable mouse drags use the same low-delay
presentation as touch drags.

The browser retries once if the socket fails before sending the login. A rejected login
ends retries. Run the [startup check](../tests/startup-check.mjs) against a local page
and the [packet recovery tests](../tests/paired-check.mjs) before comparing builds.
Movement tags record input at the host. On X11 a touch move can precede a window
repaint. Capture allows up to 650 µs from injection for that repaint, once per
frame. Applications can still paint later.

## RC2

RC2 limits queued WebSocket video using the browser's byte count and starts more slowly
on long TCP paths. A delayed packet can close a reported gap. A late frame can also
realign a drag after local pointer fallback. On UDP, the host spaces large frames out
and retries sooner after a steep capacity drop. Auto sizing estimates the extra cost of
a larger frame between linear and area growth and still checks encoding and decoding time.

During sustained motion at reduced resolution the encoder can request a bandwidth
probe before its size cooldown expires. If the UDP writer is blocked, the host
compares delivery with the target rate. It still requires both a queue and a low
delivery sample to interrupt settling.

An [intermediate build](https://github.com/timongentzsch/remote-desktop/commit/387df64)
reduced p95 drift on two additional burst-loss seeds from 37.7 to 0.9 CSS px.
Updates fell from 49 and 54 per second to 45 and 42. One of the two capacity
runs stayed at 360p, prompting the cooldown change. Compare the latest results
in [the draft PR](https://github.com/timongentzsch/remote-desktop/pull/4).

The [test guide](../tests/README.md) covers browser reassembly, touch interaction and
the native capture smoke test. The [first native Windows run](https://github.com/timongentzsch/remote-desktop/actions/runs/49028131984)
passed all 107 tests, including both installer checks that failed under Wine below.
The smoke test checks one captured frame with a preset movement tag. It cannot measure Windows drag latency.

## RC1 measurements

Compared with [v0.16.0](https://github.com/timongentzsch/remote-desktop/releases/tag/v0.16.0)
on 12 December 2026. These are local candidate measurements. Each cell shows release → RC.

| Workload | Updates/s | Received Mbit/s | Luma PSNR, dB | Excess gap time, ms |
|---|---:|---:|---:|---:|
| Drag, 2% loss | 56.3 → 58.6 | 3.80 → 2.44 | 54.2 → 52.5 | 68 → 49 |
| Drag, bursts | 44.0 → 47.1 | 12.72 → 10.34 | 50.1 → 50.3 | 1,109 → 756 |
| Scroll, bursts | 51.9 → 56.9 | 12.48 → 9.80 | 46.5 → 45.4 | 1,193 → 445 |
| Video, bursts | 25.4 → 26.5 | 2.15 → 3.91 | 37.8 → 42.1 | 1,462 → 1,116 |

Median delay for matched drag movements fell from 100 to 83 ms under both loss patterns.
At 3× zoom, p95 horizontal pointer error stayed at 0.9 CSS px under random loss and fell
from 44.2 to 1.0 px under bursts. At 750 ms after release on burst seed 143, the window
was still 37.8 px short of the target. A separate run on the same seed showed zero error at 750 ms and three
seconds, but a 985 ms gap during motion. The slow drop remains an open issue.

Video fidelity improved at an 82% bandwidth cost. Scrolling used 22% less traffic
and lost 1.1 dB on the text crop. Across all four RC scrolling seeds, the average
was 54.3 updates/s and 44.5 dB. The two extra seeds have no release baseline.

## Capacity changes

On full-screen motion with automatic size and colour, capacity went from 20 to
3 Mbit/s for nine seconds, then back to 20. The RC averaged 44.6 and 39.6 updates/s
during the slow period on seeds 103 and 104. The release averaged 37.1 and 31.0.

| Build | Longest gap, seed 103 / 104 | Height 15 s after recovery |
|---|---:|---:|
| v0.16.0 | 2.07 / 1.18 s | 360 / 720 px |
| [Prototype 3](prototype-followup.md) | 0.93 / 0.65 s | 720 / 360 px |
| RC | 1.30 / 0.75 s | 540 / 540 px |

The RC returned to 540p in two and four seconds respectively. Both traces ended
there. Prototype 3 had shorter worst gaps. No tested build consistently restored 1080p.

## What changed

- Reject incomplete and non-object logins before starting capture. Keep commands behind
  login while checking codec support. This closes a possible cause of the earlier
  [colour change](prototype-followup.md), whose original trigger remains unconfirmed.
- Retain frames that arrive before their configuration in the bounded receive queue.
  Use a keyframe if the encoder cannot invalidate a lost reference. Handle both
  [WebTransport datagram APIs](https://www.w3.org/TR/webtransport/#web-transport-datagram-duplex-stream).
- Count poor hardware frames when choosing colour and probing for bandwidth. Stop
  probing above a lowered ceiling. Allow a fresh probe after a successful return to
  the previous rate. Limit the cut after isolated loss when a quiet screen sends little.
- Keep a synchronized drag aligned through a pause of up to one second. A still
  desktop uses a shorter initial timeout. Track late updates separately from release accuracy.

## Scope

Same [workloads and metrics](prototype-followup.md#reading-the-results) as the earlier
prototypes. Two matched seeds per row, 1080p H.264 NVENC on an RTX 4090, Chromium in
a separate Linux container, audio off, 35 ± 3 ms each way. Bursts used netem's
Gilbert–Elliott model with 1% entry and 30% exit. Release trials were measured earlier.
A seed controls packet loss, while timing and which frames are lost vary. Some RC trials
shared the machine with a separate Windows test on a second virtual network.

Drag ran for seven seconds. Text at 1,200 px/s and a 29.97 fps [video](https://developer.mozilla.org/en-US/docs/Web/HTML/Reference/Elements/video)
ran for ten seconds each. Updates count changes sampled at browser refreshes. Excess
time sums the part of each gap beyond 50 ms. Crop PSNR compares luminance with a nearby
matching reference and can miss stale frames. Delay excludes unmatched moves, physical
input and panel latency. The small samples cannot establish a general performance ranking.

## Platform checks

Native Rust tests passed on macOS arm64 (96) and Linux x86-64 (116). Formatting and
release Clippy passed, including the Windows cross-build. Mac screen capture and
accessibility were unavailable. The live Mac checks used Chrome as a client.

- **Windows.** Under Wine, 104 tests passed. The two installer tests for listener
  ownership and stopping just the installed copy failed. The unmodified server accepted
  login but Windows Graphics Capture failed with `0x80040111`. A separate diagnostic
  build substituted GDI to drive a Win32 test window under Wine. It used x264 and the
  regular Windows input and streaming paths. With random and burst loss it delivered
  58 and 53 updates/s with 0.9 px p95 drift. The clean trial encountered an invisible
  pointer. Starting the cursor inside the fixture gave 59.3 updates/s on repeat.
  The native CI follow-up is described above.
- **Apple clients.** A temporary iPhone 17 simulator ran Safari on iOS 27.2. The
  browser relay carried WebSocket traffic through SSH over the real tailnet to the
  GPU test desktop. At forced 1080p with a 2 Mbit/s ceiling, Safari measured 1.1 px
  p95 drift without added loss. With added 2% loss and delay, two runs measured 398
  and 35 px. Both reached the target by three seconds. Mac Chrome at automatic bitrate
  had two unusable trials with no matched moves. At a 2 Mbit/s ceiling, Chrome
  measured 1.0 px p95 drift over the impaired relay and 0.8 px over a separate
  direct SSH tunnel. The isolated Docker TCP check with simulated loss measured
  0.9 px. These routes include different buffering and real network conditions.
  With automatic sizing and bitrate, p95 drift reached 76 px in Safari and 5.9 px
  in Chrome. Both ended at 1080p and landed correctly.
- **Environment.** [Simbox](https://github.com/anshpay/simbox) diagnostics in Docker
  reported kernel 6.12 and no `/dev/kvm`. The accelerated macOS guest and standard
  [Windows VM container](https://github.com/dockur/windows) were unavailable.
  The iPhone simulator ran locally on the Mac.

## Further experiments

The review covered [WebRTC probing](https://webrtc.googlesource.com/src/+/refs/heads/main/modules/congestion_controller/goog_cc/probe_controller.cc),
[Sunshine reference recovery](https://github.com/LizardByte/Sunshine/blob/master/src/nvenc/nvenc_base.cpp)
and [Moonlight reordering](https://github.com/moonlight-stream/moonlight-common-c/blob/master/src/RtpVideoQueue.c).
Three useful controls remain untested here. [Pudica](https://www.usenix.org/conference/nsdi24/presentation/wang-shibo)
estimates link utilization from paced frames. [MAE](https://www.usenix.org/conference/nsdi26/presentation/meng)
addresses how quickly the encoder converges after a rate change. [Tooth](https://www.usenix.org/conference/nsdi25/presentation/an)
varies repair overhead per frame. Measure padding, encoder overshoot and repairs that
actually prevent a stall before increasing redundancy.
