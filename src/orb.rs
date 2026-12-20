//! The floating orb: a small always-on-top bubble at the top of the screen that shows what Ottoman is doing.
//! Drag it anywhere; click it to start or stop talking; double-click it (or click the pill/panel, or press
//! Ctrl+Shift+T) to type instead of talk; right-click it to stop everything.
//!
//! Under it, a pill says what Ottoman is doing (Listening, Thinking, Working, Waiting, Verifying,
//! Paused by you, Needs your OK, Error) with a one-line caption, and while a task runs a small panel lists
//! the steps done so far, the current step, and the speed preset (click it to cycle). States come from real
//! session/tool state, never decoration; progress shows real steps, never a fake percentage.
//!
//! It is a layered window drawn in software (per-pixel alpha; text is drawn by GDI into a mask), never takes focus,
//! and is excluded from screen captures so the model's screenshots never show it. Transparent pixels let clicks
//! through. Ripples follow the live mic and speaker loudness.

use std::{
    cell::RefCell,
    f32::consts::{PI, TAU},
    sync::mpsc,
    time::Instant,
};

use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::Gdi::{
            AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
            DT_CALCRECT, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, FW_NORMAL, FW_SEMIBOLD, GetDC,
            HBITMAP, HDC, HFONT, MONITOR_DEFAULTTONULL, MonitorFromPoint, ReleaseDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetThreadDpiAwarenessContext},
            Input::KeyboardAndMouse::{ReleaseCapture, SetCapture},
            WindowsAndMessaging::{
                CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, GetCursorPos, GetSystemMetrics, GetWindowRect, HTCLIENT, IDC_HAND,
                LoadCursorW, MA_NOACTIVATE, RegisterClassW, SM_CXSCREEN, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetCursor, SetTimer,
                SetWindowDisplayAffinity, SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
                WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
                WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
    core::w,
};

use crate::{audio::Audio, motion::Speed};

/// What the user did with the orb.
#[derive(Debug, PartialEq)]
pub enum OrbEvent {
    /// Click the orb: start or stop talking.
    Click,
    /// Right-click: stop everything.
    Stop,
    /// Dropped after a drag, at this top-left corner (screen pixels).
    Moved(i32, i32),
    /// Double-click, or click the pill/panel: open the text input.
    TextInput,
    /// Click the speed row on the panel: cycle Deliberate -> Balanced -> Fast.
    CycleSpeed,
}

/// What Ottoman is actually doing, for the pill's word, colour and motion. Driven by session/tool state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OrbState {
    #[default]
    Idle,
    Listening,
    Thinking,
    Working,
    /// Waiting on a page or app (load, settle, wait_for).
    Waiting,
    Verifying,
    /// The user grabbed mouse/keyboard; Ottoman is hands-off until they let go.
    PausedByYou,
    NeedsOk,
    Error,
    Speaking,
}

impl OrbState {
    pub fn label(self) -> Option<&'static str> {
        Some(match self {
            OrbState::Idle => return None,
            OrbState::Listening => "Listening",
            OrbState::Thinking => "Thinking",
            OrbState::Working => "Working",
            OrbState::Waiting => "Waiting",
            OrbState::Verifying => "Verifying",
            OrbState::PausedByYou => "Paused by you",
            OrbState::NeedsOk => "Needs your OK",
            OrbState::Error => "Something went wrong",
            OrbState::Speaking => "Speaking",
        })
    }

    fn color(self) -> u32 {
        match self {
            OrbState::NeedsOk => crate::theme::AMBER,
            OrbState::Error => crate::theme::RED,
            OrbState::PausedByYou => 0x94A3B8,
            OrbState::Thinking => 0x38BDF8,
            OrbState::Waiting => 0x818CF8,
            OrbState::Verifying => 0x2DD4BF,
            OrbState::Idle => crate::theme::TEAL_DARK,
            _ => crate::theme::TEAL,
        }
    }

    /// The state a running tool puts the orb in.
    pub fn for_tool(name: &str) -> OrbState {
        match name {
            "wait_for" | "navigate" | "open_app" | "new_tab" => OrbState::Waiting,
            "verify_action" => OrbState::Verifying,
            "confirm_action" => OrbState::NeedsOk,
            _ => OrbState::Working,
        }
    }

    pub fn busy(self) -> bool {
        matches!(self, OrbState::Thinking | OrbState::Working | OrbState::Waiting | OrbState::Verifying | OrbState::PausedByYou | OrbState::NeedsOk)
    }

    /// Priority: an approval or error always wins; paused-by-you beats the work it interrupted; speaking
    /// beats listening but not real work.
    pub fn derive(approval: bool, error: bool, paused: bool, activity: OrbState, speaking: bool, mic: bool) -> OrbState {
        if approval {
            OrbState::NeedsOk
        } else if error {
            OrbState::Error
        } else if paused && activity.busy() {
            OrbState::PausedByYou
        } else if activity.busy() || activity == OrbState::Thinking {
            activity
        } else if speaking {
            OrbState::Speaking
        } else if mic {
            OrbState::Listening
        } else {
            OrbState::Idle
        }
    }
}

/// Friendly current-step words for the panel, from the tool that just started.
pub fn step_label(tool: &str) -> &'static str {
    match tool {
        "observe_workspace" => "Looking at the screen",
        "click_element" | "app_click" | "click_at" => "Clicking",
        "type_text" | "app_type" => "Typing",
        "navigate" | "new_tab" | "go_back" => "Opening the page",
        "open_app" => "Opening the app",
        "verify_action" => "Checking it worked",
        "wait_for" => "Waiting for the page",
        "confirm_action" => "Waiting for your OK",
        "annotate" => "Showing you",
        "scroll" => "Scrolling",
        "press_key" | "app_press" => "Pressing keys",
        "read_page" | "inspect_element" | "search_workspace" => "Reading",
        "remember" => "Remembering that",
        "calculate" => "Working it out",
        _ => "Working",
    }
}

/// What the orb shows, besides the live loudness.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Look {
    pub mic: bool,
    pub working: bool,
    pub approval: bool,
    /// Session/tool activity (Thinking/Working/Waiting/Verifying/…), from UiEvent::State.
    pub activity: OrbState,
    /// The user is holding mouse/keyboard right now (takeover), polled by the UI thread.
    pub paused: bool,
    /// An error happened recently; the pill says so briefly, then falls back.
    pub error_until: Option<Instant>,
    /// Panel progress: recent finished steps and the current one.
    pub done: Vec<String>,
    pub current: Option<String>,
    pub speed: Speed,
    /// Latest caption (spoken words, last step, approval summary) and when it changed.
    pub caption: String,
    pub caption_at: Option<Instant>,
}

impl Look {
    pub fn caption(&mut self, text: &str) {
        let t: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if t != self.caption {
            self.caption = t;
            self.caption_at = Some(Instant::now());
        }
    }

    pub fn state(&self, speaking: bool) -> OrbState {
        let error = self.error_until.is_some_and(|t| Instant::now() < t);
        let activity = if self.working && !self.activity.busy() { OrbState::Working } else { self.activity };
        OrbState::derive(self.approval, error, self.paused, activity, speaking, self.mic)
    }

    /// The pill's state word, or None when Ottoman is idle (no pill).
    fn label(&self, speaking: bool) -> Option<&'static str> {
        self.state(speaking).label()
    }

    /// Panel lines: finished steps, the current step, and the speed row (selected in brackets).
    fn panel_lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self.done.iter().map(|d| format!("\u{2713} {d}")).collect();
        if let Some(c) = &self.current {
            lines.push(format!("\u{25b8} {c}"));
        }
        // The speed row is drawn as a segmented control; the chosen segment is filled, so no brackets.
        lines.push(Speed::ALL.iter().map(|s| s.label()).collect::<Vec<_>>().join("      "));
        lines
    }

    fn panel_visible(&self, speaking: bool) -> bool {
        self.state(speaking).busy() || self.current.is_some() || !self.done.is_empty()
    }
}

/// Orb box at 96 DPI (the orb and its ripples); scaled for the monitor the orb is on.
const BASE: f32 = 104.0;
/// The whole window at 96 DPI: wide enough for the caption pill under the orb.
const WIDTH: f32 = 380.0;
const PILL_H: f32 = 30.0;
const PANEL_TOP: f32 = BASE + PILL_H + 10.0;
const PANEL_LINE: f32 = 21.0;
const PANEL_MAX_LINES: usize = 5;
/// Tall enough for orb + pill + panel; transparent pixels let clicks through, so the extra height is free.
const HEIGHT: f32 = PANEL_TOP + PANEL_LINE * PANEL_MAX_LINES as f32 + 22.0;
/// A caption fades out after this long without news, unless Ottoman is busy.
const CAPTION_SECS: f32 = 8.0;
const TICK_MS: u32 = 16;
/// Pixels the pointer must move before a press becomes a drag instead of a click.
const DRAG_SLOP: i32 = 4;

struct State {
    hwnd: HWND,
    audio: Audio,
    look: Look,
    events: mpsc::Sender<OrbEvent>,
    start: Instant,
    last: Instant,
    /// Smoothed loudness, so the orb swells instead of flickering.
    level: f32,
    /// Ages (0..1) of the expanding rings.
    ripples: Vec<f32>,
    since_ripple: f32,
    press: Option<Press>,
    canvas: Option<Canvas>,
    text: Option<TextMask>,
    panel: Option<TextMask>,
    /// Pill opacity 0..1, eased in and out.
    pill: f32,
    /// Panel opacity 0..1, eased in and out (with a small slide) instead of popping.
    panel_alpha: f32,
    /// Last shown pill text, kept while it fades out.
    shown: (String, String),
}

/// Pill text drawn by GDI as a coverage mask (one byte per pixel), redrawn only when the text changes.
struct TextMask {
    key: (String, String, i32),
    w: usize,
    h: usize,
    /// Pixel width of the label part (drawn in the accent colour).
    label_w: usize,
    mask: Vec<u8>,
}

struct Press {
    cursor: POINT,
    window: POINT,
    dragging: bool,
    /// Press height within the window at 96 DPI, to tell orb / pill / panel / speed-row clicks apart.
    rel_y: f32,
}

/// A 32-bit top-down DIB selected into its own memory DC.
struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
    bits: *mut u8,
    w: i32,
    h: i32,
}

impl Canvas {
    /// SAFETY: GDI calls; the caller owns the returned DC and bitmap (freed by `free`).
    unsafe fn new(w: i32, h: i32) -> Option<Self> {
        unsafe {
            let screen = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen));
            ReleaseDC(None, screen);
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down rows
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(dc);
                return None;
            };
            SelectObject(dc, bitmap.into());
            Some(Self { dc, bitmap, bits: bits as *mut u8, w, h })
        }
    }

    fn pixels(&mut self) -> &mut [u8] {
        // SAFETY: the DIB holds w*h 32-bit pixels and lives as long as self.
        unsafe { std::slice::from_raw_parts_mut(self.bits, (self.w * self.h * 4) as usize) }
    }

    fn free(self) {
        // SAFETY: releases what `new` created.
        unsafe {
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Draws `label` (bold) then `detail` in white on black with grayscale antialiasing, and keeps the coverage.
fn text_mask(label: &str, detail: &str, scale: f32, max_w: i32) -> Option<TextMask> {
    let h = (PILL_H * scale).round() as i32;
    let mut c = unsafe { Canvas::new(max_w, h)? };
    let px = (13.0 * scale).round() as i32;
    // SAFETY: GDI text drawing into our own memory DC; fonts are deleted before returning.
    let (label_w, used) = unsafe {
        let font = |weight: i32| crate::fonts::ui(px, weight, ANTIALIASED_QUALITY);
        let (bold, regular) = (font(FW_SEMIBOLD.0 as i32), font(FW_NORMAL.0 as i32));
        SetBkMode(c.dc, TRANSPARENT);
        SetTextColor(c.dc, COLORREF(0x00FF_FFFF));
        // Draws `text` at `x` within `room` pixels; returns the width it took.
        let put = |f: HFONT, text: &str, x: i32, room: i32| {
            SelectObject(c.dc, f.into());
            let mut wide: Vec<u16> = text.encode_utf16().collect();
            let mut r = RECT { left: x, top: 0, right: x + room.max(0), bottom: h };
            DrawTextW(c.dc, &mut wide, &mut r, DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS | DT_LEFT);
            let mut calc = RECT { left: 0, top: 0, right: room.max(0), bottom: h };
            DrawTextW(c.dc, &mut wide, &mut calc, DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS | DT_CALCRECT);
            calc.right.min(room.max(0))
        };
        let label_w = put(bold, label, 0, max_w);
        let mut x = label_w;
        if !detail.is_empty() {
            x += put(regular, &format!("  {detail}"), x, max_w - x);
        }
        let _ = DeleteObject(bold.into());
        let _ = DeleteObject(regular.into());
        (label_w as usize, x.clamp(1, max_w) as usize)
    };
    let (w, hh) = (c.w as usize, h as usize);
    let pixels = c.pixels();
    let mut mask = vec![0u8; used * hh];
    for y in 0..hh {
        for x in 0..used {
            mask[y * used + x] = pixels[(y * w + x) * 4 + 1];
        }
    }
    c.free();
    Some(TextMask { key: Default::default(), w: used, h: hh, label_w, mask })
}

/// Multi-line coverage mask for the panel (one line per row, ellipsised to `max_w`).
fn lines_mask(lines: &[String], scale: f32, max_w: i32) -> Option<TextMask> {
    let line_h = (PANEL_LINE * scale).round() as i32;
    let h = line_h * lines.len().max(1) as i32;
    let mut c = unsafe { Canvas::new(max_w, h)? };
    let px = (12.5 * scale).round() as i32;
    // SAFETY: GDI text drawing into our own memory DC; the font is deleted before returning.
    unsafe {
        let font = crate::fonts::ui(px, FW_NORMAL.0 as i32, ANTIALIASED_QUALITY);
        SelectObject(c.dc, font.into());
        SetBkMode(c.dc, TRANSPARENT);
        SetTextColor(c.dc, COLORREF(0x00FF_FFFF));
        for (i, line) in lines.iter().enumerate() {
            let mut wide: Vec<u16> = line.encode_utf16().collect();
            let mut r = RECT { left: 0, top: i as i32 * line_h, right: max_w, bottom: (i as i32 + 1) * line_h };
            DrawTextW(c.dc, &mut wide, &mut r, DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS | DT_LEFT);
        }
        let _ = DeleteObject(font.into());
    }
    let (w, hh) = (c.w as usize, h as usize);
    let pixels = c.pixels();
    let mut mask = vec![0u8; w * hh];
    for y in 0..hh {
        for x in 0..w {
            mask[y * w + x] = pixels[(y * w + x) * 4 + 1];
        }
    }
    c.free();
    Some(TextMask { key: Default::default(), w, h: hh, label_w: 0, mask })
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Creates and shows the orb on the calling (UI) thread, which must run a message loop. `at` is the saved
/// top-left corner; when missing or off every screen the orb starts at the top centre.
pub fn show(audio: Audio, at: Option<(i32, i32)>, events: mpsc::Sender<OrbEvent>) -> Result<(), String> {
    // SAFETY: Win32 window creation on this thread; every handle is checked and the window lives for the process.
    unsafe {
        // Per-monitor DPI for this window only, so the orb is crisp without changing how the rest of Ottoman
        // measures the screen.
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            lpszClassName: w!("OttomanOrb"),
            ..Default::default()
        };
        RegisterClassW(&class);
        // No title: it stays out of the window list the model sees.
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("OttomanOrb"),
            w!(""),
            WS_POPUP,
            0,
            0,
            WIDTH as i32,
            HEIGHT as i32,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("Could not create the orb: {e}"))?;
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
        let (w, h) = ((WIDTH * scale).round() as i32, (HEIGHT * scale).round() as i32);
        let orb = (BASE * scale) as i32;
        let (x, y) = match at {
            Some((x, y)) if !MonitorFromPoint(POINT { x: x + w / 2, y: y + orb / 2 }, MONITOR_DEFAULTTONULL).is_invalid() => (x, y),
            _ => ((GetSystemMetrics(SM_CXSCREEN) - w) / 2, 0),
        };
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        let now = Instant::now();
        STATE.with(|s| {
            *s.borrow_mut() = Some(State {
                hwnd,
                audio,
                look: Look::default(),
                events,
                start: now,
                last: now,
                level: 0.0,
                ripples: vec![],
                since_ripple: 0.0,
                press: None,
                canvas: None,
                text: None,
                panel: None,
                pill: 0.0,
                panel_alpha: 0.0,
                shown: Default::default(),
            })
        });
        render();
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(Some(hwnd), 1, TICK_MS, None);
    }
    Ok(())
}

/// Updates what the orb shows (call on the UI thread).
pub fn set(f: impl FnOnce(&mut Look)) {
    STATE.with(|s| {
        if let Ok(mut s) = s.try_borrow_mut()
            && let Some(s) = s.as_mut()
        {
            f(&mut s.look);
        }
    });
}

extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => {
            render();
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR if (l.0 & 0xFFFF) as u32 == HTCLIENT => {
            // SAFETY: loads a shared system cursor.
            unsafe {
                if let Ok(c) = LoadCursorW(None, IDC_HAND) {
                    SetCursor(Some(c));
                }
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            let mut cursor = POINT::default();
            let mut r = RECT::default();
            // SAFETY: plain queries and mouse capture on our own window.
            unsafe {
                let _ = GetCursorPos(&mut cursor);
                let _ = GetWindowRect(hwnd, &mut r);
                SetCapture(hwnd);
            }
            let scale = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32 / 96.0;
            let rel_y = (cursor.y - r.top) as f32 / scale;
            with(|s| s.press = Some(Press { cursor, window: POINT { x: r.left, y: r.top }, dragging: false, rel_y }));
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            with(|s| {
                let Some(p) = s.press.as_mut() else { return };
                let mut c = POINT::default();
                // SAFETY: plain query.
                unsafe {
                    let _ = GetCursorPos(&mut c);
                }
                let (dx, dy) = (c.x - p.cursor.x, c.y - p.cursor.y);
                if !p.dragging && dx.abs().max(dy.abs()) > DRAG_SLOP {
                    p.dragging = true;
                }
                if p.dragging {
                    // SAFETY: moves our own window.
                    unsafe {
                        let _ = SetWindowPos(s.hwnd, None, p.window.x + dx, p.window.y + dy, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                    }
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            // SAFETY: ends our own mouse capture.
            unsafe {
                let _ = ReleaseCapture();
            }
            with(|s| {
                let Some(p) = s.press.take() else { return };
                let event = if !p.dragging
                    && p.rel_y >= PANEL_TOP + PANEL_LINE * (s.look.panel_lines().len().saturating_sub(1)) as f32
                    && s.look.panel_visible(false)
                {
                    OrbEvent::CycleSpeed
                } else if !p.dragging && p.rel_y >= BASE {
                    OrbEvent::TextInput
                } else if p.dragging {
                    let mut r = RECT::default();
                    // SAFETY: plain query.
                    unsafe {
                        let _ = GetWindowRect(s.hwnd, &mut r);
                    }
                    OrbEvent::Moved(r.left, r.top)
                } else {
                    OrbEvent::Click
                };
                let _ = s.events.send(event);
            });
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            with(|s| drop(s.events.send(OrbEvent::TextInput)));
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            with(|s| drop(s.events.send(OrbEvent::Stop)));
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

fn with(f: impl FnOnce(&mut State)) {
    STATE.with(|s| {
        if let Ok(mut s) = s.try_borrow_mut()
            && let Some(s) = s.as_mut()
        {
            f(s);
        }
    });
}

/// Advances the animation and pushes a new frame to the window.
fn render() {
    with(|s| {
        let now = Instant::now();
        let dt = now.duration_since(s.last).as_secs_f32().min(0.1);
        s.last = now;
        let (mic, speaker) = s.audio.levels();
        let speaking = speaker > 0.01;
        let target = if s.look.mic || speaking { mic.max(speaker) } else { 0.0 };
        // Fast attack, slow release.
        let k = if target > s.level { 1.0 - (-dt * 30.0).exp() } else { 1.0 - (-dt * 6.0).exp() };
        s.level += (target - s.level) * k;
        s.since_ripple += dt;
        // Louder voice, more rings; a quiet breath of rings while just listening.
        let every = if s.level > 0.08 {
            0.42 - 0.25 * s.level
        } else if s.look.mic {
            1.6
        } else {
            f32::INFINITY
        };
        if s.since_ripple >= every {
            s.ripples.push(0.0);
            s.since_ripple = 0.0;
        }
        let speed = 1.0 / (1.5 - 0.5 * s.level);
        s.ripples.iter_mut().for_each(|a| *a += dt * speed);
        s.ripples.retain(|a| *a < 1.0);

        // The pill: state word plus a caption that goes stale unless Ottoman is busy.
        let fresh = s.look.caption_at.is_some_and(|t| now.duration_since(t).as_secs_f32() < CAPTION_SECS);
        let caption = if fresh || s.look.working || s.look.approval { s.look.caption.clone() } else { String::new() };
        let label = s.look.label(speaking).map(str::to_string).or_else(|| (!caption.is_empty()).then(|| "Ottoman".into()));
        if let Some(l) = label {
            s.shown = (l, caption);
        }
        let want = if label_visible(&s.look, speaking, fresh) { 1.0 } else { 0.0 };
        s.pill += (want - s.pill) * (1.0 - (-dt * 10.0).exp());
        let want_panel = if s.look.panel_visible(speaking) { 1.0 } else { 0.0 };
        s.panel_alpha += (want_panel - s.panel_alpha) * (1.0 - (-dt * 9.0).exp());
        if (want_panel - s.panel_alpha).abs() < 0.01 {
            s.panel_alpha = want_panel;
        }

        // SAFETY: GetDpiForWindow on our own window.
        let scale = unsafe { GetDpiForWindow(s.hwnd) }.max(96) as f32 / 96.0;
        let (w, h) = ((WIDTH * scale).round() as i32, (HEIGHT * scale).round() as i32);
        if s.canvas.as_ref().is_none_or(|c| c.w != w || c.h != h) {
            if let Some(c) = s.canvas.take() {
                c.free();
            }
            // SAFETY: creates our DIB; freed when replaced.
            s.canvas = unsafe { Canvas::new(w, h) };
        }
        let max_text = w - (28.0 * scale) as i32;
        let key = (s.shown.0.clone(), s.shown.1.clone(), w);
        if s.pill > 0.01 && s.text.as_ref().is_none_or(|t| t.key != key) {
            s.text = text_mask(&s.shown.0, &s.shown.1, scale, max_text).map(|t| TextMask { key, ..t });
        }
        let panel_lines = if s.look.panel_visible(speaking) { s.look.panel_lines() } else { Vec::new() };
        let panel_key = (panel_lines.join("\n"), String::new(), w);
        if !panel_lines.is_empty() && s.panel.as_ref().is_none_or(|t| t.key != panel_key) {
            s.panel = lines_mask(&panel_lines, scale, max_text).map(|t| TextMask { key: panel_key, ..t });
        }
        let Some(c) = s.canvas.as_mut() else { return };
        let frame = Frame {
            w: w as usize,
            h: h as usize,
            scale,
            t: now.duration_since(s.start).as_secs_f32(),
            level: s.level,
            look: &s.look,
            ripples: &s.ripples,
            pill: s.pill,
            text: if s.pill > 0.01 { s.text.as_ref() } else { None },
            panel: if s.panel_alpha > 0.01 { s.panel.as_ref() } else { None },
            panel_alpha: crate::theme::ease(s.panel_alpha),
        };
        frame.draw(c.pixels());
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8, ..Default::default() };
        // SAFETY: pushes our DIB to our own layered window.
        unsafe {
            let _ = UpdateLayeredWindow(
                s.hwnd,
                None,
                None,
                Some(&SIZE { cx: w, cy: h }),
                Some(c.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    });
}

/// The pill shows while Ottoman is doing anything, and briefly after a caption.
fn label_visible(look: &Look, speaking: bool, fresh_caption: bool) -> bool {
    look.label(speaking).is_some() || fresh_caption
}

/// One frame of the orb, drawn into premultiplied BGRA pixels.
struct Frame<'a> {
    w: usize,
    h: usize,
    scale: f32,
    t: f32,
    level: f32,
    look: &'a Look,
    ripples: &'a [f32],
    pill: f32,
    text: Option<&'a TextMask>,
    panel: Option<&'a TextMask>,
    panel_alpha: f32,
}

type Rgb = [f32; 3];

fn hex(c: u32) -> Rgb {
    [((c >> 16) & 255) as f32 / 255.0, ((c >> 8) & 255) as f32 / 255.0, (c & 255) as f32 / 255.0]
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
}

/// Coverage of a pixel by a shape from its signed distance (negative inside), antialiased over one pixel.
fn cover(sd: f32) -> f32 {
    (0.5 - sd).clamp(0.0, 1.0)
}

/// Paints `color` at `alpha` over a premultiplied pixel.
fn over(px: &mut [f32; 4], color: Rgb, alpha: f32) {
    if alpha <= 0.0 {
        return;
    }
    let keep = 1.0 - alpha;
    for i in 0..3 {
        px[i] = color[i] * alpha + px[i] * keep;
    }
    px[3] = alpha + px[3] * keep;
}

/// Signed distance to a capsule (rounded segment) from `a` to `b` with radius `r`.
fn capsule(p: (f32, f32), a: (f32, f32), b: (f32, f32), r: f32) -> f32 {
    let (pa, ba) = ((p.0 - a.0, p.1 - a.1), (b.0 - a.0, b.1 - a.1));
    let h = ((pa.0 * ba.0 + pa.1 * ba.1) / (ba.0 * ba.0 + ba.1 * ba.1)).clamp(0.0, 1.0);
    ((pa.0 - ba.0 * h).powi(2) + (pa.1 - ba.1 * h).powi(2)).sqrt() - r
}

/// Signed distance to a rounded rectangle (left, top, width, height) with corner radius `r`.
fn rounded_rect(p: (f32, f32), rect: (f32, f32, f32, f32), r: f32) -> f32 {
    let c = (rect.0 + rect.2 / 2.0, rect.1 + rect.3 / 2.0);
    let q = ((p.0 - c.0).abs() - (rect.2 / 2.0 - r), (p.1 - c.1).abs() - (rect.3 / 2.0 - r));
    q.0.max(0.0).hypot(q.1.max(0.0)) + q.0.max(q.1).min(0.0) - r
}

/// One glass surface pixel: soft shadow, vertical gradient, hairline border and a top highlight.
/// `alpha` is the surface opacity (fade), `accent` tints the border.
fn glass(p: &mut [f32; 4], at: (f32, f32), rect: (f32, f32, f32, f32), rad: f32, alpha: f32, accent: Rgb) {
    let sd = rounded_rect(at, rect, rad);
    // Shadow: the same shape dropped a few pixels, blurred by distance.
    let sh = rounded_rect((at.0, at.1 - 3.0), rect, rad);
    over(p, [0.0; 3], (1.0 - (sh / 9.0).clamp(0.0, 1.0)) * 0.32 * alpha);
    let a = cover(sd) * alpha;
    if a <= 0.0 {
        return;
    }
    let v = ((at.1 - rect.1) / rect.3.max(1.0)).clamp(0.0, 1.0);
    let bg = mix(hex(crate::theme::CARD), hex(crate::theme::BG), v);
    over(p, bg, 0.88 * a);
    // Hairline border, accent-tinted, plus a brighter top edge (glass catching light).
    over(p, mix(hex(crate::theme::LINE), accent, 0.35), cover(sd.abs() - 0.6) * 0.9 * alpha);
    if at.1 < rect.1 + 2.0 {
        over(p, [1.0; 3], cover(sd) * 0.10 * alpha);
    }
}

impl Frame<'_> {
    fn base(&self) -> Rgb {
        let state = self.look.state(self.level > 0.02);
        if state == OrbState::Idle && self.level > 0.02 { hex(crate::theme::TEAL) } else { hex(state.color()) }
    }

    fn draw(&self, out: &mut [u8]) {
        out.fill(0);
        let s = self.scale;
        let box_ = BASE * s;
        let (cx, cy) = (self.w as f32 / 2.0, box_ / 2.0);
        let state = self.look.state(false);
        let breath_period = match state {
            OrbState::NeedsOk | OrbState::Error => 1.2,
            OrbState::Waiting | OrbState::Thinking => 2.4,
            OrbState::PausedByYou => 6.0,
            _ => 4.0,
        };
        let breath = 0.5 + 0.5 * (self.t * TAU / breath_period).sin();
        let r = 21.0 * s * (1.0 + 0.16 * self.level + 0.025 * breath);
        let max_r = box_ / 2.0 - 2.0 * s;
        let base = self.base();
        let light = mix(base, [1.0; 3], 0.55);
        let dark = mix(base, [0.0; 3], 0.35);
        let spin = self.t * TAU / if matches!(self.look.state(false), OrbState::Thinking | OrbState::Waiting) { 2.2 } else { 1.1 };
        let mic_on = self.look.mic;
        // Only the orb's square needs the orb pass.
        let (x0, x1) = ((cx - box_ / 2.0).max(0.0) as usize, ((cx + box_ / 2.0) as usize).min(self.w));
        for y in 0..(box_ as usize).min(self.h) {
            for x in x0..x1 {
                let (px, py) = (x as f32 + 0.5 - cx, y as f32 + 0.5 - cy);
                let d = (px * px + py * py).sqrt();
                let mut p = [0.0f32; 4];
                // Soft shadow under the orb.
                let sh = ((px * px + (py - 2.5 * s).powi(2)).sqrt() - r) / (6.0 * s);
                if sh > -1.0 {
                    over(&mut p, [0.0; 3], 0.28 * (1.0 - sh.clamp(0.0, 1.0)));
                }
                // Expanding rings.
                for &age in self.ripples {
                    let rr = r + (max_r - r) * (1.0 - (1.0 - age).powi(2));
                    let width = (2.6 - 1.4 * age) * s;
                    let a = cover((d - rr).abs() - width / 2.0) * (1.0 - age).powf(1.4) * (0.35 + 0.45 * self.level);
                    over(&mut p, light, a);
                }
                // Glow that swells with the voice.
                if d > r - 1.0 {
                    let glow = ((d - r) / (10.0 * s)).clamp(0.0, 1.0);
                    over(&mut p, base, (1.0 - glow) * (0.18 + 0.35 * self.level));
                }
                // Busy: a bright arc chasing around the orb (slower while thinking/waiting, still when paused).
                if state.busy() && state != OrbState::NeedsOk && state != OrbState::PausedByYou {
                    let ring = cover((d - (r + 5.5 * s)).abs() - 1.6 * s);
                    if ring > 0.0 {
                        let ang = (py.atan2(px) - spin).rem_euclid(TAU);
                        let tail = (1.0 - ang / (PI * 0.9)).clamp(0.0, 1.0);
                        over(&mut p, light, ring * tail.powf(1.5) * 0.95);
                    }
                }
                // Glass rim: a hairline ring just outside the body, brighter at the top.
                let rim = cover((d - (r + 1.2 * s)).abs() - 0.7 * s);
                if rim > 0.0 {
                    let top_light = (0.5 - py / (2.0 * r)).clamp(0.0, 1.0);
                    over(&mut p, mix(base, [1.0; 3], 0.65), rim * (0.25 + 0.45 * top_light));
                }
                // The orb: lit from the top left.
                let body = cover(d - r);
                if body > 0.0 {
                    let lit = (((-px - py) / (r * 2.0)) + 0.5).clamp(0.0, 1.0);
                    let mut col = mix(dark, light, lit * 0.8);
                    let spec = ((px + r * 0.35).powi(2) + (py + r * 0.4).powi(2)).sqrt() / (r * 0.55);
                    col = mix(col, [1.0; 3], (1.0 - spec).clamp(0.0, 1.0) * 0.35);
                    over(&mut p, col, body);
                    // Microphone glyph; a slash through it while the mic is off.
                    let (gx, gy) = (px / s, py / s);
                    let head = capsule((gx, gy), (0.0, -5.0), (0.0, 1.0), 3.6);
                    let cup = if gy > 0.5 { ((gx * gx + (gy - 0.5).powi(2)).sqrt() - 6.6).abs() - 0.9 } else { f32::MAX };
                    let stem = capsule((gx, gy), (0.0, 7.0), (0.0, 9.5), 0.9);
                    let foot = capsule((gx, gy), (-3.5, 9.8), (3.5, 9.8), 0.9);
                    let mut glyph = cover(head.min(cup).min(stem).min(foot) * s);
                    if !mic_on {
                        let slash = capsule((gx, gy), (-7.0, -7.0), (7.0, 8.0), 1.0);
                        glyph = glyph * (1.0 - cover((slash - 1.2) * s)) + cover(slash * s);
                    }
                    over(&mut p, [1.0; 3], glyph.min(1.0) * if mic_on { 0.95 } else { 0.7 } * body);
                }
                put(out, (y * self.w + x) * 4, p);
            }
        }
        self.draw_pill(out);
        self.draw_panel(out);
    }

    /// Dark glass pill under the orb: a status dot, the state word in the accent colour, then the caption.
    fn draw_pill(&self, out: &mut [u8]) {
        let Some(t) = self.text else { return };
        if self.pill <= 0.01 {
            return;
        }
        let s = self.scale;
        let alpha = crate::theme::ease(self.pill);
        let pad = 14.0 * s;
        let dot = 16.0 * s; // room for the status dot left of the text
        let (pw, ph) = (t.w as f32 + 2.0 * pad + dot, t.h as f32);
        let top = BASE * s + 2.0 * s + (1.0 - alpha) * -6.0 * s;
        let left = (self.w as f32 - pw) / 2.0;
        let accent = mix(self.base(), [1.0; 3], 0.35);
        let (y0, y1) = ((top - 8.0 * s).max(0.0) as usize, ((top + ph + 12.0 * s) as usize).min(self.h));
        let (x0, x1) = ((left - 8.0 * s).max(0.0) as usize, ((left + pw + 8.0 * s) as usize).min(self.w));
        for y in y0..y1 {
            for x in x0..x1 {
                let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                let i = (y * self.w + x) * 4;
                let mut p = get(out, i);
                glass(&mut p, (fx, fy), (left, top, pw, ph), ph / 2.0, alpha, accent);
                // Status dot in the state colour, gently pulsing while busy.
                let pulse = if self.look.state(false).busy() { 0.75 + 0.25 * (self.t * TAU / 1.6).sin() } else { 1.0 };
                let d = (fx - (left + pad + 3.0 * s)).hypot(fy - (top + ph / 2.0));
                over(&mut p, accent, cover(d - 3.2 * s) * alpha * pulse);
                let (tx, ty) = (fx - left - pad - dot, fy - top);
                if tx >= 0.0 && ty >= 0.0 && (tx as usize) < t.w && (ty as usize) < t.h {
                    let (mx, my) = (tx as usize, ty as usize);
                    let cov = t.mask[my * t.w + mx] as f32 / 255.0;
                    over(&mut p, if mx < t.label_w { accent } else { hex(crate::theme::INK) }, cov * alpha);
                }
                put(out, i, p);
            }
        }
    }
}

impl Frame<'_> {
    /// Dark glass panel under the pill: steps done, current step, and the speed row on a segmented track.
    fn draw_panel(&self, out: &mut [u8]) {
        let Some(t) = self.panel else { return };
        if self.panel_alpha <= 0.01 {
            return;
        }
        let s = self.scale;
        let alpha = self.panel_alpha;
        let pad = 16.0 * s;
        let (pw, ph) = (t.w as f32 + 2.0 * pad, t.h as f32 + 16.0 * s);
        let top = PANEL_TOP * s + (1.0 - alpha) * -8.0 * s;
        let left = (self.w as f32 - pw) / 2.0;
        let accent = hex(crate::theme::TEAL);
        // The speed row is the last text line; its segmented track sits behind that line.
        let line_h = PANEL_LINE * s;
        let track = (left + 8.0 * s, top + 8.0 * s + t.h as f32 - line_h, pw - 16.0 * s, line_h);
        let seg = track.2 / 3.0;
        let speed_at = Speed::ALL.iter().position(|x| *x == self.look.speed).unwrap_or(1) as f32;
        let (y0, y1) = ((top - 8.0 * s).max(0.0) as usize, ((top + ph + 12.0 * s) as usize).min(self.h));
        let (x0, x1) = ((left - 8.0 * s).max(0.0) as usize, ((left + pw + 8.0 * s) as usize).min(self.w));
        for y in y0..y1 {
            for x in x0..x1 {
                let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                let i = (y * self.w + x) * 4;
                let mut p = get(out, i);
                glass(&mut p, (fx, fy), (left, top, pw, ph), 16.0 * s, alpha, accent);
                // Segmented speed track: three segments, the chosen one filled teal.
                let tsd = rounded_rect((fx, fy), track, track.3 / 2.0);
                over(&mut p, hex(crate::theme::FIELD), cover(tsd) * 0.9 * alpha);
                let chosen = (track.0 + seg * speed_at + 2.0 * s, track.1 + 2.0 * s, seg - 4.0 * s, track.3 - 4.0 * s);
                over(&mut p, accent, cover(rounded_rect((fx, fy), chosen, chosen.3 / 2.0)) * 0.85 * alpha);
                let (tx, ty) = (fx - left - pad, fy - top - 8.0 * s);
                if tx >= 0.0 && ty >= 0.0 && (tx as usize) < t.w && (ty as usize) < t.h {
                    let cov = t.mask[(ty as usize) * t.w + tx as usize] as f32 / 255.0;
                    over(&mut p, hex(crate::theme::INK), cov * alpha * 0.95);
                }
                put(out, i, p);
            }
        }
    }
}

fn get(out: &[u8], i: usize) -> [f32; 4] {
    [out[i + 2] as f32 / 255.0, out[i + 1] as f32 / 255.0, out[i] as f32 / 255.0, out[i + 3] as f32 / 255.0]
}

fn put(out: &mut [u8], i: usize, p: [f32; 4]) {
    out[i] = (p[2] * 255.0) as u8;
    out[i + 1] = (p[1] * 255.0) as u8;
    out[i + 2] = (p[0] * 255.0) as u8;
    out[i + 3] = (p[3] * 255.0) as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: usize = WIDTH as usize;
    const H: usize = HEIGHT as usize;

    fn frame(look: &Look, level: f32, ripples: &[f32], text: Option<&TextMask>) -> Vec<u8> {
        let mut out = vec![0u8; W * H * 4];
        Frame { w: W, h: H, scale: 1.0, t: 0.3, level, look, ripples, pill: 1.0, text, panel: None, panel_alpha: 1.0 }.draw(&mut out);
        out
    }

    fn alpha(f: &[u8], x: usize, y: usize) -> u8 {
        f[(y * W + x) * 4 + 3]
    }

    #[test]
    fn draws_a_round_opaque_orb_with_clear_corners() {
        let f = frame(&Look::default(), 0.0, &[], None);
        let (cx, cy) = (W / 2, BASE as usize / 2);
        assert_eq!(alpha(&f, cx + 12, cy), 255);
        assert_eq!(alpha(&f, 0, 0), 0);
        assert_eq!(alpha(&f, cx, H - 2), 0, "no pill without text");
        // Premultiplied: no channel above alpha.
        assert!(f.chunks(4).all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]));
    }

    #[test]
    fn ripples_working_arc_and_pill_show() {
        let cy = BASE as usize / 2;
        let row = |f: &[u8]| (0..W).map(|x| alpha(f, x, cy) as u32).sum::<u32>();
        let quiet = frame(&Look::default(), 0.0, &[], None);
        let talking = frame(&Look { mic: true, ..Default::default() }, 0.8, &[0.5], None);
        assert!(row(&talking) > row(&quiet));
        assert!(frame(&Look { working: true, ..Default::default() }, 0.0, &[], None) != quiet);
        let mask = TextMask { key: Default::default(), w: 60, h: PILL_H as usize, label_w: 20, mask: vec![255; 60 * PILL_H as usize] };
        let f = frame(&Look::default(), 0.0, &[], Some(&mask));
        assert!(alpha(&f, W / 2, BASE as usize + 2 + PILL_H as usize / 2) > 200);
    }

    #[test]
    fn pill_states_and_captions() {
        let mut l = Look { mic: true, ..Default::default() };
        assert_eq!(l.label(false), Some("Listening"));
        assert_eq!(l.label(true), Some("Speaking"));
        l.working = true;
        assert_eq!(l.label(false), Some("Working"));
        l.approval = true;
        assert_eq!(l.label(true), Some("Needs your OK"));
        assert_eq!(Look::default().label(false), None);
        l.caption("  Clicked\n \"Send\" ");
        assert_eq!(l.caption, "Clicked \"Send\"");
    }

    #[test]
    fn states_derive_by_priority_and_tools_map() {
        use OrbState::*;
        assert_eq!(OrbState::derive(true, true, true, Working, true, true), NeedsOk);
        assert_eq!(OrbState::derive(false, true, true, Working, false, true), Error);
        assert_eq!(OrbState::derive(false, false, true, Working, false, true), PausedByYou);
        assert_eq!(OrbState::derive(false, false, true, Idle, false, true), Listening);
        assert_eq!(OrbState::derive(false, false, false, Thinking, true, true), Thinking);
        assert_eq!(OrbState::derive(false, false, false, Idle, true, true), Speaking);
        assert_eq!(OrbState::derive(false, false, false, Idle, false, false), Idle);
        assert_eq!(OrbState::for_tool("wait_for"), Waiting);
        assert_eq!(OrbState::for_tool("verify_action"), Verifying);
        assert_eq!(OrbState::for_tool("click_element"), Working);
        let mut l = Look { activity: Waiting, ..Default::default() };
        assert_eq!(l.label(false), Some("Waiting"));
        l.done = vec!["Clicked Save".into()];
        l.current = Some("Checking it worked".into());
        let lines = l.panel_lines();
        assert!(lines[0].contains("Clicked Save") && lines[1].contains("Checking"));
        assert!(lines[2].contains("Deliberate") && lines[2].contains("Balanced") && lines[2].contains("Fast"), "speed row: {}", lines[2]);
        assert!(l.panel_visible(false));
    }

    #[test]
    fn renders_text_with_gdi() {
        let t = text_mask("Working", "Clicked \"Send message\"", 1.0, 300).expect("mask");
        assert!(t.label_w > 10 && t.w > t.label_w && t.w <= 300);
        assert!(t.mask.iter().any(|&c| c > 200), "text pixels drawn");
        let long = text_mask("Working", &"word ".repeat(200), 1.0, 300).unwrap();
        assert!(long.w <= 300, "ellipsis keeps it in the pill");
    }
}
