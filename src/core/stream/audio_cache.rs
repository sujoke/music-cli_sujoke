use crate::config::audio_cache_dir;
use crate::core::ytm::model::valid_video_id;
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

pub const MAX_CACHE_BYTES: u64 = 500 * 1024 * 1024;
const EVICT_TARGET_BYTES: u64 = 450 * 1024 * 1024;
pub const MAX_TRACK_BYTES: u64 = 32 * 1024 * 1024;
const CACHE_URL_PREFIX: &str = "cache://";
const MAX_URL_MAP: usize = 64;

static CACHE_ENABLED: AtomicBool = AtomicBool::new(cfg!(not(test)));
static URL_KEY_MAP: LazyLock<Mutex<VecDeque<(String, String, String)>>> =
    LazyLock::new(|| Mutex::new(VecDeque::new()));

fn is_valid_ext(ext: &str) -> bool {
    matches!(ext, "m4a" | "webm")
}

pub fn register_url(url: &str, video_id: &str, ext: &str) {
    if !CACHE_ENABLED.load(Ordering::Relaxed)
        || url.starts_with(CACHE_URL_PREFIX)
        || !valid_video_id(video_id)
        || !is_valid_ext(ext)
    {
        return;
    }
    let Ok(mut map) = URL_KEY_MAP.lock() else {
        return;
    };
    map.retain(|(existing_url, _, _)| existing_url != url);
    if map.len() >= MAX_URL_MAP {
        map.pop_front();
    }
    map.push_back((url.to_owned(), video_id.to_owned(), ext.to_owned()));
}

pub fn lookup_registered_url(url: &str) -> Option<(String, String)> {
    if !CACHE_ENABLED.load(Ordering::Relaxed) {
        return None;
    }
    let map = URL_KEY_MAP.lock().ok()?;
    map.iter()
        .find(|(existing_url, _, _)| existing_url == url)
        .map(|(_, id, ext)| (id.clone(), ext.clone()))
}

pub fn cache_url(video_id: &str, ext: &str) -> String {
    format!("{CACHE_URL_PREFIX}{video_id}.{ext}")
}

pub fn parse_cache_url(url: &str) -> Option<(PathBuf, String)> {
    let rest = url.strip_prefix(CACHE_URL_PREFIX)?;
    let (video_id, ext) = rest.split_once('.')?;
    if !valid_video_id(video_id) || !is_valid_ext(ext) {
        return None;
    }
    Some((audio_cache_dir().join(format!("{video_id}.{ext}")), ext.into()))
}

pub fn lookup(video_id: &str) -> Option<(String, String)> {
    if !CACHE_ENABLED.load(Ordering::Relaxed) {
        return None;
    }
    lookup_in(&audio_cache_dir(), video_id)
}

fn lookup_in(dir: &Path, video_id: &str) -> Option<(String, String)> {
    if !valid_video_id(video_id) {
        return None;
    }
    for ext in ["webm", "m4a"] {
        let path = dir.join(format!("{video_id}.{ext}"));
        if let Ok(meta) = fs::metadata(&path)
            && meta.is_file()
            && meta.len() > 0
        {
            if let Ok(file) = OpenOptions::new().write(true).open(&path) {
                let _ = file.set_modified(SystemTime::now());
            }
            return Some((cache_url(video_id, ext), ext.to_string()));
        }
    }
    None
}

pub fn remove(video_id: &str) {
    if !CACHE_ENABLED.load(Ordering::Relaxed) || !valid_video_id(video_id) {
        return;
    }
    let dir = audio_cache_dir();
    for ext in ["webm", "m4a"] {
        let _ = fs::remove_file(dir.join(format!("{video_id}.{ext}")));
    }
}

pub fn store_async(video_id: String, ext: String, data: Vec<u8>) {
    if !CACHE_ENABLED.load(Ordering::Relaxed)
        || !valid_video_id(&video_id)
        || !is_valid_ext(&ext)
        || data.is_empty()
        || data.len() as u64 > MAX_TRACK_BYTES
    {
        return;
    }
    let dir = audio_cache_dir();
    let _ = std::thread::Builder::new()
        .name("audio-cache-write".into())
        .spawn(move || {
            if store_in(&dir, &video_id, &ext, &data).is_ok() {
                let _ = evict_lru_in(&dir, MAX_CACHE_BYTES, EVICT_TARGET_BYTES);
            }
        });
}

fn store_in(dir: &Path, video_id: &str, ext: &str, data: &[u8]) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let target = dir.join(format!("{video_id}.{ext}"));
    let tmp = dir.join(format!("{video_id}.{ext}.tmp.{}", std::process::id()));
    let mut file = fs::File::create(&tmp)?;
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    if target.exists() {
        let _ = fs::remove_file(&target);
    }
    if let Err(err) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn is_cached_audio_file(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(is_valid_ext)
}

fn evict_lru_in(dir: &Path, max_bytes: u64, target_bytes: u64) -> io::Result<()> {
    let mut entries = Vec::new();
    let mut total = 0_u64;
    for item in fs::read_dir(dir)? {
        let Ok(item) = item else { continue };
        let path = item.path();
        if !is_cached_audio_file(&path) {
            continue;
        }
        let Ok(meta) = item.metadata() else { continue };
        let len = meta.len();
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        total = total.saturating_add(len);
        entries.push((mtime, len, path));
    }
    if total <= max_bytes {
        return Ok(());
    }
    entries.sort_by_key(|(mtime, _, _)| *mtime);
    for (_, len, path) in entries {
        if total <= target_bytes {
            break;
        }
        if fs::remove_file(path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
    Ok(())
}

pub fn stats() -> (usize, u64) {
    if !CACHE_ENABLED.load(Ordering::Relaxed) {
        return (0, 0);
    }
    stats_in(&audio_cache_dir())
}

fn stats_in(dir: &Path) -> (usize, u64) {
    let Ok(rd) = fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut count = 0usize;
    let mut total = 0_u64;
    for item in rd.flatten() {
        let path = item.path();
        if is_cached_audio_file(&path)
            && let Ok(meta) = item.metadata()
        {
            count += 1;
            total = total.saturating_add(meta.len());
        }
    }
    (count, total)
}

pub fn clear() -> io::Result<usize> {
    if !CACHE_ENABLED.load(Ordering::Relaxed) {
        return Ok(0);
    }
    clear_in(&audio_cache_dir())
}

fn clear_in(dir: &Path) -> io::Result<usize> {
    let rd = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    let mut removed = 0usize;
    for item in rd.flatten() {
        let path = item.path();
        if is_cached_audio_file(&path) && fs::remove_file(path).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn store_lookup_and_lru_eviction_work_in_temp_dir() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("audio-cache-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let id1 = "CacheTest01";
        let id2 = "CacheTest02";
        let id3 = "CacheTest03";
        store_in(&dir, id1, "m4a", &vec![1u8; 40]).unwrap();
        store_in(&dir, id2, "m4a", &vec![2u8; 40]).unwrap();
        store_in(&dir, id3, "webm", &vec![3u8; 40]).unwrap();

        let now = SystemTime::now();
        for (id, ext, age_secs) in [(id1, "m4a", 300), (id2, "m4a", 200), (id3, "webm", 10)] {
            let f = OpenOptions::new()
                .write(true)
                .open(dir.join(format!("{id}.{ext}")))
                .unwrap();
            f.set_modified(now - Duration::from_secs(age_secs)).unwrap();
        }

        // Touch id1 via lookup_in so it becomes newest and id2 becomes oldest LRU victim.
        let found = lookup_in(&dir, id1).unwrap();
        assert_eq!(found, (format!("cache://{id1}.m4a"), "m4a".to_string()));

        evict_lru_in(&dir, 90, 80).unwrap();
        let (count, bytes) = stats_in(&dir);
        assert_eq!((count, bytes), (2, 80));
        assert!(dir.join(format!("{id1}.m4a")).exists());
        assert!(!dir.join(format!("{id2}.m4a")).exists());
        assert!(dir.join(format!("{id3}.webm")).exists());

        assert_eq!(clear_in(&dir).unwrap(), 2);
        assert_eq!(stats_in(&dir), (0, 0));
        let _ = fs::remove_dir_all(&dir);
    }
}
