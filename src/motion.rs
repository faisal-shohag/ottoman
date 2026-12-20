//! Human-feeling motion, as pure math: speed presets, curved pointer paths with a slight overshoot and settle,
//! hover dwell and typing cadence. No windows, no clocks — callers (pointer, browser, input) supply time and
//! points, so every rule here is unit-testable anywhere.
//!
//! The point is feel without latency: a glide is a curve a hand might make, and at the Fast preset nothing here
//! takes longer than the straight-line motion it replaced.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// How brisk Ottoman's hands feel. Balanced is the default and matches (slightly beats) the old straight-line
/// glide; Fast never adds net latency versus that motion; Deliberate is for watching/teaching.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Speed {
    Deliberate,
    #[default]
    Balanced,
    Fast,
}

impl Speed {
    pub const ALL: [Speed; 3] = [Speed::Deliberate, Speed::Balanced, Speed::Fast];

    pub fn label(self) -> &'static str {
        match self {
            Speed::Deliberate => "Deliberate",
            Speed::Balanced => "Balanced",
            Speed::Fast => "Fast",
        }
    }

    pub fn parse(name: &str) -> Speed {
        match name.trim().to_lowercase().as_str() {
            "deliberate" | "slow" => Speed::Deliberate,
            "fast" => Speed::Fast,
            _ => Speed::Balanced,
        }
    }

    /// Multiplier on glide/travel durations.
    pub fn glide_factor(self) -> f32 {
        match self {
            Speed::Deliberate => 1.6,
            Speed::Balanced => 0.9,
            Speed::Fast => 0.45,
        }
    }

    /// How long the pointer rests on a hover-sensitive target before clicking. Fast barely pauses — the settle
    /// at the end of the curve is the dwell.
    pub fn hover_dwell(self) -> Duration {
        match self {
            Speed::Deliberate => Duration::from_millis(320),
            Speed::Balanced => Duration::from_millis(140),
            Speed::Fast => Duration::from_millis(30),
        }
    }

    /// Pause after an action lands before the next one starts (menus opening, pages reacting).
    pub fn pacing(self) -> Duration {
        match self {
            Speed::Deliberate => Duration::from_millis(220),
            Speed::Balanced => Duration::from_millis(90),
            Speed::Fast => Duration::from_millis(25),
        }
    }

    /// Base per-character typing interval; actual gaps vary around it (see [`typing_delays`]).
    fn key_base_ms(self) -> f32 {
        match self {
            Speed::Deliberate => 55.0,
            Speed::Balanced => 28.0,
            Speed::Fast => 9.0,
        }
    }
}

/// Travel time for a glide of `dist` pixels at `speed`: quick for short hops, capped so long jumps never crawl.
/// Balanced is a touch quicker than the old 140–480 ms straight line; Fast is well under it at every distance.
pub fn travel(dist: f32, speed: Speed) -> Duration {
    let base = (120.0 + dist * 0.32).min(440.0);
    Duration::from_millis((base * speed.glide_factor()) as u64)
}

/// Cubic ease-in-out: slow start, fast middle, gentle arrival.
pub fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 { 4.0 * t * t * t } else { 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0 }
}

/// A hand-like path from `from` to `to` as a cubic Bézier: the control points bow out perpendicular to the
/// direction of travel (more for longer journeys, almost straight for short hops), and the last stretch
/// overshoots the target by a couple of pixels before settling exactly on it. `seed` picks the bow side and
/// amount so repeated journeys don't trace the identical arc; pass something that varies per glide (e.g. a
/// counter). While dragging (`gentle`), there is no overshoot — dropping matters more than flourish.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Path {
    pub from: (f32, f32),
    pub c1: (f32, f32),
    pub c2: (f32, f32),
    pub to: (f32, f32),
    /// Overshoot distance past the target along the approach direction, in pixels (0 when gentle/short).
    pub overshoot: f32,
}

pub fn path(from: (f32, f32), to: (f32, f32), seed: u64, gentle: bool) -> Path {
    let (dx, dy) = (to.0 - from.0, to.1 - from.1);
    let dist = dx.hypot(dy);
    if dist < 1.0 {
        return Path { from, c1: from, c2: to, to, overshoot: 0.0 };
    }
    let (ux, uy) = (dx / dist, dy / dist);
    let (px, py) = (-uy, ux); // perpendicular
    // Deterministic pseudo-random in [0, 1) from the seed, so tests and replays are stable.
    let r = ((seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as f32) / (1u64 << 24) as f32;
    let side = if r < 0.5 { -1.0 } else { 1.0 };
    // Bow grows with distance but saturates; short hops stay nearly straight.
    let bow = side * (dist * 0.14).min(90.0) * (0.55 + 0.45 * (r * 2.0).fract());
    let c1 = (from.0 + dx * 0.28 + px * bow * 0.7, from.1 + dy * 0.28 + py * bow * 0.7);
    let c2 = (from.0 + dx * 0.74 + px * bow, from.1 + dy * 0.74 + py * bow);
    let overshoot = if gentle || dist < 60.0 { 0.0 } else { (dist * 0.012).clamp(2.0, 7.0) };
    Path { from, c1, c2, to, overshoot }
}

impl Path {
    /// Point at progress `t` in [0, 1] (already eased by the caller, or pass raw t and use [`Path::at_eased`]).
    /// The endpoint is exact: at t=1 the pointer is on the target, never past it.
    pub fn at(&self, t: f32) -> (f32, f32) {
        let t = t.clamp(0.0, 1.0);
        if t >= 1.0 {
            return self.to;
        }
        let (u, v) = (1.0 - t, t);
        let (a, b, c, d) = (u * u * u, 3.0 * u * u * v, 3.0 * u * v * v, v * v * v);
        let mut x = a * self.from.0 + b * self.c1.0 + c * self.c2.0 + d * self.to.0;
        let mut y = a * self.from.1 + b * self.c1.1 + c * self.c2.1 + d * self.to.1;
        if self.overshoot > 0.0 {
            // A small bump past the target in the last fifth, settling back to exact at t=1.
            let (dx, dy) = (self.to.0 - self.from.0, self.to.1 - self.from.1);
            let dist = dx.hypot(dy).max(1.0);
            let bump = if t > 0.8 { ((t - 0.8) / 0.2 * std::f32::consts::PI).sin() } else { 0.0 };
            x += dx / dist * self.overshoot * bump;
            y += dy / dist * self.overshoot * bump;
        }
        (x, y)
    }

    pub fn at_eased(&self, t: f32) -> (f32, f32) {
        self.at(ease(t))
    }

    /// Sampled points for dispatching synthetic mouse moves (CDP / real input), excluding the start and
    /// including the exact target. Step count scales with distance and speed: Fast sends fewer, larger steps.
    pub fn samples(&self, speed: Speed) -> Vec<(f32, f32)> {
        let dist = (self.to.0 - self.from.0).hypot(self.to.1 - self.from.1);
        let per_step = match speed {
            Speed::Deliberate => 26.0,
            Speed::Balanced => 40.0,
            Speed::Fast => 80.0,
        };
        let steps = ((dist / per_step).round() as usize).clamp(4, 22);
        (1..=steps).map(|i| self.at_eased(i as f32 / steps as f32)).collect()
    }
}

/// Inter-key delays for typing `chars` characters: variable like a person's (word boundaries and punctuation
/// pause a little), faster overall for long text so a paragraph never crawls, and at Fast close to instant.
/// Deterministic given the text length and seed. Returns one delay per character (the pause *before* it,
/// first is zero). Passwords never reach here — they are hard-blocked before typing.
pub fn typing_delays(chars: usize, speed: Speed, seed: u64) -> Vec<Duration> {
    if chars == 0 {
        return Vec::new();
    }
    // Long text types faster per character: a 500-char paste-like message should take seconds, not half a minute.
    let length_factor = if chars <= 40 {
        1.0
    } else if chars <= 160 {
        0.55
    } else if chars <= 600 {
        0.3
    } else {
        0.16
    };
    let base = speed.key_base_ms() * length_factor;
    let mut state = seed ^ 0xA076_1D64_78BD_642F;
    (0..chars)
        .map(|i| {
            if i == 0 {
                return Duration::ZERO;
            }
            // xorshift: cheap deterministic variation in [0.45, 1.65).
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let r = ((state >> 40) as f32) / (1u64 << 24) as f32;
            Duration::from_millis((base * (0.45 + r * 1.2)) as u64)
        })
        .collect()
}

/// Total time typing `chars` characters would take — for budgeting and tests.
pub fn typing_total(chars: usize, speed: Speed) -> Duration {
    typing_delays(chars, speed, 1).into_iter().sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_labels_and_parse() {
        assert_eq!(Speed::default(), Speed::Balanced);
        assert_eq!(Speed::parse("fast"), Speed::Fast);
        assert_eq!(Speed::parse(" Deliberate "), Speed::Deliberate);
        assert_eq!(Speed::parse("whatever"), Speed::Balanced);
        assert_eq!(serde_json::to_string(&Speed::Fast).unwrap(), "\"fast\"");
        assert_eq!(serde_json::from_str::<Speed>("\"deliberate\"").unwrap(), Speed::Deliberate);
    }

    #[test]
    fn fast_never_slower_than_old_glide() {
        // The old straight-line travel was (140 + dist*0.35).min(480) ms.
        for dist in [0.0f32, 50.0, 200.0, 600.0, 1500.0, 4000.0] {
            let old = (140.0 + dist * 0.35).min(480.0) as u64;
            assert!(travel(dist, Speed::Fast).as_millis() as u64 <= old, "fast at {dist}");
            assert!(travel(dist, Speed::Balanced).as_millis() as u64 <= old, "balanced at {dist}");
            assert!(travel(dist, Speed::Deliberate) > travel(dist, Speed::Balanced));
        }
        assert!(travel(100.0, Speed::Balanced) < travel(900.0, Speed::Balanced));
    }

    #[test]
    fn path_is_curved_and_lands_exactly() {
        let p = path((0.0, 0.0), (600.0, 0.0), 7, false);
        assert_eq!(p.at(0.0), (0.0, 0.0));
        assert_eq!(p.at(1.0), (600.0, 0.0));
        // Midway it has bowed off the straight line.
        assert!(p.at(0.5).1.abs() > 8.0, "bow {}", p.at(0.5).1);
        // Overshoot: just before arrival it is a hair past the target along travel, then settles exact.
        assert!(p.overshoot > 0.0);
        let near = p.at(0.93);
        assert!(near.0 > 560.0 && near.0 < 612.0, "near {near:?}");
        // Short hops are nearly straight with no overshoot; gentle (drag) never overshoots.
        let hop = path((0.0, 0.0), (30.0, 0.0), 7, false);
        assert_eq!(hop.overshoot, 0.0);
        assert!(hop.at(0.5).1.abs() < 3.0);
        assert_eq!(path((0.0, 0.0), (900.0, 300.0), 3, true).overshoot, 0.0);
        // Different seeds bow differently (not one memorised arc).
        let a = path((0.0, 0.0), (600.0, 0.0), 1, false).at(0.5).1;
        let b = path((0.0, 0.0), (600.0, 0.0), 2, false).at(0.5).1;
        assert!((a - b).abs() > 1.0, "{a} vs {b}");
    }

    #[test]
    fn samples_end_on_target_and_scale_with_speed() {
        let p = path((10.0, 10.0), (810.0, 410.0), 5, false);
        for speed in Speed::ALL {
            let s = p.samples(speed);
            assert_eq!(*s.last().unwrap(), (810.0, 410.0));
            assert!(s.len() >= 4);
        }
        assert!(p.samples(Speed::Fast).len() < p.samples(Speed::Deliberate).len());
        assert!(Speed::Fast.hover_dwell() < Speed::Balanced.hover_dwell());
        assert!(Speed::Fast.pacing() < Speed::Deliberate.pacing());
    }

    #[test]
    fn typing_cadence_varies_and_long_text_stays_quick() {
        let d = typing_delays(60, Speed::Balanced, 42);
        assert_eq!(d.len(), 60);
        assert_eq!(d[0], Duration::ZERO);
        assert!(d.iter().any(|x| *x != d[1]), "delays should vary");
        assert!(typing_total(20, Speed::Fast) < typing_total(20, Speed::Balanced));
        assert!(typing_total(20, Speed::Balanced) < typing_total(20, Speed::Deliberate));
        // A long message at Balanced finishes in a few seconds, not half a minute.
        assert!(typing_total(600, Speed::Balanced) < Duration::from_secs(6), "{:?}", typing_total(600, Speed::Balanced));
        assert!(typing_total(600, Speed::Fast) < Duration::from_secs(2));
        assert!(typing_delays(0, Speed::Fast, 1).is_empty());
    }
}
