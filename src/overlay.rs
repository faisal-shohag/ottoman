//! The annotation overlay: Ottoman draws on the user's screen — a circle around a control, an arrow to it, a
//! highlight box, a text bubble — to show or teach instead of clicking ("guide mode"), or to narrate what it is
//! about to do. Skydive-style: neutral white marks with a dark halo, and near-white bubbles of large text that
//! stream in with a dot at the end. One click-through layered window over the primary monitor on its own
//! thread, drawn with Direct2D/DirectWrite (`d2d.rs`), never activated; transparent pixels let clicks through
//! (`WS_EX_TRANSPARENT`, so it can never block the user's input).
//!
//! It is excluded from screen capture (`WDA_EXCLUDEFROMCAPTURE`), so Ottoman never reads its own drawings back
//! in a screenshot or live frame and cannot retrigger itself. Annotations fade in, expire on their own, and
//! clear instantly on Stop (the abort path calls [`clear`]).

use std::{
    sync::{LazyLock, Mutex},
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetSystemMetrics, MSG, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE,
            SW_SHOWNOACTIVATE, SetTimer, SetWindowDisplayAffinity, ShowWindow, TranslateMessage, WDA_EXCLUDEFROMCAPTURE, WNDCLASSW, WS_EX_LAYERED,
            WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
        },
    },
    core::w,
};

use crate::d2d::{self, Canvas, Surface, Text};

/// Annotation colours the model can pick by name.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Color {
    Teal,
    Amber,
    Red,
    Blue,
    Green,
    White,
}

impl Color {
    pub fn parse(name: Option<&str>) -> Color {
        match name.map(|n| n.trim().to_lowercase()).as_deref() {
            Some("amber" | "orange" | "yellow") => Color::Amber,
            Some("red") => Color::Red,
            Some("blue") => Color::Blue,
            Some("green") => Color::Green,
            Some("teal") => Color::Teal,
            _ => Color::White,
        }
    }

    /// The mark colour (rings, arrows, highlights).
    fn hex(self) -> u32 {
        match self {
            Color::Teal => crate::theme::TEAL,
            Color::Amber => 0xF59E0B,
            Color::Red => 0xEF4444,
            Color::Blue => 0x3B82F6,
            Color::Green => 0x34C759,
            Color::White => 0xFFFFFF,
        }
    }

    /// A bubble's paper and ink: near-white with dark text by default, the colour itself when one was asked for,
    /// with whichever ink reads better on it.
    fn bubble(self) -> (u32, u32) {
        let paper = if self == Color::White { crate::theme::PAPER } else { self.hex() };
        let ink = if crate::theme::contrast(paper, crate::theme::DOT) >= crate::theme::contrast(paper, 0xFFFFFF) { crate::theme::DOT } else { 0xFFFFFF };
        (paper, ink)
    }
}

/// One drawing on the overlay, in screen pixels.
#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    /// Ellipse outline around a centre point (radii in pixels), gently pulsing.
    Circle { centre: (f32, f32), radius: (f32, f32) },
    /// Curved-feeling straight arrow from one point to the target point, with a head at the target.
    Arrow { from: (f32, f32), to: (f32, f32) },
    /// Rounded rectangle outline with a soft fill (left, top, width, height).
    Highlight { rect: (f32, f32, f32, f32) },
    /// A bubble of large text near `at`: above it, or below near the top edge. The text streams in.
    Label { at: (f32, f32), text: String },
}

#[derive(Clone, Debug)]
struct Annotation {
    shape: Shape,
    color: Color,
    born: Instant,
    expires: Instant,
    /// Typing restarts from here when a reply grows: (when, units already shown then).
    reveal: (Instant, u32),
    /// Ottoman's live reply, updated in place as its words stream in (see [`say`]).
    reply: bool,
}

impl Annotation {
    fn new(shape: Shape, color: Color, born: Instant, expires: Instant) -> Annotation {
        Annotation { shape, color, born, expires, reveal: (born, 0), reply: false }
    }

    /// Opacity now: quick fade in, fade out over the last half second, 0 once expired.
    fn alpha(&self, now: Instant) -> f32 {
        if now >= self.expires {
            return 0.0;
        }
        let age = now.duration_since(self.born).as_secs_f32();
        let left = self.expires.duration_since(now).as_secs_f32();
        (age / 0.18).min(1.0) * (left / 0.5).min(1.0)
    }

    /// Screen-space bounding box (left, top, right, bottom), padded for stroke, shadow and pulse.
    fn bounds(&self, screen: (f32, f32)) -> (f32, f32, f32, f32) {
        let pad = 26.0 * d2d::scale();
        match &self.shape {
            Shape::Circle { centre, radius } => (centre.0 - radius.0 - pad, centre.1 - radius.1 - pad, centre.0 + radius.0 + pad, centre.1 + radius.1 + pad),
            Shape::Arrow { from, to } => (from.0.min(to.0) - pad, from.1.min(to.1) - pad, from.0.max(to.0) + pad, from.1.max(to.1) + pad),
            Shape::Highlight { rect } => (rect.0 - pad, rect.1 - pad, rect.0 + rect.2 + pad, rect.1 + rect.3 + pad),
            Shape::Label { at, text } => {
                let r = label_rect(*at, label_size(text, self.reply), screen);
                (r.0 - pad, r.1 - pad, r.0 + r.2 + pad, r.1 + r.3 + pad)
            }
        }
    }

    /// Seconds per character: 22 ms, but a label never takes more than 0.9 s; a reply types at the steady
    /// 22 ms as it grows.
    fn per(&self, len: u32) -> f32 {
        if self.reply { 0.022 } else { (0.9 / len.saturating_sub(self.reveal.1).max(1) as f32).min(0.022) }
    }

    /// How many UTF-16 units of a bubble's text are showing.
    fn shown(&self, len: u32, now: Instant) -> u32 {
        let (t0, from) = self.reveal;
        (from + (now.saturating_duration_since(t0).as_secs_f32() / self.per(len)) as u32).min(len)
    }

    /// Whether the typing dot shows: while text is still coming in, and half a second after.
    fn dot(&self, len: u32, now: Instant) -> bool {
        let (t0, from) = self.reveal;
        let done = t0 + Duration::from_secs_f32(len.saturating_sub(from) as f32 * self.per(len));
        now < done + Duration::from_millis(500)
    }
}

/// Bubble text size, padding, corner radius and widest text line, in screen pixels.
fn bubble_metrics() -> (f32, (f32, f32), f32, f32) {
    let k = d2d::scale();
    (14.5 * k, (14.0 * k, 11.0 * k), 14.0 * k, 340.0 * k)
}

/// The small "Ottoman" heading on reply bubbles, and the room it takes above the text.
fn reply_heading() -> Option<(Text, f32)> {
    let t = d2d::text("Ottoman", 11.5 * d2d::scale(), d2d::DWRITE_FONT_WEIGHT_SEMI_BOLD, 200.0 * d2d::scale())?;
    let h = t.h + 4.0 * d2d::scale();
    Some((t, h))
}

fn label_text(text: &str) -> Option<Text> {
    let (px, _, _, max_w) = bubble_metrics();
    d2d::text(text, px, d2d::DWRITE_FONT_WEIGHT_REGULAR, max_w)
}

/// Bubble size for a label: the laid-out text plus padding (and room for the trailing dot); a reply also has its
/// heading.
fn label_size(text: &str, reply: bool) -> (f32, f32) {
    let (px, pad, _, max_w) = bubble_metrics();
    let (mut w, mut h) = label_text(text).map(|t| (t.w, t.h)).unwrap_or(((text.chars().count() as f32 * px * 0.5).min(max_w), px * 1.4));
    if reply && let Some((t, th)) = reply_heading() {
        w = w.max(t.w + 14.0 * d2d::scale());
        h += th;
    }
    (w + 2.0 * pad.0 + px * 0.6, h + 2.0 * pad.1)
}

/// Where a bubble of `size` goes for a target point: centred above it, flipped below (past the pointer's arrow,
/// which hangs below its tip) near the top of the screen, clamped inside the screen. Returns (left, top, width, height).
fn label_rect(at: (f32, f32), size: (f32, f32), screen: (f32, f32)) -> (f32, f32, f32, f32) {
    let (bw, bh) = size;
    let gap = 18.0 * d2d::scale();
    let mut top = at.1 - gap - bh;
    if top < 8.0 {
        top = at.1 + crate::pointer::REACH * d2d::scale();
    }
    let left = (at.0 - bw / 2.0).clamp(8.0, (screen.0 - bw - 8.0).max(8.0));
    let top = top.clamp(8.0, (screen.1 - bh - 8.0).max(8.0));
    (left, top, bw, bh)
}

static ANNOTATIONS: LazyLock<Mutex<Vec<Annotation>>> = LazyLock::new(|| Mutex::new(Vec::new()));
/// Most drawings at once; older ones drop off so the screen never fills with stale marks.
const MAX_ANNOTATIONS: usize = 12;

/// Draws one annotation for `seconds` (clamped 1-30). Replaces nothing; call [`clear`] first for a fresh set.
pub fn annotate(shape: Shape, color: Color, seconds: f32) {
    let now = Instant::now();
    let mut list = ANNOTATIONS.lock().unwrap();
    list.retain(|a| a.expires > now);
    list.push(Annotation::new(shape, color, now, now + Duration::from_secs_f32(seconds.clamp(1.0, 30.0))));
    if list.len() > MAX_ANNOTATIONS {
        let drop = list.len() - MAX_ANNOTATIONS;
        list.drain(..drop);
    }
}

/// How long a reply stays after its last words: long enough to read, then it fades.
fn reply_life(text: &str) -> Duration {
    Duration::from_secs_f32((4.0 + 0.25 * text.split_whitespace().count() as f32).min(30.0))
}

/// The words still showing when the current turn began (carried into its bubble) and the turn's words so far.
static SPOKEN: Mutex<(String, String)> = Mutex::new((String::new(), String::new()));
/// A reply bubble holds at most about this many characters: older sentences scroll off its front.
const PAGE: usize = 240;

/// Strips machine codes from user-visible reply text: ref markers (`[12]`), error codes
/// (`STALE_OBSERVATION`, `ELEMENT_NOT_FOUND`, …), observation ids and raw tool JSON. The model
/// sometimes narrates its tool plumbing in Chrome; the user should only ever hear plain words.
/// Pure and unit-tested.
pub fn clean_reply(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            // [12] ref markers and [ref 12] / [observation_id ...] brackets.
            '[' => {
                let mut closed = false;
                let inner: String = chars
                    .by_ref()
                    .take_while(|&c| {
                        closed = c == ']';
                        !closed
                    })
                    .collect();
                let t = inner.trim().to_lowercase();
                // Still streaming (no `]` yet): hide only what could become a marker, so ordinary words stay visible.
                let partial = !closed && (t.chars().all(|c| c.is_ascii_digit()) || "ref".starts_with(&t) || "observation".starts_with(&t));
                let machine = t.chars().all(|c| c.is_ascii_digit()) || t.starts_with("ref") || t.contains("observation");
                if !(machine || partial) {
                    out.push('[');
                    out.push_str(&inner);
                    if closed {
                        out.push(']');
                    }
                }
            }
            // Raw JSON objects/arrays from tool results.
            '{' => {
                let mut depth = 1;
                for c in chars.by_ref() {
                    match c {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => out.push(c),
        }
    }
    // Error-code words and observation_id assignments, replaced with plain wording.
    let mut words: Vec<String> = Vec::new();
    for w in out.split_whitespace() {
        let bare = w.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
        if bare.starts_with("observation_id") || bare == "observation_id" {
            continue;
        }
        if is_error_code(bare) {
            let tail: String = w.chars().skip_while(|c| c.is_alphanumeric() || *c == '_').collect();
            words.push(format!("that didn't work{tail}"));
        } else {
            words.push(w.to_string());
        }
    }
    let joined = words.join(" ");
    // Tidy punctuation left behind by removals.
    joined.replace(" .", ".").replace(" ,", ",").replace("( )", "").trim().to_string()
}

/// SCREAMING_SNAKE tokens with an underscore are machine error codes, not speech.
fn is_error_code(word: &str) -> bool {
    word.len() >= 5 && word.contains('_') && word.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// Shows Ottoman's words as one live reply bubble, Skydive-style: near where it last acted (the pointer's
/// target), or just under the pill when it has not been acting. Called with all the turn's words so far. The
/// bubble is a rolling caption: the newest words are always in it (only they type on), older sentences scroll off
/// its front once it is full, and a turn that starts while the last reply is still showing continues that bubble
/// instead of replacing it, so no words are cut before they could be read.
pub fn say(spoken: &str) {
    let spoken = clean_reply(spoken);
    let full = {
        let mut st = SPOKEN.lock().unwrap();
        if st.1.is_empty() {
            st.0 = live_reply().unwrap_or_default();
        }
        st.1 = spoken;
        if st.0.is_empty() { st.1.clone() } else { format!("{} {}", st.0, st.1) }
    };
    show_reply(caption(&full));
}

/// The model's turn ended: its next words start a new turn (continuing the bubble if it is still showing).
pub fn turn_over() {
    SPOKEN.lock().unwrap().1.clear();
}

/// The reply bubble's text while it is still showing.
fn live_reply() -> Option<String> {
    let now = Instant::now();
    ANNOTATIONS.lock().unwrap().iter().find(|a| a.reply && a.expires > now).and_then(|a| match &a.shape {
        Shape::Label { text, .. } => Some(text.clone()),
        _ => None,
    })
}

/// The tail of `full` that fits a bubble: everything if it is short, else from the first sentence start (or, in one
/// very long sentence, the first word) after which at most `PAGE` characters remain.
fn caption(full: &str) -> &str {
    let full = full.trim();
    if full.chars().count() <= PAGE {
        return full;
    }
    let fits = |i: usize| full[i..].chars().count() <= PAGE;
    let after = |i: usize, sentence: bool| {
        i > 0 && full[..i].ends_with(char::is_whitespace) && (!sentence || full[..i].trim_end().ends_with(['.', '?', '!', '\u{2026}']))
    };
    let starts = |sentence: bool| full.char_indices().map(|(i, _)| i).filter(move |&i| after(i, sentence));
    starts(true).find(|&i| fits(i)).or_else(|| starts(false).find(|&i| fits(i))).map_or(full, |i| &full[i..])
}

fn show_reply(text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let now = Instant::now();
    let mut list = ANNOTATIONS.lock().unwrap();
    list.retain(|a| a.expires > now);
    // The same reply, grown at its end and maybe scrolled at its front: words already typed stay typed.
    if let Some(a) = list.iter_mut().find(|a| a.reply)
        && let Shape::Label { text: old, .. } = &a.shape
        && let Some(cut) = old.char_indices().map(|(i, _)| i).find(|&i| text.starts_with(&old[i..]) && (i == 0 || !old[i..].trim().is_empty()))
    {
        if text != old.as_str() {
            let typed = a.shown(old.encode_utf16().count() as u32, now);
            a.reveal = (now, typed.saturating_sub(old[..cut].encode_utf16().count() as u32));
            a.shape = Shape::Label { at: label_at(&a.shape), text: text.to_string() };
        }
        a.expires = now + reply_life(text);
        return;
    }
    list.retain(|a| !a.reply);
    // Near the last action; otherwise just under the pill (the bubble flips below a point near the top).
    let at = crate::pointer::recent(Duration::from_secs(2)).or_else(crate::pointer::home).map(|(x, y)| (x as f32, y as f32)).unwrap_or_else(|| {
        // SAFETY: plain metric query.
        let w = unsafe { GetSystemMetrics(SM_CXSCREEN) } as f32;
        (w / 2.0, 0.0)
    });
    let mut a = Annotation::new(Shape::Label { at, text: text.to_string() }, Color::White, now, now + reply_life(text));
    a.reply = true;
    list.push(a);
}

fn label_at(shape: &Shape) -> (f32, f32) {
    match shape {
        Shape::Label { at, .. } => *at,
        _ => (0.0, 0.0),
    }
}

/// Removes every annotation at once (Stop, a new task, or the model asking).
pub fn clear() {
    ANNOTATIONS.lock().unwrap().clear();
}

/// How many annotations are currently live (for tool results and tests).
pub fn live_count() -> usize {
    let now = Instant::now();
    ANNOTATIONS.lock().unwrap().iter().filter(|a| a.expires > now).count()
}

/// Starts the overlay window thread. Call once; annotations drawn before it starts simply appear when it does.
pub fn start() {
    thread::spawn(|| {
        if let Err(e) = run() {
            tracing::warn!("Ottoman's annotation overlay is unavailable: {e}");
        }
    });
}

struct Layer {
    hwnd: HWND,
    surface: Surface,
    shown: bool,
    /// Last frame's drawn region, so it can be erased when annotations move or expire.
    dirty: Option<(i32, i32, i32, i32)>,
    /// Signature of the last presented frame; identical frames are skipped, so a static
    /// annotation costs no 60 fps redraw/present.
    presented: Option<u64>,
}

/// Quantised signature of everything that changes overlay pixels: shapes, colours, fade
/// buckets, typing reveal and the circle pulse phase. Pure, unit-tested via `tick` behaviour.
fn frame_signature(live: &[Annotation], now: Instant) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for a in live {
        format!("{:?}", a.shape).hash(&mut h);
        (a.color as u8).hash(&mut h);
        ((a.alpha(now) * 24.0) as u8).hash(&mut h);
        if let Shape::Label { text, .. } = &a.shape {
            a.shown(text.encode_utf16().count() as u32, now).hash(&mut h);
            a.dot(text.encode_utf16().count() as u32, now).hash(&mut h);
        }
        if matches!(a.shape, Shape::Circle { .. }) {
            ((now.duration_since(a.born).as_secs_f32() * 12.0) as u64).hash(&mut h);
        }
    }
    h.finish()
}

thread_local! {
    static LAYER: std::cell::RefCell<Option<Layer>> = const { std::cell::RefCell::new(None) };
}

fn run() -> Result<(), String> {
    // SAFETY: window and timer creation on this thread, which pumps messages for them until the process ends.
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: instance.into(), lpszClassName: w!("OttomanOverlay"), ..Default::default() };
        RegisterClassW(&class);
        let (w, h) = (GetSystemMetrics(SM_CXSCREEN).max(1), GetSystemMetrics(SM_CYSCREEN).max(1));
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            w!("OttomanOverlay"),
            w!(""),
            WS_POPUP,
            0,
            0,
            w,
            h,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| e.to_string())?;
        // The model must never see its own drawings: excluded from screenshots and live frames alike.
        // OTTOMAN_OVERLAY_VISIBLE=1 (debugging only) lets screenshots see the overlay.
        if std::env::var_os("OTTOMAN_OVERLAY_VISIBLE").is_none() {
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        }
        let surface = Surface::new(w, h)?;
        LAYER.with(|c| *c.borrow_mut() = Some(Layer { hwnd, surface, shown: false, dirty: None, presented: None }));
        SetTimer(Some(hwnd), 1, 16, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == windows::Win32::UI::WindowsAndMessaging::WM_TIMER {
        tick();
        return LRESULT(0);
    }
    // SAFETY: default handling; the window is click-through, so input never reaches it anyway.
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

fn tick() {
    let now = Instant::now();
    let live: Vec<Annotation> = {
        let mut list = ANNOTATIONS.lock().unwrap();
        list.retain(|a| a.expires > now);
        list.clone()
    };
    LAYER.with(|c| {
        let mut slot = c.borrow_mut();
        let Some(layer) = slot.as_mut() else { return };
        if live.is_empty() {
            if layer.shown {
                // SAFETY: our own window.
                let _ = unsafe { ShowWindow(layer.hwnd, SW_HIDE) };
                layer.shown = false;
                layer.dirty = None;
                layer.presented = None;
            }
            return;
        }
        let signature = frame_signature(&live, now);
        if layer.shown && layer.presented == Some(signature) {
            return;
        }
        layer.presented = Some(signature);
        let screen = (layer.surface.w as f32, layer.surface.h as f32);
        // Redraw only the union of the annotations' bounds (plus last frame's, to erase), not the whole screen.
        let mut region: Option<(f32, f32, f32, f32)> = layer.dirty.map(|(l, t, r, b)| (l as f32, t as f32, r as f32, b as f32));
        for a in &live {
            let b = a.bounds(screen);
            region = Some(match region {
                None => b,
                Some(r) => (r.0.min(b.0), r.1.min(b.1), r.2.max(b.2), r.3.max(b.3)),
            });
        }
        let (l, t, r, b) = region.unwrap_or_default();
        let rect = (l.floor() as i32, t.floor() as i32, r.ceil() as i32, b.ceil() as i32);
        layer.surface.draw(rect, |c| render(c, &live, now, screen));
        layer.dirty = Some(rect);
        layer.surface.present(layer.hwnd, (0, 0));
        if !layer.shown {
            // SAFETY: our own window.
            let _ = unsafe { ShowWindow(layer.hwnd, SW_SHOWNOACTIVATE) };
            layer.shown = true;
        }
    });
}

/// A stroke with a soft dark halo under it, so white marks read on white pages and colours on dark ones.
fn halo_line(c: &Canvas, a: (f32, f32), b: (f32, f32), w: f32, hex: u32, alpha: f32) {
    c.line(a, b, w + 3.0, 0x000000, 0.28 * alpha);
    c.line(a, b, w, hex, alpha);
}

/// Paints one annotation.
fn paint(c: &Canvas, a: &Annotation, now: Instant, screen: (f32, f32)) {
    let alpha = a.alpha(now);
    if alpha <= 0.0 {
        return;
    }
    let k = d2d::scale();
    let col = a.color.hex();
    let age = now.duration_since(a.born).as_secs_f32();
    match &a.shape {
        Shape::Circle { centre, radius } => {
            // Gentle pulse so the eye finds it; the ring itself stays on the target.
            let pulse = 1.0 + 0.045 * (age * std::f32::consts::TAU / 1.6).sin();
            let r = (radius.0 * pulse, radius.1 * pulse);
            c.fill_ellipse(*centre, r, col, 0.10 * alpha);
            c.stroke_ellipse(*centre, r, 6.5 * k, 0x000000, 0.28 * alpha);
            c.stroke_ellipse(*centre, r, 3.5 * k, col, alpha);
        }
        Shape::Arrow { from, to } => {
            let dir = (to.0 - from.0, to.1 - from.1);
            let len = dir.0.hypot(dir.1).max(1.0);
            let u = (dir.0 / len, dir.1 / len);
            let tip = (to.0 - u.0 * 6.0 * k, to.1 - u.1 * 6.0 * k);
            let back = (tip.0 - u.0 * 16.0 * k, tip.1 - u.1 * 16.0 * k);
            let perp = (-u.1, u.0);
            let wing = |s: f32| (back.0 + perp.0 * 10.0 * k * s, back.1 + perp.1 * 10.0 * k * s);
            halo_line(c, *from, tip, 3.5 * k, col, alpha);
            for s in [1.0, -1.0] {
                halo_line(c, tip, wing(s), 3.5 * k, col, alpha);
            }
        }
        Shape::Highlight { rect } => {
            c.fill_round_rect(*rect, 8.0 * k, col, 0.14 * alpha);
            c.stroke_round_rect(*rect, 8.0 * k, 6.0 * k, 0x000000, 0.25 * alpha);
            c.stroke_round_rect(*rect, 8.0 * k, 3.0 * k, col, alpha);
        }
        Shape::Label { at, text } => {
            let Some(t) = label_text(text) else { return };
            let (px, pad, radius, _) = bubble_metrics();
            let r = label_rect(*at, label_size(text, a.reply), screen);
            let (paper, ink) = a.color.bubble();
            // Layered soft shadow and a hairline edge, like the approval card.
            for i in 1..=4 {
                let g = i as f32 * 2.0 * k;
                c.fill_round_rect((r.0 - g / 2.0, r.1 + g * 0.7, r.2 + g, r.3 + g / 2.0), radius + g, 0x000000, 0.045 * alpha);
            }
            c.fill_round_rect(r, radius, paper, 0.98 * alpha);
            c.stroke_round_rect((r.0 + 0.5, r.1 + 0.5, r.2 - 1.0, r.3 - 1.0), radius, 1.0, 0x000000, 0.08 * alpha);
            let mut origin = (r.0 + pad.0, r.1 + pad.1);
            // Replies say who is speaking: a teal dot and "Ottoman" in small muted type.
            if a.reply
                && let Some((h, hh)) = reply_heading()
            {
                c.fill_circle((origin.0 + 3.5 * k, origin.1 + h.h / 2.0), 3.5 * k, crate::theme::TEAL, alpha);
                c.text(&h, (origin.0 + 12.0 * k, origin.1), h.units(), crate::theme::QUIET, alpha);
                origin.1 += hh;
            }
            let shown = a.shown(t.units(), now);
            c.text(&t, origin, shown, ink, alpha);
            // A small dot leads the text as it streams in and lingers a moment at the end.
            if a.dot(t.units(), now) {
                let (x, y) = t.caret(shown);
                let dot = if a.reply { crate::theme::TEAL } else { ink };
                c.fill_circle((origin.0 + x + px * 0.4, origin.1 + y), px * 0.2, dot, alpha);
            }
        }
    }
}

/// Paints every live annotation, oldest first.
fn render(c: &Canvas, live: &[Annotation], now: Instant, screen: (f32, f32)) {
    for a in live {
        paint(c, a, now, screen);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ann(shape: Shape, born: Instant, secs: f32) -> Annotation {
        Annotation::new(shape, Color::Teal, born, born + Duration::from_secs_f32(secs))
    }

    #[test]
    fn the_last_words_always_show_and_typed_words_never_retype() {
        let _one = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        *SPOKEN.lock().unwrap() = Default::default();
        let frags = [
            "I have filled out",
            " and submitted the contact form as requested,",
            " leaving the message \"Hello from the benchmark.\"",
            " The form confirmed",
            " that the message was sent successfully.",
            " Next I opened the cart",
            " and tried to pay,",
            " but the payment was declined.",
            " Would you like",
            " me to try again, or is there",
            " something else I can help with?",
        ];
        let mut all = String::new();
        for f in frags {
            all.push_str(f);
            // Everything said so far has finished typing before the next words arrive.
            if let Some(a) = ANNOTATIONS.lock().unwrap().iter_mut().find(|a| a.reply) {
                a.reveal = (Instant::now() - Duration::from_secs(30), 0);
            }
            say(&all);
            let list = ANNOTATIONS.lock().unwrap();
            let a = list.iter().find(|a| a.reply).unwrap();
            let Shape::Label { text, .. } = &a.shape else { panic!() };
            assert!(text.ends_with(f.trim()), "newest words in the bubble: {text:?}");
            assert!(text.chars().count() <= PAGE);
            // Nothing already typed types again: after a scroll only the new words are left to type.
            let units = text.encode_utf16().count() as u32;
            assert!(a.shown(units, Instant::now()) + f.trim().encode_utf16().count() as u32 + 1 >= units, "only the new words still to type");
        }
        assert!(caption(&"word ".repeat(100)).chars().count() <= PAGE, "one endless sentence scrolls by words");
        assert_eq!(clean_reply("the cart [12"), "the cart", "a marker still streaming stays hidden");
        assert_eq!(clean_reply("see [note: this part"), "see [note: this part", "an unclosed bracket of words stays visible");
        clear();
    }

    #[test]
    fn colours_parse_with_white_default() {
        assert_eq!(Color::parse(Some("amber")), Color::Amber);
        assert_eq!(Color::parse(Some(" RED ")), Color::Red);
        assert_eq!(Color::parse(Some("teal")), Color::Teal);
        assert_eq!(Color::parse(Some("purple")), Color::White);
        assert_eq!(Color::parse(None), Color::White);
    }

    #[test]
    fn bubbles_pick_readable_ink() {
        assert_eq!(Color::White.bubble(), (crate::theme::PAPER, crate::theme::DOT), "default: dark text on near-white paper");
        assert_eq!(Color::Green.bubble().1, crate::theme::DOT, "dark text on green, as in Skydive");
        for c in [Color::Teal, Color::Amber, Color::Red, Color::Blue, Color::Green, Color::White] {
            let (paper, ink) = c.bubble();
            assert!(crate::theme::contrast(paper, ink) >= 3.0, "{c:?} contrast {}", crate::theme::contrast(paper, ink));
        }
    }

    #[test]
    fn alpha_fades_in_out_and_expires() {
        let t0 = Instant::now();
        let a = ann(Shape::Circle { centre: (100.0, 100.0), radius: (40.0, 30.0) }, t0, 4.0);
        assert_eq!(a.alpha(t0), 0.0);
        assert!(a.alpha(t0 + Duration::from_millis(500)) > 0.99);
        let fading = a.alpha(t0 + Duration::from_millis(3800));
        assert!(fading > 0.0 && fading < 0.6, "{fading}");
        assert_eq!(a.alpha(t0 + Duration::from_secs(4)), 0.0);
        assert_eq!(a.alpha(t0 + Duration::from_secs(9)), 0.0);
    }

    #[test]
    fn bubble_text_streams_in_within_a_second() {
        let t0 = Instant::now();
        let a = ann(Shape::Label { at: (0.0, 0.0), text: String::new() }, t0, 5.0);
        assert_eq!(a.shown(40, t0), 0);
        let early = a.shown(40, t0 + Duration::from_millis(220));
        assert!(early > 5 && early < 40, "{early}");
        assert_eq!(a.shown(40, t0 + Duration::from_millis(900)), 40, "short text done at 22 ms a character");
        assert_eq!(a.shown(400, t0 + Duration::from_millis(910)), 400, "long text still done within 0.9 s");
    }

    #[test]
    fn label_bubble_flips_and_clamps() {
        let screen = (1920.0, 1080.0);
        let size = label_size("Click here", false);
        assert!(size.0 > 80.0 && size.1 > 30.0, "{size:?}");
        let above = label_rect((960.0, 500.0), size, screen);
        assert!(above.1 + above.3 < 500.0, "bubble above the target: {above:?}");
        let below = label_rect((960.0, 30.0), size, screen);
        assert!(below.1 >= 30.0 + crate::pointer::REACH, "near the top edge the bubble flips below, clear of the arrow: {below:?}");
        let long = label_size("A much longer label that has to wrap onto a second line because it is wide", true);
        assert!(long.1 > size.1, "long text wraps taller: {long:?}");
        let left = label_rect((10.0, 500.0), long, screen);
        assert!(left.0 >= 8.0, "clamped inside the left edge: {left:?}");
        let right = label_rect((1910.0, 500.0), long, screen);
        assert!(right.0 + right.2 <= 1920.0 - 8.0 + 0.5, "clamped inside the right edge: {right:?}");
    }

    #[test]
    fn bounds_cover_the_shape() {
        let t0 = Instant::now();
        let screen = (1920.0, 1080.0);
        let a = ann(Shape::Arrow { from: (100.0, 200.0), to: (400.0, 150.0) }, t0, 5.0);
        let (l, t, r, b) = a.bounds(screen);
        assert!(l < 100.0 && t < 150.0 && r > 400.0 && b > 200.0, "{:?}", a.bounds(screen));
        let h = ann(Shape::Highlight { rect: (50.0, 60.0, 200.0, 40.0) }, t0, 5.0);
        let (l, t, r, b) = h.bounds(screen);
        assert!(l < 50.0 && t < 60.0 && r > 250.0 && b > 100.0);
    }

    #[test]
    fn render_paints_ring_and_bubble_and_leaves_corners_clear() {
        let t0 = Instant::now() - Duration::from_secs(1);
        let (w, h) = (400usize, 300usize);
        let live = vec![
            ann(Shape::Circle { centre: (100.0, 200.0), radius: (40.0, 40.0) }, t0, 10.0),
            Annotation::new(Shape::Label { at: (280.0, 200.0), text: "Click here".into() }, Color::White, t0, t0 + Duration::from_secs(10)),
        ];
        let s = Surface::new(w as i32, h as i32).unwrap();
        s.draw((0, 0, w as i32, h as i32), |c| render(c, &live, Instant::now(), (w as f32, h as f32)));
        let px = s.pixels();
        let at = |x: usize, y: usize| {
            let i = (y * w + x) * 4;
            [px[i], px[i + 1], px[i + 2], px[i + 3]]
        };
        assert_eq!(at(2, 2)[3], 0, "clear corner");
        let ring = (130..150).map(|x| at(x, 200)).max_by_key(|p| p[3]).unwrap();
        assert!(ring[3] > 200 && ring[1] > ring[2], "teal ring {ring:?}");
        let r = label_rect((280.0, 200.0), label_size("Click here", false), (w as f32, h as f32));
        let paper = at((r.0 + 6.0) as usize, (r.1 + r.3 / 2.0) as usize);
        assert!(paper[3] > 240 && paper[..3].iter().all(|c| *c > 230), "near-white paper {paper:?}");
        let inside = (r.1 as usize..(r.1 + r.3) as usize).flat_map(|y| (r.0 as usize..(r.0 + r.2) as usize).map(move |x| (x, y)));
        assert!(inside.map(|(x, y)| at(x, y)).any(|p| p[3] > 200 && p[0] < 80), "dark text on the bubble");
        assert!(px.chunks(4).all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]), "premultiplied");
    }

    /// Writes a bubble, ring and arrow to the PNG path in OTTOMAN_OVERLAY_PNG, for a look.
    #[test]
    #[ignore]
    fn preview() {
        let t0 = Instant::now() - Duration::from_secs(5);
        let (w, h) = (900usize, 360usize);
        let mk = |shape, color| Annotation::new(shape, color, t0, t0 + Duration::from_secs(20));
        let live = vec![
            mk(Shape::Circle { centre: (120.0, 250.0), radius: (46.0, 30.0) }, Color::White),
            mk(Shape::Arrow { from: (260.0, 180.0), to: (150.0, 235.0) }, Color::White),
            mk(Shape::Label { at: (330.0, 110.0), text: "1. Quick Selection (W) is highlighted in the left toolbar.".into() }, Color::White),
            mk(Shape::Label { at: (640.0, 330.0), text: "Done: saved the file".into() }, Color::Green),
            {
                let mut a = mk(
                    Shape::Label {
                        at: (640.0, 230.0),
                        text: "I've sent the reply \"Thanks, all good\" to the Weekly sync email. The message was sent successfully.".into(),
                    },
                    Color::White,
                );
                a.reply = true;
                a
            },
        ];
        let s = Surface::new(w as i32, h as i32).unwrap();
        s.draw((0, 0, w as i32, h as i32), |c| {
            c.fill_round_rect((0.0, 0.0, w as f32, h as f32), 0.0, 0x5B8FD9, 1.0);
            render(c, &live, Instant::now(), (w as f32, h as f32));
        });
        let rgba: Vec<u8> = s.pixels().chunks(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
        image::RgbaImage::from_raw(w as u32, h as u32, rgba).unwrap().save(std::env::var("OTTOMAN_OVERLAY_PNG").unwrap()).unwrap();
    }

    #[test]
    fn a_reply_grows_in_place_and_types_only_the_new_words() {
        let now = Instant::now();
        let mut a = ann(Shape::Label { at: (0.0, 0.0), text: String::new() }, now - Duration::from_secs(2), 10.0);
        a.reply = true;
        assert_eq!(a.shown(20, now), 20, "earlier words fully typed");
        a.reveal = (now, 20);
        assert_eq!(a.shown(60, now), 20, "new words start typing from where it was");
        assert_eq!(a.shown(60, now + Duration::from_millis(440)), 40, "at a steady 22 ms a character");
        assert!(a.dot(60, now + Duration::from_millis(500)) && !a.dot(60, now + Duration::from_secs(2)), "dot while typing, then gone");
        assert!(reply_life("one two three") < reply_life(&"word ".repeat(40)), "longer replies stay longer");
    }

    /// Tests that touch the shared annotation list take this so they never interleave.
    static SHARED: Mutex<()> = Mutex::new(());

    #[test]
    fn say_keeps_one_reply_and_grows_it() {
        let _one = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        let reply_text = || {
            ANNOTATIONS
                .lock()
                .unwrap()
                .iter()
                .find(|a| a.reply)
                .map(|a| match &a.shape {
                    Shape::Label { text, .. } => text.clone(),
                    _ => String::new(),
                })
                .unwrap_or_default()
        };
        say("Opening");
        say("Opening your inbox now.");
        assert_eq!(reply_text(), "Opening your inbox now.");
        turn_over();
        say("Something else entirely");
        assert_eq!(reply_text(), "Opening your inbox now. Something else entirely", "a new turn continues the reply still showing");
        let long = format!("Something else entirely. {}", "more words here. ".repeat(20));
        say(&long);
        let page = reply_text();
        assert!(page.chars().count() <= PAGE && long.trim_end().ends_with(page.as_str()), "a long reply scrolls, newest words kept: {page:?}");
        assert!(page.starts_with("more words here."), "it scrolls at a sentence start: {page:?}");
        assert_eq!(ANNOTATIONS.lock().unwrap().iter().filter(|a| a.reply).count(), 1, "one reply bubble at a time");
        clear();
    }

    #[test]
    fn annotate_caps_and_clear_empties() {
        let _one = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        clear();
        for i in 0..(MAX_ANNOTATIONS + 5) {
            annotate(Shape::Circle { centre: (i as f32, 0.0), radius: (10.0, 10.0) }, Color::Teal, 5.0);
        }
        assert_eq!(live_count(), MAX_ANNOTATIONS);
        clear();
        assert_eq!(live_count(), 0);
    }

    #[test]
    fn clean_reply_strips_machine_codes() {
        assert_eq!(clean_reply("Clicking [12] Send now"), "Clicking Send now");
        assert_eq!(clean_reply("That hit STALE_OBSERVATION, looking again"), "That hit that didn't work, looking again");
        assert_eq!(clean_reply("ELEMENT_NOT_FOUND for [ref 7]"), "that didn't work for");
        assert_eq!(clean_reply("Done {\"success\":true,\"observation_id\":42} all set"), "Done all set");
        assert_eq!(clean_reply("observation_id=99 Opening YouTube"), "Opening YouTube");
        assert_eq!(clean_reply("Your [draft] is ready"), "Your [draft] is ready", "ordinary brackets stay");
        assert_eq!(clean_reply("Opening your inbox now."), "Opening your inbox now.");
    }
}
