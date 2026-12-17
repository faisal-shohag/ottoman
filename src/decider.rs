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

/// One input block: text, or a JPEG frame.
pub enum Input<'a> {
    Text(&'a str),
    Jpeg(&'a [u8]),
}

impl Decider {
    pub fn new(key: String, model: String) -> Self {
        Self::with_url(key, model, URL.into())
    }

    pub fn with_url(key: String, model: String, url: String) -> Self {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(8)).build().unwrap_or_default();
        Self { http, key, model, url }
    }

    /// P(yes) for one yes/no question about `input`.
    pub async fn yes(&self, input: &[Input<'_>], question: &str) -> Result<f64, String> {
        let body = request(&self.model, input, question);
        let res = self.http.post(&self.url).header("x-goog-api-key", &self.key).json(&body).send().await.map_err(|e| e.to_string())?;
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
        assert_eq!(v["questions"]["q"]["type"], "noul");
    }

    #[test]
    fn parses_noul() {
        let v = json!({ "answers": { "q": { "type": "noul", "noul": 0.97, "confidence": 0.97 } } });
        assert_eq!(parse(&v).unwrap(), 0.97);
        assert!(parse(&json!({})).is_err());
    }
}
