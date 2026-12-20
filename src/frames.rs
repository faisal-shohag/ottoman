//! Live frame streaming: while a task is running, the Live model watches the screen continuously instead of only
//! seeing a screenshot after each observation tool. Frames go out as Gemini Live `realtimeInput.video` JPEGs
//! (the documented shape: `{ "realtimeInput": { "video": { "data": <base64 jpeg>, "mimeType": "image/jpeg" } } }`,
//! at most one frame per second), diff-gated so an unchanged screen costs nothing.
//!
//! Safety is the same as every other capture: never while a password field is focused or a dialog is open
//! (`Hands` publishes that state into [`FrameGate`] on every observe), never while a blocked app (terminal,
//! Registry Editor, Task Manager, UAC, Ottoman itself) is in front, never when idle, and never after Stop.
//! Ottoman's own orb and annotation overlay are excluded from capture (`WDA_EXCLUDEFROMCAPTURE`), so its drawings
//! cannot feed back into the stream; the diff gate also ignores changes as small as its gliding pointer.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// How often the streamer looks at the screen. The Live API accepts video frames at most once per second.
pub const FRAME_INTERVAL_MS: u64 = 1000;
/// Longest side of a streamed frame, in pixels. Observation screenshots stay full-size; the stream is for
/// watching things move, so it is capped to keep each second's upload small.
pub const FRAME_MAX_SIDE: u32 = 1280;
/// Thumbnail the diff gate compares: small enough that Ottoman's pointer gliding across the screen (a few dozen
/// pixels) stays under the threshold, large enough that a dialog, navigation or typing shows up.
const THUMB: usize = 32;
/// Mean absolute thumbnail difference (0-255) above which a frame counts as changed. A full-screen change is
/// typically 20+; a pointer move or a blinking caret is under 1.
const CHANGE_THRESHOLD: f32 = 2.0;

/// Shared capture permission, written by `Hands` (which knows about password fields and dialogs) and read by the
/// frame streamer in the Live session (which must not wait for the `Hands` lock a running tool holds).
#[derive(Clone, Default)]
pub struct FrameGate {
    /// A password field is focused or a dialog is open: capturing is forbidden right now.
    blocked: Arc<AtomicBool>,
}

impl FrameGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records whether capture is currently forbidden. Starts unblocked; `Hands` updates it on every observe
    /// and capture, and the streamer also refuses blocked foreground apps on its own.
    pub fn set_blocked(&self, blocked: bool) {
        self.blocked.store(blocked, Ordering::SeqCst);
    }

    pub fn blocked(&self) -> bool {
        self.blocked.load(Ordering::SeqCst)
    }
}

/// A grayscale thumbnail of one frame, for cheap change detection.
#[derive(Clone, PartialEq)]
pub struct Thumb(Vec<u8>);

/// Builds the diff thumbnail from an RGBA frame by averaging each cell's luminance.
pub fn thumbnail(img: &image::RgbaImage) -> Thumb {
    let (w, h) = (img.width().max(1), img.height().max(1));
    let mut cells = vec![0u8; THUMB * THUMB];
    for ty in 0..THUMB {
        for tx in 0..THUMB {
            // Sample the centre of each cell; averaging whole cells costs more than the gate saves.
            let x = ((tx as u32 * 2 + 1) * w / (THUMB as u32 * 2)).min(w - 1);
            let y = ((ty as u32 * 2 + 1) * h / (THUMB as u32 * 2)).min(h - 1);
            let p = img.get_pixel(x, y).0;
            cells[ty * THUMB + tx] = ((p[0] as u32 * 3 + p[1] as u32 * 6 + p[2] as u32) / 10) as u8;
        }
    }
    Thumb(cells)
}

/// Mean absolute difference between two thumbnails, 0 (identical) to 255.
pub fn difference(a: &Thumb, b: &Thumb) -> f32 {
    if a.0.len() != b.0.len() || a.0.is_empty() {
        return f32::MAX;
    }
    let sum: u32 = a.0.iter().zip(&b.0).map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs()).sum();
    sum as f32 / a.0.len() as f32
}

/// Decides which captured frames are worth sending: the first frame of a task always goes (the model needs a
/// starting picture), later ones only when the screen changed meaningfully since the last frame sent.
#[derive(Default)]
pub struct DiffGate {
    last_sent: Option<Thumb>,
    pub sent: u64,
    pub skipped: u64,
}

/// Bounding box of the thumbnail cells that changed meaningfully, in 0-1000 grid coordinates
/// (x0, y0, x1, y1), for perception deltas that say where the screen changed. None when nothing did.
pub fn changed_region(a: &Thumb, b: &Thumb) -> Option<(u32, u32, u32, u32)> {
    if a.0.len() != THUMB * THUMB || b.0.len() != THUMB * THUMB {
        return None;
    }
    let (mut x0, mut y0, mut x1, mut y1) = (THUMB, THUMB, 0usize, 0usize);
    for ty in 0..THUMB {
        for tx in 0..THUMB {
            if (a.0[ty * THUMB + tx] as i32 - b.0[ty * THUMB + tx] as i32).abs() >= 24 {
                x0 = x0.min(tx);
                y0 = y0.min(ty);
                x1 = x1.max(tx);
                y1 = y1.max(ty);
            }
        }
    }
    if x1 < x0 {
        return None;
    }
    let g = |v: usize| (v as u32 * 1000 / THUMB as u32).min(1000);
    Some((g(x0), g(y0), g(x1 + 1), g(y1 + 1)))
}

impl DiffGate {
    /// The last thumbnail that was sent (or recorded), for change magnitude/region reporting.
    pub fn last(&self) -> Option<&Thumb> {
        self.last_sent.as_ref()
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// True when `thumb` should be sent. Sending is recorded here, so call it once per captured frame.
    pub fn should_send(&mut self, thumb: &Thumb) -> bool {
        let send = match &self.last_sent {
            None => true,
            Some(last) => difference(last, thumb) >= CHANGE_THRESHOLD,
        };
        if send {
            self.last_sent = Some(thumb.clone());
            self.sent += 1;
        } else {
            self.skipped += 1;
        }
        send
    }

    /// Forgets the last frame, so the next task starts with a fresh picture even if the screen looks the same.
    pub fn reset(&mut self) {
        self.last_sent = None;
        self.sent = 0;
        self.skipped = 0;
    }
}

/// Whether the streamer may capture right now. Pure, so the safety rules are unit-tested in one place.
pub fn may_capture(enabled: bool, task_active: bool, stopped: bool, gate_blocked: bool, foreground_blocked: bool) -> bool {
    enabled && task_active && !stopped && !gate_blocked && !foreground_blocked
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, v: u8) -> image::RgbaImage {
        image::RgbaImage::from_pixel(w, h, image::Rgba([v, v, v, 255]))
    }

    #[test]
    fn first_frame_always_sends_then_unchanged_frames_skip() {
        let mut gate = DiffGate::new();
        let a = thumbnail(&solid(640, 480, 40));
        assert!(gate.should_send(&a), "first frame of a task always goes");
        assert!(!gate.should_send(&a), "identical screen is not resent");
        assert!(!gate.should_send(&thumbnail(&solid(640, 480, 41))), "a one-step brightness drift is not a change");
        assert_eq!((gate.sent, gate.skipped), (1, 2));
        gate.reset();
        assert!(gate.should_send(&a), "a new task starts with a fresh picture");
    }

    #[test]
    fn meaningful_change_sends_small_marks_do_not() {
        let mut gate = DiffGate::new();
        let base = solid(1280, 720, 30);
        assert!(gate.should_send(&thumbnail(&base)));
        // Ottoman's pointer: a small bright square moving across the screen.
        let mut pointer = base.clone();
        for y in 300..340 {
            for x in 600..640 {
                pointer.put_pixel(x, y, image::Rgba([20, 184, 166, 255]));
            }
        }
        assert!(!gate.should_send(&thumbnail(&pointer)), "the gliding pointer must not trigger a frame");
        // A dialog or navigation: a large area changes.
        let mut dialog = base.clone();
        for y in 200..520 {
            for x in 400..880 {
                dialog.put_pixel(x, y, image::Rgba([240, 240, 240, 255]));
            }
        }
        assert!(gate.should_send(&thumbnail(&dialog)), "a dialog opening is a change worth sending");
        assert!(difference(&thumbnail(&base), &thumbnail(&dialog)) > difference(&thumbnail(&base), &thumbnail(&pointer)));
    }

    #[test]
    fn changed_region_bounds_the_change() {
        let base = solid(1280, 720, 30);
        assert_eq!(changed_region(&thumbnail(&base), &thumbnail(&base)), None);
        let mut dialog = base.clone();
        for y in 180..540 {
            for x in 320..960 {
                dialog.put_pixel(x, y, image::Rgba([240, 240, 240, 255]));
            }
        }
        let (x0, y0, x1, y1) = changed_region(&thumbnail(&base), &thumbnail(&dialog)).unwrap();
        assert!((200..=300).contains(&x0) && (700..=800).contains(&x1), "x {x0}-{x1}");
        assert!((200..=300).contains(&y0) && (700..=800).contains(&y1), "y {y0}-{y1}");
    }

    #[test]
    fn capture_needs_every_condition() {
        assert!(may_capture(true, true, false, false, false));
        assert!(!may_capture(false, true, false, false, false), "setting off");
        assert!(!may_capture(true, false, false, false, false), "idle: no task, no capture");
        assert!(!may_capture(true, true, true, false, false), "stopped");
        assert!(!may_capture(true, true, false, true, false), "password field or dialog");
        assert!(!may_capture(true, true, false, false, true), "blocked app in front");
    }

    #[test]
    fn gate_starts_unblocked_and_tracks_hands() {
        let gate = FrameGate::new();
        assert!(!gate.blocked());
        gate.set_blocked(true);
        assert!(gate.clone().blocked(), "clones share the state");
        gate.set_blocked(false);
        assert!(!gate.blocked());
    }
}
