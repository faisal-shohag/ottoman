//! Gemini Live session over a raw WebSocket: mic audio in, speech out, transcripts, and the voice model's tools
//! (`act` hands a task to the planner). Session rules carried over from the old live.ts: resumption handles,
//! "already connected" retries, at most three failures in a row, goAway reconnects, tool-call cancellation, a
//! generation counter so a replaced session's events are ignored, and `muted` after Stop.

use std::{collections::HashSet, sync::Arc, time::Duration};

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
    planner::Planner,
    safety::{Abort, Approvals, Gate},
};

const URL: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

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
            "parameters": obj(json!({ "task": { "type": "STRING" } }), &["task"]),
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
            spoken: String::new(),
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
        let setup_msg = setup(&cfg.model, &cfg.voice, &crate::prompt::live(&cfg.user_name), self.handle.as_deref());
        let ev = self.ev.clone();
        let resuming = self.handle.is_some();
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
                self.close_session();
                if self.d.audio.mic_active() {
                    self.connect();
                }
                self.d.ui.status("Fresh start. What can I do for you?");
            }
            Command::Text(t) => {
                self.muted = false;
                self.d.abort.reset();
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
            self.d.approvals.hear(t);
            self.d.abort.reset();
        }
        if !self.muted {
            if let Some(t) = &p.model_text {
                tracing::info!("ottoman: {t}");
                self.spoken.push_str(t);
                self.d.ui.send(UiEvent::Caption(tail(&self.spoken, 90)));
            }
            for a in &p.audio {
                self.d.audio.play(a);
            }
        }
        if p.turn_complete || p.interrupted {
            self.spoken.clear();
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
            "act" => {
                let task = args["task"].as_str().unwrap_or("").to_string();
                let hands = self.d.hands.clone();
                let planner = (self.d.planner)();
                let ui = self.d.ui.clone();
                let abort = self.d.abort.clone();
                let handle = tokio::spawn(async move {
                    if abort.stopped() {
                        return done(json!({ "error": crate::safety::STOPPED }));
                    }
                    ui.status(format!("Working: {task}"));
                    // Dropped when the task ends or is aborted, so the orb never stays in "working".
                    struct Busy(Ui);
                    impl Drop for Busy {
                        fn drop(&mut self) {
                            self.0.send(UiEvent::Working(false));
                        }
                    }
                    ui.send(UiEvent::Working(true));
                    let _busy = Busy(ui.clone());
                    tracing::info!("act: {task}");
                    let mut h = hands.lock().await;
                    let report = match crate::planner::instant(&mut h, &task).await {
                        Some(r) => r,
                        None => planner.run(&mut h, &task).await,
                    };
                    if report.status == "stopped" {
                        h.release();
                    }
                    drop(h);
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
}
