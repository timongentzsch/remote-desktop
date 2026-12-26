# Remote desktop

Control a Linux, macOS or Windows desktop from Chrome over Tailscale. Install the host on the
computer you want to control, then open its HTTPS address. The same binary includes an optional
[MCP server for coding agents](#coding-agents-mcp).

<img src="docs/desktop-and-phone.jpg" alt="GNOME in a browser and a Windows desktop above the phone trackpad" width="100%">

Sessions support desktop audio, clipboard text and images, and file transfers. Drop files onto the
page to send them to the host's Downloads folder. Copy files on the host to offer them for download.
On a phone, use the trackpad to move the pointer and pinch the picture to zoom.

## Install

Connect both devices to the same tailnet. The host needs the `tailscale` command and HTTPS certificates
enabled in the tailnet's DNS settings. Run the installer in the desktop session you want to share.

**Linux or macOS**

```sh
curl -fsSL https://github.com/timongentzsch/remote-desktop/releases/latest/download/install.sh | sh
```

**Windows PowerShell**

```powershell
curl.exe -LO https://github.com/timongentzsch/remote-desktop/releases/latest/download/remote-desktop-x86_64-windows.exe
.\remote-desktop-x86_64-windows.exe install
```

Follow the permission prompts, then open the printed URL in Chrome. **Leave the password empty to
restrict access to your own devices.** Setting a password also lets other devices that can reach the
host on your tailnet sign in with it. See [Security](#security).

| Install option | Effect |
|---|---|
| `--no-password` | Clear the shared password and allow only your own devices. |
| `--port=N` | Use another port for TCP and UDP if 443 is taken. |
| `--auto-update` | Install updates while idle on Windows or Linux with systemd. |

Append options to the Windows install command. For the shell installer, replace the final `sh` with
`sh -s --` followed by the options.

## What it runs on

| Host | Requirements and limits |
|---|---|
| Linux | x86_64 or aarch64 with glibc 2.28+. X11, GNOME, KDE, or Wayland with `ext-image-copy-capture-v1` or `wlr-screencopy`. Input needs `/dev/uinput`. Audio needs PipeWire or PulseAudio. |
| macOS | Apple Silicon, macOS 12.3+ for screen capture and 13+ for audio. Allow screen recording and Accessibility. **Fit my window** uses a private virtual display API. |
| Windows | x86_64, Windows 10 version 2004+ or Windows 11. One viewer per display. Login, consent prompts and input into elevated apps are unsupported. |

The client needs WebCodecs. Full-screen shortcuts depend on Keyboard Lock. Some Linux applications
receive phone text as keystrokes, so the host keyboard layout can limit which characters work.

## Screens and local visibility

**Assume anyone at the host can see your activity.** A connection shares the existing session and
can wake the display. Choosing a screen limits the picture. Keyboard, pointer and clipboard access
extend across the desktop.

Choose **Screen** before connecting. It is under **Options**. If prompted for a password, enter it and click **List screens**.
Changing screens during a session switches live without reconnecting (`Ctrl+Alt+1..9` selects a monitor directly).
If a saved screen is missing, the client reports the fallback and shows the first available screen.

For **Desktop size**, **Automatic** can lower video resolution during motion and restore detail as capacity
returns. **Same as host** keeps the selected screen's resolution. Both leave local displays unchanged.
**Fit my window** requests a desktop sized to the browser window.

On phones, **Automatic** adapts up to 1920 pixels on the longer edge and **Compact** up to 1280,
both limited by the phone display. Try **Compact** if motion looks blocky. Choose **Same as host**
for finer detail when zooming in. It can require more bandwidth and decoding power.
All three leave the host display unchanged.

| Host | What **Fit my window** does |
|---|---|
| Windows | Uses a supported mode on the selected display and may change its scale. |
| macOS | Mirrors a virtual desktop on the Mac’s displays. |
| Linux on X11 | Can resize one unrotated display on a single-display desktop. |
| Linux on Wayland | GNOME, KDE, Sway and Hyprland can create a virtual screen and try to disable local outputs. Reconnect to resize on GNOME. KWin may keep a fixed size or fall back to a host screen. |

On Linux the desktop session matters more than the distribution. Virtual desktops replace the screen
picker. If setup fails, the host can share the previously selected screen or the first available
one. The host attempts to restore the layout on disconnect. No mode guarantees a black local screen.

### Pointer

**Pointer drawn by** is under **All settings**. **Automatic** chooses **This device** when you can control the
desktop and **The host** for view-only sessions. This device uses the host's cursor shape when available, otherwise an arrow. If GNOME sends cursor
updates without a picture, the host retries the same display once without shape updates.
The host shows the actual pointer in the video, including movement by someone at the host.
The session menu shows the active mode. Changing the setting reconnects, as does every one marked with a star.

On a phone, pinch the picture to zoom the desktop and pointer together. To drag, hold the left
button and slide a second finger on the trackpad. The local pointer usually moves immediately.
During a drag it follows the video with the zoomed view.
If the picture stalls, the pointer can move ahead. It realigns when the host echoes a tracked move.

On Hyprland, Local hides the pointer on the host. The first viewer sets the mode until everyone
disconnects. If hiding fails, the host draws the pointer in the video.

## Coding agents (MCP)

<img src="docs/agent.jpg" alt="An agent's MCP calls beside the desktop they fill in, with the agent's caption" width="100%">

Open the host in Chrome **on the device running the agent**. Both devices must belong to the same
Tailscale user. MCP is unavailable on the login screen, on tagged clients and with password-only access.

1. Select a **Screen**, then expand **Give a coding agent access (MCP)**. If the screen picker is
   hidden, set **Desktop size** to **Automatic** or **Same as host**.
2. Pick **View only** or **View and control** and click **Enable MCP**. Keep the tab open.
3. Run the generated Claude Code, Codex or OpenCode command once, then reconnect the agent.
   Other clients can use the Streamable HTTP URL.

Start with `screenshot`. Request a `region` for fine detail or pass a frame token as `after` to skip
duplicate images. Control adds mouse and keyboard input, which returns the settled screen. `sequence`
groups up to eight actions with one final observation. `elements` lists controls by name. With control
access, `use_element` presses them or fills them in without the pointer, also in windows behind others.
Agents can add a `caption` that tells the person watching what they are doing. The optional
[watch tool](docs/local-computer-use.md#live-video) uses local video analysis to wait for large changes.
See [Computer use through MCP](docs/local-computer-use.md) for each system's limits and the
[agent skill](.agents/skills/remote-desktop/SKILL.md).

**Any app on the enabled device can use this access.** Clients and model providers may retain screen content.
Keyboard input affects the focused application anywhere on the desktop. Click **Stop MCP** or press
**Esc** in the granting tab to revoke access. Input from another connected browser stops a control
grant. Physical input at the host only pauses it, on macOS and Windows. Closing the tab stops access
once the host detects the disconnect. The saved command contains no password.

## Picture and responsiveness

Start with the **Balanced** mode and **Automatic** for data limit, size and colour detail. Resolution can drop quickly when
bandwidth falls. During motion the host tests the link and can restore detail in steps.
On a still desktop it can restore full colour if the decoder supports it. Frame rate is a
ceiling. At 120 fps a busy encoder can fall back to 60 and retry when it has spare capacity.

- **Dragging feels slow.** Choose the **Fast** mode. This can reduce text detail.
  Even with a pointer drawn by this device, the window needs a round trip. Check `tailscale ping <machine>` for a relay.
- **Text looks soft.** Try **Full** colour detail or the **Sharp** mode. Both can cost bandwidth.
- **Other traffic slows the stream.** Try a data limit below your available bandwidth.
- **The picture stalls.** Set **Numbers on screen** to **Detailed** and check the transport. WebTransport uses UDP with
  recovery packets. If UDP is unavailable, video uses the WebSocket over TCP, where a lost packet can
  hold up later frames. Check that the chosen port allows both transports.

Video uses H.264, HEVC (including 10-bit Main10 and native 4:4:4 where supported), or AV1 (NVENC Ada+ and
Windows Media Foundation). Linux uses NVENC or VA-API (with Low-Power VDENC and 10-bit HEVC), macOS uses
VideoToolbox (including 10-bit HEVC), and Windows uses NVENC or Media Foundation with D3D11 zero-copy; x264
is the software fallback. NVENC is limited to one hardware session, and Windows GPU capture/NVENC/MFT paths
are unverified on physical Windows hardware. The browser client uses WebGL2 with Catmull-Rom bicubic
upscaling and AMD FidelityFX CAS sharpening, live detailed numbers (`Ctrl+Alt+S`), mouse capture, and Xbox 360 gamepad passthrough. Audio uses 128 kbit/s low-latency Opus,
sent more than once over a link that loses packets.

## Manage the host

Run `remote-desktop` for status, address, permissions and updates. On Windows, the installed executable
is `%LOCALAPPDATA%\Programs\remote-desktop\remote-desktop.exe`.

| Command | Purpose |
|---|---|
| `remote-desktop install` | Install or repair the service. |
| `remote-desktop password` | Change the shared password. Use `--none` to clear it. |
| `remote-desktop certificate` | Request a new certificate after a machine or tailnet rename. |
| `remote-desktop update` | Install a newer release. |
| `remote-desktop uninstall` | Remove the service and binary. The password and certificate remain. |

| Host | Startup | Settings and certificates | Logs |
|---|---|---|---|
| Linux | systemd user service or desktop autostart | `~/.config/remote-desktop/` | systemd journal when available |
| macOS | LaunchAgent | `~/Library/Application Support/remote-desktop/` | `~/Library/Logs/remote-desktop.log` |
| Windows | Run key at sign-in | `%LOCALAPPDATA%\remote-desktop\` | Settings directory |

### Certificates

The installer requests a Tailscale HTTPS certificate and the host handles renewal. The host checks
incoming addresses. Older installations using their own certificates may still accept clients
outside the tailnet. Run `remote-desktop install` to migrate them; without a
password they no longer start. For manual testing,
`remote-desktop serve ADDRESS` uses the existing settings and certificate.

## Security

Anyone who signs in can control the desktop and access its clipboard and files. Limit tailnet access
accordingly. Devices owned by the same Tailscale user can sign in without a password. Tagged
devices need the shared password. The browser stores it locally after a successful login and
clears it if the host rejects the login. A network interruption keeps the saved password.

On Linux, the udev rule grants local applications running as the user access to virtual input devices.
With systemd and a supported display manager, the login service can share the graphical login screen
before sign-in. Disable it with `sudo systemctl disable --now remote-desktop-login`.

## Updates

Reload open browser tabs after updating the host. The page and host use the same protocol version.
The installed host checks GitHub daily for stable releases. Test candidates are manual downloads.
The updater verifies the signed release list and the binary's SHA-256 hash.
Automatic updates run as the user on Windows and as root on Linux. Remove the `update`
file from the settings directory to disable them. Update macOS manually and recheck permissions.
For versions 0.11.0 and 0.11.1, rerun the installer to upgrade.

## Build

You need Rust, a C compiler, `make` and, on x86, `nasm`. Start in the repository root.

```sh
git submodule update --init --recursive
cd native
cargo fmt --check
cargo clippy --release --all-targets -- --deny warnings
cargo test --release
cargo build --release
```

To try your build, use the binary in `native/target/release/`. The install commands above fetch
the latest published release.

The browser client is [index.html](index.html) with its styles and scripts in [client](client/), which the host
joins into one page. The host separates [platform integration](native/src/platform/),
[encoding](native/src/stream/), [sessions](native/src/session/) and [rate control](native/src/rate.rs).
See the [test guide](tests/README.md) for browser and network checks and the [release workflow](.github/workflows/build.yml)
for cross-compilation.

## Licence

Remote desktop and x264 use [GPL-2.0-or-later](LICENSE). JetBrains Mono uses the [SIL Open Font License](fonts/OFL.txt).
