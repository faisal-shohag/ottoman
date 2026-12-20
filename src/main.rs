//! Ottoman: startup order is log → single instance → config → audio/agent → tray → hotkey → hooks → message loop.
#![windows_subsystem = "windows"]

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use global_hotkey::{
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
    hotkey::{Code, HotKey, Modifiers},
};
use ottoman::{
    UiEvent,
    audio::Audio,
    config::{self, Config},
    decider::Decider,
    files,
    gemini::{self, Command},
    hands::Hands,
    hooks, orb, panel,
    safety::{Abort, Approvals, Gate, Takeover},
    settings,
    task::TaskManager,
    tray::{self, Tray},
};
use windows::{
    Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError},
        System::Threading::CreateMutexW,
        UI::WindowsAndMessaging::{DispatchMessageW, GetMessageW, MSG, SetTimer, TranslateMessage},
    },
    core::w,
};

fn logs() -> tracing_appender::non_blocking::WorkerGuard {
    let dir = std::env::var("LOCALAPPDATA").map(std::path::PathBuf::from).unwrap_or_else(|_| std::env::temp_dir()).join("Ottoman").join("logs");
    let (writer, guard) = tracing_appender::non_blocking(tracing_appender::rolling::daily(dir, "ottoman.log"));
    tracing_subscriber::fmt()
        .with_writer(writer)
        .with_ansi(false)
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "ottoman=info".into()))
        .init();
    guard
}

fn open(path: &std::path::Path) {
    let _ = std::process::Command::new("explorer").arg(path).spawn();
}

fn main() {
    // Looks in the working directory and its parents, so `.env` at the project root works for `cargo run`.
    let _ = dotenvy::dotenv();
    let _guard = logs();
    tracing::info!("Ottoman {} starting", env!("CARGO_PKG_VERSION"));
    std::panic::set_hook(Box::new(|p| {
        tracing::error!("panic: {p}");
        tray::toast(&format!("Ottoman hit an error and may need a restart: {p}"));
    }));
    tray::register_toasts();

    // SAFETY: named mutex held for the life of the process; the handle is intentionally leaked.
    let _instance = unsafe { CreateMutexW(None, true, w!("Local\\OttomanSingleInstance")) };
    // SAFETY: reads the last error of the call above.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        tray::toast("Ottoman is already running (see the tray). Press Ctrl+Shift+Space to talk.");
        return;
    }

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    let _enter = rt.enter();

    let cfg = Arc::new(Mutex::new(Config::load()));
    let (ui, ui_rx) = ottoman::Ui::channel();
    let abort = Arc::new(Abort::default());
    let takeover = Arc::new(Takeover::default());
    let approvals = Arc::new(Approvals::new(ui.clone(), abort.clone()));
    let gate = Arc::new(Gate::new(approvals.clone()));
    let audio = Audio::start();

    let key = config::api_key();
    let memory = Arc::new(ottoman::memory::Memory::open());
    let history = Arc::new(ottoman::history::History::open());
    let ambient = ottoman::ambient::Ambient::new();
    ottoman::ambient::start(cfg.clone(), ambient.clone());
    let session = key.as_ref().ok().map(|key| {
        let c = cfg.lock().unwrap().clone();
        let decider = Decider::new(key.clone(), c.decision_model.clone());
        if c.decider.approval {
            *approvals.decider.lock().unwrap() = Some(decider.clone());
        }
        if c.decider.risk {
            *gate.decider.lock().unwrap() = Some(decider.clone());
        }
        if c.decider.check {
            *gate.vision.lock().unwrap() = Some(decider.clone());
        }
        let workspace = Arc::new(Mutex::new(ottoman::workspace::WorkspaceContext::new()));
        let tasks = Arc::new(Mutex::new(TaskManager::new(Some(memory.clone()), Some(history.clone()))));
        let frame_gate = ottoman::frames::FrameGate::new();
        let (perception, perception_rx) = ottoman::perception::Bus::new();
        let hands = Arc::new(tokio::sync::Mutex::new(
            Hands::new(cfg.clone(), gate.clone(), abort.clone(), takeover.clone())
                .with_workspace(workspace.clone())
                .with_frame_gate(frame_gate.clone())
                .with_perception(perception.clone()),
        ));
        gemini::start(gemini::Deps {
            key: key.clone(),
            cfg: cfg.clone(),
            hands,
            approvals: approvals.clone(),
            gate: gate.clone(),
            abort: abort.clone(),
            audio: audio.clone(),
            ui: ui.clone(),
            memory: memory.clone(),
            history: history.clone(),
            ambient: ambient.clone(),
            workspace: workspace.clone(),
            tasks,
            frame_gate,
            perception,
            perception_rx: Some(perception_rx),
            macros: std::sync::Arc::new(ottoman::reflex::Macros::open()),
            url: None,
        })
    });

    let tray = match Tray::new() {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("tray failed: {e}");
            tray::toast(&format!("Ottoman could not show its tray icon: {e}"));
            return;
        }
    };
    match &key {
        Ok(_) => tray.status("Ready. Ctrl+Shift+Space to talk."),
        Err(e) => {
            tray.status("Needs a Gemini API key");
            tray::toast(e);
        }
    }

    let hotkeys = GlobalHotKeyManager::new();
    let talk = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::Space);
    if let Err(e) = hotkeys.as_ref().map_err(|e| e.to_string()).and_then(|m| m.register(talk).map_err(|e| e.to_string())) {
        tray::toast(&format!("Ctrl+Shift+Space is taken by another app ({e}); use the tray menu to talk."));
    }
    let type_key = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyT);
    if let Err(e) = hotkeys.as_ref().map_err(|e| e.to_string()).and_then(|m| m.register(type_key).map_err(|e| e.to_string())) {
        tracing::warn!("Ctrl+Shift+T is taken by another app ({e}); double-click the orb to type.");
    }
    let (panel_tx, panel_rx) = std::sync::mpsc::channel::<panel::PanelEvent>();

    let send = {
        let s = session.clone();
        let key_err = key.clone().err();
        move |c: Command| match &s {
            Some(s) => drop(s.send(c)),
            None => tray::toast(key_err.as_deref().unwrap_or("Gemini is not configured.")),
        }
    };
    {
        let (abort, s) = (abort.clone(), session.clone());
        hooks::start(takeover.clone(), move || {
            // Abort first (it is what stops the work); the session then silences speech and declines approvals.
            abort.abort();
            if let Some(s) = &s {
                let _ = s.send(Command::Stop);
            }
        });
    }

    let (orb_tx, orb_rx) = std::sync::mpsc::channel();
    let (show_orb, orb_at) = {
        let c = cfg.lock().unwrap();
        ottoman::pointer::set_speed(c.speed);
        ottoman::pointer::start(c.pointer);
        ottoman::overlay::start();
        ottoman::desktop::set_background(c.background_input);
        (c.orb, c.orb_x.zip(c.orb_y))
    };
    orb::set(|l| l.speed = cfg.lock().unwrap().speed);
    if show_orb && let Err(e) = orb::show(audio.clone(), orb_at, orb_tx) {
        tracing::warn!("{e}");
    }

    // SAFETY: a thread timer so the loop below wakes up to drain the channels.
    unsafe { SetTimer(None, 0, 50, None) };
    let mut msg = MSG::default();
    // SAFETY: standard message loop on the thread that owns the tray icon.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        if !settings::dialog_message(&mut msg) {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        settings::pump();
        // Paused-by-you: the user is holding mouse/keyboard while Ottoman wants to act.
        orb::set(|l| l.paused = !takeover.wait_needed().is_zero());
        while let Ok(e) = GlobalHotKeyEvent::receiver().try_recv() {
            if e.id == type_key.id() {
                if e.state == HotKeyState::Pressed {
                    panel::show_input(&panel_tx);
                }
                continue;
            }
            if e.id != talk.id() {
                continue;
            }
            let pressed = e.state == HotKeyState::Pressed;
            if cfg.lock().unwrap().hold_to_talk {
                send(Command::Mic(pressed));
            } else if pressed {
                send(Command::ToggleMic);
            }
        }
        while let Ok(e) = tray::menu_events().try_recv() {
            let id = e.id;
            if id == *tray.talk.id() {
                send(Command::ToggleMic);
            } else if id == *tray.stop.id() {
                abort.abort();
                send(Command::Stop);
            } else if id == *tray.approve.id() {
                approvals.resolve(true);
            } else if id == *tray.decline.id() {
                approvals.resolve(false);
            } else if id == *tray.folder.id() {
                match files::ottoman_dir() {
                    Ok(d) => open(&d),
                    Err(e) => tray::toast(&e),
                }
            } else if id == *tray.settings.id() {
                settings::show(cfg.clone());
            } else if id == *tray.clear.id() {
                // Re-read the file so Settings choices apply, but keep GEMINI_MODEL from overriding a picked model.
                *cfg.lock().unwrap() = Config::load_file();
                send(Command::Clear);
            } else if id == *tray.forget.id() {
                let mut cleared = true;
                if let Err(e) = memory.clear() {
                    tracing::warn!("clearing memory failed: {e}");
                    cleared = false;
                }
                if let Err(e) = history.clear() {
                    tracing::warn!("clearing history failed: {e}");
                    cleared = false;
                }
                // Start a fresh session so no stale remembered facts or routine hints stay in the Live prompt.
                send(Command::Clear);
                if cleared {
                    tray::toast("Ottoman forgot saved facts and task history.");
                } else {
                    tray::toast("Ottoman could not forget everything; see the log.");
                }
            } else if id == *tray.quit.id() {
                abort.abort();
                rt.shutdown_timeout(Duration::from_millis(500));
                return;
            }
        }
        while let Ok(e) = orb_rx.try_recv() {
            match e {
                orb::OrbEvent::Click => send(Command::ToggleMic),
                orb::OrbEvent::Stop => {
                    abort.abort();
                    send(Command::Stop);
                }
                orb::OrbEvent::Moved(x, y) => {
                    let mut c = cfg.lock().unwrap();
                    (c.orb_x, c.orb_y) = (Some(x), Some(y));
                    let _ = c.save();
                }
                orb::OrbEvent::TextInput => panel::show_input(&panel_tx),
                orb::OrbEvent::CycleSpeed => {
                    let mut c = cfg.lock().unwrap();
                    let i = ottoman::motion::Speed::ALL.iter().position(|s| *s == c.speed).unwrap_or(1);
                    c.speed = ottoman::motion::Speed::ALL[(i + 1) % 3];
                    let speed = c.speed;
                    let _ = c.save();
                    drop(c);
                    ottoman::pointer::set_speed(speed);
                    orb::set(|l| l.speed = speed);
                    tray.status(&format!("Speed: {}", speed.label()));
                }
            }
        }
        while let Ok(e) = panel_rx.try_recv() {
            match e {
                panel::PanelEvent::Text(t) => send(Command::Text(t)),
                panel::PanelEvent::Answer(ok) => approvals.resolve(ok),
            }
        }
        while let Ok(e) = ui_rx.try_recv() {
            match e {
                UiEvent::Status(s) => tray.status(&s),
                UiEvent::Toast(s) => tray::toast(&s),
                UiEvent::Mic(on) => {
                    tray.mic(on);
                    orb::set(|l| l.mic = on);
                }
                UiEvent::Working(on) => orb::set(|l| l.working = on),
                UiEvent::State(state) => orb::set(|l| {
                    if state == orb::OrbState::Error {
                        l.error_until = Some(std::time::Instant::now() + Duration::from_secs(5));
                    } else {
                        l.activity = state;
                    }
                }),
                UiEvent::Progress { done, current } => orb::set(|l| {
                    l.done = done;
                    l.current = current;
                }),
                UiEvent::Caption(s) => orb::set(|l| l.caption(&s)),
                UiEvent::Approval(Some(prompt)) => {
                    tray.approval(true);
                    orb::set(|l| {
                        l.approval = true;
                        l.caption(&prompt.summary);
                    });
                    // Anchored review card at the target; orb/tray/voice remain as fallbacks.
                    panel::show_card(&prompt, &panel_tx);
                }
                UiEvent::Approval(None) => {
                    tray.approval(false);
                    orb::set(|l| l.approval = false);
                    panel::hide_card();
                }
            }
        }
    }
}
