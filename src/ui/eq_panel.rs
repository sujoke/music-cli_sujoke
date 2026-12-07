use crate::app::App;
use crate::core::audio::eq::{EQ_BANDS, EQ_LABELS, EQ_MAX_DB, EQ_MIN_DB, EqPreset};
use crate::ui::hitboxes::{HitAction, HitLayer};
use crate::ui::icons::{cells, fit_cells};
use crate::ui::keymap::command_key;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};

pub fn gain_to_row(gain_db: i8, track_h: u16) -> u16 {
    if track_h <= 1 {
        return 0;
    }
    let max_row = track_h - 1;
    let span = f32::from(EQ_MAX_DB - EQ_MIN_DB);
    let norm = f32::from(EQ_MAX_DB - gain_db.clamp(EQ_MIN_DB, EQ_MAX_DB)) / span;
    (norm * f32::from(max_row)).round().clamp(0.0, f32::from(max_row)) as u16
}

pub fn row_to_gain(y: u16, rect: Rect) -> i8 {
    if rect.height <= 1 {
        return 0;
    }
    let max_row = rect.height - 1;
    let rel = y.saturating_sub(rect.y).min(max_row);
    let frac = 1.0 - f32::from(rel) / f32::from(max_row);
    let db = f32::from(EQ_MIN_DB) + frac * f32::from(EQ_MAX_DB - EQ_MIN_DB);
    (db.round() as i8).clamp(EQ_MIN_DB, EQ_MAX_DB)
}

pub fn handle_key(app: &mut App, key: KeyEvent) {
    let Some(code) = command_key(key) else {
        return;
    };
    match code {
        KeyCode::Esc | KeyCode::Char('x' | 'X' | 'q' | 'Q') => app.close_eq(),
        KeyCode::Char(' ') => app.toggle_pause(),
        KeyCode::Left | KeyCode::Char('h' | 'H') => {
            app.eq_band = app.eq_band.saturating_sub(1);
        }
        KeyCode::Right | KeyCode::Char('l' | 'L') => {
            app.eq_band = (app.eq_band + 1).min(EQ_BANDS - 1);
        }
        KeyCode::Up | KeyCode::Char('k' | 'K' | '+' | '=') => {
            app.adjust_eq_band(app.eq_band, 1);
        }
        KeyCode::Down | KeyCode::Char('j' | 'J' | '-') => {
            app.adjust_eq_band(app.eq_band, -1);
        }
        KeyCode::Char(c @ '1'..='6') => {
            let idx = (c as u8 - b'1') as usize;
            app.apply_eq_preset(EqPreset::ALL[idx]);
        }
        KeyCode::BackTab => app.cycle_eq_preset(-1),
        KeyCode::Tab => {
            let delta = if key.modifiers.contains(KeyModifiers::SHIFT) {
                -1
            } else {
                1
            };
            app.cycle_eq_preset(delta);
        }
        KeyCode::Enter => app.toggle_eq_enabled(),
        KeyCode::Char('n' | 'N') => app.toggle_normalize_volume(),
        KeyCode::Char('0') => app.reset_eq_all(),
        KeyCode::Backspace | KeyCode::Delete => app.reset_eq_band(app.eq_band),
        _ => {}
    }
}

pub fn draw_eq_overlay(frame: &mut Frame, app: &mut App, area: Rect) {
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            if let Some(cell) = frame.buffer_mut().cell_mut((x, y)) {
                cell.set_style(Style::default().add_modifier(Modifier::DIM));
            }
        }
    }

    let width = area.width.saturating_sub(4).min(68);
    let height = area.height.saturating_sub(2).min(21);
    if width < 30 || height < 11 {
        return;
    }

    let popup = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );

    let (raw_accent, _) = app.cover.accent_rgb();
    let accent = Color::Rgb(
        raw_accent.r.max(120),
        raw_accent.g.max(120),
        raw_accent.b.max(120),
    );
    let enabled = app.config.eq_enabled;
    let border_color = if enabled {
        accent
    } else {
        Color::Rgb(115, 135, 160)
    };
    let preset_name = EqPreset::display_name(enabled, app.config.eq_gains_db);
    let title = format!(" Эквалайзер · {preset_name} ");
    let hint_full = " ←→ полоса · ↑↓ ±1дБ · 1–6 пресет · Enter вкл/выкл · 0 сброс · Esc ";
    let hint = fit_cells(hint_full, width.saturating_sub(2));

    let block = Block::bordered()
        .title(title)
        .title_bottom(hint)
        .border_style(Style::default().fg(border_color));
    let inner = block.inner(popup);

    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);

    let close_rect = Rect::new(popup.right() - 4, popup.y, 3, 1);
    let close_action = HitAction::EqClose;
    app.hitboxes
        .register(close_rect, popup, close_action.clone(), HitLayer::Modal);

    let hover = app.hitboxes.hovered(true).cloned();
    let hover_bg = Color::Rgb(39, 49, 65);
    let close_style = if hover.as_ref() == Some(&close_action) {
        Style::default().fg(Color::White).bg(hover_bg)
    } else {
        Style::default().fg(Color::Gray)
    };
    frame.render_widget(Paragraph::new("[×]").style(close_style), close_rect);

    if inner.height < 7 || inner.width < 20 {
        return;
    }

    // Header row: toggle + reset
    let header_rect = Rect::new(inner.x, inner.y, inner.width, 1);
    let toggle_label = if enabled { "[● Вкл]" } else { "[○ Выкл]" };
    let toggle_w = cells(toggle_label).min(header_rect.width);
    let toggle_rect = Rect::new(header_rect.x, header_rect.y, toggle_w, 1);
    app.hitboxes
        .register(toggle_rect, inner, HitAction::EqToggle, HitLayer::Modal);
    let mut toggle_style = if enabled {
        Style::default().fg(accent).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Rgb(140, 150, 168))
    };
    if hover.as_ref() == Some(&HitAction::EqToggle) {
        toggle_style = toggle_style.bg(hover_bg);
    }
    frame.render_widget(Paragraph::new(toggle_label).style(toggle_style), toggle_rect);

    let reset_label = "[0 Сброс]";
    let reset_w = cells(reset_label);
    let norm_label = if app.config.normalize_volume {
        "[N Автогромк:вкл]"
    } else {
        "[N Автогромк]"
    };
    let norm_w = cells(norm_label);
    if header_rect.width > toggle_w + reset_w + norm_w + 2 {
        let norm_x = header_rect.right() - reset_w - norm_w - 1;
        let norm_rect = Rect::new(norm_x, header_rect.y, norm_w, 1);
        app.hitboxes
            .register(norm_rect, inner, HitAction::EqNormalize, HitLayer::Modal);
        let mut norm_style = if app.config.normalize_volume {
            Style::default().fg(accent).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Rgb(150, 160, 178))
        };
        if hover.as_ref() == Some(&HitAction::EqNormalize) {
            norm_style = norm_style.bg(hover_bg);
        }
        frame.render_widget(Paragraph::new(norm_label).style(norm_style), norm_rect);
    }
    if header_rect.width > toggle_w + reset_w + 1 {
        let reset_rect = Rect::new(header_rect.right() - reset_w, header_rect.y, reset_w, 1);
        app.hitboxes
            .register(reset_rect, inner, HitAction::EqReset, HitLayer::Modal);
        let mut reset_style = Style::default().fg(Color::Rgb(165, 175, 192));
        if hover.as_ref() == Some(&HitAction::EqReset) {
            reset_style = reset_style.bg(hover_bg).fg(Color::White);
        }
        frame.render_widget(Paragraph::new(reset_label).style(reset_style), reset_rect);
    }

    // Preset chips
    let chips: Vec<(EqPreset, String)> = EqPreset::ALL
        .iter()
        .enumerate()
        .map(|(i, &p)| (p, format!("[{} {}]", i + 1, p.label())))
        .collect();
    let single_row_w: u16 = chips.iter().map(|(_, s)| cells(s)).sum::<u16>()
        + (chips.len().saturating_sub(1) as u16);
    let chips_two_rows = single_row_w > inner.width;
    let chips_rows: u16 = if chips_two_rows { 2 } else { 1 };
    let top_spacer: u16 = u16::from(inner.height >= 1 + chips_rows + 8);
    let mid_spacer: u16 = u16::from(inner.height >= 1 + chips_rows + top_spacer + 7);

    let chips_y = inner.y + 1 + top_spacer;
    let active_preset = EqPreset::from_state(enabled, app.config.eq_gains_db);

    if chips_two_rows {
        for (row_idx, chunk) in chips.chunks(3).enumerate() {
            draw_chip_row(
                frame,
                app,
                Rect::new(inner.x, chips_y + row_idx as u16, inner.width, 1),
                inner,
                chunk,
                active_preset,
                accent,
                hover.as_ref(),
                hover_bg,
            );
        }
    } else {
        draw_chip_row(
            frame,
            app,
            Rect::new(inner.x, chips_y, inner.width, 1),
            inner,
            &chips,
            active_preset,
            accent,
            hover.as_ref(),
            hover_bg,
        );
    }

    // Sliders area
    let sliders_y = chips_y + chips_rows + mid_spacer;
    let sliders_h = inner.bottom().saturating_sub(sliders_y);
    if sliders_h < 5 {
        return;
    }

    let scale_w: u16 = if inner.width >= 38 { 6 } else { 0 };
    let bands_x = inner.x + scale_w;
    let bands_w = inner.width.saturating_sub(scale_w);
    let col_w = bands_w / EQ_BANDS as u16;
    if col_w < 3 {
        return;
    }
    let extra_x = (bands_w - col_w * EQ_BANDS as u16) / 2;

    let track_y = sliders_y + 1;
    let track_h = sliders_h - 2;
    let freq_y = sliders_y + sliders_h - 1;
    let zero_row = gain_to_row(0, track_h);

    if scale_w >= 6 {
        let scale_style = Style::default().fg(Color::Rgb(110, 120, 138));
        for (row, text) in [
            (track_y, "+12дБ"),
            (track_y + zero_row, "  0дБ"),
            (track_y + track_h - 1, "-12дБ"),
        ] {
            frame.render_widget(
                Paragraph::new(text).style(scale_style),
                Rect::new(inner.x, row, 5, 1),
            );
        }
    }

    let cut_accent = Color::Rgb(120, 165, 220);
    let disabled_fill = Color::Rgb(95, 105, 120);

    for band in 0..EQ_BANDS {
        let col_x = bands_x + extra_x + (band as u16) * col_w;
        let selected = band == app.eq_band;
        let gain = app.config.eq_gains_db[band].clamp(EQ_MIN_DB, EQ_MAX_DB);

        // Top gain value
        let gain_str = if gain > 0 {
            format!("+{gain} дБ")
        } else {
            format!("{gain} дБ")
        };
        let gain_style = if !enabled {
            Style::default().fg(Color::Rgb(125, 135, 150))
        } else if selected {
            Style::default().fg(Color::White).add_modifier(Modifier::BOLD)
        } else if gain != 0 {
            Style::default().fg(accent)
        } else {
            Style::default().fg(Color::Rgb(170, 180, 195))
        };
        frame.render_widget(
            Paragraph::new(fit_cells(&gain_str, col_w))
                .style(gain_style)
                .alignment(Alignment::Center),
            Rect::new(col_x, sliders_y, col_w, 1),
        );

        // Track hitbox & vertical slider
        let track_rect = Rect::new(col_x, track_y, col_w, track_h);
        let action = HitAction::EqBand(band);
        app.hitboxes
            .register(track_rect, inner, action.clone(), HitLayer::Modal);

        let knob_row = gain_to_row(gain, track_h);
        let pad_left = col_w.saturating_sub(3) / 2;
        let is_hovered = hover.as_ref() == Some(&action);

        for row in 0..track_h {
            let (glyph, style) = if row == knob_row {
                let knob = if selected { "═●═" } else { "━●━" };
                let color = if enabled {
                    Color::White
                } else {
                    Color::Rgb(160, 170, 185)
                };
                let mut st = Style::default().fg(color).add_modifier(Modifier::BOLD);
                if is_hovered {
                    st = st.bg(hover_bg);
                }
                (knob, st)
            } else if (knob_row < zero_row && row > knob_row && row <= zero_row)
                || (knob_row > zero_row && row >= zero_row && row < knob_row)
            {
                let color = if !enabled {
                    disabled_fill
                } else if gain >= 0 {
                    accent
                } else {
                    cut_accent
                };
                (" █ ", Style::default().fg(color))
            } else if row == zero_row {
                ("─┼─", Style::default().fg(Color::Rgb(85, 95, 112)))
            } else {
                (" │ ", Style::default().fg(Color::Rgb(65, 74, 90)))
            };

            let line = Line::from(vec![
                Span::raw(" ".repeat(usize::from(pad_left))),
                Span::styled(glyph, style),
            ]);
            frame.render_widget(
                Paragraph::new(line),
                Rect::new(col_x, track_y + row, col_w, 1),
            );
        }

        // Bottom frequency label
        let freq_style = if selected {
            Style::default()
                .fg(if enabled { accent } else { Color::White })
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            Style::default().fg(Color::Rgb(145, 155, 172))
        };
        frame.render_widget(
            Paragraph::new(fit_cells(EQ_LABELS[band], col_w))
                .style(freq_style)
                .alignment(Alignment::Center),
            Rect::new(col_x, freq_y, col_w, 1),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_chip_row(
    frame: &mut Frame,
    app: &mut App,
    row_rect: Rect,
    clip: Rect,
    chips: &[(EqPreset, String)],
    active: Option<EqPreset>,
    accent: Color,
    hover: Option<&HitAction>,
    hover_bg: Color,
) {
    let total_w: u16 = chips.iter().map(|(_, s)| cells(s)).sum::<u16>()
        + (chips.len().saturating_sub(1) as u16);
    let mut x = row_rect.x + row_rect.width.saturating_sub(total_w) / 2;
    for (preset, label) in chips {
        let w = cells(label);
        let rect = Rect::new(x, row_rect.y, w, 1).intersection(row_rect);
        if !rect.is_empty() {
            let action = HitAction::EqPreset(*preset);
            app.hitboxes
                .register(rect, clip, action.clone(), HitLayer::Modal);
            let is_active = active == Some(*preset);
            let is_hover = hover == Some(&action);
            let mut style = if is_active {
                let fg = if *preset == EqPreset::Off {
                    Color::White
                } else {
                    accent
                };
                Style::default().fg(fg).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Rgb(150, 160, 178))
            };
            if is_hover {
                style = style.bg(hover_bg);
            }
            frame.render_widget(Paragraph::new(fit_cells(label, rect.width)).style(style), rect);
        }
        x = x.saturating_add(w + 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::core::types::{AudioCommand, PlayerView, SourceTab, TransportState};
    use crate::ui::{draw as draw_ui, input::handle_event};
    use crossterm::event::{
        Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Position;

    fn key(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        handle_event(app, Event::Key(KeyEvent::new(code, modifiers)));
    }

    fn press(app: &mut App, code: KeyCode) {
        key(app, code, KeyModifiers::NONE);
    }

    fn mouse(app: &mut App, position: Position, kind: MouseEventKind) {
        handle_event(
            app,
            Event::Mouse(MouseEvent {
                column: position.x,
                row: position.y,
                kind,
                modifiers: KeyModifiers::NONE,
            }),
        );
    }

    fn click_action(app: &mut App, action: &HitAction) {
        let rect = app.hitboxes.target(action).unwrap().rect;
        mouse(app, rect.as_position(), MouseEventKind::Down(MouseButton::Left));
    }

    fn screen_text(terminal: &Terminal<TestBackend>) -> String {
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn open_via_hotkey_russian_key_and_buttons_across_views_and_absorb_background() {
        let (mut app, _commands, _events) = App::for_test(AppConfig::default());
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        // Open with 'x', close with 'Esc'
        press(&mut app, KeyCode::Char('x'));
        assert!(app.show_eq && app.has_modal());
        terminal.draw(|f| draw_ui(f, &mut app)).unwrap();
        assert!(screen_text(&terminal).contains("Эквалайзер"));
        press(&mut app, KeyCode::Esc);
        assert!(!app.show_eq && !app.has_modal());

        // Open with Russian 'ч', close with 'ч'
        press(&mut app, KeyCode::Char('ч'));
        assert!(app.show_eq);
        press(&mut app, KeyCode::Char('ч'));
        assert!(!app.show_eq);

        // Open by clicking mode bar button in Split & Zen, and compact button in YouTube
        for setup in [
            (SourceTab::Local, PlayerView::Split),
            (SourceTab::Local, PlayerView::CoverOnly),
            (SourceTab::YouTube, PlayerView::Split),
        ] {
            app.switch_tab(setup.0);
            app.view_mode = setup.1;
            terminal.draw(|f| draw_ui(f, &mut app)).unwrap();
            let view_pos = app
                .hitboxes
                .target(&HitAction::PlayerView)
                .unwrap()
                .rect
                .as_position();
            click_action(&mut app, &HitAction::OpenEq);
            assert!(app.show_eq && app.has_modal());
            terminal.draw(|f| draw_ui(f, &mut app)).unwrap();

            // Background click is absorbed when EQ modal is open
            mouse(&mut app, view_pos, MouseEventKind::Down(MouseButton::Left));
            assert!(app.show_eq);
            assert_eq!(app.view_mode, setup.1);

            // Close via [×]
            click_action(&mut app, &HitAction::EqClose);
            assert!(!app.show_eq);
        }

        // Mode bar label changes to x:<preset> and gets accent highlight when enabled
        app.switch_tab(SourceTab::Local);
        app.view_mode = PlayerView::Split;
        terminal.draw(|f| draw_ui(f, &mut app)).unwrap();
        let off_rect = app.hitboxes.target(&HitAction::OpenEq).unwrap().rect;
        let off_fg = terminal.backend().buffer().cell(off_rect.as_position()).unwrap().fg;
        let off_label: String = (off_rect.left()..off_rect.right())
            .map(|x| terminal.backend().buffer()[(x, off_rect.y)].symbol())
            .collect();
        assert_eq!(off_label, "x:EQ");

        app.apply_eq_preset(EqPreset::Rock);
        terminal.draw(|f| draw_ui(f, &mut app)).unwrap();
        let on_rect = app.hitboxes.target(&HitAction::OpenEq).unwrap().rect;
        let on_fg = terminal.backend().buffer().cell(on_rect.as_position()).unwrap().fg;
        let on_label: String = (on_rect.left()..on_rect.right())
            .map(|x| terminal.backend().buffer()[(x, on_rect.y)].symbol())
            .collect();
        assert_eq!(on_label, "x:Рок");
        assert_ne!(on_fg, off_fg);
    }

    #[test]
    fn keyboard_controls_adjust_bands_cycle_presets_toggle_reset_and_pause() {
        let (mut app, commands, _events) = App::for_test(AppConfig::default());
        app.snapshot.state = TransportState::Playing;
        app.open_eq();

        // Select band 1 with Right, bump +2 dB
        press(&mut app, KeyCode::Right);
        assert_eq!(app.eq_band, 1);
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Up);
        assert!(app.config.eq_enabled);
        assert_eq!(app.config.eq_gains_db, [0, 2, 0, 0, 0]);
        assert!(matches!(
            commands.try_recv().unwrap(),
            AudioCommand::SetEq { enabled: true, gains_db: [0, 1, 0, 0, 0] }
        ));
        assert!(matches!(
            commands.try_recv().unwrap(),
            AudioCommand::SetEq { enabled: true, gains_db: [0, 2, 0, 0, 0] }
        ));

        press(&mut app, KeyCode::Down);
        assert_eq!(app.config.eq_gains_db, [0, 1, 0, 0, 0]);
        let _ = commands.try_recv().unwrap();

        press(&mut app, KeyCode::Left);
        assert_eq!(app.eq_band, 0);

        // Quick preset keys 1..=6
        press(&mut app, KeyCode::Char('2'));
        assert!(app.config.eq_enabled);
        assert_eq!(app.config.eq_gains_db, EqPreset::BassBoost.gains());
        let _ = commands.try_recv().unwrap();

        // Tab / BackTab cycle presets
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.config.eq_gains_db, EqPreset::Vocal.gains());
        let _ = commands.try_recv().unwrap();
        press(&mut app, KeyCode::BackTab);
        assert_eq!(app.config.eq_gains_db, EqPreset::BassBoost.gains());
        let _ = commands.try_recv().unwrap();

        // Enter toggles enabled while keeping custom gains
        press(&mut app, KeyCode::Enter);
        assert!(!app.config.eq_enabled);
        assert_eq!(app.config.eq_gains_db, EqPreset::BassBoost.gains());
        let _ = commands.try_recv().unwrap();
        press(&mut app, KeyCode::Enter);
        assert!(app.config.eq_enabled);
        assert_eq!(app.config.eq_gains_db, EqPreset::BassBoost.gains());
        let _ = commands.try_recv().unwrap();

        // Space toggles pause without closing EQ
        press(&mut app, KeyCode::Char(' '));
        assert!(app.show_eq);
        assert!(matches!(
            commands.try_recv().unwrap(),
            AudioCommand::SetPaused(true)
        ));

        // Backspace resets selected band only
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.config.eq_gains_db[0], 0);
        assert_eq!(app.config.eq_gains_db[1], EqPreset::BassBoost.gains()[1]);
        let _ = commands.try_recv().unwrap();

        // '0' resets all bands and disables EQ
        press(&mut app, KeyCode::Char('0'));
        assert!(!app.config.eq_enabled);
        assert_eq!(app.config.eq_gains_db, [0; EQ_BANDS]);
    }

    #[test]
    fn mouse_clicks_drag_and_wheel_work_at_both_sizes() {
        for (width, height) in [(80, 24), (120, 36)] {
            let (mut app, commands, _events) = App::for_test(AppConfig::default());
            app.open_eq();
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|f| draw_ui(f, &mut app)).unwrap();

            // Click preset chip Electronic
            click_action(&mut app, &HitAction::EqPreset(EqPreset::Electronic));
            assert!(app.config.eq_enabled);
            assert_eq!(app.config.eq_gains_db, EqPreset::Electronic.gains());
            let _ = commands.try_recv().unwrap();

            terminal.draw(|f| draw_ui(f, &mut app)).unwrap();

            // Drag band 2 from top (+12) to bottom (-12) and release
            let band2 = app.hitboxes.target(&HitAction::EqBand(2)).unwrap().rect;
            let top = Position::new(band2.x + band2.width / 2, band2.y);
            let bottom = Position::new(band2.x + band2.width / 2, band2.bottom() - 1);
            mouse(&mut app, top, MouseEventKind::Drag(MouseButton::Left));
            assert_eq!(app.eq_band, 2);
            assert_eq!(app.config.eq_gains_db[2], EQ_MAX_DB);
            mouse(&mut app, bottom, MouseEventKind::Drag(MouseButton::Left));
            assert_eq!(app.config.eq_gains_db[2], EQ_MIN_DB);
            mouse(&mut app, bottom, MouseEventKind::Up(MouseButton::Left));

            // Wheel up (+1 dB) and wheel down (-1 dB) on band 2
            mouse(&mut app, bottom, MouseEventKind::ScrollUp);
            assert_eq!(app.config.eq_gains_db[2], EQ_MIN_DB + 1);
            mouse(&mut app, bottom, MouseEventKind::ScrollDown);
            assert_eq!(app.config.eq_gains_db[2], EQ_MIN_DB);

            // Toggle & reset buttons
            click_action(&mut app, &HitAction::EqToggle);
            assert!(!app.config.eq_enabled);
            click_action(&mut app, &HitAction::EqReset);
            assert_eq!(app.config.eq_gains_db, [0; EQ_BANDS]);
        }
    }

    #[test]
    fn settings_overlay_no_longer_contains_equalizer_rows() {
        let (mut app, _commands, _events) = App::for_test(AppConfig::default());
        app.open_settings();
        let mut terminal = Terminal::new(TestBackend::new(88, 36)).unwrap();
        terminal.draw(|f| draw_ui(f, &mut app)).unwrap();
        assert!(!screen_text(&terminal).contains("Эквалайзер"));
    }
}
