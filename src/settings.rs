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
        Graphics::{
            Dwm::{DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DwmSetWindowAttribute},
            Gdi::{
                BeginPaint, CLEARTYPE_QUALITY, CreateSolidBrush, DeleteObject, EndPaint, FW_NORMAL, HBRUSH, HDC, HFONT, InvalidateRect, PAINTSTRUCT,
                RDW_ALLCHILDREN, RDW_INVALIDATE, RedrawWindow, ScreenToClient, SetTextColor,
            },
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{DRAWITEMSTRUCT, EM_SETCUEBANNER, ODS_FOCUS, ODS_SELECTED},
            Input::KeyboardAndMouse::SetFocus,
            WindowsAndMessaging::{
                AdjustWindowRectEx, AppendMenuW, BN_CLICKED, BS_OWNERDRAW, CS_HREDRAW, CS_VREDRAW, CreateIconFromResourceEx, CreatePopupMenu, CreateWindowExW,
                DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, ES_AUTOHSCROLL, ES_PASSWORD, GetClientRect, GetCursorPos, GetSystemMetrics,
                GetWindowRect, GetWindowTextW, HICON, HMENU, ICON_BIG, ICON_SMALL, IDC_ARROW, IDC_HAND, IsDialogMessageW, IsWindow, LR_DEFAULTCOLOR,
                LoadCursorW, MF_CHECKED, MF_STRING, MSG, RegisterClassW, SM_CXICON, SM_CXSCREEN, SM_CXSMICON, SM_CYSCREEN, SW_HIDE, SW_SHOW, SW_SHOWNORMAL,
                SendMessageW, SetCursor, SetForegroundWindow, ShowWindow, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_TOPALIGN, TrackPopupMenu, WINDOW_EX_STYLE,
                WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT, WM_DESTROY, WM_DRAWITEM, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_PAINT, WM_SETCURSOR,
                WM_SETFONT, WM_SETICON, WNDCLASSW, WS_CAPTION, WS_CHILD, WS_CLIPCHILDREN, WS_MINIMIZEBOX, WS_SYSMENU, WS_TABSTOP,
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

// Layout at 96 DPI. Rows are measured from their text; the window is as tall as its tallest page.
const W: f32 = 980.0;
const SIDEBAR: f32 = 240.0;
const PAD: f32 = 40.0;
const LOGO: f32 = 36.0;
const NAV_TOP: f32 = 104.0;
const NAV_H: f32 = 38.0;
const NAV_GAP: f32 = 4.0;
/// Page title and description above the first card.
const HEAD_H: f32 = 112.0;
/// Row padding: left/right inside the card, top/bottom around the text, and the least height.
const ROW_X: f32 = 20.0;
const ROW_PAD: f32 = 14.0;
const ROW_MIN: f32 = 64.0;
const CTL_W: f32 = 260.0;
const SWITCH_W: f32 = 52.0;
const DELETE_W: f32 = 84.0;
const GAP: f32 = 16.0;
const FOOT: f32 = 68.0;
const SHORTCUTS_H: f32 = 136.0;
const TITLE_PX: f32 = 14.5;
const DESC_PX: f32 = 12.5;
/// Sidebar icons (Segoe Fluent Icons): settings, microphone, robot, mouse, shield, lightning.
const NAV_ICONS: [char; 6] = ['\u{E713}', '\u{E720}', '\u{E99A}', '\u{E962}', '\u{EA18}', '\u{E945}'];
const SHORTCUTS: [(&str, &str); 3] =
    [("Ctrl+Shift+Space", "Start or stop talking"), ("Ctrl+Shift+T", "Type instead of talk (same conversation)"), ("Esc+Esc", "Stop everything, right now")];
/// The app icon file (PNG entries at 16–256 px), for the window icon and the sidebar logo.
const ICO: &[u8] = include_bytes!("../assets/icon.ico");
const NO_MACROS: &str =
    "When you ask for the same reversible thing three times, Ottoman suggests it here \u{2014} nothing runs instantly until you turn it on.";

// Colours come from the shared theme (0xRRGGBB): light surfaces, black accents.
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
    Thinking,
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
        page: 2,
        key: Key::Thinking,
        kind: Kind::Combo,
        title: "Thinking",
        desc: "Snappy answers sooner; Balanced deliberates more before acting. Applies to the next conversation.",
    },
    Row {
        page: 3,
        key: Key::Pointer,
        kind: Kind::Switch,
        title: "Ottoman's pointer",
        desc: "An arrow glides to whatever Ottoman clicks, in your apps and over Chrome. It fades away when idle.",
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

/// One control or block on a page: its top and height, at 96 DPI in client coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Slot {
    top: f32,
    h: f32,
}

impl Slot {
    fn bottom(&self) -> f32 {
        self.top + self.h
    }
}

/// Where everything goes, measured once from the real text so nothing overflows.
#[derive(Clone, Debug, Default)]
struct Layout {
    /// One slot per entry in `ROWS`.
    rows: Vec<Slot>,
    /// One slot per macro row.
    macros: Vec<Slot>,
    /// Per page: the block under its settings (shortcuts, refresh, always-on, empty note).
    extra: [Slot; 6],
    /// Client height that fits the tallest page.
    height: f32,
}

/// Room for a row's text: the card minus padding, the gap and its control.
fn text_room(ctl_w: f32) -> f32 {
    card_w() - 2.0 * ROW_X - 24.0 - ctl_w
}

fn card_w() -> f32 {
    W - SIDEBAR - 2.0 * PAD
}

fn ctl_width(kind: Kind) -> f32 {
    if kind == Kind::Switch { SWITCH_W } else { CTL_W }
}

/// Height of text at 96 DPI when laid out at scale `k` (so wrapping matches what is drawn).
fn measure(s: &str, px: f32, bold: bool, max_w: f32, k: f32) -> f32 {
    let weight = if bold { d2d::DWRITE_FONT_WEIGHT_SEMI_BOLD } else { d2d::DWRITE_FONT_WEIGHT_REGULAR };
    d2d::text(s, px * k, weight, max_w * k).map_or(px * 1.3 * ((s.chars().count() as f32 * px * 0.55) / max_w).ceil().max(1.0), |t| t.h / k)
}

/// Height of a row with this title and description next to a control `ctl_w` wide.
fn row_height(title: &str, desc: &str, ctl_w: f32, k: f32) -> f32 {
    let room = text_room(ctl_w);
    (2.0 * ROW_PAD + measure(title, TITLE_PX, true, room, k) + 3.0 + measure(desc, DESC_PX, false, room, k)).max(ROW_MIN)
}

/// Lays out every page: settings rows stacked in one card from `HEAD_H`, then the page's extra block.
fn layout(macros: &[(String, String, bool)], k: f32) -> Layout {
    let mut l = Layout { rows: vec![Slot::default(); ROWS.len()], ..Default::default() };
    let mut bottom = [HEAD_H; 6];
    for (i, row) in ROWS.iter().enumerate() {
        let h = row_height(row.title, row.desc, ctl_width(row.kind), k);
        l.rows[i] = Slot { top: bottom[row.page], h };
        bottom[row.page] += h;
    }
    let mut y = HEAD_H;
    for (title, desc, _) in macros {
        let h = row_height(title, desc, SWITCH_W + 12.0 + DELETE_W, k);
        l.macros.push(Slot { top: y, h });
        y += h;
    }
    bottom[5] = y;
    for (page, b) in bottom.iter().enumerate() {
        let top = if *b > HEAD_H { b + GAP } else { HEAD_H };
        let h = match page {
            0 => SHORTCUTS_H,
            2 => 36.0,
            4 => 2.0 * ROW_PAD + 20.0 + 4.0 + measure(ALWAYS_ON, DESC_PX, false, card_w() - 2.0 * ROW_X, k),
            5 if macros.is_empty() => 2.0 * ROW_PAD + 20.0 + 4.0 + measure(NO_MACROS, DESC_PX, false, card_w() - 2.0 * ROW_X, k),
            _ => 0.0,
        };
        l.extra[page] = Slot { top, h };
    }
    l.height = l.extra.iter().map(|s| s.bottom()).fold(0.0, f32::max).max(500.0) + GAP + FOOT;
    l
}

/// The PNG inside the icon file closest to `want` pixels (the smallest at least that big, else the largest).
fn ico_png(ico: &[u8], want: u32) -> Option<&[u8]> {
    let n = u16::from_le_bytes([*ico.get(4)?, *ico.get(5)?]) as usize;
    let mut entries: Vec<(u32, &[u8])> = (0..n)
        .filter_map(|i| {
            let e = ico.get(6 + 16 * i..22 + 16 * i)?;
            let size = u32::from_le_bytes(e[8..12].try_into().ok()?) as usize;
            let off = u32::from_le_bytes(e[12..16].try_into().ok()?) as usize;
            let data = ico.get(off..off.checked_add(size)?)?;
            data.starts_with(b"\x89PNG").then_some((if e[0] == 0 { 256 } else { e[0] as u32 }, data))
        })
        .collect();
    entries.sort_by_key(|e| e.0);
    entries.iter().find(|e| e.0 >= want).or(entries.last()).map(|e| e.1)
}

/// A dropdown: an owner-drawn button showing the choice; clicking it opens a menu of `items`.
struct Select {
    hwnd: HWND,
    key: Key,
    items: Vec<String>,
    at: usize,
}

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
    selects: Vec<Select>,
    /// Macro rows on the Macros page: (phrase, description, deleted in this window).
    macro_rows: Vec<(String, String, bool)>,
    macro_switches: Vec<(HWND, String, bool)>,
    macro_deletes: Vec<(HWND, String)>,
    /// Model ids behind the Live and Decision dropdowns.
    ids: [Vec<String>; 2],
    voices: Vec<String>,
    /// The GDI font for the native edit controls (everything else is DirectWrite).
    font: HFONT,
    status: String,
    /// A new API key was saved (it takes effect after a restart).
    key_changed: bool,
    fetch_rx: Option<std::sync::mpsc::Receiver<Result<Catalog, String>>>,
    well_brush: HBRUSH,
    /// The window's small and big icons, destroyed with it.
    icons: [Option<HICON>; 2],
    layout: Layout,
    logo: Option<d2d::Image>,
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

fn build(cfg: Arc<Mutex<Config>>) -> Result<(), String> {
    // SAFETY: Win32 window and control creation on the UI thread; handles are checked and live until WM_DESTROY.
    unsafe {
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

        let scale = crate::d2d::scale();
        let sc = |v: f32| (v * scale).round() as i32;
        let macros = crate::reflex::Macros::open().list();
        let macro_rows: Vec<(String, String, bool)> = macros
            .iter()
            .take(8)
            .map(|m| {
                let desc = format!(
                    "{} step{}: {}{}",
                    m.steps.len(),
                    if m.steps.len() == 1 { "" } else { "s" },
                    m.steps.join(" ; "),
                    if m.enabled { "" } else { "  (suggested — off until you enable it)" }
                );
                (format!("\u{201c}{}\u{201d}", m.phrase), desc, false)
            })
            .collect();
        let lay = layout(&macro_rows, scale);

        let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
        let ex = WINDOW_EX_STYLE(0);
        let mut rc = RECT { left: 0, top: 0, right: sc(W), bottom: sc(lay.height) };
        AdjustWindowRectEx(&mut rc, style, false, ex).map_err(|e| e.to_string())?;
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
        let (x, y) = ((GetSystemMetrics(SM_CXSCREEN) - w) / 2, ((GetSystemMetrics(SM_CYSCREEN) - h) / 2).max(0));
        let title = wide("Ottoman Settings");
        let hwnd = CreateWindowExW(ex, w!("OttomanSettings"), PCWSTR(title.as_ptr()), style, x, y, w, h, None, None, Some(HINSTANCE(instance.0)), None)
            .map_err(|e| format!("Could not create the settings window: {e}"))?;
        // A light title bar that matches the page (Windows 11; ignored elsewhere).
        let caption = cref(RAIL);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, &caption as *const _ as _, size_of_val(&caption) as u32);
        let border = cref(HAIR);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &border as *const _ as _, size_of_val(&border) as u32);

        let font = crate::fonts::ui(sc(14.0), FW_NORMAL.0 as i32, CLEARTYPE_QUALITY);
        let c = cfg.lock().unwrap().clone();
        let builtin = default_catalog();
        let x0 = SIDEBAR + PAD;
        let ctl_x = x0 + card_w() - ROW_X - CTL_W;
        let button_style = WINDOW_STYLE(WS_CHILD.0 | WS_TABSTOP.0 | BS_OWNERDRAW as u32);
        let mut ctls = vec![];
        let mut switches = vec![];
        let mut selects = vec![];
        let mut ids: [Vec<String>; 2] = Default::default();
        let mut voices = vec![];
        for (r, row) in ROWS.iter().enumerate() {
            let slot = lay.rows[r];
            let mid = slot.top + slot.h / 2.0;
            let id = ID_ROW + r;
            let hwnd_c = match row.kind {
                Kind::Switch => {
                    let h = control(
                        hwnd,
                        w!("BUTTON"),
                        row.title,
                        button_style,
                        [sc(x0 + card_w() - ROW_X - SWITCH_W), sc(mid - 16.0), sc(SWITCH_W), sc(32.0)],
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
                        [sc(ctl_x + 12.0), sc(mid - 10.0), sc(CTL_W - 24.0), sc(20.0)],
                        id,
                    );
                    SendMessageW(h, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
                    let cue = wide(match (secret, crate::config::saved_key().is_some(), std::env::var("GEMINI_API_KEY").is_ok_and(|k| !k.trim().is_empty())) {
                        (false, _, _) => "Optional",
                        (true, true, _) => "Saved \u{2014} paste a new one to replace",
                        (true, false, true) => "Using GEMINI_API_KEY",
                        (true, false, false) => "Paste your key",
                    });
                    SendMessageW(h, EM_SETCUEBANNER, Some(WPARAM(1)), Some(LPARAM(cue.as_ptr() as isize)));
                    h
                }
                Kind::Combo => {
                    let h = control(hwnd, w!("BUTTON"), row.title, button_style, [sc(ctl_x), sc(mid - 18.0), sc(CTL_W), sc(36.0)], id);
                    let (items, at) = match row.key {
                        Key::Talk => (vec!["Press to start and stop".to_string(), "Hold while talking".to_string()], usize::from(c.hold_to_talk)),
                        Key::Voice => {
                            voices = VOICES.iter().map(|v| v.to_string()).collect();
                            if !voices.contains(&c.voice) {
                                voices.insert(0, c.voice.clone());
                            }
                            let at = voices.iter().position(|v| *v == c.voice).unwrap_or(0);
                            (voices.clone(), at)
                        }
                        Key::Speed => (
                            crate::motion::Speed::ALL.iter().map(|s| s.label().to_string()).collect(),
                            crate::motion::Speed::ALL.iter().position(|s| *s == c.speed).unwrap_or(1),
                        ),
                        Key::Thinking => (vec!["Snappy".to_string(), "Balanced".to_string()], usize::from(c.thinking.eq_ignore_ascii_case("MEDIUM"))),
                        Key::Live => model_items(&builtin.live, &c.model, &mut ids[0]),
                        Key::Decision => model_items(&builtin.decision, &c.decision_model, &mut ids[1]),
                        _ => (vec![], 0),
                    };
                    selects.push(Select { hwnd: h, key: row.key, items, at });
                    h
                }
            };
            ctls.push(Ctl { hwnd: hwnd_c, page: Some(row.page), key: Some(row.key) });
        }
        // Macros page: a switch and Delete per suggested/enabled macro (first eight; the store caps at 24).
        let mut macro_switches = vec![];
        let mut macro_deletes = vec![];
        for (i, m) in macros.iter().take(8).enumerate() {
            let mid = lay.macros[i].top + lay.macros[i].h / 2.0;
            let sw = control(
                hwnd,
                w!("BUTTON"),
                &m.phrase,
                button_style,
                [sc(x0 + card_w() - ROW_X - SWITCH_W), sc(mid - 16.0), sc(SWITCH_W), sc(32.0)],
                ID_MACRO + i,
            );
            macro_switches.push((sw, m.phrase.clone(), m.enabled));
            ctls.push(Ctl { hwnd: sw, page: Some(5), key: None });
            let del = control(
                hwnd,
                w!("BUTTON"),
                "Delete",
                button_style,
                [sc(x0 + card_w() - ROW_X - SWITCH_W - 12.0 - DELETE_W), sc(mid - 17.0), sc(DELETE_W), sc(34.0)],
                ID_MACRO_DEL + i,
            );
            macro_deletes.push((del, m.phrase.clone()));
            ctls.push(Ctl { hwnd: del, page: Some(5), key: None });
        }
        let button =
            |text: &str, x: f32, y: f32, w: f32, id: usize| -> HWND { control(hwnd, w!("BUTTON"), text, button_style, [sc(x), sc(y), sc(w), sc(36.0)], id) };
        ctls.push(Ctl { hwnd: button("Refresh from Google", x0 + card_w() - 196.0, lay.extra[2].top, 196.0, ID_REFRESH), page: Some(2), key: None });
        let foot_y = lay.height - FOOT / 2.0 - 18.0;
        ctls.push(Ctl { hwnd: button("Cancel", W - PAD - 112.0 - 10.0 - 104.0, foot_y, 104.0, ID_CANCEL), page: None, key: None });
        ctls.push(Ctl { hwnd: button("Save", W - PAD - 112.0, foot_y, 112.0, ID_SAVE), page: None, key: None });

        let logo = ico_png(ICO, sc(LOGO) as u32).and_then(d2d::Image::from_png);
        // The Ottoman icon in the title bar (small) and taskbar/Alt+Tab (big), built from the embedded icon file at
        // this DPI, so it shows even where the exe's icon resource is missing (examples) or the wrong size.
        let icons = [(ICON_SMALL, GetSystemMetrics(SM_CXSMICON)), (ICON_BIG, GetSystemMetrics(SM_CXICON))].map(|(kind, size)| {
            let icon = ico_png(ICO, size as u32).and_then(|png| CreateIconFromResourceEx(png, true, 0x0003_0000, size, size, LR_DEFAULTCOLOR).ok());
            if let Some(icon) = icon {
                SendMessageW(hwnd, WM_SETICON, Some(WPARAM(kind as usize)), Some(LPARAM(icon.0 as isize)));
            }
            icon
        });
        let st = State {
            hwnd,
            cfg,
            page: 0,
            scale,
            ctls,
            switches,
            selects,
            macro_rows,
            macro_switches,
            macro_deletes,
            ids,
            voices,
            font,
            status: String::new(),
            key_changed: false,
            fetch_rx: None,
            well_brush: CreateSolidBrush(cref(WELL)),
            icons,
            layout: lay,
            logo,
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
    // SAFETY: invalidates our own window and its children.
    unsafe {
        let _ = RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE | RDW_ALLCHILDREN);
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

/// Display names for a model dropdown and the ids behind them (written to `ids`); `current` is kept (added on
/// top if the catalog lacks it) and selected.
fn model_items(items: &[ModelInfo], current: &str, ids: &mut Vec<String>) -> (Vec<String>, usize) {
    let mut list: Vec<(String, String)> = items.iter().map(|m| (m.id.clone(), m.name.clone())).collect();
    if !current.is_empty() && !list.iter().any(|(id, _)| id == current) {
        list.insert(0, (current.to_string(), current.to_string()));
    }
    let at = list.iter().position(|(id, _)| id == current).unwrap_or(0);
    *ids = list.iter().map(|(id, _)| id.clone()).collect();
    (list.into_iter().map(|(_, n)| n).collect(), at)
}

fn select(st: &State, key: Key) -> Option<&Select> {
    st.selects.iter().find(|s| s.key == key)
}

fn combo_index(st: &State, key: Key) -> Option<usize> {
    select(st, key).map(|s| s.at)
}

fn ctl(st: &State, key: Key) -> HWND {
    st.ctls.iter().find(|c| c.key == Some(key)).map(|c| c.hwnd).unwrap_or_default()
}

/// Repopulates the model dropdowns from `cat`, keeping whatever is selected.
fn refill(st: &mut State, cat: &Catalog) {
    for (i, (key, list)) in [(Key::Live, &cat.live), (Key::Decision, &cat.decision)].into_iter().enumerate() {
        let pick = combo_index(st, key).and_then(|j| st.ids[i].get(j).cloned()).unwrap_or_default();
        let (items, at) = model_items(list, &pick, &mut st.ids[i]);
        if let Some(s) = st.selects.iter_mut().find(|s| s.key == key) {
            s.items = items;
            s.at = at;
        }
    }
}

fn start_fetch(st: &mut State) {
    let key = match api_key() {
        Ok(k) => k,
        Err(_) => {
            st.status = "No Gemini API key yet. Showing the built-in free models.".into();
            return;
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            let (tx, rx) = std::sync::mpsc::channel();
            st.fetch_rx = Some(rx);
            st.status = "Checking Google for every Gemini model your key can use\u{2026}".into();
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
    // SAFETY: reads our own edit control into a local buffer.
    let n = unsafe { GetWindowTextW(ctl(st, Key::Name), &mut buf) };
    c.user_name = String::from_utf16_lossy(&buf[..n.max(0) as usize]).trim().to_string();
    c.hold_to_talk = combo_index(st, Key::Talk) == Some(1);
    if let Some(i) = combo_index(st, Key::Speed) {
        c.speed = crate::motion::Speed::ALL[i.min(2)];
    }
    if let Some(i) = combo_index(st, Key::Thinking) {
        c.thinking = if i == 1 { "MEDIUM".into() } else { "LOW".into() };
    }
    if let Some(v) = combo_index(st, Key::Voice).and_then(|i| st.voices.get(i)) {
        c.voice = v.clone();
    }
    for (i, key) in [Key::Live, Key::Decision].into_iter().enumerate() {
        if let Some(id) = combo_index(st, key).and_then(|j| st.ids[i].get(j)).cloned() {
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

/// Opens a dropdown's menu under it and keeps the choice. The menu runs its own message loop, so no state is
/// borrowed while it is open.
fn open_select(hwnd: HWND, button: HWND) {
    let Some((items, at)) = with(|st| st.selects.iter().find(|s| s.hwnd == button).map(|s| (s.items.clone(), s.at))).flatten() else { return };
    // SAFETY: a popup menu owned by our window, destroyed before returning.
    let picked = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        for (i, item) in items.iter().enumerate() {
            let text = wide(item);
            let flags = if i == at { MF_STRING | MF_CHECKED } else { MF_STRING };
            let _ = AppendMenuW(menu, flags, i + 1, PCWSTR(text.as_ptr()));
        }
        let mut r = RECT::default();
        let _ = GetWindowRect(button, &mut r);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN, r.left, r.bottom + 4, None, hwnd, None);
        let _ = DestroyMenu(menu);
        cmd.0 as usize
    };
    if picked > 0 {
        with(|st| {
            if let Some(s) = st.selects.iter_mut().find(|s| s.hwnd == button) {
                s.at = picked - 1;
            }
        });
        // SAFETY: redraws our own control.
        unsafe {
            let _ = InvalidateRect(Some(button), None, false);
        }
    }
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
                    row.1 = "Deleted \u{2014} press Save to confirm.".into();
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
            let child = ctl_by_id(hwnd, id);
            if with(|st| st.selects.iter().any(|s| s.hwnd == child)).unwrap_or(false) {
                open_select(hwnd, child);
                return;
            }
            with(|st| {
                if let Some(sw) = st.switches.iter_mut().find(|s| s.0 == child) {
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

/// One line of text vertically centred on `cy`, cut with "…" if it is too long.
#[allow(clippy::too_many_arguments)]
fn label_mid(c: &Canvas, s: &str, px: f32, bold: bool, hex: u32, x: f32, cy: f32, max_w: f32) {
    let weight = if bold { d2d::DWRITE_FONT_WEIGHT_SEMI_BOLD } else { d2d::DWRITE_FONT_WEIGHT_REGULAR };
    if let Some(t) = d2d::line(s, px, weight, max_w) {
        c.text(&t, (x, cy - t.h / 2.0), t.units(), hex, 1.0);
    }
}

/// An icon glyph centred on `at`.
fn glyph(c: &Canvas, g: char, px: f32, hex: u32, at: (f32, f32)) {
    if let Some(t) = d2d::icon(g, px) {
        c.text(&t, (at.0 - t.w / 2.0, at.1 - t.h / 2.0), t.units(), hex, 1.0);
    }
}

/// A white card with a hairline and a soft shadow; `dark` for the always-on safety card.
fn card(c: &Canvas, rect: (f32, f32, f32, f32), s: f32, dark: bool) {
    let r = 12.0 * s;
    c.fill_round_rect((rect.0, rect.1 + 1.0 * s, rect.2, rect.3 + 1.0 * s), r, 0x000000, 0.035);
    c.fill_round_rect(rect, r, if dark { DOT } else { 0xFFFFFF }, 1.0);
    if !dark {
        c.stroke_round_rect((rect.0 + 0.5, rect.1 + 0.5, rect.2 - 1.0, rect.3 - 1.0), r, 1.0, HAIR, 1.0);
    }
}

/// A row's title and description, top-aligned in its slot.
fn row_text(c: &Canvas, title: &str, desc: &str, slot: Slot, ctl_w: f32, s: f32) {
    let x = (SIDEBAR + PAD + ROW_X) * s;
    let room = text_room(ctl_w) * s;
    let h = label(c, title, TITLE_PX * s, true, DOT, (x, (slot.top + ROW_PAD) * s), room);
    label(c, desc, DESC_PX * s, false, QUIET, (x, (slot.top + ROW_PAD) * s + h + 3.0 * s), room);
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
    let l = &st.layout;
    let x0 = SIDEBAR + PAD;
    let cw = card_w();
    surface.draw((0, 0, rc.right, rc.bottom), |c| {
        c.fill_round_rect((0.0, 0.0, w, h), 0.0, PAGE, 1.0);
        // Side rail: logo and name, then the pages with icons; the open one sits on a white pill.
        c.fill_round_rect((0.0, 0.0, p(SIDEBAR), h), 0.0, RAIL, 1.0);
        c.fill_round_rect((p(SIDEBAR) - 1.0, 0.0, 1.0, h), 0.0, HAIR, 1.0);
        if let Some(img) = &st.logo {
            c.image(img, (p(24.0), p(26.0), p(LOGO), p(LOGO)));
        }
        label_mid(c, "Ottoman", p(18.0), true, DOT, p(24.0 + LOGO + 12.0), p(26.0 + LOGO / 2.0 - 9.0), p(140.0));
        label_mid(c, "Settings", p(12.5), false, QUIET, p(24.0 + LOGO + 12.0), p(26.0 + LOGO / 2.0 + 10.0), p(140.0));
        for (i, (name, _)) in PAGES.iter().enumerate() {
            let y = NAV_TOP + i as f32 * (NAV_H + NAV_GAP);
            let on = i == st.page;
            if on {
                card(c, (p(14.0), p(y), p(SIDEBAR - 28.0), p(NAV_H)), s * 0.75, false);
            }
            let ink = if on { DOT } else { QUIET };
            glyph(c, NAV_ICONS[i], p(15.0), ink, (p(36.0), p(y + NAV_H / 2.0)));
            label_mid(c, name, p(14.0), on, ink, p(56.0), p(y + NAV_H / 2.0), p(SIDEBAR - 72.0));
        }
        label_mid(c, concat!("Version ", env!("CARGO_PKG_VERSION")), p(12.0), false, QUIET, p(24.0), h - p(30.0), p(SIDEBAR - 40.0));

        let (name, desc) = PAGES[st.page];
        if let Some(t) = d2d::display(name, p(26.0), d2d::DWRITE_FONT_WEIGHT_SEMI_BOLD, p(cw)) {
            c.text(&t, (p(x0), p(32.0)), t.units(), DOT, 1.0);
        }
        label(c, desc, p(13.5), false, QUIET, (p(x0), p(70.0)), p(cw));

        // One card holds the page's settings, rows divided by hairlines.
        let rows: Vec<(usize, &Row)> = ROWS.iter().enumerate().filter(|(_, r)| r.page == st.page).collect();
        let group = |c: &Canvas, slots: &[Slot]| {
            if let (Some(first), Some(last)) = (slots.first(), slots.last()) {
                card(c, (p(x0), p(first.top), p(cw), p(last.bottom() - first.top)), s, false);
                for sl in &slots[1..] {
                    c.fill_round_rect((p(x0 + ROW_X), p(sl.top), p(cw - 2.0 * ROW_X), 1.0), 0.0, HAIR, 1.0);
                }
            }
        };
        group(c, &rows.iter().map(|(i, _)| l.rows[*i]).collect::<Vec<_>>());
        for (i, row) in &rows {
            let slot = l.rows[*i];
            row_text(c, row.title, row.desc, slot, ctl_width(row.kind), s);
            if row.kind == Kind::Edit {
                // The text box sits in a rounded well; the native edit inside it is borderless.
                well(c, (p(x0 + cw - ROW_X - CTL_W), p(slot.top + slot.h / 2.0 - 18.0), p(CTL_W), p(36.0)), s);
            }
        }
        let extra = l.extra[st.page];
        match st.page {
            0 => {
                // Shortcuts: the keys that run Ottoman, as key chips.
                card(c, (p(x0), p(extra.top), p(cw), p(extra.h)), s, false);
                label(c, "Shortcuts", p(TITLE_PX), true, DOT, (p(x0 + ROW_X), p(extra.top + ROW_PAD)), p(cw));
                for (i, (keys, what)) in SHORTCUTS.iter().enumerate() {
                    let cy = extra.top + 56.0 + i as f32 * 26.0;
                    let mut x = x0 + ROW_X;
                    for key in keys.split('+') {
                        if let Some(t) = d2d::text(key, p(12.0), d2d::DWRITE_FONT_WEIGHT_SEMI_BOLD, p(120.0)) {
                            let chip = (p(x), p(cy - 11.0), t.w + p(14.0), p(22.0));
                            c.fill_round_rect(chip, p(6.0), WELL, 1.0);
                            c.stroke_round_rect((chip.0 + 0.5, chip.1 + 0.5, chip.2 - 1.0, chip.3 - 1.0), p(6.0), 1.0, HAIR, 1.0);
                            c.text(&t, (p(x + 7.0), p(cy) - t.h / 2.0), t.units(), DOT, 1.0);
                            x += (t.w / s) + 14.0 + 6.0;
                        }
                    }
                    label_mid(c, what, p(DESC_PX + 0.5), false, QUIET, p(x0 + 230.0), p(cy), p(cw - 250.0));
                }
            }
            4 => {
                card(c, (p(x0), p(extra.top), p(cw), p(extra.h)), s, true);
                glyph(c, '\u{EA18}', p(15.0), 0xFFFFFF, (p(x0 + ROW_X + 8.0), p(extra.top + ROW_PAD + 10.0)));
                label(c, "Always on", p(TITLE_PX), true, 0xFFFFFF, (p(x0 + ROW_X + 24.0), p(extra.top + ROW_PAD)), p(cw));
                label(c, ALWAYS_ON, p(DESC_PX), false, 0xD1D5DB, (p(x0 + ROW_X), p(extra.top + ROW_PAD + 24.0)), p(cw - 2.0 * ROW_X));
            }
            5 => {
                if st.macro_rows.is_empty() {
                    card(c, (p(x0), p(extra.top), p(cw), p(extra.h)), s, false);
                    glyph(c, '\u{E945}', p(15.0), DOT, (p(x0 + ROW_X + 8.0), p(extra.top + ROW_PAD + 10.0)));
                    label(c, "No macros yet", p(TITLE_PX), true, DOT, (p(x0 + ROW_X + 24.0), p(extra.top + ROW_PAD)), p(cw));
                    label(c, NO_MACROS, p(DESC_PX), false, QUIET, (p(x0 + ROW_X), p(extra.top + ROW_PAD + 24.0)), p(cw - 2.0 * ROW_X));
                }
                group(c, &l.macros);
                for (i, (title, desc, _)) in st.macro_rows.iter().enumerate() {
                    row_text(c, title, desc, l.macros[i], SWITCH_W + 12.0 + DELETE_W, s);
                }
            }
            _ => {}
        }
        // Footer: hairline, status, and the Cancel/Save buttons (child controls).
        let foot = l.height - FOOT;
        c.fill_round_rect((p(x0), p(foot), p(cw), 1.0), 0.0, HAIR, 1.0);
        label_mid(c, &st.status, p(12.5), false, QUIET, p(x0), p(foot + FOOT / 2.0), p(cw - 260.0));
    });
    surface.blit(dc, (0, 0));
}

/// A rounded input well (text boxes and dropdowns).
fn well(c: &Canvas, rect: (f32, f32, f32, f32), s: f32) {
    c.fill_round_rect(rect, 9.0 * s, WELL, 1.0);
    c.stroke_round_rect((rect.0 + 0.5, rect.1 + 0.5, rect.2 - 1.0, rect.3 - 1.0), 9.0 * s, 1.0, HAIR, 1.0);
}

/// Owner-drawn switches, dropdowns and buttons.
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
    let select = st.selects.iter().find(|x| x.hwnd == di.hwndItem);
    let danger = (ID_MACRO_DEL..ID_MACRO_DEL + 8).contains(&id);
    // Everything on a card sits on white; footer/refresh buttons sit on the page.
    let on_card = switch_on.is_some() || select.is_some() || danger;
    surface.draw((0, 0, w, h), |c| {
        c.fill_round_rect((0.0, 0.0, wf, hf), 0.0, if on_card { 0xFFFFFF } else { PAGE }, 1.0);
        let ring = |c: &Canvas, rect: (f32, f32, f32, f32), r: f32| {
            if focus {
                c.stroke_round_rect(rect, r, 1.5 * s, DOT, 0.5);
            }
        };
        if let Some(on) = switch_on {
            let (tw, th) = (40.0 * s, 22.0 * s);
            let (tx, ty) = ((wf - tw) / 2.0, (hf - th) / 2.0);
            ring(c, (tx - 2.5 * s, ty - 2.5 * s, tw + 5.0 * s, th + 5.0 * s), th / 2.0 + 2.5 * s);
            c.fill_round_rect((tx, ty, tw, th), th / 2.0, if on { DOT } else { 0xD4D4DA }, 1.0);
            let kx = if on { tx + tw - th / 2.0 } else { tx + th / 2.0 };
            c.fill_circle((kx, ty + th / 2.0 + 0.6 * s), 8.5 * s, 0x000000, 0.12);
            c.fill_circle((kx, ty + th / 2.0), 8.0 * s, 0xFFFFFF, 1.0);
            return;
        }
        if let Some(sel) = select {
            let rect = (1.0, 1.0, wf - 2.0, hf - 2.0);
            well(c, rect, s);
            ring(c, rect, 9.0 * s);
            let text = sel.items.get(sel.at).map_or("", |t| t.as_str());
            label_mid(c, text, 13.5 * s, false, DOT, 12.0 * s, hf / 2.0, wf - 44.0 * s);
            glyph(c, '\u{E70D}', 10.0 * s, QUIET, (wf - 18.0 * s, hf / 2.0));
            return;
        }
        let (text, fill, ink, line) = match id {
            ID_SAVE => ("Save", if pressed { 0x333333 } else { DOT }, 0xFFFFFF, None),
            _ if danger => ("Delete", if pressed { 0xFEE2E2 } else { 0xFFFFFF }, 0xB91C1C, Some(0xF3C4C4)),
            ID_CANCEL => ("Cancel", if pressed { WELL } else { 0xFFFFFF }, DOT, Some(HAIR)),
            _ => ("Refresh from Google", if pressed { WELL } else { 0xFFFFFF }, DOT, Some(HAIR)),
        };
        let rect = (1.0, 1.0, wf - 2.0, hf - 2.0);
        let r = 9.0 * s;
        c.fill_round_rect(rect, r, fill, 1.0);
        if let Some(line) = line {
            c.stroke_round_rect((rect.0 + 0.5, rect.1 + 0.5, rect.2 - 1.0, rect.3 - 1.0), r, 1.0, line, 1.0);
        }
        ring(c, (rect.0 + 0.75, rect.1 + 0.75, rect.2 - 1.5, rect.3 - 1.5), r);
        if let Some(t) = d2d::text(text, 13.5 * s, d2d::DWRITE_FONT_WEIGHT_SEMI_BOLD, wf) {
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
    let i = ((y - NAV_TOP) / (NAV_H + NAV_GAP)) as usize;
    (i < PAGES.len() && (y - NAV_TOP) - i as f32 * (NAV_H + NAV_GAP) <= NAV_H).then_some(i)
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
        WM_CTLCOLOREDIT => {
            let dc = HDC(w.0 as *mut _);
            // SAFETY: colours an edit in our own window.
            unsafe {
                SetTextColor(dc, cref(DOT));
                windows::Win32::Graphics::Gdi::SetBkColor(dc, cref(WELL));
            }
            LRESULT(with(|st| st.well_brush.0 as isize).unwrap_or(0))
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
                    // SAFETY: frees the font and brush created in `build`.
                    unsafe {
                        let _ = DeleteObject(st.font.into());
                        let _ = DeleteObject(st.well_brush.into());
                        for icon in st.icons.into_iter().flatten() {
                            let _ = DestroyIcon(icon);
                        }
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

    #[test]
    fn rows_are_tall_enough_for_their_text_and_the_window_fits_every_page() {
        let l = layout(&[("\u{201c}scroll down twice\u{201d}".into(), "2 steps: scroll down ; scroll down".into(), false)], 1.0);
        for (i, row) in ROWS.iter().enumerate() {
            let room = text_room(ctl_width(row.kind));
            let need = 2.0 * ROW_PAD + measure(row.title, TITLE_PX, true, room, 1.0) + 3.0 + measure(row.desc, DESC_PX, false, room, 1.0);
            assert!(l.rows[i].h + 0.5 >= need, "{} needs {need}, has {}", row.title, l.rows[i].h);
            assert!(l.rows[i].h >= ROW_MIN);
            // Rows on a page stack without gaps or overlaps, under the header.
            match ROWS[..i].iter().rposition(|r| r.page == row.page) {
                Some(j) => assert_eq!(l.rows[i].top, l.rows[j].bottom(), "{}", row.title),
                None => assert_eq!(l.rows[i].top, HEAD_H),
            }
        }
        let gemini = ROWS.iter().position(|r| r.key == Key::Gemini).unwrap();
        assert!(l.rows[gemini].h > ROW_MIN, "the API key's two-line note gets room");
        for (page, extra) in l.extra.iter().enumerate() {
            let rows_end = ROWS.iter().zip(&l.rows).filter(|(r, _)| r.page == page).map(|(_, s)| s.bottom()).fold(0.0, f32::max);
            assert!(extra.top >= rows_end, "page {page}: extra block below the rows");
            assert!(extra.bottom() + FOOT <= l.height, "page {page} fits above the footer");
        }
        assert_eq!(l.macros.len(), 1);
    }

    #[test]
    fn picks_the_logo_size_nearest_the_need() {
        let size = |want| d2d::Image::from_png(ico_png(ICO, want).unwrap()).map(|i| i.w);
        assert_eq!(size(36), Some(48));
        assert_eq!(size(48), Some(48));
        assert_eq!(size(1000), Some(256), "largest when none is big enough");
        assert!(ico_png(b"not an icon", 32).is_none());
    }
}
