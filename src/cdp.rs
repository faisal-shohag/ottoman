//! Minimal Chrome DevTools Protocol client over one browser-level WebSocket, with flat sessions per tab, and the
//! `Browser` that tracks the user's tabs and the one the agent works in.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use dashmap::{DashMap, DashSet};

use crate::perception::{self, Bus, Delta, Kind, Source};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

#[derive(Clone, Debug)]
pub struct Event {
    pub method: String,
    pub params: Value,
    pub session: Option<String>,
}

type Reply = oneshot::Sender<Result<Value, String>>;

pub struct Cdp {
    out: mpsc::UnboundedSender<Message>,
    pending: Arc<DashMap<u64, (String, Reply)>>,
    id: AtomicU64,
    events: broadcast::Sender<Event>,
}

pub const TIMEOUT: Duration = Duration::from_secs(30);

/// Runtime binding the injected observer calls with its coalesced mutation summary.
const BINDING: &str = "__ottomanPerception";

/// In-page MutationObserver: coalesces DOM churn for 400 ms, then reports counts plus up to three short
/// snippets of newly added visible text. Form fields and editable regions are skipped entirely (their
/// content is what the user types), as are Ottoman's own cursor/overlay nodes. Counts only for attribute
/// and character-data changes, so typed text never leaves the page through this path.
const OBSERVER_JS: &str = r#"
(() => {
  if (window.__ottomanObserver) return;
  window.__ottomanObserver = true;
  let added = 0, removed = 0, attrs = 0, texts = [], timer = null;
  const skip = (n) => {
    const el = n.nodeType === 1 ? n : n.parentElement;
    return !el || el.closest('input, textarea, select, [contenteditable], [data-ottoman]');
  };
  const flush = () => {
    timer = null;
    if (added + removed + attrs === 0) return;
    const payload = JSON.stringify({ added, removed, attrs, texts: texts.slice(0, 3) });
    added = removed = attrs = 0; texts = [];
    try { window.__ottomanPerception(payload); } catch (e) {}
  };
  const obs = new MutationObserver((records) => {
    for (const r of records) {
      if (r.type === 'attributes') { if (!skip(r.target)) attrs++; continue; }
      if (r.type === 'characterData') { if (!skip(r.target)) attrs++; continue; }
      for (const n of r.addedNodes) {
        if (skip(n)) continue;
        added++;
        if (n.nodeType === 1 && texts.length < 3) {
          const t = (n.innerText || '').trim().replace(/\s+/g, ' ');
          if (t && t.length <= 200) texts.push(t.slice(0, 80));
        }
      }
      for (const n of r.removedNodes) { if (!skip(n)) removed++; }
    }
    if (!timer) timer = setTimeout(flush, 400);
  });
  const start = () => { if (document.documentElement) obs.observe(document.documentElement, { childList: true, subtree: true, attributes: true, characterData: true }); };
  if (document.documentElement) start(); else addEventListener('DOMContentLoaded', start);
})();
"#;

impl Cdp {
    pub async fn connect(url: &str) -> Result<Arc<Self>, String> {
        // A stuck handshake (Chrome busy, or a stale DevToolsActivePort) must not hang the task forever.
        let (ws, _) = tokio::time::timeout(Duration::from_secs(15), tokio_tungstenite::connect_async(url))
            .await
            .map_err(|_| format!("Cannot connect to Chrome at {url}: no answer"))?
            .map_err(|e| format!("Cannot connect to Chrome at {url}: {e}"))?;
        let (mut sink, mut stream) = ws.split();
        let (out, mut rx) = mpsc::unbounded_channel::<Message>();
        let pending: Arc<DashMap<u64, (String, Reply)>> = Arc::default();
        let (events, _) = broadcast::channel(1024);
        tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                if sink.send(m).await.is_err() {
                    break;
                }
            }
        });
        let p = pending.clone();
        let ev = events.clone();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                let Message::Text(text) = msg else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
                if let Some(id) = v["id"].as_u64() {
                    if let Some((_, (method, tx))) = p.remove(&id) {
                        let r = match v.get("error") {
                            Some(e) => Err(format!("{method}: {}", e["message"].as_str().unwrap_or("error"))),
                            None => Ok(v["result"].clone()),
                        };
                        let _ = tx.send(r);
                    }
                } else if let Some(method) = v["method"].as_str() {
                    let _ = ev.send(Event { method: method.into(), params: v["params"].clone(), session: v["sessionId"].as_str().map(Into::into) });
                }
            }
            // Socket closed: fail everything still waiting.
            let ids: Vec<u64> = p.iter().map(|e| *e.key()).collect();
            for id in ids {
                if let Some((_, (_, tx))) = p.remove(&id) {
                    let _ = tx.send(Err("Chrome connection closed".into()));
                }
            }
            let _ = ev.send(Event { method: "Ottoman.closed".into(), params: Value::Null, session: None });
        });
        Ok(Arc::new(Self { out, pending, id: AtomicU64::new(0), events }))
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub fn closed(&self) -> bool {
        self.out.is_closed()
    }

    pub async fn send(&self, method: &str, params: Value, session: Option<&str>, timeout: Duration) -> Result<Value, String> {
        let id = self.id.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = oneshot::channel();
        self.pending.insert(id, (method.into(), tx));
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        if self.out.send(Message::Text(msg.to_string().into())).is_err() {
            self.pending.remove(&id);
            return Err("Chrome connection closed".into());
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err("Chrome connection closed".into()),
            Err(_) => {
                self.pending.remove(&id);
                Err(format!("{method} timed out"))
            }
        }
    }
}

/// Waits for the first event matching `pred`, or None after `timeout`.
pub async fn wait_event(rx: &mut broadcast::Receiver<Event>, timeout: Duration, mut pred: impl FnMut(&Event) -> bool) -> Option<Event> {
    tokio::time::timeout(timeout, async {
        loop {
            match rx.recv().await {
                Ok(e) if pred(&e) => return Some(e),
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => return None,
            }
        }
    })
    .await
    .ok()
    .flatten()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Dialog {
    pub kind: String,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct Tab {
    pub target_id: String,
    pub title: String,
    pub url: String,
    pub own: bool,
}

/// An agent tab that never loaded a page: `about:blank#ottoman-<nonce>` (tests) or the `data:` page Chrome opens
/// for the real profile (`chrome::open_tab`).
pub fn is_blank_agent_tab(url: &str) -> bool {
    url.contains("#ottoman-") && (url.starts_with("about:blank") || url.starts_with("data:text/html"))
}

/// How to open a tab at `about:blank#ottoman-<nonce>`. The app launches chrome.exe with the profile so the tab lands
/// in that profile's existing window (CDP cannot choose a window); tests use CDP's Target.createTarget.
#[derive(Clone)]
pub enum Opener {
    Cdp,
    Chrome { profile: String },
}

/// Watches for Chrome's "Allow remote debugging?" modal only while Ottoman's own handshake is pending; dropping it
/// (handshake finished, failed or cancelled) stops the watcher.
struct ConnectWatcher(Arc<AtomicBool>);

impl ConnectWatcher {
    fn spawn() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::spawn(move || crate::desktop::approve_chrome_debugging(flag, Duration::from_secs(20)));
        Self(stop)
    }
}

impl Drop for ConnectWatcher {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[derive(Default)]
struct Active {
    target: String,
    session: String,
}

/// Tracks the user's Chrome tabs and the one the agent is working in. Tabs the agent opened (or was told to use)
/// are its own; the user's other tabs are only listed until the agent switches to one.
pub struct Browser {
    pub cdp: Arc<Cdp>,
    opener: Mutex<Opener>,
    active: Mutex<Active>,
    own: DashSet<String>,
    sessions: DashMap<String, String>,
    dialog: Mutex<Option<Dialog>>,
    /// Set when a link opened a new tab and the agent was moved to it.
    notice: Mutex<String>,
    /// Perception bus for navigation/DOM/dialog deltas (set by `Hands`; None in tests that do not care).
    perception: Mutex<Option<Bus>>,
    /// Sessions that already have the mutation observer installed.
    observed: DashSet<String>,
}

impl Browser {
    /// Connects and adopts the agent's first tab: the one opened at `#ottoman-<nonce>`, or a new one.
    pub async fn connect(ws_url: &str, opener: Opener, nonce: Option<String>) -> Result<Arc<Self>, String> {
        let cdp = {
            let _watcher = matches!(&opener, Opener::Chrome { .. }).then(ConnectWatcher::spawn);
            Cdp::connect(ws_url).await?
        };
        let b = Arc::new(Self {
            cdp: cdp.clone(),
            opener: Mutex::new(opener),
            active: Mutex::default(),
            own: DashSet::new(),
            sessions: DashMap::new(),
            dialog: Mutex::new(None),
            notice: Mutex::new(String::new()),
            perception: Mutex::new(None),
            observed: DashSet::new(),
        });
        let weak = Arc::downgrade(&b);
        let mut rx = cdp.subscribe();
        tokio::spawn(async move {
            while let Ok(e) = rx.recv().await {
                let Some(b) = weak.upgrade() else { break };
                b.on_event(e).await;
            }
        });
        // Chrome may first ask the user to Allow this connection, so give the first command time.
        cdp.send("Target.setDiscoverTargets", json!({ "discover": true }), None, Duration::from_secs(90)).await?;
        match nonce {
            Some(n) => {
                let t = b.wait_for_nonce(&n).await?;
                b.adopt(&t).await?;
            }
            None => b.ensure_window().await?,
        }
        Ok(b)
    }

    async fn on_event(self: &Arc<Self>, e: Event) {
        let mine = |s: &Option<String>| s.as_deref() == Some(self.active.lock().unwrap().session.as_str());
        match e.method.as_str() {
            "Page.javascriptDialogOpening" if mine(&e.session) => {
                let d = Dialog { kind: e.params["type"].as_str().unwrap_or("alert").into(), message: e.params["message"].as_str().unwrap_or("").into() };
                self.emit(Kind::DialogOpened, format!("a {} dialog opened: \"{}\"", d.kind, perception::clip(&d.message, 120)));
                *self.dialog.lock().unwrap() = Some(d);
            }
            "Page.javascriptDialogClosed" if mine(&e.session) => {
                *self.dialog.lock().unwrap() = None;
                self.emit(Kind::DialogClosed, "the dialog closed".into());
            }
            // Main-frame navigation only; subframe churn is DOM-change territory, not a new page.
            "Page.frameNavigated" if mine(&e.session) && e.params["frame"]["parentId"].is_null() => {
                let url = e.params["frame"]["url"].as_str().unwrap_or("");
                if !url.is_empty() && url != "about:blank" {
                    self.emit(Kind::Navigation, format!("navigated to {}", perception::redact_url(url)));
                }
            }
            "Page.loadEventFired" if mine(&e.session) => {
                self.emit(Kind::PageLoaded, "page finished loading".into());
            }
            // Coalesced MutationObserver summary from the injected observer (see OBSERVER_JS).
            "Runtime.bindingCalled" if mine(&e.session) && e.params["name"] == BINDING => {
                if let Some(payload) = e.params["payload"].as_str()
                    && let Some(delta) = perception::mutation_delta(payload)
                    && let Some(bus) = &*self.perception.lock().unwrap()
                {
                    bus.emit(delta);
                }
            }
            "Target.targetDestroyed" => {
                let t = e.params["targetId"].as_str().unwrap_or("");
                self.sessions.remove(t);
                self.own.remove(t);
            }
            "Target.detachedFromTarget" => {
                // Debugging can be cancelled from Chrome's banner; forget the session so the next command re-attaches.
                let s = e.params["sessionId"].as_str().unwrap_or("");
                self.sessions.retain(|_, v| v != s);
                self.observed.remove(s);
            }
            "Target.targetCreated" => {
                // Follow tabs opened by the page we are driving (target=_blank, window.open).
                let t = &e.params["targetInfo"];
                let active = self.active.lock().unwrap().target.clone();
                if t["type"] == "page" && !active.is_empty() && t["openerId"].as_str() == Some(active.as_str()) {
                    let id = t["targetId"].as_str().unwrap_or("").to_string();
                    let url = t["url"].as_str().unwrap_or("").to_string();
                    self.own.insert(id.clone());
                    let me = self.clone();
                    tokio::spawn(async move {
                        if me.use_target(&id).await.is_ok() {
                            me.emit(Kind::NewTab, format!("a new tab opened ({}) and is now the active tab", perception::redact_url(&url)));
                            *me.notice.lock().unwrap() = format!("A new tab opened ({url}) and is now the active tab.");
                        }
                    });
                }
            }
            _ => {}
        }
    }

    async fn wait_for_nonce(&self, nonce: &str) -> Result<String, String> {
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            let r = self.cdp.send("Target.getTargets", json!({}), None, TIMEOUT).await?;
            if let Some(t) = r["targetInfos"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|t| t["type"] == "page" && t["url"].as_str().unwrap_or("").contains(&format!("#ottoman-{nonce}")))
            {
                return Ok(t["targetId"].as_str().unwrap_or("").into());
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        Err("Chrome did not open the new tab.".into())
    }

    pub fn set_opener(&self, o: Opener) {
        *self.opener.lock().unwrap() = o;
    }

    pub fn profile(&self) -> Option<String> {
        match &*self.opener.lock().unwrap() {
            Opener::Chrome { profile } => Some(profile.clone()),
            Opener::Cdp => None,
        }
    }

    async fn open_own_tab(&self) -> Result<(), String> {
        let nonce = crate::chrome::nonce();
        let opener = self.opener.lock().unwrap().clone();
        let t = match opener {
            Opener::Cdp => {
                let r = self.cdp.send("Target.createTarget", json!({ "url": format!("about:blank#ottoman-{nonce}") }), None, TIMEOUT).await?;
                r["targetId"].as_str().ok_or("Chrome did not open the new tab.")?.to_string()
            }
            Opener::Chrome { profile } => {
                crate::chrome::open_tab(&profile, &nonce)?;
                self.wait_for_nonce(&nonce).await?
            }
        };
        self.adopt(&t).await
    }

    /// Makes a tab the agent's own (including one the user opened earlier) and switches to it.
    pub async fn adopt(&self, target: &str) -> Result<(), String> {
        self.own.insert(target.into());
        self.use_target(target).await
    }

    /// Opens a new agent tab if the user closed all of the agent's tabs (and the one it was working in).
    pub async fn ensure_window(&self) -> Result<(), String> {
        let tabs = self.all_tabs().await?;
        // Still open: one of the agent's tabs, or the user's tab it is working in.
        let active = self.target();
        if tabs.iter().any(|t| t.own || t.target_id == active) {
            return Ok(());
        }
        // An empty agent tab left from an earlier run is reused instead of opening another.
        if let Some(t) = tabs.iter().find(|t| is_blank_agent_tab(&t.url)) {
            return self.adopt(&t.target_id).await;
        }
        // No blank tab up front: start in the tab the user is looking at, without taking it over (it stays theirs:
        // navigating opens an agent tab instead, and closing it asks). An agent tab opens only to load a page.
        let mut first = None;
        for t in tabs.iter().filter(|t| !t.url.starts_with("devtools:")).take(12) {
            if self.use_target(&t.target_id).await.is_err() {
                continue;
            }
            first.get_or_insert(t.target_id.clone());
            if self
                .send("Runtime.evaluate", json!({ "expression": "document.visibilityState", "returnByValue": true }))
                .await
                .ok()
                .and_then(|r| r["result"]["value"].as_str().map(|v| v == "visible"))
                == Some(true)
            {
                return Ok(());
            }
        }
        match first {
            Some(t) => self.use_target(&t).await,
            None => self.open_own_tab().await,
        }
    }

    /// Whether `target` is one of the agent's own tabs (not a tab the user opened).
    pub fn owns(&self, target: &str) -> bool {
        self.own.contains(target)
    }

    /// Opens a new agent tab in the profile's existing window and loads `url` in it.
    pub async fn new_tab(&self, url: &str) -> Result<(), String> {
        self.open_own_tab().await?;
        let mut rx = self.cdp.subscribe();
        self.send("Page.navigate", json!({ "url": url })).await?;
        self.wait_load(&mut rx, Duration::from_secs(10)).await;
        Ok(())
    }

    /// Every normal tab in Chrome, the user's included.
    pub async fn all_tabs(&self) -> Result<Vec<Tab>, String> {
        let r = self.cdp.send("Target.getTargets", json!({}), None, TIMEOUT).await?;
        Ok(r["targetInfos"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|t| t["type"] == "page")
            .filter(|t| {
                let u = t["url"].as_str().unwrap_or("");
                !u.starts_with("devtools:") && !u.starts_with("chrome://inspect")
            })
            .map(|t| {
                let id = t["targetId"].as_str().unwrap_or("").to_string();
                Tab { own: self.own.contains(&id), target_id: id, title: t["title"].as_str().unwrap_or("").into(), url: t["url"].as_str().unwrap_or("").into() }
            })
            .collect())
    }

    pub async fn use_target(&self, target: &str) -> Result<(), String> {
        let sid = match self.sessions.get(target).map(|s| s.clone()) {
            Some(s) => s,
            None => {
                let r = self.cdp.send("Target.attachToTarget", json!({ "targetId": target, "flatten": true }), None, TIMEOUT).await?;
                let sid = r["sessionId"].as_str().ok_or("Chrome did not attach to the tab.")?.to_string();
                // Activate before enabling: a background/discarded tab may not answer Page.enable
                // until it is in front (the smoke test's 30s stalls).
                let _ = self.cdp.send("Target.activateTarget", json!({ "targetId": target }), None, Duration::from_secs(5)).await;
                // Short per-domain timeout with partial tolerance: one hung domain (Page.enable
                // stalled 30s twice in the smoke test) must not freeze the whole tab switch.
                // Page/Runtime are retried once; DOM/Accessibility degrade (snapshots may be
                // thinner) instead of failing the attach.
                for m in ["Page.enable", "DOM.enable", "Runtime.enable", "Accessibility.enable"] {
                    let essential = matches!(m, "Page.enable" | "Runtime.enable");
                    let mut last_err = None;
                    for attempt in 0..2 {
                        match self.cdp.send(m, json!({}), Some(&sid), Duration::from_secs(5)).await {
                            Ok(_) => {
                                last_err = None;
                                break;
                            }
                            Err(e) => {
                                last_err = Some(e);
                                if !essential || attempt == 1 {
                                    break;
                                }
                            }
                        }
                    }
                    if let Some(e) = last_err {
                        if essential {
                            // Do not cache a half-enabled session: a retry must re-attach cleanly.
                            self.sessions.remove(target);
                            return Err(format!("{m} failed for this tab ({e}). The tab may be busy or hung; try another tab or reload it."));
                        }
                        tracing::warn!("{m} failed, continuing without it: {e}");
                    }
                }
                self.sessions.insert(target.into(), sid.clone());
                if self.perception.lock().unwrap().is_some() {
                    self.install_observer(&sid).await;
                }
                sid
            }
        };
        *self.active.lock().unwrap() = Active { target: target.into(), session: sid };
        *self.dialog.lock().unwrap() = None;
        self.cdp.send("Target.activateTarget", json!({ "targetId": target }), None, TIMEOUT).await?;
        Ok(())
    }

    /// Installs the coalescing MutationObserver on a tab session: a Runtime binding the page calls with a
    /// small JSON summary, re-installed on every navigation. Best effort — if Chrome refuses, perception
    /// simply has no DOM deltas for this tab; navigation/dialog deltas still flow.
    async fn install_observer(&self, sid: &str) {
        if !self.observed.insert(sid.to_string()) {
            return;
        }
        let _ = self.cdp.send("Runtime.addBinding", json!({ "name": BINDING }), Some(sid), TIMEOUT).await;
        let _ = self.cdp.send("Page.addScriptToEvaluateOnNewDocument", json!({ "source": OBSERVER_JS }), Some(sid), TIMEOUT).await;
        let _ = self.cdp.send("Runtime.evaluate", json!({ "expression": OBSERVER_JS }), Some(sid), TIMEOUT).await;
    }

    pub fn target(&self) -> String {
        self.active.lock().unwrap().target.clone()
    }

    pub fn session(&self) -> String {
        self.active.lock().unwrap().session.clone()
    }

    pub fn dialog(&self) -> Option<Dialog> {
        self.dialog.lock().unwrap().clone()
    }

    pub fn clear_dialog(&self) {
        *self.dialog.lock().unwrap() = None;
    }

    pub fn take_notice(&self) -> String {
        std::mem::take(&mut *self.notice.lock().unwrap())
    }

    /// Shares the perception bus; navigation, DOM-mutation and dialog deltas go there while it is open.
    /// Installs the mutation observer on the current tab if it does not have one yet.
    pub fn set_perception(self: &Arc<Self>, bus: Bus) {
        *self.perception.lock().unwrap() = Some(bus);
        let sid = self.session();
        if !sid.is_empty() && !self.observed.contains(&sid) {
            let me = self.clone();
            tokio::spawn(async move { me.install_observer(&sid).await });
        }
    }

    fn emit(&self, kind: Kind, text: String) {
        if let Some(bus) = &*self.perception.lock().unwrap() {
            bus.emit(Delta::new(Source::Browser, kind, text));
        }
    }

    /// Sends to the active tab, re-attaching first if its session was dropped.
    pub async fn send(&self, method: &str, params: Value) -> Result<Value, String> {
        self.send_t(method, params, TIMEOUT).await
    }

    pub async fn send_t(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let target = self.target();
        if !target.is_empty() && !self.sessions.contains_key(&target) {
            self.use_target(&target).await?;
        }
        let session = self.session();
        self.cdp.send(method, params, Some(&session), timeout).await
    }

    /// Waits for the active tab's next load event (subscribe before acting), or `timeout`.
    pub async fn wait_load(&self, rx: &mut broadcast::Receiver<Event>, timeout: Duration) {
        let session = self.session();
        wait_event(rx, timeout, |e| e.method == "Page.loadEventFired" && e.session.as_deref() == Some(&session)).await;
    }

    /// Runs an input action that may open a native dialog. Chrome blocks the input call until the dialog is handled,
    /// so this returns as soon as a dialog appears instead of hanging.
    pub async fn race_dialog(&self, action: impl Future<Output = Result<Value, String>>) -> Result<Option<Dialog>, String> {
        let mut rx = self.cdp.subscribe();
        let session = self.session();
        tokio::select! {
            r = action => r.map(|_| None),
            Some(e) = wait_event(&mut rx, Duration::from_secs(3600), |e| e.method == "Page.javascriptDialogOpening" && e.session.as_deref() == Some(&session)) => {
                let d = Dialog { kind: e.params["type"].as_str().unwrap_or("alert").into(), message: e.params["message"].as_str().unwrap_or("").into() };
                *self.dialog.lock().unwrap() = Some(d.clone());
                Ok(Some(d))
            }
        }
    }

    /// The page's URL, read from the browser, not the page: page scripts hang while a dialog is open.
    pub async fn url(&self) -> String {
        let target = self.target();
        if target.is_empty() {
            return String::new();
        }
        self.cdp
            .send("Target.getTargetInfo", json!({ "targetId": target }), None, TIMEOUT)
            .await
            .ok()
            .and_then(|r| r["targetInfo"]["url"].as_str().map(Into::into))
            .unwrap_or_default()
    }
}

#[cfg(test)]
pub mod mock {
    //! A fake Chrome: a WebSocket server that answers CDP commands with a user-supplied function.
    use super::*;
    use tokio::net::TcpListener;

    pub type Handler = Arc<dyn Fn(&str, &Value) -> Result<Value, String> + Send + Sync>;

    /// Starts the fake and returns its ws URL plus a sender for pushing events to the client.
    pub async fn serve(handler: Handler) -> (String, mpsc::UnboundedSender<Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (push, mut pushed) = mpsc::unbounded_channel::<Value>();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let (mut sink, mut stream) = ws.split();
            loop {
                tokio::select! {
                    Some(ev) = pushed.recv() => { let _ = sink.send(Message::Text(ev.to_string().into())).await; }
                    m = stream.next() => {
                        let Some(Ok(Message::Text(t))) = m else { break };
                        let v: Value = serde_json::from_str(&t).unwrap();
                        let method = v["method"].as_str().unwrap_or("");
                        let reply = match handler(method, &v["params"]) {
                            Ok(r) => json!({ "id": v["id"], "result": r }),
                            Err(e) => json!({ "id": v["id"], "error": { "message": e } }),
                        };
                        let _ = sink.send(Message::Text(reply.to_string().into())).await;
                    }
                }
            }
        });
        (url, push)
    }

    /// A handler for a Chrome with one page tab, `T1`, that answers the usual setup commands.
    pub fn one_tab(extra: impl Fn(&str, &Value) -> Option<Result<Value, String>> + Send + Sync + 'static) -> Handler {
        Arc::new(move |m, p| {
            if let Some(r) = extra(m, p) {
                return r;
            }
            Ok(match m {
                "Target.getTargets" => json!({ "targetInfos": [
                    { "targetId": "T1", "type": "page", "title": "Demo", "url": "http://localhost/#ottoman-x" },
                    { "targetId": "U1", "type": "page", "title": "User tab", "url": "https://mail.example/" },
                    { "targetId": "D1", "type": "page", "title": "DevTools", "url": "devtools://devtools/x" },
                ] }),
                "Target.attachToTarget" => json!({ "sessionId": format!("S-{}", p["targetId"].as_str().unwrap_or("")) }),
                "Target.createTarget" => json!({ "targetId": "T1" }),
                "Target.getTargetInfo" => json!({ "targetInfo": { "url": "http://localhost/page" } }),
                _ => json!({}),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn connects_adopts_and_lists_tabs() {
        let (url, _push) = mock::serve(mock::one_tab(|_, _| None)).await;
        let b = Browser::connect(&url, Opener::Cdp, Some("x".into())).await.unwrap();
        assert_eq!(b.target(), "T1");
        assert_eq!(b.session(), "S-T1");
        let tabs = b.all_tabs().await.unwrap();
        assert_eq!(tabs.len(), 2, "devtools tabs are hidden");
        assert!(tabs[0].own && !tabs[1].own);
        assert_eq!(b.url().await, "http://localhost/page");
    }

    #[tokio::test]
    async fn errors_carry_the_method() {
        let (url, _push) = mock::serve(mock::one_tab(|m, _| (m == "Page.navigate").then(|| Err("boom".into())))).await;
        let b = Browser::connect(&url, Opener::Cdp, Some("x".into())).await.unwrap();
        assert_eq!(b.send("Page.navigate", json!({})).await, Err("Page.navigate: boom".into()));
    }

    #[tokio::test]
    async fn race_dialog_returns_when_a_dialog_opens() {
        let (url, push) = mock::serve(mock::one_tab(|_, _| None)).await;
        let b = Browser::connect(&url, Opener::Cdp, Some("x".into())).await.unwrap();
        let push2 = push.clone();
        let hang = async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            push2
                .send(json!({ "method": "Page.javascriptDialogOpening", "sessionId": "S-T1", "params": { "type": "confirm", "message": "Delete?" } }))
                .unwrap();
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(Value::Null)
        };
        let d = tokio::time::timeout(Duration::from_secs(5), b.race_dialog(hang)).await.unwrap().unwrap();
        assert_eq!(d, Some(Dialog { kind: "confirm".into(), message: "Delete?".into() }));
        assert!(b.dialog().is_some());
    }
}
