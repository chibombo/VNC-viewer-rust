//! Mac screens describe colours in a wider range (Display P3) than Windows assumes (sRGB).
//! Shown as they come, they look dull. This converts them.

use crate::decode::Rgba;

pub struct P3ToSrgb {
    /// Brightness curve undone, for each 8-bit value.
    linear: [f32; 256],
    /// Brightness curve applied, for 4096 steps from 0 to 1.
    curve: Vec<u8>,
}

impl Default for P3ToSrgb {
    fn default() -> Self {
        let linear = std::array::from_fn(|i| {
            let v = i as f32 / 255.0;
            if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
        });
        let curve = (0..=STEPS)
            .map(|i| {
                let v = i as f32 / STEPS as f32;
                let c = if v <= 0.0031308 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
                (c * 255.0).round() as u8
            })
            .collect();
        Self { linear, curve }
    }
}

const STEPS: usize = 16383;

impl P3ToSrgb {
    pub fn pixel(&self, p: Rgba) -> Rgba {
        // Greys are the same in both, and most of a desktop is grey.
        if p[0] == p[1] && p[1] == p[2] {
            return p;
        }
        let [r, g, b] = [0, 1, 2].map(|i| self.linear[p[i] as usize]);
        let out = |v: f32| self.curve[(v.clamp(0.0, 1.0) * STEPS as f32 + 0.5) as usize];
        [
            out(1.224_940_2 * r - 0.224_940_2 * g),
            out(-0.042_056_95 * r + 1.042_057 * g),
            out(-0.019_637_55 * r - 0.078_636_05 * g + 1.098_273_6 * b),
            p[3],
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_colours() {
        let c = P3ToSrgb::default();
        // Pure sRGB red is (234, 51, 35) in Display P3, so it must come back as pure red.
        let red = c.pixel([234, 51, 35, 255]);
        assert!(red[0] >= 254 && red[1] <= 4 && red[2] <= 4, "{red:?}");
        assert_eq!(c.pixel([255, 255, 255, 255]), [255; 4]);
        assert_eq!(c.pixel([128, 128, 128, 255]), [128, 128, 128, 255]);
    }

    #[test]
    fn near_greys_barely_move() {
        let c = P3ToSrgb::default();
        for v in 2..=253u8 {
            let out = c.pixel([v, v, v + 1, 255]);
            assert!(out[0].abs_diff(v) <= 1 && out[1].abs_diff(v) <= 1 && out[2].abs_diff(v + 1) <= 1);
        }
    }
}
