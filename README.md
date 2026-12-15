# Agent Desktop Control

Several trusted agents can work in one signed-in Chrome profile on a Linux
desktop. Each agent gets its own temporary pages. Agents borrow an existing
messaging app one at a time. The person at the desktop can pause automation.

For a complete workstation, see [agent-desktop-images](https://github.com/btli/agent-desktop-images).
It includes the X11 display, Chrome, Chrome DevTools MCP and CuaDriver. The
controller uses standard MCP over stdio and works with Omnigent or other MCP clients.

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
| `desktop_acquire`, `desktop_release` | Reserve native input for an observation and action sequence. |

Browser calls can overlap across clients. A native lease excludes browser
calls and other native clients. The lease expires after 30 idle seconds.
Re-observe after acquiring it. A busy result means to retry later. Use
`desktop-control pause` for human takeover and `desktop-control resume`
to hand back control. An interrupted MCP client may need to reconnect.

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

The Rust tests use fake targets and a loopback protocol stub. They require
neither a desktop nor a browser.

## Integration

The image repository provides working launchers. For a custom installation,
run Chrome on X11 display `:1` using a dedicated persistent user-data directory,
with debugging bound to loopback on port 9222. Use a single writer per profile.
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

The build-time patch checks each insertion point and fails on upstream drift.
The Node check exercises the actual registry with fake targets. Start each
command below as its own stdio MCP server, using the unwrapped driver binary.

```sh
desktop-control browser tools/node_modules/.bin/chrome-devtools-mcp \
  --browser-url=http://127.0.0.1:9222 --background-new-pages --page-id-routing
desktop-control mcp cua-driver mcp
```

For individual native commands, use `desktop-control run COMMAND [ARGS...]`.
Use the native MCP lease for operations that span multiple calls.

## License

MIT for the original code in this repository. Chrome, CuaDriver and Chrome
DevTools MCP are separate projects with their own terms.
