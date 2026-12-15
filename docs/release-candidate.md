# Streaming release checks

Record the baseline and candidate binary hashes, encoder and transport. Alternate build order
using the same workload and network seed in each pair. See the [test guide](../tests/README.md).

## What to check

- **Connection.** A failed socket gets one retry before login. An explicit refusal clears the
  saved password. A dropped connection keeps it. Test interrupted login and reconnect during a drag.
- **Video recovery.** Drop a configuration, reorder frames and switch between UDP and TCP.
  Over UDP, deliver a decoder reset with its first picture. Check recovery using that picture
  as a reference. On NVENC H.264, check that playback restarts at a keyframe. Measure draws
  after loss, since accepting a frame does not guarantee presentation. Reload tabs after upgrades.
- **Input.** Measure move-to-refresh time alongside the match count and longest gap. At 3× zoom,
  compare the pointer, window and intended target after release. A host movement tag records
  injected input. A window manager can still paint later. Repeat a drag after Auto has restored
  full colour on an idle desktop. During a burst of loss, check that the pointer follows the
  newest presented position and that it still moves if the desktop stops responding.
- **Displays.** On a two-monitor GNOME desktop, leave the first screen idle. Verify that the
  default, second and missing monitor choices show the expected picture with a local pointer.
  A retry must stay on the selected display. Check the streamed pointer separately.
- **Pacing.** Play 30 fps motion at 60 and 120 fps limits, then drag. Deliver several frames
  together after a stall. Check for stale positions and missed refreshes. Measure capture,
  decode and browser refresh separately.
- **Capacity.** Measure startup under load and after idle. Vary RTT and bandwidth together.
  Record the first sustained resolution increase after capacity returns. Include a second
  drop at the smallest size. Check that an RTT decrease alone cannot raise the bitrate.
  During sustained motion, step from 20 to 3 and back to 20 Mbit/s. Record visible
  updates, gaps, relative frame age and resolution after recovery. Check text after motion stops.
  On a high-delay link with a shallow queue, step from 12 to 4 and back to 12 Mbit/s. Check
  the longest gap across the cut even if RTT stays flat. Repeat with 30 fps video at 20, 1.5
  and 20 Mbit/s. Test TCP separately at 12, 1.5 and 12 Mbit/s. Include the first bitrate
  probes after the drop when measuring pauses and frame age.
- **Image quality.** Compare brightness and colour on matching source frames while scrolling
  text and playing video. Report rejected frame markers, draw gaps and receive rate including
  probes and repairs. A higher PSNR on fewer frames can hide stalls.
- **Endurance.** During long playback track resolution, stalls and memory. After repeated logins
  compare idle memory, open files and threads. Check audio gap duration and interruption count
  with and without motion. Reorder UDP audio bundles and drop consecutive packets.

## Publishing

Match the tag to the version in `native/Cargo.toml`. A candidate tag such as `v0.16.1-rc.12`
publishes only the portable binaries as a prerelease. Check that the previous stable release
still serves the installer and signed update manifest. Run the same checks on the stable build
before tagging it.

## Scope

Run timing tests in isolated Linux containers with X11 and Chromium. Include 1080p and
high-resolution sources. Compare x264 with available H.264 hardware encoders and identify
each device. Test jitter, asymmetric links, bandwidth changes and burst loss with audio off.
Use other platforms for UI and functional checks. Browser refresh measurements exclude
physical input and panel latency.

[Earlier experiments and rejected variants](https://github.com/timongentzsch/remote-desktop/tree/6783e72758bc11280cd5742a556035923bdf948d/docs)
are preserved with the build they describe.
