# Streaming experiments · December 2026

A touch drag can save about one browser refresh. After a freeze the pointer should resume following
the window as soon as a frame confirms a move. Bandwidth probes still need work. Shortening them
saved traffic in the burst tests but did not consistently shorten freezes.

The prototype combines drag pacing and resynchronization with shorter UDP probes and a
temporary burst-repair mode. The measurements below describe the earlier individual experiments.
See the [follow-up benchmark](prototype-followup.md) for the combined results.

## Window dragging

Two seven-second runs per row with the same two netem seeds. Each range spans both runs.
The browser change skips a refresh wait during low-jitter drags and resumes tracking after a stall.
The experimental host also pauses padding for 1.5 seconds after recovery starts and shortens
UDP probes from 600 ms + 8 RTTs (3 s maximum) to 350 ms + 4 RTTs (1.35 s maximum).

| Loss | Build | Median move to refresh (ms) | Updates/s | p95 drift (CSS px) | Longest gap (ms) | Received Mbit/s |
|---|---|---:|---:|---:|---:|---:|
| Random | v0.16.0 | 99.9–100 | 48–58 | 0.9–7.2 | 33–35 | 2.33–5.25 |
| Random | Browser | 83.1 | 55–57 | 0.9 | 34–50 | 2.16–2.41 |
| Random | Browser + probes | 83.1 | 50–53 | 0.9–1.0 | 34–50 | 2.14–2.37 |
| Bursts | v0.16.0 | 100–117 | 40–42 | 44.6–44.9 | 433–450 | 12.23–13.02 |
| Bursts | Browser | 83.2 | 32–34 | 1.0–1.1 | 550–633 | 16.49–17.28 |
| Bursts | Browser + probes | 83.1–83.4 | 42–43 | 1.1–6.8 | 417–433 | 10.04–10.91 |

A matching move is required to measure delay. One baseline burst run had only 28 matches after
the client switched to a local pointer for the rest of the drag. Read delays alongside gaps and drift.
Gaps here are between changes and can miss a freeze at either endpoint. In the worst browser-only
run the window was still 65 CSS pixels from its target 750 ms after release. The released build also
missed once by 49 pixels. In four follow-ups (one release and three browser-only) the window manager
reported the expected position and the video showed zero error at three seconds. The larger misses
did not recur with host logging, so their cause remains open.

The probe patch averaged 17% less received traffic than the release during bursts. Its median
luma PSNR on a moving text crop fell to 34.2–34.3 dB from 34.9–35.1 dB. This small crop with
horizontal alignment measures one detail of the image. It cannot establish equal readability.
The browser-only runs used more bandwidth during bursts despite identical host rate logic.

## Paired video repair

The original opt-in experiment let one repair packet protect two neighbouring video pieces.
The [prototype](../tests/README.md#paired-video-repair) now activates this automatically for
three seconds after a reported gap. The host can mix a spare from the previous piece into
the next one's first spare. Reassembling either piece unlocks the
other's equation. This works only for eligible single-block pieces with a surviving header.
It keeps packet sizes and the gap deadline unchanged. If both pieces are incomplete, the shared
packet can be less useful than a dedicated one.

We looped five scenes (two window drags, scrolling, mixed motion and video) through Xvfb,
NVENC and Chromium over WebTransport. Four 10-second runs per mode used the same build, a
5 Mbit/s ceiling, 1080p60 reduced colour and the burst profile below with seeds 83–86.

| Mode | Updated refreshes/s | Received Mbit/s | Excess gap time per run | Worst gap | Gap reports |
|---|---:|---:|---:|---:|---:|
| Default | 53.5 | 4.90 | 943 ms | 519 ms | 12 |
| Paired | 53.7 | 4.99 | 886 ms | 450 ms | 12 |

Excess gap time sums the part of each interval between updates beyond 50 ms. The first three
metrics are means. The last two show the maximum and total across runs. Chromium used the later
piece to repair an earlier one four times. The gap reports stayed level, and one paired run had
615 ms more excess gap time than its counterpart. The sample is small and playback phases varied.
Keep pairing experimental until longer trials show a consistent improvement.

## Changing capacity

A 1080p60 test pattern ran with automatic sizing and 2% loss. Host egress was capped at 20 Mbit/s
for 8 seconds, 3 for 9 seconds, then 20 for 15 seconds. Queue limits included propagation delay
and changed with the cap (185 and 42 packets). A pilot with 45 packets constrained the fast phase.

| Build | Worst gap, seed 63 / 67 | Final height, seed 63 / 67 |
|---|---:|---:|
| Rebuilt v0.16.0 | 1.18 / 1.75 s | 540 / 720 px |
| Browser + probes | 1.65 / 1.53 s | 720 / 720 px |

Cutting the minimum measurement window to 150 ms, queue threshold to 45 ms and settling time to
750 ms produced 404 refreshes in the slow phase versus 275 on the baseline for seed 67. The worst
gap was still 1.72 seconds. A one-frame NVENC buffer shortened the pilot's worst gap but ended at
360p. Relaxing parity protection also produced a 350 ms gap under random loss. Keep these as experiments.

## How to interpret the measurements

- Linux Xvfb and Openbox, RTX 4090 NVENC H.264, headless Chromium in a second container.
  A test adapter forwarded input to XTest on the isolated display. The [drag fixture](../tests/README.md#scrolling-and-dragging)
  used a real title bar, a 390 × 844 emulated phone at device scale 3, 3× zoom, 1080p, 60 fps,
  reduced colour, local pointer, UDP and no sound. No physical phone, display scanout or Wi-Fi was measured.
- Each direction had 35 ms delay with 3 ms jitter and either 2% independent loss or
  `loss gemodel 1% 30%` (about 3.2% long-run loss). Matching seeds 48 and 49 do not reproduce
  identical lost frames because packet counts and pacing differ. These are small exploratory samples.
- The browser sampled a coloured marker each refresh. Drift is horizontal distance between the
  rendered pointer hotspot and the grabbed point. Received traffic includes transport overhead,
  repairs and probes, with 180 ms before movement and 750 ms after release.
- A single random-loss comparison gave TCP 40 visible updates/s and 200 ms p95 delay versus
  UDP 53 and 100 ms. A 30 fps cap saved bandwidth but halved motion updates. With automatic
  colour, switching detail levels coincided with higher tail delays. Repeat with sustained scrolling
  and text editing before changing defaults.

## What to try next

1. Limit bytes in flight during a capacity drop. Measure delivery time per frame and separate queue
   growth from random loss before spending more on repairs. See [LADR](https://www.usenix.org/conference/nsdi26/presentation/wang-jing)
   and the [Network Delivery Time Control draft](https://datatracker.ietf.org/doc/draft-ageneau-ccwg-ndtc/).
2. Count padding, video and parity separately. Use [WebRTC's probe controller](https://chromium.googlesource.com/external/webrtc/%2B/lkgr/modules/congestion_controller/goog_cc/probe_controller.cc)
   as a reference for short probes. Test a quality ceiling for text and still regions as suggested by
   the [SAIL preprint](https://arxiv.org/abs/2607.11231). Measure text edges and colour as well as luma.
3. Keep frame-size-aware parity. Test burst-aware recovery within a strict display deadline.
   [Tooth](https://www.usenix.org/conference/nsdi25/presentation/an) studies per-frame redundancy.
   [Tambur](https://www.usenix.org/conference/nsdi23/presentation/rudow) spreads repairs across frames,
   which may delay an interactive desktop.
4. Confirm pacing on physical phones. [LoopTailor](https://www.usenix.org/conference/nsdi25/presentation/li-yang)
   identifies repeated refresh waits in mobile gaming. [Moonlight](https://github.com/moonlight-stream/moonlight-docs/wiki/Frequently-Asked-Questions)
   offers a similar latency versus buffering choice. These are design references only.
