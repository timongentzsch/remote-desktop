# Computer use through MCP

Use the [connect screen](../README.md#coding-agents-mcp) on the agent's device. Choose
a physical screen and start with **View only**. Keep the granting tab open. The
[agent skill](../.agents/skills/remote-desktop/SKILL.md) describes the workflow.
[Codex](https://developers.openai.com/codex/skills) discovers the skill inside this
repository. Other agents can use the same MCP tools without installing a skill.

## On the Mac running the agent

Try the host's Tailscale HTTPS name. The page offers MCP only when Tailscale identifies
the connection as an eligible owner device. Same-machine identification can vary.
The server excludes loopback. There is no separate local command or password-based
MCP login. If the panel is absent, use an eligible second device.

The grant covers all apps on that device. Screen capture includes other windows on
the selected screen and keyboard input follows desktop focus. A screen selection
does not isolate apps. The client and model provider may retain screenshots.
Use **Stop MCP** or press **Esc** in the granting tab to revoke access. Input from
a connected browser viewer ends a control grant, including its video stream.
View-only grants remain active. Physical input at the host does not revoke access.

## Observe, act, verify

Take a screenshot first. Use its top-left origin and reported dimensions, even on a
Retina display. The host returns a JPEG up to 1280 pixels on the long edge and a
frame token. If you expect an update, pass the token to `screenshot` as
`{"after":"0123456789abcdef"}`. If the frame still matches, the host waits up to
three seconds for a change and returns it once the screen is still. An unchanged result
contains only text. Use a plain `screenshot` when you need an unconditional image.

For small print, request `{"region":{"x":125,"y":80,"width":250,"height":100}}`.
The host crops the original pixels before shrinking. Use the **full** screenshot's
coordinates for all input, even after a crop. To wait for a small field to change,
repeat the same region with its token as `after`.

Every input tool returns the screen it led to. The host gives the application 300 ms
to react and waits until the screen has been still for 150 ms, for two seconds at most.
For something slower, call `screenshot` with the returned token as `after`.

On Hyprland and Sway a full picture comes with a `Keyboard focus` line: the title and program of the
window that typing goes to. If that window is on a screen you did not grant, the line only says so.

| Tool or sequence step | Arguments |
|---|---|
| `move` | `x, y` |
| `click` | `x, y`, optional `button` of `left` (default), `right`, `middle`, `double` or `triple` |
| `drag` | `x, y, to_x, to_y` with optional `via` array of up to 64 intermediate `{"x":10,"y":20}` points, left button held |
| `scroll` | `x, y, dx, dy` with integer deltas from −4000 to 4000, positive right and down |
| `press` | `keys` such as `Cmd+f`, `Tab` or `Escape`, up to five distinct keys. Optional `ms` from 1 to 1000 holds the chord |
| `type_text` | `text` of 1–4000 characters. A line break presses Enter, a tab presses Tab |
| `wait` | `ms` from 1 to 1000 |

For `click`, `drag` and `scroll`, optional `modifiers` holds a chord such as
`Ctrl+Shift` during that action. Use `Ctrl`, `Shift`, `Alt` or `Meta` (`Cmd` on Mac).
The host releases the keys and buttons even if a hold or drag is interrupted.

In control mode, `sequence` accepts one to eight steps. For example, after confirming
the intended Mac document is focused, search in it and check the resulting image.

```json
{"actions":[{"type":"press","keys":"Cmd+f"},{"type":"type_text","text":"invoice"}]}
```

The server validates the whole group before sending input, rechecks access and
display selection between steps, and returns the completed count and one fresh
screenshot. Optionally include `after` alongside `actions` to wait for a change
from your previous full image. If unchanged you get the count and text only.
Use one call at a time. Sequences cannot nest or contain screenshots.
Steps follow each other at once. Add a `wait` where the next one needs the application
to have reacted. Verify focus after navigation and before typing. Keep irreversible
actions separate for approval.

On interruption, later steps are skipped. Earlier actions may already have taken
effect. Check the screen again before retrying. If the display changes, stop and
grant a new session.

## Live video

On the connect screen, select **Allow live video for compatible agents** before
enabling MCP. This is off by default. The client must open the feed explicitly.
View-only mode still blocks input. Stop MCP to end the feed and the grant.

### Local watch tool

If you have Node.js 22+ and FFmpeg 5.1+ on the agent device, select **Add the local
watch tool**, download [live-mcp.mjs](../tools/live-mcp.mjs) from the trusted host
and review it. The generated command assumes `$HOME/Downloads/live-mcp.mjs` in
a POSIX shell or PowerShell. Adjust the path if you moved the file. Use this
stdio configuration in place of the HTTP entry for that host. Reconnect the
agent after enabling live video so it can discover `watch`.

- Call `watch({})` before an expected transition. The first call opens the video
  stream and returns a full screenshot. The stream continues while actions run.
- Call `watch({"ms":1500})` for the next change. The timeout is 1–5000 ms and
  defaults to 1000. A broad change returns a new host screenshot. A timeout
  returns text only. The adapter closes video 30 seconds after the last watch.
- The adapter compares 128 × 72 grayscale thumbnails in memory. It triggers when
  at least 1% of samples differ by 24 or more brightness levels. It can miss
  small text and colour changes or react to unrelated animation. Verify decisions
  with `screenshot`. The live feed consumes bandwidth while open.

### Video transport

The [MCP tools specification](https://modelcontextprotocol.io/specification/2025-11-25/server/tools)
supports image results. Continuous video uses a separate extension. A native client
can look for `capabilities.experimental.desktopVideo` in the initialize response.
On the same HTTPS origin, POST `{}` as `application/json` to the advertised
`/mcp/live` path. The response is a video-only FLV stream carrying H.264. It uses
the selected screen and includes the pointer. One stream per grant can run
alongside MCP actions. Closing the video connection leaves the grant active.

Only clients on the granted device can open the stream. Browser requests with
an Origin header are rejected. Standard MCP setup commands alone do not give a
client a video decoder. Use screenshots for decisions and coordinate mapping,
since the encoder can round the video dimensions. Avoid saving or forwarding
frames unless requested.

## How this compares with other clients

[OpenAI Skydive](https://openai.com/index/meet-skydive/) streams desktop video during
actions. Its [Mac controls](https://help.openai.com/en/articles/20001745-using-skydive-on-your-mac)
distinguish temporarily interrupting input from stopping the task. Our host can
stream to a compatible client. It does not automatically send video to a model.

The [OpenAI computer tool](https://developers.openai.com/api/docs/guides/tools-computer-use)
groups mouse and keyboard actions before a screenshot.
[Anthropic's computer tool](https://platform.claude.com/docs/en/agents-and-tools/tool-use/computer-use-tool#batch-actions)
also supports ordered groups and reports skipped steps. The MCP sequence follows
that pattern with its own schema. It cannot run arbitrary code, hold keys across
steps or detect which app has focus. Translate multi-point paths to `drag` with
`via`. The host has no dedicated shell, file or clipboard tools.
