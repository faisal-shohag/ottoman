//! The planner loop: look at the screen, ask the planner model for commands (streamed, one per line), run each as
//! soon as its line arrives, and repeat until `done` or `ask`, a limit, or Stop.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use base64::Engine;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{
    commands::{self, LineBuf},
    decider::Decider,
    hands::{Hands, Step},
    safety,
};

const MAX_STEPS: usize = 40;
const MAX_TURNS: usize = 25;
const HISTORY: usize = 30;

/// Streams the planner model's reply text.
pub trait Model: Send + Sync {
    fn stream(&self, system: String, prompt: String, frame: Option<Vec<u8>>) -> mpsc::UnboundedReceiver<Result<String, String>>;
}

/// Gemini `streamGenerateContent` over SSE.
pub struct Gemini {
    http: reqwest::Client,
    key: String,
    model: String,
}

impl Gemini {
    pub fn new(key: String, model: String) -> Self {
        Self { http: reqwest::Client::new(), key, model }
    }
}

/// Lowest-latency thinking setting for a control loop (from freefall's `default_thinking`): Gemini 2.x Flash takes
/// `thinkingBudget: 0`; 3.x Flash (before 3.8) `minimal`; Gemini 4 and 3.8 Flash reject `minimal` and take `low`.
/// Pro models keep their defaults.
pub fn thinking(model: &str) -> Option<Value> {
    let m = regex::Regex::new(r"gemini-(\d+)(?:\.(\d+))?").unwrap();
    let (major, minor) =
        m.captures(model).map(|c| (c[1].parse().unwrap_or(2), c.get(2).and_then(|x| x.as_str().parse().ok()).unwrap_or(0))).unwrap_or((2u32, 0u32));
    if major >= 4 {
        let special = ["live", "image", "tts", "embedding", "decision"].iter().any(|t| model.contains(t));
        return (!special).then(|| json!({ "thinkingLevel": "low" }));
    }
    if !model.contains("flash") {
        return None;
    }
    Some(match (major, minor) {
        (0..=2, _) => json!({ "thinkingBudget": 0 }),
        (3, 8..) => json!({ "thinkingLevel": "low" }),
        _ => json!({ "thinkingLevel": "minimal" }),
    })
}

/// maxOutputTokens: thinking tokens count against it, so a model that may still think gets 2048 more room.
pub fn output_budget(max: u32, thinking: Option<&Value>) -> u32 {
    let off = thinking.is_some_and(|t| t["thinkingBudget"] == 0 || t["thinkingLevel"] == "minimal");
    if off { max } else { max + 2048 }
}

/// Text parts of one streamed `GenerateContentResponse`.
pub fn chunk_text(v: &Value) -> String {
    v["candidates"][0]["content"]["parts"].as_array().into_iter().flatten().filter(|p| p["thought"] != true).filter_map(|p| p["text"].as_str()).collect()
}

impl Model for Gemini {
    fn stream(&self, system: String, prompt: String, frame: Option<Vec<u8>>) -> mpsc::UnboundedReceiver<Result<String, String>> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut parts = vec![json!({ "text": prompt })];
        if let Some(f) = frame {
            parts.push(json!({ "inline_data": { "mime_type": "image/jpeg", "data": base64::engine::general_purpose::STANDARD.encode(f) } }));
        }
        let thinking = thinking(&self.model);
        let mut gen_cfg = json!({ "temperature": 0.2, "maxOutputTokens": output_budget(2048, thinking.as_ref()) });
        if let Some(t) = thinking {
            gen_cfg["thinkingConfig"] = t;
        }
        let body = json!({
            "systemInstruction": { "parts": [{ "text": system }] },
            "contents": [{ "role": "user", "parts": parts }],
            "generationConfig": gen_cfg,
        });
        let url = format!("https://generativelanguage.googleapis.com/v1beta/models/{}:streamGenerateContent?alt=sse", self.model);
        let req = self.http.post(url).header("x-goog-api-key", &self.key).json(&body);
        tokio::spawn(async move {
            let res = match req.send().await {
                Ok(r) => r,
                Err(e) => return drop(tx.send(Err(format!("Planner model unreachable: {e}")))),
            };
            if !res.status().is_success() {
                let status = res.status();
                let text = res.text().await.unwrap_or_default();
                return drop(tx.send(Err(format!("Planner model error {status}: {}", text.chars().take(300).collect::<String>()))));
            }
            let mut stream = res.bytes_stream();
            // Split on bytes: a multibyte UTF-8 character can straddle two network chunks.
            let mut raw: Vec<u8> = Vec::new();
            while let Some(chunk) = stream.next().await {
                let Ok(bytes) = chunk else { break };
                raw.extend_from_slice(&bytes);
                while let Some(pos) = raw.iter().position(|&b| b == b'\n') {
                    let line = String::from_utf8_lossy(&raw[..pos]).into_owned();
                    raw.drain(..=pos);
                    if let Some(data) = line.trim().strip_prefix("data:")
                        && let Ok(v) = serde_json::from_str::<Value>(data.trim())
                        && tx.send(Ok(chunk_text(&v))).is_err()
                    {
                        return;
                    }
                }
            }
        });
        rx
    }
}

/// What a task ended with, for the voice model to tell the user.
#[derive(Debug, PartialEq)]
pub struct Report {
    pub status: &'static str,
    pub message: String,
    pub said: Vec<String>,
    pub steps: Vec<String>,
}

impl Report {
    pub fn json(&self) -> Value {
        json!({ "status": self.status, "message": self.message, "progress_notes": self.said, "last_steps": self.steps.iter().rev().take(8).rev().collect::<Vec<_>>() })
    }
}

pub struct Planner {
    pub model: Arc<dyn Model>,
    pub system: String,
    /// Done/stale check after each action, when on.
    pub check: Option<Decider>,
    /// Shows progress: `say` notes and each step's result (tray status line, orb caption).
    pub progress: Arc<dyn Fn(&str) + Send + Sync>,
}

impl Planner {
    pub async fn run(&self, hands: &mut Hands, task: &str) -> Report {
        hands.begin();
        let mut history: Vec<String> = vec![];
        let mut said = vec![];
        let mut steps = 0;
        let mut last_action: Option<(String, String)> = None;
        // The "did it work" check on the last action runs while the planner writes the next turn; its answer reaches
        // the planner one turn later instead of delaying every turn by a decision round trip.
        let mut check: Option<(String, tokio::task::JoinHandle<Result<f64, String>>)> = None;
        let report = |status, message: String, said: Vec<String>, history: &Vec<String>| Report { status, message, said, steps: history.clone() };

        for _turn in 0..MAX_TURNS {
            if hands.abort.stopped() {
                return report("stopped", safety::STOPPED.into(), said, &history);
            }
            let t0 = Instant::now();
            let view = hands.observe().await;
            let observe_ms = t0.elapsed().as_millis();
            if let Some((step, task)) = check.take() {
                if !task.is_finished() {
                    // Not answered in time: the planner already sees a newer screen.
                    task.abort();
                } else if let Ok(Ok(p)) = task.await
                    && p < 0.5
                {
                    history.push(format!("check: the screen suggests `{step}` may not have worked (p={p:.2}). Look closely before going on."));
                }
            }
            // Did the last action work? Judged on the fresh frame, so it costs no extra capture.
            if let (Some(d), Some((step, result))) = (&self.check, last_action.take()) {
                let (d, frame, s) = (d.clone(), view.frame.clone(), step.clone());
                check = Some((step, tokio::spawn(async move { d.succeeded(&s, &result, frame.as_deref()).await })));
            }
            let recent: Vec<&String> = history.iter().rev().take(HISTORY).rev().collect();
            let prompt = format!(
                "Task: {task}\n\nSteps so far:\n{}\n\n{}\n\nReply with commands only.",
                if recent.is_empty() { "(none yet)".to_string() } else { recent.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n") },
                view.text
            );
            let t_ask = Instant::now();
            let mut first_token: Option<u128> = None;
            let mut rx = self.model.stream(self.system.clone(), prompt, view.frame);
            let mut buf = LineBuf::default();
            let mut acted = false;
            let mut batch_over = false;
            'stream: loop {
                let chunk = tokio::select! {
                    c = rx.recv() => c,
                    _ = hands.abort.wait() => return report("stopped", safety::STOPPED.into(), said, &history),
                };
                let ended = chunk.is_none();
                if first_token.is_none() && matches!(chunk, Some(Ok(_))) {
                    first_token = Some(t_ask.elapsed().as_millis());
                    tracing::info!("timing: turn {_turn} observe {observe_ms} ms, planner first text {} ms", first_token.unwrap_or(0));
                }
                let lines = match chunk {
                    Some(Ok(text)) => buf.push(&text),
                    Some(Err(e)) => {
                        history.push(format!("planner error: {e}"));
                        if !acted {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                        break 'stream;
                    }
                    None => buf.finish().into_iter().collect(),
                };
                for line in lines {
                    let Some(parsed) = commands::parse(&line) else { continue };
                    let cmd = match parsed {
                        Ok(c) => c,
                        Err(e) => {
                            history.push(format!("{} -> ERROR: {e}", line.trim()));
                            batch_over = true;
                            break 'stream;
                        }
                    };
                    let t_run = Instant::now();
                    let step = hands.run(&line, cmd).await;
                    tracing::info!("timing: `{}` {} ms", line.trim(), t_run.elapsed().as_millis());
                    match step {
                        Step::Say(s) => {
                            (self.progress)(&s);
                            history.push(format!("say \"{s}\""));
                            said.push(s);
                        }
                        Step::Ask(q) => return report("question", q, said, &history),
                        Step::Done(m) => return report("done", m, said, &history),
                        Step::Did { ok, text } => {
                            acted = true;
                            steps += 1;
                            // What the user sees: the result's first line ("Clicked \"Next\"."), not the command.
                            (self.progress)(text.lines().next().unwrap_or(""));
                            history.push(format!("{} -> {}", line.trim(), first_lines(&text)));
                            if text == safety::STOPPED {
                                return report("stopped", text, said, &history);
                            }
                            last_action = Some((line.trim().to_string(), text));
                            if !ok || steps >= MAX_STEPS {
                                batch_over = true;
                                break 'stream;
                            }
                        }
                    }
                }
                if ended {
                    break;
                }
            }
            drop(rx); // stops a reply we no longer read
            if steps >= MAX_STEPS {
                return report("unfinished", format!("Stopped after {MAX_STEPS} steps without finishing."), said, &history);
            }
            if !acted && !batch_over {
                history.push("(no commands in the reply; reply with commands only, and end with done or ask)".into());
            }
        }
        report("unfinished", format!("Stopped after {MAX_TURNS} rounds without finishing."), said, &history)
    }
}

/// Runs an instant request (see `instant`) without the planner model. None when it is not one, or when its command
/// failed in a way the planner may solve (an app name that is really a website, say); a decline or Stop is final.
pub async fn instant(hands: &mut Hands, task: &str) -> Option<Report> {
    let lines = crate::instant::lines(task)?;
    hands.begin();
    let mut steps = vec![];
    for line in lines {
        let cmd = commands::parse(&line)?.ok()?;
        let t = Instant::now();
        let step = hands.run(&line, cmd).await;
        tracing::info!("timing: instant `{line}` {} ms", t.elapsed().as_millis());
        let Step::Did { ok, text } = step else { return None };
        steps.push(format!("{line} -> {}", first_lines(&text)));
        if text == safety::STOPPED {
            return Some(Report { status: "stopped", message: text, said: vec![], steps });
        }
        if !ok {
            if text.contains("declined") {
                return Some(Report { status: "done", message: text, said: vec![], steps });
            }
            tracing::info!("instant `{line}` failed, handing to the planner: {text}");
            return None;
        }
    }
    let message = steps.iter().map(|s| s.split(" -> ").nth(1).unwrap_or("")).collect::<Vec<_>>().join(" ");
    Some(Report { status: "done", message, said: vec![], steps })
}

/// Short form of a result for the history: its first lines.
fn first_lines(text: &str) -> String {
    let lines: Vec<&str> = text.lines().take(12).collect();
    let more = text.lines().count().saturating_sub(12);
    let mut s = lines.join(" | ");
    if more > 0 {
        s += &format!(" | … {more} more lines");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lowest_thinking_per_model() {
        assert_eq!(thinking("gemini-3.1-flash-lite"), Some(json!({ "thinkingLevel": "minimal" })));
        assert_eq!(thinking("gemini-3.8-flash"), Some(json!({ "thinkingLevel": "low" })));
        assert_eq!(thinking("gemini-2.5-flash"), Some(json!({ "thinkingBudget": 0 })));
        assert_eq!(thinking("gemini-4-hydrogen"), Some(json!({ "thinkingLevel": "low" })));
        assert_eq!(thinking("gemini-2.5-pro"), None);
        assert_eq!(output_budget(2048, thinking("gemini-3.1-flash-lite").as_ref()), 2048);
        assert_eq!(output_budget(2048, thinking("gemini-4-neon").as_ref()), 4096);
    }

    #[test]
    fn reads_streamed_chunks() {
        let v = json!({ "candidates": [{ "content": { "parts": [{ "text": "think", "thought": true }, { "text": "click #1\n" }] } }] });
        assert_eq!(chunk_text(&v), "click #1\n");
    }

    /// Replies with one scripted text per turn and records what it was shown.
    struct Script(std::sync::Mutex<Vec<&'static str>>, std::sync::Mutex<Vec<String>>);

    impl Model for Script {
        fn stream(&self, _system: String, prompt: String, _frame: Option<Vec<u8>>) -> mpsc::UnboundedReceiver<Result<String, String>> {
            self.1.lock().unwrap().push(prompt);
            let (tx, rx) = mpsc::unbounded_channel();
            let mut replies = self.0.lock().unwrap();
            let reply = if replies.is_empty() { "done \"nothing left\"" } else { replies.remove(0) };
            // Split mid-line to exercise the line buffer.
            let (a, b) = reply.split_at(reply.len() / 2);
            let _ = tx.send(Ok(a.into()));
            let _ = tx.send(Ok(b.into()));
            rx
        }
    }

    async fn hands() -> (Hands, Arc<crate::safety::Abort>) {
        let (url, _push) = crate::cdp::mock::serve(crate::cdp::mock::one_tab(|_, _| None)).await;
        std::mem::forget(_push);
        let (ui, rx) = crate::Ui::channel();
        std::mem::forget(rx);
        let abort = Arc::new(crate::safety::Abort::default());
        let gate = Arc::new(crate::safety::Gate::new(Arc::new(crate::safety::Approvals::new(ui, abort.clone()))));
        let cfg = Arc::new(std::sync::Mutex::new(crate::config::Config::default()));
        (Hands::new(cfg, gate, abort.clone(), Arc::default()).with_cdp(url), abort)
    }

    fn planner(s: Arc<Script>) -> Planner {
        Planner { model: s, system: String::new(), check: None, progress: Arc::new(|_| {}) }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn runs_streamed_commands_until_done() {
        let (mut h, _) = hands().await;
        let s = Arc::new(Script(std::sync::Mutex::new(vec!["say \"on it\"\nclick #99\nsay \"never reached\"", "done \"all set\""]), Default::default()));
        let r = planner(s.clone()).run(&mut h, "do it").await;
        assert_eq!(r.status, "done");
        assert_eq!(r.message, "all set");
        assert_eq!(r.said, vec!["on it".to_string()]);
        // The failed click ends the batch and is shown to the model in the next turn.
        assert!(r.steps.iter().any(|s| s.starts_with("click #99 -> ")), "{:?}", r.steps);
        let prompts = s.1.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        assert!(prompts[0].contains("Current view:") && prompts[1].contains("click #99"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stops_on_abort_and_asks_back() {
        let (mut h, abort) = hands().await;
        let s = Arc::new(Script(std::sync::Mutex::new(vec!["ask \"Which one?\""]), Default::default()));
        let r = planner(s.clone()).run(&mut h, "pick").await;
        assert_eq!((r.status, r.message.as_str()), ("question", "Which one?"));
        abort.abort();
        let r = planner(s).run(&mut h, "again").await;
        assert_eq!(r.status, "stopped");
    }

    #[test]
    fn shortens_results() {
        let t = (0..20).map(|i| i.to_string()).collect::<Vec<_>>().join("\n");
        assert!(first_lines(&t).ends_with("… 8 more lines"));
    }
}
