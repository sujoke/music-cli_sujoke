use crate::app::local::LocalView;
use crate::app::ytm_account::CollectionAction;
use crate::core::audio::eq::EqPreset;
use crate::core::types::SourceTab;
use crate::ui::settings::SettingsAction;
use ratatui::layout::{Position, Rect};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitLayer {
    Background,
    Modal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitAction {
    Back10,
    Previous,
    PlayPause,
    Next,
    Forward10,
    Shuffle,
    Repeat,
    Mute,
    Volume,
    CoverMode,
    GlyphMode,
    ToggleZenHands,
    Visualizer,
    PlayerView,
    Progress,
    Tab(SourceTab),
    LocalTab(LocalView),
    LocalBreadcrumb(usize),
    PlayFolder,
    Search,
    YtmWave,
    YtmCollections,
    YtmOpenSettings,
    YtmCollectionAction(CollectionAction),
    YtmDialogField(usize),
    YtmDialogSubmit,
    YtmDialogCancel,
    YtmBack,
    YtmCard(usize, usize),
    YtmMood(usize),
    YtmMoodScroll(isize),
    Sort,
    TrackList,
    QueueList,
    OpenEq,
    EqClose,
    EqToggle,
    EqReset,
    EqNormalize,
    EqPreset(EqPreset),
    EqBand(usize),
    LikeCurrent,
    SleepTimer,
    SettingsViewport,
    Settings(SettingsAction),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HitTarget {
    pub rect: Rect,
    pub action: HitAction,
    pub layer: HitLayer,
    pub frame_id: u64,
}

#[derive(Debug, Default)]
pub struct HitboxRegistry {
    targets: Vec<HitTarget>,
    frame_id: u64,
    area: Rect,
    modal: bool,
    pointer: Option<Position>,
}

impl HitboxRegistry {
    pub fn begin_frame(&mut self, area: Rect, modal: bool) {
        self.invalidate();
        self.area = area;
        self.modal = modal;
    }

    pub fn invalidate(&mut self) {
        self.frame_id = self.frame_id.wrapping_add(1);
        self.targets.clear();
        self.area = Rect::ZERO;
    }

    pub fn add(&mut self, rect: Rect, action: HitAction) {
        if !self.modal {
            self.register(rect, self.area, action, HitLayer::Background);
        }
    }

    pub fn register(&mut self, rect: Rect, clip: Rect, action: HitAction, layer: HitLayer) {
        let rect = rect.intersection(clip).intersection(self.area);
        if !rect.is_empty() {
            self.targets.push(HitTarget {
                rect,
                action,
                layer,
                frame_id: self.frame_id,
            });
        }
    }

    pub fn hit(&self, position: Position, modal: bool) -> Option<&HitTarget> {
        if self.modal != modal {
            return None;
        }
        let layer = if modal {
            HitLayer::Modal
        } else {
            HitLayer::Background
        };
        self.targets.iter().rev().find(|target| {
            target.frame_id == self.frame_id
                && target.layer == layer
                && target.rect.contains(position)
        })
    }

    pub fn is_current(&self, position: Position, modal: bool) -> bool {
        self.modal == modal && self.area.contains(position)
    }

    pub fn point_at(&mut self, position: Position) {
        self.pointer = Some(position);
    }

    pub fn hovered(&self, modal: bool) -> Option<&HitAction> {
        self.hit(self.pointer?, modal).map(|target| &target.action)
    }

    #[cfg(test)]
    pub fn target(&self, action: &HitAction) -> Option<&HitTarget> {
        self.targets.iter().find(|target| &target.action == action)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clips_to_drawn_viewport_and_terminal() {
        let mut registry = HitboxRegistry::default();
        let screen = Rect::new(0, 0, 80, 24);
        registry.begin_frame(screen, true);
        let action = HitAction::Settings(SettingsAction::LibraryFolder);
        registry.register(
            Rect::new(65, 20, 35, 10),
            Rect::new(70, 21, 12, 4),
            action.clone(),
            HitLayer::Modal,
        );
        let target = registry.target(&action).unwrap();
        assert_eq!(target.rect, Rect::new(70, 21, 10, 3));
        for position in [Position::new(70, 21), Position::new(79, 23)] {
            assert_eq!(registry.hit(position, true), Some(target));
        }
        for position in [
            Position::new(69, 21),
            Position::new(80, 23),
            Position::new(71, 24),
        ] {
            assert_eq!(registry.hit(position, true), None);
        }
        registry.register(
            Rect::new(80, 0, 5, 1),
            screen,
            HitAction::PlayPause,
            HitLayer::Modal,
        );
        assert!(registry.target(&HitAction::PlayPause).is_none());
    }

    #[test]
    fn frame_rebuild_and_invalidation_drop_targets_and_recompute_hover() {
        let mut registry = HitboxRegistry::default();
        let screen = Rect::new(0, 0, 80, 24);
        let row = Rect::new(0, 0, 10, 1);
        let point = Position::new(5, 0);
        registry.begin_frame(screen, false);
        registry.add(row, HitAction::PlayPause);
        registry.point_at(point);
        let old_frame_id = registry.hit(point, false).unwrap().frame_id;
        assert_eq!(registry.hovered(false), Some(&HitAction::PlayPause));
        assert!(registry.hit(point, true).is_none());

        registry.invalidate();
        assert!(registry.hovered(false).is_none());
        assert!(!registry.is_current(point, false));

        registry.begin_frame(Rect::new(0, 0, 120, 36), true);
        registry.add(row, HitAction::PlayPause);
        assert!(registry.target(&HitAction::PlayPause).is_none());
        let action = HitAction::Settings(SettingsAction::Close);
        registry.register(row, screen, action.clone(), HitLayer::Modal);
        assert_eq!(registry.hovered(true), Some(&action));
        assert_ne!(registry.hit(point, true).unwrap().frame_id, old_frame_id);
        registry.begin_frame(screen, false);
        assert!(registry.hovered(false).is_none());
    }
}
