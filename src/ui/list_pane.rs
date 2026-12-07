use crate::app::App;
use crate::app::local::{EntryStatus, LocalLocation, LocalRowKey, LocalView};
use crate::core::types::{SourceTab, TransportState, format_time_ms};
use crate::ui::hitboxes::HitAction;
use crate::ui::icons::fit_cells;
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph};
use unicode_width::UnicodeWidthStr;

pub fn draw(frame: &mut Frame, app: &mut App, area: Rect) {
    if app.active_tab == SourceTab::YouTube {
        super::ytm_view::draw(frame, app, area);
        return;
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // Search + Sort
            Constraint::Length(1), // Thin divider
            Constraint::Min(3),    // Track / YouTube / Radio list
        ])
        .split(area);

    draw_search_and_sort(frame, app, chunks[0]);

    let divider = "─".repeat(chunks[1].width as usize);
    frame.render_widget(
        Paragraph::new(divider).style(Style::default().fg(Color::Rgb(42, 46, 56))),
        chunks[1],
    );

    match app.active_tab {
        SourceTab::Local => draw_local(frame, app, chunks[2]),
        SourceTab::YouTube => unreachable!(),
        SourceTab::Radio => draw_radio_list(frame, app, chunks[2]),
        SourceTab::Queue => draw_queue_list(frame, app, chunks[2]),
    }
}

fn draw_search_and_sort(frame: &mut Frame, app: &mut App, area: Rect) {
    let (right_hint, right_hint_style) = match app.active_tab {
        SourceTab::Local => (
            format!(
                "сорт: {} {}",
                app.config.sort_field.label().to_lowercase(),
                app.config.sort_dir.arrow()
            ),
            Style::default().fg(Color::Rgb(130, 142, 162)),
        ),
        SourceTab::YouTube => unreachable!(),
        SourceTab::Radio => (
            "enter: играть · b: ★".to_string(),
            Style::default().fg(Color::Rgb(130, 142, 162)),
        ),
        SourceTab::Queue => {
            if app.ytm.is_extending_mix() {
                (
                    "⟳ подгрузка волны…".to_string(),
                    Style::default().fg(Color::Cyan),
                )
            } else if !app.queue.is_empty() {
                let pos_str = if let Some(cur) = app.queue.current_index() {
                    format!("{}/{}", cur + 1, app.queue.len())
                } else {
                    format!("{}", app.queue.len())
                };
                if app.queue.is_mix
                    || app.queue.auto_extend
                    || app.queue.continuation.is_some()
                {
                    (
                        format!("{pos_str} · ∞ волна"),
                        Style::default().fg(Color::Rgb(110, 195, 220)),
                    )
                } else {
                    (pos_str, Style::default().fg(Color::Rgb(140, 152, 174)))
                }
            } else {
                (
                    "пусто".to_string(),
                    Style::default().fg(Color::Rgb(95, 104, 122)),
                )
            }
        }
    };
    let right_w = (right_hint.width() as u16 + 1).min(area.width / 2);

    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(10), Constraint::Length(right_w)])
        .split(area);

    app.hitboxes.add(chunks[0], HitAction::Search);
    if app.active_tab == SourceTab::Local {
        app.hitboxes.add(chunks[1], HitAction::Sort);
    }

    let placeholder = match app.active_tab {
        SourceTab::Local => "/ поиск в списке...",
        SourceTab::YouTube => "/ поиск youtube или ссылка + enter...",
        SourceTab::Radio => "/ поиск радио (жанр / url) + enter...",
        SourceTab::Queue => "/ поиск в очереди...",
    };

    let field = app.search_field();
    let search_line = if app.search_focused {
        let (before, after) = field.visible_parts(chunks[0].width.saturating_sub(2));
        Line::from(vec![
            Span::styled(
                "/ ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(before, Style::default().fg(Color::White)),
            Span::styled("▌", Style::default().fg(Color::Cyan)),
            Span::styled(after, Style::default().fg(Color::White)),
        ])
    } else if field.as_str().is_empty() {
        Line::from(Span::styled(
            placeholder,
            Style::default().fg(Color::Rgb(85, 92, 108)),
        ))
    } else {
        Line::from(vec![
            Span::styled("/ ", Style::default().fg(Color::Cyan)),
            Span::styled(field.as_str(), Style::default().fg(Color::White)),
        ])
    };

    frame.render_widget(Paragraph::new(search_line), chunks[0]);
    frame.render_widget(
        Paragraph::new(truncate_width(&right_hint, chunks[1].width as usize))
            .style(right_hint_style),
        chunks[1],
    );
}

fn draw_local(frame: &mut Frame, app: &mut App, mut area: Rect) {
    const LOCAL_TAB_GAP: u16 = 3;
    let labels = LocalView::ALL.map(|view| format!("F{} {}", view.index() + 1, view.label()));
    let tabs_width = labels.iter().map(|label| label.width()).sum::<usize>()
        + labels.len().saturating_sub(1) * usize::from(LOCAL_TAB_GAP);
    let wrap = usize::from(area.width) < tabs_width && area.height > 2;
    let mut tabs = take_line(&mut area);
    let mut x = tabs.x;
    for (i, (view, label)) in LocalView::ALL.into_iter().zip(&labels).enumerate() {
        if wrap && i == 2 {
            tabs = take_line(&mut area);
            x = tabs.x;
        }
        let style = if view == app.local.view {
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            Style::default().fg(Color::Rgb(130, 142, 162))
        };
        x = draw_local_link(
            frame,
            app,
            tabs,
            x,
            label,
            style,
            Some(HitAction::LocalTab(view)),
        ) + LOCAL_TAB_GAP;
    }

    if app.local.depth() > 0 && area.height > 1 {
        let bar = take_line(&mut area);
        let crumbs = app.local_breadcrumbs();
        let mut x = bar.x;
        let style = Style::default().fg(Color::Cyan);
        for (i, crumb) in crumbs.iter().enumerate() {
            let remaining = crumbs.len() - i;
            let cells = usize::from(bar.right().saturating_sub(x));
            let separators = (remaining - 1).min(cells.saturating_sub(remaining));
            let width = (cells.saturating_sub(separators) / remaining).max(1);
            let clipped = truncate_width(crumb, width);
            let link = (remaining > 1).then_some(HitAction::LocalBreadcrumb(i));
            x = draw_local_link(frame, app, bar, x, &clipped, style, link);
            if separators > 0 {
                x = draw_local_link(
                    frame,
                    app,
                    bar,
                    x,
                    "›",
                    Style::default().fg(Color::DarkGray),
                    None,
                );
            }
        }
    }

    if area.height > 1 && matches!(app.local.location(), Some(LocalLocation::Folder(_))) {
        let line = take_line(&mut area);
        draw_local_link(
            frame,
            app,
            line,
            line.x,
            "F5 Играть папку",
            Style::default().fg(Color::Cyan),
            Some(HitAction::PlayFolder),
        );
    }

    draw_local_list(frame, app, area);
}

fn take_line(area: &mut Rect) -> Rect {
    let line = Rect {
        height: area.height.min(1),
        ..*area
    };
    area.y += line.height;
    area.height -= line.height;
    line
}

fn draw_local_link(
    frame: &mut Frame,
    app: &mut App,
    bar: Rect,
    x: u16,
    label: &str,
    style: Style,
    action: Option<HitAction>,
) -> u16 {
    let label = truncate_width(label, usize::from(bar.right().saturating_sub(x)));
    let rect = Rect::new(x, bar.y, label.width() as u16, bar.height);
    if !rect.is_empty() {
        frame.render_widget(Paragraph::new(label).style(style), rect);
        if let Some(action) = action {
            app.hitboxes.add(rect, action);
        }
    }
    rect.right()
}

fn draw_local_list(frame: &mut Frame, app: &mut App, area: Rect) {
    if area.is_empty() {
        return;
    }
    if app.local_rows.is_empty() {
        let msg = if app.scanning {
            "сканируем папку с музыкой..."
        } else if !app.search_field().as_str().is_empty() {
            "ничего не найдено"
        } else {
            "треков не найдено · нажми o → c чтобы выбрать папку"
        };
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled(
                    msg,
                    Style::default().fg(Color::Rgb(100, 108, 122)),
                )),
            ]),
            area,
        );
        return;
    }

    let visible_h = area.height as usize;
    if visible_h > 0 {
        if app.selected_idx < app.list_scroll {
            app.list_scroll = app.selected_idx;
        } else if app.selected_idx >= app.list_scroll + visible_h {
            app.list_scroll = app.selected_idx + 1 - visible_h;
        }
    }

    let playing_id = app.snapshot.track_id;
    let total_w = area.width as usize;

    let items: Vec<ListItem> = app
        .local_rows
        .iter()
        .skip(app.list_scroll)
        .take(visible_h.max(1))
        .enumerate()
        .map(|(offset, row)| {
            let abs_idx = app.list_scroll + offset;
            let is_selected = abs_idx == app.selected_idx;

            if let Some(t) = row.track.and_then(|id| app.local_track(id)) {
                let is_playing = playing_id == Some(t.id);
                let prefix = if is_playing {
                    "▶ "
                } else if is_selected {
                    "> "
                } else {
                    "  "
                };
                let dur = t
                    .duration_ms
                    .map(format_time_ms)
                    .unwrap_or_else(|| "--:--".to_string());
                let badge = t.quality_badge();
                let right = format!("  {badge}  {dur}");
                let right_w = right.width();
                let left_budget = total_w.saturating_sub(right_w + 2);
                let label = if row.label.is_empty() {
                    format!("{} — {}", t.artist, t.title)
                } else {
                    row.label.clone()
                };
                let truncated = truncate_width(&label, left_budget);
                let pad = left_budget.saturating_sub(truncated.width());

                let row_style = if is_selected {
                    Style::default()
                        .bg(Color::Rgb(28, 34, 46))
                        .fg(if is_playing {
                            Color::Cyan
                        } else {
                            Color::White
                        })
                        .add_modifier(Modifier::BOLD)
                } else if is_playing {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Rgb(190, 198, 212))
                };

                let badge_style = if is_selected {
                    Style::default()
                        .bg(Color::Rgb(28, 34, 46))
                        .fg(Color::Rgb(125, 140, 165))
                } else {
                    Style::default().fg(Color::Rgb(90, 98, 114))
                };

                ListItem::new(Line::from(vec![
                    Span::styled(prefix, row_style),
                    Span::styled(truncated, row_style),
                    Span::styled(" ".repeat(pad), row_style),
                    Span::styled(right, badge_style),
                ]))
            } else {
                let marker = match (&row.key, row.status) {
                    (_, Some(EntryStatus::Missing)) => "Нет файла · ",
                    (_, Some(EntryStatus::Unsupported)) => "Не поддерживается · ",
                    (LocalRowKey::Back, _) => "← ",
                    (LocalRowKey::Open(LocalLocation::Folder(_)), _) => "▸ ",
                    (LocalRowKey::Open(LocalLocation::Imported(_)), _) => "≡ ",
                    _ => "› ",
                };
                let color = if row.status.is_some() {
                    Color::Yellow
                } else {
                    Color::Cyan
                };
                let mut style = Style::default().fg(color);
                if is_selected {
                    style = style
                        .bg(Color::Rgb(28, 34, 46))
                        .add_modifier(Modifier::BOLD);
                }
                let prefix = if is_selected { "> " } else { "  " };
                let label = truncate_width(&format!("{prefix}{marker}{}", row.label), total_w);
                ListItem::new(Line::from(Span::styled(label, style)))
            }
        })
        .collect();

    let hit_area = Rect {
        height: area.height.min(items.len() as u16),
        ..area
    };
    app.hitboxes.add(hit_area, HitAction::TrackList);
    let mut state = ListState::default();
    frame.render_stateful_widget(List::new(items), area, &mut state);
}

fn draw_radio_list(frame: &mut Frame, app: &mut App, area: Rect) {
    if app.radio_stations.is_empty() {
        let msg = if app.radio_busy {
            "загружаю станции с radio-browser.info..."
        } else {
            "нажми / чтобы найти радио (lofi, rock, synthwave) или вставить прямой url"
        };
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled(
                    msg,
                    Style::default().fg(Color::Rgb(110, 118, 134)),
                )),
            ]),
            area,
        );
        return;
    }

    let visible_h = area.height as usize;
    if visible_h > 0 {
        if app.radio_selected < app.radio_scroll {
            app.radio_scroll = app.radio_selected;
        } else if app.radio_selected >= app.radio_scroll + visible_h {
            app.radio_scroll = app.radio_selected + 1 - visible_h;
        }
    }

    let total_w = area.width as usize;
    let items: Vec<ListItem> = app
        .radio_stations
        .iter()
        .skip(app.radio_scroll)
        .take(visible_h.max(1))
        .enumerate()
        .map(|(off, st)| {
            let abs = app.radio_scroll + off;
            let is_sel = abs == app.radio_selected;
            let is_fav = app
                .config
                .favorite_stations
                .iter()
                .any(|f| f.uuid == st.uuid);
            let prefix = if is_fav {
                "★ "
            } else if is_sel {
                "> "
            } else {
                "  "
            };
            let right = if st.bitrate > 0 {
                format!("  {} {}k  {}", st.codec, st.bitrate, st.country)
            } else {
                format!("  {}  {}", st.codec, st.country)
            };
            let left_budget = total_w.saturating_sub(right.width() + 2);
            let truncated = truncate_width(&st.name, left_budget);
            let pad = left_budget.saturating_sub(truncated.width());

            let row_style = if is_sel {
                Style::default()
                    .bg(Color::Rgb(28, 34, 46))
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else if is_fav {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default().fg(Color::Rgb(190, 198, 212))
            };
            let right_style = if is_sel {
                Style::default()
                    .bg(Color::Rgb(28, 34, 46))
                    .fg(Color::Rgb(130, 145, 170))
            } else {
                Style::default().fg(Color::Rgb(90, 98, 114))
            };

            ListItem::new(Line::from(vec![
                Span::styled(prefix, row_style),
                Span::styled(truncated, row_style),
                Span::styled(" ".repeat(pad), row_style),
                Span::styled(right, right_style),
            ]))
        })
        .collect();

    let hit_area = Rect {
        height: area.height.min(items.len() as u16),
        ..area
    };
    app.hitboxes.add(hit_area, HitAction::TrackList);
    let mut state = ListState::default();
    frame.render_stateful_widget(List::new(items), area, &mut state);
}

fn draw_queue_list(frame: &mut Frame, app: &mut App, area: Rect) {
    draw_queue_list_view(frame, app, area, true);
}

pub(crate) fn draw_queue_list_view(
    frame: &mut Frame,
    app: &mut App,
    area: Rect,
    filtered_by_search: bool,
) {
    if area.is_empty() {
        return;
    }
    if app.queue.is_empty() {
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled(
                    "очередь пуста · запусти трек в youtube (2) или нажми a чтобы добавить",
                    Style::default().fg(Color::Rgb(110, 118, 134)),
                )),
            ]),
            area,
        );
        return;
    }
    let filtered = if filtered_by_search {
        app.queue_filtered_indices()
    } else {
        (0..app.queue.len()).collect()
    };
    if filtered.is_empty() {
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled(
                    "в очереди ничего не найдено",
                    Style::default().fg(Color::Rgb(110, 118, 134)),
                )),
            ]),
            area,
        );
        return;
    }

    let (c1, _) = app.cover.accent_rgb();
    let accent = Color::Rgb(c1.r.max(135), c1.g.max(135), c1.b.max(135));
    let current_pos = app.queue.current_index();
    let is_resolving = app.resolving_track_label().is_some();
    let mut list_area = area;

    if list_area.height >= 10
        && let Some(cur_idx) = current_pos
        && let Some(cur_entry) = app.queue.entry(cur_idx)
    {
        let header_row = take_line(&mut list_area);
        let rule_row = take_line(&mut list_area);
        let (artist, title, _badge, dur_ms) = app.queue_entry_parts(cur_idx, cur_entry);
        let play_icon = if app.snapshot.state == TransportState::Paused {
            "⏸ "
        } else {
            "▶ "
        };
        let (right_text, right_style) = if is_resolving {
            (
                "Загрузка…".to_string(),
                Style::default().fg(Color::Rgb(240, 195, 105)),
            )
        } else {
            let remaining = app.queue.remaining();
            let text = match (dur_ms.map(format_time_ms), remaining) {
                (Some(dur), rem) if rem > 0 => format!("{dur} · далее {rem}"),
                (Some(dur), _) => dur,
                (None, rem) if rem > 0 => format!("далее {rem}"),
                (None, _) => String::new(),
            };
            (text, Style::default().fg(Color::Rgb(125, 136, 158)))
        };

        let header_w = header_row.width as usize;
        let right_w = right_text.width();
        let left_budget = header_w.saturating_sub(
            play_icon.width() + if right_w > 0 { right_w + 2 } else { 0 },
        );
        let title_fit = truncate_width(&title, left_budget);
        let mut used_left = title_fit.width();
        let mut header_spans = vec![
            Span::styled(
                play_icon,
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                title_fit,
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
        ];
        if !artist.is_empty() && left_budget.saturating_sub(used_left) >= 4 {
            let art_fit = truncate_width(&artist, left_budget - used_left - 3);
            if !art_fit.is_empty() {
                used_left += 3 + art_fit.width();
                header_spans.push(Span::styled(
                    format!(" · {art_fit}"),
                    Style::default().fg(Color::Rgb(135, 146, 168)),
                ));
            }
        }
        if !right_text.is_empty() {
            let gap = header_w.saturating_sub(play_icon.width() + used_left + right_w);
            if gap > 0 {
                header_spans.push(Span::raw(" ".repeat(gap)));
            }
            header_spans.push(Span::styled(right_text, right_style));
        }
        frame.render_widget(Paragraph::new(Line::from(header_spans)), header_row);
        frame.render_widget(
            Paragraph::new("─".repeat(rule_row.width as usize))
                .style(Style::default().fg(Color::Rgb(38, 44, 56))),
            rule_row,
        );
    }

    if list_area.height >= 6 {
        let footer_row = Rect {
            y: list_area.bottom() - 1,
            height: 1,
            ..list_area
        };
        list_area.height -= 1;
        let hint = truncate_width(
            "Enter играть · Shift+↑↓ порядок · Del убрать · w +волна · c очистить",
            footer_row.width as usize,
        );
        frame.render_widget(
            Paragraph::new(hint).style(Style::default().fg(Color::Rgb(92, 100, 118))),
            footer_row,
        );
    }

    let visible_h = list_area.height as usize;
    app.queue_selected = app.queue_selected.min(filtered.len() - 1);
    if visible_h > 0 {
        if app.queue_selected < app.queue_scroll {
            app.queue_scroll = app.queue_selected;
        } else if app.queue_selected >= app.queue_scroll + visible_h {
            app.queue_scroll = app.queue_selected + 1 - visible_h;
        }
    }

    let total_w = list_area.width as usize;
    let num_w = if app.queue.len() >= 100 { 3 } else { 2 };
    let pause_or_play = if app.snapshot.state == TransportState::Paused {
        "⏸"
    } else {
        "▶"
    };
    let items: Vec<ListItem> = filtered
        .iter()
        .skip(app.queue_scroll)
        .take(visible_h.max(1))
        .enumerate()
        .map(|(off, &real_idx)| {
            let abs = app.queue_scroll + off;
            let is_sel = abs == app.queue_selected;
            let is_playing = current_pos == Some(real_idx);
            let is_played = current_pos.is_some_and(|cur| real_idx < cur);
            let entry = &app.queue.entries()[real_idx];
            let (artist, title, badge, duration_ms) = app.queue_entry_parts(real_idx, entry);

            let gutter_mark = if is_playing {
                pause_or_play
            } else if is_sel {
                "▌"
            } else {
                " "
            };
            let gutter = format!("{gutter_mark} {:>num_w$}  ", real_idx + 1);

            let (right_text, right_amber) = if is_playing && is_resolving {
                ("  Загрузка…".to_string(), true)
            } else {
                let dur = duration_ms.map(format_time_ms);
                let text = match (badge.is_empty(), dur) {
                    (false, Some(dur)) => format!("  {badge}  {dur}"),
                    (false, None) => format!("  {badge}"),
                    (true, Some(dur)) => format!("  {dur}"),
                    (true, None) => String::new(),
                };
                (text, false)
            };

            let left_budget = total_w.saturating_sub(gutter.width() + right_text.width());
            let full = if artist.is_empty() {
                title.clone()
            } else {
                format!("{artist} — {title}")
            };
            let truncated = truncate_width(&full, left_budget);
            let pad = left_budget.saturating_sub(truncated.width());

            let (bg, gutter_fg, artist_fg, title_fg, right_fg, bold_title) =
                match (is_sel, is_playing, is_played) {
                    (true, true, _) => (
                        Some(Color::Rgb(34, 48, 68)),
                        accent,
                        Color::Rgb(175, 200, 225),
                        Color::White,
                        Color::Rgb(165, 195, 225),
                        true,
                    ),
                    (true, false, _) => (
                        Some(Color::Rgb(38, 48, 66)),
                        Color::Cyan,
                        Color::Rgb(175, 186, 206),
                        Color::White,
                        Color::Rgb(155, 168, 190),
                        true,
                    ),
                    (false, true, _) => (
                        Some(Color::Rgb(20, 30, 44)),
                        accent,
                        Color::Rgb(155, 182, 210),
                        accent,
                        Color::Rgb(145, 175, 205),
                        true,
                    ),
                    (false, false, true) => (
                        None,
                        Color::Rgb(70, 76, 90),
                        Color::Rgb(92, 98, 114),
                        Color::Rgb(118, 125, 142),
                        Color::Rgb(80, 86, 100),
                        false,
                    ),
                    (false, false, false) => (
                        None,
                        Color::Rgb(88, 96, 114),
                        Color::Rgb(140, 150, 170),
                        Color::Rgb(226, 232, 244),
                        Color::Rgb(120, 130, 148),
                        false,
                    ),
                };
            let apply_bg = |s: Style| if let Some(c) = bg { s.bg(c) } else { s };
            let gutter_style = if is_playing || is_sel {
                apply_bg(Style::default().fg(gutter_fg).add_modifier(Modifier::BOLD))
            } else {
                apply_bg(Style::default().fg(gutter_fg))
            };
            let artist_style = apply_bg(Style::default().fg(artist_fg));
            let sep_style = apply_bg(Style::default().fg(gutter_fg));
            let title_style = if bold_title {
                apply_bg(Style::default().fg(title_fg).add_modifier(Modifier::BOLD))
            } else {
                apply_bg(Style::default().fg(title_fg))
            };
            let right_style = if right_amber {
                apply_bg(Style::default().fg(Color::Rgb(240, 195, 105)))
            } else {
                apply_bg(Style::default().fg(right_fg))
            };

            let mut spans = vec![Span::styled(gutter, gutter_style)];
            if !artist.is_empty()
                && let Some((art_part, title_part)) = truncated.split_once(" — ")
            {
                spans.push(Span::styled(art_part.to_string(), artist_style));
                spans.push(Span::styled(" — ", sep_style));
                spans.push(Span::styled(title_part.to_string(), title_style));
            } else {
                let st = if artist.is_empty() {
                    title_style
                } else {
                    artist_style
                };
                spans.push(Span::styled(truncated, st));
            }
            if pad > 0 {
                spans.push(Span::styled(" ".repeat(pad), artist_style));
            }
            if !right_text.is_empty() {
                spans.push(Span::styled(right_text, right_style));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();

    let hit_area = Rect {
        height: list_area.height.min(items.len() as u16),
        ..list_area
    };
    app.hitboxes.add(hit_area, HitAction::QueueList);
    let mut state = ListState::default();
    frame.render_stateful_widget(List::new(items), list_area, &mut state);
}

fn truncate_width(s: &str, max_w: usize) -> String {
    if max_w == 0 {
        return String::new();
    }
    if s.width() <= max_w {
        return s.to_string();
    }
    let budget = u16::try_from(max_w - 1).unwrap_or(u16::MAX);
    format!("{}…", fit_cells(s, budget))
}
