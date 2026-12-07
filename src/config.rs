use crate::core::library::{AudioProbe, dir_contains_audio, is_supported_audio};
use crate::core::types::{
    CoverMode, GlyphPalette, IconSet, OutputMode, RadioStation, RepeatMode, SortDir, SortField,
    VisualizerMode, ZenLayout,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, remote = "Self")]
pub struct AppConfig {
    pub version: u32,
    pub library_roots: Vec<PathBuf>,
    pub volume: f32,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    #[serde(default)]
    pub icon_set: IconSet,
    pub sort_field: SortField,
    pub sort_dir: SortDir,
    pub cover_mode: CoverMode,
    pub glyph_palette: GlyphPalette,
    pub visualizer_mode: VisualizerMode,
    pub zen_layout: ZenLayout,
    #[serde(default)]
    pub zen_hands: bool,
    pub transition_particles: bool,
    pub audio_device: Option<String>,
    pub output_mode: OutputMode,
    pub favorite_stations: Vec<RadioStation>,
    #[serde(default)]
    pub ytm_save_session: bool,
    #[serde(default)]
    pub eq_enabled: bool,
    #[serde(default)]
    pub eq_gains_db: [i8; 5],
    #[serde(default)]
    pub normalize_volume: bool,
    #[serde(default)]
    pub crossfade_secs: u8,
    #[serde(default = "default_true")]
    pub discord_rpc: bool,
    #[serde(default)]
    pub discord_client_id: Option<String>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

fn default_true() -> bool {
    true
}

impl Serialize for AppConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        AppConfig::serialize(self, serializer)
    }
}

// Normalize legacy fields together while preserving the existing JSON shape.
impl<'de> Deserialize<'de> for AppConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut config = AppConfig::deserialize(deserializer)?;
        if config.zen_layout == ZenLayout::Towers {
            config.zen_layout = ZenLayout::CoverLyrics;
            config.visualizer_mode = VisualizerMode::Bars;
        }
        Ok(config)
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: 1,
            library_roots: Vec::new(),
            volume: 0.85,
            shuffle: false,
            repeat: RepeatMode::Off,
            icon_set: IconSet::default(),
            sort_field: SortField::Artist,
            sort_dir: SortDir::Asc,
            cover_mode: CoverMode::Disc,
            glyph_palette: GlyphPalette::Ascii,
            visualizer_mode: VisualizerMode::Bars,
            zen_layout: ZenLayout::CoverLyrics,
            zen_hands: false,
            transition_particles: true,
            audio_device: None,
            output_mode: OutputMode::Shared,
            favorite_stations: Vec::new(),
            ytm_save_session: false,
            eq_enabled: false,
            eq_gains_db: [0; 5],
            normalize_volume: false,
            crossfade_secs: 0,
            discord_rpc: true,
            discord_client_id: None,
            extra: BTreeMap::new(),
        }
    }
}

pub fn app_data_dir() -> PathBuf {
    #[cfg(windows)]
    if let Ok(local) = std::env::var("LOCALAPPDATA")
        && !local.is_empty()
    {
        let dir = PathBuf::from(local).join("term-player");
        if fs::create_dir_all(&dir).is_ok() {
            return dir;
        }
    }

    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            let dir = PathBuf::from(xdg).join("term-player");
            if fs::create_dir_all(&dir).is_ok() {
                return dir;
            }
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            let dir = PathBuf::from(home).join(".config").join("term-player");
            if fs::create_dir_all(&dir).is_ok() {
                return dir;
            }
        }
    }

    let fallback = std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(".term-player");
    let _ = fs::create_dir_all(&fallback);
    fallback
}

fn config_path() -> &'static Path {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| app_data_dir().join("config.json"))
}

pub fn library_cache_path() -> PathBuf {
    app_data_dir().join("library_cache.json")
}

pub fn session_path() -> PathBuf {
    app_data_dir().join("session.json")
}

pub fn audio_cache_dir() -> PathBuf {
    app_data_dir().join("audio_cache")
}

pub fn load_config() -> AppConfig {
    let path = config_path();
    match fs::read_to_string(&path) {
        Ok(raw) => serde_json::from_str(&raw).unwrap_or_default(),
        Err(_) => AppConfig::default(),
    }
}

pub fn save_config(cfg: &AppConfig) -> io::Result<()> {
    atomic_write(config_path(), &serde_json::to_vec_pretty(cfg)?)
}

pub fn save_config_changes(previous: &AppConfig, current: &AppConfig) -> io::Result<()> {
    save_config_changes_at(config_path(), previous, current, save_config)
}

#[cfg(test)]
pub(crate) fn save_config_changes_for_test(
    path: &Path,
    previous: &AppConfig,
    current: &AppConfig,
) -> io::Result<()> {
    save_config_changes_at(path, previous, current, |cfg| {
        atomic_write(path, &serde_json::to_vec_pretty(cfg)?)
    })
}

fn save_config_changes_at(
    path: &Path,
    previous: &AppConfig,
    current: &AppConfig,
    write: impl FnOnce(&AppConfig) -> io::Result<()>,
) -> io::Result<()> {
    if previous == current {
        return Ok(());
    }

    let _lock = lock_atomic_write(path)?;
    let mut saved = match fs::read(path) {
        Ok(raw) => serde_json::from_slice(&raw)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => AppConfig::default(),
        Err(err) => return Err(err),
    };
    if merge_config_changes(&mut saved, previous, current) {
        write(&saved)?;
    }
    Ok(())
}

pub fn lock_atomic_write(path: &Path) -> io::Result<fs::File> {
    // Keep the lock separate from the file replaced by the atomic rename.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    Ok(lock)
}

fn merge_config_changes(saved: &mut AppConfig, previous: &AppConfig, current: &AppConfig) -> bool {
    let mut dirty = false;
    macro_rules! merge {
        ($($field:ident),+ $(,)?) => {
            $(
                if previous.$field != current.$field && saved.$field != current.$field {
                    saved.$field = current.$field.clone();
                    dirty = true;
                }
            )+
        };
    }
    merge!(
        library_roots,
        volume,
        shuffle,
        repeat,
        icon_set,
        sort_field,
        sort_dir,
        cover_mode,
        glyph_palette,
        visualizer_mode,
        zen_layout,
        zen_hands,
        transition_particles,
        favorite_stations,
        eq_enabled,
        eq_gains_db,
        normalize_volume,
        crossfade_secs,
        discord_rpc,
        discord_client_id,
    );
    let current_output = (&current.audio_device, current.output_mode);
    let previous_output = (&previous.audio_device, previous.output_mode);
    if previous_output != current_output
        && (&saved.audio_device, saved.output_mode) != current_output
    {
        saved.audio_device.clone_from(&current.audio_device);
        saved.output_mode = current.output_mode;
        dirty = true;
    }
    dirty
}

#[derive(Debug, PartialEq, Eq)]
pub enum LibraryOrigin {
    Cli,
    Cwd,
    Saved,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StartupLibrary {
    Ready {
        roots: Vec<PathBuf>,
        origin: LibraryOrigin,
    },
    SingleFile(PathBuf),
    NeedsPicker(Option<String>),
}

pub fn resolve_startup_library(cli_paths: &[PathBuf], cfg: &AppConfig) -> StartupLibrary {
    resolve_startup_library_at(cli_paths, cfg, std::env::current_dir().ok().as_deref())
}

fn resolve_startup_library_at(
    cli_paths: &[PathBuf],
    cfg: &AppConfig,
    cwd: Option<&Path>,
) -> StartupLibrary {
    if !cli_paths.is_empty() {
        if let [path] = cli_paths
            && let Ok((file, _)) = identify_path(path)
            && file.is_file()
        {
            if !is_supported_audio(&file) {
                return StartupLibrary::NeedsPicker(Some(format!(
                    "Неподдерживаемый аудиофайл: {}",
                    path.display()
                )));
            }
            return match fs::File::open(&file) {
                Ok(_) => StartupLibrary::SingleFile(file),
                Err(error) => StartupLibrary::NeedsPicker(Some(format!(
                    "Файл недоступен: {} ({error})",
                    path.display()
                ))),
            };
        }
        return match normalize_roots(cli_paths) {
            Ok(roots) => StartupLibrary::Ready {
                roots,
                origin: LibraryOrigin::Cli,
            },
            Err(message) => StartupLibrary::NeedsPicker(Some(message)),
        };
    }
    if let Some(cwd) = cwd
        && dir_contains_audio(cwd) == AudioProbe::Found
        && let Ok(roots) = normalize_roots(&[cwd])
    {
        return StartupLibrary::Ready {
            roots,
            origin: LibraryOrigin::Cwd,
        };
    }
    if cfg.library_roots.is_empty() {
        return StartupLibrary::NeedsPicker(None);
    }
    match normalize_roots(&cfg.library_roots) {
        Ok(roots) => StartupLibrary::Ready {
            roots,
            origin: LibraryOrigin::Saved,
        },
        Err(message) => StartupLibrary::NeedsPicker(Some(message)),
    }
}

pub fn normalize_roots(paths: &[impl AsRef<Path>]) -> Result<Vec<PathBuf>, String> {
    let mut seen = HashSet::new();
    let mut roots = Vec::new();
    for path in paths {
        let path = path.as_ref();
        let (root, identity) = identify_path(path)
            .and_then(|(root, identity)| fs::read_dir(&root).map(|_| (root, identity)))
            .map_err(|error| format!("Папка недоступна: {} ({error})", path.display()))?;
        if seen.insert(identity) {
            roots.push(root);
        }
    }
    Ok(roots)
}

fn identify_path(path: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let absolute = std::path::absolute(path)?;
    let identity = absolute.canonicalize()?;
    // Keep ordinary Windows paths compatible with profiles and cache keys from v0.2.1.
    let path = if cfg!(windows) {
        absolute
    } else {
        identity.clone()
    };
    Ok((path, identity))
}

pub fn suggested_music_folders() -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        out.push((format!("текущая папка ({})", cwd.display()), cwd));
    }
    #[cfg(windows)]
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let music = PathBuf::from(profile).join("Music");
        if music.is_dir() && !out.iter().any(|(_, p)| p == &music) {
            out.push((format!("Музыка ({})", music.display()), music));
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg_music) = std::env::var("XDG_MUSIC_DIR")
            && !xdg_music.is_empty()
        {
            let music = PathBuf::from(xdg_music);
            if music.is_dir() && !out.iter().any(|(_, p)| p == &music) {
                out.push((format!("Музыка ({})", music.display()), music));
            }
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.is_empty()
        {
            for sub in ["Music", "Музыка"] {
                let music = PathBuf::from(&home).join(sub);
                if music.is_dir() && !out.iter().any(|(_, p)| p == &music) {
                    out.push((format!("Музыка ({})", music.display()), music));
                }
            }
        }
    }
    out
}

pub fn expand_user_path(raw: &str) -> PathBuf {
    #[cfg(not(windows))]
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    } else if raw == "~"
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home);
    }
    PathBuf::from(raw)
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let (tmp, mut file) = loop {
        let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".term-player-{}-{serial}.tmp", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(file) => break (tmp, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    // Same-directory rename replaces the target on both Unix and Windows.
    let result = written.and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let time = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "term-player-test-{}-{time}-{id}",
                std::process::id()
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn expected_path(path: &Path) -> PathBuf {
        if cfg!(windows) {
            std::path::absolute(path).unwrap()
        } else {
            path.canonicalize().unwrap()
        }
    }

    #[test]
    fn cli_directories_take_precedence_and_are_deduplicated() {
        let dir = TestDir::new();
        let root = dir.0.join("cli");
        fs::create_dir(&root).unwrap();
        fs::write(dir.0.join("cwd.mp3"), b"").unwrap();
        let args = [root.clone(), root.join("..").join("cli")];
        let cfg = AppConfig {
            library_roots: vec![dir.0.clone()],
            ..AppConfig::default()
        };
        assert_eq!(
            resolve_startup_library_at(&args, &cfg, Some(&dir.0)),
            StartupLibrary::Ready {
                roots: vec![expected_path(&root)],
                origin: LibraryOrigin::Cli,
            }
        );
        let relative = normalize_roots(&[PathBuf::from(".")]).unwrap();
        assert_eq!(
            relative,
            vec![expected_path(&std::env::current_dir().unwrap())]
        );
    }

    #[test]
    fn cli_single_audio_file_is_a_separate_session() {
        let dir = TestDir::new();
        let file = dir.0.join("Песня.FLAC");
        fs::write(&file, b"").unwrap();
        let cfg = AppConfig {
            library_roots: vec![dir.0.clone()],
            ..AppConfig::default()
        };
        assert_eq!(
            resolve_startup_library_at(std::slice::from_ref(&file), &cfg, Some(&dir.0)),
            StartupLibrary::SingleFile(expected_path(&file))
        );
        assert_eq!(cfg.library_roots, vec![dir.0.clone()]);
        assert!(matches!(
            resolve_startup_library_at(&[file, dir.0.clone()], &cfg, None),
            StartupLibrary::NeedsPicker(Some(_))
        ));
    }

    #[test]
    fn invalid_explicit_arguments_open_picker_with_a_reason() {
        let dir = TestDir::new();
        let invalid = dir.0.join("не музыка.txt");
        fs::write(&invalid, b"").unwrap();
        for path in [invalid, dir.0.join("нет такой папки")] {
            let StartupLibrary::NeedsPicker(Some(reason)) = resolve_startup_library_at(
                std::slice::from_ref(&path),
                &AppConfig::default(),
                Some(&dir.0),
            ) else {
                panic!("expected picker for {}", path.display());
            };
            assert!(reason.contains(&path.to_string_lossy().to_string()));
        }
    }

    #[test]
    fn cwd_with_nested_audio_is_discovered_before_saved_roots() {
        let dir = TestDir::new();
        let cwd = dir.0.join("Музыка");
        let deep = cwd.join("a").join("b").join("c");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("track.ogg"), b"").unwrap();
        let cfg = AppConfig {
            library_roots: vec![dir.0.clone()],
            ..AppConfig::default()
        };
        assert_eq!(
            resolve_startup_library_at(&[], &cfg, Some(&cwd)),
            StartupLibrary::Ready {
                roots: vec![expected_path(&cwd)],
                origin: LibraryOrigin::Cwd,
            }
        );
    }

    #[test]
    fn empty_or_inconclusive_cwd_uses_saved_roots() {
        let dir = TestDir::new();
        let cwd = dir.0.join("cwd");
        fs::create_dir(&cwd).unwrap();
        let cfg = AppConfig {
            library_roots: vec![dir.0.clone()],
            ..AppConfig::default()
        };
        for cwd in [cwd, dir.0.join("missing")] {
            assert_eq!(
                resolve_startup_library_at(&[], &cfg, Some(&cwd)),
                StartupLibrary::Ready {
                    roots: vec![expected_path(&dir.0)],
                    origin: LibraryOrigin::Saved,
                }
            );
        }
    }

    #[test]
    fn unavailable_saved_root_opens_picker_and_keeps_saved_selection() {
        let dir = TestDir::new();
        let roots = vec![dir.0.clone(), dir.0.join("offline")];
        let cfg = AppConfig {
            library_roots: roots.clone(),
            ..AppConfig::default()
        };
        assert!(matches!(
            resolve_startup_library_at(&[], &cfg, Some(&dir.0)),
            StartupLibrary::NeedsPicker(Some(_))
        ));
        assert_eq!(cfg.library_roots, roots);
    }

    #[test]
    fn legacy_config_defaults_to_unicode_icons() {
        let cfg: AppConfig = serde_json::from_str(
            r#"{
            "version": 1, "library_roots": ["D:\\Музыка"], "volume": 0.6,
            "shuffle": true, "repeat": "One", "sort_field": "Album",
            "sort_dir": "Desc", "cover_mode": "Disc", "glyph_palette": "Ascii",
            "visualizer_mode": "Bars", "zen_layout": "CoverLyrics",
            "transition_particles": false, "audio_device": null,
            "output_mode": "Shared", "favorite_stations": []
        }"#,
        )
        .unwrap();
        assert_eq!(cfg.version, 1);
        assert_eq!(cfg.library_roots, vec![PathBuf::from(r"D:\Музыка")]);
        assert_eq!(cfg.repeat, RepeatMode::One);
        assert_eq!(cfg.icon_set, IconSet::Unicode);
        assert!(cfg.shuffle);
        assert!(!cfg.transition_particles);
    }

    #[test]
    fn atomic_write_replaces_existing_file_and_cleans_up_on_failure() {
        let dir = TestDir::new();
        let path = dir.0.join("config.json");
        atomic_write(&path, b"old").unwrap();
        atomic_write(&path, b"new contents").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new contents");

        let blocked = dir.0.join("blocked.json");
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("marker"), b"keep").unwrap();
        assert!(atomic_write(&blocked, b"failure").is_err());
        assert_eq!(fs::read(blocked.join("marker")).unwrap(), b"keep");
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
    }

    #[test]
    fn concurrent_config_updates_merge_fields_and_preserve_unknown_settings() {
        let dir = TestDir::new();
        let path = dir.0.join("config.json");
        atomic_write(&path, br#"{"future_setting": true}"#).unwrap();
        let baseline = AppConfig::default();
        let outcomes = [
            AppConfig {
                library_roots: vec![dir.0.clone()],
                ..baseline.clone()
            },
            AppConfig {
                volume: 0.5,
                ..baseline.clone()
            },
        ];
        let barrier = std::sync::Barrier::new(outcomes.len());
        std::thread::scope(|scope| {
            for config in &outcomes {
                scope.spawn(|| {
                    barrier.wait();
                    save_config_changes_at(&path, &baseline, config, |merged| {
                        atomic_write(&path, &serde_json::to_vec(merged)?)
                    })
                    .unwrap();
                });
            }
        });
        save_config_changes_at(&path, &baseline, &baseline, |_| {
            panic!("clean shutdown wrote config")
        })
        .unwrap();
        let merged: AppConfig = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(merged.library_roots, vec![dir.0.clone()]);
        assert_eq!(merged.volume, 0.5);
        assert_eq!(merged.extra["future_setting"], true);
    }

    #[test]
    fn failed_config_save_leaves_the_existing_file_available_for_retry() {
        let dir = TestDir::new();
        let path = dir.0.join("config.json");
        atomic_write(&path, b"{}").unwrap();
        let baseline = AppConfig::default();
        let current = AppConfig {
            library_roots: vec![dir.0.clone()],
            ..baseline.clone()
        };
        let result = save_config_changes_at(&path, &baseline, &current, |_| {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&path).unwrap(), b"{}");
        save_config_changes_at(&path, &baseline, &current, |merged| {
            atomic_write(&path, &serde_json::to_vec(merged)?)
        })
        .unwrap();
        let saved: AppConfig = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.library_roots, current.library_roots);
    }
}

#[cfg(test)]
mod phase_two_tests {
    use super::*;

    #[test]
    fn concurrent_config_merge_preserves_a_confirmed_output_as_a_pair() {
        let mut previous = AppConfig::default();
        previous.audio_device = Some("Previous".into());
        let mut saved = previous.clone();
        saved.output_mode = OutputMode::Exclusive;
        saved.volume = 0.6;
        let mut current = previous.clone();
        current.audio_device = Some("New".into());
        assert!(merge_config_changes(&mut saved, &previous, &current));
        assert_eq!(saved.audio_device.as_deref(), Some("New"));
        assert_eq!(saved.output_mode, OutputMode::Shared);
        assert_eq!(saved.volume, 0.6);
    }

    #[test]
    fn orbit_and_towers_migrate_and_serialize_to_current_values() {
        let orbit: AppConfig =
            serde_json::from_str(r#"{"visualizer_mode":"Orbit","zen_layout":"SideLyrics"}"#)
                .unwrap();
        assert_eq!(orbit.visualizer_mode, VisualizerMode::Perimeter);
        assert_eq!(orbit.zen_layout, ZenLayout::SideLyrics);
        assert_eq!(
            serde_json::to_value(&orbit).unwrap()["visualizer_mode"],
            "Perimeter"
        );

        for legacy_eq in ["Orbit", "Bars", "Off"] {
            let raw = format!(
                r#"{{"visualizer_mode":"{legacy_eq}","zen_layout":"Towers","future_setting":7}}"#
            );
            let migrated: AppConfig = serde_json::from_str(&raw).unwrap();
            assert_eq!(migrated.zen_layout, ZenLayout::CoverLyrics);
            assert_eq!(migrated.visualizer_mode, VisualizerMode::Bars);
            let serialized = serde_json::to_value(&migrated).unwrap();
            assert_eq!(serialized["zen_layout"], "CoverLyrics");
            assert_eq!(serialized["visualizer_mode"], "Bars");
            assert_eq!(serialized["future_setting"], 7);
        }
    }
}
