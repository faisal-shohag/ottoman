//! Task history: successful tasks with their steps, kept locally in `%APPDATA%\Ottoman\history.json` (bounded).
//! Used to show similar past step sequences to the planner and simple time-of-week routines to a fresh voice
//! session. Past steps and approvals are reference only; screens change and irreversible steps always ask again.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{LazyLock, Mutex},
};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::memory::{clean, clip_chars, now_secs, save_json, shared_tokens, tokens};

pub const MAX_ENTRIES: usize = 300;
pub const MAX_STEPS: usize = 24;
pub const MAX_STEP_CHARS: usize = 240;
pub const MAX_TASK_CHARS: usize = 200;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub task: String,
    pub at: u64,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub steps: Vec<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    entries: Vec<Entry>,
}

static TARGET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)\b(?:open|focus|close)\s+"([^"]+)""#).unwrap());
static NAV: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)\b(?:navigate|newtab)\s+"([^"]+)""#).unwrap());

fn host_of(target: &str) -> Option<String> {
    let t = target.trim().trim_matches(['"', '\'']);
    if t.chars().any(char::is_whitespace) {
        return None;
    }
    let lower = t.to_lowercase();
    let is_url = lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("www.") || (lower.contains('.') && !lower.starts_with('.'));
    if !is_url {
        return None;
    }
    let after = lower.split_once("://").map(|(_, r)| r).unwrap_or(lower.as_str());
    let host = after.trim_start_matches("www.").split(['/', '?', '#', ':']).next().unwrap_or("").trim().trim_end_matches('/');
    if host.is_empty() || (!host.contains('.') && host != "localhost") {
        return None;
    }
    Some(clip_chars(host, 60))
}

fn scope_for_target(target: &str, url_only: bool) -> Option<String> {
    if let Some(h) = host_of(target) {
        Some(format!("site:{h}"))
    } else if url_only {
        None
    } else {
        let app = clean(target).to_lowercase();
        (!app.is_empty()).then(|| format!("app:{}", clip_chars(&app, 60)))
    }
}

/// App/site scopes touched by command lines (from `open`/`focus`/`close` and `navigate`/`newtab`).
pub fn extract_scopes(steps: &[String]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut add = |s: Option<String>| {
        if let Some(s) = s
            && out.len() < 8
            && !out.contains(&s)
        {
            out.push(s);
        }
    };
    for step in steps {
        for c in TARGET.captures_iter(step) {
            add(scope_for_target(&c[1], false));
        }
        for c in NAV.captures_iter(step) {
            add(scope_for_target(&c[1], true));
        }
    }
    out
}

pub struct History {
    path: PathBuf,
    inner: Mutex<Store>,
}

impl History {
    pub fn open() -> Self {
        Self::open_at(crate::config::dir().join("history.json"))
    }

    pub fn open_at(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let store = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
                tracing::warn!("history.json is invalid, starting empty: {e}");
                Store::default()
            }),
            Err(_) => Store::default(),
        };
        Self { path, inner: Mutex::new(store) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Store> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn record(&self, task: &str, steps: &[String], duration_ms: u64) -> Result<(), String> {
        self.record_at(task, steps, duration_ms, now_secs())
    }

    pub fn record_at(&self, task: &str, steps: &[String], duration_ms: u64, at: u64) -> Result<(), String> {
        let task = clip_chars(&clean(task), MAX_TASK_CHARS);
        if task.is_empty() {
            return Ok(());
        }
        let steps: Vec<String> = steps.iter().map(|s| clip_chars(&clean(s), MAX_STEP_CHARS)).filter(|s| !s.is_empty()).take(MAX_STEPS).collect();
        let scopes = extract_scopes(&steps);
        let mut store = self.lock();
        store.entries.push(Entry { task, at, duration_ms, steps, scopes });
        if store.entries.len() > MAX_ENTRIES {
            let drop = store.entries.len() - MAX_ENTRIES;
            store.entries.drain(..drop);
        }
        self.save(&store)
    }

    pub fn clear(&self) -> Result<(), String> {
        let mut store = self.lock();
        store.entries.clear();
        self.save(&store)
    }

    pub fn entries(&self) -> Vec<Entry> {
        self.lock().entries.clone()
    }

    /// Up to `limit` similar successful past tasks with condensed steps, labeled as reference data.
    pub fn precedent_block(&self, query: &str, limit: usize) -> Option<String> {
        let query = query.trim();
        if query.is_empty() || limit == 0 {
            return None;
        }
        let q = tokens(query);
        let ql = query.to_lowercase();
        let store = self.lock();
        let mut ranked: Vec<(f32, u64, usize, &Entry)> = store
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                let shared = shared_tokens(&q, &tokens(&e.task));
                let scope_hits = e
                    .scopes
                    .iter()
                    .filter(|s| {
                        let label = s.split_once(':').map(|(_, l)| l).unwrap_or(s);
                        ql.contains(&label.to_lowercase()) || {
                            let st = tokens(label);
                            !st.is_empty() && st.iter().all(|t| q.contains(t))
                        }
                    })
                    .count();
                let exact = e.task.eq_ignore_ascii_case(query);
                (exact || shared >= 2 || (shared >= 1 && scope_hits >= 1) || scope_hits >= 2).then(|| {
                    let score = shared as f32 + scope_hits as f32 * 1.5;
                    (score, e.at, i, e)
                })
            })
            .collect();
        if ranked.is_empty() {
            return None;
        }
        ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then(b.1.cmp(&a.1)).then(b.2.cmp(&a.2)));
        let header = "Similar tasks that worked before (reference only: screens and refs may differ, so verify against the current view; past approvals never count, so irreversible steps still need confirm_action):";
        let mut out = header.to_string();
        let mut any = false;
        for (_, _, _, e) in ranked.into_iter().take(limit) {
            let shown: Vec<String> = e.steps.iter().take(12).map(|s| clip_chars(s, 130)).collect();
            let mut steps = shown.join(" ; ");
            if e.steps.len() > 12 {
                steps.push_str(" ; …");
            }
            let line = clip_chars(&format!("\n- \"{}\" ({} steps): {}", clip_chars(&e.task, 120), e.steps.len(), steps), 1000);
            let n = line.chars().count();
            if out.chars().count() + n > 1800 {
                if !any {
                    out.push_str(&line);
                    any = true;
                }
                break;
            }
            out.push_str(&line);
            any = true;
        }
        any.then_some(out)
    }

    /// Time-of-week routine hint for a fresh Live session: scopes seen at least 3 times in the last 14 days,
    /// matching the current weekday/weekend and two-hour bucket, and seen within the last 7 days.
    pub fn routine_block(&self, now: u64, offset_minutes: i32) -> Option<String> {
        let now_local = now as i64 + offset_minutes as i64 * 60;
        let (now_wd, now_hour) = local_parts(now_local);
        let weekend = now_wd >= 5;
        let bucket = now_hour / 2;
        let store = self.lock();
        let mut stats: HashMap<String, (usize, u64)> = HashMap::new();
        for e in &store.entries {
            let age = now.saturating_sub(e.at);
            if e.at > now + 300 || age > 14 * 86400 {
                continue;
            }
            let (wd, hour) = local_parts(e.at as i64 + offset_minutes as i64 * 60);
            if (wd >= 5) != weekend || hour / 2 != bucket {
                continue;
            }
            for scope in &e.scopes {
                let ent = stats.entry(scope.clone()).or_insert((0, 0));
                ent.0 += 1;
                ent.1 = ent.1.max(e.at);
            }
        }
        let mut hits: Vec<(usize, u64, String)> = stats
            .into_iter()
            .filter(|(_, (count, last))| *count >= 3 && now.saturating_sub(*last) <= 7 * 86400)
            .map(|(scope, (count, last))| (count, last, scope))
            .collect();
        if hits.is_empty() {
            return None;
        }
        hits.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        hits.truncate(3);
        let labels: Vec<String> = hits.into_iter().map(|(_, _, s)| s.split_once(':').map(|(_, l)| l.to_string()).unwrap_or_else(|| s.clone())).collect();
        let start = bucket * 2;
        let end = start + 2;
        let kind = if weekend { "weekends" } else { "weekdays" };
        Some(format!(
            "Around this time on {kind} ({start:02}:00–{end:02}:00) the user often asks for: {}. (Learned from past successful tasks; reference only — offer help only if it is relevant, and never start anything unasked.)",
            labels.join(", ")
        ))
    }

    fn save(&self, store: &Store) -> Result<(), String> {
        save_json(&self.path, store)
    }
}

fn local_parts(local_secs: i64) -> (i64, i64) {
    let days = local_secs.div_euclid(86_400);
    let secs = local_secs.rem_euclid(86_400);
    // 1970-01-01 was a Thursday; Monday = 0.
    let weekday = (days + 3).rem_euclid(7);
    (weekday, secs / 3600)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Current local UTC offset in minutes, for placing UTC task timestamps in local two-hour buckets.
pub fn local_offset_minutes() -> i32 {
    #[cfg(windows)]
    {
        use windows::Win32::System::SystemInformation::GetLocalTime;
        // SAFETY: GetLocalTime takes no pointers and returns the current local time by value.
        let st = unsafe { GetLocalTime() };
        let local =
            days_from_civil(st.wYear as i64, st.wMonth as i64, st.wDay as i64) * 86_400 + st.wHour as i64 * 3600 + st.wMinute as i64 * 60 + st.wSecond as i64;
        let utc = now_secs() as i64;
        ((local - utc) as f64 / 60.0).round() as i32
    }
    #[cfg(not(windows))]
    {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!("ottoman-history-test-{}-{}.json", std::process::id(), N.fetch_add(1, Ordering::SeqCst)))
    }

    #[test]
    fn extracts_app_and_site_scopes() {
        let steps = vec![
            "open \"Notepad\" -> Opened Notepad".to_string(),
            "navigate \"https://www.Example.com/cart?x=1\" -> Loaded".to_string(),
            "newtab \"https://shop.test/\" -> Opened".to_string(),
            "focus \"Google Chrome\" -> The view is now Chrome".to_string(),
        ];
        let scopes = extract_scopes(&steps);
        assert!(scopes.contains(&"app:notepad".to_string()), "{scopes:?}");
        assert!(scopes.contains(&"site:example.com".to_string()));
        assert!(scopes.contains(&"site:shop.test".to_string()));
    }

    #[test]
    fn records_bounds_and_persists() {
        let p = temp();
        let h = History::open_at(&p);
        let long_task = format!("open notepad {}", "x".repeat(400));
        let steps: Vec<String> = (0..40).map(|i| format!("step {i} {}", "y".repeat(400))).collect();
        h.record_at(&long_task, &steps, 1234, 50).unwrap();
        let e = &h.entries()[0];
        assert!(e.task.chars().count() <= MAX_TASK_CHARS);
        assert_eq!(e.steps.len(), MAX_STEPS);
        assert!(e.steps.iter().all(|s| s.chars().count() <= MAX_STEP_CHARS));
        assert_eq!(e.duration_ms, 1234);

        for i in 0..(MAX_ENTRIES + 2) {
            h.record_at(&format!("task {i}"), &[], 1, 100 + i as u64).unwrap();
        }
        let reopened = History::open_at(&p);
        assert_eq!(reopened.entries().len(), MAX_ENTRIES);
        assert!(reopened.entries().iter().all(|x| x.task != long_task));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn precedent_finds_similar_successful_tasks() {
        let h = History::open_at(temp());
        h.record_at("open notepad and type a note", &["open \"Notepad\" -> Opened Notepad".into(), "type #1 \"hello\" -> Typed into #1.".into()], 100, 1)
            .unwrap();
        h.record_at("check the weather forecast", &["navigate \"https://weather.test\" -> Loaded".into()], 100, 2).unwrap();
        let block = h.precedent_block("type a reminder in notepad", 2).unwrap();
        assert!(block.contains("open notepad and type a note"));
        assert!(block.contains("type #1"));
        assert!(block.contains("past approvals never count"));
        assert!(h.precedent_block("unrelated zebra giraffe", 2).is_none());
    }

    #[test]
    fn routines_need_recurrence_and_recent_use_at_matching_time() {
        let h = History::open_at(temp());
        // Monday 1970-01-19 10:00 UTC (day 18), bucket 10:00-12:00.
        let now = 18 * 86_400 + 10 * 3600;
        // Previous Monday 1970-01-12 10:00, Monday 1970-01-05 10:00, Friday 1970-01-16 10:15.
        let times = [now - 7 * 86_400, now - 14 * 86_400, 15 * 86_400 + 10 * 3600 + 900];
        for at in times {
            h.record_at("open notepad", &["open \"Notepad\" -> Opened Notepad".into()], 10, at).unwrap();
        }
        // Weekend entry in the same hour must not count for weekdays.
        h.record_at("open game", &["open \"Game\" -> Opened Game".into()], 10, 16 * 86_400 + 10 * 3600).unwrap();

        let block = h.routine_block(now, 0).unwrap();
        assert!(block.contains("weekdays") && block.contains("notepad"), "{block}");
        assert!(!block.contains("game"));
        // Different time bucket sees no routine.
        assert!(h.routine_block(now + 4 * 3600, 0).is_none());

        // Only two matching occurrences: not a routine.
        let h2 = History::open_at(temp());
        for at in &times[..2] {
            h2.record_at("open notepad", &["open \"Notepad\" -> Opened Notepad".into()], 10, *at).unwrap();
        }
        assert!(h2.routine_block(now, 0).is_none());

        // Three occurrences but none in the last 7 days: no hint.
        let h3 = History::open_at(temp());
        let old = now - 10 * 86_400;
        for k in 0..3 {
            h3.record_at("open notepad", &["open \"Notepad\" -> Opened Notepad".into()], 10, old - k * 86_400).unwrap();
        }
        assert!(h3.routine_block(now, 0).is_none());
    }

    #[test]
    fn offset_moves_buckets_locally() {
        // Monday 1970-01-19: entries are at 08:00 UTC on earlier weekdays.
        let h = History::open_at(temp());
        let base = 18 * 86_400 + 8 * 3600;
        for at in [base - 7 * 86_400, base - 5 * 86_400, base - 3 * 86_400] {
            h.record_at("open notepad", &["open \"Notepad\" -> Opened Notepad".into()], 10, at).unwrap();
        }
        assert!(h.routine_block(base + 1800, 0).is_some());
        // UTC-10 turns "now" into Sunday 22:00 (weekend), while the Friday entry becomes Thursday: only 2 match.
        assert!(h.routine_block(base + 1800, -10 * 60).is_none());
    }
}
