//! Gemini Live session over a raw WebSocket: mic audio in, speech out, transcripts, and the voice model's tools
//! (`act` hands a task to the planner). Session rules carried over from the old live.ts: resumption handles,
//! "already connected" retries, at most three failures in a row, goAway reconnects, tool-call cancellation, a
//! generation counter so a replaced session's events are ignored, and `muted` after Stop.

use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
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
    let obj = |props: Value, req: &[&str]| json!({ "type": "OBJECT", "properties": props, "required": req });
    json!([
        {
            "name": "act",
            "description": "Do something on the user's computer: web pages in their Chrome, tabs, desktop apps, files and screenshots. Give the whole task with every detail it needs. Returns what was done, what was found, or a question for the user.",
            // Background-reasoning Live models require async tool declarations.
            "behavior": "NON_BLOCKING",
            "parameters": obj(
                json!({
                    "task": { "type": "STRING" },
                    "context": {
                        "type": "STRING",
                        "description": "Optional concrete details from the conversation the planner needs (names, choices, recipients, exact wording, amounts, constraints). Omit for self-contained tasks."
                    }
                }),
                &["task"]
            ),
        },
        {
            "name": "remember",
            "description": "Save one short fact the user explicitly asks you to remember for future conversations, in their words. Never save passwords, PINs, card or bank numbers, IDs, or one-off task details.",
            "behavior": "NON_BLOCKING",
            "parameters": obj(json!({ "fact": { "type": "STRING", "description": "The fact to remember, short and in the user's words." } }), &["fact"]),
        },
        {
            "name": "forget_memory",
            "description": "Forget saved facts the user asks you to forget. Give a word or phrase from the fact, or \"everything\" to clear all saved facts.",
            "behavior": "NON_BLOCKING",
            "parameters": obj(json!({ "query": { "type": "STRING", "description": "What to forget: a word or phrase from the fact, or \"everything\"." } }), &["query"]),
        },
        {
            "name": "confirm_action",
            "description": "Ask the user to approve an important irreversible action right BEFORE doing it: pressing Send, paying, ordering, posting, commenting, replying, publishing, submitting, deleting, subscribing. Never call it for typing, drafting, filling fields, searching or opening apps. Include exactly what will be paid, sent or posted (amount, recipient, full text). Then do that one action right away with act.",
            "behavior": "NON_BLOCKING",
            "parameters": obj(json!({ "summary": { "type": "STRING" } }), &["summary"]),
        },
        {
            "name": "calculate",
            "description": "Work out arithmetic exactly: + - * / % ^, parentheses, sqrt(). Always use this for any calculation the user asks about; never do math in your head.",
            "behavior": "NON_BLOCKING",
            "parameters": obj(json!({ "expression": { "type": "STRING", "description": "e.g. \"5 + 5\", \"(12*3+4)/8\", \"sqrt(144)\", \"15% of 80\" as \"0.15*80\"." } }), &["expression"]),
        },
        { "name": "stop_task", "description": "Stop the task that is running on the computer.", "behavior": "NON_BLOCKING", "parameters": obj(json!({}), &[]) },
    ])
}

/// The setup message for a session.
pub fn setup(model: &str, voice: &str, system: &str, handle: Option<&str>) -> Value {
    let mut gen_cfg = json!({
        "responseModalities": ["AUDIO"],
        // Screens and pages are read by the planner; HIGH keeps any image the model gets legible.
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
    ToolDone(u64, String, String, Value),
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

/// Whether a transcribed utterance is just an answer ("yes", "no, wait", "yes go ahead", "yes send it") to an
/// approval prompt, rather than speech that also carries a new instruction ("yes, open Notepad").
fn approval_answer(text: &str) -> bool {
    if crate::safety::spoken(text).is_none() {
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
        "please",
        "thanks",
        "thank",
        "you",
        "that",
        "this",
        "not",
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
        self.connecting = false;
        self.epoch += 1; // ignore the old session's events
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
            Event::Reconnect => {
                if self.out.is_none() && (self.d.audio.mic_active() || self.act.is_some()) {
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
            Event::ToolDone(epoch, id, name, response) => {
                if name == "act" && self.act.as_ref().is_some_and(|(a, _)| *a == id) {
                    self.act = None;
                }
                if self.cancelled.remove(&id) {
                    return; // the user interrupted; the model no longer waits for it
                }
                // Tool calls belong to the session that sent them; answering an old call in a new session makes the
                // server close it.
                if epoch != self.epoch {
                    return;
                }
                tracing::info!("tool {name} -> {response}");
                self.send(json!({ "toolResponse": { "functionResponses": [{ "id": id, "name": name, "response": response }] } }));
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
                if let Some((id, task)) = self.act.take() {
                    task.abort();
                    let epoch = self.epoch;
                    let _ = self.ev.send(Event::ToolDone(epoch, id, "act".into(), json!({ "error": crate::safety::STOPPED })));
                }
                self.d.ui.status("Stopped. What next?");
            }
            Command::Clear => {
                self.d.approvals.resolve(false);
                self.d.audio.flush();
                if let Some((_, t)) = self.act.take() {
                    t.abort();
                }
                self.handle = None;
                self.transcript.clear();
                self.new_request = true;
                self.answer_heard = None;
                self.close_session();
                if self.d.audio.mic_active() {
                    self.connect();
                }
                self.d.ui.status("Fresh start. What can I do for you?");
            }
            Command::Text(t) => {
                self.muted = false;
                self.d.abort.reset();
                self.new_request = true;
                self.answer_heard = None;
                self.transcript.user(&t);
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
        }
        for id in p.cancelled {
            if let Some((a, task)) = &self.act
                && *a == id
            {
                task.abort();
                self.d.abort.abort();
                self.act = None;
            }
            self.cancelled.insert(id);
        }
        for (id, name, args) in p.calls {
            self.tool(id, name, args);
        }
    }

    fn tool(&mut self, id: String, name: String, args: Value) {
        let epoch = self.epoch;
        let ev = self.ev.clone();
        let call_id = id.clone();
        let call_name = name.clone();
        let done = move |r: Value| drop(ev.send(Event::ToolDone(epoch, id.clone(), name.clone(), r)));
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
                if let Some((_, t)) = self.act.take() {
                    t.abort();
                }
                done(json!({ "output": "Stopped." }));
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
                    let raw = memory::clean(query).to_lowercase();
                    let stripped = raw.trim_matches(['.', '!', '?']);
                    let stripped = stripped.strip_prefix("please ").unwrap_or(stripped).trim();
                    let stripped = stripped.strip_prefix("forget ").unwrap_or(stripped).trim();
                    let stripped = stripped.strip_prefix("about ").unwrap_or(stripped).trim();
                    let stripped = stripped.strip_prefix("my ").unwrap_or(stripped).trim();
                    let all = matches!(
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
                    );
                    if all {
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
                let notes = memory::clip_chars(&memory::clean(args["context"].as_str().unwrap_or("")), NOTES_CHARS);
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
        assert_eq!(s["setup"]["tools"][0]["functionDeclarations"][0]["name"], "act");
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
    }
}
