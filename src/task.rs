//! Task lifecycle for the single brain: a `TaskSession` tracks where a task is (understanding, planning,
//! executing, waiting, verifying, done/failed/cancelled); `TaskManager` owns task state, step/time budgets,
//! the repeated-action guard and verification evidence.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{
    history::History,
    memory::{Memory, clip_chars, now_secs},
};

/// Overall time a single task may run before it is stopped as failed.
pub const TASK_TIMEOUT: Duration = Duration::from_secs(600);
/// Bound on tool actions in one Live-driven task.
pub const MAX_TOOL_STEPS: usize = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskStatus {
    Understanding,
    Observing,
    Planning,
    Executing,
    WaitingForUser,
    Verifying,
    Completed,
    Failed,
    Cancelled,
}

impl TaskStatus {
    /// Report status string expected by the Live model and history recording.
    pub fn report_status(self) -> &'static str {
        match self {
            TaskStatus::Completed => "done",
            TaskStatus::WaitingForUser => "question",
            TaskStatus::Failed => "failed",
            TaskStatus::Cancelled => "stopped",
            TaskStatus::Understanding | TaskStatus::Observing | TaskStatus::Planning | TaskStatus::Executing | TaskStatus::Verifying => "unfinished",
        }
    }

    /// Name used by Live task tools.
    pub fn name(self) -> &'static str {
        match self {
            TaskStatus::Understanding => "understanding",
            TaskStatus::Observing => "observing",
            TaskStatus::Planning => "planning",
            TaskStatus::Executing => "executing",
            TaskStatus::WaitingForUser => "waiting_for_user",
            TaskStatus::Verifying => "verifying",
            TaskStatus::Completed => "completed",
            TaskStatus::Failed => "failed",
            TaskStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Some(match name.trim().to_lowercase().as_str() {
            "understanding" => TaskStatus::Understanding,
            "observing" => TaskStatus::Observing,
            "planning" => TaskStatus::Planning,
            "executing" => TaskStatus::Executing,
            "waiting_for_user" | "waiting" => TaskStatus::WaitingForUser,
            "verifying" => TaskStatus::Verifying,
            "completed" | "complete" | "done" => TaskStatus::Completed,
            "failed" | "error" => TaskStatus::Failed,
            "cancelled" | "canceled" | "stopped" => TaskStatus::Cancelled,
            _ => return None,
        })
    }

    pub fn terminal(self) -> bool {
        matches!(self, TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled)
    }
}

/// One run of a single user request.
pub struct TaskSession {
    pub id: u64,
    pub task: String,
    pub status: TaskStatus,
    pub started_at: Instant,
    pub started_secs: u64,
    pub steps: usize,
    pub failures: usize,
    pub transitions: Vec<TaskStatus>,
    pub objective: String,
    pub workspace_key: String,
    pub completed_steps: Vec<String>,
    pub failed_steps: Vec<String>,
    pub last_observation: String,
    pub progress_note: String,
    pub active_tool: Option<String>,
    pub approval_state: String,
    pub cancelled: bool,
    pub retry_count: usize,
    pub ended_at: Option<Instant>,
}

impl TaskSession {
    pub fn start(id: u64, task: &str) -> Self {
        let status = TaskStatus::Understanding;
        let task = clip_chars(task.trim(), 300);
        Self {
            id,
            task: task.clone(),
            status,
            started_at: Instant::now(),
            started_secs: now_secs(),
            steps: 0,
            failures: 0,
            transitions: vec![status],
            objective: task,
            workspace_key: String::new(),
            completed_steps: vec![],
            failed_steps: vec![],
            last_observation: String::new(),
            progress_note: String::new(),
            active_tool: None,
            approval_state: String::new(),
            cancelled: false,
            retry_count: 0,
            ended_at: None,
        }
    }

    /// Moves to `next`; a terminal state cannot be left.
    pub fn set(&mut self, next: TaskStatus) {
        if self.status.terminal() || self.status == next {
            return;
        }
        self.status = next;
        self.transitions.push(next);
    }

    pub fn step(&mut self) {
        self.steps += 1;
    }

    pub fn fail(&mut self) {
        self.failures += 1;
    }

    /// True once the whole task has run past `TASK_TIMEOUT`.
    pub fn timed_out(&self) -> bool {
        self.started_at.elapsed() >= TASK_TIMEOUT
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.ended_at.unwrap_or_else(Instant::now).duration_since(self.started_at).as_millis() as u64
    }
}

/// Why a tool action is refused by the runtime task limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskLimit {
    Finished,
    Cancelled,
    TimedOut,
    StepLimit,
    RepeatedAction,
}

impl TaskLimit {
    pub fn code(self) -> &'static str {
        match self {
            TaskLimit::Finished => "TASK_FINISHED",
            TaskLimit::Cancelled => "TASK_CANCELLED",
            TaskLimit::TimedOut => "TASK_TIMEOUT",
            TaskLimit::StepLimit => "STEP_LIMIT",
            TaskLimit::RepeatedAction => "REPEATED_ACTION",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            TaskLimit::Finished => "This task has already ended. Wait for a new user instruction before acting.",
            TaskLimit::Cancelled => "This task was cancelled. Wait for a new user instruction before acting.",
            TaskLimit::TimedOut => "This task took too long and was stopped. Tell the user what was done so far and ask how to continue.",
            TaskLimit::StepLimit => "This task reached the action limit without finishing. Tell the user what was done so far and ask how to continue.",
            TaskLimit::RepeatedAction => {
                "This exact action already failed or changed nothing twice. Do not repeat it; observe the workspace and try a different approach or ask the user."
            }
        }
    }
}

/// Authoritative task state shared by the Live session and structured tools. Persistence to memory/history is
/// best-effort and only records completed tasks with evidence.
pub struct TaskManager {
    next_id: u64,
    session: Option<TaskSession>,
    attempts: HashMap<String, u8>,
    last_verified: Option<bool>,
    observed_after_action: bool,
    last_action_ok: bool,
    memory: Option<Arc<Memory>>,
    history: Option<Arc<History>>,
    memory_session: Option<i64>,
    remember: bool,
}

impl Default for TaskManager {
    fn default() -> Self {
        Self::new(None, None)
    }
}

impl TaskManager {
    pub fn new(memory: Option<Arc<Memory>>, history: Option<Arc<History>>) -> Self {
        Self {
            next_id: 1,
            session: None,
            attempts: HashMap::new(),
            last_verified: None,
            observed_after_action: false,
            last_action_ok: false,
            memory,
            history,
            memory_session: None,
            remember: false,
        }
    }

    /// Starts a new task, superseding any unfinished previous one.
    pub fn begin(&mut self, task: &str, remember: bool) {
        if let Some(s) = &mut self.session
            && !s.status.terminal()
        {
            s.cancelled = true;
            s.set(TaskStatus::Cancelled);
            s.ended_at = Some(Instant::now());
        }
        self.finish_persisted("stopped");
        let id = self.next_id;
        self.next_id += 1;
        let task = if task.trim().is_empty() { "computer task" } else { task };
        self.session = Some(TaskSession::start(id, task));
        self.attempts.clear();
        self.last_verified = None;
        self.observed_after_action = false;
        self.last_action_ok = false;
        self.remember = remember;
        self.memory_session = if remember { self.memory.as_ref().and_then(|m| m.start_session(task)) } else { None };
    }

    fn ensure(&mut self) {
        if self.session.is_none() {
            self.begin("computer task", self.remember);
        }
    }

    pub fn cancel(&mut self) {
        if let Some(s) = &mut self.session {
            s.cancelled = true;
            s.set(TaskStatus::Cancelled);
            s.ended_at = Some(Instant::now());
        }
        self.finish_persisted("stopped");
    }

    pub fn clear(&mut self) {
        self.finish_persisted("stopped");
        self.session = None;
        self.attempts.clear();
        self.last_verified = None;
        self.observed_after_action = false;
        self.last_action_ok = false;
        self.memory_session = None;
    }

    fn finish_persisted(&mut self, status: &str) {
        if let Some(id) = self.memory_session.take()
            && let Some(m) = &self.memory
        {
            m.finish_session(id, status);
        }
    }

    fn finish(&mut self, status: TaskStatus) {
        let report = status.report_status();
        if let Some(s) = &mut self.session {
            s.set(status);
            if s.ended_at.is_none() {
                s.ended_at = Some(Instant::now());
            }
        }
        self.finish_persisted(report);
        crate::metrics::finish(report);
        if status == TaskStatus::Completed
            && self.remember
            && let Some(h) = &self.history
            && let Some(s) = &self.session
            && !s.completed_steps.is_empty()
        {
            let _ = h.record(&s.task, &s.completed_steps, s.elapsed_ms());
        }
    }

    pub fn current_id(&self) -> Option<u64> {
        self.session.as_ref().map(|s| s.id)
    }

    pub fn is_active(&self) -> bool {
        self.session.as_ref().is_some_and(|s| !s.status.terminal())
    }

    pub fn task_text(&self) -> String {
        self.session.as_ref().map(|s| if s.objective.is_empty() { s.task.clone() } else { s.objective.clone() }).unwrap_or_default()
    }

    pub fn recent_steps(&self, n: usize) -> String {
        let Some(s) = &self.session else { return String::new() };
        let mut steps = s.completed_steps.clone();
        steps.extend(s.failed_steps.iter().cloned());
        let recent: Vec<String> = steps.into_iter().rev().take(n).rev().collect();
        if recent.is_empty() { "(none yet)".into() } else { recent.join("\n") }
    }

    /// Honest progress for the orb panel: the last few finished steps (shortened) and the current note/tool.
    /// No percentages — only what actually happened. Step summaries can carry typed text, so they are clipped
    /// hard and the panel is capture-excluded; the full text never leaves this machine's screen.
    pub fn progress_snapshot(&self) -> (Vec<String>, Option<String>) {
        let Some(s) = &self.session else { return (Vec::new(), None) };
        if s.status.terminal() {
            return (Vec::new(), None);
        }
        let done: Vec<String> =
            s.completed_steps.iter().rev().take(3).rev().map(|step| clip_chars(step.split(" -> ").next().unwrap_or(step).trim(), 64)).collect();
        let current = if !s.progress_note.is_empty() { Some(clip_chars(&s.progress_note, 80)) } else { s.active_tool.clone() };
        (done, current)
    }

    pub fn note_observation(&mut self, workspace_key: &str, summary: &str) {
        if let Some(s) = &mut self.session {
            if s.status.terminal() {
                return;
            }
            s.workspace_key = workspace_key.to_string();
            s.last_observation = clip_chars(&summary.trim().replace('\n', " "), 300);
            if s.status == TaskStatus::Understanding || s.status == TaskStatus::Executing {
                s.set(TaskStatus::Observing);
            }
            let has_steps = s.steps > 0;
            self.observed_after_action = has_steps;
        }
    }

    pub fn note_tool(&mut self, name: &str) {
        if let Some(s) = &mut self.session {
            s.active_tool = Some(name.to_string());
        }
    }

    pub fn check_allowed(&mut self, signature: &str) -> Result<(), TaskLimit> {
        self.ensure();
        let Some(s) = &self.session else { return Ok(()) };
        let limit = if s.status == TaskStatus::Cancelled || s.cancelled {
            Some(TaskLimit::Cancelled)
        } else if s.status.terminal() {
            Some(TaskLimit::Finished)
        } else if s.timed_out() {
            Some(TaskLimit::TimedOut)
        } else if s.steps >= MAX_TOOL_STEPS {
            Some(TaskLimit::StepLimit)
        } else if self.attempts.get(signature).copied().unwrap_or(0) >= 2 {
            Some(TaskLimit::RepeatedAction)
        } else {
            None
        };
        if let Some(limit) = limit {
            if matches!(limit, TaskLimit::TimedOut | TaskLimit::StepLimit) {
                self.finish(TaskStatus::Failed);
            }
            return Err(limit);
        }
        Ok(())
    }

    pub fn record_action(&mut self, signature: &str, label: &str, ok: bool, workspace_changed: bool, result: &str) {
        self.ensure();
        let Some(s) = &mut self.session else { return };
        s.active_tool = None;
        s.steps += 1;
        s.retry_count = self.attempts.get(signature).copied().unwrap_or(0) as usize;
        let summary = clip_chars(&format!("{label} -> {}", result.lines().next().unwrap_or("")), 200);
        if ok {
            s.completed_steps.push(summary);
            if s.completed_steps.len() > 40 {
                let drop = s.completed_steps.len() - 40;
                s.completed_steps.drain(..drop);
            }
            if workspace_changed {
                self.attempts.clear();
                s.set(TaskStatus::Executing);
            } else if signature.starts_with("press ") {
                // Legitimate repeated navigation presses (Tab, Tab, ArrowDown) are not fruitless
                // retries even when the page signature does not change.
                s.set(TaskStatus::Executing);
            } else {
                *self.attempts.entry(signature.to_string()).or_default() += 1;
            }
        } else {
            s.failures += 1;
            s.failed_steps.push(summary);
            if s.failed_steps.len() > 20 {
                let drop = s.failed_steps.len() - 20;
                s.failed_steps.drain(..drop);
            }
            *self.attempts.entry(signature.to_string()).or_default() += 1;
        }
        self.last_action_ok = ok;
        self.last_verified = None;
        self.observed_after_action = false;
    }

    /// Whether the model's words claim the task finished while it is still open after real work (a likely wrong
    /// "done" the user heard): for the `unverified_claims` metric, not for decisions.
    pub fn unverified_claim(&self, said: &str) -> bool {
        self.session.as_ref().is_some_and(|s| s.steps > 0 && !s.status.terminal()) && claims_done(said)
    }

    /// Whether an independent check verified the outcome since the last action (nothing has changed since).
    pub fn verified_since_action(&self) -> bool {
        self.last_verified == Some(true)
    }

    pub fn mark_verified(&mut self, ok: bool) {
        self.last_verified = Some(ok);
        // A rejected verification is not completion evidence.
        self.observed_after_action = ok;
        if self.session.as_ref().is_some_and(|s| !s.status.terminal())
            && let Some(s) = &mut self.session
        {
            s.set(if ok { TaskStatus::Verifying } else { TaskStatus::Executing });
        }
    }

    /// Updates model-reported objective/status/note. Completion requires fresh evidence; it cannot be claimed
    /// merely because a tool call succeeded.
    pub fn update_progress(&mut self, objective: Option<&str>, status: Option<&str>, note: Option<&str>) -> Result<(), String> {
        self.ensure();
        {
            let Some(s) = &mut self.session else { return Err("No active task.".into()) };
            if let Some(o) = objective.map(str::trim).filter(|o| !o.is_empty()) {
                s.objective = clip_chars(o, 300);
            }
            if let Some(n) = note.map(str::trim).filter(|n| !n.is_empty()) {
                s.progress_note = clip_chars(n, 300);
            }
        }
        let target = match status.map(str::trim).filter(|v| !v.is_empty()) {
            Some(raw) => Some(TaskStatus::parse(raw).ok_or_else(|| format!("Unknown task status \"{raw}\"."))?),
            None => None,
        };
        if let Some(target) = target {
            if self.session.as_ref().is_some_and(|s| s.status.terminal()) {
                return Err("This task already ended.".into());
            }
            match target {
                TaskStatus::Completed => {
                    let observed_ok = self.observed_after_action && self.last_action_ok && self.last_verified != Some(false);
                    let verified = self.last_verified == Some(true);
                    if !(verified || observed_ok) {
                        return Err("Cannot mark the task completed without fresh evidence: observe the workspace or verify the outcome first.".into());
                    }
                    self.finish(TaskStatus::Completed);
                }
                TaskStatus::Failed => self.finish(TaskStatus::Failed),
                TaskStatus::Cancelled => {
                    if let Some(s) = &mut self.session {
                        s.cancelled = true;
                    }
                    self.finish(TaskStatus::Cancelled);
                }
                other => {
                    if let Some(s) = &mut self.session {
                        s.set(other);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn status_json(&self) -> serde_json::Value {
        let Some(s) = &self.session else {
            return serde_json::json!({ "active": false });
        };
        serde_json::json!({
            "active": !s.status.terminal(),
            "task_id": s.id,
            "task": s.task.clone(),
            "objective": s.objective.clone(),
            "status": s.status.name(),
            "report_status": s.status.report_status(),
            "workspace_key": s.workspace_key.clone(),
            "steps": s.steps,
            "failures": s.failures,
            "retry_count": s.retry_count,
            "completed_steps": s.completed_steps.iter().rev().take(8).rev().collect::<Vec<_>>(),
            "failed_steps": s.failed_steps.iter().rev().take(5).rev().collect::<Vec<_>>(),
            "last_observation": s.last_observation.clone(),
            "progress_note": s.progress_note.clone(),
            "active_tool": s.active_tool.clone(),
            "approval_state": s.approval_state.clone(),
            "cancelled": s.cancelled,
            "verified": self.last_verified,
            "elapsed_ms": s.elapsed_ms(),
        })
    }
}

/// Whether text says the work is finished ("Done", "I've sent it", "all set"), and not that it is not.
pub fn claims_done(said: &str) -> bool {
    static CLAIM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(done|all set|finished|completed|(i've|i have|has been|is|was) (sent|replied|posted|saved))\b").unwrap()
    });
    static NOT: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)(n't\b|\b(not|never|once|when|after|until|if)\b)").unwrap());
    CLAIM.is_match(said) && !NOT.is_match(said)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn done_claims_are_spotted_but_not_hedges() {
        for yes in ["Done!", "All set, I've sent it.", "The email has been sent.", "Finished."] {
            assert!(claims_done(yes), "{yes}");
        }
        for no in ["It's not done yet.", "I couldn't send it.", "I haven't sent it, it's done loading.", "Once that's done I'll reply.", "Opening Gmail now."] {
            assert!(!claims_done(no), "{no}");
        }
        let mut m = TaskManager::default();
        m.begin("send it", false);
        assert!(!m.unverified_claim("Done!"), "no work yet");
        m.record_action("click #1", "click #1", true, true, "Clicked.");
        assert!(m.unverified_claim("Done!"));
        m.note_observation("k", "page");
        m.update_progress(None, Some("completed"), None).unwrap();
        assert!(!m.unverified_claim("Done!"), "completed tasks may say done");
    }

    #[test]
    fn session_transitions_and_terminal_lock() {
        let mut s = TaskSession::start(1, "send email");
        assert_eq!(s.status, TaskStatus::Understanding);
        s.set(TaskStatus::Executing);
        s.set(TaskStatus::Executing);
        assert_eq!(s.transitions.len(), 2);
        s.set(TaskStatus::Completed);
        s.set(TaskStatus::Failed);
        assert_eq!(s.status, TaskStatus::Completed);
        assert_eq!(TaskStatus::Completed.report_status(), "done");
        assert_eq!(TaskStatus::WaitingForUser.report_status(), "question");
        assert_eq!(TaskStatus::Cancelled.report_status(), "stopped");
        assert_eq!(TaskStatus::Observing.name(), "observing");
        assert_eq!(TaskStatus::parse("completed"), Some(TaskStatus::Completed));
        s.step();
        s.fail();
        assert_eq!((s.steps, s.failures), (1, 1));
        assert!(!s.timed_out());
    }

    #[test]
    fn manager_tracks_steps_limits_and_completion_evidence() {
        let mut m = TaskManager::default();
        m.begin("change the text", false);
        assert!(m.status_json()["active"] == true);
        assert!(m.check_allowed("click #1").is_ok());
        m.record_action("click #1", "click #1", true, true, "Clicked.");
        // Completion requires a fresh observation or verification after the last action.
        assert!(m.update_progress(None, Some("completed"), None).is_err());
        m.note_observation("https://example.test", "page");
        m.update_progress(None, Some("completed"), Some("done")).unwrap();
        assert_eq!(m.status_json()["status"], "completed");
        assert_eq!(m.check_allowed("click #1"), Err(TaskLimit::Finished));
    }

    #[test]
    fn manager_refuses_repeated_failing_action() {
        let mut m = TaskManager::default();
        m.begin("try", false);
        for _ in 0..2 {
            m.check_allowed("click #9").unwrap();
            m.record_action("click #9", "click #9", false, false, "unknown ref");
        }
        assert_eq!(m.check_allowed("click #9"), Err(TaskLimit::RepeatedAction));
        m.record_action("click #10", "click #10", true, true, "Clicked.");
        assert!(m.check_allowed("click #9").is_ok());
    }

    #[test]
    fn manager_supersedes_and_cancels() {
        let mut m = TaskManager::default();
        m.begin("first", false);
        m.begin("second", false);
        assert_eq!(m.status_json()["task"], "second");
        assert_eq!(m.status_json()["active"], true);
        m.cancel();
        assert_eq!(m.status_json()["status"], "cancelled");
        assert_eq!(m.status_json()["active"], false);
        assert_eq!(m.check_allowed("click #1"), Err(TaskLimit::Cancelled));
    }
}
