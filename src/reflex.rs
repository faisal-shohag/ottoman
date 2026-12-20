//! Local reflex layer: routine, reversible commands ("scroll down", "go back", "open Notepad", "zoom in")
//! run locally in milliseconds instead of costing a Gemini Live round trip, plus user-confirmed macros
//! learned from repeated successful tasks.
//!
//! Safety shape: the matcher only fires on a COMPLETE utterance that is exactly one allowlisted command
//! (anchored patterns; questions, negations and multi-step phrasing never match), and every action still
//! runs through `Hands`, so blocked apps, password fields, takeover, abort and the label/decision gates
//! all still apply. Anything irreversible, typing into fields, or clicking a named target is never a
//! reflex — that stays with the model and its gates. Macros replay only steps that pass the same
//! allowlist (`replayable_step`), only after the user explicitly enables them in Settings, and abort to
//! the model on the first step that does not succeed.

use std::{collections::HashMap, path::PathBuf, sync::LazyLock};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{history::Entry, memory::save_json, motion::Speed};

/// What a matched reflex does.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Executor command lines, run through `Hands::run` (all gates apply).
    Lines(Vec<String>),
    /// Clear annotation drawings (drawing only; never touches the computer).
    ClearDrawings,
    /// Switch the speed preset (config + pointer/orb), like the panel quick-switch.
    Speed(Speed),
    /// A user-enabled macro: phrase + allowlisted command lines, replayed step by step.
    Macro { phrase: String, steps: Vec<String> },
}

/// A matched reflex: what to do, how to caption it, and which model tool call would duplicate it
/// (for double-act suppression when speech reached the model before the reflex fired).
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub label: String,
    pub action: Action,
    pub suppress: Option<Suppress>,
}

/// The model tool call that would repeat a reflex action. One token is minted per successful reflex;
/// a matching tool call within the window consumes it and is answered "already done" without running.
#[derive(Clone, Debug, PartialEq)]
pub enum Suppress {
    Scroll { up: bool },
    Press(String),
    Back,
    Open(String),
    Window { action: String, target: String },
    AnnotateClear,
}

impl Suppress {
    pub fn matches_tool(&self, name: &str, args: &Value) -> bool {
        match (self, name) {
            (Suppress::Scroll { up }, "scroll") => {
                args.get("ref").is_none()
                    && args.get("x").is_none()
                    && args.get("direction").and_then(Value::as_str).is_some_and(|d| d.eq_ignore_ascii_case(if *up { "up" } else { "down" }))
            }
            (Suppress::Press(keys), "press_keys") => args.get("keys").and_then(Value::as_str).is_some_and(|k| normalize_keys(k) == normalize_keys(keys)),
            (Suppress::Back, "browser_action") => args.get("action").and_then(Value::as_str).is_some_and(|a| a.eq_ignore_ascii_case("back")),
            (Suppress::Back, "press_keys") => args.get("keys").and_then(Value::as_str).is_some_and(|k| normalize_keys(k) == "alt+arrowleft"),
            (Suppress::Open(what), "manage_window") | (Suppress::Open(what), "browser_action") => {
                let target = args.get("target").or_else(|| args.get("url")).and_then(Value::as_str).unwrap_or("");
                !target.is_empty() && target.to_lowercase().contains(&what.to_lowercase())
            }
            (Suppress::Window { action, target }, "manage_window") => {
                args.get("action").and_then(Value::as_str).is_some_and(|a| a.eq_ignore_ascii_case(action))
                    && (target.is_empty() || args.get("target").and_then(Value::as_str).is_some_and(|t| t.to_lowercase().contains(&target.to_lowercase())))
            }
            (Suppress::AnnotateClear, "annotate") => {
                args.get("action").or_else(|| args.get("shape")).and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case("clear"))
            }
            _ => false,
        }
    }
}

fn normalize_keys(keys: &str) -> String {
    keys.to_lowercase().replace(' ', "").replace("ctrl", "control").replace("esc", "escape")
}

/// Double-act suppression tokens with an expiry, on an injected millisecond clock (pure, testable).
#[derive(Default)]
pub struct Dedupe {
    tokens: Vec<(Suppress, u64)>,
}

pub const DEDUPE_WINDOW_MS: u64 = 15_000;

impl Dedupe {
    pub fn mint(&mut self, suppress: Suppress, now_ms: u64) {
        self.tokens.retain(|(_, at)| now_ms.saturating_sub(*at) <= DEDUPE_WINDOW_MS);
        self.tokens.push((suppress, now_ms));
    }

    /// True (consuming one token) when this tool call would repeat a reflex that already ran.
    pub fn consume(&mut self, name: &str, args: &Value, now_ms: u64) -> bool {
        self.tokens.retain(|(_, at)| now_ms.saturating_sub(*at) <= DEDUPE_WINDOW_MS);
        match self.tokens.iter().position(|(s, _)| s.matches_tool(name, args)) {
            Some(i) => {
                self.tokens.remove(i);
                true
            }
            None => false,
        }
    }
}

/// Whether a reflex may fire at all. `complete` means the whole utterance is known (typed text, or a
/// speech transcript that has stopped growing); partial fragments never fire. A running task, a pending
/// approval, Stop, or mute all hand the turn to the model instead.
pub fn may_fire(enabled: bool, complete: bool, task_running: bool, approval_pending: bool, stopped: bool, muted: bool) -> bool {
    enabled && complete && !task_running && !approval_pending && !stopped && !muted
}

static POLITE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:please\s+|hey\s+ottoman[,\s]+|ottoman[,\s]+|can you\s+|could you\s+)+").unwrap());
static SCROLL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^scroll\s+(up|down)(?:\s+(?:the|this)\s+page)?(?:\s+(?:a\s+(?:little\s+)?bit|a\s+little|more|again))?$").unwrap());
static EDGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:scroll|go)\s+to\s+(?:the\s+)?(top|bottom)(?:\s+of\s+(?:the|this)\s+page)?$").unwrap());
static OPEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:open|launch|start)\s+(?:the\s+)?([\w .'&+/:-]{1,60}?)(?:\s+app)?$").unwrap());
/// Minimize/maximize a named window, or the current one with no name. Named forms require the
/// window/app wording or a short name, so "minimize my losses" never fires.
static WINDOW_OP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(minimize|minimise|maximize|maximise)(?:\s+(?:the\s+)?([\w .'&+/:-]{1,60}?))?(?:\s+window)?$").unwrap());
/// Words that make a phrase a task rather than one command.
static TASKY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(and|then|in|into|on|to|with|for|from|about|after|before|so|that|which|if)\b|[,;!?]").unwrap());
/// Negations and hedges: "don't scroll", "maybe scroll down" are conversation, not commands.
static NEGATED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(don't|do not|never|not|no|stop|wait|maybe|perhaps|should|could|would|why|how|what|when|where)\b").unwrap());

/// The phrase with politeness and terminal punctuation stripped, lowercased — the macro lookup key
/// and the matcher's working form. Questions keep their "?" so they can be refused.
pub fn normalize(text: &str) -> String {
    let t = text.trim().trim_end_matches(['.', '!']).trim();
    let t = POLITE.replace(t, "");
    let t = t.trim().trim_end_matches(" please").trim();
    t.to_lowercase()
}

fn lines(label: &str, line: String, suppress: Option<Suppress>) -> Hit {
    Hit { label: label.to_string(), action: Action::Lines(vec![line]), suppress }
}

/// Matches a complete utterance against the built-in reflex allowlist, or None when it is not exactly
/// one routine command. Deliberately narrow: precision over recall — anything doubtful goes to the model.
pub fn match_builtin(text: &str) -> Option<Hit> {
    if text.contains('?') {
        return None;
    }
    let t = normalize(text);
    if t.is_empty() || t.split_whitespace().count() > 7 || NEGATED.is_match(&t) {
        return None;
    }
    if let Some(c) = SCROLL.captures(&t) {
        let up = c[1].eq_ignore_ascii_case("up");
        return Some(lines(
            if up { "Scrolled up" } else { "Scrolled down" },
            format!("scroll {}", if up { "up" } else { "down" }),
            Some(Suppress::Scroll { up }),
        ));
    }
    if let Some(c) = EDGE.captures(&t) {
        let top = c[1].eq_ignore_ascii_case("top");
        let key = if top { "Home" } else { "End" };
        return Some(lines(if top { "Top of the page" } else { "Bottom of the page" }, format!("press {key}"), Some(Suppress::Press(key.into()))));
    }
    // Exact-phrase table: navigation, zoom, tabs, volume/media, drawings, speed.
    let press = |label: &str, key: &str| lines(label, format!("press {key}"), Some(Suppress::Press(key.to_string())));
    let hit = match t.as_str() {
        "go back" | "back" | "back a page" | "go back a page" | "previous page" => Some(lines("Went back", "press Alt+ArrowLeft".into(), Some(Suppress::Back))),
        "go forward" | "forward" | "next page" => Some(press("Went forward", "Alt+ArrowRight")),
        "zoom in" | "make it bigger" => Some(press("Zoomed in", "Control+=")),
        "zoom out" | "make it smaller" => Some(press("Zoomed out", "Control+-")),
        "reset zoom" | "zoom reset" | "normal zoom" => Some(press("Zoom reset", "Control+0")),
        "next tab" | "switch tab" => Some(press("Next tab", "Control+Tab")),
        "previous tab" | "last tab" => Some(press("Previous tab", "Control+Shift+Tab")),
        "new tab" | "open a new tab" => Some(press("New tab", "Control+T")),
        "volume up" | "turn the volume up" | "louder" => Some(press("Volume up", "VolumeUp")),
        "volume down" | "turn the volume down" | "quieter" => Some(press("Volume down", "VolumeDown")),
        "mute the volume" | "mute volume" | "unmute the volume" | "unmute volume" => Some(press("Toggled mute", "VolumeMute")),
        "pause the music" | "play the music" | "pause music" | "play music" | "pause the video" | "play the video" => {
            Some(press("Play/pause", "MediaPlayPause"))
        }
        "clear the drawings" | "clear drawings" | "clear annotations" | "clear the screen" | "erase the drawings" => {
            Some(Hit { label: "Cleared drawings".into(), action: Action::ClearDrawings, suppress: Some(Suppress::AnnotateClear) })
        }
        "fast mode" | "set speed to fast" | "speed fast" => Some(Hit { label: "Speed: Fast".into(), action: Action::Speed(Speed::Fast), suppress: None }),
        "balanced mode" | "set speed to balanced" | "speed balanced" => {
            Some(Hit { label: "Speed: Balanced".into(), action: Action::Speed(Speed::Balanced), suppress: None })
        }
        "deliberate mode" | "set speed to deliberate" | "speed deliberate" => {
            Some(Hit { label: "Speed: Deliberate".into(), action: Action::Speed(Speed::Deliberate), suppress: None })
        }
        "minimize" | "minimise" | "minimize this window" | "minimize the window" => {
            Some(lines("Minimized the window", "minimize \"\"".into(), Some(Suppress::Window { action: "minimize".into(), target: String::new() })))
        }
        "maximize" | "maximise" | "maximize this window" | "maximize the window" | "make it full screen" => {
            Some(lines("Maximized the window", "maximize \"\"".into(), Some(Suppress::Window { action: "maximize".into(), target: String::new() })))
        }
        _ => None,
    };
    if hit.is_some() {
        return hit;
    }
    // Navigation keys only. Enter/Space/Delete/letters/chords can send, activate or destroy, so they
    // are never reflexes — "press enter" goes to the model and its gates.
    if let Some(key) = t.strip_prefix("press ").or_else(|| t.strip_prefix("hit ")) {
        let key = key.strip_prefix("the ").unwrap_or(key).strip_suffix(" key").unwrap_or(key.strip_prefix("the ").unwrap_or(key));
        let named = match key {
            "page down" => Some("PageDown"),
            "page up" => Some("PageUp"),
            "home" => Some("Home"),
            "end" => Some("End"),
            "tab" => Some("Tab"),
            "escape" | "esc" => Some("Escape"),
            "up arrow" | "arrow up" => Some("ArrowUp"),
            "down arrow" | "arrow down" => Some("ArrowDown"),
            "left arrow" | "arrow left" => Some("ArrowLeft"),
            "right arrow" | "arrow right" => Some("ArrowRight"),
            _ => None,
        };
        if let Some(k) = named {
            return Some(press(&format!("Pressed {k}"), k));
        }
        return None;
    }
    if let Some(c) = WINDOW_OP.captures(&t) {
        let minimize = c[1].to_lowercase().starts_with("min");
        let name = c.get(2).map(|m| m.as_str().trim()).unwrap_or("");
        // Bare/current forms are in the exact table; here a name is required and must not be a
        // description ("minimize my losses", "minimize this") or a blocked system tool.
        if !name.is_empty()
            && !name.split_whitespace().next().is_some_and(|w| ["a", "an", "my", "some", "this", "that", "it"].contains(&w))
            && !["terminal", "powershell", "cmd", "command prompt", "regedit", "registry editor", "task manager", "ottoman"]
                .iter()
                .any(|b| name == *b || name.starts_with(&format!("{b} ")))
            && !TASKY.is_match(name)
        {
            let verb = if minimize { "minimize" } else { "maximize" };
            let line = format!("{verb} {}", serde_json::to_string(name).ok()?);
            return Some(lines(
                &format!("{} {name}", if minimize { "Minimized" } else { "Maximized" }),
                line,
                Some(Suppress::Window { action: verb.into(), target: name.to_string() }),
            ));
        }
        return None;
    }
    if TASKY.is_match(&t) {
        return None;
    }
    if let Some(c) = OPEN.captures(&t) {
        let name = c[1].trim();
        // "open a new tab" is handled above; "open my email" is a description, not a name.
        if name.split_whitespace().next().is_some_and(|w| ["a", "an", "my", "some", "this", "that", "new"].contains(&w)) {
            return None;
        }
        // Terminals/system tools are refused by Hands anyway; don't even reflex them, so the model
        // can explain instead of a silent local failure.
        if ["terminal", "powershell", "cmd", "command prompt", "regedit", "registry editor", "task manager", "ottoman"]
            .iter()
            .any(|b| name == *b || name.starts_with(&format!("{b} ")))
        {
            return None;
        }
        let line = format!("open {}", serde_json::to_string(name).ok()?);
        return Some(lines(&format!("Opened {name}"), line, Some(Suppress::Open(name.to_string()))));
    }
    None
}

/// Whether one recorded task step may be replayed by a macro, returning the command line. Only the
/// same reversible allowlist as the built-ins: scroll/back/press-nav/open/navigate/newtab/tab.
/// Clicks, typing, refs (#N go stale), closes, dialogs, uploads and confirms never replay.
pub fn replayable_step(step: &str) -> Option<String> {
    let line = step.split(" -> ").next().unwrap_or(step).trim();
    // Tool signatures say "scroll page down"; the command language says "scroll down".
    let line = line.strip_prefix("scroll page ").map(|d| format!("scroll {d}")).unwrap_or_else(|| line.to_string());
    let line = line.as_str();
    let cmd = crate::commands::parse(line)?.ok()?;
    use crate::commands::Cmd;
    let ok = match &cmd {
        Cmd::Scroll { target: None, up: Some(_) } => true,
        Cmd::Back => true,
        Cmd::Press(k) => {
            let k = normalize_keys(k);
            [
                "pagedown",
                "pageup",
                "home",
                "end",
                "tab",
                "escape",
                "arrowup",
                "arrowdown",
                "arrowleft",
                "arrowright",
                "alt+arrowleft",
                "alt+arrowright",
                "control+tab",
                "control+shift+tab",
                "control+t",
                "control+=",
                "control+-",
                "control+0",
                "volumeup",
                "volumedown",
                "volumemute",
                "mediaplaypause",
            ]
            .contains(&k.as_str())
        }
        Cmd::Open(what) => {
            let name = what.trim().trim_matches(['"', '\'']).to_lowercase();
            !name.is_empty()
                && !["terminal", "powershell", "cmd", "command prompt", "regedit", "registry editor", "task manager"]
                    .iter()
                    .any(|b| name == *b || name.starts_with(&format!("{b} ")))
        }
        Cmd::Navigate(url) | Cmd::NewTab(url) => {
            let u = url.trim().to_lowercase();
            (u.starts_with("http://") || u.starts_with("https://")) && !u.contains(char::is_whitespace)
        }
        Cmd::Tab(_) => true,
        // Named minimize/maximize only: replaying "current window" would hit whatever is in front.
        Cmd::Minimize(what) | Cmd::Maximize(what) => !what.trim().trim_matches(['"', '\'']).trim().is_empty(),
        _ => false,
    };
    ok.then(|| line.to_string())
}

// ---- Learned macros ----

/// Successful repetitions of the same phrase before a macro is suggested.
pub const SUGGEST_AFTER: usize = 3;
pub const MAX_MACRO_STEPS: usize = 6;
pub const MAX_MACROS: usize = 24;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Macro {
    /// Normalized phrase that triggers it ("open my dashboard" style, exact match).
    pub phrase: String,
    /// Allowlisted command lines, replayed through Hands in order.
    pub steps: Vec<String>,
    /// Only true after the user explicitly enables it in Settings. Suggestions start disabled.
    #[serde(default)]
    pub enabled: bool,
    /// How many successful repetitions produced the suggestion.
    #[serde(default)]
    pub seen: usize,
    #[serde(default)]
    pub uses: usize,
    #[serde(default)]
    pub failures: usize,
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    macros: Vec<Macro>,
}

/// Macro candidates from task history: the same normalized phrase succeeded at least `SUGGEST_AFTER`
/// times with an identical, fully replayable step sequence. Pure; `existing` phrases are skipped so a
/// dismissed/deleted macro is not re-suggested in the same session scan (deletion removes it from the
/// store, so it can be suggested again after more repetitions — deleting is not a permanent ban).
pub fn suggestions(entries: &[Entry], existing: &[Macro]) -> Vec<Macro> {
    let mut by_phrase: HashMap<String, Vec<Vec<String>>> = HashMap::new();
    for e in entries {
        let phrase = normalize(&e.task);
        if phrase.is_empty() || phrase.split_whitespace().count() > 7 || match_builtin(&phrase).is_some() {
            continue; // built-ins already cover it; no macro needed
        }
        if e.steps.is_empty() || e.steps.len() > MAX_MACRO_STEPS {
            continue;
        }
        let steps: Option<Vec<String>> = e.steps.iter().map(|s| replayable_step(s)).collect();
        if let Some(steps) = steps {
            by_phrase.entry(phrase).or_default().push(steps);
        }
    }
    let mut out = vec![];
    for (phrase, runs) in by_phrase {
        if existing.iter().any(|m| m.phrase == phrase) {
            continue;
        }
        // The modal step sequence must itself have succeeded SUGGEST_AFTER times.
        let mut counts: HashMap<&Vec<String>, usize> = HashMap::new();
        for r in &runs {
            *counts.entry(r).or_default() += 1;
        }
        if let Some((steps, seen)) = counts.into_iter().max_by_key(|(_, n)| *n)
            && seen >= SUGGEST_AFTER
        {
            out.push(Macro { phrase, steps: steps.clone(), enabled: false, seen, uses: 0, failures: 0 });
        }
    }
    out.sort_by(|a, b| a.phrase.cmp(&b.phrase));
    out
}

/// The macro store (`%APPDATA%\Ottoman\macros.json`). Every operation reloads the file so the Settings
/// window and the Live session never clobber each other's changes for long.
pub struct Macros {
    path: PathBuf,
}

impl Macros {
    pub fn open() -> Self {
        Self::open_at(crate::config::dir().join("macros.json"))
    }

    pub fn open_at(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn load(&self) -> Store {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
                tracing::warn!("macros.json is invalid, starting empty: {e}");
                Store::default()
            }),
            Err(_) => Store::default(),
        }
    }

    fn save(&self, store: &Store) -> Result<(), String> {
        save_json(&self.path, store)
    }

    pub fn list(&self) -> Vec<Macro> {
        self.load().macros
    }

    /// An enabled macro whose phrase exactly matches this complete utterance.
    pub fn find_enabled(&self, text: &str) -> Option<Macro> {
        let phrase = normalize(text);
        self.load().macros.into_iter().find(|m| m.enabled && m.phrase == phrase)
    }

    /// Scans history and records new suggestions (disabled). Returns the newly suggested macros so
    /// the caller can tell the user once.
    pub fn suggest_from(&self, entries: &[Entry]) -> Vec<Macro> {
        let mut store = self.load();
        let fresh = suggestions(entries, &store.macros);
        if fresh.is_empty() {
            return fresh;
        }
        for m in &fresh {
            if store.macros.len() < MAX_MACROS {
                store.macros.push(m.clone());
            }
        }
        if let Err(e) = self.save(&store) {
            tracing::warn!("could not save macro suggestions: {e}");
            return vec![];
        }
        fresh
    }

    pub fn set_enabled(&self, phrase: &str, enabled: bool) -> Result<(), String> {
        let mut store = self.load();
        if let Some(m) = store.macros.iter_mut().find(|m| m.phrase == phrase) {
            m.enabled = enabled;
        }
        self.save(&store)
    }

    pub fn delete(&self, phrase: &str) -> Result<(), String> {
        let mut store = self.load();
        store.macros.retain(|m| m.phrase != phrase);
        self.save(&store)
    }

    pub fn record_use(&self, phrase: &str, ok: bool) {
        let mut store = self.load();
        if let Some(m) = store.macros.iter_mut().find(|m| m.phrase == phrase) {
            m.uses += 1;
            if !ok {
                m.failures += 1;
            }
            let _ = self.save(&store);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn label(t: &str) -> Option<String> {
        match_builtin(t).map(|h| h.label)
    }

    #[test]
    fn matches_routine_commands() {
        assert_eq!(label("Scroll down.").as_deref(), Some("Scrolled down"));
        assert_eq!(label("please scroll up the page a bit").as_deref(), Some("Scrolled up"));
        assert_eq!(label("go to the top of the page").as_deref(), Some("Top of the page"));
        assert_eq!(label("go back").as_deref(), Some("Went back"));
        assert_eq!(label("zoom in").as_deref(), Some("Zoomed in"));
        assert_eq!(label("next tab").as_deref(), Some("Next tab"));
        assert_eq!(label("open a new tab").as_deref(), Some("New tab"));
        assert_eq!(label("volume up").as_deref(), Some("Volume up"));
        assert_eq!(label("clear the drawings").as_deref(), Some("Cleared drawings"));
        assert_eq!(label("fast mode").as_deref(), Some("Speed: Fast"));
        assert_eq!(label("press page down").as_deref(), Some("Pressed PageDown"));
        assert_eq!(label("Open Notepad").as_deref(), Some("Opened notepad"));
        assert_eq!(label("open youtube.com").as_deref(), Some("Opened youtube.com"));
        assert_eq!(label("minimize").as_deref(), Some("Minimized the window"));
        assert_eq!(label("maximize this window").as_deref(), Some("Maximized the window"));
        assert_eq!(label("minimize paint").as_deref(), Some("Minimized paint"));
        assert_eq!(label("maximize the chrome window").as_deref(), Some("Maximized chrome"));
    }

    #[test]
    fn near_misses_never_fire() {
        for t in [
            "scroll down the list of emails and open the third",
            "scroll down to the reviews",
            "can you scroll down?",
            "don't scroll down",
            "maybe scroll down",
            "why did it scroll down",
            "open the settings and turn on dark mode",
            "open my email",
            "open terminal",
            "open powershell please",
            "press enter",
            "press the blue button",
            "press control shift t",
            "close the tab",
            "close notepad",
            "type hello",
            "send the message",
            "delete that file",
            "go back to the inbox",
            "zoom in on the chart and read it",
            "volume up on the tv in the other room",
            "scroll",
            "open",
            "minimize my losses",
            "minimize paint and open notepad",
            "don't minimize",
            "minimize terminal",
            "",
        ] {
            assert_eq!(match_builtin(t), None, "{t}");
        }
    }

    #[test]
    fn gating_needs_complete_idle_turn() {
        assert!(may_fire(true, true, false, false, false, false));
        assert!(!may_fire(false, true, false, false, false, false), "setting off");
        assert!(!may_fire(true, false, false, false, false, false), "partial fragment");
        assert!(!may_fire(true, true, true, false, false, false), "task running");
        assert!(!may_fire(true, true, false, true, false, false), "approval pending");
        assert!(!may_fire(true, true, false, false, true, false), "stopped");
        assert!(!may_fire(true, true, false, false, false, true), "muted");
    }

    #[test]
    fn dedupe_consumes_once_and_expires() {
        let mut d = Dedupe::default();
        d.mint(Suppress::Scroll { up: false }, 1_000);
        assert!(!d.consume("scroll", &json!({ "direction": "up" }), 1_100), "wrong direction is a new action");
        assert!(d.consume("scroll", &json!({ "direction": "down" }), 1_200));
        assert!(!d.consume("scroll", &json!({ "direction": "down" }), 1_300), "token already spent");
        d.mint(Suppress::Back, 2_000);
        assert!(!d.consume("browser_action", &json!({ "action": "back" }), 2_000 + DEDUPE_WINDOW_MS + 1), "expired");
        d.mint(Suppress::Press("Control+T".into()), 3_000);
        assert!(d.consume("press_keys", &json!({ "keys": "ctrl+t" }), 3_100));
    }

    #[test]
    fn replayable_steps_are_allowlisted() {
        assert_eq!(replayable_step("scroll page down -> Scrolled.").as_deref(), Some("scroll down"));
        assert_eq!(replayable_step("open \"Notepad\" -> Opened Notepad").as_deref(), Some("open \"Notepad\""));
        assert_eq!(replayable_step("navigate \"https://example.com\" -> Loaded").as_deref(), Some("navigate \"https://example.com\""));
        assert_eq!(replayable_step("minimize \"Paint\" -> Minimized").as_deref(), Some("minimize \"Paint\""));
        assert_eq!(replayable_step("minimize \"\" -> Minimized"), None);
        for bad in [
            "click #3 -> Clicked",
            "type #1 \"hello\" enter -> Typed",
            "press Enter -> Pressed",
            "close \"Notepad\" -> Closed",
            "closetab 2 -> Closed",
            "open \"PowerShell\" -> Opened",
            "dialog accept -> Done",
            "scroll #4 down -> Scrolled",
        ] {
            assert_eq!(replayable_step(bad), None, "{bad}");
        }
    }

    fn entry(task: &str, steps: &[&str]) -> Entry {
        Entry { task: task.into(), at: 0, duration_ms: 0, steps: steps.iter().map(|s| s.to_string()).collect(), scopes: vec![] }
    }

    #[test]
    fn macros_suggested_after_three_identical_successes() {
        let steps = ["open \"Notepad\" -> Opened", "press PageDown -> Pressed"];
        let two = vec![entry("open my notes", &steps), entry("Open my notes.", &steps)];
        assert!(suggestions(&two, &[]).is_empty(), "two repetitions are not enough");
        let mut three = two.clone();
        three.push(entry("please open my notes", &steps));
        let s = suggestions(&three, &[]);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].phrase, "open my notes");
        assert!(!s[0].enabled, "suggestions start disabled until the user enables them");
        assert_eq!(s[0].seen, 3);
        // Already known: not suggested again.
        assert!(suggestions(&three, &s).is_empty());
        // A different step sequence does not count toward the same macro.
        let mixed = vec![entry("open my notes", &steps), entry("open my notes", &steps), entry("open my notes", &["open \"Calculator\" -> Opened"])];
        assert!(suggestions(&mixed, &[]).is_empty());
        // Non-replayable steps never become macros, however often repeated.
        let clicky = vec![entry("do the thing", &["click #2 -> Clicked"]); 3];
        assert!(suggestions(&clicky, &[]).is_empty());
        // Built-ins need no macro.
        let builtin = vec![entry("scroll down", &["scroll page down -> Scrolled"]); 3];
        assert!(suggestions(&builtin, &[]).is_empty());
    }

    #[test]
    fn macro_store_roundtrip_and_enable() {
        let path = std::env::temp_dir().join(format!("ottoman-macros-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let macros = Macros::open_at(&path);
        let steps = ["open \"Notepad\" -> Opened"];
        let entries = vec![entry("open my notes", &steps); 3];
        assert_eq!(macros.suggest_from(&entries).len(), 1);
        assert!(macros.find_enabled("open my notes").is_none(), "disabled until enabled");
        macros.set_enabled("open my notes", true).unwrap();
        assert_eq!(macros.find_enabled("Please open my notes.").unwrap().steps, vec!["open \"Notepad\"".to_string()]);
        macros.record_use("open my notes", false);
        assert_eq!(macros.list()[0].failures, 1);
        macros.delete("open my notes").unwrap();
        assert!(macros.list().is_empty());
        let _ = std::fs::remove_file(&path);
    }
}
