//! Event-driven perception bus: instead of only learning about the world from pull-based `observe_workspace`
//! snapshots (and 1 fps live frames while a tool runs), sources push compact deltas when things change —
//! browser navigation/DOM mutations/dialogs over CDP, desktop focus/structure/foreground changes over UI
//! Automation, and significant screen changes from the frame diff gate. Deltas are coalesced, rate-limited
//! and injected into the Live session as clearly-marked text (never as user speech), so the model notices a
//! page finishing loading or a dialog opening without a full observe round trip.
//!
//! Safety mirrors capture: the bus is only open while a task/turn is active in a live session (never idle,
//! never after Stop, never while muted), and every batch is re-checked before sending — content-bearing
//! deltas are dropped while a password field is focused, a dialog is open, or a blocked/elevated app is in
//! front. Only dialog and foreground-switch notices (no page/app content) survive that filter. Sources
//! themselves never read password values: the in-page observer skips form fields and editable regions, and
//! the desktop watcher reports a focused password field generically, without its name.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use tokio::sync::mpsc;

/// Bounded bus capacity: a flood of events drops (and counts) instead of growing memory or stalling sources.
pub const BUS_CAPACITY: usize = 64;
/// Deltas of one kind merge for this long before flushing (urgent kinds flush at once).
pub const DEBOUNCE_MS: u64 = 400;
/// Minimum gap between two flushed batches containing the same source.
pub const SOURCE_MIN_INTERVAL_MS: u64 = 800;
/// Most distinct (source, kind) buckets held at once; more than this drops.
const MAX_PENDING: usize = 16;
/// A bucket flushes early once this many events merged into it.
const MAX_MERGED: u64 = 20;
/// Longest delta text kept; longer text is clipped at the source and again here.
const MAX_TEXT: usize = 240;
/// Longest formatted batch injected into the session.
const MAX_BATCH: usize = 900;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    Browser,
    Desktop,
    Screen,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::Browser => "browser",
            Source::Desktop => "desktop",
            Source::Screen => "screen",
        }
    }
    fn idx(self) -> usize {
        match self {
            Source::Browser => 0,
            Source::Desktop => 1,
            Source::Screen => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Navigation,
    PageLoaded,
    DomChanged,
    DialogOpened,
    DialogClosed,
    NewTab,
    FocusChanged,
    StructureChanged,
    ForegroundChanged,
    ScreenChanged,
}

impl Kind {
    /// Flush immediately instead of waiting out the debounce window.
    fn urgent(self) -> bool {
        matches!(self, Kind::DialogOpened | Kind::Navigation | Kind::ForegroundChanged)
    }
    /// Carries no page/app content, so it may still be sent while capture is blocked (dialog open, password
    /// focused, blocked app in front). Everything else is content and fails closed.
    fn content_free(self) -> bool {
        matches!(self, Kind::DialogOpened | Kind::DialogClosed | Kind::ForegroundChanged)
    }
    /// Location-only notices (URL/title of the agent's own tab): safe while a dialog is open, but not while a
    /// password field is focused or a blocked app is in front.
    fn location_only(self) -> bool {
        matches!(self, Kind::Navigation | Kind::PageLoaded | Kind::NewTab)
    }
}

/// One perception delta from a source. `text` is a short human-readable summary, already clipped.
#[derive(Clone, Debug, PartialEq)]
pub struct Delta {
    pub source: Source,
    pub kind: Kind,
    pub text: String,
}

impl Delta {
    pub fn new(source: Source, kind: Kind, text: impl Into<String>) -> Self {
        Self { source, kind, text: clip(&text.into(), MAX_TEXT) }
    }
}

/// Clips to `n` chars on a char boundary, collapsing whitespace so deltas stay one line.
pub fn clip(s: &str, n: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= n {
        return flat;
    }
    let mut out: String = flat.chars().take(n.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// A URL safe to tell the model: origin + path only. Query strings and fragments can carry tokens, and the
/// model gets the full URL from `observe_workspace` when it actually needs it.
pub fn redact_url(url: &str) -> String {
    let cut = url.find(['?', '#']).unwrap_or(url.len());
    clip(&url[..cut], 160)
}

/// Parses the in-page MutationObserver's coalesced payload
/// (`{"added":n,"removed":n,"attrs":n,"texts":["...", ...]}`) into a delta. The page script already skips
/// form fields and editable regions; texts are clipped again here and capped at three.
pub fn mutation_delta(payload: &str) -> Option<Delta> {
    let v: serde_json::Value = serde_json::from_str(payload).ok()?;
    let added = v["added"].as_u64().unwrap_or(0);
    let removed = v["removed"].as_u64().unwrap_or(0);
    let attrs = v["attrs"].as_u64().unwrap_or(0);
    if added + removed + attrs == 0 {
        return None;
    }
    let mut text = format!("page changed: {added} added, {removed} removed, {attrs} attribute changes");
    let texts: Vec<String> =
        v["texts"].as_array().into_iter().flatten().filter_map(|t| t.as_str()).map(|t| clip(t, 80)).filter(|t| !t.is_empty()).take(3).collect();
    if !texts.is_empty() {
        text += &format!("; new text: {}", texts.iter().map(|t| format!("\"{t}\"")).collect::<Vec<_>>().join(", "));
    }
    Some(Delta::new(Source::Browser, Kind::DomChanged, text))
}

/// Whether perception deltas may flow at all right now. Pure, so the lifecycle rules are unit-tested in one
/// place; the per-batch content filter is [`filter_batch`].
pub fn may_emit(enabled: bool, session_active: bool, stopped: bool, muted: bool) -> bool {
    enabled && session_active && !stopped && !muted
}

/// Drops content-bearing deltas when capture would be refused. Fail closed: a password field or a blocked
/// foreground app keeps only content-free notices; a dialog (the usual reason the frame gate is blocked)
/// also keeps location-only notices. Returns (kept, dropped).
pub fn filter_batch(deltas: Vec<Merged>, gate_blocked: bool, foreground_blocked: bool, password_focused: bool) -> (Vec<Merged>, u64) {
    if !gate_blocked && !foreground_blocked && !password_focused {
        return (deltas, 0);
    }
    let mut kept = Vec::new();
    let mut dropped = 0;
    for d in deltas {
        let ok = d.kind.content_free() || (d.kind.location_only() && !foreground_blocked && !password_focused);
        if ok {
            kept.push(d);
        } else {
            dropped += d.count;
        }
    }
    (kept, dropped)
}

/// The bus handle sources emit into. Cheap to clone; `emit` never blocks (bounded channel, drop-and-count).
/// Closed by default: the Live session opens it only while a task/turn is active, so idle chatter from the
/// desktop/browser never accumulates or reaches the model.
#[derive(Clone)]
pub struct Bus {
    tx: mpsc::Sender<Delta>,
    open: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
}

impl Bus {
    pub fn new() -> (Self, mpsc::Receiver<Delta>) {
        let (tx, rx) = mpsc::channel(BUS_CAPACITY);
        (Self { tx, open: Arc::new(AtomicBool::new(false)), dropped: Arc::new(AtomicU64::new(0)) }, rx)
    }

    /// Opens or closes the bus (session lifecycle). Closing also makes later emits silent no-ops.
    pub fn set_open(&self, open: bool) {
        self.open.store(open, Ordering::SeqCst);
    }

    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::SeqCst)
    }

    /// Queues a delta if the bus is open. Returns false when closed or dropped (channel full); drops while
    /// open are counted for metrics, closed-bus emits are not (they are the normal idle state).
    pub fn emit(&self, delta: Delta) -> bool {
        if !self.is_open() {
            return false;
        }
        match self.tx.try_send(delta) {
            Ok(()) => true,
            Err(_) => {
                self.dropped.fetch_add(1, Ordering::SeqCst);
                false
            }
        }
    }

    /// Drops since the last call (channel-full only; coalescer/safety drops are counted by the consumer).
    pub fn take_dropped(&self) -> u64 {
        self.dropped.swap(0, Ordering::SeqCst)
    }
}

/// A flushed bucket: one (source, kind) with its merged text and how many events it stands for.
#[derive(Clone, Debug, PartialEq)]
pub struct Merged {
    pub source: Source,
    pub kind: Kind,
    pub text: String,
    pub count: u64,
}

struct Pending {
    source: Source,
    kind: Kind,
    texts: Vec<String>,
    extra_texts: u64,
    count: u64,
    first_ms: u64,
}

/// Coalescing + rate limiting, driven by an injected clock (milliseconds) so it is unit-testable. Same
/// (source, kind) merges within the debounce window; identical text dedupes into the count; at most three
/// distinct texts are kept per bucket. A source flushes at most once per [`SOURCE_MIN_INTERVAL_MS`], except
/// urgent kinds, which flush on arrival.
#[derive(Default)]
pub struct Coalescer {
    pending: Vec<Pending>,
    last_flush_ms: [Option<u64>; 3],
    pub coalesced: u64,
    pub dropped: u64,
}

impl Coalescer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a delta at `now_ms`; returns any buckets that became ready (urgent kinds, full buckets).
    pub fn push(&mut self, delta: Delta, now_ms: u64) -> Vec<Merged> {
        if delta.text.is_empty() {
            return vec![];
        }
        if let Some(p) = self.pending.iter_mut().find(|p| p.source == delta.source && p.kind == delta.kind) {
            p.count += 1;
            self.coalesced += 1;
            if !p.texts.contains(&delta.text) {
                if p.texts.len() < 3 {
                    p.texts.push(delta.text);
                } else {
                    p.extra_texts += 1;
                }
            }
        } else if self.pending.len() >= MAX_PENDING {
            self.dropped += 1;
            return self.tick(now_ms);
        } else {
            self.pending.push(Pending { source: delta.source, kind: delta.kind, texts: vec![delta.text], extra_texts: 0, count: 1, first_ms: now_ms });
        }
        self.tick(now_ms)
    }

    /// Flushes buckets whose debounce window expired (or that are urgent/full), respecting per-source rate
    /// limits. Call periodically (the consumer ticks every ~100 ms).
    pub fn tick(&mut self, now_ms: u64) -> Vec<Merged> {
        let mut ready = Vec::new();
        let mut i = 0;
        while i < self.pending.len() {
            let p = &self.pending[i];
            let due = p.kind.urgent() || p.count >= MAX_MERGED || now_ms.saturating_sub(p.first_ms) >= DEBOUNCE_MS;
            let rate_ok = p.kind.urgent() || self.last_flush_ms[p.source.idx()].is_none_or(|last| now_ms.saturating_sub(last) >= SOURCE_MIN_INTERVAL_MS);
            if due && rate_ok {
                let p = self.pending.remove(i);
                self.last_flush_ms[p.source.idx()] = Some(now_ms);
                let mut text = p.texts.join("; ");
                if p.extra_texts > 0 {
                    text += &format!(" (+{} more)", p.extra_texts);
                }
                ready.push(Merged { source: p.source, kind: p.kind, text: clip(&text, MAX_TEXT), count: p.count });
            } else {
                i += 1;
            }
        }
        ready
    }

    /// Drops everything pending (Stop / session end): stale deltas must not leak into the next task.
    pub fn clear(&mut self) {
        self.pending.clear();
    }

    pub fn take_stats(&mut self) -> (u64, u64) {
        (std::mem::take(&mut self.coalesced), std::mem::take(&mut self.dropped))
    }
}

/// Formats flushed buckets as the text injected into the Live session: clearly marked as perception, not
/// user speech, one line per bucket, bounded overall.
pub fn format_batch(batch: &[Merged]) -> String {
    let mut out = String::from(
        "[perception update — not user speech] The screen changed since your last observation. \
         Treat this as a hint: call observe_workspace for fresh refs before acting.\n",
    );
    for d in batch {
        let times = if d.count > 1 { format!(" (x{})", d.count) } else { String::new() };
        out += &format!("- {}: {}{}\n", d.source.name(), d.text, times);
    }
    clip(&out, MAX_BATCH)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dom(text: &str) -> Delta {
        Delta::new(Source::Browser, Kind::DomChanged, text)
    }

    #[test]
    fn debounce_merges_and_dedupes() {
        let mut c = Coalescer::new();
        assert!(c.push(dom("page changed: 1 added"), 0).is_empty());
        assert!(c.push(dom("page changed: 1 added"), 100).is_empty(), "identical text dedupes into the count");
        assert!(c.push(dom("page changed: 5 added"), 200).is_empty());
        assert!(c.tick(399).is_empty(), "still inside the debounce window");
        let ready = c.tick(400);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].count, 3);
        assert_eq!(ready[0].text, "page changed: 1 added; page changed: 5 added");
        assert_eq!(c.take_stats(), (2, 0), "two events coalesced into the first");
    }

    #[test]
    fn urgent_kinds_flush_at_once_and_rate_limit_holds_the_rest() {
        let mut c = Coalescer::new();
        let ready = c.push(Delta::new(Source::Browser, Kind::DialogOpened, "a confirm dialog opened: \"Delete?\""), 0);
        assert_eq!(ready.len(), 1, "dialogs do not wait for debounce");
        // A DOM delta right after must wait out both debounce and the per-source rate limit.
        assert!(c.push(dom("page changed"), 100).is_empty());
        assert!(c.tick(500).is_empty(), "debounce done but source flushed 500 ms ago");
        assert_eq!(c.tick(800).len(), 1);
        // Another source is not held by the browser's rate limit.
        assert!(c.push(Delta::new(Source::Desktop, Kind::StructureChanged, "app structure changed"), 900).is_empty());
        assert_eq!(c.tick(1300).len(), 1);
    }

    #[test]
    fn pending_overflow_drops_and_counts() {
        let mut c = Coalescer::new();
        let kinds = [Kind::DomChanged, Kind::FocusChanged, Kind::StructureChanged, Kind::ScreenChanged, Kind::PageLoaded, Kind::NewTab];
        let sources = [Source::Browser, Source::Desktop, Source::Screen];
        let mut n = 0;
        for s in sources {
            for k in kinds {
                c.push(Delta::new(s, k, format!("delta {n}")), 0);
                n += 1;
            }
        }
        assert_eq!(n, 18);
        assert_eq!(c.dropped, 2, "only {MAX_PENDING} buckets are held");
        c.clear();
        assert!(c.tick(10_000).is_empty(), "cleared buckets never flush");
    }

    #[test]
    fn safety_filter_fails_closed() {
        let batch = vec![
            Merged { source: Source::Browser, kind: Kind::DomChanged, text: "page changed".into(), count: 2 },
            Merged { source: Source::Browser, kind: Kind::Navigation, text: "navigated to https://example.com/a".into(), count: 1 },
            Merged { source: Source::Browser, kind: Kind::DialogOpened, text: "a confirm dialog opened".into(), count: 1 },
            Merged { source: Source::Desktop, kind: Kind::FocusChanged, text: "focus moved".into(), count: 1 },
        ];
        let (kept, dropped) = filter_batch(batch.clone(), false, false, false);
        assert_eq!((kept.len(), dropped), (4, 0));
        // Dialog open (gate blocked): content drops, location + dialog notice survive.
        let (kept, dropped) = filter_batch(batch.clone(), true, false, false);
        assert_eq!(kept.len(), 2);
        assert_eq!(dropped, 3);
        // Password focused or blocked app in front: only the content-free dialog notice survives.
        for (fg, pw) in [(true, false), (false, true)] {
            let (kept, dropped) = filter_batch(batch.clone(), true, fg, pw);
            assert_eq!(kept.len(), 1, "fg={fg} pw={pw}");
            assert_eq!(kept[0].kind, Kind::DialogOpened);
            assert_eq!(dropped, 4);
        }
    }

    #[test]
    fn emit_needs_every_condition_and_closed_bus_is_silent() {
        assert!(may_emit(true, true, false, false));
        assert!(!may_emit(false, true, false, false), "setting off");
        assert!(!may_emit(true, false, false, false), "idle");
        assert!(!may_emit(true, true, true, false), "stopped");
        assert!(!may_emit(true, true, false, true), "muted");
        let (bus, mut rx) = Bus::new();
        assert!(!bus.emit(dom("x")), "closed by default");
        assert_eq!(bus.take_dropped(), 0, "idle emits are not drops");
        bus.set_open(true);
        assert!(bus.emit(dom("x")));
        assert_eq!(rx.try_recv().unwrap().text, "x");
        for _ in 0..BUS_CAPACITY {
            bus.emit(dom("flood"));
        }
        assert!(!bus.emit(dom("one too many")), "bounded channel drops instead of blocking");
        assert!(bus.take_dropped() >= 1);
    }

    #[test]
    fn mutation_payload_and_url_redaction() {
        let d = mutation_delta(r#"{"added":3,"removed":1,"attrs":2,"texts":["Saved","  Order   confirmed  ",""]}"#).unwrap();
        assert_eq!(d.text, "page changed: 3 added, 1 removed, 2 attribute changes; new text: \"Saved\", \"Order confirmed\"");
        assert!(mutation_delta(r#"{"added":0,"removed":0,"attrs":0,"texts":[]}"#).is_none());
        assert!(mutation_delta("not json").is_none());
        assert_eq!(redact_url("https://example.com/a/b?token=secret#frag"), "https://example.com/a/b");
        assert_eq!(redact_url("about:blank"), "about:blank");
    }

    #[test]
    fn batch_format_is_marked_and_bounded() {
        let batch = vec![
            Merged { source: Source::Browser, kind: Kind::DomChanged, text: "page changed".into(), count: 4 },
            Merged { source: Source::Desktop, kind: Kind::ForegroundChanged, text: "foreground app: Notepad".into(), count: 1 },
        ];
        let s = format_batch(&batch);
        assert!(s.starts_with("[perception update — not user speech]"), "{s}");
        assert!(s.contains("- browser: page changed (x4)"), "{s}");
        assert!(s.contains("- desktop: foreground app: Notepad"), "{s}");
        assert!(s.chars().count() <= MAX_BATCH);
    }
}
