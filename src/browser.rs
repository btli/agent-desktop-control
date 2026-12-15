//! Per-client page ownership and messaging app leases for shared Chrome.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use url::Url;

static APPS: LazyLock<BTreeMap<String, Url>> = LazyLock::new(|| {
    let catalog: BTreeMap<String, [String; 2]> =
        serde_json::from_str(include_str!("../messaging.json")).expect("invalid messaging catalog");
    catalog
        .into_iter()
        .map(|(key, [_, start])| (key, Url::parse(&start).expect("invalid messaging URL")))
        .collect()
});

fn app_for(url: &str) -> Option<&'static str> {
    let location = Url::parse(url).ok()?;
    let path = location.path();
    APPS.iter().find_map(|(key, start)| {
        if location.scheme() != start.scheme()
            || location.host_str() != start.host_str()
            || location.port() != start.port()
        {
            return None;
        }
        let matches = match key.as_str() {
            "instagram" => path.starts_with("/direct/"),
            "line" => path == start.path(),
            "discord" => ["/app", "/channels/", "/login"]
                .iter()
                .any(|prefix| path.starts_with(prefix)),
            "messages" => path.starts_with("/web"),
            _ => true,
        };
        matches.then_some(key.as_str())
    })
}

// Use the same marker filename alphabet as scope-pages.mjs.
fn target_id(target: &Value) -> Result<&str> {
    let id = target["targetId"]
        .as_str()
        .context("Missing Chrome target ID")?;
    ensure!(
        !id.is_empty()
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')),
        "Invalid Chrome target ID"
    );
    Ok(id)
}

fn ignore_missing(result: io::Result<()>) -> Result<()> {
    match result {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        result => result.map_err(Into::into),
    }
}

type Command = dyn Fn(&str, Value) -> Result<Value> + Send + Sync;

pub struct BrowserSession {
    runtime: PathBuf,
    directory: PathBuf,
    guard: Option<File>,
    claims: HashMap<String, (File, PathBuf)>,
    chrome: Box<Command>,
}

impl BrowserSession {
    pub fn new(runtime: &Path) -> Result<Self> {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let id = format!("{}-{stamp}", std::process::id());
        let staging = runtime.join(format!(".pages-{id}"));
        let directory = runtime.join(format!("pages-{id}"));
        // A reaper must never see a published directory with an unlocked owner.
        fs::DirBuilder::new().mode(0o700).create(&staging)?;
        let owner = staging.join("owner");
        let guard = crate::try_lock(&owner, false)
            .and_then(|guard| {
                fs::rename(&staging, &directory)?;
                Ok(guard)
            })
            .inspect_err(|_| {
                let _ = fs::remove_file(&owner);
                let _ = fs::remove_dir(&staging);
            })?;
        Ok(Self {
            runtime: runtime.to_owned(),
            directory,
            guard: Some(guard),
            claims: HashMap::new(),
            chrome: Box::new(crate::cdp::chrome),
        })
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn tools(&self) -> Vec<Value> {
        let apps = APPS.keys().collect::<Vec<_>>();
        [
            ("claim_app", "Exclusively borrow a messaging app, opening it if needed. LINE uses CuaDriver.", true),
            ("release_app", "Return a messaging app without closing it.", true),
            ("new_window", "Create a separate temporary window for a live view. Use new_page for background tabs.", false),
            ("release_pages", "Close your temporary pages and popups, leaving messaging apps open.", false),
        ].into_iter().map(|(name, description, has_app)| {
            let properties = if has_app {
                json!({"app": {"type": "string", "enum": apps}})
            } else {
                json!({})
            };
            json!({
                "name": name, "description": description,
                "inputSchema": {
                    "type": "object", "properties": properties,
                    "required": if has_app { vec!["app"] } else { vec![] },
                    "additionalProperties": false
                }
            })
        }).collect()
    }

    fn directories(&self) -> Result<Vec<PathBuf>> {
        let mut paths = Vec::new();
        for entry in fs::read_dir(&self.runtime)? {
            let entry = entry?;
            if entry.file_name().as_encoded_bytes().starts_with(b"pages-")
                && entry.file_type()?.is_dir()
            {
                paths.push(entry.path());
            }
        }
        Ok(paths)
    }

    fn reap(&self) -> Result<()> {
        for path in self.directories()? {
            if path == self.directory {
                continue;
            }
            // Never recreate an owner file while another process is removing its directory.
            let owner = match File::open(path.join("owner")) {
                Ok(owner) => owner,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    // A crash between unlinking owner and rmdir can leave an empty directory.
                    ignore_missing(fs::remove_dir(&path))?;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            match owner.try_lock() {
                Ok(()) if path.try_exists()? => self.remove(&path)?,
                Ok(()) | Err(TryLockError::WouldBlock) => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn pages(&self) -> Result<HashMap<String, String>> {
        let targets = (self.chrome)("Target.getTargets", json!({}))?;
        let infos = targets["targetInfos"]
            .as_array()
            .context("Missing Chrome target list")?;
        let mut pages = HashMap::new();
        for page in infos.iter().filter(|t| t["type"] == "page") {
            let url = page["url"].as_str().context("Missing Chrome page URL")?;
            pages.insert(target_id(page)?.to_owned(), url.to_owned());
        }
        Ok(pages)
    }

    fn close_owned(&self, directory: &Path) -> Result<()> {
        // Serialize the live-page count and closes across clients so Chrome keeps a last tab.
        let lock = File::options()
            .create(true)
            .append(true)
            .open(self.runtime.join("close.lock"))?;
        lock.lock()?;
        let mut markers = Vec::new();
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.strip_prefix("owned-"))
            {
                markers.push((id.to_owned(), entry.path()));
            }
        }
        if markers.is_empty() {
            return Ok(());
        }
        let mut live = self.pages()?;
        for (id, marker) in markers {
            if live.contains_key(&id) {
                if live.len() == 1 {
                    (self.chrome)(
                        "Target.createTarget",
                        json!({"url": "about:blank", "background": true}),
                    )?;
                }
                let result = (self.chrome)("Target.closeTarget", json!({"targetId": id}))?;
                ensure!(result["success"] == true, "Chrome did not close the page");
                live.remove(&id);
            }
            ignore_missing(fs::remove_file(marker))?;
        }
        Ok(())
    }

    fn remove(&self, path: &Path) -> Result<()> {
        self.close_owned(path)?;
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            if entry.file_name().as_encoded_bytes().starts_with(b"app-") {
                ignore_missing(fs::remove_file(entry.path()))?;
            }
        }
        ignore_missing(fs::remove_file(path.join("owner")))?;
        ignore_missing(fs::remove_dir(path))
    }

    fn take_claim(&mut self, app: &str) -> Result<Option<File>> {
        if let Some((lock, marker)) = self.claims.remove(app) {
            ignore_missing(fs::remove_file(marker))?;
            return Ok(Some(lock));
        }
        Ok(None)
    }

    fn claim(&mut self, app: &str) -> Result<()> {
        let claim = self.runtime.join(format!("claim-{app}"));
        let lock = match self.take_claim(app)? {
            Some(lock) => lock,
            None => crate::try_lock(&claim, false).context("App already in use. Retry later.")?,
        };
        let pages = self.pages()?;
        // Keep the original page reserved even when login redirects leave the app origin.
        let saved = fs::read_to_string(&claim)?;
        if let Some(url) = pages.get(&saved)
            && app_for(url) != Some(app)
        {
            bail!("App left its origin. Finish sign-in or close the original page first.");
        }
        let mut matches = pages.iter().filter(|(_, url)| app_for(url) == Some(app));
        let id = if let Some((id, _)) = matches.next() {
            ensure!(
                matches.next().is_none(),
                "Multiple app pages open. Ask the user to select one."
            );
            for path in self.directories()? {
                if path.join(format!("owned-{id}")).try_exists()?
                    || path.join(format!("app-{id}")).try_exists()?
                {
                    bail!("This page belongs to another session.");
                }
            }
            id.clone()
        } else {
            let target = (self.chrome)(
                "Target.createTarget",
                json!({"url": APPS[app].as_str(), "newWindow": true}),
            )?;
            target_id(&target)?.to_owned()
        };
        let marker = self.directory.join(format!("app-{id}"));
        fs::write(claim, id)?;
        File::create(&marker)?;
        self.claims.insert(app.to_owned(), (lock, marker));
        Ok(())
    }

    pub fn prepare(&mut self, params: &mut Value) -> Result<()> {
        ensure!(self.guard.is_some(), "Browser session closed");
        self.reap()?;
        let name = params["name"].as_str().context("Missing tool name")?;
        let args = &params["arguments"];
        match name {
            "new_page" | "navigate_page" => {
                if let Some(app) = args["url"].as_str().and_then(app_for) {
                    bail!("Use claim_app for {app} instead of opening a duplicate.");
                }
                ensure!(
                    args.get("isolatedContext").is_none(),
                    "This desktop uses the shared profile."
                );
                return Ok(());
            }
            "claim_app" | "release_app" => {
                let app = args["app"]
                    .as_str()
                    .filter(|key| APPS.contains_key(*key))
                    .context("Unknown messaging app")?;
                if name == "claim_app" {
                    self.claim(app)?;
                } else {
                    self.take_claim(app)?;
                }
            }
            "new_window" => {
                let target = (self.chrome)(
                    "Target.createTarget",
                    json!({"url": "about:blank", "newWindow": true}),
                )?;
                File::create(
                    self.directory
                        .join(format!("owned-{}", target_id(&target)?)),
                )?;
            }
            "release_pages" => self.close_owned(&self.directory)?,
            _ => return Ok(()),
        }
        *params = json!({"name": "list_pages", "arguments": {}});
        Ok(())
    }

    pub fn close(&mut self, can_clean: bool) -> Result<()> {
        let Some(_owner) = self.guard.take() else {
            return Ok(());
        };
        for (_, (_lock, marker)) in self.claims.drain() {
            ignore_missing(fs::remove_file(marker))?;
        }
        if can_clean {
            self.remove(&self.directory)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier, Mutex};
    use tempfile::TempDir;

    #[derive(Default)]
    struct Chrome {
        pages: BTreeMap<String, String>,
        closed: Vec<String>,
        created: usize,
        refuse_close: bool,
    }

    impl Chrome {
        fn command(&mut self, method: &str, params: Value) -> Result<Value> {
            match method {
                "Target.getTargets" => {
                    let mut targets = vec![json!({"type":"worker", "targetId":"worker"})];
                    for (id, url) in &self.pages {
                        targets.push(json!({"type":"page", "targetId":id, "url":url}));
                    }
                    Ok(json!({"targetInfos":targets}))
                }
                "Target.createTarget" => {
                    self.created += 1;
                    let id = format!("page-{}", self.created);
                    if params["background"] == true {
                        assert_eq!(params["url"], "about:blank");
                    } else {
                        assert_eq!(params["newWindow"], true);
                    }
                    self.pages
                        .insert(id.clone(), params["url"].as_str().unwrap().to_owned());
                    Ok(json!({"targetId":id}))
                }
                "Target.closeTarget" if self.refuse_close => Ok(json!({"success":false})),
                "Target.closeTarget" => {
                    let id = target_id(&params)?;
                    self.pages.remove(id).expect("closed a missing page");
                    self.closed.push(id.to_owned());
                    Ok(json!({"success":true}))
                }
                _ => panic!("unexpected command {method}"),
            }
        }
    }

    struct Fixture {
        runtime: TempDir,
        chrome: Arc<Mutex<Chrome>>,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                runtime: tempfile::tempdir().unwrap(),
                chrome: Arc::default(),
            }
        }

        fn session(&self) -> BrowserSession {
            let mut session = BrowserSession::new(self.runtime.path()).unwrap();
            let chrome = self.chrome.clone();
            session.chrome =
                Box::new(move |method, params| chrome.lock().unwrap().command(method, params));
            session
        }

        fn add(&self, id: &str, url: &str) {
            self.chrome
                .lock()
                .unwrap()
                .pages
                .insert(id.to_owned(), url.to_owned());
        }
    }

    fn local(session: &mut BrowserSession, name: &str, args: Value) -> Result<()> {
        let mut params = json!({"name":name, "arguments":args});
        session.prepare(&mut params)?;
        assert_eq!(params, json!({"name":"list_pages", "arguments":{}}));
        Ok(())
    }

    #[test]
    fn app_tools_require_a_catalog_key() {
        let f = Fixture::new();
        let tools = f.session().tools();
        assert_eq!(tools.len(), 4);
        for tool in tools {
            let schema = &tool["inputSchema"];
            assert_eq!(schema["additionalProperties"], false);
            match tool["name"].as_str().unwrap() {
                "claim_app" | "release_app" => {
                    assert_eq!(schema["required"], json!(["app"]));
                    assert_eq!(
                        schema["properties"]["app"]["enum"],
                        json!(APPS.keys().collect::<Vec<_>>())
                    );
                }
                "new_window" | "release_pages" => assert_eq!(schema["properties"], json!({})),
                other => panic!("unexpected tool {other}"),
            }
        }
    }

    #[test]
    fn apps_are_exclusive_and_survive_release_and_close() -> Result<()> {
        let f = Fixture::new();
        let (mut first, mut second) = (f.session(), f.session());
        let args = json!({"app":"messages"});
        local(&mut first, "claim_app", args.clone())?;
        let marker = first.directory().join("app-page-1");
        assert!(marker.exists());
        let err = local(&mut second, "claim_app", args.clone()).unwrap_err();
        assert!(err.to_string().contains("already in use"));
        local(&mut first, "release_app", args.clone())?;
        assert!(!marker.exists());
        local(&mut second, "claim_app", args)?;
        assert!(second.directory().join("app-page-1").exists());
        local(&mut second, "release_pages", json!({}))?;
        second.close(true)?;
        assert!(!second.directory().exists());
        let chrome = f.chrome.lock().unwrap();
        assert_eq!(chrome.created, 1);
        assert!(chrome.closed.is_empty());
        Ok(())
    }

    #[test]
    fn reap_skips_live_clients_and_recovers_crashed_clients_on_next_call() -> Result<()> {
        let f = Fixture::new();
        f.add("personal", "https://example.org/");
        let (mut first, mut second) = (f.session(), f.session());
        local(&mut first, "new_window", json!({}))?;
        local(&mut first, "claim_app", json!({"app":"slack"}))?;
        local(&mut second, "new_window", json!({}))?;
        assert!(f.chrome.lock().unwrap().closed.is_empty());
        let stale = first.directory().to_owned();
        drop(first);
        let mut request = json!({"name":"list_pages"});
        second.prepare(&mut request)?;
        assert_eq!(request, json!({"name":"list_pages"}));
        assert!(!stale.exists());
        assert_eq!(f.chrome.lock().unwrap().closed, ["page-1"]);
        local(&mut second, "claim_app", json!({"app":"slack"}))?;
        // The JS registry marks popups independently of new_window.
        f.add("popup", "https://example.org/popup");
        File::create(second.directory().join("owned-popup"))?;
        local(&mut second, "release_pages", json!({}))?;
        let chrome = f.chrome.lock().unwrap();
        let mut closed = chrome.closed.clone();
        closed.sort();
        assert_eq!(closed, ["page-1", "page-3", "popup"]);
        assert!(chrome.pages.contains_key("personal"));
        assert!(chrome.pages.contains_key("page-2"));
        Ok(())
    }

    #[test]
    fn deferred_teardown_releases_claims_and_failed_closes_are_retried() -> Result<()> {
        let f = Fixture::new();
        let (mut first, mut second) = (f.session(), f.session());
        local(&mut first, "new_window", json!({}))?;
        local(&mut first, "claim_app", json!({"app":"messages"}))?;
        first.close(false)?;
        let owned = first.directory().join("owned-page-1");
        assert!(owned.exists());
        assert!(!first.directory().join("app-page-2").exists());
        f.chrome.lock().unwrap().refuse_close = true;
        assert!(second.prepare(&mut json!({"name":"list_pages"})).is_err());
        assert!(owned.exists());
        f.chrome.lock().unwrap().refuse_close = false;
        local(&mut second, "claim_app", json!({"app":"messages"}))?;
        assert!(!first.directory().exists());
        assert_eq!(f.chrome.lock().unwrap().closed, ["page-1"]);
        Ok(())
    }

    #[test]
    fn simultaneous_closes_leave_one_blank_page() -> Result<()> {
        let f = Fixture::new();
        let (mut first, mut second) = (f.session(), f.session());
        local(&mut first, "new_window", json!({}))?;
        local(&mut second, "new_window", json!({}))?;
        let start = Barrier::new(2);
        std::thread::scope(|s| {
            for mut session in [first, second] {
                let start = &start;
                s.spawn(move || {
                    start.wait();
                    session.close(true).unwrap();
                });
            }
        });
        let chrome = f.chrome.lock().unwrap();
        assert_eq!(chrome.closed.len(), 2);
        assert_eq!(chrome.pages.len(), 1);
        assert_eq!(chrome.pages["page-3"], "about:blank");
        Ok(())
    }

    #[test]
    fn redirected_app_is_reserved_until_original_page_disappears() -> Result<()> {
        let f = Fixture::new();
        let (mut first, mut second) = (f.session(), f.session());
        let args = json!({"app":"slack"});
        local(&mut first, "claim_app", args.clone())?;
        local(&mut first, "release_app", args.clone())?;
        f.add("page-1", "https://login.example.org");
        let err = local(&mut second, "claim_app", args.clone()).unwrap_err();
        assert!(err.to_string().contains("sign-in"));
        assert_eq!(f.chrome.lock().unwrap().created, 1);
        f.chrome.lock().unwrap().pages.clear();
        local(&mut first, "claim_app", args.clone())?;
        f.chrome.lock().unwrap().pages.clear();
        local(&mut first, "claim_app", args.clone())?;
        assert!(!first.directory().join("app-page-2").exists());
        assert!(first.directory().join("app-page-3").exists());
        assert!(local(&mut second, "claim_app", args).is_err());
        Ok(())
    }

    #[test]
    fn ambiguous_or_marked_pages_cannot_be_claimed() -> Result<()> {
        let f = Fixture::new();
        let (mut first, mut second) = (f.session(), f.session());
        let args = json!({"app":"whatsapp"});
        let url = APPS["whatsapp"].as_str();
        f.add("one", url);
        f.add("two", url);
        let err = local(&mut second, "claim_app", args.clone()).unwrap_err();
        assert!(err.to_string().contains("Multiple"));
        f.chrome.lock().unwrap().pages.remove("two");
        for name in ["owned-one", "app-one"] {
            let marker = first.directory().join(name);
            File::create(&marker)?;
            let err = local(&mut second, "claim_app", args.clone()).unwrap_err();
            assert!(err.to_string().contains("another session"));
            fs::remove_file(marker)?;
        }
        local(&mut first, "claim_app", args)?;
        assert!(first.directory().join("app-one").exists());
        Ok(())
    }

    #[test]
    fn restart_and_invalid_requests_do_not_close_unknown_pages() -> Result<()> {
        let f = Fixture::new();
        let mut session = f.session();
        local(&mut session, "new_window", json!({}))?;
        f.chrome.lock().unwrap().pages.clear();
        let err = local(&mut session, "claim_app", json!({"app":"../bad"})).unwrap_err();
        assert!(err.to_string().contains("Unknown"));
        assert!(target_id(&json!({"targetId":"../bad"})).is_err());
        session.close(true)?;
        assert!(f.chrome.lock().unwrap().closed.is_empty());
        Ok(())
    }

    #[test]
    fn navigation_respects_app_paths_and_shared_profile() -> Result<()> {
        let f = Fixture::new();
        let mut session = f.session();
        for (key, start) in APPS.iter() {
            assert_eq!(app_for(start.as_str()), Some(key.as_str()));
            for name in ["new_page", "navigate_page"] {
                let mut request = json!({"name":name, "arguments":{"url":start.as_str()}});
                let err = session.prepare(&mut request).unwrap_err();
                assert!(err.to_string().contains("claim_app"));
            }
        }
        assert_eq!(app_for("https://discord.com/channels/123"), Some("discord"));
        assert_eq!(app_for("https://discord.com/login"), Some("discord"));
        assert_eq!(app_for("https://discord.com/"), None);
        assert_eq!(app_for("https://www.instagram.com/"), None);
        assert_eq!(app_for("https://messages.google.com/"), None);
        assert_eq!(app_for("https://web.whatsapp.com:8443/"), None);
        assert_eq!(app_for(APPS["line"].join("/other.html")?.as_str()), None);
        let mut isolated = json!({"name":"new_page", "arguments":{"isolatedContext":null}});
        assert!(session.prepare(&mut isolated).is_err());
        let request = json!({"name":"navigate_page", "arguments":{"url":"https://example.org"}});
        let mut forwarded = request.clone();
        session.prepare(&mut forwarded)?;
        assert_eq!(forwarded, request);
        Ok(())
    }
}
