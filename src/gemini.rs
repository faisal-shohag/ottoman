//! Gemini Live session over a raw WebSocket: mic audio in, speech out, transcripts, and the primary brain's tools.
//! Session rules carried over from the old live.ts: resumption handles, "already connected" retries, at most three
//! failures in a row, goAway reconnects, tool-call cancellation, a generation counter so a replaced session's events
//! are ignored, and `muted` after Stop. Structured tools run through the pipeline scheduler (`pipeline.rs`): computer work stays serial and
//! ordered, independent/read-only/memory work and approval waits overlap it. Gemini Live is the only brain.

use std::{
    collections::{HashMap, HashSet, VecDeque},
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
    pipeline::{Class, Scheduler},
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
    setup_thinking(model, voice, system, handle, "LOW")
}

/// [`setup`] with the user's thinking level ("LOW" snappy / "MEDIUM" deliberate).
pub fn setup_thinking(model: &str, voice: &str, system: &str, handle: Option<&str>, thinking: &str) -> Value {
    let mut gen_cfg = json!({
        "responseModalities": ["AUDIO"],
        // Pages are read by tools (refs and text); MEDIUM keeps screenshots readable at about half the context of
        // HIGH, so live frames push the user's earlier instructions out of the sliding window less often.
        "mediaResolution": "MEDIA_RESOLUTION_MEDIUM",
        "speechConfig": { "voiceConfig": { "prebuiltVoiceConfig": { "voiceName": voice } } },
    });
    // Extended-thinking Live models refuse to start without a thinking level; LOW keeps voice replies snappy.
    if model.to_lowercase().contains("thinking") {
        gen_cfg["thinkingConfig"] = json!({ "thinkingLevel": if thinking.eq_ignore_ascii_case("MEDIUM") { "MEDIUM" } else { "LOW" } });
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
    /// Prompt and response tokens from `usageMetadata`, when the message carries it.
    pub tokens: Option<(u64, u64)>,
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
    let u = &m["usageMetadata"];
    if u.is_object() {
        let out = u["responseTokenCount"].as_u64().or_else(|| u["candidatesTokenCount"].as_u64()).unwrap_or(0);
        p.tokens = Some((u["promptTokenCount"].as_u64().unwrap_or(0), out));
    }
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
    /// User-confirmed macros for the local reflex layer.
    pub macros: Arc<crate::reflex::Macros>,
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
    ToolDone(u64, String, String, Value, Option<Vec<u8>>, Duration),
    /// One live frame (JPEG) from the streamer, to send as `realtimeInput.video` if still allowed.
    LiveFrame(Vec<u8>),
    /// One formatted perception batch from the bus consumer, to inject if still allowed.
    Perception(String),
    /// Speech transcript stopped growing: check whether the complete utterance is a reflex command.
    ReflexCheck(u64),
    /// A reflex/macro finished running through Hands.
    ReflexDone(Box<ReflexDone>),
    Reconnect,
    /// The model has been silent since a tool result: nudge it once if nothing else happened (token matches).
    Nudge(u64, u64),
}

/// Live frames keep flowing this long after a tool ends, so the model sees the result land (pages load late).
const FRAME_GRACE: Duration = Duration::from_millis(1500);
/// Silence after a tool result, during a task, before the model is nudged once to continue or wrap up.
const NUDGE_AFTER: Duration = Duration::from_secs(8);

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
            scheduler: Scheduler::default(),
            calls: HashMap::new(),
            handles: HashMap::new(),
            batches: VecDeque::new(),
            next_batch: 0,
            turn_begun: false,
            dedupe: crate::reflex::Dedupe::default(),
            reflex_gen: 0,
            reflex_busy: false,
            started: Instant::now(),
            task_active,
            perception_active,
            tool_ended: None,
            nudge_seq: 0,
            renew_pending: false,
        };
        while let Some(e) = ev_rx.recv().await {
            s.on(e).await;
        }
    });
    cmd_tx
}

/// Outcome of one reflex/macro execution.
struct ReflexDone {
    label: String,
    ok: bool,
    text: String,
    suppress: Option<crate::reflex::Suppress>,
    /// The original typed text, when the reflex came from typing (fallback goes to the model).
    typed: Option<String>,
    macro_phrase: Option<String>,
    started: Instant,
}

/// One queued or running tool call.
struct Call {
    name: String,
    args: Value,
    class: Class,
    batch: usize,
}

enum SlotState {
    Pending,
    Done(Value, Option<Vec<u8>>),
    /// Cancelled by the model; resolved without a response.
    Cancelled,
    Sent,
}

struct Slot {
    id: String,
    name: String,
    state: SlotState,
}

/// The calls from one model response, answered in their original order.
struct Batch {
    seq: usize,
    slots: Vec<Slot>,
    started: Option<Instant>,
    durations: Duration,
    resolved: usize,
    counted: bool,
}

struct Session {
    d: Deps,
    /// Ottoman's words in the current turn, for the reply bubble.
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
    /// Pipeline scheduler deciding which queued calls may start (see `pipeline.rs`).
    scheduler: Scheduler,
    /// Queued/running calls by id, and their task handles while running.
    calls: HashMap<String, Call>,
    handles: HashMap<String, tokio::task::JoinHandle<()>>,
    /// Tool-call batches in arrival order; responses flush in call order (longest finished prefix first).
    batches: VecDeque<Batch>,
    next_batch: usize,
    /// Whether a task was already begun for the current user turn.
    turn_begun: bool,
    /// Double-act suppression tokens minted by successful reflexes.
    dedupe: crate::reflex::Dedupe,
    /// Generation counter invalidating stale speech-reflex debounce checks.
    reflex_gen: u64,
    /// A reflex/macro is currently executing through Hands.
    reflex_busy: bool,
    /// Session start, the dedupe clock's epoch.
    started: Instant,
    /// Shared with the frame streamer: true while a structured tool is running.
    task_active: Arc<AtomicBool>,
    /// Shared with the frame streamer: true while perception deltas may flow (task/turn active).
    perception_active: Arc<AtomicBool>,
    /// When the last tool finished, for the live-frame grace period.
    tool_ended: Option<Instant>,
    /// Bumped by anything the model or user says; a nudge fires only if it is unchanged.
    nudge_seq: u64,
    /// The server sent goAway while tools ran: renew the session as soon as they finish.
    renew_pending: bool,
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
        let mut last_on: Option<Instant> = None;
        let mut tick: u64 = 0;
        loop {
            tokio::time::sleep(Duration::from_millis(crate::frames::FRAME_INTERVAL_MS)).await;
            // A tool running, or one that just ended (grace), so the model sees its result land.
            if task_active.load(Ordering::SeqCst) {
                last_on = Some(Instant::now());
            }
            let active = last_on.is_some_and(|t| t.elapsed() < FRAME_GRACE);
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
    fn refresh_active(&mut self) {
        let busy = !self.scheduler.is_empty();
        if !busy && self.task_active.load(Ordering::SeqCst) {
            self.tool_ended = Some(Instant::now());
        }
        self.task_active.store(busy, Ordering::SeqCst);
        self.refresh_perception();
    }

    /// Opens the perception bus only while a task/turn is active in a live, unmuted, unstopped session
    /// with the setting on. Call after anything that changes turn/tool/mute/setup state.
    fn refresh_perception(&self) {
        let active = self.setup && (self.turn_begun || !self.scheduler.is_empty());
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
        if !cfg.batch_steps {
            system = crate::prompt::without_run_steps(&system);
        }
        if !cfg.done_check {
            system = crate::prompt::without_done_check(&system);
        }
        let mut setup_msg = setup_thinking(&cfg.model, &cfg.voice, &system, self.handle.as_deref(), &cfg.thinking);
        if !cfg.batch_steps
            && let Some(d) = setup_msg["setup"]["tools"][0]["functionDeclarations"].as_array_mut()
        {
            d.retain(|t| t["name"] != "run_steps");
        }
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

    /// Aborts queued/running structured tools without sending responses (session replacement / Clear).
    fn discard_tools(&mut self) {
        for (_, handle) in self.handles.drain() {
            handle.abort();
        }
        self.scheduler.clear();
        self.calls.clear();
        self.batches.clear();
        self.refresh_active();
    }

    /// Stops queued/running structured tools and answers their calls with an error, in call order.
    /// Already-finished calls in the same batches keep their real results.
    fn stop_active_tools(&mut self, reason: &str) {
        for (_, handle) in self.handles.drain() {
            handle.abort();
        }
        self.scheduler.clear();
        self.calls.clear();
        let mut resolved: Vec<(usize, String)> = vec![];
        for batch in &mut self.batches {
            for slot in &mut batch.slots {
                if matches!(slot.state, SlotState::Pending) && self.cancelled.contains(&slot.id) {
                    slot.state = SlotState::Cancelled;
                    resolved.push((batch.seq, slot.id.clone()));
                } else if matches!(slot.state, SlotState::Pending) {
                    slot.state = SlotState::Done(
                        json!({ "success": false, "action": slot.name, "error_code": "STOPPED", "message": reason, "workspace_changed": false, "observation_available": false, "recoverable": false, "requires_new_observation": false }),
                        None,
                    );
                    resolved.push((batch.seq, slot.id.clone()));
                }
            }
        }
        for (seq, id) in resolved {
            self.note_resolved(seq, &id, Duration::ZERO);
        }
        self.flush_responses();
        self.d.ui.send(UiEvent::Working(false));
        self.refresh_active();
    }

    /// Records one resolved slot; when a batch fully resolves, logs its pipelining metrics.
    fn note_resolved(&mut self, seq: usize, _id: &str, duration: Duration) {
        let peak = self.scheduler.peak() as u64;
        if let Some(batch) = self.batches.iter_mut().find(|b| b.seq == seq) {
            batch.resolved += 1;
            batch.durations += duration;
            if batch.resolved >= batch.slots.len() && !batch.counted {
                batch.counted = true;
                let wall = batch.started.map(|t| t.elapsed()).unwrap_or(Duration::ZERO);
                let saved = if batch.slots.len() > 1 { batch.durations.saturating_sub(wall) } else { Duration::ZERO };
                crate::metrics::batch(batch.slots.len() as u64, peak, saved);
                if batch.slots.len() > 1 {
                    tracing::info!(
                        "timing: batch {} calls, wall {} ms, summed {} ms, overlap saved ~{} ms",
                        batch.slots.len(),
                        wall.as_millis(),
                        batch.durations.as_millis(),
                        saved.as_millis()
                    );
                }
            }
        }
    }

    /// Completes one slot with a result (used for validation errors, skips and stops).
    fn complete_slot(&mut self, seq: usize, id: &str, response: Value) {
        if let Some(batch) = self.batches.iter_mut().find(|b| b.seq == seq)
            && let Some(slot) = batch.slots.iter_mut().find(|s| s.id == id)
            && matches!(slot.state, SlotState::Pending)
        {
            slot.state = SlotState::Done(response, None);
            self.note_resolved(seq, id, Duration::ZERO);
        }
    }

    /// Sends finished responses in original call order: the longest finished prefix of the oldest batch,
    /// then on into later batches. Cancelled slots resolve silently. Frames go out just before the
    /// response that produced them, in the same order.
    fn flush_responses(&mut self) {
        loop {
            let Some(batch) = self.batches.front_mut() else { return };
            let mut responses: Vec<Value> = vec![];
            let mut frames: Vec<Vec<u8>> = vec![];
            for slot in &mut batch.slots {
                match std::mem::replace(&mut slot.state, SlotState::Sent) {
                    SlotState::Done(response, frame) => {
                        if let Some(f) = frame {
                            frames.push(f);
                        }
                        responses.push(json!({ "id": slot.id, "name": slot.name, "response": response }));
                    }
                    SlotState::Cancelled | SlotState::Sent => {}
                    SlotState::Pending => {
                        slot.state = SlotState::Pending;
                        break;
                    }
                }
            }
            let drained = batch.slots.iter().all(|s| matches!(s.state, SlotState::Sent));
            if drained {
                self.batches.pop_front();
            }
            if responses.is_empty() && !drained {
                return;
            }
            for frame in &frames {
                self.send_frame(frame);
            }
            if !responses.is_empty() {
                self.send(json!({ "toolResponse": { "functionResponses": responses } }));
                self.arm_nudge();
            }
            if !drained {
                return;
            }
        }
    }

    /// Cancels later computer-work slots in a batch after a failure or a declined approval: the model
    /// batched them assuming the earlier call succeeded, so running them could act on a wrong state
    /// (or, after a decline, do the very thing the user just refused). Independent, read-only and
    /// memory calls in the batch still run; their results stay in order.
    fn cancel_batch_rest(&mut self, seq: usize, after_id: &str, code: &str, message: &str) {
        let mut targets: Vec<String> = vec![];
        if let Some(batch) = self.batches.iter().find(|b| b.seq == seq) {
            let mut past = false;
            for slot in &batch.slots {
                if past
                    && matches!(slot.state, SlotState::Pending)
                    && self.calls.get(&slot.id).is_some_and(|c| matches!(c.class, Class::Hands | Class::Approval))
                {
                    targets.push(slot.id.clone());
                }
                if slot.id == after_id {
                    past = true;
                }
            }
        }
        for id in targets {
            self.scheduler.cancel(&id);
            self.calls.remove(&id);
            self.complete_slot(
                seq,
                &id,
                json!({ "success": false, "action": self.batches.iter().find(|b| b.seq == seq).and_then(|b| b.slots.iter().find(|s| s.id == id)).map(|s| s.name.clone()).unwrap_or_default(), "error_code": code, "message": message, "workspace_changed": false, "observation_available": false, "recoverable": true, "requires_new_observation": true }),
            );
        }
    }

    /// Starts every queued call the scheduler allows, overlapping independent work around computer work.
    fn pump_tools(&mut self) {
        loop {
            let startable = self.scheduler.startable();
            if startable.is_empty() {
                break;
            }
            let mut progressed = false;
            for id in startable {
                let Some(call) = self.calls.get(&id) else { continue };
                if self.cancelled.remove(&id) {
                    let seq = call.batch;
                    self.scheduler.cancel(&id);
                    self.calls.remove(&id);
                    if let Some(batch) = self.batches.iter_mut().find(|b| b.seq == seq)
                        && let Some(slot) = batch.slots.iter_mut().find(|s| s.id == id)
                    {
                        slot.state = SlotState::Cancelled;
                    }
                    self.note_resolved(seq, &id, Duration::ZERO);
                    progressed = true;
                    continue;
                }
                // After Stop, queued computer work answers STOPPED instead of running. Arithmetic and
                // memory writes are harmless and keep their old immediate behaviour.
                if self.d.abort.stopped() && matches!(call.class, Class::Hands | Class::Approval | Class::ReadOnly) {
                    let (seq, name) = (call.batch, call.name.clone());
                    self.scheduler.cancel(&id);
                    self.calls.remove(&id);
                    self.complete_slot(
                        seq,
                        &id,
                        json!({ "success": false, "action": name, "error_code": "STOPPED", "message": crate::safety::STOPPED, "workspace_changed": false, "observation_available": false, "recoverable": false, "requires_new_observation": false }),
                    );
                    progressed = true;
                    continue;
                }
                self.spawn_call(&id);
                progressed = true;
            }
            self.flush_responses();
            if !progressed {
                break;
            }
        }
        if self.scheduler.is_empty() {
            self.d.ui.send(UiEvent::Working(false));
            // Tools done: the model is thinking about what to do/say next (or the turn is over).
            self.d.ui.send(UiEvent::State(if self.turn_begun { crate::orb::OrbState::Thinking } else { crate::orb::OrbState::Idle }));
            let (done, current) = self.d.tasks.lock().unwrap_or_else(|e| e.into_inner()).progress_snapshot();
            self.d.ui.send(UiEvent::Progress { done, current });
        }
        self.refresh_active();
    }

    /// Spawns one scheduled call. Computer work locks `Hands` (the scheduler guarantees it is alone);
    /// snapshot reads, arithmetic, memory and approvals run without that lock, overlapping it.
    fn spawn_call(&mut self, id: &str) {
        let Some(call) = self.calls.remove(id) else { return };
        self.scheduler.started(id);
        if let Some(batch) = self.batches.iter_mut().find(|b| b.seq == call.batch)
            && batch.started.is_none()
        {
            batch.started = Some(Instant::now());
        }
        let epoch = self.epoch;
        let ev = self.ev.clone();
        let call_id = id.to_string();
        let name = call.name.clone();
        let args = call.args;
        let class = call.class;
        self.d.ui.send(UiEvent::Working(true));
        self.d.ui.send(UiEvent::State(crate::orb::OrbState::for_tool(&name)));
        {
            let (done, _) = self.d.tasks.lock().unwrap_or_else(|e| e.into_inner()).progress_snapshot();
            self.d.ui.send(UiEvent::Progress { done, current: Some(crate::orb::step_label(&name).into()) });
        }
        self.d.ui.status(format!("Working: {name}"));
        let hands = self.d.hands.clone();
        let tasks = self.d.tasks.clone();
        let abort = self.d.abort.clone();
        let gate = self.d.gate.clone();
        let memory = self.d.memory.clone();
        let workspace = self.d.workspace.clone();
        let remember = self.d.cfg.lock().map(|c| c.remember).unwrap_or(false);
        let handle = tokio::spawn(async move {
            let started = Instant::now();
            let (response, frame) = match class {
                Class::Hands => {
                    let mut h = hands.lock().await;
                    let reply = crate::tools::execute(&mut h, &tasks, &abort, &name, args).await;
                    (reply.response, reply.frame)
                }
                Class::ReadOnly => {
                    let reply = crate::tools::execute_readonly(&workspace, &tasks, &name, args);
                    (reply.response, reply.frame)
                }
                Class::Approval => {
                    // The scheduler kept computer work out, so the scope is read from settled state and
                    // the exact-action grant binds to where the work will happen.
                    let summary = args["summary"].as_str().unwrap_or("").to_string();
                    let (scope, target) = {
                        let mut h = hands.lock().await;
                        let target = match crate::tools::target_ref(&args["target"]) {
                            Some(r) => h.click_target(r).await,
                            None => None,
                        };
                        (h.scope_now().await, target)
                    };
                    let ok = gate.confirm_for(&summary, scope, target).await;
                    (
                        json!({ "approved": ok, "output": if ok { "User approved. Do the action now." } else { "User declined. Do not do it; ask what to do instead." } }),
                        None,
                    )
                }
                Class::Memory if name == "remember" => {
                    if !remember {
                        (json!({ "error": "Remembering is turned off in Settings." }), None)
                    } else {
                        let fact = args["fact"].as_str().unwrap_or("");
                        (
                            match memory.add(fact) {
                                Ok(saved) => json!({ "output": format!("Saved for future conversations: {saved}") }),
                                Err(e) => json!({ "error": e }),
                            },
                            None,
                        )
                    }
                }
                Class::Memory => {
                    if !remember {
                        (json!({ "error": "Remembering is turned off in Settings." }), None)
                    } else {
                        let query = args["query"].as_str().unwrap_or("").trim();
                        if is_clear_all(query) {
                            (
                                match memory.clear() {
                                    Ok(()) => json!({ "output": "Forgot everything Ottoman remembered." }),
                                    Err(e) => json!({ "error": e }),
                                },
                                None,
                            )
                        } else {
                            (
                                match memory.forget(query) {
                                    Ok(r) if r.is_empty() => json!({ "output": "No remembered fact matched that." }),
                                    Ok(r) => json!({ "output": format!("Forgot: {}", r.join("; ")) }),
                                    Err(e) => json!({ "error": e }),
                                },
                                None,
                            )
                        }
                    }
                }
                Class::Independent if name == "annotate" => {
                    crate::overlay::clear();
                    (
                        json!({ "success": true, "action": "annotate", "result": "Cleared the on-screen drawings.", "workspace_changed": false, "observation_available": true, "recoverable": false, "requires_new_observation": false }),
                        None,
                    )
                }
                Class::Independent => {
                    let e = args["expression"].as_str().unwrap_or("");
                    (
                        match calc::calculate(e) {
                            Ok(v) => json!({ "output": format!("{e} = {}", calc::format(v)) }),
                            Err(err) => json!({ "error": err }),
                        },
                        None,
                    )
                }
            };
            crate::metrics::record(crate::metrics::Stage::of_tool(&name), started.elapsed());
            crate::metrics::tool_call();
            tracing::info!("timing: tool {name} {} ms", started.elapsed().as_millis());
            let _ = ev.send(Event::ToolDone(epoch, call_id, name, response, frame, started.elapsed()));
        });
        self.handles.insert(id.to_string(), handle);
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

    /// After a tool result, waits for the model; if it says nothing for `NUDGE_AFTER`, `nudge` asks it once to
    /// go on. Live models sometimes go quiet after a result, which looks like a hang.
    fn arm_nudge(&mut self) {
        self.nudge_seq += 1;
        let (ev, epoch, token) = (self.ev.clone(), self.epoch, self.nudge_seq);
        tokio::spawn(async move {
            tokio::time::sleep(NUDGE_AFTER).await;
            let _ = ev.send(Event::Nudge(epoch, token));
        });
    }

    fn nudge(&mut self, epoch: u64, token: u64) {
        let task = self.d.tasks.lock().map(|t| t.is_active()).unwrap_or(false);
        if epoch != self.epoch
            || token != self.nudge_seq
            || !task
            || !self.setup
            || self.out.is_none()
            || self.muted
            || self.d.abort.stopped()
            || !self.scheduler.is_empty()
            || self.d.approvals.pending().is_some()
        {
            return;
        }
        self.nudge_seq += 1;
        tracing::info!("model silent {} s after a tool result; nudging it to continue", NUDGE_AFTER.as_secs());
        self.send(json!({ "clientContent": {
            "turns": [{ "role": "user", "parts": [{ "text": "[status] The last tool result is in. Continue the task with your next step, or, if it is done, tell the user briefly. Safety rules are unchanged." }] }],
            "turnComplete": true
        } }));
    }

    async fn on(&mut self, e: Event) {
        match e {
            Event::Cmd(c) => {
                self.nudge_seq += 1;
                self.command(c).await
            }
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
                    self.d.ui.send(UiEvent::State(crate::orb::OrbState::Error));
                    self.d.ui.toast(format!("Cannot reach Gemini: {err}"));
                }
            }
            Event::Nudge(epoch, token) => self.nudge(epoch, token),
            Event::Server(epoch, v) => {
                if epoch == self.epoch {
                    self.server(v);
                }
            }
            Event::Closed(epoch, reason) => self.closed(epoch, reason),
            Event::LiveFrame(jpeg) => {
                // Re-check at send time: never while idle, stopped, muted, or without a live session.
                let recent = self.task_active.load(Ordering::SeqCst) || self.tool_ended.is_some_and(|t| t.elapsed() < FRAME_GRACE);
                if self.setup && self.out.is_some() && !self.muted && !self.d.abort.stopped() && recent {
                    let data = base64::engine::general_purpose::STANDARD.encode(&jpeg);
                    self.send(json!({ "realtimeInput": { "video": { "data": data, "mimeType": "image/jpeg" } } }));
                }
            }
            Event::Perception(text) => {
                // Re-check at inject time: never while idle, stopped, muted, or without a live session.
                // turnComplete stays false so the note informs the current turn instead of starting one.
                let enabled = self.d.cfg.lock().map(|c| c.perception_updates).unwrap_or(false);
                let active = self.turn_begun || !self.scheduler.is_empty();
                if self.setup && self.out.is_some() && crate::perception::may_emit(enabled, active, self.d.abort.stopped(), self.muted) {
                    self.send(json!({
                        "clientContent": {
                            "turns": [{ "role": "user", "parts": [{ "text": text }] }],
                            "turnComplete": false
                        }
                    }));
                }
            }
            Event::ReflexCheck(generation) => {
                // The transcript stopped growing, so the utterance is complete. Speech already reached
                // the model, so a successful reflex also mints a dedupe token and sends a [reflex]
                // note; if the model already started tools, the reflex stands down entirely.
                if generation == self.reflex_gen && !self.reflex_busy {
                    let enabled = self.d.cfg.lock().map(|c| c.reflexes).unwrap_or(false);
                    let may = crate::reflex::may_fire(
                        enabled,
                        true,
                        !self.scheduler.is_empty(),
                        self.d.approvals.pending().is_some(),
                        self.d.abort.stopped(),
                        self.muted,
                    );
                    if may {
                        let text = self.transcript.user.clone();
                        if let Some(hit) = self.reflex_match(&text) {
                            self.spawn_reflex(hit, None);
                        }
                    }
                }
            }
            Event::ReflexDone(done) => self.reflex_done(*done),
            Event::Reconnect => {
                if self.out.is_none() && (self.d.audio.mic_active() || !self.scheduler.is_empty()) {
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
            Event::ToolDone(epoch, id, name, response, frame, duration) => {
                self.handles.remove(&id);
                self.scheduler.finished(&id);
                // Tool calls belong to the session that sent them; answering an old call in a new session
                // makes the server close it. A replaced session already discarded its batches.
                if epoch != self.epoch {
                    self.refresh_active();
                    return;
                }
                if self.cancelled.remove(&id) {
                    self.pump_tools();
                    self.refresh_active();
                    return; // the model cancelled it; its slot already resolved silently
                }
                tracing::info!("tool {name} -> {response}");
                // The pill already shows the step and its number; after an edit the caption names the undo,
                // so tight safety never feels like silence. No "done" caption per step: it buried speech.
                if response["success"] == true && matches!(name.as_str(), "edit_document" | "type_text" | "app_type") {
                    self.d.ui.send(UiEvent::Caption("Say \u{201c}undo\u{201d} to revert".into()));
                }
                let seq = self.batches.iter().find(|b| b.slots.iter().any(|s| s.id == id)).map(|b| b.seq);
                if let Some(seq) = seq {
                    let args = Value::Null;
                    let declined = name == "confirm_action" && response["approved"] == false;
                    let failed = response["success"] == false && crate::pipeline::failure_cancels_batch(&name, &args);
                    if let Some(batch) = self.batches.iter_mut().find(|b| b.seq == seq)
                        && let Some(slot) = batch.slots.iter_mut().find(|s| s.id == id)
                        && matches!(slot.state, SlotState::Pending)
                    {
                        slot.state = SlotState::Done(response, frame);
                    }
                    self.note_resolved(seq, &id, duration);
                    if declined {
                        self.cancel_batch_rest(
                            seq,
                            &id,
                            "USER_DECLINED",
                            "Skipped: the user declined the approval earlier in this batch. Do not do it; ask what to do instead.",
                        );
                    } else if failed {
                        self.cancel_batch_rest(
                            seq,
                            &id,
                            "SKIPPED_AFTER_FAILURE",
                            "Skipped: an earlier call in this batch failed, so this was not run. Observe again and retry only what still applies.",
                        );
                    }
                }
                self.flush_responses();
                self.pump_tools();
                if self.renew_pending && self.scheduler.is_empty() {
                    self.renew_pending = false;
                    self.close_session();
                    self.connect();
                }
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
                // Typed text is a user turn in the same Live session, interchangeable with voice: it can
                // interrupt/redirect mid-task exactly like speech. It is never logged (transcript only,
                // like spoken words).
                let t = t.trim().to_string();
                if t.is_empty() {
                    return;
                }
                // A short typed yes/no answers a pending approval instead of starting a new task — the same
                // rule as speech, so "no" typed at the card can never become an instruction.
                if self.d.approvals.pending().is_some() && t.split_whitespace().count() <= 3 && crate::safety::spoken(&t).is_some() {
                    self.d.approvals.hear(&t);
                    return;
                }
                // Typed text is a complete utterance before the model sees it, so a routine command
                // can run locally and the model only gets a [reflex] note. While a task is running
                // the turn is a redirect and stays with the model.
                let enabled = self.d.cfg.lock().map(|c| c.reflexes).unwrap_or(false);
                if crate::reflex::may_fire(enabled, true, !self.scheduler.is_empty() || self.reflex_busy, false, false, false)
                    && let Some(hit) = self.reflex_match(&t)
                {
                    self.muted = false;
                    self.d.abort.reset();
                    self.answer_heard = None;
                    self.transcript.user(&t);
                    crate::metrics::begin(&t);
                    self.spawn_reflex(hit, Some(t));
                    self.refresh_perception();
                    return;
                }
                self.typed_turn(t);
            }
        }
        self.refresh_perception();
    }

    /// A typed user turn to the model (also the fallback when a typed reflex fails).
    fn typed_turn(&mut self, t: String) {
        self.muted = false;
        if !self.scheduler.is_empty() {
            crate::metrics::interruption();
            self.d.abort.abort();
            self.stop_active_tools("Superseded by a newer user request; ignore the previous task.");
        }
        self.d.abort.reset();
        self.answer_heard = None;
        self.transcript.user(&t);
        self.turn_begun = true;
        self.d.ui.send(UiEvent::State(crate::orb::OrbState::Thinking));
        let remember = self.d.cfg.lock().unwrap().remember;
        crate::metrics::begin(&t);
        self.d.tasks.lock().unwrap_or_else(|e| e.into_inner()).begin(&t, remember);
        self.send(json!({ "clientContent": { "turns": [{ "role": "user", "parts": [{ "text": t }] }], "turnComplete": true } }));
    }

    /// A built-in reflex or an enabled macro for this complete utterance, if any.
    fn reflex_match(&self, text: &str) -> Option<crate::reflex::Hit> {
        if let Some(hit) = crate::reflex::match_builtin(text) {
            return Some(hit);
        }
        self.d.macros.find_enabled(text).map(|m| crate::reflex::Hit {
            label: format!("Macro: {}", m.phrase),
            action: crate::reflex::Action::Macro { phrase: m.phrase, steps: m.steps },
            suppress: None,
        })
    }

    /// Runs a reflex: drawings/speed instantly, command lines/macros through Hands (every gate
    /// applies) on a spawned task so the actor never blocks.
    fn spawn_reflex(&mut self, hit: crate::reflex::Hit, typed: Option<String>) {
        use crate::reflex::Action;
        let started = Instant::now();
        let macro_phrase = match &hit.action {
            Action::Macro { phrase, .. } => Some(phrase.clone()),
            _ => None,
        };
        let steps = match hit.action {
            Action::ClearDrawings => {
                crate::overlay::clear();
                return self.reflex_done(ReflexDone {
                    label: hit.label,
                    ok: true,
                    text: "Drawings cleared.".into(),
                    suppress: hit.suppress,
                    typed,
                    macro_phrase,
                    started,
                });
            }
            Action::Speed(speed) => {
                {
                    let mut c = self.d.cfg.lock().unwrap_or_else(|e| e.into_inner());
                    c.speed = speed;
                    let _ = c.save();
                }
                crate::pointer::set_speed(speed);
                return self.reflex_done(ReflexDone {
                    label: hit.label,
                    ok: true,
                    text: format!("Speed is now {}.", speed.label()),
                    suppress: hit.suppress,
                    typed,
                    macro_phrase,
                    started,
                });
            }
            Action::Lines(lines) => lines,
            Action::Macro { steps, .. } => steps,
        };
        self.reflex_busy = true;
        let hands = self.d.hands.clone();
        let ev = self.ev.clone();
        let (label, suppress) = (hit.label, hit.suppress);
        tokio::spawn(async move {
            let mut h = hands.lock().await;
            h.begin();
            let mut ok = true;
            let mut text = String::new();
            for line in &steps {
                // Replay aborts on the first step that does not succeed; the model takes over from
                // there instead of the macro ploughing on against a changed screen.
                let step = match crate::commands::parse(line) {
                    Some(Ok(cmd)) => h.run(line, cmd).await,
                    _ => crate::hands::Step::Did { ok: false, text: format!("Cannot run `{line}`.") },
                };
                match step {
                    crate::hands::Step::Did { ok: step_ok, text: t } => {
                        text = t;
                        if !step_ok {
                            ok = false;
                            break;
                        }
                    }
                    _ => {
                        ok = false;
                        text = "Unexpected result.".into();
                        break;
                    }
                }
            }
            let _ = ev.send(Event::ReflexDone(Box::new(ReflexDone { label, ok, text, suppress, typed, macro_phrase, started })));
        });
    }

    fn reflex_done(&mut self, done: ReflexDone) {
        self.reflex_busy = false;
        crate::metrics::reflex(done.started.elapsed());
        if let Some(phrase) = &done.macro_phrase {
            crate::metrics::macro_executed(!done.ok);
            self.d.macros.record_use(phrase, done.ok);
        }
        tracing::info!("reflex {} -> {} ({} ms)", done.label, if done.ok { "done" } else { "failed" }, done.started.elapsed().as_millis());
        if done.ok {
            self.d.ui.send(UiEvent::Caption(done.label.clone()));
            if let Some(suppress) = done.suppress {
                self.dedupe.mint(suppress, self.started.elapsed().as_millis() as u64);
            }
            // Keep the single brain coherent: it learns what already ran and must not repeat it.
            // turnComplete stays false so the note itself never starts a model turn.
            self.send(json!({
                "clientContent": {
                    "turns": [{ "role": "user", "parts": [{ "text": format!("[reflex] Already done locally: {}. Do not repeat it; acknowledge briefly or stay silent.", done.label) }] }],
                    "turnComplete": false
                }
            }));
            if done.typed.is_some() {
                crate::metrics::finish("reflex");
                self.turn_begun = false;
            }
        } else if let Some(t) = done.typed {
            // Typed reflex failed: the model gets the original request, exactly as if no reflex ran.
            crate::metrics::finish("reflex_failed");
            self.typed_turn(t);
        } else if done.macro_phrase.is_some() {
            // Spoken macro stopped partway: the model already has the request; tell it what remains.
            self.send(json!({
                "clientContent": {
                    "turns": [{ "role": "user", "parts": [{ "text": format!("[reflex] Macro stopped partway: {}. The remaining work is yours; observe before acting.", done.text) }] }],
                    "turnComplete": false
                }
            }));
        }
        self.refresh_perception();
    }

    /// After a turn, check history for repeated successful phrases worth suggesting as macros.
    /// Suggestions are disabled until the user enables them in Settings; told once via toast.
    fn suggest_macros(&mut self) {
        let (enabled, remember) = self.d.cfg.lock().map(|c| (c.reflexes, c.remember)).unwrap_or((false, false));
        if !enabled || !remember {
            return;
        }
        let fresh = self.d.macros.suggest_from(&self.d.history.entries());
        if !fresh.is_empty() {
            crate::metrics::macro_suggested(fresh.len() as u64);
            for m in &fresh {
                self.d.ui.toast(format!(
                    "You've asked \"{}\" {} times. Enable it as an instant macro in Settings → Macros if you'd like it to run locally.",
                    m.phrase, m.seen
                ));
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
        if p.model_text.is_some() || !p.audio.is_empty() || !p.calls.is_empty() || p.user_text.is_some() || p.interrupted {
            self.nudge_seq += 1;
        }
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
            // Server is about to end this session; reconnect with the latest handle. Not while tools run: closing
            // aborts them mid-action and their results never reach the model (a click "hung" for minutes). Renew
            // once they finish; if the server closes first, `closed` reconnects and their results are queued.
            if self.scheduler.is_empty() {
                self.close_session();
                self.connect();
            } else {
                self.renew_pending = true;
            }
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
                    self.d.ui.send(UiEvent::State(crate::orb::OrbState::Thinking));
                    self.d.ui.send(UiEvent::State(crate::orb::OrbState::Thinking));
                    if !self.scheduler.is_empty() {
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
            // Reflex debounce: if no more transcript fragments arrive shortly, the utterance is
            // complete and may be a routine command. Each fragment invalidates the previous check,
            // so a command that grows into a task ("scroll down... and open the third") never fires.
            self.reflex_gen += 1;
            let generation = self.reflex_gen;
            let ev = self.ev.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(650)).await;
                let _ = ev.send(Event::ReflexCheck(generation));
            });
        }
        if !self.muted {
            if let Some(t) = &p.model_text {
                tracing::info!("ottoman: {t}");
                self.transcript.model(t);
                self.spoken.push_str(t);
                // Skydive-style: the words appear as a bubble where Ottoman is working, not in the orb.
                crate::overlay::say(&self.spoken);
            }
            for a in &p.audio {
                self.d.audio.play(a);
            }
        }
        if let Some((prompt, response)) = p.tokens {
            crate::metrics::tokens(prompt, response);
        }
        if p.turn_complete {
            self.suggest_macros();
            if self.d.tasks.lock().unwrap_or_else(|e| e.into_inner()).unverified_claim(&self.transcript.model) {
                tracing::info!("unverified done claim: {}", crate::memory::clip_chars(&self.transcript.model, 200));
                crate::metrics::unverified_claim();
            }
        }
        if p.turn_complete || p.interrupted {
            self.transcript.flush();
            self.spoken.clear();
            crate::overlay::turn_over();
            self.answer_heard = None;
            self.turn_begun = false;
        }
        for id in p.cancelled {
            if let Some((class, running)) = self.scheduler.cancel(&id) {
                self.calls.remove(&id);
                if running && let Some(handle) = self.handles.remove(&id) {
                    handle.abort();
                }
                // Cancelling computer work or an approval stops the underlying action too, as before;
                // cancelling arithmetic/a snapshot read leaves everything else running.
                if matches!(class, Class::Hands | Class::Approval) {
                    self.d.abort.abort();
                    if class == Class::Approval {
                        self.d.approvals.resolve(false);
                    }
                }
                let seq = self.batches.iter().find(|b| b.slots.iter().any(|s| s.id == id)).map(|b| b.seq);
                if let Some(seq) = seq {
                    if let Some(batch) = self.batches.iter_mut().find(|b| b.seq == seq)
                        && let Some(slot) = batch.slots.iter_mut().find(|s| s.id == id)
                        && matches!(slot.state, SlotState::Pending)
                    {
                        slot.state = SlotState::Cancelled;
                    }
                    self.note_resolved(seq, &id, Duration::ZERO);
                }
            }
            self.cancelled.insert(id);
        }
        if !p.calls.is_empty() {
            crate::metrics::round_trip();
            self.enqueue_batch(p.calls);
        }
        self.pump_tools();
        self.refresh_perception();
    }

    /// Enqueues one model response's calls as a batch: validated at once (malformed calls fail without
    /// queueing behind a long action), classified for the scheduler, answered in original order.
    /// `stop_task`/`cancel_task` preempt everything queued or running, including their own batch.
    fn enqueue_batch(&mut self, calls: Vec<(String, String, Value)>) {
        let seq = self.next_batch;
        self.next_batch += 1;
        self.batches.push_back(Batch {
            seq,
            slots: calls.iter().map(|(id, name, _)| Slot { id: id.clone(), name: name.clone(), state: SlotState::Pending }).collect(),
            started: None,
            durations: Duration::ZERO,
            resolved: 0,
            counted: false,
        });
        let mut stop: Option<(String, String)> = None;
        for (id, name, args) in calls {
            match name.as_str() {
                "stop_task" | "cancel_task" => stop = Some((id, name)),
                _ if crate::tools::is_tool(&name) || matches!(name.as_str(), "calculate" | "remember" | "forget_memory" | "confirm_action") => {
                    // A reflex already did this exact thing locally (speech reached the model first);
                    // answer without running it again.
                    if self.dedupe.consume(&name, &args, self.started.elapsed().as_millis() as u64) {
                        self.complete_slot(
                            seq,
                            &id,
                            json!({ "success": true, "action": name, "result": "Already done locally by an instant command; do not repeat it.", "workspace_changed": true, "observation_available": true, "recoverable": true, "requires_new_observation": true }),
                        );
                        continue;
                    }
                    if let Err(e) = crate::tools::validate(&name, &args) {
                        self.complete_slot(
                            seq,
                            &id,
                            json!({ "success": false, "action": name, "error_code": "INVALID_ARGUMENTS", "message": e, "workspace_changed": false, "observation_available": true, "recoverable": true, "requires_new_observation": false }),
                        );
                        continue;
                    }
                    let class = crate::pipeline::classify(&name, &args);
                    self.scheduler.enqueue(&id, class);
                    self.calls.insert(id, Call { name, args, class, batch: seq });
                }
                other => {
                    let other = other.to_string();
                    self.complete_slot(seq, &id, json!({ "error": format!("Unknown tool {other}") }));
                }
            }
        }
        if let Some((id, name)) = stop {
            self.complete_slot(
                seq,
                &id,
                if name == "stop_task" {
                    json!({ "output": "Stopped." })
                } else {
                    json!({ "success": true, "action": "cancel_task", "result": "Task cancelled." })
                },
            );
            self.d.abort.abort();
            self.d.approvals.resolve(false);
            self.d.tasks.lock().unwrap_or_else(|e| e.into_inner()).cancel();
            self.turn_begun = false;
            self.stop_active_tools(crate::safety::STOPPED);
        }
        self.flush_responses();
        self.pump_tools();
    }

    fn closed(&mut self, epoch: u64, reason: Option<(u16, String)>) {
        if epoch != self.epoch {
            return;
        }
        self.out = None;
        self.connecting = false;
        self.renew_pending = false;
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
            self.d.ui.send(UiEvent::State(crate::orb::OrbState::Error));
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

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(s["setup"]["generationConfig"]["thinkingConfig"]["thinkingLevel"], "LOW");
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
        assert_eq!(p.tokens, None);
        let u = parse(&json!({ "usageMetadata": { "promptTokenCount": 1200, "responseTokenCount": 85, "totalTokenCount": 1285 } }));
        assert_eq!(u.tokens, Some((1200, 85)));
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
