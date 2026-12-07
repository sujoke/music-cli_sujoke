use crate::config::atomic_write;
use crate::core::types::{SourceTab, YtTrackItem};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const SESSION_VERSION: u32 = 1;
const MAX_SAVED_ENTRIES: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SavedQueueEntry {
    Ytm(YtTrackItem),
    Local(PathBuf),
    Radio {
        title: String,
        url: String,
        codec: String,
        station_uuid: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedSession {
    pub version: u32,
    pub entries: Vec<SavedQueueEntry>,
    pub current_index: Option<usize>,
    pub position_ms: u64,
    pub is_mix: bool,
    pub auto_extend: bool,
    pub active_tab: SourceTab,
}

impl SavedSession {
    pub fn new(
        entries: Vec<SavedQueueEntry>,
        current_index: Option<usize>,
        position_ms: u64,
        is_mix: bool,
        auto_extend: bool,
        active_tab: SourceTab,
    ) -> Self {
        let (trimmed, adjusted_idx) = trim_entries(entries, current_index, MAX_SAVED_ENTRIES);
        Self {
            version: SESSION_VERSION,
            entries: trimmed,
            current_index: adjusted_idx,
            position_ms,
            is_mix,
            auto_extend,
            active_tab,
        }
    }
}

fn trim_entries(
    entries: Vec<SavedQueueEntry>,
    current_index: Option<usize>,
    limit: usize,
) -> (Vec<SavedQueueEntry>, Option<usize>) {
    if entries.len() <= limit {
        return (entries, current_index.filter(|&i| i < limit));
    }
    let cur = current_index
        .unwrap_or(0)
        .min(entries.len().saturating_sub(1));
    let before = (limit / 4).min(cur);
    let mut start = cur - before;
    let end = (start + limit).min(entries.len());
    start = end.saturating_sub(limit);
    let sliced = entries.into_iter().skip(start).take(end - start).collect();
    let new_idx = current_index.map(|i| i.saturating_sub(start));
    (sliced, new_idx)
}

pub fn save_session(path: &Path, session: &SavedSession) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(session)?;
    atomic_write(path, &json)
}

pub fn load_session(path: &Path) -> Option<SavedSession> {
    let raw = fs::read_to_string(path).ok()?;
    let session: SavedSession = serde_json::from_str(&raw).ok()?;
    if session.version != SESSION_VERSION || session.entries.is_empty() {
        return None;
    }
    Some(session)
}

pub fn remove_session(path: &Path) {
    let _ = fs::remove_file(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ytm_entry(i: usize) -> SavedQueueEntry {
        SavedQueueEntry::Ytm(YtTrackItem {
            id: format!("SessID{i:05}"),
            title: format!("Track {i}"),
            artist: "Artist".into(),
            webpage_url: format!("https://music.youtube.com/watch?v=SessID{i:05}"),
            duration_ms: Some(180_000),
            thumbnail: None,
        })
    }

    #[test]
    fn session_roundtrip_and_window_trimming_preserve_current_track() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("session-store-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("session.json");

        let entries: Vec<_> = (0..250).map(ytm_entry).collect();
        let saved = SavedSession::new(entries, Some(150), 42_500, true, true, SourceTab::Queue);
        assert_eq!(saved.entries.len(), MAX_SAVED_ENTRIES);
        let idx = saved.current_index.unwrap();
        let SavedQueueEntry::Ytm(item) = &saved.entries[idx] else {
            panic!("expected ytm entry");
        };
        assert_eq!(item.id, "SessID00150");

        save_session(&path, &saved).unwrap();
        let loaded = load_session(&path).unwrap();
        assert_eq!(loaded.entries.len(), MAX_SAVED_ENTRIES);
        assert_eq!(loaded.current_index, Some(idx));
        assert_eq!(loaded.position_ms, 42_500);
        assert!(loaded.is_mix);
        assert!(loaded.auto_extend);
        assert_eq!(loaded.active_tab, SourceTab::Queue);

        let _ = fs::remove_dir_all(&dir);
    }
}
