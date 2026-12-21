//! Drive mode: real mouse and keyboard through `SendInput`. Used only after the user's one-time consent, and only
//! when the user is hands-off (`safety::Takeover`), so Ottoman never fights them for the mouse.

use std::{thread, time::Duration};

use windows::Win32::UI::{
    Input::KeyboardAndMouse::*,
    WindowsAndMessaging::{GetCursorPos, SetCursorPos},
};

use crate::{motion, pointer, safety::Takeover};

fn send(inputs: &[INPUT]) {
    // SAFETY: inputs is a valid slice of INPUT structs.
    unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
}

fn key_input(vk: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) }, ..Default::default() } },
    }
}

fn unicode_input(unit: u16, up: bool) -> INPUT {
    let flags = if up { KEYEVENTF_UNICODE | KEYEVENTF_KEYUP } else { KEYEVENTF_UNICODE };
    INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wScan: unit, dwFlags: flags, ..Default::default() } } }
}

fn mouse_input(flags: MOUSE_EVENT_FLAGS, data: i32) -> INPUT {
    INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dwFlags: flags, mouseData: data as u32, ..Default::default() } } }
}

/// Absolute SendInput mouse move: canvas apps (Paint, Excalidraw) track WM_MOUSEMOVE with the button
/// state; SetCursorPos teleports alone can skip the grab/drag registration entirely.
fn mouse_move_input(x: i32, y: i32) -> INPUT {
    // SAFETY: plain screen-size queries.
    let (w, h) = unsafe {
        (
            windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_CXSCREEN).max(1),
            windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_CYSCREEN).max(1),
        )
    };
    let dx = ((x as i64 * 65535) / (w as i64 - 1).max(1)) as i32;
    let dy = ((y as i64 * 65535) / (h as i64 - 1).max(1)) as i32;
    INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, ..Default::default() } } }
}

/// Window-management chords that press_keys cannot honestly perform: Alt+Space opens the system menu
/// only as a sequence (then N/X), Alt+Tab/Alt+F4 and Win+* act on the OS window, not the page/app
/// content, and CDP page input never reaches them at all. Returns guidance instead of fake success.
pub fn window_chord(combo: &str) -> Option<&'static str> {
    let parts: Vec<String> = combo.split('+').map(|p| p.trim().to_lowercase()).collect();
    let has = |m: &str| parts.iter().any(|p| p == m);
    let main = parts.last().map(String::as_str).unwrap_or("");
    if has("alt") && parts.len() > 1 && (matches!(main, "space" | " " | "tab" | "f4") || (has("space") && matches!(main, "n" | "x" | "r"))) {
        return Some(
            "That is a window-management chord; press_keys cannot minimize/maximize/close/switch windows with it. Use manage_window (minimize, maximize, focus, close) instead.",
        );
    }
    if (has("meta") || has("win") || has("windows") || has("super")) && parts.len() > 1 {
        return Some(
            "Windows-key chords act on the OS, not the app content, and cannot be verified through press_keys. Use manage_window (minimize, maximize, focus, close) instead.",
        );
    }
    None
}

/// Set only while an action is actually held back for the user, so the orb says "Paused by you" when that is
/// true (not after every keypress, which browser work never waits for).
static HELD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn held() -> bool {
    HELD.load(std::sync::atomic::Ordering::Relaxed)
}

/// Waits until the user has been hands-off for a moment; gives up after 10 s.
pub fn hands_off(t: &Takeover) -> Result<(), String> {
    let mut out = Err("The user is using the mouse or keyboard, so Ottoman paused. Ask them to let go, then try again.".into());
    for _ in 0..100 {
        let wait = t.wait_needed();
        if wait.is_zero() {
            out = Ok(());
            break;
        }
        HELD.store(true, std::sync::atomic::Ordering::Relaxed);
        thread::sleep(wait.min(Duration::from_millis(100)));
    }
    HELD.store(false, std::sync::atomic::Ordering::Relaxed);
    out
}

/// Enter with Control, Alt or the Windows/Meta key ("Control+Enter"): mail and chat apps send on it (Gmail,
/// Outlook, Teams), so it is gated like a Send button. Shift+Enter only adds a line.
pub fn modified_enter(combo: &str) -> bool {
    let parts: Vec<String> = combo.split('+').map(|p| p.trim().to_lowercase()).collect();
    let Some((key, mods)) = parts.split_last() else { return false };
    matches!(key.as_str(), "enter" | "return") && mods.iter().any(|m| matches!(m.as_str(), "control" | "ctrl" | "alt" | "meta" | "win" | "windows"))
}

/// Virtual-key codes for a combo like "Control+Shift+S" (modifiers first), using the browser key names.
pub fn parse_key(combo: &str) -> Result<Vec<u16>, String> {
    let parts: Vec<&str> = combo.split('+').map(str::trim).collect();
    let (main, mods) = match parts.split_last() {
        Some((m, rest)) if !m.is_empty() => (*m, rest),
        _ => return Err(format!("Unknown key \"{combo}\".")),
    };
    let mut keys = Vec::new();
    for m in mods {
        keys.push(match m.to_lowercase().as_str() {
            "control" | "ctrl" => VK_CONTROL.0,
            "shift" => VK_SHIFT.0,
            "alt" => VK_MENU.0,
            "meta" | "win" | "windows" => VK_LWIN.0,
            _ => return Err(format!("Unknown modifier \"{m}\" in \"{combo}\".")),
        });
    }
    let lower = main.to_lowercase();
    let vk = match lower.as_str() {
        "enter" | "return" => VK_RETURN.0,
        "tab" => VK_TAB.0,
        "escape" | "esc" => VK_ESCAPE.0,
        "backspace" => VK_BACK.0,
        "delete" | "del" => VK_DELETE.0,
        "insert" => VK_INSERT.0,
        "home" => VK_HOME.0,
        "end" => VK_END.0,
        "pageup" => VK_PRIOR.0,
        "pagedown" => VK_NEXT.0,
        "arrowup" | "up" => VK_UP.0,
        "arrowdown" | "down" => VK_DOWN.0,
        "arrowleft" | "left" => VK_LEFT.0,
        "arrowright" | "right" => VK_RIGHT.0,
        "space" | " " => VK_SPACE.0,
        "volumeup" => VK_VOLUME_UP.0,
        "volumedown" => VK_VOLUME_DOWN.0,
        "volumemute" => VK_VOLUME_MUTE.0,
        "mediaplaypause" => VK_MEDIA_PLAY_PAUSE.0,
        f if f.len() > 1 && f.starts_with('f') && f[1..].parse::<u16>().is_ok_and(|n| (1..=24).contains(&n)) => {
            VK_F1.0 + f[1..].parse::<u16>().unwrap_or(1) - 1
        }
        c if c.chars().count() == 1 && c.chars().all(|c| c.is_ascii_alphanumeric()) => c.to_ascii_uppercase().as_bytes()[0] as u16,
        c if c.chars().count() == 1 => {
            // SAFETY: layout lookup of one UTF-16 unit.
            let r = unsafe { VkKeyScanW(c.encode_utf16().next().unwrap_or(0)) };
            if r == -1 {
                return Err(format!("No key for \"{c}\" on this keyboard layout."));
            }
            if r as u16 & 0x100 != 0 {
                keys.push(VK_SHIFT.0);
            }
            (r as u16) & 0xff
        }
        _ => return Err(format!("Unknown key \"{main}\".")),
    };
    keys.push(vk);
    Ok(keys)
}

pub fn press(t: &Takeover, keys: &[u16]) -> Result<(), String> {
    hands_off(t)?;
    let mut inputs: Vec<INPUT> = keys.iter().map(|k| key_input(*k, false)).collect();
    inputs.extend(keys.iter().rev().map(|k| key_input(*k, true)));
    send(&inputs);
    Ok(())
}

/// Types one character per input event with a human cadence: variable gaps from the speed preset, faster for
/// long text. Sent as one burst, Windows 11 Notepad mangled the text ("Hello smoke" became "Hello eeeee"), so
/// gaps keep a floor even at Fast. Passwords never reach here (hard-blocked before typing).
pub fn type_text(t: &Takeover, text: &str) -> Result<(), String> {
    let text = text.replace("\r\n", "\n");
    let delays = motion::typing_delays(text.chars().count(), pointer::speed(), text.len() as u64);
    let floor = match pointer::speed() {
        pointer::Speed::Fast => Duration::from_millis(8),
        _ => Duration::from_millis(12),
    };
    for (i, c) in text.chars().enumerate() {
        hands_off(t)?;
        let mut inputs = Vec::new();
        match c {
            '\n' => inputs.extend([key_input(VK_RETURN.0, false), key_input(VK_RETURN.0, true)]),
            '\t' => inputs.extend([key_input(VK_TAB.0, false), key_input(VK_TAB.0, true)]),
            _ => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    inputs.extend([unicode_input(*unit, false), unicode_input(*unit, true)]);
                }
            }
        }
        send(&inputs);
        thread::sleep(delays.get(i + 1).copied().unwrap_or(Duration::ZERO).max(floor));
    }
    Ok(())
}

/// Puts the user's cursor back where it was before Ottoman moved it for an action, if it is still at our target.
fn restore_cursor(saved: (i32, i32), at: (i32, i32)) {
    if cursor() == at {
        // SAFETY: cursor move back to the user's saved position.
        let _ = unsafe { SetCursorPos(saved.0, saved.1) };
    }
}

pub fn click(t: &Takeover, x: i32, y: i32, right: bool, double: bool) -> Result<(), String> {
    pointer::glide_wait(x, y);
    hands_off(t)?;
    thread::sleep(pointer::speed().hover_dwell() / 2); // settle on the target before pressing
    pointer::tap();
    let saved = cursor();
    // SAFETY: cursor move.
    unsafe { SetCursorPos(x, y) }.map_err(|e| e.message())?;
    let (down, up) = if right { (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP) } else { (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP) };
    let pair = [mouse_input(down, 0), mouse_input(up, 0)];
    send(&pair);
    if double {
        send(&pair);
    }
    restore_cursor(saved, (x, y));
    Ok(())
}

pub fn hover(t: &Takeover, x: i32, y: i32) -> Result<(), String> {
    pointer::glide_wait(x, y);
    hands_off(t)?;
    let saved = cursor();
    // SAFETY: cursor move.
    unsafe { SetCursorPos(x, y) }.map_err(|e| e.message())?;
    thread::sleep(pointer::speed().hover_dwell() + Duration::from_millis(260));
    restore_cursor(saved, (x, y));
    Ok(())
}

pub fn drag(t: &Takeover, from: (i32, i32), to: (i32, i32)) -> Result<(), String> {
    pointer::glide_wait(from.0, from.1);
    hands_off(t)?;
    pointer::glide_gentle(to.0, to.1, true);
    let saved = cursor();
    let speed = pointer::speed();
    // SAFETY: cursor moves and SendInput.
    unsafe {
        SetCursorPos(from.0, from.1).map_err(|e| e.message())?;
    }
    send(&[mouse_move_input(from.0, from.1)]);
    // Let the app see the pointer over the start point (hover/selection handles appear) before pressing.
    thread::sleep(speed.hover_dwell() + Duration::from_millis(120));
    hands_off(t)?;
    send(&[mouse_input(MOUSEEVENTF_LEFTDOWN, 0)]);
    // Press dwell: canvas apps register the grab on the press; moving instantly reads as a click.
    thread::sleep(speed.pacing() + Duration::from_millis(140));
    // Curved like a hand, gentle (no overshoot while holding), with real mouse-move events and a
    // slower cadence than a glide so the app tracks the drag instead of dropping it.
    let path = motion::path((from.0 as f32, from.1 as f32), (to.0 as f32, to.1 as f32), 3, true);
    let step_ms = match speed {
        pointer::Speed::Deliberate => 26,
        pointer::Speed::Balanced => 20,
        pointer::Speed::Fast => 14,
    };
    for (x, y) in path.samples(speed) {
        let (x, y) = (x.round() as i32, y.round() as i32);
        // SAFETY: cursor move.
        let _ = unsafe { SetCursorPos(x, y) };
        send(&[mouse_move_input(x, y)]);
        thread::sleep(Duration::from_millis(step_ms));
    }
    // Settle on the drop point before releasing, then dwell so the app commits the drop.
    send(&[mouse_move_input(to.0, to.1)]);
    thread::sleep(speed.pacing() + Duration::from_millis(120));
    send(&[mouse_input(MOUSEEVENTF_LEFTUP, 0)]);
    thread::sleep(speed.pacing() + Duration::from_millis(80));
    restore_cursor(saved, to);
    Ok(())
}
pub fn wheel(t: &Takeover, x: i32, y: i32, up: bool) -> Result<(), String> {
    pointer::glide_wait(x, y);
    hands_off(t)?;
    let saved = cursor();
    // SAFETY: cursor move and SendInput.
    unsafe { SetCursorPos(x, y) }.map_err(|e| e.message())?;
    send(&[mouse_input(MOUSEEVENTF_WHEEL, if up { 5 } else { -5 } * 120)]);
    restore_cursor(saved, (x, y));
    Ok(())
}

/// A lone Alt tap, which Windows counts as input so Ottoman may change the foreground window.
pub fn alt_tap() {
    send(&[key_input(VK_MENU.0, false), key_input(VK_MENU.0, true)]);
}

/// After an abort: lifts every modifier and mouse button, in case an action was cut off mid-press.
pub fn release_all() {
    // SAFETY: plain key-state queries.
    let held = |vk: VIRTUAL_KEY| unsafe { GetAsyncKeyState(vk.0 as i32) } < 0;
    let keys: Vec<INPUT> = [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN].into_iter().filter(|k| held(*k)).map(|k| key_input(k.0, true)).collect();
    send(&keys);
    if held(VK_LBUTTON) {
        send(&[mouse_input(MOUSEEVENTF_LEFTUP, 0)]);
    }
    if held(VK_RBUTTON) {
        send(&[mouse_input(MOUSEEVENTF_RIGHTUP, 0)]);
    }
}

pub fn cursor() -> (i32, i32) {
    let mut p = windows::Win32::Foundation::POINT::default();
    // SAFETY: query into a local POINT.
    let _ = unsafe { GetCursorPos(&mut p) };
    (p.x, p.y)
}

#[cfg(test)]
mod tests {
    #[test]
    fn modified_enter_is_a_send_chord() {
        for k in ["Control+Enter", "ctrl+enter", "Alt+Enter", "Meta+Return", "Control+Shift+Enter"] {
            assert!(modified_enter(k), "{k}");
        }
        for k in ["Enter", "Shift+Enter", "Control+S", "Tab"] {
            assert!(!modified_enter(k), "{k}");
        }
    }

    use super::*;

    #[test]
    fn parses_key_combos() {
        assert_eq!(parse_key("Control+Shift+S").unwrap(), vec![0x11, 0x10, b'S' as u16]);
        assert_eq!(parse_key("Enter").unwrap(), vec![0x0D]);
        assert_eq!(parse_key("Alt+F4").unwrap(), vec![0x12, 0x73]);
        assert_eq!(parse_key("ctrl+a").unwrap(), vec![0x11, b'A' as u16]);
        assert!(parse_key("Hyper+A").is_err());
        assert!(parse_key("").is_err());
    }

    #[test]
    fn window_chords_are_redirected_not_faked() {
        assert!(window_chord("Alt+Space+n").is_some());
        assert!(window_chord("Alt+Space").is_some());
        assert!(window_chord("Alt+Tab").is_some());
        assert!(window_chord("Alt+F4").is_some());
        assert!(window_chord("Meta+ArrowDown").is_some());
        assert!(window_chord("Win+D").is_some());
        assert!(window_chord("Control+S").is_none());
        assert!(window_chord("Enter").is_none());
        assert!(window_chord("Alt+ArrowLeft").is_none());
        assert!(window_chord("Alt+N").is_none());
    }
}
