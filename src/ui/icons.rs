use crate::core::types::{IconSet, RepeatMode};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub struct ControlIcons {
    repeat: [&'static str; 3],
    volume: [&'static str; 3],
    shuffle: [&'static str; 2],
    pub previous: &'static str,
    pub play: &'static str,
    pub next: &'static str,
}

impl ControlIcons {
    pub fn for_set(set: IconSet) -> Self {
        match set {
            IconSet::Unicode => Self {
                repeat: ["↻", "↻", "①"],
                volume: ["◀×", "◀)", "◀))"],
                shuffle: ["⇉", "⤨"],
                previous: "|◀",
                play: "▶",
                next: "▶|",
            },
            IconSet::Ascii => Self {
                repeat: ["-", "R", "1"],
                volume: ["<x", "<)", "<))"],
                shuffle: ["--", "X"],
                previous: "|<",
                play: ">",
                next: ">|",
            },
        }
    }

    pub fn repeat(&self, repeat: RepeatMode) -> &'static str {
        match repeat {
            RepeatMode::Off => self.repeat[0],
            RepeatMode::All => self.repeat[1],
            RepeatMode::One => self.repeat[2],
        }
    }

    pub fn shuffle(&self, shuffle: bool) -> &'static str {
        self.shuffle[usize::from(shuffle)]
    }

    pub fn volume_icon(&self, percent: u32) -> &'static str {
        match percent {
            0 => self.volume[0],
            1..=49 => self.volume[1],
            _ => self.volume[2],
        }
    }

    pub fn volume(&self, percent: u32) -> String {
        format!("{} {percent}%", self.volume_icon(percent))
    }

    pub fn aux_widths(&self) -> [u16; 3] {
        let shuffle = self.shuffle.iter().map(|s| cells(s)).max().unwrap_or(0);
        let repeat = self.repeat.iter().map(|s| cells(s)).max().unwrap_or(0);
        [shuffle, repeat, cells(&self.volume(100))]
    }
}

pub fn cells(s: &str) -> u16 {
    s.width().try_into().unwrap_or(u16::MAX)
}

pub fn fit_cells(s: &str, width: u16) -> &str {
    if s.width() <= usize::from(width) {
        return s;
    }
    let mut remaining = usize::from(width);
    for (index, grapheme) in s.grapheme_indices(true) {
        let Some(rest) = remaining.checked_sub(grapheme.width()) else {
            return &s[..index];
        };
        remaining = rest;
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_sets_cover_each_control_state() {
        let unicode = ControlIcons::for_set(IconSet::Unicode);
        let ascii = ControlIcons::for_set(IconSet::Ascii);
        let modes = [RepeatMode::Off, RepeatMode::All, RepeatMode::One];
        assert_eq!(modes.map(|mode| unicode.repeat(mode)), ["↻", "↻", "①"]);
        assert_eq!(modes.map(|mode| ascii.repeat(mode)), ["-", "R", "1"]);
        assert_eq!(
            [false, true].map(|state| unicode.shuffle(state)),
            ["⇉", "⤨"]
        );
        assert_eq!([false, true].map(|state| ascii.shuffle(state)), ["--", "X"]);
        assert_eq!(
            [0, 25, 100].map(|pct| unicode.volume(pct)),
            ["◀× 0%", "◀) 25%", "◀)) 100%"]
        );
        assert_eq!(
            [0, 25, 100].map(|pct| ascii.volume(pct)),
            ["<x 0%", "<) 25%", "<)) 100%"]
        );
        assert!(
            [ascii.previous, ascii.play, ascii.next]
                .iter()
                .all(|icon| icon.is_ascii())
        );
    }

    #[test]
    fn layout_reserves_cells_for_every_control_state_including_100_percent() {
        for set in [IconSet::Unicode, IconSet::Ascii] {
            let icons = ControlIcons::for_set(set);
            let [shuffle, repeat, volume] = icons.aux_widths();
            assert_eq!(volume, 8);
            assert_eq!(repeat, 1);
            assert_eq!(shuffle, if set == IconSet::Ascii { 2 } else { 1 });
            for pct in 0..=100 {
                assert!(cells(&icons.volume(pct)) <= volume);
            }
        }
        assert_eq!(cells("a界е\u{301}"), 4);
        assert_eq!(fit_cells("a界е\u{301}z", 4), "a界е\u{301}");
        assert_eq!(fit_cells("a界е\u{301}z", 2), "a");
    }
}
