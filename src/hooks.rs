//! Low-level keyboard and mouse hooks on their own thread: Esc pressed twice within a second aborts everything,
//! and the user's own (not injected) input marks them as active so Drive mode pauses.

use std::{
    sync::{Arc, Mutex, OnceLock},
    thread,
    time::Instant,
};

use windows::Win32::{
    Foundation::{LPARAM, LRESULT, WPARAM},
    UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_INJECTED, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, SetWindowsHookExW,
        TranslateMessage, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
    },
};

use crate::safety::{EscTwice, Takeover};

const VK_ESCAPE: u32 = 0x1B;

struct State {
    takeover: Arc<Takeover>,
    esc: Mutex<EscTwice>,
    on_abort: Box<dyn Fn() + Send + Sync>,
}

static STATE: OnceLock<State> = OnceLock::new();

extern "system" fn keyboard(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32
        && let Some(s) = STATE.get()
    {
        // SAFETY: for WH_KEYBOARD_LL, lParam points to a KBDLLHOOKSTRUCT for the duration of the call.
        let k = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
        if (k.flags.0 & LLKHF_INJECTED.0) == 0 {
            s.takeover.touched();
            let down = w.0 as u32 == WM_KEYDOWN || w.0 as u32 == WM_SYSKEYDOWN;
            if down && k.vkCode == VK_ESCAPE && s.esc.lock().unwrap().press(Instant::now()) {
                tracing::info!("Esc twice: aborting");
                (s.on_abort)();
            }
        }
    }
    // SAFETY: passes the event on unchanged.
    unsafe { CallNextHookEx(None, code, w, l) }
}

extern "system" fn mouse(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32
        && let Some(s) = STATE.get()
    {
        // SAFETY: for WH_MOUSE_LL, lParam points to a MSLLHOOKSTRUCT for the duration of the call.
        let m = unsafe { &*(l.0 as *const MSLLHOOKSTRUCT) };
        if (m.flags & LLMHF_INJECTED) == 0 {
            s.takeover.touched();
        }
    }
    // SAFETY: passes the event on unchanged.
    unsafe { CallNextHookEx(None, code, w, l) }
}

/// Installs both hooks on a dedicated thread with its own message loop (hooks run on the installing thread).
pub fn start(takeover: Arc<Takeover>, on_abort: impl Fn() + Send + Sync + 'static) {
    if STATE.set(State { takeover, esc: Mutex::default(), on_abort: Box::new(on_abort) }).is_err() {
        return;
    }
    thread::spawn(|| {
        // SAFETY: hook procedures are 'static functions; the loop keeps this thread pumping messages for them.
        unsafe {
            let k = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard), None, 0);
            let m = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), None, 0);
            if k.is_err() || m.is_err() {
                tracing::error!("Could not install keyboard/mouse hooks; Esc-twice abort is unavailable.");
            }
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    });
}
