//! Focused structured tools for Gemini Live (the Single Brain). Tool calls validate structured arguments,
//! route computer work through the existing `Hands`/`Cmd` execution and safety gates, update workspace/task
//! state, and return a structured result. Gemini Live is the only brain.

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    commands::{Cmd, Shot, Target},
    decider::Decider,
    hands::{Hands, Step},
    safety::{self, Abort},
    task::TaskManager,
};

pub struct ToolReply {
    pub response: Value,
    pub frame: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolResult {
    pub success: bool,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub application: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub workspace_changed: bool,
    /// True only when a visible/state change was actually observed after the action. `success` alone
    /// means the operation was sent/executed; never tell the user it worked when this is false.
    pub verified: bool,
    /// Current observation id after this call, so batched/sequential ref actions can recover without
    /// a full re-observe when only the id moved.
    pub observation_id: u64,
    pub observation_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    pub recoverable: bool,
    pub requires_new_observation: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

fn obj(props: Value, req: &[&str]) -> Value {
    json!({ "type": "OBJECT", "properties": props, "required": req })
}

fn decl(name: &str, description: &str, parameters: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        // Background-reasoning Live models require async tool declarations.
        "behavior": "NON_BLOCKING",
        "parameters": parameters,
    })
}

fn target_props() -> Value {
    json!({
        "ref": { "type": "INTEGER", "description": "Element ref from the latest observe_workspace/inspect view." },
        "x": { "type": "NUMBER", "description": "X on the 0-1000 grid over the square-padded screenshot (black padding bottom/right is not clickable; content may end well before 1000). Prefer ref." },
        "y": { "type": "NUMBER", "description": "Y on the 0-1000 grid over the square-padded screenshot; on wide windows content ends near y=560. Prefer ref." },
        "observation_id": { "type": "INTEGER", "description": "Observation id the ref came from; refused if stale." }
    })
}

/// Function declarations sent in the Gemini Live setup message.
pub fn declarations() -> Value {
    let mut props = target_props();
    props["right"] = json!({ "type": "BOOLEAN", "description": "Right-click instead of left-click." });
    props["double"] = json!({ "type": "BOOLEAN", "description": "Double-click." });
    json!([
        decl(
            "observe_workspace",
            "Observe the current computer workspace: active app/window/browser tab/page, URL/title, editor kind, focused and selected elements, recent changes, visible text/controls/refs, and a screenshot when available. Call this before acting when context is missing or after a meaningful change.",
            obj(
                json!({ "include_screenshot": { "type": "BOOLEAN", "description": "Include a fresh screenshot for visual tasks (default true; never captured while a password field or dialog is active)." } }),
                &[]
            )
        ),
        decl(
            "inspect_element",
            "Inspect one element by its ref from the latest observation (role, name, state, line). Rejected if the ref is from a stale observation.",
            obj(json!({ "ref": { "type": "INTEGER" }, "observation_id": { "type": "INTEGER" } }), &["ref"])
        ),
        decl(
            "search_workspace",
            "Search the latest observed workspace view for text, controls or content matching a query.",
            obj(json!({ "query": { "type": "STRING" }, "max_results": { "type": "INTEGER" }, "observation_id": { "type": "INTEGER" } }), &["query"])
        ),
        decl(
            "observe_changes",
            "Refresh the view and report what changed since the previous observation (new dialog, navigation, created/removed object, selection change, error).",
            obj(json!({ "include_screenshot": { "type": "BOOLEAN" } }), &[])
        ),
        decl(
            "click_element",
            "Click an element by ref or by X Y grid point. Ordinary clicks in apps/pages are automatic; send/pay/delete/publish style controls still pass through the safety gate.",
            obj(props, &[])
        ),
        decl("hover_element", "Move the pointer over an element by ref or X Y grid point without clicking (menus, tooltips).", obj(target_props(), &[])),
        decl(
            "wait_for",
            "Wait briefly for the screen to settle: give ms (max 10000) or text to wait until it appears in the view.",
            obj(json!({ "ms": { "type": "INTEGER" }, "text": { "type": "STRING" } }), &[])
        ),
        decl(
            "type_text",
            "Type text into an element ref. Password fields are always refused. Use append to preserve existing text and enter to press Enter after typing.",
            obj(
                json!({
                    "ref": { "type": "INTEGER" },
                    "text": { "type": "STRING" },
                    "append": { "type": "BOOLEAN" },
                    "enter": { "type": "BOOLEAN", "description": "Press Enter after typing. Only for a search box or the last field of a form when you mean to submit it; never while filling other fields (Enter submits the form)." },
                    "observation_id": { "type": "INTEGER" }
                }),
                &["ref", "text"]
            )
        ),
        decl(
            "press_keys",
            "Press a key or chord, e.g. Enter, Tab, Escape, ArrowDown, Control+A, Control+S, Control+Z. Never Alt+Space/Alt+Tab/Alt+F4/Windows-key window chords (refused; use manage_window). Result may be attempted-not-verified: observe before claiming it worked.",
            obj(json!({ "keys": { "type": "STRING" } }), &["keys"])
        ),
        decl(
            "scroll",
            "Scroll the page, a panel (ref) or a point up/down; omit direction with a ref to scroll that element into view.",
            obj(
                json!({
                    "direction": { "type": "STRING", "enum": ["up", "down"] },
                    "ref": { "type": "INTEGER" },
                    "x": { "type": "NUMBER" },
                    "y": { "type": "NUMBER" },
                    "observation_id": { "type": "INTEGER" }
                }),
                &[]
            )
        ),
        decl(
            "drag_element",
            "Drag from a ref or point to another ref/point or by an offset (dx/dy). In canvas apps select the object first (Paint: Select tool for committed text/pixels), drag from its center/border, then observe to verify it actually moved.",
            obj(
                json!({
                    "from_ref": { "type": "INTEGER" }, "from_x": { "type": "NUMBER" }, "from_y": { "type": "NUMBER" },
                    "to_ref": { "type": "INTEGER" }, "to_x": { "type": "NUMBER" }, "to_y": { "type": "NUMBER" },
                    "dx": { "type": "NUMBER" }, "dy": { "type": "NUMBER" },
                    "observation_id": { "type": "INTEGER" }
                }),
                &[]
            )
        ),
        decl(
            "select_element",
            "Select one or more options in a native select element by ref.",
            obj(
                json!({ "ref": { "type": "INTEGER" }, "values": { "type": "ARRAY", "items": { "type": "STRING" } }, "observation_id": { "type": "INTEGER" } }),
                &["ref", "values"]
            )
        ),
        decl(
            "browser_action",
            "Browser operations: navigate (url), back, tabs, tab (index), new_tab (url), close_tab (index), dialog (accept bool, optional text), read, upload (ref, file), paste (ref, optional file image), screenshot (what, ref/target/name/copy), browser (profile).",
            obj(
                json!({
                    "action": { "type": "STRING", "enum": ["navigate", "back", "tabs", "tab", "new_tab", "close_tab", "dialog", "read", "upload", "paste", "screenshot", "browser"] },
                    "url": { "type": "STRING" },
                    "index": { "type": "INTEGER" },
                    "accept": { "type": "BOOLEAN" },
                    "text": { "type": "STRING" },
                    "ref": { "type": "INTEGER" },
                    "file": { "type": "STRING" },
                    "what": { "type": "STRING", "enum": ["page", "full_page", "element", "desktop", "window"] },
                    "target": { "type": "STRING", "description": "Window title for screenshot window." },
                    "name": { "type": "STRING" },
                    "copy": { "type": "BOOLEAN" },
                    "profile": { "type": "STRING" },
                    "observation_id": { "type": "INTEGER" }
                }),
                &["action"]
            )
        ),
        decl(
            "manage_window",
            "Open an app/URL, focus a window/app, minimize or maximize a window, or ask a window to close. Use minimize/maximize here, never Alt+Space or other window chords through press_keys.",
            obj(
                json!({ "action": { "type": "STRING", "enum": ["open", "focus", "minimize", "maximize", "close"] }, "target": { "type": "STRING" } }),
                &["action", "target"]
            )
        ),
        decl(
            "manage_files",
            "Files in Ottoman's Pictures\\Ottoman folder only: list_saved, upload (ref,file), paste (ref, optional file image), screenshot_desktop, screenshot_window (target, name copy). No arbitrary file mutation.",
            obj(
                json!({
                    "action": { "type": "STRING", "enum": ["list_saved", "upload", "paste", "screenshot_desktop", "screenshot_window"] },
                    "ref": { "type": "INTEGER" }, "file": { "type": "STRING" }, "target": { "type": "STRING" },
                    "name": { "type": "STRING" }, "copy": { "type": "BOOLEAN" }, "observation_id": { "type": "INTEGER" }
                }),
                &["action"]
            )
        ),
        decl(
            "edit_document",
            "Ordinary document/canvas edit shortcuts: undo, redo, select_all, delete_selection, save. Deletion outside a detected editor still asks for approval.",
            obj(
                json!({ "operation": { "type": "STRING", "enum": ["undo", "redo", "select_all", "delete_selection", "save"] }, "observation_id": { "type": "INTEGER" } }),
                &["operation"]
            )
        ),
        decl("undo_action", "Undo the last action (Control+Z) in the current app or page.", obj(json!({}), &[])),
        decl("get_task_status", "Read the current task state, limits, steps and recent results.", obj(json!({}), &[])),
        decl(
            "update_task_progress",
            "Update the current task's objective, status or short progress note. Mark completed only after fresh observation or verification evidence.",
            obj(
                json!({
                    "objective": { "type": "STRING" },
                    "status": { "type": "STRING", "enum": ["understanding", "observing", "planning", "executing", "waiting_for_user", "verifying", "completed", "failed", "cancelled"] },
                    "note": { "type": "STRING" }
                }),
                &[]
            )
        ),
        decl("cancel_task", "Cancel the current task and stop any in-flight operation.", obj(json!({}), &[])),
        decl(
            "verify_action",
            "Verify a completion/action claim against a fresh observation using the independent Decision Model when available. Never treat a tool success alone as proof; returns verified, rejected or unavailable.",
            obj(json!({ "claim": { "type": "STRING" }, "task": { "type": "STRING" }, "observation_id": { "type": "INTEGER" } }), &["claim"])
        ),
        decl(
            "annotate",
            "Draw on the user's screen without clicking: circle around a ref or x y grid point, arrow to it (from x2 y2, or from up-left by default), highlight box (around a ref, or from x y to x2 y2), label with short text at a point, or clear all drawings. Use it to teach or show where something is (guide mode: point, do not click, unless the user then asks), and to narrate what you are about to do. Drawings are click-through, expire after `seconds` (default 6), and are invisible to your own screenshots. Optional color (default white: white marks, dark text on a near-white bubble): white, teal, amber, red, blue, green. Optional radius in grid units for circle.",
            obj(
                json!({
                    "action": { "type": "STRING", "enum": ["circle", "arrow", "highlight", "label", "clear"] },
                    "ref": { "type": "INTEGER", "description": "Element ref from the latest observation." },
                    "x": { "type": "NUMBER", "description": "X on the 0-1000 grid over the squared latest screenshot." },
                    "y": { "type": "NUMBER", "description": "Y on the 0-1000 grid over the squared latest screenshot." },
                    "x2": { "type": "NUMBER", "description": "Second grid point: arrow start, or highlight far corner." },
                    "y2": { "type": "NUMBER" },
                    "text": { "type": "STRING", "description": "Short label text (label action)." },
                    "color": { "type": "STRING", "enum": ["teal", "amber", "red", "blue", "green", "white"] },
                    "seconds": { "type": "NUMBER", "description": "How long the drawing stays, 1-30 (default 6)." },
                    "radius": { "type": "NUMBER", "description": "Circle radius in grid units (default fits the ref, else 60)." },
                    "observation_id": { "type": "INTEGER" }
                }),
                &["action"]
            )
        ),
        decl(
            "remember",
            "Save one short fact the user explicitly asks you to remember for future conversations, in their words. Never save passwords, PINs, card or bank numbers, IDs, or one-off task details.",
            obj(json!({ "fact": { "type": "STRING", "description": "The fact to remember, short and in the user's words." } }), &["fact"])
        ),
        decl(
            "forget_memory",
            "Forget saved facts the user asks you to forget. Give a word or phrase from the fact, or \"everything\" to clear all saved facts.",
            obj(json!({ "query": { "type": "STRING", "description": "What to forget: a word or phrase from the fact, or \"everything\"." } }), &["query"])
        ),
        decl(
            "confirm_action",
            "Ask the user to approve an important irreversible action right BEFORE doing it: pressing Send, paying, ordering, posting, commenting, replying, publishing, submitting, deleting important data. Never call it for typing, drafting, filling fields, searching, opening apps, ordinary edits or deleting one canvas object. Include exactly what will be paid, sent or posted. When the action is clicking an element, pass its id as target so the approval covers that click. Then do that one action right away with the appropriate tool.",
            obj(
                json!({
                    "summary": { "type": "STRING" },
                    "target": { "type": "STRING", "description": "Id of the element you will click next (e.g. element_26), from the latest observation." }
                }),
                &["summary"]
            )
        ),
        decl(
            "calculate",
            "Work out arithmetic exactly: + - * / % ^, parentheses, sqrt(). Always use this for any calculation the user asks about; never do math in your head.",
            obj(json!({ "expression": { "type": "STRING" } }), &["expression"])
        ),
        decl("stop_task", "Stop the task that is running on the computer.", obj(json!({}), &[])),
    ])
}

/// An element id as the model writes it: `element_26`, `26` or 26.
pub fn target_ref(v: &Value) -> Option<usize> {
    v.as_u64().map(|n| n as usize).or_else(|| v.as_str()?.trim().trim_start_matches("element_").trim_start_matches('#').parse().ok())
}

/// Whether `name` is one of the runtime-executed structured tools (not memory/math/confirm).
pub fn is_tool(name: &str) -> bool {
    matches!(
        name,
        "observe_workspace"
            | "inspect_element"
            | "search_workspace"
            | "observe_changes"
            | "click_element"
            | "hover_element"
            | "wait_for"
            | "type_text"
            | "press_keys"
            | "scroll"
            | "drag_element"
            | "select_element"
            | "browser_action"
            | "manage_window"
            | "manage_files"
            | "edit_document"
            | "undo_action"
            | "get_task_status"
            | "update_task_progress"
            | "cancel_task"
            | "verify_action"
            | "annotate"
    )
}

fn clip(s: &str, n: usize) -> String {
    crate::memory::clip_chars(s, n)
}

fn failed_text(text: &str) -> bool {
    let t = text.to_lowercase();
    t.contains("nothing changed")
        || t.contains("window looks the same")
        || t.starts_with("not clicked")
        || t.starts_with("not done")
        || t.contains("user declined")
        || t.contains("not available")
}

fn base(hands: &Hands, action: &str, success: bool) -> ToolResult {
    let ws = hands.workspace.lock().unwrap_or_else(|e| e.into_inner());
    base_ws(&ws, action, success)
}

fn base_ws(ws: &crate::workspace::WorkspaceContext, action: &str, success: bool) -> ToolResult {
    ToolResult {
        success,
        action: action.to_string(),
        application: ws.application(),
        workspace: Some(ws.workspace_label()),
        target_id: None,
        result: None,
        message: None,
        workspace_changed: false,
        verified: false,
        observation_id: ws.observation_id,
        observation_available: true,
        error_code: None,
        recoverable: false,
        requires_new_observation: false,
        data: None,
    }
}

fn ok_result(hands: &Hands, action: &str, message: impl Into<String>) -> ToolResult {
    let mut r = base(hands, action, true);
    r.result = Some(message.into());
    r
}

fn err_result(hands: &Hands, action: &str, code: &str, message: impl Into<String>, recoverable: bool, requires_new_observation: bool) -> ToolResult {
    let mut r = base(hands, action, false);
    r.error_code = Some(code.to_string());
    r.message = Some(message.into());
    r.recoverable = recoverable;
    r.requires_new_observation = requires_new_observation;
    r
}

fn reply(result: ToolResult, frame: Option<Vec<u8>>) -> ToolReply {
    let response = serde_json::to_value(result)
        .unwrap_or_else(|e| json!({ "success": false, "action": "tool", "error_code": "SERIALIZE_ERROR", "message": e.to_string() }));
    ToolReply { response, frame }
}

fn invalid(hands: &Hands, action: &str, e: impl Into<String>) -> ToolReply {
    reply(err_result(hands, action, "INVALID_ARGUMENTS", e, true, false), None)
}

fn stale(hands: &Hands, action: &str) -> ToolReply {
    reply(
        err_result(
            hands,
            action,
            "STALE_OBSERVATION",
            format!(
                "That observation_id is stale (current observation_id is {}). Do not retry the same ref with the new id; call observe_workspace again and use the fresh refs.",
                hands.observation_id()
            ),
            true,
            true,
        ),
        None,
    )
}

fn check_obs(hands: &Hands, action: &str, id: Option<u64>) -> Option<ToolReply> {
    // Accept the current counter or the last recorded view's id: an intervening non-structural
    // action (press Tab, scroll) bumps the counter without renumbering refs, and rejecting those
    // refs was the smoke test's stale-observation churn. A newer recorded view still stales old ids.
    id.filter(|id| *id != hands.observation_id() && *id != hands.view_id()).map(|_| stale(hands, action))
}

fn parse<T: for<'de> Deserialize<'de>>(args: &Value) -> Result<T, String> {
    serde_json::from_value(args.clone()).map_err(|e| e.to_string())
}

fn rate_code(text: &str) -> &'static str {
    let t = text.to_lowercase();
    if t == safety::STOPPED.to_lowercase() {
        "STOPPED"
    } else if t.contains("user declined") {
        "USER_DECLINED"
    } else if t.contains("unknown ref") || t.contains("is gone") || t.contains("not visible") || t.contains("no longer") || t.contains("not found") {
        "ELEMENT_NOT_FOUND"
    } else if t.contains("nothing changed") || t.contains("window looks the same") {
        "NOTHING_CHANGED"
    } else {
        "ACTION_FAILED"
    }
}

async fn run_cmd(hands: &mut Hands, tasks: &Arc<Mutex<TaskManager>>, action: &str, signature: &str, cmd: Cmd, target_id: Option<String>) -> ToolReply {
    {
        let mut t = tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(limit) = t.check_allowed(signature) {
            drop(t);
            let r = err_result(
                hands,
                action,
                limit.code(),
                limit.message(),
                limit == crate::task::TaskLimit::RepeatedAction,
                limit == crate::task::TaskLimit::RepeatedAction,
            );
            return reply(r, None);
        }
        t.note_tool(action);
    }
    let step = hands.run(signature, cmd).await;
    let Step::Did { ok, text } = step else {
        // Say/Ask/Done are not produced by interaction tools.
        let r = err_result(hands, action, "ACTION_FAILED", "The tool returned an unexpected communication result.", true, true);
        return reply(r, None);
    };
    let lower = text.to_lowercase();
    let declined = lower.contains("user declined");
    let stopped = text == safety::STOPPED;
    let nothing = lower.contains("nothing changed") || lower.contains("window looks the same");
    let unverified = lower.contains("not verified");
    let success = ok && !failed_text(&text) && !stopped && !declined;
    let changed = success && !nothing && !unverified;
    {
        let mut t = tasks.lock().unwrap_or_else(|e| e.into_inner());
        t.record_action(signature, signature, success, changed, &text);
    }
    let mut r = if success {
        // Attempted is not verified: key presses and drags can be sent yet change nothing the user
        // cares about (the fake Alt+Space+n minimize, the Paint drag that moved nothing). Only an
        // observed change counts as verified, and unverified results say so in words.
        // Press/drag effects are not measured by snapshot-text drift (a Paint drag "changed" the
        // UIA text by focus drift while moving nothing), so they are verified only when the
        // executor explicitly verified state (e.g. minimize). Other actions verify on change.
        let measured = lower.contains("(verified");
        let verified =
            changed && !unverified && !matches!(action, "hover_element" | "wait_for") && (!matches!(action, "press_keys" | "drag_element") || measured);
        let mut message = clip(&text, 1200);
        if !verified && matches!(action, "press_keys" | "drag_element" | "type_text" | "click_element") {
            message += " (Attempted, not verified: observe the result before telling the user it worked; if nothing visibly changed, say so honestly instead of claiming success.)";
        }
        let mut r = ok_result(hands, action, message);
        r.workspace_changed = changed;
        r.verified = verified;
        r.requires_new_observation = true;
        r
    } else if stopped {
        err_result(hands, action, "STOPPED", clip(&text, 600), false, false)
    } else if declined {
        err_result(hands, action, "USER_DECLINED", clip(&text, 600), false, false)
    } else {
        let code = rate_code(&text);
        let mut r = err_result(hands, action, code, clip(&text, 1200), true, true);
        r.workspace_changed = false;
        r
    };
    r.target_id = target_id;
    reply(r, None)
}

fn check_target_args(ref_: Option<usize>, x: Option<f64>, y: Option<f64>, action: &str) -> Result<Target, String> {
    match (ref_, x, y) {
        (Some(r), None, None) => Ok(Target::Ref(r)),
        (None, Some(x), Some(y)) if x.is_finite() && y.is_finite() => Ok(Target::Point(x, y)),
        (Some(_), _, _) => Err(format!("{action}: give either ref or x and y, not both.")),
        (None, Some(_), Some(_)) => Err(format!("{action}: x and y must be finite numbers.")),
        (None, Some(_), None) | (None, None, Some(_)) => Err(format!("{action}: give both x and y, or use ref.")),
        (None, None, None) => Err(format!("{action}: give ref or x and y.")),
    }
}

fn target_label(t: &Target) -> String {
    match t {
        Target::Ref(r) => format!("#{r}"),
        Target::Point(x, y) => format!("{x} {y}"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObserveArgs {
    include_screenshot: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectArgs {
    r#ref: usize,
    observation_id: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: String,
    max_results: Option<usize>,
    observation_id: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClickArgs {
    r#ref: Option<usize>,
    x: Option<f64>,
    y: Option<f64>,
    right: Option<bool>,
    double: Option<bool>,
    observation_id: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitArgs {
    ms: Option<i64>,
    text: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TypeArgs {
    r#ref: usize,
    text: String,
    append: Option<bool>,
    enter: Option<bool>,
    observation_id: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeysArgs {
    keys: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScrollArgs {
    direction: Option<String>,
    r#ref: Option<usize>,
    x: Option<f64>,
    y: Option<f64>,
    observation_id: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DragArgs {
    from_ref: Option<usize>,
    from_x: Option<f64>,
    from_y: Option<f64>,
    to_ref: Option<usize>,
    to_x: Option<f64>,
    to_y: Option<f64>,
    dx: Option<f64>,
    dy: Option<f64>,
    observation_id: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SelectArgs {
    r#ref: usize,
    values: Vec<String>,
    observation_id: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BrowserArgs {
    action: String,
    url: Option<String>,
    index: Option<usize>,
    accept: Option<bool>,
    text: Option<String>,
    r#ref: Option<usize>,
    file: Option<String>,
    what: Option<String>,
    target: Option<String>,
    name: Option<String>,
    copy: Option<bool>,
    profile: Option<String>,
    observation_id: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WindowArgs {
    action: String,
    target: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FilesArgs {
    action: String,
    r#ref: Option<usize>,
    file: Option<String>,
    target: Option<String>,
    name: Option<String>,
    copy: Option<bool>,
    observation_id: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    operation: String,
    observation_id: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProgressArgs {
    objective: Option<String>,
    status: Option<String>,
    note: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AnnotateArgs {
    action: String,
    r#ref: Option<usize>,
    x: Option<f64>,
    y: Option<f64>,
    x2: Option<f64>,
    y2: Option<f64>,
    text: Option<String>,
    color: Option<String>,
    seconds: Option<f64>,
    radius: Option<f64>,
    observation_id: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyArgs {
    claim: String,
    task: Option<String>,
    observation_id: Option<u64>,
}

/// Argument-shape validation only, run when a call is enqueued so a malformed call fails at once instead
/// of after queueing behind a long action. Semantic checks still happen in `execute`.
pub fn validate(name: &str, args: &Value) -> Result<(), String> {
    match name {
        "observe_workspace" | "observe_changes" => parse::<ObserveArgs>(args).map(|_| ()),
        "inspect_element" => parse::<InspectArgs>(args).map(|_| ()),
        "search_workspace" => parse::<SearchArgs>(args).map(|_| ()),
        "click_element" | "hover_element" => parse::<ClickArgs>(args).map(|_| ()),
        "wait_for" => parse::<WaitArgs>(args).map(|_| ()),
        "type_text" => parse::<TypeArgs>(args).map(|_| ()),
        "press_keys" => parse::<KeysArgs>(args).map(|_| ()),
        "scroll" => parse::<ScrollArgs>(args).map(|_| ()),
        "drag_element" => parse::<DragArgs>(args).map(|_| ()),
        "select_element" => parse::<SelectArgs>(args).map(|_| ()),
        "browser_action" => parse::<BrowserArgs>(args).map(|_| ()),
        "manage_window" => parse::<WindowArgs>(args).map(|_| ()),
        "manage_files" => parse::<FilesArgs>(args).map(|_| ()),
        "edit_document" => parse::<EditArgs>(args).map(|_| ()),
        "update_task_progress" => parse::<ProgressArgs>(args).map(|_| ()),
        "annotate" => parse::<AnnotateArgs>(args).map(|_| ()),
        "verify_action" => parse::<VerifyArgs>(args).map(|_| ()),
        _ => Ok(()),
    }
}

/// Snapshot reads (`inspect_element`, `search_workspace`, `get_task_status`) against the last published
/// view and task state, without locking the executor: they may run while computer work is in flight.
/// The view is the one current when the read starts; the scheduler orders a read queued after an action
/// behind that action, so batched reads still see post-action state.
pub fn execute_readonly(workspace: &Arc<Mutex<crate::workspace::WorkspaceContext>>, tasks: &Arc<Mutex<TaskManager>>, name: &str, args: Value) -> ToolReply {
    let (view, observation_id, view_id, mut result) = {
        let ws = workspace.lock().unwrap_or_else(|e| e.into_inner());
        (ws.view_full.clone(), ws.observation_id, ws.view_id, base_ws(&ws, name, true))
    };
    let stale = |result: &mut ToolResult| {
        result.success = false;
        result.error_code = Some("STALE_OBSERVATION".into());
        result.message = Some("That observation_id is stale after a workspace change. Call observe_workspace again before acting on refs.".into());
        result.recoverable = true;
        result.requires_new_observation = true;
    };
    match name {
        "inspect_element" => {
            let a: InspectArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => {
                    result.success = false;
                    result.error_code = Some("INVALID_ARGUMENTS".into());
                    result.message = Some(e);
                    result.recoverable = true;
                    return reply(result, None);
                }
            };
            if a.observation_id.is_some_and(|id| id != observation_id && id != view_id) {
                stale(&mut result);
                return reply(result, None);
            }
            let prefix = format!("[{}] ", a.r#ref);
            match view.lines().find(|l| l.trim_start().starts_with(&prefix)).map(|l| l.trim().to_string()) {
                Some(line) => {
                    result.result = Some(clip(&line, 600));
                    result.target_id = Some(format!("element_{}", a.r#ref));
                    result.data = Some(json!({ "ref": a.r#ref, "line": line, "observation_id": observation_id }));
                }
                None => {
                    result.success = false;
                    result.error_code = Some("ELEMENT_NOT_FOUND".into());
                    result.message = Some(format!("Ref #{} is not in the current observation. Call observe_workspace again.", a.r#ref));
                    result.recoverable = true;
                    result.requires_new_observation = true;
                }
            }
            reply(result, None)
        }
        "search_workspace" => {
            let a: SearchArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => {
                    result.success = false;
                    result.error_code = Some("INVALID_ARGUMENTS".into());
                    result.message = Some(e);
                    result.recoverable = true;
                    return reply(result, None);
                }
            };
            if a.observation_id.is_some_and(|id| id != observation_id && id != view_id) {
                stale(&mut result);
                return reply(result, None);
            }
            if view.is_empty() {
                result.success = false;
                result.error_code = Some("NO_OBSERVATION".into());
                result.message = Some("No observation yet. Call observe_workspace first.".into());
                result.recoverable = true;
                result.requires_new_observation = true;
                return reply(result, None);
            }
            let q = a.query.trim().to_lowercase();
            let matches: Vec<String> = if q.is_empty() {
                vec![]
            } else {
                view.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty() && l.to_lowercase().contains(&q))
                    .take(a.max_results.unwrap_or(12).clamp(1, 40))
                    .map(|l| crate::memory::clip_chars(l, 200))
                    .collect()
            };
            result.result = Some(if matches.is_empty() {
                format!("No matching lines for \"{}\" in the latest view.", clip(a.query.trim(), 80))
            } else {
                format!("{} matching line(s).", matches.len())
            });
            result.data = Some(json!({ "query": a.query, "matches": matches, "observation_id": observation_id }));
            reply(result, None)
        }
        _ => {
            // get_task_status
            result.result = Some("Task status read.".into());
            result.data = Some(tasks.lock().unwrap_or_else(|e| e.into_inner()).status_json());
            result.observation_available = false;
            reply(result, None)
        }
    }
}

/// Executes one structured tool against the real runtime. `tools` sees all non-model tools; memory, math,
/// confirm and the legacy `act` fallback are handled by the Live session.
pub async fn execute(hands: &mut Hands, tasks: &Arc<Mutex<TaskManager>>, abort: &Arc<Abort>, name: &str, args: Value) -> ToolReply {
    let task_id = tasks.lock().unwrap_or_else(|e| e.into_inner()).current_id();
    if let Some(id) = task_id {
        hands.ensure_task(id);
    }
    match name {
        "observe_workspace" => {
            let a: ObserveArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            let include = a.include_screenshot.unwrap_or(true);
            let view = hands.observe().await;
            let snap = hands.workspace_json();
            let id = hands.observation_id();
            let key = snap["workspace_key"].as_str().unwrap_or("").to_string();
            let summary = format!("{} {}", snap["application"].as_str().unwrap_or("workspace"), snap["document"]["title"].as_str().unwrap_or(""));
            tasks.lock().unwrap_or_else(|e| e.into_inner()).note_observation(&key, &summary);
            let mut r = ok_result(
                hands,
                name,
                format!(
                    "Observed {} ({}).",
                    snap["workspace"].as_str().unwrap_or("workspace"),
                    if view.frame.is_some() { "screenshot available" } else { "text only" }
                ),
            );
            r.observation_available = true;
            r.requires_new_observation = false;
            r.data = Some(json!({
                "observation_id": id,
                "observation": snap,
                "view_text": clip(&view.text, 6000),
                "screenshot_available": view.frame.is_some(),
            }));
            reply(r, if include { view.frame } else { None })
        }
        "observe_changes" => {
            let a: ObserveArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            let view = hands.observe().await;
            let snap = hands.workspace_json();
            let change = snap["last_change"].as_str().unwrap_or("").to_string();
            let key = snap["workspace_key"].as_str().unwrap_or("").to_string();
            tasks.lock().unwrap_or_else(|e| e.into_inner()).note_observation(&key, snap["document"]["title"].as_str().unwrap_or("view"));
            let msg = if change.is_empty() { "No meaningful change since the previous view.".to_string() } else { clip(&change, 1200) };
            let mut r = ok_result(hands, name, msg);
            r.workspace_changed = !change.is_empty();
            r.observation_available = true;
            r.data = Some(json!({
                "observation_id": hands.observation_id(),
                "observation": snap,
                "changed": !change.is_empty(),
                "view_text": clip(&view.text, 6000),
                "screenshot_available": view.frame.is_some(),
            }));
            let include = a.include_screenshot.unwrap_or(false);
            reply(r, if include { view.frame } else { None })
        }
        "inspect_element" => {
            let a: InspectArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            if let Some(r) = check_obs(hands, name, a.observation_id) {
                return r;
            }
            match hands.inspect_ref(a.r#ref) {
                Some(line) => {
                    let mut r = ok_result(hands, name, clip(&line, 600));
                    r.target_id = Some(format!("element_{}", a.r#ref));
                    r.data = Some(json!({ "ref": a.r#ref, "line": line, "observation_id": hands.observation_id() }));
                    reply(r, None)
                }
                None => reply(
                    err_result(
                        hands,
                        name,
                        "ELEMENT_NOT_FOUND",
                        format!("Ref #{} is not in the current observation. Call observe_workspace again.", a.r#ref),
                        true,
                        true,
                    ),
                    None,
                ),
            }
        }
        "search_workspace" => {
            let a: SearchArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            if let Some(r) = check_obs(hands, name, a.observation_id) {
                return r;
            }
            if !hands.has_view() {
                return reply(err_result(hands, name, "NO_OBSERVATION", "No observation yet. Call observe_workspace first.", true, true), None);
            }
            let matches = hands.search_view(&a.query, a.max_results.unwrap_or(12).min(40));
            let msg = if matches.is_empty() {
                format!("No matching lines for \"{}\" in the latest view.", clip(a.query.trim(), 80))
            } else {
                format!("{} matching line(s).", matches.len())
            };
            let mut r = ok_result(hands, name, msg);
            r.data = Some(json!({ "query": a.query, "matches": matches, "observation_id": hands.observation_id() }));
            reply(r, None)
        }
        "click_element" => {
            let a: ClickArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            if let Some(r) = check_obs(hands, name, a.observation_id) {
                return r;
            }
            let target = match check_target_args(a.r#ref, a.x, a.y, name) {
                Ok(t) => t,
                Err(e) => return invalid(hands, name, e),
            };
            let (right, double) = (a.right.unwrap_or(false), a.double.unwrap_or(false));
            let sig = format!("click {}{}{}", target_label(&target), if right { " right" } else { "" }, if double { " double" } else { "" });
            let target_id = target_id(&target);
            run_cmd(hands, tasks, name, &sig, Cmd::Click { target, right, double }, target_id).await
        }
        "hover_element" => {
            let a: ClickArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            if let Some(r) = check_obs(hands, name, a.observation_id) {
                return r;
            }
            let target = match check_target_args(a.r#ref, a.x, a.y, name) {
                Ok(t) => t,
                Err(e) => return invalid(hands, name, e),
            };
            let sig = format!("hover {}", target_label(&target));
            let target_id = target_id(&target);
            run_cmd(hands, tasks, name, &sig, Cmd::Hover(target), target_id).await
        }
        "wait_for" => {
            let a: WaitArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            let (ms, text) = (a.ms.map(|m| m.clamp(0, 10_000) as u64), a.text.filter(|s| !s.trim().is_empty()));
            if ms.is_none() && text.is_none() {
                return invalid(hands, name, "Give ms or text to wait for.");
            }
            let sig = format!("wait {}", text.as_deref().unwrap_or("ms"));
            run_cmd(hands, tasks, name, &sig, Cmd::Wait { ms, text }, None).await
        }
        "type_text" => {
            let a: TypeArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            if let Some(r) = check_obs(hands, name, a.observation_id) {
                return r;
            }
            if a.text.chars().count() > 2000 {
                return invalid(hands, name, "Text longer than 2000 characters; split it.");
            }
            let sig =
                format!("type #{} {} {}", a.r#ref, serde_json::to_string(&a.text).unwrap_or_default(), if a.enter.unwrap_or(false) { "enter" } else { "text" });
            let cmd = Cmd::Type { r: a.r#ref, text: a.text, append: a.append.unwrap_or(false), enter: a.enter.unwrap_or(false) };
            run_cmd(hands, tasks, name, &sig, cmd, Some(format!("element_{}", a.r#ref))).await
        }
        "press_keys" => {
            let a: KeysArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            let keys = a.keys.trim();
            if keys.is_empty() {
                return invalid(hands, name, "keys is empty.");
            }
            let sig = format!("press {keys}");
            run_cmd(hands, tasks, name, &sig, Cmd::Press(keys.to_string()), None).await
        }
        "scroll" => {
            let a: ScrollArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            if let Some(r) = check_obs(hands, name, a.observation_id) {
                return r;
            }
            let up = match a.direction.as_deref().map(|d| d.to_lowercase()).as_deref() {
                Some("up") => Some(true),
                Some("down") => Some(false),
                Some(other) => return invalid(hands, name, format!("direction must be up or down, got \"{other}\".")),
                None => None,
            };
            let target = if a.r#ref.is_some() || a.x.is_some() || a.y.is_some() {
                match check_target_args(a.r#ref, a.x, a.y, name) {
                    Ok(t) => Some(t),
                    Err(e) => return invalid(hands, name, e),
                }
            } else {
                None
            };
            if target.is_none() && up.is_none() {
                return invalid(hands, name, "Give direction up/down, or a ref to scroll into view.");
            }
            let sig = format!(
                "scroll {}{}",
                target.as_ref().map(target_label).unwrap_or_else(|| "page".into()),
                match up {
                    Some(true) => " up",
                    Some(false) => " down",
                    None => "",
                }
            );
            run_cmd(hands, tasks, name, &sig, Cmd::Scroll { target, up }, None).await
        }
        "drag_element" => {
            let a: DragArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            if let Some(r) = check_obs(hands, name, a.observation_id) {
                return r;
            }
            let from = match check_target_args(a.from_ref, a.from_x, a.from_y, "drag_element start") {
                Ok(t) => t,
                Err(e) => return invalid(hands, name, e),
            };
            if let (Some(dx), Some(dy)) = (a.dx, a.dy) {
                if !dx.is_finite() || !dy.is_finite() {
                    return invalid(hands, name, "dx/dy must be finite numbers.");
                }
                if a.to_ref.is_some() || a.to_x.is_some() || a.to_y.is_some() {
                    return invalid(hands, name, "Give either a destination or dx/dy, not both.");
                }
                return match from {
                    Target::Ref(r) => {
                        let sig = format!("drag #{r} by {dx} {dy}");
                        run_cmd(hands, tasks, name, &sig, Cmd::DragBy { from: r, dx, dy }, Some(format!("element_{r}"))).await
                    }
                    Target::Point(x, y) => {
                        let to = Target::Point(x + dx, y + dy);
                        let sig = format!("drag {x} {y} {} {dx} {dy}", target_label(&to));
                        run_cmd(hands, tasks, name, &sig, Cmd::Drag { from, to }, None).await
                    }
                };
            }
            let to = match check_target_args(a.to_ref, a.to_x, a.to_y, "drag_element end") {
                Ok(t) => t,
                Err(e) => return invalid(hands, name, e),
            };
            let sig = format!("drag {} {}", target_label(&from), target_label(&to));
            run_cmd(hands, tasks, name, &sig, Cmd::Drag { from, to }, None).await
        }
        "select_element" => {
            let a: SelectArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            if let Some(r) = check_obs(hands, name, a.observation_id) {
                return r;
            }
            if a.values.is_empty() {
                return invalid(hands, name, "Give at least one option value.");
            }
            let sig = format!("select #{} {}", a.r#ref, serde_json::to_string(&a.values).unwrap_or_default());
            run_cmd(hands, tasks, name, &sig, Cmd::Select { r: a.r#ref, values: a.values }, Some(format!("element_{}", a.r#ref))).await
        }
        "browser_action" => {
            let a: BrowserArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            if let Some(r) = check_obs(hands, name, a.observation_id) {
                return r;
            }
            let act = a.action.to_lowercase();
            let (cmd, sig): (Cmd, String) = match act.as_str() {
                "navigate" => {
                    let Some(url) = a.url.filter(|u| !u.trim().is_empty()) else { return invalid(hands, name, "navigate needs url.") };
                    (Cmd::Navigate(url.clone()), format!("navigate {}", serde_json::to_string(&url).unwrap_or_default()))
                }
                "back" => (Cmd::Back, "back".into()),
                "tabs" => (Cmd::Tabs, "tabs".into()),
                "tab" => {
                    let Some(i) = a.index else { return invalid(hands, name, "tab needs index.") };
                    (Cmd::Tab(i), format!("tab {i}"))
                }
                "new_tab" => {
                    let Some(url) = a.url.filter(|u| !u.trim().is_empty()) else { return invalid(hands, name, "new_tab needs url.") };
                    (Cmd::NewTab(url.clone()), format!("newtab {}", serde_json::to_string(&url).unwrap_or_default()))
                }
                "close_tab" => {
                    let Some(i) = a.index else { return invalid(hands, name, "close_tab needs index.") };
                    (Cmd::CloseTab(i), format!("closetab {i}"))
                }
                "dialog" => {
                    let Some(accept) = a.accept else { return invalid(hands, name, "dialog needs accept true/false.") };
                    let text = a.text.filter(|t| !t.trim().is_empty());
                    let sig = format!(
                        "dialog {} {}",
                        if accept { "accept" } else { "dismiss" },
                        text.as_ref().map(|t| serde_json::to_string(t).unwrap_or_default()).unwrap_or_default()
                    );
                    (Cmd::Dialog { accept, text }, sig)
                }
                "read" => (Cmd::Read, "read".into()),
                "upload" => {
                    let (Some(r), Some(file)) = (a.r#ref, a.file.filter(|f| !f.trim().is_empty())) else {
                        return invalid(hands, name, "upload needs ref and file.");
                    };
                    (Cmd::Upload { r, file: file.clone() }, format!("upload #{r} {}", serde_json::to_string(&file).unwrap_or_default()))
                }
                "paste" => {
                    let Some(r) = a.r#ref else { return invalid(hands, name, "paste needs ref.") };
                    let file = a.file.filter(|f| !f.trim().is_empty());
                    let sig = format!("paste #{r}{}", file.as_ref().map(|f| format!(" {}", serde_json::to_string(f).unwrap_or_default())).unwrap_or_default());
                    (Cmd::Paste { r, file }, sig)
                }
                "screenshot" => {
                    let what = a.what.as_deref().unwrap_or("page").to_lowercase();
                    let shot = match what.as_str() {
                        "page" => Shot::Page,
                        "full_page" | "fullpage" => Shot::FullPage,
                        "element" => match a.r#ref {
                            Some(r) => Shot::Element(r),
                            None => return invalid(hands, name, "screenshot element needs ref."),
                        },
                        "desktop" | "screen" => Shot::Desktop,
                        "window" => match a.target.filter(|t| !t.trim().is_empty()) {
                            Some(t) => Shot::Window(t),
                            None => return invalid(hands, name, "screenshot window needs target."),
                        },
                        other => return invalid(hands, name, format!("Unknown screenshot target \"{other}\".")),
                    };
                    let sig = format!(
                        "screenshot {what}{}{}",
                        if a.copy.unwrap_or(false) { " copy" } else { "" },
                        a.name.as_ref().map(|n| format!(" name \"{n}\"")).unwrap_or_default()
                    );
                    (Cmd::Screenshot { what: shot, copy: a.copy.unwrap_or(false), name: a.name }, sig)
                }
                "browser" => {
                    let profile = a.profile.filter(|p| !p.trim().is_empty());
                    (Cmd::Browser(profile.clone()), format!("browser {}", profile.as_deref().map(|p| format!("\"{p}\"")).unwrap_or_default()))
                }
                other => return invalid(hands, name, format!("Unknown browser_action \"{other}\".")),
            };
            run_cmd(hands, tasks, name, &sig, cmd, append_target(&sig)).await
        }
        "manage_window" => {
            let a: WindowArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            let target = a.target.trim().trim_matches(['"', '\'']).trim();
            if target.is_empty() {
                return invalid(hands, name, "target is required.");
            }
            let (cmd, sig) = match a.action.to_lowercase().as_str() {
                "open" => (Cmd::Open(target.to_string()), format!("open {}", serde_json::to_string(target).unwrap_or_default())),
                "focus" => (Cmd::Focus(target.to_string()), format!("focus {}", serde_json::to_string(target).unwrap_or_default())),
                "minimize" | "minimise" => (Cmd::Minimize(target.to_string()), format!("minimize {}", serde_json::to_string(target).unwrap_or_default())),
                "maximize" | "maximise" => (Cmd::Maximize(target.to_string()), format!("maximize {}", serde_json::to_string(target).unwrap_or_default())),
                "close" => (Cmd::Close(target.to_string()), format!("close {}", serde_json::to_string(target).unwrap_or_default())),
                other => return invalid(hands, name, format!("Unknown window action \"{other}\".")),
            };
            run_cmd(hands, tasks, name, &sig, cmd, Some(target.to_string())).await
        }
        "manage_files" => {
            let a: FilesArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            if let Some(r) = check_obs(hands, name, a.observation_id) {
                return r;
            }
            let act = a.action.to_lowercase();
            let (cmd, sig) = match act.as_str() {
                "list_saved" => (Cmd::Saved, "saved".into()),
                "upload" => {
                    let (Some(r), Some(file)) = (a.r#ref, a.file.filter(|f| !f.trim().is_empty())) else {
                        return invalid(hands, name, "upload needs ref and file.");
                    };
                    (Cmd::Upload { r, file: file.clone() }, format!("upload #{r} {}", serde_json::to_string(&file).unwrap_or_default()))
                }
                "paste" => {
                    let Some(r) = a.r#ref else { return invalid(hands, name, "paste needs ref.") };
                    let file = a.file.filter(|f| !f.trim().is_empty());
                    let sig = format!("paste #{r}{}", file.as_ref().map(|f| format!(" {}", serde_json::to_string(f).unwrap_or_default())).unwrap_or_default());
                    (Cmd::Paste { r, file }, sig)
                }
                "screenshot_desktop" => (
                    Cmd::Screenshot { what: Shot::Desktop, copy: a.copy.unwrap_or(false), name: a.name },
                    format!("screenshot desktop{}", if a.copy.unwrap_or(false) { " copy" } else { "" }),
                ),
                "screenshot_window" => {
                    let Some(target) = a.target.filter(|t| !t.trim().is_empty()) else {
                        return invalid(hands, name, "screenshot_window needs target.");
                    };
                    (Cmd::Screenshot { what: Shot::Window(target), copy: a.copy.unwrap_or(false), name: a.name }, "screenshot window".into())
                }
                other => return invalid(hands, name, format!("Unknown file action \"{other}\".")),
            };
            run_cmd(hands, tasks, name, &sig, cmd, None).await
        }
        "edit_document" => {
            let a: EditArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            if let Some(r) = check_obs(hands, name, a.observation_id) {
                return r;
            }
            let key = match a.operation.to_lowercase().as_str() {
                "undo" => "Control+Z",
                "redo" => "Control+Y",
                "select_all" => "Control+A",
                "delete_selection" => "Delete",
                "save" => "Control+S",
                other => return invalid(hands, name, format!("Unknown edit operation \"{other}\".")),
            };
            if key == "Delete" && matches!(hands.focus(), crate::hands::Focus::Web) {
                // Web key presses do not gate Delete themselves; apply the same deterministic context policy.
                let (editor, sensitive, application) = {
                    let ws = hands.workspace.lock().unwrap_or_else(|e| e.into_inner());
                    (ws.editable(), ws.sensitive, ws.application().unwrap_or_default())
                };
                let ctx = safety::ActionContext {
                    action: "Delete selected content".into(),
                    editor,
                    sensitive,
                    permanent: false,
                    external: false,
                    target_clear: editor,
                };
                if safety::classify(&ctx) != safety::RiskCategory::Automatic {
                    let scope = hands.scope_now().await;
                    let place = safety::place(&scope, &application);
                    if let Some(declined) = hands.gate.gate(&ctx.action, &scope, &place).await {
                        return reply(err_result(hands, name, "USER_DECLINED", clip(&declined, 600), false, false), None);
                    }
                }
            }
            let sig = format!("edit_document {}", a.operation);
            run_cmd(hands, tasks, name, &sig, Cmd::Press(key.to_string()), None).await
        }
        "undo_action" => run_cmd(hands, tasks, name, "undo_action", Cmd::Press("Control+Z".into()), None).await,
        "get_task_status" => {
            let status = tasks.lock().unwrap_or_else(|e| e.into_inner()).status_json();
            let mut r = ok_result(hands, name, "Task status read.");
            r.data = Some(status);
            r.observation_available = false;
            reply(r, None)
        }
        "update_task_progress" => {
            let a: ProgressArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            if a.objective.is_none() && a.status.is_none() && a.note.is_none() {
                return invalid(hands, name, "Give objective, status or note.");
            }
            let mut t = tasks.lock().unwrap_or_else(|e| e.into_inner());
            match t.update_progress(a.objective.as_deref(), a.status.as_deref(), a.note.as_deref()) {
                Ok(()) => {
                    let status = t.status_json();
                    drop(t);
                    let mut r = ok_result(hands, name, "Task progress updated.");
                    r.data = Some(status);
                    r.observation_available = false;
                    reply(r, None)
                }
                Err(e) => {
                    drop(t);
                    let needs_evidence = e.to_lowercase().contains("fresh evidence");
                    let mut r = err_result(hands, name, if needs_evidence { "VERIFICATION_REQUIRED" } else { "TASK_UPDATE_REJECTED" }, e, true, needs_evidence);
                    r.observation_available = false;
                    reply(r, None)
                }
            }
        }
        "cancel_task" => {
            tasks.lock().unwrap_or_else(|e| e.into_inner()).cancel();
            abort.abort();
            let mut r = ok_result(hands, name, "Task cancelled.");
            r.observation_available = false;
            reply(r, None)
        }
        "annotate" => {
            let a: AnnotateArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            if let Some(r) = check_obs(hands, name, a.observation_id) {
                return r;
            }
            if a.action == "clear" {
                crate::overlay::clear();
                return reply(ok_result(hands, name, "Cleared the on-screen drawings."), None);
            }
            if !hands.cfg.lock().map(|c| c.annotations).unwrap_or(true) {
                return reply(err_result(hands, name, "ANNOTATIONS_OFF", "On-screen drawings are turned off in Settings.", false, false), None);
            }
            if abort.stopped() {
                return reply(err_result(hands, name, "STOPPED", safety::STOPPED, false, false), None);
            }
            // Drawing never clicks or types, so no safety gate: it only needs a resolvable target.
            let (centre, rect) = match hands.annotate_target(a.r#ref, a.x, a.y).await {
                Ok(v) => v,
                Err(e) => return reply(err_result(hands, name, "ELEMENT_NOT_FOUND", clip(&e, 600), true, true), None),
            };
            let second = match (a.x2, a.y2) {
                (Some(x2), Some(y2)) => match hands.annotate_point(x2, y2).await {
                    Ok(p) => Some(p),
                    Err(e) => return reply(err_result(hands, name, "INVALID_ARGUMENTS", clip(&e, 600), true, true), None),
                },
                (None, None) => None,
                _ => return invalid(hands, name, "Give both x2 and y2, or neither."),
            };
            let color = crate::overlay::Color::parse(a.color.as_deref());
            let seconds = a.seconds.unwrap_or(6.0) as f32;
            let c = (centre.0 as f32, centre.1 as f32);
            let shape = match a.action.as_str() {
                "circle" => {
                    let radius = match (a.radius, rect) {
                        (Some(r), _) => {
                            // Grid units to screen pixels, roughly: 1000 grid units span the screenshot's long side.
                            let px = (r.clamp(8.0, 400.0) * 1.6) as f32;
                            (px, px)
                        }
                        (None, Some(r)) => ((r.2 as f32 / 2.0 + 14.0).max(30.0), (r.3 as f32 / 2.0 + 14.0).max(24.0)),
                        (None, None) => (72.0, 56.0),
                    };
                    crate::overlay::Shape::Circle { centre: c, radius }
                }
                "arrow" => {
                    let from = second.map(|p| (p.0 as f32, p.1 as f32)).unwrap_or((c.0 - 150.0, c.1 - 110.0));
                    crate::overlay::Shape::Arrow { from, to: c }
                }
                "highlight" => {
                    let rect = match (rect, second) {
                        (Some(r), _) => (r.0 as f32 - 6.0, r.1 as f32 - 6.0, r.2 as f32 + 12.0, r.3 as f32 + 12.0),
                        (None, Some(p)) => {
                            let (x2, y2) = (p.0 as f32, p.1 as f32);
                            (c.0.min(x2), c.1.min(y2), (c.0 - x2).abs().max(8.0), (c.1 - y2).abs().max(8.0))
                        }
                        (None, None) => (c.0 - 80.0, c.1 - 28.0, 160.0, 56.0),
                    };
                    crate::overlay::Shape::Highlight { rect }
                }
                "label" => {
                    let text = a.text.as_deref().map(str::trim).filter(|t| !t.is_empty());
                    let Some(text) = text else {
                        return invalid(hands, name, "label needs short text.");
                    };
                    crate::overlay::Shape::Label { at: c, text: clip(text, 90) }
                }
                other => return invalid(hands, name, format!("Unknown annotate action {other}.")),
            };
            crate::overlay::annotate(shape, color, seconds);
            // Guide mode feels human when Ottoman's own pointer glides to what it is showing.
            crate::pointer::glide(centre.0, centre.1);
            tasks.lock().unwrap_or_else(|e| e.into_inner()).note_tool(name);
            let mut r = ok_result(
                hands,
                name,
                format!("Drew a {} on screen at {},{} for {:.0}s. It does not click anything.", a.action, centre.0, centre.1, seconds.clamp(1.0, 30.0)),
            );
            r.data = Some(json!({ "annotations_live": crate::overlay::live_count() }));
            reply(r, None)
        }
        "verify_action" => {
            let a: VerifyArgs = match parse(&args) {
                Ok(a) => a,
                Err(e) => return invalid(hands, name, e),
            };
            if let Some(r) = check_obs(hands, name, a.observation_id) {
                return r;
            }
            if a.claim.trim().is_empty() {
                return invalid(hands, name, "claim is required.");
            }
            let (task, steps) = {
                let t = tasks.lock().unwrap_or_else(|e| e.into_inner());
                (a.task.clone().unwrap_or_else(|| t.task_text()), t.recent_steps(12))
            };
            let gate_abort = hands.abort.clone();
            let view = match gate_abort.guard(async { Ok::<_, String>(hands.observe().await) }).await {
                Ok(v) => v,
                Err(e) => {
                    return reply(
                        err_result(hands, name, if e == safety::STOPPED { "STOPPED" } else { "OBSERVE_FAILED" }, clip(&e, 500), false, e != safety::STOPPED),
                        None,
                    );
                }
            };
            let frame = match view.frame.clone() {
                Some(f) => Some(f),
                None if !abort.stopped() => abort.guard(async { Ok::<_, String>(hands.capture_frame().await) }).await.unwrap_or(None),
                None => None,
            };
            let obs_id = hands.observation_id();
            let snap = hands.workspace_json();
            let decider: Option<Decider> = hands.gate.vision.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let data = json!({
                "observation_id": obs_id,
                "observation": snap,
                "view_text": clip(&view.text, 4000),
                "screenshot_available": frame.is_some(),
            });
            let Some(d) = decider else {
                let mut r = err_result(
                    hands,
                    name,
                    "VERIFICATION_UNAVAILABLE",
                    "Independent verification is unavailable (the Decision Model is not enabled or configured). Use the fresh observation and do not claim the outcome is verified.",
                    true,
                    false,
                );
                r.data = Some(data);
                return reply(r, frame);
            };
            let verify_frame = frame.clone();
            let result = abort.guard(async move { d.verified(&task, &a.claim, &steps, &view.text, verify_frame.as_deref()).await }).await;
            match result {
                Ok(p) if p >= 0.5 => {
                    tasks.lock().unwrap_or_else(|e| e.into_inner()).mark_verified(true);
                    let mut r = ok_result(hands, name, format!("Verified against a fresh view (p={p:.2})."));
                    r.verified = true;
                    r.workspace_changed = true;
                    r.data = Some(data);
                    reply(r, frame)
                }
                Ok(p) => {
                    tasks.lock().unwrap_or_else(|e| e.into_inner()).mark_verified(false);
                    let mut r = err_result(
                        hands,
                        name,
                        "NOT_VERIFIED",
                        format!("The fresh view does not clearly prove the claim (p={p:.2}). Look again and fix what is missing, or ask the user."),
                        true,
                        true,
                    );
                    r.data = Some(data);
                    reply(r, frame)
                }
                Err(e) => {
                    let mut r = err_result(hands, name, "VERIFICATION_FAILED", format!("Could not verify the outcome ({e})."), true, false);
                    r.data = Some(data);
                    reply(r, frame)
                }
            }
        }
        other => reply(err_result(hands, other, "UNKNOWN_TOOL", format!("Unknown tool {other}"), false, false), None),
    }
}

fn target_id(t: &Target) -> Option<String> {
    match t {
        Target::Ref(r) => Some(format!("element_{r}")),
        Target::Point(x, y) => Some(format!("point_{x}_{y}")),
    }
}

fn append_target(sig: &str) -> Option<String> {
    sig.split_whitespace().find(|w| w.starts_with('#')).map(|w| format!("element_{}", w.trim_start_matches('#')))
}

/// Used by tests for the same config type as the runtime.
#[cfg(test)]
fn test_config() -> crate::config::Config {
    crate::config::Config::default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cdp::mock,
        safety::{Approvals, Gate},
    };

    async fn hands() -> (Hands, Arc<Mutex<TaskManager>>, Arc<Abort>) {
        let (url, _push) = mock::serve(mock::one_tab(|_, _| None)).await;
        std::mem::forget(_push);
        let (ui, rx) = crate::Ui::channel();
        std::mem::forget(rx);
        let abort = Arc::new(Abort::default());
        let gate = Arc::new(Gate::new(Arc::new(Approvals::new(ui, abort.clone()))));
        let cfg = Arc::new(Mutex::new(test_config()));
        let h = Hands::new(cfg, gate, abort.clone(), Arc::default()).with_cdp(url);
        let tasks = Arc::new(Mutex::new(TaskManager::default()));
        tasks.lock().unwrap().begin("test task", false);
        (h, tasks, abort)
    }

    #[test]
    fn declarations_cover_structured_tools_and_async_contract() {
        let d = declarations();
        let tools = d.as_array().unwrap();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        for want in [
            "observe_workspace",
            "inspect_element",
            "search_workspace",
            "observe_changes",
            "click_element",
            "type_text",
            "press_keys",
            "scroll",
            "drag_element",
            "select_element",
            "browser_action",
            "manage_window",
            "manage_files",
            "edit_document",
            "undo_action",
            "get_task_status",
            "update_task_progress",
            "cancel_task",
            "verify_action",
            "annotate",
            "remember",
            "forget_memory",
            "confirm_action",
            "calculate",
            "stop_task",
            "hover_element",
            "wait_for",
        ] {
            assert!(names.contains(&want), "missing {want}: {names:?}");
        }
        assert!(tools.iter().all(|t| t["behavior"] == "NON_BLOCKING"));
        assert_eq!(tools[0]["name"], "observe_workspace");
        assert!(!names.contains(&"act"), "legacy act must be gone: {names:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invalid_arguments_are_structured_errors() {
        let (mut h, tasks, abort) = hands().await;
        let r = execute(&mut h, &tasks, &abort, "click_element", json!({ "x": 10 })).await;
        assert_eq!(r.response["success"], false);
        assert_eq!(r.response["error_code"], "INVALID_ARGUMENTS");
        let r = execute(&mut h, &tasks, &abort, "type_text", json!({ "ref": 1, "text": "hi", "bogus": 1 })).await;
        assert_eq!(r.response["error_code"], "INVALID_ARGUMENTS");
        let r = execute(&mut h, &tasks, &abort, "scroll", json!({})).await;
        assert_eq!(r.response["error_code"], "INVALID_ARGUMENTS");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stale_observation_refs_are_refused() {
        let (mut h, tasks, abort) = hands().await;
        let old = {
            let mut ws = h.workspace.lock().unwrap();
            let old = ws.record_view("view", None);
            // A newer view supersedes the old one; refs from the old id are stale.
            // (Invalidation alone no longer stales refs, so batched actions keep working.)
            ws.record_view("newer view", None);
            old
        };
        let r = execute(&mut h, &tasks, &abort, "inspect_element", json!({ "ref": 1, "observation_id": old })).await;
        assert_eq!(r.response["error_code"], "STALE_OBSERVATION");
        assert_eq!(r.response["requires_new_observation"], true);
    }

    #[test]
    fn validate_catches_malformed_arguments_at_enqueue() {
        assert!(validate("click_element", &json!({ "ref": 3 })).is_ok());
        assert!(validate("click_element", &json!({ "ref": "three" })).is_err());
        assert!(validate("type_text", &json!({ "ref": 1 })).is_err());
        assert!(validate("calculate", &json!({ "expression": "1+1" })).is_ok());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn readonly_tools_read_the_published_view() {
        let (h, tasks, _abort) = hands().await;
        let id = h.workspace.lock().unwrap().record_view("Header\n[7] button \"Save\"\nFooter", None);
        let r = execute_readonly(&h.workspace, &tasks, "inspect_element", json!({ "ref": 7, "observation_id": id }));
        assert_eq!(r.response["success"], true, "{}", r.response);
        assert!(r.response["result"].as_str().unwrap().contains("Save"));
        let r = execute_readonly(&h.workspace, &tasks, "search_workspace", json!({ "query": "save" }));
        assert_eq!(r.response["data"]["matches"].as_array().unwrap().len(), 1);
        let r = execute_readonly(&h.workspace, &tasks, "inspect_element", json!({ "ref": 7, "observation_id": id + 99 }));
        assert_eq!(r.response["error_code"], "STALE_OBSERVATION");
        let r = execute_readonly(&h.workspace, &tasks, "get_task_status", json!({}));
        assert_eq!(r.response["data"]["task"], "test task");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_tools_report_and_require_evidence() {
        let (mut h, tasks, abort) = hands().await;
        let r = execute(&mut h, &tasks, &abort, "get_task_status", json!({})).await;
        assert_eq!(r.response["success"], true);
        assert_eq!(r.response["data"]["task"], "test task");
        let r = execute(&mut h, &tasks, &abort, "update_task_progress", json!({ "status": "completed" })).await;
        assert_eq!(r.response["success"], false);
        assert_eq!(r.response["error_code"], "VERIFICATION_REQUIRED");
        let r = execute(&mut h, &tasks, &abort, "update_task_progress", json!({ "status": "observing", "note": "looking" })).await;
        assert_eq!(r.response["success"], true);
        let r = execute(&mut h, &tasks, &abort, "cancel_task", json!({})).await;
        assert_eq!(r.response["success"], true);
        assert!(abort.stopped());
    }
}
