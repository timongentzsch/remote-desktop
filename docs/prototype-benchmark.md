# Combined prototype vs v0.16.0

The [follow-up comparison](prototype-followup.md) revisits scrolling quality and cursor tracking.
The results below are for the first prototype.

12 December 2026 · [Published Linux build](https://github.com/timongentzsch/remote-desktop/releases/tag/v0.16.0)
→ v0.16.1-prototype.1. Both binaries served their own browser client.

**Verdict.** The clearest gain is lower drag delay. Burst-loss cursor drift improved,
but random-loss tracking got worse. Scrolling and video need separate quality checks.
Keep this build experimental while investigating text detail and long pauses.

The prototype skips a refresh wait during steady touch drags and resynchronizes the pointer
after a stall. It shortens UDP bandwidth probes, pauses padding during recovery and shares
a repair packet across eligible video pieces for three seconds after a gap. See the
[earlier experiments](streaming-experiments.md) for the alternatives and their tradeoffs.

## Window dragging

Seven seconds at 3× zoom. Figures are means of two runs per build, except the longest gap,
which is the maximum. Arrows go from release to prototype throughout.

| Link | Median move delay (ms) | Updates/s | Received Mbit/s | p95 drift (CSS px) | Longest gap (ms) |
|---|---:|---:|---:|---:|---:|
| Clean | 33.2 → 16.5 | 54.7 → 58.8 | 2.25 → 2.50 | 0.9 → 0.9 | 34 → 33 |
| Random loss | 99.9 → 83.2 | 56.1 → 49.0 | 3.68 → 2.94 | 0.9 → 7.1 | 148 → 111 |
| Burst loss | 99.9 → 83.3 | 44.6 → 46.6 | 14.09 → 8.87 | 44.8 → 3.7 | 383 → 433 |
| Random, capped at 4 Mbit/s | 116.5 → 92.2 | 53.5 → 49.8 | 2.38 → 2.25 | 3.9 → 3.9 | 164 → 154 |
| Random, automatic colour | 99.9 → 85.2 | 53.9 → 48.4 | 8.00 → 7.76 | 0.8 → 0.8 | 133 → 293 |

Delay measures browser moves matched to a changed window position on refresh. Unmatched
moves during a stall can hide long delays. The burst trials had 256 matches on the release
and 648 on the prototype. Excess gap time fell from 1,259 to 745 ms per run, counting only
the part of each interval beyond 50 ms. All drops were within 1.2 CSS pixels after 750 ms.
The moving text crop averaged 53.1 dB on both builds under random loss. At 4 Mbit/s it
fell from 42.5 to 41.7 dB.

## Continuous motion

Each workload ran for ten seconds twice per build and link. We added two burst-loss scroll
runs per build after seeing a large quality difference. An update is a browser refresh with at
least one new draw. A repeated video frame can count. Excess time and maximum gap are
in milliseconds.

| Workload and loss | Updates/s | Received Mbit/s | Excess time | Max gap | Crop PSNR (dB) |
|---|---:|---:|---:|---:|---:|
| Video, random | 30.1 → 30.0 | 2.11 → 2.11 | 5 → 2 | 50 → 51 | 40.3 → 40.1 |
| Video, burst | 25.4 → 26.2 | 2.15 → 2.15 | 1,462 → 1,246 | 583 → 667 | 37.8 → 37.9 |
| Browser scroll, random | 59.8 → 60.0 | 5.50 → 4.99 | 0 → 0 | 44 → 30 | 46.8 → 46.2 |
| Browser scroll, burst | 50.4 → 52.6 | 12.59 → 9.47 | 1,362 → 1,064 | 467 → 438 | 45.8 → 37.7 |
| Mixed, random | 59.8 → 58.3 | 13.46 → 12.00 | 1 → 0.5 | 52 → 51 | — |
| Mixed, burst | 54.4 → 54.2 | 13.29 → 11.41 | 811 → 802 | 483 → 400 | — |

The prototype used less bandwidth and delivered more updates in all four burst scroll
pairs. It also scored lower on text detail in all four. Scores fell from 46.2 to 25.4 dB
on seed 115 and from 46.5 to 36.9 on seed 118. The other two losses were about 1 dB each.
This rules out treating the bandwidth savings as free. The combined test cannot isolate
which change caused the regression.

- Video used [MDN’s flower clip](https://developer.mozilla.org/en-US/docs/Web/HTML/Reference/Elements/video)
  at 29.97 fps, scaled from 540p to fill the screen. The host browser scrolled a page of
  prose and code at 1,200 px/s in alternating directions. These tests used fresh seeds 115
  and 116, with 117 and 118 for the extra scrolling runs. They measure streaming during motion. The page drove scrolling locally.
- Every tenth updated refresh, a 288 × 180 crop was compared with the closest reference
  video frame or text position. The table averages each run’s median luma PSNR. Higher
  means less spatial error in that crop. It cannot capture staleness or overall readability.
- The mixed loop combined dragging, scrolling and synthetic motion. Automatic size and
  colour produced 450p throughout. The prototype used 14% less bandwidth during bursts
  with similar update counts. It reported six gaps versus five on the release.

## Adaptive resolution

A 1080p60 test pattern ran under random loss with automatic size and colour. The host
egress cap changed from 20 Mbit/s for 8 seconds to 3 for 9 seconds, then 20 for 15 seconds.
Queue limits were 185, 42 and 185 packets. Cap changes have a small polling delay.

| Seed | Updates/s during slowdown | Longest gap (s) | Final height | Received Mbit/s over 32 s |
|---|---:|---:|---:|---:|
| 103 | 37.1 → 40.9 | 2.07 → 1.05 | 360 → 720 | 5.69 → 8.51 |
| 104 | 31.0 → 33.8 | 1.18 → 1.85 | 720 → 720 | 7.12 → 7.13 |

Both builds dropped to 360p. After the cap lifted, the prototype reached 720p by the
eighth and eleventh one-second samples. The release stayed at 360p in one run and reached
720p by the twelfth sample in the other. Neither returned to 1080p in the time available.

## Scope

- Linux Xvfb and Openbox, RTX 4090 H.264 NVENC, separate headless Chromium 156 client,
  WebTransport, 60 fps target, automatic bitrate and audio off. Drags used a real Tk window
  with a test input adapter on the isolated display and a 390 × 844 emulated phone at 3×
  device scale. These tests exclude physical touch, display scanout and Wi-Fi contention.
- Each direction used 1 ms delay on clean links or 35 ± 3 ms with 2% independent loss or
  clustered loss (`netem loss gemodel 1% 30%`). The capped drag limited both directions.
  Drags, scrolling and playback used 1080p reduced colour unless specified. Received traffic
  includes protocol overhead, repairs and padding.
- We reversed build order for the second seed and repeated that pattern for extra trials. Matching seeds do not guarantee
  identical packet losses. Playback phases differed. One prototype burst trial timed out
  loading the mixed test page before measurement. The runner then allowed 35 seconds
  for startup. These are short runs on a single system.
