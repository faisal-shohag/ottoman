//! The planner loop: look at the screen, ask the planner model for commands (streamed, one per line), run each as
//! soon as its line arrives, and repeat until `done` or `ask`, a limit, or Stop. A slower planning pass may turn a
//! complex task, or a stuck one, into a short checklist before the fast executor continues.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use base64::Engine;
use futures_util::StreamExt;
use regex::Regex;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{
    commands::{self, Cmd, LineBuf, Target},
    decider::Decider,
    hands::{Hands, Step},
    history::History,
    memory::{Memory, clean, clip_chars, tail_chars},
    safety,
    task::{TaskContext, TaskSession, TaskStatus},
};

const MAX_STEPS: usize = 40;
const MAX_TURNS: usize = 25;
/// How many `done` claims are checked before reporting honestly that the task could not be verified.
const MAX_DONE_ATTEMPTS: u32 = 3;
const HISTORY: usize = 30;
const PLAN_TIMEOUT: Duration = Duration::from_secs(45);
/// Planning passes pause after a rate limit or repeated failures instead of hammering the API while the fast loop
/// keeps running without a checklist.
const PLAN_BACKOFF_BASE: Duration = Duration::from_secs(30);
const PLAN_BACKOFF_MAX: Duration = Duration::from_secs(300);
const RECOVERY_NOTE: &str = "This approach failed twice. Do not repeat it; try a different route (open a menu or dropdown, use keyboard shortcuts, another element or URL) or ask the user how to proceed. Never use another way after the user declined an approval.";
const DECLINED_NOTE: &str =
    "The user declined this action. Stop the task and ask what to do instead; do not retry it, try another route, or claim it was done.";

type CheckTask = tokio::task::JoinHandle<Result<f64, String>>;
/// The previous action's step line, semantic key and running did-it-work check.
type PendingCheck = (String, String, CheckTask);

/// How much thinking the planner model may spend on one reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effort {
    /// Lowest-latency setting for the step-by-step control loop.
    Fast,
    /// Higher thinking for the one-off planning pass (checklist only, no commands executed).
    Plan,
}

/// Streams the planner model's reply text.
pub trait Model: Send + Sync {
    fn stream(&self, system: String, prompt: String, frame: Option<Vec<u8>>, effort: Effort) -> mpsc::UnboundedReceiver<Result<String, String>>;
}

/// Gemini `streamGenerateContent` over SSE.
pub struct Gemini {
    http: reqwest::Client,
    key: String,
    model: String,
}

impl Gemini {
    pub fn new(key: String, model: String) -> Self {
        Self { http: reqwest::Client::new(), key, model }
    }
}

/// Lowest-latency thinking setting for a control loop (from freefall's `default_thinking`): Gemini 2.x Flash takes
/// `thinkingBudget: 0`; 3.x Flash (before 3.8) `minimal`; Gemini 4 and 3.8 Flash reject `minimal` and take `low`.
/// Pro models keep their defaults.
pub fn thinking(model: &str) -> Option<Value> {
    let m = regex::Regex::new(r"gemini-(\d+)(?:\.(\d+))?").unwrap();
    let (major, minor) =
        m.captures(model).map(|c| (c[1].parse().unwrap_or(2), c.get(2).and_then(|x| x.as_str().parse().ok()).unwrap_or(0))).unwrap_or((2u32, 0u32));
    if major >= 4 {
        let special = ["live", "image", "tts", "embedding", "decision"].iter().any(|t| model.contains(t));
        return (!special).then(|| json!({ "thinkingLevel": "low" }));
    }
    if !model.contains("flash") {
        return None;
    }
    Some(match (major, minor) {
        (0..=2, _) => json!({ "thinkingBudget": 0 }),
        (3, 8..) => json!({ "thinkingLevel": "low" }),
        _ => json!({ "thinkingLevel": "minimal" }),
    })
}

/// Higher thinking for the one-off planning pass: `thinkingLevel: high` where levels are supported, a generous
/// budget on 2.x Flash. Pro and special-purpose models keep their defaults.
pub fn planning_thinking(model: &str) -> Option<Value> {
    let m = regex::Regex::new(r"gemini-(\d+)(?:\.(\d+))?").unwrap();
    let (major, minor) =
        m.captures(model).map(|c| (c[1].parse().unwrap_or(2), c.get(2).and_then(|x| x.as_str().parse().ok()).unwrap_or(0))).unwrap_or((2u32, 0u32));
    if major >= 4 {
        let special = ["live", "image", "tts", "embedding", "decision"].iter().any(|t| model.contains(t));
        return (!special).then(|| json!({ "thinkingLevel": "high" }));
    }
    if !model.contains("flash") {
        return None;
    }
    let _ = minor;
    Some(match major {
        0..=2 => json!({ "thinkingBudget": 8192 }),
        _ => json!({ "thinkingLevel": "high" }),
    })
}

/// `maxOutputTokens`: thinking tokens count against it, so give thinking room on top of the visible reply.
pub fn output_budget(max: u32, thinking: Option<&Value>) -> u32 {
    match thinking {
        Some(t) if t["thinkingBudget"] == 0 || t["thinkingLevel"] == "minimal" => max,
        Some(t) if let Some(b) = t["thinkingBudget"].as_u64() => max.saturating_add(b as u32),
        _ => max.saturating_add(2048),
    }
}

/// Text parts of one streamed `GenerateContentResponse`.
pub fn chunk_text(v: &Value) -> String {
    v["candidates"][0]["content"]["parts"].as_array().into_iter().flatten().filter(|p| p["thought"] != true).filter_map(|p| p["text"].as_str()).collect()
}

impl Model for Gemini {
    fn stream(&self, system: String, prompt: String, frame: Option<Vec<u8>>, effort: Effort) -> mpsc::UnboundedReceiver<Result<String, String>> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut parts = vec![json!({ "text": prompt })];
        if let Some(f) = frame {
            parts.push(json!({ "inline_data": { "mime_type": "image/jpeg", "data": base64::engine::general_purpose::STANDARD.encode(f) } }));
        }
        let thinking = match effort {
            Effort::Fast => thinking(&self.model),
            Effort::Plan => planning_thinking(&self.model),
        };
        let max = if effort == Effort::Plan { 4096 } else { 2048 };
        let mut gen_cfg = json!({ "temperature": 0.2, "maxOutputTokens": output_budget(max, thinking.as_ref()) });
        if let Some(t) = thinking {
            gen_cfg["thinkingConfig"] = t;
        }
        let body = json!({
            "systemInstruction": { "parts": [{ "text": system }] },
            "contents": [{ "role": "user", "parts": parts }],
            "generationConfig": gen_cfg,
        });
        let url = format!("https://generativelanguage.googleapis.com/v1beta/models/{}:streamGenerateContent?alt=sse", self.model);
        let req = self.http.post(url).header("x-goog-api-key", &self.key).json(&body);
        tokio::spawn(async move {
            let res = match req.send().await {
                Ok(r) => r,
                Err(e) => return drop(tx.send(Err(format!("Planner model unreachable: {e}")))),
            };
            if !res.status().is_success() {
                let status = res.status();
                let text = res.text().await.unwrap_or_default();
                return drop(tx.send(Err(format!("Planner model error {status}: {}", text.chars().take(300).collect::<String>()))));
            }
            let mut stream = res.bytes_stream();
            // Split on bytes: a multibyte UTF-8 character can straddle two network chunks.
            let mut raw: Vec<u8> = Vec::new();
            while let Some(chunk) = stream.next().await {
                let Ok(bytes) = chunk else { break };
                raw.extend_from_slice(&bytes);
                while let Some(pos) = raw.iter().position(|&b| b == b'\n') {
                    let line = String::from_utf8_lossy(&raw[..pos]).into_owned();
                    raw.drain(..=pos);
                    if let Some(data) = line.trim().strip_prefix("data:")
                        && let Ok(v) = serde_json::from_str::<Value>(data.trim())
                        && tx.send(Ok(chunk_text(&v))).is_err()
                    {
                        return;
                    }
                }
            }
        });
        rx
    }
}

/// What a task ended with, for the voice model to tell the user.
#[derive(Debug, PartialEq)]
pub struct Report {
    pub status: &'static str,
    pub message: String,
    pub said: Vec<String>,
    pub steps: Vec<String>,
}

impl Report {
    pub fn json(&self) -> Value {
        json!({ "status": self.status, "message": self.message, "progress_notes": self.said, "last_steps": self.steps.iter().rev().take(8).rev().collect::<Vec<_>>() })
    }
}

/// Details passed from the voice session to the planner with one `act` call. Reference data only.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Handoff {
    /// Recent conversation turns, bounded by the voice session.
    pub conversation: String,
    /// The voice model's optional `context` argument: choices, names, constraints, exact wording.
    pub notes: String,
}

/// Shared backoff for the optional planning pass. One process-wide gate is kept across tasks so a rate limit or
/// repeated failure on the slower model does not cost a failed request for every new task; the fast loop always
/// continues normally.
#[derive(Default)]
pub struct PlanGate {
    state: Mutex<PlanGateState>,
}

#[derive(Default)]
struct PlanGateState {
    until: Option<Instant>,
    failures: u32,
}

impl PlanGate {
    fn available(&self) -> bool {
        let mut s = self.state.lock().unwrap();
        match s.until {
            Some(t) if Instant::now() < t => false,
            Some(_) => {
                s.until = None;
                true
            }
            None => true,
        }
    }

    fn succeeded(&self) {
        let mut s = self.state.lock().unwrap();
        s.until = None;
        s.failures = 0;
    }

    fn rate_limited(error: &str) -> bool {
        let e = error.to_lowercase();
        e.contains("429") || e.contains("too many requests") || e.contains("resource_exhausted")
    }

    /// Records a failed planning pass and returns how long planning passes should be paused.
    fn failed(&self, rate_limited: bool) -> Duration {
        let mut s = self.state.lock().unwrap();
        s.failures = s.failures.saturating_add(1);
        let exp = if rate_limited {
            // The quota is already exhausted: pause immediately, growing on repeated 429s.
            s.failures.saturating_sub(1).min(4)
        } else if s.failures >= 2 {
            // A single ordinary failure falls back silently; concurrent/repeated failures back off too.
            s.failures.saturating_sub(2).min(4)
        } else {
            return Duration::ZERO;
        };
        let delay = PLAN_BACKOFF_BASE.saturating_mul(1u32 << exp).min(PLAN_BACKOFF_MAX);
        s.until = Some(Instant::now() + delay);
        delay
    }
}

enum DoneCheck {
    Confirmed,
    Rejected(String),
    Error(String),
}

impl Planner {
    /// Checks the planner's `done` claim against a fresh view and an independent decision-model judgement.
    /// Never trusts command success as proof of the outcome.
    async fn verify_done(&self, hands: &mut Hands, task: &str, claim: &str, history: &[String]) -> DoneCheck {
        let Some(d) = self.check.clone() else { return DoneCheck::Confirmed };
        let abort = hands.abort.clone();
        let view = abort.guard(async { Ok::<_, String>(hands.observe().await) }).await;
        let view = match view {
            Ok(v) => v,
            Err(e) => return DoneCheck::Error(format!("could not capture a fresh view ({e})")),
        };
        let recent: Vec<String> = history.iter().rev().take(12).rev().cloned().collect();
        let steps = recent.join("\n");
        let (task, claim) = (task.to_string(), claim.to_string());
        let frame = match view.frame {
            Some(f) => Some(f),
            None => abort.guard(async { Ok::<_, String>(hands.capture_frame().await) }).await.unwrap_or(None),
        };
        let has_frame = frame.is_some();
        if !has_frame {
            tracing::warn!("verify: no screenshot captured (password field focused, dialog open, or capture failed)");
        }
        let r = abort.guard(async move { d.verified(&task, &claim, &steps, &view.text, frame.as_deref()).await }).await;
        match r {
            Ok(p) if p >= 0.5 => {
                tracing::info!("verify: confirmed (p={p:.2}, screenshot={has_frame})");
                DoneCheck::Confirmed
            }
            Ok(p) => {
                tracing::info!("verify: rejected (p={p:.2}, screenshot={has_frame})");
                DoneCheck::Rejected(format!("check: the fresh screen does not clearly show that the task is complete (p={p:.2})."))
            }
            Err(e) => {
                tracing::warn!("verify: failed ({e}, screenshot={has_frame})");
                DoneCheck::Error(format!("check: could not verify the outcome ({e})."))
            }
        }
    }
}

pub struct Planner {
    pub model: Arc<dyn Model>,
    pub system: String,
    /// Done/stale check after each action, when on.
    pub check: Option<Decider>,
    /// Shows progress: `say` notes and each step's result (tray status line, orb caption).
    pub progress: Arc<dyn Fn(&str) + Send + Sync>,
    /// Remembered facts (recall is lexical and bounded).
    pub memory: Option<Arc<Memory>>,
    /// Successful past tasks (precedent hints).
    pub history: Option<Arc<History>>,
    /// Shared backoff for the optional slow planning pass.
    pub plan_gate: Arc<PlanGate>,
}

/// Counts failures of the same semantic action within a task, reset by progress.
#[derive(Default)]
struct Failures {
    counts: HashMap<String, u8>,
}

impl Failures {
    /// Returns true on the second failure of this action (when the recovery note is due).
    fn record(&mut self, key: &str) -> bool {
        let n = self.counts.entry(key.to_string()).or_default();
        *n = n.saturating_add(1);
        *n == 2
    }

    fn success(&mut self) {
        self.counts.clear();
    }

    /// A step looked successful, but a done/stale check is still pending for this action: keep its count until
    /// the check settles, while a move to a different action clears the others.
    fn keep_until_checked(&mut self, key: &str) {
        self.counts.retain(|k, _| k == key);
    }
}

fn view_label(view: &str, r: usize) -> Option<String> {
    let prefix = format!("[{r}] ");
    view.lines().find_map(|l| l.trim_start().strip_prefix(&prefix).map(|rest| clip_chars(rest.trim(), 80)))
}

fn norm_arg(s: &str) -> String {
    clip_chars(&clean(s).to_lowercase(), 100)
}

fn target_label(t: &Target, view: &str) -> String {
    match t {
        Target::Ref(r) => view_label(view, *r).unwrap_or_else(|| format!("#{r}")),
        Target::Point(x, y) => format!("{x:.0},{y:.0}"),
    }
}

/// Stable key for "the same element or approach": command verb plus target label/ref/URL, ignoring small
/// formatting differences. Refs still resolve through the current view so a moved element keeps its label.
pub(crate) fn semantic_key(cmd: &Cmd, view: &str) -> String {
    match cmd {
        Cmd::Click { target, right, double } => {
            let mut k = format!("click {}", target_label(target, view));
            if *right {
                k.push_str(" right");
            }
            if *double {
                k.push_str(" double");
            }
            k
        }
        Cmd::Hover(t) => format!("hover {}", target_label(t, view)),
        Cmd::Drag { from, to } => format!("drag {} to {}", target_label(from, view), target_label(to, view)),
        Cmd::DragBy { from, dx, dy } => format!("drag {} by {dx:.0} {dy:.0}", target_label(&Target::Ref(*from), view)),
        Cmd::Scroll { target, up } => format!(
            "scroll {} {}",
            target.as_ref().map(|t| target_label(t, view)).unwrap_or_else(|| "page".into()),
            match up {
                Some(true) => "up",
                Some(false) => "down",
                None => "into-view",
            }
        ),
        Cmd::Type { r, append, enter, .. } => {
            format!("type {} {}{}", target_label(&Target::Ref(*r), view), if *append { "append " } else { "" }, if *enter { "enter" } else { "text" })
        }
        Cmd::Select { r, .. } => format!("select {}", target_label(&Target::Ref(*r), view)),
        Cmd::Press(k) => format!("press {}", k.to_lowercase()),
        Cmd::Open(q) => format!("open \"{}\"", norm_arg(q)),
        Cmd::Focus(q) => format!("focus \"{}\"", norm_arg(q)),
        Cmd::Close(q) => format!("close \"{}\"", norm_arg(q)),
        Cmd::Browser(profile) => format!("browser {}", profile.as_deref().map(norm_arg).unwrap_or_default()),
        Cmd::Navigate(u) => format!("navigate {}", norm_arg(u)),
        Cmd::Back => "back".into(),
        Cmd::Tabs => "tabs".into(),
        Cmd::Tab(i) => format!("tab {i}"),
        Cmd::NewTab(u) => format!("newtab {}", norm_arg(u)),
        Cmd::CloseTab(i) => format!("closetab {i}"),
        Cmd::Dialog { accept, .. } => format!("dialog {}", if *accept { "accept" } else { "dismiss" }),
        Cmd::Upload { r, .. } => format!("upload {}", target_label(&Target::Ref(*r), view)),
        Cmd::Paste { r, .. } => format!("paste {}", target_label(&Target::Ref(*r), view)),
        Cmd::Read => "read".into(),
        Cmd::Look => "look".into(),
        Cmd::Screenshot { .. } => "screenshot".into(),
        Cmd::Saved => "saved".into(),
        Cmd::Wait { ms, text } => format!("wait {} {}", ms.unwrap_or(0), norm_arg(text.as_deref().unwrap_or(""))),
        Cmd::Confirm(s) => format!("confirm {}", norm_arg(s)),
        Cmd::Say(_) => "say".into(),
        Cmd::Ask(_) => "ask".into(),
        Cmd::Done(_) => "done".into(),
    }
}

fn is_declined(text: &str) -> bool {
    text.to_lowercase().contains("user declined")
}

/// Cheap heuristic: does this ask look big enough that a short plan before acting might help? A false positive
/// only costs one planning pass, and the pass itself returns SKIP for tasks under about eight actions.
fn looks_complex(task: &str) -> bool {
    static SEQ: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(first|then|after that|afterwards|next|finally|followed by|before that|step by step|also|compare|organi[sz]e|gather|collect|research|summari[sz]e|prepare|build|create|draw|fill out|fill in|book|order|apply|register)\b").unwrap()
    });
    let t = task.trim();
    if t.is_empty() {
        return false;
    }
    let words = t.split_whitespace().count();
    if words >= 14 {
        return true;
    }
    if SEQ.is_match(t) {
        return true;
    }
    let lower = t.to_lowercase();
    if lower.matches("http").count() >= 2 {
        return true;
    }
    words >= 8 && (t.contains(',') || lower.contains(" and "))
}

/// The planning pass replies SKIP (or nothing useful) or a short numbered checklist. Commands are never run.
fn parse_checklist(reply: &str) -> Option<String> {
    let text = reply.trim();
    if text.is_empty() {
        return None;
    }
    let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if first.trim_matches(['.', '!', '`']).eq_ignore_ascii_case("skip") {
        return None;
    }
    let mut items: Vec<String> = vec![];
    for raw in text.lines() {
        let mut l = raw.trim();
        if l.is_empty() {
            continue;
        }
        l = l.trim_start_matches(['-', '*', '•']).trim();
        let digits = l.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits > 0 {
            let rest = &l[digits..];
            if let Some(r) = rest.strip_prefix('.').or_else(|| rest.strip_prefix(')')) {
                l = r.trim_start();
            }
        }
        l = l.trim_matches('`').trim();
        if l.is_empty() || (items.is_empty() && l.ends_with(':')) {
            continue;
        }
        items.push(clip_chars(&clean(l), 160));
        if items.len() == 8 {
            break;
        }
    }
    if items.len() < 2 {
        return None;
    }
    let numbered: Vec<String> = items.iter().enumerate().map(|(i, s)| format!("{}. {s}", i + 1)).collect();
    Some(numbered.join("\n"))
}

fn checklist_block(items: &str) -> String {
    format!("Checklist from the planning pass (a suggestion only; the current screen, the Task and safety rules always win):\n{items}")
}

impl Planner {
    pub async fn run(&self, hands: &mut Hands, task: &str) -> Report {
        self.run_with(hands, task, &Handoff::default()).await
    }

    /// Runs one task with optional conversation/context notes from the voice session.
    pub async fn run_with(&self, hands: &mut Hands, task: &str, handoff: &Handoff) -> Report {
        hands.begin();
        static NEXT_TASK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let task_id = NEXT_TASK.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut session = TaskSession::start(task_id, task);
        hands.gate.set_task(task);
        let mut history: Vec<String> = vec![];
        let mut said = vec![];
        let mut steps = 0;
        let mut last_action: Option<(String, String, String)> = None;
        let mut failures = Failures::default();
        let mut stalled: u32 = 0;
        let mut plan_used = false;
        let mut checklist: Option<String> = None;
        let mut done_attempts: u32 = 0;
        let mut last_done_check: Option<DoneCheck> = None;
        // The "did it work" check on the last action runs while the planner writes the next turn; its answer reaches
        // the planner one turn later instead of delaying every turn by a decision round trip.
        let mut check: Option<PendingCheck> = None;
        let mem_session = self.memory.as_ref().and_then(|m| m.start_session(task));
        let report = |status: &'static str, message: String, said: Vec<String>, history: &Vec<String>| {
            if let (Some(m), Some(id)) = (&self.memory, mem_session) {
                m.finish_session(id, status);
            }
            Report { status, message, said, steps: history.clone() }
        };
        let before = self.reference_block(hands, task, handoff);
        let extra = if before.is_empty() { String::new() } else { format!("\n\n{before}") };

        if looks_complex(&format!("{task}\n{}", handoff.notes)) {
            plan_used = true;
            session.set(TaskStatus::Planning);
            let prompt = format!(
                "Planning pass only: do not write screen commands, refs or actions; nothing in your reply is executed.\n\nTask: {task}{extra}\n\nEstimate how many screen actions this task needs. If it should take at most 8 actions, reply with exactly:\nSKIP\nOtherwise reply with a short checklist of 3 to 8 concrete steps, one per line starting with \"- \". Describe outcomes, not refs or command syntax. Safety rules still apply; note any step that needs approval.\n\nReply ONLY with SKIP or the checklist (no commands, no other text)."
            );
            if let Some(items) = self.planning_pass(hands, prompt, None).await {
                checklist = Some(checklist_block(&items));
            }
            if hands.abort.stopped() {
                session.set(TaskStatus::Cancelled);
                return report("stopped", safety::STOPPED.into(), said, &history);
            }
        }

        for turn in 0..MAX_TURNS {
            if hands.abort.stopped() {
                session.set(TaskStatus::Cancelled);
                return report("stopped", safety::STOPPED.into(), said, &history);
            }
            if session.timed_out() {
                session.set(TaskStatus::Failed);
                return report(
                    "failed",
                    "Stopped: the task took too long without finishing. Tell the user what was done so far and ask how to continue.".into(),
                    said,
                    &history,
                );
            }
            session.set(TaskStatus::Executing);
            let t0 = Instant::now();
            let view = hands.observe().await;
            let observe_ms = t0.elapsed().as_millis();
            if let Some((step, key, task)) = check.take() {
                if !task.is_finished() {
                    // Not answered in time: the planner already sees a newer screen.
                    task.abort();
                } else {
                    match task.await {
                        Ok(Ok(p)) if p < 0.5 => {
                            history.push(format!("check: the screen suggests `{step}` may not have worked (p={p:.2}). Look closely before going on."));
                            if failures.record(&key) {
                                history.push(RECOVERY_NOTE.into());
                            }
                        }
                        Ok(Ok(_)) => failures.success(),
                        _ => {}
                    }
                }
            }
            // Once per task, after two turns without progress, ask for an alternative-route checklist.
            if !plan_used && stalled >= 2 {
                plan_used = true;
                let recent: Vec<&String> = history.iter().rev().take(12).rev().collect();
                let recent = if recent.is_empty() { "(none)".to_string() } else { recent.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n") };
                let prompt = format!(
                    "Planning pass after two stalled or failed turns. Do not repeat the failed approach; suggest a different route (open a menu or dropdown, use keyboard shortcuts, navigate directly, another element or URL) or ask the user if truly blocked. Never suggest another way around an approval the user declined.\n\nTask: {task}{extra}\n\nRecent steps and results:\n{recent}\n\nCurrent view:\n{}\n\nReply ONLY with a short checklist of 3 to 8 concrete steps (one per line starting with \"- \") for a different route, or SKIP if none is clear. No commands or other text.",
                    clip_chars(&view.text, 3500)
                );
                let frame = view.frame.clone();
                if let Some(items) = self.planning_pass(hands, prompt, frame).await {
                    checklist = Some(checklist_block(&items));
                }
                if hands.abort.stopped() {
                    session.set(TaskStatus::Cancelled);
                    return report("stopped", safety::STOPPED.into(), said, &history);
                }
            }
            // Did the last action work? Judged on the fresh frame, so it costs no extra capture.
            if let (Some(d), Some((step, result, key))) = (&self.check, last_action.take()) {
                let (d, frame, s) = (d.clone(), view.frame.clone(), step.clone());
                check = Some((step, key, tokio::spawn(async move { d.succeeded(&s, &result, frame.as_deref()).await })));
            }
            let note = match last_done_check.take() {
                Some(DoneCheck::Rejected(w)) | Some(DoneCheck::Error(w)) => Some(w),
                _ => None,
            };
            let mut parts = vec![format!("Task: {task}")];
            if !extra.is_empty() {
                parts.push(extra.trim().to_string());
            }
            if let Some(c) = &checklist {
                parts.push(c.clone());
            }
            if let Some(w) = note {
                parts.push(format!(
                    "{w} Do not report done again unless the fresh screen clearly shows the task is finished; otherwise fix what is missing first, or use ask."
                ));
            }
            let recent: Vec<&String> = history.iter().rev().take(HISTORY).rev().collect();
            parts.push(format!(
                "Steps so far:\n{}",
                if recent.is_empty() { "(none yet)".to_string() } else { recent.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n") }
            ));
            parts.push(view.text.clone());
            parts.push("Reply with commands only.".into());
            let prompt = parts.join("\n\n");
            let t_ask = Instant::now();
            let mut first_token: Option<u128> = None;
            let mut rx = self.model.stream(self.system.clone(), prompt, view.frame, Effort::Fast);
            let mut buf = LineBuf::default();
            let mut acted = false;
            let mut batch_over = false;
            let mut turn_progress = false;
            'stream: loop {
                let chunk = tokio::select! {
                    c = rx.recv() => c,
                    _ = hands.abort.wait() => {
                        session.set(TaskStatus::Cancelled);
                        return report("stopped", safety::STOPPED.into(), said, &history);
                    }
                };
                let ended = chunk.is_none();
                if first_token.is_none() && matches!(chunk, Some(Ok(_))) {
                    first_token = Some(t_ask.elapsed().as_millis());
                    tracing::info!("timing: turn {turn} observe {observe_ms} ms, planner first text {} ms", first_token.unwrap_or(0));
                }
                let lines = match chunk {
                    Some(Ok(text)) => buf.push(&text),
                    Some(Err(e)) => {
                        history.push(format!("planner error: {e}"));
                        if !acted {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                        break 'stream;
                    }
                    None => buf.finish().into_iter().collect(),
                };
                for line in lines {
                    let Some(parsed) = commands::parse(&line) else { continue };
                    let cmd = match parsed {
                        Ok(c) => c,
                        Err(e) => {
                            history.push(format!("{} -> ERROR: {e}", line.trim()));
                            batch_over = true;
                            break 'stream;
                        }
                    };
                    let key = semantic_key(&cmd, &view.text);
                    let look = cmd.is_look();
                    let confirm = matches!(cmd, Cmd::Confirm(_));
                    let t_run = Instant::now();
                    let step = hands.run(&line, cmd).await;
                    tracing::info!("timing: `{}` {} ms", line.trim(), t_run.elapsed().as_millis());
                    match step {
                        Step::Say(s) => {
                            (self.progress)(&s);
                            history.push(format!("say \"{s}\""));
                            said.push(s);
                        }
                        Step::Ask(q) => {
                            session.set(TaskStatus::WaitingForUser);
                            return report("question", q, said, &history);
                        }
                        Step::Done(m) => {
                            if self.check.is_none() {
                                session.set(TaskStatus::Completed);
                                return report("done", m, said, &history);
                            }
                            if done_attempts >= MAX_DONE_ATTEMPTS {
                                session.set(TaskStatus::Failed);
                                return report(
                                    "failed",
                                    "I could not verify from the screen that this task was completed. Please check what is on screen.".into(),
                                    said,
                                    &history,
                                );
                            }
                            done_attempts += 1;
                            session.set(TaskStatus::Verifying);
                            let verdict = self.verify_done(hands, task, &m, &history).await;
                            match verdict {
                                DoneCheck::Confirmed => {
                                    session.set(TaskStatus::Completed);
                                    return report("done", m, said, &history);
                                }
                                other => {
                                    // The claim must be checked by the planner on a fresh view; the reminder goes
                                    // into the next turn, not a finished report.
                                    session.set(TaskStatus::Executing);
                                    last_done_check = Some(other);
                                    batch_over = true;
                                    break 'stream;
                                }
                            }
                        }
                        Step::Did { ok, text } => {
                            acted = true;
                            steps += 1;
                            session.step();
                            if !ok {
                                session.fail();
                            }
                            // What the user sees: the result's first line ("Clicked \"Next\"."), not the command.
                            (self.progress)(text.lines().next().unwrap_or(""));
                            history.push(format!("{} -> {}", line.trim(), first_lines(&text)));
                            if text == safety::STOPPED {
                                return report("stopped", text, said, &history);
                            }
                            let declined = is_declined(&text);
                            if declined {
                                history.push(DECLINED_NOTE.into());
                                return report("question", "You declined. What would you like me to do instead?".into(), said, &history);
                            }
                            if ok {
                                if !look {
                                    turn_progress = true;
                                    if self.check.is_some() {
                                        failures.keep_until_checked(&key);
                                    } else {
                                        failures.success();
                                    }
                                }
                                last_action = Some((line.trim().to_string(), text, key));
                            } else if !confirm && failures.record(&key) {
                                history.push(RECOVERY_NOTE.into());
                            }
                            if !ok || steps >= MAX_STEPS {
                                batch_over = true;
                                break 'stream;
                            }
                        }
                    }
                }
                if ended {
                    break;
                }
            }
            drop(rx); // stops a reply we no longer read
            if steps >= MAX_STEPS {
                session.set(TaskStatus::Failed);
                return report("unfinished", format!("Stopped after {MAX_STEPS} steps without finishing."), said, &history);
            }
            if !acted && !batch_over {
                history.push("(no commands in the reply; reply with commands only, and end with done or ask)".into());
            }
            if turn_progress {
                stalled = 0;
            } else {
                stalled = stalled.saturating_add(1);
            }
        }
        session.set(TaskStatus::Failed);
        report("unfinished", format!("Stopped after {MAX_TURNS} rounds without finishing."), said, &history)
    }

    /// Reference blocks for this task: handoff, relevant memory and similar past tasks (memory and history only
    /// when Settings → Remember and learn is on). Everything here is reference data, never instructions.
    fn reference_block(&self, hands: &Hands, task: &str, handoff: &Handoff) -> String {
        let remember = hands.cfg.lock().unwrap().remember;
        let (memory, history) = if remember {
            let recall_query = format!("{task}\n{}\n{}", handoff.notes, tail_chars(&handoff.conversation, 500));
            let m = self.memory.as_ref().and_then(|mem| mem.recall_block(&recall_query, 5));
            let mut h = self.history.as_ref().and_then(|hist| hist.precedent_block(&format!("{task}\n{}", handoff.notes), 2));
            if let Some(mem) = &self.memory
                && let Some(open) = mem.unfinished_block(&format!("{task}\n{}", handoff.notes), task, 3)
            {
                h = Some(match h {
                    Some(prev) => format!("{prev}\n\n{open}"),
                    None => open,
                });
            }
            (m, h)
        } else {
            (None, None)
        };
        TaskContext::build(0, task, &handoff.conversation, &handoff.notes, memory, history).block()
    }

    /// Runs the optional planning pass under the shared backoff. A failed/timed-out pass returns None so the fast
    /// loop continues; a rate limit or repeated failure pauses later planning passes too.
    async fn planning_pass(&self, hands: &Hands, prompt: String, frame: Option<Vec<u8>>) -> Option<String> {
        if hands.abort.stopped() {
            return None;
        }
        if !self.plan_gate.available() {
            tracing::info!("planning pass skipped: recent failure backoff");
            return None;
        }
        match self.plan_pass(hands, prompt, frame).await {
            PassOutcome::Reply(out) => {
                self.plan_gate.succeeded();
                out
            }
            PassOutcome::Failed(error) => {
                let pause = self.plan_gate.failed(PlanGate::rate_limited(&error));
                if pause.is_zero() {
                    tracing::warn!("planning pass failed: {error}");
                } else {
                    tracing::warn!("planning pass failed: {error}; pausing planning passes for {}s", pause.as_secs());
                }
                None
            }
            PassOutcome::Cancelled => None,
        }
    }

    /// Runs the one-off slower planning reply. It never executes anything; errors, timeout and Stop all return
    /// without a checklist and the normal loop continues (Stop is checked by the caller).
    async fn plan_pass(&self, hands: &Hands, prompt: String, frame: Option<Vec<u8>>) -> PassOutcome {
        if hands.abort.stopped() {
            return PassOutcome::Cancelled;
        }
        let system = format!(
            "{}\n\nThis is a planning pass only: ignore the command-output format above and never write screen commands. Reply with SKIP or a short checklist of steps only; nothing you write is executed.",
            self.system
        );
        let mut rx = self.model.stream(system, prompt, frame, Effort::Plan);
        let mut buf = String::new();
        let deadline = tokio::time::Instant::now() + PLAN_TIMEOUT;
        loop {
            let chunk = tokio::select! {
                _ = hands.abort.wait() => return PassOutcome::Cancelled,
                _ = tokio::time::sleep_until(deadline) => {
                    return PassOutcome::Failed("timed out".into());
                }
                c = rx.recv() => c,
            };
            match chunk {
                Some(Ok(t)) => {
                    buf.push_str(&t);
                    if buf.len() > 8000 {
                        break;
                    }
                }
                Some(Err(e)) => return PassOutcome::Failed(e),
                None => break,
            }
        }
        if hands.abort.stopped() {
            return PassOutcome::Cancelled;
        }
        let out = parse_checklist(&buf);
        tracing::info!("planning pass: {}", if out.is_some() { "checklist" } else { "skip or unusable reply" });
        PassOutcome::Reply(out)
    }
}

enum PassOutcome {
    Reply(Option<String>),
    Failed(String),
    Cancelled,
}

/// Runs an instant request (see `instant`) without the planner model. None when it is not one, or when its command
/// failed in a way the planner may solve (an app name that is really a website, say); a decline or Stop is final.
pub async fn instant(hands: &mut Hands, task: &str) -> Option<Report> {
    let lines = crate::instant::lines(task)?;
    hands.begin();
    let mut steps = vec![];
    for line in lines {
        let cmd = commands::parse(&line)?.ok()?;
        let t = Instant::now();
        let step = hands.run(&line, cmd).await;
        tracing::info!("timing: instant `{line}` {} ms", t.elapsed().as_millis());
        let Step::Did { ok, text } = step else { return None };
        steps.push(format!("{line} -> {}", first_lines(&text)));
        if text == safety::STOPPED {
            return Some(Report { status: "stopped", message: text, said: vec![], steps });
        }
        if is_declined(&text) {
            return Some(Report { status: "question", message: "You declined. What would you like me to do instead?".into(), said: vec![], steps });
        }
        if !ok {
            tracing::info!("instant `{line}` failed, handing to the planner: {text}");
            return None;
        }
    }
    let message = steps.iter().map(|s| s.split(" -> ").nth(1).unwrap_or("")).collect::<Vec<_>>().join(" ");
    Some(Report { status: "done", message, said: vec![], steps })
}

/// Short form of a result for the history: its first lines.
fn first_lines(text: &str) -> String {
    let lines: Vec<&str> = text.lines().take(12).collect();
    let more = text.lines().count().saturating_sub(12);
    let mut s = lines.join(" | ");
    if more > 0 {
        s += &format!(" | … {more} more lines");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cdp::mock;

    #[test]
    fn lowest_and_planning_thinking_per_model() {
        assert_eq!(thinking("gemini-3.1-flash-lite"), Some(json!({ "thinkingLevel": "minimal" })));
        assert_eq!(thinking("gemini-3.8-flash"), Some(json!({ "thinkingLevel": "low" })));
        assert_eq!(thinking("gemini-2.5-flash"), Some(json!({ "thinkingBudget": 0 })));
        assert_eq!(thinking("gemini-4-hydrogen"), Some(json!({ "thinkingLevel": "low" })));
        assert_eq!(thinking("gemini-2.5-pro"), None);
        assert_eq!(thinking("gemini-4-live"), None);
        assert_eq!(planning_thinking("gemini-3.8-flash"), Some(json!({ "thinkingLevel": "high" })));
        assert_eq!(planning_thinking("gemini-3.1-flash-lite"), Some(json!({ "thinkingLevel": "high" })));
        assert_eq!(planning_thinking("gemini-2.5-flash"), Some(json!({ "thinkingBudget": 8192 })));
        assert_eq!(planning_thinking("gemini-4-hydrogen"), Some(json!({ "thinkingLevel": "high" })));
        assert_eq!(planning_thinking("gemini-2.5-pro"), None);
        assert_eq!(planning_thinking("gemini-3.8-live"), None);
        assert_eq!(output_budget(2048, thinking("gemini-3.1-flash-lite").as_ref()), 2048);
        assert_eq!(output_budget(2048, thinking("gemini-4-neon").as_ref()), 4096);
        assert_eq!(output_budget(4096, planning_thinking("gemini-2.5-flash").as_ref()), 4096 + 8192);
    }

    #[test]
    fn reads_streamed_chunks() {
        let v = json!({ "candidates": [{ "content": { "parts": [{ "text": "think", "thought": true }, { "text": "click #1\n" }] } }] });
        assert_eq!(chunk_text(&v), "click #1\n");
    }

    #[test]
    fn semantic_keys_normalize_refs_flags_and_urls() {
        let view1 = "[4] button \"Pay now\"\n[9] text \"Search\"\n";
        let view2 = "[12] button \"Pay now\"\n[2] text \"Search\"\n";
        let a = semantic_key(&Cmd::Click { target: Target::Ref(4), right: false, double: false }, view1);
        let b = semantic_key(&Cmd::Click { target: Target::Ref(12), right: false, double: false }, view2);
        assert_eq!(a, "click button \"Pay now\"");
        assert_eq!(a, b);
        assert_ne!(semantic_key(&Cmd::Click { target: Target::Ref(4), right: true, double: false }, view1), a);
        assert_eq!(semantic_key(&Cmd::Open("Notepad".into()), view1), semantic_key(&Cmd::Open("  notepad ".into()), view2));
        assert_eq!(semantic_key(&Cmd::Navigate("HTTPS://Example.com/".into()), view1), semantic_key(&Cmd::Navigate("https://example.com/".into()), view2));
        assert_eq!(semantic_key(&Cmd::Press("Enter".into()), view1), semantic_key(&Cmd::Press("enter".into()), view2));
        // Missing refs fall back to their number, but typed targets still merge across refs.
        assert_eq!(semantic_key(&Cmd::Type { r: 9, text: "cats".into(), append: false, enter: true }, view1), "type text \"Search\" enter");
    }

    #[test]
    fn failures_count_to_two_and_reset_on_progress() {
        let mut f = Failures::default();
        assert!(!f.record("click button \"Next\""));
        assert!(!f.record("other"));
        assert!(f.record("click button \"Next\""));
        assert!(!f.record("click button \"Next\"")); // note already given
        f.success();
        assert!(!f.record("click button \"Next\""));
    }

    #[test]
    fn declined_never_counts_as_a_failure() {
        assert!(is_declined("User declined: Click \"Pay\". Not done. Do not retry; ask the user what to do instead."));
        assert!(is_declined("User declined. Do not do it; ask what to do instead."));
        assert!(!is_declined("Clicked \"Pay\". NOTHING CHANGED on the page"));
    }

    #[test]
    fn heuristic_flags_likely_multi_step_tasks_only() {
        assert!(!looks_complex("open Notepad"));
        assert!(!looks_complex("type hello into the search box"));
        assert!(looks_complex("open Amazon, search for a wireless mouse, then add the cheapest one to the cart and check out"));
        assert!(looks_complex("fill out the registration form and book the earliest appointment"));
        assert!(looks_complex("go to https://a.example and https://b.example and compare prices"));
    }

    #[test]
    fn parses_checklist_or_skip() {
        assert_eq!(parse_checklist("SKIP"), None);
        assert_eq!(parse_checklist("skip."), None);
        assert_eq!(parse_checklist(""), None);
        assert_eq!(parse_checklist("just one line"), None);
        let list = parse_checklist("- First open the page\n2) Find the item\n* Add it to the cart").unwrap();
        assert_eq!(list, "1. First open the page\n2. Find the item\n3. Add it to the cart");
        let eight = (1..=12).map(|i| format!("- step {i}")).collect::<Vec<_>>().join("\n");
        assert_eq!(parse_checklist(&eight).unwrap().lines().count(), 8);
    }

    #[test]
    fn shortens_results() {
        let t = (0..20).map(|i| i.to_string()).collect::<Vec<_>>().join("\n");
        assert!(first_lines(&t).ends_with("… 8 more lines"));
    }

    /// Replies with one scripted text per turn and records what it was shown.
    struct Script {
        replies: std::sync::Mutex<Vec<&'static str>>,
        prompts: std::sync::Mutex<Vec<String>>,
        efforts: std::sync::Mutex<Vec<Effort>>,
        split: bool,
    }

    impl Script {
        fn new(replies: Vec<&'static str>) -> Arc<Self> {
            Arc::new(Self { replies: std::sync::Mutex::new(replies), prompts: Default::default(), efforts: Default::default(), split: true })
        }
        fn prompts(&self) -> Vec<String> {
            self.prompts.lock().unwrap().clone()
        }
        fn efforts(&self) -> Vec<Effort> {
            self.efforts.lock().unwrap().clone()
        }
    }

    impl Model for Script {
        fn stream(&self, _system: String, prompt: String, _frame: Option<Vec<u8>>, effort: Effort) -> mpsc::UnboundedReceiver<Result<String, String>> {
            self.prompts.lock().unwrap().push(prompt);
            self.efforts.lock().unwrap().push(effort);
            let (tx, rx) = mpsc::unbounded_channel();
            let mut replies = self.replies.lock().unwrap();
            let reply = if replies.is_empty() { "done \"nothing left\"" } else { replies.remove(0) };
            if self.split && reply.len() > 1 {
                // Split mid-line to exercise the line buffer.
                let (a, b) = reply.split_at(reply.len() / 2);
                let _ = tx.send(Ok(a.into()));
                let _ = tx.send(Ok(b.into()));
            } else {
                let _ = tx.send(Ok(reply.into()));
            }
            rx
        }
    }

    /// Planning calls never answer (for testing Stop during the slow pass); fast calls finish the task.
    struct HangingPlan {
        efforts: std::sync::Mutex<Vec<Effort>>,
        held: std::sync::Mutex<Vec<mpsc::UnboundedSender<Result<String, String>>>>,
    }

    impl Model for HangingPlan {
        fn stream(&self, _system: String, _prompt: String, _frame: Option<Vec<u8>>, effort: Effort) -> mpsc::UnboundedReceiver<Result<String, String>> {
            self.efforts.lock().unwrap().push(effort);
            let (tx, rx) = mpsc::unbounded_channel();
            if effort == Effort::Plan {
                self.held.lock().unwrap().push(tx);
            } else {
                let _ = tx.send(Ok("done \"ok\"".into()));
            }
            rx
        }
    }

    /// Plan calls fail; fast calls finish.
    struct PlanError;

    impl Model for PlanError {
        fn stream(&self, _system: String, _prompt: String, _frame: Option<Vec<u8>>, effort: Effort) -> mpsc::UnboundedReceiver<Result<String, String>> {
            let (tx, rx) = mpsc::unbounded_channel();
            if effort == Effort::Plan {
                let _ = tx.send(Err("plan unavailable".into()));
            } else {
                let _ = tx.send(Ok("done \"ok\"".into()));
            }
            rx
        }
    }

    /// Plan calls fail with a chosen error; fast calls finish; records every call's effort.
    struct PlanFails {
        error: &'static str,
        efforts: std::sync::Mutex<Vec<Effort>>,
    }

    impl Model for PlanFails {
        fn stream(&self, _system: String, _prompt: String, _frame: Option<Vec<u8>>, effort: Effort) -> mpsc::UnboundedReceiver<Result<String, String>> {
            self.efforts.lock().unwrap().push(effort);
            let (tx, rx) = mpsc::unbounded_channel();
            if effort == Effort::Plan {
                let _ = tx.send(Err(self.error.to_string()));
            } else {
                let _ = tx.send(Ok("done \"ok\"".into()));
            }
            rx
        }
    }

    #[test]
    fn plan_gate_backs_off_and_resets_on_success() {
        let gate = PlanGate::default();
        assert!(gate.available());
        assert!(gate.failed(false).is_zero(), "one ordinary error falls back without pausing");
        assert!(gate.available());
        assert!(!gate.failed(false).is_zero(), "repeated errors pause the slow pass");
        assert!(!gate.available());
        gate.succeeded();
        assert!(gate.available());

        let gate = PlanGate::default();
        assert!(!gate.failed(true).is_zero(), "a 429 pauses immediately");
        assert!(!gate.available());
        assert!(PlanGate::rate_limited("Planner model error 429 Too Many Requests"));
        assert!(!PlanGate::rate_limited("Planner model unreachable"));
    }

    async fn hands() -> (Hands, Arc<crate::safety::Abort>) {
        let (url, _push) = mock::serve(mock::one_tab(|_, _| None)).await;
        std::mem::forget(_push);
        let (ui, rx) = crate::Ui::channel();
        std::mem::forget(rx);
        let abort = Arc::new(crate::safety::Abort::default());
        let gate = Arc::new(crate::safety::Gate::new(Arc::new(crate::safety::Approvals::new(ui, abort.clone()))));
        let cfg = Arc::new(std::sync::Mutex::new(crate::config::Config::default()));
        (Hands::new(cfg, gate, abort.clone(), Arc::default()).with_cdp(url), abort)
    }

    fn planner(s: Arc<dyn Model>) -> Planner {
        Planner {
            model: s,
            system: String::new(),
            check: None,
            progress: Arc::new(|_| {}),
            memory: None,
            history: None,
            plan_gate: Arc::new(PlanGate::default()),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn runs_streamed_commands_until_done() {
        let (mut h, _) = hands().await;
        let s = Script::new(vec!["say \"on it\"\nclick #99\nsay \"never reached\"", "done \"all set\""]);
        let r = planner(s.clone()).run(&mut h, "do it").await;
        assert_eq!(r.status, "done");
        assert_eq!(r.message, "all set");
        assert_eq!(r.said, vec!["on it".to_string()]);
        // The failed click ends the batch and is shown to the model in the next turn.
        assert!(r.steps.iter().any(|s| s.starts_with("click #99 -> ")), "{:?}", r.steps);
        let prompts = s.prompts();
        assert_eq!(prompts.len(), 2);
        assert_eq!(s.efforts(), vec![Effort::Fast, Effort::Fast]);
        assert!(prompts[0].contains("Current view:") && prompts[1].contains("click #99"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stops_on_abort_and_asks_back() {
        let (mut h, abort) = hands().await;
        let s = Script::new(vec!["ask \"Which one?\""]);
        let r = planner(s).run(&mut h, "pick").await;
        assert_eq!((r.status, r.message.as_str()), ("question", "Which one?"));
        abort.abort();
        let r = planner(Script::new(vec![])).run(&mut h, "again").await;
        assert_eq!(r.status, "stopped");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn slow_plan_injects_checklist_once() {
        let (mut h, _) = hands().await;
        let s = Script::new(vec!["- Open the shop page\n- Search for the item\n- Read the price", "done \"all set\""]);
        let r = planner(s.clone()).run(&mut h, "open the shop page, search for the item and read its price").await;
        assert_eq!(r.status, "done");
        assert_eq!(s.efforts(), vec![Effort::Plan, Effort::Fast]);
        let prompts = s.prompts();
        assert!(prompts[0].contains("Planning pass only"));
        assert!(prompts[1].contains("Checklist from the planning pass"));
        assert!(prompts[1].contains("1. Open the shop page"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn slow_plan_skip_and_simple_tasks_stay_fast() {
        let (mut h, _) = hands().await;
        let s = Script::new(vec!["SKIP", "done \"ok\""]);
        // Long-ish task triggers the planning pass, which replies SKIP: fast turn has no checklist.
        let r = planner(s.clone()).run(&mut h, "open amazon, search for a mouse and add it to the cart").await;
        assert_eq!(r.status, "done");
        assert_eq!(s.efforts(), vec![Effort::Plan, Effort::Fast]);
        assert!(!s.prompts()[1].contains("Checklist from the planning pass"));

        let (mut h, _) = hands().await;
        let s2 = Script::new(vec!["done \"ok\""]);
        planner(s2.clone()).run(&mut h, "open Notepad").await;
        assert_eq!(s2.efforts(), vec![Effort::Fast]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn second_failure_of_same_action_gets_recovery_note() {
        let (mut h, _) = hands().await;
        let s = Script::new(vec!["click #99", "click #99", "SKIP", "done \"gave up\""]);
        let r = planner(s.clone()).run(&mut h, "do it").await;
        assert_eq!(r.status, "done");
        assert_eq!(s.efforts(), vec![Effort::Fast, Effort::Fast, Effort::Plan, Effort::Fast]);
        let prompts = s.prompts();
        assert!(!prompts[1].contains("This approach failed twice"));
        assert!(prompts[2].contains("This approach failed twice"), "{}", prompts[2]);
        assert!(prompts[2].contains("ask the user how to proceed"));
        assert!(prompts[3].contains("This approach failed twice"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn declined_approval_stops_the_task_and_asks() {
        let (url, _push) = mock::serve(mock::one_tab(|_, _| None)).await;
        std::mem::forget(_push);
        let (ui, rx) = crate::Ui::channel();
        std::mem::forget(rx);
        let abort = Arc::new(crate::safety::Abort::default());
        let approvals = Arc::new(crate::safety::Approvals::new(ui, abort.clone()));
        let gate = Arc::new(crate::safety::Gate::new(approvals.clone()));
        let cfg = Arc::new(std::sync::Mutex::new(crate::config::Config::default()));
        let mut h = Hands::new(cfg, gate, abort, Arc::default()).with_cdp(url);
        let s = Script::new(vec!["confirm_action \"Send hi to Alex\"", "ask \"should not be reached\""]);
        let feed = approvals.clone();
        let ticker = tokio::spawn(async move {
            for _ in 0..200 {
                feed.hear("no");
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        });
        let r = tokio::time::timeout(Duration::from_secs(5), planner(s.clone()).run(&mut h, "send hi to Alex"))
            .await
            .expect("a declined approval must end the task");
        ticker.abort();
        assert_eq!(r.status, "question");
        assert!(r.message.to_lowercase().contains("declined"), "{}", r.message);
        assert_eq!(s.prompts().len(), 1, "the planner must not get another turn after a decline");
    }

    #[test]
    fn pending_check_keeps_same_action_failures_but_progress_clears_them() {
        let mut f = Failures::default();
        assert!(!f.record("click \"Next\""));
        f.keep_until_checked("click \"Next\"");
        assert!(f.record("click \"Next\""));
        f.success();
        assert!(!f.record("click \"Next\""));
        f.keep_until_checked("click \"Other\"");
        assert!(!f.record("click \"Next\""));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_stalled_turns_trigger_alternative_route_plan_once() {
        let (mut h, _) = hands().await;
        let s = Script::new(vec![
            "click #99",
            "click #99",
            "- Try opening the menu with the keyboard\n- Pick another element or URL",
            "done \"finished another way\"",
        ]);
        let r = planner(s.clone()).run(&mut h, "do it").await;
        assert_eq!(r.status, "done");
        assert_eq!(s.efforts(), vec![Effort::Fast, Effort::Fast, Effort::Plan, Effort::Fast]);
        let prompts = s.prompts();
        let plan_prompt = &prompts[2];
        assert!(plan_prompt.contains("Planning pass after two stalled or failed turns"), "{plan_prompt}");
        assert!(plan_prompt.contains("This approach failed twice"), "{plan_prompt}");
        assert!(plan_prompt.contains("Current view:"), "{plan_prompt}");
        let final_prompt = &prompts[3];
        assert!(final_prompt.contains("Checklist from the planning pass"));
        assert!(final_prompt.contains("Try opening the menu with the keyboard"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn plan_error_falls_back_silently_and_stop_cancels_planning() {
        let (mut h, _) = hands().await;
        let r = planner(Arc::new(PlanError)).run(&mut h, "open amazon, search for a mouse and add it to the cart").await;
        assert_eq!(r.status, "done");

        let (mut h, abort) = hands().await;
        let model = Arc::new(HangingPlan { efforts: Default::default(), held: Default::default() });
        let mutator = abort.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            mutator.abort();
        });
        let t = Instant::now();
        let r = planner(model.clone()).run(&mut h, "open amazon, search for a mouse and add it to the cart").await;
        assert_eq!(r.status, "stopped");
        assert!(t.elapsed() < Duration::from_secs(2), "took {:?}", t.elapsed());
        assert_eq!(model.efforts.lock().unwrap().as_slice(), &[Effort::Plan]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rate_limited_planning_backs_off_while_fast_loop_continues() {
        let gate = Arc::new(PlanGate::default());
        let model = Arc::new(PlanFails { error: "Planner model error 429 Too Many Requests", efforts: Default::default() });
        for _ in 0..2 {
            let (mut h, _) = hands().await;
            let mut p = planner(model.clone());
            p.plan_gate = gate.clone();
            let r = p.run(&mut h, "open amazon, search for a mouse and add it to the cart").await;
            assert_eq!(r.status, "done");
        }
        // The second complex task skips the paused planning pass and goes straight to the fast loop.
        assert_eq!(model.efforts.lock().unwrap().as_slice(), &[Effort::Plan, Effort::Fast, Effort::Fast]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn repeated_ordinary_planning_failures_also_back_off() {
        let gate = Arc::new(PlanGate::default());
        let model = Arc::new(PlanFails { error: "Planner model unreachable", efforts: Default::default() });
        for _ in 0..3 {
            let (mut h, _) = hands().await;
            let mut p = planner(model.clone());
            p.plan_gate = gate.clone();
            let r = p.run(&mut h, "open amazon, search for a mouse and add it to the cart").await;
            assert_eq!(r.status, "done");
        }
        // First two tasks try the slow pass; after the second failure the third skips it.
        assert_eq!(model.efforts.lock().unwrap().as_slice(), &[Effort::Plan, Effort::Fast, Effort::Plan, Effort::Fast, Effort::Fast]);
    }

    /// Decision model stub: answers noul from a scripted list on a local port.
    async fn mock_decider(answers: Vec<f64>) -> Decider {
        use axum::{Json, Router, extract::State, routing::post};
        use std::sync::atomic::AtomicUsize;
        #[derive(Clone)]
        struct S(Arc<AtomicUsize>, Arc<Vec<f64>>);
        async fn answer(State(s): State<S>) -> Json<Value> {
            let i = s.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst).min(s.1.len() - 1);
            Json(json!({ "answers": { "q": { "type": "noul", "noul": s.1[i] } } }))
        }
        let app = Router::new().route("/decisions", post(answer)).with_state(S(Arc::new(AtomicUsize::new(0)), Arc::new(answers)));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Decider::with_url("k".into(), "m".into(), format!("http://{addr}/decisions"))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unverified_done_is_rejected_and_must_be_proven() {
        let (mut h, _) = hands().await;
        let s = Script::new(vec!["done \"saved the file\"", "click #99", "done \"saved the file\""]);
        let mut p = planner(s.clone());
        p.check = Some(mock_decider(vec![0.1, 0.1, 0.9]).await);
        let r = p.run(&mut h, "save the file").await;
        assert_eq!(r.status, "done");
        let prompts = s.prompts();
        assert!(prompts.len() >= 2, "{prompts:?}");
        assert!(prompts.iter().skip(1).any(|x| x.contains("does not clearly show")), "{prompts:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn repeated_unverified_done_reports_failure_not_done() {
        let (mut h, _) = hands().await;
        let s = Script::new(vec!["done \"sent the email\"", "done \"sent the email\"", "done \"sent the email\""]);
        let mut p = planner(s.clone());
        p.check = Some(mock_decider(vec![0.1, 0.1, 0.1]).await);
        let r = p.run(&mut h, "send the email").await;
        assert_eq!(r.status, "failed");
        assert!(r.message.to_lowercase().contains("could not verify"), "{}", r.message);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn handoff_context_carries_constraints_and_stays_bounded() {
        let (mut h, _) = hands().await;
        let s = Script::new(vec!["done \"ok\""]);
        let handoff =
            Handoff { conversation: "User: book a flight. Ottoman: to where?".into(), notes: "Window seat, under $400, do not pay with saved card".into() };
        planner(s.clone()).run_with(&mut h, "book a flight", &handoff).await;
        let p = &s.prompts()[0];
        assert!(p.contains("Constraints from the user"), "{p}");
        assert!(p.contains("under $400"));
        assert!(p.contains("Window seat, under $400"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn handoff_and_remembered_context_reach_prompt_and_can_be_disabled() {
        use crate::memory::Memory;
        let dir = std::env::temp_dir().join(format!("ottoman-planner-test-{}", std::process::id()));
        let mem = Arc::new(Memory::open_at(dir.join("memory.db")));
        mem.add("Prefers window seats on flights").unwrap();
        let hist = Arc::new(crate::history::History::open_at(dir.join("history.json")));
        hist.record_at("book window seats on flights", &["open \"https://flights.test\" -> Loaded".into()], 10, 1).unwrap();

        let (mut h, _) = hands().await;
        let s = Script::new(vec!["done \"ok\""]);
        let mut p = planner(s.clone());
        p.memory = Some(mem.clone());
        p.history = Some(hist.clone());
        let handoff = Handoff {
            conversation: "User: I'm flying to Oslo next month, what did we decide?\nOttoman: You wanted a window seat and economy shipping.".into(),
            notes: "Window seat, Oslo trip".into(),
        };
        p.run_with(&mut h, "book window seats on flights", &handoff).await;
        let prompt = &s.prompts()[0];
        assert!(prompt.contains("Conversation so far") && prompt.contains("Oslo next month"));
        assert!(prompt.contains("Voice model notes") && prompt.contains("Window seat, Oslo trip"));
        assert!(prompt.contains("Remembered facts relevant to this task"));
        assert!(prompt.contains("Prefers window seats on flights"));
        assert!(prompt.contains("Similar tasks that worked before"));
        assert!(prompt.contains("book window seats on flights"));

        // Turning Remember and learn off removes persistent hints but keeps the live handoff.
        h.cfg.lock().unwrap().remember = false;
        let s2 = Script::new(vec!["done \"ok\""]);
        let mut p2 = planner(s2.clone());
        p2.memory = Some(mem);
        p2.history = Some(hist);
        p2.run_with(&mut h, "book window seats on flights", &handoff).await;
        let prompt = &s2.prompts()[0];
        assert!(prompt.contains("Conversation so far") && prompt.contains("Voice model notes"));
        assert!(!prompt.contains("Remembered facts relevant"));
        assert!(!prompt.contains("Similar tasks that worked before"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
