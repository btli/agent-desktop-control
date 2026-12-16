#![forbid(unsafe_code)]

use crate::browser::BrowserSession;
use crate::locks::{self, ClaimTarget, FG_WAIT, WindowClaims};
use crate::x11::{DisplayOps, RestackRestore, TileSlot, X11Display};
use crate::{STOP, paused};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::Child;
use std::sync::{
    atomic::Ordering,
    mpsc::{self, SyncSender},
};
use std::thread;
use std::time::{Duration, Instant};

const IDLE: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(100);
const PAUSED: &str = "Desktop paused for human use.";
const EXCLUSIVE_REQUIRED: &str = "This global desktop action requires desktop_acquire first (release with desktop_release afterward).";

fn native_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "claim_window",
            "description": "Cooperatively reserve a native window for multi-agent work, optionally tiling it so it stays unoccluded. Window actions also auto-claim; expires after 30s idle.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": {"type": "integer", "minimum": 1},
                    "pid": {"type": "integer", "minimum": 1},
                    "tile": {"type": "string", "enum": ["auto", "left", "right"]}
                },
                "required": ["window_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "release_window",
            "description": "Release a claimed native window (or all windows claimed by this session if window_id is omitted).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "window_id": {"type": "integer", "minimum": 1}
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "desktop_acquire",
            "description": "Acquire exclusive control of the entire desktop (exception path). Use only when you need desktop-wide coordinates, open menu chains, clipboard writes, scripts, or uninterrupted focus across calls. Expires after 30s idle.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        }),
        json!({
            "name": "desktop_release",
            "description": "Release exclusive desktop control immediately after your sequence, including on error.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        }),
    ]
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum NativeTier {
    Concurrent,
    WindowObserve {
        window_id: u64,
        pid: Option<u32>,
    },
    WindowAction {
        targets: Vec<ClaimTarget>,
        needs_fg: bool,
    },
    ExclusiveOnly,
}

fn is_desktop_scoped(args: &Value) -> bool {
    args.get("scope").and_then(Value::as_str) == Some("desktop")
        || args.pointer("/target/kind").and_then(Value::as_str) == Some("desktop")
}

fn positive_u64(v: Option<&Value>) -> Option<u64> {
    v.and_then(Value::as_u64).filter(|&n| n > 0)
}

fn positive_u32(v: Option<&Value>) -> Option<u32> {
    positive_u64(v).and_then(|n| u32::try_from(n).ok())
}

fn extract_target(args: &Value) -> Option<ClaimTarget> {
    let window_id = positive_u64(args.get("window_id"))
        .or_else(|| positive_u64(args.pointer("/target/window_id")));
    let pid = positive_u32(args.get("pid")).or_else(|| positive_u32(args.pointer("/target/pid")));
    match (window_id, pid) {
        (Some(window_id), pid) => Some(ClaimTarget::Window { window_id, pid }),
        (None, Some(pid)) => Some(ClaimTarget::PidOnly(pid)),
        (None, None) => None,
    }
}

fn push_unique_target(targets: &mut Vec<ClaimTarget>, target: Option<ClaimTarget>) {
    if let Some(t) = target
        && !targets.contains(&t)
    {
        targets.push(t);
    }
}

fn is_concurrent_native_tool(name: &str) -> bool {
    matches!(
        name,
        "list_windows"
            | "list_apps"
            | "get_screen_size"
            | "get_cursor_position"
            | "get_config"
            | "get_session"
            | "list_sessions"
            | "get_agent_cursor_state"
            | "get_recording_state"
            | "get_guide"
            | "health_report"
            | "check_permissions"
            | "check_for_update"
            | "parse_visual_regions"
            | "verify_state"
            | "zoom"
            | "get_accessibility_tree"
            | "get_desktop_state"
            | "clipboard_read"
            | "get_browser_state"
            | "page"
            | "start_session"
            | "end_session"
            | "set_config"
            | "set_agent_cursor_badge"
            | "set_agent_cursor_enabled"
            | "set_agent_cursor_motion"
            | "set_agent_cursor_theme"
            | "start_recording"
            | "stop_recording"
            | "browser_click"
            | "browser_type"
            | "browser_navigate"
            | "browser_pointer"
            | "browser_dialog"
            | "browser_download"
            | "browser_select"
            | "browser_set_input_files"
            | "browser_motion_policy"
    )
}

fn is_exclusive_native_tool(name: &str) -> bool {
    matches!(
        name,
        "move_cursor"
            | "mouse_button_down"
            | "mouse_button_up"
            | "mouse_drag"
            | "parallel_mouse_drag"
            | "clipboard_write"
            | "run_script"
    )
}

fn classify_native_call(name: &str, args: &Value) -> NativeTier {
    if is_exclusive_native_tool(name) {
        return NativeTier::ExclusiveOnly;
    }
    if is_concurrent_native_tool(name) {
        return NativeTier::Concurrent;
    }
    if name == "get_window_state" {
        let screenshot_off = args.get("include_screenshot").and_then(Value::as_bool) == Some(false)
            || args.get("screenshot").and_then(Value::as_bool) == Some(false);
        if screenshot_off {
            return NativeTier::Concurrent;
        }
        return match extract_target(args) {
            Some(ClaimTarget::Window { window_id, pid }) => {
                NativeTier::WindowObserve { window_id, pid }
            }
            _ => NativeTier::Concurrent,
        };
    }
    if name == "run_steps" {
        let Some(steps) = args.get("steps").and_then(Value::as_array) else {
            return NativeTier::ExclusiveOnly;
        };
        if is_desktop_scoped(args) {
            return NativeTier::ExclusiveOnly;
        }
        let mut targets = Vec::new();
        push_unique_target(&mut targets, extract_target(args));
        let mut any_action = false;
        let mut needs_fg = false;
        for step in steps {
            let Some(step_name) = step
                .get("tool")
                .or_else(|| step.get("name"))
                .and_then(Value::as_str)
            else {
                return NativeTier::ExclusiveOnly;
            };
            let step_args = step
                .get("arguments")
                .or_else(|| step.get("args"))
                .unwrap_or(step);
            match classify_native_call(step_name, step_args) {
                NativeTier::ExclusiveOnly => return NativeTier::ExclusiveOnly,
                NativeTier::Concurrent => {}
                NativeTier::WindowObserve { window_id, pid } => {
                    push_unique_target(&mut targets, Some(ClaimTarget::Window { window_id, pid }));
                    any_action = true;
                    needs_fg = true;
                }
                NativeTier::WindowAction {
                    targets: step_targets,
                    needs_fg: step_fg,
                } => {
                    for t in step_targets {
                        push_unique_target(&mut targets, Some(t));
                    }
                    any_action = true;
                    needs_fg |= step_fg;
                }
            }
        }
        if !any_action {
            return NativeTier::Concurrent;
        }
        return NativeTier::WindowAction { targets, needs_fg };
    }
    if is_desktop_scoped(args) {
        return NativeTier::ExclusiveOnly;
    }
    if matches!(name, "launch_app" | "kill_app" | "browser_prepare") {
        return NativeTier::WindowAction {
            targets: Vec::new(),
            needs_fg: true,
        };
    }
    let mut targets = Vec::new();
    push_unique_target(&mut targets, extract_target(args));
    let needs_fg = name != "set_value";
    NativeTier::WindowAction { targets, needs_fg }
}

fn browser_needs_fg(name: &str, args: &Value) -> bool {
    matches!(name, "new_window" | "claim_app")
        || (name == "select_page"
            && args.get("bringToFront").and_then(Value::as_bool) == Some(true))
}

struct Proxy<'a> {
    runtime: &'a Path,
    browser: Option<&'a mut BrowserSession>,
    display: Box<dyn DisplayOps>,
    listings: HashSet<Value>,
    /// Tier-2 exclusive desktop lease (`exclusive.lock`, `fg.lock`).
    exclusive: Option<(File, File)>,
    /// Tier-1 per-call foreground micro-lock, released immediately on response.
    call_fg_lock: Option<File>,
    /// Pending X11 stacking restoration for an occluded `get_window_state`.
    pending_restack: Option<RestackRestore>,
    /// Cooperative per-window / per-PID claims owned by this native session.
    claims: WindowClaims,
    /// Claims touched by the currently in-flight call (refreshed on response).
    active_targets: Vec<ClaimTarget>,
    active: Option<Value>,
    idle_since: Instant,
    fg_wait: Duration,
}

impl<'a> Drop for Proxy<'a> {
    fn drop(&mut self) {
        if let Some(restore) = self.pending_restack.take() {
            self.display.restore_stack(restore);
        }
    }
}

impl<'a> Proxy<'a> {
    fn new(
        runtime: &'a Path,
        browser: Option<&'a mut BrowserSession>,
        display: Box<dyn DisplayOps>,
    ) -> Self {
        Self {
            runtime,
            browser,
            display,
            listings: HashSet::new(),
            exclusive: None,
            call_fg_lock: None,
            pending_restack: None,
            claims: WindowClaims::new(runtime),
            active_targets: Vec::new(),
            active: None,
            idle_since: Instant::now(),
            fg_wait: FG_WAIT,
        }
    }

    // An active call must be stopped before its lock can be dropped.
    fn should_stop(&mut self) -> bool {
        if STOP.load(Ordering::Relaxed) {
            return true;
        }
        let human = paused(self.runtime);
        if self.active.is_some() {
            return human;
        }
        if human {
            self.exclusive = None;
            self.claims.release_all();
            return false;
        }
        if self.exclusive.is_some() && self.idle_since.elapsed() >= IDLE {
            self.exclusive = None;
        }
        self.claims.expire_idle(IDLE);
        false
    }

    fn handle_claim_window(&mut self, args: &Value) -> Result<String> {
        let window_id = positive_u64(args.get("window_id"))
            .context("claim_window requires a positive integer window_id")?;
        let pid = positive_u32(args.get("pid"));
        let tile = match args.get("tile").and_then(Value::as_str) {
            Some(raw) => Some(TileSlot::parse(raw).context("Invalid tile slot")?),
            None => None,
        };
        self.claims.claim_window(window_id, pid)?;
        if let Some(slot) = tile {
            let _fg = if self.exclusive.is_none() {
                Some(locks::acquire_fg(self.runtime, self.fg_wait)?)
            } else {
                None
            };
            self.display.tile_window(window_id, slot)?;
            return Ok(format!("Window {window_id} claimed and tiled ({slot:?})."));
        }
        Ok(format!("Window {window_id} claimed."))
    }

    fn handle_release_window(&mut self, args: &Value) -> Result<String> {
        if let Some(window_id) = positive_u64(args.get("window_id")) {
            let _ = self.claims.release_window(window_id);
            Ok(format!("Window {window_id} released."))
        } else {
            self.claims.release_all();
            Ok("All claimed windows released.".to_owned())
        }
    }

    // A local reply consumes the request. Otherwise forward the prepared call.
    fn call(&mut self, id: &Value, params: &mut Value) -> Result<Option<String>> {
        ensure!(
            self.active.is_none(),
            "Another desktop call is in progress."
        );
        let name = params["name"]
            .as_str()
            .context("Missing tool name")?
            .to_owned();
        if self.browser.is_none() && name == "desktop_release" {
            self.exclusive = None;
            return Ok(Some("Exclusive desktop control released.".to_owned()));
        }
        if self.browser.is_none() && name == "release_window" {
            return Ok(Some(self.handle_release_window(&params["arguments"])?));
        }
        ensure!(!paused(self.runtime), PAUSED);

        if let Some(browser) = &mut self.browser {
            let fg = if browser_needs_fg(&name, &params["arguments"]) {
                Some(locks::acquire_fg(self.runtime, self.fg_wait)?)
            } else {
                None
            };
            ensure!(!paused(self.runtime), PAUSED);
            browser.prepare(params)?;
            self.call_fg_lock = fg;
            self.active = Some(id.clone());
            return Ok(None);
        }

        if name == "desktop_acquire" {
            if self.exclusive.is_none() {
                self.exclusive = Some(locks::acquire_exclusive_lease(self.runtime, self.fg_wait)?);
            }
            self.idle_since = Instant::now();
            if paused(self.runtime) {
                self.exclusive = None;
                bail!(PAUSED);
            }
            return Ok(Some(
                "Exclusive desktop control acquired. Re-observe before input and call desktop_release when done.".to_owned(),
            ));
        }

        if name == "claim_window" {
            return Ok(Some(self.handle_claim_window(&params["arguments"])?));
        }

        let tier = classify_native_call(&name, &params["arguments"]);
        match tier {
            NativeTier::Concurrent => {}
            NativeTier::WindowObserve { window_id, pid } => {
                if self.exclusive.is_none()
                    && self.display.is_occluded(window_id, pid) == Some(true)
                {
                    let fg = locks::acquire_fg(self.runtime, self.fg_wait)?;
                    let restore = self.display.raise_temporarily(window_id);
                    self.call_fg_lock = Some(fg);
                    self.pending_restack = restore;
                }
            }
            NativeTier::WindowAction { targets, needs_fg } => {
                if self.exclusive.is_none() {
                    ensure!(
                        !locks::exclusive_held(self.runtime)?,
                        "Desktop exclusively acquired by another agent. Retry later."
                    );
                    for &target in &targets {
                        self.claims.claim(target)?;
                    }
                    if needs_fg {
                        self.call_fg_lock = Some(locks::acquire_fg(self.runtime, self.fg_wait)?);
                    }
                }
                self.active_targets = targets;
            }
            NativeTier::ExclusiveOnly => {
                ensure!(self.exclusive.is_some(), EXCLUSIVE_REQUIRED);
            }
        }

        if paused(self.runtime) {
            if let Some(restore) = self.pending_restack.take() {
                self.display.restore_stack(restore);
            }
            self.call_fg_lock = None;
            self.active_targets.clear();
            self.exclusive = None;
            bail!(PAUSED);
        }
        self.active = Some(id.clone());
        Ok(None)
    }

    fn request(
        &mut self,
        mut msg: Value,
        child: &SyncSender<Value>,
        client: &SyncSender<Value>,
    ) -> Result<()> {
        let id = msg["id"].clone();
        match msg["method"].as_str() {
            Some("tools/list") if !id.is_null() => {
                self.listings.insert(id);
            }
            Some("tools/call") => {
                if id.is_null() {
                    return Ok(());
                }
                let (text, error) = match self.call(&id, &mut msg["params"]) {
                    Ok(None) => {
                        child.try_send(msg)?;
                        return Ok(());
                    }
                    Ok(Some(text)) => (text, false),
                    Err(e) => (e.to_string(), true),
                };
                client.try_send(json!({"jsonrpc": "2.0", "id": id, "result": {
                    "content": [{"type": "text", "text": text}], "isError": error
                }}))?;
                return Ok(());
            }
            _ => {}
        }
        child.try_send(msg)?;
        Ok(())
    }

    fn response(&mut self, msg: &mut Value) {
        let id = &msg["id"];
        if id.is_null() || msg.get("method").is_some() {
            return;
        }
        if self.active.as_ref() == Some(id) {
            self.active = None;
            if let Some(restore) = self.pending_restack.take() {
                self.display.restore_stack(restore);
            }
            self.call_fg_lock = None;
            for target in self.active_targets.drain(..) {
                self.claims.refresh(target);
            }
            if self.exclusive.is_some() {
                self.idle_since = Instant::now();
            }
        }
        if self.listings.remove(id)
            && let Some(tools) = msg
                .pointer_mut("/result/tools")
                .and_then(Value::as_array_mut)
        {
            tools.extend(
                self.browser
                    .as_deref()
                    .map_or_else(native_tools, BrowserSession::tools),
            );
        }
    }

    fn relay(
        &mut self,
        events: mpsc::Receiver<Event>,
        child: SyncSender<Value>,
        client: SyncSender<Value>,
    ) -> Result<()> {
        loop {
            let event = events.recv_timeout(POLL);
            if self.should_stop() {
                return Ok(());
            }
            match event {
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                Ok(Event::End(result)) => return result,
                Ok(Event::Response(mut msg)) => {
                    self.response(&mut msg);
                    client.try_send(msg)?;
                }
                Ok(Event::Request(msg)) => self.request(msg, &child, &client)?,
            }
        }
    }
}

enum Event {
    Request(Value),
    Response(Value),
    End(Result<()>),
}

fn reader(
    input: impl Read + Send + 'static,
    limit: u64,
    message: fn(Value) -> Event,
    events: SyncSender<Event>,
) {
    thread::spawn(move || {
        let mut input = BufReader::new(input);
        let mut line = Vec::new();
        let result = (|| {
            loop {
                line.clear();
                let n = input
                    .by_ref()
                    .take(limit + 1)
                    .read_until(b'\n', &mut line)?;
                ensure!(n as u64 <= limit, "MCP message too large");
                if n == 0
                    || events
                        .send(message(serde_json::from_slice(&line)?))
                        .is_err()
                {
                    return Ok(());
                }
            }
        })();
        let _ = events.send(Event::End(result));
    });
}

// A stalled peer must not block pause/expiry checks. Disconnect on queue overflow.
fn writer(
    mut output: impl Write + Send + 'static,
    events: SyncSender<Event>,
    runtime: Option<&Path>,
) -> (SyncSender<Value>, mpsc::Receiver<()>) {
    let runtime = runtime.map(Path::to_owned);
    let (tx, rx) = mpsc::sync_channel::<Value>(64);
    let (done, drained) = mpsc::channel();
    thread::spawn(move || {
        for msg in rx {
            let mut line = msg.to_string().into_bytes();
            line.push(b'\n');
            if let Some(path) = &runtime
                && msg["method"] == "tools/call"
                && (STOP.load(Ordering::Relaxed) || paused(path))
            {
                let _ = events.send(Event::End(Ok(())));
                break;
            }
            if let Err(e) = output.write_all(&line).and_then(|_| output.flush()) {
                let _ = events.send(Event::End(Err(e.into())));
                break;
            }
        }
        let _ = done.send(());
    });
    (tx, drained)
}

pub fn run(runtime: &Path, child: &mut Child, browser: Option<&mut BrowserSession>) -> Result<()> {
    let stdin = child.stdin.take().context("Missing child stdin")?;
    let stdout = child.stdout.take().context("Missing child stdout")?;
    let (tx, rx) = mpsc::sync_channel(4);
    reader(io::stdin(), 64 << 20, Event::Request, tx.clone());
    reader(stdout, 128 << 20, Event::Response, tx.clone());
    let display = Box::new(X11Display::new(runtime));
    let mut proxy = Proxy::new(runtime, browser, display);
    let (to_child, _) = writer(stdin, tx.clone(), Some(runtime));
    let (to_client, drained) = writer(io::stdout(), tx, None);
    let result = proxy.relay(rx, to_child, to_client);
    if proxy.active.is_some() {
        // Terminate the proxied client process group while we still hold any call lock.
        crate::terminate(child);
    }
    drop(proxy);
    // Flush any final response without hanging shutdown on a stalled client.
    let _ = drained.recv_timeout(POLL);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;

    #[derive(Default)]
    struct FakeDisplayState {
        occluded: HashSet<u64>,
        raised: Vec<u64>,
        restored: Vec<RestackRestore>,
        tiled: Vec<(u64, TileSlot)>,
    }

    #[derive(Clone, Default)]
    struct FakeDisplay(Arc<Mutex<FakeDisplayState>>);

    impl DisplayOps for FakeDisplay {
        fn is_occluded(&self, window_id: u64, _target_pid: Option<u32>) -> Option<bool> {
            Some(self.0.lock().unwrap().occluded.contains(&window_id))
        }

        fn raise_temporarily(&self, window_id: u64) -> Option<RestackRestore> {
            let mut st = self.0.lock().unwrap();
            st.raised.push(window_id);
            Some(RestackRestore {
                window_id: window_id as u32,
                prev_above: 999,
            })
        }

        fn restore_stack(&self, restore: RestackRestore) {
            self.0.lock().unwrap().restored.push(restore);
        }

        fn tile_window(&self, window_id: u64, slot: TileSlot) -> Result<()> {
            self.0.lock().unwrap().tiled.push((window_id, slot));
            Ok(())
        }
    }

    fn native_proxy<'a>(dir: &'a Path, display: FakeDisplay) -> Proxy<'a> {
        let mut p = Proxy::new(dir, None, Box::new(display));
        p.fg_wait = Duration::from_millis(300);
        p
    }

    #[test]
    fn reader_delivers_final_response_before_eof() -> Result<()> {
        let (tx, rx) = mpsc::sync_channel(2);
        reader(&b"{\"id\":7}"[..], 32, Event::Response, tx);
        assert!(matches!(rx.recv()?, Event::Response(msg) if msg["id"] == 7));
        assert!(matches!(rx.recv()?, Event::End(Ok(()))));
        Ok(())
    }

    #[test]
    fn read_only_and_window_actions_work_without_desktop_acquire() -> Result<()> {
        let dir = tempdir()?;
        let disp = FakeDisplay::default();
        let mut p1 = native_proxy(dir.path(), disp.clone());
        let mut p2 = native_proxy(dir.path(), disp);

        // Concurrent read-only observation requires no lock at all.
        assert_eq!(
            p1.call(
                &json!(1),
                &mut json!({"name": "list_windows", "arguments": {}})
            )?,
            None
        );
        assert_eq!(
            p2.call(
                &json!(1),
                &mut json!({"name": "get_window_state", "arguments": {"pid": 10, "window_id": 100}})
            )?,
            None
        );
        assert!(!locks::fg_in_flight(dir.path())?);
        p1.response(&mut json!({"id": 1, "result": {}}));
        p2.response(&mut json!({"id": 1, "result": {}}));

        // Agent 1 foreground click on window 100 takes fg.lock only for the single call.
        assert_eq!(
            p1.call(
                &json!(2),
                &mut json!({
                    "name": "click",
                    "arguments": {"pid": 10, "window_id": 100, "x": 5, "y": 5, "delivery_mode": "foreground"}
                })
            )?,
            None
        );
        assert!(locks::fg_in_flight(dir.path())?);
        p1.response(&mut json!({"id": 2, "result": {}}));
        assert!(!locks::fg_in_flight(dir.path())?);

        // Agent 2 can immediately foreground-click window 200 (same PID!) with zero desktop_acquire.
        assert_eq!(
            p2.call(
                &json!(2),
                &mut json!({
                    "name": "click",
                    "arguments": {"pid": 10, "window_id": 200, "x": 5, "y": 5, "delivery_mode": "foreground"}
                })
            )?,
            None
        );
        p2.response(&mut json!({"id": 2, "result": {}}));

        // Agent 2 trying to click Agent 1's still-claimed window 100 is refused cleanly.
        let err = p2
            .call(
                &json!(3),
                &mut json!({
                    "name": "click",
                    "arguments": {"pid": 10, "window_id": 100, "x": 5, "y": 5}
                }),
            )
            .unwrap_err();
        assert!(err.to_string().contains("Window 100 is in use"));

        // After Agent 1 releases window 100, Agent 2 can use it.
        assert!(
            p1.call(
                &json!(3),
                &mut json!({"name": "release_window", "arguments": {"window_id": 100}})
            )?
            .is_some()
        );
        assert_eq!(
            p2.call(
                &json!(4),
                &mut json!({
                    "name": "click",
                    "arguments": {"pid": 10, "window_id": 100, "x": 5, "y": 5}
                })
            )?,
            None
        );
        p2.response(&mut json!({"id": 4, "result": {}}));
        Ok(())
    }

    #[test]
    fn occluded_get_window_state_raises_under_fg_lock_and_restacks_on_response() -> Result<()> {
        let dir = tempdir()?;
        let disp = FakeDisplay::default();
        disp.0.lock().unwrap().occluded.insert(100);
        let mut p = native_proxy(dir.path(), disp.clone());

        // Screenshot-disabled call stays lock-free even when occluded.
        assert_eq!(
            p.call(
                &json!(1),
                &mut json!({
                    "name": "get_window_state",
                    "arguments": {"pid": 10, "window_id": 100, "include_screenshot": false}
                })
            )?,
            None
        );
        assert!(!locks::fg_in_flight(dir.path())?);
        assert!(disp.0.lock().unwrap().raised.is_empty());
        p.response(&mut json!({"id": 1, "result": {}}));

        // Screenshot-enabled occluded call raises under fg.lock and restores on response.
        assert_eq!(
            p.call(
                &json!(2),
                &mut json!({
                    "name": "get_window_state",
                    "arguments": {"pid": 10, "window_id": 100}
                })
            )?,
            None
        );
        assert!(locks::fg_in_flight(dir.path())?);
        assert_eq!(disp.0.lock().unwrap().raised, [100]);
        assert!(disp.0.lock().unwrap().restored.is_empty());

        p.response(&mut json!({"id": 2, "result": {}}));
        assert!(!locks::fg_in_flight(dir.path())?);
        assert_eq!(
            disp.0.lock().unwrap().restored,
            [RestackRestore {
                window_id: 100,
                prev_above: 999
            }]
        );
        Ok(())
    }

    #[test]
    fn exclusive_tools_require_desktop_acquire_and_expire_only_between_calls() -> Result<()> {
        let dir = tempdir()?;
        let mut p = native_proxy(dir.path(), FakeDisplay::default());
        let id = json!(0);

        // Desktop-scoped click, clipboard_write, move_cursor, run_script require desktop_acquire.
        for mut req in [
            json!({"name": "click", "arguments": {"target": {"kind": "desktop"}, "x": 1, "y": 1}}),
            json!({"name": "clipboard_write", "arguments": {"text": "hi"}}),
            json!({"name": "move_cursor", "arguments": {"x": 10, "y": 10}}),
            json!({"name": "run_script", "arguments": {"script": "1+1"}}),
            json!({"name": "run_steps", "arguments": {"steps": [{"tool": "clipboard_write", "arguments": {"text": "x"}}]}}),
        ] {
            let err = p.call(&id, &mut req).unwrap_err();
            assert!(err.to_string().contains("desktop_acquire"), "{err}");
        }

        // Acquire exclusive lease (idempotent).
        p.call(
            &id,
            &mut json!({"name": "desktop_acquire", "arguments": {}}),
        )?;
        p.call(
            &id,
            &mut json!({"name": "desktop_acquire", "arguments": {}}),
        )?;
        assert!(locks::exclusive_held(dir.path())?);

        // Now global action succeeds.
        assert_eq!(
            p.call(
                &id,
                &mut json!({"name": "clipboard_write", "arguments": {"text": "hi"}})
            )?,
            None
        );
        p.idle_since -= IDLE;
        assert!(!p.should_stop());
        assert!(locks::exclusive_held(dir.path())?);

        // Cannot release while call is in flight.
        assert!(
            p.call(
                &id,
                &mut json!({"name": "desktop_release", "arguments": {}})
            )
            .is_err()
        );
        p.response(&mut json!({"id": 0, "result": {}}));
        assert!(!p.should_stop());
        assert!(locks::exclusive_held(dir.path())?);

        // Expires once idle between calls.
        p.idle_since -= IDLE;
        assert!(!p.should_stop());
        assert!(!locks::exclusive_held(dir.path())?);
        Ok(())
    }

    #[test]
    fn background_browser_calls_do_not_yield_to_native_while_window_raising_ones_do() -> Result<()>
    {
        let dir = tempdir()?;
        let mut session = BrowserSession::new(dir.path())?;
        let mut browser = Proxy::new(
            dir.path(),
            Some(&mut session),
            Box::new(FakeDisplay::default()),
        );
        browser.fg_wait = Duration::from_millis(200);

        // Hold Tier-2 exclusive native lease.
        let lease = locks::acquire_exclusive_lease(dir.path(), Duration::from_secs(1))?;

        // Background Chrome CDP call (`list_pages`) still runs concurrently!
        assert_eq!(
            browser.call(
                &json!(1),
                &mut json!({"name": "list_pages", "arguments": {}})
            )?,
            None
        );
        browser.response(&mut json!({"id": 1, "result": {}}));

        // Window-raising Chrome CDP calls (`new_window`, `claim_app`, `select_page` bringToFront) yield to exclusive lease.
        for mut req in [
            json!({"name": "new_window", "arguments": {}}),
            json!({"name": "claim_app", "arguments": {"app": "messages"}}),
            json!({"name": "select_page", "arguments": {"pageId": 1, "bringToFront": true}}),
        ] {
            let err = browser.call(&json!(2), &mut req).unwrap_err();
            assert!(err.to_string().contains("exclusively acquired"), "{err}");
        }

        // Release exclusive lease -> `select_page` with bringToFront now takes fg.lock and releases on response.
        drop(lease);
        assert_eq!(
            browser.call(
                &json!(3),
                &mut json!({"name": "select_page", "arguments": {"pageId": 1, "bringToFront": true}})
            )?,
            None
        );
        assert!(locks::fg_in_flight(dir.path())?);
        browser.response(&mut json!({"id": 3, "result": {}}));
        assert!(!locks::fg_in_flight(dir.path())?);
        Ok(())
    }

    #[test]
    fn claim_window_tiles_and_pause_blocks_everything() -> Result<()> {
        let dir = tempdir()?;
        let disp = FakeDisplay::default();
        let mut p = native_proxy(dir.path(), disp.clone());

        let msg = p
            .call(
                &json!(1),
                &mut json!({"name": "claim_window", "arguments": {"window_id": 42, "pid": 7, "tile": "auto"}}),
            )?
            .unwrap();
        assert!(msg.contains("claimed and tiled"));
        assert_eq!(disp.0.lock().unwrap().tiled, [(42, TileSlot::Auto)]);

        // Pause drops idle leases/claims and rejects all calls (including Tier 0).
        File::create(dir.path().join("human-active"))?;
        assert!(!p.should_stop());
        assert!(
            p.call(
                &json!(2),
                &mut json!({"name": "list_windows", "arguments": {}})
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn run_steps_claims_window_targets_and_set_value_skips_fg_lock() -> Result<()> {
        let dir = tempdir()?;
        let disp = FakeDisplay::default();
        let mut p1 = native_proxy(dir.path(), disp.clone());
        let mut p2 = native_proxy(dir.path(), disp);

        // `set_value` claims the window without holding fg.lock.
        assert_eq!(
            p1.call(
                &json!(1),
                &mut json!({
                    "name": "set_value",
                    "arguments": {"pid": 10, "window_id": 100, "element_token": "tok", "value": "hi"}
                })
            )?,
            None
        );
        assert!(!locks::fg_in_flight(dir.path())?);
        p1.response(&mut json!({"id": 1, "result": {}}));

        // Window-scoped `run_steps` on a different window of the same PID succeeds without desktop_acquire.
        assert_eq!(
            p2.call(
                &json!(1),
                &mut json!({
                    "name": "run_steps",
                    "arguments": {
                        "steps": [
                            {"tool": "click", "arguments": {"pid": 10, "window_id": 200, "x": 1, "y": 1, "delivery_mode": "foreground"}},
                            {"tool": "type_text", "arguments": {"pid": 10, "window_id": 200, "text": "ok", "delivery_mode": "foreground"}}
                        ]
                    }
                })
            )?,
            None
        );
        assert!(locks::fg_in_flight(dir.path())?);
        p2.response(&mut json!({"id": 1, "result": {}}));
        assert!(!locks::fg_in_flight(dir.path())?);

        // `run_steps` targeting p1's claimed window 100 is rejected.
        let err = p2
            .call(
                &json!(2),
                &mut json!({
                    "name": "run_steps",
                    "arguments": {
                        "steps": [
                            {"tool": "click", "arguments": {"pid": 10, "window_id": 100, "x": 1, "y": 1}}
                        ]
                    }
                }),
            )
            .unwrap_err();
        assert!(err.to_string().contains("Window 100 is in use"));
        Ok(())
    }

    #[test]
    fn progress_and_cancellation_do_not_finish_the_call() -> Result<()> {
        let dir = tempdir()?;
        let mut proxy = native_proxy(dir.path(), FakeDisplay::default());
        let (tx, rx) = mpsc::sync_channel(8);
        let (child, requests) = mpsc::sync_channel(8);
        let (client, responses) = mpsc::sync_channel(8);
        let list = json!({"method": "tools/list", "id": "list"});
        let call = json!({
            "method": "tools/call",
            "id": "call",
            "params": {"name": "click", "arguments": {"pid": 1, "window_id": 10, "x": 1, "y": 1}}
        });
        let progress = json!({"method": "notifications/progress"});
        let cancel = json!({"method": "notifications/cancelled", "params": {"requestId": "call"}});
        tx.send(Event::Request(list.clone()))?;
        tx.send(Event::Request(call.clone()))?;
        tx.send(Event::Response(progress.clone()))?;
        tx.send(Event::Request(cancel.clone()))?;
        tx.send(Event::Response(
            json!({"id":"list","result":{"tools":[{"name":"click"}]}}),
        ))?;
        tx.send(Event::End(Ok(())))?;
        proxy.relay(rx, child, client)?;
        assert_eq!(
            requests.into_iter().collect::<Vec<_>>(),
            [list, call, cancel]
        );
        assert_eq!(responses.try_recv()?, progress);
        let listing = responses.try_recv()?;
        let names: Vec<&str> = listing["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "click",
                "claim_window",
                "release_window",
                "desktop_acquire",
                "desktop_release"
            ]
        );
        File::create(dir.path().join("human-active"))?;
        assert!(proxy.should_stop());
        Ok(())
    }
}
