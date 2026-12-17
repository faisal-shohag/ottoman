# Changelog

All notable changes to Ottoman. Versions follow [Semantic Versioning](https://semver.org); release with
`pwsh scripts/release.ps1 <version>`.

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
