use super::{MAX_CHANNELS, PcmBlock};
use crate::core::types::TrackSource;
use lofty::file::TaggedFileExt;
use lofty::probe::Probe;
use lofty::tag::ItemKey;
use std::path::{Path, PathBuf};

const TARGET_RMS: f32 = 0.1585; // ~ -16 dBFS
const NOISE_GATE_RMS: f32 = 0.0056; // ~ -45 dBFS
const MIN_GAIN: f32 = 0.35;
const MAX_GAIN: f32 = 2.20;
const SOFT_LIMIT_THRESHOLD: f32 = 0.95;

pub fn parse_replaygain_db(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    let num_str = trimmed
        .strip_suffix("dB")
        .or_else(|| trimmed.strip_suffix("db"))
        .or_else(|| trimmed.strip_suffix("DB"))
        .unwrap_or(trimmed)
        .trim();
    let db: f32 = num_str.parse().ok()?;
    db.is_finite().then_some(db.clamp(-24.0, 24.0))
}

pub fn replaygain_linear_from_strings(gain_str: Option<&str>, peak_str: Option<&str>) -> Option<f32> {
    let db = parse_replaygain_db(gain_str?)?;
    let mut linear = 10_f32.powf(db / 20.0).clamp(0.1, 4.0);
    if let Some(peak) = peak_str
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|p| p.is_finite() && *p > 0.0)
    {
        linear = linear.min(0.98 / peak);
    }
    Some(linear)
}

pub fn read_replaygain_linear(path: &Path) -> Option<f32> {
    let tagged = Probe::open(path).ok()?.read().ok()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
    let gain_str = tag
        .get_string(ItemKey::ReplayGainTrackGain)
        .or_else(|| tag.get_string(ItemKey::ReplayGainAlbumGain));
    let peak_str = tag
        .get_string(ItemKey::ReplayGainTrackPeak)
        .or_else(|| tag.get_string(ItemKey::ReplayGainAlbumPeak));
    replaygain_linear_from_strings(gain_str, peak_str)
}

pub struct VolumeNormalizer {
    enabled: bool,
    sample_rate: u32,
    channels: usize,
    local_path: Option<PathBuf>,
    static_gain: Option<f32>,
    agc_gain: f32,
}

impl VolumeNormalizer {
    pub fn new(sample_rate: u32, channels: usize, enabled: bool) -> Self {
        Self {
            enabled,
            sample_rate: sample_rate.max(8_000),
            channels: channels.clamp(1, MAX_CHANNELS),
            local_path: None,
            static_gain: None,
            agc_gain: 1.0,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            self.agc_gain = 1.0;
            if enabled && self.static_gain.is_none() {
                self.static_gain = self.local_path.as_deref().and_then(read_replaygain_linear);
            }
        }
    }

    pub fn set_format(&mut self, sample_rate: u32, channels: usize) {
        self.sample_rate = sample_rate.max(8_000);
        self.channels = channels.clamp(1, MAX_CHANNELS);
    }

    pub fn on_track_open(&mut self, source: &TrackSource) {
        self.local_path = match source {
            TrackSource::Local(path) => Some(path.clone()),
            _ => None,
        };
        self.static_gain = if self.enabled {
            self.local_path.as_deref().and_then(read_replaygain_linear)
        } else {
            None
        };
        self.agc_gain = 1.0;
    }

    pub fn reset(&mut self) {
        self.agc_gain = 1.0;
    }

    pub fn process_block(&mut self, block: &mut PcmBlock) {
        if !self.enabled || block.valid_frames == 0 {
            return;
        }
        let ch_count = self.channels;
        if let Some(gain) = self.static_gain {
            for frame in 0..block.valid_frames {
                for ch in 0..ch_count {
                    let idx = frame * MAX_CHANNELS + ch;
                    block.samples[idx] = soft_limit(block.samples[idx] * gain);
                }
            }
            return;
        }

        let mut sum_sq = 0.0_f64;
        let count = block.valid_frames * ch_count;
        for frame in 0..block.valid_frames {
            for ch in 0..ch_count {
                let s = f64::from(block.samples[frame * MAX_CHANNELS + ch]);
                sum_sq += s * s;
            }
        }
        let rms = (sum_sq / count as f64).sqrt() as f32;
        let start_gain = self.agc_gain;
        let end_gain = if rms > NOISE_GATE_RMS {
            let desired = (TARGET_RMS / rms).clamp(MIN_GAIN, MAX_GAIN);
            let dt = block.valid_frames as f32 / self.sample_rate as f32;
            let tau = if desired < self.agc_gain { 0.45 } else { 2.2 };
            let alpha = 1.0 - (-dt / tau).exp();
            self.agc_gain + (desired - self.agc_gain) * alpha
        } else {
            self.agc_gain
        };
        self.agc_gain = end_gain;

        let frames_f = block.valid_frames.max(1) as f32;
        for frame in 0..block.valid_frames {
            let t = (frame + 1) as f32 / frames_f;
            let gain = start_gain + (end_gain - start_gain) * t;
            for ch in 0..ch_count {
                let idx = frame * MAX_CHANNELS + ch;
                block.samples[idx] = soft_limit(block.samples[idx] * gain);
            }
        }
    }
}

#[inline]
fn soft_limit(sample: f32) -> f32 {
    if !sample.is_finite() {
        0.0
    } else if sample.abs() > SOFT_LIMIT_THRESHOLD {
        SOFT_LIMIT_THRESHOLD * (sample / SOFT_LIMIT_THRESHOLD).tanh()
    } else {
        sample
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::audio::BLOCK_FRAMES;

    fn sine_block(amp: f32, sample_rate: u32, offset: usize) -> PcmBlock {
        let mut block = PcmBlock {
            valid_frames: BLOCK_FRAMES,
            ..PcmBlock::default()
        };
        for i in 0..BLOCK_FRAMES {
            let t = (offset + i) as f32 / sample_rate as f32;
            let v = amp * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
            block.samples[i * MAX_CHANNELS] = v;
            block.samples[i * MAX_CHANNELS + 1] = v;
        }
        block
    }

    fn rms(block: &PcmBlock) -> f32 {
        let mut sum = 0.0_f64;
        for i in 0..block.valid_frames {
            let s = f64::from(block.samples[i * MAX_CHANNELS]);
            sum += s * s;
        }
        (sum / block.valid_frames as f64).sqrt() as f32
    }

    #[test]
    fn bypass_is_bit_exact() {
        let orig = sine_block(0.5, 48_000, 0);
        let mut copy = orig.clone();
        let mut norm = VolumeNormalizer::new(48_000, 2, false);
        norm.process_block(&mut copy);
        assert_eq!(copy.samples, orig.samples);
    }

    #[test]
    fn parse_replaygain_db_and_peak_clamp() {
        let g1 = replaygain_linear_from_strings(Some("-6.02 dB"), Some("0.90")).unwrap();
        assert!((g1 - 0.5).abs() < 0.02);
        let g_clamped = replaygain_linear_from_strings(Some("+6.0 dB"), Some("0.98")).unwrap();
        assert!((g_clamped - 1.0).abs() < 0.01);
        assert_eq!(parse_replaygain_db("invalid"), None);
    }

    #[test]
    fn agc_attenuates_loud_signal_and_boosts_quiet_signal_without_clipping() {
        let mut loud_norm = VolumeNormalizer::new(48_000, 2, true);
        let mut loud_last = PcmBlock::default();
        for chunk in 0..200 {
            let mut b = sine_block(0.95, 48_000, chunk * BLOCK_FRAMES);
            loud_norm.process_block(&mut b);
            assert!(b.samples.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
            loud_last = b;
        }
        assert!(rms(&loud_last) < 0.35);

        let mut quiet_norm = VolumeNormalizer::new(48_000, 2, true);
        let mut quiet_last = PcmBlock::default();
        for chunk in 0..700 {
            let mut b = sine_block(0.05, 48_000, chunk * BLOCK_FRAMES);
            quiet_norm.process_block(&mut b);
            assert!(b.samples.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
            quiet_last = b;
        }
        assert!(rms(&quiet_last) > 0.06);
    }
}
