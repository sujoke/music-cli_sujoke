use super::{MAX_CHANNELS, PcmBlock};

pub const EQ_BANDS: usize = 5;
pub const EQ_FREQS_HZ: [f32; EQ_BANDS] = [60.0, 230.0, 910.0, 3600.0, 12000.0];
pub const EQ_LABELS: [&str; EQ_BANDS] = ["60 Гц", "230 Гц", "910 Гц", "3.6 кГц", "12 кГц"];
pub const EQ_MIN_DB: i8 = -12;
pub const EQ_MAX_DB: i8 = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EqPreset {
    Off,
    BassBoost,
    Vocal,
    Electronic,
    Rock,
    Soft,
}

impl EqPreset {
    pub const ALL: [Self; 6] = [
        Self::Off,
        Self::BassBoost,
        Self::Vocal,
        Self::Electronic,
        Self::Rock,
        Self::Soft,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Выкл",
            Self::BassBoost => "Бас+",
            Self::Vocal => "Вокал",
            Self::Electronic => "Электроника",
            Self::Rock => "Рок",
            Self::Soft => "Мягкий",
        }
    }

    pub fn gains(self) -> [i8; EQ_BANDS] {
        match self {
            Self::Off => [0, 0, 0, 0, 0],
            Self::BassBoost => [6, 4, 0, 1, 2],
            Self::Vocal => [-2, 0, 4, 3, 1],
            Self::Electronic => [5, 2, -1, 3, 5],
            Self::Rock => [4, 2, -1, 3, 4],
            Self::Soft => [-2, 1, 2, 0, -2],
        }
    }

    pub fn from_state(enabled: bool, gains: [i8; EQ_BANDS]) -> Option<Self> {
        if !enabled {
            return Some(Self::Off);
        }
        Self::ALL
            .into_iter()
            .filter(|&p| p != Self::Off)
            .find(|&p| p.gains() == gains)
    }

    pub fn display_name(enabled: bool, gains: [i8; EQ_BANDS]) -> &'static str {
        Self::from_state(enabled, gains).map_or("Свой", Self::label)
    }

    pub fn cycle(enabled: bool, gains: [i8; EQ_BANDS], delta: isize) -> (bool, [i8; EQ_BANDS]) {
        let cur = Self::from_state(enabled, gains).and_then(|preset| {
            Self::ALL
                .iter()
                .position(|&candidate| candidate == preset)
        });
        let len = Self::ALL.len() as isize;
        let next_idx = match cur {
            Some(i) => (i as isize + delta).rem_euclid(len) as usize,
            None => {
                if delta >= 0 {
                    1
                } else {
                    0
                }
            }
        };
        let next = Self::ALL[next_idx];
        (next != Self::Off, next.gains())
    }
}

#[derive(Clone, Copy, Default)]
struct BiquadCoeffs {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    active: bool,
}

impl BiquadCoeffs {
    fn from_band(band: usize, sample_rate: u32, gain_db: i8) -> Self {
        if gain_db == 0 || sample_rate < 8_000 {
            return Self::default();
        }
        let fs = f64::from(sample_rate);
        let f0 = f64::from(EQ_FREQS_HZ[band]).min(fs * 0.45);
        let a = 10_f64.powf(f64::from(gain_db) / 40.0);
        let w0 = 2.0 * std::f64::consts::PI * f0 / fs;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();

        let (b0, b1, b2, a0, a1, a2) = match band {
            0 => {
                let beta = 2.0 * a.sqrt() * sin_w0 * std::f64::consts::FRAC_1_SQRT_2;
                (
                    a * ((a + 1.0) - (a - 1.0) * cos_w0 + beta),
                    2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0),
                    a * ((a + 1.0) - (a - 1.0) * cos_w0 - beta),
                    (a + 1.0) + (a - 1.0) * cos_w0 + beta,
                    -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0),
                    (a + 1.0) + (a - 1.0) * cos_w0 - beta,
                )
            }
            4 => {
                let beta = 2.0 * a.sqrt() * sin_w0 * std::f64::consts::FRAC_1_SQRT_2;
                (
                    a * ((a + 1.0) + (a - 1.0) * cos_w0 + beta),
                    -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0),
                    a * ((a + 1.0) + (a - 1.0) * cos_w0 - beta),
                    (a + 1.0) - (a - 1.0) * cos_w0 + beta,
                    2.0 * ((a - 1.0) - (a + 1.0) * cos_w0),
                    (a + 1.0) - (a - 1.0) * cos_w0 - beta,
                )
            }
            _ => {
                let q = 1.0;
                let alpha = sin_w0 / (2.0 * q);
                (
                    1.0 + alpha * a,
                    -2.0 * cos_w0,
                    1.0 - alpha * a,
                    1.0 + alpha / a,
                    -2.0 * cos_w0,
                    1.0 - alpha / a,
                )
            }
        };

        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            active: true,
        }
    }
}

pub struct Equalizer {
    sample_rate: u32,
    channels: usize,
    enabled: bool,
    gains_db: [i8; EQ_BANDS],
    preamp: f32,
    coeffs: [BiquadCoeffs; EQ_BANDS],
    state: [[[f64; 2]; MAX_CHANNELS]; EQ_BANDS],
}

impl Equalizer {
    pub fn new(sample_rate: u32, channels: usize, enabled: bool, gains_db: [i8; EQ_BANDS]) -> Self {
        let mut eq = Self {
            sample_rate,
            channels: channels.clamp(1, MAX_CHANNELS),
            enabled,
            gains_db,
            preamp: 1.0,
            coeffs: [BiquadCoeffs::default(); EQ_BANDS],
            state: [[[0.0; 2]; MAX_CHANNELS]; EQ_BANDS],
        };
        eq.recompute();
        eq
    }

    pub fn set_params(&mut self, enabled: bool, gains_db: [i8; EQ_BANDS]) {
        let clamped = gains_db.map(|g| g.clamp(EQ_MIN_DB, EQ_MAX_DB));
        if self.enabled == enabled && self.gains_db == clamped {
            return;
        }
        let was_bypassed = self.is_bypassed();
        self.enabled = enabled;
        self.gains_db = clamped;
        self.recompute();
        if was_bypassed && !self.is_bypassed() {
            self.reset();
        }
    }

    pub fn set_format(&mut self, sample_rate: u32, channels: usize) {
        let channels = channels.clamp(1, MAX_CHANNELS);
        if self.sample_rate == sample_rate && self.channels == channels {
            return;
        }
        self.sample_rate = sample_rate;
        self.channels = channels;
        self.recompute();
        self.reset();
    }

    pub fn reset(&mut self) {
        self.state = [[[0.0; 2]; MAX_CHANNELS]; EQ_BANDS];
    }

    pub fn is_bypassed(&self) -> bool {
        !self.enabled || self.gains_db.iter().all(|&g| g == 0)
    }

    fn recompute(&mut self) {
        let max_boost = self.gains_db.iter().copied().max().unwrap_or(0);
        self.preamp = if max_boost > 0 {
            10_f32.powf(-(f32::from(max_boost)) * 0.45 / 20.0)
        } else {
            1.0
        };
        for band in 0..EQ_BANDS {
            self.coeffs[band] =
                BiquadCoeffs::from_band(band, self.sample_rate, self.gains_db[band]);
        }
    }

    pub fn process_block(&mut self, block: &mut PcmBlock) {
        if self.is_bypassed() || block.valid_frames == 0 {
            return;
        }
        let ch_count = self.channels;
        for frame in 0..block.valid_frames {
            for ch in 0..ch_count {
                let idx = frame * MAX_CHANNELS + ch;
                let mut x = f64::from(block.samples[idx] * self.preamp);
                for band in 0..EQ_BANDS {
                    let c = &self.coeffs[band];
                    if !c.active {
                        continue;
                    }
                    let [z1, z2] = &mut self.state[band][ch];
                    let y = c.b0 * x + *z1;
                    *z1 = c.b1 * x - c.a1 * y + *z2;
                    *z2 = c.b2 * x - c.a2 * y;
                    x = y;
                }
                let out = x as f32;
                block.samples[idx] = if out.is_finite() {
                    if out.abs() > 0.98 {
                        out.tanh()
                    } else {
                        out
                    }
                } else {
                    0.0
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::audio::BLOCK_FRAMES;

    fn sine_block(freq_hz: f32, sample_rate: u32, offset_frames: usize) -> PcmBlock {
        let mut block = PcmBlock {
            valid_frames: BLOCK_FRAMES,
            ..PcmBlock::default()
        };
        for i in 0..BLOCK_FRAMES {
            let t = (offset_frames + i) as f32 / sample_rate as f32;
            let v = 0.25 * (2.0 * std::f32::consts::PI * freq_hz * t).sin();
            block.samples[i * MAX_CHANNELS] = v;
            block.samples[i * MAX_CHANNELS + 1] = v;
        }
        block
    }

    fn rms(blocks: &[PcmBlock]) -> f32 {
        let mut sum = 0.0_f64;
        let mut count = 0usize;
        for b in blocks {
            for i in 0..b.valid_frames {
                let s = f64::from(b.samples[i * MAX_CHANNELS]);
                sum += s * s;
                count += 1;
            }
        }
        (sum / count as f64).sqrt() as f32
    }

    #[test]
    fn bypass_leaves_samples_bit_exact() {
        let orig = sine_block(440.0, 48_000, 0);
        let mut processed = orig.clone();
        let mut eq = Equalizer::new(48_000, 2, false, [6, 4, 0, 2, 3]);
        assert!(eq.is_bypassed());
        eq.process_block(&mut processed);
        assert_eq!(processed.samples, orig.samples);
    }

    #[test]
    fn bass_boost_amplifies_60hz_relative_to_1khz() {
        let measure = |freq: f32| {
            let mut eq = Equalizer::new(48_000, 2, true, [10, 0, 0, 0, 0]);
            let mut out = Vec::new();
            for chunk in 0..16 {
                let mut block = sine_block(freq, 48_000, chunk * BLOCK_FRAMES);
                eq.process_block(&mut block);
                if chunk >= 4 {
                    out.push(block);
                }
            }
            for b in &out {
                assert!(b.samples.iter().all(|s| s.is_finite()));
            }
            rms(&out)
        };
        let low = measure(30.0);
        let mid = measure(1000.0);
        assert!(
            low > mid * 2.5,
            "expected +10 dB bass shelf to boost 30Hz ({low}) vs 1kHz ({mid})"
        );
    }
}
