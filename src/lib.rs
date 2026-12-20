//! Ottoman: a voice companion that drives the user's Chrome and Windows apps.
//!
//! Gemini Live (`gemini`) is the only brain: it talks with the user and calls structured tools (`tools`)
//! that look at the screen (`hands`) and run commands (`commands`) through the browser (`browser`, over `cdp`) or desktop
//! (`desktop`, UI Automation; `input` for real mouse and keys) executors, behind the safety gates (`safety`).

pub mod aec;
pub mod ambient;
pub mod approval;
pub mod audio;
pub mod browser;
pub mod calc;
pub mod cdp;
pub mod chrome;
pub mod commands;
pub mod config;
pub mod d2d;
pub mod decider;
pub mod desktop;
pub mod files;
pub mod fonts;
pub mod frames;
pub mod gemini;
pub mod hands;
pub mod history;
pub mod hooks;
pub mod input;
pub mod memory;
pub mod metrics;
pub mod motion;
pub mod orb;
pub mod overlay;
pub mod panel;
pub mod perception;
pub mod pipeline;
pub mod pointer;
pub mod prompt;
pub mod reflex;
pub mod safety;
pub mod settings;
pub mod snapshot;
pub mod task;
pub mod theme;
pub mod tools;
pub mod tray;
pub mod workspace;

use std::sync::mpsc;

/// What the tray and notifications show.
#[derive(Debug, Clone, PartialEq)]
pub enum UiEvent {
    /// Status line: tray tooltip and log.
    Status(String),
    /// A toast notification (errors, finished tasks).
    Toast(String),
    /// Approval prompt shown (Some) or cleared (None).
    Approval(Option<safety::ApprovalPrompt>),
    /// Mic on or off.
    Mic(bool),
    /// A task is running on the computer (or ended).
    Working(bool),
    /// One line for the orb's caption: Ottoman's spoken words or the step it just did.
    Caption(String),
    /// Richer orb state, driven by real session/tool state.
    State(orb::OrbState),
    /// Task progress for the orb panel: recent finished steps plus the current one (no fake percentages).
    Progress { done: Vec<String>, current: Option<String> },
}

/// Sends UI events to the main (tray) thread. Cheap to clone; never blocks.
#[derive(Clone)]
pub struct Ui(mpsc::Sender<UiEvent>);

impl Ui {
    pub fn channel() -> (Self, mpsc::Receiver<UiEvent>) {
        let (tx, rx) = mpsc::channel();
        (Self(tx), rx)
    }
    pub fn send(&self, e: UiEvent) {
        let _ = self.0.send(e);
    }
    pub fn status(&self, s: impl Into<String>) {
        let s = s.into();
        tracing::info!("status: {s}");
        self.send(UiEvent::Status(s));
    }
    pub fn toast(&self, s: impl Into<String>) {
        let s = s.into();
        tracing::info!("toast: {s}");
        self.send(UiEvent::Toast(s));
    }
}
