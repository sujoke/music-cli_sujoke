use crate::app::App;
use crate::core::types::{RepeatMode, TransportState, format_time_ms};
use crate::ui::cover_pane;
use crate::ui::hitboxes::HitAction;
use crate::ui::icons::{ControlIcons, cells};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

pub fn draw(frame: &mut Frame, app: &mut App, area: Rect) {
    let buttons = cover_pane::mode_buttons(app, "Tab:вид".into());
    let modes_height = cover_pane::mode_bar_height(&buttons, area.width);
    let spacer = u16::from(area.height >= 24);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(modes_height), // View and art controls
            Constraint::Min(8),               // ASCII cover art (+ optional orbit rays)
            Constraint::Length(spacer),       // Spacer
            Constraint::Length(1),            // Artist
            Constraint::Length(1),            // Title + quality badge
            Constraint::Length(spacer),       // Spacer
            Constraint::Length(1),            // Transport controls: -10  |◀  ▶/||  ▶|  +10
            Constraint::Length(spacer),       // Spacer
            Constraint::Length(1),            // Shuffle, repeat, volume
            Constraint::Length(spacer),       // Spacer
            Constraint::Length(1),            // Progress bar: 0:00 ━━●━━ 1:50
            Constraint::Length(1),            // Bottom breathing space
        ])
        .split(area);

    cover_pane::draw_mode_bar(frame, app, chunks[0], &buttons);
    cover_pane::draw(frame, app, chunks[1]);
    draw_track_info(frame, app, chunks[3], chunks[4]);
    draw_controls(frame, app, chunks[6], chunks[8]);
    draw_progress(frame, app, chunks[10]);
}

fn draw_track_info(frame: &mut Frame, app: &mut App, artist_area: Rect, title_area: Rect) {
    let resolving = app.resolving_track_label();
    let (artist, title, badge): (String, String, String) = if let Some((a, t)) = resolving {
        (a, t, "Загрузка…".to_string())
    } else {
        match app.current_track() {
            Some(t) => (t.artist.clone(), t.title.clone(), t.quality_badge()),
            None => (
                "ничего не играет".to_string(),
                "выбери трек справа".to_string(),
                String::new(),
            ),
        }
    };

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            artist,
            Style::default().fg(Color::Rgb(135, 145, 165)),
        )))
        .alignment(Alignment::Center),
        artist_area,
    );

    let mut spans = vec![Span::styled(
        title.clone(),
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    )];
    if !badge.is_empty() {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            badge.clone(),
            Style::default().fg(Color::Rgb(110, 130, 155)),
        ));
    }
    let show_like = app.current_ytm_video_id().is_some();
    let prefix_w: u16 = cells(&title)
        + if badge.is_empty() {
            0
        } else {
            2 + cells(&badge)
        };
    let like_glyph = if app.is_current_ytm_liked() {
        "♥"
    } else {
        "♡"
    };
    if show_like {
        let like_style = if app.is_current_ytm_liked() {
            Style::default()
                .fg(Color::LightRed)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Rgb(140, 150, 170))
        };
        spans.push(Span::raw("  "));
        spans.push(Span::styled(like_glyph, like_style));
    }
    let total_w = prefix_w + if show_like { 2 + cells(like_glyph) } else { 0 };
    if show_like && !title_area.is_empty() {
        let start_x = title_area.x + title_area.width.saturating_sub(total_w) / 2;
        let glyph_x = start_x.saturating_add(prefix_w + 2);
        let like_rect = Rect::new(
            glyph_x.saturating_sub(1),
            title_area.y,
            cells(like_glyph) + 2,
            1,
        )
        .intersection(title_area);
        app.hitboxes.add(like_rect, HitAction::LikeCurrent);
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).alignment(Alignment::Center),
        title_area,
    );
}

fn draw_controls(frame: &mut Frame, app: &mut App, btn_area: Rect, aux_area: Rect) {
    let icons = ControlIcons::for_set(app.config.icon_set);
    let is_playing = app.snapshot.state == TransportState::Playing;
    let play_glyph = if is_playing { "||" } else { icons.play };

    // Clean borderless CLI controls, evenly spaced and centered
    let w_seek = cells("-10") + 2;
    let w_prev = cells(icons.previous) + 2;
    let w_next = cells(icons.next) + 2;
    let w_play = cells(icons.play).max(cells("||")) + 2;
    let gap: u16 = 2;
    let total_w = 2 * w_seek + w_prev + w_play + w_next + 4 * gap;
    let left_pad = btn_area.width.saturating_sub(total_w) / 2;

    let btns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(left_pad),
            Constraint::Length(w_seek), // -10
            Constraint::Length(gap),
            Constraint::Length(w_prev), // |◀
            Constraint::Length(gap),
            Constraint::Length(w_play), // ▶ / ||
            Constraint::Length(gap),
            Constraint::Length(w_next), // ▶|
            Constraint::Length(gap),
            Constraint::Length(w_seek), // +10
            Constraint::Min(0),
        ])
        .split(btn_area);

    app.hitboxes.add(btns[1], HitAction::Back10);
    app.hitboxes.add(btns[3], HitAction::Previous);
    app.hitboxes.add(btns[5], HitAction::PlayPause);
    app.hitboxes.add(btns[7], HitAction::Next);
    app.hitboxes.add(btns[9], HitAction::Forward10);

    let normal = Style::default().fg(Color::Rgb(185, 195, 210));
    let primary = Style::default()
        .fg(Color::White)
        .add_modifier(Modifier::BOLD);

    frame.render_widget(
        Paragraph::new("-10")
            .style(normal)
            .alignment(Alignment::Center),
        btns[1],
    );
    frame.render_widget(
        Paragraph::new(icons.previous)
            .style(normal)
            .alignment(Alignment::Center),
        btns[3],
    );
    frame.render_widget(
        Paragraph::new(play_glyph)
            .style(primary)
            .alignment(Alignment::Center),
        btns[5],
    );
    frame.render_widget(
        Paragraph::new(icons.next)
            .style(normal)
            .alignment(Alignment::Center),
        btns[7],
    );
    frame.render_widget(
        Paragraph::new("+10")
            .style(normal)
            .alignment(Alignment::Center),
        btns[9],
    );

    draw_aux_controls(frame, app, aux_area, &icons);
}

const AUX_GAP: u16 = 2;
const VOLUME_SLIDER_W: u16 = 8;

pub fn aux_controls_width(icons: &ControlIcons) -> u16 {
    let [shuf_w, rep_w, _] = icons.aux_widths();
    shuf_w + AUX_GAP + rep_w + AUX_GAP + 3 + 1 + VOLUME_SLIDER_W + 1 + 4
}

pub fn render_volume_slider(volume: f32, width: usize) -> Line<'static> {
    let vol = volume.clamp(0.0, 1.0);
    let pct = (vol * 100.0).round() as u32;
    let bar_w = width.max(1);
    let knob = if pct == 0 {
        0
    } else {
        ((bar_w.saturating_sub(1)) as f32 * vol).round() as usize
    };
    let filled = "━".repeat(knob);
    let rest = "─".repeat(bar_w.saturating_sub(knob + 1));
    let (fill_style, knob_style) = if pct == 0 {
        (
            Style::default().fg(Color::Rgb(85, 92, 108)),
            Style::default().fg(Color::LightRed),
        )
    } else {
        (
            Style::default().fg(Color::Cyan),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )
    };
    Line::from(vec![
        Span::styled(filled, fill_style),
        Span::styled("●", knob_style),
        Span::styled(rest, Style::default().fg(Color::Rgb(55, 62, 76))),
    ])
}

pub fn draw_aux_controls(frame: &mut Frame, app: &mut App, aux_area: Rect, icons: &ControlIcons) {
    if aux_area.height == 0 {
        return;
    }
    let full_w = aux_controls_width(icons);
    let [shuf_w, rep_w, vol_w] = icons.aux_widths();
    let compact_w = shuf_w + rep_w + vol_w + 2 * AUX_GAP;
    if aux_area.width < compact_w {
        return;
    }

    let vol_pct = (app.config.volume.clamp(0.0, 1.0) * 100.0).round() as u32;
    let dim = Style::default().fg(Color::Rgb(85, 92, 108));
    let active = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let shuf_style = if app.config.shuffle { active } else { dim };
    let rep_style = if app.config.repeat == RepeatMode::Off {
        dim
    } else {
        active
    };

    if aux_area.width < full_w {
        let aux_pad = aux_area.width.saturating_sub(compact_w) / 2;
        let aux = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Length(aux_pad),
                Constraint::Length(shuf_w),
                Constraint::Length(AUX_GAP),
                Constraint::Length(rep_w),
                Constraint::Length(AUX_GAP),
                Constraint::Length(vol_w),
                Constraint::Min(0),
            ])
            .split(aux_area);

        app.hitboxes.add(aux[1], HitAction::Shuffle);
        app.hitboxes.add(aux[3], HitAction::Repeat);
        app.hitboxes.add(aux[5], HitAction::Volume);

        frame.render_widget(
            Paragraph::new(icons.shuffle(app.config.shuffle))
                .style(shuf_style)
                .alignment(Alignment::Center),
            aux[1],
        );
        frame.render_widget(
            Paragraph::new(icons.repeat(app.config.repeat))
                .style(rep_style)
                .alignment(Alignment::Center),
            aux[3],
        );
        frame.render_widget(
            Paragraph::new(icons.volume(vol_pct))
                .style(Style::default().fg(Color::Rgb(150, 160, 178)))
                .alignment(Alignment::Center),
            aux[5],
        );
        return;
    }

    let aux_pad = aux_area.width.saturating_sub(full_w) / 2;
    let aux = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(aux_pad),
            Constraint::Length(shuf_w),
            Constraint::Length(AUX_GAP),
            Constraint::Length(rep_w),
            Constraint::Length(AUX_GAP),
            Constraint::Length(3),               // Speaker icon (Mute)
            Constraint::Length(1),
            Constraint::Length(VOLUME_SLIDER_W), // Slider (Volume)
            Constraint::Length(1),
            Constraint::Length(4),               // Percentage
            Constraint::Min(0),
        ])
        .split(aux_area);

    app.hitboxes.add(aux[1], HitAction::Shuffle);
    app.hitboxes.add(aux[3], HitAction::Repeat);
    app.hitboxes.add(aux[5], HitAction::Mute);
    app.hitboxes.add(aux[7], HitAction::Volume);

    frame.render_widget(
        Paragraph::new(icons.shuffle(app.config.shuffle))
            .style(shuf_style)
            .alignment(Alignment::Center),
        aux[1],
    );
    frame.render_widget(
        Paragraph::new(icons.repeat(app.config.repeat))
            .style(rep_style)
            .alignment(Alignment::Center),
        aux[3],
    );
    let mute_style = if vol_pct == 0 {
        Style::default().fg(Color::LightRed)
    } else {
        Style::default().fg(Color::Rgb(150, 160, 178))
    };
    frame.render_widget(
        Paragraph::new(icons.volume_icon(vol_pct))
            .style(mute_style)
            .alignment(Alignment::Right),
        aux[5],
    );
    frame.render_widget(
        Paragraph::new(render_volume_slider(
            app.config.volume,
            usize::from(VOLUME_SLIDER_W),
        )),
        aux[7],
    );
    frame.render_widget(
        Paragraph::new(format!("{vol_pct:>3}%"))
            .style(if vol_pct == 0 {
                dim
            } else {
                Style::default().fg(Color::Rgb(150, 160, 178))
            })
            .alignment(Alignment::Right),
        aux[9],
    );
}

fn draw_progress(frame: &mut Frame, app: &mut App, area: Rect) {
    let pos_ms = app.snapshot.position_ms;
    let dur_ms = app.snapshot.duration_ms.unwrap_or(0);
    let left_txt = format!("{} ", format_time_ms(pos_ms));
    let right_txt = format!(" {}", format_time_ms(dur_ms));

    let lw = cells(&left_txt);
    let rw = cells(&right_txt);
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(lw),
            Constraint::Min(4),
            Constraint::Length(rw),
        ])
        .split(area);

    app.hitboxes.add(chunks[1], HitAction::Progress);

    let time_style = Style::default().fg(Color::Rgb(125, 135, 152));
    frame.render_widget(Paragraph::new(left_txt).style(time_style), chunks[0]);
    frame.render_widget(Paragraph::new(right_txt).style(time_style), chunks[2]);

    let bar_w = chunks[1].width as usize;
    if bar_w == 0 {
        return;
    }
    let ratio = if dur_ms > 0 {
        (pos_ms as f64 / dur_ms as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let knob = ((bar_w.saturating_sub(1)) as f64 * ratio).round() as usize;
    let filled = "━".repeat(knob);
    let rest = "─".repeat(bar_w.saturating_sub(knob + 1));

    let line = Line::from(vec![
        Span::styled(filled, Style::default().fg(Color::White)),
        Span::styled(
            "●",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(rest, Style::default().fg(Color::Rgb(55, 62, 76))),
    ]);
    frame.render_widget(Paragraph::new(line), chunks[1]);
}
