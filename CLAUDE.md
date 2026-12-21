# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

Ottoman: Windows voice companion. One native Rust program (`windows-rs`, tray app, no window). Gemini Live is the only brain: it talks with the user and calls structured tools that drive the user's Chrome over the Chrome DevTools Protocol (CDP) and desktop apps over UI Automation; a decision model answers yes/no safety questions.

## Commands

```sh
cp .env.example .env            # GEMINI_API_KEY (or set the key in Settings → Models: DPAPI-encrypted %APPDATA%\Ottoman\gemini.key, wins over the env); CHROME_PATH optional; GEMINI_MODEL seeds the first run's Live model
cargo run                       # tray app; logs in %LOCALAPPDATA%\Ottoman\logs (RUST_LOG=ottoman=debug for more)
cargo test                      # unit tests (in each src/*.rs)
cargo test --lib snapshot       # tests whose path matches
cargo clippy --all-targets -- -D warnings
cargo fmt                       # rustfmt.toml: max_width 160
cargo run --example demo_server # demo test site on http://localhost:5555
cargo test --test e2e -- --ignored --test-threads=1   # real Chrome (temp profile), Calculator, Paint, Excalidraw, real Gemini
pwsh scripts/build-msi.ps1      # release build + WiX 5 MSI in target\wix
pwsh scripts/release.ps1 0.3.0  # on clean main: bump Cargo.toml/lock, commit, tag v0.3.0; then git push --follow-tags
```

The demo site records every submit: `GET /api/log` shows what the agent sent, and `DELETE /api/log` clears it.

`tests/e2e.rs` has seven tests, all `#[ignore]`. They run scripted executor commands (and some structured tools) through `Hands`, with no models in the loop except in `e2e_gemini` and the optional done checks (run when a Gemini key is available), and check results independently. `tests/benchmark.rs` (also ignored) is the fixed latency/experience benchmark over the demo site; per-task `timing: task {...}` JSON summaries come from `metrics.rs`.
- `e2e_demo`: demo log.
- `e2e_mail`: `demo/public/mail.html` (mail-client gating: opening a message or an empty Reply asks nothing, Enter in a multi-line body is not pressed, Send and a Reply next to composed text ask).
- `e2e_calculator`: `tests/uia.ps1`. It refuses to run if Calculator is already open, because it closes Calculator at the end.
- `e2e_run_steps`: `run_steps` on the demo site: a whole form in one batch with labels (Send still asks), a declined Pay stopping the batch, a navigation stopping it (STRUCTURE_CHANGED), labels for controls that appear mid-batch; with a key, the strict done check rejects a false claim and accepts the true one.
- `e2e_paint`: `tests/uia.ps1` (and a window capture for pixels). Resizes Paint's canvas, draws with the pencil, types text with the Text tool (one `run_steps` batch: tool, click, type into the box by label), checks the done check with a key, and confirms Ottoman's pointer stays visible at rest. It refuses to run if Paint is already open, because it closes Paint at the end.
- `e2e_excalidraw`: no models; draws a "How an LLM works" flow diagram on excalidraw.com with rectangles, bound arrows and text through browser commands, then checks the saved scene and a screenshot over a second CDP connection. Needs internet.
- `e2e_gemini`: real Decision and Live APIs.

## Versions and releases

The version lives only in `Cargo.toml` (+ `Cargo.lock`). The MSI takes it from there.

1. Add a `## x.y.z` section to `CHANGELOG.md`.
2. Run `scripts/release.ps1 x.y.z` on main.
3. Push with `--follow-tags`.

The `v*` tag triggers `.github/workflows/release.yml`. It builds the MSI (unsigned) into a **draft** GitHub Release, with the changelog section as the notes; publish it by hand. `ci.yml` runs fmt, clippy, tests and the MSI build on Windows. Work on branches and merge to main through PRs.

## Architecture

Single crate: the library in `src/lib.rs`, the binary in `src/main.rs`. The flow:

1. **`main.rs` / `tray.rs`** start everything:
   - tracing (daily file), `.env`, a single-instance mutex, the tokio runtime
   - `Config` (`%APPDATA%\Ottoman\config.toml`), tray menu, Ctrl+Shift+Space (`global-hotkey`), `hooks::start`
   - a Win32 message loop with a 50 ms timer that drains the hotkey, menu and `UiEvent` channels

   Every failure the user should know about becomes a toast (`Ui::toast`), never a panic. The panic hook also toasts.
2. **`gemini.rs`**: Live session over a raw WebSocket. One actor task owns the state; events carry an `epoch` so a replaced session's messages are ignored.
   - Tools (`tools.rs`): focused structured tools for the primary brain — observation (`observe_workspace`, `inspect_element`, `search_workspace`, `observe_changes`), interaction (`run_steps` — an ordered batch of click/hover/type/press/scroll/drag/select/navigate/wait steps, max 12; each step runs through the same single tools and gates, targets by ref or label (label resolved against a fresh read once earlier steps changed the view: exact, then ignoring a required `*`, starts-with, contains; controls beat text captions, text fields win for typing; ambiguous fails), stopping at the first failure/NOTHING CHANGED/decline or a structural change (`Hands::shape`: new page/window, dialog opened, another window in front) and returning ran/not-run steps plus a fresh observation; the pipeline treats it as one Hands call — `click_element`, `type_text`, `press_keys`, `scroll`, `drag_element`, `select_element`, `browser_action`, `manage_window` (open/focus/minimize/maximize/close, minimize/maximize verified against window state; window chords via `press_keys` are refused), `manage_files`, `edit_document`, `undo_action`), task/verification (`get_task_status`, `update_task_progress`, `cancel_task`, `verify_action`), `annotate` (draw on screen: circle/arrow/highlight/label/clear, guide mode), plus `remember`, `forget_memory`, `confirm_action`, `calculate`, `stop_task`.
   - Structured tool calls run through the pipeline scheduler (`pipeline.rs`): calls are classified Independent (`calculate`, `annotate clear`), ReadOnly (`inspect_element`, `search_workspace`, `get_task_status` — snapshot reads against the workspace's published view, no executor lock), Memory (`remember`/`forget_memory`, ordered among themselves), Hands (everything driving the computer — strictly serial, arrival order, since `Hands` is one mutable executor), and Approval (`confirm_action` — one prompt at a time; no computer work starts until it settles, so a batched gated action can never run before or despite the answer, while independent/read-only/memory work overlaps the wait). At most 4 calls run at once; conflicts are directional (a read queued after an action waits for it, a read queued before may overlap it). Arguments are validated at enqueue. Responses flush in original call order (longest finished prefix). A failed mutation/observation, or a declined approval, cancels the rest of that batch's computer work (`SKIPPED_AFTER_FAILURE`/`USER_DECLINED`); independent/read-only/memory calls still run. Stop/supersede/cancellation abort running handles and answer or silently resolve every slot; cancelling arithmetic/a read does not abort computer work. Results are structured JSON with `verified` (attempted vs observed change — unverified presses/drags say so, and the prompt forbids claiming done without verified evidence) and the current `observation_id` (refs from the last recorded view stay valid across non-structural actions); screenshots are sent back to Live as input context when available, in call order.
   - Handles resumption, goAway, cancellation and `muted` after Stop.
   - Silence nudge: if the model says nothing for 8 s after a tool result while a task is active (no tool running, no pending approval, not muted/stopped), one `[status]` note asks it to continue or wrap up; anything the model or user says cancels it. Session `mediaResolution` is MEDIUM to stretch the sliding context window.
   - Perception bus (`perception.rs`): sources push compact change deltas (browser navigation/load/DOM mutations/dialogs over CDP — the DOM source is an injected coalescing MutationObserver reporting counts + short new-text snippets via a Runtime binding, skipping form fields/editable regions; desktop focus/structure/foreground switches from a UIA watcher thread in `desktop.rs`; significant screen changes from the frame diff gate when live frames are off). A bounded channel + coalescer (400 ms debounce per source/kind, per-source rate limit, urgent kinds immediate) feeds batches injected as `[perception update]` clientContent text (`turnComplete: false`). The bus is open only while a task/turn is active in a live unmuted session with `perception_updates` on; each batch is re-checked before sending and content-bearing deltas drop while a password field is focused, a dialog is open, or a blocked app is in front (dialog/foreground notices are content-free and survive). Metrics count batches sent/coalesced/dropped.
   - Live frames (`frames.rs`): while a structured tool runs (and 3.5 s after, so results are seen landing) and `live_frames` is on, a streamer captures the primary screen once a second and sends diff-gated JPEGs (max side 1280) as `realtimeInput.video`. Capture is refused when idle/stopped, when `Hands` has published a password-field/dialog block into the shared `FrameGate` (updated on every observe/capture/command), when a blocked/elevated app is in front, or when UIA says a password field is focused (checked fresh per frame). The actor re-checks before sending, so frames never go out while idle. Observation screenshots still go through `send_frame` (clientContent) because they carry the ref grid.
   - The user's transcript goes to `Approvals::hear` and clears the abort.
   - `audio.rs` (cpal): mic 16 kHz PCM16 in 100 ms chunks; speaker 24 kHz queue with flush. With `echo_cancel`, the mic is read from the Windows Voice Capture DSP (`aec.rs`) so the user can talk over Ottoman. Otherwise, or if the DSP fails, it is half duplex (mic gated while speaking). The DSP's loopback only produces audio while something renders, so the speaker stream stays open.
   - Reflex layer (`reflex.rs`): routine reversible commands run locally instead of costing a model round trip. Typed text is a complete utterance before the model sees it, so a match executes and the model only gets a `[reflex]` note (`turnComplete: false`). Speech reaches the model as audio first, so spoken reflexes fire only after the transcript stops growing (650 ms debounce, each fragment invalidates), only while no task/approval is active, and a successful reflex mints a dedupe token: a matching model tool call within 15 s is answered "already done" without running. The matcher is an anchored allowlist (scroll/back/forward/zoom/tabs/volume/media/clear drawings/speed/open app/minimize-maximize window/navigation keys); questions, negations, Enter/Space/Delete, typing, clicks and anything irreversible never match. Actions run through `Hands`, so all gates apply; a failed typed reflex falls back to the normal model turn. Learned macros: a phrase that succeeded 3× with identical allowlisted steps (`replayable_step`: scroll/back/press-nav/open/navigate/newtab/tab, never refs/clicks/typing/closes) is suggested disabled in `macros.json` + toast; only user-enabled macros (Settings → Macros) replay, aborting to the model on the first failed step. `reflexes` config (default on) gates both; metrics count hits/latency/suggestions/executions/fallbacks.
3. **`task.rs` / `metrics.rs`**: `TaskManager` owns Live task state (status, step/time budgets, repeated-action guard, verification evidence; completion needs fresh observation/verification). `update_task_progress` completed runs the strict done check (`tools::done_check`): a fresh screenshot + `Decider::shows_done` ("does the screen show everything the claim says?"); p < 0.5 is DONE_NOT_SHOWN and the task stays open, a decider error is VERIFICATION_FAILED, never done; skipped only when a check already verified the outcome since the last action. The decider is asked only on events (no polling). `metrics.rs` accumulates per-task stage time (perception/model/safety/action/verification), round trips, approvals + wait time, interruptions, live-frame counts, perception delta batches sent/coalesced/dropped, pipelining stats (multi-call batches, widest batch, peak parallelism, estimated overlap saved), decision-model calls, `run_steps` batches/steps/model turns saved, done checks/rejections, and `unverified_claims` (done-sounding model speech while the task was still open, from `TaskManager::unverified_claim` at turn end), logging one `timing: task {...}` JSON line when a task ends.
4. **`commands.rs`**: the executor command language (`click #N`, `click X Y` on a 0–1000 grid over the squared screenshot, `type #N "text" enter`, ...). Structured tools build `Cmd`s directly; text parsing remains for tests/benchmarks. Adding a verb means:
   - `Cmd` + `parse_verb` here
   - execution in `hands.rs`
   - a structured tool in `tools.rs` + guidance in `prompt.rs` (`LIVE_WORK`)
5. **`hands.rs`**: the executor. `Focus` is `Web`, `App(hwnd)` or `Screen`. `observe()` builds the view: the window list, a bounded "what changed" diff since the last view of the same focus (`snapshot::changed`), `[ref]` lines, and a JPEG (left out while a password field is focused).
   - Routes each command to `browser.rs` (Web), `desktop.rs` (App) or `input.rs` (Screen).
   - Refuses a command line that has already failed twice.
   - Asks once for Drive consent (`drive_consent`) when an app needs real input (`NEEDS_DRIVE`).
6. **Browser:**
   - `chrome.rs` finds Chrome, its profiles and `DevToolsActivePort`. It attaches to the user's running Chrome and opens agent tabs as `about:blank#ottoman-<nonce>` in the right profile.
   - `cdp.rs` is the client: one browser-level socket, flat sessions per tab, popups followed. It has a `mock` WebSocket server for tests.
   - `snapshot.rs` turns the accessibility tree into `[ref] role "name" flags` lines; password inputs show `password (blocked)`.
   - `browser.rs` holds the page actions (in-page highlight/glow/pill only — no in-page cursor; curved CDP mouse paths from `motion.rs`, "NOTHING CHANGED" detection from a page signature: URL, text length, element count, ARIA states and native `:checked`/`:disabled` counts). The desktop pointer glides over Chrome via the viewport origin; aim checks capture the whole screen so they see that one pointer.
7. **Desktop:**
   - `desktop.rs` has one COM worker thread that owns all UIA objects. Refs stay stable per UIA runtime id. The input order:
     - clicks use UIA patterns (no mouse);
     - with `background_input`, window messages are posted to the target window (`post_click`, `post_key` for keys without modifiers, `post_wheel`) and kept only if the snapshot changed;
     - otherwise real input via `input.rs` (`SendInput`), which pauses while the user is active (`Takeover`).
   - Snapshot lines show a control's value from ValuePattern, or for edit fields without one (Paint's text box) a clipped TextPattern read; password fields never.
   - `settled()` snapshots after 100 ms, and again after 250 ms more if nothing changed; `AppSnap::unchanged` is set when it still looks the same.
   - `pointer.rs` is Ottoman's ONE pointer everywhere (desktop apps and over Chrome): a Skydive-style black arrow with a thin white rim and soft shadow (white with a dark rim over dark backgrounds; the tip is the click point and the ripple's centre; bubbles placed below it start `pointer::REACH` past the tip), drawn with Direct2D in a click-through layered window on its own thread, visible in screen captures (aim checks look for it), curved hand-like glides from `motion.rs` (speed presets Deliberate/Balanced/Fast pace glide/hover/typing/pacing; Balanced/Fast never exceed the old straight-line timing). It fades out after a few idle seconds and reappears on action; `hold` keeps it up during approvals/aim captures. `glide` returns the travel time, so callers overlap it with the risk check (`Gate::needs_ask`). Real desktop input (`input.rs`) still returns the user's cursor after an action, and aim checks block risky/unknown/grid clicks when the pointer looks wrong (ordinary ref clicks skip vision checks for latency); screen-change notes mark results not verified.
   - `blocked()` refuses terminals, PowerShell, regedit, Task Manager, UAC and Ottoman itself; `refuse()` also refuses elevated windows.
   - `close` sends `SC_CLOSE`, because Store app frames ignore `WM_CLOSE`.
8. **UI:** `theme.rs` is the one dark-glass palette (Ottoman teal on deep navy; contrast-tested pure helpers — every surface paints from it, no per-file colours), `overlay.rs` (annotation overlay: fullscreen click-through layered window on the primary monitor, own thread, software SDF rendering like the pointer/orb, `WDA_EXCLUDEFROMCAPTURE` so the model never sees its own drawings; annotations fade/expire and `Abort::abort` clears them), `orb.rs` (floating orb + glass pill/panel: rich states from real session/tool state, honest step progress, segmented speed quick-switch, eased fade/slide; click = talk, double-click/pill/panel or Ctrl+Shift+T = type), `panel.rs` (light text input that opens under the pill: Direct2D-painted field around a borderless edit, Windows 11 rounded corners; Enter sends, Esc or clicking away closes), `approval.rs` (minimal approval bubble at the target: one compact row with a tier dot (amber = irreversible), the full action text, an icon-only × Cancel and Allow, a hairline 30 s countdown where running out means no, hover pauses it, clicks ignored for 0.5 s and from injected input — presentation only, same `Approvals::resolve`, capture-excluded, no auto-approve; tiers in `safety::Tier` never change gate outcomes), `motion.rs` (pure speed/path/typing math), `settings.rs` (light sidebar pages drawn with Direct2D: logo and Fluent icons in the rail, one grouped card per page with rows measured from their text so nothing overflows, owner-drawn switches/buttons/dropdowns (dropdowns open a popup menu), masked Gemini API key on Models, window height fits the tallest page; `cargo run --example settings_preview` opens it alone), and `fonts.rs` (Inter, embedded and loaded with `AddFontMemResourceEx` for GDI; Direct2D text uses the embedded Inter variable font with tabular digits, and `d2d::display` sets headings in its Display optical size). `assets/ottoman.manifest` turns on Common Controls 6.
9. **`files.rs`**: the Pictures\Ottoman folder (screenshots, uploads, clipboard); paths may not escape it. **`calc.rs`**: exact arithmetic.

### Safety gating (keep all layers when changing actions)

- **Grant:** the model calls `confirm_action` first and the user approves by notification, tray or voice. The grant holds for 60 s, one action, bound to the exact action text + scope (page URL or `app:<hwnd>`); a changed action asks again.
- **Label gates:** `Gate::check` asks independently when a label matches `RISKY` (web) or `app_risky` (apps; also Enter in a window with a `SENDS` button, and Shift+Delete).
  - If no regex matches, the decision model may still flag the action (p ≥ 0.5). It can only add asks, never remove them.
  - Links are never gated. On web pages the RISKY regex counts only on real controls or labels of six words or fewer (an email row previewing "please reply" is content), and a bare Reply/Comment button is risky only when text is composed next to it.
  - `type_text` never presses Enter in a multi-line box (Gmail adds a line; chat apps send): it says so, and a send goes through the Send button or a gated `press_keys Enter`.
- **Password fields** are hard-blocked: no typing, no value in snapshots or `read`, no screenshot while one is focused.
- **Abort:** `hooks.rs` (WH_KEYBOARD_LL / WH_MOUSE_LL) detects Esc twice within 1 s. That aborts (`Abort` watch channel; `guard` cancels the current command within milliseconds), releases held keys, flushes speech and declines the pending approval. Any non-injected input marks `Takeover::touched`.
- **Spoken answers:** a clear regex yes or no settles the pending approval at once; "no" wins over "yes"; hedges ("maybe", "not sure", "yes, but wait") stay pending. Decision-model errors ask rather than pass. Unclear speech goes to the decision model (yes at p ≥ 0.8). A repeated `confirm_action` for the exact same action and scope within 3 s of a yes reuses the pending grant instead of prompting again.
- **Memory controls:** `memory.rs` (SQLite `memory.db`, schema v1, facts + task sessions), `history.rs` (`history.json`, completed tasks), `ambient.rs` (opt-in foreground app/title tracking, off by default), `workspace.rs` (active app/page/editor kind, focus, recent actions; shared `WorkspaceContext`).
- **Context policy:** `safety::ActionContext` + `safety::classify` distinguish Automatic single-object edits in a detected editable canvas/document from ContextDependent (unclear target) and ExplicitApproval (send/pay/post/upload, permanent/file deletion, sensitive pages). Confidence and model text never upgrade sensitive actions.
- `prompt.rs` `SAFETY` is the original rule text, word for word. Keep it first in both instructions.

## Unit tests

Pure logic, plus fakes:
- `cdp::mock` (WebSocket CDP server)
- metrics aggregation/table formatting
- the safety timing tests (abort under 200 ms, purchase waits for approval)

`pointer::tests::aim_check_finds_the_pointer` (ignored, real decision model) renders a small Save/Delete scene with the pointer on light and dark pages and checks the aim check judges the arrow's tip, not its body: `cargo test --lib aim_check -- --ignored --nocapture` (set `OTTOMAN_POINTER_DIR` to keep the scenes as PNGs).

Real behaviour is covered by `tests/e2e.rs` against `demo/public/` pages, Calculator and the Gemini APIs; `tests/benchmark.rs` is the repeatable latency/experience benchmark.
