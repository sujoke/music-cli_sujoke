pub mod local;
mod transport;
pub mod ytm;
pub mod ytm_account;

use self::local::{LocalRow, LocalState};
use self::transport::Transport;
use self::ytm::YtmState;
use crate::config::{
    AppConfig, LibraryOrigin, StartupLibrary, library_cache_path, load_config, normalize_roots,
    resolve_startup_library, session_path, suggested_music_folders,
};
use crate::core::art::{ArtLoaded, ArtRequest, CoverRenderer, CoverTexture, spawn_art_worker};
use crate::core::audio::AudioEngine;
use crate::core::audio::eq::{EQ_BANDS, EQ_MAX_DB, EQ_MIN_DB, EqPreset};
use crate::core::audio::shared::list_output_devices;
use crate::core::discord::{DiscordActivity, DiscordRpc};
use crate::core::fft::AudioAnalyzer;
use crate::core::library::{LibraryEvent, index::deduplicate_roots, inspect_file, stable_track_id};
use crate::core::lyrics::{LyricsLoaded, LyricsRequest, LyricsState, spawn_lyrics_worker};
use crate::core::media_controls::{MediaControls, MediaKeyAction, MediaMetadata};
use crate::core::queue::{QueueEntry, QueueSource, QueueState, ytm_track_id};
use crate::core::session_store::{SavedQueueEntry, SavedSession, load_session, remove_session, save_session};
use crate::core::stream::youtube::{
    ResolveRequest, ResolveResponse, StreamRequest, StreamResult, find_js_runtime, find_yt_dlp,
    spawn_prefetch_pool, spawn_resolver_cancellable, spawn_stream_worker,
};
use crate::core::types::{
    AudioCommand, AudioEvent, OutputMode, PlaybackSnapshot, PlayerView, RadioStation, RequestId,
    SortDir, SortField, SourceTab, TrackId, TrackMeta, TrackSource, TransportState,
};
use crate::core::ytm::model::{YtmCapabilities, YtmItem};
use crate::core::ytm::worker::{CatalogRequest, CatalogResponse};
use crate::ui::hitboxes::HitboxRegistry;
use crate::ui::settings::SettingsState;
use crate::ui::text_input::TextField;
use crossbeam_channel::{Receiver, Sender};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

pub struct PendingDevice {
    request_id: RequestId,
    pub device: Option<String>,
    pub mode_only: bool,
    #[cfg(windows)]
    pub mode: OutputMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SleepTimer {
    Off,
    EndOfTrack,
    Until(Instant),
}

const CROSSFADE_STEPS: [u8; 6] = [0, 2, 4, 6, 8, 10];
const SLEEP_STEPS_MINS: [u64; 4] = [15, 30, 45, 60];

#[cfg(test)]
#[derive(Default)]
enum ConfigTestTarget {
    #[default]
    Normal,
    InMemory,
    File(PathBuf),
}

pub struct App {
    pub config: AppConfig,
    saved_config: AppConfig,
    pub config_save_error: Option<String>,
    pub audio: AudioEngine,
    pub snapshot: PlaybackSnapshot,
    pub analyzer: AudioAnalyzer,
    pub cover: CoverRenderer,
    pub graphics: crate::ui::terminal_graphics::GraphicsManager,
    pub art_req_tx: Sender<ArtRequest>,
    pub art_res_rx: Receiver<ArtLoaded>,
    pub loaded_art_track: Option<TrackId>,

    pub lyrics: LyricsState,
    pub lyrics_req_tx: Sender<LyricsRequest>,
    pub lyrics_res_rx: Receiver<LyricsLoaded>,
    pub loaded_lyrics_track: Option<TrackId>,
    pub lyrics_scroll: usize,
    pub view_mode: PlayerView,
    tab_views: [PlayerView; 4],
    pub zen_hands: bool,

    pub library_rx: Receiver<LibraryEvent>,
    pub scan_cancel: Arc<AtomicBool>,
    pub scanning: bool,
    pub scanned_count: usize,
    pub roots: Vec<PathBuf>,

    pub tracks_by_id: HashMap<TrackId, TrackMeta>,
    pub all_tracks: Vec<TrackMeta>,
    pub visible_ids: Vec<TrackId>,
    pub local_rows: Vec<LocalRow>,
    pub local: LocalState,
    pub selected_idx: usize,
    pub list_scroll: usize,

    pub queue: QueueState,
    pub queue_selected: usize,
    pub queue_scroll: usize,
    queue_search: TextField,
    transport: Transport,
    pub ytm: YtmState,
    catalog_tx: Sender<CatalogRequest>,
    catalog_rx: Receiver<CatalogResponse>,
    resolve_tx: Sender<ResolveRequest>,
    prefetch_tx: Sender<ResolveRequest>,
    resolve_rx: Receiver<ResolveResponse>,
    resolve_gen: Arc<AtomicU64>,
    pending_stream_meta: Option<TrackMeta>,
    pre_mute_volume: f32,

    pub active_tab: SourceTab,
    radio_search: TextField,
    pub search_focused: bool,
    pub show_help: bool,
    pub show_settings: bool,
    pub show_eq: bool,
    pub eq_band: usize,
    pub show_folder_picker: bool,
    pub folder_input: TextField,
    pub folder_presets: Vec<(String, PathBuf)>,
    pub folder_preset_idx: usize,
    pub audio_devices: Vec<String>,
    pub settings: SettingsState,
    pub pending_device: Option<PendingDevice>,

    pub stream_req_tx: Sender<StreamRequest>,
    pub stream_res_rx: Receiver<StreamResult>,
    pub radio_stations: Vec<RadioStation>,
    pub radio_selected: usize,
    pub radio_scroll: usize,
    pub radio_busy: bool,
    pub radio_loaded_once: bool,
    pub stream_now_playing: Option<TrackMeta>,

    pub status_msg: Option<(String, Instant)>,
    pub hitboxes: HitboxRegistry,
    pub should_quit: bool,

    pub discord: DiscordRpc,
    pub media_controls: MediaControls,
    pub sleep_timer: SleepTimer,
    pub ytm_liked_ids: HashSet<String>,
    persist_session: bool,
    last_session_save: Instant,
    last_discord_sync: Instant,
    last_discord_key: Option<(String, String, bool, u64)>,
    last_media_key: Option<(String, String, bool, bool)>,

    next_req_id: RequestId,
    #[cfg(test)]
    test_config: ConfigTestTarget,
}

impl App {
    pub fn new(cli_paths: Vec<PathBuf>) -> Result<Self, String> {
        let config = load_config();
        let startup = resolve_startup_library(&cli_paths, &config);
        let (roots, persist_roots, show_folder_picker, startup_status) = match startup {
            StartupLibrary::Ready { roots, origin } => {
                (roots, origin != LibraryOrigin::Saved, false, None)
            }
            StartupLibrary::SingleFile(path) => (vec![path], false, false, None),
            StartupLibrary::NeedsPicker(message) => (Vec::new(), false, true, message),
        };
        let (audio, analysis_cons, out_rate) = AudioEngine::start(
            config.volume,
            config.audio_device.clone(),
            config.output_mode,
        )?;
        let mut app = Self::with_audio(config, audio, AudioAnalyzer::new(analysis_cons, out_rate));
        app.ytm.capabilities = YtmCapabilities {
            helper: find_yt_dlp().is_some(),
            runtime: find_js_runtime(),
        };
        app.folder_presets = suggested_music_folders();
        app.show_folder_picker = show_folder_picker;
        app.status_msg = startup_status.map(|message| (message, Instant::now()));
        app.roots = deduplicate_roots(roots);
        app.local.cache_path = Some(library_cache_path());
        app.start_library_scan();
        app.restore_ytm_account();
        if app.config.eq_enabled {
            let _ = app.audio.cmd_tx.send(AudioCommand::SetEq {
                enabled: true,
                gains_db: app.config.eq_gains_db,
            });
        }
        if app.config.normalize_volume {
            let _ = app.audio.cmd_tx.send(AudioCommand::SetNormalize(true));
        }
        if app.config.crossfade_secs > 0 {
            let _ = app
                .audio
                .cmd_tx
                .send(AudioCommand::SetCrossfadeSecs(app.config.crossfade_secs));
        }
        app.discord = DiscordRpc::start(
            app.config.discord_rpc,
            app.config.discord_client_id.clone(),
        );
        app.media_controls = MediaControls::start();
        if persist_roots {
            app.persist_library_roots();
        }
        if cli_paths.is_empty() {
            app.persist_session = true;
            app.restore_playback_session();
        }
        Ok(app)
    }

    fn with_audio(config: AppConfig, audio: AudioEngine, analyzer: AudioAnalyzer) -> Self {
        Self::with_audio_inner(config, audio, analyzer, true)
    }

    fn with_audio_inner(
        config: AppConfig,
        audio: AudioEngine,
        analyzer: AudioAnalyzer,
        spawn_workers: bool,
    ) -> Self {
        let snapshot = audio.snapshot();
        let resolve_gen = Arc::new(AtomicU64::new(0));
        let (
            (art_req_tx, art_res_rx),
            (lyrics_req_tx, lyrics_res_rx),
            (stream_req_tx, stream_res_rx),
            (catalog_tx, catalog_rx),
            resolve_tx,
            prefetch_tx,
            resolve_rx,
        ) = if spawn_workers {
            let (resolve_results, resolve_rx) = crossbeam_channel::bounded(32);
            let resolve_tx = spawn_resolver_cancellable(
                "ytm-resolve",
                resolve_results.clone(),
                Arc::clone(&resolve_gen),
            );
            let prefetch_tx = spawn_prefetch_pool(resolve_results, 2);
            (
                spawn_art_worker(),
                spawn_lyrics_worker(),
                spawn_stream_worker(),
                crate::core::ytm::worker::spawn(),
                resolve_tx,
                prefetch_tx,
                resolve_rx,
            )
        } else {
            (
                (crossbeam_channel::bounded(1).0, crossbeam_channel::never()),
                (crossbeam_channel::bounded(1).0, crossbeam_channel::never()),
                (crossbeam_channel::bounded(1).0, crossbeam_channel::never()),
                (crossbeam_channel::bounded(1).0, crossbeam_channel::never()),
                crossbeam_channel::bounded(1).0,
                crossbeam_channel::bounded(1).0,
                crossbeam_channel::never(),
            )
        };
        let pre_mute_volume = if config.volume > 0.0 {
            config.volume
        } else {
            0.8
        };
        Self {
            saved_config: config.clone(),
            zen_hands: config.zen_hands,
            config,
            config_save_error: None,
            audio,
            snapshot,
            analyzer,
            cover: CoverRenderer::new(),
            graphics: Default::default(),
            art_req_tx,
            art_res_rx,
            loaded_art_track: None,
            lyrics: LyricsState::Idle,
            lyrics_req_tx,
            lyrics_res_rx,
            loaded_lyrics_track: None,
            lyrics_scroll: 0,
            view_mode: PlayerView::Split,
            tab_views: [PlayerView::Split; 4],
            library_rx: crossbeam_channel::never(),
            scan_cancel: Arc::new(AtomicBool::new(false)),
            scanning: false,
            scanned_count: 0,
            roots: Vec::new(),
            tracks_by_id: HashMap::new(),
            all_tracks: Vec::new(),
            visible_ids: Vec::new(),
            local_rows: Vec::new(),
            local: LocalState::default(),
            selected_idx: 0,
            list_scroll: 0,
            queue: QueueState::default(),
            queue_selected: 0,
            queue_scroll: 0,
            queue_search: TextField::default(),
            transport: Transport::default(),
            ytm: YtmState::default(),
            catalog_tx,
            catalog_rx,
            resolve_tx,
            prefetch_tx,
            resolve_rx,
            resolve_gen,
            pending_stream_meta: None,
            pre_mute_volume,
            active_tab: SourceTab::Local,
            radio_search: TextField::default(),
            search_focused: false,
            show_help: false,
            show_settings: false,
            show_eq: false,
            eq_band: 0,
            show_folder_picker: false,
            folder_input: TextField::default(),
            folder_presets: Vec::new(),
            folder_preset_idx: 0,
            audio_devices: Vec::new(),
            settings: SettingsState::default(),
            pending_device: None,
            stream_req_tx,
            stream_res_rx,
            radio_stations: Vec::new(),
            radio_selected: 0,
            radio_scroll: 0,
            radio_busy: false,
            radio_loaded_once: false,
            stream_now_playing: None,
            status_msg: None,
            hitboxes: HitboxRegistry::default(),
            should_quit: false,
            discord: DiscordRpc::disabled(),
            media_controls: MediaControls::disabled(),
            sleep_timer: SleepTimer::Off,
            ytm_liked_ids: HashSet::new(),
            persist_session: false,
            last_session_save: Instant::now(),
            last_discord_sync: Instant::now(),
            last_discord_key: None,
            last_media_key: None,
            next_req_id: 1,
            #[cfg(test)]
            test_config: ConfigTestTarget::Normal,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        config: AppConfig,
    ) -> (Self, Receiver<AudioCommand>, Sender<AudioEvent>) {
        use ringbuf::traits::Split;
        let (audio, commands, events) = AudioEngine::for_test(config.volume);
        let (_, analysis) = ringbuf::HeapRb::new(16384).split();
        let mut app = Self::with_audio_inner(config, audio, AudioAnalyzer::new(analysis, 48_000), false);
        app.test_config = ConfigTestTarget::InMemory;
        (app, commands, events)
    }

    fn persist_config(&mut self) {
        let save = || crate::config::save_config_changes(&self.saved_config, &self.config);
        #[cfg(not(test))]
        let result = save();
        #[cfg(test)]
        let result = match &self.test_config {
            ConfigTestTarget::File(path) => {
                crate::config::save_config_changes_for_test(path, &self.saved_config, &self.config)
            }
            ConfigTestTarget::InMemory => Ok(()),
            ConfigTestTarget::Normal => save(),
        };
        match result {
            Ok(()) => {
                self.saved_config = self.config.clone();
                self.config_save_error = None;
            }
            Err(error) => {
                self.config_save_error = Some(format!("Не удалось сохранить настройки: {error}"));
            }
        }
    }

    fn persist_library_roots(&mut self) {
        self.config.library_roots.clone_from(&self.roots);
        self.persist_config();
    }

    fn alloc_req(&mut self) -> RequestId {
        let id = self.next_req_id;
        self.next_req_id += 1;
        id
    }

    pub fn set_status(&mut self, msg: impl Into<String>) {
        self.status_msg = Some((msg.into(), Instant::now()));
    }

    pub fn current_track(&self) -> Option<&TrackMeta> {
        let tid = self.snapshot.track_id?;
        if let Some(local) = self.local_track(tid) {
            return Some(local);
        }
        if let Some(ref stream) = self.stream_now_playing
            && stream.id == tid
        {
            return Some(stream);
        }
        None
    }

    pub fn tick(&mut self, dt_secs: f32) {
        self.handle_ytm_account();
        self.snapshot = self.audio.snapshot();
        while let Ok(response) = self.catalog_rx.try_recv() {
            self.handle_catalog(response);
        }
        while let Ok(response) = self.resolve_rx.try_recv() {
            self.handle_resolve(response);
        }

        // Downloads, helper installation and station discovery run on the auxiliary lane.
        let mut refresh_library = false;
        while let Ok(res) = self.stream_res_rx.try_recv() {
            match res {
                StreamResult::YtDownload { generation, result } => {
                    // A completed download changes the library even if the account changed.
                    if let Ok((_, folder)) = &result {
                        refresh_library |= self.roots.iter().any(|root| folder.starts_with(root));
                    }
                    if generation == self.ytm.session_generation {
                        match result {
                            Ok((title, path)) => {
                                self.set_status(format!("Скачано: {title} → {}", path.display()))
                            }
                            Err(message) => self.set_status(message),
                        }
                    }
                }
                StreamResult::YtHelperInstalled(path) => {
                    self.ytm.helper_installing = false;
                    self.ytm.helper_error = None;
                    self.ytm.capabilities.helper = true;
                    self.ytm.capabilities.runtime = find_js_runtime();
                    self.ytm.playback_error = None;
                    self.set_status(format!("yt-dlp установлен: {}", path.display()));
                }
                StreamResult::RadioSearchDone(stations) => {
                    self.radio_busy = false;
                    self.radio_loaded_once = true;
                    // Put user favorites first, then search results (deduped by uuid)
                    let mut combined = self.config.favorite_stations.clone();
                    let fav_ids: HashSet<String> =
                        combined.iter().map(|s| s.uuid.clone()).collect();
                    for s in stations {
                        if !fav_ids.contains(&s.uuid) {
                            combined.push(s);
                        }
                    }
                    self.radio_stations = combined;
                    self.radio_selected = 0;
                    self.radio_scroll = 0;
                }
                StreamResult::YtHelperFailed(message) => {
                    self.ytm.helper_installing = false;
                    self.ytm.helper_error = Some(message.clone());
                    self.set_status(message);
                }
                StreamResult::RadioSearchFailed(message) => {
                    self.radio_busy = false;
                    self.set_status(message);
                }
            }
        }
        if refresh_library {
            self.start_library_scan();
        }

        if let Some((_, ts)) = &self.status_msg
            && ts.elapsed().as_secs() >= 5
        {
            self.status_msg = None;
        }

        // Drain audio events
        while let Ok(evt) = self.audio.evt_rx.try_recv() {
            match evt {
                AudioEvent::Opened { request_id, .. } => self.handle_opened(request_id),
                AudioEvent::TrackChanged {
                    track_id,
                    transition,
                    ..
                } => {
                    if self.handle_gapless(transition, track_id) {
                        self.prime_next_track();
                    }
                }
                AudioEvent::Ended {
                    track_id,
                    request_id,
                } => self.handle_end_event(request_id, track_id),
                AudioEvent::SourceExpired {
                    request_id,
                    track_id,
                    position_ms,
                    autoplay,
                } => self.handle_expired(request_id, track_id, position_ms, autoplay),
                AudioEvent::StreamMetadata { title } => {
                    if let Some(ref mut meta) = self.stream_now_playing
                        && self.snapshot.track_id == Some(meta.id)
                        && matches!(meta.source, TrackSource::LiveStream { .. })
                    {
                        if let Some((a, t)) = title.split_once(" - ") {
                            meta.artist = a.trim().to_string();
                            meta.title = t.trim().to_string();
                        } else {
                            meta.title = title;
                        }
                    }
                }
                AudioEvent::Error { message, .. } => {
                    self.set_status(message);
                }
                AudioEvent::SeekCompleted { request_id, .. } => {
                    self.handle_seek_completed(request_id)
                }
                AudioEvent::TransportChanged(_) => {}
                AudioEvent::DeviceConfirmed {
                    request_id,
                    format,
                    analysis,
                } => {
                    self.finish_device_switch(request_id, Some(format), Some(analysis), None);
                }
                AudioEvent::DeviceFailed {
                    request_id,
                    active,
                    analysis,
                    message,
                } => {
                    self.finish_device_switch(request_id, active, analysis, Some(message));
                }
            }
        }

        let is_playing = self.snapshot.state == TransportState::Playing;
        self.cover
            .update(dt_secs, is_playing, self.config.cover_mode);

        // Request artwork whenever active track changes
        if let Some(tid) = self.snapshot.track_id
            && self.loaded_art_track != Some(tid)
        {
            self.loaded_art_track = Some(tid);
            if let Some(meta) = self.current_track().cloned() {
                let _ = self.art_req_tx.try_send(ArtRequest {
                    track_id: tid,
                    source: meta.source,
                });
            } else {
                self.cover.set_texture(
                    Arc::new(CoverTexture::procedural(tid)),
                    self.config.transition_particles,
                );
            }
        }

        // Apply loaded artwork if it matches the currently playing track
        while let Ok(loaded) = self.art_res_rx.try_recv() {
            if self.snapshot.track_id == Some(loaded.track_id)
                || self.loaded_art_track == Some(loaded.track_id)
            {
                self.cover
                    .set_texture(loaded.texture, self.config.transition_particles);
            }
        }

        // Request lyrics whenever active track changes
        if let Some(tid) = self.snapshot.track_id
            && self.loaded_lyrics_track != Some(tid)
        {
            self.loaded_lyrics_track = Some(tid);
            self.lyrics_scroll = 0;
            if let Some(meta) = self.current_track().cloned() {
                self.lyrics = LyricsState::Loading { track_id: tid };
                let _ = self.lyrics_req_tx.try_send(LyricsRequest {
                    track_id: tid,
                    source: meta.source,
                    artist: meta.artist,
                    title: meta.title,
                    album: meta.album,
                    duration_ms: meta.duration_ms,
                });
            }
        }

        // Apply loaded lyrics only if they still match the current track
        while let Ok(loaded) = self.lyrics_res_rx.try_recv() {
            if self.loaded_lyrics_track == Some(loaded.track_id) {
                self.lyrics = loaded.state;
            }
        }

        self.refresh_prefetch_near_eof();
        self.prefetch_mix();
        self.analyzer.update(dt_secs, is_playing);

        self.drain_library_events();
        let mut media_actions = Vec::new();
        while let Some(action) = self.media_controls.try_recv() {
            media_actions.push(action);
        }
        for action in media_actions {
            match action {
                MediaKeyAction::Play => match self.snapshot.state {
                    TransportState::Paused => {
                        let _ = self.audio.cmd_tx.send(AudioCommand::SetPaused(false));
                    }
                    TransportState::Stopped => self.play_or_restart_queue(),
                    _ => {}
                },
                MediaKeyAction::Pause => {
                    if self.snapshot.state == TransportState::Playing {
                        let _ = self.audio.cmd_tx.send(AudioCommand::SetPaused(true));
                    }
                }
                MediaKeyAction::Next => self.next_track(),
                MediaKeyAction::Previous => self.prev_track(),
                MediaKeyAction::Stop => {
                    if self.snapshot.state == TransportState::Playing {
                        let _ = self.audio.cmd_tx.send(AudioCommand::SetPaused(true));
                    }
                }
            }
        }
        if let SleepTimer::Until(deadline) = self.sleep_timer
            && Instant::now() >= deadline
        {
            self.sleep_timer = SleepTimer::Off;
            if matches!(
                self.snapshot.state,
                TransportState::Playing | TransportState::Buffering
            ) {
                let _ = self.audio.cmd_tx.send(AudioCommand::SetPaused(true));
            }
            self.set_status("Таймер сна: воспроизведение на паузе");
        }
        self.sync_discord_presence();
        self.sync_media_controls();
        if self.persist_session
            && self.last_session_save.elapsed() >= std::time::Duration::from_secs(15)
        {
            self.last_session_save = Instant::now();
            self.save_playback_session();
        }
    }

    fn drain_library_events(&mut self) {
        let mut dirty = false;
        while let Ok(event) = self.library_rx.try_recv() {
            dirty |= self.apply_library_event(event);
        }
        if dirty {
            self.reindex_library();
        }
    }

    pub fn select_track_in_list(&mut self, id: TrackId) {
        let selected = if let Some(slot) = self.queue.original_slot_for_local(&self.visible_ids)
            && self.visible_ids.get(slot) == Some(&id)
        {
            self.local_rows
                .iter()
                .enumerate()
                .filter(|(_, row)| row.track.is_some())
                .nth(slot)
                .map(|(idx, _)| idx)
        } else if self
            .local_rows
            .get(self.selected_idx)
            .is_some_and(|row| row.track == Some(id))
        {
            Some(self.selected_idx)
        } else {
            self.local_rows.iter().position(|row| row.track == Some(id))
        };
        if let Some(idx) = selected {
            self.selected_idx = idx;
        }
    }

    pub fn toggle_pause(&mut self) {
        match self.snapshot.state {
            TransportState::Playing => {
                let _ = self.audio.cmd_tx.send(AudioCommand::SetPaused(true));
            }
            TransportState::Paused => {
                let _ = self.audio.cmd_tx.send(AudioCommand::SetPaused(false));
            }
            TransportState::Stopped => self.play_or_restart_queue(),
            TransportState::Buffering => {}
        }
    }

    pub fn seek_relative_ms(&mut self, delta_ms: i64) {
        if !self.snapshot.seekable {
            return;
        }
        let target = self
            .snapshot
            .position_ms
            .saturating_add_signed(delta_ms)
            .min(self.snapshot.duration_ms.unwrap_or(u64::MAX));
        self.seek_to_ms(target);
    }

    pub fn set_volume_live(&mut self, value: f32, persist: bool) {
        let rounded = (value.clamp(0.0, 1.0) * 100.0).round() / 100.0;
        if rounded > 0.0 {
            self.pre_mute_volume = rounded;
        }
        self.config.volume = rounded;
        let _ = self
            .audio
            .cmd_tx
            .send(AudioCommand::SetVolume(self.config.volume));
        if persist {
            self.persist_config();
        }
    }

    pub fn set_volume(&mut self, value: f32) {
        self.set_volume_live(value, true);
    }

    pub fn commit_volume(&mut self) {
        if (self.config.volume - self.saved_config.volume).abs() > f32::EPSILON {
            self.persist_config();
        }
    }

    pub fn adjust_volume(&mut self, delta: f32) {
        self.set_volume(self.config.volume + delta);
    }

    pub fn toggle_mute(&mut self) {
        if self.config.volume > 0.0 {
            self.pre_mute_volume = self.config.volume;
            self.set_volume(0.0);
        } else {
            let restore = if self.pre_mute_volume > 0.0 {
                self.pre_mute_volume
            } else {
                0.8
            };
            self.set_volume(restore);
        }
    }

    pub fn cycle_cover_mode(&mut self) {
        self.hitboxes.invalidate();
        self.config.cover_mode = self.config.cover_mode.next();
        self.persist_config();
    }

    pub fn cycle_glyph_palette(&mut self) {
        self.hitboxes.invalidate();
        self.config.glyph_palette = self.config.glyph_palette.next();
        self.graphics.invalidate();
        self.persist_config();
    }

    pub fn toggle_zen_hands(&mut self) {
        if !self.view_mode.is_centered_zen() || self.has_modal() {
            return;
        }
        self.zen_hands = !self.zen_hands;
        self.config.zen_hands = self.zen_hands;
        self.hitboxes.invalidate();
        self.graphics.invalidate();
        self.persist_config();
    }

    pub fn cycle_visualizer_mode(&mut self) {
        self.hitboxes.invalidate();
        self.config.visualizer_mode = self.config.visualizer_mode.next();
        self.persist_config();
    }

    pub fn cycle_player_view(&mut self) {
        if self.showing_ytm() {
            self.ytm.expanded = true;
            self.show_split();
            self.hitboxes.invalidate();
            return;
        }
        self.view_mode = self.view_mode.next();
        self.hitboxes.invalidate();
        if self.view_mode == PlayerView::SideQueue {
            self.sync_queue_selection_to_current();
        }
        if let Some(layout) = self.view_mode.zen_layout() {
            self.config.zen_layout = layout;
            self.persist_config();
        }
    }

    pub fn show_split(&mut self) {
        if self.view_mode != PlayerView::Split {
            self.view_mode = PlayerView::Split;
            self.hitboxes.invalidate();
        }
    }

    pub fn has_modal(&self) -> bool {
        self.show_settings
            || self.show_eq
            || self.show_folder_picker
            || self.show_help
            || self.ytm.account.dialog.is_some()
    }

    pub fn scroll_lyrics(&mut self, delta: isize) {
        if let LyricsState::Plain { lines, .. } = &self.lyrics {
            let max_s = lines.len().saturating_sub(1);
            self.lyrics_scroll =
                (self.lyrics_scroll as isize + delta).clamp(0, max_s as isize) as usize;
        }
    }

    pub fn cycle_sort(&mut self, reverse_dir_only: bool) {
        if reverse_dir_only {
            self.config.sort_dir = self.config.sort_dir.toggle();
        } else {
            self.config.sort_field = self.config.sort_field.next();
            self.config.sort_dir = match self.config.sort_field {
                SortField::DateAdded | SortField::Quality => SortDir::Desc,
                _ => SortDir::Asc,
            };
        }
        self.persist_config();
        self.reindex_library();
    }

    pub fn move_selection(&mut self, delta: isize) {
        if self.local_rows.is_empty() {
            self.selected_idx = 0;
            return;
        }
        let max_idx = self.local_rows.len() - 1;
        let next = (self.selected_idx as isize + delta).clamp(0, max_idx as isize) as usize;
        self.selected_idx = next;
    }

    pub fn open_folder_picker(&mut self) {
        self.hitboxes.invalidate();
        self.search_focused = false;
        self.folder_presets = suggested_music_folders();
        let initial_path = self
            .roots
            .first()
            .filter(|root| root.is_dir())
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        self.folder_input.set(&initial_path);
        self.folder_preset_idx = 0;
        self.show_folder_picker = true;
    }

    pub fn close_folder_picker(&mut self) {
        self.show_folder_picker = false;
        self.hitboxes.invalidate();
    }

    pub fn set_library_folder(&mut self, path: PathBuf) {
        let roots = match normalize_roots(&[path]) {
            Ok(roots) => roots,
            Err(message) => {
                self.set_status(message);
                return;
            }
        };
        self.roots = roots;
        self.persist_library_roots();
        self.reset_local_library();
        self.close_folder_picker();
        self.close_settings();
        self.start_library_scan();
        self.set_status(format!("Папка библиотеки: {}", self.roots[0].display()));
    }

    pub fn search_field(&self) -> &TextField {
        match self.active_tab {
            SourceTab::Local => self.local.search(),
            SourceTab::YouTube => &self.ytm.search,
            SourceTab::Radio => &self.radio_search,
            SourceTab::Queue => &self.queue_search,
        }
    }

    pub fn search_field_mut(&mut self) -> &mut TextField {
        match self.active_tab {
            SourceTab::Local => self.local.search_mut(),
            SourceTab::YouTube => &mut self.ytm.search,
            SourceTab::Radio => &mut self.radio_search,
            SourceTab::Queue => &mut self.queue_search,
        }
    }

    pub fn switch_tab(&mut self, tab: SourceTab) {
        let previous_tab = self.active_tab;
        self.hitboxes.invalidate();
        self.tab_views[previous_tab as usize] = self.view_mode;
        self.view_mode = self.tab_views[tab as usize];
        self.active_tab = tab;
        self.search_focused = false;
        if tab == SourceTab::Queue && self.queue_search.as_str().is_empty() {
            let max_idx = self.queue.len().saturating_sub(1);
            self.queue_selected = self.queue.current_index().unwrap_or(0).min(max_idx);
        }
        if tab == SourceTab::YouTube {
            if previous_tab == tab {
                self.ytm.expanded = false;
                self.show_split();
            }
            self.start_ytm_browser();
        }
        if tab == SourceTab::Radio && !self.radio_loaded_once && !self.radio_busy {
            self.radio_busy = true;
            let _ = self.stream_req_tx.try_send(StreamRequest::RadioSearch {
                query: String::new(),
            });
        }
    }

    pub fn submit_search(&mut self) {
        self.search_focused = false;
        match self.active_tab {
            SourceTab::Local => self.play_selected(),
            SourceTab::YouTube => self.submit_ytm_search(),
            SourceTab::Radio => {
                let q = self.search_field().as_str().trim().to_string();
                self.radio_busy = true;
                let _ = self
                    .stream_req_tx
                    .try_send(StreamRequest::RadioSearch { query: q });
            }
            SourceTab::Queue => self.play_current_tab_selection(),
        }
    }

    pub fn queue_entry_display(&self, entry: &QueueEntry) -> (String, String, Option<u64>) {
        match &entry.source {
            QueueSource::Local => self.local_track(entry.track_id).map_or_else(
                || ("Локальный трек".to_owned(), String::new(), None),
                |t| {
                    (
                        format!("{} — {}", t.artist, t.title),
                        t.quality_badge(),
                        t.duration_ms,
                    )
                },
            ),
            QueueSource::Ytm(item) => (
                format!("{} — {}", item.artist, item.title),
                "YTM".to_owned(),
                item.duration_ms,
            ),
            QueueSource::Radio(meta) => (
                meta.title.clone(),
                meta.codec.to_ascii_uppercase(),
                None,
            ),
        }
    }

    pub fn queue_entry_parts(
        &self,
        idx: usize,
        entry: &QueueEntry,
    ) -> (String, String, String, Option<u64>) {
        let (artist, title, badge, mut duration_ms) = match &entry.source {
            QueueSource::Local => self.local_track(entry.track_id).map_or_else(
                || (String::new(), "Локальный трек".to_owned(), String::new(), None),
                |t| {
                    (
                        t.artist.clone(),
                        t.title.clone(),
                        t.quality_badge(),
                        t.duration_ms,
                    )
                },
            ),
            QueueSource::Ytm(item) => (
                item.artist.clone(),
                item.title.clone(),
                String::new(),
                item.duration_ms,
            ),
            QueueSource::Radio(meta) => (
                String::new(),
                meta.title.clone(),
                meta.codec.to_ascii_uppercase(),
                None,
            ),
        };
        if duration_ms.is_none() && self.queue.current_index() == Some(idx) {
            duration_ms = self.snapshot.duration_ms;
        }
        (artist, title, badge, duration_ms)
    }

    pub fn queue_filtered_indices(&self) -> Vec<usize> {
        let q = self.queue_search.as_str().trim().to_ascii_lowercase();
        self.queue
            .entries()
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                if q.is_empty() {
                    return true;
                }
                let (label, _, _) = self.queue_entry_display(entry);
                label.to_ascii_lowercase().contains(&q)
            })
            .map(|(idx, _)| idx)
            .collect()
    }

    pub fn is_queue_active(&self) -> bool {
        (self.active_tab == SourceTab::Queue && self.view_mode == PlayerView::Split)
            || self.view_mode == PlayerView::SideQueue
    }

    pub fn sync_queue_selection_to_current(&mut self) {
        if self.view_mode == PlayerView::SideQueue || self.queue_search.as_str().is_empty() {
            let max_idx = self.queue.len().saturating_sub(1);
            self.queue_selected = self.queue.current_index().unwrap_or(0).min(max_idx);
        }
    }

    pub fn move_queue_selection(&mut self, delta: isize) {
        let len = if self.view_mode == PlayerView::SideQueue {
            self.queue.len()
        } else {
            self.queue_filtered_indices().len()
        };
        if len == 0 {
            self.queue_selected = 0;
        } else {
            let max_i = len - 1;
            self.queue_selected =
                (self.queue_selected as isize + delta).clamp(0, max_i as isize) as usize;
        }
    }

    pub fn click_queue_row(&mut self, row: usize) {
        let idx = self.queue_scroll + row;
        if self.view_mode == PlayerView::SideQueue {
            if idx < self.queue.len() {
                self.queue_selected = idx;
                self.play_queue_index(idx);
            }
        } else {
            let filtered = self.queue_filtered_indices();
            if let Some(&pos) = filtered.get(idx) {
                self.queue_selected = idx;
                self.play_queue_index(pos);
            }
        }
    }

    pub fn play_selected_queue_item(&mut self) {
        if self.view_mode == PlayerView::SideQueue {
            if self.queue_selected < self.queue.len() {
                self.play_queue_index(self.queue_selected);
            }
        } else {
            let filtered = self.queue_filtered_indices();
            if let Some(&pos) = filtered.get(self.queue_selected) {
                self.play_queue_index(pos);
            }
        }
    }

    pub fn play_current_tab_selection(&mut self) {
        match self.active_tab {
            SourceTab::Local => self.play_selected(),
            SourceTab::YouTube => self.ytm_activate(),
            SourceTab::Queue => {
                let filtered = self.queue_filtered_indices();
                if let Some(&pos) = filtered.get(self.queue_selected) {
                    self.play_queue_index(pos);
                }
            }
            SourceTab::Radio => {
                if let Some(st) = self.radio_stations.get(self.radio_selected).cloned() {
                    let tid = hash_str(&format!("radio:{}", st.uuid));
                    let meta = TrackMeta {
                        id: tid,
                        source: TrackSource::LiveStream {
                            url: st.url_resolved.clone(),
                            station_name: st.name.clone(),
                            station_uuid: Some(st.uuid.clone()),
                        },
                        file_name: st.name.clone(),
                        title: st.name.clone(),
                        artist: format!("RADIO · {}", st.country),
                        album: "Radio".to_string(),
                        album_artist: None,
                        track_number: None,
                        disc_number: None,
                        duration_ms: None,
                        container: "live".to_string(),
                        codec: st.codec.clone(),
                        sample_rate: None,
                        channels: Some(2),
                        bit_depth: None,
                        bitrate_kbps: if st.bitrate > 0 {
                            Some(st.bitrate)
                        } else {
                            None
                        },
                        file_size: 0,
                        mtime_secs: 0,
                        first_seen_secs: 0,
                        search_haystack: String::new(),
                    };
                    self.set_status(format!("Подключение к радио: {}…", st.name));
                    self.start_queue(
                        vec![(tid, QueueSource::Radio(Box::new(meta)))],
                        0,
                        true,
                        None,
                        false,
                    );
                }
            }
        }
    }

    pub fn download_selected_yt(&mut self) {
        if self.active_tab != SourceTab::YouTube {
            return;
        }
        let Some(YtmItem::Track { item, .. }) = self.ytm.selected().cloned() else {
            return;
        };
        let dest = self
            .roots
            .first()
            .cloned()
            .unwrap_or_else(|| PathBuf::from("."));
        self.set_status(format!("Скачиваю «{}» в {}...", item.title, dest.display()));
        let _ = self.stream_req_tx.try_send(StreamRequest::YtDownload {
            session: self.ytm.account.session.clone(),
            generation: self.ytm.session_generation,
            item,
            dest_dir: dest,
        });
    }

    pub fn install_yt_dlp(&mut self) {
        if self.ytm.helper_installing || self.ytm.capabilities.helper {
            return;
        }
        self.ytm.playback_error = None;
        self.ytm.helper_error = None;
        if self
            .stream_req_tx
            .try_send(StreamRequest::YtInstallHelper)
            .is_ok()
        {
            self.ytm.helper_installing = true;
            self.set_status("Скачиваю официальный yt-dlp с GitHub…");
        } else {
            self.ytm.helper_error = Some("Установщик yt-dlp занят. Попробуй ещё раз".into());
        }
    }

    pub fn toggle_favorite_radio(&mut self) {
        if self.active_tab != SourceTab::Radio {
            return;
        }
        let Some(st) = self.radio_stations.get(self.radio_selected).cloned() else {
            return;
        };
        if let Some(pos) = self
            .config
            .favorite_stations
            .iter()
            .position(|f| f.uuid == st.uuid)
        {
            self.config.favorite_stations.remove(pos);
            self.set_status(format!("Убрано из избранного: {}", st.name));
        } else {
            self.config.favorite_stations.push(st.clone());
            self.set_status(format!("Добавлено в избранное ★: {}", st.name));
        }
        self.persist_config();
    }

    pub fn open_settings(&mut self) {
        #[cfg(test)]
        let enumerate = matches!(self.test_config, ConfigTestTarget::Normal);
        #[cfg(not(test))]
        let enumerate = true;
        if enumerate {
            self.audio_devices = list_output_devices();
            self.audio_devices.sort();
            self.audio_devices.dedup();
        }
        self.show_settings = true;
        self.hitboxes.invalidate();
    }

    pub fn close_settings(&mut self) {
        self.show_settings = false;
        self.hitboxes.invalidate();
    }

    pub fn active_device_selection(&self) -> Option<&str> {
        self.config.audio_device.as_deref().filter(|name| {
            self.snapshot
                .output_format
                .as_ref()
                .is_none_or(|output| output.device_name == *name)
        })
    }

    pub fn apply_selected_device(&mut self, device: Option<String>) {
        let mode = self
            .snapshot
            .output_format
            .as_ref()
            .map_or(self.config.output_mode, |out| out.mode);
        self.request_device(device, mode, false);
    }

    #[cfg(windows)]
    pub fn toggle_output_mode(&mut self) {
        let mode = match self
            .snapshot
            .output_format
            .as_ref()
            .map_or(self.config.output_mode, |out| out.mode)
        {
            OutputMode::Shared => OutputMode::Exclusive,
            OutputMode::Exclusive => OutputMode::Shared,
        };
        self.request_device(
            self.active_device_selection().map(str::to_owned),
            mode,
            true,
        );
    }

    fn request_device(&mut self, device: Option<String>, mode: OutputMode, mode_only: bool) {
        if self.pending_device.is_some() {
            self.set_status("Дождись завершения смены аудиовыхода");
            return;
        }
        let request_id = self.alloc_req();
        if let Err(error) = self.audio.cmd_tx.try_send(AudioCommand::SetDevice {
            request_id,
            device_name: device.clone(),
            mode,
        }) {
            self.set_status(format!("Не удалось запросить смену аудиовыхода: {error}"));
            return;
        }
        self.pending_device = Some(PendingDevice {
            request_id,
            device,
            mode_only,
            #[cfg(windows)]
            mode,
        });
        self.set_status("Переключаю аудиовыход…");
    }

    fn finish_device_switch(
        &mut self,
        request_id: RequestId,
        format: Option<crate::core::types::OutputFormatInfo>,
        analysis: Option<crate::core::types::AnalysisConsumer>,
        failure: Option<String>,
    ) {
        let Some(pending) = self
            .pending_device
            .take_if(|pending| pending.request_id == request_id)
        else {
            return;
        };
        if let (Some(format), Some(analysis)) = (&format, analysis) {
            self.analyzer = AudioAnalyzer::new(analysis, format.sample_rate);
        }
        self.snapshot.output_format = format.clone();

        if let Some(message) = failure {
            self.set_status(format!("Ошибка смены аудиовыхода: {message}"));
        } else if let Some(format) = format {
            // None continues to follow the system default on the next launch.
            self.config.audio_device = pending.device.map(|_| format.device_name.clone());
            self.config.output_mode = format.mode;
            self.persist_config();
            self.set_status(format!(
                "Вывод: {} · {:?} · {} Гц",
                format.device_name, format.mode, format.sample_rate
            ));
            self.refresh_prime_after_output_change();
        }
    }

    pub fn move_active_list(&mut self, delta: isize) {
        self.hitboxes.invalidate();
        match self.active_tab {
            SourceTab::Local => self.move_selection(delta),
            SourceTab::YouTube => self.ytm_move_grid(0, delta),
            SourceTab::Radio => {
                if !self.radio_stations.is_empty() {
                    let max_i = self.radio_stations.len() - 1;
                    self.radio_selected =
                        (self.radio_selected as isize + delta).clamp(0, max_i as isize) as usize;
                }
            }
            SourceTab::Queue => {
                let len = self.queue_filtered_indices().len();
                if len == 0 {
                    self.queue_selected = 0;
                } else {
                    let max_i = len - 1;
                    self.queue_selected =
                        (self.queue_selected as isize + delta).clamp(0, max_i as isize) as usize;
                }
            }
        }
    }

    pub fn click_active_list_row(&mut self, row: usize) {
        match self.active_tab {
            SourceTab::Local => {
                let idx = self.list_scroll + row;
                if idx < self.local_rows.len() {
                    self.selected_idx = idx;
                    self.play_selected();
                }
            }
            SourceTab::YouTube => {}
            SourceTab::Radio => {
                let idx = self.radio_scroll + row;
                if idx < self.radio_stations.len() {
                    self.radio_selected = idx;
                    self.play_current_tab_selection();
                }
            }
            SourceTab::Queue => {
                let filtered = self.queue_filtered_indices();
                let idx = self.queue_scroll + row;
                if let Some(&pos) = filtered.get(idx) {
                    self.queue_selected = idx;
                    self.play_queue_index(pos);
                }
            }
        }
    }

    pub fn toggle_icon_set(&mut self) {
        self.config.icon_set = self.config.icon_set.toggle();
        self.persist_config();
    }

    pub fn open_eq(&mut self) {
        self.eq_band = self.eq_band.min(EQ_BANDS - 1);
        self.show_eq = true;
        self.hitboxes.invalidate();
    }

    pub fn close_eq(&mut self) {
        self.show_eq = false;
        self.hitboxes.invalidate();
    }

    pub fn set_eq_live(&mut self, enabled: bool, gains_db: [i8; EQ_BANDS], persist: bool) {
        let clamped = gains_db.map(|g| g.clamp(EQ_MIN_DB, EQ_MAX_DB));
        self.config.eq_enabled = enabled;
        self.config.eq_gains_db = clamped;
        let _ = self.audio.cmd_tx.send(AudioCommand::SetEq {
            enabled,
            gains_db: clamped,
        });
        if persist {
            self.persist_config();
        }
    }

    pub fn set_eq(&mut self, enabled: bool, gains_db: [i8; EQ_BANDS]) {
        self.set_eq_live(enabled, gains_db, true);
    }

    pub fn commit_eq(&mut self) {
        if self.config.eq_enabled != self.saved_config.eq_enabled
            || self.config.eq_gains_db != self.saved_config.eq_gains_db
        {
            self.persist_config();
        }
    }

    pub fn set_eq_band_live(&mut self, band: usize, gain_db: i8, persist: bool) {
        if band >= EQ_BANDS {
            return;
        }
        let mut gains = self.config.eq_gains_db;
        gains[band] = gain_db.clamp(EQ_MIN_DB, EQ_MAX_DB);
        self.set_eq_live(true, gains, persist);
    }

    pub fn apply_eq_preset(&mut self, preset: EqPreset) {
        self.set_eq(preset != EqPreset::Off, preset.gains());
    }

    pub fn toggle_eq_enabled(&mut self) {
        self.set_eq(!self.config.eq_enabled, self.config.eq_gains_db);
    }

    pub fn reset_eq_all(&mut self) {
        self.set_eq(false, [0; EQ_BANDS]);
    }

    pub fn cycle_eq_preset(&mut self, delta: isize) {
        let (enabled, gains) =
            EqPreset::cycle(self.config.eq_enabled, self.config.eq_gains_db, delta);
        self.set_eq(enabled, gains);
    }

    pub fn adjust_eq_band(&mut self, band: usize, delta: i8) {
        if band >= EQ_BANDS {
            return;
        }
        let mut gains = self.config.eq_gains_db;
        gains[band] = gains[band].saturating_add(delta).clamp(EQ_MIN_DB, EQ_MAX_DB);
        self.set_eq(true, gains);
    }

    pub fn reset_eq_band(&mut self, band: usize) {
        if band >= EQ_BANDS {
            return;
        }
        let mut gains = self.config.eq_gains_db;
        gains[band] = 0;
        let enabled = self.config.eq_enabled && gains.iter().any(|&g| g != 0);
        self.set_eq(enabled, gains);
    }

    pub fn toggle_discord_rpc(&mut self) {
        self.config.discord_rpc = !self.config.discord_rpc;
        self.discord.configure(
            self.config.discord_rpc,
            self.config.discord_client_id.clone(),
        );
        self.last_discord_key = None;
        self.persist_config();
    }

    pub fn toggle_normalize_volume(&mut self) {
        self.config.normalize_volume = !self.config.normalize_volume;
        let _ = self
            .audio
            .cmd_tx
            .send(AudioCommand::SetNormalize(self.config.normalize_volume));
        self.persist_config();
    }

    pub fn cycle_crossfade(&mut self, delta: isize) {
        let idx = CROSSFADE_STEPS
            .iter()
            .position(|&s| s == self.config.crossfade_secs)
            .unwrap_or(0);
        let len = CROSSFADE_STEPS.len() as isize;
        let next = (idx as isize + delta).rem_euclid(len) as usize;
        self.config.crossfade_secs = CROSSFADE_STEPS[next];
        let _ = self
            .audio
            .cmd_tx
            .send(AudioCommand::SetCrossfadeSecs(self.config.crossfade_secs));
        self.persist_config();
        self.prime_next_track();
    }

    pub fn cycle_sleep_timer(&mut self) {
        self.cycle_sleep_timer_dir(1);
    }

    pub fn cycle_sleep_timer_dir(&mut self, delta: isize) {
        let now = Instant::now();
        let cur_idx: isize = match self.sleep_timer {
            SleepTimer::Off => 0,
            SleepTimer::EndOfTrack => (SLEEP_STEPS_MINS.len() + 1) as isize,
            SleepTimer::Until(deadline) => {
                let rem_mins = deadline.saturating_duration_since(now).as_secs().div_ceil(60);
                SLEEP_STEPS_MINS
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, m)| m.abs_diff(rem_mins))
                    .map_or(1, |(i, _)| i as isize + 1)
            }
        };
        let total = (SLEEP_STEPS_MINS.len() + 2) as isize;
        let next_idx = (cur_idx + delta).rem_euclid(total) as usize;
        self.sleep_timer = if next_idx == 0 {
            SleepTimer::Off
        } else if next_idx == SLEEP_STEPS_MINS.len() + 1 {
            self.revoke_prime();
            SleepTimer::EndOfTrack
        } else {
            let mins = SLEEP_STEPS_MINS[next_idx - 1];
            SleepTimer::Until(now + std::time::Duration::from_secs(mins * 60))
        };
        self.prime_next_track();
        let label = self.sleep_timer_label();
        self.set_status(format!("Таймер сна: {label}"));
    }

    pub fn sleep_timer_label(&self) -> String {
        match self.sleep_timer {
            SleepTimer::Off => "Выкл".into(),
            SleepTimer::EndOfTrack => "Конец трека".into(),
            SleepTimer::Until(deadline) => {
                let secs = deadline.saturating_duration_since(Instant::now()).as_secs();
                let mins = secs / 60;
                let rem_s = secs % 60;
                format!("{mins}:{rem_s:02}")
            }
        }
    }

    pub fn sleep_timer_badge(&self) -> Option<String> {
        match self.sleep_timer {
            SleepTimer::Off => None,
            SleepTimer::EndOfTrack => Some("☾ трек".into()),
            SleepTimer::Until(_) => Some(format!("☾ {}", self.sleep_timer_label())),
        }
    }

    pub fn clear_audio_cache(&mut self) {
        match crate::core::stream::audio_cache::clear() {
            Ok(removed) => self.set_status(format!("Кэш аудио очищен (удалено файлов: {removed})")),
            Err(err) => self.set_status(format!("Не удалось очистить кэш аудио: {err}")),
        }
    }

    fn build_saved_session(&self) -> Option<SavedSession> {
        if self.queue.is_empty() {
            return None;
        }
        let current_orig = self.queue.current_index();
        let mut entries = Vec::with_capacity(self.queue.len());
        let mut mapped_current = None;
        for (idx, entry) in self.queue.entries().iter().enumerate() {
            let saved = match &entry.source {
                QueueSource::Ytm(item) => Some(SavedQueueEntry::Ytm(item.clone())),
                QueueSource::Local => self.local_track(entry.track_id).and_then(|t| {
                    if let TrackSource::Local(path) = &t.source {
                        Some(SavedQueueEntry::Local(path.clone()))
                    } else {
                        None
                    }
                }),
                QueueSource::Radio(meta) => {
                    if let TrackSource::LiveStream {
                        url,
                        station_name,
                        station_uuid,
                    } = &meta.source
                    {
                        Some(SavedQueueEntry::Radio {
                            title: station_name.clone(),
                            url: url.clone(),
                            codec: meta.codec.clone(),
                            station_uuid: station_uuid.clone(),
                        })
                    } else {
                        None
                    }
                }
            };
            if let Some(saved) = saved {
                if current_orig == Some(idx) {
                    mapped_current = Some(entries.len());
                }
                entries.push(saved);
            }
        }
        if entries.is_empty() {
            return None;
        }
        Some(SavedSession::new(
            entries,
            mapped_current.or(Some(0)),
            self.snapshot.position_ms,
            self.queue.is_mix,
            self.queue.auto_extend,
            self.active_tab,
        ))
    }

    pub fn save_playback_session(&mut self) {
        if !self.persist_session {
            return;
        }
        let path = session_path();
        match self.build_saved_session() {
            Some(saved) => {
                let _ = save_session(&path, &saved);
            }
            None => remove_session(&path),
        }
    }

    fn restore_playback_session(&mut self) {
        let Some(saved) = load_session(&session_path()) else {
            return;
        };
        let empty_cache = HashMap::new();
        let mut restored = Vec::with_capacity(saved.entries.len());
        let mut start_idx = 0usize;
        for (orig_idx, entry) in saved.entries.into_iter().enumerate() {
            let mapped = match entry {
                SavedQueueEntry::Ytm(item) => {
                    let id = ytm_track_id(&item.id);
                    Some((id, QueueSource::Ytm(item)))
                }
                SavedQueueEntry::Local(path) => inspect_file(&path, &empty_cache).map(|meta| {
                    let id = stable_track_id(&path);
                    self.tracks_by_id.insert(id, meta);
                    (id, QueueSource::Local)
                }),
                SavedQueueEntry::Radio {
                    title,
                    url,
                    codec,
                    station_uuid,
                } => {
                    let id = hash_str(&url);
                    let meta = TrackMeta {
                        id,
                        source: TrackSource::LiveStream {
                            url,
                            station_name: title.clone(),
                            station_uuid,
                        },
                        file_name: title.clone(),
                        title,
                        artist: "Радио".into(),
                        album: "Прямой эфир".into(),
                        album_artist: None,
                        track_number: None,
                        disc_number: None,
                        duration_ms: None,
                        container: codec.clone(),
                        codec,
                        sample_rate: None,
                        channels: None,
                        bit_depth: None,
                        bitrate_kbps: None,
                        file_size: 0,
                        mtime_secs: 0,
                        first_seen_secs: 0,
                        search_haystack: String::new(),
                    };
                    Some((id, QueueSource::Radio(Box::new(meta))))
                }
            };
            if let Some(pair) = mapped {
                if saved.current_index == Some(orig_idx) {
                    start_idx = restored.len();
                }
                restored.push(pair);
            }
        }
        if restored.is_empty() {
            return;
        }
        self.active_tab = saved.active_tab;
        if self.active_tab == SourceTab::YouTube {
            self.start_ytm_browser();
        }
        if !matches!(restored[start_idx].1, QueueSource::Local) {
            self.show_folder_picker = false;
        }
        self.restore_queue_paused(
            restored,
            start_idx,
            saved.position_ms,
            saved.is_mix,
            saved.auto_extend,
        );
        self.sync_queue_selection_to_current();
        self.set_status("Сессия и очередь восстановлены · нажми Space");
    }

    fn sync_discord_presence(&mut self) {
        if self.last_discord_sync.elapsed() < std::time::Duration::from_millis(500) {
            return;
        }
        self.last_discord_sync = Instant::now();
        if !self.config.discord_rpc {
            if self.last_discord_key.take().is_some() {
                self.discord.update(None);
            }
            return;
        }

        let playing = self.snapshot.state == TransportState::Playing;
        let info = if self.snapshot.state == TransportState::Stopped {
            None
        } else if let Some(meta) = self.current_track() {
            let cover_url = match &meta.source {
                TrackSource::HttpVod { cover_url, .. } => cover_url.clone(),
                _ => None,
            }
            .or_else(|| {
                self.queue
                    .current_index()
                    .and_then(|pos| self.queue.entry(pos))
                    .and_then(|entry| match &entry.source {
                        QueueSource::Ytm(item) => item.thumbnail.clone(),
                        _ => None,
                    })
            });
            Some((
                meta.title.clone(),
                meta.artist.clone(),
                meta.album.clone(),
                cover_url,
                meta.duration_ms.or(self.snapshot.duration_ms),
            ))
        } else if let Some(pos) = self.queue.current_index()
            && let Some(entry) = self.queue.entry(pos)
        {
            let (artist, title, _, dur) = self.queue_entry_parts(pos, entry);
            let cover_url = match &entry.source {
                QueueSource::Ytm(item) => item.thumbnail.clone(),
                _ => None,
            };
            Some((title, artist, String::new(), cover_url, dur))
        } else {
            None
        };

        let Some((title, artist, album, cover_url, dur_ms)) = info else {
            if self.last_discord_key.take().is_some() {
                self.discord.update(None);
            }
            return;
        };

        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let pos_secs = self.snapshot.position_ms / 1000;
        let start_unix = now_unix.saturating_sub(pos_secs);
        let end_unix = dur_ms
            .filter(|&d| d > self.snapshot.position_ms)
            .map(|d| now_unix + (d - self.snapshot.position_ms) / 1000);

        let unchanged = self.last_discord_key.as_ref().is_some_and(
            |(prev_title, prev_artist, prev_playing, prev_start)| {
                prev_title == &title
                    && prev_artist == &artist
                    && *prev_playing == playing
                    && prev_start.abs_diff(start_unix) <= 2
            },
        );
        if unchanged {
            return;
        }
        self.last_discord_key = Some((title.clone(), artist.clone(), playing, start_unix));
        self.discord.update(Some(DiscordActivity {
            title,
            artist,
            album,
            cover_url,
            playing,
            start_unix: playing.then_some(start_unix),
            end_unix: playing.then_some(end_unix).flatten(),
        }));
    }

    fn sync_media_controls(&mut self) {
        let stopped = self.snapshot.state == TransportState::Stopped;
        let playing = self.snapshot.state == TransportState::Playing;
        let (title, artist, album, cover_url) = if stopped {
            (String::new(), String::new(), String::new(), None)
        } else if let Some(meta) = self.current_track() {
            let cover_url = match &meta.source {
                TrackSource::HttpVod { cover_url, .. } => cover_url.clone(),
                _ => None,
            }
            .or_else(|| {
                self.queue
                    .current_index()
                    .and_then(|pos| self.queue.entry(pos))
                    .and_then(|entry| match &entry.source {
                        QueueSource::Ytm(item) => item.thumbnail.clone(),
                        _ => None,
                    })
            });
            (
                meta.title.clone(),
                meta.artist.clone(),
                meta.album.clone(),
                cover_url,
            )
        } else if let Some(pos) = self.queue.current_index()
            && let Some(entry) = self.queue.entry(pos)
        {
            let (artist, title, _, _) = self.queue_entry_parts(pos, entry);
            let cover_url = match &entry.source {
                QueueSource::Ytm(item) => item.thumbnail.clone(),
                _ => None,
            };
            (title, artist, String::new(), cover_url)
        } else {
            return;
        };

        let key = (title.clone(), artist.clone(), playing, stopped);
        if self.last_media_key.as_ref() == Some(&key) {
            return;
        }
        self.last_media_key = Some(key);
        self.media_controls.update(MediaMetadata {
            title,
            artist,
            album,
            cover_url,
            playing,
            stopped,
        });
    }

    pub fn shutdown(&mut self) -> Option<&str> {
        self.scan_cancel.store(true, Ordering::Relaxed);
        self.save_playback_session();
        self.discord.shutdown();
        self.media_controls.shutdown();
        self.persist_config();
        self.audio.shutdown();
        self.config_save_error.as_deref()
    }
}

fn hash_str(s: &str) -> TrackId {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fft::FFT_SIZE;
    use crate::core::types::{AnalysisConsumer, GlyphPalette, OutputFormatInfo};
    use ringbuf::traits::{Producer, Split};
    use std::fs;

    struct TestConfigFile(PathBuf);

    impl TestConfigFile {
        fn create(config: &AppConfig) -> Self {
            let time = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap();
            let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join(format!(
                "device-config-{}-{}.json",
                std::process::id(),
                time.as_nanos()
            ));
            fs::write(&path, serde_json::to_vec(config).unwrap()).unwrap();
            Self(path)
        }

        fn read(&self) -> AppConfig {
            serde_json::from_slice(&fs::read(&self.0).unwrap()).unwrap()
        }
    }

    impl Drop for TestConfigFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
            let _ = fs::remove_file(self.0.with_extension("lock"));
        }
    }

    fn output(name: &str, sample_rate: u32, mode: OutputMode) -> OutputFormatInfo {
        OutputFormatInfo {
            device_name: name.into(),
            sample_rate,
            channels: 2,
            mode,
        }
    }

    fn analysis_tone(rate: u32) -> AnalysisConsumer {
        let (mut producer, consumer) = ringbuf::HeapRb::new(FFT_SIZE).split();
        for index in 0..FFT_SIZE {
            let sample = (std::f32::consts::TAU * 1300.0 * index as f32 / rate as f32).sin() * 0.6;
            producer.try_push((sample, sample)).unwrap();
        }
        consumer
    }

    #[test]
    fn zen_hands_defaults_off_and_persists_both_toggle_states() {
        let config: AppConfig = serde_json::from_str(r#"{"glyph_palette":"HalfBlock"}"#).unwrap();
        assert!(!config.zen_hands);
        assert_eq!(config.glyph_palette, GlyphPalette::HalfBlock);
        let file = TestConfigFile::create(&config);
        let (mut app, _, _) = App::for_test(config);
        app.test_config = ConfigTestTarget::File(file.0.clone());
        app.view_mode = PlayerView::CoverLyrics;
        app.toggle_zen_hands();
        let saved = file.read();
        assert!(saved.zen_hands);
        assert_eq!(saved.glyph_palette, GlyphPalette::HalfBlock);
        let (restored, _, _) = App::for_test(saved);
        assert!(restored.zen_hands);
        app.toggle_zen_hands();
        assert!(!file.read().zen_hands);
    }

    #[test]
    fn only_a_matching_confirmation_persists_actual_device_and_mode_and_reattaches_fft() {
        let mut config = AppConfig::default();
        config.audio_device = Some("Previous".into());
        let file = TestConfigFile::create(&config);
        let (mut app, commands, events) = App::for_test(config.clone());
        app.test_config = ConfigTestTarget::File(file.0.clone());
        app.audio.set_test_state(TransportState::Playing);

        app.apply_selected_device(Some("Requested".into()));
        let AudioCommand::SetDevice { request_id, .. } = commands.try_recv().unwrap() else {
            panic!("expected SetDevice")
        };
        assert_eq!(file.read(), config);

        let actual = output("Opened", 96_000, OutputMode::Exclusive);
        events
            .send(AudioEvent::DeviceConfirmed {
                request_id: request_id + 1,
                format: actual.clone(),
                analysis: analysis_tone(actual.sample_rate),
            })
            .unwrap();
        app.tick(0.1);
        assert!(app.pending_device.is_some());
        assert_eq!(file.read(), config);
        assert_eq!(app.analyzer.frame().energy, 0.0);

        events
            .send(AudioEvent::DeviceConfirmed {
                request_id,
                format: actual.clone(),
                analysis: analysis_tone(actual.sample_rate),
            })
            .unwrap();
        app.tick(0.1);
        assert!(app.pending_device.is_none());
        assert!(app.analyzer.frame().energy > 0.01);
        let mut expected =
            AudioAnalyzer::new(analysis_tone(actual.sample_rate), actual.sample_rate);
        assert_eq!(app.analyzer.frame().bands, expected.update(0.1, true).bands);
        assert_eq!(file.read().audio_device.as_deref(), Some("Opened"));
        assert_eq!(file.read().output_mode, OutputMode::Exclusive);
        assert_eq!(
            app.snapshot.output_format.as_ref().unwrap().sample_rate,
            96_000
        );
        assert!(matches!(
            commands.try_recv().unwrap(),
            AudioCommand::PrimeNext { .. }
        ));

        let confirmed = file.read();
        app.apply_selected_device(Some("Failed".into()));
        let AudioCommand::SetDevice {
            request_id, mode, ..
        } = commands.try_recv().unwrap()
        else {
            panic!("expected SetDevice")
        };
        assert_eq!(mode, OutputMode::Exclusive);
        events
            .send(AudioEvent::DeviceFailed {
                request_id,
                active: Some(actual),
                analysis: None,
                message: "устройство занято".into(),
            })
            .unwrap();
        app.tick(0.03);
        assert!(app.pending_device.is_none());
        assert_eq!(file.read(), confirmed);
        assert_eq!(app.config, confirmed);
        let active = app.snapshot.output_format.as_ref().unwrap();
        assert_eq!(active.device_name, "Opened");
        assert_eq!(active.mode, OutputMode::Exclusive);
        assert!(
            app.status_msg
                .as_ref()
                .unwrap()
                .0
                .contains("устройство занято")
        );
    }

    #[test]
    fn confirmed_system_default_keeps_following_the_default_device() {
        let mut config = AppConfig::default();
        config.audio_device = Some("Previous".into());
        let (mut app, commands, events) = App::for_test(config);
        app.apply_selected_device(None);
        let AudioCommand::SetDevice {
            request_id,
            device_name: None,
            ..
        } = commands.try_recv().unwrap()
        else {
            panic!("expected system default request")
        };
        events
            .send(AudioEvent::DeviceConfirmed {
                request_id,
                format: output("Current default", 48_000, OutputMode::Shared),
                analysis: analysis_tone(48_000),
            })
            .unwrap();
        app.tick(0.03);
        assert_eq!(app.saved_config.audio_device, None);
        assert_eq!(
            app.snapshot.output_format.unwrap().device_name,
            "Current default"
        );
    }
}
