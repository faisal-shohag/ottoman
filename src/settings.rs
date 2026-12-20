//! Settings window: a sidebar of pages (General, Voice, Models, Control, Safety, Macros), each a column of cards
//! with a title, a one-line explanation and a control (switch, dropdown or text box). Saved to `config.toml`.
//!
//! The window is painted in software as dark glass (theme.rs: deep navy surfaces, hairline borders, soft card
//! shadows, brand-teal switches/buttons, text by GDI in Inter) and
//! hosts standard edit and combo-box controls. The model lists start with the built-in free models and refresh from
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
            ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CLEARTYPE_QUALITY, CreateCompatibleDC, CreateDIBSection, CreateSolidBrush,
            DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, DeleteDC, DeleteObject, DrawTextW,
            EndPaint, FW_NORMAL, FW_SEMIBOLD, HBITMAP, HBRUSH, HDC, HFONT, InvalidateRect, PAINTSTRUCT, SRCCOPY, ScreenToClient, SelectObject, SetBkMode,
            SetTextColor, TRANSPARENT,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{DRAWITEMSTRUCT, EM_SETCUEBANNER, ODS_FOCUS, ODS_SELECTED},
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem, SetThreadDpiAwarenessContext},
            Input::KeyboardAndMouse::SetFocus,
            WindowsAndMessaging::{
                AdjustWindowRectEx, BN_CLICKED, BS_OWNERDRAW, CB_ADDSTRING, CB_GETCURSEL, CB_RESETCONTENT, CB_SETCURSEL, CBS_DROPDOWNLIST, CS_HREDRAW,
                CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, ES_AUTOHSCROLL, GetClientRect, GetCursorPos, GetSystemMetrics, GetWindowTextW,
                HMENU, IDC_ARROW, IDC_HAND, IsDialogMessageW, IsWindow, LoadCursorW, MSG, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOW,
                SW_SHOWNORMAL, SendMessageW, SetCursor, SetForegroundWindow, ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT,
                WM_CTLCOLORLISTBOX, WM_DESTROY, WM_DRAWITEM, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_PAINT, WM_SETCURSOR, WM_SETFONT, WNDCLASSW, WS_CAPTION,
                WS_CHILD, WS_CLIPCHILDREN, WS_MINIMIZEBOX, WS_SYSMENU, WS_TABSTOP, WS_VSCROLL,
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
use crate::theme::{AMBER, BG, CARD, FIELD, INK, LINE, MUTED, OFF, SIDEBAR as SIDE, TEAL, TEAL_BRIGHT, TEAL_DARK};
const SIDE_TEXT: u32 = MUTED;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Key {
    Name,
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
        title: "Floating orb",
        desc: "The bubble that shows what Ottoman is doing. Takes effect after a restart.",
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
    Row { page: 2, key: Key::Live, kind: Kind::Combo, title: "Voice model (Live)", desc: "Talks and listens to you." },
    Row { page: 2, key: Key::Decision, kind: Kind::Combo, title: "Safety model", desc: "Answers quick yes-or-no safety questions." },
    Row {
        page: 3,
        key: Key::Pointer,
        kind: Kind::Switch,
        title: "Ottoman's pointer",
        desc: "One teal pointer glides to whatever Ottoman clicks, in your apps and over Chrome. It fades away when idle.",
    },
    Row {
        page: 3,
        key: Key::Speed,
        kind: Kind::Combo,
        title: "Speed",
        desc: "How brisk Ottoman's hands feel: pointer glide, hover, typing and pacing. Also on the orb panel.",
    },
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
        desc: "While a task runs, Ottoman tells the voice model when the page, dialog, focus or app changes, so it notices without re-reading the screen. Never over passwords.",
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

/// Fonts: brand, page heading, card title, body, small, nav, selected nav, button.
const F_BRAND: usize = 0;
const F_HEAD: usize = 1;
const F_TITLE: usize = 2;
const F_BODY: usize = 3;
const F_SMALL: usize = 4;
const F_NAV: usize = 5;
const F_NAV_ON: usize = 6;
const F_BUTTON: usize = 7;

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
        let (semi, normal) = (FW_SEMIBOLD.0 as i32, FW_NORMAL.0 as i32);
        let fonts = vec![
            font(21.0, semi),
            font(25.0, semi),
            font(15.0, semi),
            font(14.5, normal),
            font(13.0, normal),
            font(14.5, normal),
            font(14.5, semi),
            font(14.5, semi),
        ];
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
                    let h = control(
                        hwnd,
                        w!("EDIT"),
                        &c.user_name,
                        WINDOW_STYLE(WS_CHILD.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
                        [sc(ctl_x), sc(top + (ROW_H - 30.0) / 2.0), sc(CTL_W), sc(30.0)],
                        id,
                    );
                    set_font(h, fonts[F_BODY]);
                    let cue = wide("Optional");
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
            fetch_rx: None,
            card_brush: CreateSolidBrush(cref(CARD)),
            field_brush: CreateSolidBrush(cref(FIELD)),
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
    crate::orb::set(|l| l.speed = c.speed);
    crate::desktop::set_background(c.background_input);
    c.save()
}

fn command(hwnd: HWND, id: usize) {
    match id {
        ID_SAVE => {
            let saved = with(save);
            match saved {
                Some(Ok(())) => {
                    // SAFETY: closes our own window; WM_DESTROY clears STATE.
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                    crate::tray::toast("Settings saved. Voice and model changes apply to the next conversation.");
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

/// An opaque BGRA pixel buffer with antialiased rounded shapes.
struct Px<'a> {
    w: usize,
    h: usize,
    p: &'a mut [u8],
}

impl Px<'_> {
    fn fill(&mut self, rgb: u32) {
        let [b, g, r] = [(rgb & 0xFF) as u8, ((rgb >> 8) & 0xFF) as u8, ((rgb >> 16) & 0xFF) as u8];
        for px in self.p.chunks_mut(4) {
            px.copy_from_slice(&[b, g, r, 255]);
        }
    }

    /// Rounded rectangle at (x, y) of size w×h and corner radius r, in `rgb` at opacity `a`.
    #[allow(clippy::too_many_arguments)]
    fn rrect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, rgb: u32, a: f32) {
        let (cx, cy, hx, hy) = (x + w / 2.0, y + h / 2.0, w / 2.0 - r, h / 2.0 - r);
        let col = [(rgb & 0xFF) as f32, ((rgb >> 8) & 0xFF) as f32, ((rgb >> 16) & 0xFF) as f32];
        let (x0, x1) = ((x - 1.0).max(0.0) as usize, ((x + w + 1.0) as usize).min(self.w));
        let (y0, y1) = ((y - 1.0).max(0.0) as usize, ((y + h + 1.0) as usize).min(self.h));
        for py in y0..y1 {
            for px in x0..x1 {
                let (qx, qy) = (((px as f32 + 0.5) - cx).abs() - hx, ((py as f32 + 0.5) - cy).abs() - hy);
                let sd = (qx.max(0.0).hypot(qy.max(0.0))) + qx.max(qy).min(0.0) - r;
                let cov = (0.5 - sd).clamp(0.0, 1.0) * a;
                if cov <= 0.0 {
                    continue;
                }
                let i = (py * self.w + px) * 4;
                for (k, c) in col.iter().enumerate() {
                    self.p[i + k] = (c * cov + self.p[i + k] as f32 * (1.0 - cov)) as u8;
                }
            }
        }
    }

    fn circle(&mut self, cx: f32, cy: f32, r: f32, rgb: u32, a: f32) {
        self.rrect(cx - r, cy - r, 2.0 * r, 2.0 * r, r, rgb, a);
    }
}

/// Draws into a fresh DIB of `w`×`h` with `shapes`, then `text` with GDI, and copies it onto `dc` at (x, y).
fn blit(dc: HDC, x: i32, y: i32, w: i32, h: i32, shapes: impl FnOnce(&mut Px), text: impl FnOnce(HDC)) {
    if w <= 0 || h <= 0 {
        return;
    }
    // SAFETY: a memory DC and DIB that live only for this call.
    unsafe {
        let mem = CreateCompatibleDC(Some(dc));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let Ok(bmp): Result<HBITMAP, _> = CreateDIBSection(Some(mem), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(mem);
            return;
        };
        let old = SelectObject(mem, bmp.into());
        shapes(&mut Px { w: w as usize, h: h as usize, p: std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize) });
        SetBkMode(mem, TRANSPARENT);
        text(mem);
        let _ = BitBlt(dc, x, y, w, h, Some(mem), 0, 0, SRCCOPY);
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
    }
}

fn text(dc: HDC, s: &str, font: HFONT, rgb: u32, r: [i32; 4], flags: u32) {
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    let mut rc = RECT { left: r[0], top: r[1], right: r[2], bottom: r[3] };
    // SAFETY: GDI text into our memory DC.
    unsafe {
        SelectObject(dc, font.into());
        SetTextColor(dc, cref(rgb));
        DrawTextW(dc, &mut wide, &mut rc, windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT(flags | DT_NOPREFIX.0));
    }
}

fn paint(st: &State, dc: HDC) {
    let mut rc = RECT::default();
    // SAFETY: plain query of our own window.
    unsafe {
        let _ = GetClientRect(st.hwnd, &mut rc);
    }
    let s = st.scale;
    let (w, h) = (rc.right, rc.bottom);
    let x0 = SIDEBAR + PAD;
    let card_w = W - x0 - PAD;
    let rows: Vec<(usize, &Row)> = ROWS.iter().filter(|r| r.page == st.page).enumerate().collect();
    let one = DT_SINGLELINE.0 | DT_VCENTER.0 | DT_END_ELLIPSIS.0 | DT_LEFT.0;
    let px = |v: f32| (v * s).round() as i32;
    blit(
        dc,
        0,
        0,
        w,
        h,
        |p| {
            p.fill(BG);
            // Sidebar: deep glass with a soft teal wash at the top, hairline on its right edge.
            p.rrect(0.0, 0.0, SIDEBAR * s, h as f32, 0.0, SIDE, 1.0);
            p.rrect(0.0, 0.0, SIDEBAR * s, 190.0 * s, 0.0, TEAL, 0.07);
            p.rrect((SIDEBAR - 1.0) * s, 0.0, 1.0 * s, h as f32, 0.0, LINE, 1.0);
            // Brand mark: a small lit orb.
            p.circle(40.0 * s, 46.0 * s, 17.0 * s, TEAL_DARK, 1.0);
            p.circle(38.5 * s, 44.5 * s, 14.5 * s, TEAL, 1.0);
            p.circle(34.0 * s, 40.0 * s, 5.0 * s, 0xFFFFFF, 0.35);
            let y = NAV_TOP + st.page as f32 * (NAV_H + 4.0);
            p.rrect(14.0 * s, y * s, (SIDEBAR - 28.0) * s, NAV_H * s, 12.0 * s, TEAL, 0.16);
            p.rrect(14.0 * s, y * s, (SIDEBAR - 28.0) * s, NAV_H * s, 12.0 * s, TEAL, 0.0);
            // Nav dots: filled teal for the open page, quiet ring otherwise.
            for i in 0..PAGES.len() {
                let cy = NAV_TOP + i as f32 * (NAV_H + 4.0) + NAV_H / 2.0;
                if i == st.page {
                    p.circle(34.0 * s, cy * s, 4.0 * s, TEAL_BRIGHT, 1.0);
                } else {
                    p.circle(34.0 * s, cy * s, 3.4 * s, SIDE_TEXT, 0.45);
                    p.circle(34.0 * s, cy * s, 2.2 * s, SIDE, 1.0);
                }
            }
            // Header accent rule under the page title.
            p.rrect(x0 * s, 100.0 * s, 44.0 * s, 3.0 * s, 1.5 * s, TEAL, 1.0);
            let macro_cards = if st.page == 5 { st.macro_rows.len() } else { 0 };
            for i in 0..macro_cards {
                let top = row_top(i);
                p.rrect(x0 * s, (top + 3.0) * s, card_w * s, ROW_H * s, 14.0 * s, 0x000000, 0.28);
                p.rrect(x0 * s, top * s, card_w * s, ROW_H * s, 14.0 * s, LINE, 1.0);
                p.rrect((x0 + 1.0) * s, (top + 1.0) * s, (card_w - 2.0) * s, (ROW_H - 2.0) * s, 13.0 * s, CARD, 1.0);
            }
            for (i, _) in &rows {
                let top = row_top(*i);
                p.rrect(x0 * s, (top + 3.0) * s, card_w * s, ROW_H * s, 14.0 * s, 0x000000, 0.28);
                p.rrect(x0 * s, top * s, card_w * s, ROW_H * s, 14.0 * s, LINE, 1.0);
                p.rrect((x0 + 1.0) * s, (top + 1.0) * s, (card_w - 2.0) * s, (ROW_H - 2.0) * s, 13.0 * s, CARD, 1.0);
            }
            if st.page == 4 {
                let top = row_top(rows.len());
                p.rrect(x0 * s, (top + 3.0) * s, card_w * s, 96.0 * s, 14.0 * s, 0x000000, 0.28);
                p.rrect(x0 * s, top * s, card_w * s, 96.0 * s, 14.0 * s, TEAL, 0.45);
                p.rrect((x0 + 1.0) * s, (top + 1.0) * s, (card_w - 2.0) * s, 94.0 * s, 13.0 * s, 0x0C2422, 1.0);
            }
            if st.page == 0 {
                // Shortcuts card (painted, Skydive-style): the keys that run Ottoman, at a glance.
                let top = row_top(5);
                p.rrect(x0 * s, (top + 3.0) * s, card_w * s, 118.0 * s, 14.0 * s, 0x000000, 0.28);
                p.rrect(x0 * s, top * s, card_w * s, 118.0 * s, 14.0 * s, LINE, 1.0);
                p.rrect((x0 + 1.0) * s, (top + 1.0) * s, (card_w - 2.0) * s, 116.0 * s, 13.0 * s, CARD, 1.0);
            }
            p.rrect(x0 * s, (H - FOOT) * s, card_w * s, 1.0 * s, 0.0, LINE, 1.0);
        },
        |m| {
            let f = &st.fonts;
            text(m, "Ottoman", f[F_BRAND], 0xFFFFFF, [px(66.0), px(28.0), px(SIDEBAR), px(52.0)], one);
            text(m, "Settings", f[F_SMALL], SIDE_TEXT, [px(66.0), px(52.0), px(SIDEBAR), px(70.0)], one);
            for (i, (name, _)) in PAGES.iter().enumerate() {
                let y = NAV_TOP + i as f32 * (NAV_H + 4.0);
                let on = i == st.page;
                text(
                    m,
                    name,
                    if on { f[F_NAV_ON] } else { f[F_NAV] },
                    if on { 0xFFFFFF } else { SIDE_TEXT },
                    [px(50.0), px(y), px(SIDEBAR - 20.0), px(y + NAV_H)],
                    one,
                );
            }
            text(m, concat!("Version ", env!("CARGO_PKG_VERSION")), f[F_SMALL], 0x64748B, [px(32.0), px(H - 40.0), px(SIDEBAR), px(H - 20.0)], one);
            let (name, desc) = PAGES[st.page];
            text(m, name, f[F_HEAD], INK, [px(x0), px(30.0), px(W - PAD), px(66.0)], one);
            text(m, desc, f[F_BODY], MUTED, [px(x0), px(68.0), px(W - PAD), px(92.0)], one);
            for (i, row) in &rows {
                let top = row_top(*i);
                let right = x0 + card_w - 20.0 - if row.kind == Kind::Switch { 56.0 } else { CTL_W } - 20.0;
                text(m, row.title, f[F_TITLE], INK, [px(x0 + 20.0), px(top + 13.0), px(right), px(top + 35.0)], one);
                text(m, row.desc, f[F_SMALL], MUTED, [px(x0 + 20.0), px(top + 36.0), px(right), px(top + ROW_H - 6.0)], DT_WORDBREAK.0 | DT_LEFT.0);
            }
            if st.page == 5 {
                if st.macro_rows.is_empty() {
                    text(
                        m,
                        "No macros yet. When you ask for the same reversible thing three times, Ottoman suggests it here — nothing runs instantly until you turn it on.",
                        f[F_BODY],
                        MUTED,
                        [px(x0), px(ROWS_TOP), px(x0 + card_w), px(ROWS_TOP + 60.0)],
                        DT_WORDBREAK.0 | DT_LEFT.0,
                    );
                }
                for (i, (title, desc, _)) in st.macro_rows.iter().enumerate() {
                    let top = row_top(i);
                    let right = x0 + card_w - 20.0 - 56.0 - 12.0 - 84.0 - 20.0;
                    text(m, title, f[F_TITLE], INK, [px(x0 + 20.0), px(top + 13.0), px(right), px(top + 35.0)], one);
                    text(m, desc, f[F_SMALL], MUTED, [px(x0 + 20.0), px(top + 36.0), px(right), px(top + ROW_H - 6.0)], DT_WORDBREAK.0 | DT_LEFT.0);
                }
            }
            if st.page == 4 {
                let top = row_top(rows.len());
                text(m, "Always on", f[F_TITLE], TEAL_BRIGHT, [px(x0 + 20.0), px(top + 14.0), px(x0 + card_w - 20.0), px(top + 36.0)], one);
                text(m, ALWAYS_ON, f[F_SMALL], 0xCBD5E1, [px(x0 + 20.0), px(top + 38.0), px(x0 + card_w - 20.0), px(top + 92.0)], DT_WORDBREAK.0 | DT_LEFT.0);
            }
            if st.page == 0 {
                let top = row_top(5);
                text(m, "Shortcuts", f[F_TITLE], INK, [px(x0 + 20.0), px(top + 12.0), px(x0 + card_w - 20.0), px(top + 34.0)], one);
                for (i, (keys, what)) in [
                    ("Ctrl+Shift+Space", "Start or stop talking"),
                    ("Ctrl+Shift+T", "Type instead of talk (same conversation)"),
                    ("Esc  Esc", "Stop everything, right now"),
                ]
                .iter()
                .enumerate()
                {
                    let y = top + 42.0 + i as f32 * 24.0;
                    text(m, keys, f[F_SMALL], TEAL_BRIGHT, [px(x0 + 20.0), px(y), px(x0 + 190.0), px(y + 22.0)], one);
                    text(m, what, f[F_SMALL], MUTED, [px(x0 + 196.0), px(y), px(x0 + card_w - 20.0), px(y + 22.0)], one);
                }
            }
            text(m, &st.status, f[F_SMALL], MUTED, [px(x0), px(H - FOOT), px(W - PAD - 250.0), px(H - 8.0)], one);
        },
    );
}

/// Owner-drawn switches and buttons.
fn draw_item(st: &State, di: &DRAWITEMSTRUCT) {
    let r = di.rcItem;
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    let s = st.scale;
    let focus = di.itemState.0 & ODS_FOCUS.0 != 0;
    let pressed = di.itemState.0 & ODS_SELECTED.0 != 0;
    let id = di.CtlID as usize;
    let switch_on = st.switches.iter().find(|x| x.0 == di.hwndItem).map(|x| x.2).or_else(|| st.macro_switches.iter().find(|x| x.0 == di.hwndItem).map(|x| x.2));
    if let Some(on) = switch_on {
        blit(
            di.hDC,
            r.left,
            r.top,
            w,
            h,
            |p| {
                p.fill(CARD);
                let (tw, th) = (44.0 * s, 24.0 * s);
                let (tx, ty) = ((w as f32 - tw) / 2.0, (h as f32 - th) / 2.0);
                if focus {
                    p.rrect(tx - 3.0 * s, ty - 3.0 * s, tw + 6.0 * s, th + 6.0 * s, th / 2.0 + 3.0 * s, TEAL, 0.35);
                }
                p.rrect(tx, ty, tw, th, th / 2.0, if on { TEAL } else { OFF }, 1.0);
                if !on {
                    p.rrect(tx + s, ty + s, tw - 2.0 * s, th - 2.0 * s, th / 2.0 - s, FIELD, 0.55);
                }
                let kx = if on { tx + tw - th / 2.0 } else { tx + th / 2.0 };
                p.circle(kx, ty + th / 2.0 + 0.8 * s, 9.5 * s, 0x000000, 0.12);
                p.circle(kx, ty + th / 2.0, 9.0 * s, 0xFFFFFF, 1.0);
            },
            |_| {},
        );
        return;
    }
    let primary = id == ID_SAVE;
    let danger = (ID_MACRO_DEL..ID_MACRO_DEL + 8).contains(&id);
    // Delete sits on a card; footer/refresh buttons sit on the page background.
    let bg = if danger { CARD } else { BG };
    let label = match id {
        ID_SAVE => "Save",
        ID_CANCEL => "Cancel",
        id if (ID_MACRO_DEL..ID_MACRO_DEL + 8).contains(&id) => "Delete",
        _ => "Refresh from Google",
    };
    blit(
        di.hDC,
        r.left,
        r.top,
        w,
        h,
        |p| {
            p.fill(bg);
            let rad = 11.0 * s;
            if focus {
                p.rrect(0.0, 0.0, w as f32, h as f32, rad + 2.0 * s, TEAL, 0.3);
            }
            let inset = 2.0 * s;
            let (bw, bh) = (w as f32 - 2.0 * inset, h as f32 - 2.0 * inset);
            if primary {
                p.rrect(inset, inset + 2.0 * s, bw, bh, rad, 0x000000, 0.3);
                p.rrect(inset, inset, bw, bh, rad, if pressed { TEAL_DARK } else { TEAL }, 1.0);
            } else {
                p.rrect(inset, inset, bw, bh, rad, if danger { AMBER } else { LINE }, if danger { 0.55 } else { 1.0 });
                p.rrect(inset + s, inset + s, bw - 2.0 * s, bh - 2.0 * s, rad - s, if pressed { 0x27364D } else { 0x1B2A42 }, 1.0);
            }
        },
        |m| {
            let color = if primary {
                0xFFFFFF
            } else if danger {
                AMBER
            } else {
                INK
            };
            text(m, label, st.fonts[F_BUTTON], color, [0, 0, w, h], DT_SINGLELINE.0 | DT_VCENTER.0 | DT_CENTER.0);
        },
    );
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
                SetTextColor(dc, cref(INK));
                windows::Win32::Graphics::Gdi::SetBkColor(dc, cref(if edit { FIELD } else { CARD }));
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
