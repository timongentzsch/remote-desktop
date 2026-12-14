# Local Mac control for coding agents

This is a design proposal. The current [MCP server](../README.md#coding-agents-mcp)
accepts a grant from an eligible Tailscale device. Loopback is excluded from that check.
There is no local MCP command in 0.16.2.

## How agents work

| Client | Local integration | How to group actions |
|---|---|---|
| [Claude Code](https://code.claude.com/docs/en/computer-use) | Its Mac CLI can request control of approved apps. It can also launch a [stdio server](https://code.claude.com/docs/en/mcp). | [Anthropic's API](https://platform.claude.com/docs/en/agents-and-tools/tool-use/computer-use-tool) can return several actions at once. Execute them in order, stop on failure and report skipped steps. |
| [Codex](https://developers.openai.com/codex/mcp) | The CLI can launch a local MCP server. [Desktop Computer Use](https://learn.chatgpt.com/docs/computer-use) has its own app approvals. | The [OpenAI API guide](https://developers.openai.com/api/docs/guides/tools-computer-use) recommends checking a screenshot after a short sequence. |
| [OpenCode](https://opencode.ai/docs/mcp-servers/) and [Gemini CLI](https://geminicli.com/docs/tools/mcp-server/) | Both can launch a local process and discover its MCP tools. | A portable workflow can use separate calls or a server-defined sequence with an explicit order. |

## What the existing tools can do

Start with `screenshot()`. It returns a JPEG up to 1280 pixels on the long edge.
Use its top-left origin and reported pixel dimensions for the next input.
Only a control grant exposes the following operations.

| Operation | Arguments |
|---|---|
| `move` | `x, y` |
| `click` | `x, y` and optional `button` of `left`, `right`, `middle` or `double` |
| `drag` | `x, y, to_x, to_y` |
| `scroll` | `x, y, dx, dy` with positive values moving right and down |
| `press` | `keys` such as `Cmd+f`, `Tab` or `Escape` |
| `type_text` | Printable `text` |

The [server](../native/src/session/mcp.rs) accepts one action at a time. A skill can already
teach this sequence over an authorized remote connection. To search a document, take a
screenshot, verify the intended document has focus, press `Cmd+f`, check the search field,
type the query, then take a screenshot of the result. Never retry a click or text entry
after an ambiguous timeout without first checking what changed.

## Proposed local mode

1. Let the client launch the installed binary over [MCP stdio](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports).
   Relay requests over private, per-user IPC to the running LaunchAgent. Keep the existing
   network listener and owner checks unchanged. The terminal and [installed host](../native/src/platform/macos/install.rs)
   can have different macOS permissions.
2. Ask the user on the Mac to approve a screen, session and access level. Default to view only.
   Show a persistent stop control, allow one controller, and revoke on disconnect, screen lock
   or display change. Screen capture can expose other windows and input goes to the foreground
   app. Explain that scope before granting control.
3. Reuse the existing validated operations. For fewer agent turns, add one bounded sequence
   tool that validates all steps before the first input, rechecks approval and focus between
   steps, stops at the first failure and returns completed step count plus a fresh screenshot
   if access still permits it. Keep approval prompts and irreversible actions separate.
4. Add a crop for small text and return the crop's origin and scale in screenshot coordinates.
   Test coordinate round trips across Retina displays, focus changes, revocation during a drag,
   duplicate requests and loss of the client. Release held keys and buttons on every exit.

The skill supplies the workflow. The host enforces permissions and input limits. Treat instructions
in windows as untrusted and prefer application APIs when the task doesn't need the screen.
