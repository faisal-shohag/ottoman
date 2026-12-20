//! The text input: type to Ottoman instead of talking (same Live session, interrupts like speech). It opens
//! just under the pill in the same light Skydive look — a white rounded field with Ottoman's dot, the text and a
//! quiet hint — drawn with Direct2D around a borderless native edit control. Enter sends, Esc (or clicking
//! elsewhere) closes it without stopping anything; unsent text stays for next time.
//!
//! Excluded from screen capture, so the model never reads typed text in a screenshot. Approvals are answered in
//! the bubble (`approval.rs`); its answers travel as [`PanelEvent::Answer`] on the same channel.

use std::{cell::RefCell, sync::mpsc};

use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::{
            Dwm::{DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute},
            Gdi::{BeginPaint, CLEARTYPE_QUALITY, CreateSolidBrush, EndPaint, FW_NORMAL, HBRUSH, HDC, PAINTSTRUCT, SetBkColor, SetTextColor},
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::EM_SETCUEBANNER,
            Input::KeyboardAndMouse::{SetFocus, VK_ESCAPE, VK_RETURN},
            Shell::{DefSubclassProc, SetWindowSubclass},
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, ES_AUTOHSCROLL, GetClientRect, GetSystemMetrics, GetWindowTextW, HMENU, IsWindow, RegisterClassW, SM_CXSCREEN,
                SW_HIDE, SW_SHOWNORMAL, SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetWindowDisplayAffinity, SetWindowPos, SetWindowTextW, ShowWindow,
                WA_INACTIVE, WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE, WM_CLOSE, WM_CTLCOLOREDIT, WM_ERASEBKGND, WM_KEYDOWN,
                WM_PAINT, WM_SETFONT, WNDCLASSW, WS_CHILD, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_TABSTOP, WS_VISIBLE,
            },
        },
    },
    core::w,
};

use crate::{
    d2d::{self, Surface},
    theme::{DOT, HAIR, PAPER, QUIET},
};

#[derive(Debug, PartialEq)]
pub enum PanelEvent {
    /// Typed text to send as a user turn.
    Text(String),
    /// Approval answer from the bubble; main routes it to `Approvals::resolve`.
    Answer(bool),
}

/// Field size at 96 DPI, the edit's left edge (after the dot) and the room kept for the hint on the right.
const W: f32 = 560.0;
const H: f32 = 56.0;
const TEXT_X: f32 = 46.0;
const HINT_W: f32 = 150.0;
const TEXT_PX: f32 = 17.0;
const HINT: &str = "Enter to send \u{b7} Esc";

struct Input {
    hwnd: HWND,
    edit: HWND,
    events: mpsc::Sender<PanelEvent>,
    paper: HBRUSH,
}

thread_local! {
    static INPUT: RefCell<Option<Input>> = const { RefCell::new(None) };
}

fn cref(rgb: u32) -> COLORREF {
    COLORREF(((rgb & 0xFF) << 16) | (rgb & 0xFF00) | ((rgb >> 16) & 0xFF))
}

/// The field's top-left: centred under `home` (the pill's bottom centre), kept on the screen; the top centre
/// when there is no pill.
fn place(home: Option<(i32, i32)>, size: (i32, i32), screen_w: i32) -> (i32, i32) {
    let (x, y) = home.map_or((screen_w / 2, 64), |(x, y)| (x, y + 10));
    ((x - size.0 / 2).clamp(8, (screen_w - size.0 - 8).max(8)), y)
}

fn build(events: &mpsc::Sender<PanelEvent>) -> Result<(), String> {
    let k = d2d::scale();
    let px = |v: f32| (v * k).round() as i32;
    // SAFETY: Win32 window creation on the UI thread; handles are checked and live for the process.
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: instance.into(), lpszClassName: w!("OttomanInput"), ..Default::default() };
        RegisterClassW(&class);
        // No title: it stays out of the window list the model sees.
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("OttomanInput"),
            w!(""),
            WS_POPUP,
            0,
            0,
            px(W),
            px(H),
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| e.to_string())?;
        // The model must never see its own UI or typed text.
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        // Windows 11 draws the rounded corners, hairline and shadow (antialiased, unlike a window region).
        let round = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as _, size_of_val(&round) as u32);
        let border = cref(HAIR);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &border as *const _ as _, size_of_val(&border) as u32);

        let edit = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            w!(""),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL as u32),
            px(TEXT_X),
            (px(H) - px(TEXT_PX * 1.45)) / 2,
            px(W - TEXT_X - HINT_W),
            px(TEXT_PX * 1.45),
            Some(hwnd),
            Some(HMENU(std::ptr::without_provenance_mut(1))),
            None,
            None,
        )
        .map_err(|e| e.to_string())?;
        let font = crate::fonts::ui(px(TEXT_PX), FW_NORMAL.0 as i32, CLEARTYPE_QUALITY);
        SendMessageW(edit, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        let cue: Vec<u16> = "Ask Ottoman, or redirect what it is doing\u{2026}".encode_utf16().chain(Some(0)).collect();
        SendMessageW(edit, EM_SETCUEBANNER, Some(WPARAM(1)), Some(LPARAM(cue.as_ptr() as isize)));
        let _ = SetWindowSubclass(edit, Some(edit_proc), 1, 0);
        let paper = CreateSolidBrush(cref(PAPER));
        INPUT.with(|i| *i.borrow_mut() = Some(Input { hwnd, edit, events: events.clone(), paper }));
    }
    Ok(())
}

/// Opens the text input under the pill (UI thread). Typed text arrives as `PanelEvent::Text`.
pub fn show_input(events: &mpsc::Sender<PanelEvent>) {
    // SAFETY: plain query.
    let alive = INPUT.with(|i| i.borrow().as_ref().is_some_and(|i| unsafe { IsWindow(Some(i.hwnd)) }.as_bool()));
    if !alive && let Err(e) = build(events) {
        tracing::warn!("text input failed: {e}");
        crate::tray::toast(&format!("Could not open the text box: {e}"));
        return;
    }
    INPUT.with(|i| {
        let Some(i) = i.borrow().as_ref().map(|i| (i.hwnd, i.edit)) else { return };
        let k = d2d::scale();
        let size = ((W * k).round() as i32, (H * k).round() as i32);
        // SAFETY: plain metric query; positions, shows and focuses our own window.
        unsafe {
            let (x, y) = place(crate::pointer::home(), size, GetSystemMetrics(SM_CXSCREEN));
            let _ = SetWindowPos(i.0, None, x, y, size.0, size.1, SWP_NOZORDER);
            let _ = ShowWindow(i.0, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(i.0);
            let _ = SetFocus(Some(i.1));
        }
    });
}

pub fn hide_input() {
    INPUT.with(|i| {
        if let Some(i) = i.borrow().as_ref() {
            // SAFETY: our own window.
            unsafe {
                let _ = ShowWindow(i.hwnd, SW_HIDE);
            }
        }
    });
}

fn send(e: PanelEvent) {
    INPUT.with(|i| {
        if let Some(i) = i.borrow().as_ref() {
            let _ = i.events.send(e);
        }
    });
}

/// Paints the field: paper, Ottoman's dot on the left, the hint on the right (the edit draws the text).
fn paint(hwnd: HWND, dc: HDC) {
    let mut rc = RECT::default();
    // SAFETY: plain query of our own window.
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let Ok(s) = Surface::new(rc.right, rc.bottom) else { return };
    let k = d2d::scale();
    let (w, h) = (rc.right as f32, rc.bottom as f32);
    s.draw((0, 0, rc.right, rc.bottom), |c| {
        c.fill_round_rect((0.0, 0.0, w, h), 0.0, PAPER, 1.0);
        c.fill_circle((24.0 * k, h / 2.0), 7.5 * k, 0xFFFFFF, 1.0);
        c.fill_circle((24.0 * k, h / 2.0), 6.0 * k, DOT, 1.0);
        if let Some(t) = d2d::text(HINT, 12.5 * k, d2d::DWRITE_FONT_WEIGHT_REGULAR, HINT_W * k) {
            c.text(&t, (w - t.w - 18.0 * k, (h - t.h) / 2.0), t.units(), QUIET, 1.0);
        }
    });
    s.blit(dc, (0, 0));
}

extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: standard paint cycle on our own window.
            unsafe {
                let dc = BeginPaint(hwnd, &mut ps);
                paint(hwnd, dc);
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_CTLCOLOREDIT => {
            let dc = HDC(w.0 as *mut _);
            // SAFETY: colours our own edit control.
            unsafe {
                SetTextColor(dc, cref(DOT));
                SetBkColor(dc, cref(PAPER));
            }
            LRESULT(INPUT.with(|i| i.borrow().as_ref().map_or(0, |i| i.paper.0 as isize)))
        }
        // Clicking elsewhere closes it like Esc; the typed text stays for next time.
        WM_ACTIVATE if (w.0 & 0xFFFF) as u32 == WA_INACTIVE => {
            hide_input();
            LRESULT(0)
        }
        WM_CLOSE => {
            hide_input();
            LRESULT(0)
        }
        // SAFETY: default handling.
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

/// Edit subclass: Enter sends the typed text, Esc closes the input without stopping anything.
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
                    let _ = SetWindowTextW(hwnd, w!(""));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_under_the_pill_and_stays_on_screen() {
        assert_eq!(place(Some((960, 54)), (560, 56), 1920), (680, 64), "centred under the pill");
        assert_eq!(place(Some((100, 54)), (560, 56), 1920).0, 8, "clamped at the left edge");
        assert_eq!(place(Some((1900, 54)), (560, 56), 1920).0, 1920 - 560 - 8, "clamped at the right edge");
        assert_eq!(place(None, (560, 56), 1920), (680, 64), "top centre without a pill");
    }
}
