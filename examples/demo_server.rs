//! Dev-only test site for the agent: `cargo run --example demo_server` -> http://localhost:5555 (or DEMO_PORT).
//! Records every submit: GET /api/log shows what the agent sent, DELETE /api/log clears it.

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    extract::{Query, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use tower_http::services::ServeDir;

type Log = Arc<Mutex<Vec<Value>>>;

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

async fn submit(State(log): State<Log>, Query(q): Query<std::collections::HashMap<String, String>>, body: String) -> Response {
    let Ok(data) = serde_json::from_str::<Value>(&body) else { return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid json" }))).into_response() };
    let entry = json!({ "at": now(), "form": q.get("form").cloned().unwrap_or_else(|| "unknown".into()), "data": data });
    println!("[submit] {entry}");
    let mut l = log.lock().unwrap();
    l.push(entry);
    Json(json!({ "ok": true, "id": l.len() })).into_response()
}

async fn login(body: String) -> Response {
    let v: Value = match serde_json::from_str(if body.is_empty() { "{}" } else { &body }) {
        Ok(v) => v,
        Err(_) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid json" }))).into_response(),
    };
    if v["user"] != "demo" || v["pass"] != "demo" {
        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "Wrong username or password" }))).into_response();
    }
    ([(header::SET_COOKIE, "session=demo; Path=/; HttpOnly")], Json(json!({ "ok": true }))).into_response()
}

/// /account.html needs the login cookie.
async fn guard(req: Request, next: Next) -> Response {
    let signed_in = req.headers().get(header::COOKIE).and_then(|c| c.to_str().ok()).is_some_and(|c| c.split(';').any(|p| p.trim() == "session=demo"));
    if req.uri().path() == "/account.html" && !signed_in {
        return Redirect::to("/login.html?next=/account.html").into_response();
    }
    next.run(req).await
}

pub fn app() -> Router {
    let log: Log = Arc::default();
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("demo").join("public");
    Router::new()
        .route("/api/submit", post(submit))
        .route(
            "/api/log",
            get(|State(l): State<Log>| async move { Json(Value::Array(l.lock().unwrap().clone())) }).delete(|State(l): State<Log>| async move {
                l.lock().unwrap().clear();
                Json(json!({ "ok": true }))
            }),
        )
        .route("/api/login", post(login))
        .with_state(log)
        .fallback_service(ServeDir::new(root))
        .layer(middleware::from_fn(guard))
}

/// Serves the demo site on 127.0.0.1:`port` (0 picks a free port); returns the bound address.
pub async fn serve(port: u16) -> std::io::Result<SocketAddr> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, app()).await });
    Ok(addr)
}

#[allow(dead_code)] // unused when the e2e test includes this file
#[tokio::main]
async fn main() -> std::io::Result<()> {
    let port = std::env::var("DEMO_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(5555);
    let addr = serve(port).await?;
    println!("demo site on http://localhost:{}", addr.port());
    tokio::signal::ctrl_c().await
}
