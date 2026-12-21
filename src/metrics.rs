//! Per-task latency and experience metrics: where the time goes (perception, model, safety, action,
//! verification) and how the safety feels (approvals asked, interruptions, time waiting on the user).
//! One task at a time; a summary JSON line is logged when a task ends. Stage times may overlap now that
//! independent tool work pipelines around computer work, so stage sums can exceed wall time.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Perception,
    Model,
    Safety,
    Action,
    Verification,
}

impl Stage {
    fn idx(self) -> usize {
        match self {
            Stage::Perception => 0,
            Stage::Model => 1,
            Stage::Safety => 2,
            Stage::Action => 3,
            Stage::Verification => 4,
        }
    }
    pub fn name(self) -> &'static str {
        ["perception", "model", "safety", "action", "verification"][self.idx()]
    }
    /// Which stage a structured tool's wall time mostly belongs to.
    pub fn of_tool(name: &str) -> Stage {
        match name {
            "observe_workspace" | "inspect_element" | "search_workspace" | "observe_changes" => Stage::Perception,
            "verify_action" => Stage::Verification,
            "confirm_action" => Stage::Safety,
            _ => Stage::Action,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TaskMetrics {
    pub task: String,
    pub stage_ms: [u64; 5],
    pub stage_calls: [u64; 5],
    pub tool_calls: u64,
    /// Model turns that produced tool calls (one round trip each, however many calls it carried).
    pub round_trips: u64,
    pub approvals: u64,
    pub approvals_declined: u64,
    pub approval_wait_ms: u64,
    /// Approvals shown as an anchored review card at the target (vs orb/tray only).
    pub approvals_anchored: u64,
    /// Times the user interrupted or superseded running work.
    pub interruptions: u64,
    pub frames_sent: u64,
    pub frames_skipped: u64,
    /// Perception-bus batches injected into the session, events merged away by coalescing, and events
    /// dropped (channel full, overflow, or safety filter).
    pub deltas_sent: u64,
    pub deltas_coalesced: u64,
    pub deltas_dropped: u64,
    /// Tool pipelining: multi-call batches, widest batch, most calls running at once, and the estimated
    /// wall time overlap saved (sum of call durations minus batch wall time, multi-call batches only).
    pub batches: u64,
    pub max_batch_size: u64,
    pub max_parallel: u64,
    pub overlap_saved_ms: u64,
    /// Local reflex layer: built-in/macro hits, their total latency, macro suggestions surfaced,
    /// macro executions and fallbacks to the model after a macro step failed.
    pub reflex_hits: u64,
    pub reflex_latency_ms: u64,
    pub macro_suggestions: u64,
    pub macro_executions: u64,
    pub macro_fallbacks: u64,
    /// Decision-model API calls made (cache hits and the startup warm-up are not counted), so its cost is visible.
    pub decision_calls: u64,
    /// `run_steps` batches, the steps they ran, and model turns they saved (steps run beyond the first).
    pub step_batches: u64,
    pub batch_steps: u64,
    pub turns_saved: u64,
    /// "Done" claims checked against a fresh screenshot, and those rejected (not shown, or not checkable).
    pub done_checks: u64,
    pub done_rejected: u64,
    /// Spoken/written "done"-style claims while the task was not marked completed (likely wrong claims).
    pub unverified_claims: u64,
    /// Live model tokens from the server's `usageMetadata`: prompt (input, re-counted every turn) and response.
    pub tokens_in: u64,
    pub tokens_out: u64,
}

impl TaskMetrics {
    pub fn new(task: &str) -> Self {
        Self { task: crate::memory::clip_chars(task.trim(), 120), ..Default::default() }
    }
    pub fn record(&mut self, stage: Stage, d: Duration) {
        self.stage_ms[stage.idx()] += d.as_millis() as u64;
        self.stage_calls[stage.idx()] += 1;
    }
    pub fn stage(&self, s: Stage) -> u64 {
        self.stage_ms[s.idx()]
    }
    pub fn total_stage_ms(&self) -> u64 {
        self.stage_ms.iter().sum()
    }
    pub fn summary(&self, status: &str, wall: Duration) -> Value {
        let mut stages = serde_json::Map::new();
        for s in [Stage::Perception, Stage::Model, Stage::Safety, Stage::Action, Stage::Verification] {
            stages.insert(s.name().into(), json!({ "ms": self.stage(s), "calls": self.stage_calls[s.idx()] }));
        }
        json!({
            "task": self.task, "status": status, "wall_ms": wall.as_millis() as u64,
            "stages": stages, "tool_calls": self.tool_calls, "round_trips": self.round_trips,
            "approvals": self.approvals, "approvals_declined": self.approvals_declined,
            "approval_wait_ms": self.approval_wait_ms, "approvals_anchored": self.approvals_anchored, "interruptions": self.interruptions,
            "frames_sent": self.frames_sent, "frames_skipped": self.frames_skipped,
            "deltas_sent": self.deltas_sent, "deltas_coalesced": self.deltas_coalesced, "deltas_dropped": self.deltas_dropped,
            "batches": self.batches, "max_batch_size": self.max_batch_size,
            "max_parallel": self.max_parallel, "overlap_saved_ms": self.overlap_saved_ms,
            "reflex_hits": self.reflex_hits, "reflex_latency_ms": self.reflex_latency_ms,
            "macro_suggestions": self.macro_suggestions, "macro_executions": self.macro_executions,
            "macro_fallbacks": self.macro_fallbacks,
            "decision_calls": self.decision_calls, "step_batches": self.step_batches, "batch_steps": self.batch_steps,
            "turns_saved": self.turns_saved, "done_checks": self.done_checks, "done_rejected": self.done_rejected,
            "unverified_claims": self.unverified_claims, "tokens_in": self.tokens_in, "tokens_out": self.tokens_out,
        })
    }
}

struct Current {
    m: TaskMetrics,
    started: Instant,
}

static CURRENT: Mutex<Option<Current>> = Mutex::new(None);
/// Summaries of finished tasks, kept only after `keep_finished` (the benchmark reads them; the app never does).
static FINISHED: Mutex<Option<Vec<Value>>> = Mutex::new(None);

/// Starts keeping finished-task summaries for `take_finished`.
pub fn keep_finished() {
    if let Ok(mut f) = FINISHED.lock() {
        f.get_or_insert_with(Vec::new);
    }
}

/// The summaries of tasks finished since the last call (empty unless `keep_finished` was called).
pub fn take_finished() -> Vec<Value> {
    FINISHED.lock().ok().and_then(|mut f| f.as_mut().map(std::mem::take)).unwrap_or_default()
}

fn with(f: impl FnOnce(&mut TaskMetrics)) {
    if let Ok(mut g) = CURRENT.lock()
        && let Some(c) = g.as_mut()
    {
        f(&mut c.m);
    }
}

/// Starts metrics for a task, logging the previous task's summary if it never finished cleanly.
pub fn begin(task: &str) {
    finish("superseded");
    if let Ok(mut g) = CURRENT.lock() {
        *g = Some(Current { m: TaskMetrics::new(task), started: Instant::now() });
    }
}

/// The running task's summary so far, without ending it (the benchmark watches it to tell when a task went quiet).
pub fn peek() -> Option<Value> {
    CURRENT.lock().ok()?.as_ref().map(|c| c.m.summary("running", c.started.elapsed()))
}

/// Ends the current task (if any) and logs its summary as one `timing: task {...}` JSON line.
pub fn finish(status: &str) {
    let cur = CURRENT.lock().ok().and_then(|mut g| g.take());
    if let Some(c) = cur
        && (c.m.tool_calls > 0 || c.m.approvals > 0 || c.m.deltas_sent > 0 || c.m.reflex_hits > 0)
    {
        let summary = c.m.summary(status, c.started.elapsed());
        tracing::info!("timing: task {summary}");
        if let Ok(mut f) = FINISHED.lock()
            && let Some(f) = f.as_mut()
        {
            f.push(summary);
        }
    }
}

pub fn record(stage: Stage, d: Duration) {
    with(|m| m.record(stage, d));
}
pub fn tool_call() {
    with(|m| m.tool_calls += 1);
}
pub fn round_trip() {
    with(|m| m.round_trips += 1);
}
pub fn approval(wait: Duration, approved: bool, anchored: bool) {
    with(|m| {
        m.approvals += 1;
        m.approvals_anchored += u64::from(anchored);
        m.approvals_declined += u64::from(!approved);
        m.approval_wait_ms += wait.as_millis() as u64;
    });
}
pub fn interruption() {
    with(|m| m.interruptions += 1);
}
pub fn perception(sent: u64, coalesced: u64, dropped: u64) {
    with(|m| {
        m.deltas_sent += sent;
        m.deltas_coalesced += coalesced;
        m.deltas_dropped += dropped;
    });
}
/// One finished tool-call batch: its size, the scheduler's peak parallelism, and overlap saved.
pub fn batch(size: u64, peak_parallel: u64, overlap_saved: Duration) {
    with(|m| {
        m.batches += u64::from(size > 1);
        m.max_batch_size = m.max_batch_size.max(size);
        m.max_parallel = m.max_parallel.max(peak_parallel);
        m.overlap_saved_ms += overlap_saved.as_millis() as u64;
    });
}
pub fn reflex(latency: Duration) {
    with(|m| {
        m.reflex_hits += 1;
        m.reflex_latency_ms += latency.as_millis() as u64;
    });
}
pub fn macro_suggested(n: u64) {
    with(|m| m.macro_suggestions += n);
}
pub fn macro_executed(fell_back: bool) {
    with(|m| {
        m.macro_executions += 1;
        m.macro_fallbacks += u64::from(fell_back);
    });
}
pub fn decision_call() {
    with(|m| m.decision_calls += 1);
}
/// One `run_steps` batch that ran `steps` steps.
pub fn step_batch(steps: u64) {
    with(|m| {
        m.step_batches += 1;
        m.batch_steps += steps;
        m.turns_saved += steps.saturating_sub(1);
    });
}
pub fn done_check(rejected: bool) {
    with(|m| {
        m.done_checks += 1;
        m.done_rejected += u64::from(rejected);
    });
}
/// Token counts from one Live `usageMetadata`.
pub fn tokens(prompt: u64, response: u64) {
    with(|m| {
        m.tokens_in += prompt;
        m.tokens_out += response;
    });
}
pub fn unverified_claim() {
    with(|m| m.unverified_claims += 1);
}
pub fn frames(sent: u64, skipped: u64) {
    with(|m| {
        m.frames_sent += sent;
        m.frames_skipped += skipped;
    });
}

/// One benchmark result row; `stages` is [perception, model, safety, action, verification] ms.
#[derive(Clone, Debug, PartialEq)]
pub struct BenchRow {
    pub task: String,
    pub success: bool,
    pub total_ms: u64,
    pub stages: [u64; 5],
    pub round_trips: u64,
    pub approvals: u64,
    pub note: String,
}

pub fn format_table(rows: &[BenchRow]) -> String {
    let mut out = String::from("task | ok | total_ms | percept | model | safety | action | verify | trips | asks | note\n");
    for r in rows {
        out += &format!(
            "{} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {}\n",
            r.task,
            if r.success { "yes" } else { "NO" },
            r.total_ms,
            r.stages[0],
            r.stages[1],
            r.stages[2],
            r.stages[3],
            r.stages[4],
            r.round_trips,
            r.approvals,
            r.note
        );
    }
    let ok = rows.iter().filter(|r| r.success).count();
    let mean = if rows.is_empty() { 0 } else { rows.iter().map(|r| r.total_ms).sum::<u64>() / rows.len() as u64 };
    out += &format!("{ok}/{} succeeded, mean total {mean} ms, {} approvals total\n", rows.len(), rows.iter().map(|r| r.approvals).sum::<u64>());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregates_stages_and_experience() {
        let mut m = TaskMetrics::new("  send the email  ");
        m.record(Stage::Perception, Duration::from_millis(120));
        m.record(Stage::Perception, Duration::from_millis(80));
        m.record(Stage::Action, Duration::from_millis(50));
        m.tool_calls = 3;
        m.round_trips = 2;
        m.approvals = 1;
        m.approval_wait_ms = 900;
        let s = m.summary("done", Duration::from_millis(2000));
        assert_eq!(m.task, "send the email");
        assert_eq!(s["stages"]["perception"], json!({ "ms": 200, "calls": 2 }));
        assert_eq!(s["stages"]["action"]["ms"], 50);
        assert_eq!(s["wall_ms"], 2000);
        assert_eq!(s["approvals"], 1);
        assert_eq!(m.total_stage_ms(), 250);
    }

    #[test]
    fn pipelining_stats_in_summary() {
        let mut m = TaskMetrics::new("batch");
        m.batches = 2;
        m.max_batch_size = 3;
        m.max_parallel = 4;
        m.overlap_saved_ms = 350;
        let s = m.summary("done", Duration::from_millis(1000));
        assert_eq!(s["batches"], 2);
        assert_eq!(s["max_batch_size"], 3);
        assert_eq!(s["max_parallel"], 4);
        assert_eq!(s["overlap_saved_ms"], 350);
    }

    #[test]
    fn step_batches_and_done_checks_in_summary() {
        let mut m = TaskMetrics::new("batch");
        m.step_batches = 1;
        m.batch_steps = 4;
        m.turns_saved = 3;
        m.decision_calls = 2;
        m.done_checks = 2;
        m.done_rejected = 1;
        let s = m.summary("done", Duration::from_millis(1000));
        assert_eq!((s["step_batches"].as_u64(), s["batch_steps"].as_u64(), s["turns_saved"].as_u64()), (Some(1), Some(4), Some(3)));
        assert_eq!((s["decision_calls"].as_u64(), s["done_checks"].as_u64(), s["done_rejected"].as_u64()), (Some(2), Some(2), Some(1)));
        assert_eq!(s["unverified_claims"], 0);
        assert_eq!((s["tokens_in"].as_u64(), s["tokens_out"].as_u64()), (Some(0), Some(0)));
    }

    #[test]
    fn tool_stages_classify() {
        assert_eq!(Stage::of_tool("observe_workspace"), Stage::Perception);
        assert_eq!(Stage::of_tool("verify_action"), Stage::Verification);
        assert_eq!(Stage::of_tool("confirm_action"), Stage::Safety);
        assert_eq!(Stage::of_tool("click_element"), Stage::Action);
    }

    #[test]
    fn table_reports_success_and_asks() {
        let rows = vec![
            BenchRow {
                task: "fill form".into(),
                success: true,
                total_ms: 1000,
                stages: [200, 0, 10, 700, 90],
                round_trips: 0,
                approvals: 1,
                note: String::new(),
            },
            BenchRow {
                task: "shop".into(),
                success: false,
                total_ms: 3000,
                stages: [500, 0, 0, 2400, 100],
                round_trips: 0,
                approvals: 0,
                note: "no log".into(),
            },
        ];
        let t = format_table(&rows);
        assert!(t.contains("fill form | yes | 1000"), "{t}");
        assert!(t.contains("1/2 succeeded, mean total 2000 ms, 1 approvals total"), "{t}");
        assert!(format_table(&[]).contains("0/0 succeeded"));
    }
}
