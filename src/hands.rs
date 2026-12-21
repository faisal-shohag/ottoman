//! The executor's hands: builds the current view (windows list, [ref] lines, screenshot) and runs one command at a
//! time on the right surface: a Chrome tab over CDP, a desktop app window over UI Automation, or the whole screen.
//! Every action passes the safety gates first; real mouse and keyboard need the user's one-time consent.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::{
    browser::{Outcome, Web},
    cdp::{Browser, Opener},
    chrome,
    commands::{Cmd, Shot, Target},
    config::Config,
    desktop::{self, AppSnap, Desktop, NEEDS_DRIVE},
    files,
    frames::FrameGate,
    input, pointer,
    safety::{self, Abort, Gate, Takeover},
};

/// What the model is looking at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Focus {
    Web,
    App(isize),
    /// The whole primary screen (no readable window chosen).
    Screen,
}

/// One look at the screen for the model.
pub struct View {
    pub text: String,
    pub frame: Option<Vec<u8>>,
}

pub enum Step {
    /// Result text to feed back; `ok` false stops the batch.
    Did {
        ok: bool,
        text: String,
    },
    Say(String),
    Ask(String),
    Done(String),
}

/// What is structurally on screen (see [`Hands::shape`]). `front` 0 means "not tracked" or one of Ottoman's own
/// windows.
#[derive(Clone, Debug, PartialEq)]
pub struct Shape {
    pub place: String,
    pub dialog: bool,
    pub front: isize,
}

impl Shape {
    /// Why the screen is structurally different from `before`, if it is: a batch planned on `before` must stop.
    pub fn changed_from(&self, before: &Shape) -> Option<&'static str> {
        if self.place != before.place {
            Some("the page or window changed")
        } else if self.dialog && !before.dialog {
            Some("a dialog opened")
        } else if self.front != 0 && before.front != 0 && self.front != before.front {
            Some("another window came to the front")
        } else {
            None
        }
    }
}

pub struct Hands {
    pub cfg: Arc<Mutex<Config>>,
    pub gate: Arc<Gate>,
    pub abort: Arc<Abort>,
    pub takeover: Arc<Takeover>,
    desktop: Desktop,
    web: Option<Web>,
    focus: Focus,
    app: Option<AppSnap>,
    /// Screen rectangle of the last app or screen frame, for X Y points.
    shot_rect: Option<(isize, (i32, i32, i32, i32))>,
    last_frame: Option<Vec<u8>>,
    /// Test/e2e hook: attach to this CDP URL instead of the user's Chrome.
    cdp_url: Option<String>,
    /// Actions that already failed or changed nothing, until something works. Stops the model from clicking the
    /// same dead button over and over.
    fruitless: HashMap<String, u8>,
    /// Last observed view text and focus, for the bounded "what changed" diff in the next view.
    last_view: Option<(Focus, String)>,
    /// Task id this Hands focus was begun for (structured tools call `ensure_task` per task).
    tool_task_id: Option<u64>,
    /// Workspace picture (app, page, editor kind, selection, recent actions) used for context-aware policy
    /// and reference hints. Shared with the voice session so both see the same active workspace.
    pub workspace: Arc<Mutex<crate::workspace::WorkspaceContext>>,
    /// Capture permission for the live frame streamer: set whenever a password field is focused or a dialog is
    /// open, so streaming never captures what an observation screenshot would refuse.
    frame_gate: FrameGate,
    /// Perception bus handed to the browser when it connects (navigation/DOM/dialog deltas).
    perception: Option<crate::perception::Bus>,
}

fn failed(text: &str) -> bool {
    text.starts_with("Not clicked")
        || text.starts_with("Not done")
        || text.starts_with("User declined")
        || text.contains("NOTHING CHANGED")
        || text.contains("window looks the same")
        || text.contains("User declined:")
}

impl Hands {
    pub fn new(cfg: Arc<Mutex<Config>>, gate: Arc<Gate>, abort: Arc<Abort>, takeover: Arc<Takeover>) -> Self {
        Self {
            cfg,
            gate,
            abort,
            desktop: Desktop::start(takeover.clone()),
            takeover,
            web: None,
            focus: Focus::Screen,
            app: None,
            shot_rect: None,
            last_frame: None,
            cdp_url: std::env::var("OTTOMAN_CDP_URL").ok().filter(|s| !s.is_empty()),
            fruitless: HashMap::new(),
            last_view: None,
            tool_task_id: None,
            workspace: Arc::new(Mutex::new(crate::workspace::WorkspaceContext::new())),
            frame_gate: FrameGate::new(),
            perception: None,
        }
    }

    /// Shares the frame gate with the Live session's streamer.
    pub fn with_frame_gate(mut self, gate: FrameGate) -> Self {
        self.frame_gate = gate;
        self
    }

    pub fn frame_gate(&self) -> FrameGate {
        self.frame_gate.clone()
    }

    /// Shares the perception bus with the browser source.
    pub fn with_perception(mut self, bus: crate::perception::Bus) -> Self {
        self.perception = Some(bus);
        self
    }

    /// Drives the Chrome at this CDP URL (tests, or a dedicated Chrome) instead of the user's.
    pub fn with_cdp(mut self, url: String) -> Self {
        self.cdp_url = Some(url);
        self
    }

    /// Shares a workspace context with the voice session so both see the same active app/page/selection.
    pub fn with_workspace(mut self, workspace: Arc<Mutex<crate::workspace::WorkspaceContext>>) -> Self {
        self.workspace = workspace;
        self
    }

    /// A new user request: clean slate for the "failed twice" memory, and start from what is in front.
    pub fn begin(&mut self) {
        self.fruitless.clear();
        self.last_view = None;
        {
            let c = self.cfg.lock().unwrap();
            desktop::set_background(c.background_input);
            pointer::set_enabled(c.pointer);
        }
        if self.cdp_url.is_some() {
            self.focus = Focus::Web;
            return;
        }
        let fg = desktop::foreground();
        let (exe, _, _) = desktop::exe_and_elevation(fg);
        self.focus = if exe.eq_ignore_ascii_case("chrome.exe") { Focus::Web } else { Focus::App(fg) };
    }

    /// Begins the view for a new runtime task (keeps focus in step with the user's foreground app).
    pub fn ensure_task(&mut self, task_id: u64) {
        if self.tool_task_id != Some(task_id) {
            self.tool_task_id = Some(task_id);
            self.begin();
        }
    }

    pub fn focus(&self) -> Focus {
        self.focus
    }

    fn show_cursor(&self) -> bool {
        self.cfg.lock().unwrap().show_cursor
    }

    /// The browser, connecting (or reconnecting after Chrome closed) first. A profile name switches profiles.
    async fn web(&mut self, profile: Option<&str>) -> Result<&mut Web, String> {
        let dir = match profile {
            Some(p) => Some(
                tokio::task::spawn_blocking({
                    let p = p.to_string();
                    move || chrome::find_profile(&p)
                })
                .await
                .map_err(|e| e.to_string())??,
            ),
            None => None,
        };
        let alive = self.web.as_ref().is_some_and(|w| !w.b.cdp.closed());
        if !alive {
            self.web = None;
            let b = match &self.cdp_url {
                Some(url) => Browser::connect(url, Opener::Cdp, None).await?,
                None => {
                    let (ws, profile, nonce) = tokio::task::spawn_blocking(move || chrome::connect(dir)).await.map_err(|e| e.to_string())??;
                    Browser::connect(&ws, Opener::Chrome { profile }, nonce).await.map_err(|e| {
                        if e.contains("403") {
                            chrome::REFUSED_403.to_string()
                        } else if e.contains("no answer") {
                            chrome::CONNECT_PROMPT.to_string()
                        } else {
                            e
                        }
                    })?
                }
            };
            self.web = Some(Web::new(b, self.show_cursor()));
        } else if let Some(dir) = dir {
            // The one debugging connection sees every profile: open a tab in that profile's window.
            let w = self.web.as_mut().unwrap();
            if w.b.profile().as_deref() != Some(dir.as_str()) {
                w.b.set_opener(Opener::Chrome { profile: dir });
                w.b.new_tab("about:blank").await?;
            }
        } else {
            self.web.as_ref().unwrap().b.ensure_window().await?;
        }
        let w = self.web.as_mut().unwrap();
        w.show_cursor = self.cfg.lock().unwrap().show_cursor;
        // Only with the setting on: the in-page mutation observer is not installed while it is off.
        if self.cfg.lock().unwrap().perception_updates
            && let Some(bus) = &self.perception
        {
            w.b.set_perception(bus.clone());
        }
        Ok(w)
    }

    /// Builds the model's view of the current focus. Never fails: problems become text.
    pub async fn observe(&mut self) -> View {
        let mut text = String::new();
        if let Ok(list) = tokio::task::spawn_blocking(desktop::windows).await.map_err(|e| e.to_string()).and_then(|r| r) {
            text += "Open windows (front first):\n";
            for w in list.iter().take(15) {
                let blocked = desktop::blocked(&w.app) || desktop::blocked(&w.title);
                text += &format!("- \"{}\" ({}){}\n", w.title, w.app, if blocked { " off limits" } else { "" });
            }
        }
        let (view, frame) = match self.focus {
            Focus::Web => self.observe_web().await,
            Focus::App(h) => self.observe_app(h).await,
            Focus::Screen => self.observe_screen(),
        };
        // Keep the workspace picture in step with what was just observed.
        let app_focused = match self.focus {
            Focus::App(_) => self.desktop.focused().await.ok().map(|f| crate::workspace::ElementInfo {
                label: if f.name.is_empty() { "text box".into() } else { f.name.clone() },
                kind: if f.password {
                    "password".into()
                } else if f.text_entry {
                    "textbox".into()
                } else {
                    "control".into()
                },
            }),
            _ => None,
        };
        {
            let mut ws = self.workspace.lock().unwrap_or_else(|e| e.into_inner());
            match self.focus {
                Focus::Web => {
                    if let Some(w) = &self.web {
                        let (title, url, editor, sensitive) = w.page_info();
                        let (focused, selected) = w.page_context();
                        ws.observe_web(&title, &url, editor, sensitive, focused, selected);
                    }
                }
                Focus::App(h) => {
                    if let Some(a) = &self.app {
                        let editor = crate::workspace::known_desktop_editor(&a.exe, &a.window);
                        let app = crate::workspace::AppInfo { name: a.window.clone(), exe: a.exe.clone(), hwnd: h };
                        let focused = app_focused.clone();
                        ws.observe_app(&app, &a.window, editor, focused);
                    }
                }
                Focus::Screen => ws.observe_screen(),
            }
        }
        let diff = match &self.last_view {
            Some((f, prev)) if *f == self.focus => crate::snapshot::changed(prev, &view, 12),
            _ => None,
        };
        let change_for_ws = diff.clone();
        self.last_view = Some((self.focus, view.clone()));
        if let Some(d) = diff {
            text += &format!("\n{d}\n");
        }
        text += &format!("\nCurrent view:\n{view}");
        self.workspace.lock().unwrap_or_else(|e| e.into_inner()).record_view(&text, change_for_ws);
        self.last_frame = frame.clone();
        View { text, frame }
    }

    /// The `[ref]` line from the latest view, if it still exists in the current observation.
    pub fn inspect_ref(&self, r: usize) -> Option<String> {
        let prefix = format!("[{r}] ");
        let ws = self.workspace.lock().unwrap_or_else(|e| e.into_inner());
        ws.view_full.lines().find(|l| l.trim_start().starts_with(&prefix)).map(|l| l.trim().to_string())
    }

    /// Visible view lines matching `query`, bounded.
    pub fn search_view(&self, query: &str, limit: usize) -> Vec<String> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return vec![];
        }
        let ws = self.workspace.lock().unwrap_or_else(|e| e.into_inner());
        ws.view_full
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && l.to_lowercase().contains(&q))
            .take(limit.max(1))
            .map(|l| crate::memory::clip_chars(l, 200))
            .collect()
    }

    pub fn workspace_json(&self) -> serde_json::Value {
        self.workspace.lock().unwrap_or_else(|e| e.into_inner()).snapshot_json()
    }

    pub fn observation_id(&self) -> u64 {
        self.workspace.lock().unwrap_or_else(|e| e.into_inner()).observation_id
    }

    /// Id of the last recorded view; refs carrying it are still current until a new view is recorded.
    pub fn view_id(&self) -> u64 {
        self.workspace.lock().unwrap_or_else(|e| e.into_inner()).view_id
    }

    /// A cheap fingerprint of what is structurally in front, without re-reading the page or window (which would
    /// renumber web refs): the page URL and whether a page dialog is open, or the app and the foreground window.
    pub async fn shape(&self) -> Shape {
        match self.focus {
            Focus::Web => match &self.web {
                Some(w) => Shape { place: format!("web {}", w.b.url().await), dialog: w.b.dialog().is_some(), front: 0 },
                None => Shape { place: "web".into(), dialog: false, front: 0 },
            },
            // CDP drives a page whatever is in front, so the front window only counts for apps and the screen.
            Focus::App(h) => Shape { place: format!("app {h}"), dialog: false, front: desktop::foreground_other() },
            Focus::Screen => Shape { place: "screen".into(), dialog: false, front: desktop::foreground_other() },
        }
    }

    pub fn has_view(&self) -> bool {
        !self.workspace.lock().unwrap_or_else(|e| e.into_inner()).view_full.is_empty()
    }

    async fn observe_web(&mut self) -> (String, Option<Vec<u8>>) {
        let gate = self.frame_gate.clone();
        let w = match self.web(None).await {
            Ok(w) => w,
            Err(e) => return (format!("Chrome is not available: {e}"), None),
        };
        let notice = w.b.take_notice();
        let look = match w.look().await {
            Ok(t) => t,
            Err(e) => return (format!("Cannot read the page: {e}"), None),
        };
        // A frame of a page whose focused field is a password could show what the user types.
        let blocked = w.b.dialog().is_some() || password_focused(w).await;
        gate.set_blocked(blocked);
        let frame = if blocked { None } else { w.frame().await.ok() };
        let notice = if notice.is_empty() { String::new() } else { format!("{notice}\n") };
        (format!("{notice}Chrome tab:\n{look}"), frame)
    }

    async fn observe_app(&mut self, hwnd: isize) -> (String, Option<Vec<u8>>) {
        let snap = match self.desktop.target(hwnd).await {
            Ok(s) => s,
            Err(e) => {
                self.focus = Focus::Screen;
                let (v, f) = self.observe_screen();
                return (format!("({e})\n{v}"), f);
            }
        };
        let text = snap.text.clone();
        self.app = Some(snap);
        let password = self.desktop.focused().await.map(|f| f.password).unwrap_or(false);
        self.frame_gate.set_blocked(password);
        let frame = if password {
            None
        } else {
            let rect = desktop::window_rect(hwnd).ok();
            let img = tokio::task::spawn_blocking(move || desktop::capture_window(hwnd)).await.ok().and_then(Result::ok);
            match (img, rect) {
                (Some(img), Some(rect)) => {
                    self.shot_rect = Some((hwnd, rect));
                    files::squared_jpeg(&image::DynamicImage::ImageRgba8(img)).ok()
                }
                _ => None,
            }
        };
        (text, frame)
    }

    fn observe_screen(&mut self) -> (String, Option<Vec<u8>>) {
        self.frame_gate.set_blocked(desktop::foreground_blocked());
        let frame = desktop::capture_screen().ok().and_then(|img| {
            let monitors = xcap::Monitor::all().ok()?;
            let m = monitors.iter().find(|m| m.is_primary().unwrap_or(false)).or(monitors.first())?;
            self.shot_rect = Some((0, (m.x().ok()?, m.y().ok()?, img.width() as i32, img.height() as i32)));
            files::squared_jpeg(&image::DynamicImage::ImageRgba8(img)).ok()
        });
        ("The whole screen (no window chosen; focus a window to read its controls). Use X Y points on the screenshot.".into(), frame)
    }

    /// A fresh screenshot of the current focus (page viewport, app window, or whole screen), for verifying
    /// outcomes. None when a password field is focused or a dialog is open (never capture those).
    pub async fn capture_frame(&mut self) -> Option<Vec<u8>> {
        match self.focus {
            Focus::Web => {
                let gate = self.frame_gate.clone();
                let w = self.web(None).await.ok()?;
                let blocked = w.b.dialog().is_some() || password_focused(w).await;
                gate.set_blocked(blocked);
                if blocked {
                    return None;
                }
                w.frame().await.ok()
            }
            Focus::App(h) => {
                let password = self.desktop.focused().await.map(|f| f.password).unwrap_or(false);
                self.frame_gate.set_blocked(password);
                if password {
                    return None;
                }
                // Whole-screen capture so Ottoman's desktop pointer overlay is visible in the aim/result screenshot.
                let _ = h;
                let img = desktop::capture_screen().ok()?;
                files::squared_jpeg(&image::DynamicImage::ImageRgba8(img)).ok()
            }
            Focus::Screen => {
                let img = desktop::capture_screen().ok()?;
                files::squared_jpeg(&image::DynamicImage::ImageRgba8(img)).ok()
            }
        }
    }

    /// Runs one command line, refusing repeats of ones that already failed twice.
    pub async fn run(&mut self, line: &str, cmd: Cmd) -> Step {
        if self.abort.stopped() {
            return Step::Did { ok: false, text: safety::STOPPED.into() };
        }
        if let Cmd::Press(k) = &cmd
            && let Some(why) = input::window_chord(k)
        {
            return Step::Did { ok: false, text: format!("Not pressed: {why}") };
        }
        let key = line.trim().to_string();
        if self.fruitless.get(&key).copied().unwrap_or(0) >= 2 {
            return Step::Did {
                ok: false,
                text: "Stopped: this command already failed twice. Do not repeat it. Try something different (another element, read, look) or ask the user how to continue.".into(),
            };
        }
        let look = cmd.is_look();
        let hover = matches!(cmd, Cmd::Hover(_));
        let abort = self.abort.clone();
        let label = line.trim().to_string();
        let r = abort.guard(self.exec(cmd)).await;
        // A dialog may have opened during the command: publish it so live frames stop at once.
        if self.focus == Focus::Web
            && let Some(w) = &self.web
            && w.b.dialog().is_some()
        {
            self.frame_gate.set_blocked(true);
        }
        if let Ok(Step::Did { ok, text }) = &r {
            let summary = format!("{label} -> {}", text.lines().next().unwrap_or(""));
            let mut ws = self.workspace.lock().unwrap_or_else(|e| e.into_inner());
            ws.action(&summary, *ok && !failed(text));
            // Hovering/waiting does not move refs; invalidating for them only forced re-observes.
            if !look && !hover {
                ws.invalidate_observation();
            }
        }
        match r {
            Ok(step @ (Step::Say(_) | Step::Ask(_) | Step::Done(_))) => step,
            Ok(Step::Did { text, .. }) | Err(text) if text == safety::STOPPED => Step::Did { ok: false, text },
            Ok(Step::Did { ok, text }) => {
                let bad = !ok || failed(&text);
                if bad {
                    *self.fruitless.entry(key).or_default() += 1;
                } else if !look {
                    self.fruitless.clear();
                }
                Step::Did { ok: !bad, text }
            }
            Err(e) => {
                *self.fruitless.entry(key).or_default() += 1;
                Step::Did { ok: false, text: format!("ERROR: {e}") }
            }
        }
    }

    /// Where an approval given now should hold: the page URL or the app window.
    pub async fn scope_now(&self) -> String {
        match (self.focus, &self.web) {
            (Focus::Web, Some(w)) => w.scope().await,
            (Focus::Web, None) => String::new(),
            _ => self.scope(),
        }
    }

    fn scope(&self) -> String {
        format!("app:{}", self.app.as_ref().map(|a| a.hwnd).unwrap_or(0))
    }

    /// The exact gate text a click on ref `r` will be checked with, and where it is on screen, for binding a
    /// `confirm_action` to it. None when the ref is unknown here.
    pub async fn click_target(&mut self, r: usize) -> Option<(String, Option<(i32, i32)>)> {
        match self.focus {
            Focus::Web => self.web.as_mut()?.click_target(r).await.ok().map(|(a, p)| (a, Some(p))),
            Focus::App(_) => {
                let label = self.app.as_ref()?.labels.get(&r)?.clone();
                Some((format!("Click \"{label}\""), self.desktop.point(r).await.ok()))
            }
            Focus::Screen => None,
        }
    }

    fn window_name(&self) -> String {
        self.app.as_ref().map(|a| a.window.clone()).unwrap_or_else(|| "the screen".into())
    }

    async fn app_gate(&self, action: &str, regex_hit: bool) -> Option<String> {
        let scope = self.scope();
        let place = format!("in {}", self.window_name());
        let ctx = {
            let ws = self.workspace.lock().unwrap_or_else(|e| e.into_inner());
            let editor = ws.editable();
            safety::ActionContext { action: action.to_string(), editor, sensitive: false, permanent: false, external: false, target_clear: editor }
        };
        self.gate.check_context(&ctx, &scope, &place, regex_hit, self.last_frame.as_deref()).await
    }

    /// Runs a desktop action that may need real input: asks for Drive consent once and retries.
    async fn drive<F, Fut>(&self, f: F) -> Result<AppSnap, String>
    where
        F: Fn(bool) -> Fut,
        Fut: Future<Output = Result<AppSnap, String>>,
    {
        let consent = self.cfg.lock().unwrap().drive_consent;
        match f(consent).await {
            Err(e) if e == NEEDS_DRIVE => {
                self.consent().await?;
                f(true).await
            }
            r => r,
        }
    }

    async fn consent(&self) -> Result<(), String> {
        if self.cfg.lock().unwrap().drive_consent {
            return Ok(());
        }
        let ok = self
            .gate
            .approvals
            .request("Let Ottoman use your real mouse and keyboard when an app has no other way in? Ottoman pauses whenever you touch them, and Esc twice stops it. (Asked once.)")
            .await;
        if !ok {
            return Err("The user did not allow real mouse and keyboard input. Do not retry; ask the user to do this step.".into());
        }
        let mut c = self.cfg.lock().unwrap();
        c.drive_consent = true;
        let _ = c.save();
        Ok(())
    }

    /// Why pressing Enter in the app needs approval, or "" (it may press a risky default button like Send).
    async fn app_risky_enter(&self) -> String {
        let window_text = self.app.as_ref().map(|a| a.text.clone()).unwrap_or_default();
        let Ok(focused) = self.desktop.focused().await else { return String::new() };
        if safety::app_risky(&focused.name, &window_text) {
            return format!("Press Enter on \"{}\"", focused.name);
        }
        // Enter in a message box of a chat or mail app sends; elsewhere (renaming, lists, Calculator) it is harmless.
        if !focused.text_entry {
            return String::new();
        }
        let re = regex::Regex::new(r#"button "([^"]*)""#).unwrap();
        re.captures_iter(&window_text)
            .map(|c| c[1].to_string())
            .find(|b| safety::SENDS.is_match(b))
            .map(|b| format!("Press Enter to send (the window has a \"{b}\" button)"))
            .unwrap_or_default()
    }

    fn app_done(&mut self, prefix: &str, s: AppSnap) -> Step {
        let text = if s.unchanged {
            format!("{prefix} The window looks the same as before; check the open windows or look before trying it again.")
        } else {
            prefix.to_string()
        };
        self.app = Some(s);
        Step::Did { ok: true, text }
    }

    /// Screen point for a grid point on the last app or screen frame, refused if the window moved since.
    fn screen_point(&self, x: f64, y: f64) -> Result<(i32, i32), String> {
        let (h, rect) = self.shot_rect.ok_or("No screenshot yet. Use look first, then X Y.")?;
        if h != 0 && desktop::window_rect(h)? != rect {
            return Err("The window moved or resized since the last screenshot. Look again, then use X Y again.".into());
        }
        desktop::grid_to_screen(rect, x, y)
    }

    async fn exec(&mut self, cmd: Cmd) -> Result<Step, String> {
        let frame = self.last_frame.clone();
        let frame = frame.as_deref();
        let gate = self.gate.clone();
        let ok = |t: String| Ok(Step::Did { ok: true, text: t });

        // Page commands hang while a native dialog is open, so only these may run then.
        if self.focus == Focus::Web
            && let Some(w) = &self.web
            && let Some(d) = w.b.dialog()
            && !matches!(
                cmd,
                Cmd::Dialog { .. }
                    | Cmd::Confirm(_)
                    | Cmd::Tabs
                    | Cmd::Say(_)
                    | Cmd::Ask(_)
                    | Cmd::Done(_)
                    | Cmd::Open(_)
                    | Cmd::Focus(_)
                    | Cmd::Close(_)
                    | Cmd::Minimize(_)
                    | Cmd::Maximize(_)
                    | Cmd::Saved
            )
        {
            return Err(format!("A {} dialog is open: \"{}\". Use dialog accept or dialog dismiss first.", d.kind, d.message));
        }

        match cmd {
            Cmd::Say(s) => Ok(Step::Say(s)),
            Cmd::Ask(s) => Ok(Step::Ask(s)),
            Cmd::Done(s) => Ok(Step::Done(s)),
            Cmd::Look => ok("Fresh view below.".into()),
            Cmd::Saved => {
                let f = files::list_saved()?;
                ok(if f.is_empty() { "The Ottoman folder is empty.".into() } else { format!("Files in the Ottoman folder, newest first:\n{}", f.join("\n")) })
            }
            Cmd::Confirm(summary) => {
                let scope = if self.focus == Focus::Web { self.web(None).await?.scope().await } else { self.scope() };
                Ok(Step::Did {
                    ok: true,
                    text: if gate.confirm(&summary, scope).await {
                        "User approved. Do the action now.".into()
                    } else {
                        "User declined. Do not do it; ask what to do instead.".into()
                    },
                })
            }
            Cmd::Open(what) => {
                // Strip quotes the model or speech may leave around the name.
                let what = what.trim().trim_matches(['"', '\'']).trim().to_string();
                let url = what.starts_with("http") || what.starts_with("localhost") || (what.contains('.') && !what.contains(' '));
                if url {
                    self.focus = Focus::Web;
                    let w = self.web(None).await?;
                    return ok(w.open_url(&what).await?);
                }
                let before: Vec<isize> = desktop::windows().unwrap_or_default().iter().map(|w| w.hwnd).collect();
                let name = tokio::task::spawn_blocking({
                    let w = what.clone();
                    move || desktop::open_app(&w)
                })
                .await
                .map_err(|e| e.to_string())??;
                // Give the app time to show its window, then look at it. Prefer a new window over one the user already
                // had open; apps that reuse their window get that one after a few seconds.
                for i in 0..20 {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    let found = desktop::find_new_window(&name, &what, &before)
                        .or_else(|| (i >= 10).then(|| desktop::find_window(&name).or_else(|_| desktop::find_window(&what)).ok()).flatten());
                    if let Some(w) = found {
                        self.focus = Focus::App(w.hwnd);
                        return ok(format!("Opened {name}; the view is now its window."));
                    }
                }
                ok(format!("Opened {name}, but its window did not show up yet. Use focus \"{name}\" in a moment."))
            }
            Cmd::Focus(q) => {
                let w = desktop::find_window(&q)?;
                if w.app.to_lowercase().contains("chrome") {
                    self.focus = Focus::Web;
                    let w = self.web(None).await?;
                    let tabs = w.tabs().await?;
                    // Pick the tab named in the request, if it is listed. Strip "Google Chrome" from the window title.
                    let want = q.to_lowercase().replace("google chrome", "").trim().to_string();
                    if !want.is_empty()
                        && let Some(i) = tabs
                            .lines()
                            .filter_map(|l| l.split_once(':'))
                            .find_map(|(n, rest)| rest.to_lowercase().contains(&want).then(|| n.trim().parse::<usize>().ok()).flatten())
                    {
                        let _ = w.switch_tab(i).await;
                    }
                    return ok("The view is now Chrome (Ottoman's tab; use tabs and tab N for others).".into());
                }
                if let Some(why) = desktop::refuse(w.hwnd, &w.title) {
                    return Err(why);
                }
                self.focus = Focus::App(w.hwnd);
                ok(format!("The view is now \"{}\".", w.title))
            }
            Cmd::Close(q) => ok(format!("Asked \"{}\" to close.", desktop::close_window(&q)?)),
            Cmd::Minimize(q) => {
                let title = desktop::show_window(&q, true)?;
                // The focused view may be the window that just left; stale refs/rect must not be reused.
                if matches!(self.focus, Focus::App(_)) && (q.trim().is_empty() || title.to_lowercase().contains(&q.trim().to_lowercase())) {
                    self.focus = Focus::Screen;
                    self.shot_rect = None;
                }
                ok(format!("Minimized \"{title}\" (verified: the window is minimized)."))
            }
            Cmd::Maximize(q) => ok(format!("Maximized \"{}\" (verified: the window is maximized).", desktop::show_window(&q, false)?)),
            Cmd::Browser(profile) => {
                self.focus = Focus::Web;
                self.web(profile.as_deref()).await?;
                ok("The view is now Chrome.".into())
            }
            Cmd::Screenshot { what, copy, name } => {
                let (text, jpeg) = match what {
                    Shot::Desktop | Shot::Window(_) => {
                        let img = match &what {
                            Shot::Window(q) => desktop::capture_window(desktop::find_window(q)?.hwnd)?,
                            _ => desktop::capture_screen()?,
                        };
                        let saved = files::save_png(&files::png_bytes(&img)?, name.as_deref(), copy)?;
                        let label = if matches!(what, Shot::Desktop) { "desktop" } else { "window" };
                        (
                            format!("Saved {label} screenshot as {} ({}){}.", saved.file, saved.path, if copy { ", copied to clipboard" } else { "" }),
                            files::squared_jpeg(&image::DynamicImage::ImageRgba8(img))?,
                        )
                    }
                    Shot::Page | Shot::FullPage | Shot::Element(_) => {
                        let (kind, r) = match what {
                            Shot::Page => ("page", None),
                            Shot::FullPage => ("full_page", None),
                            Shot::Element(r) => ("element", Some(r)),
                            _ => unreachable!(),
                        };
                        match self.web(None).await?.save_shot(kind, r, name.as_deref(), copy).await? {
                            Outcome::Image { text, jpeg } => (text, jpeg),
                            Outcome::Text(t) => return ok(t),
                        }
                    }
                };
                let _ = jpeg; // the model sees the screen in its next view anyway
                ok(text)
            }
            Cmd::Wait { ms: Some(ms), .. } => {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                ok(format!("Waited {ms} ms."))
            }
            Cmd::Wait { text: Some(t), .. } => match self.focus {
                Focus::Web => ok(self.web(None).await?.wait_text(&t, 10).await?),
                _ => {
                    for _ in 0..20 {
                        if self.desktop.snapshot().await.is_ok_and(|s| s.text.contains(&t)) {
                            return ok(format!("\"{t}\" appeared."));
                        }
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                    ok(format!("\"{t}\" did not appear."))
                }
            },
            Cmd::Wait { .. } => ok("Nothing to wait for.".into()),
            Cmd::Read => match self.focus {
                Focus::Web => ok(self.web(None).await?.read().await?),
                Focus::App(_) => ok(self.desktop.snapshot().await?.text),
                Focus::Screen => Err("Nothing readable on the whole screen; focus a window first.".into()),
            },
            // Browser-only commands switch the view to Chrome.
            Cmd::Navigate(_)
            | Cmd::Back
            | Cmd::Tabs
            | Cmd::Tab(_)
            | Cmd::NewTab(_)
            | Cmd::CloseTab(_)
            | Cmd::Dialog { .. }
            | Cmd::Upload { .. }
            | Cmd::Paste { .. }
            | Cmd::Select { .. } => {
                self.focus = Focus::Web;
                let w = self.web(None).await?;
                let text = match cmd {
                    Cmd::Navigate(u) => w.navigate(&u).await?,
                    Cmd::Back => w.back().await?,
                    Cmd::Tabs => w.tabs().await?,
                    Cmd::Tab(i) => w.switch_tab(i).await?,
                    Cmd::NewTab(u) => w.new_tab(&u).await?,
                    Cmd::CloseTab(i) => w.close_tab(&gate, i).await?,
                    Cmd::Dialog { accept, text } => w.dialog(&gate, accept, text.as_deref()).await?,
                    Cmd::Upload { r, file } => w.upload(r, &file).await?,
                    Cmd::Paste { r, file } => match file {
                        Some(f) => w.paste_image(r, &f).await?,
                        None => w.paste_text(r).await?,
                    },
                    Cmd::Select { r, values } => w.select(r, &values).await?,
                    _ => unreachable!(),
                };
                ok(text)
            }
            // Pointer and keyboard commands act on the current view.
            cmd => match self.focus {
                Focus::Web => {
                    let w = self.web(None).await?;
                    let text = match cmd {
                        Cmd::Click { target: Target::Ref(r), right, double } => w.click(&gate, r, right, double, frame).await?,
                        Cmd::Click { target: Target::Point(x, y), right, double } => w.click_at(&gate, x, y, right, double, frame).await?,
                        Cmd::Hover(Target::Ref(r)) => w.hover(Some(r), None).await?,
                        Cmd::Hover(Target::Point(x, y)) => w.hover(None, Some((x, y))).await?,
                        Cmd::Drag { from, to } => {
                            let split = |t: Target| match t {
                                Target::Ref(r) => (Some(r), None),
                                Target::Point(x, y) => (None, Some((x, y))),
                            };
                            w.drag(split(from), split(to), None).await?
                        }
                        Cmd::DragBy { from, dx, dy } => w.drag((Some(from), None), (None, None), Some((dx, dy))).await?,
                        Cmd::Scroll { target, up } => match target {
                            Some(Target::Ref(r)) => w.scroll(Some(r), None, up).await?,
                            Some(Target::Point(x, y)) => w.scroll(None, Some((x, y)), up).await?,
                            None => w.scroll(None, None, up).await?,
                        },
                        Cmd::Type { r, text, append, enter } => w.type_text(&gate, r, &text, !append, enter, frame).await?,
                        Cmd::Press(k) => w.press(&gate, &k, frame).await?,
                        _ => return Err("That command does not apply here.".into()),
                    };
                    ok(text)
                }
                Focus::App(_) => self.exec_app(cmd).await,
                Focus::Screen => self.exec_screen(cmd).await,
            },
        }
    }

    async fn exec_app(&mut self, cmd: Cmd) -> Result<Step, String> {
        let d = self.desktop.clone();
        match cmd {
            Cmd::Click { target: Target::Ref(r), right, double } => {
                // The pointer flies to the control while the risk check runs.
                let pt = d.point(r).await.ok();
                let mut arrives = std::time::Instant::now();
                if let Some((px, py)) = pt {
                    arrives += pointer::glide(px, py);
                    self.gate.set_anchor(Some((px, py)));
                }
                let label = self.app.as_ref().and_then(|a| a.labels.get(&r).cloned()).unwrap_or_default();
                let window_text = self.app.as_ref().map(|a| a.text.clone()).unwrap_or_default();
                if let Some(declined) = self.app_gate(&format!("Click \"{label}\""), safety::app_risky(&label, &window_text)).await {
                    return Ok(Step::Did { ok: true, text: declined });
                }
                // Vision aim/change checks cost seconds; ref clicks on a known ordinary label are
                // element-exact, so they run only for risky or unknown targets — and there a bad
                // aim blocks the click instead of annotating it afterwards.
                let risky = safety::app_risky(&label, &window_text) || label.trim().is_empty();
                if risky
                    && self.gate.vision_on()
                    && crate::pointer::enabled()
                    && let Some(p) = pt
                {
                    // The aim screenshot must show the pointer where it landed, not mid-glide.
                    tokio::time::sleep_until((arrives + Duration::from_millis(150)).into()).await;
                    let before = self.capture_frame().await;
                    if let (Ok(dir), Some(b)) = (std::env::var("OTTOMAN_AIM_DIR"), &before) {
                        let _ = std::fs::write(format!("{dir}/aim-app-{}.jpg", crate::chrome::nonce()), b);
                    }
                    if let Some(b) = &before
                        && !self.gate.aim_ok(&format!("Click \"{label}\""), &format!("screen x={}, y={} (label \"{label}\")", p.0, p.1), Some(b)).await
                    {
                        return Ok(Step::Did {
                            ok: false,
                            text: format!(
                                "Not clicked: aim check says the pointer at {},{} may not be over \"{label}\". Observe again and pick the exact ref; do not claim this was clicked.",
                                p.0, p.1
                            ),
                        });
                    }
                    let s = self.drive(|drive| d.click(r, right, double, drive)).await?;
                    let mut out = format!("Clicked \"{label}\".");
                    if let Some(b) = &before
                        && let Some(after) = self.capture_frame().await
                        && !self.gate.change_ok(&format!("Click \"{label}\""), b, &after).await
                    {
                        out += " Screen check: the screen does not visibly look as intended after this action; look again. (Not verified.)";
                    }
                    return Ok(self.app_done(&out, s));
                }
                let s = self.drive(|drive| d.click(r, right, double, drive)).await?;
                Ok(self.app_done(&format!("Clicked \"{label}\"."), s))
            }
            Cmd::Type { r, text, append, enter } => {
                let action = if enter || text.contains('\n') { self.app_risky_enter().await } else { String::new() };
                if !action.is_empty()
                    && let Some(declined) = self.app_gate(&action, true).await
                {
                    return Ok(Step::Did { ok: true, text: declined });
                }
                let s = self.drive(|drive| d.type_text(r, text.clone(), !append, enter, drive)).await?;
                Ok(self.app_done(&format!("Typed into {r}.{}", if enter { " Pressed Enter." } else { "" }), s))
            }
            Cmd::Press(key) => {
                let k = key.to_lowercase();
                let action = if k == "enter" {
                    self.app_risky_enter().await
                } else if k == "shift+delete" || k == "shift+del" {
                    "Permanently delete (Shift+Delete)".into()
                } else if input::modified_enter(&k) {
                    format!("Press {key} (sends in mail and chat apps)")
                } else {
                    String::new()
                };
                if let Some(declined) = self.app_gate(if action.is_empty() { &key } else { &action }, !action.is_empty()).await {
                    return Ok(Step::Did { ok: true, text: declined });
                }
                let s = self.drive(|drive| d.key(key.clone(), drive)).await?;
                Ok(self.app_done(&format!("Pressed {key}."), s))
            }
            Cmd::Scroll { target, up } => {
                let index = match target {
                    Some(Target::Ref(r)) => Some(r),
                    _ => None,
                };
                let s = self.drive(|drive| d.scroll(index, up != Some(false), drive)).await?;
                Ok(self.app_done("Scrolled.", s))
            }
            Cmd::Click { target: Target::Point(x, y), right, double } => {
                let p = self.screen_point(x, y)?;
                pointer::glide(p.0, p.1);
                if let Some(declined) = self.app_gate(&format!("Click at {x},{y}"), false).await {
                    return Ok(Step::Did { ok: true, text: declined });
                }
                if self.gate.vision_on() && crate::pointer::enabled() {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    let before = self.capture_frame().await;
                    if let Some(b) = &before
                        && !self.gate.aim_ok(&format!("Click at grid {x},{y}"), &format!("screen x={}, y={}", p.0, p.1), Some(b)).await
                    {
                        return Ok(Step::Did {
                            ok: false,
                            text: format!(
                                "Not clicked: aim check says the pointer at {},{} may not be the intended spot. Observe again, prefer a ref, and do not claim this was clicked.",
                                p.0, p.1
                            ),
                        });
                    }
                    let s = self.drive(|drive| d.click_at(p.0, p.1, right, double, drive)).await?;
                    let mut out = format!("Clicked at {},{}.", p.0, p.1);
                    if let Some(b) = &before
                        && let Some(after) = self.capture_frame().await
                        && !self.gate.change_ok(&format!("Click at grid {x},{y}"), b, &after).await
                    {
                        out += " Screen check: the screen does not visibly look as intended after this action; look again. (Not verified.)";
                    }
                    return Ok(self.app_done(&out, s));
                }
                let s = self.drive(|drive| d.click_at(p.0, p.1, right, double, drive)).await?;
                Ok(self.app_done(&format!("Clicked at {},{}.", p.0, p.1), s))
            }
            Cmd::Hover(t) => {
                let p = match t {
                    Target::Ref(r) => d.point(r).await?,
                    Target::Point(x, y) => self.screen_point(x, y)?,
                };
                self.consent().await?;
                let s = d.pointer(move |t| input::hover(t, p.0, p.1)).await?;
                Ok(self.app_done("Hovering.", s))
            }
            Cmd::Drag { from, to } => {
                let a = match from {
                    Target::Ref(r) => d.point(r).await?,
                    Target::Point(x, y) => self.screen_point(x, y)?,
                };
                let b = match to {
                    Target::Ref(r) => d.point(r).await?,
                    Target::Point(x, y) => self.screen_point(x, y)?,
                };
                self.consent().await?;
                let s = d.pointer(move |t| input::drag(t, a, b)).await?;
                Ok(self.app_done("Dragged.", s))
            }
            Cmd::DragBy { from, dx, dy } => {
                let a = d.point(from).await?;
                let b = (a.0 + dx as i32, a.1 + dy as i32);
                self.consent().await?;
                let s = d.pointer(move |t| input::drag(t, a, b)).await?;
                Ok(self.app_done("Dragged.", s))
            }
            _ => Err("That command does not apply here.".into()),
        }
    }

    /// The whole screen: only real input, after the decision-model gate (there are no labels to check).
    async fn exec_screen(&mut self, cmd: Cmd) -> Result<Step, String> {
        let t = self.takeover.clone();
        type Job = Box<dyn FnOnce(&Takeover) -> Result<(), String> + Send>;
        let blocking = |f: Job| {
            let t = t.clone();
            async move { tokio::task::spawn_blocking(move || f(&t)).await.map_err(|e| e.to_string())? }
        };
        let text = match cmd {
            Cmd::Click { target: Target::Point(x, y), right, double } => {
                let p = self.screen_point(x, y)?;
                pointer::glide(p.0, p.1);
                if let Some(declined) = self.app_gate(&format!("Click at {x},{y} on the screen"), false).await {
                    return Ok(Step::Did { ok: true, text: declined });
                }
                self.consent().await?;
                blocking(Box::new(move |t| input::click(t, p.0, p.1, right, double))).await?;
                format!("Clicked at {},{}.", p.0, p.1)
            }
            Cmd::Press(key) => {
                let keys = input::parse_key(&key)?;
                if let Some(declined) = self.app_gate(&format!("Press {key}"), key.to_lowercase().contains("delete")).await {
                    return Ok(Step::Did { ok: true, text: declined });
                }
                self.consent().await?;
                blocking(Box::new(move |t| input::press(t, &keys))).await?;
                format!("Pressed {key}. (Sent, not verified: observe before telling the user it worked.)")
            }
            Cmd::Scroll { target: Some(Target::Point(x, y)), up } => {
                let p = self.screen_point(x, y)?;
                self.consent().await?;
                blocking(Box::new(move |t| input::wheel(t, p.0, p.1, up == Some(true)))).await?;
                "Scrolled.".into()
            }
            Cmd::Hover(Target::Point(x, y)) => {
                let p = self.screen_point(x, y)?;
                self.consent().await?;
                blocking(Box::new(move |t| input::hover(t, p.0, p.1))).await?;
                "Hovering.".into()
            }
            _ => return Err("On the whole screen only click X Y, hover X Y, scroll X Y and press work. Focus a window to use refs.".into()),
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        Ok(Step::Did { ok: true, text })
    }

    /// Resolves an annotation target to a screen point, plus the element's screen rectangle when a ref was
    /// given. Drawing only: this never clicks, types or needs Drive consent.
    pub async fn annotate_target(&mut self, r: Option<usize>, x: Option<f64>, y: Option<f64>) -> Result<((i32, i32), Option<(i32, i32, i32, i32)>), String> {
        match (self.focus, r, x, y) {
            (Focus::Web, Some(r), _, _) => {
                let w = self.web(None).await?;
                let rect = w.screen_rect_of_ref(r).await?;
                Ok(((rect.0 + rect.2 / 2, rect.1 + rect.3 / 2), Some(rect)))
            }
            (Focus::Web, None, Some(x), Some(y)) => {
                let w = self.web(None).await?;
                Ok((w.screen_point_of_grid(x, y).await?, None))
            }
            (Focus::App(_), Some(r), _, _) => {
                let rect = self.desktop.rect(r).await?;
                Ok(((rect.0 + rect.2 / 2, rect.1 + rect.3 / 2), Some(rect)))
            }
            (Focus::App(_) | Focus::Screen, None, Some(x), Some(y)) => Ok((self.screen_point(x, y)?, None)),
            (Focus::Screen, Some(_), _, _) => Err("Refs need a focused window or page. Observe first, or annotate an x y grid point.".into()),
            _ => Err("Give either ref or x and y.".into()),
        }
    }

    /// Resolves a second grid point (an arrow's start, a highlight's far corner) to a screen point.
    pub async fn annotate_point(&mut self, x: f64, y: f64) -> Result<(i32, i32), String> {
        match self.focus {
            Focus::Web => self.web(None).await?.screen_point_of_grid(x, y).await,
            Focus::App(_) | Focus::Screen => self.screen_point(x, y),
        }
    }

    pub fn last_frame(&self) -> Option<Vec<u8>> {
        self.last_frame.clone()
    }

    /// Ends any stuck real input after an abort.
    pub fn release(&self) {
        input::release_all();
    }
}

async fn password_focused(w: &Web) -> bool {
    w.b.send("Runtime.evaluate", serde_json::json!({ "expression": "(() => { let a = document.activeElement; while (a?.shadowRoot?.activeElement) a = a.shadowRoot.activeElement; return a?.type === 'password'; })()", "returnByValue": true }))
        .await
        .is_ok_and(|r| r["result"]["value"] == true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_changes_that_stop_a_batch() {
        let page = |url: &str, dialog: bool, front: isize| Shape { place: format!("web {url}"), dialog, front };
        let base = page("https://mail/#inbox", false, 7);
        assert_eq!(page("https://mail/#inbox", false, 7).changed_from(&base), None);
        assert!(page("https://mail/#inbox/abc", false, 7).changed_from(&base).is_some(), "new page");
        assert!(page("https://mail/#inbox", true, 7).changed_from(&base).is_some(), "dialog opened");
        assert!(page("https://mail/#inbox", false, 9).changed_from(&base).is_some(), "another window in front");
        assert_eq!(page("https://mail/#inbox", false, 0).changed_from(&base), None, "Ottoman's own window in front is not a change");
        assert_eq!(base.changed_from(&page("https://mail/#inbox", true, 7)), None, "a dialog closing is not a stop");
    }

    #[test]
    fn failure_words() {
        assert!(failed("Clicked \"x\". NOTHING CHANGED on the page"));
        assert!(failed("User declined: Click \"Pay\". Not done."));
        assert!(!failed("Clicked \"Next\"."));
    }
}
