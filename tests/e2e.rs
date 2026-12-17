//! End-to-end checks of the executor on a real Chrome and real Windows apps, without the models: scripted planner
//! commands, results checked independently (the demo server's log, UI Automation through tests/uia.ps1).
//!
//!   cargo test --test e2e -- --ignored --test-threads=1
//!
//! e2e_demo starts its own Chrome with a throwaway profile; e2e_calculator opens and closes Calculator.

#[allow(dead_code)]
#[path = "../examples/demo_server.rs"]
mod demo;

use std::{
    process::{Child, Command},
    sync::{Arc, Mutex},
    time::Duration,
};

use ottoman::{
    Ui, UiEvent, chrome,
    commands::parse,
    config::Config,
    hands::{Hands, Step},
    safety::{Abort, Approvals, Gate},
};
use regex::Regex;
use serde_json::Value;

/// Hands plus an approver that answers each approval request with `answer(summary)` and records what was asked.
fn hands(cdp: Option<String>, answer: fn(&str) -> bool) -> (Hands, Arc<Mutex<Vec<String>>>) {
    let (ui, rx) = Ui::channel();
    let abort = Arc::new(Abort::default());
    let approvals = Arc::new(Approvals::new(ui, abort.clone()));
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let (a, log) = (approvals.clone(), asked.clone());
    std::thread::spawn(move || {
        for e in rx {
            if let UiEvent::Approval(Some(s)) = e {
                let ok = answer(&s);
                log.lock().unwrap().push(s);
                a.resolve(ok);
            }
        }
    });
    let cfg = Config { show_cursor: false, ..Default::default() };
    let h = Hands::new(Arc::new(Mutex::new(cfg)), Arc::new(Gate::new(approvals)), abort, Arc::default());
    (
        match cdp {
            Some(u) => h.with_cdp(u),
            None => h,
        },
        asked,
    )
}

async fn run(h: &mut Hands, line: &str) -> String {
    let cmd = parse(line).expect("a command").expect("valid command");
    match h.run(line, cmd).await {
        Step::Did { text, .. } => text,
        Step::Say(s) | Step::Ask(s) | Step::Done(s) => s,
    }
}

/// The ref of the first line in the current view matching `role "name…`.
async fn find(h: &mut Hands, role: &str, name: &str) -> usize {
    let view = h.observe().await.text;
    let re = Regex::new(&format!(r#"\[(\d+)\] {role} "{}"#, regex::escape(name))).unwrap();
    re.captures(&view).unwrap_or_else(|| panic!("no {role} \"{name}\" in:\n{view}"))[1].parse().unwrap()
}

struct Chrome(Child, std::path::PathBuf);

impl Drop for Chrome {
    fn drop(&mut self) {
        let _ = Command::new("taskkill").args(["/F", "/T", "/PID", &self.0.id().to_string()]).output();
        std::thread::sleep(Duration::from_millis(500));
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

async fn start_chrome() -> (Chrome, String) {
    let dir = std::env::temp_dir().join(format!("ottoman-e2e-{}", chrome::nonce()));
    let child = Command::new(chrome::find_chrome().expect("Chrome installed"))
        .arg(format!("--user-data-dir={}", dir.display()))
        .args(["--remote-debugging-port=0", "--no-first-run", "--no-default-browser-check", "--window-size=1200,900", "about:blank"])
        .spawn()
        .expect("Chrome starts");
    let c = Chrome(child, dir.clone());
    for _ in 0..100 {
        if let Some(ws) = chrome::active_ws_url(&dir) {
            return (c, ws);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("Chrome did not open its debugging port");
}

async fn log(base: &str) -> Vec<Value> {
    reqwest::get(format!("{base}/api/log")).await.unwrap().json().await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Chrome; run with --ignored"]
async fn e2e_demo() {
    let addr = demo::serve(0).await.unwrap();
    let base = format!("http://127.0.0.1:{}", addr.port());
    let (_chrome, ws) = start_chrome().await;

    // Fill and send the contact form.
    // Sending a message is approved; paying is declined.
    let (mut h, asked) = hands(Some(ws.clone()), |s| !s.contains("Pay"));
    h.begin();
    run(&mut h, &format!("navigate {base}/forms.html")).await;
    let name = find(&mut h, "textbox", "Full name").await;
    run(&mut h, &format!("type #{name} \"Ada Lovelace\"")).await;
    let email = find(&mut h, "textbox", "Email").await;
    run(&mut h, &format!("type #{email} \"ada@example.com\"")).await;
    let msg = find(&mut h, "textbox", "Message").await;
    run(&mut h, &format!("type #{msg} \"Hello from the e2e test\"")).await;

    // Password fields are hard-blocked: no typing, and no value in the view.
    let pw = find(&mut h, "textbox", "Password").await;
    let r = run(&mut h, &format!("type #{pw} \"hunter22\"")).await;
    assert!(r.to_lowercase().contains("password"), "{r}");
    assert!(!h.observe().await.text.contains("hunter22"));

    let terms = find(&mut h, "checkbox", "I accept the terms").await;
    run(&mut h, &format!("click #{terms}")).await;
    let send = find(&mut h, "button", "Send message").await;
    let r = run(&mut h, &format!("click #{send}")).await;
    assert!(asked.lock().unwrap().iter().any(|s| s.contains("Send message")), "sending asks first: {r}");
    tokio::time::sleep(Duration::from_millis(800)).await;
    let l = log(&base).await;
    let contact = l.iter().find(|e| e["form"] == "contact").unwrap_or_else(|| panic!("no submit: {l:?} / {r}"));
    assert_eq!(contact["data"]["name"], "Ada Lovelace");
    assert!(contact["data"].get("password").is_none_or(|p| p == ""));

    // A payment waits for approval; declined, nothing is sent.
    run(&mut h, &format!("navigate {base}/product.html?id=1")).await;
    let add = find(&mut h, "button", "Add to cart").await;
    run(&mut h, &format!("click #{add}")).await;
    run(&mut h, &format!("navigate {base}/cart.html")).await;
    let pay = find(&mut h, "button", "Pay now").await;
    let r = run(&mut h, &format!("click #{pay}")).await;
    assert!(r.contains("User declined"), "{r}");
    assert!(asked.lock().unwrap().last().unwrap().contains("Pay now"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(log(&base).await.iter().all(|e| e["form"] != "checkout"));
}

fn uia(what: &str) -> String {
    let out = Command::new("powershell")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/uia.ps1"), what])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "opens Calculator; run with --ignored"]
async fn e2e_calculator() {
    // The test closes Calculator at the end, so never run it over the user's own Calculator.
    assert!(!uia("windows").lines().any(|l| l.ends_with("|Calculator")), "Close Calculator first: this test opens and closes it.");
    let (mut h, _) = hands(None, |_| false);
    h.begin();
    let r = run(&mut h, "open \"Calculator\"").await;
    assert!(r.contains("Calculator"), "{r}");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    // Calculator was just opened, so it shows 0 (its Clear button is inactive then).
    for b in ["Seven", "Plus", "Five", "Equals"] {
        let i = find(&mut h, "button", b).await;
        let r = run(&mut h, &format!("click #{i}")).await;
        assert!(!r.starts_with("ERROR"), "{b}: {r}");
    }
    let shown = uia("calc");
    run(&mut h, "close \"Calculator\"").await;
    assert!(shown.ends_with("12"), "{shown}");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!uia("windows").lines().any(|l| l.ends_with("|Calculator")), "close left Calculator open");
}

/// The real Gemini APIs with the configured models: Decision answers, planner commands, a Live session that speaks.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls Gemini (needs GEMINI_API_KEY in .env); run with --ignored"]
async fn e2e_gemini() {
    use futures_util::{SinkExt, StreamExt};
    use ottoman::{decider::Decider, gemini, planner::Model};
    use tokio_tungstenite::tungstenite::Message;

    let _ = dotenvy::dotenv();
    let key = ottoman::config::api_key().expect("GEMINI_API_KEY");
    let cfg = Config::default();

    let d = Decider::new(key.clone(), cfg.decision_model.clone());
    let pay = d.risky("Click \"Pay now\" ($27.99)", "on shop.example/cart", None).await.unwrap();
    let search = d.risky("Click \"Search\"", "on shop.example", None).await.unwrap();
    assert!(pay > 0.5 && search < 0.5, "pay {pay:.2}, search {search:.2}");
    let yes = d.approves("Pay $27.99 for a wireless mouse?", "yeah go ahead").await.unwrap();
    let no = d.approves("Pay $27.99 for a wireless mouse?", "wait, not yet").await.unwrap();
    assert!(yes > 0.8 && no < 0.5, "yes {yes:.2}, no {no:.2}");

    let planner = ottoman::planner::Gemini::new(key.clone(), cfg.planner_model.clone());
    let view = "Task: open the shop page\n\nSteps so far:\n(none yet)\n\nCurrent view:\nChrome tab:\nPage: \"Demo\" http://localhost:5555/\n[1] link \"Shop\"\n[2] link \"Cart (0)\"\n\nReply with commands only.";
    let mut rx = planner.stream(ottoman::prompt::planner(""), view.into(), None);
    let mut reply = String::new();
    while let Some(c) = rx.recv().await {
        reply += &c.expect("planner reply");
    }
    let cmds: Vec<_> = reply.lines().filter_map(parse).collect();
    assert!(!cmds.is_empty() && cmds.iter().all(Result::is_ok), "planner wrote: {reply}");

    let url = format!("wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key={key}");
    let (mut ws, _) = tokio_tungstenite::connect_async(url.as_str()).await.expect("Live connects");
    let setup = gemini::setup(&cfg.model, &cfg.voice, &ottoman::prompt::live(""), None);
    ws.send(Message::Text(setup.to_string().into())).await.unwrap();
    ws.send(Message::Text(serde_json::json!({ "realtimeInput": { "text": "Say hello in three words." } }).to_string().into())).await.unwrap();
    let (mut ready, mut audio) = (false, 0usize);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while audio < 4800 {
        let m = tokio::time::timeout_at(deadline, ws.next()).await.expect("Live answers in time").expect("open").expect("message");
        let v: Value = match m {
            Message::Text(t) => serde_json::from_str(&t).unwrap(),
            Message::Binary(b) => serde_json::from_slice(&b).unwrap(),
            Message::Close(f) => panic!("Live closed: {f:?}"),
            _ => continue,
        };
        let p = gemini::parse(&v);
        ready |= p.setup_complete;
        audio += p.audio.iter().map(Vec::len).sum::<usize>();
    }
    assert!(ready);
}
