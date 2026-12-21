//! Settings in `%APPDATA%\Ottoman\config.toml` (written with defaults on first run; the tray's Settings window picks
//! the models), plus the API key from the environment or `.env`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::motion::Speed;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Decider {
    /// Ask the decision model whether an unflagged action is irreversible; a "yes" asks the user too.
    pub risk: bool,
    /// Let the decision model read the user's spoken answer to an approval (the "no" regex still wins).
    pub approval: bool,
    /// After each action, ask whether the screen shows it worked; the answer goes back to the model.
    pub check: bool,
}

impl Default for Decider {
    fn default() -> Self {
        Self { risk: true, approval: true, check: true }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    /// Gemini Live model that talks with the user.
    pub model: String,
    /// Deprecated: the planner model is gone (single brain). Kept so old config.toml files still load;
    /// ignored and no longer written back.
    #[serde(skip_serializing)]
    pub planner_model: String,
    /// Gemini Decisions API model.
    pub decision_model: String,
    pub voice: String,
    pub user_name: String,
    /// Highlight the target and show a "working" glow in web pages. (Ottoman has one pointer everywhere now —
    /// the desktop pointer; this only controls the in-page highlight/glow/pill.)
    pub show_cursor: bool,
    /// The user allowed real mouse and keyboard input (asked once).
    pub drive_consent: bool,
    pub decider: Decider,
    /// Show the floating orb at the top of the screen (drag it anywhere; click to talk, right-click to stop).
    pub orb: bool,
    /// Where the orb was dragged to (screen pixels); unset means top centre.
    pub orb_x: Option<i32>,
    pub orb_y: Option<i32>,
    /// Ctrl+Shift+Space: hold to talk (mic only while held) instead of press to start and stop.
    pub hold_to_talk: bool,
    /// Echo cancellation on the mic, so the user can talk over Ottoman; off falls back to muting the mic while it speaks.
    pub echo_cancel: bool,
    /// Ottoman's own pointer: one teal arrow with a white rim that glides to each control it acts on, in desktop
    /// apps and over Chrome alike. It stays on screen, resting where Ottoman last acted.
    pub pointer: bool,
    /// How brisk Ottoman's hands feel: glide time, hover dwell, typing cadence and action pacing.
    pub speed: Speed,
    /// Thinking level for extended-thinking Live models: "LOW" (snappy voice replies, default) or
    /// "MEDIUM" (more deliberation, slower). Ignored by non-thinking models.
    pub thinking: String,
    /// Click and press keys in apps with window messages (the user's mouse stays put) before asking for real input.
    pub background_input: bool,
    /// Save facts the user asks Ottoman to remember, and learn from past successful tasks (history, precedent,
    /// routines). Off writes neither store and injects neither hint.
    pub remember: bool,
    /// Opt-in ambient awareness: track the foreground app and window title (no screenshots or audio) so Ottoman can
    /// answer "continue what I was doing". Off by default.
    pub ambient: bool,
    /// While a task runs, stream the screen to the Live model (one diff-gated frame per second) so it watches
    /// pages load and actions land instead of waiting for the next observation. Never while a password field is
    /// focused, a dialog is open, a blocked app is in front, or no task is running.
    pub live_frames: bool,
    /// Let Ottoman draw on the screen (circles, arrows, highlights, labels) to show or teach instead of clicking.
    /// The drawings are click-through, expire on their own, and are excluded from Ottoman's own captures.
    pub annotations: bool,
    /// Push compact perception deltas (page navigated/changed, dialog opened, focus/app switched, screen
    /// changed) to the Live model while a task runs, so it notices changes without a full observation.
    /// Never content from password fields, dialogs, or blocked apps.
    pub perception_updates: bool,
    /// Routine commands ("scroll down", "go back", "open Notepad") and user-enabled macros run locally
    /// instead of costing a model round trip. Only reversible allowlisted actions, still through every
    /// safety gate; anything else goes to the model as before.
    pub reflexes: bool,
    /// Offer `run_steps` (batched steps in one call). Not in Settings: the benchmark turns it off for a baseline.
    pub batch_steps: bool,
    /// Check a "done" claim against a fresh screenshot before the task completes. Not in Settings: the benchmark
    /// turns it off for a baseline.
    pub done_check: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            model: "gemini-3.8-live".into(),
            planner_model: "gemini-3.8-flash".into(),
            decision_model: "gemini-decision-2".into(),
            voice: "Achird".into(),
            user_name: String::new(),
            show_cursor: true,
            drive_consent: false,
            decider: Decider::default(),
            orb: true,
            orb_x: None,
            orb_y: None,
            hold_to_talk: false,
            echo_cancel: true,
            pointer: true,
            speed: Speed::Fast,
            thinking: "LOW".into(),
            background_input: true,
            remember: true,
            ambient: false,
            live_frames: true,
            annotations: true,
            perception_updates: true,
            reflexes: true,
            batch_steps: true,
            done_check: true,
        }
    }
}

pub fn dir() -> PathBuf {
    std::env::var("APPDATA").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir()).join("Ottoman")
}

pub fn path() -> PathBuf {
    dir().join("config.toml")
}

impl Config {
    /// Reads the file (creating it with defaults), ignoring environment overrides.
    pub fn load_file() -> Self {
        let p = path();
        match std::fs::read_to_string(&p) {
            Ok(t) => toml::from_str(&t).unwrap_or_else(|e| {
                tracing::warn!("config.toml is invalid, using defaults: {e}");
                Config::default()
            }),
            Err(_) => {
                let c = Config::default();
                let _ = c.save();
                c
            }
        }
    }

    /// Reads the file (creating it with defaults). `GEMINI_MODEL` seeds the Live model on the first run only;
    /// after that the Settings window owns `model`, so a stale environment variable cannot override it.
    pub fn load() -> Self {
        let first_run = !path().exists();
        let mut c = Self::load_file();
        if first_run
            && let Ok(m) = std::env::var("GEMINI_MODEL")
            && !m.trim().is_empty()
        {
            c.model = m;
            let _ = c.save();
        }
        c
    }

    pub fn save(&self) -> Result<(), String> {
        std::fs::create_dir_all(dir()).map_err(|e| e.to_string())?;
        let text = format!(
            "# Ottoman settings. Changes apply to the next conversation (tray: New conversation).\n{}",
            toml::to_string_pretty(self).map_err(|e| e.to_string())?
        );
        std::fs::write(path(), text).map_err(|e| e.to_string())
    }
}

/// The Gemini API key: the one saved in Settings, else `GEMINI_API_KEY` (setx or, when developing, .env).
pub fn api_key() -> Result<String, String> {
    saved_key()
        .or_else(|| std::env::var("GEMINI_API_KEY").ok())
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .ok_or("No Gemini API key yet. Add yours in Settings → Models, then restart Ottoman.".into())
}

/// Where the key saved in Settings lives: encrypted with Windows DPAPI for this user, outside config.toml.
fn key_path() -> PathBuf {
    dir().join("gemini.key")
}

/// The key saved in Settings, if any and readable by this Windows user.
pub fn saved_key() -> Option<String> {
    let bytes = unprotect(&std::fs::read(key_path()).ok()?).ok()?;
    String::from_utf8(bytes).ok().filter(|k| !k.trim().is_empty())
}

/// Saves the key from Settings (encrypted); an empty key removes the saved one.
pub fn save_key(key: &str) -> Result<(), String> {
    let key = key.trim();
    if key.is_empty() {
        return match std::fs::remove_file(key_path()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        };
    }
    if key.chars().any(|c| c.is_whitespace() || c.is_control()) || key.len() > 200 {
        return Err("That does not look like an API key.".into());
    }
    std::fs::create_dir_all(dir()).map_err(|e| e.to_string())?;
    std::fs::write(key_path(), protect(key.as_bytes())?).map_err(|e| e.to_string())
}

/// Encrypts with DPAPI for the current Windows user (no UI).
fn protect(data: &[u8]) -> Result<Vec<u8>, String> {
    dpapi(data, true)
}

fn unprotect(data: &[u8]) -> Result<Vec<u8>, String> {
    dpapi(data, false)
}

fn dpapi(data: &[u8], encrypt: bool) -> Result<Vec<u8>, String> {
    use windows::Win32::{
        Foundation::{HLOCAL, LocalFree},
        Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData},
    };
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let mut out = CRYPT_INTEGER_BLOB::default();
    // SAFETY: DPAPI reads `input` and allocates `out`, which we copy and free with LocalFree.
    unsafe {
        if encrypt {
            CryptProtectData(&input, windows::core::w!("Ottoman Gemini key"), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        } else {
            CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        }
        .map_err(|e| e.to_string())?;
        let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(out.pbData as *mut _)));
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_key_round_trips_through_dpapi_and_is_not_plain_text() {
        let sealed = protect(b"AIza-test-key").unwrap();
        assert!(!sealed.windows(13).any(|w| w == b"AIza-test-key"), "stored encrypted");
        assert_eq!(unprotect(&sealed).unwrap(), b"AIza-test-key");
        assert!(unprotect(b"not dpapi").is_err());
    }

    #[test]
    fn missing_keys_take_defaults() {
        let c: Config = toml::from_str("voice = \"Puck\"\n[decider]\nrisk = false\n").unwrap();
        assert_eq!(c.voice, "Puck");
        assert_eq!(c.model, Config::default().model);
        assert!(!c.decider.risk && c.decider.approval);
        assert!(c.remember);
        assert!(!c.ambient);
        assert!(c.live_frames && c.annotations && c.perception_updates && c.reflexes, "live frames, annotations, perception updates and reflexes default on");
        let back: Config = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        assert_eq!(back, c);
    }
}
