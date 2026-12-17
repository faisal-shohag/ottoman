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
static YES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(yes|yeah|yep|sure|okay|ok|confirm|approved?|go ahead|do it)\b").unwrap());
static NO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(no|nope|cancel|stop|don't|do not|wait)\b").unwrap());

pub fn is_risky(label: &str) -> bool {
    RISKY.is_match(label)
}

pub fn is_risky_in_app(label: &str) -> bool {
    is_risky(label) || APP_RISKY.is_match(label)
}

/// A generic confirm button in an app is as risky as the question its dialog asks.
pub fn app_risky(label: &str, window_text: &str) -> bool {
    is_risky_in_app(label) || (Regex::new(r"(?i)^(yes|ok|continue)$").unwrap().is_match(label.trim()) && APP_RISKY.is_match(window_text))
}

/// Spoken answer to an approval: Some(false) on any "no" (it wins over "yes"), Some(true) on a "yes", else None.
pub fn spoken(heard: &str) -> Option<bool> {
    if NO.is_match(heard) {
        Some(false)
    } else if YES.is_match(heard) {
        Some(true)
    } else {
        None
    }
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
    tx: oneshot::Sender<bool>,
}

/// The one approval prompt. Answered by the tray (Approve / Decline), by the user's own transcribed speech, or
/// declined by Stop.
pub struct Approvals {
    pending: Mutex<Option<Pending>>,
    next: AtomicU64,
    ui: Ui,
    abort: Arc<Abort>,
    /// Classifies spoken replies when on; the NO regex still wins.
    pub decider: Mutex<Option<Decider>>,
}

impl Approvals {
    pub fn new(ui: Ui, abort: Arc<Abort>) -> Self {
        Self { pending: Mutex::new(None), next: AtomicU64::new(1), ui, abort, decider: Mutex::new(None) }
    }

    /// Asks the user; true only on an explicit yes. A newer request declines an older one.
    pub async fn request(&self, summary: &str) -> bool {
        if self.abort.stopped() {
            return false;
        }
        let (tx, rx) = oneshot::channel();
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        if let Some(old) = self.pending.lock().unwrap().replace(Pending { id, summary: summary.into(), heard: String::new(), tx }) {
            let _ = old.tx.send(false);
        }
        tracing::info!("approval asked: {summary}");
        self.ui.send(UiEvent::Approval(Some(summary.into())));
        let ok = tokio::select! {
            r = rx => r.unwrap_or(false),
            _ = self.abort.wait() => false,
        };
        // Clear our own prompt if it is still up (abort path).
        let mut p = self.pending.lock().unwrap();
        if p.as_ref().is_some_and(|p| p.id == id) {
            *p = None;
        }
        drop(p);
        self.ui.send(UiEvent::Approval(None));
        tracing::info!("approval {}: {summary}", if ok { "given" } else { "declined" });
        ok
    }

    pub fn pending(&self) -> Option<String> {
        self.pending.lock().unwrap().as_ref().map(|p| p.summary.clone())
    }

    pub fn resolve(&self, ok: bool) {
        if let Some(p) = self.pending.lock().unwrap().take() {
            let _ = p.tx.send(ok);
        }
    }

    fn resolve_id(&self, id: u64, ok: bool) {
        let mut p = self.pending.lock().unwrap();
        if p.as_ref().is_some_and(|p| p.id == id) {
            let _ = p.take().unwrap().tx.send(ok);
        }
    }

    /// Feeds the user's transcribed speech (never the model's) to a pending approval.
    pub fn hear(self: &Arc<Self>, text: &str) {
        let (id, summary, heard) = {
            let mut p = self.pending.lock().unwrap();
            let Some(p) = p.as_mut() else { return };
            p.heard.push(' ');
            p.heard.push_str(text);
            (p.id, p.summary.clone(), p.heard.clone())
        };
        match spoken(&heard) {
            Some(false) => self.resolve_id(id, false),
            regex_yes => {
                let decider = self.decider.lock().unwrap().clone();
                match decider {
                    // The decision model can catch "sure, go for it" variants and refuse "yes... actually hold on";
                    // the NO regex above already won, so it only ever turns unclear speech into an answer.
                    Some(d) => {
                        let me = self.clone();
                        tokio::spawn(async move {
                            match d.approves(&summary, &heard).await {
                                Ok(p) if p >= 0.8 => me.resolve_id(id, true),
                                Ok(_) => {}
                                Err(e) => {
                                    tracing::warn!("decider approval check failed: {e}");
                                    if regex_yes == Some(true) {
                                        me.resolve_id(id, true);
                                    }
                                }
                            }
                        });
                    }
                    None => {
                        if regex_yes == Some(true) {
                            self.resolve_id(id, true);
                        }
                    }
                }
            }
        }
    }
}

/// Where an approval holds: a page URL or `app:<hwnd>`.
pub struct Gate {
    pub approvals: Arc<Approvals>,
    granted: Mutex<Option<(Instant, String)>>,
    /// Risk check by the decision model, when on. It can only add asks.
    pub decider: Mutex<Option<Decider>>,
}

impl Gate {
    pub fn new(approvals: Arc<Approvals>) -> Self {
        Self { approvals, granted: Mutex::new(None), decider: Mutex::new(None) }
    }

    /// `confirm_action`: asks the user; a yes is valid once, for a minute, in this scope.
    pub async fn confirm(&self, summary: &str, scope: String) -> bool {
        let ok = self.approvals.request(summary).await;
        *self.granted.lock().unwrap() = ok.then(|| (Instant::now() + Duration::from_secs(60), scope));
        ok
    }

    /// Asks before `action` if the regex flagged it or the decision model thinks it is irreversible.
    /// Returns a "declined" message to hand back to the model, or None to go ahead.
    pub async fn check(&self, action: &str, scope: &str, place: &str, regex_hit: bool, frame: Option<&[u8]>) -> Option<String> {
        if !regex_hit {
            let decider = self.decider.lock().unwrap().clone();
            let d = decider?;
            match d.risky(action, place, frame).await {
                Ok(p) if p >= 0.5 => tracing::info!("decider flagged as risky ({p:.2}): {action}"),
                Ok(_) => return None,
                Err(e) => {
                    tracing::warn!("decider risk check failed: {e}");
                    return None;
                }
            }
        }
        self.gate(action, scope, place).await
    }

    /// Uses a fresh `confirm_action` grant for this scope, else asks the user directly, naming the real action.
    pub async fn gate(&self, action: &str, scope: &str, place: &str) -> Option<String> {
        let grant = self.granted.lock().unwrap().take();
        if grant.is_some_and(|(until, s)| Instant::now() < until && s == scope) {
            return None;
        }
        if self.approvals.request(&format!("{action} {place}")).await {
            None
        } else {
            Some(format!("User declined: {action}. Not done. Do not retry; ask the user what to do instead."))
        }
    }
}

/// "on example.com/page" for URLs, "in <window>" for apps.
pub fn place(scope: &str, window: &str) -> String {
    if scope.starts_with("app:") {
        format!("in {window}")
    } else {
        let s = scope.trim_start_matches("https://").trim_start_matches("http://");
        format!("on {}", s.split(['?', '#']).next().unwrap_or(s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            "Share",
            "Send message",
            "Delete my data",
            "Subscribe",
            "Donate",
            "Withdraw",
        ] {
            assert!(is_risky(l), "{l}");
        }
        for l in ["Search", "Add to cart", "Next", "Sign in", "Save draft", "Load more comments?", "Open"] {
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
    fn spoken_no_wins() {
        assert_eq!(spoken("yes go ahead"), Some(true));
        assert_eq!(spoken("yes, wait, no"), Some(false));
        assert_eq!(spoken("hmm"), None);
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

    #[tokio::test]
    async fn purchase_blocks_until_approved() {
        let (approvals, rx) = setup();
        let gate = Arc::new(Gate::new(approvals.clone()));
        let g = gate.clone();
        let task = tokio::spawn(async move { g.check("Click \"Buy now\"", "https://shop", "on shop", is_risky("Buy now"), None).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!task.is_finished(), "must wait for the user");
        assert!(matches!(rx.try_recv(), Ok(UiEvent::Approval(Some(s))) if s.contains("Buy now")));
        approvals.resolve(true);
        assert_eq!(task.await.unwrap(), None);
    }

    #[tokio::test]
    async fn spoken_yes_then_no_declines() {
        let (approvals, _rx) = setup();
        let a = approvals.clone();
        let task = tokio::spawn(async move { a.request("Post the comment").await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        approvals.hear("yes, wait,");
        approvals.hear("no");
        assert!(!task.await.unwrap());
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
        assert_eq!(gate.gate("Click \"Don't save\"", "app:7", "in Notepad").await, None);
        // Used up: the next risky action asks again (and is declined by Stop here).
        approvals.abort.abort();
        assert!(gate.gate("Click \"Don't save\"", "app:7", "in Notepad").await.is_some());
    }

    #[tokio::test]
    async fn abort_cancels_fast() {
        let abort = Arc::new(Abort::default());
        let a = abort.clone();
        let started = Instant::now();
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
        assert_eq!(task.await.unwrap(), Err(STOPPED.to_string()));
        assert!(started.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn takeover_waits_after_user_input() {
        let t = Takeover::default();
        assert_eq!(t.wait_needed(), Duration::ZERO);
        t.touched();
        assert!(t.wait_needed() > Duration::from_millis(1500));
    }
}
