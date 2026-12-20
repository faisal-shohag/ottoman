<p align="center">
  <img src="assets/logo.svg" alt="Ottoman logo" width="140" />
</p>

<h1 align="center">Ottoman</h1>

<p align="center">
  <strong>Your voice companion for Windows.</strong><br />
  Talk to Ottoman and it browses, fills forms, shops and takes screenshots in your own Chrome, and drives your desktop apps.
</p>

<p align="center">
  <img alt="Windows" src="https://img.shields.io/badge/platform-Windows-0f766e" />
  <img alt="Rust" src="https://img.shields.io/badge/Rust-2024-10b981" />
  <img alt="Gemini Live" src="https://img.shields.io/badge/Gemini-Live-5eead4" />
</p>

---

## ✨ What it does

- **Talk or type from anywhere.** Press **Ctrl+Shift+Space** to start or stop talking, or **Ctrl+Shift+T** (or double-click the orb) to type instead — same conversation, and typing can redirect a running task just like speech. The dark-glass orb shows what Ottoman is doing (Thinking, Working, Waiting, Verifying, Paused by you) in a status pill, with a glass panel listing the steps done and the current step, and a segmented speed switch (Deliberate/Balanced/Fast). Ottoman lives in the tray, with no window to manage.
- **Works in your own Chrome.** Ottoman drives the Chrome you already use, with your logins, over the Chrome DevTools Protocol. It opens its own tabs and leaves yours alone unless you ask.
- **Beyond the browser.** Ottoman opens Start menu apps and reads their controls through UI Automation, so it can click, type and use shortcuts in Calculator, Notepad, Settings, Office and most other apps. It uses your real mouse and keyboard only after you say yes once, and it pauses whenever you touch them.
- **Asks before anything irreversible.** Paying, ordering, posting, sending, deleting and subscribing all wait for your OK. Say "yes", or click **Approve** on the notification or in the tray menu.
- **Stops instantly.** Press **Esc twice**, or use **Stop** in the tray menu. Speech, the running task and any held keys all stop at once.
- **Watches while it works.** During a task Ottoman streams the screen to the voice model about once a second (only when it changed), so it sees pages load and actions land instead of waiting for the next look. Never over a password field or dialog, and never when idle. Settings → Control → "Watch while working".
- **Shows and teaches.** Ask "where is…?" or "show me how" and Ottoman circles, points at and labels things on your screen without clicking. The drawings are click-through, fade away on their own, and vanish when you stop it. Settings → Control → "Draw on screen".

## 🚀 Quick start

Install `Ottoman-<version>.msi` from the [releases](../../releases) and set your Gemini key once:

```powershell
setx GEMINI_API_KEY your-key
```

Start **Ottoman** from the Start menu, then press **Ctrl+Shift+Space** and talk.

### Connect Chrome

Ottoman attaches to the Chrome you are already running. Turn this on once:

1. Open `chrome://inspect/#remote-debugging` and enable remote debugging.
2. The first time Ottoman connects, click **Allow** when Chrome asks.

Chrome accepts one debugging client at a time. If the connection is off, Ottoman opens that page for you and says what to do.

### Settings

The tray menu's **Settings…** opens a dark-glass settings window (sidebar pages, shortcuts card, Macros) with a model picker with the free Gemini models for each role (it refreshes the list from Google's Models API, with a built-in list when offline). Use **New conversation** to apply your changes; the other settings live in `%APPDATA%\Ottoman\config.toml`.

| Setting | Meaning |
| --- | --- |
| `model` | Live voice model (default `gemini-3.8-live`; `GEMINI_MODEL` seeds it on the first run only) |
| `decision_model` | Yes/no judge for risk, spoken answers and "did that work?" (default `gemini-decision-2`) |
| `voice`, `user_name` | Voice and the name Ottoman calls you |
| `show_cursor` | Highlight the target and glow on pages Ottoman works on |
| `speed` | `deliberate` / `balanced` / `fast`: glide, hover, typing and pacing |
| `live_frames` | Stream the screen to the voice model while a task runs (default on) |
| `annotations` | Let Ottoman draw circles, arrows and labels on screen to show/teach (default on) |
| `perception_updates` | Tell the voice model when the page, dialog, focus or app changes during a task (default on) |
| `reflexes` | Routine commands ("scroll down", "open Notepad", "minimize Paint") and enabled macros run locally (default on) |
| `drive_consent` | Set once you allow real mouse and keyboard input |
| `[decider] risk / approval / check` | Turn each use of the decision model on or off |

Screenshots and files for uploads live in **Pictures\Ottoman** (tray: **Open Pictures\Ottoman**). Logs are in `%LOCALAPPDATA%\Ottoman\logs`.

## 🧠 How it works

Ottoman uses two models:

1. **Gemini Live** is the only brain. It talks with you and calls structured tools directly:
   observe the workspace (accessibility `[ref]` lines plus a screenshot, live frames while a task
   runs, and pushed perception updates when the page/dialog/focus/app changes), click, type, scroll,
   open apps, annotate the screen, and verify the result.
2. **The decision model** answers yes/no questions:
   - Is this click irreversible?
   - Did the user's "sure, go on" mean yes?
   - Did that step work?

Every task logs a `timing: task {...}` summary (per-stage ms, round trips, approvals asked, time waiting
on you), and `cargo test --test benchmark -- --ignored --nocapture` runs the fixed demo-site benchmark.

Safety does not depend on the models. Clicks on Pay, Send, Delete and similar labels always ask first. Password fields are never typed into, read or captured. Terminals, the Registry Editor, Task Manager, UAC prompts and admin windows are off limits.

## 🧪 Demo test site

```sh
cargo run --example demo_server        # http://localhost:5555
```

The site has pages for:

- forms and tricky widgets (shadow DOM, iframes)
- a multi-step wizard and a login
- a shop with a cart and checkout
- hard cases: canvas, dialogs and a CAPTCHA

Every submit is recorded: `GET /api/log` shows what the agent sent, and `DELETE /api/log` clears it.

## 🛠 Development

```sh
cp .env.example .env                   # GEMINI_API_KEY
cargo run                              # tray app, logs in %LOCALAPPDATA%\Ottoman\logs
cargo test                             # unit tests
cargo clippy --all-targets -- -D warnings
cargo test --test e2e -- --ignored --test-threads=1   # real Chrome + Calculator + Gemini (close Calculator first)
pwsh scripts/build-msi.ps1             # target\wix\Ottoman-<version>.msi (WiX 5 via dotnet tool)
pwsh scripts/release.ps1 0.3.0         # on clean main: bump, commit, tag; then git push --follow-tags
```

| Path | What lives there |
| --- | --- |
| `src/main.rs`, `src/tray.rs` | Startup, tray, hotkey, notifications, message loop |
| `src/gemini.rs`, `src/audio.rs` | Live session (raw WebSocket) and mic/speaker (cpal) |
| `src/tools.rs`, `src/commands.rs`, `src/metrics.rs` | Structured Live tools, the executor command language, per-task timing/experience metrics |
| `src/hands.rs` | Builds the view and routes each command to the browser, an app or the screen |
| `src/browser.rs`, `src/cdp.rs`, `src/snapshot.rs`, `src/chrome.rs` | Chrome over CDP |
| `src/desktop.rs`, `src/input.rs` | UI Automation, and real input for Drive mode |
| `src/safety.rs`, `src/decider.rs`, `src/hooks.rs` | Approval gates, decision model, Esc twice and hands-off detection |
| `src/frames.rs`, `src/overlay.rs`, `src/perception.rs` | Live frame streaming (diff-gated), the annotation overlay, and the event-driven perception bus (CDP/UIA/frame-diff deltas) |
| `src/reflex.rs` | Local reflex layer: allowlisted instant commands, double-act suppression, learned macros |
| `src/prompt.rs` | Instructions for both models (safety rules first) |

## Ported from Tauri: what changed

Version 0.3.0 replaces the Tauri app (React/TypeScript frontend, Rust backend, Chrome extension) with one native Rust program built on `windows-rs`.

**Kept as it was**
- Ctrl+Shift+Space, the Pictures\Ottoman folder and its file rules, and the `[ref]` snapshot format.
- The safety rules in the prompt, word for word.
- Approval rules: valid for 60 seconds, for one action, on the same page or app window.
- Stop silences speech and declines a pending approval.
- RISKY, APP_RISKY and SENDS label checks, and the blocked apps list.

**Changed**
- **No window.** The tray and notifications replace the React UI. Approvals come as a notification with Approve/Decline buttons, in the tray menu, or by voice. Settings move from localStorage to `config.toml`.
- **No extension.** Ottoman attaches to your running Chrome through its `DevToolsActivePort`, instead of the extension and relay (`relay.rs`, `extension/`). Agent tabs no longer form a tab group.
- **Voice model delegates.** Gemini Live no longer calls about 35 browser and app tools itself. It hands the task to the planner with `act`, and keeps only `confirm_action`, `calculate` and `stop_task`.
- **New safety.** Esc twice aborts. Ottoman pauses while you use the mouse or keyboard. Password fields are blocked outright. The decision model can add approval requests (never remove them).
- **Tests.** pnpm, Vite and Vitest are gone. Unit tests are `cargo test`; the end-to-end tests drive the executor with scripted commands instead of the full app. The installer is a WiX 5 MSI instead of Tauri's bundles.

**Old tools to planner commands**

| Tauri tool | Command |
| --- | --- |
| `snapshot`, `app_snapshot` | `look` (each turn gets a fresh view anyway) |
| `click`, `click_at`, `app_click`, `app_click_at` | `click #N` / `click X Y` (with `right`, `double`) |
| `type`, `app_type` | `type #N "text"` (with `append`, `enter`) |
| `press_key`, `app_key` | `press KEY` |
| `scroll`, `app_scroll` | `scroll up\|down`, `scroll #N` |
| `hover`, `drag` | `hover`, `drag` |
| `select_option` | `select #N "option"` |
| `navigate`, `go_back`, `new_tab`, `list_tabs`, `switch_tab`, `close_tab` | `navigate`, `back`, `newtab`, `tabs`, `tab N`, `closetab N` |
| `open_browser` | `browser ["profile"]` |
| `open_app`, `close_app` | `open "App"`, `close "App"` (plus `focus "window"`) |
| `handle_dialog` | `dialog accept\|dismiss` |
| `read_page` | `read` |
| `screenshot`, `take_screenshot`, `app_screenshot` | `screenshot page\|full_page\|element #N\|desktop\|window "name"` |
| `upload_file`, `paste_image`, `list_saved` | `upload`, `paste`, `saved` |
| `wait` | `wait MS` / `wait "text"` |
| `confirm_action` | `confirm_action "…"` (also kept as a Live tool) |
| `calculate` | Live tool `calculate` |
