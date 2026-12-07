use crate::app::App;
use crate::app::ytm_account::AccountAction;
use crate::core::types::IconSet;
use crate::ui::hitboxes::{HitAction, HitLayer};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Clear, Paragraph};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsAction {
    Close,
    LibraryFolder,
    Device(Option<String>),
    #[cfg(windows)]
    OutputMode,
    InstallHelper,
    YtmAccount(AccountAction),
    NormalizeVolume,
    Crossfade,
    SleepTimer,
    ClearAudioCache,
    DiscordRpc,
    PlayerView,
    Visualizer,
    CoverMode,
    GlyphMode,
    Icons,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RowId {
    Action(SettingsAction),
    Section(&'static str),
    Info(&'static str),
    Root(PathBuf),
}

struct Row {
    id: RowId,
    text: String,
    selected: bool,
    active: bool,
    pending: bool,
}

impl Row {
    fn new(id: RowId, text: impl Into<String>) -> Self {
        Self {
            id,
            text: text.into(),
            selected: false,
            active: false,
            pending: false,
        }
    }

    fn action(action: SettingsAction, text: impl Into<String>) -> Self {
        Self::new(RowId::Action(action), text)
    }

    fn section(text: &'static str) -> Self {
        Self::new(RowId::Section(text), text)
    }

    fn info(id: &'static str, text: impl Into<String>) -> Self {
        Self::new(RowId::Info(id), text)
    }

    fn action_id(&self) -> Option<&SettingsAction> {
        match &self.id {
            RowId::Action(action) => Some(action),
            _ => None,
        }
    }

    fn style(&self, hovered: bool, focused: bool) -> Style {
        let foreground = if self.pending {
            Color::Yellow
        } else if self.active {
            Color::Cyan
        } else if self.selected {
            Color::LightBlue
        } else {
            Color::Gray
        };
        let mut style = Style::default().fg(foreground);
        if matches!(&self.id, RowId::Section(_)) {
            style = style.fg(Color::White).add_modifier(Modifier::BOLD);
        }
        if hovered {
            style = style.bg(Color::Rgb(39, 49, 65));
        }
        if focused {
            style = style.add_modifier(Modifier::UNDERLINED | Modifier::BOLD);
        }
        style
    }

    fn label(&self, focused: bool) -> String {
        let marker = if focused { "> " } else { "  " };
        let mut tags = String::new();
        if self.active {
            tags.push_str("[активно] ");
        }
        if self.selected {
            tags.push_str("[выбрано] ");
        }
        if self.pending {
            tags.push_str("[ожидание] ");
        }
        format!("{marker}{tags}{}", self.text)
    }
}

#[derive(Debug)]
pub struct SettingsState {
    focus: SettingsAction,
    top: Option<RowId>,
    viewport_height: usize,
}

impl Default for SettingsState {
    fn default() -> Self {
        Self {
            focus: SettingsAction::LibraryFolder,
            top: None,
            viewport_height: 0,
        }
    }
}

impl SettingsState {
    fn first_row(&self, rows: &[Row]) -> usize {
        self.top
            .as_ref()
            .and_then(|id| rows.iter().position(|row| row.id == *id))
            .unwrap_or(0)
            .min(rows.len().saturating_sub(self.viewport_height.max(1)))
    }

    fn move_focus(&mut self, rows: &[Row], delta: isize, wrap: bool) {
        let close = SettingsAction::Close;
        let actions: Vec<_> = std::iter::once((None, &close))
            .chain(
                rows.iter()
                    .enumerate()
                    .filter_map(|(index, row)| row.action_id().map(|action| (Some(index), action))),
            )
            .collect();
        let current = actions
            .iter()
            .position(|(_, action)| **action == self.focus);
        let last = actions.len() as isize - 1;
        let index = current.map_or(if delta < 0 { last } else { 0 }, |i| {
            let next = i as isize + delta;
            if wrap {
                next.rem_euclid(last + 1)
            } else {
                next.clamp(0, last)
            }
        });
        let (row, action) = actions[index as usize];
        self.focus = action.clone();
        let Some(row) = row else { return };
        let top = self.first_row(rows);
        let height = self.viewport_height.max(1);
        let desired = if row < top {
            row
        } else if row >= top + height {
            row + 1 - height
        } else {
            top
        };
        self.top = rows.get(desired).map(|row| row.id.clone());
    }

    fn scroll(&mut self, rows: &[Row], delta: isize) {
        let top = self
            .first_row(rows)
            .saturating_add_signed(delta)
            .min(rows.len().saturating_sub(self.viewport_height.max(1)));
        self.top = rows.get(top).map(|row| row.id.clone());
    }
}

fn rows(app: &App) -> Vec<Row> {
    let mut rows = vec![Row::section("Библиотека")];
    if app.roots.is_empty() {
        rows.push(Row::info("roots", "Папка не выбрана"));
    }
    for root in &app.roots {
        rows.push(Row::new(
            RowId::Root(root.clone()),
            root.display().to_string(),
        ));
    }
    rows.push(Row::action(
        SettingsAction::LibraryFolder,
        "Выбрать папку [C]",
    ));

    rows.push(Row::section("Аудиовывод"));
    let actual = app.snapshot.output_format.as_ref();
    let using_default = app.active_device_selection().is_none();
    let default_label = if using_default {
        actual.map_or_else(
            || "Системный выход".into(),
            |out| format!("Системный выход · {}", out.device_name),
        )
    } else {
        "Системный выход".into()
    };
    for device in std::iter::once(None).chain(app.audio_devices.iter().cloned().map(Some)) {
        let name = device.clone().unwrap_or_else(|| default_label.clone());
        let mut row = Row::action(SettingsAction::Device(device.clone()), name);
        row.selected = app.config.audio_device == device;
        row.pending = app
            .pending_device
            .as_ref()
            .is_some_and(|request| request.device == device && !request.mode_only);
        row.active = actual.is_some_and(|out| match &device {
            Some(name) => *name == out.device_name,
            None => using_default,
        });
        rows.push(row);
    }

    #[cfg(windows)]
    {
        let mode = actual.map_or(app.config.output_mode, |out| out.mode);
        let switching = app
            .pending_device
            .as_ref()
            .filter(|request| request.mode_only);
        let label = switching.map_or_else(
            || format!("WASAPI {mode:?} [M]"),
            |request| format!("WASAPI {mode:?} → {:?} [M]", request.mode),
        );
        let mut row = Row::action(SettingsAction::OutputMode, label);
        row.pending = switching.is_some();
        rows.push(row);
    }

    rows.push(Row::section("YouTube Music и авторизация"));
    if app.ytm.capabilities.helper {
        rows.push(Row::info("helper", "yt-dlp · найден"));
    } else {
        let mut row = Row::action(
            SettingsAction::InstallHelper,
            if app.ytm.helper_installing {
                "yt-dlp · загружается…"
            } else {
                "yt-dlp · установить [I]"
            },
        );
        row.pending = app.ytm.helper_installing;
        rows.push(row);
        if let Some(message) = &app.ytm.helper_error {
            rows.push(Row::info("helper_error", message.clone()));
        }
    }
    rows.push(Row::info(
        "js_runtime",
        app.ytm.capabilities.runtime.map_or_else(
            || "JS runtime · не найден".to_owned(),
            |runtime| format!("JS runtime · {runtime}"),
        ),
    ));
    rows.push(Row::info("account", app.ytm.account.session.label()));
    for (action, label) in [
        (AccountAction::Device, "Войти по коду"),
        (AccountAction::BrowserCookies, "Импорт cookies из браузера"),
        (AccountAction::CookieFile, "Импорт cookies.txt"),
        (AccountAction::Logout, "Выйти"),
    ] {
        let mut row = Row::action(SettingsAction::YtmAccount(action), label);
        row.pending = app.ytm.account.pending() && action != AccountAction::Logout;
        rows.push(row);
    }
    #[cfg(unix)]
    rows.push(Row::action(
        SettingsAction::YtmAccount(AccountAction::Save),
        if app.config.ytm_save_session {
            "Сохранять сессию · да"
        } else {
            "Сохранять сессию · нет"
        },
    ));
    if let Some(message) = app.ytm.account.status {
        rows.push(Row::info("account_status", message));
    }

    rows.push(Row::section("Воспроизведение"));
    let mut norm_row = Row::action(
        SettingsAction::NormalizeVolume,
        if app.config.normalize_volume {
            "Автогромкость (ReplayGain/AGC) · вкл"
        } else {
            "Автогромкость (ReplayGain/AGC) · выкл"
        },
    );
    norm_row.active = app.config.normalize_volume;
    rows.push(norm_row);
    let cf_label = if app.config.crossfade_secs == 0 {
        "Crossfade · выкл  [←/→ или Enter]".to_owned()
    } else {
        format!("Crossfade · {}с  [←/→ или Enter]", app.config.crossfade_secs)
    };
    let mut cf_row = Row::action(SettingsAction::Crossfade, cf_label);
    cf_row.active = app.config.crossfade_secs > 0;
    rows.push(cf_row);
    let sleep_label = app.sleep_timer_label();
    let mut sleep_row = Row::action(
        SettingsAction::SleepTimer,
        format!("Таймер сна · {sleep_label}  [←/→ или Enter]"),
    );
    sleep_row.active = app.sleep_timer != crate::app::SleepTimer::Off;
    rows.push(sleep_row);

    rows.push(Row::section("Кэш и интеграции"));
    let (cached_count, cached_bytes) = crate::core::stream::audio_cache::stats();
    let cached_mb = cached_bytes as f64 / (1024.0 * 1024.0);
    rows.push(Row::action(
        SettingsAction::ClearAudioCache,
        format!("Кэш аудио · {cached_mb:.1} МБ ({cached_count} треков) · Enter очистить"),
    ));
    let mut rpc_row = Row::action(
        SettingsAction::DiscordRpc,
        if app.config.discord_rpc {
            "Discord Rich Presence · вкл"
        } else {
            "Discord Rich Presence · выкл"
        },
    );
    rpc_row.active = app.config.discord_rpc;
    rows.push(rpc_row);
    rows.push(Row::info("discord_status", app.discord.status().label()));

    rows.push(Row::section("Интерфейс"));
    rows.extend([
        Row::action(
            SettingsAction::PlayerView,
            format!("Вид · {}", app.view_mode.label()),
        ),
        Row::action(
            SettingsAction::Visualizer,
            format!("Визуализатор · {}", app.config.visualizer_mode.label()),
        ),
        Row::action(
            SettingsAction::CoverMode,
            format!("Обложка · {}", app.config.cover_mode.label()),
        ),
        Row::action(
            SettingsAction::GlyphMode,
            format!("Палитра · {}", app.config.glyph_palette.display_name()),
        ),
        Row::action(
            SettingsAction::Icons,
            match app.config.icon_set {
                IconSet::Unicode => "Значки · Unicode [A]",
                IconSet::Ascii => "Значки · ASCII [A]",
            },
        ),
    ]);
    rows.push(Row::info("graphics", app.graphics.caps().description()));
    rows
}

pub fn move_focus(app: &mut App, delta: isize, wrap: bool) {
    let rows = rows(app);
    app.settings.move_focus(&rows, delta, wrap);
    app.hitboxes.invalidate();
}

pub fn scroll(app: &mut App, delta: isize) {
    let rows = rows(app);
    app.settings.scroll(&rows, delta);
    app.hitboxes.invalidate();
}

pub fn focused(app: &App) -> SettingsAction {
    if app.settings.focus == SettingsAction::Close {
        return SettingsAction::Close;
    }
    let rows = rows(app);
    rows.iter()
        .filter_map(Row::action_id)
        .find(|action| **action == app.settings.focus)
        .or_else(|| rows.iter().find_map(Row::action_id))
        .cloned()
        .unwrap_or(SettingsAction::Close)
}

pub fn adjust(app: &mut App, delta: isize) {
    match focused(app) {
        SettingsAction::NormalizeVolume => app.toggle_normalize_volume(),
        SettingsAction::Crossfade => app.cycle_crossfade(delta),
        SettingsAction::SleepTimer => app.cycle_sleep_timer_dir(delta),
        SettingsAction::DiscordRpc => app.toggle_discord_rpc(),
        _ => {}
    }
    app.hitboxes.invalidate();
}

pub fn activate(app: &mut App, action: SettingsAction) {
    match action {
        SettingsAction::Close => app.close_settings(),
        SettingsAction::LibraryFolder => app.open_folder_picker(),
        SettingsAction::Device(device) => app.apply_selected_device(device),
        #[cfg(windows)]
        SettingsAction::OutputMode => app.toggle_output_mode(),
        SettingsAction::InstallHelper if !app.ytm.capabilities.helper => app.install_yt_dlp(),
        SettingsAction::InstallHelper => {}
        SettingsAction::YtmAccount(action) => app.ytm_account_action(action),
        SettingsAction::NormalizeVolume => app.toggle_normalize_volume(),
        SettingsAction::Crossfade => app.cycle_crossfade(1),
        SettingsAction::SleepTimer => app.cycle_sleep_timer(),
        SettingsAction::ClearAudioCache => app.clear_audio_cache(),
        SettingsAction::DiscordRpc => app.toggle_discord_rpc(),
        SettingsAction::PlayerView => app.cycle_player_view(),
        SettingsAction::Visualizer => app.cycle_visualizer_mode(),
        SettingsAction::CoverMode => app.cycle_cover_mode(),
        SettingsAction::GlyphMode => app.cycle_glyph_palette(),
        SettingsAction::Icons => app.toggle_icon_set(),
    }
}

pub fn draw_settings_overlay(frame: &mut Frame, app: &mut App, area: Rect) {
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            if let Some(cell) = frame.buffer_mut().cell_mut((x, y)) {
                cell.set_style(Style::default().add_modifier(Modifier::DIM));
            }
        }
    }
    let width = area.width.saturating_sub(4).min(88);
    let height = area.height.saturating_sub(4).min(30);
    if width < 10 || height < 4 {
        return;
    }
    let popup = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    let rows = rows(app);
    let block = Block::bordered()
        .title(" Настройки ")
        .border_style(Style::default().fg(Color::Rgb(115, 135, 160)));
    let viewport = block.inner(popup);
    app.settings.viewport_height = viewport.height.into();
    let start = app.settings.first_row(&rows);
    let bottom = start + usize::from(viewport.height);
    let arrows = match (start > 0, bottom < rows.len()) {
        (true, true) => " ↑↓ ",
        (true, false) => " ↑ ",
        (false, true) => " ↓ ",
        (false, false) => "",
    };

    frame.render_widget(Clear, popup);
    frame.render_widget(
        block.title_bottom(format!(" Tab / ↑↓ · ←→ · Enter · Esc {arrows}")),
        popup,
    );
    let close = Rect::new(popup.right() - 4, popup.y, 3, 1);
    app.hitboxes.register(
        viewport,
        popup,
        HitAction::SettingsViewport,
        HitLayer::Modal,
    );
    let close_action = HitAction::Settings(SettingsAction::Close);
    app.hitboxes
        .register(close, popup, close_action.clone(), HitLayer::Modal);

    for (offset, row) in rows
        .iter()
        .skip(start)
        .take(viewport.height.into())
        .enumerate()
    {
        let rect = Rect::new(viewport.x, viewport.y + offset as u16, viewport.width, 1);
        if let Some(action) = row.action_id() {
            app.hitboxes.register(
                rect,
                viewport,
                HitAction::Settings(action.clone()),
                HitLayer::Modal,
            );
        }
    }

    let hover = app.hitboxes.hovered(true);
    let close_style = Row::action(SettingsAction::Close, "[×]").style(
        hover == Some(&close_action),
        app.settings.focus == SettingsAction::Close,
    );
    frame.render_widget(Paragraph::new("[×]").style(close_style), close);
    for (offset, row) in rows
        .iter()
        .skip(start)
        .take(viewport.height.into())
        .enumerate()
    {
        let rect = Rect::new(viewport.x, viewport.y + offset as u16, viewport.width, 1);
        let focus = row.action_id() == Some(&app.settings.focus);
        let hover =
            matches!(hover, Some(HitAction::Settings(action)) if Some(action) == row.action_id());
        frame.render_widget(
            Paragraph::new(row.label(focus)).style(row.style(hover, focus)),
            rect,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::core::types::{AudioCommand, OutputFormatInfo, OutputMode};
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

    fn click(app: &mut App, position: Position) {
        mouse(app, position, MouseEventKind::Down(MouseButton::Left));
    }

    fn point(app: &App, action: SettingsAction) -> Position {
        app.hitboxes
            .target(&HitAction::Settings(action))
            .unwrap()
            .rect
            .as_position()
    }

    #[test]
    fn tab_arrows_and_russian_keys_focus_stable_rows_and_scroll_them_into_view() {
        let (mut app, _commands, _events) = App::for_test(AppConfig::default());
        app.show_settings = true;
        app.audio_devices = (0..24).map(|id| format!("DAC {id:02}")).collect();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();

        assert_eq!(focused(&app), SettingsAction::LibraryFolder);
        key(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(focused(&app), SettingsAction::Close);
        key(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(focused(&app), SettingsAction::LibraryFolder);
        key(&mut app, KeyCode::Tab, KeyModifiers::SHIFT);
        assert_eq!(focused(&app), SettingsAction::Close);
        key(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(focused(&app), SettingsAction::Close);
        key(&mut app, KeyCode::Char('о'), KeyModifiers::NONE); // J
        key(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(focused(&app), SettingsAction::Device(None));
        key(&mut app, KeyCode::Char('л'), KeyModifiers::NONE); // K
        assert_eq!(focused(&app), SettingsAction::LibraryFolder);

        key(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
        key(&mut app, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(focused(&app), SettingsAction::Icons);
        terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();
        let rows_before = rows(&app);
        let stable_top = app.settings.top.clone().unwrap();
        let top_before = app.settings.first_row(&rows_before);
        assert_eq!(rows_before[top_before].id, stable_top);
        app.audio_devices.insert(0, "Another device".into());
        let rows_after = rows(&app);
        assert_eq!(
            rows_after[app.settings.first_row(&rows_after)].id,
            stable_top
        );
        assert_eq!(focused(&app), SettingsAction::Icons);
    }

    #[test]
    fn modal_clips_hits_and_absorbs_background_events_at_both_sizes() {
        for (width, height) in [(80, 24), (120, 36)] {
            let (mut app, commands, _events) = App::for_test(AppConfig::default());
            app.audio_devices = (0..32).map(|id| format!("DAC {id:02}")).collect();
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();
            let view = app
                .hitboxes
                .target(&HitAction::PlayerView)
                .unwrap()
                .rect
                .as_position();
            app.show_settings = true;
            terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();

            click(&mut app, view);
            assert_eq!(app.view_mode, crate::core::types::PlayerView::Split);
            mouse(&mut app, Position::new(0, 0), MouseEventKind::ScrollDown);
            assert!(app.settings.top.is_none());
            assert!(commands.try_recv().is_err());

            terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();
            let close = point(&app, SettingsAction::Close);
            assert_eq!(
                terminal.backend().buffer().cell(close).unwrap().symbol(),
                "["
            );
            assert_eq!(
                terminal
                    .backend()
                    .buffer()
                    .cell((close.x + 1, close.y))
                    .unwrap()
                    .symbol(),
                "×"
            );
            assert_eq!(
                terminal
                    .backend()
                    .buffer()
                    .cell((close.x + 2, close.y))
                    .unwrap()
                    .symbol(),
                "]"
            );
            assert!(
                terminal
                    .backend()
                    .buffer()
                    .cell(view)
                    .unwrap()
                    .modifier
                    .contains(Modifier::DIM)
            );
            let folder = point(&app, SettingsAction::LibraryFolder);
            let default = point(&app, SettingsAction::Device(None));
            assert_eq!(
                terminal.backend().buffer().cell(folder).unwrap().symbol(),
                ">"
            );
            let before = app.hitboxes.hit(default, true).unwrap().frame_id;
            assert!(
                app.hitboxes
                    .target(&HitAction::Settings(SettingsAction::Icons))
                    .is_none()
            );

            mouse(&mut app, default, MouseEventKind::ScrollDown);
            click(&mut app, default);
            assert!(commands.try_recv().is_err());
            assert!(app.hitboxes.hit(default, true).is_none());
            terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();
            let after = app.hitboxes.hit(default, true).unwrap().frame_id;
            assert_ne!(before, after);
            assert!(app.settings.first_row(&rows(&app)) > 0);

            handle_event(&mut app, Event::Resize(width, height));
            click(&mut app, close);
            assert!(app.show_settings);
            assert!(app.hitboxes.hit(default, true).is_none());
            terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();
            click(&mut app, close);
            assert!(!app.show_settings);
            click(&mut app, view);
            assert_eq!(app.view_mode, crate::core::types::PlayerView::Split);
            terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();
            click(&mut app, view);
            assert_eq!(app.view_mode, crate::core::types::PlayerView::CoverLyrics);
        }
    }

    #[test]
    fn settings_render_independent_focus_hover_selection_and_active_output() {
        let mut config = AppConfig::default();
        config.audio_device = Some("Selected DAC".into());
        let (mut app, _commands, _events) = App::for_test(config);
        app.show_settings = true;
        app.audio_devices = ["Active DAC", "Selected DAC", "Hovered DAC"]
            .map(String::from)
            .to_vec();
        app.snapshot.output_format = Some(OutputFormatInfo {
            device_name: "Active DAC".into(),
            sample_rate: 48_000,
            channels: 2,
            mode: OutputMode::Shared,
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();
        let device = |name: &str| point(&app, SettingsAction::Device(Some(name.into())));
        let (active, selected, hovered) = (
            device("Active DAC"),
            device("Selected DAC"),
            device("Hovered DAC"),
        );
        let focus = point(&app, SettingsAction::LibraryFolder);
        mouse(&mut app, hovered, MouseEventKind::Moved);
        terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer.cell(active).unwrap().fg, Color::Cyan);
        assert_eq!(buffer.cell(selected).unwrap().fg, Color::LightBlue);
        assert_eq!(buffer.cell(hovered).unwrap().bg, Color::Rgb(39, 49, 65));
        assert!(
            buffer
                .cell(focus)
                .unwrap()
                .modifier
                .contains(Modifier::UNDERLINED)
        );
        assert!(
            !buffer
                .cell(hovered)
                .unwrap()
                .modifier
                .contains(Modifier::UNDERLINED)
        );
        assert_eq!(focused(&app), SettingsAction::LibraryFolder);
        click(&mut app, hovered);
        terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer.cell(active).unwrap().fg, Color::Cyan);
        assert_eq!(buffer.cell(selected).unwrap().fg, Color::LightBlue);
        assert_eq!(buffer.cell(hovered).unwrap().fg, Color::Yellow);
    }

    #[cfg(windows)]
    #[test]
    fn wasapi_hotkey_requests_the_new_mode_and_shows_it_as_pending() {
        let mut config = AppConfig::default();
        config.audio_device = Some("USB DAC".into());
        let (mut app, commands, _events) = App::for_test(config);
        app.show_settings = true;
        app.snapshot.output_format = Some(OutputFormatInfo {
            device_name: "USB DAC".into(),
            sample_rate: 48_000,
            channels: 2,
            mode: OutputMode::Shared,
        });
        key(&mut app, KeyCode::Char('Ь'), KeyModifiers::SHIFT); // M
        let AudioCommand::SetDevice {
            device_name, mode, ..
        } = commands.try_recv().unwrap()
        else {
            panic!("expected output mode request")
        };
        assert_eq!(device_name.as_deref(), Some("USB DAC"));
        assert_eq!(mode, OutputMode::Exclusive);
        assert_eq!(app.config.output_mode, OutputMode::Shared);
        let rows = rows(&app);
        let mode_row = rows
            .iter()
            .find(|row| row.action_id() == Some(&SettingsAction::OutputMode))
            .unwrap();
        assert!(mode_row.pending);
        assert!(mode_row.text.contains("Shared → Exclusive"));
    }

    #[test]
    fn enter_and_mouse_dispatch_the_same_device_action() {
        for via_mouse in [false, true] {
            let (mut app, commands, _events) = App::for_test(AppConfig::default());
            app.show_settings = true;
            app.audio_devices.push("USB DAC".into());
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            terminal.draw(|frame| draw_ui(frame, &mut app)).unwrap();
            if via_mouse {
                let position = point(&app, SettingsAction::Device(Some("USB DAC".into())));
                click(&mut app, position);
            } else {
                for _ in 0..2 {
                    key(&mut app, KeyCode::Tab, KeyModifiers::NONE);
                }
                key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            }
            let AudioCommand::SetDevice {
                request_id,
                device_name,
                mode,
            } = commands.try_recv().unwrap()
            else {
                panic!("expected device request")
            };
            assert_eq!(request_id, 1);
            assert_eq!(device_name.as_deref(), Some("USB DAC"));
            assert_eq!(mode, OutputMode::Shared);
            assert_eq!(app.config.audio_device, None);
        }
    }
}
