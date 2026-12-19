//! Instant commands: a few short requests ("scroll down", "go back", "press enter", "open Notepad") become command
//! lines without a planner turn. They run through `Hands` like any planner line, so every safety gate still applies.
//! Anything longer, or that reads like a task ("open the settings and turn on dark mode"), goes to the planner.

use std::sync::LazyLock;

use regex::Regex;

static POLITE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:please\s+|hey\s+ottoman[,\s]+|ottoman[,\s]+|can you\s+|could you\s+)+").unwrap());
static SCROLL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^scroll\s+(up|down)(?:\s+(?:the|this)\s+page)?(?:\s+(?:a\s+(?:little\s+)?bit|a\s+little|more|again))?$").unwrap());
static EDGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:scroll|go)\s+to\s+(?:the\s+)?(top|bottom)(?:\s+of\s+(?:the|this)\s+page)?$").unwrap());
static BACK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:go\s+)?back(?:\s+a\s+page)?$").unwrap());
static PRESS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:press|hit)\s+(?:the\s+)?([a-z0-9+ ]{1,30}?)(?:\s+key)?$").unwrap());
static OPEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:open|launch|start)\s+(?:the\s+)?([\w .'&+/:-]{1,60}?)(?:\s+app)?$").unwrap());
// Words that make a phrase a task for the planner rather than one command.
static TASKY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(and|then|in|into|on|to|with|for|from|about|after|before|so|that|which|if)\b|[,;!?]").unwrap());

/// Command lines for an instant request, or None to let the planner handle it.
pub fn lines(task: &str) -> Option<Vec<String>> {
    let t = task.trim().trim_end_matches(['.', '!']).trim();
    let t = POLITE.replace(t, "");
    let t = t.trim().trim_end_matches(" please").trim();
    if let Some(c) = SCROLL.captures(t) {
        return Some(vec![format!("scroll {}", c[1].to_lowercase())]);
    }
    if let Some(c) = EDGE.captures(t) {
        return Some(vec![format!("press {}", if c[1].eq_ignore_ascii_case("top") { "Home" } else { "End" })]);
    }
    if BACK.is_match(t) {
        return Some(vec!["back".into()]);
    }
    if TASKY.is_match(t) {
        return None;
    }
    if let Some(c) = PRESS.captures(t) {
        return key(&c[1]).map(|k| vec![format!("press {k}")]);
    }
    if let Some(c) = OPEN.captures(t) {
        let name = c[1].trim();
        // "open a new tab", "open my email": descriptions, not names.
        if name.split_whitespace().next().is_some_and(|w| ["a", "an", "my", "some", "this", "that", "new"].contains(&w.to_lowercase().as_str())) {
            return None;
        }
        return Some(vec![format!("open {}", serde_json::to_string(name).ok()?)]);
    }
    None
}

/// A spoken key chord in the planner's key names ("control shift s" -> "Control+Shift+S"), or None.
fn key(spoken: &str) -> Option<String> {
    let parts: Vec<String> = spoken
        .to_lowercase()
        .replace('+', " ")
        .replace("page down", "pagedown")
        .replace("page up", "pageup")
        .split_whitespace()
        .map(|w| {
            match w {
                "enter" | "return" => "Enter",
                "tab" => "Tab",
                "escape" | "esc" => "Escape",
                "backspace" => "Backspace",
                "delete" | "del" => "Delete",
                "space" | "spacebar" => "Space",
                "home" => "Home",
                "end" => "End",
                "pagedown" => "PageDown",
                "pageup" => "PageUp",
                "up" => "ArrowUp",
                "down" => "ArrowDown",
                "left" => "ArrowLeft",
                "right" => "ArrowRight",
                "control" | "ctrl" => "Control",
                "shift" => "Shift",
                "alt" => "Alt",
                other => return other.to_uppercase(),
            }
            .to_string()
        })
        .collect();
    let combo = parts.join("+");
    let valid = !parts.is_empty() && parts.len() <= 4 && crate::input::parse_key(&combo).is_ok();
    // A lone letter is a word the user wants typed, not a key to press.
    (valid && !(parts.len() == 1 && parts[0].chars().count() == 1)).then_some(combo)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(t: &str) -> Option<String> {
        lines(t).map(|l| l.join("\n"))
    }

    #[test]
    fn matches_short_requests() {
        assert_eq!(one("Scroll down."), Some("scroll down".into()));
        assert_eq!(one("please scroll up the page a bit"), Some("scroll up".into()));
        assert_eq!(one("Go to the top of the page"), Some("press Home".into()));
        assert_eq!(one("go back"), Some("back".into()));
        assert_eq!(one("press enter"), Some("press Enter".into()));
        assert_eq!(one("Press control shift t"), Some("press Control+Shift+T".into()));
        assert_eq!(one("press the page down key"), Some("press PageDown".into()));
        assert_eq!(one("Open Notepad"), Some("open \"Notepad\"".into()));
        assert_eq!(one("open youtube.com"), Some("open \"youtube.com\"".into()));
    }

    #[test]
    fn leaves_tasks_to_the_planner() {
        for t in [
            "open the settings and turn on dark mode",
            "open a new tab",
            "open my email",
            "scroll down to the reviews",
            "press the blue button",
            "press a",
            "type hello",
            "search for cats",
            "open Notepad, then type hi",
            "go back to the inbox",
        ] {
            assert_eq!(one(t), None, "{t}");
        }
    }
}
