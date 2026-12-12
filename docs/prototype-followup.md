# Recovery after packet loss · 12 December 2026

The reference is the [v0.16.0 Linux release](https://github.com/timongentzsch/remote-desktop/releases/tag/v0.16.0).
P1 through P3 are cumulative builds of v0.16.1-prototype.1 through .3. P3 is the
combined test build.

- [P1](prototype-benchmark.md) introduced touch drag pacing, pointer resynchronization,
  shorter UDP probes and temporary paired repair after a video gap.
- P2 samples the move count before copying X11 pixels. Windows keeps the count with the
  frame from the capture callback through scaling and re-encoding. A move count cannot
  guarantee the desktop has finished applying the move. Other platforms still sample on
  receipt of a frame. After a UDP gap the host pauses probes for two round trips, clamped
  to 250–1,500 ms, and discards the interrupted probe's measurements. P1 waited 1,500 ms.
- P3 lets the host cut the UDP rate after a 150 ms sample even during the settling period.
  This requires active video, round-trip time over 40 ms above the recent minimum and
  delivery below half of both the send rate and target rate.

## Window dragging

Seven seconds per trial, 3× zoom, emulated touch input, a real X11 window and a local
pointer. We ran seeds 143 and 144 for all four builds.

| Loss | Build | Delay ms | Drift px | Updates/s | Mbit/s | PSNR dB | Excess ms | Worst ms |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| Random | v0.16.0 | 99.9 | 0.9 | 56.3 | 3.80 | 54.2 | 68 | 150 |
| Random | P1 | 83.2 | 1.0 | 53.4 | 2.44 | 50.8 | 49 | 100 |
| Random | P2 | 83.1 | 0.9 | 53.3 | 2.34 | 50.9 | 44 | 100 |
| Random | P3 | 83.2 | 0.9 | 53.2 | 2.31 | 51.3 | 46 | 99 |
| Burst | v0.16.0 | 99.9 | 44.2 | 44.0 | 12.72 | 50.1 | 1,109 | 470 |
| Burst | P1 | 83.1 | 1.2 | 46.9 | 6.27 | 42.2 | 871 | 500 |
| Burst | P2 | 83.1 | 0.9 | 44.3 | 10.91 | 48.0 | 1,174 | 517 |
| Burst | P3 | 91.5 | 0.9 | 45.6 | 10.74 | 50.4 | 1,051 | 400 |

We also repeated seeds 103 and 104 from the earlier random-loss regression. P1 drift was
6.7 and 6.9 px. P2 and P3 measured 0.9 px in both. Over all four random-loss seeds P1 → P3
averaged 3.9 → 0.9 px of p95 drift and 83.2 → 87.3 ms median delay. One of P3's runs
took about one refresh longer.

The first P3 run on burst seed 143 switched from full to reduced colour and lost
synchronization. It had 58.7 px p95 drift and only one matched move. It is excluded from
the fixed-colour table and preserved in the benchmark bundle. We repeated it with
a longer page-load allowance and an explicit check of colour and pointer settings.
Two retries failed before streaming began. For the final retry we applied burst loss
just before Connect, after loading the page. The cause of the switch remains open.

## Browser scrolling and playback

Each trial lasted ten seconds under burst loss. Chromium scrolled text and code at
1,200 px/s. The [MDN flower clip](https://developer.mozilla.org/en-US/docs/Web/HTML/Reference/Elements/video)
played at 29.97 fps, scaled from 540p to 1080p. The table uses seeds 115 and 118 for
scrolling and 115 and 116 for video.

| Workload | Build | Updates/s | Mbit/s | PSNR dB | Excess ms | Worst ms |
|---|---|---:|---:|---:|---:|---:|
| Scroll | v0.16.0 | 51.9 | 12.48 | 46.5 | 1,193 | 400 |
| Scroll | P1 | 52.8 | 9.40 | 39.5 | 1,006 | 383 |
| Scroll | P2 | 55.5 | 10.18 | 44.8 | 653 | 437 |
| Scroll | P3 | 52.7 | 11.68 | 43.7 | 1,055 | 383 |
| Video | v0.16.0 | 25.4 | 2.15 | 37.8 | 1,462 | 583 |
| Video | P1 | 26.1 | 2.13 | 37.8 | 1,249 | 617 |
| Video | P2 | 24.5 | 2.16 | 37.5 | 1,782 | 633 |
| Video | P3 | 25.3 | 2.15 | 37.6 | 1,535 | 600 |

Adding seeds 145 and 146 for all three prototypes gave four scrolling pairs.
P3 improved the crop score over P1 on every seed (45.1 versus 39.8 dB on average)
at 11.34 versus 9.61 Mbit/s. It delivered 52.8 versus 52.9 updates/s. P2 performed
best on scrolling with 54.9 updates/s, 45.3 dB and 10.25 Mbit/s.

## Capacity drop

The host egress limit changed from 20 Mbit/s for 8 seconds to 3 for 9 seconds,
then 20 for 15 seconds. Full-screen motion, automatic size and colour, 2% random loss.
Each group reports updates/s during the slowdown, the longest gap in seconds over the
whole run and the final picture height in pixels.

| Build | 103 updates/s | Worst s | End px | 104 updates/s | Worst s | End px |
|---|---:|---:|---:|---:|---:|---:|
| v0.16.0 | 37.1 | 2.07 | 360 | 31.0 | 1.18 | 720 |
| P1 | 40.9 | 1.05 | 720 | 33.8 | 1.85 | 720 |
| P2 | 29.4 | 1.87 | 720 | 33.9 | 2.80 | 720 |
| P3 | 32.4 | 0.93 | 720 | 40.2 | 0.65 | 360 |

The faster rate cut shortened the longest gap in both P3 runs. On seed 104 P3
remained at 360p for all 15 seconds after capacity returned even though it delivered
60 updates/s. On that seed P2 and the release recovered to 720p. An earlier pilot
of the guard had maximum gaps of 0.80 and 0.90 seconds. Only the final build's
measurements appear in the table.

## Reading the results

- Same [setup and metrics](prototype-benchmark.md#scope) as before. Linux containers,
  RTX 4090 NVENC H.264, headless Chromium, 60 fps target, automatic bitrate, audio off.
  Motion tests used 1080p reduced colour. Each direction had 35 ± 3 ms delay with 2%
  independent loss or clustered loss. The first release attempt on burst drag seed 143
  timed out before streaming and was repeated with a longer startup allowance.
- Delay covers browser moves matched to a changed window position. Unmatched moves
  can hide stalls. Drift is horizontal error in CSS pixels. Excess time sums the portion
  of each gap beyond 50 ms. Worst gaps are maxima. Other metrics average per-run values.
  Crop PSNR is median luma fidelity on one small region. Higher is better. A stale
  frame may still score well.
- The video release results and the release and P1 capacity traces come from the
  previous benchmark. Other rows were measured this round. The samples are small.
  Matching seeds can still produce different lost frames. P3 ran last. These trials
  exclude physical touch and display latency, real Wi-Fi and other operating systems.
