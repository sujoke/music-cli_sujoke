#![allow(dead_code)]
use crate::core::queue::QueueTransition;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;

pub type TrackId = u64;
pub type RequestId = u64;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrackSource {
    Local(PathBuf),
    HttpVod {
        url: String,
        ext: String,
        headers: Vec<(String, String)>,
        cover_url: Option<String>,
    },
    LiveStream {
        url: String,
        station_name: String,
        station_uuid: Option<String>,
    },
}

impl std::fmt::Debug for TrackSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local(path) => formatter.debug_tuple("Local").field(path).finish(),
            Self::HttpVod { ext, .. } => formatter
                .debug_struct("HttpVod")
                .field("ext", ext)
                .finish_non_exhaustive(),
            Self::LiveStream {
                station_name,
                station_uuid,
                ..
            } => formatter
                .debug_struct("LiveStream")
                .field("station_name", station_name)
                .field("station_uuid", station_uuid)
                .finish_non_exhaustive(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YtTrackItem {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub webpage_url: String,
    pub duration_ms: Option<u64>,
    pub thumbnail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RadioStation {
    pub uuid: String,
    pub name: String,
    pub url_resolved: String,
    pub country: String,
    pub codec: String,
    pub bitrate: u32,
    pub tags: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackMeta {
    pub id: TrackId,
    pub source: TrackSource,
    pub file_name: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    #[serde(default)]
    pub album_artist: Option<String>,
    pub track_number: Option<u32>,
    pub disc_number: Option<u32>,
    pub duration_ms: Option<u64>,
    pub container: String,
    pub codec: String,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub bit_depth: Option<u8>,
    pub bitrate_kbps: Option<u32>,
    pub file_size: u64,
    pub mtime_secs: u64,
    pub first_seen_secs: u64,
    pub search_haystack: String,
}

impl TrackMeta {
    pub fn quality_badge(&self) -> String {
        let codec = if self.codec.is_empty() {
            self.container.to_uppercase()
        } else {
            self.codec.to_uppercase()
        };
        match (self.bit_depth, self.sample_rate, self.bitrate_kbps) {
            (Some(bits), Some(sr), _) if bits >= 16 => {
                let khz = sr as f32 / 1000.0;
                if (khz - khz.round()).abs() < 0.05 {
                    format!("{codec} {bits}/{:.0}", khz)
                } else {
                    format!("{codec} {bits}/{:.1}", khz)
                }
            }
            (_, _, Some(kbps)) if kbps > 0 => format!("{codec} {kbps}k"),
            (_, Some(sr), _) => format!("{codec} {:.1}k", sr as f32 / 1000.0),
            _ => codec,
        }
    }

    pub fn quality_score(&self) -> u64 {
        let lossless_bonus = match self.codec.to_ascii_lowercase().as_str() {
            "flac" | "alac" | "wav" | "pcm" => 1_000_000_000,
            _ => 0,
        };
        let bits = self.bit_depth.unwrap_or(0) as u64 * 1_000_000;
        let sr = self.sample_rate.unwrap_or(0) as u64;
        let kbps = self.bitrate_kbps.unwrap_or(0) as u64 * 100;
        lossless_bonus + bits + sr + kbps
    }

    pub fn duration(&self) -> Option<Duration> {
        self.duration_ms.map(Duration::from_millis)
    }
}

#[derive(Debug, Clone)]
pub struct Playable {
    pub track_id: TrackId,
    pub source: TrackSource,
    pub title: String,
    pub artist: String,
    pub duration_ms: Option<u64>,
}

impl From<&TrackMeta> for Playable {
    fn from(m: &TrackMeta) -> Self {
        Self {
            track_id: m.id,
            source: m.source.clone(),
            title: m.title.clone(),
            artist: m.artist.clone(),
            duration_ms: m.duration_ms,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SourceCapabilities {
    pub seekable: bool,
    pub is_live: bool,
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransportState {
    #[default]
    Stopped,
    Buffering,
    Playing,
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum OutputMode {
    #[default]
    Shared,
    Exclusive,
}

#[derive(Debug, Clone)]
pub struct OutputFormatInfo {
    pub device_name: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub mode: OutputMode,
}

#[derive(Debug, Clone)]
pub struct SourceFormatInfo {
    pub codec: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub bit_depth: Option<u8>,
}

#[derive(Debug, Clone)]
pub enum AudioCommand {
    Open {
        playable: Playable,
        autoplay: bool,
        resume_ms: Option<u64>,
        request_id: RequestId,
    },
    PrimeNext {
        playable: Option<Playable>,
        transition: Option<QueueTransition>,
    },
    SetPaused(bool),
    Seek {
        target_ms: u64,
        request_id: RequestId,
    },
    SetVolume(f32), // 0.0..=1.0
    SetEq {
        enabled: bool,
        gains_db: [i8; 5],
    },
    SetNormalize(bool),
    SetCrossfadeSecs(u8),
    SetDevice {
        request_id: RequestId,
        device_name: Option<String>,
        mode: OutputMode,
    },
    Stop,
    Shutdown,
}

pub type AnalysisConsumer = ringbuf::HeapCons<(f32, f32)>;

pub enum AudioEvent {
    Opened {
        track_id: TrackId,
        capabilities: SourceCapabilities,
        source_format: SourceFormatInfo,
        generation: u64,
        request_id: RequestId,
    },
    TransportChanged(TransportState),
    SeekCompleted {
        request_id: RequestId,
        actual_ms: u64,
    },
    TrackChanged {
        transition: QueueTransition,
        track_id: TrackId,
        source_format: SourceFormatInfo,
        capabilities: SourceCapabilities,
        generation: u64,
    },
    StreamMetadata {
        title: String,
    },
    Ended {
        track_id: TrackId,
        request_id: RequestId,
    },
    SourceExpired {
        request_id: RequestId,
        track_id: TrackId,
        position_ms: u64,
        autoplay: bool,
    },
    DeviceConfirmed {
        request_id: RequestId,
        format: OutputFormatInfo,
        analysis: AnalysisConsumer,
    },
    DeviceFailed {
        request_id: RequestId,
        active: Option<OutputFormatInfo>,
        analysis: Option<AnalysisConsumer>,
        message: String,
    },
    Error {
        message: String,
        recoverable: bool,
    },
}

#[derive(Debug, Clone, Default)]
pub struct PlaybackSnapshot {
    pub track_id: Option<TrackId>,
    pub generation: u64,
    pub position_ms: u64,
    pub duration_ms: Option<u64>,
    pub state: TransportState,
    pub volume: f32,
    pub underruns: u64,
    pub output_format: Option<OutputFormatInfo>,
    pub source_format: Option<SourceFormatInfo>,
    pub seekable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SortField {
    #[default]
    Artist,
    Title,
    Album,
    DateAdded,
    Duration,
    Quality,
}

impl SortField {
    pub fn next(self) -> Self {
        match self {
            Self::Artist => Self::Title,
            Self::Title => Self::Album,
            Self::Album => Self::DateAdded,
            Self::DateAdded => Self::Duration,
            Self::Duration => Self::Quality,
            Self::Quality => Self::Artist,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Artist => "Артист",
            Self::Title => "Название",
            Self::Album => "Альбом",
            Self::DateAdded => "Дата",
            Self::Duration => "Длит.",
            Self::Quality => "Качество",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SortDir {
    #[default]
    Asc,
    Desc,
}

impl SortDir {
    pub fn toggle(self) -> Self {
        match self {
            Self::Asc => Self::Desc,
            Self::Desc => Self::Asc,
        }
    }

    pub fn arrow(self) -> &'static str {
        match self {
            Self::Asc => "↑",
            Self::Desc => "↓",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum IconSet {
    #[default]
    Unicode,
    Ascii,
}

impl IconSet {
    pub fn toggle(self) -> Self {
        match self {
            Self::Unicode => Self::Ascii,
            Self::Ascii => Self::Unicode,
        }
    }
}

impl RepeatMode {
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::All => "All",
            Self::One => "One",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SourceTab {
    #[default]
    Local,
    YouTube,
    Radio,
    Queue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CoverMode {
    #[default]
    Disc,
    Spin3D,
    StaticGlow,
}

impl CoverMode {
    pub fn next(self) -> Self {
        match self {
            Self::Disc => Self::Spin3D,
            Self::Spin3D => Self::StaticGlow,
            Self::StaticGlow => Self::Disc,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Disc => "диск",
            Self::Spin3D => "3d ось",
            Self::StaticGlow => "статика",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum GlyphPalette {
    #[default]
    Ascii,
    HalfBlock,
    Pixel,
}

impl GlyphPalette {
    pub fn next(self) -> Self {
        match self {
            Self::Ascii => Self::HalfBlock,
            Self::HalfBlock => Self::Pixel,
            Self::Pixel => Self::Ascii,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ascii => "ascii",
            Self::HalfBlock => "pixel",
            Self::Pixel => "hd",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Ascii => "ASCII",
            Self::HalfBlock => "Pixel",
            Self::Pixel => "HD",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum VisualizerMode {
    #[default]
    Bars,
    #[serde(alias = "Orbit")]
    Perimeter,
    Off,
}

impl VisualizerMode {
    pub fn next(self) -> Self {
        match self {
            Self::Perimeter => Self::Bars,
            Self::Bars => Self::Off,
            Self::Off => Self::Perimeter,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Bars => "Столбики",
            Self::Perimeter => "Вокруг обложки",
            Self::Off => "Выкл",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlayerView {
    #[default]
    Split,
    CoverLyrics,
    SideLyrics,
    SideQueue,
    CoverOnly,
}

impl PlayerView {
    pub fn is_centered_zen(self) -> bool {
        matches!(self, Self::CoverLyrics | Self::CoverOnly)
    }

    pub fn next(self) -> Self {
        match self {
            Self::Split => Self::CoverLyrics,
            Self::CoverLyrics => Self::SideLyrics,
            Self::SideLyrics => Self::SideQueue,
            Self::SideQueue => Self::CoverOnly,
            Self::CoverOnly => Self::Split,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Split => "Плеер и список",
            Self::CoverLyrics => "Обложка + караоке",
            Self::SideLyrics => "Обложка | текст",
            Self::SideQueue => "Обложка | очередь",
            Self::CoverOnly => "Чистая обложка",
        }
    }

    pub fn zen_layout(self) -> Option<ZenLayout> {
        match self {
            Self::Split => None,
            Self::CoverLyrics => Some(ZenLayout::CoverLyrics),
            Self::SideLyrics => Some(ZenLayout::SideLyrics),
            Self::SideQueue => Some(ZenLayout::SideQueue),
            Self::CoverOnly => Some(ZenLayout::CoverOnly),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ZenLayout {
    #[default]
    CoverLyrics,
    SideLyrics,
    SideQueue,
    CoverOnly,
    Towers, // Legacy config value, normalized when AppConfig is deserialized.
}

pub fn format_time_ms(ms: u64) -> String {
    let total_secs = ms / 1000;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins}:{secs:02}")
}
