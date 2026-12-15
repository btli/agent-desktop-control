#![forbid(unsafe_code)]

use crate::{STOP, browser::BrowserSession, paused, try_lock};
use anyhow::{Context, Result, ensure};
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

fn native_tools() -> Vec<Value> {
    [
        ("desktop_acquire", "Acquire exclusive desktop access before any Cua tool, including observation. Expires after 30s idle."),
        ("desktop_release", "Release desktop access immediately after your sequence, including on error."),
    ].into_iter().map(|(name, description)| json!({
        "name": name, "description": description,
        "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
    })).collect()
}

struct Proxy<'a> {
    runtime: &'a Path,
    browser: Option<&'a mut BrowserSession>,
    listings: HashSet<Value>,
    lock: Option<File>,
    active: Option<Value>,
    idle_since: Instant,
}

impl<'a> Proxy<'a> {
    fn new(runtime: &'a Path, browser: Option<&'a mut BrowserSession>) -> Self {
        Self {
            runtime,
            browser,
            listings: HashSet::new(),
            lock: None,
            active: None,
            idle_since: Instant::now(),
        }
    }

    // An active call must be stopped before its lock can be dropped.
    fn should_stop(&mut self) -> bool {
        if STOP.load(Ordering::Relaxed) {
            return true;
        }
        if self.lock.is_some() {
            let human = paused(self.runtime);
            if self.active.is_some() {
                return human;
            }
            if human || self.idle_since.elapsed() >= IDLE {
                self.lock = None;
            }
        }
        false
    }

    // A local reply consumes the request. Otherwise forward the prepared call.
    fn call(&mut self, id: &Value, params: &mut Value) -> Result<Option<&'static str>> {
        ensure!(
            self.active.is_none(),
            "Another desktop call is in progress."
        );
        let name = params["name"].as_str().context("Missing tool name")?;
        let acquire = self.browser.is_none() && name == "desktop_acquire";
        if self.browser.is_none() && name == "desktop_release" {
            self.lock = None;
            return Ok(Some("Desktop released."));
        }
        ensure!(!paused(self.runtime), PAUSED);
        let path = self.runtime.join("input.lock");
        if let Some(browser) = &mut self.browser {
            let shared = try_lock(&path, true)?;
            ensure!(!paused(self.runtime), PAUSED);
            browser.prepare(params)?;
            self.lock = Some(shared);
        } else if acquire {
            if self.lock.is_none() {
                self.lock = Some(try_lock(&path, false)?);
            }
            self.idle_since = Instant::now();
        } else {
            ensure!(
                self.lock.is_some(),
                "Call desktop_acquire and re-observe before input."
            );
        }
        if paused(self.runtime) {
            self.lock = None;
            anyhow::bail!(PAUSED);
        }
        if acquire {
            return Ok(Some("Desktop acquired. Re-observe before input."));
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
                    Ok(Some(text)) => (text.to_owned(), false),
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
            if self.browser.is_some() {
                self.lock = None;
            } else {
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
    let mut proxy = Proxy::new(runtime, browser);
    let (to_child, _) = writer(stdin, tx.clone(), Some(runtime));
    let (to_client, drained) = writer(io::stdout(), tx, None);
    let result = proxy.relay(rx, to_child, to_client);
    if proxy.active.is_some() {
        // Terminate the entire input process group while we still hold the lock.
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
    use tempfile::tempdir;

    #[test]
    fn reader_delivers_final_response_before_eof() -> Result<()> {
        let (tx, rx) = mpsc::sync_channel(2);
        reader(&b"{\"id\":7}"[..], 32, Event::Response, tx);
        assert!(matches!(rx.recv()?, Event::Response(msg) if msg["id"] == 7));
        assert!(matches!(rx.recv()?, Event::End(Ok(()))));
        Ok(())
    }

    #[test]
    fn native_lock_expires_only_between_calls() -> Result<()> {
        let dir = tempdir()?;
        let lock = dir.path().join("input.lock");
        let mut proxy = Proxy::new(dir.path(), None);
        let id = json!(0);
        let mut inspect = json!({"name": "inspect"});
        assert!(proxy.call(&id, &mut inspect).is_err());
        proxy.call(&id, &mut json!({"name": "desktop_acquire"}))?;
        proxy.call(&id, &mut json!({"name": "desktop_acquire"}))?;
        assert_eq!(proxy.call(&id, &mut inspect)?, None);
        proxy.idle_since -= IDLE;
        assert!(!proxy.should_stop());
        assert!(try_lock(&lock, true).is_err());
        assert!(
            proxy
                .call(&id, &mut json!({"name":"desktop_release"}))
                .is_err()
        );
        proxy.response(&mut json!({"id": 0, "result": {}}));
        assert!(!proxy.should_stop());
        assert!(try_lock(&lock, true).is_err());
        proxy.idle_since -= IDLE;
        assert!(!proxy.should_stop());
        assert!(try_lock(&lock, true).is_ok());
        Ok(())
    }

    #[test]
    fn progress_and_cancellation_do_not_finish_the_call() -> Result<()> {
        let dir = tempdir()?;
        let mut proxy = Proxy::new(dir.path(), None);
        let (tx, rx) = mpsc::sync_channel(8);
        let (child, requests) = mpsc::sync_channel(8);
        let (client, responses) = mpsc::sync_channel(8);
        let list = json!({"method": "tools/list", "id": "list"});
        let call = json!({"method": "tools/call", "id": "call", "params": {"name": "inspect"}});
        let progress = json!({"method": "notifications/progress"});
        let cancel = json!({"method": "notifications/cancelled", "params": {"requestId": "call"}});
        proxy.call(&json!(1), &mut json!({"name": "desktop_acquire"}))?;
        tx.send(Event::Request(list.clone()))?;
        tx.send(Event::Request(call.clone()))?;
        tx.send(Event::Response(progress.clone()))?;
        tx.send(Event::Request(cancel.clone()))?;
        tx.send(Event::Response(
            json!({"id":"list","result":{"tools":[{"name":"inspect"}]}}),
        ))?;
        tx.send(Event::End(Ok(())))?;
        proxy.relay(rx, child, client)?;
        assert_eq!(
            requests.into_iter().collect::<Vec<_>>(),
            [list, call, cancel]
        );
        assert_eq!(responses.try_recv()?, progress);
        let listing = responses.try_recv()?;
        assert_eq!(listing["result"]["tools"][1]["name"], "desktop_acquire");
        assert_eq!(listing["result"]["tools"][2]["name"], "desktop_release");
        File::create(dir.path().join("human-active"))?;
        assert!(proxy.should_stop());
        assert!(try_lock(&dir.path().join("input.lock"), true).is_err());
        Ok(())
    }

    #[test]
    fn browser_prepares_under_a_shared_lock_and_releases_on_error() -> Result<()> {
        let dir = tempdir()?;
        let lock = dir.path().join("input.lock");
        let mut session = BrowserSession::new(dir.path())?;
        let mut proxy = Proxy::new(dir.path(), Some(&mut session));
        let mut params = json!({"name": "release_app", "arguments": {"app": "messages"}});
        let exclusive = try_lock(&lock, false)?;
        assert!(proxy.call(&json!(1), &mut params).is_err());
        assert_eq!(params["name"], "release_app");
        drop(exclusive);
        assert_eq!(proxy.call(&json!(2), &mut params)?, None);
        assert_eq!(params["name"], "list_pages");
        assert!(try_lock(&lock, true).is_ok());
        assert!(try_lock(&lock, false).is_err());
        proxy.response(&mut json!({"id": 2, "error": {"code": -1}}));
        assert!(try_lock(&lock, false).is_ok());
        assert!(
            proxy
                .call(&json!(3), &mut json!({"name":"release_app"}))
                .is_err()
        );
        assert!(try_lock(&lock, false).is_ok());
        Ok(())
    }
}
