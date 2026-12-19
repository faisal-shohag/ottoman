//! Tray icon, menu and toast notifications. Lives on the main thread (tray-icon needs its message loop).

use std::sync::Arc;

use tauri_winrt_notification::{Scenario, Toast};
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder,
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};

use crate::safety::Approvals;

pub const TOOLTIP: &str = "Ottoman (Ctrl+Shift+Space to talk)";

pub struct Tray {
    icon: TrayIcon,
    pub talk: MenuItem,
    pub stop: MenuItem,
    pub approve: MenuItem,
    pub decline: MenuItem,
    pub folder: MenuItem,
    pub settings: MenuItem,
    pub clear: MenuItem,
    pub forget: MenuItem,
    pub quit: MenuItem,
}

fn icon() -> Result<Icon, String> {
    let img = image::load_from_memory(include_bytes!("../assets/tray.png")).map_err(|e| e.to_string())?.to_rgba8();
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h).map_err(|e| e.to_string())
}

impl Tray {
    pub fn new() -> Result<Self, String> {
        let talk = MenuItem::new("Start talking (Ctrl+Shift+Space)", true, None);
        let stop = MenuItem::new("Stop", true, None);
        let approve = MenuItem::new("Approve", false, None);
        let decline = MenuItem::new("Decline", false, None);
        let folder = MenuItem::new("Open Pictures\\Ottoman", true, None);
        let settings = MenuItem::new("Settings…", true, None);
        let clear = MenuItem::new("New conversation", true, None);
        let forget = MenuItem::new("Forget what Ottoman remembers", true, None);
        let quit = MenuItem::new("Quit", true, None);
        let sep = PredefinedMenuItem::separator();
        let menu = Menu::with_items(&[
            &talk,
            &stop,
            &sep,
            &approve,
            &decline,
            &PredefinedMenuItem::separator(),
            &folder,
            &settings,
            &clear,
            &forget,
            &PredefinedMenuItem::separator(),
            &quit,
        ])
        .map_err(|e| e.to_string())?;
        let icon = TrayIconBuilder::new().with_menu(Box::new(menu)).with_tooltip(TOOLTIP).with_icon(icon()?).build().map_err(|e| e.to_string())?;
        Ok(Self { icon, talk, stop, approve, decline, folder, settings, clear, forget, quit })
    }

    pub fn status(&self, s: &str) {
        // Windows caps tray tooltips at 127 characters.
        let text: String = format!("Ottoman: {s}").chars().take(127).collect();
        let _ = self.icon.set_tooltip(Some(text));
    }

    pub fn mic(&self, on: bool) {
        self.talk.set_text(if on { "Stop talking (Ctrl+Shift+Space)" } else { "Start talking (Ctrl+Shift+Space)" });
    }

    pub fn approval(&self, pending: bool) {
        self.approve.set_enabled(pending);
        self.decline.set_enabled(pending);
    }
}

pub fn menu_events() -> &'static tray_icon::menu::MenuEventReceiver {
    MenuEvent::receiver()
}

/// AppUserModelID for Ottoman's notifications. The installer's Start menu shortcut carries the same id.
pub const APP_ID: &str = "Ottoman.VoiceCompanion";

/// Registers the AUMID under HKCU so toasts say "Ottoman" (not "Windows PowerShell"), even from `cargo run`.
pub fn register_toasts() {
    use windows::{
        Win32::System::Registry::{HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey, RegCreateKeyExW, RegSetValueExW},
        core::{PCWSTR, w},
    };
    let path: Vec<u16> = format!("Software\\Classes\\AppUserModelId\\{APP_ID}").encode_utf16().chain(Some(0)).collect();
    let mut key = HKEY::default();
    // SAFETY: path is NUL-terminated and the key is closed at the end.
    let rc = unsafe {
        RegCreateKeyExW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr()), None, PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, None, &mut key, None)
    };
    if rc.is_err() {
        tracing::warn!("toast app id registration failed: {rc:?}");
        return;
    }
    let set = |name: PCWSTR, value: &str| {
        let v: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
        // SAFETY: REG_SZ bytes are the UTF-16 string including its NUL terminator.
        let bytes = unsafe { std::slice::from_raw_parts(v.as_ptr().cast::<u8>(), v.len() * 2) };
        let _ = unsafe { RegSetValueExW(key, name, None, REG_SZ, Some(bytes)) };
    };
    set(w!("DisplayName"), "Ottoman");
    if let Some(dir) = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from).map(|d| d.join("Ottoman")) {
        let png = dir.join("toast.png");
        if std::fs::create_dir_all(&dir).is_ok() && std::fs::write(&png, include_bytes!("../assets/tray.png")).is_ok() {
            set(w!("IconUri"), &png.to_string_lossy());
        }
    }
    // SAFETY: key was opened by RegCreateKeyExW above.
    let _ = unsafe { RegCloseKey(key) };
}

pub fn toast(text: &str) {
    let _ = Toast::new(APP_ID).title("Ottoman").text1(text).show();
}

/// Approval toast with Approve / Decline buttons; the tray menu and the user's voice answer it too.
pub fn approval_toast(summary: &str, approvals: Arc<Approvals>) {
    let r = Toast::new(APP_ID)
        .title("Ottoman asks: OK to do this?")
        .text1(summary)
        .text2("Say yes or no, or use the buttons.")
        .scenario(Scenario::Reminder)
        .add_button("Approve", "approve")
        .add_button("Decline", "decline")
        .on_activated(move |action| {
            match action.as_deref() {
                Some("approve") => approvals.resolve(true),
                Some("decline") => approvals.resolve(false),
                _ => {}
            }
            Ok(())
        })
        .show();
    if let Err(e) = r {
        tracing::warn!("approval toast failed: {e}");
    }
}
