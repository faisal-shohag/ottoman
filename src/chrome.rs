//! Finding and attaching to the user's own Chrome. Chrome 136+ refuses `--remote-debugging-port` on the real
//! profile, so Ottoman relies on the user enabling chrome://inspect/#remote-debugging, which makes Chrome write
//! `User Data\DevToolsActivePort`. Agent tabs open in the user's window via `chrome.exe --profile-directory`.

use std::{
    net::TcpStream,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const REMOTE_DEBUGGING_OFF: &str = "Chrome remote debugging is off. In Chrome, open chrome://inspect/#remote-debugging and turn on \"Allow remote debugging\", then ask again. Tell the user exactly this.";
pub const REFUSED_403: &str =
    "Chrome refused the remote-debugging connection (403). Fully quit Chrome, reopen it, and click Allow when Chrome asks. Tell the user this.";
pub const CONNECT_PROMPT: &str =
    "Chrome did not answer. If Chrome is showing \"Allow remote debugging?\", click Allow there, then ask again. Tell the user exactly this.";

pub fn nonce() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    format!("{:x}", h.finish())
}

pub fn find_chrome() -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("CHROME_PATH") {
        return Ok(p.into());
    }
    let mut candidates = vec![];
    for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Ok(base) = std::env::var(var) {
            candidates.push(Path::new(&base).join("Google/Chrome/Application/chrome.exe"));
        }
    }
    // Installs elsewhere register an App Path.
    for root in ["HKCU", "HKLM"] {
        let out = Command::new("reg")
            .args(["query", &format!(r"{root}\Software\Microsoft\Windows\CurrentVersion\App Paths\chrome.exe"), "/ve"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        if let Ok(o) = out {
            let text = String::from_utf8_lossy(&o.stdout);
            if let Some(p) = text.lines().find_map(|l| l.split("REG_SZ").nth(1)) {
                candidates.push(p.trim().trim_matches('"').into());
            }
        }
    }
    candidates.into_iter().find(|p| p.exists()).ok_or_else(|| "Chrome not found. Set CHROME_PATH in the environment or .env.".into())
}

pub fn user_data_dir() -> Result<PathBuf, String> {
    let base = std::env::var("LOCALAPPDATA").map_err(|_| "LOCALAPPDATA is not set")?;
    Ok(Path::new(&base).join("Google/Chrome/User Data"))
}

/// Reads `<profile>/DevToolsActivePort` and returns the browser WebSocket URL if Chrome is listening.
pub fn active_ws_url(user_data: &Path) -> Option<String> {
    parse_active_port(&std::fs::read_to_string(user_data.join("DevToolsActivePort")).ok()?).filter(|url| {
        let port = url.trim_start_matches("ws://127.0.0.1:").split('/').next().unwrap_or("");
        format!("127.0.0.1:{port}").parse().is_ok_and(|a| TcpStream::connect_timeout(&a, Duration::from_millis(300)).is_ok())
    })
}

pub fn parse_active_port(text: &str) -> Option<String> {
    let mut lines = text.lines();
    let port = lines.next()?.trim();
    let path = lines.next()?.trim();
    port.parse::<u16>().ok()?;
    Some(format!("ws://127.0.0.1:{port}{path}"))
}

pub struct Profile {
    pub dir: String,
    pub name: String,
}

/// The user's Chrome profiles, from `User Data/Local State`, and the last used one.
pub fn profiles() -> Result<(String, Vec<Profile>), String> {
    let text = std::fs::read_to_string(user_data_dir()?.join("Local State")).map_err(|e| format!("Cannot read Chrome profiles: {e}"))?;
    let state: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let p = &state["profile"];
    let list = p["info_cache"]
        .as_object()
        .map(|m| m.iter().map(|(dir, v)| Profile { dir: dir.clone(), name: v["name"].as_str().unwrap_or(dir).to_string() }).collect())
        .unwrap_or_default();
    Ok((p["last_used"].as_str().unwrap_or("Default").to_string(), list))
}

/// Profile directory for a name the user said ("britto", "Person 1").
pub fn find_profile(name: &str) -> Result<String, String> {
    let (_, list) = profiles()?;
    let q = name.trim().to_lowercase();
    list.iter()
        .find(|p| p.name.to_lowercase() == q || p.dir.to_lowercase() == q)
        .or_else(|| list.iter().find(|p| p.name.to_lowercase().contains(&q)))
        .map(|p| p.dir.clone())
        .ok_or_else(|| format!("No Chrome profile named \"{name}\". Profiles: {}", list.iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(", ")))
}

pub fn chrome_running() -> bool {
    // Match the image name, not a substring: "chrome.exe" can appear in a window title.
    Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq chrome.exe", "/NH", "/FO", "CSV"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_lowercase().lines().any(|l| l.starts_with("\"chrome.exe\"")))
        .unwrap_or(false)
}

fn open_in_chrome(args: &[String]) -> Result<(), String> {
    Command::new(find_chrome()?).args(args).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(|_| ()).map_err(|e| format!("Failed to start Chrome: {e}"))
}

/// Opens the agent's marker tab in `profile`. Without `--new-window`, Chrome adds it as a tab to that profile's
/// last active window and only opens a window when the profile has none.
///
/// `about:blank#ottoman-<nonce>` is no good here: Chrome turns it into `chrome://newtab/` and drops the nonce, so
/// the tab could never be recognised. A tiny data page keeps its fragment in the target URL.
pub fn open_tab(profile: &str, nonce: &str) -> Result<(), String> {
    open_in_chrome(&[format!("--profile-directory={profile}"), tab_url(nonce)])
}

fn tab_url(nonce: &str) -> String {
    format!("data:text/html,<title>Ottoman</title>#ottoman-{nonce}")
}

/// Finds the user's Chrome for `profile` (or the last-used one) and returns the browser WebSocket URL, the profile
/// and, when Chrome had to be started with the agent's first tab, that tab's nonce. A running Chrome gets no tab
/// up front: Ottoman starts in the tab the user is looking at and opens its own only to load a page.
pub fn connect(profile: Option<String>) -> Result<(String, String, Option<String>), String> {
    let dir = user_data_dir()?;
    let live = active_ws_url(&dir);
    let enable = || {
        // Best effort: show the setting page; the error text tells the user where to go either way.
        let _ = open_in_chrome(&["chrome://inspect/#remote-debugging".into()]);
        Err(REMOTE_DEBUGGING_OFF.to_string())
    };
    if chrome_running() && live.is_none() {
        return enable();
    }
    let profile = profile.unwrap_or_else(|| profiles().map(|p| p.0).unwrap_or_else(|_| "Default".into()));
    if let Some(ws) = live {
        return Ok((ws, profile, None));
    }
    let n = nonce();
    open_tab(&profile, &n)?;
    // Chrome was just started; give it time to come up and publish its debugging port.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        if let Some(ws) = active_ws_url(&dir) {
            return Ok((ws, profile, Some(n)));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    enable()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_devtools_active_port() {
        assert_eq!(parse_active_port("9222\n/devtools/browser/abc\n").as_deref(), Some("ws://127.0.0.1:9222/devtools/browser/abc"));
        assert_eq!(parse_active_port("x\n/y"), None);
        assert_eq!(parse_active_port("9222"), None);
    }

    #[test]
    fn tab_url_keeps_the_nonce() {
        assert!(tab_url("abc123").contains("#ottoman-abc123"));
        assert!(!tab_url("abc123").starts_with("about:"));
        assert!(crate::cdp::is_blank_agent_tab(&tab_url("abc123")) && crate::cdp::is_blank_agent_tab("about:blank#ottoman-1"));
        assert!(!crate::cdp::is_blank_agent_tab("https://example.com/#ottoman-1") && !crate::cdp::is_blank_agent_tab("about:blank"));
    }
}
