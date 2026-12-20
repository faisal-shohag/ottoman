//! Gemini Live session over a raw WebSocket: mic audio in, speech out, transcripts, and the primary brain's tools.
//! Session rules carried over from the old live.ts: resumption handles, "already connected" retries, at most three
//! failures in a row, goAway reconnects, tool-call cancellation, a generation counter so a replaced session's events
//! are ignored, and `muted` after Stop. Structured tools run through a serial queue; `act` is a temporary legacy fallback.

use std::{
    collections::{HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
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
    planner::{Handoff, Planner},
    safety::{Abort, Approvals, Gate},
};

const URL: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
const TRANSCRIPT_TURNS: usize = 12;
const TRANSCRIPT_CHARS: usize = 2000;
const NOTES_CHARS: usize = 800;

/// Notes handed to the planner when the user redirects a running task: keeps the earlier request visible so work
/// already done that still fits the new instruction is not repeated. Bounded.
fn redirected_notes(previous: &str, new_notes: &str) -> String {
    let prev = memory::clip_chars(&memory::clean(previous), 300);
    let notes = memory::clip_chars(&memory::clean(new_notes), NOTES_CHARS);
    if prev.is_empty() {
        return notes;
    }
    let carry = format!(
        "Earlier in this conversation the user asked: \"{prev}\" — it was interrupted by this new instruction. Keep any work already done that still fits, and do not redo completed steps."
    );
    if notes.is_empty() { carry } else { memory::clip_chars(&format!("{notes} {carry}"), NOTES_CHARS) }
}
/// Transcript fragments arriving this soon after a reply to an approval belong to that answer, not a new request.
const APPROVAL_ANSWER_WINDOW: Duration = Duration::from_secs(2);

/// Rolling conversation context for handing off to the planner: recent speaker turns plus what is being said now.
#[derive(Default)]
struct Transcript {
    turns: Vec<(bool, String)>,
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
        let user = memory::clean(&self.user);
        let model = memory::clean(&self.model);
        self.user.clear();
        self.model.clear();
        if !user.is_empty() {
            self.turns.push((true, user));
        }
        if !model.is_empty() {
            self.turns.push((false, model));
        }
        if self.turns.len() > TRANSCRIPT_TURNS {
            let drop = self.turns.len() - TRANSCRIPT_TURNS;
            self.turns.drain(..drop);
        }
    }

    fn tail(&self) -> String {
        let mut lines: Vec<String> = self.turns.iter().map(|(user, text)| format!("{}: {text}", if *user { "User" } else { "Ottoman" })).collect();
        let user = memory::clean(&self.user);
        if !user.is_empty() {
            lines.push(format!("User: {user}"));
        }
        let model = memory::clean(&self.model);
        if !model.is_empty() {
            lines.push(format!("Ottoman: {model}"));
        }
        let mut out = lines.join("\n");
        let n = out.chars().count();
        if n >= TRANSCRIPT_CHARS {
            let keep = TRANSCRIPT_CHARS.saturating_sub(1);
            let cut: String = out.chars().skip(n - keep).collect();
            out = format!("…{cut}");
        }
        out
    }

    fn clear(&mut self) {
        self.turns.clear();
        self.user.clear();
        self.model.clear();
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
    pub planner: Arc<dyn Fn() -> Planner + Send + Sync>,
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
    Reconnect,
}

/// Starts the session actor; send it `Command`s.
pub fn start(d: Deps) -> mpsc::UnboundedSender<Command> {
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
    spawn_frame_streamer(&d, ev_tx.clone(), task_active.clone());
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
            act: None,
            act_gen: Arc::new(AtomicU64::new(0)),
            new_request: true,
            answer_heard: None,
            spoken: String::new(),
            transcript: Transcript::default(),
            last_act: None,
            tool_queue: VecDeque::new(),
            active_tool: None,
            turn_begun: false,
            task_active,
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
    /// The running `act`: its call id and task, so a cancellation can stop it.
    act: Option<(String, tokio::task::JoinHandle<()>)>,
    /// Changes whenever a newer `act` replaces the running one, so the old task's orb update cannot clear the new one.
    act_gen: Arc<AtomicU64>,
    /// True once the user has said something that could be a new request; cleared when its `act` is accepted.
    /// Repeated or paraphrased `act` calls from the Live model without new user speech must not replace the task.
    new_request: bool,
    /// When a transcript fragment answered a pending approval, so following fragments of "yes"/"no" are not a request.
    answer_heard: Option<Instant>,
    /// Recent conversation, handed to the planner with `act`; persists across reconnects, cleared by New conversation.
    transcript: Transcript,
    /// The task of the most recent accepted `act`, so a redirected task can tell the planner what was interrupted.
    last_act: Option<String>,
    /// Structured tool calls waiting to run in order (one session worker; multiple calls per response supported).
    tool_queue: VecDeque<(String, String, Value)>,
    /// Currently running structured tool: (call id, tool name, task handle).
    active_tool: Option<(String, String, tokio::task::JoinHandle<()>)>,
    /// Whether a task was already begun for the current user turn.
    turn_begun: bool,
    /// Shared with the frame streamer: true while a structured tool or `act` task is running.
    task_active: Arc<AtomicBool>,
}

/// Streams live screen frames to the session actor while a task is active: one capture per second, sent only
/// when the screen changed meaningfully. Every safety rule is re-checked before each capture (setting, task
/// active, not stopped, no password field or dialog, no blocked app in front); the actor re-checks before
/// sending, so a frame captured as the task ended is dropped rather than sent while idle.
fn spawn_frame_streamer(d: &Deps, ev: mpsc::UnboundedSender<Event>, task_active: Arc<AtomicBool>) {
    let cfg = d.cfg.clone();
    let abort = d.abort.clone();
    let gate = d.frame_gate.clone();
    tokio::spawn(async move {
        let mut diff = crate::frames::DiffGate::new();
        let mut was_active = false;
        loop {
            tokio::time::sleep(Duration::from_millis(crate::frames::FRAME_INTERVAL_MS)).await;
            let active = task_active.load(Ordering::SeqCst);
            if was_active && !active {
                tracing::info!("timing: live frames sent {} skipped {} (unchanged)", diff.sent, diff.skipped);
                diff.reset();
            }
            was_active = active;
            let enabled = cfg.lock().map(|c| c.live_frames).unwrap_or(false);
            if !crate::frames::may_capture(enabled, active, abort.stopped(), gate.blocked(), false) {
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

#[derive(Debug, PartialEq, Eq)]
enum ActDecision {
    Run,
    Supersede,
    Duplicate,
}

/// What to do with an `act` call: only user speech since the last accepted `act` may start a new task or replace
/// the running one. A repeated paraphrase without new user speech (or right after answering an approval) must not
/// cancel progress or loop on planning.
fn act_decision(new_request: bool, active_running: bool) -> ActDecision {
    if !new_request {
        ActDecision::Duplicate
    } else if active_running {
        ActDecision::Supersede
    } else {
        ActDecision::Run
    }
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
    /// ends a tool or `act` task.
    fn refresh_active(&self) {
        let act_running = self.act.as_ref().is_some_and(|(_, t)| !t.is_finished());
        self.task_active.store(self.active_tool.is_some() || !self.tool_queue.is_empty() || act_running, Ordering::SeqCst);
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
            Event::Reconnect => {
                if self.out.is_none() && (self.d.audio.mic_active() || self.act.is_some() || self.active_tool.is_some()) {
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
                if name == "act" && self.act.as_ref().is_some_and(|(a, _)| *a == id) {
                    self.act = None;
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
                self.muted = true;
                self.d.audio.flush();
                self.d.abort.abort();
                self.d.approvals.resolve(false);
                self.d.tasks.lock().unwrap_or_else(|e| e.into_inner()).cancel();
                self.turn_begun = false;
                self.stop_active_tools(crate::safety::STOPPED);
                if let Some((id, task)) = self.act.take() {
                    task.abort();
                    let epoch = self.epoch;
                    let _ = self.ev.send(Event::ToolDone(epoch, id, "act".into(), json!({ "error": crate::safety::STOPPED }), None));
                }
                self.refresh_active();
                self.d.ui.status("Stopped. What next?");
            }
            Command::Clear => {
                crate::overlay::clear();
                self.d.approvals.resolve(false);
                self.d.audio.flush();
                if let Some((_, t)) = self.act.take() {
                    t.abort();
                }
                self.d.tasks.lock().unwrap_or_else(|e| e.into_inner()).clear();
                self.handle = None;
                self.transcript.clear();
                self.last_act = None;
                self.new_request = true;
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
                self.new_request = true;
                self.answer_heard = None;
                self.transcript.user(&t);
                self.turn_begun = true;
                let remember = self.d.cfg.lock().unwrap().remember;
                self.d.tasks.lock().unwrap_or_else(|e| e.into_inner()).begin(&t, remember);
                tracing::info!("user (typed): {t}");
                self.send(json!({ "realtimeInput": { "text": t } }));
            }
        }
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
                self.new_request = true;
                self.answer_heard = None;
                if !self.turn_begun {
                    self.turn_begun = true;
                    if self.active_tool.is_some() || !self.tool_queue.is_empty() {
                        self.d.abort.abort();
                        self.stop_active_tools("Superseded by a newer user request; ignore the previous task.");
                    }
                    let request = memory::clean(&self.transcript.user);
                    let remember = self.d.cfg.lock().unwrap().remember;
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
            if let Some((a, task)) = &self.act
                && *a == id
            {
                task.abort();
                self.d.abort.abort();
                self.act = None;
            }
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
        for (id, name, args) in p.calls {
            self.tool(id, name, args);
        }
        self.pump_tools();
    }

    fn tool(&mut self, id: String, name: String, args: Value) {
        let epoch = self.epoch;
        let ev = self.ev.clone();
        let call_id = id.clone();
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
                if let Some((_, t)) = self.act.take() {
                    t.abort();
                }
                done(json!({ "output": "Stopped." }));
            }
            "cancel_task" => {
                self.d.abort.abort();
                self.d.tasks.lock().unwrap_or_else(|e| e.into_inner()).cancel();
                self.turn_begun = false;
                self.stop_active_tools(crate::safety::STOPPED);
                if let Some((_, t)) = self.act.take() {
                    t.abort();
                }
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
            "act" => {
                let task = args["task"].as_str().unwrap_or("").to_string();
                let active_running = self.act.as_ref().is_some_and(|(_, t)| !t.is_finished());
                match act_decision(self.new_request, active_running) {
                    ActDecision::Duplicate => {
                        tracing::info!("act ignored: no new user request (task {})", if active_running { "still running" } else { "already finished" });
                        let message = if active_running {
                            "A task for the current request is still running. Wait for its result; do not call act again."
                        } else {
                            "The current request was already handled or is finishing. Do not call act again unless the user gives a new instruction."
                        };
                        self.send(json!({
                            "toolResponse": { "functionResponses": [{
                                "id": call_id,
                                "name": "act",
                                "response": { "status": "working", "message": message },
                            }] }
                        }));
                        return;
                    }
                    ActDecision::Run | ActDecision::Supersede => {}
                }
                self.new_request = false;
                let mut notes = memory::clip_chars(&memory::clean(args["context"].as_str().unwrap_or("")), NOTES_CHARS);
                if self.act.as_ref().is_some_and(|(_, t)| !t.is_finished())
                    && let Some(prev) = &self.last_act
                {
                    notes = redirected_notes(prev, &notes);
                }
                // Observed workspace state and reference hints travel with the task, not as instructions.
                let ws = self.d.workspace.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(block) = ws.prompt_block() {
                    notes = format!("{notes}\n{}", memory::clip_chars(&block, 1200));
                }
                if let Some(hint) = ws.reference_hint(&format!("{task} {notes}")) {
                    notes = format!("{notes}\n{hint}");
                }
                drop(ws);
                self.last_act = Some(task.clone());
                let conversation = self.transcript.tail();
                let handoff = Handoff { conversation, notes };
                let remember = self.d.cfg.lock().unwrap().remember;
                let history = self.d.history.clone();
                let hands = self.d.hands.clone();
                let planner = (self.d.planner)();
                let ui = self.d.ui.clone();
                let abort = self.d.abort.clone();
                let generation = self.act_gen.fetch_add(1, Ordering::SeqCst) + 1;
                let current = self.act_gen.clone();
                // A new request replaces the running one: the user has moved on, so the old task must not keep acting
                // (or asking for approval) behind the new one.
                if let Some((old_id, old)) = self.act.take()
                    && !old.is_finished()
                {
                    old.abort();
                    self.d.approvals.resolve(false);
                    // Answer the old call now and drop its own completion if abort lost the race.
                    self.cancelled.insert(old_id.clone());
                    tracing::info!("act superseded the previous task");
                    self.send(json!({
                        "toolResponse": { "functionResponses": [{
                            "id": old_id,
                            "name": "act",
                            "response": { "status": "cancelled", "message": "Superseded by a newer request; ignore the previous task. Do not call act again for the new request; wait for its result." },
                        }] }
                    }));
                }
                let handle = tokio::spawn(async move {
                    if abort.stopped() {
                        return done(json!({ "error": crate::safety::STOPPED }));
                    }
                    let started = Instant::now();
                    ui.status(format!("Working: {task}"));
                    // Dropped when the task ends or is aborted, so the orb never stays in "working".
                    struct Busy(Ui, Arc<AtomicU64>, u64);
                    impl Drop for Busy {
                        fn drop(&mut self) {
                            if self.1.load(Ordering::SeqCst) == self.2 {
                                self.0.send(UiEvent::Working(false));
                            }
                        }
                    }
                    ui.send(UiEvent::Working(true));
                    let _busy = Busy(ui.clone(), current, generation);
                    tracing::info!("act: {task}");
                    let mut h = hands.lock().await;
                    let report = match crate::planner::instant(&mut h, &task).await {
                        Some(r) => r,
                        None => planner.run_with(&mut h, &task, &handoff).await,
                    };
                    if report.status == "stopped" {
                        h.release();
                    }
                    drop(h);
                    let declined = report.message.to_lowercase().contains("declined") || report.steps.iter().any(|s| s.to_lowercase().contains("declined"));
                    if remember && report.status == "done" && !report.steps.is_empty() && !declined {
                        let ms = started.elapsed().as_millis() as u64;
                        if let Err(e) = history.record(&task, &report.steps, ms) {
                            tracing::warn!("history save failed: {e}");
                        }
                    }
                    ui.status(match report.status {
                        "done" => "Done".to_string(),
                        "question" => "Waiting for your answer".into(),
                        other => other.to_string(),
                    });
                    done(report.json());
                });
                self.act = Some((call_id, handle));
                self.refresh_active();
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
    fn declares_memory_tools_and_optional_act_context() {
        let d = declarations();
        let tools = d.as_array().unwrap();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert!(names.contains(&"act") && names.contains(&"remember") && names.contains(&"forget_memory"), "{names:?}");
        assert!(tools.iter().all(|t| t["behavior"] == "NON_BLOCKING"));
        let act = tools.iter().find(|t| t["name"] == "act").unwrap();
        assert!(act["parameters"]["properties"].get("context").is_some());
        let required = act["parameters"]["required"].as_array().unwrap();
        assert_eq!(required, &[json!("task")]);
    }

    #[test]
    fn transcript_rolls_bounds_keeps_pending_and_clears() {
        let mut t = Transcript::default();
        t.user("hello there");
        t.model("hi");
        t.flush();
        assert_eq!(t.tail(), "User: hello there\nOttoman: hi");

        t.user("do what we discussed");
        assert!(t.tail().contains("User: do what we discussed"));
        t.flush();
        for i in 0..20 {
            t.user(&format!("turn {i}"));
            t.flush();
        }
        assert!(t.turns.len() <= TRANSCRIPT_TURNS);
        assert!(!t.tail().contains("turn 0"));
        assert!(t.tail().contains("turn 19"));

        t.user(&"x".repeat(3000));
        let tail = t.tail();
        assert!(tail.chars().count() <= TRANSCRIPT_CHARS, "{}", tail.chars().count());
        assert!(tail.starts_with('…'));

        t.clear();
        assert!(t.tail().is_empty());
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
            "toolCall": { "functionCalls": [{ "id": "1", "name": "act", "args": { "task": "x" } }] },
            "toolCallCancellation": { "ids": ["0"] },
        });
        let p = parse(&m);
        assert!(p.interrupted);
        assert_eq!(p.user_text.as_deref(), Some("yes"));
        assert_eq!(p.handle.as_deref(), Some("abc"));
        assert_eq!(p.audio, vec![vec![1, 0]]);
        assert_eq!(p.calls[0].1, "act");
        assert_eq!(p.cancelled, vec!["0".to_string()]);
        assert!(parse(&json!({ "setupComplete": {} })).setup_complete);
    }

    #[test]
    fn act_only_supersedes_on_a_new_user_request() {
        assert_eq!(act_decision(true, false), ActDecision::Run);
        assert_eq!(act_decision(true, true), ActDecision::Supersede);
        assert_eq!(act_decision(false, true), ActDecision::Duplicate);
        assert_eq!(act_decision(false, false), ActDecision::Duplicate);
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

    #[test]
    fn redirection_carries_the_interrupted_task_and_stays_bounded() {
        let n = redirected_notes("book a flight to Oslo", "open the cheaper tab");
        assert!(n.contains("open the cheaper tab"));
        assert!(n.contains("book a flight to Oslo"));
        assert!(n.contains("do not redo completed steps"));
        assert_eq!(redirected_notes("", "open Notepad"), "open Notepad");
        let long = redirected_notes(&"x".repeat(500), &"y".repeat(1000));
        assert!(long.chars().count() <= NOTES_CHARS);
    }
}
