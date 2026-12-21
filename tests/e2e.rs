//! End-to-end checks of the executor on a real Chrome and real Windows apps, without the models: scripted executor
//! commands, results checked independently (the demo server's log, UI Automation through tests/uia.ps1).
//!
//!   cargo test --test e2e -- --ignored --test-threads=1
//!
//! e2e_demo starts its own Chrome with a throwaway profile; e2e_calculator opens and closes Calculator;
//! e2e_paint opens and closes Paint; e2e_excalidraw draws on excalidraw.com in Chrome.

#[allow(dead_code)]
#[path = "../examples/demo_server.rs"]
mod demo;

use base64::Engine as _;
use std::{
    process::{Child, Command},
    sync::{Arc, Mutex},
    time::Duration,
};

use ottoman::{
    Ui, UiEvent,
    cdp::Cdp,
    chrome,
    commands::parse,
    config::Config,
    desktop,
    hands::{Focus, Hands, Step},
    safety::{Abort, Approvals, Gate},
};
use regex::Regex;
use serde_json::{Value, json};

/// Hands plus an approver that answers each approval request with `answer(summary)` and records what was asked.
fn hands(cdp: Option<String>, answer: fn(&str) -> bool) -> (Hands, Arc<Mutex<Vec<String>>>) {
    // Per-monitor DPI aware like main.rs, so coordinates are physical pixels at any display scale.
    let _ = unsafe { windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let (ui, rx) = Ui::channel();
    let abort = Arc::new(Abort::default());
    let approvals = Arc::new(Approvals::new(ui, abort.clone()));
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let (a, log) = (approvals.clone(), asked.clone());
    std::thread::spawn(move || {
        for e in rx {
            if let UiEvent::Approval(Some(s)) = e {
                let ok = answer(&s.summary);
                log.lock().unwrap().push(s.summary);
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

/// A second, independent CDP connection to the test Chrome: used to check the page from outside Ottoman.
struct Inspector {
    cdp: Arc<Cdp>,
    session: String,
}

impl Inspector {
    async fn attach(ws: &str, url_part: &str) -> Self {
        let cdp = Cdp::connect(ws).await.expect("inspect CDP connects");
        for _ in 0..50 {
            let targets = cdp.send("Target.getTargets", serde_json::json!({}), None, Duration::from_secs(10)).await.expect("targets");
            let found = targets["targetInfos"].as_array().into_iter().flatten().find_map(|t| {
                (t["type"] == "page" && t["url"].as_str().unwrap_or("").contains(url_part)).then(|| t["targetId"].as_str().unwrap_or("").to_string())
            });
            if let Some(id) = found {
                let att = cdp
                    .send("Target.attachToTarget", serde_json::json!({ "targetId": id, "flatten": true }), None, Duration::from_secs(10))
                    .await
                    .expect("attach to page");
                let session = att["sessionId"].as_str().expect("session id").to_string();
                return Self { cdp, session };
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("no page target matching {url_part}");
    }

    async fn eval(&self, expr: &str) -> Value {
        let r = self
            .cdp
            .send(
                "Runtime.evaluate",
                serde_json::json!({ "expression": expr, "returnByValue": true, "awaitPromise": true }),
                Some(&self.session),
                Duration::from_secs(15),
            )
            .await
            .unwrap_or_else(|e| panic!("evaluate `{expr}`: {e}"));
        assert!(r.get("exceptionDetails").is_none(), "page script `{expr}` failed: {r}");
        r["result"]["value"].clone()
    }

    async fn screenshot(&self) -> Vec<u8> {
        let r = self
            .cdp
            .send("Page.captureScreenshot", serde_json::json!({ "format": "png" }), Some(&self.session), Duration::from_secs(15))
            .await
            .expect("screenshot");
        base64::engine::general_purpose::STANDARD.decode(r["data"].as_str().unwrap_or("")).expect("base64 png")
    }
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

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Chrome; run with --ignored"]
async fn e2e_mail() {
    // Mail-client friction found driving Gmail: opening a message whose preview says "reply", or a Reply button that
    // only opens a box, must not ask; Enter in a multi-line body is not pressed; Send and a Reply next to composed
    // text still ask.
    let addr = demo::serve(0).await.unwrap();
    let base = format!("http://127.0.0.1:{}", addr.port());
    let (_chrome, ws) = start_chrome().await;
    let (mut h, asked) = hands(Some(ws), |_| true);
    h.begin();
    run(&mut h, &format!("navigate {base}/mail.html")).await;
    let row = find(&mut h, "text", "Weekly sync").await;
    let r = run(&mut h, &format!("click #{row}")).await;
    assert!(asked.lock().unwrap().is_empty(), "opening a message asks nothing: {r} / {:?}", asked.lock().unwrap());
    let reply = find(&mut h, "button", "Reply").await;
    let r = run(&mut h, &format!("click #{reply}")).await;
    assert!(asked.lock().unwrap().is_empty(), "an empty Reply only opens the box: {r}");
    let body = find(&mut h, "textbox", "Message Body").await;
    let r = run(&mut h, &format!("type #{body} \"Thanks, all good\" enter")).await;
    assert!(r.contains("Did not press Enter"), "{r}");
    assert!(asked.lock().unwrap().is_empty(), "{r}");
    // Ctrl+Enter sends in Gmail: in the composed body it asks like Send.
    let r = run(&mut h, "press Control+Enter").await;
    assert!(asked.lock().unwrap().iter().any(|s| s.contains("Control+Enter")), "Ctrl+Enter asks: {r}");
    let reply = find(&mut h, "button", "Reply").await;
    run(&mut h, &format!("click #{reply}")).await;
    assert!(asked.lock().unwrap().iter().any(|s| s.contains("Reply")), "Reply next to composed text asks");
    let send = find(&mut h, "button", "Send").await;
    run(&mut h, &format!("click #{send}")).await;
    assert!(asked.lock().unwrap().iter().any(|s| s.contains("Send")), "Send asks");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let l = log(&base).await;
    let sent = l.iter().find(|e| e["form"] == "mail-reply").unwrap_or_else(|| panic!("no send: {l:?}"));
    assert_eq!(sent["data"]["body"], "Thanks, all good");
}

/// One structured tool call through the same entry the Live session uses.
async fn tool(h: &mut Hands, tasks: &Arc<Mutex<ottoman::task::TaskManager>>, name: &str, args: Value) -> Value {
    let abort = h.abort.clone();
    ottoman::tools::execute(h, tasks, &abort, name, args).await.response
}

/// `run_steps` on real Chrome: a whole form in one call (labels resolved against the page, Send still asks), a
/// decline stopping the batch, a new page stopping it, and labels for controls that appear only mid-batch.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Chrome; run with --ignored"]
async fn e2e_run_steps() {
    let addr = demo::serve(0).await.unwrap();
    let base = format!("http://127.0.0.1:{}", addr.port());
    let (_chrome, ws) = start_chrome().await;
    let (mut h, asked) = hands(Some(ws), |s| !s.contains("Pay"));
    let tasks: Arc<Mutex<ottoman::task::TaskManager>> = Arc::default();
    tasks.lock().unwrap().begin("e2e run_steps", false);
    h.begin();

    // A whole form in one call; Send still asks (approved here) and the submit lands.
    run(&mut h, &format!("navigate {base}/forms.html")).await;
    let _ = h.observe().await;
    let steps = json!([
        { "action": "type", "label": "Full name", "text": "Grace Hopper" },
        { "action": "type", "label": "Email *", "text": "grace@example.com" },
        { "action": "type", "label": "Message", "text": "Batched from run_steps" },
        { "action": "click", "label": "I accept the terms" },
        { "action": "click", "label": "Send message" }
    ]);
    let r = tool(&mut h, &tasks, "run_steps", json!({ "steps": steps })).await;
    assert_eq!(r["success"], true, "{r}");
    assert_eq!(r["data"]["steps"].as_array().unwrap().len(), 5, "{r}");
    assert!(r["data"]["observation"].is_object(), "a fresh observation comes back: {r}");
    assert!(asked.lock().unwrap().iter().any(|s| s.contains("Send message")), "Send asks inside a batch");
    tokio::time::sleep(Duration::from_millis(800)).await;
    let l = log(&base).await;
    let contact = l.iter().find(|e| e["form"] == "contact").unwrap_or_else(|| panic!("no submit: {l:?} / {r}"));
    assert_eq!(contact["data"]["name"], "Grace Hopper");
    assert_eq!(contact["data"]["message"], "Batched from run_steps");

    // A declined gated step stops the batch: nothing after it runs, nothing is paid.
    run(&mut h, &format!("navigate {base}/product.html?id=1")).await;
    let _ = h.observe().await;
    let r = tool(&mut h, &tasks, "run_steps", json!({ "steps": [{ "action": "click", "label": "Add to cart" }] })).await;
    assert_eq!(r["success"], true, "{r}");
    run(&mut h, &format!("navigate {base}/cart.html")).await;
    let _ = h.observe().await;
    let r = tool(
        &mut h,
        &tasks,
        "run_steps",
        json!({ "steps": [{ "action": "click", "label": "Pay now" }, { "action": "navigate", "url": format!("{base}/shop.html") }] }),
    )
    .await;
    assert_eq!(r["error_code"], "USER_DECLINED", "{r}");
    assert_eq!(r["data"]["not_run"][0]["step"], 2, "{r}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(log(&base).await.iter().all(|e| e["form"] != "checkout"));

    // A new page mid-batch stops it: the step planned on the old page does not run.
    let r = tool(
        &mut h,
        &tasks,
        "run_steps",
        json!({ "steps": [{ "action": "navigate", "url": format!("{base}/mail.html") }, { "action": "click", "label": "Pay now" }] }),
    )
    .await;
    assert_eq!(r["error_code"], "STRUCTURE_CHANGED", "{r}");
    assert_eq!(r["data"]["not_run"][0]["step"], 2, "{r}");
    assert!(r["data"]["view_text"].as_str().unwrap_or("").contains("Weekly sync"), "the fresh view is the new page: {r}");

    // Labels for controls that only appear after earlier steps: open the message, Reply, type in the box.
    tasks.lock().unwrap().begin("Open the Weekly sync email and type \"Typed mid-batch\" into a reply, without sending it", false);
    let r = tool(
        &mut h,
        &tasks,
        "run_steps",
        json!({ "steps": [
            { "action": "click", "label": "Weekly sync" },
            { "action": "click", "label": "Reply" },
            { "action": "type", "label": "Message Body", "text": "Typed mid-batch" }
        ] }),
    )
    .await;
    assert_eq!(r["success"], true, "{r}");
    let view = h.observe().await.text;
    assert!(view.contains("Typed mid-batch"), "the reply box has the text:\n{view}");
    assert!(!asked.lock().unwrap().iter().any(|s| s.contains("Reply") || s.contains("Weekly")), "opening and an empty Reply ask nothing");

    // With a key, the strict done check runs on the real decider: a claim the screen does not show is rejected and the
    // task stays open; a claim it does show completes it.
    let _ = dotenvy::dotenv();
    if let Ok(key) = ottoman::config::api_key() {
        *h.gate.vision.lock().unwrap() = Some(ottoman::decider::Decider::new(key, Config::default().decision_model));
        let r =
            tool(&mut h, &tasks, "update_task_progress", json!({ "status": "completed", "note": "The reply was sent and appears in the Sent folder" })).await;
        assert_eq!(r["error_code"], "DONE_NOT_SHOWN", "a false claim is rejected: {r}");
        assert_ne!(tasks.lock().unwrap().status_json()["status"], "completed");
        let r =
            tool(&mut h, &tasks, "update_task_progress", json!({ "status": "completed", "note": "The reply box contains the text \"Typed mid-batch\"" })).await;
        assert_eq!(r["success"], true, "a true claim completes: {r}");
        assert_eq!(tasks.lock().unwrap().status_json()["status"], "completed");
    }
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

/// Whether the first line in the current view matching `role "name` carries `flag` (`checked`, `focused`, ...).
async fn has_flag(h: &mut Hands, role: &str, name: &str, flag: &str) -> bool {
    let view = h.observe().await.text;
    let re = Regex::new(&format!(r#"\[(\d+)\] {role} "{}[^\n]*"#, regex::escape(name))).unwrap();
    re.find(&view).unwrap_or_else(|| panic!("no {role} \"{name}\" in:\n{view}")).as_str().contains(flag)
}

/// Ottoman's pointer window is on screen, topmost and click-through once it has acted (it fades out when idle).
fn assert_pointer_visible() {
    use windows::{
        Win32::UI::WindowsAndMessaging::{FindWindowW, GWL_EXSTYLE, GetWindowLongW, IsWindowVisible, WS_EX_LAYERED, WS_EX_TOPMOST, WS_EX_TRANSPARENT},
        core::w,
    };
    for _ in 0..20 {
        if let Ok(h) = unsafe { FindWindowW(w!("OttomanPointer"), w!("")) }
            && unsafe { IsWindowVisible(h) }.as_bool()
        {
            let ex = unsafe { GetWindowLongW(h, GWL_EXSTYLE) } as u32;
            for (flag, name) in [(WS_EX_TOPMOST.0, "topmost"), (WS_EX_LAYERED.0, "layered"), (WS_EX_TRANSPARENT.0, "click-through")] {
                assert!(ex & flag != 0, "Ottoman's pointer is not {name}: {ex:#x}");
            }
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("Ottoman's pointer is not visible");
}

/// Paint's state as reported independently by UI Automation: canvas size/rectangle, tool, Undo, text box content.
fn paint_state() -> std::collections::HashMap<String, String> {
    uia("paint").lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect()
}

fn canvas_rect(p: &std::collections::HashMap<String, String>) -> (i32, i32, i32, i32) {
    let n: Vec<i32> = p
        .get("canvas")
        .unwrap_or_else(|| panic!("no canvas rect in {p:?}"))
        .split(',')
        .map(|s| s.parse().unwrap_or_else(|_| panic!("bad rect: {s}")))
        .collect();
    (n[0], n[1], n[2], n[3])
}

/// Dark pixels (paint) inside a screen rectangle of the window, from an independent window capture.
fn dark_pixels(hwnd: isize, (rx, ry, rw, rh): (i32, i32, i32, i32)) -> usize {
    let (wx, wy, ww, wh) = desktop::window_rect(hwnd).unwrap();
    let img = desktop::capture_window(hwnd).unwrap();
    let (sx, sy) = (img.width() as f64 / ww as f64, img.height() as f64 / wh as f64);
    let x0 = (((rx - wx) as f64 * sx).round().max(0.0) as u32).min(img.width());
    let y0 = (((ry - wy) as f64 * sy).round().max(0.0) as u32).min(img.height());
    let x1 = (((rx - wx + rw) as f64 * sx).round().max(0.0) as u32).min(img.width());
    let y1 = (((ry - wy + rh) as f64 * sy).round().max(0.0) as u32).min(img.height());
    let mut n = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let p = img.get_pixel(x, y);
            if p[0] < 110 && p[1] < 110 && p[2] < 110 {
                n += 1;
            }
        }
    }
    n
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "opens Paint; run with --ignored"]
async fn e2e_paint() {
    // The test closes Paint at the end, so never run it over the user's own Paint window.
    assert!(!uia("windows").lines().any(|l| l.starts_with("mspaint|")), "Close Paint first: this test opens and closes it.");
    let (mut h, _asked) = hands(None, |s| s.to_lowercase().contains("save"));
    {
        let mut c = h.cfg.lock().unwrap();
        c.drive_consent = true;
        c.pointer = true;
    }
    ottoman::pointer::start(true);
    h.begin();
    ottoman::pointer::glide(400, 300);
    assert_pointer_visible();

    // Open Paint and wait for its window to be readable.
    let r = run(&mut h, "open \"Paint\"").await;
    assert!(r.contains("Paint"), "{r}");
    let Focus::App(hwnd) = h.focus() else { panic!("Paint is not the focused app") };
    for _ in 0..20 {
        if paint_state().contains_key("size") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let p = paint_state();
    let size = p.get("size").unwrap_or_else(|| panic!("new Paint canvas: {p:?}"));
    assert!(size.ends_with("px"), "new Paint canvas: {p:?}");
    assert_eq!(p.get("undo").map(String::as_str), Some("False"));
    // Paint remembers the canvas size from its last session, so pick a target different from the current size.
    let (tw, th) = if size == "600 × 450px" { (640, 480) } else { (600, 450) };

    // Resize the canvas to tw x th pixels.
    let resize = find(&mut h, "button", "Resize and skew").await;
    let r = run(&mut h, &format!("click #{resize}")).await;
    assert!(!r.starts_with("ERROR"), "{r}");
    let pixels = find(&mut h, "radio button", "Pixels").await;
    run(&mut h, &format!("click #{pixels}")).await;
    if has_flag(&mut h, "button", "Maintain aspect ratio", "checked").await {
        let ratio = find(&mut h, "button", "Maintain aspect ratio").await;
        run(&mut h, &format!("click #{ratio}")).await;
    }
    let horiz = find(&mut h, "edit", "Horizontal").await;
    let r = run(&mut h, &format!("type #{horiz} \"{tw}\"")).await;
    assert!(!r.starts_with("ERROR"), "{r}");
    let vert = find(&mut h, "edit", "Vertical").await;
    let r = run(&mut h, &format!("type #{vert} \"{th}\"")).await;
    assert!(!r.starts_with("ERROR"), "{r}");
    let ok = find(&mut h, "button", "OK").await;
    let r = run(&mut h, &format!("click #{ok}")).await;
    assert!(!r.starts_with("ERROR"), "{r}");
    let want = format!("{tw} × {th}px");
    let view = h.observe().await.text;
    assert!(view.contains(&want), "canvas was not resized to {want}:\n{view}");
    let p = paint_state();
    assert_eq!(p.get("size").map(String::as_str), Some(want.as_str()), "{p:?}");

    // Draw a pencil stroke across the blank canvas.
    if !p.get("tool").is_some_and(|t| t.contains("Pencil")) {
        let pencil = find(&mut h, "button", "Pencil").await;
        run(&mut h, &format!("click #{pencil}")).await;
        let _ = h.observe().await;
    }
    let canvas = canvas_rect(&paint_state());
    let before_draw = dark_pixels(hwnd, canvas);
    let (wleft, wtop, ww, wh) = desktop::window_rect(hwnd).unwrap();
    let side = ww.max(wh) as f64;
    let grid = |sx: f64, sy: f64| format!("{:.1} {:.1}", (sx - wleft as f64) / side * 1000.0, (sy - wtop as f64) / side * 1000.0);
    let (x0, y0) = (canvas.0 as f64 + canvas.2 as f64 * 0.12, canvas.1 as f64 + canvas.3 as f64 * 0.55);
    let (x1, y1) = (canvas.0 as f64 + canvas.2 as f64 * 0.88, canvas.1 as f64 + canvas.3 as f64 * 0.82);
    let r = run(&mut h, &format!("drag {} {}", grid(x0, y0), grid(x1, y1))).await;
    assert!(!r.starts_with("ERROR"), "{r}");
    let after_draw = dark_pixels(hwnd, canvas);
    assert!(after_draw > before_draw + 50, "the stroke did not land on the canvas ({before_draw} -> {after_draw} dark pixels)");
    assert_eq!(paint_state().get("undo").map(String::as_str), Some("True"));

    // Type text on the canvas with the Text tool in one run_steps batch: pick the tool, click to place the box,
    // then type into the box, which only exists after the click (named by label, resolved on a fresh read).
    let before_text = dark_pixels(hwnd, canvas_rect(&paint_state()));
    let _ = h.observe().await;
    let (px, py) = (canvas.0 as f64 + canvas.2 as f64 * 0.2, canvas.1 as f64 + canvas.3 as f64 * 0.2);
    let (gx, gy) = ((px - wleft as f64) / side * 1000.0, (py - wtop as f64) / side * 1000.0);
    let mut steps = vec![];
    if !paint_state().get("tool").is_some_and(|t| t.contains("Text")) {
        steps.push(json!({ "action": "click", "label": "Text" }));
    }
    steps.push(json!({ "action": "click", "x": gx, "y": gy }));
    steps.push(json!({ "action": "type", "label": "Text edit box", "text": "Hello Paint" }));
    let tasks: Arc<Mutex<ottoman::task::TaskManager>> = Arc::default();
    tasks.lock().unwrap().begin("Type \"Hello Paint\" on the Paint canvas with the Text tool", false);
    let r = tool(&mut h, &tasks, "run_steps", json!({ "steps": steps })).await;
    assert_eq!(r["success"], true, "{r}");
    let p = paint_state();
    assert_eq!(p.get("text").map(String::as_str), Some("Hello Paint"), "typed text: {p:?}");
    let after_text = dark_pixels(hwnd, canvas_rect(&p));
    assert!(after_text > before_text, "typed text is not visible ({before_text} -> {after_text} dark pixels)");
    // With a key, the strict done check judges the real Paint window: a claim of more than the screen shows (saved to
    // a file) is rejected, the true one completes the task.
    let _ = dotenvy::dotenv();
    if let Ok(key) = ottoman::config::api_key() {
        *h.gate.vision.lock().unwrap() = Some(ottoman::decider::Decider::new(key, Config::default().decision_model));
        let r = tool(
            &mut h,
            &tasks,
            "update_task_progress",
            json!({ "status": "completed", "note": "Hello Paint is on the canvas and the picture was saved as hello.png" }),
        )
        .await;
        assert_eq!(r["error_code"], "DONE_NOT_SHOWN", "a claim of more than the screen shows is rejected: {r}");
        let r = tool(&mut h, &tasks, "update_task_progress", json!({ "status": "completed", "note": "The canvas shows the text Hello Paint" })).await;
        assert_eq!(r["success"], true, "the true claim completes: {r}");
        // Vision stays on through the close dialog: the aim check must pass "Don't save" (it used to judge a
        // screenshot taken mid-glide and refuse).
    }
    // Switch tools to commit the text into the picture.
    let pencil = find(&mut h, "button", "Pencil").await;
    run(&mut h, &format!("click #{pencil}")).await;
    assert!(!paint_state().contains_key("text"), "the text box is still open");
    assert_pointer_visible();

    // Close Paint; unsaved work asks before discarding.
    run(&mut h, "close \"Paint\"").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let _ = h.observe().await;
    let dont = find(&mut h, "button", "Don’t save").await;
    let r = run(&mut h, &format!("click #{dont}")).await;
    assert!(!r.starts_with("ERROR"), "{r}");
    for _ in 0..20 {
        if !uia("windows").lines().any(|l| l.starts_with("mspaint|")) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("close left Paint open");
}

async fn must(h: &mut Hands, line: &str) -> String {
    let r = run(h, line).await;
    assert!(!r.starts_with("ERROR"), "`{line}` failed: {r}");
    tokio::time::sleep(Duration::from_millis(120)).await;
    r
}

/// The ref of the focused Excalidraw text editor (its textarea shows up as an unnamed textbox).
async fn textbox_ref(h: &mut Hands) -> usize {
    for _ in 0..20 {
        let view = h.observe().await.text;
        if let Some(line) = view.lines().find(|l| l.split_whitespace().nth(1) == Some("textbox"))
            && let Some(r) = line.split('[').nth(1).and_then(|s| s.split(']').next()).and_then(|s| s.parse().ok())
        {
            return r;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("Excalidraw's text editor did not appear");
}

/// The real Excalidraw site in Chrome: draws a "How an LLM works" flow diagram with rectangles, arrows and text.
/// Checked independently over a second CDP connection: the saved Excalidraw scene and a rendered screenshot.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Chrome and internet (excalidraw.com); run with --ignored"]
async fn e2e_excalidraw() {
    let (_chrome, ws) = start_chrome().await;
    let (mut h, _asked) = hands(Some(ws.clone()), |_| true);
    h.begin();
    let r = run(&mut h, "navigate https://excalidraw.com").await;
    assert!(!r.starts_with("ERROR"), "{r}");
    let inspector = Inspector::attach(&ws, "excalidraw.com").await;

    // Wait for the app to mount, clear any first-run splash/selection and take a fresh view (screenshot for grid points).
    for _ in 0..100 {
        if inspector.eval("document.readyState === 'complete' && !!document.querySelector('canvas')").await == serde_json::json!(true) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(1800)).await;
    let _ = run(&mut h, "press Escape").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = h.observe().await;

    let w = inspector.eval("innerWidth").await.as_f64().expect("innerWidth");
    let ht = inspector.eval("innerHeight").await.as_f64().expect("innerHeight");
    assert!(w >= 900.0 && ht >= 600.0, "browser viewport too small: {w}x{ht}");
    let side = w.max(ht);
    let grid = |x: f64, y: f64| format!("{:.1} {:.1}", x / side * 1000.0, y / side * 1000.0);

    // Snake layout: three boxes across the top, three back across the bottom, arrows between them.
    let title = "How an LLM works";
    let labels = ["Prompt", "Tokenizer", "Embeddings", "Transformer", "Token probabilities", "Response"];
    let left = 250.0;
    let right = w - 60.0;
    let gap = 80.0;
    let box_w = ((right - left) - 2.0 * gap) / 3.0;
    let box_h = 64.0;
    let col = |i: usize| left + i as f64 * (box_w + gap);
    let (r1, r2) = (170.0, 380.0);
    let boxes =
        [(col(0), r1, labels[0]), (col(1), r1, labels[1]), (col(2), r1, labels[2]), (col(2), r2, labels[3]), (col(1), r2, labels[4]), (col(0), r2, labels[5])];
    let (cy1, cy2) = (r1 + box_h / 2.0, r2 + box_h / 2.0);
    let mid = |i: usize| col(i) + box_w / 2.0;
    let arrows = [
        ((col(0) + box_w, cy1), (col(1), cy1)),
        ((col(1) + box_w, cy1), (col(2), cy1)),
        ((mid(2), r1 + box_h), (mid(2), r2)),
        ((col(2), cy2), (col(1) + box_w, cy2)),
        ((col(1), cy2), (col(0) + box_w, cy2)),
    ];

    // Title.
    must(&mut h, "press t").await;
    must(&mut h, &format!("click {}", grid((left + right) / 2.0 - 78.0, 105.0))).await;
    let tb = textbox_ref(&mut h).await;
    must(&mut h, &format!("type #{tb} \"{title}\"")).await;
    must(&mut h, "press Escape").await;

    // Six boxes.
    for &(x, y, _) in &boxes {
        must(&mut h, "press r").await;
        must(&mut h, &format!("drag {} {}", grid(x, y), grid(x + box_w, y + box_h))).await;
    }
    // Five arrows: two across the top, one down, two back across the bottom.
    for &(from, to) in &arrows {
        must(&mut h, "press a").await;
        must(&mut h, &format!("drag {} {}", grid(from.0, from.1), grid(to.0, to.1))).await;
    }
    // Label each box.
    for &(x, y, label) in &boxes {
        must(&mut h, "press t").await;
        must(&mut h, &format!("click {}", grid(x + 28.0, y + box_h / 2.0))).await;
        let tb = textbox_ref(&mut h).await;
        must(&mut h, &format!("type #{tb} \"{label}\"")).await;
        must(&mut h, "press Escape").await;
    }
    let _ = must(&mut h, "press Escape").await;
    tokio::time::sleep(Duration::from_millis(800)).await;

    // Independent check 1: Excalidraw's saved scene (localStorage), read over a second CDP connection.
    let visible = |s: &[Value]| -> Vec<Value> { s.iter().filter(|e| e["isDeleted"] != true).cloned().collect() };
    let mut scene = vec![];
    for _ in 0..50 {
        let raw = inspector.eval("localStorage.getItem('excalidraw') || '[]'").await;
        scene = serde_json::from_str(raw.as_str().unwrap_or("[]")).unwrap_or_else(|e| panic!("bad Excalidraw scene ({e}): {raw}"));
        if visible(&scene).len() >= 18 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let vis = visible(&scene);
    let rects: Vec<&Value> = vis.iter().filter(|e| e["type"] == "rectangle").collect();
    let texts: Vec<&Value> = vis.iter().filter(|e| e["type"] == "text").collect();
    let drawn_arrows: Vec<&Value> = vis.iter().filter(|e| e["type"] == "arrow").collect();
    assert_eq!(rects.len(), 6, "rectangles in scene: {vis:?}");
    assert_eq!(texts.len(), 7, "text labels: {:?}", texts.iter().map(|e| e["text"].clone()).collect::<Vec<_>>());
    assert_eq!(drawn_arrows.len(), 5, "arrows in scene: {}", drawn_arrows.len());

    let seen: Vec<String> = texts.iter().map(|t| t["text"].as_str().unwrap_or("").trim().to_string()).collect();
    for want in std::iter::once(title).chain(labels.iter().copied()) {
        assert!(seen.iter().any(|s| s == want), "missing text \"{want}\" in {seen:?}");
    }
    let rect_ids: std::collections::HashSet<String> = rects.iter().map(|r| r["id"].as_str().unwrap_or("").to_string()).collect();
    for r in &rects {
        let (x, y, rw, rh) =
            (r["x"].as_f64().unwrap_or(0.0), r["y"].as_f64().unwrap_or(0.0), r["width"].as_f64().unwrap_or(0.0), r["height"].as_f64().unwrap_or(0.0));
        assert!((rw - box_w).abs() < 15.0 && (rh - box_h).abs() < 15.0, "unexpected box size: {r}");
        assert!(x >= left - 15.0 && x + rw <= right + 15.0, "box outside the layout: {r}");
        assert!((y - r1).abs() < 15.0 || (y - r2).abs() < 15.0, "box in the wrong row: {r}");
    }
    let mut bound = std::collections::HashSet::new();
    for a in &drawn_arrows {
        assert_eq!(a["endArrowhead"], "arrow", "not an arrowhead arrow: {a}");
        let sb = a["startBinding"]["elementId"].as_str().unwrap_or_else(|| panic!("arrow not bound at its start: {a}"));
        let eb = a["endBinding"]["elementId"].as_str().unwrap_or_else(|| panic!("arrow not bound at its end: {a}"));
        assert!(rect_ids.contains(sb) && rect_ids.contains(eb) && sb != eb, "arrow binds {sb} -> {eb}: {a}");
        bound.insert(sb.to_string());
        bound.insert(eb.to_string());
        let len = a["width"].as_f64().unwrap_or(0.0).max(a["height"].as_f64().unwrap_or(0.0));
        assert!(len > 40.0, "arrow too short: {a}");
    }
    assert_eq!(bound.len(), 6, "arrows should connect all six boxes: {bound:?}");
    for t in &texts {
        let s = t["text"].as_str().unwrap_or("").trim();
        let (tx, ty) = (t["x"].as_f64().unwrap_or(0.0), t["y"].as_f64().unwrap_or(0.0));
        if s == title {
            assert!(ty < r1, "title is not above the diagram: {t}");
            continue;
        }
        let inside = rects.iter().any(|r| {
            let (x, y, rw, rh) =
                (r["x"].as_f64().unwrap_or(0.0), r["y"].as_f64().unwrap_or(0.0), r["width"].as_f64().unwrap_or(0.0), r["height"].as_f64().unwrap_or(0.0));
            tx >= x && tx <= x + rw && ty >= y && ty <= y + rh
        });
        assert!(inside, "\"{s}\" is not inside a box: {t}");
    }

    // Independent check 2: the rendered page really shows the boxes and arrows (dark pixels in a screenshot).
    let png = inspector.screenshot().await;
    let shot_path = std::env::temp_dir().join("ottoman-e2e-excalidraw.png");
    let _ = std::fs::write(&shot_path, &png);
    let img = image::load_from_memory(&png).expect("screenshot PNG").to_rgb8();
    let (sx, sy) = (img.width() as f64 / w, img.height() as f64 / ht);
    let dark = |x0: f64, y0: f64, x1: f64, y1: f64| -> usize {
        let (x0, y0) = ((x0 * sx).max(0.0) as u32, (y0 * sy).max(0.0) as u32);
        let (x1, y1) = (((x1 * sx).ceil() as u32).min(img.width()), ((y1 * sy).ceil() as u32).min(img.height()));
        let mut n = 0;
        for y in y0..y1 {
            for x in x0..x1 {
                let p = img.get_pixel(x, y);
                if p[0] < 120 && p[1] < 120 && p[2] < 120 {
                    n += 1;
                }
            }
        }
        n
    };
    for &(x, y, label) in &boxes {
        let n = dark(x - 4.0, y - 4.0, x + box_w + 4.0, y + box_h + 4.0);
        assert!(n > 250, "box \"{label}\" is not visibly drawn ({n} dark pixels)");
    }
    for &(from, to) in &arrows {
        let (x0, y0, x1, y1) = if (from.1 - to.1).abs() < 1.0 {
            if from.0 < to.0 { (from.0 + 4.0, from.1 - 12.0, to.0 - 4.0, to.1 + 12.0) } else { (to.0 + 4.0, to.1 - 12.0, from.0 - 4.0, from.1 + 12.0) }
        } else {
            (from.0 - 12.0, from.1 + 4.0, to.0 + 12.0, to.1 - 4.0)
        };
        let n = dark(x0, y0, x1, y1);
        assert!(n > 20, "an arrow is not visibly drawn ({n} dark pixels)");
    }
}

/// The real Gemini APIs with the configured models: Decision answers and a Live session that speaks.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "calls Gemini (needs GEMINI_API_KEY in .env); run with --ignored"]
async fn e2e_gemini() {
    use futures_util::{SinkExt, StreamExt};
    use ottoman::{decider::Decider, gemini};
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

/// No blank agent tab: connecting starts in the user's tab, and a page opens in an agent tab only when one is
/// loaded. A site already open in a tab the user opened is reused, not opened again, and stays the user's:
/// closing it still asks.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn e2e_reuses_open_tabs() {
    let addr = demo::serve(0).await.unwrap();
    let base = format!("http://127.0.0.1:{}", addr.port());
    let (_chrome, ws) = start_chrome().await;
    let (mut h, asked) = hands(Some(ws.clone()), |_| false);
    h.begin();
    // Connecting opens no blank tab: Ottoman starts in the user's tab. An earlier run's empty agent tab is reused.
    let user = Cdp::connect(&ws).await.unwrap();
    let count = |u: &Arc<Cdp>| {
        let u = u.clone();
        async move {
            let r = u.send("Target.getTargets", serde_json::json!({}), None, Duration::from_secs(10)).await.unwrap();
            r["targetInfos"].as_array().unwrap().iter().filter(|t| t["type"] == "page").count()
        }
    };
    let at_start = count(&user).await;
    let _ = h.observe().await;
    assert_eq!(count(&user).await, at_start, "connecting opened no tab");
    // Opening a site from the user's blank tab loads it in an agent tab; the user's tab is left as it was.
    let r = run(&mut h, &format!("open {base}/forms.html")).await;
    assert!(r.contains("new tab"), "{r}");
    assert_eq!(count(&user).await, at_start + 1);
    // Then the user opens the mail page in a tab of their own.
    user.send("Target.createTarget", serde_json::json!({ "url": format!("{base}/mail.html") }), None, Duration::from_secs(10)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let pages = || async {
        let r = user.send("Target.getTargets", serde_json::json!({}), None, Duration::from_secs(10)).await.unwrap();
        r["targetInfos"].as_array().unwrap().iter().filter(|t| t["type"] == "page").map(|t| t["url"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>()
    };
    let before = pages().await;

    let r = run(&mut h, &format!("open {base}/mail.html")).await;
    assert!(r.contains("already open"), "{r}");
    let after = pages().await;
    assert_eq!(after.iter().filter(|u| u.contains("mail.html")).count(), 1, "no second mail tab: {after:?}");
    assert_eq!(after.len(), before.len(), "nothing opened: {before:?} -> {after:?}");
    assert!(!after.iter().any(|u| u.starts_with("about:blank#ottoman-")), "no blank agent tab anywhere: {after:?}");
    assert!(h.observe().await.text.contains("Weekly sync"), "working in the user's mail tab");

    // Still the user's tab: closing it asks (declined here).
    let tabs = run(&mut h, "tabs").await;
    let i = tabs.lines().find(|l| l.contains("mail.html")).and_then(|l| l.split(':').next()).and_then(|n| n.trim().parse::<usize>().ok()).expect(&tabs);
    assert!(tabs.lines().any(|l| l.contains("mail.html") && l.contains("(user)")), "{tabs}");
    let r = run(&mut h, &format!("closetab {i}")).await;
    assert!(asked.lock().unwrap().iter().any(|s| s.contains("Close your tab")), "closing the user's tab asks: {r}");
    assert_eq!(pages().await.iter().filter(|u| u.contains("mail.html")).count(), 1, "declined: the tab stays");
}
