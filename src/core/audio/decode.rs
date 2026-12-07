use crate::core::audio::{BLOCK_FRAMES, MAX_CHANNELS, PcmBlock};
use crate::core::stream::http_source::RangeMediaSource;
use crate::core::stream::icy::LiveIcySource;
use crate::core::types::{Playable, SourceCapabilities, SourceFormatInfo, TrackId, TrackSource};
use audioadapter_buffers::direct::SequentialSliceOfVecs;
use crossbeam_channel::Sender;
use rubato::{
    Async, FixedAsync, Resampler, SincInterpolationParameters, SincInterpolationType,
    WindowFunction,
};
use std::collections::VecDeque;
use std::fs::File;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::codecs::registry::CodecRegistry;
use symphonia::core::common::Tier;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Time;
use symphonia_opus::OpusDecoder;

pub enum DecodeStep {
    Block(PcmBlock),
    Eof,
    Error(String),
}

pub struct TrackDecoder {
    track_id: TrackId,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    sym_track_id: u32,
    src_rate: u32,
    out_rate: u32,
    out_channels: usize,
    duration_ms: Option<u64>,
    seekable: bool,
    is_live: bool,
    source_format: SourceFormatInfo,

    // Scratch buffer for interleaved f32 samples from decoded packets
    decode_scratch: Vec<f32>,
    // Interleaved f32 buffer in source sample rate (already downmixed/upmixed to out_channels)
    src_queue: VecDeque<f32>,
    // Interleaved f32 buffer in output sample rate ready to emit in BLOCK_FRAMES chunks
    out_queue: VecDeque<f32>,

    resampler: Option<Async<f32>>,
    resampler_in_chunk: usize,
    resampler_in_buf: Vec<Vec<f32>>,
    resampler_out_buf: Vec<Vec<f32>>,

    emitted_out_frames: u64,
    base_ms: u64,
    first_block: bool,
    eof_reached: bool,
}

fn build_codec_registry() -> CodecRegistry {
    let mut reg = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut reg);
    reg.register_audio_decoder_at_tier::<OpusDecoder>(Tier::Fallback);
    reg
}

impl TrackDecoder {
    pub fn open(
        playable: &Playable,
        out_rate: u32,
        out_channels: u16,
        icy_title_tx: Option<Sender<String>>,
    ) -> Result<Self, String> {
        let mut hint = Hint::new();
        let (media_src, seekable, is_live, codec_fallback): (
            Box<dyn MediaSource>,
            bool,
            bool,
            String,
        ) = match &playable.source {
            TrackSource::Local(p) => {
                let file = File::open(p).map_err(|e| format!("{}: {e}", p.display()))?;
                let ext = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("AUDIO")
                    .to_string();
                if !ext.is_empty() {
                    hint.with_extension(&ext);
                }
                (Box::new(file), true, false, ext.to_ascii_uppercase())
            }
            TrackSource::HttpVod {
                url, ext, headers, ..
            } => {
                if let Some((cached_path, cached_ext)) =
                    crate::core::stream::audio_cache::parse_cache_url(url)
                {
                    let file = File::open(&cached_path)
                        .map_err(|_| crate::core::stream::http_source::EXPIRED_URL.to_string())?;
                    let use_ext = if !ext.is_empty() {
                        ext.as_str()
                    } else {
                        cached_ext.as_str()
                    };
                    hint.with_extension(use_ext);
                    (Box::new(file), true, false, use_ext.to_ascii_uppercase())
                } else {
                    let src = RangeMediaSource::open_streaming(url.clone(), headers.clone())
                        .map_err(|e| e.to_string())?;
                    let sk = src.is_seekable();
                    if !ext.is_empty() {
                        hint.with_extension(ext);
                    }
                    (Box::new(src), sk, false, ext.to_ascii_uppercase())
                }
            }
            TrackSource::LiveStream { url, .. } => {
                let src = LiveIcySource::open(url.clone(), icy_title_tx)?;
                let label = if let Some(ref mime) = src.mime_hint {
                    hint.mime_type(mime);
                    if mime.contains("aac") {
                        "AAC"
                    } else if mime.contains("ogg") {
                        "OGG"
                    } else if mime.contains("flac") {
                        "FLAC"
                    } else {
                        "MP3"
                    }
                } else {
                    "RADIO"
                };
                (Box::new(src), false, true, label.to_string())
            }
        };

        let mss = MediaSourceStream::new(media_src, Default::default());

        let format = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|e| {
                if !seekable && matches!(codec_fallback.as_str(), "M4A" | "MP4") {
                    format!("Для этого файла {codec_fallback} нужна перемотка. Сервер не поддерживает HTTP Range: {e}")
                } else {
                    format!("Формат не поддерживается: {e}")
                }
            })?;

        let track = format
            .default_track(TrackType::Audio)
            .or_else(|| {
                format
                    .tracks()
                    .iter()
                    .find(|t| t.codec_params.as_ref().and_then(|p| p.audio()).is_some())
            })
            .ok_or_else(|| "Аудиодорожка не найдена".to_string())?;

        let sym_track_id = track.id;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or_else(|| "Нет аудио-параметров кодека".to_string())?
            .clone();

        let src_rate = params.sample_rate.unwrap_or(44_100);
        let src_channels = params
            .channels
            .as_ref()
            .map(|c| c.count() as u16)
            .unwrap_or(2);
        let bit_depth = params.bits_per_sample.map(|b| b as u8);

        let duration_ms = if is_live {
            None
        } else {
            track
                .num_frames
                .map(|n| (n as u128 * 1000 / src_rate as u128) as u64)
                .or(playable.duration_ms)
        };

        let registry = build_codec_registry();
        let decoder = registry
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .map_err(|e| format!("Не удалось создать декодер: {e}"))?;

        let out_ch = (out_channels as usize).clamp(1, MAX_CHANNELS);

        let (resampler, resampler_in_chunk, resampler_in_buf, resampler_out_buf) = if src_rate
            != out_rate
        {
            let chunk = 512usize;
            let sinc_params = SincInterpolationParameters {
                sinc_len: 128,
                f_cutoff: 0.925,
                interpolation: SincInterpolationType::Cubic,
                oversampling_factor: 128,
                window: WindowFunction::BlackmanHarris2,
            };
            let ratio = out_rate as f64 / src_rate as f64;
            let r =
                Async::<f32>::new_sinc(ratio, 1.0, &sinc_params, chunk, out_ch, FixedAsync::Input)
                    .map_err(|e| format!("Ошибка создания ресемплера: {e}"))?;
            let in_b = vec![vec![0.0f32; chunk]; out_ch];
            let out_frames_max = r.output_frames_max();
            let out_b = vec![vec![0.0f32; out_frames_max]; out_ch];
            (Some(r), chunk, in_b, out_b)
        } else {
            (None, 0, Vec::new(), Vec::new())
        };

        Ok(Self {
            track_id: playable.track_id,
            format,
            decoder,
            sym_track_id,
            src_rate,
            out_rate,
            out_channels: out_ch,
            duration_ms,
            seekable,
            is_live,
            source_format: SourceFormatInfo {
                codec: codec_fallback,
                sample_rate: src_rate,
                channels: src_channels,
                bit_depth,
            },
            decode_scratch: Vec::with_capacity(8192),
            src_queue: VecDeque::with_capacity(8192),
            out_queue: VecDeque::with_capacity(8192),
            resampler,
            resampler_in_chunk,
            resampler_in_buf,
            resampler_out_buf,
            emitted_out_frames: 0,
            base_ms: 0,
            first_block: true,
            eof_reached: false,
        })
    }

    pub fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities {
            seekable: self.seekable,
            is_live: self.is_live,
            duration_ms: self.duration_ms,
        }
    }

    pub fn source_format(&self) -> &SourceFormatInfo {
        &self.source_format
    }

    pub fn seek_ms(&mut self, target_ms: u64) -> Result<u64, String> {
        let clamped_ms = match self.duration_ms {
            Some(dur) => target_ms.min(dur.saturating_sub(50)),
            None => target_ms,
        };
        let secs = (clamped_ms / 1000) as i64;
        let nanos = ((clamped_ms % 1000) * 1_000_000) as u32;
        let target_time = Time::try_new(secs, nanos)
            .ok_or_else(|| "Некорректная позиция перемотки".to_string())?;
        let _seeked = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time: target_time,
                    track_id: Some(self.sym_track_id),
                },
            )
            .map_err(|e| format!("{e}"))?;

        self.decoder.reset();
        self.src_queue.clear();
        self.out_queue.clear();
        if let Some(r) = self.resampler.as_mut() {
            r.reset();
        }
        self.eof_reached = false;
        self.emitted_out_frames = 0;

        self.base_ms = clamped_ms;
        Ok(self.base_ms)
    }

    pub fn next_block(&mut self, generation: u64) -> DecodeStep {
        let needed_samples = BLOCK_FRAMES * self.out_channels;

        while self.out_queue.len() < needed_samples && !self.eof_reached {
            match self.decode_one_packet() {
                Ok(true) => {}
                Ok(false) => {
                    self.eof_reached = true;
                    self.flush_resampler();
                    break;
                }
                Err(e) => return DecodeStep::Error(e),
            }
            self.pump_resampler();
        }

        if self.out_queue.is_empty() {
            return DecodeStep::Eof;
        }

        let take_samples = self.out_queue.len().min(needed_samples);
        let valid_frames = take_samples / self.out_channels;
        if valid_frames == 0 {
            return DecodeStep::Eof;
        }

        let start_ms =
            self.base_ms + (self.emitted_out_frames as u128 * 1000 / self.out_rate as u128) as u64;
        self.emitted_out_frames += valid_frames as u64;
        let end_ms =
            self.base_ms + (self.emitted_out_frames as u128 * 1000 / self.out_rate as u128) as u64;

        let mut block = PcmBlock {
            generation,
            track_id: self.track_id,
            start_ms,
            end_ms,
            valid_frames,
            is_track_start: self.first_block,
            is_track_end: false,
            transition: None,
            samples: [0.0; BLOCK_FRAMES * MAX_CHANNELS],
        };
        self.first_block = false;

        for i in 0..(valid_frames * self.out_channels) {
            block.samples[i] = self.out_queue.pop_front().unwrap_or(0.0);
        }

        DecodeStep::Block(block)
    }

    fn decode_one_packet(&mut self) -> Result<bool, String> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => return Ok(false),
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(false);
                }
                Err(SymError::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(e) => return Err(format!("Ошибка чтения пакета: {e}")),
            };

            if packet.track_id != self.sym_track_id {
                continue;
            }

            let decoded = match self.decoder.decode(&packet) {
                Ok(d) => d,
                Err(SymError::DecodeError(_)) => continue,
                Err(e) => return Err(format!("Ошибка декодирования: {e}")),
            };

            let spec = decoded.spec();
            let in_ch = spec.channels().count();
            let frames = decoded.frames();
            if frames == 0 || in_ch == 0 {
                continue;
            }

            let total = frames * in_ch;
            if self.decode_scratch.len() < total {
                self.decode_scratch.resize(total, 0.0);
            }
            decoded.copy_to_slice_interleaved(&mut self.decode_scratch[..total]);

            let target = if self.resampler.is_some() {
                &mut self.src_queue
            } else {
                &mut self.out_queue
            };

            for f in 0..frames {
                let base = f * in_ch;
                if self.out_channels == 2 {
                    match in_ch {
                        1 => {
                            let s = self.decode_scratch[base];
                            target.push_back(s);
                            target.push_back(s);
                        }
                        2 => {
                            target.push_back(self.decode_scratch[base]);
                            target.push_back(self.decode_scratch[base + 1]);
                        }
                        _ => {
                            target.push_back(self.decode_scratch[base]);
                            target.push_back(self.decode_scratch[base + 1]);
                        }
                    }
                } else {
                    let mut sum = 0.0f32;
                    for c in 0..in_ch {
                        sum += self.decode_scratch[base + c];
                    }
                    target.push_back(sum / in_ch as f32);
                }
            }

            return Ok(true);
        }
    }

    fn pump_resampler(&mut self) {
        let Some(resampler) = self.resampler.as_mut() else {
            return;
        };
        let chunk = self.resampler_in_chunk;
        let ch = self.out_channels;

        while self.src_queue.len() >= chunk * ch {
            for f in 0..chunk {
                for c in 0..ch {
                    self.resampler_in_buf[c][f] = self.src_queue.pop_front().unwrap_or(0.0);
                }
            }
            if let (Ok(in_adapter), Ok(mut out_adapter)) = (
                SequentialSliceOfVecs::new(&self.resampler_in_buf, ch, chunk),
                SequentialSliceOfVecs::new_mut(
                    &mut self.resampler_out_buf,
                    ch,
                    resampler.output_frames_max(),
                ),
            ) {
                if let Ok((_, out_frames)) =
                    resampler.process_into_buffer(&in_adapter, &mut out_adapter, None)
                {
                    for f in 0..out_frames {
                        for c in 0..ch {
                            self.out_queue.push_back(self.resampler_out_buf[c][f]);
                        }
                    }
                }
            }
        }
    }

    fn flush_resampler(&mut self) {
        let Some(resampler) = self.resampler.as_mut() else {
            return;
        };
        let ch = self.out_channels;
        let rem_frames = self.src_queue.len() / ch;
        if rem_frames == 0 {
            return;
        }
        let chunk = self.resampler_in_chunk;
        for c in 0..ch {
            self.resampler_in_buf[c].fill(0.0);
        }
        for f in 0..rem_frames.min(chunk) {
            for c in 0..ch {
                self.resampler_in_buf[c][f] = self.src_queue.pop_front().unwrap_or(0.0);
            }
        }
        if let (Ok(in_adapter), Ok(mut out_adapter)) = (
            SequentialSliceOfVecs::new(&self.resampler_in_buf, ch, chunk),
            SequentialSliceOfVecs::new_mut(
                &mut self.resampler_out_buf,
                ch,
                resampler.output_frames_max(),
            ),
        ) {
            if let Ok((_, out_frames)) =
                resampler.process_into_buffer(&in_adapter, &mut out_adapter, None)
            {
                let expected = ((rem_frames as f64) * (self.out_rate as f64 / self.src_rate as f64))
                    .ceil() as usize;
                for f in 0..out_frames.min(expected) {
                    for c in 0..ch {
                        self.out_queue.push_back(self.resampler_out_buf[c][f]);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::library::{inspect_file, is_supported_audio};
    use std::collections::HashMap;

    #[test]
    fn decode_and_seek_real_library_tracks() {
        let Some(root) = std::env::var_os("MUSIC_CLI_TEST_LIBRARY") else {
            return;
        };
        let root = std::path::PathBuf::from(root);
        assert!(root.is_dir(), "Missing test library at {}", root.display());
        let cache = HashMap::new();
        let mut tested = 0usize;
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if is_supported_audio(&path) {
                    let meta = inspect_file(&path, &cache).expect("inspect_file should succeed");
                    let playable = Playable::from(&meta);
                    // Test with 48 kHz output (exercises resampler on 44.1 / 96 kHz tracks too)
                    let mut dec = TrackDecoder::open(&playable, 48_000, 2, None)
                        .expect("TrackDecoder::open should succeed");
                    let mut frames = 0usize;
                    for _ in 0..8 {
                        match dec.next_block(1) {
                            DecodeStep::Block(b) => frames += b.valid_frames,
                            DecodeStep::Eof => break,
                            DecodeStep::Error(e) => {
                                panic!("Decode error on {}: {e}", path.display())
                            }
                        }
                    }
                    assert!(
                        frames > 0,
                        "Expected decoded PCM frames for {}",
                        path.display()
                    );
                    let actual = dec.seek_ms(10_000).expect("seek_ms should succeed");
                    assert!(actual <= meta.duration_ms.unwrap_or(u64::MAX));
                    match dec.next_block(2) {
                        DecodeStep::Block(b) => assert!(b.valid_frames > 0),
                        DecodeStep::Eof => {}
                        DecodeStep::Error(e) => panic!("Post-seek decode error: {e}"),
                    }
                    tested += 1;
                    if tested >= 3 {
                        return;
                    }
                }
            }
        }
        assert!(tested > 0, "No supported tracks in MUSIC_CLI_TEST_LIBRARY");
    }
}
