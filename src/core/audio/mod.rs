pub mod decode;
pub mod eq;
#[cfg(windows)]
pub mod exclusive;
pub mod normalize;
pub mod shared;

use crate::core::queue::QueueTransition;
use crate::core::stream::http_source::EXPIRED_URL;
use crate::core::types::{
    AnalysisConsumer, AudioCommand, AudioEvent, OutputFormatInfo, OutputMode, Playable,
    PlaybackSnapshot, SourceFormatInfo, TrackId, TrackSource, TransportState,
};
use crossbeam_channel::{Receiver, Sender, bounded};
use decode::{DecodeStep, TrackDecoder};
#[cfg(windows)]
use exclusive::ExclusiveOutput;
use ringbuf::HeapRb;
use ringbuf::traits::{Observer, Producer, Split};
use shared::{OutputSharedState, SharedOutput, TransitionStatus};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::Duration;

pub const BLOCK_FRAMES: usize = 256;
pub const MAX_CHANNELS: usize = 2;

#[allow(dead_code)]
#[derive(Clone)]
pub struct PcmBlock {
    pub generation: u64,
    pub track_id: TrackId,
    pub start_ms: u64,
    pub end_ms: u64,
    pub valid_frames: usize,
    pub is_track_start: bool,
    pub is_track_end: bool,
    pub transition: Option<QueueTransition>,
    pub samples: [f32; BLOCK_FRAMES * MAX_CHANNELS],
}

impl Default for PcmBlock {
    fn default() -> Self {
        Self {
            generation: 0,
            track_id: 0,
            start_ms: 0,
            end_ms: 0,
            valid_frames: 0,
            is_track_start: false,
            is_track_end: false,
            transition: None,
            samples: [0.0; BLOCK_FRAMES * MAX_CHANNELS],
        }
    }
}

enum ActiveOutput {
    Shared(SharedOutput),
    #[cfg(windows)]
    Exclusive(ExclusiveOutput),
    #[cfg(test)]
    Simulated(OutputFormatInfo),
}

impl ActiveOutput {
    fn info(&self) -> &OutputFormatInfo {
        match self {
            Self::Shared(s) => s.info(),
            #[cfg(windows)]
            Self::Exclusive(e) => e.info(),
            #[cfg(test)]
            Self::Simulated(info) => info,
        }
    }
}

pub struct AudioEngine {
    pub cmd_tx: Sender<AudioCommand>,
    pub evt_rx: Receiver<AudioEvent>,
    shared_state: Arc<OutputSharedState>,
    snapshot_meta: Arc<std::sync::Mutex<SnapshotMeta>>,
    _control_thread: Option<JoinHandle<()>>,
}

#[derive(Default, Clone)]
struct SnapshotMeta {
    duration_ms: Option<u64>,
    output_format: Option<OutputFormatInfo>,
    source_format: Option<SourceFormatInfo>,
    seekable: bool,
    state: TransportState,
}

impl AudioEngine {
    pub fn start(
        initial_volume: f32,
        initial_device: Option<String>,
        initial_mode: OutputMode,
    ) -> Result<(Self, AnalysisConsumer, u32), String> {
        let (cmd_tx, cmd_rx) = bounded::<AudioCommand>(64);
        let (evt_tx, evt_rx) = bounded::<AudioEvent>(128);

        let shared_state = Arc::new(OutputSharedState::new(initial_volume));
        let snapshot_meta = Arc::new(std::sync::Mutex::new(SnapshotMeta::default()));
        let mut fallback_msg = None;

        let mut try_output = |device: Option<&str>| {
            open_output(device, initial_mode, &shared_state).or_else(|error| {
                if initial_mode == OutputMode::Shared {
                    return Err(error);
                }
                let opened = open_output(device, OutputMode::Shared, &shared_state)?;
                fallback_msg = Some(format!("Exclusive недоступен ({error}) → Shared"));
                Ok(opened)
            })
        };
        let opened = match try_output(initial_device.as_deref()) {
            Ok(opened) => opened,
            Err(error) if initial_device.is_some() => {
                let opened = try_output(None)?;
                fallback_msg = Some(format!("{error} · выбран системный выход"));
                opened
            }
            Err(error) => return Err(error),
        };
        let OpenedOutput {
            output,
            pcm: prod,
            analysis: analysis_cons,
        } = opened;
        let out_info = output.info().clone();
        let out_rate = out_info.sample_rate;
        if let Ok(mut m) = snapshot_meta.lock() {
            m.output_format = Some(out_info);
        }
        if let Some(message) = fallback_msg {
            let _ = evt_tx.send(AudioEvent::Error {
                message,
                recoverable: true,
            });
        }

        let shared_clone = shared_state.clone();
        let meta_clone = snapshot_meta.clone();

        let handle = std::thread::Builder::new()
            .name("audio-control".into())
            .spawn(move || {
                run_control_loop(
                    cmd_rx,
                    evt_tx,
                    prod,
                    output,
                    shared_clone,
                    meta_clone,
                    open_output,
                );
            })
            .map_err(|e| format!("Не удалось запустить аудиопоток: {e}"))?;

        Ok((
            Self {
                cmd_tx,
                evt_rx,
                shared_state,
                snapshot_meta,
                _control_thread: Some(handle),
            },
            analysis_cons,
            out_rate,
        ))
    }

    #[cfg(test)]
    pub(crate) fn for_test(volume: f32) -> (Self, Receiver<AudioCommand>, Sender<AudioEvent>) {
        let (cmd_tx, commands) = bounded(64);
        let (events, evt_rx) = bounded(128);
        let engine = Self {
            cmd_tx,
            evt_rx,
            shared_state: Arc::new(OutputSharedState::new(volume)),
            snapshot_meta: Arc::new(std::sync::Mutex::new(SnapshotMeta::default())),
            _control_thread: None,
        };
        (engine, commands, events)
    }

    #[cfg(test)]
    pub(crate) fn for_stream_test() -> (Self, impl FnMut() -> Option<PcmBlock>) {
        use ringbuf::traits::Consumer;
        let (cmd_tx, cmd_rx) = bounded(64);
        let (evt_tx, evt_rx) = bounded(128);
        let shared_state = Arc::new(OutputSharedState::new(1.0));
        let snapshot_meta = Arc::new(std::sync::Mutex::new(SnapshotMeta::default()));
        let (pcm, mut output) = HeapRb::<PcmBlock>::new(16).split();
        let format = OutputFormatInfo {
            device_name: "Test".into(),
            sample_rate: 48_000,
            channels: 1,
            mode: OutputMode::Shared,
        };
        let shared = shared_state.clone();
        let meta = snapshot_meta.clone();
        let thread = std::thread::spawn(move || {
            run_control_loop(
                cmd_rx,
                evt_tx,
                pcm,
                ActiveOutput::Simulated(format),
                shared,
                meta,
                |_, _, _| Err("Test output".into()),
            );
        });
        let shared = shared_state.clone();
        let pull = move || {
            if shared.paused.load(Ordering::Acquire) {
                return None;
            }
            let generation = shared.active_generation.load(Ordering::Acquire);
            while let Some(block) = output.try_pop() {
                if block.generation != generation || !shared.accept_block(&block) {
                    continue;
                }
                if block.is_track_end {
                    shared
                        .ended_generation
                        .store(block.generation, Ordering::Release);
                } else {
                    shared
                        .current_track_id
                        .store(block.track_id, Ordering::Relaxed);
                    shared.position_ms.store(block.end_ms, Ordering::Release);
                }
                return Some(block);
            }
            None
        };
        (
            Self {
                cmd_tx,
                evt_rx,
                shared_state,
                snapshot_meta,
                _control_thread: Some(thread),
            },
            pull,
        )
    }

    #[cfg(test)]
    pub(crate) fn set_test_state(&self, state: TransportState) {
        self.snapshot_meta.lock().unwrap().state = state;
    }

    pub fn set_queue_revision(&self, revision: u64) {
        self.shared_state.set_queue_revision(revision);
    }

    pub fn transition_consumed(&self, token: u64) -> bool {
        self.shared_state.transition_consumed(token)
    }

    #[cfg(test)]
    pub(crate) fn transition_armed(&self, token: u64) -> bool {
        matches!(
            self.shared_state.transition_status(token),
            TransitionStatus::Waiting
        )
    }

    pub fn snapshot(&self) -> PlaybackSnapshot {
        let meta = self
            .snapshot_meta
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default();
        let track_raw = self.shared_state.current_track_id.load(Ordering::Relaxed);
        PlaybackSnapshot {
            track_id: if track_raw == 0 {
                None
            } else {
                Some(track_raw)
            },
            generation: self.shared_state.active_generation.load(Ordering::Relaxed),
            position_ms: self.shared_state.position_ms.load(Ordering::Relaxed),
            duration_ms: meta.duration_ms,
            state: meta.state,
            volume: self.shared_state.volume_linear_ui(),
            underruns: self.shared_state.underruns.load(Ordering::Relaxed),
            output_format: meta.output_format,
            source_format: meta.source_format,
            seekable: meta.seekable,
        }
    }

    pub fn shutdown(&mut self) {
        let _ = self.cmd_tx.send(AudioCommand::Shutdown);
        if let Some(h) = self._control_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct OpenedOutput {
    output: ActiveOutput,
    pcm: ringbuf::HeapProd<PcmBlock>,
    analysis: AnalysisConsumer,
}

fn open_output(
    device_name: Option<&str>,
    mode: OutputMode,
    shared: &Arc<OutputSharedState>,
) -> Result<OpenedOutput, String> {
    allocate_output(|consumer, analysis_producer| match mode {
        #[cfg(windows)]
        OutputMode::Exclusive => Ok(ActiveOutput::Exclusive(ExclusiveOutput::open_by_name(
            device_name,
            consumer,
            analysis_producer,
            shared.clone(),
        )?)),
        _ => Ok(ActiveOutput::Shared(SharedOutput::open_by_name(
            device_name,
            consumer,
            analysis_producer,
            shared.clone(),
        )?)),
    })
}

fn allocate_output(
    open: impl FnOnce(
        ringbuf::HeapCons<PcmBlock>,
        ringbuf::HeapProd<(f32, f32)>,
    ) -> Result<ActiveOutput, String>,
) -> Result<OpenedOutput, String> {
    let (pcm, consumer) = HeapRb::<PcmBlock>::new(96).split();
    let (analysis_producer, analysis) = HeapRb::<(f32, f32)>::new(16384).split();
    let output = open(consumer, analysis_producer)?;
    Ok(OpenedOutput {
        output,
        pcm,
        analysis,
    })
}

struct CrossfadeState {
    transition: QueueTransition,
    playable: Playable,
    next_dec: TrackDecoder,
    next_norm: normalize::VolumeNormalizer,
    progress_frames: usize,
    total_frames: usize,
}

fn mix_crossfade_block(
    out_block: &mut PcmBlock,
    in_block: &PcmBlock,
    channels: usize,
    progress_frames: &mut usize,
    total_frames: usize,
) {
    let total = total_frames.max(1) as f32;
    for frame in 0..out_block.valid_frames {
        let p = ((*progress_frames + frame) as f32 / total).clamp(0.0, 1.0);
        let phase = p * std::f32::consts::FRAC_PI_2;
        let out_gain = phase.cos();
        let in_gain = phase.sin();
        for ch in 0..channels {
            let idx = frame * MAX_CHANNELS + ch;
            let in_s = if frame < in_block.valid_frames {
                in_block.samples[idx]
            } else {
                0.0
            };
            out_block.samples[idx] = out_block.samples[idx] * out_gain + in_s * in_gain;
        }
    }
    *progress_frames += out_block.valid_frames;
}

fn finish_crossfade(
    mut cf: CrossfadeState,
    generation: u64,
    shared: &Arc<OutputSharedState>,
    prod: &mut ringbuf::HeapProd<PcmBlock>,
    normalizer: &mut normalize::VolumeNormalizer,
    eq: &mut eq::Equalizer,
    pending_transition: &mut Option<(QueueTransition, Playable, TrackDecoder)>,
) -> bool {
    if let DecodeStep::Block(mut block) = cf.next_dec.next_block(generation)
        && shared.arm_transition(cf.transition)
    {
        cf.next_norm.process_block(&mut block);
        eq.process_block(&mut block);
        block.transition = Some(cf.transition);
        if prod.try_push(block).is_ok() {
            *normalizer = cf.next_norm;
            *pending_transition = Some((cf.transition, cf.playable, cf.next_dec));
            return true;
        }
    }
    false
}

fn reconnect_track(
    playable: &Playable,
    format: &OutputFormatInfo,
    position: u64,
    icy_tx: Sender<String>,
) -> Result<(TrackDecoder, u64), String> {
    let mut decoder =
        TrackDecoder::open(playable, format.sample_rate, format.channels, Some(icy_tx))?;
    let position = if position > 0 && decoder.capabilities().seekable {
        decoder.seek_ms(position)?
    } else {
        0
    };
    Ok((decoder, position))
}

fn run_control_loop(
    cmd_rx: Receiver<AudioCommand>,
    evt_tx: Sender<AudioEvent>,
    mut prod: ringbuf::HeapProd<PcmBlock>,
    initial_output: ActiveOutput,
    shared: Arc<OutputSharedState>,
    meta: Arc<std::sync::Mutex<SnapshotMeta>>,
    open_output: impl Fn(
        Option<&str>,
        OutputMode,
        &Arc<OutputSharedState>,
    ) -> Result<OpenedOutput, String>,
) {
    let mut out_info = initial_output.info().clone();
    let mut output = Some(initial_output);
    let mut eq = eq::Equalizer::new(
        out_info.sample_rate,
        usize::from(out_info.channels),
        false,
        [0; eq::EQ_BANDS],
    );
    let mut norm_enabled = false;
    let mut normalizer = normalize::VolumeNormalizer::new(
        out_info.sample_rate,
        usize::from(out_info.channels),
        false,
    );
    let mut crossfade_secs: u8 = 0;
    let mut crossfading: Option<CrossfadeState> = None;
    let mut current: Option<TrackDecoder> = None;
    let mut current_playable: Option<Playable> = None;
    let mut primed: Option<(QueueTransition, Playable, TrackDecoder)> = None;
    let mut pending_transition: Option<(QueueTransition, Playable, TrackDecoder)> = None;
    let mut active_request_id = 0;
    let mut generation: u64 = 1;
    let mut playing = false;
    let mut active_track_id: Option<TrackId> = None;
    let mut last_reported_ended_gen: u64 = 0;

    let (icy_tx, icy_rx) = bounded::<String>(16);

    let set_state = |state: TransportState,
                     meta: &Arc<std::sync::Mutex<SnapshotMeta>>,
                     evt_tx: &Sender<AudioEvent>| {
        if let Ok(mut m) = meta.lock() {
            if m.state == state {
                return;
            }
            m.state = state;
        }
        let _ = evt_tx.send(AudioEvent::TransportChanged(state));
    };

    loop {
        // Forward any ICY stream title updates from live radio
        while let Ok(title) = icy_rx.try_recv() {
            let _ = evt_tx.send(AudioEvent::StreamMetadata { title });
        }

        let mut pending_seek: Option<(u64, u64)> = None;
        let mut pending_vol: Option<f32> = None;
        let mut should_exit = false;

        let poll_timeout = if current.is_some() && playing {
            Duration::from_millis(2)
        } else {
            Duration::from_millis(15)
        };

        let first_cmd = if pending_transition.is_some() {
            cmd_rx.recv_timeout(Duration::from_millis(1)).ok()
        } else if current.is_some() && playing && prod.vacant_len() > 4 {
            cmd_rx.try_recv().ok()
        } else {
            cmd_rx.recv_timeout(poll_timeout).ok()
        };

        let mut cmds = Vec::new();
        if let Some(c) = first_cmd {
            cmds.push(c);
            while let Ok(next) = cmd_rx.try_recv() {
                cmds.push(next);
            }
        }

        if let Some((transition, _, _)) = &pending_transition {
            match shared.transition_status(transition.token) {
                TransitionStatus::Consumed => {
                    let (transition, playable, decoder) = pending_transition.take().unwrap();
                    let capabilities = decoder.capabilities();
                    let source_format = decoder.source_format().clone();
                    active_track_id = Some(playable.track_id);
                    current_playable = Some(playable);
                    current = Some(decoder);
                    if let Ok(mut m) = meta.lock() {
                        m.duration_ms = capabilities.duration_ms;
                        m.source_format = Some(source_format.clone());
                        m.seekable = capabilities.seekable;
                    }
                    let _ = evt_tx.send(AudioEvent::TrackChanged {
                        transition,
                        track_id: active_track_id.unwrap(),
                        source_format,
                        capabilities,
                        generation,
                    });
                }
                TransitionStatus::Cancelled => pending_transition = None,
                TransitionStatus::Waiting => {}
            }
        }

        for cmd in cmds {
            match cmd {
                AudioCommand::Shutdown => {
                    shared.paused.store(true, Ordering::Release);
                    should_exit = true;
                    break;
                }
                AudioCommand::SetVolume(v) => {
                    pending_vol = Some(v.clamp(0.0, 1.0));
                }
                AudioCommand::SetEq { enabled, gains_db } => {
                    eq.set_params(enabled, gains_db);
                }
                AudioCommand::SetNormalize(enabled) => {
                    norm_enabled = enabled;
                    normalizer.set_enabled(enabled);
                    if let Some(cf) = crossfading.as_mut() {
                        cf.next_norm.set_enabled(enabled);
                    }
                }
                AudioCommand::SetCrossfadeSecs(secs) => {
                    crossfade_secs = secs.min(10);
                }
                AudioCommand::Seek {
                    target_ms,
                    request_id,
                } => {
                    pending_seek = Some((target_ms, request_id));
                }
                AudioCommand::SetPaused(p) => {
                    playing = !p;
                    shared.paused.store(p, Ordering::Release);
                    if current.is_some() {
                        set_state(
                            if p {
                                TransportState::Paused
                            } else {
                                TransportState::Playing
                            },
                            &meta,
                            &evt_tx,
                        );
                    }
                }
                AudioCommand::SetDevice {
                    request_id,
                    device_name,
                    mode,
                } => {
                    let was_paused = shared.paused.swap(true, Ordering::AcqRel);
                    let mut opened = open_output(device_name.as_deref(), mode, &shared);
                    let mut resume_ms = shared.position_ms.load(Ordering::Acquire);

                    // Exclusive WASAPI can require the current client to release the endpoint.
                    // Try opening alongside it first, so an unavailable endpoint usually leaves
                    // the old stream and its buffered PCM intact.
                    let released = if cfg!(windows)
                        && opened.is_err()
                        && output.is_some()
                        && (mode == OutputMode::Exclusive || out_info.mode == OutputMode::Exclusive)
                        && device_name
                            .as_ref()
                            .is_none_or(|name| *name == out_info.device_name)
                    {
                        drop(output.take());
                        resume_ms = shared.position_ms.load(Ordering::Acquire);
                        opened = open_output(device_name.as_deref(), mode, &shared);
                        true
                    } else {
                        false
                    };

                    let playing_track = current_playable.as_ref().filter(|_| {
                        current.is_some()
                            || playing
                            || meta.lock().is_ok_and(|m| m.state == TransportState::Paused)
                    });
                    let switched = opened.and_then(|opened| {
                        let resumed = playing_track
                            .map(|playable| {
                                reconnect_track(
                                    playable,
                                    opened.output.info(),
                                    resume_ms,
                                    icy_tx.clone(),
                                )
                            })
                            .transpose()
                            .map_err(|error| format!("Не удалось восстановить трек: {error}"))?;
                        Ok((opened, resumed))
                    });

                    match switched {
                        Ok((opened, resumed)) => {
                            // Drop the old callback before changing its generation or position.
                            out_info = opened.output.info().clone();
                            output = Some(opened.output);
                            prod = opened.pcm;
                            generation += 1;
                            shared
                                .active_generation
                                .store(generation, Ordering::Release);
                            primed = None;
                            pending_transition = None;
                            crossfading = None;
                            let mut restarted_vod = false;
                            if let Some((decoder, position)) = resumed {
                                let caps = decoder.capabilities();
                                restarted_vod = resume_ms > 0
                                    && !caps.seekable
                                    && playing_track.is_some_and(|p| {
                                        matches!(p.source, TrackSource::HttpVod { .. })
                                    });
                                if let Ok(mut m) = meta.lock() {
                                    m.seekable = caps.seekable;
                                    m.duration_ms = caps.duration_ms;
                                    m.source_format = Some(decoder.source_format().clone());
                                }
                                current = Some(decoder);
                                shared.position_ms.store(position, Ordering::Release);
                            }
                            if let Ok(mut m) = meta.lock() {
                                m.output_format = Some(out_info.clone());
                            }
                            eq.set_format(out_info.sample_rate, usize::from(out_info.channels));
                            normalizer.set_format(out_info.sample_rate, usize::from(out_info.channels));
                            shared.paused.store(was_paused, Ordering::Release);
                            let _ = evt_tx.send(AudioEvent::DeviceConfirmed {
                                request_id,
                                format: out_info.clone(),
                                analysis: opened.analysis,
                            });
                            if restarted_vod {
                                let _ = evt_tx.send(AudioEvent::Error {
                                    message:
                                        "Поток не поддерживает перемотку и воспроизводится с начала"
                                            .into(),
                                    recoverable: true,
                                });
                            }
                        }
                        Err(mut message) => {
                            let mut analysis = None;
                            if released {
                                match open_output(
                                    Some(&out_info.device_name),
                                    out_info.mode,
                                    &shared,
                                ) {
                                    Ok(restored) => {
                                        out_info = restored.output.info().clone();
                                        prod = restored.pcm;
                                        output = Some(restored.output);
                                        analysis = Some(restored.analysis);
                                        generation += 1;
                                        shared
                                            .active_generation
                                            .store(generation, Ordering::Release);
                                        if let Some(decoder) = current.as_mut()
                                            && decoder.capabilities().seekable
                                        {
                                            match decoder.seek_ms(resume_ms) {
                                                Ok(position) => shared
                                                    .position_ms
                                                    .store(position, Ordering::Release),
                                                Err(error) => message.push_str(&format!(
                                                    " · позиция трека: {error}"
                                                )),
                                            }
                                        }
                                    }
                                    Err(error) => {
                                        message.push_str(&format!(
                                            " · прежний выход недоступен: {error}"
                                        ));
                                        playing = false;
                                        current = None;
                                        primed = None;
                                        pending_transition = None;
                                        set_state(TransportState::Stopped, &meta, &evt_tx);
                                    }
                                }
                            }
                            let active = output.as_ref().map(|output| output.info().clone());
                            if let Ok(mut m) = meta.lock() {
                                m.output_format = active.clone();
                            }
                            shared
                                .paused
                                .store(was_paused || active.is_none(), Ordering::Release);
                            let _ = evt_tx.send(AudioEvent::DeviceFailed {
                                request_id,
                                active,
                                analysis,
                                message,
                            });
                        }
                    }
                }
                AudioCommand::Stop => {
                    generation += 1;
                    shared
                        .active_generation
                        .store(generation, Ordering::Release);
                    shared.paused.store(true, Ordering::Release);
                    shared.current_track_id.store(0, Ordering::Release);
                    shared.position_ms.store(0, Ordering::Release);
                    current = None;
                    current_playable = None;
                    primed = None;
                    pending_transition = None;
                    crossfading = None;
                    active_track_id = None;
                    playing = false;
                    if let Ok(mut m) = meta.lock() {
                        m.duration_ms = None;
                        m.source_format = None;
                        m.seekable = false;
                    }
                    set_state(TransportState::Stopped, &meta, &evt_tx);
                }
                AudioCommand::PrimeNext {
                    playable,
                    transition,
                } => {
                    primed = None;
                    if let (Some(p), Some(transition)) = (playable, transition)
                        && transition.queue_revision == shared.current_queue_revision()
                        && (matches!(&p.source, TrackSource::Local(_))
                            || matches!(&p.source, TrackSource::HttpVod { url, .. } if url.starts_with("cache://")))
                        && let Ok(dec) =
                            TrackDecoder::open(&p, out_info.sample_rate, out_info.channels, None)
                    {
                        primed = Some((transition, p, dec));
                    }
                }
                AudioCommand::Open {
                    playable,
                    autoplay,
                    resume_ms,
                    request_id,
                } => {
                    pending_seek = None;
                    active_request_id = request_id;
                    pending_transition = None;
                    crossfading = None;
                    generation += 1;
                    shared
                        .active_generation
                        .store(generation, Ordering::Release);
                    shared.paused.store(true, Ordering::Release);
                    primed = None;
                    set_state(TransportState::Buffering, &meta, &evt_tx);
                    normalizer.on_track_open(&playable.source);

                    let opened = TrackDecoder::open(
                        &playable,
                        out_info.sample_rate,
                        out_info.channels,
                        Some(icy_tx.clone()),
                    )
                    .and_then(|mut decoder| {
                        let position = if let Some(target) = resume_ms
                            && decoder.capabilities().seekable
                        {
                            decoder.seek_ms(target).map_err(|error| {
                                format!("Не удалось восстановить позицию: {error}")
                            })?
                        } else {
                            0
                        };
                        eq.reset();
                        for _ in 0..4 {
                            if prod.vacant_len() == 0 {
                                break;
                            }
                            match decoder.next_block(generation) {
                                DecodeStep::Block(mut block) => {
                                    normalizer.process_block(&mut block);
                                    eq.process_block(&mut block);
                                    let _ = prod.try_push(block);
                                }
                                DecodeStep::Eof => break,
                                DecodeStep::Error(error) => return Err(error),
                            }
                        }
                        Ok((decoder, position))
                    });
                    match opened {
                        Ok((dec, position)) => {
                            let caps = dec.capabilities();
                            let src_fmt = dec.source_format().clone();
                            active_track_id = Some(playable.track_id);
                            current_playable = Some(playable.clone());
                            shared
                                .current_track_id
                                .store(playable.track_id, Ordering::Release);
                            shared.position_ms.store(position, Ordering::Release);
                            if let Ok(mut m) = meta.lock() {
                                m.duration_ms = caps.duration_ms;
                                m.source_format = Some(src_fmt.clone());
                                m.seekable = caps.seekable;
                            }
                            current = Some(dec);

                            playing = autoplay;
                            shared.paused.store(!autoplay, Ordering::Release);
                            let _ = evt_tx.send(AudioEvent::Opened {
                                track_id: playable.track_id,
                                capabilities: caps,
                                source_format: src_fmt,
                                generation,
                                request_id,
                            });
                            set_state(
                                if autoplay {
                                    TransportState::Playing
                                } else {
                                    TransportState::Paused
                                },
                                &meta,
                                &evt_tx,
                            );
                        }
                        Err(e) => {
                            current = None;
                            current_playable = None;
                            active_track_id = None;
                            playing = false;
                            set_state(TransportState::Stopped, &meta, &evt_tx);
                            report_source_error(
                                &evt_tx,
                                format!("Не удалось открыть поток: {e}"),
                                request_id,
                                playable.track_id,
                                resume_ms.unwrap_or(0),
                                autoplay,
                            );
                        }
                    }
                }
            }
        }

        if should_exit {
            break;
        }

        if let Some(v) = pending_vol {
            shared.set_volume(v);
        }

        if let Some((target_ms, request_id)) = pending_seek
            && let Some(dec) = current.as_mut()
        {
            pending_transition = None;
            primed = None;
            crossfading = None;
            generation += 1;
            shared
                .active_generation
                .store(generation, Ordering::Release);
            match dec.seek_ms(target_ms) {
                Ok(actual_ms) => {
                    normalizer.reset();
                    eq.reset();
                    shared.position_ms.store(actual_ms, Ordering::Release);
                    let _ = evt_tx.send(AudioEvent::SeekCompleted {
                        request_id,
                        actual_ms,
                    });
                }
                Err(e) => {
                    report_source_error(
                        &evt_tx,
                        format!("Ошибка перемотки: {e}"),
                        active_request_id,
                        active_track_id.unwrap_or(0),
                        shared.position_ms.load(Ordering::Acquire),
                        playing,
                    );
                    if e.contains(EXPIRED_URL) {
                        current = None;
                        playing = false;
                        shared.paused.store(true, Ordering::Release);
                        set_state(TransportState::Stopped, &meta, &evt_tx);
                    }
                }
            }
        }

        let ended_gen = shared.ended_generation.load(Ordering::Acquire);
        if ended_gen == generation && ended_gen != last_reported_ended_gen {
            last_reported_ended_gen = ended_gen;
            if let Some(tid) = active_track_id {
                playing = false;
                shared.paused.store(true, Ordering::Release);
                set_state(TransportState::Stopped, &meta, &evt_tx);
                let _ = evt_tx.send(AudioEvent::Ended {
                    track_id: tid,
                    request_id: active_request_id,
                });
            }
        }

        if current.is_some() && pending_transition.is_none() {
            let mut pushed = 0;
            while prod.vacant_len() > 0 && pushed < 8 {
                if crossfading
                    .as_ref()
                    .is_some_and(|cf| cf.progress_frames >= cf.total_frames)
                {
                    let cf = crossfading.take().unwrap();
                    if finish_crossfade(
                        cf,
                        generation,
                        &shared,
                        &mut prod,
                        &mut normalizer,
                        &mut eq,
                        &mut pending_transition,
                    ) {
                        break;
                    }
                    continue;
                }
                let step = match current.as_mut() {
                    Some(d) => d.next_block(generation),
                    None => break,
                };
                match step {
                    DecodeStep::Block(mut b) => {
                        normalizer.process_block(&mut b);
                        let cur_dur = current.as_ref().and_then(|d| d.capabilities().duration_ms);
                        if crossfading.is_none()
                            && crossfade_secs > 0
                            && let Some(dur) = cur_dur
                            && dur >= 3_000
                        {
                            let cf_ms = (u64::from(crossfade_secs) * 1000).min(dur / 3);
                            if b.end_ms + cf_ms >= dur
                                && let Some((transition, playable, next_dec)) = primed.take()
                            {
                                let mut next_norm = normalize::VolumeNormalizer::new(
                                    out_info.sample_rate,
                                    usize::from(out_info.channels),
                                    norm_enabled,
                                );
                                next_norm.on_track_open(&playable.source);
                                let total_frames = ((cf_ms * u64::from(out_info.sample_rate))
                                    / 1000)
                                    .max(BLOCK_FRAMES as u64)
                                    as usize;
                                crossfading = Some(CrossfadeState {
                                    transition,
                                    playable,
                                    next_dec,
                                    next_norm,
                                    progress_frames: 0,
                                    total_frames,
                                });
                            }
                        }
                        if let Some(mut cf) = crossfading.take() {
                            match cf.next_dec.next_block(generation) {
                                DecodeStep::Block(mut next_b) => {
                                    cf.next_norm.process_block(&mut next_b);
                                    mix_crossfade_block(
                                        &mut b,
                                        &next_b,
                                        usize::from(out_info.channels),
                                        &mut cf.progress_frames,
                                        cf.total_frames,
                                    );
                                    crossfading = Some(cf);
                                }
                                DecodeStep::Eof | DecodeStep::Error(_) => {}
                            }
                        } else if crossfade_secs > 0
                            && primed.is_none()
                            && let Some(dur) = cur_dur
                            && dur >= 3_000
                        {
                            let fade_ms = (u64::from(crossfade_secs) * 1000).min(dur / 3).min(2_000);
                            if b.end_ms + fade_ms >= dur {
                                let rem = dur.saturating_sub(b.end_ms) as f32 / fade_ms as f32;
                                let gain = (rem.clamp(0.0, 1.0) * std::f32::consts::FRAC_PI_2).sin();
                                for frame in 0..b.valid_frames {
                                    for ch in 0..usize::from(out_info.channels) {
                                        b.samples[frame * MAX_CHANNELS + ch] *= gain;
                                    }
                                }
                            }
                        }
                        eq.process_block(&mut b);
                        if prod.try_push(b).is_err() {
                            break;
                        }
                        pushed += 1;
                    }
                    DecodeStep::Eof => {
                        if let Some(cf) = crossfading.take()
                            && finish_crossfade(
                                cf,
                                generation,
                                &shared,
                                &mut prod,
                                &mut normalizer,
                                &mut eq,
                                &mut pending_transition,
                            )
                        {
                            break;
                        }
                        if let Some((transition, playable, mut decoder)) = primed.take()
                            && let DecodeStep::Block(mut block) = decoder.next_block(generation)
                            && shared.arm_transition(transition)
                        {
                            normalizer.on_track_open(&playable.source);
                            normalizer.process_block(&mut block);
                            eq.reset();
                            eq.process_block(&mut block);
                            block.transition = Some(transition);
                            let _ = prod.try_push(block);
                            pending_transition = Some((transition, playable, decoder));
                        } else {
                            let eof_block = PcmBlock {
                                generation,
                                track_id: active_track_id.unwrap_or(0),
                                is_track_end: true,
                                ..PcmBlock::default()
                            };
                            let _ = prod.try_push(eof_block);
                            current = None;
                        }
                        break;
                    }
                    DecodeStep::Error(e) => {
                        let autoplay = playing;
                        playing = false;
                        shared.paused.store(true, Ordering::Release);
                        let position_ms = shared.position_ms.load(Ordering::Acquire);
                        set_state(TransportState::Stopped, &meta, &evt_tx);
                        report_source_error(
                            &evt_tx,
                            e,
                            active_request_id,
                            active_track_id.unwrap_or(0),
                            position_ms,
                            autoplay,
                        );
                        current = None;
                        break;
                    }
                }
            }
        }
    }
}

fn report_source_error(
    events: &Sender<AudioEvent>,
    message: String,
    request_id: u64,
    track_id: TrackId,
    position_ms: u64,
    autoplay: bool,
) {
    let event = if message.contains(EXPIRED_URL) {
        AudioEvent::SourceExpired {
            request_id,
            track_id,
            position_ms,
            autoplay,
        }
    } else {
        AudioEvent::Error {
            message,
            recoverable: true,
        }
    };
    let _ = events.send(event);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fft::{AudioAnalyzer, FFT_SIZE};
    use crate::core::stream::http_source::tests::{Server, ranged_response, response};

    fn simulated_output(
        device: Option<&str>,
        mode: OutputMode,
        _shared: &Arc<OutputSharedState>,
    ) -> Result<OpenedOutput, String> {
        let (device_name, sample_rate) = match device {
            Some("USB DAC") => ("USB DAC", 96_000),
            None => ("Default", 48_000),
            _ => return Err("нет такого устройства".into()),
        };
        allocate_output(|_, mut producer| {
            for i in 0..FFT_SIZE {
                let t = i as f32 / sample_rate as f32;
                let sample = (std::f32::consts::TAU * 1300.0 * t).sin() * 0.6;
                producer.try_push((sample, sample)).unwrap();
            }
            Ok(ActiveOutput::Simulated(OutputFormatInfo {
                device_name: device_name.into(),
                sample_rate,
                channels: 2,
                mode,
            }))
        })
    }

    fn strongest_band(analysis: &mut AudioAnalyzer) -> usize {
        let frame = analysis.update(0.1, true);
        assert!(frame.energy > 0.01);
        frame
            .bands
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.total_cmp(b))
            .unwrap()
            .0
    }

    #[test]
    fn control_loop_reports_actual_output_and_hands_off_its_analysis_ring() {
        let (cmd_tx, cmd_rx) = bounded(8);
        let (evt_tx, evt_rx) = bounded(8);
        let shared = Arc::new(OutputSharedState::new(0.8));
        let meta = Arc::new(std::sync::Mutex::new(SnapshotMeta::default()));
        let initial = simulated_output(None, OutputMode::Shared, &shared).unwrap();
        let initial_band = strongest_band(&mut AudioAnalyzer::new(initial.analysis, 48_000));

        let worker = std::thread::spawn(move || {
            run_control_loop(
                cmd_rx,
                evt_tx,
                initial.pcm,
                initial.output,
                shared,
                meta,
                simulated_output,
            );
        });
        cmd_tx
            .send(AudioCommand::SetDevice {
                request_id: 17,
                device_name: Some("USB DAC".into()),
                mode: OutputMode::Exclusive,
            })
            .unwrap();
        let AudioEvent::DeviceConfirmed {
            request_id,
            format,
            analysis,
        } = evt_rx.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("expected confirmation");
        };
        assert_eq!(request_id, 17);
        assert_eq!(format.device_name, "USB DAC");
        assert_eq!(format.mode, OutputMode::Exclusive);
        assert_eq!(format.sample_rate, 96_000);
        let new_band = strongest_band(&mut AudioAnalyzer::new(analysis, format.sample_rate));
        assert!(
            initial_band.abs_diff(new_band) <= 1,
            "{initial_band} vs {new_band}"
        );

        cmd_tx
            .send(AudioCommand::SetDevice {
                request_id: 18,
                device_name: Some("missing".into()),
                mode: OutputMode::Shared,
            })
            .unwrap();
        let AudioEvent::DeviceFailed {
            request_id,
            active: Some(active),
            analysis: None,
            message,
        } = evt_rx.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("expected failure with the unchanged active output");
        };
        assert_eq!(request_id, 18);
        assert_eq!(active.device_name, format.device_name);
        assert_eq!(active.mode, format.mode);
        assert_eq!(active.sample_rate, format.sample_rate);
        assert!(message.contains("нет такого устройства"));

        cmd_tx.send(AudioCommand::Shutdown).unwrap();
        worker.join().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn exclusive_failure_on_current_endpoint_restores_previous_output_and_fft() {
        let (cmd_tx, cmd_rx) = bounded(8);
        let (evt_tx, evt_rx) = bounded(8);
        let shared = Arc::new(OutputSharedState::new(0.8));
        let meta = Arc::new(std::sync::Mutex::new(SnapshotMeta::default()));
        let initial = simulated_output(None, OutputMode::Shared, &shared).unwrap();
        let initial_format = initial.output.info().clone();
        let worker = std::thread::spawn(move || {
            run_control_loop(
                cmd_rx,
                evt_tx,
                initial.pcm,
                initial.output,
                shared,
                meta,
                |device, mode, shared| {
                    assert_eq!(device, Some("Default"));
                    if mode == OutputMode::Exclusive {
                        Err("Exclusive недоступен".into())
                    } else {
                        simulated_output(None, mode, shared)
                    }
                },
            );
        });
        cmd_tx
            .send(AudioCommand::SetDevice {
                request_id: 31,
                device_name: Some("Default".into()),
                mode: OutputMode::Exclusive,
            })
            .unwrap();
        let AudioEvent::DeviceFailed {
            request_id,
            active: Some(active),
            analysis: Some(analysis),
            message,
        } = evt_rx.recv_timeout(Duration::from_secs(2)).unwrap()
        else {
            panic!("expected confirmation of the restored stream in the failure event")
        };
        assert_eq!(request_id, 31);
        assert_eq!(active.device_name, initial_format.device_name);
        assert_eq!(active.mode, initial_format.mode);
        assert_eq!(active.sample_rate, initial_format.sample_rate);
        assert!(message.contains("Exclusive недоступен"));
        strongest_band(&mut AudioAnalyzer::new(analysis, active.sample_rate));
        cmd_tx.send(AudioCommand::Shutdown).unwrap();
        worker.join().unwrap();
    }

    fn wave_fixture() -> Vec<u8> {
        let samples = 48_000 * 2;
        let size = (samples * 2) as u32;
        let mut wav = Vec::new();
        wav.extend(b"RIFF");
        wav.extend((36 + size).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes()); // Linear PCM
        wav.extend(1u16.to_le_bytes()); // Mono
        wav.extend(48_000u32.to_le_bytes());
        wav.extend(96_000u32.to_le_bytes());
        wav.extend(2u16.to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(size.to_le_bytes());
        for index in 0..samples {
            let value: i16 = if index < samples / 2 { -12_000 } else { 12_000 };
            wav.extend(value.to_le_bytes());
        }
        wav
    }

    #[test]
    fn reconnect_seeks_range_vod_and_restarts_vod_without_range() {
        for seekable in [true, false] {
            let body = wave_fixture();
            let server = Server::start(move |request| {
                if seekable {
                    ranged_response(&body, request)
                } else {
                    response("200 OK", "", &body)
                }
            });
            let playable = Playable {
                track_id: 1,
                source: TrackSource::HttpVod {
                    url: server.url.clone(),
                    ext: "wav".into(),
                    headers: Vec::new(),
                    cover_url: None,
                },
                title: "fixture".into(),
                artist: String::new(),
                duration_ms: Some(2000),
            };
            let format = OutputFormatInfo {
                device_name: "New output".into(),
                sample_rate: 48_000,
                channels: 1,
                mode: OutputMode::Shared,
            };
            let (icy_tx, _) = bounded(1);
            let (mut decoder, position) =
                reconnect_track(&playable, &format, 1500, icy_tx).unwrap();
            assert!(
                server
                    .requests()
                    .first()
                    .unwrap()
                    .to_ascii_lowercase()
                    .contains("range: bytes=0-")
            );
            assert_eq!(decoder.capabilities().seekable, seekable);
            assert_eq!(position, if seekable { 1500 } else { 0 });
            let DecodeStep::Block(block) = decoder.next_block(2) else {
                panic!("expected PCM after reconnect");
            };
            assert_eq!(block.start_ms, position);
            assert_eq!(block.samples[0].is_sign_positive(), seekable);
        }
    }

    #[test]
    fn crossfade_mixes_and_transitions_cleanly_between_tracks() {
        let mut out_b = PcmBlock {
            valid_frames: BLOCK_FRAMES,
            ..PcmBlock::default()
        };
        let mut in_b = PcmBlock {
            valid_frames: BLOCK_FRAMES,
            ..PcmBlock::default()
        };
        for i in 0..BLOCK_FRAMES {
            out_b.samples[i * MAX_CHANNELS] = 1.0;
            in_b.samples[i * MAX_CHANNELS] = 1.0;
        }
        let mut progress = 0;
        mix_crossfade_block(&mut out_b, &in_b, 1, &mut progress, BLOCK_FRAMES * 2);
        assert_eq!(progress, BLOCK_FRAMES);
        // At start of equal-power crossfade, gain is ~1.0; mid-fade cos(pi/4)+sin(pi/4) ~ 1.414
        assert!((out_b.samples[0] - 1.0).abs() < 0.01);
        assert!(out_b.samples[(BLOCK_FRAMES - 1) * MAX_CHANNELS] > 1.3);

        // End-to-end stream test with two 4s WAV files and 2s crossfade
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("crossfade-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let make_wav = |name: &str, amp: i16| -> std::path::PathBuf {
            let path = dir.join(name);
            let samples = 48_000 * 4;
            let size = (samples * 2) as u32;
            let mut wav = Vec::with_capacity(44 + size as usize);
            wav.extend(b"RIFF");
            wav.extend((36 + size).to_le_bytes());
            wav.extend(b"WAVEfmt ");
            wav.extend(16u32.to_le_bytes());
            wav.extend(1u16.to_le_bytes());
            wav.extend(1u16.to_le_bytes());
            wav.extend(48_000u32.to_le_bytes());
            wav.extend(96_000u32.to_le_bytes());
            wav.extend(2u16.to_le_bytes());
            wav.extend(16u16.to_le_bytes());
            wav.extend(b"data");
            wav.extend(size.to_le_bytes());
            for _ in 0..samples {
                wav.extend(amp.to_le_bytes());
            }
            std::fs::write(&path, wav).unwrap();
            path
        };
        let p1 = make_wav("t1.wav", 8_000);
        let p2 = make_wav("t2.wav", 8_000);

        let (mut engine, mut pull) = AudioEngine::for_stream_test();
        engine.cmd_tx.send(AudioCommand::SetCrossfadeSecs(2)).unwrap();
        engine.cmd_tx.send(AudioCommand::SetNormalize(true)).unwrap();
        let play1 = Playable {
            track_id: 101,
            source: TrackSource::Local(p1),
            title: "T1".into(),
            artist: "A".into(),
            duration_ms: Some(4_000),
        };
        let play2 = Playable {
            track_id: 102,
            source: TrackSource::Local(p2),
            title: "T2".into(),
            artist: "A".into(),
            duration_ms: Some(4_000),
        };
        engine
            .cmd_tx
            .send(AudioCommand::Open {
                playable: play1,
                autoplay: true,
                resume_ms: None,
                request_id: 1,
            })
            .unwrap();
        let mut q = crate::core::queue::QueueState::default();
        q.replace(
            vec![
                (101, crate::core::queue::QueueSource::Local),
                (102, crate::core::queue::QueueSource::Local),
            ],
            0,
            false,
        );
        engine.set_queue_revision(q.revision);
        let transition = q.transition(1, 55).unwrap();
        engine
            .cmd_tx
            .send(AudioCommand::PrimeNext {
                playable: Some(play2),
                transition: Some(transition),
            })
            .unwrap();

        let mut transitioned = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let mut got = false;
            while let Some(b) = pull() {
                assert!(b.samples.iter().all(|s| s.is_finite()));
                got = true;
            }
            while let Ok(evt) = engine.evt_rx.try_recv() {
                if let AudioEvent::TrackChanged { track_id, .. } = evt {
                    assert_eq!(track_id, 102);
                    transitioned = true;
                }
            }
            if transitioned {
                break;
            }
            if !got {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert!(transitioned, "expected crossfade TrackChanged to track 102");
        engine.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
