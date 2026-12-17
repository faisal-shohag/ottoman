//! Settings window: pick the Gemini models Ottoman uses for voice (Live), the planner and safety decisions.
//!
//! Lists the free Gemini models built in, and refreshes from Google's Models API in the background to show
//! every compatible Gemini model available to the API key. Runs modeless on the main (UI) thread.

use std::{
    cell::RefCell,
    sync::{
        Arc, Mutex,
        atomic::{AtomicIsize, Ordering},
    },
    time::Duration,
};

use serde_json::Value;
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{
            ANTIALIASED_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DeleteObject, FW_NORMAL, FW_SEMIBOLD, HBRUSH, HDC, HFONT,
            OUT_DEFAULT_PRECIS, SetBkMode, SetTextColor, TRANSPARENT,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForSystem, SetThreadDpiAwarenessContext},
            Input::KeyboardAndMouse::SetFocus,
            WindowsAndMessaging::{
                AdjustWindowRectEx, BN_CLICKED, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow,
                GetSystemMetrics, HMENU, IDC_ARROW, IsDialogMessageW, IsWindow, LB_ADDSTRING, LB_GETCURSEL, LB_RESETCONTENT, LB_SETCURSEL,
                LBS_NOINTEGRALHEIGHT, LBS_NOTIFY, LoadCursorW, MSG, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_SHOWNORMAL, SendMessageW, SetForegroundWindow,
                SetWindowTextW, ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CTLCOLORSTATIC, WM_DESTROY, WM_SETFONT, WNDCLASSW,
                WS_BORDER, WS_CAPTION, WS_CHILD, WS_MINIMIZEBOX, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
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
    /// `generateContent` (the planner).
    pub planner: Vec<ModelInfo>,
    /// `createDecision` (the yes/no safety judge).
    pub decision: Vec<ModelInfo>,
}

impl Catalog {
    pub fn len(&self) -> usize {
        self.live.len() + self.planner.len() + self.decision.len()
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
        planner: vec![
            m("gemini-3.1-flash-lite", "Gemini 3.1 Flash-Lite"),
            m("gemini-3.5-flash-lite", "Gemini 3.5 Flash Lite"),
            m("gemini-3.8-flash", "Gemini 3.8 Flash"),
            m("gemini-3.7-flash", "Gemini 3.7 Flash"),
            m("gemini-3.6-flash", "Gemini 3.6 Flash"),
            m("gemini-3.5-flash", "Gemini 3.5 Flash"),
            m("gemini-3.1-flash-lite-preview", "Gemini 3.1 Flash Lite Preview"),
            m("gemini-3-flash-preview", "Gemini 3 Flash Preview"),
            m("gemini-flash-latest", "Gemini Flash Latest"),
            m("gemini-flash-lite-latest", "Gemini Flash-Lite Latest"),
            m("gemini-3.1-pro-preview", "Gemini 3.1 Pro Preview"),
            m("gemini-pro-latest", "Gemini Pro Latest"),
            m("gemini-2.5-pro", "Gemini 2.5 Pro"),
            m("gemini-2.5-flash", "Gemini 2.5 Flash"),
            m("gemini-2.5-flash-lite", "Gemini 2.5 Flash-Lite"),
            m("gemini-4-argon", "Gemini 4 Argon"),
            m("gemini-4-carbon", "Gemini 4 Carbon"),
            m("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
            m("gemini-4-neon", "Gemini 4 Neon"),
            m("gemini-omni-flash-preview", "Gemini Omni Flash Preview"),
            m("gemini-omni-1.1-flash", "Gemini Omni 1.1 Flash"),
            m("gemini-omni-1.2-flash", "Gemini Omni 1.2 Flash"),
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

/// Turns a `ListModels` response into the three role lists.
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
        if methods.contains(&"generateContent") {
            push(&mut c.planner);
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

const ID_SAVE: usize = 1;
const ID_CANCEL: usize = 2;
const ID_REFRESH: usize = 3;

const BG_COLOR: COLORREF = COLORREF(0x00F6_F8FA); // #FAF8F6
const DARK: COLORREF = COLORREF(0x0027_1811); // #111827
const MUTED: COLORREF = COLORREF(0x008B_7464); // #64748B
const ACCENT: COLORREF = COLORREF(0x00A6_B814); // #14B8A6

const CLIENT_W: f32 = 1120.0;
const CLIENT_H: f32 = 640.0;

struct State {
    hwnd: HWND,
    cfg: Arc<Mutex<Config>>,
    subtitle: HWND,
    status: HWND,
    lists: [HWND; 3],
    ids: [Vec<String>; 3],
    fonts: Vec<HFONT>,
    fetch_rx: Option<std::sync::mpsc::Receiver<Result<Catalog, String>>>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

static BG_BRUSH: AtomicIsize = AtomicIsize::new(0);

fn brush(slot: &AtomicIsize, color: COLORREF) -> HBRUSH {
    let h = slot.load(Ordering::Relaxed);
    if h == 0 {
        // SAFETY: creates a GDI brush kept for the life of the process (one per slot).
        let b = unsafe { CreateSolidBrush(color) };
        slot.store(b.0 as isize, Ordering::Relaxed);
        b
    } else {
        HBRUSH(h as *mut std::ffi::c_void)
    }
}

fn bg_brush() -> HBRUSH {
    brush(&BG_BRUSH, BG_COLOR)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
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
    let ready = STATE.with(|s| {
        let Ok(mut b) = s.try_borrow_mut() else { return None };
        let st = b.as_mut()?;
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
    });
    let Some(r) = ready else { return };
    STATE.with(|s| {
        let Ok(mut b) = s.try_borrow_mut() else { return };
        let Some(st) = b.as_mut() else { return };
        match r {
            Ok(cat) => {
                let n = cat.len();
                refill(st, &cat);
                set_text(st.status, &format!("Loaded {n} Gemini models from Google. Changes apply to the next conversation."));
            }
            Err(e) => set_text(st.status, &format!("Could not refresh from Google ({e}). Showing built-in free models.")),
        }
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

fn build(cfg: Arc<Mutex<Config>>) -> Result<(), String> {
    // SAFETY: Win32 window and control creation on the UI thread; handles are checked and live until WM_DESTROY.
    unsafe {
        // Same per-monitor DPI context as the orb so the window is crisp on scaled displays.
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: bg_brush(),
            lpszClassName: w!("OttomanSettings"),
            ..Default::default()
        };
        RegisterClassW(&class);

        let scale = GetDpiForSystem().max(96) as f32 / 96.0;
        let sc = |v: f32| (v * scale).round() as i32;
        let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let ex = WINDOW_EX_STYLE(0);
        let mut rc = RECT { left: 0, top: 0, right: sc(CLIENT_W), bottom: sc(CLIENT_H) };
        AdjustWindowRectEx(&mut rc, style, false, ex).map_err(|e| e.to_string())?;
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
        let (x, y) = ((GetSystemMetrics(SM_CXSCREEN) - w) / 2, (GetSystemMetrics(SM_CYSCREEN) - h) / 2);
        let title: Vec<u16> = wide("Ottoman Settings");
        let hwnd = CreateWindowExW(ex, w!("OttomanSettings"), PCWSTR(title.as_ptr()), style, x, y, w, h, None, None, Some(HINSTANCE(instance.0)), None)
            .map_err(|e| format!("Could not create the settings window: {e}"))?;

        let font = |px: f32, weight: i32| {
            CreateFontW(-sc(px), 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY, 0, w!("Segoe UI"))
        };
        let f_title = font(26.0, FW_SEMIBOLD.0 as i32);
        let f_heading = font(17.0, FW_SEMIBOLD.0 as i32);
        let f_body = font(15.0, FW_NORMAL.0 as i32);
        let f_small = font(13.0, FW_NORMAL.0 as i32);
        let set_font = |h: HWND, f: HFONT| {
            SendMessageW(h, WM_SETFONT, Some(WPARAM(f.0 as usize)), Some(LPARAM(1)));
        };

        let label = |text: &str, x: i32, y: i32, w: i32, h: i32, f: HFONT| -> HWND {
            let c = control(hwnd, w!("STATIC"), text, WS_CHILD | WS_VISIBLE, [x, y, w, h], None);
            SendMessageW(c, WM_SETFONT, Some(WPARAM(f.0 as usize)), Some(LPARAM(1)));
            c
        };

        let margin = sc(24.0);
        let gap = sc(14.0);
        let col_w = (sc(CLIENT_W) - margin * 2 - gap * 2) / 3;
        let col3_x = margin + (col_w + gap) * 2;
        let col_xs = [margin, margin + col_w + gap, col3_x];

        let _title = label("Gemini models", margin, sc(18.0), sc(CLIENT_W) - margin * 2, sc(34.0), f_title);
        let subtitle = label(
            "Choose the free Gemini models Ottoman uses. Changes apply to the next conversation.",
            margin,
            sc(56.0),
            sc(CLIENT_W) - margin * 2,
            sc(20.0),
            f_small,
        );

        let headings = ["Voice (Live)", "Planner (screen + commands)", "Decisions (safety checks)"];
        let list_top = sc(118.0);
        let list_h = sc(CLIENT_H) - list_top - sc(92.0);
        let mut lists = [HWND::default(); 3];
        let list_style = WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_VSCROLL.0 | WS_BORDER.0 | WS_TABSTOP.0 | LBS_NOINTEGRALHEIGHT as u32 | LBS_NOTIFY as u32);
        for i in 0..3 {
            let _ = label(headings[i], col_xs[i], sc(88.0), col_w, sc(24.0), f_heading);
            let lb = control(hwnd, w!("LISTBOX"), "", list_style, [col_xs[i], list_top, col_w, list_h], None);
            set_font(lb, f_body);
            lists[i] = lb;
        }

        let status = label("", margin, sc(596.0), sc(720.0), sc(20.0), f_small);

        let button = |text: &str, x: i32, w: i32, id: usize, default: bool| -> HWND {
            let bs = if default { BS_DEFPUSHBUTTON } else { BS_PUSHBUTTON };
            let h =
                control(hwnd, w!("BUTTON"), text, WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | bs as u32), [x, sc(588.0), w, sc(32.0)], Some(id));
            set_font(h, f_body);
            h
        };
        let save_x = sc(CLIENT_W) - margin - sc(104.0);
        let cancel_x = save_x - sc(12.0) - sc(100.0);
        let refresh_x = cancel_x - sc(12.0) - sc(100.0);
        button("Refresh", refresh_x, sc(100.0), ID_REFRESH, false);
        button("Cancel", cancel_x, sc(100.0), ID_CANCEL, false);
        button("Save", save_x, sc(104.0), ID_SAVE, true);

        let initial = cfg.lock().unwrap().clone();
        let builtin = default_catalog();
        let ids = [
            fill_list(lists[0], &builtin.live, &initial.model),
            fill_list(lists[1], &builtin.planner, &initial.planner_model),
            fill_list(lists[2], &builtin.decision, &initial.decision_model),
        ];

        STATE.with(|s| {
            *s.borrow_mut() = Some(State { hwnd, cfg, subtitle, status, lists, ids, fonts: vec![f_title, f_heading, f_body, f_small], fetch_rx: None });
        });
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(lists[0]));
        STATE.with(|s| {
            if let Ok(mut b) = s.try_borrow_mut()
                && let Some(st) = b.as_mut()
            {
                start_fetch(st);
            }
        });
    }
    Ok(())
}

fn control(parent: HWND, class: PCWSTR, text: &str, style: WINDOW_STYLE, pos: [i32; 4], id: Option<usize>) -> HWND {
    let [x, y, w, h] = pos;
    let text = wide(text);
    let menu = id.map(|i| HMENU(i as *mut std::ffi::c_void));
    // SAFETY: creates a child control of `parent`; class is a predefined control class.
    unsafe { CreateWindowExW(WINDOW_EX_STYLE(0), class, PCWSTR(text.as_ptr()), style, x, y, w, h, Some(parent), menu, None, None).unwrap_or_default() }
}

fn set_text(hwnd: HWND, text: &str) {
    let w = wide(text);
    // SAFETY: updates our own static control.
    unsafe {
        let _ = SetWindowTextW(hwnd, PCWSTR(w.as_ptr()));
    }
}

fn selected_id(lb: HWND, ids: &[String]) -> Option<String> {
    // SAFETY: plain listbox query.
    let idx = unsafe { SendMessageW(lb, LB_GETCURSEL, None, None) }.0;
    if idx < 0 { None } else { ids.get(idx as usize).cloned() }
}

/// Fills a listbox with model IDs and selects `current` (adding it at the top if the catalog lacks it).
fn fill_list(lb: HWND, items: &[ModelInfo], current: &str) -> Vec<String> {
    // SAFETY: messages to our own listbox.
    unsafe {
        SendMessageW(lb, LB_RESETCONTENT, None, None);
    }
    let mut ids: Vec<String> = Vec::new();
    let mut add = |id: &str| {
        let w = wide(id);
        // SAFETY: temporary string lives through the synchronous message.
        unsafe {
            SendMessageW(lb, LB_ADDSTRING, None, Some(LPARAM(w.as_ptr() as isize)));
        }
        ids.push(id.to_string());
    };
    if !current.is_empty() && !items.iter().any(|m| m.id == current) {
        add(current);
    }
    for m in items {
        add(&m.id);
    }
    let sel = ids.iter().position(|id| id == current).unwrap_or(0);
    if !ids.is_empty() {
        // SAFETY: valid index for our listbox.
        unsafe {
            SendMessageW(lb, LB_SETCURSEL, Some(WPARAM(sel)), None);
        }
    }
    ids
}

/// Repopulates the lists from `cat`, keeping whatever the user has selected.
fn refill(st: &mut State, cat: &Catalog) {
    let cfg = st.cfg.lock().unwrap().clone();
    let cat_lists = [&cat.live, &cat.planner, &cat.decision];
    let defaults = [&cfg.model, &cfg.planner_model, &cfg.decision_model];
    for i in 0..3 {
        let pick = selected_id(st.lists[i], &st.ids[i]).unwrap_or_else(|| defaults[i].clone());
        st.ids[i] = fill_list(st.lists[i], cat_lists[i], &pick);
    }
}

fn start_fetch(st: &mut State) {
    let key = match api_key() {
        Ok(k) => k,
        Err(_) => {
            set_text(st.status, "No GEMINI_API_KEY set. Showing the built-in free models.");
            return;
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            let (tx, rx) = std::sync::mpsc::channel();
            st.fetch_rx = Some(rx);
            set_text(st.status, "Checking Google for all available Gemini models…");
            handle.spawn(async move {
                let res = fetch_catalog(&key).await;
                let _ = tx.send(res);
            });
        }
        Err(e) => set_text(st.status, &format!("Could not start the model list refresh: {e}")),
    }
}

fn click(hwnd: HWND, id: usize) {
    match id {
        ID_SAVE => {
            let res = STATE.with(|s| {
                let Ok(mut b) = s.try_borrow_mut() else { return Err("busy".to_string()) };
                let Some(st) = b.as_mut() else { return Err("closed".to_string()) };
                let picks = [selected_id(st.lists[0], &st.ids[0]), selected_id(st.lists[1], &st.ids[1]), selected_id(st.lists[2], &st.ids[2])];
                let res = {
                    let mut c = st.cfg.lock().unwrap();
                    if let Some(v) = picks[0].clone() {
                        c.model = v;
                    }
                    if let Some(v) = picks[1].clone() {
                        c.planner_model = v;
                    }
                    if let Some(v) = picks[2].clone() {
                        c.decision_model = v;
                    }
                    c.save()
                };
                if let Err(e) = res {
                    let msg = format!("Could not save settings: {e}");
                    set_text(st.status, &msg);
                    return Err(msg);
                }
                Ok(())
            });
            if res.is_ok() {
                // SAFETY: closes our own window; WM_DESTROY clears STATE.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                crate::tray::toast("Settings saved. Changes apply to the next conversation.");
            }
        }
        ID_CANCEL => {
            // SAFETY: closes our own window; WM_DESTROY clears STATE.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
        ID_REFRESH => STATE.with(|s| {
            if let Ok(mut b) = s.try_borrow_mut()
                && let Some(st) = b.as_mut()
            {
                start_fetch(st);
            }
        }),
        _ => {}
    }
}

extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let wp = w.0 as u32;
            let id = (wp & 0xFFFF) as usize;
            let code = wp >> 16;
            if code == BN_CLICKED {
                click(hwnd, id);
            }
            LRESULT(0)
        }
        WM_CTLCOLORSTATIC => {
            let hdc = HDC(w.0 as *mut std::ffi::c_void);
            let ctrl = HWND(l.0 as *mut std::ffi::c_void);
            let mut color = DARK;
            STATE.with(|s| {
                if let Ok(b) = s.try_borrow()
                    && let Some(st) = b.as_ref()
                {
                    if ctrl == st.subtitle || ctrl == st.status {
                        color = MUTED;
                    } else if ctrl != st.hwnd {
                        color = ACCENT;
                    }
                }
            });
            // SAFETY: colors a static control in our own window.
            unsafe {
                SetBkMode(hdc, TRANSPARENT);
                SetTextColor(hdc, color);
            }
            LRESULT(bg_brush().0 as isize)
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
                    for f in st.fonts {
                        // SAFETY: frees fonts created in `build`.
                        unsafe {
                            let _ = DeleteObject(f.into());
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
        assert!(cat.planner.iter().any(|m| m.id == d.planner_model));
        assert!(cat.decision.iter().any(|m| m.id == d.decision_model));
        assert!(cat.len() > 20);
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
        assert_eq!(c.planner.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["gemini-3.8-flash"]);
        assert_eq!(c.decision.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["gemini-decision-2"]);
        assert!(parse_catalog(&json!({ "models": [] })).is_empty());
        assert!(parse_catalog(&json!({})).is_empty());
    }
}
