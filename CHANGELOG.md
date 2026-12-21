# Changelog

All notable changes to Ottoman. Versions follow [Semantic Versioning](https://semver.org); release with
`pwsh scripts/release.ps1 <version>`.

## Unreleased

### Changed
- The approval card is minimal: one compact row with a tier dot (amber for send/pay/delete), the action itself, an icon-only × to cancel and a small Allow, and a hairline countdown, instead of a heading, a seconds counter and two wide buttons (about a third of the old height for a one-line action). The action text is still shown in full, and the model is told to keep it to one short line with the exact essentials. Same answers, timeout, hover pause and injected-click refusal.

### Added
- Batched plans: a new `run_steps` tool runs an ordered list of clicks, typing, key presses, scrolls, drags, selects, navigations and waits in one call, so an obvious run (a form, a Paint drawing) costs one model turn instead of one per step. Every step keeps its own gates, approvals and password block; a gated step still asks and a decline stops the batch. The batch stops at the first failure, a "nothing changed", or a structural change (new page, dialog, another window in front), and returns what ran, what didn't and a fresh observation. Steps can name targets by label ("Full name", "Send"), resolved against a fresh read when earlier steps changed the view; ambiguous labels fail instead of guessing. Metrics count step batches, steps and model turns saved.
- Strict "done" check: when the model marks a task completed (`update_task_progress`), Ottoman takes a fresh screenshot and asks the decision model whether the screen shows everything the model is about to claim. Below 0.5 the task stays open and the model is told not to say done; a decision-model error means "not confirmed", never done. Metrics count decision-model calls per task, done checks, rejected done claims, and done-sounding replies spoken while the task was still open.

### Fixed
- Found by the new end-to-end tests: ticking a checkbox (or anything that only changes native checked/disabled state) was reported as "NOTHING CHANGED" on web pages, and typing into Paint's text box was reported as "the window looks the same" because its text is exposed only through UI Automation's TextPattern, which the window snapshot now reads for edit fields (clipped, never for password fields).
- Findings from driving Gmail end to end (send, switch account, reply, switch back): every click or key no longer waits up to 10 s for a `load` event that long-lived apps like Gmail never fire (the wait now applies only to a document that just started loading); opening a message whose preview says "reply", a Reply/Comment button that only opens a box, and Enter in a multi-line body no longer ask for approval, while Send, Pay and a Reply next to composed text still do; a server goAway no longer aborts a running tool (the session renews once tools finish, so a click cannot "hang" with its result lost); the decision model connects at startup with a 3 s connect timeout and one retry, so the first check is not an 8 s timeout that turns into an ask; and the prompt makes Ottoman read the account/page from the title or URL before claiming it is there, switch accounts through the app's menu, and never promise to act later. Clicks on long content labels (an email row) no longer run the screen-vision aim/change checks because the label contains "replying", and their risk check is text-only (~0.5 s, cached) instead of sending the screenshot (~3-4 s); short labels such as "OK" keep the picture. The decision model is warmed with one trivial question at startup. Opening a Gmail thread went from 14.8 s to 0.8 s.
- Performance and placement after the Skydive-UI merge: the whole process is now per-monitor DPI aware V2 from startup (the pill/settings previously switched only their own thread, so reply/approval bubbles anchored in physical pixels landed offset by the display scale on HiDPI); approval anchors expire after 10s instead of being inherited by the next prompt, reply bubbles anchor only to actions from the last 2s (else under the pill), and the bubble gap scales with the display. Speed defaults to Fast, thinking defaults to LOW (new Settings → Models → Thinking: Snappy/Balanced), live frames stop 1.5s after a tool instead of 3.5s, decision-model verdicts are cached per action+place for 5 minutes (frame-free only, errors never cached), and the pill/overlay skip redraw+present when the frame is unchanged (idle = no 60fps wakeups) with DirectWrite layouts cached. User-visible replies/captions are sanitized: ref markers, error codes, observation ids and raw tool JSON never reach the bubble, and the prompt forbids mentioning them.

### Changed
- Ottoman's pointer is a Skydive-style arrow again instead of a dot: black with a thin white rim and a soft shadow (white with a dark rim over dark backgrounds), and its tip is the click point, where the click ripple also lands. Glide, hover, idle fade, capture rules and adaptive contrast are unchanged. The aim check now asks the vision model about the arrow's tip, not the rest of the arrow; approval cards and reply bubbles that sit below the target now start below the arrow instead of covering it.
- Modern dark-glass UI (Skydive-style sense, Ottoman teal kept): the orb gains a glass rim, its status pill is now a dark capsule with a pulsing state dot, and the progress panel fades/slides in as a rounded glass card with a segmented Deliberate/Balanced/Fast switch. The type-in box and the anchored approval card are rounded dark glass with owner-drawn pill buttons (teal "Yes, do it", ghost "No") instead of classic bordered Win32 controls; annotation labels are glass bubbles with a colour dot, and the pointer deepens from bright to dark teal. Settings is now a dark-glass window — deep sidebar with nav dots, shadowed rounded cards, teal switches, and a Shortcuts card on General — with every existing toggle, dropdown and the Macros page unchanged. One shared palette lives in `theme.rs` (contrast-tested); behaviour, safety gates, exact-action approvals, Esc-twice stop, capture exclusion and click-through are all untouched.

### Fixed
- Smoke-test fix-forward (first live run of the merged stack): Ottoman no longer claims false success — tool results carry `verified` (attempted vs actually observed) plus the current `observation_id`, unverified key presses/drags say so in words, window chords (Alt+Space/Alt+Tab/Alt+F4/Win+*) through `press_keys` are refused with a pointer to the new verified `manage_window` minimize/maximize (also reflexes: "minimize", "minimize Paint"), and the prompt requires honest "I tried, but it didn't move" instead of a false done. Pointing: the aim check now blocks risky/unknown/grid clicks when the pointer looks wrong instead of annotating after clicking, the square-padding grid is explained in the prompt/tool schema, padding errors state the valid range, and near-edge points clamp instead of failing. Drag-and-drop is slower and more human (hover dwell, press dwell, real mouse-move events, drop settle) with canvas guidance to select committed text/pixels first (Paint). Stale-observation churn: refs from the latest recorded view stay valid across a key press/scroll. Approval friction: a plain Share button (opens a dialog) and Enter in a canvas editor no longer prompt — real sends/posts still do — and approval summaries never dangle with an empty target. Web observations clear the stale desktop-app label, tab errors list count/titles instead of stranding index guesses, CDP domain-enable uses short timeouts with partial tolerance instead of 30s stalls, and ordinary ref clicks skip the vision checks that made clicks take ~5s.
- Single-brain migration regressions caught by CI: the safety policy is now literally first in the Live prompt (it followed the identity line, and the migrated test asserted both), and `type_text` rejects unknown argument fields again (`deny_unknown_fields` was lost when `wait_for` args were inserted), so malformed calls return `INVALID_ARGUMENTS` instead of reaching element lookup.
- Flaky CI tests: approval tests now wait for the prompt to register instead of sleeping a fixed time (a lost answer used to hang the suite), the abort test asserts cancellation with a timeout instead of a 200 ms wall-clock budget, and temp-dir/decider tests no longer depend on machine state. CI uploads the test log as an artifact on failure.

### Added
- Local reflex layer: routine reversible commands — "scroll down", "go back", "zoom in", "next tab", "volume up", "clear the drawings", "fast mode", "open Notepad" — now run locally the moment you say or type them, instead of costing a model round trip. Only complete utterances that are exactly one allowlisted command fire (questions, negations and multi-step requests never do), everything still runs through the same safety gates, and the voice model gets a "[reflex]" note so it never repeats the action; if it tries anyway, the duplicate tool call is answered without running. Anything irreversible, typing, or clicking a named target is never a reflex. Switch it off under Settings → General → "Instant commands" (`reflexes`, default on); metrics count reflex hits/latency.
- Learned macros: when the same reversible request succeeds three times with the same steps, Ottoman suggests it as a macro (toast + Settings → Macros). Nothing is auto-learned: a macro runs locally only after you enable it there, replays only allowlisted steps (scroll/back/open/navigate/tab/navigation keys — never clicks, typing, closes or confirms) through the same gates, stops at the first step that fails and hands the rest to the model, and can be disabled or deleted in Settings. Macros live in `%APPDATA%\Ottoman\macros.json`.
- Orb/panel upgrade: the orb now shows real states (Listening, Thinking, Working, Waiting, Verifying, Paused by you, Needs your OK, Error) with distinct colours/motion, a panel listing steps done and the current step (no fake percentages), and a Deliberate/Balanced/Fast speed switch (also in Settings → Control, persisted as `speed`). Type instead of talk with Ctrl+Shift+T, a double-click on the orb, or a click on its pill/panel: typed turns join the same Live session and can interrupt/redirect mid-task like speech; Esc cancels the input only, and typed text is never logged.
- One pointer everywhere + human motion: the in-page Chrome cursor is gone (old page overlays are replaced); Ottoman's single teal pointer glides over Chrome too, along curved hand-like paths with a slight overshoot and settle (gentle while dragging), hover dwell before clicks, and variable typing cadence that speeds up for long text. It fades away when idle instead of parking on screen, and reappears on the next action. Balanced/Fast are never slower than the old straight-line motion.
- Tiered-trust safety UX (gates unchanged): reversible work is silent with a light caption narration and an undo hint after edits; approved consequential work leaves a brief "Done: …" note at the target; irreversible actions (send/pay/post/delete) show a brief review card anchored at the exact target, answerable by click, Y/N/Esc keys, voice or tray — same exact-action approval machinery, no countdown, no auto-approve, hard blocks untouched. Metrics now count anchored approvals. Trust-learning (remembering approvals) is deliberately not included: approvals stay exact-action and short-lived.
- Tool pipelining: when the voice model sends several tool calls at once, independent work now overlaps instead of queueing behind computer actions — arithmetic, saved-fact writes, snapshot reads (inspect/search/task status) and waiting for your approval run alongside, up to four calls at once. Computer actions themselves still run strictly one at a time in the order sent, results come back in that order, and an action batched after an approval can never run before you answer (or after you decline: the rest of that batch's computer work is skipped, as it is after a failed action). Malformed calls fail immediately instead of after queueing. Per-task metrics now report batch count/size, peak parallelism and estimated overlap saved.
- Perception updates: while a task runs, Ottoman now notices changes as they happen instead of only when it next looks — page navigations, loads and DOM changes (a coalescing in-page observer reporting counts plus short new-text snippets), dialogs opening/closing, focus and foreground-app switches (UI Automation events), and significant screen changes when live frames are off. Compact "[perception update]" notes go to the voice model, rate-limited and merged, so it can react to "saved" toasts, finished loads and dialogs without a full re-observation. Never content from password fields, dialogs, or blocked/elevated apps, and never while idle or after Stop. Switch it off under Settings → Control → "Perception updates" (`perception_updates`); per-task metrics now count delta batches sent/coalesced/dropped.
- Per-task latency and experience metrics: every task logs one `timing: task {...}` JSON summary with per-stage time (perception, model, safety, action, verification), model round trips, tool calls, live frames sent/skipped, approvals asked/declined, time spent waiting on your approval, and interruptions — so "faster" and "feels human" are numbers. New fixed benchmark (`cargo test --test benchmark -- --ignored --nocapture --test-threads=1`): 10 scripted demo-site tasks plus desktop open/close rows, printing and saving a summary table.
- `hover_element` and `wait_for` tools (the last two planner-only capabilities), so menus/tooltips and waiting for a page to settle work in the single-brain path.
- Live frames: while a task runs, Ottoman streams the screen to the Gemini Live model about once a second (`realtimeInput.video`, diff-gated so an unchanged screen sends nothing, capped at 1280px), so it watches pages load, dialogs appear and actions land instead of waiting for the next observation. It never captures while a password field is focused, a dialog is open, a blocked app is in front, no task is running, or after Stop; the orb and annotation overlay are excluded from capture. Switch it off under Settings → Control → "Watch while working" (`live_frames`).
- Annotation overlay and guide mode: Ottoman can draw on your screen — circle a control, arrow to it, highlight a region, or put a short label next to it — to show or teach without clicking ("where is…?", "show me how"). Drawings are click-through (they never block your mouse), fade out on their own, clear instantly on Stop/Esc twice, and are excluded from Ottoman's own screenshots and live frames so it never reads its own marks. New `annotate` tool; switch it off under Settings → Control → "Draw on screen" (`annotations`).
- Pointer aim and visible-change checks (when "Check each step worked" is on): before clicks, Ottoman screenshots the screen with its pointer on the target and asks the vision model whether the aim is on the right control/object; after clicks, it screenshots again and compares before/after to catch wrong-target or no-op actions. Results go back to the planner as Aim check / Screen check notes.
- Workspace awareness and context-aware autonomy: Ottoman tracks the active app, page/tab, whether it is an editable canvas/document (structural DOM probe or known desktop editor), focus and recent actions, and includes a compact workspace block plus "it/that/previous" reference hints for the voice model and planner. Ordinary single-object edits in a detected editor (create/move/resize/recolor/delete one canvas object) run without approval, while sends, payments, posts, uploads, permanent/file deletions, sensitive checkout/login pages and unclear targets still require explicit approval or clarification.
- Optional "Remember what I'm working on" setting (off by default): tracks only the foreground app and window title (no screenshots, no audio, no keystrokes), blocked apps excluded, bounded to the last 8 changes, and offers it to a fresh voice session so Ottoman can pick up where you left off.
- Redirected tasks keep context: when a new request replaces a running task, the planner is told what earlier task was interrupted so work that still fits is not redone; the live model is guided to acknowledge corrections, keep latest intent, and match reply length to the request.
- View diffs: after an action changes the screen, the planner sees a bounded "what changed since the last view" list (added and removed elements, ignoring renumbered refs) alongside the fresh view.
- Memory is stored in a local SQLite database (`%APPDATA%\Ottoman\memory.db`, versioned schema); the old `memory.json` facts import once automatically. Alongside saved facts, Ottoman tracks task sessions (working memory) and offers recent unfinished tasks to the planner when the user asks to continue earlier work.
- Task lifecycle and compact context: the planner tracks a task session (understanding, planning, executing, waiting, verifying, done/failed/cancelled) with a 10-minute task timeout, and builds a bounded `TaskContext` from the handoff, extracted user constraints (e.g. "under $400", "do not ..."), recalled facts and similar past tasks.
- Persistent memory and learned habits: ask Ottoman to remember a fact (`remember` / `forget_memory` voice tools) and it recalls relevant facts later. It also keeps a bounded local history of successful tasks, shows similar past step sequences to the planner, and offers time-of-week routine hints in a fresh voice session. Manage it with Settings → Remember and learn and tray → Forget what Ottoman remembers.
- Chrome's "Allow remote debugging?" prompt is accepted automatically while Ottoman connects, so you no longer have to click Allow yourself.
- Ottoman's own pointer: a teal rounded arrow that glides to whatever Ottoman clicks in desktop apps and ripples on each click. It stays on screen at rest while enabled. The in-page Chrome pointer has the same shape. Switch it off under Settings → Control.
- Background input for desktop apps. Clicks, simple keys and scrolling are posted to the app's window, so your mouse and keyboard stay free. If the window does not change, Ottoman falls back to real input (with Drive consent).
- Talk over Ottoman: Windows echo cancellation keeps the mic open while Ottoman speaks, so you can interrupt it. If echo cancellation cannot start, Ottoman falls back to muting the mic while it speaks.
- Hold-to-talk: Ctrl+Shift+Space can work while held, instead of on/off.
- Instant commands: short requests such as "scroll down", "go back", "press enter" or "open Notepad" run without the planner.
- Redesigned Settings window with General, Voice, Models, Control and Safety pages.
- Ottoman's text uses the Inter typeface, bundled in the exe (SIL Open Font License).

### Removed
- The legacy planner model and its `act` fallback are gone: Gemini Live with structured tools is now the only orchestration path (single brain). The `planner_model` setting is ignored (old `config.toml` files still load; it is no longer written back or shown in Settings). Short instant commands ("scroll down") went through the voice model like everything else until the local reflex layer landed (see Added).

### Changed
- Everyday, reversible actions no longer ask for approval: dismissing notifications, closing/minimizing windows or apps, opening/focusing, scrolling, selecting, navigation, typing/searching, safe keys, and media controls are automatic; destructive/external actions (discard unsaved work, delete account, cancel subscription, send/pay/post/upload) still require explicit approval.
- Smarter voice-to-planner handoff: the voice model passes recent conversation context and optional concrete details (`act` context) to the planner, so references like "do what we discussed" work.
- Smarter planning and recovery:
  - Two-speed planning: the planner stays on the lowest thinking level for routine turns, and runs one slower checklist pass for complex tasks or after two stalled turns.
  - When the same element or approach fails twice (including a failed "did it work" check), the planner is told to try a different route instead of repeating it. Declined approvals still stop alternate attempts.
- `GEMINI_MODEL` only seeds the Live model on a fresh install; after that the model chosen in Settings is used.
- The default planner model is now `gemini-3.8-flash`.
- Faster steps:
  - The planner runs with the lowest thinking level each model allows.
  - Pages are treated as settled once the DOM goes quiet, instead of after a fixed wait.
  - The "did the last step work" check runs alongside the next planner turn instead of before it.
  - The web risk check runs while the pointer moves.
- Desktop apps report "the window looks the same" when an action changed nothing.

### Fixed
- Approval requests no longer pop a Windows toast notification: they show on the floating orb and the tray Approve/Decline items, and are answered by voice, tray or Stop.
- Windows toasts (including approval prompts) now appear as "Ottoman" instead of "Windows PowerShell": the process sets its explicit AppUserModelID at startup, not only the registry id.
- Aim and screen checks are advisory again: a doubtful vision answer adds a note to the result instead of blocking the click, so Ottoman's own pointer guides the action. Ottoman's desktop pointer is no longer hidden from screen captures (so aim checks can see it), real desktop input restores the user's cursor after acting, and the in-page pointer is larger and the aim check gives page coordinates on the screenshot's grid.
- Completion verification now always sends a fresh high-resolution screenshot of the screen (page, app window, or whole screen) to the safety model, and says so in its question, so canvas apps like Excalidraw can be verified instead of failing with "could not verify". Verification scores and screenshot presence are logged.
- `paste #N` now pastes the copied text into the focused field; `paste #N "file"` still attaches a saved image. Before, `paste #N` silently attached the newest screenshot image, so copied text was never pasted.
- `press Control+V` over Chrome now actually pastes clipboard text.
- Opening a URL that is already loaded in one of Ottoman's tabs switches to that tab instead of opening a duplicate; the planner is told to use `navigate` in the current tab unless a new tab is needed.
- The planner is told not to re-copy or re-navigate after the user approves a send.
- The voice model can no longer cancel a running task by repeating or paraphrasing `act`, or by sending `act` again right after the user answers an approval prompt: only new user speech replaces the running task, and duplicate calls get a "still working" reply instead of restarting it.
- Planning passes now back off after a rate limit (429) or repeated failures, while the fast planner loop keeps running without a checklist.
- Declining an approval now stops that task at once and asks what to do instead, instead of trying again or asking for the same approval over and over.
- `confirm_action` approvals cover only the exact action and details approved (same page or app, same action text): a changed recipient, amount, message text or target asks again instead of reusing the earlier yes. A decision-model error on an unflagged risky action now asks the user rather than letting it through, and unclear spoken replies ("maybe", "not sure", "yes, but wait") stay pending instead of approving or being treated as a new request.
- Task completion is now verified instead of trusted: when the planner writes `done`, a fresh screen view is checked by the decision model against the user's request. An unsupported claim goes back to the planner to fix or verify; after repeated failures the task reports "could not verify" instead of claiming success.
- A new request replaces the task still running, so an old task can no longer act or ask for approval behind the new one.
- The planner no longer claims text was pasted or typed when it was not: `paste` only attaches saved images, and copying text is pasted by clicking the field and pressing Control+V.
- The planner no longer repeats an approval for, or acts on, a different task mentioned in the conversation or reference notes.
- The voice model composes short message drafts itself instead of asking the user to dictate them, calls `act` before saying it is working, and treats "okay" or "yes" as approval to continue rather than a new task.
- Live tool declarations are marked non-blocking for background-thinking models.
- The planner keeps working through a multi-step task (such as drawing a whole house in Paint) instead of ending after the first action and asking the user what is next. Spoken replies no longer end a finished task with "What's next?".
- Opening a new agent tab in the user's Chrome works again: Chrome turned `about:blank#ottoman-<nonce>` into `chrome://newtab/` and dropped the nonce, so the tab was never found. It now opens a tiny `data:` page that keeps the nonce.
- If Chrome's "Allow remote debugging?" prompt is left unanswered, the error now tells the user to click Allow.
- Ottoman no longer asks for approval before reversible steps such as drafting a message or filling a form. A clear spoken yes or no settles the prompt at once, and a repeated `confirm_action` for the same step reuses the answer instead of asking again.
- Notifications show as Ottoman instead of Windows PowerShell.
- Opening an app picks the real app over unrelated Start menu shortcuts, so "open Chrome" no longer opens a folder in File Explorer.

## 0.3.0

Ottoman is now one native Rust program for Windows. See "Ported from Tauri: what changed" in the README.

### Changed
- Tray app instead of a window. Approvals arrive as a notification with Approve/Decline buttons, in the tray menu, or by voice. Models are picked in the tray's Settings window; other settings live in `%APPDATA%\Ottoman\config.toml`.
- Attaches to your running Chrome (chrome://inspect remote debugging). The Chrome extension and its relay are gone.
- The voice model hands tasks to a planner model, which sees the screen and writes one command per line. Each command runs as soon as its line arrives.
- Installer is a WiX 5 MSI (per user, Start menu shortcut).

### Added
- Settings window from the tray (**Settings…**) to pick the Gemini voice, planner and decision models from a list, refreshed from Google's Models API with a built-in free-tier fallback.
- Floating orb with live voice ripples, a status pill and captions of what Ottoman is saying or doing.
- Gemini decision model (`gemini-decision-2`) for three things, each switchable:
  - risk checks the label rules miss
  - understanding spoken yes/no answers
  - noticing when a step did not work
- Whole-screen view and clicks for apps with no readable controls. Real mouse and keyboard only after one-time consent.
- Logs in `%LOCALAPPDATA%\Ottoman\logs`.

### Safety
- Esc pressed twice stops everything at once: speech, the task, held keys and a pending approval.
- Ottoman pauses its real mouse and keyboard input while you use yours.
- Password fields are never typed into, read, or captured in screenshots.
- A command that failed twice is refused instead of repeated.

### Fixed
- Closing Store apps such as Calculator now works.

## 0.2.0

### Added
- Desktop app control: Ottoman can open apps from the Start menu and drive them like the browser. It reads a window's controls (`app_snapshot`), then clicks, types, presses shortcuts and scrolls. Screenshot and click-by-position cover apps with no readable controls.
- Screenshot of a single app window, and closing an app window.
- `calculate` tool, so sums are worked out exactly instead of in the voice model's head.
- Desktop end-to-end test (`pnpm e2e:desktop`) driving Calculator and Notepad through the real app.
- CI on every pull request and push to main; tag-driven Windows release builds.

### Safety
- Terminals, PowerShell, Registry Editor, Task Manager and the UAC prompt are off limits, as are apps running as administrator.
- Ottoman asks before "Don't save", discard, uninstall, overwrite, sign out and similar clicks, before Enter in a message box that would send, and before Shift+Delete.

### Fixed
- Text typed into Windows 11 Notepad was mangled when sent in one burst.

### Install notes
- The installer is not code-signed yet; Windows SmartScreen will warn. Choose "More info", then "Run anyway".
- Set your Gemini API key once as a user environment variable, then start Ottoman: `setx GEMINI_API_KEY your-key`

## 0.1.0

- First version: voice browser companion driving the user's Chrome through Gemini Live.
