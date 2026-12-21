//! Browser actions over CDP: a straight port of the old tools.ts handlers (hit-tested clicks, typing modes, risky
//! Enter detection, "NOTHING CHANGED" checks, dialogs, file choosers). Ottoman's pointer is the one desktop
//! pointer (see `pointer.rs`) gliding over Chrome too — the page itself only gets a highlight/glow/pill, never
//! a second cursor. CDP mouse moves follow the same curved paths, so hover menus see a hand, not a teleport.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use base64::Engine;
use serde_json::{Value, json};

use crate::{
    cdp::{Browser, Dialog},
    desktop, files, motion,
    pointer::{self, Speed},
    safety::{self, Gate},
    snapshot::{self, Refs},
};

const MAX_LINES: usize = 400;

// Text nodes act through their parent element, and labels through the control they label.
const ELEMENT: &str = "let el = this.nodeType === 3 ? this.parentElement : this;
  if (el.tagName === 'LABEL' && el.control) el = el.control;";

// Injected into the page: one fixed, click-through host with a closed shadow root, so page styles cannot touch it and
// elementFromPoint / real clicks ignore it (pointer-events: none). Idempotent; recreated after navigation.
const ENSURE_OVERLAY: &str = r##"function () {
  let host = document.getElementById('ottoman-overlay');
  if (host && host.__ottoman && host.__ottoman.v === 2) return host.__ottoman;
  if (host) host.remove(); // an older overlay (with its own in-page cursor) gives way to the one-pointer one
  host = document.createElement('div');
  host.id = 'ottoman-overlay';
  host.style.cssText = 'position:fixed;inset:0;pointer-events:none;z-index:2147483647;';
  const root = host.attachShadow({ mode: 'closed' });
  root.innerHTML = `<style>
    .rip { position: fixed; width: 30px; height: 30px; margin: -15px 0 0 -15px; border-radius: 50%; border: 3px solid #0F766E; opacity: 0; }
    .rip.go { animation: rip .45s ease-out; }
    @keyframes rip { from { transform: scale(.3); opacity: 1; } to { transform: scale(1.7); opacity: 0; } }
    .hl { position: fixed; border: 2px solid #0F766E; border-radius: 6px; background: #0F766E14; opacity: 0; transition: opacity .2s; }
    .glow { position: fixed; inset: 0; box-shadow: inset 0 0 0 3px #0F766E99, inset 0 0 28px #0F766E55; opacity: 0; transition: opacity .3s; }
    .pill { position: fixed; right: 12px; bottom: 12px; background: #134E4A; color: #fff; font: 600 12px system-ui, sans-serif; padding: 6px 12px; border-radius: 14px; opacity: 0; transition: opacity .3s; }
    .on { opacity: 1; }
  </style>
  <div class="glow"></div><div class="hl"></div><div class="rip"></div>
  <div class="pill">Ottoman is working…</div>`;
  (document.body || document.documentElement).appendChild(host);
  const $ = (s) => root.querySelector(s);
  let idle;
  host.__ottoman = {
    v: 2,
    ripple(x, y) { const e = $('.rip'); e.style.left = x + 'px'; e.style.top = y + 'px'; e.classList.remove('go'); void e.offsetWidth; e.classList.add('go'); },
    highlight(b) {
      const e = $('.hl');
      if (!b) return e.classList.remove('on');
      Object.assign(e.style, { left: b.x - 3 + 'px', top: b.y - 3 + 'px', width: b.w + 6 + 'px', height: b.h + 6 + 'px' });
      e.classList.add('on');
    },
    busy() {
      $('.glow').classList.add('on'); $('.pill').classList.add('on');
      clearTimeout(idle);
      idle = setTimeout(() => { for (const s of ['.glow', '.pill', '.hl']) $(s).classList.remove('on'); }, 1500);
    },
    hide(hidden) { host.style.display = hidden ? 'none' : ''; },
  };
  return host.__ottoman;
}"##;

const CLICK_INFO: &str = r##"function (risky) { ELEMENT
  el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
  const target = el.closest('button,a,input,[role=button],[role=link],[role=menuitem]') || el;
  const inside = (n, anc) => { for (; n; n = n.parentNode || n.host) if (n === anc) return true; return false; };
  const deepHit = (x, y) => {
    let h = el.ownerDocument.elementFromPoint(x, y);
    while (h && h.shadowRoot) { const d = h.shadowRoot.elementFromPoint(x, y); if (!d || d === h) break; h = d; }
    return h;
  };
  const box = el.getBoundingClientRect();
  const spots = [[0.5, 0.5], [0.25, 0.5], [0.75, 0.5], [0.5, 0.25], [0.5, 0.75], [0.15, 0.15], [0.85, 0.85]];
  let pick = null;
  for (const [fx, fy] of spots) {
    const h = deepHit(box.x + box.width * fx, box.y + box.height * fy);
    if (h && (inside(h, el) || inside(h, target))) { pick = [fx, fy]; break; }
  }
  let blocker = '', overlay = '';
  if (!pick) {
    const h = deepHit(box.x + box.width / 2, box.y + box.height / 2);
    const text = h ? (h.innerText || h.getAttribute('aria-label') || h.tagName).trim().slice(0, 80) : '';
    let real = false;
    for (let n = h; n && n.nodeType === 1; n = n.parentNode?.nodeType === 11 ? n.parentNode.host : n.parentElement) {
      const pos = getComputedStyle(n).position;
      if (n.matches('[role=dialog],[role=alertdialog],[aria-modal=true],dialog') || pos === 'fixed' || pos === 'sticky') { real = true; break; }
    }
    if (real) blocker = text; else overlay = text;
    pick = [0.5, 0.5];
  }
  const names = [target.innerText, target.value, target.getAttribute('aria-label'), target.getAttribute('title')].filter(Boolean).map((s) => String(s).trim());
  const re = new RegExp(risky, 'i');
  const label = (names.find((n) => re.test(n)) || names[0] || '').slice(0, 80);
  const isLink = target.tagName === 'A' && target.hasAttribute('href');
  const control = !!el.closest('button,input,[role=button],[role=menuitem]');
  const short = label.split(/\s+/).filter(Boolean).length <= 6;
  const composed = () => {
    for (let n = target.parentElement, i = 0; n && i < 10; n = n.parentElement, i++) {
      for (const e of n.querySelectorAll('textarea,input[type=text],input:not([type]),[contenteditable=""],[contenteditable=true],[role=textbox]')) {
        if (e.closest('[role=search]') || /search/i.test(e.getAttribute('aria-label') || e.name || '')) continue;
        if (String(e.value ?? e.innerText ?? '').trim()) return true;
      }
      if (n.matches('form,dialog,[role=dialog],[aria-modal=true]')) break;
    }
    return false;
  };
  const opener = /^\W*(reply|reply all|reply to all|comment|add a comment|write a comment)\W*$/i.test(label) && !composed();
  const hit = !isLink && (control || short) && re.test(names.join(' ')) && !opener;
  return { label, isLink, risky: hit, fx: pick[0], fy: pick[1], blocker, overlay };
}"##;

/// True while a document that started loading in the last few seconds is still loading.
const FRESH_LOADING: &str = "document.readyState !== 'complete' && performance.now() < 5000";

/// True when the focused field is multi-line (a textarea or a rich editor marked multi-line), where Enter adds a line.
const MULTILINE_FOCUSED: &str =
    "(() => { const a = document.activeElement; return !!a && (a.tagName === 'TEXTAREA' || a.getAttribute('aria-multiline') === 'true'); })()";

const TYPE_PREP: &str = r##"function (text, clear) { ELEMENT
  el.scrollIntoView({ block: 'center', behavior: 'instant' });
  let input = el;
  while (input && input.tagName !== 'INPUT') input = input.parentNode || input.host;
  if (input && input.type === 'password') return 'password';
  if (input && /^(date|time|datetime-local|month|week|color|range)$/.test(input.type)) {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(input, text);
    input.dispatchEvent(new Event('input', { bubbles: true }));
    input.dispatchEvent(new Event('change', { bubbles: true }));
    return 'set';
  }
  el.focus();
  let a = document.activeElement;
  while (a && (a.shadowRoot?.activeElement || a.contentDocument?.activeElement)) a = a.shadowRoot?.activeElement || a.contentDocument.activeElement;
  if (a !== el && !el.contains(a)) return 'unfocused';
  if (clear) {
    if (el.select) el.select();
    else { const s = el.ownerDocument.getSelection(); s.removeAllRanges(); const rg = el.ownerDocument.createRange(); rg.selectNodeContents(el); s.addRange(rg); }
  }
  return 'focused';
}"##;

const SELECT: &str = r##"function (values) { ELEMENT
  if (el.tagName !== 'SELECT') return 'not a native select; click it and then click the option';
  const want = values.map((v) => v.toLowerCase().trim());
  const matches = [...el.options].filter((o) => want.includes(o.value.toLowerCase()) || want.includes(o.text.toLowerCase().trim()));
  if (!matches.length) return 'no matching option. Options: ' + [...el.options].map((o) => o.text).join(', ');
  for (const o of el.options) o.selected = el.multiple ? matches.includes(o) : o === matches[0];
  el.dispatchEvent(new Event('input', { bubbles: true }));
  el.dispatchEvent(new Event('change', { bubbles: true }));
  return matches.map((o) => o.text);
}"##;

const RISKY_ENTER: &str = r##"(() => {
  let a = document.activeElement;
  while (a?.shadowRoot?.activeElement || a?.contentDocument?.activeElement) a = a.shadowRoot?.activeElement || a.contentDocument.activeElement;
  if (!a) return null;
  if (a.form && a.tagName !== 'TEXTAREA') {
    const b = a.form.querySelector('button:not([type=button]),input[type=submit]');
    return b ? { kind: 'form', label: (b.innerText || b.value || b.getAttribute('aria-label') || 'Submit').trim() } : null;
  }
  if (a.isContentEditable || a.tagName === 'TEXTAREA' || a.getAttribute('role') === 'textbox') {
    const hint = [a.getAttribute('aria-label'), a.getAttribute('placeholder'), a.dataset?.placeholder, a.closest('[aria-label]')?.getAttribute('aria-label')].filter(Boolean).join(' ');
    if (a.getAttribute('role') === 'searchbox' || a.closest('[role=search]') || /search|find|filter/i.test(hint)) return null;
    return { kind: 'box', label: hint.trim().slice(0, 60) || 'text box' };
  }
  return null;
})()"##;

// Resolves once the DOM has had no added, removed or changed nodes or text for 120 ms (at most 800 ms).
// Attribute changes are ignored: animations and carousels change styles all the time.
const QUIET: &str = r##"new Promise((done) => {
  let timer;
  const finish = () => { obs.disconnect(); done(true); };
  const later = () => { clearTimeout(timer); timer = setTimeout(finish, 100); };
  const obs = new MutationObserver(later);
  obs.observe(document, { subtree: true, childList: true, characterData: true });
  later();
  setTimeout(finish, 450);
})"##;

/// Text of the page's visible live status messages (toasts, alerts), newest last.
const STATUS_TEXT: &str = r#"[...document.querySelectorAll('[role=status],[role=alert],[aria-live=polite],[aria-live=assertive]')].filter((e) => e.offsetParent !== null || getComputedStyle(e).position === 'fixed').map((e) => e.innerText.trim()).filter(Boolean).slice(-3).join(' | ')"#;

const READ_PAGE: &str = r##"(() => { let t = document.body.innerText; for (const f of document.querySelectorAll('iframe')) { try { t += '\n[iframe]\n' + f.contentDocument.body.innerText; } catch {} } for (const p of document.querySelectorAll('input[type=password]')) { if (p.value) t = t.split(p.value).join('•••'); } return document.title + '\n' + location.href + '\n\n' + t; })()"##;

fn js(src: &str) -> String {
    src.replace("ELEMENT", ELEMENT)
}

/// A plain "Share" button only opens a share sheet/dialog; nothing is shared until a later
/// send/post step, which stays gated. Exempting the exact label stops the approval prompt for
/// merely opening the dialog (YouTube Share in the smoke test) without weakening real sends.
fn opens_share_dialog(label: &str) -> bool {
    matches!(label.trim().trim_end_matches(['.', '…']).to_lowercase().as_str(), "share" | "share...")
}

/// Tab-index error that teaches instead of stranding the model guessing indices: count, valid
/// range and titles, so it can pick by title/URL from a fresh list.
fn no_tab(index: usize, tabs: &[crate::cdp::Tab]) -> String {
    let list: Vec<String> =
        tabs.iter().enumerate().map(|(i, t)| format!("{i}: {}", if t.title.is_empty() { t.url.as_str() } else { t.title.as_str() })).collect();
    format!(
        "No tab {index}: there are {} tab(s), indices 0-{}. Tabs: {}. Call browser_action tabs and choose by title/URL; indices shift as tabs open and close, so never guess them.",
        tabs.len(),
        tabs.len().saturating_sub(1),
        list.join("; ")
    )
}

/// Labels that affect other people or services (never automatic even in an editor).
fn is_external(action: &str) -> bool {
    let a = action.to_lowercase();
    if a.split('"').nth(1).is_some_and(opens_share_dialog) {
        return false;
    }
    [
        "send",
        "pay",
        "buy",
        "order",
        "checkout",
        "purchase",
        "post",
        "publish",
        "share",
        "reply",
        "comment",
        "tweet",
        "repost",
        "subscribe",
        "donate",
        "transfer",
        "submit",
        "upload",
    ]
    .iter()
    .any(|w| a.contains(w))
}

/// Adds a scheme to bare addresses: http for local hosts, https otherwise.
/// Whether `tab` already shows the site `url` asks for: same host, and its path starts with the asked path
/// ("mail.google.com/mail" matches "mail.google.com/mail/u/0/#inbox"; google.com/maps does not match a search).
fn same_site(url: &str, tab: &str) -> bool {
    fn split(u: &str) -> Option<(String, String)> {
        let rest = u.split_once("://")?.1;
        let rest = rest.split(['?', '#']).next().unwrap_or("");
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = host.to_lowercase();
        Some((host.strip_prefix("www.").unwrap_or(&host).to_string(), path.trim_end_matches('/').to_lowercase()))
    }
    let (Some((h1, p1)), Some((h2, p2))) = (split(url), split(tab)) else { return false };
    !h1.is_empty() && h1 == h2 && (p1.is_empty() || p2 == p1 || p2.starts_with(&format!("{p1}/")))
}

pub fn normalize_url(url: &str) -> String {
    let lower = url.to_lowercase();
    if ["http:", "https:", "file:", "about:", "data:", "chrome:"].iter().any(|s| lower.starts_with(s)) {
        return url.into();
    }
    let local = lower.starts_with("localhost") || lower.starts_with("127.") || regex::Regex::new(r"^\d+\.\d+\.\d+\.\d+").unwrap().is_match(&lower);
    format!("{}://{url}", if local { "http" } else { "https" })
}

/// Points from `from` to `to` (excluding the start, including the exact target) along a curved, hand-like
/// path at the current speed preset. `gentle` (dragging) never overshoots.
pub fn eased_path(from: (f64, f64), to: (f64, f64), gentle: bool) -> Vec<(f64, f64)> {
    static SEED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seed = SEED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    motion::path((from.0 as f32, from.1 as f32), (to.0 as f32, to.1 as f32), seed, gentle)
        .samples(pointer::speed())
        .into_iter()
        .map(|(x, y)| (x as f64, y as f64))
        .collect()
}

#[derive(Clone, Copy, Debug)]
pub struct BoxRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

/// The browser the agent drives, with the refs and screenshot from its latest view.
pub struct Web {
    pub b: Arc<Browser>,
    refs: Refs,
    /// Viewport size and scroll at the last frame the model saw; a grid point is refused if it moved since.
    shot: Option<String>,
    pos: Option<(f64, f64)>,
    /// Cached viewport origin (see `viewport_origin`), refreshed when stale so pointer glides stay cheap.
    origin: Option<((f64, f64, f64), Instant)>,
    /// Action the user just approved, to note at the target once it lands.
    result_note: Option<String>,
    /// In-page highlight/glow/pill on or off (the pointer itself is the desktop one).
    pub show_cursor: bool,
    /// Latest page probe: an editable canvas/document surface, and whether the page is checkout/login/auth.
    editor: bool,
    canvas_editor: bool,
    sensitive: bool,
    page_title: String,
    page_url: String,
    focused: Option<crate::workspace::ElementInfo>,
    selected: Vec<crate::workspace::ElementInfo>,
}

pub enum Outcome {
    Text(String),
    /// Image saved for the user (the model also sees it).
    Image {
        text: String,
        jpeg: Vec<u8>,
    },
}

impl Web {
    pub fn new(b: Arc<Browser>, show_cursor: bool) -> Self {
        Self {
            b,
            refs: Refs::new(),
            shot: None,
            pos: None,
            origin: None,
            result_note: None,
            show_cursor,
            editor: false,
            canvas_editor: false,
            sensitive: false,
            page_title: String::new(),
            page_url: String::new(),
            focused: None,
            selected: vec![],
        }
    }

    /// Structural editor probe: a large visible canvas (Excalidraw and similar), or a visible contenteditable /
    /// textbox editing surface. No screenshots; one small evaluated expression.
    async fn probe_page(&mut self) {
        const PROBE: &str = r#"(() => {
          const vis = (e) => { const r = e.getBoundingClientRect(); const s = getComputedStyle(e); return r.width > 40 && r.height > 40 && s.display !== 'none' && s.visibility !== 'hidden'; };
          const canvas = [...document.querySelectorAll('canvas')].some((c) => vis(c) && c.width * c.height > 20000);
          const editable = [...document.querySelectorAll('[contenteditable="true"],[contenteditable=""],textarea,[role=textbox]')].some(vis);
          const app = !!(window.Excalidraw || document.querySelector('[class*="excalidraw"],[data-testid="excalidraw"]'));
          const el = document.activeElement;
          let focused = null;
          if (el && el !== document.body && el !== document.documentElement) {
            const tag = (el.tagName || 'element').toLowerCase();
            const kind = (el.getAttribute('role') || tag || 'element').toLowerCase();
            if (el.type === 'password') focused = { label: 'password field (blocked)', kind: 'password' };
            else {
              const raw = [el.getAttribute('aria-label'), el.getAttribute('placeholder'), el.getAttribute('name'), el.innerText, el.value]
                .filter((x) => x && String(x).trim()).map((x) => String(x).trim()).join(' ');
              focused = { label: (raw || kind).slice(0, 80), kind };
            }
          }
          const sel = window.getSelection ? window.getSelection().toString().trim() : '';
          const selected = sel ? [{ label: ('selected text "' + sel.slice(0, 80) + '"'), kind: 'text' }] : [];
          return JSON.stringify({ title: document.title, url: location.href, editor: canvas || editable || app, canvasEditor: canvas || app, focused, selected });
        })()"#;
        if let Ok(v) = self.eval(PROBE).await
            && let Some(s) = v.as_str()
            && let Ok(o) = serde_json::from_str::<Value>(s)
        {
            self.page_title = o["title"].as_str().unwrap_or("").to_string();
            self.page_url = o["url"].as_str().unwrap_or("").to_string();
            self.editor = o["editor"].as_bool().unwrap_or(false);
            self.canvas_editor = o["canvasEditor"].as_bool().unwrap_or(false);
            self.sensitive = crate::workspace::sensitive_page(&self.page_title, &self.page_url);
            self.focused = o["focused"].as_object().map(|f| crate::workspace::ElementInfo {
                label: f["label"].as_str().unwrap_or("").to_string(),
                kind: f["kind"].as_str().unwrap_or("").to_string(),
            });
            self.selected = o["selected"]
                .as_array()
                .into_iter()
                .flatten()
                .take(8)
                .filter_map(|f| {
                    Some(crate::workspace::ElementInfo { label: f["label"].as_str()?.to_string(), kind: f["kind"].as_str().unwrap_or("").to_string() })
                })
                .collect();
        }
    }

    /// Focused/selected elements from the latest page probe, never password values.
    pub fn page_context(&self) -> (Option<crate::workspace::ElementInfo>, Vec<crate::workspace::ElementInfo>) {
        if self.sensitive {
            let focused = self.focused.as_ref().filter(|f| f.kind == "password").cloned();
            return (focused, vec![]);
        }
        (self.focused.clone(), self.selected.clone())
    }

    pub fn editor(&self) -> bool {
        self.editor && !self.sensitive
    }

    /// (title, url, editor, sensitive) from the latest page probe, for the workspace context.
    pub fn page_info(&self) -> (String, String, bool, bool) {
        (self.page_title.clone(), self.page_url.clone(), self.editor(), self.sensitive)
    }

    /// Context-aware gate for this page. Automatic single-object edits in a detected editor skip the prompt;
    /// sensitive pages, external/permanent actions and non-editors ask as before.
    async fn gate_ctx(&self, gate: &Gate, action: &str, regex_hit: bool, frame: Option<&[u8]>) -> Option<String> {
        let scope = self.scope().await;
        let ctx = safety::ActionContext {
            action: action.to_string(),
            editor: self.editor(),
            sensitive: self.sensitive,
            permanent: false,
            external: is_external(action),
            target_clear: self.editor(),
        };
        gate.check_context(&ctx, &scope, &safety::place(&scope, ""), regex_hit, frame).await
    }

    pub async fn scope(&self) -> String {
        self.b.url().await
    }

    /// Snapshot text; the refs replace the previous ones.
    pub async fn look(&mut self) -> Result<String, String> {
        let (text, refs) = snapshot::snapshot(&self.b, MAX_LINES).await?;
        self.refs = refs;
        self.probe_page().await;
        Ok(text)
    }

    /// A screenshot of the viewport, squared for the 0-1000 grid, and remembered for grid clicks.
    pub async fn frame(&mut self) -> Result<Vec<u8>, String> {
        let data = self.hidden(|b| async move { b.send("Page.captureScreenshot", json!({ "format": "jpeg", "quality": 60 })).await }).await?;
        self.shot = Some(self.viewport().await?);
        let bytes = base64::engine::general_purpose::STANDARD.decode(data["data"].as_str().unwrap_or("")).map_err(|e| e.to_string())?;
        // Decode and re-encode off the async threads: this runs on every observe.
        tokio::task::spawn_blocking(move || files::squared_jpeg(&image::load_from_memory(&bytes).map_err(|e| e.to_string())?))
            .await
            .map_err(|e| e.to_string())?
    }

    /// A screenshot of the whole screen, which keeps Ottoman's one (desktop) pointer visible for aim checks —
    /// a CDP viewport capture could never see it. Squared like other frames. The tab is brought to the front
    /// first: CDP clicks land on a covered tab, but a screen capture of it would show the window covering it,
    /// and the aim check would refuse a correct click.
    async fn frame_with_pointer(&mut self) -> Result<Vec<u8>, String> {
        let _ = self.b.send("Page.bringToFront", json!({})).await;
        tokio::time::sleep(Duration::from_millis(60)).await; // let the pointer window paint at its target
        let shot = tokio::task::spawn_blocking(|| desktop::capture_screen().and_then(|img| files::squared_jpeg(&image::DynamicImage::ImageRgba8(img))))
            .await
            .map_err(|e| e.to_string())?;
        // Debugging aim verdicts: OTTOMAN_AIM_DIR keeps every aim screenshot.
        if let (Ok(dir), Ok(jpeg)) = (std::env::var("OTTOMAN_AIM_DIR"), &shot) {
            let _ = std::fs::write(format!("{dir}/aim-{}.jpg", crate::chrome::nonce()), jpeg);
        }
        shot
    }

    /// Converts viewport pixel (x, y) to the 0-1000 grid over the squared screenshot the model sees.
    async fn grid_of(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        let v = self.viewport().await.ok()?;
        let n: Vec<f64> = v.split(',').map(|s| s.parse().unwrap_or(0.0)).collect();
        let side = n.first().copied().unwrap_or(0.0).max(n.get(1).copied().unwrap_or(0.0));
        (side > 0.0).then(|| (x / side * 1000.0, y / side * 1000.0))
    }

    /// Asks the vision model, looking at the pointer position in a fresh screenshot, whether the aim is on the
    /// right spot. Returns a message for the model to look again when it clearly is not.
    async fn aim_check(&mut self, gate: &Gate, action: &str, position: &str, px: (f64, f64)) -> Option<String> {
        if !gate.vision_on() || !pointer::enabled() {
            return None;
        }
        // Let the pointer's glide and the target highlight settle before the screenshot.
        tokio::time::sleep(Duration::from_millis(120)).await;
        let frame = self.frame_with_pointer().await.ok()?;
        let pos = match self.grid_of(px.0, px.1).await {
            Some((gx, gy)) => format!("grid x={gx:.0}, y={gy:.0} on the screenshot ({position})"),
            None => position.to_string(),
        };
        if gate.aim_ok(action, &pos, Some(&frame)).await {
            return None;
        }
        Some(format!(
            "Aim check: the pointer at {pos} looked off for {action} on the screenshot; look at the fresh view and adjust if the action targeted the wrong spot."
        ))
    }

    async fn viewport(&self) -> Result<String, String> {
        let m = self.b.send("Page.getLayoutMetrics", json!({})).await?;
        let v = &m["cssLayoutViewport"];
        Ok(format!("{},{},{},{}", v["clientWidth"], v["clientHeight"], v["pageX"], v["pageY"]))
    }

    async fn grid_point(&self, x: f64, y: f64) -> Result<(f64, f64), String> {
        let now = self.viewport().await?;
        let shot = self.shot.as_ref().ok_or("No screenshot of this page yet. Use look first, then click X Y.")?;
        if now != *shot {
            return Err("The page moved or resized since the last screenshot. Look again, then click X Y again.".into());
        }
        let n: Vec<f64> = now.split(',').map(|s| s.parse().unwrap_or(0.0)).collect();
        let (w, h) = (n[0], n[1]);
        let side = w.max(h);
        let mut p = (x / 1000.0 * side, y / 1000.0 * side);
        // Near-edge misses (within 2% of the side) clamp onto the page: bottom-of-page targets like a
        // message box sit exactly there, and rejecting them cost a full re-observe each time.
        let slack = side * 0.02;
        if p.0 >= -slack && p.0 <= w + slack && p.1 >= -slack && p.1 <= h + slack {
            p = (p.0.clamp(1.0, (w - 1.0).max(1.0)), p.1.clamp(1.0, (h - 1.0).max(1.0)));
            return Ok(p);
        }
        Err(format!(
            "That point is outside the page, in the black padding of the square-padded screenshot. For this page the valid grid is x 0-{:.0}, y 0-{:.0} (the content does not fill the square); pick a point inside that range, preferring a ref when one exists.",
            w / side * 1000.0,
            h / side * 1000.0
        ))
    }

    async fn call(&self, r: usize, f: &str, args: Vec<Value>) -> Result<Value, String> {
        let backend = *self.refs.get(&r).ok_or_else(|| format!("Unknown ref {r}. Look again."))?;
        let obj = self
            .b
            .send("DOM.resolveNode", json!({ "backendNodeId": backend }))
            .await
            .map_err(|_| format!("Element {r} is gone (page changed). Look again."))?;
        let r = self
            .b
            .send(
                "Runtime.callFunctionOn",
                json!({ "objectId": obj["object"]["objectId"], "functionDeclaration": js(f), "arguments": args.into_iter().map(|v| json!({ "value": v })).collect::<Vec<_>>(), "returnByValue": true }),
            )
            .await?;
        if let Some(e) = r.get("exceptionDetails") {
            return Err(e["exception"]["description"].as_str().or(e["text"].as_str()).unwrap_or("script error").into());
        }
        Ok(r["result"]["value"].clone())
    }

    /// Bounding box of an element in main-frame viewport coordinates (what CDP input uses).
    async fn rect(&self, r: usize) -> Result<BoxRect, String> {
        let backend = *self.refs.get(&r).ok_or_else(|| format!("Unknown ref {r}. Look again."))?;
        let q = self.b.send("DOM.getContentQuads", json!({ "backendNodeId": backend })).await?;
        let quad: Vec<f64> = q["quads"][0].as_array().ok_or(format!("Element {r} is not visible."))?.iter().filter_map(Value::as_f64).collect();
        if quad.len() < 8 {
            return Err(format!("Element {r} is not visible."));
        }
        let xs = [quad[0], quad[2], quad[4], quad[6]];
        let ys = [quad[1], quad[3], quad[5], quad[7]];
        let (x, y) = (xs.iter().cloned().fold(f64::MAX, f64::min), ys.iter().cloned().fold(f64::MAX, f64::min));
        Ok(BoxRect { x, y, w: xs.iter().cloned().fold(f64::MIN, f64::max) - x, h: ys.iter().cloned().fold(f64::MIN, f64::max) - y })
    }

    async fn center(&self, r: usize) -> Result<(f64, f64), String> {
        let b = self.rect(r).await?;
        Ok((b.x + b.w / 2.0, b.y + b.h / 2.0))
    }

    /// Where the page viewport sits on the physical screen: (origin x, origin y, device pixel ratio), from the
    /// window geometry the page reports. The browser chrome above/around the viewport is estimated from the
    /// outer/inner size difference, so this is accurate to a few pixels — plenty for drawing a circle or arrow
    /// around a control, and never used for clicking.
    async fn viewport_origin(&mut self) -> Result<(f64, f64, f64), String> {
        if let Some((origin, at)) = self.origin
            && at.elapsed() < Duration::from_secs(2)
        {
            return Ok(origin);
        }
        let v = self
            .eval("JSON.stringify([window.screenX, window.screenY, window.outerWidth, window.outerHeight, window.innerWidth, window.innerHeight, window.devicePixelRatio])")
            .await?;
        let text = v.as_str().ok_or("Chrome did not report its window position.")?;
        let n: Vec<f64> = serde_json::from_str(text).map_err(|e| e.to_string())?;
        if n.len() < 7 || n[6] <= 0.0 {
            return Err("Chrome did not report its window position.".into());
        }
        let side = ((n[2] - n[4]) / 2.0).max(0.0);
        let top = (n[3] - n[5] - side).max(0.0);
        let origin = ((n[0] + side) * n[6], (n[1] + top) * n[6], n[6]);
        self.origin = Some((origin, Instant::now()));
        Ok(origin)
    }

    /// Screen rectangle (left, top, width, height) of an element ref, for annotations.
    pub async fn screen_rect_of_ref(&mut self, r: usize) -> Result<(i32, i32, i32, i32), String> {
        let b = self.rect(r).await?;
        let (ox, oy, dpr) = self.viewport_origin().await?;
        Ok(((ox + b.x * dpr).round() as i32, (oy + b.y * dpr).round() as i32, (b.w * dpr).round() as i32, (b.h * dpr).round() as i32))
    }

    /// Screen point for a 0-1000 grid point on the latest page screenshot, for annotations.
    pub async fn screen_point_of_grid(&mut self, x: f64, y: f64) -> Result<(i32, i32), String> {
        let (vx, vy) = self.grid_point(x, y).await?;
        let (ox, oy, dpr) = self.viewport_origin().await?;
        Ok(((ox + vx * dpr).round() as i32, (oy + vy * dpr).round() as i32))
    }

    async fn scroll_into_view(&self, r: usize) -> Result<(), String> {
        self.call(r, "function () { ELEMENT el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' }); }", vec![]).await.map(|_| ())
    }

    // --- pointer ------------------------------------------------------------------------------------------------

    async fn overlay(&self, call: &str) {
        if !self.show_cursor {
            return;
        }
        // Never let the overlay break an action (a page with a strict CSP or mid-navigation).
        let _ = self.b.send_t("Runtime.evaluate", json!({ "expression": format!("({ENSURE_OVERLAY})().{call}") }), Duration::from_secs(5)).await;
    }

    async fn hidden<F, Fut>(&self, f: F) -> Result<Value, String>
    where
        F: FnOnce(Arc<Browser>) -> Fut,
        Fut: Future<Output = Result<Value, String>>,
    {
        self.overlay("hide(true)").await;
        let r = f(self.b.clone()).await;
        self.overlay("hide(false)").await;
        r
    }

    /// Glides to (x, y) along a curved path. The first move starts a little up and to the left, like a hand
    /// coming in. The one desktop pointer glides over Chrome in step (screen coords via the viewport origin;
    /// a few pixels of estimate never affect the CDP click itself). Step pacing follows the speed preset and
    /// stays at or under the old straight-line timing at Balanced/Fast.
    async fn move_to(&mut self, x: f64, y: f64, buttons: u8) -> Result<(), String> {
        if buttons == 0 && self.pos == Some((x, y)) {
            return Ok(());
        }
        let from = self.pos.unwrap_or(((x - 120.0).max(0.0), (y - 80.0).max(0.0)));
        self.overlay("busy()").await;
        if let Ok((ox, oy, dpr)) = self.viewport_origin().await {
            pointer::glide_gentle((ox + x * dpr).round() as i32, (oy + y * dpr).round() as i32, buttons != 0);
        }
        let step_sleep = match pointer::speed() {
            Speed::Deliberate => Duration::from_millis(12),
            Speed::Balanced => Duration::from_millis(8),
            Speed::Fast => Duration::from_millis(3),
        };
        for (px, py) in eased_path(from, (x, y), buttons != 0) {
            let mut ev = json!({ "type": "mouseMoved", "x": px, "y": py, "buttons": buttons });
            if buttons != 0 {
                ev["button"] = json!("left");
            }
            self.b.send("Input.dispatchMouseEvent", ev).await?;
            tokio::time::sleep(step_sleep).await;
        }
        self.pos = Some((x, y));
        Ok(())
    }

    /// Moves to the point and clicks. Returns a dialog if the click opened one.
    async fn mouse_click(&mut self, x: f64, y: f64, right: bool, count: u8, highlight: Option<BoxRect>) -> Result<Option<Dialog>, String> {
        if let Some(b) = highlight {
            self.overlay(&format!("highlight({{\"x\":{},\"y\":{},\"w\":{},\"h\":{}}})", b.x, b.y, b.w, b.h)).await;
        }
        self.move_to(x, y, 0).await?;
        // A beat on the target before pressing, like a hand settling (menus/tooltips get their hover).
        tokio::time::sleep(pointer::speed().hover_dwell()).await;
        let button = if right { "right" } else { "left" };
        let mut dialog = None;
        // A real double-click is two press/release pairs with clickCount 1 then 2.
        for n in 1..=count {
            self.b.send("Input.dispatchMouseEvent", json!({ "type": "mousePressed", "x": x, "y": y, "button": button, "clickCount": n })).await?;
            dialog = self
                .b
                .race_dialog(self.b.send("Input.dispatchMouseEvent", json!({ "type": "mouseReleased", "x": x, "y": y, "button": button, "clickCount": n })))
                .await?;
            if dialog.is_some() {
                break;
            }
        }
        if dialog.is_none() {
            pointer::tap();
            self.overlay("highlight(null)").await;
        }
        Ok(dialog)
    }

    async fn wheel(&mut self, x: f64, y: f64, dy: f64) -> Result<(), String> {
        self.move_to(x, y, 0).await?;
        self.b.send("Input.dispatchMouseEvent", json!({ "type": "mouseWheel", "x": x, "y": y, "deltaX": 0, "deltaY": dy })).await.map(|_| ())
    }

    // --- settling -----------------------------------------------------------------------------------------------

    async fn eval(&self, expr: &str) -> Result<Value, String> {
        let r = self.b.send_t("Runtime.evaluate", json!({ "expression": expr, "returnByValue": true }), Duration::from_secs(5)).await?;
        Ok(r["result"]["value"].clone())
    }

    /// Lets navigation or re-rendering triggered by an action settle before the next look.
    async fn settle(&self) {
        let mut rx = self.b.cdp.subscribe();
        // Until the page stops adding or changing content for a moment (an action's effect has landed), at most 800 ms.
        // A navigation destroys the page's context, which ends the wait early; the load wait below covers it.
        let _ = self.b.send_t("Runtime.evaluate", json!({ "expression": QUIET, "awaitPromise": true }), Duration::from_secs(2)).await;
        if self.b.dialog().is_some() {
            return;
        }
        // Wait for `load` only when a document is new (this action navigated). Apps like Gmail never reach
        // "complete"; waiting there cost every action the full 10 s.
        if self.eval(FRESH_LOADING).await.ok().and_then(|v| v.as_bool()) == Some(true) {
            self.b.wait_load(&mut rx, Duration::from_secs(10)).await;
        }
    }

    /// Cheap fingerprint of the page, to tell whether an action did anything. Native checkbox/radio/option state
    /// and enabled controls count too: ticking a box that enables Send changes no text.
    async fn signature(&self) -> Option<String> {
        self.eval(
            "location.href + '|' + document.body.innerText.length + '|' + document.getElementsByTagName('*').length + '|' + \
             document.querySelectorAll('[aria-pressed=\"true\"],[aria-selected=\"true\"],[aria-checked=\"true\"],[aria-expanded=\"true\"]').length + '|' + \
             document.querySelectorAll(':checked').length + '|' + document.querySelectorAll(':disabled').length",
        )
        .await
        .ok()?
        .as_str()
        .map(String::from)
    }

    /// Lets the page settle, then reports. With `before`, also says when nothing changed.
    async fn after(&self, mut prefix: String, before: Option<String>) -> Result<String, String> {
        self.settle().await;
        if let Some(d) = self.b.dialog() {
            return Ok(format!("{prefix}\nA {} dialog opened: \"{}\". Use dialog accept or dialog dismiss.", d.kind, d.message));
        }
        if let Some(before) = before {
            // Single-page apps can take a moment to react; recheck briefly before calling it a no-op.
            let mut same = true;
            for _ in 0..3 {
                same = self.signature().await.as_ref() == Some(&before);
                if !same {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            if same {
                prefix += " NOTHING CHANGED on the page after this (same address and content). Do not repeat it; try a different element, read, or look.";
                return Ok(prefix);
            }
        }
        // Confirmations such as "Message sent" are often brief toasts gone before the next look; what the page
        // announced right after the action is recorded with it, so the done check can see it.
        if let Ok(Value::String(said)) = self.eval(STATUS_TEXT).await
            && !said.is_empty()
        {
            prefix += &format!(" The page said: \"{}\".", crate::memory::clip_chars(&said, 160));
        }
        Ok(prefix)
    }

    async fn press_key(&self, combo: &str) -> Result<(), String> {
        let (down, up) = key_events(combo);
        self.b.send("Input.dispatchKeyEvent", down).await?;
        self.b.race_dialog(self.b.send("Input.dispatchKeyEvent", up)).await?;
        Ok(())
    }
}

/// CDP keyDown/keyUp events for a combo like "Control+a", "Escape" or "F2".
fn key_events(combo: &str) -> (Value, Value) {
    {
        let mut parts: Vec<&str> = combo.split('+').collect();
        let key = parts.pop().unwrap_or("");
        let mods = parts.iter().fold(0u8, |m, p| {
            m | match p.to_lowercase().as_str() {
                "alt" => 1,
                "control" | "ctrl" => 2,
                "meta" => 4,
                "shift" => 8,
                _ => 0,
            }
        });
        // Model-written names vary in case and spelling ("escape", "Esc"). No "Return" alias: `press` gates
        // Enter by name, and an alias would slip past that check.
        let known: Option<(&str, u32, Option<&str>)> = match key.to_ascii_lowercase().as_str() {
            "enter" => Some(("Enter", 13, Some("\r"))),
            "tab" => Some(("Tab", 9, None)),
            "escape" | "esc" => Some(("Escape", 27, None)),
            "backspace" => Some(("Backspace", 8, None)),
            "delete" | "del" => Some(("Delete", 46, None)),
            "arrowup" | "up" => Some(("ArrowUp", 38, None)),
            "arrowdown" | "down" => Some(("ArrowDown", 40, None)),
            "arrowleft" | "left" => Some(("ArrowLeft", 37, None)),
            "arrowright" | "right" => Some(("ArrowRight", 39, None)),
            "pageup" => Some(("PageUp", 33, None)),
            "pagedown" => Some(("PageDown", 34, None)),
            "home" => Some(("Home", 36, None)),
            "end" => Some(("End", 35, None)),
            "space" | " " => Some((" ", 32, Some(" "))),
            "volumeup" => Some(("AudioVolumeUp", 175, None)),
            "volumedown" => Some(("AudioVolumeDown", 174, None)),
            "volumemute" => Some(("AudioVolumeMute", 173, None)),
            "mediaplaypause" => Some(("MediaPlayPause", 179, None)),
            _ => None,
        };
        let fkey = key.strip_prefix(['F', 'f']).and_then(|n| n.parse::<u32>().ok()).filter(|n| (1..=12).contains(n));
        let (k, code, text) = match (known, fkey) {
            (Some((k, c, t)), _) => (k.to_string(), c, t.map(String::from)),
            (None, Some(n)) => (format!("F{n}"), 111 + n, None),
            // CDP rejects multi-character `text`, so only a single character types anything.
            _ => (
                key.to_string(),
                key.to_uppercase().chars().next().map(|c| c as u32).unwrap_or(0),
                (mods & !8 == 0 && key.chars().count() == 1).then(|| key.to_string()),
            ),
        };
        let code_name = if key.chars().count() == 1 { format!("Key{}", key.to_uppercase()) } else { k.clone() };
        let mut down = json!({ "type": if text.is_some() { "keyDown" } else { "rawKeyDown" }, "key": k, "code": code_name, "windowsVirtualKeyCode": code, "modifiers": mods });
        if let Some(t) = text {
            down["text"] = json!(t);
        }
        // CDP key events do not trigger a real paste by themselves; the command makes Ctrl+V read the clipboard.
        if mods & 2 != 0 && key.eq_ignore_ascii_case("v") {
            down["commands"] = json!(["paste"]);
        }
        let up = json!({ "type": "keyUp", "key": k, "code": code_name, "windowsVirtualKeyCode": code, "modifiers": mods });
        (down, up)
    }
}

impl Web {
    /// Describes what pressing Enter in the focused field would do, if that is risky: submit a form whose submit
    /// button is risky, or send from a text box outside a form (social sites post on Enter). Search boxes are exempt.
    async fn risky_enter(&self) -> Result<String, String> {
        // In a detected canvas/document editor (Excalidraw, Docs) Enter commits the text object;
        // it does not send anything. Asking there was pure friction. Chat/message boxes are not
        // editors, so their Enter-to-send gate is unchanged.
        // Only a real canvas editor (large canvas / Excalidraw), never a chat textarea: the
        // generic editor probe also matches Messenger's message box, whose Enter must gate.
        if self.canvas_editor && !self.sensitive {
            return Ok(String::new());
        }
        let r = self.eval(RISKY_ENTER).await?;
        if r.is_null() {
            return Ok(String::new());
        }
        let label = r["label"].as_str().unwrap_or("").trim().to_string();
        let label = if label.is_empty() { "text box".to_string() } else { label };
        Ok(if r["kind"] == "box" {
            format!("Press Enter to send in \"{label}\"")
        } else if safety::is_risky(&label) {
            format!("Press Enter to submit (\"{label}\")")
        } else {
            String::new()
        })
    }

    /// When Enter would submit the focused field's form but the browser's own validation will block it (required
    /// fields still empty or invalid), the labels of those fields. Enter there submits nothing, so Ottoman skips
    /// it instead of asking the user to approve a submit that cannot happen.
    async fn incomplete_form(&self) -> Option<String> {
        let v = self
            .eval(
                "(() => { const f = document.activeElement?.form; if (!f || f.noValidate || f.checkValidity()) return null;
                 return [...f.elements].filter(e => e.willValidate && !e.validity.valid)
                   .map(e => (e.labels?.[0]?.innerText || e.getAttribute('aria-label') || e.name || e.placeholder || e.type || '').trim())
                   .filter(Boolean).slice(0, 5).join(', ') || 'some fields'; })()",
            )
            .await
            .ok()?;
        v.as_str().map(str::to_string)
    }

    async fn gate(&mut self, gate: &Gate, action: &str, regex_hit: bool, frame: Option<&[u8]>) -> Option<String> {
        // Keys act on the focused field: anchor the review card there, not at wherever the pointer last was.
        let at = self
            .eval("(() => { const r = document.activeElement?.getBoundingClientRect(); return r ? [r.left + r.width / 2, r.top + r.height / 2] : null; })()")
            .await;
        if let Ok(v) = at
            && let (Some(x), Some(y)) = (v[0].as_f64(), v[1].as_f64())
            && let Ok((ox, oy, dpr)) = self.viewport_origin().await
        {
            gate.set_anchor(Some(((ox + x * dpr).round() as i32, (oy + y * dpr).round() as i32)));
        }
        let out = self.gate_ctx(gate, action, regex_hit, frame).await;
        gate.set_anchor(None);
        out
    }

    // --- actions ------------------------------------------------------------------------------------------------

    pub async fn navigate(&mut self, url: &str) -> Result<String, String> {
        // Never take the user's page away: in their tab, the page opens in an agent tab instead.
        if !self.b.owns(&self.b.target()) {
            self.b.new_tab(&normalize_url(url)).await?;
            self.pos = None;
            return Ok(format!("Opened {} in a new tab (the tab you were in is the user's and stays as it was).", normalize_url(url)));
        }
        let mut rx = self.b.cdp.subscribe();
        let r = self.b.send("Page.navigate", json!({ "url": normalize_url(url) })).await?;
        if let Some(e) = r["errorText"].as_str() {
            return Err(format!("Navigation failed: {e}"));
        }
        self.b.wait_load(&mut rx, Duration::from_secs(15)).await;
        Ok(format!("Opened {}.", normalize_url(url)))
    }

    pub async fn back(&mut self) -> Result<String, String> {
        self.b.send("Runtime.evaluate", json!({ "expression": "history.back()" })).await?;
        self.after("Went back.".into(), None).await
    }

    /// The gate text a click on `r` is checked with (same label as `click`) and its screen point, so an
    /// approval can be bound to it.
    pub async fn click_target(&mut self, r: usize) -> Result<(String, (i32, i32)), String> {
        let info = self.call(r, CLICK_INFO, vec![json!(safety::RISKY.as_str().trim_start_matches("(?i)"))]).await?;
        let label = info["label"].as_str().unwrap_or("");
        let b = self.rect(r).await?;
        let (fx, fy) = (info["fx"].as_f64().unwrap_or(0.5), info["fy"].as_f64().unwrap_or(0.5));
        let (ox, oy, dpr) = self.viewport_origin().await?;
        let pt = ((ox + (b.x + b.w * fx) * dpr).round() as i32, (oy + (b.y + b.h * fy) * dpr).round() as i32);
        Ok((format!("Click \"{label}\""), pt))
    }

    pub async fn click(&mut self, gate: &Gate, r: usize, right: bool, double: bool, frame: Option<&[u8]>) -> Result<String, String> {
        let t0 = Instant::now();
        let info = self.call(r, CLICK_INFO, vec![json!(safety::RISKY.as_str().trim_start_matches("(?i)"))]).await?;
        let t_info = t0.elapsed().as_millis();
        let s = |k: &str| info[k].as_str().unwrap_or("").to_string();
        let label = s("label");
        if !s("blocker").is_empty() {
            return Ok(format!("Not clicked: element {r} is covered by \"{}\" (a popup, dialog or fixed bar). Close it or scroll first.", s("blocker")));
        }
        let b = self.rect(r).await?;
        let (fx, fy) = (info["fx"].as_f64().unwrap_or(0.5), info["fy"].as_f64().unwrap_or(0.5));
        let (x, y) = (b.x + b.w * fx, b.y + b.h * fy);
        let gated = !info["isLink"].as_bool().unwrap_or(false);
        // The page script applies RISKY with context (real control or short label; Reply/Comment only when
        // something is composed); a plain "Share" still only opens a sheet.
        let risky = info["risky"].as_bool().unwrap_or(false) && !opens_share_dialog(&label);
        // A long label is content that names itself (an email row); its risk check is text-only (~0.5 s, cached)
        // instead of sending the screenshot (~3-4 s). Short labels ("OK", "Continue") keep the picture: their
        // meaning depends on the dialog around them.
        let long = label.split_whitespace().count() > 6;
        let check_frame = if long { None } else { frame };
        if let Some(declined) = self.approach_gated(gate, gated, &format!("Click \"{label}\""), risky, check_frame, x, y, Some(b)).await? {
            return Ok(declined);
        }
        let t_gate = t0.elapsed().as_millis();
        let before_sig = self.signature().await;
        let t_sig = t0.elapsed().as_millis();
        // Vision checks cost seconds per click (5.4s median in the smoke test). Ref clicks on a known,
        // ordinary label are element-exact, so aim/change vision runs only for risky or unknown targets.
        // Send-type words count on short labels only: a long label is content (an email row that says "replying").
        let short = label.split_whitespace().count() <= 6;
        let check_vision = gate.vision_on() && (risky || label.trim().is_empty() || (short && is_external(&format!("Click \"{label}\""))));
        let before_frame = if check_vision { self.frame_with_pointer().await.ok() } else { None };
        let aim_note = if check_vision { self.aim_check(gate, &format!("Click \"{label}\""), &format!("label \"{label}\""), (x, y)).await } else { None };
        if let Some(n) = &aim_note {
            // A known-bad aim on a risky/unknown target must not click: re-observe instead.
            return Ok(format!("Not clicked: {n} Observe again and pick the exact ref; do not claim this was clicked."));
        }
        self.mouse_click(x, y, right, if double { 2 } else { 1 }, None).await?;
        let via = if s("overlay").is_empty() { String::new() } else { format!(" (through \"{}\" layered on top)", s("overlay")) };
        let kind = if double {
            "Double-clicked"
        } else if right {
            "Right-clicked"
        } else {
            "Clicked"
        };
        let t_input = t0.elapsed().as_millis();
        let mut out = self.after(format!("{kind} \"{label}\"{via}."), before_sig).await?;
        tracing::debug!("timing: click info {t_info} gate {t_gate} sig {t_sig} input {t_input} settle {} ms", t0.elapsed().as_millis());
        self.note_result(x, y).await;
        if let Some(before) = before_frame
            && let Ok(after) = self.frame_with_pointer().await
            && !gate.change_ok(&format!("Click \"{label}\""), &before, &after).await
        {
            out += " Screen check: the screen does not visibly look as intended after this action; look again.";
        }
        Ok(out)
    }

    /// Glides the cursor to (x, y) while the risk check runs, so the check costs no extra time; then asks the user
    /// if it said so. Returns the "declined" message, or None to go ahead.
    #[allow(clippy::too_many_arguments)]
    async fn approach_gated(
        &mut self,
        gate: &Gate,
        gated: bool,
        action: &str,
        regex_hit: bool,
        frame: Option<&[u8]>,
        x: f64,
        y: f64,
        highlight: Option<BoxRect>,
    ) -> Result<Option<String>, String> {
        let scope = self.scope().await;
        let place = safety::place(&scope, "");
        let ctx = safety::ActionContext {
            action: action.to_string(),
            editor: self.editor(),
            sensitive: self.sensitive,
            permanent: false,
            external: is_external(action),
            target_clear: self.editor(),
        };
        let automatic = gated && safety::classify(&ctx) == safety::RiskCategory::Automatic;
        let check = async { gated && !automatic && gate.needs_ask(action, &place, regex_hit, frame).await };
        let glide = async {
            if let Some(b) = highlight {
                self.overlay(&format!("highlight({{\"x\":{},\"y\":{},\"w\":{},\"h\":{}}})", b.x, b.y, b.w, b.h)).await;
            }
            self.move_to(x, y, 0).await
        };
        let (ask, moved) = tokio::join!(check, glide);
        moved?;
        if ask {
            // Anchor the review card at the real target (screen coords; estimate is fine for presentation).
            if let Ok((ox, oy, dpr)) = self.viewport_origin().await {
                gate.set_anchor(Some(((ox + x * dpr).round() as i32, (oy + y * dpr).round() as i32)));
            }
            if let Some(declined) = gate.gate(action, &scope, &place).await {
                self.overlay("highlight(null)").await;
                return Ok(Some(declined));
            }
            // Approved consequential/irreversible action: a brief result note lands at the target after it
            // runs (see click), so the user sees what changed without another interruption.
            self.result_note = Some(action.to_string());
        }
        Ok(None)
    }

    pub async fn click_at(&mut self, gate: &Gate, x: f64, y: f64, right: bool, double: bool, frame: Option<&[u8]>) -> Result<String, String> {
        let (cx, cy) = self.grid_point(x, y).await?;
        let label = self
            .eval(&format!(
                "(() => {{ const e = document.elementFromPoint({cx}, {cy})?.closest('button,a,input,[role=button]') || document.elementFromPoint({cx}, {cy});
                 return e ? [e.innerText, e.value, e.getAttribute('aria-label'), e.getAttribute('title')].filter(Boolean).join(' ').trim().slice(0, 80) : ''; }})()"
            ))
            .await?;
        let label = label.as_str().unwrap_or("").to_string();
        let risky = safety::is_risky(&label) && !opens_share_dialog(&label);
        if let Some(declined) = self.approach_gated(gate, true, &format!("Click \"{label}\""), risky, frame, cx, cy, None).await? {
            return Ok(declined);
        }
        let before = self.signature().await;
        let before_frame = if gate.vision_on() { self.frame_with_pointer().await.ok() } else { None };
        let aim_note = self.aim_check(gate, &format!("Click \"{label}\""), &format!("label \"{label}\""), (cx, cy)).await;
        if let Some(n) = &aim_note {
            // Grid points are where grounding goes wrong; a bad aim means do not click there.
            return Ok(format!("Not clicked: {n} Observe again, prefer the element ref, and do not claim this was clicked."));
        }
        self.mouse_click(cx, cy, right, if double { 2 } else { 1 }, None).await?;
        let mut out = self.after(format!("Clicked at {},{}.", cx.round(), cy.round()), before).await?;
        self.note_result(cx, cy).await;
        if let Some(before) = before_frame
            && let Ok(after) = self.frame_with_pointer().await
            && !gate.change_ok(&format!("Click \"{label}\""), &before, &after).await
        {
            out += " Screen check: the screen does not visibly look as intended after this action; look again.";
        }
        Ok(out)
    }

    /// Tiered-trust result note: after an approved consequential action lands, a short label at the target
    /// says what changed. Capture-excluded overlay, expires on its own, never blocks input.
    async fn note_result(&mut self, x: f64, y: f64) {
        let Some(action) = self.result_note.take() else { return };
        if let Ok((ox, oy, dpr)) = self.viewport_origin().await {
            let at = ((ox + x * dpr) as f32, (oy + y * dpr) as f32);
            crate::overlay::annotate(crate::overlay::Shape::Label { at, text: format!("Done: {action}") }, crate::overlay::Color::White, 3.5);
        }
    }

    pub async fn hover(&mut self, r: Option<usize>, point: Option<(f64, f64)>) -> Result<String, String> {
        let (x, y) = match (r, point) {
            (Some(r), _) => {
                self.scroll_into_view(r).await?;
                self.center(r).await?
            }
            (None, Some((x, y))) => self.grid_point(x, y).await?,
            _ => return Err("hover needs a ref or a point.".into()),
        };
        self.move_to(x, y, 0).await?;
        tokio::time::sleep(pointer::speed().hover_dwell() + Duration::from_millis(260)).await;
        self.after("Hovering.".into(), None).await
    }

    pub async fn drag(
        &mut self,
        from: (Option<usize>, Option<(f64, f64)>),
        to: (Option<usize>, Option<(f64, f64)>),
        by: Option<(f64, f64)>,
    ) -> Result<String, String> {
        let from_pt = match from {
            (Some(r), _) => {
                self.scroll_into_view(r).await?;
                self.center(r).await?
            }
            (None, Some((x, y))) => self.grid_point(x, y).await?,
            _ => return Err("drag needs a start.".into()),
        };
        let to_pt = match (to, by) {
            (_, Some((dx, dy))) => (from_pt.0 + dx, from_pt.1 + dy),
            ((Some(r), _), _) => self.center(r).await?,
            ((None, Some((x, y))), _) => self.grid_point(x, y).await?,
            _ => return Err("drag needs an end.".into()),
        };
        let before = self.signature().await;
        self.move_to(from_pt.0, from_pt.1, 0).await?;
        // Hover dwell so selection handles/tool state register before the press.
        tokio::time::sleep(pointer::speed().hover_dwell() + Duration::from_millis(120)).await;
        self.b
            .send(
                "Input.dispatchMouseEvent",
                json!({ "type": "mousePressed", "x": from_pt.0, "y": from_pt.1, "button": "left", "buttons": 1, "clickCount": 1 }),
            )
            .await?;
        // Press dwell: moving instantly reads as a click and canvas apps drop the grab.
        tokio::time::sleep(pointer::speed().pacing() + Duration::from_millis(160)).await;
        self.move_to(to_pt.0, to_pt.1, 1).await?;
        // Settle on the drop point before releasing so the app commits the drop.
        tokio::time::sleep(pointer::speed().pacing() + Duration::from_millis(140)).await;
        self.b
            .send("Input.dispatchMouseEvent", json!({ "type": "mouseReleased", "x": to_pt.0, "y": to_pt.1, "button": "left", "buttons": 0, "clickCount": 1 }))
            .await?;
        self.after("Dragged.".into(), before).await
    }

    pub async fn type_text(&mut self, gate: &Gate, r: usize, text: &str, clear: bool, enter: bool, frame: Option<&[u8]>) -> Result<String, String> {
        let mode = self.call(r, TYPE_PREP, vec![json!(text), json!(clear)]).await?;
        let mode = mode.as_str().unwrap_or("");
        if mode == "password" {
            return Err("That is a password field. Ottoman never types passwords; ask the user to type it themselves in the browser.".into());
        }
        if mode == "unfocused" {
            // Not focusable by script (a label or wrapper); a real click usually focuses the right field.
            let (x, y) = self.center(r).await?;
            self.mouse_click(x, y, false, 1, None).await?;
            if clear {
                self.press_key("Control+A").await?;
            }
        }
        if mode != "set" {
            if !text.is_empty() {
                // Typed in small chunks with a human cadence (variable gaps, faster for long text, preset-paced).
                // insertText keeps Unicode/IME/contenteditable behaviour; passwords never reach here (blocked
                // above), and "set" fields (date/colour/range) stay instant.
                let chars: Vec<char> = text.chars().collect();
                let delays = motion::typing_delays(chars.len(), pointer::speed(), chars.len() as u64);
                let chunk = match pointer::speed() {
                    Speed::Deliberate => 2,
                    Speed::Balanced => 4,
                    Speed::Fast => 16,
                };
                let mut at = 0;
                while at < chars.len() {
                    let end = (at + chunk).min(chars.len());
                    if at > 0 {
                        tokio::time::sleep(delays[at..end].iter().sum()).await;
                    }
                    let piece: String = chars[at..end].iter().collect();
                    self.b.send("Input.insertText", json!({ "text": piece })).await?;
                    at = end;
                }
            } else if clear {
                self.press_key("Backspace").await?;
            }
        }
        let mut note = format!("Typed into {r}.");
        let multiline = enter && self.eval(MULTILINE_FOCUSED).await.ok().and_then(|v| v.as_bool()) == Some(true);
        if multiline {
            note += " Did not press Enter: in a multi-line box Enter only adds a line (or, in chat apps, sends). To send, click the Send button; if this app sends on Enter, use press_keys Enter.";
        } else if enter && let Some(missing) = self.incomplete_form().await {
            note += &format!(" Did not press Enter: the form cannot submit yet (still empty or invalid: {missing}). Fill those, then submit once.");
        } else if enter {
            let action = self.risky_enter().await?;
            if let Some(declined) = self.gate(gate, if action.is_empty() { "Press Enter" } else { &action }, !action.is_empty(), frame).await {
                return Ok(format!("{note} {declined}"));
            }
            self.press_key("Enter").await?;
            note += " Pressed Enter.";
        }
        self.after(note, None).await
    }

    pub async fn select(&mut self, r: usize, values: &[String]) -> Result<String, String> {
        let picked = self.call(r, SELECT, vec![json!(values)]).await?;
        if let Some(e) = picked.as_str() {
            return Err(e.into());
        }
        let names: Vec<&str> = picked.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        self.after(format!("Selected {}.", names.join(", ")), None).await
    }

    pub async fn press(&mut self, gate: &Gate, key: &str, frame: Option<&[u8]>) -> Result<String, String> {
        if key.eq_ignore_ascii_case("enter") {
            if let Some(missing) = self.incomplete_form().await {
                return Ok(format!("Did not press Enter: the form cannot submit yet (still empty or invalid: {missing}). Fill those, then submit once."));
            }
            let action = self.risky_enter().await?;
            if let Some(declined) = self.gate(gate, if action.is_empty() { "Press Enter" } else { &action }, !action.is_empty(), frame).await {
                return Ok(declined);
            }
        }
        // Ctrl+Enter sends in Gmail and chat apps: it always asks, except in a canvas editor (Excalidraw), where it
        // only finishes editing text.
        if crate::input::modified_enter(key)
            && !(self.canvas_editor && !self.sensitive)
            && let Some(declined) = self.gate(gate, &format!("Press {key} (sends in mail and chat apps)"), true, frame).await
        {
            return Ok(declined);
        }
        let before = self.signature().await;
        self.press_key(key).await?;
        let out = self.after(format!("Pressed {key}."), None).await?;
        // A sent key is not proof it did anything (Alt+Space+n claimed minimize eight times).
        // Only an observed page change verifies it; otherwise say so plainly.
        if before.is_some() && self.signature().await == before {
            Ok(format!("{out} (Sent, not verified: the page did not visibly change. Observe before telling the user it worked.)"))
        } else {
            Ok(out)
        }
    }

    pub async fn scroll(&mut self, r: Option<usize>, point: Option<(f64, f64)>, up: Option<bool>) -> Result<String, String> {
        let sign = if up == Some(true) { -1.0 } else { 1.0 };
        match (r, up) {
            (Some(r), None) => {
                self.scroll_into_view(r).await?;
                return self.after("Scrolled it into view.".into(), None).await;
            }
            (Some(r), Some(_)) => {
                // Turn the wheel over that element, so its own scroll area (a feed, chat or side panel) moves.
                let height = self
                    .call(
                        r,
                        "function () { ELEMENT
                          el.scrollIntoView({ block: 'nearest', behavior: 'instant' });
                          for (let n = el; n && n.nodeType === 1; n = n.parentElement) {
                            const o = getComputedStyle(n).overflowY;
                            if ((o === 'auto' || o === 'scroll') && n.scrollHeight > n.clientHeight) return n.clientHeight;
                          }
                          return innerHeight;
                        }",
                        vec![],
                    )
                    .await?
                    .as_f64()
                    .unwrap_or(600.0);
                let b = self.rect(r).await?;
                self.wheel(b.x + b.w / 2.0, b.y + (b.h / 2.0).min(200.0), sign * 0.8 * height).await?;
            }
            (None, _) => {
                let m = self.b.send("Page.getLayoutMetrics", json!({})).await?;
                let (w, h) =
                    (m["cssLayoutViewport"]["clientWidth"].as_f64().unwrap_or(800.0), m["cssLayoutViewport"]["clientHeight"].as_f64().unwrap_or(600.0));
                let (x, y) = match point {
                    Some((x, y)) => self.grid_point(x, y).await?,
                    None => (w / 2.0, h / 2.0),
                };
                self.wheel(x, y, sign * 0.8 * h).await?;
            }
        }
        tokio::time::sleep(pointer::speed().pacing() + Duration::from_millis(160)).await; // infinite-scroll pages start loading more after a scroll
        self.after("Scrolled.".into(), None).await
    }

    pub async fn wait_text(&mut self, text: &str, secs: u64) -> Result<String, String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs.min(30));
        let expr = format!("document.body.innerText.includes({})", json!(text));
        while tokio::time::Instant::now() < deadline {
            if self.eval(&expr).await? == json!(true) {
                return Ok(format!("\"{text}\" appeared."));
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        Ok(format!("\"{text}\" did not appear."))
    }

    pub async fn read(&self) -> Result<String, String> {
        let t = self.eval(READ_PAGE).await?;
        let text = t.as_str().unwrap_or("").to_string();
        Ok(if text.chars().count() > 20000 { text.chars().take(20000).collect::<String>() + "\n… (truncated)" } else { text })
    }

    /// Saves a screenshot for the user: page (visible), full_page, or one element.
    pub async fn save_shot(&mut self, kind: &str, r: Option<usize>, name: Option<&str>, copy: bool) -> Result<Outcome, String> {
        let mut params = json!({ "format": "png" });
        if kind == "full_page" {
            let m = self.b.send("Page.getLayoutMetrics", json!({})).await?;
            let c = &m["cssContentSize"];
            params["captureBeyondViewport"] = json!(true);
            params["clip"] = json!({ "x": 0, "y": 0, "width": c["width"], "height": c["height"], "scale": 1 });
        } else if kind == "element" {
            let r = r.ok_or("element screenshot needs a ref.")?;
            self.scroll_into_view(r).await?;
            let backend = self.refs.get(&r).copied().ok_or_else(|| format!("Unknown ref {r}."))?;
            let model = self.b.send("DOM.getBoxModel", json!({ "backendNodeId": backend })).await?;
            let bd: Vec<f64> = model["model"]["border"].as_array().into_iter().flatten().filter_map(Value::as_f64).collect();
            let m = self.b.send("Page.getLayoutMetrics", json!({})).await?;
            let v = &m["cssVisualViewport"];
            let (px, py) = (v["pageX"].as_f64().unwrap_or(0.0), v["pageY"].as_f64().unwrap_or(0.0));
            if bd.len() < 8 {
                return Err(format!("Element {r} has no box."));
            }
            // Box model is relative to the viewport; the clip is in page coordinates.
            params["clip"] = json!({ "x": bd[0] + px, "y": bd[1] + py, "width": bd[4] - bd[0], "height": bd[5] - bd[1], "scale": 1 });
        }
        let data = self.hidden(|b| async move { b.send_t("Page.captureScreenshot", params, Duration::from_secs(60)).await }).await?;
        let png = base64::engine::general_purpose::STANDARD.decode(data["data"].as_str().unwrap_or("")).map_err(|e| e.to_string())?;
        let saved = files::save_png(&png, name, copy)?;
        let jpeg = files::squared_jpeg(&image::load_from_memory(&png).map_err(|e| e.to_string())?)?;
        let text =
            format!("Saved {} screenshot as {} ({}){}.", kind.replace('_', " "), saved.file, saved.path, if copy { ", copied to clipboard" } else { "" });
        Ok(Outcome::Image { text, jpeg })
    }

    pub async fn upload(&mut self, r: usize, file: &str) -> Result<String, String> {
        let path = files::resolve(file)?.display().to_string();
        let is_input = self.call(r, "function () { ELEMENT return el.tagName === 'INPUT' && el.type === 'file'; }", vec![]).await? == json!(true);
        let backend = self.refs.get(&r).copied().ok_or_else(|| format!("Unknown ref {r}."))?;
        if is_input {
            self.b.send("DOM.setFileInputFiles", json!({ "files": [path], "backendNodeId": backend })).await?;
            return self.after(format!("Attached {file}."), None).await;
        }
        // An "Attach" button usually opens a hidden file input; catch its chooser instead of showing a dialog.
        self.b.send("Page.setInterceptFileChooserDialog", json!({ "enabled": true })).await?;
        let mut rx = self.b.cdp.subscribe();
        let session = self.b.session();
        let result: Result<(), String> = async {
            let (x, y) = self.center(r).await?;
            self.mouse_click(x, y, false, 1, None).await?;
            let ev =
                crate::cdp::wait_event(&mut rx, Duration::from_secs(5), |e| e.method == "Page.fileChooserOpened" && e.session.as_deref() == Some(&session))
                    .await
                    .ok_or(format!("Clicking {r} did not open a file chooser. Use the ref of the attach button or file input."))?;
            self.b.send("DOM.setFileInputFiles", json!({ "files": [path], "backendNodeId": ev.params["backendNodeId"] })).await?;
            Ok(())
        }
        .await;
        let _ = self.b.send("Page.setInterceptFileChooserDialog", json!({ "enabled": false })).await;
        result?;
        self.after(format!("Attached {file}."), None).await
    }

    async fn dispatch_paste(&self) -> Result<(), String> {
        let key = json!({ "key": "v", "code": "KeyV", "windowsVirtualKeyCode": 86, "modifiers": 2, "commands": ["paste"] });
        let mut down = key.clone();
        down["type"] = json!("rawKeyDown");
        let mut up = key;
        up["type"] = json!("keyUp");
        self.b.send("Input.dispatchKeyEvent", down).await?;
        self.b.send("Input.dispatchKeyEvent", up).await.map(|_| ())
    }

    /// Pastes the clipboard text into `r` without replacing the clipboard (e.g. text copied from another page).
    pub async fn paste_text(&mut self, r: usize) -> Result<String, String> {
        let text = files::clipboard_text().ok_or("The clipboard has no text to paste. Click Copy on the text first, or type it with type.")?;
        let mode = self
            .call(
                r,
                "function () { ELEMENT let i = el; while (i && i.tagName !== 'INPUT') i = i.parentNode || i.host; return i && i.type === 'password' ? 'password' : 'ok'; }",
                vec![],
            )
            .await?;
        if mode.as_str() == Some("password") {
            return Err("That is a password field. Ottoman never types or pastes into passwords; ask the user to type it themselves in the browser.".into());
        }
        let chars = text.chars().count();
        self.call(r, "function () { ELEMENT el.scrollIntoView({ block: 'center', behavior: 'instant' }); el.focus(); }", vec![]).await?;
        let (x, y) = self.center(r).await?;
        self.mouse_click(x, y, false, 1, None).await?;
        self.dispatch_paste().await?;
        self.after(format!("Pasted copied text ({chars} characters)."), None).await
    }

    /// Attaches a saved image from the Ottoman folder to `r`.
    pub async fn paste_image(&mut self, r: usize, file: &str) -> Result<String, String> {
        files::copy_file(file).map_err(|e| {
            if e.contains("No file named") {
                format!("{e} paste #N \"file\" attaches a saved image only; to paste copied text, use paste #{r} without a file.")
            } else {
                e
            }
        })?;
        self.call(r, "function () { ELEMENT el.scrollIntoView({ block: 'center', behavior: 'instant' }); el.focus(); }", vec![]).await?;
        let (x, y) = self.center(r).await?;
        self.mouse_click(x, y, false, 1, None).await?;
        self.dispatch_paste().await?;
        self.after(format!("Pasted image {file}."), None).await
    }

    pub async fn tabs(&self) -> Result<String, String> {
        let active = self.b.target();
        let lines: Vec<String> = self
            .b
            .all_tabs()
            .await?
            .iter()
            .enumerate()
            .map(|(i, t)| {
                format!(
                    "{i}: {} {}  ({}){}",
                    if t.title.is_empty() { "(untitled)" } else { &t.title },
                    t.url,
                    if t.own { "Ottoman" } else { "user" },
                    if t.target_id == active { " (active)" } else { "" }
                )
            })
            .collect();
        Ok(format!("{}\nUse tab N to work in any of these, including the user's own tabs.", lines.join("\n")))
    }

    pub async fn switch_tab(&mut self, index: usize) -> Result<String, String> {
        let tabs = self.b.all_tabs().await?;
        let tab = tabs.get(index).cloned().ok_or_else(|| no_tab(index, &tabs))?;
        self.work_in(&tab).await?;
        Ok(format!("Now working in tab {index}: {}.", tab.title))
    }

    /// Works in `tab` without taking it over: the user's own tab stays theirs, so closing it still asks. An empty
    /// agent tab left behind is closed (only Ottoman opened it; nothing is lost).
    async fn work_in(&mut self, tab: &crate::cdp::Tab) -> Result<(), String> {
        let before = self.b.target();
        let empty = self.b.all_tabs().await?.into_iter().find(|t| t.target_id == before && t.own && crate::cdp::is_blank_agent_tab(&t.url));
        if tab.own {
            self.b.adopt(&tab.target_id).await?
        } else {
            self.b.use_target(&tab.target_id).await?
        }
        self.pos = None;
        if let Some(e) = empty
            && e.target_id != tab.target_id
        {
            let _ = self.b.cdp.send("Target.closeTarget", json!({ "targetId": e.target_id }), None, crate::cdp::TIMEOUT).await;
        }
        Ok(())
    }

    pub async fn open_url(&mut self, url: &str) -> Result<String, String> {
        let url = normalize_url(url);
        if let Some(reused) = self.reuse_tab(&url).await? {
            return Ok(reused);
        }
        self.navigate(&url).await
    }

    /// The site is already open (the user's own Gmail tab, say): work there instead of opening it again. With
    /// several such tabs (several accounts), list them for the model to choose, rather than guess.
    async fn reuse_tab(&mut self, url: &str) -> Result<Option<String>, String> {
        let tabs = self.b.all_tabs().await?;
        let hits: Vec<(usize, &crate::cdp::Tab)> = tabs.iter().enumerate().filter(|(_, t)| same_site(url, &t.url)).collect();
        match hits.as_slice() {
            [] => Ok(None),
            [(i, tab)] => {
                let (i, tab) = (*i, (*tab).clone());
                self.work_in(&tab).await?;
                Ok(Some(format!("{url} was already open: now working in tab {i}: {}.", tab.title)))
            }
            many => {
                let list: Vec<String> = many.iter().map(|(i, t)| format!("{i}: {} {}", t.title, t.url)).collect();
                Ok(Some(format!(
                    "{url} is already open in several tabs (check the account in each title):\n{}\nUse tab N for the one the task needs; nothing was opened.",
                    list.join("\n")
                )))
            }
        }
    }

    pub async fn new_tab(&mut self, url: &str) -> Result<String, String> {
        let url = normalize_url(url);
        if let Some(reused) = self.reuse_tab(&url).await? {
            return Ok(reused);
        }
        self.b.new_tab(&url).await?;
        self.pos = None;
        Ok(format!("Opened a new tab with {url}."))
    }

    pub async fn close_tab(&mut self, gate: &Gate, index: usize) -> Result<String, String> {
        let tabs = self.b.all_tabs().await?;
        let tab = tabs.get(index).ok_or_else(|| no_tab(index, &tabs))?.clone();
        // Closing a tab the user opened can lose their work.
        if !tab.own
            && let Some(declined) =
                gate.gate(&format!("Close your tab \"{}\"", if tab.title.is_empty() { &tab.url } else { &tab.title }), &self.scope().await, "in Chrome").await
        {
            return Ok(declined);
        }
        self.b.cdp.send("Target.closeTarget", json!({ "targetId": tab.target_id }), None, crate::cdp::TIMEOUT).await?;
        if tab.target_id == self.b.target() {
            match tabs.iter().find(|t| t.own && t.target_id != tab.target_id) {
                Some(next) => self.b.use_target(&next.target_id).await?,
                // Back to the tab the user is looking at; no blank tab in its place.
                None => self.b.ensure_window().await?,
            }
        }
        self.tabs().await
    }

    pub async fn dialog(&mut self, gate: &Gate, accept: bool, text: Option<&str>) -> Result<String, String> {
        let Some(d) = self.b.dialog() else { return Ok("No dialog is open.".into()) };
        if accept
            && d.kind == "confirm"
            && let Some(declined) =
                gate.check(&format!("Accept dialog \"{}\"", d.message), &self.scope().await, "in Chrome", safety::is_risky(&d.message), None).await
        {
            return Ok(declined);
        }
        let mut p = json!({ "accept": accept });
        if let Some(t) = text {
            p["promptText"] = json!(t);
        }
        self.b.send("Page.handleJavaScriptDialog", p).await?;
        self.b.clear_dialog();
        self.after(format!("Dialog {}.", if accept { "accepted" } else { "dismissed" }), None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_open_tab_on_the_same_site_is_reused() {
        assert!(same_site("https://mail.google.com/mail", "https://mail.google.com/mail/u/0/#inbox"));
        assert!(same_site("https://mail.google.com", "https://mail.google.com/mail/u/2/"));
        assert!(same_site("https://excalidraw.com/", "https://excalidraw.com/#room=1"));
        assert!(same_site("https://google.com", "https://www.google.com/search?q=x"));
        assert!(!same_site("https://www.google.com/maps", "https://www.google.com/search?q=x"), "another part of the site");
        assert!(!same_site("https://mail.google.com/mail", "https://mail.google.com/mailbox"));
        assert!(!same_site("https://excalidraw.com", "about:blank#ottoman-1"));
        assert!(!same_site("about:blank", "about:blank"));
    }

    #[test]
    fn key_names_never_send_multi_char_text() {
        for (combo, key, vk) in [("escape", "Escape", 27), ("Esc", "Escape", 27), ("F2", "F2", 113), ("arrowleft", "ArrowLeft", 37)] {
            let (down, up) = key_events(combo);
            assert_eq!((down["key"].as_str(), down["windowsVirtualKeyCode"].as_u64()), (Some(key), Some(vk)), "{combo}");
            assert!(down.get("text").is_none() && up["type"] == "keyUp", "{combo}");
        }
        assert_eq!(key_events("a").0["text"], "a");
        assert_eq!(key_events("Enter").0["text"], "\r");
        // An unknown word (the model meant to type it) is a key name, never typed text CDP would reject.
        assert!(key_events("HOMEPAGE").0.get("text").is_none());
        assert!(key_events("Control+v").0["commands"].is_array());
    }

    #[test]
    fn normalizes_urls() {
        assert_eq!(normalize_url("localhost:5555/shop.html"), "http://localhost:5555/shop.html");
        assert_eq!(normalize_url("127.0.0.1:8080"), "http://127.0.0.1:8080");
        assert_eq!(normalize_url("example.com"), "https://example.com");
        assert_eq!(normalize_url("https://x.dev/a"), "https://x.dev/a");
    }

    #[test]
    fn share_dialog_and_no_tab_messages() {
        assert!(opens_share_dialog("Share"));
        assert!(opens_share_dialog(" share… "));
        assert!(!opens_share_dialog("Share now"));
        assert!(!opens_share_dialog("Share post"));
        assert!(!is_external("Click \"Share\""));
        assert!(is_external("Click \"Send\""));
        let tabs = vec![crate::cdp::Tab { own: true, target_id: "1".into(), title: "YouTube".into(), url: "https://youtube.com".into() }];
        let e = no_tab(17, &tabs);
        assert!(e.contains("1 tab(s)") && e.contains("0: YouTube"), "{e}");
    }

    #[test]
    fn eased_path_ends_on_target() {
        let p = eased_path((0.0, 0.0), (400.0, 0.0), false);
        assert_eq!(*p.last().unwrap(), (400.0, 0.0));
        assert!(p.iter().any(|q| q.1.abs() > 2.0), "curved, not straight: {p:?}");
        assert!(eased_path((0.0, 0.0), (1.0, 0.0), false).len() >= 4);
    }

    #[tokio::test]
    async fn new_tab_reuses_a_tab_already_on_that_url() {
        let (url, _push) = crate::cdp::mock::serve(crate::cdp::mock::one_tab(|_, _| None)).await;
        std::mem::forget(_push);
        let b = Browser::connect(&url, crate::cdp::Opener::Cdp, Some("x".into())).await.unwrap();
        let mut w = Web::new(b, false);
        let msg = w.new_tab("http://localhost/#ottoman-x").await.unwrap();
        assert!(msg.contains("already open"), "{msg}");
    }
}
