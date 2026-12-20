//! Gemini Live session over a raw WebSocket: mic audio in, speech out, transcripts, and the primary brain's tools.
//! Session rules carried over from the old live.ts: resumption handles, "already connected" retries, at most three
//! failures in a row, goAway reconnects, tool-call cancellation, a generation counter so a replaced session's events
//! are ignored, and `muted` after Stop. Structured tools run through a serial queue; Gemini Live is the only brain.

use std::{
    collections::{HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_tungstenite::tungstenite::Message;

use crate::{
    Ui, UiEvent,
    audio::{self, Audio},
    calc,
    hands::Hands,
    history::History,
    memory::{self, Memory},
    safety::{Abort, Approvals, Gate},
};

const URL: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
/// Transcript fragments arriving this soon after a reply to an approval belong to that answer, not a new request.
const APPROVAL_ANSWER_WINDOW: Duration = Duration::from_secs(2);

/// The current turn's words, for task naming and approval answers.
#[derive(Default)]
struct Transcript {
    user: String,
    model: String,
}

impl Transcript {
    fn user(&mut self, text: &str) {
        self.user.push_str(text);
    }
    fn model(&mut self, text: &str) {
        self.model.push_str(text);
    }
    fn flush(&mut self) {
        self.user.clear();
        self.model.clear();
    }
    fn clear(&mut self) {
        self.flush();
    }
}

/// Requests from the tray and hotkey.
#[derive(Debug)]
pub enum Command {
    ToggleMic,
    /// Hold to talk: mic on while the hotkey is held, off when released.
    Mic(bool),
    /// Stop button: silences Ottoman mid-sentence, declines a pending approval, stops the task.
    Stop,
    /// New conversation with the current settings.
    Clear,
    /// Typed or scripted request (tests).
    Text(String),
}

pub fn declarations() -> Value {
    crate::tools::declarations()
}

/// The setup message for a session.
pub fn setup(model: &str, voice: &str, system: &str, handle: Option<&str>) -> Value {
    let mut gen_cfg = json!({
        "responseModalities": ["AUDIO"],
        // Screens and pages are read by tools; HIGH keeps any image the model gets legible.
        "mediaResolution": "MEDIA_RESOLUTION_HIGH",
        "speechConfig": { "voiceConfig": { "prebuiltVoiceConfig": { "voiceName": voice } } },
    });
    // Extended-thinking Live models refuse to start without a thinking level; MEDIUM keeps voice replies snappy.
    if model.to_lowercase().contains("thinking") {
        gen_cfg["thinkingConfig"] = json!({ "thinkingLevel": "MEDIUM" });
    }
    let mut resumption = json!({});
    if let Some(h) = handle {
        resumption["handle"] = json!(h);
    }
    json!({ "setup": {
        "model": format!("models/{model}"),
        "generationConfig": gen_cfg,
        "systemInstruction": { "parts": [{ "text": system }] },
        "tools": [{ "functionDeclarations": declarations() }],
        "inputAudioTranscription": {},
        "outputAudioTranscription": {},
        "contextWindowCompression": { "slidingWindow": {} },
        "sessionResumption": resumption,
    } })
}

/// What the actor learns from one server message.
#[derive(Debug, Default, PartialEq)]
pub struct Parsed {
    pub setup_complete: bool,
    pub handle: Option<String>,
    pub go_away: bool,
    pub interrupted: bool,
    pub user_text: Option<String>,
    pub model_text: Option<String>,
    pub audio: Vec<Vec<u8>>,
    pub turn_complete: bool,
    pub calls: Vec<(String, String, Value)>,
    pub cancelled: Vec<String>,
}

pub fn parse(m: &Value) -> Parsed {
    let mut p = Parsed { setup_complete: m.get("setupComplete").is_some(), go_away: m.get("goAway").is_some(), ..Default::default() };
    let u = &m["sessionResumptionUpdate"];
    if u["resumable"] == true
        && let Some(h) = u["newHandle"].as_str()
    {
        p.handle = Some(h.into());
    }
    let c = &m["serverContent"];
    p.interrupted = c["interrupted"] == true;
    p.turn_complete = c["turnComplete"] == true;
    p.user_text = c["inputTranscription"]["text"].as_str().filter(|t| !t.is_empty()).map(Into::into);
    p.model_text = c["outputTranscription"]["text"].as_str().filter(|t| !t.is_empty()).map(Into::into);
    for part in c["modelTurn"]["parts"].as_array().into_iter().flatten() {
        let d = &part["inlineData"];
        if d["mimeType"].as_str().is_some_and(|m| m.starts_with("audio/"))
            && let Some(b) = d["data"].as_str()
            && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b)
        {
            p.audio.push(bytes);
        }
    }
    for fc in m["toolCall"]["functionCalls"].as_array().into_iter().flatten() {
        p.calls.push((fc["id"].as_str().unwrap_or("").into(), fc["name"].as_str().unwrap_or("").into(), fc["args"].clone()));
    }
    p.cancelled = m["toolCallCancellation"]["ids"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(Into::into)).collect();
    p
}

/// Everything the voice session needs to run tools.
pub struct Deps {
    pub key: String,
    pub cfg: Arc<std::sync::Mutex<crate::config::Config>>,
    pub hands: Arc<AsyncMutex<Hands>>,
    pub approvals: Arc<Approvals>,
    pub gate: Arc<Gate>,
    pub abort: Arc<Abort>,
    pub audio: Audio,
    pub ui: Ui,
    /// Persistent saved facts and completed-task history (`%APPDATA%\Ottoman`).
    pub memory: Arc<Memory>,
    pub history: Arc<History>,
    /// Opt-in foreground app/window activity (only used when `config.ambient` is on).
    pub ambient: Arc<crate::ambient::Ambient>,
    /// Shared workspace picture (active app/page/editor/selection/recent actions), shared with `Hands`.
    pub workspace: Arc<std::sync::Mutex<crate::workspace::WorkspaceContext>>,
    /// Live-owned task state, limits and verification evidence.
    pub tasks: Arc<std::sync::Mutex<crate::task::TaskManager>>,
    /// Capture permission for live frames, published by `Hands` (password field focused / dialog open).
    pub frame_gate: crate::frames::FrameGate,
    /// Perception bus: sources push change deltas; the session opens it only while a task/turn is active.
    pub perception: crate::perception::Bus,
    pub perception_rx: Option<mpsc::Receiver<crate::perception::Delta>>,
    /// Test hook: connect here instead of Google.
    pub url: Option<String>,
}

enum Event {
    Cmd(Command),
    Server(u64, Value),
    Closed(u64, Option<(u16, String)>),
    Opened(u64, mpsc::UnboundedSender<Message>),
    OpenFailed(u64, String),
    Mic(Vec<i16>),
    ToolDone(u64, String, String, Value, Option<Vec<u8>>),
    /// One live frame (JPEG) from the streamer, to send as `realtimeInput.video` if still allowed.
    LiveFrame(Vec<u8>),
    /// One formatted perception batch from the bus consumer, to inject if still allowed.
    Perception(String),
    Reconnect,
}

/// Starts the session actor; send it `Command`s.
pub fn start(mut d: Deps) -> mpsc::UnboundedSender<Command> {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Command>();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Event>();
    let fwd = ev_tx.clone();
    tokio::spawn(async move {
        while let Some(c) = cmd_rx.recv().await {
            if fwd.send(Event::Cmd(c)).is_err() {
                break;
            }
        }
    });
    // Live frames: while a task runs, stream diff-gated screen frames so the model watches actions land.
    let task_active = Arc::new(AtomicBool::new(false));
    let perception_active = Arc::new(AtomicBool::new(false));
    spawn_frame_streamer(&d, ev_tx.clone(), task_active.clone(), perception_active.clone());
    // Perception bus: desktop watcher thread + coalescing consumer feeding the actor.
    crate::desktop::start_perception_watcher(d.perception.clone());
    if let Some(perception_rx) = d.perception_rx.take() {
        spawn_perception_consumer(&d, perception_rx, ev_tx.clone());
    }
    tokio::spawn(async move {
        let mut s = Session {
            d,
            ev: ev_tx,
            out: None,
            connecting: false,
            epoch: 0,
            handle: None,
            closing: false,
            setup: false,
            failures: 0,
            resume_retries: 0,
            muted: false,
            cancelled: HashSet::new(),
            mic_task: None,
            pending_text: vec![],
            answer_heard: None,
            spoken: String::new(),
            transcript: Transcript::default(),
            tool_queue: VecDeque::new(),
            active_tool: None,
            turn_begun: false,
            task_active,
            perception_active,
        };
        while let Some(e) = ev_rx.recv().await {
            s.on(e).await;
        }
    });
    cmd_tx
}

struct Session {
    d: Deps,
    /// Ottoman's words in the current turn, for the orb caption.
    spoken: String,
    ev: mpsc::UnboundedSender<Event>,
    out: Option<mpsc::UnboundedSender<Message>>,
    connecting: bool,
    epoch: u64,
    handle: Option<String>,
    closing: bool,
    setup: bool,
    failures: u32,
    resume_retries: u32,
    muted: bool,
    cancelled: HashSet<String>,
    mic_task: Option<tokio::task::JoinHandle<()>>,
    /// Messages to send once the session is open.
    pending_text: Vec<Value>,
    /// When a transcript fragment answered a pending approval, so following fragments of "yes"/"no" are not a request.
    answer_heard: Option<Instant>,
    /// Recent conversation; persists across reconnects, cleared by New conversation.
    transcript: Transcript,
    /// Structured tool calls waiting to run in order (one session worker; multiple calls per response supported).
    tool_queue: VecDeque<(String, String, Value)>,
    /// Currently running structured tool: (call id, tool name, task handle).
    active_tool: Option<(String, String, tokio::task::JoinHandle<()>)>,
    /// Whether a task was already begun for the current user turn.
    turn_begun: bool,
    /// Shared with the frame streamer: true while a structured tool is running.
    task_active: Arc<AtomicBool>,
    /// Shared with the frame streamer: true while perception deltas may flow (task/turn active).
    perception_active: Arc<AtomicBool>,
}

/// Consumes perception deltas: coalesces/rate-limits them, re-checks safety per batch (content-bearing
/// deltas drop while a password field is focused, a dialog is open, or a blocked app is in front), and
/// hands formatted batches to the actor, which re-checks session state before injecting. While the bus is
/// closed (idle/stopped) pending deltas are discarded so nothing stale leaks into the next task.
fn spawn_perception_consumer(d: &Deps, mut rx: mpsc::Receiver<crate::perception::Delta>, ev: mpsc::UnboundedSender<Event>) {
    let cfg = d.cfg.clone();
    let abort = d.abort.clone();
    let gate = d.frame_gate.clone();
    let bus = d.perception.clone();
    tokio::spawn(async move {
        let started = Instant::now();
        let now_ms = |started: Instant| started.elapsed().as_millis() as u64;
        let mut coalescer = crate::perception::Coalescer::new();
        loop {
            let batch = tokio::select! {
                delta = rx.recv() => match delta {
                    Some(delta) => coalescer.push(delta, now_ms(started)),
                    None => break,
                },
                _ = tokio::time::sleep(Duration::from_millis(100)) => {
                    if !bus.is_open() {
                        coalescer.clear();
                        while rx.try_recv().is_ok() {}
                        vec![]
                    } else {
                        coalescer.tick(now_ms(started))
                    }
                }
            };
            if batch.is_empty() {
                continue;
            }
            let enabled = cfg.lock().map(|c| c.perception_updates).unwrap_or(false);
            if !enabled || abort.stopped() || !bus.is_open() {
                let (coalesced, dropped) = coalescer.take_stats();
                crate::metrics::perception(0, coalesced, dropped + bus.take_dropped() + batch.iter().map(|b| b.count).sum::<u64>());
                continue;
            }
            // Fresh safety check off the async threads, like the frame streamer. Content-free batches
            // (dialog/foreground notices) skip it: they carry no page or app content.
            let needs_check = batch.iter().any(|b| {
                !matches!(b.kind, crate::perception::Kind::DialogOpened | crate::perception::Kind::DialogClosed | crate::perception::Kind::ForegroundChanged)
            });
            let (fg_blocked, password) = if needs_check {
                tokio::task::spawn_blocking(|| (crate::desktop::foreground_blocked(), crate::desktop::focused_is_password())).await.unwrap_or((true, true))
            } else {
                (false, false)
            };
            let (kept, safety_dropped) = crate::perception::filter_batch(batch, gate.blocked(), fg_blocked, password);
            let (coalesced, dropped) = coalescer.take_stats();
            crate::metrics::perception(kept.len() as u64, coalesced, dropped + safety_dropped + bus.take_dropped());
            if kept.is_empty() {
                continue;
            }
            let text = crate::perception::format_batch(&kept);
            tracing::debug!("timing: perception batch {} deltas, {} chars", kept.len(), text.len());
            if ev.send(Event::Perception(text)).is_err() {
                break;
            }
        }
    });
}

/// Streams live screen frames to the session actor while a task is active: one capture per second, sent only
/// when the screen changed meaningfully. Every safety rule is re-checked before each capture (setting, task
/// active, not stopped, no password field or dialog, no blocked app in front); the actor re-checks before
/// sending, so a frame captured as the task ended is dropped rather than sent while idle.
fn spawn_frame_streamer(d: &Deps, ev: mpsc::UnboundedSender<Event>, task_active: Arc<AtomicBool>, perception_active: Arc<AtomicBool>) {
    let cfg = d.cfg.clone();
    let abort = d.abort.clone();
    let gate = d.frame_gate.clone();
    let bus = d.perception.clone();
    tokio::spawn(async move {
        let mut diff = crate::frames::DiffGate::new();
        let mut screen_diff = crate::frames::DiffGate::new();
        let mut was_active = false;
        let mut tick: u64 = 0;
        loop {
            tokio::time::sleep(Duration::from_millis(crate::frames::FRAME_INTERVAL_MS)).await;
            let active = task_active.load(Ordering::SeqCst);
            if was_active && !active {
                crate::metrics::frames(diff.sent, diff.skipped);
                tracing::info!("timing: live frames sent {} skipped {} (unchanged)", diff.sent, diff.skipped);
                diff.reset();
            }
            was_active = active;
            tick += 1;
            let (enabled, perception_on) = cfg.lock().map(|c| (c.live_frames, c.perception_updates)).unwrap_or((false, false));
            // Screen-change deltas cover the gap when live frames are off: same safety rules, half the
            // rate, and only a text summary (magnitude + region) leaves the machine, never pixels.
            let screen_delta = !enabled && perception_on && perception_active.load(Ordering::SeqCst) && tick.is_multiple_of(2);
            if !crate::frames::may_capture(enabled, active, abort.stopped(), gate.blocked(), false)
                && !crate::frames::may_capture(screen_delta, true, abort.stopped(), gate.blocked(), false)
            {
                if !perception_active.load(Ordering::SeqCst) {
                    screen_diff.reset();
                }
                continue;
            }
            let started = Instant::now();
            // Capture and the fresh safety checks (blocked foreground app, focused password field) run off the
            // async threads; the annotation overlay and orb are excluded from capture, so they cannot retrigger it.
            let captured = tokio::task::spawn_blocking(|| {
                if crate::desktop::foreground_blocked() || crate::desktop::focused_is_password() {
                    return None;
                }
                let img = crate::desktop::capture_screen().ok()?;
                let thumb = crate::frames::thumbnail(&img);
                Some((thumb, img))
            })
            .await
            .ok()
            .flatten();
            let Some((thumb, img)) = captured else { continue };
            if screen_delta {
                let prev = screen_diff.last().cloned();
                if screen_diff.should_send(&thumb)
                    && let Some(prev) = prev
                {
                    let magnitude = crate::frames::difference(&prev, &thumb);
                    let region = crate::frames::changed_region(&prev, &thumb)
                        .map(|(x0, y0, x1, y1)| format!(", mostly x {x0}-{x1}, y {y0}-{y1} on the 0-1000 grid"))
                        .unwrap_or_default();
                    bus.emit(crate::perception::Delta::new(
                        crate::perception::Source::Screen,
                        crate::perception::Kind::ScreenChanged,
                        format!("screen changed significantly (magnitude {magnitude:.1}{region})"),
                    ));
                }
                continue;
            }
            if !diff.should_send(&thumb) {
                tracing::debug!("timing: live frame skipped (unchanged) capture {} ms", started.elapsed().as_millis());
                continue;
            }
            let jpeg = tokio::task::spawn_blocking(move || {
                crate::files::squared_jpeg_capped(&image::DynamicImage::ImageRgba8(img), crate::frames::FRAME_MAX_SIDE).ok()
            })
            .await
            .ok()
            .flatten();
            if let Some(jpeg) = jpeg {
                tracing::debug!("timing: live frame {} bytes capture+encode {} ms", jpeg.len(), started.elapsed().as_millis());
                if ev.send(Event::LiveFrame(jpeg)).is_err() {
                    break;
                }
            }
        }
    });
}

/// Whether a `forget_memory` query means "clear everything".
fn is_clear_all(query: &str) -> bool {
    let raw = memory::clean(query).to_lowercase();
    let stripped = raw.trim_matches(['.', '!', '?']);
    let stripped = stripped.strip_prefix("please ").unwrap_or(stripped).trim();
    let stripped = stripped.strip_prefix("forget ").unwrap_or(stripped).trim();
    let stripped = stripped.strip_prefix("about ").unwrap_or(stripped).trim();
    let stripped = stripped.strip_prefix("my ").unwrap_or(stripped).trim();
    matches!(
        stripped,
        "" | "everything"
            | "all"
            | "*"
            | "everything you remember"
            | "all of it"
            | "all facts"
            | "all saved facts"
            | "all remembered facts"
            | "everything ottoman remembers"
            | "everything saved"
            | "all memories"
            | "it all"
            | "them all"
    )
}

/// Whether a transcribed utterance is just an answer ("yes", "no, wait", "yes go ahead", "yes send it", "maybe",
/// "yes, but wait") to an approval prompt, rather than speech that also carries a new instruction
/// ("yes, open Notepad").
fn approval_answer(text: &str) -> bool {
    if crate::safety::spoken(text).is_none() && !crate::safety::uncertain(text) {
        return false;
    }
    const ANSWER_WORDS: &[&str] = &[
        "yes",
        "yeah",
        "yep",
        "yup",
        "sure",
        "okay",
        "ok",
        "confirm",
        "confirmed",
        "approve",
        "approved",
        "go",
        "ahead",
        "do",
        "it",
        "no",
        "nope",
        "cancel",
        "stop",
        "don't",
        "dont",
        "wait",
        "hold",
        "on",
        "hang",
        "maybe",
        "not",
        "unsure",
        "i",
        "know",
        "think",
        "let",
        "me",
        "but",
        "later",
        "hmm",
        "please",
        "thanks",
        "thank",
        "you",
        "that",
        "this",
        "send",
        "post",
        "delete",
        "pay",
        "buy",
        "order",
        "submit",
        "share",
        "publish",
        "reply",
        "comment",
    ];
    text.split(|c: char| !c.is_alphanumeric() && c != '\'' && c != '’').filter(|w| !w.is_empty()).all(|w| ANSWER_WORDS.contains(&w.to_lowercase().as_str()))
}

/// Whether a transcribed utterance can be a new request rather than an answer to the pending approval. Fragments
/// arriving just after a reply to an approval ("yes ...") belong to that answer, unless they add an instruction.
fn speech_is_request(pending_approval: bool, recently_answered: bool, text: &str) -> bool {
    !((pending_approval || recently_answered) && approval_answer(text))
}

impl Session {
    /// Publishes whether computer work is running, for the frame streamer. Call after anything that starts or
    /// ends a tool.
    fn refresh_active(&self) {
        self.task_active.store(self.active_tool.is_some() || !self.tool_queue.is_empty(), Ordering::SeqCst);
        self.refresh_perception();
    }

    /// Opens the perception bus only while a task/turn is active in a live, unmuted, unstopped session
    /// with the setting on. Call after anything that changes turn/tool/mute/setup state.
    fn refresh_perception(&self) {
        let active = self.setup && (self.turn_begun || self.active_tool.is_some() || !self.tool_queue.is_empty());
        let enabled = self.d.cfg.lock().map(|c| c.perception_updates).unwrap_or(false);
        let open = crate::perception::may_emit(enabled, active, self.d.abort.stopped(), self.muted);
        self.perception_active.store(open, Ordering::SeqCst);
        self.d.perception.set_open(open);
    }

    fn send(&mut self, v: Value) {
        match &self.out {
            Some(o) if self.setup => {
                let _ = o.send(Message::Text(v.to_string().into()));
            }
            _ => {
                self.pending_text.push(v);
                self.connect();
            }
        }
    }

    /// Opens a session unless one is open or opening.
    fn connect(&mut self) {
        if self.out.is_some() || self.connecting {
            return;
        }
        self.connecting = true;
        self.closing = false;
        self.setup = false;
        self.epoch += 1;
        let epoch = self.epoch;
        self.d.ui.status("Connecting to Gemini…");
        let cfg = self.d.cfg.lock().unwrap().clone();
        let url = self.d.url.clone().unwrap_or_else(|| format!("{URL}?key={}", self.d.key));
        let resuming = self.handle.is_some();
        let mut system = crate::prompt::live(&cfg.user_name);
        if cfg.remember {
            if let Some(block) = self.d.memory.prompt_block() {
                system.push_str("\n\n");
                system.push_str(&block);
            }
            // Offer a time-of-week routine hint only when starting a fresh session, not on reconnects.
            if !resuming && let Some(block) = self.d.history.routine_block(memory::now_secs(), crate::history::local_offset_minutes()) {
                system.push_str("\n\n");
                system.push_str(&block);
            }
        }
        if cfg.ambient
            && !resuming
            && let Some(block) = self.d.ambient.block()
        {
            system.push_str("\n\n");
            system.push_str(&block);
        }
        if !resuming && let Some(block) = self.d.workspace.lock().unwrap_or_else(|e| e.into_inner()).prompt_block() {
            system.push_str("\n\n");
            system.push_str(&block);
        }
        let setup_msg = setup(&cfg.model, &cfg.voice, &system, self.handle.as_deref());
        let ev = self.ev.clone();
        tokio::spawn(async move {
            // Gemini refuses to resume while the old connection with that handle is still open; give it a moment.
            if resuming {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            let ws = match tokio_tungstenite::connect_async(url.as_str()).await {
                Ok((ws, _)) => ws,
                Err(e) => return drop(ev.send(Event::OpenFailed(epoch, e.to_string()))),
            };
            let (mut sink, mut stream) = ws.split();
            let (out, mut rx) = mpsc::unbounded_channel::<Message>();
            let _ = sink.send(Message::Text(setup_msg.to_string().into())).await;
            let _ = ev.send(Event::Opened(epoch, out));
            let writer = tokio::spawn(async move {
                while let Some(m) = rx.recv().await {
                    let close = matches!(m, Message::Close(_));
                    if sink.send(m).await.is_err() || close {
                        break;
                    }
                }
            });
            let mut reason = None;
            while let Some(msg) = stream.next().await {
                match msg {
                    Ok(Message::Text(t)) => {
                        if let Ok(v) = serde_json::from_str(&t) {
                            let _ = ev.send(Event::Server(epoch, v));
                        }
                    }
                    Ok(Message::Binary(b)) => {
                        if let Ok(v) = serde_json::from_slice(&b) {
                            let _ = ev.send(Event::Server(epoch, v));
                        }
                    }
                    Ok(Message::Close(f)) => {
                        reason = f.map(|f| (u16::from(f.code), f.reason.to_string()));
                        break;
                    }
                    Err(e) => {
                        reason = Some((1006, e.to_string()));
                        break;
                    }
                    _ => {}
                }
            }
            writer.abort();
            let _ = ev.send(Event::Closed(epoch, reason));
        });
    }

    fn close_session(&mut self) {
        if let Some(o) = self.out.take() {
            let _ = o.send(Message::Close(None));
        }
        self.discard_tools();
        self.connecting = false;
        self.epoch += 1; // ignore the old session's events
    }

    /// Aborts queued/active structured tools without sending responses (session replacement / Clear).
    fn discard_tools(&mut self) {
        if let Some((_, _, handle)) = self.active_tool.take() {
            handle.abort();
        }
        self.tool_queue.clear();
        self.refresh_active();
    }

    /// Stops queued/active structured tools and answers their calls with an error.
    fn stop_active_tools(&mut self, reason: &str) {
        let mut answers: Vec<(String, String)> = vec![];
        if let Some((id, name, handle)) = self.active_tool.take() {
            handle.abort();
            answers.push((id, name));
        }
        while let Some((id, name, _)) = self.tool_queue.pop_front() {
            if !self.cancelled.contains(&id) {
                answers.push((id, name));
            }
        }
        for (id, name) in answers {
            self.cancelled.insert(id.clone());
            self.send(json!({
                "toolResponse": { "functionResponses": [{
                    "id": id, "name": name.clone(),
                    "response": { "success": false, "action": name, "error_code": "STOPPED", "message": reason, "workspace_changed": false, "observation_available": false, "recoverable": false, "requires_new_observation": false }
                }] }
            }));
        }
        self.d.ui.send(UiEvent::Working(false));
        self.refresh_active();
    }

    /// Starts the next queued structured tool when the serial worker is free.
    fn pump_tools(&mut self) {
        if self.active_tool.is_some() {
            self.refresh_active();
            return;
        }
        loop {
            let Some((id, name, args)) = self.tool_queue.pop_front() else {
                self.refresh_active();
                return;
            };
            if self.cancelled.remove(&id) {
                continue;
            }
            if self.d.abort.stopped() {
                self.send(json!({
                    "toolResponse": { "functionResponses": [{
                        "id": id, "name": name.clone(),
                        "response": { "success": false, "action": name, "error_code": "STOPPED", "message": crate::safety::STOPPED, "workspace_changed": false, "observation_available": false, "recoverable": false, "requires_new_observation": false }
                    }] }
                }));
                continue;
            }
            let epoch = self.epoch;
            let ev = self.ev.clone();
            let hands = self.d.hands.clone();
            let tasks = self.d.tasks.clone();
            let abort = self.d.abort.clone();
            let ui = self.d.ui.clone();
            let call_id = id.clone();
            let call_name = name.clone();
            ui.send(UiEvent::Working(true));
            ui.status(format!("Working: {name}"));
            let handle = tokio::spawn(async move {
                let started = Instant::now();
                let mut h = hands.lock().await;
                let reply = crate::tools::execute(&mut h, &tasks, &abort, &call_name, args).await;
                drop(h);
                crate::metrics::record(crate::metrics::Stage::of_tool(&call_name), started.elapsed());
                crate::metrics::tool_call();
                tracing::info!("timing: tool {call_name} {} ms", started.elapsed().as_millis());
                tracing::info!("tool {call_name} -> {}", reply.response);
                let _ = ev.send(Event::ToolDone(epoch, call_id, call_name, reply.response, reply.frame));
            });
            self.active_tool = Some((id, name, handle));
            self.refresh_active();
            return;
        }
    }

    /// Sends a screenshot from an observation tool back to the Live session as input context.
    fn send_frame(&mut self, frame: &[u8]) {
        if !self.setup || self.out.is_none() {
            return;
        }
        let data = base64::engine::general_purpose::STANDARD.encode(frame);
        self.send(json!({
            "clientContent": {
                "turns": [{
                    "role": "user",
                    "parts": [
                        { "inlineData": { "mimeType": "image/jpeg", "data": data } },
                        { "text": "Screenshot from the latest observation. Use it with the tool result; it may be omitted when a password field or dialog is active." }
                    ]
                }],
                "turnComplete": false
            }
        }));
    }

    async fn on(&mut self, e: Event) {
        match e {
            Event::Cmd(c) => self.command(c).await,
            Event::Opened(epoch, out) => {
                if epoch != self.epoch {
                    let _ = out.send(Message::Close(None));
                    return;
                }
                self.out = Some(out);
                self.connecting = false;
            }
            Event::OpenFailed(epoch, err) => {
                if epoch == self.epoch {
                    self.connecting = false;
                    self.d.ui.status(format!("Gemini error: {err}"));
                    self.d.ui.toast(format!("Cannot reach Gemini: {err}"));
                }
            }
            Event::Server(epoch, v) => {
                if epoch == self.epoch {
                    self.server(v);
                }
            }
            Event::Closed(epoch, reason) => self.closed(epoch, reason),
            Event::LiveFrame(jpeg) => {
                // Re-check at send time: never while idle, stopped, muted, or without a live session.
                if self.setup && self.out.is_some() && !self.muted && !self.d.abort.stopped() && self.task_active.load(Ordering::SeqCst) {
                    let data = base64::engine::general_purpose::STANDARD.encode(&jpeg);
                    self.send(json!({ "realtimeInput": { "video": { "data": data, "mimeType": "image/jpeg" } } }));
                }
            }
            Event::Perception(text) => {
                // Re-check at inject time: never while idle, stopped, muted, or without a live session.
                // turnComplete stays false so the note informs the current turn instead of starting one.
                let enabled = self.d.cfg.lock().map(|c| c.perception_updates).unwrap_or(false);
                let active = self.turn_begun || self.active_tool.is_some() || !self.tool_queue.is_empty();
                if self.setup && self.out.is_some() && crate::perception::may_emit(enabled, active, self.d.abort.stopped(), self.muted) {
                    self.send(json!({
                        "clientContent": {
                            "turns": [{ "role": "user", "parts": [{ "text": text }] }],
                            "turnComplete": false
                        }
                    }));
                }
            }
            Event::Reconnect => {
                if self.out.is_none() && (self.d.audio.mic_active() || self.active_tool.is_some()) {
                    self.connect();
                }
            }
            Event::Mic(samples) => {
                let data = base64::engine::general_purpose::STANDARD.encode(audio::pcm_bytes(&samples));
                if let (Some(o), true) = (&self.out, self.setup) {
                    let _ =
                        o.send(Message::Text(json!({ "realtimeInput": { "audio": { "data": data, "mimeType": "audio/pcm;rate=16000" } } }).to_string().into()));
                }
            }
            Event::ToolDone(epoch, id, name, response, frame) => {
                let was_active = self.active_tool.as_ref().is_some_and(|(a, _, _)| *a == id);
                if was_active {
                    self.active_tool = None;
                }
                if self.cancelled.remove(&id) {
                    self.pump_tools();
                    self.refresh_active();
                    return; // the user interrupted; the model no longer waits for it
                }
                // Tool calls belong to the session that sent them; answering an old call in a new session makes the
                // server close it.
                if epoch != self.epoch {
                    self.refresh_active();
                    return;
                }
                if let Some(frame) = frame {
                    self.send_frame(&frame);
                }
                tracing::info!("tool {name} -> {response}");
                self.send(json!({ "toolResponse": { "functionResponses": [{ "id": id, "name": name, "response": response }] } }));
                if self.active_tool.is_none() && self.tool_queue.is_empty() {
                    self.d.ui.send(UiEvent::Working(false));
                }
                self.pump_tools();
            }
        }
    }

    async fn command(&mut self, c: Command) {
        match c {
            Command::ToggleMic => {
                let on = !self.d.audio.mic_active();
                self.mic(on);
            }
            Command::Mic(on) => {
                if on != self.d.audio.mic_active() {
                    self.mic(on);
                }
            }
            Command::Stop => {
                crate::metrics::finish("stopped");
                self.muted = true;
                self.d.audio.flush();
                self.d.abort.abort();
                self.d.approvals.resolve(false);
                self.d.tasks.lock().unwrap_or_else(|e| e.into_inner()).cancel();
                self.turn_begun = false;
                self.stop_active_tools(crate::safety::STOPPED);
                self.refresh_active();
                self.d.ui.status("Stopped. What next?");
            }
            Command::Clear => {
                crate::overlay::clear();
                self.d.approvals.resolve(false);
                self.d.audio.flush();
                self.d.tasks.lock().unwrap_or_else(|e| e.into_inner()).clear();
                self.handle = None;
                self.transcript.clear();
                self.answer_heard = None;
                self.turn_begun = false;
                self.close_session();
                if self.d.audio.mic_active() {
                    self.connect();
                }
                self.refresh_active();
                self.d.ui.status("Fresh start. What can I do for you?");
            }
            Command::Text(t) => {
                self.muted = false;
                self.d.abort.reset();
                self.answer_heard = None;
                self.transcript.user(&t);
                self.turn_begun = true;
                let remember = self.d.cfg.lock().unwrap().remember;
                crate::metrics::begin(&t);
                self.d.tasks.lock().unwrap_or_else(|e| e.into_inner()).begin(&t, remember);
                tracing::info!("user (typed): {t}");
                self.send(json!({ "realtimeInput": { "text": t } }));
            }
        }
        self.refresh_perception();
    }

    fn mic(&mut self, on: bool) {
        if !on {
            self.d.audio.mic_off();
            if let Some(t) = self.mic_task.take() {
                t.abort();
            }
            if self.setup
                && let Some(o) = &self.out
            {
                let _ = o.send(Message::Text(json!({ "realtimeInput": { "audioStreamEnd": true } }).to_string().into()));
            }
            self.d.ui.send(UiEvent::Mic(false));
            self.d.ui.status("Mic off");
            return;
        }
        // The user wants to talk: stop Ottoman mid-sentence so they are heard right away.
        self.d.audio.flush();
        self.connect();
        match self.d.audio.mic_on(self.d.cfg.lock().unwrap().echo_cancel) {
            Ok(mut rx) => {
                let ev = self.ev.clone();
                self.mic_task = Some(tokio::spawn(async move {
                    while let Some(c) = rx.recv().await {
                        if ev.send(Event::Mic(c)).is_err() {
                            break;
                        }
                    }
                }));
                self.d.ui.send(UiEvent::Mic(true));
                self.d.ui.status("Listening");
            }
            Err(e) => self.d.ui.toast(e),
        }
    }

    fn server(&mut self, v: Value) {
        let p = parse(&v);
        if p.setup_complete {
            self.setup = true;
            self.failures = 0;
            self.resume_retries = 0;
            self.d.ui.status(if self.d.audio.mic_active() { "Listening" } else { "Connected" });
            for m in std::mem::take(&mut self.pending_text) {
                self.send(m);
            }
        }
        if let Some(h) = p.handle {
            self.handle = Some(h);
        }
        if p.go_away {
            // Server is about to end this session; reconnect now with the latest handle.
            self.close_session();
            self.connect();
            return;
        }
        if p.interrupted {
            self.d.audio.flush();
        }
        if let Some(t) = &p.user_text {
            // The user speaks: a new turn may be heard again, and a new request lifts Stop.
            self.muted = false;
            tracing::info!("user: {t}");
            self.transcript.user(t);
            let now = Instant::now();
            let pending = self.d.approvals.pending().is_some();
            let recent = self.answer_heard.is_some_and(|at| now.duration_since(at) <= APPROVAL_ANSWER_WINDOW);
            if speech_is_request(pending, recent, t) {
                self.answer_heard = None;
                if !self.turn_begun {
                    self.turn_begun = true;
                    if self.active_tool.is_some() || !self.tool_queue.is_empty() {
                        crate::metrics::interruption();
                        self.d.abort.abort();
                        self.stop_active_tools("Superseded by a newer user request; ignore the previous task.");
                    }
                    let request = memory::clean(&self.transcript.user);
                    let remember = self.d.cfg.lock().unwrap().remember;
                    crate::metrics::begin(&request);
                    self.d.tasks.lock().unwrap_or_else(|e| e.into_inner()).begin(&request, remember);
                } else {
                    let request = memory::clean(&self.transcript.user);
                    let remember = self.d.cfg.lock().unwrap().remember;
                    let mut t = self.d.tasks.lock().unwrap_or_else(|e| e.into_inner());
                    if t.is_active() {
                        let _ = t.update_progress(Some(&request), None, None);
                    } else {
                        t.begin(&request, remember);
                    }
                }
            } else {
                self.answer_heard = Some(now);
            }
            self.d.approvals.hear(t);
            self.d.abort.reset();
        }
        if !self.muted {
            if let Some(t) = &p.model_text {
                tracing::info!("ottoman: {t}");
                self.transcript.model(t);
                self.spoken.push_str(t);
                self.d.ui.send(UiEvent::Caption(tail(&self.spoken, 90)));
            }
            for a in &p.audio {
                self.d.audio.play(a);
            }
        }
        if p.turn_complete || p.interrupted {
            self.transcript.flush();
            self.spoken.clear();
            self.answer_heard = None;
            self.turn_begun = false;
        }
        for id in p.cancelled {
            let mut active_cancelled = false;
            if self.active_tool.as_ref().is_some_and(|(a, _, _)| *a == id)
                && let Some((_, _, handle)) = self.active_tool.take()
            {
                handle.abort();
                active_cancelled = true;
            }
            self.tool_queue.retain(|(i, _, _)| i != &id);
            if active_cancelled {
                self.d.abort.abort();
                self.d.ui.send(UiEvent::Working(false));
            }
            self.cancelled.insert(id);
        }
        if !p.calls.is_empty() {
            crate::metrics::round_trip();
        }
        for (id, name, args) in p.calls {
            self.tool(id, name, args);
        }
        self.pump_tools();
        self.refresh_perception();
    }

    fn tool(&mut self, id: String, name: String, args: Value) {
        let epoch = self.epoch;
        let ev = self.ev.clone();
        let call_name = name.clone();
        let ev_done = ev.clone();
        let id_done = id.clone();
        let name_done = name.clone();
        let done = move |r: Value| drop(ev_done.send(Event::ToolDone(epoch, id_done.clone(), name_done.clone(), r, None)));
        match call_name.as_str() {
            "calculate" => {
                let e = args["expression"].as_str().unwrap_or("");
                done(match calc::calculate(e) {
                    Ok(v) => json!({ "output": format!("{e} = {}", calc::format(v)) }),
                    Err(err) => json!({ "error": err }),
                });
            }
            "stop_task" => {
                self.d.abort.abort();
                self.d.tasks.lock().unwrap_or_else(|e| e.into_inner()).cancel();
                self.turn_begun = false;
                self.stop_active_tools(crate::safety::STOPPED);
                done(json!({ "output": "Stopped." }));
            }
            "cancel_task" => {
                self.d.abort.abort();
                self.d.tasks.lock().unwrap_or_else(|e| e.into_inner()).cancel();
                self.turn_begun = false;
                self.stop_active_tools(crate::safety::STOPPED);
                done(json!({ "success": true, "action": "cancel_task", "result": "Task cancelled." }));
            }
            "confirm_action" => {
                let summary = args["summary"].as_str().unwrap_or("").to_string();
                let gate = self.d.gate.clone();
                let hands = self.d.hands.clone();
                tokio::spawn(async move {
                    // Valid once, for a minute, where the work happens now; anything else makes the tools ask again.
                    let scope = match hands.try_lock() {
                        Ok(h) => h.scope_now().await,
                        Err(_) => String::new(),
                    };
                    let ok = gate.confirm(&summary, scope).await;
                    done(json!({ "output": if ok { "User approved. Do the action now." } else { "User declined. Do not do it; ask what to do instead." } }));
                });
            }
            "remember" => {
                let enabled = self.d.cfg.lock().unwrap().remember;
                if !enabled {
                    done(json!({ "error": "Remembering is turned off in Settings." }));
                } else {
                    let fact = args["fact"].as_str().unwrap_or("");
                    done(match self.d.memory.add(fact) {
                        Ok(saved) => json!({ "output": format!("Saved for future conversations: {saved}") }),
                        Err(e) => json!({ "error": e }),
                    });
                }
            }
            "forget_memory" => {
                let enabled = self.d.cfg.lock().unwrap().remember;
                if !enabled {
                    done(json!({ "error": "Remembering is turned off in Settings." }));
                } else {
                    let query = args["query"].as_str().unwrap_or("").trim();
                    if is_clear_all(query) {
                        done(match self.d.memory.clear() {
                            Ok(()) => json!({ "output": "Forgot everything Ottoman remembered." }),
                            Err(e) => json!({ "error": e }),
                        });
                    } else {
                        done(match self.d.memory.forget(query) {
                            Ok(r) if r.is_empty() => json!({ "output": "No remembered fact matched that." }),
                            Ok(r) => json!({ "output": format!("Forgot: {}", r.join("; ")) }),
                            Err(e) => json!({ "error": e }),
                        });
                    }
                }
            }
            other if crate::tools::is_tool(other) => {
                self.tool_queue.push_back((id, name, args));
                self.pump_tools();
            }
            other => done(json!({ "error": format!("Unknown tool {other}") })),
        }
    }

    fn closed(&mut self, epoch: u64, reason: Option<(u16, String)>) {
        if epoch != self.epoch {
            return;
        }
        self.out = None;
        self.connecting = false;
        let was_setup = self.setup;
        self.setup = false;
        if self.closing {
            return self.d.ui.status("Disconnected");
        }
        let (code, why) = reason.unwrap_or((1006, String::new()));
        let ev = self.ev.clone();
        let later = move |ms| {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                let _ = ev.send(Event::Reconnect);
            });
        };
        if !was_setup && why.to_lowercase().contains("already connected") && self.handle.is_some() {
            // The server has not let go of the previous connection yet: wait and resume again, then start fresh.
            self.resume_retries += 1;
            if self.resume_retries > 3 {
                self.resume_retries = 0;
                self.handle = None;
                tracing::info!("Could not resume the conversation; starting a fresh one");
            }
            self.d.ui.status("Reconnecting…");
            return later(1500);
        }
        if !was_setup {
            // Refused during setup otherwise means the model or voice is not usable; retrying would fail the same way.
            let msg = format!("Gemini refused the session: {code} {why}");
            self.d.ui.status(&msg);
            self.d.ui.toast(format!("{msg}. Check the model and voice in config.toml."));
            return;
        }
        tracing::info!("Session closed ({code} {why}); reconnecting");
        self.failures += 1;
        if self.failures > 3 {
            self.failures = 0;
            self.handle = None; // the resumed state itself may be what keeps failing
            self.d.ui.status("The session keeps closing. Press the hotkey to start a fresh one.");
            return;
        }
        self.d.ui.status("Reconnecting…");
        later(1000);
    }
}

/// The last `n` characters of `s`, cut at a word, with "…" in front when shortened: the latest words of a reply.
fn tail(s: &str, n: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = s.chars().count();
    if count <= n {
        return s;
    }
    let cut: String = s.chars().skip(count - n).collect();
    let cut = cut.split_once(' ').map(|(_, rest)| rest).unwrap_or(&cut);
    format!("…{cut}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caption_keeps_the_latest_words() {
        assert_eq!(tail("Hi there", 90), "Hi there");
        assert_eq!(tail("one two three four five", 10), "…four five");
    }

    #[test]
    fn declares_memory_tools_and_no_legacy_act() {
        let d = declarations();
        let tools = d.as_array().unwrap();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert!(!names.contains(&"act") && names.contains(&"remember") && names.contains(&"forget_memory"), "{names:?}");
        assert!(tools.iter().all(|t| t["behavior"] == "NON_BLOCKING"));
    }

    #[test]
    fn transcript_keeps_current_turn_and_clears() {
        let mut t = Transcript::default();
        t.user("hello ");
        t.user("there");
        t.model("hi");
        assert_eq!(t.user, "hello there");
        t.flush();
        assert!(t.user.is_empty() && t.model.is_empty());
        t.user("again");
        t.clear();
        assert!(t.user.is_empty());
    }

    #[test]
    fn setup_has_tools_voice_and_resumption() {
        let s = setup("gemini-3.8-live-extended-thinking", "Puck", "sys", Some("h1"));
        assert_eq!(s["setup"]["model"], "models/gemini-3.8-live-extended-thinking");
        assert_eq!(s["setup"]["generationConfig"]["thinkingConfig"]["thinkingLevel"], "MEDIUM");
        assert_eq!(s["setup"]["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]["voiceName"], "Puck");
        assert_eq!(s["setup"]["sessionResumption"]["handle"], "h1");
        assert_eq!(s["setup"]["tools"][0]["functionDeclarations"][0]["name"], "observe_workspace");
        assert!(s["setup"]["tools"][0]["functionDeclarations"].as_array().unwrap().iter().all(|d| d["behavior"] == "NON_BLOCKING"));
        assert!(setup("gemini-3.8-live", "Puck", "", None)["setup"]["generationConfig"].get("thinkingConfig").is_none());
    }

    #[test]
    fn parses_server_messages() {
        let audio = base64::engine::general_purpose::STANDARD.encode([1u8, 0]);
        let m = json!({
            "serverContent": { "interrupted": true, "inputTranscription": { "text": "yes" }, "modelTurn": { "parts": [{ "inlineData": { "mimeType": "audio/pcm;rate=24000", "data": audio } }] } },
            "sessionResumptionUpdate": { "resumable": true, "newHandle": "abc" },
            "toolCall": { "functionCalls": [{ "id": "1", "name": "scroll", "args": { "direction": "down" } }] },
            "toolCallCancellation": { "ids": ["0"] },
        });
        let p = parse(&m);
        assert!(p.interrupted);
        assert_eq!(p.user_text.as_deref(), Some("yes"));
        assert_eq!(p.handle.as_deref(), Some("abc"));
        assert_eq!(p.audio, vec![vec![1, 0]]);
        assert_eq!(p.calls[0].1, "scroll");
        assert_eq!(p.cancelled, vec!["0".to_string()]);
        assert!(parse(&json!({ "setupComplete": {} })).setup_complete);
    }

    #[test]
    fn approval_answers_are_not_new_requests() {
        assert!(speech_is_request(false, false, "open Notepad"));
        assert!(!speech_is_request(true, false, "yes"));
        assert!(!speech_is_request(false, true, "yes"));
        assert!(speech_is_request(false, true, "open Notepad"));
        assert!(!speech_is_request(true, true, "go ahead"));
        assert!(!speech_is_request(true, false, "yes, wait, no"));
        assert!(!speech_is_request(false, true, "yes, send it"));
        // An answer that also carries a new instruction is a new request, not just approval speech.
        assert!(speech_is_request(true, false, "yes, open Notepad"));
        assert!(speech_is_request(false, true, "yes, open Notepad"));
        // Ignoring the approval prompt with a different instruction is also a new request.
        assert!(speech_is_request(true, false, "open Notepad"));
        // Uncertain or conditional replies to the prompt are answers, not new requests.
        assert!(!speech_is_request(true, false, "maybe"));
        assert!(!speech_is_request(true, false, "not sure"));
        assert!(!speech_is_request(true, false, "yes, but wait"));
        assert!(!speech_is_request(false, true, "i don't know"));
    }
}
