# Streaming release checks

Compare the candidate with [v0.16.0](https://github.com/timongentzsch/remote-desktop/tree/8980f635dd5b591fa9acc674a475dd1e0ad1cc20).
[PR #4](https://github.com/timongentzsch/remote-desktop/pull/4) tracks the measurements and open issues.
Use the [test guide](../tests/README.md) for commands.

## What to check

- **Connection.** A failed socket gets one retry before login. An explicit refusal clears the
  saved password. A dropped connection keeps it. Test interrupted login and reconnect during a drag.
- **Video recovery.** Drop a configuration, reorder frames and switch between UDP and TCP.
  Each new configuration starts a fresh reference chain. Clients that negotiate paired repair can
  use a neighbouring frame to recover a missing packet for three seconds after a reported gap.
- **Input.** Measure move-to-refresh time alongside the match count and longest gap. At 3× zoom,
  compare the pointer, window and intended target after release. A host movement tag records
  injected input. A window manager can still paint later.
- **Capacity.** During sustained motion, step from 20 to 3 and back to 20 Mbit/s. Record visible
  updates, gaps, relative frame age and resolution after recovery. Check text after motion stops.
  Test TCP separately because its delivery feedback comes from the browser.
- **Image quality.** Compare identical crops against the matching source frames while scrolling
  text and playing video. Report receive rate including probes and repairs. A higher PSNR on
  fewer frames can hide stalls.

## Scope

The Linux benchmark uses isolated X11 and Chromium containers, NVENC H.264 at 1080p, and no
audio. Network impairment adds 35 ± 3 ms each way with either 2% random loss or bursts
(`netem loss gemodel 1% 30%`). Seeds match across builds, but packet timing can differ.
Browser refresh measurements exclude physical input and panel latency. Windows capture smoke
tests, mobile emulation and simulated loss each cover only part of a real session.

[Earlier experiments and rejected variants](https://github.com/timongentzsch/remote-desktop/tree/6783e72758bc11280cd5742a556035923bdf948d/docs)
are preserved with the build they describe.
