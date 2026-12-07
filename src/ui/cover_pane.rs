use crate::app::App;
use crate::core::art::Rgb;
use crate::core::audio::eq::EqPreset;
use crate::core::fft::NUM_BANDS;
use crate::core::types::{CoverMode, VisualizerMode};
use crate::ui::art_widget::{AsciiFrameWidget, FullscreenTowersWidget, lerp_rgb};
use crate::ui::hitboxes::HitAction;
use crate::ui::icons::{cells, fit_cells};
use crate::ui::terminal_graphics::{PlacementRequest, RasterSource, Surface};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::Paragraph;

#[derive(Debug)]
pub struct CoverLayout {
    pub cover: Rect,
    pub towers: Rect,
    pub perimeter: Option<SquarePerimeter>,
}

impl CoverLayout {
    pub fn side_padding(&self) -> u16 {
        self.perimeter
            .as_ref()
            .map_or(0, |perimeter| perimeter.depth * 2)
    }
}

#[derive(Debug)]
pub struct SquarePerimeter {
    cover: Rect,
    depth: u16,
}

#[derive(Debug)]
struct PerimeterBand {
    index: usize,
    origin: Position,
    normal: (i16, i16),
    depth: u16,
    thickness: u16,
}

impl PerimeterBand {
    fn draw(&self, buffer: &mut Buffer, level: f32, accent1: Rgb, accent2: Rgb) {
        if level <= 0.01 || level.is_nan() {
            return;
        }
        let boosted = ((level.min(1.0) - 0.01) / 0.99).powf(0.75);
        let eighths = (boosted * f32::from(self.depth * 8)).round().max(1.0) as u16;
        let length = eighths.div_ceil(8);
        for step in 0..length {
            let fill = (eighths - step * 8).min(8);
            let glyph = match (self.normal, fill) {
                (_, 8) => '█',
                ((0, -1), n) => ['▁', '▂', '▃', '▄', '▅', '▆', '▇'][usize::from(n - 1)],
                ((1, 0), n) => ['▏', '▎', '▍', '▌', '▋', '▊', '▉'][usize::from(n - 1)],
                ((0, 1), _) => '▀',
                _ => '▐',
            };
            let progress = if length == 1 {
                f32::from(fill) / 8.0
            } else {
                f32::from(step) / f32::from(length - 1)
            };
            let mut color = lerp_rgb(accent1, accent2, progress);
            if fill < 4 && matches!(self.normal, (0, 1) | (-1, 0)) {
                color = lerp_rgb(Rgb::BLACK, color, f32::from(fill) / 4.0);
            }
            let distance = (step + 1) as i16;
            let x = self
                .origin
                .x
                .saturating_add_signed(self.normal.0 * distance);
            let y = self
                .origin
                .y
                .saturating_add_signed(self.normal.1 * distance);
            for offset in 0..self.thickness {
                let position = if self.normal.0 == 0 {
                    Position::new(x + offset, y)
                } else {
                    Position::new(x, y + offset)
                };
                if let Some(cell) = buffer.cell_mut(position) {
                    cell.set_char(glyph)
                        .set_fg(Color::Rgb(color.r, color.g, color.b));
                }
            }
        }
    }
}

impl SquarePerimeter {
    fn bands(&self) -> impl Iterator<Item = PerimeterBand> + '_ {
        const BANDS_PER_SIDE: u16 = (NUM_BANDS / 4) as u16;
        let cover = self.cover;
        (0..NUM_BANDS).map(move |index| {
            let side = index as u16 / BANDS_PER_SIDE;
            let band = index as u16 % BANDS_PER_SIDE;
            let slot = if side >= 2 {
                BANDS_PER_SIDE - 1 - band
            } else {
                band
            };
            let horizontal = side % 2 == 0;
            let (span, max_thickness) = if horizontal {
                (cover.width, 4)
            } else {
                (cover.height, 2)
            };
            let thickness = (span / BANDS_PER_SIDE)
                .saturating_sub(1)
                .clamp(1, max_thickness);
            let boundary =
                |slot| (u32::from(slot) * u32::from(span) / u32::from(BANDS_PER_SIDE)) as u16;
            let start = boundary(slot);
            let offset = start + (boundary(slot + 1) - start - thickness) / 2;
            let x = cover.x + offset;
            let y = cover.y + offset;
            let (origin, normal, depth) = match side {
                0 => (Position::new(x, cover.y), (0, -1), self.depth),
                1 => (Position::new(cover.right() - 1, y), (1, 0), self.depth * 2),
                2 => (Position::new(x, cover.bottom() - 1), (0, 1), self.depth),
                _ => (Position::new(cover.x, y), (-1, 0), self.depth * 2),
            };
            PerimeterBand {
                index,
                origin,
                normal,
                depth,
                thickness,
            }
        })
    }
}

fn cover_layout(area: Rect, visualizer: VisualizerMode) -> CoverLayout {
    let mut result = CoverLayout {
        cover: area,
        towers: Rect::ZERO,
        perimeter: None,
    };
    match visualizer {
        VisualizerMode::Perimeter if area.height.min(area.width / 2) >= 10 => {
            // Terminal cells are approximately twice as tall as they are wide.
            let side = area.height.min(area.width / 2);
            let depth = (side / 4).clamp(2, 6).min((side - 8) / 2);
            let height = side - 2 * depth;
            let width = height * 2;
            let cover = Rect::new(
                area.x + (area.width - width) / 2,
                area.y + (area.height - height) / 2,
                width,
                height,
            );
            result.cover = cover;
            result.perimeter = Some(SquarePerimeter { cover, depth });
        }
        VisualizerMode::Bars | VisualizerMode::Perimeter => {
            let height = (area.height / 4).clamp(1, 10).min(area.height);
            result.cover.height -= height;
            result.towers = Rect::new(area.x, result.cover.bottom(), area.width, height);
        }
        VisualizerMode::Off => {}
    }
    result
}

pub fn request_cover(app: &mut App, rect: Rect, surface: Surface, mode: CoverMode) -> bool {
    app.graphics.enabled()
        && app.graphics.request(PlacementRequest {
            rect,
            surface,
            mode,
            angle: app.cover.angle,
            texture_key: app.cover.revision,
            source: RasterSource::Cover(app.cover.texture.clone()),
        })
}

pub fn draw(frame: &mut Frame, app: &mut App, area: Rect) {
    let placement = layout_for(app, area);
    draw_layout(frame, app, placement);
}

pub fn layout_for(app: &App, area: Rect) -> CoverLayout {
    cover_layout(area, app.config.visualizer_mode)
}

pub fn draw_layout(frame: &mut Frame, app: &mut App, placement: CoverLayout) {
    let palette = app.graphics.caps().effective(app.config.glyph_palette);
    let native = app.graphics.enabled();
    let cover = placement.cover;
    let mode = app.config.cover_mode;
    let ready =
        cover.width >= 6 && cover.height >= 4 && request_cover(app, cover, Surface::Cover, mode);
    let analysis = app.analyzer.frame();
    let (accent1, accent2) = app.cover.accent_rgb();
    let orbit = (!native
        && app.config.cover_mode == CoverMode::Disc
        && app.config.visualizer_mode == VisualizerMode::Perimeter)
        .then_some(&analysis.bands);
    if !ready && cover.width >= 6 && cover.height >= 4 {
        app.cover.render(
            cover.width.into(),
            cover.height.into(),
            app.config.cover_mode,
            palette,
            analysis.bass,
            orbit,
        );
        frame.render_widget(
            AsciiFrameWidget {
                frame: &app.cover.frame,
            },
            cover,
        );
    }

    if let Some(perimeter) = placement.perimeter {
        let buffer = frame.buffer_mut();
        for band in perimeter.bands() {
            band.draw(buffer, analysis.bands[band.index], accent1, accent2);
        }
    }

    if !placement.towers.is_empty() {
        frame.render_widget(
            FullscreenTowersWidget {
                analysis,
                accent1,
                accent2,
            },
            placement.towers,
        );
    }
}

pub fn mode_buttons(app: &App, view: String) -> Vec<(String, HitAction)> {
    let mut buttons = vec![
        (view, HitAction::PlayerView),
        (
            format!("v:{}", app.config.cover_mode.label()),
            HitAction::CoverMode,
        ),
        (
            format!("g:{}", app.config.glyph_palette.label()),
            HitAction::GlyphMode,
        ),
        (
            format!("e:{}", app.config.visualizer_mode.label()),
            HitAction::Visualizer,
        ),
        (
            if app.config.eq_enabled {
                format!("x:{}", EqPreset::display_name(true, app.config.eq_gains_db))
            } else {
                "x:EQ".into()
            },
            HitAction::OpenEq,
        ),
    ];
    if app.view_mode.is_centered_zen() {
        buttons.push(("h:руки".into(), HitAction::ToggleZenHands));
    }
    buttons
}

const MODE_BAR_SEPARATOR: &str = "  ·  ";

fn button_width(buttons: &[(String, HitAction)]) -> u16 {
    let sep_width = cells(MODE_BAR_SEPARATOR);
    buttons.iter().map(|(label, _)| cells(label)).sum::<u16>()
        + buttons.len().saturating_sub(1) as u16 * sep_width
}

pub fn mode_bar_height(buttons: &[(String, HitAction)], width: u16) -> u16 {
    if button_width(buttons) > width { 2 } else { 1 }
}

pub fn draw_mode_bar(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    buttons: &[(String, HitAction)],
) {
    if area.height >= 2 && mode_bar_height(buttons, area.width) == 2 {
        let split = buttons.len().div_ceil(2);
        draw_buttons(
            frame,
            app,
            Rect::new(area.x, area.y, area.width, 1),
            &buttons[..split],
        );
        draw_buttons(
            frame,
            app,
            Rect::new(area.x, area.y + 1, area.width, 1),
            &buttons[split..],
        );
    } else {
        draw_buttons(frame, app, area, buttons);
    }
}

fn draw_buttons(frame: &mut Frame, app: &mut App, area: Rect, buttons: &[(String, HitAction)]) {
    if area.is_empty() {
        return;
    }
    let sep_width = cells(MODE_BAR_SEPARATOR);
    let mut widths: Vec<_> = buttons.iter().map(|(label, _)| cells(label)).collect();
    let sep_count = buttons.len().saturating_sub(1) as u16;
    let separators_total = sep_count * sep_width;
    let available = area.width.saturating_sub(separators_total);
    let mut total: u16 = widths.iter().sum();
    while total > available {
        let widest = widths.iter_mut().max().expect("mode bar has buttons");
        if *widest == 0 {
            break;
        }
        *widest -= 1;
        total -= 1;
    }

    let mut x = area.x + area.width.saturating_sub(total + separators_total) / 2;
    let style = Style::default().fg(Color::Rgb(135, 145, 163));
    let sep_style = Style::default().fg(Color::Rgb(80, 90, 108));
    for (index, ((label, action), width)) in buttons.iter().zip(widths).enumerate() {
        let rect = Rect::new(x, area.y, width, 1).intersection(area);
        if !rect.is_empty() {
            let style = if (*action == HitAction::ToggleZenHands && app.zen_hands)
                || (*action == HitAction::OpenEq && app.config.eq_enabled)
            {
                let (accent, _) = app.cover.accent_rgb();
                style
                    .fg(Color::Rgb(
                        accent.r.max(135),
                        accent.g.max(135),
                        accent.b.max(135),
                    ))
                    .add_modifier(Modifier::BOLD)
            } else {
                style
            };
            frame.render_widget(Paragraph::new(fit_cells(label, width)).style(style), rect);
            app.hitboxes.add(rect, action.clone());
        }
        x = x.saturating_add(width);
        if index < sep_count as usize && x < area.right() {
            let sep_rect = Rect::new(x, area.y, sep_width, 1).intersection(area);
            if !sep_rect.is_empty() {
                frame.render_widget(
                    Paragraph::new(fit_cells(MODE_BAR_SEPARATOR, sep_rect.width)).style(sep_style),
                    sep_rect,
                );
            }
        }
        x = x.saturating_add(sep_width);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::core::lyrics::LyricsState;
    use crate::core::types::{GlyphPalette, PlayerView};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn bars_reserve_a_separate_pane_and_off_releases_it() {
        for area in [Rect::new(6, 3, 32, 13), Rect::new(10, 4, 48, 24)] {
            let bars = cover_layout(area, VisualizerMode::Bars);
            assert!(!bars.towers.is_empty());
            assert!(bars.cover.intersection(bars.towers).is_empty());
            assert_eq!(bars.cover.union(bars.towers), area);
            let off = cover_layout(area, VisualizerMode::Off);
            assert_eq!(off.cover, area);
            assert!(off.towers.is_empty() && off.perimeter.is_none());
        }
    }

    #[test]
    fn square_has_eight_solid_bars_per_side_and_skips_corners() {
        for (area, depth) in [(Rect::new(0, 0, 32, 10), 1), (Rect::new(4, 3, 64, 32), 6)] {
            let arrangement = cover_layout(area, VisualizerMode::Perimeter);
            let cover = arrangement.cover;
            assert_eq!(cover.width, 2 * cover.height);
            assert!(cover.height >= 8 && arrangement.towers.is_empty());
            let perimeter = arrangement.perimeter.unwrap();
            assert_eq!(perimeter.depth, depth);
            let mut buffer = Buffer::empty(area);
            let mut expected = 0;
            for (side, bands) in perimeter.bands().collect::<Vec<_>>().chunks(8).enumerate() {
                assert_eq!(bands.len(), 8);
                for band in bands {
                    band.draw(
                        &mut buffer,
                        1.0,
                        Rgb::new(12, 24, 36),
                        Rgb::new(90, 120, 150),
                    );
                    expected += usize::from(band.depth * band.thickness);
                    if depth == 6 {
                        assert_eq!(band.thickness, if side % 2 == 0 { 4 } else { 1 });
                    }
                }
            }
            let mut actual = 0;
            for (index, cell) in buffer.content().iter().enumerate() {
                if cell.symbol() == "█" {
                    let (x, y) = buffer.pos_of(index);
                    let within_x = (cover.left()..cover.right()).contains(&x);
                    let within_y = (cover.top()..cover.bottom()).contains(&y);
                    assert_ne!(within_x, within_y, "perimeter leaves the diagonals clear");
                    actual += 1;
                }
            }
            assert_eq!(actual, expected);
            if depth == 6 {
                assert_eq!(buffer[(cover.x + 4, cover.y - 1)].symbol(), " ");
                assert_eq!(buffer[(cover.right(), cover.y + 1)].symbol(), " ");
            }
        }
    }

    #[test]
    fn square_bars_use_fractional_tips_and_color_gradient() {
        let area = Rect::new(0, 0, 64, 32);
        let perimeter = cover_layout(area, VisualizerMode::Perimeter)
            .perimeter
            .unwrap();
        let base = Rgb::new(20, 40, 60);
        let tip = Rgb::new(120, 140, 160);
        for (side, band) in perimeter.bands().step_by(8).enumerate() {
            let mut buffer = Buffer::empty(area);
            let at = |step: i16| {
                (
                    band.origin.x.saturating_add_signed(band.normal.0 * step),
                    band.origin.y.saturating_add_signed(band.normal.1 * step),
                )
            };
            band.draw(&mut buffer, 0.01, base, tip);
            assert_eq!(buffer[at(1)].symbol(), " ");
            band.draw(&mut buffer, 0.011, base, tip);
            assert_eq!(buffer[at(1)].symbol(), ["▁", "▏", "▀", "▐"][side]);
            assert_eq!(buffer[at(2)].symbol(), " ");
            if matches!(side, 2 | 3) {
                let Color::Rgb(red, _, _) = buffer[at(1)].fg else {
                    panic!("missing quiet glow")
                };
                assert!(red < base.r);
            }

            let level = 0.01 + 0.99 * (2.5 / f32::from(band.depth)).powf(1.0 / 0.75);
            band.draw(&mut buffer, level, base, tip);
            assert_eq!(buffer[at(1)].symbol(), "█");
            assert_eq!(buffer[at(1)].fg, Color::Rgb(20, 40, 60));
            assert_eq!(buffer[at(2)].symbol(), "█");
            assert_eq!(buffer[at(2)].fg, Color::Rgb(70, 90, 110));
            assert_eq!(buffer[at(3)].symbol(), ["▄", "▌", "▀", "▐"][side]);
            assert_eq!(buffer[at(3)].fg, Color::Rgb(120, 140, 160));
            assert_eq!(buffer[at(4)].symbol(), " ");
        }
    }

    #[test]
    fn every_view_renders_all_cover_and_visualizer_pairs_in_both_sizes() {
        for (width, height) in [(80, 24), (120, 36)] {
            let (mut app, _commands, _events) = App::for_test(AppConfig::default());
            app.lyrics = LyricsState::Plain {
                lines: vec!["Проверка текста".into()],
                source: "fixture".into(),
            };
            app.analyzer.frame_mut().peaks.fill(0.98);
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            for view in [
                PlayerView::Split,
                PlayerView::CoverLyrics,
                PlayerView::SideLyrics,
                PlayerView::SideQueue,
                PlayerView::CoverOnly,
            ] {
                app.view_mode = view;
                for cover_mode in [CoverMode::Disc, CoverMode::StaticGlow, CoverMode::Spin3D] {
                    app.config.cover_mode = cover_mode;
                    for eq in [
                        VisualizerMode::Perimeter,
                        VisualizerMode::Bars,
                        VisualizerMode::Off,
                    ] {
                        app.config.visualizer_mode = eq;
                        app.analyzer
                            .frame_mut()
                            .bands
                            .fill(if eq == VisualizerMode::Bars { 0.4 } else { 0.7 });
                        for palette in [
                            GlyphPalette::Ascii,
                            GlyphPalette::HalfBlock,
                            GlyphPalette::Pixel,
                        ] {
                            app.graphics.set_caps(
                                crate::ui::terminal_graphics::TerminalCaps::sixel_for_test(),
                            );
                            app.config.glyph_palette = palette;
                            terminal
                                .draw(|frame| crate::ui::draw(frame, &mut app))
                                .unwrap();
                            let buffer = terminal.backend().buffer();
                            let peak_color = Color::Rgb(235, 242, 255);
                            let towers = buffer
                                .content()
                                .iter()
                                .any(|cell| cell.symbol() == "▔" && cell.fg == peak_color);
                            assert_eq!(
                                towers,
                                eq == VisualizerMode::Bars,
                                "{width}×{height} {view:?} {cover_mode:?} {eq:?}"
                            );
                            let dots = buffer
                                .content()
                                .iter()
                                .filter(|cell| cell.symbol() == "▪")
                                .count();
                            if eq == VisualizerMode::Perimeter {
                                if cover_mode == CoverMode::Disc && palette != GlyphPalette::Pixel {
                                    assert!(
                                        dots > 0,
                                        "missing circular rays in {view:?} at {width}×{height}"
                                    );
                                    assert!(
                                        app.cover.frame.cells.iter().any(|cell| cell.ch == '▪')
                                    );
                                } else {
                                    let blocks = buffer
                                        .content()
                                        .iter()
                                        .filter(|cell| cell.symbol() == "█")
                                        .count();
                                    assert!(
                                        blocks >= NUM_BANDS,
                                        "missing square bands in {view:?}"
                                    );
                                    assert_eq!(dots, 0);
                                    assert!(
                                        !app.cover.frame.cells.iter().any(|cell| cell.ch == '▪')
                                    );
                                }
                            } else {
                                assert_eq!(
                                    dots, 0,
                                    "{width}×{height} {view:?} {cover_mode:?} {eq:?} {palette:?}"
                                );
                            }
                            let text: String =
                                buffer.content().iter().map(|cell| cell.symbol()).collect();
                            assert_eq!(
                                text.contains("Проверка текста"),
                                matches!(view, PlayerView::CoverLyrics | PlayerView::SideLyrics)
                            );
                            assert!(app.hitboxes.target(&HitAction::PlayerView).is_some());
                            assert!(app.hitboxes.target(&HitAction::Visualizer).is_some());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn spin_does_not_move_the_square_bands_and_disc_rays_stay_in_the_annulus() {
        let (mut app, _commands, _events) = App::for_test(AppConfig::default());
        app.config.cover_mode = CoverMode::Spin3D;
        app.config.visualizer_mode = VisualizerMode::Perimeter;
        app.analyzer.frame_mut().bands.fill(1.0);
        let mut terminal = Terminal::new(TestBackend::new(40, 20)).unwrap();
        let area = Rect::new(0, 0, 40, 20);
        let cover = cover_layout(area, VisualizerMode::Perimeter).cover;
        let mut rays = Vec::new();
        for angle in [
            0.0,
            std::f32::consts::FRAC_PI_4,
            std::f32::consts::FRAC_PI_2,
        ] {
            app.cover.angle = angle;
            terminal
                .draw(|frame| draw(frame, &mut app, frame.area()))
                .unwrap();
            rays.push(
                terminal
                    .backend()
                    .buffer()
                    .content()
                    .iter()
                    .enumerate()
                    .filter_map(|(index, cell)| {
                        let point = terminal.backend().buffer().pos_of(index);
                        (cell.symbol() == "█" && !cover.contains(point.into())).then_some(index)
                    })
                    .collect::<Vec<_>>(),
            );
        }
        assert!(!rays[0].is_empty());
        assert_eq!(rays[0], rays[1]);
        assert_eq!(rays[0], rays[2]);

        app.config.cover_mode = CoverMode::Disc;
        terminal
            .draw(|frame| draw(frame, &mut app, frame.area()))
            .unwrap();
        let art = &app.cover.frame;
        let (cx, cy) = (art.width as f32 * 0.5, art.height as f32 * 0.5);
        let scale = cy.min(cx * 0.5) * 0.64;
        let radii: Vec<_> = art
            .cells
            .iter()
            .enumerate()
            .filter(|(_, cell)| cell.ch == '▪')
            .map(|(i, _)| {
                let x = ((i % art.width) as f32 + 0.5 - cx) * 0.5 / scale;
                let y = ((i / art.width) as f32 + 0.5 - cy) / scale;
                x.hypot(y)
            })
            .collect();
        assert!(!radii.is_empty());
        assert!(radii.iter().all(|radius| (1.55..=1.65).contains(radius)));
    }
}
