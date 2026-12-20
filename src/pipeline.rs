//! Tool pipelining: which structured tool calls may overlap, and which must stay ordered.
//!
//! `Hands` is one mutable executor (focus, refs, the web/desktop surfaces), so computer work itself is
//! inherently serial: two actions must never run at once, and a read that follows an action must see its
//! result. What can overlap safely is everything around it — arithmetic, memory writes, snapshot reads
//! (inspect/search/task status against the last published view), and waiting on the user's approval —
//! plus argument validation, which happens at enqueue time instead of after queueing behind a long action.
//!
//! The scheduler is pure logic: the session actor owns payloads and task handles, this module only decides
//! what may start. Conflicts are directional (`conflicts(earlier, later)`): a snapshot read may run while a
//! later action starts (it reads the view as of its own start), but a read queued after an action waits for
//! that action, because the model batched it expecting the post-action view.

use std::collections::VecDeque;

use serde_json::Value;

/// Most tool calls running at once. Computer work is one of them at most; the rest is overlap around it.
pub const MAX_PARALLEL: usize = 4;

/// How a tool call may overlap with others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Pure computation, no shared state (`calculate`, `annotate clear`, unknown tools).
    Independent,
    /// Reads the last published view / task state; never mutates the computer.
    ReadOnly,
    /// Saved-fact writes (`remember`, `forget_memory`): ordered among themselves, free otherwise.
    Memory,
    /// Drives the computer through `Hands` (observe, act, verify, annotate, task progress): strictly
    /// one at a time, in arrival order.
    Hands,
    /// `confirm_action`: one approval prompt at a time, and no computer work may start until it settles,
    /// so an action batched after its approval can never run before (or despite) the user's answer.
    /// Independent/read-only/memory work may still overlap the wait.
    Approval,
}

/// Classifies one tool call. When in doubt it is `Hands` (serial): only provably independent work overlaps.
pub fn classify(name: &str, args: &Value) -> Class {
    match name {
        "calculate" => Class::Independent,
        "annotate" if args["action"].as_str() == Some("clear") => Class::Independent,
        "inspect_element" | "search_workspace" | "get_task_status" => Class::ReadOnly,
        "remember" | "forget_memory" => Class::Memory,
        "confirm_action" => Class::Approval,
        _ => Class::Hands,
    }
}

/// Whether `later` must wait for `earlier` to finish before it may start.
pub fn conflicts(earlier: Class, later: Class) -> bool {
    use Class::*;
    matches!((earlier, later), (Hands, Hands) | (Hands, ReadOnly) | (Hands, Approval) | (Approval, Hands) | (Approval, Approval) | (Memory, Memory))
}

/// Whether a failed call should cancel the rest of its batch's computer work. A failed mutation or
/// observation invalidates what the model batched after it (typing after a click that never landed);
/// drawing, hovering and waiting change nothing the next call depends on.
pub fn failure_cancels_batch(name: &str, args: &Value) -> bool {
    classify(name, args) == Class::Hands && !matches!(name, "annotate" | "hover_element" | "wait_for")
}

#[derive(Clone, Debug)]
struct Entry {
    id: String,
    class: Class,
}

/// Decides which queued calls may start. Entries keep arrival order; a call may start when fewer than
/// [`MAX_PARALLEL`] are running and it conflicts with nothing running and nothing queued ahead of it
/// (so conflicting calls keep their order, and a long queue of reads cannot starve an action behind them
/// beyond the parallel bound).
#[derive(Default)]
pub struct Scheduler {
    pending: VecDeque<Entry>,
    running: Vec<Entry>,
    peak: usize,
}

impl Scheduler {
    pub fn enqueue(&mut self, id: &str, class: Class) {
        self.pending.push_back(Entry { id: id.into(), class });
    }

    /// Ids that may start now, in arrival order. Call `started` for each one actually spawned.
    pub fn startable(&self) -> Vec<String> {
        let mut out: Vec<&Entry> = vec![];
        for (i, e) in self.pending.iter().enumerate() {
            if self.running.len() + out.len() >= MAX_PARALLEL {
                break;
            }
            let blocked = self.running.iter().chain(out.iter().copied()).any(|r| conflicts(r.class, e.class))
                || self.pending.iter().take(i).any(|p| conflicts(p.class, e.class));
            if !blocked {
                out.push(e);
            }
        }
        out.into_iter().map(|e| e.id.clone()).collect()
    }

    pub fn started(&mut self, id: &str) {
        if let Some(pos) = self.pending.iter().position(|e| e.id == id) {
            let e = self.pending.remove(pos).unwrap();
            self.running.push(e);
            self.peak = self.peak.max(self.running.len());
        }
    }

    pub fn finished(&mut self, id: &str) {
        self.running.retain(|e| e.id != id);
    }

    /// Removes a call wherever it is. Returns its class and whether it was running.
    pub fn cancel(&mut self, id: &str) -> Option<(Class, bool)> {
        if let Some(pos) = self.running.iter().position(|e| e.id == id) {
            return Some((self.running.remove(pos).class, true));
        }
        if let Some(pos) = self.pending.iter().position(|e| e.id == id) {
            return Some((self.pending.remove(pos).unwrap().class, false));
        }
        None
    }

    pub fn class_of(&self, id: &str) -> Option<Class> {
        self.running.iter().chain(self.pending.iter()).find(|e| e.id == id).map(|e| e.class)
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.running.is_empty()
    }

    pub fn running(&self) -> usize {
        self.running.len()
    }

    /// Highest number of calls ever running at once (for metrics).
    pub fn peak(&self) -> usize {
        self.peak
    }

    pub fn clear(&mut self) {
        self.pending.clear();
        self.running.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sched(calls: &[(&str, Class)]) -> Scheduler {
        let mut s = Scheduler::default();
        for (id, class) in calls {
            s.enqueue(id, *class);
        }
        s
    }

    #[test]
    fn classification_is_conservative() {
        assert_eq!(classify("calculate", &json!({})), Class::Independent);
        assert_eq!(classify("annotate", &json!({ "action": "clear" })), Class::Independent);
        assert_eq!(classify("annotate", &json!({ "action": "circle" })), Class::Hands);
        assert_eq!(classify("inspect_element", &json!({})), Class::ReadOnly);
        assert_eq!(classify("search_workspace", &json!({})), Class::ReadOnly);
        assert_eq!(classify("get_task_status", &json!({})), Class::ReadOnly);
        assert_eq!(classify("remember", &json!({})), Class::Memory);
        assert_eq!(classify("forget_memory", &json!({})), Class::Memory);
        assert_eq!(classify("confirm_action", &json!({})), Class::Approval);
        for name in ["observe_workspace", "click_element", "type_text", "verify_action", "update_task_progress", "browser_action", "wait_for", "hover_element"]
        {
            assert_eq!(classify(name, &json!({})), Class::Hands, "{name}");
        }
        assert!(failure_cancels_batch("click_element", &json!({})));
        assert!(failure_cancels_batch("observe_workspace", &json!({})));
        assert!(!failure_cancels_batch("annotate", &json!({ "action": "circle" })));
        assert!(!failure_cancels_batch("calculate", &json!({})));
    }

    #[test]
    fn hands_work_is_serial_and_ordered() {
        let mut s = sched(&[("a", Class::Hands), ("b", Class::Hands), ("c", Class::Hands)]);
        assert_eq!(s.startable(), ["a"]);
        s.started("a");
        assert!(s.startable().is_empty());
        s.finished("a");
        assert_eq!(s.startable(), ["b"]);
    }

    #[test]
    fn independent_and_readonly_overlap_hands() {
        // Read queued before the action reads the pre-action snapshot, so both may start; arithmetic and
        // memory writes overlap anything; a second memory write waits for the first.
        let mut s =
            sched(&[("read", Class::ReadOnly), ("click", Class::Hands), ("calc", Class::Independent), ("mem1", Class::Memory), ("mem2", Class::Memory)]);
        assert_eq!(s.startable(), ["read", "click", "calc", "mem1"]);
        for id in ["read", "click", "calc", "mem1"] {
            s.started(id);
        }
        assert_eq!(s.peak(), 4);
        assert!(s.startable().is_empty(), "mem2 waits for mem1 (and the parallel bound)");
        s.finished("mem1");
        assert_eq!(s.startable(), ["mem2"]);
    }

    #[test]
    fn read_after_action_waits_for_it() {
        let mut s = sched(&[("click", Class::Hands), ("read", Class::ReadOnly), ("calc", Class::Independent)]);
        assert_eq!(s.startable(), ["click", "calc"]);
        s.started("click");
        s.started("calc");
        assert!(s.startable().is_empty());
        s.finished("click");
        assert_eq!(s.startable(), ["read"]);
    }

    #[test]
    fn approval_gates_computer_work_but_not_the_wait_overlap() {
        // The gated action must not start before the approval settles; arithmetic may run during the wait.
        let mut s = sched(&[("confirm", Class::Approval), ("calc", Class::Independent), ("read", Class::ReadOnly), ("click", Class::Hands)]);
        assert_eq!(s.startable(), ["confirm", "calc", "read"]);
        s.started("confirm");
        assert!(!s.startable().contains(&"click".to_string()));
        s.finished("confirm");
        assert_eq!(s.startable(), ["calc", "read", "click"]);
        // And an approval queued after computer work waits for it, so its scope is read from settled state.
        let mut s = sched(&[("click", Class::Hands), ("confirm", Class::Approval), ("confirm2", Class::Approval)]);
        assert_eq!(s.startable(), ["click"]);
        s.started("click");
        s.finished("click");
        assert_eq!(s.startable(), ["confirm"], "one approval prompt at a time");
    }

    #[test]
    fn parallel_bound_and_cancellation() {
        let mut s = Scheduler::default();
        for i in 0..6 {
            s.enqueue(&format!("c{i}"), Class::Independent);
        }
        assert_eq!(s.startable().len(), MAX_PARALLEL);
        for id in s.startable() {
            s.started(&id);
        }
        assert!(s.startable().is_empty());
        assert_eq!(s.cancel("c5"), Some((Class::Independent, false)));
        assert_eq!(s.cancel("c0"), Some((Class::Independent, true)));
        assert_eq!(s.cancel("nope"), None);
        assert_eq!(s.startable(), ["c4"]);
        s.clear();
        assert!(s.is_empty());
    }
}
