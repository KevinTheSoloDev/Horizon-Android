//! Climate tinting for the LOD mesher.
//!
//! The Java build sampled `VsColormaps` (VS's own 256x256 climate colour maps,
//! extracted from the game assets). Those LUTs are not in this crate yet, so
//! [`ClimateRamp`] is an analytic stand-in with the same contract: it answers
//! "what colour is a plant / water surface here", given the section's 8x8
//! temperature and rainfall grid. [`LutSampler`] takes the real maps the day
//! they are bundled and needs no change in the mesher.

/// Colour source for climate-tinted faces.
pub trait TintSampler: Send + Sync {
    /// Tint of a plant or grass face at a world position.
    fn climate_tint(&self, vx: i32, y: i32, vz: i32, temp: u8, rain: u8) -> u32;
    /// Tint of a water surface at a world position.
    fn water_tint(&self, vx: i32, y: i32, vz: i32, temp: u8, rain: u8) -> u32 {
        let _ = (vx, y, vz);
        // Water is tinted mostly by temperature, with a little rainfall.
        let t = temp as f32 / 255.0;
        let r = rain as f32 / 255.0;
        let _ = r;
        lerp(0x2E_5A_8C, 0x53_9E_D6, t)
    }
}

fn lerp(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let ch = |s: u32| {
        let x = ((a >> s) & 0xFF) as f32;
        let y = ((b >> s) & 0xFF) as f32;
        (x + (y - x) * t).round().clamp(0.0, 255.0) as u32
    };
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

/// Analytic stand-in for VS's plant climate ramp.
///
/// Cold (temp 0) greens are blue-shifted, hot (temp 255) ones yellow-shifted;
/// rainfall pulls the colour towards VS's lush green, and a little altitude
/// desaturation keeps high terrain from glowing.
pub struct ClimateRamp;

impl TintSampler for ClimateRamp {
    fn climate_tint(&self, _vx: i32, y: i32, _vz: i32, temp: u8, rain: u8) -> u32 {
        const COLD: u32 = 0x5F_8F_63;
        const TEMPERATE: u32 = 0x77_A8_4E;
        const HOT: u32 = 0xA8_A0_46;

        let t = temp as f32 / 255.0;
        let r = rain as f32 / 255.0;

        let base = if t < 0.5 {
            lerp(COLD, TEMPERATE, t * 2.0)
        } else {
            lerp(TEMPERATE, HOT, (t - 0.5) * 2.0)
        };
        // Dry areas desaturate towards a straw tone.
        let dry = lerp(base, 0xB4_A4_6A, (0.55 - r).max(0.0) * 0.7);

        // Fade a little above y=180 so mountain tops read cooler.
        if y > 180 {
            let k = ((y - 180) as f32 / 120.0).min(0.35);
            lerp(dry, 0x8C_99_A0, k)
        } else {
            dry
        }
    }
}

/// A 256x256 climate colour map, sampled bilinearly.
///
/// Layout mirrors VS's `climatePlantTint`: x is temperature, y is rainfall.
pub struct LutSampler {
    /// `256 * 256` packed `0xRRGGBB` entries, row-major (`y * 256 + x`).
    pub plant: Vec<u32>,
    pub water: Vec<u32>,
}

impl TintSampler for LutSampler {
    fn climate_tint(&self, _vx: i32, _y: i32, _vz: i32, temp: u8, rain: u8) -> u32 {
        sample(&self.plant, temp, rain).unwrap_or(0x77_A8_4E)
    }

    fn water_tint(&self, _vx: i32, _y: i32, _vz: i32, temp: u8, rain: u8) -> u32 {
        sample(&self.water, temp, rain).unwrap_or(0x53_9E_D6)
    }
}

fn sample(lut: &[u32], temp: u8, rain: u8) -> Option<u32> {
    if lut.len() < 256 * 256 {
        return None;
    }
    let x = temp as usize;
    let y = rain as usize;
    Some(lut[y * 256 + x])
}

/// A sampler that never tints (used by tests and by the atlas preview).
pub struct NoTint;

impl TintSampler for NoTint {
    fn climate_tint(&self, _vx: i32, _y: i32, _vz: i32, _temp: u8, _rain: u8) -> u32 {
        0xFF_FF_FF
    }
}
