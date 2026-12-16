# Agent Desktop Control

Several trusted agents can work concurrently on one Linux desktop with a shared
signed-in Chrome profile and native X11 windows. Each browser client gets its
own temporary pages, agents borrow messaging apps one at a time, multiple agents
can drive separate native windows (including `delivery_mode: "foreground"`), and
the person at the desktop can pause automation at any time.

For a complete workstation, see [agent-desktop-images](https://github.com/btli/agent-desktop-images).
It includes the X11 display, Chrome, Chrome DevTools MCP, a shared CuaDriver
daemon and launchers. The controller uses standard MCP over stdio and works with
Omnigent or other MCP clients.

## Operating model

Run a separate pair of MCP processes per client. Each browser process scopes
the page registry to its own Chrome target IDs and tracks popups through the
opener ID. Cookies, logins, service workers, drafts and account changes are
shared. An agent can mark a message read simply by opening a conversation.

| Tool | Behavior |
| --- | --- |
| `new_page` | Open a background tab. Use its explicit page ID for subsequent calls. |
| `new_window` | Open a separate visible blank window. Use `navigate_page` on its page. |
| `list_pages`, `take_screenshot` | Inspect pages visible to this client. |
| `claim_app`, `release_app` | Borrow a named app from `messaging.json` and leave it open. |
| `release_pages` | Close temporary pages and owned popups, keeping Chrome running. |
| `claim_window`, `release_window` | Cooperatively reserve a native X11 window (optionally tiling it `auto`/`left`/`right`). Window actions also auto-claim; expires after 30s idle. |
| `desktop_acquire`, `desktop_release` | Exception-only exclusive lease over the entire desktop for global coordinates, open menu chains, clipboard writes, scripts, or uninterrupted focus across calls. Expires after 30s idle. |

### Three-tier concurrency

1. **Concurrent (no desktop lock):** Background Chrome DevTools MCP tab calls
   and read-only CuaDriver observation tools (`list_windows`, `list_apps`,
   unoccluded `get_window_state`, `verify_state`, `zoom`, etc.) run concurrently
   across all agents.
2. **Window-scoped + queued foreground micro-lock (default for native input):**
   Targeted window actions (`click`, `type_text`, `press_key`, `hotkey`,
   `scroll`, `drag`, `invoke_menu`, `bring_to_front`, `set_window_frame`,
   window-scoped `run_steps`) automatically claim the target window (and take a
   shared PID lock so two agents can drive separate windows of the same process,
   such as two Chrome windows). Calls that need X11 foreground/stacking queue
   briefly on `fg.lock` for that single call (~50–500ms) while CuaDriver's
   `delivery_mode: "foreground"` atomically activates, injects, and restores
   focus. Occluded `get_window_state` captures automatically raise and restack
   the window under `fg.lock`.
3. **Exclusive desktop lease (exception):** `desktop_acquire` / `desktop_release`
   drains any in-flight micro-lock and blocks other foreground actions and
   window-raising Chrome calls (`new_window`, `claim_app`, `select_page` with
   `bringToFront: true`). Required only for desktop-scoped actions
   (`scope: "desktop"` / `target.kind: "desktop"`), raw global pointer tools,
   `clipboard_write`, and `run_script`; optional for sticky multi-call workflows
   such as open popup menus or file choosers.

Use `desktop-control pause` for human takeover and `desktop-control resume` to
hand back control. Pause preempts all tiers immediately.

A session ends when its stdio process disconnects. Its next client can reap
pages after a crash or deferred cleanup. Keep the runtime directory local,
private to the desktop user and shared across the client's processes.
The wrappers coordinate trusted tools. Anyone with shell access, unrestricted
CDP, native input or JavaScript can bypass the conventions. Never expose a
signed-in browser to an untrusted client.

## Build and test

Use a current stable Rust toolchain on Linux.

```sh
cargo test --locked
cargo build --release --locked
```

The Rust tests use fake targets, fake X11 display operations and a loopback
protocol stub. They require neither a desktop nor a browser.

## Integration

The image repository provides working launchers. For a custom installation,
run Chrome on X11 display `:1` using a dedicated persistent user-data directory,
with debugging bound to loopback on port 9222, and start a shared CuaDriver
daemon (`cua-driver serve --socket /tmp/desktop-runtime/cua-driver.sock`).
Set `DESKTOP_RUNTIME_DIR` to the shared runtime directory (default
`/tmp/desktop-runtime`, mode 0700). Store the X cookie in `Xauthority` there
and the D-Bus session address on one line in `cua-session`.

The browser relay **requires the scoped MCP adapter**. Apply it to a local
copy of the pinned package. Do not point the relay at an unmodified server.

```sh
npm install --prefix ./tools --ignore-scripts chrome-devtools-mcp@1.16.0
src=tools/node_modules/chrome-devtools-mcp/out/Default/gen/src
cp mcp/scope-pages.mjs "$src/"
python3 mcp/scope-mcp.py "$src"
node mcp/test_scope.mjs "$src"
```

Start each command below as its own stdio MCP server, using the unwrapped
driver binary pointed at the shared daemon socket:

```sh
desktop-control browser tools/node_modules/.bin/chrome-devtools-mcp \
  --browser-url=http://127.0.0.1:9222 --background-new-pages --page-id-routing
desktop-control mcp cua-driver mcp --socket /tmp/desktop-runtime/cua-driver.sock
```

For individual native commands, use `desktop-control run COMMAND [ARGS...]`.

## License

MIT for the original code in this repository. Chrome, CuaDriver and Chrome
DevTools MCP are separate projects with their own terms.
