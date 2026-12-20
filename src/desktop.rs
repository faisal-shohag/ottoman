//! Desktop app control over Windows UI Automation (UIA), shaped like the browser: a snapshot lists the target
//! window's controls with [ref] numbers, actions take a ref. UIA objects are COM objects, so one worker thread owns
//! all of them; async callers send it jobs. Background first: UIA patterns (Invoke, Toggle, Value...) act without
//! the real mouse. Next, window messages posted to the target window (`post_*`): the user's mouse and keyboard stay
//! put, and the result is checked in the next snapshot. Anything that still needs real input fails with `NEEDS_DRIVE`
//! unless Drive mode is allowed. Ottoman's pointer (`pointer`) glides to each control it acts on.

use std::{
    collections::{HashMap, HashSet},
    os::windows::process::CommandExt,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use serde::Deserialize;
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT, WPARAM},
        Graphics::Gdi::ScreenToClient,
        Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
        System::{
            Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx},
            Threading::{OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
        },
        UI::{
            Accessibility::*,
            Input::KeyboardAndMouse::{MAPVK_VK_TO_VSC, MapVirtualKeyW, VK_RETURN},
            WindowsAndMessaging::{
                EnumWindows, GA_ROOT, GUITHREADINFO, GetAncestor, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetWindowRect, GetWindowTextW,
                GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, IsZoomed, PostMessageW, SC_CLOSE, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE,
                SetForegroundWindow, ShowWindow, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL,
                WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSCOMMAND, WindowFromPoint,
            },
        },
    },
    core::BOOL,
};

use crate::{chrome::CREATE_NO_WINDOW, input, pointer, safety::Takeover};

const MAX_LINES: usize = 400;
const MAX_DEPTH: usize = 40;
/// Time for the app to react before the next snapshot; when it shows no change yet, `SLOW` more before calling it.
const SETTLE: Duration = Duration::from_millis(100);
const SLOW: Duration = Duration::from_millis(250);

/// Try window messages before real input (Settings: background clicks).
static BACKGROUND: AtomicBool = AtomicBool::new(true);

pub fn set_background(on: bool) {
    BACKGROUND.store(on, Ordering::SeqCst);
}

pub const NEEDS_DRIVE: &str = "NEEDS_DRIVE";

// Typing into these runs arbitrary commands or changes the system, and page text could talk the model into it.
const BLOCKED_EXACT: [&str; 11] =
    ["cmd", "mmc", "pwsh", "conhost", "consent", "regedit", "taskmgr", "openconsole", "windowsterminal", "wt", "credentialuibroker"];
const BLOCKED_WORDS: [&str; 5] = ["powershell", "command prompt", "terminal", "registry editor", "task manager"];

/// Whether an app (exe stem or Start menu name) is off limits for Ottoman.
pub fn blocked(name: &str) -> bool {
    let n = name.trim().to_lowercase();
    let n = n.strip_suffix(".exe").unwrap_or(&n);
    BLOCKED_EXACT.contains(&n) || BLOCKED_WORDS.iter().any(|w| n.contains(w))
}

#[derive(Clone, Debug, Default)]
pub struct AppSnap {
    pub window: String,
    pub exe: String,
    /// Changes when the target window changes; approvals are scoped to it.
    pub hwnd: isize,
    pub text: String,
    pub labels: HashMap<usize, String>,
    /// The window looked the same after the action as before it.
    pub unchanged: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Focused {
    pub name: String,
    /// Takes typed text (edit box or document), where Enter may send a message.
    pub text_entry: bool,
    pub password: bool,
}

struct State {
    uia: IUIAutomation,
    hwnd: HWND,
    title: String,
    exe: String,
    /// Controls in the latest snapshot by ref, with the name they had then.
    refs: HashMap<usize, (IUIAutomationElement, String)>,
    /// Ref numbers stay with a control (by UIA runtime id) across snapshots of the same window, because the model
    /// often sends several actions at once with refs from one snapshot; renumbering would shift them onto
    /// neighbouring controls (Calculator's C/CE swap turned "Five" into "Four").
    ids: HashMap<Vec<i32>, usize>,
    /// Text of the latest snapshot, to tell whether an action changed anything.
    last_text: String,
}

type Job = Box<dyn FnOnce(&mut Option<State>, &IUIAutomation) + Send>;

#[derive(Clone)]
pub struct Desktop {
    tx: mpsc::Sender<Job>,
    takeover: Arc<Takeover>,
}

fn err(e: windows::core::Error) -> String {
    e.message()
}

fn hwnd_of(h: isize) -> HWND {
    HWND(h as *mut _)
}

fn title_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    // SAFETY: reads the title into a local buffer.
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn current(state: &mut Option<State>) -> Result<&mut State, String> {
    let s = state.as_mut().ok_or("No app window chosen yet. Use focus with the app name first.")?;
    // SAFETY: plain query on a window handle.
    if !unsafe { IsWindow(Some(s.hwnd)) }.as_bool() {
        return Err(format!("The window \"{}\" is closed.", s.title));
    }
    Ok(s)
}

/// Exe file name of a window's process, whether it runs elevated, and its pid.
pub fn exe_and_elevation(h: isize) -> (String, bool, u32) {
    let hwnd = hwnd_of(h);
    // SAFETY: Win32 process queries with owned handles closed below.
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return (String::new(), true, pid) };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let exe = if QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).is_ok() {
            String::from_utf16_lossy(&buf[..len as usize]).rsplit('\\').next().unwrap_or_default().to_string()
        } else {
            String::new()
        };
        // A process running as administrator rejects input from Ottoman (UIPI) and usually its token too.
        let mut token = HANDLE::default();
        let elevated = if OpenProcessToken(process, TOKEN_QUERY, &mut token).is_ok() {
            let mut e = TOKEN_ELEVATION::default();
            let mut size = 0u32;
            let ok = GetTokenInformation(token, TokenElevation, Some(&mut e as *mut _ as *mut _), size_of::<TOKEN_ELEVATION>() as u32, &mut size).is_ok();
            let _ = CloseHandle(token);
            ok && e.TokenIsElevated != 0
        } else {
            true
        };
        let _ = CloseHandle(process);
        (exe, elevated && pid != std::process::id(), pid)
    }
}

/// Why Ottoman may not touch this window, if it may not.
pub fn refuse(h: isize, title: &str) -> Option<String> {
    let (exe, elevated, pid) = exe_and_elevation(h);
    if pid == std::process::id() {
        return Some("Ottoman cannot control its own window.".into());
    }
    if blocked(&exe) || blocked(title) {
        return Some(format!("\"{title}\" ({exe}) is a terminal or system tool. Ottoman is not allowed to control it; tell the user to do this themselves."));
    }
    elevated.then(|| format!("\"{title}\" runs as administrator, so Windows blocks Ottoman from controlling it."))
}

fn runtime_id(el: &IUIAutomationElement) -> Option<Vec<i32>> {
    // SAFETY: GetRuntimeId returns a one-dimensional SAFEARRAY of i32 that we read once and destroy.
    unsafe {
        let sa = el.GetRuntimeId().ok()?;
        if sa.is_null() {
            return None;
        }
        let a = &*sa;
        let id = std::slice::from_raw_parts(a.pvData as *const i32, a.rgsabound[0].cElements as usize).to_vec();
        let _ = windows::Win32::System::Ole::SafeArrayDestroy(sa);
        Some(id)
    }
}

fn clip(s: &str, n: usize) -> String {
    let s = s.replace(['\r', '\n'], " ");
    if s.chars().count() > n { s.chars().take(n - 1).collect::<String>() + "…" } else { s }
}

/// One snapshot line, or None for unnamed layout containers that only hold other controls.
fn describe(el: &IUIAutomationElement) -> Option<String> {
    // SAFETY: UIA property and pattern reads on the worker thread.
    unsafe {
        let name = el.CurrentName().map(|b| b.to_string()).unwrap_or_default();
        let ty = el.CurrentControlType().unwrap_or_default();
        let interactive = [
            UIA_ButtonControlTypeId,
            UIA_EditControlTypeId,
            UIA_DocumentControlTypeId,
            UIA_ComboBoxControlTypeId,
            UIA_CheckBoxControlTypeId,
            UIA_RadioButtonControlTypeId,
            UIA_MenuItemControlTypeId,
            UIA_ListItemControlTypeId,
            UIA_TabItemControlTypeId,
            UIA_TreeItemControlTypeId,
            UIA_HyperlinkControlTypeId,
            UIA_SliderControlTypeId,
            UIA_SpinnerControlTypeId,
            UIA_SplitButtonControlTypeId,
            UIA_DataItemControlTypeId,
        ]
        .contains(&ty);
        if name.trim().is_empty() && !interactive {
            return None;
        }
        let role = el.CurrentLocalizedControlType().map(|b| b.to_string()).unwrap_or_default();
        let mut line = format!("{role} \"{}\"", clip(name.trim(), 100));
        let password = el.CurrentIsPassword().unwrap_or_default().as_bool();
        if password {
            // Never read or typed into; the user fills passwords themselves.
            line += " password (blocked)";
        } else if let Ok(v) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) {
            let value = v.CurrentValue().map(|b| b.to_string()).unwrap_or_default();
            if !value.is_empty() && value != name {
                line += &format!(" value=\"{}\"", clip(&value, 200));
            }
            if v.CurrentIsReadOnly().is_ok_and(|r| r.as_bool()) {
                line += " readonly";
            }
        } else if ty == UIA_EditControlTypeId
            && let Ok(t) = el.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
        {
            // Some edits (Paint's text box) expose their text only through TextPattern; without it typing looks like a no-op.
            let value = t.DocumentRange().and_then(|r| r.GetText(201)).map(|b| b.to_string()).unwrap_or_default();
            if !value.trim().is_empty() && value != name {
                line += &format!(" value=\"{}\"", clip(value.trim(), 200));
            }
        }
        if !el.CurrentIsEnabled().unwrap_or(BOOL(1)).as_bool() {
            line += " disabled";
        }
        if el.CurrentHasKeyboardFocus().unwrap_or_default().as_bool() {
            line += " focused";
        }
        if let Ok(t) = el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
            && t.CurrentToggleState() == Ok(ToggleState_On)
        {
            line += " checked";
        }
        if let Ok(x) = el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId) {
            line += if x.CurrentExpandCollapseState() == Ok(ExpandCollapseState_Expanded) { " expanded" } else { " collapsed" };
        }
        if let Ok(s) = el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
            && s.CurrentIsSelected().unwrap_or_default().as_bool()
        {
            line += " selected";
        }
        Some(line)
    }
}

fn snapshot(s: &mut State) -> Result<AppSnap, String> {
    s.refs.clear();
    // SAFETY: UIA tree walk on the worker thread.
    let (root, walker) = unsafe { (s.uia.ElementFromHandle(s.hwnd).map_err(err)?, s.uia.ControlViewWalker().map_err(err)?) };
    let mut lines = Vec::new();
    let mut dropped = 0;
    let mut stack = vec![(root, 0usize)];
    while let Some((el, depth)) = stack.pop() {
        // SAFETY: as above.
        if depth > 0 && unsafe { el.CurrentIsOffscreen() }.unwrap_or_default().as_bool() {
            continue;
        }
        if depth > 0
            && let Some(line) = describe(&el)
        {
            if lines.len() >= MAX_LINES {
                dropped += 1;
            } else {
                // SAFETY: as above.
                let name = unsafe { el.CurrentName() }.map(|b| b.to_string()).unwrap_or_default();
                let next = s.ids.len() + 1;
                // Controls without a runtime id (rare) are keyed by their place in this snapshot.
                let id = runtime_id(&el).unwrap_or_else(|| vec![i32::MIN, lines.len() as i32]);
                let r = *s.ids.entry(id).or_insert(next);
                s.refs.insert(r, (el.clone(), name));
                lines.push(format!("{}[{r}] {line}", "  ".repeat(depth - 1)));
            }
        }
        if depth >= MAX_DEPTH {
            continue;
        }
        let mut children = Vec::new();
        // SAFETY: as above.
        let mut child = unsafe { walker.GetFirstChildElement(&el) }.ok();
        while let Some(c) = child {
            child = unsafe { walker.GetNextSiblingElement(&c) }.ok();
            children.push((c, depth + 1));
        }
        stack.extend(children.into_iter().rev());
    }
    if dropped > 0 {
        lines.push(format!("… {dropped} more controls not shown"));
    }
    let labels = s.refs.iter().map(|(r, (_, name))| (*r, name.clone())).collect();
    let text = format!("Window \"{}\" ({}):\n{}", s.title, s.exe, lines.join("\n"));
    s.last_text = text.clone();
    Ok(AppSnap { window: s.title.clone(), exe: s.exe.clone(), hwnd: s.hwnd.0 as isize, text, labels, unchanged: false })
}

/// The element for a ref, refused if the app changed it since the snapshot (stale refs act on the wrong thing).
fn element(s: &State, index: usize) -> Result<IUIAutomationElement, String> {
    let (el, name) = s
        .refs
        .get(&index)
        .ok_or_else(|| format!("Ref {index} is not in the latest window snapshot (that control is gone). Use the refs from the latest view."))?;
    // SAFETY: UIA property read on the worker thread.
    match unsafe { el.CurrentName() } {
        Ok(now) if now == name.as_str() => Ok(el.clone()),
        _ => Err(format!("The app changed since the snapshot (ref {index} \"{name}\" is gone or renamed). Use the refs from the latest view.")),
    }
}

fn is_password(el: &IUIAutomationElement) -> bool {
    // SAFETY: UIA property read on the worker thread.
    unsafe { el.CurrentIsPassword() }.unwrap_or_default().as_bool()
}

fn focus_window(hwnd: HWND, title: &str) -> Result<(), String> {
    // SAFETY: Win32 window calls.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        if GetForegroundWindow() == hwnd {
            return Ok(());
        }
        let _ = SetForegroundWindow(hwnd);
        if GetForegroundWindow() != hwnd {
            // Windows only lets the app that got the last input change the foreground; a lone Alt tap counts as input.
            input::alt_tap();
            let _ = SetForegroundWindow(hwnd);
        }
        thread::sleep(Duration::from_millis(100));
        if GetForegroundWindow() != hwnd {
            return Err(format!(
                "Windows did not let Ottoman bring \"{title}\" to the front, so keys and clicks would go elsewhere. Ask the user to click the window once."
            ));
        }
    }
    Ok(())
}

fn centre(el: &IUIAutomationElement) -> Result<(i32, i32), String> {
    // SAFETY: UIA property read on the worker thread.
    let r = unsafe { el.CurrentBoundingRectangle() }.map_err(err)?;
    if r.right <= r.left || r.bottom <= r.top {
        return Err("That control has no size on screen (hidden or scrolled away).".into());
    }
    Ok(((r.left + r.right) / 2, (r.top + r.bottom) / 2))
}

struct Agile(IUIAutomationElement);
// SAFETY: UIA client objects are free-threaded in the multithreaded apartment.
unsafe impl Send for Agile {}

/// UIA's no-mouse click. Some apps answer Invoke only after a modal dialog it opened closes, so it runs on a
/// helper thread and the worker moves on after a short wait. Returns false when the control has no such pattern.
fn uia_click(el: &IUIAutomationElement) -> bool {
    // SAFETY: UIA pattern calls; COM initialised in the MTA on the helper thread too.
    unsafe {
        if let Ok(t) = el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId) {
            return t.Toggle().is_ok();
        }
        if el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId).is_ok() {
            let (tx, rx) = mpsc::channel();
            let a = Agile(el.clone());
            thread::spawn(move || {
                let a = a;
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let ok = a.0.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId).and_then(|p| p.Invoke()).is_ok();
                let _ = tx.send(ok);
            });
            return rx.recv_timeout(Duration::from_secs(2)).unwrap_or(true);
        }
        if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId) {
            return p.Select().is_ok();
        }
        if let Ok(p) = el.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId) {
            return if p.CurrentExpandCollapseState() == Ok(ExpandCollapseState_Expanded) { p.Collapse() } else { p.Expand() }.is_ok();
        }
    }
    false
}

const CHROME_DEBUG_DIALOG_TITLE: &str = "Allow remote debugging?";
const CHROME_DEBUG_ALLOW_BUTTON: &str = "Allow";
const CHROME_DEBUG_SETTLE: Duration = Duration::from_millis(1000);

/// Only Chrome's own modal with this exact title counts, so a page title or another app's dialog is ignored.
fn is_chrome_debug_dialog(title: &str, exe: &str) -> bool {
    title.eq_ignore_ascii_case(CHROME_DEBUG_DIALOG_TITLE) && exe.eq_ignore_ascii_case("chrome.exe")
}

fn debug_dialog_windows() -> Vec<HWND> {
    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` is the Vec passed below; the callback runs only during `EnumWindows`.
        let out = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
        if unsafe { IsWindowVisible(hwnd) }.as_bool() && title_of(hwnd).eq_ignore_ascii_case(CHROME_DEBUG_DIALOG_TITLE) {
            out.push(hwnd);
        }
        BOOL(1)
    }
    let mut out = Vec::new();
    // SAFETY: callback writes into `out` for the duration of the call.
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&mut out as *mut _ as isize)) };
    out
}

fn find_button(el: &IUIAutomationElement, walker: &IUIAutomationTreeWalker, name: &str, depth: usize) -> Option<IUIAutomationElement> {
    if depth > 20 {
        return None;
    }
    // SAFETY: UIA properties and tree walker belong to the helper thread that created `uia`.
    unsafe {
        if el.CurrentControlType().ok() == Some(UIA_ButtonControlTypeId)
            && el.CurrentName().ok().is_some_and(|n| n.to_string().trim().eq_ignore_ascii_case(name))
        {
            return Some(el.clone());
        }
        let mut child = walker.GetFirstChildElement(el).ok();
        while let Some(c) = child {
            if let Some(found) = find_button(&c, walker, name, depth + 1) {
                return Some(found);
            }
            child = walker.GetNextSiblingElement(&c).ok();
        }
    }
    None
}

/// While Ottoman's own CDP handshake waits, Chrome shows "Allow remote debugging?" on each new connection.
/// Click Allow with UIA, stopping when the handshake finishes (`stop`) or after `timeout`.
pub(crate) fn approve_chrome_debugging(stop: Arc<AtomicBool>, timeout: Duration) {
    // SAFETY: COM and UIA are initialised once on this helper thread, which owns the objects until it exits.
    let uia: IUIAutomation = unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        match CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) {
            Ok(u) => u,
            Err(_) => return,
        }
    };
    let Ok(walker) = (unsafe { uia.ControlViewWalker() }) else { return };
    let deadline = Instant::now() + timeout;
    let mut seen: HashMap<isize, Instant> = HashMap::new();
    let mut clicked: HashSet<isize> = HashSet::new();
    let mut logged = false;
    while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
        let dialogs = debug_dialog_windows();
        let current: HashSet<isize> = dialogs.iter().map(|w| w.0 as isize).collect();
        seen.retain(|h, _| current.contains(h));
        clicked.retain(|h| current.contains(h));
        for hwnd in dialogs {
            let h = hwnd.0 as isize;
            if clicked.contains(&h) {
                continue;
            }
            let (exe, _, _) = exe_and_elevation(h);
            if !is_chrome_debug_dialog(&title_of(hwnd), &exe) {
                continue;
            }
            // Chrome can expose the dialog while its Allow button still ignores Invoke; let the modal settle.
            let first = seen.entry(h).or_insert_with(Instant::now);
            if first.elapsed() < CHROME_DEBUG_SETTLE {
                continue;
            }
            // SAFETY: UIA call on this thread's object.
            let Ok(root) = (unsafe { uia.ElementFromHandle(hwnd) }) else { continue };
            let Some(allow) = find_button(&root, &walker, CHROME_DEBUG_ALLOW_BUTTON, 0) else { continue };
            // SAFETY: UIA calls on this thread's objects. Chrome's Allow button supports InvokePattern and
            // returns immediately, so call it on this thread rather than through `uia_click`'s helper thread.
            let ok = unsafe { allow.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId).and_then(|p| p.Invoke()).is_ok() };
            clicked.insert(h);
            if ok {
                if !logged {
                    tracing::info!("accepted Chrome's remote debugging prompt");
                    logged = true;
                }
                tracing::debug!(hwnd = h, "invoked Chrome remote debugging Allow button");
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Background typing: set the value of an editable control through ValuePattern. Only used when replacing the
/// whole value (clear, or the field is empty); false when the control does not allow it.
fn uia_set_value(el: &IUIAutomationElement, text: &str, clear: bool) -> bool {
    // SAFETY: UIA pattern calls on the worker thread.
    unsafe {
        let Ok(v) = el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) else { return false };
        if v.CurrentIsReadOnly().is_ok_and(|r| r.as_bool()) {
            return false;
        }
        let empty = v.CurrentValue().map(|b| b.is_empty()).unwrap_or(false);
        if !clear && !empty {
            return false;
        }
        v.SetValue(&windows::core::BSTR::from(text)).is_ok()
    }
}

pub fn window_rect(h: isize) -> Result<(i32, i32, i32, i32), String> {
    let mut r = RECT::default();
    // SAFETY: plain query into a local RECT.
    unsafe { GetWindowRect(hwnd_of(h), &mut r) }.map_err(err)?;
    Ok((r.left, r.top, r.right - r.left, r.bottom - r.top))
}

/// Screen point for a 0-1000 grid point on a window screenshot padded to a square of its longest side.
pub fn grid_to_screen(rect: (i32, i32, i32, i32), x: f64, y: f64) -> Result<(i32, i32), String> {
    let (left, top, w, h) = rect;
    let side = w.max(h) as f64;
    let (px, py) = (x / 1000.0 * side, y / 1000.0 * side);
    // Near-edge misses clamp onto the window instead of costing a re-observe.
    let slack = side * 0.02;
    if px >= -slack && px < w as f64 + slack && py >= -slack && py < h as f64 + slack {
        return Ok((left + px.clamp(0.0, (w - 1).max(0) as f64) as i32, top + py.clamp(0.0, (h - 1).max(0) as f64) as i32));
    }
    Err(format!(
        "That point is outside the window, in the black padding of the square-padded screenshot. For this window the valid grid is x 0-{:.0}, y 0-{:.0} (the content does not fill the square); pick a point inside that range, preferring a ref when one exists.",
        w as f64 / side * 1000.0,
        h as f64 / side * 1000.0
    ))
}

/// Snapshot after an action: soon if the window already changed, else after a little more time; `unchanged` says
/// it still looks the same.
fn settled(s: &mut State) -> Result<AppSnap, String> {
    let before = s.last_text.clone();
    thread::sleep(SETTLE);
    let snap = snapshot(s)?;
    if snap.text != before {
        return Ok(snap);
    }
    thread::sleep(SLOW);
    let snap = snapshot(s)?;
    Ok(AppSnap { unchanged: snap.text == before, ..snap })
}

// MK_* button flags for mouse-message wParams.
const MK_LBUTTON: usize = 0x0001;
const MK_RBUTTON: usize = 0x0002;

fn lparam_point(x: i32, y: i32) -> LPARAM {
    LPARAM((((y as u16) as u32) << 16 | (x as u16) as u32) as isize)
}

/// Windows that ignore posted mouse input (Chromium, UWP/WinUI): use real input for them.
fn ignores_posted(h: HWND) -> bool {
    let mut buf = [0u16; 128];
    // SAFETY: reads the class name into a local buffer.
    let n = unsafe { GetClassNameW(h, &mut buf) };
    let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
    ["Chrome_", "CoreWindow", "InputSite", "DesktopChildSiteBridge", "MozillaWindow"].iter().any(|c| class.contains(c))
}

/// The child window of `top` under screen point (x, y), if `top` is really there (not covered by another window).
fn window_at(top: HWND, x: i32, y: i32) -> Option<HWND> {
    // SAFETY: plain window queries.
    unsafe {
        let h = WindowFromPoint(POINT { x, y });
        (!h.is_invalid() && GetAncestor(h, GA_ROOT) == top && !ignores_posted(h)).then_some(h)
    }
}

/// Posts a click at screen point (x, y) to the target's window there. False when it cannot be posted.
fn post_click(top: HWND, x: i32, y: i32, right: bool, double: bool) -> bool {
    let Some(h) = window_at(top, x, y) else { return false };
    let mut p = POINT { x, y };
    // SAFETY: coordinate conversion and messages posted to a window of the target app.
    unsafe {
        let _ = ScreenToClient(h, &mut p);
        let at = lparam_point(p.x, p.y);
        let (down, up, held) = if right { (WM_RBUTTONDOWN, WM_RBUTTONUP, MK_RBUTTON) } else { (WM_LBUTTONDOWN, WM_LBUTTONUP, MK_LBUTTON) };
        let post = |m, w: usize| PostMessageW(Some(h), m, WPARAM(w), at).is_ok();
        let mut ok = post(WM_MOUSEMOVE, 0) && post(down, held) && post(up, 0);
        if double && ok {
            ok = post(WM_LBUTTONDBLCLK, MK_LBUTTON) && post(WM_LBUTTONUP, 0);
        }
        ok
    }
}

/// Posts mouse-wheel notches at screen point (x, y) to the target's window there.
fn post_wheel(top: HWND, x: i32, y: i32, up: bool) -> bool {
    let Some(h) = window_at(top, x, y) else { return false };
    let delta = if up { 5 * 120 } else { -5 * 120 } as i16;
    // SAFETY: a message posted to a window of the target app; wheel messages carry screen coordinates.
    unsafe { PostMessageW(Some(h), WM_MOUSEWHEEL, WPARAM(((delta as u16 as u32) << 16) as usize), lparam_point(x, y)).is_ok() }
}

/// Posts one key without modifiers (Enter, Tab, Escape, arrows...) to the focused control of the target's thread.
/// Modifier chords need the real keyboard state, so they are not posted.
fn post_key(top: HWND, keys: &[u16]) -> bool {
    let [vk] = keys else { return false };
    // SAFETY: thread and focus queries, then messages posted to a window of the target app.
    unsafe {
        let thread = GetWindowThreadProcessId(top, None);
        let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        let h = if GetGUIThreadInfo(thread, &mut info).is_ok() && !info.hwndFocus.is_invalid() { info.hwndFocus } else { top };
        if GetAncestor(h, GA_ROOT) != top || ignores_posted(h) {
            return false;
        }
        let scan = MapVirtualKeyW(*vk as u32, MAPVK_VK_TO_VSC);
        let down = LPARAM((1 | (scan << 16)) as isize);
        let up = LPARAM((1 | (scan << 16) | (0b11 << 30)) as isize);
        PostMessageW(Some(h), WM_KEYDOWN, WPARAM(*vk as usize), down).is_ok() && PostMessageW(Some(h), WM_KEYUP, WPARAM(*vk as usize), up).is_ok()
    }
}

/// Tries `post` (background input), keeping it when the window changed. None: real input is needed instead.
// shortcut: a posted action whose effect UIA cannot see (drawing on a canvas) is repeated with real input; upgrade
// to a pixel diff of the window if that bites.
fn try_posted(s: &mut State, post: impl FnOnce(HWND) -> bool) -> Result<Option<AppSnap>, String> {
    if !BACKGROUND.load(Ordering::SeqCst) || !post(s.hwnd) {
        return Ok(None);
    }
    let snap = settled(s)?;
    if snap.unchanged {
        tracing::info!("posted input changed nothing in \"{}\"; using real input", s.title);
        return Ok(None);
    }
    Ok(Some(snap))
}

fn need_drive(drive: bool) -> Result<(), String> {
    if drive { Ok(()) } else { Err(NEEDS_DRIVE.into()) }
}

impl Desktop {
    pub fn start(takeover: Arc<Takeover>) -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        thread::spawn(move || {
            // SAFETY: COM init and object creation on this thread, which owns every UIA object for its lifetime.
            let uia: IUIAutomation = unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                match CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) {
                    Ok(u) => u,
                    Err(e) => return tracing::error!("UI Automation unavailable: {e}"),
                }
            };
            let mut state: Option<State> = None;
            for job in rx {
                job(&mut state, &uia);
            }
        });
        Self { tx, takeover }
    }

    async fn run<T: Send + 'static>(&self, f: impl FnOnce(&mut Option<State>, &IUIAutomation) -> Result<T, String> + Send + 'static) -> Result<T, String> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx.send(Box::new(move |s, u| drop(tx.send(f(s, u))))).map_err(|_| "Desktop control is not running.".to_string())?;
        rx.await.map_err(|_| "Desktop control stopped.".to_string())?
    }

    /// Makes `hwnd` the target window (refused for blocked, elevated or own windows) and lists its controls.
    /// Refs are kept when it already was the target.
    pub async fn target(&self, hwnd: isize) -> Result<AppSnap, String> {
        self.run(move |state, uia| {
            let h = hwnd_of(hwnd);
            if state.as_ref().is_none_or(|s| s.hwnd != h) {
                let title = title_of(h);
                if let Some(why) = refuse(hwnd, &title) {
                    return Err(why);
                }
                let (exe, _, _) = exe_and_elevation(hwnd);
                *state = Some(State { uia: uia.clone(), hwnd: h, title, exe, refs: HashMap::new(), ids: HashMap::new(), last_text: String::new() });
            }
            snapshot(current(state)?)
        })
        .await
    }

    /// Re-reads the current target window.
    pub async fn snapshot(&self) -> Result<AppSnap, String> {
        self.run(|state, _| snapshot(current(state)?)).await
    }

    /// Brings the target window to the front (real input needs it there).
    pub async fn front(&self) -> Result<(), String> {
        self.run(|state, _| {
            let s = current(state)?;
            focus_window(s.hwnd, &s.title)
        })
        .await
    }

    pub async fn click(&self, index: usize, right: bool, double: bool, drive: bool) -> Result<AppSnap, String> {
        let t = self.takeover.clone();
        self.run(move |state, _| {
            let s = current(state)?;
            let el = element(s, index)?;
            let at = centre(&el);
            if let Ok((x, y)) = at {
                pointer::glide_wait(x, y);
            }
            if !(right || double) && uia_click(&el) {
                pointer::tap();
                return settled(s);
            }
            let (x, y) = at?;
            pointer::tap();
            if let Some(snap) = try_posted(s, |h| post_click(h, x, y, right, double))? {
                return Ok(snap);
            }
            need_drive(drive)?;
            focus_window(s.hwnd, &s.title)?;
            input::click(&t, x, y, right, double)?;
            settled(s)
        })
        .await
    }

    /// A click at a screen point in the target window: posted first, real input if that changed nothing.
    pub async fn click_at(&self, x: i32, y: i32, right: bool, double: bool, drive: bool) -> Result<AppSnap, String> {
        let t = self.takeover.clone();
        self.run(move |state, _| {
            let s = current(state)?;
            pointer::glide_wait(x, y);
            pointer::tap();
            if let Some(snap) = try_posted(s, |h| post_click(h, x, y, right, double))? {
                return Ok(snap);
            }
            need_drive(drive)?;
            focus_window(s.hwnd, &s.title)?;
            input::click(&t, x, y, right, double)?;
            settled(s)
        })
        .await
    }

    pub async fn type_text(&self, index: usize, text: String, clear: bool, submit: bool, drive: bool) -> Result<AppSnap, String> {
        let t = self.takeover.clone();
        self.run(move |state, _| {
            let s = current(state)?;
            let el = element(s, index)?;
            if is_password(&el) {
                return Err("That is a password field. Ottoman never types passwords; ask the user to type it themselves.".into());
            }
            if let Ok((x, y)) = centre(&el) {
                pointer::glide_wait(x, y);
            }
            let multiline = text.contains('\n');
            if submit || multiline || !uia_set_value(&el, &text, clear) {
                need_drive(drive)?;
                focus_window(s.hwnd, &s.title)?;
                // SAFETY: UIA focus call on the worker thread.
                if unsafe { el.SetFocus() }.is_err() {
                    let (x, y) = centre(&el)?;
                    input::click(&t, x, y, false, false)?;
                }
                if clear {
                    input::press(&t, &[windows::Win32::UI::Input::KeyboardAndMouse::VK_CONTROL.0, b'A' as u16])?;
                    input::press(&t, &[windows::Win32::UI::Input::KeyboardAndMouse::VK_DELETE.0])?;
                }
                input::type_text(&t, &text)?;
                if submit {
                    input::press(&t, &[VK_RETURN.0])?;
                }
            }
            settled(s)
        })
        .await
    }

    pub async fn key(&self, key: String, drive: bool) -> Result<AppSnap, String> {
        let keys = input::parse_key(&key)?;
        let t = self.takeover.clone();
        self.run(move |state, _| {
            let s = current(state)?;
            if let Some(snap) = try_posted(s, |h| post_key(h, &keys))? {
                return Ok(snap);
            }
            need_drive(drive)?;
            focus_window(s.hwnd, &s.title)?;
            input::press(&t, &keys)?;
            settled(s)
        })
        .await
    }

    /// The focused control in the target window, to gate a risky Enter and hide frames over password fields.
    pub async fn focused(&self) -> Result<Focused, String> {
        self.run(|state, uia| {
            current(state)?;
            // SAFETY: UIA focus query on the worker thread.
            let Ok(el) = (unsafe { uia.GetFocusedElement() }) else { return Ok(Focused::default()) };
            let name = unsafe { el.CurrentName() }.map(|b| b.to_string()).unwrap_or_default();
            let ty = unsafe { el.CurrentControlType() }.unwrap_or_default();
            Ok(Focused { name, text_entry: ty == UIA_EditControlTypeId || ty == UIA_DocumentControlTypeId, password: is_password(&el) })
        })
        .await
    }

    pub async fn scroll(&self, index: Option<usize>, up: bool, drive: bool) -> Result<AppSnap, String> {
        let t = self.takeover.clone();
        self.run(move |state, _| {
            let s = current(state)?;
            let (x, y) = match index {
                Some(i) => centre(&element(s, i)?)?,
                None => {
                    let (l, top, w, h) = window_rect(s.hwnd.0 as isize)?;
                    (l + w / 2, top + h / 2)
                }
            };
            pointer::glide_wait(x, y);
            if let Some(snap) = try_posted(s, |h| post_wheel(h, x, y, up))? {
                return Ok(snap);
            }
            need_drive(drive)?;
            focus_window(s.hwnd, &s.title)?;
            input::wheel(&t, x, y, up)?;
            settled(s)
        })
        .await
    }

    /// Screen centre of a ref, for pointer actions (hover, drag).
    pub async fn point(&self, index: usize) -> Result<(i32, i32), String> {
        self.run(move |state, _| centre(&element(current(state)?, index)?)).await
    }

    /// Screen rectangle (left, top, width, height) of a ref, for annotations around a control.
    pub async fn rect(&self, index: usize) -> Result<(i32, i32, i32, i32), String> {
        self.run(move |state, _| {
            let el = element(current(state)?, index)?;
            // SAFETY: UIA property read on the worker thread.
            let r = unsafe { el.CurrentBoundingRectangle() }.map_err(err)?;
            if r.right <= r.left || r.bottom <= r.top {
                return Err("That control has no size on screen (hidden or scrolled away).".into());
            }
            Ok((r.left, r.top, r.right - r.left, r.bottom - r.top))
        })
        .await
    }

    /// Runs real pointer input in the target window, then re-reads it.
    pub async fn pointer(&self, f: impl FnOnce(&Takeover) -> Result<(), String> + Send + 'static) -> Result<AppSnap, String> {
        let t = self.takeover.clone();
        self.run(move |state, _| {
            let s = current(state)?;
            focus_window(s.hwnd, &s.title)?;
            f(&t)?;
            settled(s)
        })
        .await
    }
}

/// A visible top-level window.
#[derive(Clone, Debug)]
pub struct Win {
    pub hwnd: isize,
    pub title: String,
    pub app: String,
    pub focused: bool,
}

/// Visible (not minimized) titled windows, front to back.
pub fn windows() -> Result<Vec<Win>, String> {
    let mut list: Vec<(i32, Win)> = xcap::Window::all()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|w| !w.is_minimized().unwrap_or(true) && !w.title().unwrap_or_default().is_empty())
        .map(|w| {
            (
                w.z().unwrap_or(0),
                Win {
                    hwnd: w.id().unwrap_or(0) as isize,
                    title: w.title().unwrap_or_default(),
                    app: w.app_name().unwrap_or_default(),
                    focused: w.is_focused().unwrap_or(false),
                },
            )
        })
        .collect();
    list.sort_by_key(|(z, _)| -z);
    Ok(list.into_iter().map(|(_, w)| w).collect())
}

pub fn foreground() -> isize {
    // SAFETY: plain query.
    unsafe { GetForegroundWindow() }.0 as isize
}

/// The foreground window, or 0 when it is one of Ottoman's own (pill, panel, approval card): those come and go
/// during a task while the user's app stays the same.
pub fn foreground_other() -> isize {
    let h = foreground();
    let mut pid = 0u32;
    // SAFETY: plain query on a window handle (a stale one just yields pid 0).
    unsafe { GetWindowThreadProcessId(hwnd_of(h), Some(&mut pid)) };
    if pid == std::process::id() { 0 } else { h }
}

/// Whether the foreground window is off limits (blocked app, elevated, or Ottoman itself): the live frame
/// streamer must not capture it either.
pub fn foreground_blocked() -> bool {
    let h = foreground();
    h == 0 || refuse(h, &window_title(h)).is_some()
}

/// Whether the currently focused control anywhere is a password field, asked fresh from UI Automation. The frame
/// streamer checks this before every capture, so a password field focused mid-task stops the stream even if the
/// last observation predates it. Runs on a blocking thread; COM is initialised for that thread each call.
pub fn focused_is_password() -> bool {
    // SAFETY: COM/UIA calls on this thread; every result is checked and objects drop before returning.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(uia) = CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER) else {
            return true; // Cannot tell: refuse capture rather than risk a password field.
        };
        match uia.GetFocusedElement() {
            Ok(el) => is_password(&el),
            Err(_) => false,
        }
    }
}

/// Title of a window handle, bounded to 512 UTF-16 units.
pub fn window_title(h: isize) -> String {
    title_of(hwnd_of(h))
}

/// Index of the best case-insensitive match for `query` in `names`: exact, then prefix, then substring.
pub fn best_match<S: AsRef<str>>(names: &[S], query: &str) -> Option<usize> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return None;
    }
    let names: Vec<String> = names.iter().map(|n| n.as_ref().to_lowercase()).collect();
    names.iter().position(|n| *n == q).or_else(|| names.iter().position(|n| n.starts_with(&q))).or_else(|| names.iter().position(|n| n.contains(&q)))
}

/// Visible window whose title or app name best matches `query`.
pub fn find_window(query: &str) -> Result<Win, String> {
    let list = windows()?;
    let titles: Vec<&str> = list.iter().map(|w| w.title.as_str()).collect();
    let apps: Vec<&str> = list.iter().map(|w| w.app.as_str()).collect();
    let i = best_match(&titles, query)
        .or_else(|| best_match(&apps, query))
        .ok_or_else(|| format!("No visible window matches \"{query}\" (minimized windows are skipped). Open windows: {}", titles.join("; ")))?;
    Ok(list[i].clone())
}

/// A window matching `query` (or `alt`) that is not in `before`: the one an app just opened, even when the user
/// already has a window of the same app.
pub fn find_new_window(query: &str, alt: &str, before: &[isize]) -> Option<Win> {
    let list: Vec<Win> = windows().ok()?.into_iter().filter(|w| !before.contains(&w.hwnd)).collect();
    let titles: Vec<&str> = list.iter().map(|w| w.title.as_str()).collect();
    let apps: Vec<&str> = list.iter().map(|w| w.app.as_str()).collect();
    let i = [query, alt].iter().find_map(|q| best_match(&titles, q).or_else(|| best_match(&apps, q)))?;
    Some(list[i].clone())
}

/// Brings a window to the front.
pub fn bring_front(w: &Win) -> Result<(), String> {
    focus_window(hwnd_of(w.hwnd), &w.title)
}

/// Captures one window as an image.
pub fn capture_window(hwnd: isize) -> Result<image::RgbaImage, String> {
    let w = xcap::Window::all().map_err(|e| e.to_string())?.into_iter().find(|w| w.id().ok() == Some(hwnd as u32)).ok_or("The window is gone.")?;
    w.capture_image().map_err(|e| format!("Window capture failed: {e}"))
}

/// Captures the primary monitor.
pub fn capture_screen() -> Result<image::RgbaImage, String> {
    let monitors = xcap::Monitor::all().map_err(|e| e.to_string())?;
    let m = monitors.iter().find(|m| m.is_primary().unwrap_or(false)).or(monitors.first()).ok_or("No monitor found")?;
    m.capture_image().map_err(|e| format!("Screen capture failed: {e}"))
}

/// Minimizes or maximizes one window and verifies the window actually changed state, so callers never
/// claim success for a window that stayed put (the fake Alt+Space+n minimize in the smoke test).
pub fn show_window(query: &str, minimize: bool) -> Result<String, String> {
    let w = if query.trim().is_empty() {
        // "Minimize this": the foreground window.
        let fg = foreground();
        windows()?.into_iter().find(|w| w.hwnd == fg).ok_or("No foreground window to minimize or maximize; name the window.")?
    } else {
        find_window(query)?
    };
    if let Some(why) = refuse(w.hwnd, &w.title) {
        return Err(why);
    }
    let hwnd = hwnd_of(w.hwnd);
    // SAFETY: Win32 window calls on a handle from EnumWindows; invalid handles just fail.
    unsafe {
        let _ = ShowWindow(hwnd, if minimize { SW_MINIMIZE } else { SW_MAXIMIZE });
        thread::sleep(Duration::from_millis(180));
        let done = if minimize { IsIconic(hwnd).as_bool() } else { IsZoomed(hwnd).as_bool() };
        if !done {
            return Err(format!(
                "Tried to {} \"{}\", but the window did not {} (it may refuse resizing). Say so honestly; do not claim it worked.",
                if minimize { "minimize" } else { "maximize" },
                w.title,
                if minimize { "minimize" } else { "maximize" }
            ));
        }
    }
    Ok(w.title)
}

/// Closes one window like clicking its X (SC_CLOSE), so apps still ask to save unsaved work.
pub fn close_window(query: &str) -> Result<String, String> {
    let w = find_window(query)?;
    if let Some(why) = refuse(w.hwnd, &w.title) {
        return Err(why);
    }
    // SC_CLOSE is what the title bar's X sends; Store app frames ignore a bare WM_CLOSE.
    // SAFETY: posting a message to a window handle; an invalid handle just makes the call fail.
    unsafe { PostMessageW(Some(hwnd_of(w.hwnd)), WM_SYSCOMMAND, WPARAM(SC_CLOSE as usize), LPARAM(0)) }.map_err(|_| format!("Could not close {}.", w.title))?;
    Ok(w.title)
}

#[derive(Deserialize)]
struct StartApp {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "AppID")]
    app_id: String,
}

/// Launches a Start menu app by name. Only Start menu entries, never arbitrary paths or commands, so page text
/// cannot make the model run something else.
/// Common spoken aliases for Start menu app names (voice models often say these).
const ALIASES: &[(&str, &str)] = &[
    ("painter", "Paint"),
    ("paint", "Paint"),
    ("mspaint", "Paint"),
    ("ms paint", "Paint"),
    ("notepad", "Notepad"),
    ("calc", "Calculator"),
    ("calculator", "Calculator"),
    ("explorer", "File Explorer"),
    ("browser", "Google Chrome"),
    ("chrome", "Google Chrome"),
    ("word", "Word"),
    ("excel", "Excel"),
    ("powerpoint", "PowerPoint"),
];

fn alias(name: &str) -> Option<&'static str> {
    ALIASES.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| *v)
}

/// Start menu entry for a spoken app name; known aliases win over fuzzy matches so "chrome" is Google Chrome,
/// not an unrelated shortcut such as "chrome-mv3".
fn app_index(names: &[&str], name: &str) -> Option<usize> {
    alias(name).and_then(|a| best_match(names, a)).or_else(|| best_match(names, name))
}

pub fn open_app(name: &str) -> Result<String, String> {
    let name = name.trim().trim_matches(['"', '\'']).trim();
    let out = Command::new("powershell")
        .args(["-NoProfile", "-Command", "[Console]::OutputEncoding=[Text.Encoding]::UTF8; ConvertTo-Json -Compress -InputObject @(Get-StartApps)"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Cannot list apps: {e}"))?;
    let apps: Vec<StartApp> = serde_json::from_slice(&out.stdout).map_err(|e| format!("Cannot list apps: {e}"))?;
    // Stray shortcuts whose AppID is a folder open File Explorer instead of an app.
    let apps: Vec<StartApp> = apps.into_iter().filter(|a| !std::path::Path::new(&a.app_id).is_dir()).collect();
    let names: Vec<&str> = apps.iter().map(|a| a.name.as_str()).collect();
    let i = app_index(&names, name);
    let app = &apps[i.ok_or_else(|| format!("No app named \"{name}\" in the Start menu."))?];
    let exe = app.app_id.rsplit('\\').next().unwrap_or_default();
    if blocked(name) || blocked(&app.name) || blocked(exe) {
        return Err(format!("{} is a terminal or system tool. Ottoman is not allowed to open or control it; tell the user to do this themselves.", app.name));
    }
    Command::new("explorer").arg(format!("shell:AppsFolder\\{}", app.app_id)).spawn().map_err(|e| format!("Failed to open {}: {e}", app.name))?;
    Ok(app.name.clone())
}

// ---- Perception watcher: UIA focus/structure events + foreground switches -> perception bus ----

use crate::perception::{Bus, Delta, Kind, Source};

/// Short word for a UIA control type, for focus deltas ("focus moved to button \"Save\"").
fn control_word(ty: UIA_CONTROLTYPE_ID) -> &'static str {
    if ty == UIA_ButtonControlTypeId {
        "button"
    } else if ty == UIA_EditControlTypeId {
        "text box"
    } else if ty == UIA_DocumentControlTypeId {
        "document"
    } else if ty == UIA_ComboBoxControlTypeId {
        "combo box"
    } else if ty == UIA_CheckBoxControlTypeId {
        "checkbox"
    } else if ty == UIA_RadioButtonControlTypeId {
        "radio button"
    } else if ty == UIA_MenuItemControlTypeId {
        "menu item"
    } else if ty == UIA_ListItemControlTypeId {
        "list item"
    } else if ty == UIA_TabItemControlTypeId {
        "tab"
    } else if ty == UIA_TreeItemControlTypeId {
        "tree item"
    } else if ty == UIA_HyperlinkControlTypeId {
        "link"
    } else if ty == UIA_WindowControlTypeId {
        "window"
    } else if ty == UIA_PaneControlTypeId {
        "pane"
    } else {
        "control"
    }
}

/// Whether perception may describe this foreground window at all: never blocked/elevated apps, never
/// Ottoman's own windows. Chrome is described by the CDP source instead, so it is skipped here.
fn perceivable(h: isize) -> Option<(String, String)> {
    if h == 0 {
        return None;
    }
    let title = window_title(h);
    if refuse(h, &title).is_some() {
        return None;
    }
    let (exe, _, _) = exe_and_elevation(h);
    if exe.eq_ignore_ascii_case("chrome.exe") {
        return None;
    }
    Some((exe, title))
}

#[windows::core::implement(IUIAutomationFocusChangedEventHandler)]
struct FocusHandler {
    bus: Bus,
}

impl IUIAutomationFocusChangedEventHandler_Impl for FocusHandler_Impl {
    fn HandleFocusChangedEvent(&self, sender: windows::core::Ref<'_, IUIAutomationElement>) -> windows::core::Result<()> {
        if !self.bus.is_open() {
            return Ok(());
        }
        // Only describe focus in a perceivable foreground app (not Chrome, not blocked/elevated/own).
        if perceivable(foreground()).is_none() {
            return Ok(());
        }
        let Some(el) = sender.as_ref() else { return Ok(()) };
        // SAFETY: UIA property reads on the event thread; the handler only emits a clipped label.
        let text = unsafe {
            if is_password(el) {
                // Never the name or value of a password field; the fact alone is the useful signal.
                "focus moved to a password field".to_string()
            } else {
                let name = el.CurrentName().map(|b| b.to_string()).unwrap_or_default();
                let ty = el.CurrentControlType().unwrap_or_default();
                if name.trim().is_empty() {
                    format!("focus moved to a {}", control_word(ty))
                } else {
                    format!("focus moved to {} \"{}\"", control_word(ty), crate::perception::clip(&name, 80))
                }
            }
        };
        self.bus.emit(Delta::new(Source::Desktop, Kind::FocusChanged, text));
        Ok(())
    }
}

#[windows::core::implement(IUIAutomationStructureChangedEventHandler)]
struct StructureHandler {
    bus: Bus,
}

impl IUIAutomationStructureChangedEventHandler_Impl for StructureHandler_Impl {
    fn HandleStructureChangedEvent(
        &self,
        _sender: windows::core::Ref<'_, IUIAutomationElement>,
        change_type: StructureChangeType,
        _runtime_id: *const windows::Win32::System::Com::SAFEARRAY,
    ) -> windows::core::Result<()> {
        if self.bus.is_open() {
            let what = if change_type == StructureChangeType_ChildAdded {
                "controls were added"
            } else if change_type == StructureChangeType_ChildRemoved {
                "controls were removed"
            } else if change_type == StructureChangeType_ChildrenInvalidated {
                "the control tree changed"
            } else if change_type == StructureChangeType_ChildrenBulkAdded {
                "many controls were added"
            } else if change_type == StructureChangeType_ChildrenBulkRemoved {
                "many controls were removed"
            } else if change_type == StructureChangeType_ChildrenReordered {
                "controls were reordered"
            } else {
                "the app structure changed"
            };
            self.bus.emit(Delta::new(Source::Desktop, Kind::StructureChanged, what));
        }
        Ok(())
    }
}

/// Starts the desktop perception watcher on its own thread: a UIA focus-changed handler, a structure-changed
/// handler re-attached to each new foreground window, and a 500 ms foreground poll for app switches. Every
/// registration is best effort — if UIA events are unavailable the poll still reports app switches, and if
/// that fails too the bus simply has no desktop deltas. Emits only while the bus is open (task active).
pub fn start_perception_watcher(bus: Bus) {
    std::thread::Builder::new()
        .name("ottoman-perception".into())
        .spawn(move || {
            // SAFETY: COM init and UIA object creation on this thread, which owns them for its lifetime.
            let uia: Option<IUIAutomation> = unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                match CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) {
                    Ok(u) => Some(u),
                    Err(e) => {
                        tracing::warn!("perception: UI Automation unavailable, desktop deltas off: {e}");
                        None
                    }
                }
            };
            let _focus_handler: Option<IUIAutomationFocusChangedEventHandler> = uia.as_ref().and_then(|u| {
                let handler: IUIAutomationFocusChangedEventHandler = FocusHandler { bus: bus.clone() }.into();
                // SAFETY: handler registration on the watcher thread; failure degrades to polling only.
                match unsafe { u.AddFocusChangedEventHandler(None, &handler) } {
                    Ok(()) => Some(handler),
                    Err(e) => {
                        tracing::warn!("perception: focus events unavailable: {e}");
                        None
                    }
                }
            });
            let structure_handler: Option<IUIAutomationStructureChangedEventHandler> = Some(StructureHandler { bus: bus.clone() }.into());
            let mut watched: Option<(isize, IUIAutomationElement)> = None;
            let mut last_foreground = 0isize;
            let mut last_label = String::new();
            loop {
                std::thread::sleep(Duration::from_millis(500));
                let fg = foreground();
                if fg == last_foreground {
                    continue;
                }
                last_foreground = fg;
                // Move the structure handler to the new foreground window (perceivable apps only).
                if let (Some(u), Some(handler)) = (&uia, &structure_handler) {
                    if let Some((_, el)) = watched.take() {
                        // SAFETY: removing our own handler from the previous window element.
                        let _ = unsafe { u.RemoveStructureChangedEventHandler(&el, handler) };
                    }
                    if perceivable(fg).is_some() {
                        // SAFETY: element lookup + handler registration on the watcher thread.
                        if let Ok(el) = unsafe { u.ElementFromHandle(hwnd_of(fg)) }
                            && unsafe { u.AddStructureChangedEventHandler(&el, TreeScope_Subtree, None, handler) }.is_ok()
                        {
                            watched = Some((fg, el));
                        }
                    }
                }
                if !bus.is_open() {
                    last_label.clear();
                    continue;
                }
                // App-switch delta. Blocked/elevated windows are named generically, never by title;
                // Ottoman's own windows and Chrome (covered by CDP) stay silent.
                let (exe, _, pid) = exe_and_elevation(fg);
                if pid == std::process::id() || exe.eq_ignore_ascii_case("chrome.exe") {
                    last_label.clear();
                    continue;
                }
                let label = match perceivable(fg) {
                    Some((exe, title)) => format!("foreground app: \"{}\" ({exe})", crate::perception::clip(&title, 100)),
                    None => "foreground switched to an off-limits app; perception is paused there".to_string(),
                };
                if label != last_label {
                    last_label = label.clone();
                    bus.emit(Delta::new(Source::Desktop, Kind::ForegroundChanged, label));
                }
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_terminals_and_system_tools_only() {
        for name in ["cmd.exe", "WindowsTerminal.exe", "Windows PowerShell", "PowerShell 7 (x64)", "Command Prompt", "Registry Editor", "Task Manager", "pwsh"]
        {
            assert!(blocked(name), "{name}");
        }
        for name in ["Calculator", "Notepad", "notepad.exe", "CalculatorApp.exe", "ApplicationFrameHost.exe", "Spotify", "cmdline-tool"] {
            assert!(!blocked(name), "{name}");
        }
    }

    #[test]
    fn resolves_spoken_app_aliases() {
        assert_eq!(alias("Painter"), Some("Paint"));
        assert_eq!(alias("mspaint"), Some("Paint"));
        assert_eq!(alias("Calculator"), Some("Calculator"));
        assert_eq!(alias("Unknown"), None);
    }

    #[test]
    fn alias_beats_stray_prefix_matches() {
        let names = ["chrome-mv3", "File Explorer", "Google Chrome", "Microsoft Edge"];
        assert_eq!(app_index(&names, "Chrome"), Some(2));
        assert_eq!(app_index(&names, "browser"), Some(2));
        assert_eq!(app_index(&names, "explorer"), Some(1));
        assert_eq!(app_index(&names, "Edge"), Some(3));
        assert_eq!(app_index(&names, "chrome-mv3"), Some(0));
    }

    #[test]
    fn packs_points_into_lparam() {
        assert_eq!(lparam_point(10, 20).0, (20 << 16) | 10);
        // Negative client coordinates (a point left of the client area) keep their 16-bit form.
        assert_eq!(lparam_point(-1, 0).0, 0xFFFF);
    }

    #[test]
    fn grid_maps_onto_square_padded_window() {
        // 800x400 window at (100, 50): the grid spans 800x800, so y=500 is the bottom padding.
        assert_eq!(grid_to_screen((100, 50, 800, 400), 500.0, 250.0).unwrap(), (500, 250));
        assert!(grid_to_screen((100, 50, 800, 400), 500.0, 600.0).is_err());
    }

    #[test]
    fn only_chromes_exact_debug_dialog_is_approved() {
        assert!(is_chrome_debug_dialog("Allow remote debugging?", "chrome.exe"));
        assert!(is_chrome_debug_dialog("ALLOW REMOTE DEBUGGING?", "Chrome.EXE"));
        for (title, exe) in [
            ("Allow remote debugging? - Google Chrome", "chrome.exe"),
            ("Allow remote debugging", "chrome.exe"),
            ("Allow remote debugging?", "msedge.exe"),
            ("Allow remote debugging?", ""),
            ("Allow remote debugging?", "chrome.exe.bak"),
        ] {
            assert!(!is_chrome_debug_dialog(title, exe), "{title:?} {exe:?}");
        }
    }

    #[test]
    fn best_match_prefers_exact_then_prefix_then_substring() {
        let names = ["Notepad++", "Windows Notepad", "Notepad"];
        assert_eq!(best_match(&names, "notepad"), Some(2));
        assert_eq!(best_match(&names, "NOTEPAD+"), Some(0));
        assert_eq!(best_match(&names, "windows"), Some(1));
        assert_eq!(best_match(&names, "pad"), Some(0));
        assert_eq!(best_match(&names, "calc"), None);
        assert_eq!(best_match(&names, "  "), None);
    }
}
