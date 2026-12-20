//! Ottoman's visual theme: dark glass surfaces, soft borders and the brand teal, shared by the orb, panel,
//! approval card, annotation overlay, pointer and Settings so every surface feels like one product.
//! Colours are 0xRRGGBB; the pure helpers here are unit-tested (contrast, mixing) without a window.

/// Brand teal (the orb, pointer and primary actions) and its darker shade for pressed/gradient ends.
pub const TEAL: u32 = 0x14B8A6;
pub const TEAL_DARK: u32 = 0x0F766E;
pub const TEAL_BRIGHT: u32 = 0x2DD4BF;
/// Dark glass: page background, raised card, and the slightly lighter field fill inside cards.
pub const BG: u32 = 0x0B1220;
pub const CARD: u32 = 0x131E30;
pub const FIELD: u32 = 0x0E1A2B;
pub const SIDEBAR: u32 = 0x08101C;
/// Hairline border on glass surfaces.
pub const LINE: u32 = 0x24344D;
/// Primary and secondary text on dark glass.
pub const INK: u32 = 0xF8FAFC;
pub const MUTED: u32 = 0x94A3B8;
/// Switch/track colour when off.
pub const OFF: u32 = 0x334155;
/// On-screen marks, Skydive-style: neutral and content-first. Ottoman's pointer arrow and the ink on
/// light bubbles; the near-white paper of reply/label bubbles.
pub const DOT: u32 = 0x111111;
pub const PAPER: u32 = 0xF7F7F8;
/// Light surfaces (Skydive-style Settings, pill and bubbles): page, side rail, hairline, field, quiet text.
pub const PAGE: u32 = 0xF5F5F7;
pub const RAIL: u32 = 0xECECF0;
pub const HAIR: u32 = 0xE2E2E7;
pub const WELL: u32 = 0xF1F1F4;
pub const QUIET: u32 = 0x5F6673;
/// Semantic accents (approval amber, error red) — sparing, never the brand.
pub const AMBER: u32 = 0xF59E0B;
pub const RED: u32 = 0xEF4444;

/// 0xRRGGBB as linear-ish [r, g, b] in 0..1 for the software renderers.
pub fn rgb(hex: u32) -> [f32; 3] {
    [((hex >> 16) & 255) as f32 / 255.0, ((hex >> 8) & 255) as f32 / 255.0, (hex & 255) as f32 / 255.0]
}

/// Blend two colours; `t` is clamped so callers can pass eased animation values safely.
pub fn mix(a: u32, b: u32, t: f32) -> [f32; 3] {
    let (a, b, t) = (rgb(a), rgb(b), t.clamp(0.0, 1.0));
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
}

/// WCAG relative luminance, for checking text stays readable on glass.
pub fn luminance(hex: u32) -> f32 {
    let lin = |c: f32| if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) };
    let [r, g, b] = rgb(hex);
    0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
}

/// WCAG contrast ratio between two colours (1.0 = identical, 21.0 = black on white).
pub fn contrast(a: u32, b: u32) -> f32 {
    let (hi, lo) = {
        let (x, y) = (luminance(a), luminance(b));
        if x >= y { (x, y) } else { (y, x) }
    };
    (hi + 0.05) / (lo + 0.05)
}

/// Eased 0..1 for fade/slide transitions (smoothstep: slow at both ends, like Skydive's panel).
pub fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_readable_on_glass() {
        assert!(contrast(INK, BG) > 12.0, "primary text {}", contrast(INK, BG));
        assert!(contrast(INK, CARD) > 10.0);
        assert!(contrast(MUTED, CARD) > 4.5, "secondary text {}", contrast(MUTED, CARD));
        assert!(contrast(0xFFFFFF, TEAL_DARK) > 4.5, "white on primary button");
        assert!(contrast(TEAL_BRIGHT, BG) > 4.5, "accent label on glass");
    }

    #[test]
    fn text_is_readable_on_light_surfaces() {
        for bg in [PAGE, RAIL, WELL, 0xFFFFFF] {
            assert!(contrast(DOT, bg) > 12.0, "primary text on {bg:06X}");
            assert!(contrast(QUIET, bg) > 4.5, "secondary text on {bg:06X}: {}", contrast(QUIET, bg));
        }
        assert!(contrast(0xFFFFFF, DOT) > 12.0, "white on the black Save button");
    }

    #[test]
    fn mix_and_ease_are_bounded() {
        for (got, want) in [(mix(TEAL, BG, 0.0), rgb(TEAL)), (mix(TEAL, BG, 1.0), rgb(BG)), (mix(TEAL, BG, 9.0), rgb(BG))] {
            for i in 0..3 {
                assert!((got[i] - want[i]).abs() < 1e-6, "mix endpoint/clamp");
            }
        }
        assert_eq!(ease(0.0), 0.0);
        assert_eq!(ease(1.0), 1.0);
        assert!((ease(0.5) - 0.5).abs() < 1e-6);
        assert!(ease(0.25) < 0.25 && ease(0.75) > 0.75, "slow at both ends");
    }
}
