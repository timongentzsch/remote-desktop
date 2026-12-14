# Streaming release checks

Compare the candidate with [v0.16.0](https://github.com/timongentzsch/remote-desktop/tree/8980f635dd5b591fa9acc674a475dd1e0ad1cc20).
[PR #4](https://github.com/timongentzsch/remote-desktop/pull/4) tracks the measurements and open issues.
Use the [test guide](../tests/README.md) for commands.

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
- **Pacing.** At 120 fps, switch between slow and fast motion. Separate capture, decode and
  browser refresh rates. Check that a slow source does not cap the next gesture at 60 fps.
- **Capacity.** Measure startup under load and after idle. Vary RTT and bandwidth together.
  Record the first sustained resolution increase after capacity returns. Include a second
  drop at the smallest size. Check that an RTT decrease alone cannot raise the bitrate.
  During sustained motion, step from 20 to 3 and back to 20 Mbit/s. Record visible
  updates, gaps, relative frame age and resolution after recovery. Check text after motion stops.
  On a high-delay link with a shallow queue, step from 12 to 4 and back to 12 Mbit/s. Check
  the longest gap across the cut even if RTT stays flat. Repeat with 30 fps video at 20, 1.5
  and 20 Mbit/s. Test TCP separately at 12, 1.5 and 12 Mbit/s. Include the first bitrate
  probes after the drop when measuring pauses and frame age.
- **Image quality.** Compare identical crops against the matching source frames while scrolling
  text and playing video. Report receive rate including probes and repairs. A higher PSNR on
  fewer frames can hide stalls.
- **Endurance.** During long playback track resolution, stalls and memory. After repeated logins
  compare idle memory, open files and threads. Check audio gap duration and interruption count
  with and without motion. Reorder UDP audio bundles and drop consecutive packets.

## Publishing

Match the tag to the version in `native/Cargo.toml`. A candidate tag such as `v0.16.1-rc.12`
publishes only the portable binaries as a prerelease. Check that the previous stable release
still serves the installer and signed update manifest. Run the same checks on the stable build
before tagging it.

## Scope

Use isolated Linux X11 and Chromium containers with a 1080p source. Compare x264 and NVENC
with H.264 and audio off. Include jitter, asymmetric links and bandwidth changes with both
random and burst loss. Match seeds across builds and vary run order. Packet timing can differ.
Browser refresh measurements exclude physical input and panel latency. Windows capture smoke
tests, mobile emulation and simulated loss each cover only part of a real session.

[Earlier experiments and rejected variants](https://github.com/timongentzsch/remote-desktop/tree/6783e72758bc11280cd5742a556035923bdf948d/docs)
are preserved with the build they describe.
