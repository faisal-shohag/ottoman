//! Guardrails for irreversible actions: risky-label regexes, the approval prompt, `confirm_action` grants, the
//! decision-model risk check, the global abort (Stop / Esc twice) and the user-takeover pause for real input.

use std::{
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use regex::Regex;
use tokio::sync::{oneshot, watch};

use crate::{Ui, UiEvent, decider::Decider};

// Actions that are hard to undo: payments, posting, commenting, sending, deleting. Plain links are never gated.
pub static RISKY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(submit|send|post|publish|pay|payment|buy|order|checkout|check out|purchase|delete|confirm|place|transfer|sign ?up|subscribe|donate|tip|withdraw|book|reserve|comment|reply|tweet|retweet|repost|share|upload)\b").unwrap()
});
// Extra words for desktop apps, where a click can lose unsaved work or change the system.
pub static APP_RISKY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bdon[’']?t save\b|\bdiscard|\berase\b|\bformat\b|\buninstall|\boverwrite|\breplace it\b|\bempty recycle bin\b|\bsign out\b|\bshut ?down\b|\brestart\b|\bpermanently\b").unwrap()
});
// Buttons that mean Enter in a text box would send something.
pub static SENDS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(send|post|reply|comment|tweet|publish|submit)\b").unwrap());
// Spoken answers: a clear negative anywhere wins; hedges/conditions stay pending so the user is asked again.
static UNCERTAIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(maybe|unsure|not sure|uncertain|wait|hold on|hang on|but|later|hmm+|let me think|i guess)\b|\?").unwrap());
static NEGATIVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(no|nope|nah|cancel|don'?t|do not|stop|abort|decline|declined|never|reject|forget it)\b").unwrap());
static AFFIRM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(yes|yeah|yep|yup|sure|okay|ok|confirm|confirmed|approved?|go ahead|do it)\b").unwrap());
static KNOW: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:don'?t|do not) know\b").unwrap());

pub fn is_risky(label: &str) -> bool {
    // A plain "Share" button only opens a share sheet; the actual send/post step stays gated.
    // "Share now"/"Share post" can act immediately and remain risky.
    if matches!(label.trim().trim_end_matches(['.', '…']).to_lowercase().as_str(), "share" | "share...") {
        return false;
    }
    RISKY.is_match(label)
}

/// Approval summaries must never dangle ("Enter in " with an empty target in the smoke test):
/// fill the missing object so the user knows what they are approving.
pub fn clean_action(action: &str) -> String {
    let a = action.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = a.to_lowercase();
    for suffix in [" in", " on", " to", " for", " with"] {
        if lower.ends_with(suffix) {
            return format!("{a} the focused text box");
        }
    }
    if a.is_empty() { "Do this action".into() } else { a }
}

/// How an action *feels* to the user, for presentation only — tiers never change whether a gate asks.
/// Reversible work is silent with light narration (and undo where the app offers it); consequential but
/// recoverable work acts and shows a result note; irreversible work gets a brief anchored review card at
/// the target. Hard blocks (passwords, terminals, admin windows) sit outside tiers entirely.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tier {
    Reversible,
    Consequential,
    #[default]
    Irreversible,
}

impl Tier {
    pub fn of_category(c: RiskCategory) -> Tier {
        match c {
            RiskCategory::Automatic => Tier::Reversible,
            RiskCategory::ContextDependent => Tier::Consequential,
            RiskCategory::ExplicitApproval => Tier::Irreversible,
        }
    }

    /// Tier for a gated action described in words: external/permanent words are irreversible, the rest
    /// consequential. Presentation only; the ask itself already happened by gate rules.
    pub fn of_action(action: &str) -> Tier {
        let ctx = ActionContext { action: action.into(), editor: false, sensitive: false, permanent: false, external: false, target_clear: true };
        match classify(&ctx) {
            RiskCategory::ExplicitApproval => Tier::Irreversible,
            _ => Tier::Consequential,
        }
    }

    pub fn heading(self) -> &'static str {
        match self {
            Tier::Irreversible => "Needs your OK",
            Tier::Consequential => "Check before I continue",
            Tier::Reversible => "Done",
        }
    }
}

/// One approval prompt as the UI shows it: summary, tier, and where on screen the action will land
/// (the anchored card sits there; None falls back to the pointer's target).
#[derive(Clone, Debug, PartialEq)]
pub struct ApprovalPrompt {
    pub summary: String,
    pub tier: Tier,
    pub anchor: Option<(i32, i32)>,
}

pub fn is_risky_in_app(label: &str) -> bool {
    is_risky(label) || APP_RISKY.is_match(label)
}

/// A generic confirm button in an app is as risky as the question its dialog asks.
pub fn app_risky(label: &str, window_text: &str) -> bool {
    is_risky_in_app(label) || (Regex::new(r"(?i)^(yes|ok|continue)$").unwrap().is_match(label.trim()) && APP_RISKY.is_match(window_text))
}

/// Spoken answer to an approval: Some(false) on any clear "no" (it wins over "yes"), Some(true) on a clear
/// "yes", else None. Ambiguous, conditional or hedged replies ("maybe", "not sure", "yes, but wait") stay pending.
pub fn spoken(heard: &str) -> Option<bool> {
    // "I don't know" is uncertainty, not a refusal; hide the "don't" from the negative check.
    let t = KNOW.replace_all(heard, "unsure");
    if t.trim().is_empty() {
        return None;
    }
    if NEGATIVE.is_match(&t) {
        return Some(false);
    }
    if UNCERTAIN.is_match(&t) {
        return None;
    }
    AFFIRM.is_match(&t).then_some(true)
}

/// Whether `heard` is an unsure or conditional reply to an approval prompt ("maybe", "yes, but wait").
pub fn uncertain(heard: &str) -> bool {
    let t = KNOW.replace_all(heard, "unsure");
    !NEGATIVE.is_match(&t) && UNCERTAIN.is_match(&t)
}

/// Stop button, tray Stop and Esc twice. Every long await selects on `wait()`; tools refuse while stopped, until
/// the user's next request calls `reset`.
pub struct Abort {
    stopped: AtomicBool,
    tx: watch::Sender<u64>,
}

impl Default for Abort {
    fn default() -> Self {
        Self { stopped: AtomicBool::new(false), tx: watch::channel(0).0 }
    }
}

impl Abort {
    pub fn abort(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.tx.send_modify(|g| *g += 1);
        // Stop also wipes any on-screen drawings, whatever path triggered it (Esc twice, tray, voice).
        crate::overlay::clear();
    }
    pub fn reset(&self) {
        self.stopped.store(false, Ordering::SeqCst);
    }
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
    /// Resolves at the next abort.
    pub async fn wait(&self) {
        let mut rx = self.tx.subscribe();
        let _ = rx.changed().await;
    }
    /// Runs `f`, giving up as soon as the user stops.
    pub async fn guard<T>(&self, f: impl Future<Output = Result<T, String>>) -> Result<T, String> {
        if self.stopped() {
            return Err(STOPPED.into());
        }
        tokio::select! {
            r = f => r,
            _ = self.wait() => Err(STOPPED.into()),
        }
    }
}

pub const STOPPED: &str = "Stopped by the user. Do not continue this task; wait for their next request.";

/// Detects Esc pressed twice within a second.
#[derive(Default)]
pub struct EscTwice {
    last: Option<Instant>,
}

impl EscTwice {
    pub fn press(&mut self, now: Instant) -> bool {
        let hit = self.last.is_some_and(|t| now.duration_since(t) <= Duration::from_secs(1));
        self.last = if hit { None } else { Some(now) };
        hit
    }
}

/// Time of the user's own last mouse or key input (ms since start), from the low-level hooks. Drive-mode input
/// waits until the user has been hands-off for a moment, so Ottoman never fights them for the mouse.
pub struct Takeover {
    start: Instant,
    last_ms: AtomicU64,
}

impl Default for Takeover {
    fn default() -> Self {
        Self { start: Instant::now(), last_ms: AtomicU64::new(0) }
    }
}

pub const HANDS_OFF: Duration = Duration::from_secs(2);

impl Takeover {
    pub fn touched(&self) {
        self.last_ms.store(self.start.elapsed().as_millis() as u64 + 1, Ordering::SeqCst);
    }
    /// How long to wait before real input may run.
    pub fn wait_needed(&self) -> Duration {
        let last = self.last_ms.load(Ordering::SeqCst);
        if last == 0 {
            return Duration::ZERO;
        }
        let since = self.start.elapsed().saturating_sub(Duration::from_millis(last - 1));
        HANDS_OFF.saturating_sub(since)
    }
}

struct Pending {
    id: u64,
    summary: String,
    heard: String,
    fp: Option<Fingerprint>,
    tx: oneshot::Sender<bool>,
}

/// What an approval covers: the scope (page URL or `app:<hwnd>`) and the exact action/payload described.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    pub scope: String,
    pub action: String,
}

/// Canonical fingerprint for an action in a scope: whitespace collapsed, case kept (recipients, amounts and
/// message text are part of what the user approved).
pub fn fingerprint(scope: &str, action: &str) -> Fingerprint {
    Fingerprint { scope: scope.trim().to_string(), action: action.split_whitespace().collect::<Vec<_>>().join(" ") }
}

struct Grant {
    fp: Fingerprint,
    until: Instant,
}

/// The one approval prompt. Answered by the tray (Approve / Decline), by the user's own transcribed speech, or
/// declined by Stop.
pub struct Approvals {
    pending: Mutex<Option<Pending>>,
    next: AtomicU64,
    ui: Ui,
    abort: Arc<Abort>,
    /// The last yes given directly (not a reuse), with the fingerprint it covered, for recognising a repeated
    /// `confirm_action`.
    recent_yes: Mutex<Option<(Instant, Fingerprint)>>,
    /// Classifies unclear spoken replies when on; the NO regex still wins.
    pub decider: Mutex<Option<Decider>>,
}

impl Approvals {
    pub fn new(ui: Ui, abort: Arc<Abort>) -> Self {
        Self { pending: Mutex::new(None), next: AtomicU64::new(1), ui, abort, recent_yes: Mutex::new(None), decider: Mutex::new(None) }
    }

    /// Asks the user; true only on an explicit yes. A newer request declines an older one.
    pub async fn request(&self, summary: &str) -> bool {
        self.ask(summary, None, Tier::of_action(summary), None).await
    }

    /// Asks with presentation details (tier + screen anchor for the review card). Same machinery, same
    /// exact-action grants — the card is only how the question looks.
    async fn ask(&self, summary: &str, fp: Option<Fingerprint>, tier: Tier, anchor: Option<(i32, i32)>) -> bool {
        if self.abort.stopped() {
            return false;
        }
        let (tx, rx) = oneshot::channel();
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        if let Some(old) = self.pending.lock().unwrap().replace(Pending { id, summary: summary.into(), heard: String::new(), fp, tx }) {
            let _ = old.tx.send(false);
        }
        let asked_at = Instant::now();
        tracing::info!("approval asked: {summary}");
        crate::pointer::hold(true);
        self.ui.send(UiEvent::Approval(Some(ApprovalPrompt { summary: summary.into(), tier, anchor })));
        // Cleanup lives in a drop guard: a Live toolCallCancellation aborts this task mid-await, and the
        // card must still close then.
        let _close = ClosePrompt { approvals: self, id };
        let ok = tokio::select! {
            r = rx => r.unwrap_or(false),
            _ = self.abort.wait() => false,
        };
        crate::metrics::approval(asked_at.elapsed(), ok, anchor.is_some());
        tracing::info!("approval {}: {summary}", if ok { "given" } else { "declined" });
        ok
    }

    pub fn pending(&self) -> Option<String> {
        self.pending.lock().unwrap().as_ref().map(|p| p.summary.clone())
    }

    /// Was `confirm_action` for this exact action in this exact scope approved by the user less than `window`
    /// ago? A voice model re-issues its cancelled `confirm_action` right after the user says yes; the retry reuses
    /// that yes instead of prompting again, but only for the same action (never a changed recipient or amount).
    pub fn approved_within(&self, fp: &Fingerprint, window: Duration) -> bool {
        self.recent_yes.lock().unwrap().as_ref().is_some_and(|(t, f)| t.elapsed() <= window && f == fp)
    }

    pub fn resolve(&self, ok: bool) {
        if let Some(p) = self.pending.lock().unwrap().take() {
            if ok && let Some(fp) = p.fp {
                *self.recent_yes.lock().unwrap() = Some((Instant::now(), fp));
            }
            let _ = p.tx.send(ok);
        }
    }

    fn resolve_id(&self, id: u64, ok: bool) {
        let mut p = self.pending.lock().unwrap();
        if p.as_ref().is_some_and(|p| p.id == id) {
            let p = p.take().unwrap();
            if ok && let Some(fp) = p.fp.clone() {
                *self.recent_yes.lock().unwrap() = Some((Instant::now(), fp));
            }
            let _ = p.tx.send(ok);
        }
    }

    /// Feeds the user's transcribed speech (never the model's) to a pending approval.
    /// A clear yes or no answers at once: waiting for the decision model lets the voice model's next
    /// `confirm_action` replace the prompt before the answer lands. The model only judges unclear speech.
    pub fn hear(self: &Arc<Self>, text: &str) {
        let (id, summary, heard) = {
            let mut p = self.pending.lock().unwrap();
            let Some(p) = p.as_mut() else { return };
            p.heard.push(' ');
            p.heard.push_str(text);
            (p.id, p.summary.clone(), p.heard.clone())
        };
        match spoken(&heard) {
            Some(ok) => self.resolve_id(id, ok),
            None => {
                let Some(d) = self.decider.lock().unwrap().clone() else { return };
                let me = self.clone();
                tokio::spawn(async move {
                    match d.approves(&summary, &heard).await {
                        Ok(p) if p >= 0.8 => me.resolve_id(id, true),
                        Ok(_) => {}
                        Err(e) => tracing::warn!("decider approval check failed: {e}"),
                    }
                });
            }
        }
    }
}

/// Closes prompt `id` when its `ask` ends, finished or dropped: clears it if still pending, but never touches a
/// newer request's prompt.
struct ClosePrompt<'a> {
    approvals: &'a Approvals,
    id: u64,
}

impl Drop for ClosePrompt<'_> {
    fn drop(&mut self) {
        let mut p = self.approvals.pending.lock().unwrap_or_else(|e| e.into_inner());
        if p.as_ref().is_some_and(|p| p.id == self.id) {
            *p = None;
        }
        let superseded = p.is_some();
        drop(p);
        if !superseded {
            crate::pointer::hold(false);
            self.approvals.ui.send(UiEvent::Approval(None));
        }
    }
}

/// Where an approval holds: an exact action (fingerprint) in a page URL or `app:<hwnd>`, one use, short-lived.
pub struct Gate {
    pub approvals: Arc<Approvals>,
    granted: Mutex<Option<Grant>>,
    /// Risk check by the decision model, when on. It can only add asks.
    pub decider: Mutex<Option<Decider>>,
    /// Screenshot checks for pointer aim and visible change after actions, when "Check each step worked" is on.
    pub vision: Mutex<Option<Decider>>,
    /// Lifetime of a `confirm_action` grant; overridable in tests.
    grant_ttl: Duration,
    /// The task currently running, for pointer-aim checks.
    task: Mutex<String>,
    /// Screen point of the action about to be gated, set by callers that know it, consumed by `gate` so
    /// the review card anchors at the real target. Presentation only.
    anchor: Mutex<Option<((i32, i32), Instant)>>,
    /// Recent decision-model verdicts by (action, place), so repeating the same context-dependent
    /// action does not pay a network round trip each time. Only frame-free verdicts are cached:
    /// a screenshot can change the answer, a label in the same place rarely does within minutes.
    verdicts: Mutex<std::collections::HashMap<(String, String), (bool, Instant)>>,
}

/// How soon a repeat `confirm_action` for the same action and scope reuses the user's yes.
const RETRY_APPROVAL: Duration = Duration::from_secs(3);
/// How long a stored approval anchor stays valid for the prompt it was set for.
const ANCHOR_TTL: Duration = Duration::from_secs(10);
/// How long a cached decision-model verdict stays valid.
const VERDICT_TTL: Duration = Duration::from_secs(300);

/// Pure freshness check for a timestamped anchor, unit-tested.
fn fresh<T>(anchor: Option<(T, Instant)>, now: Instant, ttl: Duration) -> Option<T> {
    anchor.and_then(|(at, set)| (now.duration_since(set) <= ttl).then_some(at))
}
const GRANT_TTL: Duration = Duration::from_secs(60);

impl Gate {
    pub fn new(approvals: Arc<Approvals>) -> Self {
        Self {
            approvals,
            granted: Mutex::new(None),
            decider: Mutex::new(None),
            vision: Mutex::new(None),
            grant_ttl: GRANT_TTL,
            task: Mutex::new(String::new()),
            anchor: Mutex::new(None),
            verdicts: Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Remembers the task text so pointer-aim verification knows what the user asked for.
    pub fn set_task(&self, task: &str) {
        *self.task.lock().unwrap_or_else(|e| e.into_inner()) = task.to_string();
    }

    /// Whether screenshot checks (aim / visible-change) are enabled.
    pub fn vision_on(&self) -> bool {
        self.vision.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// Checks the pointer screenshot before an action. True when the decision model is off or fails (so a
    /// network error never blocks ordinary work); false only when the model clearly says the aim is wrong.
    pub async fn aim_ok(&self, action: &str, position: &str, frame: Option<&[u8]>) -> bool {
        let Some(d) = self.vision.lock().unwrap_or_else(|e| e.into_inner()).clone() else { return true };
        let task = self.task.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match d.aimed(&task, action, position, frame).await {
            Ok(p) if p >= 0.2 => true,
            Ok(p) => {
                tracing::info!("aim check: position looks wrong (p={p:.2}): {action} at {position}");
                false
            }
            Err(e) => {
                tracing::warn!("aim check failed, continuing: {e}");
                true
            }
        }
    }

    /// Compares before/after screenshots after an action. True when the decision model is off or fails, or the
    /// screen visibly changed; false only when the model says nothing changed.
    pub async fn change_ok(&self, action: &str, before: &[u8], after: &[u8]) -> bool {
        let Some(d) = self.vision.lock().unwrap_or_else(|e| e.into_inner()).clone() else { return true };
        let task = self.task.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match d.step_changed(&task, action, before, after).await {
            Ok(p) if p >= 0.5 => true,
            Ok(p) => {
                tracing::info!("screen check: no visible change (p={p:.2}): {action}");
                false
            }
            Err(e) => {
                tracing::warn!("screen check failed: {e}");
                true
            }
        }
    }

    /// Tells the next gated prompt where on screen its target is (for the anchored review card).
    pub fn set_anchor(&self, at: Option<(i32, i32)>) {
        *self.anchor.lock().unwrap_or_else(|e| e.into_inner()) = at.map(|p| (p, Instant::now()));
    }

    /// The stored anchor only while it is fresh (set for the action about to be gated). A stale anchor
    /// from a previous action must never be consumed by the next prompt.
    fn fresh_anchor(&self) -> Option<(i32, i32)> {
        fresh(self.anchor.lock().unwrap_or_else(|e| e.into_inner()).take(), Instant::now(), ANCHOR_TTL)
    }

    pub fn with_grant_ttl(mut self, ttl: Duration) -> Self {
        self.grant_ttl = ttl;
        self
    }

    /// `confirm_action`: asks the user; a yes is valid once, for one action with this exact summary, in this scope.
    /// If the voice model repeats the same request right after the user said yes (it re-issues the call that the
    /// user's speech cancelled), the pending grant for that exact action is kept and the prompt is not shown again.
    pub async fn confirm(&self, summary: &str, scope: String) -> bool {
        self.confirm_for(summary, scope, None).await
    }

    /// `confirm` bound to a known target: `action` is the exact text the target's own gate will check (e.g.
    /// `Click "Pay now"`), and `anchor` is where its card goes. The user reads `summary`; the grant covers only
    /// `action` in `scope`, so the click that follows is not asked again, and any other action still is.
    pub async fn confirm_for(&self, summary: &str, scope: String, target: Option<(String, Option<(i32, i32)>)>) -> bool {
        let summary = &clean_action(summary);
        let (bound, target_anchor) = target.map_or((None, None), |(a, p)| (Some(clean_action(&a)), p));
        let fp = fingerprint(&scope, bound.as_deref().unwrap_or(summary));
        if self.approvals.approved_within(&fp, RETRY_APPROVAL) {
            let g = self.granted.lock().unwrap();
            if let Some(grant) = g.as_ref()
                && grant.fp == fp
                && Instant::now() < grant.until
            {
                tracing::info!("approval reused for repeat request: {summary}");
                return true;
            }
        }
        let anchor = target_anchor.or_else(|| self.fresh_anchor()).or_else(crate::pointer::home);
        let ok = self.approvals.ask(summary, Some(fp.clone()), Tier::Irreversible, anchor).await;
        *self.granted.lock().unwrap() = ok.then(|| Grant { fp, until: Instant::now() + self.grant_ttl });
        ok
    }

    /// Asks before `action` if the regex flagged it or the decision model thinks it is irreversible.
    /// Returns a "declined" message to hand back to the model, or None to go ahead.
    pub async fn check(&self, action: &str, scope: &str, place: &str, regex_hit: bool, frame: Option<&[u8]>) -> Option<String> {
        if !self.needs_ask(action, place, regex_hit, frame).await {
            return None;
        }
        self.gate(action, scope, place).await
    }

    /// Context-aware version of `check`: applies the deterministic workspace policy first. `Automatic` skips the
    /// prompt; `ContextDependent`/`ExplicitApproval` ask (the regex hit and decision model still apply for the
    /// latter). A sensitive or permanent action can never be made automatic by the caller.
    pub async fn check_context(&self, ctx: &ActionContext, scope: &str, place: &str, regex_hit: bool, frame: Option<&[u8]>) -> Option<String> {
        match classify(ctx) {
            RiskCategory::Automatic => None,
            // Explicit approval requirements are deterministic: they do not depend on the model or a label regex.
            RiskCategory::ExplicitApproval => self.gate_tier(&ctx.action, scope, place, Tier::Irreversible).await,
            RiskCategory::ContextDependent => {
                let needs = regex_hit || self.needs_ask(&ctx.action, place, false, frame).await;
                if !needs {
                    return None;
                }
                self.gate_tier(&ctx.action, scope, place, Tier::Consequential).await
            }
        }
    }

    /// The first half of `check`: whether the user must be asked (regex hit, or the decision model flags it). Callers
    /// may start it early, e.g. while the pointer glides to the target, then call `gate` when it says yes.
    /// A decision-model error asks the user rather than letting an unflagged risky action through.
    pub async fn needs_ask(&self, action: &str, place: &str, regex_hit: bool, frame: Option<&[u8]>) -> bool {
        if regex_hit {
            return true;
        }
        if frame.is_none()
            && let Some((verdict, at)) = self.verdicts.lock().unwrap_or_else(|e| e.into_inner()).get(&(action.to_string(), place.to_string())).copied()
            && at.elapsed() < VERDICT_TTL
        {
            return verdict;
        }
        let decider = self.decider.lock().unwrap().clone();
        let Some(d) = decider else { return false };
        let verdict = match d.risky(action, place, frame).await {
            Ok(p) if p >= 0.5 => {
                tracing::info!("decider flagged as risky ({p:.2}): {action}");
                true
            }
            Ok(_) => false,
            Err(e) => {
                tracing::warn!("decider risk check failed, asking the user: {e}");
                // Errors ask the user and are never cached: the next attempt re-checks.
                return true;
            }
        };
        if frame.is_none() {
            let mut cache = self.verdicts.lock().unwrap_or_else(|e| e.into_inner());
            if cache.len() >= 128 {
                cache.clear();
            }
            cache.insert((action.to_string(), place.to_string()), (verdict, Instant::now()));
        }
        verdict
    }

    /// Uses a fresh `confirm_action` grant for this exact action, else asks the user directly, naming the real
    /// action. A direct yes covers only this call (nothing is stored); a mismatched grant is discarded.
    pub async fn gate(&self, action: &str, scope: &str, place: &str) -> Option<String> {
        self.gate_tier(action, scope, place, Tier::of_action(action)).await
    }

    async fn gate_tier(&self, action: &str, scope: &str, place: &str, tier: Tier) -> Option<String> {
        let action = &clean_action(action);
        let fp = fingerprint(scope, action);
        let grant = self.granted.lock().unwrap().take();
        if grant.is_some_and(|g| Instant::now() < g.until && g.fp == fp) {
            return None;
        }
        let anchor = self.fresh_anchor().or_else(crate::pointer::home);
        if self.approvals.ask(&format!("{action} {place}"), None, tier, anchor).await {
            None
        } else {
            Some(format!("User declined: {action}. Not done. Do not retry; ask the user what to do instead."))
        }
    }
}

/// How an action is treated by the context-aware policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RiskCategory {
    /// Ordinary, reversible single-object edit inside a detected editor: no approval prompt.
    Automatic,
    /// Needs judgment: ambiguous target, multi-object or large change: ask or clarify.
    ContextDependent,
    /// Sensitive, external or permanent: always explicit approval.
    ExplicitApproval,
}

/// Structured context for a workspace action (what, where, on what), so policy does not rely on a label alone.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionContext {
    pub action: String,
    pub editor: bool,
    /// Checkout/login/payment/auth page: never an editorial surface.
    pub sensitive: bool,
    /// Permanent/OS-level effect (file delete, discard, overwrite, uninstall, security setting, project dir).
    pub permanent: bool,
    /// Affects other people/services (send, pay, post, publish, share, upload, account changes).
    pub external: bool,
    /// The target is identifiable and unambiguous.
    pub target_clear: bool,
}

/// Deterministic context-aware classification. External, permanent and sensitive actions are always explicit;
/// ordinary single-object edits in a detected, non-sensitive editor are automatic; unclear targets are
/// context-dependent. Confidence or model claims never upgrade a sensitive action to automatic.
pub fn classify(c: &ActionContext) -> RiskCategory {
    let a = c.action.to_lowercase();
    let external_words = [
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
        "delete my data",
        "close account",
        "delete account",
        "remove account",
        "deactivate",
        "change password",
        "cancel subscription",
        "sign up",
        "signup",
        "create account",
        "new account",
        "password",
        "permission",
        "install",
    ];
    let permanent_words = [
        "permanently",
        "permanent",
        "don't save",
        "don’t save",
        "without saving",
        "unsaved",
        "discard",
        "overwrite",
        "uninstall",
        "empty recycle bin",
        "sign out",
        "shut down",
        "restart",
        "reset",
        "project directory",
        "entire folder",
        ".exe",
    ];
    // Exact "Share" only opens a share dialog; the send/post step inside still gates.
    let share_dialog = matches!(a.trim(), "click \"share\"" | "click \"share…\"" | "click \"share...\"");
    let external_word = external_words.iter().any(|w| a.contains(w) && !(share_dialog && *w == "share"));
    if c.external || c.permanent || c.sensitive || external_word || permanent_words.iter().any(|w| a.contains(w)) {
        return RiskCategory::ExplicitApproval;
    }
    let delete = a.contains("delete") || a.contains("remove") || a.contains("erase") || a.contains("clear");
    if delete {
        // Permanent or bulk deletion (folder, directory, project) always needs explicit approval.
        let bulk = ["folder", "directory", "project", "all ", "everything", "recycle bin"].iter().any(|w| a.contains(w));
        if bulk {
            return RiskCategory::ExplicitApproval;
        }
        // Deleting an object on an editor canvas/document is ordinary editing when the target is clear.
        if c.editor && c.target_clear && !c.permanent {
            return RiskCategory::Automatic;
        }
        return if c.editor { RiskCategory::ContextDependent } else { RiskCategory::ExplicitApproval };
    }
    // Everyday, reversible actions never prompt: dismissing a notification, closing a window or app (an app with
    // unsaved work asks on its own dialog, and saving/discarding there is classified above), opening, focusing,
    // scrolling, selecting, navigation, media controls, and ordinary safe key presses or typing.
    let benign_words = [
        "dismiss",
        "notification",
        "notifications",
        "close",
        "minimize",
        "maximize",
        "open",
        "focus",
        "scroll",
        "hover",
        "select",
        "play",
        "pause",
        "mute",
        "unmute",
        "refresh",
        "reload",
        "zoom",
        "show",
        "hide",
        "expand",
        "collapse",
        "search",
        "back",
        "forward",
        "next",
        "previous",
        "save",
        "rename",
        "undo",
        "redo",
        "create",
        "volume",
        "brightness",
        "align",
        "bold",
        "italic",
        "new",
        "tab",
    ];
    let words: Vec<&str> = a.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    // A confirmation button or answer commits whatever dialog or form it belongs to: always ask.
    if words.contains(&"confirm") || words.contains(&"yes") || words.contains(&"ok") && a.contains("dialog") {
        return RiskCategory::ExplicitApproval;
    }
    let phrased = a.starts_with("type ")
        || a.starts_with("press ")
            && ["enter", "tab", "escape", "space", "control", "home", "end", "page", "arrow", "up", "down", "left", "right"].iter().any(|k| a.contains(k));
    if benign_words.iter().any(|w| words.contains(w)) || phrased {
        return RiskCategory::Automatic;
    }
    if c.editor && c.target_clear {
        return RiskCategory::Automatic;
    }
    if c.editor {
        return RiskCategory::ContextDependent;
    }
    RiskCategory::ContextDependent
}

/// "on example.com/page" for URLs, "in <window>" for apps.
pub fn place(scope: &str, window: &str) -> String {
    if scope.starts_with("app:") {
        if window.trim().is_empty() { "in the app".into() } else { format!("in {window}") }
    } else {
        let s = scope.trim_start_matches("https://").trim_start_matches("http://");
        let s = s.split(['?', '#']).next().unwrap_or(s).trim();
        if s.is_empty() { "in Chrome".into() } else { format!("on {s}") }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;

    #[test]
    fn share_opens_dialog_but_share_now_is_risky() {
        assert!(!is_risky("Share"));
        assert!(!is_risky(" share… "));
        assert!(is_risky("Share now"));
        assert!(is_risky("Share post"));
        assert!(is_risky("Send"));
        assert_eq!(clean_action("Press Enter to send in "), "Press Enter to send in the focused text box");
        assert_eq!(clean_action("Click \"Send\""), "Click \"Send\"");
    }

    #[test]
    fn context_policy_auto_edits_canvas_but_not_external_or_permanent() {
        let ctx = ActionContext { action: "Delete \"Alice\"".into(), editor: true, sensitive: false, permanent: false, external: false, target_clear: true };
        assert_eq!(classify(&ctx), RiskCategory::Automatic);
        let file =
            ActionContext { action: "Delete \"project\" folder".into(), editor: true, sensitive: false, permanent: true, external: false, target_clear: true };
        assert_eq!(classify(&file), RiskCategory::ExplicitApproval);
        let send = ActionContext { action: "Click \"Send\"".into(), editor: true, sensitive: false, permanent: false, external: true, target_clear: true };
        assert_eq!(classify(&send), RiskCategory::ExplicitApproval);
        let checkout = ActionContext { action: "Delete item".into(), editor: true, sensitive: true, permanent: false, external: false, target_clear: true };
        assert_eq!(classify(&checkout), RiskCategory::ExplicitApproval);
        let unclear =
            ActionContext { action: "Delete \"Alice\"".into(), editor: true, sensitive: false, permanent: false, external: false, target_clear: false };
        assert_eq!(classify(&unclear), RiskCategory::ContextDependent);
        let plain = ActionContext { action: "Delete row".into(), editor: false, sensitive: false, permanent: false, external: false, target_clear: true };
        assert_eq!(classify(&plain), RiskCategory::ExplicitApproval);
        for a in [
            "Click \"Dismiss\"",
            "Close \"Notepad\"",
            "Close \"Chrome\"",
            "open \"Paint\"",
            "focus \"Explorer\"",
            "press Escape",
            "scroll down",
            "Click \"Next\"",
            "Click \"Pause\"",
            "type \"hello\"",
        ] {
            let ctx = ActionContext { action: a.into(), editor: false, sensitive: false, permanent: false, external: false, target_clear: true };
            assert_eq!(classify(&ctx), RiskCategory::Automatic, "{a}");
        }
        // Destructive or external actions still ask even with common benign words.
        for a in
            ["Click \"Don't save\"", "Close without saving", "Discard changes", "Delete account", "Cancel subscription", "Send message", "Click \"Confirm\""]
        {
            let ctx = ActionContext { action: a.into(), editor: false, sensitive: false, permanent: false, external: false, target_clear: true };
            assert_eq!(classify(&ctx), RiskCategory::ExplicitApproval, "{a}");
        }
    }

    #[test]
    fn vision_checks_pass_when_disabled() {
        let (approvals, _rx) = setup();
        let gate = Gate::new(approvals);
        assert!(!gate.vision_on());
        // With no vision model configured, checks never block ordinary work.
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            assert!(gate.aim_ok("Click \"Send\"", "x=1,y=2", None).await);
            assert!(gate.change_ok("Click \"Send\"", b"a", b"b").await);
        });
    }

    #[test]
    fn risky_labels() {
        for l in [
            "Pay now",
            "Place order",
            "Checkout",
            "Post",
            "Publish",
            "Reply",
            "Comment",
            "Tweet",
            "Repost",
            "Share now",
            "Share post",
            "Send message",
            "Delete my data",
            "Subscribe",
            "Donate",
            "Withdraw",
        ] {
            assert!(is_risky(l), "{l}");
        }
        for l in ["Search", "Add to cart", "Next", "Sign in", "Save draft", "Load more comments?", "Open", "Share", "Share…"] {
            assert!(!is_risky(l), "{l}");
        }
        for l in ["Don't save", "Don’t save", "Discard changes", "Uninstall", "Empty Recycle Bin", "Sign out", "Shut down", "Send"] {
            assert!(is_risky_in_app(l), "{l}");
        }
        for l in ["Save", "Replace", "Equals", "Plus", "File", "Text editor"] {
            assert!(!is_risky_in_app(l), "{l}");
        }
        assert!(is_risky_in_app("Format painter?"));
        assert!(app_risky("Yes", "Do you want to permanently delete this file?"));
        assert!(!app_risky("Yes", "Do you want to keep it?"));
    }

    #[test]
    fn tiers_are_presentation_only() {
        assert_eq!(Tier::of_category(RiskCategory::Automatic), Tier::Reversible);
        assert_eq!(Tier::of_category(RiskCategory::ContextDependent), Tier::Consequential);
        assert_eq!(Tier::of_category(RiskCategory::ExplicitApproval), Tier::Irreversible);
        assert_eq!(Tier::of_action("Send the message"), Tier::Irreversible);
        assert_eq!(Tier::of_action("Pay $40"), Tier::Irreversible);
        assert_eq!(Tier::of_action("Delete the file permanently"), Tier::Irreversible);
        assert_eq!(Tier::of_action("Close this dialog"), Tier::Consequential);
    }

    #[test]
    fn spoken_no_wins() {
        for yes in ["Yes, do it", "Sure", "Go ahead", "sure, go ahead", "yes"] {
            assert_eq!(spoken(yes), Some(true), "{yes}");
        }
        for no in ["No", "Don't do it", "Cancel", "Actually, cancel", "No, go ahead", "yes, wait, no", "do not send it"] {
            assert_eq!(spoken(no), Some(false), "{no}");
        }
        for pending in ["", "hmm", "Not sure", "I'm not sure", "I don't know", "Maybe", "Yes, but wait", "yes, hold on", "let me think? "] {
            assert_eq!(spoken(pending), None, "{pending}");
        }
    }

    #[test]
    fn esc_twice() {
        let mut e = EscTwice::default();
        let t = Instant::now();
        assert!(!e.press(t));
        assert!(e.press(t + Duration::from_millis(400)));
        assert!(!e.press(t + Duration::from_millis(600)));
        assert!(!e.press(t + Duration::from_millis(2000)));
    }

    #[test]
    fn place_names_page_or_window() {
        assert_eq!(place("https://shop.dev/cart?x=1", ""), "on shop.dev/cart");
        assert_eq!(place("app:7", "Notepad"), "in Notepad");
    }

    fn setup() -> (Arc<Approvals>, std::sync::mpsc::Receiver<UiEvent>) {
        let (ui, rx) = Ui::channel();
        (Arc::new(Approvals::new(ui, Arc::new(Abort::default()))), rx)
    }

    /// Waits until an approval prompt is registered. Answering before that is a silent no-op
    /// (resolve/hear find no pending prompt), which used to hang these tests on loaded CI runners
    /// when a fixed sleep lost the race against the spawned task.
    async fn wait_pending(approvals: &Arc<Approvals>) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while approvals.pending().is_none() {
            assert!(Instant::now() < deadline, "no approval prompt was registered within 5s");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// A decider URL on a port nothing listens on: bind an ephemeral port, drop it, reuse the number.
    /// (Assuming port 9 refuses fast depends on the machine; this does not.)
    fn refused_url() -> String {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        format!("http://127.0.0.1:{port}/decisions")
    }

    #[tokio::test]
    async fn purchase_blocks_until_approved() {
        let (approvals, rx) = setup();
        let gate = Arc::new(Gate::new(approvals.clone()));
        let g = gate.clone();
        let task = tokio::spawn(async move { g.check("Click \"Buy now\"", "https://shop", "on shop", is_risky("Buy now"), None).await });
        wait_pending(&approvals).await;
        assert!(!task.is_finished(), "must wait for the user");
        // The prompt registers just before its UI event is sent, so poll the channel briefly.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match rx.try_recv() {
                Ok(UiEvent::Approval(Some(s))) if s.summary.contains("Buy now") => break,
                _ => assert!(Instant::now() < deadline, "approval UI event never arrived"),
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        approvals.resolve(true);
        assert_eq!(task.await.unwrap(), None);
    }

    #[tokio::test]
    async fn spoken_yes_then_no_declines() {
        let (approvals, _rx) = setup();
        let a = approvals.clone();
        let task = tokio::spawn(async move { a.request("Post the comment").await });
        wait_pending(&approvals).await;
        approvals.hear("yes, wait,");
        approvals.hear("no");
        assert!(!task.await.unwrap());
    }

    #[tokio::test]
    async fn spoken_yes_answers_at_once() {
        let (approvals, _rx) = setup();
        let a = approvals.clone();
        let task = tokio::spawn(async move { a.request("Type the draft").await });
        wait_pending(&approvals).await;
        // No await point: a plain "yes" must settle before the voice model's next confirm_action can replace it.
        approvals.hear("yes");
        assert!(task.await.unwrap());
        approvals.hear("yes, hold on");
        assert_eq!(spoken("yes, hold on"), None);
    }

    #[tokio::test]
    async fn newer_request_keeps_its_prompt() {
        let (approvals, rx) = setup();
        let a = approvals.clone();
        let first = tokio::spawn(async move { a.request("First").await });
        while approvals.pending().as_deref() != Some("First") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(matches!(rx.try_recv(), Ok(UiEvent::Approval(Some(s))) if s.summary == "First"));
        let a = approvals.clone();
        let second = tokio::spawn(async move { a.request("Second").await });
        while approvals.pending().as_deref() != Some("Second") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!first.await.unwrap());
        assert!(matches!(rx.try_recv(), Ok(UiEvent::Approval(Some(s))) if s.summary == "Second"));
        assert!(rx.try_recv().is_err(), "the superseded request cleared the newer prompt");
        approvals.resolve(true);
        assert!(second.await.unwrap());
        assert!(matches!(rx.try_recv(), Ok(UiEvent::Approval(None))));
    }

    #[tokio::test]
    async fn aborted_request_still_closes_the_card() {
        let (approvals, rx) = setup();
        let a = approvals.clone();
        let task = tokio::spawn(async move { a.request("Send it").await });
        while approvals.pending().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(matches!(rx.try_recv(), Ok(UiEvent::Approval(Some(_)))));
        // Live toolCallCancellation: the answer lands and the task is aborted before it runs again.
        approvals.resolve(false);
        task.abort();
        let _ = task.await;
        assert!(matches!(rx.try_recv(), Ok(UiEvent::Approval(None))), "card left open after the task was aborted");
        assert!(approvals.pending().is_none());
    }

    #[tokio::test]
    async fn repeat_confirm_reuses_a_just_given_yes() {
        let (approvals, rx) = setup();
        let gate = std::sync::Arc::new(Gate::new(approvals.clone()));
        let g = gate.clone();
        let first = tokio::spawn(async move { g.confirm("Draft the message", "app:7".into()).await });
        while approvals.pending().as_deref() != Some("Draft the message") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(matches!(rx.try_recv(), Ok(UiEvent::Approval(Some(_)))));
        approvals.resolve(true);
        assert!(first.await.unwrap());
        assert!(matches!(rx.try_recv(), Ok(UiEvent::Approval(None))));
        // The voice model re-issues the call it lost: no second prompt, no second approval event.
        assert!(gate.confirm("Draft the message", "app:7".into()).await);
        assert!(rx.try_recv().is_err(), "the repeat prompt asked the user again");
    }

    #[tokio::test]
    async fn grant_covers_one_action_in_scope() {
        let (approvals, _rx) = setup();
        let gate = Gate::new(approvals.clone());
        let a = approvals.clone();
        let answer = tokio::spawn(async move {
            while a.pending().is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            a.resolve(true);
        });
        assert!(gate.confirm("Close without saving", "app:7".into()).await);
        answer.await.unwrap();
        assert_eq!(gate.gate("Close without saving", "app:7", "in Notepad").await, None);
        // Used up: the next risky action asks again (and is declined by Stop here).
        approvals.abort.abort();
        assert!(gate.gate("Close without saving", "app:7", "in Notepad").await.is_some());
    }

    async fn answer_next(approvals: &Arc<Approvals>, ok: bool) {
        wait_pending(approvals).await;
        approvals.resolve(ok);
    }

    async fn assert_asks(approvals: &Arc<Approvals>, fut: impl Future<Output = Option<String>> + Send + 'static) {
        let task = tokio::spawn(fut);
        wait_pending(approvals).await;
        assert!(!task.is_finished(), "a different action must ask the user again");
        approvals.resolve(false);
        assert!(task.await.unwrap().is_some());
    }

    #[tokio::test]
    async fn grant_covers_only_the_exact_approved_action() {
        let (approvals, _rx) = setup();
        let gate = Arc::new(Gate::new(approvals.clone()));
        let g = gate.clone();
        let confirm = tokio::spawn(async move { g.confirm("Send \"Hi\" to Alex", "https://mail".into()).await });
        answer_next(&approvals, true).await;
        assert!(confirm.await.unwrap());
        // Same scope, different action text: asks again, and the mismatched grant is discarded.
        assert_asks(&approvals, {
            let g = gate.clone();
            async move { g.gate("Click \"Send\"", "https://mail", "on mail").await }
        })
        .await;
        // The grant was consumed/discarded, so even the original action asks now.
        let g = gate.clone();
        assert_asks(&approvals, async move { g.gate("Send \"Hi\" to Alex", "https://mail", "on mail").await }).await;
    }

    #[tokio::test]
    async fn targeted_confirm_covers_that_click_once() {
        let (approvals, _rx) = setup();
        let gate = Arc::new(Gate::new(approvals.clone()));
        let g = gate.clone();
        let target = Some(("Click \"Pay now\"".to_string(), Some((10, 20))));
        let confirm = tokio::spawn(async move { g.confirm_for("Pay $27.99 for 1 Wireless Mouse", "https://shop".into(), target).await });
        answer_next(&approvals, true).await;
        assert!(confirm.await.unwrap());
        // The bound click goes through without a second card...
        assert_eq!(gate.gate("Click \"Pay now\"", "https://shop", "on shop").await, None);
        assert!(approvals.pending().is_none());
        // ...once: the grant is used up, so a repeat asks again.
        let g = gate.clone();
        assert_asks(&approvals, async move { g.gate("Click \"Pay now\"", "https://shop", "on shop").await }).await;
    }

    #[tokio::test]
    async fn targeted_confirm_does_not_cover_another_click() {
        let (approvals, _rx) = setup();
        let gate = Arc::new(Gate::new(approvals.clone()));
        let g = gate.clone();
        let target = Some(("Click \"Pay now\"".to_string(), None));
        let confirm = tokio::spawn(async move { g.confirm_for("Pay $27.99", "https://shop".into(), target).await });
        answer_next(&approvals, true).await;
        assert!(confirm.await.unwrap());
        let g = gate.clone();
        assert_asks(&approvals, async move { g.gate("Click \"Delete account\"", "https://shop", "on shop").await }).await;
    }

    #[tokio::test]
    async fn approval_does_not_cover_changed_payload_or_scope() {
        let (approvals, _rx) = setup();
        let gate = Arc::new(Gate::new(approvals.clone()));
        let g = gate.clone();
        let confirm = tokio::spawn(async move { g.confirm("Pay $5 to Alex", "https://shop".into()).await });
        answer_next(&approvals, true).await;
        assert!(confirm.await.unwrap());
        assert_asks(&approvals, {
            let g = gate.clone();
            async move { g.gate("Pay $10 to Alex", "https://shop", "on shop").await }
        })
        .await;
        let g = gate.clone();
        assert_asks(&approvals, async move { g.gate("Pay $5 to Alex", "https://other", "on other").await }).await;
    }

    #[tokio::test]
    async fn expired_grant_asks_again() {
        let (approvals, _rx) = setup();
        let gate = Arc::new(Gate::new(approvals.clone()).with_grant_ttl(Duration::from_millis(10)));
        let g = gate.clone();
        let confirm = tokio::spawn(async move { g.confirm("Delete \"old.txt\"", "app:7".into()).await });
        answer_next(&approvals, true).await;
        assert!(confirm.await.unwrap());
        tokio::time::sleep(Duration::from_millis(30)).await;
        let g = gate.clone();
        assert_asks(&approvals, async move { g.gate("Delete \"old.txt\"", "app:7", "in Files").await }).await;
    }

    #[tokio::test]
    async fn repeat_confirm_with_changed_text_asks_again() {
        let (approvals, _rx) = setup();
        let gate = Arc::new(Gate::new(approvals.clone()));
        let g = gate.clone();
        let confirm = tokio::spawn(async move { g.confirm("Send \"Hi\" to Alex", "app:7".into()).await });
        answer_next(&approvals, true).await;
        assert!(confirm.await.unwrap());
        let g = gate.clone();
        let changed = tokio::spawn(async move { g.confirm("Send \"Hi\" to Bob", "app:7".into()).await });
        answer_next(&approvals, false).await;
        assert!(!changed.await.unwrap());
    }

    #[tokio::test]
    async fn stop_while_approval_pending_declines() {
        let (approvals, _rx) = setup();
        let a = approvals.clone();
        let task = tokio::spawn(async move { a.request("Delete everything").await });
        while approvals.pending().is_none() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        approvals.abort.abort();
        assert!(!task.await.unwrap());
        assert!(approvals.pending().is_none());
    }

    #[tokio::test]
    async fn declined_confirm_leaves_no_grant() {
        let (approvals, _rx) = setup();
        let gate = Arc::new(Gate::new(approvals.clone()));
        let g = gate.clone();
        let confirm = tokio::spawn(async move { g.confirm("Send email to Alex", "app:7".into()).await });
        answer_next(&approvals, false).await;
        assert!(!confirm.await.unwrap());
        let g = gate.clone();
        assert_asks(&approvals, async move { g.gate("Send email to Alex", "app:7", "in Mail").await }).await;
    }

    #[tokio::test]
    async fn risk_check_error_asks_instead_of_allowing() {
        let (approvals, _rx) = setup();
        let gate = Gate::new(approvals);
        // Nothing listens on that port: risky() fails, and the gate must ask rather than allow.
        let d = Decider::with_url("k".into(), "m".into(), refused_url());
        *gate.decider.lock().unwrap() = Some(d);
        assert!(gate.needs_ask("Click \"Archive\"", "on shop", false, None).await, "a failed risk check must ask");
    }

    #[tokio::test]
    async fn risky_regex_always_asks_even_with_decider() {
        let (approvals, _rx) = setup();
        let gate = Gate::new(approvals);
        let d = Decider::with_url("k".into(), "m".into(), refused_url());
        *gate.decider.lock().unwrap() = Some(d);
        assert!(gate.needs_ask("Click \"Pay now\"", "on shop", is_risky("Pay now"), None).await);
    }

    #[tokio::test]
    async fn ambiguous_speech_with_model_error_stays_pending() {
        let (approvals, _rx) = setup();
        let d = Decider::with_url("k".into(), "m".into(), refused_url());
        *approvals.decider.lock().unwrap() = Some(d);
        let a = approvals.clone();
        let task = tokio::spawn(async move { a.request("Send the email").await });
        wait_pending(&approvals).await;
        approvals.hear("maybe");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!task.is_finished(), "ambiguity must never become approval");
        approvals.hear("no");
        assert!(!task.await.unwrap());
    }

    #[tokio::test]
    async fn abort_cancels_fast() {
        let abort = Arc::new(Abort::default());
        let a = abort.clone();
        let task = tokio::spawn(async move {
            a.guard(async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok::<_, String>(())
            })
            .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let mut esc = EscTwice::default();
        let t = Instant::now();
        esc.press(t);
        if esc.press(t + Duration::from_millis(300)) {
            abort.abort();
        }
        // Cancellation must land promptly, but assert with a generous timeout rather than a
        // wall-clock budget a loaded CI runner can blow through scheduling delay alone.
        let done = tokio::time::timeout(Duration::from_secs(2), task).await.expect("abort did not cancel the task within 2s");
        assert_eq!(done.unwrap(), Err(STOPPED.to_string()));
    }

    #[test]
    fn takeover_waits_after_user_input() {
        let t = Takeover::default();
        assert_eq!(t.wait_needed(), Duration::ZERO);
        t.touched();
        assert!(t.wait_needed() > Duration::from_millis(1500));
    }

    #[test]
    fn anchors_expire_instead_of_being_inherited() {
        let t0 = Instant::now();
        assert_eq!(fresh(Some(((10, 20), t0)), t0 + Duration::from_secs(2), ANCHOR_TTL), Some((10, 20)));
        assert_eq!(fresh(Some(((10, 20), t0)), t0 + Duration::from_secs(60), ANCHOR_TTL), None);
        assert_eq!(fresh::<(i32, i32)>(None, t0, ANCHOR_TTL), None);
    }
}
