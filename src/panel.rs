//! Two small focusable windows on the UI thread:
//!
//! - The **text input**: type to Ottoman instead of talking (same Live session, interrupts like speech).
//!   Enter sends, Esc cancels the input only — it never stops the task.
//! - The **anchored review card**: an approval question sitting at the target it is about, answerable by
//!   click, by Y/N/Esc keys while it is focused, or by voice/tray as always. Presentation only: answers go
//!   through the same `Approvals::resolve` as every other route, grants stay exact-action, and if the card
//!   cannot show, orb/tray/voice still work. There is no countdown and no auto-approve.
//!
//! Both are excluded from screen capture, so the model never reads its own UI (or typed text) in a screenshot.
//! Look: dark glass (theme.rs) — rounded corners, hairline teal border, owner-drawn pill buttons; the classic
//! bordered native controls are gone, the behaviour (keys, answers, focus) is unchanged.

use std::{cell::RefCell, sync::mpsc};

use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT as GRECT, WPARAM},
        Graphics::Gdi::{
            ANTIALIASED_QUALITY, CreateRoundRectRgn, CreateSolidBrush, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DrawTextW, FW_NORMAL, FW_SEMIBOLD, HBRUSH, HDC,
            SetBkMode, SetTextColor, SetWindowRgn, TRANSPARENT,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{DRAWITEMSTRUCT, EM_SETCUEBANNER, ODS_FOCUS, ODS_SELECTED},
            Input::KeyboardAndMouse::{GetFocus, SetFocus, VK_ESCAPE, VK_N, VK_RETURN, VK_Y},
            Shell::{DefSubclassProc, SetWindowSubclass},
            WindowsAndMessaging::{
                BS_OWNERDRAW, CreateWindowExW, DefWindowProcW, GetSystemMetrics, GetWindowTextW, HMENU, IsWindow, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN,
                SW_HIDE, SW_SHOWNORMAL, SendMessageW, SetForegroundWindow, SetWindowDisplayAffinity, SetWindowPos, ShowWindow, WDA_EXCLUDEFROMCAPTURE,
                WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CTLCOLOREDIT, WM_CTLCOLORSTATIC, WM_DESTROY, WM_DRAWITEM, WM_ERASEBKGND, WM_KEYDOWN,
                WM_SETFONT, WNDCLASSW, WS_CHILD, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_TABSTOP, WS_VISIBLE,
            },
        },
    },
    core::{PCWSTR, w},
};

use crate::safety::ApprovalPrompt;

#[derive(Debug, PartialEq)]
pub enum PanelEvent {
    /// Typed text to send as a user turn.
    Text(String),
    /// Card answer; main routes it to `Approvals::resolve`.
    Answer(bool),
}

const ID_EDIT: usize = 10;
const ID_YES: usize = 11;
const ID_NO: usize = 12;
const CARD_W: i32 = 400;
const CARD_H: i32 = 184;
const INPUT_W: i32 = 580;
const INPUT_H: i32 = 92;
use crate::theme::{CARD, FIELD, INK, LINE, MUTED, TEAL, TEAL_BRIGHT, TEAL_DARK};

/// Where the review card goes for a target anchor: below-right of it, flipped when near an edge, always
/// clamped fully on the primary screen and never covering the anchor point itself if that can be helped.
pub fn card_rect(anchor: (i32, i32), screen: (i32, i32)) -> (i32, i32, i32, i32) {
    let gap = 18;
    let mut x = anchor.0 + gap;
    if x + CARD_W > screen.0 - 8 {
        x = anchor.0 - gap - CARD_W;
    }
    let mut y = anchor.1 + gap;
    if y + CARD_H > screen.1 - 8 {
        y = anchor.1 - gap - CARD_H;
    }
    (x.clamp(8, (screen.0 - CARD_W - 8).max(8)), y.clamp(8, (screen.1 - CARD_H - 8).max(8)), CARD_W, CARD_H)
}

struct Windows {
    input: HWND,
    edit: HWND,
    card: HWND,
    card_head: HWND,
    card_text: HWND,
    events: mpsc::Sender<PanelEvent>,
    brush: HBRUSH,
    field_brush: HBRUSH,
}

thread_local! {
    static WIN: RefCell<Option<Windows>> = const { RefCell::new(None) };
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn cref(rgb: u32) -> COLORREF {
    COLORREF(((rgb & 0xFF) << 16) | (rgb & 0xFF00) | ((rgb >> 16) & 0xFF))
}

fn child(parent: HWND, class: PCWSTR, text: &str, style: WINDOW_STYLE, pos: [i32; 4], id: usize) -> HWND {
    let t = wide(text);
    // SAFETY: child control of our own window; predefined control class.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR(t.as_ptr()),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | style.0),
            pos[0],
            pos[1],
            pos[2],
            pos[3],
            Some(parent),
            Some(HMENU(id as *mut _)),
            None,
            None,
        )
        .unwrap_or_default()
    }
}

fn font(hwnd: HWND, px: i32, weight: i32) {
    // SAFETY: sets our control's font; the HFONT is intentionally leaked (two small windows, process life).
    unsafe {
        let f = crate::fonts::ui(px, weight, ANTIALIASED_QUALITY);
        SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(f.0 as usize)), Some(LPARAM(1)));
    }
}

fn build(events: mpsc::Sender<PanelEvent>) -> Result<(), String> {
    // SAFETY: window creation on the UI thread, which pumps messages for them; handles checked.
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        for (name, proc_) in [("OttomanInput", input_proc as extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT), ("OttomanCard", card_proc)] {
            let class = WNDCLASSW { lpfnWndProc: Some(proc_), hInstance: instance.into(), lpszClassName: PCWSTR(wide(name).as_ptr()), ..Default::default() };
            RegisterClassW(&class);
        }
        let brush = CreateSolidBrush(cref(CARD));
        let field_brush = CreateSolidBrush(cref(FIELD));
        let (sw, _sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        let mk = |class: &str, w_: i32, h_: i32| -> Result<HWND, String> {
            let c = wide(class);
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                PCWSTR(c.as_ptr()),
                w!(""),
                WS_POPUP,
                (sw - w_) / 2,
                160,
                w_,
                h_,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .map_err(|e| e.to_string())?;
            // The model must never see its own UI or typed text.
            let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            // Rounded glass corners (the region clips the painted background to the same radius).
            let rgn = CreateRoundRectRgn(0, 0, w_ + 1, h_ + 1, 36, 36);
            let _ = SetWindowRgn(hwnd, Some(rgn), true);
            Ok(hwnd)
        };
        let input = mk("OttomanInput", INPUT_W, INPUT_H)?;
        let hint = child(input, w!("STATIC"), "Type to Ottoman", WINDOW_STYLE(0), [20, 12, 300, 22], 1);
        font(hint, 15, FW_SEMIBOLD.0 as i32);
        let keys = child(input, w!("STATIC"), "Enter sends  ·  Esc cancels", WINDOW_STYLE(0), [INPUT_W - 220, 14, 200, 20], 3);
        font(keys, 12, FW_NORMAL.0 as i32);
        let edit = child(input, w!("EDIT"), "", WINDOW_STYLE(WS_TABSTOP.0 | 0x0080 /* ES_AUTOHSCROLL */), [20, 42, INPUT_W - 40, 34], ID_EDIT);
        font(edit, 17, FW_NORMAL.0 as i32);
        let cue = wide("Ask, or redirect what Ottoman is doing…");
        SendMessageW(edit, EM_SETCUEBANNER, Some(WPARAM(1)), Some(LPARAM(cue.as_ptr() as isize)));
        let _ = SetWindowSubclass(edit, Some(edit_proc), 1, 0);

        let card = mk("OttomanCard", CARD_W, CARD_H)?;
        let card_head = child(card, w!("STATIC"), "", WINDOW_STYLE(0), [20, 14, CARD_W - 40, 24], 4);
        font(card_head, 16, FW_SEMIBOLD.0 as i32);
        let card_text = child(card, w!("STATIC"), "", WINDOW_STYLE(0), [20, 44, CARD_W - 40, 72], 2);
        font(card_text, 15, FW_NORMAL.0 as i32);
        let yes = child(card, w!("BUTTON"), "Yes, do it  (Y)", WINDOW_STYLE(WS_TABSTOP.0 | BS_OWNERDRAW as u32), [20, CARD_H - 58, 172, 40], ID_YES);
        font(yes, 15, FW_SEMIBOLD.0 as i32);
        let no = child(card, w!("BUTTON"), "No  (N)", WINDOW_STYLE(WS_TABSTOP.0 | BS_OWNERDRAW as u32), [CARD_W - 192, CARD_H - 58, 172, 40], ID_NO);
        font(no, 15, FW_NORMAL.0 as i32);
        WIN.with(|w| *w.borrow_mut() = Some(Windows { input, edit, card, card_head, card_text, events, brush, field_brush }));
    }
    Ok(())
}

fn ensure(events: &mpsc::Sender<PanelEvent>) -> bool {
    let ok = WIN.with(|w| w.borrow().as_ref().is_some_and(|win| unsafe { IsWindow(Some(win.input)).as_bool() }));
    if !ok && let Err(e) = build(events.clone()) {
        tracing::warn!("panel windows unavailable: {e}");
        return false;
    }
    true
}

/// Opens the text input (UI thread). Typed text arrives as `PanelEvent::Text`.
pub fn show_input(events: &mpsc::Sender<PanelEvent>) {
    if !ensure(events) {
        return;
    }
    WIN.with(|w| {
        if let Some(win) = w.borrow().as_ref() {
            // SAFETY: our own windows.
            unsafe {
                // Opens just under the pill, like Skydive's text field expanding from its bar.
                if let Some((x, y)) = crate::pointer::home() {
                    use windows::Win32::UI::WindowsAndMessaging::{SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER};
                    let _ = SetWindowPos(win.input, None, x - INPUT_W / 2, y + 8, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                }
                let _ = ShowWindow(win.input, SW_SHOWNORMAL);
                let _ = SetForegroundWindow(win.input);
                let _ = SetFocus(Some(win.edit));
            }
        }
    });
}

pub fn hide_input() {
    WIN.with(|w| {
        if let Some(win) = w.borrow().as_ref() {
            // SAFETY: our own window.
            unsafe {
                let _ = ShowWindow(win.input, SW_HIDE);
            }
        }
    });
}

/// Shows the anchored review card for an approval prompt (UI thread). Falls back silently to orb/tray/voice
/// if the window cannot be created — never auto-approves.
pub fn show_card(prompt: &ApprovalPrompt, events: &mpsc::Sender<PanelEvent>) {
    if !ensure(events) {
        return;
    }
    WIN.with(|w| {
        if let Some(win) = w.borrow().as_ref() {
            // SAFETY: our own windows and controls.
            unsafe {
                let head = wide(prompt.tier.heading());
                let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowTextW(win.card_head, PCWSTR(head.as_ptr()));
                let text = wide(&format!("{}\n\nAnswer here, by voice, or from the tray.", prompt.summary));
                let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowTextW(win.card_text, PCWSTR(text.as_ptr()));
                let anchor = prompt.anchor.unwrap_or_else(crate::pointer::target);
                let (x, y, cw, ch) = card_rect(anchor, (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)));
                let _ = SetWindowPos(win.card, None, x, y, cw, ch, windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER);
                let _ = ShowWindow(win.card, SW_SHOWNORMAL);
                let _ = SetForegroundWindow(win.card);
                let _ = SetFocus(Some(win.card));
            }
        }
    });
}

pub fn hide_card() {
    WIN.with(|w| {
        if let Some(win) = w.borrow().as_ref() {
            // SAFETY: our own window.
            unsafe {
                let _ = ShowWindow(win.card, SW_HIDE);
            }
        }
    });
}

fn send(e: PanelEvent) {
    WIN.with(|w| {
        if let Some(win) = w.borrow().as_ref() {
            let _ = win.events.send(e);
        }
    });
}

fn paint_colors(msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: wParam is the control's HDC for WM_CTLCOLOR*; lParam is the control.
    unsafe {
        let dc = HDC(w.0 as *mut _);
        let ctl = HWND(l.0 as *mut _);
        let muted = WIN.with(|win| win.borrow().as_ref().is_some_and(|x| ctl != x.card_head && ctl != x.edit && msg == WM_CTLCOLORSTATIC));
        SetTextColor(dc, cref(if muted { MUTED } else { INK }));
        SetBkMode(dc, TRANSPARENT);
    }
    WIN.with(|win| LRESULT(win.borrow().as_ref().map(|x| if msg == WM_CTLCOLOREDIT { x.field_brush.0 as isize } else { x.brush.0 as isize }).unwrap_or(0)))
}

/// Paints the dark-glass background: card fill, hairline border, teal accent edge at the top.
fn paint_bg(hwnd: HWND, w: WPARAM, accent: bool) -> LRESULT {
    use windows::Win32::Graphics::Gdi::{CreatePen, FillRect, FrameRect, PS_SOLID, SelectObject};
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
    let dc = HDC(w.0 as *mut _);
    let mut rc = GRECT::default();
    // SAFETY: painting our own window's background into the DC Windows gave us.
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
        let fill = CreateSolidBrush(cref(CARD));
        FillRect(dc, &rc, fill);
        let _ = windows::Win32::Graphics::Gdi::DeleteObject(fill.into());
        let border = CreateSolidBrush(cref(LINE));
        FrameRect(dc, &rc, border);
        let _ = windows::Win32::Graphics::Gdi::DeleteObject(border.into());
        if accent {
            let pen = CreatePen(PS_SOLID, 3, cref(TEAL));
            let old = SelectObject(dc, pen.into());
            let _ = windows::Win32::Graphics::Gdi::MoveToEx(dc, rc.left + 18, rc.top + 1, None);
            let _ = windows::Win32::Graphics::Gdi::LineTo(dc, rc.right - 18, rc.top + 1);
            SelectObject(dc, old);
            let _ = windows::Win32::Graphics::Gdi::DeleteObject(pen.into());
        }
    }
    LRESULT(1)
}

/// Owner-drawn pill buttons: teal primary (Yes), ghost secondary (No), focus ring in bright teal.
fn draw_button(l: LPARAM) -> LRESULT {
    use windows::Win32::Graphics::Gdi::{CreatePen, CreateSolidBrush as Brush, DeleteObject, FillRect, PS_SOLID, RoundRect, SelectObject};
    // SAFETY: for WM_DRAWITEM, lParam points to a DRAWITEMSTRUCT for the duration of the call.
    let di = unsafe { &*(l.0 as *const DRAWITEMSTRUCT) };
    let primary = di.CtlID as usize == ID_YES;
    let pressed = di.itemState.0 & ODS_SELECTED.0 != 0;
    let focus = di.itemState.0 & ODS_FOCUS.0 != 0;
    let r = di.rcItem;
    // SAFETY: drawing into the DC Windows gave us for our own button.
    unsafe {
        let bg = Brush(cref(CARD));
        FillRect(di.hDC, &r, bg);
        let _ = DeleteObject(bg.into());
        let fill = Brush(cref(if primary {
            if pressed { TEAL_DARK } else { TEAL }
        } else if pressed {
            0x27364D
        } else {
            0x1B2A42
        }));
        let pen = CreatePen(
            PS_SOLID,
            if focus { 2 } else { 1 },
            cref(if focus {
                TEAL_BRIGHT
            } else if primary {
                TEAL
            } else {
                LINE
            }),
        );
        let old_b = SelectObject(di.hDC, fill.into());
        let old_p = SelectObject(di.hDC, pen.into());
        let _ = RoundRect(di.hDC, r.left + 1, r.top + 1, r.right - 1, r.bottom - 1, r.bottom - r.top, r.bottom - r.top);
        SelectObject(di.hDC, old_b);
        SelectObject(di.hDC, old_p);
        let _ = DeleteObject(fill.into());
        let _ = DeleteObject(pen.into());
        let label = if primary { "Yes, do it  (Y)" } else { "No  (N)" };
        let mut wide: Vec<u16> = label.encode_utf16().collect();
        let mut rc = r;
        SetBkMode(di.hDC, TRANSPARENT);
        SetTextColor(di.hDC, cref(if primary { 0xFFFFFF } else { INK }));
        let f = crate::fonts::ui(15, if primary { FW_SEMIBOLD.0 as i32 } else { FW_NORMAL.0 as i32 }, ANTIALIASED_QUALITY);
        let old_f = SelectObject(di.hDC, f.into());
        DrawTextW(di.hDC, &mut wide, &mut rc, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
        SelectObject(di.hDC, old_f);
        let _ = DeleteObject(f.into());
    }
    LRESULT(1)
}

extern "system" fn input_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => paint_colors(msg, w, l),
        WM_ERASEBKGND => paint_bg(hwnd, w, false),
        WM_CLOSE => {
            hide_input();
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        // SAFETY: default handling.
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

extern "system" fn card_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_CTLCOLORSTATIC => paint_colors(msg, w, l),
        WM_ERASEBKGND => paint_bg(hwnd, w, true),
        WM_DRAWITEM => draw_button(l),
        WM_COMMAND => {
            match w.0 & 0xFFFF {
                ID_YES => send(PanelEvent::Answer(true)),
                ID_NO => send(PanelEvent::Answer(false)),
                _ => {}
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            // Only while the card is focused: Y approves, N or Esc declines. Ordinary typing elsewhere is
            // never intercepted.
            match w.0 as u16 {
                x if x == VK_Y.0 => send(PanelEvent::Answer(true)),
                x if x == VK_N.0 || x == VK_ESCAPE.0 => send(PanelEvent::Answer(false)),
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // Closing the card is a decline, never a silent yes.
            send(PanelEvent::Answer(false));
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        // SAFETY: default handling.
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

/// Edit subclass: Enter sends the typed text, Esc cancels the input without stopping anything.
extern "system" fn edit_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, _id: usize, _data: usize) -> LRESULT {
    if msg == WM_KEYDOWN {
        match w.0 as u16 {
            x if x == VK_RETURN.0 => {
                let mut buf = [0u16; 2048];
                // SAFETY: reads our own edit control.
                let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
                let text = String::from_utf16_lossy(&buf[..n.max(0) as usize]).trim().to_string();
                // Clear before hiding so the text does not linger on screen.
                // SAFETY: our own control.
                unsafe {
                    let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowTextW(hwnd, w!(""));
                }
                hide_input();
                if !text.is_empty() {
                    send(PanelEvent::Text(text));
                }
                return LRESULT(0);
            }
            x if x == VK_ESCAPE.0 => {
                hide_input();
                return LRESULT(0);
            }
            _ => {}
        }
    }
    // SAFETY: subclass chain.
    unsafe { DefSubclassProc(hwnd, msg, w, l) }
}

/// Whether the text input currently has focus (so Esc-twice-to-stop can leave Esc-to-cancel alone).
pub fn input_focused() -> bool {
    WIN.with(|w| {
        w.borrow().as_ref().is_some_and(|win| {
            // SAFETY: plain focus query.
            unsafe { GetFocus() == win.edit }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_anchors_and_clamps() {
        let screen = (1920, 1080);
        // Below-right of a central target, not covering it.
        let (x, y, w, h) = card_rect((500, 400), screen);
        assert!(x > 500 && y > 400 && x + w <= screen.0 && y + h <= screen.1);
        // Near the bottom-right corner it flips up-left and stays on screen.
        let (x, y, w, h) = card_rect((1900, 1060), screen);
        assert!(x >= 8 && y >= 8 && x + w <= screen.0 - 8 && y + h <= screen.1 - 8, "{x},{y}");
        assert!(x + w < 1900, "flipped left of the target");
        // Top-left corner clamps inside.
        let (x, y, ..) = card_rect((0, 0), screen);
        assert!(x >= 8 && y >= 8);
        // Tiny screen: flips up-left, then clamps to the margin.
        let (x, y, ..) = card_rect((100, 100), (400, 300));
        assert_eq!((x, y), (8, 8));
    }
}
