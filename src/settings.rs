//! Settings window: a sidebar of pages (General, Voice, Models, Control, Safety, Macros), each a column of cards
//! with a title, a one-line explanation and a control (switch, dropdown or text box). Saved to `config.toml`.
//!
//! The window is painted with Direct2D/DirectWrite (`d2d.rs`) in the light Skydive look of the pill and bubbles
//! (theme.rs light surfaces: white cards with hairlines on a soft grey page, black switches and Save, Inter text)
//! and hosts standard edit and combo-box controls. The Gemini API key is entered here (masked) and stored
//! encrypted for this Windows user (`config::save_key`), never in config.toml. The model lists start with the built-in free models and refresh from
//! Google's Models API in the background. Runs modeless on the main (UI) thread.

use std::{
    cell::RefCell,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::Value;
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            ANTIALIASED_QUALITY, BeginPaint, CLEARTYPE_QUALITY, CreateSolidBrush, DeleteObject, EndPaint, FW_NORMAL, HBRUSH, HDC, HFONT, InvalidateRect,
            PAINTSTRUCT, ScreenToClient, SetTextColor,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{DRAWITEMSTRUCT, EM_SETCUEBANNER, ODS_FOCUS, ODS_SELECTED},
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem, SetThreadDpiAwarenessContext},
            Input::KeyboardAndMouse::SetFocus,
            WindowsAndMessaging::{
                AdjustWindowRectEx, BN_CLICKED, BS_OWNERDRAW, CB_ADDSTRING, CB_GETCURSEL, CB_RESETCONTENT, CB_SETCURSEL, CBS_DROPDOWNLIST, CS_HREDRAW,
                CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, ES_AUTOHSCROLL, ES_PASSWORD, GetClientRect, GetCursorPos, GetSystemMetrics,
                GetWindowTextW, HMENU, IDC_ARROW, IDC_HAND, IsDialogMessageW, IsWindow, LoadCursorW, MSG, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE,
                SW_SHOW, SW_SHOWNORMAL, SendMessageW, SetCursor, SetForegroundWindow, ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND,
                WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX, WM_DESTROY, WM_DRAWITEM, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_PAINT, WM_SETCURSOR, WM_SETFONT, WNDCLASSW,
                WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_MINIMIZEBOX, WS_SYSMENU, WS_TABSTOP, WS_VSCROLL,
            },
        },
    },
    core::{PCWSTR, w},
};

use crate::config::{Config, api_key};

const MODELS_URL: &str = "https://generativelanguage.googleapis.com/v1beta/models?pageSize=1000";

#[derive(Clone, Debug, PartialEq)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
}

/// Models available for each role.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Catalog {
    /// `bidiGenerateContent` (Gemini Live).
    pub live: Vec<ModelInfo>,
    /// `createDecision` (the yes/no safety judge).
    pub decision: Vec<ModelInfo>,
}

impl Catalog {
    pub fn len(&self) -> usize {
        self.live.len() + self.decision.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn m(id: &str, name: &str) -> ModelInfo {
    ModelInfo { id: id.into(), name: name.into() }
}

/// Built-in free-tier Gemini models, used when Google cannot be reached.
pub fn default_catalog() -> Catalog {
    Catalog {
        live: vec![
            m("gemini-3.8-live", "Gemini 3.8 Live"),
            m("gemini-3.8-live-extended-thinking", "Gemini 3.8 Live Extended Thinking"),
            m("gemini-3.1-flash-live-preview", "Gemini 3.1 Flash Live Preview"),
            m("gemini-4-live", "Gemini 4 Live"),
            m("gemini-2.5-flash-native-audio-latest", "Gemini 2.5 Flash Native Audio Latest"),
            m("gemini-2.5-flash-native-audio-preview-12-2025", "Gemini 2.5 Flash Native Audio Preview 12-2025"),
            m("gemini-2.5-flash-native-audio-preview-09-2025", "Gemini 2.5 Flash Native Audio Preview 09-2025"),
        ],
        decision: vec![m("gemini-decision-2", "Gemini Decision 2"), m("gemini-decision-1", "Gemini Decision 1")],
    }
}

/// Whether a model can be used for chat, vision or live voice (drops image, TTS, embedding, translation, robotics...).
fn supported(id: &str) -> bool {
    if !id.starts_with("gemini-") {
        return false;
    }
    let id = id.to_lowercase();
    const SKIP: &[&str] = &[
        "image",
        "tts",
        "embedding",
        "transcribe",
        "translate",
        "robotics",
        "computer-use",
        "deep-research",
        "antigravity",
        "lyria",
        "nano-banana",
        "customtools",
        "aqa",
        "genie",
    ];
    !SKIP.iter().any(|word| id.contains(word))
}

/// Turns a `ListModels` response into the two role lists.
pub fn parse_catalog(v: &Value) -> Catalog {
    let mut c = Catalog::default();
    for model in v["models"].as_array().into_iter().flatten() {
        let Some(id) = model["name"].as_str().and_then(|n| n.strip_prefix("models/")) else { continue };
        if !supported(id) {
            continue;
        }
        let methods: Vec<&str> = model["supportedGenerationMethods"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect();
        let info = ModelInfo { id: id.into(), name: model["displayName"].as_str().unwrap_or(id).into() };
        let push = |list: &mut Vec<ModelInfo>| {
            if !list.iter().any(|x| x.id == id) {
                list.push(info.clone());
            }
        };
        if methods.contains(&"bidiGenerateContent") {
            push(&mut c.live);
        }
        if methods.contains(&"createDecision") {
            push(&mut c.decision);
        }
    }
    c
}

/// Fetches the model list from Google for the given API key.
pub async fn fetch_catalog(key: &str) -> Result<Catalog, String> {
    let http = reqwest::Client::builder().timeout(Duration::from_secs(10)).build().map_err(|e| e.to_string())?;
    let res = http.get(MODELS_URL).header("x-goog-api-key", key).send().await.map_err(|e| e.to_string())?;
    let status = res.status();
    let v: Value = res.json().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("Models API {status}: {}", v["error"]["message"].as_str().unwrap_or("error")));
    }
    let c = parse_catalog(&v);
    if c.is_empty() { Err("no Gemini models returned".into()) } else { Ok(c) }
}

// ---- Window ----

const ID_SAVE: usize = 1; // IDOK: Enter saves
const ID_CANCEL: usize = 2; // IDCANCEL: Escape closes
const ID_REFRESH: usize = 3;
const ID_ROW: usize = 100;
const ID_MACRO: usize = 500;
const ID_MACRO_DEL: usize = 600;

// Layout at 96 DPI.
const W: f32 = 880.0;
const H: f32 = 800.0; // tall enough for eight rows on the Control page
const SIDEBAR: f32 = 224.0;
const PAD: f32 = 36.0;
const NAV_TOP: f32 = 112.0;
const NAV_H: f32 = 40.0;
const ROWS_TOP: f32 = 116.0;
const ROW_H: f32 = 66.0;
const ROW_GAP: f32 = 10.0;
const CTL_W: f32 = 250.0;
const FOOT: f32 = 60.0;

// Colours come from the shared dark-glass theme (0xRRGGBB).
use crate::{
    d2d::{self, Canvas, Surface},
    theme::{DOT, HAIR, PAGE, QUIET, RAIL, WELL},
};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Key {
    Name,
    Gemini,
    Orb,
    Talk,
    Echo,
    Voice,
    Live,
    Decision,
    Pointer,
    ChromeCursor,
    Background,
    Drive,
    Risk,
    Approval,
    Check,
    Remember,
    Ambient,
    LiveFrames,
    Annotations,
    Perception,
    Speed,
    Reflexes,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Switch,
    Combo,
    Edit,
}

struct Row {
    page: usize,
    key: Key,
    kind: Kind,
    title: &'static str,
    desc: &'static str,
}

const PAGES: [(&str, &str); 6] = [
    ("General", "The basics of how Ottoman works with you."),
    ("Voice", "How you talk to Ottoman, and how it sounds."),
    ("Models", "The Gemini models behind Ottoman. Changes apply to the next conversation."),
    ("Control", "How Ottoman uses your apps, mouse and keyboard."),
    ("Safety", "Extra checks on top of the rules that are always on."),
    ("Macros", "Repeated requests you can let Ottoman run instantly, without the model. Off until you turn one on."),
];

const ROWS: &[Row] = &[
    Row { page: 0, key: Key::Name, kind: Kind::Edit, title: "Your name", desc: "Used to fill in forms for you." },
    Row {
        page: 0,
        key: Key::Orb,
        kind: Kind::Switch,
        title: "Ottoman pill",
        desc: "The pill at the top of the screen that shows what Ottoman is doing. Takes effect after a restart.",
    },
    Row {
        page: 0,
        key: Key::Remember,
        kind: Kind::Switch,
        title: "Remember and learn",
        desc: "Save facts you ask Ottoman to remember and learn from past tasks. Off saves nothing new.",
    },
    Row {
        page: 0,
        key: Key::Ambient,
        kind: Kind::Switch,
        title: "Remember what I'm working on",
        desc: "Tracks the front app and window title (no screenshots, no audio) so Ottoman can pick up where you left off.",
    },
    Row {
        page: 0,
        key: Key::Reflexes,
        kind: Kind::Switch,
        title: "Instant commands",
        desc: "\"Scroll down\", \"go back\", \"open Notepad\" and enabled macros run locally at once. Only reversible actions, still through every safety check.",
    },
    Row {
        page: 1,
        key: Key::Talk,
        kind: Kind::Combo,
        title: "Talk shortcut  ·  Ctrl+Shift+Space",
        desc: "Press once to start and again to stop, or hold it while you talk.",
    },
    Row {
        page: 1,
        key: Key::Echo,
        kind: Kind::Switch,
        title: "Talk over Ottoman",
        desc: "Echo cancellation keeps the mic open while Ottoman speaks, so you can interrupt it.",
    },
    Row { page: 1, key: Key::Voice, kind: Kind::Combo, title: "Ottoman's voice", desc: "Applies to the next conversation." },
    Row {
        page: 2,
        key: Key::Gemini,
        kind: Kind::Edit,
        title: "Gemini API key",
        desc: "Free at aistudio.google.com/apikey. Kept encrypted for your Windows account; restart to use a new one.",
    },
    Row { page: 2, key: Key::Live, kind: Kind::Combo, title: "Voice model (Live)", desc: "Talks and listens to you." },
    Row { page: 2, key: Key::Decision, kind: Kind::Combo, title: "Safety model", desc: "Answers quick yes-or-no safety questions." },
    Row {
        page: 3,
        key: Key::Pointer,
        kind: Kind::Switch,
        title: "Ottoman's pointer",
        desc: "One dot glides to whatever Ottoman clicks, in your apps and over Chrome. It fades away when idle.",
    },
    Row { page: 3, key: Key::Speed, kind: Kind::Combo, title: "Speed", desc: "How brisk Ottoman's hands feel: pointer glide, hover, typing and pacing." },
    Row {
        page: 3,
        key: Key::ChromeCursor,
        kind: Kind::Switch,
        title: "Highlight in Chrome",
        desc: "Outlines the target and shows a soft glow on web pages Ottoman works on.",
    },
    Row {
        page: 3,
        key: Key::Background,
        kind: Kind::Switch,
        title: "Work in the background",
        desc: "Clicks and keys go straight to the app, so your mouse stays where it is.",
    },
    Row {
        page: 3,
        key: Key::LiveFrames,
        kind: Kind::Switch,
        title: "Watch while working",
        desc: "While a task runs, Ottoman streams the screen to the voice model once a second so it sees pages load. Never over passwords or dialogs.",
    },
    Row {
        page: 3,
        key: Key::Annotations,
        kind: Kind::Switch,
        title: "Draw on screen",
        desc: "Ottoman can circle, point at and label things to show or teach you, without clicking.",
    },
    Row {
        page: 3,
        key: Key::Perception,
        kind: Kind::Switch,
        title: "Perception updates",
        desc: "While a task runs, Ottoman hears when the page, dialog or app changes, without re-reading the screen. Never over passwords.",
    },
    Row {
        page: 3,
        key: Key::Drive,
        kind: Kind::Switch,
        title: "Real mouse and keyboard",
        desc: "When an app has no other way in. Ottoman pauses whenever you touch them.",
    },
    Row {
        page: 4,
        key: Key::Risk,
        kind: Kind::Switch,
        title: "Double-check risky clicks",
        desc: "A safety model also looks for buying, sending and deleting that rules miss.",
    },
    Row {
        page: 4,
        key: Key::Approval,
        kind: Kind::Switch,
        title: "Understand spoken answers",
        desc: "Lets you approve with natural words. A \"no\" always wins.",
    },
    Row {
        page: 4,
        key: Key::Check,
        kind: Kind::Switch,
        title: "Check each step worked",
        desc: "Looks at the screen after each step, so mistakes are caught early.",
    },
];

const ALWAYS_ON: &str = "Payments, orders, posts, messages and deletes always ask you first. Ottoman never types passwords and never \
                         opens terminals or system tools. Press Esc twice to stop everything.";

const VOICES: &[&str] = &[
    "Achird",
    "Achernar",
    "Algenib",
    "Algieba",
    "Alnilam",
    "Aoede",
    "Autonoe",
    "Callirrhoe",
    "Charon",
    "Despina",
    "Enceladus",
    "Erinome",
    "Fenrir",
    "Gacrux",
    "Iapetus",
    "Kore",
    "Laomedeia",
    "Leda",
    "Orus",
    "Puck",
    "Pulcherrima",
    "Rasalgethi",
    "Sadachbia",
    "Sadaltager",
    "Schedar",
    "Sulafat",
    "Umbriel",
    "Vindemiatrix",
    "Zephyr",
    "Zubenelgenubi",
];

fn switch_get(c: &Config, k: Key) -> bool {
    match k {
        Key::Orb => c.orb,
        Key::Echo => c.echo_cancel,
        Key::Pointer => c.pointer,
        Key::ChromeCursor => c.show_cursor,
        Key::Background => c.background_input,
        Key::Drive => c.drive_consent,
        Key::Risk => c.decider.risk,
        Key::Approval => c.decider.approval,
        Key::Check => c.decider.check,
        Key::Remember => c.remember,
        Key::Ambient => c.ambient,
        Key::LiveFrames => c.live_frames,
        Key::Annotations => c.annotations,
        Key::Perception => c.perception_updates,
        Key::Reflexes => c.reflexes,
        _ => false,
    }
}

fn switch_set(c: &mut Config, k: Key, v: bool) {
    match k {
        Key::Orb => c.orb = v,
        Key::Echo => c.echo_cancel = v,
        Key::Pointer => c.pointer = v,
        Key::ChromeCursor => c.show_cursor = v,
        Key::Background => c.background_input = v,
        Key::Drive => c.drive_consent = v,
        Key::Risk => c.decider.risk = v,
        Key::Approval => c.decider.approval = v,
        Key::Check => c.decider.check = v,
        Key::Remember => c.remember = v,
        Key::Ambient => c.ambient = v,
        Key::LiveFrames => c.live_frames = v,
        Key::Annotations => c.annotations = v,
        Key::Perception => c.perception_updates = v,
        Key::Reflexes => c.reflexes = v,
        _ => {}
    }
}

/// The GDI font for the native edit and combo controls (everything else is DirectWrite).
const F_BODY: usize = 0;

struct Ctl {
    hwnd: HWND,
    /// Page it belongs to; None for the footer buttons, always shown.
    page: Option<usize>,
    key: Option<Key>,
}

struct State {
    hwnd: HWND,
    cfg: Arc<Mutex<Config>>,
    page: usize,
    scale: f32,
    ctls: Vec<Ctl>,
    switches: Vec<(HWND, Key, bool)>,
    /// Macro rows on the Macros page: (phrase, description, deleted in this window).
    macro_rows: Vec<(String, String, bool)>,
    macro_switches: Vec<(HWND, String, bool)>,
    macro_deletes: Vec<(HWND, String)>,
    /// Model ids behind the Live and Decision dropdowns.
    ids: [Vec<String>; 2],
    voices: Vec<String>,
    fonts: Vec<HFONT>,
    status: String,
    /// A new API key was saved (it takes effect after a restart).
    key_changed: bool,
    fetch_rx: Option<std::sync::mpsc::Receiver<Result<Catalog, String>>>,
    card_brush: HBRUSH,
    field_brush: HBRUSH,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with<T>(f: impl FnOnce(&mut State) -> T) -> Option<T> {
    STATE.with(|s| s.try_borrow_mut().ok().and_then(|mut b| b.as_mut().map(f)))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn cref(rgb: u32) -> COLORREF {
    COLORREF(((rgb & 0xFF) << 16) | (rgb & 0xFF00) | ((rgb >> 16) & 0xFF))
}

fn current() -> Option<HWND> {
    STATE.with(|s| s.try_borrow().ok().and_then(|b| b.as_ref().map(|st| st.hwnd)))
}

/// Whether the settings window is open (for the tray/menu loop and tests).
pub fn is_open() -> bool {
    current().is_some_and(|h| !h.0.is_null())
}

/// Feeds a message to the settings window's dialog navigation (Tab, Enter, Escape). Returns true when handled.
pub fn dialog_message(msg: &mut MSG) -> bool {
    let Some(hwnd) = current() else { return false };
    // SAFETY: standard dialog manager call on our own window.
    unsafe { IsDialogMessageW(hwnd, msg).as_bool() }
}

/// Polls the background model refresh; call from the main loop.
pub fn pump() {
    let ready = with(|st| {
        let rx = st.fetch_rx.as_ref()?;
        match rx.try_recv() {
            Ok(r) => {
                st.fetch_rx = None;
                Some(r)
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                st.fetch_rx = None;
                Some(Err("model request stopped".into()))
            }
        }
    })
    .flatten();
    let Some(r) = ready else { return };
    with(|st| {
        match r {
            Ok(cat) => {
                let n = cat.len();
                refill(st, &cat);
                st.status = format!("Loaded {n} Gemini models from Google.");
            }
            Err(e) => st.status = format!("Could not refresh from Google ({e}). Showing the built-in free models."),
        }
        repaint(st.hwnd);
    });
}

/// Opens the settings window (or focuses it if it is already open). Call on the UI thread.
pub fn show(cfg: Arc<Mutex<Config>>) {
    if let Some(hwnd) = current()
        && !hwnd.0.is_null()
        && unsafe { IsWindow(Some(hwnd)).as_bool() }
    {
        // SAFETY: focuses our existing window.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(hwnd);
        }
        return;
    }
    if let Err(e) = build(cfg) {
        tracing::warn!("settings window failed: {e}");
        crate::tray::toast(&format!("Could not open settings: {e}"));
    }
}

fn control(parent: HWND, class: PCWSTR, text: &str, style: WINDOW_STYLE, pos: [i32; 4], id: usize) -> HWND {
    let [x, y, w, h] = pos;
    let text = wide(text);
    // SAFETY: creates a child control of `parent`; class is a predefined control class.
    unsafe {
        CreateWindowExW(WINDOW_EX_STYLE(0), class, PCWSTR(text.as_ptr()), style, x, y, w, h, Some(parent), Some(HMENU(id as *mut _)), None, None)
            .unwrap_or_default()
    }
}

/// Top of row `i` on its page.
fn row_top(i: usize) -> f32 {
    ROWS_TOP + i as f32 * (ROW_H + ROW_GAP)
}

/// Index of each row within its page.
fn row_index(r: usize) -> usize {
    ROWS[..r].iter().filter(|x| x.page == ROWS[r].page).count()
}

fn build(cfg: Arc<Mutex<Config>>) -> Result<(), String> {
    // SAFETY: Win32 window and control creation on the UI thread; handles are checked and live until WM_DESTROY.
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("OttomanSettings"),
            ..Default::default()
        };
        RegisterClassW(&class);

        let scale = GetDpiForSystem().max(96) as f32 / 96.0;
        let sc = |v: f32| (v * scale).round() as i32;
        let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
        let ex = WINDOW_EX_STYLE(0);
        let mut rc = RECT { left: 0, top: 0, right: sc(W), bottom: sc(H) };
        AdjustWindowRectEx(&mut rc, style, false, ex).map_err(|e| e.to_string())?;
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
        let (x, y) = ((GetSystemMetrics(SM_CXSCREEN) - w) / 2, (GetSystemMetrics(SM_CYSCREEN) - h) / 2);
        let title = wide("Ottoman Settings");
        let hwnd = CreateWindowExW(ex, w!("OttomanSettings"), PCWSTR(title.as_ptr()), style, x, y, w, h, None, None, Some(HINSTANCE(instance.0)), None)
            .map_err(|e| format!("Could not create the settings window: {e}"))?;

        let font = |px: f32, weight: i32| {
            let q = if px >= 20.0 { ANTIALIASED_QUALITY } else { CLEARTYPE_QUALITY };
            crate::fonts::ui(sc(px), weight, q)
        };
        let normal = FW_NORMAL.0 as i32;
        let fonts = vec![font(14.5, normal)];
        let set_font = |h: HWND, f: HFONT| {
            SendMessageW(h, WM_SETFONT, Some(WPARAM(f.0 as usize)), Some(LPARAM(1)));
        };

        let c = cfg.lock().unwrap().clone();
        let builtin = default_catalog();
        let x0 = SIDEBAR + PAD;
        let card_w = W - x0 - PAD;
        let ctl_x = x0 + card_w - 20.0 - CTL_W;
        let mut ctls = vec![];
        let mut switches = vec![];
        let mut ids: [Vec<String>; 2] = Default::default();
        let mut voices = vec![];
        for (r, row) in ROWS.iter().enumerate() {
            let top = row_top(row_index(r));
            let id = ID_ROW + r;
            let hwnd_c = match row.kind {
                Kind::Switch => {
                    let (sw, sh) = (56.0, 32.0);
                    let h = control(
                        hwnd,
                        w!("BUTTON"),
                        row.title,
                        WINDOW_STYLE(WS_CHILD.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
                        [sc(x0 + card_w - 20.0 - sw), sc(top + (ROW_H - sh) / 2.0), sc(sw), sc(sh)],
                        id,
                    );
                    switches.push((h, row.key, switch_get(&c, row.key)));
                    h
                }
                Kind::Edit => {
                    // The key field is masked and starts empty: the saved key is never shown again.
                    let secret = row.key == Key::Gemini;
                    let h = control(
                        hwnd,
                        w!("EDIT"),
                        if secret { "" } else { &c.user_name },
                        WINDOW_STYLE(WS_CHILD.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32 | if secret { ES_PASSWORD as u32 } else { 0 }),
                        [sc(ctl_x + 12.0), sc(top + (ROW_H - 22.0) / 2.0), sc(CTL_W - 24.0), sc(22.0)],
                        id,
                    );
                    set_font(h, fonts[F_BODY]);
                    let cue = wide(match (secret, crate::config::saved_key().is_some(), std::env::var("GEMINI_API_KEY").is_ok_and(|k| !k.trim().is_empty())) {
                        (false, _, _) => "Optional",
                        (true, true, _) => "Saved — paste a new one to replace",
                        (true, false, true) => "Using GEMINI_API_KEY",
                        (true, false, false) => "Paste your key",
                    });
                    SendMessageW(h, EM_SETCUEBANNER, Some(WPARAM(1)), Some(LPARAM(cue.as_ptr() as isize)));
                    h
                }
                Kind::Combo => {
                    let h = control(
                        hwnd,
                        w!("COMBOBOX"),
                        "",
                        WINDOW_STYLE(WS_CHILD.0 | WS_TABSTOP.0 | WS_VSCROLL.0 | CBS_DROPDOWNLIST as u32),
                        [sc(ctl_x), sc(top + (ROW_H - 32.0) / 2.0), sc(CTL_W), sc(320.0)],
                        id,
                    );
                    set_font(h, fonts[F_BODY]);
                    match row.key {
                        Key::Talk => {
                            fill_combo(h, &["Press to start and stop".into(), "Hold while talking".into()], usize::from(c.hold_to_talk));
                        }
                        Key::Voice => {
                            voices = VOICES.iter().map(|v| v.to_string()).collect();
                            if !voices.contains(&c.voice) {
                                voices.insert(0, c.voice.clone());
                            }
                            let at = voices.iter().position(|v| *v == c.voice).unwrap_or(0);
                            fill_combo(h, &voices, at);
                        }
                        Key::Speed => {
                            fill_combo(
                                h,
                                &crate::motion::Speed::ALL.iter().map(|s| s.label().to_string()).collect::<Vec<_>>(),
                                crate::motion::Speed::ALL.iter().position(|s| *s == c.speed).unwrap_or(1),
                            );
                        }
                        Key::Live => ids[0] = fill_models(h, &builtin.live, &c.model),
                        Key::Decision => ids[1] = fill_models(h, &builtin.decision, &c.decision_model),
                        _ => {}
                    }
                    h
                }
            };
            ctls.push(Ctl { hwnd: hwnd_c, page: Some(row.page), key: Some(row.key) });
        }
        // Macros page: one switch + Delete per suggested/enabled macro (first eight; the store caps at 24).
        let macros = crate::reflex::Macros::open().list();
        let mut macro_rows = vec![];
        let mut macro_switches = vec![];
        let mut macro_deletes = vec![];
        for (i, m) in macros.iter().take(8).enumerate() {
            let top = row_top(i);
            let desc = format!(
                "{} step{}: {}{}",
                m.steps.len(),
                if m.steps.len() == 1 { "" } else { "s" },
                m.steps.join(" ; "),
                if m.enabled { "" } else { "  (suggested — off until you enable it)" }
            );
            macro_rows.push((format!("\"{}\"", m.phrase), desc, false));
            let (sw, sh) = (56.0, 32.0);
            let h = control(
                hwnd,
                w!("BUTTON"),
                &m.phrase,
                WINDOW_STYLE(WS_CHILD.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
                [sc(x0 + card_w - 20.0 - sw), sc(top + (ROW_H - sh) / 2.0), sc(sw), sc(sh)],
                ID_MACRO + i,
            );
            macro_switches.push((h, m.phrase.clone(), m.enabled));
            ctls.push(Ctl { hwnd: h, page: Some(5), key: None });
            let del = control(
                hwnd,
                w!("BUTTON"),
                "Delete",
                WINDOW_STYLE(WS_CHILD.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32),
                [sc(x0 + card_w - 20.0 - sw - 12.0 - 84.0), sc(top + (ROW_H - 36.0) / 2.0), sc(84.0), sc(36.0)],
                ID_MACRO_DEL + i,
            );
            macro_deletes.push((del, m.phrase.clone()));
            ctls.push(Ctl { hwnd: del, page: Some(5), key: None });
        }
        let button = |text: &str, x: f32, y: f32, w: f32, id: usize| -> HWND {
            control(hwnd, w!("BUTTON"), text, WINDOW_STYLE(WS_CHILD.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32), [sc(x), sc(y), sc(w), sc(36.0)], id)
        };
        let refresh_y = row_top(3) + 4.0;
        ctls.push(Ctl { hwnd: button("Refresh from Google", x0 + card_w - 190.0, refresh_y, 190.0, ID_REFRESH), page: Some(2), key: None });
        let foot_y = H - FOOT + (FOOT - 36.0) / 2.0 - 4.0;
        ctls.push(Ctl { hwnd: button("Cancel", W - PAD - 112.0 - 12.0 - 100.0, foot_y, 100.0, ID_CANCEL), page: None, key: None });
        ctls.push(Ctl { hwnd: button("Save", W - PAD - 112.0, foot_y, 112.0, ID_SAVE), page: None, key: None });

        let st = State {
            hwnd,
            cfg,
            page: 0,
            scale,
            ctls,
            switches,
            macro_rows,
            macro_switches,
            macro_deletes,
            ids,
            voices,
            fonts,
            status: String::new(),
            key_changed: false,
            fetch_rx: None,
            card_brush: CreateSolidBrush(cref(0xFFFFFF)),
            field_brush: CreateSolidBrush(cref(WELL)),
        };
        STATE.with(|s| *s.borrow_mut() = Some(st));
        with(|st| {
            show_page(st, 0);
            start_fetch(st);
        });
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(hwnd);
        if let Some(first) = with(|st| st.ctls[0].hwnd) {
            let _ = SetFocus(Some(first));
        }
    }
    Ok(())
}

fn repaint(hwnd: HWND) {
    // SAFETY: invalidates our own window.
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

fn show_page(st: &mut State, page: usize) {
    st.page = page;
    for c in &st.ctls {
        let on = c.page.is_none_or(|p| p == page);
        // SAFETY: shows or hides our own child controls.
        unsafe {
            let _ = ShowWindow(c.hwnd, if on { SW_SHOW } else { SW_HIDE });
        }
    }
    repaint(st.hwnd);
}

fn fill_combo(cb: HWND, items: &[String], selected: usize) {
    // SAFETY: messages to our own combo box; each string lives through its synchronous message.
    unsafe {
        SendMessageW(cb, CB_RESETCONTENT, None, None);
        for it in items {
            let w = wide(it);
            SendMessageW(cb, CB_ADDSTRING, None, Some(LPARAM(w.as_ptr() as isize)));
        }
        SendMessageW(cb, CB_SETCURSEL, Some(WPARAM(selected)), None);
    }
}

/// Fills a model dropdown with display names and returns the ids behind them; `current` is kept (added on top if
/// the catalog lacks it) and selected.
fn fill_models(cb: HWND, items: &[ModelInfo], current: &str) -> Vec<String> {
    let mut list: Vec<(String, String)> = items.iter().map(|m| (m.id.clone(), m.name.clone())).collect();
    if !current.is_empty() && !list.iter().any(|(id, _)| id == current) {
        list.insert(0, (current.to_string(), current.to_string()));
    }
    let at = list.iter().position(|(id, _)| id == current).unwrap_or(0);
    fill_combo(cb, &list.iter().map(|(_, n)| n.clone()).collect::<Vec<_>>(), at);
    list.into_iter().map(|(id, _)| id).collect()
}

fn combo_index(cb: HWND) -> Option<usize> {
    // SAFETY: plain combo-box query.
    let i = unsafe { SendMessageW(cb, CB_GETCURSEL, None, None) }.0;
    (i >= 0).then_some(i as usize)
}

fn ctl(st: &State, key: Key) -> HWND {
    st.ctls.iter().find(|c| c.key == Some(key)).map(|c| c.hwnd).unwrap_or_default()
}

/// Repopulates the model dropdowns from `cat`, keeping whatever is selected.
fn refill(st: &mut State, cat: &Catalog) {
    for (i, (key, list)) in [(Key::Live, &cat.live), (Key::Decision, &cat.decision)].into_iter().enumerate() {
        let cb = ctl(st, key);
        let pick = combo_index(cb).and_then(|j| st.ids[i].get(j).cloned()).unwrap_or_default();
        st.ids[i] = fill_models(cb, list, &pick);
    }
}

fn start_fetch(st: &mut State) {
    let key = match api_key() {
        Ok(k) => k,
        Err(_) => {
            st.status = "No GEMINI_API_KEY set. Showing the built-in free models.".into();
            return;
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            let (tx, rx) = std::sync::mpsc::channel();
            st.fetch_rx = Some(rx);
            st.status = "Checking Google for every Gemini model your key can use…".into();
            handle.spawn(async move {
                let _ = tx.send(fetch_catalog(&key).await);
            });
        }
        Err(e) => st.status = format!("Could not start the model list refresh: {e}"),
    }
    repaint(st.hwnd);
}

/// Reads every control into the config and saves it. Returns the error to show, if any.
fn save(st: &mut State) -> Result<(), String> {
    // A typed key replaces the saved one; an empty field keeps it.
    let mut buf = [0u16; 256];
    // SAFETY: reads our own edit control into a local buffer.
    let n = unsafe { GetWindowTextW(ctl(st, Key::Gemini), &mut buf) };
    let typed = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
    buf.fill(0);
    if !typed.trim().is_empty() {
        crate::config::save_key(&typed)?;
        st.key_changed = true;
    }
    let mut c = st.cfg.lock().unwrap();
    let mut buf = [0u16; 256];
    // SAFETY: reads our own edit control into a local buffer.
    let n = unsafe { GetWindowTextW(ctl(st, Key::Name), &mut buf) };
    c.user_name = String::from_utf16_lossy(&buf[..n.max(0) as usize]).trim().to_string();
    c.hold_to_talk = combo_index(ctl(st, Key::Talk)) == Some(1);
    if let Some(i) = combo_index(ctl(st, Key::Speed)) {
        c.speed = crate::motion::Speed::ALL[i.min(2)];
    }
    if let Some(v) = combo_index(ctl(st, Key::Voice)).and_then(|i| st.voices.get(i)) {
        c.voice = v.clone();
    }
    for (i, key) in [Key::Live, Key::Decision].into_iter().enumerate() {
        if let Some(id) = combo_index(ctl(st, key)).and_then(|j| st.ids[i].get(j)).cloned() {
            match key {
                Key::Live => c.model = id,
                _ => c.decision_model = id,
            }
        }
    }
    for (_, key, on) in &st.switches {
        switch_set(&mut c, *key, *on);
    }
    {
        let macros = crate::reflex::Macros::open();
        for (i, (_, phrase, on)) in st.macro_switches.iter().enumerate() {
            if st.macro_rows.get(i).is_some_and(|r| r.2) {
                let _ = macros.delete(phrase);
            } else {
                let _ = macros.set_enabled(phrase, *on);
            }
        }
    }
    crate::pointer::set_enabled(c.pointer);
    crate::pointer::set_speed(c.speed);
    crate::desktop::set_background(c.background_input);
    c.save()
}

fn command(hwnd: HWND, id: usize) {
    match id {
        ID_SAVE => {
            let saved = with(save);
            match saved {
                Some(Ok(())) => {
                    let key = with(|st| st.key_changed).unwrap_or(false);
                    // SAFETY: closes our own window; WM_DESTROY clears STATE.
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                    crate::tray::toast(if key {
                        "Settings saved. Restart Ottoman to use the new API key."
                    } else {
                        "Settings saved. Voice and model changes apply to the next conversation."
                    });
                }
                Some(Err(e)) => {
                    with(|st| {
                        st.status = format!("Could not save settings: {e}");
                        repaint(st.hwnd);
                    });
                }
                None => {}
            }
        }
        ID_CANCEL => {
            // SAFETY: closes our own window; WM_DESTROY clears STATE.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
        ID_REFRESH => {
            with(start_fetch);
        }
        id if (ID_MACRO..ID_MACRO + 8).contains(&id) => {
            with(|st| {
                if let Some(sw) = st.macro_switches.get_mut(id - ID_MACRO) {
                    sw.2 = !sw.2;
                    // SAFETY: redraws our own switch.
                    unsafe {
                        let _ = InvalidateRect(Some(sw.0), None, false);
                    }
                }
            });
        }
        id if (ID_MACRO_DEL..ID_MACRO_DEL + 8).contains(&id) => {
            with(|st| {
                let i = id - ID_MACRO_DEL;
                if let Some(row) = st.macro_rows.get_mut(i) {
                    row.2 = true;
                    row.1 = "Deleted — press Save to confirm.".into();
                }
                for h in [st.macro_switches.get(i).map(|s| s.0), st.macro_deletes.get(i).map(|s| s.0)].into_iter().flatten() {
                    // SAFETY: hides our own controls.
                    unsafe {
                        let _ = ShowWindow(h, SW_HIDE);
                    }
                }
                repaint(st.hwnd);
            });
        }
        _ => {
            with(|st| {
                if let Some(sw) = st.switches.iter_mut().find(|s| s.0 == ctl_by_id(st.hwnd, id)) {
                    sw.2 = !sw.2;
                    // SAFETY: redraws our own switch.
                    unsafe {
                        let _ = InvalidateRect(Some(sw.0), None, false);
                    }
                }
            });
        }
    }
}

fn ctl_by_id(parent: HWND, id: usize) -> HWND {
    // SAFETY: plain child lookup.
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetDlgItem(Some(parent), id as i32) }.unwrap_or_default()
}

// ---- Painting ----

/// Draws `s` with its top-left at `at`, wrapping at `max_w`; returns its height.
fn label(c: &Canvas, s: &str, px: f32, bold: bool, hex: u32, at: (f32, f32), max_w: f32) -> f32 {
    let weight = if bold { d2d::DWRITE_FONT_WEIGHT_SEMI_BOLD } else { d2d::DWRITE_FONT_WEIGHT_REGULAR };
    d2d::text(s, px, weight, max_w).map_or(0.0, |t| {
        c.text(&t, at, t.units(), hex, 1.0);
        t.h
    })
}

/// One line of text vertically centred on `cy`.
#[allow(clippy::too_many_arguments)]
fn label_mid(c: &Canvas, s: &str, px: f32, bold: bool, hex: u32, x: f32, cy: f32, max_w: f32) {
    let weight = if bold { d2d::DWRITE_FONT_WEIGHT_SEMI_BOLD } else { d2d::DWRITE_FONT_WEIGHT_REGULAR };
    if let Some(t) = d2d::text(s, px, weight, max_w) {
        c.text(&t, (x, cy - t.h / 2.0), t.units(), hex, 1.0);
    }
}

/// A white card with a hairline and a soft shadow; `dark` for the always-on safety card.
fn card(c: &Canvas, rect: (f32, f32, f32, f32), s: f32, dark: bool) {
    let r = 14.0 * s;
    c.fill_round_rect((rect.0, rect.1 + 1.5 * s, rect.2, rect.3), r, 0x000000, 0.05);
    c.fill_round_rect(rect, r, if dark { DOT } else { 0xFFFFFF }, 1.0);
    if !dark {
        c.stroke_round_rect((rect.0 + 0.5, rect.1 + 0.5, rect.2 - 1.0, rect.3 - 1.0), r, 1.0, HAIR, 1.0);
    }
}

fn paint(st: &State, dc: HDC) {
    let mut rc = RECT::default();
    // SAFETY: plain query of our own window.
    unsafe {
        let _ = GetClientRect(st.hwnd, &mut rc);
    }
    let Ok(surface) = Surface::new(rc.right, rc.bottom) else { return };
    let s = st.scale;
    let p = |v: f32| v * s;
    let (w, h) = (rc.right as f32, rc.bottom as f32);
    let x0 = SIDEBAR + PAD;
    let card_w = W - x0 - PAD;
    let rows: Vec<(usize, &Row)> = ROWS.iter().filter(|r| r.page == st.page).enumerate().collect();
    surface.draw((0, 0, rc.right, rc.bottom), |c| {
        c.fill_round_rect((0.0, 0.0, w, h), 0.0, PAGE, 1.0);
        // Side rail: brand (Ottoman's own dot), then the pages; the open one sits on a white pill.
        c.fill_round_rect((0.0, 0.0, p(SIDEBAR), h), 0.0, RAIL, 1.0);
        c.fill_round_rect((p(SIDEBAR - 1.0), 0.0, p(1.0), h), 0.0, HAIR, 1.0);
        c.fill_circle((p(38.0), p(48.0)), p(11.0), 0xFFFFFF, 1.0);
        c.fill_circle((p(38.0), p(48.0)), p(8.5), DOT, 1.0);
        label_mid(c, "Ottoman", p(19.0), true, DOT, p(60.0), p(40.0), p(150.0));
        label_mid(c, "Settings", p(13.0), false, QUIET, p(60.0), p(60.0), p(150.0));
        for (i, (name, _)) in PAGES.iter().enumerate() {
            let y = NAV_TOP + i as f32 * (NAV_H + 4.0);
            let on = i == st.page;
            if on {
                card(c, (p(14.0), p(y), p(SIDEBAR - 28.0), p(NAV_H)), s * 0.8, false);
            }
            label_mid(c, name, p(14.5), on, if on { DOT } else { QUIET }, p(30.0), p(y + NAV_H / 2.0), p(SIDEBAR - 44.0));
        }
        label_mid(c, concat!("Version ", env!("CARGO_PKG_VERSION")), p(12.5), false, QUIET, p(30.0), p(H - 30.0), p(SIDEBAR - 40.0));

        let (name, desc) = PAGES[st.page];
        label_mid(c, name, p(25.0), true, DOT, p(x0), p(48.0), p(card_w));
        label(c, desc, p(14.0), false, QUIET, (p(x0), p(70.0)), p(card_w));

        for (i, row) in &rows {
            let top = row_top(*i);
            card(c, (p(x0), p(top), p(card_w), p(ROW_H)), s, false);
            let right = card_w - 40.0 - if row.kind == Kind::Switch { 56.0 } else { CTL_W } - 20.0;
            label(c, row.title, p(15.0), true, DOT, (p(x0 + 20.0), p(top + 13.0)), p(right));
            label(c, row.desc, p(12.5), false, QUIET, (p(x0 + 20.0), p(top + 34.0)), p(right));
            if row.kind == Kind::Edit {
                // The text box sits in a rounded well; the native edit inside it is borderless.
                let well = (p(x0 + card_w - 20.0 - CTL_W), p(top + (ROW_H - 36.0) / 2.0), p(CTL_W), p(36.0));
                c.fill_round_rect(well, p(10.0), WELL, 1.0);
                c.stroke_round_rect((well.0 + 0.5, well.1 + 0.5, well.2 - 1.0, well.3 - 1.0), p(10.0), 1.0, HAIR, 1.0);
            }
        }
        if st.page == 5 {
            if st.macro_rows.is_empty() {
                label(
                    c,
                    "No macros yet. When you ask for the same reversible thing three times, Ottoman suggests it here — nothing runs instantly until you turn it on.",
                    p(14.0),
                    false,
                    QUIET,
                    (p(x0), p(ROWS_TOP)),
                    p(card_w),
                );
            }
            for (i, (title, desc, _)) in st.macro_rows.iter().enumerate() {
                let top = row_top(i);
                card(c, (p(x0), p(top), p(card_w), p(ROW_H)), s, false);
                let right = card_w - 40.0 - 56.0 - 12.0 - 84.0 - 20.0;
                label(c, title, p(15.0), true, DOT, (p(x0 + 20.0), p(top + 13.0)), p(right));
                label(c, desc, p(12.5), false, QUIET, (p(x0 + 20.0), p(top + 34.0)), p(right));
            }
        }
        if st.page == 4 {
            let top = row_top(rows.len());
            card(c, (p(x0), p(top), p(card_w), p(96.0)), s, true);
            label(c, "Always on", p(15.0), true, 0xFFFFFF, (p(x0 + 20.0), p(top + 14.0)), p(card_w - 40.0));
            label(c, ALWAYS_ON, p(12.5), false, 0xD1D5DB, (p(x0 + 20.0), p(top + 38.0)), p(card_w - 40.0));
        }
        if st.page == 0 {
            // Shortcuts: the keys that run Ottoman, as key chips.
            let top = row_top(5);
            card(c, (p(x0), p(top), p(card_w), p(118.0)), s, false);
            label(c, "Shortcuts", p(15.0), true, DOT, (p(x0 + 20.0), p(top + 13.0)), p(card_w - 40.0));
            for (i, (keys, what)) in
                [("Ctrl+Shift+Space", "Start or stop talking"), ("Ctrl+Shift+T", "Type instead of talk (same conversation)"), ("Esc  Esc", "Stop everything, right now")]
                    .iter()
                    .enumerate()
            {
                let cy = top + 53.0 + i as f32 * 24.0;
                if let Some(t) = d2d::text(keys, p(12.0), d2d::DWRITE_FONT_WEIGHT_SEMI_BOLD, p(170.0)) {
                    c.fill_round_rect((p(x0 + 20.0), p(cy - 10.0), t.w + p(14.0), p(20.0)), p(6.0), WELL, 1.0);
                    c.stroke_round_rect((p(x0 + 20.0) + 0.5, p(cy - 10.0) + 0.5, t.w + p(14.0) - 1.0, p(20.0) - 1.0), p(6.0), 1.0, HAIR, 1.0);
                    c.text(&t, (p(x0 + 27.0), p(cy) - t.h / 2.0), t.units(), DOT, 1.0);
                }
                label_mid(c, what, p(12.5), false, QUIET, p(x0 + 196.0), p(cy), p(card_w - 216.0));
            }
        }
        c.fill_round_rect((p(x0), p(H - FOOT), p(card_w), p(1.0)), 0.0, HAIR, 1.0);
        label_mid(c, &st.status, p(12.5), false, QUIET, p(x0), p(H - FOOT / 2.0 - 4.0), p(card_w - 250.0));
    });
    surface.blit(dc, (0, 0));
}

/// Owner-drawn switches and buttons.
fn draw_item(st: &State, di: &DRAWITEMSTRUCT) {
    let r = di.rcItem;
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    let Ok(surface) = Surface::new(w, h) else { return };
    let (wf, hf) = (w as f32, h as f32);
    let s = st.scale;
    let focus = di.itemState.0 & ODS_FOCUS.0 != 0;
    let pressed = di.itemState.0 & ODS_SELECTED.0 != 0;
    let id = di.CtlID as usize;
    let switch_on = st.switches.iter().find(|x| x.0 == di.hwndItem).map(|x| x.2).or_else(|| st.macro_switches.iter().find(|x| x.0 == di.hwndItem).map(|x| x.2));
    let danger = (ID_MACRO_DEL..ID_MACRO_DEL + 8).contains(&id);
    // Switches and Delete sit on white cards; footer/refresh buttons on the page.
    let bg = if switch_on.is_some() || danger { 0xFFFFFF } else { PAGE };
    surface.draw((0, 0, w, h), |c| {
        c.fill_round_rect((0.0, 0.0, wf, hf), 0.0, bg, 1.0);
        if let Some(on) = switch_on {
            let (tw, th) = (44.0 * s, 24.0 * s);
            let (tx, ty) = ((wf - tw) / 2.0, (hf - th) / 2.0);
            if focus {
                c.stroke_round_rect((tx - 2.5 * s, ty - 2.5 * s, tw + 5.0 * s, th + 5.0 * s), th / 2.0 + 2.5 * s, 1.5 * s, DOT, 0.35);
            }
            c.fill_round_rect((tx, ty, tw, th), th / 2.0, if on { DOT } else { 0xD1D5DB }, 1.0);
            let kx = if on { tx + tw - th / 2.0 } else { tx + th / 2.0 };
            c.fill_circle((kx, ty + th / 2.0 + 0.8 * s), 9.5 * s, 0x000000, 0.12);
            c.fill_circle((kx, ty + th / 2.0), 9.0 * s, 0xFFFFFF, 1.0);
            return;
        }
        let primary = id == ID_SAVE;
        let (label, fill, ink) = match id {
            ID_SAVE => ("Save", if pressed { 0x333333 } else { DOT }, 0xFFFFFF),
            _ if danger => ("Delete", if pressed { 0xFECACA } else { 0xFEE2E2 }, 0xB91C1C),
            ID_CANCEL => ("Cancel", if pressed { 0xD1D5DB } else { 0xE5E7EB }, DOT),
            _ => ("Refresh from Google", if pressed { 0xD1D5DB } else { 0xE5E7EB }, DOT),
        };
        let inset = 2.0 * s;
        let (bw, bh) = (wf - 2.0 * inset, hf - 2.0 * inset);
        if focus {
            c.stroke_round_rect((1.0, 1.0, wf - 2.0, hf - 2.0), hf / 2.0, 1.5 * s, DOT, 0.35);
        }
        if primary {
            c.fill_round_rect((inset, inset + 1.5 * s, bw, bh), bh / 2.0, 0x000000, 0.12);
        }
        c.fill_round_rect((inset, inset, bw, bh), bh / 2.0, fill, 1.0);
        if let Some(t) = d2d::text(label, 14.5 * s, d2d::DWRITE_FONT_WEIGHT_SEMI_BOLD, wf) {
            c.text(&t, ((wf - t.w) / 2.0, (hf - t.h) / 2.0), t.units(), ink, 1.0);
        }
    });
    surface.blit(di.hDC, (r.left, r.top));
}

/// The sidebar page under a client point, if any.
fn nav_hit(st: &State, x: i32, y: i32) -> Option<usize> {
    let (x, y) = (x as f32 / st.scale, y as f32 / st.scale);
    if !(14.0..SIDEBAR - 14.0).contains(&x) || y < NAV_TOP {
        return None;
    }
    let i = ((y - NAV_TOP) / (NAV_H + 4.0)) as usize;
    (i < PAGES.len() && (y - NAV_TOP) - i as f32 * (NAV_H + 4.0) <= NAV_H).then_some(i)
}

extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let wp = w.0 as u32;
            if wp >> 16 == BN_CLICKED {
                command(hwnd, (wp & 0xFFFF) as usize);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: standard paint cycle on our own window.
            unsafe {
                let dc = BeginPaint(hwnd, &mut ps);
                with(|st| paint(st, dc));
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_DRAWITEM => {
            // SAFETY: for WM_DRAWITEM, lParam points to a DRAWITEMSTRUCT for the duration of the call.
            let di = unsafe { &*(l.0 as *const DRAWITEMSTRUCT) };
            with(|st| draw_item(st, di));
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = ((l.0 & 0xFFFF) as i16 as i32, ((l.0 >> 16) & 0xFFFF) as i16 as i32);
            with(|st| {
                if let Some(page) = nav_hit(st, x, y)
                    && page != st.page
                {
                    show_page(st, page);
                }
            });
            LRESULT(0)
        }
        WM_SETCURSOR if HWND(w.0 as *mut _) == hwnd => {
            let mut p = POINT::default();
            // SAFETY: cursor query and conversion for our own window.
            let over_nav = unsafe {
                let _ = GetCursorPos(&mut p);
                let _ = ScreenToClient(hwnd, &mut p);
                with(|st| nav_hit(st, p.x, p.y).is_some()).unwrap_or(false)
            };
            if over_nav {
                // SAFETY: shared system cursor.
                unsafe {
                    if let Ok(c) = LoadCursorW(None, IDC_HAND) {
                        SetCursor(Some(c));
                    }
                }
                return LRESULT(1);
            }
            // SAFETY: default handling.
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            let dc = HDC(w.0 as *mut _);
            let edit = msg == WM_CTLCOLOREDIT;
            // SAFETY: colours an edit or list in our own window.
            unsafe {
                SetTextColor(dc, cref(DOT));
                windows::Win32::Graphics::Gdi::SetBkColor(dc, cref(if edit { WELL } else { 0xFFFFFF }));
            }
            LRESULT(with(|st| if edit { st.field_brush.0 as isize } else { st.card_brush.0 as isize }).unwrap_or(0))
        }
        WM_CLOSE => {
            // SAFETY: closes our own window.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            STATE.with(|s| {
                if let Ok(mut b) = s.try_borrow_mut()
                    && let Some(st) = b.take()
                {
                    // SAFETY: frees the fonts and brush created in `build`.
                    unsafe {
                        for f in st.fonts {
                            let _ = DeleteObject(f.into());
                        }
                        let _ = DeleteObject(st.card_brush.into());
                        let _ = DeleteObject(st.field_brush.into());
                    }
                }
            });
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builtin_catalog_has_the_default_models() {
        let cat = default_catalog();
        let d = Config::default();
        assert!(cat.live.iter().any(|m| m.id == d.model));
        assert!(cat.decision.iter().any(|m| m.id == d.decision_model));
        assert!(cat.len() > 5);
    }

    #[test]
    fn parses_models_into_roles_and_skips_non_chat() {
        let v = json!({
            "models": [
                { "name": "models/gemini-3.8-live", "displayName": "Gemini 3.8 Live", "supportedGenerationMethods": ["bidiGenerateContent"] },
                { "name": "models/gemini-3.8-flash", "displayName": "Gemini 3.8 Flash", "supportedGenerationMethods": ["generateContent", "countTokens"] },
                { "name": "models/gemini-decision-2", "displayName": "Gemini Decision 2", "supportedGenerationMethods": ["createDecision"] },
                { "name": "models/gemini-2.5-flash-image", "displayName": "Nano Banana", "supportedGenerationMethods": ["generateContent"] },
                { "name": "models/gemini-2.5-flash-preview-tts", "displayName": "TTS", "supportedGenerationMethods": ["generateContent"] },
                { "name": "models/gemini-3.5-live-translate-preview", "displayName": "Translate", "supportedGenerationMethods": ["bidiGenerateContent"] },
                { "name": "models/gemini-3.1-pro-preview-customtools", "displayName": "Custom Tools", "supportedGenerationMethods": ["generateContent"] },
                { "name": "models/gemini-embedding-2", "displayName": "Embedding", "supportedGenerationMethods": ["embedContent"] },
                { "name": "models/gemma-4-31b-it", "displayName": "Gemma", "supportedGenerationMethods": ["generateContent"] },
                { "name": "models/gemini-robotics-er-2-preview", "displayName": "Robotics", "supportedGenerationMethods": ["generateContent"] },
                { "name": "models/gemini-live-1", "displayName": "Live 1", "supportedGenerationMethods": [] }
            ]
        });
        let c = parse_catalog(&v);
        assert_eq!(c.live.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["gemini-3.8-live"]);
        assert_eq!(c.decision.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["gemini-decision-2"]);
        assert!(parse_catalog(&json!({ "models": [] })).is_empty());
        assert!(parse_catalog(&json!({})).is_empty());
    }
}
