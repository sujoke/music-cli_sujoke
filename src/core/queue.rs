use crate::core::types::{RepeatMode, RequestId, TrackId, TrackMeta, YtTrackItem};
use crate::core::ytm::model::{BrowseTarget, Continuation};
use rand::seq::SliceRandom;
use std::hash::{Hash, Hasher};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueEntryId(u64);

#[derive(Clone, Debug)]
pub enum QueueSource {
    Local,
    Ytm(YtTrackItem),
    Radio(Box<TrackMeta>),
}

#[derive(Clone, Debug)]
pub struct QueueEntry {
    pub id: QueueEntryId,
    pub track_id: TrackId,
    pub source: QueueSource,
    original_slot: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueTransition {
    pub token: RequestId,
    pub entry_id: QueueEntryId,
    pub queue_revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolveKey {
    pub request_id: RequestId,
    pub entry_id: QueueEntryId,
    pub queue_revision: u64,
    pub session_generation: u64,
}

#[derive(Debug)]
pub struct RadioContinuation {
    pub target: BrowseTarget,
    pub token: Continuation,
}

#[derive(Default)]
pub struct QueueState {
    entries: Vec<QueueEntry>,
    position: Option<usize>,
    last_id: u64,
    pub revision: u64,
    pub continuation: Option<RadioContinuation>,
    pub is_mix: bool,
    pub auto_extend: bool,
}

impl QueueState {
    pub fn replace(&mut self, entries: Vec<(TrackId, QueueSource)>, start: usize, shuffle: bool) {
        self.entries.clear();
        self.position = (start < entries.len()).then_some(start);
        self.continuation = None;
        self.auto_extend = false;
        self.append(entries);
        self.reshuffle(shuffle);
    }

    pub fn append(&mut self, entries: Vec<(TrackId, QueueSource)>) {
        for (track_id, source) in entries {
            self.last_id += 1;
            self.entries.push(QueueEntry {
                id: QueueEntryId(self.last_id),
                track_id,
                source,
                original_slot: self.entries.len(),
            });
        }
    }

    #[cfg(test)]
    pub fn position(&self) -> Option<usize> {
        self.position
    }

    pub fn current_index(&self) -> Option<usize> {
        self.position
    }

    pub fn entries(&self) -> &[QueueEntry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn normalize_slots(&mut self) {
        for (i, entry) in self.entries.iter_mut().enumerate() {
            entry.original_slot = i;
        }
    }

    pub fn enqueue_last(&mut self, track_id: TrackId, source: QueueSource) {
        self.last_id += 1;
        let slot = self.entries.len();
        self.entries.push(QueueEntry {
            id: QueueEntryId(self.last_id),
            track_id,
            source,
            original_slot: slot,
        });
        self.revision += 1;
    }

    pub fn enqueue_next(&mut self, track_id: TrackId, source: QueueSource) {
        self.last_id += 1;
        let insert_at = self
            .position
            .map_or(0, |pos| (pos + 1).min(self.entries.len()));
        self.entries.insert(
            insert_at,
            QueueEntry {
                id: QueueEntryId(self.last_id),
                track_id,
                source,
                original_slot: insert_at,
            },
        );
        self.normalize_slots();
        self.revision += 1;
    }

    pub fn remove_at(&mut self, idx: usize) -> bool {
        if idx >= self.entries.len() || self.position == Some(idx) {
            return false;
        }
        self.entries.remove(idx);
        if let Some(pos) = &mut self.position
            && *pos > idx
        {
            *pos -= 1;
        }
        self.normalize_slots();
        self.revision += 1;
        true
    }

    pub fn move_entry(&mut self, from: usize, to: usize) -> bool {
        if from >= self.entries.len() || to >= self.entries.len() || from == to {
            return false;
        }
        let entry = self.entries.remove(from);
        self.entries.insert(to, entry);
        if let Some(pos) = &mut self.position {
            if *pos == from {
                *pos = to;
            } else if from < *pos && *pos <= to {
                *pos -= 1;
            } else if to <= *pos && *pos < from {
                *pos += 1;
            }
        }
        self.normalize_slots();
        self.revision += 1;
        true
    }

    pub fn clear_upcoming(&mut self) -> usize {
        let removed = if let Some(pos) = self.position {
            let keep = pos + 1;
            let count = self.entries.len().saturating_sub(keep);
            self.entries.truncate(keep);
            count
        } else {
            let count = self.entries.len();
            self.entries.clear();
            count
        };
        self.continuation = None;
        self.is_mix = false;
        self.auto_extend = false;
        self.revision += 1;
        removed
    }

    pub fn remaining(&self) -> usize {
        self.position.map_or(0, |pos| self.entries.len() - pos - 1)
    }

    pub fn entry(&self, pos: usize) -> Option<&QueueEntry> {
        self.entries.get(pos)
    }

    pub fn current(&self) -> Option<&QueueEntry> {
        self.entry(self.position?)
    }

    pub fn move_to(&mut self, pos: usize) -> Option<QueueEntry> {
        let entry = self.entry(pos)?.clone();
        self.position = Some(pos);
        Some(entry)
    }

    pub fn previous(&self) -> Option<usize> {
        self.position?.checked_sub(1)
    }

    pub fn next(&self, repeat: RepeatMode, eof: bool) -> Option<usize> {
        let current = self.position?;
        if matches!(self.current()?.source, QueueSource::Radio(_)) {
            return None;
        }
        if eof && repeat == RepeatMode::One {
            return Some(current);
        }
        let next = current + 1;
        if next < self.entries.len() {
            Some(next)
        } else if repeat == RepeatMode::All && !self.is_mix && !self.auto_extend {
            Some(0)
        } else {
            None
        }
    }

    pub fn reshuffle(&mut self, shuffle: bool) {
        self.revision += 1;
        if let Some(pos) = self.position {
            let tail = &mut self.entries[pos + 1..];
            tail.sort_by_key(|entry| entry.original_slot);
            if shuffle {
                tail.shuffle(&mut rand::rng());
            }
        }
    }

    pub fn transition(&self, pos: usize, token: RequestId) -> Option<QueueTransition> {
        Some(QueueTransition {
            token,
            entry_id: self.entry(pos)?.id,
            queue_revision: self.revision,
        })
    }

    pub fn original_slot_for_local(&self, visible: &[TrackId]) -> Option<usize> {
        if visible.len() != self.entries.len()
            || !self.entries.iter().all(|entry| {
                matches!(entry.source, QueueSource::Local)
                    && visible[entry.original_slot] == entry.track_id
            })
        {
            return None;
        }
        Some(self.current()?.original_slot)
    }

    pub fn contains_track(&self, id: TrackId) -> bool {
        self.entries.iter().any(|entry| entry.track_id == id)
    }

    pub fn update_ytm_metadata(&mut self, track_id: TrackId, updated: &YtTrackItem) {
        for entry in &mut self.entries {
            if entry.track_id == track_id
                && let QueueSource::Ytm(item) = &mut entry.source
            {
                if item.duration_ms.is_none() && updated.duration_ms.is_some() {
                    item.duration_ms = updated.duration_ms;
                }
                if item.title.starts_with("YouTube · ")
                    && !updated.title.starts_with("YouTube · ")
                {
                    item.title = updated.title.clone();
                }
                if matches!(item.artist.as_str(), "YouTube" | "YouTube Music")
                    && !matches!(updated.artist.as_str(), "YouTube" | "YouTube Music")
                {
                    item.artist = updated.artist.clone();
                }
                if item.thumbnail.is_none() && updated.thumbnail.is_some() {
                    item.thumbnail = updated.thumbnail.clone();
                }
            }
        }
    }

    #[cfg(test)]
    pub fn track_ids(&self) -> Vec<TrackId> {
        self.entries.iter().map(|entry| entry.track_id).collect()
    }
}

pub fn ytm_track_id(video_id: &str) -> TrackId {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    ("ytm", video_id).hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_occurrences_repeat_and_wrap_by_queue_identity() {
        let mut queue = QueueState::default();
        queue.replace(
            vec![
                (11, QueueSource::Local),
                (11, QueueSource::Local),
                (12, QueueSource::Local),
            ],
            0,
            false,
        );
        assert_ne!(queue.entry(0).unwrap().id, queue.entry(1).unwrap().id);
        assert_eq!(queue.next(RepeatMode::One, true), Some(0));
        assert_eq!(queue.next(RepeatMode::One, false), Some(1));
        queue.move_to(2);
        assert_eq!(queue.next(RepeatMode::All, true), Some(0));
        assert_eq!(queue.next(RepeatMode::All, false), Some(0));
        assert_eq!(queue.next(RepeatMode::Off, true), None);
        queue.is_mix = true;
        assert_eq!(queue.next(RepeatMode::All, true), None);
    }

    #[test]
    fn shuffle_preserves_the_played_prefix_and_restores_remaining_original_order() {
        let mut queue = QueueState::default();
        queue.replace(
            (1..=16).map(|id| (id, QueueSource::Local)).collect(),
            2,
            false,
        );
        let prefix: Vec<_> = (0..=2).map(|pos| queue.entry(pos).unwrap().id).collect();
        queue.reshuffle(true);
        assert_eq!(queue.track_ids()[..3], [1, 2, 3]);
        assert_eq!(
            (0..=2)
                .map(|pos| queue.entry(pos).unwrap().id)
                .collect::<Vec<_>>(),
            prefix
        );
        let mut order = queue.track_ids();
        order.sort_unstable();
        assert_eq!(order, (1..=16).collect::<Vec<_>>());
        let next = queue.move_to(3).unwrap();
        queue.reshuffle(false);
        assert_eq!(queue.current().unwrap().id, next.id);
        assert_eq!(
            queue.track_ids()[4..],
            (4..=16)
                .filter(|id| *id != next.track_id)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn queue_mutations_preserve_current_track_identity_and_slots() {
        let mut queue = QueueState::default();
        queue.replace(
            vec![(1, QueueSource::Local), (2, QueueSource::Local)],
            0,
            false,
        );
        queue.enqueue_last(3, QueueSource::Local);
        assert_eq!(queue.track_ids(), [1, 2, 3]);
        queue.enqueue_next(4, QueueSource::Local);
        assert_eq!(queue.track_ids(), [1, 4, 2, 3]);
        assert_eq!(queue.current_index(), Some(0));

        assert!(queue.move_entry(0, 2));
        assert_eq!(queue.track_ids(), [4, 2, 1, 3]);
        assert_eq!(queue.current_index(), Some(2));
        assert_eq!(queue.current().unwrap().track_id, 1);

        assert!(!queue.remove_at(2));
        assert!(queue.remove_at(0));
        assert_eq!(queue.track_ids(), [2, 1, 3]);
        assert_eq!(queue.current_index(), Some(1));

        assert!(queue.move_entry(2, 0));
        assert_eq!(queue.track_ids(), [3, 2, 1]);
        assert_eq!(queue.current_index(), Some(2));

        assert_eq!(queue.clear_upcoming(), 0);
        queue.enqueue_last(5, QueueSource::Local);
        queue.enqueue_last(6, QueueSource::Local);
        assert_eq!(queue.clear_upcoming(), 2);
        assert_eq!(queue.track_ids(), [3, 2, 1]);
    }
}
