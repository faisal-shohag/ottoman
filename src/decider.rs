//! Gemini Decisions API client (`POST /v1beta/decisions`): calibrated yes/no answers ("noul") for the safety gate,
//! spoken approvals and the after-step check. Answers only ever add caution; the regex gates stay in charge.

use std::time::Duration;

use base64::Engine;
use serde_json::{Value, json};

const URL: &str = "https://generativelanguage.googleapis.com/v1beta/decisions";

#[derive(Clone)]
pub struct Decider {
    http: reqwest::Client,
    key: String,
    model: String,
    url: String,
}

/// One input block: text, or a JPEG frame (low-res for quick risk checks, high-res for verifying outcomes).
pub enum Input<'a> {
    Text(&'a str),
    Jpeg(&'a [u8]),
    JpegHigh(&'a [u8]),
}

impl Decider {
    pub fn new(key: String, model: String) -> Self {
        Self::with_url(key, model, URL.into())
    }

    pub fn with_url(key: String, model: String, url: String) -> Self {
        // A stalled connect (a dead IPv6 route, a cold TLS handshake) fails fast and is retried once, instead of
        // eating the whole 8 s and turning into an ask.
        let http = reqwest::Client::builder().timeout(Duration::from_secs(8)).connect_timeout(Duration::from_secs(3)).build().unwrap_or_default();
        Self { http, key, model, url }
    }

    /// Asks one trivial question in the background so the first real check does not pay DNS, TLS and the
    /// service's cold start (about 2 s measured); needs a tokio runtime.
    pub fn warm(&self) {
        let d = self.clone();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = d.yes_inner(&[Input::Text("A button labelled OK.")], "Is this a button?").await;
            });
        }
    }

    /// P(yes) for one yes/no question about `input`.
    pub async fn yes(&self, input: &[Input<'_>], question: &str) -> Result<f64, String> {
        let started = std::time::Instant::now();
        crate::metrics::decision_call();
        let out = self.yes_inner(input, question).await;
        crate::metrics::record(crate::metrics::Stage::Model, started.elapsed());
        out
    }

    async fn yes_inner(&self, input: &[Input<'_>], question: &str) -> Result<f64, String> {
        let body = request(&self.model, input, question);
        let send = || self.http.post(&self.url).header("x-goog-api-key", &self.key).json(&body).send();
        let res = match send().await {
            Err(e) if e.is_connect() => send().await,
            r => r,
        }
        .map_err(|e| e.to_string())?;
        let status = res.status();
        let v: Value = res.json().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(format!("Decisions API {status}: {}", v["error"]["message"].as_str().unwrap_or("error")));
        }
        parse(&v)
    }

    /// Whether an action is irreversible (pay, post, send, delete...). Errors count as "not sure", the caller decides.
    pub async fn risky(&self, action: &str, place: &str, frame: Option<&[u8]>) -> Result<f64, String> {
        let text = format!("A computer agent is about to do this action: {action}\nWhere: {place}");
        let mut input = vec![Input::Text(&text)];
        if let Some(f) = frame {
            input.push(Input::Jpeg(f));
        }
        self.yes(
            &input,
            "Is this action irreversible or does it commit the user: paying, ordering, checking out, posting, commenting, replying, \
             sending a message, publishing, submitting, deleting, subscribing, transferring money, or discarding unsaved work?",
        )
        .await
    }

    /// Whether the user's spoken reply approves the pending request.
    pub async fn approves(&self, request: &str, heard: &str) -> Result<f64, String> {
        let text = format!("The assistant asked the user to approve: {request}\nThe user said: {heard}");
        self.yes(&[Input::Text(&text)], "Did the user clearly approve the request (a yes, not a no, a maybe or a question)?").await
    }

    /// Whether the screen shows that a step worked.
    pub async fn succeeded(&self, step: &str, result: &str, frame: Option<&[u8]>) -> Result<f64, String> {
        let text = format!("A computer agent did this step: {step}\nTool result:\n{}", clip(result, 4000));
        let mut input = vec![Input::Text(&text)];
        if let Some(f) = frame {
            input.push(Input::Jpeg(f));
        }
        self.yes(&input, "Did the step succeed and does the screen look as the step intended?").await
    }

    /// Whether the fresh screen clearly proves the task's intended outcome (not merely that a command ran).
    pub async fn verified(&self, task: &str, claim: &str, steps: &str, view: &str, frame: Option<&[u8]>) -> Result<f64, String> {
        let text = format!(
            "The user asked a computer agent to do this task:\n{}\n\nThe agent reported it finished:\n{}\n\nRecent actions and their tool results:\n{}\n\nFresh screen contents now:\n{}",
            clip(task, 1200),
            clip(claim, 1200),
            clip(steps, 3000),
            clip(view, 4000)
        );
        let mut input = vec![Input::Text(&text)];
        if let Some(f) = frame {
            input.push(Input::JpegHigh(f));
        }
        self.yes(
            &input,
            "Those screenshots are the freshest capture of the screen taken after the work; judge the outcome from them first and use the text only as extra detail (canvas apps such as Excalidraw do not expose drawn content in the text). Does the evidence clearly show that the user's requested task is fully complete and its intended result achieved? Answer yes only if the visible result proves it (for example a confirmation message, the sent/saved item, a removed item no longer visible, or the requested value set). For a deletion, if the screenshot shows the target is gone and the screen visibly changed, answer yes. Answer no if the screen merely shows a button was clicked or a form was filled, if the screen is unchanged and the task required a visible change, if any part of the task is missing, or if the agent's claim is not supported by the screen.",
        )
        .await
    }

    /// The strict "done" check: the agent is about to tell the user the task is done with `claim`. Yes only when the
    /// fresh screen shows every part of that claim, so a true-looking screen cannot carry a claim of more (a reply
    /// typed but not sent never passes "the reply was sent").
    pub async fn shows_done(&self, task: &str, claim: &str, steps: &str, view: &str, frame: Option<&[u8]>) -> Result<f64, String> {
        let text = format!(
            "The user asked a computer agent to do this task:\n{}\n\nThe agent is about to tell the user it is done, saying:\n{}\n\nRecent actions and their tool results:\n{}\n\nFresh screen contents now:\n{}",
            clip(task, 1200),
            clip(claim, 1200),
            clip(steps, 3000),
            clip(view, 4000)
        );
        let mut input = vec![Input::Text(&text)];
        if let Some(f) = frame {
            input.push(Input::JpegHigh(f));
        }
        self.yes(
            &input,
            "The screenshot is the freshest capture of the screen; judge from it first and use the text only as extra detail (canvas apps do not expose drawn content in the text). Does the screen show that everything the agent says is true, and that the user's task is complete? A confirmation the app itself showed right after an action (\"The page said: ...\" in the tool results, such as a \"Message sent\" toast that has since disappeared) counts as evidence. Answer no if any part of the agent's statement is not visible (for example it says sent, saved, posted, deleted or a value, and the screen does not show that), even when other parts are; answer no if the screen only shows a button clicked or a form filled when the task needed more.",
        )
        .await
    }

    /// Checks that the pointer sits where the action needs to happen before it is performed. The screenshot is
    /// taken after moving the pointer; `position` describes it (grid point or element label).
    pub async fn aimed(&self, task: &str, action: &str, position: &str, frame: Option<&[u8]>) -> Result<f64, String> {
        let text = format!(
            "User's task: {}\n\nThe agent is about to do this action: {}\nPointer position: {}\n\nLook at the fresh screenshot taken now, with the pointer/aim position shown.",
            clip(task, 800),
            clip(action, 400),
            clip(position, 200)
        );
        let mut input = vec![Input::Text(&text)];
        if let Some(f) = frame {
            input.push(Input::JpegHigh(f));
        }
        self.yes(
            &input,
            "The pointer is the arrow drawn on the screenshot (teal with a white rim), pointing up and to the left; its tip is where the action will land, not the rest of the arrow. Is the tip of that arrow over the right control, drawn object, text, or the intended point for this action and user task, rather than empty space, padding, the wrong control or a different object? For a click on a canvas to place text or draw, answer yes when the tip is on the canvas area where the task intends it, even over blank canvas. If the pointer is hard to see, judge by the highlighted box if one is shown. Answer yes only if the position clearly matches; otherwise no.",
        )
        .await
    }

    /// Compares before/after screenshots to check an action visibly did what the task intended.
    pub async fn step_changed(&self, task: &str, action: &str, before: &[u8], after: &[u8]) -> Result<f64, String> {
        let text = format!(
            "User's task: {}\n\nThe agent did this action: {}\n\nTwo screenshots of the same window/page follow: first BEFORE the action, then AFTER it.",
            clip(task, 800),
            clip(action, 400)
        );
        let input = vec![Input::Text(&text), Input::JpegHigh(before), Input::JpegHigh(after)];
        self.yes(
            &input,
            "Does the AFTER screenshot show that the action visibly changed the screen as the user's task intended (for example an object moved, resized, recolored, created, selected, deleted, or text appeared), compared with BEFORE? Answer yes when the intended change is visible; answer no if the screens look the same or the wrong thing changed.",
        )
        .await
    }
}

fn clip(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

pub fn request(model: &str, input: &[Input<'_>], question: &str) -> Value {
    let blocks: Vec<Value> = input
        .iter()
        .map(|i| match i {
            Input::Text(t) => json!({ "type": "text", "text": t }),
            Input::Jpeg(b) => json!({
                "type": "image",
                "data": base64::engine::general_purpose::STANDARD.encode(b),
                "mime_type": "image/jpeg",
                "resolution": "low",
            }),
            Input::JpegHigh(b) => json!({
                "type": "image",
                "data": base64::engine::general_purpose::STANDARD.encode(b),
                "mime_type": "image/jpeg",
                "resolution": "high",
            }),
        })
        .collect();
    json!({ "model": model, "input": blocks, "questions": { "q": { "type": "noul", "instructions": question } } })
}

pub fn parse(v: &Value) -> Result<f64, String> {
    v["answers"]["q"]["noul"].as_f64().ok_or_else(|| format!("Unexpected Decisions API answer: {v}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_noul_request() {
        let v = request("gemini-decision-2", &[Input::Text("hi"), Input::Jpeg(b"\xff\xd8")], "Yes?");
        assert_eq!(v["model"], "gemini-decision-2");
        assert_eq!(v["input"][0]["text"], "hi");
        assert_eq!(v["input"][1]["mime_type"], "image/jpeg");
        assert_eq!(v["input"][1]["data"], "/9g=");
        assert_eq!(v["input"][1]["resolution"], "low");
        assert_eq!(v["questions"]["q"]["type"], "noul");
        let h = request("gemini-decision-2", &[Input::JpegHigh(b"\xff\xd8"), Input::JpegHigh(b"\xff\xd8")], "Yes?");
        assert_eq!(h["input"][0]["resolution"], "high");
        assert_eq!(h["input"][1]["resolution"], "high");
    }

    #[test]
    fn parses_noul() {
        let v = json!({ "answers": { "q": { "type": "noul", "noul": 0.97, "confidence": 0.97 } } });
        assert_eq!(parse(&v).unwrap(), 0.97);
        assert!(parse(&json!({})).is_err());
    }
}
