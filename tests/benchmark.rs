//! Latency/experience benchmark: fixed scripted tasks against the demo site, measuring per-stage time
//! (perception = observe, action = command execution; model/safety/verification are 0 here because no
//! model runs — those stages are measured live via the `timing: task {...}` log line) plus approvals asked.
//!
//!   cargo test --test benchmark -- --ignored --nocapture --test-threads=1
//!
//! Needs Chrome (throwaway profile) and, for the desktop rows, Windows. Prints a summary table and
//! writes it to `benchmark-results.txt` in the repo root. This measures the executor harness, not model
//! quality; compare runs before/after harness changes on the same machine.

#[allow(dead_code)]
#[path = "../examples/demo_server.rs"]
mod demo;

use std::{
    process::{Child, Command},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use ottoman::{
    Ui, UiEvent, chrome,
    commands::parse,
    config::Config,
    hands::{Hands, Step},
    metrics::{BenchRow, format_table},
    safety::{Abort, Approvals, Gate},
};

fn hands(cdp: Option<String>) -> (Hands, Arc<Mutex<Vec<String>>>) {
    let (ui, rx) = Ui::channel();
    let abort = Arc::new(Abort::default());
    let approvals = Arc::new(Approvals::new(ui, abort.clone()));
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let (a, log) = (approvals.clone(), asked.clone());
    std::thread::spawn(move || {
        for e in rx {
            if let UiEvent::Approval(Some(s)) = e {
                log.lock().unwrap().push(s.summary);
                a.resolve(true); // benchmark approves, but counts every ask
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

struct Chrome(Child, std::path::PathBuf);
impl Drop for Chrome {
    fn drop(&mut self) {
        let _ = Command::new("taskkill").args(["/F", "/T", "/PID", &self.0.id().to_string()]).output();
        std::thread::sleep(Duration::from_millis(500));
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

async fn start_chrome() -> (Chrome, String) {
    let dir = std::env::temp_dir().join(format!("ottoman-bench-{}", chrome::nonce()));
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

/// (name, path, text the observed view must contain)
const TASKS: &[(&str, &str, &str)] = &[
    ("open index", "/index.html", "Demo Lab"),
    ("open forms", "/forms.html", "Full name"),
    ("open tricky form", "/tricky-form.html", "Tricky"),
    ("open wizard", "/wizard.html", "Wizard"),
    ("open login", "/login.html", "Login"),
    ("open shop", "/shop.html", "Shop"),
    ("open post", "/post.html", "Post"),
    ("open dynamic", "/dynamic.html", "Dynamic"),
    ("open data", "/data.html", "Data"),
    ("open hard cases", "/hard.html", "Hard"),
];

#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark: needs Chrome (and Windows for desktop rows); run with --ignored --nocapture"]
async fn benchmark_demo_tasks() {
    let addr = demo::serve(0).await.unwrap();
    let base = format!("http://127.0.0.1:{}", addr.port());
    let (_chrome, ws) = start_chrome().await;
    let (mut h, asked) = hands(Some(ws));
    h.begin();
    let mut rows = Vec::new();
    for (name, path, expect) in TASKS {
        let asks_before = asked.lock().unwrap().len() as u64;
        let total = Instant::now();
        let mut action_ms = 0u64;
        let mut percept_ms = 0u64;
        let mut ok = false;
        let mut note = String::new();
        for line in [format!("navigate {base}{path}"), "read".to_string()] {
            let t = Instant::now();
            let cmd = parse(&line).expect("command").expect("valid");
            match h.run(&line, cmd).await {
                Step::Did { .. } | Step::Say(_) | Step::Ask(_) | Step::Done(_) => {}
            }
            action_ms += t.elapsed().as_millis() as u64;
        }
        let t = Instant::now();
        let view = h.observe().await.text;
        percept_ms += t.elapsed().as_millis() as u64;
        if view.contains(expect) {
            ok = true;
        } else {
            note = format!("view missing {expect:?}");
        }
        rows.push(BenchRow {
            task: (*name).into(),
            success: ok,
            total_ms: total.elapsed().as_millis() as u64,
            stages: [percept_ms, 0, 0, action_ms, 0],
            round_trips: 0,
            approvals: asked.lock().unwrap().len() as u64 - asks_before,
            note,
        });
    }
    // Desktop rows: open and close Notepad/Calculator where the OS allows; reported, not asserted.
    for app in ["Notepad", "Calculator"] {
        let total = Instant::now();
        let line = format!("open \"{app}\"");
        let cmd = parse(&line).expect("command").expect("valid");
        let step = h.run(&line, cmd).await;
        let ok = matches!(step, Step::Did { .. });
        rows.push(BenchRow {
            task: format!("open {app}"),
            success: ok,
            total_ms: total.elapsed().as_millis() as u64,
            stages: [0, 0, 0, total.elapsed().as_millis() as u64, 0],
            round_trips: 0,
            approvals: 0,
            note: if ok { String::new() } else { "needs Windows desktop".into() },
        });
        let line = format!("close \"{app}\"");
        if let Some(Ok(cmd)) = parse(&line) {
            let _ = h.run(&line, cmd).await;
        }
    }
    let table = format_table(&rows);
    println!("\n{table}");
    let _ = std::fs::write(concat!(env!("CARGO_MANIFEST_DIR"), "/benchmark-results.txt"), &table);
    assert!(rows[..TASKS.len()].iter().all(|r| r.success), "browser benchmark tasks failed:\n{table}");
}
